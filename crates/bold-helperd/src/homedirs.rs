//! The folders of the owner's home in the disk report (`docs/parts/disk.md`, "Home folders"): each top-level folder, and
//! one level down for `Library`, `git` and every folder of `BIG_KB` or more. Report only: a row has no `place` id.
//!
//! **Nothing is counted twice.** A folder that the report already sized as a place is not walked again: its size is
//! added to the row (`kb`) and left out of `rest_kb`. The files of the VM images, and a hard link that a place or a temp
//! folder already counted, are left out of `rest_kb` too. The located sum adds only `rest_kb`.
//!
//! **Denied is not empty.** A folder macOS or its permissions refuse has `denied: true` and no size. Without Full Disk
//! Access, macOS can ask the person when a program opens some folders (`ASKED`), and the open waits for the answer. So
//! the worker first lists one folder that macOS refuses without a question. It opens those folders only when that list
//! works; after any error, also "not found", they show as denied.

use crate::diskbase::{human, Fence};
use crate::fastwalk::{self, Meta};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::fmt_ts;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// Always shown one level down.
pub const OPENED: &[&str] = &["Library", "git"];
/// Any other folder is shown one level down from this size (10 GB, in KiB).
pub const BIG_KB: u64 = 10_000_000_000 / 1024;
/// The most top-level folders, folders inside one, and denied paths listed.
const LIST_CAP: usize = 60;
const CHILD_CAP: usize = 30;
const DENIED_CAP: usize = 20;
/// macOS refuses this folder without Full Disk Access, and never asks the person about it.
const PROBE: &str = "Library/Application Support/com.apple.TCC";
/// The folders macOS can ask the person about when a program without Full Disk Access opens them.
const ASKED: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Movies",
    "Music",
    "Pictures",
    "Library/Application Support/AddressBook",
    "Library/Calendars",
    "Library/CloudStorage",
    "Library/Containers",
    "Library/Group Containers",
    "Library/HomeKit",
    "Library/Mobile Documents",
    "Library/Photos",
    "Library/Reminders",
];
/// `SF_DATALESS` (`sys/stat.h`): the content is only in the cloud, and a read would fetch it.
const DATALESS: u32 = 0x4000_0000;
const NOT_OPENED: &str =
    "BoldOS could not confirm Full Disk Access, and macOS can ask the person when a program opens this \
                          folder, so it was not opened";

/// What the rest of the report counted.
#[derive(Default)]
pub struct Counted {
    /// The places, by device and inode: the size and whether it is not whole.
    pub places: HashMap<(u64, u64), (u64, bool)>,
    /// The files of the VM images, by device and inode.
    pub images: HashSet<(u64, u64)>,
    /// The files with more than one hard link in a place or a temp folder.
    pub links: HashSet<(u64, u64)>,
    /// A place or an image can be missing, so its bytes can be in `rest_kb`.
    pub cut: bool,
}

#[derive(Clone, Debug, Default)]
struct Sum {
    bytes: u64,
    /// The bytes in no place and no VM image.
    rest: u64,
    last_used: u64,
    /// The time ran out, or a place inside was not sized in full.
    cut: bool,
    /// This folder was refused, and why; how many inside it were.
    refused: Option<String>,
    denied: u64,
    /// Entries that could not be read for another reason.
    unread: u64,
    never: u64,
    volumes: u64,
    cloud: u64,
}

impl Sum {
    /// An entry that could not be read. One that went away since the listing is no fault.
    fn failed(&mut self, e: &std::io::Error) {
        match e.kind() {
            std::io::ErrorKind::NotFound => {}
            std::io::ErrorKind::PermissionDenied => self.denied += 1,
            _ => self.unread += 1,
        }
    }

    fn partial(&self) -> bool {
        self.cut || self.denied + self.unread > 0
    }

