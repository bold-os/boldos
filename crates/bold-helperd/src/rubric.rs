//! The rank of a cleanup candidate, and the owner's rubric file (`docs/parts/disk.md`, "The rubric"): a number and
//! the terms that made it, and the owner's rules.
//!
//! **Rules decide; the rubric only ranks**, with one door: the owner's rubric may hold rules. A `never` or `propose`
//! rule only tightens: adding one is free, dropping or overruling one is asked. An `auto` rule widens what goes
//! unasked: adding or changing one is asked (`rises`), and a candidate it lets go still passes the class's own rule, the marks, the regret cool-off and every check the worker
//! makes. The built-in rubric is `builtin#1`; an owner's is `rubric#<rev>`; every record names the one in force.
//!
//! Stored in `<state>/disk/rubric.json` (root's dir; only `disk.rubric.set` writes it); each older revision stays in
//! `<state>/disk/rubrics/rev-<n>.json`.

use crate::candidate::Candidate;
use bold_proto::json::{self, arr, obj, s, Value};
use std::path::{Path, PathBuf};

/// One term of a score: its input, its weight and the points it gave.
#[derive(Clone, Debug, PartialEq)]
pub struct Term {
    pub t: &'static str,
    pub value: f64,
    pub weight: f64,
    pub points: f64,
    /// Where the weight came from: `builtin`, `rubric` (the owner's file) or `outcomes`.
    pub src: &'static str,
}

impl Term {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("t", s(self.t)),
            ("value", json::n(self.value)),
            ("weight", json::n(self.weight)),
            ("points", json::n(self.points)),
            ("src", s(self.src)),
        ])
    }
}

/// What a rule does to the candidates it matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Never,
    Propose,
    Auto,
}

impl Then {
    pub fn name(self) -> &'static str {
        ["never", "propose", "auto"][self as usize]
    }
}

/// Which candidates a rule matches: every field given must hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct When {
    pub kind: Option<String>,
    pub class: Option<String>,
    pub place: Option<String>,
    /// A folder under home (`git/app-wt/lane` or `~/git/app-wt/lane`), or `~` for all of home: the candidate is it or
    /// inside it.
    pub under: Option<String>,
    /// `linked` or `main`.
    pub worktree: Option<String>,
    pub idle_days_min: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub when: When,
    pub then: Then,
    pub why: String,
}

/// A rubric: the weights and caps of the terms, the proposal floor, and the owner's rules.
#[derive(Clone, Debug, PartialEq)]
pub struct Rubric {
    /// `builtin#1` or `rubric#<rev>`.
    pub id: String,
    pub rev: u64,
    pub based_on: String,
    pub at: String,
    pub by: String,
    /// Its worktree or branch is gone (`cargo_target::orphan`).
    pub dead: f64,
    /// Its worktree is linked, clean and pushed (rule CW3's facts).
    pub lane_done: f64,
    pub idle_days: f64,
    pub idle_days_cap: f64,
    pub size_gb: f64,
    pub size_gb_cap: f64,
    /// The cleanup deleted it and it was made again soon (`outcomes.rs`).
    pub regret: f64,
    /// A candidate that is no clear win is proposed from this size on.
    pub propose_min_gb: f64,
    pub rules: Vec<Rule>,
}

pub const BUILTIN_ID: &str = "builtin#1";
/// At most this many rules, and this long a `why`.
pub const MAX_RULES: usize = 64;
pub const MAX_WHY: usize = 200;
/// The largest rubric file `disk.rubric.set` takes (bytes of JSON).
pub const MAX_BYTES: usize = 32 * 1024;

/// The built-in rubric. Bytes freed and the rebuild cost both grow with the size, so size weighs little; the chance
/// the item is not needed again (dead, lane done, idle) weighs most.
pub fn builtin() -> Rubric {
    Rubric {
        id: BUILTIN_ID.into(),
        rev: 0,
        based_on: String::new(),
        at: String::new(),
        by: "builtin".into(),
        dead: 40.0,
        lane_done: 30.0,
        idle_days: 2.0,
        idle_days_cap: 30.0,
        size_gb: 0.5,
        size_gb_cap: 64.0,
        regret: -25.0,
        propose_min_gb: 1.0,
        rules: Vec::new(),
    }
}

