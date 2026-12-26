//! Fixtures for the ledger core. The numbers are arbitrary on purpose, and one tick is one microsecond (`HZ`), so a
//! prototype figure of "50e6" reads as 50 seconds. Each "not charged" case sits beside the same case charged once the
//! one blocking fact flips. Every window a test closes is checked against the row identity, exactly, in ticks.
use super::*;
use crate::books::KERNEL_NAME;
use std::collections::BTreeMap;
use std::collections::HashSet;

const HZ: u64 = 1_000_000;
const T0: u64 = 1_797_600_000_000;
/// Process start times are microseconds since the epoch.
const S0: u64 = T0 * 1000;

fn secs(s: u64) -> u64 {
    s * HZ
}
fn host(busy_cs: u32) -> HostTicks {
    HostTicks {
        user: busy_cs,
        system: 0,
        idle: 90_000_000,
        nice: 0,
    }
}
fn sweep_at(ms: u64, busy_cs: u32, clock: Clock, coals: &[(Cid, u64)]) -> Sweep {
    Sweep {
        ts_ms: ms,
        host_a: host(busy_cs),
        host_b: host(busy_cs),
        clock,
        coals: coals
            .iter()
            .map(|(id, ticks)| CoalReading {
                id: *id,
                ticks: *ticks,
            })
            .collect(),
    }
}
/// A process that started `born_s` seconds before `T0`, with its rusage in seconds.
fn proc(pid: i32, ppid: i32, born_s: u64, cid: Cid, own_s: u64, kids_s: u64, name: &str) -> Proc {
    Proc {
        pid,
        ppid,
        start_us: S0 - born_s * 1_000_000,
        cid,
        read: ProcRead::Read,
        own: secs(own_s),
        kids: secs(kids_s),
        name: name.to_string(),
    }
}
fn unread(pid: i32, ppid: i32, born_s: u64, cid: Cid, name: &str) -> Proc {
    Proc {
        read: ProcRead::Unread,
        own: 0,
        kids: 0,
        ..proc(pid, ppid, born_s, cid, 0, 0, name)
    }
}
fn pass_at(n: u64, busy_cs: u32, coals: &[(Cid, u64)], procs: Vec<Proc>) -> Pass {
    Pass {
        sweep: sweep_at(T0 + n * 300_000, busy_cs, Clock::Eqos, coals),
        procs,
    }
}
fn ledger() -> Ledger {
    Ledger::new(HZ, 3_000_000)
}
/// Run passes in order; every closed window must satisfy the identity exactly.
fn run(passes: &[Pass]) -> Vec<Option<Window>> {
    let mut l = ledger();
    passes
        .iter()
        .map(|p| {
            let w = l.pass(p).window;
            if let Some(w) = &w {
                assert_eq!(w.book.identity_gap(), 0, "the row identity: {w:?}");
            }
            w
        })
        .collect()
}
fn map(kv: &[(&str, u64)]) -> BTreeMap<String, u64> {
    kv.iter().map(|(k, v)| (k.to_string(), secs(*v))).collect()
}

#[test]
fn a_fork_storm_is_charged_to_the_parent_that_forks_it_and_a_child_it_already_charged_is_not_charged_again(
) {
    // P is old, has run 10 s and reaped nothing. C is its child (born 10 s ago), seen at A with 2 s of CPU.
    let p0 = proc(100, 1, 1000, 500, 10, 0, "storm");
    let c0 = proc(101, 100, 10, 500, 2, 0, "child");
    // B: P ran 30 s more and reaped 25 s of children: C (2 s seen at A, 3 s more before it died) and 20 s of children that
    // lived and died between the two passes. The coalition grew by the same 53 s. Busy 55 s.
    let b = |coals: &[(Cid, u64)]| {
        pass_at(
            1,
            1_000_000 + 5_500,
            coals,
            vec![proc(100, 1, 1000, 500, 40, 25, "storm")],
        )
    };
    let w = run(&[
        pass_at(0, 1_000_000, &[(500, secs(12))], vec![p0.clone(), c0]),
        b(&[(500, secs(65))]),
    ]);
    let seen = w[1].as_ref().unwrap();
    assert_eq!(
        seen.book.by,
        map(&[("storm", 53)]),
        "30 own + 25 reaped, less the 2 s already charged to C"
    );
    assert!(seen.book.ex.is_empty());
    assert_eq!(seen.book.over, 0);
    assert_eq!(seen.book.kern, secs(2) as i64, "busy 55 - coalition 53");
    // Flip: C was born after A, so all 5 s of it are new, and the coalition grew by them.
    let w = run(&[
        pass_at(0, 1_000_000, &[(500, secs(10))], vec![p0.clone()]),
        b(&[(500, secs(65))]),
    ]);
    assert_eq!(w[1].as_ref().unwrap().book.by, map(&[("storm", 55)]));
    assert_eq!(w[1].as_ref().unwrap().book.over, 0);
}

