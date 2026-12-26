//! The supervisor's disk ballast (docs/history/resource-guard-full.md, "Disk space"). Real zero blocks under `<sup>/ballast/`, on the
//! data volume. It is the same idea as helperd's reserve (`crates/bold-helper-core/src/room.rs`, same bands, the same
//! 8 MB piece) but separate files with a separate owner: helperd's reserve is spent only by helperd's own writes, this one
//! by the supervisor. Two files, built only when free space is at or above `DISK_FLOOR` (5 GB), a chunk per guard tick, the
//! keep first:
//! - **`keep.ballast`** (`keep_of(target)`: 64 MB of the default 512 MB) is for the supervisor's own saves. On ENOSPC from
//!   a save that must land (`critical`: `state.json`, which the answer of `svc stop` depends on, and the registry copy,
//!   without which no reload can remove an app), one `DISK_PIECE` (8 MB) is
//!   cut off its end and the save is tried again at once, at most `SPEND_TRIES` times. Choke run 5 (2026-12-14) showed
//!   why: on one shared volume the other writers took the 512 MB freed at the band within seconds, so the saves after it
//!   still failed. A piece cut in the same moment as the retry is the only room the supervisor can expect to win, and it
//!   costs 8 MB. When the keep is spent, a piece comes off the other file if it is still there.
//! - **`supervisor.ballast`** (the rest, 448 MB) is deleted whole at the start of a guard tick when free space is below
//!   `DISK_CRITICAL` (1 GB), as before 2026-12-14: for the writers that cannot call this code (`s6-supervise` writing
//!   `supervise/status`, `s6-log`, swap). It stays a separate file so that the lifeboat's disk rule, which reads this path
//!   and counts it spent only when it is gone or empty (`bold-lifeboat`, `ballast_state`), keeps its meaning.
//! Between the two bands both are kept as they are: the gap is the hysteresis, so a disk that hovers near 1 GB does not
//! delete and rebuild them.
//!
//! A piece is cut with `ftruncate`, not kept as a set of chunk files: the grow path stays one append, a cut is one call on
//! one descriptor, and APFS gives a truncated file's blocks back at once (`tests::a_cut_piece_is_free_space_at_once`:
//! statvfs before and after, and `st_blocks`). The cut is not followed by `fsync`: the space shows in statvfs without it
//! (same test), and a crash before the metadata is on disk only leaves the file bigger than it should be.
//!
//! Nothing here blocks the request loop for long (review round 3, Astra #27, 2026-12-14). The chunk write and its
//! `sync_all` run on a thread of their own, at most one at a time; a cut (the band's delete or a spent piece) also runs
//! on a thread of its own, at most one at a time, and the caller waits for it at most `CUT_WAIT_MS`. A cut that takes
//! longer is left to finish: its result is reported by the next tick (`take_late`), and the save it was for answers its
//! ENOSPC.

use bold_proto::room::{DISK_CRITICAL, DISK_FLOOR, DISK_PIECE};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

pub const DEFAULT_MB: u64 = 512;
/// Bytes written to the ballast in one guard tick.
pub const GROW_CHUNK: u64 = 32 << 20;
/// At most this much of the target is the keep, for the supervisor's own saves (8 pieces).
pub const KEEP: u64 = 64 << 20;
/// Pieces one critical save may spend (so at most 3 tries of the save).
pub const SPEND_TRIES: u32 = 2;
/// The longest a caller waits for a cut. The thread may run on; its result then comes with the next tick.
pub const CUT_WAIT_MS: u64 = 200;
/// ENOSPC on macOS.
const ENOSPC: i32 = 28;

pub fn is_enospc(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ENOSPC)
}

/// The keep's size: `KEEP`, at most half the target, in whole pieces (0 for a ballast under 16 MB, which is then one
/// file deleted whole at the band, as before).
pub fn keep_of(target: u64) -> u64 {
    KEEP.min(target / 2) / DISK_PIECE * DISK_PIECE
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Keep,
    Release,
    /// Append a chunk: to the keep (true) or to the band's file (false).
    Grow(bool),
}

