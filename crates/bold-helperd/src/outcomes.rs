//! Outcomes of the automatic cleanup (`docs/parts/disk.md`, "Outcomes"): what happened after a delete, kept in
//! `<state>/disk/outcomes.jsonl`. The first use only tightens: a **regret** (a place the cleanup deleted exists
//! again, made within `REGRET_WINDOW_H` of the delete) makes that place a proposal for `COOL_OFF_DAYS`, whatever rule
//! would let it go, and its rank loses the `regret` term. A regret is found from the facts the worker already reads
//! (the dir's birth time), once per delete.

use crate::candidate::Candidate;
use crate::Ctx;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};

/// A place made again within this many hours of its delete is a regret.
pub const REGRET_WINDOW_H: i64 = 72;
/// A regret holds the place to proposals this many days.
pub const COOL_OFF_DAYS: i64 = 30;

fn path(ctx: &Ctx) -> std::path::PathBuf {
    ctx.dir("disk").join("outcomes.jsonl")
}

fn lines(p: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| json::parse(l).ok())
        .collect()
}

/// The ms of a record's `ts`.
fn ts_ms(v: &Value, k: &str) -> Option<i64> {
    v.num_of(&format!("{k}_ms")).map(|x| x as i64)
}

/// The automatic deletes of the last `COOL_OFF_DAYS`: (path, ms of the delete's start, line). A line of an older release has
/// no start: then the time of the line.
fn deletes(ctx: &Ctx, now: i64) -> Vec<(String, i64, Value)> {
    lines(&ctx.dir("disk").join("deletes.jsonl"))
        .into_iter()
        .filter(|l| l.str_of("by").as_deref() == Some("autoclean"))
        .filter(|l| l.str_of("state").as_deref() == Some("deleted"))
        .filter(|l| l.str_of("step").as_deref() == Some(crate::disk::Step::Whole.name()))
        .filter_map(|l| {
            let t = ts_ms(&l, "started").or_else(|| ts_ms(&l, "ts"))?;
            let p = l.str_of("path")?;
            (now - t < COOL_OFF_DAYS * 86_400_000).then_some((p, t, l))
        })
        .collect()
}

