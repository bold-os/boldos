//! `boldos device serve`: the one long-lived program of the part (`docs/parts/devices.md`). It keeps one WebDriverAgent
//! runner alive on each enrolled phone (`engine.rs`) and lends the phones by lease (`bold_proto::device::Leases`).
//!
//! It runs as one uid, as the owner, without root and without helperd: every phone tool talks to `usbmuxd`
//! through `/var/run/usbmuxd`, which is mode 0666. The CLI talks to it over a Unix socket, `<state>/ctl.sock`, mode
//! 0600: one JSON request line, one JSON reply line. An `acquire` reply may take as long as its wait. There is no HTTP.
//!
//! Threads: the main thread accepts; each connection has a thread; one ticker thread runs the engine every tick.
//! Two locks. `Shared::engine` serialises the phone steps (a slow tool never blocks the socket, because no
//! connection takes it except `enroll`, `forget`, `up`, `down` and the session of a grant). `Board::core` is
//! short: the published views and the lease queue. The order is engine, then core, and nothing waits for the engine
//! while it holds the core. A second ticker runs the sessions of the personal phones (`personal::run`).
//!
//! A stop (SIGTERM) saves and exits 0. The runners and forwards keep running; the next daemon adopts them.

use super::board::{
    load_leases, load_session, lock, save_leases, say, token, Board, Config, Core, View,
};
use super::engine::Engine;
use super::personal;
use bold_proto::device::personal::{Session, Why};
use bold_proto::device::{self, Answer, Device, Lease, Mode, Sel, Waiter};
use bold_proto::json::{self, arr, b, n, obj, opt_s, s, Value};
use bold_proto::ExitCode;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// The longest request line.
const LINE_MAX: u64 = 64 * 1024;
/// At most this many connections at once; a client past it gets an answer that says so.
const CONNS_MAX: usize = 64;
/// How long a granted `wda` or `inspector` lease waits for the engine to give it a session before it goes without.
const SESSION_WAIT: Duration = Duration::from_secs(15);

/// How long a lease on a personal phone waits for the engine, before the phone is prepared.
const PERSONAL_WAIT: Duration = Duration::from_secs(40);

/// The least time a lease has while its phone is prepared: more than those waits and the steps after them take.
const PREPARE_S: u64 = 300;

pub struct Shared {
    pub board: Board,
    pub engine: Mutex<Engine>,
    pub started_ms: i64,
    conns: AtomicUsize,
}

// ── the answers ────────────────────────────────────────────────────────────────────────────────

fn ok(data: Value) -> Value {
    obj(vec![("ok", b(true)), ("code", n(0)), ("data", data)])
}

/// A refusal: `code` is the exit code the CLI gives. `data` may carry the status.
fn fail(code: ExitCode, error: &str, data: Option<Value>) -> Value {
    let mut o = obj(vec![
        ("ok", b(false)),
        ("code", n(code.code())),
        ("error", s(error)),
    ]);
    if let Some(d) = data {
        o.set("data", d);
    }
    o
}

fn view_json(v: &View, core: &Core) -> Value {
    let t = bold_proto::time::fmt_ts;
    let holder = core.leases.holder_of(&v.dev.name).map_or(Value::Null, |h| {
        obj(vec![
            ("owner", s(&h.owner)),
            ("mode", s(h.mode.as_str())),
            ("pid", h.pid.map_or(Value::Null, n)),
            ("since", s(&t(h.since_ms))),
            ("expires_at", s(&t(h.expires_ms))),
        ])
    });
    obj(vec![
        ("name", s(&v.dev.name)),
        ("udid", s(&v.dev.udid)),
        ("kind", s(&v.dev.kind)),
        ("rung", s(v.rung.as_str())),
        ("human", opt_s(&core.human(v))),
        ("since", s(&t(v.since_ms))),
        ("wda", s(&v.dev.wda_url())),
        ("runner", s(&v.dev.runner)),
        ("runner_pid", v.runner_pid.map_or(Value::Null, n)),
        ("adopted", b(v.adopted)),
        ("network_open", b(v.network_open)),
        ("session_id", opt_s(&v.session_id)),
        ("starts", n(v.starts)),
        ("last_error", opt_s(&v.last_error)),
        (
            "next_start",
            v.next_start_ms.map_or(Value::Null, |m| s(&t(m))),
        ),
        ("passcode", b(v.dev.passcode)),
        ("tags", arr(v.dev.tags.iter().map(|x| s(x)).collect())),
        (
            "personal",
            core.session(v).map_or(Value::Null, Session::status),
        ),
        ("holder", holder),
    ])
}

