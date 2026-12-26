//! Cargo target dirs (`docs/parts/disk.md`, "Cargo target dirs"): found by proof, never by a `Cargo.toml` beside them,
//! so a custom `CARGO_TARGET_DIR` (`.state-target`, a dir outside the project) is found too. Runs in the disk worker,
//! as the owner.
//!
//! - **Proof.** A `CACHEDIR.TAG` that is a regular file, starts with the 43-byte signature of the spec and says
//!   "created by cargo", plus `.rustc_info.json` or a profile dir that holds a cargo lock file. Without the tag (cargo
//!   tags only a dir it creates itself): `.rustc_info.json` plus a profile dir with a fingerprint dir, in the layout
//!   before cargo 1.100 (`<profile>/.fingerprint`) or after it (`<profile>/build/<pkg>/<hash>/fingerprint`).
//! - **Busy.** Cargo holds an exclusive or shared `flock` on its lock files while it builds, and never deletes them, so
//!   only the lock state counts. `hold` tries an exclusive, non-blocking lock on every `.cargo-lock`,
//!   `.cargo-build-lock` and `.cargo-artifact-lock` down to `LOCK_DEPTH`: any lock it cannot take means "in use". The
//!   locks stay held through the delete, so a cargo that starts meanwhile waits ("Blocking waiting for file lock").
//! - **Idle.** The newest mtime of the markers cargo writes when it builds (the profile dirs, the fingerprint and
//!   incremental dirs one level in, `.rustc_info.json`, the lock files), and of the owning git worktree's `index` and
//!   `HEAD`. Never atime: on APFS it is not updated on read.
//! - **Delete.** `incremental/` alone (the cheap step), or the whole dir: renamed aside in the same parent
//!   (`<name>.bold-reap-<pid>-<n>`) while the locks are held, then removed. A new cargo builds a fresh dir.
//!
//! No symbolic link is followed and no walk leaves the volume of the dir. File locks come from std
//! (`File::try_lock`, `flock(LOCK_EX | LOCK_NB)` on macOS): no new unsafe code.

use crate::diskbase::{mtime, real_dir, regular};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The first 43 bytes of a valid `CACHEDIR.TAG` (https://bford.info/cachedir/).
pub const TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// The line cargo writes after the signature (`cargo-util`, `paths.rs`).
const CARGO_TAG_LINE: &str = "created by cargo";
/// The lock files cargo takes in a target or build dir (1.96 and later use all three).
pub const LOCK_NAMES: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
/// How deep `hold` looks for lock files: `<dir>/<profile>/.cargo-lock` is depth 2, `<dir>/<triple>/<profile>/...` 3.
const LOCK_DEPTH: usize = 3;
/// The most entries one marker or lock walk reads; past it the walk stops (the dir is then treated as in use).
const WALK_CAP: usize = 50_000;
/// The suffix of a dir renamed aside for its delete.
pub const REAP_MARK: &str = ".bold-reap-";

/// What a `CACHEDIR.TAG` in a dir says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    /// No tag, or one that is not a regular file with the signature.
    None,
    /// A valid tag written by cargo.
    Cargo,
    /// A valid tag written by another tool (pytest, mypy, ruff, Gradle, uv, ...).
    Other,
}

/// Open a regular file without following a link in its last component.
fn open_nofollow(p: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits() | nix::fcntl::OFlag::O_NONBLOCK.bits())
        .open(p)
}

/// The tag of `dir`: the spec asks for a regular file whose first 43 bytes are the signature.
pub fn tag(dir: &Path) -> Tag {
    let p = dir.join("CACHEDIR.TAG");
    if !regular(&p) {
        return Tag::None;
    }
    let Ok(f) = open_nofollow(&p) else {
        return Tag::None;
    };
    let mut head = Vec::new();
    if f.take(512).read_to_end(&mut head).is_err() || !head.starts_with(TAG_SIGNATURE) {
        return Tag::None;
    }
    if String::from_utf8_lossy(&head).contains(CARGO_TAG_LINE) {
        Tag::Cargo
    } else {
        Tag::Other
    }
}

