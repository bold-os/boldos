//! The daily rollup (`cpu-daily.jsonl`, one line per UTC day), built at the day change from that day's rows, so a restart
//! loses nothing: the day is read back from `cpu.jsonl`, not kept in memory.
//!
//! A line holds, per coalition name (the 64 with the most CPU that day): `sum_ms`, `active` (rows with at least 1 % of a
//! core, 3,000 ms in a 5-minute row) and `max_ms`; for the 24 largest also `codes`, one byte for each of the 288 five-minute
//! slots of the day, as hex. A code is 0 below 0.0005 cores, else `1 + floor(ln(cores / 0.0005) / ln(1.042))`, capped at 255:
//! steps of 4.2 % from 0.0005 up to about 17 cores. The median and the 90th percentile over any span come from the codes.
//! This is DDSketch's log-bucket idea, with no crate. `have` marks the slots that have a row, so a daemon that was down
//! is not counted as an idle Mac.

use crate::row::{accounted, Accounted, Row};
use crate::store;
use bold_proto::json::{self, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

pub const SLOT_MS: u64 = 300_000;
pub const SLOTS: usize = 288;
pub const DAY_MS: u64 = 86_400_000;
/// A day is rolled up this long after it ends, so the rows that close just after midnight are in it.
pub const GRACE_MS: u64 = 900_000;
/// The coalitions kept in a day, and how many of them keep their codes.
pub const KEEP: usize = 64;
pub const KEEP_CODES: usize = 24;
/// Cores below this are code 0; each code above is this much bigger than the one below.
const FLOOR: f64 = 0.0005;
const STEP: f64 = 1.042;
/// 1 % of a core: the least that counts a row as active, and the line between a consumer that is there and one that is not.
pub const ACTIVE_CORES: f64 = 0.01;

/// The code of a number of cores.
pub fn code_of(cores: f64) -> u8 {
    if cores.is_nan() || cores < FLOOR {
        return 0;
    }
    let c = 1.0 + ((cores / FLOOR).ln() / STEP.ln()).floor();
    c.clamp(1.0, 255.0) as u8
}

/// The cores a code stands for: the middle of its bucket (so a round trip is within half a step, 2.1 %).
pub fn cores_of(code: u8) -> f64 {
    if code == 0 {
        0.0
    } else {
        FLOOR * STEP.powf(f64::from(code) - 0.5)
    }
}

/// A row is a window of the report when it is at least half the nominal 5 minutes.
pub fn is_window(row: &Row) -> bool {
    row.dt_ms >= SLOT_MS / 2
}

/// The day number (days since 1970-01-01, UTC) and the slot of the middle of a row.
pub fn day_slot(row: &Row) -> (u64, usize) {
    let mid = row.ts_ms.saturating_sub(row.dt_ms / 2);
    (
        mid / DAY_MS,
        usize::try_from(mid % DAY_MS / SLOT_MS)
            .unwrap_or(0)
            .min(SLOTS - 1),
    )
}

/// `2026-12-18` for a day number.
pub fn day_name(day: u64) -> String {
    bold_proto::time::fmt_ts(i64::try_from(day.saturating_mul(DAY_MS)).unwrap_or(0))
        .chars()
        .take(10)
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// One coalition name in one day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoDay {
    pub name: String,
    pub sum_ms: u64,
    pub active: u32,
    pub max_ms: u64,
    /// One code for each of the 288 slots; only the largest 24 names of a day have them.
    pub codes: Option<Vec<u8>>,
}

/// One UTC day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Day {
    pub day: String,
    /// Its rows, their span and their busy time too.
    pub acct: Accounted,
    /// ΔC that no kept name holds: what the rows folded into `co_other` and the names past the 64 kept.
    pub co_other_ms: u64,
    /// The slots that have a row.
    pub have: Vec<bool>,
    pub co: Vec<CoDay>,
}

