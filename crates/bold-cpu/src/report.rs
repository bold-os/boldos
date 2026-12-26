//! What the rows say, as text and as JSON: the accounted line, and (with `rollup`) the consumers and their classes. Pure.

use crate::rollup::{code_of, cores_of, is_window, Day, ACTIVE_CORES, SLOTS, SLOT_MS};
use crate::row::{accounted, pct, round1, Accounted, Row, Storm};
use bold_proto::json::{self, Value};
use std::collections::BTreeMap;

/// What a consumer's CPU looks like over a span. The thresholds are ours (no vendor publishes one): tune them by replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Perpetual,
    Bursty,
    Intermittent,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Perpetual => "perpetual",
            Class::Bursty => "bursty",
            Class::Intermittent => "intermittent",
        }
    }
}

/// The class from the share of windows in which it was active (0..1), its mean cores over the span, and its median
/// cores over the windows.
/// - perpetual: active in at least 90 % of the windows, and a median of at least 1 % of a core.
/// - bursty: a mean of at least 1 % of a core, and (active in under 20 % of the windows, or a mean at least 3 times the
///   median, or a median under 1 % of a core).
/// - intermittent: the rest.
pub fn classify(active: f64, mean: f64, p50: f64) -> Class {
    if active >= 0.9 && p50 >= ACTIVE_CORES {
        Class::Perpetual
    } else if mean >= ACTIVE_CORES && (active < 0.2 || mean >= 3.0 * p50 || p50 < ACTIVE_CORES) {
        Class::Bursty
    } else {
        Class::Intermittent
    }
}

/// One consumer (a coalition name) over a span.
#[derive(Clone, Debug, PartialEq)]
pub struct Consumer {
    pub name: String,
    pub sum_ms: u64,
    /// Average cores over the span.
    pub cores: f64,
    /// Share of the host's busy time, percent.
    pub share: f64,
    pub p50: f64,
    pub p90: f64,
    /// Percent of the windows in which it used at least 1 % of a core.
    pub active: f64,
    pub class: Class,
}

/// Counts of windows by code (index = code; code 0 holds the quiet and the absent windows).
struct Hist {
    n: Vec<u32>,
}

impl Hist {
    fn new() -> Hist {
        Hist { n: vec![0; 256] }
    }

    fn add(&mut self, code: u8) {
        if let Some(c) = self.n.get_mut(usize::from(code)) {
            *c = c.saturating_add(1);
        }
    }

    /// The cores at quantile `q` (0..1) of `windows` windows; the windows with no count are quiet (code 0).
    fn quantile(&self, q: f64, windows: u64) -> f64 {
        if windows == 0 {
            return 0.0;
        }
        let counted: u64 = self.n.iter().skip(1).map(|c| u64::from(*c)).sum();
        let mut rank = ((q * windows as f64).ceil() as u64).max(1);
        let quiet = windows.saturating_sub(counted);
        if rank <= quiet {
            return 0.0;
        }
        rank -= quiet;
        for (code, c) in self.n.iter().enumerate().skip(1) {
            if rank <= u64::from(*c) {
                return cores_of(u8::try_from(code).unwrap_or(255));
            }
            rank -= u64::from(*c);
        }
        0.0
    }
}

struct Acc {
    sum_ms: u64,
    active: u64,
    hist: Hist,
}

impl Acc {
    fn new() -> Acc {
        Acc {
            sum_ms: 0,
            active: 0,
            hist: Hist::new(),
        }
    }
}

/// The consumers of a span, largest first.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// "rows" (from `cpu.jsonl`) or "days" (from `cpu-daily.jsonl`).
    pub source: &'static str,
    pub span_ms: i64,
    pub windows: u64,
    pub acct: Accounted,
    pub consumers: Vec<Consumer>,
    /// The worst lag, load and memory pressure the rows of the span saw. Empty for a report from the daily rollup, which
    /// does not keep them, and for rows from before 2026-12-19.
    pub storm: Storm,
}

/// The thermal pressure level as a word (libnotify `thermalpressurelevel` on macOS: 0 to 4).
pub fn thermal_word(level: u32) -> &'static str {
    match level {
        0 => "nominal",
        1 => "moderate",
        2 => "heavy",
        3 => "trapping",
        4 => "sleeping",
        _ => "unknown",
    }
}

