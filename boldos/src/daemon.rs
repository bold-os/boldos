//! `Bold --tree bold`: THE ONE long-lived process launchd starts (label `{namespace}.supd`; the pkg's `co.boldos.supd`).
//!
//!   launchd → Bold → s6-supervise (one per service, one per logger) → service / s6-log
//!
//! Bold is the scanner (keeper.rs: spawn, pipe, reap, respawn, ADOPT) and the controller: boot waves
//! + load gate (plan.rs), timers (schedule.rs), ready waits, health probes, the RSS cap, the memory
//! hold, on-demand idle stops, and the control socket (same protocol and verbs as the Node boldd, so
//! bin/boldctl works unchanged). The restart policy itself runs in each service's ./finish
//! (finish.rs), so it keeps working while Bold is down.
//!
//! Bold owns no service process. SIGTERM (launchd bootout, an upgrade) makes it exit 143 and leave
//! every supervisor and service running; the next Bold adopts them. `boldctl shutdown` is the only
//! thing that takes the tree down: every service down, every supervisor out, then exit 0 (launchd's
//! `KeepAlive` SuccessfulExit=false leaves it down). `drain` stops every row in reverse `after`
//! order and keeps them stopped, but Bold stays up.

use crate::ctx::{write_atomic, write_if_changed, Ctx};
use crate::json::{self, n, obj, opt_n, s, Arr, Bool, Value};
use crate::keeper::{Keeper, Kept, S6Keeper};
use crate::quiet::log;
use crate::registry::{launchd_conflict, launchd_loaded, Ready, Registry, Row};
use crate::state::{self, Bo, HoldBy, Persist, Policy, StopBy};
use crate::verdict::{asleep, child_view, down_seen, is_ready, parse_request, stop_reply, Control, Down, Facts, Request, Wait};
use crate::{plan, probe, s6, schedule, svcdir, sys};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// The cap when `hw.memsize` cannot be read. Compared with the physical footprint of the row's whole process
/// tree (`sys::usage`, guard.rs), not RSS.
pub const DEFAULT_RSS_CAP_MB: f64 = 4096.0;
/// A row with no `rssCapMb` may use this share of the Mac's memory (its whole tree) before it restarts. It
/// only catches a runaway: the memory shed handles a box that is short of memory. A fixed 4 GB default
/// was fine while only the main pid counted; a model runner child of a server is far larger.
pub const DEFAULT_RSS_CAP_SHARE: f64 = 0.75;
pub const HEALTH_FAILS: u32 = 3;
/// The limit of one http or tcp health probe (a cmd probe has its own, `timeoutS`).
const HEALTH_PROBE_LIMIT: Duration = Duration::from_secs(3);
/// The limit of one ready probe of an `after` row that this tree does not run, how long the loop waits for its answer
/// before it goes on, and how long a "ready" counts.
const DEP_PROBE_LIMIT: Duration = Duration::from_secs(2);
const DEP_PROBE_WAIT: Duration = Duration::from_millis(100);
const DEP_ANSWER_MS: f64 = 3_000.0;
/// The default guard sample cadence: footprint cap and write counters over each row's process group.
pub const GUARD_MS: f64 = 2000.0;
/// A drain step waits the row's stop grace plus this long: s6's SIGKILL comes at the grace, then
/// ./finish may run for up to its timeout-finish (10 s).
pub const DRAIN_MARGIN_S: f64 = 15.0;
/// How long a stop or a shutdown waits for a stop grace: the grace plus the drain margin (s6's SIGKILL comes at the
/// grace), at least 20 s, at most 100 s (the CLI waits 120 s for a stop, 300 s for a shutdown).
fn stop_wait_ms(grace_s: f64) -> f64 {
    ((grace_s + DRAIN_MARGIN_S) * 1000.0).clamp(20_000.0, 100_000.0)
}
/// Concurrent control-socket connections (docs/history/resource-guard-full.md, "File descriptors and processes").
pub const CONN_MAX: usize = 64;

/// A loop's cadence on an injected clock: `fire(now, every)` is true, and remembered, when `every` ms have passed
/// since the last fire. The caller passes `sys::mono_ms()`; a test passes its own numbers.
#[derive(Clone, Copy, Debug)]
pub struct Cadence(Option<f64>);
impl Cadence {
    fn from(t: f64) -> Cadence {
        Cadence(Some(t))
    }
    fn due_at_once() -> Cadence {
        Cadence(None)
    }
    pub fn fire(&mut self, now: f64, every: f64) -> bool {
        let due = self.0.is_none_or(|last| now - last >= every);
        if due {
            self.0 = Some(now);
        }
        due
    }
}

/// A row's sampled processes (pid, start, written) as the throttle's tree: with each parent pid from the process
/// table (0 when unknown) and its `pbi_flags` read now.
fn tp_tree(procs: &[(i32, u64, u64)], pairs: Option<&Vec<crate::guard::PsRow>>) -> Vec<crate::guard::TpProc> {
    procs.iter().map(|&(p, st, _)| (p, st, pairs.and_then(|rows| rows.iter().find(|r| r.0 == p).map(|r| r.1)).unwrap_or(0), sys::pbi_flags(p))).collect()
}

/// The one wait a reload (or the start-up) gives the supervisors of every removed row together (review round 4,
/// Astra #24, 2026-12-14). Before, 15 s per row plus 5 s for its logger, one row after another, in the request loop.
const RETIRE_WAIT_MS: u64 = 3_000;

/// A row that left the registry, from its release until its supervisor is gone.
#[derive(Clone, Debug, PartialEq)]
struct Retiring {
    /// Its main pid (= its process group) when it was released, and that pid's start time.
    main: i32,
    main_start: Option<u64>,
    members: usize,
    /// The second-line group reap's grace (its stop grace, at most 7 s).
    grace_ms: u64,
    since: f64,
    /// The last release error.
    error: String,
    /// Failed releases so far.
    tries: u32,
}

/// The rows waiting to finish their retirement. Pure bookkeeping, tested alone.
#[derive(Default, Debug)]
struct RetireBook {
    rows: BTreeMap<String, Retiring>,
}

impl RetireBook {
    /// After one release round over `tried`: a row in `failed` is kept (its error and try count updated; the first
    /// failure keeps its original `since`); any other is done and leaves the book. Returns (done, ids that failed for
    /// the first time).
    fn settle(&mut self, tried: Vec<(String, Retiring)>, failed: &[(String, String)]) -> (Vec<(String, Retiring)>, Vec<String>) {
        let (mut done, mut newly) = (Vec::new(), Vec::new());
        for (id, mut r) in tried {
            match failed.iter().find(|(f, _)| *f == id) {
                Some((_, e)) => {
                    if !self.rows.contains_key(&id) {
                        newly.push(id.clone());
                    }
                    r.error = e.clone();
                    r.tries += 1;
                    self.rows.insert(id, r);
                }
                None => {
                    self.rows.remove(&id);
                    done.push((id, r));
                }
            }
        }
        (done, newly)
    }
}

/// Why a row is kept down. A row can have more than one reason, and it comes back only when it has none
/// (`Daemon::resume`): before 2026-12-22 each place that started a row again checked its own part of the reasons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownBy {
    Owner,
    Drain,
    WriteBudget,
    Shed,
    Failed,
    MemoryHold,
}

impl DownBy {
    fn name(self) -> &'static str {
        match self {
            DownBy::Owner => "stopped by request",
            DownBy::Drain => "drained",
            DownBy::WriteBudget => "stopped for its write budget",
            DownBy::Shed => "shed for memory pressure",
            DownBy::Failed => "failed",
            DownBy::MemoryHold => "held after a memory kill",
        }
    }

    /// Does it keep a timer from its slots? A timer that gave up keeps them: `backoff::timer_next` adds the pause.
    fn ends_slots(self) -> bool {
        self != DownBy::Failed
    }

    /// The first reason that applies. Pure.
    fn first(stop: Option<StopBy>, write_stop: bool, shed: bool, bo: &Bo) -> Option<DownBy> {
        match stop {
            Some(StopBy::Owner) => Some(DownBy::Owner),
            Some(StopBy::Drain) => Some(DownBy::Drain),
            None if write_stop => Some(DownBy::WriteBudget),
            None if shed => Some(DownBy::Shed),
            None => match bo.policy {
                Policy::Failed => Some(DownBy::Failed),
                Policy::Held(_) => Some(DownBy::MemoryHold),
                Policy::Ok | Policy::Backoff { .. } => None,
            },
        }
    }
}

/// Mark an on-demand row used: set its idle clock's mtime to now (the mtime is the clock), or make the file. Nothing
/// is truncated or written. The open refuses a link in the last component (`O_NOFOLLOW`) and does not wait on a FIFO
/// (`O_NONBLOCK`); then the open descriptor must be a regular file with one link, so a hard link planted to another
/// file is not touched either. The row's profile lets it change the file's data and times only (`bold_proto::sandbox`).
fn touch_idle_clock(path: &std::path::Path) -> Result<(), String> {
    use bold_lifeboat_contract::checked::{O_NOFOLLOW, O_NONBLOCK};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .mode(0o644)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let m = f.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !m.is_file() || m.nlink() != 1 {
        return Err(format!("{}: not a regular file with one link; left alone", path.display()));
    }
    f.set_modified(std::time::SystemTime::now()).map_err(|e| format!("{}: {e}", path.display()))
}

fn env_f(k: &str) -> Option<f64> {
    std::env::var(k).ok().and_then(|v| v.parse().ok())
}

/// The registry document and its rows from `path`. A row with no `label` gets `{namespace}.{id}`.
fn read_document(ctx: &Ctx, path: &std::path::Path) -> Result<(String, Registry), String> {
    let t = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let r = Registry::parse(&t)?.with_namespace(&ctx.namespace);
    Ok((t, r))
}

/// The document in force, from `--registry-json <file>`, else <sup>/registry.json itself (write the document there).
fn read_source(ctx: &Ctx) -> Result<(String, Registry), String> {
    let (t, r) = read_document(ctx, ctx.registry_json.as_deref().unwrap_or(&ctx.registry_path()))?;
    for e in &r.errors {
        log(&format!("registry: {e}"));
    }
    Ok((t, r))
}

/// The registry at daemon start: on failure the previous registry.json (a broken edit must not take the tree down).
/// `Daemon::save_registry` writes the copy.
fn read_registry(ctx: &Ctx) -> Result<(String, Registry), String> {
    read_source(ctx).or_else(|e| {
        log(&format!("registry not read: {e}; keeping the previous registry.json"));
        read_document(ctx, &ctx.registry_path()).map_err(|_| format!("{e}; and no previous registry.json"))
    })
}

struct Kid {
    row: Row,
    next_at: Option<f64>,
    wait: Option<Wait>,
    adopted: bool,
    health: Health,
}

/// The health probe of one row.
struct Health {
    /// The process `fails` counts for: a new one starts from 0.
    pid: i32,
    /// Failures in a row.
    fails: u32,
    /// A probe in flight on its own thread: (the pid it checks, its answer). Pid 0: its answer is not used.
    probing: Option<(i32, mpsc::Receiver<bool>)>,
    last: Cadence,
}

impl Health {
    fn new() -> Health {
        Health { pid: 0, fails: 0, probing: None, last: Cadence::due_at_once() }
    }
    /// Count one answer for the process `pid`: the failures in a row.
    fn count(&mut self, pid: i32, ok: bool) -> u32 {
        if self.pid != pid {
            (self.pid, self.fails) = (pid, 0);
        }
        self.fails = if ok { 0 } else { self.fails + 1 };
        self.fails
    }
}

impl Kid {
    /// Keep why the boot plan does not start the row; one log line when it changes.
    fn note_wait(&mut self, wait: Wait) {
        if self.wait.as_ref() != Some(&wait) {
            match &wait {
                Wait::Blocked(why) => log(&format!("{}: blocked — {why}", self.row.id)),
                Wait::Waiting(why) => log(&format!("{}: waiting — {why}", self.row.id)),
            }
        }
        self.wait = Some(wait);
    }
}

enum Msg {
    Req(Request, mpsc::Sender<Reply>),
    View(String, mpsc::Sender<Option<Value>>),
    /// One drain step, from the connection thread: Ok(true) = it was running and is asked down.
    Down(String, mpsc::Sender<Result<bool, String>>),
}
enum Reply {
    Now(Value),
    WaitUp { id: String, old_pid: Option<i32>, probe: bool, timeout_ms: f64 },
    /// `unsaved`: why `state.json` could not be written (the stop acted; the next tick tries again).
    WaitDown { id: String, timeout_ms: f64, unsaved: Option<String> },
    /// A restart of a timer: its run was asked down, and a new one starts once it is gone.
    Rerun { id: String, timeout_ms: f64 },
    /// (id, stop grace in s) in stop order, and the ids on an `after` cycle.
    Drain { steps: Vec<(String, f64)>, stuck: Vec<String> },
}

/// (pid, comm, executable path) of one lookup.
type ExeSeen = (i32, String, Option<String>);

/// The `after` rows that hold a row back.
#[derive(Default)]
struct Deps {
    not_ready: Vec<String>,
    /// Their probe has not answered yet.
    asked: Vec<String>,
}

/// The ready probe of an `after` row that this tree does not run.
enum DepProbe {
    /// In flight on its own thread: (ready, when it answered, on the monotonic clock).
    Asked(mpsc::Receiver<(bool, f64)>),
    /// It was ready then.
    Ready(f64),
}

struct Daemon {
    ctx: Ctx,
    dep_probes: BTreeMap<String, DepProbe>,
    keeper: Box<dyn Keeper>,
    reg: Registry,
    /// The document `reg` came from: `save_registry` writes it to <sup>/registry.json.
    reg_text: String,
    /// What `install_rows` could not do (a full disk, no descriptor for a pipe), the first of it; each tick tries again while it is Some.
    unwritten: Option<String>,
    kids: BTreeMap<String, Kid>,
    persist: Persist,
    /// Why the last `state.json` write failed; None when it is saved. Each tick tries again while it is Some, and
    /// `status` shows it as `daemon.persistError` (round-2 #13, 2026-12-14).
    persist_err: Option<String>,
    started_at: f64,
    boot: state::Boot,
    gate_ms: f64,
    tick_ms: f64,
    health_ms: f64,
    /// The guard sample cadence (`BOLD_GUARD_MS`; default the health cadence, at most `GUARD_MS`).
    guard_ms: f64,
    /// When each loop last ran, on the monotonic clock (`sys::mono_ms`), not the wall clock.
    last_tick: Cadence,
    last_guard: Cadence,
    launchd: (f64, HashSet<String>),
    exit_at: Option<(f64, i32)>,
    /// Per row: the last `exe_for` lookup.
    exe_cache: RefCell<BTreeMap<String, ExeSeen>>,
    /// The resource guard (guard.rs): pressure, the shed list, the write book. Persisted in `<sup>/guard.json`.
    guard: crate::guard::State,
    /// The supervisor's event stream (`<root>/events/sup`), for the guard's actions. None when it cannot open.
    events: Option<bold_proto::writer::Writer>,
    /// Multiplies the guard's times (`BOLD_GUARD_SCALE`, tests only; 1.0 otherwise).
    guard_scale: f64,
    /// The available-percent thresholds of the memory shed (`BOLD_GUARD_AVAIL_*`, tests only).
    mem_limits: crate::guard::MemLimits,
    /// Tests only (`BOLD_TEST_GUARD_AVAIL_FILE`): a file holding the percent available, read instead of the effective
    /// percent (`guard::guard_avail`); a missing or junk file means no percent signal.
    avail_file: Option<std::path::PathBuf>,
    /// The footprint cap of a row with no `rssCapMb`: `DEFAULT_RSS_CAP_SHARE` of `hw.memsize`.
    default_cap_mb: f64,
    /// The smallest row footprint the memory shed stops (guard::shed_min; `BOLD_GUARD_SHED_MIN_MB` in tests).
    shed_min_bytes: u64,
    /// The disk ballast (ballast.rs): `supervisor.ballast` is deleted when the volume enters the critical band, and
    /// `keep.ballast` is spent a piece at a time when the `state.json` save hits ENOSPC.
    ballast: crate::ballast::Ballast,
    /// The pcontrol ballast (pcballast.rs): a marked, idle memory holder the kernel kills first at swap exhaustion.
    pc_ballast: crate::pcballast::PcBallast,
    /// The pause test in flight (at most one, box-wide): see `PauseJob`.
    pause: Option<PauseJob>,
    /// Rows that left the registry and whose supervisor has not exited yet (review round 4, Astra #24).
    retiring: RetireBook,
    /// The guard's spawns (`ioreg`, `taskpolicy`) run on a worker thread (slow.rs): the tick queues them and
    /// reads the last result, so a `svc stop` is never held behind a slow spawn.
    slow: crate::slow::Slow,
    /// The disk wear monitor (wear.rs): the per-disk ledger (`<sup>/disks.json`), its worker, its cadence, this boot
    /// (kern.bootsessionuuid and kern.boottime, not `BOLD_TEST_BOOT_AT`: the counters restart with the real boot), and the
    /// smartctl found at start.
    wear: crate::wear::Ledger,
    wear_worker: crate::slow::WearWorker,
    last_wear: Cadence,
    wear_boot: crate::wear::Boot,
    smartctl: Option<std::path::PathBuf>,
}

/// A pause test of one row (guard.rs, "the causal stop"): a thread freezes the row, reads the volume counter and sends
/// each result here; `guard_tick` reads them with `try_recv`, so the loop never waits for the experiment.
struct PauseJob {
    id: String,
    /// The UTC day of the bytes that asked for the test.
    day: i64,
    rx: mpsc::Receiver<PauseMsg>,
}

enum PauseMsg {
    Test(usize, crate::guard::PauseTest),
    Done(crate::guard::PauseVerdict),
}

/// The real world of a pause test: the volume counter, SIGSTOP and SIGCONT on the row's group, the paused marker.
struct RealPause {
    id: String,
    pid: i32,
    start_us: u64,
    /// `-pgid` when the row leads its group, else every pid of its tree.
    targets: Vec<i32>,
    marker: std::path::PathBuf,
    /// The program that prints the storage drivers (`ioreg`, or the test hook), read on this thread, not the worker's.
    ioreg: std::path::PathBuf,
}

impl crate::guard::PauseEnv for RealPause {
    fn volume(&mut self) -> Option<u64> {
        crate::slow::read_volume(&self.ioreg)
    }
    fn now_s(&mut self) -> f64 {
        sys::mono_ms() / 1000.0
    }
    fn sleep_s(&mut self, secs: f64) {
        std::thread::sleep(Duration::from_secs_f64(secs.max(0.0)));
    }
    fn persist(&mut self, on: bool) -> bool {
        if on {
            let doc = crate::guard::paused_to_json(&self.id, self.pid, self.start_us, &self.targets);
            write_atomic(&self.marker, json::to_string(&doc).as_bytes()).is_ok()
        } else {
            std::fs::remove_file(&self.marker).is_ok()
        }
    }
    fn freeze(&mut self) -> bool {
        // The same process as when the test began (a pid can be reused after the row restarted).
        if sys::start_time_us(self.pid) != Some(self.start_us) {
            return false;
        }
        self.targets.iter().filter(|t| sys::send_signal(**t, sys::SIGSTOP).is_ok()).count() > 0
    }
    fn thaw(&mut self) {
        for t in &self.targets {
            let _ = sys::send_signal(*t, sys::SIGCONT);
        }
    }
}

/// At supervisor start: a row left frozen by a pause test (the supervisor died, or was stopped, in the 10 s) gets
/// SIGCONT. Only when its pid still has the start time in the marker. Returns the row, if any.
fn thaw_paused(ctx: &Ctx) -> Option<String> {
    let marker = ctx.sup().join("guard-paused.json");
    let doc = json::parse(&std::fs::read_to_string(&marker).ok()?).ok();
    let _ = std::fs::remove_file(&marker);
    let (id, pid, start, targets) = crate::guard::paused_from_json(&doc?)?;
    if sys::start_time_us(pid) != Some(start) {
        return None;
    }
    for t in &targets {
        let _ = sys::send_signal(*t, sys::SIGCONT);
    }
    Some(id)
}

