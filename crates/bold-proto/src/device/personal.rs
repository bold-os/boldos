//! The owner's own iPhone, lent to agents for a while (`docs/parts/devices.md`, "A personal phone"): the pure part. The
//! session state machine, the app fence, the session checks and the Auto-Lock record. No I/O, no clock.
//!
//! `off` (never lent) or `ended` -> `starting` (`boldos device lend`) -> `lent` (WDA answers) -> `ending` (the phone is
//! being put back) -> `ended`, with the first reason that ended it.

use crate::json::{arr, n, obj, opt_s, s, Value};

/// A session ends by itself after this long.
pub const SESSION_MS: i64 = 12 * 3_600_000;
/// The session checks run this often while the phone is lent.
pub const CHECK_EVERY_MS: i64 = 5_000;
/// Auto-Lock is put back this long after the last lease.
pub const IDLE_RESTORE_MS: i64 = 10 * 60_000;
/// The same finding this many checks in a row is acted on.
pub const STRIKES: u32 = 2;

pub const SPRINGBOARD: &str = "com.apple.springboard";
pub const APPS_MAX: usize = 64;

/// What makes an enrolled phone personal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Personal {
    /// The app with the Start and Stop buttons. It keeps the phone awake while it is in front on power.
    pub home: String,
    /// The fence: the apps a lease may bring to the front, besides the home app and SpringBoard.
    pub apps: Vec<String>,
}

impl Personal {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("home", s(&self.home)),
            ("apps", arr(self.apps.iter().map(|a| s(a)).collect())),
        ])
    }

    pub fn parse(v: &Value) -> Result<Personal, String> {
        let home = v
            .str_of("home")
            .filter(|h| super::runner_ok(h))
            .ok_or("a personal phone needs a home app (a bundle id)")?;
        let mut apps: Vec<String> = Vec::new();
        for a in v
            .field("apps")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
        {
            let a = a
                .as_str()
                .filter(|a| super::runner_ok(a))
                .ok_or("an app of the fence is not a bundle id")?;
            if !apps.iter().any(|x| x == a) {
                apps.push(a.to_string());
            }
        }
        if apps.len() > APPS_MAX {
            return Err(format!("at most {APPS_MAX} apps in the fence"));
        }
        Ok(Personal { home, apps })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Off,
    Starting,
    Lent,
    Ending,
    Ended,
}

impl State {
    pub const ALL: [State; 5] = [
        State::Off,
        State::Starting,
        State::Lent,
        State::Ending,
        State::Ended,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Starting => "starting",
            State::Lent => "lent",
            State::Ending => "ending",
            State::Ended => "ended",
        }
    }

    /// The daemon has work with the phone. In every other state the phone is untouched.
    pub fn active(self) -> bool {
        matches!(self, State::Starting | State::Lent | State::Ending)
    }
}

/// Why a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Reclaimed,
    Unplugged,
    OffPower,
    OwnerUsing,
    Locked,
    Refused,
    RunnerDied,
    TimeUp,
    Failed,
}

impl Why {
    pub const ALL: [Why; 9] = [
        Why::Reclaimed,
        Why::Unplugged,
        Why::OffPower,
        Why::OwnerUsing,
        Why::Locked,
        Why::Refused,
        Why::RunnerDied,
        Why::TimeUp,
        Why::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Why::Reclaimed => "reclaimed",
            Why::Unplugged => "unplugged",
            Why::OffPower => "off-power",
            Why::OwnerUsing => "owner-using",
            Why::Locked => "locked",
            Why::Refused => "refused",
            Why::RunnerDied => "runner-died",
            Why::TimeUp => "time-up",
            Why::Failed => "failed",
        }
    }
}

/// The owner's Auto-Lock value while it is changed. It is on disk before the change, so a crash cannot lose it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoLock {
    /// The value to put back. None: nothing was changed (also when the owner's own value is Never).
    pub saved: Option<String>,
    /// Never was read back in this burst of leases.
    pub never: bool,
    /// The value could not be put back: the phone may still never lock.
    pub pending: bool,
}

impl AutoLock {
    /// Before the change to Never. A saved value is never replaced: a later reading may be our own Never.
    pub fn record(&mut self, checked: &str) {
        self.saved.get_or_insert_with(|| checked.to_string());
    }

    pub fn set(&mut self) {
        self.never = true;
        self.pending = false;
    }

