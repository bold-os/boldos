//! The update status. `<state>/update/status.json` (0644) keeps what the last check found, what `update.apply` does before
//! the switch, and how the last switch ended. The feed check, the verbs and the switch engine write it. An open switch is
//! not in it: `summary`, which `status`, `verify`, the dashboard and the automatic updates read, takes that from the
//! journal.

use crate::feed::{self, Release, Version};
use crate::layout::{self, Open, Phase};
use crate::{prefs, store, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::VerifyLine;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub const CHECK_MINUTES: &str = "update.check-minutes";
/// The shortest time after which a `current` check reads `blocked(stale_check)` (`summary`).
const STALE_FLOOR_MS: i64 = 30 * 60 * 1000;
/// The longest wait after a check that got no whole answer (`no_answer`).
const NO_ANSWER_RETRY: Duration = Duration::from_secs(15 * 60);

/// The state of the update, with a `reason` when it is `Blocked`. Never `Current` while the feed offers something newer or a
/// check could not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateState {
    Current,
    Available,
    Downloading,
    Staged,
    Blocked,
    BadRelease,
    HostManaged,
    RolledBack,
    /// A rollback that did not finish, which a person closed as it is (`update.rollback --accept-as-is`). Kept in the
    /// status as `accepted` too (the daily check rewrites `state`) until the next switch commits.
    RollbackAccepted,
    /// An open switch, from its journal: `Switching`, `Soaking` and `RollbackFailed` are never written to the file.
    Switching,
    Soaking,
    /// The rollback did not happen: `current` (or `previous`) still names the wrong release.
    RollbackFailed,
}

impl UpdateState {
    const ALL: [UpdateState; 12] = [
        UpdateState::Current,
        UpdateState::Available,
        UpdateState::Downloading,
        UpdateState::Staged,
        UpdateState::Blocked,
        UpdateState::BadRelease,
        UpdateState::HostManaged,
        UpdateState::RolledBack,
        UpdateState::RollbackAccepted,
        UpdateState::Switching,
        UpdateState::Soaking,
        UpdateState::RollbackFailed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UpdateState::Current => "current",
            UpdateState::Available => "available",
            UpdateState::Downloading => "downloading",
            UpdateState::Staged => "staged",
            UpdateState::Blocked => "blocked",
            UpdateState::BadRelease => "bad-release",
            UpdateState::HostManaged => "host_managed",
            UpdateState::RolledBack => "rolled-back",
            UpdateState::RollbackAccepted => "rollback-accepted",
            UpdateState::Switching => "switching",
            UpdateState::Soaking => "soaking",
            UpdateState::RollbackFailed => "rollback-failed",
        }
    }

    /// The state that the status file holds.
    fn of(v: &Value) -> Option<UpdateState> {
        let t = v.str_of("state")?;
        UpdateState::ALL.into_iter().find(|x| x.as_str() == t)
    }
}

pub fn status_path(cfg: &Config) -> PathBuf {
    layout::dir(cfg).join("status.json")
}

pub(crate) fn read_status(cfg: &Config) -> Value {
    store::read_json(&status_path(cfg)).unwrap_or_else(|| obj(vec![("v", store::ni(1))]))
}

/// Held from the read of `status.json` to its write: the feed check writes it without the change lock, also while a
/// switch ends.
fn status_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The change id of the last switch that ended.
pub(crate) fn last_ended(cfg: &Config) -> Option<String> {
    read_status(cfg).field("last")?.str_of("txn")
}

pub(crate) fn record(ctx: &Ctx, fields: Vec<(&str, Value)>) {
    let _lock = status_lock();
    write_fields(ctx, fields);
}

/// `record` for a caller that holds `status_lock`.
fn write_fields(ctx: &Ctx, fields: Vec<(&str, Value)>) {
    let cfg = &ctx.cfg;
    let mut v = read_status(cfg);
    for (k, x) in fields {
        v.set(k, x);
    }
    let written = std::fs::create_dir_all(layout::dir(cfg))
        .and_then(|()| store::write_json(&status_path(cfg), &v, 0o644));
    if let Err(e) = written {
        bold_proto::logeln!("bold-helperd: update/status.json not written: {e}");
    }
    let _ = store::write_json(&report_path(cfg), &report(&v), 0o644);
}