/// The whole status, for `boldos device`: every enrolled phone, the queue, the UDIDs on USB that nobody enrolled, and
/// the tools. Never a token: a lease is cooperative, but its token still belongs to its holder.
fn status_json(sh: &Shared) -> Value {
    let mut core = lock(&sh.board.core);
    sh.board.pump(&mut core);
    let t = bold_proto::time::now_ms();
    let devices: Vec<Value> = core.views.iter().map(|v| view_json(v, &core)).collect();
    let queue: Vec<Value> = core
        .leases
        .served_order()
        .iter()
        .map(|w| {
            obj(vec![
                ("owner", s(&w.owner)),
                ("mode", s(w.mode.as_str())),
                ("selector", s(&w.sel.text())),
                ("waiting_s", n(((t - w.since_ms) / 1000) as f64)),
            ])
        })
        .collect();
    obj(vec![
        ("state", s(&sh.board.cfg.state.to_string_lossy())),
        (
            "daemon",
            obj(vec![
                ("pid", n(std::process::id())),
                ("since", s(&bold_proto::time::fmt_ts(sh.started_ms))),
            ]),
        ),
        ("devices", arr(devices)),
        ("queue", arr(queue)),
        (
            "unenrolled",
            arr(core.unenrolled.iter().map(|u| s(u)).collect()),
        ),
        ("tools", sh.board.cfg.tools.status()),
    ])
}

/// What a holder gets: the grant. `session` is the daemon's live WDA session for a `wda` or `inspector` lease.
fn grant_json(l: &Lease, dev: &Device, session: Option<&str>) -> Value {
    let mut g = obj(vec![
        ("token", s(&l.token)),
        ("device", s(&dev.name)),
        ("udid", s(&dev.udid)),
        ("mode", s(l.mode.as_str())),
        ("wda", s(&dev.wda_url())),
        ("session_id", session.map_or(Value::Null, s)),
        ("expires_at", s(&bold_proto::time::fmt_ts(l.expires_ms))),
        ("owner", s(&l.owner)),
    ]);
    if let Some(p) = &dev.personal {
        g.set("personal", b(true));
        g.set("apps", arr(p.apps.iter().map(|a| s(a)).collect()));
    }
    g
}

