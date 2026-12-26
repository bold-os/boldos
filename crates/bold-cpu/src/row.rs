//! The 5-minute row (`cpu.jsonl`): the windows of a row added up, the longest tails folded into an "other" so a row has a
//! bounded size, the row identity, and how rows close against the busy time (`Accounted`). Pure.
//!
//! ```text
//! Σ by + by_other + Σ ex + ex_other + kern_ms + held_ms − held_in_ms = busy_ms     (up to rounding)
//! ```
//!
//! `over` is inside `by`. `held_ms` is the remainder held at the row's end, `held_in_ms` the one held at its start (the
//! previous row's `held_ms`, or 0 after a restart). Each term is rounded to a millisecond on its own, so the two sides differ
//! by at most half a millisecond per term (`Row::identity_slack_ms`); the sum in ticks, before rounding, is exact
//! (`RowAcc::identity_gap`).

use crate::books::Book;
use crate::ledger::{Clock, Window};
use bold_proto::json::{self, Value};
use std::collections::BTreeMap;

/// The most names kept in `by`, `co` and `ex`.
pub const TOP_BY: usize = 32;
pub const TOP_CO: usize = 32;
pub const TOP_EX: usize = 16;

/// Ticks to milliseconds, rounded to nearest.
pub fn ms_of(ticks: u64, hz: u64) -> u64 {
    let hz = u128::from(hz.max(1));
    u64::try_from((u128::from(ticks) * 1000 + hz / 2) / hz).unwrap_or(u64::MAX)
}

fn signed_ms(ticks: i64, hz: u64) -> i64 {
    let m = i64::try_from(ms_of(ticks.unsigned_abs(), hz)).unwrap_or(i64::MAX);
    if ticks < 0 {
        -m
    } else {
        m
    }
}

/// Ticks to microseconds, rounded down.
pub fn ticks_us(ticks: u64, hz: u64) -> u64 {
    u64::try_from(u128::from(ticks) * 1_000_000 / u128::from(hz.max(1))).unwrap_or(u64::MAX)
}

/// The `n` largest entries (largest first, ties by name), and the rest folded into (how many names, their sum). Entries of
/// 0 ticks are dropped. In ticks, so that `Σ top + other` is exactly the total.
fn split_top(m: &BTreeMap<String, u64>, n: usize) -> (Vec<(String, u64)>, (u64, u64)) {
    let mut v: Vec<(&String, u64)> = m
        .iter()
        .filter(|(_, t)| **t > 0)
        .map(|(k, t)| (k, *t))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let rest = v.split_off(n.min(v.len()));
    let other = (
        rest.len() as u64,
        rest.iter().fold(0u64, |a, (_, t)| a.saturating_add(*t)),
    );
    (v.into_iter().map(|(k, t)| (k.clone(), t)).collect(), other)
}

/// `split_top` in the unit of a row (`unit` converts a value). A name that rounds to 0 is not worth a slot: it joins the
/// other.
pub fn top_in(
    m: &BTreeMap<String, u64>,
    n: usize,
    unit: impl Fn(u64) -> u64,
) -> (Vec<(String, u64)>, (u64, u64)) {
    let (top, (mut names, rest)) = split_top(m, n);
    let mut top: Vec<(String, u64)> = top.into_iter().map(|(k, v)| (k, unit(v))).collect();
    while top.last().is_some_and(|(_, v)| *v == 0) {
        top.pop();
        names += 1;
    }
    (top, (names, unit(rest)))
}

/// The daemon's own cost in a row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    /// The daemon's own CPU in the row, microseconds (its own `usage`).
    pub self_us: u64,
    /// The longest sweep and the longest process pass in the row, wall microseconds.
    pub sweep_us_max: u64,
    pub pass_us_max: u64,
}

/// What a row says besides CPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub co_new: u64,
    pub co_gone: u64,
    pub ids_issued: u64,
    /// The most processes at one pass of the row whose rusage could not be read (a gauge: it does not add up).
    pub unread: u64,
    pub shrink: u64,
}

