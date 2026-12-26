//! `boldos cpu` (`docs/parts/cpu.md`): which process, coalition or the kernel used the CPU of this Mac.
//!
//! - `cpu [--hours N | --days N] [--top N] [--resource cpu|io|lw|en|mem|churn|all]` (a CLI-local verb, so `boldos mcp` has it as a read tool) reads the ledger's
//!   folder as the caller. A row of the root supervisor tree writes it (`modules/cpu`). It writes nothing.
//! - `cpu since-boot [--top N] [--json]` is a CLI-local command: it reads each live coalition's lifetime CPU once. It reads
//!   no folder. As a normal user it sees only that user's processes.
//!
//! `bold-cpu` is linked as a library (`bold_cpu::read`, `report`, `since_boot`): this CLI starts no child process.

use crate::dirs;
use bold_cpu::read::{self, Span};
use bold_cpu::report::secs;
use bold_cpu::row::Storm;
use bold_cpu::since_boot;
use bold_proto::envelope::Envelope;
use bold_proto::json::{self, arr, n, obj, s, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// How many consumers a report lists, unless `--top` says another number.
pub const DEFAULT_TOP: usize = 25;
/// A status file older than this is "the ledger is not running" (the daemon writes it every 30 s).
const FRESH_S: i64 = 90;

/// The ledger's folder: `BOLD_CPU_DIR`, else `/var/boldos-root/cpu` (the root tree's folder) when it exists, else under
/// the home (a development tree: `bold-cpu daemon --state` that folder).
pub fn state_dir() -> Result<PathBuf, String> {
    dirs::module("BOLD_CPU_DIR", Some(bold_proto::paths::ROOT_DATA), "cpu")
        .ok_or_else(|| "HOME is not set".to_string())
}

/// What `status.json` says, cut to what a person asks: `{mode, age_s, fresh, rows, unwritten, dropped}`. Null when the file
/// is absent or unreadable (the ledger has not started, or this is a Mac without it).
fn ledger(dir: &Path, now_ms: u64) -> Value {
    let Ok(text) = std::fs::read_to_string(dir.join(bold_cpu::store::STATUS)) else {
        return Value::Null;
    };
    let Ok(st) = json::parse(text.lines().next().unwrap_or("")) else {
        return Value::Null;
    };
    let age = st
        .num_of("ts")
        .map(|t| (now_ms as i64 - t as i64).div_euclid(1000));
    obj(vec![
        ("mode", st.str_of("mode").map_or(Value::Null, |m| s(&m))),
        ("age_s", age.map_or(Value::Null, |a| n(a as f64))),
        (
            "fresh",
            age.map_or(Value::Null, |a| json::b((0..=FRESH_S).contains(&a))),
        ),
        ("rows", st.num_of("rows").map_or(Value::Null, n)),
        ("unwritten", st.num_of("unwritten").map_or(Value::Null, n)),
        ("dropped", st.num_of("dropped").map_or(Value::Null, n)),
    ])
}

/// The answer of the `cpu` verb (CLI and MCP). `args`: `hours`, `days`, `top`.
pub fn read(args: &Value, now_ms: u64) -> Result<Envelope, String> {
    read_in(&state_dir()?, args, now_ms)
}

/// The CPU part of the answer: the report, or the sentence that says there is none yet.
fn cpu_data(dir: &Path, span: Span, top: usize, now_ms: u64, e: &mut Envelope) -> Value {
    match read::report(dir, span, now_ms) {
        Some(r) => r.to_json(top),
        None => {
            e.next = vec!["boldos verify cpu".to_string()];
            obj(vec![
                ("v", n(1)),
                ("windows", n(0)),
                ("consumers", arr(vec![])),
                ("nothing_yet", s(&read::nothing_yet(span))),
            ])
        }
    }
}

/// One of the five other resources (`io`, `lw`, `en`, `mem`, `churn`) over the span: the rows' report, or the sentence.
fn resource_data(dir: &Path, resource: &str, span: Span, top: usize, now_ms: u64) -> Value {
    let hours = match span {
        Span::Hours(h) => h,
        Span::Days(d) => d.saturating_mul(24),
    };
    let mut v =
        bold_cpu::res_report::report(dir, resource, hours, now_ms, top).unwrap_or_else(|| {
            obj(vec![(
                "nothing_yet",
                s(&bold_cpu::res_report::nothing_yet(resource)),
            )])
        });
    v.set("resource", s(resource));
    v
}

/// `read` over a given folder.
fn read_in(dir: &Path, args: &Value, now_ms: u64) -> Result<Envelope, String> {
    let get = |k: &str| {
        args.get(k)
            .and_then(Value::as_i64)
            .map(|x| u64::try_from(x).unwrap_or(0))
    };
    let span = Span::from_flags(get("hours"), get("days"))?;
    let top = get("top").map_or(DEFAULT_TOP, |t| usize::try_from(t).unwrap_or(usize::MAX));
    let resource = args
        .get("resource")
        .and_then(Value::as_str)
        .unwrap_or("cpu");
    let mut e = Envelope::new("cpu", true);
    let mut data = match resource {
        "cpu" => cpu_data(dir, span, top, now_ms, &mut e),
        "all" => {
            let mut cpu = cpu_data(dir, span, top, now_ms, &mut e);
            cpu.set("resource", s("cpu"));
            let mut parts = vec![cpu];
            for r in bold_cpu::res_report::RESOURCES.iter().skip(1) {
                parts.push(resource_data(dir, r, span, top, now_ms));
            }
            obj(vec![
                ("v", n(1)),
                ("resource", s("all")),
                ("parts", arr(parts)),
            ])
        }
        r if bold_cpu::res_report::RESOURCES.contains(&r) => {
            resource_data(dir, r, span, top, now_ms)
        }
        other => {
            return Err(format!(
                "resource: '{other}' is not cpu, io, lw, en, mem, churn or all"
            ))
        }
    };
    data.set("state", s(&dir.to_string_lossy()));
    data.set(
        "asked",
        match span {
            Span::Hours(h) => obj(vec![("hours", n(h as f64))]),
            Span::Days(d) => obj(vec![("days", n(d as f64))]),
        },
    );
    data.set("ledger", ledger(dir, now_ms));
    e.data = Some(data);
    Ok(e)
}

// ── the text view ─────────────────────────────────────────────────────────────────────────────────

fn pct(x: Option<f64>) -> String {
    x.map_or("?".to_string(), |p| format!("{p:.1} %"))
}

/// The text of one of the five other resources.
fn resource_view(d: &Value) -> String {
    let name = d.str_of("resource").unwrap_or_default();
    if let Some(m) = d.str_of("nothing_yet") {
        return format!("{name}  {m}\n");
    }
    let mut t = format!(
        "{name}: {:.0} rows over {:.1} h ({})\n",
        d.num_of("rows").unwrap_or(0.0),
        d.num_of("span_h").unwrap_or(0.0),
        d.str_of("file").unwrap_or_default()
    );
    for l in d.items("lines") {
        t.push_str(&format!("  {}\n", l.as_str().unwrap_or("?")));
    }
    for sec in d.items("sections") {
        let unit = sec.str_of("unit").unwrap_or_default();
        t.push_str(&format!(
            "\n{} ({unit}), total {:.0}\n",
            sec.str_of("title").unwrap_or_default(),
            sec.num_of("total").unwrap_or(0.0)
        ));
        let mut rows = vec![vec!["value".to_string(), "share".into(), "name".into()]];
        for i in sec.items("items") {
            rows.push(vec![
                format!("{:.0}", i.num_of("value").unwrap_or(0.0)),
                format!("{:.1}%", i.num_of("share_pct").unwrap_or(0.0)),
                i.str_of("name").unwrap_or_default(),
            ]);
        }
        if let Some(o) = sec.field("other") {
            if o.num_of("names").unwrap_or(0.0) > 0.0 {
                rows.push(vec![
                    format!("{:.0}", o.num_of("value").unwrap_or(0.0)),
                    String::new(),
                    format!("{:.0} other names", o.num_of("names").unwrap_or(0.0)),
                ]);
            }
        }
        t.push_str(&crate::table::table(&rows));
    }
    for note in d.items("notes") {
        t.push_str(&format!("note: {}\n", note.as_str().unwrap_or("?")));
    }
    t
}

/// The text view (`views::text`). A field it cannot read shows as `?`.
pub fn view(d: &Value) -> String {
    match d.str_of("resource").as_deref() {
        None | Some("cpu") => {
            let mut t = cpu_view(d);
            t.push_str(&ledger_view(d));
            t
        }
        Some("all") => {
            let mut t = String::new();
            for p in d.items("parts") {
                if !t.is_empty() {
                    t.push('\n');
                }
                t.push_str(&if p.str_of("resource").as_deref() == Some("cpu") {
                    cpu_view(p)
                } else {
                    resource_view(p)
                });
            }
            t.push_str(&ledger_view(d));
            t
        }
        Some(_) => {
            let mut t = resource_view(d);
            t.push_str(&ledger_view(d));
            t
        }
    }
}

fn cpu_view(d: &Value) -> String {
    let mut t = String::new();
    let windows = d.num_of("windows").unwrap_or(0.0);
    if let Some(m) = d.str_of("nothing_yet") {
        t.push_str(&format!("cpu  {m}\n"));
    } else {
        let acct = d.field("accounted");
        let a = |k: &str| acct.and_then(|v| v.num_of(k));
        let span_h = d.num_of("span_ms").unwrap_or(0.0) / 3_600_000.0;
        let busy_ms = a("busy_ms").unwrap_or(0.0);
        let cores = if span_h > 0.0 {
            busy_ms / (span_h * 3_600_000.0)
        } else {
            0.0
        };
        t.push_str(&format!(
            "{windows:.0} windows over {span_h:.1} h from {}: busy {} cpu-s = {cores:.2} cores on average\n",
            d.str_of("source").unwrap_or_default(),
            secs(busy_ms as i64)
        ));
        t.push_str(&format!(
            "accounted: process {}, exited {}, kernel {}, over {} (inside process), unread {:.0}\n",
            pct(a("process_pct")),
            pct(a("exited_pct")),
            pct(a("kernel_pct")),
            pct(a("over_pct")),
            a("unread").unwrap_or(0.0)
        ));
        if let Some(l) = d.field("storm").and_then(|v| Storm::from_value(v).line()) {
            t.push_str(&format!("storm: {l}\n"));
        }
        let mut rows = vec![vec![
            "class".to_string(),
            "cpu-s".into(),
            "cores".into(),
            "share".into(),
            "p50".into(),
            "p90".into(),
            "active".into(),
            "name".into(),
        ]];
        for c in d.items("consumers") {
            let f = |k: &str| c.num_of(k).unwrap_or(0.0);
            rows.push(vec![
                c.str_of("class").unwrap_or_default(),
                secs(f("sum_ms") as i64),
                format!("{:.3}", f("cores")),
                format!("{:.1}%", f("share_pct")),
                format!("{:.3}", f("p50_cores")),
                format!("{:.3}", f("p90_cores")),
                format!("{:.0}%", f("active_pct")),
                c.str_of("name").unwrap_or_default(),
            ]);
        }
        t.push_str(&crate::table::table(&rows));
    }
    t
}

/// The ledger's status line.
fn ledger_view(d: &Value) -> String {
    let mut t = String::new();
    match d.field("ledger") {
        Some(l) if l.field("mode").is_some() => {
            let fresh = l.field("fresh").and_then(Value::as_bool);
            t.push_str(&format!(
                "ledger: {}, {}, {:.0} row(s) closed since it started, {:.0} held, {:.0} dropped\n",
                match l.str_of("mode").as_deref() {
                    Some("root") => "as root, reads every process",
                    Some("user") => "as a user, reads only that user's processes",
                    _ => "mode unknown",
                },
                match (fresh, l.num_of("age_s")) {
                    (Some(true), Some(a)) => format!("wrote its status {a:.0} s ago"),
                    (Some(false), Some(a)) =>
                        format!("not running? its status is {a:.0} s old (the line is {FRESH_S} s)"),
                    _ => "status age unknown".to_string(),
                },
                l.num_of("rows").unwrap_or(0.0),
                l.num_of("unwritten").unwrap_or(0.0),
                l.num_of("dropped").unwrap_or(0.0),
            ));
        }
        _ => t.push_str(
            "ledger: no status here: the cpu module is not applied, or it has not started\n",
        ),
    }
    t
}

// ── `cpu since-boot` ──────────────────────────────────────────────────────────────────────────────

/// `boldos cpu since-boot [--top N] [--json]`.
pub fn since_boot_cmd(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut top = 10usize;
    let mut as_json = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => as_json = true,
            "--top" => match it.next().and_then(|v| v.parse::<usize>().ok()) {
                Some(v) if (1..=200).contains(&v) => top = v,
                _ => {
                    let _ = writeln!(
                        err,
                        "boldos: --top takes a number from 1 to 200\ntry: boldos --help"
                    );
                    return 64;
                }
            },
            other => {
                let _ = writeln!(
                    err,
                    "boldos: cpu since-boot: unknown argument '{other}'\ntry: boldos --help"
                );
                return 64;
            }
        }
    }
    match since_boot::run(3) {
        Ok(sb) => {
            if as_json {
                let _ = writeln!(out, "{}", json::to_string(&sb.to_json(top)));
            } else {
                for l in sb.lines(top) {
                    let _ = writeln!(out, "{l}");
                }
            }
            0
        }
        Err(e) => {
            let _ = writeln!(err, "boldos: cpu since-boot: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("boldos-cpu-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_status_is_cut_down_to_what_a_person_asks_and_its_age_is_the_line() {
        let d = tmp("status");
        let line = r#"{"v":1,"ts":1000000,"pid":1,"mode":"root","rows":3,"unwritten":2,"dropped":1,"last_window":{"busy_ms":1}}"#;
        std::fs::write(d.join("status.json"), format!("{line}\n")).unwrap();
        let at = |ms: u64| ledger(&d, ms);
        let l = at(1_000_000 + 30_000);
        assert_eq!(l.str_of("mode").as_deref(), Some("root"));
        assert_eq!(l.num_of("age_s"), Some(30.0));
        assert_eq!(l.field("fresh").and_then(Value::as_bool), Some(true));
        assert_eq!(
            (l.num_of("rows"), l.num_of("unwritten"), l.num_of("dropped")),
            (Some(3.0), Some(2.0), Some(1.0))
        );
        // 90 s is fresh and 91 s is not (the same line as modules/cpu/verify.sh).
        assert_eq!(
            at(1_000_000 + 90_000)
                .field("fresh")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            at(1_000_000 + 91_000)
                .field("fresh")
                .and_then(Value::as_bool),
            Some(false)
        );
        // A status from the future (the clock moved back) is not fresh: it is not a sign of life.
        assert_eq!(
            at(900_000).field("fresh").and_then(Value::as_bool),
            Some(false)
        );
        assert!(ledger(&tmp("none"), 1).field("mode").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
