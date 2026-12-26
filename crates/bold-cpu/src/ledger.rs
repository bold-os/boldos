//! The ledger's pure core: no I/O, no clock, no kernel. It takes sweeps (the coalition counters) and passes (a sweep plus
//! every process) and closes a window against the host's busy ticks. Every number is in Mach ticks (`hz` per second);
//! the row builder turns them into milliseconds.
//!
//! This is the Rust port of the prototype's model (a C counter helper and a TypeScript ledger, 2026-12-18). The names
//! `by`, `ex`, `co`, `kern`, `over` and the "owed" and "carry" rules are the prototype's. What changed: the coalition
//! counters are read every sweep (5 s), not once a window, so a coalition that lives longer than a sweep keeps its CPU up to
//! its last sweep; the window is the time between two process passes (30 s).
//!
//! ```text
//! busy = Σ ΔC + over + kern                          host busy ticks (exact, midpoint of the bracketing reads)
//! ΔC   = Σ w(p) for p in C + r_C                     a coalition's CPU includes its exited tasks
//! w(p) = Δown + Δkids − paid                         a reaped child's whole life lands in its parent's `kids`
//!
//! by + ex + kern + held − held_in = busy             THE ROW IDENTITY (over is inside `by`)
//! ```
//!
//! Why the identity holds, per window. For a coalition C with remainder `r = ΔC − Σ w`:
//! - `r > 0`: it is held one window (`held`); the remainder held from the last window is booked as `ex` unless this
//!   window's overshoot claims it back.
//! - `r < 0`: the overshoot first claims the held remainder back (`back`); the rest is `over`.
//! - coalition 1 (kernel_task + launchd): a positive remainder is kernel_task's own CPU, charged to `by`.
//! - a process outside every tracked coalition is charged to `by` and to `over` (its CPU is in no coalition's ΔC).
//!
//! Sum over the coalitions: `busy = by + Σ r+ − Σ back + kern`, and `Σ back = held_in − ex`, so
//! `busy = by + ex + kern + held − held_in`. The window sums telescope (`held_in` of a window is the `held` of the one
//! before), so the identity holds for a row of windows, as long as no restart cuts the row: a restart (start, a clock
//! change, a late pass) drops the carry, and the daemon closes the row there.
//!
//! Two reads can disagree a little (the coalition counters and the processes' rusage are read a few milliseconds
//! apart, and `proc_pid_rusage` counts per thread where a coalition counts per task). The differences are not hidden: a
//! positive one is held and then booked as `ex`, a negative one is `over`, and `kern` is the rest of the host's busy time.

use crate::books::{close_frame, Book, Cid, Names, BORN_SLACK_MS, KERNEL_COALITION};
use bold_sys::HostTicks;
use std::collections::{HashMap, HashSet};

/// The name of coalition 1.
pub const KERNEL_COALITION_NAME: &str = "kernel_task + launchd";

/// The longest ancestor chain the owed rule walks.
const MAX_HOPS: u32 = 64;

/// Which counter the coalition CPU came from. A change restarts the baseline: the two clocks differ by a few percent, so a
/// delta across the change would be wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// The sum of `cpu_time_eqos`: the recount clock, the one the host ticks and rusage use.
    Eqos,
    /// `cpu_time`: the scheduler's ledger clock (the fallback when the eqos layout is not the one known).
    Ledger,
}

impl Clock {
    pub fn name(self) -> &'static str {
        match self {
            Clock::Eqos => "eqos",
            Clock::Ledger => "ledger",
        }
    }
    pub fn parse(s: &str) -> Option<Clock> {
        match s {
            "eqos" => Some(Clock::Eqos),
            "ledger" => Some(Clock::Ledger),
            _ => None,
        }
    }
}

/// One coalition's counter at a sweep (the chosen clock, Mach ticks, exited tasks included).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalReading {
    pub id: Cid,
    pub ticks: u64,
}

