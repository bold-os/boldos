//! The log (`<state>/lifeboat.jsonl`, 16 MB cap, one rotation) and `<state>/status.json`, written from fixed
//! buffers. A line is formatted into a stack buffer with `core::fmt` (no allocation) and written with one
//! `write_all` to a file kept open in append mode. A failed write is counted and dropped: it never blocks a kill.
//! The daemon starts a writer thread (`crate::writer`, `Log::start_writer`): from then on `event` and `status` only
//! copy the formatted bytes into its ring, and the poll thread does no file I/O. Without the thread (a failed
//! spawn, or a test) the same bytes are written inline through `Files`.
//!
//! One JSON object per line:
//! `{"ts":ms,"mono":ms,"ev":"...","mode":"dry-run|armed","tier":"normal|last-resort|last-resort-group"|null,"pid":,"start":,"uid":,"path":"","tree_footprint_mb":,
//! "growth_mb_min":,"pgid":,"start_s":,"rule":"","avail_pct":,"kernel_level":,"swap_headroom":,"free_mb":,"reason":""}`. The victim
//! fields are `null` on a line that has no process.

use crate::buf::{Buf, LINE};
use crate::decide::Sys;
use crate::kill::{self, KillOutcome, List};
use crate::mlock::LockedJson as _;
use crate::rules::{LastResort, Mode};
use crate::writer::{self, Doc, Lines, Shared, Sink as _};
use bold_lifeboat_contract::log as files;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The log is rotated to `lifeboat.jsonl.1` above this size.
pub const LOG_CAP: u64 = 16 << 20;

/// The process a line is about.
#[derive(Clone, Copy, Debug)]
pub struct Victim<'a> {
    pub pid: i32,
    pub start_us: u64,
    pub uid: u32,
    pub path: &'a [u8],
    pub tree_fp: u64,
    /// Growth over the last window, in MB per minute. The last-resort tier: over its footprint readings
    /// (`crate::growth`); 0 also when there are none.
    pub growth_mb_min: i64,
    /// Which rules chose it: `TIER_NORMAL` (the uid-scoped rules), `TIER_LAST_RESORT` (any uid) or
    /// `TIER_LAST_RESORT_GROUP` (any uid, a whole process group).
    pub tier: &'static str,
    /// The process group of the process (the log's `pgid`: a reader matches a killed child to its service by it).
    pub pgid: i32,
    /// The rule or policy entry that chose it (the log's `rule`): `disposable`, `runaway`, `grower`, `disk`, `cpu`,
    /// `cpu-spin`, `tier:<name>`, `pid:<name>`, `last-resort`, `last-resort-group` (`docs/history/lifeboat-design-and-experiments.md`, "Log").
    pub rule: &'a str,
}

pub const TIER_NORMAL: &str = "normal";
pub const TIER_LAST_RESORT: &str = "last-resort";
/// The last-resort tier chose a whole process group (no single process reached the floor); the line's pid is the
/// group's leader and `tree_footprint_mb` the group's total.
pub const TIER_LAST_RESORT_GROUP: &str = "last-resort-group";
/// A maintenance restart (`crate::maint`): a leaking launchd daemon restarted on a footprint line.
pub const TIER_MAINTENANCE: &str = "maintenance";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub would_kill: u64,
    /// The demotion lines (`crate::demote`): `demote`, `would-demote`, and `lift` plus `demote-restore`.
    pub demotes: u64,
    pub would_demote: u64,
    /// Processes recorded because they inherited a demotion at fork (`demote-inherited` lines sum them).
    pub inherited: u64,
    pub lifts: u64,
    pub kills: u64,
    pub skips: u64,
    pub refusals: u64,
    /// Kills where the whole tree left on SIGTERM (no SIGKILL needed).
    pub term_exits: u64,
    /// The last-resort tier's `would-kill` and `kill` lines (not in `would_kill` and `kills`).
    pub last_resort_would_kill: u64,
    pub last_resort_kills: u64,
}

/// What status.json reports besides the counts (one struct, so a field cannot be passed in the wrong place).
#[derive(Clone, Copy, Debug)]
pub struct StatusIn<'a> {
    /// The EFFECTIVE mode: what the daemon acts on (dry-run after any refused rules file).
    pub mode: Mode,
    pub level: &'a str,
    pub mono_ms: u64,
    pub sys: Option<&'a Sys>,
    /// "ok", or why the rules were refused and what runs instead.
    pub rules: &'a str,
    pub rules_ok: bool,
    pub old_reaper_fresh: bool,
    /// Polls since the daemon started.
    pub polls: u64,
    /// The process list could not be read whole this poll.
    pub blind: bool,
    pub procs: usize,
    pub capacity: usize,
    pub ballast: &'a str,
    /// The swap reserve: "present", "released" (the lifeboat deleted it), or "absent".
    pub reserve: &'a str,
    /// Wall time of the last release (0: none since start).
    pub reserve_released_ts: u64,
    /// The last-resort tier's EFFECTIVE mode ("off", "dry-run", "armed"), and whether its trigger held this poll.
    pub last_resort: &'a str,
    pub last_resort_trigger: bool,
    /// The owner's policy file: "off", "absent", "ok: ..." or "refused: ..." (`crate::hints::State::text`).
    pub hints: &'a str,
    /// Seconds since the policy file's mtime (`crate::hints::State::age_s`); None: no policy file.
    pub hints_age_s: Option<u64>,
    /// Processes the lifeboat holds in the background now (`crate::demote::Ledger`).
    pub demoted: usize,
    /// Of `demoted`, the entries whose lift failed and is retried (`demote::Hold::LiftOwed`).
    pub lift_pending: usize,
    /// The rules file the daemon last read (`strict::stamp_of` at its last load, good or refused). status.json
    /// `rules_ino` and `rules_mtime` (null: no file, or it could not be read): a reader that wrote the rules
    /// (the uninstall script) tells a status written after its change from a stale one (review round 3).
    pub rules_stamp: Option<bold_lifeboat_contract::strict::Stamp>,
    /// Running inside a guest VM (`"guest"`: the rules' `guest` key, or `kern.hv_vmm_present`).
    pub guest: bool,
    /// The host hint file: "off", "absent", "ok: ...", "stale: ..." or "refused: ..." (`crate::host::State::text`).
    pub host: &'a str,
    /// Seconds since the hint file's mtime; None: no hint in force.
    pub host_age_s: Option<u64>,
    /// The swarm rule's host trigger at the last window: "hot", "busy" or "calm" (status.json `swarm_trigger`). None:
    /// no window yet, or the swarm rule is off.
    pub swarm_trigger: Option<&'static str>,
    /// Maintenance restarts (`crate::maint`): "off", or one short state per target.
    pub maintenance: &'a str,
}

/// One append-only JSON lines file, rotated once (to `<name>.1`) above its cap. Root:wheel 0644, no symlink followed.
struct Appender {
    path: PathBuf,
    rotated: PathBuf,
    cap: u64,
    file: Option<File>,
    size: u64,
}

impl Appender {
    fn new(dir: &Path, name: &str, cap: u64) -> Appender {
        Appender {
            path: dir.join(name),
            rotated: dir.join(format!("{name}.1")),
            cap,
            file: None,
            size: 0,
        }
    }

    fn open(&mut self) {
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o644)
            .custom_flags(bold_lifeboat_contract::checked::O_NOFOLLOW)
            .open(&self.path)
            .ok();
        self.size = self
            .file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.len());
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::rename(&self.path, &self.rotated);
        self.open();
    }

    /// Append `b`; the file is opened (created) at the first line, so a file that never gets a line never exists.
    fn append(&mut self, b: &[u8]) -> bool {
        if self.file.is_none() {
            self.open();
        }
        let ok = match self.file.as_mut() {
            Some(f) => f.write_all(b).is_ok(),
            None => false,
        };
        if ok {
            self.size = self.size.saturating_add(b.len() as u64);
            if self.size > self.cap {
                self.rotate();
            }
        } else {
            // Reopen on the next line: the file may have been removed, or the disk freed.
            self.file = None;
        }
        ok
    }
}

