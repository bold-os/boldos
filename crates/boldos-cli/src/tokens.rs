//! `boldos tokens` (`docs/parts/tokens.md`): token use across models and Macs, from the files the agents already write.
//! Opt-in (`boldos prefs set module.tokens on`). It runs as the caller (the owner), never root and never through
//! helperd: the transcripts are the owner's files.
//!
//! - `tokens` shows the store (a CLI-local verb, so `boldos mcp` has it as a read tool). It never scans.
//! - `tokens scan` reads new bytes of each transcript, within a time and size budget, and appends counted calls.
//! - `tokens export FILE` writes this Mac's rows; `tokens import FILE` merges another Mac's export.
//!
//! The rules that keep the numbers right (learned on the author's own tracker, and checked on the owner's Mac):
//! - Claude Code writes one line per content block, and each line repeats the usage so far. A call is counted once,
//!   by message id and request id, with the largest value of each counter (never a sum, never `sessionId`).
//! - Subagent transcripts live in subfolders: the walk is recursive.
//! - A cache write is split into its 5-minute and 1-hour parts; they have different prices.
//! - Claude Code's `cost-state` lines repeat the same calls as running totals. They are never counted.
//! - A price exists only for an exact model id. An unknown model costs "unknown", never $0.
//!
//! The store holds counts and short ids only: time, machine, source, model, session id, project folder name (the
//! base name only), and the five counters. No prompt, response, tool output or path is ever stored.

use crate::child::fail;
use crate::dirs;
use crate::helper::{self, Helper};
use bold_proto::json::{self, arr, n, obj, s, Value};
use bold_proto::{Envelope, ExitCode};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The price table, compiled in (`catalog/token-prices.json`): no network fetch.
pub const PRICES_JSON: &str = include_str!("../../../catalog/token-prices.json");
/// The preference that turns the module on.
pub const PREF: &str = "module.tokens";
/// The first line of an export file.
const EXPORT_FORMAT: &str = "boldos-tokens-export";
/// The default window of `boldos tokens`.
pub const DEFAULT_SINCE_S: i64 = 7 * 86_400;
/// The default budget of one scan: this many seconds, and this many MB read.
const BUDGET_S: u64 = 20;
const BUDGET_MB: u64 = 1024;
/// The longest id field kept (model, session, project, machine).
const ID_MAX: usize = 80;
/// The `--by` values.
pub const BY: [&str; 5] = ["model", "machine", "source", "project", "day"];

const USAGE: &str = "usage: boldos tokens [--since 7d] [--by model|machine|source|project|day] [--json] | \
                     boldos tokens scan [--budget 20s] [--max-mb 1024] [--json] | boldos tokens export FILE | \
                     boldos tokens import FILE";

// ── rows ──────────────────────────────────────────────────────────────────────────────────────────

/// The five counters of one call, in the store's order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub input: u64,
    pub output: u64,
    pub cw5: u64,
    pub cw1: u64,
    pub cr: u64,
}

impl Counts {
    fn max(self, o: Counts) -> Counts {
        Counts {
            input: self.input.max(o.input),
            output: self.output.max(o.output),
            cw5: self.cw5.max(o.cw5),
            cw1: self.cw1.max(o.cw1),
            cr: self.cr.max(o.cr),
        }
    }
    fn add(&mut self, o: Counts) {
        self.input += o.input;
        self.output += o.output;
        self.cw5 += o.cw5;
        self.cw1 += o.cw1;
        self.cr += o.cr;
    }
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cw5 + self.cw1 + self.cr
    }
    /// Each counter of `self` is at least that of `o`.
    fn covers(&self, o: &Counts) -> bool {
        self.max(*o) == *self
    }
}

/// One counted call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Unique within its machine and source: `claude:<message id>:<request id>` or `codex:<session>:<total>`.
    pub id: String,
    /// Seconds since the epoch (UTC).
    pub t: i64,
    pub machine: String,
    pub source: String,
    pub model: String,
    pub session: String,
    pub project: String,
    pub c: Counts,
}

/// The JSON keys of a row, the only keys an import accepts.
const ROW_KEYS: [&str; 12] = [
    "id", "t", "machine", "source", "model", "session", "project", "in", "out", "cw5", "cw1", "cr",
];

impl Row {
    fn to_json(&self) -> Value {
        obj(vec![
            ("id", s(&self.id)),
            ("t", n(self.t as f64)),
            ("machine", s(&self.machine)),
            ("source", s(&self.source)),
            ("model", s(&self.model)),
            ("session", s(&self.session)),
            ("project", s(&self.project)),
            ("in", n(self.c.input as f64)),
            ("out", n(self.c.output as f64)),
            ("cw5", n(self.c.cw5 as f64)),
            ("cw1", n(self.c.cw1 as f64)),
            ("cr", n(self.c.cr as f64)),
        ])
    }

    /// A row from a store or export line. Strict: only the known keys, every id field clean, every counter a
    /// whole number from 0 to 2^53.
    fn from_json(v: &Value) -> Result<Row, String> {
        let kv = v.as_obj().ok_or("a row is not an object")?;
        if let Some((k, _)) = kv.iter().find(|(k, _)| !ROW_KEYS.contains(&k.as_str())) {
            return Err(format!("a row has an unknown key '{k}'"));
        }
        let text = |k: &str| -> Result<String, String> {
            let t = v.str_of(k).ok_or(format!("a row has no '{k}'"))?;
            if clean(&t) != t {
                return Err(format!("a row's '{k}' is not a clean id"));
            }
            Ok(t)
        };
        let num = |k: &str| -> Result<u64, String> {
            v.get(k)
                .and_then(Value::as_i64)
                .filter(|x| (0..=(1i64 << 53)).contains(x))
                .map(|x| x as u64)
                .ok_or(format!("a row's '{k}' is not a whole number"))
        };
        let id = text("id")?;
        let machine = text("machine")?;
        if id.is_empty() || machine.is_empty() {
            return Err("a row has an empty id or machine".to_string());
        }
        Ok(Row {
            id,
            t: num("t")? as i64,
            machine,
            source: text("source")?,
            model: text("model")?,
            session: text("session")?,
            project: text("project")?,
            c: Counts {
                input: num("in")?,
                output: num("out")?,
                cw5: num("cw5")?,
                cw1: num("cw1")?,
                cr: num("cr")?,
            },
        })
    }

    fn key(&self) -> (String, String) {
        (self.machine.clone(), self.id.clone())
    }
}

/// An id field as it may be stored: printable ASCII only (anything else becomes `_`), at most `ID_MAX` bytes.
pub fn clean(x: &str) -> String {
    x.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .take(ID_MAX)
        .collect()
}

/// The last part of a path, cleaned: a project is stored by its folder name, never its path.
fn base_name(p: &str) -> String {
    clean(p.trim_end_matches('/').rsplit('/').next().unwrap_or(""))
}

/// The UTC day of a time: `2026-12-17`.
pub fn day(t: i64) -> String {
    bold_proto::time::fmt_ts(t * 1000)[..10].to_string()
}

// ── sources: one small reader each ───────────────────────────────────────────────────────────────

/// What a reader keeps between lines of one file, and between scans (`files.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ctx {
    pub session: String,
    pub project: String,
    pub model: String,
    /// Codex: the last running total seen (input, cached, cache write, output, total).
    pub prev: [u64; 5],
    /// Codex: the last `token_usage_record` that no `token_count` has claimed (response id; input, cached, cache
    /// write, output).
    pub pending: Option<(String, [u64; 4])>,
}

/// One counted call from a reader: its id, its time (epoch seconds) and its counters.
pub type Call = (String, i64, Counts);

/// One kind of agent. Add a source with one more entry in `SOURCES`.
pub struct Source {
    pub name: &'static str,
    /// The folders to walk. Absent folders are skipped.
    pub roots: fn(&Places) -> Vec<PathBuf>,
    /// A cheap test on the raw line before the JSON parse.
    pub wants: fn(&str) -> bool,
    /// The state of a file before its first line (from its path).
    pub start: fn(&Path) -> Ctx,
    /// One parsed line: a counted call or nothing. The row's id fields come from `ctx`.
    pub line: fn(&Value, &mut Ctx) -> Option<Call>,
}

