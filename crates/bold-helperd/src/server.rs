//! Sockets and threads. One socket, `<run>/helper.sock`: root:_boldctl 0660 in production, so only root and
//! members of `_boldctl` can connect (defence in depth). The authority is the peer uid of each accepted
//! connection, read with `nix::unistd::getpeereid`: uid 0 is the root class, the install owner's uid is the
//! owner class, `_boldweb`'s uid is the web class, and any other uid is refused (exit 4, audited) before its
//! request is read. The request's `caller` field is a label for the audit log only.
//!
//! In test mode (`--test-mode`, never root) the real peer uid is still read, then mapped through the file
//! `<state>/test-uid-map` (lines `<uid> <class>`; absent, the process's own uid is the owner). Production
//! never reads that file.

use crate::dispatch;
use crate::policy::{self, Class};
use crate::report::{thread_failed, Reporter};
use crate::{expose, txn, Config, Ctx};
use bold_proto::envelope::{Envelope, Request, Response};
use bold_proto::wire::{
    read_frame, write_frame, DeadlineWriter, FrameError, REQUEST_MAX, RESPONSE_MAX,
};
use bold_proto::{json, ExitCode};
use nix::unistd::{geteuid, getpeereid};
use std::fs::DirBuilder;
use std::io::{BufReader, Read};
use std::os::unix::fs::{chown, DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The rate-limited reports live in `report.rs`; the old paths stay.
pub use crate::report::{ThreadReports, ERROR_REPORT_EVERY};

/// A `sockaddr_un` path holds 104 bytes on macOS, including the NUL.
const SOCKET_PATH_MAX: usize = 100;

/// A connection's caller (it lives in `policy`: it is the caller class).
pub use crate::policy::Peer;

pub struct Server {
    ctx: Arc<Ctx>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Fires an armed dead-man at its deadline (`txn::watch`).
    watcher: Option<JoinHandle<()>>,
    /// The resource guard's thread (`guard.rs`).
    guard: Option<JoinHandle<()>>,
    /// The start reconcile (`update::start`), until `reconciled` takes it.
    reconcile: Option<JoinHandle<()>>,
}

fn mkdir(path: &Path, mode: u32) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))
}

/// The ids helperd needs to start. Only the owner is required: with no `--web-uid` there is no dashboard
/// (a profile without one), `Class::Web` never matches, and a connection from any other uid is refused.
/// Rendering a release's plists still needs every id (`plists::render`): the signed update path is the
/// appliance profile's.
fn required_ids(cfg: &Config) -> Result<(), String> {
    if cfg.owner_uid.is_none() {
        return Err("--owner-uid is required".to_string());
    }
    Ok(())
}

pub fn socket_path(run: &Path) -> PathBuf {
    run.join(bold_proto::paths::HELPER_SOCKET_NAME)
}

/// The class of a connection from `uid`. Production: `policy::classify`. Test mode: the uid is first
/// remapped through `<state>/test-uid-map`.
fn class_of(cfg: &Config, own_uid: u32, uid: u32) -> Option<Class> {
    if !cfg.test_mode {
        return policy::classify(uid, cfg.owner_uid, cfg.web_uid);
    }
    let map = std::fs::read_to_string(cfg.state.join("test-uid-map")).unwrap_or_default();
    for line in map.lines() {
        let mut f = line.split_whitespace();
        if f.next().and_then(|t| t.parse::<u32>().ok()) == Some(uid) {
            return match f.next() {
                Some("root") => Some(Class::Root),
                Some("owner") => Some(Class::Owner),
                Some("web") => Some(Class::Web),
                _ => None,
            };
        }
    }
    (uid == own_uid && map.trim().is_empty()).then_some(Class::Owner)
}

