//! The one fast way the disk worker reads folders (`docs/parts/disk.md`, "How fast it is"): many files for each system
//! call (`dua_core::read_dir`, macOS's `getattrlistbulk`), and several folders at the same time.
//!
//! `list` reads one folder. `each` hands the folders of a walk to threads. What to enter and what to count stays with the
//! caller, so each walk keeps its own rules (the fence, other volumes, folders not to open).

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::UNIX_EPOCH;

/// The most threads of one walk. More do not help: the time goes to the kernel (measured on 18 cores, 2026-12-26).
const THREADS: usize = 8;
/// A walk stays on the caller's thread until this many folders wait: most places are small, and a thread costs more.
const SPREAD: usize = 32;

/// What a walk needs to know of an entry, as `lstat` says it (no link followed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub dir: bool,
    pub file: bool,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    /// Allocated, not the length.
    pub bytes: u64,
    /// Seconds since the epoch, 0 for a time before it.
    pub mtime: u64,
    /// `st_flags`.
    pub flags: u32,
}

impl Meta {
    /// The device and the inode: which file it is.
    pub fn id(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}

/// The entries of `dir`, each with its name. The outer error: the folder could not be opened. An inner one: an entry could
/// not be read, or the listing broke off. Both keep the OS error code.
pub fn list(
    dir: &Path,
) -> io::Result<impl Iterator<Item = io::Result<(OsString, Meta)>> + use<'_>> {
    let entries = dua_core::read_dir(dir, dua_core::Options::default()).map_err(|e| plain(&e))?;
    Ok(entries.map(|e| {
        let e = e.map_err(|e| plain(&e))?;
        let m = e
            .metadata
            .unwrap_or_else(|| Err(io::Error::other("an entry with no metadata")))?;
        let since = m.modified()?.duration_since(UNIX_EPOCH);
        let meta = Meta {
            dir: e.file_type.is_dir(),
            file: e.file_type.is_file(),
            dev: m.dev(),
            ino: m.ino(),
            nlink: m.nlink(),
            bytes: m.allocated_size(),
            mtime: since.map_or(0, |d| d.as_secs()),
            flags: m.flags(),
        };
        Ok((e.file_name, meta))
    }))
}

/// The OS error itself: callers tell "refused" and "gone" by it.
fn plain(e: &dua_core::Error) -> io::Error {
    let e = e.io_error();
    e.raw_os_error().map_or_else(
        || io::Error::new(e.kind(), e.to_string()),
        io::Error::from_raw_os_error,
    )
}

/// The jobs that wait, and how many are being done (each can add more).
struct Jobs<T> {
    wait: Vec<T>,
    busy: usize,
}

