//! The resource guard, supervisor half (docs/parts/guard.md). Pure decisions first, then the small state the
//! daemon keeps between ticks. Nothing here runs a process or reads the system: `daemon.rs` feeds it numbers
//! (footprints, disk-write counters, the pressure level) and acts on what it returns, and `run.rs` applies the
//! spawn policy at the exec.
//!
//! - Priority split: a row is `control`, `critical`, `normal` (the default) or `background`. The spawn policy sets the
//!   child's nice value, its disk I/O policy (through `/usr/sbin/taskpolicy -d`, which exists on every macOS and
//!   needs no new unsafe call) and its RLIMIT_NOFILE / RLIMIT_NPROC.
//! - Memory: under `kern.memorystatus_vm_pressure_level` warn (2), shed the largest `background` row; under
//!   critical (4), the largest `background`, then `normal`, then `critical` row. Never a `control` row. One row per cool-down,
//!   and back one at a time, last shed first, once pressure has read normal for a while.
//! - SSD writes: a per-row byte count per UTC day from each process's `ri_diskio_byteswritten`; at the budget
//!   the row is throttled (`taskpolicy -b -p`), at twice the budget it is stopped until the next UTC day.

use crate::json::{self, n, obj, s, Arr, Bool, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const PRESSURE_WARN: i32 = 2;
pub const PRESSURE_CRITICAL: i32 = 4;
pub const NICE_NORMAL: i32 = 5;
pub const NICE_BACKGROUND: i32 = 10;
pub const DEFAULT_NOFILE: u64 = 4096;
/// A row's RLIMIT_NPROC when the supervisor's own limit is unknown. Otherwise the default is that limit minus
/// `NPROC_RESERVE`: RLIMIT_NPROC counts every process of the uid, all rows share it, so a fixed small number
/// would make one row's fork fail because of the others (seen in the integration test: the test user already
/// had more than 512 processes, and a timer row's `sh` could not fork).
pub const DEFAULT_NPROC: u64 = 512;
/// Processes kept free for the supervisor itself (s6-supervise, s6-log, probes, `ps`) under the uid's limit:
/// RLIMIT_NPROC counts every process of the uid, and workloads share `_boldsvc` with the supervisor.
pub const NPROC_RESERVE: u64 = 256;
pub const LIMIT_MIN: u64 = 16;
pub const LIMIT_MAX: u64 = 1 << 20;
pub const DEFAULT_WRITE_BUDGET_GB_DAY: f64 = 64.0;
/// Most `taskpolicy` spawns in one guard tick (each can take 2 s, and the tick shares the loop that serves `svc stop`).
pub const MAX_TASKPOLICY_PER_TICK: usize = 16;
pub const TASKPOLICY: &str = "/usr/sbin/taskpolicy";
/// `pbi_flags` bit `PROC_FLAG_EXT_DARWINBG`: the process was put in the background from outside (`taskpolicy -b -p`, which
/// the write-budget throttle runs; `-B` clears it). A child forked while it is set inherits it (checked on Darwin 27,
/// 2026-12-14: a shell lowered with `taskpolicy -b -p` read 0x414010, its later `sleep` child 0x20414010, and `-B` gave
/// 0x404010 back).
pub const EXT_DARWINBG: u32 = 0x10000;
/// Tries per process and direction before the throttle gives it up (an error event; the row is not marked throttled).
pub const TP_TRIES: u32 = 3;

/// One process of a row's tree for `throttle_plan`: pid, start time (µs), parent pid, `pbi_flags` (None: unreadable).
pub type TpProc = (i32, u64, i32, Option<u32>);

/// What the throttle does this tick for one row (review round 3, Astra #29, 2026-12-14).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TpPlan {
    /// Lower these (at most `max`): not in the background yet, not answered, not given up.
    pub queue: Vec<(i32, u64)>,
    /// Already in the background because their parent was lowered by us (they forked after): ours to lift too.
    pub inherited: Vec<(i32, u64)>,
    /// Already in the background with no lowered parent (their prior policy), or unreadable: never touched.
    pub foreign: Vec<(i32, u64)>,
    /// Every process is lowered (or foreign) and nothing is in flight or given up: the row reads `throttled`.
    pub complete: bool,
}

/// Plan one tick of the write-budget throttle over a row's current tree. `given_up` are processes whose lowering
/// failed `TP_TRIES` times: skipped, and the row is then never `complete`. `since_us` is `State::settled_since_us`: a
/// background process that started before it is never counted as inherited (`inherited_ok`).
pub fn throttle_plan(tree: &[TpProc], lowered: &BTreeSet<(i32, u64)>, settled: &BTreeSet<(i32, u64)>, inflight: &BTreeSet<(i32, u64)>, given_up: &BTreeSet<(i32, u64)>, since_us: u64, max: usize) -> TpPlan {
    let mut p = TpPlan::default();
    let mut pending = false;
    // The parent of a process, as (pid, start), when the parent is in the tree.
    let parent = |ppid: i32| tree.iter().find(|x| x.0 == ppid).map(|x| (x.0, x.1));
    for &(pid, start, ppid, flags) in tree {
        let me = (pid, start);
        if lowered.contains(&me) || settled.contains(&me) {
            continue;
        }
        if given_up.contains(&me) {
            pending = true;
            continue;
        }
        if inflight.contains(&me) {
            pending = true;
            continue;
        }
        match flags {
            None => p.foreign.push(me),
            Some(f) if f & EXT_DARWINBG != 0 => {
                if inherited_ok(start, since_us) && parent(ppid).is_some_and(|pp| lowered.contains(&pp) || p.inherited.contains(&pp)) {
                    p.inherited.push(me);
                } else {
                    p.foreign.push(me);
                }
            }
            Some(_) if p.queue.len() < max => p.queue.push(me),
            Some(_) => pending = true,
        }
    }
    p.complete = !pending && p.queue.is_empty();
    p
}

/// May a background process that started at `start` (µs since the epoch) count as inherited from a lowered parent?
/// Not when it started before `since_us` (review round 5, Astra #10, 2026-12-14): `since_us` is the load time of a
/// guard.json that did not record the foreign processes (`State::tp_settled`, persisted only since this fix), so the
/// supervisor cannot tell a worker that was in the background before BoldOS acted from one that inherited it. It is
/// then left alone: a lift that `taskpolicy -B` would remove a policy BoldOS never applied. 0: no such doubt.
pub fn inherited_ok(start: u64, since_us: u64) -> bool {
    start >= since_us
}

/// Between two lift tries of a process whose lift failed `TP_TRIES` times (review round 4, Astra #4, 2026-12-14). The
/// lift is never given up while the process lives: it is tried again at this slower rate.
pub const LIFT_RETRY_MS: f64 = 600_000.0;

/// The processes of a row's current tree that inherited the background bit from one we lowered (review round 4, Astra
/// #4 / Opus, 2026-12-14): `EXT_DARWINBG` set, not in `lowered` or `settled`, and its parent in the tree is lowered or
/// itself one of these (any depth). The daemon runs this on every tick for every row with a non-empty `lowered`,
/// throttled or not, BEFORE the lift pass. Before, the inherited children were recorded only by `throttle_plan`, which
/// stops running once the row reads `throttled`: a worker forked after that (`ollama serve` spawning a runner) inherited
/// the bit, was never recorded, and stayed in the background after the new day's lift.
pub fn inherited_of(tree: &[TpProc], lowered: &BTreeSet<(i32, u64)>, settled: &BTreeSet<(i32, u64)>, since_us: u64) -> Vec<(i32, u64)> {
    let mut out: Vec<(i32, u64)> = Vec::new();
    // To a fixpoint: the tree is parent-first from `tree()`, but nothing here depends on that order.
    loop {
        let before = out.len();
        for &(pid, start, ppid, flags) in tree {
            let me = (pid, start);
            if lowered.contains(&me) || settled.contains(&me) || out.contains(&me) || !flags.is_some_and(|f| f & EXT_DARWINBG != 0) {
                continue;
            }
            if !inherited_ok(start, since_us) {
                continue;
            }
            if tree.iter().any(|x| x.0 == ppid && (lowered.contains(&(x.0, x.1)) || out.contains(&(x.0, x.1)))) {
                out.push(me);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// Record into `row.lowered` the processes that inherited the bit from one we lowered (`inherited_of`). Returns how
/// many were added.
pub fn track_inherited(row: &mut RowWrites, tree: &[TpProc], settled: &BTreeSet<(i32, u64)>, since_us: u64) -> usize {
    let add = inherited_of(tree, &row.lowered, settled, since_us);
    row.lowered.extend(add.iter().copied());
    add.len()
}

/// Is a lowered process definitively gone (review round 4, Astra #4, 2026-12-14)? `now_start` is its start time read
/// now (None: gone, a zombie, or the read failed), `alive` whether kill(pid, 0) finds it. Gone only when the pid has
/// another start time (reused) or no process has the pid. A read that failed for a live process keeps the record:
/// before, any None dropped the owed lift, and the process stayed in the background.
pub fn identity_gone(start: u64, now_start: Option<u64>, alive: bool) -> bool {
    match now_start {
        Some(st) => st != start,
        None => !alive,
    }
}

/// Is a lift try due for a process with `fails` failed lifts, last tried at `last_ms` (monotonic ms)? Below
/// `TP_TRIES` every tick; past it, once per `retry_ms` (`LIFT_RETRY_MS`, scaled in tests).
pub fn lift_due(fails: u32, last_ms: Option<f64>, now_ms: f64, retry_ms: f64) -> bool {
    fails < TP_TRIES || last_ms.is_none_or(|t| now_ms - t >= retry_ms)
}
/// Between two sheds: long under warn (the box may recover on its own), short under critical.
pub const SHED_GAP_WARN_MS: f64 = 60_000.0;
pub const SHED_GAP_CRITICAL_MS: f64 = 15_000.0;
/// Pressure must read normal this long before the first row comes back, and between two rows.
pub const RESTORE_CALM_MS: f64 = 120_000.0;
pub const RESTORE_GAP_MS: f64 = 60_000.0;
/// The most processes one row's tree may list (a fork bomb is cut off here, not walked).
pub const TREE_MAX: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Shed first under memory pressure: nice 10, disk I/O `throttle`.
    Background,
    /// The default for a workload: nice 5, disk I/O `utility`.
    #[default]
    Normal,
    /// A package app the owner must keep up (Mes): the supervisor's nice value and disk I/O policy, never the kill
    /// mark, never shed at warn, and at critical only after every `background` and `normal` row.
    Critical,
    /// BoldOS's own rows (the verify timer, the canary): the supervisor's priority, never shed.
    Control,
}

impl Priority {
    pub fn name(self) -> &'static str {
        match self {
            Priority::Background => "background",
            Priority::Normal => "normal",
            Priority::Critical => "critical",
            Priority::Control => "control",
        }
    }
}

/// `priority`: absent = normal; any other string or type is an error for the row.
pub fn parse_priority(v: &Value) -> Result<Priority, String> {
    match v.field("priority") {
        None | Some(Value::Null) => Ok(Priority::Normal),
        Some(x) => match x.as_str() {
            Some("normal") => Ok(Priority::Normal),
            Some("background") => Ok(Priority::Background),
            Some("critical") => Ok(Priority::Critical),
            Some("control") => Ok(Priority::Control),
            _ => Err(format!("priority {} is not control, critical, normal or background", json::to_string(x))),
        },
    }
}

/// `limits.<key>`: an integer from `LIMIT_MIN` to `LIMIT_MAX`, or absent.
pub fn parse_limit(v: &Value, key: &str) -> Result<Option<u64>, String> {
    let Some(l) = v.field("limits").filter(|l| !matches!(l, Value::Null)) else { return Ok(None) };
    if l.as_obj().is_none() {
        return Err("limits is not an object".into());
    }
    match l.field(key) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => match x.as_f64() {
            Some(f) if f.fract() == 0.0 && (LIMIT_MIN as f64..=LIMIT_MAX as f64).contains(&f) => Ok(Some(f as u64)),
            _ => Err(format!("limits.{key} {} is not an integer from {LIMIT_MIN} to {LIMIT_MAX}", json::to_string(x))),
        },
    }
}

/// `writeBudgetGbDay`: a number above 0 and at most 100000, or absent.
pub fn parse_budget(v: &Value) -> Result<Option<f64>, String> {
    match v.field("writeBudgetGbDay") {
        None | Some(Value::Null) => Ok(None),
        Some(x) => match x.as_f64() {
            Some(f) if f > 0.0 && f <= 100_000.0 => Ok(Some(f)),
            _ => Err(format!("writeBudgetGbDay {} is not a number above 0", json::to_string(x))),
        },
    }
}

/// `pcontrolKill`: a boolean, or absent (false). `true` on a `critical` row is an error: a row the owner must keep
/// up cannot also ask the kernel to kill it first.
pub fn parse_pcontrol(v: &Value) -> Result<bool, String> {
    let on = match v.field("pcontrolKill") {
        None | Some(Value::Null) => false,
        Some(x) => x.as_bool().ok_or_else(|| format!("pcontrolKill {} is not true or false", json::to_string(x)))?,
    };
    if on && parse_priority(v) == Ok(Priority::Critical) {
        return Err("pcontrolKill true on a critical row: a critical row is never marked".into());
    }
    Ok(on)
}

/// What `bold run` applies to the child before its exec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnPolicy {
    /// None: keep the inherited value (the supervisor's).
    pub nice: Option<i32>,
    /// The `taskpolicy -d` disk I/O policy; None: the inherited one.
    pub iopol: Option<&'static str>,
    pub nofile: u64,
    pub nproc: u64,
    /// Start the row under `taskpolicy -P kill` (the process-control mark `PC_KILL`): under a low-swap emergency the
    /// kernel may SIGKILL the marked process. Set for `background` rows, and for a `normal` row with `pcontrolKill`.
    /// It marks only the exec'd program: a child it forks is not marked (docs/history/resource-guard-full.md, "pcontrol").
    pub pcontrol_kill: bool,
}

