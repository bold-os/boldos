//! `boldos secret`: the CLI side of the vault (R1.3, `docs/parts/secrets.md`).
//!
//! - The verbs (`list`, `peek`, `check`, `add`, `rotate`, `remove`, `grant`, `revoke`) go to helperd like any
//!   verb. `add`, `rotate` and `check` take their value from a hidden prompt on the terminal, or from stdin with
//!   `--stdin`; never from argv or the environment.
//! - `secret run [--only a,b] [--env-file F] [--as SUBJECT] [--no-mask] -- CMD...` puts the values of the
//!   `bold://<name>` references in the environment (and the env file) into one child's environment, and masks
//!   them in its stdout and stderr. It is the one user of `secret.resolve`.
//! - `secret redact` filters stdin to stdout; `secret hook` is the Claude Code PostToolUse hook.
//! - `secret scan [--staged]` finds keys in `.env` files and shell rc files (or in the staged git tree) and, at a
//!   terminal, offers to move each one into the vault and leave a reference in its place.
//!
//! None of these prints a value. Only `run`'s child gets one, in its environment.

use crate::child;
use crate::helper::{self, Helper};
use crate::prompt::{self, Human};
use bold_proto::envelope::{Envelope, Request, Response};
use bold_proto::json::{self, arr, n, obj, s, Value};
use bold_proto::secrets::{self as rules, MASK_MIN, REF_PREFIX};
use bold_proto::verb::{self, ArgKind, REDACT_TEXT_MAX, SECRET_VALUE_MAX};
use bold_proto::{exit, ExitCode};
use nix::sys::signal::Signal;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The answer to a value given on the command line. It never quotes the word.
pub const NO_ARGV: &str = "a secret value never comes from the command line (ps and the shell history would keep it): boldos asks for it on the terminal, or reads it from stdin with --stdin";

/// The `boldos secret` words that are commands here, not verbs (the skill test reads it).
#[cfg(test)]
pub const LOCAL: [&str; 3] = ["run", "hook", "redact"];

/// `boldos secret ...` (`rest[0]` is `secret`).
pub fn cmd(
    rest: &[String],
    json_mode: bool,
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match rest.get(1).map(String::as_str) {
        // `secret run` is taken before any other parsing (`main::run`), so its command keeps every word.
        Some("run") => run(&rest[2..], helper, err),
        Some("hook") => hook(helper, &mut std::io::stdin().lock(), out),
        Some("redact") if rest.len() == 2 => redact_cmd(
            helper,
            &mut std::io::stdin().lock(),
            out,
            err,
            &mut std::thread::sleep,
        ),
        Some("scan") => scan_cmd(&rest[2..], json_mode, helper, out, err),
        Some("resolve") => crate::usage(
            err,
            "secret resolve is not a command: `boldos secret run` resolves bold:// references for one child process",
        ),
        _ => verb_cmd(rest, json_mode, helper, out, err),
    }
}

/// A secret verb through helperd. A value verb fills its value first (`--stdin` or the hidden prompt).
fn verb_cmd(
    rest: &[String],
    json_mode: bool,
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let piped = rest.iter().any(|a| a == "--stdin");
    let words: Vec<String> = rest.iter().filter(|a| *a != "--stdin").cloned().collect();
    let Some((v, tail)) = crate::resolve(&words) else {
        return crate::usage(err, &crate::unknown_command(&words));
    };
    let mut args = match crate::build_args(v, tail) {
        Ok(a) => a,
        Err(m) => return crate::usage(err, &m),
    };
    let spec = v
        .args
        .iter()
        .find(|a| matches!(a.kind, ArgKind::SecretBytes { .. }));
    match spec {
        Some(spec) => {
            let name = args.str_of("secret").unwrap_or_default();
            let twice = v.name != "secret.check";
            let value = if piped {
                read_stdin_value()
            } else if helper::on_terminal() {
                prompt::Tty::open()
                    .ok()
                    .and_then(|mut t| ask_value(&mut t, &name, twice))
                    .ok_or("no value was given".to_string())
            } else {
                let run = format!("boldos {} {name}", v.name.replace('.', " "));
                return crate::needs_terminal(v.name, &run, json_mode, out, err);
            };
            match value {
                Ok(val) => args.set(spec.name, s(&val)),
                Err(m) => return crate::usage(err, &m),
            }
        }
        None if piped => {
            return crate::usage(err, "--stdin is only for secret add, rotate and check");
        }
        None => {}
    }
    crate::cmd_verb(v, args, json_mode, helper, out, err)
}

/// The most a command reads from stdin (a hook's input, a text to redact).
const INPUT_MAX: u64 = 16 * 1024 * 1024;

/// One value from stdin: one trailing newline is dropped, nothing else is changed.
fn read_stdin_value() -> Result<String, String> {
    let mut v = String::new();
    std::io::stdin()
        .lock()
        .take(SECRET_VALUE_MAX as u64 + 3)
        .read_to_string(&mut v)
        .map_err(|_| "the value on stdin is not UTF-8".to_string())?;
    let v = v
        .strip_suffix("\r\n")
        .or_else(|| v.strip_suffix('\n'))
        .unwrap_or(&v)
        .to_string();
    if v.is_empty() || v.len() > SECRET_VALUE_MAX {
        return Err(format!(
            "the value on stdin must be 1 to {SECRET_VALUE_MAX} bytes"
        ));
    }
    Ok(v)
}

/// The hidden prompt: the value, and again to confirm when `twice`. At most three rounds; `None` when the person
/// cancels or gives up.
pub fn ask_value(human: &mut dyn Human, name: &str, twice: bool) -> Option<String> {
    for _ in 0..3 {
        let first = human.ask_hidden(&format!("Value of {name} (hidden, then Enter): "))?;
        if first.is_empty() {
            human.say("Nothing was typed.");
            continue;
        }
        if !twice {
            return Some(first);
        }
        let again = human.ask_hidden("Again, to confirm: ")?;
        if first == again {
            return Some(first);
        }
        human.say("The two do not match.");
    }
    None
}

