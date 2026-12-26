use super::*;
use crate::books::KERNEL_NAME;
use std::collections::BTreeMap;

const K: usize = 2;
const P: usize = 1;

fn engine() -> Cumul<K, P> {
    Cumul::new([0])
}

fn names<'a>(
    now: &'a HashMap<Cid, String>,
    prev: &'a HashMap<Cid, String>,
    procs: &'a HashMap<i32, &'a str>,
) -> Names<'a> {
    Names { now, prev, procs }
}

fn co_names(ids: &[Cid]) -> HashMap<Cid, String> {
    ids.iter().map(|i| (*i, format!("co{i}"))).collect()
}

fn proc(pid: i32, born_s: u64, cid: Cid, v: Option<u64>) -> ProcIn<P> {
    ProcIn {
        pid,
        start_us: born_s * 1_000_000,
        cid,
        vals: v.map(|x| [x]),
    }
}

/// One pass at `ts_s` seconds: the sweep's coalition values, the processes, and the host's growth.
fn pass(
    e: &mut Cumul<K, P>,
    ts_s: u64,
    coals: &[(Cid, u64)],
    procs: &[ProcIn<P>],
    dev: Option<u64>,
    restart: bool,
) -> Option<Closed<K, P>> {
    let it = coals.iter().map(|(c, v)| (*c, [*v, 0]));
    if restart || !e.tab.started() {
        e.restart(it);
    } else {
        e.sweep(it);
    }
    let ids: Vec<Cid> = coals.iter().map(|c| c.0).collect();
    let cn = co_names(&ids);
    let pn: HashMap<i32, String> = procs
        .iter()
        .map(|p| (p.pid, format!("p{}", p.pid)))
        .collect();
    let pr: HashMap<i32, &str> = pn.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let empty = HashMap::new();
    let nm = names(&cn, &empty, &pr);
    e.pass(ts_s * 1000, restart, procs, &nm, [dev])
}

fn sum(m: &BTreeMap<String, u64>) -> u64 {
    m.values().sum()
}

#[test]
fn a_new_coalition_counts_whole_an_old_one_is_a_baseline_and_a_shrink_counts_nothing() {
    let mut e = engine();
    // Baseline: coalition 10 at 100.
    assert!(pass(&mut e, 0, &[(10, 100)], &[], None, false).is_none());
    // Window: 10 grew by 50; 11 is new (id above every id seen) with 7; 5 is old, first seen now (baseline).
    e.sweep([(10u64, [150u64, 0]), (11, [7, 0]), (5, [900, 0])].into_iter());
    let c = pass(
        &mut e,
        30,
        &[(10, 150), (11, 7), (5, 900)],
        &[],
        None,
        false,
    )
    .unwrap();
    assert_eq!(c.delta.get(&10).map(|d| d[0]), Some(50));
    assert_eq!(
        c.delta.get(&11).map(|d| d[0]),
        Some(7),
        "a new coalition counts whole"
    );
    assert!(
        !c.delta.contains_key(&5),
        "an old one seen first is a baseline"
    );
    // A counter that goes down counts nothing and is counted.
    let c = pass(
        &mut e,
        60,
        &[(10, 140), (11, 9), (5, 900)],
        &[],
        None,
        false,
    )
    .unwrap();
    assert_eq!(c.delta.get(&10), None);
    assert_eq!(c.delta.get(&11).map(|d| d[0]), Some(2));
    assert_eq!(c.shrink, 1);
}

#[test]
fn a_process_born_in_the_window_counts_whole_an_old_one_with_no_baseline_counts_nothing() {
    let mut e = engine();
    assert!(pass(&mut e, 100, &[(10, 0)], &[], None, false).is_none());
    // Process 1 is old (born at 1 s) and was not in the baseline; process 2 was born at 110 s, inside the window.
    let procs = [proc(1, 1, 10, Some(500)), proc(2, 110, 10, Some(40))];
    let c = pass(&mut e, 130, &[(10, 540)], &procs, Some(540), false).unwrap();
    let b = &c.books[0];
    assert_eq!(b.by.get("p2"), Some(&40));
    assert!(!b.by.contains_key("p1"), "{b:?}");
    // The coalition grew by 540; 40 is explained, 500 is held (booked as ex next window).
    assert_eq!(b.held, 500);
    assert_eq!(b.identity_gap(), 0);
}

