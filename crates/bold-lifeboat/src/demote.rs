//! Demotion and escalation (`docs/history/lifeboat-design-and-experiments.md`, "Demotion and escalation"; the owner,
//! 2026-12-13): the CPU ladder, the swarm rule, the I/O-rate rule and the disk-fill stage move a process into the
//! background band (`PRIO_DARWIN_BG`: the lowest CPU priority, the efficiency cores, throttled disk I/O) first, and
//! kill only later. They replace an owner's user-level reaper, demotions included. The memory rules are not here: a
//! demotion frees no memory.
//!
//! Shape, as in the rest of the lifeboat: `step` and `Swarm::step` are pure (they read the table and write the rows'
//! `Ladder` state; one window per `runaway_window_s`), the victim picks are pure, and `Ledger::reconcile`,
//! `Ledger::lift_orphans` and `restore` are the edge (they call `set_background` through the `Prio` trait, with the
//! identity checked before every call). No file I/O here: the ledger is formatted into a buffer and the writer
//! thread writes `demotions.json` (`crate::writer`).
//!
//! Every rule here needs a loaded policy file and acts only on the policy's uid (the spin rule needed one too). A box
//! without a policy (a BoldOS box: `uids` is the service account) gets no demotion at all.
//!
//! The ledger (the owner's reaper's rule, 2026-11-20): a demotion is recorded as (pid, start, uid, kinds, time) only
//! when the process was NOT in the background already, so a lift never undoes App Nap, `taskpolicy -b` or an owner
//! tool. A lift undoes what the ledger holds, plus the entry's descendants born after the demotion that are in the
//! background (they inherited it at fork), plus such a descendant orphaned to launchd. After a restart the saved
//! entries still alive with the same start time are lifted (`demote-restore`).

use crate::buf::Buf;
use crate::hints::{CpuClass, Policy};
use crate::ladder::{
    milli_of, HostLoad, Ladder, Streak, CALM_WINDOWS, K_CPU, K_FILL, K_GUEST, K_IO, K_SWARM,
};
use crate::rules::{Mode, Rules, SpinMode};
use crate::table::{Proc, Table, MAX_DEPTH};
use std::fmt::Write as _;

/// The ledger holds at most this many demoted processes. A full ledger demotes nothing more (nothing could lift it).
pub const MAX_LEDGER: usize = 256;
/// At most this many swarm units are held at once (`cpu_swarm.max_units` is at most this). The rules parser checks
/// it, so it lives in `bold-lifeboat-contract`.
pub use bold_lifeboat_contract::demote::MAX_UNITS;
/// New demotions per reconcile (one per window); the rest wait for the next window.
pub const MAX_ACTIONS: usize = 64;
/// A lift that keeps failing is logged again at most this often (10 min), or when its errno changes.
pub const LIFT_RETELL_US: u64 = 600_000_000;
/// The CPU ladder counts a window only with under this much disk I/O (a busy process does I/O; a stuck one does not).
pub const QUIET_IO_BYTES: u64 = 256 << 10;
/// ... and a footprint that grew less than this in the window (a climbing footprint is work, or the memory rules').
pub const FP_CLIMB_BYTES: u64 = 512 << 20;
/// Once demoted, "still spinning" is 25 % of a core (the efficiency cores spare less) and "calm" is under 10 %.
pub const DEMOTED_HOT_MILLI: u64 = 250;
pub const DEMOTED_CALM_MILLI: u64 = 100;
/// Not demoted: "calm" is under 50 % of a core.
pub const CALM_MILLI: u64 = 500;
/// A disk-fill demotion lifts when free space is back at least this far above `disk_fill.demote_below_mb`.
pub const FILL_LIFT_MARGIN_MB: u64 = 5120;
/// While the thermal level is heavy or worse: the CPU ladder demotes after one window and a tier member (`"cpu":
/// "kill"`) is killed after this many windows (the old spin rule's 3 windows at nominal), unless the rules say sooner.
pub const THERMAL_KILL_WINDOWS: u64 = 3;
/// A process born at most this long before a demotion still counts as born under it (start times are rounded).
pub const BORN_SLACK_US: u64 = 1_000_000;

/// `Ladder::logged`: a "ledger full" refusal was logged for this process; an "already in the background" skip was.
const LOGGED_FULL: u8 = 0x80;
const LOGGED_BG: u8 = 0x40;

/// The mode changed from dry run to armed (the owner armed the lifeboat, or a good rules file replaced a refused one):
/// drop every hold, kill wish and `banded` mark that dry run built in `t` (the table the next poll carries its ladders
/// from). In dry run `banded` only says a rule wanted the process held, and a wish set there assumed that demotion;
/// carried into armed mode they let the first armed poll send SIGKILL to a process that was never moved into the band
/// (2026-12-14 review). The rules' measurements (the CPU and I/O clocks, the fill streak) stay: after arming, the next
/// window that qualifies demotes, and a kill needs a later window with a demotion the armed ledger made. The swarm rule
/// never kills: its held units (`Swarm::units`, not in the table) are kept, but each member's `swarm_on` is cleared
/// with the other holds (`Ladder::clear_holds`), and `Swarm::step` marks the members of a held unit again at the next
/// window, before that window's reconcile, which demotes them for real (armed reconciles run only at windows).
/// (Before 2026-12-14, review round 3, this said the held units were "kept" as if their members stayed marked.)
pub fn on_arm(t: &mut Table) {
    for p in &mut t.procs {
        p.lad.clear_holds();
        p.lad.guest_on = false;
        p.lad.banded = false;
        p.lad.cpu.stand();
        p.lad.io.stand();
        p.lad.fill_calm = 0;
    }
}

/// The policy tier class of a row (None: no tier names it; an unclassified process).
pub fn class_of(p: &Proc, pol: &Policy) -> Option<CpuClass> {
    p.tier(pol).map(|t| t.cpu)
}

/// What `step` needs besides the tables.
#[derive(Clone, Copy, Debug)]
pub struct StepIn {
    /// A window closes on this poll, this long (ms; > 0).
    pub window_ms: Option<u64>,
    /// Mach ticks per second.
    pub hz: u64,
    /// Wall time, µs since the epoch (the start-time age check).
    pub now_us: u64,
    /// Free MB on the data volume (`u64::MAX`: unknown).
    pub free_mb: u64,
    /// The 1-minute load is at least one per core (the CPU ladder's kill of an unclassified process needs it).
    pub loaded: bool,
    /// The thermal level is heavy or worse (`crate::sensors`).
    pub thermal_heavy: bool,
    /// The host hint says the host is busy or overloaded (`crate::host`): the ladder is shortened like thermal heavy.
    pub host_busy: bool,
    /// The host hint says overloaded: a `kill`-class tier member is killed once its demotion has run one window.
    pub host_overloaded: bool,
}

impl StepIn {
    /// The CPU ladder runs short: heavy thermal pressure, or a busy host.
    fn short(&self) -> bool {
        self.thermal_heavy || self.host_busy
    }
}

/// Bytes over `ms`, per second.
fn per_s(bytes: u64, ms: u64) -> u64 {
    bytes
        .saturating_mul(1000)
        .checked_div(ms.max(1))
        .unwrap_or(0)
}

/// One poll of the per-process demotion rules, after `table::derive`: carry each row's `Ladder` and window counters
/// from `prev` for the same (pid, start); when a window closes, update the CPU ladder, the I/O-rate rule and the
/// disk-fill stage, and set each row's holds and kill wishes. `running(pid)` gives the runnable thread count; it is
/// called only for a row the CPU ladder holds, at a window. Without a policy (or for a row it does not cover) every
/// hold is cleared, so the ledger lifts it. Pure but for `running`.
pub fn step(
    cur: &mut Table,
    prev: &Table,
    w: &StepIn,
    r: &Rules,
    pol: Option<&Policy>,
    running: &mut dyn FnMut(i32) -> u32,
) {
    for p in &mut cur.procs {
        let io_now = p.read.saturating_add(p.written);
        let before = prev
            .find(p.pid)
            .and_then(|k| prev.procs.get(k))
            .filter(|q| q.start_us == p.start_us)
            .copied();
        let Some(q) = before else {
            // First seen: its windows start now.
            (p.win_cpu, p.spin_milli) = (p.own_cpu, 0);
            p.lad = Ladder {
                win_io: io_now,
                win_written: p.written,
                win_fp: p.fp,
                win_unit_cpu: p.unit_cpu,
                ..Ladder::default()
            };
            continue;
        };
        (p.win_cpu, p.spin_milli) = (q.win_cpu, q.spin_milli);
        p.lad = q.lad;
        let covered = pol.is_some_and(|pol| p.eligible() && p.uid == pol.uid);
        let Some(pol) = pol.filter(|_| covered) else {
            // A plain `/bin/` shell of the policy's uid is only ever a swarm member: its swarm hold stays with
            // `Swarm::step`; the per-process rules never hold it.
            if pol.is_some_and(|pol| p.swarm_ok() && p.uid == pol.uid) {
                p.lad.clear_ladders();
            } else {
                p.lad.clear_holds();
            }
            // Out of the rules: nothing measured here counts if it is covered again (review round 4, Astra #1).
            reset_clocks(p);
            close_window(p, w, io_now);
            continue;
        };
        let class = class_of(p, pol);
        rebase(p, r, class);
        let Some(ms) = w.window_ms.filter(|ms| *ms > 0) else {
            recheck_wishes(p, w, r, class);
            continue;
        };
        let used = p.own_cpu.saturating_sub(p.win_cpu);
        p.spin_milli = milli_of(used, w.hz, ms);
        if p.lad.cpu_on {
            p.lad.running = running(p.pid);
        } else {
            p.lad.running = 0;
        }
        cpu_window(p, ms, io_now, w, r, class);
        io_window(p, ms, io_now, r, class);
        fill_window(p, ms, w, r, class);
        close_window(p, w, io_now);
    }
}

/// The CPU ladder's clock again from zero, and its kill wish dropped.
fn reset_cpu_clock(p: &mut Proc) {
    p.lad.cpu.restart();
    p.lad.kill &= !K_CPU;
}

/// The I/O rule's clock again from zero, and its kill wish dropped.
fn reset_io_clock(p: &mut Proc) {
    p.lad.io.restart();
    p.lad.kill &= !K_IO;
}

/// The disk-fill streak again from zero, and its kill wish dropped.
fn reset_fill_clock(p: &mut Proc) {
    p.lad.fill_bytes = 0;
    p.lad.kill &= !K_FILL;
}

/// Every clock from zero and no basis: a row the rules do not cover now.
fn reset_clocks(p: &mut Proc) {
    reset_cpu_clock(p);
    reset_io_clock(p);
    reset_fill_clock(p);
    (p.lad.cpu_basis, p.lad.io_basis, p.lad.fill_basis) = (None, None, None);
}

/// Each poll of a covered row, before its window: a clock measured under a rule that a reload has changed since (a
/// line, the mode, the minimum age, the row's tier class) starts again from zero, and its kill wish goes (2026-12-14,
/// review round 4, Astra #1). Before, the time counted under the old rule stayed: an I/O line raised from 100 to
/// 300 MB/s after 570 s at 150 MB/s let the first window at 310 MB/s reach the 600 s kill time. The holds (a
/// demotion in force) are not touched. A row with no basis yet adopts the current one: its clocks were started
/// under it (a new row) or reset when it left the rules.
fn rebase(p: &mut Proc, r: &Rules, class: Option<CpuClass>) {
    let c = &r.cpu_spin;
    let cpu = Some((c.mode, c.pct, c.min_age_s, class));
    if p.lad.cpu_basis != cpu {
        if p.lad.cpu_basis.is_some() {
            reset_cpu_clock(p);
        }
        p.lad.cpu_basis = cpu;
    }
    let io = Some((r.io_hog.mb_s, class));
    if p.lad.io_basis != io {
        if p.lad.io_basis.is_some() {
            reset_io_clock(p);
        }
        p.lad.io_basis = io;
    }
    let fill = Some(r.disk_fill.min_write_mb_s);
    if p.lad.fill_basis != fill {
        if p.lad.fill_basis.is_some() {
            reset_fill_clock(p);
        }
        p.lad.fill_basis = fill;
    }
}

/// Start the next window for a row (the counters only).
fn close_window(p: &mut Proc, w: &StepIn, io_now: u64) {
    if w.window_ms.is_some_and(|ms| ms > 0) {
        p.win_cpu = p.own_cpu;
        p.lad.win_io = io_now;
        p.lad.win_written = p.written;
        p.lad.win_fp = p.fp;
    }
}

/// The CPU ladder for one window (`docs/history/lifeboat-design-and-experiments.md`, "Demotion and escalation").
fn cpu_window(p: &mut Proc, ms: u64, io_now: u64, w: &StepIn, r: &Rules, class: Option<CpuClass>) {
    let c = &r.cpu_spin;
    p.lad.kill &= !K_CPU;
    let exempt = p.cpu_ok || class == Some(CpuClass::Exempt);
    if c.mode == SpinMode::Off || exempt {
        p.lad.cpu_on = false;
        p.lad.cpu = Streak::default();
        return;
    }
    let dio = io_now.saturating_sub(p.lad.win_io);
    let quiet = dio < QUIET_IO_BYTES && p.fp.saturating_sub(p.lad.win_fp) < FP_CLIMB_BYTES;
    let age_ok = w.now_us
        >= p.start_us
            .saturating_add(c.min_age_s.saturating_mul(1_000_000));
    let held = p.lad.cpu_on;
    let (hot, calm) = if held {
        (DEMOTED_HOT_MILLI, DEMOTED_CALM_MILLI)
    } else {
        (u64::from(c.pct).saturating_mul(10), CALM_MILLI)
    };
    // A held process with a runnable thread and at least DEMOTED_CALM_MILLI of real CPU is not calm (it keeps its
    // hold), but only real CPU at the hot line runs its clock to the kill: the band itself makes light work look
    // runnable on the efficiency cores, and that must not lead to a kill.
    let runnable = held && p.lad.running > 0 && p.spin_milli >= DEMOTED_CALM_MILLI;
    let spin = p.spin_milli >= hot && quiet && age_ok;
    if spin {
        p.lad.cpu.hot(ms);
    } else if p.spin_milli < calm {
        p.lad.cpu.restart();
        if held && p.lad.cpu.calm() {
            p.lad.cpu_on = false;
        }
    } else if runnable {
        // Held and still busy: the hold stays, the clock to the kill does not move.
        p.lad.cpu.stand();
    } else {
        p.lad.cpu.between();
    }
    // Act only on a window that itself qualifies.
    let need_streak = if w.short() { 1 } else { 2 };
    if !spin || !p.lad.cpu.due(need_streak, 0) {
        return;
    }
    let mut demote_ms = c.demote_after_s.saturating_mul(1000);
    if w.short() {
        demote_ms = demote_ms.min(ms);
    }
    let spun = p.lad.cpu.spun_ms();
    if spun >= demote_ms {
        p.lad.cpu_on = true;
    }
    // A kill needs a demotion that was already in force when this window began (`held`): the ladder acts from the
    // second hot window, so a kill-tier time of at most two windows would otherwise demote and kill in the same poll,
    // and the process is killed without ever having run demoted (found on the test Mac, 0.1.47: demote 30 s, kill tier 60 s).
    // `held` is only the rule's wish; `banded` is the ledger's word that the demotion took effect (a failed
    // `setpriority`, a full ledger or the action cap leave the wish without a demotion: 2026-12-14 review).
    if held && p.lad.banded && cpu_kill_due(spun, class, r, w, ms) {
        p.lad.kill |= K_CPU;
    }
}

/// The CPU ladder's kill time for `class` under the current rules: reached after `spun` ms of hot windows (`ms`: one
/// window's length, for the thermal times).
fn cpu_kill_due(spun: u64, class: Option<CpuClass>, r: &Rules, w: &StepIn, ms: u64) -> bool {
    let c = &r.cpu_spin;
    if c.mode == SpinMode::Off {
        return false;
    }
    match class {
        Some(CpuClass::Kill) => {
            let mut tier_ms = c.kill_tier_after_s.saturating_mul(1000);
            if w.thermal_heavy {
                tier_ms = tier_ms.min(ms.saturating_mul(THERMAL_KILL_WINDOWS));
            }
            if w.host_overloaded {
                // The host is overloaded: a demoted spinner still burns a vCPU, so a host core. An overloaded host
                // is also busy, so the demotion comes in the first hot window (`short`); the kill comes one window
                // later (a kill needs a demotion already in force: `step`), not after the configured tier time.
                tier_ms = tier_ms.min(ms);
            }
            spun >= tier_ms
        }
        None => c.mode == SpinMode::Uid && w.loaded && spun >= c.kill_after_s.saturating_mul(1000),
        Some(CpuClass::DemoteOnly | CpuClass::Exempt) => false,
    }
}

/// The I/O rule's kill under the current rules (its `on`, `kill` and time; a `kill`-tier member only).
fn io_kill_due(spun: u64, class: Option<CpuClass>, r: &Rules) -> bool {
    let c = &r.io_hog;
    c.on && c.kill
        && class == Some(CpuClass::Kill)
        && spun >= c.kill_tier_after_s.saturating_mul(1000)
}

/// A poll between windows: a kill wish set at the last window and carried since counts only while the CURRENT class
/// and rules would set it again from the same clocks (2026-12-14, review round 2). A policy reload that moves a
/// `kill`-tier process out of its tier (unclassified, under `mode: uid`) must not keep the tier's shorter time, and a
/// longer kill time in a reloaded `rules.json` must not be skipped. Thermal and the load are read as they are now;
/// the thermal kill time uses the configured window length.
fn recheck_wishes(p: &mut Proc, w: &StepIn, r: &Rules, class: Option<CpuClass>) {
    if p.lad.kill == 0 {
        return;
    }
    let ms = r.thresholds.runaway_window_s.saturating_mul(1000);
    // Review round 3 (Astra #2): the measurements the wish rests on are held to the current lines too: the CPU
    // ladder's `min_age_s`, the io-hog `mb_s` against the last window's rate, the disk-fill `min_write_mb_s` against
    // the last window's write rate. Before, a reload that raised one of them left an obsolete wish standing until the
    // next window.
    let age_ok = w.now_us
        >= p.start_us
            .saturating_add(r.cpu_spin.min_age_s.saturating_mul(1_000_000));
    if p.lad.kill & K_CPU != 0 && !(age_ok && cpu_kill_due(p.lad.cpu.spun_ms(), class, r, w, ms)) {
        p.lad.kill &= !K_CPU;
    }
    let io_hot = p.lad.io_rate >= r.io_hog.mb_s.saturating_mul(1 << 20);
    if p.lad.kill & K_IO != 0 && !(io_hot && io_kill_due(p.lad.io.spun_ms(), class, r)) {
        p.lad.kill &= !K_IO;
    }
    let f = &r.disk_fill;
    let fill = f.on
        && w.free_mb < f.kill_below_mb
        && p.lad.fill_rate >= f.min_write_mb_s.saturating_mul(1 << 20)
        && p.lad.fill_bytes >= f.min_streak_mb.saturating_mul(1 << 20)
        && class != Some(CpuClass::DemoteOnly);
    if p.lad.kill & K_FILL != 0 && !fill {
        p.lad.kill &= !K_FILL;
    }
}

/// The I/O-rate rule for one window.
fn io_window(p: &mut Proc, ms: u64, io_now: u64, r: &Rules, class: Option<CpuClass>) {
    let c = &r.io_hog;
    p.lad.kill &= !K_IO;
    p.lad.io_rate = per_s(io_now.saturating_sub(p.lad.win_io), ms);
    let exempt = p.io_ok || p.cpu_ok || class == Some(CpuClass::Exempt);
    if !c.on || exempt {
        p.lad.io_on = false;
        p.lad.io = Streak::default();
        return;
    }
    let line = c.mb_s.saturating_mul(1 << 20);
    let hot = p.lad.io_rate >= line;
    if hot {
        p.lad.io.hot(ms);
    } else if p.lad.io_rate >= line / 5 {
        p.lad.io.between();
    } else {
        p.lad.io.restart();
        if p.lad.io_on && p.lad.io.calm() {
            p.lad.io_on = false;
        }
    }
    if !hot || !p.lad.io.due(2, c.demote_after_s.saturating_mul(1000)) {
        return;
    }
    // As for the CPU ladder: the kill needs a demotion already in force before this window.
    let held = p.lad.io_on;
    p.lad.io_on = true;
    if held && p.lad.banded && io_kill_due(p.lad.io.spun_ms(), class, r) {
        p.lad.kill |= K_IO;
    }
}

/// The disk-fill stage for one window. Its kill also needs `disk_rule` (checked in `fill_pick`).
fn fill_window(p: &mut Proc, ms: u64, w: &StepIn, r: &Rules, class: Option<CpuClass>) {
    let c = &r.disk_fill;
    p.lad.kill &= !K_FILL;
    let dw = p.written.saturating_sub(p.lad.win_written);
    p.lad.fill_rate = per_s(dw, ms);
    p.lad.fill_bytes = if p.lad.fill_rate >= c.min_write_mb_s.saturating_mul(1 << 20) {
        p.lad.fill_bytes.saturating_add(dw)
    } else {
        0
    };
    // The streak stopped (a window under the rate): after CALM_WINDOWS of them the hold lifts, as for the I/O rule.
    // Before 0.1.46 only free space back above the line lifted it (found on the test Mac: a stopped writer stayed held).
    if p.lad.fill_bytes > 0 {
        p.lad.fill_calm = 0;
    } else if p.lad.fill_on {
        p.lad.fill_calm = p.lad.fill_calm.saturating_add(1);
        if p.lad.fill_calm >= CALM_WINDOWS {
            (p.lad.fill_on, p.lad.fill_calm) = (false, 0);
        }
    }
    if !c.on || p.io_ok || w.free_mb == u64::MAX {
        p.lad.fill_on = false;
        return;
    }
    if w.free_mb >= c.demote_below_mb.saturating_add(FILL_LIFT_MARGIN_MB) {
        p.lad.fill_on = false;
    }
    let due = w.free_mb < c.demote_below_mb
        && p.lad.fill_bytes >= c.min_streak_mb.saturating_mul(1 << 20);
    if !due {
        return;
    }
    // Unlike the CPU and I/O ladders, the fill kill may come in the window of the demotion: under the kill line the
    // disk is the emergency, and one more window at a few GB/s is tens of GB.
    p.lad.fill_on = true;
    if w.free_mb < c.kill_below_mb && class != Some(CpuClass::DemoteOnly) {
        p.lad.kill |= K_FILL;
    }
}

