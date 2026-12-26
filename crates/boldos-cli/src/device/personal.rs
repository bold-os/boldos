//! A personal phone in `boldos device serve` (`docs/parts/devices.md`, "A personal phone"): `lend`, `reclaim`, the session
//! checks, the lazy Auto-Lock change and the way back. The rules are pure (`bold_proto::device::personal`); this file
//! does what they say.
//!
//! The session is in `Board::core`, so `lend`, `reclaim` and `status` never wait for a phone step. The work is done by
//! its own thread (`run`), which a change wakes at once: the owner holds the phone, so nothing waits for the 15 s tick.
//! It takes the engine lock for each step, as the tick does, and every step has a time limit.

use super::autolock::{self, Ui};
use super::board::{file_size, lock, now, say, send_notice, Board, Core};
use super::engine::Engine;
use super::tools::{self, http, Tool};
use bold_proto::device::personal::{Act, Look, Session, State, Why, SPRINGBOARD};
use bold_proto::device::{classify, Health, Mode, Rung, RunnerEvent, Verdict};
use bold_proto::exec;
use bold_proto::json::{obj, s, Value};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// All the work in the Settings app for one change.
const SETTINGS_LIMIT: Duration = Duration::from_secs(60);
const READ_LIMIT: Duration = Duration::from_secs(5);