#[test]
fn the_coalition_frame_kernel_task_takes_coalition_1_an_orphan_lands_in_ex_a_window_late_a_late_child_is_netted(
) {
    // Coalition 1 has launchd (read as root, so its rusage is known) and kernel_task (pid 0: not in the table, no rusage).
    let launchd = |own: u64| proc(1, 0, 100_000, 1, own, 0, "launchd");
    let job = |own: u64| proc(200, 1, 5000, 600, own, 0, "jobd");
    let pass = |n: u64, busy: u32, c1: u64, c600: u64, l: u64, j: u64| {
        pass_at(
            n,
            busy,
            &[(1, secs(c1)), (600, secs(c600))],
            vec![launchd(l), job(j)],
        )
    };
    let a = pass(0, 1_000_000, 1000, 50, 500, 50);
    // B: coalition 1 grew 25 s, launchd 1 s of it. The job's coalition grew 8 s, its live member 5 s: 3 s of orphans that launchd
    // reaped. Busy 35 s.
    let b = pass(1, 1_000_000 + 3_500, 1025, 58, 501, 55);
    let c = |j: u64| pass(2, 1_000_000 + 3_500 + 3_700, 1050, 68, 502, j);

    let w = run(&[a.clone(), b.clone(), c(65)]);
    let (wb, wc) = (w[1].as_ref().unwrap(), w[2].as_ref().unwrap());
    assert_eq!(
        wb.book.by,
        map(&[("kernel_task", 24), ("launchd", 1), ("jobd", 5)])
    );
    assert!(wb.book.ex.is_empty(), "held one window");
    assert_eq!((wb.book.held, wb.book.held_in), (secs(3), 0));
    assert_eq!(wb.book.kern, secs(2) as i64);
    assert_eq!(
        wb.book.co,
        map(&[("kernel_task + launchd", 25), ("jobd", 8)])
    );
    assert_eq!(
        wc.book.ex,
        map(&[("jobd", 3)]),
        "nothing claimed it back: exited processes"
    );
    assert_eq!(
        (wc.book.held, wc.book.held_in, wc.book.over),
        (0, secs(3), 0)
    );
    // Flip: the 3 s were a child's tail that reached the job's counter late; the overshoot claims it back.
    let w = run(&[a.clone(), b.clone(), c(68)]);
    let late = w[2].as_ref().unwrap();
    assert!(late.book.ex.is_empty());
    assert_eq!(late.book.over, 0);
    // An overshoot beyond what was held is `over`, and kern is net of it.
    let w = run(&[a.clone(), b.clone(), c(70)]);
    let beyond = w[2].as_ref().unwrap();
    assert_eq!(beyond.book.over, secs(2));
    assert_eq!(
        beyond.book.kern,
        secs(37) as i64 - secs(35) as i64 - secs(2) as i64
    );
    // The counters switched clocks: they jump, so no window until a new baseline.
    let with = |p: &Pass, clock| Pass {
        sweep: Sweep {
            clock,
            ..p.sweep.clone()
        },
        procs: p.procs.clone(),
    };
    let mut l = ledger();
    assert!(l.pass(&a).window.is_none());
    let sw = l.pass(&with(&b, Clock::Ledger));
    assert_eq!((sw.window.is_none(), sw.restart), (true, Some(Why::Clock)));
    let after = l.pass(&with(&c(65), Clock::Ledger));
    assert_eq!(after.restart, None);
    assert_eq!(
        after.window.unwrap().book.co,
        map(&[("kernel_task + launchd", 25), ("jobd", 10)])
    );
}

