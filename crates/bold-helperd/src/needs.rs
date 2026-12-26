//! The needs list (R1.2, `docs/parts/needs.md`): what the owner needs from this Mac (backup, remote access, local models,
//! agents), who answers each one (`ours`: BoldOS installs and runs the tool; `yours`: the owner's own tool, which
//! BoldOS watches; `off`: nobody), and which tool. The list is `catalog/needs.json`, built into helperd. The facts come
//! from the detector modules (`verify_only` modules that run as the owner: `backup`, `tailnet`, `agents`). The answers
//! and the owner's preferences live in `<state>/decisions.json` (`prefs.rs`).
//!
//! `needs.set` is a swap: it installs the tool when the answer is `ours` (a catalogue app only), records the new
//! answer, runs the tool's check, and on a failed check puts the old answer back (and removes an app it installed).
//! R1 scope: `ours` exists only for a tool that is a catalogue app (Ollama). Claude Code, Codex and agent-deck update
//! themselves, so they are never `ours`: a pinned copy would fight their own updates.

use crate::answer::refuse;
use crate::manifest::Loaded;
use crate::modrun;
use crate::prefs;
use crate::Ctx;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode, VerifyLine};
use std::sync::OnceLock;

/// The list, as built into this binary.
const LIST: &str = include_str!("../../../catalog/needs.json");

#[derive(Clone, Debug)]
pub struct Tool {
    pub id: String,
    pub name: String,
    /// The detector line that says the owner's tool is there: `(module, check)`.
    pub detect: Option<(String, String)>,
    /// More lines of the detector module that must not be red for the tool to pass its check.
    pub checks: Vec<String>,
    /// The catalogue app that makes this tool `ours`, or None (then `ours` is refused).
    pub app: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Need {
    pub id: String,
    pub name: String,
    pub summary: String,
    /// Turning it off lowers the Mac's defences: `needs.set <need> off` is asked (Tier 2).
    pub defends: bool,
    pub tools: Vec<Tool>,
}

impl Need {
    pub fn tool(&self, id: &str) -> Option<&Tool> {
        self.tools.iter().find(|t| t.id == id)
    }
}

/// A got value that means "not there".
const ABSENT: [&str; 8] = [
    "absent", "none", "n/a", "no", "unset", "unknown", "missing", "",
];

fn plain_id(x: &str) -> bool {
    let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_';
    (1..=40).contains(&x.len()) && x.bytes().all(ok) && !x.starts_with('-')
}

fn keys_only(v: &Value, allowed: &[&str], what: &str) -> Result<(), String> {
    let kv = v.as_obj().ok_or(format!("{what}: not an object"))?;
    match kv.iter().find(|(k, _)| !allowed.contains(&k.as_str())) {
        Some((k, _)) => Err(format!("{what}: unknown key '{k}'")),
        None => Ok(()),
    }
}

fn text(v: &Value, k: &str, what: &str) -> Result<String, String> {
    v.str_of(k).ok_or(format!("{what}: '{k}' must be a string"))
}

fn id_of(v: &Value, what: &str) -> Result<String, String> {
    let id = text(v, "id", what)?;
    if plain_id(&id) {
        Ok(id)
    } else {
        Err(format!("{what}: bad id '{id}'"))
    }
}

fn parse_tool(v: &Value, need: &str) -> Result<Tool, String> {
    let what = format!("need {need}, a tool");
    keys_only(v, &["id", "name", "detect", "checks", "app"], &what)?;
    let id = id_of(v, &what)?;
    let what = format!("need {need}, tool {id}");
    let detect = match v.field("detect") {
        None => None,
        Some(d) => {
            keys_only(d, &["module", "check"], &what)?;
            let (m, c) = (text(d, "module", &what)?, text(d, "check", &what)?);
            if !plain_id(&m) || !plain_id(&c) {
                return Err(format!("{what}: bad detect"));
            }
            Some((m, c))
        }
    };
    let checks = match v.field("checks") {
        None => Vec::new(),
        Some(a) => a
            .as_arr()
            .ok_or(format!("{what}: checks must be a list"))?
            .iter()
            .map(|c| c.as_str().filter(|c| plain_id(c)).map(String::from))
            .collect::<Option<Vec<_>>>()
            .ok_or(format!("{what}: bad check name"))?,
    };
    let app = v.str_of("app");
    if app.as_deref().is_some_and(|a| !plain_id(a)) {
        return Err(format!("{what}: bad app id"));
    }
    if detect.is_none() && app.is_none() {
        return Err(format!("{what}: needs a detect or an app"));
    }
    Ok(Tool {
        id,
        name: text(v, "name", &what)?,
        detect,
        checks,
        app,
    })
}

/// Parse a needs list strictly: known keys only, plain ids, no id twice.
pub fn parse(src: &str) -> Result<Vec<Need>, String> {
    let v = json::parse(src)?;
    keys_only(&v, &["format", "needs"], "needs.json")?;
    if v.get("format").and_then(Value::as_i64) != Some(1) {
        return Err("needs.json: format must be 1".into());
    }
    let mut out: Vec<Need> = Vec::new();
    for n in v
        .get("needs")
        .and_then(Value::as_arr)
        .ok_or("needs.json: needs must be a list")?
    {
        keys_only(n, &["id", "name", "summary", "defends", "tools"], "a need")?;
        let id = id_of(n, "a need")?;
        let what = format!("need {id}");
        let mut tools: Vec<Tool> = Vec::new();
        for t in n
            .get("tools")
            .and_then(Value::as_arr)
            .ok_or(format!("{what}: tools must be a list"))?
        {
            let t = parse_tool(t, &id)?;
            if tools.iter().any(|x| x.id == t.id) {
                return Err(format!("{what}: tool {} twice", t.id));
            }
            tools.push(t);
        }
        if out.iter().any(|x| x.id == id) {
            return Err(format!("{what}: twice"));
        }
        out.push(Need {
            name: text(n, "name", &what)?,
            summary: text(n, "summary", &what)?,
            defends: n
                .get("defends")
                .and_then(Value::as_bool)
                .ok_or(format!("{what}: defends must be true or false"))?,
            id,
            tools,
        });
    }
    Ok(out)
}

/// The built-in list. A bad list is a build error caught by the test `the_list_parses_and_names_real_detectors`.
pub fn list() -> &'static [Need] {
    static L: OnceLock<Vec<Need>> = OnceLock::new();
    L.get_or_init(|| parse(LIST).unwrap_or_default())
}