    pub fn restored(&mut self) {
        *self = AutoLock::default();
    }

    /// The value could not be put back. True when this is news.
    pub fn failed(&mut self) -> bool {
        self.never = false;
        !std::mem::replace(&mut self.pending, true)
    }

    /// Put it back now? `free_ms`: how long no lease has held the phone (None: a lease holds it). A change that was
    /// cut short (`saved` and no `never`) is undone at once.
    pub fn restore_due(&self, free_ms: Option<i64>, idle_ms: i64) -> bool {
        self.saved.is_some()
            && free_ms.is_some_and(|f| (!self.never && !self.pending) || f >= idle_ms)
    }
}

/// One reading of a lent phone. None: it could not be read, which ends nothing.
#[derive(Clone, Debug, Default)]
pub struct Look {
    pub on_power: Option<bool>,
    pub locked: Option<bool>,
    pub front: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Nothing,
    End(Why),
    /// End the lease, not the session, and bring the home app back: this app is outside the fence.
    EndLease(String),
}

/// The session of one personal phone, as `<state>/<name>/personal.json` holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Session {
    pub state: State,
    pub since_ms: Option<i64>,
    pub why: Option<Why>,
    pub ends_ms: Option<i64>,
    /// The one runner start of this session is used.
    pub started: bool,
    /// Where the runner's log was before that start. None: the runner was adopted, so its log says nothing.
    pub log_offset: Option<u64>,
    pub autolock: AutoLock,
    /// The same finding, checks in a row. Not on disk.
    pub strikes: u32,
}

impl Session {
    fn go(&mut self, state: State, now_ms: i64) {
        self.state = state;
        self.since_ms = Some(now_ms);
        self.strikes = 0;
    }