#[test]
fn a_coalition_that_exits_between_passes_keeps_the_cpu_up_to_its_last_sweep() {
    let job = proc(300, 1, 5000, 700, 5, 0, "jobd");
    let first = pass_at(0, 1_000_000, &[(700, secs(10))], vec![job]);
    // A sweep 10 s in sees the coalition at 14 s; it is reaped before the pass 30 s in.
    let mid = sweep_at(T0 + 10_000, 1_000_400, Clock::Eqos, &[(700, secs(14))]);
    let last = |n: u64, busy: u32| Pass {
        sweep: sweep_at(T0 + n * 30_000, busy, Clock::Eqos, &[]),
        procs: vec![],
    };
    let mut l = ledger();
    l.pass(&first);
    assert_eq!(l.sweep(&mid), None);
    let w1 = l.pass(&last(1, 1_000_500)).window.unwrap();
    assert_eq!(
        w1.book.co,
        map(&[("jobd", 4)]),
        "its 4 s are charged, under the name it had"
    );
    assert_eq!((w1.book.held, w1.co_gone), (secs(4), 1));
    assert_eq!(w1.book.kern, secs(1) as i64);
    assert_eq!(w1.book.identity_gap(), 0);
    let w2 = l.pass(&last(2, 1_000_800)).window.unwrap();
    assert_eq!(
        w2.book.ex,
        map(&[("jobd", 4)]),
        "booked as exited CPU a window later"
    );
    assert_eq!(w2.book.identity_gap(), 0);
    // Flip: with no sweep between the passes, the coalition is gone at the pass and its 4 s are nobody's: kern.
    let mut l = ledger();
    l.pass(&first);
    let w = l.pass(&last(1, 1_000_500)).window.unwrap();
    assert!(w.book.co.is_empty() && w.book.held == 0);
    assert_eq!(w.book.kern, secs(5) as i64);
}

#[test]
fn a_new_coalition_counts_all_of_its_cpu_and_an_older_one_seen_late_counts_nothing_before_that() {
    let first = pass_at(0, 1_000_000, &[(10, secs(1)), (20, secs(1))], vec![]);
    // 25 is above the largest id seen (20): created since, so its whole total is new. 15 is below it: an older coalition that
    // was not read before, so it is a baseline only.
    let mid = sweep_at(
        T0 + 5_000,
        1_000_100,
        Clock::Eqos,
        &[(10, secs(1)), (20, secs(2)), (25, secs(3)), (15, secs(7))],
    );
    let last = pass_at(
        1,
        1_000_400,
        &[(10, secs(2)), (20, secs(2)), (25, secs(4)), (15, secs(9))],
        vec![],
    );
    let mut l = ledger();
    l.pass(&first);
    l.sweep(&mid);
    let w = l.pass(&last).window.unwrap();
    // 10: 1 s. 20: 1 s. 25: 3 s at its first sweep, 1 s more. 15: 2 s after its baseline.
    assert_eq!(w.book.co.values().sum::<u64>(), secs(1 + 1 + 4 + 2));
    assert_eq!((w.co_new, w.ids_issued), (1, 5));
    assert_eq!(w.book.identity_gap(), 0);
}

#[test]
fn a_counter_that_goes_down_counts_nothing_and_is_reported() {
    let first = pass_at(0, 1_000_000, &[(40, secs(10))], vec![]);
    let mid = sweep_at(T0 + 5_000, 1_000_100, Clock::Eqos, &[(40, secs(8))]);
    let last = pass_at(1, 1_000_300, &[(40, secs(9))], vec![]);
    let mut l = ledger();
    l.pass(&first);
    l.sweep(&mid);
    let w = l.pass(&last).window.unwrap();
    assert_eq!(
        w.book.co.values().sum::<u64>(),
        secs(1),
        "the drop counts 0, then 8 -> 9 is 1 s"
    );
    assert_eq!(w.shrink, 1);
    // Flip: the same counters going up count in full and report no shrink.
    let mid_up = sweep_at(T0 + 5_000, 1_000_100, Clock::Eqos, &[(40, secs(11))]);
    let last_up = pass_at(1, 1_000_300, &[(40, secs(12))], vec![]);
    let mut l = ledger();
    l.pass(&first);
    l.sweep(&mid_up);
    let w = l.pass(&last_up).window.unwrap();
    assert_eq!((w.book.co.values().sum::<u64>(), w.shrink), (secs(2), 0));
}