/// The subdirs of `dir` (no links), at most `cap`.
fn subdirs(dir: &Path, cap: usize) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .take(cap)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

fn has_lock(p: &Path) -> bool {
    LOCK_NAMES.iter().any(|n| regular(&p.join(n)))
}

/// A fingerprint dir in either layout: `<profile>/.fingerprint` (before 1.100) or `<profile>/build/*/*/fingerprint`.
fn has_fingerprint(p: &Path) -> bool {
    if real_dir(&p.join(".fingerprint")).is_some() {
        return true;
    }
    subdirs(&p.join("build"), 2000)
        .iter()
        .flat_map(|pkg| subdirs(pkg, 64))
        .any(|h| real_dir(&h.join("fingerprint")).is_some())
}

/// The profile dirs of a target dir: `<dir>/<profile>` and `<dir>/<triple>/<profile>` that hold a cargo lock file or
/// a fingerprint dir.
pub fn profiles(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in subdirs(dir, 512) {
        if has_lock(&d) || real_dir(&d.join(".fingerprint")).is_some() {
            out.push(d);
        } else {
            out.extend(
                subdirs(&d, 64)
                    .into_iter()
                    .filter(|x| has_lock(x) || real_dir(&x.join(".fingerprint")).is_some()),
            );
        }
    }
    out
}

/// How `dir` was proved a cargo target (or build) dir, or None. Cheap for a dir that is none: two `lstat`s.
pub fn proof(dir: &Path) -> Option<&'static str> {
    let info = regular(&dir.join(".rustc_info.json"));
    let t = tag(dir);
    if !info && t != Tag::Cargo {
        return None;
    }
    let profs = profiles(dir);
    match t {
        Tag::Cargo if info => Some("cargo tag and .rustc_info.json"),
        Tag::Cargo if profs.iter().any(|p| has_lock(p)) => Some("cargo tag and a cargo lock file"),
        _ if info && profs.iter().any(|p| has_fingerprint(p)) => {
            Some("no tag: .rustc_info.json and a fingerprint dir")
        }
        _ => None,
    }
}

/// Is `git` (an entry named `.git` in the target dir `dir`) an empty repository that a build script made? Some crates
/// run `git init` on the sources they copy to `OUT_DIR`, to patch them (`btls-sys`, `boring-sys`). It must be in a
/// `build/…/out/` of the target dir and hold only what `git init` writes: no object, no ref, no index, no log. Anything
/// else, or a folder that cannot be read, is somebody's git data.
pub fn made_by_a_build(dir: &Path, git: &Path) -> bool {
    const INIT: [&str; 8] = [
        "HEAD",
        "branches",
        "config",
        "description",
        "hooks",
        "info",
        "objects",
        "refs",
    ];
    let Ok(rel) = git.strip_prefix(dir) else {
        return false;
    };
    let parts: Vec<_> = rel.iter().collect();
    let build = parts.iter().position(|p| *p == "build");
    let in_out = build.is_some_and(|b| {
        // `build/<pkg>-<hash>/out/` before cargo 1.100, `build/<pkg>/<hash>/out/` from it on.
        [b + 2, b + 3]
            .iter()
            .any(|o| parts.get(*o).is_some_and(|p| *p == "out"))
    });
    let only_init = fs::read_dir(git)
        .is_ok_and(|mut rd| rd.all(|e| e.is_ok_and(|e| INIT.iter().any(|n| e.file_name() == *n))));
    in_out
        && real_dir(git).is_some()
        && only_init
        && no_file(&git.join("objects"))
        && no_file(&git.join("refs"))
}

/// Does `dir` hold folders only, all of them read?
fn no_file(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut rd| {
        rd.all(|e| e.is_ok_and(|e| e.file_type().is_ok_and(|t| t.is_dir()) && no_file(&e.path())))
    })
}

