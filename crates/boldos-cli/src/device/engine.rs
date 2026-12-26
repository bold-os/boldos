//! The keepalive state machine of `boldos device serve`, for each enrolled phone: a port of an older test
//! rig. Every rule below was learned on a real phone; the comments keep them.
//!
//! THE RULE: KEEP ONE RUNNER ALIVE, ALMOST NEVER START A NEW ONE. On a phone with a passcode every new XCTest runner
//! asks for the passcode ("Enter iPhone Passcode for XCTest"), by design since iOS 15 (appium#15898). A runner that
//! stays up costs nothing more (tapwright#27). So:
//!
//! - The runner runs in its own process group and outlives this daemon: the next daemon ADOPTS it (its pid, start time
//!   and argv are in `rig.json`), it never kills it. No lease stops it: a `bench` or a `capture` only stops this
//!   daemon's own health probes.
//! - A runner is replaced only when its process is gone, or WDA has not answered for 10 min and 5 probes after the
//!   forward was restarted (`Health`). The 2026-11-07 hang (a probe during the start) is avoided: a FRESH start is not
//!   probed before its own `testCaseDidStart` line. An ADOPTED runner is probed at once and never killed on a log line
//!   from before the adopt; if WDA does not answer, the wedge rule decides.
//! - A runner that dies is restarted with a backoff (5 s doubling to 5 min), after its log is read for a refusal. It
//!   is never restarted in the tick that found it gone.
//! - A refused start (the prompt timed out) is not retried in a loop: each retry raises the prompt again. The daemon
//!   tells a person once a day (`--notify`) and tries once an hour, or at `boldos device up`.
//! - The phone must not lock: a passcode lock ends the runner's approval (ejc3/aws#1113). Nothing here locks it.
//!
//! The old keepalive loop of Mes restarted a refused runner every 5 s: a refusal takes about 61 s, longer than its
//! 30 s "good run" mark, so it counted as healthy.
//!
//! The engine runs one phone step at a time (`Shared::engine`): the tick, `up`, `down`, `enroll` and `forget` never
//! interleave across a slow tool. `status` and the lease calls never take that lock: they read what the engine
//! published (`Board::core`).

use super::board::{file_size, lock, now, say, send_notice, Board, Config, View};
use super::tools::{self, Rec, Tool, Want};
use bold_proto::device::personal::State;
use bold_proto::device::{
    self, backoff_s, classify, notify_due, Device, Health, Registry, Rung, RunnerEvent, Verdict,
};
use bold_proto::json::{self, b, n, obj, opt_s, s, Value};
use bold_proto::{fsx, logcap};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    /// This daemon started it.
    Started,
    /// It was running before this daemon looked (`load`, `enroll`, `up` or a start), and no step has seen it yet.
    Found,
    /// The same, after the first look.
    Adopted,
}

/// The runner of one phone, with all that is only true while this one runs.
pub struct Runner {
    pub rec: Rec,
    origin: Origin,
    /// Where the runner's log was when this start (or adoption) began: only newer bytes are read.
    log_from: u64,
    since_ms: i64,
    pub health: Health,
    pub last_probe_ms: i64,
    pub session_id: Option<String>,
    /// What the phone said over lockdown when this runner became ready: a loss is compared with it.
    facts: Option<Facts>,
}

struct Facts {
    boot: Option<String>,
    /// The names of its SpringBoard and Jetsam crash reports.
    crashes: Option<Vec<String>>,
}

impl Runner {
    fn new(rec: Rec, origin: Origin, log_from: u64) -> Runner {
        Runner {
            rec,
            origin,
            log_from,
            since_ms: now(),
            health: Health::default(),
            last_probe_ms: 0,
            session_id: None,
            facts: None,
        }
    }

    fn adopted(&self) -> bool {
        self.origin != Origin::Started
    }
}

/// What one phone needs to be kept: the runtime of one enrolled phone.
pub struct Phone {
    pub dev: Device,
    pub rung: Rung,
    pub since_ms: i64,
    pub runner: Option<Runner>,
    pub fwd: Option<Rec>,
    pub backoff_s: u64,
    pub next_start_ms: i64,
    pub last_error: Option<String>,
    pub starts: u32,
    pub last_check_ms: i64,
    /// When each rung last sent a notice, and whether a notice is open (so `ready` closes it).
    pub notified: Vec<(String, i64)>,
    pub notify_open: bool,
    /// The runner this daemon last stopped (pid, start time). `stop` only sends SIGTERM, so for a moment it can still
    /// be alive: it is never adopted again, and no start is made beside it.
    pub stopped: Option<(i32, u64)>,
    /// A personal phone (`personal.rs`): the last session check, the last moment that it was free, and whether a lease
    /// held it since the home app was last brought to the front.
    pub last_look_ms: i64,
    pub free_ms: i64,
    pub had_lease: bool,
    /// The app that the owner opened, to go back to it.
    pub owner_app: Option<String>,
}