impl Rubric {
    fn src(&self) -> &'static str {
        if self.rev == 0 {
            "builtin"
        } else {
            "rubric"
        }
    }

    pub fn propose_min_kb(&self) -> u64 {
        (self.propose_min_gb * 1e9 / 1024.0).ceil() as u64
    }

    pub fn to_json(&self) -> Value {
        let rule = |r: &Rule| {
            let mut w = obj(vec![]);
            let w_ = &r.when;
            for (k, v) in [
                ("kind", &w_.kind),
                ("class", &w_.class),
                ("place", &w_.place),
                ("under", &w_.under),
                ("worktree", &w_.worktree),
            ] {
                if let Some(x) = v {
                    w.set(k, s(x));
                }
            }
            if let Some(d) = w_.idle_days_min {
                w.set("idle_days_min", json::n(d as f64));
            }
            obj(vec![
                ("when", w),
                ("then", s(r.then.name())),
                ("why", s(&r.why)),
            ])
        };
        obj(vec![
            ("v", json::n(1.0)),
            ("rev", json::n(self.rev as f64)),
            ("id", s(&self.id)),
            ("based_on", s(&self.based_on)),
            ("at", s(&self.at)),
            ("by", s(&self.by)),
            (
                "weights",
                obj(vec![
                    ("dead", json::n(self.dead)),
                    ("lane_done", json::n(self.lane_done)),
                    ("idle_days", json::n(self.idle_days)),
                    ("size_gb", json::n(self.size_gb)),
                    ("regret", json::n(self.regret)),
                ]),
            ),
            (
                "caps",
                obj(vec![
                    ("idle_days", json::n(self.idle_days_cap)),
                    ("size_gb", json::n(self.size_gb_cap)),
                ]),
            ),
            ("propose_min_gb", json::n(self.propose_min_gb)),
            ("rules", arr(self.rules.iter().map(rule).collect())),
        ])
    }
}

/// Every key of `v` must be in `known`; Err names the first that is not (with `at`, where it is).
fn only(v: &Value, known: &[&str], at: &str) -> Result<(), String> {
    let Value::Obj(kv) = v else {
        return Err(format!("{at} must be an object"));
    };
    match kv.iter().find(|(k, _)| !known.contains(&k.as_str())) {
        Some((k, _)) => Err(format!("unknown key {at}{k}")),
        None => Ok(()),
    }
}

fn num_in(v: &Value, k: &str, lo: f64, hi: f64, at: &str) -> Result<Option<f64>, String> {
    match v.get(k) {
        None => Ok(None),
        Some(x) => match x.as_f64() {
            Some(n) if (lo..=hi).contains(&n) => Ok(Some(n)),
            _ => Err(format!("{at}{k} must be a number from {lo} to {hi}")),
        },
    }
}

/// A word value (`a-z`, `0-9`, `-`, `.`, `_`, `/`, `~`), as in a kind, a class, a place or a path under home.
fn word(v: &Value, k: &str, at: &str) -> Result<Option<String>, String> {
    match v.get(k) {
        None => Ok(None),
        Some(x) => {
            let ok = |c: char| c.is_ascii_alphanumeric() || "-._/~".contains(c);
            match x.as_str() {
                Some(t)
                    if !t.is_empty()
                        && t.len() <= 256
                        && t.chars().all(ok)
                        && !t.contains("..") =>
                {
                    Ok(Some(t.to_string()))
                }
                _ => Err(format!(
                    "{at}{k} must be a word or a path under home with no .."
                )),
            }
        }
    }
}