/// `<state>/update-report.json` (0644): what an app's health report may say about BoldOS's updates. `update/` is root's
/// (0700), and an app's row does not run as root.
pub fn report_path(cfg: &Config) -> PathBuf {
    cfg.state.join("update-report.json")
}

/// The last feed check and its answer, and the last switch and its result. No `why`: it can name a file or an app.
fn report(status: &Value) -> Value {
    let pick = |v: &Value, keys: &[&'static str]| {
        let one = |k: &&'static str| (*k, v.field(k).cloned().unwrap_or(Value::Null));
        obj(keys.iter().map(one).collect())
    };
    let last = status.field("last").map_or(Value::Null, |l| {
        pick(l, &["mode", "from", "to", "result", "marked_bad", "at"])
    });
    let mut r = pick(
        status,
        &["installed", "state", "reason", "offered", "checked_ms"],
    );
    r.set("v", store::ni(1));
    r.set("last", last);
    r
}

pub(crate) fn blocked(ctx: &Ctx, reason: &str, why: &str) {
    record(
        ctx,
        vec![
            ("state", s(UpdateState::Blocked.as_str())),
            ("reason", s(reason)),
            ("why", s(why)),
        ],
    );
}

/// The version in `<state>/staged.json`, whatever it is.
pub(crate) fn staged_version(cfg: &Config) -> Option<Version> {
    let v = store::read_json(&cfg.state.join("staged.json"))?.str_of("version")?;
    Version::parse(&v)
}

/// The state after the last check: current only if it offered nothing above the installed release.
fn since_check(offered: Option<&str>, installed: Option<&str>) -> UpdateState {
    match (offered, installed) {
        (Some(off), Some(inst)) if feed::cmp_text(off, inst).is_gt() => UpdateState::Available,
        (_, Some(_)) => UpdateState::Current,
        _ => UpdateState::Blocked,
    }
}

/// helperd starts, so no download runs: a `downloading` that the last one left reads as before the download.
pub(crate) fn end_cut_download(ctx: &Ctx) {
    let v = read_status(&ctx.cfg);
    if UpdateState::of(&v) == Some(UpdateState::Downloading) {
        let installed = layout::installed(&ctx.cfg).map(|v| v.to_string());
        let state = since_check(v.str_of("offered").as_deref(), installed.as_deref());
        record(ctx, vec![("state", s(state.as_str()))]);
    }
}

/// A switch ended: `committed`, `rolled-back` or `refused`.
pub fn record_end(ctx: &Ctx, o: &Open, result: &str, why: &str, marked_bad: bool) {
    let cfg = &ctx.cfg;
    // The staged pkg of this switch is used up. `apply` removes the file after `begin`; a power cut in the switch left
    // it, and each later apply then took the old staged version before anything the feed offered. A refused switch never
    // began: its pkg is still to be used.
    if result != "refused" && staged_version(cfg).is_some_and(|v| v.to_string() == o.to) {
        let _ = std::fs::remove_file(cfg.state.join("staged.json"));
    }
    let installed = layout::installed(cfg).map(|v| v.to_string());
    let _lock = status_lock();
    let before = read_status(cfg);
    let offered = before.str_of("offered");
    let state = match result {
        "rolled-back" => UpdateState::RolledBack,
        "rollback-accepted" => UpdateState::RollbackAccepted,
        _ => since_check(offered.as_deref(), installed.as_deref()),
    };
    let last = obj(vec![
        ("txn", s(&o.txn)),
        ("mode", s(o.mode.name())),
        ("from", s(&o.from)),
        ("to", s(&o.to)),
        ("result", s(result)),
        ("why", s(why)),
        ("marked_bad", b(marked_bad)),
        ("at", s(&fmt_ts(now_ms()))),
    ]);
    let mut fields = vec![
        ("state", s(state.as_str())),
        ("reason", Value::Null),
        ("why", Value::Null),
        // An older helperd wrote the open switch here when it began this one, and a rollback can bring it back: it
        // would read them as a switch still open.
        ("txn", Value::Null),
        ("to", Value::Null),
        ("installed", json::opt_s(&installed)),
        ("last", last),
    ];
    // The reason goes here, and with it the early retry: that check does not count.
    if no_answer(&before) {
        fields.push(("checked_ms", Value::Null));
    }
    // A good update clears an accepted rollback (`record_accepted`).
    if result == "committed" {
        fields.push(("accepted", Value::Null));
    }
    write_fields(ctx, fields);
}

