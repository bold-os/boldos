//! The temp folders of the disk report (`docs/parts/disk.md`, "Temp folders"): report only. The worker reads three
//! roots, as the owner: the per-user temp and cache folders (`getconf DARWIN_USER_TEMP_DIR`, `DARWIN_USER_CACHE_DIR`)
//! and `/private/tmp`. Only the entries the owner's uid owns count. They are grouped by name family (`family`: the
//! name with its random suffix and digits taken out), so 150,000 leaked test folders are a few lines.
//!
//! These roots are the one place outside the home folder that a walk of the worker enters. The list is fixed here,
//! the fence (`diskbase::Fence`) applies to it, and nothing in it is a place: no place id resolves to a temp entry, so no
//! verb can delete one. No file content is read.

use crate::diskbase::{human, idle_for, quiet, size_seen, Fence, Seen, IDLE_HOURS, TOOL_LIMIT};
use crate::exec;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::fmt_ts;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// The class id of the temp folders in the report.
pub const CLASS: &str = "temp";
/// The most families a report lists (the largest first); the rest are one sum.
pub const LIST_CAP: usize = 40;
/// The most families with a size that is not whole that are named outside the list, for the growth.
const CUT_CAP: usize = 60;
/// Where macOS keeps the per-user folders. A `getconf` answer outside it is not walked.
const VAR_FOLDERS: &str = "/private/var/folders";

/// The roots to walk: (label, path). `root` is `/` on a Mac, a folder of fakes in test mode (`T`, `C` and `tmp` in
/// it), and empty for none, so a test never walks the real ones.
pub fn roots(root: &Path) -> Vec<(&'static str, PathBuf)> {
    if root.as_os_str().is_empty() {
        return Vec::new();
    }
    if root != Path::new("/") {
        return ["T", "C", "tmp"].map(|n| (n, root.join(n))).into();
    }
    let per_user = |label: &'static str, name: &str| {
        let mut c = Command::new("/usr/bin/getconf");
        c.arg(name).env_clear().env("PATH", exec::PATH);
        let o = exec::run_with(c, TOOL_LIMIT, quiet(exec::OUTPUT_CAP));
        let p = fs::canonicalize(o.stdout.trim()).ok()?;
        (o.success() && p.starts_with(VAR_FOLDERS) && p.ends_with(label)).then_some((label, p))
    };
    [
        per_user("T", "DARWIN_USER_TEMP_DIR"),
        per_user("C", "DARWIN_USER_CACHE_DIR"),
        Some(("tmp", PathBuf::from("/private/tmp"))),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// ── name families (pure) ───────────────────────────────────────────────────────────────────────

fn is_sep(c: char) -> bool {
    matches!(c, '.' | '-' | '_' | ' ' | '+' | '@' | '~' | '=' | ',')
}

/// Mixed case that is not words in CamelCase: a capital run not followed by two lower-case letters, as `kXbTqz`.
fn random_case(t: &str) -> bool {
    let c: Vec<char> = t.chars().collect();
    let lower = c.iter().any(|x| x.is_ascii_lowercase());
    let odd = (1..c.len()).any(|i| {
        c[i - 1].is_ascii_uppercase()
            && c[i].is_ascii_lowercase()
            && !c.get(i + 1).is_some_and(char::is_ascii_lowercase)
    });
    let ends_up =
        c.len() > 1 && c[c.len() - 1].is_ascii_uppercase() && c[c.len() - 2].is_ascii_lowercase();
    lower && (odd || ends_up)
}

/// One word of a name (no separator in it), with what looks random or counted replaced by `*`.
fn word(t: &str) -> String {
    if t.is_empty() || !t.is_ascii() {
        return t.to_string();
    }
    // `tempfile` crates and Python: `tmp` and 6 or 8 random characters.
    if t.starts_with("tmp") && matches!(t.len(), 9 | 11) {
        return "tmp*".into();
    }
    let digits = t.chars().any(|c| c.is_ascii_digit());
    if !digits {
        return if t.len() >= 6 && random_case(t) {
            "*".into()
        } else {
            t.to_string()
        };
    }
    if t.len() >= 8 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        return "*".into();
    }
    let lead = t.chars().take_while(|c| !c.is_ascii_digit()).count();
    let counted = t[lead..].chars().all(|c| c.is_ascii_digit());
    // `LUwyh7`: the letters before the digit are not a word either.
    let first_lower = t[..lead].trim_start_matches(|c: char| c.is_ascii_uppercase());
    let is_word =
        lead - first_lower.len() <= 1 && !first_lower.contains(|c: char| c.is_ascii_uppercase());
    if t.len() >= 6 && !is_word && lead < 8 {
        return "*".into();
    }
    if counted || lead >= 4 {
        return format!("{}*", &t[..lead]);
    }
    if t.len() >= 6 {
        return "*".into();
    }
    // Short and mixed (`v2a`): only the digits go.
    let mut out = String::new();
    for c in t.chars() {
        if !c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('*') {
            out.push('*');
        }
    }
    out
}