/// What the ledger saw of the Mac's trouble while a row was open (docs/parts/cpu.md, "Storms"). Each field is None when
/// the row has no reading of it: a row written before 2026-12-19, or a run that never took one. A reader treats None as
/// unknown, never as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Storm {
    /// The most a sweep or a pass started after its due time in the row, ms.
    pub lag_ms_max: Option<u64>,
    /// The highest one-minute load average read at a pass of the row, in hundredths (the row says 12.34 as `12.34`).
    pub load1_max_c: Option<u64>,
    /// The highest `kern.memorystatus_vm_pressure_level` read at a pass of the row: 1 normal, 2 warn, 4 critical, 0 when
    /// it could not be read.
    pub pressure_max: Option<u32>,
    /// The highest thermal pressure level read at a pass of the row (libnotify's `thermalpressurelevel`, the lifeboat's
    /// reader): 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping. None when it could not be read (the notify service
    /// refused, or a row from before 2026-12-19).
    pub thermal_max: Option<u32>,
}

impl Storm {
    /// The load average in hundredths, from a reading (a negative or NaN reading is 0).
    pub fn centi(load1: f64) -> u64 {
        if load1.is_finite() && load1 > 0.0 {
            (load1 * 100.0).round() as u64
        } else {
            0
        }
    }

    /// The largest of each field of two (None only when both are None).
    pub fn max(self, o: Storm) -> Storm {
        fn hi<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        }
        Storm {
            lag_ms_max: hi(self.lag_ms_max, o.lag_ms_max),
            load1_max_c: hi(self.load1_max_c, o.load1_max_c),
            pressure_max: hi(self.pressure_max, o.pressure_max),
            thermal_max: hi(self.thermal_max, o.thermal_max),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Storm::default()
    }

    /// The fields that are known, as JSON members in a fixed order (`lag_ms_max`, `load1_max`, `pressure_max`, `thermal_max`).
    pub fn members(&self) -> Vec<(&'static str, Value)> {
        let mut v = Vec::new();
        if let Some(x) = self.lag_ms_max {
            v.push(("lag_ms_max", num(x)));
        }
        if let Some(x) = self.load1_max_c {
            v.push(("load1_max", json::n(x as f64 / 100.0)));
        }
        if let Some(x) = self.pressure_max {
            v.push(("pressure_max", json::n(x)));
        }
        if let Some(x) = self.thermal_max {
            v.push(("thermal_max", json::n(x)));
        }
        v
    }

    /// The fields from a parsed row or status object; a missing or negative one is None.
    pub fn from_value(v: &Value) -> Storm {
        let u = |k: &str| v.num_of(k).filter(|x| *x >= 0.0);
        Storm {
            lag_ms_max: u("lag_ms_max").map(|x| x as u64),
            load1_max_c: u("load1_max").map(|x| (x * 100.0).round() as u64),
            pressure_max: u("pressure_max").map(|x| x as u32),
            thermal_max: u("thermal_max").map(|x| x as u32),
        }
    }
}

/// What the daemon knows that the windows do not.
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub ncpu: u32,
    pub root: bool,
    pub clock: Clock,
    pub cost: Cost,
    pub storm: Storm,
}

/// Windows being added into a row.
#[derive(Clone, Debug)]
pub struct RowAcc {
    hz: u64,
    pub windows: u32,
    ts_ms: u64,
    dt_ms: u64,
    book: Book,
    seen: Seen,
}

