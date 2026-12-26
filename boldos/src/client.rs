//! The client half of the control socket: one request, one reply line (`ask`), and the commands that send a verb to the
//! running supervisor (`status`, `reload`, `start`, `stop`, `restart`, `drain`, `undrain`, `shutdown`).

use crate::ctx::Ctx;
use crate::json::{self, obj, s, Value};
use crate::quiet::iso;
use crate::registry::Registry;
use crate::state::{self, Bo, Persist, StopBy};
use crate::verdict::{child_view, Facts};
use crate::{s6, sys};
use bold_proto::env::SUP_PEER_PID;
use bold_proto::exit::SUP_WRONG_PEER;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use Value::{Arr, Bool};

/// The longest `ask` waits for the connect itself (R11, 2026-12-14: before, a bare `UnixStream::connect` with no
/// deadline; the write had none either).
const ASK_CONNECT_MAX: Duration = Duration::from_secs(5);

/// Exit code of a client verb when no supervisor answers on the socket.
const NO_ANSWER: i32 = 70;

/// Why a client verb got no reply it may use.
#[derive(Debug, PartialEq, Eq)]
pub enum AskErr {
    /// Nothing answered: no listener, a timeout, or no JSON line.
    NoAnswer,
    /// `BOLD_SUP_PEER_PID` is set and the listener is another process (or its pid cannot be read, or the value is
    /// not a pid). No request was sent.
    WrongPeer(String),
}

impl AskErr {
    /// Print why and return the exit code. `who` is the verb's name (`bold reload`).
    fn report(&self, who: &str, ctx: &Ctx) -> i32 {
        match self {
            AskErr::NoAnswer => {
                errln!("{who}: no supervisor answers on {}", ctx.sock().display());
                NO_ANSWER
            }
            AskErr::WrongPeer(why) => {
                errln!("{who}: REFUSED, not the supervisor on {}: {why}; nothing was sent", ctx.sock().display());
                SUP_WRONG_PEER
            }
        }
    }
}

/// `BOLD_SUP_PEER_PID`, when set: Ok(Some(pid)). Set but not a pid above 1: Err, so the caller refuses (fail closed).
fn wanted_peer() -> Result<Option<i32>, String> {
    let Some(v) = std::env::var_os(SUP_PEER_PID) else { return Ok(None) };
    v.to_str()
        .and_then(|t| t.parse::<i32>().ok())
        .filter(|p| *p > 1)
        .map(Some)
        .ok_or_else(|| format!("{SUP_PEER_PID}={v:?} is not a pid"))
}

/// The kernel's pid for the process that listens on the other end of `st` (`LOCAL_PEERPID`: the process that called
/// `listen`, recorded at `connect`), checked against `want`. A `_boldsvc` row shares the supervisor's uid, so it can
/// unlink the socket and bind its own; only the pid tells them apart.
fn check_peer(st: &UnixStream, want: i32) -> Result<(), AskErr> {
    match nix::sys::socket::getsockopt(st, nix::sys::socket::sockopt::LocalPeerPid) {
        Ok(got) if got == want => Ok(()),
        Ok(got) => Err(AskErr::WrongPeer(format!("its listener is pid {got}, and launchd's supervisor is pid {want}"))),
        Err(e) => Err(AskErr::WrongPeer(format!("cannot read the listener's pid ({e}); launchd's supervisor is pid {want}"))),
    }
}

/// One request and its reply line. With `want`, the listener's pid is checked on THIS connection before the request
/// is written: a check on another connection would race a swap of the socket.
pub fn ask(sock: &std::path::Path, msg: &str, timeout: Duration, want: Option<i32>) -> Result<Value, AskErr> {
    let limit = timeout.min(ASK_CONNECT_MAX);
    let mut st = bold_proto::client::connect_bounded(sock, Duration::ZERO, limit).map_err(|_| AskErr::NoAnswer)?;
    if let Some(w) = want {
        check_peer(&st, w)?;
    }
    let none = |_| AskErr::NoAnswer;
    st.set_read_timeout(Some(timeout)).map_err(none)?;
    st.set_write_timeout(Some(limit)).map_err(none)?;
    st.write_all(format!("{msg}\n").as_bytes()).map_err(none)?;
    let mut line = String::new();
    BufReader::new(st).read_line(&mut line).map_err(none)?;
    json::parse(&line).map_err(|_| AskErr::NoAnswer)
}

/// A client verb's request, with the peer check when `BOLD_SUP_PEER_PID` is set (unchanged behaviour without it).
fn client(ctx: &Ctx, msg: &str, timeout: Duration) -> Result<Value, AskErr> {
    let want = wanted_peer().map_err(AskErr::WrongPeer)?;
    ask(&ctx.sock(), msg, timeout, want)
}