/// Does the CURRENT policy and rules still allow a `kind` kill of row `p`? The kill wish is set at a window and
/// carried between windows, while the policy and `rules.json` may be reloaded on any poll (a new `cpu_ok` or `io_ok`
/// line, a tier's `cpu` class, a rule turned off): the wish counts only while this holds (2026-12-14 review). The
/// time-varying inputs of each rule (load, free space) are left to the window. A tier's `boundary` changes nothing
/// here: it only cuts swarm units, and the swarm rule never kills.
pub fn kill_ok(p: &Proc, kind: u8, r: &Rules, pol: &Policy) -> bool {
    if !p.eligible() || p.uid != pol.uid {
        return false;
    }
    let class = class_of(p, pol);
    match kind {
        K_CPU => {
            !p.cpu_ok
                && match class {
                    Some(CpuClass::Kill) => r.cpu_spin.mode != SpinMode::Off,
                    None => r.cpu_spin.mode == SpinMode::Uid,
                    Some(CpuClass::DemoteOnly | CpuClass::Exempt) => false,
                }
        }
        K_IO => {
            r.io_hog.on && r.io_hog.kill && !p.io_ok && !p.cpu_ok && class == Some(CpuClass::Kill)
        }
        K_FILL => r.disk_fill.on && !p.io_ok && class != Some(CpuClass::DemoteOnly),
        _ => false,
    }
}

/// The ladder's kill victim for `kind` (`K_CPU`, `K_IO`, `K_FILL`): an eligible row whose rule wants it killed and
/// that the current policy still allows (`kill_ok`); the longest CPU or I/O streak, or the most bytes in the fill
/// streak. Pure.
pub fn kill_pick(t: &Table, kind: u8, r: &Rules, pol: &Policy) -> Option<usize> {
    let mut best: Option<(usize, u64)> = None;
    for (i, p) in t.procs.iter().enumerate() {
        if p.stuck || p.lad.kill & kind == 0 || !kill_ok(p, kind, r, pol) {
            continue;
        }
        let score = match kind {
            K_CPU => p.lad.cpu.spun_ms(),
            K_IO => p.lad.io.spun_ms(),
            _ => p.lad.fill_bytes,
        };
        if best.is_none_or(|(_, s)| score > s) {
            best = Some((i, score));
        }
    }
    best.map(|(i, _)| i)
}

// ── the swarm rule ──────────────────────────────────────────────────────────────────────────────

/// A held swarm unit: its root's (pid, start) and its calm windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldUnit {
    pub pid: i32,
    pub start_us: u64,
    pub calm: u8,
}

/// What `Swarm::step` needs.
#[derive(Clone, Copy, Debug)]
pub struct SwarmIn {
    pub window_ms: u64,
    pub hz: u64,
    pub ncpu: u32,
    pub load1: f64,
    /// The CPU of every process the lifeboat could read (own plus reaped children), summed this window; None when it
    /// was not read. Root reads every uid (a test as a user reads its own).
    pub all_cpu: Option<u64>,
}

/// The swarm rule's state between windows.
#[derive(Clone, Copy, Debug, Default)]
pub struct Swarm {
    pub units: [HeldUnit; MAX_UNITS as usize],
    pub n: usize,
    /// The host trigger's clock. It runs only with the rule on and a policy loaded, and stands still otherwise.
    host: Streak,
    last_all: Option<u64>,
    /// The host's busy share over the last window, in percent (None: not known yet).
    pub busy_pct: Option<u32>,
    pub load1: f64,
    /// The host trigger over the last window, read with the rule off and without a policy too.
    pub load: HostLoad,
}

/// The root of row `i`'s unit: up through parents that are swarm members of the same uid (`Table::unit_parent`). A
/// plain `/bin/` shell is passed through (an agent's `/bin/zsh -c <cmd>` and its children are one unit); the walk
/// stops below a `boundary` tier member (the owner's agent binary), and at any other protected parent (tmux when the
/// policy protects it), another uid or launchd, so each command the agent runs is its own unit and a launchd service
/// is one.
pub fn unit_root(t: &Table, i: usize) -> usize {
    let mut cur = i;
    for _ in 0..MAX_DEPTH {
        match t.unit_parent(cur) {
            Some(up) => cur = up,
            None => break,
        }
    }
    cur
}

/// May the unit rooted at row `root` not be held? Its root's tier is `exempt`, or a member is `cpu_ok` (a build). Both
/// `Swarm::pick` and the upkeep of a held unit use it.
fn unit_exempt(t: &Table, root: usize, pol: &Policy) -> bool {
    t.get(root).is_some_and(|p| {
        class_of(p, pol) == Some(CpuClass::Exempt)
            || t.procs
                .iter()
                .enumerate()
                .any(|(j, q)| q.cpu_ok && q.uid == p.uid && q.swarm_ok() && unit_root(t, j) == root)
    })
}

impl Swarm {
    pub fn held(&self) -> &[HeldUnit] {
        self.units.get(..self.n).unwrap_or(&[])
    }

    fn release(&mut self, k: usize) {
        let last = self.n.saturating_sub(1);
        if let Some(l) = self.units.get(last).copied() {
            if let Some(slot) = self.units.get_mut(k) {
                *slot = l;
            }
        }
        self.n = last;
    }

    /// One window of the swarm rule: unit CPU, the trigger, the releases, the pick, then each member's `swarm_on`.
    /// Pure. Without a policy, or with the rule off, every unit is released.
    pub fn step(&mut self, t: &mut Table, w: &SwarmIn, r: &Rules, pol: Option<&Policy>) {
        let c = &r.cpu_swarm;
        let ncpu = u64::from(w.ncpu.max(1));
        self.load1 = w.load1;
        self.busy_pct = match (w.all_cpu, self.last_all) {
            (Some(now), Some(then)) => {
                let used = now.saturating_sub(then);
                // Ticks a fully busy host spends in the window: hz x seconds x cores.
                let cap = (w.hz.saturating_mul(w.window_ms) / 1000)
                    .saturating_mul(ncpu)
                    .max(1);
                Some(
                    u32::try_from(
                        used.saturating_mul(100)
                            .checked_div(cap)
                            .unwrap_or(0)
                            .min(100),
                    )
                    .unwrap_or(100),
                )
            }
            _ => None,
        };
        self.last_all = w.all_cpu;
        self.load = HostLoad::of(w.load1, self.busy_pct, w.ncpu, c);
        let line = u64::from(c.unit_cores).saturating_mul(1000);
        // Unit CPU for every row (only roots are read): the unit's CPU (own plus reaped children, through plain shells:
        // `Proc::unit_cpu`) over the window. Kept current with the rule off too, so the first window after it comes
        // back is a true one.
        for p in &mut t.procs {
            let used = p.unit_cpu.saturating_sub(p.lad.win_unit_cpu);
            p.lad.unit_milli = milli_of(used, w.hz, w.window_ms).min(ncpu.saturating_mul(1000));
            p.lad.unit_hot = if p.lad.unit_milli >= line {
                p.lad.unit_hot.saturating_add(1)
            } else {
                0
            };
            p.lad.win_unit_cpu = p.unit_cpu;
        }
        let Some(pol) = pol.filter(|_| c.on) else {
            self.n = 0;
            for p in &mut t.procs {
                p.lad.swarm_on = false;
            }
            return;
        };
        // A unit whose root is gone, or is no longer a root (it got a parent in the unit), is let go.
        let mut k = 0;
        while k < self.n {
            let Some(u) = self.units.get(k).copied() else {
                break;
            };
            let i = t
                .find(u.pid)
                .filter(|&i| t.get(i).is_some_and(|p| p.start_us == u.start_us));
            match i {
                None => self.release(k),
                Some(i) if unit_root(t, i) != i || !t.get(i).is_some_and(Proc::swarm_ok) => {
                    self.release(k)
                }
                // The policy may name a member `cpu_ok` (or the root's tier `exempt`) after the hold: the exemption
                // `pick` applies holds for a unit already held too (2026-12-14 review).
                Some(i) if unit_exempt(t, i, pol) => self.release(k),
                Some(_) => k = k.saturating_add(1),
            }
        }
        match self.load {
            HostLoad::Hot => self.host.hot(w.window_ms),
            HostLoad::Busy => self.host.between(),
            HostLoad::Calm => {
                if self.host.calm() {
                    self.n = 0;
                    self.host.restart();
                }
            }
        }
        // A held unit that went quiet by itself (under a quarter of the line for 2 windows) is let go.
        let mut k = 0;
        while k < self.n {
            let Some(u) = self.units.get(k).copied() else {
                break;
            };
            let milli = t
                .find(u.pid)
                .and_then(|i| t.get(i))
                .map_or(0, |p| p.lad.unit_milli);
            let calm = if milli < line / 4 {
                u.calm.saturating_add(1)
            } else {
                0
            };
            if calm >= CALM_WINDOWS {
                self.release(k);
                continue;
            }
            if let Some(slot) = self.units.get_mut(k) {
                slot.calm = calm;
            }
            k = k.saturating_add(1);
        }
        let max = usize::try_from(c.max_units.min(MAX_UNITS)).unwrap_or(0);
        if self.load == HostLoad::Hot
            && self.host.due(2, c.after_s.saturating_mul(1000))
            && self.n < max
        {
            if let Some(i) = self.pick(t, pol, line) {
                if let Some(p) = t.get(i) {
                    let u = HeldUnit {
                        pid: p.pid,
                        start_us: p.start_us,
                        calm: 0,
                    };
                    if let Some(slot) = self.units.get_mut(self.n) {
                        *slot = u;
                        self.n = self.n.saturating_add(1);
                    }
                }
            }
        }
        self.mark(t, pol);
    }

    /// The busiest root of the policy's uid at the line for 2 windows, not held yet, and not exempt: its root's tier is
    /// not `exempt`, and no member is `cpu_ok` (a build). A root may be a plain `/bin/` shell.
    fn pick(&self, t: &Table, pol: &Policy, line: u64) -> Option<usize> {
        let mut best: Option<(usize, u64)> = None;
        for (i, p) in t.procs.iter().enumerate() {
            if !p.swarm_ok() || p.uid != pol.uid || p.lad.unit_hot < 2 || p.lad.unit_milli < line {
                continue;
            }
            if self
                .held()
                .iter()
                .any(|u| u.pid == p.pid && u.start_us == p.start_us)
            {
                continue;
            }
            if unit_root(t, i) != i || unit_exempt(t, i, pol) {
                continue;
            }
            if best.is_some_and(|(_, m)| p.lad.unit_milli <= m) {
                continue;
            }
            best = Some((i, p.lad.unit_milli));
        }
        best.map(|(i, _)| i)
    }

    /// Each row's `swarm_on`: a swarm member (`Proc::swarm_ok`: a plain `/bin/` shell too) of the policy's uid whose
    /// unit is held, unless it is `cpu_ok` or its tier is `exempt`.
    fn mark(&self, t: &mut Table, pol: &Policy) {
        for i in 0..t.procs.len() {
            let on = t.get(i).is_some_and(|p| {
                p.swarm_ok()
                    && p.uid == pol.uid
                    && !p.cpu_ok
                    && class_of(p, pol) != Some(CpuClass::Exempt)
                    && self.n > 0
                    && {
                        let root = unit_root(t, i);
                        t.get(root).is_some_and(|r| {
                            self.held()
                                .iter()
                                .any(|u| u.pid == r.pid && u.start_us == r.start_us)
                        })
                    }
            });
            if let Some(p) = t.procs.get_mut(i) {
                p.lad.swarm_on = on;
            }
        }
    }
}

// ── the ledger (the edge) ───────────────────────────────────────────────────────────────────────

/// One process the lifeboat moved into the background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub pid: i32,
    pub start_us: u64,
    pub uid: u32,
    pub kinds: u8,
    /// Wall time of the demotion, µs.
    pub at_us: u64,
    pub pgid: i32,
    pub hold: Hold,
}

/// Where an entry's demotion stands. Not in the file: at start every saved entry is `InBand` (`restore` lifts it, and drops
/// one whose process is not in the band with no call).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hold {
    /// Recorded, not yet applied: the `setpriority` waits until `demotions.json` holds the entry (intent first,
    /// 2026-12-14, review round 2).
    Intent,
    /// In the band because of the lifeboat.
    #[default]
    InBand,
    /// A lift was due and its `setpriority(..., 0)` (or a born-into-the-band descendant's) failed while the process
    /// lives: the entry stays and the lift is tried again at the next reconcile (2026-12-14, review round 2).
    LiftOwed {
        /// The last failed lift that was logged: its wall time (µs) and errno (0: only a descendant's call failed). A lift
        /// that keeps failing writes one line at its first failure, then at most one each `LIFT_RETELL_US` or when the
        /// errno changes (`Ledger::tell_lift`): the SSD-write budget.
        told: Option<(u64, i32)>,
    },
}

impl Entry {
    fn new(p: &Proc, kinds: u8, at_us: u64, hold: Hold) -> Entry {
        Entry {
            pid: p.pid,
            start_us: p.start_us,
            uid: p.uid,
            kinds,
            at_us,
            pgid: p.pgid,
            hold,
        }
    }

    /// Its `setpriority` was made (or inherited): not an intent.
    fn applied(&self) -> bool {
        self.hold != Hold::Intent
    }

    fn lift_owed(&self) -> bool {
        matches!(self.hold, Hold::LiftOwed { .. })
    }
}

/// The system calls the edge needs (the real one is `kill::RealOs`; tests use a fake).
pub trait Prio {
    /// (start time µs, uid), or None when gone.
    fn identity(&self, pid: i32) -> Option<(u64, u32)>;
    /// In the background band now? None: unreadable.
    fn is_bg(&mut self, pid: i32) -> Option<bool>;
    fn set_bg(&mut self, pid: i32, on: bool) -> Result<(), i32>;
    /// Its executable is now on the hard protect list (or unreadable).
    fn now_protected(&mut self, pid: i32, uid: u32) -> bool;
    /// The same, except that a `/bin/` shell protected by nothing else does not count (a swarm member).
    fn now_protected_but_shell(&mut self, pid: i32, uid: u32) -> bool;
    /// The same, for a guest VM (`crate::guests::demotable`): it may be demoted only when its executable is exactly the
    /// Virtualization.framework XPC service. A fake that does not say is protected (the safe answer).
    fn now_protected_but_guest(&mut self, pid: i32, uid: u32) -> bool {
        self.now_protected(pid, uid)
    }
}

impl Prio for crate::kill::RealOs<'_> {
    fn identity(&self, pid: i32) -> Option<(u64, u32)> {
        bold_sys::identity(pid)
    }
    fn is_bg(&mut self, pid: i32) -> Option<bool> {
        bold_sys::is_background(pid)
    }
    fn set_bg(&mut self, pid: i32, on: bool) -> Result<(), i32> {
        bold_sys::set_background(pid, on)
    }
    fn now_protected(&mut self, pid: i32, uid: u32) -> bool {
        crate::kill::Os::now_protected(self, pid, uid)
    }
    fn now_protected_but_shell(&mut self, pid: i32, uid: u32) -> bool {
        crate::kill::Os::now_protected_but_shell(self, pid, uid)
    }
    fn now_protected_but_guest(&mut self, pid: i32, uid: u32) -> bool {
        let len = bold_sys::exe_path_into(pid, self.path).unwrap_or(0);
        let path = self.path.get(..len).unwrap_or(&[]);
        !crate::guests::demotable(pid, uid, self.self_pid, path, self.protect)
    }
}

/// Why a lift happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiftWhy {
    /// No rule holds it any more (the condition cleared, the rule or the policy went away).
    Clear,
    /// The effective mode is dry run: nothing is held.
    DryRun,
    /// A saved entry of an earlier daemon (`restore`).
    Restore,
}

/// What the edge did, for the log (the daemon writes one line per act).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Moved into the background and recorded.
    Demote { row: usize, kinds: u8 },
    /// Dry run: would have.
    WouldDemote { row: usize, kinds: u8 },
    /// Not demoted: why (already in the background, the identity changed, protected now, the call failed, the
    /// ledger is full), and the errno for a failed call.
    Skip {
        row: usize,
        kinds: u8,
        why: &'static str,
        errno: i32,
    },
    /// Lifted: the entry, its row when it is in the table, the descendants lifted with it, and the call's errno.
    Lift {
        e: Entry,
        row: Option<usize>,
        kids: u32,
        why: LiftWhy,
        errno: Option<i32>,
    },
    /// A process born into the background under `under` and orphaned to launchd, lifted; or, with an errno, its
    /// lift failed. `kept`: it is in the ledger (`Hold::LiftOwed`) for a retry; false when the ledger is full.
    Orphan {
        row: usize,
        under: Entry,
        errno: Option<i32>,
        kept: bool,
    },
    /// A process a rule wants held that is in the background because it was born under the demoted `under` (it
    /// inherited the band at fork): recorded in the ledger with no call, so its own rule decides its lift.
    Adopt { row: usize, kinds: u8, under: Entry },
}

/// May the process of an entry be moved into the band now?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    Free,
    /// It is in the band already.
    InBand,
    Refused(&'static str),
}

/// The gates of a demotion: the identity (pid, start, uid), the protect list, the band, in that order. Read when an
/// intent is recorded, and again just before its call, which may come several windows later. `p`: the row of `e`'s
/// process. A guest VM and a plain `/bin/` shell are on the protect list, so each has its own check.
fn gate(e: &Entry, p: &Proc, os: &mut dyn Prio) -> Gate {
    if os.identity(e.pid) != Some((e.start_us, e.uid)) {
        return Gate::Refused("the pid is gone or changed");
    }
    let protected = if p.guest && e.kinds == K_GUEST {
        os.now_protected_but_guest(e.pid, e.uid)
    } else if !p.eligible() && p.swarm_ok() {
        os.now_protected_but_shell(e.pid, e.uid)
    } else {
        os.now_protected(e.pid, e.uid)
    };
    if protected {
        return Gate::Refused("it now runs a protected binary");
    }
    match os.is_bg(e.pid) {
        Some(false) => Gate::Free,
        Some(true) => Gate::InBand,
        None => Gate::Refused("its priority could not be read"),
    }
}

/// Row `i` is not demoted and not tried again (`Ladder::hands_off`).
fn refuse(
    t: &mut Table,
    i: usize,
    kinds: u8,
    why: &'static str,
    errno: i32,
    emit: &mut dyn FnMut(&Table, Act),
) {
    if let Some(q) = t.procs.get_mut(i) {
        q.lad.hands_off = true;
    }
    emit(
        t,
        Act::Skip {
            row: i,
            kinds,
            why,
            errno,
        },
    );
}

/// Row `i` is in the band by another hand: logged once, and checked again each window.
fn skip_in_band(t: &mut Table, i: usize, kinds: u8, emit: &mut dyn FnMut(&Table, Act)) {
    let Some(q) = t.procs.get_mut(i) else { return };
    if q.lad.logged & LOGGED_BG != 0 {
        return;
    }
    q.lad.logged |= LOGGED_BG;
    emit(
        t,
        Act::Skip {
            row: i,
            kinds,
            why: "already in the background (App Nap, taskpolicy or its owner): not recorded",
            errno: 0,
        },
    );
}

pub struct Ledger {
    e: [Entry; MAX_LEDGER],
    n: usize,
    /// Changed since the last `take_dirty` (the daemon queues `demotions.json` then).
    dirty: bool,
}

impl Default for Ledger {
    fn default() -> Self {
        Ledger {
            e: [Entry::default(); MAX_LEDGER],
            n: 0,
            dirty: false,
        }
    }
}

impl Ledger {
    pub fn entries(&self) -> &[Entry] {
        self.e.get(..self.n).unwrap_or(&[])
    }

    pub fn len(&self) -> usize {
        self.n
    }

    /// Entries whose lift failed and waits for a retry (`Hold::LiftOwed`; status.json `lift_pending`).
    pub fn lift_pending(&self) -> usize {
        self.entries().iter().filter(|e| e.lift_owed()).count()
    }

