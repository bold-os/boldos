//! One account of CPU or of a counter: who was charged, and how that closes against the host's total. A window of the CPU
//! ledger, a window of a resource (`cumul`) and a row of either are each one `Book`, and `close_frame` closes a window of
//! either ledger. Pure.

use std::collections::{BTreeMap, HashMap};

/// A resource coalition id.
pub type Cid = u64;
/// The kernel's coalition: kernel_task and launchd.
pub const KERNEL_COALITION: Cid = bold_sys::KERNEL_COALITION;
/// The name of pid 0, which has no rusage and no row in the process table.
pub const KERNEL_NAME: &str = "kernel_task";
/// A birth is "inside the window" when the process started at most this many milliseconds before the last pass: the
/// process table's start time and the pass's clock are two clocks, read apart.
pub const BORN_SLACK_MS: u64 = 2_000;

/// The names a window uses: a coalition's name from this pass or the last one, a process's from this pass.
pub struct Names<'a> {
    pub now: &'a HashMap<Cid, String>,
    pub prev: &'a HashMap<Cid, String>,
    pub procs: &'a HashMap<i32, &'a str>,
}

impl Names<'_> {
    pub fn co(&self, cid: Cid) -> String {
        self.now
            .get(&cid)
            .or_else(|| self.prev.get(&cid))
            .cloned()
            .unwrap_or_else(|| format!("coalition {cid} (no live member)"))
    }

    pub fn process(&self, pid: i32) -> String {
        if pid == 0 {
            KERNEL_NAME.to_string()
        } else {
            self.procs
                .get(&pid)
                .map_or_else(|| format!("pid {pid}"), |n| (*n).to_string())
        }
    }
}

/// The numbers of one window, or of a row's windows added up, in the counter's own unit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Book {
    /// Charged to processes, by name (`over` is inside; coalition 1's own remainder is kernel_task's).
    pub by: BTreeMap<String, u64>,
    /// ΔC by coalition name.
    pub co: BTreeMap<String, u64>,
    /// Of exited tasks (or of members that could not be read), by coalition name, booked one window late.
    pub ex: BTreeMap<String, u64>,
    /// `host − (Σ ΔC + over)`: what no live coalition holds. Signed: the two reads can disagree. 0 when there is no `host`.
    pub kern: i64,
    /// Process charges beyond their coalition's ΔC.
    pub over: u64,
    /// The remainder held at the end, and the one held at the start.
    pub held: u64,
    pub held_in: u64,
    /// The host's growth, when known: for CPU the busy ticks, for disk writes the disks' total.
    pub host: Option<u64>,
}

impl Book {
    /// Add the next window. The windows must come in order with no restart between them: then the carry telescopes, and
    /// only the first window's `held_in` and the last window's `held` count. `first`: `w` is the first of them.
    pub fn add(&mut self, w: &Book, first: bool) {
        if first {
            self.held_in = w.held_in;
        }
        add_all(&mut self.by, &w.by);
        add_all(&mut self.co, &w.co);
        add_all(&mut self.ex, &w.ex);
        self.kern = self.kern.saturating_add(w.kern);
        self.over = self.over.saturating_add(w.over);
        self.held = w.held;
        if let Some(h) = w.host {
            self.host = Some(self.host.unwrap_or(0).saturating_add(h));
        }
    }

    /// `by + ex + kern + held − held_in − host`: zero when the identity holds (exact). Only meaningful with a `host`.
    pub fn identity_gap(&self) -> i128 {
        let sum = |m: &BTreeMap<String, u64>| m.values().map(|v| i128::from(*v)).sum::<i128>();
        sum(&self.by) + sum(&self.ex) + i128::from(self.kern) + i128::from(self.held)
            - i128::from(self.held_in)
            - self.host.map_or(0, i128::from)
    }
}

