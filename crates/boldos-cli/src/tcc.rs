//! `boldos tcc` (`docs/parts/tcc.md`): the consent prompts (TCC) this Mac shows, which program each one is for, how long
//! it waited and how it was answered, the grants that changed, and the programs TCC refuses.
//!
//! - `tcc [--hours N]` (a CLI-local verb, so `boldos mcp` has it as a read tool) reads the watcher's folder as the caller.
//!   It writes nothing.
//! - `tcc run [--state D] [--backfill 6h]` is the watcher. A row of the root supervisor tree runs it (`modules/tcc`). It
//!   reads tccd's own log (`/usr/bin/log stream --style ndjson`, subsystem `com.apple.TCC`) and writes `D/events.jsonl`,
//!   `D/status.json` and `D/waiting.tsv`.
//!
//! How a prompt shows in the log (measured on macOS 26.6 and 27, 2026-12-20). tccd logs `REQUEST: … msgID=<id>` when a
//! program asks, then the service (`AUTHREQ_CTX`), who asks (`AUTHREQ_ATTRIBUTION`, `AUTHREQ_SUBJECT`), the answer
//! (`AUTHREQ_RESULT`) and `REPLY: … msgID=<id>`, all within a few milliseconds. A request that needs a person gets its
//! REPLY only when the person answers: on a test VM an Automation prompt waited two days, and its REPLY came in the
//! second "Don't Allow" was pressed. So a request that can ask a person (`Req::can_ask`) and has no REPLY after
//! `PROMPT_MS` is a prompt on the screen. tccd then
//! logs the stored answer as `[com.apple.TCC:events] Publishing <TCCDEvent: type=Create, service=…, identifier=…>`.
//! The watcher needs no Accessibility, Screen Recording or Full Disk Access: only the right to read the log (root).
//!
//! The log is the only input, so the watcher sees what tccd logs and nothing else: a prompt that opened before the
//! backfill window, or a REPLY the log dropped, is not seen (`docs/parts/tcc.md`, "Not seen").

use bold_proto::json::{self, arr, n, obj, s, Value};
use bold_proto::Envelope;
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// tccd's log: the two categories the watcher reads.
pub const PREDICATE: &str =
    r#"subsystem == "com.apple.TCC" AND (category == "access" OR category == "events")"#;
const LOG_BIN: &str = "/usr/bin/log";
/// A request that can ask a person and has no REPLY after this long is a prompt on the screen.
pub const PROMPT_MS: i64 = 5_000;
/// A REPLY at least this late was a person's answer, even when it came before `PROMPT_MS`.
pub const ANSWER_MS: i64 = 1_000;
/// After an answered prompt, the next result for the same service and program, within this long, is its decision.
const DECIDE_MS: i64 = 10 * 60_000;
/// A request that is not a prompt and never got its REPLY (a dropped log line) is forgotten after this long.
const LOST_MS: i64 = 10 * 60_000;
/// The function of a request that tccd may pass on to the other tccd.
const PASSED_ON: &str = "TCCAccessRequest";
/// At most this many open requests; past it the oldest that is not a prompt goes.
const OPEN_MAX: usize = 4096;
/// At most this many rows of the denied table; past it the row seen least recently goes.
const DENIED_MAX: usize = 128;
/// At the first start the log is read back this far, so a prompt that opened before the start is found.
pub const BACKFILL: &str = "6h";
pub const STATUS: &str = "status.json";
pub const EVENTS: &str = "events.jsonl";
pub const WAITING: &str = "waiting.tsv";
/// Events older than this many days go at the daily compaction ([`Store::keep_small`]), and the file stays under `EVENTS_MAX_BYTES`.
const KEEP_DAYS: i64 = 30;
const EVENTS_MAX_BYTES: usize = 4 << 20;
/// The status is written at least this often (a reader calls it fresh for `FRESH_S`).
const STATUS_EVERY_S: u64 = 30;
const FRESH_S: i64 = 90;

// ── one log line ──────────────────────────────────────────────────────────────────────────────────

/// A process as tccd names it in an attribution.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Proc {
    pub id: String,
    pub path: String,
    /// Set on the `responsible` process: the program TCC charges (launchd's program; an exec keeps it).
    pub responsible_path: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Request {
        msg: String,
        function: String,
        tccd_uid: i64,
    },
    Ctx {
        msg: String,
        service: String,
        preflight: bool,
    },
    Attribution {
        msg: String,
        responsible: Option<Proc>,
        requesting: Option<Proc>,
        accessing: Option<Proc>,
    },
    Subject {
        msg: String,
        subject: String,
    },
    Result {
        msg: String,
        value: i64,
        reason: i64,
    },
    Reply {
        msg: String,
    },
    /// `AUTHREQ_PROMPTING` (an info line: only a stream with `--info` has it): a prompt opens now.
    Prompting {
        msg: Option<String>,
        service: String,
        subject: String,
    },
    /// `CFUserNotification response: 0x1; service S and subject P` (an info line, macOS 27): the button code of an
    /// answered prompt. The codes are not documented; the watcher keeps the code and does not name it.
    Response {
        code: String,
        service: String,
        subject: String,
    },
    Change {
        kind: String,
        service: String,
        identifier: String,
    },
}

/// One line of `log stream|show --style ndjson`, cut to what the watcher reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub ts_ms: i64,
    /// The tccd that logged it: the system one (root) or a user's.
    pub tccd: i64,
    /// The line's identity, to drop the lines that the backfill and the stream both carry.
    pub ident: String,
    pub msg: Msg,
}

/// The value of `key=` in `text`: from after the `=` to the next `, ` or `}`; `None` when the key is not there. The key
/// must start the text or follow a space, `{` or `(`, so `pid=` never matches inside `sender_pid=`.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("{key}=");
    let mut from = 0;
    while let Some(i) = text[from..].find(&pat) {
        let at = from + i;
        let ok = at == 0 || matches!(text.as_bytes()[at - 1], b' ' | b'{' | b'(');
        if ok {
            let v = &text[at + pat.len()..];
            let end = v.find(", ").or_else(|| v.find('}')).unwrap_or(v.len());
            return Some(v[..end].trim_end_matches(','));
        }
        from = at + pat.len();
    }
    None
}

/// The `role={TCCDProcess: …}` part of an attribution.
fn proc_of(text: &str, role: &str) -> Option<Proc> {
    let pat = format!("{role}={{TCCDProcess: ");
    let start = text.find(&pat)? + pat.len();
    let seg = &text[start..];
    let seg = &seg[..seg.find('}').unwrap_or(seg.len())];
    // binary_path is the last field, so it runs to the end of the part (a path may hold ", ").
    let path = seg
        .find("binary_path=")
        .map(|i| seg[i + "binary_path=".len()..].to_string())
        .unwrap_or_default();
    let responsible_path = seg
        .find("responsible_path=")
        .map(|i| {
            let v = &seg[i + "responsible_path=".len()..];
            v[..v.find(", binary_path=").unwrap_or(v.len())].to_string()
        })
        .unwrap_or_default();
    Some(Proc {
        id: field(seg, "identifier").unwrap_or_default().to_string(),
        path,
        responsible_path,
    })
}

/// A message of tccd's, or `None` for every other line (the watcher reads seven kinds).
pub fn parse_msg(text: &str) -> Option<Msg> {
    let msg = || field(text, "msgID").map(str::to_string);
    if let Some(rest) = text.strip_prefix("REQUEST: ") {
        return Some(Msg::Request {
            msg: field(rest, "msgID")?.to_string(),
            function: field(rest, "function").unwrap_or_default().to_string(),
            tccd_uid: field(rest, "tccd_uid")
                .and_then(|v| v.parse().ok())
                .unwrap_or(-1),
        });
    }
    if text.starts_with("AUTHREQ_CTX: ") {
        return Some(Msg::Ctx {
            msg: msg()?,
            service: field(text, "service").unwrap_or_default().to_string(),
            preflight: field(text, "preflight") == Some("yes"),
        });
    }
    if text.starts_with("AUTHREQ_ATTRIBUTION: ") {
        return Some(Msg::Attribution {
            msg: msg()?,
            responsible: proc_of(text, "responsible"),
            requesting: proc_of(text, "requesting"),
            accessing: proc_of(text, "accessing"),
        });
    }
    if text.starts_with("AUTHREQ_SUBJECT: ") {
        let subject = text.split_once("subject=")?.1.trim_end();
        return Some(Msg::Subject {
            msg: msg()?,
            subject: subject.trim_end_matches(',').to_string(),
        });
    }
    if text.starts_with("AUTHREQ_RESULT: ") {
        return Some(Msg::Result {
            msg: msg()?,
            value: field(text, "authValue")?.parse().ok()?,
            reason: field(text, "authReason")?.parse().ok()?,
        });
    }
    if text.starts_with("AUTHREQ_PROMPTING: ") {
        let subject = text
            .split_once("subject=")
            .map_or("", |x| x.1)
            .trim_end()
            .trim_end_matches(',');
        let subject = subject
            .strip_prefix("Sub:{")
            .map_or(subject, |x| x.trim_end_matches('}'));
        return Some(Msg::Prompting {
            msg: msg(),
            service: field(text, "service").unwrap_or_default().to_string(),
            subject: subject.to_string(),
        });
    }
    if let Some(rest) = text.strip_prefix("CFUserNotification response: ") {
        let (code, rest) = rest.split_once("; service ")?;
        let (service, subject) = rest.split_once(" and subject ").unwrap_or((rest, ""));
        return Some(Msg::Response {
            code: code.to_string(),
            service: service.to_string(),
            subject: subject.trim_end().to_string(),
        });
    }
    if text.starts_with("REPLY: (") {
        return Some(Msg::Reply { msg: msg()? });
    }
    if let Some(rest) = text.strip_prefix("Publishing <TCCDEvent: ") {
        let ev = &rest[..rest.find('>').unwrap_or(rest.len())];
        return Some(Msg::Change {
            kind: field(ev, "type")?.to_string(),
            service: field(ev, "service").unwrap_or_default().to_string(),
            identifier: ev
                .find("identifier=")
                .filter(|&i| i == 0 || ev.as_bytes()[i - 1] == b' ')
                .map(|i| ev[i + "identifier=".len()..].to_string())
                .or_else(|| field(ev, "identifier").map(str::to_string))
                .unwrap_or_default(),
        });
    }
    None
}

