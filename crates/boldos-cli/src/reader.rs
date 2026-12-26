//! `boldos events` and `boldos timeline` read the event files directly, as the caller, so they work
//! with the helper down (`docs/history/logging-design.md` principle 7 and section 7). The helper is never asked.
//!
//! Layout (section 4.1): `<root>/<stream>/<seq8>-<first ts>-<boot8>.jsonl`, one event per line.
//! `BOLD_EVENTS_DIR=<dir>` replaces the real roots with one directory (the tests use it).
//! Not read here yet: `--around` and `--changes` (they need the audit file and the boot ledger).

use bold_proto::json::{arr, b, n, obj, s, Value};
use bold_proto::{time, Cursor, Envelope, Event, EventsMeta, Sev};
use std::path::{Path, PathBuf};

/// The streams that have a writer. Helperd's lives under the root-owned tree, the supervisor's under `_boldsvc`.
/// The design's `finish` and `obs` streams have no writer yet (`docs/parts/logging.md`, "Designed, not built"); a
/// stream joins this list with its writer, so `missing` and `complete: false` mean a real gap, never a plan.
const STREAMS: [&str; 2] = ["helperd", "sup"];
/// The two event roots: helperd's `<state>/events`, and the supervisor's `<its --state>/events`
/// (boldos/src/daemon.rs; the pkg starts it with `--state` `SUP_STATE`). postinstall makes the same two from names.sh.
/// On the test Mac (2026-12-11) the reader looked only in `/var/boldos/events`, an empty directory the pkg made, so
/// `boldos events` showed no supervisor event (guard.shed, guard.pressure) at all.
const REAL_ROOTS: [&str; 2] = [bold_proto::paths::EVENTS, bold_proto::paths::SUP_EVENTS];
const LIMIT_DEFAULT: usize = 500;
/// Events that start a timeline anchor (section 7.1), besides any `error` or `fatal`.
const ANCHORS: [&str; 5] = [
    "os.panic",
    "os.jetsam",
    "disk.floor",
    "os.daemon.runaway",
    "user.mark",
];

pub fn roots() -> Vec<PathBuf> {
    match std::env::var_os("BOLD_EVENTS_DIR") {
        Some(d) if !d.is_empty() => vec![PathBuf::from(d)],
        _ => REAL_ROOTS.iter().map(PathBuf::from).collect(),
    }
}

struct Row {
    ev: Event,
    stream: &'static str,
    /// The segment number and the byte offset after this line: this event's cursor position.
    seg: u64,
    end: u64,
    /// The place in the merged order: the earliest `ts` from this line to the end of its stream. It never goes back
    /// inside a stream, so a stream stays in file order when the clock stepped back.
    at: String,
}

struct Loaded {
    rows: Vec<Row>,
    bad_lines: usize,
    streams: Vec<(String, String)>,
}

fn load(roots: &[PathBuf]) -> Loaded {
    let mut l = Loaded {
        rows: vec![],
        bad_lines: 0,
        streams: vec![],
    };
    for stream in STREAMS {
        let mut files: Vec<PathBuf> = vec![];
        let mut found = false;
        for dir in roots.iter().map(|r| r.join(stream)) {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                found = true;
                files.extend(
                    rd.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|x| x == "jsonl")),
                );
            }
        }
        files.sort();
        let start = l.rows.len();
        for f in &files {
            read_segment(f, stream, &mut l);
        }
        let mut later: Option<String> = None;
        for r in l.rows[start..].iter_mut().rev() {
            r.at = later.map_or(r.ev.ts.clone(), |t| t.min(r.ev.ts.clone()));
            later = Some(r.at.clone());
        }
        let state = if found { "ok" } else { "missing" };
        l.streams.push((stream.to_string(), state.to_string()));
    }
    // A stable sort: the rows of one stream are in file order already.
    l.rows
        .sort_by(|a, c| (&a.at, a.stream).cmp(&(&c.at, c.stream)));
    l
}