/// Do every job of `jobs` and those each one adds to its list. The first job of `jobs` is taken first, and what a job adds
/// before the rest. Each thread keeps its own `S`; the answer has them all, in no order, so the caller's sum must not
/// depend on it. A job that has nothing to do (the time is over) only returns.
pub fn each<T: Send, S: Default + Send>(
    mut jobs: Vec<T>,
    visit: impl Fn(&mut S, T, &mut Vec<T>) + Sync,
) -> Vec<S> {
    jobs.reverse();
    let mut first = S::default();
    while jobs.len() < SPREAD {
        let Some(job) = jobs.pop() else {
            return vec![first];
        };
        visit(&mut first, job, &mut jobs);
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(THREADS));
    let state = Mutex::new(Jobs {
        wait: jobs,
        busy: 0,
    });
    let more = Condvar::new();
    let run = |mut sum: S| {
        let mut new = Vec::new();
        let mut at = crate::lock(&state);
        loop {
            if let Some(job) = at.wait.pop() {
                at.busy += 1;
                drop(at);
                // Counts itself out also when `visit` panics: the other threads must not wait for it for ever.
                let busy = Busy(&state, &more);
                visit(&mut sum, job, &mut new);
                at = busy.done(&mut new);
            } else if at.busy == 0 {
                return sum;
            } else {
                at = more
                    .wait(at)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    };
    std::thread::scope(|sc| {
        let others: Vec<_> = (1..threads)
            .map(|_| sc.spawn(|| run(S::default())))
            .collect();
        let mut sums = vec![run(first)];
        for t in others {
            match t.join() {
                Ok(s) => sums.push(s),
                Err(p) => std::panic::resume_unwind(p),
            }
        }
        sums
    })
}

/// One job that is being done.
struct Busy<'a, T>(&'a Mutex<Jobs<T>>, &'a Condvar);

impl<'a, T> Busy<'a, T> {
    /// The job is done and added `new`.
    fn done(self, new: &mut Vec<T>) -> std::sync::MutexGuard<'a, Jobs<T>> {
        let (state, more) = (self.0, self.1);
        std::mem::forget(self);
        let mut at = crate::lock(state);
        at.busy -= 1;
        at.wait.append(new);
        // This thread takes one of them itself.
        if at.busy == 0 || at.wait.len() > 1 {
            more.notify_all();
        }
        at
    }
}

impl<T> Drop for Busy<'_, T> {
    fn drop(&mut self) {
        crate::lock(self.0).busy -= 1;
        self.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::macos::fs::MetadataExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bhfast{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_listing_says_what_lstat_says() {
        let d = tmp("list");
        std::fs::write(d.join("a"), vec![1u8; 70_000]).unwrap();
        std::fs::hard_link(d.join("a"), d.join("b")).unwrap();
        std::fs::create_dir(d.join("é dir")).unwrap();
        std::os::unix::fs::symlink("/nowhere", d.join("link")).unwrap();
        std::fs::File::create(d.join("sparse"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        // More than one kernel buffer holds.
        for i in 0..3000 {
            std::fs::write(d.join(format!("{i:0100}")), b"x").unwrap();
        }
        let mut n = 0;
        for e in list(&d).unwrap() {
            let (name, got) = e.unwrap();
            let m = std::fs::symlink_metadata(d.join(&name)).unwrap();
            let want = Meta {
                dir: m.is_dir(),
                file: m.is_file(),
                dev: m.dev(),
                ino: m.ino(),
                nlink: m.nlink(),
                bytes: m.blocks() * 512,
                mtime: m.mtime() as u64,
                flags: m.st_flags(),
            };
            assert_eq!(got, want, "{name:?}");
            n += 1;
        }
        assert_eq!(n, 3005);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_that_cannot_be_opened_keeps_its_error() {
        let d = tmp("err");
        let code = |p: &Path| list(p).err().and_then(|e| e.raw_os_error());
        assert_eq!(code(&d.join("gone")), Some(2));
        std::fs::write(d.join("f"), b"").unwrap();
        assert_eq!(code(&d.join("f")), Some(20));
    }

    #[test]
    fn each_does_every_job_once_on_one_thread_and_on_many() {
        for width in [1u64, 3, 40] {
            // A tree `width` wide and 3 deep: the sum of all jobs is known.
            let sums = each(
                vec![(0u32, 1u64)],
                |s: &mut (u64, u64), (depth, n), more| {
                    s.0 += 1;
                    s.1 += n;
                    if depth < 3 {
                        more.extend((0..width).map(|i| (depth + 1, n * width + i)));
                    }
                },
            );
            let count: u64 = sums.iter().map(|s| s.0).sum();
            assert_eq!(count, (0..4).map(|d| width.pow(d)).sum::<u64>());
            let total: u64 = sums.iter().map(|s| s.1).sum();
            let want: u64 = (0..4u32)
                .map(|d| {
                    let (lo, n) = (width.pow(d), width.pow(d));
                    n * lo + n * (n - 1) / 2
                })
                .sum();
            assert_eq!(total, want);
        }
        assert_eq!(each(Vec::<u8>::new(), |_: &mut u8, _, _| {}), [0]);
    }

    #[test]
    #[should_panic(expected = "a job went wrong")]
    fn a_panic_in_a_job_reaches_the_caller() {
        each((0..500).collect(), |_: &mut u8, i: i32, _| {
            assert!(i != 400, "a job went wrong");
        });
    }
}