/// One coalition sweep: the host's ticks read just before and just after the coalitions, so the ledger can put the
/// coalitions at the midpoint.
#[derive(Clone, Debug)]
pub struct Sweep {
    pub ts_ms: u64,
    pub host_a: HostTicks,
    pub host_b: HostTicks,
    pub clock: Clock,
    pub coals: Vec<CoalReading>,
}

/// How a process was read at a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcRead {
    /// `proc_pid_rusage` answered: `own` and `kids` are valid.
    Read,
    /// It could not be read (another uid as a normal user, or born between the two reads).
    Unread,
    /// Exited, not yet reaped: it keeps its last reading until its parent waits for it.
    Zombie,
}

/// One process at a pass. `own` is `ri_user_time + ri_system_time`, `kids` the reaped children's (`ri_child_*`), both Mach ticks.
#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub start_us: u64,
    /// The resource coalition, 0 when it could not be read (the process left between the calls).
    pub cid: Cid,
    pub read: ProcRead,
    pub own: u64,
    pub kids: u64,
    /// The name the CPU is charged under (the bundle name, or `p_comm`).
    pub name: String,
}

/// A process pass: a sweep first, then the rusage of every process, then the process table, in that order. The order is
/// load-bearing: a child that the table still shows (alive or a zombie) cannot be in its parent's reaped-children total
/// yet, because the parent was read earlier. In the other order a child reaped between the two reads would be counted twice.
#[derive(Clone, Debug)]
pub struct Pass {
    pub sweep: Sweep,
    pub procs: Vec<Proc>,
}

/// Why the baseline restarted. A restart closes the row in progress: the carry does not survive it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The first sweep.
    Start,
    /// The coalition clock changed.
    Clock,
    /// The wall clock did not move forward.
    TimeBack,
    /// A sweep or a pass came more than the limit after the last one: a sleep or a stall.
    Late,
}

/// One closed window, in Mach ticks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub ts_ms: u64,
    pub dt_ms: u64,
    /// The window's account, in ticks. Its `host` is the host's busy ticks.
    pub book: Book,
    pub co_new: u32,
    pub co_gone: u32,
    pub ids_issued: u64,
    pub unread: u32,
    pub shrink: u32,
}

/// What `pass` did.
#[derive(Debug, Default)]
pub struct PassOutcome {
    /// The closed window; None for a baseline pass (the first, or the first after a restart).
    pub window: Option<Window>,
    /// Set when this pass (or its sweep) restarted the baseline.
    pub restart: Option<Why>,
}

// What a process pass leaves for the next one.
#[derive(Clone, Copy, Debug)]
struct PRec {
    start_us: u64,
    ppid: i32,
    cid: Cid,
    kind: ProcRead,
    own: u64,
    kids: u64,
}

struct Base {
    ts_ms: u64,
    procs: HashMap<i32, PRec>,
    /// (pid, start) -> ticks still owed by that process to a child it reaped, from the last window only.
    owe: HashMap<(i32, u64), u64>,
    /// cid -> the remainder held one window.
    carry: HashMap<Cid, u64>,
    co_names: HashMap<Cid, String>,
    /// Twice the host's busy midpoint at this pass's sweep, in centiseconds since the first sweep.
    mid2: u64,
}

#[derive(Default)]
struct Sweeps {
    started: bool,
    clock: Option<Clock>,
    ts_ms: u64,
    last: HashMap<Cid, u64>,
    max_cid: Cid,
    host_b: Option<HostTicks>,
    cum_cs: u64,
    mid2: u64,
    delta: HashMap<Cid, u64>,
    co_new: u32,
    co_gone: u32,
    shrink: u32,
    ids_from: Cid,
}

impl Sweeps {
    fn begin(s: &Sweep) -> Sweeps {
        let mut sw = Sweeps {
            started: true,
            clock: Some(s.clock),
            ts_ms: s.ts_ms,
            ..Sweeps::default()
        };
        for c in &s.coals {
            sw.last.insert(c.id, c.ticks);
            sw.max_cid = sw.max_cid.max(c.id);
        }
        sw.ids_from = sw.max_cid;
        sw.host(s);
        sw
    }

