//! The kill path (`docs/history/lifeboat-design-and-experiments.md` section 4): SIGSTOP the victim's group and tree, SIGTERM then SIGCONT (so a
//! stopped process receives the TERM), wait up to 5 s, then SIGKILL the group and every descendant still alive.
//!
//! Identity: (pid, start time, uid) is read again just before every signal to every pid; a mismatch, or uid 0,
//! skips that signal (and, for the victim, the whole kill). SIGCONT is the exception: it goes to all that got the
//! SIGSTOP, also when the uid changed since (`resume`). Before SIGKILL each pid's executable path is read
//! again and checked against the hard protect list (a process that exec'd into a protected binary since the plan
//! is spared). A group signal is used only when the group's leader is in the kill set with its identity checked
//! AND a fresh listing of the group (`kern.proc.all`, into a buffer allocated at start) shows no member outside
//! the kill set; otherwise each process is signalled on its own (2026-12-12 review: kill(-pg) reaches members
//! forked after the plan).
//!
//! No I/O before a signal (2026-12-12, docs/history/survival-scenarios.md row 4): SIGSTOP, SIGTERM and SIGCONT go out back
//! to back, and the step callback (the daemon's `stop`, `term` and `kill` lines) runs AFTER the signals of its step.
//! The daemon does not wait on its poll thread: `begin` sends STOP, TERM, CONT, and `crate::escalate` checks the
//! deadline each poll tick and calls `kill_step`. The kill set is built in a fixed array: no allocation, no child
//! process. The system is behind the `Os` trait, so tests run the whole sequence against a fake.

use crate::buf::Buf;
use crate::table::Table;
use std::fmt::Write as _;

/// The most processes signalled for one victim (the old reaper's 512).
pub const MAX_KILL: usize = 512;
/// SIGTERM to SIGKILL.
pub const TERM_WAIT_MS: u64 = 5_000;
/// The tick at which a pending escalation is looked at, and the wait from SIGKILL to the survivor count.
pub const STEP_MS: u64 = 250;

pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;
pub const SIGSTOP: i32 = 17;
pub const SIGCONT: i32 = 19;

/// One member of the kill set: pid, start time (µs), uid.
pub type Member = (i32, u64, u32);

/// What the kill path needs from the system.
pub trait Os {
    /// (start time µs, effective uid) of `pid`, or None when it is gone or a zombie.
    fn identity(&self, pid: i32) -> Option<(u64, u32)>;
    /// kill(2); a negative pid is a process group.
    fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32>;
    fn sleep_ms(&mut self, ms: u64);
    /// Does every live process in group `pg` appear in `members` with the same start time? False when the
    /// process list cannot be read.
    fn group_within(&mut self, pg: i32, members: &[Member]) -> bool;
    /// Is `pid`'s executable now on the hard protect list (or unreadable)?
    fn now_protected(&mut self, pid: i32, uid: u32) -> bool;
    /// The same, except that a `/bin/` shell protected by nothing else does not count (`protect::shell_only`): a
    /// policy group kill named by a pid line (`Plan::shells_ok`).
    fn now_protected_but_shell(&mut self, pid: i32, uid: u32) -> bool;
    /// Is `pid`'s executable now on the last-resort protect list (or unreadable)?
    fn now_last_resort_protected(&mut self, pid: i32) -> bool;
}

/// The real system: bold-sys, with buffers the daemon allocated at start.
pub struct RealOs<'a> {
    pub kinfo: &'a mut [u8],
    pub path: &'a mut [u8],
    pub self_pid: i32,
    /// The rules' `protect` list, which the last-resort tier honours too (`protect::last_resort_listed`).
    pub protect: &'a [crate::rules::Matcher],
    /// The role uids from `roles.json` (`protect::is_role`), for the hard list's check just before a signal.
    pub roles: &'a [u32],
}

impl Os for RealOs<'_> {
    fn identity(&self, pid: i32) -> Option<(u64, u32)> {
        bold_sys::identity(pid)
    }
    fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32> {
        bold_sys::send_signal(pid, sig)
    }
    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    fn group_within(&mut self, pg: i32, members: &[Member]) -> bool {
        let Some(n) = bold_sys::proc_table_into(self.kinfo) else {
            return false;
        };
        let recs = self.kinfo.get(..n).unwrap_or(&[]);
        bold_sys::kinfo_records(recs)
            .filter(|k| k.pgid == pg && k.stat != 5)
            .all(|k| members.iter().any(|m| m.0 == k.pid && m.1 == k.start_us))
    }
    fn now_protected(&mut self, pid: i32, uid: u32) -> bool {
        let len = bold_sys::exe_path_into(pid, self.path).unwrap_or(0);
        let path = self.path.get(..len).unwrap_or(&[]);
        crate::protect::hard(pid, uid, self.self_pid, path, self.roles).is_some()
    }
    fn now_protected_but_shell(&mut self, pid: i32, uid: u32) -> bool {
        let len = bold_sys::exe_path_into(pid, self.path).unwrap_or(0);
        let path = self.path.get(..len).unwrap_or(&[]);
        crate::protect::hard(pid, uid, self.self_pid, path, self.roles).is_some()
            && !crate::protect::shell_only(pid, uid, self.self_pid, path, self.roles)
    }
    fn now_last_resort_protected(&mut self, pid: i32) -> bool {
        let len = bold_sys::exe_path_into(pid, self.path).unwrap_or(0);
        let path = self.path.get(..len).unwrap_or(&[]);
        crate::protect::last_resort_listed(pid, self.self_pid, path, self.protect).is_some()
    }
}

