//! `boldos device` (`docs/parts/devices.md`): the owner's USB test iPhones, and a lease on each.
//!
//! `boldos device serve` is the one long-lived program (`daemon.rs`, `engine.rs`): it keeps one WebDriverAgent runner
//! alive on every enrolled phone and lends the phones by lease. Every other command here is a client of its Unix
//! socket (`<state>/ctl.sock`, mode 0600): one JSON request line, one JSON reply line. Apps and agents use these
//! commands and never the socket: the CLI is the contract (`docs/contract.md`, the envelope and the exit table).
//!
//! It runs as the owner, never root, never through helperd. It acts only on a phone the owner enrolled: any other
//! phone on USB is listed by its UDID and nothing else. Enrolling and forgetting are the owner's commands, and the CLI
//! refuses them when `BOLD_CALLER=mcp`. BoldOS never stores a screenshot. A lease is cooperative: WDA listens on a
//! loopback port, and a process that does not lease can still reach it.
//!
//! `device with SEL --mode M -- CMD` is modelled on `sim run`: the lease is bound to its own pid and renewed every
//! third of its TTL, the command runs in its own process group with `BOLD_DEVICE_*` set, the lease is released after,
//! and the exit code is the command's (128 + n when signal n ended it).

mod autolock;
mod board;
mod daemon;
mod engine;
mod personal;
mod tools;

use crate::child::{self, fail};
use crate::dirs;
use bold_proto::device::{self, Mode};
use bold_proto::envelope::{Envelope, Response};
use bold_proto::json::{self, n, obj, s, Value};
use bold_proto::ExitCode;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// `boldos device` with a word: the commands that are not the list (`device` alone is the verb, `read`).
pub const WORDS: [&str; 11] = [
    "enroll", "forget", "up", "down", "lend", "reclaim", "lease", "renew", "release", "with",
    "serve",
];

const USAGE: &str = "usage: boldos device [--json] | enroll UDID --name N [--port P] [--runner ID] [--ipa PATH] \
[--passcode] [--tag T]... [--personal --home BUNDLE [--apps B1,B2,...]] | lend NAME | reclaim NAME | forget NAME | up NAME | down NAME --force | lease SEL --mode wda|bench|inspector|capture \
[--wait 10m] [--ttl 20m] [--owner TEXT] [--pid N] | renew TOKEN [--ttl 20m] | release TOKEN | with SEL --mode M \
[--wait] [--ttl] [--owner] -- CMD... | serve [--state DIR] [--notify CMD...]; SEL is phone names with commas, or any";

/// The default wait for a lease, and the default TTL.
const DEFAULT_WAIT_S: i64 = 600;

/// The wait for a command that needs the daemon's engine: another phone's step (a disk image mount, a runner install) can
/// hold it for minutes.
const ENGINE_WAIT: Duration = Duration::from_secs(600);

// ── where the daemon is ────────────────────────────────────────────────────────────────────────

/// The state folder: `--state`, else `BOLD_DEVICE_STATE`, else `~/Library/Application Support/BoldOS/devices`.
fn state_dir(opt: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = opt {
        return Ok(PathBuf::from(p));
    }
    dirs::module("BOLD_DEVICE_STATE", None, "devices")
        .ok_or_else(|| "HOME is not set: give --state DIR".to_string())
}

enum Fail {
    /// The socket does not answer: exit 6.
    NoDaemon(String),
    Bad(String),
}

/// One request, one reply. `limit` bounds the wait for the reply (an `acquire` may take as long as its wait).
fn ask(state: &Path, req: &Value, limit: Duration) -> Result<Value, Fail> {
    let sock = state.join("ctl.sock");
    let mut c = UnixStream::connect(&sock).map_err(|e| {
        Fail::NoDaemon(format!(
            "the device daemon does not answer on {} ({e})",
            sock.display()
        ))
    })?;
    c.set_read_timeout(Some(limit))
        .map_err(|e| Fail::Bad(e.to_string()))?;
    c.write_all(format!("{}\n", json::to_string(req)).as_bytes())
        .map_err(|e| Fail::NoDaemon(format!("the device daemon did not take the request: {e}")))?;
    let mut line = String::new();
    BufReader::new(c.take(8 << 20))
        .read_line(&mut line)
        .map_err(|e| Fail::Bad(format!("no reply from the device daemon: {e}")))?;
    json::parse(line.trim())
        .map_err(|e| Fail::Bad(format!("the device daemon's reply is not JSON: {e}")))
}