/// One ndjson line of `log`, or `None` when it is not one of tccd's messages that the watcher reads.
pub fn parse_line(l: &str) -> Option<Line> {
    if !l.starts_with('{') {
        return None;
    }
    let v = json::parse(l).ok()?;
    let text = v.str_of("eventMessage")?;
    let msg = parse_msg(&text)?;
    let ts = v.str_of("timestamp")?;
    let tccd = v.num_of("processID").unwrap_or(0.0) as i64;
    let ident = format!(
        "{ts}|{tccd}|{}|{}",
        v.num_of("threadID").unwrap_or(0.0) as i64,
        text
    );
    Some(Line {
        ts_ms: bold_proto::time::parse(&ts)?,
        tccd,
        ident,
        msg,
    })
}

// ── names ─────────────────────────────────────────────────────────────────────────────────────────

/// The name System Settings shows for a TCC service, and the Privacy & Security pane that holds it.
pub fn service_name(service: &str) -> (String, &'static str) {
    let (name, pane) = match service {
        "kTCCServiceAccessibility" => ("Accessibility", "Accessibility"),
        "kTCCServicePostEvent" => ("Accessibility (send events)", "Accessibility"),
        "kTCCServiceListenEvent" => ("Input Monitoring", "Input Monitoring"),
        "kTCCServiceScreenCapture" => (
            "Screen & System Audio Recording",
            "Screen & System Audio Recording",
        ),
        "kTCCServiceAppleEvents" => ("Automation", "Automation"),
        "kTCCServiceSystemPolicyAllFiles" => ("Full Disk Access", "Full Disk Access"),
        "kTCCServiceSystemPolicyDesktopFolder" => ("Desktop folder", "Files & Folders"),
        "kTCCServiceSystemPolicyDocumentsFolder" => ("Documents folder", "Files & Folders"),
        "kTCCServiceSystemPolicyDownloadsFolder" => ("Downloads folder", "Files & Folders"),
        "kTCCServiceSystemPolicyNetworkVolumes" => ("Network volumes", "Files & Folders"),
        "kTCCServiceSystemPolicyRemovableVolumes" => ("Removable volumes", "Files & Folders"),
        "kTCCServiceSystemPolicyAppBundles" => ("App Management", "App Management"),
        "kTCCServiceSystemPolicyAppData" => ("Other apps' data", "App Management"),
        "kTCCServiceDeveloperTool" => ("Developer Tools", "Developer Tools"),
        "kTCCServiceCamera" => ("Camera", "Camera"),
        "kTCCServiceMicrophone" => ("Microphone", "Microphone"),
        "kTCCServiceAddressBook" => ("Contacts", "Contacts"),
        "kTCCServiceCalendar" => ("Calendars", "Calendars"),
        "kTCCServiceReminders" => ("Reminders", "Reminders"),
        "kTCCServicePhotos" => ("Photos", "Photos"),
        "kTCCServicePhotosAdd" => ("Photos (add only)", "Photos"),
        "kTCCServiceBluetoothAlways" => ("Bluetooth", "Bluetooth"),
        "kTCCServiceMediaLibrary" => ("Media & Apple Music", "Media & Apple Music"),
        "kTCCServiceSpeechRecognition" => ("Speech Recognition", "Speech Recognition"),
        "kTCCServiceFocusStatus" => ("Focus", "Focus"),
        "" => ("an unnamed service", ""),
        other => return (other.trim_start_matches("kTCCService").to_string(), ""),
    };
    (name.to_string(), pane)
}

/// `authValue` as a word (TCC: 0 denied, 1 unknown, 2 allowed, 3 limited).
pub fn value_word(v: i64) -> &'static str {
    match v {
        0 => "denied",
        2 => "allowed",
        3 => "limited",
        _ => "unknown",
    }
}

/// `authReason` as words: why TCC gave that answer. UNVERIFIED past 5: the numbers come from public write-ups of
/// tccd, not from Apple (`docs/parts/tcc.md`, "Reasons").
pub fn reason_word(r: i64) -> &'static str {
    match r {
        1 => "error",
        2 => "the person answered a prompt",
        3 => "the person set it",
        4 => "set by the system",
        5 => "service policy",
        6 => "MDM policy",
        7 => "override policy",
        8 => "no usage text",
        9 => "prompt timed out",
        10 => "preflight unknown",
        11 => "entitled",
        12 => "app type policy",
        _ => "other",
    }
}

/// A program that is part of macOS: an Apple bundle id, or a path under the sealed system folders. `/bin/sh` and the
/// other `/bin` and `/usr/bin` tools are not: a request from one is a wrapper charged for the program it runs.
pub fn is_system(subject: &str) -> bool {
    subject.starts_with("com.apple.")
        || ["/System/", "/usr/libexec/", "/usr/sbin/", "/sbin/"]
            .iter()
            .any(|p| subject.starts_with(p))
}

// ── the tracker ───────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
struct Req {
    at_ms: i64,
    function: String,
    tccd_uid: i64,
    service: String,
    preflight: bool,
    /// An AUTHREQ line of this request was seen.
    judged: bool,
    subject: String,
    responsible: Option<Proc>,
    requesting: Option<Proc>,
    accessing: Option<Proc>,
    /// The result and when it was logged.
    result: Option<(i64, i64, i64)>,
    prompted: bool,
}

