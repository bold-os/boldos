//! The event envelope, `bold.event/1` (`docs/history/logging-design.md` section 3.1): one JSON object per line.
//! Step 1 holds the shape, the parse and the id rules. The writer comes in a later step; the CLI reads the files (`boldos-cli/src/reader.rs`).

use crate::json::{self, arr, b, n, obj, s, Value};
use crate::text_enum::text_enum;
use crate::WIRE_VERSION;

text_enum!(Src, name {
    Helperd = "helperd",
    Sup = "sup",
    Finish = "finish",
    Obs = "obs",
    ColReports = "col.reports",
    ColOslog = "col.oslog",
    User = "user",
    Install = "install",
});

text_enum!(Sev, name {
    Debug = "debug",
    Info = "info",
    Warn = "warn",
    Error = "error",
    Fatal = "fatal",
});

impl Sev {
    /// Rank for `min_sev`: debug 0 to fatal 4.
    pub fn rank(self) -> usize {
        self as usize
    }
}

/// The ids named in `docs/parts/logging.md`. The registry is closed: a writer may only use an id from it.
/// Later steps add ids here, each with its declared `data` keys.
pub const ID_REGISTRY: &[&str] = &[
    "verb.call",
    "txn.step",
    "log.lost",
    "log.dropped",
    "svc.exit",
    "svc.log.repeat",
    "os.daemon.restart",
    "os.daemon.runaway",
    "os.panic",
    "os.jetsam",
    "os.swap.high",
    "host.sample",
    "disk.floor",
    // The automatic cleanup (`autoclean.rs`); data: {decision: skip|run|delete|done, ...}.
    "disk.auto",
    // The daily disk report (`daily.rs`); data: {decision: done|failed|gave-way, summary}.
    "disk.daily",
    "user.mark",
    // helperd rebuilt the supervisor registry from its fragments; data: {result, rows, sources, reload} or {result, problems}.
    "registry.regen",
    "rootregistry.regen",
    // The same for the apps tree (`appsup.rs`, co.boldos.appsupd); the same data.
    "appsregistry.regen",
    // helperd installed the root or the apps supervisor on a box whose current release ships it and that had none; data:
    // {result: created|failed} (rootsup also: old-battery-retired).
    "rootsup.reconcile",
    "appsup.reconcile",
    // helperd could not confirm that the root tree stopped its rows before a bootout; data: {why, fallback} (the fallback turns charging on).
    "rootsup.shutdown",
    // The pkg scripts write one line per step to install.jsonl (src "install"); data: {step, state, ...}.
    "install.step",
    // The dead-man of a `lockout_risk` change (helperd, txn set): armed before the first side effect, data
    // {deadline, seconds, class}; confirmed by the starting class, data {class}; fired at the deadline or at
    // start, data {reason, by, outcome}.
    "txn.deadman.arm",
    "txn.deadman.confirm",
    "txn.deadman.fire",
    // The update path (helperd): each switch journal line, a feed check and a prune; data {step, state, ...}.
    "update.step",
    // A person stopped a row (`svc.stop`, or each row of an `app.stop`) while an update switch was open: recorded
    // as intent, so health accepts that row stopped (docs/contract.md, health-2); data {row, txn, verb, uid}.
    "update.soak_excuse",
    // helperd installed the lifeboat on a box whose current release ships it and that had none (the first update
    // from a release before 0.1.17 is switched by the old helperd); data {result: created|failed, rules_written, release}.
    "lifeboat.reconcile",
    // helperd made the lifeboat's swap reserve at the reconcile, or failed to (docs/parts/lifeboat.md); data {result: made|failed, path}.
    "lifeboat.reserve",
    // The CPU ledger noted a power hog, or one ended (docs/parts/cpu.md, "Power hogs"); helperd says it.
    "energy.hog",
    // The network row `boldos net run` (docs/parts/net.md): a state that held for three looks, or its end; and a repair (dry:
    // what it would do). helperd says both; data {at_ms}.
    "net.state",
    "net.repair",
    // The resource guard (docs/parts/guard.md). Supervisor (src sup), data {row, ...}: a row restarted over its
    // footprint cap {footprint_mb, cap_mb, procs}; a pressure level change {from, to}; a row shed for pressure
    // {level, footprint_mb} and back {started}; a row over its daily write budget {written_gb, budget_gb},
    // throttled, then stopped, and its budget reset at the next UTC day {throttled, stopped}.
    "guard.cap",
    "guard.pressure",
    "guard.shed",
    "guard.restore",
    "guard.write.throttle",
    "guard.write.stop",
    "guard.write.lift",
    // The causal write stop (docs/parts/guard.md): a pause test of a row whose inferred bytes are twice its budget
    // began {share_bytes_per_s, pause_s, gap_s}; one test finished {test, before_bytes_per_s, during_bytes_per_s,
    // share_bytes_per_s, passed}; the writer was outside the row, its inferred bytes were dropped {dropped_bytes, why,
    // inconclusive}; a row left frozen by a supervisor that died was thawed at the next start.
    "guard.write.pause",
    "guard.write.pause_test",
    "guard.write.outside",
    "guard.write.thaw",
    // The supervisor could not save state.json (an owner's stop would not survive a restart), data {error, stopped};
    // and the next save that works, data {was}. Emitted since 2026-12-14 but missing here until review round 3, so
    // the writer refused both (tests/ids_registered.rs now catches an emitted id that is not listed).
    "sup.persist.failed",
    "sup.persist.saved",
    // helperd wrote module receipts that a confirm owed (receipts-owed/<txn>.json), txn set; data {modules}.
    "txn.receipts",
    // The supervisor cut its disk ballast: `release` deletes supervisor.ballast at the critical band, `spend` cuts one 8 MB
    // piece (off keep.ballast first) for a save that hit ENOSPC {action, file, free_bytes, ballast_bytes, given_bytes,
    // kept_bytes, freed_bytes, pinned, late, save?}.
    "guard.ballast",
    // The supervisor's pcontrol ballast (docs/history/resource-guard-full.md, "The pcontrol ballast"): it died by SIGKILL (the
    // kernel's low-swap action), it exited another way or could not start, or it is back after a kill;
    // data {action: killed|exited|spawn_failed|back, pid, mb, free_mb, swap_used_mb, swap_total_mb, pressure}.
    "guard.pc_ballast",
    // The supervisor (src sup): a running row left the registry, was stopped and its whole process group
    // ended, data {row, pgid, members, reaped_after_release}.
    "row.remove",
    // helperd: the state volume crossed a free-space band {band, free, floor}; the reserve freed nothing when
    // released, so a snapshot pins it {bytes, released}; a download was refused below the floor {verb, free, floor}.
    "guard.disk",
    "guard.reserve",
    "guard.refuse",
    // helperd's supervisor watchdog (`supwatch.rs`): the supervisor was stopped or had no CPU time while its
    // status.json was stale {pid} (SIGCONT sent, or only reported inside the cooldown); it ran again after
    // SIGCONT; it did not, and launchd was asked to kickstart it {ok}.
    "guard.sup.wedged",
    "guard.sup.recovered",
    "guard.sup.kickstart",
    // helperd never wedging (docs/history/resource-guard-full.md, "helperd itself"): accept on the helper socket failed, and the
    // loop backs off {error, count, backoff_ms}; a thread could not be started (a connection answered busy, or the
    // probe thread) {what, error, count}. Both at most one per minute, `count` since the last.
    "guard.accept.error",
    "guard.thread.failed",
    // helperd thinned the local APFS snapshots below the disk floor because a reserve release freed nothing
    // (docs/history/resource-guard-full.md, "Local snapshots"); data {ok, why: released|pinned, bytes, before_mb, after_mb,
    // snapshots_before, snapshots_after}.
    "disk.snapshots_thinned",
];