fn add_all(into: &mut BTreeMap<String, u64>, from: &BTreeMap<String, u64>) {
    for (k, v) in from {
        let e = into.entry(k.clone()).or_insert(0);
        *e = e.saturating_add(*v);
    }
}

/// Close one window of one counter.
///
/// - `w`: what each process grew by, and `cid_of` its coalition.
/// - `delta`: every coalition the window knows, with its growth (0 included). One that is not here is gone: its held
///   remainder is booked, and a process that still reports it is in no tracked coalition.
/// - `carry`: the remainders held one window.
///
/// The rules. Per coalition C: the remainder `r = ΔC − Σw` is held one window if positive (`held`) and booked as `ex`
/// (exited tasks) in the next, unless a negative remainder claims it back first; the negative part that is left is `over`.
/// Coalition 1 (kernel_task and launchd): a positive remainder is kernel_task's own and goes to `by`. A process in no
/// tracked coalition is charged to `by` and `over`. `kern` is `host − (Σ ΔC + over)`.
///
/// Returns the window's book and the remainders it holds for the next one.
pub fn close_frame(
    w: &HashMap<i32, u64>,
    cid_of: &HashMap<i32, Cid>,
    delta: &HashMap<Cid, u64>,
    carry: &HashMap<Cid, u64>,
    host: Option<u64>,
    names: &Names<'_>,
) -> (Book, HashMap<Cid, u64>) {
    let mut members: HashMap<Cid, u64> = HashMap::new();
    for (pid, t) in w {
        let sum = members
            .entry(cid_of.get(pid).copied().unwrap_or(0))
            .or_insert(0);
        *sum = sum.saturating_add(*t);
    }
    let mut book = Book {
        host,
        ..Book::default()
    };
    let mut new_carry: HashMap<Cid, u64> = HashMap::new();
    let mut sum_co: u64 = 0;
    for (&cid, &d) in delta {
        let sum = members.get(&cid).copied().unwrap_or(0);
        let (mut r_pos, r_neg) = if d >= sum { (d - sum, 0) } else { (0, sum - d) };
        let mut held = carry.get(&cid).copied().unwrap_or(0);
        if cid == KERNEL_COALITION && r_pos > 0 {
            // kernel_task has no rusage: what coalition 1 holds beyond launchd's own reading is its own.
            add(&mut book.by, names.process(0), r_pos);
            r_pos = 0;
        }
        if r_neg > 0 {
            let back = held.min(r_neg);
            held -= back;
            book.over = book.over.saturating_add(r_neg - back);
        }
        if held > 0 {
            add(&mut book.ex, names.co(cid), held);
        }
        if r_pos > 0 {
            new_carry.insert(cid, r_pos);
        }
        sum_co = sum_co.saturating_add(d);
        if d > 0 {
            add(&mut book.co, names.co(cid), d);
        }
    }
    // A coalition that is gone: its held remainder cannot be claimed back, so it is booked.
    for (&cid, &held) in carry {
        if held > 0 && !delta.contains_key(&cid) {
            add(&mut book.ex, names.co(cid), held);
        }
    }
    // A process in no tracked coalition is charged by name and counted as beyond its coalition: its CPU is in no ΔC.
    for (pid, &t) in w {
        if cid_of.get(pid).is_none_or(|cid| !delta.contains_key(cid)) {
            book.over = book.over.saturating_add(t);
        }
        add(&mut book.by, names.process(*pid), t);
    }
    book.held = new_carry.values().fold(0u64, |a, v| a.saturating_add(*v));
    book.held_in = carry.values().fold(0u64, |a, v| a.saturating_add(*v));
    book.kern = host.map_or(0, |h| {
        i64::try_from(h)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(sum_co.saturating_add(book.over)).unwrap_or(i64::MAX))
    });
    (book, new_carry)
}

fn add(m: &mut BTreeMap<String, u64>, name: String, v: u64) {
    if v > 0 {
        let e = m.entry(name).or_insert(0);
        *e = e.saturating_add(v);
    }
}