/// The policy for one row. `own_nproc` is the supervisor's own soft RLIMIT_NPROC (None: unlimited): a workload
/// gets at most that minus `NPROC_RESERVE`, so a fork bomb in it stops while the supervisor can still fork.
pub fn spawn_policy(priority: Priority, nofile: Option<u64>, nproc: Option<u64>, own_nproc: Option<u64>, pcontrol_opt_in: bool) -> SpawnPolicy {
    let (nice, iopol) = match priority {
        Priority::Control | Priority::Critical => (None, None),
        Priority::Normal => (Some(NICE_NORMAL), Some("utility")),
        Priority::Background => (Some(NICE_BACKGROUND), Some("throttle")),
    };
    let nproc = match own_nproc {
        None => nproc.unwrap_or(DEFAULT_NPROC),
        Some(own) => {
            let room = own.saturating_sub(NPROC_RESERVE);
            nproc.map_or(room, |want| want.min(room)).max(LIMIT_MIN)
        }
    };
    let pcontrol_kill = kill_mark_known()
        && match priority {
            Priority::Background => true,
            Priority::Normal => pcontrol_opt_in,
            Priority::Critical | Priority::Control => false,
        };
    SpawnPolicy { nice, iopol, nofile: nofile.unwrap_or(DEFAULT_NOFILE), nproc, pcontrol_kill }
}

/// Does this macOS's taskpolicy know `-P`? From macOS 26 (Darwin 25). An older one exits with a usage error, so a row
/// behind it would never start: there a row runs without the mark, and the safety ballast is off. Unreadable: as before.
pub fn kill_mark_known() -> bool {
    kill_mark_on(bold_sys::darwin_major())
}

fn kill_mark_on(darwin: Option<u32>) -> bool {
    darwin.is_none_or(|v| v >= 25)
}

/// The argv `bold run` execs: the row's own, behind `taskpolicy` when the policy sets a disk I/O policy (`-d <policy>`)
/// or the process-control mark (`-P kill`) and taskpolicy exists. taskpolicy applies both and then execve(2)s the
/// program, so the pid, the start time and the TCC disclaim stay the service's (the disclaim is on the spawn that runs
/// taskpolicy). taskpolicy is the LAST thing before the program: the mark is set on the process that runs it.
pub fn wrap_argv(path: &str, argv: &[String], iopol: Option<&str>, pcontrol_kill: bool, taskpolicy_exists: bool) -> (String, Vec<String>) {
    if !taskpolicy_exists || (iopol.is_none() && !pcontrol_kill) {
        return (path.to_string(), argv.to_vec());
    }
    let mut v = vec![TASKPOLICY.to_string()];
    if let Some(p) = iopol {
        v.extend(["-d".to_string(), p.to_string()]);
    }
    if pcontrol_kill {
        v.extend(["-P".to_string(), "kill".to_string()]);
    }
    v.push(if pcontrol_kill { behind_launcher(path) } else { path.to_string() });
    v.extend(argv.iter().skip(1).cloned());
    (TASKPOLICY.to_string(), v)
}

/// The program that BoldOS's launcher `<root>/bin/<name>` execs: `<root>/current/bin/<name>`. The launcher's exec would
/// drop the mark (energy-sampler had none, 2026-12-24). Any other path stays as it is.
fn behind_launcher(path: &str) -> String {
    let real = path.rsplit_once("/bin/").map(|(root, name)| format!("{root}/current/bin/{name}"));
    real.filter(|p| std::path::Path::new(p).is_file()).unwrap_or_else(|| path.to_string())
}

/// `proc_bsdinfo.pbi_flags` bits of the process-control action (`PROC_FLAG_PC_MASK`): 0x200 throttle, 0x400 suspend,
/// 0x600 kill. `taskpolicy -P kill` sets both bits.
pub const PBI_PC_MASK: u32 = 0x600;
pub const PBI_PC_KILL: u32 = 0x600;

/// Does a process carry the kill mark, from its `pbi_flags`?
pub fn is_marked_kill(pbi_flags: u32) -> bool {
    pbi_flags & PBI_PC_MASK == PBI_PC_KILL
}

// ── memory: the shed order ──────────────────────────────────────────────────────────────────────

/// One running row the shed may pick.
#[derive(Clone, Debug)]
pub struct Cand {
    pub id: String,
    pub priority: Priority,
    /// The row's footprint in bytes (its whole process tree).
    pub footprint: u64,
}

/// The smallest footprint worth a shed: stopping a row that holds almost nothing frees nothing and stops a user's
/// service for someone else's leak. On the test Mac at critical pressure (root holders outside any row) the guard shed an
/// idle 15 MB Ollama row 15 s after the real balloons. max(256 MB, 1 % of RAM).
pub const SHED_MIN_BYTES: u64 = 256 << 20;
pub fn shed_min(memsize: Option<u64>) -> u64 {
    memsize.map_or(SHED_MIN_BYTES, |m| (m / 100).max(SHED_MIN_BYTES))
}

/// The ordered shed list for a pressure level: eligible rows of at least `min` bytes, background before normal before
/// critical, largest first in each class. Warn sheds background rows only; critical sheds background, then normal, then
/// critical. Control rows never appear.
pub fn shed_order(level: i32, cands: &[Cand], min: u64) -> Vec<String> {
    let max = match level {
        l if l >= PRESSURE_CRITICAL => Priority::Critical,
        l if l >= PRESSURE_WARN => Priority::Background,
        _ => return Vec::new(),
    };
    let mut v: Vec<&Cand> = cands.iter().filter(|c| c.priority <= max && c.priority != Priority::Control && c.footprint >= min).collect();
    v.sort_by(|a, b| a.priority.cmp(&b.priority).then(b.footprint.cmp(&a.footprint)).then(a.id.cmp(&b.id)));
    v.into_iter().map(|c| c.id.clone()).collect()
}

/// Is a shed due now? Under warn, `SHED_GAP_WARN_MS` after the last one; under critical, `SHED_GAP_CRITICAL_MS`.
/// `scale` multiplies every guard time (1.0 in production; `BOLD_GUARD_SCALE` shortens them in the integration test).
pub fn shed_due(level: i32, last_shed: f64, now: f64, scale: f64) -> bool {
    let gap = if level >= PRESSURE_CRITICAL {
        SHED_GAP_CRITICAL_MS
    } else if level >= PRESSURE_WARN {
        SHED_GAP_WARN_MS
    } else {
        return false;
    };
    gap_over(last_shed, now, gap * scale)
}

/// Is `gap` over since `last`? A `last` later than now is from before the clock went back: its gap is over, or nothing
/// would be shed until the clock is there again.
fn gap_over(last: f64, now: f64, gap: f64) -> bool {
    last > now || now - last >= gap
}

// ── the memory signal: the kernel level, the available percent ──────────────────────────────────

/// The available percent (`guard_avail`: the lower of `kern.memorystatus_level` and the page-count percent) at or
/// under this for `AVAIL_WARN_TICKS` guard ticks in a row counts as level warn. On the test Mac the percent sat at 17 for 30 s with 11.5 GB of Ollama while the kernel level read
/// 1, and swap grew 0.66 -> 10 GB in 25 s with the level at 2 `[m6]`: the kernel level alone is too late.
pub const AVAIL_WARN_PCT: i64 = 15;
pub const AVAIL_WARN_TICKS: u32 = 3;
/// At or under this percent, level critical at once.
pub const AVAIL_CRIT_PCT: i64 = 8;
/// A shed armed by the percent signal ends only at or over this percent and with the kernel level normal.
pub const AVAIL_RESTORE_PCT: i64 = 25;

/// The percent the shed acts on (warn, critical, release). A test file (`BOLD_TEST_GUARD_AVAIL_FILE`) replaces it.
/// Otherwise `MemAvail::emergency`: min(`kern.memorystatus_level`, the page-count percent) while the kernel pressure
/// level is 2 or more, else the level alone; the level alone when the pressure level cannot be read (`kernel` 0).
/// Why: the level is a cliff (on the test Mac it read 91 while RAM filled, then 37 at exhaustion), the page count
/// overstates pressure on a box with idle anonymous memory (a busy 64 GB Mac rests at 34 with the level at 76), and
/// pressure 2 is the kernel's own "compressing or swapping now" signal (it read 2 from the first sample after the
/// m6 exhaustion). None (no percent signal) when the reading needed cannot be read.
pub fn guard_avail(test_file: Option<Option<i64>>, m: crate::sys::MemAvail, kernel: i32) -> Option<i64> {
    match test_file {
        Some(v) => v,
        None => m.emergency(kernel).map(i64::from),
    }
}

/// The two raw readings behind `guard_avail`, as the last tick saw them (for status; not persisted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvailSeen {
    pub avail: Option<i64>,
    pub level: Option<u8>,
    pub vm: Option<u8>,
    /// `kern.memorystatus_vm_pressure_level` (0: unreadable).
    pub kernel: i32,
    /// The page counts were missing at the last tick (logged once each way).
    pub vm_missing: bool,
}

/// The thresholds. `from_env` is the test seam (`BOLD_GUARD_AVAIL_WARN`, `_CRIT`, `_TICKS`, `_RESTORE`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemLimits {
    pub warn_pct: i64,
    pub warn_ticks: u32,
    pub crit_pct: i64,
    pub restore_pct: i64,
}
impl Default for MemLimits {
    fn default() -> Self {
        MemLimits { warn_pct: AVAIL_WARN_PCT, warn_ticks: AVAIL_WARN_TICKS, crit_pct: AVAIL_CRIT_PCT, restore_pct: AVAIL_RESTORE_PCT }
    }
}

/// What the memory decision remembers between ticks (not persisted: a restart starts clean).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemTrack {
    pub low_ticks: u32,
    pub latched: bool,
}

/// The decision: the level (1 normal, 2 warn, 4 critical) and which signals fired, for the event data.
#[derive(Clone, Debug, PartialEq)]
pub struct MemOut {
    pub level: i32,
    pub reason: String,
}

/// One tick's decision. `kernel` is `kern.memorystatus_vm_pressure_level` (0 = unreadable), `avail` the percent.
pub fn mem_decide(t: &mut MemTrack, kernel: i32, avail: Option<i64>, lim: &MemLimits) -> MemOut {
    let (mut level, mut why) = (1, Vec::new());
    let mut raise = |l: i32, w: String| {
        if l > 1 {
            why.push(w);
        }
        level = level.max(l);
    };
    raise(kernel, format!("kernel level {kernel}"));
    match avail {
        Some(a) => {
            t.low_ticks = if a <= lim.warn_pct { t.low_ticks.saturating_add(1) } else { 0 };
            if a <= lim.crit_pct {
                t.latched = true;
                raise(PRESSURE_CRITICAL, format!("available {a}% <= {}%", lim.crit_pct));
            } else if t.low_ticks >= lim.warn_ticks {
                t.latched = true;
                raise(PRESSURE_WARN, format!("available {a}% <= {}% for {} ticks", lim.warn_pct, t.low_ticks));
            } else if t.latched {
                if a >= lim.restore_pct && kernel <= 1 {
                    t.latched = false;
                } else {
                    raise(PRESSURE_WARN, format!("available {a}%, held until {}% and kernel normal", lim.restore_pct));
                }
            }
        }
        None => t.low_ticks = 0,
    }
    MemOut { level, reason: if why.is_empty() { "normal".into() } else { why.join(", ") } }
}

/// Is a restore due now? Pressure has read normal since `calm_since` for `RESTORE_CALM_MS`, and the last restore
/// was `RESTORE_GAP_MS` ago.
pub fn restore_due(calm_since: Option<f64>, last_restore: f64, now: f64, scale: f64) -> bool {
    calm_since.is_some_and(|c| now - c >= RESTORE_CALM_MS * scale) && gap_over(last_restore, now, RESTORE_GAP_MS * scale)
}

/// What the footprint cap does about a row over its cap. `sent` is the entry for the row in `State::cap_sent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapAct {
    /// First pass for this process: `Keeper::restart`.
    Restart,
    /// A restart was sent and this very process is still over the cap: `D`, which arms s6's timeout-kill (SIGKILL after
    /// `stopGraceS`) for a timer's run too, then `U` for a server.
    Escalate,
    /// Already escalated: wait for the SIGKILL. Sending `D` again would re-arm the timer every tick.
    Wait,
}
pub fn cap_act(sent: Option<((i32, u64), bool)>, proc_id: (i32, u64)) -> CapAct {
    match sent {
        Some((p, true)) if p == proc_id => CapAct::Wait,
        Some((p, false)) if p == proc_id => CapAct::Escalate,
        _ => CapAct::Restart,
    }
}

// ── SSD writes: the daily budget ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteAct {
    Within,
    /// At or over the budget: an event, a red verify line, and the row at background priority.
    Throttle,
    /// At or over twice the budget: the row stops until the next UTC day.
    Stop,
}

pub fn write_act(used: u64, budget: u64) -> WriteAct {
    if budget == 0 {
        return WriteAct::Within;
    }
    if used >= budget.saturating_mul(2) {
        WriteAct::Stop
    } else if used >= budget {
        WriteAct::Throttle
    } else {
        WriteAct::Within
    }
}

pub fn budget_bytes(gb_day: Option<f64>) -> u64 {
    (gb_day.unwrap_or(DEFAULT_WRITE_BUDGET_GB_DAY) * 1e9) as u64
}

/// One row's writes today.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowWrites {
    pub bytes: u64,
    /// Part of `bytes`: not seen in any counter, inferred from the volume (see `split_unexplained`).
    pub inferred: u64,
    /// The last counter seen per process, keyed by (pid, start time in µs) so a reused pid starts fresh.
    pub seen: BTreeMap<(i32, u64), u64>,
    pub throttled: bool,
    pub stopped: bool,
    /// The processes the write-budget throttle moved to background I/O and the worker CONFIRMED (pid, start time in
    /// µs): only these are lifted, and only while the pid still has that start time (review round 3, Astra #29,
    /// 2026-12-14). Persisted, and kept across a new UTC day and a supervisor restart until each lift is confirmed or
    /// the process is gone. A process that was already in the background before (its prior policy) is never here.
    pub lowered: BTreeSet<(i32, u64)>,
}