/// Shape `<domain>.<object>[.<verb>]`: two or three lowercase segments. Never a pid, a path or a name.
pub fn id_shape_ok(id: &str) -> bool {
    let segs: Vec<&str> = id.split('.').collect();
    (2..=3).contains(&segs.len())
        && segs.iter().all(|g| {
            g.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && g.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

pub fn id_registered(id: &str) -> bool {
    ID_REGISTRY.contains(&id)
}

/// UTC, millisecond precision, trailing `Z`: `2026-12-08T22:02:37.118Z`.
pub fn ts_ok(t: &str) -> bool {
    let x = t.as_bytes();
    x.len() == 24
        && x[4] == b'-'
        && x[7] == b'-'
        && x[10] == b'T'
        && x[13] == b':'
        && x[16] == b':'
        && x[19] == b'.'
        && x[23] == b'Z'
        && x.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19 | 23) || c.is_ascii_digit())
}

pub const MSG_MAX: usize = 256;
pub const LINE_MAX: usize = 8 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub ts: String,
    pub obs: Option<String>,
    pub mono: i64,
    pub mono_est: Option<bool>,
    pub boot: String,
    pub src: Src,
    pub seq: i64,
    pub pid: i64,
    pub id: String,
    pub sev: Sev,
    pub msg: String,
    pub row: Option<String>,
    pub txn: Option<String>,
    pub data: Value,
    pub err: Option<Value>,
    pub reference: Option<Value>,
    pub dur_ms: Option<i64>,
    pub corrects: Option<String>,
    pub untrusted: Option<bool>,
    pub trunc: Option<Vec<String>>,
}