impl Daemon {
    /// A daemon with no row yet (`install_rows` takes them in). The settings come from the environment and the last run's files.
    fn new(ctx: &Ctx, keeper: Box<dyn Keeper>, (reg_text, reg): (String, Registry), persist: Persist, boot_at: f64) -> Daemon {
        let now = sys::now_ms();
        Daemon {
            keeper,
            reg,
            reg_text,
            unwritten: None,
            dep_probes: BTreeMap::new(),
            kids: BTreeMap::new(),
            persist,
            persist_err: None,
            started_at: now,
            boot: state::Boot { at: boot_at, session: sys::boot_session() },
            gate_ms: env_f("BOLD_GATE_MS").unwrap_or(plan::GATE_AFTER_MS),
            tick_ms: env_f("BOLD_TICK_MS").unwrap_or(2000.0),
            health_ms: env_f("BOLD_HEALTH_MS").unwrap_or(30_000.0),
            last_tick: Cadence::due_at_once(),
            last_guard: Cadence::from(sys::mono_ms()),
            guard_ms: env_f("BOLD_GUARD_MS").unwrap_or_else(|| env_f("BOLD_HEALTH_MS").unwrap_or(30_000.0).min(GUARD_MS)),
            launchd: (0.0, HashSet::new()),
            exit_at: None,
            exe_cache: RefCell::new(BTreeMap::new()),
            guard: std::fs::read_to_string(ctx.sup().join("guard.json")).ok().and_then(|t| json::parse(&t).ok()).map(|v| crate::guard::State::load(&v, (sys::now_ms() * 1000.0) as u64)).unwrap_or_default(),
            events: {
                let boot = sys::boot_session().unwrap_or_else(|| "unknown-boot".into());
                bold_proto::writer::Writer::open(&ctx.state.join("events").join("sup"), bold_proto::Src::Sup, &boot, std::process::id())
                    .map_err(|e| log(&format!("events/sup: {e}; guard events go to this log only")))
                    .ok()
            },
            default_cap_mb: sys::sysctl_int("hw.memsize").map_or(DEFAULT_RSS_CAP_MB, |b| b as f64 * DEFAULT_RSS_CAP_SHARE / 1_048_576.0),
            shed_min_bytes: env_f("BOLD_GUARD_SHED_MIN_MB").filter(|x| *x >= 0.0).map_or_else(|| crate::guard::shed_min(sys::sysctl_int("hw.memsize").map(|b| b as u64)), |mb| (mb * 1_048_576.0) as u64),
            guard_scale: env_f("BOLD_GUARD_SCALE").filter(|x| *x > 0.0 && *x <= 1.0).unwrap_or(1.0),
            mem_limits: {
                let d = crate::guard::MemLimits::default();
                crate::guard::MemLimits {
                    warn_pct: env_f("BOLD_GUARD_AVAIL_WARN").map_or(d.warn_pct, |x| x as i64),
                    warn_ticks: env_f("BOLD_GUARD_AVAIL_TICKS").map_or(d.warn_ticks, |x| x.max(1.0) as u32),
                    crit_pct: env_f("BOLD_GUARD_AVAIL_CRIT").map_or(d.crit_pct, |x| x as i64),
                    restore_pct: env_f("BOLD_GUARD_AVAIL_RESTORE").map_or(d.restore_pct, |x| x as i64),
                }
            },
            avail_file: std::env::var_os("BOLD_TEST_GUARD_AVAIL_FILE").map(std::path::PathBuf::from),
            ballast: crate::ballast::Ballast::new(&ctx.sup(), env_f("BOLD_BALLAST_MB").map_or(crate::ballast::DEFAULT_MB, |x| x.max(0.0) as u64), std::env::var_os("BOLD_TEST_GUARD_FREE_FILE").map(std::path::PathBuf::from)),
            pc_ballast: crate::pcballast::PcBallast::new(
                &ctx.sup(),
                crate::pcballast::size_mb(env_f("BOLD_PC_BALLAST_MB").map(|x| x.max(0.0) as u64).or_else(|| crate::pcballast::preset_mb(ctx.registry_json.as_deref())), sys::sysctl_int("hw.memsize").and_then(|b| u64::try_from(b).ok()), sys::sysctl_int("vm.swap_enabled")),
                crate::pcballast::program(std::env::current_exe().unwrap_or_else(|_| "/Library/BoldOS/bin/bold-sup".into())),
            ),
            pause: None,
            retiring: RetireBook::default(),
            slow: crate::slow::Slow::new(
                std::env::var_os("BOLD_TEST_IOREG").map_or_else(|| "/usr/sbin/ioreg".into(), std::path::PathBuf::from),
                std::env::var_os("BOLD_TEST_TASKPOLICY").map_or_else(|| crate::guard::TASKPOLICY.into(), std::path::PathBuf::from),
            ),
            wear: crate::wear::load(&ctx.sup().join("disks.json")),
            wear_worker: crate::slow::WearWorker::new(
                std::env::var_os("BOLD_TEST_IOREG").map_or_else(|| "/usr/sbin/ioreg".into(), std::path::PathBuf::from),
                std::env::var_os("BOLD_TEST_DISKUTIL").map_or_else(|| "/usr/sbin/diskutil".into(), std::path::PathBuf::from),
                crate::wear::find_smartctl(),
            ),
            last_wear: Cadence::due_at_once(),
            wear_boot: crate::wear::Boot {
                // No session id (not macOS): the boot time stands in for it.
                id: sys::boot_session().unwrap_or_else(|| format!("t{}", sys::boot_time_ms().unwrap_or(boot_at) as i64)),
                at_ms: sys::boot_time_ms().unwrap_or(boot_at),
            },
            smartctl: crate::wear::find_smartctl(),
            ctx: ctx.clone(),
        }
    }

    fn loaded_fresh(&mut self) -> HashSet<String> {
        self.launchd = (sys::now_ms(), launchd_loaded());
        self.launchd.1.clone()
    }

    fn loaded(&mut self) -> HashSet<String> {
        let now = sys::now_ms();
        if now - self.launchd.0 > 30_000.0 {
            self.launchd = (now, launchd_loaded());
        }
        self.launchd.1.clone()
    }

    fn facts_view(&self, id: &str) -> Option<Value> {
        let k = self.kids.get(id)?;
        let bo = Bo::read(&self.ctx, id);
        let st = self.keeper.status(id);
        let f = Facts { row: &k.row, s6: st, bo: &bo, user_stopped: self.persist.stop_of(id).is_some(), wait: k.wait.as_ref(), now: sys::now_ms() };
        let mut v = child_view(&f, k.adopted, k.next_at);
        let exe = st.filter(super::s6::SvStatus::up).and_then(|st| self.exe_for(id, st.pid));
        v.set("exe", exe.map_or(Value::Null, |p| s(&p)));
        // The digests of the run and the profile this pid started from (`bold run` records them with the pid and its
        // start time): a reload keeps a running process, so the registry's run and the running one can differ until a
        // restart, and a profile can change on disk under a running process.
        let started = st.filter(super::s6::SvStatus::up).and_then(|st| state::started_record(&self.ctx, id, st.pid));
        v.set("runDigest", started.as_ref().map_or(Value::Null, |r| s(&r.run)));
        v.set("profileDigest", started.as_ref().and_then(|r| r.profile.as_deref()).map_or(Value::Null, s));
        v.set("drained", Bool(self.persist.stop_of(id) == Some(StopBy::Drain)));
        Some(v)
    }

    /// `sys::exe_path`, cached per row on (pid, comm): `bold run` execs in place, so the pid keeps its
    /// number while its image changes, and the comm changes with the image.
    fn exe_for(&self, id: &str, pid: i32) -> Option<String> {
        let comm = sys::comm_of(pid).unwrap_or_default();
        let mut c = self.exe_cache.borrow_mut();
        if let Some((p, cm, path)) = c.get(id) {
            if *p == pid && *cm == comm {
                return path.clone();
            }
        }
        let path = sys::exe_path(pid);
        c.insert(id.into(), (pid, comm, path.clone()));
        path
    }

    fn status_doc(&self) -> Value {
        let (a, sp, re) = self.keeper.counts();
        let ids = |v: Vec<String>| Arr(v.iter().map(|x| s(x)).collect());
        obj(vec![
            ("ok", Bool(true)),
            ("daemon", obj(vec![
                ("pid", n(std::process::id())),
                ("tree", s(&self.ctx.tree)),
                ("impl", s("rust")),
                ("startedAt", n(self.started_at)),
                ("at", n(sys::now_ms())),
                ("registry", s(&self.ctx.registry_path().to_string_lossy())),
                ("state", s(&self.ctx.state.to_string_lossy())),
                ("keepers", obj(vec![("backend", s(self.keeper.backend())), ("adopted", ids(a)), ("spawned", ids(sp)), ("respawned", ids(re))])),
                ("drained", Bool(self.persist.drained_at().is_some())),
                ("drainedAt", opt_n(self.persist.drained_at())),
                ("persistError", self.persist_err.as_deref().map_or(Value::Null, s)),
                ("notInstalled", self.unwritten.as_deref().map_or(Value::Null, s)),
            ])),
            ("children", Arr(self.kids.keys().filter_map(|id| self.facts_view(id)).collect())),
            ("guard", self.guard_view()),
        ])
    }

    /// The disk wear monitor's tick (wear.rs): take the finished reads, queue the next ones every `SAMPLE_MS`, and
    /// write the ledger when due. Only spawns on its own worker thread; nothing here waits.
    fn wear_tick(&mut self, now: f64) {
        let mut fresh = false;
        if let Some(samples) = self.wear_worker.take_disks() {
            // Read again: the boot time moves when the wall clock is stepped, and `now` is on the new clock.
            if let Some(t) = sys::boot_time_ms() {
                self.wear_boot.at_ms = t;
            }
            self.wear.sample(now, &self.wear_boot, &samples);
            fresh = true;
        }
        for h in self.wear_worker.take_health() {
            let Some(b) = self.wear.disks.iter_mut().find(|b| b.id == h.id) else { continue };
            match h.health {
                Some(x) => b.set_health(x),
                // A failed read keeps the last good one (with its own time) and says why.
                None => b.smart_note = h.note,
            }
            if h.timed_out {
                b.smart_until = now + crate::wear::SMART_BACKOFF_MS;
            }
            self.wear.dirty = true;
            fresh = true;
        }
        if self.last_wear.fire(sys::mono_ms(), crate::wear::SAMPLE_MS) {
            self.wear_worker.sample();
            for b in &mut self.wear.disks {
                let attached = now - b.seen_ms < 3.0 * crate::wear::SAMPLE_MS;
                let due = now >= b.smart_until && now - b.smart_at >= crate::wear::SMART_EVERY_MS;
                if attached && due && self.wear_worker.health(&b.id, &b.bsd) {
                    b.smart_at = now;
                }
            }
        }
        if self.wear.save_due(now) {
            let path = self.ctx.sup().join("disks.json");
            let had = self.wear.skip_why.clone();
            let free = sys::free_bytes(&self.ctx.sup());
            if crate::wear::save(&mut self.wear, &path, free, now) != crate::wear::Saved::Written && had.is_none() {
                log(&format!("disks.json not written: {} (skipped, tried again in 5 min)", self.wear.skip_why.as_deref().unwrap_or("?")));
            }
        }
        // The view helperd shows (`status.data.disks`, the `disk/wear.*` lines): its own file, written once per sample,
        // not in status.json, which is rewritten every tick (a 2 KB disk section there is ~86 MB a day per disk).
        if fresh {
            let free = sys::free_bytes(&self.ctx.sup());
            if free.is_none_or(|f| f >= crate::wear::LEDGER_FLOOR) {
                let v = crate::wear::view(&self.wear, now, &self.wear_boot, self.smartctl.as_deref());
                let _ = write_atomic(&self.ctx.sup().join(crate::wear::VIEW_FILE), json::to_string(&v).as_bytes());
            }
        }
    }

    fn save_status(&self) {
        let _ = write_atomic(&self.ctx.sup().join("status.json"), json::to_pretty(&self.status_doc()).as_bytes());
    }

    /// Write `state.json` ("stopped by request", the drain, the timers' last runs). A failure is kept in `persist_err`
    /// (logged and evented once, shown in `status`, tried again each tick) instead of being dropped: a stop by request
    /// that is not on disk comes back at the next supervisor start (round-2 #13, 2026-12-14). Returns the error.
    ///
    /// The save is critical (`ballast::Ballast::critical`): on ENOSPC it spends one 8 MB piece of the ballast and tries
    /// again at once, at most twice (choke run 5, 2026-12-14: the band's release had been taken by other writers).
    fn save_persist(&mut self) -> Option<String> {
        let (r, spent) = self.ballast.critical(|| self.persist.write(&self.ctx));
        for c in spent {
            self.ballast_event(&c, Some("state.json"));
        }
        match r {
            Ok(()) => {
                state::clear_stop_log(&self.ctx);
                if let Some(old) = self.persist_err.take() {
                    log(&format!("state.json saved again (it had failed: {old})"));
                    self.event("sup.persist.saved", bold_proto::Sev::Info, "state.json saved again", obj(vec![("was", s(&old))]));
                }
                None
            }
            Err(e) => {
                let why = e.to_string();
                if self.persist_err.is_none() {
                    log(&format!("state.json NOT saved: {why}; a stop by request is not on disk yet (tried again each tick)"));
                    self.event("sup.persist.failed", bold_proto::Sev::Error, &format!("state.json not saved: {why}"), obj(vec![("error", s(&why)), ("stopped", Arr(self.persist.stopped_ids().map(s).collect()))]));
                }
                self.persist_err = Some(why.clone());
                Some(why)
            }
        }
    }

    /// Why the row is kept down; None: it may run. `bo` is the row's backoff record as the caller knows it (on a full
    /// disk the record of a cleared hold may not be saved).
    fn down_by(&self, id: &str, bo: &Bo) -> Option<DownBy> {
        DownBy::first(self.persist.stop_of(id), self.guard.book.rows.get(id).is_some_and(|r| r.stopped), self.guard.is_shed(id), bo)
    }

    /// The one way back for a row that a guard, a hold or the cap took down. The caller has cleared its own reason (`why`);
    /// a reason that is left keeps the row down, and the end of that one brings it back (review round 4, Astra #14,
    /// 2026-12-14: an owner-stopped row came back when its memory hold cleared). A server is wanted up. A timer goes back
    /// on its schedule: `up` would make s6 start it again after each exit. True when the row is back.
    fn resume(&mut self, id: &str, bo: &Bo, why: &str) -> bool {
        let Some(timer) = self.kids.get(id).map(|k| k.row.is_timer()) else { return false };
        if let Some(by) = self.down_by(id, bo).filter(|by| !timer || by.ends_slots()) {
            log(&format!("{id}: {why}; it stays down ({})", by.name()));
            return false;
        }
        if timer {
            log(&format!("{id}: {why}; back on its schedule"));
            self.arm(id, true);
        } else {
            log(&format!("{id}: {why}; starting it again"));
            let _ = self.keeper.up(id);
        }
        true
    }

    /// Set a timer's next slot; none while something keeps the row down (`resume`, `start` or `undrain` arms it again).
    fn arm(&mut self, id: &str, first: bool) {
        let now = sys::now_ms();
        let last = self.persist.last_runs.get(id).copied();
        let bo = Bo::read(&self.ctx, id);
        let down = self.down_by(id, &bo).is_some_and(DownBy::ends_slots);
        let Some(k) = self.kids.get_mut(id) else { return };
        if !k.row.is_timer() || down {
            k.next_at = None;
            return;
        }
        let next = if first {
            let (at, why) = schedule::first_fire(&k.row, now, last);
            if why == "catch-up" {
                log(&format!("{id}: missed a calendar slot while down; catching up now"));
            }
            at
        } else {
            k.row.schedule.as_ref().and_then(|s| schedule::next_fire(s, now, id))
        };
        k.next_at = crate::backoff::timer_next(&k.row, bo.policy == Policy::Failed, bo.last_exit.as_ref().map(|e| (e.code, e.at)), next, now);
    }

    /// The registry copy that `bold run` and `bold finish` read, written only when it differs. A critical save, as
    /// `state.json` is: a reload must work on a full disk, or no app can be removed to get room.
    fn save_registry(&mut self) -> Result<(), String> {
        let path = self.ctx.registry_path();
        let (r, spent) = self.ballast.critical(|| write_if_changed(&path, &self.reg_text, 0o600));
        for c in spent {
            self.ballast_event(&c, Some("registry.json"));
        }
        r.map(|_| ()).map_err(|e| format!("registry.json: {e}"))
    }

    /// Write the registry copy and each row's service dir, and take in the rows that are not kept yet. What fails
    /// stays in `unwritten`, and each tick tries it again.
    fn install_rows(&mut self) {
        let mut failed: Vec<String> = self.save_registry().err().into_iter().collect();
        let copied = failed.is_empty();
        for r in self.reg.mine(&self.ctx.tree) {
            let id = r.id.clone();
            // `bold run` reads the copy: a row that only the document has would end `failed`, and a changed row would run its
            // old command until something else restarts it. A changed service that runs is taken in as it is: if it ends by
            // itself while the copy is old, s6 starts the old command again.
            let runs_as_written = || match crate::run::load_row(&self.ctx, &id) {
                Ok(old) => old.same_process(&r) || self.keeper.status(&id).is_some_and(|s| s.up()),
                Err(_) => false,
            };
            let ready = copied || self.kids.contains_key(&id) || runs_as_written();
            let done = match self.kids.get_mut(&id) {
                None if !ready => Err("not started before registry.json is written".into()),
                None => self.manage(r, true),
                Some(k) => {
                    let to_timer = r.is_timer() && !k.row.is_timer();
                    let moved = k.row.schedule != r.schedule || k.row.is_timer() != r.is_timer();
                    let done = svcdir::write_row(&self.ctx, &r, false).map(|_| ()).map_err(|e| format!("service dir: {e}"));
                    k.row = r;
                    if to_timer {
                        self.end_server_of_timer(&id);
                    }
                    if moved {
                        self.arm(&id, false);
                    }
                    done
                }
            };
            if let Err(e) = done {
                failed.push(format!("{id}: {e}"));
            }
        }
        let failed = (!failed.is_empty()).then(|| failed.join("; "));
        if failed != self.unwritten {
            log(&failed.as_ref().map_or_else(|| "the registry copy is written and every row is installed now".to_string(), |e| format!("NOT installed: {e} (tried again each tick)")));
        }
        self.unwritten = failed;
    }

    /// The row is a timer now, and s6 still wants its server up: it would start the job again after each exit, outside
    /// its slots.
    fn end_server_of_timer(&self, id: &str) {
        if let Err(e) = self.ask_down(id, "restart") {
            log(&format!("{id}: it is a timer now, and the stop of its server was not sent: {e}"));
        }
    }

    /// Install a row: write its service dir, make sure a keeper runs on it, arm a timer.
    fn manage(&mut self, row: Row, cold: bool) -> Result<(), String> {
        let id = row.id.clone();
        svcdir::write_row(&self.ctx, &row, cold).map_err(|e| format!("service dir: {e}"))?;
        let up_before = s6::svok(&self.ctx.svc_dir(&id)) && self.keeper.status(&id).is_some_and(|s| s.up());
        match self.keeper.keep(&id, true) {
            Ok(Kept::Adopted) => {
                log(&format!("{id}: adopted the live s6-supervise{}", if up_before { " (service running)" } else { "" }));
                // The row was a server when that supervisor started. A timer's own run is never wanted up.
                if row.is_timer() && self.keeper.status(&id).is_some_and(|s| s.want_up) {
                    self.end_server_of_timer(&id);
                }
            }
            Ok(Kept::Spawned) => log(&format!("{id}: spawned s6-supervise + logger")),
            Ok(Kept::PairRestarted(why)) => log(&format!("{id}: restarted its supervisor pair ({why})")),
            // No pair at all: the caller tries the row again. A pair with a supervisor missing is the keeper's (`tick`).
            Err(e) if !self.keeper.is_kept(&id) => return Err(format!("keeper: {e}")),
            Err(e) => log(&format!("{id}: keeper: {e}")),
        }
        // A row a reload adds while a drain is in force joins the drain: the box is drained, not half drained.
        if self.persist.drained_at().is_some() && self.persist.stop_of(&id).is_none() {
            self.persist.drain(std::slice::from_ref(&id), sys::now_ms(), &self.boot);
            self.save_persist();
            log(&format!("{id}: added while drained; held stopped until `bold-sup start {id}`, `bold-sup undrain` or a reboot"));
        }
        self.kids.insert(id.clone(), Kid { row, next_at: None, wait: None, adopted: up_before, health: Health::new() });
        self.arm(&id, true);
        Ok(())
    }