const NO_DAEMON_HINT: &str =
    "start it: boldos device serve --state DIR, as a supervisor row of the owner's tree (docs/parts/devices.md)";

/// The answer as an envelope, and the exit code it carries.
fn envelope(action: &str, r: Result<Value, Fail>, changed: bool) -> (Envelope, i32) {
    match r {
        Err(Fail::NoDaemon(m)) => (
            Envelope::fail(action, &m, Some(NO_DAEMON_HINT)),
            ExitCode::HelperUnreachable.code(),
        ),
        Err(Fail::Bad(m)) => (
            Envelope::fail(action, &m, Some("report this")),
            ExitCode::Internal.code(),
        ),
        Ok(v) => {
            let code = v
                .num_of("code")
                .map_or(ExitCode::Internal.code(), |c| c as i32);
            let ok = v.get("ok").and_then(Value::as_bool) == Some(true) && code == 0;
            let mut e = Envelope::new(action, ok);
            e.changed = ok && changed && v.get("changed").and_then(Value::as_bool) != Some(false);
            e.error = v.str_of("error");
            e.data = v.field("data").cloned();
            (e, code)
        }
    }
}

/// Print an answer: the envelope (`--json`), or `text` for the data and the error on stderr. Returns the exit code.
fn finish(
    action: &str,
    r: Result<Value, Fail>,
    changed: bool,
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    text: &dyn Fn(&Value) -> String,
) -> i32 {
    let (e, code) = envelope(action, r, changed);
    if json_mode {
        let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
    } else if e.ok {
        if let Some(d) = &e.data {
            let t = text(d);
            if !t.is_empty() {
                let _ = writeln!(out, "{t}");
            }
        }
    } else {
        let _ = writeln!(err, "boldos: {}", e.error.as_deref().unwrap_or("failed"));
        if let Some(h) = &e.suggestion {
            let _ = writeln!(err, "boldos: {h}");
        }
    }
    code
}

// ── the list: the `device` verb, and the MCP tool ──────────────────────────────────────────────

/// `boldos device` (the verb): every enrolled phone, the queue, the UDIDs on USB that nobody enrolled, the tools. Asks
/// the daemon, so exit 6 when it does not run.
pub fn read() -> Response {
    let r = state_dir(None).map_err(Fail::Bad).and_then(|st| {
        ask(
            &st,
            &obj(vec![("op", s("status"))]),
            Duration::from_secs(20),
        )
    });
    let (envelope, code) = envelope("device", r, false);
    Response {
        id: String::new(),
        exit: ExitCode::from_code(i64::from(code)).unwrap_or(ExitCode::Internal),
        envelope,
    }
}

