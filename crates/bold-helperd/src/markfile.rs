//! The marks on places, as the file holds them (`<state>/disk/marks.json`). The report reads them; `disk.mark`
//! (`marks.rs`) writes them.

use crate::Ctx;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use std::path::PathBuf;

/// `keep` or `expendable` (`clear` takes a mark away, so it is not one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    Keep,
    Expendable,
}

impl MarkKind {
    pub fn of(word: &str) -> Option<MarkKind> {
        match word {
            "keep" => Some(MarkKind::Keep),
            "expendable" => Some(MarkKind::Expendable),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            MarkKind::Keep => "keep",
            MarkKind::Expendable => "expendable",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub place: String,
    pub path: String,
    pub class: String,
    pub kind: MarkKind,
    /// `person` (a terminal call), else `agent`. Information only: the proof decides.
    pub by: String,
    /// How the call was allowed: `none`, `tty`, `approval`, `passphrase`, `delegate`.
    pub proof: String,
    pub at_ms: i64,
    pub until_ms: Option<i64>,
    pub why: Option<String>,
}

impl Mark {
    pub fn proved(&self) -> bool {
        self.proof != "none"
    }

    pub(crate) fn live(&self, now: i64) -> bool {
        self.until_ms.is_none_or(|u| u > now)
    }

    pub fn to_json(&self) -> Value {
        let mut v = obj(vec![
            ("place", s(&self.place)),
            ("path", s(&self.path)),
            ("class", s(&self.class)),
            ("mark", s(self.kind.name())),
            ("by", s(&self.by)),
            ("proof", s(&self.proof)),
            ("at_ms", json::n(self.at_ms as f64)),
            ("at", s(&fmt_ts(self.at_ms))),
        ]);
        if let Some(u) = self.until_ms {
            v.set("until_ms", json::n(u as f64));
            v.set("until", s(&fmt_ts(u)));
        }
        if let Some(w) = &self.why {
            v.set("why", s(w));
        }
        v
    }

    pub(crate) fn from_json(v: &Value) -> Option<Mark> {
        Some(Mark {
            place: v.str_of("place")?,
            path: v.str_of("path")?,
            class: v.str_of("class").unwrap_or_default(),
            kind: MarkKind::of(&v.str_of("mark")?)?,
            by: v.str_of("by").unwrap_or_default(),
            proof: v.str_of("proof").unwrap_or_else(|| "none".into()),
            at_ms: v.num_of("at_ms").unwrap_or(0.0) as i64,
            until_ms: v.num_of("until_ms").map(|x| x as i64),
            why: v.str_of("why"),
        })
    }
}

pub(crate) fn path(ctx: &Ctx) -> PathBuf {
    ctx.dir("disk").join("marks.json")
}

/// The marks in force now (a `keep --for` that ran out is gone). Err: the file is damaged, or a row in it cannot be read
/// (it could be a `keep`).
pub fn read(ctx: &Ctx) -> Result<Vec<Mark>, String> {
    let p = path(ctx);
    let Some(v) = crate::store::load_choices(&p)? else {
        return Ok(Vec::new());
    };
    let now = now_ms();
    v.field("marks")
        .and_then(Value::as_arr)
        .and_then(|a| a.iter().map(Mark::from_json).collect::<Option<Vec<Mark>>>())
        .map(|all| all.into_iter().filter(|m| m.live(now)).collect())
        .ok_or_else(|| crate::store::damaged(&p, "a mark in it cannot be read"))
}

/// The mark that covers `p`: on `p` itself or on a folder above it. The nearest wins, but an `expendable` with no proof
/// does not win over a `keep` made with one, whichever came first.
pub fn covering<'a>(marks: &'a [Mark], p: &str) -> Option<&'a Mark> {
    let over = |m: &&Mark| p == m.path || p.starts_with(&format!("{}/", m.path));
    let nearest = marks.iter().filter(over).max_by_key(|m| m.path.len())?;
    if nearest.proved() || nearest.kind == MarkKind::Keep {
        return Some(nearest);
    }
    let proved = marks.iter().filter(over).filter(|m| m.proved());
    let keep = proved
        .max_by_key(|m| m.path.len())
        .filter(|m| m.kind == MarkKind::Keep);
    Some(keep.unwrap_or(nearest))
}

/// The `keep` mark that a delete of all of `p` would break: the one that covers `p`, or one on a place inside it.
pub fn kept<'a>(marks: &'a [Mark], p: &str) -> Option<&'a Mark> {
    let inside = format!("{p}/");
    covering(marks, p)
        .into_iter()
        .chain(marks.iter().filter(|m| m.path.starts_with(&inside)))
        .find(|m| m.kind == MarkKind::Keep)
}
