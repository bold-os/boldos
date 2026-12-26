//! The words of the daemon's log lines: a victim's reason and rule, and the lines of the demotion ledger's acts.

use crate::buf::Buf;
use crate::decide::{self, Engine, LastKill, Level, LrPick, Sys, Why};
use crate::demote;
use crate::hints::{self, Policy};
use crate::ladder;
use crate::log::{Log, Victim, TIER_NORMAL};
use crate::rules::Rules;
use crate::table::{Proc, Table};
use crate::world::World;
use std::fmt::Write as _;

/// Where a victim's log line comes from. `rule`: the log's `rule` field (which rule or policy entry chose it).
pub fn victim_of<'a>(p: &Proc, path: &'a [u8], window_s: u64, rule: &'a str) -> Victim<'a> {
    let per_min = if window_s > 0 {
        p.growth
            .saturating_mul(60)
            .checked_div(i64::try_from(window_s).unwrap_or(1).max(1))
            .unwrap_or(0)
    } else {
        0
    };
    Victim {
        pid: p.pid,
        start_us: p.start_us,
        uid: p.uid,
        path,
        tree_fp: p.tree_fp,
        growth_mb_min: per_min >> 20,
        tier: TIER_NORMAL,
        pgid: p.pgid,
        rule,
    }
}

/// "avail N % (gate G %)": the percent act, critical and clear read (`Sys::avail_pct`) and the one the runaway gate
/// reads (`Sys::gate_avail_pct`). They differ (the gate may count the page count, `decide::gate_pct`), and a reason that
/// showed only the first made a runaway at "avail 62 %" look like a broken gate (2026-12-14).
pub fn avail_why<const N: usize>(b: &mut Buf<N>, s: &Sys) {
    let _ = write!(b, "avail {} % (gate {} %)", s.avail_pct, s.gate_avail_pct);
}

pub fn reason_for<const N: usize>(b: &mut Buf<N>, why: Why, level: Level, s: &Sys, p: &Proc) {
    b.clear();
    let _ = write!(b, "{}: level {}, ", why.name(), level.name());
    avail_why(b, s);
    let _ = write!(
        b,
        ", kernel {}, swap headroom {}, tree {} MB, growth {} MB last window, \
         streak {}, cpu {} milli-cores, writes {} MB/s, free {} MB",
        s.kernel_level,
        s.swap_headroom,
        p.tree_fp >> 20,
        p.growth >> 20,
        p.streak,
        p.cpu_milli,
        p.write_rate >> 20,
        s.free_mb
    );
}

/// The last-resort trigger's cause and the time to a full VM volume, appended to a reason.
pub fn lr_why<const N: usize>(b: &mut Buf<N>, e: &Engine) {
    let _ = write!(
        b,
        "; trigger: {}",
        e.lr_cause.map_or("none", decide::LastResortCause::name)
    );
    match e.lr_ttf_ms {
        Some(ms) => {
            let _ = write!(
                b,
                ", VM volume full in {} s at the swap growth rate",
                ms.checked_div(1000).unwrap_or(0)
            );
        }
        None => {
            let _ = write!(b, ", swap not growing");
        }
    }
}