/// The memory pressure level as a word (`kern.memorystatus_vm_pressure_level`: 1, 2, 4; 0 unreadable).
pub fn pressure_word(level: u32) -> &'static str {
    match level {
        1 => "normal",
        2 => "warn",
        4 => "critical",
        _ => "unknown",
    }
}

impl Storm {
    /// `worst sweep lag 340 ms, load1 12.34, memory pressure critical`, only the parts that are known; None when none is.
    pub fn line(&self) -> Option<String> {
        let mut p = Vec::new();
        if let Some(ms) = self.lag_ms_max {
            p.push(format!("worst sweep lag {ms} ms"));
        }
        if let Some(c) = self.load1_max_c {
            p.push(format!("load1 max {:.2}", c as f64 / 100.0));
        }
        if let Some(l) = self.pressure_max {
            p.push(format!("memory pressure max {}", pressure_word(l)));
        }
        if let Some(t) = self.thermal_max {
            p.push(format!("thermal max {}", thermal_word(t)));
        }
        (!p.is_empty()).then(|| p.join(", "))
    }
}

fn finish(
    source: &'static str,
    windows: u64,
    acct: Accounted,
    per: BTreeMap<String, Acc>,
) -> Report {
    let span_ms = acct.dt_ms;
    let mut consumers: Vec<Consumer> = per
        .into_iter()
        .map(|(name, a)| {
            let cores = if span_ms > 0 {
                a.sum_ms as f64 / span_ms as f64
            } else {
                0.0
            };
            let active = if windows > 0 {
                a.active as f64 / windows as f64
            } else {
                0.0
            };
            let (p50, p90) = (a.hist.quantile(0.5, windows), a.hist.quantile(0.9, windows));
            Consumer {
                name,
                sum_ms: a.sum_ms,
                cores,
                share: pct(a.sum_ms as i64, acct.busy_ms),
                p50,
                p90,
                active: active * 100.0,
                class: classify(active, cores, p50),
            }
        })
        .collect();
    consumers.sort_by(|a, b| b.sum_ms.cmp(&a.sum_ms).then_with(|| a.name.cmp(&b.name)));
    Report {
        source,
        span_ms,
        windows,
        acct,
        consumers,
        storm: Storm::default(),
    }
}

/// The report over the rows that ended in the last `hours` hours before `now_ms`. A name that a window does not list
/// (below that window's top 32, or in its other) was quiet in it.
pub fn from_rows(rows: &[Row], now_ms: u64, hours: u64) -> Report {
    let from = now_ms.saturating_sub(hours.saturating_mul(3_600_000));
    let sel: Vec<&Row> = rows
        .iter()
        .filter(|r| r.ts_ms > from && r.ts_ms <= now_ms)
        .collect();
    let windows = sel.iter().filter(|r| is_window(r)).count() as u64;
    let mut per: BTreeMap<String, Acc> = BTreeMap::new();
    for r in &sel {
        let full = is_window(r);
        for (name, ms) in &r.co {
            let a = per.entry(name.clone()).or_insert_with(Acc::new);
            a.sum_ms += ms;
            if full {
                a.active += u64::from(*ms as f64 >= ACTIVE_CORES * r.dt_ms as f64);
                a.hist.add(code_of(*ms as f64 / r.dt_ms.max(1) as f64));
            }
        }
    }
    let mut rep = finish("rows", windows, accounted(sel.iter().copied()), per);
    rep.storm = sel.iter().fold(Storm::default(), |a, r| a.max(r.storm));
    rep
}

/// The report over the last `days` days of `cpu-daily.jsonl`. Only a name's top-24 days have codes: on the other days its
/// windows count as quiet for the median and the 90th percentile (it was below the 24th), but its sum still counts.
pub fn from_days(all: &[Day], days: usize) -> Report {
    let mut sorted: Vec<&Day> = all.iter().collect();
    sorted.sort_by(|a, b| a.day.cmp(&b.day));
    let sel: Vec<&Day> = sorted.into_iter().rev().take(days).collect();
    let windows: u64 = sel
        .iter()
        .map(|d| d.have.iter().filter(|h| **h).count() as u64)
        .sum();
    let mut per: BTreeMap<String, Acc> = BTreeMap::new();
    for d in &sel {
        for c in &d.co {
            let a = per.entry(c.name.clone()).or_insert_with(Acc::new);
            a.sum_ms += c.sum_ms;
            a.active += u64::from(c.active);
            if let Some(codes) = &c.codes {
                for (slot, code) in codes.iter().enumerate().take(SLOTS) {
                    if d.have.get(slot).copied().unwrap_or(false) {
                        a.hist.add(*code);
                    }
                }
            }
        }
    }
    let mut acct = Accounted::default();
    for d in &sel {
        acct.add(&d.acct);
    }
    finish("days", windows, acct, per)
}