impl RowAcc {
    pub fn new(hz: u64) -> RowAcc {
        RowAcc {
            hz,
            windows: 0,
            ts_ms: 0,
            dt_ms: 0,
            book: Book::default(),
            seen: Seen::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.windows == 0
    }

    /// The windows must come in order with no restart between them (the daemon closes the row at a restart), as
    /// `Book::add` needs.
    pub fn add(&mut self, w: &Window) {
        self.book.add(&w.book, self.windows == 0);
        self.windows += 1;
        self.ts_ms = w.ts_ms;
        self.dt_ms = self.dt_ms.saturating_add(w.dt_ms);
        self.seen.co_new += u64::from(w.co_new);
        self.seen.co_gone += u64::from(w.co_gone);
        self.seen.ids_issued += w.ids_issued;
        self.seen.shrink += u64::from(w.shrink);
        self.seen.unread = self.seen.unread.max(u64::from(w.unread));
    }

    /// `Book::identity_gap` of the row so far, in ticks.
    pub fn identity_gap(&self) -> i128 {
        self.book.identity_gap()
    }

    pub fn finish(&self, meta: Meta) -> Row {
        let hz = self.hz;
        let conv = |m: &BTreeMap<String, u64>, n: usize| top_in(m, n, |t| ms_of(t, hz));
        let (by, by_other) = conv(&self.book.by, TOP_BY);
        let (co, co_other) = conv(&self.book.co, TOP_CO);
        let (ex, ex_other) = conv(&self.book.ex, TOP_EX);
        Row {
            ts_ms: self.ts_ms,
            dt_ms: self.dt_ms,
            ncpu: meta.ncpu,
            root: meta.root,
            clock: meta.clock,
            busy_ms: ms_of(self.book.host.unwrap_or(0), hz),
            by,
            by_other,
            co,
            co_other,
            ex,
            ex_other,
            kern_ms: signed_ms(self.book.kern, hz),
            over_ms: ms_of(self.book.over, hz),
            held_ms: ms_of(self.book.held, hz),
            held_in_ms: ms_of(self.book.held_in, hz),
            seen: self.seen,
            cost: meta.cost,
            storm: meta.storm,
        }
    }
}

/// One row of `cpu.jsonl`, in milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub ts_ms: u64,
    pub dt_ms: u64,
    pub ncpu: u32,
    pub root: bool,
    pub clock: Clock,
    pub busy_ms: u64,
    pub by: Vec<(String, u64)>,
    pub by_other: (u64, u64),
    pub co: Vec<(String, u64)>,
    pub co_other: (u64, u64),
    pub ex: Vec<(String, u64)>,
    pub ex_other: (u64, u64),
    pub kern_ms: i64,
    pub over_ms: u64,
    pub held_ms: u64,
    pub held_in_ms: u64,
    pub seen: Seen,
    pub cost: Cost,
    pub storm: Storm,
}

/// `[[name, value], ...]`.
pub(crate) fn pairs(v: &[(String, u64)]) -> Value {
    json::arr(
        v.iter()
            .map(|(k, ms)| json::arr(vec![json::s(k), json::n(*ms as f64)]))
            .collect(),
    )
}
/// `[how many names, their sum]`.
pub(crate) fn other(o: (u64, u64)) -> Value {
    json::arr(vec![json::n(o.0 as f64), json::n(o.1 as f64)])
}
fn num(x: u64) -> Value {
    json::n(x as f64)
}

impl Row {
    /// The sum of every term of the identity, in ms, less `busy_ms`: zero up to rounding.
    pub fn identity_gap_ms(&self) -> i64 {
        let sum = |v: &[(String, u64)], o: (u64, u64)| {
            v.iter().map(|(_, ms)| *ms as i64).sum::<i64>() + o.1 as i64
        };
        sum(&self.by, self.by_other)
            + sum(&self.ex, self.ex_other)
            + self.kern_ms
            + self.held_ms as i64
            - self.held_in_ms as i64
            - self.busy_ms as i64
    }