#[test]
fn a_positive_remainder_is_held_one_window_then_booked_as_ex_unless_claimed_back() {
    let mut e = engine();
    pass(&mut e, 0, &[(10, 0)], &[], None, false);
    let live = proc(1, 0, 10, Some(0));
    // Window 1: the coalition grew by 100 and the live process by 30: 70 is the remainder of exited tasks.
    let live_30 = ProcIn {
        vals: Some([30]),
        ..live.clone()
    };
    let c = pass(
        &mut e,
        30,
        &[(10, 100)],
        std::slice::from_ref(&live_30),
        Some(100),
        false,
    )
    .unwrap();
    assert_eq!((c.books[0].held, c.books[0].held_in), (70, 0));
    assert!(c.books[0].ex.is_empty());
    assert_eq!(c.books[0].identity_gap(), 0);
    // Window 2: nothing grows. The held 70 is booked as ex.
    let c = pass(
        &mut e,
        60,
        &[(10, 100)],
        std::slice::from_ref(&live_30),
        Some(0),
        false,
    )
    .unwrap();
    assert_eq!(sum(&c.books[0].ex), 70);
    assert_eq!((c.books[0].held, c.books[0].held_in), (0, 70));
    assert_eq!(c.books[0].identity_gap(), 0);
    // Window 3: the process grew by 20 with the coalition at +5: a negative remainder of 15, which nothing holds: over.
    let live_50 = ProcIn {
        vals: Some([50]),
        ..live
    };
    let c = pass(&mut e, 90, &[(10, 105)], &[live_50], Some(5), false).unwrap();
    assert_eq!(c.books[0].over, 15);
    assert_eq!(sum(&c.books[0].by), 20);
    assert_eq!(c.books[0].identity_gap(), 0);
}

#[test]
fn a_negative_remainder_claims_the_held_one_back_before_it_counts_as_over() {
    let mut e = engine();
    pass(&mut e, 0, &[(10, 0)], &[], None, false);
    let p = |v| vec![proc(1, 0, 10, Some(v))];
    // Window 1: coalition +100, process +10: 90 held.
    let c = pass(&mut e, 30, &[(10, 100)], &p(10), Some(100), false).unwrap();
    assert_eq!(c.books[0].held, 90);
    // Window 2: coalition +0, process +60: remainder -60, claimed from the held 90: held 30 is booked, over 0.
    let c = pass(&mut e, 60, &[(10, 100)], &p(70), Some(0), false).unwrap();
    assert_eq!(c.books[0].over, 0);
    assert_eq!(sum(&c.books[0].ex), 30);
    assert_eq!(c.books[0].identity_gap(), 0);
}

#[test]
fn a_held_remainder_of_a_coalition_that_is_gone_is_booked_whole_and_its_member_counts_once() {
    let mut e = engine();
    pass(&mut e, 0, &[(10, 0)], &[], None, false);
    let p = |v| vec![proc(1, 0, 10, Some(v))];
    pass(&mut e, 30, &[(10, 100)], &p(10), Some(100), false).unwrap();
    // Window 2: the coalition's read fails, while its process still reports it and grows by 60.
    let c = pass(&mut e, 60, &[], &p(70), Some(60), false).unwrap();
    let b = &c.books[0];
    assert_eq!((sum(&b.by), sum(&b.ex), b.over, b.kern), (60, 90, 60, 0));
    assert_eq!(b.identity_gap(), 0);
}

#[test]
fn coalition_one_remainder_is_kernel_tasks_own_and_goes_to_by() {
    let mut e = engine();
    pass(&mut e, 0, &[(1, 1000)], &[], None, false);
    let c = pass(&mut e, 30, &[(1, 1800)], &[], Some(800), false).unwrap();
    let b = &c.books[0];
    assert_eq!(b.by.get(KERNEL_NAME), Some(&800));
    assert_eq!(b.held, 0);
    assert_eq!(b.kern, 0);
    assert_eq!(b.identity_gap(), 0);
}

#[test]
fn a_process_in_no_tracked_coalition_is_charged_and_counted_as_over() {
    let mut e = engine();
    pass(&mut e, 0, &[(10, 0)], &[], None, false);
    // Process 9 says coalition 77, which no sweep has; process 8 says 0 (its coalition could not be read).
    let procs = [proc(9, 5, 77, Some(25)), proc(8, 5, 0, Some(5))];
    let c = pass(&mut e, 30, &[(10, 0)], &procs, Some(30), false).unwrap();
    let b = &c.books[0];
    assert_eq!(b.over, 30);
    assert_eq!(sum(&b.by), 30);
    assert_eq!(b.kern, 0, "dev 30 = ΔC 0 + over 30");
    assert_eq!(b.identity_gap(), 0);
}