pub fn find(id: &str) -> Option<&'static Need> {
    list().iter().find(|n| n.id == id)
}

// ── facts ───────────────────────────────────────────────────────────────────────────────────────

/// Run each detector module the needs name, once. A module that is not in this release, or does not apply to the
/// preset, gives one line that says so.
fn detect(ctx: &Ctx, loaded: &Loaded, preset: &str, tools: &[&Tool]) -> Vec<VerifyLine> {
    let mut mods: Vec<&str> = Vec::new();
    for t in tools {
        if let Some((m, _)) = &t.detect {
            if !mods.contains(&m.as_str()) {
                mods.push(m);
            }
        }
    }
    let mut lines = Vec::new();
    for name in mods {
        match loaded
            .modules
            .iter()
            .find(|m| m.name == name && m.applies(&ctx.cfg.state, preset, std::env::consts::OS))
        {
            Some(m) => lines.extend(modrun::verify(&ctx.cfg, m, preset)),
            None => lines.push(VerifyLine {
                module: name.to_string(),
                check: "detector".into(),
                want: "info".into(),
                got: "missing".into(),
                ok: true,
                detail:
                    "this detector module is not in this release, or does not apply to this preset"
                        .into(),
                ..Default::default()
            }),
        }
    }
    lines
}

/// The detector lines of one tool: its detect line, its other checks, and a missing detector's line.
fn tool_lines<'a>(t: &Tool, lines: &'a [VerifyLine]) -> Vec<&'a VerifyLine> {
    let Some((m, c)) = &t.detect else {
        return Vec::new();
    };
    lines
        .iter()
        .filter(|l| {
            &l.module == m
                && (&l.check == c || l.check == "detector" || t.checks.contains(&l.check))
        })
        .collect()
}

/// Is the owner's tool there? None when its detector gave no line.
fn detected(t: &Tool, lines: &[VerifyLine]) -> Option<bool> {
    let (m, c) = t.detect.as_ref()?;
    lines
        .iter()
        .find(|l| &l.module == m && &l.check == c)
        .map(|l| !ABSENT.contains(&l.got.as_str()))
}

/// The tool's check after a swap. `yours`: detected, and none of its lines red. `ours`: at least one app line, and
/// none red.
fn check_ok(t: &Tool, ours: bool, lines: &[VerifyLine]) -> Result<(), String> {
    if let Some(l) = lines.iter().find(|l| l.failed()) {
        return Err(format!(
            "{}/{}: want {}, got {}",
            l.module, l.check, l.want, l.got
        ));
    }
    if ours {
        return if lines.is_empty() {
            Err(format!(
                "no check line for the app {}",
                t.app.as_deref().unwrap_or("?")
            ))
        } else {
            Ok(())
        };
    }
    match detected(t, lines) {
        Some(true) => Ok(()),
        Some(false) => Err(format!("{} is not detected on this Mac", t.name)),
        None => Err(format!("the detector for {} gave no answer", t.name)),
    }
}