/// The personal thread. It sleeps until a session needs it: every check while a phone is lent, faster while one
/// starts, and at once after a `lend`, a `reclaim` or the end of a lease.
pub fn run(engine: &Mutex<Engine>, board: &Board) {
    loop {
        let due: Vec<String> = {
            let mut core = lock(&board.core);
            let is = |c: &Core, f: &dyn Fn(State) -> bool| c.personal.values().any(|x| f(x.state));
            let check = board.cfg.timing.check_ms;
            let wait = if is(&core, &|x| x == State::Starting) {
                check / 5
            } else if is(&core, &State::active) {
                check
            } else {
                60_000
            };
            if !core.kick {
                core = board
                    .kick
                    .wait_timeout(core, Duration::from_millis(wait.max(1) as u64))
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            core.kick = false;
            core.personal
                .iter()
                .filter(|(_, x)| x.state.active())
                .map(|(k, _)| k.clone())
                .collect()
        };
        for name in due {
            let mut e = lock(engine);
            if let Some(i) = e.idx(&name) {
                e.personal_step(i, board);
                e.save(i);
                e.publish(board);
            }
        }
    }
}

// ── the phone ──────────────────────────────────────────────────────────────────────────────────

impl Engine {
    fn session(&self, i: usize, board: &Board) -> Session {
        board.session(&self.phones[i].dev.name)
    }

    fn edit<T>(&self, i: usize, board: &Board, f: impl FnOnce(&mut Session) -> T) -> T {
        board
            .edit(&mut lock(&board.core), &self.phones[i].dev.name, f)
            .0
    }

    fn end(&mut self, i: usize, board: &Board, why: Why, detail: Option<String>) {
        self.phones[i].last_error = detail;
        let name = self.phones[i].dev.name.clone();
        board.end_session(&mut lock(&board.core), &name, why);
    }

    fn home(&self, i: usize) -> String {
        let p = self.phones[i].dev.personal.as_ref();
        p.map(|p| p.home.clone()).unwrap_or_default()
    }

    /// One step of a phone with a session: start it, look at it, or put it back.
    pub fn personal_step(&mut self, i: usize, board: &Board) {
        self.personal_adopted(i, board);
        if self.session(i, board).time_up(now()) {
            self.end(i, board, Why::TimeUp, None);
        }
        match self.session(i, board).state {
            State::Starting => self.personal_start(i, board),
            State::Lent => self.personal_look(i, board),
            _ => {}
        }
        if self.session(i, board).state == State::Ending {
            self.personal_end(i, board);
        }
    }

    /// A runner that this daemon found alive: the session goes on where the last daemon left it.
    fn personal_adopted(&mut self, i: usize, board: &Board) {
        if !self.phones[i].first_look() {
            return;
        }
        let x = self.session(i, board);
        if x.state == State::Starting {
            return;
        }
        self.set_rung(i, Rung::Ready, None);
        let p = &mut self.phones[i];
        if let Some(r) = &mut p.runner {
            r.health = Health::adopted_silent(now());
            r.last_probe_ms = now();
        }
        // A lease may have ended while no daemon ran.
        p.had_lease = true;
    }

    /// The one runner start of this session, then the wait for it. Each new runner costs the owner a passcode, so
    /// whatever goes wrong here ends the session.
    fn personal_start(&mut self, i: usize, board: &Board) {
        let name = self.phones[i].dev.name.clone();
        let x = self.session(i, board);
        if !x.started {
            let off = file_size(&self.log_path(&name));
            self.edit(i, board, |x| {
                x.started = true;
                x.log_offset = Some(off);
            });
            self.start_runner(i, "boldos device lend", true);
            match self.phones[i].rung {
                Rung::Starting => {}
                Rung::Unplugged => return self.end(i, board, Why::Unplugged, None),
                r => {
                    let p = &self.phones[i];
                    let m = r.human(&name, true).or_else(|| p.last_error.clone());
                    return self.end(i, board, Why::Failed, m);
                }
            }
            if self.phones[i].first_look() {
                // It was alive already, so its log says nothing about its start.
                self.edit(i, board, |x| x.log_offset = None);
            }
            self.ensure_forward(i);
            return;
        }
        if self.phones[i].runner.is_none() {
            // The last daemon stopped between the start and its record.
            self.adopt_found(i);
            self.personal_adopted(i, board);
        }
        self.ensure_forward(i);
        let port = self.phones[i].dev.wda_port;
        let ev = x.log_offset.and_then(|from| classify(&self.tail(i, from)));
        let alive = self.phones[i]
            .runner
            .as_ref()
            .is_some_and(|r| r.rec.alive());
        let gone = ev == Some(RunnerEvent::Unplugged) || self.plugged(i, false) == Ok(false);
        // Before `testCaseDidStart` no HTTP reaches it (the 2026-11-07 hang).
        let may_ask = x.log_offset.is_none()
            || matches!(ev, Some(RunnerEvent::Started | RunnerEvent::Refused));
        if alive && may_ask && tools::wda_ready(port) {
            return self.personal_ready(i, board);
        }
        if ev == Some(RunnerEvent::Refused) {
            let m = "XCTest refused the start: the passcode was not typed in time (or UI Automation is off)";
            self.end(i, board, Why::Refused, Some(m.to_string()));
        } else if gone {
            self.end(i, board, Why::Unplugged, None);
        } else if !alive {
            let m = "the runner exited during its start".to_string();
            self.end(i, board, Why::RunnerDied, Some(m));
        } else if self.phones[i].start_overdue(self.cfg.timing.start_wait_ms) {
            let m = "the start hung".to_string();
            self.end(i, board, Why::Failed, Some(m));
        }
    }

    /// WDA answers: undo what an earlier session left, show the home app, and lend the phone.
    fn personal_ready(&mut self, i: usize, board: &Board) {
        self.become_ready(i);
        if self.phones[i].session_id().is_none() {
            // Asked again at the next step, until the start limit.
            if self.phones[i].start_overdue(self.cfg.timing.start_wait_ms) {
                self.end(
                    i,
                    board,
                    Why::Failed,
                    Some("WDA gave no session".to_string()),
                );
            }
            return;
        }
        self.put_back(i, board);
        let home = self.home(i);
        self.front(i, &home);
        let p = &mut self.phones[i];
        p.had_lease = false;
        p.free_ms = now();
        p.last_look_ms = now();
        if self.edit(i, board, |x| x.ready(now())) {
            say(&format!("{}: lent", self.phones[i].dev.name));
        }
    }

    fn ui<'a>(&self, i: usize, sid: &'a str, name: &'a str, stop: &'a dyn Fn() -> bool) -> Ui<'a> {
        Ui {
            name,
            port: self.phones[i].dev.wda_port,
            session: sid,
            end: Instant::now() + SETTINGS_LIMIT,
            pause: Duration::from_millis(self.cfg.timing.ui_ms as u64),
            stop,
        }
    }

    /// Bring an app to the front through WDA.
    fn front(&mut self, i: usize, app: &str) -> bool {
        let name = self.phones[i].dev.name.clone();
        let r = match self.ensure_session(&name) {
            Some(sid) => self.ui(i, &sid, &name, &|| false).app("activate", app),
            None => Err("WDA gave no session".to_string()),
        };
        if let Err(m) = &r {
            say(&format!("{name}: the app did not come to the front: {m}"));
        }
        r.is_ok()
    }

    /// Put the owner's Auto-Lock value back, when one is saved. True: nothing is left to put back. A value that is not
    /// Never any more is the owner's own newer choice, so it stays.
    fn put_back(&mut self, i: usize, board: &Board) -> bool {
        let Some(v) = self.session(i, board).autolock.saved else {
            return true;
        };
        let name = self.phones[i].dev.name.clone();
        let mut newer = false;
        let mut r = match self.ensure_session(&name) {
            Some(sid) => autolock::set(&self.ui(i, &sid, &name, &|| false), &v, &mut |was| {
                newer = was != autolock::NEVER;
                if newer {
                    return Err(format!("the owner chose {was}"));
                }
                Ok(())
            }),
            None => Err("WDA gave no session".to_string()),
        };
        if newer {
            r = Ok(());
        }
        self.phones[i].free_ms = now();
        match r {
            Ok(()) => {
                self.edit(i, board, |x| x.autolock.restored());
                true
            }
            Err(m) => {
                self.phones[i].last_error = Some(format!("Auto-Lock was not put back: {m}"));
                let news = self.edit(i, board, |x| x.autolock.failed());
                // At the end of a session its own notice says it.
                if news && self.session(i, board).state == State::Lent {
                    self.personal_notice(i, board);
                }
                false
            }
        }
    }

    /// The session checks. A reading that fails ends nothing; a runner that is gone does.
    fn personal_look(&mut self, i: usize, board: &Board) {
        let t = self.cfg.timing;
        let (name, port) = {
            let d = &self.phones[i].dev;
            (d.name.clone(), d.wda_port)
        };
        let holder = lock(&board.core)
            .leases
            .holder_of(&name)
            .map(|h| (h.token.clone(), h.mode));
        let freed = holder.is_none() && self.phones[i].had_lease;
        // A wake-up between two checks is not a check: two in a row must be two moments.
        if !freed && now() - self.phones[i].last_look_ms < t.check_ms * 3 / 4 {
            return;
        }
        self.phones[i].last_look_ms = now();
        self.phones[i].had_lease |= holder.is_some();
        if self.plugged(i, true) == Ok(false) {
            return self.end(i, board, Why::Unplugged, None);
        }
        if holder.as_ref().is_some_and(|(_, m)| *m == Mode::Bench) {
            if let Some(r) = &mut self.phones[i].runner {
                r.health = Health::default();
            }
            return;
        }
        if !self.phones[i]
            .runner
            .as_ref()
            .is_some_and(|r| r.rec.alive())
        {
            return self.end(i, board, Why::RunnerDied, Some("the runner exited".into()));
        }
        self.ensure_forward(i);
        let (ready, sid) = tools::wda_status(port);
        let Some(run) = &mut self.phones[i].runner else {
            return;
        };
        if ready {
            run.health.probe(true, now());
            run.last_probe_ms = now();
        } else {
            if now() - run.last_probe_ms >= t.probe_every_ms {
                run.last_probe_ms = now();
                match run.health.probe(false, now()) {
                    Verdict::RestartForward => {
                        say(&format!(
                            "{name}: WDA did not answer twice: restarted the forward"
                        ));
                        self.restart_forward(i);
                    }
                    Verdict::Replace => {
                        let m = "WDA was silent for 10 min".to_string();
                        self.end(i, board, Why::RunnerDied, Some(m));
                    }
                    Verdict::Answers | Verdict::Miss => {}
                }
            }
            return;
        }
        if freed {
            self.phones[i].had_lease = false;
            self.phones[i].free_ms = now();
            self.edit(i, board, |x| x.strikes = 0);
            let home = self.home(i);
            self.front(i, &home);
            return;
        }
        // During a lease the live session may be the job's own: it is used, never replaced.
        let sid = sid.or_else(|| match holder {
            Some(_) => self.phones[i].session_id().map(String::from),
            None => self.ensure_session(&name),
        });
        let read = |path: &str| {
            http(port, "GET", path, None, READ_LIMIT)
                .ok()
                .and_then(|(_, v)| v.field("value").cloned())
        };
        let look = Look {
            on_power: sid
                .and_then(|id| read(&format!("/session/{id}/wda/batteryInfo")))
                .and_then(|v| v.num_of("state"))
                // UIDeviceBatteryState: 0 unknown, 1 unplugged, 2 charging, 3 full.
                .and_then(|x| match x as i64 {
                    1 => Some(false),
                    2 | 3 => Some(true),
                    _ => None,
                }),
            locked: read("/wda/locked").and_then(|v| v.as_bool()),
            front: read("/wda/activeAppInfo").and_then(|v| v.str_of("bundleId")),
        };
        let dev = self.phones[i].dev.clone();
        let Some(p) = &dev.personal else { return };
        match self.edit(i, board, |x| {
            x.look(&look, holder.is_some(), p, &dev.runner)
        }) {
            Act::End(why) => {
                if why == Why::OwnerUsing {
                    self.phones[i].owner_app = look.front;
                }
                self.end(i, board, why, None);
            }
            Act::EndLease(app) => {
                say(&format!("{name}: {app} is outside the fence"));
                let token = holder.as_ref().map(|(t, _)| t.as_str());
                board.end_lease(
                    &mut lock(&board.core),
                    |h| Some(h.token.as_str()) == token,
                    |_| format!("{name}: its lease was ended"),
                );
                self.phones[i].had_lease = false;
                self.phones[i].free_ms = now();
                self.front(i, &p.home);
            }
            Act::Nothing => {
                let ours = look.front.is_some_and(|f| f == p.home || f == SPRINGBOARD);
                let free = holder.is_none().then(|| now() - self.phones[i].free_ms);
                let due = self.session(i, board).autolock.restore_due(free, t.idle_ms);
                if ours && due {
                    self.put_back(i, board);
                    self.front(i, &p.home);
                }
            }
        }
    }

    /// Prepare a phone for the lease that was just granted: the home app in front, and Auto-Lock on Never. Returns the
    /// WDA session. Err: the reason why the lease cannot be served.
    pub fn personal_grant(
        &mut self,
        name: &str,
        token: &str,
        board: &Board,
    ) -> Result<String, String> {
        let i = self.idx(name).ok_or("the phone was forgotten")?;
        if self.session(i, board).state != State::Lent {
            return Err("the phone is not lent any more".to_string());
        }
        if !lock(&board.core)
            .leases
            .holder_of(name)
            .is_some_and(|h| h.token == token)
        {
            return Err("the lease ended".to_string());
        }
        self.phones[i].had_lease = true;
        let sid = self.ensure_session(name).ok_or("WDA gave no session")?;
        let home = self.home(i);
        if !self.session(i, board).autolock.never {
            let stop = || {
                let core = lock(&board.core);
                core.personal.get(name).map(|x| x.state) != Some(State::Lent)
            };
            let r = autolock::set(
                &self.ui(i, &sid, name, &stop),
                autolock::NEVER,
                &mut |was| {
                    let mut core = lock(&board.core);
                    board.edit(&mut core, name, |x| x.autolock.record(was)).1
                },
            );
            if let Err(m) = r {
                self.front(i, &home);
                return Err(format!("Auto-Lock could not be set to Never: {m}"));
            }
            self.edit(i, board, |x| x.autolock.set());
        }
        self.front(i, &home);
        self.edit(i, board, |x| x.strikes = 0);
        self.phones[i].last_look_ms = now();
        Ok(sid)
    }

    /// Give the phone back: Auto-Lock, the app in front, then the runner and the forward are gone.
    fn personal_end(&mut self, i: usize, board: &Board) {
        let x = self.session(i, board);
        let p = &self.phones[i];
        let (dev, home, had_lease) = (p.dev.clone(), self.home(i), p.had_lease);
        // A locked phone opens no app: the value waits for the next session.
        let live = x.why != Some(Why::Locked)
            && p.rung == Rung::Ready
            && p.runner.as_ref().is_some_and(|r| r.rec.alive());
        let plugged = self.plugged(i, true) != Ok(false);
        let owner_app = self.phones[i].owner_app.take();
        let mut fronted = false;
        if plugged && live && tools::wda_ready(dev.wda_port) {
            if x.autolock.saved.is_some() || had_lease {
                self.put_back(i, board);
                fronted = self.front(i, &owner_app.unwrap_or_else(|| home.clone()));
            }
        } else if x.autolock.saved.is_some() {
            self.edit(i, board, |x| x.autolock.failed());
        }
        if plugged && !fronted && self.session(i, board).autolock.pending {
            // Without WDA the home app still opens over the developer tools. It keeps its own idle rule, so a phone on
            // Never does not stay lit on someone else's app.
            let args = ["developer", "dvt", "launch", &home, "--no-kill-existing"];
            let o = self.cfg.tools.run(
                Tool::Pmd,
                &[&args[..], &["--udid", &dev.udid]].concat(),
                Duration::from_secs(20),
            );
            let ok = o.as_ref().is_ok_and(exec::Outcome::success);
            say(&format!(
                "{}: opened the home app without WDA: {}",
                dev.name,
                if ok { "ok" } else { "failed" }
            ));
        }
        self.stop_all(i, "the session ended");
        self.phones[i].had_lease = false;
        let err = self.phones[i].last_error.clone();
        self.set_rung(
            i,
            if plugged {
                Rung::Stopped
            } else {
                Rung::Unplugged
            },
            err,
        );
        self.edit(i, board, |x| x.ended(now()));
        if x.why != Some(Why::Reclaimed) || self.session(i, board).autolock.pending {
            self.personal_notice(i, board);
        }
    }

    /// The hook for a personal phone: the end of a session, or an Auto-Lock value that could not be put back.
    fn personal_notice(&self, i: usize, board: &Board) {
        let Some(cmd) = &self.cfg.notify else { return };
        let x = self.session(i, board);
        let p = &self.phones[i];
        let mut body = obj(vec![
            ("device", s(&p.dev.name)),
            ("rung", s(p.rung.as_str())),
            (
                "human",
                x.human(&p.dev.name, p.rung != Rung::Unplugged)
                    .map_or(Value::Null, |h| s(&h)),
            ),
            ("at", s(&bold_proto::time::fmt_ts(now()))),
            ("personal", Value::Bool(true)),
            ("why", x.why.map_or(Value::Null, |w| s(w.as_str()))),
        ]);
        body.set("autolock_pending", Value::Bool(x.autolock.pending));
        send_notice(cmd, &body);
    }
}