/// The readers. Not added yet: Gemini CLI, Cursor, Aider, and a headless `claude -p` that writes no transcript
/// (`--no-session-persistence`): its result event goes to its caller's stdout and is never on disk.
pub const SOURCES: [Source; 2] = [
    Source {
        name: "claude-code",
        roots: claude_roots,
        wants: |l| l.contains("\"usage\"") && l.contains("\"assistant\""),
        start: claude_start,
        line: claude_line,
    },
    Source {
        name: "codex",
        roots: codex_roots,
        wants: |l| {
            l.contains("\"token_count\"")
                || l.contains("\"token_usage_record\"")
                || l.contains("\"compacted\"")
                || l.contains("\"turn_context\"")
                || l.contains("\"session_meta\"")
        },
        start: |p| Ctx {
            session: clean(&stem(p)),
            ..Ctx::default()
        },
        line: codex_line,
    },
];

fn stem(p: &Path) -> String {
    p.file_stem()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where the sources look: the home folder and the agents' own folder settings.
#[derive(Clone, Debug)]
pub struct Places {
    pub home: PathBuf,
    /// `$CLAUDE_CONFIG_DIR`, when set.
    pub claude_config: Option<PathBuf>,
    /// `$CODEX_HOME`, when set.
    pub codex_home: Option<PathBuf>,
}

impl Places {
    /// The caller's own places, from the environment.
    pub fn from_env() -> Result<Places, String> {
        let dir = |k: &str| {
            std::env::var_os(k)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
        };
        Ok(Places {
            home: home()?,
            claude_config: dir("CLAUDE_CONFIG_DIR"),
            codex_home: dir("CODEX_HOME"),
        })
    }
}

/// Every Claude Code config folder: `$CLAUDE_CONFIG_DIR`, and each `~/.claude*` folder (a second account is a second
/// config folder). A folder found twice is read once.
fn claude_roots(pl: &Places) -> Vec<PathBuf> {
    let home = &pl.home;
    let mut out: Vec<PathBuf> = vec![];
    if let Some(d) = &pl.claude_config {
        out.push(d.join("projects"));
    }
    if let Ok(rd) = std::fs::read_dir(home) {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n == ".claude" || n.starts_with(".claude-"))
            .collect();
        names.sort();
        out.extend(names.into_iter().map(|n| home.join(n).join("projects")));
    }
    let mut seen = BTreeSet::new();
    out.retain(|p| seen.insert(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())));
    out
}

/// A Claude Code transcript's session: the file name, or for a subagent
/// (`<project>/<session>/subagents/[workflows/<id>/]agent-<id>.jsonl`) the parent session's folder.
fn claude_start(p: &Path) -> Ctx {
    let parts: Vec<String> = p
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let session = parts
        .iter()
        .position(|c| c == "subagents")
        .filter(|&i| i > 0)
        .map_or_else(|| stem(p), |i| parts[i - 1].clone());
    Ctx {
        session: clean(&session),
        ..Ctx::default()
    }
}

/// One Claude Code line: an assistant message with usage. Its id is the message id and the request id.
fn claude_line(v: &Value, ctx: &mut Ctx) -> Option<Call> {
    if let Some(cwd) = v.str_of("cwd") {
        ctx.project = base_name(&cwd);
    }
    if v.str_of("type").as_deref() != Some("assistant")
        || v.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let msg = v.field("message")?;
    let u = msg.field("usage")?;
    let model = msg.str_of("model").unwrap_or_default();
    if model == "<synthetic>" {
        return None;
    }
    let id = msg.str_of("id")?;
    let t = bold_proto::time::parse(&v.str_of("timestamp")?)?.div_euclid(1000);
    let num = |o: &Value, k: &str| o.get(k).and_then(Value::as_i64).unwrap_or(0).max(0) as u64;
    let (mut cw5, cw1) = match u.field("cache_creation") {
        Some(cc) => (
            num(cc, "ephemeral_5m_input_tokens"),
            num(cc, "ephemeral_1h_input_tokens"),
        ),
        None => (0, 0),
    };
    // No split: the whole write is on the 5-minute part (the default, and the cheaper one).
    if cw5 + cw1 == 0 {
        cw5 = num(u, "cache_creation_input_tokens");
    }
    ctx.model = clean(&model);
    let req = v.str_of("requestId").unwrap_or_default();
    let c = Counts {
        input: num(u, "input_tokens"),
        output: num(u, "output_tokens"),
        cw5,
        cw1,
        cr: num(u, "cache_read_input_tokens"),
    };
    Some((clean(&format!("claude:{id}:{req}")), t, c))
}

/// Codex CLI: `$CODEX_HOME` or `~/.codex`, its `sessions/` and `archived_sessions/` (only `.jsonl` files are read;
/// the older `.json` session files are not).
fn codex_roots(pl: &Places) -> Vec<PathBuf> {
    let base = pl
        .codex_home
        .clone()
        .unwrap_or_else(|| pl.home.join(".codex"));
    vec![base.join("sessions"), base.join("archived_sessions")]
}

/// One Codex line. `session_meta` names the session and folder, `turn_context` the model, and `token_count`
/// carries the running total: a call is the growth of that total, with the total as its id, so a repeated event or a
/// file moved to `archived_sessions` counts once. Codex's input includes its cached input; its output includes
/// reasoning. The running total leaves out a compaction's own call: only its `token_usage_record` has it, so a record
/// that reaches the `compacted` line unclaimed is a call, with its response id as its id.
fn codex_line(v: &Value, ctx: &mut Ctx) -> Option<Call> {
    let p = v.field("payload")?;
    match v.str_of("type").as_deref() {
        Some("session_meta") => {
            if let Some(id) = p.str_of("id").or_else(|| p.str_of("session_id")) {
                ctx.session = clean(&id);
            }
            if let Some(cwd) = p.str_of("cwd") {
                ctx.project = base_name(&cwd);
            }
            None
        }
        Some("turn_context") => {
            if let Some(m) = p.str_of("model") {
                ctx.model = clean(&m);
            }
            None
        }
        Some("token_usage_record") => {
            let u = p.field("usage")?;
            let num = |k: &str| u.get(k).and_then(Value::as_i64).unwrap_or(0).max(0) as u64;
            ctx.pending = Some((
                p.str_of("response_id")?,
                [
                    num("input_tokens"),
                    num("cached_input_tokens"),
                    num("cache_write_input_tokens"),
                    num("output_tokens"),
                ],
            ));
            None
        }
        Some("compacted") => {
            let (response, [input, cached, cw, output]) = ctx.pending.take()?;
            let t = bold_proto::time::parse(&v.str_of("timestamp")?)?.div_euclid(1000);
            let c = Counts {
                input: input.saturating_sub(cached),
                output,
                cw5: cw,
                cw1: 0,
                cr: cached,
            };
            Some((clean(&format!("codex:{response}")), t, c))
        }
        Some("event_msg") if p.str_of("type").as_deref() == Some("token_count") => {
            let tu = p.field("info")?.field("total_token_usage")?;
            let num = |k: &str| tu.get(k).and_then(Value::as_i64).unwrap_or(0).max(0) as u64;
            let cur = [
                num("input_tokens"),
                num("cached_input_tokens"),
                num("cache_write_input_tokens"),
                num("output_tokens"),
                num("total_tokens"),
            ];
            let prev = ctx.prev;
            if cur[4] == prev[4] {
                return None;
            }
            // A smaller total is a new count (a restart): the whole total is new.
            let base = if cur[4] < prev[4] { [0; 5] } else { prev };
            ctx.prev = cur;
            ctx.pending = None;
            let d = |i: usize| cur[i].saturating_sub(base[i]);
            let t = bold_proto::time::parse(&v.str_of("timestamp")?)?.div_euclid(1000);
            let c = Counts {
                input: d(0).saturating_sub(d(1)),
                output: d(3),
                cw5: d(2),
                cw1: 0,
                cr: d(1),
            };
            Some((clean(&format!("codex:{}:{}", ctx.session, cur[4])), t, c))
        }
        _ => None,
    }
}