/// The answer recorded for a need, or the default: a detected tool is `yours` (BoldOS watches it, never pins it);
/// else a tool BoldOS installed is `ours`; else `off`.
fn answer_of(ctx: &Ctx, d: &Value, n: &Need, lines: &[VerifyLine]) -> Value {
    if let Some(r) = d.get("needs").and_then(|m| m.get(&n.id)) {
        let mut r = r.clone();
        r.set("source", s("recorded"));
        return r;
    }
    let (answer, tool) = if let Some(t) = n.tools.iter().find(|t| detected(t, lines) == Some(true))
    {
        ("yours", Some(t.id.clone()))
    } else if let Some(t) = n.tools.iter().find(|t| {
        t.app
            .as_deref()
            .is_some_and(|a| crate::appfiles::receipt(&ctx.cfg, a).is_some())
    }) {
        ("ours", Some(t.id.clone()))
    } else {
        ("off", None)
    };
    obj(vec![
        ("answer", s(answer)),
        ("tool", json::opt_s(&tool)),
        ("source", s("default")),
    ])
}

fn answers_of(t: &Tool) -> Value {
    let mut a = Vec::new();
    if t.app.is_some() {
        a.push(s("ours"));
    }
    if t.detect.is_some() {
        a.push(s("yours"));
    }
    arr(a)
}

/// `needs [need]`: each need, its answer, its tools and the detector facts.
pub fn show(
    ctx: &Ctx,
    loaded: &Loaded,
    preset: &str,
    only: Option<String>,
) -> (ExitCode, Envelope) {
    let chosen: Vec<&Need> = list()
        .iter()
        .filter(|n| only.as_ref().is_none_or(|o| &n.id == o))
        .collect();
    if chosen.is_empty() {
        return refuse(
            "needs",
            ExitCode::Usage,
            "unknown need",
            Some("boldos needs"),
        );
    }
    let tools: Vec<&Tool> = chosen.iter().flat_map(|n| &n.tools).collect();
    let lines = detect(ctx, loaded, preset, &tools);
    let d = prefs::read(&ctx.cfg.state);
    let needs = chosen.iter().map(|n| {
        let mut v = obj(vec![
            ("id", s(&n.id)),
            ("name", s(&n.name)),
            ("summary", s(&n.summary)),
            ("defends", b(n.defends)),
        ]);
        let a = answer_of(ctx, &d, n, &lines);
        for k in ["answer", "tool", "source", "at"] {
            if let Some(x) = a.get(k) {
                v.set(k, x.clone());
            }
        }
        let tools = n.tools.iter().map(|t| {
            obj(vec![
                ("id", s(&t.id)),
                ("name", s(&t.name)),
                ("answers", answers_of(t)),
                ("detected", detected(t, &lines).map_or(json::Null, b)),
                ("app", json::opt_s(&t.app)),
                (
                    "facts",
                    arr(tool_lines(t, &lines).iter().map(|l| l.to_json()).collect()),
                ),
            ])
        });
        v.set("tools", arr(tools.collect()));
        v
    });
    let mut e = Envelope::new("needs", true);
    e.data = Some(obj(vec![("needs", arr(needs.collect()))]));
    e.next = vec!["boldos needs set <need> ours|yours|off [tool]".to_string()];
    (ExitCode::Ok, e)
}

// ── the swap ────────────────────────────────────────────────────────────────────────────────────

/// What a swap acts on. The real one is helperd's state and apps; the test's is a fake.
pub trait Host {
    fn record(&self, need: &str) -> Option<Value>;
    fn write(&mut self, need: &str, rec: Option<&Value>) -> Result<(), String>;
    fn installed(&self, app: &str) -> bool;
    fn install(&mut self, app: &str) -> Result<(), String>;
    fn remove(&mut self, app: &str) -> Result<(), String>;
    /// The tool's check lines after the move (`ours`: the app's lines; `yours`: the detector's).
    fn check(&mut self, t: &Tool, ours: bool) -> Vec<VerifyLine>;
}

#[derive(Debug, PartialEq)]
pub enum Swap {
    /// The need already had this answer and tool, and the app of `ours` is installed.
    Same,
    Moved(Vec<VerifyLine>),
    /// The check failed, or the answer was not recorded and the app that the swap installed did not go again: the old
    /// answer is back, and an app the swap installed is removed (`undo` lists what did not go back).
    RolledBack {
        why: String,
        lines: Vec<VerifyLine>,
        undo: Vec<String>,
    },
    /// Nothing changed (the install failed, or the record could not be written).
    Failed(String),
}