/// One process of a row at a sample: pid, start time (µs since the epoch) and its disk-write counter.
pub type ProcSample = (i32, u64, u64);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WriteBook {
    pub day: i64,
    pub rows: BTreeMap<String, RowWrites>,
}

impl WriteBook {
    /// Start a new UTC day: every count goes to 0. Returns the rows that were throttled or stopped, so the
    /// daemon can lift those actions. The per-process counters stay: they are baselines, not today's bytes.
    pub fn roll(&mut self, day: i64) -> Vec<(String, bool, bool)> {
        if day == self.day {
            return Vec::new();
        }
        self.day = day;
        let mut lifted = Vec::new();
        for (id, r) in &mut self.rows {
            if r.throttled || r.stopped {
                lifted.push((id.clone(), r.throttled, r.stopped));
            }
            r.bytes = 0;
            r.inferred = 0;
            r.throttled = false;
            r.stopped = false;
        }
        lifted
    }

    /// Add one sample of a row's processes; returns the row's bytes today. A process seen for the first time
    /// counts in full only when it started today (its counter began today); an older one is a baseline, so a
    /// supervisor restart or a new day never counts the same bytes twice. A process that is gone drops out.
    pub fn sample(&mut self, id: &str, procs: &[ProcSample], day_start_us: u64) -> u64 {
        let r = self.rows.entry(id.to_string()).or_default();
        let mut next = BTreeMap::new();
        for &(pid, start, counter) in procs {
            let delta = match r.seen.get(&(pid, start)) {
                Some(&prev) => counter.saturating_sub(prev),
                None if start >= day_start_us => counter,
                None => 0,
            };
            r.bytes = r.bytes.saturating_add(delta);
            next.insert((pid, start), counter);
        }
        r.seen = next;
        r.bytes
    }

    /// Add bytes inferred from the volume counter to a row; returns the row's bytes today.
    pub fn add_inferred(&mut self, id: &str, bytes: u64) -> u64 {
        let r = self.rows.entry(id.to_string()).or_default();
        r.bytes = r.bytes.saturating_add(bytes);
        r.inferred = r.inferred.saturating_add(bytes);
        r.bytes
    }

    /// A manual start: lift the write stop and the throttle for the rest of the day and start the day's count again.
    /// True when the row was stopped.
    pub fn lift_stop(&mut self, id: &str) -> bool {
        let Some(r) = self.rows.get_mut(id).filter(|r| r.stopped) else { return false };
        r.stopped = false;
        r.throttled = false;
        r.bytes = 0;
        r.inferred = 0;
        true
    }

    /// Take a row's inferred bytes back out of its count (a pause test found the writer outside the row); returns them.
    pub fn drop_inferred(&mut self, id: &str) -> u64 {
        let Some(r) = self.rows.get_mut(id) else { return 0 };
        let gone = r.inferred;
        r.bytes = r.bytes.saturating_sub(gone);
        r.inferred = 0;
        gone
    }

    pub fn to_json(&self) -> Value {
        let rows = self.rows.iter().map(|(id, r)| {
            let seen = r.seen.iter().map(|((p, st), c)| Arr(vec![n(*p), n(*st as f64), n(*c as f64)])).collect();
            let lowered = r.lowered.iter().map(|(p, st)| Arr(vec![n(*p), n(*st as f64)])).collect();
            obj(vec![("id", s(id)), ("bytes", n(r.bytes as f64)), ("inferred", n(r.inferred as f64)), ("throttled", Bool(r.throttled)), ("stopped", Bool(r.stopped)), ("seen", Arr(seen)), ("lowered", Arr(lowered))])
        });
        obj(vec![("day", n(self.day as f64)), ("rows", Arr(rows.collect()))])
    }

    pub fn from_json(v: &Value) -> WriteBook {
        let mut b = WriteBook { day: v.num_of("day").unwrap_or(0.0) as i64, rows: BTreeMap::new() };
        for r in v.field("rows").and_then(Value::as_arr).into_iter().flatten() {
            let Some(id) = r.str_of("id") else { continue };
            let seen = r
                .field("seen")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    let t = t.as_arr()?;
                    Some(((t.first()?.as_f64()? as i32, t.get(1)?.as_f64()? as u64), t.get(2)?.as_f64()? as u64))
                })
                .collect();
            let flag = |k: &str| r.field(k).and_then(Value::as_bool).unwrap_or(false);
            let lowered = r
                .field("lowered")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    let t = t.as_arr()?;
                    Some((t.first()?.as_f64()? as i32, t.get(1)?.as_f64()? as u64))
                })
                .collect();
            b.rows.insert(id, RowWrites { bytes: r.num_of("bytes").unwrap_or(0.0) as u64, inferred: r.num_of("inferred").unwrap_or(0.0) as u64, seen, throttled: flag("throttled"), stopped: flag("stopped"), lowered });
        }
        b
    }
}

// ── the volume signal (writes by children that exit between two samples) ──────────────────────

/// The command that lists the storage drivers with their media: `-l -d 2` prints each `IOBlockStorageDriver` with its
/// own properties (the `Statistics` dictionary) and its direct child, the whole-disk `IOMedia`.
pub const IOREG_ARGS: [&str; 6] = ["-r", "-c", "IOBlockStorageDriver", "-l", "-d", "2"];

/// Bytes written since boot by the INTERNAL disk's `IOBlockStorageDriver`, from `ioreg -r -c IOBlockStorageDriver -l -d 2
/// -w0`. External disks (a Time Machine drive), disk images and SD cards are not counted: a row must not be charged for
/// them. None when no internal driver has a `"Bytes (Write)"=N` line.
///
/// How the internal disk is told apart: IOStorageFamily gives the whole-disk `IOMedia` an `IOMediaIcon` named after the
/// device's `Physical Interconnect Location` (its `Protocol Characteristics`): `Internal.icns` for the built-in SSD
/// (`"Physical Interconnect"="Apple Fabric","Physical Interconnect Location"="Internal"`), `External.icns` for a USB or
/// Thunderbolt disk, `Removable.icns` for a disk image. The parent device's own properties are not part of the driver's
/// block in `ioreg -r -d 2`, but its media (the driver's child) is, so one call has both the counter and the marker.
/// `[unverified]` on a Mac with an external disk and on a Mac with more than one internal drive (both are summed).
pub fn parse_ioreg_writes(text: &str) -> Option<u64> {
    const KEY: &str = "\"Bytes (Write)\"=";
    const INTERNAL: &str = "\"IOBundleResourceFile\"=\"Internal.icns\"";
    let mut sum: Option<u64> = None;
    // One block per driver: it starts at a line whose node name (after the tree drawing) is IOBlockStorageDriver.
    let mut blocks: Vec<&str> = Vec::new();
    let mut start: Option<usize> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start_matches([' ', '|']).starts_with("+-o IOBlockStorageDriver") {
            if let Some(b) = start {
                blocks.push(&text[b..at]);
            }
            start = Some(at);
        }
        at += line.len();
    }
    if let Some(b) = start {
        blocks.push(&text[b..]);
    }
    for block in blocks.into_iter().filter(|b| b.contains(INTERNAL)) {
        // The driver's own Statistics come before its child media: the first counter of the block.
        let Some(i) = block.find(KEY) else { continue };
        let digits: String = block[i + KEY.len()..].chars().take_while(char::is_ascii_digit).collect();
        if let Ok(v) = digits.parse::<u64>() {
            sum = Some(sum.unwrap_or(0).saturating_add(v));
        }
    }
    sum
}

/// Split the bytes the volume wrote in one interval that no process counter explains (`unexplained`) among the
/// rows whose processes reaped children in it. A row's weight is the elapsed time of the children its processes
/// reaped (`ri_child_elapsed_abstime`, the one child field that moves when a short `dd` is waited for): the
/// writers that exited between two samples are exactly the children that were reaped. A row with weight 0 gets
/// nothing, and nothing is split when no row reaped a child. The shares add up to `unexplained`.
pub fn split_unexplained(unexplained: u64, weights: &[(String, u64)]) -> Vec<(String, u64)> {
    let total: u128 = weights.iter().map(|w| u128::from(w.1)).sum();
    if unexplained == 0 || total == 0 {
        return Vec::new();
    }
    weights.iter().filter(|w| w.1 > 0).map(|(id, w)| (id.clone(), (u128::from(unexplained) * u128::from(*w) / total) as u64)).collect()
}

// ── the causal stop: a pause test (D1, 2026-12-11) ─────────────────────────────────────────────
//
// Inferred bytes are a guess: another writer on the box is billed to a row that reaped a child. A row is stopped on
// them only after an experiment: freeze the row, and see whether the volume stops writing. The decisions are pure
// functions here; `daemon.rs` runs the experiment in a thread (`run_pause_tests`) and applies the verdict.

/// A row is tested only when it holds at least this share of the split of the unexplained bytes in the last window.
pub const PAUSE_SHARE_MIN: f64 = 0.9;
/// A test passes when the volume's write rate drops by at least this part of the row's share of it.
pub const PAUSE_DROP_MIN: f64 = 0.8;
/// How long the row stays frozen in one test, and how long the rate is read before it (seconds).
pub const PAUSE_S: f64 = 10.0;
/// The time between the two tests (seconds).
pub const PAUSE_GAP_S: f64 = 60.0;
/// How many tests must pass, in a row, before the row is stopped.
pub const PAUSE_TESTS: usize = 2;

/// The row's share of the split in one window: its bytes over the sum of all shares. 0 when nothing was split.
pub fn split_share(shares: &[(String, u64)], id: &str) -> f64 {
    let total: u128 = shares.iter().map(|x| u128::from(x.1)).sum();
    let mine: u128 = shares.iter().filter(|x| x.0 == id).map(|x| u128::from(x.1)).sum();
    if total == 0 { 0.0 } else { mine as f64 / total as f64 }
}

/// Run a pause test now? The row's inferred bytes are at least twice its budget, it holds `PAUSE_SHARE_MIN` of the
/// split, it is not stopped already, and it is not in a cool-down after an `Outside` verdict (`now_ms` is before
/// `cool_until_ms`, wall ms; 0 when the row has none). Measured bytes do not pass through here: they stop a row in a
/// cool-down too.
pub fn pause_due(inferred: u64, budget: u64, share: f64, stopped: bool, now_ms: f64, cool_until_ms: f64) -> bool {
    budget > 0 && !stopped && now_ms >= cool_until_ms && inferred >= budget.saturating_mul(2) && share >= PAUSE_SHARE_MIN
}

// ── the back-off after an outside verdict (2026-12-13) ──────────────────────────────────────────
//
// Next to an outside writer the inferred count is back at twice the budget seconds after each drop, so without a
// back-off the innocent row is frozen every ~32 s (the test Mac, 188 MB/s). After `Outside` the row gets a cool-down that
// grows per verdict; inferred bytes keep counting through it, so a test is due as soon as it ends.

/// The cool-down after the 1st, 2nd, 3rd, 4th and later `Outside` verdicts of a row (seconds, scaled by `guard_scale`).
pub const OUTSIDE_COOL_S: [f64; 4] = [300.0, 600.0, 1200.0, 1800.0];
/// The cool-down after an `Inconclusive` verdict (seconds, scaled); it does not raise the level.
pub const INCONCLUSIVE_COOL_S: f64 = 300.0;
/// The level goes back to 0 after this long with no test due for the row (seconds, scaled).
pub const COOL_RESET_S: f64 = 3600.0;

/// The cool-down for a verdict at back-off `level`: (seconds, unscaled; the next level). `Outside` takes
/// `OUTSIDE_COOL_S[level]` (the last entry past the end) and raises the level up to the last entry; `Inconclusive` takes
/// `INCONCLUSIVE_COOL_S` and keeps the level; `Writer` has none (the row is stopped).
pub fn cool_after(level: usize, verdict: PauseVerdict) -> (f64, usize) {
    let last = OUTSIDE_COOL_S.len() - 1;
    match verdict {
        PauseVerdict::Outside => (OUTSIDE_COOL_S[level.min(last)], (level + 1).min(last)),
        PauseVerdict::Inconclusive => (INCONCLUSIVE_COOL_S, level),
        PauseVerdict::Writer => (0.0, level),
    }
}

/// A row's back-off: the end of its cool-down and the level of the next one. Persisted in `guard.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cool {
    /// Wall ms; no test starts before it.
    pub until_ms: f64,
    pub level: usize,
    /// Wall ms of the last tick a test was due for the row, cool-down aside (the 1 h reset counts from here).
    pub due_ms: f64,
}

/// One pause test, in bytes per second of the internal volume.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PauseTest {
    /// The volume's write rate in the window before the freeze.
    pub before: f64,
    /// The rate during the freeze.
    pub during: f64,
    /// The row's share of `before`: what the freeze should remove.
    pub share: f64,
    pub passed: bool,
}