/// A dir that a delete renamed aside and did not finish removing.
pub fn is_reap_leftover(name: &str) -> bool {
    name.contains(REAP_MARK)
}

/// The lock files under `dir`, down to `LOCK_DEPTH`, on its volume, no link followed. Err when the walk could not
/// read a dir or reached its cap: then the dir counts as in use.
pub fn lock_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let top = real_dir(dir).ok_or("not a dir")?;
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    let mut n = 0usize;
    while let Some((d, depth)) = stack.pop() {
        let rd = fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        for e in rd {
            let e = e.map_err(|e| e.to_string())?;
            n += 1;
            if n > WALK_CAP {
                return Err(format!("more than {WALK_CAP} entries near the top"));
            }
            let Ok(m) = e.metadata() else { continue };
            if m.dev() != top.dev() {
                continue;
            }
            let name = e.file_name();
            if m.file_type().is_file() && LOCK_NAMES.iter().any(|l| name == *l) {
                out.push(e.path());
            } else if m.is_dir() && depth + 1 < LOCK_DEPTH {
                stack.push((e.path(), depth + 1));
            }
        }
    }
    Ok(out)
}

/// The locks of a target dir, held exclusively. Dropping it releases them.
#[derive(Debug)]
pub struct Held {
    pub files: Vec<File>,
}

/// Take every cargo lock under `dir` exclusively, without waiting. Err names the first lock another process holds (a
/// build, `cargo check` from an editor) or why the probe could not tell: either way the dir is in use.
pub fn hold(dir: &Path) -> Result<Held, String> {
    let mut files = Vec::new();
    for p in lock_files(dir)? {
        let f = open_nofollow(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        match f.try_lock() {
            Ok(()) => files.push(f),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(format!("cargo is using it ({} is locked)", p.display()))
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("{}: the lock probe failed: {e}", p.display()))
            }
        }
    }
    Ok(Held { files })
}

/// The newest mtime of the dir itself and its entries, one level (no links followed), at most `cap` entries.
fn newest_shallow(dir: &Path, cap: usize) -> u64 {
    let mut t = mtime(dir);
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten().take(cap) {
            if let Ok(m) = e.metadata() {
                t = t.max(m.mtime().max(0) as u64);
            }
        }
    }
    t
}

/// The `index` and `HEAD` of the git worktree that holds `dir` (`owning_worktree`): in its `.git` dir, or in the dir its
/// `.git` file names (`gitdir: <path>`), as a linked worktree has.
fn owning_git(dir: &Path, home: &Path) -> Vec<PathBuf> {
    let gitdir = || {
        let (wt, linked) = owning_worktree(dir, home)?;
        let g = wt.join(".git");
        if !linked {
            return real_dir(&g).map(|_| g);
        }
        let mut text = String::new();
        let f = open_nofollow(&g).ok()?;
        f.take(4096).read_to_string(&mut text).ok()?;
        // An absolute path replaces the worktree's.
        Some(wt.join(text.trim().strip_prefix("gitdir:")?.trim()))
    };
    gitdir().map_or(Vec::new(), |g| vec![g.join("index"), g.join("HEAD")])
}

/// The git worktree that holds `dir` (the first `.git` above it, below `home`): its folder, and whether it is a linked
/// worktree (a `.git` file) rather than a main one (a `.git` dir).
pub fn owning_worktree(dir: &Path, home: &Path) -> Option<(PathBuf, bool)> {
    for a in dir.ancestors().skip(1) {
        if a == home || !a.starts_with(home) {
            return None;
        }
        if let Ok(m) = fs::symlink_metadata(a.join(".git")) {
            return Some((a.to_path_buf(), m.file_type().is_file()));
        }
    }
    None
}

/// The newest mtime of the owning git worktree's `index` and `HEAD` (0 with no git above `dir`, below `home`).
pub fn worktree_mtime(dir: &Path, home: &Path) -> u64 {
    owning_git(dir, home)
        .iter()
        .map(|p| mtime(p))
        .max()
        .unwrap_or(0)
}