/// The switch closed as `rollback-accepted`: `last` says so, and `accepted` keeps `verify` red until a switch commits.
pub fn record_accepted(ctx: &Ctx, o: &Open, why: &str) {
    record_end(ctx, o, UpdateState::RollbackAccepted.as_str(), why, false);
    record(
        ctx,
        vec![(
            "accepted",
            obj(vec![
                ("txn", s(&o.txn)),
                ("why", s(why)),
                ("at", s(&fmt_ts(now_ms()))),
            ]),
        )],
    );
}

/// Why an open switch is a failed rollback, or None. The journal's `links-back: fail`, or a rollback that has begun
/// while `current` still names the new release (a journal line the full disk refused, or a helperd that died
/// between the two).
pub(crate) fn back_failure(cfg: &Config, o: &Open) -> Option<String> {
    let back = o.back()?;
    if back.failed.is_some() {
        return back.failed.clone();
    }
    let at = layout::target_of(cfg, "current");
    (at.as_deref() != Some(o.old_target.as_str())).then(|| {
        format!(
            "a rollback has begun but current reads {}, not {}",
            at.as_deref().unwrap_or("nothing"),
            o.old_target
        )
    })
}

/// Who brings new releases: `anchor/updates` (root 0644, like the other anchors). Absent: the BoldOS feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Updates {
    /// The default: the feed in `anchor/feed_url`, checked daily.
    Feed,
    /// The file says `host`.
    Host,
    /// The file holds something else. Read as host-managed (fail closed: an updater that cannot read its policy
    /// does not update), and the status says why.
    Unknown,
}

pub fn updates(cfg: &Config) -> Updates {
    match std::fs::read_to_string(layout::anchor(cfg).join("updates")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Updates::Feed,
        Ok(t) if t.trim() == "host" => Updates::Host,
        _ => Updates::Unknown,
    }
}

/// True when the host manages updates (or the policy file cannot be read as the default).
pub fn host_managed(cfg: &Config) -> bool {
    updates(cfg) != Updates::Feed
}

pub(crate) fn host_why(cfg: &Config) -> &'static str {
    match updates(cfg) {
        Updates::Unknown => {
            "anchor/updates holds an unknown value: read as host-managed (no feed check) until it says host or is removed"
        }
        _ => "the host brings new releases (anchor/updates says host): it stages a signed BoldOS pkg with installer -pkg, then runs boldos update apply",
    }
}

/// What a check found.
pub struct Eval {
    pub state: UpdateState,
    pub reason: Option<&'static str>,
    pub why: String,
    pub release: Option<Release>,
    pub newer_bad: Option<Version>,
}

