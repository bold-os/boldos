//! Maintenance restarts (`docs/parts/lifeboat.md`, "Maintenance restarts"): a launchd daemon that leaks without bound
//! (the default target: `fseventsd`) is restarted when its footprint stays over a line. Evidence first, then SIGTERM
//! (SIGKILL after a wait), then the new instance launchd starts is confirmed.
//!
//! This is maintenance, not an emergency, so it runs on its own thread (`lifeboat-maint`) at its own pace
//! (`check_s`). The decision thread only publishes a few numbers into `GateCell` (atomics) each poll, hands over new
//! rules, and copies a status text; it never waits for this thread. Only this thread starts child processes (the
//! compiled-in evidence tools, each under `taskpolicy -b` with a time limit), and it writes its own files
//! (`restarts.json`, `evidence/`). Its log lines go into the writer thread's ring like every other line.
//!
//! The decision (`decide`) is pure. A restart waits while the memory emergency path is busy (`Gate::emergency`),
//! keeps a minimum gap, and is capped per day; the ledger entry is written (and synced) before the signal, so a
//! lifeboat restart cannot reset the cap.

use crate::buf::{Buf, LINE};
use crate::decide::Level;
use crate::load::{Loaded, RulesState};
use crate::log::{format_line_with, wall_ms, Victim, TIER_MAINTENANCE};
use crate::rules::{Evidence, LastResort, MaintMode, MaintTarget, Matcher, Mode};
use crate::writer::{Lines, Shared};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The restart ledger, in the state directory.
pub const LEDGER: &str = "restarts.json";
/// The evidence directory, in the state directory.
pub const EVIDENCE: &str = "evidence";
/// Evidence directories kept.
pub const KEEP_EVIDENCE: usize = 8;
/// The most bytes kept of one step's output.
const STEP_CAP: u64 = 4 << 20;
/// `heap` runs only on a footprint at most this large (it reads every malloc node).
const HEAP_MAX_MB: u64 = 8192;
/// `heap` runs only with this much memory available, and at kernel level 1.
const HEAP_MIN_AVAIL_PCT: u32 = 25;
pub const DAY_MS: u64 = 86_400_000;
/// The decision thread's numbers are stale after this long (at least; `stale_ms` widens it for a slow poll); a
/// stale gate holds every restart.
pub const STALE_MS: u64 = 60_000;
/// The settle line comes this long after a respawn.
const SETTLE_MS: u64 = 300_000;
/// Entries kept in the ledger. An entry younger than 24 h is never dropped (the cap needs it); past this count, `gone`
/// entries go first, then the oldest.
const KEEP_LEDGER: usize = 64;
const KEEP_LEDGER_MS: u64 = 604_800_000;
/// After a SIGKILL, launchd gets at least this long to start the new instance.
const AFTER_KILL: Duration = Duration::from_secs(5);
/// A verify failure that means the instance left (the restart's own `gone`).
const GONE: &str = "the instance is gone";
/// Below this much free disk, no evidence step runs (only `meta.json` is written).
const DISK_RESERVE_MB: u64 = 2048;
const TASKPOLICY: &str = "/usr/sbin/taskpolicy";
/// How often a running step and the restart's waits look at the gate and the process.
const TICK: Duration = Duration::from_millis(250);
const STATUS: usize = 256;

// ── the gate: what the decision thread publishes ──────────────────────────────────────────────────

/// The decision thread's view, published each poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    pub level: Level,
    pub kernel_level: i32,
    pub lr_trigger: bool,
    pub kill_in_flight: bool,
    pub avail_pct: u32,
    pub free_mb: u64,
    /// A writer thread takes the log lines (without it, a line from this thread would be lost).
    pub writer: bool,
    /// Set by the reader: nothing was published for `STALE_MS`.
    pub stale: bool,
}

impl Gate {
    /// A calm gate (tests, and the reader's start value).
    pub fn calm() -> Gate {
        Gate {
            level: Level::Normal,
            kernel_level: 1,
            lr_trigger: false,
            kill_in_flight: false,
            avail_pct: 100,
            free_mb: u64::MAX,
            writer: true,
            stale: false,
        }
    }

    /// Why a restart must wait for the memory emergency path, or None. Kernel warn (2) is not a reason: a restart
    /// frees memory.
    pub fn emergency(&self) -> Option<&'static str> {
        if self.stale {
            return Some("the decision thread has not published recently");
        }
        match self.level {
            Level::Act => return Some("lifeboat level act"),
            Level::Critical => return Some("lifeboat level critical"),
            Level::Normal => {}
        }
        if self.kernel_level >= 4 {
            return Some("kernel memory level critical");
        }
        if self.lr_trigger {
            return Some("the last-resort trigger holds");
        }
        if self.kill_in_flight {
            return Some("a kill is in flight");
        }
        None
    }
}

/// The gate as atomics: the decision thread stores, this thread loads. No lock. The emergency facts are packed into
/// one word, so a reader never sees half of one poll and half of the next.
#[derive(Default)]
pub struct GateCell {
    /// level (bits 0-1), kernel level (2-9, clamped to 0..=255), last-resort trigger (10), kill in flight (11),
    /// writer (12), available % (13-20).
    word: AtomicU64,
    free_mb: AtomicU64,
    /// Monotonic ms of the last publish; 0: never.
    published: AtomicU64,
}

impl GateCell {
    pub fn publish(&self, g: &Gate, mono_ms: u64) {
        let r = Ordering::Relaxed;
        let lv: u64 = match g.level {
            Level::Normal => 0,
            Level::Act => 1,
            Level::Critical => 2,
        };
        let k = u64::try_from(g.kernel_level.clamp(0, 255)).unwrap_or(0);
        let w = lv
            | (k << 2)
            | (u64::from(g.lr_trigger) << 10)
            | (u64::from(g.kill_in_flight) << 11)
            | (u64::from(g.writer) << 12)
            | (u64::from(g.avail_pct.min(255)) << 13);
        self.free_mb.store(g.free_mb, r);
        self.word.store(w, r);
        self.published.store(mono_ms.max(1), Ordering::Release);
    }

    /// `stale_ms`: how long without a publish makes the gate stale (`stale_ms`).
    pub fn read(&self, now_mono: u64, stale_ms: u64) -> Gate {
        let at = self.published.load(Ordering::Acquire);
        let w = self.word.load(Ordering::Relaxed);
        let bit = |n: u32| (w >> n) & 1 == 1;
        Gate {
            level: match w & 3 {
                0 => Level::Normal,
                1 => Level::Act,
                _ => Level::Critical,
            },
            kernel_level: i32::try_from((w >> 2) & 255).unwrap_or(0),
            lr_trigger: bit(10),
            kill_in_flight: bit(11),
            writer: bit(12),
            avail_pct: u32::try_from((w >> 13) & 255).unwrap_or(0),
            free_mb: self.free_mb.load(Ordering::Relaxed),
            stale: at == 0 || now_mono.saturating_sub(at) > stale_ms,
        }
    }
}

/// How long without a publish makes the gate stale: three of the slowest polls, at least `STALE_MS`.
pub fn stale_ms(poll_ms: u64, watch_poll_ms: u64) -> u64 {
    poll_ms.max(watch_poll_ms).saturating_mul(3).max(STALE_MS)
}

// ── the decision (pure) ──────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    Emergency(&'static str),
    Gap { until_ms: u64 },
    Cap { n: u32, until_ms: u64 },
    NoWriter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Off, or under the line.
    Quiet,
    /// Over the line, not yet for `sustain_checks` checks.
    Building,
    Hold(Hold),
    WouldRestart,
    Restart,
}

/// `mode`: the effective mode (`MaintMode::capped`). `fp`: this instance's footprint in bytes. `over`: consecutive
/// checks at or over the line, this one included. `past`: wall ms of this target's counted restarts in this mode.
/// No clock, no I/O.
pub fn decide(
    t: &MaintTarget,
    mode: MaintMode,
    fp: u64,
    over: u32,
    g: &Gate,
    past: &[u64],
    now_ms: u64,
) -> Verdict {
    if mode == MaintMode::Off {
        return Verdict::Quiet;
    }
    if fp < t.footprint_mb.saturating_mul(1 << 20) {
        return Verdict::Quiet;
    }
    if over < t.sustain_checks {
        return Verdict::Building;
    }
    if let Some(why) = g.emergency() {
        return Verdict::Hold(Hold::Emergency(why));
    }
    // A stamp in the future (the clock went back) counts as now: the safe reading.
    let newest = past.iter().map(|ts| (*ts).min(now_ms)).max();
    if let Some(n) = newest {
        let until = n.saturating_add(t.min_gap_s.saturating_mul(1000));
        if until > now_ms {
            return Verdict::Hold(Hold::Gap { until_ms: until });
        }
    }
    let from = now_ms.saturating_sub(DAY_MS);
    let (mut n, mut oldest) = (0u32, u64::MAX);
    for ts in past.iter().map(|ts| (*ts).min(now_ms)) {
        if ts > from {
            n = n.saturating_add(1);
            oldest = oldest.min(ts);
        }
    }
    if n >= t.max_per_day {
        return Verdict::Hold(Hold::Cap {
            n,
            until_ms: oldest.saturating_add(DAY_MS),
        });
    }
    if !g.writer {
        return Verdict::Hold(Hold::NoWriter);
    }
    if mode == MaintMode::Armed {
        Verdict::Restart
    } else {
        Verdict::WouldRestart
    }
}

/// The consecutive over-the-line count after one more check.
pub fn streak(prev: u32, same_instance: bool, over_line: bool) -> u32 {
    match (over_line, same_instance) {
        (false, _) => 0,
        (true, true) => prev.saturating_add(1),
        (true, false) => 1,
    }
}

// ── the ledger (`restarts.json`) ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Written before the signal; the outcome is not known yet (or the lifeboat stopped meanwhile).
    Pending,
    Respawned,
    KilledRespawned,
    NoRespawn,
    Failed,
    /// The instance was gone before the signal: no signal was sent, and it does not count.
    Gone,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Pending => "pending",
            Outcome::Respawned => "respawned",
            Outcome::KilledRespawned => "killed-respawned",
            Outcome::NoRespawn => "no-respawn",
            Outcome::Failed => "failed",
            Outcome::Gone => "gone",
        }
    }
    fn from_name(s: &str) -> Option<Outcome> {
        [
            Outcome::Pending,
            Outcome::Respawned,
            Outcome::KilledRespawned,
            Outcome::NoRespawn,
            Outcome::Failed,
            Outcome::Gone,
        ]
        .into_iter()
        .find(|o| o.name() == s)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub ts: u64,
    pub pid: i32,
    pub start: u64,
    pub footprint_mb: u64,
    pub outcome: Outcome,
    pub new_pid: Option<i32>,
    pub evidence: Option<String>,
}