/// Move `need` to `answer` with `tool` (None for `off`).
pub fn swap(h: &mut impl Host, need: &Need, answer: &str, tool: Option<&Tool>, at: &str) -> Swap {
    let old = h.record(&need.id);
    let tool_id = tool.map(|t| t.id.clone());
    let same = old.as_ref().is_some_and(|o| {
        o.str_of("answer").as_deref() == Some(answer) && o.str_of("tool") == tool_id
    });
    // The app that `ours` needs and that is not there.
    let missing = tool
        .filter(|_| answer == "ours")
        .and_then(|t| t.app.clone())
        .filter(|app| !h.installed(app));
    if same && missing.is_none() {
        return Swap::Same;
    }
    let rec = obj(vec![
        ("answer", s(answer)),
        ("tool", json::opt_s(&tool_id)),
        ("at", s(at)),
    ]);
    let Some(t) = tool else {
        return match h.write(&need.id, Some(&rec)) {
            Ok(()) => Swap::Moved(Vec::new()),
            Err(e) => Swap::Failed(e),
        };
    };
    let ours = answer == "ours";
    if let Some(app) = &missing {
        if let Err(e) = h.install(app) {
            return Swap::Failed(format!("the install of {app} failed: {e}"));
        }
    }
    let mut undo = Vec::new();
    if let Err(e) = h.write(&need.id, Some(&rec)) {
        if let Some(app) = &missing {
            note(&mut undo, "remove the app it installed", h.remove(app));
        }
        if undo.is_empty() {
            return Swap::Failed(e);
        }
        return Swap::RolledBack {
            why: e,
            lines: Vec::new(),
            undo,
        };
    }
    let lines = h.check(t, ours);
    match check_ok(t, ours, &lines) {
        Ok(()) => Swap::Moved(lines),
        Err(why) => {
            let why = format!("the new tool failed its check ({why})");
            note(
                &mut undo,
                "put the old answer back",
                h.write(&need.id, old.as_ref()),
            );
            if let Some(app) = &missing {
                note(&mut undo, "remove the app it installed", h.remove(app));
            }
            Swap::RolledBack { why, lines, undo }
        }
    }
}

fn note(undo: &mut Vec<String>, what: &str, r: Result<(), String>) {
    if let Err(e) = r {
        undo.push(format!("{what}: {e}"));
    }
}

/// What a swap that was undone says: why, and what did not go back.
fn undone(why: &str, undo: &[String]) -> String {
    if undo.is_empty() {
        format!("{why}; the old answer is back")
    } else {
        format!("{why}; the undo failed too: {}", undo.join("; "))
    }
}

/// helperd's own state and apps, inside the `needs.set` job (`txn`).
struct Real<'a> {
    ctx: &'a Ctx,
    loaded: &'a Loaded,
    preset: &'a str,
    txn: &'a str,
}

impl Host for Real<'_> {
    fn record(&self, need: &str) -> Option<Value> {
        prefs::read(&self.ctx.cfg.state)
            .get("needs")
            .and_then(|m| m.get(need))
            .cloned()
    }
    fn write(&mut self, need: &str, rec: Option<&Value>) -> Result<(), String> {
        prefs::update(&self.ctx.cfg.state, |d| {
            prefs::set_in(d, "needs", need, rec.cloned())
        })
        .map_err(|e| format!("decisions.json not written: {e}"))
    }
    fn installed(&self, app: &str) -> bool {
        crate::appfiles::receipt(&self.ctx.cfg, app).is_some()
    }
    fn install(&mut self, app: &str) -> Result<(), String> {
        // No person stands behind a need's install: an app that asks for the owner's session is refused here, and
        // its answer names `sudo boldos app install <id>`.
        let (c, e) = crate::apps::install(self.ctx, app, self.txn, crate::apps::Behind::default());
        if c == ExitCode::Ok {
            Ok(())
        } else {
            Err(e.error.unwrap_or_else(|| format!("exit {}", c.code())))
        }
    }
    fn remove(&mut self, app: &str) -> Result<(), String> {
        let (c, e) = crate::apps::remove(self.ctx, app, false, self.txn);
        if c == ExitCode::Ok {
            Ok(())
        } else {
            Err(e.error.unwrap_or_else(|| format!("exit {}", c.code())))
        }
    }
    fn check(&mut self, t: &Tool, ours: bool) -> Vec<VerifyLine> {
        if ours {
            let app = t.app.as_deref().unwrap_or_default();
            let mine = |c: &str| {
                c.split_once('.').is_some_and(|(_, id)| {
                    id == app || id.strip_prefix(app).is_some_and(|r| r.starts_with('-'))
                })
            };
            return crate::applines::verify_lines(&self.ctx.cfg)
                .into_iter()
                .filter(|l| mine(&l.check))
                .collect();
        }
        let lines = detect(self.ctx, self.loaded, self.preset, &[t]);
        tool_lines(t, &lines).into_iter().cloned().collect()
    }
}