/// The list in text: one row for each phone, then the words for a person, the queue, the other UDIDs on USB and the
/// tools that are missing. A field it cannot read shows as `?`.
pub fn view(d: &Value) -> String {
    let g = |v: &Value, k: &str| v.str_of(k).unwrap_or_else(|| "?".to_string());
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for p in d.items("devices") {
        let holder = p.field("holder").map_or("free".to_string(), |h| {
            format!(
                "held by {} ({}, until {})",
                g(h, "owner"),
                g(h, "mode"),
                g(h, "expires_at")
            )
        });
        let pid = p
            .num_of("runner_pid")
            .map_or("-".to_string(), |x| format!("pid {x}"));
        rows.push(vec![g(p, "name"), g(p, "rung"), g(p, "wda"), pid, holder]);
        if let Some(x) = p.field("personal") {
            let mut l = format!("  {}: personal, {}", g(p, "name"), g(x, "state"));
            for (k, word) in [("why", ""), ("since", "since "), ("ends_at", "until ")] {
                if let Some(v) = x.str_of(k) {
                    l.push_str(&format!(", {word}{v}"));
                }
            }
            lines.push(l);
        }
        if p.get("network_open").and_then(Value::as_bool) == Some(true) {
            lines.push(format!(
                "  {}: OPEN TO THE NETWORK: the whole Wi-Fi can see and drive this phone until its runner is started \
                 again (boldos device down {0} --force, then up {0})",
                g(p, "name")
            ));
        }
        if let Some(h) = p.str_of("human") {
            lines.push(format!("  {}: {h}", g(p, "name")));
        }
        if let Some(e) = p.str_of("last_error") {
            lines.push(format!("  {}: {e}", g(p, "name")));
        }
    }
    let mut t = if rows.is_empty() {
        "no phone is enrolled: boldos device enroll UDID --name NAME".to_string()
    } else {
        crate::table::table(&rows)
    };
    for l in lines {
        t.push('\n');
        t.push_str(&l);
    }
    for w in d.items("queue") {
        t.push_str(&format!(
            "\nwaiting: {} ({}, {}) for {} s",
            g(w, "owner"),
            g(w, "mode"),
            g(w, "selector"),
            w.num_of("waiting_s").unwrap_or(0.0)
        ));
    }
    let other: Vec<String> = d
        .items("unenrolled")
        .filter_map(|u| u.as_str().map(String::from))
        .collect();
    if !other.is_empty() {
        t.push_str(&format!(
            "\non USB, not enrolled (nothing is done to them): {}",
            other.join(" ")
        ));
    }
    for tool in d.items("tools").filter(|x| x.field("path").is_none()) {
        t.push_str(&format!(
            "\nmissing tool: {} ({})",
            g(tool, "name"),
            g(tool, "hint")
        ));
    }
    t
}

// ── option parsing ─────────────────────────────────────────────────────────────────────────────

/// The words of one command, split on the options it knows.
struct Args {
    words: Vec<String>,
    opts: Vec<(String, Option<String>)>,
}

/// `flags` take no value, `valued` take one. Anything else that starts with `--` is an error, a `--` too: only `with`
/// takes a command, and it cuts its words there first.
fn parse(words: &[String], flags: &[&str], valued: &[&str]) -> Result<Args, String> {
    let mut a = Args {
        words: vec![],
        opts: vec![],
    };
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        if flags.contains(&w) {
            a.opts.push((w.to_string(), None));
        } else if valued.contains(&w) {
            let v = words
                .get(i + 1)
                .filter(|v| !v.starts_with("--"))
                .ok_or(format!("{w} needs a value"))?;
            a.opts.push((w.to_string(), Some(v.clone())));
            i += 1;
        } else if w.starts_with("--") {
            return Err(format!("unknown option {w}; {USAGE}"));
        } else {
            a.words.push(w.to_string());
        }
        i += 1;
    }
    Ok(a)
}

impl Args {
    fn flag(&self, k: &str) -> bool {
        self.opts.iter().any(|(o, _)| o == k)
    }

    fn val(&self, k: &str) -> Option<&str> {
        self.opts
            .iter()
            .rev()
            .find(|(o, _)| o == k)
            .and_then(|(_, v)| v.as_deref())
    }

    fn all(&self, k: &str) -> Vec<String> {
        self.opts
            .iter()
            .filter(|(o, _)| o == k)
            .filter_map(|(_, v)| v.clone())
            .collect()
    }

    /// A duration option in seconds (`30s`, `10m`, `6h`).
    fn secs(&self, k: &str) -> Result<Option<u64>, String> {
        match self.val(k) {
            None => Ok(None),
            Some(v) => crate::parse_duration(v)
                .filter(|t| *t >= 0)
                .map(|t| Some(t as u64))
                .ok_or(format!("{k} takes 30s, 10m or 6h")),
        }
    }
}

// ── the commands ───────────────────────────────────────────────────────────────────────────────