impl Report {
    pub fn lines(&self, top: usize) -> Vec<String> {
        let a = &self.acct;
        let mut l = vec![
            format!(
                "{} windows over {:.1} h from {}: busy {} cpu-s = {:.2} cores on average",
                self.windows,
                self.span_ms as f64 / 3_600_000.0,
                self.source,
                secs(a.busy_ms),
                a.cores()
            ),
            format!("accounted: {}", a.line()),
        ];
        if let Some(s) = self.storm.line() {
            l.push(format!("storm: {s}"));
        }
        l.push(format!(
            "{:<12} {:>9} {:>7} {:>6} {:>6} {:>6} {:>7}  name",
            "class", "cpu-s", "cores", "share", "p50", "p90", "active"
        ));
        for c in self.consumers.iter().take(top) {
            l.push(format!(
                "{:<12} {:>9} {:>7.3} {:>5.1}% {:>6.3} {:>6.3} {:>6.0}%  {}",
                c.class.name(),
                secs(c.sum_ms as i64),
                c.cores,
                c.share,
                c.p50,
                c.p90,
                c.active,
                c.name
            ));
        }
        let more = self.consumers.len().saturating_sub(top);
        if more > 0 {
            l.push(format!("  and {more} more"));
        }
        l
    }

    pub fn to_json(&self, top: usize) -> Value {
        let consumers = self
            .consumers
            .iter()
            .take(top)
            .map(|c| {
                json::obj(vec![
                    ("name", json::s(&c.name)),
                    ("class", json::s(c.class.name())),
                    ("sum_ms", json::n(c.sum_ms as f64)),
                    ("cores", json::n((c.cores * 1000.0).round() / 1000.0)),
                    ("share_pct", json::n(round1(c.share))),
                    ("p50_cores", json::n((c.p50 * 1000.0).round() / 1000.0)),
                    ("p90_cores", json::n((c.p90 * 1000.0).round() / 1000.0)),
                    ("active_pct", json::n(c.active.round())),
                ])
            })
            .collect();
        let mut fields = vec![
            ("v", json::n(1)),
            ("source", json::s(self.source)),
            ("span_ms", json::n(self.span_ms as f64)),
            ("windows", json::n(self.windows as f64)),
            ("window_ms", json::n(SLOT_MS as f64)),
            ("accounted", self.acct.to_value()),
            ("consumers", json::arr(consumers)),
        ];
        if !self.storm.is_empty() {
            fields.push(("storm", json::obj(self.storm.members())));
        }
        json::obj(fields)
    }
}