/// Parse an owner's rubric strictly: an unknown key anywhere, a value out of range or a rule that cannot match is
/// refused. `rev`, `id`, `at` and `by` in the file are ignored (`set` gives them).
pub fn parse(v: &Value) -> Result<Rubric, String> {
    only(
        v,
        &[
            "v",
            "rev",
            "id",
            "based_on",
            "at",
            "by",
            "weights",
            "caps",
            "propose_min_gb",
            "rules",
            "note",
        ],
        "",
    )?;
    if v.num_of("v") != Some(1.0) {
        return Err("v must be 1".into());
    }
    let mut r = builtin();
    r.based_on = v
        .str_of("based_on")
        .unwrap_or_else(|| BUILTIN_ID.to_string());
    if let Some(w) = v.get("weights") {
        only(
            w,
            &["dead", "lane_done", "idle_days", "size_gb", "regret"],
            "weights.",
        )?;
        let g = |k: &str| num_in(w, k, -100.0, 100.0, "weights.");
        r.dead = g("dead")?.unwrap_or(r.dead);
        r.lane_done = g("lane_done")?.unwrap_or(r.lane_done);
        r.idle_days = g("idle_days")?.unwrap_or(r.idle_days);
        r.size_gb = g("size_gb")?.unwrap_or(r.size_gb);
        r.regret = g("regret")?.unwrap_or(r.regret);
    }
    if let Some(c) = v.get("caps") {
        only(c, &["idle_days", "size_gb"], "caps.")?;
        r.idle_days_cap = num_in(c, "idle_days", 1.0, 3650.0, "caps.")?.unwrap_or(r.idle_days_cap);
        r.size_gb_cap = num_in(c, "size_gb", 1.0, 100_000.0, "caps.")?.unwrap_or(r.size_gb_cap);
    }
    r.propose_min_gb = num_in(v, "propose_min_gb", 0.0, 10_000.0, "")?.unwrap_or(r.propose_min_gb);
    if let Some(rules) = v.get("rules") {
        let list = rules.as_arr().ok_or("rules must be a list")?;
        if list.len() > MAX_RULES {
            return Err(format!("at most {MAX_RULES} rules"));
        }
        for (i, x) in list.iter().enumerate() {
            let at = format!("rules[{i}].");
            only(x, &["when", "then", "why"], &at)?;
            let w = x.get("when").ok_or(format!("{at}when is required"))?;
            let wat = format!("{at}when.");
            only(
                w,
                &[
                    "kind",
                    "class",
                    "place",
                    "under",
                    "worktree",
                    "idle_days_min",
                ],
                &wat,
            )?;
            let when = When {
                kind: word(w, "kind", &wat)?,
                class: word(w, "class", &wat)?,
                place: word(w, "place", &wat)?,
                under: word(w, "under", &wat)?,
                worktree: match word(w, "worktree", &wat)? {
                    Some(t) if t == "linked" || t == "main" => Some(t),
                    Some(_) => return Err(format!("{wat}worktree must be linked or main")),
                    None => None,
                },
                idle_days_min: match num_in(w, "idle_days_min", 0.0, 3650.0, &wat)? {
                    Some(d) if d.fract() != 0.0 => {
                        return Err(format!("{wat}idle_days_min must be a whole number of days"))
                    }
                    d => d.map(|d| d as u64),
                },
            };
            if when == When::default() {
                return Err(format!(
                    "{at}when matches everything: name at least one fact"
                ));
            }
            let then = match x.str_of("then").as_deref() {
                Some("never") => Then::Never,
                Some("propose") => Then::Propose,
                Some("auto") => Then::Auto,
                _ => return Err(format!("{at}then must be never, propose or auto")),
            };
            let why = x.str_of("why").unwrap_or_default();
            if why.len() > MAX_WHY || why.chars().any(char::is_control) {
                return Err(format!(
                    "{at}why must be at most {MAX_WHY} bytes with no control character"
                ));
            }
            r.rules.push(Rule { when, then, why });
        }
    }
    Ok(r)
}

