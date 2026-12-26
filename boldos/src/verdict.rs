//! What state is a child in? Derived, never stored: s6's supervise/status (is it up, ready, wanted
//! up) + the backoff record `bold finish` wrote + what the daemon knows (stopped by request, waiting
//! on the boot plan, next timer slot). Pure. The words match the Node boldd's states, so `boldctl
//! status` reads the same: running · starting · backoff · failed · held · stopped · scheduled ·
//! waiting · blocked.
//! Also the socket protocol (proto.mjs parseRequest) and the status view of one child.

use crate::json::{self, n, obj, opt_n, opt_s, s, Bool, Null, Value};
use crate::registry::Row;
use crate::s6::SvStatus;
use crate::state::{Bo, Policy};

/// Why a row that may run is not started yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wait {
    /// launchd still has the row's label.
    Blocked(String),
    /// The load gate, or an `after` row that is not ready.
    Waiting(String),
}

pub struct Facts<'a> {
    pub row: &'a Row,
    pub s6: Option<SvStatus>,
    pub bo: &'a Bo,
    pub user_stopped: bool,
    pub wait: Option<&'a Wait>,
    pub now: f64,
}

/// s6 says up, but the process is `bold run` in the row's backoff sleep: the service itself has not started. A row that
/// its probe found ready has started, whatever the record says.
pub fn asleep(row: &Row, st: &SvStatus, bo: &Bo, now: f64) -> bool {
    st.up() && row.is_server() && matches!(bo.policy, Policy::Backoff { until } if until > now) && !(row.ready.is_some() && st.ready)
}

/// Ready = s6's ready flag when the row has a probe (its run script holds a notification-fd);
/// a row without a probe is ready as soon as it has started.
pub fn is_ready(row: &Row, st: &SvStatus, bo: &Bo, now: f64) -> bool {
    st.up() && (if row.ready.is_some() { st.ready } else { !asleep(row, st, bo, now) })
}

/// What a stop's wait sees (review round 3, Astra #26, 2026-12-14). Down only on a readable status with no process
/// (`pid` 0; while ./finish runs, `pid` is the finish script's, so it is not down yet). No status is `Unknown`, never down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Down {
    Yes,
    Running(i32),
    Unknown,
}

pub fn down_seen(st: Option<SvStatus>) -> Down {
    match st {
        Some(s) if s.pid > 0 => Down::Running(s.pid),
        Some(_) => Down::Yes,
        None => Down::Unknown,
    }
}

/// The reply of a stop once its wait ends: `ok` only when the row was seen down. `down` is true, false, or null
/// (unknown). `waited_s` is how long the wait was allowed.
pub fn stop_reply(id: &str, seen: Down, waited_s: f64) -> (bool, Value, Option<String>) {
    match seen {
        Down::Yes => (true, Bool(true), None),
        Down::Running(pid) => (false, Bool(false), Some(format!("{id} still runs (pid {pid}) {waited_s:.0} s after the stop; s6 kills it at its stop grace, check again with `bold-sup status`"))),
        Down::Unknown => (false, Null, Some(format!("{id}: its s6 status cannot be read, so whether it stopped is unknown (the stop was sent)"))),
    }
}