fn bind(path: &Path, cfg: &Config) -> Result<UnixListener, String> {
    if path.as_os_str().len() > SOCKET_PATH_MAX {
        return Err(format!(
            "socket path is too long for AF_UNIX: {}",
            path.display()
        ));
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            return Err(format!("{} exists and is not a socket", path.display()));
        }
        std::fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    let l = UnixListener::bind(path).map_err(|e| format!("cannot bind {}: {e}", path.display()))?;
    // Until the next two steps the file is root-only (umask 022 leaves no write bit for others).
    if cfg.test_mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    } else {
        let gid = cfg.ctl_gid.ok_or("--ctl-gid is required")?;
        chown(path, Some(0), Some(gid))
            .map_err(|e| format!("cannot chown {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
            .map_err(|e| e.to_string())?;
        let m = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if m.uid() != 0 || m.gid() != gid || m.mode() & 0o777 != 0o660 {
            return Err(format!(
                "{} is not root:{gid} with mode 0660",
                path.display()
            ));
        }
    }
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(l)
}

impl Server {
    pub fn start(cfg: Config) -> Result<Server, String> {
        mkdir(&cfg.state, 0o755)?;
        let uid = geteuid().as_raw();
        match (cfg.test_mode, uid) {
            (true, 0) => return Err("test mode refuses to run as root".to_string()),
            (false, u) if u != 0 => {
                return Err("helperd must run as root (use --test-mode in tests)".to_string())
            }
            _ => {}
        }
        for (d, mode) in [
            ("plans", 0o700),
            ("approvals", 0o700),
            ("jobs", 0o700),
            ("journal", 0o700),
            ("snapshots", 0o700),
            ("deadman", 0o700),
            ("verify", 0o755),
        ] {
            mkdir(&cfg.state.join(d), mode)?;
        }
        mkdir(&cfg.run, 0o755)?;
        // R1.8: the shared slot directory of `boldos slot`. A failure is logged; helperd still starts.
        if let Err(e) = crate::admit::prepare_slots(&cfg) {
            bold_proto::logeln!("bold-helperd: slot directory not ready: {e}");
        }
        // pf forgets an anchor's rules at boot: the guest network of the package apps that ask is loaded again here
        // (`pkgneeds.rs`). A failure is logged, and the app's verify line is red.
        crate::pkgneeds::reapply(&cfg);
        let ctx = Arc::new(Ctx::open(cfg)?);
        txn::recover(&ctx);
        expose::recover(&ctx);
        crate::dispatch::settle_jobs(&ctx);
        // An open update switch takes the lock before the first connection (`update.rs`).
        let reconcile = crate::update::start(&ctx, crate::dispatch::handle_auto);
        // The automatic cleanup's timer (`autoclean.rs`; none in tests).
        crate::autoclean::start(&ctx);
        // The daily disk report's timer (`daily.rs`; none in tests).
        crate::daily::start(&ctx);

        if !ctx.cfg.test_mode {
            required_ids(&ctx.cfg)?;
        }
        let stop = Arc::new(AtomicBool::new(false));
        // The guard thread's memory, shared with `verify` on the connection threads (`guard::State`).
        let gs = Arc::new(crate::guard::State::default());
        let listener = bind(&socket_path(&ctx.cfg.run), &ctx.cfg)?;
        // Every thread is started with a fallible spawn: with no thread to be had, helperd refuses to start (and
        // launchd starts it again) instead of panicking half-started.
        let mut server = Server {
            ctx: ctx.clone(),
            stop: stop.clone(),
            thread: None,
            watcher: None,
            guard: None,
            reconcile,
        };
        let no_thread = |what: &str, e: std::io::Error| format!("no thread for the {what}: {e}");
        server.thread = Some({
            let (ctx, gs, stop) = (ctx.clone(), gs.clone(), stop.clone());
            std::thread::Builder::new()
                .name("helperd-accept".into())
                .spawn(move || accept_loop(&ctx, &gs, uid, &listener, &stop))
                .map_err(|e| no_thread("accept loop", e))?
        });
        let watcher = {
            let (ctx, stop) = (ctx.clone(), stop.clone());
            std::thread::Builder::new()
                .name("helperd-watch".into())
                .spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        txn::watch(&ctx);
                        std::thread::sleep(Duration::from_millis(200));
                    }
                })
        };
        match watcher {
            Ok(w) => server.watcher = Some(w),
            Err(e) => {
                server.stop();
                return Err(no_thread("dead-man watcher", e));
            }
        }
        match crate::guard::start(ctx.clone(), gs, stop.clone()) {
            Ok(g) => server.guard = Some(g),
            Err(e) => {
                server.stop();
                return Err(no_thread("resource guard", e));
            }
        }
        // The launchd facts `status` and `verify` read (`probe.rs`). Not fatal: without the thread those facts
        // read as unknown, never as healthy.
        if let Err(e) = crate::probe_thread::start(ctx.clone(), stop.clone()) {
            thread_failed(&ctx, "the launchd probe", &e);
        }
        // The guest link (`guestlink.rs`): a hint to each VM guest and `guests.json` for the lifeboat. Not fatal: with no
        // thread the lifeboat reads no file, which it reads as no information.
        if let Err(e) = crate::guestlink::start(ctx.clone(), stop.clone()) {
            thread_failed(&ctx, "the guest link", &e);
        }
        Ok(server)
    }

    /// This server once the thread of its start reconcile has ended, or waits behind a change that holds the lock (that
    /// can take minutes, and that change refuses others anyway). A panic of the thread goes on here. For a test that
    /// sends a change right after a start: without it the change can meet the reconcile's lock and get a state conflict
    /// (tests/apps.rs failed a full gate that way on 2026-12-21). Returns at once when a switch is open. helperd itself
    /// does not wait.
    pub fn reconciled(mut self) -> Server {
        while let Some(t) = self.reconcile.take() {
            if t.is_finished() {
                if let Err(p) = t.join() {
                    std::panic::resume_unwind(p);
                }
                break;
            }
            self.reconcile = Some(t);
            if (self.ctx.holder()).is_some_and(|h| h.verb != crate::START_RECONCILE) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self
    }

    pub fn socket(&self) -> PathBuf {
        socket_path(&self.ctx.cfg.run)
    }

    /// Run until the process is killed (the daemon's main).
    pub fn wait(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// Stop listening and remove the socket. Requests in flight finish on their own threads.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.watcher.take() {
            let _ = t.join();
        }
        if let Some(t) = self.guard.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(socket_path(&self.ctx.cfg.run));
    }
}

