//! A size cap for the files launchd opens for a daemon's `StandardOutPath` and `StandardErrorPath`
//! (`docs/history/logging-design.md` sections 4.1 and 6.4). launchd never rotates them, so a process that writes for ever
//! would fill the disk. Each daemon caps its own files with this module:
//!
//! - over the cap: copy the file to `<file>.1` (replacing the old copy), then truncate the original in place;
//! - under the cap, or no such file: do nothing.
//!
//! launchd opens these files for append. A truncate through a second `open()` therefore leaves the writer's next
//! write at the new end of the file (offset 0), with no hole. (Not verified against launchd's own source, which
//! is not public; verified with an `O_APPEND` writer in the tests below.) Bytes the daemon writes between the copy
//! and the truncate are lost. The files are not stores: `.1` keeps the last full cap of text.
//!
//! The daemon learns its paths from the environment (`BOLD_LAUNCHD_LOGS`, colon-separated, set in its plist), so a
//! test can point it at a temp directory. std only.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The environment variable that lists the files to cap, colon-separated.
pub const ENV: &str = "BOLD_LAUNCHD_LOGS";
/// A file over this many bytes is rotated.
pub const CAP_BYTES: u64 = 8 * 1024 * 1024;
/// How often a daemon looks, after the check at its start.
pub const EVERY: Duration = Duration::from_secs(600);

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Capped {
    /// No such file, or not a plain file (a symlink is never followed).
    Skipped,
    /// At or under the cap: untouched.
    Under,
    /// Copied to `<file>.1` and truncated; the number of bytes the copy holds.
    Rotated(u64),
}

/// `<file>.1`.
pub fn old_name(path: &Path) -> PathBuf {
    let mut n = path.as_os_str().to_os_string();
    n.push(".1");
    PathBuf::from(n)
}

/// The paths in `BOLD_LAUNCHD_LOGS`; empty when it is unset.
pub fn paths_from_env() -> Vec<PathBuf> {
    parse_paths(&std::env::var(ENV).unwrap_or_default())
}

pub fn parse_paths(text: &str) -> Vec<PathBuf> {
    text.split(':')
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Cap one file. The copy is made first; the original is truncated even when the copy failed (a bounded disk
/// outranks an old log), and the copy's error is returned after.
pub fn cap_file(path: &Path, cap: u64) -> io::Result<Capped> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(Capped::Skipped);
    };
    if !meta.file_type().is_file() {
        return Ok(Capped::Skipped);
    }
    if meta.len() <= cap {
        return Ok(Capped::Under);
    }
    let seen = meta.len();
    let copied = copy_head(
        path,
        &old_name(path),
        seen,
        meta.permissions().mode() & 0o7777,
    );
    // Truncate through a separate open (no O_APPEND here): the writer's append lands at offset 0 next.
    OpenOptions::new().write(true).truncate(true).open(path)?;
    copied.map(|()| Capped::Rotated(seen))
}

/// Copy the first `len` bytes of `src` over `dst` (new file mode `mode`).
fn copy_head(src: &Path, dst: &Path, len: u64, mode: u32) -> io::Result<()> {
    let mut input = File::open(src)?.take(len);
    // A symlink planted at `.1` must not be written through.
    if fs::symlink_metadata(dst).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_file(dst)?;
    }
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dst)?;
    out.set_permissions(fs::Permissions::from_mode(mode))?;
    io::copy(&mut input, &mut out)?;
    out.flush()
}

/// Cap each path; `report` gets one line per failure.
pub fn cap_all(paths: &[PathBuf], cap: u64, report: &mut dyn FnMut(String)) {
    for p in paths {
        match cap_file(p, cap) {
            Ok(Capped::Rotated(n)) => report(format!(
                "log cap: {} was {n} bytes; copied to {} and truncated",
                p.display(),
                old_name(p).display()
            )),
            Ok(_) => {}
            Err(e) => report(format!("log cap: {}: {e}", p.display())),
        }
    }
}

