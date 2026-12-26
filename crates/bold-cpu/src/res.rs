//! The resource ledger beside the CPU ledger (`docs/parts/cpu.md`, "More than CPU"): the same sweeps and passes, five more
//! blocks, each in a file of its own:
//!
//! - `io.jsonl`: disk bytes written and read. Closed like CPU, against the guard's disk total (`disks`): `by + ex + kern +
//!   held − held_in = dev` for the writes.
//! - `lw.jsonl`: logical writes (the writer that caused the SSD wear). Attribution only.
//! - `en.jsonl`: CPU, GPU and ANE energy and GPU time. Attribution only.
//! - `mem.jsonl`: memory, a level read once per pass: each coalition's footprint (max and last), the host's page books,
//!   swap-ins, and, as root, the biggest processes from the jetsam snapshot. No identity.
//! - `churn.jsonl`: process births and wakeups. Attribution only.
//!
//! Every number comes from slots the sweep already reads (`bold_sys::cru`) and from the per-process counters the pass already
//! reads (`bold_sys::Usage`, rusage V6): no new kernel read in the 5 s sweep. The only reads of their own are once per pass
//! (30 s): the host page sysctls, the jetsam snapshot (root), and the guard's `disks-status.json`.
//!
//! The arithmetic is `cumul`; this module is the wiring, the row builders and the row text. Each row keeps a fixed top-N of
//! names and one "other" entry, as `cpu.jsonl` does.

use crate::books::{Book, Cid, Names};
use crate::cumul::{Closed, Cumul};
use crate::disks::{self, DevBase};
use crate::hog::{AppRow, Energy, EnergyRow, MAX_PROCS};
use crate::ledger::Ledger;
use crate::row::{other, pairs, top_in};
use crate::store::{self, RowFile};
use crate::sweep::{Jetsam, PassData, P};
use bold_proto::json::{self, Value};
use bold_sys::{cru, CoalUsage};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

/// The coalition slots the engine tracks, in order.
pub const K: usize = 16;

pub mod ix {
    pub const IO_R: usize = 0;
    pub const IO_W: usize = 1;
    pub const LW_IMM: usize = 2;
    pub const LW_DEF: usize = 3;
    pub const LW_INV: usize = 4;
    pub const LW_META: usize = 5;
    pub const LW_EXT: usize = 6;
    /// imm + def + inv + meta: what a process's `ri_logical_writes` counts.
    pub const LW_ALL: usize = 7;
    pub const EN_CPU: usize = 8;
    pub const EN_GPU: usize = 9;
    pub const EN_ANE: usize = 10;
    pub const GPU_NS: usize = 11;
    pub const BORN: usize = 12;
    pub const IWK: usize = 13;
    pub const IDLE_WK: usize = 14;
    pub const SWAPIN: usize = 15;
}
use ix::*;

/// The coalition slot of each per-process counter.
pub const PCOL: [usize; P] = [IO_W, LW_ALL, EN_CPU];
/// Which per-process counter is which.
const M_IO: usize = 0;
const M_LW: usize = 1;
const M_EN: usize = 2;

/// The top-N of each list in a row (the research's sizes; not to be raised).
const N_W_BY: usize = 16;
const N_W_CO: usize = 16;
const N_W_EX: usize = 8;
const N_R_CO: usize = 8;
const N_LW: usize = 16;
const N_LW_EX: usize = 8;
const N_EN_CPU: usize = 16;
const N_EN_EX: usize = 8;
const N_EN_GPU: usize = 8;
const N_EN_ANE: usize = 4;
const N_BORN: usize = 8;
const N_IWK: usize = 8;
const N_FP_CO: usize = 16;
const N_FP_P: usize = 16;
const N_SWAPIN: usize = 8;

