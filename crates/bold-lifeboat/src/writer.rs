//! The persistence worker (docs/history/lifeboat-design-and-experiments.md, section 10, "The writer thread"): the poll thread never writes a file.
//!
//! Why: on a stalled disk (APFS waiting on a full volume, an SSD that stops completing I/O, the free-page deadlock of
//! L9 run 2) a `write(2)` or `rename(2)` can block for seconds or forever. The old loop wrote `lifeboat.jsonl` and
//! `status.json` on the poll thread, some lines before a signal, so a stalled disk could hold a kill
//! (docs/history/survival-scenarios.md, row 4).
//!
//! Shape: the poll thread formats a line in its own fixed buffer (as before) and copies it into a ring of `SLOTS`
//! fixed slots of `SLOT` bytes under a mutex; `status.json`, the ledger and the kill record have one more slot each,
//! newest wins. The writer thread copies a slot out under the same mutex and writes it with the lock released, so the
//! poll thread waits at most for one 4 KiB copy, never for the disk. All buffers are allocated and touched at start: a
//! push allocates nothing.
//!
//! On a full ring the OLDEST line is dropped (the newest is the most recent fact: a kill's outcome is enqueued after
//! its signal), and counted. When the ring has room again, the next line is preceded by one `dropped` line with the
//! count (`Log::event`). A poisoned mutex (a writer that panicked) is used as it is: the poll side never panics.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Lines the ring holds (64 x 4 KiB = 256 KiB, allocated once).
pub const SLOTS: usize = 64;
/// One slot: the log's line buffer.
pub const SLOT: usize = crate::buf::LINE;
/// The writer thread's stack (it formats nothing; it copies and writes).
pub const WRITER_STACK: usize = 128 << 10;

/// The files that grow by one line. Their lines share the ring, in the order they came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lines {
    /// `lifeboat.jsonl`.
    Log,
    /// The overload log (`crate::overload::FILE`).
    Overload,
}

/// The files that are replaced whole. Each has one slot, newest wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doc {
    Status,
    /// The demotion ledger (`crate::demote::FILE`).
    Ledger,
    /// The kill record (`crate::kills::FILE`). It is written before anything else queued: a kill waits for it.
    Kills,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum File {
    Lines(Lines),
    Doc(Doc),
}

/// Where the writer's bytes go: the files (`crate::log::Files`), or a test sink.
pub trait Sink: Send {
    /// Append the line to `f`, or replace `f` with `b`; false when the write failed.
    fn write(&mut self, f: File, b: &[u8]) -> bool;
}

/// What a slot's bytes still need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    Idle,
    /// Not taken by the writer yet.
    Dirty,
    /// The ledger only: the last write failed and nothing newer came. The next status.json (once a poll) makes it dirty
    /// again, so it is retried without a busy loop. (The poll thread itself writes a failed kill record again.)
    Failed,
}

/// The pending bytes of one `Doc`.
struct Slot {
    buf: Vec<u8>,
    len: usize,
    state: SlotState,
    /// The generation of the newest bytes set, of the last ones written (tried), and whether that write worked.
    gen: u64,
    done: u64,
    ok: bool,
}

impl Slot {
    fn new(cap: usize) -> Slot {
        Slot {
            buf: touched(cap),
            len: 0,
            state: SlotState::Idle,
            gen: 0,
            done: 0,
            ok: true,
        }
    }

    fn dirty(&self) -> bool {
        self.state == SlotState::Dirty
    }

    fn set(&mut self, b: &[u8]) -> u64 {
        self.len = copy(&mut self.buf, b);
        self.state = SlotState::Dirty;
        self.gen = self.gen.saturating_add(1);
        self.gen
    }

    /// Copy the bytes out for the write: (how many, their generation).
    fn take(&mut self, out: &mut [u8]) -> (usize, u64) {
        self.state = SlotState::Idle;
        let k = copy(out, self.buf.get(..self.len).unwrap_or(&[]));
        (k, self.gen)
    }
}

/// Copy `b`, cut to `dst`, to the start of `dst`. How many bytes.
fn copy(dst: &mut [u8], b: &[u8]) -> usize {
    let k = b.len().min(dst.len());
    if let (Some(d), Some(s)) = (dst.get_mut(..k), b.get(..k)) {
        d.copy_from_slice(s);
    }
    k
}