/// The ledger: the restarts, and the targets held after a `no-respawn` (by id and the target's rules, `target_fp`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    pub entries: Vec<Entry>,
    pub holds: Vec<(String, u64)>,
}

/// A ledger text, all or nothing: a wrong version, a missing list or one bad entry refuses the whole file, so a
/// damaged file can never read as "no recent restarts" (the caller holds armed restarts for 24 h instead).
pub fn parse(text: &str) -> Result<Ledger, String> {
    let v = bold_proto::json::parse(text).map_err(|_| "not JSON".to_string())?;
    if v.field("v").and_then(|x| x.as_i64()) != Some(1) {
        return Err("not version 1".into());
    }
    let a = v
        .field("restarts")
        .and_then(|r| r.as_arr())
        .ok_or("no restarts list")?;
    let mut l = Ledger::default();
    for e in a {
        let u = |k: &str| {
            e.field(k)
                .and_then(|x| x.as_i64())
                .and_then(|n| u64::try_from(n).ok())
        };
        let one = (|| {
            Some(Entry {
                id: e.str_of("id")?,
                ts: u("ts")?,
                pid: i32::try_from(e.field("pid")?.as_i64()?).ok()?,
                start: u("start")?,
                footprint_mb: u("footprint_mb")?,
                outcome: Outcome::from_name(&e.str_of("outcome")?)?,
                new_pid: match e.field("new_pid") {
                    None => None, // absent or null (`field` reads null as absent)
                    Some(x) => Some(i32::try_from(x.as_i64()?).ok()?),
                },
                evidence: e.str_of("evidence"),
            })
        })();
        l.entries
            .push(one.ok_or_else(|| format!("restart entry {} is not valid", l.entries.len()))?);
    }
    if let Some(hs) = v.field("holds") {
        for h in hs.as_arr().ok_or("holds is not a list")? {
            let id = h.str_of("id").ok_or("a hold has no id")?;
            let fp = h
                .field("rules")
                .and_then(|x| x.as_str())
                .and_then(|x| u64::from_str_radix(x, 16).ok())
                .ok_or("a hold has no rules")?;
            l.holds.push((id, fp));
        }
    }
    Ok(l)
}

/// Drop what the ledger no longer needs: past 7 days, then (over `KEEP_LEDGER`) `gone` entries, then the oldest
/// entries older than 24 h. An entry younger than 24 h, or stamped in the future, always stays: the gap and the cap
/// read it.
pub fn retain(entries: &mut Vec<Entry>, now_ms: u64) {
    let week = now_ms.saturating_sub(KEEP_LEDGER_MS);
    let day = now_ms.saturating_sub(DAY_MS);
    entries.retain(|e| e.ts > week);
    while entries.len() > KEEP_LEDGER {
        let at = entries
            .iter()
            .position(|e| e.outcome == Outcome::Gone)
            .or_else(|| entries.iter().position(|e| e.ts <= day));
        match at {
            Some(i) => {
                entries.remove(i);
            }
            None => break,
        }
    }
}

/// The ledger text (the caller has run `retain`).
pub fn to_json(l: &Ledger, now_ms: u64) -> String {
    let mut s = format!("{{\"v\":1,\"updated_ms\":{now_ms},\"restarts\":[");
    for (i, e) in l.entries.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            "\n {{\"id\":\"{}\",\"ts\":{},\"pid\":{},\"start\":{},\"footprint_mb\":{},\"outcome\":\"{}\",\"new_pid\":",
            json_str(&e.id),
            e.ts,
            e.pid,
            e.start,
            e.footprint_mb,
            e.outcome.name()
        );
        match e.new_pid {
            Some(p) => {
                let _ = write!(s, "{p}");
            }
            None => s.push_str("null"),
        }
        s.push_str(",\"evidence\":");
        match &e.evidence {
            Some(d) => {
                let _ = write!(s, "\"{}\"", json_str(d));
            }
            None => s.push_str("null"),
        }
        s.push('}');
    }
    s.push_str("],\"holds\":[");
    for (i, (id, fp)) in l.holds.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(s, "{{\"id\":\"{}\",\"rules\":\"{fp:016x}\"}}", json_str(id));
    }
    s.push_str("]}\n");
    s
}

/// The wall stamps of `id`'s restarts that count toward the gap and the cap (every outcome but `gone`).
pub fn counted<'a>(entries: &'a [Entry], id: &'a str) -> impl Iterator<Item = u64> + 'a {
    entries
        .iter()
        .filter(move |e| e.id == id && e.outcome != Outcome::Gone)
        .map(|e| e.ts)
}

/// One wall stamp for each counted restart of `id`. `monos` holds this run's restarts: (the entry's stamp, monotonic
/// ms). Such a restart takes the newer of its entry's stamp and `now_wall` less its monotonic age, so a wall clock that
/// jumps forward cannot end a gap or a cap early.
pub fn restarts(
    entries: &[Entry],
    id: &str,
    monos: &[(u64, u64)],
    now_wall: u64,
    now_mono: u64,
) -> Vec<u64> {
    let earlier = counted(entries, id).filter(|ts| !monos.iter().any(|(own, _)| own == ts));
    let own = monos.iter().map(|(ts, m)| {
        now_wall
            .saturating_sub(now_mono.saturating_sub(*m))
            .max(*ts)
    });
    earlier.chain(own).collect()
}

/// A fingerprint of one target's rules (FNV-1a over its fields): a `no-respawn` hold lasts until it changes.
pub fn target_fp(t: &MaintTarget) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{t:?}").bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn json_str(s: &str) -> String {
    let mut b: Buf<2048> = Buf::default();
    b.push_json_str(s.as_bytes());
    b.as_str().to_string()
}

// ── the thread ───────────────────────────────────────────────────────────────────────────────────

/// What the thread acts on: the targets and the tiers' modes of the last good (or refused) rules.
struct Cfg {
    check_s: u64,
    targets: Vec<MaintTarget>,
    mode: Mode,
    last_resort: LastResort,
    protect: Vec<Matcher>,
    /// The value of `Inner::cancel` these rules were made at: when it moved on, newer rules are on their way and
    /// nothing may be signalled under these.
    seq: u64,
    stale_ms: u64,
    /// `BOLD_TEST_LIFEBOAT_ONLY_TREE_OF` is set: a test daemon, so never armed (its scope cannot hold a system
    /// daemon).
    test_tree: bool,
    /// No rules file was good since the start, so these targets are the defaults and not what a person wrote.
    defaults: bool,
}

impl Cfg {
    fn of(ld: &Loaded, seq: u64, test_tree: bool) -> Cfg {
        let r = &ld.rules;
        Cfg {
            check_s: r.maintenance.check_s.max(1),
            targets: r.maintenance.targets.clone(),
            mode: r.mode,
            last_resort: r.last_resort,
            protect: r.protect.clone(),
            seq,
            stale_ms: stale_ms(r.thresholds.poll_ms, r.thresholds.watch_poll_ms),
            test_tree,
            defaults: matches!(ld.state, RulesState::Defaults(_)),
        }
    }

    /// The target's effective mode: the strictest of its own, `mode` and `last_resort`; dry run in a test tree.
    fn eff(&self, t: &MaintTarget) -> MaintMode {
        let m = t.mode.capped(self.mode, self.last_resort);
        if self.test_tree && m == MaintMode::Armed {
            MaintMode::DryRun
        } else {
            m
        }
    }
}

struct Inner {
    gate: GateCell,
    cfg: Mutex<Option<Arc<Cfg>>>,
    cfg_gen: AtomicU64,
    /// Moved on by the decision thread the moment it loads rules, before the hand-over (which can wait for the lock):
    /// an armed step in progress under older rules stops at its next look.
    cancel: AtomicU64,
    text: Mutex<Buf<STATUS>>,
    stop: AtomicBool,
}