/// The engine's coalition values from one coalition's counters.
pub fn coal_vals(u: &CoalUsage) -> [u64; K] {
    let g = |i: usize| u.slot(i).unwrap_or(0);
    let (imm, def, inv, meta) = (
        g(cru::LOGICAL_IMMEDIATE),
        g(cru::LOGICAL_DEFERRED),
        g(cru::LOGICAL_INVALIDATED),
        g(cru::LOGICAL_METADATA),
    );
    let ext = cru::LOGICAL_EXTERNAL
        .iter()
        .fold(0u64, |a, i| a.saturating_add(g(*i)));
    let all = imm
        .saturating_add(def)
        .saturating_add(inv)
        .saturating_add(meta);
    [
        g(cru::BYTES_READ),
        g(cru::BYTES_WRITTEN),
        imm,
        def,
        inv,
        meta,
        ext,
        all,
        g(cru::ENERGY_NJ),
        g(cru::GPU_ENERGY_NJ),
        g(cru::ANE_ENERGY_NJ),
        g(cru::GPU_TIME),
        g(cru::TASKS_STARTED),
        g(cru::INTERRUPT_WAKEUPS),
        g(cru::PLATFORM_IDLE_WAKEUPS),
        g(cru::SWAPINS),
    ]
}

/// The slots whose growth is named by coalition only (no per-process side), and the row key of each.
const NAMED: [usize; 7] = [IO_R, EN_GPU, EN_ANE, GPU_NS, BORN, IWK, SWAPIN];

fn named_pos(slot: usize) -> usize {
    NAMED.iter().position(|s| *s == slot).unwrap_or(0)
}

/// The host's page books at the last pass of a row, bytes (None: that sysctl could not be read).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Host {
    pub ram: Option<u64>,
    pub free: Option<u64>,
    pub file: Option<u64>,
    pub anon: Option<u64>,
    /// The compressor's physical size.
    pub cmp: Option<u64>,
    /// What the compressor's segments hold, uncompressed (it includes pages that went on to swap).
    pub cmp_logical: Option<u64>,
    pub swap_used: Option<u64>,
    /// The zone map's wired size (root only: from the jetsam snapshot).
    pub zone: Option<u64>,
}

/// The host's page books from sysctls (no allocation; a normal user can read them all).
pub fn host_books() -> Host {
    let u = |n: &std::ffi::CStr| bold_sys::sysctl_int_c(n).and_then(|v| u64::try_from(v).ok());
    let page = u(c"hw.pagesize").filter(|p| *p > 0).unwrap_or(16_384);
    let pages = |n: &std::ffi::CStr| u(n).map(|c| c.saturating_mul(page));
    let free = match (
        pages(c"vm.page_free_count"),
        pages(c"vm.page_speculative_count"),
    ) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    Host {
        ram: u(c"hw.memsize"),
        free,
        file: pages(c"vm.page_pageable_external_count"),
        anon: pages(c"vm.page_pageable_internal_count"),
        cmp: u(c"vm.compressor_bytes_used"),
        cmp_logical: pages(c"vm.compressor_segment_pages_compressed"),
        swap_used: bold_sys::swap_usage().map(|(total, avail)| total.saturating_sub(avail)),
        zone: None,
    }
}

const MB: u64 = 1 << 20;

fn mb(x: u64) -> u64 {
    (x + MB / 2) / MB
}

impl Host {
    fn to_value(self) -> Value {
        let m = |x: Option<u64>| x.map_or(Value::Null, |v| json::n(mb(v) as f64));
        // The rest of RAM after free, file cache, anonymous memory and the compressor: wired memory, the kernel and
        // anything the four do not name. A subtraction, not a reading.
        let rest = match (self.ram, self.free, self.file, self.anon, self.cmp) {
            (Some(r), Some(f), Some(c), Some(a), Some(z)) => Some(
                i128::from(mb(r))
                    - i128::from(mb(f))
                    - i128::from(mb(c))
                    - i128::from(mb(a))
                    - i128::from(mb(z)),
            ),
            _ => None,
        };
        json::obj(vec![
            ("ram_mb", m(self.ram)),
            ("free_mb", m(self.free)),
            ("file_mb", m(self.file)),
            ("anon_mb", m(self.anon)),
            ("cmp_mb", m(self.cmp)),
            ("cmp_logical_mb", m(self.cmp_logical)),
            ("rest_mb", rest.map_or(Value::Null, |r| json::n(r as f64))),
            ("swap_used_mb", m(self.swap_used)),
            ("zone_mb", m(self.zone)),
        ])
    }
}