    /// How far `identity_gap_ms` may be from zero: half a millisecond for each of its terms, rounded up.
    pub fn identity_slack_ms(&self) -> i64 {
        let terms = self.by.len() + self.ex.len() + 6;
        i64::try_from(terms / 2 + 1).unwrap_or(i64::MAX)
    }

    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("v", json::n(1)),
            ("ts", num(self.ts_ms)),
            ("dt_ms", num(self.dt_ms)),
            ("ncpu", json::n(self.ncpu)),
            ("mode", json::s(if self.root { "root" } else { "user" })),
            ("clock", json::s(self.clock.name())),
            ("busy_ms", num(self.busy_ms)),
            ("by", pairs(&self.by)),
            ("by_other", other(self.by_other)),
            ("co", pairs(&self.co)),
            ("co_other", other(self.co_other)),
            ("ex", pairs(&self.ex)),
            ("ex_other", other(self.ex_other)),
            ("kern_ms", json::n(self.kern_ms as f64)),
            ("over_ms", num(self.over_ms)),
            ("held_ms", num(self.held_ms)),
            ("held_in_ms", num(self.held_in_ms)),
            (
                "seen",
                json::obj(vec![
                    ("co_new", num(self.seen.co_new)),
                    ("co_gone", num(self.seen.co_gone)),
                    ("ids_issued", num(self.seen.ids_issued)),
                    ("unread", num(self.seen.unread)),
                    ("shrink", num(self.seen.shrink)),
                ]),
            ),
            (
                "cost",
                json::obj(vec![
                    ("self_us", num(self.cost.self_us)),
                    ("sweep_us_max", num(self.cost.sweep_us_max)),
                    ("pass_us_max", num(self.cost.pass_us_max)),
                ]),
            ),
        ];
        fields.extend(self.storm.members());
        json::obj(fields)
    }

    /// One line of `cpu.jsonl`.
    pub fn to_json(&self) -> String {
        json::to_string(&self.to_value())
    }

    /// A row from a parsed line. None when it is not a version 1 row.
    pub fn from_value(v: &Value) -> Option<Row> {
        let u = |k: &str| v.num_of(k).filter(|x| *x >= 0.0).map(|x| x as u64);
        let list = |k: &str| -> Option<Vec<(String, u64)>> {
            v.get(k)?
                .as_arr()?
                .iter()
                .map(|e| {
                    let a = e.as_arr()?;
                    Some((
                        a.first()?.as_str()?.to_string(),
                        a.get(1)?.as_f64().filter(|x| *x >= 0.0)? as u64,
                    ))
                })
                .collect()
        };
        let oth = |k: &str| -> Option<(u64, u64)> {
            let a = v.get(k)?.as_arr()?;
            Some((a.first()?.as_f64()? as u64, a.get(1)?.as_f64()? as u64))
        };
        let sub = |o: &str, k: &str| {
            v.get(o)
                .and_then(|x| x.num_of(k))
                .filter(|x| *x >= 0.0)
                .map_or(0, |x| x as u64)
        };
        (u("v")? == 1).then_some(())?;
        Some(Row {
            ts_ms: u("ts")?,
            dt_ms: u("dt_ms")?,
            ncpu: u32::try_from(u("ncpu")?).ok()?,
            root: v.str_of("mode")? == "root",
            clock: Clock::parse(&v.str_of("clock")?)?,
            busy_ms: u("busy_ms")?,
            by: list("by")?,
            by_other: oth("by_other")?,
            co: list("co")?,
            co_other: oth("co_other")?,
            ex: list("ex")?,
            ex_other: oth("ex_other")?,
            kern_ms: v.num_of("kern_ms")? as i64,
            over_ms: u("over_ms")?,
            held_ms: u("held_ms")?,
            held_in_ms: u("held_in_ms")?,
            seen: Seen {
                co_new: sub("seen", "co_new"),
                co_gone: sub("seen", "co_gone"),
                ids_issued: sub("seen", "ids_issued"),
                unread: sub("seen", "unread"),
                shrink: sub("seen", "shrink"),
            },
            cost: Cost {
                self_us: sub("cost", "self_us"),
                sweep_us_max: sub("cost", "sweep_us_max"),
                pass_us_max: sub("cost", "pass_us_max"),
            },
            storm: Storm::from_value(v),
        })
    }

    /// A row from one line of `cpu.jsonl`, or None (a torn last line, another version).
    pub fn from_line(line: &str) -> Option<Row> {
        Row::from_value(&json::parse(line).ok()?)
    }
}

