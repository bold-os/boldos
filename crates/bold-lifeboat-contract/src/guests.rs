//! `guests.json`: what the host knows about the macOS guests it runs (`docs/plans/2026-12-18-guest-lifeboat.md`,
//! section 3; `docs/parts/lifeboat.md`, "Guests"). helperd writes it, root-owned, in the lifeboat's state folder.
//! The lifeboat reads it with the same reader as the rules (`crate::strict`), at most 16 KiB.
//!
//! ```json
//! {"v":1,"ts":1766080001,"guests":[{"slot":"vm-2","app":"mes","priority":"critical","holder_pid":812,
//!  "holder_start":1766070000000000,"report":{"guest_level":"normal","still_hot":false,"ts":1766080001}}]}
//! ```
//!
//! The parser is strict: an unknown or repeated key at any level refuses the whole file. A report that is
//! stale (`bold_proto::guestlink::stale`), or that is in a stale file, is read as none. The holders and their priority do
//! not go stale: the reader checks that the holder is alive. A report never widens what the host does. It may only delay
//! or soften an action on its own guest, so a missing report means "no information", never "do not act".

use crate::strict::{only_keys, read_checked, uint, Refused};
use bold_proto::guestlink::{GuestLevel, Priority};
use bold_proto::json::{self, Value};
use std::path::Path;

/// The file name in the lifeboat's state folder.
pub const FILE: &str = "guests.json";
/// The longest file the lifeboat reads.
pub const MAX_LEN: u64 = 16 << 10;
/// Two macOS guests run at once. The cap leaves room for outside VMs that helperd also lists.
pub const MAX_GUESTS: usize = 8;
const MAX_NAME: usize = 64;

/// The part of the guest's last report that the host uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub guest_level: GuestLevel,
    pub still_hot: bool,
    /// When the guest made it (seconds since the epoch, the guest's clock).
    pub ts: u64,
}

/// The state of the clean shutdown that `boldos vm shutdown` asked for (`docs/parts/vm.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    /// Asked: the next hint carries it and no answer has come yet.
    Pending,
    /// The guest answered `started`.
    Started,
    /// The guest answered `refused`.
    Refused,
}

impl Shutdown {
    pub fn name(self) -> &'static str {
        match self {
            Shutdown::Pending => "pending",
            Shutdown::Started => "started",
            Shutdown::Refused => "refused",
        }
    }

    pub fn parse(s: &str) -> Option<Shutdown> {
        [Shutdown::Pending, Shutdown::Started, Shutdown::Refused]
            .into_iter()
            .find(|x| x.name() == s)
    }
}

/// One guest, as helperd saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guest {
    pub slot: String,
    /// The holder's app, or `None` for a VM that no app asked for (an outside VM). The file says `null`.
    pub app: Option<String>,
    pub priority: Priority,
    /// The slot holder: the `vm run` process that became the VM runner.
    pub holder_pid: u32,
    /// The holder's start time, in microseconds since the epoch (the unit of `bold_sys` process info).
    pub holder_start: u64,
    /// None: the guest did not answer, or helperd has no link for it.
    pub report: Option<Report>,
    /// The clean shutdown that was asked for, and the guest's answer. None: none asked. The lifeboat ignores it;
    /// `boldos vm` shows it.
    pub shutdown: Option<Shutdown>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guests {
    /// When helperd wrote the file (seconds since the epoch).
    pub ts: u64,
    pub guests: Vec<Guest>,
}

fn bad<T>(w: String) -> Result<T, Refused> {
    Err(Refused::Invalid(w))
}

fn name(v: Option<&Value>, what: &str) -> Result<String, Refused> {
    match v.and_then(Value::as_str) {
        Some(s)
            if !s.is_empty()
                && s.len() <= MAX_NAME
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.') =>
        {
            Ok(s.to_string())
        }
        _ => bad(format!("{what} is missing or not a short plain name")),
    }
}

/// 2^53: above it an f64 cannot hold every integer.
const MAX_INT: u64 = 1 << 53;

fn report(v: &Value) -> Result<Report, Refused> {
    only_keys(v, &["guest_level", "still_hot", "ts"], "report")?;
    let level = v.get("guest_level").and_then(Value::as_str);
    let Some(guest_level) = level.and_then(GuestLevel::parse) else {
        return bad("report.guest_level is not normal, act or critical".into());
    };
    let Some(still_hot) = v.get("still_hot").and_then(Value::as_bool) else {
        return bad("report.still_hot is missing or not a boolean".into());
    };
    Ok(Report {
        guest_level,
        still_hot,
        ts: uint(v.get("ts"), "report.ts", MAX_INT)?,
    })
}

/// `app`: a plain name, or null or missing for no app. The old spelling `"-"` also reads as no app.
fn opt_app(v: Option<&Value>) -> Result<Option<String>, Refused> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(x) if x.as_str() == Some("-") => Ok(None),
        other => name(other, "guest.app").map(Some),
    }
}