fn read_segment(file: &Path, stream: &'static str, l: &mut Loaded) {
    let seg = file
        .file_name()
        .and_then(|f| f.to_str())
        .and_then(|f| f.split('-').next())
        .and_then(|x| x.parse::<u64>().ok())
        .unwrap_or(0);
    let Ok(text) = std::fs::read_to_string(file) else {
        l.bad_lines += 1;
        return;
    };
    let mut end = 0u64;
    for line in text.split_inclusive('\n') {
        end += line.len() as u64;
        match Event::parse(line.trim_end()) {
            Ok(ev) => l.rows.push(Row {
                ev,
                stream,
                seg,
                end,
                at: String::new(),
            }),
            Err(_) if line.trim().is_empty() => {}
            Err(_) => l.bad_lines += 1,
        }
    }
}

/// The position after `rows` in every stream: where `from` was, moved on over each row. None when there is no
/// position at all.
fn cursor_of<'a>(from: Option<Cursor>, rows: impl IntoIterator<Item = &'a Row>) -> Option<String> {
    let mut streams = from.map_or(vec![], |c| c.streams);
    for r in rows {
        match streams.iter_mut().find(|(k, _, _)| k == r.stream) {
            Some(p) if (p.1, p.2) >= (r.seg, r.end) => {}
            Some(p) => (p.1, p.2) = (r.seg, r.end),
            None => streams.push((r.stream.to_string(), r.seg, r.end)),
        }
    }
    (!streams.is_empty()).then(|| Cursor { streams }.encode())
}

/// Boots in order of first event; the last is index 0, the one before it -1.
fn boot_order(rows: &[Row]) -> Vec<&str> {
    let mut boots: Vec<&str> = vec![];
    for r in rows {
        if !boots.contains(&r.ev.boot.as_str()) {
            boots.push(&r.ev.boot);
        }
    }
    boots
}

fn after(args: &Value) -> Result<Option<Cursor>, String> {
    args.str_of("after").map(|c| Cursor::decode(&c)).transpose()
}

/// The rows that pass the time, boot, severity, source, id, row, txn and cursor filters.
fn select<'a>(l: &'a Loaded, args: &Value, now: i64) -> Result<Vec<&'a Row>, String> {
    for unread in ["around", "changes"] {
        if args.get(unread).is_some() {
            return Err(format!("--{unread} is not read from the files yet"));
        }
    }
    let boots = boot_order(&l.rows);
    let boot = match args.get("boot").and_then(Value::as_i64) {
        Some(i) => {
            let at = boots.len() as i64 - 1 + i;
            let want = usize::try_from(at).ok().and_then(|at| boots.get(at));
            Some(*want.ok_or("--boot: no such boot in the event files")?)
        }
        None => None,
    };
    let since = args
        .get("since")
        .and_then(Value::as_i64)
        .map(|x| now - x * 1000);
    let min_sev = args
        .str_of("min_sev")
        .and_then(|x| Sev::parse(&x))
        .map(Sev::rank);
    let after = after(args)?;
    let id = args.str_of("id");
    let eq = |k: &str, have: Option<&str>| args.str_of(k).is_none_or(|w| have == Some(w.as_str()));
    Ok(l.rows
        .iter()
        .filter(|r| {
            let e = &r.ev;
            boot.is_none_or(|bt| e.boot == bt)
                && since.is_none_or(|t| time::parse(&e.ts).is_some_and(|at| at >= t))
                && min_sev.is_none_or(|m| e.sev.rank() >= m)
                && eq("src", Some(e.src.name()))
                && eq("row", e.row.as_deref())
                && eq("txn", e.txn.as_deref())
                && id.as_deref().is_none_or(|w| match w.strip_suffix('*') {
                    Some(prefix) => e.id.starts_with(prefix),
                    None => e.id == w,
                })
                && after.as_ref().is_none_or(|c| {
                    c.streams
                        .iter()
                        .find(|(k, _, _)| k == r.stream)
                        .is_none_or(|(_, seg, off)| (r.seg, r.end) > (*seg, *off))
                })
        })
        .collect())
}