/// `ended` is `last_ended` from before the check. When a switch ended meanwhile, the answer is about the Mac before that
/// end: it is dropped, and the check stays due. False when it was dropped.
pub(crate) fn record_eval(ctx: &Ctx, e: &Eval, ended: Option<String>) -> bool {
    let cfg = &ctx.cfg;
    let lock = status_lock();
    if last_ended(cfg) != ended {
        return false;
    }
    // Under `updates: host` a check reads no feed: it does not count, so one is due once the file is gone.
    let (checked, checked_ms) = match e.state {
        UpdateState::HostManaged => (Value::Null, Value::Null),
        _ => (s(&fmt_ts(now_ms())), store::ni(now_ms())),
    };
    let mut fields = vec![
        ("state", s(e.state.as_str())),
        ("reason", e.reason.map_or(Value::Null, s)),
        (
            "why",
            if e.why.is_empty() {
                Value::Null
            } else {
                s(&e.why)
            },
        ),
        (
            "installed",
            json::opt_s(&layout::installed(cfg).map(|v| v.to_string())),
        ),
        (
            "offered",
            json::opt_s(&e.release.as_ref().map(|r| r.version.to_string())),
        ),
        // What the offered release changes, from the feed (already plain text): the owner reads it before an apply.
        (
            "notes",
            json::opt_s(&e.release.as_ref().and_then(|r| r.notes.clone())),
        ),
        (
            "newer_bad",
            json::opt_s(&e.newer_bad.map(|v| v.to_string())),
        ),
        ("checked", checked),
        ("checked_ms", checked_ms),
    ];
    if layout::open_switch(cfg).is_some()
        || (e.state == UpdateState::HostManaged && rolled_back(&read_status(cfg)))
    {
        // The state of an open switch comes from its journal; under `updates: host` a rollback stays shown until the next switch ends.
        // The reason is written all the same: `check_due` reads it, and `summary` shows none in both cases.
        fields.retain(|(k, _)| !["state", "why"].contains(k));
    }
    write_fields(ctx, fields);
    drop(lock);
    ctx.event(
        "update.step",
        if e.state == UpdateState::Blocked {
            Sev::Warn
        } else {
            Sev::Info
        },
        &format!("update check: {}", label(e.state, e.reason)),
        None,
        obj(vec![("step", s("check")), ("state", s(e.state.as_str()))]),
        None,
    );
    true
}

/// The file says the last switch rolled back. Under `updates: host` nothing reads a feed that would say it again
/// (`evaluate` offers `rolled-back` only from the feed), so the state is kept until the next switch ends
/// (`record_end` writes it then). Before 2026-12-14 `summary` showed `host_managed` with no reason right after a
/// rollback, and so did `verify`.
fn rolled_back(v: &Value) -> bool {
    UpdateState::of(v) == Some(UpdateState::RolledBack)
}

pub fn label(state: UpdateState, reason: Option<&str>) -> String {
    match reason {
        Some(r) if state == UpdateState::Blocked => format!("blocked({r})"),
        _ => state.as_str().to_string(),
    }
}

/// The status as `status` and the dashboard show it: the file, with an open switch (from its journal) or a stale check
/// laid over it.
pub fn summary(cfg: &Config) -> Value {
    let mut v = read_status(cfg);
    v.set(
        "installed",
        json::opt_s(&layout::installed(cfg).map(|v| v.to_string())),
    );
    let open = layout::open_switch(cfg);
    if open.is_none() {
        // A file from an older helperd, which wrote the open switch here too: they name an open switch only.
        for k in ["txn", "to"] {
            if v.get(k).is_some() {
                v.set(k, Value::Null);
            }
        }
    }
    let file = UpdateState::of(&v);
    let last = |k: &str| v.field("last").and_then(|l| l.str_of(k));
    let (state, reason, why) = if let Some(o) = &open {
        let failed = back_failure(cfg, o);
        let st = match o.phase {
            Phase::Back(_) if failed.is_some() => UpdateState::RollbackFailed,
            Phase::Planned | Phase::Begun | Phase::Switched | Phase::Back(_) => {
                UpdateState::Switching
            }
            Phase::Healthy | Phase::Soaking { .. } | Phase::Committed => UpdateState::Soaking,
        };
        (st, None, failed)
    } else if host_managed(cfg) {
        match file {
            // The host brings releases, but the last switch rolled back: show that, with its why, not `host_managed`.
            Some(UpdateState::RolledBack) => (UpdateState::RolledBack, None, last("why")),
            // Whatever the file last said (a feed state from before, or `current` after a host-staged switch, which
            // would claim a feed read that never happened), no switch is open and the host brings releases.
            _ => (UpdateState::HostManaged, None, Some(host_why(cfg).into())),
        }
    } else {
        match file {
            // No check yet, only a host-managed one (`anchor/updates` is gone since), or an older helperd's file that still names a switch which has ended.
            None
            | Some(
                UpdateState::HostManaged
                | UpdateState::Switching
                | UpdateState::Soaking
                | UpdateState::RollbackFailed,
            ) => (UpdateState::Blocked, Some("not_checked".to_string()), None),
            Some(UpdateState::Current) if stale(cfg, &v) => (
                UpdateState::Blocked,
                Some("stale_check".into()),
                v.str_of("why"),
            ),
            Some(st) => (st, v.str_of("reason"), v.str_of("why")),
        }
    };
    if let Some(o) = &open {
        v.set("txn", s(&o.txn));
        v.set("to", s(&o.to));
    }
    v.set("state", s(state.as_str()));
    v.set("reason", json::opt_s(&reason));
    if why.is_some() || v.get("why").is_some() {
        v.set("why", json::opt_s(&why));
    }
    v.set("label", s(&label(state, reason.as_deref())));
    v
}

