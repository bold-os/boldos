//! The TERM grace as a deadline (docs/history/lifeboat-design-and-experiments.md, section 10, "Escalation"): a kill does not sleep on the poll
//! thread. `start` sends SIGSTOP, SIGTERM and SIGCONT (`kill::begin`), logs `stop` and `term` after them, and puts the
//! kill in a slot with a deadline `kill::TERM_WAIT_MS` ahead. `tick` (at each poll's start, and every `kill::STEP_MS`
//! while the loop waits for its next poll) finishes a tree that left on SIGTERM, sends SIGKILL to one past its
//! deadline and logs `kill` after it, and counts the survivors `STEP_MS` later (`gone`). So one victim that ignores
//! SIGTERM no longer holds the next decision (the level, the reserve, the last-resort tier) for 5 s.
//!
//! The slots are allocated at start (`SLOTS`). They cannot run out while `decide::KILL_GAP_MS` >= `TERM_WAIT_MS`: at
//! most three kills overlap. With no free slot nothing is signalled.
//! Each finish counts as a kill for the engine's gap again (`Engine::note_kill`), so the next kill waits
//! `KILL_GAP_MS` after the SIGKILL, as it did when the sequence blocked. A victim that is still there at its survivor
//! count goes into the engine's `Recent` as stuck, so the next kill takes another one.

use crate::buf::Buf;
use crate::decide::{Engine, Sys, Why};
use crate::kill::{self, Os, Outcome, Plan, Step};
use crate::log::{Log, Victim};
use crate::recent::RecentVictim;
use crate::rules::Mode;
use std::fmt::Write as _;

/// Kills that can wait for their SIGKILL at once.
pub const SLOTS: usize = 4;

/// One kill between its SIGTERM and its outcome, with what its lines need.
pub struct Pending {
    pub plan: Plan,
    pub out: Outcome,
    pub why: Why,
    mode: Mode,
    sys: Sys,
    /// When SIGKILL is due (monotonic ms), and when it went out.
    pub kill_at: u64,
    pub killed_at: Option<u64>,
    pid: i32,
    start_us: u64,
    uid: u32,
    tree_fp: u64,
    growth_mb_min: i64,
    tier: &'static str,
    pgid: i32,
    /// The log's `rule` (a policy tier's name can be up to `crate::hints::MAX_NAME` bytes plus a prefix).
    rule: Buf<96>,
    path: [u8; bold_sys::PATH_MAX],
    path_n: usize,
    reason: Buf<1536>,
}

impl Pending {
    /// `reason`: the decision's text; the process count is added here.
    pub fn new(plan: Plan, v: &Victim, why: Why, mode: Mode, sys: &Sys, reason: &str) -> Pending {
        let mut p = Pending {
            plan,
            out: Outcome::default(),
            why,
            mode,
            sys: *sys,
            kill_at: 0,
            killed_at: None,
            pid: v.pid,
            start_us: v.start_us,
            uid: v.uid,
            tree_fp: v.tree_fp,
            growth_mb_min: v.growth_mb_min,
            tier: v.tier,
            pgid: v.pgid,
            rule: Buf::default(),
            path: [0; bold_sys::PATH_MAX],
            path_n: 0,
            reason: Buf::default(),
        };
        p.rule.push(v.rule.as_bytes());
        let n = v.path.len().min(bold_sys::PATH_MAX);
        if let (Some(d), Some(s)) = (p.path.get_mut(..n), v.path.get(..n)) {
            d.copy_from_slice(s);
            p.path_n = n;
        }
        p.reason.push(reason.as_bytes());
        let _ = write!(
            p.reason,
            "; {} processes{}{}",
            plan.n,
            if plan.group.is_some() {
                ", as a process group"
            } else {
                ""
            },
            if plan.dropped > 0 {
                ", some descendants did not fit"
            } else {
                ""
            }
        );
        p
    }

