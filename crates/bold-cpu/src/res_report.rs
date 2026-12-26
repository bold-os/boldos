//! What the resource files say, as JSON: the top consumers of each block over a span, the share of the host's disk total that
//! the `io` rows account for, and the host's page books. Pure over the parsed rows (`store::read_json_rows`); `boldos cpu
//! --resource` and the MCP read tool show it, `bold-cpu` itself prints nothing of it.
//!
//! The rows are the 5-minute rows of `io.jsonl`, `lw.jsonl`, `en.jsonl`, `mem.jsonl` and `churn.jsonl`; there is no daily rollup
//! for them, so a span in days is that many times 24 hours of rows.

use crate::hog::Energy;
use crate::row::round1;
use crate::store::{self, RowFile};
use bold_proto::json::{self, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The resources the `--resource` argument names, besides `all`.
pub const RESOURCES: [&str; 6] = ["cpu", "io", "lw", "en", "mem", "churn"];

/// How the rows of a span combine.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Add the rows (a counter's growth).
    Sum,
    /// The largest value any row had (a level).
    Max,
    /// The newest row's list only (a level now).
    Last,
}

struct Spec {
    title: &'static str,
    unit: &'static str,
    key: &'static str,
    other: Option<&'static str>,
    mode: Mode,
}

const fn spec(
    title: &'static str,
    unit: &'static str,
    key: &'static str,
    other: Option<&'static str>,
    mode: Mode,
) -> Spec {
    Spec {
        title,
        unit,
        key,
        other,
        mode,
    }
}

/// The rows file of a resource, and the object in each row that holds its numbers.
fn files(resource: &str) -> Option<(RowFile, &'static str)> {
    Some(match resource {
        "io" => (store::IO, "io"),
        "lw" => (store::LW, "lw"),
        "en" => (store::EN, "en"),
        "mem" => (store::MEM, "mem"),
        "churn" => (store::CHURN, "churn"),
        _ => return None,
    })
}

fn specs(resource: &str) -> Vec<Spec> {
    use Mode::{Last, Max, Sum};
    match resource {
        "io" => vec![
            spec(
                "writes by process",
                "bytes",
                "w_by",
                Some("w_by_other"),
                Sum,
            ),
            spec(
                "writes by coalition",
                "bytes",
                "w_co",
                Some("w_co_other"),
                Sum,
            ),
            spec(
                "writes of exited tasks",
                "bytes",
                "w_ex",
                Some("w_ex_other"),
                Sum,
            ),
            spec(
                "reads by coalition",
                "bytes",
                "r_co",
                Some("r_co_other"),
                Sum,
            ),
        ],
        "lw" => vec![
            spec(
                "logical writes by process",
                "bytes",
                "by",
                Some("by_other"),
                Sum,
            ),
            spec(
                "logical writes by coalition",
                "bytes",
                "co",
                Some("co_other"),
                Sum,
            ),
        ],
        "en" => vec![
            spec(
                "CPU energy by process",
                "mJ",
                "cpu_by",
                Some("cpu_by_other"),
                Sum,
            ),
            spec(
                "CPU energy by coalition",
                "mJ",
                "cpu_co",
                Some("cpu_co_other"),
                Sum,
            ),
            spec(
                "GPU energy by coalition",
                "mJ",
                "gpu_co",
                Some("gpu_co_other"),
                Sum,
            ),
            spec(
                "ANE energy by coalition",
                "mJ",
                "ane_co",
                Some("ane_co_other"),
                Sum,
            ),
            spec(
                "GPU time by coalition",
                "ms",
                "gpu_ms_co",
                Some("gpu_ms_co_other"),
                Sum,
            ),
        ],
        "mem" => vec![
            spec(
                "footprint by coalition, largest at any pass",
                "MB",
                "fp_co_max",
                Some("fp_co_max_other"),
                Max,
            ),
            spec(
                "footprint by coalition at the last pass",
                "MB",
                "fp_co_last",
                Some("fp_co_last_other"),
                Last,
            ),
            spec(
                "footprint by process (root only), largest",
                "MB",
                "fp_p",
                None,
                Max,
            ),
            spec(
                "swapped in by coalition",
                "bytes",
                "swapin_co",
                Some("swapin_other"),
                Sum,
            ),
        ],
        "churn" => vec![
            spec(
                "task births by coalition",
                "tasks",
                "born",
                Some("born_other"),
                Sum,
            ),
            spec(
                "interrupt wakeups by coalition",
                "wakeups",
                "iwk",
                Some("iwk_other"),
                Sum,
            ),
        ],
        _ => Vec::new(),
    }
}