    /// After `lift_entry(k)` on entry `e`: should its `lift` line be written? Always when the entry went (the lift
    /// worked, or the process is gone). When it stayed (`Hold::LiftOwed`): at its first failure, when the errno
    /// changed, and then at most once each `LIFT_RETELL_US` (2026-12-14: a lift that keeps failing must not write a
    /// line every poll; the SSD-write budget). The count is in status.json either way.
    fn tell_lift(&mut self, k: usize, e: Entry, errno: Option<i32>, now_us: u64) -> bool {
        let n = self.n;
        let slot = self
            .e
            .get_mut(k)
            .filter(|s| k < n && s.pid == e.pid && s.start_us == e.start_us);
        let Some(Hold::LiftOwed { told }) = slot.map(|s| &mut s.hold) else {
            return true;
        };
        let code = errno.unwrap_or(0);
        let due = told.is_none_or(|(at_us, last)| {
            last != code || now_us.saturating_sub(at_us) >= LIFT_RETELL_US
        });
        if due {
            *told = Some((now_us, code));
        }
        due
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Write the file again at the next chance (the last write failed).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn find(&self, pid: i32, start_us: u64) -> Option<usize> {
        self.entries()
            .iter()
            .position(|e| e.pid == pid && e.start_us == start_us)
    }

    fn push(&mut self, e: Entry) -> bool {
        match self.e.get_mut(self.n) {
            Some(slot) => {
                *slot = e;
                self.n = self.n.saturating_add(1);
                self.dirty = true;
                true
            }
            None => false,
        }
    }

    fn remove(&mut self, k: usize) {
        let last = self.n.saturating_sub(1);
        if let Some(l) = self.e.get(last).copied() {
            if let Some(slot) = self.e.get_mut(k) {
                *slot = l;
            }
        }
        self.n = last;
        self.dirty = true;
    }

    /// Walk up from row `i` through its strict ancestors (the table's parent links, same uid, any protection) to the
    /// first one for which `stop` has an answer.
    fn ancestor<T>(t: &Table, i: usize, stop: impl Fn(&Proc) -> Option<T>) -> Option<T> {
        let uid = t.get(i)?.uid;
        let mut cur = i;
        for _ in 0..MAX_DEPTH {
            let up = t.find(t.get(cur)?.ppid)?;
            let q = t.get(up)?;
            if up == cur || q.uid != uid || q.pid <= 1 {
                return None;
            }
            if let Some(found) = stop(q) {
                return Some(found);
            }
            cur = up;
        }
        None
    }

    /// The applied entry of `q`, if it has one. An unapplied intent (`Hold::Intent`) is passed over: its process is not
    /// in the band because of us, so nothing under it inherited a demotion from it (2026-12-14, review round 3, Astra
    /// #1: a child in the band by its own hand was adopted under a pending parent, counted as demoted, and could be
    /// killed).
    fn applied_entry(&self, q: &Proc) -> Option<usize> {
        self.find(q.pid, q.start_us)
            .filter(|&k| self.entries().get(k).is_some_and(Entry::applied))
    }

    /// The applied ledger entry that is the nearest strict ancestor of row `i`, if any.
    fn nearest_entry(&self, t: &Table, i: usize) -> Option<usize> {
        Self::ancestor(t, i, |q| self.applied_entry(q))
    }

    /// Row `i` descends from `root` (a pid and start time) with no applied ledger entry between them: what `root` would
    /// lift as born into the band under it. For a root that is an entry, this is `nearest_entry(t, i)` naming it.
    fn under_root(&self, t: &Table, i: usize, root: (i32, u64)) -> bool {
        Self::ancestor(t, i, |q| {
            if (q.pid, q.start_us) == root {
                Some(true)
            } else {
                self.applied_entry(q).map(|_| false)
            }
        }) == Some(true)
    }

    /// Lift the rows born into the band under `root` since `root.at_us` (`under_root`, not entries themselves).
    /// Returns (lifted, a lift is still owed): owed when a call failed, or when a live descendant's band could not be
    /// read (review round 5, Astra #3: an unreadable one was passed over, and the entry that owed it could go).
    fn lift_kids(&self, t: &mut Table, root: Entry, os: &mut dyn Prio) -> (u32, bool) {
        let (mut kids, mut owed) = (0u32, false);
        for i in 0..t.procs.len() {
            let Some(p) = t.get(i).copied() else { break };
            if p.start_us.saturating_add(BORN_SLACK_US) < root.at_us
                || p.uid != root.uid
                || p.uid == 0
                || p.stat == 5
            {
                continue;
            }
            if self.find(p.pid, p.start_us).is_some()
                || !self.under_root(t, i, (root.pid, root.start_us))
            {
                continue;
            }
            // Review round 7 (Astra, the attached-worker gap of round 5 #3): only a read that names another process
            // lets the descendant go. An unreadable identity of a live row is owed (the entry stays, `LiftOwed`,
            // and the next window reads it again), as for the orphan itself. Before, it was passed over like a gone
            // one, the orphan's entry was dropped, and the worker kept the band for good. Bounded: the obligation
            // ends when the row leaves the table (gone) or its identity names another start or uid.
            match os.identity(p.pid) {
                Some(id) if id == (p.start_us, p.uid) => {}
                Some(_) => continue, // a new process under the pid: nothing owed
                None => {
                    owed = true;
                    continue;
                }
            }
            match os.is_bg(p.pid) {
                Some(true) => {
                    if os.set_bg(p.pid, false).is_ok() {
                        kids = kids.saturating_add(1);
                        // Out of the band again: its own rules may demote it later.
                        if let Some(q) = t.procs.get_mut(i) {
                            q.lad.hands_off = false;
                        }
                    } else {
                        owed = true;
                    }
                }
                None => owed = true,
                Some(false) => {}
            }
        }
        (kids, owed)
    }

    /// Lift entry `k` (when it is still the same process) and the rows born into the background under it since its
    /// demotion, then drop it. When a call fails and the process is still the same, the entry is kept and marked
    /// `Hold::LiftOwed` instead: the next reconcile tries again (before 2026-12-14 it was dropped, so a failed lift was
    /// never retried and status.json counted it as lifted). Returns (descendants lifted, the entry's own errno).
    ///
    /// Review round 5 (Astra #3): the entry is also kept while a lift is still owed to a descendant, even when its
    /// own process is gone, and while its process is still in `t` but no longer the same (it exited after the
    /// table was read). Its descendants are then re-parented to launchd, and the next poll's `lift_orphans` finds
    /// them under this entry only through the previous table, so the entry must outlive that poll. Before, it was
    /// dropped and they stayed in the band for good. The next reconcile drops it once its row is gone.
    fn lift_entry(&mut self, k: usize, t: &mut Table, os: &mut dyn Prio) -> (u32, Option<i32>) {
        let Some(e) = self.entries().get(k).copied() else {
            return (0, None);
        };
        let (kids, kid_failed) = self.lift_kids(t, e, os);
        let in_table = t
            .find(e.pid)
            .and_then(|i| t.procs.get_mut(i))
            .filter(|q| q.start_us == e.start_us);
        let in_table = match in_table {
            Some(q) => {
                q.lad.hands_off = false;
                true
            }
            None => false,
        };
        let same = e.uid != 0 && os.identity(e.pid) == Some((e.start_us, e.uid));
        // Not in the band (a saved intent whose call never came, or someone else lifted it): nothing to undo.
        let errno = if same && os.is_bg(e.pid) != Some(false) {
            os.set_bg(e.pid, false).err()
        } else {
            None
        };
        let exited_since_read = !same && in_table && e.uid != 0;
        if (same && errno.is_some()) || kid_failed || exited_since_read {
            if let Some(slot) = self.e.get_mut(k).filter(|s| !s.lift_owed()) {
                slot.hold = Hold::LiftOwed { told: None };
            }
        } else {
            self.remove(k);
        }
        (kids, errno)
    }

    /// `reconcile_with` a ledger file that is always saved at once (the tests).
    #[cfg(test)]
    pub fn reconcile(
        &mut self,
        t: &mut Table,
        mode: Mode,
        allow_new: bool,
        now_us: u64,
        os: &mut dyn Prio,
        emit: &mut dyn FnMut(&Table, Act),
    ) {
        self.reconcile_with(t, mode, allow_new, now_us, os, &mut |_| true, emit);
    }

    /// The intents (`Hold::Intent`): when `durable` saved the ledger holding them (the daemon writes
    /// `demotions.json` and waits a bounded time for it), make each call; a failed or changed one is dropped and
    /// logged. When it did not, nothing moves: one `skip` line, and the intents wait for the next window. A crash
    /// between the save and the call leaves an entry whose process is not in the band: `restore` drops it.
    ///
    /// An intent may have waited several windows, so the call passes the same gates as a fresh demotion, at the
    /// call (2026-12-14, review round 3, Astra #3): nothing while the old reaper acts (`allow_new` false: the
    /// intents wait), at most `MAX_ACTIONS` calls (the rest wait for the next window), and just before each call the
    /// identity (pid and start), the hard protect list and the band again. One that runs a protected binary now, or
    /// whose priority cannot be read, is dropped and hands off; one already in the band (App Nap, `taskpolicy -b`) is
    /// dropped with no call and checked again at the next window, like a fresh one. Before, the backlog of every
    /// failed save was applied at once, past the cap and the reaper interlock, with only the identity checked.
    #[allow(clippy::too_many_arguments)]
    fn apply_intents(
        &mut self,
        t: &mut Table,
        allow_new: bool,
        now_us: u64,
        os: &mut dyn Prio,
        durable: &mut dyn FnMut(&Ledger) -> bool,
        emit: &mut dyn FnMut(&Table, Act),
    ) {
        if !allow_new || self.entries().iter().all(Entry::applied) {
            return;
        }
        let mut calls = 0usize;
        let saved = durable(self);
        if saved {
            self.dirty = false; // the file holds this ledger
        }
        let mut k = self.n;
        let mut told = false;
        while k > 0 {
            k = k.saturating_sub(1);
            let Some(e) = self.entries().get(k).copied().filter(|e| !e.applied()) else {
                continue;
            };
            let Some(i) = t
                .find(e.pid)
                .filter(|&i| t.get(i).is_some_and(|p| p.start_us == e.start_us))
            else {
                continue;
            };
            if !saved {
                if !told {
                    told = true;
                    emit(
                        t,
                        Act::Skip {
                            row: i,
                            kinds: e.kinds,
                            why: "the demotion ledger could not be saved first: the demotion waits for the next window",
                            errno: 0,
                        },
                    );
                }
                continue;
            }
            if calls >= MAX_ACTIONS {
                continue; // the cap: the rest wait for the next window
            }
            let Some(p) = t.get(i).copied() else {
                continue;
            };
            match gate(&e, &p, os) {
                Gate::Free => {
                    calls = calls.saturating_add(1);
                    if let Err(errno) = os.set_bg(e.pid, true) {
                        self.remove(k);
                        refuse(t, i, e.kinds, "setpriority failed", errno, emit);
                        continue;
                    }
                    // The demotion is in force from now: a child born before this call did not inherit it
                    // (`nearest_entry`, `lift_entry`), however long the intent waited (review round 3, Astra #1).
                    if let Some(slot) = self.e.get_mut(k) {
                        slot.hold = Hold::InBand;
                        if slot.at_us != now_us {
                            slot.at_us = now_us;
                            self.dirty = true;
                        }
                    }
                    emit(
                        t,
                        Act::Demote {
                            row: i,
                            kinds: e.kinds,
                        },
                    );
                }
                Gate::InBand => {
                    // In the band by another hand since the intent: not ours, never recorded; checked again
                    // each window like a fresh one (no hands off).
                    self.remove(k);
                    skip_in_band(t, i, e.kinds, emit);
                }
                Gate::Refused(why) => {
                    self.remove(k);
                    refuse(t, i, e.kinds, why, 0, emit);
                }
            }
        }
    }

    /// One window at the edge. For every entry: drop it when its process is gone; lift it when no rule holds it now
    /// (or the mode is dry run); else update its kinds. Then every row the rules want held and the ledger does not
    /// hold yet: dry run logs `would-demote` once per kind; armed (and `allow_new`: the old reaper is not acting)
    /// checks the identity, the uid (never 0), the protect list and the band, and records an intent only for a
    /// process that was not in the background. Intent first (2026-12-14, review round 2): `durable` must save the
    /// ledger holding the intents before any `setpriority` (`apply_intents`), so a crash never leaves a demotion the
    /// file does not hold. At most `MAX_ACTIONS` new demotions. `emit` gets one act per line.
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_with(
        &mut self,
        t: &mut Table,
        mode: Mode,
        allow_new: bool,
        now_us: u64,
        os: &mut dyn Prio,
        durable: &mut dyn FnMut(&Ledger) -> bool,
        emit: &mut dyn FnMut(&Table, Act),
    ) {
        let mut k = self.n;
        while k > 0 {
            k = k.saturating_sub(1);
            let Some(e) = self.entries().get(k).copied() else {
                continue;
            };
            let row = t
                .find(e.pid)
                .filter(|&i| t.get(i).is_some_and(|p| p.start_us == e.start_us));
            let Some(i) = row else {
                if os.identity(e.pid) != Some((e.start_us, e.uid)) {
                    self.remove(k); // gone: nothing to lift
                }
                continue;
            };
            let desired = match mode {
                Mode::Armed => t.get(i).map_or(0, |p| p.lad.desired()),
                Mode::DryRun => 0,
            };
            if !e.applied() {
                // Recorded, never applied (the file was not saved in time): nothing to lift.
                if desired == 0 {
                    self.remove(k);
                } else if let Some(slot) = self.e.get_mut(k).filter(|s| s.kinds != desired) {
                    slot.kinds = desired;
                    self.dirty = true;
                }
                continue;
            }
            if desired == 0 {
                let why = if mode == Mode::DryRun {
                    LiftWhy::DryRun
                } else {
                    LiftWhy::Clear
                };
                let (kids, errno) = self.lift_entry(k, t, os);
                if self.tell_lift(k, e, errno, now_us) {
                    emit(
                        t,
                        Act::Lift {
                            e,
                            row,
                            kids,
                            why,
                            errno,
                        },
                    );
                }
            } else if e.lift_owed() && os.is_bg(e.pid) != Some(true) {
                // A rule holds it again, but an earlier lift half worked (it is out of the band): drop the entry, and
                // the pass below demotes it again like any other. Review round 5 (Astra #3): only once no lift is
                // owed to a descendant born into the band under it; a new demotion's later time would not cover it.
                let (_, owed) = self.lift_kids(t, e, os);
                if !owed {
                    self.remove(k);
                }
                continue;
            } else {
                // Held again, and still in the band: an ordinary entry.
                if let Some(slot) = self.e.get_mut(k) {
                    slot.hold = Hold::InBand;
                    if desired != slot.kinds {
                        slot.kinds = desired;
                        self.dirty = true;
                    }
                }
            }
        }
        // `banded` is set again below: true only for a row in the ledger, or (dry run) one a rule wants held.
        for q in &mut t.procs {
            q.lad.banded = false;
        }
        // `actions` counts the calls that moved a process (a refusal is not charged); one "ledger full" line a window.
        let (mut actions, mut full_logged) = (0usize, false);
        for i in 0..t.procs.len() {
            let Some(p) = t.get(i).copied() else { break };
            let kinds = p.lad.desired();
            // A plain `/bin/` shell is demoted only as a swarm unit member (`Proc::swarm_ok`), never for another rule.
            let shell = !p.eligible() && p.swarm_ok();
            let guest = p.guest && kinds == K_GUEST;
            let member = p.eligible() || (shell && kinds == K_SWARM) || guest;
            if kinds == 0 || !member || p.uid == 0 || self.find(p.pid, p.start_us).is_some() {
                continue;
            }
            if mode == Mode::DryRun {
                if let Some(q) = t.procs.get_mut(i) {
                    q.lad.banded = true;
                }
                if p.lad.logged & kinds != kinds {
                    emit(t, Act::WouldDemote { row: i, kinds });
                    if let Some(q) = t.procs.get_mut(i) {
                        q.lad.logged |= kinds;
                    }
                }
                continue;
            }
            if !allow_new || p.lad.hands_off || actions >= MAX_ACTIONS {
                continue;
            }
            if self.n >= MAX_LEDGER {
                if p.lad.logged & LOGGED_FULL == 0 && !full_logged {
                    full_logged = true;
                    emit(
                        t,
                        Act::Skip {
                            row: i,
                            kinds,
                            why: "the demotion ledger is full",
                            errno: 0,
                        },
                    );
                    if let Some(q) = t.procs.get_mut(i) {
                        q.lad.logged |= LOGGED_FULL;
                    }
                }
                continue;
            }
            // Born under a demoted ancestor after its demotion: in the band because of us.
            let under = self
                .nearest_entry(t, i)
                .and_then(|k| self.entries().get(k).copied())
                .filter(|e| p.start_us.saturating_add(BORN_SLACK_US) >= e.at_us);
            let e = Entry::new(&p, kinds, now_us, Hold::Intent);
            match gate(&e, &p, os) {
                Gate::Free => {
                    // Intent first: recorded now, moved only once the ledger file holds it (below).
                    actions = actions.saturating_add(1);
                    self.push(e);
                }
                Gate::InBand => {
                    if let Some(under) = under {
                        // Its band dates from `under`'s demotion, not from now (review round 5, Astra #3): a child it
                        // forked in between inherited the band too, and it is lifted with this entry. With now, that
                        // child was born "before" this entry, under it, and no lift took it.
                        self.push(Entry {
                            at_us: under.at_us,
                            hold: Hold::InBand,
                            ..e
                        });
                        emit(
                            t,
                            Act::Adopt {
                                row: i,
                                kinds,
                                under,
                            },
                        );
                    } else {
                        skip_in_band(t, i, kinds, emit);
                    }
                }
                Gate::Refused(why) => refuse(t, i, kinds, why, 0, emit),
            }
        }
        self.apply_intents(t, allow_new, now_us, os, durable, emit);
        // Every process the ledger holds now runs in the band: the next window's kill may count its demotion.
        for e in self.entries().iter().filter(|e| e.applied()) {
            if let Some(q) = t
                .find(e.pid)
                .and_then(|i| t.procs.get_mut(i))
                .filter(|q| q.start_us == e.start_us)
            {
                q.lad.banded = true;
            }
        }
    }

    /// One poll at the edge, as the daemon runs it: `reconcile_with` when `reconcile` (a window, or a dry-run poll
    /// with entries: `daemon::reconcile_due`), and `lift_orphans` every poll.
    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &mut self,
        cur: &mut Table,
        prev: &Table,
        reconcile: bool,
        mode: Mode,
        allow_new: bool,
        now_us: u64,
        os: &mut dyn Prio,
        durable: &mut dyn FnMut(&Ledger) -> bool,
        emit: &mut dyn FnMut(&Table, Act),
    ) {
        self.lift_orphans(cur, prev, now_us, os, emit);
        if reconcile {
            self.reconcile_with(cur, mode, allow_new, now_us, os, durable, emit);
        }
    }

    /// Every poll while the ledger holds something: a process whose parent died (re-parented to launchd) was born
    /// into the background under a ledger entry when, by the PREVIOUS table's parent links, an entry is its nearest
    /// ancestor (or, for one born and orphaned between two polls, its process group is an entry's), and it started
    /// after that entry's demotion. No later lift would find it under the entry, so it is lifted now.
    pub fn lift_orphans(
        &mut self,
        cur: &mut Table,
        prev: &Table,
        now_us: u64,
        os: &mut dyn Prio,
        emit: &mut dyn FnMut(&Table, Act),
    ) {
        if self.n == 0 {
            return;
        }
        let mut actions = 0usize;
        for i in 0..cur.procs.len() {
            let Some(p) = cur.get(i).copied() else { break };
            if p.ppid != 1 || p.uid == 0 || p.stat == 5 {
                continue;
            }
            if self.find(p.pid, p.start_us).is_some() {
                continue;
            }
            let before = prev
                .find(p.pid)
                .filter(|&j| prev.get(j).is_some_and(|q| q.start_us == p.start_us));
            let under = match before {
                Some(j) if prev.get(j).is_some_and(|q| q.ppid != 1) => self.nearest_entry(prev, j),
                Some(_) => None,
                None => self
                    .entries()
                    .iter()
                    .position(|e| e.applied() && e.pgid == p.pgid && e.uid == p.uid),
            };
            let Some(e) = under.and_then(|k| self.entries().get(k).copied()) else {
                continue;
            };
            self.lift_orphan(cur, (i, e), &mut actions, now_us, os, emit);
        }
    }

    /// Lift row `i`, an orphan born into the band under entry `e` (when it started after that demotion), with its own
    /// descendants. `actions`: the lifts of this poll; one past `MAX_ACTIONS` becomes an entry that owes its lift.
    fn lift_orphan(
        &mut self,
        cur: &mut Table,
        (i, e): (usize, Entry),
        actions: &mut usize,
        now_us: u64,
        os: &mut dyn Prio,
        emit: &mut dyn FnMut(&Table, Act),
    ) {
        let Some(p) = cur.get(i).copied() else {
            return;
        };
        if p.start_us.saturating_add(BORN_SLACK_US) < e.at_us || p.uid != e.uid {
            return;
        }
        // Review round 4 (Astra #12): every orphan found here is an obligation, recorded before the cap limits
        // the calls. On the next poll it was orphaned already in the previous table, so this pass would never
        // find it again: one past the cap, or whose band cannot be read now, becomes its own entry marked
        // `LiftOwed` (no call now), and `reconcile_with` lifts it at the next window like any other. Only
        // a full ledger leaves no room: then the call is made now, past the cap.
        let carry = Entry::new(&p, e.kinds, e.at_us, Hold::LiftOwed { told: None });
        if *actions >= MAX_ACTIONS && self.push(carry) {
            return;
        }
        *actions = actions.saturating_add(1);
        // Review round 5 (Astra #3, round-4 identity case): only a read that names another process lets the
        // orphan go. An unreadable band or identity is carried (a `LiftOwed` entry). Before, an unreadable
        // identity dropped it, even when its band could not be read either.
        let bg = os.is_bg(p.pid);
        let id = os.identity(p.pid);
        if id.is_some_and(|x| x != (p.start_us, p.uid)) {
            return;
        }
        if bg.is_none() || id.is_none() {
            let _ = self.push(carry);
            return;
        }
        // Review round 5 (Astra #3): the orphan becomes an entry for the lift, so its own descendants born into
        // the band (a worker under it, whose parent is the orphan, not launchd) are lifted with it through the
        // same `lift_entry`, and one whose lift fails keeps the entry. Before, only the orphan was lifted and
        // its worker stayed in the band for good once the parent's entry went. The entry is dropped again at
        // once when everything was lifted; the file is not written for it then.
        let dirty = self.dirty;
        if self.push(Entry {
            hold: Hold::InBand,
            ..carry
        }) {
            let k = self.n.saturating_sub(1);
            let (_, errno) = self.lift_entry(k, cur, os);
            let kept = self
                .entries()
                .get(k)
                .is_some_and(|s| s.pid == p.pid && s.start_us == p.start_us);
            if !kept {
                self.dirty = dirty;
            }
            if let Some(code) = errno.filter(|_| kept) {
                if let Some(slot) = self.e.get_mut(k) {
                    slot.hold = Hold::LiftOwed {
                        told: Some((now_us, code)),
                    };
                }
            }
            if bg == Some(true) || errno.is_some() {
                emit(
                    cur,
                    Act::Orphan {
                        row: i,
                        under: e,
                        errno,
                        kept,
                    },
                );
            }
            return;
        }
        // A full ledger: no entry to carry it. Lift it now, and its descendants with it; a lift that fails is lost.
        let _ = self.lift_kids(cur, carry, os);
        if bg == Some(false) {
            return;
        }
        let errno = os.set_bg(p.pid, false).err();
        if errno.is_none() {
            if let Some(q) = cur.procs.get_mut(i) {
                q.lad.hands_off = false;
            }
        }
        emit(
            cur,
            Act::Orphan {
                row: i,
                under: e,
                errno,
                kept: false,
            },
        );
    }