/// What a row says of the biggest processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FpP {
    /// This daemon is not root: the jetsam snapshot is refused.
    NotRoot,
    /// Root, but the snapshot failed (the errno).
    Failed(i32),
    /// Name, footprint, compressed and IOKit-mapped bytes, largest footprint first.
    Read(Vec<(String, u64, u64, u64)>),
}

/// The `n` processes of a jetsam snapshot with the largest footprint, named by `name_of(pid)` (the ledger's name, else the
/// snapshot's own). Pure: `page` is the page size.
pub fn fp_top(
    procs: &[bold_sys::JetsamEntry],
    page: u64,
    n: usize,
    name_of: impl Fn(i32) -> Option<String>,
) -> Vec<(String, u64, u64, u64)> {
    let mut v: Vec<&bold_sys::JetsamEntry> = procs.iter().filter(|p| p.pages > 0).collect();
    v.sort_by(|a, b| b.pages.cmp(&a.pages).then_with(|| a.pid.cmp(&b.pid)));
    v.truncate(n);
    v.into_iter()
        .map(|p| {
            let name = name_of(p.pid)
                .unwrap_or_else(|| String::from_utf8_lossy(p.name_bytes()).into_owned());
            (
                name,
                p.pages.saturating_mul(page),
                p.compressed_pages.saturating_mul(page),
                p.iokit_pages.saturating_mul(page),
            )
        })
        .collect()
}

/// The memory block of a row in progress.
#[derive(Clone, Debug)]
struct MemAcc {
    passes: u32,
    /// The largest footprint each name had at any pass of the row.
    max: BTreeMap<String, u64>,
    /// The footprints at the last pass, by name: coalitions with one name are added.
    last: BTreeMap<String, u64>,
    host: Host,
    fp_p: FpP,
}

impl MemAcc {
    fn new() -> MemAcc {
        MemAcc {
            passes: 0,
            max: BTreeMap::new(),
            last: BTreeMap::new(),
            host: Host::default(),
            fp_p: FpP::NotRoot,
        }
    }
}

/// The row in progress, all blocks.
struct Acc {
    windows: u32,
    ts_ms: u64,
    dt_ms: u64,
    m: [Book; P],
    /// The windows that had a host total for the disk writes.
    dev_windows: u32,
    /// Σ ΔC of each tracked slot.
    sums: [u64; K],
    named: [BTreeMap<String, u64>; 7],
    /// CPU energy (nJ) of each live process, by (coalition name, process name): the processes a power hog names.
    en_procs: BTreeMap<(String, String), u64>,
    dev_r: u64,
    dev_r_windows: u32,
    dev_at_ms: Option<u64>,
    dev_from_ms: Option<u64>,
    shrink: u64,
    mem: MemAcc,
}

impl Acc {
    fn new() -> Acc {
        Acc {
            windows: 0,
            ts_ms: 0,
            dt_ms: 0,
            m: Default::default(),
            dev_windows: 0,
            sums: [0; K],
            named: Default::default(),
            en_procs: BTreeMap::new(),
            dev_r: 0,
            dev_r_windows: 0,
            dev_at_ms: None,
            dev_from_ms: None,
            shrink: 0,
            mem: MemAcc::new(),
        }
    }
}

static NO_NAMES: BTreeMap<String, u64> = BTreeMap::new();

impl Acc {
    /// Σ ΔC of tracked slot `i`.
    fn sum(&self, i: usize) -> u64 {
        self.sums.get(i).copied().unwrap_or(0)
    }

    /// The names that slot `slot` grew by.
    fn named_of(&self, slot: usize) -> &BTreeMap<String, u64> {
        self.named.get(named_pos(slot)).unwrap_or(&NO_NAMES)
    }
}

/// The resource ledger's state: the engine, the row in progress, the disk base.
pub struct Res {
    eng: Cumul<K, P>,
    acc: Acc,
    root: bool,
    disks_path: PathBuf,
    dev: DevBase,
    /// The layout of the last sweep held every slot the blocks read.
    ok: bool,
    was_ok: bool,
    /// What the last window's host total did: for `status.json`.
    dev_state: &'static str,
    /// The energy of every app in the row `take_rows` just closed, before its top-N cut (`take_energy`).
    energy: Option<EnergyRow>,
}