/// The open connections, so that a new one can push out the oldest idle one when they reach `conn_max`.
#[derive(Default)]
struct Conns {
    next: u64,
    slots: Vec<Slot>,
}

struct Slot {
    id: u64,
    stream: UnixStream,
    /// A verb is running on it: never pushed out.
    busy: Arc<AtomicBool>,
    since: std::time::Instant,
}

/// A connection's slot, released when this drops. It is made right after `admit` and moved into the thread's closure,
/// which a failed spawn drops at once, so no path leaves a slot behind (before 2026-12-12 it was made inside the
/// thread, and a failed spawn leaked it: enough of them and every connection was refused busy).
struct SlotGuard {
    conns: Arc<Mutex<Conns>>,
    ctx: Arc<Ctx>,
    id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        crate::lock(&self.conns).slots.retain(|s| s.id != self.id);
        self.ctx.guard.conns.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Starts a connection's thread: `std::thread::Builder::spawn` in production, a failing one in a test.
type Spawner = dyn Fn(Box<dyn FnOnce() + Send>) -> std::io::Result<()>;

fn spawn_thread(f: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("helperd-conn".into())
        .spawn(f)
        .map(|_| ())
}

/// The accept loop's wait after an error: doubled each time from `ACCEPT_BACKOFF_MIN` up to `ACCEPT_BACKOFF_MAX`,
/// back to the minimum after a good accept. Out of descriptors (EMFILE), accept fails at once every time: a fixed
/// short sleep turned that into a log line every 200 ms forever.
pub const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(50);
pub const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(5);
pub fn next_backoff(cur: Duration) -> Duration {
    cur.saturating_mul(2)
        .clamp(ACCEPT_BACKOFF_MIN, ACCEPT_BACKOFF_MAX)
}

fn busy_response() -> Response {
    let mut e = Envelope::new("request", false);
    e.error = Some("helperd is busy: every connection is running a verb".to_string());
    e.suggestion = Some("try again in a few seconds".to_string());
    Response {
        id: String::new(),
        exit: ExitCode::StateConflict,
        envelope: e,
    }
}

/// Make room for one more connection: below the cap, yes; at it, close the oldest idle one; with none idle, no.
fn admit(ctx: &Ctx, conns: &Mutex<Conns>, conn: &UnixStream) -> Option<(u64, Arc<AtomicBool>)> {
    let mut c = crate::lock(conns);
    if c.slots.len() >= ctx.cfg.conn_max.max(1) {
        let idle = c
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.busy.load(Ordering::SeqCst))
            .min_by_key(|(_, s)| s.since)
            .map(|(i, _)| i);
        let s = c.slots.remove(idle?);
        let _ = s.stream.shutdown(std::net::Shutdown::Both);
        ctx.guard.evicted.fetch_add(1, Ordering::Relaxed);
    }
    let stream = conn.try_clone().ok()?;
    c.next += 1;
    let id = c.next;
    let busy = Arc::new(AtomicBool::new(false));
    c.slots.push(Slot {
        id,
        stream,
        busy: busy.clone(),
        since: std::time::Instant::now(),
    });
    ctx.guard.conns.fetch_add(1, Ordering::SeqCst);
    Some((id, busy))
}

