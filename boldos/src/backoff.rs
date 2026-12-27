//! The restart policy (scripts/sup/backoff.mjs, §D "Restart policy"). Pure.
//!
//!   * exponential backoff 1 s → 5 min cap;
//!   * the failure count resets after 10 min healthy (the child ran that long before this exit);
//!   * `restart.max` failures (default 5) inside `restart.windowMin` (default 10): a timer is `failed`; a server waits 5,
//!     15, 30, then 60 min and gets one try after each pause (`PAUSES_MIN`), or with `restart.coolOffMin` always that long;
//!   * exit 78 (`EX_CONFIG`) → `failed` at once;
//!   * a memory kill of a row (any tier but `core`) or of its child that the lifeboat's kill record (`kills.json`) explains is
//!     `hold` (no failure counted) until the lifeboat is calm again (`record_exit` decides; 2026-11-04).
//!   * a lifeboat kill of the row's own process (pid + start time in `lifeboat.jsonl` or `kills.json`) under memory
//!     pressure is `hold` for a row of any tier until the record rule AND the supervisor's own memory
//!     guard read normal (`lifeboat_exit` and `record_exit` decide; 2026-12-12, after L9 on the test Mac).
//!
//! Under s6 this runs in `bold finish` (the service dir's ./finish), once per exit, so the policy
//! holds even while the controller is down.

use crate::guard::PRESSURE_WARN;
use crate::registry::Row;
use crate::state::{Bo, HoldBy, KillRecord, Policy, RecordedKill};

pub const BASE_MS: f64 = 1000.0;
pub const CAP_MS: f64 = 5.0 * 60_000.0;
pub const HEALTHY_RESET_MS: f64 = 10.0 * 60_000.0;
pub const EX_CONFIG: i32 = 78;
/// The pauses of a server that used up its restarts, in minutes; the last one repeats for ever. Until 2026-12-24 it
/// stayed down until a person started it: a hub that crashed for a passing reason was a Mac without messages.
pub const PAUSES_MIN: [f64; 4] = [5.0, 15.0, 30.0, 60.0];

/// Delay before restart attempt n (1-based): 1 s, 2 s, 4 s … capped at 5 min.
pub fn delay_ms(n: usize) -> f64 {
    if n < 1 {
        return BASE_MS;
    }
    CAP_MS.min(BASE_MS * 2f64.powi((n - 1).min(30) as i32))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub started_at: f64,
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Restart(f64),
    Failed,
    Hold(HoldBy),
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    /// The failures that count, this exit included.
    pub failures: Vec<f64>,
    /// Pauses taken since the last healthy run, this one included.
    pub pauses: u32,
    pub action: Action,
    pub why: String,
}

/// A kill this old no longer explains an exit.
pub const KILL_WINDOW_MS: f64 = 10.0 * 60_000.0;

/// The `why` values of the kill record that are a MEMORY kill under pressure: hold, do not count. Every other why
/// (cpu-spin, io-hog, disk-fill, disk, cpu, and runaway outside a pressure episode) is the service misbehaving on its own:
/// it restarts, counts and backs off, so a leaker or a disk-filler reaches `failed` instead of looping (review finding 1,
/// 2026-11-04).
pub fn holds_for(why: &str, acting: bool) -> bool {
    matches!(why, "policy" | "disposable" | "grower" | "last-resort") || (why == "runaway" && acting)
}

/// What does the lifeboat's kill record say about this exit? It looks for this service in the kill list (within 10 min):
///   - the service pid itself (+ start time, ±1 s, when both are known), or
///   - a CHILD of the service: kill.pgid == the service pid (s6 runs ./run with setsid, so the service leads its group)
///     and the kill is after the service started. The service then exits with a code, not a signal.
///
/// Three outcomes, like `lifeboat_exit` (round-2 #26, 2026-12-14): `Hold` a memory kill (`holds_for`), or, with no listed
/// kill, a SIGKILL while the lifeboat is acting (the list may have missed it); `Count` a listed kill that is not one (the
/// record names this process, and its CPU or disk kind is the answer: no later rule may make it a shed); `None` when the
/// record does not explain the exit.
///
/// A record that names this exact process (its pid and its start time, both known) is as good as the lifeboat's own line:
/// `HoldBy::Lifeboat`, which also holds a `core` row. The record is written before the SIGTERM and the line after it, so a
/// row that ends at once is judged with the record alone (2026-12-26). Two exceptions stay `HoldBy::Record`:
///   - `runaway`: the line judges it by the kernel's level, which the record does not have;
///   - an end by another signal than the lifeboat's own two (a crash).
///
/// The record also lists a kill that the lifeboat took back a moment later, because the process had ended by itself: such
/// an end is held too, `HOLD_MAX_MS` at most. Pure.
pub fn record_exit(signal: Option<&str>, pid: Option<i32>, start_us: Option<u64>, record: &KillRecord, now: f64) -> Option<LifeboatExit> {
    if let Some(pid) = pid {
        let start_s = start_us.map(|s| (s / 1_000_000) as i64);
        let recent = |k: &&RecordedKill| now - k.ts < KILL_WINDOW_MS;
        let own = own_kill(pid, start_s, record, now);
        let child = || record.kills.iter().filter(recent).find(|k| {
            k.pgid == pid && k.pid != pid && start_s.is_none_or(|s| k.ts >= (s - 1) as f64 * 1000.0)
        });
        let exact = by_lifeboat(signal) && own.is_some_and(|k| k.start_s != 0 && start_s.is_some() && k.why != "runaway");
        let by = if exact { HoldBy::Lifeboat } else { HoldBy::Record };
        if let Some((k, whom)) = own.map(|k| (k, "it")).or_else(|| child().map(|k| (k, "its child"))) {
            let why = if k.why.is_empty() { "?" } else { k.why.as_str() };
            return Some(match holds_for(&k.why, record.acting) {
                true => LifeboatExit::Hold(by, format!("the kill record names {whom} ({why})")),
                false => LifeboatExit::Count(format!("the kill record names {whom} ({why}): counted")),
            });
        }
    }
    (signal == Some("SIGKILL") && record.acting).then(|| LifeboatExit::Hold(HoldBy::Record, "SIGKILL while the lifeboat is acting".into()))
}

/// The listed kill of the process itself.
fn own_kill(pid: i32, start_s: Option<i64>, record: &KillRecord, now: f64) -> Option<&RecordedKill> {
    record.kills.iter().find(|k| {
        now - k.ts < KILL_WINDOW_MS && k.pid == pid && (k.start_s == 0 || start_s.is_none_or(|s| s.abs_diff(k.start_s) <= 1))
    })
}

