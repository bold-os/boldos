//! `disk.proposals` (`docs/parts/disk.md`, "Proposals"): every candidate of the automatic cleanup with its verdict
//! (`auto`, `propose` or `never`), the rule or the reason, and its rank with the terms that made it. Read only: it
//! deletes nothing. Each call rebuilds `<state>/disk/proposals.json`, so the owner's agent can read the same list.
//!
//! The facts come from the disk worker, as the owner (`disk::Op::Auto`); helperd reads no owner file. Sizes are kept
//! in `<state>/disk/sizes.json` by place and last use: a place whose last use did not move is not walked again.

use crate::candidate::Candidate;
use crate::cleanplan::{self, Band, Rule, Verdict};
use crate::disk::{self, Op, Work};
use crate::diskbase;
use crate::markfile::MarkKind;
use crate::rubric;
use crate::Ctx;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms, now_s};
use bold_proto::{Envelope, ExitCode};

fn sizes_path(ctx: &Ctx) -> std::path::PathBuf {
    ctx.dir("disk").join("sizes.json")
}

/// One candidate judged: the candidate, its verdict, its score and terms.
pub struct Judged {
    pub rubric: String,
    pub c: Candidate,
    pub verdict: Verdict,
    pub score: f64,
    pub terms: Vec<rubric::Term>,
}

impl Judged {
    pub fn to_json(&self, bd: Band) -> Value {
        let c = &self.c;
        let mut v = obj(vec![
            ("v", json::n(1.0)),
            ("place", s(&c.place)),
            ("class", s(&c.class)),
            ("kind", s(&c.kind)),
            ("path", s(&c.path)),
            (
                "idle_s",
                json::n(now_s().saturating_sub(c.last_used) as f64),
            ),
            ("last_used", s(&fmt_ts(c.last_used as i64 * 1000))),
            ("band", s(bd.name())),
            ("verdict", s(self.verdict.name())),
            ("why", s(self.verdict.why())),
            ("score", json::n(self.score)),
            ("rubric", s(&self.rubric)),
            ("terms", rubric::terms_json(&self.terms)),
            ("bytes_private", Value::Null),
        ]);
        if let Verdict::Auto { rule, step, .. } = &self.verdict {
            v.set("rule", s(rule.name()));
            v.set("step", s(step.name()));
        }
        if let Some(p) = &c.prune {
            v.set("prune", s(p));
        }
        if let Some(p) = &c.proof {
            v.set("proof", s(p));
        }
        if let Some(t) = c.created {
            v.set("created", s(&fmt_ts(t as i64 * 1000)));
        }
        match c.kb {
            Some(kb) => {
                v.set("kb", json::n(kb as f64));
                v.set("about", s(&diskbase::human(kb)));
                if let Some(at) = &c.kb_at {
                    v.set("kb_at", s(at));
                }
            }
            None => v.set("kb", Value::Null),
        }
        let tri = |x: Option<u64>| match x {
            Some(0) => s("no"),
            Some(_) => s("yes"),
            None => s("unknown"),
        };
        let mut sig = obj(vec![
            ("worktree", c.worktree.as_deref().map_or(Value::Null, s)),
            (
                "branch",
                s(if c.orphan.is_some() { "gone" } else { "here" }),
            ),
        ]);
        if c.worktree.is_some() {
            sig.set("unpushed", tri(c.unpushed));
            sig.set("dirty", tri(c.dirty));
        }
        if let Some(o) = &c.orphan {
            sig.set("orphan", s(o));
        }
        sig.set(
            "mark",
            c.mark.as_ref().map_or(Value::Null, |(k, _)| s(k.name())),
        );
        sig.set("regret", c.regret.as_deref().map_or(Value::Null, s));
        v.set("signals", sig);
        v
    }
}