/// The files: `lifeboat.jsonl` (append, rotated over the cap), the overload log (`crate::overload`, the same way at
/// its own cap) and `status.json` (temp file, then rename). Used by the writer thread, or inline by the poll thread
/// when there is none.
pub struct Files {
    log: Appender,
    overload: Appender,
    status: PathBuf,
    status_tmp: PathBuf,
    ledger: PathBuf,
    ledger_tmp: PathBuf,
    kills: PathBuf,
    kills_tmp: PathBuf,
}

impl Files {
    /// Paths are built once here. Creating `dir` (0755) is tried; a failure only means lines are dropped.
    pub fn new(dir: &Path) -> Files {
        let _ = std::fs::create_dir_all(dir);
        let mut f = Files {
            log: Appender::new(dir, files::LOG, LOG_CAP),
            overload: Appender::new(dir, crate::overload::FILE, crate::overload::CAP),
            status: dir.join(files::STATUS),
            status_tmp: dir.join(".status.json.tmp"),
            ledger: dir.join(crate::demote::FILE),
            ledger_tmp: dir.join(".demotions.json.tmp"),
            kills: dir.join(crate::kills::FILE),
            kills_tmp: dir.join(".kills.json.tmp"),
        };
        f.log.open();
        f
    }
}

impl writer::Sink for Files {
    fn write(&mut self, f: writer::File, b: &[u8]) -> bool {
        use writer::File::{Doc as D, Lines as L};
        match f {
            L(Lines::Log) => self.log.append(b),
            L(Lines::Overload) => self.overload.append(b),
            D(Doc::Status) => replace_file(&self.status_tmp, &self.status, b, 0o644),
            D(Doc::Ledger) => replace_file(&self.ledger_tmp, &self.ledger, b, 0o600),
            // 0644: the supervisor (`_boldsvc`) reads it.
            D(Doc::Kills) => replace_file(&self.kills_tmp, &self.kills, b, 0o644),
        }
    }
}

/// Write `b` to `tmp` (no symlink followed), then rename it over `path`.
fn replace_file(tmp: &Path, path: &Path, b: &[u8], mode: u32) -> bool {
    (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .custom_flags(bold_lifeboat_contract::checked::O_NOFOLLOW)
            .open(tmp)?;
        f.write_all(b)?;
        std::fs::rename(tmp, path)
    })()
    .is_ok()
}

/// Where the bytes go.
enum Out {
    Inline(Box<Files>),
    Thread(Arc<Shared>, std::thread::JoinHandle<()>),
}

/// What `Writes::put` did with the bytes.
enum Put {
    /// Written on this thread, or not (a failed write).
    Inline(bool),
    /// Handed to the writer thread: a doc's generation, for `Shared::wait` (0 for a line).
    Queued(u64),
}

/// The way to the files: the writer thread, or inline without one.
struct Writes {
    dir: PathBuf,
    out: Out,
    /// Failed inline writes (the writer thread counts its own).
    errors: u64,
}

impl Writes {
    /// A writer thread that ended (it panicked) is replaced by inline writes, once.
    fn check(&mut self) {
        if let Out::Thread(_, h) = &self.out {
            if h.is_finished() {
                self.out = Out::Inline(Box::new(Files::new(&self.dir)));
            }
        }
    }

    fn thread(&self) -> Option<&Arc<Shared>> {
        match &self.out {
            Out::Thread(s, _) => Some(s),
            Out::Inline(_) => None,
        }
    }

    fn put(&mut self, f: writer::File, b: &[u8]) -> Put {
        self.check();
        match &mut self.out {
            Out::Inline(files) => {
                let ok = files.write(f, b);
                if !ok {
                    self.errors = self.errors.saturating_add(1);
                }
                Put::Inline(ok)
            }
            Out::Thread(s, _) => match f {
                writer::File::Lines(l) => {
                    s.push(l, b);
                    Put::Queued(0)
                }
                writer::File::Doc(d) => Put::Queued(s.set(d, b)),
            },
        }
    }
}

/// How long the poll thread waits for the writer to save a kill record or a demotion's entry.
const WAIT: std::time::Duration = std::time::Duration::from_millis(crate::kills::WAIT_MS);
/// `Shared::wait` with this only looks.
const NOW: std::time::Duration = std::time::Duration::ZERO;

pub struct Log {
    writes: Writes,
    line: Buf<LINE>,
    pub counts: Counts,
    /// The last event name and its wall time (for status.json).
    pub last_ev: &'static str,
    pub last_ev_ts: u64,
    /// What the daemon locked at start (status.json `mlock`; null before it ran).
    pub mlock: Option<crate::mlock::Locked>,
    /// The poll loop's stall counters (`crate::stall`; status.json `stall`, null before the first poll).
    pub stall: Option<crate::stall::Stats>,
    /// The kernel-table and resource readings of the last poll (status.json `resources`; null before the first).
    pub resources: Option<crate::readings::Snapshot>,
    /// Time spent in `event` and `status` since the last `take_io_us` (the stall line's `log` figure).
    io_us: u64,
    /// The kill record (`crate::kills`): the book, its buffer, and when and with what header it was last written.
    kills: crate::kills::Book,
    kills_buf: Box<Buf<{ crate::kills::BYTES }>>,
    kills_head: Option<crate::kills::Head>,
    kills_written_ms: u64,
    /// Rewrite at the next tick (a failed write, a forgotten kill).
    kills_dirty: bool,
    /// `start_writer` was called: the daemon wants its file writes off the poll thread. With no writer thread left
    /// (it ended, or never started), `ledger_durable` then saves nothing and a demotion waits (review round 3).
    writer_wanted: bool,
    /// The generation of the last record handed to the writer thread, while its outcome is unread.
    kills_unread: Option<u64>,
    /// The last write failed or was late; logged once until one works.
    kills_failing: bool,
}

/// The mode of the last-resort tier's lines and kills (its own, not the uid-scoped rules'). `Off` never acts; its
/// `skip` lines say dry run.
pub fn tier_mode(lr: LastResort) -> Mode {
    match lr {
        LastResort::Armed => Mode::Armed,
        LastResort::DryRun | LastResort::Off => Mode::DryRun,
    }
}

/// The same victim's `would-kill` line at most once per this (dry run).
const WOULD_KILL_REPEAT_MS: u64 = 60_000;

/// The last `would-kill` line of one rule: (pid, start time, when).
#[derive(Clone, Copy, Debug, Default)]
pub struct Repeat(i32, u64, u64);

impl Repeat {
    /// Was a line for this process written less than `WOULD_KILL_REPEAT_MS` ago? When not, one is written now.
    pub fn again(&mut self, pid: i32, start_us: u64, now: u64) -> bool {
        let same = (self.0, self.1) == (pid, start_us)
            && now.saturating_sub(self.2) < WOULD_KILL_REPEAT_MS;
        if !same {
            *self = Repeat(pid, start_us, now);
        }
        same
    }
}

pub fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

