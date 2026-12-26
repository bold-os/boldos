//! Disk room (`docs/history/resource-guard-full.md`, layer 3). helperd must keep answering, and keep its own records,
//! when the disk is full.
//!
//! - **Bands.** Free space of the volume that holds the state root: `Ok` above `DISK_FLOOR` (5 GB), `Low` below it,
//!   `Critical` below `DISK_CRITICAL` (1 GB). Below the floor the event writer opens no new segment and drops
//!   `info`, and a download (`model.pull`, `app.install`, `update.apply`) is refused with exit 5.
//! - **The reserve.** `<state>/reserve/helperd.reserve` holds `RESERVE_BYTES` of real, written blocks (never
//!   sparse). When a critical write (`store::write_text`, the journal, a Tier 1+ audit line) fails with
//!   ENOSPC, `DISK_PIECE` bytes of the reserve are given back (truncate + fsync) and the write is tried once more.
//!   A truncate that frees nothing (an APFS snapshot pins the blocks) is seen and reported as
//!   `guard.reserve` red: the reserve is then not a guarantee, and the doc says what is (a reserved volume).
//! - **Test faults.** `Config::disk_fake` names a file that holds the free bytes to report. Its value `0` also
//!   means "every write under the state root fails with ENOSPC", except what the reserve has given back: each
//!   released chunk becomes an allowance that critical writes spend. Production leaves it empty.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

use bold_proto::room::{DISK_CRITICAL, DISK_FLOOR, DISK_PIECE};

pub const RESERVE_BYTES: u64 = 64 << 20;
/// ENOSPC on macOS.
const ENOSPC: i32 = 28;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Band {
    Ok = 0,
    Low = 1,
    Critical = 2,
}

impl Band {
    pub fn name(self) -> &'static str {
        match self {
            Band::Ok => "ok",
            Band::Low => "low",
            Band::Critical => "critical",
        }
    }
}

/// The band of `free` bytes.
pub fn band_of(free: u64) -> Band {
    if free < DISK_CRITICAL {
        Band::Critical
    } else if free < DISK_FLOOR {
        Band::Low
    } else {
        Band::Ok
    }
}

struct Room {
    state: PathBuf,
    fake: Option<PathBuf>,
    /// Bytes a released chunk made writable while faked full.
    allowance: u64,
    /// The last release freed nothing (a snapshot pins the reserve).
    pinned: bool,
    /// The reserve's size (`Config::reserve_bytes`; 0: none).
    target: u64,
}

static ROOM: Mutex<Option<Room>> = Mutex::new(None);
static BAND: AtomicU8 = AtomicU8::new(0);
static FREE: AtomicU64 = AtomicU64::new(u64::MAX);
static RELEASED: AtomicU64 = AtomicU64::new(0);
/// `init` was given a fake (tests). Read without the `ROOM` lock, so the fault check of every critical write costs
/// one atomic load in production and never waits behind a holder of the lock (2026-12-14 review).
static FAKED: AtomicBool = AtomicBool::new(false);

fn room() -> std::sync::MutexGuard<'static, Option<Room>> {
    ROOM.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn reserve_path(state: &Path) -> PathBuf {
    state.join("reserve").join("helperd.reserve")
}

/// Set up at start: remember the state root and the fake, and make sure the reserve is whole.
pub fn init(state: &Path, fake: Option<PathBuf>, target: u64) {
    FAKED.store(fake.is_some(), Ordering::SeqCst);
    *room() = Some(Room {
        state: state.to_path_buf(),
        fake,
        allowance: 0,
        pinned: false,
        target,
    });
    RELEASED.store(0, Ordering::SeqCst);
    refresh();
    let _ = fill_reserve(state);
}

/// Free bytes for unprivileged writes on the state volume, or None.
fn measure(state: &Path, fake: Option<&Path>) -> Option<u64> {
    if let Some(f) = fake {
        return std::fs::read_to_string(f).ok()?.trim().parse().ok();
    }
    let st = nix::sys::statvfs::statvfs(state).ok()?;
    Some((st.blocks_available() as u64).saturating_mul(st.fragment_size() as u64))
}

/// Measure again and update the cached band. Cheap (one statvfs); the guard thread calls it every 5 s.
pub fn refresh() -> (u64, Band) {
    let (state, fake) = match room().as_ref() {
        Some(r) => (r.state.clone(), r.fake.clone()),
        None => return (u64::MAX, Band::Ok),
    };
    let free = measure(&state, fake.as_deref()).unwrap_or(u64::MAX);
    let b = band_of(free);
    FREE.store(free, Ordering::SeqCst);
    BAND.store(b as u8, Ordering::SeqCst);
    (free, b)
}