/// Answer busy at once, from the calling thread, and close.
fn answer_busy(conn: &UnixStream) {
    let _ = conn.set_write_timeout(Some(Duration::from_millis(200)));
    let mut w = conn;
    let _ = write_frame(&mut w, &busy_response().to_json(), RESPONSE_MAX);
}

/// Admit one accepted connection and start its thread with `spawn`. With every slot busy, or with no thread to be
/// had, the caller gets the busy answer from this thread and the slot is released at once.
fn take_conn(
    ctx: &Arc<Ctx>,
    gs: &Arc<crate::guard::State>,
    conns: &Arc<Mutex<Conns>>,
    own_uid: u32,
    conn: UnixStream,
    spawn: &Spawner,
) {
    let accepted = Instant::now();
    let _ = conn.set_nonblocking(false);
    let Some((id, busy)) = admit(ctx, conns, &conn) else {
        // Every slot runs a verb.
        ctx.guard.refused_busy.fetch_add(1, Ordering::Relaxed);
        answer_busy(&conn);
        return;
    };
    let slot = SlotGuard {
        conns: conns.clone(),
        ctx: ctx.clone(),
        id,
    };
    // For the busy answer when no thread starts (the closure, and `conn` in it, are gone then).
    let reply = conn.try_clone().ok();
    let (ctx2, gs2) = (ctx.clone(), gs.clone());
    let spawned = spawn(Box::new(move || {
        let _slot = slot;
        // No uid, no class: refuse before reading anything.
        match getpeereid(&conn) {
            Ok((uid, _gid)) => {
                let uid = uid.as_raw();
                match class_of(&ctx2.cfg, own_uid, uid) {
                    Some(class) => serve(
                        &ctx2,
                        &gs2,
                        Peer {
                            uid,
                            class,
                            accepted,
                        },
                        conn,
                        &busy,
                    ),
                    None => refuse(&ctx2, Some(uid), conn),
                }
            }
            Err(_) => refuse(&ctx2, None, conn),
        }
    }));
    if let Err(e) = spawned {
        if let Some(r) = reply {
            answer_busy(&r);
        }
        thread_failed(ctx, "a connection", &e);
    }
}

/// Sleep `d` in short steps, so a stop is seen within 100 ms.
fn nap(d: Duration, stop: &AtomicBool) {
    let until = Instant::now() + d;
    while !stop.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

fn accept_loop(
    ctx: &Arc<Ctx>,
    gs: &Arc<crate::guard::State>,
    own_uid: u32,
    l: &UnixListener,
    stop: &AtomicBool,
) {
    let conns = Arc::new(Mutex::new(Conns::default()));
    let mut backoff = ACCEPT_BACKOFF_MIN;
    let mut errors = Reporter::default();
    while !stop.load(Ordering::SeqCst) {
        match l.accept() {
            Ok((conn, _)) => {
                backoff = ACCEPT_BACKOFF_MIN;
                take_conn(ctx, gs, &conns, own_uid, conn, &spawn_thread);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                ctx.guard.accept_errors.fetch_add(1, Ordering::Relaxed);
                if let Some(count) = errors.hit(Instant::now()) {
                    bold_proto::logeln!(
                        "bold-helperd: accept: {e} ({count} since the last report; next try in {} ms)",
                        backoff.as_millis()
                    );
                    ctx.event(
                        "guard.accept.error",
                        bold_proto::event::Sev::Error,
                        &format!("accept on the helper socket failed: {e}"),
                        None,
                        json::obj(vec![
                            ("error", json::s(&e.to_string())),
                            ("count", json::n(count as f64)),
                            ("backoff_ms", json::n(backoff.as_millis() as f64)),
                        ]),
                        None,
                    );
                }
                nap(backoff, stop);
                backoff = next_backoff(backoff);
            }
        }
    }
}

/// Answer exit 4 without parsing the request, audit it, and close. The request is read and dropped only so
/// that the close does not reset the connection before the peer reads the answer.
fn refuse(ctx: &Ctx, uid: Option<u32>, conn: UnixStream) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_read_timeout(Some(Duration::from_secs(1)));
    let resp = dispatch::refuse_peer(ctx, uid);
    let Ok(mut w) = conn.try_clone() else { return };
    let _ = write_frame(&mut w, &resp.to_json(), RESPONSE_MAX);
    let _ = conn.shutdown(std::net::Shutdown::Write);
    let mut sink = [0u8; 4096];
    let mut left = REQUEST_MAX;
    let mut r = &conn;
    while left > 0 {
        match r.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n),
        }
    }
}