    fn add(&mut self, o: &Sum) {
        self.bytes += o.bytes;
        self.rest += o.rest;
        self.last_used = self.last_used.max(o.last_used);
        self.cut |= o.cut;
        self.denied += o.denied + u64::from(o.refused.is_some());
        self.unread += o.unread;
        self.never += o.never;
        self.volumes += o.volumes;
        self.cloud += o.cloud;
    }
}

/// Whose bytes: the top-level folder and the folder in it. `LOOSE` stands for the files beside the folders.
type Key = (usize, usize);
const LOOSE: usize = usize::MAX;

struct Walk<'a> {
    home: &'a Path,
    fence: &'a Fence,
    counted: &'a Counted,
    deadline: Instant,
    /// The folders not to open (`ASKED`); empty with Full Disk Access.
    closed: HashSet<PathBuf>,
    /// The files with more than one hard link: the first folder in the list that has one gets its bytes, whatever thread
    /// saw it first, so two reports agree.
    links: Mutex<HashMap<(u64, u64), (Key, u64)>>,
    denied: Mutex<Vec<String>>,
}

enum Listed {
    Entries(Vec<(PathBuf, Meta)>),
    Refused(String),
}

impl Walk<'_> {
    fn refuse(&self, d: &Path, why: &str) -> Listed {
        let mut l = crate::lock(&self.denied);
        // Kept past the cap only as far as the sort needs: the list is short in practice.
        if l.len() < 1000 {
            l.push(d.to_string_lossy().into_owned());
        }
        Listed::Refused(why.to_string())
    }

    /// The entries of `d`. A refusal is not an error of the walk: the caller shows it.
    fn list(&self, d: &Path, z: &mut Sum) -> Listed {
        if self.closed.contains(d) {
            return self.refuse(d, NOT_OPENED);
        }
        let mut out = Vec::new();
        match fastwalk::list(d) {
            Ok(rd) => {
                for e in rd {
                    match e {
                        Ok((name, m)) => out.push((d.join(name), m)),
                        Err(e) => z.failed(&e),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return self.refuse(
                    d,
                    match e.raw_os_error() {
                        Some(1) => "macOS refused it (privacy protection)",
                        _ => "its permissions refuse the owner",
                    },
                );
            }
            Err(e) => z.failed(&e),
        }
        Listed::Entries(out)
    }

    /// Count one entry. True when it is a folder to walk.
    fn count(&self, path: &Path, m: &Meta, key: Key, z: &mut Sum) -> bool {
        let id = m.id();
        if self.fence.fenced_name(path) {
            z.never += 1;
            return false;
        }
        if !self.fence.on_volume(m.dev) {
            z.volumes += 1;
            return false;
        }
        z.last_used = z.last_used.max(m.mtime);
        if let Some((kb, partial)) = self.counted.places.get(&id).filter(|_| m.dir) {
            z.bytes += kb * 1024;
            z.cut |= partial;
            return false;
        }
        let bytes = m.bytes;
        if self.counted.images.contains(&id) {
            z.bytes += bytes;
            return false;
        }
        if !m.dir && m.nlink > 1 {
            if !self.counted.links.contains(&id) {
                let mut l = crate::lock(&self.links);
                let owner = l.entry(id).or_insert((key, bytes));
                owner.0 = owner.0.min(key);
            }
            return false;
        }
        z.bytes += bytes;
        z.rest += bytes;
        if m.dir && m.flags & DATALESS != 0 {
            z.cloud += 1; // To list it would fetch it.
            return false;
        }
        m.dir
    }

    /// Everything in each folder of `todo` (which `count` took already), by its place in that list. When the time runs out,
    /// the first ones are done.
    fn walk(&self, todo: &[(usize, usize, PathBuf)]) -> HashMap<usize, Sum> {
        let jobs = todo.iter().enumerate().map(|(i, t)| (i, t.2.clone()));
        let parts = fastwalk::each(
            jobs.collect(),
            |sums: &mut HashMap<usize, Sum>, (i, d), more| {
                let z = sums.entry(i).or_default();
                if Instant::now() > self.deadline {
                    z.cut = true;
                    return;
                }
                let (t, c, top) = &todo[i];
                match self.list(&d, z) {
                    Listed::Refused(why) if d == *top => z.refused = Some(why),
                    Listed::Refused(_) => z.denied += 1,
                    Listed::Entries(es) => {
                        for (p, m) in es {
                            if self.count(&p, &m, (*t, *c), z) {
                                more.push((i, p));
                            }
                        }
                    }
                }
            },
        );
        let mut all: HashMap<usize, Sum> = HashMap::new();
        for (i, z) in parts.into_iter().flatten() {
            let sum = all.entry(i).or_default();
            // `add` counts a refused part as one denied inside; here it is the folder itself.
            sum.refused = sum.refused.take().or(z.refused.clone());
            sum.add(&Sum { refused: None, ..z });
        }
        all
    }

    /// The folders in `d`, each with its own blocks counted and whether to walk it. The files go to `loose`.
    fn split(
        &self,
        d: &Path,
        key: Key,
        loose: &mut Sum,
    ) -> Result<Vec<(PathBuf, Sum, bool)>, String> {
        let es = match self.list(d, loose) {
            Listed::Refused(why) => return Err(why),
            Listed::Entries(es) => es,
        };
        let mut out = Vec::new();
        for (p, m) in es {
            if !m.dir {
                self.count(&p, &m, key, loose);
                continue;
            }
            let mut z = Sum::default();
            let go = self.count(&p, &m, key, &mut z);
            // A never-touch folder and another volume are counted, not named.
            if z.never + z.volumes == 0 {
                out.push((p, z, go));
            } else {
                loose.add(&z);
            }
        }
        Ok(out)
    }
}

/// Can macOS keep this process out of the folders it protects? Only a probe that can be listed says no: any error can hide
/// a missing right, and a wrong no opens a question on the person's screen.
fn guarded(home: &Path) -> bool {
    fs::read_dir(home.join(PROBE)).is_err()
}

fn row(w: &Walk, path: &Path, z: &Sum) -> Value {
    let name = path.strip_prefix(w.home).unwrap_or(path);
    let mut v = obj(vec![
        ("folder", s(&format!("~/{}", name.to_string_lossy()))),
        ("path", s(&path.to_string_lossy())),
    ]);
    if let Some(why) = &z.refused {
        for k in ["kb", "rest_kb"] {
            v.set(k, Value::Null);
        }
        v.set("denied", b(true));
        v.set("why", s(why));
        return v;
    }
    let kb = z.bytes / 1024;
    v.set("kb", json::n(kb as f64));
    v.set("about", s(&human(kb)));
    v.set("rest_kb", json::n((z.rest / 1024) as f64));
    v.set("last_used", s(&fmt_ts(z.last_used as i64 * 1000)));
    // `cut`: the scan did not finish it. `partial`: also when something inside could not be read.
    for (k, on) in [("cut", z.cut), ("partial", z.partial())] {
        if on {
            v.set(k, b(true));
        }
    }
    for (k, n) in [
        ("denied_inside", z.denied),
        ("unread_inside", z.unread),
        ("never_touch_inside", z.never),
        ("other_volumes_inside", z.volumes),
        ("cloud_only_inside", z.cloud),
    ] {
        if n > 0 {
            v.set(k, json::n(n as f64));
        }
    }
    v
}

struct Top {
    path: PathBuf,
    z: Sum,
    children: Vec<(PathBuf, Sum)>,
}

/// The home part of the report, and the KiB it located in no place and no VM image. `home` is a real path.
/// The folders a walk must not open now, because macOS can ask the person about them; none with Full Disk Access.
pub fn closed(home: &Path) -> Vec<PathBuf> {
    match guarded(home) {
        true => ASKED.iter().map(|p| home.join(p)).collect(),
        false => Vec::new(),
    }
}

pub fn report(home: &Path, fence: &Fence, counted: &Counted, deadline: Instant) -> (Value, u64) {
    report_from(home, fence, counted, deadline, BIG_KB)
}

fn report_from(
    home: &Path,
    fence: &Fence,
    counted: &Counted,
    deadline: Instant,
    big_kb: u64,
) -> (Value, u64) {
    let shut = closed(home);
    let guard = !shut.is_empty();
    let w = Walk {
        home,
        fence,
        counted,
        deadline,
        closed: shut.into_iter().collect(),
        links: Mutex::default(),
        denied: Mutex::default(),
    };
    let mut all = Sum::default();
    let mut tops: Vec<Top> = Vec::new();
    // The walks to do: the top-level folder, the folder in it, the path.
    let mut todo: Vec<(usize, usize, PathBuf)> = Vec::new();
    let mut list = w
        .split(home, (LOOSE, LOOSE), &mut all)
        .unwrap_or_else(|why| {
            all.refused = Some(why);
            Vec::new()
        });
    // The folders that are always opened go first: when the time runs out, they are done.
    let opened = |p: &Path| OPENED.iter().any(|o| p == home.join(o));
    list.sort_by_key(|(p, ..)| (!opened(p), p.clone()));
    for (path, mut z, go) in list {
        let mut children = Vec::new();
        if go {
            match w.split(&path, (tops.len(), LOOSE), &mut z) {
                Err(why) => z.refused = Some(why),
                Ok(inside) => {
                    for (p, c, go) in inside {
                        if go {
                            todo.push((tops.len(), children.len(), p.clone()));
                        }
                        children.push((p, c));
                    }
                }
            }
        }
        tops.push(Top { path, z, children });
    }
    for (i, z) in w.walk(&todo) {
        let (t, c, _) = todo[i];
        let child = &mut tops[t].children[c].1;
        child.refused = z.refused.clone();
        child.add(&Sum { refused: None, ..z });
    }
    for ((t, c), bytes) in crate::lock(&w.links).drain().map(|(_, x)| x) {
        let z = match tops.get_mut(t) {
            None => &mut all,
            Some(top) => match top.children.get_mut(c) {
                None => &mut top.z,
                Some((_, z)) => z,
            },
        };
        z.bytes += bytes;
        z.rest += bytes;
    }
    let files_kb = all.bytes / 1024;
    for t in &mut tops {
        t.children.sort_by_key(|(_, z)| std::cmp::Reverse(z.bytes));
        for (_, z) in &t.children {
            t.z.add(z);
        }
        all.add(&t.z);
    }
    tops.sort_by_key(|t| std::cmp::Reverse(t.z.bytes));
    // A refused folder has no size: it goes first, or the cap could hide it.
    tops.sort_by_key(|t| t.z.refused.is_none());
    let rest_of = |rows: &[&Sum]| -> (Value, Value) {
        let kb = rows.iter().map(|z| z.bytes).sum::<u64>() / 1024;
        (json::n(rows.len() as f64), json::n(kb as f64))
    };
    let (shown, more) = tops.split_at(tops.len().min(LIST_CAP));
    let folders = shown
        .iter()
        .map(|t| {
            let mut v = row(&w, &t.path, &t.z);
            let show = opened(&t.path) || t.z.bytes / 1024 >= big_kb;
            if t.children.is_empty() || !show {
                return v;
            }
            let (yes, no): (Vec<_>, Vec<_>) =
                t.children.iter().partition(|(_, z)| z.refused.is_some());
            let all: Vec<_> = yes.into_iter().chain(no).collect();
            let (a, z) = all.split_at(all.len().min(CHILD_CAP));
            v.set(
                "folders",
                arr(a.iter().map(|(p, z)| row(&w, p, z)).collect()),
            );
            let (n, kb) = rest_of(&z.iter().map(|(_, z)| z).collect::<Vec<_>>());
            v.set("more_folders", n);
            v.set("more_kb", kb);
            v
        })
        .collect();
    let (more_n, more_kb) = rest_of(&more.iter().map(|t| &t.z).collect::<Vec<_>>());
    let mut denied = std::mem::take(&mut *crate::lock(&w.denied));
    denied.sort_by_key(|p| (p.matches('/').count(), p.clone()));
    let denied_n = all.denied + u64::from(all.refused.is_some());
    denied.truncate(DENIED_CAP);
    let rest = all.rest / 1024;
    let mut v = obj(vec![
        ("report_only", b(true)),
        ("partial", b(all.partial() || denied_n > 0)),
        ("cut", b(all.cut)),
        ("places_cut", b(counted.cut)),
        ("kb", json::n((all.bytes / 1024) as f64)),
        ("about", s(&human(all.bytes / 1024))),
        ("rest_kb", json::n(rest as f64)),
        ("rest_about", s(&human(rest))),
        ("files_kb", json::n(files_kb as f64)),
        ("folders", arr(folders)),
        ("more_folders", more_n),
        ("more_kb", more_kb),
        ("denied_folders", json::n(denied_n as f64)),
        ("unread", json::n(all.unread as f64)),
        ("denied", arr(denied.iter().map(|p| s(p)).collect())),
        ("never_touch", json::n(all.never as f64)),
        (
            "note",
            s("report only: no verb takes a folder of this list. kb is the whole folder; rest_kb is the part in no \
               place and no VM image of this report. denied: BoldOS could not look inside, so the size is not known; \
               it is not an empty folder. APFS clones count once per copy, so kb, rest_kb and the growth of a home folder \
               can be higher than the space on the disk"),
        ),
    ]);
    if guard {
        v.set("no_full_disk_access", b(true));
    }
    (v, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    const MB: usize = 1 << 20;

    fn rig(tag: &str) -> PathBuf {
        let h = std::env::temp_dir().join(format!("bh-homedirs-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&h);
        fs::create_dir_all(&h).unwrap();
        fs::canonicalize(h).unwrap()
    }

    fn file(p: PathBuf, mb: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![3u8; mb * MB]).unwrap();
    }

    fn run(h: &Path, never: &[String], c: &Counted, big_kb: u64) -> (Value, u64) {
        let end = Instant::now() + Duration::from_secs(60);
        report_from(h, &Fence::new(h, never), c, end, big_kb)
    }

    fn find(v: &Value, name: &str) -> Option<Value> {
        let l = v.field("folders").and_then(Value::as_arr)?;
        l.iter()
            .find(|r| r.str_of("folder").as_deref() == Some(name))
            .cloned()
    }

    fn mb(v: &Value, k: &str) -> u64 {
        (v.num_of(k).unwrap() / 1024.0).round() as u64
    }

    #[test]
    fn each_folder_is_sized_and_large_ones_one_level_down() {
        let h = rig("sizes");
        file(h.join("Library/App/x"), 2);
        file(h.join("work/a/deep/x"), 6);
        file(h.join("work/b/x"), 1);
        file(h.join("small/in/x"), 1);
        file(h.join("loose"), 1);
        file(h.join("secret/x"), 4);
        file(h.join("work/secret/x"), 4);
        let never = ["~/secret".to_string(), "~/work/secret".to_string()];
        let (v, rest) = run(&h, &never, &Counted::default(), 5 * 1024);
        assert_eq!((mb(&v, "files_kb"), rest / 1024), (1, 11), "{v:?}");
        let work = find(&v, "~/work").unwrap();
        assert_eq!(mb(&work, "kb"), 7);
        assert_eq!(mb(&find(&work, "~/work/a").unwrap(), "kb"), 6);
        assert!(find(&find(&v, "~/Library").unwrap(), "~/Library/App").is_some());
        assert!(find(&v, "~/small").unwrap().get("folders").is_none());
        // Never touch: counted, not sized and not named.
        assert_eq!(v.num_of("never_touch"), Some(2.0));
        assert!(!json::to_string(&v).contains("secret"));
        assert_eq!(v.field("partial").and_then(Value::as_bool), Some(false));
        let _ = fs::remove_dir_all(&h);
    }

    #[test]
    fn a_denied_folder_is_denied_and_never_empty() {
        let h = rig("denied");
        file(h.join("Private/x"), 3);
        file(h.join("Library/Mail/x"), 3);
        file(h.join("open/deep/shut/x"), 3);
        file(h.join("open/y"), 1);
        let shut = ["Private", "Library/Mail", "open/deep/shut"].map(|d| h.join(d));
        let mode = |m| {
            for d in &shut {
                fs::set_permissions(d, fs::Permissions::from_mode(m)).unwrap();
            }
        };
        mode(0o000);
        let (v, _) = run(&h, &[], &Counted::default(), BIG_KB);
        mode(0o755);
        for r in [
            find(&v, "~/Private").unwrap(),
            find(&find(&v, "~/Library").unwrap(), "~/Library/Mail").unwrap(),
        ] {
            assert_eq!(r.field("denied").and_then(Value::as_bool), Some(true));
            assert!(r.get("kb") == Some(&Value::Null) && r.str_of("why").is_some());
        }
        // A refusal deeper down marks the folder above it: at least that.
        let open = find(&v, "~/open").unwrap();
        assert_eq!(open.num_of("denied_inside"), Some(1.0));
        assert_eq!(open.field("partial").and_then(Value::as_bool), Some(true));
        assert!(open.get("denied").is_none() && mb(&open, "kb") == 1);
        assert_eq!(v.num_of("denied_folders"), Some(3.0));
        // Negative control: with the rights back, nothing is denied.
        let (v, _) = run(&h, &[], &Counted::default(), BIG_KB);
        assert_eq!(v.num_of("denied_folders"), Some(0.0));
        assert_eq!(mb(&find(&v, "~/Private").unwrap(), "kb"), 3);
        let _ = fs::remove_dir_all(&h);
    }

    /// Without Full Disk Access (the probe is refused or not there), a folder macOS can ask about is not opened: it can be read here,
    /// and it is denied all the same.
    #[test]
    fn a_folder_macos_can_ask_about_is_not_opened_without_full_disk_access() {
        let h = rig("probe");
        file(h.join("Documents/x"), 2);
        file(h.join("plain/x"), 2);
        fs::create_dir_all(h.join(PROBE)).unwrap();
        let mode = |m| fs::set_permissions(h.join(PROBE), fs::Permissions::from_mode(m)).unwrap();
        let closed = |why: &str| {
            let (v, rest) = run(&h, &[], &Counted::default(), BIG_KB);
            let d = find(&v, "~/Documents").unwrap();
            assert_eq!(d.field("denied").and_then(Value::as_bool), Some(true));
            assert_eq!(d.str_of("why").as_deref(), Some(NOT_OPENED), "{why}");
            assert_eq!(rest / 1024, 2, "{why}: only ~/plain");
        };
        mode(0o000);
        closed("refused");
        mode(0o755);
        fs::remove_dir(h.join(PROBE)).unwrap();
        closed("not found");
        fs::write(h.join(PROBE), "").unwrap();
        closed("not a folder");
        fs::remove_file(h.join(PROBE)).unwrap();
        fs::create_dir(h.join(PROBE)).unwrap();
        // Negative control: the probe can be read.
        let (v, rest) = run(&h, &[], &Counted::default(), BIG_KB);
        assert_eq!(mb(&find(&v, "~/Documents").unwrap(), "kb"), 2);
        assert_eq!(rest / 1024, 4);
        let _ = fs::remove_dir_all(&h);
    }

    #[test]
    fn no_time_is_cut_and_not_empty() {
        let h = rig("late");
        file(h.join("a/b/x"), 1);
        let (v, _) = report(
            &h,
            &Fence::new(&h, &[]),
            &Counted::default(),
            Instant::now(),
        );
        let a = find(&v, "~/a").unwrap();
        assert_eq!(a.field("cut").and_then(Value::as_bool), Some(true), "{v:?}");
        assert_eq!(v.field("partial").and_then(Value::as_bool), Some(true));
        let _ = fs::remove_dir_all(&h);
    }
}
