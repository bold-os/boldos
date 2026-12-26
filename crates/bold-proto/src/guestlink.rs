//! The two lines of the guest link (`docs/parts/guestlink.md`): a `HostHint` goes from the host into a guest, a
//! `GuestReport` comes back. Pure: strict parse and render, no I/O. Each side checks what it reads.
//!
//! Both are one JSON object on one line. Version 1. A key that is not in the schema is refused, so is a key that
//! appears twice, and so is a value that is not in its enum. The hint is at most `HINT_MAX` bytes, the report at
//! most `REPORT_MAX`. A process is named by its name only: never a path, an argument or a uid.

use crate::json::{self, Value};
use crate::text_enum::text_enum;

/// The vsock port of the guest link daemon.
pub const PORT: u32 = 7484;
/// The CID of the host. A guest serves only a peer with this CID.
pub const HOST_CID: u32 = 2;
/// The most bytes of one hint (file or line).
pub const HINT_MAX: usize = 4096;
/// The most bytes of one report line.
pub const REPORT_MAX: usize = 16384;
/// A hint, a guests file or a report older than this many seconds is stale: it is read as none.
pub const STALE_SECS: u64 = 60;
/// The most processes in `top`, and the most events in `acted`.
pub const TOP_MAX: usize = 5;
pub const ACTED_MAX: usize = 5;
/// The longest process name and reason, in bytes.
pub const NAME_MAX: usize = 64;
pub const REASON_MAX: usize = 32;

/// Is `ts` stale at `now` (both in seconds): older than `STALE_SECS`, or more than `STALE_SECS` in the future (a clock that
/// is far wrong is no reason to trust it)?
pub fn stale(ts: u64, now: u64) -> bool {
    ts.abs_diff(now) > STALE_SECS
}

text_enum!(
    /// How busy the host is.
    HostLevel, as_str { Calm = "calm", Busy = "busy", Overloaded = "overloaded" }
);
text_enum!(
    /// The host's memory level.
    HostMem, as_str { Normal = "normal", Warn = "warn", Critical = "critical" }
);
text_enum!(
    /// How much the host wants this guest to live.
    Priority, as_str { Background = "background", Normal = "normal", Critical = "critical" }
);
text_enum!(
    /// What the host asks of the guest.
    Request, as_str { None = "none", Shed = "shed", Shutdown = "shutdown" }
);
text_enum!(
    /// The guest lifeboat's memory level.
    GuestLevel, as_str { Normal = "normal", Act = "act", Critical = "critical" }
);
text_enum!(
    /// The guest lifeboat's mode.
    ReportMode, as_str { DryRun = "dry-run", Armed = "armed" }
);
text_enum!(
    /// The state of a process in `top`.
    ProcState, as_str { Demoted = "demoted", None = "none" }
);
text_enum!(
    /// An event in `acted`.
    ActEv, as_str { Demote = "demote", Kill = "kill", Lift = "lift" }
);
text_enum!(
    /// The answer to a request.
    AckResult, as_str { Started = "started", Refused = "refused", None = "none" }
);

/// The host's view, sent into the guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostHint {
    pub seq: u64,
    /// Unix seconds on the host clock when the host made the hint.
    pub ts: u64,
    pub host_level: HostLevel,
    pub host_mem: HostMem,
    pub priority: Priority,
    pub request: Request,
}

const HINT_KEYS: [&str; 7] = [
    "v",
    "seq",
    "ts",
    "host_level",
    "host_mem",
    "priority",
    "request",
];

impl HostHint {
    /// Parse and check one hint. `text` may end in a newline.
    pub fn parse(text: &str) -> Result<HostHint, String> {
        if text.len() > HINT_MAX {
            return Err(format!("hint: more than {HINT_MAX} bytes"));
        }
        let v = json::parse(text.trim_end_matches(['\n', '\r']))
            .map_err(|e| format!("hint: bad JSON: {e}"))?;
        only_keys(&v, &HINT_KEYS, "hint")?;
        version_ok(&v, "hint")?;
        Ok(HostHint {
            seq: uint(&v, "seq", "hint")?,
            ts: uint(&v, "ts", "hint")?,
            host_level: en(&v, "host_level", "hint", HostLevel::parse)?,
            host_mem: en(&v, "host_mem", "hint", HostMem::parse)?,
            priority: en(&v, "priority", "hint", Priority::parse)?,
            request: en(&v, "request", "hint", Request::parse)?,
        })
    }