impl Res {
    pub fn new(root: bool, disks_path: PathBuf) -> Res {
        Res {
            eng: Cumul::new(PCOL),
            acc: Acc::new(),
            root,
            disks_path,
            dev: DevBase::default(),
            ok: true,
            was_ok: true,
            dev_state: "none yet",
            energy: None,
        }
    }

    /// Windows in the row in progress.
    pub fn windows(&self) -> u32 {
        self.acc.windows
    }

    /// One coalition sweep. `restart`: the CPU ledger restarted its baseline at this sweep. Returns true when the blocks took
    /// a baseline here (a restart, the first sweep, or the layout came back), so a pass opens no window from it.
    pub fn sweep(&mut self, usage: &[(Cid, CoalUsage)], restart: bool) -> bool {
        let ok = usage.iter().all(|(_, u)| u.has_resource_slots());
        self.was_ok = self.ok;
        self.ok = ok;
        if !ok {
            return true;
        }
        let it = usage.iter().map(|(c, u)| (*c, coal_vals(u)));
        if restart || !self.was_ok || !self.eng.tab.started() {
            self.eng.restart(it);
            true
        } else {
            self.eng.sweep(it);
            false
        }
    }

    /// One process pass (its sweep is the pass's own). `ledger_restart`: the CPU ledger restarted at this pass.
    pub fn on_pass(&mut self, d: &PassData, led: &Ledger, ledger_restart: bool) {
        let restarted = self.sweep(&d.usage, ledger_restart) || ledger_restart;
        if !self.ok {
            self.dev_state = "layout";
            return;
        }
        let ts = d.pass.sweep.ts_ms;
        if restarted {
            self.dev.reset();
        }
        let from = self.dev.at_ms();
        let sample = disks::read(&self.disks_path);
        let had_file = sample.is_some();
        let delta = self.dev.feed(ts, sample);
        self.dev_state = match (&delta, had_file) {
            (Some(_), _) => "ok",
            (None, true) if restarted => "baseline",
            (None, true) => "stale",
            (None, false) => "no file",
        };
        let (now, prev) = led.names();
        let pnames: HashMap<i32, &str> = d
            .pass
            .procs
            .iter()
            .map(|p| (p.pid, p.name.as_str()))
            .collect();
        let names = Names {
            now,
            prev,
            procs: &pnames,
        };
        let dev = [delta.map(|x| x.written), None, None];
        if let Some(c) = self.eng.pass(ts, restarted, &d.res_procs, &names, dev) {
            let first = self.acc.windows == 0;
            self.add_window(
                &c,
                &names,
                ts,
                delta.map(|x| (x.read, x.at_ms)),
                from,
                first,
            );
        }
        self.mem_pass(d, &names);
    }

    fn add_window(
        &mut self,
        c: &Closed<K, P>,
        names: &Names<'_>,
        ts: u64,
        dev_r: Option<(u64, u64)>,
        dev_from: Option<u64>,
        first: bool,
    ) {
        let a = &mut self.acc;
        a.windows += 1;
        a.ts_ms = ts;
        a.dt_ms = a.dt_ms.saturating_add(c.dt_ms);
        a.shrink += u64::from(c.shrink);
        for (m, b) in c.books.iter().enumerate() {
            if let Some(s) = a.m.get_mut(m) {
                s.add(b, first);
            }
        }
        if c.books.get(M_IO).is_some_and(|b| b.host.is_some()) {
            a.dev_windows += 1;
        }
        if let Some((r, at)) = dev_r {
            a.dev_r = a.dev_r.saturating_add(r);
            a.dev_r_windows += 1;
            a.dev_at_ms = Some(at);
            if first {
                a.dev_from_ms = dev_from;
            }
        }
        for (cid, pid, g) in &c.grown {
            let nj = g.get(M_EN).copied().unwrap_or(0);
            if nj > 0 {
                let e = a
                    .en_procs
                    .entry((names.co(*cid), names.process(*pid)))
                    .or_insert(0);
                *e = e.saturating_add(nj);
            }
        }
        for (cid, d) in &c.delta {
            for (i, v) in d.iter().enumerate() {
                if let Some(s) = a.sums.get_mut(i) {
                    *s = s.saturating_add(*v);
                }
            }
            let mut name: Option<String> = None;
            for (pos, slot) in NAMED.iter().enumerate() {
                let v = d.get(*slot).copied().unwrap_or(0);
                if v > 0 {
                    let n = name.get_or_insert_with(|| names.co(*cid));
                    if let Some(m) = a.named.get_mut(pos) {
                        let e = m.entry(n.clone()).or_insert(0);
                        *e = e.saturating_add(v);
                    }
                }
            }
        }
    }