/// The rows whose middle falls on `day`, rolled up. None when there are none.
pub fn build_day(day: u64, rows: &[Row]) -> Option<Day> {
    let mine: Vec<&Row> = rows.iter().filter(|r| day_slot(r).0 == day).collect();
    if mine.is_empty() {
        return None;
    }
    let mut have = vec![false; SLOTS];
    // The names so far; every one holds its 288 codes until the day is cut to the largest 24.
    let mut per: BTreeMap<&str, CoDay> = BTreeMap::new();
    let mut co_other = 0u64;
    for r in &mine {
        let (_, slot) = day_slot(r);
        // A row cut short by a restart counts in the sums but is not a window: a rate over a few seconds is noise.
        let full = is_window(r);
        if let (true, Some(h)) = (full, have.get_mut(slot)) {
            *h = true;
        }
        co_other += r.co_other.1;
        for (name, ms) in &r.co {
            let e = per.entry(name.as_str()).or_insert_with(|| CoDay {
                name: name.clone(),
                sum_ms: 0,
                active: 0,
                max_ms: 0,
                codes: Some(vec![0u8; SLOTS]),
            });
            e.sum_ms += ms;
            if !full {
                continue;
            }
            e.active += u32::from(*ms as f64 >= ACTIVE_CORES * r.dt_ms as f64);
            e.max_ms = e.max_ms.max(*ms);
            let code = code_of(*ms as f64 / r.dt_ms.max(1) as f64);
            if let Some(c) = e.codes.as_mut().and_then(|c| c.get_mut(slot)) {
                *c = (*c).max(code);
            }
        }
    }
    let mut names: Vec<CoDay> = per.into_values().collect();
    names.sort_by(|a, b| b.sum_ms.cmp(&a.sum_ms).then_with(|| a.name.cmp(&b.name)));
    let dropped: u64 = names.iter().skip(KEEP).map(|c| c.sum_ms).sum();
    names.truncate(KEEP);
    for c in names.iter_mut().skip(KEEP_CODES) {
        c.codes = None;
    }
    let co = names;
    Some(Day {
        day: day_name(day),
        acct: accounted(mine),
        co_other_ms: co_other + dropped,
        have,
        co,
    })
}

fn bitmap(have: &[bool]) -> Vec<u8> {
    have.chunks(8)
        .map(|c| {
            c.iter()
                .enumerate()
                .fold(0u8, |a, (i, b)| a | (u8::from(*b) << i))
        })
        .collect()
}

fn unbitmap(b: &[u8]) -> Vec<bool> {
    (0..SLOTS)
        .map(|i| b.get(i / 8).is_some_and(|x| x >> (i % 8) & 1 == 1))
        .collect()
}

impl Day {
    pub fn to_json(&self) -> String {
        let n = |x: u64| json::n(x as f64);
        let a = &self.acct;
        let co = self
            .co
            .iter()
            .map(|c| {
                let mut kv = vec![
                    ("name", json::s(&c.name)),
                    ("sum_ms", n(c.sum_ms)),
                    ("active", json::n(c.active)),
                    ("max_ms", n(c.max_ms)),
                ];
                if let Some(codes) = &c.codes {
                    kv.push(("codes", json::s(&hex(codes))));
                }
                json::obj(kv)
            })
            .collect();
        json::to_string(&json::obj(vec![
            ("v", json::n(1)),
            ("day", json::s(&self.day)),
            ("rows", json::n(a.rows as f64)),
            ("span_ms", json::n(a.dt_ms as f64)),
            ("busy_ms", json::n(a.busy_ms as f64)),
            (
                "acct",
                json::obj(vec![
                    ("process_ms", json::n(a.process_ms as f64)),
                    ("exited_ms", json::n(a.exited_ms as f64)),
                    ("kernel_ms", json::n(a.kernel_ms as f64)),
                    ("over_ms", json::n(a.over_ms as f64)),
                    ("unread", n(a.unread)),
                ]),
            ),
            ("co_other_ms", n(self.co_other_ms)),
            ("have", json::s(&hex(&bitmap(&self.have)))),
            ("co", json::arr(co)),
        ]))
    }