    /// The host's busy midpoint: each read's difference is taken with `wrapping_sub`, then added up unwrapped.
    fn host(&mut self, s: &Sweep) {
        let from = self.host_b.unwrap_or(s.host_a);
        self.cum_cs = self.cum_cs.saturating_add(s.host_a.busy_since(&from));
        let cum_a = self.cum_cs;
        self.cum_cs = self.cum_cs.saturating_add(s.host_b.busy_since(&s.host_a));
        self.mid2 = cum_a.saturating_add(self.cum_cs);
        self.host_b = Some(s.host_b);
    }

    fn accumulate(&mut self, s: &Sweep) {
        let prev_max = self.max_cid;
        let mut present = HashSet::with_capacity(s.coals.len());
        for c in &s.coals {
            present.insert(c.id);
            match self.last.get_mut(&c.id) {
                Some(l) => {
                    let d = if c.ticks >= *l {
                        c.ticks - *l
                    } else {
                        // A counter that went down counts nothing and is reported.
                        self.shrink = self.shrink.saturating_add(1);
                        0
                    };
                    *l = c.ticks;
                    let e = self.delta.entry(c.id).or_insert(0);
                    *e = e.saturating_add(d);
                }
                None if c.id > prev_max => {
                    // Created since the last sweep: all of its CPU is new.
                    self.co_new = self.co_new.saturating_add(1);
                    self.last.insert(c.id, c.ticks);
                    let e = self.delta.entry(c.id).or_insert(0);
                    *e = e.saturating_add(c.ticks);
                }
                None => {
                    // An older coalition seen for the first time (its read failed before): a baseline only.
                    self.last.insert(c.id, c.ticks);
                }
            }
            self.max_cid = self.max_cid.max(c.id);
        }
        let before = self.last.len();
        self.last.retain(|id, _| present.contains(id));
        let gone = u32::try_from(before.saturating_sub(self.last.len())).unwrap_or(u32::MAX);
        self.co_gone = self.co_gone.saturating_add(gone);
        self.ts_ms = s.ts_ms;
        self.host(s);
    }

    fn new_window(&mut self) {
        self.delta.clear();
        self.co_new = 0;
        self.co_gone = 0;
        self.shrink = 0;
        self.ids_from = self.max_cid;
    }
}

/// The ledger. Feed it `sweep` every sweep interval and `pass` every pass interval (a pass includes its sweep).
pub struct Ledger {
    hz: u64,
    late_ms: u64,
    sw: Sweeps,
    base: Option<Base>,
    /// The coalition names of the pass before the last one: a coalition reaped inside the window is named from here.
    prev_names: HashMap<Cid, String>,
}

fn ticks_of_cs2(cs2: u64, hz: u64) -> u64 {
    u64::try_from(u128::from(cs2) * u128::from(hz) / 200).unwrap_or(u64::MAX)
}

impl Ledger {
    /// `hz`: Mach ticks per second (`bold_sys::timebase_hz`). `late_ms`: a sweep or pass this long after the last one
    /// restarts the baseline (ten pass intervals in the daemon).
    pub fn new(hz: u64, late_ms: u64) -> Ledger {
        Ledger {
            hz: hz.max(1),
            late_ms,
            sw: Sweeps::default(),
            base: None,
            prev_names: HashMap::new(),
        }
    }

    /// The coalition names the last pass used, and the ones of the pass before it. The resource blocks (`res`) name their
    /// windows with the same words as the CPU row does, without a second walk of the process table.
    pub fn names(&self) -> (&HashMap<Cid, String>, &HashMap<Cid, String>) {
        static NONE: std::sync::OnceLock<HashMap<Cid, String>> = std::sync::OnceLock::new();
        let now = self
            .base
            .as_ref()
            .map_or_else(|| NONE.get_or_init(HashMap::new), |b| &b.co_names);
        (now, &self.prev_names)
    }

    fn restart(&mut self, s: &Sweep) {
        self.sw = Sweeps::begin(s);
        self.base = None;
    }