    fn victim(&self) -> Victim<'_> {
        Victim {
            pid: self.pid,
            start_us: self.start_us,
            uid: self.uid,
            path: self.path.get(..self.path_n).unwrap_or(&[]),
            tree_fp: self.tree_fp,
            growth_mb_min: self.growth_mb_min,
            tier: self.tier,
            pgid: self.pgid,
            rule: self.rule.as_str(),
        }
    }
}

/// A `stop`, `term` or `kill` line (after that step's signals). A SIGKILL step that sent nothing is a `skip`: only
/// `kill` counts as a kill.
fn step_line(log: &mut Log, p: &Pending, step: Step, now: u64) {
    let ev = match step {
        Step::Stop => "stop",
        Step::Term => "term",
        Step::Kill if p.out.killed == 0 => "skip",
        Step::Kill => "kill",
    };
    let v = p.victim();
    log.event(ev, p.mode, now, Some(&v), Some(&p.sys), p.reason.as_str());
}

/// The `gone` line (or `skip` when the victim no longer matched before the first signal).
fn outcome_line(log: &mut Log, p: &Pending, now: u64) {
    let o = &p.out;
    let mut rb: Buf<512> = Buf::default();
    let ev = if o.skipped {
        let _ = write!(
            rb,
            "pid {} no longer has start {}: not signalled",
            p.pid, p.start_us
        );
        "skip"
    } else {
        let _ = write!(
            rb,
            "stopped {}, termed {}, killed {}, survivors {}, identity mismatches {}, spared {}, group fallbacks {}{}",
            o.stopped,
            o.termed,
            o.killed,
            o.survivors,
            o.mismatches,
            o.spared,
            o.group_fallbacks,
            if o.gone_after_term { ", gone after SIGTERM" } else { "" }
        );
        "gone"
    };
    let v = p.victim();
    log.event(ev, p.mode, now, Some(&v), Some(&p.sys), rb.as_str());
}

/// The pending kills.
pub struct Escalations {
    slots: Vec<Option<Pending>>,
}

impl Default for Escalations {
    fn default() -> Self {
        Self::new()
    }
}

impl Escalations {
    pub fn new() -> Escalations {
        let mut slots = Vec::with_capacity(SLOTS);
        for _ in 0..SLOTS {
            slots.push(None);
        }
        Escalations { slots }
    }