/// When the dir was made (its birth time), in seconds since the epoch, or None.
pub fn created(dir: &Path) -> Option<u64> {
    let t = fs::symlink_metadata(dir).ok()?.created().ok()?;
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Was `p` removed: it is not there, and the nearest folder above it that is there is under `home`. Any other answer is
/// "not known": a drive that is not connected, a link that leads nowhere now, a folder that cannot be read.
fn removed(p: &Path, home: &Path) -> bool {
    for a in p.ancestors() {
        match fs::symlink_metadata(a) {
            Ok(_) => return a != p && fs::canonicalize(a).is_ok_and(|real| real.starts_with(home)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

/// Is there a file somewhere under `dir`?
fn has_file(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten().any(|e| match e.file_type() {
            Ok(t) if t.is_dir() => has_file(&e.path()),
            Ok(t) => t.is_file(),
            Err(_) => false,
        })
    })
}

/// Why the git worktree that holds `dir` is gone, or None (no git above it, it is alive, or the files cannot tell).
/// Gone: the `.git` file names a git dir that was removed (`removed`; the worktree's folder was kept), or `HEAD` names a
/// branch that no longer exists (deleted after a merge). Read from the files, no git run. A detached `HEAD` is alive.
/// Only a repository that has another branch proves that this one is gone: one with no commit yet has none, and the refs
/// of the reftable format are not read here.
pub fn orphan(dir: &Path, home: &Path) -> Option<String> {
    let files = owning_git(dir, home);
    let head = files.get(1)?;
    let gitdir = head.parent()?;
    if removed(gitdir, home) {
        return Some(format!(
            "its worktree's git dir {} is gone",
            gitdir.display()
        ));
    }
    let f = open_nofollow(head).ok()?;
    let mut text = String::new();
    f.take(4096).read_to_string(&mut text).ok()?;
    let branch = text.trim().strip_prefix("ref:")?.trim().to_string();
    // A linked worktree keeps its refs in the common dir (`commondir`, relative to its git dir).
    let common = fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .map(|c| {
            let c = PathBuf::from(c.trim());
            if c.is_absolute() {
                c
            } else {
                gitdir.join(c)
            }
        })
        .unwrap_or_else(|| gitdir.to_path_buf());
    // The ref's file. A folder in its place is no ref (`x` was deleted, `x/y` is there).
    for d in [common.as_path(), gitdir] {
        match fs::symlink_metadata(d.join(&branch)) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    let packed = match fs::read_to_string(common.join("packed-refs")) {
        Ok(p) => p,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    let mut names = packed.lines().filter_map(|l| l.split_whitespace().nth(1));
    if names.clone().any(|n| n == branch)
        || fs::symlink_metadata(common.join("reftable")).is_ok()
        || !(names.any(|n| n.starts_with("refs/heads/")) || has_file(&common.join("refs/heads")))
    {
        return None;
    }
    Some(format!("its branch {branch} is gone"))
}

/// When the dir was last used for a build, in seconds since the epoch: the newest mtime of the dir,
/// `.rustc_info.json`, each profile dir's lock files and `deps`, `build`, `.fingerprint` and `incremental` one level
/// in (`build/<pkg>/*` too), and the owning worktree's `index` and `HEAD`. Not a profile dir's own mtime: removing
/// its `incremental/` changes it.
pub fn last_used(dir: &Path, home: &Path) -> u64 {
    let mut t = mtime(dir).max(mtime(&dir.join(".rustc_info.json")));
    for p in profiles(dir) {
        // Not the profile dir's own mtime: removing its `incremental/` (BoldOS's cheap step) changes it.
        for l in LOCK_NAMES {
            t = t.max(mtime(&p.join(l)));
        }
        t = t.max(mtime(&p.join("deps")));
        for sub in [".fingerprint", "incremental", "build"] {
            t = t.max(newest_shallow(&p.join(sub), WALK_CAP));
        }
        for pkg in subdirs(&p.join("build"), 4000) {
            t = t.max(newest_shallow(&pkg, 64));
        }
    }
    for g in owning_git(dir, home) {
        t = t.max(mtime(&g));
    }
    t
}

/// The `incremental` dirs of a target dir (one per profile that has one).
pub fn incremental(dir: &Path) -> Vec<PathBuf> {
    profiles(dir)
        .into_iter()
        .map(|p| p.join("incremental"))
        .filter(|p| real_dir(p).is_some())
        .collect()
}

/// Rename `dir` aside in its own parent, then remove it. Call it with the locks held (`hold`). Err, with why: nothing was
/// removed (None: the rename failed), or the removal stopped part way (the leftover's path; the next scan finds it by its
/// name).
pub fn reap(dir: &Path) -> Result<(), (String, Option<PathBuf>)> {
    let whole = |why: &str| (why.to_string(), None);
    let parent = dir.parent().ok_or_else(|| whole("no parent"))?;
    let name = dir
        .file_name()
        .ok_or_else(|| whole("no name"))?
        .to_string_lossy()
        .into_owned();
    let mut aside = None;
    for n in 0..100u32 {
        let p = parent.join(format!("{name}{REAP_MARK}{}-{n}", std::process::id()));
        if fs::symlink_metadata(&p).is_err() {
            aside = Some(p);
            break;
        }
    }
    let aside = aside.ok_or_else(|| whole("no free name to rename it aside"))?;
    fs::rename(dir, &aside).map_err(|e| whole(&format!("rename aside: {e}")))?;
    fs::remove_dir_all(&aside)
        .map_err(|e| (format!("{} left after: {e}", aside.display()), Some(aside)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bh-cargo-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::canonicalize(&d).unwrap()
    }

    const CARGO_TAG: &str =
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag \
                             created by cargo.\n# For information about cache directory tags see \
                             https://bford.info/cachedir/\n";

    /// The proofs, each with its negative control: a tag alone, a symlinked tag, a bad signature, another tool's tag
    /// and a `.rustc_info.json` alone are no proof; the old and the 1.100 fingerprint layouts both prove an untagged
    /// dir.
    #[test]
    fn a_target_dir_is_proved_by_its_tag_or_its_fingerprints() {
        let root = tmp("proof");
        let t = root.join("t");
        fs::create_dir_all(t.join("debug")).unwrap();
        fs::write(t.join("CACHEDIR.TAG"), CARGO_TAG).unwrap();
        assert_eq!(tag(&t), Tag::Cargo);
        assert_eq!(proof(&t), None, "a tag alone is no proof");
        fs::write(t.join("debug/.cargo-lock"), "").unwrap();
        assert_eq!(proof(&t), Some("cargo tag and a cargo lock file"));
        fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        assert_eq!(proof(&t), Some("cargo tag and .rustc_info.json"));
        // A symlinked tag is not a tag (the spec: a regular file).
        let l = root.join("l");
        fs::create_dir_all(l.join("debug")).unwrap();
        fs::write(root.join("real.tag"), CARGO_TAG).unwrap();
        std::os::unix::fs::symlink(root.join("real.tag"), l.join("CACHEDIR.TAG")).unwrap();
        fs::write(l.join("debug/.cargo-lock"), "").unwrap();
        assert_eq!(tag(&l), Tag::None);
        assert_eq!(proof(&l), None);
        // Another tool's tag, a wrong signature.
        let o = root.join("o");
        fs::create_dir_all(&o).unwrap();
        fs::write(
            o.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# pytest\n",
        )
        .unwrap();
        assert_eq!(tag(&o), Tag::Other);
        fs::write(
            o.join("CACHEDIR.TAG"),
            "Signature: 0000\n# created by cargo\n",
        )
        .unwrap();
        assert_eq!(tag(&o), Tag::None);
        // Untagged: .rustc_info.json alone is no proof; a fingerprint dir in either layout is.
        let u = root.join("u");
        fs::create_dir_all(u.join("debug")).unwrap();
        fs::write(u.join(".rustc_info.json"), "{}").unwrap();
        assert_eq!(proof(&u), None);
        fs::create_dir_all(u.join("debug/.fingerprint/x-1")).unwrap();
        assert!(proof(&u).unwrap().starts_with("no tag"));
        let v = root.join("v");
        fs::create_dir_all(v.join("debug/build/serde/0123abcd/fingerprint")).unwrap();
        fs::write(v.join("debug/.cargo-build-lock"), "").unwrap();
        fs::write(v.join(".rustc_info.json"), "{}").unwrap();
        assert!(proof(&v).unwrap().starts_with("no tag"), "{:?}", proof(&v));
        let _ = fs::remove_dir_all(&root);
    }

    /// A lock another open file holds is seen (the probe fails, the dir is in use); a free one is taken and held.
    /// An empty repository in a build script's `out/` is build output, in both layouts. One with anything in it, one in
    /// another place, a `.git` file, and one that cannot be read are git data.
    #[test]
    fn only_an_empty_repository_in_a_build_scripts_out_dir_is_build_output() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("made");
        let init = |rel: &str| {
            let g = d.join(rel).join(".git");
            for x in ["objects/pack", "objects/info", "refs/heads", "info"] {
                fs::create_dir_all(g.join(x)).unwrap();
            }
            for x in ["HEAD", "config", "description", "info/exclude"] {
                fs::write(g.join(x), "x").unwrap();
            }
            g
        };
        let old = init("debug/build/btls-sys-0a1b/out/boringssl");
        let new = init("x86_64-apple-darwin/release/build/btls-sys/0a1b/out/boringssl");
        assert!(made_by_a_build(&d, &old) && made_by_a_build(&d, &new));
        assert!(!made_by_a_build(&d, &init("debug/work")));
        assert!(!made_by_a_build(&d, &init("debug/build/out")));
        for (n, x) in [
            "refs/heads/main",
            "objects/ab/cd",
            "index",
            "packed-refs",
            "logs/HEAD",
        ]
        .iter()
        .enumerate()
        {
            let g = init(&format!("debug/build/p{n}/out/src"));
            assert!(made_by_a_build(&d, &g));
            fs::create_dir_all(g.join(x).parent().unwrap()).unwrap();
            fs::write(g.join(x), "x").unwrap();
            assert!(!made_by_a_build(&d, &g), "{x}");
        }
        let f = d.join("debug/build/q/out/src/.git");
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, "gitdir: /x").unwrap();
        assert!(!made_by_a_build(&d, &f));
        let mode =
            |m| fs::set_permissions(old.join("refs"), fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        assert!(!made_by_a_build(&d, &old));
        mode(0o755);
    }

    #[test]
    fn a_held_lock_makes_the_dir_in_use() {
        let root = tmp("lock");
        let t = root.join("t");
        fs::create_dir_all(t.join("debug")).unwrap();
        fs::create_dir_all(t.join("aarch64-apple-darwin/release")).unwrap();
        for p in [
            "debug/.cargo-lock",
            "aarch64-apple-darwin/release/.cargo-artifact-lock",
        ] {
            fs::write(t.join(p), "").unwrap();
        }
        let h = hold(&t).unwrap();
        assert_eq!(h.files.len(), 2);
        // While we hold them, a second probe sees them in use; released, they are free again.
        assert!(hold(&t).unwrap_err().contains("is locked"));
        drop(h);
        let other =
            File::open(t.join("aarch64-apple-darwin/release/.cargo-artifact-lock")).unwrap();
        other.lock_shared().unwrap();
        assert!(hold(&t).unwrap_err().contains("cargo-artifact-lock"));
        drop(other);
        // Another test's fork can hold a copy of the descriptor until its exec closes it: wait a little.
        let mut again = hold(&t);
        for _ in 0..100 {
            if again.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            again = hold(&t);
        }
        assert!(again.is_ok(), "{again:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The nearest `.git` above a dir, below home, is its worktree's: a main one's folder or a linked one's file. A link
    /// or a file that names no git dir gives no `index` and no `HEAD`, and the search does not go on above it.
    #[test]
    fn the_nearest_git_above_a_dir_is_its_worktrees() {
        let root = tmp("nearest");
        let home = root.join("home");
        let main = home.join("repo");
        let sub = main.join("sub");
        let t = sub.join("target");
        fs::create_dir_all(&t).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/index"), "").unwrap();
        assert_eq!(owning_worktree(&t, &home), None, "above home");
        assert_eq!(worktree_mtime(&t, &home), 0);
        fs::create_dir_all(main.join(".git")).unwrap();
        fs::write(main.join(".git/index"), "").unwrap();
        assert_eq!(owning_worktree(&t, &home), Some((main.clone(), false)));
        assert_eq!(
            worktree_mtime(&t, &home),
            mtime(&main.join(".git/index")),
            "a main worktree"
        );
        let g = sub.join(".git");
        fs::write(&g, "gitdir: ../.git\n").unwrap();
        assert_eq!(owning_worktree(&t, &home), Some((sub.clone(), true)));
        assert!(worktree_mtime(&t, &home) > 0, "a relative gitdir");
        fs::write(&g, "no git dir\n").unwrap();
        assert_eq!(worktree_mtime(&t, &home), 0);
        fs::remove_file(&g).unwrap();
        std::os::unix::fs::symlink(main.join(".git"), &g).unwrap();
        assert_eq!(owning_worktree(&t, &home), Some((sub, false)));
        assert_eq!(worktree_mtime(&t, &home), 0, "a link");
        let _ = fs::remove_dir_all(&root);
    }

    /// Idle follows the markers and the owning worktree's index; a reap removes the dir and leaves no leftover.
    #[test]
    fn idle_reads_the_markers_and_the_worktree_index() {
        let root = tmp("idle");
        let home = root.clone();
        let wt = root.join("git/repo-wt/lane");
        let gitdir = root.join("git/repo/.git/worktrees/lane");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(wt.join(".state-target/debug/.fingerprint/a-1")).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(gitdir.join("index"), "").unwrap();
        fs::write(gitdir.join("HEAD"), "").unwrap();
        let t = wt.join(".state-target");
        fs::write(t.join("debug/.cargo-lock"), "").unwrap();
        fs::write(t.join("debug/big"), vec![0u8; 4096]).unwrap();
        let st = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("find . -exec touch -h -t 202001010000 {} +")
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(st.success());
        let old = last_used(&t, &home);
        assert!(old < 1_600_000_000, "{old}");
        // A commit in the worktree (its index changes) makes the target recent.
        fs::write(gitdir.join("index"), "x").unwrap();
        assert!(last_used(&t, &home) > old);
        // The branch is gone (no ref, none packed, and the repository has another): an orphan. With its ref back, alive;
        // with its git dir gone, an orphan.
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/lane\n").unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        fs::create_dir_all(root.join("git/repo/.git/refs/heads")).unwrap();
        fs::write(root.join("git/repo/.git/refs/heads/main"), "abc\n").unwrap();
        assert!(orphan(&t, &home).unwrap().contains("refs/heads/lane"));
        fs::write(
            root.join("git/repo/.git/packed-refs"),
            "abc refs/heads/lane\n",
        )
        .unwrap();
        assert_eq!(orphan(&t, &home), None);
        fs::remove_file(root.join("git/repo/.git/packed-refs")).unwrap();
        fs::write(root.join("git/repo/.git/refs/heads/lane"), "abc\n").unwrap();
        assert_eq!(orphan(&t, &home), None);
        let no_dir = root.join("git/repo/.git/worktrees/removed");
        fs::write(wt.join(".git"), format!("gitdir: {}\n", no_dir.display())).unwrap();
        assert!(orphan(&t, &home).unwrap().contains("is gone"));
        let held = hold(&t).unwrap();
        reap(&t).unwrap();
        drop(held);
        assert!(!t.exists());
        let left: Vec<_> = fs::read_dir(&wt)
            .unwrap()
            .flatten()
            .filter(|e| is_reap_leftover(&e.file_name().to_string_lossy()))
            .collect();
        assert!(left.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// A worktree is alive while its git dir may only be away: outside home (a drive that is not connected), behind a
    /// link that leads nowhere now, or not readable. One that is missing under home is gone.
    #[test]
    fn a_worktree_whose_repository_is_away_is_not_gone() {
        let root = tmp("away");
        let home = root.join("home");
        let wt = home.join("git/lane");
        let t = wt.join("target");
        fs::create_dir_all(&t).unwrap();
        let at = |gitdir: &str| {
            fs::write(wt.join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
            orphan(&t, &home)
        };
        let away = root.join("Volumes/disk/repo/.git/worktrees/lane");
        assert_eq!(at(&away.to_string_lossy()), None);
        assert_eq!(
            at("../../../Volumes/disk/repo/.git/worktrees/lane"),
            None,
            "a relative path that leaves home"
        );
        std::os::unix::fs::symlink(root.join("Volumes/disk"), home.join("ext")).unwrap();
        let linked = home.join("ext/repo/.git/worktrees/lane");
        assert_eq!(at(&linked.to_string_lossy()), None);
        let shut = home.join("shut");
        fs::create_dir_all(shut.join("lane")).unwrap();
        let mode = |m| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&shut, fs::Permissions::from_mode(m)).unwrap();
        };
        mode(0o000);
        let unread = at(&shut.join("lane").to_string_lossy());
        mode(0o755);
        assert_eq!(unread, None);
        assert!(at(&home.join("repo/.git/worktrees/lane").to_string_lossy()).is_some());
        assert!(at("../repo/.git/worktrees/lane").is_some());
        let _ = fs::remove_dir_all(&root);
    }

    /// Only a repository whose branches can be read, and that has one, proves that the branch in `HEAD` is gone: not one
    /// with no commit yet, not one in the reftable format, not one whose `packed-refs` cannot be read.
    #[test]
    fn a_project_with_no_commit_yet_or_with_reftable_refs_is_not_gone() {
        let root = tmp("unborn");
        let git = root.join("new/.git");
        let t = root.join("new/target");
        fs::create_dir_all(&t).unwrap();
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(orphan(&t, &root), None, "no commit yet");
        fs::write(git.join("packed-refs"), "# pack-refs\nabc refs/tags/v1\n").unwrap();
        assert_eq!(orphan(&t, &root), None, "a tag is no branch");
        // A branch, loose (also in a folder) or packed: now the one that HEAD names is gone.
        fs::create_dir_all(git.join("refs/heads/feat")).unwrap();
        fs::write(git.join("refs/heads/feat/x"), "abc\n").unwrap();
        assert!(orphan(&t, &root).is_some());
        fs::remove_dir_all(git.join("refs/heads/feat")).unwrap();
        fs::write(git.join("packed-refs"), "abc refs/heads/other\n").unwrap();
        assert!(orphan(&t, &root).is_some());
        fs::create_dir(git.join("reftable")).unwrap();
        assert_eq!(orphan(&t, &root), None, "reftable");
        fs::remove_dir(git.join("reftable")).unwrap();
        fs::write(git.join("refs/heads/other"), "abc\n").unwrap();
        fs::remove_file(git.join("packed-refs")).unwrap();
        fs::create_dir(git.join("packed-refs")).unwrap();
        assert_eq!(orphan(&t, &root), None, "packed-refs cannot be read");
        let _ = fs::remove_dir_all(&root);
    }
}