/// Why the last-resort tier may act now (the 10 s gap, or the short gap and its evidence), appended to a reason.
/// Call it before `note_last_resort`: it reads the previous kill.
pub fn lr_gap_why<const N: usize>(b: &mut Buf<N>, e: &Engine, s: &Sys, now: u64) {
    let long = |b: &mut Buf<N>, at_ms: u64| {
        let _ = write!(
            b,
            "; gap: {} s since the last kill ({} ms ago)",
            decide::LR_GAP_MS / 1000,
            now.saturating_sub(at_ms)
        );
    };
    match e.last_kill() {
        LastKill::None => {
            let _ = write!(b, "; gap: the first kill of the tier");
        }
        LastKill::Would { at_ms } => {
            long(b, at_ms);
            let _ = write!(b, ", a would-kill (no short gap)");
        }
        LastKill::Armed {
            at_ms,
            relief: Some(r),
            ..
        } => {
            long(b, at_ms);
            let _ = write!(b, ", which relieved it: {}", r.name());
        }
        LastKill::Armed {
            at_ms,
            base,
            relief: None,
        } if e.last_resort_fast(now) && now < at_ms.saturating_add(decide::LR_GAP_MS) => {
            let _ = write!(
                b,
                "; gap: short ({} ms): the kill {} ms ago did not relieve it (kernel {} then, {} now; \
                 avail {} % then, {} % now; swap used {} MB then, {} MB now)",
                decide::LR_FAST_GAP_MS,
                now.saturating_sub(at_ms),
                base.kernel_level,
                s.kernel_level,
                base.avail_pct,
                s.avail_pct,
                base.swap_used >> 20,
                s.swap_used >> 20
            );
        }
        LastKill::Armed { at_ms, .. } => {
            long(b, at_ms);
            let _ = write!(b, ", which did not relieve it");
        }
    }
}

/// The grower `g` that the last-resort order puts before the role uids (`decide::last_resort_grower`), appended to a
/// reason. `taken`: it is the victim, and the role uids hold `role` bytes. Else (`decide::GROWER_FIRST` is off) the line
/// only names it. `path`: its executable.
pub fn lr_grower_why<const N: usize>(
    b: &mut Buf<N>,
    t: &Table,
    g: &LrPick,
    path: &[u8],
    role: u64,
    taken: bool,
) {
    let Some(p) = t.get(g.row) else { return };
    if taken {
        let _ = write!(
            b,
            "; before the role uids, which hold {} MB together",
            role >> 20
        );
    } else {
        // Cut: a long name must not push the rest out of the line.
        let name = std::str::from_utf8(crate::rules::basename(path)).unwrap_or("?");
        let _ = write!(
            b,
            "; log only: pid {} ({name:.40}, uid {}) would go first",
            p.pid, p.uid
        );
    }
    let ((grew, ms), holds) = match g.group {
        Some(_) => (p.group_reads.net(), "its process group holds"),
        None => (p.reads.net(), "it holds"),
    };
    let _ = write!(
        b,
        ": {holds} {} MB and grew {} MB in {} s, and the role uids did not grow",
        g.group.map_or(p.lr_fp, |g| g.total) >> 20,
        grew >> 20,
        ms / 1000
    );
}

/// The log's `rule` for a victim: the rule's name, or `tier:<name>` / `pid:<name>` for a policy target.
pub fn rule_of<'a, const N: usize>(
    b: &'a mut Buf<N>,
    why: Why,
    p: &Proc,
    pol: Option<&Policy>,
) -> &'a str {
    b.clear();
    let line = pol.and_then(|pol| p.pid_line(pol));
    let tier = pol.and_then(|pol| p.tier(pol));
    match (why, line, tier) {
        (Why::Policy, Some(l), _) => {
            let _ = write!(b, "pid:{}", l.name);
        }
        (Why::Policy, None, Some(t)) => {
            let _ = write!(b, "tier:{}", t.name);
        }
        _ => {
            b.push(why.name().as_bytes());
        }
    }
    b.as_str()
}