/// Did the freeze remove the row's share? The rate must fall by at least `PAUSE_DROP_MIN` of `share`. A share of 0
/// never passes: nothing is blamed on the row. The share is capped at `before`: it comes from the tick's lagged split
/// (bytes over a longer window), and the volume cannot lose more than it wrote. On the test Mac a writer frozen from 646 MB/s
/// to 0.17 MB/s failed against a stale share of 3.78 GB/s and was called an outside writer.
pub fn pause_test(before: f64, during: f64, share: f64) -> PauseTest {
    let share = share.min(before);
    let passed = share > 0.0 && before - during >= PAUSE_DROP_MIN * share;
    PauseTest { before, during, share, passed }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseVerdict {
    /// Every test passed: the row is the writer. Stop it for the rest of the UTC day.
    Writer,
    /// A test did not pass: the writer is outside the row. Drop the inferred bytes, do not throttle.
    Outside,
    /// The experiment could not run (no volume reading, the row was gone). Treated like `Outside`.
    Inconclusive,
}

pub fn pause_verdict(tests: &[PauseTest], complete: bool) -> PauseVerdict {
    if !complete {
        PauseVerdict::Inconclusive
    } else if tests.len() >= PAUSE_TESTS && tests.iter().all(|t| t.passed) {
        PauseVerdict::Writer
    } else {
        PauseVerdict::Outside
    }
}

/// What the experiment needs from the world; the supervisor's is real, a test's is a fake with a clock.
pub trait PauseEnv {
    /// The internal volume's written-bytes counter.
    fn volume(&mut self) -> Option<u64>;
    fn now_s(&mut self) -> f64;
    fn sleep_s(&mut self, s: f64);
    /// Persist "the row is paused" (`on`), or remove it. Called BEFORE the freeze and AFTER the thaw. False when the
    /// marker was not written: then there is no freeze.
    fn persist(&mut self, on: bool) -> bool;
    /// SIGSTOP the row's group. False when the row is gone or no signal went out.
    fn freeze(&mut self) -> bool;
    /// SIGCONT it. Always called after a freeze, whatever happened in between.
    fn thaw(&mut self);
}

/// Run the tests: for each, read the counter, wait `pause_s`, read it again (`before`), persist, freeze, wait
/// `pause_s`, read it (`during`). After a passed test that is not the last, the row STAYS FROZEN through `gap_s` and
/// is thawed only for the next `before` window: a row at twice its budget runs free for the `before` windows only.
/// (On the test Mac a writer at 646 MB/s wrote ~50 GB while it ran through a 60 s gap between thawed tests.) The marker stays
/// on through the gap; the last thaw removes it. `share` is the row's rate of
/// inferred bytes in the last window (bytes per second). `each` sees every finished test. Stops at the first test
/// that does not pass: a second test would add nothing.
pub fn run_pause_tests(env: &mut dyn PauseEnv, pause_s: f64, gap_s: f64, share: f64, each: &mut dyn FnMut(usize, &PauseTest)) -> (Vec<PauseTest>, PauseVerdict) {
    let mut tests = Vec::new();
    let release = |env: &mut dyn PauseEnv| {
        env.thaw();
        env.persist(false);
    };
    for i in 0..PAUSE_TESTS {
        if i > 0 {
            // Frozen since the last test: hold through the gap, then thaw for this test's `before` window.
            env.sleep_s(gap_s);
            env.thaw();
        }
        let (Some(v0), t0) = (env.volume(), env.now_s()) else {
            release(env);
            return (tests, PauseVerdict::Inconclusive);
        };
        env.sleep_s(pause_s);
        let (Some(v1), t1) = (env.volume(), env.now_s()) else {
            release(env);
            return (tests, PauseVerdict::Inconclusive);
        };
        // With no marker the next supervisor could not thaw the row if this one ends in the freeze.
        if !env.persist(true) || !env.freeze() {
            release(env);
            return (tests, PauseVerdict::Inconclusive);
        }
        env.sleep_s(pause_s);
        let (v2, t2) = (env.volume(), env.now_s());
        let Some(v2) = v2 else {
            release(env);
            return (tests, PauseVerdict::Inconclusive);
        };
        let rate = |a: u64, b: u64, dt: f64| if dt > 0.0 { b.saturating_sub(a) as f64 / dt } else { 0.0 };
        let t = pause_test(rate(v0, v1, t1 - t0), rate(v1, v2, t2 - t1), share);
        each(i + 1, &t);
        tests.push(t);
        if !t.passed || i + 1 == PAUSE_TESTS {
            release(env);
            break;
        }
    }
    let complete = !tests.is_empty();
    (tests.clone(), pause_verdict(&tests, complete))
}

/// The marker file's content: the row, the frozen process and its start time (µs), and the signal targets.
pub fn paused_to_json(id: &str, pid: i32, start_us: u64, targets: &[i32]) -> Value {
    obj(vec![("id", s(id)), ("pid", n(pid)), ("start", n(start_us as f64)), ("targets", Arr(targets.iter().map(|t| n(*t)).collect()))])
}

/// The marker → (row, pid, start, targets); None when it does not parse.
pub fn paused_from_json(v: &Value) -> Option<(String, i32, u64, Vec<i32>)> {
    let targets = v.field("targets")?.as_arr()?.iter().filter_map(|t| t.as_f64().map(|x| x as i32)).collect();
    Some((v.str_of("id")?, v.num_of("pid")? as i32, v.num_of("start")? as u64, targets))
}

// ── process trees ───────────────────────────────────────────────────────────────────────────────

/// A process of the table (`sys::proc_table`): (pid, ppid, pgid).
pub type PsRow = (i32, i32, i32);

/// The rows `tree` and `supervised_roots` read, from the process table.
pub fn rows_of(table: &[crate::sys::ProcRow]) -> Vec<PsRow> {
    table.iter().map(|r| (r.pid, r.ppid, r.pgid)).collect()
}

/// `ps -axo pid=,ppid=,pgid=` text → rows, for the tests' fixtures. Lines that do not parse are skipped.
#[cfg(test)]
fn parse_ps(text: &str) -> Vec<PsRow> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next().and_then(|x| x.parse().ok()).unwrap_or(0)))
        })
        .collect()
}