#[test]
fn without_a_host_total_there_is_no_kern_and_no_identity_is_claimed() {
    let mut e = engine();
    pass(&mut e, 0, &[(10, 0)], &[], None, false);
    let c = pass(
        &mut e,
        30,
        &[(10, 40)],
        &[proc(1, 0, 10, Some(0))],
        None,
        false,
    )
    .unwrap();
    let b = &c.books[0];
    assert_eq!((b.host, b.kern), (None, 0));
}

#[test]
fn a_restart_drops_the_carry_and_the_baseline() {
    let mut e = engine();
    pass(&mut e, 0, &[(10, 0)], &[], None, false);
    let c = pass(&mut e, 30, &[(10, 100)], &[], Some(100), false).unwrap();
    assert_eq!(c.books[0].held, 100);
    // The restart pass is a baseline: no window, and the 100 held is gone with the carry.
    assert!(pass(&mut e, 400, &[(10, 300)], &[], Some(200), true).is_none());
    let c = pass(&mut e, 430, &[(10, 310)], &[], Some(10), false).unwrap();
    assert_eq!((c.books[0].held_in, c.books[0].held), (0, 10));
}

/// A tiny deterministic generator.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

struct SimProc {
    pid: i32,
    born_ms: u64,
    cid: Cid,
    val: u64,
    readable: bool,
}

struct SimCoal {
    id: Cid,
    exited: u64,
}

/// A Mac: coalitions with live processes, whose counters grow, and tasks that exit into their coalition's total.
struct World {
    rng: Rng,
    now_ms: u64,
    next_pid: i32,
    next_cid: Cid,
    coals: Vec<SimCoal>,
    procs: Vec<SimProc>,
    /// Growth of every counter the world ever had, reaped coalitions included.
    total: u64,
    reaping: bool,
}

impl World {
    fn new(seed: u64, reaping: bool) -> World {
        let mut w = World {
            rng: Rng(seed | 1),
            now_ms: 1_000_000,
            next_pid: 100,
            next_cid: 2,
            coals: vec![SimCoal { id: 1, exited: 0 }],
            procs: vec![],
            total: 0,
            reaping,
        };
        for _ in 0..6 {
            w.spawn_coalition();
        }
        w
    }

    fn spawn_proc(&mut self, cid: Cid, base: u64) {
        let readable = self.rng.below(8) != 0;
        self.next_pid += 1;
        self.procs.push(SimProc {
            pid: self.next_pid,
            born_ms: self.now_ms,
            cid,
            val: base,
            readable,
        });
    }

    fn spawn_coalition(&mut self) {
        let id = self.next_cid;
        self.next_cid += 1;
        self.coals.push(SimCoal { id, exited: 0 });
        for _ in 0..1 + self.rng.below(3) {
            self.spawn_proc(id, 0);
        }
    }

    /// Five seconds pass.
    fn tick(&mut self) {
        self.now_ms += 5_000;
        for i in 0..self.procs.len() {
            let g = if self.rng.below(3) == 0 {
                self.rng.below(5_000)
            } else {
                0
            };
            self.procs[i].val += g;
            self.total += g;
        }
        // Some exit: their counters stay in the coalition.
        let mut i = 0;
        while i < self.procs.len() {
            if self.rng.below(9) == 0 {
                let p = self.procs.swap_remove(i);
                if let Some(c) = self.coals.iter_mut().find(|c| c.id == p.cid) {
                    c.exited += p.val;
                }
            } else {
                i += 1;
            }
        }
        // Some are born, in old coalitions or in a new one.
        if self.rng.below(3) == 0 {
            let live: Vec<Cid> = self.coals.iter().map(|c| c.id).collect();
            let cid = live[usize::try_from(self.rng.below(live.len() as u64)).unwrap()];
            self.spawn_proc(cid, 0);
        }
        if self.rng.below(5) == 0 {
            self.spawn_coalition();
        }
        // Empty coalitions may be reaped: what they counted is in the host's total and in no later sweep.
        if self.reaping {
            let procs = &self.procs;
            self.coals
                .retain(|c| c.id == 1 || procs.iter().any(|p| p.cid == c.id));
        }
    }

    fn coal_values(&self) -> Vec<(Cid, u64)> {
        self.coals
            .iter()
            .map(|c| {
                let live: u64 = self
                    .procs
                    .iter()
                    .filter(|p| p.cid == c.id)
                    .map(|p| p.val)
                    .sum();
                (c.id, c.exited + live)
            })
            .collect()
    }