/// `boldos device <word> ...`. `device` alone is the verb (`read`).
pub fn cmd(words: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if nix::unistd::getuid().is_root() {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            "boldos device runs as the owner, never root (the phones belong to the owner's login)",
        );
    }
    let Some((word, rest)) = words.split_first() else {
        return fail(err, ExitCode::Usage, USAGE);
    };
    let json_mode = rest
        .iter()
        .take_while(|w| *w != "--")
        .any(|w| w == "--json");
    // The words from here on belong to another command, and stay as they are.
    let theirs = match word.as_str() {
        "with" => 0,
        "serve" => rest
            .iter()
            .position(|w| w == "--notify")
            .unwrap_or(rest.len()),
        _ => rest.len(),
    };
    let rest: Vec<String> = rest
        .iter()
        .enumerate()
        .filter(|(i, w)| *i >= theirs || *w != "--json")
        .map(|(_, w)| w.clone())
        .collect();
    // The owner's commands: not an MCP tool, and refused with BOLD_CALLER=mcp.
    if matches!(word.as_str(), "enroll" | "forget" | "lend" | "reclaim")
        && std::env::var("BOLD_CALLER").as_deref() == Ok("mcp")
    {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            &format!("{word} is the owner's command: an agent may not run it"),
        );
    }
    let r = match word.as_str() {
        "serve" => serve(&rest, err),
        "enroll" => enroll(&rest, json_mode, out, err),
        "forget" => by_name("forget", &rest, json_mode, out, err),
        "up" => by_name("up", &rest, json_mode, out, err),
        "down" => by_name("down", &rest, json_mode, out, err),
        "lend" => by_name("lend", &rest, json_mode, out, err),
        "reclaim" => by_name("reclaim", &rest, json_mode, out, err),
        "lease" => lease(&rest, json_mode, out, err),
        "renew" => token_op("renew", &rest, json_mode, out, err),
        "release" => token_op("release", &rest, json_mode, out, err),
        "with" => with(&rest, err),
        _ => Err(format!("unknown command 'device {word}'; {USAGE}")),
    };
    match r {
        Ok(code) => code,
        Err(m) => fail(err, ExitCode::Usage, &m),
    }
}

fn st(a: &Args) -> Result<PathBuf, String> {
    state_dir(a.val("--state"))
}

fn serve(rest: &[String], err: &mut dyn Write) -> Result<i32, String> {
    // `--notify CMD...` takes every word after it.
    let (head, notify) = match rest.iter().position(|w| w == "--notify") {
        Some(i) => (&rest[..i], Some(rest[i + 1..].to_vec())),
        None => (rest, None),
    };
    if notify.as_ref().is_some_and(Vec::is_empty) {
        return Err("--notify takes a command".into());
    }
    let a = parse(head, &[], &["--state", "--pmd", "--iproxy", "--idevice-id"])?;
    if let Some(w) = a.words.first() {
        return Err(format!("serve takes no word ({w})"));
    }
    let state = st(&a)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let tools = tools::Tools::resolve(
        a.val("--pmd").map(PathBuf::from),
        a.val("--iproxy").map(PathBuf::from),
        a.val("--idevice-id").map(PathBuf::from),
        home.as_deref(),
        std::env::var_os("PATH"),
    );
    Ok(daemon::serve(
        board::Config {
            state,
            tools,
            notify,
            timing: board::Timing::from_env(),
        },
        err,
    ))
}