struct Ring {
    buf: Vec<u8>,
    len: [usize; SLOTS],
    /// Each line's file.
    file: [Lines; SLOTS],
    /// The oldest queued line, and how many are queued.
    head: usize,
    n: usize,
    status: Slot,
    ledger: Slot,
    kills: Slot,
    /// The writer holds a line or status it has not finished writing.
    busy: bool,
    /// Lines dropped and not yet reported in a `dropped` line, and since start.
    unreported: u64,
    dropped: u64,
    max_n: usize,
}

impl Ring {
    fn doc(&mut self, d: Doc) -> &mut Slot {
        match d {
            Doc::Status => &mut self.status,
            Doc::Ledger => &mut self.ledger,
            Doc::Kills => &mut self.kills,
        }
    }

    /// Take the next bytes to write into `out`: the file, how many, and a doc's generation. The kill record first (a
    /// kill waits for it), then the lines, status.json and the ledger.
    fn next(&mut self, out: &mut [u8]) -> Option<(File, usize, u64)> {
        let d = if self.kills.dirty() {
            Doc::Kills
        } else if self.n > 0 {
            let at = self.head;
            let len = self.len.get(at).copied().unwrap_or(0);
            let off = at.saturating_mul(SLOT);
            let line = self.buf.get(off..off.saturating_add(len)).unwrap_or(&[]);
            let k = copy(out, line);
            let f = self.file.get(at).copied().unwrap_or(Lines::Log);
            self.head = at.saturating_add(1).checked_rem(SLOTS).unwrap_or(0);
            self.n = self.n.saturating_sub(1);
            return Some((File::Lines(f), k, 0));
        } else if self.status.dirty() {
            Doc::Status
        } else if self.ledger.dirty() {
            Doc::Ledger
        } else {
            return None;
        };
        let (k, gen) = self.doc(d).take(out);
        Some((File::Doc(d), k, gen))
    }
}

/// The state both threads see.
pub struct Shared {
    ring: Mutex<Ring>,
    work: Condvar,
    idle: Condvar,
    write_errors: AtomicU64,
}

/// What status.json reports about the queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub queued: usize,
    pub max_queued: usize,
    pub dropped: u64,
    pub write_errors: u64,
}