/// The app a `needs.set` would install, for its lock (`Scope::Global(Some(app))`).
pub fn lock_app(need: &str, answer: &str, tool: Option<&str>) -> Option<String> {
    if answer != "ours" {
        return None;
    }
    let n = find(need)?;
    match tool {
        Some(id) => n.tool(id)?.app.clone(),
        None => n.tools.iter().find_map(|t| t.app.clone()),
    }
}

/// The tool a `needs.set` moves to, or the reason it cannot.
fn resolve<'a>(
    ctx: &Ctx,
    loaded: &Loaded,
    preset: &str,
    n: &'a Need,
    answer: &str,
    tool: Option<&str>,
) -> Result<Option<&'a Tool>, String> {
    let named = match tool {
        Some(id) => Some(n.tool(id).ok_or(format!(
            "{id} is not a tool of {} (boldos needs {})",
            n.id, n.id
        ))?),
        None => None,
    };
    match answer {
        "off" if named.is_some() => Err("off takes no tool".into()),
        "off" => Ok(None),
        "yours" => match named {
            Some(t) if t.detect.is_none() => Err(format!(
                "BoldOS has no detector for {}, so it cannot be yours yet",
                t.name
            )),
            Some(t) => Ok(Some(t)),
            None => {
                let tools: Vec<&Tool> = n.tools.iter().collect();
                let lines = detect(ctx, loaded, preset, &tools);
                n.tools
                    .iter()
                    .find(|t| detected(t, &lines) == Some(true))
                    .map(Some)
                    .ok_or(format!(
                        "no {} tool is detected on this Mac: install one, or name it (boldos needs {})",
                        n.name, n.id
                    ))
            }
        },
        _ => {
            let t = match named {
                Some(t) => t,
                None => n.tools.iter().find(|t| t.app.is_some()).ok_or_else(|| {
                    format!(
                        "BoldOS cannot install a {} tool in this release: answer yours or off",
                        n.name
                    )
                })?,
            };
            if t.app.is_none() {
                let why = if n.id == "agents" {
                    " It updates itself, so BoldOS watches it and never pins it: answer yours."
                } else {
                    " Answer yours (your own copy) or off."
                };
                return Err(format!(
                    "BoldOS cannot install {} in this release.{why}",
                    t.name
                ));
            }
            Ok(Some(t))
        }
    }
}

/// `needs.set <need> <answer> [tool]` inside its job: the swap, and what it did.
pub fn set(
    ctx: &Ctx,
    loaded: &Loaded,
    preset: &str,
    need: &str,
    answer: &str,
    tool: Option<&str>,
    txn: &str,
) -> (ExitCode, Envelope) {
    let verb = "needs.set";
    let Some(n) = find(need) else {
        return refuse(verb, ExitCode::Usage, "unknown need", Some("boldos needs"));
    };
    let t = match resolve(ctx, loaded, preset, n, answer, tool) {
        Ok(t) => t,
        Err(why) => return refuse(verb, ExitCode::Usage, &why, Some("boldos needs --json")),
    };
    let mut host = Real {
        ctx,
        loaded,
        preset,
        txn,
    };
    let before = host.record(&n.id);
    let tool_id = t.map(|t| t.id.clone());
    let mut data = obj(vec![
        ("need", s(&n.id)),
        ("answer", s(answer)),
        ("tool", json::opt_s(&tool_id)),
        ("before", before.clone().unwrap_or(json::Null)),
    ]);
    let r = swap(&mut host, n, answer, t, &fmt_ts(now_ms()));
    let (code, mut e) = match r {
        Swap::Same => {
            data.set("outcome", s("same"));
            (ExitCode::Ok, Envelope::new(verb, true))
        }
        Swap::Moved(lines) => {
            data.set("outcome", s("moved"));
            let mut e = Envelope::new(verb, true);
            e.changed = true;
            e.checks = lines;
            // The old tool stays: BoldOS never removes an app as a side effect of a move.
            let old_app = before
                .as_ref()
                .filter(|o| o.str_of("answer").as_deref() == Some("ours") && answer != "ours")
                .and_then(|o| o.str_of("tool"))
                .and_then(|id| n.tool(&id))
                .and_then(|t| t.app.clone());
            if let Some(app) = old_app {
                e.next.push(format!("boldos app remove {app}"));
            }
            (ExitCode::Ok, e)
        }
        Swap::RolledBack { why, lines, undo } => {
            data.set(
                "outcome",
                s(if undo.is_empty() {
                    "rolled_back"
                } else {
                    "partial"
                }),
            );
            if !undo.is_empty() {
                data.set("undo_problems", arr(undo.iter().map(|u| s(u)).collect()));
            }
            let (c, mut e) = refuse(
                verb,
                ExitCode::VerifyFailed,
                &undone(&why, &undo),
                Some("boldos needs --json"),
            );
            e.checks = lines;
            (c, e)
        }
        Swap::Failed(why) => {
            data.set("outcome", s("failed"));
            refuse(
                verb,
                ExitCode::VerifyFailed,
                &format!("nothing changed: {why}"),
                None,
            )
        }
    };
    e.data = Some(data);
    if e.next.is_empty() {
        e.next.push(format!("boldos needs {}", n.id));
    }
    (code, e)
}