/// The victim and what goes with it.
#[derive(Clone, Copy)]
pub struct Plan {
    /// The victim, then each eligible descendant.
    pub members: [Member; MAX_KILL],
    pub n: usize,
    /// The process group to signal as a whole (its leader is a member), when the table showed it whole.
    pub group: Option<i32>,
    /// Descendants that did not fit.
    pub dropped: usize,
    /// `/bin/` shells are in the set and are not spared at SIGKILL (a policy pid line named the group: `group_plan`).
    pub shells_ok: bool,
}

impl Plan {
    pub fn members(&self) -> &[Member] {
        self.members.get(..self.n).unwrap_or(&[])
    }
}

/// Build the kill set of row `v`: the victim, then every eligible row whose ancestor chain (through scoped,
/// unprotected rows) reaches it. `own_pgid`: the lifeboat's group, never signalled.
pub fn plan(t: &Table, v: usize, own_pgid: i32) -> Option<Plan> {
    let victim = t.get(v)?;
    let mut p = Plan {
        members: [(0, 0, 0); MAX_KILL],
        n: 0,
        group: None,
        dropped: 0,
        shells_ok: false,
    };
    if let Some(slot) = p.members.get_mut(0) {
        *slot = (victim.pid, victim.start_us, victim.uid);
        p.n = 1;
    }
    for (i, q) in t.procs.iter().enumerate() {
        if i == v || !q.eligible() || !t.is_descendant(i, v) {
            continue;
        }
        match p.members.get_mut(p.n) {
            Some(slot) => {
                *slot = (q.pid, q.start_us, q.uid);
                p.n = p.n.saturating_add(1);
            }
            None => p.dropped = p.dropped.saturating_add(1),
        }
    }
    let pg = victim.pgid;
    if pg > 1 && pg != own_pgid && p.dropped == 0 {
        let in_set = |pid: i32| p.members().iter().any(|m| m.0 == pid);
        let all_in = t
            .procs
            .iter()
            .filter(|q| q.pgid == pg)
            .all(|q| in_set(q.pid));
        if all_in && in_set(pg) {
            p.group = Some(pg);
        }
    }
    Some(p)
}

/// The kill set of a policy target with `"unit": "group"` (`docs/history/lifeboat-design-and-experiments.md`, "The policy file"): row `v` must
/// lead its process group (pid == pgid; else None, and the caller kills it as a process). The set is the leader,
/// every live member of the group, and every live descendant of those, all of the leader's uid. A row that is
/// protected stays out and is a wall (nothing under it joins), except that with `shells_ok` (a policy pid line
/// named this group, with its start time) a `/bin/` shell protected by nothing else (`Proc::shell`) is a member
/// like any other. The group is signalled whole only when every live member is in the set. No allocation.
pub fn group_plan(t: &Table, v: usize, own_pgid: i32, shells_ok: bool) -> Option<Plan> {
    let leader = t.get(v)?;
    let pg = leader.pid;
    if leader.pgid != pg || pg <= 1 || pg == own_pgid {
        return None;
    }
    let uid = leader.uid;
    let allowed = |q: &crate::table::Proc| {
        q.scoped
            && q.uid == uid
            && uid != 0
            && q.stat != 5
            && q.pid > 1
            && q.pgid != own_pgid
            && (!q.protected || (shells_ok && q.shell))
    };
    let mut p = Plan {
        members: [(0, 0, 0); MAX_KILL],
        n: 0,
        group: None,
        dropped: 0,
        shells_ok,
    };
    if let Some(slot) = p.members.get_mut(0) {
        *slot = (leader.pid, leader.start_us, leader.uid);
        p.n = 1;
    }
    for (i, q) in t.procs.iter().enumerate() {
        if i == v || !allowed(q) {
            continue;
        }
        // In the group, or below a member through allowed rows only.
        let mut cur = *q;
        let mut inside = false;
        for _ in 0..crate::table::MAX_DEPTH {
            if cur.pgid == pg {
                inside = true;
                break;
            }
            match t.find(cur.ppid).and_then(|k| t.get(k)) {
                Some(up) if up.pid != cur.pid && allowed(up) => cur = *up,
                _ => break,
            }
        }
        if !inside {
            continue;
        }
        match p.members.get_mut(p.n) {
            Some(slot) => {
                *slot = (q.pid, q.start_us, q.uid);
                p.n = p.n.saturating_add(1);
            }
            None => p.dropped = p.dropped.saturating_add(1),
        }
    }
    if p.dropped == 0 {
        let in_set = |pid: i32| p.members().iter().any(|m| m.0 == pid);
        let whole = t
            .procs
            .iter()
            .filter(|q| q.pgid == pg && q.stat != 5)
            .all(|q| in_set(q.pid));
        if whole {
            p.group = Some(pg);
        }
    }
    Some(p)
}

/// What one kill did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Outcome {
    /// The victim's identity did not match before the first signal: nothing was sent.
    pub skipped: bool,
    /// Members alive (with their identity) just before each step's signals; `killed` without the spared ones.
    pub stopped: usize,
    pub termed: usize,
    pub killed: usize,
    /// Signals not sent because a pid's start time or uid no longer matched.
    pub mismatches: usize,
    /// Members spared at SIGKILL because their executable is now protected.
    pub spared: usize,
    /// Group signals replaced by per-pid signals because the group had a member outside the kill set.
    pub group_fallbacks: usize,
    /// The victim and its tree were gone before the SIGKILL step.
    pub gone_after_term: bool,
    /// Still alive after SIGKILL (looked at once, 250 ms later).
    pub survivors: usize,
}

/// The steps, each told to `step` after its signals (the daemon logs there; a failed write never stops the kill).
/// Stop and Term are both told after SIGCONT, so nothing is written while the tree is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Stop,
    Term,
    Kill,
}