/// The decision, pure. `free` is unknown (None): do nothing. `main` and `kept` are the two files' sizes, `main_target`
/// and `keep` their goals (both 0: off).
pub fn act(free: Option<u64>, main: u64, kept: u64, main_target: u64, keep: u64) -> Act {
    let Some(free) = free else { return Act::Keep };
    if free < DISK_CRITICAL && main > 0 {
        Act::Release
    } else if free >= DISK_FLOOR && kept < keep {
        Act::Grow(true)
    } else if free >= DISK_FLOOR && main < main_target {
        Act::Grow(false)
    } else {
        Act::Keep
    }
}

/// Why a file was cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The guard tick, at the critical band: `supervisor.ballast` deleted.
    Release,
    /// A critical save failed with ENOSPC: one piece, off the keep first.
    Spend,
}

impl Why {
    pub fn name(self) -> &'static str {
        match self {
            Why::Release => "release",
            Why::Spend => "spend",
        }
    }
}

/// One cut, as the thread saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    pub why: Why,
    /// The file cut: `supervisor.ballast` or `keep.ballast`.
    pub file: &'static str,
    /// That file's size before and after.
    pub bytes: u64,
    pub kept: u64,
    /// Free bytes before the cut, and the bytes the volume really got back (0 when a snapshot holds the blocks).
    pub free_before: u64,
    pub freed: u64,
    /// The caller stopped waiting before the cut finished; reported by a later tick.
    pub late: bool,
}

impl Cut {
    pub fn given(&self) -> u64 {
        self.bytes.saturating_sub(self.kept)
    }
    /// Less than a quarter of the cut came back: a snapshot (or a clone) still holds the blocks. helperd's check.
    pub fn pinned(&self) -> bool {
        self.given() > 0 && self.freed < self.given() / 4
    }
}

pub const MAIN_FILE: &str = "supervisor.ballast";
pub const KEEP_FILE: &str = "keep.ballast";

pub struct Ballast {
    /// `<sup>/ballast/supervisor.ballast`, deleted at the band, and `<sup>/ballast/keep.ballast`, spent in pieces.
    main: PathBuf,
    keep_path: PathBuf,
    main_target: u64,
    keep: u64,
    /// Tests only (`BOLD_TEST_GUARD_FREE_FILE`): a file holding the free bytes, read instead of `statvfs`.
    fake: Option<PathBuf>,
    /// A chunk is being written on its thread.
    growing: Arc<AtomicBool>,
    /// Set by a cut: the chunk in flight stops at its next block.
    cancel: Arc<AtomicBool>,
    /// A cut that outran `CUT_WAIT_MS`: its thread answers here. While it is Some no other cut starts.
    cutting: Option<mpsc::Receiver<Result<Cut, String>>>,
    /// Cuts that finished after their caller stopped waiting, for the next tick to report.
    late: Vec<Cut>,
}

impl Ballast {
    /// `target_mb` (both files together) 0 turns it off. `BOLD_BALLAST_MB` overrides the default (`DEFAULT_MB`).
    pub fn new(sup: &Path, target_mb: u64, fake: Option<PathBuf>) -> Ballast {
        let target = target_mb.saturating_mul(1 << 20);
        let keep = keep_of(target);
        let dir = sup.join("ballast");
        Ballast { main: dir.join(MAIN_FILE), keep_path: dir.join(KEEP_FILE), main_target: target - keep, keep, fake, growing: Arc::new(AtomicBool::new(false)), cancel: Arc::new(AtomicBool::new(false)), cutting: None, late: Vec::new() }
    }

    /// The two files' sizes: (`supervisor.ballast`, `keep.ballast`).
    pub fn sizes(&self) -> (u64, u64) {
        (len(&self.main), len(&self.keep_path))
    }

    /// Free bytes for unprivileged writes on the volume of the ballast's directory.
    pub fn free(&self) -> Option<u64> {
        measure(&self.main, self.fake.as_deref())
    }