impl Rule {
    /// Whether the rule matches `c` (`home`: the owner's home, for `under`).
    pub fn matches(&self, c: &Candidate, home: &Path, now: u64) -> bool {
        let w = &self.when;
        let eq = |want: &Option<String>, got: &str| want.as_deref().is_none_or(|x| x == got);
        if !eq(&w.kind, &c.kind) || !eq(&w.class, &c.class) || !eq(&w.place, &c.place) {
            return false;
        }
        if let Some(wt) = &w.worktree {
            if c.worktree.as_deref() != Some(wt.as_str()) {
                return false;
            }
        }
        if let Some(d) = w.idle_days_min {
            if now.saturating_sub(c.last_used) < d * 86_400 {
                return false;
            }
        }
        if let Some(u) = &w.under {
            let rel = if u == "~" {
                ""
            } else {
                u.strip_prefix("~/").unwrap_or(u)
            };
            let root = home.join(rel);
            let p = Path::new(&c.path);
            if !p.starts_with(&root) {
                return false;
            }
        }
        true
    }
}

/// The first rule that matches `c`: (its index, the rule).
pub fn rule_for<'a>(
    r: &'a Rubric,
    c: &Candidate,
    home: &Path,
    now: u64,
) -> Option<(usize, &'a Rule)> {
    r.rules
        .iter()
        .enumerate()
        .find(|(_, x)| x.matches(c, home, now))
}

/// The score of `c` at `now` (seconds), with its terms. A term with no input gives nothing.
pub fn score(c: &Candidate, r: &Rubric, now: u64) -> (f64, Vec<Term>) {
    let src = r.src();
    let idle_days = (now.saturating_sub(c.last_used) as f64 / 86_400.0).min(r.idle_days_cap);
    let mut terms = vec![
        Term {
            t: "dead",
            value: if c.orphan.is_some() { 1.0 } else { 0.0 },
            weight: r.dead,
            points: 0.0,
            src,
        },
        Term {
            t: "lane_done",
            value: if c.lane_done() { 1.0 } else { 0.0 },
            weight: r.lane_done,
            points: 0.0,
            src,
        },
        Term {
            t: "idle_days",
            value: (idle_days * 10.0).round() / 10.0,
            weight: r.idle_days,
            points: 0.0,
            src,
        },
    ];
    if c.regret.is_some() {
        terms.push(Term {
            t: "regret",
            value: 1.0,
            weight: r.regret,
            points: 0.0,
            src: "outcomes",
        });
    }
    if let Some(kb) = c.kb {
        let gb = (kb as f64 * 1024.0 / 1e9).min(r.size_gb_cap);
        terms.push(Term {
            t: "size_gb",
            value: (gb * 10.0).round() / 10.0,
            weight: r.size_gb,
            points: 0.0,
            src,
        });
    }
    for t in &mut terms {
        t.points = ((t.value * t.weight) * 10.0).round() / 10.0;
    }
    let total = terms.iter().map(|t| t.points).sum::<f64>();
    ((total * 10.0).round() / 10.0, terms)
}

pub fn terms_json(terms: &[Term]) -> Value {
    arr(terms.iter().map(Term::to_json).collect())
}

// ── the file ───────────────────────────────────────────────────────────────────────────────────

pub fn file(state: &Path) -> PathBuf {
    state.join("disk").join("rubric.json")
}

fn revs_dir(state: &Path) -> PathBuf {
    state.join("disk").join("rubrics")
}

/// The rubric in force: the owner's file, else the built-in one. Err: the file is damaged (it was written by `set`, so
/// only a hand edit can break it). Its `never` rules are not known then, so nothing goes by itself.
pub fn active(state: &Path) -> Result<Rubric, String> {
    let file = file(state);
    let Some(v) = crate::store::load_choices(&file)? else {
        return Ok(builtin());
    };
    let mut r = parse(&v).map_err(|e| crate::store::damaged(&file, &e))?;
    r.rev = v.num_of("rev").map_or(1, |x| x as u64).max(1);
    r.id = format!("rubric#{}", r.rev);
    r.at = v.str_of("at").unwrap_or_default();
    r.by = v.str_of("by").unwrap_or_default();
    Ok(r)
}