#[test]
fn a_u32_tick_wrap_gives_the_right_busy() {
    // User ticks pass 2^32 between the passes: 99 before the wrap and 200 after is 300 busy ticks, 3 s. System ticks are 40 more.
    let h = |user: u32, system: u32| HostTicks {
        user,
        system,
        idle: 7,
        nice: 0,
    };
    let at = |n: u64, user: u32, system: u32| Pass {
        sweep: Sweep {
            ts_ms: T0 + n * 30_000,
            host_a: h(user, system),
            host_b: h(user, system),
            clock: Clock::Eqos,
            coals: vec![],
        },
        procs: vec![],
    };
    let mut l = ledger();
    l.pass(&at(0, u32::MAX - 99, 1000));
    let w = l.pass(&at(1, 200, 1040)).window.unwrap();
    assert_eq!(
        w.book.host,
        Some(secs(3) + secs(1) * 4 / 10),
        "3 s of user and 0.4 s of system"
    );
    // Negative control: the same readings with a plain u32 subtraction (what a missing wrapping_sub would do) are not that.
    assert_ne!(u64::from(200u32.saturating_sub(u32::MAX - 99)), 300);
}

#[test]
fn a_stall_or_a_sleep_restarts_the_baseline_and_the_next_window_works() {
    let mut l = Ledger::new(HZ, 100_000);
    let pass = |ms: u64, busy: u32| Pass {
        sweep: sweep_at(T0 + ms, busy, Clock::Eqos, &[(5, secs(ms / 1000))]),
        procs: vec![],
    };
    assert_eq!(l.pass(&pass(0, 1_000_000)).restart, Some(Why::Start));
    assert!(l.pass(&pass(30_000, 1_000_300)).window.is_some());
    // 270 s of silence is more than the 100 s limit: no window across it.
    let late = l.pass(&pass(300_000, 1_000_600));
    assert_eq!(
        (late.window.is_none(), late.restart),
        (true, Some(Why::Late))
    );
    let ok = l.pass(&pass(330_000, 1_000_900));
    assert_eq!(
        (ok.restart, ok.window.and_then(|w| w.book.host)),
        (None, Some(secs(3)))
    );
    // A wall clock that goes back restarts too, and so does a sweep between passes that comes too late.
    assert_eq!(
        l.pass(&pass(300_000, 1_001_000)).restart,
        Some(Why::TimeBack)
    );
    assert_eq!(
        l.sweep(&sweep_at(T0 + 450_000, 1_001_100, Clock::Eqos, &[(5, 1)])),
        Some(Why::Late)
    );
}

#[test]
fn a_process_older_than_the_window_with_no_baseline_counts_nothing_and_one_born_inside_it_counts_its_whole_life(
) {
    let anchor = proc(10, 1, 9000, 900, 1, 0, "anchor");
    let a = pass_at(0, 1_000_000, &[(900, secs(20))], vec![anchor.clone()]);
    // X is new to the table at B. Born 5000 s ago, it is older than the window: its 7 s of life are not this window's.
    let old = proc(77, 10, 5000, 900, 7, 0, "x");
    let b = |x: Proc| {
        pass_at(
            1,
            1_000_000 + 700,
            &[(900, secs(27))],
            vec![anchor.clone(), x],
        )
    };
    let w = run(&[a.clone(), b(old)]);
    let w = w[1].as_ref().unwrap();
    assert!(!w.book.by.contains_key("x"));
    assert_eq!(
        w.book.held,
        secs(7),
        "the coalition's remainder holds it (then it is exited CPU, a window later)"
    );
    // Flip: born 100 s into the 300 s window (200 s before the second pass), the same 7 s are all new.
    let mut young = proc(77, 10, 0, 900, 7, 0, "x");
    young.start_us = S0 + 100_000_000;
    let w = run(&[a, b(young)]);
    let w = w[1].as_ref().unwrap();
    assert_eq!(w.book.by.get("x"), Some(&secs(7)));
    assert_eq!(w.book.held, 0);
}