/// Cap the files from the environment now, then every `every` on a background thread. Returns at once. With no
/// paths it starts nothing. `report` is the daemon's own log function.
pub fn start(report: fn(String)) {
    let paths = paths_from_env();
    if paths.is_empty() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("logcap".into())
        .spawn(move || loop {
            cap_all(&paths, CAP_BYTES, &mut |m| report(m));
            std::thread::sleep(EVERY);
        });
    if let Err(e) = spawned {
        report(format!("log cap: no thread: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bp-logcap-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn append_writer(p: &Path) -> File {
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(p)
            .unwrap()
    }

    #[test]
    fn over_the_cap_the_old_bytes_move_to_dot_1_and_the_next_append_lands_at_offset_0() {
        let d = dir("over");
        let f = d.join("sup.stdout");
        let mut w = append_writer(&f); // plays launchd: one fd, O_APPEND, kept open
        w.write_all(&[b'a'; 100]).unwrap();
        assert_eq!(cap_file(&f, 64).unwrap(), Capped::Rotated(100));
        assert_eq!(fs::read(old_name(&f)).unwrap(), vec![b'a'; 100]);
        assert_eq!(fs::metadata(&f).unwrap().len(), 0);
        w.write_all(b"next\n").unwrap();
        // No hole: the file is exactly the new line, not 100 NULs plus it.
        assert_eq!(fs::read(&f).unwrap(), b"next\n");
        // A second rotation replaces the first copy.
        w.write_all(&[b'b'; 70]).unwrap();
        cap_file(&f, 64).unwrap();
        assert_eq!(fs::read(old_name(&f)).unwrap().len(), 75);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn under_the_cap_or_missing_nothing_happens() {
        let d = dir("under");
        let f = d.join("x");
        assert_eq!(cap_file(&f, 64).unwrap(), Capped::Skipped);
        fs::write(&f, [b'a'; 64]).unwrap();
        assert_eq!(cap_file(&f, 64).unwrap(), Capped::Under); // equal to the cap is under
        assert_eq!(fs::read(&f).unwrap().len(), 64);
        assert!(!old_name(&f).exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_symlink_is_not_followed_and_a_planted_dot_1_link_is_not_written_through() {
        let d = dir("link");
        let target = d.join("target");
        fs::write(&target, [b'a'; 100]).unwrap();
        let l = d.join("l");
        std::os::unix::fs::symlink(&target, &l).unwrap();
        assert_eq!(cap_file(&l, 10).unwrap(), Capped::Skipped);
        assert_eq!(fs::read(&target).unwrap().len(), 100);
        let victim = d.join("victim");
        fs::write(&victim, b"keep").unwrap();
        let f = d.join("f");
        fs::write(&f, [b'z'; 100]).unwrap();
        std::os::unix::fs::symlink(&victim, old_name(&f)).unwrap();
        cap_file(&f, 10).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(fs::read(old_name(&f)).unwrap().len(), 100);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn negative_control_a_plain_rename_leaves_the_writer_on_the_old_inode() {
        // The obvious alternative (rename to .1) does not bound anything: the open fd follows the inode.
        let d = dir("neg");
        let f = d.join("f");
        let mut w = append_writer(&f);
        w.write_all(&[b'a'; 100]).unwrap();
        fs::rename(&f, old_name(&f)).unwrap();
        w.write_all(b"more\n").unwrap();
        assert!(!f.exists(), "the writer never reopens the path");
        assert_eq!(fs::read(old_name(&f)).unwrap().len(), 105);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_process_that_writes_for_ever_stays_bounded() {
        let d = dir("loop");
        let f = d.join("f");
        let mut w = append_writer(&f);
        let mut worst = 0;
        for _ in 0..1000 {
            w.write_all(&[b'x'; 50]).unwrap();
            cap_all(std::slice::from_ref(&f), 1000, &mut |_| {});
            worst = worst.max(fs::metadata(&f).unwrap().len());
        }
        assert!(worst <= 1050, "worst {worst}");
        assert!(fs::metadata(old_name(&f)).unwrap().len() <= 1050);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_env_list_splits_on_colons_and_keeps_spaces() {
        assert_eq!(
            parse_paths("/a b/c::/d"),
            vec![PathBuf::from("/a b/c"), PathBuf::from("/d")]
        );
        assert!(parse_paths("").is_empty());
    }
}