    /// `lend`. Ok(false): it is already lent or starting. Err: the last session is still being put back.
    pub fn lend(&mut self, now_ms: i64, session_ms: i64) -> Result<bool, &'static str> {
        match self.state {
            State::Starting | State::Lent => return Ok(false),
            State::Ending => return Err("the last session is still ending: try again in a moment"),
            State::Off | State::Ended => {}
        }
        self.go(State::Starting, now_ms);
        self.why = None;
        self.ends_ms = Some(now_ms + session_ms);
        self.started = false;
        self.log_offset = None;
        // The owner may have chosen another value since the last session.
        self.autolock.never = false;
        Ok(true)
    }

    /// WDA answers and the phone is prepared. Nothing when the owner reclaimed it meanwhile.
    pub fn ready(&mut self, now_ms: i64) -> bool {
        if self.state != State::Starting {
            return false;
        }
        self.go(State::Lent, now_ms);
        true
    }

    /// End it. The first reason stays. False: there was nothing to end.
    pub fn end(&mut self, now_ms: i64, why: Why) -> bool {
        if !matches!(self.state, State::Starting | State::Lent) {
            return false;
        }
        self.go(State::Ending, now_ms);
        self.why = Some(why);
        self.ends_ms = None;
        true
    }

    /// The phone is put back: the runner and the forward are gone.
    pub fn ended(&mut self, now_ms: i64) {
        if self.state == State::Ending {
            self.go(State::Ended, now_ms);
        }
    }

    pub fn time_up(&self, now_ms: i64) -> bool {
        matches!(self.state, State::Starting | State::Lent)
            && self.ends_ms.is_some_and(|e| now_ms >= e)
    }

    /// What one reading of a lent phone means. Off power or locked ends the session at once. An app in front that does
    /// not belong there must be seen `STRIKES` times in a row: with no lease the owner is using the phone, with a
    /// lease the job left the fence.
    pub fn look(&mut self, l: &Look, leased: bool, p: &Personal, runner: &str) -> Act {
        if self.state != State::Lent {
            return Act::Nothing;
        }
        if l.on_power == Some(false) {
            return Act::End(Why::OffPower);
        }
        if l.locked == Some(true) {
            return Act::End(Why::Locked);
        }
        let Some(front) = &l.front else {
            return Act::Nothing;
        };
        // The runner itself is in front for a moment after its start.
        let ours = [p.home.as_str(), SPRINGBOARD, runner].contains(&front.as_str());
        if ours || (leased && p.apps.contains(front)) {
            self.strikes = 0;
            return Act::Nothing;
        }
        self.strikes += 1;
        if self.strikes < STRIKES {
            return Act::Nothing;
        }
        self.strikes = 0;
        if leased {
            Act::EndLease(front.clone())
        } else {
            Act::End(Why::OwnerUsing)
        }
    }

    /// The `personal` object of `boldos device --json`.
    pub fn status(&self) -> Value {
        let t = |m: Option<i64>| m.map_or(Value::Null, |m| s(&crate::time::fmt_ts(m)));
        obj(vec![
            ("state", s(self.state.as_str())),
            ("since", t(self.since_ms)),
            ("why", self.why.map_or(Value::Null, |w| s(w.as_str()))),
            ("autolock_pending", Value::Bool(self.autolock.pending)),
            ("ends_at", t(self.ends_ms)),
        ])
    }

    /// The one plain line for the owner, or None when nothing is needed.
    pub fn human(&self, name: &str, plugged: bool) -> Option<String> {
        let mut t = match self.state {
            State::Starting => {
                format!("Type the passcode on {name} when it asks for it (XCTest).")
            }
            State::Lent => String::new(),
            State::Ending => format!("{name} is not lent any more. It is being put back."),
            State::Off | State::Ended => format!(
                "{name} is not lent. {}Tap Start in its home app, or run `boldos device lend {name}`.",
                if plugged { "" } else { "Plug it in by USB. " }
            ),
        };
        if self.autolock.pending {
            if !t.is_empty() {
                t.push(' ');
            }
            t.push_str(&format!(
                "Auto-Lock on {name} could not be put back: set Settings \u{2192} Display & Brightness \u{2192} Auto-Lock to \"{}\".",
                self.autolock.saved.as_deref().unwrap_or("your value")
            ));
        }
        (!t.is_empty()).then_some(t)
    }

    pub fn to_json(&self) -> Value {
        let ms = |m: Option<i64>| m.map_or(Value::Null, |m| n(m as f64));
        obj(vec![
            ("v", n(1)),
            ("state", s(self.state.as_str())),
            ("since_ms", ms(self.since_ms)),
            ("why", self.why.map_or(Value::Null, |w| s(w.as_str()))),
            ("ends_ms", ms(self.ends_ms)),
            ("started", Value::Bool(self.started)),
            ("log_offset", ms(self.log_offset.map(|o| o as i64))),
            ("autolock_saved", opt_s(&self.autolock.saved)),
            ("autolock_never", Value::Bool(self.autolock.never)),
            ("autolock_pending", Value::Bool(self.autolock.pending)),
        ])
    }

    pub fn from_json(v: &Value) -> Session {
        let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        let ms = |k: &str| v.num_of(k).map(|m| m as i64);
        let word = |k: &str| v.str_of(k).unwrap_or_default();
        let (state, why) = (word("state"), word("why"));
        Session {
            state: State::ALL
                .into_iter()
                .find(|x| x.as_str() == state)
                .unwrap_or_default(),
            since_ms: ms("since_ms"),
            why: Why::ALL.into_iter().find(|x| x.as_str() == why),
            ends_ms: ms("ends_ms"),
            started: flag("started"),
            log_offset: v.num_of("log_offset").map(|m| m as u64),
            autolock: AutoLock {
                saved: v.str_of("autolock_saved"),
                never: flag("autolock_never"),
                pending: flag("autolock_pending"),
            },
            strikes: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNER: &str = "ai.example.wda.xctrunner";

    fn phone() -> Personal {
        Personal {
            home: "ai.example.home".into(),
            apps: vec!["ai.example.app".into()],
        }
    }

    fn lent() -> Session {
        let mut x = Session::default();
        assert_eq!(x.lend(0, SESSION_MS), Ok(true));
        assert!(x.ready(10));
        x
    }

    fn front(app: &str) -> Look {
        Look {
            on_power: Some(true),
            locked: Some(false),
            front: Some(app.into()),
        }
    }

    #[test]
    fn a_session_starts_once_ends_once_and_keeps_its_first_reason() {
        let mut x = Session::default();
        assert!(!x.end(0, Why::Reclaimed), "nothing to end");
        assert_eq!(x.lend(100, 1_000), Ok(true));
        assert_eq!(
            x.lend(200, 1_000),
            Ok(false),
            "a second lend changes nothing"
        );
        assert_eq!(x.ends_ms, Some(1_100));
        assert!(!x.time_up(1_099) && x.time_up(1_100));
        assert!(x.end(300, Why::Reclaimed));
        assert!(
            !x.ready(301),
            "a runner that comes up after Stop is not lent"
        );
        assert!(!x.end(302, Why::RunnerDied));
        assert_eq!(x.why, Some(Why::Reclaimed));
        assert!(x.lend(303, 1_000).is_err(), "still ending");
        assert_eq!(Session::from_json(&x.to_json()), x, "a restart goes on");
        x.ended(400);
        assert_eq!((x.state, x.since_ms), (State::Ended, Some(400)));
        assert_eq!(x.lend(500, 1_000), Ok(true));
        assert_eq!((x.why, x.started), (None, false), "one new runner start");
    }

    #[test]
    fn a_new_session_sets_never_again() {
        // The owner's own value was Never: nothing was recorded, so nothing is put back at the end.
        let mut x = lent();
        x.autolock.set();
        assert!(x.end(20, Why::Reclaimed));
        x.ended(30);
        assert_eq!(x.lend(40, SESSION_MS), Ok(true));
        assert!(!x.autolock.never, "the owner may have chosen another value");
        // A value that still waits to be put back is kept.
        let mut x = lent();
        x.autolock.record("1 minute");
        x.autolock.failed();
        x.end(20, Why::Locked);
        x.ended(30);
        assert_eq!(x.lend(40, SESSION_MS), Ok(true));
        assert!(x.autolock.pending && x.autolock.saved.as_deref() == Some("1 minute"));
    }

    #[test]
    fn the_checks_end_a_session_or_only_the_lease() {
        let p = phone();
        let mut x = lent();
        // One look is not enough, and a good look in between starts the count again.
        for app in ["com.other", "ai.example.home", "com.other"] {
            assert_eq!(
                x.look(&front(app), false, &p, RUNNER),
                Act::Nothing,
                "{app}"
            );
        }
        assert_eq!(
            x.look(&front("com.other"), false, &p, RUNNER),
            Act::End(Why::OwnerUsing)
        );
        // A fence app with no lease is the owner too. With a lease it is allowed.
        let mut x = lent();
        x.look(&front("ai.example.app"), false, &p, RUNNER);
        assert_eq!(
            x.look(&front("ai.example.app"), false, &p, RUNNER),
            Act::End(Why::OwnerUsing)
        );
        let mut x = lent();
        for app in ["ai.example.app", SPRINGBOARD, RUNNER, "com.other"] {
            assert_eq!(x.look(&front(app), true, &p, RUNNER), Act::Nothing, "{app}");
        }
        assert_eq!(
            x.look(&front("com.other"), true, &p, RUNNER),
            Act::EndLease("com.other".into())
        );
        assert_eq!(x.state, State::Lent);
        // Off power and locked end it at once, with or without a lease. What could not be read ends nothing.
        assert_eq!(x.look(&Look::default(), true, &p, RUNNER), Act::Nothing);
        let off = Look {
            on_power: Some(false),
            ..Look::default()
        };
        assert_eq!(x.look(&off, true, &p, RUNNER), Act::End(Why::OffPower));
        let locked = Look {
            locked: Some(true),
            ..Look::default()
        };
        assert_eq!(x.look(&locked, true, &p, RUNNER), Act::End(Why::Locked));
    }

    #[test]
    fn the_owners_auto_lock_value_is_never_lost() {
        let idle = 1_000;
        let mut a = AutoLock::default();
        assert!(!a.restore_due(Some(9_999), idle), "nothing was changed");
        a.record("30 seconds");
        assert!(a.restore_due(Some(0), idle), "cut short: undone at once");
        a.set();
        assert!(!a.restore_due(None, idle), "a lease holds the phone");
        assert!(!a.restore_due(Some(999), idle) && a.restore_due(Some(1_000), idle));
        assert!(a.failed(), "news");
        assert!(!a.failed(), "told once");
        a.record("Never");
        assert_eq!(a.saved.as_deref(), Some("30 seconds"), "not our own Never");
        assert!(!a.restore_due(Some(0), idle), "a failed one waits, no loop");
        let x = Session {
            autolock: a.clone(),
            ..Session::default()
        };
        assert_eq!(Session::from_json(&x.to_json()).autolock, a);
        assert!(x.human("mine", true).unwrap().contains("30 seconds"));
        a.restored();
        assert_eq!(a, AutoLock::default());
    }
}