/// Exit 64 for a line that is not a request. The id is echoed when the line is JSON with a string `id`, so the
/// client can match the answer to its call.
fn error_response(msg: &str, id: Option<String>) -> Response {
    let mut e = Envelope::new("request", false);
    e.error = Some(msg.to_string());
    Response {
        id: id.unwrap_or_default(),
        exit: ExitCode::Usage,
        envelope: e,
    }
}

/// Parse one request line. On error, also the line's `id` when it has one.
fn parse_request(line: &str) -> Result<Request, (String, Option<String>)> {
    let v = json::parse(line).map_err(|e| (e, None))?;
    Request::from_json(&v).map_err(|e| (e, v.str_of("id")))
}

/// The read side of a connection with two clocks: `wait` for the first byte of a request, then `wait` for the
/// whole line from that byte on. A per-read timeout alone lets a client that sends one byte now and then hold
/// the thread forever (slowloris).
struct Timed {
    conn: UnixStream,
    wait: Duration,
    line_until: Option<Instant>,
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = match self.line_until {
            None => self.wait,
            Some(t) => t
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "request line deadline")
                })?,
        };
        self.conn.set_read_timeout(Some(left))?;
        let n = self.conn.read(buf)?;
        if n > 0 && self.line_until.is_none() {
            self.line_until = Some(Instant::now() + self.wait);
        }
        Ok(n)
    }
}