impl Req {
    /// Can this request put a prompt on the screen? Not a preflight, and not a request that tccd only passes on to the
    /// other tccd: a `PASSED_ON` request with no AUTHREQ line at all. That one gets no REPLY line, so without this
    /// check it would wait for ever (macOS 26.2 to 27.3, 2026-12-22). One AUTHREQ line of any kind means this tccd
    /// judges it, so a lost `AUTHREQ_CTX` hides no prompt.
    fn can_ask(&self) -> bool {
        !self.preflight && (self.judged || self.function != PASSED_ON)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Denied {
    count: u64,
    last_ms: i64,
    reason: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counts {
    pub requests: u64,
    pub prompts: u64,
    pub answered: u64,
    pub decided: u64,
    pub changes: u64,
    pub abandoned: u64,
    pub lost: u64,
}

/// Pairs each REQUEST with its REPLY and turns the pairs into events. It reads the log's own times, so the backfill
/// and the stream go through the same code.
#[derive(Default)]
pub struct Tracker {
    open: BTreeMap<(i64, String), Req>,
    /// Answered prompts that wait for their decision: (service, subject, deadline, the prompt's key).
    awaiting: Vec<(String, String, i64, String)>,
    denied: BTreeMap<(String, String), Denied>,
    /// The events made since the caller last took them.
    pub out: Vec<Value>,
    pub counts: Counts,
}

fn proc_json(p: &Option<Proc>) -> Value {
    match p {
        Some(p) => obj(vec![
            ("id", s(&p.id)),
            ("path", s(&p.path)),
            ("responsible_path", s(&p.responsible_path)),
        ]),
        None => Value::Null,
    }
}

fn key_of(tccd: i64, msg: &str, r: &Req) -> String {
    format!("{tccd}/{msg}/{}", r.at_ms)
}

fn req_json(kind: &str, key: &str, r: &Req) -> Value {
    let (name, pane) = service_name(&r.service);
    obj(vec![
        ("kind", s(kind)),
        ("key", s(&format!("{kind}/{key}"))),
        ("asked", n(r.at_ms as f64)),
        ("service", s(&r.service)),
        ("name", s(&name)),
        ("pane", s(pane)),
        ("subject", s(&r.subject)),
        ("function", s(&r.function)),
        ("tccd", s(if r.tccd_uid == 0 { "system" } else { "user" })),
        ("responsible", proc_json(&r.responsible)),
        ("requesting", proc_json(&r.requesting)),
        ("accessing", proc_json(&r.accessing)),
    ])
}

impl Tracker {
    /// Read one line.
    pub fn feed(&mut self, l: &Line) {
        let at = |m: &str| (l.tccd, m.to_string());
        match &l.msg {
            Msg::Request {
                msg,
                function,
                tccd_uid,
            } => {
                self.counts.requests += 1;
                if self.open.len() >= OPEN_MAX {
                    let old = self
                        .open
                        .iter()
                        .filter(|(_, r)| !r.prompted)
                        .min_by_key(|(_, r)| r.at_ms)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = old {
                        self.open.remove(&k);
                        self.counts.lost += 1;
                    }
                }
                self.open.insert(
                    at(msg),
                    Req {
                        at_ms: l.ts_ms,
                        function: function.clone(),
                        tccd_uid: *tccd_uid,
                        ..Req::default()
                    },
                );
            }
            Msg::Ctx {
                msg,
                service,
                preflight,
            } => {
                if let Some(r) = self.open.get_mut(&at(msg)) {
                    r.judged = true;
                    r.service.clone_from(service);
                    r.preflight = *preflight;
                }
            }
            Msg::Attribution {
                msg,
                responsible,
                requesting,
                accessing,
            } => {
                if let Some(r) = self.open.get_mut(&at(msg)) {
                    r.judged = true;
                    r.responsible.clone_from(responsible);
                    r.requesting.clone_from(requesting);
                    r.accessing.clone_from(accessing);
                }
            }
            Msg::Subject { msg, subject } => {
                if let Some(r) = self.open.get_mut(&at(msg)) {
                    r.judged = true;
                    r.subject.clone_from(subject);
                }
            }
            Msg::Result { msg, value, reason } => {
                let Some(r) = self.open.get_mut(&at(msg)) else {
                    return;
                };
                r.judged = true;
                r.result = Some((*value, *reason, l.ts_ms));
                let (service, subject) = (r.service.clone(), r.subject.clone());
                let this = key_of(l.tccd, msg, r);
                if *value == 0 {
                    self.deny(&service, &subject, *reason, l.ts_ms);
                }
                self.decide(&service, &subject, *value, *reason, l.ts_ms, &this);
            }
            Msg::Prompting {
                msg,
                service,
                subject,
            } => {
                let Some(k) = msg.as_ref().map(|m| at(m)) else {
                    return;
                };
                if let Some(r) = self.open.get_mut(&k) {
                    if r.service.is_empty() {
                        r.service.clone_from(service);
                    }
                    if r.subject.is_empty() {
                        r.subject.clone_from(subject);
                    }
                }
                self.mark_prompt(&k);
            }
            Msg::Response {
                code,
                service,
                subject,
            } => {
                let (name, pane) = service_name(service);
                self.out.push(obj(vec![
                    ("kind", s("response")),
                    (
                        "key",
                        s(&format!("response/{}/{service}/{subject}", l.ts_ms)),
                    ),
                    ("at", n(l.ts_ms as f64)),
                    ("code", s(code)),
                    ("service", s(service)),
                    ("name", s(&name)),
                    ("pane", s(pane)),
                    ("subject", s(subject)),
                ]));
            }
            Msg::Reply { msg } => {
                let Some(r) = self.open.remove(&at(msg)) else {
                    return;
                };
                let waited = l.ts_ms - r.at_ms;
                if !(r.prompted || (r.can_ask() && waited >= ANSWER_MS)) {
                    return;
                }
                let key = key_of(l.tccd, msg, &r);
                let mut e = req_json("answered", &key, &r);
                e.set("at", n(l.ts_ms as f64));
                e.set("waited_s", n((waited as f64 / 1000.0).round()));
                // A result logged after the prompt opened is the person's answer; one from before it is not.
                if let Some((v, why, _)) = r.result.filter(|&(_, _, t)| t >= r.at_ms + ANSWER_MS) {
                    e.set("value", s(value_word(v)));
                    e.set("reason", s(reason_word(why)));
                } else {
                    self.awaiting.push((
                        r.service.clone(),
                        r.subject.clone(),
                        l.ts_ms + DECIDE_MS,
                        key,
                    ));
                }
                self.counts.answered += 1;
                self.out.push(e);
            }
            Msg::Change {
                kind,
                service,
                identifier,
            } => {
                let (name, pane) = service_name(service);
                self.counts.changes += 1;
                self.out.push(obj(vec![
                    ("kind", s("change")),
                    (
                        "key",
                        s(&format!("change/{}/{service}/{identifier}/{kind}", l.ts_ms)),
                    ),
                    ("at", n(l.ts_ms as f64)),
                    ("change", s(kind)),
                    ("service", s(service)),
                    ("name", s(&name)),
                    ("pane", s(pane)),
                    ("subject", s(identifier)),
                ]));
            }
        }
    }

    /// Mark an open request as a prompt, once.
    fn mark_prompt(&mut self, k: &(i64, String)) {
        let Some(r) = self.open.get_mut(k) else {
            return;
        };
        if r.prompted {
            return;
        }
        r.prompted = true;
        self.counts.prompts += 1;
        let e = req_json("prompt", &key_of(k.0, &k.1, r), r);
        self.out.push(e);
    }

    fn deny(&mut self, service: &str, subject: &str, reason: i64, at: i64) {
        let k = (service.to_string(), subject.to_string());
        if !self.denied.contains_key(&k) && self.denied.len() >= DENIED_MAX {
            if let Some(old) = self
                .denied
                .iter()
                .min_by_key(|(_, d)| d.last_ms)
                .map(|(k, _)| k.clone())
            {
                self.denied.remove(&old);
            }
        }
        let d = self.denied.entry(k).or_default();
        d.count += 1;
        d.last_ms = at;
        d.reason = reason;
    }

    /// The first result for an answered prompt's service and program, after it, is the person's decision.
    fn decide(
        &mut self,
        service: &str,
        subject: &str,
        value: i64,
        reason: i64,
        at: i64,
        this: &str,
    ) {
        self.awaiting.retain(|a| a.2 >= at);
        let Some(i) = self
            .awaiting
            .iter()
            .position(|a| a.0 == service && a.1 == subject && a.3 != this)
        else {
            return;
        };
        let (service, subject, _, key) = self.awaiting.remove(i);
        let (name, pane) = service_name(&service);
        self.counts.decided += 1;
        self.out.push(obj(vec![
            ("kind", s("decided")),
            ("key", s(&format!("decided/{key}"))),
            ("at", n(at as f64)),
            ("service", s(&service)),
            ("name", s(&name)),
            ("pane", s(pane)),
            ("subject", s(&subject)),
            ("value", s(value_word(value))),
            ("reason", s(reason_word(reason))),
        ]));
    }

    /// Mark the requests that can ask and have waited `PROMPT_MS` as prompts, forget lost ones, and drop the open requests of a
    /// tccd that is gone (`alive` says whether a pid still runs).
    pub fn tick(&mut self, now_ms: i64, alive: &dyn Fn(i64) -> bool) {
        let mut gone: BTreeMap<i64, bool> = BTreeMap::new();
        let mut drop = vec![];
        let mut due = vec![];
        for ((tccd, msg), r) in self.open.iter_mut() {
            let live = *gone.entry(*tccd).or_insert_with(|| alive(*tccd));
            if !live {
                if r.prompted {
                    let key = key_of(*tccd, msg, r);
                    let mut e = req_json("abandoned", &key, r);
                    e.set("at", n(now_ms as f64));
                    self.out.push(e);
                    self.counts.abandoned += 1;
                }
                drop.push((*tccd, msg.clone()));
                continue;
            }
            let age = now_ms - r.at_ms;
            if !r.prompted && age >= PROMPT_MS {
                if !r.can_ask() {
                    // Normal, not a lost line: it is only forgotten.
                    if age >= LOST_MS {
                        drop.push((*tccd, msg.clone()));
                    }
                    continue;
                }
                if r.result.is_some() {
                    // It was answered at once and only its REPLY is missing: a dropped line, not a prompt.
                    if age >= LOST_MS {
                        drop.push((*tccd, msg.clone()));
                        self.counts.lost += 1;
                    }
                    continue;
                }
                due.push((*tccd, msg.clone()));
            }
        }
        for k in drop {
            self.open.remove(&k);
        }
        for k in due {
            self.mark_prompt(&k);
        }
    }

    /// The prompts that wait now, oldest first.
    pub fn waiting(&self, now_ms: i64) -> Vec<Value> {
        let mut w: Vec<(i64, Value)> = self
            .open
            .iter()
            .filter(|(_, r)| r.prompted)
            .map(|((tccd, msg), r)| {
                let mut e = req_json("prompt", &key_of(*tccd, msg, r), r);
                e.set("age_s", n(((now_ms - r.at_ms) / 1000) as f64));
                (r.at_ms, e)
            })
            .collect();
        w.sort_by_key(|(t, _)| *t);
        w.into_iter().map(|(_, e)| e).collect()
    }

    /// The denied table, most refused first.
    pub fn denied_json(&self, top: usize) -> Value {
        let mut rows: Vec<_> = self.denied.iter().collect();
        rows.sort_by(|a, b| {
            b.1.count
                .cmp(&a.1.count)
                .then(b.1.last_ms.cmp(&a.1.last_ms))
        });
        arr(rows
            .into_iter()
            .take(top)
            .map(|((service, subject), d)| {
                obj(vec![
                    ("service", s(service)),
                    ("name", s(&service_name(service).0)),
                    ("subject", s(subject)),
                    ("system", json::b(is_system(subject))),
                    ("count", n(d.count as f64)),
                    ("last", n(d.last_ms as f64)),
                    ("reason", s(reason_word(d.reason))),
                ])
            })
            .collect())
    }

    /// How many programs that are not part of macOS TCC refused.
    pub fn denied_other(&self) -> usize {
        self.denied
            .keys()
            .filter(|(_, sub)| !is_system(sub))
            .count()
    }
}

// ── the watcher ───────────────────────────────────────────────────────────────────────────────────

/// The watcher's folder: `--state D`, else `BOLD_TCC_DIR`, else `/var/boldos-root/tcc` when it exists (the root tree's
/// folder), else under the home (a development tree).
pub fn state_dir(flag: Option<&str>) -> Result<PathBuf, String> {
    if let Some(d) = flag.filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    crate::dirs::module("BOLD_TCC_DIR", Some(bold_proto::paths::ROOT_DATA), "tcc")
        .ok_or_else(|| "HOME is not set".to_string())
}

/// Is `tcc.watch` on? Read from `decisions.json` in the state folder; not set or unreadable is off, the default.
fn watching() -> bool {
    let p = Path::new(bold_proto::paths::STATE).join("decisions.json");
    let Some(v) = std::fs::read_to_string(p)
        .ok()
        .and_then(|t| json::parse(&t).ok())
    else {
        return false;
    };
    v.get("prefs")
        .and_then(|m| m.str_of("tcc.watch"))
        .as_deref()
        == Some("on")
}

/// The event file, with the keys already in it (so a backfill after a restart writes no event twice).
pub struct Store {
    dir: PathBuf,
    seen: HashSet<String>,
    /// When the file was last compacted; 0 before the first time.
    compacted_ms: i64,
    /// The last append failed. It is tried again each second, and logged once.
    failing: bool,
}

impl Store {
    pub fn open(dir: &Path) -> Store {
        let seen = std::fs::read_to_string(dir.join(EVENTS))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| json::parse(l).ok())
            .filter_map(|v| v.str_of("key"))
            .collect();
        Store {
            dir: dir.to_path_buf(),
            seen,
            compacted_ms: 0,
            failing: false,
        }
    }

    /// Append the events not written before, and empty the list. When the write fails the events stay in the list for
    /// the next call.
    pub fn append(&mut self, events: &mut Vec<Value>) {
        let mut text = String::new();
        let mut new = HashSet::new();
        for e in events.iter() {
            let k = e.str_of("key").unwrap_or_default();
            if self.seen.contains(&k) || !new.insert(k) {
                continue;
            }
            text.push_str(&json::to_string(e));
            text.push('\n');
        }
        if !new.is_empty() {
            if let Err(e) = append_whole(&self.dir.join(EVENTS), text.as_bytes()) {
                if !self.failing {
                    bold_proto::logeln!("tcc: cannot append to {EVENTS}, trying again: {e}");
                }
                self.failing = true;
                return;
            }
            self.failing = false;
        }
        self.seen.extend(new);
        events.clear();
    }

    /// Compact the file when a day has passed since the last time. The watcher asks at each status, so a stream that
    /// lives for months does not stop it.
    fn keep_small(&mut self, now_ms: i64) {
        if now_ms - self.compacted_ms >= 86_400_000 {
            self.compact(now_ms);
            self.compacted_ms = now_ms;
        }
    }

    /// Keep the events of the last `KEEP_DAYS` days and at most `EVENTS_MAX_BYTES`, newest kept.
    fn compact(&self, now_ms: i64) {
        let p = self.dir.join(EVENTS);
        let Ok(text) = std::fs::read_to_string(&p) else {
            return;
        };
        let cut = now_ms - KEEP_DAYS * 86_400_000;
        let mut keep: Vec<&str> = text
            .lines()
            .filter(|l| {
                json::parse(l)
                    .ok()
                    .and_then(|v| v.num_of("at").or_else(|| v.num_of("asked")))
                    .is_some_and(|t| t as i64 >= cut)
            })
            .collect();
        let mut size: usize = keep.iter().map(|l| l.len() + 1).sum();
        while size > EVENTS_MAX_BYTES && !keep.is_empty() {
            size -= keep.remove(0).len() + 1;
        }
        let out: String = keep.iter().map(|l| format!("{l}\n")).collect();
        if out.len() != text.len() {
            let _ = bold_proto::fsx::write_atomic(&p, out.as_bytes(), 0o640, false);
        }
    }
}

/// Append all of `bytes`, or leave the file as it was: a part of a write would be written twice by the next try.
fn append_whole(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)?;
    let len = f.metadata()?.len();
    f.write_all(bytes).inspect_err(|_| {
        let _ = f.set_len(len);
    })
}

/// The status file, and `waiting.tsv` beside it: one line per waiting prompt (`<asked ms>\t<service name>\t<program>`),
/// for the module's sh verify, which parses no JSON arrays.
fn write_status(dir: &Path, t: &Tracker, now_ms: i64, stream: &str, since: i64, last: i64) {
    let waiting = t.waiting(now_ms);
    let c = &t.counts;
    let st = obj(vec![
        ("v", n(1)),
        ("ts", n(now_ms as f64)),
        (
            "mode",
            s(if nix::unistd::getuid().is_root() {
                "root"
            } else {
                "user"
            }),
        ),
        ("stream", s(stream)),
        ("since", n(since as f64)),
        ("last_line", n(last as f64)),
        ("waiting_n", n(waiting.len() as f64)),
        ("denied_other", n(t.denied_other() as f64)),
        (
            "counts",
            obj(vec![
                ("requests", n(c.requests as f64)),
                ("prompts", n(c.prompts as f64)),
                ("answered", n(c.answered as f64)),
                ("decided", n(c.decided as f64)),
                ("changes", n(c.changes as f64)),
                ("abandoned", n(c.abandoned as f64)),
                ("lost", n(c.lost as f64)),
            ]),
        ),
        ("waiting", arr(waiting.clone())),
        ("denied", t.denied_json(32)),
    ]);
    let clean = |x: String| x.replace(['\t', '\n'], " ");
    let tsv: String = waiting
        .iter()
        .map(|w| {
            format!(
                "{}\t{}\t{}\n",
                w.num_of("asked").unwrap_or(0.0) as i64,
                clean(w.str_of("name").unwrap_or_default()),
                clean(w.str_of("subject").unwrap_or_default())
            )
        })
        .collect();
    let a = bold_proto::fsx::write_atomic(&dir.join(WAITING), tsv.as_bytes(), 0o640, false);
    let b = bold_proto::fsx::write_atomic(
        &dir.join(STATUS),
        (json::to_string(&st) + "\n").as_bytes(),
        0o640,
        false,
    );
    if let Err(e) = a.and(b) {
        bold_proto::logeln!("tcc: cannot write the status in {}: {e}", dir.display());
    }
}

/// The `log` children that run now: the stream and the backfill (0: none). A stop kills them before the watcher exits:
/// they are not in a group of their own, and a `log stream` whose reader is gone does not exit by itself (measured
/// 2026-12-20: it outlived a TERMed watcher).
static KIDS: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];
const STREAM: usize = 0;
const SHOW: usize = 1;