pub fn band() -> Band {
    match BAND.load(Ordering::SeqCst) {
        0 => Band::Ok,
        1 => Band::Low,
        _ => Band::Critical,
    }
}

pub fn free() -> u64 {
    FREE.load(Ordering::SeqCst)
}

/// Faked full: every write under the state root fails (tests). Two atomic loads, no lock.
pub fn faked_full() -> bool {
    FAKED.load(Ordering::SeqCst) && FREE.load(Ordering::SeqCst) == 0
}

/// What the event writer may do now.
pub fn space() -> bold_proto::writer::Space {
    use bold_proto::writer::Space;
    if faked_full() {
        Space::Full
    } else if band() == Band::Ok {
        Space::Ok
    } else {
        Space::Low
    }
}

fn enospc() -> io::Error {
    io::Error::from_raw_os_error(ENOSPC)
}

pub fn is_enospc(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ENOSPC)
}

/// Append zero bytes to `f` from length `from` up to `to`, 1 MiB at a time, then fsync. Real written blocks, never
/// `set_len` (a sparse file reserves nothing). Also writes the lifeboat's swap reserve (`lifeboat::ensure_reserve`).
pub fn write_zeros(f: &mut std::fs::File, from: u64, to: u64) -> io::Result<u64> {
    let block = vec![0u8; 1 << 20];
    let mut n = from;
    while n < to {
        let k = (to - n).min(block.len() as u64) as usize;
        f.write_all(&block[..k])?;
        n += k as u64;
    }
    f.sync_all()?;
    Ok(n)
}

/// Write the reserve up to its target with real zero blocks (not `set_len`, which makes a sparse file
/// that reserves nothing). Only above the floor: below it, the room is not ours to take.
pub fn fill_reserve(state: &Path) -> io::Result<u64> {
    let p = reserve_path(state);
    let have = std::fs::metadata(&p).map_or(0, |m| m.len());
    let target = room().as_ref().map_or(0, |r| r.target);
    if have >= target || band() != Band::Ok || faked_full() {
        return Ok(have);
    }
    std::fs::create_dir_all(p.parent().unwrap_or(state))?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&p)?;
    let n = write_zeros(&mut f, have, target)?;
    if let Some(r) = room().as_mut() {
        r.pinned = false;
    }
    Ok(n)
}

/// One release at a time: two critical writes that fail together each give back a piece of their own, and neither takes
/// the other's truncate for a pinned reserve.
static RELEASE: Mutex<()> = Mutex::new(());

/// Give `DISK_PIECE` bytes of the reserve back. Ok(freed bytes as seen by statvfs, or the chunk when faked).
pub fn release() -> io::Result<u64> {
    let _one = RELEASE.lock().unwrap_or_else(|e| e.into_inner());
    let (state, fake) = match room().as_ref() {
        Some(r) => (r.state.clone(), r.fake.clone()),
        None => return Err(enospc()),
    };
    let p = reserve_path(&state);
    let have = std::fs::metadata(&p).map_or(0, |m| m.len());
    if have == 0 {
        return Err(io::Error::other("the reserve is spent"));
    }
    let before = measure(&state, fake.as_deref()).unwrap_or(0);
    let f = OpenOptions::new().write(true).open(&p)?;
    let to = have.saturating_sub(DISK_PIECE);
    f.set_len(to)?;
    f.sync_all()?;
    RELEASED.fetch_add(have - to, Ordering::SeqCst);
    if fake.is_some() {
        if let Some(r) = room().as_mut() {
            r.allowance += have - to;
        }
        return Ok(have - to);
    }
    let after = measure(&state, None).unwrap_or(0);
    let freed = after.saturating_sub(before);
    if let Some(r) = room().as_mut() {
        // Less than a quarter of the chunk came back: a snapshot (or a clone) still holds the blocks.
        r.pinned = freed < (have - to) / 4;
    }
    Ok(freed)
}

/// The reserve as `(bytes on disk, bytes released since start, pinned)`.
/// The lock is held only to copy the path and the flag: `metadata` on a choked disk can be slow, and every critical
/// write of a faked disk takes the same lock (`fault`).
pub fn reserve_state() -> (u64, u64, bool) {
    let Some((state, pinned)) = room().as_ref().map(|r| (r.state.clone(), r.pinned)) else {
        return (0, 0, false);
    };
    let have = std::fs::metadata(reserve_path(&state)).map_or(0, |m| m.len());
    (have, RELEASED.load(Ordering::SeqCst), pinned)
}