/// The decision thread's handle on the maintenance thread.
pub struct Handle {
    inner: Option<Arc<Inner>>,
    join: Option<std::thread::JoinHandle<()>>,
    pending: Option<Arc<Cfg>>,
    text: Buf<STATUS>,
    test_tree: bool,
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Some(i) = &self.inner {
            i.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// A short note for the decision thread to log once (why the thread did not start).
pub struct Started {
    pub handle: Handle,
    pub note: Option<String>,
}

/// Start the thread. It needs the writer thread's ring (`log.line_sink()`); without it the rule stays off.
/// `test_tree`: `BOLD_TEST_LIFEBOAT_ONLY_TREE_OF` is set (every target is then dry run).
pub fn start(
    sink: Option<Arc<Shared>>,
    state: &Path,
    origin: std::time::Instant,
    euid: u32,
    ld: &Loaded,
    test_tree: bool,
) -> Started {
    let mut handle = Handle {
        inner: None,
        join: None,
        pending: None,
        text: Buf::default(),
        test_tree,
    };
    let off = |h: &mut Handle, why: &str| {
        h.text.clear();
        h.text.push(b"off: ");
        h.text.push(why.as_bytes());
    };
    let Some(sink) = sink else {
        off(&mut handle, "no writer thread");
        return Started {
            handle,
            note: Some("maintenance restarts are off: no writer thread".into()),
        };
    };
    let inner = Arc::new(Inner {
        gate: GateCell::default(),
        cfg: Mutex::new(Some(Arc::new(Cfg::of(ld, 0, test_tree)))),
        cfg_gen: AtomicU64::new(1),
        cancel: AtomicU64::new(0),
        text: Mutex::new(Buf::default()),
        stop: AtomicBool::new(false),
    });
    let mut w = Worker::new(Arc::clone(&inner), sink, state, origin, euid);
    // The default stack (2 MiB, address space only): an overflow here would abort the decision thread too.
    let spawned = std::thread::Builder::new()
        .name("lifeboat-maint".into())
        .spawn(move || w.run());
    match spawned {
        Ok(j) => {
            handle.inner = Some(inner);
            handle.join = Some(j);
            Started { handle, note: None }
        }
        Err(e) => {
            off(&mut handle, "the thread did not start");
            Started {
                handle,
                note: Some(format!(
                    "maintenance restarts are off: the thread did not start (errno {})",
                    e.raw_os_error().unwrap_or(0)
                )),
            }
        }
    }
}

impl Handle {
    /// New rules: the cancel generation moves on at once (a step in progress stops), then the rules are handed over
    /// without waiting (kept and retried at the next publish when the lock is busy).
    pub fn set_rules(&mut self, ld: &Loaded) {
        if let Some(i) = &self.inner {
            let seq = i.cancel.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            self.pending = Some(Arc::new(Cfg::of(ld, seq, self.test_tree)));
            self.hand_over();
        }
    }

    fn hand_over(&mut self) {
        let Some(i) = &self.inner else { return };
        if self.pending.is_none() {
            return;
        }
        if let Ok(mut slot) = i.cfg.try_lock() {
            *slot = self.pending.take();
            i.cfg_gen.fetch_add(1, Ordering::Release);
        }
    }

    /// Each poll (and once early, right after the decision): one packed store, and a pending rules hand-over.
    pub fn publish(&mut self, g: &Gate, mono_ms: u64) {
        if let Some(i) = &self.inner {
            i.gate.publish(g, mono_ms);
        }
        self.hand_over();
    }

    /// The status text (copied without waiting: a busy lock keeps the last copy).
    pub fn status_text(&mut self) -> &str {
        if let Some(i) = &self.inner {
            if let Ok(t) = i.text.try_lock() {
                self.text.clear();
                self.text.push(t.bytes());
            }
        }
        self.text.as_str()
    }

    /// The thread ended (a panic): no restart until the lifeboat starts again.
    pub fn ended(&self) -> bool {
        self.join.as_ref().is_some_and(|j| j.is_finished())
    }
}

/// One target's running state on the thread.
#[derive(Default)]
struct TState {
    id: String,
    /// `target_fp` of the rules this state was built under: a change starts the streak again.
    rules_fp: u64,
    /// The instance last seen (pid, start) and its over-the-line count.
    seen: Option<(i32, u64)>,
    over: u32,
    first: Option<(u64, u64)>, // (wall ms, footprint) when this instance was first seen
    /// Dry run's simulated restarts (wall ms), in memory only.
    dry: Vec<u64>,
    /// This run's armed restarts: (the ledger entry's stamp, monotonic ms), for `restarts`.
    monos: Vec<(u64, u64)>,
    /// The last hold or note logged (a line is written only on a change).
    last_note: String,
    /// Held after a failed ledger write until this wall ms (counts as a restart).
    hold_until: u64,
    /// No new try before this wall ms after a stopped or failed evidence capture (does not count as a restart).
    retry_after: u64,
    /// The settle line: (pid, start, mono ms due).
    settle: Option<(i32, u64, u64)>,
    fp_mb: u64,
    status: &'static str,
}

enum Found {
    None,
    One(Seen),
    /// More than one instance, or one whose path could not be read: no action.
    Many,
    /// The process table could not be read: this check says nothing.
    Unknown,
}

#[derive(Clone, Copy)]
struct Seen {
    pid: i32,
    start_us: u64,
    pgid: i32,
}

struct Worker {
    inner: Arc<Inner>,
    sink: Arc<Shared>,
    state: PathBuf,
    origin: std::time::Instant,
    euid: u32,
    self_pid: i32,
    /// `kern.proc.all`, sized once from `kern.maxproc` (never grown).
    buf: Vec<u8>,
    path: [u8; bold_sys::PATH_MAX],
    line: Box<Buf<LINE>>,
    cfg: Option<Arc<Cfg>>,
    gen: u64,
    ts: Vec<TState>,
    ledger: Ledger,
    /// The saved ledger was refused: armed restarts wait until this wall ms (the cap must not reset).
    ledger_hold_until: u64,
    started_logged: bool,
}

impl Worker {
    fn new(
        inner: Arc<Inner>,
        sink: Arc<Shared>,
        state: &Path,
        origin: std::time::Instant,
        euid: u32,
    ) -> Worker {
        Worker {
            inner,
            sink,
            state: state.to_path_buf(),
            origin,
            euid,
            self_pid: i32::try_from(std::process::id()).unwrap_or(0),
            buf: Vec::new(),
            path: [0; bold_sys::PATH_MAX],
            line: Box::default(),
            cfg: None,
            gen: 0,
            ts: Vec::new(),
            ledger: Ledger::default(),
            ledger_hold_until: 0,
            started_logged: false,
        }
    }

    fn mono(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }

    /// These rules are still the newest (no reload since they were made).
    fn fresh(&self, cfg: &Cfg) -> bool {
        self.inner.cancel.load(Ordering::Acquire) == cfg.seq
    }

    fn gate(&self, cfg: &Cfg) -> Gate {
        self.inner.gate.read(self.mono(), cfg.stale_ms)
    }

    fn run(&mut self) {
        let refused = match crate::ownfile::read_own(
            &self.state.join(LEDGER),
            self.euid,
            "the restart ledger",
            "armed restarts wait 24 h",
        ) {
            Ok(Some(t)) if t.trim().is_empty() => None,
            Ok(Some(t)) => match parse(&t) {
                Ok(l) => {
                    self.ledger = l;
                    None
                }
                Err(why) => Some(format!(
                    "the restart ledger is refused ({why}): armed restarts wait 24 h"
                )),
            },
            Ok(None) => None,
            Err(why) => Some(why),
        };
        if let Some(why) = refused {
            self.ledger_hold_until = wall_ms().saturating_add(DAY_MS);
            self.line_out("refuse", Mode::DryRun, None, &why, b"");
        }
        loop {
            self.pick_up();
            let check_s = self.cfg.as_ref().map_or(60, |c| c.check_s);
            self.check();
            // Sleep in slices, so a dropped handle (a test) or new rules end the wait.
            let until = self.mono().saturating_add(check_s.saturating_mul(1000));
            while self.mono() < until {
                if self.inner.stop.load(Ordering::Relaxed) {
                    return;
                }
                if self.inner.cfg_gen.load(Ordering::Acquire) != self.gen {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            if self.inner.stop.load(Ordering::Relaxed) {
                return;
            }
        }
    }

    /// Take new rules; keep each kept target's state by id. A changed target starts its streak again, and its
    /// `no-respawn` hold ends (new rules are the person's answer to it).
    fn pick_up(&mut self) {
        let gen = self.inner.cfg_gen.load(Ordering::Acquire);
        if gen == self.gen {
            return;
        }
        if let Ok(slot) = self.inner.cfg.lock() {
            if let Some(c) = slot.as_ref() {
                self.cfg = Some(Arc::clone(c));
            }
        }
        self.gen = gen;
        let Some(cfg) = self.cfg.clone() else { return };
        let mut next = Vec::with_capacity(cfg.targets.len());
        for t in &cfg.targets {
            let fp = target_fp(t);
            let mut s = match self.ts.iter().position(|s| s.id == t.id) {
                Some(i) => self.ts.swap_remove(i),
                None => TState {
                    id: t.id.clone(),
                    rules_fp: fp,
                    ..TState::default()
                },
            };
            if s.rules_fp != fp {
                s.rules_fp = fp;
                s.seen = None;
                s.over = 0;
            }
            next.push(s);
        }
        self.ts = next;
        // A hold lasts while its target's rules are the ones it was set under. The defaults are nobody's change to them.
        let before = self.ledger.holds.len();
        let keep: Vec<(String, u64)> = self
            .ledger
            .holds
            .iter()
            .filter(|(id, fp)| {
                cfg.defaults
                    || cfg
                        .targets
                        .iter()
                        .any(|t| &t.id == id && target_fp(t) == *fp)
            })
            .cloned()
            .collect();
        if keep.len() != before {
            self.ledger.holds = keep;
            let _ = self.save_ledger();
        }
        let mine: Vec<&MaintTarget> = cfg
            .targets
            .iter()
            .filter(|t| self.euid == 0 || t.uid == self.euid)
            .collect();
        if !mine.is_empty() {
            let mut r = String::from("maintenance restarts: ");
            for (i, t) in mine.iter().enumerate() {
                if i > 0 {
                    r.push_str("; ");
                }
                let _ = write!(
                    r,
                    "{} {} at {} MB for {} checks {} s apart, at most {} a day, {} s apart",
                    t.id,
                    cfg.eff(t).name(),
                    t.footprint_mb,
                    t.sustain_checks,
                    cfg.check_s,
                    t.max_per_day,
                    t.min_gap_s
                );
            }
            if cfg.test_tree {
                r.push_str("; a test tree is set, so every target is dry run");
            }
            let m = line_mode(cfg_mode(&cfg));
            if !self.started_logged {
                r.insert_str(0, "the maintenance thread started; ");
                self.started_logged = true;
            }
            self.note(m, None, &r, b"");
        }
    }

    fn held(&self, id: &str) -> bool {
        let Some(cfg) = &self.cfg else { return false };
        cfg.targets.iter().find(|t| t.id == id).is_some_and(|t| {
            self.ledger
                .holds
                .iter()
                .any(|(h, fp)| h == id && *fp == target_fp(t))
        })
    }

    /// One check of every target. An off target and a memory emergency read no process table.
    fn check(&mut self) {
        let Some(cfg) = self.cfg.clone() else { return };
        let mut text = String::new();
        for (i, t) in cfg.targets.iter().enumerate() {
            if !self.fresh(&cfg) {
                // Newer rules are on their way: this pass ends, the next check runs under them.
                break;
            }
            if self.euid != 0 && t.uid != self.euid {
                // Not this lifeboat's to touch (a test daemon runs as a normal user): never scanned.
                continue;
            }
            let m = cfg.eff(t);
            if m == MaintMode::Off {
                self.set(i, |s| {
                    s.seen = None;
                    s.over = 0;
                    s.fp_mb = 0;
                    s.status = "off";
                });
            } else if self.gate(&cfg).emergency().is_some() {
                self.set(i, |s| s.status = "held: memory emergency");
            } else {
                self.check_one(&cfg, i, t);
            }
            if let Some(s) = self.ts.get(i) {
                if !text.is_empty() {
                    text.push_str("; ");
                }
                let n = self.count_24h(t, m);
                let _ = write!(
                    text,
                    "{}: {} {} {} MB of {} MB, {} in 24 h",
                    m.name(),
                    t.id,
                    s.status,
                    s.fp_mb,
                    t.footprint_mb,
                    n
                );
            }
        }
        if text.is_empty() {
            text.push_str("off");
        }
        if let Ok(mut b) = self.inner.text.lock() {
            b.clear();
            b.push(fit(&text, STATUS).as_bytes());
        }
    }

    fn past(&self, t: &MaintTarget, m: MaintMode, i: usize) -> Vec<u64> {
        match m {
            MaintMode::Armed => {
                let monos = self.ts.get(i).map_or(&[][..], |s| &s.monos);
                restarts(&self.ledger.entries, &t.id, monos, wall_ms(), self.mono())
            }
            _ => self.ts.get(i).map(|s| s.dry.clone()).unwrap_or_default(),
        }
    }

    fn count_24h(&self, t: &MaintTarget, m: MaintMode) -> usize {
        let from = wall_ms().saturating_sub(DAY_MS);
        match m {
            MaintMode::Armed => counted(&self.ledger.entries, &t.id)
                .filter(|ts| *ts > from)
                .count(),
            _ => self
                .ts
                .iter()
                .find(|s| s.id == t.id)
                .map_or(0, |s| s.dry.iter().filter(|ts| **ts > from).count()),
        }
    }

    fn check_one(&mut self, cfg: &Cfg, i: usize, t: &MaintTarget) {
        let m = cfg.eff(t);
        let lmode = line_mode(m);
        let now = wall_ms();
        let mono = self.mono();
        let seen = match self.find(t) {
            Found::One(s) => s,
            Found::None => {
                self.set(i, |s| {
                    s.seen = None;
                    s.over = 0;
                    s.status = "not running";
                    s.fp_mb = 0;
                });
                return;
            }
            Found::Many => {
                // Not "in a row" any more: the streak starts again.
                self.set(i, |s| {
                    s.seen = None;
                    s.over = 0;
                    s.status = "held: more than one instance, or a path that could not be read";
                });
                self.note_once(
                    i,
                    lmode,
                    None,
                    "more than one instance matches, or one whose path could not be read: no action",
                );
                return;
            }
            Found::Unknown => {
                self.set(i, |s| s.status = "the process table could not be read");
                return;
            }
        };
        let path_len = self.path.iter().position(|c| *c == 0).unwrap_or(0);
        if let Some(why) = crate::protect::last_resort_listed(
            seen.pid,
            self.self_pid,
            self.path.get(..path_len).unwrap_or(&[]),
            &cfg.protect,
        ) {
            self.set(i, |s| {
                s.over = 0;
                s.status = "refused: protected";
            });
            let r = format!("target {} is protected ({why}): never restarted", t.id);
            self.note_once(i, lmode, None, &r);
            return;
        }
        let fp = bold_sys::usage(seen.pid).map_or(0, |u| u.footprint);
        let fp_mb = fp >> 20;
        let over_line = fp >= t.footprint_mb.saturating_mul(1 << 20);
        let Some(s) = self.ts.get_mut(i) else { return };
        let same = s.seen == Some((seen.pid, seen.start_us));
        if !same {
            s.first = Some((now, fp));
        }
        s.seen = Some((seen.pid, seen.start_us));
        s.over = streak(s.over, same, over_line);
        s.fp_mb = fp_mb;
        let over = s.over;
        // The settle line: the new instance's footprint and CPU since its start (the rescan cost).
        if let Some((p, st, due)) = s.settle {
            if mono >= due {
                s.settle = None;
                if (p, st) == (seen.pid, seen.start_us) {
                    let cpu_s = bold_sys::usage(p)
                        .zip(bold_sys::timebase_hz())
                        .and_then(|(u, hz)| u.cpu_ticks.checked_div(hz))
                        .unwrap_or(0);
                    let r = format!(
                        "maintenance: {} settled 5 min after its restart: {fp_mb} MB, {cpu_s} s of CPU since its start",
                        t.id
                    );
                    self.note(lmode, Some((t, seen, fp)), &r, b"");
                }
            }
        }
        if self.held(&t.id) {
            self.set(i, |s| {
                s.status = "held: no respawn after the last restart (until its rules change)"
            });
            return;
        }
        let Some(s) = self.ts.get(i) else { return };
        let (hold_until, retry_after) = if m == MaintMode::Armed {
            (s.hold_until.max(self.ledger_hold_until), s.retry_after)
        } else {
            (0, 0)
        };
        let mut past = self.past(t, m, i);
        if hold_until > now {
            // A failed ledger write, or a refused saved ledger: counts as a restart for the gap and the cap.
            past.push(hold_until.saturating_sub(t.min_gap_s.saturating_mul(1000)));
        }
        let g = self.gate(cfg);
        let mut v = decide(t, m, fp, over, &g, &past, now);
        if v == Verdict::Restart && retry_after > now {
            v = Verdict::Hold(Hold::Gap {
                until_ms: retry_after,
            });
        }
        match v {
            Verdict::Quiet => {
                self.set(i, |s| {
                    s.status = "ok";
                    s.last_note.clear();
                });
            }
            Verdict::Building => self.set(i, |s| s.status = "over the line"),
            Verdict::Hold(h) => {
                let r = match h {
                    Hold::Emergency(why) => format!(
                        "maintenance: {} over the line ({fp_mb} MB) but held: {why} (the emergency path's state); the next check looks again",
                        t.id
                    ),
                    Hold::Gap { until_ms } if hold_until > now || retry_after > now => format!(
                        "maintenance: {} over the line ({fp_mb} MB) but held until {} (a refused ledger, a failed ledger write, or a stopped evidence capture)",
                        t.id,
                        stamp(until_ms)
                    ),
                    Hold::Gap { until_ms } => format!(
                        "maintenance: {} over the line ({fp_mb} MB) but held: the last restart was under {} s ago (until {})",
                        t.id,
                        t.min_gap_s,
                        stamp(until_ms)
                    ),
                    Hold::Cap { n, until_ms } => format!(
                        "maintenance: {} over the line ({fp_mb} MB) but held: the cap is reached ({n} in 24 h, until {}); a reboot is the next remedy",
                        t.id,
                        stamp(until_ms)
                    ),
                    Hold::NoWriter => format!(
                        "maintenance: {} over the line ({fp_mb} MB) but held: no writer thread, so the restart could not be logged",
                        t.id
                    ),
                };
                self.set(i, |s| s.status = "held");
                self.note_once(i, lmode, Some((t, seen, fp)), &r);
            }
            Verdict::WouldRestart => {
                self.set(i, |s| {
                    s.dry.push(now);
                    s.dry.retain(|ts| now.saturating_sub(*ts) < KEEP_LEDGER_MS);
                    s.status = "would restart";
                    s.last_note.clear();
                });
                let n = self.count_24h(t, m);
                let up = s_age(seen.start_us, now);
                let r = format!(
                    "maintenance: {} footprint {fp_mb} MB over {} MB for {over} checks; level {}, kernel {}; up {up}; would capture {}, then SIGTERM and wait {} s for launchd's new pid; dry run (target {}, normal tier {}, last resort {}{}): no evidence, no signal",
                    t.id,
                    t.footprint_mb,
                    g.level.name(),
                    g.kernel_level,
                    steps_text(&t.evidence),
                    t.respawn_s,
                    t.mode.name(),
                    cfg.mode.name(),
                    cfg.last_resort.name(),
                    if cfg.test_tree { ", test tree" } else { "" }
                );
                let tail = tail(t, n);
                self.line_out(
                    "would-restart",
                    lmode,
                    Some((t, seen, fp)),
                    &r,
                    tail.as_bytes(),
                );
            }
            Verdict::Restart => {
                self.set(i, |s| s.status = "restarting");
                self.prune();
                self.restart(cfg, i, t, seen, fp);
                self.prune();
            }
        }
    }

    fn set(&mut self, i: usize, f: impl FnOnce(&mut TState)) {
        if let Some(s) = self.ts.get_mut(i) {
            f(s);
        }
    }

    /// One `maint` line, only when the text (less its numbers) changed since the last one for this target.
    fn note_once(
        &mut self,
        i: usize,
        mode: Mode,
        v: Option<(&MaintTarget, Seen, u64)>,
        reason: &str,
    ) {
        let key: String = reason.chars().filter(|c| !c.is_ascii_digit()).collect();
        let Some(s) = self.ts.get_mut(i) else { return };
        if s.last_note == key {
            return;
        }
        s.last_note = key;
        self.note(mode, v, reason, b"");
    }

    fn note(
        &mut self,
        mode: Mode,
        v: Option<(&MaintTarget, Seen, u64)>,
        reason: &str,
        tail: &[u8],
    ) {
        self.line_out("maint", mode, v, reason, tail);
    }

    fn line_out(
        &mut self,
        ev: &str,
        mode: Mode,
        v: Option<(&MaintTarget, Seen, u64)>,
        reason: &str,
        tail: &[u8],
    ) {
        let mono = self.mono();
        let rule;
        let victim = match v {
            Some((t, s, fp)) => {
                rule = format!("maintenance:{}", t.id);
                let growth = self
                    .ts
                    .iter()
                    .find(|x| x.id == t.id)
                    .and_then(|x| x.first)
                    .map_or(0, |(at, fp0)| growth_mb_min(at, fp0, wall_ms(), fp));
                Some(Victim {
                    pid: s.pid,
                    start_us: s.start_us,
                    uid: t.uid,
                    path: t.path.as_bytes(),
                    tree_fp: fp,
                    growth_mb_min: growth,
                    tier: TIER_MAINTENANCE,
                    pgid: s.pgid,
                    rule: rule.as_str(),
                })
            }
            None => None,
        };
        format_line_with(
            &mut self.line,
            ev,
            mode,
            wall_ms(),
            mono,
            victim.as_ref(),
            None,
            reason,
            tail,
        );
        self.sink.push(Lines::Log, self.line.bytes());
    }

    /// The one instance of `t`: its short name, uid, launchd as parent, not a zombie, then its exact path (left in
    /// `self.path`). A candidate whose path cannot be read makes the answer `Many` (unsure), never a skip.
    fn find(&mut self, t: &MaintTarget) -> Found {
        if !self.read_table() {
            return Found::Unknown;
        }
        let base = crate::rules::basename(t.path.as_bytes());
        let comm = base.get(..base.len().min(16)).unwrap_or(base);
        let mut hit: Option<Seen> = None;
        let mut many = false;
        let mut p = [0u8; bold_sys::PATH_MAX];
        for r in bold_sys::kinfo_records(&self.buf) {
            if r.comm_bytes() != comm || r.uid != t.uid || r.ppid != 1 || r.stat == 5 {
                continue;
            }
            let Some(n) = bold_sys::exe_path_into(r.pid, &mut p) else {
                many = true;
                continue;
            };
            if p.get(..n) != Some(t.path.as_bytes()) {
                continue;
            }
            if hit.is_some() {
                many = true;
            } else {
                self.path = p;
                hit = Some(Seen {
                    pid: r.pid,
                    start_us: r.start_us,
                    pgid: r.pgid,
                });
            }
        }
        match (hit, many) {
            (_, true) => Found::Many,
            (Some(s), false) => Found::One(s),
            (None, false) => Found::None,
        }
    }

    /// `kern.proc.all` into the thread's own buffer, sized once from `kern.maxproc` (as the decision thread's table
    /// is) and never grown: a failed read skips the check. Only the valid bytes are kept visible.
    fn read_table(&mut self) -> bool {
        if self.buf.capacity() == 0 {
            let cap = crate::table::capacity_for(bold_sys::sysctl_int_c(c"kern.maxproc"));
            self.buf = Vec::with_capacity(cap.saturating_mul(bold_sys::KINFO_PROC_SIZE));
        }
        let size = self.buf.capacity();
        self.buf.clear();
        self.buf.resize(size, 0);
        if let Some(n) = bold_sys::proc_table_into(&mut self.buf) {
            self.buf.truncate(n);
            return true;
        }
        self.buf.clear();
        false
    }

    /// Everything a signal needs, looked at again right before it: these rules are the newest, the lifeboat is not
    /// stopping, no memory emergency, the one instance is still the one decided on (pid, start, uid, launchd as
    /// parent, the exact path), and it is not protected. No file is written between this and the signal.
    fn verify(&mut self, cfg: &Cfg, t: &MaintTarget, seen: Seen) -> Result<(), &'static str> {
        if !self.fresh(cfg) {
            return Err("the rules changed");
        }
        if self.inner.stop.load(Ordering::Relaxed) {
            return Err("the lifeboat is stopping");
        }
        if let Some(why) = self.gate(cfg).emergency() {
            return Err(why);
        }
        match self.find(t) {
            Found::One(n) if (n.pid, n.start_us) == (seen.pid, seen.start_us) => {}
            Found::One(_) | Found::None => return Err(GONE),
            Found::Many => return Err("more than one instance, or a path that could not be read"),
            Found::Unknown => return Err("the process table could not be read"),
        }
        let path_len = self.path.iter().position(|c| *c == 0).unwrap_or(0);
        if crate::protect::last_resort_listed(
            seen.pid,
            self.self_pid,
            self.path.get(..path_len).unwrap_or(&[]),
            &cfg.protect,
        )
        .is_some()
        {
            return Err("the target is protected");
        }
        if !self.same(t, seen) {
            return Err(GONE);
        }
        Ok(())
    }

    // ── the restart (armed) ─────────────────────────────────────────────────────────────────────

    fn restart(&mut self, cfg: &Cfg, i: usize, t: &MaintTarget, seen: Seen, fp: u64) {
        let mode = Mode::Armed;
        let fp_mb = fp >> 20;
        let retry = |w: &mut Worker| {
            let until = wall_ms().saturating_add(t.min_gap_s.saturating_mul(1000));
            w.set(i, |s| s.retry_after = until);
        };
        // 1. Evidence, before anything else.
        let r = format!(
            "maintenance: {} {fp_mb} MB over {} MB: capturing evidence ({}) before the restart",
            t.id,
            t.footprint_mb,
            steps_text(&t.evidence)
        );
        self.note(mode, Some((t, seen, fp)), &r, b"");
        let (dir_name, evidence_note) = match self.capture(cfg, t, seen, fp) {
            Capture::Aborted(why) => {
                // A rules change re-decides at once; anything else waits a gap (each try forks a corpse).
                if why != "the rules changed" {
                    retry(self);
                }
                let r = format!(
                    "maintenance: {} evidence capture stopped ({why}): no signal",
                    t.id
                );
                self.note(mode, Some((t, seen, fp)), &r, b"");
                return;
            }
            Capture::Failed(why) => {
                retry(self);
                let r = format!(
                    "maintenance: {} no evidence record ({why}): no signal; held {} s",
                    t.id, t.min_gap_s
                );
                self.note(mode, Some((t, seen, fp)), &r, b"");
                return;
            }
            Capture::Done { name, ok, of } => (name, format!("{ok} of {of} steps")),
        };
        // 2. Still the same, calm and current? (cheap; the full check runs again right before the signal)
        if let Err(why) = self.verify(cfg, t, seen) {
            self.no_signal(i, t, seen, fp, &dir_name, why, None);
            return;
        }
        // 3. The intent, synced, stamped now (after the capture), before the signal.
        let now = wall_ms();
        self.ledger.entries.push(Entry {
            id: t.id.clone(),
            ts: now,
            pid: seen.pid,
            start: seen.start_us,
            footprint_mb: fp_mb,
            outcome: Outcome::Pending,
            new_pid: None,
            evidence: Some(dir_name.clone()),
        });
        if let Err(e) = self.save_ledger() {
            self.ledger.entries.pop();
            let until = now.saturating_add(t.min_gap_s.saturating_mul(1000));
            self.set(i, |s| s.hold_until = until);
            let r = format!(
                "maintenance: {} the restart ledger could not be written (errno {}): no signal; held {} s",
                t.id,
                e.raw_os_error().unwrap_or(0),
                t.min_gap_s
            );
            self.note(mode, Some((t, seen, fp)), &r, b"");
            return;
        }
        // 4. Everything again, then TERM at once (no file I/O between).
        if let Err(why) = self.verify(cfg, t, seen) {
            self.no_signal(i, t, seen, fp, &dir_name, why, Some(now));
            return;
        }
        let t0 = std::time::Instant::now();
        let term = bold_sys::send_signal(seen.pid, bold_sys::SIGTERM);
        let sig_us = wall_ms().saturating_mul(1000);
        let mono0 = self.mono();
        self.set(i, |s| {
            s.monos.push((now, mono0));
            s.monos.retain(|(_, m)| mono0.saturating_sub(*m) < DAY_MS);
        });
        let (mut killed, mut kill_tried) = (false, false);
        let mut sig_note = String::from("SIGTERM sent");
        let outcome = match term {
            Err(errno) => {
                sig_note = format!("SIGTERM failed (errno {errno})");
                (Outcome::Failed, None)
            }
            Ok(()) => {
                let term_wait = Duration::from_secs(t.term_wait_s);
                let mut deadline = Duration::from_secs(t.respawn_s);
                let mut gone_at: Option<Duration> = None;
                let mut new: Option<Seen> = None;
                let alive = |s: Seen| bold_sys::identity(s.pid) == Some((s.start_us, t.uid));
                while t0.elapsed() < deadline {
                    std::thread::sleep(TICK);
                    let up = alive(seen);
                    if !up && gone_at.is_none() {
                        gone_at = Some(t0.elapsed());
                    }
                    // One SIGKILL try, after the full check again, with nothing between it and the signal.
                    if up && !kill_tried && t0.elapsed() >= term_wait {
                        kill_tried = true;
                        match self.verify(cfg, t, seen) {
                            Ok(()) => {
                                killed = bold_sys::send_signal(seen.pid, bold_sys::SIGKILL).is_ok();
                                sig_note.push_str(if killed {
                                    "; still there after the wait: SIGKILL sent"
                                } else {
                                    "; still there after the wait: SIGKILL failed"
                                });
                                // launchd gets its time after the KILL too.
                                deadline = deadline.max(t0.elapsed().saturating_add(AFTER_KILL));
                            }
                            Err(why) => {
                                let _ = write!(
                                    sig_note,
                                    "; still there after the wait: no SIGKILL ({why})"
                                );
                            }
                        }
                    }
                    if !up {
                        // launchd's new instance: another (pid, start), started after the TERM.
                        if let Found::One(n) = self.find(t) {
                            if (n.pid, n.start_us) != (seen.pid, seen.start_us)
                                && n.start_us.saturating_add(1_000_000) >= sig_us
                            {
                                new = Some(n);
                                break;
                            }
                        }
                    }
                }
                if gone_at.is_none() && !alive(seen) {
                    gone_at = Some(t0.elapsed());
                }
                if let Some(g) = gone_at {
                    let _ = write!(sig_note, "; gone in {:.1} s", g.as_secs_f64());
                }
                match new {
                    Some(n) if killed => (Outcome::KilledRespawned, Some(n)),
                    Some(n) => (Outcome::Respawned, Some(n)),
                    None if gone_at.is_none() => (Outcome::Failed, None),
                    None => (Outcome::NoRespawn, None),
                }
            }
        };
        let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (out, new) = outcome;
        self.mark(&t.id, now, out, new.map(|n| n.pid));
        if out == Outcome::NoRespawn {
            self.ledger.holds.push((t.id.clone(), target_fp(t)));
        }
        let _ = self.save_ledger();
        let new_mb = new
            .and_then(|n| bold_sys::usage(n.pid))
            .map(|u| u.footprint >> 20);
        let n24 = self.count_24h(t, MaintMode::Armed);
        let after = match (out, new) {
            (Outcome::Respawned | Outcome::KilledRespawned, Some(n)) => format!(
                "launchd started pid {} in {:.1} s ({} MB)",
                n.pid,
                ms as f64 / 1000.0,
                new_mb.unwrap_or(0)
            ),
            (Outcome::NoRespawn, _) => format!(
                "no new instance in {} s: held until its rules change (KeepAlive is the precondition; a person must look)",
                t.respawn_s
            ),
            _ => "the process did not leave".to_string(),
        };
        let r = format!(
            "maintenance: {} {fp_mb} MB over {} MB; evidence {evidence_note}; {sig_note}; {after}; {n24} of {} in 24 h",
            t.id, t.footprint_mb, t.max_per_day
        );
        let mut tl = tail(t, n24);
        let _ = write!(tl, ",\"outcome\":\"{}\",\"new_pid\":", out.name());
        match new {
            Some(n) => {
                let _ = write!(tl, "{}", n.pid);
            }
            None => tl.push_str("null"),
        }
        tl.push_str(",\"new_footprint_mb\":");
        match new_mb {
            Some(m) => {
                let _ = write!(tl, "{m}");
            }
            None => tl.push_str("null"),
        }
        let _ = write!(tl, ",\"evidence\":\"{}\",\"ms\":{ms}", json_str(&dir_name));
        self.line_out("restart", mode, Some((t, seen, fp)), &r, tl.as_bytes());
        let mono = self.mono();
        self.set(i, |s| {
            s.last_note.clear();
            if let Some(n) = new {
                s.settle = Some((n.pid, n.start_us, mono.saturating_add(SETTLE_MS)));
            }
        });
    }

    /// Set the outcome of the pending entry stamped `ts`.
    fn mark(&mut self, id: &str, ts: u64, out: Outcome, new_pid: Option<i32>) {
        if let Some(e) = self
            .ledger
            .entries
            .iter_mut()
            .rev()
            .find(|e| e.id == id && e.ts == ts && e.outcome == Outcome::Pending)
        {
            e.outcome = out;
            e.new_pid = new_pid;
        }
    }

    /// A check right before the signal failed: no signal. A pending entry (`pending_ts`) becomes `gone`, which does
    /// not count; an instance that left gets a `gone` entry of its own.
    #[allow(clippy::too_many_arguments)]
    fn no_signal(
        &mut self,
        i: usize,
        t: &MaintTarget,
        seen: Seen,
        fp: u64,
        dir_name: &str,
        why: &str,
        pending_ts: Option<u64>,
    ) {
        match pending_ts {
            Some(ts) => {
                self.mark(&t.id, ts, Outcome::Gone, None);
                let _ = self.save_ledger();
            }
            None if why == GONE => {
                self.ledger.entries.push(Entry {
                    id: t.id.clone(),
                    ts: wall_ms(),
                    pid: seen.pid,
                    start: seen.start_us,
                    footprint_mb: fp >> 20,
                    outcome: Outcome::Gone,
                    new_pid: None,
                    evidence: Some(dir_name.to_string()),
                });
                let _ = self.save_ledger();
            }
            None => {}
        }
        if why != GONE && why != "the rules changed" {
            let until = wall_ms().saturating_add(t.min_gap_s.saturating_mul(1000));
            self.set(i, |s| s.retry_after = until);
        }
        let r = format!(
            "maintenance: {} pid {}: no signal ({why}); evidence kept in {dir_name}",
            t.id, seen.pid
        );
        self.note(Mode::Armed, Some((t, seen, fp)), &r, b"");
    }

    /// The instance is still the one decided on: identity (start, uid) and the exact path.
    fn same(&mut self, t: &MaintTarget, s: Seen) -> bool {
        if bold_sys::identity(s.pid) != Some((s.start_us, t.uid)) {
            return false;
        }
        let mut p = [0u8; bold_sys::PATH_MAX];
        bold_sys::exe_path_into(s.pid, &mut p).and_then(|n| p.get(..n)) == Some(t.path.as_bytes())
    }

    /// Write the ledger (and drop what it no longer needs, in memory too).
    fn save_ledger(&mut self) -> std::io::Result<()> {
        let now = wall_ms();
        retain(&mut self.ledger.entries, now);
        let text = to_json(&self.ledger, now);
        bold_proto::fsx::write_atomic(&self.state.join(LEDGER), text.as_bytes(), 0o644, true)
    }

    // ── evidence ────────────────────────────────────────────────────────────────────────────────

    /// The evidence directory `<state>/evidence/`: created 0700, and used only when it is a directory (no link) of
    /// the lifeboat's own with no group or world bits (nobody else can rename what root works in).
    fn evidence_root(&self) -> Option<PathBuf> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let root = self.state.join(EVIDENCE);
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&root);
        let m = std::fs::symlink_metadata(&root).ok()?;
        (m.is_dir() && m.uid() == self.euid && m.mode() & 0o077 == 0).then_some(root)
    }

    fn capture(&mut self, cfg: &Cfg, t: &MaintTarget, seen: Seen, fp: u64) -> Capture {
        use std::os::unix::fs::DirBuilderExt;
        let Some(root) = self.evidence_root() else {
            return Capture::Failed(
                "the evidence directory is not a private directory of the lifeboat's own",
            );
        };
        let now = wall_ms();
        let name = format!("{}-{}-{}", stamp(now), t.id, seen.pid);
        let dir = root.join(&name);
        if std::fs::DirBuilder::new().mode(0o700).create(&dir).is_err() {
            return Capture::Failed("the evidence folder could not be made");
        }
        let g = self.gate(cfg);
        let fp_mb = fp >> 20;
        let usage = bold_sys::usage(seen.pid).unwrap_or_default();
        let cpu_s = bold_sys::timebase_hz()
            .and_then(|hz| usage.cpu_ticks.checked_div(hz))
            .unwrap_or(0);
        let mut meta = format!(
            "{{\"v\":1,\"id\":\"{}\",\"pid\":{},\"start\":{},\"path\":\"{}\",\"uid\":{},\"footprint_mb\":{fp_mb},\"line_mb\":{},\"age_s\":{},\"cpu_s\":{cpu_s},\"disk_read_mb\":{},\"disk_written_mb\":{},\"gate\":{{\"level\":\"{}\",\"kernel_level\":{},\"avail_pct\":{},\"free_mb\":{}}}",
            json_str(&t.id),
            seen.pid,
            seen.start_us,
            json_str(&t.path),
            t.uid,
            t.footprint_mb,
            now.saturating_sub(seen.start_us / 1000) / 1000,
            usage.disk_read >> 20,
            usage.disk_written >> 20,
            g.level.name(),
            g.kernel_level,
            g.avail_pct,
            g.free_mb
        );
        // The record must exist before any signal: a capture with no meta.json is no evidence at all.
        if bold_proto::fsx::write_atomic(
            &dir.join("meta.json"),
            format!(
                "{meta},\"steps\":\"planned: {}\"}}\n",
                steps_text(&t.evidence)
            )
            .as_bytes(),
            0o600,
            true,
        )
        .is_err()
        {
            return Capture::Failed("meta.json could not be written");
        }
        meta.push_str(",\"steps\":[");
        let mut ok = 0usize;
        for (k, step) in t.evidence.iter().enumerate() {
            if k > 0 {
                meta.push(',');
            }
            // Before each step: current rules, no emergency, the same process; then its own fresh numbers.
            if !self.fresh(cfg) {
                return Capture::Aborted("the rules changed");
            }
            let g = self.gate(cfg);
            if let Some(why) = g.emergency() {
                return Capture::Aborted(why);
            }
            if !self.same(t, seen) {
                return Capture::Aborted("the process is gone");
            }
            let fp_now = bold_sys::usage(seen.pid).map_or(fp, |u| u.footprint);
            let skip = if g.free_mb < DISK_RESERVE_MB {
                Some("under 2048 MB free disk")
            } else if *step == Evidence::Heap
                && (fp_now > HEAP_MAX_MB.saturating_mul(1 << 20)
                    || g.kernel_level != 1
                    || g.avail_pct < HEAP_MIN_AVAIL_PCT)
            {
                Some("heap needs a footprint at most 8192 MB, kernel level 1 and 25 % available")
            } else {
                None
            };
            if let Some(why) = skip {
                let _ = write!(
                    meta,
                    "{{\"name\":\"{}\",\"skipped\":\"{why}\"}}",
                    step.name()
                );
                continue;
            }
            match self.run_step(cfg, &dir, *step, seen.pid) {
                StepEnd::Aborted(why) => return Capture::Aborted(why),
                StepEnd::Done(s) => {
                    if s.code == Some(0) && !s.timed_out && !s.cut {
                        ok = ok.saturating_add(1);
                    }
                    let _ = write!(
                        meta,
                        "{{\"name\":\"{}\",\"argv\":\"{}\",\"ms\":{},\"code\":{},\"timed_out\":{},\"bytes\":{},\"cut\":{}}}",
                        step.name(),
                        json_str(&s.argv),
                        s.ms,
                        s.code.map_or("null".to_string(), |c| c.to_string()),
                        s.timed_out,
                        s.bytes,
                        s.cut
                    );
                }
            }
        }
        meta.push_str("]}\n");
        // The planned record is already on disk; a failed rewrite only loses the step details.
        let _ = bold_proto::fsx::write_atomic(&dir.join("meta.json"), meta.as_bytes(), 0o600, true);
        Capture::Done {
            name,
            ok,
            of: t.evidence.len(),
        }
    }

    /// One evidence step: the compiled-in argv under `taskpolicy -b`, its own process group, no environment but a
    /// fixed PATH, stdin from /dev/null, stdout and stderr to `<name>.txt` (0600, created new, no link followed).
    /// The whole group is killed at the time limit, when the file passes `STEP_CAP`, when the gate leaves calm or the
    /// rules change; the leader is always reaped.
    fn run_step(&mut self, cfg: &Cfg, dir: &Path, step: Evidence, pid: i32) -> StepEnd {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt;
        let p = pid.to_string();
        let (tool, args, limit): (&str, Vec<&str>, u64) = match step {
            Evidence::Footprint => ("/usr/bin/footprint", vec!["-p", &p], 30),
            Evidence::Vmmap => ("/usr/bin/vmmap", vec!["-summary", "-forkCorpse", &p], 60),
            Evidence::Heap => ("/usr/bin/heap", vec!["-s", "--forkCorpse", &p], 120),
        };
        let argv = format!("{TASKPOLICY} -b {tool} {}", args.join(" "));
        let file = dir.join(format!("{}.txt", step.name()));
        let done = |code, timed_out, ms, bytes, cut| {
            StepEnd::Done(Step {
                argv: argv.clone(),
                ms,
                code,
                timed_out,
                bytes,
                cut,
            })
        };
        let Ok(out) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(bold_lifeboat_contract::checked::O_NOFOLLOW)
            .open(&file)
        else {
            return done(None, false, 0, 0, false);
        };
        // Our own handle on the same open file: its size is read, and it is cut, through this (never the path again).
        let (Ok(err), Ok(mine)) = (out.try_clone(), out.try_clone()) else {
            return done(None, false, 0, 0, false);
        };
        let t0 = std::time::Instant::now();
        let spawned = std::process::Command::new(TASKPOLICY)
            .arg("-b")
            .arg(tool)
            .args(&args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err)
            .current_dir("/")
            .process_group(0)
            .spawn();
        let Ok(mut child) = spawned else {
            return done(None, false, 0, 0, false);
        };
        // The group the step leads (process_group(0)): signalled while the leader is still unreaped, so the id is
        // still ours.
        let end = |c: &mut std::process::Child| {
            if let Ok(pg) = i32::try_from(c.id()) {
                if pg > 1 {
                    let _ = bold_sys::send_signal(pg.saturating_neg(), bold_sys::SIGKILL);
                }
            }
            let _ = c.kill();
            let _ = c.wait();
        };
        let size = |f: &std::fs::File| f.metadata().map_or(0, |m| m.len());
        let (mut timed_out, mut cut) = (false, false);
        let code = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.code(),
                Ok(None) => {}
                Err(_) => {
                    end(&mut child);
                    break None;
                }
            }
            if let Some(why) = self.gate(cfg).emergency() {
                end(&mut child);
                return StepEnd::Aborted(why);
            }
            if self.inner.stop.load(Ordering::Relaxed) {
                end(&mut child);
                return StepEnd::Aborted("the lifeboat is stopping");
            }
            if !self.fresh(cfg) {
                end(&mut child);
                return StepEnd::Aborted("the rules changed");
            }
            if size(&mine) > STEP_CAP {
                end(&mut child);
                cut = true;
                break None;
            }
            if t0.elapsed() >= Duration::from_secs(limit) {
                end(&mut child);
                timed_out = true;
                break None;
            }
            std::thread::sleep(TICK);
        };
        let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut bytes = size(&mine);
        if bytes > STEP_CAP && mine.set_len(STEP_CAP).is_ok() {
            cut = true;
            bytes = STEP_CAP;
        }
        done(code, timed_out, ms, bytes, cut)
    }

    /// Keep the newest `KEEP_EVIDENCE` evidence directories of our own; remove older ones (no link followed). Runs
    /// before and after every restart try, whatever its end.
    fn prune(&self) {
        let Some(root) = self.evidence_root() else {
            return;
        };
        prune_in(&root, self.euid);
    }
}