/// One helper call as the command line. With no answer it is an `Err`: the exit code, and words for the person.
fn call(helper: &dyn Helper, verb_name: &str, args: Value) -> Result<Response, (ExitCode, String)> {
    let req = Request {
        tty: helper::on_terminal(),
        ..helper::request(verb_name, args)
    };
    helper.call(&req).map_err(|e| e.parts())
}

fn error_of(r: &Response) -> String {
    r.envelope
        .error
        .clone()
        .unwrap_or_else(|| format!("exit {}", r.exit.code()))
}

// ── redaction ───────────────────────────────────────────────────────────────────────────────────

/// Where the first piece of `text` ends at the latest. None: the whole text is one piece.
fn piece_end(text: &str) -> Option<usize> {
    let mut size = 0;
    text.char_indices()
        .find(|(_, c)| {
            size += match c {
                '\n' | '\r' | '\t' => 1,
                '\0'..='\x1f' => 3,
                _ => c.len_utf8(),
            };
            size > REDACT_TEXT_MAX
        })
        .map(|(i, _)| i)
}

/// `text` cut into pieces of at most `REDACT_TEXT_MAX` bytes, at line ends where it can (a value inside one line
/// stays whole unless the line itself is longer than a piece). A piece must also fit a request line after JSON escaping:
/// that makes a character at most twice as long, but most control characters take 6 bytes, so each counts as 3 (`piece_end`).
fn pieces(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(mut cut) = piece_end(rest) {
        if let Some(nl) = rest[..cut].rfind('\n') {
            cut = nl + 1;
        }
        out.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// The vault's exact values (`secret.redact`), then the patterns for keys the vault does not hold. Returns the
/// text and how many places changed kind (vault names and pattern ids). A text shorter than `MASK_MIN` is
/// returned as it is. `pause` runs between two calls.
fn redact_text(
    helper: &dyn Helper,
    text: &str,
    pause: &mut dyn FnMut(),
) -> Result<(String, Vec<String>), (ExitCode, String)> {
    if text.len() < MASK_MIN {
        return Ok((text.to_string(), Vec::new()));
    }
    let mut out = String::with_capacity(text.len());
    let mut found: Vec<String> = Vec::new();
    for (i, p) in pieces(text).into_iter().enumerate() {
        if i > 0 {
            pause();
        }
        let r = call(helper, "secret.redact", obj(vec![("text", s(p))]))?;
        if r.exit != ExitCode::Ok {
            return Err((r.exit, error_of(&r)));
        }
        let d = r.envelope.data.unwrap_or(Value::Null);
        out.push_str(&d.str_of("text").unwrap_or_default());
        for h in d.items("hits") {
            if let Some(h) = h.as_str().filter(|h| !found.iter().any(|f| f == h)) {
                found.push(h.to_string());
            }
        }
    }
    let (out, ids) = rules::redact_patterns(&out);
    found.extend(ids.iter().map(|i| format!("unknown-{i}")));
    Ok((out, found))
}

/// The most `secret.redact` calls that one `secret redact` makes in a minute. The rest of helperd's budget is for the
/// hook, which has only the patterns when the budget is spent.
const REDACT_SHARE: usize = rules::REDACTS_PER_MIN / 2;

/// `boldos secret redact`: `input` to `out`. A text of more pieces than `REDACT_SHARE` is sent at that rate.
fn redact_cmd(
    helper: &dyn Helper,
    input: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
    sleep: &mut dyn FnMut(Duration),
) -> i32 {
    let mut text = String::new();
    let read = input.take(INPUT_MAX + 1).read_to_string(&mut text);
    // Never a cut copy: the owner would keep it as the whole text.
    if text.len() as u64 > INPUT_MAX || read.is_err() {
        return crate::usage(
            err,
            "secret redact reads UTF-8 text of at most 16 MiB on stdin; nothing was written",
        );
    }
    let calls = pieces(&text).len();
    let mut wait = Duration::ZERO;
    if calls > REDACT_SHARE {
        wait = Duration::from_secs(60) / REDACT_SHARE as u32;
        let _ = writeln!(
            err,
            "boldos: a long text goes to the vault slowly: this takes about {} minutes",
            calls.div_ceil(REDACT_SHARE)
        );
    }
    let mut pause = || {
        if !wait.is_zero() {
            sleep(wait);
        }
    };
    match redact_text(helper, &text, &mut pause) {
        Ok((t, _)) => match write!(out, "{t}").and_then(|()| out.flush()) {
            Ok(()) => 0,
            Err(e) => output_lost(err, &e),
        },
        Err((code, m)) => {
            let _ = writeln!(err, "boldos: {m}");
            code.code()
        }
    }
}

/// The PostToolUse hook (`share/skill/boldos/hooks/`). It reads the hook's JSON on stdin and, when a string in
/// `tool_response` holds a vault value or a known key pattern, prints `updatedToolOutput`: the same shape with
/// those strings redacted. With nothing to redact, or input it cannot read, it prints nothing (the output is
/// unchanged) and exits 0: the hook never blocks a tool. When helperd cannot be reached, only the patterns run.
pub fn hook(helper: &dyn Helper, input: &mut dyn Read, out: &mut dyn Write) -> i32 {
    let mut text = String::new();
    if input.take(INPUT_MAX).read_to_string(&mut text).is_err() {
        return 0;
    }
    let Some(resp) = json::parse(&text)
        .ok()
        .and_then(|v| v.field("tool_response").cloned())
    else {
        return 0;
    };
    let mut found: Vec<String> = Vec::new();
    let mut vault_ok = true;
    let mut one = |t: &str| -> String {
        if vault_ok {
            match redact_text(helper, t, &mut || {}) {
                Ok((r, f)) => {
                    found.extend(f);
                    return r;
                }
                Err(_) => vault_ok = false,
            }
        }
        let (r, ids) = rules::redact_patterns(t);
        found.extend(ids.iter().map(|i| format!("unknown-{i}")));
        r
    };
    let new = walk(&resp, &mut one);
    if new == resp {
        return 0;
    }
    found.sort();
    found.dedup();
    let note = format!(
        "BoldOS replaced secret values in this output with [secret:<name>] ({}). Do not try to recover them. Use a bold://<name> reference with `boldos secret run`, or prove a match with `boldos secret check <name>`.",
        found.join(", ")
    );
    let reply = obj(vec![(
        "hookSpecificOutput",
        obj(vec![
            ("hookEventName", s("PostToolUse")),
            ("updatedToolOutput", new),
            ("additionalContext", s(&note)),
        ]),
    )]);
    let _ = writeln!(out, "{}", json::to_string(&reply));
    0
}

/// Every string in `v` through `f`, the shape kept.
fn walk(v: &Value, f: &mut dyn FnMut(&str) -> String) -> Value {
    match v {
        Value::Str(t) => Value::Str(f(t)),
        Value::Arr(a) => Value::Arr(a.iter().map(|x| walk(x, f)).collect()),
        Value::Obj(kv) => Value::Obj(kv.iter().map(|(k, x)| (k.clone(), walk(x, f))).collect()),
        other => other.clone(),
    }
}

// ── run ─────────────────────────────────────────────────────────────────────────────────────────

/// What `secret run` was asked to do.
#[derive(Debug, Default, PartialEq)]
struct RunArgs {
    only: Option<Vec<String>>,
    env_files: Vec<String>,
    subject: Option<String>,
    no_mask: bool,
    command: Vec<String>,
}

fn run_args(words: &[String]) -> Result<RunArgs, String> {
    let mut a = RunArgs::default();
    let mut it = words.iter();
    while let Some(w) = it.next() {
        let mut take = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match w.as_str() {
            "--" => {
                a.command = it.cloned().collect();
                break;
            }
            "--only" => {
                a.only = Some(take("--only")?.split(',').map(String::from).collect());
            }
            "--env-file" => a.env_files.push(take("--env-file")?),
            "--as" => a.subject = Some(take("--as")?),
            "--no-mask" => a.no_mask = true,
            x => return Err(format!("unknown option '{x}' (secret run takes --only, --env-file, --as, --no-mask, then -- and the command)")),
        }
    }
    if a.command.is_empty() {
        return Err("usage: boldos secret run [--only a,b] [--env-file F] [--as SUBJECT] [--no-mask] -- CMD...".to_string());
    }
    Ok(a)
}

/// `KEY=VALUE` lines of an env file (`export ` allowed, `#` comments, one level of quotes).
fn env_file(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix("export ").unwrap_or(l).trim_start();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = ['"', '\'']
                .iter()
                .find_map(|q| v.strip_prefix(*q).and_then(|x| x.strip_suffix(*q)))
                .unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

/// `boldos secret run`: resolve each `bold://<name>` reference (the environment, then each env file), start the
/// command with the values in its environment only, and mask them in its output. Exit: the command's own code
/// (128 + the signal when a signal ended it), or a boldos code when it could not start or its output was lost.
fn run(words: &[String], helper: &dyn Helper, err: &mut dyn Write) -> i32 {
    let a = match run_args(words) {
        Ok(a) => a,
        Err(m) => return crate::usage(err, &m),
    };
    if a.no_mask && !std::io::stdout().is_terminal() {
        let _ = writeln!(
            err,
            "boldos: --no-mask needs a terminal on stdout: unmasked output must not land in a file or an agent's transcript"
        );
        return ExitCode::RefusedByPolicy.code();
    }
    let mut env: Vec<(String, String)> = std::env::vars_os()
        // A name or a value that is not UTF-8 is no reference. The command inherits it as it is.
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(_, v)| v.starts_with(REF_PREFIX))
        .collect();
    for f in &a.env_files {
        match std::fs::read_to_string(f) {
            Ok(t) => env.extend(env_file(&t)),
            Err(e) => return crate::usage(err, &format!("cannot read --env-file {f}: {e}")),
        }
    }
    let resolve_spec = verb::find("secret.resolve").expect("in the table");
    let mut values: Vec<(String, String)> = Vec::new();
    let mut child_env: Vec<(String, String)> = Vec::new();
    for (k, v) in env {
        let Some(name) = v.strip_prefix(REF_PREFIX) else {
            child_env.push((k, v));
            continue;
        };
        if a.only
            .as_ref()
            .is_some_and(|o| !o.iter().any(|x| x == name))
        {
            continue;
        }
        let value = match values.iter().find(|(n, _)| n == name) {
            Some((_, v)) => v.clone(),
            None => {
                let mut args = obj(vec![("secret", s(name))]);
                if let Some(who) = &a.subject {
                    args.set("subject", s(who));
                }
                if let Err(m) = verb::validate_args(resolve_spec, &args) {
                    return crate::usage(err, &format!("{k}: {m}"));
                }
                let r = match call(helper, "secret.resolve", args) {
                    Ok(r) => r,
                    Err((code, m)) => {
                        let _ = writeln!(err, "boldos: {m}");
                        return code.code();
                    }
                };
                let got = r.envelope.data.as_ref().and_then(|d| d.str_of("value"));
                match (r.exit, got) {
                    (ExitCode::Ok, Some(v)) => {
                        values.push((name.to_string(), v.clone()));
                        v
                    }
                    _ => {
                        let _ = writeln!(err, "boldos: {k} ({name}): {}", error_of(&r));
                        if let Some(h) = &r.envelope.suggestion {
                            let _ = writeln!(err, "  try: {h}");
                        }
                        return r.exit.code().max(1);
                    }
                }
            }
        };
        child_env.push((k, value));
    }
    if values.is_empty() {
        return crate::usage(
            err,
            "no bold://<name> reference to resolve in the environment or the env files",
        );
    }
    let mut cmd = std::process::Command::new(&a.command[0]);
    cmd.args(&a.command[1..]).envs(child_env);
    if !a.no_mask {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "boldos: cannot start {}: {e}", a.command[0]);
            return ExitCode::Internal.code();
        }
    };
    // Only now, so that the command does not inherit the blocked signals.
    let stops = child::catch_stops();
    let pid = nix::unistd::Pid::from_raw(child.id() as i32);
    let pumps: Vec<std::thread::JoinHandle<std::io::Result<()>>> = [
        child
            .stdout
            .take()
            .map(|o| pump(Box::new(o), Box::new(std::io::stdout()), &values)),
        child
            .stderr
            .take()
            .map(|e| pump(Box::new(e), Box::new(std::io::stderr()), &values)),
    ]
    .into_iter()
    .flatten()
    .collect();
    // Until the command has ended and its output is written. TERM and HUP go to the command; the terminal gives it
    // INT (Ctrl-C) by itself. A stop after the command ended ends the wait for a process that still holds its output.
    let mut code = None;
    while code.is_none() || !pumps.iter().all(|p| p.is_finished()) {
        if code.is_none() {
            code = match child.try_wait() {
                Ok(st) => st.map(|st| {
                    use std::os::unix::process::ExitStatusExt;
                    st.code()
                        .unwrap_or_else(|| exit::SIGNAL_BASE + st.signal().unwrap_or(0))
                }),
                Err(e) => {
                    let _ = writeln!(err, "boldos: waiting for the command failed: {e}");
                    return ExitCode::Internal.code();
                }
            };
        }
        match stops.as_ref().and_then(|s| s.try_recv().ok()) {
            Some(sg) if code.is_some() => return exit::SIGNAL_BASE + sg as i32,
            Some(sg) if sg != Signal::SIGINT => {
                let _ = nix::sys::signal::kill(pid, sg);
            }
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let lost = pumps.into_iter().find_map(|p| p.join().ok()?.err());
    match (code, lost) {
        (Some(0), Some(e)) => output_lost(err, &e),
        (code, _) => code.unwrap_or(ExitCode::Internal.code()),
    }
}

/// The output could not be written. The reader's own end (a closed pipe, as in `| head`) is not a fault.
fn output_lost(err: &mut dyn Write, e: &std::io::Error) -> i32 {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        return 0;
    }
    let _ = writeln!(err, "boldos: the output is not complete: {e}");
    ExitCode::Internal.code()
}

/// Copy `from` to `to` through a `Masker`, on its own thread. It ends at the first error, and then the command gets
/// a broken pipe at its next write.
fn pump(
    mut from: Box<dyn Read + Send>,
    mut to: Box<dyn Write + Send>,
    values: &[(String, String)],
) -> std::thread::JoinHandle<std::io::Result<()>> {
    let mut m = Masker::new(values);
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            let k = match from.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                k => k?,
            };
            let text = if k == 0 {
                m.finish()
            } else {
                m.feed(&buf[..k])
            };
            to.write_all(&text)?;
            to.flush()?;
            if k == 0 {
                return Ok(());
            }
        }
    })
}