impl Event {
    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("v", n(WIRE_VERSION as f64)),
            ("ts", s(&self.ts)),
            ("mono", n(self.mono as f64)),
            ("boot", s(&self.boot)),
            ("src", s(self.src.name())),
            ("seq", n(self.seq as f64)),
            ("pid", n(self.pid as f64)),
            ("id", s(&self.id)),
            ("sev", s(self.sev.name())),
            ("msg", s(&self.msg)),
        ]);
        let mut put = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                o.set(k, v);
            }
        };
        put("obs", self.obs.as_deref().map(s));
        put("mono_est", self.mono_est.map(b));
        put("row", self.row.as_deref().map(s));
        put("txn", self.txn.as_deref().map(s));
        put("data", Some(self.data.clone()));
        put("err", self.err.clone());
        put("ref", self.reference.clone());
        put("dur_ms", self.dur_ms.map(|x| n(x as f64)));
        put("corrects", self.corrects.as_deref().map(s));
        put("untrusted", self.untrusted.map(b));
        put(
            "trunc",
            self.trunc
                .as_ref()
                .map(|t| arr(t.iter().map(|x| s(x)).collect())),
        );
        o
    }

    pub fn emit(&self) -> String {
        json::to_string(&self.to_json())
    }

    /// Parse one event line. Unknown fields are ignored (a minor version only adds fields).
    pub fn parse(line: &str) -> Result<Event, String> {
        Self::from_json(&json::parse(line)?)
    }

    pub fn from_json(v: &Value) -> Result<Event, String> {
        crate::check_wire(v, "event")?;
        let text = |k: &str| {
            v.str_of(k)
                .ok_or_else(|| format!("event: missing string '{k}'"))
        };
        let int = |k: &str| {
            v.get(k)
                .and_then(Value::as_i64)
                .ok_or_else(|| format!("event: missing int '{k}'"))
        };
        let ev = Event {
            ts: text("ts")?,
            obs: v.str_of("obs"),
            mono: int("mono")?,
            mono_est: v.field("mono_est").and_then(Value::as_bool),
            boot: text("boot")?,
            src: Src::parse(&text("src")?).ok_or("event: unknown src")?,
            seq: int("seq")?,
            pid: int("pid")?,
            id: text("id")?,
            sev: Sev::parse(&text("sev")?).ok_or("event: unknown sev")?,
            msg: text("msg")?,
            row: v.str_of("row"),
            txn: v.str_of("txn"),
            data: v.field("data").cloned().unwrap_or(obj(vec![])),
            err: v.field("err").cloned(),
            reference: v.field("ref").cloned(),
            dur_ms: v.field("dur_ms").and_then(Value::as_i64),
            corrects: v.str_of("corrects"),
            untrusted: v.field("untrusted").and_then(Value::as_bool),
            trunc: v.field("trunc").and_then(Value::as_arr).map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            }),
        };
        ev.validate()?;
        Ok(ev)
    }

    /// Shape rules. Whether the id is in the registry is a separate question (`id_registered`):
    /// a reader must still show an event written by a newer writer.
    pub fn validate(&self) -> Result<(), String> {
        if !ts_ok(&self.ts) {
            return Err("event: ts must be UTC with milliseconds and a trailing Z".to_string());
        }
        if !id_shape_ok(&self.id) {
            return Err(format!("event: id '{}' has the wrong shape", self.id));
        }
        if self.msg.len() > MSG_MAX || self.msg.contains('\n') {
            return Err("event: msg must be one line of at most 256 bytes".to_string());
        }
        if !matches!(self.data, Value::Obj(_)) {
            return Err("event: data must be an object".to_string());
        }
        Ok(())
    }
}