fn engine_for<'a>(sh: &'a Shared, within: Duration) -> Option<MutexGuard<'a, Engine>> {
    let end = std::time::Instant::now() + within;
    loop {
        match sh.engine.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= end {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

// ── the operations ─────────────────────────────────────────────────────────────────────────────

fn phone_reply(sh: &Shared, name: &str) -> Value {
    let core = lock(&sh.board.core);
    match core.views.iter().find(|v| v.dev.name == name) {
        Some(v) => ok(view_json(v, &core)),
        None => fail(ExitCode::Usage, &format!("no phone named {name}"), None),
    }
}

fn op_enroll(sh: &Shared, req: &Value) -> Value {
    let mut e = lock(&sh.engine);
    let port = match req.num_of("port") {
        Some(p) => p,
        None => match e
            .reg
            .free_ports()
            .find(|p| TcpListener::bind(("127.0.0.1", *p)).is_ok())
        {
            Some(p) => f64::from(p),
            None => return fail(ExitCode::Internal, "no free port for the WDA forward", None),
        },
    };
    let mut rec = obj(vec![
        ("name", opt_s(&req.str_of("name"))),
        ("udid", opt_s(&req.str_of("udid"))),
        ("kind", s(device::KIND_IOS_USB)),
        ("wda_port", n(port)),
        (
            "passcode",
            b(req
                .get("passcode")
                .and_then(Value::as_bool)
                .unwrap_or(false)),
        ),
    ]);
    for k in ["runner", "ipa"] {
        if let Some(v) = req.str_of(k) {
            rec.set(k, s(&v));
        }
    }
    for k in ["tags", "personal"] {
        if let Some(t) = req.field(k) {
            rec.set(k, t.clone());
        }
    }
    let d = match Device::parse(&rec) {
        Ok(d) => d,
        Err(m) => return fail(ExitCode::Usage, &m, None),
    };
    match e.enroll(d.clone()) {
        Ok((runner, fwd)) => {
            say(&format!("{}: enrolled", d.name));
            if d.personal.is_some() {
                lock(&sh.board.core)
                    .personal
                    .insert(d.name.clone(), Session::default());
                if let Some(i) = e.idx(&d.name) {
                    e.personal_idle(i, &sh.board);
                }
            }
            e.publish(&sh.board);
            let adopted = obj(vec![
                ("runner", runner.map_or(Value::Null, n)),
                ("forward", fwd.map_or(Value::Null, n)),
            ]);
            drop(e);
            let mut r = phone_reply(sh, &d.name);
            if let Some(data) = r.get("data").cloned() {
                let mut data = data;
                data.set("adopted_pids", adopted);
                r.set("data", data);
            }
            r
        }
        Err(m) => fail(ExitCode::Usage, &m, None),
    }
}

fn op_forget(sh: &Shared, name: &str) -> Value {
    let mut e = lock(&sh.engine);
    let session = lock(&sh.board.core).personal.get(name).cloned();
    let session = session.unwrap_or_default();
    // Only the record knows the owner's own value: with it gone, the phone stays on Never for good.
    let why = match session.autolock.saved {
        _ if session.state.active() => Some(format!(
            "{name} is lent: run `boldos device reclaim {name}` first, so it is put back"
        )),
        Some(v) => Some(format!(
            "Auto-Lock on {name} is not put back to \"{v}\" yet: plug it in and run `boldos device lend {name}`, then `boldos device reclaim {name}`, then forget it"
        )),
        None => None,
    };
    if let Some(m) = why {
        return fail(ExitCode::StateConflict, &m, None);
    }
    if let Err(m) = e.forget(name) {
        return fail(ExitCode::Usage, &m, None);
    }
    {
        let mut core = lock(&sh.board.core);
        // The view goes first: the pass must not give this phone to a waiter.
        core.views.retain(|v| v.dev.name != name);
        core.personal.remove(name);
        sh.board.end_lease(
            &mut core,
            |h| h.device == name,
            |_| format!("{name}: its lease was ended"),
        );
    }
    e.publish(&sh.board);
    ok(obj(vec![("forgotten", s(name))]))
}

/// `lend` and `reclaim`: only the session changes here, so both answer at once. The personal thread does the work.
fn op_session(sh: &Shared, name: &str, lend: bool) -> Value {
    let mut core = lock(&sh.board.core);
    let Some(v) = core.views.iter().find(|v| v.dev.name == name) else {
        return fail(ExitCode::Usage, &format!("no phone named {name}"), None);
    };
    if v.dev.personal.is_none() {
        return fail(
            ExitCode::Usage,
            &format!("{name} is a test phone, always ready to lease: lend and reclaim are for a personal phone"),
            None,
        );
    }
    let changed = if lend {
        let t = bold_proto::time::now_ms();
        let (r, saved) = sh.board.edit(&mut core, name, |x| {
            x.lend(t, sh.board.cfg.timing.session_ms)
        });
        match (r, saved) {
            (Err(m), _) => {
                return fail(ExitCode::StateConflict, &format!("{name}: {m}"), None);
            }
            (Ok(changed), _) => changed,
        }
    } else {
        sh.board.end_session(&mut core, name, Why::Reclaimed)
    };
    if changed && lend {
        say(&format!("{name}: the owner lends it"));
        sh.board.kick(&mut core);
    }
    drop(core);
    let mut r = phone_reply(sh, name);
    r.set("changed", b(changed));
    r
}

/// `up` and `down` on a personal phone: its session has its own two commands.
fn not_personal(sh: &Shared, name: &str) -> Option<Value> {
    lock(&sh.board.core).personal.contains_key(name).then(|| {
        fail(
            ExitCode::Usage,
            &format!("{name} is a personal phone: use `boldos device lend {name}` and `boldos device reclaim {name}`"),
            None,
        )
    })
}

/// `up` and `down`: one call of the engine on a test phone, then the phone as it is after it.
fn op_phone(sh: &Shared, name: &str, f: impl FnOnce(&mut Engine, &Board) -> Option<()>) -> Value {
    if let Some(r) = not_personal(sh, name) {
        return r;
    }
    let mut e = lock(&sh.engine);
    if f(&mut e, &sh.board).is_none() {
        return fail(ExitCode::Usage, &format!("no phone named {name}"), None);
    }
    e.publish(&sh.board);
    drop(e);
    phone_reply(sh, name)
}

/// A client that closed its end: a waiter whose connection closes leaves the queue. The client sends one line and then
/// only waits, so a read that returns 0 bytes is the close; a stray byte is dropped.
fn client_gone(c: &UnixStream) -> bool {
    if c.set_nonblocking(true).is_err() {
        return true;
    }
    let mut b = [0u8; 1];
    let r = match (&*c).read(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => {
            e.kind() != std::io::ErrorKind::WouldBlock
                && e.kind() != std::io::ErrorKind::Interrupted
        }
    };
    let _ = c.set_nonblocking(false);
    r
}

/// What a waiter that was not granted is told, with every phone's rung and its words for a person.
fn dead_words(core: &Core, sel: &Sel) -> String {
    let lines: Vec<String> = core
        .views
        .iter()
        .filter(|v| match sel {
            Sel::Any => true,
            Sel::Names(n) => n.contains(&v.dev.name),
        })
        .map(|v| match core.human(v) {
            Some(h) => format!("{} is {}: {h}", v.dev.name, v.rung.as_str()),
            None => format!("{} is {}", v.dev.name, v.rung.as_str()),
        })
        .collect();
    lines.join(" ")
}

fn op_acquire(sh: &Shared, conn: &UnixStream, req: &Value) -> Value {
    let Some(mode) = req.str_of("mode").and_then(|m| Mode::parse(&m)) else {
        return fail(
            ExitCode::Usage,
            &format!("the mode is one of {}", Mode::NAMES.join(", ")),
            None,
        );
    };
    let sel = match req.field("selector").map(Sel::from_json) {
        Some(Ok(s)) => s,
        Some(Err(m)) => return fail(ExitCode::Usage, &m, None),
        None => Sel::Any,
    };
    let pid = req.num_of("pid").map(|p| p as u32).filter(|p| *p > 1);
    let pid_start = pid.and_then(|p| bold_sys::start_time_us(p as i32));
    if pid.is_some() && pid_start.is_none() {
        return fail(ExitCode::Usage, "the pid is not a running process", None);
    }
    let wait_s = req
        .num_of("wait_s")
        .map_or(60, |w| (w.max(0.0) as u64).min(device::MAX_WAIT_S));
    let ttl_s = device::clamp_ttl(req.num_of("ttl_s").map(|t| t.max(0.0) as u64));
    let owner = device::clean_owner(&req.str_of("owner").unwrap_or_default());
    let ticket = token();
    let t0 = bold_proto::time::now_ms();
    let deadline = t0 + wait_s as i64 * 1000;
    let outcome = {
        let mut core = lock(&sh.board.core);
        if let Sel::Names(names) = &sel {
            if let Some(bad) = names
                .iter()
                .find(|n| !core.views.iter().any(|v| &v.dev.name == *n))
            {
                return fail(ExitCode::Usage, &format!("no phone named {bad}"), None);
            }
        }
        // A capture drops the USB tunnel and ends the runner.
        let mut asked = core
            .views
            .iter()
            .filter(|v| match &sel {
                Sel::Names(names) => names.contains(&v.dev.name),
                Sel::Any => v.dev.personal.is_none(),
            })
            .peekable();
        if mode == Mode::Capture && asked.peek().is_some() && asked.all(|v| v.dev.passcode) {
            return fail(
                ExitCode::RefusedByPolicy,
                "a phone with a passcode gives no capture lease: a USB capture ends its runner, and a new one costs a person at the phone",
                None,
            );
        }
        core.leases.enqueue(Waiter {
            ticket: ticket.clone(),
            sel: sel.clone(),
            mode,
            owner: owner.clone(),
            pid,
            pid_start,
            since_ms: t0,
            deadline_ms: deadline + 1000,
            ttl_s,
        });
        sh.board.pump(&mut core);
        loop {
            if let Some(a) = core.outcomes.remove(&ticket) {
                break Some(a);
            }
            if !core.leases.queue.iter().any(|w| w.ticket == ticket) {
                break None; // reaped: its deadline passed
            }
            let t = bold_proto::time::now_ms();
            if t >= deadline {
                core.leases.leave(&ticket);
                break None;
            }
            if client_gone(conn) {
                core.leases.leave(&ticket);
                say(&format!("{owner}: the client left, no longer waiting"));
                return fail(ExitCode::Internal, "the client left", None);
            }
            let slice = Duration::from_millis(((deadline - t) as u64).min(500));
            core = sh
                .board
                .cv
                .wait_timeout(core, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
            sh.board.pump(&mut core);
        }
    };
    match outcome {
        Some(Answer::Granted(lease)) => {
            // Granted after the client left: give it back at once rather than hold the phone for its TTL.
            if client_gone(conn) {
                sh.board.end_lease(
                    &mut lock(&sh.board.core),
                    |h| h.token == lease.token,
                    |l| format!("lease to {} returned: the client left", l.owner),
                );
                return fail(ExitCode::Internal, "the client left", None);
            }
            let dev = lock(&sh.board.core)
                .views
                .iter()
                .find(|v| v.dev.name == lease.device)
                .map(|v| v.dev.clone());
            let Some(dev) = dev else {
                return fail(ExitCode::StateConflict, "the phone was forgotten", None);
            };
            prepared_lease(sh, conn, &lease, &dev)
        }
        Some(Answer::Dead) => {
            let core = lock(&sh.board.core);
            let words = dead_words(&core, &sel);
            drop(core);
            fail(
                ExitCode::StateConflict,
                &format!(
                    "no phone can serve a {} lease until a person acts: {words}",
                    mode.as_str()
                ),
                Some(status_json(sh)),
            )
        }
        Some(Answer::NoPhone) => fail(
            ExitCode::StateConflict,
            "no enrolled phone matches the selector",
            Some(status_json(sh)),
        ),
        None => fail(
            ExitCode::StateConflict,
            &format!("not granted in {wait_s} s: every phone in the selector is busy or not ready"),
            Some(status_json(sh)),
        ),
    }
}

/// A lease is answered after its phone is prepared for it. When that fails, or the client left meanwhile, the lease is
/// given back.
fn prepared_lease(sh: &Shared, conn: &UnixStream, lease: &Lease, dev: &Device) -> Value {
    // The preparation does not count against the TTL: the lease gets its own at the end.
    let ttl = ((lease.expires_ms - lease.since_ms) / 1000) as u64;
    let renew = |core: &mut Core, ttl: u64| {
        let t = bold_proto::time::now_ms();
        core.leases.renew(&lease.token, t, Some(ttl))
    };
    renew(&mut lock(&sh.board.core), ttl.max(PREPARE_S));
    let mut r = if dev.personal.is_some() {
        match engine_for(sh, PERSONAL_WAIT) {
            Some(mut e) => {
                let r = e.personal_grant(&dev.name, &lease.token, &sh.board);
                e.publish(&sh.board);
                r.map(Some)
            }
            None => Err("the device daemon is busy with another phone".to_string()),
        }
    } else if lease.mode.has_session() {
        Ok(engine_for(sh, SESSION_WAIT).and_then(|mut e| {
            let id = e.ensure_session(&dev.name);
            // The id shows in `status` as well.
            e.publish(&sh.board);
            id
        }))
    } else {
        Ok(None)
    };
    if client_gone(conn) {
        r = Err("the client left".to_string());
    }
    let mut core = lock(&sh.board.core);
    let live = renew(&mut core, ttl);
    let m = match (r, live) {
        (Ok(sid), Some(l)) => {
            save_leases(&sh.board.cfg.state, &core.leases);
            return ok(grant_json(
                &l,
                dev,
                sid.as_deref().filter(|_| l.mode.has_session()),
            ));
        }
        (Ok(_), None) => "the lease ended while the phone was prepared".to_string(),
        (Err(m), _) => m,
    };
    say(&format!(
        "lease to {} on {} returned: {m}",
        lease.owner, dev.name
    ));
    sh.board.end_lease(
        &mut core,
        |h| h.token == lease.token,
        |_| format!("{}: its lease was ended", dev.name),
    );
    sh.board.kick(&mut core);
    drop(core);
    fail(
        ExitCode::StateConflict,
        &format!("{}: {m}", dev.name),
        Some(status_json(sh)),
    )
}

fn op_renew(sh: &Shared, req: &Value) -> Value {
    let Some(tok) = req.str_of("token") else {
        return fail(ExitCode::Usage, "a token is needed", None);
    };
    let ttl = req.num_of("ttl_s").map(|t| t.max(0.0) as u64);
    let lease = {
        let mut core = lock(&sh.board.core);
        // An expired or dead holder is reaped first: it cannot renew past its TTL.
        sh.board.pump(&mut core);
        let l = core.leases.renew(&tok, bold_proto::time::now_ms(), ttl);
        if l.is_some() {
            save_leases(&sh.board.cfg.state, &core.leases);
        }
        l
    };
    let Some(l) = lease else {
        return fail(
            ExitCode::StateConflict,
            "not the holder: the lease ended",
            None,
        );
    };
    let core = lock(&sh.board.core);
    match core.views.iter().find(|v| v.dev.name == l.device) {
        Some(v) => ok(grant_json(&l, &v.dev, v.session_id.as_deref())),
        None => fail(ExitCode::StateConflict, "the phone was forgotten", None),
    }
}

fn op_release(sh: &Shared, req: &Value) -> Value {
    let Some(tok) = req.str_of("token") else {
        return fail(ExitCode::Usage, "a token is needed", None);
    };
    let ended = sh.board.end_lease(
        &mut lock(&sh.board.core),
        |h| h.token == tok,
        |l| format!("lease of {} on {} released", l.owner, l.device),
    );
    match ended {
        Some(_) => ok(obj(vec![("released", b(true))])),
        None => fail(
            ExitCode::StateConflict,
            "not the holder: the lease already ended",
            None,
        ),
    }
}

fn dispatch(sh: &Shared, conn: &UnixStream, req: &Value) -> Value {
    let name = req.str_of("name").filter(|n| device::name_ok(n));
    match (req.str_of("op").as_deref(), name) {
        (Some("status"), _) => ok(status_json(sh)),
        (Some("enroll"), _) => op_enroll(sh, req),
        (Some("forget"), Some(n)) => op_forget(sh, &n),
        (Some("up"), Some(n)) => op_phone(sh, &n, |e, board| e.up(&n, board)),
        (Some("down"), Some(n)) => op_phone(sh, &n, |e, _| e.down(&n)),
        (Some(op @ ("lend" | "reclaim")), Some(n)) => op_session(sh, &n, op == "lend"),
        (Some("forget" | "up" | "down" | "lend" | "reclaim"), None) => {
            fail(ExitCode::Usage, "a phone name is needed", None)
        }
        (Some("acquire"), _) => op_acquire(sh, conn, req),
        (Some("renew"), _) => op_renew(sh, req),
        (Some("release"), _) => op_release(sh, req),
        _ => fail(ExitCode::Usage, "unknown op", None),
    }
}

fn handle(sh: Arc<Shared>, mut conn: UnixStream) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let mut line = String::new();
    let read = BufReader::new((&conn).take(LINE_MAX + 1)).read_line(&mut line);
    let _ = conn.set_read_timeout(None);
    let reply = match read {
        Ok(0) | Err(_) => None,
        Ok(_) if line.len() as u64 > LINE_MAX => {
            Some(fail(ExitCode::Usage, "the request is too long", None))
        }
        Ok(_) => Some(match json::parse(line.trim()) {
            Ok(req) => dispatch(&sh, &conn, &req),
            Err(e) => fail(
                ExitCode::Usage,
                &format!("the request is not JSON: {e}"),
                None,
            ),
        }),
    };
    if let Some(r) = reply {
        let _ = conn.write_all(format!("{}\n", json::to_string(&r)).as_bytes());
    }
    sh.conns.fetch_sub(1, Ordering::SeqCst);
}

/// The ticker: every phone, one step at a time, every tick. A step holds the engine lock, not the core lock.
fn ticker(sh: Arc<Shared>) {
    loop {
        let names = {
            let mut e = lock(&sh.engine);
            e.tick_start();
            e.names()
        };
        for name in names {
            let mut e = lock(&sh.engine);
            if let Some(i) = e.idx(&name) {
                e.step(i, false, &sh.board);
                e.cap_logs(i, &sh.board);
                e.save(i);
                e.publish(&sh.board);
            }
        }
        // A tick with no phone still publishes (a TTL ends, a waiter's deadline passes).
        {
            let mut core = lock(&sh.board.core);
            sh.board.pump(&mut core);
        }
        std::thread::sleep(Duration::from_millis(sh.board.cfg.timing.tick_ms));
    }
}

/// `boldos device serve`. Exit 0 after SIGTERM or SIGINT; 5 when another daemon holds the state folder.
pub fn serve(cfg: Config, err: &mut dyn Write) -> i32 {
    let state = cfg.state.clone();
    let sock = state.join("ctl.sock");
    let fail_exit = |err: &mut dyn Write, code: ExitCode, m: String| {
        let _ = writeln!(err, "boldos: {m}");
        code.code()
    };
    if let Err(e) = std::fs::create_dir_all(&state)
        .and_then(|()| std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)))
    {
        return fail_exit(
            err,
            ExitCode::Internal,
            format!("cannot make {}: {e}", state.display()),
        );
    }
    // One daemon per state folder: a kernel lock that goes with the process, also after kill -9.
    let lock_file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("serve.lock"))
    {
        Ok(f) => f,
        Err(e) => {
            return fail_exit(
                err,
                ExitCode::Internal,
                format!("cannot open serve.lock: {e}"),
            )
        }
    };
    if lock_file.try_lock().is_err() {
        return fail_exit(
            err,
            ExitCode::StateConflict,
            format!("another boldos device serve runs for {}", state.display()),
        );
    }
    // Only the holder of the lock removes a socket file, so a stale one is safe to replace.
    let _ = std::fs::remove_file(&sock);
    if sock.as_os_str().len() >= 100 {
        return fail_exit(
            err,
            ExitCode::Usage,
            format!(
                "the socket path {} is too long (macOS allows 103 bytes): use a shorter --state",
                sock.display()
            ),
        );
    }
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            return fail_exit(
                err,
                ExitCode::Internal,
                format!("cannot listen on {}: {e}", sock.display()),
            )
        }
    };
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    if listener.set_nonblocking(true).is_err() {
        return fail_exit(
            err,
            ExitCode::Internal,
            "cannot set the socket to non-blocking".to_string(),
        );
    }
    let _ = bold_sys::catch(bold_sys::SIGTERM);
    let _ = bold_sys::catch(bold_sys::SIGINT);

    let cfg = Arc::new(cfg);
    let engine = Engine::load(cfg.clone());
    let enrolled = engine.names();
    let board = Board {
        cfg: cfg.clone(),
        core: Mutex::new(Core {
            leases: load_leases(&state, &enrolled),
            personal: engine
                .phones
                .iter()
                .filter(|p| p.dev.personal.is_some())
                .map(|p| (p.dev.name.clone(), load_session(&state, &p.dev.name)))
                .collect(),
            kick: true,
            ..Core::default()
        }),
        cv: Condvar::new(),
        kick: Condvar::new(),
    };
    let sh = Arc::new(Shared {
        board,
        engine: Mutex::new(engine),
        started_ms: bold_proto::time::now_ms(),
        conns: AtomicUsize::new(0),
    });
    {
        let mut e = lock(&sh.engine);
        e.publish(&sh.board);
    }
    say(&format!(
        "listening on {} ({} phone(s) enrolled)",
        sock.display(),
        enrolled.len()
    ));
    {
        let (sh, sh2) = (sh.clone(), sh.clone());
        if let Err(e) = std::thread::Builder::new()
            .name("device-tick".into())
            .spawn(move || ticker(sh))
            .and_then(|_| {
                std::thread::Builder::new()
                    .name("device-personal".into())
                    .spawn(move || personal::run(&sh2.engine, &sh2.board))
            })
        {
            return fail_exit(
                err,
                ExitCode::Internal,
                format!("cannot start the ticker: {e}"),
            );
        }
    }
    loop {
        if bold_sys::caught(bold_sys::SIGTERM) || bold_sys::caught(bold_sys::SIGINT) {
            break;
        }
        match listener.accept() {
            Ok((conn, _)) => {
                let _ = conn.set_nonblocking(false);
                if sh.conns.fetch_add(1, Ordering::SeqCst) >= CONNS_MAX {
                    sh.conns.fetch_sub(1, Ordering::SeqCst);
                    let mut c = conn;
                    let mut r = fail(
                        ExitCode::StateConflict,
                        "too many connections: try again",
                        None,
                    );
                    // The request was not read: this says nothing about a lease.
                    r.set("busy", b(true));
                    let _ = c.write_all(format!("{}\n", json::to_string(&r)).as_bytes());
                    continue;
                }
                let sh2 = sh.clone();
                if std::thread::Builder::new()
                    .name("device-conn".into())
                    .spawn(move || handle(sh2, conn))
                    .is_err()
                {
                    sh.conns.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                say(&format!("accept failed: {e}"));
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    // Save and go. The runners and the forwards keep running: the next daemon adopts them. `try_lock`: a step in a slow
    // tool must not hold the stop; its last save is at most one step old.
    say("stopping (the runners keep running)");
    if let Ok(e) = sh.engine.try_lock() {
        e.save_all();
    }
    // Each change of a lease was saved when it was made. Not again here: with an unread `devices.json` none was loaded.
    let _ = std::fs::remove_file(&sock);
    0
}