    /// The ledger as `{"v":1,"demoted":[[pid,start_us,uid,kinds,at_us,pgid],...]}` (the writer thread writes it to
    /// `<state>/demotions.json`).
    pub fn write_json<const N: usize>(&self, b: &mut Buf<N>) {
        b.clear();
        b.push(b"{\"v\":1,\"demoted\":[");
        for (k, e) in self.entries().iter().enumerate() {
            let _ = write!(
                b,
                "{}[{},{},{},{},{},{}]",
                if k == 0 { "" } else { "," },
                e.pid,
                e.start_us,
                e.uid,
                e.kinds,
                e.at_us,
                e.pgid
            );
        }
        b.push(b"]}\n");
    }
}

/// The file the ledger is saved in, under the state directory.
pub const FILE: &str = "demotions.json";
/// The ledger file's buffer: `MAX_LEDGER` entries of at most 76 bytes, and the frame.
pub const LEDGER_BYTES: usize = 32 << 10;

/// Parse a saved ledger (our own format). At most `MAX_LEDGER` entries; a malformed entry is skipped. Allocates (it
/// runs once, at start).
pub fn parse_saved(text: &str) -> Vec<Entry> {
    let Ok(v) = bold_proto::json::parse(text) else {
        return Vec::new();
    };
    let Some(a) = v.field("demoted").and_then(bold_proto::json::Value::as_arr) else {
        return Vec::new();
    };
    let num = |x: Option<&bold_proto::json::Value>| x.and_then(bold_proto::json::Value::as_i64);
    a.iter()
        .filter_map(|x| {
            let f = x.as_arr()?;
            let e = Entry {
                pid: i32::try_from(num(f.first())?).ok()?,
                start_us: u64::try_from(num(f.get(1))?).ok()?,
                uid: u32::try_from(num(f.get(2))?).ok()?,
                kinds: u8::try_from(num(f.get(3))?).ok()?,
                at_us: u64::try_from(num(f.get(4))?).ok()?,
                pgid: i32::try_from(num(f.get(5))?).ok()?,
                hold: Hold::InBand,
            };
            (e.pid > 1 && e.uid != 0).then_some(e)
        })
        .take(MAX_LEDGER)
        .collect()
}

/// At start, before the first reconcile: lift every saved entry still alive with the same start time and uid (and
/// what was born into the background under it), whatever the mode (a lift only undoes our own demotion). One
/// `Act::Lift` with `LiftWhy::Restore` per entry still alive; afterwards the ledger holds only the entries whose lift
/// failed (`Hold::LiftOwed`: the next reconcile tries again). A process orphaned while the lifeboat was stopped, under
/// an entry that is gone or still alive, may be in the band: `left_group` finds it (`Act::Orphan`). Returns (saved,
/// gone).
pub fn restore(
    led: &mut Ledger,
    saved: &[Entry],
    t: &mut Table,
    now_us: u64,
    os: &mut dyn Prio,
    emit: &mut dyn FnMut(&Table, Act),
) -> (usize, usize) {
    led.n = 0;
    for e in saved {
        led.push(*e);
    }
    let mut gone = 0usize;
    // From the last entry down: `remove` moves the last entry (already done) into the slot it frees, and an entry
    // whose lift failed stays in the ledger (`LiftOwed`, retried at the next reconcile).
    let mut k = led.n;
    while k > 0 {
        k = k.saturating_sub(1);
        let Some(e) = led.entries().get(k).copied() else {
            continue;
        };
        if os.identity(e.pid) != Some((e.start_us, e.uid)) {
            gone = gone.saturating_add(1);
            led.remove(k);
            continue;
        }
        let row = t
            .find(e.pid)
            .filter(|&i| t.get(i).is_some_and(|p| p.start_us == e.start_us));
        let (kids, errno) = led.lift_entry(k, t, os);
        if led.tell_lift(k, e, errno, now_us) {
            emit(
                t,
                Act::Lift {
                    e,
                    row,
                    kids,
                    why: LiftWhy::Restore,
                    errno,
                },
            );
        }
    }
    let mut actions = 0usize;
    for i in 0..t.procs.len() {
        let under = t.get(i).and_then(|p| {
            let e = saved.iter().find(|e| left_group(t, p, e))?;
            led.find(p.pid, p.start_us).is_none().then_some(*e)
        });
        if let Some(e) = under {
            led.lift_orphan(t, (i, e), &mut actions, now_us, os, emit);
        }
    }
    led.dirty = true;
    (saved.len(), gone)
}