    /// Is any kill waiting for its SIGKILL or its survivor count?
    pub fn busy(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    /// Is (pid, start) a member of a pending kill (the engine may choose the same tree again before it is done)?
    pub fn holds(&self, pid: i32, start_us: u64) -> bool {
        self.slots.iter().flatten().any(|p| {
            p.plan
                .members()
                .iter()
                .any(|m| m.0 == pid && m.1 == start_us)
        })
    }

    /// Start a kill at `clock()`: STOP, TERM, CONT, then the `stop` and `term` lines; the KILL is left to `tick`.
    /// Returns the outcome so far.
    pub fn start(
        &mut self,
        os: &mut impl Os,
        mut p: Pending,
        clock: &impl Fn() -> u64,
        log: &mut Log,
    ) -> Outcome {
        let Some(slot) = self.slots.iter_mut().find(|s| s.is_none()) else {
            return Outcome {
                skipped: true,
                ..Outcome::default()
            };
        };
        p.out = kill::begin(os, &p.plan);
        let now = clock();
        if p.out.skipped {
            outcome_line(log, &p, now);
            return p.out;
        }
        step_line(log, &p, Step::Stop, now);
        step_line(log, &p, Step::Term, now);
        p.kill_at = now.saturating_add(kill::TERM_WAIT_MS);
        let out = p.out;
        *slot = Some(p);
        out
    }

    /// Look at every pending kill at `now`. Returns how many finished.
    pub fn tick(
        &mut self,
        os: &mut impl Os,
        log: &mut Log,
        engine: &mut Engine,
        now: u64,
    ) -> usize {
        let mut finished = 0usize;
        for slot in &mut self.slots {
            let Some(p) = slot.as_mut() else { continue };
            let done = match p.killed_at {
                None if kill::left(os, &p.plan) == 0 => {
                    p.out.gone_after_term = true;
                    true
                }
                None if now >= p.kill_at => {
                    kill::kill_step(os, &p.plan, &mut p.out);
                    p.killed_at = Some(now);
                    if p.out.killed == 0 {
                        p.reason.push(
                            b"; no SIGKILL sent: each process left now runs a protected binary, or changed",
                        );
                    }
                    step_line(log, p, Step::Kill, now);
                    false
                }
                None => false,
                Some(t) if now >= t.saturating_add(kill::STEP_MS) => {
                    p.out.survivors = kill::left(os, &p.plan);
                    if os.identity(p.pid) == Some((p.start_us, p.uid)) {
                        engine.recent.note(RecentVictim {
                            pid: p.pid,
                            start_us: p.start_us,
                            pgid: None,
                            by: p.why.name(),
                            at_ms: now,
                            stuck: true,
                        });
                    }
                    true
                }
                Some(_) => false,
            };
            if done {
                if p.out.gone_after_term {
                    log.note_term_exit();
                }
                outcome_line(log, p, now);
                engine.note_kill(now, p.why);
                *slot = None;
                finished = finished.saturating_add(1);
            }
        }
        finished
    }

    /// The mode is dry run now: a kill that still waits for its SIGKILL ends here, with one `skip` line. Its processes got
    /// SIGCONT with the SIGTERM. One whose SIGKILL went out stays for its survivor count.
    pub fn disarm(&mut self, log: &mut Log, now: u64) {
        for slot in &mut self.slots {
            if let Some(mut p) = slot.take_if(|p| p.killed_at.is_none()) {
                p.mode = Mode::DryRun;
                p.reason.push(b"; no SIGKILL sent: the mode is dry run now");
                step_line(log, &p, Step::Kill, now);
            }
        }
    }

    /// Ms until the next pending kill should be looked at (None: nothing pending).
    pub fn next_wake(&self, now: u64) -> Option<u64> {
        self.slots
            .iter()
            .flatten()
            .map(|p| match p.killed_at {
                None => p.kill_at.saturating_sub(now).min(kill::STEP_MS),
                Some(t) => t.saturating_add(kill::STEP_MS).saturating_sub(now),
            })
            .min()
            .map(|ms| ms.max(1))
    }

    /// Wait until `until` (monotonic ms), looking at the pending kills on the way (one plain sleep when none is).
    pub fn sleep_until(
        &mut self,
        until: u64,
        clock: &impl Fn() -> u64,
        os: &mut impl Os,
        log: &mut Log,
        engine: &mut Engine,
    ) {
        loop {
            let now = clock();
            if now >= until {
                return;
            }
            let mut d = until.saturating_sub(now);
            if let Some(w) = self.next_wake(now) {
                d = d.min(w);
            }
            os.sleep_ms(d);
            if self.busy() {
                self.tick(os, log, engine, clock());
            }
        }
    }

    /// Finish every pending kill (the daemon's exit), waiting at most the TERM grace and two ticks more.
    pub fn drain(
        &mut self,
        clock: &impl Fn() -> u64,
        os: &mut impl Os,
        log: &mut Log,
        engine: &mut Engine,
    ) {
        let limit = clock()
            .saturating_add(kill::TERM_WAIT_MS)
            .saturating_add(kill::STEP_MS.saturating_mul(4));
        self.tick(os, log, engine, clock());
        while self.busy() && clock() < limit {
            let next = clock().saturating_add(kill::STEP_MS).min(limit);
            self.sleep_until(next, clock, os, log, engine);
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::kill::tests::Fake;
    use crate::kill::{Member, SIGKILL, SIGTERM};
    use crate::table::tests::{p as row, table};
    use crate::writer::tests::Gated;
    use std::cell::Cell;
    use std::rc::Rc;

    /// The fake world with a clock that only a sleep moves.
    struct Timed {
        f: Fake,
        now: Rc<Cell<u64>>,
    }

    impl Os for Timed {
        fn identity(&self, pid: i32) -> Option<(u64, u32)> {
            self.f.identity(pid)
        }
        fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32> {
            self.f.signal(pid, sig)
        }
        fn sleep_ms(&mut self, ms: u64) {
            self.now.set(self.now.get() + ms);
        }
        fn group_within(&mut self, pg: i32, members: &[Member]) -> bool {
            self.f.group_within(pg, members)
        }
        fn now_protected(&mut self, pid: i32, uid: u32) -> bool {
            self.f.now_protected(pid, uid)
        }
        fn now_protected_but_shell(&mut self, pid: i32, uid: u32) -> bool {
            self.f.now_protected_but_shell(pid, uid)
        }
        fn now_last_resort_protected(&mut self, pid: i32) -> bool {
            self.f.now_last_resort_protected(pid)
        }
    }

    fn sys() -> Sys {
        Sys {
            avail_pct: 5,
            gate_avail_pct: 5,
            level_pct: Some(5),
            vm_avail_pct: Some(5),
            kernel_level: 4,
            swap_headroom: false,
            swap_used: 0,
            vm_free_mb: 1000,
            reserve_released: false,
            thrash: false,
            swapin_delta: None,
            swapout_delta: None,
            free_mb: 1000,
            ballast: crate::decide::Ballast::None,
            load1: 1.0,
            ncpu: 8,
            mem_bytes: 1 << 34,
        }
    }

    /// A tree rooted at `pid` (a child `pid + 1`), each in its own group, in a fake world.
    fn world(pid: i32, ignore_term: bool) -> (Plan, Fake) {
        let t = table(&[row(pid, 1, 0), row(pid + 1, pid, 0)]);
        let pl = kill::plan(&t, 0, 999).unwrap();
        let mut f = Fake::new(&[
            (pid, 1000 + pid as u64, pid),
            (pid + 1, 1001 + pid as u64, pid + 1),
        ]);
        if ignore_term {
            f.ignores_term = vec![pid, pid + 1];
        }
        (pl, f)
    }

    fn pending(pl: Plan) -> Pending {
        let v = Victim {
            pid: pl.members[0].0,
            start_us: pl.members[0].1,
            uid: 501,
            path: b"/tmp/x",
            tree_fp: 1 << 30,
            growth_mb_min: 0,
            tier: crate::log::TIER_NORMAL,
            pgid: pl.members[0].0,
            rule: "disposable",
        };
        Pending::new(pl, &v, Why::Runaway, Mode::Armed, &sys(), "runaway")
    }

    fn log_with(g: &Gated, name: &str) -> Log {
        let d = std::env::temp_dir().join(format!("lifeboat-esc-{name}-{}", std::process::id()));
        let mut l = Log::new(&d);
        l.start_writer_with(g.clone(), crate::writer::spawn_thread)
            .unwrap();
        l
    }

    fn evs(g: &Gated) -> Vec<String> {
        g.lines()
            .iter()
            .map(|l| {
                bold_proto::json::parse(l.trim_end())
                    .unwrap()
                    .str_of("ev")
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn sigkill_goes_out_at_the_deadline_and_not_before() {
        let g = Gated::new(true);
        let mut log = log_with(&g, "deadline");
        let now = Rc::new(Cell::new(1000u64));
        let (pl, f) = world(10, true);
        let mut os = Timed {
            f,
            now: now.clone(),
        };
        let clock = || now.get();
        let mut e = Escalations::new();
        let mut eng = Engine::default();
        let out = e.start(&mut os, pending(pl), &clock, &mut log);
        assert!(!out.skipped && out.termed == 2);
        assert!(os.f.sent.iter().any(|&(_, s)| s == SIGTERM));
        assert!(e.busy() && e.holds(11, 1011) && !e.holds(11, 9999));
        // One tick before the deadline: no SIGKILL (negative control for the next step).
        assert_eq!(
            e.tick(&mut os, &mut log, &mut eng, 1000 + kill::TERM_WAIT_MS - 1),
            0
        );
        assert!(!os.f.sent.iter().any(|&(_, s)| s == SIGKILL));
        // At the deadline: SIGKILL to both, then the line; the outcome one step later.
        assert_eq!(
            e.tick(&mut os, &mut log, &mut eng, 1000 + kill::TERM_WAIT_MS),
            0
        );
        assert!(os.f.sent.contains(&(10, SIGKILL)) && os.f.sent.contains(&(11, SIGKILL)));
        assert!(e.busy(), "the survivor count is still due");
        let at = 1000 + kill::TERM_WAIT_MS + kill::STEP_MS;
        assert_eq!(e.tick(&mut os, &mut log, &mut eng, at), 1);
        assert!(!e.busy());
        assert!(log.flush(std::time::Duration::from_secs(10)));
        assert_eq!(evs(&g), ["stop", "term", "kill", "gone"]);
        assert!(
            g.lines()[3].contains("killed 2, survivors 0"),
            "{}",
            g.lines()[3]
        );
        // It needed SIGKILL: not a SIGTERM exit.
        assert_eq!(log.counts.term_exits, 0);
    }

    #[test]
    fn a_kill_line_counts_only_the_processes_that_got_sigkill() {
        // `spared`: these members run a protected binary at the deadline. Returns the events and the last two lines.
        let go = |name: &str, spared: &[i32]| {
            let g = Gated::new(true);
            let mut log = log_with(&g, name);
            let (pl, mut f) = world(10, true);
            f.shell_now = spared.to_vec();
            let mut os = Timed {
                f,
                now: Rc::default(),
            };
            let mut e = Escalations::new();
            let mut eng = Engine::default();
            e.start(&mut os, pending(pl), &|| 0, &mut log);
            e.tick(&mut os, &mut log, &mut eng, kill::TERM_WAIT_MS);
            let end = kill::TERM_WAIT_MS + kill::STEP_MS;
            assert_eq!(e.tick(&mut os, &mut log, &mut eng, end), 1);
            assert!(log.flush(std::time::Duration::from_secs(10)));
            let sent = os.f.sent.iter().filter(|s| s.1 == SIGKILL).count();
            (evs(&g), g.lines(), log.counts.kills, sent)
        };
        let (names, lines, kills, sent) = go("spared-all", &[10, 11]);
        assert_eq!(names, ["stop", "term", "skip", "gone"]);
        assert!(lines[2].contains("no SIGKILL sent"), "{}", lines[2]);
        assert!(lines[3].contains("killed 0, survivors 2"), "{}", lines[3]);
        assert_eq!((kills, sent), (0, 0));
        let (names, lines, kills, sent) = go("spared-one", &[11]);
        assert_eq!(names, ["stop", "term", "kill", "gone"]);
        assert!(lines[3].contains("killed 1, survivors 1"), "{}", lines[3]);
        assert_eq!((kills, sent), (1, 1));
    }

    #[test]
    fn a_tree_that_leaves_on_term_is_finished_at_the_next_tick_without_sigkill() {
        let g = Gated::new(true);
        let mut log = log_with(&g, "termexit");
        let now = Rc::new(Cell::new(0u64));
        let (pl, f) = world(20, false);
        let mut os = Timed {
            f,
            now: now.clone(),
        };
        let mut e = Escalations::new();
        e.start(&mut os, pending(pl), &|| now.get(), &mut log);
        // sleep_until walks the fake clock in STEP_MS ticks: the tree is gone at the first one.
        e.sleep_until(
            2000,
            &|| now.get(),
            &mut os,
            &mut log,
            &mut Engine::default(),
        );
        assert!(!e.busy());
        assert!(!os.f.sent.iter().any(|&(_, s)| s == SIGKILL));
        assert_eq!(log.counts.term_exits, 1);
        assert_eq!(now.get(), 2000, "the wait still ran to its end");
    }

    #[test]
    fn a_victim_that_survives_sigkill_gives_the_next_one_its_turn_for_60_s() {
        // 10 grows under its parent 5 and is stuck in a system call; 20 grows too, and is smaller.
        let grower = |pid, ppid, gb: u64| {
            let mut r = row(pid, ppid, gb << 30);
            r.growth = 1 << 30;
            r
        };
        let mut t = table(&[grower(5, 1, 9), grower(10, 5, 8), grower(20, 1, 4)]);
        for p in &mut t.procs {
            p.tree_fp = p.fp;
        }
        let r = crate::rules::Rules::default();
        let mut eng = Engine::default();
        let mut pick = |eng: &mut Engine, now| {
            let d = eng.evaluate(now, &sys(), &mut t, &r, None);
            d.victim.map(|(i, _)| t.procs[i].pid)
        };
        assert_eq!(pick(&mut eng, 1), Some(10));
        let g = Gated::new(true);
        let mut log = log_with(&g, "stuck");
        let (pl, f) = world(10, false);
        let mut os = Timed {
            f,
            now: Rc::default(),
        };
        os.f.stuck = vec![10];
        let mut e = Escalations::new();
        e.start(&mut os, pending(pl), &|| 1, &mut log);
        e.tick(&mut os, &mut log, &mut eng, 1 + kill::TERM_WAIT_MS);
        let done = 1 + kill::TERM_WAIT_MS + kill::STEP_MS;
        assert_eq!(e.tick(&mut os, &mut log, &mut eng, done), 1);
        // Not 10 again, and not its parent 5 in its place.
        let next = done + crate::decide::KILL_GAP_MS;
        assert_eq!(pick(&mut eng, next), Some(20));
        let end = done + crate::recent::STUCK_MS;
        assert_eq!(pick(&mut eng, end - 1), Some(20));
        assert_eq!(pick(&mut eng, end), Some(10), "tried again after 60 s");
    }

    #[test]
    fn a_blocked_writer_does_not_hold_the_signals_and_one_victim_does_not_hold_the_next() {
        // The disk is stalled: every write the writer thread tries blocks until the gate opens.
        let g = Gated::new(false);
        let mut log = log_with(&g, "blocked");
        let now = Rc::new(Cell::new(0u64));
        let (pl_a, mut f) = world(30, true);
        let (pl_b, fb) = world(40, true);
        f.alive.extend(fb.alive);
        f.ignores_term.extend(fb.ignores_term);
        let mut os = Timed {
            f,
            now: now.clone(),
        };
        let clock = || now.get();
        let mut e = Escalations::new();
        let mut eng = Engine::default();
        // A lot of lines first: the queue fills and drops, it never waits.
        for _ in 0..(crate::writer::SLOTS * 2) {
            log.event("heartbeat", Mode::Armed, 0, None, None, "x");
        }
        let t = std::time::Instant::now();
        e.start(&mut os, pending(pl_a), &clock, &mut log);
        // One second later (fake), the second victim gets its STOP and TERM while the first still waits.
        e.sleep_until(1000, &clock, &mut os, &mut log, &mut eng);
        e.start(&mut os, pending(pl_b), &clock, &mut log);
        assert!(
            os.f.sent.contains(&(40, SIGTERM)),
            "the second victim was not held by the first"
        );
        assert!(
            !os.f.sent.iter().any(|&(_, s)| s == SIGKILL),
            "neither is past its deadline"
        );
        // Past both deadlines: both got SIGKILL, with the writer still blocked.
        e.sleep_until(
            1000 + kill::TERM_WAIT_MS + 2 * kill::STEP_MS,
            &clock,
            &mut os,
            &mut log,
            &mut eng,
        );
        assert!(os.f.sent.contains(&(30, SIGKILL)) && os.f.sent.contains(&(40, SIGKILL)));
        assert!(!e.busy());
        assert!(
            t.elapsed() < std::time::Duration::from_secs(5),
            "nothing waited for the disk"
        );
        assert!(
            !log.flush(std::time::Duration::from_millis(20)),
            "the writer is still blocked"
        );
        g.open();
        assert!(log.flush(std::time::Duration::from_secs(10)));
        // The next line after the drain is preceded by the count of what was dropped.
        log.event("heartbeat", Mode::Armed, 0, None, None, "after");
        assert!(log.flush(std::time::Duration::from_secs(10)));
        let names = evs(&g);
        assert!(names.iter().any(|n| n == "dropped"), "{names:?}");
        let tail: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|n| *n != "heartbeat")
            .collect();
        assert_eq!(
            tail.iter().filter(|n| **n == "kill").count(),
            2,
            "both kill lines survived the drops: {tail:?}"
        );
        assert!(log.queue_stats().unwrap().dropped > 0);
    }

    #[test]
    fn a_disarm_ends_the_kills_that_wait_and_keeps_the_survivor_count_of_a_sent_one() {
        let g = Gated::new(true);
        let mut log = log_with(&g, "disarm");
        let (pl_a, mut f) = world(10, true);
        let (pl_b, fb) = world(20, true);
        f.alive.extend(fb.alive);
        f.ignores_term.extend(fb.ignores_term);
        let mut os = Timed {
            f,
            now: Rc::default(),
        };
        let mut eng = Engine::default();
        let mut e = Escalations::new();
        e.start(&mut os, pending(pl_a), &|| 0, &mut log);
        e.start(&mut os, pending(pl_b), &|| 1000, &mut log);
        // The first is past its deadline, the second is not.
        let at = kill::TERM_WAIT_MS;
        e.tick(&mut os, &mut log, &mut eng, at);
        e.disarm(&mut log, at);
        assert!(e.holds(10, 1010) && !e.holds(20, 1020));
        assert_eq!(e.tick(&mut os, &mut log, &mut eng, at + 5000), 1);
        assert!(!e.busy());
        assert!(!os.f.sent.contains(&(20, SIGKILL)) && !os.f.sent.contains(&(21, SIGKILL)));
        assert!(log.flush(std::time::Duration::from_secs(10)));
        let names = evs(&g);
        assert_eq!(names[4..], ["kill", "skip", "gone"], "{names:?}");
        assert!(g.lines()[5].contains(r#""mode":"dry-run""#));
    }

    /// Nothing is signalled that no slot would follow to its SIGKILL; the next poll chooses again.
    #[test]
    fn with_every_slot_taken_nothing_is_signalled() {
        let g = Gated::new(true);
        let mut log = log_with(&g, "full");
        let now = Rc::new(Cell::new(0u64));
        let clock = || now.get();
        let (last, mut f) = world(50, true);
        let mut plans = vec![];
        for k in 0..SLOTS as i32 {
            let (p, fk) = world(60 + 2 * k, true);
            f.alive.extend(fk.alive);
            f.ignores_term.extend(fk.ignores_term);
            plans.push(p);
        }
        let mut os = Timed {
            f,
            now: now.clone(),
        };
        let mut e = Escalations::new();
        for p in plans {
            assert!(!e.start(&mut os, pending(p), &clock, &mut log).skipped);
        }
        assert!(e.start(&mut os, pending(last), &clock, &mut log).skipped);
        assert!(!os.f.sent.iter().any(|&(pid, _)| pid == 50 || pid == 51));
    }
}