    /// The memory level at a pass: each coalition's footprint, the host's page books, and (root) the biggest processes.
    fn mem_pass(&mut self, d: &PassData, names: &Names<'_>) {
        let m = &mut self.acc.mem;
        m.passes += 1;
        m.last.clear();
        for (c, u) in &d.usage {
            if let Some(v) = u.slot(cru::PHYS_FOOTPRINT).filter(|v| *v > 0) {
                let e = m.last.entry(names.co(*c)).or_insert(0);
                *e = e.saturating_add(v);
            }
        }
        for (n, v) in &m.last {
            let e = m.max.entry(n.clone()).or_insert(0);
            *e = (*e).max(*v);
        }
        m.host = host_books();
        m.fp_p = match &d.jetsam {
            Jetsam::NotRoot => FpP::NotRoot,
            Jetsam::Failed(e) => FpP::Failed(*e),
            Jetsam::Read { procs, zone } => {
                m.host.zone = zone.map(|z| z.size);
                let page = bold_sys::page_size()
                    .and_then(|p| u64::try_from(p).ok())
                    .filter(|p| *p > 0)
                    .unwrap_or(16_384);
                FpP::Read(fp_top(procs, page, N_FP_P, |pid| {
                    names.procs.get(&pid).map(|s| (*s).to_string())
                }))
            }
        };
    }

    /// What `status.json` says of the blocks.
    pub fn note(&self) -> Value {
        json::obj(vec![
            ("layout", json::b(self.ok)),
            ("dev", json::s(self.dev_state)),
            (
                "fp_p",
                json::s(match self.acc.mem.fp_p {
                    FpP::NotRoot => "needs root",
                    FpP::Failed(_) => "snapshot failed",
                    FpP::Read(_) => "ok",
                }),
            ),
        ])
    }

    /// Close the row in progress: its lines, one per file, and start the next. Empty when it holds no window.
    pub fn take_rows(&mut self) -> Vec<(RowFile, String)> {
        if self.acc.windows == 0 {
            // A row of no window has no level either: the memory of passes with no window is not a row.
            self.acc = Acc::new();
            return Vec::new();
        }
        let a = std::mem::replace(&mut self.acc, Acc::new());
        self.energy = Some(energy_row(&a));
        let head = |block: &str, body: Value| -> String {
            json::to_string(&json::obj(vec![
                ("v", json::n(1)),
                ("ts", json::n(a.ts_ms as f64)),
                ("dt_ms", json::n(a.dt_ms as f64)),
                ("windows", json::n(a.windows)),
                ("mode", json::s(if self.root { "root" } else { "user" })),
                (block, body),
            ]))
        };
        vec![
            (store::IO, head("io", io_value(&a))),
            (store::LW, head("lw", lw_value(&a))),
            (store::EN, head("en", en_value(&a))),
            (store::MEM, head("mem", mem_value(&a))),
            (store::CHURN, head("churn", churn_value(&a))),
        ]
    }

    /// Every app's energy in the row the last `take_rows` closed: what the power-hog rule reads.
    pub fn take_energy(&mut self) -> Option<EnergyRow> {
        self.energy.take()
    }
}