/// What a kill of the demotion rules' last step adds to its reason: how long the rule saw it, and the line.
pub fn ladder_why<const N: usize>(
    b: &mut Buf<N>,
    why: Why,
    p: &Proc,
    r: &Rules,
    sys: &Sys,
    thermal_heavy: bool,
    host: crate::host::Effects,
) {
    match why {
        Why::CpuSpin => {
            let _ = write!(
                b,
                "; demoted first, still at {} milli-cores of own cpu over the last window with little I/O, stuck {} s \
                 (line {} %, mode {}{})",
                p.spin_milli,
                p.lad.cpu.spun_ms() / 1000,
                r.cpu_spin.pct,
                r.cpu_spin.mode.name(),
                if thermal_heavy { ", thermal pressure heavy or worse" } else { "" }
            );
            if host.busy {
                let _ = write!(
                    b,
                    "; host hint: host {}",
                    if host.overloaded {
                        "overloaded"
                    } else {
                        "busy"
                    }
                );
            }
        }
        Why::IoHog => {
            let _ = write!(
                b,
                "; demoted first, still at {} MB/s of disk I/O for {} s (line {} MB/s)",
                p.lad.io_rate >> 20,
                p.lad.io.spun_ms() / 1000,
                r.io_hog.mb_s
            );
        }
        Why::DiskFill => {
            let _ = write!(
                b,
                "; demoted first, {} MB written at {} MB/s or more; free {} MB is under {} MB",
                p.lad.fill_bytes >> 20,
                r.disk_fill.min_write_mb_s,
                sys.free_mb,
                r.disk_fill.kill_below_mb
            );
        }
        _ => {}
    }
}

/// What a policy kill adds to its reason: the tier, ranks, unit and level.
pub fn policy_why<const N: usize>(b: &mut Buf<N>, p: &Proc, pol: Option<&Policy>) {
    let Some(pol) = pol else { return };
    let Some(t) = p.tier(pol) else { return };
    let line = p.pid_line(pol);
    let _ = write!(
        b,
        "; policy tier {} (rank {}, level {}), {}",
        t.name,
        t.rank,
        match t.at {
            hints::At::Act => "act",
            hints::At::Critical => "critical",
            hints::At::Never => "none",
        },
        match line {
            Some(_) => "named by a pid line",
            None => "matched by its executable",
        }
    );
    if let Some(l) = line {
        let _ = write!(
            b,
            " {} (rank {}, unit {})",
            l.name,
            l.rank,
            if l.unit == hints::Unit::Group {
                "group"
            } else {
                "process"
            }
        );
    }
}

/// What a demotion adds to its reason, per rule that holds it.
fn demote_why<const N: usize>(
    b: &mut Buf<N>,
    kinds: u8,
    p: &Proc,
    t: &Table,
    i: usize,
    r: &Rules,
    sw: &demote::Swarm,
) {
    if kinds & ladder::K_CPU != 0 {
        let _ = write!(
            b,
            "; cpu-stuck: {} milli-cores of own cpu with little I/O for {} s (line {} %, demote after {} s)",
            p.spin_milli,
            p.lad.cpu.spun_ms() / 1000,
            r.cpu_spin.pct,
            r.cpu_spin.demote_after_s
        );
    }
    if kinds & ladder::K_IO != 0 {
        let _ = write!(
            b,
            "; io-hog: {} MB/s for {} s (line {} MB/s)",
            p.lad.io_rate >> 20,
            p.lad.io.spun_ms() / 1000,
            r.io_hog.mb_s
        );
    }
    if kinds & ladder::K_FILL != 0 {
        let _ = write!(
            b,
            "; disk-fill: {} MB written at {} MB/s (under {} MB free)",
            p.lad.fill_bytes >> 20,
            p.lad.fill_rate >> 20,
            r.disk_fill.demote_below_mb
        );
    }
    if kinds & ladder::K_SWARM != 0 {
        let root = t.get(demote::unit_root(t, i)).copied().unwrap_or(*p);
        let _ = write!(
            b,
            "; cpu-swarm: its unit (root pid {}) holds {} milli-cores with its children; load {:.1}, host busy {} %",
            root.pid,
            root.lad.unit_milli,
            sw.load1,
            sw.busy_pct.unwrap_or(0)
        );
    }
}

/// The most acts one poll makes (the daemon's `acts` vector has exactly this capacity and never grows).
pub const MAX_ACTS: usize = demote::MAX_LEDGER + 4 * demote::MAX_ACTIONS;