fn same(os: &impl Os, m: &Member) -> bool {
    m.2 != 0 && os.identity(m.0) == Some((m.1, m.2))
}

/// Who one step's signal went to.
struct Sent {
    /// Members alive (with their identity) just before the signals, less the spared ones.
    alive: usize,
    /// It also went to the process group.
    group: bool,
    /// The members that did not get it.
    skip: [bool; MAX_KILL],
}

/// Signal the group (when still safe) and each member (each checked). `spare`: re-check the path first (SIGKILL).
fn hit(os: &mut impl Os, p: &Plan, sig: i32, spare: bool, o: &mut Outcome) -> Sent {
    let mut alive = 0usize;
    let mut group = false;
    let mut skip = [false; MAX_KILL];
    for (k, m) in p.members().iter().enumerate() {
        if same(os, m) {
            if spare
                && (if p.shells_ok {
                    os.now_protected_but_shell(m.0, m.2)
                } else {
                    os.now_protected(m.0, m.2)
                })
            {
                if let Some(s) = skip.get_mut(k) {
                    *s = true;
                }
                o.spared = o.spared.saturating_add(1);
            } else {
                alive = alive.saturating_add(1);
            }
        } else {
            if let Some(s) = skip.get_mut(k) {
                *s = true;
            }
            if os.identity(m.0).is_some() {
                // Alive with another start time or uid: reused or changed. (Gone is not a mismatch.)
                o.mismatches = o.mismatches.saturating_add(1);
            }
        }
    }
    if let Some(pg) = p.group {
        let leader_ok = p
            .members()
            .iter()
            .enumerate()
            .any(|(k, m)| m.0 == pg && !skip.get(k).copied().unwrap_or(true));
        let none_skipped = !skip.iter().take(p.n).any(|s| *s);
        if leader_ok && none_skipped && os.group_within(pg, p.members()) {
            let _ = os.signal(pg.saturating_neg(), sig);
            group = true;
        } else {
            o.group_fallbacks = o.group_fallbacks.saturating_add(1);
        }
    }
    // Each checked member also gets its own signal (after a group signal this reaches a member that left the
    // group with setpgid; a second signal to one that got it is harmless).
    for (k, m) in p.members().iter().enumerate() {
        if !skip.get(k).copied().unwrap_or(true) {
            let _ = os.signal(m.0, sig);
        }
    }
    Sent { alive, group, skip }
}

/// SIGCONT to everything that the SIGSTOP reached, or it would stay stopped for good. The group gets it without a new
/// listing: a process forked between the listing and the SIGSTOP is stopped too, and is not in the plan. A member gets
/// it when its start time still matches: an exec of a setuid program changes the uid, not the process.
fn resume(os: &mut impl Os, p: &Plan, stopped: &Sent) {
    if let Some(pg) = p.group.filter(|_| stopped.group) {
        let _ = os.signal(pg.saturating_neg(), SIGCONT);
    }
    for (m, skipped) in p.members().iter().zip(&stopped.skip) {
        if !skipped && os.identity(m.0).is_some_and(|(start, _)| start == m.1) {
            let _ = os.signal(m.0, SIGCONT);
        }
    }
}

/// Members still alive with their identity.
pub fn left(os: &impl Os, p: &Plan) -> usize {
    p.members().iter().filter(|m| same(os, m)).count()
}

/// The first half: the victim's identity, then SIGSTOP, SIGTERM and SIGCONT back to back, no I/O. `skipped`: the
/// victim no longer matched and nothing was sent. The caller logs `stop` and `term` after this returns.
pub fn begin(os: &mut impl Os, p: &Plan) -> Outcome {
    let mut o = Outcome::default();
    let Some(v) = p.members().first().copied() else {
        o.skipped = true;
        return o;
    };
    if !same(os, &v) {
        o.skipped = true;
        return o;
    }
    let stopped = hit(os, p, SIGSTOP, false, &mut o);
    o.stopped = stopped.alive;
    o.termed = hit(os, p, SIGTERM, false, &mut o).alive;
    // A stopped process does not act on SIGTERM until it runs again.
    resume(os, p, &stopped);
    o
}

/// The SIGKILL step: every member still matching, a hard-protected one spared. The caller logs `kill` after it.
pub fn kill_step(os: &mut impl Os, p: &Plan, o: &mut Outcome) {
    o.killed = hit(os, p, SIGKILL, true, o).alive;
}

/// Who a single-process kill may choose, and the protect list it reads again just before the signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// The uid-scoped rules (`decide::Why::CpuSpin`, `IoHog`, `DiskFill`): never uid 0, never `protect::hard`.
    Hard,
    /// The last-resort tier: any uid (it exists for root holders), never `protect::last_resort`.
    LastResort,
}

/// What one single-process kill did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillOutcome {
    /// SIGKILL went to the pid.
    Killed,
    /// The pid is gone, or now has another start time or uid: nothing was sent.
    Mismatch,
    /// Its executable is now on the protect list (an exec since the plan), or a pid or uid the kill never touches:
    /// nothing was sent.
    Spared,
    /// kill(2) failed with this errno.
    Failed(i32),
}

impl KillOutcome {
    /// The log's event. Only `kill` is a kill: `Counts` and every reader of the log count that word.
    pub fn ev(self) -> &'static str {
        match self {
            KillOutcome::Killed => "kill",
            KillOutcome::Failed(_) => "kill-failed",
            KillOutcome::Mismatch | KillOutcome::Spared => "skip",
        }
    }

    /// What a kill line's reason ends with.
    pub fn say<const N: usize>(self, b: &mut Buf<N>) {
        let _ = match self {
            KillOutcome::Killed => write!(b, "; SIGKILL sent"),
            KillOutcome::Failed(e) => write!(b, "; SIGKILL failed: errno {e}"),
            KillOutcome::Mismatch => write!(b, "; not signalled: the pid is gone or changed"),
            KillOutcome::Spared => write!(b, "; not signalled: it now runs a protected binary"),
        };
    }
}