fn enroll(
    rest: &[String],
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let a = parse(
        rest,
        &["--passcode", "--personal"],
        &[
            "--name", "--port", "--runner", "--ipa", "--tag", "--home", "--apps", "--state",
        ],
    )?;
    let [udid] = a.words.as_slice() else {
        return Err(
            "give the phone's USB UDID (idevice_id -l): boldos device enroll UDID --name N".into(),
        );
    };
    let name = a.val("--name").ok_or("--name is needed")?;
    let mut req = obj(vec![
        ("op", s("enroll")),
        ("udid", s(udid)),
        ("name", s(name)),
    ]);
    if let Some(p) = a.val("--port") {
        let p = p
            .parse::<u16>()
            .map_err(|_| "--port takes a number from 1024 to 65535".to_string())?;
        req.set("port", n(p));
    }
    for (flag, key) in [("--runner", "runner"), ("--ipa", "ipa")] {
        if let Some(v) = a.val(flag) {
            req.set(key, s(v));
        }
    }
    if a.flag("--passcode") {
        req.set("passcode", Value::Bool(true));
    }
    let tags = a.all("--tag");
    if !tags.is_empty() {
        req.set("tags", Value::Arr(tags.iter().map(|t| s(t)).collect()));
    }
    match (a.flag("--personal"), a.val("--home")) {
        (true, Some(home)) => {
            let apps = a.val("--apps").unwrap_or_default().split(',');
            let p = device::personal::Personal::parse(&obj(vec![
                ("home", s(home)),
                (
                    "apps",
                    Value::Arr(apps.filter(|x| !x.is_empty()).map(s).collect()),
                ),
            ]))?;
            req.set("personal", p.to_json());
        }
        (true, None) => {
            return Err("--personal needs --home BUNDLE, the app with the Start button".into())
        }
        (false, None) if a.val("--apps").is_none() => {}
        (false, _) => return Err("--home and --apps go with --personal".into()),
    }
    let r = ask(&st(&a)?, &req, ENGINE_WAIT);
    Ok(finish(
        "device.enroll",
        r,
        true,
        json_mode,
        out,
        err,
        &|d| {
            let g = |k: &str| d.str_of(k).unwrap_or_default();
            let mut t = format!(
                "enrolled {} ({}), WDA on {}",
                g("name"),
                g("rung"),
                g("wda")
            );
            let ad = d.field("adopted_pids");
            for (k, what) in [("runner", "runner"), ("forward", "port forward")] {
                if let Some(p) = ad.and_then(|a| a.num_of(k)) {
                    t.push_str(&format!(
                        "\nadopted the live {what}, pid {p} (a passcode prompt is not raised)"
                    ));
                }
            }
            t
        },
    ))
}

fn by_name(
    op: &str,
    rest: &[String],
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let a = parse(rest, &["--force"], &["--state"])?;
    let [name] = a.words.as_slice() else {
        return Err(format!("give the phone's name: boldos device {op} NAME"));
    };
    if op == "down" && !a.flag("--force") {
        return Ok(fail(
            err,
            ExitCode::RefusedByPolicy,
            "down needs --force: the next start of the runner costs a passcode prompt on the phone",
        ));
    }
    if op != "down" && a.flag("--force") {
        return Err(format!("{op} takes no --force"));
    }
    let r = ask(
        &st(&a)?,
        &obj(vec![("op", s(op)), ("name", s(name))]),
        ENGINE_WAIT,
    );
    Ok(finish(
        &format!("device.{op}"),
        r,
        true,
        json_mode,
        out,
        err,
        &|d| match d.str_of("forgotten") {
            Some(f) => format!("forgot {f}"),
            None => format!(
                "{}: {}",
                d.str_of("name").unwrap_or_default(),
                d.field("personal")
                    .map_or(d.str_of("rung"), |p| p.str_of("state"))
                    .unwrap_or_default()
            ),
        },
    ))
}

/// The lease request: the selector, the mode, the wait, the TTL, the owner and the pid.
fn lease_req(a: &Args, pid: Option<u32>, default_owner: &str) -> Result<Value, String> {
    let [sel] = a.words.as_slice() else {
        return Err("give the phones: names with commas, or any".into());
    };
    device::Sel::parse(sel)?;
    let mode = a
        .val("--mode")
        .and_then(Mode::parse)
        .ok_or(format!("--mode is one of {}", Mode::NAMES.join(", ")))?;
    let mut req = obj(vec![
        ("op", s("acquire")),
        ("selector", s(sel)),
        ("mode", s(mode.as_str())),
        ("owner", s(a.val("--owner").unwrap_or(default_owner))),
        (
            "wait_s",
            n(a.secs("--wait")?.unwrap_or(DEFAULT_WAIT_S as u64) as f64),
        ),
    ]);
    if let Some(t) = a.secs("--ttl")? {
        req.set("ttl_s", n(t as f64));
    }
    if let Some(p) = pid {
        req.set("pid", n(p));
    }
    Ok(req)
}

fn wait_limit(req: &Value) -> Duration {
    // After the grant the daemon still prepares the phone: a WDA session, and Auto-Lock on a personal phone.
    Duration::from_secs(req.num_of("wait_s").unwrap_or(0.0) as u64 + 150)
}