#[test]
fn a_coalition_is_named_by_the_member_that_its_parent_is_outside_of_the_oldest_if_several() {
    let procs = |other_born: u64| {
        vec![
            proc(10, 1, 5000, 800, 1, 0, "app"),
            proc(11, 10, 100, 800, 1, 0, "helper"),
            proc(12, 1, other_born, 800, 1, 0, "other root"),
        ]
    };
    let at = |p: Vec<Proc>| pass_at(1, 1_000_100, &[(800, secs(33))], p);
    let first = |p: Vec<Proc>| pass_at(0, 1_000_000, &[(800, secs(30))], p);
    let w = run(&[first(procs(2000)), at(procs(2000))]);
    assert_eq!(
        w[1].as_ref().unwrap().book.co.keys().collect::<Vec<_>>(),
        ["app"],
        "the helper's parent is inside; the other root is newer"
    );
    let w = run(&[first(procs(9000)), at(procs(9000))]);
    assert_eq!(
        w[1].as_ref().unwrap().book.co.keys().collect::<Vec<_>>(),
        ["other root"],
        "flip: it is the oldest member outside"
    );
}

#[test]
fn a_process_in_no_tracked_coalition_is_charged_and_counted_as_over_so_the_identity_holds() {
    let first = pass_at(
        0,
        1_000_000,
        &[(1, secs(100))],
        vec![proc(50, 1, 1000, 999, 5, 0, "stray")],
    );
    let at = |cid: Cid| {
        pass_at(
            1,
            1_000_500,
            &[(1, secs(104))],
            vec![proc(50, 1, 1000, cid, 7, 0, "stray")],
        )
    };
    // Its coalition 999 is not in the sweep: its 2 s are in no coalition's counter.
    let w = run(&[first.clone(), at(999)]);
    let w = w[1].as_ref().unwrap();
    assert_eq!(w.book.by.get("stray"), Some(&secs(2)));
    assert_eq!(w.book.over, secs(2));
    assert_eq!(
        w.book.kern,
        secs(5) as i64 - secs(4) as i64 - secs(2) as i64
    );
    assert_eq!(
        w.book.by.get(KERNEL_NAME),
        Some(&secs(4)),
        "coalition 1 has no live member listed: kernel_task takes it"
    );
}

#[test]
fn the_identity_holds_for_a_run_of_windows_that_carry_a_remainder() {
    // Ten windows of a job that leaves a 1 s remainder each time and a second job that overshoots by half of it now and then.
    let mut l = ledger();
    let mut total = Book::default();
    let (mut c, mut own, mut busy) = (50u64, 50u64, 1_000_000u32);
    l.pass(&pass_at(
        0,
        busy,
        &[(600, secs(c))],
        vec![proc(200, 1, 5000, 600, own, 0, "jobd")],
    ));
    for n in 1..=10u64 {
        c += 10;
        own += if n % 3 == 0 { 11 } else { 9 };
        busy += 1200;
        let w = l
            .pass(&pass_at(
                n,
                busy,
                &[(600, secs(c))],
                vec![proc(200, 1, 5000, 600, own, 0, "jobd")],
            ))
            .window
            .unwrap();
        assert_eq!(w.book.identity_gap(), 0, "window {n}: {w:?}");
        *total.host.get_or_insert(0) += w.book.host.unwrap();
        total.kern += w.book.kern;
        total.held = w.book.held;
        if n == 1 {
            total.held_in = w.book.held_in;
        }
        for (k, v) in &w.book.by {
            *total.by.entry(k.clone()).or_insert(0) += v;
        }
        for (k, v) in &w.book.ex {
            *total.ex.entry(k.clone()).or_insert(0) += v;
        }
    }
    assert_eq!(total.identity_gap(), 0, "the sum of ten windows: {total:?}");
}