impl Log {
    /// Inline writes until `start_writer`. Creating `dir` (0755) is tried; a failure only means lines are dropped.
    pub fn new(dir: &Path) -> Log {
        Log {
            writes: Writes {
                dir: dir.to_path_buf(),
                out: Out::Inline(Box::new(Files::new(dir))),
                errors: 0,
            },
            line: Buf::default(),
            counts: Counts::default(),
            last_ev: "",
            last_ev_ts: 0,
            mlock: None,
            stall: None,
            resources: None,
            io_us: 0,
            kills: crate::kills::Book::default(),
            kills_buf: Box::default(),
            kills_head: None,
            kills_written_ms: 0,
            kills_dirty: false,
            writer_wanted: false,
            kills_unread: None,
            kills_failing: false,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.writes.dir
    }

    /// Move the file writes to a writer thread (`crate::writer`). On a failed spawn the error is returned and the
    /// writes stay inline (the caller logs it).
    pub fn start_writer(&mut self) -> std::io::Result<()> {
        self.start_writer_with(Files::new(&self.writes.dir), writer::spawn_thread)
    }

    /// `start_writer` with the sink and the spawn given (tests: a sink that blocks, a spawn that fails).
    pub fn start_writer_with<S, F>(&mut self, sink: S, spawn: F) -> std::io::Result<()>
    where
        S: writer::Sink + 'static,
        F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    {
        if self.threaded() {
            return Ok(());
        }
        self.writer_wanted = true;
        let shared = Shared::new();
        let h = writer::start(&shared, sink, spawn)?;
        self.writes.out = Out::Thread(shared, h);
        Ok(())
    }

    /// The writer thread's ring, for another thread's lines (`crate::maint`); None without a writer thread.
    pub fn line_sink(&self) -> Option<Arc<Shared>> {
        self.writes.thread().cloned()
    }

    /// Is a writer thread taking the writes?
    pub fn threaded(&self) -> bool {
        self.writes.thread().is_some()
    }

    /// Wait up to `timeout` for the writer to write what is queued (the daemon's exit). True when drained.
    pub fn flush(&self, timeout: std::time::Duration) -> bool {
        self.writes.thread().is_none_or(|s| s.flush(timeout))
    }

    /// Microseconds spent in `event` and `status` since the last call.
    pub fn take_io_us(&mut self) -> u64 {
        std::mem::take(&mut self.io_us)
    }

    /// The write errors so far, inline and the writer thread's.
    pub fn write_errors(&self) -> u64 {
        let t = self.queue_stats().map_or(0, |s| s.write_errors);
        self.writes.errors.saturating_add(t)
    }

    /// The writer's queue, for status.json (None: inline).
    pub fn queue_stats(&self) -> Option<writer::Stats> {
        self.writes.thread().map(|s| s.stats())
    }

    /// One log line. `mono_ms`: the monotonic clock. Never fails, never blocks on an error.
    pub fn event(
        &mut self,
        ev: &'static str,
        mode: Mode,
        mono_ms: u64,
        v: Option<&Victim>,
        s: Option<&Sys>,
        reason: &str,
    ) {
        self.event_with(ev, mode, mono_ms, v, s, reason, b"");
    }

    /// `event` with no victim and no reading.
    pub fn note(&mut self, ev: &'static str, mode: Mode, mono_ms: u64, reason: &str) {
        self.event(ev, mode, mono_ms, None, None, reason);
    }

    /// `event` with extra JSON fields (`tail`: `,"key":...`, already formatted) before `reason`. Only the
    /// resource lines (`crate::sensors`) carry them: `key`, `value`, `limit`, `pct`, `edge`, `action`. The line
    /// goes out through `Writes::put` like every other (the writer's ring, or inline without the thread).
    #[allow(clippy::too_many_arguments)]
    pub fn event_with(
        &mut self,
        ev: &'static str,
        mode: Mode,
        mono_ms: u64,
        v: Option<&Victim>,
        s: Option<&Sys>,
        reason: &str,
        tail: &[u8],
    ) {
        let t0 = std::time::Instant::now();
        self.writes.check();
        if let Some(s) = self.writes.thread() {
            let n = s.take_unreported();
            if n > 0 {
                let mut r: Buf<160> = Buf::default();
                let _ = write!(
                    r,
                    "{n} log lines were dropped: the writer fell behind (a queue of {} lines)",
                    writer::SLOTS
                );
                format_line(
                    &mut self.line,
                    "dropped",
                    mode,
                    wall_ms(),
                    mono_ms,
                    None,
                    None,
                    r.as_str(),
                );
                self.put_line();
            }
        }
        let c = &mut self.counts;
        let lr = v.is_some_and(|v| v.tier == TIER_LAST_RESORT || v.tier == TIER_LAST_RESORT_GROUP);
        match ev {
            "would-kill" if lr => {
                c.last_resort_would_kill = c.last_resort_would_kill.saturating_add(1)
            }
            "kill" if lr => c.last_resort_kills = c.last_resort_kills.saturating_add(1),
            "would-kill" => c.would_kill = c.would_kill.saturating_add(1),
            "kill" => c.kills = c.kills.saturating_add(1),
            "skip" => c.skips = c.skips.saturating_add(1),
            "demote" => c.demotes = c.demotes.saturating_add(1),
            "would-demote" => c.would_demote = c.would_demote.saturating_add(1),
            "lift" | "demote-restore" if v.is_some() => c.lifts = c.lifts.saturating_add(1),
            "refuse" => c.refusals = c.refusals.saturating_add(1),
            _ => {}
        }
        let ts = wall_ms();
        self.last_ev = ev;
        self.last_ev_ts = ts;
        format_line_with(&mut self.line, ev, mode, ts, mono_ms, v, s, reason, tail);
        self.put_line();
        self.add_io(t0);
    }

    fn put_line(&mut self) {
        let f = writer::File::Lines(Lines::Log);
        self.writes.put(f, self.line.bytes());
    }

    /// One overload log line (`crate::overload`, formatted with its newline): into the writer's ring, or inline.
    /// Never fails, never blocks on an error.
    pub fn overload(&mut self, b: &[u8]) {
        let t0 = std::time::Instant::now();
        self.writes.put(writer::File::Lines(Lines::Overload), b);
        self.add_io(t0);
    }

    fn add_io(&mut self, t0: std::time::Instant) {
        let us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.io_us = self.io_us.saturating_add(us);
    }

    /// Replace `<state>/demotions.json` (`crate::demote`): the writer's ledger slot (newest wins; the writer retries a
    /// failed write at the next status.json), or inline. False when an inline write failed.
    pub fn ledger(&mut self, b: &[u8]) -> bool {
        let t0 = std::time::Instant::now();
        let put = self.writes.put(writer::File::Doc(Doc::Ledger), b);
        self.add_io(t0);
        !matches!(put, Put::Inline(false))
    }

    /// Replace `<state>/demotions.json` and wait for it: true only when the file now holds `b`. A demotion is made
    /// only after its entry is saved (`crate::demote::Ledger::reconcile_with`, intent first). With the writer thread
    /// this waits at most `kills::WAIT_MS` (a stalled disk postpones the demotion to the next window; it never holds
    /// the poll longer). Without it, in the daemon (the thread ended, or its spawn failed: `writer_wanted`), nothing
    /// is written and the answer is false: the demotion waits (review round 3, Astra #6: an inline write on a stalled
    /// disk held the poll without bound, before the last-resort tier). A demotion is never urgent; the kills and the
    /// last-resort tier do not depend on it. Only a Log that never asked for a writer (the tests) writes inline here.
    pub fn ledger_durable(&mut self, b: &[u8]) -> bool {
        let t0 = std::time::Instant::now();
        self.writes.check();
        if self.writer_wanted && !self.threaded() {
            return false;
        }
        let saved = match self.writes.put(writer::File::Doc(Doc::Ledger), b) {
            Put::Inline(ok) => ok,
            // Late (None) is not an error: the slot is still written later.
            Put::Queued(g) => self.wait(Doc::Ledger, g, WAIT) == Some(true),
        };
        self.add_io(t0);
        saved
    }

    /// `Shared::wait`; None without the thread.
    fn wait(&self, d: Doc, gen: u64, timeout: std::time::Duration) -> Option<bool> {
        self.writes.thread()?.wait(d, gen, timeout)
    }

    /// The kills of an earlier lifeboat's `kills.json` (read at start; `crate::kills::Book::load`). How many were kept.
    pub fn load_kills(&mut self, text: &str) -> usize {
        self.kills.load(text, wall_ms())
    }

    /// Record a kill and write `kills.json` BEFORE its first signal. With the writer thread this waits at most
    /// `kills::WAIT_MS` for the write; a failed or late write never stops the kill: it logs one `kills` line (once
    /// until a write works) and the file is written again later. When the previous record is still not written (a
    /// stalled disk), the new one is handed over without waiting again. Without the writer thread (it died, or never
    /// started) nothing is written here: an inline write on a hung disk would hold the kill without bound, so the
    /// record waits for `kills_tick`, after the signal. Allocates nothing.
    pub fn record_kill(
        &mut self,
        h: crate::kills::Head,
        mut k: crate::kills::Kill,
        mode: Mode,
        mono_ms: u64,
    ) {
        // `mode` is the mode of the rule that signals (the last-resort tier has its own).
        k.armed = mode == Mode::Armed;
        self.kills.push(k);
        self.writes.check();
        if !self.threaded() {
            self.kills_dirty = true;
            return;
        }
        let stalled = self
            .kills_unread
            .is_some_and(|g| self.wait(Doc::Kills, g, NOW).is_none());
        let r = self.write_kills(h, !stalled);
        match r {
            Some(true) => self.kills_failing = false,
            Some(false) => {
                self.kills_dirty = true;
                self.kills_failed(mode, mono_ms, "the write failed");
            }
            None if stalled => self.kills_failed(
                mode,
                mono_ms,
                "the writer has not finished the previous one (a slow disk)",
            ),
            None => self.kills_failed(
                mode,
                mono_ms,
                "the writer did not finish it within 200 ms (a slow disk)",
            ),
        }
    }

    /// SIGKILL to one process: the kill record, the signal (`kill::one`), the record taken back when no SIGKILL was
    /// delivered, and the outcome at the end of `reason`. The caller writes the line. `uid` is the plan's, like the pid and
    /// start time in `k`.
    #[allow(clippy::too_many_arguments)]
    pub fn kill_one<const N: usize>(
        &mut self,
        os: &mut impl kill::Os,
        h: crate::kills::Head,
        k: crate::kills::Kill,
        uid: u32,
        list: List,
        mode: Mode,
        mono_ms: u64,
        reason: &mut Buf<N>,
    ) -> KillOutcome {
        self.record_kill(h, k, mode, mono_ms);
        let out = kill::one(os, (k.pid, k.start_us, uid), list);
        if out != KillOutcome::Killed {
            self.forget_kill(k.pid, k.start_us);
        }
        out.say(reason);
        out
    }

    /// A recorded kill that did not happen (a check refused it, or its SIGKILL failed): out of the next write.
    pub fn forget_kill(&mut self, pid: i32, start_us: u64) {
        if self.kills.forget(pid, start_us) {
            self.kills_dirty = true;
        }
    }

    /// Once a poll: rewrite `kills.json` when its header changed, a write failed or a kill was forgotten, and at
    /// least every `kills::REWRITE_MS`. Does not wait for the writer.
    pub fn kills_tick(&mut self, h: crate::kills::Head, mode: Mode, mono_ms: u64) {
        if let Some(g) = self.kills_unread {
            let outcome = self.wait(Doc::Kills, g, NOW);
            if outcome.is_some() || !self.threaded() {
                self.kills_unread = None;
            }
            match outcome {
                Some(true) => self.kills_failing = false,
                Some(false) => {
                    self.kills_dirty = true;
                    self.kills_failed(mode, mono_ms, "the write failed");
                }
                None => {}
            }
        }
        let due = self.kills_dirty
            || self.kills_head != Some(h)
            || wall_ms().saturating_sub(self.kills_written_ms) >= crate::kills::REWRITE_MS;
        if due && self.kills_unread.is_none() {
            match self.write_kills(h, false) {
                Some(true) => self.kills_failing = false,
                Some(false) => {
                    self.kills_dirty = true;
                    self.kills_failed(mode, mono_ms, "the write failed");
                }
                None => {}
            }
        }
    }

    /// Format and hand over the file. Inline: Some(the outcome). Thread: with `wait`, Some(the outcome) or None
    /// (late); without, None (`kills_tick` reads the outcome later).
    fn write_kills(&mut self, h: crate::kills::Head, wait: bool) -> Option<bool> {
        let t0 = std::time::Instant::now();
        let now = wall_ms();
        self.kills.write_json(&mut self.kills_buf, h, now);
        self.kills_head = Some(h);
        self.kills_written_ms = now;
        self.kills_dirty = false;
        let f = writer::File::Doc(Doc::Kills);
        let r = match self.writes.put(f, self.kills_buf.bytes()) {
            Put::Inline(ok) => Some(ok),
            Put::Queued(g) => {
                let r = if wait {
                    self.wait(Doc::Kills, g, WAIT)
                } else {
                    None
                };
                self.kills_unread = r.is_none().then_some(g);
                r
            }
        };
        self.add_io(t0);
        r
    }

    fn kills_failed(&mut self, mode: Mode, mono_ms: u64, why: &str) {
        if std::mem::replace(&mut self.kills_failing, true) {
            return;
        }
        let mut r: Buf<200> = Buf::default();
        let _ = write!(
            r,
            "{} was not written: {why}; kills go on, and it is written again at the next poll",
            crate::kills::FILE
        );
        self.event("kills", mode, mono_ms, None, None, r.as_str());
    }

    /// `n` processes recorded as inherited demotions (one `demote-inherited` line).
    pub fn note_inherited(&mut self, n: usize) {
        self.counts.inherited = self.counts.inherited.saturating_add(n as u64);
    }

    /// A kill whose tree left on SIGTERM.
    pub fn note_term_exit(&mut self) {
        self.counts.term_exits = self.counts.term_exits.saturating_add(1);
    }

    /// Rewrite status.json (temp file, then rename). Never fails. `last_poll_ms` is the wall clock of this write
    /// (one per poll), so the gap between polls under load can be sampled.
    pub fn status(&mut self, st: &StatusIn) {
        let t0 = std::time::Instant::now();
        self.writes.check();
        let write_errors = self.write_errors();
        let queue = self.queue_stats();
        let b = &mut self.line;
        b.clear();
        let c = self.counts;
        let now = wall_ms();
        let _ = write!(
            b,
            "{{\"v\":1,\"ts\":{now},\"last_poll_ms\":{now},\"polls\":{},\"mono\":{},\"pid\":{},\"mode\":\"{}\",\"level\":\"{}\",\"rules_ok\":{},\"rules\":\"",
            st.polls,
            st.mono_ms,
            std::process::id(),
            st.mode.name(),
            st.level,
            st.rules_ok
        );
        b.push_json_str(st.rules.as_bytes());
        let _ = write!(
            b,
            "\",\"last_resort\":\"{}\",\"last_resort_trigger\":{},\"blind\":{},\"procs\":{},\"capacity\":{},\"ballast\":\"{}\",\"reserve\":\"{}\",\"reserve_released_ts\":{},\"old_reaper_fresh\":{},\"last_event\":\"{}\",\"last_event_ts\":{},\"avail_pct\":",
            st.last_resort,
            st.last_resort_trigger,
            st.blind,
            st.procs,
            st.capacity,
            st.ballast,
            st.reserve,
            st.reserve_released_ts,
            st.old_reaper_fresh,
            self.last_ev,
            self.last_ev_ts
        );
        match st.sys {
            Some(s) => {
                let _ = write!(
                    b,
                    "{},\"gate_avail_pct\":{},\"level_pct\":",
                    s.avail_pct, s.gate_avail_pct
                );
                b.push_opt(s.level_pct);
                b.push(b",\"vm_avail_pct\":");
                b.push_opt(s.vm_avail_pct);
                let _ = write!(b, ",\"kernel_level\":{}", s.kernel_level);
                b.push(b",\"swapin_delta\":");
                b.push_opt(s.swapin_delta);
                b.push(b",\"swapout_delta\":");
                b.push_opt(s.swapout_delta);
            }
            None => {
                b.push(b"null,\"gate_avail_pct\":null,\"level_pct\":null,\"vm_avail_pct\":null,\"kernel_level\":null,\"swapin_delta\":null,\"swapout_delta\":null");
            }
        }
        b.push(b",\"mlock\":");
        match self.mlock {
            Some(m) => m.write_json(b),
            None => {
                b.push(b"null");
            }
        }
        b.push(b",\"stall\":");
        match self.stall {
            Some(s) => s.write_json(b),
            None => {
                b.push(b"null");
            }
        }
        b.push(b",\"resources\":");
        match self.resources {
            Some(r) => r.write_json(b),
            None => {
                b.push(b"null");
            }
        }
        match queue {
            Some(q) => {
                let _ = write!(
                    b,
                    ",\"writer\":{{\"thread\":true,\"queued\":{},\"max_queued\":{},\"dropped\":{}}}",
                    q.queued, q.max_queued, q.dropped
                );
            }
            None => {
                b.push(
                    b",\"writer\":{\"thread\":false,\"queued\":0,\"max_queued\":0,\"dropped\":0}",
                );
            }
        }
        b.push(b",\"hints\":\"");
        b.push_json_str(st.hints.as_bytes());
        b.push(b"\",\"hints_age_s\":");
        match st.hints_age_s {
            Some(a) => {
                let _ = write!(b, "{a}");
            }
            None => {
                b.push(b"null");
            }
        }
        let _ = write!(b, ",\"guest\":{}", st.guest);
        b.push(b",\"host\":\"");
        b.push_json_str(st.host.as_bytes());
        b.push(b"\",\"host_age_s\":");
        match st.host_age_s {
            Some(a) => {
                let _ = write!(b, "{a}");
            }
            None => {
                b.push(b"null");
            }
        }
        match st.swarm_trigger {
            Some(w) => {
                let _ = write!(b, ",\"swarm_trigger\":\"{w}\"");
            }
            None => {
                b.push(b",\"swarm_trigger\":null");
            }
        }
        b.push(b",\"maintenance\":\"");
        b.push_json_str(st.maintenance.as_bytes());
        b.push(b"\"");
        let _ = write!(b, ",\"demoted\":{}", st.demoted);
        let _ = write!(b, ",\"lift_pending\":{}", st.lift_pending);
        match st.rules_stamp {
            Some(s) => {
                let _ = write!(
                    b,
                    ",\"rules_ino\":{},\"rules_mtime\":{}",
                    s.ino,
                    s.mtime_s()
                );
            }
            None => {
                b.push(b",\"rules_ino\":null,\"rules_mtime\":null");
            }
        }
        let _ = writeln!(
            b,
            ",\"counts\":{{\"would_kill\":{},\"kill\":{},\"term_exits\":{},\"skip\":{},\"refuse\":{},\"write_errors\":{},\"last_resort_would_kill\":{},\"last_resort_kill\":{},\"demote\":{},\"would_demote\":{},\"inherited\":{},\"lift\":{}}}}}",
            c.would_kill,
            c.kills,
            c.term_exits,
            c.skips,
            c.refusals,
            write_errors,
            c.last_resort_would_kill,
            c.last_resort_kills,
            c.demotes,
            c.would_demote,
            c.inherited,
            c.lifts
        );
        self.writes
            .put(writer::File::Doc(Doc::Status), self.line.bytes());
        self.add_io(t0);
    }
}

/// The line format, pure (tests read it back with the JSON parser).
#[allow(clippy::too_many_arguments)]
pub fn format_line<const N: usize>(
    b: &mut Buf<N>,
    ev: &str,
    mode: Mode,
    ts: u64,
    mono_ms: u64,
    v: Option<&Victim>,
    s: Option<&Sys>,
    reason: &str,
) {
    format_line_with(b, ev, mode, ts, mono_ms, v, s, reason, b"");
}

/// `format_line` with extra fields (`tail`, already JSON: `,"key":...`) between `free_mb` and `reason`, so a cut
/// reason never cuts them.
#[allow(clippy::too_many_arguments)]
pub fn format_line_with<const N: usize>(
    b: &mut Buf<N>,
    ev: &str,
    mode: Mode,
    ts: u64,
    mono_ms: u64,
    v: Option<&Victim>,
    s: Option<&Sys>,
    reason: &str,
    tail: &[u8],
) {
    b.clear();
    let _ = write!(
        b,
        "{{\"ts\":{ts},\"mono\":{mono_ms},\"ev\":\"{ev}\",\"mode\":\"{}\"",
        mode.name()
    );
    match v {
        Some(v) => {
            let _ = write!(
                b,
                ",\"tier\":\"{}\",\"pid\":{},\"start\":{},\"uid\":{},\"path\":\"",
                v.tier, v.pid, v.start_us, v.uid
            );
            b.push_json_str(v.path);
            let _ = write!(
                b,
                "\",\"tree_footprint_mb\":{},\"growth_mb_min\":{},\"pgid\":{},\"start_s\":{},\"rule\":\"",
                v.tree_fp >> 20,
                v.growth_mb_min,
                v.pgid,
                v.start_us / 1_000_000
            );
            b.push_json_str(v.rule.as_bytes());
            b.push(b"\"");
        }
        None => {
            b.push(b",\"tier\":null,\"pid\":null,\"start\":null,\"uid\":null,\"path\":null,\"tree_footprint_mb\":null,\"growth_mb_min\":null,\"pgid\":null,\"start_s\":null,\"rule\":null");
        }
    }
    match s {
        Some(s) => {
            let _ = write!(
                b,
                ",\"avail_pct\":{},\"gate_avail_pct\":{},\"level_pct\":",
                s.avail_pct, s.gate_avail_pct
            );
            b.push_opt(s.level_pct);
            b.push(b",\"vm_avail_pct\":");
            b.push_opt(s.vm_avail_pct);
            let _ = write!(
                b,
                ",\"kernel_level\":{},\"swap_headroom\":{},\"free_mb\":{}",
                s.kernel_level, s.swap_headroom, s.free_mb
            );
        }
        None => {
            b.push(b",\"avail_pct\":null,\"gate_avail_pct\":null,\"level_pct\":null,\"vm_avail_pct\":null,\"kernel_level\":null,\"swap_headroom\":null,\"free_mb\":null");
        }
    }
    b.push(tail);
    b.push(b",\"reason\":\"");
    b.push_json_str(reason.as_bytes());
    b.close_line();
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use bold_proto::json;

    fn sys() -> Sys {
        Sys {
            avail_pct: 7,
            gate_avail_pct: 7,
            level_pct: Some(37),
            vm_avail_pct: Some(7),
            kernel_level: 4,
            swap_headroom: false,
            swap_used: 1,
            vm_free_mb: 900,
            reserve_released: false,
            thrash: false,
            swapin_delta: None,
            swapout_delta: Some(7),
            free_mb: 900,
            ballast: crate::decide::Ballast::Spent,
            load1: 1.0,
            ncpu: 8,
            mem_bytes: 1,
        }
    }

    #[test]
    fn a_line_is_one_json_object_with_every_field() {
        let mut b: Buf<4096> = Buf::default();
        let v = Victim {
            pid: 42,
            start_us: 7,
            uid: 501,
            path: b"/opt/x \"q\"\\\n\x01y",
            tree_fp: 3 << 30,
            growth_mb_min: -12,
            tier: TIER_LAST_RESORT,
            pgid: 40,
            rule: "tier:sim\"x",
        };
        format_line(
            &mut b,
            "would-kill",
            Mode::DryRun,
            1,
            2,
            Some(&v),
            Some(&sys()),
            "runaway: \"x\"",
        );
        assert!(b.as_str().ends_with("}\n"));
        let j = json::parse(b.as_str().trim_end()).unwrap();
        for k in [
            "ts",
            "mono",
            "ev",
            "mode",
            "tier",
            "pid",
            "start",
            "uid",
            "path",
            "tree_footprint_mb",
            "growth_mb_min",
            "pgid",
            "start_s",
            "rule",
            "avail_pct",
            "gate_avail_pct",
            "level_pct",
            "vm_avail_pct",
            "kernel_level",
            "swap_headroom",
            "free_mb",
            "reason",
        ] {
            assert!(j.get(k).is_some(), "{k} missing in {}", b.as_str());
        }
        assert_eq!(j.str_of("path").unwrap(), "/opt/x \"q\"\\\n?y");
        assert_eq!(j.num_of("tree_footprint_mb"), Some(3072.0));
        assert_eq!(j.str_of("mode").as_deref(), Some("dry-run"));
        assert_eq!(j.str_of("tier").as_deref(), Some("last-resort"));
        assert_eq!(j.num_of("pgid"), Some(40.0));
        assert_eq!(j.str_of("rule").as_deref(), Some("tier:sim\"x"), "escaped");
        // start stays in µs; start_s is the same instant in whole seconds (readers that join on seconds).
        let v2 = Victim {
            start_us: 1_797_000_000_999_999,
            ..v
        };
        format_line(&mut b, "kill", Mode::Armed, 1, 2, Some(&v2), None, "");
        let j = json::parse(b.as_str().trim_end()).unwrap();
        assert_eq!(j.num_of("start"), Some(1_797_000_000_999_999.0));
        assert_eq!(j.num_of("start_s"), Some(1_797_000_000.0));
        format_line(&mut b, "clear", Mode::Armed, 1, 2, None, None, "");
        let j = json::parse(b.as_str().trim_end()).unwrap();
        assert!(j.field("pid").is_none() && j.get("pid").is_some());
        for k in ["pgid", "start_s", "rule"] {
            assert!(j.field(k).is_none() && j.get(k).is_some(), "{k} is null");
        }
        assert!(j.field("tier").is_none() && j.get("tier").is_some());
    }

    #[test]
    fn an_overlong_reason_is_cut_and_the_line_stays_json() {
        // 384: the fixed null fields alone are about 270 bytes; the real line buffer is 4 KiB.
        let mut b: Buf<384> = Buf::default();
        let long = "é\"x".repeat(200);
        format_line(&mut b, "skip", Mode::Armed, 1, 2, None, None, &long);
        assert!(b.len() <= 384);
        assert!(json::parse(b.as_str().trim_end()).is_ok(), "{}", b.as_str());
        // Negative control: without the cut-back, a line cut at the buffer end does not parse.
        let mut raw: Buf<384> = Buf::default();
        raw.push(&b.bytes()[..100]);
        assert!(json::parse(raw.as_str()).is_err());
    }

    #[test]
    fn a_line_with_a_path_of_control_bytes_stays_json() {
        // A path can hold PATH_MAX - 1 bytes of any value but 0 and '/'.
        for n in 0..bold_sys::PATH_MAX {
            let path = vec![1u8; n];
            let v = Victim {
                pid: 40,
                start_us: 1,
                uid: 501,
                path: &path,
                tree_fp: 0,
                growth_mb_min: 0,
                tier: TIER_NORMAL,
                pgid: 40,
                rule: "x",
            };
            let mut b: Buf<LINE> = Buf::default();
            format_line(&mut b, "kill", Mode::Armed, 1, 2, Some(&v), None, "why");
            let l = json::parse(b.as_str().trim_end()).ok();
            let reason = l.and_then(|l| l.str_of("reason"));
            assert_eq!(reason.as_deref(), Some("why"), "{n} bytes");
        }
    }

    #[test]
    fn without_the_writer_thread_a_kill_record_waits_for_the_tick_and_with_it_lands_first() {
        use crate::kills::{Head, Kill};
        let head = Head {
            mode: "armed",
            last_resort: "armed",
            acting: true,
            level: "act",
        };
        let k = Kill::new(40, 1, 40, wall_ms(), 15, "act", "policy", "tier:x");
        let listed = |d: &Path| {
            let t = std::fs::read_to_string(d.join(crate::kills::FILE)).ok()?;
            let v = json::parse(&t).unwrap();
            Some(v.field("kills").unwrap().as_arr().unwrap().len())
        };
        // Inline (no writer, or a dead one): no write before the signal; the tick writes it.
        let d = std::env::temp_dir().join(format!("lifeboat-kills-in-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut l = Log::new(&d);
        l.record_kill(head, k, Mode::Armed, 1);
        assert_eq!(listed(&d), None, "nothing written before the signal");
        l.kills_tick(head, Mode::Armed, 2);
        assert_eq!(listed(&d), Some(1));
        // Negative control: with the writer thread record_kill hands it over itself, with no tick (the flush only
        // absorbs a slow test box; the 200 ms wait is the writer test's).
        let d2 = std::env::temp_dir().join(format!("lifeboat-kills-th-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d2);
        let mut t = Log::new(&d2);
        t.start_writer().unwrap();
        t.record_kill(head, k, Mode::Armed, 1);
        assert!(t.flush(std::time::Duration::from_secs(10)));
        assert_eq!(listed(&d2), Some(1));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }

    /// What the kill path asked the system, and each write of the kill record, in order.
    type Trace = Arc<std::sync::Mutex<Vec<String>>>;

    /// One process as the kill path finds it: its identity now, whether either protect list names its executable now,
    /// and what kill(2) says.
    struct One {
        now: Option<(u64, u32)>,
        protected: bool,
        signal: Result<(), i32>,
        trace: Trace,
    }

    impl One {
        fn say(&self, s: String) {
            self.trace.lock().unwrap().push(s);
        }
    }

    impl kill::Os for One {
        fn identity(&self, pid: i32) -> Option<(u64, u32)> {
            self.say(format!("identity {pid}"));
            self.now
        }
        fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32> {
            self.say(format!("signal {pid} {sig}"));
            self.signal
        }
        fn sleep_ms(&mut self, _: u64) {
            self.say("sleep".into());
        }
        fn group_within(&mut self, _: i32, _: &[kill::Member]) -> bool {
            self.say("group".into());
            false
        }
        fn now_protected(&mut self, pid: i32, uid: u32) -> bool {
            self.say(format!("hard {pid} {uid}"));
            self.protected
        }
        fn now_protected_but_shell(&mut self, _: i32, _: u32) -> bool {
            self.say("hard but shell".into());
            self.protected
        }
        fn now_last_resort_protected(&mut self, pid: i32) -> bool {
            self.say(format!("last-resort {pid}"));
            self.protected
        }
    }

    /// A sink that notes each write of the kill record in the trace, and keeps its last bytes.
    struct Records(Trace, Arc<std::sync::Mutex<String>>);

    impl writer::Sink for Records {
        fn write(&mut self, f: writer::File, b: &[u8]) -> bool {
            if f == writer::File::Doc(Doc::Kills) {
                *self.1.lock().unwrap() = String::from_utf8_lossy(b).into_owned();
                self.0.lock().unwrap().push("record".into());
            }
            true
        }
    }

    /// One single-process kill of `m`: the event word, and `reason` gets the outcome.
    fn kill_single(
        l: &mut Log,
        os: &mut One,
        lr: bool,
        m: kill::Member,
        reason: &mut Buf<128>,
    ) -> &'static str {
        let k = crate::kills::Kill::new(m.0, m.1, m.0, wall_ms(), 9, "act", "io-hog", "io-hog");
        let list = if lr { List::LastResort } else { List::Hard };
        l.kill_one(os, HEAD, k, m.2, list, Mode::Armed, 1, reason)
            .ev()
    }

    const HEAD: crate::kills::Head = crate::kills::Head {
        mode: "armed",
        last_resort: "armed",
        acting: true,
        level: "act",
    };

    #[test]
    fn a_single_kill_records_checks_signals_and_forgets_in_that_order() {
        const SENT: (&str, &str, bool) = ("kill", "; SIGKILL sent", true);
        const EPERM: (&str, &str, bool) = ("kill-failed", "; SIGKILL failed: errno 1", false);
        const GONE: (&str, &str, bool) =
            ("skip", "; not signalled: the pid is gone or changed", false);
        const SPARED: (&str, &str, bool) = (
            "skip",
            "; not signalled: it now runs a protected binary",
            false,
        );
        // The system calls after the record: none, the identity, the protect list too, the signal too.
        let hard = ["identity 40", "hard 40 501", "signal 40 9"];
        let last = ["identity 40", "last-resort 40", "signal 40 9"];
        let (is, sent) = (Some((4040, 501)), Ok(()));
        // (last-resort list, the plan's member, its identity now, protected now, kill(2)), calls, outcome.
        #[allow(clippy::type_complexity)]
        let rows: [(
            (
                bool,
                kill::Member,
                Option<(u64, u32)>,
                bool,
                Result<(), i32>,
            ),
            &[&str],
            (&str, &str, bool),
        ); 16] = [
            ((false, (1, 1001, 501), is, false, sent), &[], SPARED),
            ((true, (1, 1001, 501), is, false, sent), &[], SPARED),
            // uid 0: only the last-resort tier may.
            (
                (false, (40, 4040, 0), Some((4040, 0)), false, sent),
                &[],
                SPARED,
            ),
            (
                (true, (40, 4040, 0), Some((4040, 0)), false, sent),
                &last,
                SENT,
            ),
            (
                (false, (40, 4040, 501), None, false, sent),
                &hard[..1],
                GONE,
            ),
            ((true, (40, 4040, 501), None, false, sent), &last[..1], GONE),
            // Another start time (a reused pid), another uid (a setuid exec).
            (
                (false, (40, 4040, 501), Some((9999, 501)), false, sent),
                &hard[..1],
                GONE,
            ),
            (
                (true, (40, 4040, 501), Some((9999, 501)), false, sent),
                &last[..1],
                GONE,
            ),
            (
                (false, (40, 4040, 501), Some((4040, 502)), false, sent),
                &hard[..1],
                GONE,
            ),
            ((true, (40, 4040, 0), is, false, sent), &last[..1], GONE),
            ((false, (40, 4040, 501), is, true, sent), &hard[..2], SPARED),
            ((true, (40, 4040, 501), is, true, sent), &last[..2], SPARED),
            ((false, (40, 4040, 501), is, false, Err(1)), &hard, EPERM),
            ((true, (40, 4040, 501), is, false, Err(1)), &last, EPERM),
            ((false, (40, 4040, 501), is, false, sent), &hard, SENT),
            ((true, (40, 4040, 501), is, false, sent), &last, SENT),
        ];
        let d = std::env::temp_dir().join(format!("lifeboat-kill-one-{}", std::process::id()));
        for ((lr, m, now, protected, signal), calls, (ev, text, kept)) in rows {
            let want: Vec<&str> = std::iter::once("record")
                .chain(calls.iter().copied())
                .collect();
            // A slow test box may miss the 200 ms bound of the record's write, which then lands after the signal.
            for attempt in 0..5 {
                let (trace, file) = (Trace::default(), Arc::default());
                let mut l = Log::new(&d);
                l.start_writer_with(
                    Records(Arc::clone(&trace), Arc::clone(&file)),
                    crate::writer::spawn_thread,
                )
                .unwrap();
                let mut os = One {
                    now,
                    protected,
                    signal,
                    trace: Arc::clone(&trace),
                };
                let mut reason: Buf<128> = Buf::default();
                assert_eq!(kill_single(&mut l, &mut os, lr, m, &mut reason), ev);
                let got = trace.lock().unwrap().clone();
                assert_eq!(reason.as_str(), text);
                assert!(l.flush(std::time::Duration::from_secs(10)));
                l.kills_tick(HEAD, Mode::Armed, 2);
                assert!(l.flush(std::time::Duration::from_secs(10)));
                let listed = file.lock().unwrap().contains(&format!("\"pid\":{},", m.0));
                assert_eq!(
                    listed, kept,
                    "{lr} {m:?}: a kill that did not happen is forgotten"
                );
                if got == want {
                    break;
                }
                assert!(attempt < 4, "{lr} {m:?}: {got:?}, not {want:?}");
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dead_writer_postpones_a_demotion_instead_of_saving_the_ledger_on_the_poll_thread() {
        // Review round 3, Astra #6. A writer thread that ended (it panicked): the spawn runs nothing.
        let d = std::env::temp_dir().join(format!("lifeboat-led-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut l = Log::new(&d);
        l.start_writer_with(Files::new(&d), |_f| {
            std::thread::Builder::new().spawn(|| {})
        })
        .unwrap();
        let t0 = std::time::Instant::now();
        while l.threaded() && t0.elapsed() < std::time::Duration::from_secs(10) {
            l.writes.check();
            std::thread::yield_now();
        }
        assert!(!l.threaded(), "the writer ended");
        assert!(
            !l.ledger_durable(b"{\"v\":1,\"demoted\":[]}\n"),
            "no save: the demotion waits"
        );
        assert!(
            !d.join(crate::demote::FILE).exists(),
            "no ledger write on the poll thread"
        );
        // Negative controls: a Log that never had a writer (the tests' inline mode) saves inline; a live writer saves
        // within its bound.
        let d2 = std::env::temp_dir().join(format!("lifeboat-led-inl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d2);
        let mut inline = Log::new(&d2);
        assert!(inline.ledger_durable(b"{\"v\":1,\"demoted\":[]}\n"));
        assert!(d2.join(crate::demote::FILE).is_file());
        let d3 = std::env::temp_dir().join(format!("lifeboat-led-thr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d3);
        let mut live = Log::new(&d3);
        live.start_writer().unwrap();
        let mut ok = false;
        for _ in 0..50 {
            // A slow test box may miss one 200 ms bound; the file lands either way.
            if live.ledger_durable(b"{\"v\":1,\"demoted\":[]}\n") {
                ok = true;
                break;
            }
        }
        assert!(ok && d3.join(crate::demote::FILE).is_file());
        for x in [&d, &d2, &d3] {
            let _ = std::fs::remove_dir_all(x);
        }
    }

    #[test]
    fn the_overload_log_is_made_at_its_first_line_and_keeps_one_old_file() {
        let d = std::env::temp_dir().join(format!("lifeboat-ov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut l = Log::new(&d);
        let path = d.join(crate::overload::FILE);
        assert!(!path.exists(), "no file before the first line");
        let old = d.join(format!("{}.1", crate::overload::FILE));
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        l.overload(b"{\"n\":1}\n");
        assert_eq!(read(&path), "{\"n\":1}\n");
        assert!(!old.exists());
        // Over the cap twice: each time the full file becomes `.1` (the older `.1` is replaced) and a new one starts.
        for (a, b) in [(1, 2), (3, 4)] {
            if a == 3 {
                l.overload(b"{\"n\":3}\n");
            }
            if let Out::Inline(f) = &mut l.writes.out {
                f.overload.size = crate::overload::CAP; // pretend the file is full
            }
            l.overload(format!("{{\"n\":{b}}}\n").as_bytes());
            assert_eq!(read(&old), format!("{{\"n\":{a}}}\n{{\"n\":{b}}}\n"));
            assert_eq!(read(&path), "");
        }
        // One old file only: no `.2`, and `lifeboat.jsonl` got nothing from it.
        let mut names: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("overload"))
            .collect();
        names.sort();
        assert_eq!(names, ["overload.jsonl", "overload.jsonl.1"]);
        let main = std::fs::read_to_string(d.join("lifeboat.jsonl")).unwrap_or_default();
        assert!(!main.contains("\"n\""));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_log_rotates_once_over_the_cap_and_status_is_json() {
        let d = std::env::temp_dir().join(format!("lifeboat-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut l = Log::new(&d);
        if let Out::Inline(f) = &mut l.writes.out {
            f.log.size = LOG_CAP; // pretend the file is full
        }
        l.event("heartbeat", Mode::DryRun, 1, None, None, "x");
        assert!(d.join("lifeboat.jsonl.1").is_file(), "rotated");
        l.event("heartbeat", Mode::DryRun, 2, None, None, "y");
        let now = std::fs::read_to_string(d.join("lifeboat.jsonl")).unwrap();
        assert_eq!(
            now.lines().count(),
            1,
            "the new file has the line after the rotation"
        );
        l.event("would-kill", Mode::DryRun, 3, None, Some(&sys()), "z");
        // A last-resort line is counted apart from the uid-scoped rules' lines.
        let v = Victim {
            pid: 9,
            start_us: 1,
            uid: 0,
            path: b"/usr/bin/perl",
            tree_fp: 1 << 31,
            growth_mb_min: 0,
            tier: TIER_LAST_RESORT,
            pgid: 9,
            rule: "last-resort",
        };
        l.event("would-kill", Mode::DryRun, 3, Some(&v), Some(&sys()), "z");
        assert_eq!(
            (l.counts.would_kill, l.counts.last_resort_would_kill),
            (1, 1)
        );
        // A group line counts with the tier too.
        let g = Victim {
            tier: TIER_LAST_RESORT_GROUP,
            ..v
        };
        l.event("would-kill", Mode::DryRun, 3, Some(&g), Some(&sys()), "z");
        l.event("kill", Mode::Armed, 3, Some(&g), Some(&sys()), "z");
        assert_eq!(
            (
                l.counts.would_kill,
                l.counts.last_resort_would_kill,
                l.counts.kills,
                l.counts.last_resort_kills
            ),
            (1, 2, 0, 1)
        );
        let sy = sys();
        let st_in = |polls| StatusIn {
            mode: Mode::DryRun,
            level: "critical",
            mono_ms: 4,
            sys: Some(&sy),
            rules: "ok",
            rules_ok: true,
            old_reaper_fresh: false,
            polls,
            blind: false,
            procs: 10,
            capacity: 100,
            ballast: "present",
            reserve: "released",
            reserve_released_ts: 5,
            last_resort: "dry-run",
            last_resort_trigger: true,
            hints: "ok: 1 tiers, 0 pid lines, 0 protect",
            hints_age_s: Some(42),
            demoted: 0,
            lift_pending: 0,
            rules_stamp: Some(bold_lifeboat_contract::strict::Stamp {
                ino: 77,
                mtime_ns: 1_797_000_000_000_000_005,
                uid: 0,
                mode: 0o100_644,
            }),
            guest: true,
            host: "ok: seq 3, host busy, memory normal, priority normal, request none",
            host_age_s: Some(4),
            swarm_trigger: Some("busy"),
            maintenance: "off",
        };
        l.status(&st_in(7));
        let st = json::parse(&std::fs::read_to_string(d.join("status.json")).unwrap()).unwrap();
        assert_eq!(st.str_of("mode").as_deref(), Some("dry-run"));
        assert_eq!(st.str_of("level").as_deref(), Some("critical"));
        assert_eq!(
            st.field("counts").and_then(|c| c.num_of("would_kill")),
            Some(1.0)
        );
        assert_eq!(st.num_of("polls"), Some(7.0));
        assert_eq!(
            (st.num_of("rules_ino"), st.num_of("rules_mtime")),
            (Some(77.0), Some(1_797_000_000.0))
        );
        assert_eq!(st.str_of("last_resort").as_deref(), Some("dry-run"));
        assert_eq!(
            st.field("last_resort_trigger").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(st.str_of("reserve").as_deref(), Some("released"));
        assert_eq!(
            st.str_of("hints").as_deref(),
            Some("ok: 1 tiers, 0 pid lines, 0 protect")
        );
        assert_eq!(st.num_of("reserve_released_ts"), Some(5.0));
        assert_eq!(st.num_of("hints_age_s"), Some(42.0));
        assert_eq!(st.field("guest").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(st.num_of("host_age_s"), Some(4.0));
        assert_eq!(st.str_of("swarm_trigger").as_deref(), Some("busy"));
        assert!(st.str_of("host").unwrap().starts_with("ok: seq 3"));
        assert_eq!(st.num_of("avail_pct"), Some(7.0), "the emergency value");
        assert_eq!(st.num_of("gate_avail_pct"), Some(7.0));
        assert_eq!(st.num_of("level_pct"), Some(37.0));
        assert_eq!(st.num_of("vm_avail_pct"), Some(7.0));
        assert!(matches!(st.get("swapin_delta"), Some(json::Value::Null)));
        assert_eq!(st.num_of("swapout_delta"), Some(7.0));
        assert!(st.num_of("last_poll_ms").is_some_and(|t| t > 1e12));
        assert_eq!(st.field("blind").and_then(|v| v.as_bool()), Some(false));
        assert!(
            matches!(st.get("mlock"), Some(json::Value::Null)),
            "null before the lock ran"
        );
        l.mlock = Some(crate::mlock::Locked {
            text_kb: 1024,
            stack_kb: 320,
            error: None,
        });
        l.status(&st_in(7));
        let st = json::parse(&std::fs::read_to_string(d.join("status.json")).unwrap()).unwrap();
        assert_eq!(
            st.field("mlock").and_then(|m| m.num_of("stack_kb")),
            Some(320.0)
        );
        assert!(
            st.field("counts").is_some(),
            "the object still closes after mlock"
        );
        assert!(
            matches!(st.get("resources"), Some(json::Value::Null)),
            "null before the first poll"
        );
        l.resources = Some(crate::readings::Snapshot::default());
        l.status(&st_in(7));
        let st = json::parse(&std::fs::read_to_string(d.join("status.json")).unwrap()).unwrap();
        assert!(st
            .field("resources")
            .is_some_and(|r| r.get("procs").is_some()));
        assert!(st.field("stall").is_some() || st.get("stall").is_some());
        assert!(st.field("writer").is_some() && st.field("counts").is_some());
        // A resource line keeps every field and adds its own before the reason.
        let mut b: Buf<4096> = Buf::default();
        format_line_with(
            &mut b,
            "resource",
            Mode::DryRun,
            1,
            2,
            None,
            Some(&sy),
            "x",
            b",\"key\":\"procs\",\"value\":1",
        );
        let j = json::parse(b.as_str().trim_end()).unwrap();
        assert_eq!(j.str_of("key").as_deref(), Some("procs"));
        assert!(j.get("free_mb").is_some() && j.get("reason").is_some());
        // A write that fails (the directory is gone) is counted, never a panic.
        let _ = std::fs::remove_dir_all(&d);
        l.status(&st_in(8));
        assert!(l.write_errors() >= 1);
    }
}