/// Keep the newest `KEEP_EVIDENCE` directories in `root` whose names are exactly ours and that are directories of
/// `euid` (lstat: no link); remove the older ones.
fn prune_in(root: &Path, euid: u32) {
    use std::os::unix::fs::MetadataExt;
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut names: Vec<String> = rd
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| evidence_name(n))
        .filter(|n| {
            std::fs::symlink_metadata(root.join(n)).is_ok_and(|m| m.is_dir() && m.uid() == euid)
        })
        .collect();
    names.sort();
    let drop = names.len().saturating_sub(KEEP_EVIDENCE);
    for n in names.iter().take(drop) {
        let _ = std::fs::remove_dir_all(root.join(n));
    }
}

enum Capture {
    /// The directory name, the steps that succeeded, and the steps planned. `meta.json` is on disk.
    Done { name: String, ok: usize, of: usize },
    /// Stopped by the gate, the rules or the lifeboat's stop: no signal.
    Aborted(&'static str),
    /// No evidence record could be made: no signal.
    Failed(&'static str),
}

struct Step {
    argv: String,
    ms: u64,
    code: Option<i32>,
    timed_out: bool,
    bytes: u64,
    cut: bool,
}

enum StepEnd {
    Done(Step),
    Aborted(&'static str),
}

/// Exactly `20261219t031530z-<id>-<pid>`: the stamp `fmt_stamp` writes, an id as the rules allow (`[a-z0-9-]{1,32}`),
/// and a pid. Nothing else in the directory is ever removed.
fn evidence_name(n: &str) -> bool {
    let b = n.as_bytes();
    let digits = |r: Option<&[u8]>, lo: usize, hi: usize| {
        r.is_some_and(|r| (lo..=hi).contains(&r.len()) && r.iter().all(u8::is_ascii_digit))
    };
    if !(digits(b.get(..8), 8, 8)
        && b.get(8) == Some(&b't')
        && digits(b.get(9..15), 6, 6)
        && b.get(15) == Some(&b'z')
        && b.get(16) == Some(&b'-'))
    {
        return false;
    }
    let Some(rest) = b.get(17..) else {
        return false;
    };
    let Some(dash) = rest.iter().rposition(|c| *c == b'-') else {
        return false;
    };
    let (id, pid) = (rest.get(..dash), rest.get(dash.saturating_add(1)..));
    id.is_some_and(|id| {
        (1..=32).contains(&id.len())
            && id
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    }) && digits(pid, 1, 10)
}

/// `s` cut to at most `max` bytes at a character boundary, marked with "..." when cut.
fn fit(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}...", s.get(..end).unwrap_or("")).into()
}

fn cfg_mode(c: &Cfg) -> MaintMode {
    c.targets
        .iter()
        .map(|t| c.eff(t))
        .max()
        .unwrap_or(MaintMode::Off)
}

/// The log line's `mode`: armed only when the effective mode is armed.
fn line_mode(m: MaintMode) -> Mode {
    if m == MaintMode::Armed {
        Mode::Armed
    } else {
        Mode::DryRun
    }
}

fn steps_text(ev: &[Evidence]) -> String {
    if ev.is_empty() {
        return "no evidence steps".into();
    }
    ev.iter().map(|e| e.name()).collect::<Vec<_>>().join(", ")
}

fn tail(t: &MaintTarget, n: usize) -> String {
    format!(
        ",\"target\":\"{}\",\"threshold_mb\":{},\"restarts_24h\":{n},\"max_per_day\":{}",
        json_str(&t.id),
        t.footprint_mb,
        t.max_per_day
    )
}

fn stamp(ms: u64) -> String {
    bold_proto::time::fmt_stamp(i64::try_from(ms).unwrap_or(0))
}

/// "26 d", "5 h", "12 min".
fn s_age(start_us: u64, now_ms: u64) -> String {
    let s = now_ms.saturating_sub(start_us / 1000) / 1000;
    if s >= 86_400 {
        format!("{} d", s / 86_400)
    } else if s >= 3600 {
        format!("{} h", s / 3600)
    } else {
        format!("{} min", s / 60)
    }
}

/// The average growth in MB per minute between two readings.
fn growth_mb_min(at: u64, fp0: u64, now: u64, fp: u64) -> i64 {
    let min = now.saturating_sub(at) / 60_000;
    if min == 0 {
        return 0;
    }
    let d = i64::try_from(fp >> 20)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(fp0 >> 20).unwrap_or(0));
    d.checked_div(i64::try_from(min).unwrap_or(1)).unwrap_or(0)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::load::load_rules;

    const MB: u64 = 1 << 20;
    const NOW: u64 = 100 * DAY_MS;
    const MIN: u64 = 60_000;
    const H: u64 = 60 * MIN;

    fn armed() -> MaintTarget {
        MaintTarget {
            mode: MaintMode::Armed,
            ..MaintTarget::fseventsd()
        }
    }
    fn go(t: &MaintTarget, m: MaintMode, fp: u64, over: u32, g: &Gate, past: &[u64]) -> Verdict {
        decide(t, m, fp, over, g, past, NOW)
    }

    #[test]
    fn the_restart_waits_for_a_sustained_line_and_holds_for_an_emergency_the_gap_and_the_cap() {
        let t = armed();
        let a = MaintMode::Armed;
        let calm = Gate::calm();
        assert_eq!(
            go(&t, a, 4000 * MB, 3, &calm, &[]),
            Verdict::Quiet,
            "under the line"
        );
        assert_eq!(go(&t, a, 4200 * MB, 2, &calm, &[]), Verdict::Building);
        assert_eq!(go(&t, a, 4200 * MB, 3, &calm, &[]), Verdict::Restart);
        // Dry run: the target's own mode, or either tier's, makes it a would-restart; off is quiet.
        let dry = MaintTarget::fseventsd();
        let m = dry.mode.capped(Mode::Armed, LastResort::Armed);
        assert_eq!(go(&dry, m, 4200 * MB, 3, &calm, &[]), Verdict::WouldRestart);
        for m in [
            a.capped(Mode::DryRun, LastResort::Armed),
            a.capped(Mode::Armed, LastResort::DryRun),
        ] {
            assert_eq!(go(&t, m, 4200 * MB, 3, &calm, &[]), Verdict::WouldRestart);
        }
        assert_eq!(
            go(
                &t,
                a.capped(Mode::Armed, LastResort::Off),
                4200 * MB,
                3,
                &calm,
                &[]
            ),
            Verdict::Quiet
        );
        assert_eq!(
            go(&t, MaintMode::Off, 4200 * MB, 3, &calm, &[]),
            Verdict::Quiet
        );
        // The emergency path's state holds it.
        for g in [
            Gate {
                level: Level::Act,
                ..calm
            },
            Gate {
                level: Level::Critical,
                ..calm
            },
            Gate {
                kernel_level: 4,
                ..calm
            },
            Gate {
                lr_trigger: true,
                ..calm
            },
            Gate {
                kill_in_flight: true,
                ..calm
            },
            Gate {
                stale: true,
                ..calm
            },
        ] {
            assert!(
                matches!(
                    go(&t, a, 4200 * MB, 3, &g, &[]),
                    Verdict::Hold(Hold::Emergency(_))
                ),
                "{g:?}"
            );
        }
        assert_eq!(
            go(
                &t,
                a,
                4200 * MB,
                3,
                &Gate {
                    writer: false,
                    ..calm
                },
                &[]
            ),
            Verdict::Hold(Hold::NoWriter)
        );
        // The gap, and the cap.
        assert!(matches!(
            go(&t, a, 4200 * MB, 3, &calm, &[NOW - 30 * MIN]),
            Verdict::Hold(Hold::Gap { .. })
        ));
        assert_eq!(
            go(
                &t,
                a,
                4200 * MB,
                3,
                &calm,
                &[NOW - 23 * H, NOW - 10 * H, NOW - 2 * H]
            ),
            Verdict::Hold(Hold::Cap {
                n: 3,
                until_ms: NOW + H
            })
        );
        // The ledger: another id and a gone entry do not count; a future stamp counts as now.
        let entry = |id: &str, ts: u64, outcome: &str| {
            format!(
                r#"{{"id":"{id}","ts":{ts},"pid":2,"start":1,"footprint_mb":1,"outcome":"{outcome}","new_pid":null,"evidence":null}}"#
            )
        };
        let text = format!(
            r#"{{"v":1,"updated_ms":1,"restarts":[{},{},{},{}],"holds":[{{"id":"fseventsd","rules":"00000000000000ff"}}]}}"#,
            entry("other", NOW - 30 * MIN, "respawned"),
            entry("fseventsd", NOW - 30 * MIN, "gone"),
            entry("fseventsd", NOW - 5 * H, "respawned"),
            entry("fseventsd", NOW + DAY_MS, "pending"),
        );
        let l = parse(&text).unwrap();
        assert_eq!(
            (l.entries.len(), l.holds.clone()),
            (4, vec![("fseventsd".to_string(), 255)])
        );
        assert_eq!(
            parse(&to_json(&l, NOW)).unwrap(),
            l,
            "the ledger round-trips"
        );
        let past: Vec<u64> = counted(&l.entries, "fseventsd").collect();
        assert_eq!(past, vec![NOW - 5 * H, NOW + DAY_MS]);
        assert!(matches!(
            go(&t, a, 4200 * MB, 3, &calm, &past),
            Verdict::Hold(Hold::Gap { until_ms }) if until_ms == NOW + H
        ));
        // A damaged ledger is refused whole (the caller then holds armed restarts 24 h), never read as empty.
        for bad in [
            text.replace(r#""ts":"#, r#""ts":"x","t":"#),
            text.replace(r#""v":1"#, r#""v":2"#),
            text.replace("restarts", "r"),
            text.replace(r#""outcome":"gone""#, r#""outcome":"lost""#),
            text.get(..text.len() / 2).unwrap().to_string(),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
        // Retention: past 64 entries, gone ones go first, then old ones; nothing younger than 24 h is dropped.
        let mk = |ts: u64, o: Outcome| Entry {
            id: "fseventsd".into(),
            ts,
            pid: 2,
            start: 1,
            footprint_mb: 1,
            outcome: o,
            new_pid: None,
            evidence: None,
        };
        let mut es: Vec<Entry> = (0..70)
            .map(|k| mk(NOW - 2 * DAY_MS + k, Outcome::Respawned))
            .collect();
        es.extend((0..70).map(|k| mk(NOW - H + k, Outcome::Respawned)));
        es.push(mk(NOW - MIN, Outcome::Gone));
        es.push(mk(NOW - 8 * DAY_MS, Outcome::Respawned));
        retain(&mut es, NOW);
        assert_eq!(
            es.len(),
            70,
            "every entry of the last 24 h, and nothing else"
        );
        assert!(es
            .iter()
            .all(|e| e.ts > NOW - DAY_MS && e.outcome == Outcome::Respawned));
        // The monotonic floor: a wall clock that jumped 2 h forward still sees this run's restart 30 min ago.
        let floor = restarts(
            &[],
            "x",
            &[(NOW - 30 * MIN, 10 * H - 30 * MIN)],
            NOW + 2 * H,
            10 * H,
        );
        assert!(matches!(
            decide(&t, a, 4200 * MB, 3, &calm, &floor, NOW + 2 * H),
            Verdict::Hold(Hold::Gap { .. })
        ));
        assert_eq!(streak(2, true, true), 3);
        assert_eq!(streak(2, false, true), 1, "a new instance starts again");
        assert_eq!(streak(2, true, false), 0);
    }

    #[test]
    fn the_restart_goes_ahead_once_each_blocking_fact_flips() {
        let t = armed();
        let a = MaintMode::Armed;
        let calm = Gate::calm();
        let fp = 4200 * MB;
        // Each held case of the test above, with only its blocking fact flipped.
        assert_eq!(
            go(&t, a, 4096 * MB, 3, &calm, &[]),
            Verdict::Restart,
            "at the line"
        );
        assert_eq!(
            go(&t, a, fp, 3, &calm, &[]),
            Verdict::Restart,
            "a calm gate"
        );
        assert_eq!(
            go(
                &t,
                a,
                fp,
                3,
                &Gate {
                    kernel_level: 2,
                    ..calm
                },
                &[]
            ),
            Verdict::Restart,
            "kernel warn does not defer: a restart frees memory"
        );
        assert_eq!(
            go(&t, a, fp, 3, &calm, &[NOW - 61 * MIN]),
            Verdict::Restart,
            "past the gap"
        );
        assert_eq!(
            go(
                &t,
                a,
                fp,
                3,
                &calm,
                &[NOW - DAY_MS - 1, NOW - 10 * H, NOW - 2 * H]
            ),
            Verdict::Restart,
            "the oldest left the 24 h window: 2 in it"
        );
        let text = format!(
            r#"{{"v":1,"restarts":[{{"id":"fseventsd","ts":{},"pid":2,"start":1,"footprint_mb":1,"outcome":"gone"}}]}}"#,
            NOW - MIN
        );
        let l = parse(&text).unwrap();
        assert_eq!(l.entries.len(), 1, "the gone entry parsed");
        let past: Vec<u64> = counted(&l.entries, "fseventsd").collect();
        assert_eq!(
            go(&t, a, fp, 3, &calm, &past),
            Verdict::Restart,
            "a gone entry does not count"
        );
        assert!(
            parse("").is_err() && parse(r#"{"v":1,"restarts":[]}"#).unwrap() == Ledger::default()
        );
        let floor = restarts(
            &[],
            "x",
            &[(NOW - 61 * MIN, 10 * H - 61 * MIN)],
            NOW + 2 * H,
            10 * H,
        );
        assert_eq!(
            decide(&t, a, fp, 3, &calm, &floor, NOW + 2 * H),
            Verdict::Restart,
            "past the gap by the monotonic clock too"
        );
        // The gate: each emergency fact survives the packing, and a calm one reads back calm.
        let g = GateCell::default();
        assert!(g.read(1, STALE_MS).stale, "never published: stale");
        for x in [
            Gate {
                level: Level::Act,
                ..calm
            },
            Gate {
                level: Level::Critical,
                ..calm
            },
            Gate {
                kernel_level: 4,
                ..calm
            },
            Gate {
                lr_trigger: true,
                ..calm
            },
            Gate {
                kill_in_flight: true,
                ..calm
            },
            Gate {
                writer: false,
                avail_pct: 7,
                free_mb: 9,
                ..calm
            },
        ] {
            g.publish(&x, 1000);
            assert_eq!(
                g.read(1000, STALE_MS),
                Gate {
                    avail_pct: x.avail_pct.min(255),
                    ..x
                }
            );
        }
        let calm255 = Gate {
            avail_pct: 100,
            ..calm
        };
        g.publish(&calm255, 1000);
        assert_eq!(g.read(1000 + STALE_MS, STALE_MS), calm255);
        assert!(g.read(1001 + STALE_MS, STALE_MS).stale);
        assert_eq!(stale_ms(10_000, 2_000), STALE_MS);
        assert_eq!(stale_ms(600_000, 2_000), 1_800_000, "a slow poll widens it");
        // The streak starts again for a new instance or a reading under the line.
        assert_eq!(streak(2, true, true), 3);
        assert_eq!(streak(2, false, true), 1);
        // The status text is cut to fit, never emptied.
        let long = "x".repeat(300);
        assert_eq!(fit(&long, STATUS).len(), STATUS);
        assert_eq!(fit("short", STATUS), "short");
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bold-maint-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The thread's worker with the rules of `ld`, not running.
    fn worker(d: &Path, ld: &Loaded) -> Worker {
        let inner = Arc::new(Inner {
            gate: GateCell::default(),
            cfg: Mutex::new(Some(Arc::new(Cfg::of(ld, 0, false)))),
            cfg_gen: AtomicU64::new(1),
            cancel: AtomicU64::new(0),
            text: Mutex::new(Buf::default()),
            stop: AtomicBool::new(false),
        });
        let origin = std::time::Instant::now();
        Worker::new(inner, Shared::new(), d, origin, bold_sys::euid())
    }

    #[test]
    fn a_restart_counts_once_so_the_cap_allows_the_third_of_a_day() {
        let d = scratch("count");
        let mut w = worker(&d, &load_rules(&d.join("rules.json"), None).0);
        w.pick_up();
        let t = armed();
        let now = wall_ms();
        for ts in [now - 1, now] {
            w.ledger.entries.push(Entry {
                id: t.id.clone(),
                ts,
                pid: 2,
                start: 1,
                footprint_mb: 1,
                outcome: Outcome::Respawned,
                new_pid: None,
                evidence: None,
            });
            let mono = w.mono();
            w.ts[0].monos.push((ts, mono));
        }
        let past = w.past(&t, MaintMode::Armed, 0);
        assert_eq!(past.len(), 2);
        let calm = Gate::calm();
        let third =
            |past: &[u64]| decide(&t, MaintMode::Armed, 4200 * MB, 3, &calm, past, now + 2 * H);
        assert_eq!(third(&past), Verdict::Restart);
        // Negative control: with a third restart the cap of 3 holds.
        assert!(matches!(
            third(&[past[0], past[1], now]),
            Verdict::Hold(Hold::Cap { n: 3, .. })
        ));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_start_with_a_refused_rules_file_keeps_the_hold_and_changed_rules_end_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("hold");
        let f = d.join("rules.json");
        let put = |mb: u64| {
            let text = format!(
                r#"{{"v":1,"mode":"armed","uids":[501],"maintenance":{{"targets":[{{"id":"leaky","path":"/usr/libexec/leaky","uid":0,"mode":"armed","footprint_mb":{mb}}}]}}}}"#
            );
            std::fs::write(&f, text).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        put(4096);
        let (good, refused) = load_rules(&f, None);
        assert_eq!(refused, None);
        let hold = (
            "leaky".to_string(),
            target_fp(&good.rules.maintenance.targets[0]),
        );
        // A lifeboat start with these rules and the saved hold: is it kept, and does it hold the target?
        let start = |ld: &Loaded| {
            let mut w = worker(&d, ld);
            w.ledger.holds = vec![hold.clone()];
            w.pick_up();
            (w.ledger.holds.len(), w.held("leaky"))
        };
        assert_eq!(start(&good), (1, true));
        std::fs::write(&f, "not json").unwrap();
        let (defaults, refused) = load_rules(&f, None);
        assert!(refused.is_some());
        assert_eq!(start(&defaults), (1, false), "kept for the next good rules");
        put(5000);
        assert_eq!(start(&load_rules(&f, None).0), (0, false));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn prune_keeps_the_newest_eight_and_removes_only_its_own_names() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("bold-maint-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let euid = std::fs::metadata(&root).unwrap().uid();
        let ours: Vec<String> = (0..10)
            .map(|k| format!("{}-fseventsd-{}", stamp(NOW + k * MIN), 380 + k))
            .collect();
        for n in &ours {
            assert!(evidence_name(n), "{n}");
            std::fs::create_dir(root.join(n)).unwrap();
        }
        let theirs = [
            "20261219tXXXXXXz-backup",
            "20261219t031530z-Fs-1",
            "20261219t031530z-fseventsd-",
            "20261219t031530z-fseventsd-12x",
            "notes",
        ];
        for n in theirs {
            assert!(!evidence_name(n), "{n}");
            std::fs::create_dir(root.join(n)).unwrap();
        }
        prune_in(&root, euid);
        let mut left: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want: Vec<String> = ours[2..].to_vec();
        want.extend(theirs.iter().map(|s| s.to_string()));
        want.sort();
        assert_eq!(left, want, "the two oldest of ours went; nothing else");
        // Another owner's directory is never ours to remove.
        prune_in(&root, euid.wrapping_add(1));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), want.len());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