/// One process, SIGKILL at once (`docs/history/lifeboat-design-and-experiments.md`, "The last-resort tier"; call it through
/// `Log::kill_one`, which keeps the kill record). No SIGSTOP (it frees nothing) and no SIGTERM grace (there is no
/// time). Never a process group, never a descendant. (start time, uid) is read again first and must equal the plan's,
/// then the executable path is read again against `list`. No allocation, no I/O besides those reads and the signal.
pub fn one(os: &mut impl Os, m: Member, list: List) -> KillOutcome {
    if m.0 <= 1 || (list == List::Hard && m.2 == 0) {
        return KillOutcome::Spared;
    }
    if os.identity(m.0) != Some((m.1, m.2)) {
        return KillOutcome::Mismatch;
    }
    let protected = match list {
        List::Hard => os.now_protected(m.0, m.2),
        List::LastResort => os.now_last_resort_protected(m.0),
    };
    if protected {
        return KillOutcome::Spared;
    }
    match os.signal(m.0, SIGKILL) {
        Ok(()) => KillOutcome::Killed,
        Err(e) => KillOutcome::Failed(e),
    }
}

/// A last-resort group kill: every live member of process group `pgid`, collected from the poll's table.
#[derive(Clone, Copy)]
pub struct GroupPlan {
    pub pgid: i32,
    /// The leader first, then the other members in table order.
    pub members: [Member; MAX_KILL],
    pub n: usize,
}

impl GroupPlan {
    pub fn members(&self) -> &[Member] {
        self.members.get(..self.n).unwrap_or(&[])
    }
}

/// Collect the live members (not zombies) of group `pgid` from `t`, the leader first. None for a pgid of 0 or 1,
/// the lifeboat's own group, a group whose leader is not in the table, or one with more than `MAX_KILL` live
/// members. The array is on the stack: no allocation.
pub fn last_resort_group_plan(t: &Table, pgid: i32, own_pgid: i32) -> Option<GroupPlan> {
    if pgid <= 1 || pgid == own_pgid {
        return None;
    }
    let leader = t
        .get(t.find(pgid)?)
        .filter(|l| l.pgid == pgid && l.stat != 5)?;
    let mut p = GroupPlan {
        pgid,
        members: [(0, 0, 0); MAX_KILL],
        n: 0,
    };
    let rest = t
        .procs
        .iter()
        .filter(|q| q.pgid == pgid && q.stat != 5 && q.pid != pgid);
    for q in std::iter::once(leader).chain(rest) {
        let slot = p.members.get_mut(p.n)?;
        *slot = (q.pid, q.start_us, q.uid);
        p.n = p.n.saturating_add(1);
    }
    Some(p)
}

/// What one last-resort group kill did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct GroupOutcome {
    /// Nothing was sent, and why.
    pub refused: Option<&'static str>,
    /// SIGKILL also went to the process group (kill(-pgid)).
    pub group_signal: bool,
    /// Members sent SIGKILL by pid, and those where kill(2) failed.
    pub killed: usize,
    pub failed: usize,
    /// Members gone before the signal (not an error), and members alive with another start time or uid (not
    /// signalled).
    pub gone: usize,
    pub mismatches: usize,
}

