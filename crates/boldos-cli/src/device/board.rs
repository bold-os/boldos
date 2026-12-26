//! What the engine, the personal phones and the socket share: the settings, what the engine published, the lease queue
//! with its one pass, the sessions of the personal phones, and the daemon's log line, clock and notice hook. It uses
//! none of them, so none of them needs the daemon.

use super::tools::Tools;
use bold_proto::device::personal::{Session, State, Why};
use bold_proto::device::{self, Answer, Device, Lease, Leases, Rung};
use bold_proto::json::{self, arr, n, obj, Value};
use bold_proto::{fsx, logeln};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub fn now() -> i64 {
    bold_proto::time::now_ms()
}

/// A log line of the daemon, with the time of day.
pub fn say(m: &str) {
    let ts = bold_proto::time::fmt_ts(now());
    logeln!("[device {}] {m}", ts.get(11..19).unwrap_or(""));
}

/// The times of the engine. The product values are the Mes rig's; a test replaces them with
/// `BOLD_TEST_DEVICE_TIMING` (`tick=100,probe=200,...`, in ms), because no test may wait 15 s for a tick.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// The engine runs every phone this often.
    pub tick_ms: u64,
    /// WDA is probed this often (`GET /status`).
    pub probe_every_ms: i64,
    /// A start with no `testCaseDidStart` line after this long is killed and retried.
    pub start_wait_ms: i64,
    /// A refused start is retried after this long.
    pub refused_retry_ms: i64,
    /// An unpaired, devmode-off or no-runner phone is looked at again this often.
    pub recheck_ms: i64,
    /// A rung must hold this long before a notice goes out.
    pub notify_debounce_ms: i64,
    /// After a phone is plugged in again, wait this long before the start.
    pub settle_ms: i64,
    /// The backoff after a failed start is 5 s, 10 s, ... times this over 1000.
    pub backoff_unit_ms: i64,
    /// A runner that was told to stop gets this long before it is killed.
    pub kill_grace_ms: i64,
    /// `device with` renews its lease this often; 0 is a third of the TTL.
    pub renew_ms: i64,
    /// The session checks of a personal phone that is lent.
    pub check_ms: i64,
    /// Its Auto-Lock value is put back this long after the last lease.
    pub idle_ms: i64,
    /// Its session ends by itself after this long.
    pub session_ms: i64,
    /// The wait after each tap in the Settings app.
    pub ui_ms: i64,
}

impl Timing {
    pub fn real() -> Timing {
        Timing {
            tick_ms: 15_000,
            probe_every_ms: device::PROBE_EVERY_MS,
            start_wait_ms: device::START_WAIT_MS,
            refused_retry_ms: device::REFUSED_RETRY_MS,
            recheck_ms: 60_000,
            notify_debounce_ms: 30_000,
            settle_ms: 5_000,
            backoff_unit_ms: 1_000,
            kill_grace_ms: 5_000,
            renew_ms: 0,
            check_ms: device::personal::CHECK_EVERY_MS,
            idle_ms: device::personal::IDLE_RESTORE_MS,
            session_ms: device::personal::SESSION_MS,
            ui_ms: 700,
        }
    }

    /// `real`, with the test overrides of `BOLD_TEST_DEVICE_TIMING`.
    pub fn from_env() -> Timing {
        let mut t = Timing::real();
        let Some(spec) = std::env::var("BOLD_TEST_DEVICE_TIMING").ok() else {
            return t;
        };
        for kv in spec.split(',') {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            let Ok(v) = v.parse::<i64>() else { continue };
            match k {
                "tick" => t.tick_ms = v.max(10) as u64,
                "probe" => t.probe_every_ms = v,
                "start_wait" => t.start_wait_ms = v,
                "refused_retry" => t.refused_retry_ms = v,
                "recheck" => t.recheck_ms = v,
                "debounce" => t.notify_debounce_ms = v,
                "settle" => t.settle_ms = v,
                "backoff" => t.backoff_unit_ms = v,
                "kill_grace" => t.kill_grace_ms = v,
                "renew" => t.renew_ms = v,
                "check" => t.check_ms = v,
                "idle" => t.idle_ms = v,
                "session" => t.session_ms = v,
                "ui" => t.ui_ms = v,
                _ => {}
            }
        }
        t
    }
}

pub struct Config {
    pub state: PathBuf,
    pub tools: Tools,
    pub notify: Option<Vec<String>>,
    pub timing: Timing,
}

/// What `status` and the grant pass know about one phone: what the engine published after its last step.
#[derive(Clone)]
pub struct View {
    pub dev: Device,
    pub rung: Rung,
    pub since_ms: i64,
    pub runner_pid: Option<i32>,
    pub adopted: bool,
    /// The runner is from an older version: the whole network reaches WDA.
    pub network_open: bool,
    pub session_id: Option<String>,
    pub starts: u32,
    pub last_error: Option<String>,
    pub next_start_ms: Option<i64>,
}