/// The stream mask of `secret run`: each value of `MASK_MIN` or more bytes becomes `[secret:<name>]`, longest
/// first, also when it arrives split across reads. It holds back only a tail that could still be the start of a
/// value, so ordinary output is not delayed.
pub struct Masker {
    values: Vec<(Vec<u8>, Vec<u8>)>,
    buf: Vec<u8>,
}

impl Masker {
    pub fn new(values: &[(String, String)]) -> Masker {
        let mut v: Vec<(Vec<u8>, Vec<u8>)> = values
            .iter()
            .filter(|(_, x)| x.len() >= MASK_MIN)
            .map(|(n, x)| (x.as_bytes().to_vec(), format!("[secret:{n}]").into_bytes()))
            .collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.0.len()));
        Masker {
            values: v,
            buf: Vec::new(),
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(data);
        self.drain(false)
    }

    pub fn finish(&mut self) -> Vec<u8> {
        self.drain(true)
    }

    fn drain(&mut self, all: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.buf.len());
        let mut i = 0;
        while i < self.buf.len() {
            let rest = &self.buf[i..];
            // A tail that is the start of a longer value waits for more bytes (unless the stream ended), also when it
            // is a whole shorter value.
            let starts = |v: &[u8]| v.len() > rest.len() && v.starts_with(rest);
            if !all && self.values.iter().any(|(v, _)| starts(v)) {
                break;
            }
            if let Some((v, r)) = self.values.iter().find(|(v, _)| rest.starts_with(v)) {
                out.extend_from_slice(r);
                i += v.len();
                continue;
            }
            out.push(self.buf[i]);
            i += 1;
        }
        self.buf.drain(..i);
        out
    }
}