/// Milliseconds as seconds with one decimal.
pub fn secs(ms: i64) -> String {
    format!("{:.1}", ms as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Clock;
    use crate::row::{Cost, Seen, Storm};

    fn row(busy: u64, by: u64, ex: u64, kern: i64, held: u64, held_in: u64) -> Row {
        Row {
            ts_ms: 1,
            dt_ms: 300_000,
            ncpu: 10,
            root: false,
            clock: Clock::Eqos,
            busy_ms: busy,
            by: vec![("a".into(), by / 2)],
            by_other: (1, by - by / 2),
            co: vec![],
            co_other: (0, 0),
            ex: vec![("e".into(), ex)],
            ex_other: (0, 0),
            kern_ms: kern,
            over_ms: 0,
            held_ms: held,
            held_in_ms: held_in,
            seen: Seen::default(),
            cost: Cost::default(),
            storm: Storm::default(),
        }
    }

    #[test]
    fn the_three_parts_add_up_to_busy_and_the_held_remainder_nets_out() {
        // busy 1000 = by 700 + ex 100 + kern 60 + held 150 - held_in 10.
        let first = Row {
            over_ms: 5,
            seen: Seen {
                unread: 3,
                ..Seen::default()
            },
            ..row(1000, 700, 100, 60, 150, 10)
        };
        let a = accounted(std::slice::from_ref(&first));
        assert_eq!(
            (a.busy_ms, a.process_ms, a.exited_ms, a.kernel_ms),
            (1000, 700, 240, 60)
        );
        assert_eq!(a.process_ms + a.exited_ms + a.kernel_ms, a.busy_ms);
        assert_eq!(
            a.line(),
            "process 70.0 %, exited 24.0 %, kernel 6.0 %, over 0.5 % (inside process), unread 3"
        );
        // Two rows add, and unread is the larger one, not the sum.
        let second = Row {
            seen: Seen {
                unread: 9,
                ..Seen::default()
            },
            ..row(2000, 1500, 200, 450, 0, 150)
        };
        let b = accounted(&[first, second]);
        assert_eq!(
            (
                b.busy_ms,
                b.process_ms,
                b.exited_ms,
                b.kernel_ms,
                b.unread,
                b.rows
            ),
            (3000, 2200, 240 + 50, 60 + 450, 9, 2)
        );
        assert_eq!(b.process_ms + b.exited_ms + b.kernel_ms, b.busy_ms);
        // Negative control: no rows, or an idle span, divides by nothing.
        assert_eq!(accounted(&[]), Accounted::default());
        assert_eq!(pct(5, 0), 0.0);
        assert_eq!(Accounted::default().cores(), 0.0);
    }

    fn corow(end_ms: u64, dt_ms: u64, co: &[(&str, u64)]) -> Row {
        let total: u64 = co.iter().map(|(_, ms)| ms).sum();
        Row {
            ts_ms: end_ms,
            co: co.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            ..row(total + 1000, total, 0, 1000, 0, 0)
        }
        .with_dt(dt_ms)
    }

    trait WithDt {
        fn with_dt(self, dt_ms: u64) -> Row;
    }

    impl WithDt for Row {
        fn with_dt(mut self, dt_ms: u64) -> Row {
            self.dt_ms = dt_ms;
            self
        }
    }

    #[test]
    fn a_report_names_the_worst_lag_load_and_pressure_of_its_rows_and_says_nothing_for_old_rows() {
        let at = |end_ms, storm| Row {
            storm,
            ..corow(end_ms, 300_000, &[("a", 100_000)])
        };
        let calm = Storm {
            lag_ms_max: Some(12),
            load1_max_c: Some(250),
            pressure_max: Some(1),
            thermal_max: None,
        };
        let bad = Storm {
            lag_ms_max: Some(41_000),
            load1_max_c: Some(3_875),
            pressure_max: Some(4),
            thermal_max: None,
        };
        let rows = [at(1_000_000, calm), at(1_300_000, bad), at(1_600_000, calm)];
        let rep = from_rows(&rows, 2_000_000, 1);
        assert_eq!(rep.storm, bad, "the largest of each, over the rows");
        let lines = rep.lines(5).join("\n");
        assert!(
            lines.contains(
                "storm: worst sweep lag 41000 ms, load1 max 38.75, memory pressure max critical"
            ),
            "{lines}"
        );
        let j = rep.to_json(5);
        assert_eq!(
            j.get("storm").and_then(|s| s.num_of("pressure_max")),
            Some(4.0)
        );
        assert_eq!(
            j.get("storm").and_then(|s| s.num_of("load1_max")),
            Some(38.75)
        );
        // Rows from before the fields say nothing (never "0 ms" or "normal"): no line and no key.
        let old = from_rows(&[at(1_000_000, Storm::default())], 2_000_000, 1);
        assert!(old.storm.is_empty() && old.storm.line().is_none());
        assert!(!old.lines(5).join("\n").contains("storm:"));
        assert!(old.to_json(5).get("storm").is_none());
        // One old row among new ones does not hide the new ones.
        let mixed = from_rows(
            &[at(1_000_000, Storm::default()), at(1_300_000, calm)],
            2_000_000,
            1,
        );
        assert_eq!(mixed.storm, calm);
    }

    #[test]
    fn each_class_rule_has_a_sibling_case_that_flips_it() {
        use Class::*;
        // (active share, mean cores, p50 cores)
        assert_eq!(classify(0.90, 0.10, 0.10), Perpetual);
        assert_eq!(
            classify(0.89, 0.10, 0.10),
            Intermittent,
            "active in 89 %: not perpetual, and not bursty"
        );
        assert_eq!(
            classify(0.90, 0.10, 0.0099),
            Bursty,
            "a median under 1 % of a core: not perpetual, and bursty"
        );
        assert_eq!(
            classify(0.90, 0.0099, 0.0099),
            Intermittent,
            "a mean under 1 % of a core: not bursty either"
        );
        // Bursty by each of its three conditions, with a sibling that stays intermittent.
        assert_eq!(
            classify(0.19, 0.05, 0.04),
            Bursty,
            "active in under 20 % of the windows"
        );
        assert_eq!(classify(0.20, 0.05, 0.04), Intermittent);
        assert_eq!(
            classify(0.50, 0.31, 0.10),
            Bursty,
            "mean over 3 times the median"
        );
        assert_eq!(classify(0.50, 0.29, 0.10), Intermittent);
        assert_eq!(
            classify(0.50, 0.05, 0.0099),
            Bursty,
            "a median under 1 % of a core"
        );
        assert_eq!(classify(0.50, 0.025, 0.01), Intermittent);
        // A mean under 1 % of a core is never bursty, however spiky.
        assert_eq!(classify(0.01, 0.0099, 0.0), Intermittent);
        assert_eq!(Class::Perpetual.name(), "perpetual");
    }

    #[test]
    fn a_span_of_rows_is_classified_from_the_windows_and_a_sibling_flips_it() {
        let t0 = 1_800_000_000_000u64;
        let n = 12u64;
        let mk = |mail_rows: u64| -> Vec<Row> {
            (0..n)
                .map(|i| {
                    let mut co = vec![("daemon", 30_000), ("tiny", 600)];
                    // "build": 120 s of CPU in two of the twelve rows.
                    if i == 3 || i == 8 {
                        co.push(("build", 120_000));
                    }
                    if i < mail_rows {
                        co.push(("mail", 6_000));
                    }
                    corow(t0 + (i + 1) * 300_000, 300_000, &co)
                })
                .collect()
        };
        let now = t0 + n * 300_000 + 1;
        let rep = from_rows(&mk(7), now, 1);
        assert_eq!(
            (rep.source, rep.windows, rep.span_ms),
            ("rows", 12, 3_600_000)
        );
        let get = |r: &Report, name: &str| {
            r.consumers
                .iter()
                .find(|c| c.name == name)
                .cloned()
                .unwrap()
        };
        let d = get(&rep, "daemon");
        assert_eq!(
            (d.class, d.sum_ms, d.active),
            (Class::Perpetual, 360_000, 100.0)
        );
        assert!(
            (d.cores - 0.1).abs() < 1e-9 && (d.p50 / 0.1 - 1.0).abs() < 0.042,
            "{d:?}"
        );
        let b = get(&rep, "build");
        assert_eq!(b.class, Class::Bursty);
        // Quiet in 10 of 12 windows: the median is 0; the 90th percentile is the 11th of 12 values, a 0.4-core window.
        assert_eq!(b.p50, 0.0);
        assert!((b.p90 / 0.4 - 1.0).abs() < 0.042, "{b:?}");
        assert!((b.active - 16.7).abs() < 0.1);
        let m = get(&rep, "mail");
        assert_eq!(
            m.class,
            Class::Intermittent,
            "active in 7 of 12 windows at 0.02 cores"
        );
        assert!((m.p50 / 0.02 - 1.0).abs() < 0.042 && m.p90 > 0.0, "{m:?}");
        assert_eq!(
            get(&rep, "tiny").class,
            Class::Intermittent,
            "0.002 cores: never active, below 1 %"
        );
        // The same rows, with mail in 11 of the 12: it is active in 92 % of the windows, so it flips to perpetual.
        assert_eq!(
            get(&from_rows(&mk(11), now, 1), "mail").class,
            Class::Perpetual
        );
        // Largest first.
        assert_eq!(
            rep.consumers.first().map(|c| c.name.as_str()),
            Some("daemon")
        );
        assert!(rep.consumers.windows(2).all(|w| w[0].sum_ms >= w[1].sum_ms));
        // The accounted line is over the same rows.
        assert_eq!(rep.acct.rows, 12);
        // Negative controls: a span that holds no row is empty, and the older rows are left out of a shorter span.
        assert!(from_rows(&mk(7), now + 10 * 3_600_000, 1)
            .consumers
            .is_empty());
        assert_eq!(from_rows(&mk(7), now, 1).windows, 12);
        assert_eq!(
            from_rows(&mk(7), t0 + 6 * 300_000 + 1, 1).windows,
            6,
            "the later rows have not happened yet"
        );
        // A row cut short counts in the sums and is not a window.
        let mut rows = mk(7);
        rows.push(corow(now - 1, 20_000, &[("daemon", 20_000)]));
        let cut = from_rows(&rows, now, 1);
        assert_eq!(cut.windows, 12);
        assert_eq!(get(&cut, "daemon").sum_ms, 380_000);
        let text = rep.lines(3).join("\n");
        assert!(
            text.contains("perpetual") && text.contains("daemon") && text.contains("and 1 more"),
            "{text}"
        );
        assert!(rep
            .to_json(2)
            .get("consumers")
            .and_then(|c| c.as_arr())
            .is_some_and(|c| c.len() == 2));
    }

    #[test]
    fn days_give_the_same_classes_as_the_rows_they_were_built_from() {
        use crate::rollup::{build_day, DAY_MS};
        let d0 = 1_797_552_000_000u64;
        // A day of 288 rows: "daemon" 0.1 cores all day, "build" 0.4 cores in 20 of the 288 rows (7 %).
        let rows = |day: u64| -> Vec<Row> {
            (0..288u64)
                .map(|i| {
                    let mut co = vec![("daemon", 30_000)];
                    if i % 14 == 3 {
                        co.push(("build", 120_000));
                    }
                    corow(d0 + day * DAY_MS + (i + 1) * 300_000, 300_000, &co)
                })
                .collect()
        };
        let days = vec![
            build_day(d0 / DAY_MS, &rows(0)).unwrap(),
            build_day(d0 / DAY_MS + 1, &rows(1)).unwrap(),
        ];
        let rep = from_days(&days, 2);
        assert_eq!(
            (rep.source, rep.windows, rep.span_ms),
            ("days", 576, 2 * 86_400_000)
        );
        let get = |name: &str| {
            rep.consumers
                .iter()
                .find(|c| c.name == name)
                .cloned()
                .unwrap()
        };
        let (d, b) = (get("daemon"), get("build"));
        assert_eq!((d.class, d.active), (Class::Perpetual, 100.0));
        assert!((d.p50 / 0.1 - 1.0).abs() < 0.042 && (d.p90 / 0.1 - 1.0).abs() < 0.042);
        assert_eq!(b.class, Class::Bursty);
        assert!(b.active < 8.0 && b.p50 == 0.0, "{b:?}");
        // One day is half the windows; the sums and the span halve with it.
        let one = from_days(&days, 1);
        assert_eq!((one.windows, one.span_ms), (288, 86_400_000));
        assert_eq!(
            one.consumers
                .iter()
                .find(|c| c.name == "daemon")
                .map(|c| c.sum_ms),
            Some(288 * 30_000)
        );
        // The accounted line adds the days up.
        assert_eq!(rep.acct.busy_ms, 2 * one.acct.busy_ms);
        // No day: nothing, and no division by zero.
        let none = from_days(&[], 30);
        assert!(
            none.consumers.is_empty() && none.windows == 0 && none.acct == Accounted::default()
        );
        assert!(none.lines(5).join("\n").contains("0 windows"));
    }

    #[test]
    fn a_quantile_walks_the_codes_and_the_quiet_windows_are_below_them() {
        let mut h = Hist::new();
        for c in [10u8, 10, 20, 30] {
            h.add(c);
        }
        // 4 windows with codes, 6 quiet: 10 windows. The median is in the quiet ones.
        assert_eq!(h.quantile(0.5, 10), 0.0);
        assert_eq!(h.quantile(0.6, 10), 0.0);
        assert_eq!(h.quantile(0.7, 10), cores_of(10));
        assert_eq!(h.quantile(0.9, 10), cores_of(20));
        assert_eq!(h.quantile(1.0, 10), cores_of(30));
        assert_eq!(h.quantile(0.5, 0), 0.0);
    }
}
