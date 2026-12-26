//! The generic core of the resource ledger: a cumulative counter per coalition, swept every few seconds, and the same
//! counter per process, read every pass, closed into a window with the CPU ledger's rules (docs/parts/cpu.md, "More than
//! CPU"). Pure: no I/O, no clock, no kernel. `io`, `lw`, `en` and `churn` all run on it; the CPU ledger (`ledger`) keeps
//! its own sweeps because it has the owed rule and a host tick pair. Both close a window with `books::close_frame`, which
//! has the rules per coalition.
//!
//! The rules of the counters, as in `ledger`:
//! - a coalition created since the last sweep (its id is above every id seen) counts its whole value; an older one seen
//!   for the first time is a baseline only; a slot that went down counts 0 and is counted (`shrink`).
//! - a process born inside the window counts its whole life; an older one with no baseline counts nothing; a process
//!   whose counter went down (an exec replaced its task) counts the new value.
//!
//! ```text
//! by + ex + kern + held − held_in = dev           THE IDENTITY, when the host total `dev` is known
//! kern = dev − (Σ ΔC + over)
//! ```
//!
//! `dev` may be a little old (the guard samples the disks every 60 s). Its error is inside `kern`, so the identity
//! still closes to the byte; the row says how old `dev` was.

use crate::books::{close_frame, Book, Cid, Names, BORN_SLACK_MS};
use std::collections::{HashMap, HashSet};

/// Per-coalition counters, `K` slots each, and what they grew by since the window began.
pub struct CoalTab<const K: usize> {
    started: bool,
    gen: u32,
    max_cid: Cid,
    /// (the generation of the sweep that last saw it, its values).
    last: HashMap<Cid, (u32, [u64; K])>,
    /// Growth in the window; only coalitions with some growth are here.
    delta: HashMap<Cid, [u64; K]>,
    shrink: u32,
}

impl<const K: usize> Default for CoalTab<K> {
    fn default() -> Self {
        CoalTab {
            started: false,
            gen: 0,
            max_cid: 0,
            last: HashMap::new(),
            delta: HashMap::new(),
            shrink: 0,
        }
    }
}

impl<const K: usize> CoalTab<K> {
    pub fn started(&self) -> bool {
        self.started
    }

    /// A restart: these values are the baseline, nothing is counted.
    pub fn baseline(&mut self, coals: impl Iterator<Item = (Cid, [u64; K])>) {
        self.started = true;
        self.gen = self.gen.wrapping_add(1);
        self.delta.clear();
        self.shrink = 0;
        self.last.clear();
        self.max_cid = 0;
        for (id, v) in coals {
            self.last.insert(id, (self.gen, v));
            self.max_cid = self.max_cid.max(id);
        }
    }

    /// One sweep after the baseline.
    pub fn accumulate(&mut self, coals: impl Iterator<Item = (Cid, [u64; K])>) {
        self.gen = self.gen.wrapping_add(1);
        let (gen, prev_max) = (self.gen, self.max_cid);
        let mut max = prev_max;
        for (id, v) in coals {
            max = max.max(id);
            match self.last.get_mut(&id) {
                Some((g, l)) => {
                    let mut d = [0u64; K];
                    let mut any = false;
                    for ((dd, cur), was) in d.iter_mut().zip(v.iter()).zip(l.iter()) {
                        if cur >= was {
                            *dd = cur - was;
                            any |= *dd > 0;
                        } else {
                            // A counter that went down counts nothing and is reported.
                            self.shrink = self.shrink.saturating_add(1);
                        }
                    }
                    *l = v;
                    *g = gen;
                    if any {
                        add_into(self.delta.entry(id).or_insert([0; K]), &d);
                    }
                }
                None if id > prev_max => {
                    // Created since the last sweep: all of it is new.
                    self.last.insert(id, (gen, v));
                    if v.iter().any(|x| *x > 0) {
                        add_into(self.delta.entry(id).or_insert([0; K]), &v);
                    }
                }
                None => {
                    // An older coalition seen for the first time (its read failed before): a baseline only.
                    self.last.insert(id, (gen, v));
                }
            }
        }
        self.max_cid = max;
        self.last.retain(|_, (g, _)| *g == gen);
    }

    /// Did the last sweep see this coalition?
    fn tracked(&self, cid: Cid) -> bool {
        self.last.contains_key(&cid)
    }

    /// The window's growth and its shrink count; the table starts a new window.
    pub fn take(&mut self) -> (HashMap<Cid, [u64; K]>, u32) {
        let shrink = std::mem::take(&mut self.shrink);
        (std::mem::take(&mut self.delta), shrink)
    }
}

/// One process at a pass. `vals` is None when its rusage could not be read (another uid as a normal user, a zombie, or
/// born between the two reads).
#[derive(Clone, Debug)]
pub struct ProcIn<const P: usize> {
    pub pid: i32,
    pub start_us: u64,
    pub cid: Cid,
    pub vals: Option<[u64; P]>,
}

struct PBase<const P: usize> {
    ts_ms: u64,
    procs: HashMap<i32, (u64, [u64; P])>,
    /// The remainders held one window, per metric.
    carry: [HashMap<Cid, u64>; P],
}

/// A closed window: one `Book` per process metric, and the coalition growth of every slot.
pub struct Closed<const K: usize, const P: usize> {
    pub dt_ms: u64,
    pub books: [Book; P],
    /// The window's growth of every tracked slot, by coalition id (the slots with no process side read from here).
    pub delta: HashMap<Cid, [u64; K]>,
    /// The growth of each live process that grew, with its coalition (`hog` names an app's processes from it).
    pub grown: Vec<(Cid, i32, [u64; P])>,
    pub shrink: u32,
}