    fn proc_ins(&self) -> Vec<ProcIn<P>> {
        self.procs
            .iter()
            .map(|p| ProcIn {
                pid: p.pid,
                start_us: p.born_ms * 1000,
                cid: p.cid,
                vals: p.readable.then_some([p.val]),
            })
            .collect()
    }
}

/// Run `windows` windows of 30 s over a random world. Every window's identity must close to the byte, whatever the host
/// total says (`dev_of` makes it from the true growth), and the sums over the windows telescope.
fn run(
    seed: u64,
    reaping: bool,
    dev_of: impl Fn(&mut Rng, u64) -> u64,
    windows: usize,
) -> Vec<Book> {
    let mut w = World::new(seed, reaping);
    let mut e = engine();
    let first = w.coal_values();
    e.restart(first.iter().map(|(c, v)| (*c, [*v, 0])));
    let (cn, pn): (HashMap<Cid, String>, HashMap<i32, String>) = (HashMap::new(), HashMap::new());
    let mut books = Vec::new();
    let mut last_total = w.total;
    let _ = e.pass(
        w.now_ms,
        true,
        &w.proc_ins(),
        &names(
            &cn,
            &cn,
            &pn.iter().map(|(k, v)| (*k, v.as_str())).collect(),
        ),
        [None],
    );
    for _ in 0..windows {
        for _ in 0..6 {
            w.tick();
            e.sweep(w.coal_values().into_iter().map(|(c, v)| (c, [v, 0])));
        }
        let growth = w.total - last_total;
        last_total = w.total;
        let dev = dev_of(&mut w.rng, growth);
        let procs = w.proc_ins();
        let cnames: HashMap<Cid, String> = w
            .coals
            .iter()
            .map(|c| (c.id, format!("co{}", c.id)))
            .collect();
        let pnames: HashMap<i32, String> = w
            .procs
            .iter()
            .map(|p| (p.pid, format!("p{}", p.pid)))
            .collect();
        let pr: HashMap<i32, &str> = pnames.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let nm = names(&cnames, &cn, &pr);
        // The last sweep of the window is the pass's own: it was given to `sweep` above.
        let c = e
            .pass(w.now_ms, false, &procs, &nm, [Some(dev)])
            .expect("a window");
        let b = c.books.into_iter().next().unwrap();
        assert_eq!(b.identity_gap(), 0, "seed {seed}: {b:?}");
        books.push(b);
    }
    books
}

#[test]
fn the_identity_closes_to_the_byte_over_random_windows_whatever_the_host_total_says() {
    for seed in 1..=40u64 {
        // A host total that is right, too high, too low, zero and stale in turn.
        for kind in 0..5u64 {
            let books = run(
                seed.wrapping_mul(2_654_435_761) ^ kind,
                seed % 2 == 0,
                |rng, g| match kind {
                    0 => g,
                    1 => g + rng.below(50_000),
                    2 => g / 2,
                    3 => 0,
                    _ => rng.below(100_000),
                },
                12,
            );
            // The windows telescope: Σ(by + ex + kern) over the row = Σ dev − held_end + held_in_start.
            let lhs: i128 = books
                .iter()
                .map(|b| i128::from(sum(&b.by)) + i128::from(sum(&b.ex)) + i128::from(b.kern))
                .sum();
            let dev: i128 = books.iter().map(|b| i128::from(b.host.unwrap())).sum();
            let (first, last) = (books.first().unwrap(), books.last().unwrap());
            assert_eq!(
                lhs,
                dev - i128::from(last.held) + i128::from(first.held_in),
                "seed {seed} kind {kind}"
            );
        }
    }
}

#[test]
fn a_coherent_host_leaves_no_kernel_remainder_when_no_coalition_is_reaped() {
    let mut nonzero_held = 0;
    for seed in 1..=40u64 {
        let books = run(seed.wrapping_mul(7_919), false, |_, g| g, 12);
        for b in &books {
            // The host grew by exactly what the coalitions grew by, and every process is inside its coalition.
            assert_eq!(b.kern, 0, "seed {seed}: {b:?}");
            assert_eq!(b.over, 0, "seed {seed}: {b:?}");
            nonzero_held += usize::from(b.held > 0);
        }
    }
    assert!(
        nonzero_held > 20,
        "the worlds must exercise the carry: {nonzero_held}"
    );
}