impl Phone {
    fn new(dev: Device) -> Phone {
        Phone {
            dev,
            rung: Rung::Waiting,
            since_ms: now(),
            runner: None,
            fwd: None,
            backoff_s: 0,
            next_start_ms: 0,
            last_error: None,
            starts: 0,
            last_check_ms: 0,
            notified: Vec::new(),
            notify_open: false,
            stopped: None,
            last_look_ms: 0,
            free_ms: now(),
            had_lease: false,
            owner_app: None,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        self.runner.as_ref()?.session_id.as_deref()
    }

    /// True once, for a runner that was found running: the step that first sees it.
    pub fn first_look(&mut self) -> bool {
        match &mut self.runner {
            Some(r) if r.origin == Origin::Found => {
                r.origin = Origin::Adopted;
                true
            }
            _ => false,
        }
    }

    /// Its runner was started or found longer than `limit_ms` ago.
    pub fn start_overdue(&self, limit_ms: i64) -> bool {
        self.runner
            .as_ref()
            .is_some_and(|r| now() - r.since_ms > limit_ms)
    }

    /// Its runner is from an older version: the whole network reaches WDA.
    fn network_open(&self) -> bool {
        self.runner
            .as_ref()
            .is_some_and(|r| Want::open_runner(&self.dev).is(&r.rec.argv))
    }

    pub fn view(&self) -> View {
        View {
            dev: self.dev.clone(),
            rung: self.rung,
            since_ms: self.since_ms,
            runner_pid: self.runner.as_ref().map(|r| r.rec.pid),
            adopted: self.runner.as_ref().is_some_and(Runner::adopted),
            network_open: self.network_open(),
            session_id: self.session_id().map(String::from),
            starts: self.starts,
            last_error: self.last_error.clone(),
            next_start_ms: matches!(self.rung, Rung::Waiting | Rung::Refused | Rung::Locked)
                .then_some(self.next_start_ms),
        }
    }
}

/// The owner's own phone never keeps a runner that is open to the network, not even for one session: end each one.
fn end_open_runners(d: &Device) {
    if d.personal.is_none() {
        return;
    }
    for r in tools::scan(&Want::open_runner(d)) {
        tools::wda_shutdown(d.wda_port);
        if r.stop(Want::open_runner(d), Duration::from_secs(2)) {
            say(&format!(
                "{}: ended the runner pid {}: it was open to the network",
                d.name, r.pid
            ));
        }
    }
}

pub struct Engine {
    pub cfg: Arc<Config>,
    pub reg: Registry,
    /// Why `devices.json` could not be read at the start. While it stands the file is not written: it may hold phones
    /// that `reg` does not have.
    unread: Option<String>,
    pub phones: Vec<Phone>,
    /// The tick's one `idevice_id -l`: its output and when it ran.
    usb: Option<(String, i64)>,
    /// Why the last `idevice_id -l` failed. Every phone that waits for USB shows it, and its own `last_error` stays.
    usb_err: Option<String>,
}

impl Engine {
    pub fn dir(&self, name: &str) -> PathBuf {
        self.cfg.state.join(name)
    }

    fn rig_path(&self, name: &str) -> PathBuf {
        self.dir(name).join("rig.json")
    }

    pub fn log_path(&self, name: &str) -> PathBuf {
        self.dir(name).join("wda.log")
    }

    pub fn idx(&self, name: &str) -> Option<usize> {
        self.phones.iter().position(|p| p.dev.name == name)
    }

    pub fn names(&self) -> Vec<String> {
        self.phones.iter().map(|p| p.dev.name.clone()).collect()
    }

    pub fn unenrolled(&self) -> Vec<String> {
        self.usb
            .as_ref()
            .map(|(t, _)| device::unenrolled(t, &self.reg))
            .unwrap_or_default()
    }

    // ── load and save ──────────────────────────────────────────────────────────────────────────