/// The last-resort group kill (`docs/history/lifeboat-design-and-experiments.md`, "The last-resort tier"): SIGKILL to every member of the plan,
/// any uid, at once (no SIGSTOP, no SIGTERM grace). Before any signal: the leader's (start time, uid) must equal
/// the plan's, and every member whose identity still matches is checked against `protect::last_resort`; if the
/// leader changed or any member now runs a protected binary, NOTHING is sent. Then, when no member changed and a
/// fresh listing shows no live process in the group outside the plan, one kill(-pgid, SIGKILL); and in every case a
/// SIGKILL to each matching member by pid (a member that left the group still dies; one that joined after the plan
/// is reached only through the group signal, which the fresh listing allows only when there is none). No
/// allocation; the only I/O is those reads and the signals.
pub fn last_resort_group_kill(os: &mut impl Os, p: &GroupPlan) -> GroupOutcome {
    let mut o = GroupOutcome::default();
    let pg = p.pgid;
    if pg <= 1 {
        o.refused = Some("pgid 0 or 1");
        return o;
    }
    let leader = p.members().first().copied();
    if !leader.is_some_and(|l| l.0 == pg && os.identity(l.0) == Some((l.1, l.2))) {
        o.refused = Some("the group's leader is gone or changed");
        return o;
    }
    let mut send = [false; MAX_KILL];
    for (k, m) in p.members().iter().enumerate() {
        if m.0 <= 1 {
            o.refused = Some("a member is pid 0 or 1");
            return o;
        }
        match os.identity(m.0) {
            Some(id) if id == (m.1, m.2) => {
                if os.now_last_resort_protected(m.0) {
                    o.refused = Some("a member now runs a protected binary");
                    return o;
                }
                if let Some(s) = send.get_mut(k) {
                    *s = true;
                }
            }
            Some(_) => o.mismatches = o.mismatches.saturating_add(1),
            None => o.gone = o.gone.saturating_add(1),
        }
    }
    if o.mismatches == 0 && os.group_within(pg, p.members()) {
        o.group_signal = os.signal(pg.saturating_neg(), SIGKILL).is_ok();
    }
    for (k, m) in p.members().iter().enumerate() {
        if send.get(k).copied().unwrap_or(false) {
            match os.signal(m.0, SIGKILL) {
                Ok(()) => o.killed = o.killed.saturating_add(1),
                // Already dead from the group signal: the pid is gone (a zombie until reaped still matches).
                Err(_) if o.group_signal => o.killed = o.killed.saturating_add(1),
                Err(_) => o.failed = o.failed.saturating_add(1),
            }
        }
    }
    o
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
pub(crate) mod tests {
    use super::*;
    use crate::table::tests::{p as row, table};
    use std::collections::HashMap;

    /// A fake world: pid -> (start, uid); a process dies on KILL, and on TERM unless it ignores TERM.
    pub(crate) struct Fake {
        pub alive: HashMap<i32, (u64, u32)>,
        pub ignores_term: Vec<i32>,
        /// pids that no signal ends (stuck in a system call).
        pub stuck: Vec<i32>,
        groups: HashMap<i32, i32>,
        pub sent: Vec<(i32, i32)>,
        /// Before the n-th identity call, replace this pid's identity (pid reuse, or a setuid exec).
        reuse_at: Option<(usize, i32, (u64, u32))>,
        calls: std::cell::Cell<usize>,
        /// pids whose executable is now protected (exec'd into /usr/bin/...).
        protected_now: Vec<i32>,
        /// pids that run a plain `/bin/` shell (protected, but not for a `shells_ok` plan).
        pub shell_now: Vec<i32>,
        /// pids that a SIGSTOP holds and no SIGCONT has resumed.
        stopped: Vec<i32>,
        /// This process (pid, start, group) is forked right after the next listing of a group.
        fork_after_listing: Option<(i32, u64, i32)>,
        /// Order of events, to check that no write happens while stopped (shared with a test's step callback).
        pub trace: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl Fake {
        pub fn new(rows: &[(i32, u64, i32)]) -> Fake {
            Fake {
                alive: rows.iter().map(|&(p, s, _)| (p, (s, 501))).collect(),
                groups: rows.iter().map(|&(p, _, g)| (p, g)).collect(),
                ignores_term: vec![],
                stuck: vec![],
                sent: vec![],
                reuse_at: None,
                calls: std::cell::Cell::new(0),
                protected_now: vec![],
                shell_now: vec![],
                stopped: vec![],
                fork_after_listing: None,
                trace: std::rc::Rc::default(),
            }
        }
        fn deliver(&mut self, pid: i32, sig: i32) {
            if self.stuck.contains(&pid) {
                return;
            }
            if sig == SIGSTOP {
                self.stopped.push(pid);
            } else if sig == SIGCONT {
                self.stopped.retain(|p| *p != pid);
            }
            if sig == SIGKILL || (sig == SIGTERM && !self.ignores_term.contains(&pid)) {
                self.alive.remove(&pid);
            }
        }
    }

    impl Os for Fake {
        fn identity(&self, pid: i32) -> Option<(u64, u32)> {
            let n = self.calls.get() + 1;
            self.calls.set(n);
            if let Some((at, p, id)) = self.reuse_at {
                if n >= at && p == pid {
                    return Some(id);
                }
            }
            self.alive.get(&pid).copied()
        }
        fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32> {
            self.sent.push((pid, sig));
            self.trace.borrow_mut().push(format!("sig {sig}"));
            if pid < 0 {
                let members: Vec<i32> = self
                    .groups
                    .iter()
                    .filter(|(_, g)| **g == -pid)
                    .map(|(p, _)| *p)
                    .collect();
                for m in members {
                    self.deliver(m, sig);
                }
            } else if self.alive.contains_key(&pid) {
                self.deliver(pid, sig);
            } else {
                return Err(3);
            }
            Ok(())
        }
        fn sleep_ms(&mut self, _: u64) {}
        fn group_within(&mut self, pg: i32, members: &[Member]) -> bool {
            let within = self
                .groups
                .iter()
                .filter(|(p, g)| **g == pg && self.alive.contains_key(p))
                .all(|(p, _)| {
                    members
                        .iter()
                        .any(|m| m.0 == *p && Some(m.1) == self.alive.get(p).map(|a| a.0))
                });
            if let Some((p, start, g)) = self.fork_after_listing.take() {
                self.alive.insert(p, (start, 501));
                self.groups.insert(p, g);
            }
            within
        }
        fn now_protected(&mut self, pid: i32, _: u32) -> bool {
            self.protected_now.contains(&pid) || self.shell_now.contains(&pid)
        }
        fn now_protected_but_shell(&mut self, pid: i32, _: u32) -> bool {
            self.protected_now.contains(&pid)
        }
        fn now_last_resort_protected(&mut self, pid: i32) -> bool {
            self.protected_now.contains(&pid)
        }
    }

    /// The whole sequence for one victim in one call: `begin`, the wait, `kill_step`, as `crate::escalate` does it over
    /// its ticks. `step` runs after the signals of each step: Stop and Term after SIGCONT, Kill after SIGKILL.
    fn run(os: &mut impl Os, p: &Plan, mut step: impl FnMut(Step, &Plan)) -> Outcome {
        let mut o = begin(os, p);
        if o.skipped {
            return o;
        }
        step(Step::Stop, p);
        step(Step::Term, p);
        let mut waited = 0u64;
        while waited < TERM_WAIT_MS && left(os, p) > 0 {
            os.sleep_ms(STEP_MS);
            waited = waited.saturating_add(STEP_MS);
        }
        if left(os, p) == 0 {
            o.gone_after_term = true;
            return o;
        }
        kill_step(os, p, &mut o);
        step(Step::Kill, p);
        os.sleep_ms(STEP_MS);
        o.survivors = left(os, p);
        o
    }

    fn sigs(f: &Fake) -> Vec<i32> {
        f.sent.iter().map(|(_, s)| *s).collect()
    }

    #[test]
    fn the_set_is_the_victim_and_its_eligible_descendants_and_the_group_only_when_whole() {
        // 10 leads group 10 with child 11 and grandchild 12; 13 is protected under 11; 20 is unrelated.
        let mut prot = row(13, 11, 0);
        prot.protected = true;
        prot.pgid = 10;
        let mut c = row(11, 10, 0);
        c.pgid = 10;
        let mut g = row(12, 11, 0);
        g.pgid = 10;
        let t = table(&[row(10, 1, 0), c, g, prot, row(20, 1, 0)]);
        let pl = plan(&t, 0, 999).unwrap();
        let pids: Vec<i32> = pl.members().iter().map(|m| m.0).collect();
        assert_eq!(
            pids,
            [10, 11, 12],
            "the protected child and the stranger are out"
        );
        assert_eq!(
            pl.group, None,
            "a protected member of group 10 forbids the group signal"
        );
        let t = table(&[row(10, 1, 0), c, g, row(20, 1, 0)]);
        assert_eq!(plan(&t, 0, 999).unwrap().group, Some(10));
        assert_eq!(plan(&t, 0, 10).unwrap().group, None, "never our own group");
        let mut sh = row(30, 1, 0);
        sh.pgid = 30;
        let mut kid = row(31, 30, 0);
        kid.pgid = 30;
        let t = table(&[sh, kid]);
        assert_eq!(plan(&t, 1, 999).unwrap().group, None);
    }

    #[test]
    fn stop_term_cont_go_back_to_back_then_the_lines_then_kill_then_its_line() {
        let t = table(&[row(10, 1, 0), row(11, 10, 0)]);
        let pl = plan(&t, 0, 999).unwrap();
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.ignores_term = vec![10];
        let trace = f.trace.clone();
        let tr = trace.clone();
        let mut steps = vec![];
        let o = run(&mut f, &pl, |s, _| {
            steps.push(s);
            tr.borrow_mut().push(format!("log {s:?}"));
        });
        assert_eq!(steps, [Step::Stop, Step::Term, Step::Kill]);
        let s = sigs(&f);
        let first = |sig| s.iter().position(|x| *x == sig).unwrap();
        let last = |sig| s.iter().rposition(|x| *x == sig).unwrap();
        assert!(first(SIGSTOP) < first(SIGTERM) && last(SIGTERM) < first(SIGCONT));
        assert!(first(SIGCONT) < first(SIGKILL));
        assert!(f.alive.is_empty());
        assert_eq!(
            (o.killed, o.survivors, o.skipped),
            (1, 0, false),
            "only 10 was left for KILL"
        );
        // No line before a signal: the first event is SIGSTOP; the STOP and TERM lines come after the last SIGCONT
        // (nothing is written while the tree is stopped), and the KILL line after the SIGKILL.
        let all: Vec<String> = trace.borrow().clone();
        let at = |x: &str| all.iter().position(|e| e == x).unwrap();
        let last_cont = all
            .iter()
            .rposition(|e| *e == format!("sig {SIGCONT}"))
            .unwrap();
        let first_kill = all
            .iter()
            .position(|e| *e == format!("sig {SIGKILL}"))
            .unwrap();
        assert_eq!(all[0], format!("sig {SIGSTOP}"), "{all:?}");
        assert!(
            last_cont < at("log Stop") && at("log Stop") < at("log Term"),
            "{all:?}"
        );
        assert!(
            at("log Term") < first_kill && first_kill < at("log Kill"),
            "{all:?}"
        );
        // Negative control: the trace does see a line placed before a signal (the assertion above can fail).
        let mut g = Fake::new(&[(10, 1010, 10)]);
        g.trace.borrow_mut().push("log early".into());
        let _ = begin(&mut g, &plan(&table(&[row(10, 1, 0)]), 0, 999).unwrap());
        assert_eq!(g.trace.borrow()[0], "log early");
        // A tree that leaves on TERM never gets a KILL.
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        let o = run(&mut f, &pl, |_, _| {});
        assert!(o.gone_after_term && !sigs(&f).contains(&SIGKILL));
    }

    #[test]
    fn a_start_time_or_uid_mismatch_aborts_or_skips_the_signal() {
        let t = table(&[row(10, 1, 0), row(11, 10, 0)]);
        let pl = plan(&t, 0, 999).unwrap();
        // The victim's pid now belongs to another process: nothing is sent at all.
        let mut f = Fake::new(&[(10, 5555, 10), (11, 1011, 11)]);
        assert!(run(&mut f, &pl, |_, _| {}).skipped);
        assert!(f.sent.is_empty(), "no signal to a reused pid");
        // Same start, another uid (a setuid exec): nothing is sent.
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.alive.insert(10, (1010, 502));
        assert!(run(&mut f, &pl, |_, _| {}).skipped);
        assert!(f.sent.is_empty(), "no signal when the uid changed");
        // Uid 0 is never signalled, even when the plan said 0 (it cannot, but the check holds on its own).
        let mut root_plan = pl;
        root_plan.members[0].2 = 0;
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.alive.insert(10, (1010, 0));
        assert!(run(&mut f, &root_plan, |_, _| {}).skipped);
        // The child's uid changes between STOP and TERM: it is resumed, and gets no TERM and no KILL.
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.ignores_term = vec![10];
        f.reuse_at = Some((5, 11, (1011, 0)));
        let o = run(&mut f, &pl, |_, _| {});
        assert!(o.mismatches >= 1);
        let to_11: Vec<i32> = f.sent.iter().filter(|s| s.0 == 11).map(|s| s.1).collect();
        assert_eq!(to_11, [SIGSTOP, SIGCONT]);
        assert!(!f.stopped.contains(&11));
        // Another process has the pid by then (another start time): it gets nothing.
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.reuse_at = Some((5, 11, (7777, 501)));
        run(&mut f, &pl, |_, _| {});
        let to_11: Vec<i32> = f.sent.iter().filter(|s| s.0 == 11).map(|s| s.1).collect();
        assert_eq!(to_11, [SIGSTOP]);
        // Negative control: the same plan with matching identities signals 11.
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        run(&mut f, &pl, |_, _| {});
        assert!(f.sent.iter().any(|&(p, s)| p == 11 && s == SIGTERM));
    }

    #[test]
    fn a_group_with_a_member_the_plan_missed_is_signalled_pid_by_pid() {
        // 10 leads group 10; 12 joined the group after the table was read (not in the plan).
        let t = table(&[row(10, 1, 0)]);
        let pl = plan(&t, 0, 999).unwrap();
        assert_eq!(pl.group, Some(10));
        let mut f = Fake::new(&[(10, 1010, 10), (12, 1012, 10)]);
        let o = run(&mut f, &pl, |_, _| {});
        assert!(
            f.alive.contains_key(&12),
            "the late member is not killed through the group"
        );
        assert!(!f.sent.iter().any(|&(p, _)| p < 0), "{:?}", f.sent);
        assert!(o.group_fallbacks >= 1);
        // Negative control: with no late member the group signal is used.
        let mut f = Fake::new(&[(10, 1010, 10)]);
        run(&mut f, &pl, |_, _| {});
        assert!(f.sent.iter().any(|&(p, _)| p == -10));
    }

    #[test]
    fn a_process_forked_just_before_the_group_stop_is_resumed() {
        let t = table(&[row(10, 1, 0)]);
        let pl = plan(&t, 0, 999).unwrap();
        let mut f = Fake::new(&[(10, 1010, 10)]);
        f.fork_after_listing = Some((12, 1012, 10));
        run(&mut f, &pl, |_, _| {});
        assert!(f.sent.contains(&(-10, SIGSTOP)), "{:?}", f.sent);
        assert!(f.alive.contains_key(&12), "it is not in the plan");
        assert!(!f.stopped.contains(&12), "{:?}", f.sent);
    }

    #[test]
    fn a_member_that_exec_d_into_a_protected_binary_is_spared_at_kill() {
        let t = table(&[row(10, 1, 0), row(11, 10, 0)]);
        let pl = plan(&t, 0, 999).unwrap();
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.ignores_term = vec![10, 11];
        f.protected_now = vec![11];
        let o = run(&mut f, &pl, |_, _| {});
        assert_eq!(o.spared, 1);
        assert!(!f.sent.contains(&(11, SIGKILL)) && f.sent.contains(&(10, SIGKILL)));
        // Negative control: unprotected, it is killed.
        let mut f = Fake::new(&[(10, 1010, 10), (11, 1011, 11)]);
        f.ignores_term = vec![10, 11];
        run(&mut f, &pl, |_, _| {});
        assert!(f.sent.contains(&(11, SIGKILL)));
    }

    /// A terminal session: shell 10 leads group 10; tool 11 (group 10); a Bash-tool shell 12 in its own group 12
    /// under 11, with child 13 (group 12); 14 is another uid's process in group 10; 20 is a stranger.
    fn session() -> Table {
        let mk = |pid: i32, ppid: i32, pgid: i32| {
            let mut r = row(pid, ppid, 0);
            r.pgid = pgid;
            r
        };
        let mut sh = mk(10, 1, 10);
        sh.protected = true;
        sh.shell = true;
        sh.shell_unit = true;
        let mut inner = mk(12, 11, 12);
        inner.protected = true;
        inner.shell = true;
        let mut other = mk(14, 10, 10);
        other.uid = 502;
        other.scoped = false;
        table(&[
            sh,
            mk(11, 10, 10),
            inner,
            mk(13, 12, 12),
            other,
            mk(20, 1, 20),
        ])
    }

    #[test]
    fn a_group_plan_takes_the_group_and_its_descendants_and_shells_only_when_named() {
        let t = session();
        let pids = |p: &Plan| p.members().iter().map(|m| m.0).collect::<Vec<_>>();
        let pl = group_plan(&t, 0, 999, true).unwrap();
        assert_eq!(
            pids(&pl),
            [10, 11, 12, 13],
            "the inner shell and its child too"
        );
        assert!(pl.shells_ok);
        assert_eq!(
            pl.group, None,
            "the other uid's member of group 10 forbids the group signal"
        );
        // Negative controls: without shells_ok a shell is a wall (12 and everything under it stay out); a row that
        // does not lead its group gets no group plan; our own group never.
        let pl = group_plan(&t, 0, 999, false).unwrap();
        assert_eq!(
            pids(&pl),
            [10, 11],
            "the leader is the caller's choice; the inner shell is a wall"
        );
        assert!(
            group_plan(&t, 1, 999, true).is_none(),
            "11 does not lead group 10"
        );
        assert!(group_plan(&t, 0, 10, true).is_none());
        // With only this uid in the group, it is signalled whole.
        let mut t2 = session();
        t2.procs.retain(|q| q.pid != 14);
        t2.build_index();
        assert_eq!(group_plan(&t2, 0, 999, true).unwrap().group, Some(10));
    }

    #[test]
    fn a_named_group_kills_its_shells_and_an_unnamed_one_spares_them() {
        let t = session();
        let pl = group_plan(&t, 0, 999, true).unwrap();
        let world = || {
            let mut f = Fake::new(&[
                (10, 1010, 10),
                (11, 1011, 10),
                (12, 1012, 12),
                (13, 1013, 12),
            ]);
            f.ignores_term = vec![10, 11, 12, 13];
            f.shell_now = vec![10, 12];
            f
        };
        let mut f = world();
        let o = run(&mut f, &pl, |_, _| {});
        assert_eq!(o.spared, 0);
        assert!(f.alive.is_empty(), "every member died: {:?}", f.alive);
        // Negative control: the same members in a plan without shells_ok: the shells are spared at SIGKILL.
        let mut plain = pl;
        plain.shells_ok = false;
        let mut f = world();
        let o = run(&mut f, &plain, |_, _| {});
        assert_eq!(o.spared, 2);
        assert!(f.alive.contains_key(&10) && f.alive.contains_key(&12));
        // A member reused by another uid is never signalled (the identity check before every signal).
        let mut f = world();
        f.alive.insert(13, (1013, 502));
        run(&mut f, &pl, |_, _| {});
        assert!(!f.sent.iter().any(|&(p, _)| p == 13), "{:?}", f.sent);
    }

    /// Group 50: leader 50 and members 51, 52; 60 is a stranger in its own group.
    fn group_world() -> (Table, Fake) {
        let rows: Vec<_> = [(50, 50), (51, 50), (52, 50), (60, 60)]
            .iter()
            .map(|&(pid, pg)| {
                let mut r = row(pid, 1, 0);
                r.pgid = pg;
                r.start_us = 1000 + pid as u64;
                r
            })
            .collect();
        let f = Fake::new(&[
            (50, 1050, 50),
            (51, 1051, 50),
            (52, 1052, 50),
            (60, 1060, 60),
        ]);
        (table(&rows), f)
    }

    #[test]
    fn the_group_plan_is_the_leader_then_the_live_members() {
        let (t, _) = group_world();
        let pl = last_resort_group_plan(&t, 50, 999).unwrap();
        let pids: Vec<i32> = pl.members().iter().map(|m| m.0).collect();
        assert_eq!(pids, [50, 51, 52]);
        // Negative controls: our own group, pgid 0 and 1, a group with no leader row.
        assert!(last_resort_group_plan(&t, 50, 50).is_none());
        assert!(last_resort_group_plan(&t, 1, 999).is_none());
        assert!(last_resort_group_plan(&t, 0, 999).is_none());
        assert!(last_resort_group_plan(&t, 70, 999).is_none());
    }

    #[test]
    fn the_group_kill_sends_sigkill_to_every_member_and_the_group_only_when_the_listing_matches() {
        let (t, mut f) = group_world();
        let pl = last_resort_group_plan(&t, 50, 999).unwrap();
        let o = last_resort_group_kill(&mut f, &pl);
        assert_eq!(o.refused, None);
        assert!(o.group_signal);
        assert_eq!((o.killed, o.failed, o.gone, o.mismatches), (3, 0, 0, 0));
        assert!(f.sent.contains(&(-50, SIGKILL)));
        assert!(f.sent.iter().all(|&(_, s)| s == SIGKILL), "no STOP or TERM");
        assert!(
            f.alive.contains_key(&60) && f.alive.len() == 1,
            "the stranger lives"
        );
        // A member that joined after the plan: no group signal; the planned members die pid by pid.
        let (t, mut f) = group_world();
        let pl = last_resort_group_plan(&t, 50, 999).unwrap();
        f.alive.insert(53, (1053, 501));
        f.groups.insert(53, 50);
        let o = last_resort_group_kill(&mut f, &pl);
        assert!(!o.group_signal && o.killed == 3);
        assert!(f.alive.contains_key(&53), "the late member is not reached");
        assert!(!f.sent.iter().any(|&(p, _)| p < 0));
        // A member reused by another process: it is not signalled, and the group signal is not used.
        let (t, mut f) = group_world();
        let pl = last_resort_group_plan(&t, 50, 999).unwrap();
        f.alive.insert(52, (7777, 501));
        let o = last_resort_group_kill(&mut f, &pl);
        assert_eq!((o.mismatches, o.killed, o.group_signal), (1, 2, false));
        assert!(f.alive.contains_key(&52));
    }

    #[test]
    fn the_group_kill_sends_nothing_when_the_leader_changed_or_a_member_is_now_protected() {
        // A member exec'd into a protected binary since the plan: nothing at all is sent.
        let (t, mut f) = group_world();
        let pl = last_resort_group_plan(&t, 50, 999).unwrap();
        f.protected_now = vec![52];
        let o = last_resort_group_kill(&mut f, &pl);
        assert_eq!(o.refused, Some("a member now runs a protected binary"));
        assert!(f.sent.is_empty());
        // The leader's pid now belongs to another process: nothing is sent.
        let (t, mut f) = group_world();
        let pl = last_resort_group_plan(&t, 50, 999).unwrap();
        f.alive.insert(50, (9999, 501));
        assert!(last_resort_group_kill(&mut f, &pl).refused.is_some());
        assert!(f.sent.is_empty());
        // A hand-made plan for pgid 1 or with pid 1 in it: nothing is sent.
        let mut bad = pl;
        bad.pgid = 1;
        let mut f = group_world().1;
        assert!(last_resort_group_kill(&mut f, &bad).refused.is_some());
        let mut bad = pl;
        bad.members[1] = (1, 1001, 501);
        let mut f = group_world().1;
        f.alive.insert(1, (1001, 501));
        assert!(last_resort_group_kill(&mut f, &bad).refused.is_some());
        assert!(f.sent.is_empty());
        // Negative control: the same plan in an unchanged world is killed.
        let mut f = group_world().1;
        assert_eq!(last_resort_group_kill(&mut f, &pl).killed, 3);
    }
}