/// Every `.jsonl` file under `root`, sorted. Symbolic links are not followed. A folder that cannot be read goes to
/// `unread`.
fn walk(root: &Path, out: &mut Vec<PathBuf>, unread: &mut Vec<String>) {
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) => return unread.push(format!("{}: {e}", root.display())),
    };
    let mut ents: Vec<_> = rd.flatten().collect();
    ents.sort_by_key(|e| e.file_name());
    for e in ents {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            walk(&p, out, unread);
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

// ── the store ────────────────────────────────────────────────────────────────────────────────────

/// The store folder: `BOLD_TOKENS_DIR`, else `~/Library/Application Support/BoldOS/tokens`.
pub fn store_dir() -> Result<PathBuf, String> {
    dirs::module("BOLD_TOKENS_DIR", None, "tokens").ok_or_else(no_home)
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(no_home)
}

fn no_home() -> String {
    "HOME is not set: the transcripts and the store live under it".to_string()
}

/// `files.json`: the machine label, the last scan, and per file (by a hash of its path, never the path) how far it
/// was read and its reader's state.
#[derive(Debug, Default)]
struct State {
    machine: String,
    last_scan_ms: i64,
    compacted: u64,
    appended: u64,
    files: BTreeMap<String, (u64, Ctx)>,
}

fn load_state(dir: &Path) -> State {
    let Ok(text) = std::fs::read_to_string(dir.join("files.json")) else {
        return State::default();
    };
    let Ok(v) = json::parse(&text) else {
        return State::default();
    };
    let num = |o: &Value, k: &str| o.get(k).and_then(Value::as_i64).unwrap_or(0).max(0) as u64;
    let mut st = State {
        machine: v.str_of("machine").unwrap_or_default(),
        last_scan_ms: num(&v, "last_scan_ms") as i64,
        compacted: num(&v, "compacted"),
        appended: num(&v, "appended"),
        files: BTreeMap::new(),
    };
    for (k, f) in v
        .field("files")
        .and_then(Value::as_obj)
        .into_iter()
        .flatten()
    {
        let mut prev = [0u64; 5];
        for (i, x) in f.items("prev").take(5).enumerate() {
            prev[i] = x.as_i64().unwrap_or(0).max(0) as u64;
        }
        let ctx = Ctx {
            session: f.str_of("session").unwrap_or_default(),
            project: f.str_of("project").unwrap_or_default(),
            model: f.str_of("model").unwrap_or_default(),
            prev,
            pending: f.str_of("response").map(|r| {
                let mut c = [0u64; 4];
                for (i, x) in f
                    .field("usage")
                    .and_then(Value::as_arr)
                    .into_iter()
                    .flatten()
                    .take(4)
                    .enumerate()
                {
                    c[i] = x.as_i64().unwrap_or(0).max(0) as u64;
                }
                (r, c)
            }),
        };
        st.files.insert(k.clone(), (num(f, "off"), ctx));
    }
    st
}

fn save_state(dir: &Path, st: &State) -> std::io::Result<()> {
    let files: Vec<(&str, Value)> = st
        .files
        .iter()
        .map(|(k, (off, c))| {
            let mut kv = vec![
                ("off", n(*off as f64)),
                ("session", s(&c.session)),
                ("project", s(&c.project)),
                ("model", s(&c.model)),
                ("prev", arr(c.prev.iter().map(|x| n(*x as f64)).collect())),
            ];
            if let Some((response, u)) = &c.pending {
                kv.push(("response", s(response)));
                kv.push(("usage", arr(u.iter().map(|x| n(*x as f64)).collect())));
            }
            (k.as_str(), obj(kv))
        })
        .collect();
    let v = obj(vec![
        ("v", n(1)),
        ("machine", s(&st.machine)),
        ("last_scan_ms", n(st.last_scan_ms as f64)),
        ("compacted", n(st.compacted as f64)),
        ("appended", n(st.appended as f64)),
        ("files", obj(files)),
    ]);
    bold_proto::fsx::write_atomic(
        &dir.join("files.json"),
        json::to_string(&v).as_bytes(),
        0o600,
        false,
    )
}

fn file_key(p: &Path) -> String {
    bold_proto::sha256::hex(&bold_proto::sha256::sha256(
        p.as_os_str().as_encoded_bytes(),
    ))[..32]
        .to_string()
}

/// The machine label: `BOLD_TOKENS_MACHINE`, else the short host name. Kept in `files.json` from the first scan, so
/// it stays the same.
fn machine_label() -> String {
    if let Some(m) = std::env::var("BOLD_TOKENS_MACHINE")
        .ok()
        .filter(|m| !m.is_empty())
    {
        return clean(&m);
    }
    let out = std::process::Command::new("/bin/hostname")
        .arg("-s")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let m = clean(&out).replace(' ', "-");
    if m.is_empty() {
        "this-mac".to_string()
    } else {
        m
    }
}

/// What `rows.jsonl` holds.
#[derive(Debug, Default)]
pub struct Rows {
    /// One row per (machine, id), each counter at its largest.
    pub map: BTreeMap<(String, String), Row>,
    /// The lines that are not a row, as they are. They are counted in no total, and a compaction keeps them.
    pub unread: Vec<Vec<u8>>,
}

/// Every line of the store. No file yet is an empty store; any other read error is an error, never a shorter store.
pub fn load_rows(dir: &Path) -> std::io::Result<Rows> {
    let mut rows = Rows::default();
    let f = match File::open(dir.join("rows.jsonl")) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(rows),
        Err(e) => return Err(e),
    };
    for line in BufReader::new(f).split(b'\n') {
        let line = line?;
        let row = std::str::from_utf8(&line)
            .ok()
            .and_then(|l| json::parse(l).ok())
            .and_then(|v| Row::from_json(&v).ok());
        match row {
            Some(r) => {
                fold(&mut rows.map, r);
            }
            None if line.is_empty() => {}
            None => rows.unread.push(line),
        }
    }
    Ok(rows)
}

/// Add a row to the map: a new key, or each counter at its largest. True when the map changed.
fn fold(map: &mut BTreeMap<(String, String), Row>, r: Row) -> bool {
    match map.get_mut(&r.key()) {
        Some(have) => {
            if have.c.covers(&r.c) {
                return false;
            }
            have.c = have.c.max(r.c);
            true
        }
        None => {
            map.insert(r.key(), r);
            true
        }
    }
}

fn write_rows(f: &mut impl Write, rows: &[Row]) -> std::io::Result<()> {
    let mut buf = String::new();
    for r in rows {
        buf.push_str(&json::to_string(&r.to_json()));
        buf.push('\n');
    }
    f.write_all(buf.as_bytes())
}

/// The store, open for writing: `scan.lock` is held for as long as this value lives. Every writer of `rows.jsonl` and
/// `files.json` goes through it, so that no compaction drops another writer's rows.
struct Store {
    dir: PathBuf,
    state: State,
    _lock: File,
}

impl Store {
    fn open(dir: &Path) -> Result<Store, String> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("cannot make the store folder: {e}"))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("scan.lock"))
            .map_err(|e| format!("cannot open the scan lock: {e}"))?;
        if lock.try_lock().is_err() {
            return Err("another boldos tokens scan is running".to_string());
        }
        let mut state = load_state(dir);
        if state.machine.is_empty() {
            state.machine = machine_label();
        }
        Ok(Store {
            dir: dir.to_path_buf(),
            state,
            _lock: lock,
        })
    }

    fn append(&mut self, rows: &[Row]) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(self.dir.join("rows.jsonl"))?;
        // A full disk or a crash can cut the last line. It must not take the first new row with it.
        if f.metadata()?.len() > 0 {
            let mut last = [0u8];
            f.seek(SeekFrom::End(-1))?;
            f.read_exact(&mut last)?;
            if last != *b"\n" {
                f.write_all(b"\n")?;
            }
        }
        write_rows(&mut f, rows)?;
        self.state.appended += rows.len() as u64;
        Ok(())
    }

    /// Rewrite `rows.jsonl` with one line per row, then the lines that are not a row.
    fn compact(&mut self) -> std::io::Result<()> {
        let Rows { map, unread } = load_rows(&self.dir)?;
        let rows: Vec<Row> = map.into_values().collect();
        let mut buf: Vec<u8> = vec![];
        write_rows(&mut buf, &rows)?;
        for line in unread {
            buf.extend_from_slice(&line);
            buf.push(b'\n');
        }
        bold_proto::fsx::write_atomic(&self.dir.join("rows.jsonl"), &buf, 0o600, false)?;
        self.state.compacted = rows.len() as u64;
        self.state.appended = 0;
        Ok(())
    }

    fn save(&self) -> std::io::Result<()> {
        save_state(&self.dir, &self.state)
    }
}