fn guest(v: &Value) -> Result<Guest, Refused> {
    only_keys(
        v,
        &[
            "slot",
            "app",
            "priority",
            "holder_pid",
            "holder_start",
            "report",
            "shutdown",
        ],
        "guest",
    )?;
    let priority = v.get("priority").and_then(Value::as_str);
    let Some(priority) = priority.and_then(Priority::parse) else {
        return bad("guest.priority is not background, normal or critical".into());
    };
    let holder_pid = u32::try_from(uint(
        v.get("holder_pid"),
        "guest.holder_pid",
        u32::MAX.into(),
    )?)
    .unwrap_or(u32::MAX);
    let report = match v.get("report") {
        None | Some(Value::Null) => None,
        Some(r) => Some(report(r)?),
    };
    let shutdown = match v.get("shutdown") {
        None | Some(Value::Null) => None,
        Some(x) => match x.as_str().and_then(Shutdown::parse) {
            None => return bad("guest.shutdown is not pending, started or refused".into()),
            sd => sd,
        },
    };
    Ok(Guest {
        slot: name(v.get("slot"), "guest.slot")?,
        app: opt_app(v.get("app"))?,
        priority,
        holder_pid,
        holder_start: uint(v.get("holder_start"), "guest.holder_start", MAX_INT)?,
        report,
        shutdown,
    })
}

/// Parse the text of a guests file. Strict: an unknown key, a wrong type or a value out of range refuses it all.
pub fn parse(text: &str) -> Result<Guests, Refused> {
    if text.len() as u64 > MAX_LEN {
        return bad("file is over 16 KiB".into());
    }
    let v = json::parse(text).map_err(|e| Refused::Invalid(format!("not JSON: {e}")))?;
    only_keys(&v, &["v", "ts", "guests"], "guests file")?;
    if v.get("v").and_then(Value::as_i64) != Some(1) {
        return bad("v is not 1".into());
    }
    let ts = uint(v.get("ts"), "ts", MAX_INT)?;
    let Some(list) = v.get("guests").and_then(Value::as_arr) else {
        return bad("guests is missing or not an array".into());
    };
    if list.len() > MAX_GUESTS {
        return bad(format!("more than {MAX_GUESTS} guests"));
    }
    let guests = list.iter().map(guest).collect::<Result<Vec<_>, _>>()?;
    Ok(Guests { ts, guests })
}

/// Render a file for helperd to write. `parse(&render(g)) == Ok(g)`.
pub fn render(g: &Guests) -> String {
    let list = g
        .guests
        .iter()
        .map(|x| {
            let rep = match &x.report {
                None => Value::Null,
                Some(r) => json::obj(vec![
                    ("guest_level", json::s(r.guest_level.as_str())),
                    ("still_hot", json::b(r.still_hot)),
                    ("ts", num(r.ts)),
                ]),
            };
            let mut fields = vec![
                ("slot", json::s(&x.slot)),
                ("app", x.app.as_deref().map_or(Value::Null, json::s)),
                ("priority", json::s(x.priority.as_str())),
                ("holder_pid", num(u64::from(x.holder_pid))),
                ("holder_start", num(x.holder_start)),
                ("report", rep),
            ];
            if let Some(s) = x.shutdown {
                fields.push(("shutdown", json::s(s.name())));
            }
            json::obj(fields)
        })
        .collect();
    json::to_string(&json::obj(vec![
        ("v", json::n(1)),
        ("ts", num(g.ts)),
        ("guests", json::arr(list)),
    ]))
}

/// A whole number below 2^53 as a JSON number (the cast is exact there).
fn num(n: u64) -> Value {
    Value::Num(n.min(MAX_INT) as f64)
}