/// The last check is older than twice the interval, and at least 30 minutes old: at a 1-minute interval a long app
/// upgrade holds the thread (a job body runs in place), and the check is late without being stale.
fn stale(cfg: &Config, v: &Value) -> bool {
    match (
        check_every(cfg),
        v.get("checked_ms").and_then(Value::as_i64),
    ) {
        (Some(every), Some(at)) => {
            now_ms() - at > (2 * every.as_millis() as i64).max(STALE_FLOOR_MS)
        }
        _ => false,
    }
}

/// One info line for `verify`: the update state is a fact, red only for a rollback that did not happen
/// (`rollback-failed`: the box may run a mix of two releases, and only a person can be sure to fix it).
pub fn verify_line(cfg: &Config) -> VerifyLine {
    let v = summary(cfg);
    let mut got = v.str_of("label").unwrap_or_default();
    if got == UpdateState::RollbackFailed.as_str() {
        return VerifyLine {
            module: "update".into(),
            check: "state".into(),
            want: "not rollback-failed".into(),
            got,
            ok: false,
            detail: v.str_of("why").unwrap_or_default(),
            ..Default::default()
        };
    }
    if let Some(a) = v.field("accepted").filter(|a| !matches!(a, Value::Null)) {
        return VerifyLine {
            module: "update".into(),
            check: "state".into(),
            want: "not rollback-accepted".into(),
            got: UpdateState::RollbackAccepted.as_str().into(),
            ok: false,
            detail: format!(
                "the rollback of {} did not finish and was accepted as it is at {}: {}. The box may run parts of two \
                 releases; the next good update clears this",
                a.str_of("txn").unwrap_or_default(),
                a.str_of("at").unwrap_or_default(),
                a.str_of("why").unwrap_or_default()
            ),
            ..Default::default()
        };
    }
    if let Some(off) = v
        .str_of("offered")
        .filter(|_| got == "available" || got == "staged")
    {
        got = format!("{got} {off}");
    }
    VerifyLine {
        module: "update".into(),
        check: "state".into(),
        want: "info".into(),
        got,
        ok: true,
        detail: format!(
            "installed {}",
            v.str_of("installed").unwrap_or_else(|| "?".into())
        ),
        ..Default::default()
    }
}

/// The last check did not get the feed and its signature whole: a Mac that starts before its network, a network that
/// drops between the two, or a feed that is replaced between the two.
fn no_answer(v: &Value) -> bool {
    matches!(
        v.str_of("reason").as_deref(),
        Some("feed_unreachable" | "feed_signature")
    )
}