/// How a span of rows closed against the host's busy time, in milliseconds. By the row identity the three parts add up to
/// `busy_ms` (up to rounding); `over_ms` is inside `process_ms`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Accounted {
    pub busy_ms: i64,
    /// CPU charged to processes (`by` and what the top-N folded into `by_other`).
    pub process_ms: i64,
    /// CPU of exited tasks, or of processes that could not be read: `ex` and its other, and the remainder held at the end of
    /// the row less the one held at its start.
    pub exited_ms: i64,
    /// Busy time that no live coalition holds.
    pub kernel_ms: i64,
    /// Process charges beyond their coalition (inside `process_ms`).
    pub over_ms: i64,
    /// The most processes at one pass whose rusage could not be read.
    pub unread: u64,
    /// The span the rows cover, in milliseconds.
    pub dt_ms: i64,
    pub rows: usize,
}

/// Add up the rows.
pub fn accounted<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Accounted {
    let mut a = Accounted::default();
    for r in rows {
        let by: u64 = r.by.iter().map(|(_, ms)| *ms).sum::<u64>() + r.by_other.1;
        let ex: u64 = r.ex.iter().map(|(_, ms)| *ms).sum::<u64>() + r.ex_other.1;
        a.add(&Accounted {
            busy_ms: r.busy_ms as i64,
            process_ms: by as i64,
            exited_ms: ex as i64 + r.held_ms as i64 - r.held_in_ms as i64,
            kernel_ms: r.kern_ms,
            over_ms: r.over_ms as i64,
            unread: r.seen.unread,
            dt_ms: r.dt_ms as i64,
            rows: 1,
        });
    }
    a
}

/// A part as a percent of busy time (0 when the Mac was not busy).
pub fn pct(part_ms: i64, busy_ms: i64) -> f64 {
    if busy_ms > 0 {
        part_ms as f64 * 100.0 / busy_ms as f64
    } else {
        0.0
    }
}

impl Accounted {
    /// Add another span. `unread` is a gauge: the larger one stays.
    pub fn add(&mut self, o: &Accounted) {
        self.busy_ms += o.busy_ms;
        self.process_ms += o.process_ms;
        self.exited_ms += o.exited_ms;
        self.kernel_ms += o.kernel_ms;
        self.over_ms += o.over_ms;
        self.unread = self.unread.max(o.unread);
        self.dt_ms += o.dt_ms;
        self.rows += o.rows;
    }

    /// Average busy cores over the span.
    pub fn cores(&self) -> f64 {
        if self.dt_ms > 0 {
            self.busy_ms as f64 / self.dt_ms as f64
        } else {
            0.0
        }
    }

    /// `process 71.3 %, exited 22.5 %, kernel 6.0 % (over 0.4 %, inside process)`: the closure line.
    pub fn line(&self) -> String {
        format!(
            "process {:.1} %, exited {:.1} %, kernel {:.1} %, over {:.1} % (inside process), unread {}",
            pct(self.process_ms, self.busy_ms),
            pct(self.exited_ms, self.busy_ms),
            pct(self.kernel_ms, self.busy_ms),
            pct(self.over_ms, self.busy_ms),
            self.unread
        )
    }
}

impl Accounted {
    /// The closure as JSON, for `sample --json` and `report --json`.
    pub fn to_value(&self) -> Value {
        let n = |x: i64| json::n(x as f64);
        json::obj(vec![
            ("busy_ms", n(self.busy_ms)),
            ("process_ms", n(self.process_ms)),
            ("exited_ms", n(self.exited_ms)),
            ("kernel_ms", n(self.kernel_ms)),
            ("over_ms", n(self.over_ms)),
            (
                "process_pct",
                json::n(round1(pct(self.process_ms, self.busy_ms))),
            ),
            (
                "exited_pct",
                json::n(round1(pct(self.exited_ms, self.busy_ms))),
            ),
            (
                "kernel_pct",
                json::n(round1(pct(self.kernel_ms, self.busy_ms))),
            ),
            ("over_pct", json::n(round1(pct(self.over_ms, self.busy_ms)))),
            ("unread", json::n(self.unread as f64)),
        ])
    }
}

pub fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests;