/// `bold status [--json]`: ask the daemon; when nothing answers, build the view from the files.
pub fn cmd_status(ctx: &Ctx, json_out: bool) -> i32 {
    let live = client(ctx, r#"{"verb":"status"}"#, Duration::from_secs(3));
    // A caller that names the supervisor's pid (root, P5) gets only a checked live answer: the view from the files
    // is `_boldsvc`'s to write, so it is not offered.
    match &live {
        Err(e @ AskErr::WrongPeer(_)) => return e.report("bold-sup status", ctx),
        Err(e) if std::env::var_os(SUP_PEER_PID).is_some() => return e.report("bold-sup status", ctx),
        _ => {}
    }
    let doc = if let Ok(v) = live { v } else {
        let reg = std::fs::read_to_string(ctx.registry_path()).ok().and_then(|t| Registry::parse(&t).ok()).map(|r| r.with_namespace(&ctx.namespace)).unwrap_or_default();
        let mut persist = Persist::read(ctx).unwrap_or_default();
        state::replay_stop_log(ctx, &mut persist);
        let now = sys::now_ms();
        let kids: Vec<Value> = reg
            .mine(&ctx.tree)
            .iter()
            .map(|r| {
                let bo = Bo::read(ctx, &r.id);
                let st = s6::read_status(&ctx.svc_dir(&r.id));
                let f = Facts { row: r, s6: st, bo: &bo, user_stopped: persist.stop_of(&r.id).is_some(), wait: None, now };
                let mut v = child_view(&f, false, None);
                v.set("exe", st.filter(s6::SvStatus::up).and_then(|st| sys::exe_path(st.pid)).map_or(Value::Null, |p| s(&p)));
                v.set("drained", Bool(persist.stop_of(&r.id) == Some(StopBy::Drain)));
                v
            })
            .collect();
        obj(vec![("ok", Bool(false)), ("daemon", Value::Null), ("children", Arr(kids))])
    };
    if json_out {
        outln!("{}", json::to_pretty(&doc));
        return 0;
    }
    match doc.field("daemon") {
        Some(d) => outln!("bold-sup status — tree {} · UP pid {} since {} · keeper {}{}", d.str_of("tree").unwrap_or_default(),
            d.num_of("pid").unwrap_or(0.0), iso(d.num_of("startedAt").unwrap_or(0.0)),
            d.field("keepers").and_then(|k| k.str_of("backend")).unwrap_or_default(),
            d.num_of("drainedAt").map(|t| format!(" · DRAINED since {} (`bold-sup undrain`, `bold-sup start <id>` or a reboot ends it)", iso(t))).unwrap_or_default()),
        None => outln!("bold-sup status — tree {} · bold-sup NOT RUNNING (no answer on {}); view from the s6 status files", ctx.tree, ctx.sock().display()),
    }
    for c in doc.field("children").and_then(|c| c.as_arr()).cloned().unwrap_or_default() {
        let st = c.str_of("state").unwrap_or_default();
        let bad = ["failed", "blocked", "held", "backoff"].contains(&st.as_str());
        outln!("  {} {}: {}{}{}{}", if bad { "✗" } else { "·" }, c.str_of("id").unwrap_or_default(), st,
            c.num_of("pid").map(|p| format!(" pid {p}")).unwrap_or_default(),
            if c.field("adopted").and_then(Value::as_bool) == Some(true) { " (adopted)" } else { "" },
            c.str_of("why").map(|w| format!(" — {w}")).unwrap_or_default());
    }
    0
}

/// The strings of the array `key`.
fn strs(doc: &Value, key: &str) -> Vec<String> {
    doc.field(key).and_then(Value::as_arr).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn fail(who: &str, doc: &Value) {
    errln!("{who}: {}", doc.str_of("error").unwrap_or_else(|| "failed".into()));
}

/// Send one verb and print the reply: as JSON with `json` (the writer), else with `text` (the reply, and whether it is
/// ok). Exit 0 when the reply is ok, 1 when it is not, `NO_ANSWER` or `SUP_WRONG_PEER` when there is no reply to use.
fn run_verb(ctx: &Ctx, who: &str, msg: &str, timeout: Duration, json: Option<fn(&Value) -> String>, text: impl Fn(&Value, bool)) -> i32 {
    let doc = match client(ctx, msg, timeout) {
        Ok(d) => d,
        Err(e) => return e.report(who, ctx),
    };
    let ok = doc.field("ok").and_then(Value::as_bool) == Some(true);
    match json {
        Some(write) => outln!("{}", write(&doc)),
        None => text(&doc, ok),
    }
    i32::from(!ok)
}

fn pretty(json_out: bool) -> Option<fn(&Value) -> String> {
    json_out.then_some(json::to_pretty)
}

/// `bold reload [--json]`: ask Bold to re-read the registry (the `reload` verb; helperd runs it after it writes the
/// registry). When the reply is not ok, the previous registry stays.
pub fn cmd_reload(ctx: &Ctx, json_out: bool) -> i32 {
    let who = "bold-sup reload";
    run_verb(ctx, who, r#"{"verb":"reload"}"#, Duration::from_secs(120), pretty(json_out), |doc, ok| {
        if ok {
            let ids = strs(doc, "children");
            outln!("{who}: ok, {} child(ren): {}", ids.len(), ids.join(", "));
        } else {
            fail(who, doc);
        }
    })
}

/// `bold start|stop|restart <id> [--json]`: the running Bold's verb for one row. `start` waits for the row's ready probe
/// (Bold's own 60 s). The JSON is one line. helperd runs it as `_boldsvc` for `app.start`, `app.stop` and the verify after
/// an install.
pub fn cmd_row(ctx: &Ctx, verb: &str, id: &str, json_out: bool, keep_stopped: bool) -> i32 {
    let mut m = obj(vec![("verb", s(verb)), ("id", s(id))]);
    if keep_stopped {
        m.set("keepStopped", Bool(true));
    }
    let who = format!("bold-sup {verb}");
    run_verb(ctx, &who, &json::to_string(&m), Duration::from_secs(120), json_out.then_some(json::to_string), |doc, ok| {
        if !ok {
            return fail(&format!("{who}: {id}"), doc);
        }
        match doc.str_of("skipped") {
            Some(why) => outln!("{who}: {id} ok (skipped: {why})"),
            None => outln!("{who}: {id} ok"),
        }
        if let Some(e) = doc.str_of("persistError") {
            errln!("{who}: {id}: NOT saved to state.json ({e}); the supervisor tries again each tick, and forgets the stop if it restarts first");
        }
    })
}

/// `bold drain [--json]`: ask Bold to stop every row in reverse `after` order and keep them stopped (Bold stays up). Ok
/// when every row stopped or was already down.
pub fn cmd_drain(ctx: &Ctx, json_out: bool) -> i32 {
    let who = "bold-sup drain";
    run_verb(ctx, who, r#"{"verb":"drain"}"#, Duration::from_secs(3600), pretty(json_out), |doc, _| {
        if let Some(e) = doc.str_of("error") {
            errln!("{who}: {e}");
        }
        for r in doc.field("rows").and_then(Value::as_arr).into_iter().flatten() {
            let res = r.str_of("result").unwrap_or_default();
            let good = res == "stopped" || res == "already_down";
            outln!("  {} {}: {} ({} ms){}", if good { "·" } else { "✗" }, r.str_of("id").unwrap_or_default(), res, r.num_of("ms").unwrap_or(0.0),
                r.str_of("error").map(|e| format!(" — {e}")).unwrap_or_default());
        }
        let cycle = strs(doc, "cycle");
        if !cycle.is_empty() {
            outln!("  note: an `after` cycle: {} (stopped first, in registry order)", cycle.join(", "));
        }
    })
}