pub fn child_state(f: &Facts) -> (String, Option<String>) {
    let st = f.s6.unwrap_or_default();
    let have = f.s6.is_some();
    // A stop by request is the last word on a row that is not running: `stop` on a failed or held row
    // must read `stopped` (it used to read `failed` for good, so `svc stop` waited out its deadline and failed).
    // `start` clears the failure record, so the row is not left looking stopped after it runs again.
    // An unreadable status is not "stopped" (review round 3, Astra #26, 2026-12-14): on a full disk s6-supervise cannot
    // write its status file and the row can still run, so a stop by request with no status reads `unknown`.
    if f.user_stopped && !have {
        return ("unknown".into(), Some("stopped by request, but its s6 status cannot be read".into()));
    }
    if f.user_stopped && !st.up() {
        return ("stopped".into(), Some("stopped by request".into()));
    }
    if f.bo.policy == Policy::Failed {
        return ("failed".into(), f.bo.why.clone());
    }
    if matches!(f.bo.policy, Policy::Held(_)) && !st.up() {
        return ("held".into(), f.bo.why.clone());
    }
    if have && st.up() {
        if f.row.is_server() {
            if let Policy::Backoff { until } = f.bo.policy {
                if asleep(f.row, &st, f.bo, f.now) {
                    return ("backoff".into(), Some(format!("restart in {:.0}s — {}", (until - f.now) / 1000.0, f.bo.why.clone().unwrap_or_default())));
                }
            }
            return if is_ready(f.row, &st, f.bo, f.now) { ("running".into(), None) } else { ("starting".into(), None) };
        }
        return ("running".into(), None);
    }
    if f.user_stopped {
        return ("stopped".into(), Some("stopped by request".into()));
    }
    if f.row.is_timer() {
        return ("scheduled".into(), None);
    }
    if have && st.want_up {
        return ("backoff".into(), last_exit_why(f.bo));
    }
    match f.wait {
        Some(Wait::Blocked(why)) => return ("blocked".into(), Some(why.clone())),
        Some(Wait::Waiting(why)) => return ("waiting".into(), Some(why.clone())),
        None => {}
    }
    if f.row.on_demand() {
        return ("stopped".into(), Some("on demand".into()));
    }
    ("stopped".into(), None)
}

fn last_exit_why(bo: &Bo) -> Option<String> {
    bo.last_exit.as_ref().map(|e| match (&e.signal, e.code) {
        (Some(sig), _) => format!("last exit {sig}"),
        (None, Some(c)) => format!("last exit {c}"),
        _ => "last exit unknown".into(),
    })
}

/// The serializable view of one child (same keys as proto.mjs childView).
pub fn child_view(f: &Facts, adopted: bool, next_at: Option<f64>) -> Value {
    let (state, why) = child_state(f);
    let st = f.s6.unwrap_or_default();
    let pid = if st.up() { Some(st.pid) } else { None };
    obj(vec![
        ("id", s(&f.row.id)),
        ("kind", s(&f.row.kind)),
        ("tier", s(&f.row.tier)),
        ("state", s(&state)),
        ("why", opt_s(&why)),
        ("pid", pid.map_or(Null, n)),
        ("startTime", pid.and_then(crate::sys::start_time_us).map_or(Null, |t| s(&t.to_string()))),
        ("startedAt", if st.up() { opt_n(Some(st.stamp_unix_ms)) } else { Null }),
        ("adopted", Bool(adopted && st.up())),
        ("ready", Bool(is_ready(f.row, &st, f.bo, f.now))),
        ("nextAt", opt_n(next_at)),
        ("lastExit", f.bo.last_exit.as_ref().map_or(Null, super::state::LastExit::to_json)),
        ("failures", n(f.bo.failures.len() as f64)),
        ("userStopped", Bool(f.user_stopped)),
    ])
}

// ── the socket protocol (proto.mjs) ─────────────────────────────────────────────────────────────
pub const ID_VERBS: [&str; 4] = ["start", "stop", "restart", "ensure"];
pub const VERBS: [&str; 9] = ["status", "reload", "shutdown", "drain", "undrain", "start", "stop", "restart", "ensure"];

/// Verbs that change nothing. Every other verb (start, stop, restart, ensure, drain, undrain, reload, shutdown)
/// changes state, and `start` also lifts a hold the guard put on a row.
pub const READ_ONLY_VERBS: [&str; 1] = ["status"];

/// Who may talk to the control socket. The socket is 0600 and owned by the supervisor's uid, which every row of
/// the tree shares (`_boldsvc` in production), so the file mode cannot tell a row from the owner. The peer uid can:
/// `Control::allows` takes it from `getpeereid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Control {
    /// The supervisor's own uid.
    pub own_uid: u32,
    /// Production role (the supervisor runs as `_boldsvc`, or `BOLD_TEST_ROOT_ONLY` is set): only uid 0 may
    /// change anything. A personal tree (a developer's `bold` under their own login) has no other uid to fear,
    /// so its owner may also.
    pub root_only: bool,
}

/// macOS gives login accounts uids from 501 up; a hidden or role account (`_boldsvc` is picked in 200-400) is below.
pub const FIRST_LOGIN_UID: u32 = 501;