    /// A row left the registry: stop it like `stop` does (intent, SIGTERM, grace, SIGKILL; `bold finish`
    /// ends the whole process group), make sure its group is empty, write a `row.remove` event, drop its
    /// `.pid`/`.intent`/`.bo` records, then move its service dir aside.
    ///
    /// Review round 4 (Astra #24, 2026-12-14): every row of one reload is released at once with ONE shared wait of
    /// `RETIRE_WAIT_MS`, and a row whose supervisor is still there at the end is NOT forgotten: it stays kept (its
    /// supervisor, its `down` marker, its service dir) in `retiring`, and `retry_retiring` tries again each tick
    /// without waiting. Only a row whose supervisor left goes on to `finish_retire`. Before, each row blocked the
    /// request loop for up to 15 s (+5 s for its logger), and a failed release was logged and then forgotten:
    /// stopped in the records, its process records dropped, its service dir moved aside under a live supervisor.
    fn retire_rows(&mut self, gone: &[String]) {
        let now = sys::now_ms();
        let mut tried = Vec::new();
        for id in gone {
            // A removed row leaves the shed list: a later restore must not try to start a row that no longer exists.
            self.guard.shed.retain(|x| &x.id != id);
            let main = self.keeper.status(id).map_or(0, |s| s.pid);
            let members = if main > 1 { crate::finish::group_members(main) } else { 0 };
            let grace = self.kids.get(id).map_or(crate::registry::DEFAULT_STOP_GRACE_S, |k| k.row.grace_s());
            state::write_intent(&self.ctx, id, "stop", now);
            // The down marker first: if this supervisor outlives the wait and is ever respawned, the service stays down.
            let _ = self.keeper.down(id);
            let r = Retiring { main, main_start: (main > 1).then(|| sys::start_time_us(main)).flatten(), members, grace_ms: ((grace * 1000.0) as u64).min(7000), since: now, error: String::new(), tries: 0 };
            tried.push((id.clone(), r));
            // No longer a row: no health check, restart, timer or guard action on it from here on.
            self.kids.remove(id);
        }
        let failed = self.keeper.release_all(gone, RETIRE_WAIT_MS, true);
        self.settle_retiring(tried, &failed);
    }

    /// Each tick: send the retiring rows' supervisors their exit again and look once, with no wait.
    fn retry_retiring(&mut self) {
        if self.retiring.rows.is_empty() {
            return;
        }
        let ids: Vec<String> = self.retiring.rows.keys().cloned().collect();
        let failed = self.keeper.release_all(&ids, 0, true);
        let tried = ids.iter().filter_map(|id| Some((id.clone(), self.retiring.rows.get(id)?.clone()))).collect();
        self.settle_retiring(tried, &failed);
    }

    fn settle_retiring(&mut self, tried: Vec<(String, Retiring)>, failed: &[(String, String)]) {
        let (done, newly) = self.retiring.settle(tried, failed);
        for id in newly {
            let Some(r) = self.retiring.rows.get(&id) else { continue };
            log(&format!("{id}: removed from the registry, but its supervisor did not exit ({}); kept, and tried again each tick", r.error));
            self.event("row.remove", bold_proto::Sev::Warn, &format!("{id}: removed from the registry; its supervisor has not exited yet"), obj(vec![("row", s(&id)), ("pgid", n(f64::from(r.main))), ("result", s("pending")), ("error", s(&r.error))]));
        }
        for (id, r) in done {
            self.finish_retire(&id, &r);
        }
    }

    /// The rest of a retirement, once the row's supervisor is gone.
    fn finish_retire(&mut self, gone: &str, r: &Retiring) {
        let main = r.main;
        // ./finish already reaped the group; this is the second line (a finish that was killed or did not run). After a
        // delayed retirement, only while the leader is still the process we recorded: a pid can be reused.
        let same = r.tries == 0 || (main > 1 && r.main_start.is_some() && sys::start_time_us(main) == r.main_start);
        let late = if main > 1 && same { crate::finish::reap_group(&self.ctx, gone, main, r.grace_ms) } else { None };
        if let Some(l) = &late {
            log(&format!("{gone}: after release: {l}"));
        }
        if r.tries > 0 {
            log(&format!("{gone}: its supervisor exited after {} tries; the removal is complete", r.tries));
        }
        self.event("row.remove", bold_proto::Sev::Info, &format!("{gone}: removed from the registry; stopped"), obj(vec![("row", s(gone)), ("pgid", n(f64::from(main))), ("members", n(r.members as f64)), ("reaped_after_release", Bool(late.is_some()))]));
        for ext in ["pid", "intent", "bo"] {
            let _ = std::fs::remove_file(self.ctx.file(gone, ext));
        }
        // A removed row forgets "stopped by request": on the test Mac the stress rows were stopped, removed, and added
        // again under the same id, and state.json kept every one of them down (down file, "not started yet") with
        // no event, so later runs measured a row that never ran.
        if self.persist.forget(gone) {
            self.save_persist();
        }
        svcdir::retire_dir(&self.ctx, gone);
    }

    fn reload(&mut self) -> Value {
        let refused = |e: String| obj(vec![("ok", Bool(false)), ("error", s(&e))]);
        let (text, reg) = match read_source(&self.ctx) {
            Ok(x) => x,
            Err(e) => {
                log(&format!("reload refused, the registry was not read: {e}; the rows stay as they are"));
                return refused(e);
            }
        };
        // The copy before anything acts on the document: a restart that follows a reload runs what the copy says.
        let old = std::mem::replace(&mut self.reg_text, text);
        if let Err(e) = self.save_registry() {
            self.reg_text = old;
            return refused(e);
        }
        self.reg = reg;
        let _ = self.loaded_fresh(); // a reload follows a migration step; do not act on a stale launchd list
        let ids: Vec<String> = self.reg.mine(&self.ctx.tree).into_iter().map(|r| r.id).collect();
        // A retiring row that is a row again is kept as a row (`manage` below adopts its supervisor).
        self.retiring.rows.retain(|id, _| !ids.contains(id));
        // One release for every removed row, with one bounded wait (review round 4, Astra #24, 2026-12-14). A row
        // already retiring is left to `retry_retiring`.
        let gone: Vec<String> = svcdir::stale_dirs(&self.ctx, &ids).into_iter().filter(|g| !self.retiring.rows.contains_key(g)).collect();
        for g in &gone {
            log(&format!("{g}: no longer a sup row of {}; stopping it and its supervisors", self.ctx.tree));
        }
        if !gone.is_empty() {
            self.retire_rows(&gone);
        }
        // Also forget "stopped by request" for any id that is no longer a row (a box that already carries stale entries).
        if self.persist.keep_only(&ids) {
            self.save_persist();
        }
        self.install_rows();
        self.launchd.0 = 0.0;
        self.plan_servers();
        obj(vec![("ok", Bool(true)), ("children", Arr(self.kids.keys().map(|x| s(x)).collect()))])
    }

    /// The `after` deps that are not ready: a child of ours by `is_ready`, any other row by its probe, which gets `wait`
    /// for its answer here. A row of this tree that is not taken in yet (`install_rows`, a full disk)
    /// is ready only when its service runs from before and is ready.
    fn deps_blocked(&mut self, after: &[String], wait: Duration) -> Deps {
        let mut deps = Deps::default();
        for d in after {
            let ready = match self.kids.get(d) {
                Some(k) => Some(self.keeper.status(d).is_some_and(|st| is_ready(&k.row, &st, &Bo::read(&self.ctx, d), sys::now_ms()))),
                None => match self.reg.mine(&self.ctx.tree).into_iter().find(|r| r.id == *d) {
                    Some(r) => Some(self.keeper.status(d).is_some_and(|st| is_ready(&r, &st, &Bo::read(&self.ctx, d), sys::now_ms()))),
                    None => match self.reg.get(d).and_then(|r| r.ready.clone()) {
                        Some(probe) => self.outside_ready(d, probe, wait),
                        None => Some(true),
                    },
                },
            };
            match ready {
                Some(true) => {}
                Some(false) => deps.not_ready.push(d.clone()),
                None => deps.asked.push(d.clone()),
            }
        }
        deps
    }

    /// Is a row that this tree does not run ready? Its probe runs on its own thread, so one that hangs holds this loop
    /// for `wait` at most. None: no answer yet; the next call reads it.
    fn outside_ready(&mut self, id: &str, probe: Ready, wait: Duration) -> Option<bool> {
        let fresh = |at: f64| sys::mono_ms() - at < DEP_ANSWER_MS;
        let asked = match self.dep_probes.remove(id) {
            Some(DepProbe::Ready(at)) if fresh(at) => {
                self.dep_probes.insert(id.into(), DepProbe::Ready(at));
                return Some(true);
            }
            Some(DepProbe::Asked(rx)) => match rx.try_recv() {
                Ok((ok, at)) if fresh(at) => return self.dep_answer(id, ok, at),
                Err(mpsc::TryRecvError::Empty) => Some(rx),
                Ok(_) | Err(mpsc::TryRecvError::Disconnected) => None,
            },
            Some(DepProbe::Ready(_)) | None => None,
        };
        let rx = match asked {
            Some(rx) => rx,
            None => {
                let (tx, rx) = mpsc::channel();
                let root = self.ctx.root.clone();
                let run = move || {
                    let ok = probe::ready(&probe, &root, DEP_PROBE_LIMIT);
                    let _ = tx.send((ok, sys::mono_ms()));
                };
                if let Err(e) = std::thread::Builder::new().name("dep-probe".into()).spawn(run) {
                    log(&format!("{id}: its ready probe did not start ({e})"));
                    return Some(false);
                }
                rx
            }
        };
        match rx.recv_timeout(wait) {
            Ok((ok, at)) => self.dep_answer(id, ok, at),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.dep_probes.insert(id.into(), DepProbe::Asked(rx));
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(false),
        }
    }

    /// Keep a "ready" for `DEP_ANSWER_MS`, so that a timer after two slow rows sees both; a "not ready" is asked again.
    fn dep_answer(&mut self, id: &str, ok: bool, at: f64) -> Option<bool> {
        if ok {
            self.dep_probes.insert(id.into(), DepProbe::Ready(at));
        }
        Some(ok)
    }

    fn plan_servers(&mut self) {
        let now = sys::now_ms();
        let pending: Vec<Row> = self
            .kids
            .values()
            .filter(|k| k.row.is_server() && !k.row.on_demand())
            .filter(|k| self.keeper.is_kept(&k.row.id) && s6::svok(&self.ctx.svc_dir(&k.row.id)))
            .filter(|k| self.down_by(&k.row.id, &Bo::read(&self.ctx, &k.row.id)).is_none())
            .filter(|k| self.keeper.status(&k.row.id).is_some_and(|st| !st.up() && !st.want_up))
            .map(|k| k.row.clone())
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut ready = HashSet::new();
        for d in pending.iter().flat_map(|r| r.after.clone()).collect::<HashSet<_>>() {
            let deps = self.deps_blocked(std::slice::from_ref(&d), DEP_PROBE_WAIT);
            if deps.not_ready.is_empty() && deps.asked.is_empty() {
                ready.insert(d);
            }
        }
        let running = HashSet::new();
        let load1 = env_f("BOLD_TEST_LOAD1").unwrap_or_else(sys::load1);
        let f = plan::Facts { now, boot_at: self.boot.at, load1, ncpu: sys::ncpu(), gate_after_ms: self.gate_ms, ready: &ready, running: &running };
        let p = plan::plan_boot(&pending, &f);
        let loaded = self.loaded();
        for (id, why) in p.waiting {
            if let Some(k) = self.kids.get_mut(&id) {
                k.note_wait(Wait::Waiting(why));
            }
        }
        for id in p.start {
            let Some(k) = self.kids.get_mut(&id) else { continue };
            if let Some(c) = launchd_conflict(&k.row, &loaded) {
                k.note_wait(Wait::Blocked(c));
                continue;
            }
            k.wait = None;
            match self.keeper.up(&id) {
                Ok(()) => log(&format!("{id}: start (boot plan; gate {})", p.gate.as_ref().map_or("", |g| g.why.as_str()))),
                Err(e) => log(&format!("{id}: start failed: {e}")),
            }
        }
    }

    /// A slot was skipped. A catchUp timer that still misses a calendar slot tries again at the next tick, not at its next
    /// slot. Logs why, and only once while it tries again.
    fn skip_slot(&mut self, id: &str, why: &str, wait: Wait) {
        let (now, last) = (sys::now_ms(), self.persist.last_runs.get(id).copied());
        let Some(k) = self.kids.get_mut(id) else { return };
        let again = k.next_at.is_some() && k.row.schedule.as_ref().is_some_and(|s| schedule::missed_slot(s, last, now, id));
        if again {
            k.next_at = Some(now + self.tick_ms);
        }
        if !again || k.wait.as_ref() != Some(&wait) {
            log(&format!("{id}: {why}{}", if again { " (a missed slot: tried again each tick)" } else { "" }));
        }
        k.wait = Some(wait);
    }

    fn fire(&mut self, id: &str, manual: bool) -> Result<(), String> {
        if !manual {
            let now = sys::now_ms();
            self.arm(id, false);
            let bo = Bo::read(&self.ctx, id);
            // A timer that gave up runs in the first slot after its pause (`arm` has set that slot).
            let last = bo.last_exit.as_ref().map(|e| (e.code, e.at));
            let paused = |row: &Row| !crate::backoff::timer_next(row, true, last, Some(now), now).is_some_and(|t| t <= now);
            let waits = self.kids.get(id).is_some_and(|k| paused(&k.row));
            if let Some(by) = self.down_by(id, &bo).filter(|by| by.ends_slots() || waits) {
                log(&format!("{id}: slot skipped, the row is {}", by.name()));
                return Err(by.name().into());
            }
        }
        if self.keeper.status(id).is_some_and(|s| s.up()) {
            log(&format!("{id}: slot skipped, the previous run is still running"));
            return Err("the previous run is still running".into());
        }
        let after = self.kids.get(id).map(|k| k.row.after.clone()).unwrap_or_default();
        // A run by request has one answer to give, so it waits for the probe; a slot asks again in the next pass.
        let deps = self.deps_blocked(&after, if manual { DEP_PROBE_LIMIT + Duration::from_millis(500) } else { DEP_PROBE_WAIT });
        let loaded = self.loaded();
        let k = self.kids.get_mut(id).ok_or("no such child")?;
        if !manual && deps.not_ready.is_empty() && !deps.asked.is_empty() {
            k.next_at = Some(sys::now_ms());
            return Err(format!("the ready probe of {} has not answered yet", deps.asked.join(", ")));
        }
        let blocked = [deps.not_ready, deps.asked].concat();
        if !blocked.is_empty() {
            let why = format!("run skipped: after {} not ready", blocked.join(", "));
            self.skip_slot(id, &why, Wait::Waiting(why.clone()));
            return Err(why);
        }
        if let Some(c) = launchd_conflict(&k.row, &loaded) {
            self.skip_slot(id, &format!("blocked — {c}"), Wait::Blocked(c.clone()));
            return Err(c);
        }
        k.wait = None;
        if let Err(e) = self.keeper.once(id) {
            let why = format!("the run was not started: {e}");
            self.skip_slot(id, &why, Wait::Waiting(why.clone()));
            return Err(why);
        }
        self.persist.last_runs.insert(id.into(), sys::now_ms());
        self.save_persist();
        log(&format!("{id}: run ({})", if manual { "by request" } else { "timer slot" }));
        Ok(())
    }