/// Can `new` let go by itself what `old` asked about (floor rule 3)? An `auto` rule that `old` does not have; a `never`
/// or `propose` rule of `old` with no such rule for the same `when` in `new`; an `auto` rule that now comes before one
/// and did not. The first match wins, so with none of these each candidate that `old` protects is still protected.
fn widens(old: &[Rule], new: &[Rule]) -> bool {
    let auto = |r: &&Rule| r.then == Then::Auto;
    let added = new.iter().filter(auto).any(|a| !old.contains(a));
    added
        || old.iter().enumerate().any(|(i, p)| {
            let kept = |r: &Rule| r.then != Then::Auto && r.when == p.when;
            p.then != Then::Auto
                && new.iter().position(kept).is_none_or(|j| {
                    let mut before = new[..j].iter().filter(auto);
                    before.any(|a| !old[..i].contains(a))
                })
        })
}

/// `parse` for a rubric that is not in force yet: it also refuses an `under` that holds nothing of the owner's `home`
/// (`~name`, `~//name`, `/git/app`): no candidate is there, so the rule would protect nothing. `/Users` holds all of home, so
/// it stays. With no `home`, each absolute path is refused. `active` still reads a file that has one, or its other rules would be lost.
fn parse_new(v: &Value, home: Option<&Path>) -> Result<Rubric, String> {
    let r = parse(v)?;
    let meets = |u: &str, h: &Path| Path::new(u).starts_with(h) || h.starts_with(u);
    // `Users/me/git`: a full path without its first slash.
    let slashless = |u: &str| home.is_some_and(|h| Path::new("/").join(u).starts_with(h));
    let no_folder = |x: &Rule| match x.when.under.as_deref() {
        None | Some("~") => false,
        Some(u) if u.starts_with('/') => !home.is_some_and(|h| meets(u, h)),
        Some(u) if u.starts_with('~') => !u.strip_prefix("~/").is_some_and(|f| !f.starts_with('/')),
        Some(u) => slashless(u),
    };
    match r.rules.iter().position(no_folder) {
        Some(i) => Err(format!(
            "rules[{i}].when.under must be ~, ~/<folder>, <folder> or a path in your home folder"
        )),
        None => Ok(r),
    }
}

/// Is setting this rubric asked (`widens`)? With no `home` it is: `set` looks again and can then find one. A rubric that does not parse does not rise, nor one over a damaged file: the
/// call is refused anyway.
pub fn rises(state: &Path, home: Option<&Path>, args: &Value) -> bool {
    if home.is_none() {
        return true;
    }
    let new = args.get("rubric").and_then(|v| parse_new(v, home).ok());
    let Some(new) = new else {
        return false;
    };
    active(state).is_ok_and(|old| widens(&old.rules, &new.rules))
}

/// `disk.rubric`: the rubric in force, in the file's form (copy it, edit it, `disk rubric set` it), and the kept
/// revisions.
pub fn show(state: &Path) -> Result<Value, String> {
    let r = active(state)?;
    let mut revs: Vec<u64> = std::fs::read_dir(revs_dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()?
                .strip_prefix("rev-")?
                .strip_suffix(".json")?
                .parse()
                .ok()
        })
        .collect();
    revs.sort_unstable();
    Ok(obj(vec![
        ("id", s(&r.id)),
        ("rubric", r.to_json()),
        (
            "revisions",
            arr(revs.into_iter().map(|n| json::n(n as f64)).collect()),
        ),
        ("file", s(&file(state).to_string_lossy())),
    ]))
}