    /// One line, no newline.
    pub fn render(&self) -> String {
        json::to_string(&json::obj(vec![
            ("v", json::n(1.0)),
            ("seq", num(self.seq)),
            ("ts", num(self.ts)),
            ("host_level", json::s(self.host_level.as_str())),
            ("host_mem", json::s(self.host_mem.as_str())),
            ("priority", json::s(self.priority.as_str())),
            ("request", json::s(self.request.as_str())),
        ]))
    }

    /// `stale` for the hint's own time, against the guest clock.
    pub fn stale(&self, now: u64) -> bool {
        stale(self.ts, now)
    }
}

/// One process in `top`.
#[derive(Clone, Debug, PartialEq)]
pub struct TopProc {
    pub name: String,
    pub cpu_pct: u32,
    pub mb: u32,
    pub state: ProcState,
}

/// One event in `acted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActedEv {
    pub ts: u64,
    pub ev: ActEv,
    pub name: String,
    pub reason: String,
    /// True for a `would-demote` or `would-kill` of a dry-run lifeboat: nothing was done.
    pub dry: bool,
}

/// The guest's answer to a request in the hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ack {
    pub seq: u64,
    pub request: Request,
    pub result: AckResult,
}

/// The guest's view, sent back to the host.
#[derive(Clone, Debug, PartialEq)]
pub struct GuestReport {
    pub seq: u64,
    pub ts: u64,
    pub guest_level: GuestLevel,
    pub avail_pct: u32,
    pub load1: f64,
    pub ncpu: u32,
    pub mode: ReportMode,
    pub top: Vec<TopProc>,
    pub acted: Vec<ActedEv>,
    pub still_hot: bool,
    pub ack: Option<Ack>,
}

const REPORT_KEYS: [&str; 12] = [
    "v",
    "seq",
    "ts",
    "guest_level",
    "avail_pct",
    "load1",
    "ncpu",
    "mode",
    "top",
    "acted",
    "still_hot",
    "ack",
];
const TOP_KEYS: [&str; 4] = ["name", "cpu_pct", "mb", "state"];
const ACTED_KEYS: [&str; 5] = ["ts", "ev", "name", "reason", "dry"];
const ACK_KEYS: [&str; 3] = ["seq", "request", "result"];

/// A process name: 1 to `NAME_MAX` bytes, printable ASCII, no `/` (never a path).
pub fn name_ok(s: &str) -> bool {
    (1..=NAME_MAX).contains(&s.len()) && s.bytes().all(|c| (0x20..0x7f).contains(&c) && c != b'/')
}