    /// One guard tick. Returns the cut it made, if it deleted `supervisor.ballast` (the critical band).
    pub fn tick(&mut self) -> Option<Cut> {
        if self.main_target + self.keep == 0 {
            return None;
        }
        let free = self.free();
        let (main, kept) = self.sizes();
        match act(free, main, kept, self.main_target, self.keep) {
            Act::Keep => None,
            Act::Grow(to_keep) => {
                // One chunk at a time, off the tick: a chunk still in flight means this tick does nothing.
                if self.growing.swap(true, Ordering::SeqCst) {
                    return None;
                }
                self.cancel.store(false, Ordering::SeqCst);
                let (path, have, target) = if to_keep { (self.keep_path.clone(), kept, self.keep) } else { (self.main.clone(), main, self.main_target) };
                let (growing, cancel) = (self.growing.clone(), self.cancel.clone());
                let spawned = std::thread::Builder::new().name("ballast-grow".into()).spawn(move || {
                    if let Err(e) = grow(&path, have, target, &cancel) {
                        crate::quiet::log(&format!("ballast: not grown: {e}"));
                    }
                    growing.store(false, Ordering::SeqCst);
                });
                if spawned.is_err() {
                    self.growing.store(false, Ordering::SeqCst);
                }
                None
            }
            Act::Release => self.cut(Why::Release).ok().flatten(),
        }
    }

    /// A save that must land. On ENOSPC, spend one piece and try again at once, at most `SPEND_TRIES` times. Returns the
    /// save's last result and the pieces spent (for the caller's events). Each spend waits at most `CUT_WAIT_MS`.
    pub fn critical<T>(&mut self, mut save: impl FnMut() -> io::Result<T>) -> (io::Result<T>, Vec<Cut>) {
        let mut r = save();
        let mut spent = Vec::new();
        for _ in 0..SPEND_TRIES {
            if !matches!(&r, Err(e) if is_enospc(e)) || self.main_target + self.keep == 0 {
                break;
            }
            match self.cut(Why::Spend) {
                Ok(Some(c)) if c.given() > 0 => spent.push(c),
                // Spent out, busy, too slow or failed: the save answers its ENOSPC.
                _ => break,
            }
            r = save();
        }
        (r, spent)
    }

    /// Cuts that finished after their caller stopped waiting (the tick reports them).
    pub fn take_late(&mut self) -> Vec<Cut> {
        self.poll();
        std::mem::take(&mut self.late)
    }

    /// Collect a slow cut's answer. True when no cut is in flight.
    fn poll(&mut self) -> bool {
        let Some(rx) = &self.cutting else { return true };
        match rx.try_recv() {
            Ok(r) => {
                if let Ok(mut c) = r {
                    c.late = true;
                    self.late.push(c);
                }
                self.cutting = None;
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.cutting = None;
                true
            }
        }
    }

    /// Cut on a thread of its own, waiting at most `CUT_WAIT_MS`. Ok(None): a cut is still in flight (this one or an
    /// earlier one), so nothing is known yet. The `stat`s, the unlink or `ftruncate` and both `statvfs` run on that
    /// thread, so a hung volume holds the thread, not the caller.
    fn cut(&mut self, why: Why) -> Result<Option<Cut>, String> {
        if !self.poll() {
            return Ok(None);
        }
        self.cancel.store(true, Ordering::SeqCst);
        let (main, keep, fake) = (self.main.clone(), self.keep_path.clone(), self.fake.clone());
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("ballast-cut".into())
            .spawn(move || {
                let _ = tx.send(cut_files(&main, &keep, fake.as_deref(), why).map_err(|e| e.to_string()));
            })
            .map_err(|e| e.to_string())?;
        match rx.recv_timeout(Duration::from_millis(CUT_WAIT_MS)) {
            Ok(r) => r.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.cutting = Some(rx);
                Ok(None)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the cut thread ended without an answer".into()),
        }
    }