/// The full per-coalition CPU, GPU and ANE energy of a row, millijoules, with each app's busiest processes.
fn energy_row(a: &Acc) -> EnergyRow {
    const MJ: u64 = 1_000_000;
    let mut apps: BTreeMap<&str, Energy> = BTreeMap::new();
    for (n, v) in a.m.get(M_EN).map_or(&NO_NAMES, |b| &b.co) {
        apps.entry(n).or_default().cpu_mj += v / MJ;
    }
    for (n, v) in a.named_of(EN_GPU) {
        apps.entry(n).or_default().gpu_mj += v / MJ;
    }
    for (n, v) in a.named_of(EN_ANE) {
        apps.entry(n).or_default().ane_mj += v / MJ;
    }
    let mut procs: BTreeMap<&str, Vec<(String, u64)>> = BTreeMap::new();
    for ((co, p), v) in &a.en_procs {
        procs.entry(co).or_default().push((p.clone(), v / MJ));
    }
    EnergyRow {
        ts_ms: a.ts_ms,
        dt_ms: a.dt_ms,
        apps: apps
            .into_iter()
            .map(|(name, energy)| {
                let mut top = procs.remove(name).unwrap_or_default();
                top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                top.truncate(MAX_PROCS);
                AppRow {
                    name: name.to_string(),
                    energy,
                    procs: top,
                }
            })
            .collect(),
    }
}

// ── the row text ─────────────────────────────────────────────────────────────────────────────────

fn num(x: u64) -> Value {
    json::n(x as f64)
}

/// Add `key` and `key_other` to `fields`: the `n` largest names and the rest, the values divided by `div` (rounded).
fn push_named(
    fields: &mut Vec<(&'static str, Value)>,
    keys: (&'static str, &'static str),
    m: &BTreeMap<String, u64>,
    n: usize,
    div: u64,
) {
    let (top, rest) = top_in(m, n, |x| x.saturating_add(div / 2) / div);
    fields.push((keys.0, pairs(&top)));
    fields.push((keys.1, other(rest)));
}

fn io_value(a: &Acc) -> Value {
    let w = a.m.get(M_IO).cloned().unwrap_or_default();
    // The identity needs a host total in every window of the row; one missing makes the totals null.
    let whole = a.dev_windows > 0 && a.dev_windows == a.windows;
    let whole_r = a.dev_r_windows > 0 && a.dev_r_windows == a.windows;
    let mut f: Vec<(&'static str, Value)> = vec![
        (
            "dev_w",
            if whole {
                num(w.host.unwrap_or(0))
            } else {
                Value::Null
            },
        ),
        ("dev_r", if whole_r { num(a.dev_r) } else { Value::Null }),
        ("dev_windows", json::n(a.dev_windows)),
        ("dev_at_ms", a.dev_at_ms.map_or(Value::Null, num)),
        ("dev_from_ms", a.dev_from_ms.map_or(Value::Null, num)),
    ];
    push_named(&mut f, ("w_by", "w_by_other"), &w.by, N_W_BY, 1);
    push_named(&mut f, ("w_co", "w_co_other"), &w.co, N_W_CO, 1);
    push_named(&mut f, ("w_ex", "w_ex_other"), &w.ex, N_W_EX, 1);
    f.extend([
        ("w_kern", json::n(w.kern as f64)),
        ("w_over", num(w.over)),
        ("w_held", num(w.held)),
        ("w_held_in", num(w.held_in)),
        ("w_sum", num(a.sum(IO_W))),
        ("r_sum", num(a.sum(IO_R))),
    ]);
    push_named(&mut f, ("r_co", "r_co_other"), a.named_of(IO_R), N_R_CO, 1);
    json::obj(f)
}

fn lw_value(a: &Acc) -> Value {
    let l = a.m.get(M_LW).cloned().unwrap_or_default();
    let mut f: Vec<(&'static str, Value)> = vec![(
        "sum",
        json::obj(vec![
            ("imm", num(a.sum(LW_IMM))),
            ("def", num(a.sum(LW_DEF))),
            ("inv", num(a.sum(LW_INV))),
            ("meta", num(a.sum(LW_META))),
            ("ext", num(a.sum(LW_EXT))),
        ]),
    )];
    push_named(&mut f, ("by", "by_other"), &l.by, N_LW, 1);
    push_named(&mut f, ("co", "co_other"), &l.co, N_LW, 1);
    push_named(&mut f, ("ex", "ex_other"), &l.ex, N_LW_EX, 1);
    json::obj(f)
}