/// Every UUID (8-4-4-4-12 hex) in `name` replaced by `*`.
fn without_uuids(name: &str) -> String {
    let uuid = |t: &[char]| {
        t.len() == 36
            && t.iter().enumerate().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => *c == '-',
                _ => c.is_ascii_hexdigit(),
            })
    };
    let c: Vec<char> = name.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    while i < c.len() {
        if c.get(i..i + 36).is_some_and(uuid) {
            out.push('*');
            i += 36;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// A name and its short extension with a letter in it (`.mp4`, `.tmp`; not `.ktrace`): (stem, extension).
fn split_ext(name: &str) -> (&str, &str) {
    let ext = name
        .rfind('.')
        .filter(|i| *i > 0 && (1..=3).contains(&(name.len() - i - 1)))
        .filter(|i| name[i + 1..].chars().any(|c| c.is_ascii_alphabetic()));
    name.split_at(ext.unwrap_or(name.len()))
}

/// The family of a name: its random suffix and digits replaced by `*`. `instruments0a1b2c.ktrace` and
/// `instruments99.ktrace` are `instruments*.ktrace`; `bold.Xa81kQ` is `bold.*`; `claude-501` is `claude-*`. A short
/// extension keeps its digits (`mp4`).
pub fn family(name: &str) -> String {
    let name = without_uuids(name);
    let (stem, ext) = split_ext(&name);
    let (mut out, mut t) = (String::new(), String::new());
    for c in stem.chars() {
        if is_sep(c) {
            out.push_str(&word(&t));
            t.clear();
            out.push(c);
        } else {
            t.push(c);
        }
    }
    out.push_str(&word(&t));
    // `*-*-*` says no more than `*`.
    let mut c: Vec<char> = Vec::new();
    for x in out.chars() {
        c.push(x);
        while let [.., '*', sep, '*'] = c[..] {
            if !is_sep(sep) {
                break;
            }
            c.truncate(c.len() - 2);
        }
        if c.ends_with(&['*', '*']) {
            c.pop();
        }
    }
    c.into_iter().collect::<String>() + ext
}

/// The part of a name before its last word (with the separator), and that word's length, when the word could be a
/// `mktemp` or `mkdtemp` suffix: 6, 8 or 10 letters or digits. The extension does not count.
fn mktemp_stem(name: &str) -> Option<(&str, usize)> {
    let stem = split_ext(name).0;
    let at = stem.rfind(is_sep)? + 1;
    let t = &stem[at..];
    (matches!(t.len(), 6 | 8 | 10) && t.bytes().all(|c| c.is_ascii_alphanumeric()))
        .then(|| (&stem[..at], t.len()))
}

/// The family of each name. One name alone cannot tell a random suffix with no digit (`bold.qwerty`) from a word, so
/// a name joins `bold.*` when three others with a suffix of the same length are in it.
pub fn families(names: &[String]) -> Vec<String> {
    let mut fam: Vec<String> = names.iter().map(|n| family(n)).collect();
    // What the name would be with a suffix that is random for sure.
    let sure = |n: &str, stem: &str| family(&format!("{stem}00000000{}", split_ext(n).1));
    let mut stems: BTreeMap<(&str, usize), usize> = BTreeMap::new();
    for (n, f) in names.iter().zip(&fam) {
        if let Some((stem, len)) = mktemp_stem(n) {
            if *f == sure(n, stem) {
                *stems.entry((stem, len)).or_default() += 1;
            }
        }
    }
    for (n, f) in names.iter().zip(fam.iter_mut()) {
        if let Some((stem, len)) = mktemp_stem(n) {
            if stems.get(&(stem, len)).is_some_and(|c| *c >= 3) {
                *f = sure(n, stem);
            }
        }
    }
    fam
}

// ── the walk ───────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Family {
    pub kb: u64,
    pub entries: u64,
    /// The newest and the oldest entry, each by the newest mtime inside it (seconds since the epoch).
    pub newest: u64,
    pub oldest: u64,
    /// The entries with no change inside for `IDLE_HOURS`.
    pub idle_kb: u64,
    pub idle_entries: u64,
    pub largest: (u64, PathBuf),
    pub partial: bool,
}

/// A root and a family, and the `disk.img` files in it.
pub type FamilyImages = ((String, String), Vec<PathBuf>);

/// The temp part of the report: the roots, the families (the largest first, at most `LIST_CAP`), what was not listed.
/// It stops sizing at `deadline`: the entries left are counted (`unsized_entries`) and `partial` is true. With it, the
/// `disk.img` files each family's size holds, by root and family; `met` gets what the walks met.
pub fn report(
    root: &Path,
    fence: &Fence,
    uid: u32,
    now: u64,
    deadline: Instant,
    met: &mut Seen,
) -> (Value, Vec<FamilyImages>) {
    let mut images: Vec<FamilyImages> = Vec::new();
    let mut fams: BTreeMap<(&'static str, PathBuf, String), Family> = BTreeMap::new();
    let mut dirs = Vec::new();
    let (mut unsized_entries, mut partial) = (0u64, false);
    let mut unread_root = false;
    for (label, dir) in roots(root) {
        let real = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
        if !real || !fence.allows(&dir) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            unread_root = true;
            continue;
        };
        let (mut names, mut paths, mut others) = (Vec::new(), Vec::new(), 0u64);
        let mut mounts = 0u64;
        for e in rd.flatten() {
            let path = e.path();
            // DirEntry::metadata does not follow a symbolic link.
            let Ok(m) = e.metadata() else { continue };
            if m.uid() != uid {
                others += 1;
            } else if !fence.same_volume(&m) {
                mounts += 1; // A disk image or a share mounted here: never walked.
            } else if !fence.fenced_name(&path) {
                names.push(e.file_name().to_string_lossy().into_owned());
                paths.push(path);
            }
        }
        let mut kb = 0;
        for (fam, path) in families(&names).into_iter().zip(&paths) {
            let key = (label.to_string(), fam.clone());
            let f = fams.entry((label, dir.clone(), fam)).or_default();
            f.entries += 1;
            if Instant::now() > deadline {
                unsized_entries += 1;
                f.partial = true;
                continue;
            }
            let had = met.images.len();
            let z = size_seen(path, Some(deadline), met);
            if let Some(new) = met.images.get(had..).filter(|n| !n.is_empty()) {
                images.push((key, new.to_vec()));
            }
            f.partial |= z.partial;
            if z.last_used == 0 {
                continue; // It went away since the listing.
            }
            kb += z.kb;
            f.kb += z.kb;
            f.newest = f.newest.max(z.last_used);
            f.oldest = if f.oldest == 0 {
                z.last_used
            } else {
                f.oldest.min(z.last_used)
            };
            if idle_for(z.last_used, now, IDLE_HOURS * 3600) {
                f.idle_kb += z.kb;
                f.idle_entries += 1;
            }
            if z.kb >= f.largest.0 {
                f.largest = (z.kb, path.clone());
            }
        }
        dirs.push(obj(vec![
            ("root", s(label)),
            ("path", s(&dir.to_string_lossy())),
            ("entries", json::n(names.len() as f64)),
            ("kb", json::n(kb as f64)),
            ("about", s(&human(kb))),
            // Counted, not sized: another user's files are not the owner's to judge.
            ("other_users_entries", json::n(others as f64)),
            ("other_volumes", json::n(mounts as f64)),
        ]));
    }
    let mut rows: Vec<_> = fams.into_iter().collect();
    rows.sort_by_key(|(_, f)| std::cmp::Reverse(f.kb));
    let total: u64 = rows.iter().map(|(_, f)| f.kb).sum();
    let idle: u64 = rows.iter().map(|(_, f)| f.idle_kb).sum();
    partial |= unread_root || rows.iter().any(|(_, f)| f.partial);
    let rest = rows.split_off(rows.len().min(LIST_CAP));
    let cut: Vec<_> = rest.iter().filter(|(_, f)| f.partial).collect();
    let cut_rows = cut
        .iter()
        .take(CUT_CAP)
        .map(|((label, _, fam), f)| {
            obj(vec![
                ("family", s(fam)),
                ("root", s(label)),
                ("kb", json::n(f.kb as f64)),
            ])
        })
        .collect();
    let ts = |t: u64| {
        if t == 0 {
            Value::Null
        } else {
            s(&fmt_ts(t as i64 * 1000))
        }
    };
    let list = rows
        .iter()
        .map(|((label, _, fam), f)| {
            let mut v = obj(vec![
                ("family", s(fam)),
                ("root", s(label)),
                ("kb", json::n(f.kb as f64)),
                ("about", s(&human(f.kb))),
                ("entries", json::n(f.entries as f64)),
                ("newest", ts(f.newest)),
                ("oldest", ts(f.oldest)),
                ("idle_kb", json::n(f.idle_kb as f64)),
                ("idle_about", s(&human(f.idle_kb))),
                ("idle_entries", json::n(f.idle_entries as f64)),
                ("largest", s(&f.largest.1.to_string_lossy())),
            ]);
            if f.partial {
                v.set("partial", b(true));
            }
            v
        })
        .collect();
    let v = obj(vec![
        ("report_only", b(true)),
        ("partial", b(partial)),
        ("kb", json::n(total as f64)),
        ("about", s(&human(total))),
        ("idle_kb", json::n(idle as f64)),
        ("idle_hours", json::n(IDLE_HOURS as f64)),
        ("roots", arr(dirs)),
        ("families", arr(list)),
        ("more_families", json::n(rest.len() as f64)),
        (
            "more_kb",
            json::n(rest.iter().map(|(_, f)| f.kb).sum::<u64>() as f64),
        ),
        ("unsized_entries", json::n(unsized_entries as f64)),
        // Families outside the list whose size is not whole, and whether a family can be missing from both lists.
        ("cut_families", arr(cut_rows)),
        ("families_cut", b(unread_root || cut.len() > CUT_CAP)),
    ]);
    (v, images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_family_is_the_name_without_its_random_part() {
        for (name, want) in [
            ("instruments0A1b2C.ktrace", "instruments*.ktrace"),
            ("instruments8841.ktrace", "instruments*.ktrace"),
            ("bold.Xa81kQ", "bold.*"),
            ("bold.kXbTqz", "bold.*"),
            ("bold.LUwyh7", "bold.*"),
            ("Report12.txt", "Report*.txt"),
            ("tmp.aB3dE9xYz1", "tmp.*"),
            (".tmpAbC12x", ".tmp*"),
            ("tmpab_dxy12", "tmpab_dxy*"),
            ("tmpabcdefgh", "tmp*"),
            ("claude-501", "claude-*"),
            ("bhdisk4312-spot", "bhdisk*-spot"),
            ("run-2026-12-22-1", "run-*"),
            ("0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9", "*"),
            ("x-0A1B2C3D-ABCD-ABCD-ABCD-A4B5C6D7E8F9.log", "x-*.log"),
            ("clip12.mp4", "clip*.mp4"),
            // Negative controls: a plain name is its own family, CamelCase and a word are not random.
            ("TemporaryItems", "TemporaryItems"),
            ("com.apple.Safari", "com.apple.Safari"),
            ("node-compile-cache", "node-compile-cache"),
            ("bold.qwerty", "bold.qwerty"),
            ("caf\u{e9}-7", "caf\u{e9}-*"),
        ] {
            assert_eq!(family(name), want, "{name}");
        }
    }

    #[test]
    fn a_suffix_with_no_digit_joins_the_family_its_siblings_made() {
        let names = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let f = families(&names(&[
            "bold.Xa81kQ",
            "bold.9sKd2a",
            "bold.p0Lx7b",
            "bold.qwerty",
            "bold.log",
        ]));
        assert_eq!(f, ["bold.*", "bold.*", "bold.*", "bold.*", "bold.log"]);
        // Negative control: two siblings are not enough to call a word random.
        let f = families(&names(&["bold.Xa81kQ", "bold.9sKd2a", "bold.qwerty"]));
        assert_eq!(f[2], "bold.qwerty");
    }

    #[test]
    fn the_report_groups_the_owners_entries_and_leaves_other_users_and_fenced_ones() {
        let dir = std::env::temp_dir().join(format!("bh-tempfam-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["home", "roots/T", "roots/tmp", "roots/T/keep-out"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let dir = fs::canonicalize(&dir).unwrap();
        let r = dir.join("roots");
        for i in 0..5 {
            fs::write(r.join(format!("T/trace{i}.ktrace")), vec![1u8; 64 * 1024]).unwrap();
        }
        fs::write(r.join("T/keep-out/big"), vec![1u8; 512 * 1024]).unwrap();
        // One entry is old: idle.
        let st = Command::new("/usr/bin/touch")
            .args(["-t", "202001010000"])
            .arg(r.join("T/trace0.ktrace"))
            .status()
            .unwrap();
        assert!(st.success());
        let uid = nix::unistd::getuid().as_raw();
        let never = [r.join("T/keep-out").to_string_lossy().into_owned()];
        let fence = Fence::new(&dir.join("home"), &never);
        let now = bold_proto::time::now_s();
        let soon = || Instant::now() + Duration::from_secs(60);
        let v = report(&r, &fence, uid, now, soon(), &mut Seen::default()).0;
        let fams = v.field("families").and_then(Value::as_arr).unwrap();
        assert_eq!(fams.len(), 1, "{v:?}");
        assert_eq!(fams[0].str_of("family").as_deref(), Some("trace*.ktrace"));
        assert_eq!(fams[0].num_of("entries"), Some(5.0));
        assert_eq!(fams[0].num_of("idle_entries"), Some(1.0));
        assert!(fams[0].num_of("kb").unwrap() >= 320.0);
        assert!(fams[0].num_of("idle_kb").unwrap() < fams[0].num_of("kb").unwrap());
        assert!(fams[0].str_of("oldest").unwrap().starts_with("20"));
        assert_eq!(v.field("partial").and_then(Value::as_bool), Some(false));
        // Another uid: nothing is the owner's; each entry is only counted.
        let v = report(&r, &fence, uid + 1, now, soon(), &mut Seen::default()).0;
        assert_eq!(v.num_of("kb"), Some(0.0));
        let roots = v.field("roots").and_then(Value::as_arr).unwrap();
        assert_eq!(roots[0].num_of("other_users_entries"), Some(6.0));
        // Out of time: counted, not sized, and it says so.
        let v = report(
            &r,
            &fence,
            uid,
            now,
            Instant::now() - Duration::from_secs(1),
            &mut Seen::default(),
        )
        .0;
        assert_eq!(v.num_of("unsized_entries"), Some(5.0));
        assert_eq!(v.field("partial").and_then(Value::as_bool), Some(true));
        // No root given: none is walked (a test never reaches the real temp folders).
        assert!(roots_len(Path::new("")) == 0);
        let _ = fs::remove_dir_all(&dir);
    }

    fn roots_len(p: &Path) -> usize {
        roots(p).len()
    }
}
