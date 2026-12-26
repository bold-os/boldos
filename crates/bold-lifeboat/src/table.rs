//! The process table in fixed buffers, and the tree accounting (`docs/history/lifeboat-design-and-experiments.md` section 4; parity with the old
//! C reaper: footprint, CPU and writes summed over a process and its descendants).
//!
//! `Table::with_capacity` allocates once: `cap` rows and a pid index of the next power of two at least twice that.
//! The daemon sizes `cap` from `kern.maxproc` at start (`capacity_for`). `clear` and `push` never grow them (a full
//! table drops the rest of the rows and says so), so a poll allocates nothing.
//!
//! A process's tree is itself plus every descendant in scope, found through the parent pid. Every walk stops at a
//! protected row: a protected row's footprint is not added to its ancestors, and nothing under it joins an
//! ancestor's tree or kill set (2026-12-12 review: a protected shell between a victim and its children must not
//! carry a kill through). The one walk that passes a plain `/bin/` shell is the swarm rule's unit (`Table::unit_parent`,
//! `Proc::unit_cpu`): a demotion, never a kill. History (the growth window, the CPU clock, the write counter) is carried from the
//! previous table only when (pid, start) match, so a reused pid starts fresh.

use crate::growth::Readings;
use crate::hints::{PidLine, Policy, Tier};

/// The default capacity (`Table::new`, tests). The daemon uses `capacity_for(kern.maxproc)`.
pub const MAX_PROCS: usize = 8192;
/// The largest capacity ever allocated (64 K processes: 42 MB of `kinfo_proc`).
pub const MAX_CAP: usize = 65_536;