/// The verdict: the rules (`cleanplan::verdict`), then the owner's rubric rules, then the class's own rule (F1: an
/// `auto` in a class `disk.clean` asks for is a proposal). A `keep` mark and a regret are never undone by a rubric
/// rule; a rubric `never` or `propose` only tightens; a rubric `auto` lets go what no other rule does, in the modes
/// that delete, and never a kind whose adapter does not take it (`cleanplan::accepts`). `accepts` takes a native
/// prune by no rule, so it is never `auto`.
pub fn decide(
    ctx: &Ctx,
    c: &Candidate,
    bd: Band,
    st: &cleanplan::Settings,
    now: u64,
    rb: &rubric::Rubric,
    home: &std::path::Path,
) -> Verdict {
    let mut v = cleanplan::verdict(c, bd, st, now);
    let held = c.regret.is_some() || c.mark.as_ref().is_some_and(|(k, _)| *k == MarkKind::Keep);
    if let Some((i, r)) = rubric::rule_for(rb, c, home, now).filter(|_| !held) {
        let why = format!("{} rule {}: {}", rb.id, i + 1, r.why);
        v = match (r.then, v) {
            (rubric::Then::Never, _) => Verdict::Never { why },
            (rubric::Then::Propose, Verdict::Never { .. } | Verdict::Auto { .. }) => {
                Verdict::Propose { why }
            }
            (rubric::Then::Auto, Verdict::Auto { rule, step, why }) => {
                Verdict::Auto { rule, step, why }
            }
            (rubric::Then::Auto, _)
                if st.mode.deletes() && cleanplan::accepts(&c.kind, Rule::Rubric) =>
            {
                Verdict::Auto {
                    rule: Rule::Rubric,
                    step: disk::Step::Whole,
                    why,
                }
            }
            (_, other) => other,
        };
    }
    match v {
        Verdict::Auto { rule, .. } if disk::free_rule(&ctx.cfg.state, &c.class).is_none() => {
            Verdict::Propose {
                why: format!("{}, but cleanup.{} asks", rule.name(), c.class),
            }
        }
        v => v,
    }
}

/// Rank and judge `cands` in band `bd`: Auto first, then proposals, then the rest; best score first in each.
pub fn judge(
    ctx: &Ctx,
    cands: Vec<Candidate>,
    bd: Band,
    st: &cleanplan::Settings,
    now: u64,
    rb: &rubric::Rubric,
    home: &std::path::Path,
) -> Vec<Judged> {
    let mut out: Vec<Judged> = cands
        .into_iter()
        .map(|c| {
            let verdict = decide(ctx, &c, bd, st, now, rb, home);
            let (score, terms) = rubric::score(&c, rb, now);
            Judged {
                rubric: rb.id.clone(),
                c,
                verdict,
                score,
                terms,
            }
        })
        .collect();
    let order = |v: &Verdict| match v {
        Verdict::Auto { .. } => 0,
        Verdict::Propose { .. } => 1,
        Verdict::Never { .. } => 2,
    };
    out.sort_by(|a, b| {
        order(&a.verdict)
            .cmp(&order(&b.verdict))
            .then(b.score.total_cmp(&a.score))
    });
    out
}

/// The candidates from the worker, with sizes from the cache, and the rest sized (within the worker's budget) when
/// `size` is true. The cache is written back.
pub fn candidates(ctx: &Ctx, size: bool) -> Result<Vec<Candidate>, String> {
    let home = disk::home(ctx)?;
    let list = |want: Vec<String>| -> Result<Vec<Candidate>, String> {
        let mut w = Work::new(Op::Auto, home.clone());
        w.places = want;
        let v = disk::run_worker(ctx, &w)?;
        Ok(v.field("places")
            .and_then(Value::as_arr)
            .map(|a| a.iter().filter_map(Candidate::from_json).collect())
            .unwrap_or_default())
    };
    let mut cands = list(Vec::new())?;
    let marks = crate::markfile::read(ctx)?;
    for c in &mut cands {
        if let Some(m) = crate::markfile::covering(&marks, &c.path) {
            let mut how = format!("by {}, {} proof, on {}", m.by, m.proof, m.place);
            if let Some(w) = &m.why {
                how.push_str(&format!(": {w}"));
            }
            c.mark = Some((m.kind, how));
        }
    }
    crate::outcomes::apply(ctx, &mut cands);
    let cache = crate::store::read_json(&sizes_path(ctx)).unwrap_or_else(|| obj(vec![]));
    let cached = |c: &Candidate| {
        cache
            .field(&c.place)
            .filter(|e| e.num_of("last_used").map(|x| x as u64) == Some(c.last_used))
            .and_then(|e| Some((e.num_of("kb")? as u64, e.str_of("at")?)))
    };
    let mut want = Vec::new();
    for c in &mut cands {
        match cached(c) {
            Some((kb, at)) => {
                c.kb = Some(kb);
                c.kb_at = Some(at);
            }
            None if c.kind != "native" => want.push(c.place.clone()),
            None => {}
        }
    }
    if size && !want.is_empty() {
        for m in list(want)? {
            if let (Some(kb), Some(c)) = (m.kb, cands.iter_mut().find(|c| c.place == m.place)) {
                c.kb = Some(kb);
                c.kb_at = m.kb_at.clone();
            }
        }
    }
    let rows: Vec<(String, Value)> = cands
        .iter()
        .filter_map(|c| {
            Some((
                c.place.clone(),
                obj(vec![
                    ("last_used", json::n(c.last_used as f64)),
                    ("kb", json::n(c.kb? as f64)),
                    ("at", s(c.kb_at.as_deref().unwrap_or(""))),
                ]),
            ))
        })
        .collect();
    let _ = std::fs::create_dir_all(ctx.dir("disk"))
        .and_then(|()| crate::store::write_json(&sizes_path(ctx), &Value::Obj(rows), 0o644));
    Ok(cands)
}