/// One scan's result.
#[derive(Debug, Default)]
pub struct Scan {
    pub sources: Vec<(String, usize, usize)>,
    pub files_read: usize,
    pub bytes_read: u64,
    pub rows_written: usize,
    /// The transcripts and folders that could not be read, each with its error. The next scan tries them again.
    pub unread: Vec<String>,
    pub done: bool,
}

/// Read what is new in every source file, within the budget, and append the counted calls. A file whose size went
/// down is read again from the start (the largest-counter rule makes that free). What was read is saved also when a
/// later step fails, so the next scan does not read it again.
pub fn scan(dir: &Path, places: &Places, budget: Duration, max_bytes: u64) -> Result<Scan, String> {
    let mut store = Store::open(dir)?;
    let scanned = scan_sources(&mut store, places, budget, max_bytes);
    store.state.last_scan_ms = bold_proto::time::now_ms();
    let compacted = if scanned.is_ok() && store.state.appended > store.state.compacted / 4 + 1000 {
        store
            .compact()
            .map_err(|e| format!("cannot compact the store: {e}"))
    } else {
        Ok(())
    };
    let saved = store
        .save()
        .map_err(|e| format!("cannot save the scan state: {e}"));
    let out = scanned?;
    compacted.and(saved)?;
    Ok(out)
}

/// The reading part of [`scan`]. A file that cannot be read is skipped and named; only a failed write to the store
/// ends it early.
fn scan_sources(
    store: &mut Store,
    places: &Places,
    budget: Duration,
    max_bytes: u64,
) -> Result<Scan, String> {
    let started = Instant::now();
    let mut out = Scan {
        done: true,
        ..Scan::default()
    };
    'sources: for src in &SOURCES {
        let mut files = vec![];
        let roots: Vec<PathBuf> = (src.roots)(places)
            .into_iter()
            .filter(|r| r.is_dir())
            .collect();
        for r in &roots {
            walk(r, &mut files, &mut out.unread);
        }
        out.sources
            .push((src.name.to_string(), roots.len(), files.len()));
        for path in files {
            if started.elapsed() >= budget || out.bytes_read >= max_bytes {
                out.done = false;
                break 'sources;
            }
            let key = file_key(&path);
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    out.unread.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            let (mut off, mut ctx) = store
                .state
                .files
                .get(&key)
                .cloned()
                .unwrap_or_else(|| (0, (src.start)(&path)));
            if meta.len() < off {
                off = 0;
                ctx = (src.start)(&path);
            }
            if meta.len() == off {
                continue;
            }
            let left = max_bytes.saturating_sub(out.bytes_read);
            let read = read_file(
                src,
                &path,
                off,
                &mut ctx,
                &store.state.machine,
                started,
                budget,
                left,
            );
            let (new_off, rows, more) = match read {
                Ok(x) => x,
                Err(e) => {
                    out.unread.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            out.files_read += 1;
            out.bytes_read += new_off - off;
            store
                .append(&rows)
                .map_err(|e| format!("cannot write the store: {e}"))?;
            out.rows_written += rows.len();
            store.state.files.insert(key, (new_off, ctx));
            if more {
                out.done = false;
                break 'sources;
            }
        }
    }
    Ok(out)
}

/// Read one file from `off` to its last whole line, or until the budget ends. Returns the new offset, the rows (a
/// call that its file repeats is kept once, at its largest), and whether the budget stopped it.
#[allow(clippy::too_many_arguments)]
fn read_file(
    src: &Source,
    path: &Path,
    off: u64,
    ctx: &mut Ctx,
    machine: &str,
    started: Instant,
    budget: Duration,
    max_bytes: u64,
) -> std::io::Result<(u64, Vec<Row>, bool)> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(off))?;
    let mut r = BufReader::with_capacity(1 << 18, f);
    let mut pos = off;
    let mut buf: Vec<u8> = Vec::new();
    let mut order: Vec<String> = vec![];
    let mut seen: BTreeMap<String, Row> = BTreeMap::new();
    let mut more = false;
    let mut lines = 0u64;
    loop {
        buf.clear();
        let got = r.read_until(b'\n', &mut buf)?;
        if got == 0 || buf.last() != Some(&b'\n') {
            break; // the end, or a line still being written
        }
        pos += got as u64;
        lines += 1;
        if let Ok(text) = std::str::from_utf8(&buf) {
            if (src.wants)(text) {
                if let Ok(v) = json::parse(text.trim_end()) {
                    if let Some((id, t, c)) = (src.line)(&v, ctx) {
                        let row = Row {
                            id: id.clone(),
                            t,
                            machine: machine.to_string(),
                            source: src.name.to_string(),
                            model: ctx.model.clone(),
                            session: ctx.session.clone(),
                            project: ctx.project.clone(),
                            c,
                        };
                        match seen.get_mut(&id) {
                            Some(have) => have.c = have.c.max(c),
                            None => {
                                order.push(id.clone());
                                seen.insert(id, row);
                            }
                        }
                    }
                }
            }
        }
        if lines.is_multiple_of(256) && (started.elapsed() >= budget || pos - off >= max_bytes) {
            more = true;
            break;
        }
    }
    let rows = order
        .into_iter()
        .filter_map(|id| seen.remove(&id))
        .collect();
    Ok((pos, rows, more))
}

// ── prices ───────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    input: f64,
    output: f64,
    cw5: f64,
    cw1: f64,
    cr: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Price {
    base: Rate,
    /// A prompt (input, cache writes and cache reads) of more than this many tokens costs `above`.
    above: Option<(u64, Rate)>,
}

pub struct Prices {
    pub date: String,
    pub models: BTreeMap<String, Price>,
}

/// The price table. A row with a missing or negative rate is left out, so its model is unpriced (fail closed).
pub fn prices(text: &str) -> Prices {
    let v = json::parse(text).unwrap_or(Value::Null);
    let rate = |o: &Value| -> Option<Rate> {
        let f = |k: &str| o.num_of(k).filter(|x| x.is_finite() && *x >= 0.0);
        Some(Rate {
            input: f("in")?,
            output: f("out")?,
            cw5: f("cw5")?,
            cw1: f("cw1")?,
            cr: f("cr")?,
        })
    };
    let mut models = BTreeMap::new();
    for (m, o) in v
        .field("models")
        .and_then(Value::as_obj)
        .into_iter()
        .flatten()
    {
        let Some(base) = rate(o) else { continue };
        let above = match o.field("above") {
            None => None,
            Some(a) => match (a.get("tokens").and_then(Value::as_i64), rate(a)) {
                (Some(t), Some(r)) if t > 0 => Some((t as u64, r)),
                _ => continue,
            },
        };
        models.insert(m.clone(), Price { base, above });
    }
    Prices {
        date: v.str_of("date").unwrap_or_default(),
        models,
    }
}

/// The table's key for a model: the id without a trailing `[..]` and a trailing `-YYYYMMDD`. Exact only: no
/// prefix match, so a new model is unpriced until the table names it.
pub fn price_key(model: &str) -> String {
    let m = match model.rfind('[') {
        Some(i) if model.ends_with(']') => &model[..i],
        _ => model,
    };
    match m.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()) => {
            head.to_string()
        }
        _ => m.to_string(),
    }
}