/// The table capacity for a `kern.maxproc` value: maxproc plus a margin, at least 1024, at most `MAX_CAP`.
pub fn capacity_for(maxproc: Option<i64>) -> usize {
    let m = maxproc
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(MAX_PROCS);
    m.saturating_add(256).clamp(1024, MAX_CAP)
}
/// The deepest ancestor walk (a fork chain deeper than this is cut).
pub const MAX_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub uid: u32,
    /// `p_starttime` in microseconds: the identity half of a pid.
    pub start_us: u64,
    /// `p_stat` (5 is a zombie).
    pub stat: u8,
    /// Its uid is in the rules' scope.
    pub scoped: bool,
    /// The hard list or the rules' `protect` list names it.
    pub protected: bool,
    /// The rules' `disposable` list names it.
    pub disposable: bool,
    /// Own numbers (`proc_pid_rusage`).
    pub fp: u64,
    pub cpu: u64,
    pub written: u64,
    /// Own plus every scoped descendant.
    pub tree_fp: u64,
    pub tree_cpu: u64,
    pub tree_written: u64,
    /// `tree_fp` at the last growth window, the growth in that window (bytes, may be negative), and how many
    /// consecutive windows grew by at least the runaway rate.
    pub win_fp: u64,
    pub growth: i64,
    pub streak: u32,
    /// Tree CPU over the last poll, in thousandths of a core.
    pub cpu_milli: u64,
    /// When the tree's CPU first went over the CPU rule's line (monotonic ms); 0 = not over.
    pub cpu_hot_since: u64,
    /// Own bytes written per second over the last poll (own, not the tree's: the disk rule picks the writer,
    /// not the ancestor that holds every writer).
    pub write_rate: u64,
    /// Consecutive polls with `write_rate` at or over the disk rule's least rate.
    pub write_streak: u32,
    /// A signal in the last 60 s did not end it (`crate::sensors::Recent::stuck`; set by `Engine::evaluate`): the
    /// uid-scoped rules pass over it as a victim. It stays a member of its tree in every other way.
    pub stuck: bool,
    /// Scratch for `mark_ancestors`.
    pub mark: bool,
    /// The last-resort tier (any uid): the process's own physical footprint, and whether the tier may choose it
    /// (not on `protect::last_resort`, and inside the test tree when one is set). Read only on a poll where the
    /// tier's trigger holds, the footprint also on a reading poll (`read_footprints`); 0 and false otherwise.
    pub lr_fp: u64,
    pub lr_ok: bool,
    /// The last-resort order's footprint readings (`read_footprints`): the row's own, and on the leader of a process
    /// group (pid == pgid) the group's total. `group_fp`: that total on a reading poll (scratch).
    pub reads: Readings,
    pub group_reads: Readings,
    pub group_fp: u64,
    /// A guest VM: the row's executable is exactly the Virtualization.framework XPC service (`crate::guests`). Set by
    /// `fill_table`. Such a row is never eligible for the normal tier; only the guest rules below touch it.
    pub guest: bool,
    /// A guest whose `guests.json` priority is `critical`, and a guest whose footprint grew over the last windows
    /// (`crate::guests::State::observe`). Read by `decide::last_resort_pick`.
    pub guest_crit: bool,
    pub guest_grew: bool,
    /// The owner's policy (`crate::hints`): the tier that names this row (index + 1; 0 = none) and the pid line
    /// that names it (index + 1; 0 = none, the tier came from a matcher).
    pub hint_tier: u16,
    pub hint_pid: u16,
    /// Protected only because it runs from `/bin/` (a shell): no other hard rule, no `protect` entry. Only a policy
    /// group kill named by a pid line may reach it (`kill::group_plan`).
    pub shell: bool,
    /// A `shell` that leads its own process group and that a policy pid line with `"unit": "group"` names (with
    /// its start time): the policy may choose it although it is protected.
    pub shell_unit: bool,
    /// A member of a policy tier with `"boundary": true` (the owner's agent binary): a swarm unit's walk up stops
    /// below it (`Table::unit_parent`).
    pub boundary: bool,
    /// The swarm rule's unit CPU: own CPU with reaped children, plus that of every row whose unit walk passes
    /// through this one (`Table::unit_parent`: through `/bin/` shells, unlike `tree_cpu`). Set by `derive`. For a
    /// plain shell that leads its group, its own part is its own CPU plus `reaped_in_unit`, not all its reaped CPU.
    /// For a row out of scope it is `out_cpu`, with no sum up its tree.
    pub unit_cpu: u64,
    /// The CPU ticks (own plus reaped children) of a row out of scope, read only on a window poll (`World::all_cpu`).
    /// Not in `cpu`: the per-poll rates would take the change from 0 for a burst.
    pub out_cpu: u64,
    /// A plain shell that leads its group: the reaped-child CPU (`cpu - own_cpu`) it gained over polls in which a
    /// child of its own process group left the table (it reaped that child), less the CPU last seen for the children
    /// of other groups it reaped in the same poll, and in such a mixed poll at most the CPU last seen for its own
    /// group's children that left; summed since it was first seen (`derive`). An interactive shell's
    /// jobs run in groups of their own, so what it reaps from them never counts; a `zsh -c`'s commands run in its
    /// group, so what it reaps from them does.
    pub reaped_in_unit: u64,
    /// `derive` scratch for a group-leading shell: a child of its own group (same uid) that was in the previous table
    /// is gone now, and the summed CPU (with reaped children) last seen for those; and the same for its gone children
    /// of other groups.
    pub reaped_same: bool,
    pub reaped_same_cpu: u64,
    pub reaped_mixed: bool,
    pub reaped_other: u64,
    /// The CPU ladder (`crate::demote::step`): own CPU ticks (`bold_sys::Usage::own_cpu_ticks`, without reaped
    /// children), the value at the last growth window, own CPU over the last window in thousandths of a core.
    pub own_cpu: u64,
    pub win_cpu: u64,
    pub spin_milli: u64,
    /// Own bytes read from disk (`ri_diskio_bytesread`): the I/O-rate rule counts read plus written.
    pub read: u64,
    /// The policy's `cpu_ok` and `io_ok` lists name it (`crate::hints`).
    pub cpu_ok: bool,
    pub io_ok: bool,
    /// The demotion rules' state, carried for the same (pid, start) (`crate::demote`).
    pub lad: crate::ladder::Ladder,
}

impl Proc {
    /// May be chosen at all: in scope, not protected, not a zombie, not pid 0 or 1.
    pub fn eligible(&self) -> bool {
        self.scoped && !self.protected && self.stat != 5 && self.pid > 1
    }

    /// May be a member of a swarm unit: eligible, or a `/bin/` shell protected by nothing else (`shell`). A shell is
    /// transparent to the swarm rule only: it may be demoted with its unit (a reversible change), and no rule ever
    /// signals it for that. A shell that leads its own group is a member too, but `Table::unit_parent` limits its walk.
    pub fn swarm_ok(&self) -> bool {
        self.eligible() || (self.shell && self.scoped && self.stat != 5 && self.pid > 1)
    }

    /// The policy tier that names this row (None: no tier does).
    pub fn tier<'a>(&self, pol: &'a Policy) -> Option<&'a Tier> {
        pol.tiers.get(usize::from(self.hint_tier).checked_sub(1)?)
    }

    /// The pid line that names this row (None: its tier came from a matcher, or it has none).
    pub fn pid_line<'a>(&self, pol: &'a Policy) -> Option<&'a PidLine> {
        pol.pids.get(usize::from(self.hint_pid).checked_sub(1)?)
    }
}