/// `disk.rubric.set`: check the new rubric, keep the one in force as a revision, write the new one with the next
/// `rev`. Err: why it was refused (the rubric in force stays).
pub fn set(
    state: &Path,
    home: Option<&Path>,
    v: &Value,
    by: &str,
    at_ms: i64,
) -> Result<Rubric, String> {
    let mut r = parse_new(v, home)?;
    let old = active(state)?;
    std::fs::create_dir_all(revs_dir(state)).map_err(|e| e.to_string())?;
    if old.rev > 0 {
        crate::store::write_json(
            &revs_dir(state).join(format!("rev-{}.json", old.rev)),
            &old.to_json(),
            0o644,
        )
        .map_err(|e| format!("the revision in force could not be kept: {e}"))?;
    }
    r.rev = old.rev + 1;
    r.id = format!("rubric#{}", r.rev);
    r.at = bold_proto::time::fmt_ts(at_ms);
    r.by = by.to_string();
    crate::store::write_json(&file(state), &r.to_json(), 0o644).map_err(|e| e.to_string())?;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(age_days: u64) -> Candidate {
        Candidate {
            place: "p".into(),
            class: "build-output".into(),
            kind: "cargo".into(),
            path: "/h/git/app/target".into(),
            last_used: 1_000_000_000 - age_days * 86_400,
            ..Candidate::default()
        }
    }

    /// A dead target outranks a merely old one; the idle term is capped; size adds a little.
    #[test]
    fn dead_and_idle_rank_and_size_adds_little() {
        let now = 1_000_000_000;
        let b = builtin();
        let (old, _) = score(&cand(20), &b, now);
        let mut dead = cand(2);
        dead.orphan = Some("its branch is gone".into());
        let (d, terms) = score(&dead, &b, now);
        assert!(d > old, "{d} vs {old}");
        assert_eq!(terms.iter().find(|t| t.t == "dead").unwrap().points, 40.0);
        let (capped, _) = score(&cand(400), &b, now);
        assert_eq!(capped, 60.0);
        let mut big = cand(20);
        big.kb = Some(48_000_000);
        let (bb, _) = score(&big, &b, now);
        assert!(bb > old && bb - old < 33.0, "{bb} {old}");
    }

    /// The parser refuses an unknown key at every level, an empty `when`, a bad `then`; the built-in rubric's own
    /// form parses back to itself.
    #[test]
    fn the_parser_is_strict_and_the_builtin_round_trips() {
        let p = |t: &str| parse(&json::parse(t).unwrap());
        let mut back = p(&json::to_string(&builtin().to_json())).unwrap();
        back.id = BUILTIN_ID.into();
        back.based_on = String::new();
        back.by = "builtin".into();
        assert_eq!(back, builtin());
        assert!(p(r#"{"v":1,"colour":1}"#)
            .unwrap_err()
            .contains("unknown key colour"));
        assert!(p(r#"{"v":1,"weights":{"deadd":1}}"#)
            .unwrap_err()
            .contains("weights.deadd"));
        assert!(p(r#"{"v":1,"rules":[{"when":{},"then":"never"}]}"#)
            .unwrap_err()
            .contains("matches everything"));
        assert!(p(r#"{"v":1,"rules":[{"when":{"kind":"cargo"},"then":"delete"}]}"#).is_err());
        assert!(p(r#"{"v":1,"rules":[{"when":{"under":"../etc"},"then":"never"}]}"#).is_err());
        assert!(p(r#"{"v":2}"#).is_err());
        let r = p(r#"{"v":1,"rules":[{"when":{"under":"~/git/app","idle_days_min":3},"then":"never","why":"x"}]}"#).unwrap();
        let home = Path::new("/h");
        assert!(rule_for(&r, &cand(5), home, 1_000_000_000).is_some());
        assert!(
            rule_for(&r, &cand(1), home, 1_000_000_000).is_none(),
            "idle_days_min"
        );
        let mut elsewhere = cand(5);
        elsewhere.path = "/h/git/app2/target".into();
        assert!(
            rule_for(&r, &elsewhere, home, 1_000_000_000).is_none(),
            "a sibling is not under"
        );
    }

    /// A `never` or `propose` rule keeps its candidates from the automatic delete: to drop it, or to put an `auto` rule
    /// before it, is asked. To add one, to swap the two kinds or to drop an `auto` rule is free.
    #[test]
    fn a_change_that_weakens_a_protecting_rule_is_asked() {
        let state = std::env::temp_dir().join(format!("bh-rises-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let doc = |rules: &[&str]| {
            json::parse(&format!(r#"{{"v":1,"rules":[{}]}}"#, rules.join(","))).unwrap()
        };
        let never = r#"{"when":{"under":"git/app"},"then":"never","why":"kept warm"}"#;
        let auto = r#"{"when":{"class":"build-output"},"then":"auto"}"#;
        let reworded = r#"{"when":{"under":"git/app"},"then":"never","why":"other words"}"#;
        let propose = r#"{"when":{"under":"git/app"},"then":"propose"}"#;
        let more = r#"{"when":{"kind":"cargo"},"then":"never"}"#;
        let narrower = r#"{"when":{"under":"git/app","kind":"cargo"},"then":"never"}"#;
        let home = Some(Path::new("/h"));
        let asked = |old: &[&str], new: &[&str]| {
            set(&state, home, &doc(old), "person", 1).unwrap();
            rises(&state, home, &obj(vec![("rubric", doc(new))]))
        };
        assert!(asked(&[never, auto], &[auto]), "the never rule is gone");
        assert!(asked(&[never, auto], &[auto, never]), "auto is first now");
        assert!(asked(&[never], &[]), "the built-in clear wins apply again");
        assert!(asked(&[propose], &[]), "a propose rule protects too");
        assert!(asked(&[never], &[narrower]), "it covers less");
        assert!(asked(&[never], &[never, auto]), "a new auto rule");
        assert!(!asked(&[never, auto], &[never, auto]), "no change");
        assert!(
            !asked(&[never, auto], &[more, reworded, auto]),
            "more, and other words"
        );
        assert!(
            !asked(&[auto, never], &[never, auto]),
            "the rule covers more"
        );
        assert!(!asked(&[never, auto], &[propose]), "nothing goes by itself");
        assert!(!asked(&[], &[never]), "a new never rule");
        let same = obj(vec![("rubric", doc(&[]))]);
        assert!(rises(&state, None, &same), "no home folder is known");
        let _ = std::fs::remove_dir_all(&state);
    }

    /// `idle_days_min` is whole days: a fraction is refused, not cut to fewer days than the owner wrote.
    #[test]
    fn a_part_of_an_idle_day_is_refused() {
        let p = |d: &str| {
            let rule =
                format!(r#"{{"when":{{"kind":"cargo","idle_days_min":{d}}},"then":"auto"}}"#);
            parse(&json::parse(&format!(r#"{{"v":1,"rules":[{rule}]}}"#)).unwrap())
        };
        for d in ["0.9", "1.9"] {
            assert!(p(d).unwrap_err().contains("whole number"), "{d}");
        }
        assert_eq!(p("2").unwrap().rules[0].when.idle_days_min, Some(2));
    }

    /// `~` is the whole home folder. Another word after `~` names no folder: `set` refuses it, and a file that has one
    /// from before still reads, so the rules beside it stay in force.
    #[test]
    fn a_rule_for_the_whole_home_covers_it() {
        let doc = |u: &str| {
            let rule = format!(r#"{{"when":{{"under":"{u}"}},"then":"never"}}"#);
            json::parse(&format!(r#"{{"v":1,"rules":[{rule}]}}"#)).unwrap()
        };
        let home = Path::new("/h");
        for u in ["~", "~/", "~/git", "git", "/h/git", "/h", "/"] {
            let r = parse(&doc(u)).unwrap();
            assert!(rule_for(&r, &cand(5), home, 1_000_000_000).is_some(), "{u}");
        }
        let mut other = cand(5);
        other.path = "/h2/git/app/target".into();
        let r = parse(&doc("~")).unwrap();
        assert!(rule_for(&r, &other, home, 1_000_000_000).is_none());

        let state = std::env::temp_dir().join(format!("bh-under-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        for u in ["~git/app", "~//git/app", "/git/app", "/h2/git"] {
            let e = set(&state, Some(home), &doc(u), "person", 1).unwrap_err();
            assert!(e.contains("rules[0].when.under"), "{u}: {e}");
        }
        for u in ["~", "/h/git", "/h", "/"] {
            set(&state, Some(home), &doc(u), "person", 1).unwrap();
        }
        crate::store::write_json(&file(&state), &doc("~git/app"), 0o644).unwrap();
        assert_eq!(active(&state).unwrap().rules.len(), 1);
        let _ = std::fs::remove_dir_all(&state);
    }
}