/// One log line per act of the demotion ledger (`crate::demote::Act`): `demote`, `would-demote`, `skip`, and `lift`
/// (`lift_ev`: `demote-restore` for the lifts at start). Each carries `"kinds"` (the rules that hold it) before
/// `reason`; `rule` is the first of them. The children recorded because they inherited a demotion at fork
/// (`Act::Adopt`) get one `demote-inherited` line per group instead (`log_inherited`; 2026-12-13: the test Mac logged about
/// 140 such lines in 2.5 min).
#[allow(clippy::too_many_arguments)]
pub fn log_acts(
    log: &mut Log,
    world: &mut World,
    acts: &[demote::Act],
    t: &Table,
    r: &Rules,
    sw: &demote::Swarm,
    gs: &crate::guests::State,
    now: u64,
    lift_ev: &'static str,
) {
    use demote::Act;
    let mut reason: Buf<512> = Buf::default();
    let mut tail: Buf<256> = Buf::default();
    let window_s = r.thresholds.runaway_window_s;
    log_inherited(log, world, acts, t, r, now);
    let at = |row: Option<usize>| row.and_then(|i| t.get(i)).copied();
    for a in acts {
        reason.clear();
        tail.clear();
        let (ev, kinds, p): (&'static str, u8, Option<Proc>) = match *a {
            Act::Adopt { .. } => continue,
            Act::Demote { row, kinds } | Act::WouldDemote { row, kinds } => {
                let (ev, what) = if matches!(a, Act::Demote { .. }) {
                    ("demote", "moved into the background band (PRIO_DARWIN_BG: lowest CPU priority, efficiency cores, throttled I/O)")
                } else {
                    (
                        "would-demote",
                        "dry run: would move it into the background band",
                    )
                };
                reason.push(what.as_bytes());
                let p = at(Some(row));
                if let Some(p) = p {
                    demote_why(&mut reason, kinds, &p, t, row, r, sw);
                    if kinds & ladder::K_GUEST != 0 {
                        gs.why(&mut reason, p.pid, p.start_us, sw.load1, sw.busy_pct);
                    }
                }
                (ev, kinds, p)
            }
            Act::Skip {
                row,
                kinds,
                why,
                errno,
            } => {
                let _ = write!(reason, "not demoted: {why}");
                if errno != 0 {
                    let _ = write!(reason, " (errno {errno})");
                }
                ("skip", kinds, at(Some(row)))
            }
            Act::Lift {
                e,
                row,
                kids,
                why,
                errno,
            } => {
                let _ = write!(
                    reason,
                    "lifted out of the background band: {}",
                    match why {
                        demote::LiftWhy::Clear => "no rule holds it now",
                        demote::LiftWhy::DryRun => "the mode is dry run",
                        demote::LiftWhy::Restore => "a demotion of an earlier lifeboat",
                    }
                );
                if kids > 0 {
                    let _ = write!(
                        reason,
                        "; with {kids} descendants born into the background after the demotion"
                    );
                }
                if let Some(e) = errno {
                    let _ = write!(reason, "; setpriority failed: errno {e}");
                }
                (lift_ev, e.kinds, at(row))
            }
            Act::Orphan {
                row,
                under,
                errno,
                kept,
            } => {
                let _ = write!(
                    reason,
                    "lifted out of the background band: born into it under demoted pid {}, which exited",
                    under.pid
                );
                if let Some(e) = errno {
                    let _ = write!(
                        reason,
                        "; setpriority failed: errno {e}{}",
                        if kept {
                            "; kept in the ledger and tried again"
                        } else {
                            "; the ledger is full, so it is not tried again"
                        }
                    );
                }
                ("lift", under.kinds, at(Some(row)))
            }
        };
        tail.push(b",\"kinds\":\"");
        ladder::write_kinds(&mut tail, kinds);
        tail.push(b"\"");
        if let Some(p) = p.filter(|p| p.guest) {
            gs.write_tail(&mut tail, p.pid, p.start_us);
        }
        let rule = ladder::kind_name(ladder::first_kind(kinds));
        let (pid, start_us, uid, pgid) = match (*a, p) {
            (_, Some(p)) => (p.pid, p.start_us, p.uid, p.pgid),
            (Act::Lift { e, .. }, None) => (e.pid, e.start_us, e.uid, e.pgid),
            _ => continue,
        };
        let path = world.path_of(pid);
        let v = match p {
            Some(p) => victim_of(&p, path, window_s, rule),
            None => Victim {
                pid,
                start_us,
                uid,
                path,
                tree_fp: 0,
                growth_mb_min: 0,
                tier: TIER_NORMAL,
                pgid,
                rule,
            },
        };
        log.event_with(
            ev,
            r.mode,
            now,
            Some(&v),
            None,
            reason.as_str(),
            tail.bytes(),
        );
    }
}