    /// Read `devices.json` and each phone's `rig.json`. A runner and a forward that are recorded and still running
    /// exactly as recorded are adopted. `refused` and `stopped` survive a daemon restart, with their retry time: a
    /// restart must not start a runner that would only raise the prompt again.
    pub fn load(cfg: Arc<Config>) -> Engine {
        let read = match std::fs::read_to_string(cfg.state.join("devices.json")) {
            Ok(t) => Registry::parse(&t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
            Err(e) => Err(e.to_string()),
        };
        let (reg, unread) = match read {
            Ok(reg) => (reg, None),
            Err(e) => {
                let m = format!("devices.json is unreadable ({e}): no phone is enrolled until it is fixed or removed and the device daemon is started again");
                say(&m);
                (Registry::default(), Some(m))
            }
        };
        let mut e = Engine {
            cfg,
            reg,
            unread,
            phones: Vec::new(),
            usb: None,
            usb_err: None,
        };
        for d in e.reg.devices.clone() {
            let mut p = Phone::new(d);
            let _ = std::fs::create_dir_all(e.dir(&p.dev.name));
            e.read_rig(&mut p);
            e.phones.push(p);
        }
        e
    }

    fn read_rig(&self, p: &mut Phone) {
        let Ok(text) = std::fs::read_to_string(self.rig_path(&p.dev.name)) else {
            return;
        };
        let Ok(v) = json::parse(text.trim()) else {
            say(&format!(
                "{}: rig.json is unreadable, starting fresh",
                p.dev.name
            ));
            return;
        };
        let kept = v
            .str_of("rung")
            .and_then(|r| Rung::parse(&r))
            .filter(|r| matches!(r, Rung::Stopped | Rung::Refused));
        if let Some(r) = kept {
            p.rung = r;
            p.next_start_ms = if r == Rung::Refused {
                v.num_of("next_start_ms").unwrap_or(0.0) as i64
            } else {
                0
            };
        }
        p.backoff_s = v.num_of("backoff_s").unwrap_or(0.0) as u64;
        p.starts = v.num_of("starts").unwrap_or(0.0) as u32;
        p.last_error = v.str_of("last_error");
        p.notify_open = v
            .get("notify_open")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for (k, t) in v
            .field("notified")
            .and_then(Value::as_obj)
            .into_iter()
            .flatten()
        {
            if let Some(t) = t.as_f64() {
                p.notified.push((k.clone(), t as i64));
            }
        }
        end_open_runners(&p.dev);
        if let Some(r) = v.field("runner").and_then(Rec::from_json) {
            if r.verified(&Want::runner(&p.dev)) {
                say(&format!(
                    "{}: adopting the runner pid {} that is still running",
                    p.dev.name, r.pid
                ));
                let from = file_size(&self.log_path(&p.dev.name));
                p.runner = Some(Runner {
                    session_id: v.str_of("session_id"),
                    ..Runner::new(r, Origin::Found, from)
                });
                p.rung = Rung::Starting;
            }
        }
        if let Some(f) = v.field("forward").and_then(Rec::from_json) {
            if f.verified(&Want::forward(&p.dev)) {
                p.fwd = Some(f);
            }
        }
    }

    pub fn save(&self, i: usize) {
        let p = &self.phones[i];
        let rec = |r: Option<&Rec>| r.map_or(Value::Null, Rec::to_json);
        let v = obj(vec![
            ("v", n(1)),
            ("rung", s(p.rung.as_str())),
            ("next_start_ms", n(p.next_start_ms as f64)),
            ("backoff_s", n(p.backoff_s as f64)),
            ("starts", n(p.starts)),
            ("session_id", p.session_id().map_or(Value::Null, s)),
            ("last_error", opt_s(&p.last_error)),
            ("runner", rec(p.runner.as_ref().map(|r| &r.rec))),
            ("forward", rec(p.fwd.as_ref())),
            ("notify_open", b(p.notify_open)),
            (
                "notified",
                Value::Obj(
                    p.notified
                        .iter()
                        .map(|(k, t)| (k.clone(), n(*t as f64)))
                        .collect(),
                ),
            ),
        ]);
        if let Err(e) = fsx::write_atomic(
            &self.rig_path(&p.dev.name),
            json::to_pretty(&v).as_bytes(),
            0o600,
            false,
        ) {
            say(&format!("{}: cannot write rig.json: {e}", p.dev.name));
        }
    }

    pub fn save_all(&self) {
        for i in 0..self.phones.len() {
            self.save(i);
        }
    }

    fn save_registry(&self) -> Result<(), String> {
        if let Some(m) = &self.unread {
            return Err(m.clone());
        }
        let t = json::to_pretty(&self.reg.to_json());
        fsx::write_atomic(
            &self.cfg.state.join("devices.json"),
            t.as_bytes(),
            0o600,
            true,
        )
        .map_err(|e| format!("cannot write devices.json: {e}"))
    }

    // ── helpers ────────────────────────────────────────────────────────────────────────────────

    pub(super) fn set_rung(&mut self, i: usize, r: Rung, err: Option<String>) {
        let p = &mut self.phones[i];
        if p.rung != r {
            let why = err.as_deref().map(|e| format!(": {e}")).unwrap_or_default();
            say(&format!(
                "{}: {} -> {}{why}",
                p.dev.name,
                p.rung.as_str(),
                r.as_str()
            ));
            p.since_ms = now();
        }
        p.rung = r;
        p.last_error = err;
    }

    /// A start that could not go on for a reason outside the phone (a tool is missing): try again in a minute.
    fn defer(&mut self, i: usize, why: &str) {
        let t = now();
        self.phones[i].next_start_ms = t + 60_000;
        self.set_rung(i, Rung::Waiting, Some(why.to_string()));
    }

    fn retry_later(&mut self, i: usize, err: &str) {
        self.back_off(i, Rung::Waiting, err);
    }

    fn back_off(&mut self, i: usize, r: Rung, err: &str) {
        let unit = self.cfg.timing.backoff_unit_ms;
        let p = &mut self.phones[i];
        p.backoff_s = backoff_s(p.backoff_s);
        p.next_start_ms = now() + p.backoff_s as i64 * unit;
        let m = format!("{err}; next start in {} s", p.backoff_s);
        self.set_rung(i, r, Some(m));
    }

    fn refused(&mut self, i: usize) {
        self.phones[i].next_start_ms = now() + self.cfg.timing.refused_retry_ms;
        self.set_rung(
            i,
            Rung::Refused,
            Some(
                "XCTest refused the start: the phone wants its passcode (or UI Automation is off)"
                    .to_string(),
            ),
        );
    }

    /// What the runner's log says after byte `from`.
    pub(super) fn tail(&self, i: usize, from: u64) -> String {
        let Ok(mut f) = std::fs::File::open(self.log_path(&self.phones[i].dev.name)) else {
            return String::new();
        };
        if f.seek(SeekFrom::Start(from)).is_err() {
            return String::new();
        }
        let mut buf = Vec::new();
        let _ = f.take(1 << 20).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// A `bench` or a `capture` lease on this phone: no probe, and the wedge clock restarts after it.
    fn quiet(&self, i: usize, board: &Board) -> bool {
        lock(&board.core)
            .leases
            .holder_of(&self.phones[i].dev.name)
            .is_some_and(|h| h.mode.quiet())
    }

    // ── what a loss was ────────────────────────────────────────────────────────────────────────

    /// Over lockdown only: no tunnel, so a runner is not disturbed.
    fn facts(&self, i: usize) -> Facts {
        let udid = self.phones[i].dev.udid.as_str();
        let out = |t: Tool, args: &[&str]| {
            let o = self.cfg.tools.run(t, args, Duration::from_secs(20)).ok()?;
            o.whole().then_some(o.stdout)
        };
        Facts {
            boot: out(Tool::Ideviceinfo, &["-u", udid, "-k", "BootSessionID"])
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            crashes: out(Tool::Pmd, &["crash", "ls", "--udid", udid]).map(|t| {
                t.lines()
                    .map(|l| l.trim().trim_start_matches('/'))
                    .filter(|l| l.starts_with("SpringBoard") || l.starts_with("JetsamEvent"))
                    .map(String::from)
                    .collect()
            }),
        }
    }

    fn note_facts(&mut self, i: usize) {
        let f = self.facts(i);
        if let Some(r) = &mut self.phones[i].runner {
            r.facts = Some(f);
        }
    }

    /// One line at each loss of a ready runner: who held the phone, whether it is locked, what crashed, and whether it
    /// rebooted. The runner is gone, or is about to be replaced, so a DVT call costs nothing.
    fn report_loss(&self, i: usize, run: &Runner, board: &Board) {
        let dev = &self.phones[i].dev;
        let lease = lock(&board.core).leases.holder_of(&dev.name).map_or_else(
            || "no lease".to_string(),
            |h| format!("lease of {} ({})", h.owner, h.mode.as_str()),
        );
        let dvt = self.cfg.tools.run(
            Tool::Pmd,
            &["developer", "dvt", "proclist", "--udid", &dev.udid],
            Duration::from_secs(40),
        );
        let locked = match dvt {
            Ok(o) if o.success() => "not locked (DVT answers)",
            Ok(o)
                if classify(&format!("{}{}", o.stdout, o.stderr)) == Some(RunnerEvent::Locked) =>
            {
                "locked (DVT refused)"
            }
            _ => "lock not known",
        };
        let (was, now) = (run.facts.as_ref(), self.facts(i));
        let boot = match (was.and_then(|f| f.boot.as_ref()), &now.boot) {
            (Some(a), Some(b)) if a == b => "no reboot",
            (Some(_), Some(_)) => "rebooted",
            _ => "reboot not known",
        };
        let crashes = match (was.and_then(|f| f.crashes.as_ref()), &now.crashes) {
            (Some(a), Some(b)) => {
                let new: Vec<&str> = b
                    .iter()
                    .filter(|x| !a.contains(x))
                    .map(String::as_str)
                    .collect();
                if new.is_empty() {
                    "no new crash files".to_string()
                } else {
                    format!("new crash files: {}", new.join(", "))
                }
            }
            _ => "crash files not known".to_string(),
        };
        say(&format!(
            "{}: lost the runner: {lease}; {locked}; {boot}; {crashes}",
            dev.name
        ));
    }

    // ── the tools ──────────────────────────────────────────────────────────────────────────────

    fn refresh_usb(&mut self) -> Result<(), String> {
        let r = self
            .cfg
            .tools
            .run(Tool::IdeviceId, &["-l"], Duration::from_secs(10));
        let r = match r {
            Ok(o) if o.whole() => {
                self.usb = Some((o.stdout, now()));
                Ok(())
            }
            Ok(o) => {
                self.usb = None;
                Err(format!(
                    "idevice_id -l failed ({}): {}",
                    o.why(),
                    o.stderr_tail()
                ))
            }
            Err(m) => {
                self.usb = None;
                Err(m)
            }
        };
        self.usb_err = r.as_ref().err().cloned();
        r
    }

    /// Is the phone on USB? The tick's one `idevice_id -l` serves every phone; `fresh` asks again. Err: it cannot be
    /// told (the tool is missing or failed), which is not the same as "unplugged".
    pub(super) fn plugged(&mut self, i: usize, fresh: bool) -> Result<bool, String> {
        let stale = self
            .usb
            .as_ref()
            .is_none_or(|(_, at)| fresh || now() - at > 5_000);
        if stale {
            self.refresh_usb()?;
        }
        let out = self.usb.as_ref().map(|(t, _)| t.as_str()).unwrap_or("");
        Ok(device::udid_listed(out, &self.phones[i].dev.udid))
    }

    /// The first rung the phone fails before a start (`first_failed`), or None.
    fn ladder(&mut self, i: usize, fresh: bool) -> Result<Option<Rung>, String> {
        let dev = self.phones[i].dev.clone();
        let plugged = self.plugged(i, fresh)?;
        let tools = &self.cfg.tools;
        let run = |t: Tool, a: &[&str], secs: u64| tools.run(t, a, Duration::from_secs(secs)).ok();
        Ok(device::first_failed(
            || plugged,
            || {
                run(
                    Tool::Ideviceinfo,
                    &["-u", &dev.udid, "-k", "ProductVersion"],
                    15,
                )
                .map_or(device::Check::Unknown, |o| {
                    device::paired(o.success(), &tools::text(&o))
                })
            },
            || {
                run(Tool::Devmodectl, &["-u", &dev.udid, "list"], 15)
                    .map_or(device::Check::Unknown, |o| {
                        device::devmode(&tools::text(&o))
                    })
            },
            || {
                run(Tool::Pmd, &["apps", "list", "--udid", &dev.udid], 60)
                    .map_or(device::Check::Unknown, |o| {
                        device::installed(&tools::text(&o), &dev.runner)
                    })
            },
        ))
    }

    pub(super) fn ensure_forward(&mut self, i: usize) {
        let dev = self.phones[i].dev.clone();
        if self.phones[i].fwd.as_ref().is_some_and(Rec::alive) {
            return;
        }
        self.phones[i].fwd = None;
        let want = Want::forward(&dev);
        if let Some(r) = tools::scan(&want).into_iter().next() {
            say(&format!("{}: adopted the forward pid {}", dev.name, r.pid));
            self.phones[i].fwd = Some(r);
            return;
        }
        let path = match self.cfg.tools.path(Tool::Iproxy) {
            Ok(p) => p,
            Err(m) => {
                self.phones[i].last_error.get_or_insert(m);
                return;
            }
        };
        let log = self.dir(&dev.name).join("iproxy.log");
        let hdr = format!(
            "\n[device {}] start forward\n",
            bold_proto::time::fmt_ts(now())
        );
        match tools::spawn_detached(&path, &dev.forward_tail(), &log, &hdr) {
            Ok(r) => {
                self.phones[i].fwd = Some(r);
            }
            Err(m) => say(&format!("{}: the forward did not start: {m}", dev.name)),
        }
    }

    pub(super) fn restart_forward(&mut self, i: usize) {
        let dev = self.phones[i].dev.clone();
        if let Some(r) = self.phones[i].fwd.take() {
            if r.stop(Want::forward(&dev), Duration::from_secs(2)) {
                // The new forward needs the port: wait for the old one to go.
                for _ in 0..60 {
                    if !r.alive() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        self.ensure_forward(i);
    }

    pub(super) fn kill_runner(&mut self, i: usize, why: &str) {
        let p = &mut self.phones[i];
        if let Some(r) = p.runner.take() {
            p.stopped = Some((r.rec.pid, r.rec.start_us));
            let grace = Duration::from_millis(self.cfg.timing.kill_grace_ms as u64);
            if r.rec.stop(Want::runner(&p.dev), grace) {
                say(&format!("{}: runner stopped ({why})", p.dev.name));
            }
        }
    }

    /// Stop WDA, the runner and the forward, and wait until they are gone: the next start must not meet them.
    pub(super) fn stop_all(&mut self, i: usize, why: &str) {
        let grace = Duration::from_millis(self.cfg.timing.kill_grace_ms as u64);
        let p = &mut self.phones[i];
        if p.runner.is_some() && p.fwd.is_some() {
            tools::wda_shutdown(p.dev.wda_port);
        }
        let fwd = p.fwd.take();
        let runner = p.runner.iter().map(|r| &r.rec);
        let recs: Vec<_> = runner.chain(&fwd).cloned().collect();
        if let Some(f) = fwd {
            f.stop(Want::forward(&p.dev), grace);
        }
        self.kill_runner(i, why);
        let end = Instant::now() + grace + Duration::from_secs(1);
        while recs.iter().any(|r| r.alive()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // ── starting and adopting ──────────────────────────────────────────────────────────────────

    fn adopt(&mut self, i: usize, rec: Rec, how: &str) {
        let off = file_size(&self.log_path(&self.phones[i].dev.name));
        let p = &mut self.phones[i];
        say(&format!(
            "{}: adopting the runner pid {} ({how})",
            p.dev.name, rec.pid
        ));
        p.runner = Some(Runner::new(rec, Origin::Found, off));
        self.set_rung(i, Rung::Starting, None);
        self.save(i);
    }

    /// The oldest live process of this uid that runs exactly the phone's runner argv.
    fn found_runner(&self, i: usize) -> Option<Rec> {
        tools::scan(&Want::runner(&self.phones[i].dev))
            .into_iter()
            .next()
    }

    /// Is `r` the runner this daemon stopped (`kill_runner`)?
    fn is_stopped(&self, i: usize, r: &Rec) -> bool {
        self.phones[i].stopped == Some((r.pid, r.start_us))
    }

    /// The one adoption from outside (`enroll`, `up`, and before a start): a process of this uid that runs exactly
    /// the runner's argv, or the forward's. Never a second runner.
    pub fn adopt_found(&mut self, i: usize) {
        let dev = self.phones[i].dev.clone();
        if self.phones[i].runner.is_none() {
            if let Some(r) = self.found_runner(i) {
                if !self.is_stopped(i, &r) {
                    self.adopt(i, r, "found running");
                }
            }
        }
        if !self.phones[i].fwd.as_ref().is_some_and(Rec::alive) {
            if let Some(r) = tools::scan(&Want::forward(&dev)).into_iter().next() {
                say(&format!("{}: adopted the forward pid {}", dev.name, r.pid));
                self.phones[i].fwd = Some(r);
            }
        }
        self.save(i);
    }

    pub(super) fn start_runner(&mut self, i: usize, why: &str, fresh: bool) {
        let dev = self.phones[i].dev.clone();
        match self.plugged(i, fresh) {
            Err(m) => return self.defer(i, &m),
            Ok(false) => {
                return self.set_rung(
                    i,
                    Rung::Unplugged,
                    Some("the phone is not on USB".to_string()),
                )
            }
            Ok(true) => {}
        }
        end_open_runners(&dev);
        // A runner that is already alive is adopted: no second one. The one this daemon stopped is still exiting:
        // look again when its grace is over, and start none beside it.
        if let Some(r) = self.found_runner(i) {
            if self.is_stopped(i, &r) {
                let grace = self.cfg.timing.kill_grace_ms;
                self.phones[i].next_start_ms = now() + grace;
                return self.set_rung(
                    i,
                    Rung::Waiting,
                    Some("the stopped runner is still exiting".to_string()),
                );
            }
            return self.adopt(i, r, "found alive at a start");
        }
        match self.ladder(i, false) {
            Err(m) => return self.defer(i, &m),
            Ok(Some(Rung::NoRunner)) if dev.ipa.is_some() => {
                if let Err(m) = self.install(i) {
                    return self.defer(i, &m);
                }
            }
            Ok(Some(r)) => {
                self.phones[i].last_check_ms = now();
                return self.set_rung(i, r, None);
            }
            Ok(None) => {}
        }
        let pmd = match self.cfg.tools.path(Tool::Pmd) {
            Ok(p) => p,
            Err(m) => return self.defer(i, &m),
        };
        // The developer disk image, before each start.
        let mount = self.cfg.tools.run(
            Tool::Pmd,
            &["mounter", "auto-mount", "--udid", &dev.udid],
            Duration::from_secs(120),
        );
        if let Ok(o) = &mount {
            if !o.success() {
                say(&format!(
                    "{}: the disk image mount said {}: {}",
                    dev.name,
                    o.why(),
                    o.stderr_tail()
                ));
            }
        }
        let log = self.log_path(&dev.name);
        let off = file_size(&log);
        let hdr = format!(
            "\n[device {}] start runner ({why})\n",
            bold_proto::time::fmt_ts(now())
        );
        // Its own process group: the runner outlives this daemon, and the next daemon adopts it.
        let args = dev.runner_tail();
        match tools::spawn_detached(&pmd, &args, &log, &hdr) {
            Ok(rec) => {
                let p = &mut self.phones[i];
                say(&format!(
                    "{}: runner started pid {} ({why}); start #{}",
                    dev.name,
                    rec.pid,
                    p.starts + 1
                ));
                p.runner = Some(Runner::new(rec, Origin::Started, off));
                p.starts += 1;
                self.set_rung(i, Rung::Starting, None);
                self.save(i);
            }
            Err(m) => self.retry_later(i, &m),
        }
    }

    fn install(&mut self, i: usize) -> Result<(), String> {
        let dev = self.phones[i].dev.clone();
        let Some(ipa) = dev.ipa.as_deref() else {
            return Err("no ipa".to_string());
        };
        say(&format!("{}: installing the runner from {ipa}", dev.name));
        let o = self.cfg.tools.run(
            Tool::Pmd,
            &["apps", "install", "--udid", &dev.udid, ipa],
            Duration::from_secs(300),
        )?;
        if o.success() {
            Ok(())
        } else {
            Err(format!(
                "the runner install failed ({}): {}",
                o.why(),
                o.stderr_tail()
            ))
        }
    }

    // ── sessions ───────────────────────────────────────────────────────────────────────────────

    /// The WDA session of the daemon, live (checked first), or None. Only a ready phone has one: WDA is never asked
    /// before it said it started.
    pub fn ensure_session(&mut self, name: &str) -> Option<String> {
        let i = self.idx(name)?;
        let p = &mut self.phones[i];
        if p.rung != Rung::Ready {
            return None;
        }
        let run = p.runner.as_mut()?;
        let id = tools::wda_session(p.dev.wda_port, run.session_id.as_deref());
        if id.is_none() {
            p.last_error = Some("WDA gave no session".to_string());
        }
        run.session_id.clone_from(&id);
        id
    }

    pub(super) fn become_ready(&mut self, i: usize) {
        self.set_rung(i, Rung::Ready, None);
        let p = &mut self.phones[i];
        p.backoff_s = 0;
        if let Some(r) = &mut p.runner {
            r.health = Health::default();
            r.last_probe_ms = now();
        }
        let name = p.dev.name.clone();
        self.ensure_session(&name);
        self.note_facts(i);
    }

    /// A phone that is not lent is untouched: is its UDID on USB, and nothing else. A runner or a forward that a
    /// crash left behind is stopped, because WDA could drive the phone while its owner uses it.
    pub fn personal_idle(&mut self, i: usize, board: &Board) {
        if board.session(&self.phones[i].dev.name).state.active() {
            return;
        }
        self.stop_all(i, "the phone is not lent");
        let rung = match self.plugged(i, false) {
            Ok(true) => Rung::Stopped,
            Ok(false) => Rung::Unplugged,
            Err(_) => return,
        };
        let err = self.phones[i].last_error.clone();
        self.set_rung(i, rung, err);
    }

    // ── one step of one phone ──────────────────────────────────────────────────────────────────

    /// One tick of one phone (`force`: at `up`, probe and start now).
    pub fn step(&mut self, i: usize, force: bool, board: &Board) {
        if self.phones[i].dev.personal.is_some() {
            // Its session has its own thread (`personal.rs`). With no session it is untouched.
            return self.personal_idle(i, board);
        }
        let t = self.cfg.timing;
        self.ensure_forward(i);
        if self.phones[i].first_look() {
            // ADOPT. Never read the log from before the adopt (2026-12-12: a 4 KB look-back found the morning's
            // refusal and killed a healthy runner). WDA answers -> ready. It does not -> ready with one failure
            // counted, so the wedge rule (forward restart, 10 min, 5 probes) decides, not a log line.
            let leased = lock(&board.core)
                .leases
                .holder_of(&self.phones[i].dev.name)
                .is_some();
            if tools::wda_ready(self.phones[i].dev.wda_port) {
                if leased {
                    // The live session may be the job's own: it is never replaced. The next grant makes one.
                    self.set_rung(i, Rung::Ready, None);
                    self.phones[i].backoff_s = 0;
                    self.note_facts(i);
                } else {
                    self.become_ready(i);
                }
            } else {
                self.set_rung(
                    i,
                    Rung::Ready,
                    Some("adopted; WDA not answering yet".to_string()),
                );
                if let Some(r) = &mut self.phones[i].runner {
                    r.health = Health::adopted_silent(now());
                    r.last_probe_ms = now();
                }
                self.note_facts(i);
            }
            return;
        }
        if let Some(run) = self.phones[i].runner.take_if(|r| !r.rec.alive()) {
            // Gone. Read its log for a refusal BEFORE anything restarts it; never restart in this tick.
            say(&format!("{}: the runner is gone", self.phones[i].dev.name));
            if self.phones[i].rung == Rung::Ready {
                self.report_loss(i, &run, board);
            }
            if matches!(self.phones[i].rung, Rung::Starting | Rung::Ready) {
                let ev = if run.adopted() {
                    None
                } else {
                    classify(&self.tail(i, run.log_from))
                };
                if ev == Some(RunnerEvent::Refused) {
                    self.refused(i);
                } else if ev == Some(RunnerEvent::Unplugged) || self.plugged(i, true) == Ok(false) {
                    self.set_rung(
                        i,
                        Rung::Unplugged,
                        Some("the phone is not on USB".to_string()),
                    );
                } else {
                    let why = ev.map_or(String::new(), |e| format!(" ({e:?})"));
                    let r = if ev == Some(RunnerEvent::Locked) {
                        Rung::Locked
                    } else {
                        Rung::Waiting
                    };
                    self.back_off(i, r, &format!("the runner exited{why}"));
                }
            }
            return;
        }
        if self.replace_open_runner(i, board) {
            return;
        }
        let rung = self.phones[i].rung;
        match rung {
            Rung::Stopped => {} // `down --force`; only `up` leaves it
            Rung::Starting => {
                let Some(from) = self.phones[i].runner.as_ref().map(|r| r.log_from) else {
                    return;
                };
                let ev = classify(&self.tail(i, from));
                let port = self.phones[i].dev.wda_port;
                if ev == Some(RunnerEvent::Refused) {
                    // The prompt timed out. A runner whose WDA answers is never killed, whatever the log says.
                    if tools::wda_ready(port) {
                        self.become_ready(i);
                    } else {
                        self.kill_runner(i, "the start was refused");
                        self.refused(i);
                    }
                } else if ev == Some(RunnerEvent::Started) {
                    // Only now may HTTP reach it (the 2026-11-07 hang); /status answers a few seconds later.
                    if tools::wda_ready(port) {
                        self.become_ready(i);
                    } else if self.phones[i].start_overdue(t.start_wait_ms) {
                        // It runs, so it is not killed here: the wedge rule decides, as for an adopted runner.
                        let m = "started; WDA not answering yet".to_string();
                        self.set_rung(i, Rung::Ready, Some(m));
                        if let Some(r) = &mut self.phones[i].runner {
                            r.health = Health::adopted_silent(now());
                            r.last_probe_ms = now();
                        }
                        self.note_facts(i);
                    }
                } else if self.phones[i].start_overdue(t.start_wait_ms) {
                    self.kill_runner(i, "no start line in 3 min");
                    self.retry_later(i, "the start hung");
                }
            }
            Rung::Ready => {
                let quiet = self.quiet(i, board);
                let p = &mut self.phones[i];
                let Some(run) = &mut p.runner else {
                    return;
                };
                if quiet {
                    // A bench or a capture: no probe, and the wedge clock restarts after it.
                    run.health.fails = 0;
                    return;
                }
                if !force && now() - run.last_probe_ms < t.probe_every_ms {
                    return;
                }
                run.last_probe_ms = now();
                let ok = tools::wda_ready(p.dev.wda_port);
                match run.health.probe(ok, now()) {
                    Verdict::Answers => {
                        p.last_error = None;
                    }
                    Verdict::Miss => {}
                    Verdict::RestartForward => {
                        say(&format!(
                            "{}: WDA did not answer twice: restarted the forward",
                            p.dev.name
                        ));
                        self.restart_forward(i);
                    }
                    Verdict::Replace => {
                        // The only replacement of a live runner: WDA silent for 10 min and 5 probes after a fresh forward.
                        if let Some(run) = self.phones[i].runner.take() {
                            self.report_loss(i, &run, board);
                            self.phones[i].runner = Some(run);
                        }
                        self.kill_runner(i, "WDA silent for 10 min");
                        self.retry_later(i, "WDA was wedged");
                    }
                }
            }
            Rung::Unplugged => {
                if force || now() - self.phones[i].last_check_ms >= t.tick_ms as i64 {
                    self.phones[i].last_check_ms = now();
                    if self.plugged(i, true) == Ok(true) {
                        self.phones[i].next_start_ms = now() + t.settle_ms;
                        self.set_rung(i, Rung::Waiting, None);
                    }
                }
            }
            Rung::Unpaired | Rung::DevmodeOff | Rung::NoRunner => {
                // A person may have fixed it: look again, but not every tick (an unpaired phone shows its Trust
                // prompt at every look).
                if now() - self.phones[i].last_check_ms >= t.recheck_ms {
                    self.phones[i].last_check_ms = now();
                    // With an ipa a missing runner is no stop: the start installs it.
                    let ipa = self.phones[i].dev.ipa.is_some();
                    let found = self.ladder(i, true);
                    match found.map(|r| r.filter(|r| !(ipa && *r == Rung::NoRunner))) {
                        Ok(None) => {
                            self.phones[i].next_start_ms = now();
                            self.set_rung(i, Rung::Waiting, None);
                        }
                        Ok(Some(r)) if r != rung => self.set_rung(i, r, None),
                        Ok(Some(_)) => {}
                        Err(_) => {} // `usb_err` has it
                    }
                }
            }
            Rung::Refused | Rung::Locked | Rung::Waiting => {
                if force || now() >= self.phones[i].next_start_ms {
                    let why = match (force, rung) {
                        (true, _) => "boldos device up",
                        (false, Rung::Refused) => "hourly retry after a refusal",
                        _ => "no runner",
                    };
                    self.start_runner(i, why, force);
                }
            }
        }
    }

    /// A free test phone with no passcode gets a new runner in place of one that is open to the network: that costs
    /// nobody anything. One with a passcode keeps it until its next start, and the status says so.
    fn replace_open_runner(&mut self, i: usize, board: &Board) -> bool {
        let p = &self.phones[i];
        if p.dev.passcode || p.rung != Rung::Ready || !p.network_open() {
            return false;
        }
        let (name, port) = (p.dev.name.clone(), p.dev.wda_port);
        {
            // Under the lease lock: from here no job gets this phone until the new runner is ready.
            let mut core = lock(&board.core);
            if core.leases.holder_of(&name).is_some() {
                return false;
            }
            if let Some(v) = core.views.iter_mut().find(|v| v.dev.name == name) {
                v.rung = Rung::Waiting;
            }
        }
        tools::wda_shutdown(port);
        self.kill_runner(i, "it was open to the network; a new one starts");
        self.phones[i].next_start_ms = now() + self.cfg.timing.kill_grace_ms;
        self.set_rung(i, Rung::Waiting, None);
        self.save(i);
        true
    }

    // ── the owner's commands ───────────────────────────────────────────────────────────────────

    /// `up`: leave a rung that waits for a person (`stopped`, `refused`, and the ladder's) and start now.
    pub fn up(&mut self, name: &str, board: &Board) -> Option<()> {
        let i = self.idx(name)?;
        if self.phones[i].rung.dead() {
            self.set_rung(i, Rung::Waiting, None);
        }
        self.phones[i].next_start_ms = 0;
        self.refresh_usb().ok();
        self.adopt_found(i);
        self.step(i, true, board);
        self.save(i);
        Some(())
    }

    /// `down --force`: stop the runner. The next start costs a passcode on such a phone.
    pub fn down(&mut self, name: &str) -> Option<()> {
        let i = self.idx(name)?;
        self.kill_runner(i, "boldos device down --force");
        self.set_rung(i, Rung::Stopped, Some("stopped by hand".to_string()));
        self.save(i);
        Some(())
    }

    pub fn enroll(&mut self, d: Device) -> Result<(Option<i32>, Option<i32>), String> {
        self.reg.check_new(&d)?;
        std::fs::create_dir_all(self.dir(&d.name))
            .map_err(|e| format!("cannot make the folder of {}: {e}", d.name))?;
        self.reg.devices.push(d.clone());
        if let Err(m) = self.save_registry() {
            self.reg.devices.pop();
            return Err(m);
        }
        end_open_runners(&d);
        self.phones.push(Phone::new(d));
        let i = self.phones.len() - 1;
        if self.phones[i].dev.personal.is_none() {
            self.adopt_found(i);
        }
        let p = &self.phones[i];
        Ok((
            p.runner.as_ref().map(|r| r.rec.pid),
            p.fwd.as_ref().map(|r| r.pid),
        ))
    }

    /// `forget`: stop the runner and the forward (only what this daemon recorded and still verifies), and drop the
    /// record. The caller ends the lease.
    pub fn forget(&mut self, name: &str) -> Result<(), String> {
        let none = || format!("no phone named {name}");
        let i = self
            .idx(name)
            .ok_or_else(|| self.unread.clone().unwrap_or_else(none))?;
        let mut reg = self.reg.clone();
        reg.remove(name);
        let before = std::mem::replace(&mut self.reg, reg);
        if let Err(m) = self.save_registry() {
            self.reg = before;
            return Err(m);
        }
        let mut p = self.phones.remove(i);
        let grace = Duration::from_millis(self.cfg.timing.kill_grace_ms as u64);
        if let Some(r) = p.runner.take() {
            r.rec.stop(Want::runner(&p.dev), grace);
        }
        if let Some(r) = p.fwd.take() {
            r.stop(Want::forward(&p.dev), grace);
        }
        let _ = std::fs::remove_file(self.rig_path(name));
        let _ = std::fs::remove_file(super::board::session_path(&self.cfg.state, name));
        say(&format!("{name}: forgotten"));
        Ok(())
    }

    // ── publish ────────────────────────────────────────────────────────────────────────────────

    /// Hand what the lease side needs to `Board::core`, then let it grant (a phone may have become ready) and wake
    /// the waiters.
    pub fn publish(&mut self, board: &Board) {
        self.notices();
        let mut views: Vec<View> = self.phones.iter().map(Phone::view).collect();
        if let Some(m) = &self.usb_err {
            for v in &mut views {
                if !matches!(v.rung, Rung::Ready | Rung::Starting | Rung::Stopped) {
                    v.last_error = Some(m.clone());
                }
            }
        }
        let unenrolled = self.unenrolled();
        let mut core = lock(&board.core);
        core.views = views;
        core.unenrolled = unenrolled;
        board.pump(&mut core);
        drop(core);
        board.cv.notify_all();
    }

    /// Tell a person (`--notify CMD`): when a phone has held a rung with a plain `human` line for a little while, and
    /// again when it is ready. At most once a day for the same phone and rung. BoldOS knows no task tracker: the
    /// owner's hook files the card.
    fn notices(&mut self) {
        let Some(cmd) = self.cfg.notify.clone() else {
            return;
        };
        let t = now();
        let debounce = self.cfg.timing.notify_debounce_ms;
        let mut due: Vec<(usize, Value)> = Vec::new();
        for (i, p) in self.phones.iter().enumerate() {
            if p.dev.personal.is_some() {
                continue; // its notices are its session's
            }
            let human = p.rung.human(&p.dev.name, p.dev.passcode);
            let last = p
                .notified
                .iter()
                .find(|(r, _)| r == p.rung.as_str())
                .map(|(_, at)| *at);
            let body = |h: Option<&String>| {
                obj(vec![
                    ("device", s(&p.dev.name)),
                    ("rung", s(p.rung.as_str())),
                    ("human", h.map_or(Value::Null, |h| s(h))),
                    ("at", s(&bold_proto::time::fmt_ts(t))),
                ])
            };
            if p.rung == Rung::Ready {
                if p.notify_open {
                    due.push((i, body(None)));
                }
            } else if let Some(h) = &human {
                if t - p.since_ms >= debounce && notify_due(last, t) {
                    due.push((i, body(Some(h))));
                }
            }
        }
        for (i, body) in due {
            let p = &mut self.phones[i];
            if p.rung == Rung::Ready {
                p.notify_open = false;
            } else {
                p.notify_open = true;
                let r = p.rung.as_str().to_string();
                p.notified.retain(|(k, _)| *k != r);
                p.notified.push((r, t));
            }
            send_notice(&cmd, &body);
            self.save(i);
        }
    }

    /// The logs of the runner and the forward have the size cap of the daemons' own logs. Not during a start, and not
    /// for a runner that is gone: that log is still to be read from an offset.
    pub fn cap_logs(&mut self, i: usize, board: &Board) {
        let p = &self.phones[i];
        if p.rung == Rung::Starting
            || p.runner.as_ref().is_some_and(|r| !r.rec.alive())
            || board.session(&p.dev.name).state == State::Starting
        {
            return;
        }
        let wda = self.log_path(&p.dev.name);
        let logs = [wda.clone(), wda.with_file_name("iproxy.log")];
        logcap::cap_all(&logs, logcap::CAP_BYTES, &mut |m| say(&m));
        if let Some(r) = &mut self.phones[i].runner {
            if file_size(&wda) < r.log_from {
                r.log_from = 0;
            }
        }
    }

    // ── the tick ───────────────────────────────────────────────────────────────────────────────

    pub fn tick_start(&mut self) {
        self.refresh_usb().ok();
    }
}