/// Can the exit come from the lifeboat's own two signals? A service that handles SIGTERM ends with a code.
fn by_lifeboat(signal: Option<&str>) -> bool {
    matches!(signal, None | Some("SIGTERM" | "SIGKILL"))
}

/// Does the record name this exact process with a `runaway` kill? Only the lifeboat's line has the kernel's level that judges
/// it, and the line comes after the SIGTERM: `finish` looks for it once more before the record decides. Pure.
pub fn line_decides(signal: Option<&str>, pid: Option<i32>, start_us: Option<u64>, record: &KillRecord, now: f64) -> bool {
    let (Some(pid), Some(start)) = (pid, start_us) else { return false };
    by_lifeboat(signal) && own_kill(pid, Some((start / 1_000_000) as i64), record, now).is_some_and(|k| k.start_s != 0 && k.why == "runaway")
}

/// The pid record and the lifeboat read the same kernel start time (`p_start`) two ways; allow 1 ms between them.
/// A reused pid starts seconds or more later.
pub const LIFEBOAT_START_SLACK_US: u64 = 1000;

/// What a lifeboat line that names this exact process says about its exit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifeboatExit {
    /// A memory kill: hold the row (what the hold is for, and the reason).
    Hold(HoldBy, String),
    /// A CPU or disk kill (`runaway` on a calm kernel, `disk`, `cpu`, `cpu-spin`): the row misbehaved; it counts toward
    /// the failures and the backoff, and no memory rule may turn it into a shed (2026-12-14 review).
    Count(String),
}

/// Was this exit the lifeboat's kill of the row's own process? None: no lifeboat line names it, and the other rules decide.
///   * a line matches when its pid is the row's pid, its start time is the row's (within 1 ms: a reused pid does
///     not match), it is at most 10 min old and not from before the process started;
///   * it holds when the kill was for memory: a `last-resort`/`last-resort-group` line (it fires only at swap
///     exhaustion), or a `normal` line for `disposable`, `grower` or `policy` (the owner's policy file, at act or
///     critical), or `runaway` with the kernel at warn or worse on the line. `runaway` on a calm kernel, `disk`, `cpu`
///     and `cpu-spin` are the row misbehaving on its own:
///     they count, as in `holds_for` (review finding 1, 2026-11-04);
///   * no start time for the row, or no lifeboat log (`kills` empty): None. Pure.
pub fn lifeboat_exit(pid: Option<i32>, start_us: Option<u64>, kills: &[crate::state::LifeboatKill], now: f64) -> Option<LifeboatExit> {
    let (pid, start) = (pid?, start_us?);
    let started_ms = (start / 1000) as f64;
    let k = kills.iter().rev().find(|k| {
        k.pid == pid && k.start_us.abs_diff(start) <= LIFEBOAT_START_SLACK_US && now - k.ts < KILL_WINDOW_MS && k.ts >= started_ms - 1000.0
    })?;
    let memory = match k.tier.as_str() {
        "last-resort" | "last-resort-group" => true,
        "normal" => matches!(k.why.as_str(), "disposable" | "grower" | "policy") || (k.why == "runaway" && k.kernel_level >= PRESSURE_WARN),
        _ => false,
    };
    let why = if k.why.is_empty() { "?" } else { k.why.as_str() };
    Some(match memory {
        true => LifeboatExit::Hold(HoldBy::Lifeboat, format!("the lifeboat killed it ({} tier, {why}, kernel level {})", k.tier, k.kernel_level)),
        false => LifeboatExit::Count(format!("the lifeboat killed it for {why} ({} tier): counted", k.tier)),
    })
}

/// The hold reason of an exit, from the most exact evidence down: the lifeboat's own line for this process, then the
/// kill record (`memory`), then the process-control mark (`pcontrol`). A lifeboat CPU or disk kill
/// (`LifeboatExit::Count`) is the answer by itself: None, so the exit counts, and the memory rules are not asked
/// (before 2026-12-14 they were, and a marked row's SIGKILL under strain became a shed with no backoff). The memory
/// rules answer the same three ways (`record_exit`): a structured record of a CPU or disk kill (kills.json with no JSONL
/// line yet) is `Count` too, and the pcontrol rule is asked only when no record names the process (round-2 #26). Pure.
pub fn exit_hold(lifeboat: Option<LifeboatExit>, memory: impl FnOnce() -> Option<LifeboatExit>, pcontrol: impl FnOnce() -> Option<(HoldBy, String)>) -> Option<(HoldBy, String)> {
    let decided = |e: LifeboatExit| match e {
        LifeboatExit::Hold(by, why) => Some((by, why)),
        LifeboatExit::Count(_) => None,
    };
    match lifeboat {
        Some(e) => decided(e),
        None => match memory() {
            Some(e) => decided(e),
            None => pcontrol(),
        },
    }
}

/// The hold reason of a marked row's SIGKILL.
pub const PCONTROL_SHED: &str = "SIGKILL of a row marked taskpolicy -P kill, under low swap or memory pressure (shed)";

/// Is swap nearly used up (under 10 % of a non-empty swap area free)? `total` and `avail` are `vm.swapusage` bytes.
pub fn swap_is_low(total: u64, avail: u64) -> bool {
    total > 0 && avail.saturating_mul(10) < total
}

/// A SIGKILL of a row that was started under `taskpolicy -P kill` while swap is low, or while the lifeboat is acting or reads memory at act or worse: the
/// kernel's process-control kill, so a shed, not a failure (`Some(reason)` = hold it).
/// A SIGKILL of a marked row with the box calm is not explained by the mark: it counts as a failure. Pure.
pub fn pcontrol_shed(marked: bool, signal: Option<&str>, record: &KillRecord, swap_low: bool) -> Option<(HoldBy, String)> {
    let strained = swap_low || record.acting || record.high;
    (marked && signal == Some("SIGKILL") && strained).then(|| (HoldBy::Pcontrol, PCONTROL_SHED.into()))
}

/// The longest any hold lasts. Without a ceiling, a lifeboat stuck in `acting` would keep a service down forever, silently.
/// After it, the service starts again; if it is killed again, that is a new hold.
pub const HOLD_MAX_MS: f64 = 15.0 * 60_000.0;