    fn sweep_restart_reason(&self, s: &Sweep) -> Option<Why> {
        if !self.sw.started {
            Some(Why::Start)
        } else if self.sw.clock != Some(s.clock) {
            Some(Why::Clock)
        } else if s.ts_ms <= self.sw.ts_ms {
            Some(Why::TimeBack)
        } else if s.ts_ms - self.sw.ts_ms > self.late_ms {
            Some(Why::Late)
        } else {
            None
        }
    }

    /// One coalition sweep between passes. Returns why the baseline restarted, if it did.
    pub fn sweep(&mut self, s: &Sweep) -> Option<Why> {
        match self.sweep_restart_reason(s) {
            Some(why) => {
                self.restart(s);
                Some(why)
            }
            None => {
                self.sw.accumulate(s);
                None
            }
        }
    }

    /// A process pass: its sweep, then the window since the last pass.
    pub fn pass(&mut self, p: &Pass) -> PassOutcome {
        let mut restart = self.sweep(&p.sweep);
        let mut prev = if restart.is_none() {
            self.base.take()
        } else {
            None
        };
        if let Some(b) = &prev {
            let why = if p.sweep.ts_ms <= b.ts_ms {
                Some(Why::TimeBack)
            } else if p.sweep.ts_ms - b.ts_ms > self.late_ms {
                Some(Why::Late)
            } else {
                None
            };
            if why.is_some() {
                restart = why;
                self.restart(&p.sweep);
                prev = None;
            }
        }
        let cur = current_records(p, prev.as_ref());
        let (window, owe, carry, co_names) = match &prev {
            Some(b) => {
                let c = self.close(b, p, &cur);
                (Some(c.window), c.owe, c.carry, c.co_names)
            }
            None => (None, HashMap::new(), HashMap::new(), root_names(p, &cur)),
        };
        let co_names = keep_names(co_names, prev.as_ref(), &self.sw.last);
        self.prev_names = prev.map(|b| b.co_names).unwrap_or_default();
        self.base = Some(Base {
            ts_ms: p.sweep.ts_ms,
            procs: cur,
            owe,
            carry,
            co_names,
            mid2: self.sw.mid2,
        });
        self.sw.new_window();
        PassOutcome { window, restart }
    }

    fn close(&self, prev: &Base, p: &Pass, cur: &HashMap<i32, PRec>) -> Closed {
        let sw = &self.sw;
        let busy = ticks_of_cs2(sw.mid2.saturating_sub(prev.mid2), self.hz);

        // Per process: own and reaped-children growth.
        let (own, mut kid) = growth(prev, cur);
        // Owed: each vanished process's last totals, by its nearest surviving ancestor.
        let owe = pay_owed(prev, cur, &mut kid);
        let mut w: HashMap<i32, u64> = HashMap::new();
        for pid in own
            .keys()
            .chain(kid.keys())
            .copied()
            .collect::<HashSet<_>>()
        {
            let t = own
                .get(&pid)
                .copied()
                .unwrap_or(0)
                .saturating_add(kid.get(&pid).copied().unwrap_or(0));
            w.insert(pid, t);
        }

        // Names. A coalition is named by the member that its parent is outside of (the one launchd started), the oldest if
        // several. The names of coalitions with no live member come from the last pass.
        let roots = root_names(p, cur);
        let procs: HashMap<i32, &str> = p.procs.iter().map(|q| (q.pid, q.name.as_str())).collect();
        let names = Names {
            now: &roots,
            prev: &prev.co_names,
            procs: &procs,
        };
        let cid_of: HashMap<i32, Cid> = cur.iter().map(|(pid, r)| (*pid, r.cid)).collect();
        let (book, carry) = close_frame(&w, &cid_of, &sw.delta, &prev.carry, Some(busy), &names);
        // The name goes with the carry: the coalition may be reaped before the carry is booked.
        let carried: Vec<(Cid, String)> = carry.keys().map(|c| (*c, names.co(*c))).collect();

        let unread = cur.values().filter(|r| r.kind == ProcRead::Unread).count();
        let window = Window {
            ts_ms: p.sweep.ts_ms,
            dt_ms: p.sweep.ts_ms.saturating_sub(prev.ts_ms),
            book,
            co_new: sw.co_new,
            co_gone: sw.co_gone,
            ids_issued: sw.max_cid.saturating_sub(sw.ids_from),
            unread: u32::try_from(unread).unwrap_or(u32::MAX),
            shrink: sw.shrink,
        };
        let mut co_names = roots;
        for (cid, n) in carried {
            co_names.entry(cid).or_insert(n);
        }
        Closed {
            window,
            owe,
            carry,
            co_names,
        }
    }
}