fn grant_text(d: &Value) -> String {
    let g = |k: &str| d.str_of(k).unwrap_or_default();
    format!(
        "granted {} ({}): WDA {}, session {}, until {}\nBOLD_DEVICE_LEASE={}",
        g("device"),
        g("mode"),
        g("wda"),
        d.str_of("session_id").unwrap_or_else(|| "none".to_string()),
        g("expires_at"),
        g("token")
    )
}

fn lease(
    rest: &[String],
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let a = parse(
        rest,
        &[],
        &["--mode", "--wait", "--ttl", "--owner", "--pid", "--state"],
    )?;
    let pid = match a.val("--pid") {
        Some(p) => Some(
            p.parse::<u32>()
                .ok()
                .filter(|p| *p > 1)
                .ok_or("--pid takes a process id")?,
        ),
        None => None,
    };
    let req = lease_req(&a, pid, "unnamed")?;
    let r = ask(&st(&a)?, &req, wait_limit(&req));
    Ok(finish(
        "device.lease",
        r,
        true,
        json_mode,
        out,
        err,
        &grant_text,
    ))
}

fn token_op(
    op: &str,
    rest: &[String],
    json_mode: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let a = parse(rest, &[], &["--ttl", "--state"])?;
    let [tok] = a.words.as_slice() else {
        return Err(format!("give the lease token: boldos device {op} TOKEN"));
    };
    let mut req = obj(vec![("op", s(op)), ("token", s(tok))]);
    if op == "renew" {
        if let Some(t) = a.secs("--ttl")? {
            req.set("ttl_s", n(t as f64));
        }
    } else if a.val("--ttl").is_some() {
        return Err("release takes no --ttl".into());
    }
    let r = ask(&st(&a)?, &req, Duration::from_secs(30));
    Ok(finish(
        &format!("device.{op}"),
        r,
        op == "release",
        json_mode,
        out,
        err,
        &|d| {
            if op == "renew" {
                grant_text(d)
            } else {
                "released".to_string()
            }
        },
    ))
}

// ── with ───────────────────────────────────────────────────────────────────────────────────────

/// A stop that came while the lease was being asked for: the process ends, its socket closes, and the daemon takes
/// the waiter out of the queue (or gives a grant back).
fn stopped_waiting(sg: nix::sys::signal::Signal) -> i32 {
    bold_proto::exit::SIGNAL_BASE + sg as i32
}