// ── scan ────────────────────────────────────────────────────────────────────────────────────────

/// One secret-looking token: where it is, which rule found it, and the assignment's name when it has one.
#[derive(Clone, Debug)]
struct Finding {
    file: String,
    path: Option<PathBuf>,
    line: usize,
    rule: String,
    var: Option<String>,
    start: usize,
    end: usize,
    length: usize,
    peek: Option<String>,
}

impl Finding {
    fn to_json(&self) -> Value {
        obj(vec![
            ("file", s(&self.file)),
            ("line", n(self.line as f64)),
            ("rule", s(&self.rule)),
            ("var", json::opt_s(&self.var)),
            ("length", n(self.length as f64)),
            ("peek", json::opt_s(&self.peek)),
        ])
    }
}

/// The shell files that often hold an exported key, under the home directory.
const RC_FILES: [&str; 7] = [
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".config/fish/config.fish",
];

/// The findings of one text.
fn scan_text(file: &str, path: Option<&Path>, text: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let assign = rules::assignment(line);
        let mut hits: Vec<(String, usize, usize)> = rules::find(line)
            .into_iter()
            .map(|h| (h.rule.to_string(), h.start, h.end))
            .collect();
        if let Some(v) = &assign {
            if !hits.iter().any(|(_, a, z)| *a < v.end && v.start < *z) {
                hits.push(("assignment".to_string(), v.start, v.end));
            }
        }
        for (rule, a, z) in hits {
            let var = assign
                .as_ref()
                .filter(|v| v.start <= a && z <= v.end)
                .map(|v| v.name.clone());
            out.push(Finding {
                file: file.to_string(),
                path: path.map(Path::to_path_buf),
                line: i + 1,
                rule,
                var,
                start: a,
                end: z,
                length: z - a,
                peek: rules::peek_text(&line[a..z]),
            });
        }
    }
    out
}