/// Is a feed check due: never checked, or the last one is `every` old? One with `no_answer` holds for `NO_ANSWER_RETRY`
/// at most. One in the future was written by a clock that was ahead: due.
pub fn check_due(cfg: &Config, every: Duration) -> bool {
    let v = read_status(cfg);
    let every = if no_answer(&v) {
        every.min(NO_ANSWER_RETRY)
    } else {
        every
    };
    let at = v
        .get("checked_ms")
        .and_then(Value::as_i64)
        // An older helperd wrote a time for a check under `updates: host` too.
        .filter(|_| UpdateState::of(&v) != Some(UpdateState::HostManaged));
    let age = at.map(|t| now_ms().saturating_sub(t));
    age.is_none_or(|a| a < 0 || a >= every.as_millis() as i64)
}

/// The timer's own last check, apart from `checked_ms`, which every check writes (the dashboard's home page too).
const TIMER_MS: &str = "timer_ms";

/// The timer checked now. One with no answer counts as an older one, so the next comes after `NO_ANSWER_RETRY`.
pub(crate) fn record_timer(ctx: &Ctx, every: Duration) {
    let _lock = status_lock();
    let early = if no_answer(&read_status(&ctx.cfg)) {
        every.saturating_sub(NO_ANSWER_RETRY)
    } else {
        Duration::ZERO
    };
    let at = now_ms().saturating_sub(early.as_millis() as i64);
    write_fields(ctx, vec![(TIMER_MS, store::ni(at))]);
}

/// Is the timer's own check due: never done, or `every` old?
pub(crate) fn timer_due(cfg: &Config, every: Duration) -> bool {
    let at = read_status(cfg).get(TIMER_MS).and_then(Value::as_i64);
    at.map(|t| now_ms().saturating_sub(t))
        .is_none_or(|a| a < 0 || a >= every.as_millis() as i64)
}

/// How often the timer checks the feed: the owner's `update.check-minutes` when set, else the preset's default (every
/// 60 minutes under `personal`), else `cfg.update_every` (24 h on a Mac). None when there is no timer. Read at each tick.
pub fn check_every(cfg: &Config) -> Option<Duration> {
    let every = cfg.update_every?;
    let p = prefs::spec(CHECK_MINUTES)?;
    let d = prefs::read(&cfg.state);
    let preset = (d.str_of("preset").as_deref() == Some(prefs::PERSONAL))
        .then(|| prefs::personal_default(CHECK_MINUTES))
        .flatten()
        .map(str::to_string);
    let set = d
        .get("prefs")
        .and_then(|m| m.str_of(CHECK_MINUTES))
        .or(preset)
        .filter(|v| prefs::check_value(&p, v).is_ok())
        .and_then(|v| v.parse::<u64>().ok());
    Some(set.map_or(every, |m| Duration::from_secs(m * 60)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_from_the_future_does_not_stop_the_checks() {
        let root = std::env::temp_dir().join(format!("bupdue{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        let ctx = Ctx::open(cfg).unwrap();
        std::fs::create_dir_all(status_path(&ctx.cfg).parent().unwrap()).unwrap();
        let day = Duration::from_secs(24 * 3600);
        let hour = 3_600_000;
        for (at, due) in [
            (now_ms() - hour, false),
            (now_ms() - 25 * hour, true),
            (now_ms() + 30 * 24 * hour, true),
            (i64::MIN, true),
        ] {
            let text = format!(r#"{{"checked_ms":{at}}}"#);
            store::write_json(&status_path(&ctx.cfg), &json::parse(&text).unwrap(), 0o644).unwrap();
            assert_eq!(check_due(&ctx.cfg, day), due, "{at}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_writers_of_the_status_keep_each_others_fields() {
        let root = std::env::temp_dir().join(format!("bupst{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        let ctx = Ctx::open(cfg).unwrap();
        let write = |key: &str| {
            for i in 0..100 {
                record(&ctx, vec![(key, store::ni(i))]);
                let got = read_status(&ctx.cfg).get(key).and_then(Value::as_i64);
                assert_eq!(got, Some(i), "{key}");
            }
        };
        std::thread::scope(|s| {
            s.spawn(|| write("last"));
            s.spawn(|| write("checked_ms"));
        });
        let _ = std::fs::remove_dir_all(&root);
    }
}