/// Does this call rise to Tier 2? `needs.set <need> off` for a need that defends the Mac (unless it is already off),
/// and a `prefs.set` that makes BoldOS ask less or open more (floor rule 3). A bad argument does not rise here: the
/// handler refuses it.
pub fn rises(ctx: &Ctx, verb: &str, args: &Value) -> bool {
    let d = prefs::read(&ctx.cfg.state);
    match verb {
        "needs.set" => {
            let need = args.str_of("need").unwrap_or_default();
            let off = args.str_of("answer").as_deref() == Some("off");
            let already = d
                .get("needs")
                .and_then(|m| m.get(&need))
                .and_then(|r| r.str_of("answer"))
                .as_deref()
                == Some("off");
            off && !already && find(&need).is_some_and(|n| n.defends)
        }
        "prefs.set" => {
            let Some(p) = prefs::spec(&args.str_of("pref").unwrap_or_default()) else {
                return false;
            };
            let v = args.str_of("value").unwrap_or_default();
            prefs::check_value(&p, &v).is_ok() && prefs::relaxes(&p, &prefs::value(&d, &p), &v)
        }
        _ => false,
    }
}

fn pref_json(d: &Value, p: &prefs::Spec) -> Value {
    let v = prefs::value(d, p);
    let def = prefs::default_in(d, p);
    let mut o = obj(vec![
        ("id", s(&p.id)),
        ("value", s(&v)),
        ("default", s(def)),
        ("source", s(if v == def { "default" } else { "yours" })),
    ]);
    match p.kind {
        prefs::Kind::Choice(list) => o.set("values", arr(list.iter().map(|x| s(x)).collect())),
        prefs::Kind::Switch => o.set("values", arr(prefs::SWITCH.iter().map(|x| s(x)).collect())),
        prefs::Kind::Text(_) => o.set("values", arr(vec![s(prefs::AUTO)])),
        prefs::Kind::Days(lo, hi) => {
            o.set("range", arr(vec![json::n(lo as f64), json::n(hi as f64)]))
        }
        prefs::Kind::Auto { lo, hi, .. } => {
            o.set("values", arr(vec![s(prefs::AUTO)]));
            o.set("range", arr(vec![json::n(lo as f64), json::n(hi as f64)]));
        }
    }
    if let Some(at) = d.get("prefs_at").and_then(|m| m.str_of(&p.id)) {
        o.set("at", s(&at));
    }
    o.set("doc", s(p.doc));
    o
}

/// `prefs [pref]`: each preference, its value, where the value comes from, and what the ask level asks about:
/// `data.ask` is `{"level","asks"}`.
pub fn prefs_show(ctx: &Ctx, only: Option<String>) -> (ExitCode, Envelope) {
    let d = prefs::read(&ctx.cfg.state);
    let list: Vec<prefs::Spec> = match &only {
        Some(id) => match prefs::spec(id) {
            Some(p) => vec![p],
            None => {
                return refuse(
                    "prefs",
                    ExitCode::Usage,
                    "unknown preference",
                    Some("boldos prefs"),
                )
            }
        },
        None => prefs::all(&d),
    };
    let level = prefs::ask_level(&ctx.cfg.state);
    let asks: Vec<Value> = crate::policy::ASK_DEFAULT
        .iter()
        .filter(|c| crate::policy::asks(&level, c))
        .map(|c| s(c))
        .collect();
    let mut e = Envelope::new("prefs", true);
    e.data = Some(obj(vec![
        (
            "prefs",
            arr(list.iter().map(|p| pref_json(&d, p)).collect()),
        ),
        ("ask", obj(vec![("level", s(&level)), ("asks", arr(asks))])),
    ]));
    e.next = vec!["boldos prefs set <pref> <value>".to_string()];
    (ExitCode::Ok, e)
}