/// The most that `scan` reads of one file.
const SCAN_MAX: u64 = 1024 * 1024;

/// What a scan reads. A byte that is not UTF-8 is read as a mark, so it hides nothing else in its file.
#[derive(Default)]
struct Sources {
    texts: Vec<(String, Option<PathBuf>, String)>,
    /// The files that were not read, each with the reason: no finding there is known.
    skipped: Vec<(String, String)>,
}

impl Sources {
    /// One file, a link followed. No such file, or a folder, is nothing to read.
    fn add(&mut self, p: PathBuf) {
        let name = p.display().to_string();
        let read = || -> std::io::Result<Result<Vec<u8>, &str>> {
            let m = std::fs::metadata(&p)?;
            Ok(if !m.is_file() {
                Err("not an ordinary file")
            } else if m.len() > SCAN_MAX {
                Err("larger than 1 MiB")
            } else {
                Ok(std::fs::read(&p)?)
            })
        };
        match read() {
            Ok(Ok(t)) => {
                let t = String::from_utf8_lossy(&t).into_owned();
                self.texts.push((name, Some(p), t));
            }
            Ok(Err(_)) if p.is_dir() => {}
            Ok(Err(why)) => self.skipped.push((name, why.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => self.skipped.push((name, e.to_string())),
        }
    }
}

/// The texts to scan: the staged tree (`--staged`), or the `.env` files of the current directory and the
/// shell rc files in the home directory.
fn sources(staged: bool) -> Result<Sources, String> {
    let mut out = Sources::default();
    if staged {
        let names = std::process::Command::new("git")
            .args([
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--diff-filter=ACMRT",
            ])
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !names.status.success() {
            return Err("git diff --cached failed: is this a git work tree?".to_string());
        }
        for name in names.stdout.split(|c| *c == 0).filter(|x| !x.is_empty()) {
            let name = String::from_utf8_lossy(name).to_string();
            let blob = std::process::Command::new("git")
                .arg("show")
                .arg(format!(":{name}"))
                .output();
            match blob {
                Ok(o) if o.status.success() => {
                    let t = String::from_utf8_lossy(&o.stdout).into_owned();
                    out.texts.push((name, None, t));
                }
                _ => out
                    .skipped
                    .push((name, "git show gave no content".to_string())),
            }
        }
        return Ok(out);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(".")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == ".env" || n.starts_with(".env."))
        })
        .collect();
    files.sort();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        files.extend(RC_FILES.iter().map(|f| home.join(f)));
    }
    for p in files {
        out.add(p);
    }
    Ok(out)
}

/// The report: every finding, without a value. MCP uses this too (report only, no offer).
fn scan_report(staged: bool) -> (ExitCode, Envelope, Vec<Finding>) {
    let mut e = Envelope::new("secret.scan", true);
    let src = match sources(staged) {
        Ok(src) => src,
        Err(m) => {
            e.ok = false;
            e.error = Some(m);
            return (ExitCode::Usage, e, Vec::new());
        }
    };
    let findings: Vec<Finding> = src
        .texts
        .iter()
        .flat_map(|(f, p, t)| scan_text(f, p.as_deref(), t))
        .collect();
    e.ok = findings.is_empty();
    if !findings.is_empty() {
        e.next = vec![
            "run `boldos secret scan` in a terminal to move each key into the vault".to_string(),
        ];
    }
    e.data = Some(obj(vec![
        ("files", n(src.texts.len() as f64)),
        (
            "skipped",
            arr(src
                .skipped
                .iter()
                .map(|(f, why)| obj(vec![("file", s(f)), ("why", s(why))]))
                .collect()),
        ),
        (
            "findings",
            arr(findings.iter().map(Finding::to_json).collect()),
        ),
    ]));
    let code = if findings.is_empty() {
        ExitCode::Ok
    } else {
        ExitCode::VerifyFailed
    };
    (code, e, findings)
}

/// `boldos secret scan [--staged]`. At a terminal, without `--json` or `--staged`, each assignment found in a
/// file is offered for a move: add it to the vault, prove it with `check`, then put `bold://<name>` in its place.
fn scan_cmd(
    words: &[String],
    json_mode: bool,
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let staged = match words {
        [] => false,
        [f] if f == "--staged" => true,
        _ => return crate::usage(err, "usage: boldos secret scan [--staged] [--json]"),
    };
    let (code, e, findings) = scan_report(staged);
    if json_mode {
        let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
        return code.code();
    }
    if let Some(m) = &e.error {
        let _ = writeln!(err, "boldos: {m}");
        return code.code();
    }
    for f in &findings {
        let _ = writeln!(
            out,
            "{}:{} {} {} ({} characters) {}",
            crate::plain_text(&f.file),
            f.line,
            f.var.as_deref().unwrap_or("-"),
            f.rule,
            f.length,
            f.peek.as_deref().unwrap_or("[hidden]")
        );
    }
    let data = e.data.as_ref().unwrap_or(&Value::Null);
    let skipped: Vec<&Value> = data.items("skipped").collect();
    for f in &skipped {
        let _ = writeln!(
            out,
            "not read: {} ({})",
            crate::plain_text(&f.str_of("file").unwrap_or_default()),
            crate::plain_text(&f.str_of("why").unwrap_or_default())
        );
    }
    if findings.is_empty() {
        let _ = writeln!(
            out,
            "no keys found{}",
            if skipped.is_empty() {
                ""
            } else {
                " in the files that were read"
            }
        );
        return 0;
    }
    let tty = prompt::Tty::open().ok().filter(|_| helper::on_terminal());
    let Some(mut human) = tty.filter(|_| !staged) else {
        return code.code();
    };
    let left = findings
        .iter()
        .filter(|f| !offer(&mut human, helper, f, out))
        .count();
    if left == 0 {
        let _ = writeln!(out, "every key found is in the vault now");
        0
    } else {
        ExitCode::VerifyFailed.code()
    }
}