/// Can a held child start again? The hold is `HOLD_MAX_MS` old, or the lifeboat is calm (level normal, not acting; a kill
/// record that says nothing reads calm).
/// `held_at` = when the held exit happened (the .bo lastExit.at); none = do not hold.
/// `guard_level`: Some(the supervisor's memory guard level, 1/2/4) for a lifeboat hold, which also waits for it to be
/// normal (below warn): with the record alone the row came back 1 s after the kill (the test Mac, L9, 0.1.25).
pub fn hold_clears(record: &KillRecord, held_at: Option<f64>, guard_level: Option<i32>, now: f64) -> bool {
    if held_at.is_none_or(|t| now - t >= HOLD_MAX_MS) {
        return true;
    }
    !record.acting && !record.high && guard_level.is_none_or(|l| l < PRESSURE_WARN)
}

/// The decision for one exit, from the failures that counted before it and the pauses taken since the last healthy run
/// (`PAUSES_MIN`). `oom`: the exit's hold (`exit_hold`).
pub fn on_exit(row: &Row, failures: &[f64], pauses: u32, exit: &Exit, oom: Option<(HoldBy, String)>) -> Decision {
    let (mut failures, mut pauses) = (failures.to_vec(), pauses);
    if exit.at - exit.started_at >= HEALTHY_RESET_MS {
        failures.clear();
        pauses = 0;
    }
    if exit.code == Some(0) && exit.signal.is_none() && !row.is_server() {
        return Decision { failures: Vec::new(), pauses, action: Action::Done, why: "clean exit".into() };
    }
    if exit.code == Some(EX_CONFIG) {
        return Decision { failures, pauses, action: Action::Failed, why: "exit 78 (EX_CONFIG): config error, not retried".into() };
    }
    // A core row is held only when the lifeboat's line or record names its exact process, or the kernel chose the victim.
    if let Some((by, why)) = oom.filter(|(by, _)| *by != HoldBy::Record || row.tier != "core") {
        let until = if by == HoldBy::Lifeboat { "memory pressure is normal" } else { "the lifeboat is calm" };
        return Decision { failures, pauses, action: Action::Hold(by), why: format!("{why}: held until {until}") };
    }
    let window_ms = row.restart_window_min * 60_000.0;
    failures.retain(|t| exit.at - t < window_ms);
    failures.push(exit.at);
    let n = failures.len();
    if row.is_server() && !row.on_demand() && row.restart_cool_off_min.is_none() && (n >= row.restart_max as usize || pauses > 0) {
        // One try after each pause: a crash after a pause does not get five quick restarts again. An on-demand row does not
        // pause: its next use clears `failed` and starts it.
        let min = PAUSES_MIN[(pauses as usize).min(PAUSES_MIN.len() - 1)];
        let pauses = pauses.saturating_add(1);
        let why = format!("it keeps failing; try {pauses} after a pause of {} min", fmt_num(min));
        return Decision { failures, pauses, action: Action::Restart(min * 60_000.0), why };
    }
    if n >= row.restart_max as usize {
        let why = format!("{} failures in {} min", n, fmt_num(row.restart_window_min));
        // `restart.coolOffMin`: a service that fails while something outside it is down (a tunnel
        // through an internet outage, 2026-11-14) must not stay down after the cause is gone. It
        // waits out the cool-off and tries again, as often as it takes. The failures stay in the
        // window, so the backoff state shows why; it is `backoff`, not `failed`, and still bad.
        if let Some(min) = row.restart_cool_off_min {
            let why = format!("{why}; cooling off {} min, then retrying (restart.coolOffMin)", fmt_num(min));
            return Decision { failures, pauses, action: Action::Restart(min * 60_000.0), why };
        }
        return Decision { failures, pauses, action: Action::Failed, why };
    }
    let what = match (&exit.signal, exit.code) {
        (Some(s), _) => s.clone(),
        (None, Some(c)) => format!("exit {c}"),
        (None, None) => "exit null".into(),
    };
    Decision { failures, pauses, action: Action::Restart(delay_ms(n)), why: format!("{what}; attempt {n} of {}", row.restart_max) }
}

/// When a timer row runs next, from its normal slot `next`. A row that gave up (`failed`) waits out one restart window
/// after its last exit, then takes its slots again: no internet for five minutes ended the health report of a Mac until
/// its next restart (2026-12-23). It still reads `failed` until that run. `None` after exit 78: a config error is final.
/// The pause is never longer than one window from `now`, also when the clock moved back after the exit.
pub fn timer_next(row: &Row, failed: bool, last_exit: Option<(Option<i32>, f64)>, next: Option<f64>, now: f64) -> Option<f64> {
    if !failed {
        return next;
    }
    let Some((code, at)) = last_exit else { return next };
    if code == Some(EX_CONFIG) {
        return None;
    }
    next.map(|n| n.max(at.min(now) + row.restart_window_min * 60_000.0))
}

/// A server that an older release left `failed`: planned to be tried after the first pause. None: nothing to do. A config
/// error (exit 78) stays final, and a timer has its own rule (`timer_next`).
pub fn tried_again(bo: &Bo, server: bool, now: f64) -> Option<Bo> {
    let config = bo.last_exit.as_ref().is_some_and(|e| e.code == Some(EX_CONFIG));
    (bo.policy == Policy::Failed && server && !config).then(|| Bo {
        failures: Vec::new(),
        pauses: 1,
        policy: Policy::Backoff { until: now + PAUSES_MIN[0] * 60_000.0 },
        ..bo.clone()
    })
}

pub fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 { format!("{}", x as i64) } else { format!("{x}") }
}