/// `prefs.set <pref> <value>` inside its job. The tier was already raised when the change relaxes (`rises`).
pub fn prefs_set(ctx: &Ctx, pref: &str, value: &str) -> (ExitCode, Envelope) {
    let verb = "prefs.set";
    let Some(p) = prefs::spec(pref) else {
        return refuse(
            verb,
            ExitCode::Usage,
            "unknown preference",
            Some("boldos prefs"),
        );
    };
    if let Err(why) = prefs::check_value(&p, value) {
        return refuse(verb, ExitCode::Usage, &why, Some("boldos prefs --json"));
    }
    let def = prefs::default_in(&prefs::read(&ctx.cfg.state), &p);
    match prefs::set(&ctx.cfg.state, &p, value, &fmt_ts(now_ms())) {
        Ok(was) => {
            let mut e = Envelope::new(verb, true);
            e.changed = was != value;
            e.data = Some(obj(vec![
                ("pref", s(&p.id)),
                ("value", s(value)),
                ("was", s(&was)),
                ("default", s(def)),
            ]));
            e.next = vec!["boldos verify --json".to_string()];
            (ExitCode::Ok, e)
        }
        Err(err) => refuse(
            verb,
            ExitCode::Internal,
            &format!("decisions.json not written: {err}"),
            None,
        ),
    }
}