/// Read with the strict reader's checks, and parse.
pub fn load(path: &Path, owner: u32) -> Result<Guests, Refused> {
    parse(&read_checked(path, owner, MAX_LEN)?.0)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const GOOD: &str = r#"{"v":1,"ts":1766080001,"guests":[{"slot":"vm-2","app":"mes","priority":"critical",
      "holder_pid":812,"holder_start":1766070000000000,
      "report":{"guest_level":"normal","still_hot":false,"ts":1766080001}},
      {"slot":"vm-1","app":"slab","priority":"background","holder_pid":9,"holder_start":5,"report":null}]}"#;

    #[test]
    fn the_design_example_parses() {
        let g = parse(GOOD).unwrap();
        assert_eq!(g.ts, 1_766_080_001);
        assert_eq!(g.guests.len(), 2);
        assert_eq!(g.guests[0].priority, Priority::Critical);
        assert_eq!(g.guests[0].holder_start, 1_766_070_000_000_000);
        let r = g.guests[0].report.unwrap();
        assert_eq!((r.guest_level, r.still_hot), (GuestLevel::Normal, false));
        assert_eq!(g.guests[1].report, None);
        // A missing "report" key is the same as null.
        let no_key = r#"{"v":1,"ts":1,"guests":[{"slot":"vm-1","app":"a","priority":"normal","holder_pid":1,"holder_start":1}]}"#;
        assert_eq!(parse(no_key).unwrap().guests[0].report, None);
    }

    #[test]
    fn the_shutdown_state_is_optional_and_checked() {
        let with = GOOD.replacen(
            r#""holder_pid":9,"#,
            r#""shutdown":"pending","holder_pid":9,"#,
            1,
        );
        let g = parse(&with).unwrap();
        assert_eq!(g.guests[0].shutdown, None);
        assert_eq!(g.guests[1].shutdown, Some(Shutdown::Pending));
        assert_eq!(parse(&render(&g)).unwrap(), g);
        assert!(render(&g).contains(r#""shutdown":"pending""#));
        assert!(!render(&parse(GOOD).unwrap()).contains("shutdown"));
        assert!(parse(&with.replace("pending", "now")).is_err());
    }

    #[test]
    fn no_app_is_null_and_the_old_dash_still_reads() {
        let null = GOOD.replace(r#""app":"slab""#, r#""app":null"#);
        let g = parse(&null).unwrap();
        assert_eq!(g.guests[0].app.as_deref(), Some("mes"));
        assert_eq!(g.guests[1].app, None);
        assert!(render(&g).contains(r#""app":null"#));
        assert_eq!(parse(&render(&g)).unwrap(), g);
        // A missing key and the legacy "-" are the same as null.
        let dash = GOOD.replace(r#""app":"slab""#, r#""app":"-""#);
        assert_eq!(parse(&dash).unwrap().guests[1].app, None);
        let gone = GOOD.replace(r#""app":"slab","#, "");
        assert_eq!(parse(&gone).unwrap().guests[1].app, None);
        assert!(!render(&parse(&dash).unwrap()).contains(r#""app":"-""#));
    }

    #[test]
    fn render_then_parse_gives_the_same_value() {
        let g = parse(GOOD).unwrap();
        assert_eq!(parse(&render(&g)).unwrap(), g);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        let cases = [
            GOOD.replace(r#""v":1,"#, r#""v":1,"x":1,"#),
            GOOD.replace(r#""slot":"vm-2","#, r#""slot":"vm-2","extra":true,"#),
            GOOD.replace(r#""still_hot":false,"#, r#""still_hot":false,"cpu":1,"#),
            GOOD.replace(r#""v":1"#, r#""v":2"#),
            // A key twice: the reader would keep the first value.
            GOOD.replace(
                r#""ts":1766080001,"guests""#,
                r#""ts":1766080001,"ts":1,"guests""#,
            ),
            GOOD.replace(
                r#""still_hot":false,"#,
                r#""still_hot":false,"still_hot":true,"#,
            ),
            GOOD.replace("critical", "urgent"),
            GOOD.replace(r#""still_hot":false"#, r#""still_hot":"no""#),
            GOOD.replace(r#""holder_pid":812"#, r#""holder_pid":-1"#),
            GOOD.replace(r#""holder_pid":812"#, r#""holder_pid":5000000000"#),
            GOOD.replace(r#""app":"mes""#, r#""app":"a b""#),
            GOOD.replace(r#""app":"mes""#, r#""app":"""#),
            "[]".to_string(),
            "{".to_string(),
        ];
        for c in &cases {
            assert!(matches!(parse(c), Err(Refused::Invalid(_))), "{c}");
        }
        let many = format!(
            r#"{{"v":1,"ts":1,"guests":[{}]}}"#,
            [r#"{"slot":"a","app":"b","priority":"normal","holder_pid":1,"holder_start":1}"#;
                MAX_GUESTS + 1]
                .join(",")
        );
        assert!(parse(&many).is_err());
        // Negative control: the same list at the cap parses.
        let ok = many.replacen(
            r#"{"slot":"a","app":"b","priority":"normal","holder_pid":1,"holder_start":1},"#,
            "",
            1,
        );
        assert_eq!(parse(&ok).unwrap().guests.len(), MAX_GUESTS);
    }

    #[test]
    fn load_checks_the_owner_and_the_size_cap() {
        let d = std::env::temp_dir().join(format!("bold-guests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(FILE);
        let me = bold_sys::euid();
        assert_eq!(load(&f, me), Err(Refused::Absent));
        std::fs::write(&f, GOOD).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&f, me).is_ok());
        let unsafe_ = |owner| matches!(load(&f, owner), Err(Refused::Unsafe(_)));
        assert!(unsafe_(me.wrapping_add(1)), "wrong owner");
        std::fs::write(&f, format!("{GOOD}{}", " ".repeat(MAX_LEN as usize))).unwrap();
        assert!(unsafe_(me), "over the cap");
        let _ = std::fs::remove_dir_all(&d);
    }
}