#[derive(Default)]
pub struct Core {
    pub leases: Leases,
    pub views: Vec<View>,
    pub unenrolled: Vec<String>,
    /// The answer to a waiter, by its ticket: the pass writes it, the waiter's thread takes it.
    pub outcomes: HashMap<String, Answer>,
    /// The session of each personal phone, by name.
    pub personal: HashMap<String, Session>,
    /// The sessions whose last write failed: the file is older than `personal`.
    pub unsaved: HashSet<String>,
    /// The personal thread has something to do now.
    pub kick: bool,
}

impl Core {
    pub fn session(&self, v: &View) -> Option<&Session> {
        v.dev.personal.as_ref()?;
        self.personal.get(&v.dev.name)
    }

    /// The line for a person: the rung's, or for a personal phone its session's.
    pub fn human(&self, v: &View) -> Option<String> {
        match self.session(v) {
            Some(x) => x.human(&v.dev.name, v.rung != Rung::Unplugged),
            None => v.rung.human(&v.dev.name, v.dev.passcode),
        }
    }
}

/// The part of the daemon that every thread can reach without the engine.
pub struct Board {
    pub cfg: Arc<Config>,
    pub core: Mutex<Core>,
    pub cv: Condvar,
    /// Wakes the personal thread (`Core::kick`).
    pub kick: Condvar,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ── tokens and leases on disk ─────────────────────────────────────────────────────────────────

/// 128 random bits as 32 hex digits (URL-safe). `/dev/urandom`, else the random keys std seeds its hash maps with.
pub fn token() -> String {
    let mut raw = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .is_err()
    {
        use std::hash::{BuildHasher, Hasher};
        for chunk in raw.chunks_mut(8) {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(u128::from(bold_proto::time::now_ms().unsigned_abs()));
            chunk.copy_from_slice(&h.finish().to_ne_bytes());
        }
    }
    raw.iter().map(|x| format!("{x:02x}")).collect()
}

fn leases_path(state: &Path) -> PathBuf {
    state.join("leases.json")
}

pub fn save_leases(state: &Path, l: &Leases) {
    let v = obj(vec![
        ("v", n(1)),
        (
            "holders",
            arr(l.holders.iter().map(Lease::to_json).collect()),
        ),
    ]);
    if let Err(e) = fsx::write_atomic(
        &leases_path(state),
        json::to_pretty(&v).as_bytes(),
        0o600,
        false,
    ) {
        say(&format!("cannot write leases.json: {e}"));
    }
}

/// The holders that were there when the last daemon stopped, minus those whose TTL ran out or whose pid died.
pub fn load_leases(state: &Path, enrolled: &[String]) -> Leases {
    let mut l = Leases::default();
    let Ok(text) = std::fs::read_to_string(leases_path(state)) else {
        return l;
    };
    let Ok(v) = json::parse(text.trim()) else {
        return l;
    };
    for h in v.items("holders") {
        if let Some(h) = Lease::from_json(h).filter(|h| enrolled.contains(&h.device)) {
            if l.holder_of(&h.device).is_none() {
                l.holders.push(h);
            }
        }
    }
    l.reap(bold_proto::time::now_ms(), &pid_alive);
    l
}

/// A pid that was recorded with its start time is the same process only when the start time still matches.
fn pid_alive(pid: u32, start: Option<u64>) -> bool {
    let pid = pid as i32;
    match start {
        Some(st) => bold_sys::start_time_us(pid) == Some(st),
        None => bold_sys::alive(pid),
    }
}

// ── the sessions on disk ──────────────────────────────────────────────────────────────────────

pub fn session_path(state: &Path, name: &str) -> PathBuf {
    state.join(name).join("personal.json")
}

pub fn load_session(state: &Path, name: &str) -> Session {
    std::fs::read_to_string(session_path(state, name))
        .ok()
        .and_then(|t| json::parse(t.trim()).ok())
        .map(|v| Session::from_json(&v))
        .unwrap_or_default()
}

impl Board {
    /// A copy of one session.
    pub fn session(&self, name: &str) -> Session {
        lock(&self.core)
            .personal
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Change a session, and save it when that changed it or when its last write failed. Err: it is not on disk.
    pub fn edit<T>(
        &self,
        core: &mut Core,
        name: &str,
        f: impl FnOnce(&mut Session) -> T,
    ) -> (T, Result<(), String>) {
        let x = core.personal.entry(name.to_string()).or_default();
        let mut before = x.clone();
        let r = f(x);
        before.strikes = x.strikes;
        if before == *x && !core.unsaved.contains(name) {
            return (r, Ok(()));
        }
        let text = json::to_pretty(&x.to_json());
        let saved = fsx::write_atomic(
            &session_path(&self.cfg.state, name),
            text.as_bytes(),
            0o600,
            true,
        )
        .map_err(|e| format!("cannot write personal.json: {e}"));
        match &saved {
            Ok(()) => {
                core.unsaved.remove(name);
            }
            // Each edit tries again: one line is enough.
            Err(m) => {
                if core.unsaved.insert(name.to_string()) {
                    say(&format!("{name}: {m}"));
                }
            }
        }
        (r, saved)
    }

    /// Wake the personal thread now.
    pub fn kick(&self, core: &mut Core) {
        core.kick = true;
        self.kick.notify_all();
    }

    /// End the session and its lease. The phone is put back by the personal thread. False: there was no session.
    pub fn end_session(&self, core: &mut Core, name: &str, why: Why) -> bool {
        let (did, _) = self.edit(core, name, |x| x.end(now(), why));
        if did {
            say(&format!("{name}: the session ends: {}", why.as_str()));
            self.end_lease(
                core,
                |h| h.device == name,
                |_| format!("{name}: its lease was ended"),
            );
            self.kick(core);
        }
        did
    }

    /// The one way to end a lease by hand (`pump` ends one whose time ran out or whose process died): drop it, save,
    /// wake the personal thread, then run the pass. `line` is the log line.
    pub fn end_lease(
        &self,
        core: &mut Core,
        which: impl Fn(&Lease) -> bool,
        line: impl FnOnce(&Lease) -> String,
    ) -> Option<Lease> {
        let held = core.leases.holders.iter().position(which);
        let ended = held.map(|i| core.leases.holders.remove(i));
        if let Some(l) = &ended {
            say(&line(l));
            save_leases(&self.cfg.state, &core.leases);
            self.kick(core);
        }
        self.pump(core);
        self.cv.notify_all();
        ended
    }

    /// Reap the holders that ended and the waiters that left, then grant: the Mes `pump`.
    pub fn pump(&self, core: &mut Core) {
        let t = bold_proto::time::now_ms();
        let r = core.leases.reap(t, &pid_alive);
        for l in &r.ended {
            let why = if t >= l.expires_ms {
                "TTL"
            } else {
                "holder died"
            };
            say(&format!(
                "lease of {} ({}) on {} ended: {why}",
                l.owner,
                l.mode.as_str(),
                l.device
            ));
        }
        let facts: Vec<device::Phone> = core
            .views
            .iter()
            .map(|v| {
                let mut p = device::Phone {
                    name: &v.dev.name,
                    ready: v.rung == Rung::Ready,
                    dead: v.rung.dead(),
                    personal: v.dev.personal.is_some(),
                    passcode: v.dev.passcode,
                };
                if p.personal {
                    let state = core.session(v).map_or(State::Off, |x| x.state);
                    p.ready &= state == State::Lent;
                    p.dead = !matches!(state, State::Starting | State::Lent);
                }
                p
            })
            .collect();
        let answers = core.leases.pass(t, &facts, token);
        let changed =
            !r.ended.is_empty() || answers.iter().any(|(_, a)| matches!(a, Answer::Granted(_)));
        for (ticket, a) in answers {
            if let Answer::Granted(l) = &a {
                say(&format!(
                    "lease to {} ({}) on {}, {} min",
                    l.owner,
                    l.mode.as_str(),
                    l.device,
                    (l.expires_ms - t) / 60_000
                ));
            }
            core.outcomes.insert(ticket, a);
        }
        if !r.ended.is_empty() {
            self.kick(core);
        }
        if changed {
            save_leases(&self.cfg.state, &core.leases);
            self.cv.notify_all();
        }
    }
}

/// Run the owner's hook with the notice on stdin. A thread waits for it (30 s at most), so the engine does not.
pub fn send_notice(cmd: &[String], body: &Value) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let text = format!("{}\n", json::to_string(body));
    let Some((prog, args)) = cmd.split_first() else {
        return;
    };
    let mut c = Command::new(prog);
    c.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let name = body.str_of("device").unwrap_or_default();
    match c.spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("device-notify".into())
                .spawn(move || {
                    if let Some(mut si) = child.stdin.take() {
                        let _ = si.write_all(text.as_bytes());
                    }
                    let end = std::time::Instant::now() + Duration::from_secs(30);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) | Err(_) => return,
                            Ok(None) if std::time::Instant::now() >= end => {
                                let _ = child.kill();
                                let _ = child.wait();
                                return;
                            }
                            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                        }
                    }
                });
            say(&format!("{name}: sent a notice"));
        }
        Err(e) => say(&format!("{name}: the notice hook did not start: {e}")),
    }
}

pub fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_that_was_not_saved_is_saved_by_the_next_edit() {
        let state = std::env::temp_dir().join(format!("bdb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let board = Board {
            cfg: Arc::new(Config {
                state: state.clone(),
                tools: Tools::default(),
                notify: None,
                timing: Timing::real(),
            }),
            core: Mutex::default(),
            cv: Condvar::new(),
            kick: Condvar::new(),
        };
        let record = || {
            let mut core = lock(&board.core);
            let r = board.edit(&mut core, "me", |x| x.autolock.record("1 minute"));
            r.1
        };
        // No folder: the write fails. The value is in memory, and still not on disk at the second call.
        assert!(record().is_err());
        assert!(record().is_err(), "Auto-Lock must not be changed yet");
        std::fs::create_dir_all(state.join("me")).unwrap();
        assert_eq!(record(), Ok(()));
        let saved = load_session(&state, "me").autolock.saved;
        assert_eq!(saved.as_deref(), Some("1 minute"));
        let _ = std::fs::remove_dir_all(&state);
    }
}