    fn tick(&mut self) {
        let now = sys::now_ms();
        if self.persist_err.is_some() {
            self.save_persist();
        }
        if self.unwritten.is_some() {
            self.install_rows();
        }
        self.plan_servers();
        let record = state::read_kills(&self.ctx, now);
        let mono = sys::mono_ms();
        // The guard samples on its own, shorter cadence: a child that writes and exits between two samples is
        // never counted, so the write budget needs a sample often enough to see short-lived writers.
        let guard_due = self.last_guard.fire(mono, self.guard_ms);
        let capped = if guard_due { self.guard_tick(now) } else { Vec::new() };
        let ids: Vec<String> = self.kids.keys().cloned().collect();
        // A row inside a write pause test is frozen on purpose (up to two tests plus the gap): no health verdict on it.
        let pausing = self.pause.as_ref().map(|j| j.id.clone());
        for id in ids {
            let mut bo = Bo::read(&self.ctx, &id);
            let st = self.keeper.status(&id);
            let k = self.kids.get(&id).unwrap();
            if let (Policy::Held(by), false) = (bo.policy, st.is_some_and(|s| s.up())) {
                // A lifeboat hold also waits for this supervisor's own memory guard to read normal.
                let (guard_level, why) = match by {
                    HoldBy::Lifeboat => (Some(self.guard.level), "memory pressure is normal again (a lifeboat hold)"),
                    HoldBy::Record | HoldBy::Pcontrol => (None, "the lifeboat is calm again"),
                };
                if crate::backoff::hold_clears(&record, bo.last_exit.as_ref().map(|e| e.at), guard_level, now) {
                    bo.policy = Policy::Ok;
                    bo.write(&self.ctx, &id);
                    self.resume(&id, &bo, why);
                    continue;
                }
            }
            let Some(st) = st.filter(super::s6::SvStatus::up) else { continue };
            if let Some(idle) = k.row.on_demand_idle_min {
                let last = std::fs::metadata(self.ctx.file(&id, "last-used")).and_then(|m| m.modified()).ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64() * 1000.0).max(st.stamp_unix_ms);
                // Once: a second `down` would start the stop grace again.
                if idle > 0.0 && st.want_up && now - last > idle * 60_000.0 {
                    log(&format!("{id}: idle {} min; stopping", crate::backoff::fmt_num(idle)));
                    state::write_intent(&self.ctx, &id, "idle", now);
                    let _ = self.keeper.down(&id);
                    continue;
                }
            }
            if pausing.as_deref() == Some(id.as_str()) {
                // A probe that is out now asks a frozen process.
                if let Some(p) = self.kids.get_mut(&id).and_then(|k| k.health.probing.as_mut()) {
                    p.0 = 0;
                }
                continue;
            }
            // The footprint cap runs in guard_tick, for every running row (not only servers), over the
            // row's whole process tree. A row that is being stopped is not restarted. On a full disk s6 cannot write its
            // status, so a stopped row can read up and wanted for as long: this supervisor's own reasons and the pid count.
            let gone = self.down_by(&id, &bo).is_some() || !sys::alive(st.pid);
            if gone || !k.row.is_server() || !st.want_up || capped.contains(&id) || !is_ready(&k.row, &st, &bo, now) {
                continue;
            }
            // `health` when the row has one, else its http `ready` probe (the old rule).
            if let Some(h) = k.row.health.clone().or_else(|| k.row.ready.clone().filter(|r| r.http.is_some())) {
                self.health(&id, st.pid, h, mono);
            }
        }
        self.wear_tick(now);
        self.save_status();
    }

    /// A health probe runs on its own thread; a tick only starts one (a cmd probe every `everyS`, another every
    /// `health_ms`, never two at once) or collects its answer, so a slow probe never blocks the loop. An answer for an
    /// older pid is dropped. `HEALTH_FAILS` failures in a row restart the row (counts as a failure), once for each
    /// process: a second restart would start the stop grace again, and a hung process would never get its SIGKILL.
    fn health(&mut self, id: &str, pid: i32, probe: Ready, mono: f64) {
        let Some(h) = self.kids.get_mut(id).map(|k| &mut k.health) else { return };
        if let Some((for_pid, rx)) = h.probing.as_ref() {
            let ok = match rx.try_recv() {
                Ok(ok) => ok,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => false,
            };
            let current = *for_pid == pid;
            h.probing = None;
            if !current || h.count(pid, ok) == 0 {
                return;
            }
            if h.fails <= HEALTH_FAILS {
                log(&format!("{id}: health probe failed ({} of {HEALTH_FAILS})", h.fails));
            }
            if h.fails == HEALTH_FAILS {
                log(&format!("{id}: health probe failed {HEALTH_FAILS} times in a row while up (hung?); restarting it (counts as a failure)"));
                if let Err(e) = self.keeper.restart(id) {
                    log(&format!("{id}: the restart was not sent: {e}"));
                    h.fails -= 1; // the next failure asks again
                }
            }
            return;
        }
        let (every, limit) = if probe.cmd.is_empty() { (self.health_ms, HEALTH_PROBE_LIMIT) } else { (probe.every_s * 1000.0, Duration::from_secs_f64(probe.timeout_s)) };
        if !h.last.fire(mono, every) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let root = self.ctx.root.clone();
        let run = move || {
            let _ = tx.send(probe::ready(&probe, &root, limit));
        };
        match std::thread::Builder::new().name("health".into()).spawn(run) {
            Ok(_) => h.probing = Some((pid, rx)),
            Err(e) => log(&format!("{id}: the health probe did not start ({e}); it says nothing about the row")),
        }
    }

    /// One drain step (the connection thread waits for the stop). A row that `undrain` or `start` freed after the drain
    /// began is left alone, and the drain's reply says so.
    fn drain_one(&mut self, id: &str) -> Result<bool, String> {
        if self.kids.contains_key(id) && self.persist.stop_of(id).is_none() {
            return Err("it was started again while the drain ran; not stopped".into());
        }
        self.ask_down(id, "stop")
    }

    /// Mark the row's exit as asked for (`intent`), so `bold finish` does not count it, and want the row down. Ok(true):
    /// it was running. A row with an unreadable status may be running; one with no status file never had a supervisor,
    /// so nothing runs.
    fn ask_down(&self, id: &str, intent: &str) -> Result<bool, String> {
        let running = match down_seen(self.keeper.status(id)) {
            Down::Yes => false,
            Down::Running(_) => true,
            Down::Unknown => s6::has_status(&self.ctx.svc_dir(id)),
        };
        if running {
            state::write_intent(&self.ctx, id, intent, sys::now_ms());
        }
        match self.keeper.down(id) {
            Ok(()) => Ok(running),
            Err(_) if !running => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn handle(&mut self, req: &Request) -> Reply {
        let now = sys::now_ms();
        match req.verb.as_str() {
            "status" => return Reply::Now(self.status_doc()),
            "reload" => return Reply::Now(self.reload()),
            "shutdown" => {
                log("shutdown by request: every service down, every supervisor out, then exit 0 (launchd leaves Bold down)");
                // The retiring rows too (review round 4, Astra #24): their supervisors are still there.
                let ids: Vec<String> = self.kids.keys().chain(self.retiring.rows.keys()).cloned().collect();
                for id in &ids {
                    if self.keeper.status(id).is_some_and(|s| s.up()) {
                        state::write_intent(&self.ctx, id, "stop", now);
                    }
                }
                // Every row at once, one wait for the longest stop grace (review round 3, Astra #28, 2026-12-14): before, one
                // row after another, and every result dropped, so shutdown answered ok with supervisors left.
                let grace_ms = |k: &Kid| k.row.grace_s() * 1000.0;
                let retiring = self.retiring.rows.values().map(|r| r.grace_ms as f64);
                let grace = self.kids.values().map(grace_ms).chain(retiring).fold(0.0, f64::max);
                let failed = self.keeper.release_all(&ids, stop_wait_ms(grace / 1000.0) as u64, true);
                if !failed.is_empty() {
                    // Not every supervisor left: answer what did not stop and stay up. Keep every row again (adopt the
                    // supervisors that are still there, spawn the rest), so the caller's `undrain` works on a whole tree.
                    for (id, e) in &failed {
                        log(&format!("shutdown: {id}: {e}"));
                    }
                    for id in &ids {
                        if let Err(e) = self.keeper.keep(id, true) {
                            log(&format!("{id}: keeper after a failed shutdown: {e}"));
                        }
                    }
                    let left: Vec<&str> = failed.iter().map(|(id, _)| id.as_str()).collect();
                    log(&format!("shutdown FAILED: {} did not stop; Bold stays up and keeps the tree", left.join(", ")));
                    let detail = Arr(failed.iter().map(|(id, e)| obj(vec![("id", s(id)), ("error", s(e))])).collect());
                    return Reply::Now(obj(vec![("ok", Bool(false)), ("error", s(&format!("not stopped: {}; Bold stays up", left.join(", ")))), ("notStopped", detail)]));
                }
                self.exit_at = Some((sys::now_ms() + 300.0, 0));
                return Reply::Now(obj(vec![("ok", Bool(true)), ("stopped", Arr(ids.iter().map(|x| s(x)).collect()))]));
            }
            "undrain" => {
                // The way back from a drain without a reboot: every row the drain held is free again.
                let ids = self.persist.end_drain();
                self.save_persist();
                for id in &ids {
                    self.arm(id, true); // as `resume`: a catchUp slot that passed in the drain runs once
                }
                log(&format!("undrain by request: {} row(s) free: {}", ids.len(), ids.join(", ")));
                self.plan_servers();
                return Reply::Now(obj(vec![("ok", Bool(true)), ("undrained", Arr(ids.iter().map(|x| s(x)).collect()))]));
            }
            "drain" => {
                // Like `stop` for every row (stopped by request, persisted), in reverse `after`
                // order; the connection thread runs the steps one by one. Bold stays up.
                let (order, stuck) = plan::stop_order(&self.kids.values().map(|k| &k.row).collect::<Vec<_>>());
                let steps: Vec<(String, f64)> = order.iter().map(|id| (id.clone(), self.kids[id].row.grace_s())).collect();
                for id in &order {
                    self.kids.get_mut(id).unwrap().next_at = None;
                }
                self.persist.drain(&order, now, &self.boot);
                self.save_persist();
                log(&format!("drain by request: stopping {} row(s) in reverse `after` order: {}", order.len(), order.join(", ")));
                if !stuck.is_empty() {
                    log(&format!("drain: an `after` cycle: {} (stopped first, in registry order)", stuck.join(", ")));
                }
                return Reply::Drain { steps, stuck };
            }
            _ => {}
        }
        let id = req.id.clone().unwrap_or_default();
        if !self.kids.contains_key(&id) {
            let why = crate::registry::can_act(self.reg.get(&id), &self.ctx.tree).err()
                .unwrap_or_else(|| format!("{id} is not a supervised child (a registry error, or run `bold-sup reload`)"));
            return Reply::Now(obj(vec![("ok", Bool(false)), ("error", s(&why))]));
        }
        let up = self.keeper.status(&id).filter(super::s6::SvStatus::up);
        if req.verb == "stop" {
            // The intent first, a short append with no sync (review round 3, Astra #13, 2026-12-14): a supervisor that dies
            // before its next good state.json write replays it at start (`state::replay_stop_log`).
            if let Err(e) = state::append_stop_log(&self.ctx, &id, true, now) {
                log(&format!("{id}: stops.log not written: {e}"));
            }
            self.kids.get_mut(&id).unwrap().next_at = None;
            self.persist.stop(&id);
            // Unless the row reads down: an unreadable status may hide a running row, whose exit is not a failure.
            if down_seen(self.keeper.status(&id)) != Down::Yes {
                state::write_intent(&self.ctx, &id, "stop", now);
            }
            // Act first, then save (round-2 #8 and #13, 2026-12-14): a slow or full disk must not hold the stop, and a
            // failed save is reported in the reply and retried each tick, not dropped. The intent marker stays before
            // the stop (`bold finish` reads it); it is a small write with no sync.
            let sent = self.keeper.down(&id);
            let unsaved = self.save_persist();
            // The result of `down` counts (review round 3, Astra #26, 2026-12-14): when no s6-supervise took the
            // request, the stop is ok only if the status file reads down now; otherwise answer the error at once.
            if let Err(e) = sent {
                if down_seen(self.keeper.status(&id)) != Down::Yes {
                    log(&format!("{id}: stop by request NOT sent: {e}"));
                    let mut v = obj(vec![("ok", Bool(false)), ("down", Value::Null), ("error", s(&format!("{id}: the stop could not be sent to its s6-supervise: {e}"))), ("persisted", Bool(unsaved.is_none())), ("child", self.facts_view(&id).unwrap_or(Value::Null))]);
                    if let Some(e) = unsaved {
                        v.set("persistError", s(&e));
                    }
                    return Reply::Now(v);
                }
            }
            log(&format!("{id}: stopped by request"));
            let timeout_ms = stop_wait_ms(self.kids[&id].row.grace_s());
            return Reply::WaitDown { id, timeout_ms, unsaved };
        }
        // `restart --keep-stopped` (an update rollback's restart, round-2 #11, 2026-12-14): a row stopped by request (or
        // held by a drain) stays stopped and stays stopped by request. Only a row that is not stopped by request restarts.
        // The start that ends a timer's restart (`Reply::Rerun`) carries it too.
        if req.keep_stopped && self.persist.stop_of(&id).is_some() {
            log(&format!("{id}: {} --keep-stopped skipped: it is stopped by request", req.verb));
            return Reply::Now(obj(vec![("ok", Bool(true)), ("skipped", s("stopped by request")), ("child", self.facts_view(&id).unwrap_or(Value::Null))]));
        }
        // `ensure` comes from a program at each use: it never lifts what a person or the guard decided.
        if req.verb == "ensure" {
            let by = self.down_by(&id, &Bo::read(&self.ctx, &id));
            if let Some(by) = by.filter(|by| matches!(by, DownBy::Owner | DownBy::Drain | DownBy::WriteBudget | DownBy::Shed)) {
                let why = format!("{id} is {}; `bold-sup start {id}` starts it", by.name());
                return Reply::Now(obj(vec![("ok", Bool(false)), ("error", s(&why)), ("child", self.facts_view(&id).unwrap_or(Value::Null))]));
            }
        }
        // start | ensure | restart
        if self.persist.stop_of(&id).is_some() {
            if let Err(e) = state::append_stop_log(&self.ctx, &id, false, now) {
                log(&format!("{id}: stops.log not written: {e}"));
            }
            self.persist.free(&id);
            self.save_persist();
        }
        // A manual start lifts the write-budget stop for the rest of the UTC day: the person overrode it. The row's count
        // for today starts again from 0, so the next tick does not stop it on the bytes that stopped it.
        // It also resets the row's pause-test back-off (guard.rs `Cool`) and ends its memory shed.
        let shed = self.guard.is_shed(&id);
        let (lifted, cooled) = self.guard.manual_start(&id);
        if lifted {
            log(&format!("{id}: {} by request; its write-budget stop is lifted for today (the day's count starts again)", req.verb));
            self.event("guard.write.lift", bold_proto::Sev::Warn, &format!("{id}: write-budget stop lifted by a manual {}", req.verb), obj(vec![("row", s(&id)), ("verb", s(&req.verb)), ("manual", Bool(true))]));
        }
        if cooled {
            log(&format!("{id}: {} by request; its pause-test back-off is reset", req.verb));
        }
        if lifted || cooled || shed {
            self.save_guard();
        }
        let mut bo = Bo::read(&self.ctx, &id);
        let paused = bo.policy == Policy::Failed;
        // A start of a row in its pause ends the pause. `ensure` does not, and it keeps the count: a client sends it at
        // each use, and a row that crashes would never wait.
        let wake = req.verb == "start" && up.as_ref().is_some_and(|st| asleep(&self.kids[&id].row, st, &bo, now));
        let down = matches!(bo.policy, Policy::Failed | Policy::Held(_));
        let counted = bo.policy != Policy::Ok || bo.pauses > 0 || !bo.failures.is_empty();
        if down || (counted && req.verb != "ensure") {
            bo = Bo { last_exit: bo.last_exit, ..Bo::default() };
            bo.write(&self.ctx, &id);
            log(&format!("{id}: failure count cleared ({} by request)", req.verb));
        }
        // Each of the three verbs is a use: with an old clock the next tick would stop the row again.
        // Only an on-demand row has an idle clock (its profile names the file, and the idle stop reads it).
        if self.kids[&id].row.on_demand() {
            if let Err(e) = touch_idle_clock(&self.ctx.file(&id, "last-used")) {
                log(&format!("{id}: idle clock: {e}"));
            }
        }
        let row = self.kids[&id].row.clone();
        if row.is_timer() {
            if paused || self.kids[&id].next_at.is_none() {
                self.arm(&id, false);
            }
            if req.verb == "restart" && up.is_some() {
                // The run ends first: s6 does not start a run while one is there. The connection thread waits, then asks for it.
                if let Err(e) = self.ask_down(&id, "restart") {
                    return Reply::Now(obj(vec![("ok", Bool(false)), ("error", s(&format!("{id}: the stop of its run was not sent: {e}"))), ("child", self.facts_view(&id).unwrap_or(Value::Null))]));
                }
                log(&format!("{id}: restart by request; its run is asked to stop"));
                return Reply::Rerun { timeout_ms: stop_wait_ms(row.grace_s()), id };
            }
            if req.verb == "ensure" || up.is_some() {
                return Reply::Now(obj(vec![("ok", Bool(true)), ("child", self.facts_view(&id).unwrap_or(Value::Null))]));
            }
            let r = self.fire(&id, true);
            let mut v = obj(vec![("ok", Bool(r.is_ok())), ("child", self.facts_view(&id).unwrap_or(Value::Null))]);
            if let Err(e) = r {
                v.set("error", s(&e));
            }
            return Reply::Now(v);
        }
        // A socket request reads launchd fresh, not through the 30 s cache: right after
        // `migrate --apply` boots the label out, the cache still held it and the start was refused
        // as "blocked" (2026-11-03: about 1 min of downtime).
        let loaded = self.loaded_fresh();
        if let Some(c) = launchd_conflict(&row, &loaded) {
            self.kids.get_mut(&id).unwrap().wait = Some(Wait::Blocked(c.clone()));
            return Reply::Now(obj(vec![("ok", Bool(false)), ("error", s(&c)), ("child", self.facts_view(&id).unwrap_or(Value::Null))]));
        }
        self.kids.get_mut(&id).unwrap().wait = None;
        let probe = row.ready.is_some();
        let timeout_ms = req.timeout_s * 1000.0;
        // A start of a row in its backoff sleep ends the sleep: a new run reads the record that was cleared above.
        if (req.verb == "restart" || wake) && up.is_some() {
            state::write_intent(&self.ctx, &id, "restart", now);
            let _ = self.keeper.up(&id);
            let _ = self.keeper.restart(&id);
            log(&format!("{id}: {} by request", req.verb));
            return Reply::WaitUp { id, old_pid: up.map(|s| s.pid), probe, timeout_ms };
        }
        // A row in its stop grace reads up, and its process ends: s6 starts a new one after it, and the reply waits for that.
        let ending = up.filter(|st| !st.want_up).map(|st| st.pid);
        if up.is_none() || ending.is_some() {
            let _ = self.keeper.up(&id);
            log(&format!("{id}: {} by request", req.verb));
        }
        Reply::WaitUp { id, old_pid: ending, probe, timeout_ms }
    }

    fn leave(&mut self, code: i32) -> ! {
        self.pc_ballast.stop();
        if self.wear.dirty {
            let free = sys::free_bytes(&self.ctx.sup());
            let _ = crate::wear::save(&mut self.wear, &self.ctx.sup().join("disks.json"), free, sys::now_ms());
        }
        self.save_status();
        let _ = std::fs::remove_file(self.ctx.sock());
        log(&format!("exit {code}{}", if code == 0 { "" } else { ": supervisors and services left running; the next Bold adopts them" }));
        std::process::exit(code)
    }
}

impl Daemon {
    /// Does the row's main process carry the kill mark (`pbi_flags & 0x600`)? Null when the row is not running.
    fn row_mark(&self, id: &str) -> Value {
        match self.keeper.status(id).filter(s6::SvStatus::up).and_then(|st| sys::pbi_flags(st.pid)) {
            Some(f) => Bool(crate::guard::is_marked_kill(f)),
            None => Value::Null,
        }
    }

    fn event(&mut self, id: &str, sev: bold_proto::Sev, msg: &str, data: Value) {
        if let Some(w) = self.events.as_mut() {
            if let Err(e) = w.emit(id, sev, msg, None, data, None) {
                log(&format!("event {id} not written: {e}"));
            }
        }
    }

    /// Log and event one cut of the disk ballast: the critical band's release (down to the keep) or a piece spent for
    /// a save (`save`: the file it was for).
    fn ballast_event(&mut self, c: &crate::ballast::Cut, save: Option<&str>) {
        use crate::ballast::Why;
        let late = if c.late { " (finished after its caller stopped waiting)" } else { "" };
        let msg = match c.why {
            Why::Release => format!("disk critical: the supervisor ballast was deleted ({} MB; keep.ballast stays for the supervisor's own saves)", c.bytes >> 20),
            Why::Spend => format!("{} hit ENOSPC: a {} MB piece of {} was spent and the save tried again", save.unwrap_or("a save"), c.given() >> 20, c.file),
        };
        log(&format!("{msg}{late} ({} MB free before, {} MB came back, {} MB left in {})", c.free_before >> 20, c.freed >> 20, c.kept >> 20, c.file));
        let mut d = obj(vec![("action", s(c.why.name())), ("file", s(c.file)), ("free_bytes", n(c.free_before as f64)), ("ballast_bytes", n(c.bytes as f64)), ("given_bytes", n(c.given() as f64)), ("kept_bytes", n(c.kept as f64)), ("freed_bytes", n(c.freed as f64)), ("pinned", Bool(c.pinned())), ("late", Bool(c.late))]);
        if let Some(f) = save {
            d.set("save", s(f));
        }
        self.event("guard.ballast", bold_proto::Sev::Warn, &msg, d);
    }

    fn save_guard(&self) {
        let _ = write_atomic(&self.ctx.sup().join("guard.json"), json::to_string(&self.guard.to_json()).as_bytes());
    }

    fn row_pids(&self, root: i32, pairs: Option<&Vec<crate::guard::PsRow>>) -> Vec<i32> {
        pairs.map_or_else(|| vec![root], |p| crate::guard::tree(root, p))
    }

    /// Stop a row for the rest of the UTC day because of its writes: the intent first (so `bold finish` counts no
    /// failure), then the stop, then the flags. `how` says what proved it (measured bytes, or a pause test).
    fn stop_for_writes(&mut self, id: &str, now: f64, used: u64, budget: u64, how: &str, extra: Vec<(&'static str, Value)>) {
        use bold_proto::Sev;
        state::write_intent(&self.ctx, id, "write-budget", now);
        let _ = self.keeper.down(id);
        if let Some(r) = self.guard.book.rows.get_mut(id) {
            r.stopped = true;
            r.throttled = true;
        }
        log(&format!("{id}: wrote {} MB today, twice its {} MB budget ({how}); stopped until the next UTC day", used / 1_000_000, budget / 1_000_000));
        let mut data = vec![("row", s(id)), ("written_gb", n(used as f64 / 1e9)), ("budget_gb", n(budget as f64 / 1e9)), ("proof", s(how))];
        data.extend(extra);
        self.event("guard.write.stop", Sev::Error, &format!("{id}: twice its daily write budget; stopped until the next UTC day"), obj(data));
    }

    /// Start the pause test of a row (guard.rs): a thread that freezes the row's group twice and reports each result.
    fn start_pause(&mut self, id: &str, root: i32, pairs: Option<&Vec<crate::guard::PsRow>>, pids: &[i32], share_bps: f64) {
        use bold_proto::Sev;
        let Some(start_us) = sys::start_time_us(root) else { return };
        let leads = pairs.is_some_and(|p| p.iter().any(|r| r.0 == root && r.2 == root));
        let targets = if leads { vec![-root] } else { pids.to_vec() };
        let (pause_s, gap_s) = (crate::guard::PAUSE_S * self.guard_scale, crate::guard::PAUSE_GAP_S * self.guard_scale);
        let mut env = RealPause { id: id.to_string(), pid: root, start_us, targets, marker: self.ctx.sup().join("guard-paused.json"), ioreg: self.slow.ioreg().to_path_buf() };
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        let spawned = std::thread::Builder::new().name("pause-test".into()).spawn(move || {
            let (_, verdict) = crate::guard::run_pause_tests(&mut env, pause_s, gap_s, share_bps, &mut |i, t| {
                let _ = tx2.send(PauseMsg::Test(i, *t));
            });
            let _ = tx.send(PauseMsg::Done(verdict));
        });
        if spawned.is_err() {
            return;
        }
        log(&format!("{id}: inferred writes are twice its budget and it holds the split; pause test (freeze {pause_s:.1} s, twice, {gap_s:.0} s apart)"));
        self.event("guard.write.pause", Sev::Warn, &format!("{id}: pause test started"), obj(vec![("row", s(id)), ("share_bytes_per_s", n(share_bps)), ("pause_s", n(pause_s)), ("gap_s", n(gap_s))]));
        self.pause = Some(PauseJob { id: id.to_string(), day: self.guard.book.day, rx });
    }

    /// Read what the pause thread sent: one event per finished test, and at the end the verdict (stop, or outside writer).
    fn poll_pause(&mut self, now: f64) {
        use crate::guard::PauseVerdict;
        use bold_proto::Sev;
        let Some((id, day)) = self.pause.as_ref().map(|j| (j.id.clone(), j.day)) else { return };
        loop {
            let msg = match self.pause.as_ref().map(|j| j.rx.try_recv()) {
                Some(Ok(m)) => m,
                Some(Err(mpsc::TryRecvError::Empty)) | None => return,
                Some(Err(mpsc::TryRecvError::Disconnected)) => PauseMsg::Done(PauseVerdict::Inconclusive),
            };
            match msg {
                PauseMsg::Test(i, t) => {
                    log(&format!("{id}: pause test {i}: volume {:.1} MB/s before, {:.1} MB/s frozen; the row's share {:.1} MB/s; {}", t.before / 1e6, t.during / 1e6, t.share / 1e6, if t.passed { "passed" } else { "failed" }));
                    self.event("guard.write.pause_test", if t.passed { Sev::Warn } else { Sev::Info }, &format!("{id}: pause test {i} {}", if t.passed { "passed" } else { "failed" }),
                        obj(vec![("row", s(&id)), ("test", n(i as f64)), ("before_bytes_per_s", n(t.before)), ("during_bytes_per_s", n(t.during)), ("share_bytes_per_s", n(t.share)), ("passed", Bool(t.passed))]));
                }
                PauseMsg::Done(v) => {
                    self.pause = None;
                    let budget = self.kids.get(&id).map_or(0, |k| crate::guard::budget_bytes(k.row.write_budget_gb_day));
                    match v {
                        PauseVerdict::Writer if day != sys::utc_day(now) => {
                            log(&format!("{id}: the pause test passed, but its bytes are from the UTC day before; the row stays up"));
                        }
                        PauseVerdict::Writer => {
                            let used = self.guard.book.rows.get(&id).map_or(0, |r| r.bytes);
                            self.stop_for_writes(&id, now, used, budget, "pause test: the volume stopped writing while the row was frozen, twice", Vec::new());
                        }
                        PauseVerdict::Outside | PauseVerdict::Inconclusive => {
                            let gone = self.guard.book.drop_inferred(&id);
                            let why = if v == PauseVerdict::Outside { "the volume kept writing while the row was frozen" } else { "the test could not run" };
                            // The back-off: no new test for this row until the cool-down ends (inferred bytes keep counting).
                            let cool = self.guard.cool_down(&id, v, now, self.guard_scale).unwrap_or_default();
                            log(&format!("{id}: outside writer ({why}); {} MB of inferred bytes taken off the row, no throttle; no pause test for {:.0} s", gone / 1_000_000, (cool.until_ms - now) / 1000.0));
                            self.event(
                                "guard.write.outside",
                                Sev::Warn,
                                &format!("{id}: outside writer; inferred bytes dropped"),
                                obj(vec![("row", s(&id)), ("dropped_bytes", n(gone as f64)), ("why", s(why)), ("inconclusive", Bool(v == PauseVerdict::Inconclusive)), ("cool_until_ms", n(cool.until_ms)), ("cool_level", n(cool.level as f64))]),
                            );
                        }
                    }
                    self.save_guard();
                    return;
                }
            }
        }
    }

    /// One guard pass, every health tick (docs/parts/guard.md): the footprint cap over each row's process
    /// tree, the daily write budget, and the memory shed. Returns the rows it restarted for their cap.
    fn guard_tick(&mut self, now: f64) -> Vec<String> {
        use crate::guard::{self as g, Cand, Shed, WriteAct};
        use bold_proto::Sev;
        self.poll_pause(now);
        // The disk comes first: when the volume is nearly full, the ballast goes before this tick's saves.
        // A cut that outran its wait (a slow volume) is reported now.
        for c in self.ballast.take_late() {
            self.ballast_event(&c, None);
        }
        if let Some(c) = self.ballast.tick() {
            self.ballast_event(&c, None);
        }
        // The memory decision comes first and costs only sysctls and two small files: no process is spawned yet.
        let raw = sys::mem_avail();
        let test_file = self.avail_file.as_ref().map(|f| std::fs::read_to_string(f).ok().and_then(|t| t.trim().parse::<i64>().ok()));
        let kernel = sys::vm_pressure_level();
        let avail = g::guard_avail(test_file, raw, kernel);
        if raw.vm.is_none() != self.guard.seen.vm_missing {
            log(if raw.vm.is_none() { "memory: the page-count sysctls cannot be read; available is kern.memorystatus_level alone" } else { "memory: the page-count sysctls are read again; available is the lower of the level and the page count" });
        }
        self.guard.seen = g::AvailSeen { avail, level: raw.level, vm: raw.vm, kernel, vm_missing: raw.vm.is_none() };
        let mem = g::mem_decide(&mut self.guard.mem, kernel, avail, &self.mem_limits);
        let level = mem.level;
        let mem_data = |extra: Vec<(&'static str, Value)>| {
            let mut v = vec![("reason", s(&mem.reason)), ("kernel_level", n(kernel)), ("avail_pct", avail.map_or(Value::Null, |a| n(a as f64))), ("level_pct", raw.level.map_or(Value::Null, n)), ("vm_avail_pct", raw.vm.map_or(Value::Null, n))];
            v.extend(extra);
            obj(v)
        };
        // The process table is one sysctl in process (no `ps` spawn). None when the sysctl fails: the guard then
        // sees each row's main pid only.
        let table = sys::proc_table();
        let pairs = table.as_deref().map(g::rows_of);
        // The argv of each `s6-supervise`, read only when a row has no usable status file.
        let mut supervisors: Option<Vec<g::SuperviseArgv>> = None;
        let day = sys::utc_day(now);
        // The answers of the taskpolicy worker (review round 3, Astra #29, 2026-12-14): a lowering counts only once the
        // worker read the bit back; a lift leaves `lowered` only when it is confirmed or the process is gone.
        self.take_policy_answers();
        // A new day lifts the throttle: `throttled` goes, and the lift of each process the throttle lowered is the restore
        // pass below (`restore_lowered`), kept until confirmed. Before, the lift was queued once on the bare pids of the
        // current tree and `throttled` was cleared whether it was delivered or not.
        for (id, throttled, stopped) in self.guard.roll(day) {
            let why = "a new UTC day; its write budget is fresh";
            if stopped {
                self.resume(&id, &Bo::read(&self.ctx, &id), why);
            } else {
                log(&format!("{id}: {why}"));
            }
            self.event("guard.write.lift", Sev::Info, &format!("{id}: write budget reset for the new day"), obj(vec![("row", s(&id)), ("throttled", Bool(throttled)), ("stopped", Bool(stopped))]));
        }
        let day_start_us = u64::try_from(day).unwrap_or(0).saturating_mul(86_400_000_000);
        let (mut capped, mut cands) = (Vec::new(), Vec::new());
        // The volume signal: what the processes' counters explain this tick, and who reaped children.
        let (mut observed, mut weights, mut child_now) = (0u64, Vec::new(), std::collections::BTreeMap::new());
        let ids: Vec<String> = self.kids.keys().cloned().collect();
        for id in ids {
            let status = self.keeper.status(&id);
            let row = self.kids[&id].row.clone();
            // Normally s6's status file names the row's process. s6-supervise cannot write that file on a full disk
            // (the test Mac, 2026-12-11: "down (not started yet)" for a 44 GB row), so a row with no usable status that is
            // meant to run is looked up in the process table: the children of its `s6-supervise <id>`.
            let (root, pids, found) = match status.filter(s6::SvStatus::up) {
                Some(st) => (st.pid, self.row_pids(st.pid, pairs.as_ref()), "status"),
                None => {
                    // Not the .bo file: on a full disk a start by request cannot clear a failure or a hold in it.
                    let held = self.down_by(&id, &Bo::default()).is_some();
                    let (Some(table), Some(rows)) = (table.as_deref(), pairs.as_ref()) else { continue };
                    if held || status.is_some_and(|x| x.finishing) {
                        continue;
                    }
                    // argv is compared and dropped: never logged or stored.
                    let sups = supervisors.get_or_insert_with(|| table.iter().filter(|r| r.comm == "s6-supervise").filter_map(|r| Some((r.pid, sys::proc_argv(r.pid)?))).collect());
                    let roots = g::supervised_roots(sups, &id, rows);
                    let Some(&first) = roots.first() else { continue };
                    let mut all = Vec::new();
                    for r in roots {
                        for p in g::tree(r, rows) {
                            if !all.contains(&p) {
                                all.push(p);
                            }
                        }
                    }
                    (first, all, "process table")
                }
            };
            let (mut fp, mut procs, mut weight) = (0u64, Vec::new(), 0u64);
            for &p in &pids {
                if let Some(u) = sys::usage(p) {
                    fp = fp.saturating_add(u.footprint);
                    if let Some(start) = sys::start_time_us(p) {
                        procs.push((p, start, u.disk_written));
                        if let Some(&prev) = self.guard.child_seen.get(&(p, start)) {
                            weight = weight.saturating_add(u.child_elapsed.saturating_sub(prev));
                        }
                        child_now.insert((p, start), u.child_elapsed);
                    }
                }
            }
            if fp == 0 {
                fp = sys::rss_bytes(root).unwrap_or(0);
            }
            // Review round 4 (Astra #4, Opus, 2026-12-14): a process forked from one we lowered inherits the background
            // bit. Record it on EVERY tick while the row owes a lift (throttled or not, before the lift pass below), so
            // the new day's lift reaches it. Before, only the throttling branch recorded these, and it stops once the
            // row reads throttled: a later child stayed in the background for life.
            if self.guard.book.rows.get(&id).is_some_and(|r| !r.lowered.is_empty()) {
                let tree = tp_tree(&procs, pairs.as_ref());
                if let Some(r) = self.guard.book.rows.get_mut(&id) {
                    let added = g::track_inherited(r, &tree, &self.guard.tp_settled, self.guard.settled_since_us);
                    if added > 0 {
                        log(&format!("{id}: {added} process(es) inherited background I/O from a throttled parent; their lift is owed too"));
                    }
                }
            }
            // The cap is on the physical footprint (compressed pages included), not RSS: RSS undercounts a
            // compressed process by orders of magnitude. The field keeps its name.
            let cap = row.rss_cap_mb.unwrap_or(self.default_cap_mb);
            if fp as f64 > cap * 1024.0 * 1024.0 {
                let proc_id = (root, sys::start_time_us(root).unwrap_or(0));
                let act = g::cap_act(self.guard.cap_sent.get(&id).copied(), proc_id);
                let fields = |how: &str| obj(vec![("row", s(&id)), ("footprint_mb", n((fp / 1_048_576) as f64)), ("cap_mb", n(cap)), ("procs", n(pids.len() as f64)), ("action", s(how)), ("escalated", Bool(how == "kill")), ("found", s(found))]);
                match act {
                    g::CapAct::Restart => {
                        log(&format!("{id}: footprint {} MB > cap {} MB ({} process(es)); restarting it (counts as a failure)", fp / 1_048_576, crate::backoff::fmt_num(cap), pids.len()));
                        self.event("guard.cap", Sev::Warn, &format!("{id}: footprint over its cap; restarted"), fields("restart"));
                        // A row that is being stopped has its kill timer: a restart would bring it back (`tick`).
                        if self.down_by(&id, &Bo::read(&self.ctx, &id)).is_none() {
                            let _ = self.keeper.restart(&id);
                        }
                        self.guard.cap_sent.insert(id.clone(), (proc_id, false));
                    }
                    g::CapAct::Escalate => {
                        // A timer's run got only the SIGTERM. `D` arms s6's timeout-kill (SIGKILL after stopGraceS; finish then reaps
                        // the process group), and `U` (`resume`) makes a server come back once it is dead. Nothing is killed
                        // by us. A row that is over its cap while a stop ends it stays down.
                        let why = format!("footprint {} MB still over its cap {} MB after the restart; stopping it with the kill timer", fp / 1_048_576, crate::backoff::fmt_num(cap));
                        self.event("guard.cap", Sev::Error, &format!("{id}: still over its cap after a restart; SIGKILL after its stop grace"), fields("kill"));
                        let _ = self.keeper.down(&id);
                        self.resume(&id, &Bo::read(&self.ctx, &id), &why);
                        self.guard.cap_sent.insert(id.clone(), (proc_id, true));
                    }
                    g::CapAct::Wait => {}
                }
                capped.push(id);
                continue;
            }
            self.guard.cap_sent.remove(&id);
            let before = self.guard.book.rows.get(&id).map_or(0, |r| r.bytes);
            let mut used = self.guard.book.sample(&id, &procs, day_start_us);
            observed = observed.saturating_add(used.saturating_sub(before));
            weights.push((id.clone(), weight));
            if let Some(extra) = self.guard.pending.remove(&id) {
                used = self.guard.book.add_inferred(&id, extra);
            }
            let budget = g::budget_bytes(row.write_budget_gb_day);
            let share = self.guard.shares.remove(&id);
            let flags = self.guard.book.rows.get(&id).map(|r| (r.throttled, r.stopped)).unwrap_or_default();
            // Only MEASURED bytes (a process's own counter, or a reaped child's seen alive) throttle or stop a row. Inferred
            // bytes (the volume counter) are a guess: past twice the budget they start a pause test (below), which stops
            // the row only if freezing it stops the volume's writes, twice. See docs/parts/guard.md.
            let inferred = self.guard.book.rows.get(&id).map_or(0, |r| r.inferred);
            let act = g::write_act(used.saturating_sub(inferred), budget);
            let data = || obj(vec![("row", s(&id)), ("written_gb", n(used as f64 / 1e9)), ("budget_gb", n(budget as f64 / 1e9))]);
            if act == WriteAct::Stop && !flags.1 {
                self.stop_for_writes(&id, now, used, budget, "measured bytes", Vec::new());
                continue;
            }
            // The back-off after an outside verdict: the level resets after an hour with no test due (cool-down aside).
            let due = share.is_some_and(|(frac, _)| g::pause_due(inferred, budget, frac, flags.1, now, 0.0));
            if self.guard.cool_tick(&id, due, now, self.guard_scale) {
                log(&format!("{id}: no pause test due for {:.0} s; its back-off is reset", g::COOL_RESET_S * self.guard_scale));
            }
            if self.pause.is_none() && !flags.1 {
                if let Some((frac, bps)) = share {
                    if g::pause_due(inferred, budget, frac, flags.1, now, self.guard.cool_until(&id)) {
                        self.start_pause(&id, root, pairs.as_ref(), &pids, bps);
                    }
                }
            }
            if act != WriteAct::Within && !flags.0 {
                // At most MAX_TASKPOLICY_PER_TICK spawns per tick. A process counts as lowered only when the worker read its
                // bit back (`lowered`); one already in the background is left alone (its prior policy), unless it forked
                // from a process we lowered. The row reads `throttled` only when its whole tree is lowered.
                let tree = tp_tree(&procs, pairs.as_ref());
                let given_up: std::collections::BTreeSet<(i32, u64)> = tree.iter().map(|x| (x.0, x.1)).filter(|&(p, st)| self.guard.tp_fails.get(&(p, st, true)).is_some_and(|n| *n >= g::TP_TRIES)).collect();
                let lowered = self.guard.book.rows.get(&id).map(|r| r.lowered.clone()).unwrap_or_default();
                let plan = g::throttle_plan(&tree, &lowered, &self.guard.tp_settled, &self.guard.tp_inflight, &given_up, self.guard.settled_since_us, g::MAX_TASKPOLICY_PER_TICK);
                if let Some(r) = self.guard.book.rows.get_mut(&id) {
                    r.lowered.extend(plan.inherited.iter().copied());
                }
                self.guard.tp_settled.extend(plan.foreign.iter().copied());
                let queued = !plan.queue.is_empty() && self.slow.policy(&id, true, plan.queue.clone());
                if queued {
                    self.guard.tp_inflight.extend(plan.queue.iter().copied());
                }
                if plan.complete {
                    if let Some(r) = self.guard.book.rows.get_mut(&id) {
                        r.throttled = true;
                    }
                    log(&format!("{id}: wrote {} MB today, over its {} MB budget; {} process(es) moved to background I/O", used / 1_000_000, budget / 1_000_000, pids.len()));
                    self.event("guard.write.throttle", Sev::Warn, &format!("{id}: over its daily write budget; throttled"), data());
                } else if !plan.queue.is_empty() {
                    log(&format!("{id}: over its write budget; {} process(es) {} for background I/O", plan.queue.len(), if queued { "queued" } else { "NOT queued (the worker is behind; next tick)" }));
                }
            }
            cands.push(Cand { id, priority: row.priority, footprint: fp });
        }
        self.restore_lowered();
        // Bytes of children that exited between two samples: the volume wrote more than the counters explain, and
        // a row reaped children in that interval. Charged to those rows, labelled `inferred`. See resource-guard.md.
        self.guard.pending.clear();
        self.guard.shares.clear();
        self.guard.child_seen = child_now;
        // The volume read only feeds the write budget: skip it (and re-baseline) while memory is at warn or worse.
        // The read runs on the worker (`ioreg` can take seconds): this tick takes the one that finished since the
        // last tick, and compares it with the bytes the counters explained over the same span.
        if level >= g::PRESSURE_WARN {
            self.guard.vol_prev = None;
            self.slow.volume_reset();
        } else if let Some((vol, observed)) = self.slow.volume_step(observed) {
            if let Some(prev) = self.guard.vol_prev.filter(|&p| vol >= p) {
                let spare = (vol - prev).saturating_sub(observed);
                let split = g::split_unexplained(spare, &weights);
                let dt = ((sys::mono_ms() - self.guard.vol_at) / 1000.0).max(0.001);
                self.guard.shares = split.iter().map(|(id, b)| (id.clone(), (g::split_share(&split, id), *b as f64 / dt))).collect();
                self.guard.pending = split.into_iter().collect();
            }
            self.guard.vol_prev = Some(vol);
            self.guard.vol_at = sys::mono_ms();
        }
        if level != self.guard.level {
            let sev = if level >= g::PRESSURE_WARN { Sev::Warn } else { Sev::Info };
            self.event("guard.pressure", sev, &format!("memory pressure level {} -> {level}", self.guard.level), mem_data(vec![("from", n(self.guard.level)), ("to", n(level))]));
            self.guard.level = level;
        }
        if level >= g::PRESSURE_WARN {
            self.guard.calm_since = None;
            if g::shed_due(level, self.guard.last_shed, now, self.guard_scale) {
                if let Some(id) = self.shed_pick(level, &cands) {
                    let fp = cands.iter().find(|c| c.id == id).map_or(0, |c| c.footprint);
                    state::write_intent(&self.ctx, &id, "shed", now);
                    let _ = self.keeper.down(&id);
                    self.guard.shed.push(Shed { id: id.clone(), at: now, level, footprint: fp });
                    self.guard.last_shed = now;
                    log(&format!("{id}: memory pressure {level} ({}); shed (footprint {} MB); it comes back when pressure is normal", mem.reason, fp / 1_048_576));
                    self.event("guard.shed", Sev::Warn, &format!("{id}: stopped for memory pressure"), mem_data(vec![("row", s(&id)), ("level", n(level)), ("footprint_mb", n((fp / 1_048_576) as f64))]));
                }
            }
        } else {
            // Not later than now: the clock can go back.
            let calm = self.guard.calm_since.map_or(now, |c| c.min(now));
            self.guard.calm_since = Some(calm);
            if !self.guard.shed.is_empty() && g::restore_due(Some(calm), self.guard.last_restore, now, self.guard_scale) {
                if let Some(x) = self.guard.shed.pop() {
                    self.guard.last_restore = now;
                    let started = self.resume(&x.id, &Bo::read(&self.ctx, &x.id), "memory pressure is normal again");
                    self.event("guard.restore", Sev::Info, &format!("{}: back after a memory shed", x.id), obj(vec![("row", s(&x.id)), ("started", Bool(started))]));
                }
            }
        }
        self.pc_ballast_tick(now, level);
        self.save_guard();
        capped
    }

    /// The next row to shed. Not one that is being stopped: a second `down` starts its stop grace again and frees nothing.
    fn shed_pick(&self, level: i32, cands: &[crate::guard::Cand]) -> Option<String> {
        let ending = |id: &str| {
            let held = self.down_by(id, &Bo::read(&self.ctx, id)).is_some_and(DownBy::ends_slots);
            let timer = self.kids.get(id).is_some_and(|k| k.row.is_timer());
            held || (!timer && self.keeper.status(id).is_some_and(|st| !st.want_up))
        };
        crate::guard::shed_order(level, cands, self.shed_min_bytes).into_iter().find(|id| !ending(id))
    }

    /// Take the taskpolicy worker's answers (review round 3, Astra #29, 2026-12-14).
    fn take_policy_answers(&mut self) {
        use crate::slow::Outcome;
        use bold_proto::Sev;
        for d in self.slow.take_policy() {
            self.guard.tp_inflight.remove(&d.target);
            let (pid, start) = d.target;
            match (d.on, d.outcome) {
                (true, Outcome::Done) => {
                    self.guard.book.rows.entry(d.row.clone()).or_default().lowered.insert(d.target);
                }
                (true, Outcome::Gone) => {
                    self.guard.tp_settled.insert(d.target);
                }
                (false, Outcome::Done) => {
                    self.guard.tp_lift_at.remove(&d.target);
                    if let Some(r) = self.guard.book.rows.get_mut(&d.row) {
                        r.lowered.remove(&d.target);
                    }
                }
                (false, Outcome::Gone) => {
                    // The worker says Gone on any failed start-time read. Drop the owed lift only when the process is
                    // definitively gone (review round 4, Astra #4, 2026-12-14); else the next lift pass tries again.
                    if crate::guard::identity_gone(start, sys::start_time_us(pid), sys::alive(pid)) {
                        self.guard.tp_lift_at.remove(&d.target);
                        if let Some(r) = self.guard.book.rows.get_mut(&d.row) {
                            r.lowered.remove(&d.target);
                        }
                    }
                }
                (_, Outcome::NotRun) => {}
                (on, Outcome::Failed) => {
                    let tries = self.guard.tp_fails.entry((pid, start, on)).or_insert(0);
                    *tries += 1;
                    if *tries == crate::guard::TP_TRIES {
                        let what = if on { "moved to background I/O" } else { "given its normal I/O back" };
                        let after = if on { "given up" } else { "still owed: tried again every 10 minutes while it lives" };
                        log(&format!("{}: pid {pid} could not be {what} ({} tries); {after}", d.row, crate::guard::TP_TRIES));
                        // A registered id (bold-proto `ID_REGISTRY`), told apart by `result: failed` and sev error.
                        let id = if on { "guard.write.throttle" } else { "guard.write.lift" };
                        self.event(id, Sev::Error, &format!("{}: pid {pid} could not be {what}", d.row), obj(vec![("row", s(&d.row)), ("pid", n(pid)), ("on", Bool(on)), ("result", s("failed"))]));
                        // A failed lift stays in `lowered` (review round 4, Astra #4, 2026-12-14): `restore_lowered` tries
                        // it again at `LIFT_RETRY_MS`. Before, it was dropped here, and the process stayed in the
                        // background for life with only this event as the record.
                    }
                }
            }
        }
        // Forget the processes that are gone: the sets hold only live (pid, start) pairs.
        let alive = |p: i32, st: u64| sys::start_time_us(p) == Some(st);
        self.guard.tp_settled.retain(|&(p, st)| alive(p, st));
        self.guard.tp_fails.retain(|&(p, st, _), _| alive(p, st));
        self.guard.tp_lift_at.retain(|&(p, st), _| alive(p, st));
    }

    /// The lift of the write-budget throttle: every process in `lowered` of a row that is within its budget (a new UTC
    /// day, or a row that left the registry) gets `taskpolicy -B`, by identity, until the worker confirms it or the
    /// process is gone. Persisted in guard.json, so a full queue, a failed call or a supervisor restart is retried.
    fn restore_lowered(&mut self) {
        use crate::guard::{self as g, WriteAct};
        let ids: Vec<String> = self.guard.book.rows.iter().filter(|(_, r)| !r.lowered.is_empty()).map(|(id, _)| id.clone()).collect();
        let (now_ms, retry_ms) = (sys::mono_ms(), g::LIFT_RETRY_MS * self.guard_scale);
        for id in ids {
            let budget = self.kids.get(&id).map(|k| g::budget_bytes(k.row.write_budget_gb_day));
            let Some(r) = self.guard.book.rows.get_mut(&id) else { continue };
            if let Some(b) = budget {
                if r.throttled || g::write_act(r.bytes.saturating_sub(r.inferred), b) != WriteAct::Within {
                    continue;
                }
            }
            // Drop a record only when its process is definitively gone (review round 4, Astra #4, 2026-12-14): a failed
            // start-time read of a live process used to drop it too.
            r.lowered.retain(|&(p, st)| !g::identity_gone(st, sys::start_time_us(p), sys::alive(p)));
            let (fails, at) = (&self.guard.tp_fails, &self.guard.tp_lift_at);
            let todo: Vec<(i32, u64)> = r
                .lowered
                .iter()
                .copied()
                .filter(|x| !self.guard.tp_inflight.contains(x))
                .filter(|&(p, st)| g::lift_due(fails.get(&(p, st, false)).copied().unwrap_or(0), at.get(&(p, st)).copied(), now_ms, retry_ms))
                .take(g::MAX_TASKPOLICY_PER_TICK)
                .collect();
            if !todo.is_empty() && self.slow.policy(&id, false, todo.clone()) {
                log(&format!("{id}: within its write budget again; {} process(es) queued for normal I/O", todo.len()));
                for x in &todo {
                    self.guard.tp_lift_at.insert(*x, now_ms);
                }
                self.guard.tp_inflight.extend(todo);
            }
        }
    }

    /// The pcontrol ballast's tick, after the memory level and the calm time of this tick are known.
    fn pc_ballast_tick(&mut self, now: f64, level: i32) {
        use bold_proto::Sev;
        use crate::pcballast::Note;
        let free_mb = self.ballast.free().map(|b| b >> 20);
        let Some(note) = self.pc_ballast.tick(now, free_mb, level, self.guard.calm_since, self.guard_scale) else { return };
        let mb = self.pc_ballast.mb();
        let (total, avail) = sys::swap_usage().unwrap_or((0, 0));
        let data = |action: &str, pid: i32| {
            obj(vec![
                ("action", s(action)),
                ("pid", n(pid)),
                ("mb", n(mb as f64)),
                ("free_mb", free_mb.map_or(Value::Null, |f| n(f as f64))),
                ("swap_used_mb", n((total.saturating_sub(avail) >> 20) as f64)),
                ("swap_total_mb", n((total >> 20) as f64)),
                ("pressure", n(level)),
            ])
        };
        match note {
            Note::Killed { pid } => {
                log(&format!("safety-ballast: pid {pid} ({mb} MB) died by SIGKILL (the kernel's low-swap action, or another killer); held until free disk > {} MB and 2 minutes of normal pressure", crate::pcballast::ROOM_MB));
                let d = data("killed", pid);
                self.event("guard.pc_ballast", Sev::Warn, "the safety ballast was killed by SIGKILL", d);
            }
            Note::Exited { pid, why } => {
                log(&format!("safety-ballast: pid {pid} exited ({why}); trying again in 60 s"));
                let d = data("exited", pid);
                self.event("guard.pc_ballast", Sev::Warn, &format!("the safety ballast exited ({why})"), d);
            }
            Note::SpawnFailed(e) => {
                log(&format!("safety-ballast: not started: {e}; trying again in 60 s"));
                let d = data("spawn_failed", 0);
                self.event("guard.pc_ballast", Sev::Warn, "the safety ballast could not start", d);
            }
            Note::Started { pid, after } => {
                log(&format!("safety-ballast: pid {pid} holds {mb} MB under taskpolicy -P kill"));
                if after == crate::pcballast::Phase::Spent {
                    let d = data("back", pid);
                    self.event("guard.pc_ballast", Sev::Info, "the safety ballast is back after a kill", d);
                }
            }
        }
    }

    /// The guard's part of `status --json`: the pressure level, the shed list, and each row's writes today.
    fn guard_view(&self) -> Value {
        let rows = self.kids.values().map(|k| {
            let w = self.guard.book.rows.get(&k.row.id).cloned().unwrap_or_default();
            obj(vec![
                ("id", s(&k.row.id)),
                ("priority", s(k.row.priority.name())),
                ("writtenBytes", n(w.bytes as f64)),
                ("inferredBytes", n(w.inferred as f64)),
                ("budgetBytes", n(crate::guard::budget_bytes(k.row.write_budget_gb_day) as f64)),
                ("throttled", Bool(w.throttled)),
                ("stopped", Bool(w.stopped)),
                ("shed", Bool(self.guard.is_shed(&k.row.id))),
                ("rssCapMb", n(k.row.rss_cap_mb.unwrap_or(self.default_cap_mb))),
                ("pausing", Bool(self.pause.as_ref().is_some_and(|j| j.id == k.row.id))),
                // The pause-test back-off: no test before this wall time (ms; null when none), and the next cool-down's level.
                ("coolUntilMs", self.guard.cool.get(&k.row.id).map_or(Value::Null, |c| n(c.until_ms))),
                ("coolLevel", n(self.guard.cool.get(&k.row.id).map_or(0.0, |c| c.level as f64))),
                // The kill mark (`taskpolicy -P kill`): whether the row should carry it, and whether its main process does.
                ("pcontrolKill", Bool(crate::guard::spawn_policy(k.row.priority, None, None, None, k.row.pcontrol_kill).pcontrol_kill)),
                ("pcontrolMarked", self.row_mark(&k.row.id)),
            ])
        });
        let shed = self.guard.shed.iter().map(|x| obj(vec![("id", s(&x.id)), ("at", n(x.at)), ("level", n(x.level)), ("footprintMb", n((x.footprint / 1_048_576) as f64))]));
        let seen = self.guard.seen;
        let pct = |v: Option<i64>| v.map_or(Value::Null, |x| n(x as f64));
        obj(vec![("pressure", n(self.guard.level)), ("avail_pct", pct(seen.avail)), ("level_pct", pct(seen.level.map(i64::from))), ("vm_avail_pct", pct(seen.vm.map(i64::from))), ("kernel_level", n(seen.kernel)), ("pcBallast", self.pc_ballast.view()), ("shed", Arr(shed.collect())), ("day", n(self.guard.book.day as f64)), ("rows", Arr(rows.collect()))])
    }
}

/// Wait until the row of `dir` is down, or until `end` (wall ms), and say what was seen last. Down only on a readable
/// status with no process; an unreadable one is waited on and then reported as unknown, never as stopped (review round
/// 3, Astra #26, 2026-12-14: the wait ended at once on an unreadable status, and the reply was ok:true even when the
/// row still ran at the deadline).
fn wait_down(dir: &std::path::Path, end: f64) -> Down {
    loop {
        let d = down_seen(s6::read_status(dir));
        if d == Down::Yes || sys::now_ms() >= end {
            return d;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One of the `CONN_MAX` places for a connection, given back when it is dropped.
struct Place(Arc<AtomicUsize>);

impl Place {
    fn take(open: &Arc<AtomicUsize>) -> Option<Place> {
        let place = Place(open.clone());
        (open.fetch_add(1, Ordering::SeqCst) < CONN_MAX).then_some(place)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The time a client has to send its request, and then to take the reply.
const CONN_LIMIT: Duration = Duration::from_secs(10);

/// Write one reply line. A peer that does not read it holds its connection, one of `CONN_MAX`, for `limit` at most.
fn send_reply(w: &mut UnixStream, v: &Value, limit: Duration) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + limit;
    bold_proto::wire::DeadlineWriter::new(w, deadline).write_all(format!("{}\n", json::to_string(v)).as_bytes())
}

fn conn(stream: UnixStream, tx: mpsc::Sender<Msg>, ctx: Ctx, control: Control) {
    // Who is on the other end: the socket is 0600 for the uid every row shares, so the file mode proves nothing.
    let peer = nix::unistd::getpeereid(&stream).ok().map(|(u, _)| u.as_raw());
    // The request is one short line sent at once: the whole line must arrive within `CONN_LIMIT` (slowloris).
    let mut w = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut line = String::new();
    let timed = bold_proto::wire::DeadlineReader::new(stream, CONN_LIMIT);
    if BufReader::new(timed.take(LINE_LIMIT)).read_line(&mut line).is_err() || !line.ends_with('\n') {
        return;
    }
    let out = |w: &mut UnixStream, v: &Value| {
        let _ = send_reply(w, v, CONN_LIMIT);
    };
    let req = match parse_request(&line) {
        Ok(r) => r,
        Err(e) => return out(&mut w, &obj(vec![("ok", Bool(false)), ("error", s(&e))])),
    };
    if !control.allows(&req.verb, peer) {
        log(&format!("control socket: refused {} from uid {} (only uid 0 may change state)", req.verb, peer.map_or_else(|| "unknown".to_string(), |u| u.to_string())));
        return out(&mut w, &obj(vec![("ok", Bool(false)), ("error", s(&format!("{} needs uid 0 (run it as root, through helperd)", req.verb)))]));
    }
    let (rtx, rrx) = mpsc::channel();
    if tx.send(Msg::Req(req, rtx)).is_err() {
        return;
    }
    let Ok(reply) = rrx.recv() else { return };
    let view = |id: &str| {
        let (vtx, vrx) = mpsc::channel();
        let _ = tx.send(Msg::View(id.into(), vtx));
        vrx.recv().ok().flatten().unwrap_or(Value::Null)
    };
    match reply {
        Reply::Now(v) => out(&mut w, &v),
        Reply::WaitUp { id, old_pid, probe, timeout_ms } => {
            let end = sys::now_ms() + timeout_ms;
            let dir = ctx.svc_dir(&id);
            let mut err = None;
            let mut n = 0u32;
            loop {
                let st = s6::read_status(&dir).unwrap_or_default();
                if st.up() && Some(st.pid) != old_pid && (!probe || st.ready) {
                    break;
                }
                // A stop by request of the same row ends this wait at once (Opus round 3, O-R6, 2026-12-14): helperd's
                // `app.stop` pre-empts an `app.start` that is waiting here for the ready probe (up to 60-120 s).
                n += 1;
                if n.is_multiple_of(5) && view(&id).field("userStopped").and_then(Value::as_bool) == Some(true) {
                    err = Some(format!("{id} was stopped by request while starting"));
                    break;
                }
                // A start clears the count, so a pause here means that it used up its tries (an app upgrade then goes back at
                // once, not after its whole timeout).
                let bo = Bo::read(&ctx, &id);
                let pauses = bo.pauses > 0 && matches!(bo.policy, Policy::Backoff { until } if until > sys::now_ms());
                if bo.policy == Policy::Failed || pauses {
                    err = Some(format!("{id} failed while starting"));
                    break;
                }
                if sys::now_ms() > end {
                    err = Some(format!("not ready within {}s", timeout_ms / 1000.0));
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let mut v = obj(vec![("ok", Bool(err.is_none())), ("child", view(&id))]);
            if let Some(e) = err {
                v.set("error", s(&e));
            }
            out(&mut w, &v);
        }
        Reply::WaitDown { id, timeout_ms, unsaved } => {
            let seen = wait_down(&ctx.svc_dir(&id), sys::now_ms() + timeout_ms);
            let (ok, down, err) = stop_reply(&id, seen, timeout_ms / 1000.0);
            let mut v = obj(vec![("ok", Bool(ok)), ("down", down), ("persisted", Bool(unsaved.is_none())), ("child", view(&id))]);
            if let Some(e) = err {
                v.set("error", s(&e));
            }
            if let Some(e) = unsaved {
                v.set("persistError", s(&e));
            }
            out(&mut w, &v);
        }
        Reply::Rerun { id, timeout_ms } => {
            let seen = wait_down(&ctx.svc_dir(&id), sys::now_ms() + timeout_ms);
            if seen != Down::Yes {
                let err = stop_reply(&id, seen, timeout_ms / 1000.0).2.unwrap_or_default();
                return out(&mut w, &obj(vec![("ok", Bool(false)), ("error", s(&err)), ("child", view(&id))]));
            }
            // `keep_stopped`: a stop that came in the meantime wins.
            let (rtx, rrx) = mpsc::channel();
            let _ = tx.send(Msg::Req(Request { verb: "start".into(), id: Some(id), timeout_s: 60.0, keep_stopped: true }, rtx));
            if let Ok(Reply::Now(v)) = rrx.recv() {
                out(&mut w, &v);
            }
        }
        Reply::Drain { steps, stuck } => {
            let mut rows = Vec::new();
            let mut all_ok = true;
            for (id, grace) in steps {
                let t0 = sys::now_ms();
                let (dtx, drx) = mpsc::channel();
                let asked = if tx.send(Msg::Down(id.clone(), dtx)).is_ok() { drx.recv().unwrap_or_else(|_| Err("the supervisor loop is gone".into())) } else { Err("the supervisor loop is gone".into()) };
                let (result, err) = match asked {
                    Ok(false) => ("already_down", None),
                    Ok(true) => {
                        let allowed = grace + DRAIN_MARGIN_S;
                        let seen = wait_down(&ctx.svc_dir(&id), t0 + allowed * 1000.0);
                        match seen {
                            Down::Yes => ("stopped", None),
                            Down::Running(_) => ("timeout", None),
                            Down::Unknown => ("error", stop_reply(&id, seen, allowed).2),
                        }
                    }
                    Err(e) => ("error", Some(e)),
                };
                all_ok &= result == "stopped" || result == "already_down";
                let mut r = obj(vec![("id", s(&id)), ("result", s(result)), ("ms", n((sys::now_ms() - t0).round()))]);
                if let Some(e) = err {
                    r.set("error", s(&e));
                }
                rows.push(r);
            }
            out(&mut w, &obj(vec![("ok", Bool(all_ok)), ("rows", Arr(rows)), ("cycle", Arr(stuck.iter().map(|x| s(x)).collect()))]));
        }
    }
}

/// The longest request line the control socket reads.
const LINE_LIMIT: u64 = 65_536;

pub fn cmd_daemon(ctx: Ctx) -> i32 {
    use std::os::unix::fs::PermissionsExt;
    // launchd never rotates its stdout/stderr files: cap them now and every 10 minutes (the paths come from the plist).
    bold_proto::logcap::start(|m| log(&m));
    for d in [ctx.sup(), ctx.files(), ctx.scan(), ctx.logs()] {
        if let Err(e) = std::fs::create_dir_all(&d) {
            logeln!("bold-sup: mkdir {}: {e}", d.display());
            return 78;
        }
    }
    let _ = std::fs::set_permissions(ctx.sup(), std::fs::Permissions::from_mode(0o700));
    if crate::client::ask(&ctx.sock(), r#"{"verb":"status"}"#, Duration::from_millis(1500), None).is_ok() {
        log(&format!("another supervisor answers on {}; exiting 0", ctx.sock().display()));
        return 0;
    }
    if ctx.sock().as_os_str().len() >= 100 {
        log(&format!("unix socket path too long for macOS (104 bytes): {}", ctx.sock().display()));
        return 78;
    }
    if !ctx.bin("s6-supervise").exists() {
        log(&format!("no {} (build it: vendor/s6/build.sh)", ctx.bin("s6-supervise").display()));
        return 78;
    }
    let (reg_text, reg) = match read_registry(&ctx) {
        Ok(r) => r,
        Err(e) => {
            log(&format!("no registry: {e}"));
            return 78;
        }
    };
    // SIGPIPE: a client that hung up must not kill Bold. The Rust runtime already sets it to
    // SIG_IGN before main (std's default on Unix), so the old signal(13, SIG_IGN) here was a no-op.
    // SIGTERM and SIGINT leave, SIGHUP reloads: the loop below reads the flags (bold-sys `caught`).
    for sig in [sys::SIGTERM, sys::SIGINT, sys::SIGHUP] {
        if let Err(e) = sys::catch(sig) {
            log(&format!("cannot catch signal {sig}: {}", std::io::Error::from_raw_os_error(e)));
        }
    }

    let now = sys::now_ms();
    let boot_at = match std::env::var("BOLD_TEST_BOOT_AT").ok().as_deref() {
        Some("now") => now,
        Some(v) => v.parse().unwrap_or(now),
        None => sys::boot_time_ms().unwrap_or(now),
    };
    // A damaged state.json is kept for a person to read: the next save would write over it.
    let (persist, damaged) = match Persist::read(&ctx) {
        Ok(p) => (p, None),
        Err(e) => {
            let (from, to) = (ctx.sup().join("state.json"), ctx.sup().join("state.json.bad"));
            let kept = std::fs::rename(from, to).map_or_else(|x| format!("not kept: {x}"), |()| "kept as state.json.bad".into());
            (Persist::default(), Some(format!("state.json not read: {e} ({kept}); an app that was stopped by request starts again")))
        }
    };
    let mut d = Daemon::new(&ctx, Box::new(S6Keeper::new(&ctx.scan(), &ctx.s6bin)), (reg_text, reg), persist, boot_at);
    // The disk before the first save, as in every guard tick: on a full disk the ballast goes now, so the files of the
    // start (the registry copy, the service dirs, s6's status files, the socket) have room.
    if let Some(c) = d.ballast.tick() {
        d.ballast_event(&c, None);
    }
    if let Some(m) = damaged {
        log(&m);
        d.event("sup.persist.failed", bold_proto::Sev::Error, &m, obj(vec![]));
    }
    if let Some(id) = thaw_paused(&ctx) {
        log(&format!("{id}: it was frozen by a pause test when the supervisor last ran; sent SIGCONT"));
        d.event("guard.write.thaw", bold_proto::Sev::Warn, &format!("{id}: thawed at supervisor start (a pause test was in flight)"), obj(vec![("row", s(&id))]));
    }
    // Stops and starts by request that state.json never got (the supervisor died first): replay them, then save.
    let replayed = state::replay_stop_log(&ctx, &mut d.persist);
    if replayed > 0 {
        log(&format!("stops.log: {replayed} stop/start by request replayed (state.json had not saved them)"));
        d.save_persist();
    }
    if d.persist.end_drain_after_reboot(&d.boot) {
        d.save_persist();
        log("a drain from an earlier boot is over: its rows start again");
    }
    let mine = d.reg.mine(&ctx.tree);
    log(&format!("start: tree {}, {} sup child(ren): {}; keeper {}; state {}", ctx.tree, mine.len(),
        mine.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", "), d.keeper.backend(), ctx.state.display()));
    let stale = svcdir::stale_dirs(&ctx, &mine.iter().map(|r| r.id.clone()).collect::<Vec<_>>());
    for x in &stale {
        log(&format!("{x}: service dir has no sup row; releasing it"));
    }
    if !stale.is_empty() {
        d.retire_rows(&stale);
    }
    for r in &mine {
        if let Some(bo) = crate::backoff::tried_again(&Bo::read(&ctx, &r.id), r.is_server() && !r.on_demand(), sys::now_ms()) {
            bo.write(&ctx, &r.id);
            log(&format!("{}: it was failed; it is tried again", r.id));
        }
    }
    d.install_rows();

    let _ = std::fs::remove_file(ctx.sock());
    let listener = match UnixListener::bind(ctx.sock()) {
        Ok(l) => l,
        Err(e) => {
            log(&format!("bind {}: {e}", ctx.sock().display()));
            return 70;
        }
    };
    let _ = std::fs::set_permissions(ctx.sock(), std::fs::Permissions::from_mode(0o600));
    // Mode 0600 keeps other logins out; uid 0 connects regardless of the mode. Which peers may CHANGE state is
    // `Control::allows`, checked per request in `conn`: only root, when the daemon runs as the rows' uid
    // (`--svc-uid`, the appliance's `_boldsvc`; helperd is root). Until 2026-12-14 that uid came from a name
    // lookup of `_boldsvc`; now the plist passes it (docs/parts/profiles.md, seam A).
    let control = Control::detect(sys::uid(), ctx.svc_uid, std::env::var_os("BOLD_TEST_ROOT_ONLY").is_some());
    log(&format!(
        "control socket: {} (--svc-uid {})",
        if control.root_only { "root only for changing verbs" } else { "the owner and root may change state (a personal tree)" },
        ctx.svc_uid.map_or_else(|| "absent".to_string(), |u| u.to_string())
    ));
    let (tx, rx) = mpsc::channel::<Msg>();
    {
        let tx = tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            // At most CONN_MAX connections at once (each is a thread). The socket is 0600 `_boldsvc`, the uid
            // the workloads share, so a workload could open thousands; one over the cap is closed at once.
            let open = Arc::new(AtomicUsize::new(0));
            for st in listener.incoming() {
                let Ok(st) = st else {
                    // It can last (no free descriptor): do not spin.
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                let Some(place) = Place::take(&open) else { continue };
                let (tx, ctx) = (tx.clone(), ctx.clone());
                let run = move || {
                    let _place = place;
                    conn(st, tx, ctx, control);
                };
                // A thread that the system refuses closes this connection only; the socket goes on.
                if let Err(e) = std::thread::Builder::new().name("conn".into()).spawn(run) {
                    log(&format!("control socket: a connection was dropped, no thread for it: {e}"));
                }
            }
        });
    }
    // Give fresh supervisors a moment to open their control FIFOs before the first plan.
    std::thread::sleep(Duration::from_millis(300));
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Msg::Req(req, rtx)) => {
                let r = d.handle(&req);
                let _ = rtx.send(r);
            }
            Ok(Msg::View(id, vtx)) => {
                let _ = vtx.send(d.facts_view(&id));
            }
            Ok(Msg::Down(id, dtx)) => {
                let _ = dtx.send(d.drain_one(&id));
            }
            Err(_) => {}
        }
        if sys::caught(sys::SIGTERM) || sys::caught(sys::SIGINT) {
            d.leave(143);
        }
        if sys::caught(sys::SIGHUP) {
            log("SIGHUP: reload");
            d.reload();
        }
        if let Some((at, code)) = d.exit_at {
            if sys::now_ms() >= at {
                d.leave(code);
            }
            continue;
        }
        for line in d.keeper.tick() {
            log(&line);
        }
        let now = sys::now_ms();
        let due: Vec<String> = d.kids.iter().filter(|(_, k)| k.next_at.is_some_and(|t| t <= now)).map(|(id, _)| id.clone()).collect();
        for id in due {
            let _ = d.fire(&id, false);
        }
        if d.last_tick.fire(sys::mono_ms(), d.tick_ms) {
            d.retry_retiring();
            d.tick();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn health_failures_count_in_a_row_and_for_one_process() {
        let mut h = Health::new();
        assert_eq!([h.count(7, false), h.count(7, false)], [1, 2]);
        assert_eq!(h.count(8, false), 1, "a new process starts from 0");
        assert_eq!([h.count(8, true), h.count(8, false)], [0, 1]);
    }

    /// Review rounds 2 and 3: a row that put a link (symbolic or hard) or a FIFO in place of its idle clock made
    /// `ensure` truncate the link's target or hang. Nothing is truncated now; a link or a FIFO is left alone, at once.
    #[test]
    fn the_idle_clock_is_never_written_through_a_link() {
        let d = std::env::temp_dir().join(format!("bold-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let other = d.join("other-app-file");
        std::fs::write(&other, "keep").unwrap();
        let clock = d.join("a.last-used");
        std::os::unix::fs::symlink(&other, &clock).unwrap();
        assert!(touch_idle_clock(&clock).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
        std::fs::remove_file(&clock).unwrap();
        std::fs::hard_link(&other, &clock).unwrap();
        let before = std::fs::metadata(&other).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(touch_idle_clock(&clock).is_err(), "a hard link");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
        assert_eq!(std::fs::metadata(&other).unwrap().modified().unwrap(), before);
        std::fs::remove_file(&clock).unwrap();
        let fifo = std::process::Command::new("/usr/bin/mkfifo").arg(&clock).status().unwrap();
        assert!(fifo.success());
        let t = std::time::Instant::now();
        assert!(touch_idle_clock(&clock).is_err(), "a FIFO");
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        std::fs::remove_file(&clock).unwrap();
        touch_idle_clock(&clock).unwrap();
        assert!(std::fs::symlink_metadata(&clock).unwrap().is_file(), "a missing clock is made");
        // A clock with bytes keeps them: only the mtime moves.
        std::fs::write(&clock, "x").unwrap();
        touch_idle_clock(&clock).unwrap();
        assert_eq!(std::fs::read_to_string(&clock).unwrap(), "x");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cadence_fires_every_period_on_the_clock_it_is_given() {
        let mut c = Cadence::from(1000.0);
        assert!(!c.fire(1500.0, 2000.0));
        assert!(c.fire(3000.0, 2000.0));
        assert!(!c.fire(4999.0, 2000.0));
        assert!(c.fire(5000.0, 2000.0));
        assert!(Cadence::due_at_once().fire(0.0, 2000.0), "the first tick is due at once");
    }

    #[test]
    fn a_wall_clock_step_back_freezes_the_old_cadence_but_not_the_monotonic_one() {
        // The wall clock steps back 100 s between two ticks; the monotonic clock goes on 2 s.
        let (wall0, wall1, mono0, mono1) = (1_000_000.0_f64, 900_000.0_f64, 5_000.0_f64, 7_000.0_f64);
        assert!(wall1 - wall0 < 2000.0, "negative control: the old test `now - last >= every` on the wall clock is false for 100 s");
        let mut c = Cadence::from(mono0);
        assert!(c.fire(mono1, 2000.0), "on the monotonic clock the tick still fires");
        // And the real clock never goes back.
        let a = crate::sys::mono_ms();
        assert!(crate::sys::mono_ms() >= a);
    }

    /// Review round 4 (Astra #14, 2026-12-14): pressure holds a row down, the owner stops it, pressure clears. The row
    /// stays stopped. The same for each other reason: the end of one does not hide another.
    #[test]
    fn a_row_is_down_while_one_reason_is_left() {
        use super::{Bo, DownBy, HoldBy, Policy, StopBy};
        let (ok, failed, held) = (Bo::default(), Bo { policy: Policy::Failed, ..Bo::default() }, Bo { policy: Policy::Held(HoldBy::Record), ..Bo::default() });
        assert_eq!(DownBy::first(None, false, false, &ok), None, "negative control: nothing holds it, it may run");
        assert_eq!(DownBy::first(Some(StopBy::Owner), false, false, &ok), Some(DownBy::Owner));
        assert_eq!(DownBy::first(Some(StopBy::Drain), true, true, &held), Some(DownBy::Drain));
        assert_eq!(DownBy::first(None, true, true, &ok), Some(DownBy::WriteBudget), "shed and over its write budget: the restore does not start it");
        assert_eq!(DownBy::first(None, false, true, &held), Some(DownBy::Shed), "nor does the end of the write stop or of the hold");
        assert_eq!(DownBy::first(None, false, false, &failed), Some(DownBy::Failed));
        assert!(!DownBy::Failed.ends_slots(), "a health report that gave up runs again (2026-12-23)");
        assert!([DownBy::Owner, DownBy::Drain, DownBy::WriteBudget, DownBy::Shed, DownBy::MemoryHold].into_iter().all(DownBy::ends_slots));
        assert_eq!(DownBy::first(None, false, false, &held), Some(DownBy::MemoryHold));
    }

    /// A row is down only when its status was read (Astra #26, 2026-12-14). Until 2026-12-22 a drain had its own wait, which
    /// answered `stopped` for a row with no readable status.
    #[test]
    fn a_wait_for_a_stop_does_not_take_an_unreadable_status_for_down() {
        use super::{s6, wait_down, Down};
        let d = std::env::temp_dir().join(format!("bold-waitdown-{}", std::process::id()));
        std::fs::create_dir_all(d.join("supervise")).unwrap();
        let end = || crate::sys::now_ms() + 150.0;
        let t = std::time::Instant::now();
        assert_eq!(wait_down(&d, end()), Down::Unknown, "no status file");
        assert!(!s6::has_status(&d), "a drain takes a row that never had a supervisor for down");
        assert!(t.elapsed().as_millis() >= 100, "it waits for a readable one");
        std::fs::write(d.join("supervise/status"), [0u8; 10]).unwrap();
        assert_eq!(wait_down(&d, end()), Down::Unknown, "a status file that was cut short");
        assert!(s6::has_status(&d), "it may run");
        std::fs::write(d.join("supervise/status"), [0u8; 35]).unwrap();
        assert_eq!(wait_down(&d, end()), Down::Yes, "negative control: a readable status with no process");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Review round 4 (Astra #24, 2026-12-14): a removed row whose release failed stays in the book (kept, retried) and
    /// finishes only once a release round no longer lists it. Red on the old code, which finished every removed row
    /// whatever the release said.
    #[test]
    fn a_removed_row_whose_release_failed_is_kept_until_it_goes() {
        let r = super::Retiring { main: 42, main_start: Some(1), members: 2, grace_ms: 7000, since: 5.0, error: String::new(), tries: 0 };
        let mut book = super::RetireBook::default();
        let failed = vec![("slow".to_string(), "its s6-supervise did not exit within 3000 ms".to_string())];
        let (done, newly) = book.settle(vec![("slow".into(), r.clone()), ("quick".into(), r.clone())], &failed);
        assert_eq!(done.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), vec!["quick"], "negative control: a released row finishes at once");
        assert_eq!(newly, vec!["slow".to_string()]);
        assert!(book.rows.contains_key("slow"), "a failed release is not forgotten");
        assert_eq!((book.rows["slow"].tries, book.rows["slow"].since), (1, 5.0));
        // A second failure: still kept, not "new" again (one pending event per row).
        let again: Vec<_> = book.rows.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let (done, newly) = book.settle(again, &failed);
        assert!(done.is_empty() && newly.is_empty() && book.rows["slow"].tries == 2);
        // The supervisor exits: done, and the book is empty.
        let again: Vec<_> = book.rows.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let (done, _) = book.settle(again, &[]);
        assert_eq!((done.len(), done[0].1.tries), (1, 2));
        assert!(book.rows.is_empty());
    }

    /// What a fake keeper shows and what it was sent, in order.
    #[derive(Default)]
    struct World {
        status: BTreeMap<String, s6::SvStatus>,
        sent: Vec<String>,
        once_fails: bool,
        release_waits_ms: Vec<u64>,
        no_pair: bool,
    }
    struct Fake(Rc<RefCell<World>>);
    impl Fake {
        fn send(&self, what: &str, id: &str) -> Result<(), String> {
            self.0.borrow_mut().sent.push(format!("{what} {id}"));
            Ok(())
        }
    }
    impl Keeper for Fake {
        fn backend(&self) -> &'static str {
            "fake"
        }
        fn keep(&mut self, id: &str, _: bool) -> Result<Kept, String> {
            if self.0.borrow().no_pair {
                return Err("no pipe".into());
            }
            Ok(if self.status(id).is_some() { Kept::Adopted } else { Kept::Spawned })
        }
        fn tick(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn up(&self, id: &str) -> Result<(), String> {
            self.send("up", id)
        }
        fn down(&self, id: &str) -> Result<(), String> {
            self.send("down", id)
        }
        fn once(&self, id: &str) -> Result<(), String> {
            if self.0.borrow().once_fails {
                return Err("no s6-supervise".into());
            }
            self.send("once", id)
        }
        fn restart(&self, id: &str) -> Result<(), String> {
            self.send("restart", id)
        }
        fn status(&self, id: &str) -> Option<s6::SvStatus> {
            self.0.borrow().status.get(id).copied()
        }
        fn is_kept(&self, _: &str) -> bool {
            !self.0.borrow().no_pair
        }
        fn release_all(&mut self, _: &[String], wait_ms: u64, _: bool) -> Vec<(String, String)> {
            self.0.borrow_mut().release_waits_ms.push(wait_ms);
            Vec::new()
        }
        fn counts(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
            Default::default()
        }
    }

    /// A daemon on a temp folder and a fake keeper, with the rows of `rows` (JSON, without the common fields).
    struct Rig {
        d: Daemon,
        w: Rc<RefCell<World>>,
        dir: std::path::PathBuf,
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    impl Rig {
        fn doc(rows: &[&str]) -> String {
            let rows: Vec<String> = rows.iter().map(|r| format!(r#"{{"managed":"sup","expect":"up","run":["/usr/bin/true"],{r}}}"#)).collect();
            format!(r#"{{"format":1,"rows":[{}]}}"#, rows.join(","))
        }
        fn new(name: &str, rows: &[&str]) -> Rig {
            let dir = std::env::temp_dir().join(format!("bold-rig-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let ctx = Ctx { tree: "bold".into(), state: dir.join("state"), root: dir.clone(), s6bin: "/nonexistent".into(), exe: "/x/bold".into(), registry_json: Some(dir.join("doc.json")), namespace: "co.boldos.test".into(), svc_uid: None };
            for d in [ctx.sup(), ctx.files(), ctx.scan(), ctx.logs()] {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(dir.join("doc.json"), Rig::doc(rows)).unwrap();
            let w = Rc::new(RefCell::new(World::default()));
            Rig { d: Rig::daemon(&ctx, &w), w, dir }
        }
        fn daemon(ctx: &Ctx, w: &Rc<RefCell<World>>) -> Daemon {
            let reg = super::read_registry(ctx).unwrap();
            assert_eq!(reg.1.errors, Vec::<String>::new());
            let mut d = Daemon::new(ctx, Box::new(Fake(w.clone())), reg, Persist::default(), 0.0);
            d.launchd = (crate::sys::now_ms(), HashSet::new());
            d.install_rows();
            assert_eq!(d.unwritten, None);
            d
        }
        fn show(&self, id: &str, pid: i32, want_up: bool) {
            self.w.borrow_mut().status.insert(id.into(), s6::SvStatus { pid, want_up, ..Default::default() });
        }
        fn sent(&self) -> Vec<String> {
            std::mem::take(&mut self.w.borrow_mut().sent)
        }
        fn handle(&mut self, verb: &str, id: &str) -> Reply {
            self.d.handle(&Request { verb: verb.into(), id: Some(id.into()), timeout_s: 60.0, keep_stopped: false })
        }
        /// The answer of a verb that does not wait.
        fn now(&mut self, verb: &str, id: &str) -> Value {
            match self.handle(verb, id) {
                Reply::Now(v) => v,
                _ => panic!("{verb} {id} waits"),
            }
        }
        /// One request over a socket, with this thread as the supervisor's loop. A row that is sent `down` is down at once.
        fn ask(&mut self, line: &str) -> Value {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(format!("{line}\n").as_bytes()).unwrap();
            let (tx, rx) = mpsc::channel();
            let (ctx, control) = (self.d.ctx.clone(), Control { own_uid: crate::sys::uid(), root_only: false });
            let t = std::thread::spawn(move || super::conn(server, tx, ctx, control));
            while let Ok(m) = rx.recv() {
                match m {
                    Msg::Req(r, to) => drop(to.send(self.d.handle(&r))),
                    Msg::View(id, to) => drop(to.send(self.d.facts_view(&id))),
                    Msg::Down(id, to) => drop(to.send(self.d.drain_one(&id))),
                }
                let down: Vec<String> = self.w.borrow().sent.iter().filter_map(|x| x.strip_prefix("down ").map(String::from)).collect();
                for id in down {
                    self.show(&id, 0, false);
                    let sup = self.d.ctx.svc_dir(&id).join("supervise");
                    std::fs::create_dir_all(&sup).unwrap();
                    std::fs::write(sup.join("status"), [0u8; 35]).unwrap();
                }
            }
            t.join().unwrap();
            let mut answer = String::new();
            BufReader::new(client).read_line(&mut answer).unwrap();
            json::parse(&answer).unwrap()
        }
    }
    fn ok(v: &Value) -> bool {
        v.field("ok").and_then(Value::as_bool).unwrap()
    }
    /// A catchUp calendar timer `t` whose one slot of the day is hours from now.
    fn far_slot(extra: &str) -> String {
        let hour = (crate::sys::local_tm((crate::sys::now_ms() / 1000.0) as i64).hour + 6) % 24;
        format!(r#""id":"t","kind":"timer","schedule":{{"at":[{{"Hour":{hour},"Minute":0}}],"jitterS":0,"catchUp":true}}{extra}"#)
    }
    const DAY_MS: f64 = 86_400_000.0;
    const HOUR_MS: f64 = 3_600_000.0;

    #[test]
    fn a_row_that_got_no_supervisor_is_tried_again_each_tick() {
        let (a, b) = (r#""id":"a","kind":"server""#, r#""id":"b","kind":"server""#);
        let mut r = Rig::new("no-pair", &[a]);
        r.w.borrow_mut().no_pair = true;
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[a, b])).unwrap();
        assert!(ok(&r.d.reload()));
        assert!(!r.d.kids.contains_key("b") && r.d.unwritten.as_ref().is_some_and(|e| e.contains("b: keeper: no pipe")), "{:?}", r.d.unwritten);
        r.w.borrow_mut().no_pair = false;
        r.d.install_rows(); // as the next tick does
        assert!(r.d.kids.contains_key("b"));
        assert_eq!(r.d.unwritten, None);
    }

    /// A full disk at the start: the registry copy is the old one, and `bold run` would start a changed row from it.
    #[test]
    fn a_changed_row_does_not_start_from_the_old_registry_copy() {
        use std::os::unix::fs::PermissionsExt;
        let row = |id: &str, v: u16| format!(r#""id":"{id}","kind":"server","env":{{"V":"{v}"}}"#);
        let limit = |v: u16| format!(r#""id":"limit","kind":"server","stopGraceS":{v}"#);
        let mut r = Rig::new("old-copy", &[&row("same", 1), &row("changed", 1), &row("live", 1), &limit(5)]);
        r.show("live", 4242, true);
        r.show("changed", 0, true); // its supervisor is there, the service is down
        let ctx = r.d.ctx.clone();
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[&row("same", 1), &row("changed", 2), &row("live", 2), &row("new", 1), &limit(6)])).unwrap();
        // Each write of the copy fails: its folder takes no new file (run as root, this test fails).
        let mode = |m: u32| std::fs::set_permissions(ctx.sup(), std::fs::Permissions::from_mode(m)).unwrap();
        r.d = Daemon::new(&ctx, Box::new(Fake(r.w.clone())), super::read_registry(&ctx).unwrap(), Persist::default(), 0.0);
        r.d.launchd = (crate::sys::now_ms(), HashSet::new());
        mode(0o555);
        r.d.install_rows();
        mode(0o755);
        let kept = |d: &Daemon| { let mut k: Vec<String> = d.kids.keys().cloned().collect(); k.sort(); k };
        assert_eq!(kept(&r.d), ["limit", "live", "same"], "{:?}", r.d.unwritten);
        let why = r.d.unwritten.clone().unwrap();
        assert!(["registry.json", "changed: ", "new: "].iter().all(|x| why.contains(x)) && !why.contains("same: "), "{why}");
        // What comes after a row that waits is not started before it, although it has no probe.
        let after = ["changed".to_string(), "elsewhere".to_string()];
        assert_eq!(r.d.deps_blocked(&after, DEP_PROBE_WAIT).not_ready, ["changed"]);
        // One that could not be taken in, but runs from before, holds nothing back.
        let live = r.d.kids.remove("live").unwrap();
        assert!(r.d.deps_blocked(&["live".to_string()], DEP_PROBE_WAIT).not_ready.is_empty());
        r.d.kids.insert("live".into(), live);
        r.d.install_rows(); // the next tick, with room
        assert_eq!(kept(&r.d), ["changed", "limit", "live", "new", "same"]);
        assert_eq!(r.d.unwritten, None);
    }

    /// `kern.boottime` moves with the wall clock, so the uptime of a sample needs the boot time of the same moment.
    #[test]
    fn a_disk_sample_reads_the_boot_time_again() {
        let mut r = Rig::new("wear-boot", &[]);
        r.d.wear_worker = crate::slow::WearWorker::new("/usr/bin/true".into(), "/usr/bin/true".into(), None);
        let boot = crate::sys::boot_time_ms().unwrap();
        r.d.wear_boot.at_ms = boot - DAY_MS; // the clock was stepped a day forward since the start
        let id = r.d.wear_boot.id.clone();
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while (r.d.wear_boot.at_ms - boot).abs() > 5000.0 && std::time::Instant::now() < end {
            r.d.wear_tick(crate::sys::now_ms());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!((r.d.wear_boot.at_ms - boot).abs() <= 5000.0, "{} is not {boot}", r.d.wear_boot.at_ms);
        assert_eq!(r.d.wear_boot.id, id, "the same boot");
    }

    #[test]
    fn a_reload_that_makes_a_server_a_timer_stops_the_server() {
        let server = r#""id":"x","kind":"server","schedule":{"every":3600}"#;
        let timer = r#""id":"x","kind":"timer","schedule":{"every":3600}"#;
        let mut r = Rig::new("to-timer", &[server]);
        r.show("x", 4242, true);
        assert!(ok(&r.d.reload()));
        assert_eq!(r.sent(), Vec::<String>::new(), "negative control: the same row is left alone");
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[timer])).unwrap();
        assert!(ok(&r.d.reload()));
        assert_eq!(r.sent(), ["down x"], "s6 does not want it up any more");
        assert_eq!(state::take_intent(&r.d.ctx, "x", crate::sys::now_ms(), 30.0).as_deref(), Some("restart"), "its exit is not a failure");
        assert!(r.d.kids["x"].next_at.is_some(), "it waits for its slot");
        assert!(ok(&r.d.reload()));
        assert_eq!(r.sent(), Vec::<String>::new(), "once");
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[server])).unwrap();
        assert!(ok(&r.d.reload()));
        assert_eq!(r.d.kids["x"].next_at, None, "a server has no slot");
    }

    #[test]
    fn a_daemon_start_stops_the_server_of_a_row_that_is_a_timer_now() {
        let mut r = Rig::new("to-timer-start", &[r#""id":"x","kind":"server""#]);
        r.show("x", 4242, true);
        r.d = Rig::daemon(&r.d.ctx, &r.w);
        assert_eq!(r.sent(), Vec::<String>::new(), "negative control: an adopted server is left alone");
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[r#""id":"x","kind":"timer","schedule":{"every":3600}"#])).unwrap();
        r.d = Rig::daemon(&r.d.ctx, &r.w);
        assert_eq!(r.sent(), ["down x"], "s6 does not want it up any more");
        assert_eq!(state::take_intent(&r.d.ctx, "x", crate::sys::now_ms(), 30.0).as_deref(), Some("restart"), "its exit is not a failure");
        r.show("x", 4242, false);
        r.d = Rig::daemon(&r.d.ctx, &r.w);
        assert_eq!(r.sent(), Vec::<String>::new(), "negative control: a timer's own run goes on");
    }

    #[test]
    fn a_catch_up_run_waits_for_its_after_row() {
        let t = far_slot(r#","after":["db"]"#);
        let mut r = Rig::new("catch-up", &[r#""id":"db","kind":"server""#, &t]);
        r.d.persist.last_runs.insert("t".into(), crate::sys::now_ms() - 2.0 * DAY_MS);
        r.show("db", 0, false);
        let soon = |r: &Rig| r.d.kids["t"].next_at.unwrap() < crate::sys::now_ms() + HOUR_MS;
        assert!(r.d.fire("t", false).is_err());
        assert!(soon(&r), "the missed slot is tried again soon");
        r.d.launchd.1.insert("co.boldos.test.t".into());
        r.show("db", 4242, true);
        assert!(r.d.fire("t", false).is_err());
        assert!(soon(&r), "also when launchd still has the label");
        r.d.launchd.1.clear();
        r.d.fire("t", false).unwrap();
        assert_eq!(r.sent(), ["once t"]);
        assert!(!soon(&r), "it ran: the next slot is the normal one");
        r.show("db", 0, false);
        assert!(r.d.fire("t", false).is_err());
        assert!(!soon(&r), "negative control: with no missed slot a skip waits for the next slot");
    }

    #[test]
    fn a_drain_leaves_a_row_that_was_freed_while_it_ran() {
        let mut r = Rig::new("drain", &[r#""id":"a","kind":"server""#, r#""id":"b","kind":"server""#]);
        r.show("a", 4242, true);
        r.show("b", 4243, true);
        assert!(matches!(r.handle("drain", ""), Reply::Drain { .. }));
        assert_eq!(r.d.drain_one("a"), Ok(true), "negative control: a row that the drain holds is stopped");
        r.d.persist.end_drain();
        assert!(r.d.drain_one("b").is_err(), "the answer does not say that it is down");
        assert_eq!(r.sent(), ["down a"]);
    }

    #[test]
    fn a_reload_that_replaces_the_last_drained_row_keeps_the_drain() {
        let mut r = Rig::new("drain-reload", &[r#""id":"a","kind":"server""#]);
        assert!(matches!(r.handle("drain", ""), Reply::Drain { .. }));
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[r#""id":"b","kind":"server""#])).unwrap();
        assert!(ok(&r.d.reload()));
        assert_eq!((r.d.persist.stop_of("a"), r.d.persist.stop_of("b")), (None, Some(StopBy::Drain)), "the new row joins the drain");
        assert!(ok(&r.now("undrain", "")));
        assert_eq!((r.d.persist.drained_at(), r.d.persist.stop_of("b")), (None, None), "negative control: undrain frees it");
    }

    #[test]
    fn a_shutdown_waits_the_longest_stop_grace() {
        let wait = |name: &str, rows: &[&str]| {
            let mut r = Rig::new(name, rows);
            assert!(ok(&r.now("shutdown", "")));
            let w = r.w.borrow().release_waits_ms.clone();
            w
        };
        assert_eq!(wait("down-1", &[r#""id":"a","kind":"server","stopGraceS":5"#, r#""id":"b","kind":"server","stopGraceS":40"#]), [55_000]);
        assert_eq!(wait("down-2", &[r#""id":"a","kind":"server","stopGraceS":1"#]), [20_000]);
        assert_eq!(wait("down-3", &[r#""id":"a","kind":"server","stopGraceS":4000"#]), [100_000], "below the client's limit");
    }

    #[test]
    fn ensure_does_not_lift_a_stop() {
        let mut r = Rig::new("ensure", &[r#""id":"a","kind":"server""#]);
        r.show("a", 0, false);
        r.handle("stop", "a");
        r.sent();
        let refused = |r: &mut Rig| matches!(r.handle("ensure", "a"), Reply::Now(v) if !ok(&v) && v.str_of("error").is_some());
        assert!(refused(&mut r));
        assert_eq!((r.d.persist.stop_of("a"), r.sent().len()), (Some(StopBy::Owner), 0));
        assert!(matches!(r.handle("start", "a"), Reply::WaitUp { .. }), "a start lifts it");
        assert_eq!((r.d.persist.stop_of("a"), r.sent()), (None, vec!["up a".to_string()]));
        r.d.guard.shed.push(crate::guard::Shed { id: "a".into(), at: 0.0, level: 2, footprint: 0 });
        assert!(refused(&mut r) && r.d.guard.is_shed("a"), "a shed row waits for the memory");
        r.d.guard.shed.clear();
        r.d.guard.book.rows.entry("a".into()).or_default().stopped = true;
        assert!(refused(&mut r) && r.d.guard.book.rows["a"].stopped, "a write-budget stop holds");
        r.d.guard.book.rows.clear();
        assert_eq!(r.sent(), Vec::<String>::new());
        assert!(matches!(r.handle("ensure", "a"), Reply::WaitUp { .. }), "negative control: nothing holds it");
        assert_eq!(r.sent(), ["up a"]);
    }

    #[test]
    fn a_restart_of_a_timer_ends_its_run_and_starts_another() {
        let mut r = Rig::new("rerun", &[r#""id":"t","kind":"timer","schedule":{"every":3600}"#]);
        r.show("t", 4242, false);
        assert!(ok(&r.ask(r#"{"verb":"start","id":"t"}"#)));
        assert_eq!(r.sent(), Vec::<String>::new(), "negative control: a start leaves the run alone");
        assert!(ok(&r.ask(r#"{"verb":"restart","id":"t"}"#)));
        assert_eq!(r.sent(), ["down t", "once t"]);
    }

    #[test]
    fn a_start_in_the_stop_grace_waits_for_a_new_process() {
        let mut r = Rig::new("grace", &[r#""id":"a","kind":"server","onDemand":{"idleMin":5}"#]);
        r.show("a", 4242, true);
        assert!(matches!(r.handle("ensure", "a"), Reply::WaitUp { old_pid: None, .. }));
        assert_eq!(r.sent(), Vec::<String>::new(), "negative control: it runs, and nothing is sent");
        r.show("a", 4242, false);
        for verb in ["ensure", "start"] {
            assert!(matches!(r.handle(verb, "a"), Reply::WaitUp { old_pid: Some(4242), .. }), "{verb}: the process that ends is not the answer");
            assert_eq!(r.sent(), ["up a"]);
        }
    }

    #[test]
    fn a_start_of_an_idle_row_keeps_it_up() {
        let mut r = Rig::new("idle", &[r#""id":"a","kind":"server","onDemand":{"idleMin":5}"#]);
        for verb in ["ensure", "start", "restart"] {
            r.show("a", 4242, true);
            let clock = std::fs::File::create(r.d.ctx.file("a", "last-used")).unwrap();
            clock.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
            r.d.tick();
            assert_eq!(r.sent(), ["down a"], "negative control: an idle row is stopped");
            r.show("a", 4242, false);
            r.handle(verb, "a");
            assert_eq!(r.sent()[0], "up a", "{verb}");
            r.show("a", 4242, true);
            r.d.tick();
            assert_eq!(r.sent(), Vec::<String>::new(), "{verb}: the next tick does not stop it again");
        }
    }

    /// A pause test takes about 100 s, so it can end on the day after the bytes that asked for it.
    #[test]
    fn a_pause_test_from_the_day_before_does_not_stop_the_row() {
        let mut r = Rig::new("pause-day", &[r#""id":"a","kind":"server""#]);
        // The verdict is read before the book turns to the new day, so the book can still have the day of the test.
        for (day, book, sent) in [(9, 10, vec![]), (9, 9, vec![]), (10, 10, vec!["down a".to_string()])] {
            r.d.guard.book.day = book;
            r.d.guard.book.rows.entry("a".into()).or_default();
            let (tx, rx) = mpsc::channel();
            tx.send(PauseMsg::Done(crate::guard::PauseVerdict::Writer)).unwrap();
            r.d.pause = Some(PauseJob { id: "a".into(), day, rx });
            r.d.poll_pause(10.0 * DAY_MS);
            assert!(r.d.pause.is_none());
            assert_eq!((r.sent(), r.d.guard.book.rows["a"].stopped), (sent, day == 10), "day {day}, book {book}");
        }
    }

    #[test]
    fn a_reply_to_a_peer_that_does_not_read_ends_at_its_deadline() {
        let big = obj(vec![("x", s(&"y".repeat(4 << 20)))]);
        let (mut w, peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let sent = super::send_reply(&mut w, &big, Duration::from_millis(200));
            let _ = tx.send(sent.is_ok());
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(20)), Ok(false), "the thread is free again");
        drop(peer);
        let (mut w, peer) = UnixStream::pair().unwrap();
        super::send_reply(&mut w, &obj(vec![("ok", Bool(true))]), Duration::from_secs(10)).unwrap();
        let mut line = String::new();
        BufReader::new(peer).read_line(&mut line).unwrap();
        assert!(ok(&json::parse(&line).unwrap()), "negative control: {line}");
    }

    #[test]
    fn a_reload_of_an_unreadable_registry_is_refused() {
        let mut r = Rig::new("bad-doc", &[r#""id":"a","kind":"server""#]);
        std::fs::write(r.dir.join("doc.json"), "{ not json").unwrap();
        let v = r.d.reload();
        assert!(!ok(&v) && v.str_of("error").is_some(), "{v:?}");
        assert!(r.d.kids.contains_key("a"), "the old rows stay");
        assert!(super::read_registry(&r.d.ctx).is_ok(), "a start still takes the copy");
        std::fs::write(r.dir.join("doc.json"), Rig::doc(&[r#""id":"b","kind":"server""#])).unwrap();
        assert!(ok(&r.d.reload()), "negative control");
        assert!(r.d.kids.contains_key("b"));
    }

    #[test]
    fn a_slow_ready_probe_of_an_outside_row_does_not_hold_the_loop() {
        let t = far_slot(r#","after":["out"]"#);
        let out = |cmd: &str| format!(r#""id":"out","kind":"server","outside":"elsewhere","ready":{{"cmd":{cmd}}}"#);
        let mut r = Rig::new("outside", &[&out(r#"["/bin/sleep","1"]"#), &t]);
        let after = ["out".to_string()];
        let t0 = std::time::Instant::now();
        let deps = r.d.deps_blocked(&after, DEP_PROBE_WAIT);
        assert_eq!((deps.not_ready, deps.asked), (vec![], vec!["out".to_string()]));
        assert!(r.d.fire("t", false).is_err(), "the slot waits for the answer");
        assert!(r.d.kids["t"].next_at.unwrap() <= crate::sys::now_ms(), "and asks again in the next pass");
        assert!(t0.elapsed() < Duration::from_millis(900), "{:?}", t0.elapsed());
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while r.d.fire("t", false).is_err() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(r.sent(), ["once t"], "the answer came: ready");
        // A probe that says no: the slot is skipped, as for a row of this tree.
        let mut r = Rig::new("outside-no", &[&out(r#"["/usr/bin/false"]"#), &t]);
        let deps = r.d.deps_blocked(&after, Duration::from_secs(20));
        assert_eq!((deps.not_ready, deps.asked), (vec!["out".to_string()], vec![]));
    }

    #[test]
    fn a_slot_counts_as_run_only_when_the_run_was_sent() {
        let mut r = Rig::new("slot", &[&far_slot("")]);
        let last = crate::sys::now_ms() - 2.0 * DAY_MS;
        r.d.persist.last_runs.insert("t".into(), last);
        r.w.borrow_mut().once_fails = true;
        assert!(r.d.fire("t", false).is_err());
        assert_eq!(r.d.persist.last_runs["t"], last, "it did not run");
        assert!(r.d.kids["t"].next_at.unwrap() < crate::sys::now_ms() + HOUR_MS, "a catchUp timer tries again soon");
        r.w.borrow_mut().once_fails = false;
        r.d.fire("t", false).unwrap();
        assert!(r.d.persist.last_runs["t"] > last);
    }

    #[test]
    fn a_shed_skips_a_row_that_is_being_stopped() {
        use crate::guard::{Cand, Priority};
        let mut r = Rig::new("shed", &[r#""id":"big","kind":"server""#, r#""id":"mid","kind":"server""#, r#""id":"t","kind":"timer","schedule":{"every":3600}"#]);
        r.d.shed_min_bytes = 0;
        let cands = [("big", 3), ("mid", 2), ("t", 1)].map(|(id, gb)| Cand { id: id.into(), priority: Priority::Normal, footprint: gb << 30 });
        let pick = |r: &Rig| r.d.shed_pick(4, &cands);
        r.show("big", 4242, true);
        r.show("mid", 4243, true);
        r.show("t", 4244, false);
        assert_eq!(pick(&r).as_deref(), Some("big"), "negative control");
        r.show("big", 4242, false);
        assert_eq!(pick(&r).as_deref(), Some("mid"), "big ends already");
        r.d.persist.stop("mid");
        assert_eq!(pick(&r).as_deref(), Some("t"), "s6 never wants a timer up; its run can be shed");
        r.d.persist.stop("t");
        assert_eq!(pick(&r), None);
    }

    #[test]
    fn a_connection_gives_its_place_back_however_it_ends() {
        let open = Arc::new(AtomicUsize::new(0));
        let all: Vec<_> = (0..CONN_MAX).map(|_| Place::take(&open).unwrap()).collect();
        assert!(Place::take(&open).is_none(), "the cap");
        drop(all);
        let place = Place::take(&open).unwrap();
        let ended = std::thread::spawn(move || {
            let _place = place;
            std::panic::resume_unwind(Box::new(()));
        });
        assert!(ended.join().is_err());
        assert_eq!(open.load(Ordering::SeqCst), 0, "also after a panic");
        // A thread that the system refuses drops its closure, and the place with it.
        let place = Place::take(&open).unwrap();
        let refused = std::thread::Builder::new().stack_size(1 << 60).spawn(move || drop(place));
        assert!(refused.is_err(), "negative control: no such stack");
        assert_eq!(open.load(Ordering::SeqCst), 0);
    }
}
