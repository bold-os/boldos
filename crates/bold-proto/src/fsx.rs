//! Atomic file writes (std only): a temp file beside the target, then a rename, so a reader never sees half a file.
//! The one write the supervisor, the CLI, the guest link and the root helper's `store` use. The lifeboat keeps its own
//! (it stays small and allocation-free on its write path).

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP: AtomicU64 = AtomicU64::new(0);

/// A temp name beside `dst` that no other write of this process uses: `<dst stem>.tmp-<pid>-<n>`.
pub fn tmp_beside(dst: &Path) -> PathBuf {
    dst.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        TMP.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Write `bytes` over `dst` through `tmp`:
/// 1. remove a stale `tmp` (a crash can leave one), then create it new (`O_EXCL`: a link planted there is not
///    followed), with exactly `mode` (the umask may clear bits at create);
/// 2. write, and `fsync` when `sync` is set;
/// 3. `check(tmp)` (a chown, a lint): an error stops the write;
/// 4. rename over `dst`.
///
/// On any error the temp file is removed, so a full disk does not fill up with temp files.
pub fn replace_via(
    tmp: &Path,
    dst: &Path,
    bytes: &[u8],
    mode: u32,
    sync: bool,
    check: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let _ = std::fs::remove_file(tmp);
    let r = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(tmp)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(bytes)?;
        if sync {
            f.sync_all()?;
        }
        drop(f);
        check(tmp)?;
        std::fs::rename(tmp, dst)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    r
}

/// `replace_via` with a temp name of its own (`tmp_beside`) and no check.
pub fn write_atomic(dst: &Path, bytes: &[u8], mode: u32, sync: bool) -> io::Result<()> {
    replace_via(&tmp_beside(dst), dst, bytes, mode, sync, |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bold-fsx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn names(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_write_replaces_the_file_with_the_exact_mode_and_leaves_no_temp() {
        let d = tmp_dir("ok");
        let f = d.join("a.json");
        std::fs::write(&f, "old").unwrap();
        write_atomic(&f, b"new", 0o640, true).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o640);
        assert_eq!(names(&d), ["a.json"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_check_or_a_taken_temp_name_keeps_the_old_file() {
        let d = tmp_dir("fail");
        let f = d.join("a.json");
        std::fs::write(&f, "old").unwrap();
        let t = d.join(".a.json.new");
        let e = replace_via(&t, &f, b"new", 0o644, false, |_| {
            Err(io::Error::other("lint"))
        });
        assert!(e.is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "old");
        assert_eq!(names(&d), ["a.json"], "the temp file is removed");
        // A directory in the temp name's place: the write fails, nothing is followed or removed.
        std::fs::create_dir(&t).unwrap();
        assert!(replace_via(&t, &f, b"new", 0o644, false, |_| Ok(())).is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "old");
        // A stale temp file (a crash) is replaced.
        std::fs::remove_dir(&t).unwrap();
        std::fs::write(&t, "stale").unwrap();
        replace_via(&t, &f, b"new", 0o644, false, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        assert_eq!(names(&d), ["a.json"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