/// The cost of one call in USD, or None when its model has no price.
pub fn cost(p: &Prices, model: &str, c: &Counts) -> Option<f64> {
    let price = p.models.get(&price_key(model))?;
    let prompt = c.input + c.cw5 + c.cw1 + c.cr;
    let r = match price.above {
        Some((t, r)) if prompt > t => r,
        _ => price.base,
    };
    Some(
        (c.input as f64 * r.input
            + c.output as f64 * r.output
            + c.cw5 as f64 * r.cw5
            + c.cw1 as f64 * r.cw1
            + c.cr as f64 * r.cr)
            / 1e6,
    )
}

// ── the report (`boldos tokens`) ─────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Group {
    calls: u64,
    c: Counts,
    cost: f64,
    priced: u64,
}

impl Group {
    fn add(&mut self, r: &Row, p: &Prices) {
        self.calls += 1;
        self.c.add(r.c);
        if let Some(x) = cost(p, &r.model, &r.c) {
            self.cost += x;
            self.priced += 1;
        }
    }
    fn to_json(&self, key: Option<&str>) -> Value {
        let mut kv = vec![];
        if let Some(k) = key {
            kv.push(("key", s(k)));
        }
        kv.extend([
            ("calls", n(self.calls as f64)),
            ("input", n(self.c.input as f64)),
            ("output", n(self.c.output as f64)),
            ("cache_write_5m", n(self.c.cw5 as f64)),
            ("cache_write_1h", n(self.c.cw1 as f64)),
            ("cache_read", n(self.c.cr as f64)),
            ("tokens", n(self.c.total() as f64)),
            // null when no call here has a price: unknown, never $0.
            (
                "cost_usd",
                if self.priced == 0 {
                    Value::Null
                } else {
                    n((self.cost * 1e4).round() / 1e4)
                },
            ),
            ("unpriced_calls", n((self.calls - self.priced) as f64)),
        ]);
        obj(kv)
    }
}

fn group_key(r: &Row, by: &str) -> String {
    match by {
        "machine" => r.machine.clone(),
        "source" => r.source.clone(),
        "project" => r.project.clone(),
        "day" => day(r.t),
        _ => r.model.clone(),
    }
}

/// The report: the window from `now - since`, today (UTC), a table per `by` (default model and machine), and the
/// unpriced models. Pure: the caller reads the store and the clock.
pub fn report<'a>(
    rows: impl Iterator<Item = &'a Row> + Clone,
    p: &Prices,
    now: i64,
    since: i64,
    by: Option<&str>,
) -> Value {
    let from = now - since;
    let today = day(now);
    let window = rows.clone().filter(|r| r.t >= from);
    let mut total = Group::default();
    let mut today_g = Group::default();
    let mut unpriced: BTreeMap<String, u64> = BTreeMap::new();
    for r in window.clone() {
        total.add(r, p);
        if cost(p, &r.model, &r.c).is_none() {
            *unpriced.entry(r.model.clone()).or_default() += 1;
        }
    }
    // The whole day, also when `since` is shorter.
    for r in rows.clone().filter(|r| day(r.t) == today) {
        today_g.add(r, p);
    }
    let bys: Vec<&str> = by.map_or(vec!["model", "machine"], |b| vec![b]);
    let tables: Vec<Value> = bys
        .iter()
        .map(|b| {
            let mut groups: BTreeMap<String, Group> = BTreeMap::new();
            for r in window.clone() {
                groups.entry(group_key(r, b)).or_default().add(r, p);
            }
            let mut list: Vec<(String, Group)> = groups.into_iter().collect();
            if *b != "day" {
                list.sort_by(|x, y| {
                    y.1.cost
                        .total_cmp(&x.1.cost)
                        .then(y.1.c.total().cmp(&x.1.c.total()))
                });
            }
            obj(vec![
                ("by", s(b)),
                (
                    "rows",
                    arr(list.iter().map(|(k, g)| g.to_json(Some(k))).collect()),
                ),
            ])
        })
        .collect();
    let machines: BTreeSet<&str> = rows.map(|r| r.machine.as_str()).collect();
    obj(vec![
        ("since_s", n(since as f64)),
        ("from", s(&bold_proto::time::fmt_ts(from * 1000))),
        ("today", s(&today)),
        ("price_date", s(&p.date)),
        ("machines", n(machines.len() as f64)),
        ("total", total.to_json(None)),
        ("today_total", today_g.to_json(None)),
        ("tables", arr(tables)),
        (
            "unpriced",
            arr(unpriced
                .iter()
                .map(|(m, c)| obj(vec![("model", s(m)), ("calls", n(*c as f64))]))
                .collect()),
        ),
    ])
}

/// The answer of the `tokens` verb (CLI and MCP): the report of the store, read as the caller. It never scans.
pub fn read(args: &Value, now: i64) -> Result<Envelope, String> {
    let since = args
        .get("since")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SINCE_S);
    let by = args.str_of("by");
    if let Some(b) = &by {
        if !BY.contains(&b.as_str()) {
            return Err(format!("--by takes one of: {}", BY.join(", ")));
        }
    }
    let dir = store_dir()?;
    let Rows { map: rows, unread } = load_rows(&dir).map_err(no_store)?;
    let st = load_state(&dir);
    let p = prices(PRICES_JSON);
    let mut data = report(rows.values(), &p, now, since, by.as_deref());
    data.set("last_scan_ms", n(st.last_scan_ms as f64));
    data.set("this_machine", s(&st.machine));
    data.set("unread_lines", n(unread.len() as f64));
    let mut e = Envelope::new("tokens", true);
    if rows.is_empty() {
        e.next = vec![
            "boldos prefs set module.tokens on".to_string(),
            "boldos tokens scan".to_string(),
        ];
    } else if now * 1000 - st.last_scan_ms > 3_600_000 {
        e.next = vec!["boldos tokens scan".to_string()];
    }
    e.data = Some(data);
    Ok(e)
}

fn no_store(e: std::io::Error) -> String {
    format!("cannot read the store: {e}")
}

/// `1234` as `1.2k`, `5600000` as `5.6M`.
fn short(x: u64) -> String {
    let f = x as f64;
    match x {
        0..=999 => x.to_string(),
        1_000..=999_999 => format!("{:.1}k", f / 1e3),
        1_000_000..=999_999_999 => format!("{:.1}M", f / 1e6),
        _ => format!("{:.1}B", f / 1e9),
    }
}

/// `$12.34`; a cost above 0 and below a cent is `<$0.01`, not `$0.00`.
fn dollars(c: f64) -> String {
    if c > 0.0 && c < 0.005 {
        "<$0.01".to_string()
    } else {
        format!("${c:.2}")
    }
}

fn money(g: &Value) -> String {
    let unpriced = g.num_of("unpriced_calls").unwrap_or(0.0);
    match g.num_of("cost_usd") {
        None => "unknown".to_string(),
        Some(c) if unpriced > 0.0 => format!("{} + unknown", dollars(c)),
        Some(c) => dollars(c),
    }
}