/// Is `p` a live orphan in the process group of `e`, an entry of an earlier daemon? The group must be the same one,
/// not a later group under the same number: `e` is of this boot (launchd started before it), and no process that
/// started after `e` leads the group.
fn left_group(t: &Table, p: &Proc, e: &Entry) -> bool {
    let started_before = |pid| {
        t.find(pid)
            .and_then(|i| t.get(i))
            .map(|q| q.start_us <= e.at_us)
    };
    p.ppid == 1
        && p.stat != 5
        && (p.uid, p.pgid) == (e.uid, e.pgid)
        && p.start_us.saturating_add(BORN_SLACK_US) >= e.at_us
        && started_before(1) == Some(true)
        && started_before(e.pgid) != Some(false)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::hints;
    use crate::ladder::{first_kind, kind_name, write_kinds};
    use crate::table::tests::{p, table};
    use crate::table::{derive, Clock};
    use std::collections::HashMap;

    const HZ: u64 = 24_000_000;
    const W: u64 = 30_000;
    const NOW_US: u64 = 1_800_000_000_000_000;

    fn pol() -> Policy {
        hints::parse(
            r#"{"v":1,"tiers":[
              {"name":"emu","rank":1,"level":"act","match":{"basename":"emu"},"unit":"process"},
              {"name":"session","rank":5,"level":"critical","match":{"basename":"session"},"unit":"group","cpu":"demote-only"},
              {"name":"sim","rank":2,"level":"act","match":{"basename":"sim"},"unit":"group","cpu":"exempt"}]}"#,
            501,
        )
        .unwrap()
    }

    /// A row: tier 1 emu, 2 session, 3 sim, 0 none; started long ago.
    fn row(pid: i32, tier: u16) -> Proc {
        let mut r = p(pid, 1, 64 << 20);
        r.hint_tier = tier;
        r.start_us = NOW_US - 3_600_000_000;
        r
    }

    fn input(window: bool) -> StepIn {
        StepIn {
            window_ms: window.then_some(W),
            hz: HZ,
            now_us: NOW_US,
            free_mb: 100_000,
            loaded: true,
            thermal_heavy: false,
            host_busy: false,
            host_overloaded: false,
        }
    }

    /// Run `n` windows on `rows`, each window adding `cpu` ticks of own CPU and `io` bytes read; returns the table.
    /// Each window ends like the daemon's: `step`, then the ledger demotes what the rules hold (every call works).
    fn windows(rows: &[Proc], n: usize, cpu: u64, io: u64, r: &Rules, w: StepIn) -> Table {
        let mut os = fake_for(&table(rows));
        windows_on(rows, n, cpu, io, r, w, &mut os, Mode::Armed)
    }

    /// `windows` with the edge's fake `os` and `mode`.
    #[allow(clippy::too_many_arguments)]
    fn windows_on(
        rows: &[Proc],
        n: usize,
        cpu: u64,
        io: u64,
        r: &Rules,
        w: StepIn,
        os: &mut Fake,
        mode: Mode,
    ) -> Table {
        let pol = pol();
        let mut led = Ledger::default();
        let mut prev = table(rows);
        derive(&mut prev, &Table::new(), &clock());
        step(&mut prev, &Table::new(), &w, r, Some(&pol), &mut |_| 0);
        for k in 1..=n as u64 {
            let next: Vec<Proc> = rows
                .iter()
                .map(|x| {
                    let mut y = *x;
                    y.own_cpu = cpu * k;
                    y.cpu = cpu * k;
                    y.read = io * k;
                    y
                })
                .collect();
            let mut cur = table(&next);
            derive(&mut cur, &prev, &clock());
            step(&mut cur, &prev, &w, r, Some(&pol), &mut |_| 1);
            if k < n as u64 {
                // The last window's table is returned as `decide` sees it: before that window's reconcile.
                led.reconcile(&mut cur, mode, true, NOW_US, os, &mut |_, _| {});
            }
            prev = cur;
        }
        prev
    }

    fn clock() -> Clock {
        Clock {
            now_ms: 0,
            prev_ms: 0,
            window: false,
            window_need: u64::MAX,
            hz: HZ,
            write_min: 1 << 20,
        }
    }

    /// A full core for a 30 s window, in ticks.
    const CORE: u64 = 30 * HZ;

    #[test]
    fn the_cpu_ladder_demotes_at_3_min_kills_a_tier_member_at_10_and_an_unclassified_one_only_in_uid_mode(
    ) {
        let r = Rules::default();
        // 5 windows (2.5 min): nothing; 6 (3 min): demoted, no kill yet.
        let t = windows(&[row(10, 1)], 5, CORE, 0, &r, input(true));
        assert!(!t.procs[0].lad.cpu_on, "under 3 minutes");
        let t = windows(&[row(10, 1)], 6, CORE, 0, &r, input(true));
        assert!(t.procs[0].lad.cpu_on && t.procs[0].lad.kill == 0);
        // 20 windows (10 min): the tier member is a kill victim; the session tier and an unclassified one are not.
        let t = windows(
            &[row(10, 1), row(11, 2), row(12, 0)],
            20,
            CORE,
            0,
            &r,
            input(true),
        );
        assert_eq!(kill_pick(&t, K_CPU, &r, &pol()), Some(0));
        assert!(
            t.procs[1].lad.cpu_on && t.procs[1].lad.kill == 0,
            "demote-only"
        );
        assert!(
            t.procs[2].lad.cpu_on && t.procs[2].lad.kill == 0,
            "policy mode: demote only"
        );
        // Mode uid: the unclassified one at 30 min, only while loaded.
        let mut ru = Rules::default();
        ru.cpu_spin.mode = SpinMode::Uid;
        let t = windows(&[row(12, 0)], 59, CORE, 0, &ru, input(true));
        assert_eq!(t.procs[0].lad.kill, 0, "29.5 min");
        let t = windows(&[row(12, 0)], 60, CORE, 0, &ru, input(true));
        assert_eq!(kill_pick(&t, K_CPU, &ru, &pol()), Some(0));
        let calm_host = StepIn {
            loaded: false,
            ..input(true)
        };
        let t = windows(&[row(12, 0)], 60, CORE, 0, &ru, calm_host);
        assert_eq!(t.procs[0].lad.kill, 0, "not while the host is not loaded");
    }

    #[test]
    fn a_kill_tier_time_of_two_windows_still_demotes_in_one_window_and_kills_only_in_a_later_one() {
        // Found on the test Mac (0.1.47): demote_after_s 30 and kill_tier_after_s 60 with 30 s windows. The ladder acts from
        // the second hot window, when both times are already reached; the kill must still wait for a later window.
        let w_s = W / 1000;
        let mut r = Rules::default();
        (r.cpu_spin.demote_after_s, r.cpu_spin.kill_tier_after_s) = (w_s, 2 * w_s);
        let on = |n: usize| windows(&[row(10, 1)], n, CORE, 0, &r, input(true));
        let first = (1..10usize).find(|&n| on(n).procs[0].lad.cpu_on);
        assert_eq!(first, Some(2), "demoted at the second hot window");
        assert_eq!(on(2).procs[0].lad.kill, 0, "not in the demotion's window");
        assert_eq!(
            kill_pick(&on(3), K_CPU, &r, &pol()),
            Some(0),
            "killed the window after"
        );
        // The I/O rule the same way, with its kill on.
        let mut ri = Rules::default();
        (ri.io_hog.kill, ri.io_hog.demote_after_s) = (true, w_s);
        ri.io_hog.kill_tier_after_s = 2 * w_s;
        let io = ri.io_hog.mb_s.saturating_mul(1 << 20) * 4 * w_s;
        let on = |n: usize| windows(&[row(10, 1)], n, 0, io, &ri, input(true));
        let first = (1..10usize).find(|&n| on(n).procs[0].lad.io_on);
        assert_eq!(first, Some(2), "io demoted at the second hot window");
        assert_eq!(on(2).procs[0].lad.kill & K_IO, 0, "io: not yet");
        assert_ne!(on(3).procs[0].lad.kill & K_IO, 0, "io: the window after");
    }

    #[test]
    fn the_cpu_ladder_spares_exempt_busy_young_and_io_doing_processes() {
        let r = Rules::default();
        let mut ok = row(13, 0);
        ok.cpu_ok = true;
        let mut young = row(14, 1);
        young.start_us = NOW_US - 60_000_000;
        // A simulator tier, a cpu_ok compiler, a young process: never demoted. Negative control: row 10.
        let t = windows(
            &[row(10, 1), row(12, 3), ok, young],
            20,
            CORE,
            0,
            &r,
            input(true),
        );
        assert!(t.procs[0].lad.cpu_on);
        assert!(t.procs.len() >= 4);
        for (k, p) in t.procs.iter().enumerate().take(4).skip(1) {
            assert!(!p.lad.cpu_on && p.lad.kill == 0, "row {k}");
        }
        // Real work: 1 MB of reads per window, or 80 % of a core, is not a stuck process.
        let t = windows(&[row(10, 1)], 20, CORE, 1 << 20, &r, input(true));
        assert!(!t.procs[0].lad.cpu_on);
        let t = windows(&[row(10, 1)], 20, CORE * 8 / 10, 0, &r, input(true));
        assert!(!t.procs[0].lad.cpu_on);
        // Mode off: nothing.
        let mut off = Rules::default();
        off.cpu_spin.mode = SpinMode::Off;
        let t = windows(&[row(10, 1)], 20, CORE, 0, &off, input(true));
        assert!(!t.procs[0].lad.cpu_on);
    }

    #[test]
    fn a_held_spinner_lifts_after_two_calm_windows_and_not_after_one() {
        let r = Rules::default();
        let pol = pol();
        let mut t = windows(&[row(10, 1)], 6, CORE, 0, &r, input(true));
        assert!(t.procs[0].lad.cpu_on);
        let calm = |t: &Table, add: u64| {
            let mut x = t.procs[0];
            x.own_cpu += add;
            let mut cur = table(&[x]);
            derive(&mut cur, t, &clock());
            step(&mut cur, t, &input(true), &r, Some(&pol), &mut |_| 0);
            cur
        };
        t = calm(&t, CORE / 20); // 5 %: calm
        assert!(t.procs[0].lad.cpu_on, "one calm window keeps it");
        t = calm(&t, CORE / 20);
        assert!(!t.procs[0].lad.cpu_on, "two lift it");
        // Negative control: held and still at 30 % (over the 25 % bar of a demoted process): stays held.
        let mut t = windows(&[row(10, 1)], 6, CORE, 0, &r, input(true));
        for _ in 0..4 {
            t = calm(&t, CORE * 3 / 10);
        }
        assert!(t.procs[0].lad.cpu_on);
        // Held, 15 % of a core and a runnable thread (the band makes light work look runnable): the hold stays, but
        // the clock to the kill does not move, so no kill even after 40 more windows.
        let busy = |t: &Table| {
            let mut x = t.procs[0];
            x.own_cpu += CORE * 15 / 100;
            let mut cur = table(&[x]);
            derive(&mut cur, t, &clock());
            step(&mut cur, t, &input(true), &r, Some(&pol), &mut |_| 1);
            cur
        };
        let mut t = windows(&[row(10, 1)], 6, CORE, 0, &r, input(true));
        let spun = t.procs[0].lad.cpu.spun_ms();
        for _ in 0..40 {
            t = busy(&t);
        }
        assert!(t.procs[0].lad.cpu_on && t.procs[0].lad.kill == 0);
        assert_eq!(t.procs[0].lad.cpu.spun_ms(), spun);
    }

    #[test]
    fn thermal_heavy_shortens_the_ladder_for_a_tier_member_only() {
        let r = Rules::default();
        let heavy = StepIn {
            thermal_heavy: true,
            ..input(true)
        };
        let t = windows(&[row(10, 1), row(11, 2), row(12, 0)], 1, CORE, 0, &r, heavy);
        assert!(
            t.procs.iter().all(|p| p.lad.cpu_on),
            "demoted after one window"
        );
        assert_eq!(t.procs[0].lad.kill, 0);
        let t = windows(&[row(10, 1), row(11, 2), row(12, 0)], 3, CORE, 0, &r, heavy);
        assert_eq!(
            kill_pick(&t, K_CPU, &r, &pol()),
            Some(0),
            "the tier member at 3 windows"
        );
        assert!(t.procs[1].lad.kill == 0 && t.procs[2].lad.kill == 0);
        // Negative control: nominal, 3 windows is nothing at all.
        let t = windows(&[row(10, 1)], 3, CORE, 0, &r, input(true));
        assert!(!t.procs[0].lad.cpu_on && t.procs[0].lad.kill == 0);
    }

    #[test]
    fn a_busy_host_shortens_the_ladder_and_an_overloaded_one_also_kills_a_tier_member_a_window_later(
    ) {
        let r = Rules::default();
        let rows = [row(10, 1), row(11, 2), row(12, 0)];
        let busy = StepIn {
            host_busy: true,
            ..input(true)
        };
        // Busy: demoted after one window, like thermal heavy, but no kill at 3 windows (the configured tier time).
        let t = windows(&rows, 1, CORE, 0, &r, busy);
        assert!(
            t.procs.iter().all(|p| p.lad.cpu_on),
            "demoted after 1 window"
        );
        let t = windows(&rows, 3, CORE, 0, &r, busy);
        assert!(t.procs.iter().all(|p| p.lad.cpu_on && p.lad.kill == 0));
        // Overloaded (busy too): demoted at 1 window, the tier member's kill wish at 2, nobody else's.
        let over = StepIn {
            host_busy: true,
            host_overloaded: true,
            ..input(true)
        };
        let t = windows(&rows, 1, CORE, 0, &r, over);
        assert!(t.procs.iter().all(|p| p.lad.cpu_on));
        assert_eq!(t.procs[0].lad.kill, 0, "not in the window of the demotion");
        let t = windows(&rows, 2, CORE, 0, &r, over);
        assert_eq!(kill_pick(&t, K_CPU, &r, &pol()), Some(0));
        assert!(t.procs[1].lad.kill == 0 && t.procs[2].lad.kill == 0);
        // Negative controls: calm host, 2 windows, nothing; a demoted-only tier is never killed on any host.
        let t = windows(&rows, 2, CORE, 0, &r, input(true));
        assert!(!t.procs[0].lad.cpu_on && t.procs.iter().all(|p| p.lad.kill == 0));
        let t = windows(&[row(11, 2)], 6, CORE, 0, &r, over);
        assert_eq!(t.procs[0].lad.kill, 0);
        // The overloaded flag alone (no busy) does not shorten the demotion.
        let only = StepIn {
            host_overloaded: true,
            ..input(true)
        };
        let t = windows(&rows, 1, CORE, 0, &r, only);
        assert!(t.procs.iter().all(|p| !p.lad.cpu_on));
    }

    #[test]
    fn the_io_rule_demotes_at_2_min_and_kills_only_a_tier_member_at_10_when_its_kill_is_on() {
        let dflt = Rules::default();
        let t = windows(&[row(10, 1)], 20, 0, (100 << 20) * 30, &dflt, input(true));
        assert!(
            t.procs[0].lad.io_on && t.procs[0].lad.kill == 0,
            "the default demotes and never kills"
        );
        let mut r = Rules::default();
        r.io_hog.kill = true;
        let mb100 = 100 << 20;
        let per_window = mb100 * 30; // 100 MB/s over a 30 s window
        let t = windows(&[row(10, 1), row(11, 0)], 3, 0, per_window, &r, input(true));
        assert!(!t.procs[0].lad.io_on, "1.5 min");
        let t = windows(&[row(10, 1), row(11, 0)], 4, 0, per_window, &r, input(true));
        assert!(t.procs[0].lad.io_on && t.procs[1].lad.io_on);
        let t = windows(
            &[row(10, 1), row(11, 0), row(12, 2)],
            20,
            0,
            per_window,
            &r,
            input(true),
        );
        assert_eq!(kill_pick(&t, K_IO, &r, &pol()), Some(0));
        assert!(
            t.procs[1].lad.kill == 0 && t.procs[2].lad.kill == 0,
            "unclassified and demote-only: demoted only"
        );
        // Exempt: io_ok, cpu_ok (a compiler), the simulator tier. Negative control: 50 MB/s is under the line.
        let mut io_ok = row(13, 0);
        io_ok.io_ok = true;
        let mut cc = row(14, 0);
        cc.cpu_ok = true;
        let t = windows(&[io_ok, cc, row(15, 3)], 20, 0, per_window, &r, input(true));
        assert!(t.procs.iter().all(|p| !p.lad.io_on));
        let t = windows(&[row(10, 1)], 20, 0, per_window / 2, &r, input(true));
        assert!(!t.procs[0].lad.io_on);
    }

    #[test]
    fn disk_fill_demotes_below_25_gb_and_kills_the_biggest_writer_below_10_gb() {
        let r = Rules::default();
        let fill = |free: u64, rows: &[Proc], n: usize| {
            let w = StepIn {
                free_mb: free,
                ..input(true)
            };
            let pol = pol();
            let mut prev = table(rows);
            derive(&mut prev, &Table::new(), &clock());
            step(&mut prev, &Table::new(), &w, &r, Some(&pol), &mut |_| 0);
            for k in 1..=n as u64 {
                let next: Vec<Proc> = rows
                    .iter()
                    .map(|x| {
                        let mut y = *x;
                        y.written = (30 << 20) * 30 * k * (x.pid as u64 % 3 + 1); // 30, 60 or 90 MB/s
                        y
                    })
                    .collect();
                let mut cur = table(&next);
                derive(&mut cur, &prev, &clock());
                step(&mut cur, &prev, &w, &r, Some(&pol), &mut |_| 0);
                prev = cur;
            }
            prev
        };
        // 30 MB/s for 2 windows = 1.8 GB written: demoted at 20 GB free; at 30 GB free nothing.
        let t = fill(20_000, &[row(12, 0)], 2);
        assert!(t.procs[0].lad.fill_on && t.procs[0].lad.kill == 0);
        let t = fill(30_000, &[row(12, 0)], 2);
        assert!(!t.procs[0].lad.fill_on);
        // At 8 GB free: the biggest writer (pid 14: 90 MB/s) is the victim; a session tier is demoted only.
        let t = fill(8_000, &[row(12, 0), row(14, 0), row(17, 2)], 2);
        assert_eq!(kill_pick(&t, K_FILL, &r, &pol()), Some(1));
        assert!(t.procs[2].lad.fill_on && t.procs[2].lad.kill == 0);
        // The simulator tier is NOT exempt from disk fill; io_ok is.
        let mut io_ok = row(15, 0);
        io_ok.io_ok = true;
        let t = fill(8_000, &[row(18, 3), io_ok], 2);
        assert!(t.procs[0].lad.fill_on && !t.procs[1].lad.fill_on);
    }

    #[test]
    fn a_disk_fill_hold_lifts_after_two_calm_windows_while_free_stays_low() {
        let r = Rules::default();
        let w = StepIn {
            free_mb: 20_000,
            ..input(true)
        };
        let pol = pol();
        let mut prev = table(&[row(12, 0)]);
        derive(&mut prev, &Table::new(), &clock());
        step(&mut prev, &Table::new(), &w, &r, Some(&pol), &mut |_| 0);
        // 60 MB/s for 2 windows (1.8 GB each: held at once), then no writes: held after 1 calm window, lifted after 2.
        let mut held = Vec::new();
        for k in 1..=5u64 {
            let mut y = row(12, 0);
            y.written = (60 << 20) * 30 * k.min(2);
            let mut cur = table(&[y]);
            derive(&mut cur, &prev, &clock());
            step(&mut cur, &prev, &w, &r, Some(&pol), &mut |_| 0);
            held.push(cur.procs[0].lad.fill_on);
            prev = cur;
        }
        assert_eq!(held, [true, true, true, false, false]);
    }

    #[test]
    fn without_a_policy_every_hold_clears() {
        let r = Rules::default();
        let t = windows(&[row(10, 1)], 20, CORE, 0, &r, input(true));
        assert!(t.procs[0].lad.cpu_on);
        let mut cur = table(&[t.procs[0]]);
        derive(&mut cur, &t, &clock());
        step(&mut cur, &t, &input(false), &r, None, &mut |_| 0);
        assert_eq!((cur.procs[0].lad.desired(), cur.procs[0].lad.kill), (0, 0));
    }

    // ── the swarm rule ──

    fn swarm_rows(ncpu_used: u64, k: u64) -> Vec<Proc> {
        // Unit A: 20 -> 21, 22 (a tree); unit B: 30 alone; C: 40 (a cpu_ok build tree 40 -> 41).
        let mut v = vec![
            row(20, 0),
            p(21, 20, 1),
            p(22, 20, 1),
            row(30, 0),
            row(40, 0),
            p(41, 40, 1),
        ];
        v[5].cpu_ok = true;
        for x in &mut v {
            x.start_us = NOW_US - 3_600_000_000;
            let share = match x.pid {
                20..=22 => ncpu_used, // each a core: unit A holds 3
                40 | 41 => ncpu_used,
                _ => 0,
            };
            x.cpu = share * CORE * k;
        }
        v
    }

    #[test]
    fn the_swarm_rule_demotes_the_busiest_unit_after_3_min_of_a_loaded_busy_host_and_never_kills() {
        let r = Rules::default();
        let pol = pol();
        let mut sw = Swarm::default();
        let mut prev = Table::new();
        for k in 0..8u64 {
            let mut t = table(&swarm_rows(1, k));
            derive(&mut t, &prev, &clock());
            step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
            let w = SwarmIn {
                window_ms: W,
                hz: HZ,
                ncpu: 8,
                load1: 30.0,
                all_cpu: Some(k * 8 * CORE * 95 / 100),
            };
            sw.step(&mut t, &w, &r, Some(&pol));
            prev = t;
        }
        // Unit A (3 cores) is held, not the cpu_ok build unit; its members are marked; nothing is a kill.
        assert_eq!(sw.n, 1);
        assert_eq!(sw.held()[0].pid, 20);
        let on: Vec<i32> = prev
            .procs
            .iter()
            .filter(|p| p.lad.swarm_on)
            .map(|p| p.pid)
            .collect();
        assert_eq!(on, [20, 21, 22]);
        assert!(prev.procs.iter().all(|p| p.lad.kill == 0));
        // Calm load for 2 windows: released.
        for k in 8..10u64 {
            let mut t = table(&swarm_rows(1, k));
            derive(&mut t, &prev, &clock());
            step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
            let w = SwarmIn {
                window_ms: W,
                hz: HZ,
                ncpu: 8,
                load1: 1.0,
                all_cpu: Some(k * 8 * CORE * 95 / 100),
            };
            sw.step(&mut t, &w, &r, Some(&pol));
            prev = t;
        }
        assert_eq!(sw.n, 0);
        assert!(prev.procs.iter().all(|p| !p.lad.swarm_on));
        // Negative controls: a loaded host that is not busy (load is I/O wait), or busy below the load line.
        for (load, busy) in [(30.0, 40u64), (10.0, 95)] {
            let mut sw = Swarm::default();
            let mut prev = Table::new();
            for k in 0..8u64 {
                let mut t = table(&swarm_rows(1, k));
                derive(&mut t, &prev, &clock());
                step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
                let w = SwarmIn {
                    window_ms: W,
                    hz: HZ,
                    ncpu: 8,
                    load1: load,
                    all_cpu: Some(k * 8 * CORE * busy / 100),
                };
                sw.step(&mut t, &w, &r, Some(&pol));
                prev = t;
            }
            assert_eq!(sw.n, 0, "load {load} busy {busy}");
        }
    }

    #[test]
    fn a_unit_counts_its_reaped_children() {
        // The root alone in the table; its reaped children's CPU arrives in its own cpu (ri_child_*): 3 cores.
        let r = Rules::default();
        let pol = pol();
        let mut sw = Swarm::default();
        let mut prev = Table::new();
        for k in 0..2u64 {
            let mut x = row(50, 0);
            x.cpu = 3 * CORE * k;
            x.own_cpu = 0;
            let mut t = table(&[x]);
            derive(&mut t, &prev, &clock());
            step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
            let w = SwarmIn {
                window_ms: W,
                hz: HZ,
                ncpu: 8,
                load1: 1.0,
                all_cpu: None,
            };
            sw.step(&mut t, &w, &r, Some(&pol));
            prev = t;
        }
        assert_eq!(prev.procs[0].lad.unit_milli, 3000);
        assert_eq!(
            prev.procs[0].spin_milli, 0,
            "its own CPU is 0: the per-process rule cannot see it"
        );
    }

    /// An agent (101, a `boundary` tier member) runs `/bin/zsh -c <cmd>` (102, a plain shell) whose three children
    /// (103-105) take a core each. Run the swarm rule for 8 windows on a loaded, busy host.
    fn agent_swarm(boundary: bool, shell: bool) -> (Swarm, Table) {
        let r = Rules::default();
        let pol = hints::parse(
            &format!(
                r#"{{"v":1,"tiers":[{{"name":"agent","rank":1,"level":"critical","match":{{"basename":"agent"}},
                  "unit":"process","cpu":"demote-only","boundary":{boundary}}}]}}"#
            ),
            501,
        )
        .unwrap();
        let mut sw = Swarm::default();
        let mut prev = Table::new();
        for k in 0..8u64 {
            let mut rows = vec![
                row(101, 1),
                p(102, 101, 1),
                p(103, 102, 1),
                p(104, 102, 1),
                p(105, 102, 1),
            ];
            rows[0].boundary = boundary;
            // The shell: protected (the `/bin/` prefix), and by nothing else only when `shell`; in the agent's group,
            // like a `zsh -c` the agent runs.
            (rows[1].protected, rows[1].shell, rows[1].pgid) = (true, shell, 101);
            for x in &mut rows {
                x.start_us = NOW_US - 3_600_000_000;
                x.cpu = if x.pid >= 103 { CORE * k } else { 0 };
            }
            let mut t = table(&rows);
            derive(&mut t, &prev, &clock());
            step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
            let w = SwarmIn {
                window_ms: W,
                hz: HZ,
                ncpu: 8,
                load1: 30.0,
                all_cpu: Some(k * 8 * CORE * 95 / 100),
            };
            sw.step(&mut t, &w, &r, Some(&pol));
            prev = t;
        }
        (sw, prev)
    }

    #[test]
    fn a_swarm_unit_passes_through_a_plain_shell_and_stops_below_the_agent() {
        let (sw, t) = agent_swarm(true, true);
        let held = |sw: &Swarm| sw.held().iter().map(|u| u.pid).collect::<Vec<_>>();
        let on: Vec<i32> = t
            .procs
            .iter()
            .filter(|p| p.lad.swarm_on)
            .map(|p| p.pid)
            .collect();
        assert_eq!(held(&sw), [102], "the shell is the root");
        assert_eq!(
            on,
            [102, 103, 104, 105],
            "the shell is a member; the agent is not"
        );
        assert_eq!(
            t.procs[1].lad.unit_milli, 3000,
            "its children's CPU counts in its unit"
        );
        assert!(t.procs.iter().all(|p| p.lad.kill == 0));
        // The kill walls are unchanged: the shell's tree for memory and kill sets is still its own.
        assert_eq!(t.procs[0].tree_cpu, 0);
        // Without the boundary the agent joins the unit and is its root.
        let (sw, _) = agent_swarm(false, true);
        assert_eq!(held(&sw), [101]);
        // Negative control: a shell protected by something else (a protect entry) is a wall again. Each child is a
        // unit of one core, under the 2-core line: nothing is held.
        let (sw, t) = agent_swarm(true, false);
        assert_eq!(sw.n, 0);
        assert!(t.procs.iter().all(|p| !p.lad.swarm_on));
    }

    #[test]
    fn a_shell_is_demoted_as_a_swarm_member_only_and_lifted_with_its_unit() {
        let mut sh = p(102, 1, 1);
        (sh.protected, sh.shell, sh.lad.swarm_on) = (true, true, true);
        // A shell some other rule wants (it never gets one: `step` clears it, but the edge must refuse it too).
        let mut sh_cpu = p(106, 1, 1);
        (sh_cpu.protected, sh_cpu.shell, sh_cpu.lad.cpu_on) = (true, true, true);
        // A protected row that is not a plain shell (tmux under a protect entry), marked: never touched.
        let mut wall = p(107, 1, 1);
        (wall.protected, wall.lad.swarm_on) = (true, true);
        let mut t = table(&[sh, sh_cpu, wall]);
        let mut os = fake_for(&t);
        os.shells.extend([102, 106]);
        os.protected.push(107);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(os.calls, [(102, true)]);
        assert_eq!((led.len(), led.entries()[0].kinds), (1, K_SWARM));
        // The unit is let go: the shell is lifted like any member.
        t.procs[0].lad.swarm_on = false;
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(os.calls, [(102, true), (102, false)]);
        assert!(led.is_empty());
    }

    // ── the ledger ──

    #[derive(Default)]
    struct Fake {
        bg: HashMap<i32, bool>,
        ids: HashMap<i32, (u64, u32)>,
        calls: Vec<(i32, bool)>,
        protected: Vec<i32>,
        /// Plain `/bin/` shells: protected, but not "but shell".
        shells: Vec<i32>,
        /// `set_bg(_, true)` fails with this errno.
        fail_on: Option<i32>,
        /// `set_bg(_, false)` fails with this errno.
        fail_off: Option<i32>,
        /// Guest VMs whose path is the exact guest path: `now_protected_but_guest` says no for these only.
        guest_ok: Vec<i32>,
    }

    impl Prio for Fake {
        fn identity(&self, pid: i32) -> Option<(u64, u32)> {
            self.ids.get(&pid).copied()
        }
        fn is_bg(&mut self, pid: i32) -> Option<bool> {
            self.bg.get(&pid).copied()
        }
        fn set_bg(&mut self, pid: i32, on: bool) -> Result<(), i32> {
            self.calls.push((pid, on));
            if let Some(e) = self.fail_on.filter(|_| on) {
                return Err(e);
            }
            if let Some(e) = self.fail_off.filter(|_| !on) {
                return Err(e);
            }
            self.bg.insert(pid, on);
            Ok(())
        }
        fn now_protected(&mut self, pid: i32, _uid: u32) -> bool {
            self.protected.contains(&pid) || self.shells.contains(&pid)
        }
        fn now_protected_but_shell(&mut self, pid: i32, _uid: u32) -> bool {
            self.protected.contains(&pid)
        }
        fn now_protected_but_guest(&mut self, pid: i32, _uid: u32) -> bool {
            !self.guest_ok.contains(&pid)
        }
    }

    fn fake_for(t: &Table) -> Fake {
        let mut f = Fake::default();
        for x in &t.procs {
            f.ids.insert(x.pid, (x.start_us, x.uid));
            f.bg.insert(x.pid, false);
        }
        f
    }

    fn held_row(pid: i32, ppid: i32) -> Proc {
        let mut r = p(pid, ppid, 1);
        r.lad.cpu_on = true;
        r
    }

    /// A guest VM row: not in scope of any uid, protected by its OS path, held by the guest rule.
    fn guest_vm(pid: i32, on: bool) -> Proc {
        let mut r = p(pid, 1, 4 << 30);
        (r.scoped, r.protected, r.guest) = (false, true, true);
        r.lad.guest_on = on;
        r
    }

    #[test]
    fn a_guest_is_demoted_through_the_ledger_only_in_armed_mode_and_only_for_the_exact_path() {
        let mut os = fake_for(&table(&[guest_vm(900, true)]));
        os.guest_ok.push(900);
        let mut acts = Vec::new();
        let mut led = Ledger::default();
        // Dry run: a would-demote with the guest rule's kind, no call, nothing recorded.
        let mut t = table(&[guest_vm(900, true)]);
        led.reconcile(&mut t, Mode::DryRun, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert!(os.calls.is_empty() && led.is_empty());
        assert!(matches!(
            acts.as_slice(),
            [Act::WouldDemote { kinds: K_GUEST, .. }]
        ));
        // Armed: moved into the band, recorded with the guest kind.
        acts.clear();
        let mut t = table(&[guest_vm(900, true)]);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert_eq!(os.calls, vec![(900, true)]);
        assert_eq!(led.entries().len(), 1);
        assert_eq!(led.entries()[0].kinds, K_GUEST);
        assert!(matches!(
            acts.as_slice(),
            [Act::Demote { kinds: K_GUEST, .. }]
        ));
        // The rule lets go: lifted by the ledger like any hold.
        acts.clear();
        let mut t = table(&[guest_vm(900, false)]);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert_eq!(os.calls, vec![(900, true), (900, false)]);
        assert!(led.is_empty());
        assert!(matches!(acts.as_slice(), [Act::Lift { .. }]));
        // Negative controls: a guest row whose path is not the exact path now (the fake says protected) is refused
        // with no call; and a protected row that is NOT a guest is never demoted for the guest kind.
        let mut os = fake_for(&table(&[guest_vm(900, true)]));
        let mut led = Ledger::default();
        acts.clear();
        let mut t = table(&[guest_vm(900, true)]);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert!(os.calls.is_empty() && led.is_empty());
        assert!(matches!(acts.as_slice(), [Act::Skip { .. }]));
        let mut not_guest = guest_vm(901, true);
        not_guest.guest = false;
        os.guest_ok.push(901);
        os.ids.insert(901, (not_guest.start_us, not_guest.uid));
        os.bg.insert(901, false);
        let mut t = table(&[not_guest]);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert!(os.calls.is_empty() && led.is_empty());
    }

    #[test]
    fn the_guest_kind_has_a_name_and_the_saved_ledger_keeps_it() {
        assert_eq!(kind_name(K_GUEST), "guest-overload");
        assert_eq!(first_kind(K_GUEST), K_GUEST);
        let mut b: Buf<64> = Buf::default();
        write_kinds(&mut b, K_GUEST | K_SWARM);
        assert_eq!(b.as_str(), "cpu-swarm,guest-overload");
        let e = Entry {
            pid: 900,
            start_us: 5,
            uid: 501,
            kinds: K_GUEST,
            at_us: 7,
            pgid: 900,
            ..Entry::default()
        };
        let mut led = Ledger::default();
        led.push(e);
        let mut out: Buf<{ LEDGER_BYTES }> = Buf::default();
        led.write_json(&mut out);
        assert_eq!(parse_saved(out.as_str()), vec![e]);
    }

    #[test]
    fn the_ledger_records_only_what_was_not_in_the_background_and_dry_run_never_applies() {
        let mut t = table(&[held_row(10, 1), held_row(11, 1), held_row(12, 1)]);
        let mut os = fake_for(&t);
        os.bg.insert(11, true); // App Nap, or its owner tool, put it there
        os.protected.push(12);
        let mut led = Ledger::default();
        let mut acts = Vec::new();
        // Dry run: one would-demote per process, no call at all, nothing recorded; not again next window.
        led.reconcile(&mut t, Mode::DryRun, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        led.reconcile(&mut t, Mode::DryRun, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert!(os.calls.is_empty() && led.is_empty());
        assert_eq!(
            acts.iter()
                .filter(|a| matches!(a, Act::WouldDemote { .. }))
                .count(),
            3
        );
        // Armed: 10 is demoted and recorded; 11 was in the background already (not recorded, never lifted); 12 is
        // protected now (never touched).
        acts.clear();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert_eq!(os.calls, [(10, true)]);
        assert_eq!(led.entries().len(), 1);
        assert_eq!((led.entries()[0].pid, led.entries()[0].kinds), (10, K_CPU));
        // 11 is checked again each window (it may leave App Nap), with one skip line in all; 12 is not tried again.
        assert!(!t.procs[1].lad.hands_off && t.procs[2].lad.hands_off);
        let skips = |acts: &[Act]| {
            acts.iter()
                .filter(|a| matches!(a, Act::Skip { .. }))
                .count()
        };
        assert_eq!(skips(&acts), 2);
        acts.clear();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert_eq!((skips(&acts), os.calls.len(), led.len()), (0, 1, 1));
        // The condition clears for all: only the ledger's entry is lifted; 11 stays in the background.
        for x in &mut t.procs {
            x.lad.cpu_on = false;
        }
        acts.clear();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert_eq!(os.calls, [(10, true), (10, false)]);
        assert!(os.bg[&11], "someone else's background stays");
        assert!(
            led.is_empty()
                && matches!(
                    acts[0],
                    Act::Lift {
                        why: LiftWhy::Clear,
                        ..
                    }
                )
        );
        // The old reaper acting: no new demotion.
        t.procs[0].lad.cpu_on = true;
        led.reconcile(&mut t, Mode::Armed, false, NOW_US, &mut os, &mut |_, _| {});
        assert!(led.is_empty() && os.calls.len() == 2);
    }

    #[test]
    fn a_disarm_lifts_every_entry_and_a_gone_process_is_dropped_without_a_call() {
        let mut t = table(&[held_row(10, 1), held_row(11, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(led.len(), 2);
        // 11 exits.
        os.ids.remove(&11);
        let mut t2 = table(&[t.procs[0]]);
        led.reconcile(&mut t2, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(led.len(), 1);
        assert!(!os.calls.contains(&(11, false)), "no call on a gone pid");
        // Dry run (a disarm): still wanted, but lifted.
        let mut acts = Vec::new();
        led.reconcile(&mut t2, Mode::DryRun, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert!(led.is_empty() && os.calls.contains(&(10, false)));
        assert!(matches!(
            acts[0],
            Act::Lift {
                why: LiftWhy::DryRun,
                ..
            }
        ));
    }

    #[test]
    fn a_lift_takes_the_children_born_into_the_background_after_the_demotion_and_nothing_else() {
        // 10 demoted at NOW. 11: its child born after (in the background: inherited). 12: born before, in the
        // background (its own: App Nap). 13: born after, not in the background. 14: a grandchild through 11.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let kid = |pid: i32, ppid: i32, start: u64| {
            let mut r = p(pid, ppid, 1);
            r.start_us = start;
            r
        };
        let rows = [
            t.procs[0],
            kid(11, 10, NOW_US + 5_000_000),
            kid(12, 10, NOW_US - 60_000_000),
            kid(13, 10, NOW_US + 5_000_000),
            kid(14, 11, NOW_US + 6_000_000),
        ];
        let mut t = table(&rows);
        for x in &rows {
            os.ids.insert(x.pid, (x.start_us, x.uid));
        }
        os.bg
            .extend([(11, true), (12, true), (13, false), (14, true)]);
        t.procs[0].lad.cpu_on = false;
        let mut kids = 0;
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            if let Act::Lift { kids: k, .. } = a {
                kids = k;
            }
        });
        assert_eq!(kids, 2);
        assert_eq!((os.bg[&11], os.bg[&14], os.bg[&10]), (false, false, false));
        assert!(os.bg[&12], "born before the demotion: not ours");
        assert!(
            !os.calls.contains(&(13, false)),
            "not in the background: no call"
        );
    }

    #[test]
    fn a_child_born_into_the_band_under_a_demoted_parent_is_recorded_and_outlives_its_parents_lift()
    {
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        // A make -j worker forks under it (in the band, inherited) and is itself held by the swarm rule.
        let mut child = p(11, 10, 1);
        child.start_us = NOW_US + 1_000_000;
        child.lad.swarm_on = true;
        let mut t = table(&[t.procs[0], child]);
        os.ids.insert(11, (child.start_us, 501));
        os.bg.insert(11, true);
        let mut acts = Vec::new();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, a| {
            acts.push(a)
        });
        assert!(matches!(
            acts[..],
            [Act::Adopt {
                row: 1,
                kinds: K_SWARM,
                ..
            }]
        ));
        assert!(!t.procs[1].lad.hands_off && led.len() == 2);
        assert_eq!(os.calls, [(10, true)], "no call for the child");
        // The parent's rule lets go: the parent is lifted, the child (its own rule still holds) stays.
        t.procs[0].lad.cpu_on = false;
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(os.calls, [(10, true), (10, false)]);
        assert!(os.bg[&11] && led.entries()[0].pid == 11);
        // Negative control: a child born BEFORE the demotion, in the band on its own, is not recorded.
        let mut parent = held_row(20, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut old = p(21, 20, 1);
        old.start_us = NOW_US - 5_000_000;
        old.lad.swarm_on = true;
        let mut t = table(&[parent, old]);
        let mut os = fake_for(&t);
        os.bg.insert(21, true);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!((led.len(), led.entries()[0].pid), (1, 20));
    }

    #[test]
    fn an_orphan_born_into_the_background_is_lifted_when_its_parent_dies() {
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut child = p(11, 10, 1);
        child.start_us = NOW_US + 1_000_000;
        let mut old = child;
        old.start_us = NOW_US - 100_000_000; // a child from before the demotion
        old.pid = 12;
        let prev = table(&[t.procs[0], child, old]);
        // 10 exits; 11 and 12 are re-parented to launchd. 11 is in the background (inherited), 12 too (its own).
        let (mut c2, mut o2) = (child, old);
        (c2.ppid, o2.ppid) = (1, 1);
        let mut cur = table(&[c2, o2]);
        os.ids
            .extend([(11, (c2.start_us, 501)), (12, (o2.start_us, 501))]);
        os.bg.extend([(11, true), (12, true)]);
        let mut n = 0;
        led.lift_orphans(&mut cur, &prev, NOW_US, &mut os, &mut |_, a| {
            if matches!(a, Act::Orphan { .. }) {
                n += 1;
            }
        });
        assert_eq!(n, 1);
        assert!(!os.bg[&11] && os.bg[&12]);
    }

    #[test]
    fn orphans_past_the_action_cap_or_unreadable_are_carried_and_lifted_later() {
        // Review round 4, Astra #12. 10 demoted; 70 workers born under it afterwards (in the band, inherited), one more
        // whose band cannot be read this poll, and one from before the demotion (in the band on its own).
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let kid = |pid: i32, start_us: u64| {
            let mut c = p(pid, 10, 1);
            c.start_us = start_us;
            c
        };
        let mut kids: Vec<Proc> = (100..170).map(|pid| kid(pid, NOW_US + 1_000_000)).collect();
        kids.push(kid(200, NOW_US + 1_000_000));
        kids.push(kid(300, NOW_US - 100_000_000));
        let mut before = vec![t.procs[0]];
        before.extend(&kids);
        let prev = table(&before);
        // 10 exits; every worker is re-parented to launchd.
        os.ids.remove(&10);
        let orphans: Vec<Proc> = kids
            .iter()
            .map(|c| {
                let mut o = *c;
                o.ppid = 1;
                o
            })
            .collect();
        for o in &orphans {
            os.ids.insert(o.pid, (o.start_us, 501));
            if o.pid != 200 {
                os.bg.insert(o.pid, true);
            }
        }
        let poll = |led: &mut Ledger, os: &mut Fake, prev: &Table, window: bool| {
            let mut cur = table(&orphans);
            led.poll(
                &mut cur,
                prev,
                window,
                Mode::Armed,
                true,
                NOW_US,
                os,
                &mut |_| true,
                &mut |_, _| {},
            );
            cur
        };
        let cur = poll(&mut led, &mut os, &prev, false);
        let in_band = |os: &Fake| (100..170).filter(|pid| os.bg[pid]).count();
        assert_eq!(in_band(&os), 70 - MAX_ACTIONS, "at most 64 calls a poll");
        assert!(
            (100..170).all(|pid| os.calls.iter().filter(|c| c.0 == pid).count() <= 1),
            "no worker is called twice"
        );
        // The unreadable one becomes readable. On the next polls every worker was orphaned already in the previous
        // table: the ones past the cap must still be lifted (the window's reconcile).
        os.bg.insert(200, true);
        let cur = poll(&mut led, &mut os, &cur, false);
        let _ = poll(&mut led, &mut os, &cur, true);
        assert_eq!(in_band(&os), 0, "workers past the cap kept their demotion");
        assert!(!os.bg[&200], "the unreadable one kept its demotion");
        assert!(led.is_empty(), "{:?}", led.entries());
        // Negative control: the worker from before the demotion is never touched.
        assert!(os.bg[&300] && !os.calls.contains(&(300, false)));
    }

    #[test]
    fn an_orphan_is_lifted_on_a_window_poll_and_a_failed_orphan_lift_is_retried() {
        // Review round 3, Astra #4. 10 demoted; 11 born under it afterwards (in the band, inherited).
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut child = p(11, 10, 1);
        child.start_us = NOW_US + 1_000_000;
        let prev = table(&[t.procs[0], child]);
        // 10 exits on a window poll; 11 is re-parented to launchd.
        os.ids.remove(&10);
        os.ids.insert(11, (child.start_us, 501));
        os.bg.insert(11, true);
        let mut orphan = child;
        orphan.ppid = 1;
        let poll =
            |led: &mut Ledger, os: &mut Fake, cur: &mut Table, prev: &Table, window: bool| {
                let mut acts = Vec::new();
                led.poll(
                    cur,
                    prev,
                    window,
                    Mode::Armed,
                    true,
                    NOW_US,
                    os,
                    &mut |_| true,
                    &mut |_, a| acts.push(a),
                );
                acts
            };
        let mut cur = table(&[orphan]);
        let acts = poll(&mut led, &mut os, &mut cur, &prev, true);
        assert!(
            acts.iter().any(|a| matches!(a, Act::Orphan { .. })),
            "lifted although the parent's entry went in the same poll: {acts:?}"
        );
        assert!(!os.bg[&11] && led.is_empty());
        // A failed orphan lift (EPERM) keeps a retry: an entry marked lift_pending, tried again until it works.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        os.ids.remove(&10);
        os.ids.insert(11, (child.start_us, 501));
        os.bg.insert(11, true);
        os.fail_off = Some(1);
        let mut cur = table(&[orphan]);
        poll(&mut led, &mut os, &mut cur, &prev, true);
        assert!(os.bg[&11]);
        assert_eq!((led.len(), led.lift_pending()), (1, 1), "kept for a retry");
        // The next window: the orphan was orphaned already in the previous table. Still failing: still kept.
        let prev2 = table(&cur.procs);
        let mut cur = table(&[orphan]);
        poll(&mut led, &mut os, &mut cur, &prev2, true);
        assert_eq!(led.lift_pending(), 1);
        // The call works again: lifted, and the entry goes.
        os.fail_off = None;
        let mut cur = table(&[orphan]);
        poll(&mut led, &mut os, &mut cur, &prev2, true);
        assert!(!os.bg[&11] && led.is_empty());
        // Negative control: an orphan from before the demotion (in the band on its own) is never touched.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut old = child;
        old.start_us = NOW_US - 100_000_000;
        let prev = table(&[t.procs[0], old]);
        os.ids.remove(&10);
        os.ids.insert(11, (old.start_us, 501));
        os.bg.insert(11, true);
        old.ppid = 1;
        let mut cur = table(&[old]);
        poll(&mut led, &mut os, &mut cur, &prev, true);
        assert!(os.bg[&11] && !os.calls.contains(&(11, false)) && led.is_empty());
    }

    #[test]
    fn a_failed_orphan_lift_with_a_full_ledger_does_not_say_it_was_kept() {
        // 10 is demoted and dies, 11 was born into the band under it, and the other entries fill the ledger.
        let mut prev = table(&[p(10, 1, 1), p(11, 10, 1)]);
        prev.procs[1].start_us = NOW_US;
        let mut os = fake_for(&prev);
        let mut led = Ledger::default();
        led.push(Entry {
            pid: 10,
            start_us: prev.procs[0].start_us,
            uid: 501,
            kinds: K_CPU,
            at_us: NOW_US,
            ..Entry::default()
        });
        for pid in 0..MAX_LEDGER as i32 - 1 {
            led.push(Entry {
                pid: 1000 + pid,
                ..Entry::default()
            });
        }
        let mut orphan = prev.procs[1];
        orphan.ppid = 1;
        os.bg.insert(11, true);
        os.fail_off = Some(1);
        let mut acts = Vec::new();
        let mut cur = table(&[orphan]);
        led.lift_orphans(&mut cur, &prev, NOW_US, &mut os, &mut |_, a| acts.push(a));
        assert!(
            matches!(
                acts[..],
                [Act::Orphan {
                    errno: Some(1),
                    kept: false,
                    ..
                }]
            ),
            "{acts:?}"
        );
        assert_eq!(led.find(11, NOW_US), None);
    }

    #[test]
    fn restore_lifts_only_saved_entries_with_the_same_start_and_the_file_round_trips() {
        let mut t = table(&[p(10, 1, 1), p(11, 1, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        for x in &mut t.procs {
            x.lad.cpu_on = true;
        }
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut b: Buf<LEDGER_BYTES> = Buf::default();
        led.write_json(&mut b);
        let mut saved = parse_saved(b.as_str());
        assert_eq!(saved.len(), 2);
        assert_eq!(saved, led.entries().to_vec());
        // After a restart: 11's pid was reused (another start time); a third saved entry is gone.
        saved.push(Entry {
            pid: 99,
            start_us: 5,
            uid: 501,
            kinds: K_IO,
            at_us: 1,
            pgid: 99,
            hold: Hold::InBand,
        });
        os.ids.insert(11, (12345, 501));
        os.calls.clear();
        let mut fresh = Ledger::default();
        let mut lifted = Vec::new();
        let (n, gone) = restore(&mut fresh, &saved, &mut t, NOW_US, &mut os, &mut |_, a| {
            lifted.push(a)
        });
        assert_eq!((n, gone), (3, 2));
        assert_eq!(os.calls, [(10, false)], "only the same process");
        assert!(
            fresh.is_empty()
                && matches!(
                    lifted[0],
                    Act::Lift {
                        why: LiftWhy::Restore,
                        ..
                    }
                )
        );
        // A malformed file restores nothing; an entry for uid 0 or pid 1 is dropped.
        assert!(parse_saved("not json").is_empty());
        assert!(parse_saved(r#"{"v":1,"demoted":[[1,5,501,1,1,1],[7,5,0,1,1,7]]}"#).is_empty());
    }

    #[test]
    fn restore_lifts_the_orphans_a_demoted_process_left_while_the_lifeboat_was_stopped() {
        const BOOT: u64 = NOW_US - 1_000_000_000;
        let at = |s: u64| BOOT + s * 1_000_000;
        let row = |pid, ppid, pgid, start_us| Proc {
            pgid,
            start_us,
            ..p(pid, ppid, 1)
        };
        let mut launchd = row(1, 0, 1, BOOT);
        launchd.uid = 0;
        // 10 was demoted at 100 s and exited. Of its group: its child 11, and 11's child 12.
        let orphan = row(11, 1, 10, at(200));
        let worker = row(12, 11, 10, at(300));
        let others = [
            row(13, 1, 13, at(200)), // another group
            row(14, 1, 10, at(50)),  // started before the demotion
            // Pid 20 exited too, and a later process leads a new group under the same pid: 21 is not 20's child.
            row(20, 1, 20, at(400)),
            row(21, 1, 20, at(500)),
            // Group 30 is of an earlier boot.
            row(31, 1, 30, at(200)),
            // 40 was demoted at 100 s and still lives. Its child exited, so 41, the child of that one, is an orphan.
            row(40, 1, 40, at(95)),
            row(41, 1, 40, at(300)),
        ];
        let entry = |pid, at_us| Entry {
            pid,
            start_us: at_us - 5_000_000,
            uid: 501,
            kinds: K_CPU,
            at_us,
            pgid: pid,
            hold: Hold::InBand,
        };
        let saved = [
            entry(10, at(100)),
            entry(20, at(100)),
            entry(30, BOOT - 50_000_000),
            entry(40, at(100)),
        ];
        let mut rows = vec![launchd, orphan, worker];
        rows.extend(others);
        let start = |fail_off| {
            let mut t = table(&rows);
            let mut os = fake_for(&t);
            os.bg.values_mut().for_each(|b| *b = true);
            os.fail_off = fail_off;
            let mut led = Ledger::default();
            let mut acts = Vec::new();
            let n = restore(&mut led, &saved, &mut t, NOW_US, &mut os, &mut |_, a| {
                acts.push(a)
            });
            assert_eq!(n, (4, 3));
            (led, t, os, acts)
        };
        let (led, _, mut os, acts) = start(None);
        os.calls.sort_unstable();
        assert_eq!(
            os.calls,
            [(11, false), (12, false), (40, false), (41, false)]
        );
        assert!(led.is_empty());
        assert!(
            matches!(
                acts[..],
                [
                    Act::Lift { e, errno: None, .. },
                    Act::Orphan { row: 1, under: gone, errno: None, .. },
                    Act::Orphan { under: alive, errno: None, .. },
                ] if (e.pid, gone.pid, alive.pid) == (40, 10, 40)
            ),
            "{acts:?}"
        );
        // A lift that fails is kept, and the next window tries it again.
        let (mut led, mut t, mut os, _) = start(Some(1));
        assert_eq!((led.len(), led.lift_pending()), (3, 3));
        os.fail_off = None;
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert!(led.is_empty() && [11, 12, 40, 41].iter().all(|pid| !os.bg[pid]));
    }

    // ── 2026-12-14 review ──

    #[test]
    fn a_cpu_or_io_kill_needs_a_demotion_the_ledger_confirms_not_only_the_rules_wish() {
        // setpriority fails (EPERM): the rule holds the process (cpu_on) but it never ran in the band, so after 20
        // windows (10 min, past the kill-tier time) it is still not a kill victim, and the call is not retried.
        let r = Rules::default();
        let mut bad = fake_for(&table(&[row(10, 1)]));
        bad.fail_on = Some(1);
        let t = windows_on(
            &[row(10, 1)],
            20,
            CORE,
            0,
            &r,
            input(true),
            &mut bad,
            Mode::Armed,
        );
        assert!(t.procs[0].lad.cpu_on && !t.procs[0].lad.banded);
        assert_eq!(
            (t.procs[0].lad.kill, kill_pick(&t, K_CPU, &r, &pol())),
            (0, None)
        );
        assert_eq!(bad.calls, [(10, true)], "refused once, hands off after");
        // The I/O rule the same way, with its kill on.
        let mut ri = Rules::default();
        ri.io_hog.kill = true;
        let io = (100 << 20) * 30;
        let mut bad = fake_for(&table(&[row(10, 1)]));
        bad.fail_on = Some(1);
        let t = windows_on(
            &[row(10, 1)],
            20,
            0,
            io,
            &ri,
            input(true),
            &mut bad,
            Mode::Armed,
        );
        assert!(t.procs[0].lad.io_on && t.procs[0].lad.kill == 0);
        // Negative control: the call works, the ledger records it, and the kill comes in a later window.
        let t = windows(&[row(10, 1)], 20, CORE, 0, &r, input(true));
        assert!(t.procs[0].lad.banded);
        assert_eq!(kill_pick(&t, K_CPU, &r, &pol()), Some(0));
        let t = windows(&[row(10, 1)], 20, 0, io, &ri, input(true));
        assert_ne!(t.procs[0].lad.kill & K_IO, 0);
        // Dry run makes no call; its would-kill still follows the demotion it would have made.
        let mut os = fake_for(&table(&[row(10, 1)]));
        let t = windows_on(
            &[row(10, 1)],
            20,
            CORE,
            0,
            &r,
            input(true),
            &mut os,
            Mode::DryRun,
        );
        assert!(os.calls.is_empty());
        assert_eq!(kill_pick(&t, K_CPU, &r, &pol()), Some(0));
    }

    /// The next poll of `prev`'s rows: `cpu` more ticks of own CPU each, a window or not.
    fn next_poll(prev: &Table, cpu: u64, window: bool, r: &Rules) -> Table {
        let rows: Vec<Proc> = prev
            .procs
            .iter()
            .map(|x| {
                let mut y = *x;
                y.own_cpu += cpu;
                y.cpu += cpu;
                y
            })
            .collect();
        let mut cur = table(&rows);
        derive(&mut cur, prev, &clock());
        step(&mut cur, prev, &input(window), r, Some(&pol()), &mut |_| 1);
        cur
    }

    #[test]
    fn arming_drops_dry_runs_simulated_demotions_so_a_kill_needs_a_real_one_first() {
        // 20 windows (10 min) of a kill-tier spinner in dry run: the rule holds it, `banded` says "would have been
        // demoted", and the kill wish is set (the would-kill). The owner arms.
        let r = Rules::default();
        let mut os = fake_for(&table(&[row(10, 1)]));
        let mut t = windows_on(
            &[row(10, 1)],
            20,
            CORE,
            0,
            &r,
            input(true),
            &mut os,
            Mode::DryRun,
        );
        assert!(t.procs[0].lad.banded && t.procs[0].lad.kill & K_CPU != 0);
        on_arm(&mut t);
        // The first armed poll (between windows): no kill, the process never ran in the band.
        let between = next_poll(&t, CORE / 10, false, &r);
        assert_eq!(kill_pick(&between, K_CPU, &r, &pol()), None);
        // The first armed window: the rule holds it again, but the kill waits for the demotion.
        let mut w1 = next_poll(&between, CORE, true, &r);
        assert!(w1.procs[0].lad.cpu_on);
        assert_eq!(kill_pick(&w1, K_CPU, &r, &pol()), None);
        let mut led = Ledger::default();
        led.reconcile(&mut w1, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(os.calls, [(10, true)], "the armed ledger demotes it");
        // Negative control: the next window, after the real demotion, the kill stands.
        let w2 = next_poll(&w1, CORE, true, &r);
        assert_eq!(kill_pick(&w2, K_CPU, &r, &pol()), Some(0));
    }

    #[test]
    fn arming_clears_the_swarm_members_marks_and_keeps_the_held_units_for_the_next_window() {
        // Review round 3 (Opus nit): the documented behaviour of `on_arm` for the swarm rule.
        let r = Rules::default();
        let pol = pol();
        let w = |k: u64| SwarmIn {
            window_ms: W,
            hz: HZ,
            ncpu: 8,
            load1: 30.0,
            all_cpu: Some(k * 8 * CORE * 95 / 100),
        };
        let mut sw = Swarm::default();
        let mut prev = Table::new();
        for k in 0..8u64 {
            let mut t = table(&swarm_rows(1, k));
            derive(&mut t, &prev, &clock());
            step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
            sw.step(&mut t, &w(k), &r, Some(&pol));
            prev = t;
        }
        assert_eq!(sw.held()[0].pid, 20);
        on_arm(&mut prev);
        assert!(prev.procs.iter().all(|p| !p.lad.swarm_on), "marks cleared");
        assert_eq!(sw.n, 1, "the held unit is kept");
        // The next window marks unit A's members again, and the armed ledger demotes them.
        let mut t = table(&swarm_rows(1, 8));
        derive(&mut t, &prev, &clock());
        step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
        sw.step(&mut t, &w(8), &r, Some(&pol));
        let on: Vec<i32> = t
            .procs
            .iter()
            .filter(|p| p.lad.swarm_on)
            .map(|p| p.pid)
            .collect();
        assert_eq!(on, [20, 21, 22]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        os.calls.sort_unstable();
        assert_eq!(os.calls, [(20, true), (21, true), (22, true)]);
    }

    #[test]
    fn a_failed_lift_keeps_its_entry_and_is_tried_again_until_it_works_or_the_process_is_gone() {
        let mut t = table(&[held_row(10, 1), held_row(11, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(led.len(), 2);
        // A disarm, and setpriority(..., 0) fails: both entries stay, marked, and the status count stays 2.
        os.fail_off = Some(1);
        let mut errs = 0;
        led.reconcile(&mut t, Mode::DryRun, true, NOW_US, &mut os, &mut |_, a| {
            if let Act::Lift { errno: Some(_), .. } = a {
                errs += 1;
            }
        });
        assert_eq!((errs, led.len()), (2, 2));
        assert!(led.entries().iter().all(Entry::lift_owed));
        // The next reconcile tries again (still failing): still kept.
        led.reconcile(&mut t, Mode::DryRun, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(led.len(), 2);
        assert_eq!(os.calls.iter().filter(|c| **c == (10, false)).count(), 2);
        // 11 exits: its entry is dropped without a call. The call works again: 10 is lifted and dropped.
        os.ids.remove(&11);
        let mut t2 = table(&[t.procs[0]]);
        led.reconcile(&mut t2, Mode::DryRun, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(led.len(), 1);
        os.fail_off = None;
        led.reconcile(&mut t2, Mode::DryRun, true, NOW_US, &mut os, &mut |_, _| {});
        assert!(led.is_empty() && !os.bg[&10]);
        // Restore after a restart: a failed lift stays (no endless loop), a working one is dropped.
        let saved = [
            Entry {
                pid: 10,
                start_us: t.procs[0].start_us,
                uid: 501,
                kinds: K_CPU,
                at_us: 1,
                pgid: 10,
                hold: Hold::InBand,
            },
            Entry {
                pid: 12,
                start_us: 7,
                uid: 501,
                kinds: K_CPU,
                at_us: 1,
                pgid: 12,
                hold: Hold::InBand,
            },
        ];
        os.ids.insert(12, (7, 501));
        // Both in the band (a saved entry whose process is not is dropped with no call: intent first).
        os.bg.extend([(10, true), (12, true)]);
        os.fail_off = Some(1);
        let mut fresh = Ledger::default();
        restore(&mut fresh, &saved, &mut t2, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(fresh.len(), 2);
        os.fail_off = None;
        let mut fresh = Ledger::default();
        restore(&mut fresh, &saved, &mut t2, NOW_US, &mut os, &mut |_, _| {});
        assert!(fresh.is_empty());
    }

    #[test]
    fn a_lift_that_keeps_failing_is_logged_once_then_every_ten_minutes_and_counted() {
        let mut t = table(&[held_row(10, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        os.fail_off = Some(1);
        // 60 dry-run polls, 0.5 s apart, every lift failing: one line, and the entry is counted as pending.
        let mut lines = Vec::new();
        let poll =
            |led: &mut Ledger, t: &mut Table, os: &mut Fake, at: u64, lines: &mut Vec<Act>| {
                led.reconcile_with(t, Mode::DryRun, true, at, os, &mut |_| true, &mut |_, a| {
                    if matches!(a, Act::Lift { e, .. } if e.pid == 10) {
                        lines.push(a);
                    }
                });
            };
        for k in 0..60u64 {
            poll(&mut led, &mut t, &mut os, NOW_US + k * 500_000, &mut lines);
        }
        assert!(lines.len() <= 2, "{} lines", lines.len());
        assert_eq!(lines.len(), 1);
        assert_eq!((led.len(), led.lift_pending()), (1, 1));
        assert_eq!(os.calls.iter().filter(|c| **c == (10, false)).count(), 60);
        // Another errno: one line; 10 minutes on: one more.
        os.fail_off = Some(3);
        poll(&mut led, &mut t, &mut os, NOW_US + 31_000_000, &mut lines);
        poll(&mut led, &mut t, &mut os, NOW_US + 32_000_000, &mut lines);
        assert_eq!(lines.len(), 2);
        poll(&mut led, &mut t, &mut os, NOW_US + 631_000_000, &mut lines);
        assert_eq!(lines.len(), 3);
        // A rule holds it again, still in the band: the lift is not owed any more. The first failure of the next lift is
        // logged, though its errno is the last one logged and 10 minutes have not passed.
        led.reconcile(
            &mut t,
            Mode::Armed,
            true,
            NOW_US + 631_100_000,
            &mut os,
            &mut |_, _| {},
        );
        assert_eq!((led.len(), led.lift_pending()), (1, 0));
        poll(&mut led, &mut t, &mut os, NOW_US + 631_500_000, &mut lines);
        assert_eq!(lines.len(), 4);
        // Negative control: the lift works and writes its normal line (no errno); nothing pending.
        os.fail_off = None;
        poll(&mut led, &mut t, &mut os, NOW_US + 632_000_000, &mut lines);
        assert!(matches!(lines.last(), Some(Act::Lift { errno: None, .. })));
        assert_eq!(lines.len(), 5);
        assert!(led.is_empty() && led.lift_pending() == 0);
    }

    #[test]
    fn a_demotion_is_saved_before_its_setpriority_and_waits_when_the_save_fails() {
        let mut t = table(&[held_row(10, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        let mut acts = Vec::new();
        // The save fails (or is late): the entry is recorded as an intent, and nothing moves.
        let mut seen = Vec::new();
        led.reconcile_with(
            &mut t,
            Mode::Armed,
            true,
            NOW_US,
            &mut os,
            &mut |l| {
                seen.push(l.entries().to_vec());
                false
            },
            &mut |_, a| acts.push(a),
        );
        assert!(os.calls.is_empty(), "no setpriority before the save");
        assert_eq!(seen.len(), 1);
        assert!(seen[0][0].pid == 10 && seen[0][0].hold == Hold::Intent);
        assert!(led.entries()[0].hold == Hold::Intent && !t.procs[0].lad.banded);
        assert!(matches!(acts[..], [Act::Skip { errno: 0, .. }]));
        // The next window saves it: the file held the entry, then the call came.
        acts.clear();
        led.reconcile_with(
            &mut t,
            Mode::Armed,
            true,
            NOW_US,
            &mut os,
            &mut |l| {
                assert!(l.entries().iter().any(|e| e.pid == 10));
                true
            },
            &mut |_, a| acts.push(a),
        );
        assert_eq!(os.calls, [(10, true)]);
        assert!(led.entries()[0].applied() && t.procs[0].lad.banded);
        assert!(matches!(acts[..], [Act::Demote { row: 0, .. }]));
        // An intent never applied is dropped by a disarm with no call.
        let mut t = table(&[held_row(11, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile_with(
            &mut t,
            Mode::Armed,
            true,
            NOW_US,
            &mut os,
            &mut |_| false,
            &mut |_, _| {},
        );
        led.reconcile(&mut t, Mode::DryRun, true, NOW_US, &mut os, &mut |_, _| {});
        assert!(led.is_empty() && os.calls.is_empty());
        // At start: a saved entry whose process is not in the band (the crash came between the save and the call) is
        // dropped with no call; negative control: one in the band is lifted.
        let saved = |pid: i32| Entry {
            pid,
            start_us: t.procs[0].start_us,
            uid: 501,
            kinds: K_CPU,
            at_us: 1,
            pgid: pid,
            hold: Hold::InBand,
        };
        os.ids.insert(12, (t.procs[0].start_us, 501));
        os.bg.insert(12, true);
        let mut fresh = Ledger::default();
        restore(
            &mut fresh,
            &[saved(11), saved(12)],
            &mut t,
            NOW_US,
            &mut os,
            &mut |_, _| {},
        );
        assert!(fresh.is_empty());
        assert_eq!(os.calls, [(12, false)]);
    }

    #[test]
    fn a_deferred_intent_passes_the_same_gates_as_a_fresh_demotion_when_it_is_applied() {
        // Review round 3, Astra #3. `window(t, os, led, allow_new, saved)`: one armed reconcile.
        let window =
            |t: &mut Table, os: &mut Fake, led: &mut Ledger, allow_new: bool, saved: bool| {
                led.reconcile_with(
                    t,
                    Mode::Armed,
                    allow_new,
                    NOW_US,
                    os,
                    &mut |_| saved,
                    &mut |_, _| {},
                );
            };
        // The action cap: 70 held rows, two windows whose save fails (64 intents, then 6), then a good save.
        let rows: Vec<Proc> = (10..80).map(|pid| held_row(pid, 1)).collect();
        let mut t = table(&rows);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        window(&mut t, &mut os, &mut led, true, false);
        window(&mut t, &mut os, &mut led, true, false);
        assert_eq!(led.len(), 70);
        window(&mut t, &mut os, &mut led, true, true);
        assert_eq!(os.calls.len(), MAX_ACTIONS, "at most 64 calls a window");
        window(&mut t, &mut os, &mut led, true, true);
        assert_eq!(os.calls.len(), 70, "the rest at the next window");
        // The old reaper acting: an intent waits, with no call.
        let mut t = table(&[held_row(10, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        window(&mut t, &mut os, &mut led, true, false);
        window(&mut t, &mut os, &mut led, false, true);
        assert!(os.calls.is_empty(), "reaper_acting: {:?}", os.calls);
        assert!(led.entries()[0].hold == Hold::Intent && !t.procs[0].lad.banded);
        window(&mut t, &mut os, &mut led, true, true);
        assert_eq!(
            os.calls,
            [(10, true)],
            "negative control: applied once it stops"
        );
        // It now runs a protected binary: dropped with no call, hands off.
        let mut t = table(&[held_row(10, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        window(&mut t, &mut os, &mut led, true, false);
        os.protected.push(10);
        window(&mut t, &mut os, &mut led, true, true);
        assert!(os.calls.is_empty() && led.is_empty() && t.procs[0].lad.hands_off);
        // It went into the band by another hand meanwhile (App Nap): not ours, no call, not recorded.
        let mut t = table(&[held_row(10, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        window(&mut t, &mut os, &mut led, true, false);
        os.bg.insert(10, true);
        window(&mut t, &mut os, &mut led, true, true);
        assert!(os.calls.is_empty() && led.is_empty() && !t.procs[0].lad.banded);
        // Its pid was reused (same pid, another start): no call.
        let mut t = table(&[held_row(10, 1)]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        window(&mut t, &mut os, &mut led, true, false);
        os.ids.insert(10, (1, 501));
        window(&mut t, &mut os, &mut led, true, true);
        assert!(os.calls.is_empty() && led.is_empty());
    }

    #[test]
    fn a_child_in_the_band_under_a_parent_whose_demotion_is_only_an_intent_is_not_adopted() {
        // Review round 3, Astra #1. The parent's ledger save fails: its entry stays an unapplied intent.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile_with(
            &mut t,
            Mode::Armed,
            true,
            NOW_US,
            &mut os,
            &mut |_| false,
            &mut |_, _| {},
        );
        assert!(led.entries()[0].hold == Hold::Intent);
        // A child born after it, in the band by its own hand (taskpolicy -b), that a rule holds.
        let mut child = p(11, 10, 1);
        child.start_us = NOW_US + 1_000_000;
        child.lad.swarm_on = true;
        let mut t = table(&[t.procs[0], child]);
        os.ids.insert(11, (child.start_us, 501));
        os.bg.insert(11, true);
        let mut acts = Vec::new();
        led.reconcile_with(
            &mut t,
            Mode::Armed,
            true,
            NOW_US + 30_000_000,
            &mut os,
            &mut |_| false,
            &mut |_, a| acts.push(a),
        );
        assert!(
            !acts.iter().any(|a| matches!(a, Act::Adopt { .. })),
            "not adopted under an intent: {acts:?}"
        );
        assert!(led.find(11, child.start_us).is_none());
        assert!(!t.procs[1].lad.banded, "never counted as demoted");
        assert!(os.calls.is_empty());
        // The parent's call comes later: a child born before that call is not born under it.
        led.reconcile_with(
            &mut t,
            Mode::Armed,
            true,
            NOW_US + 60_000_000,
            &mut os,
            &mut |_| true,
            &mut |_, _| {},
        );
        assert_eq!(os.calls, [(10, true)]);
        assert_eq!(
            led.entries()[0].at_us,
            NOW_US + 60_000_000,
            "the time of the call"
        );
        assert!(led.find(11, child.start_us).is_none() && !t.procs[1].lad.banded);
        // Negative control: the parent's demotion applied BEFORE the child's birth: the child is adopted.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut t = table(&[t.procs[0], child]);
        os.ids.insert(11, (child.start_us, 501));
        os.bg.insert(11, true);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert!(led.find(11, child.start_us).is_some() && t.procs[1].lad.banded);
    }

    #[test]
    fn a_carried_kill_wish_is_held_to_the_current_class_and_kill_time() {
        // Mode uid. A kill-tier spinner reaches the tier's 10 min (20 windows): the wish is set at that window.
        let mut ru = Rules::default();
        ru.cpu_spin.mode = SpinMode::Uid;
        let pol = pol();
        let t = windows(&[row(10, 1)], 20, CORE, 0, &ru, input(true));
        assert_ne!(t.procs[0].lad.kill & K_CPU, 0);
        // A poll between windows, with the row as the reloaded policy and rules read it.
        let between = |t: &Table, rules: &Rules, f: &dyn Fn(&mut Proc)| {
            let mut x = t.procs[0];
            f(&mut x);
            let mut cur = table(&[x]);
            derive(&mut cur, t, &clock());
            step(&mut cur, t, &input(false), rules, Some(&pol), &mut |_| 0);
            kill_pick(&cur, K_CPU, rules, &pol)
        };
        // The policy drops it from its tier: unclassified, its kill time is 30 min, not the tier's 10.
        assert_eq!(between(&t, &ru, &|x| x.hint_tier = 0), None, "unclassified");
        // `rules.json` raises the tier's kill time to 20 min.
        let mut longer = ru.clone();
        longer.cpu_spin.kill_tier_after_s = 1200;
        assert_eq!(between(&t, &longer, &|_| {}), None, "a longer kill time");
        // Negative controls: nothing changed, the wish stands; an unclassified spinner past 30 min keeps its own.
        assert_eq!(between(&t, &ru, &|_| {}), Some(0));
        let u = windows(&[row(12, 0)], 60, CORE, 0, &ru, input(true));
        assert_eq!(between(&u, &ru, &|_| {}), Some(0));
    }

    #[test]
    fn a_carried_kill_wish_lapses_when_a_reload_raises_the_rate_age_or_fill_rate_line() {
        // Review round 3, Astra #2. A kill-tier process with all three wishes carried from its last window: 150 MB/s
        // of I/O, 90 MB/s written in its fill streak, 10 min of CPU spin; demoted (banded).
        let mut x = row(10, 1);
        let mut ten_min = Streak::default();
        (0..20).for_each(|_| ten_min.hot(W));
        x.lad = Ladder {
            cpu_on: true,
            cpu: ten_min,
            io_on: true,
            io_rate: 150 << 20,
            io: ten_min,
            fill_on: true,
            fill_rate: 90 << 20,
            fill_bytes: 20 << 30,
            banded: true,
            kill: K_CPU | K_IO | K_FILL,
            ..Ladder::default()
        };
        let mut r = Rules::default();
        r.io_hog.kill = true;
        let pol = pol();
        let low = StepIn {
            free_mb: 8_000,
            ..input(false)
        };
        let between = |rules: &Rules| {
            let prev = table(&[x]);
            let mut cur = table(&[x]);
            derive(&mut cur, &prev, &clock());
            step(&mut cur, &prev, &low, rules, Some(&pol), &mut |_| 0);
            cur.procs[0].lad.kill
        };
        // Negative control: the same rules, every wish stands.
        assert_eq!(between(&r), K_CPU | K_IO | K_FILL);
        // The I/O line raised to 300 MB/s: the 150 MB/s measured no longer qualifies.
        let mut io = r.clone();
        io.io_hog.mb_s = 300;
        assert_eq!(between(&io), K_CPU | K_FILL, "io-hog line");
        // min_age_s raised past the process's age (1 h): the CPU wish lapses.
        let mut age = r.clone();
        age.cpu_spin.min_age_s = 7_200;
        assert_eq!(between(&age), K_IO | K_FILL, "cpu min age");
        // The disk-fill write rate raised over the 90 MB/s measured.
        let mut fill = r.clone();
        fill.disk_fill.min_write_mb_s = 200;
        assert_eq!(between(&fill), K_CPU | K_IO, "fill rate");
    }

    #[test]
    fn a_kill_wish_lapses_when_a_reload_exempts_the_process_before_the_kill() {
        let r = Rules::default();
        let pol = pol();
        let t = windows(&[row(10, 1)], 20, CORE, 0, &r, input(true));
        assert_ne!(t.procs[0].lad.kill & K_CPU, 0);
        // A poll between windows after a policy reload: the row is read with the new policy. `step` carries the wish
        // (or, since review round 2, drops it when the new class has no such kill); `kill_ok` checks it again.
        let between = |f: &dyn Fn(&mut Proc)| {
            let mut x = t.procs[0];
            f(&mut x);
            let mut cur = table(&[x]);
            derive(&mut cur, &t, &clock());
            step(&mut cur, &t, &input(false), &r, Some(&pol), &mut |_| 0);
            cur
        };
        let ok = between(&|x| x.cpu_ok = true);
        assert_eq!(kill_pick(&ok, K_CPU, &r, &pol), None, "a new cpu_ok line");
        let session = between(&|x| x.hint_tier = 2);
        assert_eq!(
            kill_pick(&session, K_CPU, &r, &pol),
            None,
            "now demote-only"
        );
        let sim = between(&|x| x.hint_tier = 3);
        assert_eq!(kill_pick(&sim, K_CPU, &r, &pol), None, "now exempt");
        let mut off = Rules::default();
        off.cpu_spin.mode = SpinMode::Off;
        assert_eq!(
            kill_pick(&between(&|_| {}), K_CPU, &off, &pol),
            None,
            "the ladder off"
        );
        // The I/O and fill wishes the same way: an io_ok line.
        let mut ri = Rules::default();
        ri.io_hog.kill = true;
        let mut x = row(10, 1);
        x.io_ok = true;
        let mut t2 = table(&[x]);
        t2.procs[0].lad.kill = K_IO | K_FILL;
        assert_eq!(kill_pick(&t2, K_IO, &ri, &pol), None);
        assert_eq!(kill_pick(&t2, K_FILL, &ri, &pol), None);
        // Negative control: nothing changed, the kill stands.
        assert_eq!(kill_pick(&between(&|_| {}), K_CPU, &r, &pol), Some(0));
        t2.procs[0].io_ok = false;
        assert_eq!(kill_pick(&t2, K_IO, &ri, &pol), Some(0));
    }

    /// Windows of one kill-tier row (pid 10), each under its own rules: `(rules, MB/s of I/O, thousandths of a
    /// core)`. Each window ends like the daemon's (`step`, then the reconcile, every call working). Returns the row's
    /// ladder after each window's `step`.
    fn schedule(steps: &[(&Rules, u64, u64)]) -> Vec<Ladder> {
        let pol = pol();
        let x = row(10, 1);
        let mut os = fake_for(&table(&[x]));
        let mut led = Ledger::default();
        let mut prev = table(&[x]);
        derive(&mut prev, &Table::new(), &clock());
        step(
            &mut prev,
            &Table::new(),
            &input(true),
            steps[0].0,
            Some(&pol),
            &mut |_| 0,
        );
        let (mut read, mut cpu) = (0u64, 0u64);
        let mut out = Vec::new();
        for &(r, mb, milli) in steps {
            read += (mb << 20) * 30;
            cpu += CORE * milli / 1000;
            let mut y = x;
            (y.read, y.own_cpu, y.cpu) = (read, cpu, cpu);
            let mut cur = table(&[y]);
            derive(&mut cur, &prev, &clock());
            step(&mut cur, &prev, &input(true), r, Some(&pol), &mut |_| 1);
            out.push(cur.procs[0].lad);
            led.reconcile(&mut cur, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
            prev = cur;
        }
        out
    }

    #[test]
    fn a_reload_that_moves_a_rules_line_restarts_its_clock_so_no_kill_comes_before_the_new_full_time(
    ) {
        // Review round 4, Astra #1 (round-3 carry-over). The I/O rule: kill on, 100 MB/s, demote at 120 s, a tier
        // member killed at 600 s. 19 windows at 150 MB/s: demoted, 570 s on the clock. The line goes to 300 MB/s and
        // the next window is 310 MB/s: under the new rule the process has 30 s, not 600 s.
        let mut r = Rules::default();
        r.io_hog.kill = true;
        let mut hi = r.clone();
        hi.io_hog.mb_s = 300;
        let mut steps = vec![(&r, 150, 0); 19];
        // Negative control: no reload, the 20th window kills.
        let mut same = steps.clone();
        same.push((&r, 310, 0));
        let l = schedule(&same);
        assert!(l[18].io_on && l[18].banded && l[18].kill == 0 && l[18].io.spun_ms() == 570_000);
        assert_eq!(l[19].kill, K_IO, "the old rule's full time");
        // The reload: no kill until 20 windows (600 s) at the new line.
        steps.extend(vec![(&hi, 310, 0); 20]);
        let l = schedule(&steps);
        assert_eq!(
            l[19].kill, 0,
            "a kill earned under the old line: {:?}",
            l[19]
        );
        assert_eq!(l[19].io.spun_ms(), 30_000);
        assert!(l[19].io_on, "the demotion made under the old rule stays");
        assert!(l[19..38].iter().all(|x| x.kill == 0));
        assert_eq!(l[38].kill, K_IO, "600 s under the new line");
        // A reload of a kill time only is not a new measurement: the clock stays (`recheck_wishes` holds the wish to
        // the new time).
        let mut later = r.clone();
        later.io_hog.kill_tier_after_s = 900;
        let mut s = vec![(&r, 150, 0); 19];
        s.push((&later, 150, 0));
        let l = schedule(&s);
        assert_eq!((l[19].io.spun_ms(), l[19].kill), (600_000, 0));
        // The CPU ladder the same way: 19 windows of a full core (demoted at 180 s), then `pct` moves to 95.
        let rc = Rules::default();
        let mut pc = rc.clone();
        pc.cpu_spin.pct = 95;
        let mut cs = vec![(&rc, 0, 1000); 20];
        let l = schedule(&cs);
        assert_eq!(l[19].kill, K_CPU, "negative control: the 20th window kills");
        cs[19].0 = &pc;
        let l = schedule(&cs);
        assert_eq!(
            (l[19].kill, l[19].cpu.spun_ms()),
            (0, 30_000),
            "{:?}",
            l[19]
        );
        assert!(l[19].cpu_on);
    }

    #[test]
    fn a_held_swarm_unit_is_let_go_when_a_member_becomes_cpu_ok() {
        let r = Rules::default();
        let pol = pol();
        let run = |ok_member: bool| {
            let mut sw = Swarm::default();
            let mut prev = Table::new();
            for k in 0..9u64 {
                let mut rows = swarm_rows(1, k);
                // From the 9th window the policy names unit A's member 22 `cpu_ok` (a build).
                rows[2].cpu_ok = ok_member && k == 8;
                let mut t = table(&rows);
                derive(&mut t, &prev, &clock());
                step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
                let w = SwarmIn {
                    window_ms: W,
                    hz: HZ,
                    ncpu: 8,
                    load1: 30.0,
                    all_cpu: Some(k * 8 * CORE * 95 / 100),
                };
                sw.step(&mut t, &w, &r, Some(&pol));
                prev = t;
            }
            (sw, prev)
        };
        let (sw, t) = run(true);
        assert_eq!(sw.n, 0);
        assert!(t.procs.iter().all(|p| !p.lad.swarm_on));
        // Negative control: no cpu_ok line, the unit stays held.
        let (sw, t) = run(false);
        assert_eq!((sw.n, sw.held()[0].pid), (1, 20));
        let on: Vec<i32> = t
            .procs
            .iter()
            .filter(|p| p.lad.swarm_on)
            .map(|p| p.pid)
            .collect();
        assert_eq!(on, [20, 21, 22]);
    }

    /// Run the swarm rule for 8 windows on a loaded, busy host; `rows(k)` gives window k's rows (cumulative CPU).
    fn swarm_run(rows: &dyn Fn(u64) -> Vec<Proc>) -> (Swarm, Table) {
        let r = Rules::default();
        let pol = pol();
        let mut sw = Swarm::default();
        let mut prev = Table::new();
        for k in 0..8u64 {
            let mut t = table(&rows(k));
            derive(&mut t, &prev, &clock());
            step(&mut t, &prev, &input(true), &r, Some(&pol), &mut |_| 0);
            let w = SwarmIn {
                window_ms: W,
                hz: HZ,
                ncpu: 8,
                load1: 30.0,
                all_cpu: Some(k * 8 * CORE * 95 / 100),
            };
            sw.step(&mut t, &w, &r, Some(&pol));
            prev = t;
        }
        (sw, prev)
    }

    fn held_and_marked(sw: &Swarm, t: &Table) -> (Vec<i32>, Vec<i32>) {
        let held = sw.held().iter().map(|u| u.pid).collect();
        let on = t
            .procs
            .iter()
            .filter(|p| p.lad.swarm_on)
            .map(|p| p.pid)
            .collect();
        (held, on)
    }

    /// A plain `/bin/` shell row (protected only by the prefix) in process group `pgid`.
    fn shell_row(pid: i32, ppid: i32, pgid: i32) -> Proc {
        let mut x = p(pid, ppid, 1);
        (x.protected, x.shell, x.pgid) = (true, true, pgid);
        x
    }

    #[test]
    fn an_agents_zsh_c_that_leads_its_group_is_one_unit_with_the_commands_in_its_group() {
        // An agent (101, its own group) runs each Bash command as `/bin/zsh -c` (102) leading a group of its own; the
        // command's 8 workers (103-110) are in the zsh's group, a core each. 111 left the group (setsid): a core too.
        let rows = |k: u64| {
            let mut v = vec![row(101, 0), shell_row(102, 101, 102)];
            v.extend((103..=111).map(|pid| {
                let mut x = p(pid, 102, 1);
                x.pgid = if pid == 111 { 111 } else { 102 };
                x
            }));
            for x in &mut v {
                x.start_us = NOW_US - 3_600_000_000;
                x.cpu = if x.pid >= 103 { CORE * k } else { 0 };
            }
            v
        };
        let (sw, t) = swarm_run(&rows);
        let (held, on) = held_and_marked(&sw, &t);
        assert_eq!(held, [102], "the zsh is the unit root");
        assert_eq!(
            on,
            (102..=110).collect::<Vec<_>>(),
            "the agent is untouched"
        );
        assert_eq!(t.procs[1].lad.unit_milli, 8000);
        // Negative control: 111, outside the zsh's group, is a unit of its own (one core: under the line).
        assert!(!t.procs[10].lad.swarm_on && t.procs[10].lad.unit_milli == 1000);
    }

    #[test]
    fn a_pane_shell_never_climbs_to_an_unprotected_tmux_and_a_panes_job_is_its_own_unit() {
        // tmux (10: no protect entry) > two interactive pane shells (11, 12), each leading its group. In pane 11 a
        // job (13) runs in a group of its own (job control) with three workers (14-16) at a core each. An agent exits
        // in pane 11 at window 6 and in pane 12 at window 7: hours of reaped CPU land in each pane shell at once.
        let rows = |k: u64| {
            let mut v = vec![
                row(10, 0),
                shell_row(11, 10, 11),
                shell_row(12, 10, 12),
                p(13, 11, 1),
                p(14, 13, 1),
                p(15, 13, 1),
                p(16, 13, 1),
            ];
            for x in &mut v[3..] {
                x.pgid = 13;
            }
            for x in &mut v {
                x.start_us = NOW_US - 3_600_000_000;
                x.cpu = match x.pid {
                    11 if k >= 6 => 120 * CORE,
                    12 if k >= 7 => 120 * CORE,
                    14..=16 => CORE * k,
                    _ => 0,
                };
            }
            v
        };
        let (sw, t) = swarm_run(&rows);
        let (held, on) = held_and_marked(&sw, &t);
        assert_eq!(t.procs[0].unit_cpu, 0, "no pane shell's CPU reaches tmux");
        // Negative control: the job's unit is still found and held.
        assert_eq!(held, [13], "only the job's unit");
        assert_eq!(on, [13, 14, 15, 16], "tmux and the pane shells untouched");
    }

    #[test]
    fn a_pane_shell_that_reaps_jobs_from_other_groups_is_never_held() {
        // A pane shell (11, leading its group) reaps 3 cores of short jobs a window, each job in a group of its own
        // (one is alive at each sample: 13 + k, in group 13 + k), and two agents exit from it at windows 5 and 6
        // (120 windows of a core each, reaped at once).
        let rows = |k: u64| {
            let mut sh = shell_row(11, 10, 11);
            sh.cpu = 3 * CORE * k + 120 * CORE * k.saturating_sub(4).min(2);
            let job = k as i32 + 13;
            let mut v = vec![row(10, 0), sh, p(job, 11, 1)];
            v[2].pgid = job;
            for x in &mut v {
                x.start_us = NOW_US - 3_600_000_000;
            }
            v
        };
        let (sw, t) = swarm_run(&rows);
        let (held, on) = held_and_marked(&sw, &t);
        assert_eq!((held.len(), on.len()), (0, 0), "nothing held or marked");
        assert_eq!(t.procs[1].unit_cpu, 0, "its reaped CPU never counts");
        // Negative control: an agent's `zsh -c` (102, leading its group) whose short workers in its own group keep
        // finishing: one is alive at each sample (103 + k, in the zsh's group), and the zsh reaps 4 cores a window.
        let rows = |k: u64| {
            let mut sh = shell_row(102, 101, 102);
            sh.cpu = 4 * CORE * k;
            let mut v = vec![row(101, 0), sh, p(k as i32 + 103, 102, 1)];
            v[2].pgid = 102;
            for x in &mut v {
                x.start_us = NOW_US - 3_600_000_000;
            }
            v
        };
        let (sw, t) = swarm_run(&rows);
        let (held, on) = held_and_marked(&sw, &t);
        assert_eq!(
            held,
            [102],
            "the zsh's reaped CPU counts while its group lives"
        );
        assert!(on.contains(&102) && !on.contains(&101));
        assert_eq!(t.procs[1].lad.unit_milli, 4000);
    }
    /// The window poll the daemon runs: `lift_orphans`, then `reconcile_with`.
    fn window_poll(led: &mut Ledger, os: &mut Fake, cur: &mut Table, prev: &Table) {
        led.poll(
            cur,
            prev,
            true,
            Mode::Armed,
            true,
            NOW_US,
            os,
            &mut |_| true,
            &mut |_, _| {},
        );
    }

    #[test]
    fn an_orphans_own_worker_born_into_the_band_is_lifted_with_it_and_its_lift_is_owed_until_it_works(
    ) {
        // Review round 5, Astra #3. 10 demoted; 11 forks under it afterwards, and 11's worker 12 under 11. Both
        // inherited the band at fork; neither is held by a rule of its own.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let kid = |pid: i32, ppid: i32, start_us: u64| {
            let mut c = p(pid, ppid, 1);
            c.start_us = start_us;
            c
        };
        let (child, worker) = (
            kid(11, 10, NOW_US + 1_000_000),
            kid(12, 11, NOW_US + 2_000_000),
        );
        let prev = table(&[t.procs[0], child, worker]);
        let start = |os: &mut Fake, worker_bg: Option<bool>| {
            os.ids.remove(&10);
            os.ids.insert(11, (child.start_us, 501));
            os.ids.insert(12, (worker.start_us, 501));
            os.bg.insert(11, true);
            match worker_bg {
                Some(b) => os.bg.insert(12, b),
                None => os.bg.remove(&12),
            };
        };
        // 10 exits: 11 is re-parented to launchd; 12 stays under 11.
        let orphaned = [kid(11, 1, child.start_us), worker];
        start(&mut os, Some(true));
        let mut cur = table(&orphaned);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert!(!os.bg[&11], "the orphan is lifted");
        assert!(!os.bg[&12], "its worker stayed in the band for good");
        assert!(led.is_empty(), "{:?}", led.entries());
        // The worker's band cannot be read this poll: the lift is owed, so the orphan's entry stays (lift_pending),
        // and a later window lifts the worker once it can be read. Before, nothing held the obligation.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        start(&mut os, None);
        let mut cur = table(&orphaned);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert!(!os.bg[&11]);
        assert_eq!(
            (
                led.len(),
                led.lift_pending(),
                led.entries().first().map(|e| e.pid)
            ),
            (1, 1, Some(11)),
            "the owed lift must keep an entry"
        );
        os.bg.insert(12, true);
        let prev2 = table(&cur.procs);
        let mut cur = table(&orphaned);
        window_poll(&mut led, &mut os, &mut cur, &prev2);
        assert!(!os.bg[&12] && led.is_empty(), "{:?}", led.entries());
        // Negative control: a worker the orphan had before the demotion, in the band on its own, is never touched.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let old_worker = kid(12, 11, NOW_US - 100_000_000);
        let prev = table(&[t.procs[0], child, old_worker]);
        start(&mut os, Some(true));
        os.ids.insert(12, (old_worker.start_us, 501));
        let mut cur = table(&[kid(11, 1, child.start_us), old_worker]);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert!(!os.bg[&11] && os.bg[&12] && !os.calls.contains(&(12, false)));
        assert!(led.is_empty());
    }

    #[test]
    fn an_orphans_worker_whose_identity_cannot_be_read_is_owed_until_it_is_lifted_or_gone() {
        // Review round 7 (Astra, the attached-worker gap of round 5 #3). As above, but the worker's identity read
        // fails this poll (its band reads fine). Before, `lift_kids` passed it over like a gone process: the orphan
        // was lifted, its entry dropped, and the worker stayed in the band with nothing left to lift it.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let kid = |pid: i32, ppid: i32, start_us: u64| {
            let mut c = p(pid, ppid, 1);
            c.start_us = start_us;
            c
        };
        let (child, worker) = (
            kid(11, 10, NOW_US + 1_000_000),
            kid(12, 11, NOW_US + 2_000_000),
        );
        let orphaned = [kid(11, 1, child.start_us), worker];
        // 10 demoted, then exits; 11 is re-parented to launchd, 12 stays under 11 in the band; 12's identity
        // read fails.
        let setup = || {
            let mut t = table(&[parent]);
            let mut os = fake_for(&t);
            let mut led = Ledger::default();
            led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
            let prev = table(&[t.procs[0], child, worker]);
            os.ids.remove(&10);
            os.ids.insert(11, (child.start_us, 501));
            os.bg.insert(11, true);
            os.bg.insert(12, true);
            let mut cur = table(&orphaned);
            window_poll(&mut led, &mut os, &mut cur, &prev);
            (led, os, cur)
        };
        let (mut led, mut os, cur) = setup();
        assert!(!os.bg[&11], "the orphan is lifted");
        assert!(os.bg[&12] && !os.calls.contains(&(12, false)));
        assert_eq!(
            (
                led.len(),
                led.lift_pending(),
                led.entries().first().map(|e| e.pid)
            ),
            (1, 1, Some(11)),
            "the worker's lift is owed: the orphan's entry must stay"
        );
        // Still unreadable at the next window: still owed, nothing is called on it.
        let prev2 = table(&cur.procs);
        let mut cur = table(&orphaned);
        window_poll(&mut led, &mut os, &mut cur, &prev2);
        assert_eq!((led.len(), led.lift_pending()), (1, 1));
        assert!(!os.calls.contains(&(12, false)));
        // Readable again: the worker is lifted and the entry goes.
        os.ids.insert(12, (worker.start_us, 501));
        let prev3 = table(&cur.procs);
        let mut cur = table(&orphaned);
        window_poll(&mut led, &mut os, &mut cur, &prev3);
        assert!(!os.bg[&12] && led.is_empty(), "{:?}", led.entries());

        // Bounded: the worker exits (its row leaves the table). The obligation ends and the entry goes.
        let (mut led, mut os, cur) = setup();
        assert_eq!(led.lift_pending(), 1);
        let prev2 = table(&cur.procs);
        let mut cur = table(&orphaned[..1]);
        window_poll(&mut led, &mut os, &mut cur, &prev2);
        assert!(led.is_empty(), "{:?}", led.entries());
        assert!(!os.calls.contains(&(12, false)));

        // Negative control: the identity read names another process under pid 12 (another start). Nothing is
        // owed, the entry goes in the same poll, and pid 12 is never touched.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let prev = table(&[t.procs[0], child, worker]);
        os.ids.remove(&10);
        os.ids.insert(11, (child.start_us, 501));
        os.ids.insert(12, (worker.start_us + 5_000_000, 501));
        os.bg.insert(11, true);
        os.bg.insert(12, true);
        let mut cur = table(&orphaned);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert!(!os.bg[&11] && os.bg[&12] && !os.calls.contains(&(12, false)));
        assert!(led.is_empty(), "{:?}", led.entries());
    }

    #[test]
    fn an_entry_that_exits_after_the_table_is_read_is_kept_until_its_orphans_are_lifted() {
        // Review round 5, Astra #3. 10 demoted; 11 born under it afterwards (in the band, inherited). The rule lets
        // 10 go on a window where 10 exits after the table was read, and 11's band cannot be read then.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut child = p(11, 10, 1);
        child.start_us = NOW_US + 1_000_000;
        let mut cur = table(&[t.procs[0], child]);
        cur.procs[0].lad.cpu_on = false;
        os.ids.remove(&10);
        os.ids.insert(11, (child.start_us, 501));
        let prev = table(&[t.procs[0], child]);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert_eq!(led.len(), 1, "dropped while its child still owed a lift");
        // The next poll: 11 is re-parented to launchd and readable. It is found under 10 through the previous table.
        os.bg.insert(11, true);
        let prev = table(&cur.procs);
        let mut orphan = child;
        orphan.ppid = 1;
        let mut cur = table(&[orphan]);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert!(!os.bg[&11] && led.is_empty(), "{:?}", led.entries());
        // A child forked after the table was read, just before 10 exits: in no table under 10. The next poll finds
        // it only through 10's process group, so 10's entry must outlive this window although nothing was owed.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut cur = table(&[t.procs[0]]);
        cur.procs[0].lad.cpu_on = false;
        os.ids.remove(&10);
        window_poll(&mut led, &mut os, &mut cur, &t);
        assert_eq!(led.len(), 1, "dropped in the window its process exited");
        let mut late = p(13, 1, 1);
        (late.start_us, late.pgid) = (NOW_US + 3_000_000, 10);
        os.ids.insert(13, (late.start_us, 501));
        os.bg.insert(13, true);
        let prev = table(&cur.procs);
        let mut cur = table(&[late]);
        window_poll(&mut led, &mut os, &mut cur, &prev);
        assert!(!os.bg[&13] && led.is_empty(), "{:?}", led.entries());
        // Negative control: with no child owed anything, the entry goes in the poll after its process exits.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        os.ids.remove(&10);
        let mut cur = table(&[]);
        window_poll(&mut led, &mut os, &mut cur, &t);
        assert!(led.is_empty());
    }
    #[test]
    fn a_half_lifted_entry_held_again_is_kept_while_a_child_still_owes_its_lift() {
        // Review round 5, Astra #3. 10 demoted; 11 born under it afterwards (in the band, inherited). A lift fails
        // (lift_pending); then 10 leaves the band, a rule holds it again, and 11's band cannot be read.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let mut child = p(11, 10, 1);
        child.start_us = NOW_US + 1_000_000;
        let mut t = table(&[t.procs[0], child]);
        os.ids.insert(11, (child.start_us, 501));
        os.bg.insert(11, true);
        t.procs[0].lad.cpu_on = false;
        os.fail_off = Some(1);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(led.lift_pending(), 1);
        os.fail_off = None;
        os.bg.insert(10, false);
        os.bg.remove(&11);
        t.procs[0].lad.cpu_on = true;
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        assert_eq!(
            led.entries()
                .iter()
                .map(|e| (e.pid, e.at_us))
                .collect::<Vec<_>>(),
            [(10, NOW_US)],
            "the entry that owes 11 its lift was dropped"
        );
        // 11 can be read again: lifted; then 10's entry goes, and 10 is demoted afresh like any other.
        os.bg.insert(11, true);
        led.reconcile(
            &mut t,
            Mode::Armed,
            true,
            NOW_US + 60_000_000,
            &mut os,
            &mut |_, _| {},
        );
        assert!(!os.bg[&11]);
        assert!(os.bg[&10] && led.len() == 1 && led.entries()[0].at_us == NOW_US + 60_000_000);
        // Negative control: with 11 readable and out of the band, the entry goes at once and 10 is demoted again.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        t.procs[0].lad.cpu_on = false;
        os.fail_off = Some(1);
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        os.fail_off = None;
        os.bg.insert(10, false);
        t.procs[0].lad.cpu_on = true;
        led.reconcile(
            &mut t,
            Mode::Armed,
            true,
            NOW_US + 60_000_000,
            &mut os,
            &mut |_, _| {},
        );
        assert!(os.bg[&10] && led.len() == 1 && led.entries()[0].at_us == NOW_US + 60_000_000);
    }
    #[test]
    fn an_adopted_childs_own_child_born_before_the_adoption_is_lifted_with_it() {
        // Review round 5, Astra #3. 10 demoted at NOW; 11 forks under it (in the band, inherited) and forks 12 (in
        // the band too). A later window adopts 11 for its own swarm rule. Both rules let go: 12 must be lifted.
        let mut parent = held_row(10, 1);
        parent.start_us = NOW_US - 10_000_000;
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let kid = |pid: i32, ppid: i32, start_us: u64| {
            let mut c = p(pid, ppid, 1);
            c.start_us = start_us;
            c
        };
        let mut child = kid(11, 10, NOW_US + 1_000_000);
        child.lad.swarm_on = true;
        let grandchild = kid(12, 11, NOW_US + 2_000_000);
        let mut t = table(&[t.procs[0], child, grandchild]);
        for x in [child, grandchild] {
            os.ids.insert(x.pid, (x.start_us, 501));
            os.bg.insert(x.pid, true);
        }
        let later = NOW_US + 300_000_000;
        led.reconcile(&mut t, Mode::Armed, true, later, &mut os, &mut |_, _| {});
        assert_eq!(led.len(), 2, "11 adopted");
        // 10's rule lets go first (12 is under the entry 11 then), and 11's at a later window.
        t.procs[0].lad.cpu_on = false;
        led.reconcile(&mut t, Mode::Armed, true, later, &mut os, &mut |_, _| {});
        assert!(!os.bg[&10] && os.bg[&11] && led.len() == 1);
        t.procs[1].lad.swarm_on = false;
        led.reconcile(&mut t, Mode::Armed, true, later, &mut os, &mut |_, _| {});
        assert!(led.is_empty() && !os.bg[&11]);
        assert!(
            !os.bg[&12],
            "born into the band before its parent's adoption: left there"
        );
        // Negative control: a grandchild from before 10's demotion, in the band on its own, stays.
        let mut t = table(&[parent]);
        let mut os = fake_for(&t);
        let mut led = Ledger::default();
        led.reconcile(&mut t, Mode::Armed, true, NOW_US, &mut os, &mut |_, _| {});
        let old = kid(12, 11, NOW_US - 5_000_000);
        let mut t = table(&[t.procs[0], child, old]);
        os.ids.insert(11, (child.start_us, 501));
        os.ids.insert(12, (old.start_us, 501));
        os.bg.extend([(11, true), (12, true)]);
        led.reconcile(&mut t, Mode::Armed, true, later, &mut os, &mut |_, _| {});
        t.procs[0].lad.cpu_on = false;
        led.reconcile(&mut t, Mode::Armed, true, later, &mut os, &mut |_, _| {});
        t.procs[1].lad.swarm_on = false;
        led.reconcile(&mut t, Mode::Armed, true, later, &mut os, &mut |_, _| {});
        assert!(led.is_empty() && !os.bg[&11] && os.bg[&12] && !os.calls.contains(&(12, false)));
    }
}