fn events(l: &Loaded, args: &Value, now: i64) -> Result<Envelope, String> {
    let mut rows = select(l, args, now)?;
    let total = rows.len();
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .map_or(LIMIT_DEFAULT, |x| x as usize);
    let after = after(args)?;
    // The caller has read every stream up to the end of the page, also the events that a filter or the limit left out.
    let mut read = &l.rows[..];
    // A resume (`--after`) pages forward from the cursor; otherwise the newest events are kept.
    if total > limit {
        if after.is_some() {
            let next = rows[limit];
            rows.truncate(limit);
            read = read.split(|r| std::ptr::eq(r, next)).next().unwrap_or(read);
        } else {
            rows.drain(..total - limit);
        }
    }
    let printed: Vec<Value> = if args.is("summary") {
        summarize(&rows)
    } else {
        rows.iter().map(|r| r.ev.to_json()).collect()
    };
    let meta = EventsMeta {
        count: printed.len(),
        truncated: total > rows.len(),
        more: total - rows.len(),
        next_cursor: cursor_of(after, read),
        bad_lines: l.bad_lines,
        streams: l.streams.clone(),
    };
    let mut e = Envelope::new("events", true);
    e.data = Some(obj(vec![
        ("events", arr(printed)),
        ("meta", meta.to_json()),
    ]));
    Ok(e)
}

/// One row per id: the newest time, the first time, how many, the worst severity and an example.
fn summarize(rows: &[&Row]) -> Vec<Value> {
    let mut groups: Vec<(&str, Vec<&Row>)> = vec![];
    for r in rows {
        match groups.iter_mut().find(|(id, _)| *id == r.ev.id) {
            Some((_, g)) => g.push(r),
            None => groups.push((&r.ev.id, vec![r])),
        }
    }
    groups
        .iter()
        .map(|(id, g)| {
            let worst = g.iter().map(|r| r.ev.sev).max_by_key(|x| x.rank());
            obj(vec![
                ("ts", s(&g[g.len() - 1].ev.ts)),
                ("first", s(&g[0].ev.ts)),
                ("id", s(id)),
                ("sev", s(worst.map_or("info", Sev::name))),
                ("count", n(g.len() as f64)),
                ("msg", s(&g[0].ev.msg)),
            ])
        })
        .collect()
}

fn timeline(l: &Loaded, args: &Value, now: i64) -> Result<Envelope, String> {
    let rows = select(l, args, now)?;
    let order = boot_order(&l.rows);
    let boots: Vec<Value> = order
        .iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let mine: Vec<&&Row> = rows.iter().filter(|r| r.ev.boot == *id).collect();
            let (first, last) = (mine.first()?, mine.last()?);
            Some(obj(vec![
                ("boot", s(id)),
                ("idx", n(i as f64 - (order.len() as f64 - 1.0))),
                ("start", s(&first.ev.ts)),
                ("end", s(&last.ev.ts)),
                ("events", n(mine.len() as f64)),
            ]))
        })
        .collect();
    let mut coverage = vec![];
    for stream in STREAMS {
        let mine: Vec<&&Row> = rows.iter().filter(|r| r.stream == stream).collect();
        let (Some(first), Some(last)) = (mine.first(), mine.last()) else {
            continue;
        };
        // A jump in a stream's seq inside one boot is lost events, shown as a gap and never hidden.
        let gaps: Vec<Value> = mine
            .windows(2)
            .filter(|w| w[0].ev.boot == w[1].ev.boot && w[1].ev.seq != w[0].ev.seq + 1)
            .map(|w| {
                obj(vec![
                    ("from", s(&w[0].ev.ts)),
                    ("to", s(&w[1].ev.ts)),
                    ("kind", s("lost")),
                ])
            })
            .collect();
        coverage.push(obj(vec![
            ("source", s(stream)),
            ("from", s(&first.ev.ts)),
            ("to", s(&last.ev.ts)),
            ("gaps", arr(gaps)),
        ]));
    }
    let anchors: Vec<Value> = rows
        .iter()
        .filter(|r| ANCHORS.contains(&r.ev.id.as_str()) || r.ev.sev.rank() >= Sev::Error.rank())
        .map(|r| {
            obj(vec![
                ("cur", s(&cursor_of(None, [*r]).unwrap_or_default())),
                ("at", s(&r.ev.ts)),
                ("kind", s(&r.ev.id)),
                ("title", s(&r.ev.msg)),
            ])
        })
        .collect();
    let next = if anchors.is_empty() {
        vec![]
    } else {
        vec![s("boldos events --summary --json")]
    };
    let mut e = Envelope::new("timeline", true);
    e.data = Some(obj(vec![
        ("v", n(1.0)),
        ("boots", arr(boots)),
        ("coverage", arr(coverage)),
        ("anchors", arr(anchors)),
        ("next", arr(next)),
        ("bad_lines", n(l.bad_lines as f64)),
        ("complete", b(l.streams.iter().all(|(_, st)| st == "ok"))),
    ]));
    Ok(e)
}