    pub fn from_line(line: &str) -> Option<Day> {
        let v = json::parse(line).ok()?;
        let u = |o: &Value, k: &str| o.num_of(k).filter(|x| *x >= 0.0).map(|x| x as u64);
        (u(&v, "v")? == 1).then_some(())?;
        let acct = v.get("acct")?;
        let signed = |k: &str| acct.num_of(k).map(|x| x as i64);
        let co = v
            .get("co")?
            .as_arr()?
            .iter()
            .map(|c| {
                Some(CoDay {
                    name: c.str_of("name")?,
                    sum_ms: u(c, "sum_ms")?,
                    active: u32::try_from(u(c, "active")?).ok()?,
                    max_ms: u(c, "max_ms")?,
                    codes: match c.str_of("codes") {
                        Some(h) => Some(unhex(&h).filter(|b| b.len() == SLOTS)?),
                        None => None,
                    },
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Day {
            day: v.str_of("day")?,
            acct: Accounted {
                busy_ms: i64::try_from(u(&v, "busy_ms")?).ok()?,
                process_ms: signed("process_ms")?,
                exited_ms: signed("exited_ms")?,
                kernel_ms: signed("kernel_ms")?,
                over_ms: signed("over_ms")?,
                unread: u(acct, "unread")?,
                dt_ms: i64::try_from(u(&v, "span_ms")?).ok()?,
                rows: usize::try_from(u(&v, "rows")?).ok()?,
            },
            co_other_ms: u(&v, "co_other_ms")?,
            have: unbitmap(&unhex(&v.str_of("have")?)?),
            co,
        })
    }
}

/// The days in `cpu-daily.jsonl`, oldest first (a torn or foreign line is skipped).
pub fn read_days(dir: &Path) -> Vec<Day> {
    let mut d: Vec<Day> = store::read_lines(&store::path(dir, store::DAILY))
        .filter_map(|l| Day::from_line(&l))
        .collect();
    d.sort_by(|a, b| a.day.cmp(&b.day));
    d
}

/// How many days are complete at `now_ms` (days since 1970-01-01, UTC): day `d` is complete once `(d + 1) * DAY + GRACE` has
/// passed. It changes once a day, `GRACE_MS` after midnight, so it is the key that says whether a roll could find a new day:
/// a daemon that rolled at this key need not read the rows file again until the key moves.
pub fn complete_through(now_ms: u64) -> u64 {
    now_ms.saturating_sub(GRACE_MS) / DAY_MS
}

/// Roll up every day that has ended (and its grace has passed) and is not in `cpu-daily.jsonl` yet. Returns how many days
/// it wrote. Safe to run again: a day already there is not written twice.
pub fn roll_complete_days(dir: &Path, now_ms: u64) -> io::Result<usize> {
    let done: BTreeSet<String> = read_days(dir).into_iter().map(|d| d.day).collect();
    let ended = complete_through(now_ms);
    // Only the rows of the days to write are kept: all the rows of two full files are 60 MB, and the cap of this daemon is 64.
    let rows: Vec<Row> = store::lines(dir, store::CPU)
        .filter_map(|l| Row::from_line(&l))
        .filter(|r| {
            let d = day_slot(r).0;
            d < ended && !done.contains(&day_name(d))
        })
        .collect();
    let days: BTreeSet<u64> = rows.iter().map(|r| day_slot(r).0).collect();
    let mut wrote = 0;
    for d in days {
        if let Some(day) = build_day(d, &rows) {
            store::append_line(dir, store::DAILY, &day.to_json())?;
            wrote += 1;
        }
    }
    Ok(wrote)
}

#[cfg(test)]
mod tests;