#[test]
fn a_process_that_cannot_be_read_is_counted_and_its_cpu_is_booked_as_exited_cpu_a_window_late() {
    // Another uid's daemon (unreadable as a normal user) and a child of ours in one coalition: the coalition grew 10 s and
    // our child 3 s of it, so 7 s are nobody's reading: held, then booked under the coalition's name.
    let daemon = || unread(60, 1, 1000, 950, "rootd");
    let kid = |own: u64| proc(61, 60, 900, 950, own, 0, "kid");
    let a = pass_at(0, 1_000_000, &[(950, secs(100))], vec![daemon(), kid(4)]);
    let b = pass_at(
        1,
        1_000_000 + 1_000,
        &[(950, secs(110))],
        vec![daemon(), kid(7)],
    );
    let c = pass_at(
        2,
        1_000_000 + 1_000,
        &[(950, secs(110))],
        vec![daemon(), kid(7)],
    );
    let w = run(&[a, b, c]);
    let (wb, wc) = (w[1].as_ref().unwrap(), w[2].as_ref().unwrap());
    assert_eq!(
        (wb.unread, wb.book.by.clone(), wb.book.held),
        (1, map(&[("kid", 3)]), secs(7))
    );
    assert_eq!(
        wc.book.ex,
        map(&[("rootd", 7)]),
        "named by the member launchd started, though it could not be read"
    );
}

#[test]
fn a_zombie_child_is_not_owed_until_its_parent_reaps_it() {
    let parent = |own: u64, kids: u64| proc(100, 1, 1000, 500, own, kids, "storm");
    let child = proc(101, 100, 10, 500, 2, 0, "child");
    let zombie = Proc {
        read: ProcRead::Zombie,
        own: 0,
        kids: 0,
        ..proc(101, 100, 10, 500, 0, 0, "child")
    };
    let a = pass_at(0, 1_000_000, &[(500, secs(12))], vec![parent(10, 0), child]);
    // B: the child ran 3 s more and exited; its parent has not waited for it. The coalition counted the 3 s.
    let b = pass_at(
        1,
        1_000_300,
        &[(500, secs(15))],
        vec![parent(10, 0), zombie.clone()],
    );
    // C: the parent reaped it: its whole life, 5 s, is in the parent's `kids`.
    let c = pass_at(2, 1_000_300, &[(500, secs(15))], vec![parent(10, 5)]);
    let w = run(&[a.clone(), b, c.clone()]);
    let (wb, wc) = (w[1].as_ref().unwrap(), w[2].as_ref().unwrap());
    assert!(
        wb.book.by.is_empty(),
        "nobody is charged while the child is a zombie: its 3 s are held"
    );
    assert_eq!(wb.book.held, secs(3));
    assert_eq!(
        wc.book.by,
        map(&[("storm", 3)]),
        "5 s reaped, less the 2 s the zombie had already shown"
    );
    assert_eq!(
        (wc.book.over, wc.book.held, wc.book.held_in),
        (0, 0, secs(3)),
        "the held 3 s were claimed back, not booked as exited CPU"
    );
    assert!(wc.book.ex.is_empty());
    // Flip: the child was gone from the table at B (not a zombie): the parent's counter still lacks it, and it is owed
    // only once: the 3 s are held at B, claimed at C, the same totals.
    let gone = pass_at(1, 1_000_300, &[(500, secs(15))], vec![parent(10, 0)]);
    let w = run(&[a, gone, c]);
    assert_eq!(w[2].as_ref().unwrap().book.by, map(&[("storm", 3)]));
}

/// A deterministic generator of observations: nothing here is physical (counters jump by random amounts, processes and
/// coalitions come and go, some cannot be read), because the identity must hold for any monotonic input.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