fn with(rest: &[String], err: &mut dyn Write) -> Result<i32, String> {
    let cut = rest.iter().position(|w| w == "--").unwrap_or(rest.len());
    let command_words = rest.get(cut + 1..).unwrap_or_default();
    let a = parse(
        &rest[..cut],
        &[],
        &["--mode", "--wait", "--ttl", "--owner", "--state"],
    )?;
    let Some(program) = command_words.first() else {
        return Err("give a command after --: boldos device with SEL --mode M -- CMD...".into());
    };
    let owner = child::name_of(program);
    let req = lease_req(&a, Some(std::process::id()), &owner)?;
    let state = st(&a)?;
    let Some(stops) = child::catch_stops() else {
        return Err("cannot set the signal mask. Nothing ran.".into());
    };
    // The lease is asked for on a thread, so a stop while waiting is still heard.
    let (tx, rx) = mpsc::channel();
    {
        let (state, req) = (state.clone(), req.clone());
        let limit = wait_limit(&req);
        std::thread::spawn(move || {
            let _ = tx.send(ask(&state, &req, limit));
        });
    }
    let reply = loop {
        if let Ok(r) = rx.recv_timeout(Duration::from_millis(100)) {
            break r;
        }
        if let Ok(sg) = stops.try_recv() {
            return Ok(stopped_waiting(sg));
        }
    };
    let grant = match reply {
        Err(Fail::NoDaemon(m)) => {
            return Ok(fail(
                err,
                ExitCode::HelperUnreachable,
                &format!("{m}. Nothing ran. {NO_DAEMON_HINT}"),
            ))
        }
        Err(Fail::Bad(m)) => {
            return Ok(fail(err, ExitCode::Internal, &format!("{m}. Nothing ran.")))
        }
        Ok(v) if v.get("ok").and_then(Value::as_bool) != Some(true) => {
            let code = v
                .num_of("code")
                .map_or(ExitCode::Internal.code(), |c| c as i32);
            let _ = writeln!(
                err,
                "boldos: {}. Nothing ran.",
                v.str_of("error").unwrap_or_else(|| "no lease".into())
            );
            return Ok(code);
        }
        Ok(v) => v.field("data").cloned().unwrap_or(Value::Null),
    };
    let g = |k: &str| grant.str_of(k).unwrap_or_default();
    let token = g("token");
    let ttl_s = req
        .num_of("ttl_s")
        .map_or(device::DEFAULT_TTL_S, |t| t as u64);
    let renew_every = match board::Timing::from_env().renew_ms {
        // The owner may take a personal phone back at any time: the command must hear it soon.
        0 if grant.get("personal").and_then(Value::as_bool) == Some(true) => Duration::from_secs(5),
        0 => Duration::from_secs((device::clamp_ttl(Some(ttl_s)) / 3).max(5)),
        ms => Duration::from_millis(ms as u64),
    };
    let _ = writeln!(
        err,
        "boldos: phone {} ({}, WDA {}) for this job, until {}",
        g("device"),
        g("mode"),
        g("wda"),
        g("expires_at")
    );
    let me = std::env::current_exe()
        .map_err(|e| format!("cannot find the boldos binary ({e}); the command did not run"))?;
    let release = |why: &str, err: &mut dyn Write| {
        let r = ask(
            &state,
            &obj(vec![("op", s("release")), ("token", s(&token))]),
            Duration::from_secs(10),
        );
        // The daemon says that the token holds nothing: the lease is gone already.
        let gone = |v: &Value| {
            v.num_of("code") == Some(f64::from(ExitCode::StateConflict.code())) && !v.is("busy")
        };
        if !matches!(&r, Ok(v) if v.is("ok") || gone(v)) {
            let _ = writeln!(err, "boldos: the lease was not released ({why}): it ends by its TTL or when this process is gone");
        }
    };
    let mut command = child::through_exec(&me, command_words);
    command
        .env("BOLD_DEVICE_LEASE", &token)
        .env("BOLD_DEVICE", g("device"))
        .env("BOLD_DEVICE_UDID", g("udid"))
        .env("BOLD_DEVICE_MODE", g("mode"))
        .env("BOLD_DEVICE_WDA", g("wda"))
        .env("BOLD_DEVICE_SESSION", g("session_id"));
    let mut next_renew = Instant::now() + renew_every;
    let (rtx, rrx) = mpsc::channel();
    let ran = child::run_group(command, &stops, &mut || {
        if Instant::now() >= next_renew {
            next_renew = Instant::now() + renew_every;
            let (state, token, rtx) = (state.clone(), token.clone(), rtx.clone());
            std::thread::spawn(move || {
                let q = obj(vec![
                    ("op", s("renew")),
                    ("token", s(&token)),
                    ("ttl_s", n(ttl_s as f64)),
                ]);
                let _ = rtx.send(ask(&state, &q, Duration::from_secs(10)));
            });
        }
        match rrx.try_recv().ok()? {
            // The daemon says the lease is gone (its TTL, or the phone was forgotten): two drivers on one screen
            // collide, so the command is stopped.
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(false) && !v.is("busy") => {
                let _ = writeln!(
                    err,
                    "boldos: the lease ended ({}): stopping the command",
                    v.str_of("error").unwrap_or_default()
                );
                Some(ExitCode::StateConflict.code())
            }
            Ok(v) if v.is("ok") => None,
            // The daemon did not answer, or it is busy: that is not the end of a lease. Try again at the next time.
            _ => {
                let _ = writeln!(err, "boldos: the lease could not be renewed (the daemon does not answer or is busy); trying again");
                None
            }
        }
    });
    match ran {
        Ok(code) => {
            release("the command ended", err);
            Ok(code)
        }
        Err(e) => {
            let code = child::cannot_run(err, program, &e);
            release("the command did not start", err);
            Ok(code)
        }
    }
}