struct Closed {
    window: Window,
    owe: HashMap<(i32, u64), u64>,
    carry: HashMap<Cid, u64>,
    co_names: HashMap<Cid, String>,
}

/// This pass's process records. A zombie keeps the reading it had at the last pass (it is frozen until its parent waits).
fn current_records(p: &Pass, prev: Option<&Base>) -> HashMap<i32, PRec> {
    let mut cur = HashMap::with_capacity(p.procs.len());
    for q in &p.procs {
        let was = prev
            .and_then(|b| b.procs.get(&q.pid))
            .filter(|w| w.start_us == q.start_us);
        let rec = match q.read {
            ProcRead::Read => PRec {
                start_us: q.start_us,
                ppid: q.ppid,
                cid: q.cid,
                kind: ProcRead::Read,
                own: q.own,
                kids: q.kids,
            },
            ProcRead::Unread => PRec {
                start_us: q.start_us,
                ppid: q.ppid,
                cid: q.cid,
                kind: ProcRead::Unread,
                own: 0,
                kids: 0,
            },
            ProcRead::Zombie => PRec {
                start_us: q.start_us,
                ppid: q.ppid,
                cid: if q.cid != 0 {
                    q.cid
                } else {
                    was.map_or(0, |w| w.cid)
                },
                kind: ProcRead::Zombie,
                own: was.map_or(0, |w| w.own),
                kids: was.map_or(0, |w| w.kids),
            },
        };
        cur.insert(q.pid, rec);
    }
    cur
}

/// Own and reaped-children growth per process since the last pass. A process born inside the window counts its whole life.
/// One older than the window with no baseline counts nothing: its coalition's remainder takes it.
fn growth(prev: &Base, cur: &HashMap<i32, PRec>) -> (HashMap<i32, u64>, HashMap<i32, u64>) {
    let mut own = HashMap::new();
    let mut kid = HashMap::new();
    for (pid, r) in cur {
        if r.kind != ProcRead::Read {
            continue;
        }
        let base = prev
            .procs
            .get(pid)
            .filter(|b| b.start_us == r.start_us && b.kind == ProcRead::Read);
        match base {
            Some(b) => {
                // A smaller counter: the task was replaced (exec), so the new value is all new.
                own.insert(*pid, if r.own >= b.own { r.own - b.own } else { r.own });
                kid.insert(
                    *pid,
                    if r.kids >= b.kids {
                        r.kids - b.kids
                    } else {
                        r.kids
                    },
                );
            }
            None if r.start_us / 1000 + BORN_SLACK_MS >= prev.ts_ms => {
                own.insert(*pid, r.own);
                kid.insert(*pid, r.kids);
            }
            None => {}
        }
    }
    (own, kid)
}