/// The group an inherited demotion belongs to: its swarm unit's root for a swarm hold (every member of a unit is one
/// group, whichever member it was born under), else the demoted process it was born under. (pid, start).
fn inherited_key(a: &demote::Act, t: &Table) -> Option<(i32, u64)> {
    let demote::Act::Adopt { row, kinds, under } = *a else {
        return None;
    };
    if kinds & ladder::K_SWARM != 0 {
        if let Some(p) = t.get(demote::unit_root(t, row)) {
            return Some((p.pid, p.start_us));
        }
    }
    Some((under.pid, under.start_us))
}

/// One `demote-inherited` line per group of `Act::Adopt` (`inherited_key`), in the order of each group's first act:
/// the group's process (`pid`), `count`, the union of `kinds`, and the first 16 pids in `reason`. The ledger entries
/// are unchanged; only the log is summed. Each act's key (a unit-root walk) is computed once into a fixed array on the
/// stack, and a reported act is marked, so the work is O(acts × groups) comparisons, with no allocation.
fn log_inherited(
    log: &mut Log,
    world: &mut World,
    acts: &[demote::Act],
    t: &Table,
    r: &Rules,
    now: u64,
) {
    use demote::Act;
    const LIST: usize = 16;
    let mut reason: Buf<512> = Buf::default();
    let mut tail: Buf<128> = Buf::default();
    let mut keys: [Option<(i32, u64)>; MAX_ACTS] = [None; MAX_ACTS];
    for (k, a) in keys.iter_mut().zip(acts) {
        *k = inherited_key(a, t);
    }
    let mut done = [false; MAX_ACTS];
    for (i, a) in acts.iter().enumerate().take(MAX_ACTS) {
        let Some(key) = keys.get(i).copied().flatten() else {
            continue;
        };
        if done.get(i).copied().unwrap_or(true) {
            continue;
        }
        let Act::Adopt { under, .. } = *a else {
            continue;
        };
        reason.clear();
        tail.clear();
        let (mut n, mut kinds) = (0usize, 0u8);
        let _ = write!(
            reason,
            "recorded with no call: already in the background band, inherited at fork from demoted pid {}; pids",
            under.pid
        );
        for (j, b) in acts.iter().enumerate().take(MAX_ACTS).skip(i) {
            if keys.get(j).copied().flatten() != Some(key) {
                continue;
            }
            if let Some(d) = done.get_mut(j) {
                *d = true;
            }
            let Act::Adopt { row, kinds: k, .. } = *b else {
                continue;
            };
            kinds |= k;
            if n < LIST {
                let pid = t.get(row).map_or(0, |p| p.pid);
                let _ = write!(reason, "{}{pid}", if n == 0 { " " } else { ", " });
            }
            n = n.saturating_add(1);
        }
        if n > LIST {
            let _ = write!(reason, " and {} more", n.saturating_sub(LIST));
        }
        log.note_inherited(n);
        tail.push(b",\"kinds\":\"");
        ladder::write_kinds(&mut tail, kinds);
        let _ = write!(tail, "\",\"count\":{n}");
        let rule = ladder::kind_name(ladder::first_kind(kinds));
        let row = t
            .find(key.0)
            .filter(|&j| t.get(j).is_some_and(|p| p.start_us == key.1));
        let p = row.and_then(|j| t.get(j)).copied();
        let path = world.path_of(key.0);
        let v = match p {
            Some(p) => victim_of(&p, path, r.thresholds.runaway_window_s, rule),
            None => Victim {
                pid: under.pid,
                start_us: under.start_us,
                uid: under.uid,
                path,
                tree_fp: 0,
                growth_mb_min: 0,
                tier: TIER_NORMAL,
                pgid: under.pgid,
                rule,
            },
        };
        log.event_with(
            "demote-inherited",
            r.mode,
            now,
            Some(&v),
            None,
            reason.as_str(),
            tail.bytes(),
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::decide::LrBase;
    use crate::rules;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lifeboat-d-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Kernel level 4, swap stuck with no headroom (the choke run 2 state on a 16 GB box).
    fn choked_sys() -> Sys {
        Sys {
            avail_pct: 27,
            gate_avail_pct: 5,
            level_pct: Some(27),
            vm_avail_pct: Some(5),
            kernel_level: 4,
            swap_headroom: false,
            swap_used: 6 << 30,
            vm_free_mb: 1_500,
            reserve_released: false,
            thrash: false,
            swapin_delta: None,
            swapout_delta: None,
            free_mb: 1_500,
            ballast: decide::Ballast::Present,
            load1: 1.0,
            ncpu: 8,
            mem_bytes: 16 << 30,
        }
    }

    #[test]
    fn a_reason_that_names_the_level_also_names_the_gate_percent() {
        // The owner's Mac 2026-12-14: avail 62 % (the level) while the runaway gate read 21 % (the page count).
        let s = Sys {
            avail_pct: 62,
            gate_avail_pct: 21,
            kernel_level: 1,
            swap_headroom: true,
            free_mb: 9_000,
            ..choked_sys()
        };
        let p = Proc {
            tree_fp: 13 << 30,
            growth: 2 << 30,
            streak: 3,
            ..Proc::default()
        };
        let mut b: Buf<512> = Buf::default();
        reason_for(&mut b, Why::Runaway, Level::Normal, &s, &p);
        assert_eq!(
            b.as_str(),
            "runaway: level normal, avail 62 % (gate 21 %), kernel 1, swap headroom true, tree 13312 MB, growth \
             2048 MB last window, streak 3, cpu 0 milli-cores, writes 0 MB/s, free 9000 MB"
        );
        b.clear();
        avail_why(&mut b, &s);
        assert_eq!(b.as_str(), "avail 62 % (gate 21 %)");
    }

    #[test]
    fn the_last_resort_reason_says_which_gap_let_it_act_and_why() {
        let th = rules::Thresholds::default();
        let s = choked_sys();
        let mut e = Engine::default();
        let mut b: Buf<512> = Buf::default();
        assert!(e.last_resort_step(1, &s, &th));
        lr_gap_why(&mut b, &e, &s, 1);
        assert_eq!(b.as_str(), "; gap: the first kill of the tier");
        e.note_last_resort(1, Some(LrBase::of(&s, &th)));
        assert!(e.last_resort_step(2_001, &s, &th));
        b.clear();
        lr_gap_why(&mut b, &e, &s, 2_001);
        assert_eq!(
            b.as_str(),
            "; gap: short (2000 ms): the kill 2000 ms ago did not relieve it (kernel 4 then, 4 now; avail 27 % \
             then, 27 % now; swap used 6144 MB then, 6144 MB now)"
        );
        // Relief at the next poll: the reason names it when the 10 s gap lets the tier act.
        let mut f = Engine::default();
        f.last_resort_step(1, &s, &th);
        f.note_last_resort(1, Some(LrBase::of(&s, &th)));
        f.last_resort_step(
            2_001,
            &Sys {
                kernel_level: 2,
                ..s
            },
            &th,
        );
        assert!(f.last_resort_step(10_001, &s, &th));
        b.clear();
        lr_gap_why(&mut b, &f, &s, 10_001);
        assert_eq!(
            b.as_str(),
            "; gap: 10 s since the last kill (10000 ms ago), which relieved it: the kernel level fell"
        );
    }

    #[test]
    fn inherited_demotions_are_one_line_per_unit_and_the_ledger_count_is_unchanged() {
        use demote::{Act, Entry};
        use ladder::{K_CPU, K_SWARM};
        let row = |pid: i32, ppid: i32| Proc {
            pid,
            ppid,
            pgid: 100,
            uid: 501,
            start_us: 1_797_000_000_000_000 + pid as u64,
            stat: 2,
            scoped: true,
            ..Proc::default()
        };
        // A swarm unit: root 100, child 101 (demoted), and 20 grandchildren born into the band under 100 or 101;
        // another process 200 demoted by the CPU ladder, with one child born under it.
        let mut rows = vec![row(100, 1), row(101, 100), row(200, 1), row(201, 200)];
        rows.extend((0..20).map(|k| row(300 + k, if k % 2 == 0 { 100 } else { 101 })));
        let t = crate::table::tests::table(&rows);
        let entry = |p: &Proc, kinds: u8| Entry {
            pid: p.pid,
            start_us: p.start_us,
            uid: p.uid,
            kinds,
            at_us: 1,
            pgid: p.pgid,
            hold: demote::Hold::InBand,
        };
        let mut acts = vec![
            Act::Demote {
                row: 0,
                kinds: K_SWARM,
            },
            Act::Demote {
                row: 1,
                kinds: K_SWARM,
            },
        ];
        for i in 4..rows.len() {
            let under = if rows[i].ppid == 100 {
                &rows[0]
            } else {
                &rows[1]
            };
            acts.push(Act::Adopt {
                row: i,
                kinds: K_SWARM,
                under: entry(under, K_SWARM),
            });
        }
        acts.push(Act::Adopt {
            row: 3,
            kinds: K_CPU,
            under: entry(&rows[2], K_CPU),
        });
        let d = scratch("inherited");
        let mut log = Log::new(&d);
        let mut world = World::new();
        let r = Rules::default();
        log_acts(
            &mut log,
            &mut world,
            &acts,
            &t,
            &r,
            &demote::Swarm::default(),
            &crate::guests::State::default(),
            5,
            "lift",
        );
        let text = std::fs::read_to_string(d.join("lifeboat.jsonl")).unwrap();
        let lines: Vec<bold_proto::json::Value> = text
            .lines()
            .map(|l| bold_proto::json::parse(l).unwrap())
            .collect();
        let of = |ev: &str| {
            lines
                .iter()
                .filter(|l| l.str_of("ev").as_deref() == Some(ev))
                .collect::<Vec<_>>()
        };
        // The two real demotions keep their own lines; the 21 inherited ones are two lines: the unit (its root,
        // whichever member they were born under) and the CPU ladder's parent.
        assert_eq!(of("demote").len(), 2, "{text}");
        let inh = of("demote-inherited");
        assert_eq!(inh.len(), 2, "{text}");
        assert_eq!(inh[0].num_of("pid"), Some(100.0));
        assert_eq!(inh[0].num_of("count"), Some(20.0));
        assert_eq!(inh[0].str_of("kinds").as_deref(), Some("cpu-swarm"));
        let reason = inh[0].str_of("reason").unwrap();
        assert!(
            reason.contains("pids 300, 301,") && reason.ends_with(" and 4 more"),
            "{reason}"
        );
        assert_eq!(inh[1].num_of("pid"), Some(200.0));
        assert_eq!(inh[1].num_of("count"), Some(1.0));
        assert_eq!(log.counts.inherited, 21);
        assert_eq!(
            log.counts.demotes, 2,
            "an inherited demotion is not a demote line"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