/// `verify`: each preference that differs from the default, and each recorded needs answer, as "your choice".
/// Info lines only: a choice is never a failure.
pub fn verify_lines(cfg: &crate::Config) -> Vec<VerifyLine> {
    let mut lines = prefs::verify_lines(&cfg.state);
    let d = prefs::read(&cfg.state);
    if let Some(kv) = d.get("needs").and_then(Value::as_obj) {
        for (need, r) in kv {
            let answer = r.str_of("answer").unwrap_or_default();
            let got = match r.str_of("tool") {
                Some(t) => format!("{answer} ({t})"),
                None => answer,
            };
            lines.push(VerifyLine {
                module: "needs".into(),
                check: need.clone(),
                want: "info".into(),
                got,
                ok: true,
                detail: format!(
                    "your choice, recorded {}",
                    r.str_of("at").unwrap_or_else(|| "earlier".into())
                ),
                ..Default::default()
            });
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_parses_and_names_real_detectors() {
        let l = parse(LIST).unwrap();
        assert_eq!(l.len(), list().len());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules");
        for t in l.iter().flat_map(|n| &n.tools) {
            if let Some((m, c)) = &t.detect {
                let v = std::fs::read_to_string(root.join(m).join("verify.sh"))
                    .unwrap_or_else(|e| panic!("{}: module {m}: {e}", t.id));
                assert!(
                    v.contains(c.as_str()),
                    "{}: {m}/verify.sh never names {c}",
                    t.id
                );
            }
        }
        assert!(parse(&LIST.replace("\"defends\"", "\"defend\"")).is_err());
        let agents = find("agents").unwrap();
        assert!(
            agents.tools.iter().all(|t| t.app.is_none()),
            "agent tools are never ours"
        );
    }

    struct Fake {
        rec: Option<Value>,
        apps: Vec<String>,
        check_red: bool,
        log: Vec<String>,
        /// The writes from now on fail, and so does every remove.
        broken: bool,
    }

    impl Host for Fake {
        fn record(&self, _: &str) -> Option<Value> {
            self.rec.clone()
        }
        fn write(&mut self, _: &str, rec: Option<&Value>) -> Result<(), String> {
            if self.broken {
                return Err("disk full".into());
            }
            self.rec = rec.cloned();
            Ok(())
        }
        fn installed(&self, app: &str) -> bool {
            self.apps.iter().any(|a| a == app)
        }
        fn install(&mut self, app: &str) -> Result<(), String> {
            self.log.push(format!("install {app}"));
            self.apps.push(app.into());
            Ok(())
        }
        fn remove(&mut self, app: &str) -> Result<(), String> {
            self.log.push(format!("remove {app}"));
            if self.broken {
                return Err("busy".into());
            }
            self.apps.retain(|a| a != app);
            Ok(())
        }
        fn check(&mut self, _: &Tool, _: bool) -> Vec<VerifyLine> {
            vec![VerifyLine {
                module: "apps".into(),
                check: "row.ollama".into(),
                want: "running".into(),
                got: if self.check_red { "exited" } else { "running" }.into(),
                ok: !self.check_red,
                detail: String::new(),
                ..Default::default()
            }]
        }
    }

    /// The swap installs, moves the need, runs the check; a red check puts the old answer back and removes the app
    /// it installed. A green one keeps both.
    #[test]
    fn a_swap_rolls_back_when_the_new_tool_fails_its_check() {
        let n = find("local-models").unwrap();
        let t = n.tool("ollama").unwrap();
        let old = obj(vec![("answer", s("off")), ("tool", json::Null)]);
        let mut h = Fake {
            rec: Some(old.clone()),
            apps: vec![],
            check_red: true,
            log: vec![],
            broken: false,
        };
        match swap(&mut h, n, "ours", Some(t), "t") {
            Swap::RolledBack { undo, .. } => assert!(undo.is_empty()),
            other => panic!("{other:?}"),
        }
        assert_eq!(h.rec, Some(old), "the old answer is back");
        assert_eq!(h.log, ["install ollama", "remove ollama"]);
        assert!(h.apps.is_empty());

        // An app that was there before the swap stays after a failed check.
        h.apps = vec!["ollama".into()];
        h.log.clear();
        assert!(matches!(
            swap(&mut h, n, "ours", Some(t), "t"),
            Swap::RolledBack { .. }
        ));
        assert!(h.log.is_empty() && h.apps == ["ollama"]);

        h.check_red = false;
        h.apps.clear();
        assert!(matches!(
            swap(&mut h, n, "ours", Some(t), "t"),
            Swap::Moved(_)
        ));
        assert_eq!(
            h.rec.as_ref().and_then(|r| r.str_of("answer")).as_deref(),
            Some("ours")
        );
        assert_eq!(h.apps, ["ollama"]);
        assert_eq!(swap(&mut h, n, "ours", Some(t), "t"), Swap::Same);
        // The app was removed since: the same answer installs it again.
        h.apps.clear();
        assert!(matches!(
            swap(&mut h, n, "ours", Some(t), "t"),
            Swap::Moved(_)
        ));
        assert_eq!(h.apps, ["ollama"]);
    }

    /// The record fails after the install. The app is removed again: nothing changed. When that fails too, the app is
    /// there, so the swap is not "nothing changed".
    #[test]
    fn a_swap_that_leaves_its_app_behind_says_so() {
        let n = find("local-models").unwrap();
        let t = n.tool("ollama").unwrap();
        let mut h = Fake {
            rec: None,
            apps: vec![],
            check_red: false,
            log: vec![],
            broken: true,
        };
        match swap(&mut h, n, "ours", Some(t), "t") {
            Swap::RolledBack { why, undo, .. } => {
                assert!(why.contains("disk full"), "{why}");
                assert_eq!(undo, ["remove the app it installed: busy"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(h.apps, ["ollama"]);
        // The app was there before: nothing was installed and nothing is left behind.
        assert!(matches!(
            swap(&mut h, n, "ours", Some(t), "t"),
            Swap::Failed(_)
        ));
    }

    #[test]
    fn the_old_answer_is_back_only_when_the_undo_worked() {
        let good = undone("the check is red", &[]);
        assert_eq!(good, "the check is red; the old answer is back");
        let bad = undone(
            "the check is red",
            &["put the old answer back: disk full".into()],
        );
        assert!(!bad.contains("is back"), "{bad}");
        assert!(bad.contains("put the old answer back: disk full"), "{bad}");
    }

    /// Floor rule 3 through the whole call path: a `prefs.set` that makes BoldOS ask less (a wider delete rule) or
    /// open more (Remote Login back on) needs a human factor (exit 3, nothing written); the narrowing one is free.
    #[test]
    fn a_relaxing_prefs_set_is_the_high_tier() {
        let root = std::env::temp_dir().join(format!("bneeds{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["approvals", "jobs"] {
            std::fs::create_dir_all(root.join("state").join(d)).unwrap();
        }
        let mut cfg = crate::Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        let ctx = Ctx::open(cfg).unwrap();
        let call = |pref: &str, value: &str| {
            let req = bold_proto::Request {
                id: "r".into(),
                verb: "prefs.set".into(),
                args: obj(vec![("pref", s(pref)), ("value", s(value))]),
                plan: None,
                caller: bold_proto::envelope::Caller::Mcp,
                tty: false,
                passphrase: None,
                delegate: None,
            };
            let peer = crate::policy::Peer {
                uid: 501,
                class: crate::policy::Class::Owner,
                accepted: std::time::Instant::now(),
            };
            {
                crate::dispatch::handle(&ctx, peer, &req).exit
            }
        };
        let value =
            |id: &str| prefs::value(&prefs::read(&root.join("state")), &prefs::spec(id).unwrap());
        assert_eq!(call("cleanup.vm-disk", "free"), ExitCode::NeedsHuman);
        assert_eq!(value("cleanup.vm-disk"), "ask", "nothing written");
        assert_eq!(
            call("remote-login", "unmanaged"),
            ExitCode::Ok,
            "narrowing is free"
        );
        assert_eq!(value("remote-login"), "unmanaged");
        assert_eq!(
            call("remote-login", "on"),
            ExitCode::NeedsHuman,
            "opening the door again is asked"
        );
        assert_eq!(call("cleanup.caches", "ask"), ExitCode::Ok);
        assert_eq!(
            call("backup-stale-days", "30"),
            ExitCode::Ok,
            "a threshold is free"
        );
        assert_eq!(call("backup-stale-days", "0"), ExitCode::Usage);
        let _ = std::fs::remove_dir_all(root);
    }
}