/// Fault injection for a write of `len` bytes: Err(ENOSPC) when faked full and the allowance is short.
fn fault(len: u64, critical: bool) -> io::Result<()> {
    if !faked_full() {
        return Ok(());
    }
    let mut g = room();
    let Some(r) = g.as_mut() else { return Ok(()) };
    if critical && r.allowance >= len {
        r.allowance -= len;
        return Ok(());
    }
    Err(enospc())
}

/// A write that must land (journal, approvals, jobs, receipts, Tier 1+ audit). On ENOSPC, release a chunk
/// of the reserve and try once more.
pub fn critical<T>(len: u64, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let first = fault(len, true).and_then(|()| f());
    match first {
        Err(e) if is_enospc(&e) => {
            release()?;
            fault(len, true)?;
            f()
        }
        r => r,
    }
}

/// Append one JSON line to `f` and sync it, as a critical write.
pub fn append_line(f: &mut std::fs::File, line: &str) -> io::Result<()> {
    critical(line.len() as u64 + 1, || {
        write_line(f, line)?;
        f.sync_all()
    })
}

/// Append one line to `f`, which is open for append and read. After a part of a line (a crash, a full disk) it starts with a
/// newline, so that part stays a torn line of its own, which readers skip. When the end of `f` cannot be read it starts
/// with one too: a blank line is skipped, a joined line is lost.
pub fn write_line(f: &mut std::fs::File, line: &str) -> io::Result<()> {
    let mut last = *b"\n";
    let end = f.metadata().and_then(|m| match m.len() {
        0 => Ok(()),
        n => f.read_exact_at(&mut last, n - 1),
    });
    if end.is_err() || last != *b"\n" {
        f.write_all(b"\n")?;
    }
    f.write_all(line.as_bytes())
}

/// A write that may fail (a Tier 0 audit line, a status cache): no reserve, only the test fault.
pub fn plain<T>(len: u64, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    fault(len, false)?;
    f()
}

/// A test that sets the one process-wide room (`init`, also through `Ctx::open`) holds this: one at a time.
#[cfg(test)]
pub(crate) static ONE: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_follow_the_floor_and_the_critical_line() {
        assert_eq!(band_of(DISK_FLOOR), Band::Ok);
        assert_eq!(band_of(DISK_FLOOR - 1), Band::Low);
        assert_eq!(band_of(DISK_CRITICAL), Band::Low);
        assert_eq!(band_of(DISK_CRITICAL - 1), Band::Critical);
        assert_eq!(band_of(0), Band::Critical);
        assert_eq!(band_of(u64::MAX), Band::Ok);
    }

    /// Run `f` on another thread while this one holds the `ROOM` lock: true when `f` finished within 2 s.
    fn done_while_locked(f: fn()) -> bool {
        let g = room();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
        drop(g);
        done
    }

    /// Two critical writes on a full disk each get a piece of their own.
    #[test]
    fn two_releases_at_once_give_back_two_pieces() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("room-release-{}", std::process::id()));
        let p = reserve_path(&dir);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        init(&dir, None, 0);
        const ROUNDS: u64 = 20;
        let f = std::fs::File::create(&p).unwrap();
        f.set_len((2 * ROUNDS + 1) * DISK_PIECE).unwrap();
        for _ in 0..ROUNDS {
            let gate = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for _ in 0..2 {
                    s.spawn(|| {
                        gate.wait();
                        release().unwrap();
                    });
                }
            });
        }
        assert_eq!(f.metadata().unwrap().len(), DISK_PIECE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // No fake disk here: the room state is process-wide and the store and journal tests write through `critical`
    // in parallel, so a faked full disk would fail them.
    #[test]
    fn the_fault_check_of_a_critical_write_takes_no_lock_in_production() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("room-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        init(&dir, None, 0);
        assert!(
            done_while_locked(|| {
                assert!(!faked_full());
                critical(10, || Ok(())).unwrap();
                plain(10, || Ok(())).unwrap();
            }),
            "a critical write waited for the ROOM lock with no fake"
        );
        // Negative control: a call that needs the lock (it copies the state path) does wait, so the check sees one.
        assert!(
            !done_while_locked(|| {
                let _ = reserve_state();
            }),
            "reserve_state takes the lock"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