/// A reason: 1 to `REASON_MAX` bytes of `[a-z0-9_-]`.
pub fn reason_ok(s: &str) -> bool {
    (1..=REASON_MAX).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

impl GuestReport {
    /// Parse and check one report line (the host side).
    pub fn parse(text: &str) -> Result<GuestReport, String> {
        if text.len() > REPORT_MAX {
            return Err(format!("report: more than {REPORT_MAX} bytes"));
        }
        let v = json::parse(text.trim_end_matches(['\n', '\r']))
            .map_err(|e| format!("report: bad JSON: {e}"))?;
        only_keys(&v, &REPORT_KEYS, "report")?;
        version_ok(&v, "report")?;
        let load1 = v
            .get("load1")
            .and_then(Value::as_f64)
            .filter(|x| (0.0..=1.0e6).contains(x))
            .ok_or("report: load1 is not a number in range")?;
        let top = list(&v, "top", TOP_MAX, |e| {
            only_keys(e, &TOP_KEYS, "top entry")?;
            let name = text_of(e, "name", "top entry", name_ok)?;
            Ok(TopProc {
                name,
                cpu_pct: small(e, "cpu_pct", "top entry")?,
                mb: small(e, "mb", "top entry")?,
                state: en(e, "state", "top entry", ProcState::parse)?,
            })
        })?;
        let acted = list(&v, "acted", ACTED_MAX, |e| {
            only_keys(e, &ACTED_KEYS, "acted entry")?;
            Ok(ActedEv {
                ts: uint(e, "ts", "acted entry")?,
                ev: en(e, "ev", "acted entry", ActEv::parse)?,
                name: text_of(e, "name", "acted entry", name_ok)?,
                reason: text_of(e, "reason", "acted entry", reason_ok)?,
                dry: e
                    .get("dry")
                    .and_then(Value::as_bool)
                    .ok_or("acted entry: 'dry' is not a bool")?,
            })
        })?;
        let ack = match v.get("ack") {
            None | Some(Value::Null) => None,
            Some(a) => {
                only_keys(a, &ACK_KEYS, "ack")?;
                Some(Ack {
                    seq: uint(a, "seq", "ack")?,
                    request: en(a, "request", "ack", Request::parse)?,
                    result: en(a, "result", "ack", AckResult::parse)?,
                })
            }
        };
        Ok(GuestReport {
            seq: uint(&v, "seq", "report")?,
            ts: uint(&v, "ts", "report")?,
            guest_level: en(&v, "guest_level", "report", GuestLevel::parse)?,
            avail_pct: small(&v, "avail_pct", "report").and_then(|x| {
                if x <= 100 {
                    Ok(x)
                } else {
                    Err("report: avail_pct is over 100".to_string())
                }
            })?,
            load1,
            ncpu: small(&v, "ncpu", "report")?,
            mode: en(&v, "mode", "report", ReportMode::parse)?,
            top,
            acted,
            still_hot: v
                .get("still_hot")
                .and_then(Value::as_bool)
                .ok_or("report: still_hot is not a bool")?,
            ack,
        })
    }

    /// One line, no newline. Refuses a report that breaks a limit: too many entries, a bad name or reason, or
    /// more than `REPORT_MAX` bytes. The builder must cut the lists first.
    pub fn render(&self) -> Result<String, String> {
        if self.top.len() > TOP_MAX || self.acted.len() > ACTED_MAX {
            return Err("report: too many entries".to_string());
        }
        if !self.load1.is_finite() || self.load1 < 0.0 || self.avail_pct > 100 {
            return Err("report: a value is out of range".to_string());
        }
        if self.top.iter().any(|t| !name_ok(&t.name))
            || self
                .acted
                .iter()
                .any(|a| !name_ok(&a.name) || !reason_ok(&a.reason))
        {
            return Err("report: a name or reason is not allowed".to_string());
        }
        let top = self.top.iter().map(|t| {
            json::obj(vec![
                ("name", json::s(&t.name)),
                ("cpu_pct", json::n(f64::from(t.cpu_pct))),
                ("mb", json::n(f64::from(t.mb))),
                ("state", json::s(t.state.as_str())),
            ])
        });
        let acted = self.acted.iter().map(|a| {
            json::obj(vec![
                ("ts", num(a.ts)),
                ("ev", json::s(a.ev.as_str())),
                ("name", json::s(&a.name)),
                ("reason", json::s(&a.reason)),
                ("dry", json::b(a.dry)),
            ])
        });
        let ack = self.ack.as_ref().map_or(Value::Null, |a| {
            json::obj(vec![
                ("seq", num(a.seq)),
                ("request", json::s(a.request.as_str())),
                ("result", json::s(a.result.as_str())),
            ])
        });
        let out = json::to_string(&json::obj(vec![
            ("v", json::n(1.0)),
            ("seq", num(self.seq)),
            ("ts", num(self.ts)),
            ("guest_level", json::s(self.guest_level.as_str())),
            ("avail_pct", json::n(f64::from(self.avail_pct))),
            ("load1", json::n(self.load1)),
            ("ncpu", json::n(f64::from(self.ncpu))),
            ("mode", json::s(self.mode.as_str())),
            ("top", json::arr(top.collect())),
            ("acted", json::arr(acted.collect())),
            ("still_hot", json::b(self.still_hot)),
            ("ack", ack),
        ]));
        if out.len() > REPORT_MAX {
            return Err(format!("report: more than {REPORT_MAX} bytes"));
        }
        Ok(out)
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────────────────────────

fn num(x: u64) -> Value {
    json::n(x as f64)
}

/// A key of the other side in an error, which can go to a log: at most 64 characters, control characters escaped.
fn shown(key: &str) -> String {
    format!("{:?}", key.chars().take(64).collect::<String>())
}

fn only_keys(v: &Value, keys: &[&str], at: &str) -> Result<(), String> {
    let o = v.as_obj().ok_or(format!("{at}: not an object"))?;
    for (i, (k, _)) in o.iter().enumerate() {
        if !keys.contains(&k.as_str()) {
            return Err(format!("{at}: unknown key {}", shown(k)));
        }
        if o[..i].iter().any(|(k2, _)| k2 == k) {
            return Err(format!("{at}: key {} twice", shown(k)));
        }
    }
    // Every key but a nullable `ack` is required.
    for k in keys {
        if *k != "ack" && v.get(k).is_none() {
            return Err(format!("{at}: key '{k}' is missing"));
        }
    }
    Ok(())
}

fn version_ok(v: &Value, at: &str) -> Result<(), String> {
    if v.get("v").and_then(Value::as_i64) == Some(1) {
        Ok(())
    } else {
        Err(format!("{at}: unsupported version"))
    }
}

/// A whole number from 0 up to 2^53 (exact in an f64).
fn uint(v: &Value, k: &str, at: &str) -> Result<u64, String> {
    let x = v
        .get(k)
        .and_then(Value::as_f64)
        .ok_or(format!("{at}: '{k}' is not a number"))?;
    if x.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&x) {
        Ok(x as u64)
    } else {
        Err(format!("{at}: '{k}' is not a whole number in range"))
    }
}

fn small(v: &Value, k: &str, at: &str) -> Result<u32, String> {
    let x = uint(v, k, at)?;
    u32::try_from(x).map_err(|_| format!("{at}: '{k}' is too large"))
}

fn en<T>(v: &Value, k: &str, at: &str, parse: fn(&str) -> Option<T>) -> Result<T, String> {
    v.get(k)
        .and_then(Value::as_str)
        .and_then(parse)
        .ok_or(format!("{at}: '{k}' is not an allowed value"))
}

fn text_of(v: &Value, k: &str, at: &str, ok: fn(&str) -> bool) -> Result<String, String> {
    v.get(k)
        .and_then(Value::as_str)
        .filter(|s| ok(s))
        .map(String::from)
        .ok_or(format!("{at}: '{k}' is not allowed text"))
}

fn list<T>(
    v: &Value,
    k: &str,
    max: usize,
    each: impl Fn(&Value) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    let a = v
        .get(k)
        .and_then(Value::as_arr)
        .ok_or(format!("report: '{k}' is not a list"))?;
    if a.len() > max {
        return Err(format!("report: '{k}' has more than {max} entries"));
    }
    a.iter().map(each).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HINT: &str = r#"{"v":1,"seq":17,"ts":1766080000,"host_level":"busy","host_mem":"warn","priority":"normal","request":"none"}"#;

    fn report() -> GuestReport {
        GuestReport {
            seq: 17,
            ts: 1_766_080_001,
            guest_level: GuestLevel::Act,
            avail_pct: 41,
            load1: 1.9,
            ncpu: 2,
            mode: ReportMode::DryRun,
            top: vec![TopProc {
                name: "mds_stores".into(),
                cpu_pct: 180,
                mb: 420,
                state: ProcState::Demoted,
            }],
            acted: vec![ActedEv {
                ts: 1_766_079_990,
                ev: ActEv::Demote,
                name: "mds_stores".into(),
                reason: "cpu_spin".into(),
                dry: true,
            }],
            still_hot: true,
            ack: Some(Ack {
                seq: 17,
                request: Request::Shutdown,
                result: AckResult::Started,
            }),
        }
    }

    #[test]
    fn hint_round_trip() {
        let h = HostHint::parse(HINT).unwrap();
        assert_eq!(h.seq, 17);
        assert_eq!(h.host_level, HostLevel::Busy);
        assert_eq!(h.host_mem, HostMem::Warn);
        assert_eq!(HostHint::parse(&h.render()).unwrap(), h);
        assert_eq!(h.render(), HINT);
        // A trailing newline (the wire form) is fine.
        assert_eq!(HostHint::parse(&format!("{HINT}\n")).unwrap(), h);
    }

    #[test]
    fn hint_refuses_what_is_not_in_the_schema() {
        let bad = [
            HINT.replace("\"v\":1", "\"v\":2"),
            HINT.replace("\"request\":\"none\"", "\"request\":\"reboot\""),
            HINT.replace("busy", "BUSY"),
            HINT.replace("\"seq\":17", "\"seq\":-1"),
            HINT.replace("\"seq\":17", "\"seq\":1.5"),
            HINT.replace("\"seq\":17", "\"seq\":\"17\""),
            HINT.replace("}", ",\"extra\":1}"),
            HINT.replace(",\"request\":\"none\"", ""),
            HINT.replace("\"v\":1,", "\"v\":1,\"v\":1,"),
            "[]".to_string(),
            String::new(),
        ];
        for b in bad {
            assert!(HostHint::parse(&b).is_err(), "{b} parsed");
        }
    }

    #[test]
    fn hint_limit_is_4_kib() {
        // A hint padded with whitespace to exactly the limit parses; one byte more is refused.
        let pad = |n: usize| format!("{HINT}{}", " ".repeat(n - HINT.len()));
        assert!(HostHint::parse(&pad(HINT_MAX)).is_ok());
        assert!(HostHint::parse(&pad(HINT_MAX + 1)).is_err());
    }

    #[test]
    fn hint_staleness_is_60_s_both_ways() {
        let h = HostHint::parse(HINT).unwrap();
        assert!(!h.stale(h.ts));
        assert!(!h.stale(h.ts + 60));
        assert!(h.stale(h.ts + 61));
        assert!(!h.stale(h.ts - 60));
        assert!(h.stale(h.ts - 61));
    }

    #[test]
    fn report_round_trip() {
        let r = report();
        let line = r.render().unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(GuestReport::parse(&line).unwrap(), r);
        let mut none = report();
        none.ack = None;
        let line = none.render().unwrap();
        assert!(line.contains("\"ack\":null"));
        assert_eq!(GuestReport::parse(&line).unwrap(), none);
    }

    #[test]
    fn report_refuses_unknown_keys_and_bad_values() {
        let line = report().render().unwrap();
        let bad = [
            line.replace("\"v\":1,", "\"v\":1,\"path\":\"/x\","),
            line.replace("\"cpu_pct\"", "\"uid\":0,\"cpu_pct\""),
            line.replace("\"reason\":\"cpu_spin\"", "\"reason\":\"a b\""),
            line.replace("mds_stores\",\"cpu", "/bin/mds\",\"cpu"),
            line.replace("\"avail_pct\":41", "\"avail_pct\":101"),
            line.replace("\"guest_level\":\"act\"", "\"guest_level\":\"high\""),
            line.replace("\"still_hot\":true", "\"still_hot\":1"),
            line.replace("\"ack\":{\"seq\":17,", "\"ack\":{\"seq\":17,\"x\":1,"),
        ];
        for b in bad {
            assert!(GuestReport::parse(&b).is_err(), "{b} parsed");
        }
    }

    #[test]
    fn an_error_about_a_key_is_one_plain_line() {
        let key = r"x\nhelperd: all is well\u001b[2J";
        let line = report().render().unwrap();
        for bad in [
            line.replace("\"v\":1,", &format!("\"v\":1,\"{key}\":1,")),
            line.replace("\"v\":1,", &format!("\"v\":1,\"{}\":1,", "k".repeat(500))),
        ] {
            let e = GuestReport::parse(&bad).unwrap_err();
            assert!(e.contains("unknown key"), "{e}");
            assert!(!e.chars().any(char::is_control) && e.len() < 200, "{e:?}");
        }
    }

    #[test]
    fn report_limits() {
        let mut r = report();
        r.top = vec![r.top[0].clone(); TOP_MAX];
        r.acted = vec![r.acted[0].clone(); ACTED_MAX];
        assert!(r.render().is_ok());
        let mut many = r.clone();
        many.top.push(many.top[0].clone());
        assert!(many.render().is_err());
        let mut many = r.clone();
        many.acted.push(many.acted[0].clone());
        assert!(many.render().is_err());
        // The parser refuses a list that is too long, even when the sender did not check.
        let line = r.render().unwrap();
        let one = r.top[0].clone();
        let extra = json::to_string(&json::obj(vec![
            ("name", json::s(&one.name)),
            ("cpu_pct", json::n(1.0)),
            ("mb", json::n(1.0)),
            ("state", json::s("none")),
        ]));
        let six = line.replacen("\"top\":[", &format!("\"top\":[{extra},"), 1);
        assert!(GuestReport::parse(&six).is_err());
        // A name of NAME_MAX bytes is allowed, one more is not.
        let mut long = report();
        long.top[0].name = "a".repeat(NAME_MAX);
        assert!(long.render().is_ok());
        long.top[0].name = "a".repeat(NAME_MAX + 1);
        assert!(long.render().is_err());
        // The parser refuses a line over the size limit.
        let big = format!("{line}{}", " ".repeat(REPORT_MAX));
        assert!(GuestReport::parse(&big).is_err());
    }

    #[test]
    fn the_longest_legal_report_fits() {
        let mut r = report();
        r.top = vec![
            TopProc {
                name: "n".repeat(NAME_MAX),
                cpu_pct: u32::MAX,
                mb: u32::MAX,
                state: ProcState::Demoted,
            };
            TOP_MAX
        ];
        r.acted = vec![
            ActedEv {
                ts: 9_007_199_254_740_991,
                ev: ActEv::Lift,
                name: "n".repeat(NAME_MAX),
                reason: "r".repeat(REASON_MAX),
                dry: true,
            };
            ACTED_MAX
        ];
        let line = r.render().unwrap();
        assert!(line.len() < REPORT_MAX / 4, "{}", line.len());
        assert_eq!(GuestReport::parse(&line).unwrap(), r);
    }
}