/// The `[[name, v, ...], ...]` list under `key` of a block: (name, v).
fn list(block: &Value, key: &str) -> Vec<(String, u64)> {
    block
        .get(key)
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let a = e.as_arr()?;
            Some((
                a.first()?.as_str()?.to_string(),
                a.get(1)?.as_f64().filter(|x| *x >= 0.0)? as u64,
            ))
        })
        .collect()
}

/// `[how many names, their sum]` under `key`.
fn other_of(block: &Value, key: &str) -> (u64, u64) {
    block
        .get(key)
        .and_then(Value::as_arr)
        .and_then(|a| Some((a.first()?.as_f64()? as u64, a.get(1)?.as_f64()? as u64)))
        .unwrap_or((0, 0))
}

fn n(x: u64) -> Value {
    json::n(x as f64)
}

/// A number of a block, or 0.
fn num(block: &Value, key: &str) -> u64 {
    block
        .num_of(key)
        .filter(|x| *x >= 0.0)
        .map_or(0, |x| x as u64)
}

fn section(s: &Spec, blocks: &[&Value], top: usize) -> Value {
    let mut per: BTreeMap<String, u64> = BTreeMap::new();
    let mut other = (0u64, 0u64);
    let sel: Vec<&Value> = match s.mode {
        Mode::Last => blocks.last().copied().into_iter().collect(),
        _ => blocks.to_vec(),
    };
    for b in &sel {
        for (name, v) in list(b, s.key) {
            let e = per.entry(name).or_insert(0);
            *e = if s.mode == Mode::Max {
                (*e).max(v)
            } else {
                e.saturating_add(v)
            };
        }
        if let Some(k) = s.other {
            let o = other_of(b, k);
            other.0 = other.0.max(o.0);
            other.1 = if s.mode == Mode::Max {
                other.1.max(o.1)
            } else {
                other.1.saturating_add(o.1)
            };
        }
    }
    let total: u64 = per.values().fold(other.1, |a, v| a.saturating_add(*v));
    let mut v: Vec<(String, u64)> = per.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let rest: u64 = v
        .iter()
        .skip(top)
        .fold(0u64, |a, (_, x)| a.saturating_add(*x));
    let rest_names = v.len().saturating_sub(top) as u64;
    v.truncate(top);
    let share = |x: u64| {
        if total > 0 {
            round1(x as f64 * 100.0 / total as f64)
        } else {
            0.0
        }
    };
    json::obj(vec![
        ("title", json::s(s.title)),
        ("unit", json::s(s.unit)),
        ("total", n(total)),
        (
            "items",
            json::arr(
                v.iter()
                    .map(|(name, x)| {
                        json::obj(vec![
                            ("name", json::s(name)),
                            ("value", n(*x)),
                            ("share_pct", json::n(share(*x))),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "other",
            json::obj(vec![
                ("names", n(other.0 + rest_names)),
                ("value", n(other.1.saturating_add(rest))),
            ]),
        ),
    ])
}

/// How the rows' `io` blocks close against the host's disk total, over the rows that have one.
fn io_lines(blocks: &[(u64, &Value)]) -> Vec<String> {
    let with: Vec<&(u64, &Value)> = blocks
        .iter()
        .filter(|(_, b)| b.num_of("dev_w").is_some())
        .collect();
    let mut out = Vec::new();
    if with.is_empty() {
        out.push(
            "writes: no host disk total (the guard's disks-status.json was not there, was stale, or lacks a read counter): attribution only, no closure"
                .to_string(),
        );
    } else {
        let (mut dev, mut by, mut ex, mut kern, mut skew) = (0u64, 0i64, 0i64, 0i64, 0i64);
        for (ts, b) in &with {
            dev += num(b, "dev_w");
            by += list(b, "w_by").iter().map(|x| x.1 as i64).sum::<i64>()
                + other_of(b, "w_by_other").1 as i64;
            ex += list(b, "w_ex").iter().map(|x| x.1 as i64).sum::<i64>()
                + other_of(b, "w_ex_other").1 as i64
                + num(b, "w_held") as i64
                - num(b, "w_held_in") as i64;
            kern += b.num_of("w_kern").unwrap_or(0.0) as i64;
            if let Some(at) = b.num_of("dev_at_ms") {
                skew = skew.max((*ts as f64 - at).abs() as i64);
            }
        }
        let p = |x: i64| {
            if dev > 0 {
                round1(x as f64 * 100.0 / dev as f64)
            } else {
                0.0
            }
        };
        out.push(format!(
            "writes: process {} %, exited {} %, kernel {} % of {} bytes the host's disks wrote, in {} of {} rows (the host total is up to {} s from the row's end)",
            p(by),
            p(ex),
            p(kern),
            dev,
            with.len(),
            blocks.len(),
            skew / 1000
        ));
    }
    let rd: Vec<&(u64, &Value)> = blocks
        .iter()
        .filter(|(_, b)| b.num_of("dev_r").is_some())
        .collect();
    if rd.is_empty() {
        out.push("reads: no host disk total".to_string());
    } else {
        let dev: u64 = rd.iter().map(|(_, b)| num(b, "dev_r")).sum();
        let co: u64 = rd.iter().map(|(_, b)| num(b, "r_sum")).sum();
        let p = if dev > 0 {
            round1(co as f64 * 100.0 / dev as f64)
        } else {
            0.0
        };
        out.push(format!(
            "reads: coalitions hold {p} % of {dev} bytes the host's disks read, in {} of {} rows",
            rd.len(),
            blocks.len()
        ));
    }
    out
}

fn sum_of(blocks: &[&Value], path: &[&str], key: &str) -> u64 {
    blocks
        .iter()
        .map(|b| {
            let mut v: Option<&Value> = Some(b);
            for p in path {
                v = v.and_then(|x| x.get(p));
            }
            v.map_or(0, |x| num(x, key))
        })
        .sum()
}

fn lines_of(resource: &str, blocks: &[(u64, &Value)], span_ms: u64) -> Vec<String> {
    let bs: Vec<&Value> = blocks.iter().map(|(_, b)| *b).collect();
    let secs = span_ms as f64 / 1000.0;
    match resource {
        "io" => io_lines(blocks),
        "lw" => vec![format!(
            "logical writes: immediate {}, deferred {}, invalidated {}, metadata {}, to external disks {} (bytes)",
            sum_of(&bs, &["sum"], "imm"),
            sum_of(&bs, &["sum"], "def"),
            sum_of(&bs, &["sum"], "inv"),
            sum_of(&bs, &["sum"], "meta"),
            sum_of(&bs, &["sum"], "ext")
        )],
        "en" => {
            let (cpu, gpu, ane) = (
                sum_of(&bs, &["sum"], "cpu_mj"),
                sum_of(&bs, &["sum"], "gpu_mj"),
                sum_of(&bs, &["sum"], "ane_mj"),
            );
            let w = |mj: u64| if secs > 0.0 { mj as f64 / 1000.0 / secs } else { 0.0 };
            vec![format!(
                "energy: CPU {:.1} J ({:.2} W), GPU {:.1} J ({:.2} W), ANE {:.1} J ({:.2} W) on average; GPU time {} ms",
                cpu as f64 / 1000.0,
                w(cpu),
                gpu as f64 / 1000.0,
                w(gpu),
                ane as f64 / 1000.0,
                w(ane),
                sum_of(&bs, &["sum"], "gpu_ms")
            )]
        }
        "churn" => {
            let (b, w, i) = (
                sum_of(&bs, &[], "born_sum"),
                sum_of(&bs, &[], "iwk_sum"),
                sum_of(&bs, &[], "idle_wk_sum"),
            );
            let r = |x: u64| if secs > 0.0 { x as f64 / secs } else { 0.0 };
            vec![format!(
                "churn: {b} task births ({:.1} a second), {w} interrupt wakeups ({:.0} a second), {i} idle wakeups",
                r(b),
                r(w)
            )]
        }
        "mem" => {
            let mut l = Vec::new();
            if let Some(last) = bs.last() {
                if let Some(h) = last.get("host") {
                    let f = |k: &str| h.num_of(k).map_or("?".to_string(), |x| format!("{x:.0}"));
                    l.push(format!(
                        "host books at the last row (MB): RAM {}, free {}, file cache {}, anonymous {}, compressor {} (holds {} uncompressed), rest {} (RAM less those four: wired, the kernel and the unnamed, by subtraction), swap used {}",
                        f("ram_mb"),
                        f("free_mb"),
                        f("file_mb"),
                        f("anon_mb"),
                        f("cmp_mb"),
                        f("cmp_logical_mb"),
                        f("rest_mb"),
                        f("swap_used_mb")
                    ));
                }
                l.push(format!(
                    "the footprints of all coalitions add to {} MB at the last row; that is a sum of footprints, not a host total (shared and compressed memory are counted differently)",
                    num(last, "fp_sum_last_mb")
                ));
                if let Some(why) = last.str_of("fp_p_why") {
                    l.push(format!("no process list: {why}"));
                }
            }
            l
        }
        _ => Vec::new(),
    }
}

fn notes_of(resource: &str) -> Vec<String> {
    match resource {
        "io" | "lw" | "en" => vec![
            "The supervisor's rows share one coalition. An exited child's bytes and energy cannot be charged to its row: they land in the coalition's exited tasks (only CPU has the reaped-child counters).".to_string(),
        ],
        _ => Vec::new(),
    }
}

/// The report of one resource (`io`, `lw`, `en`, `mem`, `churn`) over the rows that ended in the last `hours` hours before
/// `now_ms`. None when the file has no row in the span. `top`: the names each section lists.
pub fn report(dir: &Path, resource: &str, hours: u64, now_ms: u64, top: usize) -> Option<Value> {
    let (file, block) = files(resource)?;
    let from = now_ms.saturating_sub(hours.saturating_mul(3_600_000));
    let rows = store::read_json_rows(dir, file);
    let sel: Vec<(u64, &Value, &Value)> = rows
        .iter()
        .filter_map(|r| {
            let ts = r.num_of("ts")? as u64;
            (ts > from && ts <= now_ms).then_some(())?;
            Some((ts, r, r.get(block)?))
        })
        .collect();
    if sel.is_empty() {
        return None;
    }
    let span_ms: u64 = sel.iter().map(|(_, r, _)| num(r, "dt_ms")).sum();
    let blocks: Vec<(u64, &Value)> = sel.iter().map(|(ts, _, b)| (*ts, *b)).collect();
    let bs: Vec<&Value> = blocks.iter().map(|(_, b)| *b).collect();
    let sections: Vec<Value> = specs(resource)
        .iter()
        .map(|s| section(s, &bs, top))
        .collect();
    let mode = sel
        .last()
        .and_then(|(_, r, _)| r.str_of("mode"))
        .unwrap_or_default();
    Some(json::obj(vec![
        ("resource", json::s(resource)),
        ("file", json::s(file.name)),
        ("rows", n(sel.len() as u64)),
        ("span_ms", n(span_ms)),
        ("span_h", json::n(round1(span_ms as f64 / 3_600_000.0))),
        ("mode", json::s(&mode)),
        (
            "lines",
            json::arr(
                lines_of(resource, &blocks, span_ms)
                    .iter()
                    .map(|l| json::s(l))
                    .collect(),
            ),
        ),
        ("sections", json::arr(sections)),
        (
            "notes",
            json::arr(notes_of(resource).iter().map(|l| json::s(l)).collect()),
        ),
    ]))
}

/// Each app's (coalition's) CPU, GPU and ANE energy over rows of `en.jsonl` (`boldos energy apps`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Apps {
    pub rows: u64,
    /// The time the rows cover, ms. A span with no row is not in it.
    pub ms: u64,
    /// Largest first. A name a row's lists cut is not in it for that row.
    pub apps: Vec<(String, Energy)>,
    /// What the rows' totals hold beyond the listed names.
    pub other: Energy,
    pub total: Energy,
    /// Each row's (start ms, end ms, total mJ), oldest first: the whole-Mac comparison needs them.
    pub spans: Vec<(u64, u64, u64)>,
}

/// The apps of the rows that ended in the last `hours` hours before `now_ms`. None with no row in the span.
pub fn apps(dir: &Path, hours: u64, now_ms: u64) -> Option<Apps> {
    let (file, block) = files("en")?;
    let from = now_ms.saturating_sub(hours.saturating_mul(3_600_000));
    let mut out = Apps::default();
    let mut per: BTreeMap<String, Energy> = BTreeMap::new();
    for r in store::read_json_rows(dir, file) {
        let (Some(ts), Some(b)) = (r.num_of("ts").map(|t| t as u64), r.get(block)) else {
            continue;
        };
        if ts <= from || ts > now_ms {
            continue;
        }
        let dt = num(&r, "dt_ms");
        let sum = b.get("sum");
        let total = Energy {
            cpu_mj: sum.map_or(0, |v| num(v, "cpu_mj")),
            gpu_mj: sum.map_or(0, |v| num(v, "gpu_mj")),
            ane_mj: sum.map_or(0, |v| num(v, "ane_mj")),
        };
        let mut listed = Energy::default();
        for (key, part) in [("cpu_co", 0), ("gpu_co", 1), ("ane_co", 2)] {
            for (name, mj) in list(b, key) {
                let mut e = Energy::default();
                match part {
                    0 => e.cpu_mj = mj,
                    1 => e.gpu_mj = mj,
                    _ => e.ane_mj = mj,
                }
                listed.add(e);
                per.entry(name).or_default().add(e);
            }
        }
        out.other.add(Energy {
            cpu_mj: total.cpu_mj.saturating_sub(listed.cpu_mj),
            gpu_mj: total.gpu_mj.saturating_sub(listed.gpu_mj),
            ane_mj: total.ane_mj.saturating_sub(listed.ane_mj),
        });
        out.rows += 1;
        out.ms = out.ms.saturating_add(dt);
        out.spans.push((ts.saturating_sub(dt), ts, total.total()));
    }
    if out.rows == 0 {
        return None;
    }
    // The totals are what the lists and the rest add to, so that the shares add to 100 %.
    out.total = out.other;
    for e in per.values() {
        out.total.add(*e);
    }
    out.apps = per.into_iter().collect();
    out.apps
        .sort_by(|a, b| b.1.total().cmp(&a.1.total()).then_with(|| a.0.cmp(&b.0)));
    out.spans.sort_unstable();
    Some(out)
}

/// The sentence for a resource with no row in the span.
pub fn nothing_yet(resource: &str) -> String {
    match files(resource) {
        Some((file, _)) => format!(
            "no row in {} yet (the ledger writes it with the CPU row, every 5 minutes; a daemon from before 2026-12-19 does not write it)",
            file.name
        ),
        None => format!("{resource} is not a resource file"),
    }
}

#[cfg(test)]
mod tests;