fn kid(slot: usize, pid: u32) {
    KIDS[slot].store(i32::try_from(pid).unwrap_or(0), Ordering::SeqCst);
}

/// Block INT, TERM and HUP and read them on one thread (`sigwait`, no handler, as `sim.rs`). On a stop the thread
/// kills the `log` children and exits. The children inherit the blocked mask; they are only ever stopped with KILL.
fn catch_stops() -> bool {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal};
    let mut set = SigSet::empty();
    for sg in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        set.add(sg);
    }
    if nix::sys::signal::pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None).is_err() {
        return false;
    }
    std::thread::spawn(move || {
        if let Ok(sg) = set.wait() {
            for k in &KIDS {
                let pid = k.swap(0, Ordering::SeqCst);
                if pid > 0 {
                    let _ =
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), Signal::SIGKILL);
                }
            }
            bold_proto::logeln!("tcc: {sg}: stopped");
            std::process::exit(0);
        }
    });
    true
}

fn alive(pid: i64) -> bool {
    let Ok(p) = i32::try_from(pid) else {
        return false;
    };
    // EPERM means it runs as another user; only ESRCH means gone.
    !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(p), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

/// `log show` over the backfill window, as lines. None when the log could not be read (it is logged).
fn backfill(last: &str) -> Option<Vec<Line>> {
    let out = Command::new(LOG_BIN)
        .args([
            "show",
            "--style",
            "ndjson",
            "--last",
            last,
            "--predicate",
            PREDICATE,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .and_then(|c| {
            kid(SHOW, c.id());
            let o = c.wait_with_output();
            kid(SHOW, 0);
            o
        });
    match out {
        Ok(o) if o.status.success() => Some(
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(parse_line)
                .collect(),
        ),
        Ok(o) => {
            bold_proto::logeln!("tcc: log show failed: {}", o.status);
            None
        }
        Err(e) => {
            bold_proto::logeln!("tcc: log show failed: {e}");
            None
        }
    }
}

/// One watch: from the start, or from `tcc.watch on`, until it goes off. It outlives the stream, so a prompt that waits
/// is still known when a stream ends and the next one starts.
struct Watch {
    t: Tracker,
    since: i64,
    /// The time of the newest line read; None before the first.
    last: Option<i64>,
}

impl Watch {
    fn new() -> Watch {
        Watch {
            t: Tracker::default(),
            since: bold_proto::time::now_ms(),
            last: None,
        }
    }

    fn feed(&mut self, l: &Line) {
        self.t.feed(l);
        self.last = self.last.max(Some(l.ts_ms));
    }

    /// How far back the next stream's backfill reads: over the gap since the last line, or `first` with no line yet.
    fn window(&self, first: &str, now_ms: i64) -> String {
        match self.last {
            Some(last) => format!("{}m", ((now_ms - last) / 60_000).max(0) + 2),
            None => first.to_string(),
        }
    }

    /// Read the backfill: the lines after the last one read, and none from before the boot (`boot_ms`), whose tccd is
    /// gone although its pid may be in use again. With no backfill the gap is not known, so what waited is not either:
    /// the watch starts again from nothing.
    fn catch_up(&mut self, back: Option<&[Line]>, boot_ms: i64) {
        let Some(back) = back else {
            *self = Watch::new();
            return;
        };
        let from = self.last;
        for l in back {
            if l.ts_ms >= boot_ms && from.is_none_or(|last| l.ts_ms > last) {
                self.feed(l);
            }
        }
    }
}

/// `tcc run [--state D] [--backfill 6h]`: the watcher loop. It never exits on its own: a stream that ends is started
/// again with a short backfill over the gap.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let flag = |f: &str| {
        args.iter()
            .position(|a| a == f)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    let dir = match state_dir(flag("--state")) {
        Ok(d) => d,
        Err(m) => {
            let _ = writeln!(err, "boldos: {m}");
            return 70;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let _ = writeln!(err, "boldos: cannot make {}: {e}", dir.display());
        return 70;
    }
    let first = flag("--backfill").unwrap_or(BACKFILL);
    if !catch_stops() {
        let _ = writeln!(
            err,
            "boldos: cannot block the stop signals; a stop would leave its log child running"
        );
        return 70;
    }
    let _ = writeln!(out, "tcc: watching tccd's log; state {}", dir.display());
    let mut store = Store::open(&dir);
    let mut watch = Watch::new();
    let mut restarts = 0u32;
    loop {
        if !watching() {
            watch = Watch::new();
            store.keep_small(bold_proto::time::now_ms());
            write_status(
                &dir,
                &Tracker::default(),
                bold_proto::time::now_ms(),
                "off",
                0,
                0,
            );
            std::thread::sleep(Duration::from_secs(STATUS_EVERY_S));
            continue;
        }
        watch_once(&dir, &mut store, &mut watch, first);
        // The stream ended. The next one reads back over the gap; the wait before it is a little longer each time.
        restarts = restarts.saturating_add(1);
        let wait = 5u64.saturating_mul(u64::from(restarts.min(12)));
        bold_proto::logeln!("tcc: the log stream ended; starting it again in {wait} s");
        std::thread::sleep(Duration::from_secs(wait));
    }
}

/// One life of the stream: start it, read the backfill, then follow the stream until it ends or `tcc.watch` goes off.
fn watch_once(dir: &Path, store: &mut Store, w: &mut Watch, first: &str) {
    let started = bold_proto::time::now_ms();
    let child = Command::new(LOG_BIN)
        .args([
            "stream",
            "--info",
            "--style",
            "ndjson",
            "--predicate",
            PREDICATE,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            bold_proto::logeln!("tcc: cannot start log stream: {e}");
            return;
        }
    };
    kid(STREAM, child.id());
    let (tx, rx) = mpsc::channel::<String>();
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        if let Some(o) = stdout {
            for l in BufReader::new(o).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        }
    });
    // The backfill first. The stream started before it, so the two overlap: a stream line the backfill had is skipped.
    let back = backfill(&w.window(first, started));
    let boot_ms = bold_cpu::since_boot::boot_secs().map_or(0, |s| (s * 1000.0) as i64);
    w.catch_up(back.as_deref(), boot_ms);
    let mut overlap: HashSet<String> = back
        .into_iter()
        .flatten()
        .filter(|l| l.ts_ms >= started - 5_000)
        .map(|l| l.ident)
        .collect();
    let mut status_at = Instant::now() - Duration::from_secs(STATUS_EVERY_S);
    let mut dirty = true;
    loop {
        // Events that a failed append left are not new: they make no status due.
        let kept = w.t.out.len();
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(raw) => {
                if let Some(l) = parse_line(&raw) {
                    if overlap.is_empty() || !overlap.remove(&l.ident) {
                        w.feed(&l);
                        dirty = true;
                    }
                }
                // Keep reading while lines come fast; the tick below runs at least once a second of quiet.
                continue_after_burst(&rx, w, &mut overlap);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = bold_proto::time::now_ms();
        w.t.tick(now, &alive);
        if !w.t.out.is_empty() {
            dirty |= w.t.out.len() > kept;
            store.append(&mut w.t.out);
        }
        let due = status_at.elapsed() >= Duration::from_secs(STATUS_EVERY_S);
        if due || (dirty && status_at.elapsed() >= Duration::from_secs(1)) {
            write_status(dir, &w.t, now, "live", w.since, w.last.unwrap_or(0));
            store.keep_small(now);
            status_at = Instant::now();
            dirty = false;
        }
        if !watching() {
            break;
        }
    }
    kid(STREAM, 0);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    write_status(
        dir,
        &w.t,
        bold_proto::time::now_ms(),
        "restarting",
        w.since,
        w.last.unwrap_or(0),
    );
}

/// Read what is already queued (at most a few thousand lines), so a burst does not tick once a line.
fn continue_after_burst(rx: &mpsc::Receiver<String>, w: &mut Watch, overlap: &mut HashSet<String>) {
    for raw in rx.try_iter().take(4096) {
        if let Some(l) = parse_line(&raw) {
            if overlap.is_empty() || !overlap.remove(&l.ident) {
                w.feed(&l);
            }
        }
    }
}

// ── the reader (the verb) ─────────────────────────────────────────────────────────────────────────

/// The answer of the `tcc` verb (CLI and MCP). `args`: `hours` (the events of the last N hours; 24 by default).
pub fn read(args: &Value, now_ms: i64) -> Result<Envelope, String> {
    read_in(&state_dir(None)?, args, now_ms)
}

pub fn read_in(dir: &Path, args: &Value, now_ms: i64) -> Result<Envelope, String> {
    let hours = args
        .get("hours")
        .and_then(Value::as_i64)
        .unwrap_or(24)
        .max(1);
    let mut e = Envelope::new("tcc", true);
    let st = std::fs::read_to_string(dir.join(STATUS))
        .ok()
        .and_then(|t| json::parse(t.lines().next().unwrap_or("")).ok());
    let watcher = match &st {
        None => obj(vec![("state", s("absent"))]),
        Some(st) => {
            let age = st
                .num_of("ts")
                .map(|t| (now_ms - t as i64).div_euclid(1000));
            obj(vec![
                ("state", s(&st.str_of("stream").unwrap_or_default())),
                ("mode", s(&st.str_of("mode").unwrap_or_default())),
                ("age_s", age.map_or(Value::Null, |a| n(a as f64))),
                (
                    "fresh",
                    age.map_or(Value::Null, |a| json::b((0..=FRESH_S).contains(&a))),
                ),
                ("since", st.get("since").cloned().unwrap_or(Value::Null)),
                ("counts", st.get("counts").cloned().unwrap_or(Value::Null)),
            ])
        }
    };
    let cut = now_ms - hours * 3_600_000;
    let mut events: Vec<Value> = std::fs::read_to_string(dir.join(EVENTS))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| json::parse(l).ok())
        .filter(|v| {
            v.num_of("at")
                .or_else(|| v.num_of("asked"))
                .is_some_and(|t| t as i64 >= cut)
        })
        .collect();
    events.reverse();
    events.truncate(200);
    let waiting = st
        .as_ref()
        .and_then(|st| st.get("waiting").cloned())
        .unwrap_or_else(|| arr(vec![]));
    if waiting.as_arr().is_some_and(|w| !w.is_empty()) {
        e.next = vec![
            "answer the prompt at the Mac or over a screen share; the pane is named on each line"
                .into(),
        ];
    } else if st.is_none() {
        e.next = vec!["boldos verify tcc".to_string()];
    }
    e.data = Some(obj(vec![
        ("v", n(1)),
        ("state", s(&dir.to_string_lossy())),
        ("asked", obj(vec![("hours", n(hours as f64))])),
        ("watcher", watcher),
        ("waiting", waiting),
        ("events", arr(events)),
        (
            "denied",
            st.as_ref()
                .and_then(|st| st.get("denied").cloned())
                .unwrap_or_else(|| arr(vec![])),
        ),
    ]));
    Ok(e)
}

// ── the text view ─────────────────────────────────────────────────────────────────────────────────

/// `90` to `1 min 30 s`, `7500` to `2 h 5 min`, `200000` to `2 d 7 h`.
pub fn span(secs: i64) -> String {
    let x = secs.max(0);
    match x {
        0..=59 => format!("{x} s"),
        60..=3599 => format!("{} min", x / 60),
        3600..=86_399 => format!("{} h {} min", x / 3600, x % 3600 / 60),
        _ => format!("{} d {} h", x / 86_400, x % 86_400 / 3600),
    }
}

fn who(e: &Value) -> String {
    let subject = e.str_of("subject").unwrap_or_default();
    let mut t = if subject.is_empty() {
        "a program".to_string()
    } else {
        subject.clone()
    };
    if let Some(r) = e.get("responsible").filter(|r| !matches!(r, Value::Null)) {
        let path = r.str_of("path").unwrap_or_default();
        if !path.is_empty() && path != subject {
            t.push_str(&format!(" (it runs {path})"));
        }
    }
    t
}

fn pane_of(e: &Value) -> String {
    match e.str_of("pane").unwrap_or_default().as_str() {
        "" => String::new(),
        p => format!("; System Settings › Privacy & Security › {p}"),
    }
}

/// The text of the `tcc` answer.
pub fn view(d: &Value) -> String {
    let now = bold_proto::time::now_ms();
    let mut t = String::new();
    let w = d.get("watcher").cloned().unwrap_or(Value::Null);
    let fresh = w.get("fresh").and_then(Value::as_bool) == Some(true);
    match w.str_of("state").as_deref() {
        Some("absent") | None => t.push_str(
            "Consent prompts (TCC): the watcher has not written yet (boldos verify tcc says why)\n",
        ),
        Some(state) => {
            t.push_str(&format!(
                "Consent prompts (TCC): the watcher is {}{} ({}), its status {} old\n",
                state,
                if fresh { "" } else { ", NOT fresh" },
                w.str_of("mode").unwrap_or_default(),
                span(w.num_of("age_s").unwrap_or(0.0) as i64)
            ));
        }
    }
    let waiting = d
        .field("waiting")
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default();
    if waiting.is_empty() {
        // Only a live stream with a fresh status can say no.
        t.push_str(if fresh && w.str_of("state").as_deref() == Some("live") {
            "\nNo consent prompt waits now.\n"
        } else {
            "\nIt is not known whether a prompt waits.\n"
        });
    } else {
        t.push_str(&format!("\nWaiting for a person ({}):\n", waiting.len()));
        for p in &waiting {
            t.push_str(&format!(
                "  {} waiting  {} asks for {}{}\n",
                span(p.num_of("age_s").unwrap_or(0.0) as i64),
                who(p),
                p.str_of("name").unwrap_or_default(),
                pane_of(p)
            ));
        }
    }
    let events = d
        .field("events")
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default();
    let hours = d
        .get("asked")
        .and_then(|a| a.num_of("hours"))
        .unwrap_or(24.0);
    t.push_str(&format!("\nThe last {hours:.0} h, newest first:\n"));
    if events.is_empty() {
        t.push_str("  nothing\n");
    }
    for e in events.iter().take(40) {
        let at = e.num_of("at").or_else(|| e.num_of("asked")).unwrap_or(0.0) as i64;
        let ago = span((now - at) / 1000);
        let name = e.str_of("name").unwrap_or_default();
        let line = match e.str_of("kind").as_deref() {
            Some("prompt") => format!("a prompt opened: {} asks for {name}", who(e)),
            Some("answered") => format!(
                "answered after {}: {} for {name}{}",
                span(e.num_of("waited_s").unwrap_or(0.0) as i64),
                who(e),
                e.str_of("value")
                    .map(|v| format!(", {v}"))
                    .unwrap_or_default()
            ),
            Some("decided") => format!(
                "the answer: {name} {} for {}",
                e.str_of("value").unwrap_or_default(),
                e.str_of("subject").unwrap_or_default()
            ),
            Some("change") => format!(
                "stored ({}): {name} for {}",
                e.str_of("change").unwrap_or_default(),
                e.str_of("subject").unwrap_or_default()
            ),
            Some("abandoned") => format!(
                "a prompt went away unanswered (tccd restarted): {} for {name}",
                who(e)
            ),
            _ => continue,
        };
        t.push_str(&format!("  {ago} ago  {line}\n"));
    }
    let denied = d
        .field("denied")
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default();
    let other: Vec<&Value> = denied
        .iter()
        .filter(|r| r.get("system").and_then(Value::as_bool) != Some(true))
        .collect();
    if !other.is_empty() {
        t.push_str("\nRefused since the watcher started (programs that are not part of macOS):\n");
        for r in other.iter().take(15) {
            t.push_str(&format!(
                "  {:>6}  {}  {} ({})\n",
                r.num_of("count").unwrap_or(0.0) as u64,
                r.str_of("subject").unwrap_or_default(),
                r.str_of("name").unwrap_or_default(),
                r.str_of("reason").unwrap_or_default()
            ));
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::time::parse as parse_ts;

    /// A log line as `log stream --style ndjson` prints it, cut to the fields the watcher reads.
    fn nd(ts: &str, pid: i64, msg: &str) -> String {
        json::to_string(&obj(vec![
            ("timestamp", s(ts)),
            ("processID", n(pid as f64)),
            ("threadID", n(7)),
            ("subsystem", s("com.apple.TCC")),
            ("category", s("access")),
            ("eventMessage", s(msg)),
        ]))
    }

    fn line(ts: &str, pid: i64, msg: &str) -> Line {
        parse_line(&nd(ts, pid, msg)).expect(msg)
    }

    const T0: &str = "2026-12-20 10:25:39.717000-0800";

    /// The lines of one request, as tccd logged them for a launchd job whose program is /bin/sh and that runs node.
    fn request(t: &mut Tracker, ts: &str, id: &str, service: &str) {
        t.feed(&line(ts, 194, &format!("REQUEST: tccd_uid=0, sender_pid=16030, sender_uid=501, sender_auid=501, function=TCCAccessRequest, msgID={id}")));
        t.feed(&line(ts, 194, &format!("AUTHREQ_CTX: msgID={id}, function=<private>, service={service}, preflight=no, query=1, client_dict=(null), daemon_dict=<private>")));
        t.feed(&line(ts, 194, &format!("AUTHREQ_ATTRIBUTION: msgID={id}, attribution={{responsible={{TCCDProcess: identifier=com.apple.sh, pid=17982, auid=501, euid=501, responsible_path=/bin/sh, binary_path=/opt/app/bin/node}}, requesting={{TCCDProcess: identifier=com.apple.osascript, pid=16030, auid=501, euid=501, binary_path=/usr/bin/osascript}}, }},")));
        t.feed(&line(
            ts,
            194,
            &format!("AUTHREQ_SUBJECT: msgID={id}, subject=/bin/sh,"),
        ));
    }

    #[test]
    fn the_messages_parse_as_tccd_logs_them() {
        let a = parse_msg("AUTHREQ_ATTRIBUTION: msgID=16030.1, attribution={responsible={TCCDProcess: identifier=com.apple.sh, pid=17982, auid=501, euid=501, responsible_path=/bin/sh, binary_path=/opt/app/bin/node}, requesting={TCCDProcess: identifier=com.apple.osascript, pid=16030, auid=501, euid=501, binary_path=/usr/bin/osascript}, },").unwrap();
        let Msg::Attribution {
            msg,
            responsible,
            requesting,
            accessing,
        } = a
        else {
            panic!("{a:?}")
        };
        assert_eq!(msg, "16030.1");
        let r = responsible.unwrap();
        assert_eq!(
            (r.id.as_str(), r.responsible_path.as_str(), r.path.as_str()),
            ("com.apple.sh", "/bin/sh", "/opt/app/bin/node")
        );
        assert_eq!(requesting.unwrap().path, "/usr/bin/osascript");
        assert_eq!(accessing, None);
        assert_eq!(
            parse_msg("REQUEST: tccd_uid=0, sender_pid=16030, sender_uid=501, sender_auid=501, function=TCCAccessRequest, msgID=16030.1"),
            Some(Msg::Request { msg: "16030.1".into(), function: "TCCAccessRequest".into(), tccd_uid: 0 })
        );
        assert_eq!(
            parse_msg("AUTHREQ_RESULT: msgID=16030.1, authValue=0, authReason=4, authVersion=1, desired_auth=0, error=(null),"),
            Some(Msg::Result { msg: "16030.1".into(), value: 0, reason: 4 })
        );
        assert_eq!(
            parse_msg("REPLY: (501) function=TCCAccessRequestIndirect, msgID=9450.3386"),
            Some(Msg::Reply {
                msg: "9450.3386".into()
            })
        );
        assert_eq!(
            parse_msg("Publishing <TCCDEvent: type=Create, service=kTCCServiceAppleEvents, identifier_type=Path, identifier=/bin/sh> to 3 subscribers: {\n    460 = x;\n}"),
            Some(Msg::Change { kind: "Create".into(), service: "kTCCServiceAppleEvents".into(), identifier: "/bin/sh".into() })
        );
        // A forwarded reply carries no msgID, and the other lines are not read.
        assert_eq!(parse_msg("REPLY: from=com.apple.tccd, reply: {\n\tXPCErrorDescription=\"Connection invalid\"\n}"), None);
        assert_eq!(
            parse_msg("Platform binary prompting is 'Deny' because: is Platform Binary"),
            None
        );
        // `pid=` must not match inside `sender_pid=`.
        assert_eq!(field("sender_pid=5, pid=6", "pid"), Some("6"));
    }

    #[test]
    fn the_info_lines_open_a_prompt_at_once_and_carry_the_button_code() {
        assert_eq!(
            parse_msg("CFUserNotification response: 0x1; service kTCCServiceSystemPolicyDesktopFolder and subject /opt/app/bin/python3"),
            Some(Msg::Response { code: "0x1".into(), service: "kTCCServiceSystemPolicyDesktopFolder".into(), subject: "/opt/app/bin/python3".into() })
        );
        let mut t = Tracker::default();
        request(
            &mut t,
            T0,
            "440.95",
            "kTCCServiceSystemPolicyDocumentsFolder",
        );
        t.feed(&line(T0, 194, "AUTHREQ_PROMPTING: msgID=440.95, service=kTCCServiceSystemPolicyDocumentsFolder, subject=Sub:{/bin/sh},"));
        assert_eq!(t.out.len(), 1, "no wait for PROMPT_MS");
        assert_eq!(t.out[0].str_of("name").as_deref(), Some("Documents folder"));
        t.tick(parse_ts(T0).unwrap() + PROMPT_MS, &|_| true);
        assert_eq!(t.out.len(), 1, "once");
        assert_eq!(t.counts.prompts, 1);
    }

    #[test]
    fn the_log_time_is_read_with_its_offset() {
        assert_eq!(parse_ts("1970-01-01 00:00:01.5-0000"), Some(1500));
        assert_eq!(
            parse_ts("2026-12-20 13:30:35.526048-0500"),
            parse_ts("2026-12-20 18:30:35.526048+0000")
        );
        assert_eq!(
            parse_ts("2026-12-20 18:30:35.526048+0000"),
            Some(1_797_791_435_526)
        );
        assert_eq!(parse_ts("not a time"), None);
    }

    #[test]
    fn a_request_answered_at_once_is_no_prompt_and_a_refusal_is_counted() {
        let mut t = Tracker::default();
        request(&mut t, T0, "16030.1", "kTCCServiceListenEvent");
        t.feed(&line(T0, 194, "AUTHREQ_RESULT: msgID=16030.1, authValue=0, authReason=4, authVersion=1, desired_auth=0, error=(null),"));
        t.feed(&line(
            T0,
            194,
            "REPLY: (0) function=TCCAccessRequest, msgID=16030.1",
        ));
        t.tick(parse_ts(T0).unwrap() + 60_000, &|_| true);
        assert!(t.out.is_empty(), "{:?}", t.out);
        assert_eq!(t.counts.requests, 1);
        assert_eq!(
            t.denied_other(),
            1,
            "/bin/sh is a wrapper, not part of macOS's own"
        );
        let d = t.denied_json(5);
        assert_eq!(
            d.as_arr().unwrap()[0].str_of("name").as_deref(),
            Some("Input Monitoring")
        );
        assert_eq!(
            d.as_arr().unwrap()[0].str_of("reason").as_deref(),
            Some("set by the system")
        );
    }

    #[test]
    fn a_request_with_no_reply_is_a_prompt_until_its_reply_comes_then_the_next_result_is_the_answer(
    ) {
        let mut t = Tracker::default();
        request(&mut t, T0, "9450.3386", "kTCCServiceAppleEvents");
        let t0 = parse_ts(T0).unwrap();
        t.tick(t0 + PROMPT_MS - 1, &|_| true);
        assert!(t.out.is_empty(), "not yet: {:?}", t.out);
        t.tick(t0 + PROMPT_MS, &|_| true);
        assert_eq!(t.out.len(), 1);
        assert_eq!(t.out[0].str_of("kind").as_deref(), Some("prompt"));
        assert_eq!(t.out[0].str_of("name").as_deref(), Some("Automation"));
        assert_eq!(t.out[0].str_of("pane").as_deref(), Some("Automation"));
        assert_eq!(t.out[0].str_of("subject").as_deref(), Some("/bin/sh"));
        t.out.clear();
        // Once only, and it waits.
        t.tick(t0 + 3_600_000, &|_| true);
        assert!(t.out.is_empty());
        let w = t.waiting(t0 + 3_600_000);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].num_of("age_s"), Some(3600.0));
        // Two days later the person answers.
        let later = "2026-12-22 10:25:40.251000-0800";
        t.feed(&line(
            later,
            194,
            "REPLY: (0) function=TCCAccessRequest, msgID=9450.3386",
        ));
        assert_eq!(t.out.len(), 1);
        assert_eq!(t.out[0].str_of("kind").as_deref(), Some("answered"));
        assert_eq!(t.out[0].num_of("waited_s"), Some(172_801.0));
        assert!(t.waiting(t0 + 3_600_000).is_empty());
        // The stored row, then the next request's result: the answer.
        t.feed(&Line { msg: parse_msg("Publishing <TCCDEvent: type=Create, service=kTCCServiceAppleEvents, identifier_type=Path, identifier=/bin/sh> to 3 subscribers").unwrap(), ..line(later, 438, "REPLY: (0) function=f, msgID=1.1") });
        request(&mut t, later, "16031.1", "kTCCServiceAppleEvents");
        t.feed(&line(later, 194, "AUTHREQ_RESULT: msgID=16031.1, authValue=0, authReason=2, authVersion=1, desired_auth=0, error=(null),"));
        let kinds: Vec<String> = t.out.iter().filter_map(|e| e.str_of("kind")).collect();
        assert_eq!(kinds, ["answered", "change", "decided"]);
        assert_eq!(t.out[2].str_of("value").as_deref(), Some("denied"));
        assert_eq!(
            t.out[2].str_of("reason").as_deref(),
            Some("the person answered a prompt")
        );
        assert_eq!(t.counts.prompts, 1);
        assert_eq!(t.counts.decided, 1);
    }

    #[test]
    fn a_prompt_still_waits_when_the_stream_starts_again() {
        let t0 = parse_ts(T0).unwrap();
        let lines = |ts: &str, id: &str| {
            let of = |m: String| line(ts, 194, &m);
            vec![
                of(format!("REQUEST: tccd_uid=0, sender_pid=16030, sender_uid=501, sender_auid=501, function=TCCAccessRequest, msgID={id}")),
                of(format!("AUTHREQ_SUBJECT: msgID={id}, subject=/bin/sh,")),
            ]
        };
        let mut w = Watch::new();
        assert_eq!(w.window("6h", t0), "6h");
        // The first backfill: a request of the boot before is left out, although its tccd's pid is in use again.
        let mut back = lines("2026-12-20 09:00:00.000000-0800", "1.1");
        back.extend(lines(T0, "2.1"));
        w.catch_up(Some(&back), t0 - 60_000);
        w.t.tick(t0 + PROMPT_MS, &|_| true);
        assert_eq!(w.t.waiting(t0 + PROMPT_MS).len(), 1);
        // The stream ends and the next one's short backfill has old lines again: the prompt waits, counted once.
        assert_eq!(w.window("6h", t0 + 30 * 60_000), "32m");
        w.catch_up(Some(&back[2..]), t0 - 60_000);
        w.t.tick(t0 + 30 * 60_000, &|_| true);
        assert_eq!(w.t.waiting(t0 + 30 * 60_000).len(), 1);
        assert_eq!((w.t.counts.requests, w.t.counts.prompts), (1, 1));
        // It was answered in the gap.
        let reply = line(
            "2026-12-20 10:57:00.000000-0800",
            194,
            "REPLY: (0) function=TCCAccessRequest, msgID=2.1",
        );
        w.catch_up(Some(&[reply]), t0 - 60_000);
        assert!(w.t.waiting(t0 + 40 * 60_000).is_empty());
        assert_eq!(w.t.counts.answered, 1);
        // A gap that could not be read: nothing is known, and the next backfill is the long one.
        w.catch_up(None, 0);
        assert_eq!(w.window("6h", t0), "6h");
    }

    #[test]
    fn a_prompt_of_a_tccd_that_is_gone_is_abandoned_and_a_lost_reply_is_forgotten() {
        let mut t = Tracker::default();
        request(&mut t, T0, "1.1", "kTCCServiceCamera");
        let t0 = parse_ts(T0).unwrap();
        t.tick(t0 + PROMPT_MS, &|_| true);
        t.out.clear();
        t.tick(t0 + PROMPT_MS + 1, &|pid| pid != 194);
        assert_eq!(t.out[0].str_of("kind").as_deref(), Some("abandoned"));
        assert!(t.waiting(t0).is_empty());
        // Answered at once, the REPLY line lost: forgotten, never a prompt.
        let mut t = Tracker::default();
        request(&mut t, T0, "2.1", "kTCCServiceCamera");
        t.feed(&line(T0, 194, "AUTHREQ_RESULT: msgID=2.1, authValue=2, authReason=3, authVersion=1, desired_auth=0, error=(null),"));
        t.tick(t0 + PROMPT_MS, &|_| true);
        assert!(t.waiting(t0 + PROMPT_MS).is_empty());
        t.tick(t0 + LOST_MS, &|_| true);
        assert!(t.out.is_empty(), "{:?}", t.out);
        assert!(t.open.is_empty());
        assert_eq!(t.counts.lost, 1);
    }

    #[test]
    fn only_a_request_that_can_ask_a_person_becomes_a_prompt() {
        // Two shapes that never get a REPLY and show nothing (four Macs, 2026-12-22: 59 to 150 a day each): a request
        // tccd passes on to the other tccd (no AUTHREQ line), and a preflight, which asks only whether it would prompt.
        let ask = "REQUEST: tccd_uid=501, sender_pid=700, sender_uid=501, sender_auid=501, function=TCCAccessRequest, msgID=";
        let mut t = Tracker::default();
        t.feed(&line(T0, 194, &format!("{ask}700.1")));
        t.feed(&line(T0, 194, &format!("{ask}700.2")));
        t.feed(&line(T0, 194, "AUTHREQ_CTX: msgID=700.2, function=<private>, service=kTCCServiceListenEvent, preflight=yes, query=1, client_dict=(null), daemon_dict=<private>"));
        let t0 = parse_ts(T0).unwrap();
        t.tick(t0 + PROMPT_MS, &|_| true);
        assert!(t.out.is_empty(), "{:?}", t.out);
        assert!(t.waiting(t0 + PROMPT_MS).is_empty());
        // A late REPLY is no person's answer either.
        t.feed(&line(
            "2026-12-20 10:25:49.717000-0800",
            194,
            "REPLY: (0) function=TCCAccessRequest, msgID=700.2",
        ));
        assert!(t.out.is_empty(), "{:?}", t.out);
        assert_eq!(t.counts.answered, 0);
        // Forgotten after LOST_MS, and not counted as a lost line: this is how tccd logs them.
        t.tick(t0 + LOST_MS, &|_| true);
        assert!(t.open.is_empty());
        assert_eq!((t.counts.prompts, t.counts.lost), (0, 0));
        // The controls, each a prompt after the same wait: a service and preflight=no; one AUTHREQ line with the
        // AUTHREQ_CTX lost; another function, which has no AUTHREQ_CTX and may show something.
        request(&mut t, T0, "700.3", "kTCCServiceCamera");
        t.feed(&line(T0, 194, &format!("{ask}700.4")));
        t.feed(&line(T0, 194, "AUTHREQ_ATTRIBUTION: msgID=700.4, attribution={requesting={TCCDProcess: identifier=com.apple.osascript, pid=700, auid=501, euid=501, binary_path=/usr/bin/osascript}, },"));
        t.feed(&line(T0, 194, "REQUEST: tccd_uid=501, sender_pid=700, sender_uid=501, sender_auid=501, function=TCCAccessLaunchDisclosurePromptIfNeeded, msgID=700.5"));
        t.tick(t0 + PROMPT_MS, &|_| true);
        assert_eq!(t.counts.prompts, 3);
    }

    #[test]
    fn the_store_writes_each_event_once_across_restarts_and_the_reader_shows_it() {
        let d = std::env::temp_dir().join(format!("bold-tcc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let now = bold_proto::time::now_ms();
        let asked = bold_proto::time::fmt_ts(now - 60_000);
        for _ in 0..2 {
            let mut store = Store::open(&d);
            let mut t = Tracker::default();
            request(&mut t, &asked, "5.1", "kTCCServiceAppleEvents");
            t.tick(now, &|_| true);
            store.append(&mut t.out);
            write_status(&d, &t, now, "live", now - 1000, now);
        }
        let text = std::fs::read_to_string(d.join(EVENTS)).unwrap();
        assert_eq!(text.lines().count(), 1, "one prompt, written once: {text}");
        let tsv = std::fs::read_to_string(d.join(WAITING)).unwrap();
        assert!(tsv.ends_with("\tAutomation\t/bin/sh\n"), "{tsv}");
        let e = read_in(&d, &obj(vec![("hours", n(1))]), now).unwrap();
        let data = e.data.unwrap();
        assert_eq!(
            data.field("waiting").and_then(Value::as_arr).map(Vec::len),
            Some(1)
        );
        assert_eq!(
            data.field("events").and_then(Value::as_arr).map(Vec::len),
            Some(1)
        );
        assert_eq!(e.next.len(), 1);
        let v = view(&data);
        assert!(v.contains("Waiting for a person (1):"), "{v}");
        assert!(v.contains("/bin/sh (it runs /opt/app/bin/node) asks for Automation; System Settings › Privacy & Security › Automation"), "{v}");
        // The compaction keeps a fresh event. It runs once a day in one life of the store, and then it cuts.
        let mut store = Store::open(&d);
        let lines = || {
            let text = std::fs::read_to_string(d.join(EVENTS)).unwrap();
            text.lines().count()
        };
        store.keep_small(now);
        assert_eq!(lines(), 1);
        let day = 86_400_000;
        let mut old = vec![obj(vec![("key", s("old")), ("at", n(0))])];
        store.append(&mut old);
        store.keep_small(now + day - 1);
        assert_eq!(lines(), 2, "not twice in one day");
        store.keep_small(now + day);
        assert_eq!(lines(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_event_stays_until_the_file_takes_it() {
        let d = std::env::temp_dir().join(format!("bold-tcc-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // A folder in the place of the file: the append fails.
        std::fs::create_dir_all(d.join(EVENTS)).unwrap();
        let mut store = Store::open(&d);
        let e = obj(vec![("key", s("a")), ("at", n(1))]);
        let mut events = vec![e.clone(), e.clone()];
        store.append(&mut events);
        std::fs::remove_dir(d.join(EVENTS)).unwrap();
        store.append(&mut events);
        let text = std::fs::read_to_string(d.join(EVENTS)).unwrap_or_default();
        assert_eq!(text, json::to_string(&e) + "\n", "written once");
        assert!(events.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_view_says_no_prompt_waits_only_from_a_live_and_fresh_status() {
        let v = |state: &str, fresh: bool| {
            view(&obj(vec![(
                "watcher",
                obj(vec![("state", s(state)), ("fresh", json::b(fresh))]),
            )]))
        };
        let (none, unknown) = (
            "\nNo consent prompt waits now.\n",
            "\nIt is not known whether a prompt waits.\n",
        );
        assert!(v("live", true).contains(none));
        for (state, fresh) in [
            ("live", false),
            ("off", true),
            ("restarting", true),
            ("absent", false),
        ] {
            let t = v(state, fresh);
            assert!(t.contains(unknown) && !t.contains(none), "{state}: {t}");
        }
    }

    #[test]
    fn the_spans_read_plainly() {
        assert_eq!(span(42), "42 s");
        assert_eq!(span(90), "1 min");
        assert_eq!(span(7500), "2 h 5 min");
        assert_eq!(span(200_000), "2 d 7 h");
    }
}