/// Serve requests on one connection until the client closes it or sends something that cannot be framed.
/// `busy` is set while a verb runs, so the connection cap never pushes out a connection mid-verb.
fn serve(ctx: &Ctx, gs: &crate::guard::State, peer: Peer, conn: UnixStream, busy: &AtomicBool) {
    let _ = conn.set_nonblocking(false);
    let Ok(mut w) = conn.try_clone() else { return };
    let wait = ctx.cfg.read_deadline;
    // The client has the same time to take the whole answer: one that does not read would keep its slot for good.
    let answer = |w: &mut UnixStream, resp: &Response| {
        let mut w = DeadlineWriter::new(w, Instant::now() + wait);
        write_frame(&mut w, &resp.to_json(), RESPONSE_MAX)
    };
    let mut r = BufReader::new(Timed {
        conn,
        wait,
        line_until: None,
    });
    loop {
        let frame = read_frame(&mut r, REQUEST_MAX);
        if matches!(frame, Ok(Some(_))) {
            busy.store(true, Ordering::SeqCst);
        }
        // The next line's clock starts at its own first byte.
        r.get_mut().line_until = None;
        let resp = match frame {
            Ok(None) => return,
            Ok(Some(line)) => match parse_request(&line) {
                Ok(mut req) => {
                    // The owner's own act (`Surfaces::by_hand`): another admin's sudo is root on a terminal too, and does
                    // not count. Policy then refuses it as it refuses a root without a terminal.
                    let by_hand =
                        bold_proto::verb::find(&req.verb).is_some_and(|v| v.surfaces.by_hand);
                    if by_hand && peer.class == Class::Root {
                        req.tty &= crate::signin::from_the_owner(ctx, &r.get_ref().conn);
                    }
                    // A panic in a verb answers exit 70 and does not take the daemon down.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        dispatch::handle_in(ctx, gs, peer, &req)
                    }))
                    .unwrap_or_else(|_| {
                        let mut e = Envelope::new(&req.verb, false);
                        e.error = Some("internal error: the verb panicked".to_string());
                        Response {
                            id: req.id.clone(),
                            exit: ExitCode::Internal,
                            envelope: e,
                        }
                    })
                }
                Err((e, id)) => error_response(&e, id),
            },
            Err(FrameError::TooLong) => {
                let _ = answer(
                    &mut w,
                    &error_response("request is longer than 64 KiB", None),
                );
                return;
            }
            // The newline was found, so the stream is still in step: answer and read on.
            Err(FrameError::NotUtf8) => error_response("request is not UTF-8", None),
            // A timeout (or a reset): the read deadline passed before the whole request came.
            Err(FrameError::Io(_)) => {
                ctx.guard.timed_out.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Err(_) => return,
        };
        let wrote = answer(&mut w, &resp);
        busy.store(false, Ordering::SeqCst);
        if wrote.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_id_is_required_and_no_web_uid_means_no_web_class() {
        let mut cfg = Config::under(Path::new("/nonexistent"), Path::new("/nonexistent"));
        cfg.owner_uid = None;
        cfg.web_uid = Some(300);
        assert!(required_ids(&cfg).is_err(), "no owner: refuse to start");
        cfg.owner_uid = Some(501);
        cfg.web_uid = None;
        assert!(
            required_ids(&cfg).is_ok(),
            "no web uid: a box without the dashboard starts"
        );
        assert_eq!(
            class_of(&cfg, 0, 300),
            None,
            "the would-be web uid is refused at connect"
        );
        assert_eq!(class_of(&cfg, 0, 501), Some(Class::Owner));
    }

    fn ctx(tag: &str) -> (Arc<Ctx>, PathBuf) {
        let root = std::env::temp_dir().join(format!("bhs{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        (Arc::new(Ctx::open(cfg).unwrap()), root)
    }

    #[test]
    fn a_failed_spawn_releases_the_slot_and_answers_busy() {
        let (ctx, root) = ctx("spawn");
        let conns = Arc::new(Mutex::new(Conns::default()));
        let fail: &Spawner = &|_f| Err(std::io::Error::other("no threads (test)"));
        for _ in 0..3 {
            let (ours, theirs) = UnixStream::pair().unwrap();
            take_conn(&ctx, &Arc::default(), &conns, 0, ours, fail);
            // The caller is told busy, not left hanging.
            let mut r = BufReader::new(&theirs);
            let line = read_frame(&mut r, RESPONSE_MAX).unwrap().unwrap();
            assert!(line.contains("busy"), "{line}");
        }
        // Negative control for the leak of 2026-12-12: each failed spawn left one slot and one count behind.
        assert_eq!(ctx.guard.conns.load(Ordering::SeqCst), 0);
        assert!(crate::lock(&conns).slots.is_empty());
        assert_eq!(ctx.guard.no_thread.load(Ordering::SeqCst), 3);
        // A spawn that works keeps the slot until the thread's closure is dropped.
        let keep: &Spawner = &|f| {
            drop(f);
            Ok(())
        };
        let (ours, _theirs) = UnixStream::pair().unwrap();
        take_conn(&ctx, &Arc::default(), &conns, 0, ours, keep);
        assert_eq!(
            ctx.guard.conns.load(Ordering::SeqCst),
            0,
            "the closure was dropped, so its slot went"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn accept_errors_back_off_to_a_cap_and_are_reported_once_a_minute() {
        let mut d = ACCEPT_BACKOFF_MIN;
        let mut seen = vec![d];
        for _ in 0..12 {
            d = next_backoff(d);
            seen.push(d);
        }
        assert_eq!(seen[1], ACCEPT_BACKOFF_MIN * 2);
        assert!(seen.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(*seen.last().unwrap(), ACCEPT_BACKOFF_MAX);
        assert_eq!(next_backoff(Duration::ZERO), ACCEPT_BACKOFF_MIN);
        let t = Instant::now();
        let mut r = Reporter::default();
        assert_eq!(r.hit(t), Some(1), "the first error is reported at once");
        assert_eq!(r.hit(t + Duration::from_secs(1)), None);
        assert_eq!(r.hit(t + Duration::from_secs(2)), None);
        assert_eq!(
            r.hit(t + ERROR_REPORT_EVERY),
            Some(3),
            "then with the count since"
        );
    }
}