/// Find the regrets among `cands` (made again within the window of an automatic delete of the same path), write
/// each new one, and mark every candidate whose path had a regret in the last `COOL_OFF_DAYS`.
pub fn apply(ctx: &Ctx, cands: &mut [Candidate]) {
    let now = now_ms();
    let out = path(ctx);
    let mut known = lines(&out);
    let dels = deletes(ctx, now);
    let mut new = Vec::new();
    for c in cands.iter() {
        let Some(born) = c.created.map(|x| x as i64 * 1000) else {
            continue;
        };
        for (p, t, l) in dels.iter().filter(|(p, ..)| *p == c.path) {
            // The birth time is in whole seconds: a dir made in the second of its delete is made after it.
            let gap = born + 999 - t;
            if !(0..=REGRET_WINDOW_H * 3_600_000).contains(&gap) {
                continue;
            }
            let seen = known.iter().chain(new.iter()).any(|k: &Value| {
                k.str_of("path").as_deref() == Some(p) && ts_ms(k, "deleted_at") == Some(*t)
            });
            if seen {
                continue;
            }
            let mut r = obj(vec![
                ("ts", s(&fmt_ts(now))),
                ("ts_ms", json::n(now as f64)),
                ("kind", s("regret")),
                ("place", s(&c.place)),
                ("path", s(p)),
                ("class", s(&c.class)),
                ("rule", s(&l.str_of("rule").unwrap_or_default())),
                ("deleted_at", s(&fmt_ts(*t))),
                ("deleted_at_ms", json::n(*t as f64)),
                ("rebuilt_at", s(&fmt_ts(born))),
                ("gap_h", json::n((gap / 3_600_000) as f64)),
                ("kb_deleted", json::n(l.num_of("kb_freed").unwrap_or(0.0))),
                ("rubric", s(&l.str_of("rubric").unwrap_or_default())),
            ]);
            if let Some(t) = l.get("terms") {
                r.set("terms", t.clone());
            }
            new.push(r);
        }
    }
    if !new.is_empty() {
        let text: String = new
            .iter()
            .map(|v| format!("{}\n", json::to_string(v)))
            .collect();
        let w = std::fs::create_dir_all(ctx.dir("disk")).and_then(|()| {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .mode(0o644)
                .open(&out)?;
            // As the record of the delete: on a full disk the reserve makes room.
            crate::room::append_line(&mut f, &text)
        });
        match w {
            Ok(()) => {
                for r in &new {
                    ctx.event(
                        crate::outcomes::EVENT,
                        bold_proto::event::Sev::Warn,
                        &format!(
                            "automatic cleanup regret: {} was made again {} h after its delete; it is proposed for {COOL_OFF_DAYS} days",
                            r.str_of("path").unwrap_or_default(),
                            r.num_of("gap_h").unwrap_or(0.0)
                        ),
                        None,
                        obj(vec![("decision", s("regret")), ("record", r.clone())]),
                        None,
                    );
                }
            }
            // The next pass finds it again and writes it; this one holds the place all the same.
            Err(e) => bold_proto::logeln!("bold-helperd: {} not written: {e}", out.display()),
        }
        known.extend(new);
    }
    for c in cands.iter_mut() {
        let last = known
            .iter()
            .filter(|k| k.str_of("kind").as_deref() == Some("regret"))
            .filter(|k| k.str_of("path").as_deref() == Some(c.path.as_str()))
            .filter_map(|k| ts_ms(k, "ts").map(|t| (t, k)))
            .filter(|(t, _)| now - t < COOL_OFF_DAYS * 86_400_000)
            .max_by_key(|(t, _)| *t);
        if let Some((_, k)) = last {
            c.regret = Some(format!(
                "made again {} h after an automatic delete on {}",
                k.num_of("gap_h").unwrap_or(0.0),
                k.str_of("deleted_at").unwrap_or_default()
            ));
        }
    }
}

/// The last `COOL_OFF_DAYS`: (automatic deletes, regrets), for `verify`.
pub fn counts(ctx: &Ctx) -> (usize, usize) {
    let now = now_ms();
    let regrets = lines(&path(ctx))
        .iter()
        .filter(|k| k.str_of("kind").as_deref() == Some("regret"))
        .filter(|k| ts_ms(k, "ts").is_some_and(|t| now - t < COOL_OFF_DAYS * 86_400_000))
        .count();
    (deletes(ctx, now).len(), regrets)
}

pub const EVENT: &str = "disk.auto";

#[cfg(test)]
mod tests {
    use super::*;

    /// A regret holds its place also in the pass that cannot write it down.
    #[test]
    fn a_regret_that_cannot_be_written_still_holds_the_place() {
        let root = std::env::temp_dir().join(format!("bh-regret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // A folder with the name of the file: the append fails.
        std::fs::create_dir_all(root.join("state/disk/outcomes.jsonl")).unwrap();
        let mut cfg = crate::Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        let ctx = Ctx::open(cfg).unwrap();
        let now = now_ms();
        let del = format!(
            "{{\"by\":\"autoclean\",\"state\":\"deleted\",\"step\":\"{}\",\"path\":\"/h/t\",\"ts_ms\":{}}}\n",
            crate::disk::Step::Whole.name(),
            now - 60_000
        );
        std::fs::write(root.join("state/disk/deletes.jsonl"), del).unwrap();
        let cand = |path: &str| {
            Candidate::from_json(&obj(vec![
                ("place", s(path)),
                ("class", s("build-output")),
                ("kind", s("cargo")),
                ("path", s(path)),
                ("created", json::n((now / 1000) as f64)),
            ]))
            .unwrap()
        };
        let mut all = [cand("/h/t"), cand("/h/other")];
        apply(&ctx, &mut all);
        assert!(all[0].regret.is_some());
        assert!(all[1].regret.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