/// The text view of the report (`views::text`).
pub fn view(d: &Value) -> String {
    let num = |g: &Value, k: &str| g.num_of(k).unwrap_or(0.0) as u64;
    let mut t = String::new();
    let days = d.num_of("since_s").unwrap_or(0.0) / 86_400.0;
    t.push_str(&format!(
        "token use since {} (UTC), {} day(s), {} machine(s) in the store; prices of {}\n",
        d.str_of("from").unwrap_or_default().get(..16).unwrap_or(""),
        (days * 10.0).round() / 10.0,
        num(d, "machines"),
        d.str_of("price_date").unwrap_or_default()
    ));
    if let Some(g) = d.field("today_total") {
        t.push_str(&format!(
            "today ({}): {} tokens in {} calls, {}\n",
            d.str_of("today").unwrap_or_default(),
            short(num(g, "tokens")),
            num(g, "calls"),
            money(g)
        ));
    }
    for tab in d.items("tables") {
        let by = tab.str_of("by").unwrap_or_default();
        let mut rows = vec![vec![
            by.clone(),
            "calls".into(),
            "input".into(),
            "output".into(),
            "cache-write 5m".into(),
            "cache-write 1h".into(),
            "cache-read".into(),
            "cost".into(),
        ]];
        let line = |k: String, g: &Value| {
            vec![
                k,
                num(g, "calls").to_string(),
                short(num(g, "input")),
                short(num(g, "output")),
                short(num(g, "cache_write_5m")),
                short(num(g, "cache_write_1h")),
                short(num(g, "cache_read")),
                money(g),
            ]
        };
        for g in tab.items("rows") {
            let k = g.str_of("key").unwrap_or_default();
            rows.push(line(if k.is_empty() { "(none)".into() } else { k }, g));
        }
        if let Some(g) = d.field("total") {
            rows.push(line("total".into(), g));
        }
        t.push('\n');
        t.push_str(&crate::table::table(&rows));
    }
    let unpriced: Vec<String> = d
        .items("unpriced")
        .map(|u| {
            format!(
                "{} ({} calls)",
                u.str_of("model")
                    .filter(|m| !m.is_empty())
                    .unwrap_or("(none)".into()),
                num(u, "calls")
            )
        })
        .collect();
    if !unpriced.is_empty() {
        t.push_str(&format!(
            "\nunpriced models: {}. Their cost is unknown, not $0 (catalog/token-prices.json).\n",
            unpriced.join(", ")
        ));
    }
    let bad = num(d, "unread_lines");
    if bad > 0 {
        t.push_str(&format!(
            "{bad} line(s) of the store cannot be read and are in no total above\n"
        ));
    }
    let last = d.num_of("last_scan_ms").unwrap_or(0.0) as i64;
    if last > 0 {
        t.push_str(&format!(
            "last scan: {} UTC\n",
            bold_proto::time::fmt_ts(last).get(..16).unwrap_or("")
        ));
    } else {
        t.push_str("no scan yet\n");
    }
    t
}

// ── export and import ────────────────────────────────────────────────────────────────────────────

/// This Mac's rows as an export: a header line, then one row per line. Imported rows are not exported again.
fn export(dir: &Path, file: &Path) -> Result<usize, String> {
    let st = load_state(dir);
    if st.machine.is_empty() {
        return Err("nothing to export: run boldos tokens scan first".to_string());
    }
    let rows: Vec<Row> = load_rows(dir)
        .map_err(no_store)?
        .map
        .into_values()
        .filter(|r| r.machine == st.machine)
        .collect();
    let mut buf: Vec<u8> = vec![];
    let head = obj(vec![
        ("format", s(EXPORT_FORMAT)),
        ("v", n(1)),
        ("machine", s(&st.machine)),
        ("rows", n(rows.len() as f64)),
    ]);
    buf.extend_from_slice(json::to_string(&head).as_bytes());
    buf.push(b'\n');
    write_rows(&mut buf, &rows).map_err(|e| e.to_string())?;
    bold_proto::fsx::write_atomic(file, &buf, 0o600, true)
        .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    Ok(rows.len())
}

/// Merge another Mac's export. The whole file is refused when any line is bad, when a row names this Mac (a
/// mislabelled export must not write over this Mac's own numbers), or when a row's machine differs from the header.
/// A row that is already in the store adds nothing.
pub fn import(dir: &Path, file: &Path) -> Result<(usize, usize), String> {
    let text = std::fs::read_to_string(file)
        .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let mut lines = text.lines();
    let head = lines
        .next()
        .and_then(|l| json::parse(l).ok())
        .filter(|h| h.str_of("format").as_deref() == Some(EXPORT_FORMAT))
        .ok_or("not a boldos tokens export (no header line)")?;
    let from = head.str_of("machine").unwrap_or_default();
    let mut store = Store::open(dir)?;
    if from.is_empty() || from == store.state.machine {
        return Err(format!(
            "the export names machine '{from}', which is this Mac or empty: refused"
        ));
    }
    let mut incoming = vec![];
    for (i, l) in lines.enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let r = json::parse(l)
            .map_err(|e| format!("line {}: {e}", i + 2))
            .and_then(|v| Row::from_json(&v).map_err(|e| format!("line {}: {e}", i + 2)))?;
        if r.machine != from {
            return Err(format!(
                "line {}: a row of machine '{}' in an export of '{from}': refused",
                i + 2,
                r.machine
            ));
        }
        incoming.push(r);
    }
    let mut map = load_rows(dir).map_err(no_store)?.map;
    let mut add = vec![];
    for r in &incoming {
        if fold(&mut map, r.clone()) {
            add.push(map[&r.key()].clone());
        }
    }
    store
        .append(&add)
        .map_err(|e| format!("cannot write the store: {e}"))?;
    store
        .save()
        .map_err(|e| format!("cannot save the state: {e}"))?;
    Ok((incoming.len(), add.len()))
}

// ── the command ──────────────────────────────────────────────────────────────────────────────────

/// Is `module.tokens` on? Read from the owner's preferences through the helper. Unreadable is off.
fn module_on(helper: &dyn Helper) -> bool {
    helper::prefs(helper).and_then(|get| get(PREF)).as_deref() == Some("on")
}