/// The vault name for an assignment: its name in lower case, `_` as `-`, at most 40 bytes.
fn vault_name(var: &str) -> String {
    let n: String = var
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' { '-' } else { c })
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .take(40)
        .collect();
    n.trim_start_matches('-').to_string()
}

/// Is the finding all of the value that `line` assigns? A reference in place of a part would lose the rest.
fn is_whole_value(f: &Finding, line: &str) -> bool {
    rules::assignment(line).is_some_and(|v| {
        v.whole && Some(&v.name) == f.var.as_ref() && (v.start, v.end) == (f.start, f.end)
    })
}

/// Offer one finding for a move. True when it moved.
fn offer(human: &mut dyn Human, helper: &dyn Helper, f: &Finding, out: &mut dyn Write) -> bool {
    let (Some(var), Some(path)) = (&f.var, &f.path) else {
        return false;
    };
    // The value as the file holds it now; None when it is not all of what the line assigns.
    let read = || {
        let text = std::fs::read_to_string(path).ok()?;
        let line = text.lines().nth(f.line - 1)?;
        is_whole_value(f, line).then(|| line[f.start..f.end].to_string())
    };
    if path.is_symlink() {
        human.say(&format!(
            "{var} ({}:{}) stays: the file is a link, and BoldOS does not write through one. Move it by hand.",
            f.file, f.line
        ));
        return false;
    }
    if read().is_none() {
        human.say(&format!(
            "{var} ({}:{}) stays: the key is not the whole plain value on that line. Move it by hand.",
            f.file, f.line
        ));
        return false;
    }
    let name = vault_name(var);
    let q = format!(
        "Move {var} ({}:{}) into the vault as '{name}'? [y/N] ",
        f.file, f.line
    );
    if !human
        .ask(&q)
        .is_some_and(|a| a.trim().eq_ignore_ascii_case("y"))
    {
        return false;
    }
    let Some(value) = read() else {
        human.say("The file changed; skipped.");
        return false;
    };
    let args = |extra: Value| obj(vec![("secret", s(&name)), ("value", extra)]);
    let added = call(helper, "secret.add", args(s(&value)));
    match added {
        // The name exists: a second file with the same key, or a move that was cut. The check decides.
        Ok(r) if matches!(r.exit, ExitCode::Ok | ExitCode::StateConflict) => {}
        Ok(r) => {
            human.say(&format!("Not added: {}", error_of(&r)));
            return false;
        }
        Err((_, m)) => {
            human.say(&format!("Not added: {m}"));
            return false;
        }
    }
    let checked = call(helper, "secret.check", args(s(&value)));
    if !checked.is_ok_and(|r| r.exit == ExitCode::Ok) {
        human.say(&format!(
            "The vault did not confirm the same value as '{name}'; the file is not changed."
        ));
        return false;
    }
    match rewrite(path, f, &value, &format!("{REF_PREFIX}{name}")) {
        Ok(()) => {
            let _ = writeln!(
                out,
                "moved: {}:{} now reads {REF_PREFIX}{name}; run the tool with: boldos secret run -- <command>",
                f.file, f.line
            );
            true
        }
        Err(e) => {
            human.say(&format!(
                "The vault holds it, but the file was not changed: {e}"
            ));
            false
        }
    }
}

/// Put `with` in place of `value`, the finding `f` in `path`, by a temp file and a rename, keeping the mode. When the
/// file no longer holds `value` there, it is an error and nothing is written.
fn rewrite(path: &Path, f: &Finding, value: &str, with: &str) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut out = String::with_capacity(text.len());
    let mut found = false;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i + 1 == f.line && is_whole_value(f, l) && &l[f.start..f.end] == value {
            found = true;
            out.push_str(&l[..f.start]);
            out.push_str(with);
            out.push_str(&l[f.end..]);
        } else {
            out.push_str(l);
        }
    }
    if !found {
        return Err(std::io::Error::other(
            "it was saved meanwhile; run the scan again",
        ));
    }
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode() & 0o7777;
    bold_proto::fsx::write_atomic(path, out.as_bytes(), mode, true)
}