/// The engine: `K` coalition slots, of which `P` also have a per-process counter (`pcol[m]` is the coalition slot of
/// process metric `m`).
pub struct Cumul<const K: usize, const P: usize> {
    pcol: [usize; P],
    pub tab: CoalTab<K>,
    base: Option<PBase<P>>,
}

impl<const K: usize, const P: usize> Cumul<K, P> {
    pub fn new(pcol: [usize; P]) -> Self {
        Cumul {
            pcol,
            tab: CoalTab::default(),
            base: None,
        }
    }

    /// A restart of the baseline (the first sweep, a late sweep): the carry does not survive.
    pub fn restart(&mut self, coals: impl Iterator<Item = (Cid, [u64; K])>) {
        self.tab.baseline(coals);
        self.base = None;
    }

    /// A sweep between passes.
    pub fn sweep(&mut self, coals: impl Iterator<Item = (Cid, [u64; K])>) {
        self.tab.accumulate(coals);
    }

    /// A pass whose sweep was already given to `restart` or `sweep`: the window since the last pass. None for a baseline
    /// pass (the first, or the first after a restart); the process records are kept for the next one.
    pub fn pass(
        &mut self,
        ts_ms: u64,
        restarted: bool,
        procs: &[ProcIn<P>],
        names: &Names<'_>,
        dev: [Option<u64>; P],
    ) -> Option<Closed<K, P>> {
        let prev = if restarted { None } else { self.base.take() };
        let cur: HashMap<i32, (u64, [u64; P])> = procs
            .iter()
            .filter_map(|p| p.vals.map(|v| (p.pid, (p.start_us, v))))
            .collect();
        let closed = prev
            .as_ref()
            .map(|b| self.close(b, ts_ms, procs, &cur, names, dev));
        let carry = closed
            .as_ref()
            .map_or_else(|| std::array::from_fn(|_| HashMap::new()), |c| c.1.clone());
        self.base = Some(PBase {
            ts_ms,
            procs: cur,
            carry,
        });
        if closed.is_none() {
            // A baseline pass: the window it opens starts here.
            let _ = self.tab.take();
        }
        closed.map(|c| c.0)
    }

    fn close(
        &mut self,
        prev: &PBase<P>,
        ts_ms: u64,
        procs: &[ProcIn<P>],
        cur: &HashMap<i32, (u64, [u64; P])>,
        names: &Names<'_>,
        dev: [Option<u64>; P],
    ) -> (Closed<K, P>, [HashMap<Cid, u64>; P]) {
        // Growth per process.
        let mut w: HashMap<i32, [u64; P]> = HashMap::new();
        for (pid, (start, v)) in cur {
            let g = match prev.procs.get(pid).filter(|b| b.0 == *start) {
                Some((_, b)) => {
                    let mut g = [0u64; P];
                    for ((x, now), was) in g.iter_mut().zip(v.iter()).zip(b.iter()) {
                        // A smaller counter: the task was replaced (exec), so the new value is all new.
                        *x = if now >= was { now - was } else { *now };
                    }
                    g
                }
                None if start / 1000 + BORN_SLACK_MS >= prev.ts_ms => *v,
                None => continue,
            };
            if g.iter().any(|x| *x > 0) {
                w.insert(*pid, g);
            }
        }
        let cid_of: HashMap<i32, Cid> = procs.iter().map(|p| (p.pid, p.cid)).collect();
        let (delta, shrink) = self.tab.take();
        // The coalitions this window knows: the ones that grew, and those with a process or a held remainder that the last
        // sweep saw.
        let known: HashSet<Cid> = w
            .keys()
            .filter_map(|pid| cid_of.get(pid))
            .chain(prev.carry.iter().flat_map(HashMap::keys))
            .copied()
            .filter(|c| self.tab.tracked(*c))
            .chain(delta.keys().copied())
            .collect();

        let mut books: [Book; P] = std::array::from_fn(|_| Book::default());
        let mut new_carry: [HashMap<Cid, u64>; P] = std::array::from_fn(|_| HashMap::new());
        let metrics = books.iter_mut().zip(new_carry.iter_mut()).zip(&prev.carry);
        for (m, ((book, new_carry), carry)) in metrics.enumerate() {
            let col = self.pcol.get(m).copied().unwrap_or(0);
            let grew: HashMap<i32, u64> = w.iter().map(|(pid, g)| (*pid, at(g, m))).collect();
            let grown: HashMap<Cid, u64> = known
                .iter()
                .map(|c| (*c, delta.get(c).map_or(0, |x| at(x, col))))
                .collect();
            let dv = dev.get(m).copied().flatten();
            (*book, *new_carry) = close_frame(&grew, &cid_of, &grown, carry, dv, names);
        }
        let grown = w
            .iter()
            .map(|(pid, g)| (cid_of.get(pid).copied().unwrap_or(0), *pid, *g))
            .collect();
        (
            Closed {
                dt_ms: ts_ms.saturating_sub(prev.ts_ms),
                books,
                delta,
                grown,
                shrink,
            },
            new_carry,
        )
    }
}

/// Element `i` of a counter array, 0 past its end.
fn at<const N: usize>(a: &[u64; N], i: usize) -> u64 {
    a.get(i).copied().unwrap_or(0)
}

fn add_into<const N: usize>(into: &mut [u64; N], from: &[u64; N]) {
    for (a, b) in into.iter_mut().zip(from.iter()) {
        *a = a.saturating_add(*b);
    }
}

#[cfg(test)]
mod tests;