/// `root`, every descendant, and every other member of the group `root` leads (s6 runs a service in its own
/// session, so its pgid is its pid): a child that was reparented to launchd after its parent died is still in
/// the group and still counts. Root first, at most `TREE_MAX`.
pub fn tree(root: i32, rows: &[PsRow]) -> Vec<i32> {
    let mut kids: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    for &(p, pp, _) in rows {
        if p != pp {
            kids.entry(pp).or_default().push(p);
        }
    }
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() && out.len() < TREE_MAX {
        if let Some(c) = kids.get(&out[i]) {
            for &k in c {
                if out.len() >= TREE_MAX {
                    break;
                }
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        i += 1;
    }
    for &(p, _, pg) in rows {
        if out.len() >= TREE_MAX {
            break;
        }
        if pg == root && root > 1 && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The `s6-supervise` processes (pid, argv) the guard looked at; see `supervise_pids`.
pub type SuperviseArgv = (i32, Vec<String>);

/// The pids among `procs` that are the `s6-supervise` of service `id`: argv is `s6-supervise <id>`, with the
/// program given by any path. The supervisor starts each one that way (the logger's is `s6-supervise <id>/log`,
/// so it never matches). Exact argument match: another row whose id ends the same does not match either.
pub fn supervise_pids(procs: &[SuperviseArgv], id: &str) -> Vec<i32> {
    procs
        .iter()
        .filter(|(_, argv)| argv.len() >= 2 && argv[1] == id && argv[0].rsplit('/').next() == Some("s6-supervise"))
        .map(|(pid, _)| *pid)
        .collect()
}

/// A row's process roots when s6's status file says nothing useful (a full disk stops `s6-supervise` from writing it):
/// the children of the row's `s6-supervise`. s6 runs `./run` as that child, in its own session.
pub fn supervised_roots(procs: &[SuperviseArgv], id: &str, rows: &[PsRow]) -> Vec<i32> {
    let sups = supervise_pids(procs, id);
    rows.iter().filter(|r| sups.contains(&r.1) && r.0 != r.1).map(|r| r.0).collect()
}

// ── the state the daemon keeps ──────────────────────────────────────────────────────────────────

/// A row the guard stopped for memory pressure.
#[derive(Clone, Debug, PartialEq)]
pub struct Shed {
    pub id: String,
    pub at: f64,
    pub level: i32,
    pub footprint: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub level: i32,
    pub shed: Vec<Shed>,
    pub last_shed: f64,
    pub calm_since: Option<f64>,
    pub last_restore: f64,
    pub book: WriteBook,
    /// The volume's written-bytes counter at the last tick (not persisted: a restart re-baselines).
    pub vol_prev: Option<u64>,
    /// `ri_child_elapsed_abstime` per (pid, start) at the last tick (not persisted).
    pub child_seen: BTreeMap<(i32, u64), u64>,
    /// Bytes inferred at the end of the last tick, applied to each row at the start of the next.
    pub pending: BTreeMap<String, u64>,
    /// Per row, from the same split: (its share of the split, 0 to 1; its inferred bytes per second). Not persisted.
    pub shares: BTreeMap<String, (f64, f64)>,
    /// The monotonic time of the last volume reading, in seconds (not persisted).
    pub vol_at: f64,
    /// The memory signal's counters (not persisted).
    pub mem: MemTrack,
    /// The available percent and its two raw readings at the last tick (not persisted).
    pub seen: AvailSeen,
    /// `taskpolicy` jobs queued on the worker and not answered yet, (pid, start) (not persisted: a lost job is queued
    /// again). The throttle runs `MAX_TASKPOLICY_PER_TICK` pids per tick, so a big tree takes several.
    pub tp_inflight: BTreeSet<(i32, u64)>,
    /// Processes the throttle leaves alone: gone before the call, or already in the background (not ours). Persisted
    /// (`tpSettled`) since review round 5 (Astra #10, 2026-12-14): before, a supervisor restart forgot it, the every-tick
    /// inheritance scan then took such a worker of a lowered parent as inherited, and the new day's lift gave it
    /// `taskpolicy -B`, removing a policy BoldOS never applied. Only live (pid, start) pairs are kept.
    pub tp_settled: BTreeSet<(i32, u64)>,
    /// A background process that started before this time (µs since the epoch) is never taken as inherited
    /// (`inherited_ok`). 0, except after loading a guard.json without `settledSince` (an older release wrote it): then the
    /// load time, because its foreign processes may not be recorded. Persisted (`settledSince`) since review round 6
    /// (Opus, 2026-12-14): before, only the first restart after the upgrade kept the line, and a second restart on the
    /// same day loaded 0, so a worker in the background since before the throttle was taken as inherited again.
    pub settled_since_us: u64,
    /// Failed `taskpolicy` calls per (pid, start, on); at `TP_TRIES` the guard gives that process up (not persisted).
    pub tp_fails: BTreeMap<(i32, u64, bool), u32>,
    /// When each owed lift was last queued (monotonic ms), for the slow retry past `TP_TRIES` (`lift_due`) (not persisted:
    /// after a restart the first try is at once).
    pub tp_lift_at: BTreeMap<(i32, u64), f64>,
    /// Per row: the process (pid, start) a cap restart was sent to, and whether it was escalated (not persisted).
    pub cap_sent: BTreeMap<String, ((i32, u64), bool)>,
    /// Per row: the pause-test back-off after an `Outside` or `Inconclusive` verdict (persisted).
    pub cool: BTreeMap<String, Cool>,
}

impl State {
    pub fn to_json(&self) -> Value {
        let shed = self.shed.iter().map(|x| obj(vec![("id", s(&x.id)), ("at", n(x.at)), ("level", n(x.level)), ("footprint", n(x.footprint as f64))]));
        obj(vec![
            ("v", n(1)),
            ("level", n(self.level)),
            ("shed", Arr(shed.collect())),
            ("lastShed", n(self.last_shed)),
            ("calmSince", self.calm_since.map_or(Value::Null, n)),
            ("lastRestore", n(self.last_restore)),
            ("writes", self.book.to_json()),
            ("tpSettled", Arr(self.tp_settled.iter().map(|(p, st)| Arr(vec![n(*p), n(*st as f64)])).collect())),
            ("settledSince", n(self.settled_since_us as f64)),
            ("cool", Arr(self.cool.iter().map(|(id, c)| obj(vec![("id", s(id)), ("coolUntil", n(c.until_ms)), ("level", n(c.level as f64)), ("dueAt", n(c.due_ms))])).collect())),
        ])
    }
    pub fn from_json(v: &Value) -> State {
        let shed = v
            .field("shed")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
            .filter_map(|x| Some(Shed { id: x.str_of("id")?, at: x.num_of("at")?, level: x.num_of("level").unwrap_or(0.0) as i32, footprint: x.num_of("footprint").unwrap_or(0.0) as u64 }))
            .collect();
        State {
            level: v.num_of("level").unwrap_or(0.0) as i32,
            shed,
            last_shed: v.num_of("lastShed").unwrap_or(0.0),
            calm_since: v.num_of("calmSince"),
            last_restore: v.num_of("lastRestore").unwrap_or(0.0),
            book: v.field("writes").map(WriteBook::from_json).unwrap_or_default(),
            tp_settled: v
                .field("tpSettled")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    let t = t.as_arr()?;
                    Some((t.first()?.as_f64()? as i32, t.get(1)?.as_f64()? as u64))
                })
                .collect(),
            settled_since_us: v.num_of("settledSince").unwrap_or(0.0).max(0.0) as u64,
            cool: v
                .field("cool")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|x| {
                    let level = (x.num_of("level").unwrap_or(0.0).max(0.0) as usize).min(OUTSIDE_COOL_S.len() - 1);
                    Some((x.str_of("id")?, Cool { until_ms: x.num_of("coolUntil")?, level, due_ms: x.num_of("dueAt").unwrap_or(0.0) }))
                })
                .collect(),
            ..State::default()
        }
    }
    /// `from_json` as the daemon loads guard.json at `now_us` (µs since the epoch): a file with no `settledSince` (an
    /// older release) sets `settled_since_us` to `now_us` (review round 5, Astra #10). A file with it keeps the recorded
    /// line across every later restart (review round 6, Opus): a worker that was already in the background is never put
    /// in `tp_settled` once the row reads throttled, so the line is its only guard.
    pub fn load(v: &Value, now_us: u64) -> State {
        let mut st = State::from_json(v);
        if v.field("settledSince").is_none() {
            st.settled_since_us = now_us;
        }
        st
    }
    pub fn is_shed(&self, id: &str) -> bool {
        self.shed.iter().any(|x| x.id == id)
    }

    /// Start a new UTC day (`WriteBook::roll`); a new day also resets every row's back-off.
    pub fn roll(&mut self, day: i64) -> Vec<(String, bool, bool)> {
        if day != self.book.day {
            self.cool.clear();
        }
        self.book.roll(day)
    }

    /// A manual `svc start`: lift the write stop (`WriteBook::lift_stop`), reset the row's back-off, and take it off the
    /// shed list (a row on it is not shed again, and a restore would report it back).
    /// (was the row stopped, did it have a back-off).
    pub fn manual_start(&mut self, id: &str) -> (bool, bool) {
        self.shed.retain(|x| x.id != id);
        let cooled = self.cool.remove(id).is_some();
        (self.book.lift_stop(id), cooled)
    }

    /// The end of the row's cool-down (wall ms); 0 when it has none.
    pub fn cool_until(&self, id: &str) -> f64 {
        self.cool.get(id).map_or(0.0, |c| c.until_ms)
    }

    /// Apply a verdict: start the row's cool-down at `now_ms` (`cool_after`, durations times `scale`) and return it.
    /// None for `Writer`.
    pub fn cool_down(&mut self, id: &str, verdict: PauseVerdict, now_ms: f64, scale: f64) -> Option<Cool> {
        if verdict == PauseVerdict::Writer {
            return None;
        }
        let c = self.cool.entry(id.to_string()).or_default();
        let (secs, next) = cool_after(c.level, verdict);
        c.until_ms = now_ms + secs * scale * 1000.0;
        c.level = next;
        c.due_ms = now_ms;
        Some(*c)
    }

    /// One tick of a row's back-off: `due` is whether a test would be due with no cool-down. The level resets (the entry
    /// goes) once the cool-down is over and no test was due for `COOL_RESET_S` (times `scale`). True when it reset.
    pub fn cool_tick(&mut self, id: &str, due: bool, now_ms: f64, scale: f64) -> bool {
        let Some(c) = self.cool.get_mut(id) else { return false };
        if due {
            c.due_ms = now_ms;
        }
        if now_ms >= c.until_ms && now_ms - c.due_ms.max(c.until_ms) >= COOL_RESET_S * scale * 1000.0 {
            self.cool.remove(id);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_is_found_from_its_s6_supervise_without_a_status_file() {
        let rows = parse_ps("  1     0     1\n 50     1    50\n 51     1    51\n 52     1    52\n 60    50    60\n 61    51    61\n 62    52    62\n 63    60    60\n");
        let a = |p: i32, v: &[&str]| (p, v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>());
        let procs = vec![a(50, &["/x/bin/s6-supervise", "g-cap"]), a(51, &["/x/bin/s6-supervise", "g-cap/log"]), a(52, &["s6-supervise", "xg-cap"])];
        assert_eq!(supervise_pids(&procs, "g-cap"), vec![50], "not the logger's, not another row whose id ends the same");
        assert_eq!(supervised_roots(&procs, "g-cap", &rows), vec![60]);
        assert_eq!(tree(60, &rows), vec![60, 63]);
        assert!(supervised_roots(&procs, "g-none", &rows).is_empty());
        // Negative control: a program that only ends in the same words is not an s6-supervise.
        assert!(supervise_pids(&[a(70, &["/bin/echo", "not-s6-supervise", "g-cap"]), a(71, &["/bin/not-s6-supervise", "g-cap"])], "g-cap").is_empty());
    }

    #[test]
    fn a_row_that_survives_the_cap_restart_is_escalated_once() {
        let me = (10, 555u64);
        assert_eq!(cap_act(None, me), CapAct::Restart);
        assert_eq!(cap_act(Some((me, false)), me), CapAct::Escalate, "same process, still over the cap");
        assert_eq!(cap_act(Some((me, true)), me), CapAct::Wait, "D is sent once: it would re-arm the kill timer");
        assert_eq!(cap_act(Some((me, true)), (11, 556)), CapAct::Restart, "a new process starts again from a restart");
        assert_eq!(cap_act(Some((me, false)), (10, 556)), CapAct::Restart, "a reused pid with another start time is a new process");
    }

    /// The test Mac's ramp (16 GB, one process growing 1 GB every 3 s): the level, the page-count percent and the kernel
    /// pressure level, which stayed 1 to exhaustion and read 2 from the first sample after it.
    const M6_LEVEL: [u8; 15] = [91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 37, 37, 37];
    const M6_VM: [u8; 15] = [74, 68, 61, 55, 49, 43, 36, 30, 24, 18, 11, 9, 5, 5, 5];
    const M6_KP: [i32; 15] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2];

    /// The level of each tick, the percent from `pick(readings, kernel)`.
    fn shed_run(series: &[(u8, u8, i32)], pick: fn(crate::sys::MemAvail, i32) -> Option<i64>) -> Vec<i32> {
        let lim = MemLimits::default();
        let mut t = MemTrack::default();
        series
            .iter()
            .map(|(l, v, k)| mem_decide(&mut t, *k, pick(crate::sys::MemAvail { level: Some(*l), vm: Some(*v) }, *k), &lim).level)
            .collect()
    }
    fn now(m: crate::sys::MemAvail, k: i32) -> Option<i64> {
        guard_avail(None, m, k)
    }

    #[test]
    fn the_shed_waits_for_the_kernel_on_the_m6_ramp_and_ignores_a_resting_busy_box() {
        use crate::sys::MemAvail;
        let ramp: Vec<_> = (0..M6_LEVEL.len()).map(|i| (M6_LEVEL[i], M6_VM[i], M6_KP[i])).collect();
        let lv = shed_run(&ramp, now);
        assert!(lv[..12].iter().all(|l| *l == 1), "{lv:?}");
        assert_eq!(lv[12], PRESSURE_CRITICAL, "critical after exhaustion: pressure 2 and 5 %");
        // A resting busy box: vm 34 falling to 12 and held, the level 76, pressure 1. No shed.
        let mut rest: Vec<(u8, u8, i32)> = (0..12u8).map(|i| (76, 34 - 2 * i, 1)).collect();
        rest.extend(std::iter::repeat_n((76, 12, 1), 30));
        assert!(shed_run(&rest, now).iter().all(|l| *l == 1));
        // Negative control: the min everywhere (the previous commit) sheds that box.
        let min_everywhere = |m: MemAvail, _: i32| m.effective().map(i64::from);
        assert!(shed_run(&rest, min_everywhere).iter().any(|l| *l >= PRESSURE_WARN));
        // Pressure unreadable: the level alone. The test file replaces everything.
        assert_eq!(guard_avail(None, MemAvail { level: Some(76), vm: Some(5) }, 0), Some(76));
        assert_eq!(guard_avail(Some(Some(50)), MemAvail { level: Some(9), vm: Some(5) }, 4), Some(50));
        assert_eq!(guard_avail(Some(None), MemAvail { level: Some(9), vm: Some(5) }, 4), None);
    }

    #[test]
    fn seventeen_percent_is_normal_but_fifteen_for_three_ticks_is_warn() {
        let (mut t, lim) = (MemTrack::default(), MemLimits::default());
        assert_eq!(mem_decide(&mut t, 1, Some(17), &lim).level, 1, "17% is above the warn line");
        assert_eq!(mem_decide(&mut t, 1, Some(15), &lim).level, 1, "tick 1");
        assert_eq!(mem_decide(&mut t, 1, Some(14), &lim).level, 1, "tick 2");
        let o = mem_decide(&mut t, 1, Some(13), &lim);
        assert_eq!(o.level, PRESSURE_WARN, "tick 3");
        assert!(o.reason.contains("available 13%"), "{}", o.reason);
        // A tick back over the line resets the count.
        let mut t = MemTrack::default();
        for a in [15, 15, 16, 15, 15] {
            assert_eq!(mem_decide(&mut t, 1, Some(a), &lim).level, 1, "{a}");
        }
        // Negative control: with the signal off (no percent), the same box stays normal.
        let mut t = MemTrack::default();
        for _ in 0..5 {
            assert_eq!(mem_decide(&mut t, 1, None, &lim).level, 1);
        }
    }

    #[test]
    fn eight_percent_is_critical_at_once() {
        let (mut t, lim) = (MemTrack::default(), MemLimits::default());
        assert_eq!(mem_decide(&mut t, 1, Some(9), &lim).level, 1);
        let o = mem_decide(&mut t, 1, Some(8), &lim);
        assert_eq!(o.level, PRESSURE_CRITICAL);
        assert!(o.reason.contains("available 8%"), "{}", o.reason);
    }

    #[test]
    fn the_percent_shed_ends_only_at_25_percent_with_the_kernel_normal() {
        let (mut t, lim) = (MemTrack::default(), MemLimits::default());
        for _ in 0..3 {
            mem_decide(&mut t, 1, Some(12), &lim);
        }
        assert_eq!(mem_decide(&mut t, 1, Some(20), &lim).level, PRESSURE_WARN, "20% is out of the warn band but not restored");
        assert_eq!(mem_decide(&mut t, 1, Some(24), &lim).level, PRESSURE_WARN, "24% still holds");
        assert_eq!(mem_decide(&mut t, 2, Some(40), &lim).level, PRESSURE_WARN, "plenty free but the kernel level is warn");
        assert_eq!(mem_decide(&mut t, 1, Some(25), &lim).level, 1, "25% and kernel normal: released");
        assert_eq!(mem_decide(&mut t, 1, Some(20), &lim).level, 1, "and it stays released at 20%");
    }

    #[test]
    fn the_kernel_level_counts_and_the_reason_names_it() {
        let (mut t, lim) = (MemTrack::default(), MemLimits::default());
        let o = mem_decide(&mut t, 4, None, &lim);
        assert_eq!((o.level, o.reason.as_str()), (PRESSURE_CRITICAL, "kernel level 4"));
        assert_eq!(mem_decide(&mut t, 1, Some(60), &lim), MemOut { level: 1, reason: "normal".into() });
        let tight = MemLimits { warn_pct: 40, warn_ticks: 1, ..MemLimits::default() };
        assert_eq!(mem_decide(&mut MemTrack::default(), 1, Some(30), &tight).level, PRESSURE_WARN);
    }


    fn c(id: &str, p: Priority, mb: u64) -> Cand {
        Cand { id: id.into(), priority: p, footprint: mb << 20 }
    }

    #[test]
    fn priority_and_limits_parse_strictly() {
        let p = |t: &str| parse_priority(&json::parse(t).unwrap());
        assert_eq!(p("{}"), Ok(Priority::Normal));
        assert_eq!(p(r#"{"priority":"background"}"#), Ok(Priority::Background));
        assert_eq!(p(r#"{"priority":"control"}"#), Ok(Priority::Control));
        assert_eq!(p(r#"{"priority":"critical"}"#), Ok(Priority::Critical));
        assert!(p(r#"{"priority":"high"}"#).is_err() && p(r#"{"priority":1}"#).is_err());
        assert!(p(r#"{"priority":"high"}"#).unwrap_err().contains("critical"), "the error lists every class");
        assert!(Priority::Background < Priority::Normal && Priority::Normal < Priority::Critical && Priority::Critical < Priority::Control);
        let l = |t: &str, k| parse_limit(&json::parse(t).unwrap(), k);
        assert_eq!(l(r#"{"limits":{"nofile":8192}}"#, "nofile"), Ok(Some(8192)));
        assert_eq!(l(r#"{"limits":{"nofile":8192}}"#, "nproc"), Ok(None));
        assert!(l(r#"{"limits":{"nproc":4}}"#, "nproc").is_err(), "below the minimum");
        assert!(l(r#"{"limits":{"nproc":64.5}}"#, "nproc").is_err());
        assert!(l(r#"{"limits":3}"#, "nproc").is_err());
        let b = |t: &str| parse_budget(&json::parse(t).unwrap());
        assert_eq!(b(r#"{"writeBudgetGbDay":8}"#), Ok(Some(8.0)));
        assert!(b(r#"{"writeBudgetGbDay":0}"#).is_err() && b(r#"{"writeBudgetGbDay":"8"}"#).is_err());
    }

    #[test]
    fn spawn_policy_lowers_workloads_and_keeps_a_process_reserve() {
        let w = spawn_policy(Priority::Normal, None, None, Some(2666), false);
        assert_eq!(w, SpawnPolicy { nice: Some(5), iopol: Some("utility"), nofile: DEFAULT_NOFILE, nproc: 2666 - NPROC_RESERVE, pcontrol_kill: false });
        let bg = spawn_policy(Priority::Background, Some(1024), Some(4000), Some(2666), false);
        assert_eq!((bg.nice, bg.iopol, bg.nofile, bg.nproc), (Some(10), Some("throttle"), 1024, 2666 - NPROC_RESERVE), "a row cannot take the reserve");
        let ctl = spawn_policy(Priority::Control, None, None, None, false);
        assert_eq!((ctl.nice, ctl.iopol, ctl.nproc), (None, None, DEFAULT_NPROC));
        let crit = spawn_policy(Priority::Critical, None, None, Some(2666), false);
        assert_eq!((crit.nice, crit.iopol, crit.nproc, crit.pcontrol_kill), (None, None, 2666 - NPROC_RESERVE, false), "critical: the supervisor's band, a workload's limits");
        // Negative control: with no reserve rule the row's ask (4000) would exceed the supervisor's own limit.
        assert!(spawn_policy(Priority::Normal, None, Some(4000), Some(2666), false).nproc < 2666);
        assert_eq!(spawn_policy(Priority::Normal, None, None, Some(100), false).nproc, LIMIT_MIN, "never 0");
    }

    #[test]
    fn taskpolicy_wraps_only_when_a_policy_and_the_tool_exist() {
        let argv = vec!["ollama".to_string(), "serve".to_string()];
        let (p, v) = wrap_argv("/x/ollama", &argv, Some("utility"), false, true);
        assert_eq!(p, TASKPOLICY);
        assert_eq!(v, ["/usr/sbin/taskpolicy", "-d", "utility", "/x/ollama", "serve"]);
        assert_eq!(wrap_argv("/x/ollama", &argv, Some("utility"), false, false), ("/x/ollama".into(), argv.clone()));
        assert_eq!(wrap_argv("/x/ollama", &argv, None, false, true), ("/x/ollama".into(), argv));
    }

    #[test]
    fn the_kill_mark_is_used_from_macos_26() {
        assert!(kill_mark_on(Some(25)) && kill_mark_on(Some(27)) && kill_mark_on(None));
        assert!(!kill_mark_on(Some(24)) && !kill_mark_on(Some(21)), "macOS 15 and 12: such a row would not start");
        assert!(bold_sys::darwin_major().is_some_and(|v| v >= 21), "{:?}", bold_sys::darwin_major());
    }

    #[test]
    fn the_pcontrol_mark_is_on_background_rows_and_on_an_opted_in_normal_row_only() {
        let mark = |p, opt| spawn_policy(p, None, None, Some(2666), opt).pcontrol_kill;
        assert!(mark(Priority::Background, false), "a background row is marked by default");
        assert!(!mark(Priority::Normal, false), "a normal row is not marked by default");
        assert!(mark(Priority::Normal, true), "a normal row is marked with the opt-in flag");
        let p = |t: &str| parse_pcontrol(&json::parse(t).unwrap());
        assert_eq!((p("{}"), p(r#"{"pcontrolKill":true}"#), p(r#"{"pcontrolKill":false}"#)), (Ok(false), Ok(true), Ok(false)));
        assert!(p(r#"{"pcontrolKill":"yes"}"#).is_err() && p(r#"{"pcontrolKill":1}"#).is_err());
        assert!(!mark(Priority::Control, true), "a control row is never marked, whatever the flag says");
        assert!(!mark(Priority::Critical, true), "a critical row is never marked, whatever the flag says");
        // On a critical row the flag is a contradiction, so a row error; on a normal row the same flag is fine.
        assert!(p(r#"{"priority":"critical","pcontrolKill":true}"#).is_err());
        assert_eq!(p(r#"{"priority":"critical","pcontrolKill":false}"#), Ok(false));
        assert_eq!(p(r#"{"priority":"normal","pcontrolKill":true}"#), Ok(true));
        let argv = vec!["ollama".to_string(), "serve".to_string()];
        let (p, v) = wrap_argv("/x/ollama", &argv, Some("throttle"), true, true);
        assert_eq!((p.as_str(), v.as_slice()), (TASKPOLICY, ["/usr/sbin/taskpolicy", "-d", "throttle", "-P", "kill", "/x/ollama", "serve"].map(String::from).as_slice()), "taskpolicy is the last exec before the program");
        // Negative control: with the flag off the argv carries no -P.
        assert!(!wrap_argv("/x/ollama", &argv, Some("throttle"), false, true).1.contains(&"-P".to_string()));
        assert_eq!(wrap_argv("/x/ollama", &argv, Some("throttle"), true, false).0, "/x/ollama", "no taskpolicy, no wrapper");
        // BoldOS's launcher execs the program in `current`, and that exec drops the mark: a marked row starts the program.
        let root = std::env::temp_dir().join(format!("bold-mark-{}", std::process::id()));
        std::fs::create_dir_all(root.join("current/bin")).unwrap();
        std::fs::write(root.join("current/bin/boldos"), "").unwrap();
        let at = |p: &str| root.join(p).to_string_lossy().into_owned();
        let last = |p: &str, mark| wrap_argv(&at(p), &argv[..1], Some("throttle"), mark, true).1.pop().unwrap();
        assert_eq!(last("bin/boldos", true), at("current/bin/boldos"));
        assert_eq!(last("bin/boldos", false), at("bin/boldos"), "no mark, no change");
        assert_eq!(last("bin/other", true), at("bin/other"), "not a launcher");
        let _ = std::fs::remove_dir_all(&root);
        // pbi_flags: throttle 0x200 and suspend 0x400 are other actions; only both bits are kill.
        assert!(is_marked_kill(0x600 | 0x1) && !is_marked_kill(0x200) && !is_marked_kill(0x400) && !is_marked_kill(0));
    }

    #[test]
    fn shed_order_background_first_largest_first_never_control() {
        let cands = [c("ui", Priority::Normal, 300), c("llm", Priority::Normal, 9000), c("idx", Priority::Background, 100), c("big-bg", Priority::Background, 2000), c("verify", Priority::Control, 99_999)];
        assert!(shed_order(1, &cands, 0).is_empty(), "normal pressure sheds nothing");
        assert_eq!(shed_order(PRESSURE_WARN, &cands, 0), ["big-bg", "idx"], "warn: background only");
        assert_eq!(shed_order(PRESSURE_CRITICAL, &cands, 0), ["big-bg", "idx", "llm", "ui"], "critical: then normal, largest first");
        // A row below the minimum is never shed (it frees nothing): idx (100) and ui (300) drop out at min 500.
        assert_eq!(shed_order(PRESSURE_CRITICAL, &cands, 500 << 20), ["big-bg", "llm"]);
        assert_eq!(shed_min(Some(16 << 30)), SHED_MIN_BYTES, "16 GB: 1 % is 164 MB, so 256 MB");
        assert_eq!(shed_min(Some(64 << 30)), (64 << 30) / 100, "64 GB: 1 % is 655 MB");
        // Negative control: a pure largest-first order would pick the control row and the big normal row first.
        let mut naive = cands.to_vec();
        naive.sort_by(|a, b| b.footprint.cmp(&a.footprint));
        assert_eq!(naive[0].id, "verify");
        assert_ne!(shed_order(PRESSURE_CRITICAL, &cands, 0)[0], naive[0].id);
    }

    #[test]
    fn shed_order_critical_rows_go_last_and_never_at_warn() {
        let cands = [c("mes", Priority::Critical, 50_000), c("ui", Priority::Normal, 300), c("llm", Priority::Normal, 9000), c("idx", Priority::Background, 100), c("big-bg", Priority::Background, 2000), c("cell", Priority::Critical, 4000), c("verify", Priority::Control, 99_999)];
        assert!(shed_order(1, &cands, 0).is_empty());
        assert_eq!(shed_order(PRESSURE_WARN, &cands, 0), ["big-bg", "idx"], "warn: never a critical row");
        assert_eq!(shed_order(PRESSURE_CRITICAL, &cands, 0), ["big-bg", "idx", "llm", "ui", "mes", "cell"], "critical: background, normal, then critical; never control");
        // Negative control: largest-first within the eligible rows would put the critical row first.
        let mut naive: Vec<&Cand> = cands.iter().filter(|c| c.priority != Priority::Control).collect();
        naive.sort_by_key(|c| std::cmp::Reverse(c.footprint));
        assert_eq!(naive[0].id, "mes");
        assert_ne!(shed_order(PRESSURE_CRITICAL, &cands, 0)[0], naive[0].id);
    }

    #[test]
    fn shed_and_restore_timing() {
        assert!(!shed_due(1, 0.0, 1e12, 1.0));
        assert!(shed_due(PRESSURE_WARN, 0.0, SHED_GAP_WARN_MS, 1.0));
        assert!(!shed_due(PRESSURE_WARN, 1000.0, SHED_GAP_WARN_MS, 1.0));
        assert!(shed_due(PRESSURE_CRITICAL, 1000.0, 1000.0 + SHED_GAP_CRITICAL_MS, 1.0));
        assert!(shed_due(PRESSURE_WARN, 1000.0, 1000.0 + SHED_GAP_WARN_MS / 10.0, 0.1), "scaled");
        // The clock went back an hour after the last shed and the last restore.
        assert!(shed_due(PRESSURE_WARN, 1e9 + 3.6e6, 1e9, 1.0));
        assert!(restore_due(Some(0.0), 1e9 + 3.6e6, 1e9, 1.0));
        assert!(!restore_due(None, 0.0, 1e12, 1.0));
        assert!(!restore_due(Some(1000.0), 0.0, 1000.0 + RESTORE_CALM_MS - 1.0, 1.0));
        assert!(restore_due(Some(1000.0), 0.0, 1000.0 + RESTORE_CALM_MS, 1.0));
        assert!(!restore_due(Some(0.0), 1e9, 1e9 + 1.0, 1.0), "one row per gap");
    }

    #[test]
    fn write_budget_throttles_then_stops() {
        let b = budget_bytes(Some(1.0));
        assert_eq!(b, 1_000_000_000);
        assert_eq!(write_act(b - 1, b), WriteAct::Within);
        assert_eq!(write_act(b, b), WriteAct::Throttle);
        assert_eq!(write_act(2 * b - 1, b), WriteAct::Throttle);
        assert_eq!(write_act(2 * b, b), WriteAct::Stop);
        assert_eq!(budget_bytes(None), 64_000_000_000);
    }

    #[test]
    fn volume_signal_is_split_by_reaped_child_time() {
        // The fixture is a real `ioreg -r -c IOBlockStorageDriver -l -d 2 -w0` of an Apple silicon Mac: the internal SSD
        // (15,284,985,741,312 bytes written) beside disk-image drivers and a card-reader driver with no media.
        let captured = include_str!("fixtures/ioreg-storage-captured.txt");
        assert_eq!(parse_ioreg_writes(captured), Some(15_284_985_741_312), "only the internal disk's driver counts");
        // A synthetic external disk: the same internal block, then a USB disk whose media icon is External.icns.
        let external = captured.replace("Internal.icns", "External.icns");
        assert_eq!(parse_ioreg_writes(&external), None, "an external disk is not charged to a row");
        let both = format!("{captured}{}", captured.replace("Internal.icns", "External.icns").replace("15284985741312", "999999999999"));
        assert_eq!(parse_ioreg_writes(&both), Some(15_284_985_741_312), "Time Machine writes to an external disk do not move the counter");
        // Negative control: the old rule (sum every driver) would count the external disk too.
        let every: u64 = both.match_indices("\"Bytes (Write)\"=").map(|(i, k)| both[i + k.len()..].chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u64>().unwrap()).sum();
        assert_eq!(every, 15_284_985_741_312 + 999_999_999_999 + 0, "the fixture holds an external counter the new rule skips");
        assert_eq!(parse_ioreg_writes("nothing"), None);
        let w = |a: u64, b: u64, c: u64| vec![("a".to_string(), a), ("b".to_string(), b), ("c".to_string(), c)];
        assert_eq!(split_unexplained(900, &w(1, 2, 0)), vec![("a".to_string(), 300), ("b".to_string(), 600)]);
        assert!(split_unexplained(900, &w(0, 0, 0)).is_empty(), "no row reaped a child: nobody is charged");
        assert!(split_unexplained(0, &w(1, 1, 1)).is_empty());
        let mut book = WriteBook::default();
        book.rows.entry("a".into()).or_default().bytes = 5;
        assert_eq!(book.add_inferred("a", 10), 15);
        assert_eq!(book.rows["a"].inferred, 10);
        let again = WriteBook::from_json(&json::parse(&json::to_string(&book.to_json())).unwrap());
        assert_eq!(again.rows["a"].inferred, 10);
    }

    #[test]
    fn write_book_counts_each_byte_once() {
        let day = crate::sys::utc_day(1_800_000_000_000.0);
        let day_start_us = day as u64 * 86_400_000_000;
        let mut book = WriteBook { day, ..WriteBook::default() };
        let old = day_start_us - 1; // started yesterday: its counter is a baseline
        let new = day_start_us + 5;
        assert_eq!(book.sample("r", &[(10, old, 5_000), (11, new, 300)], day_start_us), 300);
        assert_eq!(book.sample("r", &[(10, old, 5_700), (11, new, 400)], day_start_us), 300 + 700 + 100);
        // pid 11 is reused by another process (new start time): it starts from its own counter.
        assert_eq!(book.sample("r", &[(10, old, 5_700), (11, new + 9, 50)], day_start_us), 1100 + 50);
        // Round trip through the persisted form, then a supervisor restart samples the same counters: no double count.
        let mut again = WriteBook::from_json(&json::parse(&json::to_string(&book.to_json())).unwrap());
        assert_eq!(again, book);
        assert_eq!(again.sample("r", &[(10, old, 5_700), (11, new + 9, 50)], day_start_us), 1150);
        // A new day: counts go to 0, flags come back for the daemon to lift.
        again.rows.get_mut("r").unwrap().throttled = true;
        assert_eq!(again.roll(day + 1), vec![("r".to_string(), true, false)]);
        assert_eq!(again.rows["r"].bytes, 0);
        assert!(again.roll(day + 1).is_empty());
        // Negative control: counting a first-seen old process in full would charge yesterday's 5 000 bytes today.
        let mut naive = WriteBook::default();
        assert_eq!(naive.sample("r", &[(10, day_start_us, 5_000)], day_start_us), 5_000);
    }

    #[test]
    fn tree_walks_descendants_and_stops_at_the_cap() {
        let pairs = parse_ps("  10     1\n  11    10\n  12    11\n  13     1\n junk\n  14    12\n");
        assert_eq!(tree(10, &pairs), [10, 11, 12, 14]);
        assert_eq!(tree(13, &pairs), [13]);
        let bomb: Vec<PsRow> = (0..10_000).map(|i| (100 + i, 99, 0)).collect();
        assert_eq!(tree(99, &bomb).len(), TREE_MAX);
    }

    #[test]
    fn tree_includes_group_members_reparented_to_launchd() {
        // 10 leads its group; 11 is its child; 12 was reparented to launchd (ppid 1) but kept pgid 10; 13 is unrelated.
        let rows = parse_ps("10 1 10\n11 10 10\n12 1 10\n13 1 13\n");
        assert_eq!(tree(10, &rows), [10, 11, 12]);
        // Negative control: the ppid walk alone (the old behaviour) misses 12.
        let old: Vec<PsRow> = rows.iter().map(|&(p, pp, _)| (p, pp, 0)).collect();
        assert_eq!(tree(10, &old), [10, 11]);
    }

    #[test]
    fn state_round_trips() {
        let mut st = State { level: 4, last_shed: 5.0, calm_since: Some(7.0), last_restore: 1.0, ..State::default() };
        st.shed.push(Shed { id: "llm".into(), at: 5.0, level: 4, footprint: 9 << 30 });
        let back = State::from_json(&json::parse(&json::to_string(&st.to_json())).unwrap());
        assert_eq!(back, st);
        assert!(back.is_shed("llm") && !back.is_shed("ui"));
    }

    /// A fake world with a clock: the volume counter rises by (`outside` + the row's rate unless it is frozen) per second.
    struct World {
        t: f64,
        vol: u64,
        row: f64,
        outside: f64,
        frozen: bool,
        marker: bool,
        log: Vec<String>,
        freeze_ok: bool,
        volume_ok: bool,
        marker_ok: bool,
        /// Seconds the row ran unfrozen (what a runaway writer gets to write in).
        free_s: f64,
    }
    impl World {
        fn new(row: f64, outside: f64) -> World {
            World { t: 0.0, vol: 1_000_000, row, outside, frozen: false, marker: false, log: Vec::new(), freeze_ok: true, volume_ok: true, marker_ok: true, free_s: 0.0 }
        }
    }
    impl PauseEnv for World {
        fn volume(&mut self) -> Option<u64> {
            self.volume_ok.then_some(self.vol)
        }
        fn now_s(&mut self) -> f64 {
            self.t
        }
        fn sleep_s(&mut self, s: f64) {
            self.t += s;
            if !self.frozen {
                self.free_s += s;
            }
            self.vol += ((self.outside + if self.frozen { 0.0 } else { self.row }) * s) as u64;
        }
        fn persist(&mut self, on: bool) -> bool {
            self.marker = on && self.marker_ok;
            self.log.push(format!("persist {on}"));
            self.marker == on
        }
        fn freeze(&mut self) -> bool {
            assert!(self.marker, "the paused state is persisted BEFORE the freeze");
            self.frozen = self.freeze_ok;
            self.log.push("freeze".into());
            self.freeze_ok
        }
        fn thaw(&mut self) {
            self.frozen = false;
            self.log.push("thaw".into());
        }
    }

    #[test]
    fn a_row_that_is_the_writer_is_stopped_after_two_passing_tests() {
        // The row writes 40 MB/s, nothing else does. Its share (what inferred bytes blame on it) is 40 MB/s.
        let mut w = World::new(40e6, 0.0);
        let mut seen = Vec::new();
        let (tests, v) = run_pause_tests(&mut w, 10.0, 60.0, 40e6, &mut |i, t| seen.push((i, t.passed)));
        assert_eq!(v, PauseVerdict::Writer);
        assert_eq!(seen, vec![(1, true), (2, true)]);
        assert!((tests[0].before - 40e6).abs() < 1.0 && tests[0].during == 0.0, "{tests:?}");
        assert!(!w.frozen && !w.marker, "thawed and unpersisted at the end");
        // Frozen through the gap: thawed only for the second test's `before` window; the marker stays on until the end.
        assert_eq!(w.log, ["persist true", "freeze", "thaw", "persist true", "freeze", "thaw", "persist false"]);
        assert!(w.t >= 2.0 * 20.0 + 60.0, "the tests are 60 s apart ({})", w.t);
        // The row ran free only in the two 10 s `before` windows (thawed tests with a free gap: 80 s).
        assert!(w.free_s <= 20.0 + 1e-9, "free {} s", w.free_s);
    }

    #[test]
    fn an_outside_writer_is_never_blamed_on_a_quiet_row() {
        // Negative control: the same inferred bytes (a 40 MB/s share), but the writer is outside the row: the counter
        // keeps rising at 40 MB/s while the row is frozen, so the test fails and the row is not stopped.
        let mut w = World::new(0.0, 40e6);
        let (tests, v) = run_pause_tests(&mut w, 10.0, 60.0, 40e6, &mut |_, _| {});
        assert_eq!(v, PauseVerdict::Outside);
        assert_eq!(tests.len(), 1, "the first failed test ends the run: a second would add nothing");
        assert!(!tests[0].passed && tests[0].before - tests[0].during < 1.0);
        assert!(!w.frozen && !w.marker, "a failed test thaws the row too");
    }

    #[test]
    fn a_row_that_writes_only_part_of_the_blamed_rate_is_not_stopped() {
        // The row writes 5 MB/s of the 40 MB/s the split blames on it; the outside writer does 35. The freeze
        // removes 5 MB/s, 12.5 % of the share: below the 80 % bar.
        let mut w = World::new(5e6, 35e6);
        let (_, v) = run_pause_tests(&mut w, 10.0, 60.0, 40e6, &mut |_, _| {});
        assert_eq!(v, PauseVerdict::Outside);
        // And at the other end: the freeze removes 32 MB/s of 40 (80 %): passes.
        assert!(pause_test(40e6, 8e6, 40e6).passed && !pause_test(40e6, 8.1e6, 40e6).passed);
        assert!(!pause_test(40e6, 0.0, 0.0).passed, "a zero share never passes");
        // m6 2026-12-11: a stale share larger than the volume's own rate. Old rule: 646e6 - 0.17e6 < 0.8 * 3.78e9, failed.
        assert!(pause_test(646e6, 0.17e6, 3.78e9).passed, "a frozen writer passes even with a stale, too-large share");
        // Negative control: with the same stale share, an outside writer that keeps writing still fails.
        assert!(!pause_test(646e6, 600e6, 3.78e9).passed);
    }

    #[test]
    fn the_second_test_can_fail_after_the_first_passes() {
        // The writer is the row, but it stops writing between the tests (a one-off burst): test 2 sees no drop.
        struct Burst(World, usize);
        impl PauseEnv for Burst {
            fn volume(&mut self) -> Option<u64> { self.0.volume() }
            fn now_s(&mut self) -> f64 { self.0.now_s() }
            fn sleep_s(&mut self, s: f64) { if s == 60.0 { self.0.row = 0.0; self.0.outside = 0.0; } self.0.sleep_s(s) }
            fn persist(&mut self, on: bool) -> bool { self.0.persist(on) }
            fn freeze(&mut self) -> bool { self.1 += 1; self.0.freeze() }
            fn thaw(&mut self) { self.0.thaw() }
        }
        let mut b = Burst(World::new(40e6, 0.0), 0);
        let (tests, v) = run_pause_tests(&mut b, 10.0, 60.0, 40e6, &mut |_, _| {});
        assert_eq!((tests.len(), v, b.1), (2, PauseVerdict::Outside, 2));
        assert!(tests[0].passed && !tests[1].passed);
    }

    #[test]
    fn an_experiment_that_cannot_run_is_inconclusive_and_always_thaws() {
        let mut w = World::new(40e6, 0.0);
        w.freeze_ok = false;
        let (tests, v) = run_pause_tests(&mut w, 10.0, 60.0, 40e6, &mut |_, _| {});
        assert_eq!((tests.len(), v), (0, PauseVerdict::Inconclusive));
        assert!(!w.frozen && !w.marker && w.log.last().map(String::as_str) == Some("persist false"));
        let mut w = World::new(40e6, 0.0);
        w.volume_ok = false;
        assert_eq!(run_pause_tests(&mut w, 10.0, 60.0, 40e6, &mut |_, _| {}).1, PauseVerdict::Inconclusive);
        assert_eq!(pause_verdict(&[], true), PauseVerdict::Outside);
    }

    #[test]
    fn a_row_is_not_frozen_when_its_marker_is_not_written() {
        let mut w = World::new(40e6, 0.0);
        w.marker_ok = false;
        let (tests, v) = run_pause_tests(&mut w, 10.0, 60.0, 40e6, &mut |_, _| {});
        assert_eq!((tests.len(), v), (0, PauseVerdict::Inconclusive));
        assert!(!w.log.contains(&"freeze".to_string()), "{:?}", w.log);
    }

    #[test]
    fn a_pause_test_needs_twice_the_budget_and_nine_tenths_of_the_split() {
        let b = 1_000_000;
        assert!(pause_due(2 * b, b, 0.9, false, 0.0, 0.0));
        assert!(!pause_due(2 * b - 1, b, 1.0, false, 0.0, 0.0), "under twice the budget in inferred bytes");
        assert!(!pause_due(10 * b, b, 0.89, false, 0.0, 0.0), "another row reaped children in the same window");
        assert!(!pause_due(10 * b, b, 1.0, true, 0.0, 0.0), "already stopped");
        let shares = vec![("a".to_string(), 95), ("b".to_string(), 5)];
        assert!((split_share(&shares, "a") - 0.95).abs() < 1e-9 && split_share(&shares, "zz") == 0.0 && split_share(&[], "a") == 0.0);
    }

    #[test]
    fn a_manual_start_lifts_a_stop_and_only_a_stop() {
        let mut book = WriteBook::default();
        book.rows.entry("a".into()).or_default().bytes = 50;
        assert!(!book.lift_stop("a"), "a row that is not stopped is left alone");
        assert_eq!(book.rows["a"].bytes, 50);
        {
            let r = book.rows.get_mut("a").unwrap();
            r.stopped = true;
            r.throttled = true;
            r.inferred = 40;
        }
        assert!(book.lift_stop("a"));
        let r = &book.rows["a"];
        assert_eq!((r.stopped, r.throttled, r.bytes, r.inferred), (false, false, 0, 0));
        assert!(!book.lift_stop("none"));
    }

    /// Review round 3, Astra #29 (2026-12-14): the throttle lowers by (pid, start), leaves a process that was already in
    /// the background alone, takes a child that forked from a lowered parent as ours, and is complete only when nothing
    /// is in flight or given up.
    #[test]
    fn the_throttle_plan_is_by_identity_and_respects_the_prior_policy() {
        let none = BTreeSet::new();
        let set = |v: &[(i32, u64)]| v.iter().copied().collect::<BTreeSet<_>>();
        let bg = Some(0x404010 | EXT_DARWINBG);
        let fg = Some(0x404010);
        // root 10 (normal), child 11 already in the background before us, child 12 normal.
        let tree: Vec<TpProc> = vec![(10, 100, 1, fg), (11, 110, 10, bg), (12, 120, 10, fg)];
        let p = throttle_plan(&tree, &none, &none, &none, &none, 0, 16);
        assert_eq!(p.queue, vec![(10, 100), (12, 120)]);
        assert_eq!(p.foreign, vec![(11, 110)], "already in the background with no lowered parent: its own policy, never touched");
        assert!(p.inherited.is_empty() && !p.complete, "nothing is confirmed yet");
        // In flight: not queued again, not complete.
        let p = throttle_plan(&tree, &none, &set(&[(11, 110)]), &set(&[(10, 100), (12, 120)]), &none, 0, 16);
        assert!(p.queue.is_empty() && !p.complete, "a job in flight is not done");
        // Confirmed: complete. A child that forked after its parent was lowered (it inherited the bit) is ours.
        let tree2: Vec<TpProc> = vec![(10, 100, 1, bg), (13, 130, 10, bg)];
        let p = throttle_plan(&tree2, &set(&[(10, 100)]), &none, &none, &none, 0, 16);
        assert_eq!(p.inherited, vec![(13, 130)]);
        assert!(p.complete);
        // A reused pid (same number, another start time) is a new process: queued, the old record does not cover it.
        let p = throttle_plan(&[(10, 999, 1, fg)], &set(&[(10, 100)]), &none, &none, &none, 0, 16);
        assert_eq!(p.queue, vec![(10, 999)]);
        // Given up: skipped, and the row is never complete.
        let p = throttle_plan(&[(10, 100, 1, fg)], &none, &none, &none, &set(&[(10, 100)]), 0, 16);
        assert!(p.queue.is_empty() && !p.complete);
        // Over the per-tick cap: the rest waits, not complete.
        let p = throttle_plan(&[(1, 1, 0, fg), (2, 2, 0, fg)], &none, &none, &none, &none, 0, 1);
        assert_eq!((p.queue.len(), p.complete), (1, false));
        // Negative control: a tree with nothing to do and nothing pending is complete.
        assert!(throttle_plan(&[], &none, &none, &none, &none, 0, 16).complete);
    }

    /// Review round 4 (Astra #4, Opus blocker, 2026-12-14): `ollama serve` is lowered and the row reads throttled; then
    /// it forks a runner, which inherits the bit. The tick records the runner (the row is still throttled), so the new
    /// day's lift owes it too. Red on the old code: only `throttle_plan` recorded inherited children, and it does not
    /// run once the row reads throttled (mirrored by the `throttled` gate in the old daemon).
    #[test]
    fn a_child_forked_after_the_row_reads_throttled_is_lifted_at_the_new_day() {
        let none = BTreeSet::new();
        let bg = Some(0x404010 | EXT_DARWINBG);
        let fg = Some(0x404010);
        let mut book = WriteBook { day: 5, ..Default::default() };
        let r = book.rows.entry("ollama".into()).or_default();
        r.throttled = true;
        r.lowered.insert((10, 100));
        // A tick while throttled: serve (10) forked a runner (13) and the runner a helper (14); 15 is a sibling root's
        // child that was in the background before us (settled), 16 a normal child of the runner.
        let tree: Vec<TpProc> = vec![(10, 100, 1, bg), (14, 140, 13, bg), (13, 130, 10, bg), (15, 150, 10, bg), (16, 160, 13, fg)];
        let settled: BTreeSet<_> = [(15, 150)].into_iter().collect();
        assert_eq!(track_inherited(book.rows.get_mut("ollama").unwrap(), &tree, &settled, 0), 2);
        book.roll(6);
        let owed = &book.rows["ollama"].lowered;
        assert!(owed.contains(&(13, 130)) && owed.contains(&(14, 140)), "the runner and its child are lifted too: {owed:?}");
        // Negative controls: the prior-policy process and a normal child are never ours to lift.
        assert!(!owed.contains(&(15, 150)) && !owed.contains(&(16, 160)));
        // With nothing lowered there is no inheritance: a background child is its own policy.
        assert!(inherited_of(&tree, &none, &none, 0).is_empty());
    }

    /// Review round 5 (Astra #10, 2026-12-14): `ollama serve` (10) is lowered; its worker 11 was in the background before
    /// BoldOS acted (foreign: settled). The supervisor restarts (guard.json written, then loaded). The every-tick
    /// inheritance scan must not take 11 as inherited, or the new day's lift gives it `taskpolicy -B`. Red on the old
    /// code: `tp_settled` was not in guard.json, so after the load 11 was recorded as owed.
    #[test]
    fn a_worker_in_the_background_before_the_throttle_is_not_lifted_after_a_restart() {
        let none = BTreeSet::new();
        let bg = Some(0x404010 | EXT_DARWINBG);
        let fg = Some(0x404010);
        let tree: Vec<TpProc> = vec![(10, 100, 1, fg), (11, 110, 10, bg)];
        let mut st = State::default();
        st.book.day = 5;
        // The throttle's tick: 10 is queued, 11 is foreign (settled); the worker then confirms 10.
        let plan = throttle_plan(&tree, &none, &st.tp_settled, &none, &none, st.settled_since_us, 16);
        assert_eq!((plan.queue.clone(), plan.foreign.clone()), (vec![(10, 100)], vec![(11, 110)]));
        st.tp_settled.extend(plan.foreign);
        let r = st.book.rows.entry("ollama".into()).or_default();
        r.lowered.insert((10, 100));
        r.throttled = true;
        // The restart, then a tick: 10 is in the background now (ours), 11 still (its own); 13 forked after the lowering.
        let tree: Vec<TpProc> = vec![(10, 100, 1, bg), (11, 110, 10, bg), (13, 130, 10, bg)];
        let mut back = State::load(&json::parse(&json::to_string(&st.to_json())).unwrap(), 200);
        assert_eq!(back.settled_since_us, 0, "the file records the foreign processes");
        let (settled, since) = (back.tp_settled.clone(), back.settled_since_us);
        track_inherited(back.book.rows.get_mut("ollama").unwrap(), &tree, &settled, since);
        back.book.roll(6);
        let owed = &back.book.rows["ollama"].lowered;
        assert!(!owed.contains(&(11, 110)), "a policy BoldOS never applied would be removed: {owed:?}");
        // Negative control: the child that inherited the bit from the lowered parent is still owed its lift.
        assert!(owed.contains(&(10, 100)) && owed.contains(&(13, 130)), "{owed:?}");
        // An older release's guard.json has no `tpSettled`: a background child that started before the load is left
        // alone; one that started after it inherited the bit from the lowered parent.
        let mut old = st.to_json();
        if let Value::Obj(fields) = &mut old {
            fields.retain(|(k, _)| k != "tpSettled" && k != "settledSince");
        }
        let mut up = State::load(&old, 120);
        assert!(up.tp_settled.is_empty() && up.settled_since_us == 120);
        let since = up.settled_since_us;
        track_inherited(up.book.rows.get_mut("ollama").unwrap(), &tree, &BTreeSet::new(), since);
        let owed = &up.book.rows["ollama"].lowered;
        assert!(!owed.contains(&(11, 110)) && owed.contains(&(13, 130)), "{owed:?}");
        assert!(throttle_plan(&tree, &BTreeSet::new(), &BTreeSet::new(), &none, &none, since, 16).foreign.contains(&(11, 110)));
    }

    /// Review round 6 (Opus, 2026-12-14): the round-5 line (`settled_since_us`) lasted for one restart only. An upgrade
    /// from a release without `tpSettled` while `ollama` (10) is throttled and its worker 11 was in the background
    /// before BoldOS acted: the first load sets the line, and 11 is left alone. But the row reads throttled, so
    /// `throttle_plan` never runs and 11 is never put in `tp_settled`. A second restart on the same budget day loaded a
    /// file that has `tpSettled`, so the line was 0, 11 was taken as inherited, and the new day's lift gave it
    /// `taskpolicy -B`. Red on the old code: the line was not persisted.
    #[test]
    fn the_settled_line_survives_a_second_restart() {
        let bg = Some(0x404010 | EXT_DARWINBG);
        let mut st = State::default();
        st.book.day = 5;
        let r = st.book.rows.entry("ollama".into()).or_default();
        r.lowered.insert((10, 100));
        r.throttled = true;
        let mut old = st.to_json();
        if let Value::Obj(fields) = &mut old {
            fields.retain(|(k, _)| k != "tpSettled" && k != "settledSince");
        }
        // Restart 1 (the upgrade) at 120. 13 forks from the lowered parent at 130, after the lowering.
        let mut one = State::load(&old, 120);
        let tree: Vec<TpProc> = vec![(10, 100, 1, bg), (11, 110, 10, bg), (13, 130, 10, bg)];
        let since = one.settled_since_us;
        track_inherited(one.book.rows.get_mut("ollama").unwrap(), &tree, &one.tp_settled.clone(), since);
        assert!(!one.book.rows["ollama"].lowered.contains(&(11, 110)) && one.tp_settled.is_empty());
        // Restart 2 at 200, the same budget day. 14 forks at 250, after it.
        let mut two = State::load(&json::parse(&json::to_string(&one.to_json())).unwrap(), 200);
        let tree: Vec<TpProc> = vec![(10, 100, 1, bg), (11, 110, 10, bg), (13, 130, 10, bg), (14, 250, 10, bg)];
        let (settled, since) = (two.tp_settled.clone(), two.settled_since_us);
        track_inherited(two.book.rows.get_mut("ollama").unwrap(), &tree, &settled, since);
        two.book.roll(6);
        let owed = &two.book.rows["ollama"].lowered;
        assert!(!owed.contains(&(11, 110)), "a policy BoldOS never applied would be removed: {owed:?}");
        // Negative control: children forked after the lowering are still owed their lift, before and after restart 2.
        assert!(owed.contains(&(10, 100)) && owed.contains(&(13, 130)) && owed.contains(&(14, 250)), "{owed:?}");
        assert_eq!(two.settled_since_us, 120, "the line is kept from the first load");
        // A fresh state writes 0 and reads 0 back: no line where there is no doubt.
        assert_eq!(State::load(&State::default().to_json(), 999).settled_since_us, 0);
    }

    /// Review round 4 (Astra #4, 2026-12-14): an owed lift is kept until the process is definitively gone, and a lift
    /// that failed `TP_TRIES` times is tried again at a slow rate instead of being dropped.
    #[test]
    fn an_owed_lift_is_never_dropped_while_its_process_lives() {
        // A failed start-time read of a live process is not "gone"; a reused pid or a missing pid is.
        assert!(!identity_gone(100, None, true), "a transient read failure keeps the record");
        assert!(identity_gone(100, Some(999), true), "a reused pid is another process");
        assert!(identity_gone(100, None, false), "no process has the pid");
        assert!(!identity_gone(100, Some(100), true), "negative control: the same process");
        // Under TP_TRIES: every tick. Past it: once per retry interval, never never.
        assert!(lift_due(0, Some(1000.0), 1001.0, LIFT_RETRY_MS));
        assert!(lift_due(TP_TRIES - 1, Some(1000.0), 1001.0, LIFT_RETRY_MS));
        assert!(!lift_due(TP_TRIES, Some(1000.0), 1001.0, LIFT_RETRY_MS), "slowed down after the error event");
        assert!(lift_due(TP_TRIES + 7, Some(1000.0), 1000.0 + LIFT_RETRY_MS, LIFT_RETRY_MS), "but tried again");
        assert!(lift_due(TP_TRIES, None, 0.0, LIFT_RETRY_MS), "after a restart: at once");
    }

    #[test]
    fn the_lowered_record_survives_a_new_day_and_a_restart() {
        let mut book = WriteBook { day: 5, ..Default::default() };
        let r = book.rows.entry("a".into()).or_default();
        r.throttled = true;
        r.lowered.insert((42, 4200));
        assert_eq!(book.roll(6), vec![("a".to_string(), true, false)]);
        assert!(!book.rows["a"].throttled, "the day's throttle decision ends");
        assert!(book.rows["a"].lowered.contains(&(42, 4200)), "the lift is owed until it is confirmed");
        let back = WriteBook::from_json(&book.to_json());
        assert_eq!(back.rows["a"].lowered, book.rows["a"].lowered, "persisted in guard.json");
    }

    #[test]
    fn dropping_inferred_bytes_keeps_the_measured_ones() {
        let mut book = WriteBook::default();
        book.rows.entry("a".into()).or_default().bytes = 100;
        book.add_inferred("a", 900);
        assert_eq!(book.drop_inferred("a"), 900);
        assert_eq!((book.rows["a"].bytes, book.rows["a"].inferred), (100, 0));
        assert_eq!(book.drop_inferred("none"), 0);
    }

    const MIN_MS: f64 = 60_000.0;

    #[test]
    fn outside_verdicts_back_off_5_10_20_30_minutes_then_stay_at_30() {
        let (mut st, mut now) = (State::default(), 1_000.0 * MIN_MS);
        let mut got = Vec::new();
        for _ in 0..6 {
            let c = st.cool_down("r", PauseVerdict::Outside, now, 1.0).unwrap();
            got.push((c.until_ms - now) / MIN_MS);
            now = c.until_ms + 1.0;
        }
        assert_eq!(got, vec![5.0, 10.0, 20.0, 30.0, 30.0, 30.0]);
        assert_eq!(cool_after(9, PauseVerdict::Outside), (1800.0, 3));
        assert_eq!(cool_after(0, PauseVerdict::Writer), (0.0, 0));
        assert!(st.cool_down("r", PauseVerdict::Writer, now, 1.0).is_none());
        // the scale shortens it the way it shortens PAUSE_GAP_S
        let mut st = State::default();
        assert_eq!(st.cool_down("r", PauseVerdict::Outside, 0.0, 0.05).unwrap().until_ms, 15_000.0);
    }

    #[test]
    fn an_inconclusive_verdict_cools_5_minutes_and_keeps_the_level() {
        let mut st = State::default();
        assert_eq!(cool_after(2, PauseVerdict::Inconclusive), (300.0, 2));
        let c = st.cool_down("r", PauseVerdict::Inconclusive, 0.0, 1.0).unwrap();
        assert_eq!((c.until_ms, c.level), (5.0 * MIN_MS, 0));
        st.cool_down("r", PauseVerdict::Outside, c.until_ms, 1.0);
        let c = st.cool_down("r", PauseVerdict::Inconclusive, 20.0 * MIN_MS, 1.0).unwrap();
        assert_eq!((c.until_ms - 20.0 * MIN_MS, c.level), (5.0 * MIN_MS, 1), "the level the Outside raised stays");
        assert_eq!((st.cool_down("r", PauseVerdict::Outside, 30.0 * MIN_MS, 1.0).unwrap().until_ms - 30.0 * MIN_MS) / MIN_MS, 10.0);
    }

    #[test]
    fn no_test_is_due_in_a_cool_down_but_measured_bytes_still_stop() {
        let (b, mut st) = (1_000_000u64, State::default());
        let until = st.cool_down("r", PauseVerdict::Outside, 0.0, 1.0).unwrap().until_ms;
        // inferred bytes keep counting: far past twice the budget, still no test until the cool-down ends
        for &(t, inferred) in &[(1.0, 2 * b), (60_000.0, 20 * b), (until - 1.0, 100 * b)] {
            assert!(!pause_due(inferred, b, 1.0, false, t, st.cool_until("r")), "at {t} ms");
        }
        assert!(pause_due(100 * b, b, 1.0, false, until, st.cool_until("r")), "due the moment it ends");
        assert!(pause_due(2 * b, b, 1.0, false, 1.0, st.cool_until("other")), "another row is not cooled");
        assert_eq!(write_act(2 * b, b), WriteAct::Stop, "measured bytes are not part of the cool-down");
    }

    #[test]
    fn the_back_off_resets_after_an_hour_with_no_test_due() {
        let mut st = State::default();
        st.cool_down("r", PauseVerdict::Outside, 0.0, 1.0);
        let until = st.cool_down("r", PauseVerdict::Outside, 5.0 * MIN_MS, 1.0).unwrap().until_ms; // 15 min, level 2
        assert!(!st.cool_tick("r", false, until - 1.0, 1.0), "not inside the cool-down");
        assert!(!st.cool_tick("r", true, until + 30.0 * MIN_MS, 1.0), "a test was due: the hour starts again");
        assert!(!st.cool_tick("r", false, until + 89.0 * MIN_MS, 1.0));
        assert!(st.cool_tick("r", false, until + 90.0 * MIN_MS, 1.0));
        assert_eq!(st.cool_until("r"), 0.0);
        assert_eq!(st.cool_down("r", PauseVerdict::Outside, 0.0, 1.0).unwrap().level, 1, "back at 5 minutes");
        assert!(!st.cool_tick("none", false, 1e12, 1.0));
    }

    #[test]
    fn the_back_off_resets_at_the_day_roll_and_a_manual_start() {
        let mut st = State::default();
        st.book.day = 7;
        st.cool_down("a", PauseVerdict::Outside, 0.0, 1.0);
        st.cool_down("b", PauseVerdict::Outside, 0.0, 1.0);
        st.roll(7);
        assert_eq!(st.cool.len(), 2, "the same day keeps it");
        st.shed = ["a", "b"].map(|id| Shed { id: id.into(), at: 1.0, level: 4, footprint: 1 }).into();
        assert_eq!(st.manual_start("a"), (false, true));
        assert!(!st.is_shed("a") && st.is_shed("b"), "a started row can be shed again");
        assert_eq!((st.cool_until("a"), st.cool.len()), (0.0, 1));
        st.roll(8);
        assert!(st.cool.is_empty() && st.book.day == 8);
    }

    #[test]
    fn the_back_off_round_trips_through_guard_json() {
        let mut st = State::default();
        st.cool_down("r", PauseVerdict::Outside, 1_765_000_000_000.0, 1.0);
        st.cool_down("r", PauseVerdict::Outside, 1_765_000_400_000.0, 1.0);
        let back = State::from_json(&json::parse(&json::to_string(&st.to_json())).unwrap());
        assert_eq!(back.cool, st.cool);
        assert_eq!((back.cool["r"].level, back.cool_until("r")), (2, 1_765_000_400_000.0 + 600_000.0));
        assert!(State::from_json(&json::parse("{}").unwrap()).cool.is_empty(), "an old guard.json has none");
    }

    #[test]
    fn the_paused_marker_round_trips() {
        let v = paused_to_json("row", 123, 456_789, &[-123, 5]);
        let back = paused_from_json(&json::parse(&json::to_string(&v)).unwrap()).unwrap();
        assert_eq!(back, ("row".to_string(), 123, 456_789, vec![-123, 5]));
        assert!(paused_from_json(&json::parse("{}").unwrap()).is_none());
    }
}