/// A process seen at the last pass (totals T = own + kids) that is gone now was reaped by its nearest surviving ancestor on
/// the LAST pass's ppid chain, whose `kids` counter grew by T plus its tail. T was charged (or, for a process older than
/// the window, is not CPU of this window at all), so that ancestor owes T, paid from its `kids` growth and capped at it.
/// Unpaid debt carries one more window, then drops. Only an ancestor whose own rusage was read can pay: launchd and other
/// uids' processes have no `kids` growth here. Returns the debt to carry.
fn pay_owed(
    prev: &Base,
    cur: &HashMap<i32, PRec>,
    kid: &mut HashMap<i32, u64>,
) -> HashMap<(i32, u64), u64> {
    let alive = |pid: i32, start: u64| cur.get(&pid).is_some_and(|r| r.start_us == start);
    let mut fresh: HashMap<i32, u64> = HashMap::new();
    for (pid, pr) in &prev.procs {
        if alive(*pid, pr.start_us) {
            continue;
        }
        let t = pr.own.saturating_add(pr.kids);
        if t == 0 {
            continue;
        }
        let mut a = pr.ppid;
        let mut anc = None;
        let mut hops = 0;
        while a > 1 && hops < MAX_HOPS {
            let Some(ap) = prev.procs.get(&a) else { break };
            if alive(a, ap.start_us) {
                anc = Some(a);
                break;
            }
            a = ap.ppid;
            hops += 1;
        }
        let Some(anc) = anc else { continue };
        if cur.get(&anc).map(|r| r.kind) != Some(ProcRead::Read) {
            continue;
        }
        let e = fresh.entry(anc).or_insert(0);
        *e = e.saturating_add(t);
    }
    let mut carried: HashMap<i32, u64> = HashMap::new();
    for ((pid, start), us) in &prev.owe {
        if alive(*pid, *start) {
            let e = carried.entry(*pid).or_insert(0);
            *e = e.saturating_add(*us);
        }
    }
    let mut owe = HashMap::new();
    for pid in fresh
        .keys()
        .chain(carried.keys())
        .copied()
        .collect::<HashSet<_>>()
    {
        let f = fresh.get(&pid).copied().unwrap_or(0);
        let c = carried.get(&pid).copied().unwrap_or(0);
        let k = kid.get(&pid).copied().unwrap_or(0);
        let pay = k.min(f.saturating_add(c));
        kid.insert(pid, k - pay);
        // The carried debt is not carried twice.
        let unpaid_fresh = f.min(f.saturating_add(c).saturating_sub(pay));
        if unpaid_fresh > 0 {
            if let Some(r) = cur.get(&pid) {
                owe.insert((pid, r.start_us), unpaid_fresh);
            }
        }
    }
    owe
}

/// Coalition names from the live members: the oldest member whose parent is outside the coalition. Coalition 1 is fixed.
fn root_names(p: &Pass, cur: &HashMap<i32, PRec>) -> HashMap<Cid, String> {
    let mut best: HashMap<Cid, (u64, i32, &str)> = HashMap::new();
    for q in &p.procs {
        let Some(r) = cur.get(&q.pid) else { continue };
        if q.pid == 0 || r.cid == 0 {
            continue;
        }
        let parent_inside = r.ppid != q.pid && cur.get(&r.ppid).is_some_and(|pr| pr.cid == r.cid);
        if parent_inside {
            continue;
        }
        let key = (r.start_us, q.pid, q.name.as_str());
        match best.get(&r.cid) {
            Some(b) if (b.0, b.1) <= (key.0, key.1) => {}
            _ => {
                best.insert(r.cid, key);
            }
        }
    }
    let mut names: HashMap<Cid, String> = best
        .into_iter()
        .map(|(cid, (_, _, n))| (cid, n.to_string()))
        .collect();
    names.insert(KERNEL_COALITION, KERNEL_COALITION_NAME.to_string());
    names
}

/// The coalition names for a pass with no history: the member launchd started, the oldest if several; coalition 1 is fixed
/// (`since-boot` names its rows this way).
pub fn coalition_names(p: &Pass) -> HashMap<Cid, String> {
    root_names(p, &current_records(p, None))
}

/// The names for the next window: this pass's, and the older ones of coalitions that are still live with no member now.
fn keep_names(
    mut now: HashMap<Cid, String>,
    prev: Option<&Base>,
    live: &HashMap<Cid, u64>,
) -> HashMap<Cid, String> {
    if let Some(b) = prev {
        for (cid, n) in &b.co_names {
            if live.contains_key(cid) {
                now.entry(*cid).or_insert_with(|| n.clone());
            }
        }
    }
    now
}

#[cfg(test)]
mod tests;