/// A plain `/bin/` shell (`Proc::shell`, not otherwise eligible) that leads its own process group.
fn leads_group_as_shell(p: &Proc) -> bool {
    !p.eligible() && p.shell && p.pid == p.pgid
}

pub struct Table {
    pub procs: Vec<Proc>,
    /// slot -> index + 1 (0: empty). Its length is a power of two.
    index: Vec<u32>,
    cap: usize,
    /// More processes than the capacity, or the process list could not be read: rows are missing.
    pub full: bool,
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

impl Table {
    /// `MAX_PROCS` rows.
    pub fn new() -> Table {
        Self::with_capacity(MAX_PROCS)
    }

    /// The one allocation: `cap` rows and the index.
    pub fn with_capacity(cap: usize) -> Table {
        let cap = cap.clamp(1, MAX_CAP);
        Table {
            procs: Vec::with_capacity(cap),
            index: vec![0; cap.saturating_mul(2).next_power_of_two()],
            cap,
            full: false,
        }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    fn mask(&self) -> usize {
        self.index.len().saturating_sub(1)
    }

    fn slot_of(&self, pid: i32) -> usize {
        ((pid as u32).wrapping_mul(2_654_435_761) as usize) & self.mask()
    }

    pub fn clear(&mut self) {
        self.procs.clear();
        self.index.fill(0);
        self.full = false;
    }

    /// Add a row; false (and `full`) when the table is at capacity. Never reallocates.
    pub fn push(&mut self, p: Proc) -> bool {
        if self.procs.len() >= self.cap {
            self.full = true;
            return false;
        }
        self.procs.push(p);
        true
    }

    /// Fill the pid index from the rows. Call once after the last `push`.
    pub fn build_index(&mut self) {
        self.index.fill(0);
        let (mask, slots) = (self.mask(), self.index.len());
        for (i, p) in self.procs.iter().enumerate() {
            let mut s = ((p.pid as u32).wrapping_mul(2_654_435_761) as usize) & mask;
            for _ in 0..slots {
                match self.index.get_mut(s) {
                    Some(v) if *v == 0 => {
                        *v = u32::try_from(i).unwrap_or(0).saturating_add(1);
                        break;
                    }
                    _ => s = s.wrapping_add(1) & mask,
                }
            }
        }
    }

    /// The row of `pid`, if it is in the table.
    pub fn find(&self, pid: i32) -> Option<usize> {
        let mut s = self.slot_of(pid);
        for _ in 0..self.index.len() {
            let v = *self.index.get(s)?;
            if v == 0 {
                return None;
            }
            let i = usize::try_from(v.checked_sub(1)?).ok()?;
            if self.procs.get(i).is_some_and(|p| p.pid == pid) {
                return Some(i);
            }
            s = s.wrapping_add(1) & self.mask();
        }
        None
    }

    pub fn get(&self, i: usize) -> Option<&Proc> {
        self.procs.get(i)
    }

    /// Is `anc` an ancestor of row `i` (through scoped, unprotected rows only, up to `MAX_DEPTH`)?
    pub fn is_descendant(&self, i: usize, anc: usize) -> bool {
        let mut cur = i;
        for _ in 0..MAX_DEPTH {
            let Some(p) = self.procs.get(cur) else {
                return false;
            };
            let Some(up) = self.find(p.ppid) else {
                return false;
            };
            if up == anc {
                return true;
            }
            if up == cur || !self.procs.get(up).is_some_and(|q| q.scoped && !q.protected) {
                return false;
            }
            cur = up;
        }
        false
    }

    /// Is row `i` the process `root` or a descendant of it (any uid on the way)?
    pub fn in_tree_of(&self, i: usize, root: i32) -> bool {
        if self.get(i).is_some_and(|p| p.pid == root) {
            return true;
        }
        let mut cur = i;
        for _ in 0..MAX_DEPTH {
            let Some(p) = self.get(cur) else { return false };
            if p.ppid == root {
                return true;
            }
            match self.find(p.ppid) {
                Some(up) if up != cur => cur = up,
                _ => return false,
            }
        }
        false
    }

    /// May the last-resort tier choose row `i` at all (before the path check)? Live, pid > 1, and: inside the test tree
    /// when one is set; else any row when the lifeboat is root; else none.
    pub fn in_tier_scope(&self, i: usize, euid: u32, only_tree_of: Option<i32>) -> bool {
        if !self.get(i).is_some_and(|p| p.pid > 1 && p.stat != 5) {
            return false;
        }
        match only_tree_of {
            Some(root) => self.in_tree_of(i, root),
            None => euid == 0,
        }
    }

    /// The next row up in row `i`'s swarm unit: its parent, when the parent is a swarm member (`Proc::swarm_ok`) of the
    /// same uid and not a `boundary` row. A protected parent other than a plain `/bin/` shell, another uid, launchd
    /// or the owner's agent binary ends the walk. A plain shell that leads its own process group (pid == pgid) is told
    /// apart by job control (2026-12-14 review):
    /// - it never climbs out: its own walk ends at it. An interactive terminal or tmux pane shell is such a leader, so
    ///   its walk never reaches a tmux server with no protect entry (which would make every pane one unit, with every
    ///   pane shell's reaped-child CPU in its sum);
    /// - a child climbs into it only from inside its group (child pgid == the shell's pid). A non-interactive
    ///   `zsh -c <cmd>` started in a group of its own (how an agent's Bash tool runs each command) runs its commands
    ///   in that group, so it and its children are one unit; an interactive shell puts each job in a new group, so a
    ///   pane's `make -j` is its own unit and the pane shell is not in it.
    ///
    /// A shell that does not lead its group (a `sh -c` in its parent's group) is passed through both ways.
    pub fn unit_parent(&self, i: usize) -> Option<usize> {
        let p = self.procs.get(i)?;
        if leads_group_as_shell(p) {
            return None;
        }
        let up = self.find(p.ppid)?;
        let q = self.procs.get(up)?;
        let into = !leads_group_as_shell(q) || p.pgid == q.pid;
        (up != i && q.uid == p.uid && q.swarm_ok() && !q.boundary && into).then_some(up)
    }

    /// Set `mark` on every scoped ancestor of each row for which `pred` holds (and clear it elsewhere). The walk
    /// stops at a protected row: it is not marked, and nothing above it is marked through it.
    pub fn mark_ancestors(&mut self, pred: impl Fn(&Proc) -> bool) {
        for p in &mut self.procs {
            p.mark = false;
        }
        for i in 0..self.procs.len() {
            if !self.procs.get(i).is_some_and(&pred) {
                continue;
            }
            let mut cur = i;
            for _ in 0..MAX_DEPTH {
                let Some(ppid) = self.procs.get(cur).map(|p| p.ppid) else {
                    break;
                };
                let Some(up) = self.find(ppid) else { break };
                if up == cur {
                    break;
                }
                match self.procs.get_mut(up) {
                    Some(q) if q.scoped && !q.protected => q.mark = true,
                    _ => break,
                }
                cur = up;
            }
        }
    }
}

/// The inputs `derive` needs besides the two tables.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    /// Monotonic ms of this poll and of the previous one (0: none).
    pub now_ms: u64,
    pub prev_ms: u64,
    /// A growth window closes on this poll.
    pub window: bool,
    /// Growth per window that counts toward the runaway streak, in bytes.
    pub window_need: u64,
    /// Mach ticks per second (`hw.tbfrequency`).
    pub hz: u64,
    /// The disk rule's least write rate, bytes per second (`write_streak` counts polls at or over it).
    pub write_min: u64,
}

/// Tree sums, then history carried from `prev`, then rates and the growth window. Pure: no system call.
pub fn derive(cur: &mut Table, prev: &Table, c: &Clock) {
    cur.build_index();
    for p in &mut cur.procs {
        (p.tree_fp, p.tree_cpu, p.tree_written) = (p.fp, p.cpu, p.written);
    }
    for i in 0..cur.procs.len() {
        let Some(&p) = cur.procs.get(i) else { break };
        // A protected row's numbers stay its own: never added to an ancestor.
        if !p.scoped || p.protected {
            continue;
        }
        let mut ppid = p.ppid;
        let mut cur_i = i;
        for _ in 0..MAX_DEPTH {
            let Some(up) = cur.find(ppid) else { break };
            if up == cur_i {
                break;
            }
            let Some(q) = cur.procs.get_mut(up) else {
                break;
            };
            // Stop at a protected ancestor: not added to it, nor through it to the rows above.
            if !q.scoped || q.protected {
                break;
            }
            q.tree_fp = q.tree_fp.saturating_add(p.fp);
            q.tree_cpu = q.tree_cpu.saturating_add(p.cpu);
            q.tree_written = q.tree_written.saturating_add(p.written);
            ppid = q.ppid;
            cur_i = up;
        }
    }
    // The swarm rule's unit CPU: the same sums, but along `unit_parent` (through plain `/bin/` shells). A plain shell
    // that leads its group counts its reaped children only for the polls in which it reaped a child of its own group
    // (2026-12-14 review): an interactive pane shell reaps its jobs, and an agent's exit, from other groups, and that
    // CPU (hours at once) must not make it a hot unit. Round 2 (Astra #24): until then the test was "another member
    // of its group is alive", so a pane shell with a live helper in its own group was charged a whole job of another
    // group, and the last worker of a `zsh -c` that exited between two samples was not counted at all. Now a poll
    // counts when a child of the shell's group that the previous table held is gone, and the CPU last seen for the
    // children of other groups it reaped in the same poll is taken off. A gain is counted by poll, never the shell's
    // whole history. A child of another group born and reaped between two samples is not seen: on a poll that also
    // reaps one of its own group, its CPU still counted (at most one poll's worth, `poll_ms`) until round 3.
    // Round 3 (Astra #24): in a MIXED poll (a child of another group also left), the gain credited is at most the CPU
    // last seen for the children of its own group that left in it: the CPU the other group's child used after its
    // last sample is not credited. The cost: in a mixed poll, an own-group child's CPU after its last sample is not
    // counted either (an undercount, the safe side for a rule that demotes). A poll with only own-group exits credits
    // the whole gain, as before, so a `zsh -c` whose short workers finish between samples still counts. The bound
    // left: a child of another group born and reaped between two samples is not seen at all (the poll is not mixed),
    // so on a poll where an own-group child also left its CPU still counts: at most what it used in one poll interval.
    for p in &mut cur.procs {
        (p.reaped_same, p.reaped_same_cpu) = (false, 0);
        (p.reaped_mixed, p.reaped_other) = (false, 0);
    }
    for q in &prev.procs {
        let still = cur
            .find(q.pid)
            .and_then(|k| cur.procs.get(k))
            .is_some_and(|x| x.start_us == q.start_us);
        let Some(k) = cur.find(q.ppid).filter(|_| !still) else {
            continue;
        };
        let Some(s) = cur.procs.get_mut(k) else {
            continue;
        };
        // Gone, and its parent is still the same group-leading shell (started before it), of its uid.
        if !leads_group_as_shell(s) || s.uid != q.uid || s.start_us > q.start_us {
            continue;
        }
        if q.pgid == s.pid {
            s.reaped_same = true;
            s.reaped_same_cpu = s.reaped_same_cpu.saturating_add(q.cpu);
        } else {
            s.reaped_mixed = true;
            s.reaped_other = s.reaped_other.saturating_add(q.cpu);
        }
    }
    for p in &mut cur.procs {
        if !leads_group_as_shell(p) {
            (p.unit_cpu, p.reaped_in_unit) = (p.cpu.max(p.out_cpu), 0);
            continue;
        }
        let reaped = p.cpu.saturating_sub(p.own_cpu);
        let before = prev
            .find(p.pid)
            .and_then(|k| prev.procs.get(k))
            .filter(|q| q.start_us == p.start_us)
            .map(|q| (q.cpu.saturating_sub(q.own_cpu), q.reaped_in_unit));
        // First seen: nothing reaped before it counts.
        let (was, counted) = before.unwrap_or((reaped, 0));
        p.reaped_in_unit = if p.reaped_same {
            counted.saturating_add(
                reaped
                    .saturating_sub(was)
                    .saturating_sub(p.reaped_other)
                    .min(if p.reaped_mixed {
                        p.reaped_same_cpu
                    } else {
                        u64::MAX
                    }),
            )
        } else {
            counted
        };
        p.unit_cpu = p.own_cpu.saturating_add(p.reaped_in_unit);
    }
    for i in 0..cur.procs.len() {
        let Some(&p) = cur.procs.get(i) else { break };
        if !p.swarm_ok() {
            continue;
        }
        let mut at = i;
        for _ in 0..MAX_DEPTH {
            let Some(up) = cur.unit_parent(at) else { break };
            if let Some(q) = cur.procs.get_mut(up) {
                q.unit_cpu = q.unit_cpu.saturating_add(p.cpu);
            }
            at = up;
        }
    }
    let dt = c.now_ms.saturating_sub(c.prev_ms);
    for p in &mut cur.procs {
        let before = prev
            .find(p.pid)
            .and_then(|k| prev.procs.get(k))
            .filter(|q| q.start_us == p.start_us);
        match before {
            Some(q) => {
                (p.win_fp, p.streak, p.growth) = (q.win_fp, q.streak, q.growth);
                p.cpu_hot_since = q.cpu_hot_since;
                if c.prev_ms > 0 && dt > 0 {
                    let dw = p.written.saturating_sub(q.written);
                    p.write_rate = dw.saturating_mul(1000).checked_div(dt).unwrap_or(0);
                    p.write_streak = if p.write_rate >= c.write_min.max(1) {
                        q.write_streak.saturating_add(1)
                    } else {
                        0
                    };
                    let dcpu = p.tree_cpu.saturating_sub(q.tree_cpu);
                    // ticks / hz = seconds; / (dt / 1000) = cores; * 1000 = thousandths of a core.
                    let denom = c.hz.saturating_mul(dt).max(1);
                    p.cpu_milli = dcpu
                        .saturating_mul(1_000_000)
                        .checked_div(denom)
                        .unwrap_or(0);
                }
            }
            None => {
                (p.win_fp, p.streak, p.growth) = (p.tree_fp, 0, 0);
            }
        }
        if c.window && before.is_some() {
            let g = i128::from(p.tree_fp).saturating_sub(i128::from(p.win_fp));
            p.growth = i64::try_from(g).unwrap_or(if g < 0 { i64::MIN } else { i64::MAX });
            p.streak = if p.growth >= i64::try_from(c.window_need).unwrap_or(i64::MAX) {
                p.streak.saturating_add(1)
            } else {
                0
            };
            p.win_fp = p.tree_fp;
        }
    }
}

/// The footprint readings for the last-resort order (`crate::growth`), once each poll: carried from `prev` for the same
/// (pid, start), so a reused pid has none. `since_ms`: this poll read every footprint into `lr_fp`, that long after the
/// last such poll (`Engine::reading_due`); None: carry only. `cur` has its index. Pure.
pub fn read_footprints(cur: &mut Table, prev: &Table, since_ms: Option<u64>) {
    for i in 0..cur.procs.len() {
        let Some(&p) = cur.procs.get(i) else { break };
        let before = prev
            .find(p.pid)
            .and_then(|k| prev.get(k))
            .filter(|q| q.start_us == p.start_us);
        let (mut own, group) = before.map_or_else(Default::default, |q| (q.reads, q.group_reads));
        if let Some(ms) = since_ms {
            own.read(p.lr_fp, ms);
            if let Some(l) = cur.find(p.pgid).and_then(|k| cur.procs.get_mut(k)) {
                l.group_fp = l.group_fp.saturating_add(p.lr_fp);
            }
        }
        if let Some(q) = cur.procs.get_mut(i) {
            (q.reads, q.group_reads) = (own, group);
        }
    }
    if let Some(ms) = since_ms {
        // A row that leads no group has a total of 0: no reading.
        for p in &mut cur.procs {
            p.group_reads.read(p.group_fp, ms);
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
pub mod tests {
    use super::*;

    pub const GB: u64 = 1 << 30;
    pub const MB: u64 = 1 << 20;

    pub fn p(pid: i32, ppid: i32, fp: u64) -> Proc {
        Proc {
            pid,
            ppid,
            pgid: pid,
            uid: 501,
            start_us: 1000 + pid as u64,
            stat: 3,
            scoped: true,
            fp,
            ..Proc::default()
        }
    }

    #[test]
    fn a_unit_passes_a_commands_shell_but_never_a_pane_shell_that_leads_its_group() {
        // tmux (no protect entry: eligible) > pane zsh (leads group 11) > agent (group 12) > zsh -c (group 12) > make.
        let shell = |mut r: Proc| {
            (r.protected, r.shell) = (true, true);
            r
        };
        let rows = |pane_pgid: i32| {
            let mut pane = shell(p(11, 10, 0));
            pane.pgid = pane_pgid;
            let mut cmd = shell(p(13, 12, 0));
            cmd.pgid = 12;
            table(&[p(10, 1, 0), pane, p(12, 11, 0), cmd, p(14, 13, 0)])
        };
        let t = rows(11);
        let up = |t: &Table, pid: i32| t.unit_parent(t.find(pid).unwrap()).map(|j| t.procs[j].pid);
        assert_eq!(up(&t, 14), Some(13), "make joins the command's shell");
        assert_eq!(up(&t, 13), Some(12), "the command's shell joins the agent");
        assert_eq!(
            up(&t, 12),
            None,
            "the pane's shell leads its group: the walk stops below it"
        );
        assert_eq!(
            up(&t, 11),
            None,
            "and the pane's shell does not climb out of it to tmux"
        );
        // Negative control: the same pane shell not leading a group is passed through, up to tmux.
        let t = rows(10);
        assert_eq!(up(&t, 12), Some(11));
        assert_eq!(up(&t, 11), Some(10));
    }

    #[test]
    fn a_group_leading_shell_is_charged_only_what_it_reaps_from_its_own_group() {
        // `sh(cpu)`: a plain shell (pid 11) leading group 11; `kid(pid, pgid, cpu)`: its child.
        let sh = |cpu: u64| {
            let mut r = p(11, 1, 0);
            (r.protected, r.shell, r.cpu) = (true, true, cpu);
            r
        };
        let kid = |pid: i32, pgid: i32, cpu: u64| {
            let mut r = p(pid, 11, 0);
            (r.pgid, r.cpu) = (pgid, cpu);
            r
        };
        let reaped = |before: &[Proc], after: &[Proc]| {
            let mut prev = table(before);
            derive(&mut prev, &Table::new(), &clock(0, 0, false));
            let mut cur = table(after);
            derive(&mut cur, &prev, &clock(1000, 0, false));
            cur.procs[0].reaped_in_unit
        };
        // A pane shell with a live helper of its own group (12) reaps a 900-tick job of another group (20).
        assert_eq!(
            reaped(
                &[sh(0), kid(12, 11, 0), kid(20, 20, 900)],
                &[sh(900), kid(12, 11, 0)]
            ),
            0,
            "a job of another group"
        );
        // The last worker of its own group (13) exits between two samples: counted.
        assert_eq!(reaped(&[sh(0), kid(13, 11, 400)], &[sh(400)]), 400);
        // Both in one poll: only its own group's part.
        assert_eq!(
            reaped(&[sh(0), kid(13, 11, 400), kid(20, 20, 900)], &[sh(1300)]),
            400
        );
        // A gain with no child seen leaving (a job born and reaped between samples) is not counted, even with a live
        // member of its group.
        assert_eq!(
            reaped(&[sh(0), kid(12, 11, 0)], &[sh(500), kid(12, 11, 0)]),
            0
        );
        // Review round 3 (Astra #24): a mixed exit where the other group's job (20) ran 300 more ticks after its last
        // sample. Only the CPU seen for its own group's child is credited (400), not the unobserved 300.
        assert_eq!(
            reaped(&[sh(0), kid(13, 11, 400), kid(20, 20, 900)], &[sh(1600)]),
            400
        );
        // The same with the other group's job last seen at 0 ticks: still a mixed poll.
        assert_eq!(
            reaped(&[sh(0), kid(13, 11, 400), kid(20, 20, 0)], &[sh(1600)]),
            400
        );
        // Negative control: a `zsh -c` whose worker 13 exits while worker 12 still runs is charged, as before.
        assert_eq!(
            reaped(
                &[sh(0), kid(12, 11, 0), kid(13, 11, 400)],
                &[sh(400), kid(12, 11, 0)]
            ),
            400
        );
    }

    pub fn table(rows: &[Proc]) -> Table {
        let mut t = Table::new();
        for r in rows {
            assert!(t.push(*r));
        }
        t.build_index();
        t
    }

    fn clock(now: u64, prev: u64, window: bool) -> Clock {
        Clock {
            now_ms: now,
            prev_ms: prev,
            window,
            window_need: 768 * MB,
            hz: 24_000_000,
            write_min: MB,
        }
    }

    #[test]
    fn a_tree_sums_its_scoped_descendants_only() {
        // 10 -> 11 -> 12, 10 -> 13 (another uid, so out of scope), 13 -> 14.
        let mut other = p(13, 10, 5 * GB);
        other.scoped = false;
        let mut cur = table(&[
            p(10, 1, GB),
            p(11, 10, 2 * GB),
            p(12, 11, 3 * GB),
            other,
            p(14, 13, GB),
        ]);
        derive(&mut cur, &Table::new(), &clock(1000, 0, false));
        let fp = |pid| cur.procs[cur.find(pid).unwrap()].tree_fp;
        assert_eq!(fp(12), 3 * GB);
        assert_eq!(fp(11), 5 * GB);
        assert_eq!(
            fp(10),
            6 * GB,
            "13 is out of scope, and so is what hangs under it"
        );
        assert!(cur.is_descendant(cur.find(12).unwrap(), cur.find(10).unwrap()));
        assert!(!cur.is_descendant(cur.find(14).unwrap(), cur.find(10).unwrap()));
    }

    #[test]
    fn history_carries_only_for_the_same_pid_and_start() {
        let mut a = p(20, 1, GB);
        let mut prev = table(&[a]);
        derive(&mut prev, &Table::new(), &clock(1000, 0, false));
        prev.procs[0].streak = 2;
        a.fp = 2 * GB;
        let mut same = table(&[a]);
        derive(&mut same, &prev, &clock(31_000, 1000, true));
        assert_eq!(
            (same.procs[0].growth, same.procs[0].streak),
            ((GB) as i64, 3)
        );
        // A reused pid (another start time) starts fresh: no growth, no streak.
        a.start_us += 1;
        let mut reused = table(&[a]);
        derive(&mut reused, &prev, &clock(31_000, 1000, true));
        assert_eq!((reused.procs[0].growth, reused.procs[0].streak), (0, 0));
    }

    #[test]
    fn rates_come_from_tree_counters_over_the_poll() {
        let mut a = p(30, 1, GB);
        a.cpu = 0;
        a.written = 0;
        let mut prev = table(&[a]);
        derive(&mut prev, &Table::new(), &clock(1000, 0, false));
        a.cpu = 48_000_000; // two seconds of one core at 24 MHz
        a.written = 200 * MB;
        let mut cur = table(&[a]);
        derive(&mut cur, &prev, &clock(3000, 1000, false));
        assert_eq!(
            cur.procs[0].cpu_milli, 1000,
            "2 s of CPU in 2 s is one core"
        );
        assert_eq!(cur.procs[0].write_rate, 100 * MB);
    }

    #[test]
    fn every_walk_stops_at_a_protected_row() {
        // 10 (victim candidate) -> 11 (protected, e.g. /bin/sh) -> 12 (a big child).
        let mut sh = p(11, 10, 100 * MB);
        sh.protected = true;
        let mut cur = table(&[p(10, 1, GB), sh, p(12, 11, 8 * GB)]);
        derive(&mut cur, &Table::new(), &clock(1000, 0, false));
        let i = |pid| cur.find(pid).unwrap();
        assert_eq!(
            cur.procs[i(10)].tree_fp,
            GB,
            "neither the protected row nor what is under it"
        );
        assert_eq!(
            cur.procs[i(11)].tree_fp,
            100 * MB,
            "the walk from 12 stops at the protected row"
        );
        assert!(
            !cur.is_descendant(i(12), i(10)),
            "no kill set through the protected row"
        );
        let (a, b) = (i(11), i(10));
        cur.mark_ancestors(|q| q.pid == 12);
        assert!(!cur.procs[a].mark && !cur.procs[b].mark);
        // Negative control: the same tree with 11 unprotected sums, links and marks through it.
        let mut cur = table(&[p(10, 1, GB), p(11, 10, 100 * MB), p(12, 11, 8 * GB)]);
        derive(&mut cur, &Table::new(), &clock(1000, 0, false));
        let i = |pid| cur.find(pid).unwrap();
        assert_eq!(cur.procs[i(10)].tree_fp, GB + 100 * MB + 8 * GB);
        assert!(cur.is_descendant(i(12), i(10)));
        let (a, b) = (i(11), i(10));
        cur.mark_ancestors(|q| q.pid == 12);
        assert!(cur.procs[a].mark && cur.procs[b].mark);
    }

    #[test]
    fn the_capacity_follows_maxproc() {
        assert_eq!(capacity_for(Some(10_000)), 10_256);
        assert_eq!(capacity_for(None), MAX_PROCS + 256);
        assert_eq!(capacity_for(Some(10)), 1024);
        assert_eq!(capacity_for(Some(i64::MAX)), MAX_CAP);
        let mut t = Table::with_capacity(capacity_for(Some(10_000)));
        for i in 0..10_000 {
            assert!(t.push(p(i + 2, 1, 0)), "row {i}");
        }
        assert!(!t.full, "10 000 processes fit a 10 000 maxproc box");
        t.build_index();
        assert_eq!(t.find(9_999), Some(9_997));
        // Negative control: the old fixed 8192 rows would have been full.
        let mut old = Table::with_capacity(8192);
        for i in 0..10_000 {
            old.push(p(i + 2, 1, 0));
        }
        assert!(old.full);
    }

    #[test]
    fn a_full_table_says_so_and_never_grows() {
        let mut t = Table::new();
        let cap = t.procs.capacity();
        for i in 0..(MAX_PROCS as i32 + 5) {
            t.push(p(i + 2, 1, 0));
        }
        assert!(t.full);
        assert_eq!(t.procs.len(), MAX_PROCS);
        assert_eq!(t.procs.capacity(), cap, "no reallocation");
        t.build_index();
        assert_eq!(t.find(2), Some(0));
        assert_eq!(t.find(MAX_PROCS as i32 + 1), Some(MAX_PROCS - 1));
        assert_eq!(t.find(MAX_PROCS as i32 + 3), None);
    }

    #[test]
    fn the_last_resort_scope_is_root_or_the_test_tree() {
        let t = table(&[p(10, 1, 0), p(11, 10, 0), p(20, 1, 0), p(1, 0, 0)]);
        let ok = |pid, euid, tree| t.in_tier_scope(t.find(pid).unwrap(), euid, tree);
        assert!(ok(20, 0, None), "root: any uid");
        assert!(!ok(20, 501, None), "not root, no test tree: none");
        assert!(ok(11, 501, Some(10)) && ok(10, 501, Some(10)));
        assert!(!ok(20, 501, Some(10)), "outside the test tree");
        assert!(!ok(1, 0, None), "pid 1");
    }
}