/// Signal number → name, for the finish script's exit record (macOS numbering).
pub fn signal_name(n: i32) -> String {
    let s = match n {
        1 => "SIGHUP", 2 => "SIGINT", 3 => "SIGQUIT", 4 => "SIGILL", 5 => "SIGTRAP", 6 => "SIGABRT", 8 => "SIGFPE",
        9 => "SIGKILL", 10 => "SIGBUS", 11 => "SIGSEGV", 13 => "SIGPIPE", 14 => "SIGALRM", 15 => "SIGTERM",
        24 => "SIGXCPU", 25 => "SIGXFSZ", 30 => "SIGUSR1", 31 => "SIGUSR2",
        _ => return format!("SIG{n}"),
    };
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: f64 = 1_811_000_000_000.0;
    fn server() -> Row {
        Row::test("srv-q", "server", "useful")
    }
    fn timer() -> Row {
        Row::test("tmr-q", "timer", "useful")
    }
    /// The hold views of the two rules.
    fn record_kill(signal: Option<&str>, pid: Option<i32>, start_us: Option<u64>, record: &KillRecord, now: f64) -> Option<(HoldBy, String)> {
        exit_hold(None, || record_exit(signal, pid, start_us, record, now), || None)
    }
    fn lifeboat_kill(pid: Option<i32>, start_us: Option<u64>, kills: &[crate::state::LifeboatKill], now: f64) -> Option<(HoldBy, String)> {
        exit_hold(lifeboat_exit(pid, start_us, kills, now), || None, || None)
    }
    fn exits(row: &Row, n: usize, gap_ms: f64, ran_ms: f64, code: Option<i32>, signal: Option<&str>) -> Decision {
        let mut st = Vec::new();
        let mut last = None;
        for i in 0..n {
            let at = T0 + i as f64 * gap_ms;
            let d = on_exit(row, &st, 0, &Exit { code, signal: signal.map(String::from), started_at: at - ran_ms, at }, None);
            st = d.failures.clone();
            last = Some(d);
        }
        last.unwrap()
    }
    fn quick(row: &Row, n: usize) -> Decision {
        exits(row, n, 20_000.0, 3_000.0, Some(1), None)
    }

    #[test]
    fn delay_doubles_and_caps_at_5_min() {
        assert_eq!([1, 2, 3, 4, 5].map(delay_ms), [1000.0, 2000.0, 4000.0, 8000.0, 16000.0]);
        assert_eq!(delay_ms(9), 256_000.0);
        assert_eq!(delay_ms(10), CAP_MS);
        assert_eq!(delay_ms(500), CAP_MS);
    }

    #[test]
    fn four_quick_failures_back_off_the_fifth_gives_up() {
        assert_eq!(quick(&server(), 4).action, Action::Restart(8000.0));
        let five = quick(&timer(), 5);
        assert_eq!(five.action, Action::Failed);
        assert!(five.why.contains("5 failures in 10 min"));
    }

    /// The lab, 2026-12-23: a hub killed five times in a minute stayed down after the kills had stopped.
    #[test]
    fn a_server_that_keeps_crashing_gets_one_try_after_each_longer_pause() {
        let row = server();
        let mut d = quick(&row, 5);
        let mut at = T0 + 80_000.0;
        let mut pauses = Vec::new();
        for _ in 0..6 {
            let Action::Restart(ms) = d.action else { panic!("{d:?}") };
            pauses.push(ms / 60_000.0);
            assert!(d.why.contains(&format!("try {} ", pauses.len())), "{}", d.why);
            let start = at + ms;
            at = start + 3000.0;
            d = on_exit(&row, &d.failures, d.pauses, &Exit { code: Some(1), signal: None, started_at: start, at }, None);
        }
        assert_eq!(pauses, [5.0, 15.0, 30.0, 60.0, 60.0, 60.0]);
        // Ten good minutes, then a crash: the count starts again.
        let good = on_exit(&row, &d.failures, d.pauses, &Exit { code: Some(1), signal: None, started_at: at, at: at + HEALTHY_RESET_MS }, None);
        assert_eq!((good.action, good.pauses), (Action::Restart(1000.0), 0));
        let mut lazy = server();
        lazy.on_demand_idle_min = Some(5.0);
        assert_eq!(quick(&lazy, 5).action, Action::Failed, "its next use starts it");
        // A memory hold takes no pause and keeps the count.
        let held = on_exit(&row, &d.failures, d.pauses, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: at, at: at + 1.0 }, Some((HoldBy::Lifeboat, "x".into())));
        assert_eq!((held.action, held.pauses), (Action::Hold(HoldBy::Lifeboat), d.pauses));
    }

    #[test]
    fn a_server_that_an_older_release_left_failed_is_tried_again_but_not_after_exit_78() {
        use crate::state::LastExit;
        let bo = |code| Bo { policy: Policy::Failed, last_exit: Some(LastExit { code: Some(code), signal: None, at: T0 }), ..Bo::default() };
        let b = tried_again(&bo(1), true, T0).unwrap();
        assert_eq!((b.policy, b.pauses), (Policy::Backoff { until: T0 + 300_000.0 }, 1));
        assert_eq!(tried_again(&bo(EX_CONFIG), true, T0), None);
        assert_eq!(tried_again(&bo(1), false, T0), None, "a timer has its own rule");
        assert_eq!(tried_again(&Bo::default(), true, T0), None);
    }

    #[test]
    fn failures_spread_wider_than_the_window_do_not_give_up() {
        assert!(matches!(exits(&server(), 5, 180_000.0, 3000.0, Some(1), None).action, Action::Restart(_)));
        assert_eq!(exits(&server(), 5, 120_000.0, 3000.0, Some(1), None).action, Action::Restart(PAUSES_MIN[0] * 60_000.0));
    }

    #[test]
    fn ten_minutes_healthy_resets_the_count_a_short_run_does_not() {
        let st = quick(&server(), 4).failures;
        let at = T0 + 5.0 * 20_000.0;
        let healthy = on_exit(&server(), &st, 0, &Exit { code: Some(1), signal: None, started_at: at - 11.0 * 60_000.0, at }, None);
        assert!(matches!(healthy.action, Action::Restart(_)));
        assert_eq!(healthy.failures.len(), 1);
        let short = on_exit(&server(), &st, 0, &Exit { code: Some(1), signal: None, started_at: at - 60_000.0, at }, None);
        assert_eq!(short.action, Action::Restart(PAUSES_MIN[0] * 60_000.0));
    }

    /// A tunnel, 2026-11-14: 5 crashes in 25 s during an internet outage, then `failed` until a
    /// human ran `boldctl restart`. With `restart.coolOffMin` it waits and tries again, every time.
    #[test]
    fn cool_off_retries_after_the_window_fills_and_never_gives_up() {
        let mut row = server();
        row.restart_cool_off_min = Some(5.0);
        let five = quick(&row, 5);
        assert_eq!(five.action, Action::Restart(5.0 * 60_000.0));
        assert!(five.why.contains("5 failures in 10 min; cooling off 5 min"), "{}", five.why);
        // An hour of crashes, one per cool-off: none gives up. While the window still holds 5 the
        // next wait is the cool-off again; once the old ones age out the ladder starts over.
        let mut st = five.failures;
        for i in 1..=12 {
            let at = T0 + 4.0 * 20_000.0 + f64::from(i) * 5.0 * 60_000.0;
            let d = on_exit(&row, &st, 0, &Exit { code: None, signal: Some("SIGSEGV".into()), started_at: at - 2000.0, at }, None);
            assert!(matches!(d.action, Action::Restart(_)), "exit {i} after the cool-off: {:?}", d.action);
            st = d.failures;
        }
        let first = on_exit(&row, &quick(&row, 5).failures, 0, &Exit { code: Some(1), signal: None, started_at: T0 + 380_000.0, at: T0 + 382_000.0 }, None);
        assert_eq!(first.action, Action::Restart(5.0 * 60_000.0), "still 5 in the window: cool off again");
        // The window still bounds the record.
        assert!(st.len() <= 3, "{:?}", st.len());
        // A config error is still final.
        assert_eq!(exits(&row, 1, 0.0, 3000.0, Some(78), None).action, Action::Failed);
    }

    #[test]
    fn exit_78_gives_up_at_once_exit_77_restarts() {
        let cfg = exits(&server(), 1, 0.0, 3000.0, Some(78), None);
        assert_eq!(cfg.action, Action::Failed);
        assert!(cfg.why.contains("EX_CONFIG"));
        assert!(matches!(exits(&server(), 1, 0.0, 3000.0, Some(77), None).action, Action::Restart(_)));
        assert_eq!(exits(&timer(), 1, 0.0, 3000.0, Some(78), None).action, Action::Failed, "timers too");
    }

    /// A record: acting, its level act or critical, its kills (pid, start in s, ts, why).
    fn rec(acting: bool, high: bool, kills: &[(i32, i64, f64, &str)]) -> KillRecord {
        KillRecord { acting, high, kills: kills.iter().map(|&(pid, start_s, ts, why)| RecordedKill { pid, pgid: 0, start_s, ts, why: why.into() }).collect() }
    }

    #[test]
    fn the_kill_record_decides_a_memory_kill_by_pid_and_start() {
        let now = T0;
        let start_us = Some(1_810_999_000u64 * 1_000_000 + 400_000);
        let r = rec(false, false, &[(4321, 1_810_999_000, now - 60_000.0, "policy")]);
        let hit = record_kill(Some("SIGKILL"), Some(4321), start_us, &r, now).expect("listed kill");
        assert!(hit.0 == HoldBy::Lifeboat && hit.1.contains("policy"));
        let held = on_exit(&server(), &[], 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: now - 3000.0, at: now }, Some(hit));
        assert_eq!(held.action, Action::Hold(HoldBy::Lifeboat));
        assert!(held.failures.is_empty(), "a memory kill is not a failure");
        // The listed kill holds even as a SIGTERM.
        assert!(record_kill(Some("SIGTERM"), Some(4321), start_us, &r, now).is_some());
        // Negative controls: another pid, a reused pid (other start), an old kill.
        assert!(record_kill(Some("SIGKILL"), Some(4322), start_us, &r, now).is_none());
        assert!(record_kill(Some("SIGKILL"), Some(4321), Some(1_811_000_500u64 * 1_000_000), &r, now).is_none(), "pid reused");
        let old = rec(false, false, &[(4321, 1_810_999_000, now - 11.0 * 60_000.0, "policy")]);
        assert!(record_kill(Some("SIGKILL"), Some(4321), start_us, &old, now).is_none(), "older than 10 min");
    }

    /// The hub is `core`. The lifeboat writes kills.json, sends SIGTERM and only then writes its line: `finish` finds the
    /// record alone. Each such stop counted as a crash, and five in 10 min paused the hub.
    #[test]
    fn a_core_row_is_held_when_the_record_alone_names_its_exact_process() {
        let core = Row::test("srv-core", "server", "core");
        let start_s = 1_810_999_000i64;
        // Five memory kills in 10 min; `code`: the hub handles SIGTERM and ends with a code.
        let five = |row_start: Option<u64>, listed: i64, pgid: i32, why: &str| {
            let (mut failures, mut pauses, mut last) = (Vec::new(), 0, None);
            for i in 0..5 {
                let at = T0 + f64::from(i) * 60_000.0;
                let mut r = rec(true, true, &[(if pgid == 0 { 4321 } else { 9999 }, listed, at - 300.0, why)]);
                r.kills[0].pgid = pgid;
                let (code, signal) = if i % 2 == 0 { (None, Some("SIGTERM")) } else { (Some(143), None) };
                let oom = record_kill(signal, Some(4321), row_start, &r, at);
                let d = on_exit(&core, &failures, pauses, &Exit { code, signal: signal.map(String::from), started_at: at - 30_000.0, at }, oom);
                (failures, pauses, last) = (d.failures, d.pauses, Some(d.action));
            }
            (failures.len(), pauses, last.unwrap())
        };
        let start = Some(start_s as u64 * 1_000_000 + 400_000);
        assert_eq!(five(start, start_s, 0, "policy"), (0, 0, Action::Hold(HoldBy::Lifeboat)));
        // Negative controls: these do not name the exact process, or are no memory kill. A core row counts them.
        let paused = (5, 1, Action::Restart(PAUSES_MIN[0] * 60_000.0));
        assert_eq!(five(None, start_s, 0, "policy"), paused, "the row's start is not known");
        assert_eq!(five(start, 0, 0, "policy"), paused, "the record has no start");
        assert_eq!(five(start, start_s + 50, 0, "policy"), paused, "a reused pid");
        assert_eq!(five(start, start_s + 50, 4321, "policy"), paused, "its child");
        assert_eq!(five(start, start_s, 0, "cpu-spin"), paused, "a CPU kill");
        assert_eq!(five(start, start_s, 0, "runaway"), paused, "the line decides on a runaway");
        let r = rec(true, true, &[(4321, start_s, T0 - 300.0, "policy")]);
        let by = |signal| record_kill(signal, Some(4321), start, &r, T0).unwrap().0;
        assert_eq!([by(None), by(Some("SIGKILL")), by(Some("SIGSEGV"))], [HoldBy::Lifeboat, HoldBy::Lifeboat, HoldBy::Record]);
    }

    #[test]
    fn a_sigkill_while_the_lifeboat_acts_holds_and_a_listed_cpu_spin_kill_does_not() {
        let now = T0;
        let spin = rec(true, true, &[(4321, 0, now - 5000.0, "cpu-spin")]);
        assert!(record_kill(Some("SIGKILL"), Some(4321), None, &spin, now).is_none(), "cpu-spin restarts normally");
        // A SIGKILL while the lifeboat is acting holds even if the list missed it.
        assert!(record_kill(Some("SIGKILL"), Some(99), None, &rec(true, true, &[]), now).is_some());
        assert!(record_kill(Some("SIGSEGV"), Some(99), None, &rec(true, true, &[]), now).is_none());
        // Negative control: a record that says nothing (no lifeboat, or a calm one): a real crash counts.
        assert!(record_kill(Some("SIGKILL"), Some(99), None, &KillRecord::default(), now).is_none());
    }

    #[test]
    fn only_a_pressure_kill_holds_runaway_disk_fill_io_rate_count() {
        let now = T0;
        let k = |why: &str, acting: bool| record_kill(Some("SIGKILL"), Some(4321), None, &rec(acting, acting, &[(4321, 0, now - 5000.0, why)]), now);
        assert!(k("policy", true).is_some());
        assert!(k("policy", false).is_some(), "a memory kill holds even if the lifeboat calmed down by now");
        assert!(k("runaway", true).is_some(), "runaway during a pressure episode holds");
        // Finding 1: these happen with acting false, so a hold would clear at the next tick and the
        // service would loop with no failure counted. They must count.
        for why in ["runaway", "disk-fill", "io-rate", "cpu-spin", ""] {
            assert!(k(why, false).is_none(), "{why} with acting false must count");
        }
        assert!(k("disk-fill", true).is_none() && k("io-rate", true).is_none() && k("cpu-spin", true).is_none(),
            "a listed non-memory kill counts even while acting (no fall-through to the SIGKILL-while-acting rule)");
        // The leaker reaches its long pause through the normal count.
        let row = server();
        let mut st = Vec::new();
        let mut last = None;
        for i in 0..5 {
            let at = now + f64::from(i) * 20_000.0;
            let r = rec(false, false, &[(4321, 0, at - 1000.0, "runaway")]);
            let d = on_exit(&row, &st, 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: at - 3000.0, at }, record_kill(Some("SIGKILL"), Some(4321), None, &r, at));
            st = d.failures.clone();
            last = Some(d.action);
        }
        assert_eq!(last, Some(Action::Restart(PAUSES_MIN[0] * 60_000.0)));
    }

    #[test]
    fn a_lifeboat_cpu_or_disk_kill_counts_and_no_memory_rule_makes_it_a_shed() {
        let row = server();
        let shed = || Some((HoldBy::Pcontrol, PCONTROL_SHED.to_string()));
        let now = T0;
        // A marked row SIGKILLed by the lifeboat for CPU while swap is low: the pcontrol rule would call it a shed.
        let mut st = Vec::new();
        let mut last = None;
        let start = ((T0 - 60_000.0) * 1000.0) as u64;
        for why in ["cpu", "cpu-spin", "disk"] {
            let k = lifeboat_exit(Some(77), Some(start), &[lb(77, start, now - 2000.0, "normal", why, 0)], now);
            assert!(matches!(k, Some(LifeboatExit::Count(_))), "{why}: {k:?}");
        }
        for i in 0..5 {
            let at = now + f64::from(i) * 20_000.0;
            let lb = lifeboat_exit(Some(77), Some(start), &[lb(77, start, now - 2000.0, "normal", "cpu", 0)], now);
            let oom = exit_hold(lb, || None, shed);
            assert_eq!(oom, None, "a CPU kill is not a shed");
            let d = on_exit(&row, &st, 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: at - 3000.0, at }, oom);
            st = d.failures.clone();
            last = Some(d.action);
        }
        assert_eq!(last, Some(Action::Restart(PAUSES_MIN[0] * 60_000.0)), "five CPU kills in 10 min pause the row");
        // Negative controls: with no lifeboat line the pcontrol shed holds; a lifeboat memory kill holds.
        assert_eq!(exit_hold(None, || None, shed), shed());
        let d = on_exit(&row, &[], 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: now - 3000.0, at: now }, exit_hold(None, || None, shed));
        assert_eq!(d.action, Action::Hold(HoldBy::Pcontrol));
        assert!(exit_hold(Some(LifeboatExit::Hold(HoldBy::Lifeboat, "x".into())), || None, || None).is_some());
    }

    #[test]
    fn a_kill_record_cpu_or_disk_kill_counts_and_no_pcontrol_rule_makes_it_a_shed() {
        // Round-2 #26 (2026-12-14): the lifeboat's CPU or disk kill is in kills.json, its JSONL line is not (late or
        // rotated). A marked row SIGKILLed under low swap: the structured record decides, and the pcontrol rule is
        // not asked.
        let row = server();
        let shed = || Some((HoldBy::Pcontrol, PCONTROL_SHED.to_string()));
        let now = T0;
        for why in ["cpu", "cpu-spin", "disk", "disk-fill", "io-hog"] {
            let r = rec(true, true, &[(77, 0, now - 2000.0, why)]);
            let oom = exit_hold(None, || record_exit(Some("SIGKILL"), Some(77), None, &r, now), shed);
            assert_eq!(oom, None, "{why}: a structured CPU or disk kill is not a shed");
            let d = on_exit(&row, &[], 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: now - 3000.0, at: now }, oom);
            assert!(matches!(d.action, Action::Restart(_)), "{why}: counted");
        }
        // Negative controls: a structured memory kill holds; no record at all leaves the pcontrol shed.
        let mem = rec(true, true, &[(77, 0, now - 2000.0, "policy")]);
        assert!(exit_hold(None, || record_exit(Some("SIGKILL"), Some(77), None, &mem, now), shed).is_some_and(|w| w.1.contains("policy")));
        let calm = rec(false, false, &[]);
        assert_eq!(exit_hold(None, || record_exit(Some("SIGKILL"), Some(77), None, &calm, now), shed), shed());
    }

    #[test]
    fn a_lifeboat_kill_record_holds_memory_kinds_and_backs_off_cpu_and_disk_kinds() {
        let now = T0;
        let k = |why: &str, acting: bool| record_kill(Some("SIGTERM"), Some(4321), None, &rec(acting, acting, &[(4321, 0, now - 5000.0, why)]), now);
        for why in ["policy", "disposable", "grower", "last-resort"] {
            assert!(k(why, false).is_some(), "{why} is a memory kill");
        }
        assert!(k("runaway", true).is_some() && k("runaway", false).is_none(), "runaway only while acting");
        // Negative controls: the CPU and disk kinds count and back off, even while acting.
        for why in ["cpu-spin", "io-hog", "disk-fill", "disk", "cpu"] {
            assert!(k(why, true).is_none() && k(why, false).is_none(), "{why} must count");
        }
        // A child of the service, by pgid == the service pid, from a kill.json record.
        let mut r = rec(true, true, &[(5000, 0, now - 1000.0, "policy")]);
        r.kills[0].pgid = 4321;
        assert!(record_kill(Some("SIGTERM"), Some(4321), Some(1_000_000), &r, now).unwrap().1.contains("its child"));
    }

    #[test]
    fn a_kill_of_the_services_child_is_matched_by_pgid() {
        let now = T0;
        let svc_start_s = 1_810_999_000i64;
        let start_us = Some(svc_start_s as u64 * 1_000_000);
        let mk = |pgid: i32, ts: f64, why: &str| KillRecord { acting: true, high: true, kills: vec![RecordedKill { pid: 9999, pgid, start_s: svc_start_s + 50, ts, why: why.into() }] };
        // The service (pid 4321) exits with a code after its child 9999 (pgid 4321) is killed.
        let hit = record_kill(None, Some(4321), start_us, &mk(4321, now - 5000.0, "policy"), now).expect("child kill");
        assert!(hit.1.contains("its child"));
        // Negative controls: another group; a kill from before this service started; a non-memory why.
        assert!(record_kill(None, Some(4321), start_us, &mk(4322, now - 5000.0, "policy"), now).is_none());
        assert!(record_kill(None, Some(4321), start_us, &mk(4321, (svc_start_s - 60) as f64 * 1000.0, "policy"), now).is_none(), "an earlier generation's kill");
        assert!(record_kill(None, Some(4321), start_us, &mk(4321, now - 5000.0, "disk-fill"), now).is_none());
        // Old records with no pgid (0) never match a child.
        assert!(record_kill(None, Some(4321), start_us, &mk(0, now - 5000.0, "policy"), now).is_none());
    }

    #[test]
    fn a_start_time_at_the_i64_edge_does_not_overflow() {
        // kills.json is a file: `start_s` reads `as i64`, which saturates, so a corrupt -1e30 is i64::MIN and
        // `s - start_s` overflowed (a panic with release overflow checks). It is simply no match.
        let now = T0;
        let start_us = Some(1_810_999_000u64 * 1_000_000);
        for start_s in [i64::MIN, i64::MAX] {
            let r = KillRecord { acting: false, high: false, kills: vec![RecordedKill { pid: 4321, pgid: 0, start_s, ts: now - 5000.0, why: "policy".into() }] };
            assert!(record_kill(None, Some(4321), start_us, &r, now).is_none(), "start_s {start_s}");
        }
    }

    #[test]
    fn a_hold_clears_when_the_lifeboat_is_calm() {
        let now = T0;
        let held = Some(now - 60_000.0);
        assert!(hold_clears(&KillRecord::default(), held, None, now), "calm, or a record that says nothing");
        assert!(!hold_clears(&rec(true, false, &[]), held, None, now));
        assert!(!hold_clears(&rec(false, true, &[]), held, None, now));
        // A lifeboat stuck in `acting`: the hold ends after 15 min, not never.
        assert!(!hold_clears(&rec(true, true, &[]), Some(now - 14.0 * 60_000.0), None, now));
        assert!(hold_clears(&rec(true, true, &[]), Some(now - 15.0 * 60_000.0), None, now));
        assert!(hold_clears(&rec(true, true, &[]), None, None, now), "no record of when: do not hold forever");
    }

    #[test]
    fn a_timer_exiting_0_is_done_a_server_exiting_0_still_counts() {
        let st = quick(&timer(), 3).failures;
        let ok = on_exit(&timer(), &st, 0, &Exit { code: Some(0), signal: None, started_at: T0 + 70_000.0, at: T0 + 71_000.0 }, None);
        assert_eq!(ok.action, Action::Done);
        assert!(ok.failures.is_empty());
        assert!(matches!(exits(&server(), 1, 20_000.0, 3000.0, Some(0), None).action, Action::Restart(_)));
        assert_eq!(exits(&server(), 5, 20_000.0, 3000.0, Some(0), None).action, Action::Restart(PAUSES_MIN[0] * 60_000.0));
    }

    /// The health report of a Mac, 2026-12-23: 5 runs with no internet, then never again until a restart.
    #[test]
    fn a_failed_timer_takes_its_slots_again_after_one_window_and_exit_78_does_not() {
        let row = timer();
        let (slot, exit) = (T0 + 60_000.0, T0);
        assert_eq!(timer_next(&row, false, Some((Some(2), exit)), Some(slot), T0), Some(slot), "a row that did not fail");
        assert_eq!(timer_next(&row, true, Some((Some(2), exit)), Some(slot), T0), Some(exit + 600_000.0));
        let ahead = Some((Some(2), T0 + 1e9));
        assert_eq!(timer_next(&row, true, ahead, Some(slot), T0), Some(T0 + 600_000.0), "the clock moved back");
        let later = T0 + 86_400_000.0;
        assert_eq!(timer_next(&row, true, Some((Some(2), exit)), Some(later), T0), Some(later), "a daily slot is not moved");
        assert_eq!(timer_next(&row, true, Some((Some(EX_CONFIG), exit)), Some(slot), T0), None);
        // At the run after the pause the old failures are out of the window: a good exit clears, a bad one counts from 1.
        let st = quick(&row, 5);
        assert_eq!(st.action, Action::Failed);
        let at = T0 + 80_000.0 + 600_000.0;
        let again = on_exit(&row, &st.failures, 0, &Exit { code: Some(2), signal: None, started_at: at - 1000.0, at }, None);
        assert!(again.action != Action::Failed && again.failures.len() == 1, "{again:?}");
        let good = on_exit(&row, &st.failures, 0, &Exit { code: Some(0), signal: None, started_at: at - 1000.0, at }, None);
        assert!(good.action == Action::Done && good.failures.is_empty());
    }

    #[test]
    fn signal_names() {
        assert_eq!(signal_name(9), "SIGKILL");
        assert_eq!(signal_name(15), "SIGTERM");
        assert_eq!(signal_name(99), "SIG99");
    }

    #[test]
    fn a_marked_rows_sigkill_under_strain_is_a_shed_and_otherwise_a_failure() {
        let calm = KillRecord::default();
        let kill = Some("SIGKILL");
        assert!(pcontrol_shed(true, kill, &calm, true).is_some(), "low swap");
        assert!(pcontrol_shed(true, kill, &rec(false, true, &[]), false).is_some(), "the lifeboat reads act or critical");
        assert!(pcontrol_shed(true, kill, &rec(true, false, &[]), false).is_some(), "the lifeboat is acting");
        // Negative controls: no mark, not a SIGKILL, or a calm box: a failure as before.
        assert!(pcontrol_shed(false, kill, &rec(true, true, &[]), true).is_none(), "an unmarked row");
        assert!(pcontrol_shed(true, Some("SIGTERM"), &rec(true, true, &[]), true).is_none(), "not a SIGKILL");
        assert!(pcontrol_shed(true, kill, &calm, false).is_none(), "a calm box");
        // The hold applies to a row of any tier (the kernel chose the victim); a kill record on a core row still does not.
        let mut core = Row::test("srv-core", "server", "core");
        core.restart_max = 5;
        let ex = |p: &Row, by: HoldBy, why: &str| on_exit(p, &[], 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: T0, at: T0 + 1.0 }, Some((by, why.into())));
        let d = ex(&core, HoldBy::Pcontrol, PCONTROL_SHED);
        assert!(d.action == Action::Hold(HoldBy::Pcontrol) && d.failures.is_empty(), "{d:?}");
        assert!(matches!(ex(&core, HoldBy::Record, "the kill record names it").action, Action::Restart(_)), "negative control: a core row is not held for a kill record");
        // A row of any other tier is held for one, also a row with none.
        for tier in ["", "native", "useful", "disposable"] {
            let d = ex(&Row::test("srv", "server", tier), HoldBy::Record, "the kill record names its child");
            assert!(d.action == Action::Hold(HoldBy::Record) && d.failures.is_empty(), "tier {tier:?}: {d:?}");
        }
        assert!(swap_is_low(10 << 30, 1 << 29) && !swap_is_low(10 << 30, 2 << 30) && !swap_is_low(0, 0));
    }

    fn lb(pid: i32, start_us: u64, ts: f64, tier: &str, why: &str, kernel_level: i32) -> crate::state::LifeboatKill {
        crate::state::LifeboatKill { pid, start_us, ts, tier: tier.into(), why: why.into(), kernel_level }
    }

    /// The test Mac, L9, 0.1.25: the lifeboat's last-resort tier killed pid 20351 (start 1797102060905683), the supervisor
    /// started the row again 1 s later, and the lifeboat killed the new process 10 s after that.
    #[test]
    fn a_lifeboat_kill_of_the_rows_own_process_is_held_and_not_counted() {
        let start = 1_797_102_060_905_683u64;
        let now = 1_797_102_098_000.0; // the exit, ~37 s after the start
        let kill_ts = now - 900.0;
        let kills = [lb(20351, start, kill_ts, "last-resort", "last-resort", 4)];
        let hit = lifeboat_kill(Some(20351), Some(start), &kills, now).expect("the m6 kill is matched");
        assert!(hit.0 == HoldBy::Lifeboat && hit.1.contains("last-resort tier"), "{hit:?}");
        // Held for a row of any tier (the stress rows are core), and no failure counted.
        let core = Row::test("srv-core", "server", "core");
        let d = on_exit(&core, &[], 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: (start / 1000) as f64, at: now }, Some(hit));
        assert_eq!(d.action, Action::Hold(HoldBy::Lifeboat));
        assert!(d.failures.is_empty() && d.why.ends_with("held until memory pressure is normal"), "{d:?}");
        // The group tier too, and a 1 ms difference between the two start readings.
        assert!(lifeboat_kill(Some(20351), Some(start + 1000), &[lb(20351, start, kill_ts, "last-resort-group", "last-resort-group", 2)], now).is_some());

        // Negative controls.
        assert!(lifeboat_kill(Some(20351), Some(start + 38_000_000), &kills, now).is_none(), "the pid matches, the start does not: a reused pid");
        assert!(lifeboat_kill(Some(20352), Some(start), &kills, now).is_none(), "another pid");
        assert!(lifeboat_kill(Some(20351), Some(start), &[lb(20351, start, now - 11.0 * 60_000.0, "last-resort", "last-resort", 4)], now).is_none(), "older than 10 min");
        assert!(lifeboat_kill(Some(20351), Some(start), &[lb(20351, start, (start / 1000) as f64 - 5000.0, "last-resort", "last-resort", 4)], now).is_none(), "a line from before the process started");
        assert!(lifeboat_kill(Some(20351), None, &kills, now).is_none(), "no start time for the row: no match");
        assert!(lifeboat_kill(Some(20351), Some(start), &[], now).is_none(), "no lifeboat log: the old behaviour");
        // Without the match, the same SIGKILL of a core row counts and restarts, as before.
        let old = on_exit(&core, &[], 0, &Exit { code: None, signal: Some("SIGKILL".into()), started_at: (start / 1000) as f64, at: now }, None);
        assert!(matches!(old.action, Action::Restart(_)) && old.failures.len() == 1);
    }

    #[test]
    fn a_normal_tier_lifeboat_kill_holds_only_for_memory() {
        let (start, now) = (1_797_000_000_000_000u64, 1_797_000_060_000.0);
        let k = |why: &str, kl: i32| lifeboat_kill(Some(77), Some(start), &[lb(77, start, now - 2000.0, "normal", why, kl)], now);
        assert!(k("disposable", 1).is_some() && k("grower", 4).is_some());
        assert!(k("policy", 1).is_some(), "a policy tier at act is a memory kill");
        assert!(k("runaway", 2).is_some(), "a runaway with the kernel at warn");
        // These are the row misbehaving on its own: they count, so a leaker reaches `failed`.
        assert!(k("runaway", 1).is_none(), "a runaway on a calm kernel counts");
        for why in ["disk", "cpu", "cpu-spin", ""] {
            assert!(k(why, 4).is_none(), "{why} counts");
        }
        assert!(lifeboat_kill(Some(77), Some(start), &[lb(77, start, now - 2000.0, "weird", "disposable", 4)], now).is_none(), "an unknown tier");
    }

    #[test]
    fn a_lifeboat_hold_also_waits_for_the_memory_guard() {
        let now = T0;
        let held = Some(now - 60_000.0);
        let calm = KillRecord::default();
        assert!(hold_clears(&calm, held, None, now), "any other hold clears on the record alone");
        assert!(!hold_clears(&calm, held, Some(crate::guard::PRESSURE_CRITICAL), now), "a lifeboat hold waits at critical");
        assert!(!hold_clears(&calm, held, Some(PRESSURE_WARN), now), "and at warn");
        assert!(hold_clears(&calm, held, Some(1), now), "the guard normal: it clears");
        // The record still has its say, and the 15 min ceiling still ends it.
        assert!(!hold_clears(&rec(true, true, &[]), held, Some(1), now), "a lifeboat still acting keeps it held");
        assert!(hold_clears(&calm, Some(now - 15.0 * 60_000.0), Some(crate::guard::PRESSURE_CRITICAL), now), "the ceiling");
    }
}