#[test]
fn the_identity_holds_exactly_over_hundreds_of_random_windows_and_their_sum() {
    let mut rng = Lcg(0x9E37_79B9_7F4A_7C15);
    let mut l = ledger();
    let mut coals: Vec<(Cid, u64)> = vec![
        (1, secs(1000)),
        (600, secs(50)),
        (601, secs(80)),
        (602, secs(5)),
    ];
    let mut next_cid: Cid = 700;
    // pid -> (ppid, cid, start offset s before T0, own s, kids s, read kind 0 read 1 unread 2 zombie)
    let mut procs: Vec<(i32, i32, Cid, u64, u64, u64, u8)> = vec![
        (10, 1, 600, 5000, 20, 0, 0),
        (11, 10, 600, 100, 5, 0, 0),
        (12, 1, 601, 5000, 9, 0, 1),
        (13, 1, 602, 4000, 3, 3, 0),
        (14, 13, 602, 90, 1, 0, 0),
    ];
    let mut next_pid = 100;
    let mut busy_cs: u32 = 1_000_000;
    let mut row_acc = crate::row::RowAcc::new(HZ);
    let (mut saw_ex, mut saw_over, mut saw_held, mut saw_kern_neg, mut saw_new, mut saw_gone) =
        (0, 0, 0, 0, 0, 0);
    let mut windows = 0;
    for n in 0..400u64 {
        // The world moves: counters grow by random amounts (never down), things come and go.
        for c in coals.iter_mut() {
            c.1 += secs(rng.next(25));
        }
        for p in procs.iter_mut() {
            if p.6 != 2 {
                p.4 += rng.next(14);
                p.5 += rng.next(3) * rng.next(2);
            }
        }
        if rng.next(10) == 0 && procs.len() > 3 {
            let i = rng.next(procs.len() as u64) as usize;
            procs.remove(i);
        }
        if rng.next(8) == 0 {
            let parent = procs
                .get(rng.next(procs.len() as u64) as usize)
                .map_or(1, |p| p.0);
            let cid = coals
                .get(rng.next(coals.len() as u64) as usize)
                .map_or(1, |c| c.0);
            procs.push((next_pid, parent, cid, 0, rng.next(5), 0, 0));
            next_pid += 1;
        }
        if rng.next(15) == 0 {
            let i = rng.next(procs.len() as u64) as usize;
            if let Some(p) = procs.get_mut(i) {
                p.6 = if p.6 == 2 { 0 } else { 2 };
            }
        }
        if rng.next(20) == 0 && coals.len() > 2 {
            coals.remove(1 + rng.next(coals.len() as u64 - 1) as usize);
        }
        if rng.next(12) == 0 {
            next_cid += 1 + rng.next(3);
            coals.push((next_cid, secs(rng.next(40))));
        }
        busy_cs += 100 + rng.next(9000) as u32;
        let live: HashSet<Cid> = coals.iter().map(|c| c.0).collect();
        let list: Vec<Proc> = procs
            .iter()
            .map(|p| {
                let start_us = if p.3 == 0 {
                    S0 + n * 30_000_000 - 10_000_000
                } else {
                    S0 - p.3 * 1_000_000
                };
                let cid = if live.contains(&p.2) {
                    p.2
                } else if rng.next(2) == 0 {
                    0
                } else {
                    p.2
                };
                let (read, own, kids) = match p.6 {
                    0 => (ProcRead::Read, secs(p.4), secs(p.5)),
                    1 => (ProcRead::Unread, 0, 0),
                    _ => (ProcRead::Zombie, 0, 0),
                };
                Proc {
                    pid: p.0,
                    ppid: p.1,
                    start_us,
                    cid,
                    read,
                    own,
                    kids,
                    name: format!("p{}", p.0 % 7),
                }
            })
            .collect();
        let readings: Vec<(Cid, u64)> = coals.clone();
        // Sometimes a sweep in between.
        if rng.next(3) == 0 {
            let mid = sweep_at(
                T0 + n * 30_000 - 15_000,
                busy_cs - 50,
                Clock::Eqos,
                &readings,
            );
            l.sweep(&mid);
        }
        let out = l.pass(&Pass {
            sweep: sweep_at(T0 + n * 30_000, busy_cs, Clock::Eqos, &readings),
            procs: list,
        });
        assert!(
            out.restart.is_none() || n == 0,
            "no restart in a steady run: {:?} at {n}",
            out.restart
        );
        if let Some(w) = out.window {
            assert_eq!(w.book.identity_gap(), 0, "window {n}: {w:?}");
            windows += 1;
            saw_ex += usize::from(!w.book.ex.is_empty());
            saw_over += usize::from(w.book.over > 0);
            saw_held += usize::from(w.book.held > 0);
            saw_kern_neg += usize::from(w.book.kern < 0);
            saw_new += w.co_new;
            saw_gone += w.co_gone;
            row_acc.add(&w);
        }
    }
    assert_eq!(row_acc.identity_gap(), 0, "400 windows added up");
    // The run is not vacuous: every branch of the frame ran.
    assert_eq!(windows, 399);
    assert!(
        saw_ex > 20 && saw_over > 20 && saw_held > 20,
        "ex {saw_ex} over {saw_over} held {saw_held}"
    );
    assert!(
        saw_new > 5 && saw_gone > 5,
        "coalitions came and went: new {saw_new} gone {saw_gone}"
    );
    let _ = saw_kern_neg;
}