impl Control {
    /// `svc_uid`: the `--svc-uid` flag, the uid the tree's rows run as (the appliance passes `_boldsvc`'s). When it
    /// is the daemon's own uid, a row could reach this socket, so only root may change state. `forced`: the test hook.
    ///
    /// With no flag, a daemon that runs as a hidden account (uid 1-500) is also root-only: that is a role user whose
    /// plist predates the flag (a crash between the update's `current` flip and its plist rewrite), and failing closed
    /// costs it nothing (helperd is root). A daemon under a login account with no flag is a personal tree.
    pub fn detect(own_uid: u32, svc_uid: Option<u32>, forced: bool) -> Control {
        let hidden = svc_uid.is_none() && (1..FIRST_LOGIN_UID).contains(&own_uid);
        Control { own_uid, root_only: forced || svc_uid == Some(own_uid) || hidden }
    }

    /// May a peer with this uid (None: unknown) send this verb? Read-only verbs: anyone who could connect.
    pub fn allows(&self, verb: &str, peer: Option<u32>) -> bool {
        if READ_ONLY_VERBS.contains(&verb) {
            return true;
        }
        match peer {
            Some(0) => true,
            Some(u) => !self.root_only && u == self.own_uid,
            None => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub verb: String,
    pub id: Option<String>,
    pub timeout_s: f64,
    /// `restart` only (`"keepStopped": true`, `bold restart <id> --keep-stopped`): leave a row that is stopped by request
    /// stopped (an update rollback's restart; round-2 #11, 2026-12-14). Ignored by every other verb.
    pub keep_stopped: bool,
}

pub fn parse_request(line: &str) -> Result<Request, String> {
    let m = json::parse(line.trim()).map_err(|_| "not JSON".to_string())?;
    if m.as_obj().is_none() {
        return Err("not an object".into());
    }
    let verb = m.str_of("verb").unwrap_or_default();
    if !VERBS.contains(&verb.as_str()) {
        return Err(format!("unknown verb {}; one of {}", if verb.is_empty() { "undefined" } else { &verb }, VERBS.join("|")));
    }
    if ID_VERBS.contains(&verb.as_str()) {
        let id = m.str_of("id").unwrap_or_default();
        if !bold_proto::ident::id_ok(&id) {
            return Err(format!("{verb} needs a registry id"));
        }
        let t = m.num_of("timeoutS").filter(|t| *t > 0.0).unwrap_or(60.0);
        let keep_stopped = verb == "restart" && m.field("keepStopped").and_then(super::json::Value::as_bool) == Some(true);
        return Ok(Request { verb, id: Some(id), timeout_s: t, keep_stopped });
    }
    Ok(Request { verb, id: None, timeout_s: 60.0, keep_stopped: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{HoldBy, LastExit};

    fn up(ready: bool) -> Option<SvStatus> {
        Some(SvStatus { pid: 4242, want_up: true, ready, ..Default::default() })
    }
    fn down(want_up: bool) -> Option<SvStatus> {
        Some(SvStatus { pid: 0, want_up, ready: true, ..Default::default() })
    }
    fn st(row: &Row, s6: Option<SvStatus>, bo: &Bo, stopped: bool, wait: Option<&Wait>) -> String {
        child_state(&Facts { row, s6, bo, user_stopped: stopped, wait, now: 1000.0 }).0
    }
    fn probed() -> Row {
        let mut r = Row::test("mk", "server", "useful");
        r.ready = Some(crate::registry::Ready { port: 18701, http: None, host: "127.0.0.1".into(), timeout_s: 60.0, cmd: vec![], every_s: 30.0, env: vec![], cred: None });
        r
    }

    #[test]
    fn only_root_changes_state_in_the_production_role_and_status_is_open_to_all() {
        let prod = Control::detect(300, Some(300), false);
        assert!(prod.root_only);
        for v in VERBS {
            let ro = READ_ONLY_VERBS.contains(&v);
            // A row (uid 300, the socket owner) and a stranger: read-only verbs only.
            assert_eq!(prod.allows(v, Some(300)), ro, "{v} from _boldsvc");
            assert_eq!(prod.allows(v, Some(501)), ro, "{v} from another uid");
            assert_eq!(prod.allows(v, None), ro, "{v} from an unknown peer");
            assert!(prod.allows(v, Some(0)), "{v} from root");
        }
        // A personal tree: its owner may also change things; a stranger may not.
        let me = Control::detect(501, Some(300), false);
        assert!(!me.root_only);
        assert!(me.allows("start", Some(501)) && me.allows("start", Some(0)));
        assert!(!me.allows("start", Some(502)) && !me.allows("start", None));
        // The test hook forces the production rule on any uid (and never loosens it).
        assert!(Control::detect(501, None, true).root_only);
        assert!(!Control::detect(501, None, true).allows("shutdown", Some(501)));
        assert!(Control::detect(300, Some(300), true).root_only);
    }

    #[test]
    fn the_svc_uid_flag_decides_and_a_hidden_account_without_it_fails_closed() {
        // The flag names another uid than the daemon's: a personal tree, as before (the owner runs it).
        assert!(!Control::detect(501, Some(300), false).root_only);
        // No flag under a login account: a personal tree (a developer's `bold`, the workstation owner mode).
        let personal = Control::detect(501, None, false);
        assert!(!personal.root_only && personal.allows("stop", Some(501)));
        // No flag under a hidden account: root only. Control: the same uid with the flag pointing elsewhere is not.
        let role = Control::detect(300, None, false);
        assert!(role.root_only && !role.allows("stop", Some(300)) && role.allows("stop", Some(0)));
        assert!(!Control::detect(300, Some(301), false).root_only);
        // Root itself, with no flag: only root may change state either way (own uid is 0).
        assert!(Control::detect(0, None, false).allows("stop", Some(0)));
        assert!(!Control::detect(0, None, false).allows("stop", Some(501)));
        // The root tree's daemon (`co.boldos.rootsupd`, `--svc-uid 0`): root-only by flag, so even an owner-uid peer is refused.
        let root_tree = Control::detect(0, Some(0), false);
        assert!(root_tree.root_only && root_tree.allows("stop", Some(0)));
        assert!(!root_tree.allows("stop", Some(501)) && !root_tree.allows("start", Some(300)) && root_tree.allows("status", Some(501)));
    }

    #[test]
    fn server_states_from_s6_status() {
        let r = probed();
        let bo = Bo::default();
        assert_eq!(st(&r, up(true), &bo, false, None), "running");
        assert_eq!(st(&r, up(false), &bo, false, None), "starting", "up but its probe has not passed");
        let plain = Row::test("p", "server", "useful");
        assert_eq!(st(&plain, up(false), &bo, false, None), "running", "no probe: up is ready");
        assert_eq!(st(&r, down(true), &bo, false, None), "backoff", "wanted up, between runs");
        assert_eq!(st(&r, down(false), &bo, false, Some(&Wait::Waiting("load gate: x".into()))), "waiting");
        assert_eq!(st(&r, down(false), &bo, false, Some(&Wait::Blocked("launchd still has co.boldos.mk loaded".into()))), "blocked");
        assert_eq!(st(&r, down(false), &bo, true, None), "stopped");
    }

    #[test]
    fn failed_and_held_win_and_a_sleeping_run_script_is_backoff() {
        let r = probed();
        let failed = Bo { policy: Policy::Failed, why: Some("5 failures in 10 min".into()), ..Default::default() };
        assert_eq!(st(&r, down(false), &failed, false, None), "failed");
        let held = Bo { policy: Policy::Held(HoldBy::Record), ..Default::default() };
        assert_eq!(st(&r, down(false), &held, false, None), "held");
        let nb = Bo { policy: Policy::Backoff { until: 5000.0 }, why: Some("exit 1; attempt 2 of 5".into()), ..Default::default() };
        assert_eq!(st(&r, up(false), &nb, false, None), "backoff");
        assert_eq!(st(&r, up(true), &nb, false, None), "running", "once ready, the delay is history");
        // No probe: s6's up is the sleep until the delay is over (`now` is 1000).
        let plain = Row::test("p", "server", "useful");
        let over = Bo { policy: Policy::Backoff { until: 900.0 }, ..Default::default() };
        assert_eq!([&nb, &over].map(|bo| st(&plain, up(false), bo, false, None)), ["backoff", "running"]);
        assert_eq!([&nb, &over].map(|bo| is_ready(&plain, &up(false).unwrap(), bo, 1000.0)), [false, true], "a row `after` it waits too");
    }

    #[test]
    fn stop_by_request_wins_over_failed_and_held_unless_running() {
        let r = probed();
        let failed = Bo { policy: Policy::Failed, why: Some("5 failures in 10 min".into()), ..Default::default() };
        let held = Bo { policy: Policy::Held(HoldBy::Record), ..Default::default() };
        assert_eq!(st(&r, down(false), &failed, true, None), "stopped", "svc stop on a failed row: it read failed for good");
        assert_eq!(st(&r, down(false), &held, true, None), "stopped");
        // No status file: unknown, not stopped (review round 3, Astra #26, 2026-12-14; this line read "stopped").
        assert_eq!(st(&r, None, &failed, true, None), "unknown");
        assert_eq!(st(&r, None, &Bo::default(), true, None), "unknown");
        // Not stopped by request: still failed (negative control for the reorder).
        assert_eq!(st(&r, down(false), &failed, false, None), "failed");
    }

    #[test]
    fn a_stop_is_ok_only_when_the_row_is_seen_down() {
        // Review round 3, Astra #26 (2026-12-14): the reply was ok:true after the wait whatever the status said.
        assert_eq!(down_seen(down(false)), Down::Yes);
        assert_eq!(down_seen(up(true)), Down::Running(4242));
        let fin = Some(SvStatus { pid: 77, finishing: true, ..Default::default() });
        assert_eq!(down_seen(fin), Down::Running(77), "./finish still runs: not down yet");
        assert_eq!(down_seen(None), Down::Unknown, "an unreadable status is not down");
        let (ok, v, e) = stop_reply("x", Down::Yes, 20.0);
        assert!(ok && v == Bool(true) && e.is_none(), "negative control: a row seen down is ok");
        let (ok, v, e) = stop_reply("x", Down::Running(9), 20.0);
        assert!(!ok && v == Bool(false) && e.unwrap().contains("still runs (pid 9)"));
        let (ok, v, e) = stop_reply("x", Down::Unknown, 20.0);
        assert!(!ok && v == Null && e.unwrap().contains("unknown"));
    }

    #[test]
    fn timer_states() {
        let t = Row::test("wx", "timer", "useful");
        let bo = Bo { last_exit: Some(LastExit { code: Some(0), signal: None, at: 1.0 }), ..Default::default() };
        assert_eq!(st(&t, down(false), &bo, false, None), "scheduled");
        assert_eq!(st(&t, up(false), &bo, false, None), "running");
        assert_eq!(st(&t, down(false), &bo, true, None), "stopped");
    }

    #[test]
    fn parse_request_verbs_ids_and_junk() {
        assert_eq!(parse_request(r#"{"verb":"status"}"#).unwrap(), Request { verb: "status".into(), id: None, timeout_s: 60.0, keep_stopped: false });
        assert_eq!(parse_request(r#"{"verb":"start","id":"weather"}"#).unwrap().id.as_deref(), Some("weather"));
        assert_eq!(parse_request(r#"{"verb":"start","id":"weather","timeoutS":5}"#).unwrap().timeout_s, 5.0);
        assert_eq!(parse_request(r#"{"verb":"drain"}"#).unwrap(), Request { verb: "drain".into(), id: None, timeout_s: 60.0, keep_stopped: false });
        // keepStopped: only a restart carries it (round-2 #11).
        assert!(parse_request(r#"{"verb":"restart","id":"w","keepStopped":true}"#).unwrap().keep_stopped);
        assert!(!parse_request(r#"{"verb":"restart","id":"w"}"#).unwrap().keep_stopped);
        assert!(!parse_request(r#"{"verb":"start","id":"w","keepStopped":true}"#).unwrap().keep_stopped);
        assert!(parse_request(r#"{"verb":"start"}"#).is_err());
        assert!(parse_request(r#"{"verb":"start","id":"../etc"}"#).is_err());
        assert!(parse_request(r#"{"verb":"kickstart","id":"x"}"#).is_err());
        assert!(parse_request("nope").is_err());
    }
}