fn en_value(a: &Acc) -> Value {
    let e = a.m.get(M_EN).cloned().unwrap_or_default();
    const MJ: u64 = 1_000_000;
    let mut f: Vec<(&'static str, Value)> = vec![(
        "sum",
        json::obj(vec![
            ("cpu_mj", num(a.sum(EN_CPU) / MJ)),
            ("gpu_mj", num(a.sum(EN_GPU) / MJ)),
            ("ane_mj", num(a.sum(EN_ANE) / MJ)),
            ("gpu_ms", num(a.sum(GPU_NS) / MJ)),
        ]),
    )];
    push_named(&mut f, ("cpu_by", "cpu_by_other"), &e.by, N_EN_CPU, MJ);
    push_named(&mut f, ("cpu_co", "cpu_co_other"), &e.co, N_EN_CPU, MJ);
    push_named(&mut f, ("cpu_ex", "cpu_ex_other"), &e.ex, N_EN_EX, MJ);
    push_named(
        &mut f,
        ("gpu_co", "gpu_co_other"),
        a.named_of(EN_GPU),
        N_EN_GPU,
        MJ,
    );
    push_named(
        &mut f,
        ("ane_co", "ane_co_other"),
        a.named_of(EN_ANE),
        N_EN_ANE,
        MJ,
    );
    push_named(
        &mut f,
        ("gpu_ms_co", "gpu_ms_co_other"),
        a.named_of(GPU_NS),
        N_EN_GPU,
        MJ,
    );
    json::obj(f)
}

fn churn_value(a: &Acc) -> Value {
    let mut f: Vec<(&'static str, Value)> = Vec::new();
    push_named(&mut f, ("born", "born_other"), a.named_of(BORN), N_BORN, 1);
    push_named(&mut f, ("iwk", "iwk_other"), a.named_of(IWK), N_IWK, 1);
    f.extend([
        ("born_sum", num(a.sum(BORN))),
        ("iwk_sum", num(a.sum(IWK))),
        ("idle_wk_sum", num(a.sum(IDLE_WK))),
    ]);
    json::obj(f)
}

fn mem_value(a: &Acc) -> Value {
    let m = &a.mem;
    let last_sum = m.last.values().fold(0u64, |a, v| a.saturating_add(*v));
    let mut f: Vec<(&'static str, Value)> = vec![
        ("passes", json::n(m.passes)),
        ("host", m.host.to_value()),
        ("fp_sum_last_mb", num(mb(last_sum))),
    ];
    push_named(
        &mut f,
        ("fp_co_max", "fp_co_max_other"),
        &m.max,
        N_FP_CO,
        MB,
    );
    push_named(
        &mut f,
        ("fp_co_last", "fp_co_last_other"),
        &m.last,
        N_FP_CO,
        MB,
    );
    match &m.fp_p {
        FpP::Read(v) => f.push((
            "fp_p",
            json::arr(
                v.iter()
                    .map(|(n, fp, cm, io)| {
                        json::arr(vec![json::s(n), num(mb(*fp)), num(mb(*cm)), num(mb(*io))])
                    })
                    .collect(),
            ),
        )),
        FpP::NotRoot => {
            f.push(("fp_p", Value::Null));
            f.push((
                "fp_p_why",
                json::s("needs root: the jetsam snapshot is refused to a normal user"),
            ));
        }
        FpP::Failed(e) => {
            f.push(("fp_p", Value::Null));
            f.push((
                "fp_p_why",
                json::s(&format!("the jetsam snapshot failed (errno {e})")),
            ));
        }
    }
    push_named(
        &mut f,
        ("swapin_co", "swapin_other"),
        a.named_of(SWAPIN),
        N_SWAPIN,
        1,
    );
    json::obj(f)
}

#[cfg(test)]
mod tests;