/// `tokens scan|export|import`. Every other `tokens` form is the verb (`cmd_verb`).
pub fn cmd(words: &[String], helper: &dyn Helper, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if nix::unistd::getuid().is_root() {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            "boldos tokens runs as the owner, never root (the transcripts are the owner's files)",
        );
    }
    let json_mode = words.iter().any(|w| w == "--json");
    let words: Vec<&str> = words
        .iter()
        .map(String::as_str)
        .filter(|w| *w != "--json")
        .collect();
    let dir = match store_dir() {
        Ok(d) => d,
        Err(m) => return fail(err, ExitCode::Internal, &m),
    };
    if !module_on(helper) {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            "token tracking is off; turn it on with: boldos prefs set module.tokens on",
        );
    }
    let print = |out: &mut dyn Write, e: Envelope, text: String| {
        if json_mode {
            let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
        } else {
            for line in text.lines() {
                let _ = writeln!(out, "{}", crate::plain_text(line));
            }
        }
        0
    };
    match words.as_slice() {
        ["scan", rest @ ..] => {
            let mut budget = BUDGET_S;
            let mut max_mb = BUDGET_MB;
            let mut i = 0;
            while i < rest.len() {
                let val = rest.get(i + 1).copied();
                match (rest[i], val) {
                    ("--budget", Some(v)) => match crate::parse_duration(v).filter(|x| *x > 0) {
                        Some(x) => budget = x as u64,
                        None => return fail(err, ExitCode::Usage, "--budget takes 20s, 5m, ..."),
                    },
                    ("--max-mb", Some(v)) => match v.parse::<u64>().ok().filter(|x| *x > 0) {
                        Some(x) => max_mb = x,
                        None => return fail(err, ExitCode::Usage, "--max-mb takes a number"),
                    },
                    _ => return fail(err, ExitCode::Usage, USAGE),
                }
                i += 2;
            }
            let places = match Places::from_env() {
                Ok(p) => p,
                Err(m) => return fail(err, ExitCode::Internal, &m),
            };
            let sc = match scan(&dir, &places, Duration::from_secs(budget), max_mb << 20) {
                Ok(sc) => sc,
                Err(m) if m.starts_with("another") => {
                    return fail(err, ExitCode::StateConflict, &m)
                }
                Err(m) => return fail(err, ExitCode::Internal, &m),
            };
            let mut e = Envelope::new("tokens.scan", true);
            e.changed = sc.rows_written > 0;
            if !sc.done {
                e.next = vec!["boldos tokens scan".to_string()];
            }
            let srcs: Vec<Value> = sc
                .sources
                .iter()
                .map(|(nm, roots, files)| {
                    obj(vec![
                        ("source", s(nm)),
                        ("folders", n(*roots as f64)),
                        ("files", n(*files as f64)),
                    ])
                })
                .collect();
            e.data = Some(obj(vec![
                ("sources", arr(srcs)),
                ("files_read", n(sc.files_read as f64)),
                ("bytes_read", n(sc.bytes_read as f64)),
                ("rows_written", n(sc.rows_written as f64)),
                ("unread", n(sc.unread.len() as f64)),
                ("done", json::b(sc.done)),
            ]));
            let mut t = String::new();
            for (nm, roots, files) in &sc.sources {
                if *roots == 0 {
                    t.push_str(&format!("{nm}: not on this Mac (skipped)\n"));
                } else {
                    t.push_str(&format!("{nm}: {files} file(s) in {roots} folder(s)\n"));
                }
            }
            t.push_str(&format!(
                "read {} file(s), {} MB; {} new row(s)\n",
                sc.files_read,
                sc.bytes_read >> 20,
                sc.rows_written
            ));
            if let Some(first) = sc.unread.first() {
                t.push_str(&format!(
                    "{} file(s) or folder(s) cannot be read and were skipped, for example {first}\n",
                    sc.unread.len()
                ));
            }
            t.push_str(if sc.done {
                "up to date\n"
            } else {
                "the budget ended first: run boldos tokens scan again to read the rest\n"
            });
            print(out, e, t)
        }
        ["export", file] => match export(&dir, Path::new(file)) {
            Ok(k) => {
                let mut e = Envelope::new("tokens.export", true);
                e.data = Some(obj(vec![("rows", n(k as f64))]));
                print(
                    out,
                    e,
                    format!("wrote {k} row(s) (counts only) to {file}\n"),
                )
            }
            Err(m) => fail(err, ExitCode::Internal, &m),
        },
        ["import", file] => match import(&dir, Path::new(file)) {
            Ok((seen, added)) => {
                let mut e = Envelope::new("tokens.import", true);
                e.changed = added > 0;
                e.data = Some(obj(vec![
                    ("rows", n(seen as f64)),
                    ("added", n(added as f64)),
                ]));
                print(
                    out,
                    e,
                    format!("{seen} row(s) in the export, {added} new or larger\n"),
                )
            }
            Err(m) if m.starts_with("another") => fail(err, ExitCode::StateConflict, &m),
            Err(m) => fail(err, ExitCode::Usage, &m),
        },
        _ => fail(err, ExitCode::Usage, USAGE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tokens")
    }

    /// A temp folder, removed when the test ends.
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for Tmp {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    fn tmp(name: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!("bold-tokens-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    /// The fixture home, and no folder from this process's environment: a test never reads real transcripts.
    fn places() -> Places {
        Places {
            home: fixtures().join("home"),
            claude_config: None,
            codex_home: None,
        }
    }

    /// Scan the fixture home into a fresh store.
    fn scanned(name: &str) -> (Tmp, BTreeMap<(String, String), Row>) {
        let dir = tmp(name);
        let sc = scan(&dir, &places(), Duration::from_secs(60), 1 << 30).unwrap();
        assert!(sc.done);
        let rows = load_rows(&dir).unwrap().map;
        (dir, rows)
    }

    fn by_id<'a>(rows: &'a BTreeMap<(String, String), Row>, id: &str) -> &'a Row {
        rows.values()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no row {id}"))
    }

    #[test]
    fn a_streamed_call_counts_once_at_its_largest() {
        let (_d, rows) = scanned("stream");
        // msg_A is three lines (thinking, text, tool_use), each repeating the usage so far.
        let a: Vec<&Row> = rows
            .values()
            .filter(|r| r.id.starts_with("claude:msg_A:"))
            .collect();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].c.output, 30);
        assert_eq!(a[0].c.input, 5);
        // Negative control: a naive sum of the three lines would give 60 output tokens.
        assert_ne!(a[0].c.output, 10 + 20 + 30);
        // The `cost-state` line repeats the calls as a running total and adds nothing.
        assert!(rows
            .values()
            .all(|r| r.source != "claude-code" || r.id.starts_with("claude:msg_")));
    }

    #[test]
    fn a_subagent_file_in_a_subfolder_is_found_under_its_parent_session() {
        let (_d, rows) = scanned("sub");
        let r = by_id(&rows, "claude:msg_SUB:req_sub");
        assert_eq!(r.session, "sess-1");
        assert_eq!(r.model, "claude-sonnet-5-5");
        // The second config folder (another account) is read too.
        by_id(&rows, "claude:msg_SECOND:req_second");
    }

    #[test]
    fn the_cache_write_is_split_into_5m_and_1h() {
        let (_d, rows) = scanned("cache");
        let a = by_id(&rows, "claude:msg_A:req_a");
        assert_eq!((a.c.cw5, a.c.cw1, a.c.cr), (100, 2000, 50_000));
        // No split given: the whole write is on the 5-minute part.
        let b = by_id(&rows, "claude:msg_B:req_b");
        assert_eq!((b.c.cw5, b.c.cw1), (700, 0));
        let p = prices(PRICES_JSON);
        // 5*4 + 30*20 + 100*5 + 2000*8 + 50000*0.2 per million, at claude-opus-5-5's rates.
        let want = (5.0 * 4.0 + 30.0 * 20.0 + 100.0 * 5.0 + 2000.0 * 8.0 + 50_000.0 * 0.2) / 1e6;
        assert!((cost(&p, &a.model, &a.c).unwrap() - want).abs() < 1e-12);
    }

    #[test]
    fn an_unknown_model_costs_unknown_not_zero() {
        let (_d, rows) = scanned("unknown");
        let p = prices(PRICES_JSON);
        let x = by_id(&rows, "claude:msg_X:req_x");
        assert_eq!(x.model, "claude-future-9");
        assert_eq!(cost(&p, &x.model, &x.c), None);
        // A dated id and a [1m] id find their base model; a longer id does not borrow a shorter one's price.
        assert!(cost(&p, "claude-opus-5-5-20261201", &x.c).is_some());
        assert!(cost(&p, "claude-opus-5-5[1m]", &x.c).is_some());
        assert_eq!(cost(&p, "claude-opus-5-5-mini", &x.c), None);
        let now = x.t + 60;
        let rep = report(rows.values(), &p, now, 30 * 86_400, Some("model"));
        let t = view(&rep);
        assert!(
            t.contains("unpriced models: claude-future-9 (1 calls)"),
            "{t}"
        );
        let row = rep.field("tables").unwrap().as_arr().unwrap()[0]
            .field("rows")
            .unwrap()
            .as_arr()
            .unwrap()
            .iter()
            .find(|g| g.str_of("key").as_deref() == Some("claude-future-9"))
            .unwrap()
            .clone();
        assert_eq!(row.get("cost_usd"), Some(&Value::Null));
        assert!(money(&row) == "unknown");
    }

    /// The running total of a Codex file is kept between scans, and the text has a row for each group.
    #[test]
    fn the_saved_totals_and_the_table_rows_are_read_back() {
        let (dir, rows) = scanned("lists");
        let mut st = load_state(&dir);
        let key = st.files.keys().next().unwrap().clone();
        st.files.get_mut(&key).unwrap().1.prev = [1, 2, 3, 4, 5];
        save_state(&dir, &st).unwrap();
        assert_eq!(load_state(&dir).files[&key].1.prev, [1, 2, 3, 4, 5]);
        let now = rows.values().map(|r| r.t).max().unwrap();
        let p = prices(PRICES_JSON);
        let t = view(&report(rows.values(), &p, now, 30 * 86_400, Some("source")));
        assert!(t.lines().any(|l| l.starts_with("codex ")), "{t}");
    }

    #[test]
    fn today_is_the_whole_day_whatever_the_window() {
        let (_d, rows) = scanned("today");
        let now = 20_000 * 86_400 + 18 * 3600;
        let mut list: Vec<Row> = rows.values().take(1).cloned().collect();
        list.resize(3, list[0].clone());
        for (r, ago) in list.iter_mut().zip([60, 5 * 3600, 20 * 3600]) {
            r.t = now - ago;
        }
        let calls = |since: i64, k: &str| {
            let rep = report(list.iter(), &prices(PRICES_JSON), now, since, None);
            rep.field(k).unwrap().num_of("calls")
        };
        // One call in the last hour, two today, and one yesterday.
        for (since, total) in [(3600, 1.0), (7 * 86_400, 3.0)] {
            assert_eq!(calls(since, "total"), Some(total));
            assert_eq!(calls(since, "today_total"), Some(2.0), "since {since}");
        }
    }

    #[test]
    fn codex_counts_the_growth_of_its_running_total() {
        let (_d, rows) = scanned("codex");
        let cx: Vec<&Row> = rows.values().filter(|r| r.source == "codex").collect();
        // Totals 1000 then 1000 again (a repeat) then 1600: two calls. Then a compaction: its call is only in its
        // record, not in the total. The record that a `token_count` claimed adds nothing.
        assert_eq!(cx.len(), 3);
        let sum: u64 = cx.iter().map(|r| r.c.total()).sum();
        assert_eq!(sum, 1600 + 450);
        let z = by_id(&rows, "codex:resp_compact");
        assert_eq!((z.c.input, z.c.cr, z.c.output), (100, 300, 50));
        assert!(cx
            .iter()
            .all(|r| r.model == "gpt-test" && r.project == "proj"));
        assert_eq!(cx.iter().map(|r| r.c.cr).sum::<u64>(), 500 + 300);
    }

    /// A flock belongs to the open file, and a child that another test thread spawns holds a copy of every open
    /// descriptor until its exec, close-on-exec ones too. So a lock this thread dropped can stay held for a moment (on
    /// a loaded box, longer). Retry that one refusal for a bounded time: a lock that is never released still fails the
    /// test.
    fn unlocked<T>(mut f: impl FnMut() -> Result<T, String>) -> T {
        let started = Instant::now();
        loop {
            match f() {
                Err(e)
                    if e.contains("scan is running")
                        && started.elapsed() < Duration::from_secs(20) =>
                {
                    std::thread::sleep(Duration::from_millis(50))
                }
                r => break r.unwrap(),
            }
        }
    }

    #[test]
    fn a_second_scan_adds_nothing_and_resumes_from_the_offset() {
        let (dir, rows) = scanned("again");
        let before = std::fs::read(dir.join("rows.jsonl")).unwrap();
        // The lock refuses a scan while another holder has it. `lock` waits: see the retry below for why.
        let held = File::open(dir.join("scan.lock")).unwrap();
        held.lock().unwrap();
        let busy = scan(&dir, &places(), Duration::from_secs(60), 1 << 30).unwrap_err();
        assert!(
            busy.contains("another boldos tokens scan is running"),
            "{busy}"
        );
        drop(held);
        let sc = unlocked(|| scan(&dir, &places(), Duration::from_secs(60), 1 << 30));
        assert_eq!((sc.files_read, sc.rows_written), (0, 0));
        assert_eq!(std::fs::read(dir.join("rows.jsonl")).unwrap(), before);
        assert_eq!(load_rows(&dir).unwrap().map, rows);
    }

    #[test]
    fn a_bad_file_or_line_is_skipped_and_costs_no_row() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp("bad-home");
        let proj = home.join(".claude/projects/p");
        std::fs::create_dir_all(&proj).unwrap();
        let from = fixtures().join("home/.claude/projects");
        let mut all = vec![];
        walk(&from, &mut all, &mut vec![]);
        // `a` cannot be opened; `b`, after it in the order, is read, and its offset is saved.
        for name in ["a.jsonl", "b.jsonl"] {
            std::fs::copy(&all[0], proj.join(name)).unwrap();
        }
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(proj.join("a.jsonl"), closed).unwrap();
        let places = Places {
            home: home.to_path_buf(),
            claude_config: None,
            codex_home: None,
        };
        let dir = tmp("bad");
        let go = || scan(&dir, &places, Duration::from_secs(60), 1 << 30);
        let sc = unlocked(go);
        assert_eq!((sc.files_read, sc.unread.len()), (1, 1));
        assert!(sc.rows_written > 0);
        assert_eq!(unlocked(go).files_read, 0);

        // A line cut inside a character takes no later row with it, and a compaction keeps every row and that line.
        let mut store = unlocked(|| Store::open(&dir));
        let before = load_rows(&dir).unwrap().map;
        let cut = b"{\"id\":\"\xc3";
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.join("rows.jsonl"))
            .unwrap();
        f.write_all(cut).unwrap();
        let mut new = before.values().next().unwrap().clone();
        new.id = "claude:msg_LATER:req".to_string();
        store.append(&[new.clone()]).unwrap();
        for _ in 0..2 {
            store.compact().unwrap();
            let now = load_rows(&dir).unwrap();
            assert_eq!(now.unread, [cut.to_vec()]);
            assert_eq!(now.map.len(), before.len() + 1);
            assert_eq!(now.map[&new.key()], new);
        }
    }

    #[test]
    fn importing_the_same_export_twice_adds_nothing() {
        let (dir, _) = scanned("export");
        let file = dir.join("out.export");
        export(&dir, &file).unwrap();
        // Another Mac's store.
        let other = tmp("import");
        save_state(
            &other,
            &State {
                machine: "mac-b".into(),
                ..State::default()
            },
        )
        .unwrap();
        // A scan holds the store: the import waits its turn, or a compaction could drop its rows.
        let held = File::create(other.join("scan.lock")).unwrap();
        held.lock().unwrap();
        let busy = import(&other, &file).unwrap_err();
        assert!(
            busy.contains("another boldos tokens scan is running"),
            "{busy}"
        );
        drop(held);
        let (seen, added) = unlocked(|| import(&other, &file));
        assert!(seen > 0 && added == seen);
        let once = std::fs::read(other.join("rows.jsonl")).unwrap();
        let (_, again) = unlocked(|| import(&other, &file));
        assert_eq!(again, 0);
        assert_eq!(std::fs::read(other.join("rows.jsonl")).unwrap(), once);
        // Its own export is refused on the Mac that made it.
        assert!(import(&dir, &file).unwrap_err().contains("this Mac"));
        // A row with a text field it does not know refuses the whole file.
        let bad = dir.join("bad.export");
        let text = std::fs::read_to_string(&file).unwrap();
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        lines[1] = lines[1].replacen('{', "{\"prompt\":\"x\",", 1);
        std::fs::write(&bad, lines.join("\n")).unwrap();
        let third = tmp("import3");
        save_state(
            &third,
            &State {
                machine: "mac-c".into(),
                ..State::default()
            },
        )
        .unwrap();
        assert!(import(&third, &bad).unwrap_err().contains("unknown key"));
        assert!(!third.join("rows.jsonl").exists());
    }

    #[test]
    fn no_text_from_a_transcript_reaches_the_store() {
        let (dir, rows) = scanned("canary");
        assert!(rows.len() >= 5, "the fixtures were read: {}", rows.len());
        for f in ["rows.jsonl", "files.json"] {
            let text = std::fs::read_to_string(dir.join(f)).unwrap();
            assert!(!text.contains("CANARY"), "{f} holds transcript text");
            // Paths are never stored: a project is its folder name only.
            assert!(!text.contains("/Users/"), "{f} holds a path");
        }
        // Negative control: the fixtures do hold the canary, in prompts, replies, tool output and paths.
        let mut all = vec![];
        walk(&fixtures().join("home"), &mut all, &mut vec![]);
        let n = all
            .iter()
            .filter(|p| std::fs::read_to_string(p).unwrap().contains("CANARY"))
            .count();
        assert!(n >= 3, "{n}");
    }

    #[test]
    fn price_keys_parse() {
        assert_eq!(price_key("claude-haiku-4-5-20251001"), "claude-haiku-4-5");
        assert_eq!(price_key("claude-opus-5-5[1m]"), "claude-opus-5-5");
        assert_eq!(price_key("gpt-6.3-astra"), "gpt-6.3-astra");
        assert_eq!(clean("a\u{1b}[31mb"), "a_[31mb");
        // The table parses, with a date, and every row is used.
        let p = prices(PRICES_JSON);
        assert!(!p.date.is_empty() && p.models.len() >= 10);
        // `--by` takes the verb table's values.
        let v = bold_proto::verb::find("tokens").unwrap();
        let by = v.args.iter().find(|a| a.name == "by").unwrap();
        assert_eq!(by.kind, bold_proto::verb::ArgKind::Enum(&BY));
        // The long-prompt rate of a tiered model.
        let small = Counts {
            input: 1000,
            ..Counts::default()
        };
        let big = Counts {
            input: 200_000,
            ..Counts::default()
        };
        let r = |c| cost(&p, "claude-haiku-5-5", &c).unwrap();
        assert!((r(big) / r(small) - 200.0 * 5.0).abs() < 1e-9);
    }
}