fn lock(m: &Mutex<Ring>) -> MutexGuard<'_, Ring> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A zeroed buffer whose pages exist now (a fresh `vec![0; n]` can be mapped lazily, and the first push would then
/// wait for a page).
fn touched(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    v.fill(1);
    std::hint::black_box(&mut v);
    v.fill(0);
    v
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            ring: Mutex::new(Ring {
                buf: touched(SLOTS.saturating_mul(SLOT)),
                len: [0; SLOTS],
                file: [Lines::Log; SLOTS],
                head: 0,
                n: 0,
                status: Slot::new(SLOT),
                ledger: Slot::new(crate::demote::LEDGER_BYTES),
                kills: Slot::new(crate::kills::BYTES),
                busy: false,
                unreported: 0,
                dropped: 0,
                max_n: 0,
            }),
            work: Condvar::new(),
            idle: Condvar::new(),
            write_errors: AtomicU64::new(0),
        })
    }

    /// Queue one line (cut to `SLOT` bytes). Drops the oldest queued line when the ring is full; returns false then.
    pub fn push(&self, f: Lines, b: &[u8]) -> bool {
        let mut r = lock(&self.ring);
        let mut kept = true;
        if r.n >= SLOTS {
            r.head = r.head.saturating_add(1).checked_rem(SLOTS).unwrap_or(0);
            r.n = r.n.saturating_sub(1);
            r.unreported = r.unreported.saturating_add(1);
            r.dropped = r.dropped.saturating_add(1);
            kept = false;
        }
        let at = r.head.saturating_add(r.n).checked_rem(SLOTS).unwrap_or(0);
        let off = at.saturating_mul(SLOT);
        let k = r
            .buf
            .get_mut(off..off.saturating_add(SLOT))
            .map_or(0, |dst| copy(dst, b));
        if let Some(l) = r.len.get_mut(at) {
            *l = k;
        }
        if let Some(o) = r.file.get_mut(at) {
            *o = f;
        }
        r.n = r.n.saturating_add(1);
        r.max_n = r.max_n.max(r.n);
        drop(r);
        self.work.notify_one();
        kept
    }

    /// Replace the pending bytes of `d` (newest wins; unwritten older ones are not a drop). Returns their generation, for
    /// `wait`.
    pub fn set(&self, d: Doc, b: &[u8]) -> u64 {
        let mut r = lock(&self.ring);
        let g = r.doc(d).set(b);
        if d == Doc::Status && r.ledger.state == SlotState::Failed {
            r.ledger.state = SlotState::Dirty;
        }
        drop(r);
        self.work.notify_one();
        g
    }

    /// Wait at most `timeout` (zero: only look) until the bytes of generation `gen` of `d` (or newer ones, which replace
    /// them) were written. Some(true): written; Some(false): the write failed; None: not yet (a stalled disk).
    pub fn wait(&self, d: Doc, gen: u64, timeout: Duration) -> Option<bool> {
        let end = Instant::now().checked_add(timeout);
        let mut r = lock(&self.ring);
        while r.doc(d).done < gen {
            let left = end.map_or(timeout, |e| e.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return None;
            }
            r = self
                .idle
                .wait_timeout(r, left)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        Some(r.doc(d).ok)
    }

    /// The count of dropped lines not yet reported, when the ring has room for the report and the line after it
    /// (so the report itself is not dropped at once). Resets the count it returns.
    pub fn take_unreported(&self) -> u64 {
        let mut r = lock(&self.ring);
        if r.unreported == 0 || r.n.saturating_add(2) > SLOTS {
            return 0;
        }
        std::mem::take(&mut r.unreported)
    }

    pub fn stats(&self) -> Stats {
        let r = lock(&self.ring);
        Stats {
            queued: r.n,
            max_queued: r.max_n,
            dropped: r.dropped,
            write_errors: self.write_errors.load(Ordering::Relaxed),
        }
    }

    /// Wait until everything queued is written, at most `timeout` (a stalled disk must not hold the daemon's exit).
    /// True when it drained.
    pub fn flush(&self, timeout: Duration) -> bool {
        let end = Instant::now().checked_add(timeout);
        let mut r = lock(&self.ring);
        while r.n > 0 || r.status.dirty() || r.ledger.dirty() || r.kills.dirty() || r.busy {
            let left = end.map_or(timeout, |e| e.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return false;
            }
            r = self
                .idle
                .wait_timeout(r, left)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        true
    }

    /// The writer thread's loop. Never returns while the daemon runs.
    pub fn run(&self, sink: &mut impl Sink) {
        let mut out = touched(
            SLOT.max(crate::demote::LEDGER_BYTES)
                .max(crate::kills::BYTES),
        );
        loop {
            let mut r = lock(&self.ring);
            let (f, k, gen) = loop {
                if let Some(x) = r.next(&mut out) {
                    break x;
                }
                r.busy = false;
                self.idle.notify_all();
                r = self.work.wait(r).unwrap_or_else(PoisonError::into_inner);
            };
            r.busy = true;
            drop(r);
            // The only file I/O, with the lock released.
            let ok = sink.write(f, out.get(..k).unwrap_or(&[]));
            if !ok {
                self.write_errors.fetch_add(1, Ordering::Relaxed);
            }
            if let File::Doc(d) = f {
                let mut r = lock(&self.ring);
                let s = r.doc(d);
                s.done = gen;
                s.ok = ok;
                // The bytes are still in the slot, unless newer ones came (then it is dirty already).
                if !ok && d == Doc::Ledger && s.state == SlotState::Idle {
                    s.state = SlotState::Failed;
                }
                drop(r);
                self.idle.notify_all();
            }
        }
    }
}

/// Start the writer thread on `sink` through `spawn` (the daemon passes `spawn_thread`; a test passes a failing one).
/// On an Err the caller keeps writing inline.
pub fn start<S, F>(
    shared: &Arc<Shared>,
    mut sink: S,
    spawn: F,
) -> io::Result<std::thread::JoinHandle<()>>
where
    S: Sink + 'static,
    F: FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<std::thread::JoinHandle<()>>,
{
    let s = Arc::clone(shared);
    spawn(Box::new(move || s.run(&mut sink)))
}

/// The real spawn: a named thread with a small fixed stack. Fallible (`Builder::spawn`), never `thread::spawn`.
pub fn spawn_thread(f: Box<dyn FnOnce() + Send>) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("lifeboat-writer".into())
        .stack_size(WRITER_STACK)
        .spawn(f)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
pub(crate) mod tests {
    use super::*;

    /// A sink that records what it got, and blocks every write while its gate is shut (a stalled disk).
    #[derive(Clone)]
    pub struct Gated {
        pub gate: Arc<(Mutex<bool>, Condvar)>,
        pub got: Arc<Mutex<Vec<Vec<u8>>>>,
        pub status: Arc<Mutex<Vec<u8>>>,
    }

    impl Gated {
        pub fn new(open: bool) -> Gated {
            Gated {
                gate: Arc::new((Mutex::new(open), Condvar::new())),
                got: Arc::default(),
                status: Arc::default(),
            }
        }
        fn pass(&self) {
            let (m, c) = &*self.gate;
            let mut open = m.lock().unwrap();
            while !*open {
                open = c.wait(open).unwrap();
            }
        }
        pub fn open(&self) {
            let (m, c) = &*self.gate;
            *m.lock().unwrap() = true;
            c.notify_all();
        }
        pub fn lines(&self) -> Vec<String> {
            self.got
                .lock()
                .unwrap()
                .iter()
                .map(|l| String::from_utf8_lossy(l).into_owned())
                .collect()
        }
    }

    impl Sink for Gated {
        fn write(&mut self, f: File, b: &[u8]) -> bool {
            self.pass();
            match f {
                File::Doc(Doc::Status) => *self.status.lock().unwrap() = b.to_vec(),
                File::Doc(Doc::Ledger) => {}
                File::Doc(Doc::Kills) | File::Lines(_) => self.got.lock().unwrap().push(b.to_vec()),
            }
            true
        }
    }

    #[test]
    fn a_kill_record_goes_before_queued_lines_and_a_stalled_disk_only_delays_the_kill() {
        let g = Gated::new(false);
        let s = Shared::new();
        let _h = start(&s, g.clone(), spawn_thread).unwrap();
        s.push(Lines::Log, b"a");
        s.push(Lines::Log, b"b");
        let gen = s.set(Doc::Kills, b"K");
        // The disk is stalled: the wait ends at its timeout with None, and the kill goes on.
        let t0 = Instant::now();
        assert_eq!(s.wait(Doc::Kills, gen, Duration::from_millis(100)), None);
        assert!(t0.elapsed() < Duration::from_secs(2));
        g.open();
        assert_eq!(s.wait(Doc::Kills, gen, Duration::from_secs(5)), Some(true));
        assert!(s.flush(Duration::from_secs(5)));
        assert_eq!(s.wait(Doc::Kills, gen, Duration::ZERO), Some(true));
        // The record was written before the line queued ahead of it ("a" may already be in the writer's hands).
        let got = g.lines();
        let at = |x: &str| got.iter().position(|l| l == x).unwrap();
        assert!(at("K") < at("b"), "{got:?}");
    }

    /// A sink whose first ledger write fails (a full disk), then works.
    struct FailOnce {
        ledgers: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Sink for FailOnce {
        fn write(&mut self, f: File, b: &[u8]) -> bool {
            if f != File::Doc(Doc::Ledger) {
                return true;
            }
            let mut l = self.ledgers.lock().unwrap();
            l.push(b.to_vec());
            l.len() > 1
        }
    }

    #[test]
    fn a_failed_ledger_write_is_retried_after_the_next_status_and_not_in_a_loop() {
        let s = Shared::new();
        let ledgers: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let h = start(
            &s,
            FailOnce {
                ledgers: Arc::clone(&ledgers),
            },
            spawn_thread,
        )
        .unwrap();
        s.set(Doc::Ledger, b"L1");
        assert!(s.flush(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(ledgers.lock().unwrap().len(), 1, "no busy retry");
        s.set(Doc::Status, b"S");
        assert!(s.flush(Duration::from_secs(10)));
        assert_eq!(
            *ledgers.lock().unwrap(),
            [b"L1".to_vec(), b"L1".to_vec()],
            "retried once"
        );
        // Negative control: after a success, a status write does not write the ledger again.
        s.set(Doc::Status, b"S2");
        assert!(s.flush(Duration::from_secs(10)));
        assert_eq!(ledgers.lock().unwrap().len(), 2);
        drop(h);
    }

    #[test]
    fn a_demotion_waits_for_its_ledger_write_and_hears_a_failure_or_a_stall() {
        // The first ledger write fails: the wait says so (the demotion is postponed); the next works.
        let s = Shared::new();
        let ledgers: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let _h = start(
            &s,
            FailOnce {
                ledgers: Arc::clone(&ledgers),
            },
            spawn_thread,
        )
        .unwrap();
        let g1 = s.set(Doc::Ledger, b"L1");
        assert_eq!(s.wait(Doc::Ledger, g1, Duration::from_secs(5)), Some(false));
        let g2 = s.set(Doc::Ledger, b"L2");
        assert_eq!(s.wait(Doc::Ledger, g2, Duration::from_secs(5)), Some(true));
        // A stalled disk: the wait ends at its timeout with None.
        let s = Shared::new();
        let g = Gated::new(false);
        let _h = start(&s, g.clone(), spawn_thread).unwrap();
        s.push(Lines::Log, b"a");
        let gen = s.set(Doc::Ledger, b"L");
        assert_eq!(s.wait(Doc::Ledger, gen, Duration::from_millis(100)), None);
        g.open();
        assert_eq!(s.wait(Doc::Ledger, gen, Duration::from_secs(5)), Some(true));
    }

    #[test]
    fn a_full_ring_drops_the_oldest_and_counts_each_drop() {
        // No writer thread: nothing drains, so the ring fills.
        let s = Shared::new();
        for i in 0..SLOTS {
            assert!(
                s.push(Lines::Log, format!("{i}\n").as_bytes()),
                "line {i} fits"
            );
        }
        assert_eq!(
            s.stats().dropped,
            0,
            "negative control: a ring that is just full drops nothing"
        );
        assert_eq!(s.take_unreported(), 0);
        for i in 0..3 {
            assert!(!s.push(Lines::Log, format!("late {i}\n").as_bytes()));
        }
        let st = s.stats();
        assert_eq!((st.queued, st.dropped, st.max_queued), (SLOTS, 3, SLOTS));
        assert_eq!(
            s.take_unreported(),
            0,
            "no report while there is no room for it"
        );
        // Drain through a writer: the three oldest (0, 1, 2) are gone, the newest are there.
        let g = Gated::new(true);
        let h = start(&s, g.clone(), spawn_thread).unwrap();
        assert!(s.flush(Duration::from_secs(10)));
        let got = g.lines();
        assert_eq!(got.len(), SLOTS);
        assert_eq!(got[0], "3\n");
        assert_eq!(got[SLOTS - 1], "late 2\n");
        assert_eq!(s.take_unreported(), 3, "reported once, when there is room");
        assert_eq!(s.take_unreported(), 0);
        assert_eq!(s.stats().dropped, 3, "the total stays");
        drop(h);
    }

    #[test]
    fn a_blocked_writer_never_blocks_a_push_and_status_is_newest_wins() {
        let s = Shared::new();
        let g = Gated::new(false);
        let _h = start(&s, g.clone(), spawn_thread).unwrap();
        let t = Instant::now();
        for i in 0..(SLOTS * 4) {
            s.push(Lines::Log, format!("{i}\n").as_bytes());
            s.set(Doc::Status, format!("status {i}").as_bytes());
        }
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "pushes did not wait for the disk"
        );
        assert!(
            !s.flush(Duration::from_millis(50)),
            "a stalled writer: flush times out"
        );
        assert!(s.stats().dropped > 0);
        g.open();
        assert!(s.flush(Duration::from_secs(10)));
        assert_eq!(
            &*g.status.lock().unwrap(),
            format!("status {}", SLOTS * 4 - 1).as_bytes()
        );
    }

    #[test]
    fn a_failed_spawn_is_an_error_not_a_panic() {
        let s = Shared::new();
        let r = start(&s, Gated::new(true), |_| Err(io::Error::other("refused")));
        assert!(r.is_err());
        // Negative control: the real spawn works.
        assert!(start(&s, Gated::new(true), spawn_thread).is_ok());
    }

    /// Each write: the file and the bytes.
    type Got = Arc<Mutex<Vec<(File, Vec<u8>)>>>;

    /// Records which file each line went to.
    #[derive(Clone, Default)]
    struct Two(Got);

    impl Sink for Two {
        fn write(&mut self, f: File, b: &[u8]) -> bool {
            self.0.lock().unwrap().push((f, b.to_vec()));
            true
        }
    }

    #[test]
    fn an_overload_line_goes_to_its_own_file_in_order() {
        let (s, sink) = (Shared::new(), Two::default());
        let _h = start(&s, sink.clone(), spawn_thread).unwrap();
        s.push(Lines::Log, b"a");
        s.push(Lines::Overload, b"o");
        s.push(Lines::Log, b"b");
        assert!(s.flush(Duration::from_secs(5)));
        let got = sink.0.lock().unwrap().clone();
        let want = [
            (File::Lines(Lines::Log), b"a".to_vec()),
            (File::Lines(Lines::Overload), b"o".to_vec()),
            (File::Lines(Lines::Log), b"b".to_vec()),
        ];
        assert_eq!(got, want);
    }
}