/// A built view: the band, the settings, the judged candidates, and the data `disk.proposals` answers (also written
/// to `<state>/disk/proposals.json`).
pub struct Built {
    pub band: Band,
    pub rubric: rubric::Rubric,
    pub settings: cleanplan::Settings,
    pub judged: Vec<Judged>,
    pub data: Value,
}

/// Build the view for the volume reading `disk` (None: unknown, judged like plenty). `size`: walk the unsized places.
pub fn build(ctx: &Ctx, disk: Option<(u64, u64)>, size: bool) -> Result<Built, String> {
    let (free, total) = disk.unwrap_or((u64::MAX, 0));
    let rb = rubric::active(&ctx.cfg.state)?;
    let st = cleanplan::settings(&ctx.cfg.state, total, &rb);
    let bd = cleanplan::band(free, &st);
    let band_name = if disk.is_some() { bd.name() } else { "unknown" };
    let cands = candidates(ctx, size)?;
    let home = disk::home(ctx)?;
    let judged = judge(ctx, cands, bd, &st, now_s(), &rb, &home);
    let count = |n: &str| judged.iter().filter(|j| j.verdict.name() == n).count();
    let kb_of = |n: &str| -> u64 {
        judged
            .iter()
            .filter(|j| j.verdict.name() == n)
            .filter_map(|j| j.c.kb)
            .sum()
    };
    let gb = |x: u64| json::n((x as f64 / bold_proto::room::GB as f64 * 10.0).round() / 10.0);
    let data = obj(vec![
        ("at", s(&fmt_ts(now_ms()))),
        ("mode", s(st.mode.name())),
        ("band", s(band_name)),
        (
            "free_kb",
            disk.map_or(Value::Null, |(f, _)| json::n((f / 1024) as f64)),
        ),
        (
            "marks_gb",
            obj(vec![
                ("floor", gb(st.floor)),
                ("low", gb(st.low)),
                ("plenty", gb(st.plenty)),
            ]),
        ),
        ("rubric", s(&rb.id)),
        ("auto", json::n(count("auto") as f64)),
        ("auto_kb", json::n(kb_of("auto") as f64)),
        ("propose", json::n(count("propose") as f64)),
        ("propose_kb", json::n(kb_of("propose") as f64)),
        ("never", json::n(count("never") as f64)),
        ("deletes", b(false)),
        (
            "candidates",
            arr(judged.iter().map(|j| j.to_json(bd)).collect()),
        ),
    ]);
    let path = ctx.dir("disk").join("proposals.json");
    if let Err(e) = std::fs::create_dir_all(ctx.dir("disk"))
        .and_then(|()| crate::store::write_json(&path, &data, 0o644))
    {
        bold_proto::logeln!("bold-helperd: {} not written: {e}", path.display());
    }
    Ok(Built {
        band: bd,
        rubric: rb,
        settings: st,
        judged,
        data,
    })
}

/// `disk.proposals`.
pub fn show(ctx: &Ctx) -> (ExitCode, Envelope) {
    let act = "disk.proposals";
    let built = match build(ctx, crate::admit::readings(&ctx.cfg).disk, true) {
        Ok(b) => b,
        Err(e) => return (ExitCode::Internal, Envelope::fail(act, &e, None)),
    };
    let mut e = Envelope::new(act, true);
    let mut data = built.data;
    // In the answer only: `proposals.json` can be read by every user, and these facts hold names from the report.
    data.set("disk_facts", disk::facts(ctx));
    e.data = Some(data);
    e.next = vec![
        "boldos disk clean <class> --place <place>".to_string(),
        "boldos disk --json".to_string(),
    ];
    (ExitCode::Ok, e)
}
