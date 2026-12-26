//! What is written about a hog: a sentence of plain facts, `hogs.json` (the open ones), one line of `hogs.jsonl`, and what
//! a reader may say about now. No advice: nobody is told to quit anything. Pure, like the rule.

use super::{Change, Energy, Episode, Sum, LINE_NEW_W, STALE_MS, WINDOW_SERVER};
use bold_proto::json::{self, Value};

// ── the words ─────────────────────────────────────────────────────────────────────────────────────

/// `2.4`, or `0.05` for a value under a tenth.
fn w_words(w: f64) -> String {
    if w < 0.1 {
        format!("{w:.2}")
    } else {
        format!("{w:.1}")
    }
}

/// `45 s`, `50 min`, `1 h`, `3 h 20 min`.
pub fn held_words(ms: u64) -> String {
    let s = (ms + 500) / 1000;
    if s < 120 {
        return format!("{s} s");
    }
    let min = (s + 30) / 60;
    match (min / 60, min % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// A name as it goes into a sentence that a shell script cuts out of `hogs.json`: no quote and no backslash.
pub(super) fn plain_name(name: &str) -> String {
    name.chars()
        .map(|c| if c == '"' || c == '\\' { '\'' } else { c })
        .collect()
}

/// The facts of one episode as a sentence. `verb`: "has used" while it is open, "used" once it closed.
pub fn sentence(e: &Episode, verb: &str) -> String {
    let w = e.sum.mean_w();
    let against = match e.usual_w {
        Some(u) if u > 0.0 => {
            let times = w / u;
            let times = if times >= 10.0 || (times - times.round()).abs() < 0.05 {
                format!("{times:.0}")
            } else {
                format!("{times:.1}")
            };
            format!(", {times} times its usual {} W", w_words(u))
        }
        // Under the new ledger's line: the ledger has a history and the app has drawn little in it.
        _ if e.line_w < LINE_NEW_W => format!(
            " (it has drawn too little here to have a usual, so the line is {} W)",
            w_words(e.line_w)
        ),
        _ => format!(
            " (it has no usual yet, so the line is {} W)",
            w_words(e.line_w)
        ),
    };
    // WindowServer draws for every app: its own name says nothing about the cause.
    let more = if e.app == WINDOW_SERVER {
        " Something on the screen keeps redrawing, and macOS does not say which app."
    } else {
        ""
    };
    format!(
        "{} {verb} {} W for {}{against}.{more}",
        plain_name(&e.app),
        w_words(w),
        held_words(e.sum.ms)
    )
}

/// The one line about every open hog, the biggest first; None when there is none.
pub fn note_of<'a>(open: impl Iterator<Item = &'a Episode>) -> Option<String> {
    let mut v: Vec<&Episode> = open.collect();
    v.sort_by(|a, b| {
        b.sum
            .mean_w()
            .total_cmp(&a.sum.mean_w())
            .then_with(|| a.app.cmp(&b.app))
    });
    let mut parts: Vec<String> = v.iter().take(2).map(|e| sentence(e, "has used")).collect();
    if v.len() > 2 {
        parts.push(format!(
            "And {} more (boldos energy apps names them).",
            v.len() - 2
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

// ── the files' text ───────────────────────────────────────────────────────────────────────────────

fn num(x: u64) -> Value {
    json::n(x as f64)
}

fn round3(x: f64) -> Value {
    json::n((x * 1000.0).round() / 1000.0)
}

/// Millijoules as watt-hours.
fn wh(mj: u64) -> Value {
    json::n((mj as f64 / 3_600_000.0 * 1e6).round() / 1e6)
}

fn procs_value(v: &[(String, u64)]) -> Value {
    json::arr(
        v.iter()
            .map(|(n, mj)| json::arr(vec![json::s(n), num(*mj)]))
            .collect(),
    )
}

fn sum_value(s: &Sum) -> Value {
    let procs: Vec<(String, u64)> = s.procs.iter().map(|(k, v)| (k.clone(), *v)).collect();
    json::obj(vec![
        ("cpu_mj", num(s.energy.cpu_mj)),
        ("gpu_mj", num(s.energy.gpu_mj)),
        ("ane_mj", num(s.energy.ane_mj)),
        ("ms", num(s.ms)),
        ("max_w", json::n(s.max_w)),
        ("procs", procs_value(&procs)),
    ])
}

fn sum_from(v: &Value) -> Option<Sum> {
    let u = |k: &str| v.num_of(k).filter(|x| *x >= 0.0).map(|x| x as u64);
    Some(Sum {
        energy: Energy {
            cpu_mj: u("cpu_mj")?,
            gpu_mj: u("gpu_mj")?,
            ane_mj: u("ane_mj")?,
        },
        ms: u("ms")?,
        max_w: v.num_of("max_w")?,
        procs: v
            .get("procs")?
            .as_arr()?
            .iter()
            .filter_map(|p| {
                let a = p.as_arr()?;
                Some((a.first()?.as_str()?.to_string(), a.get(1)?.as_f64()? as u64))
            })
            .collect(),
    })
}

/// The members every file says about an episode: what a later choice about it would need (the watts, the usual, the line,
/// the split, the processes, start and end). `verb`: as in `sentence`.
fn members(e: &Episode, verb: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("app", json::s(&e.app)),
        ("start", num(e.start_ms)),
        ("end", num(e.end_ms)),
        ("w_mean", round3(e.sum.mean_w())),
        ("w_max", round3(e.sum.max_w)),
        ("usual_w", e.usual_w.map_or(Value::Null, round3)),
        ("line_w", round3(e.line_w)),
        ("held_ms", num(e.sum.ms)),
        ("wh", wh(e.sum.energy.total())),
        ("cpu_wh", wh(e.sum.energy.cpu_mj)),
        ("gpu_wh", wh(e.sum.energy.gpu_mj)),
        ("ane_wh", wh(e.sum.energy.ane_mj)),
        ("procs", procs_value(&e.sum.top_procs())),
        ("text", json::s(&sentence(e, verb))),
    ]
}

/// `hogs.json`: the open hogs and the line about them. `note` comes before `open`: `modules/cpu/verify.sh` cuts it out.
pub fn status_text<'a>(
    ts_ms: u64,
    on: bool,
    open: impl Iterator<Item = &'a Episode> + Clone,
) -> String {
    let note = note_of(open.clone()).map_or(Value::Null, |w| json::s(&w));
    let list = open
        .map(|e| {
            let mut f = members(e, "has used");
            // What a restart needs to go on from here: the exact sums and the line unrounded.
            f.extend([
                ("sum", sum_value(&e.sum)),
                ("cold", sum_value(&e.cold)),
                ("cold_rows", json::n(e.cold_rows)),
                ("line_exact", json::n(e.line_w)),
                ("usual_exact", e.usual_w.map_or(Value::Null, json::n)),
            ]);
            json::obj(f)
        })
        .collect();
    json::to_string(&json::obj(vec![
        ("v", json::n(1)),
        ("ts", num(ts_ms)),
        ("on", json::b(on)),
        ("note", note),
        ("open", json::arr(list)),
    ]))
}

/// The open episodes of a `hogs.json`, for a restart. A damaged one is skipped.
pub fn open_from_text(text: &str) -> Vec<Episode> {
    let Ok(v) = json::parse(text.lines().next().unwrap_or("")) else {
        return Vec::new();
    };
    v.get("open")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let u = |k: &str| e.num_of(k).filter(|x| *x >= 0.0).map(|x| x as u64);
            Some(Episode {
                app: e.str_of("app")?,
                start_ms: u("start")?,
                end_ms: u("end")?,
                line_w: e.num_of("line_exact")?,
                usual_w: e.num_of("usual_exact"),
                sum: sum_from(e.get("sum")?)?,
                cold: sum_from(e.get("cold")?)?,
                cold_rows: u32::try_from(u("cold_rows")?).ok()?,
            })
        })
        .collect()
}

/// One line of `hogs.jsonl`: an episode that opened or closed, at the end of the row that did it.
pub fn log_line(ts_ms: u64, c: &Change) -> String {
    let (event, verb, e, reason) = match c {
        Change::Opened(e) => ("opened", "has used", e, None),
        Change::Closed(e, r) => ("closed", "used", e, Some(r.name())),
    };
    let mut f = vec![
        ("v", json::n(1)),
        ("ts", num(ts_ms)),
        ("event", json::s(event)),
    ];
    if let Some(r) = reason {
        f.push(("reason", json::s(r)));
    }
    f.extend(members(e, verb));
    json::to_string(&json::obj(f))
}

/// What a reader may say about now from the text of `hogs.json`.
#[derive(Clone, Debug, PartialEq)]
pub enum Now {
    /// No file (the ledger has not closed a row), or one that cannot be read.
    Absent,
    /// The owner set `energy.hogs off`.
    Off,
    /// The file is older than `STALE_MS`: the ledger is not running.
    Stale,
    Fresh {
        note: Option<String>,
        open: Vec<Value>,
    },
}

pub fn read_now(text: Option<&str>, now_ms: u64) -> Now {
    let Some(v) = text.and_then(|t| json::parse(t.lines().next().unwrap_or("")).ok()) else {
        return Now::Absent;
    };
    let Some(ts) = v.num_of("ts") else {
        return Now::Absent;
    };
    if v.get("on").and_then(Value::as_bool) == Some(false) {
        return Now::Off;
    }
    if now_ms.saturating_sub(ts as u64) > STALE_MS {
        return Now::Stale;
    }
    Now::Fresh {
        note: v.str_of("note"),
        open: v
            .get("open")
            .and_then(Value::as_arr)
            .cloned()
            .unwrap_or_default(),
    }
}