/// Answer `events` or `timeline` from the files under `roots`.
pub fn read(verb: &str, args: &Value, roots: &[PathBuf], now: i64) -> Result<Envelope, String> {
    let l = load(roots);
    match verb {
        "events" => events(&l, args, now),
        _ => timeline(&l, args, now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json::obj;

    #[test]
    fn filters_resume_and_summary_over_the_fixture_files() {
        let dir = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/events")];
        let run = |args: Value| {
            let e = read(
                "events",
                &args,
                &dir,
                time::parse("2026-12-08T22:10:00.000Z").unwrap(),
            )
            .unwrap();
            let d = e.data.unwrap();
            let rows = d.field("events").and_then(Value::as_arr).unwrap().clone();
            (rows, d.field("meta").unwrap().clone())
        };
        let (all, meta) = run(obj(vec![]));
        assert_eq!(all.len(), 4, "three streams, merged by time");
        assert_eq!(meta.get("bad_lines").and_then(Value::as_i64), Some(1));
        assert_eq!(
            meta.field("streams").unwrap().str_of("sup").as_deref(),
            Some("ok")
        );
        assert_eq!(meta.field("streams").unwrap().str_of("finish"), None);
        assert_eq!(run(obj(vec![("min_sev", s("warn"))])).0.len(), 2);
        assert_eq!(run(obj(vec![("id", s("svc.*"))])).0.len(), 2);
        assert_eq!(
            run(obj(vec![("since", n(300.0))])).0.len(),
            1,
            "the last 5 minutes"
        );
        assert_eq!(
            run(obj(vec![("boot", n(-1.0))])).0.len(),
            1,
            "the older boot"
        );
        let (last, m) = run(obj(vec![("limit", n(1.0))]));
        assert_eq!(last.len(), 1);
        assert_eq!(m.get("more").and_then(Value::as_i64), Some(3));
        // Resume: ask again from the cursor of the first read, and nothing is new.
        let cur = meta.str_of("next_cursor").unwrap();
        assert!(run(obj(vec![("after", s(&cur))])).0.is_empty());
        // The cursor holds a place in every stream, whatever the page held: a page of one event, a page that a filter
        // made empty, and the pages of one event that follow a resume from a place in one stream only.
        let after = |c: Option<String>, more| {
            let mut a = vec![("after", s(&c.unwrap()))];
            a.extend(more);
            run(obj(a))
        };
        assert!(after(m.str_of("next_cursor"), vec![]).0.is_empty());
        let (none, m) = after(Some(cur.clone()), vec![("id", s("no.such"))]);
        assert!(none.is_empty());
        assert_eq!(m.str_of("next_cursor"), Some(cur));
        let (mut seen, mut at) = (vec![], Some("c1:sup=0.0".to_string()));
        for _ in 0..all.len() {
            let (page, m) = after(at, vec![("limit", n(1.0))]);
            seen.extend(page);
            at = m.str_of("next_cursor");
        }
        assert_eq!(seen, all, "each event once, in order");
        let (sum, _) = run(obj(vec![("summary", b(true))]));
        assert_eq!(sum.len(), 4, "four ids");
        let tl = read("timeline", &obj(vec![]), &dir, 0)
            .unwrap()
            .data
            .unwrap();
        assert_eq!(
            tl.field("boots").and_then(Value::as_arr).map(Vec::len),
            Some(2)
        );
        assert_eq!(
            tl.get("complete"),
            Some(&b(true)),
            "both streams with a writer"
        );
        // Negative control: without the sup directory the timeline is not complete.
        let only = std::env::temp_dir().join(format!("reader-helperd-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&only);
        std::fs::create_dir_all(only.join("helperd")).unwrap();
        let tl = read("timeline", &obj(vec![]), std::slice::from_ref(&only), 0).unwrap();
        let _ = std::fs::remove_dir_all(&only);
        assert_eq!(tl.data.unwrap().get("complete"), Some(&b(false)));
        assert!(read("events", &obj(vec![("around", s("c1:sup=1.1"))]), &dir, 0).is_err());
    }

    #[test]
    fn a_real_root_is_the_supervisors_state_events_dir() {
        // the pkg (plists.sh) starts supd with --state $RSUP_STATE, and the supervisor writes <dir>/events/sup.
        // names.sh's RSUP_STATE is bold_proto::paths::SUP_STATE (bold-helperd tests/paths.rs checks it).
        let post = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/release/pkg/plists.sh"
        ))
        .unwrap();
        assert!(
            post.contains("<string>--state</string><string>$RSUP_STATE</string>"),
            "plists.sh passes --state $RSUP_STATE"
        );
        let want = format!("{}/events", bold_proto::paths::SUP_STATE);
        assert!(
            REAL_ROOTS.contains(&want.as_str()),
            "{want} is not a reader root: {REAL_ROOTS:?}"
        );
        // Negative control: the directory the reader used before is not where the supervisor writes, and no root
        // is it any more (postinstall no longer makes it).
        assert_ne!(want, "/var/boldos/events");
        assert!(!REAL_ROOTS.contains(&"/var/boldos/events"));
        let post = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/release/pkg/postinstall"
        ))
        .unwrap();
        assert!(post.contains(r#"mkd "$DR$RSUP_STATE/events/sup""#));
        assert!(!post.contains(r#"mkd "$VARB/events"#));
    }

    #[test]
    fn paging_gives_every_event_of_a_stream_after_the_clock_steps_back() {
        let root = std::env::temp_dir().join(format!("reader-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |stream: &str, times: &[&str]| {
            let lines: String = times
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    format!(
                        r#"{{"v":1,"ts":"2026-12-08T{t}:00.000Z","mono":1,"boot":"8F3A21C0-5B7E-4C11-9D2A-0E6F1B2C3D4E","src":"{stream}","seq":{},"pid":4,"id":"svc.log.repeat","sev":"warn","msg":"m","data":{{}}}}"#,
                        i + 1
                    ) + "\n"
                })
                .collect();
            std::fs::create_dir_all(root.join(stream)).unwrap();
            let first = format!(
                "{stream}/00000001-2026-12-08T{}:00.000Z-8f3a21c0.jsonl",
                times[0]
            );
            std::fs::write(root.join(first), lines).unwrap();
        };
        // The clock of `sup` goes back from 22:05 to 22:01. `helperd` has one event on each side.
        write("sup", &["22:00", "22:05", "22:01", "22:06"]);
        write("helperd", &["21:59", "22:03"]);
        let run = |verb: &str, args: Value| {
            let e = read(verb, &args, std::slice::from_ref(&root), 0).unwrap();
            e.data.unwrap()
        };
        let (mut seen, mut at) = (vec![], "c1:sup=0.0".to_string());
        for _ in 0..6 {
            let d = run("events", obj(vec![("after", s(&at)), ("limit", n(1.0))]));
            seen.extend(d.items("events").map(|e| {
                let ts = e.str_of("ts").unwrap();
                format!("{} {}", e.str_of("src").unwrap(), &ts[11..16])
            }));
            at = d.field("meta").unwrap().str_of("next_cursor").unwrap();
        }
        let gaps: usize = run("timeline", obj(vec![]))
            .items("coverage")
            .map(|c| c.items("gaps").count())
            .sum();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            seen,
            [
                "helperd 21:59",
                "sup 22:00",
                "sup 22:05",
                "sup 22:01",
                "helperd 22:03",
                "sup 22:06"
            ]
        );
        assert_eq!(gaps, 0, "no event was lost");
    }
}