/// `bold undrain [--json]`: the way back from a drain without a reboot. Every row the drain held may start again.
pub fn cmd_undrain(ctx: &Ctx, json_out: bool) -> i32 {
    let who = "bold-sup undrain";
    run_verb(ctx, who, r#"{"verb":"undrain"}"#, Duration::from_secs(60), pretty(json_out), |doc, ok| {
        if ok {
            let ids = strs(doc, "undrained");
            outln!("{who}: ok, {} row(s) free: {}", ids.len(), ids.join(", "));
        } else {
            fail(who, doc);
        }
    })
}

/// `bold shutdown [--json]`: every row down, every `s6-supervise` out, then Bold exits 0 (launchd's `KeepAlive`
/// leaves it down; start it again with `launchctl kickstart`). An update uses it when the s6 binaries changed:
/// Bold adopts live supervisors across its own restart, so only a shutdown makes them new processes.
pub fn cmd_shutdown(ctx: &Ctx, json_out: bool) -> i32 {
    let who = "bold-sup shutdown";
    run_verb(ctx, who, r#"{"verb":"shutdown"}"#, Duration::from_secs(300), pretty(json_out), |doc, ok| {
        if ok {
            outln!("{who}: ok, bold-sup is exiting");
        } else {
            fail(who, doc);
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn reload_and_drain_exit_70_when_no_supervisor_answers() {
        let state = std::env::temp_dir().join(format!("bold-noanswer-{}", std::process::id()));
        let ctx = crate::ctx::Ctx { tree: "bold".into(), state: state.clone(), root: "/r".into(), s6bin: "/b".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        assert_eq!(super::cmd_reload(&ctx, true), super::NO_ANSWER);
        assert_eq!(super::cmd_drain(&ctx, false), super::NO_ANSWER);
        assert!(!state.exists(), "a client verb creates nothing");
    }
}