    /// Tests only: wait until no chunk is in flight (at most `ms`). True when idle.
    #[cfg(test)]
    pub fn wait_idle(&self, ms: u64) -> bool {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while self.growing.load(Ordering::SeqCst) {
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        true
    }
}

fn len(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

/// Bytes a file occupies on disk (st_blocks * 512), to check that the zeros are real blocks.
#[cfg(test)]
fn allocated(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).map_or(0, |m| m.blocks().saturating_mul(512))
}

/// Free bytes on the volume of `path`'s directory (or the fake's value).
fn measure(path: &Path, fake: Option<&Path>) -> Option<u64> {
    if let Some(f) = fake {
        return std::fs::read_to_string(f).ok()?.trim().parse().ok();
    }
    let dir = path.parent()?;
    crate::sys::free_bytes(dir).or_else(|| crate::sys::free_bytes(dir.parent()?))
}

/// The cut itself (on the cut thread). A release deletes `supervisor.ballast`; a spend cuts a piece off the keep, or off
/// `supervisor.ballast` when the keep is empty. Nothing left to cut: `given` 0.
fn cut_files(main: &Path, keep: &Path, fake: Option<&Path>, why: Why) -> io::Result<Cut> {
    let (path, file, to_zero) = match why {
        Why::Release => (main, MAIN_FILE, true),
        Why::Spend if len(keep) > 0 => (keep, KEEP_FILE, false),
        Why::Spend => (main, MAIN_FILE, false),
    };
    let have = len(path);
    let to = if to_zero { 0 } else { have.saturating_sub(DISK_PIECE) };
    let free_before = measure(path, fake).unwrap_or(0);
    if to < have {
        if to == 0 {
            std::fs::remove_file(path)?;
        } else {
            std::fs::OpenOptions::new().write(true).open(path)?.set_len(to)?;
        }
    }
    let freed = if fake.is_some() { have - to } else { measure(path, None).unwrap_or(0).saturating_sub(free_before) };
    Ok(Cut { why, file, bytes: have, kept: to, free_before, freed, late: false })
}

/// Append zero blocks, at most `GROW_CHUNK` (real writes, never `set_len`: a sparse file reserves nothing). Runs on the
/// grow thread; stops at the next block once `cancel` is set (a cut).
fn grow(path: &Path, have: u64, target: u64, cancel: &AtomicBool) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path)?;
    let block = vec![0u8; 1 << 20];
    let mut n = 0;
    while have + n < target && n < GROW_CHUNK {
        if cancel.load(Ordering::SeqCst) {
            return Ok(());
        }
        let k = (target - have - n).min(block.len() as u64) as usize;
        f.write_all(&block[..k])?;
        n += k as u64;
    }
    f.sync_all()?;
    if have + n >= target {
        crate::quiet::log(&format!("ballast: {} MB reserved at {}", (have + n) >> 20, path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bold-ballast-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Build both files to their targets with the free bytes faked at 10 GB.
    fn built(d: &Path, mb: u64, fake: &Path) -> Ballast {
        std::fs::write(fake, "10000000000").unwrap();
        let mut b = Ballast::new(d, mb, Some(fake.to_path_buf()));
        for _ in 0..64 {
            b.tick();
            assert!(b.wait_idle(10_000));
        }
        assert_eq!(b.sizes().0 + b.sizes().1, mb << 20);
        b
    }

    #[test]
    fn the_decision_has_a_gap_between_critical_and_the_floor() {
        let (m, k) = (448 << 20, 64 << 20);
        assert_eq!((keep_of(512 << 20), keep_of(64 << 20), keep_of(8 << 20)), (KEEP, 32 << 20, 0), "64 MB kept of 512, half of a small one, none of a tiny one");
        assert_eq!(act(Some(500_000_000), m, k, m, k), Act::Release, "critical: delete the band's file");
        assert_eq!(act(Some(500_000_000), 0, k, m, k), Act::Keep, "critical, the band's file gone: the keep is for the supervisor's saves");
        assert_eq!(act(Some(500_000_000), 0, 0, m, k), Act::Keep, "nothing to delete, and never build while critical");
        assert_eq!(act(Some(3_000_000_000), m, k, m, k), Act::Keep, "low band: keep both");
        assert_eq!(act(Some(3_000_000_000), 0, k / 2, m, k), Act::Keep, "low band: do not rebuild yet (hysteresis)");
        assert_eq!(act(Some(5_000_000_000), 0, k / 2, m, k), Act::Grow(true), "back above the floor: the keep first");
        assert_eq!(act(Some(5_000_000_000), m / 2, k, m, k), Act::Grow(false), "then the band's file");
        assert_eq!(act(Some(5_000_000_000), m, k, m, k), Act::Keep, "built");
        assert_eq!(act(None, m, k, m, k), Act::Keep, "free space unknown: do nothing");
    }

    #[test]
    fn it_is_built_in_chunks_from_real_blocks_and_the_band_deletes_all_but_the_keep() {
        let d = dir("band");
        let fake = d.join("free");
        std::fs::write(&fake, "10000000000").unwrap();
        let mut b = Ballast::new(&d, 96, Some(fake.clone()));
        assert!(b.tick().is_none());
        assert!(b.wait_idle(10_000));
        assert_eq!(b.sizes(), (0, 32 << 20), "one chunk per tick, the keep (half of 96 MB, at most 64) first");
        for _ in 0..3 {
            b.tick();
            assert!(b.wait_idle(10_000));
        }
        assert_eq!(b.sizes(), (48 << 20, 48 << 20), "both at their targets, not past them");
        for p in [&b.main, &b.keep_path] {
            assert!(allocated(p) >= len(p), "real blocks, not a sparse file: {} allocated of {}", allocated(p), len(p));
        }
        std::fs::write(&fake, "2000000000").unwrap();
        assert!(b.tick().is_none() && b.sizes() == (48 << 20, 48 << 20), "the low band keeps both");
        std::fs::write(&fake, "400000000").unwrap();
        let r = b.tick().expect("critical deletes the band's file");
        assert_eq!((r.why, r.file, r.bytes, r.kept, r.freed), (Why::Release, MAIN_FILE, 48 << 20, 0, 48 << 20));
        assert!(!b.main.exists(), "gone, so the lifeboat reads it as spent");
        assert!(b.tick().is_none() && b.sizes() == (0, 48 << 20), "the keep stays, and nothing is rebuilt while critical");
        std::fs::write(&fake, "3000000000").unwrap();
        b.tick();
        assert_eq!(b.sizes(), (0, 48 << 20), "not rebuilt in the low band");
        std::fs::write(&fake, "9000000000").unwrap();
        b.tick();
        assert!(b.wait_idle(10_000));
        assert_eq!(b.sizes(), (32 << 20, 48 << 20), "rebuilt once back above the floor");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Choke run 5 (2026-12-14): the state save failed with ENOSPC after the band had freed the ballast. Here the save
    /// can land only once a piece has been cut (its room is the piece), and it does, in the same call. The keep goes
    /// first, then the band's file; with both spent the save answers its ENOSPC, after no more than `SPEND_TRIES` pieces
    /// a call. An error that is not ENOSPC spends nothing.
    #[test]
    fn a_save_that_fails_with_enospc_lands_after_one_piece_is_spent() {
        let d = dir("spend");
        let fake = d.join("free");
        let mut b = built(&d, 32, &fake); // 16 MB keep, 16 MB band file
        let keep = b.keep_path.clone();
        let mut tries = 0;
        let (r, spent) = b.critical(|| {
            tries += 1;
            if len(&keep) + DISK_PIECE > 16 << 20 { Err(io::Error::from_raw_os_error(ENOSPC)) } else { Ok("saved") }
        });
        assert_eq!((r.unwrap(), tries, b.sizes()), ("saved", 2, (16 << 20, 8 << 20)), "one piece off the keep, one retry");
        assert_eq!((spent.len(), spent[0].why, spent[0].file, spent[0].given(), spent[0].pinned()), (1, Why::Spend, KEEP_FILE, DISK_PIECE, false));
        let full = || -> io::Result<()> { Err(io::Error::from_raw_os_error(ENOSPC)) };
        let (r, spent) = b.critical(full);
        assert!(is_enospc(&r.unwrap_err()));
        assert_eq!((spent.iter().map(|c| c.file).collect::<Vec<_>>(), b.sizes()), (vec![KEEP_FILE, MAIN_FILE], (8 << 20, 0)), "two pieces a call: the keep's last, then the band's file");
        let (_, spent) = b.critical(full);
        assert_eq!((spent.len(), b.sizes(), b.main.exists()), (1, (0, 0), false), "the last piece, then nothing left to spend");
        // Negative control: another error spends nothing.
        let mut b = built(&d, 32, &fake);
        let (r, spent) = b.critical(|| -> io::Result<()> { Err(io::Error::from_raw_os_error(13)) });
        assert!(r.is_err() && spent.is_empty() && b.sizes() == (16 << 20, 16 << 20));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The APFS check (real statvfs, no fake): a cut piece is free space at once, with no fsync, and `st_blocks` drops by
    /// the piece. The file is new, so no snapshot holds its blocks. Other tests write in parallel on the same volume, so
    /// the free-space gain is checked over three cuts (one must show at least a quarter of the piece, the pinned line),
    /// and `st_blocks` on every cut.
    #[test]
    fn a_cut_piece_is_free_space_at_once() {
        let d = dir("apfs");
        let fake = d.join("free");
        let mut b = built(&d, 64, &fake); // 32 MB keep
        b.fake = None;
        let mut best = 0;
        for i in 1..=3u64 {
            let before = allocated(&b.keep_path);
            let c = b.cut(Why::Spend).unwrap().expect("a cut of a local temp file is quick");
            assert_eq!((c.file, c.given(), b.sizes().1), (KEEP_FILE, DISK_PIECE, (32 << 20) - i * DISK_PIECE));
            let dropped = before - allocated(&b.keep_path);
            assert!(dropped >= DISK_PIECE, "st_blocks dropped by {dropped} of {DISK_PIECE}");
            best = best.max(c.freed);
        }
        assert!(best >= DISK_PIECE / 4, "statvfs saw at most {best} bytes come back from a {DISK_PIECE} byte cut");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review round 3, Astra #27 (2026-12-14): a chunk write that never finishes must not hold the tick (and with it the
    /// supervisor's request loop). The keep's path is a FIFO with no reader, so opening it for writing blocks for good:
    /// the old tick, which wrote inline, never returned.
    #[test]
    fn a_stuck_chunk_write_does_not_hold_the_tick() {
        let d = dir("stuck");
        std::fs::create_dir_all(d.join("ballast")).unwrap();
        let fifo = d.join("ballast").join(KEEP_FILE);
        assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&fifo).status().unwrap().success());
        let fake = d.join("free");
        std::fs::write(&fake, "10000000000").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (d2, fake2) = (d.clone(), fake.clone());
        std::thread::spawn(move || {
            let mut b = Ballast::new(&d2, 80, Some(fake2));
            let t0 = std::time::Instant::now();
            b.tick();
            b.tick(); // a second tick while the first chunk is stuck: skipped, not a second writer
            let _ = tx.send((t0.elapsed(), b.wait_idle(0)));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(3));
        // Unblock the stuck writer whatever happened (open the FIFO for reading, then close it: the writer gets EPIPE).
        drop(std::fs::File::open(&fifo));
        let (took, idle) = got.expect("the tick returned while the chunk write is stuck");
        assert!(took < std::time::Duration::from_millis(500), "the tick took {took:?}");
        assert!(!idle, "the chunk is still in flight on its own thread");
        let _ = std::fs::remove_dir_all(&d);
    }
}