/// The MCP form of `secret.scan`: the report only.
pub fn mcp_scan(args: &Value) -> Response {
    let staged = args.is("staged");
    let (exit, envelope, _) = scan_report(staged);
    Response {
        id: String::new(),
        exit,
        envelope,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::HelperError;

    const VAL: &str = "sk-proj-MaskMeEverywhere0123456789abcdefghijKLMNOPQRSTUV";

    #[test]
    fn the_mask_catches_a_value_split_across_reads_and_lets_other_bytes_through() {
        let mut m = Masker::new(&[("openai".into(), VAL.into()), ("pin".into(), "1234".into())]);
        let mut out = Vec::new();
        let text = format!("key={VAL} pin=1234 end\n");
        for chunk in text.as_bytes().chunks(5) {
            out.extend(m.feed(chunk));
        }
        out.extend(m.finish());
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "key=[secret:openai] pin=1234 end\n");
        // A prefix of the value at the end of the stream is let out at finish, not lost.
        let mut m = Masker::new(&[("openai".into(), VAL.into())]);
        let held = m.feed(b"sk-proj-Ma");
        assert!(held.is_empty());
        assert_eq!(m.finish(), b"sk-proj-Ma");
    }

    #[test]
    fn scan_finds_keys_and_shows_no_value() {
        let gh = format!("ghp_{}", "Zz9".repeat(12));
        let text =
            format!("# a comment\nexport OPENAI_API_KEY={VAL}\nGH={gh}\nFINE=bold://openai\n");
        let f = scan_text(".env", None, &text);
        let rules: Vec<(&str, Option<&str>)> = f
            .iter()
            .map(|x| (x.rule.as_str(), x.var.as_deref()))
            .collect();
        assert_eq!(
            rules,
            [
                ("openai-project-key", Some("OPENAI_API_KEY")),
                ("github-pat", None)
            ]
        );
        let shown = json::to_string(&arr(f.iter().map(Finding::to_json).collect()));
        assert!(!shown.contains(VAL) && !shown.contains(&gh), "{shown}");
        assert_eq!(vault_name("OPENAI_API_KEY"), "openai-api-key");
    }

    #[test]
    fn a_link_is_read_and_a_file_that_is_not_read_is_named() {
        let d = std::env::temp_dir().join(format!("bscanlink{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".env.d")).unwrap();
        let mut text = format!("API_KEY={VAL}\n").into_bytes();
        text.extend(b"NAME=caf\xe9\n");
        std::fs::write(d.join("dotfiles"), text).unwrap();
        std::os::unix::fs::symlink("dotfiles", d.join(".zshrc")).unwrap();
        std::fs::write(d.join("big"), vec![b'x'; SCAN_MAX as usize + 1]).unwrap();
        let mut src = Sources::default();
        for f in [".zshrc", "big", "none", ".env.d"] {
            src.add(d.join(f));
        }
        assert_eq!(src.texts.len(), 1);
        assert_eq!(scan_text("x", None, &src.texts[0].2).len(), 1);
        assert_eq!(src.skipped.len(), 1, "{:?}", src.skipped);
        assert!(src.skipped[0].0.ends_with("/big"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_moved_key_leaves_a_reference_and_keeps_the_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("bscan{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(".env");
        std::fs::write(&p, format!("A=1\nOPENAI_API_KEY=\"{VAL}\"\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let f = scan_text(".env", Some(&p), &std::fs::read_to_string(&p).unwrap());
        assert!(is_whole_value(&f[0], &format!("OPENAI_API_KEY=\"{VAL}\"")));
        // A known key inside a longer value is found, and never offered for a move.
        let longer = format!("DB_PASSWORD=\"{VAL}#xyz\"");
        assert!(!is_whole_value(
            &scan_text(".env", None, &longer)[0],
            &longer
        ));
        rewrite(&p, &f[0], VAL, "bold://openai-api-key").unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "A=1\nOPENAI_API_KEY=\"bold://openai-api-key\"\n"
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn run_takes_its_flags_then_the_command() {
        let w = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let a = run_args(&w(&[
            "--only",
            "a,b",
            "--as",
            "agent:claude",
            "--",
            "env",
            "-i",
        ]))
        .unwrap();
        assert_eq!(a.only, Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(a.command, w(&["env", "-i"]));
        assert!(run_args(&w(&["env"])).is_err(), "the command follows --");
        assert_eq!(
            env_file("export A=\"bold://x\"\n# c\nB='y'\n"),
            [
                ("A".to_string(), "bold://x".to_string()),
                ("B".to_string(), "y".to_string())
            ]
        );
    }

    /// The hook keeps the tool's output shape and redacts only strings. The fake helper is unreachable here, so
    /// the patterns alone run (the vault side is covered in helperd's tests).
    #[test]
    fn the_hook_redacts_patterns_and_keeps_the_shape() {
        struct Down;
        impl Helper for Down {
            fn call(&self, _: &Request) -> Result<Response, HelperError> {
                Err(HelperError::Unreachable("test".into()))
            }
        }
        let gh = format!("ghp_{}", "Ab1".repeat(12));
        let input = format!(
            r#"{{"tool_name":"Bash","tool_response":{{"stdout":"t={gh}\n","stderr":"","interrupted":false,"isImage":false}}}}"#
        );
        let mut out = Vec::new();
        assert_eq!(hook(&Down, &mut input.as_bytes(), &mut out), 0);
        let v = json::parse(String::from_utf8(out).unwrap().trim()).unwrap();
        let h = v.field("hookSpecificOutput").unwrap();
        let o = h.field("updatedToolOutput").unwrap();
        assert_eq!(
            o.str_of("stdout").as_deref(),
            Some("t=[secret:unknown-github-pat]\n")
        );
        assert_eq!(o.get("interrupted").and_then(Value::as_bool), Some(false));
        // Nothing to redact: no output at all.
        let mut out = Vec::new();
        let clean = r#"{"tool_name":"Bash","tool_response":{"stdout":"hello world","stderr":""}}"#;
        hook(&Down, &mut clean.as_bytes(), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_mask_hides_a_longer_value_when_a_read_ends_after_its_start() {
        let vals = [
            ("key".to_string(), "Kq7Zt9Lm2Xw4".to_string()),
            ("pair".to_string(), "Kq7Zt9Lm2Xw4:Tail8Secret".to_string()),
        ];
        let masked = |reads: &[&str]| {
            let mut m = Masker::new(&vals);
            let mut out: Vec<u8> = reads.iter().flat_map(|r| m.feed(r.as_bytes())).collect();
            out.extend(m.finish());
            String::from_utf8(out).unwrap()
        };
        let whole = "v=[secret:pair]\n";
        assert_eq!(masked(&["v=Kq7Zt9Lm2Xw4:Tail8Secret\n"]), whole);
        assert_eq!(masked(&["v=Kq7Zt9Lm2Xw4", ":Tail8Secret\n"]), whole);
        // The shorter value alone: other bytes follow it, or the stream ends.
        assert_eq!(masked(&["Kq7Zt9Lm2Xw4", " x"]), "[secret:key] x");
        assert_eq!(masked(&["Kq7Zt9Lm2Xw4"]), "[secret:key]");
    }

    /// helperd's budget over a clock that only the pauses move: the worst case, calls that take no time.
    #[test]
    fn a_long_text_is_redacted_inside_the_budget_and_a_refusal_keeps_its_exit_code() {
        use std::cell::{Cell, RefCell};
        struct Budget {
            now: Cell<u128>,
            calls: RefCell<Vec<u128>>,
            most: Cell<usize>,
        }
        impl Helper for Budget {
            fn call(&self, r: &Request) -> Result<Response, HelperError> {
                let (now, mut calls) = (self.now.get(), self.calls.borrow_mut());
                calls.retain(|t| now - t < 60_000);
                let (exit, envelope) = if calls.len() >= rules::REDACTS_PER_MIN {
                    let e = Envelope::fail("secret.redact", "too many redactions", None);
                    (ExitCode::RefusedByPolicy, e)
                } else {
                    calls.push(now);
                    self.most.set(self.most.get().max(calls.len()));
                    let mut e = Envelope::new("secret.redact", true);
                    e.data = Some(r.args.clone());
                    (ExitCode::Ok, e)
                };
                Ok(Response {
                    id: String::new(),
                    exit,
                    envelope,
                })
            }
        }
        let helper = |used: usize| Budget {
            now: Cell::new(0),
            calls: RefCell::new(vec![0; used]),
            most: Cell::new(0),
        };
        let redact = |h: &Budget, text: &str| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut sleep = |d: std::time::Duration| h.now.set(h.now.get() + d.as_millis());
            let code = redact_cmd(h, &mut text.as_bytes(), &mut out, &mut err, &mut sleep);
            (code, String::from_utf8(out).unwrap())
        };
        // Each long line is one piece, so this is more pieces than the budget of a minute.
        let line = format!("{}\n", " ".repeat(REDACT_TEXT_MAX / 2));
        let text = line.repeat(rules::REDACTS_PER_MIN + 10);
        let h = helper(0);
        let (code, out) = redact(&h, &text);
        assert_eq!(code, 0);
        assert!(out == text, "the whole text comes out");
        assert!(
            h.most.get() <= rules::REDACTS_PER_MIN / 2,
            "the hook keeps a half: {}",
            h.most.get()
        );
        // A short text never waits.
        let h = helper(0);
        assert_eq!(redact(&h, "a short text"), (0, "a short text".to_string()));
        assert_eq!(h.now.get(), 0);
        // The budget is spent: refused, not unreachable, and nothing is written.
        let refused = redact(&helper(rules::REDACTS_PER_MIN), "a short text");
        assert_eq!(refused, (ExitCode::RefusedByPolicy.code(), String::new()));
    }

    /// Each piece fits a request line after JSON escaping, whatever its characters are, and the pieces are the text.
    #[test]
    fn every_piece_of_a_text_fits_a_request_line() {
        for c in [
            "\0",
            "\u{1b}",
            "\"",
            "\\",
            "\n",
            "\u{7f}",
            "x",
            "\u{e9}",
            "\u{1f600}",
        ] {
            let text = format!("a{}", c.repeat(100_000));
            let p = pieces(&text);
            assert_eq!(p.concat(), text);
            for p in p {
                assert!(p.len() <= REDACT_TEXT_MAX);
                let req = helper::request("secret.redact", obj(vec![("text", s(p))]));
                let len = json::to_string(&req.to_json()).len();
                assert!(len <= bold_proto::wire::REQUEST_MAX, "{c:?}: {len}");
            }
        }
    }

    /// A person who says yes to every question; it keeps what was said.
    struct Yes(Vec<String>);
    impl Human for Yes {
        fn say(&mut self, text: &str) {
            self.0.push(text.to_string());
        }
        fn ask(&mut self, _: &str) -> Option<String> {
            Some("y".to_string())
        }
        fn ask_hidden(&mut self, _: &str) -> Option<String> {
            None
        }
    }

    /// A vault that holds `held` as `api-key`. `at_check` runs at each `secret.check`.
    struct Holds<'a> {
        held: &'a str,
        at_check: &'a dyn Fn(),
    }
    impl Helper for Holds<'_> {
        fn call(&self, r: &Request) -> Result<Response, HelperError> {
            let exit = match r.verb.as_str() {
                "secret.add" => ExitCode::StateConflict,
                _ if r.args.str_of("value").as_deref() == Some(self.held) => ExitCode::Ok,
                _ => ExitCode::VerifyFailed,
            };
            if r.verb == "secret.check" {
                (self.at_check)();
            }
            Ok(Response {
                id: String::new(),
                exit,
                envelope: Envelope::new(&r.verb, exit == ExitCode::Ok),
            })
        }
    }

    /// Offer the one key of a new `.env` file that holds `text`; `edit` is saved over the file during the check.
    /// Returns whether it moved, and the text of the file after it.
    fn offer_one(tag: &str, text: &str, held: &str, edit: Option<&str>) -> (bool, String) {
        let d = std::env::temp_dir().join(format!("boffer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(".env");
        std::fs::write(&p, text).unwrap();
        let f = scan_text(".env", Some(&p), text);
        let at_check = || {
            if let Some(e) = edit {
                std::fs::write(&p, e).unwrap();
            }
        };
        let vault = Holds {
            held,
            at_check: &at_check,
        };
        let moved = offer(&mut Yes(Vec::new()), &vault, &f[0], &mut Vec::new());
        let after = std::fs::read_to_string(&p).unwrap();
        let _ = std::fs::remove_dir_all(d);
        (moved, after)
    }

    #[test]
    fn a_key_that_the_vault_already_holds_is_moved_and_another_value_stays() {
        let text = format!("API_KEY={VAL}\n");
        let moved = (true, "API_KEY=bold://api-key\n".to_string());
        assert_eq!(offer_one("same", &text, VAL, None), moved);
        let stays = (false, text.clone());
        assert_eq!(offer_one("other", &text, "another-value", None), stays);
    }

    #[test]
    fn a_file_that_was_saved_during_the_move_is_not_changed() {
        let text = format!("API_KEY={VAL}\n");
        for (tag, edit) in [
            (
                "above",
                format!("A_LINE_THAT_IS_AS_LONG_AS_THE_KEY_{VAL}\n{text}"),
            ),
            ("gone", String::new()),
            ("longer", format!("API_KEY={VAL}x\n")),
        ] {
            let stays = (false, edit.clone());
            assert_eq!(offer_one(tag, &text, VAL, Some(&edit)), stays, "{tag}");
        }
    }
}