/// The last line of `boldos events --json` (`docs/history/logging-design.md` section 7.2). It tells a reader whether
/// the list is cut and which streams were readable, so "no events" is never taken for "nothing happened".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventsMeta {
    pub count: usize,
    pub truncated: bool,
    /// How many matching events the limit cut off.
    pub more: usize,
    pub next_cursor: Option<String>,
    pub bad_lines: usize,
    /// `(stream, state)`: `ok`, or `missing` when the stream has no directory.
    pub streams: Vec<(String, String)>,
}

impl EventsMeta {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("meta", n(1.0)),
            ("v", n(WIRE_VERSION as f64)),
            ("count", n(self.count as f64)),
            ("truncated", b(self.truncated)),
            ("more", n(self.more as f64)),
            ("next_cursor", json::opt_s(&self.next_cursor)),
            ("bad_lines", n(self.bad_lines as f64)),
            (
                "streams",
                Value::Obj(
                    self.streams
                        .iter()
                        .map(|(k, v)| (k.clone(), s(v)))
                        .collect(),
                ),
            ),
        ])
    }
}

/// A sample for tests and docs.
pub fn sample() -> Event {
    Event {
        ts: "2026-12-08T22:02:37.118Z".into(),
        obs: None,
        mono: 3_628_800_118,
        mono_est: None,
        boot: "8F3A21C0-5B7E-4C11-9D2A-0E6F1B2C3D4E".into(),
        src: Src::Helperd,
        seq: 48211,
        pid: 412,
        id: "os.daemon.restart".into(),
        sev: Sev::Warn,
        msg: "fseventsd restarted".into(),
        row: None,
        txn: Some("t-20261208T220231Z-os.daemon.restart-91c2".into()),
        data: obj(vec![
            ("daemon", s("fseventsd")),
            ("before_mb", n(17004.0)),
            ("after_mb", n(6.0)),
        ]),
        err: None,
        reference: None,
        dur_ms: Some(6210),
        corrects: None,
        untrusted: None,
        trunc: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names on the wire, in the order of the variants: `min_sev` compares by it and the schemas list it.
    #[test]
    fn the_wire_names_keep_their_order_and_read_back() {
        use crate::device::Mode;
        use crate::{AskWhere, Caller};
        macro_rules! names {
            ($t:ident, $f:ident, [$($v:ident = $n:literal),+]) => {
                assert_eq!($t::NAMES, [$($n),+]);
                $(assert_eq!($t::$v.$f(), $n);
                assert_eq!($t::parse($n), Some($t::$v));)+
                assert_eq!($t::parse("other"), None);
            };
        }
        names!(
            Src,
            name,
            [
                Helperd = "helperd",
                Sup = "sup",
                Finish = "finish",
                Obs = "obs",
                ColReports = "col.reports",
                ColOslog = "col.oslog",
                User = "user",
                Install = "install"
            ]
        );
        names!(
            Sev,
            name,
            [
                Debug = "debug",
                Info = "info",
                Warn = "warn",
                Error = "error",
                Fatal = "fatal"
            ]
        );
        names!(
            Caller,
            name,
            [Cli = "cli", Mcp = "mcp", Dashboard = "dashboard"]
        );
        names!(
            AskWhere,
            name,
            [
                OwnTerminal = "own_terminal",
                Dashboard = "dashboard",
                SystemSettings = "system_settings"
            ]
        );
        names!(
            Mode,
            as_str,
            [
                Wda = "wda",
                Bench = "bench",
                Inspector = "inspector",
                Capture = "capture"
            ]
        );
        assert_eq!([Sev::Debug.rank(), Sev::Fatal.rank()], [0, 4]);
    }

    #[test]
    fn event_round_trips_and_checks_shape() {
        let e = sample();
        assert_eq!(Event::parse(&e.emit()).unwrap(), e);
        assert!(id_registered("os.daemon.restart") && !id_registered("os.made.up"));
        assert!(
            id_shape_ok("verb.call")
                && !id_shape_ok("svc.pid.412x.y")
                && !id_shape_ok("Svc.x")
                && !id_shape_ok("solo")
        );
        let extra = e.emit().replacen("{", "{\"future\":1,", 1);
        assert!(Event::parse(&extra).is_ok(), "unknown fields are ignored");
        let bad_ts = e.emit().replace("22:02:37.118Z", "22:02:37Z");
        assert!(Event::parse(&bad_ts).is_err());
    }
}
