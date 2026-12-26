//! Test phones (`boldos device`, `docs/parts/devices.md`): the pure part. No I/O: the clock, the pid check and the
//! tool output are passed in, so the tests drive every rule with fake time and fake text.
//!
//! This is a port of an older test rig, from one phone to several.
//! Its rules were learned on a real phone and they carry over unchanged:
//!
//! - **Keep one runner alive, almost never start a new one.** On a phone with a passcode every new XCTest runner
//!   asks for the passcode ("Enter iPhone Passcode for XCTest", by design since iOS 15; appium#15898). A runner that
//!   stays up costs nothing more (tapwright#27). So a runner outlives its daemon, the next daemon adopts it, and no
//!   lease ever stops it.
//! - **Replace a runner only when its process is gone, or WDA was silent for 10 min** and 5 probes after a fresh port
//!   forward (`Health`).
//! - **Never probe WDA while its runner starts.** A request sent during the start hung every later request until
//!   the runner restarted (2026-11-07). Wait for the log line `testCaseDidStart` (`classify`).
//! - **A refused start is not retried in a loop.** Each retry raises the passcode prompt again (`REFUSED_RETRY_MS`).
//! - **A USB screen capture can drop the tunnel** and end the runner: a `capture` lease stops the probes.
//!
//! One holder per phone, in every mode. The mode tells the daemon what to stop doing for that phone during the lease:
//! `wda` drives the phone through WDA, `bench` is a performance run (no probes, served first), `inspector` is Web
//! Inspector, `capture` is a USB screen capture (no probes).

use crate::json::{self, arr, b, n, obj, opt_s, s, Value};
use crate::text_enum::text_enum;
use std::collections::HashSet;

pub mod personal;
use personal::Personal;

/// The only kind in v1. The field exists so an Android kind (adb, no runner) can come later.
pub const KIND_IOS_USB: &str = "ios-usb";
/// The default WDA port of an enrolled phone: the first free port from here.
pub const FIRST_PORT: u16 = 18110;
/// The runner's bundle id when `enroll` gives none: upstream WebDriverAgent's. BoldOS does not build or sign a runner.
pub const DEFAULT_RUNNER: &str = "com.facebook.WebDriverAgentRunner.xctrunner";
/// The port WDA listens on, on the phone (`iproxy <port>:8100`).
pub const WDA_PHONE_PORT: u16 = 8100;

// ── names and records ──────────────────────────────────────────────────────────────────────────

fn alnum_first(t: &str) -> bool {
    t.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

/// A phone's name: one word, `[a-z0-9-]{1,24}`, an letter or digit first, and not `any` (the selector word).
pub fn name_ok(t: &str) -> bool {
    (1..=24).contains(&t.len())
        && alnum_first(t)
        && t != "any"
        && t.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// A USB UDID as `idevice_id -l` prints it. It goes into argv, so it is letters, digits and `-`, never an option.
pub fn udid_ok(t: &str) -> bool {
    (8..=64).contains(&t.len())
        && alnum_first(t)
        && t.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

/// A bundle id: letters, digits, `.`, `-`, `_`, at most 155 bytes, never an option.
pub fn runner_ok(t: &str) -> bool {
    (1..=155).contains(&t.len())
        && alnum_first(t)
        && t.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

pub fn tag_ok(t: &str) -> bool {
    (1..=24).contains(&t.len())
        && alnum_first(t)
        && t.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

/// The signed runner file: an absolute path (never an option), at most 1024 bytes, no control characters.
pub fn ipa_ok(t: &str) -> bool {
    t.starts_with('/') && t.len() <= 1024 && !t.chars().any(char::is_control)
}

pub fn port_ok(p: u16) -> bool {
    p >= 1024
}

/// One enrolled phone, as `devices.json` holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub udid: String,
    pub kind: String,
    /// The loopback port of the WDA forward (`iproxy <port>:8100 -u <udid>`).
    pub wda_port: u16,
    /// The bundle id of the signed WDA runner (`.xctrunner`).
    pub runner: String,
    /// The signed runner, installed when the phone lacks it.
    pub ipa: Option<String>,
    /// The phone has a passcode, so every new runner costs a person at the phone. Only the words of the human step
    /// change; the rules are the same for every phone.
    pub passcode: bool,
    pub tags: Vec<String>,
    /// The owner's own phone (`personal.rs`). None: a test phone.
    pub personal: Option<Personal>,
}

impl Device {
    pub fn wda_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.wda_port)
    }

    /// The argv after the program name of the runner. WDA has no password, and by default the whole Wi-Fi network
    /// reaches its two ports. `USE_IP` keeps the control port on the phone's own loopback, which the USB forward
    /// reaches. It does not cover the port with the live screen (MJPEG, 9100). That one gets the control port's
    /// number, which is taken, so WDA goes on without it: nothing here uses it.
    pub fn runner_tail(&self) -> Vec<String> {
        let mut t = self.runner_tail_open();
        for e in [
            "USE_IP=127.0.0.1".to_string(),
            format!("MJPEG_SERVER_PORT={WDA_PHONE_PORT}"),
        ] {
            t.extend(["--env".to_string(), e]);
        }
        t
    }

    /// The argv of a runner from an older version, open to the network: `developer dvt xcuitest <runner> --udid
    /// <udid>`. Never started. A test phone's is still adopted, because a new one can cost a passcode.
    pub fn runner_tail_open(&self) -> Vec<String> {
        [
            "developer",
            "dvt",
            "xcuitest",
            &self.runner,
            "--udid",
            &self.udid,
        ]
        .iter()
        .map(|x| x.to_string())
        .collect()
    }

    /// The argv after `iproxy`: `<port>:8100 -u <udid>`.
    pub fn forward_tail(&self) -> Vec<String> {
        vec![
            format!("{}:{WDA_PHONE_PORT}", self.wda_port),
            "-u".to_string(),
            self.udid.clone(),
        ]
    }

    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("name", s(&self.name)),
            ("udid", s(&self.udid)),
            ("kind", s(&self.kind)),
            ("wda_port", n(self.wda_port)),
            ("runner", s(&self.runner)),
            ("ipa", opt_s(&self.ipa)),
            ("passcode", b(self.passcode)),
            ("tags", arr(self.tags.iter().map(|t| s(t)).collect())),
        ]);
        if let Some(p) = &self.personal {
            o.set("personal", p.to_json());
        }
        o
    }

    /// Read and check one record. Every field is checked: the record goes into argv.
    pub fn parse(v: &Value) -> Result<Device, String> {
        let name = v.str_of("name").ok_or("a device has no name")?;
        if !name_ok(&name) {
            return Err(format!(
                "'{name}' is not a device name (a-z, 0-9, -; 1 to 24 characters)"
            ));
        }
        let udid = v.str_of("udid").ok_or(format!("{name}: no udid"))?;
        if !udid_ok(&udid) {
            return Err(format!("{name}: '{udid}' is not a USB UDID"));
        }
        let kind = v.str_of("kind").unwrap_or_else(|| KIND_IOS_USB.to_string());
        if kind != KIND_IOS_USB {
            return Err(format!(
                "{name}: kind '{kind}' is not supported (only {KIND_IOS_USB})"
            ));
        }
        let port = v
            .num_of("wda_port")
            .filter(|p| p.fract() == 0.0 && (1024.0..=65535.0).contains(p))
            .ok_or(format!("{name}: wda_port must be 1024 to 65535"))? as u16;
        let runner = v
            .str_of("runner")
            .unwrap_or_else(|| DEFAULT_RUNNER.to_string());
        if !runner_ok(&runner) {
            return Err(format!("{name}: '{runner}' is not a bundle id"));
        }
        let ipa = v.str_of("ipa");
        if ipa.as_deref().is_some_and(|p| !ipa_ok(p)) {
            return Err(format!("{name}: the ipa must be an absolute path"));
        }
        let mut tags = Vec::new();
        for t in v
            .field("tags")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
        {
            let t = t
                .as_str()
                .filter(|t| tag_ok(t))
                .ok_or(format!("{name}: a tag is not a plain word"))?;
            if !tags.iter().any(|x| x == t) {
                tags.push(t.to_string());
            }
        }
        let personal = match v.field("personal") {
            Some(p) => Some(Personal::parse(p).map_err(|m| format!("{name}: {m}"))?),
            None => None,
        };
        Ok(Device {
            name,
            udid,
            kind,
            wda_port: port,
            runner,
            ipa,
            passcode: personal.is_some()
                || v.get("passcode").and_then(Value::as_bool).unwrap_or(false),
            tags,
            personal,
        })
    }
}

/// `<state>/devices.json`: `{"v":1,"devices":[...]}`. Only the daemon writes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    pub devices: Vec<Device>,
}

impl Registry {
    pub fn parse(text: &str) -> Result<Registry, String> {
        let v = json::parse(text.trim())?;
        crate::check_wire(&v, "devices.json")?;
        let mut r = Registry::default();
        for d in v
            .field("devices")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
        {
            r.add(Device::parse(d)?)?;
        }
        Ok(r)
    }

    pub fn to_json(&self) -> Value {
        obj(vec![
            ("v", n(crate::WIRE_VERSION as f64)),
            (
                "devices",
                arr(self.devices.iter().map(Device::to_json).collect()),
            ),
        ])
    }

    pub fn find(&self, name: &str) -> Option<&Device> {
        self.devices.iter().find(|d| d.name == name)
    }

    /// Name, UDID and port are each unique.
    pub fn check_new(&self, d: &Device) -> Result<(), String> {
        if let Some(o) = self.devices.iter().find(|o| o.name == d.name) {
            return Err(format!("the name '{}' is taken", o.name));
        }
        if let Some(o) = self.devices.iter().find(|o| o.udid == d.udid) {
            return Err(format!("that UDID is already enrolled as '{}'", o.name));
        }
        if let Some(o) = self.devices.iter().find(|o| o.wda_port == d.wda_port) {
            return Err(format!(
                "port {} is already the forward of '{}'",
                d.wda_port, o.name
            ));
        }
        Ok(())
    }

    pub fn add(&mut self, d: Device) -> Result<(), String> {
        self.check_new(&d)?;
        self.devices.push(d);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Option<Device> {
        let i = self.devices.iter().position(|d| d.name == name)?;
        Some(self.devices.remove(i))
    }

    /// The default ports to try, in order: from `FIRST_PORT`, none that an enrolled phone uses. The caller also
    /// skips a port something listens on.
    pub fn free_ports(&self) -> impl Iterator<Item = u16> + '_ {
        (FIRST_PORT..=u16::MAX).filter(|p| !self.devices.iter().any(|d| d.wda_port == *p))
    }
}

// ── the ladder ─────────────────────────────────────────────────────────────────────────────────

/// What a phone needs, in order. `status` gives each phone the first rung it fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rung {
    Unplugged,
    Unpaired,
    DevmodeOff,
    NoRunner,
    /// The runner started; no `testCaseDidStart` yet.
    Starting,
    /// The start was refused: the passcode prompt timed out, or UI Automation is off. Only a person can answer.
    Refused,
    /// The start found the developer service shut: a locked phone. Retried with the backoff, like `Waiting`.
    Locked,
    /// No runner now; the next start is due at a set time (the backoff).
    Waiting,
    /// `device down --force`: only `up` leaves it.
    Stopped,
    /// WDA answers `/status` with `ready: true`.
    Ready,
}

impl Rung {
    pub const ALL: [Rung; 10] = [
        Rung::Unplugged,
        Rung::Unpaired,
        Rung::DevmodeOff,
        Rung::NoRunner,
        Rung::Starting,
        Rung::Refused,
        Rung::Locked,
        Rung::Waiting,
        Rung::Stopped,
        Rung::Ready,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Rung::Unplugged => "unplugged",
            Rung::Unpaired => "unpaired",
            Rung::DevmodeOff => "devmode-off",
            Rung::NoRunner => "no-runner",
            Rung::Starting => "starting",
            Rung::Refused => "refused",
            Rung::Locked => "locked",
            Rung::Waiting => "waiting",
            Rung::Stopped => "stopped",
            Rung::Ready => "ready",
        }
    }

    pub fn parse(t: &str) -> Option<Rung> {
        Rung::ALL.into_iter().find(|r| r.as_str() == t)
    }

    /// A rung where a `wda` lease cannot be served until a person acts: a waiter whose phones are all in one is
    /// answered at once, not held for an hour.
    pub fn dead(self) -> bool {
        matches!(
            self,
            Rung::Unplugged
                | Rung::Unpaired
                | Rung::DevmodeOff
                | Rung::NoRunner
                | Rung::Refused
                | Rung::Locked
                | Rung::Stopped
        )
    }

    /// The one plain line for a person, for a rung that needs one.
    pub fn human(self, name: &str, passcode: bool) -> Option<String> {
        Some(match self {
            Rung::Unplugged => format!("Plug {name} into this Mac by USB."),
            Rung::Unpaired => format!("Unlock {name} and tap Trust."),
            Rung::DevmodeOff => format!(
                "On {name}: Settings \u{2192} Privacy & Security \u{2192} Developer Mode \u{2192} On, then restart and confirm."
            ),
            Rung::NoRunner => {
                format!("Install the signed WDA runner on {name} (or enroll with --ipa).")
            }
            Rung::Refused if passcode => format!(
                "Unlock {name}, run `boldos device up {name}`, and type the passcode at the XCTest prompt within 60 s."
            ),
            Rung::Refused => format!(
                "Turn on Settings \u{2192} Developer \u{2192} Enable UI Automation on {name}."
            ),
            Rung::Locked if passcode => format!(
                "Unlock {name}, run `boldos device up {name}`, and type the passcode at the XCTest prompt within 60 s."
            ),
            Rung::Locked => format!("Unlock {name}."),
            Rung::Stopped => format!("Run `boldos device up {name}`."),
            Rung::Starting | Rung::Waiting | Rung::Ready => return None,
        })
    }
}

/// The result of one ladder check. `Unknown` (the tool failed in a way that says nothing about the phone) never
/// blocks the next step: the start itself then tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    Pass,
    Fail,
    Unknown,
}

/// The first rung a phone fails before a start, or None. The checks are lazy and in order: a phone that is not
/// plugged in is never asked about its pairing. `NoRunner` with an enrolled `ipa` is not a stop: the daemon installs
/// the runner and goes on.
pub fn first_failed(
    plugged: impl FnOnce() -> bool,
    paired: impl FnOnce() -> Check,
    devmode: impl FnOnce() -> Check,
    installed: impl FnOnce() -> Check,
) -> Option<Rung> {
    if !plugged() {
        return Some(Rung::Unplugged);
    }
    if paired() == Check::Fail {
        return Some(Rung::Unpaired);
    }
    if devmode() == Check::Fail {
        return Some(Rung::DevmodeOff);
    }
    if installed() == Check::Fail {
        return Some(Rung::NoRunner);
    }
    None
}

/// Is `udid` one of the whitespace-separated words of `idevice_id -l`?
pub fn udid_listed(idevice_id_out: &str, udid: &str) -> bool {
    idevice_id_out.split_whitespace().any(|w| w == udid)
}

/// The UDIDs on USB that no enrolled phone has. They are listed by UDID only; nothing is done to them.
pub fn unenrolled(idevice_id_out: &str, reg: &Registry) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in idevice_id_out.lines() {
        let Some(u) = l.split_whitespace().next() else {
            continue;
        };
        if udid_ok(u) && !reg.devices.iter().any(|d| d.udid == u) && !out.iter().any(|x| x == u) {
            out.push(u.to_string());
        }
    }
    out
}

/// `ideviceinfo -u <udid> -k ProductVersion`: lockdown refuses an unpaired phone with `Invalid HostID`.
pub fn paired(exit_ok: bool, text: &str) -> Check {
    const NOT_PAIRED: [&str; 4] = [
        "Invalid HostID",
        "Pairing dialog",
        "User denied pairing",
        "not paired",
    ];
    if NOT_PAIRED.iter().any(|m| text.contains(m)) {
        Check::Fail
    } else if exit_ok && !text.trim().is_empty() {
        Check::Pass
    } else {
        Check::Unknown
    }
}

/// `idevicedevmodectl -u <udid> list` prints `enabled` or `disabled`.
pub fn devmode(text: &str) -> Check {
    let t = text.to_ascii_lowercase();
    if t.contains("disabled") {
        Check::Fail
    } else if t.contains("enabled") {
        Check::Pass
    } else {
        Check::Unknown
    }
}

/// `pymobiledevice3 apps list`: JSON that names the installed bundle ids.
pub fn installed(text: &str, runner: &str) -> Check {
    if text.contains(&format!("\"{runner}\"")) {
        Check::Pass
    } else if json::parse(text.trim()).is_ok() {
        Check::Fail
    } else {
        Check::Unknown
    }
}

// ── the runner log ─────────────────────────────────────────────────────────────────────────────

/// What the runner's log says happened, read from the bytes written since a start. The lines are
/// pymobiledevice3's (`developer dvt xcuitest`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerEvent {
    /// `testCaseDidStart`: WDA is running; its HTTP side answers a few seconds later.
    Started,
    /// `initializationForUITestingDidFailWithError`, about 60 s after the start: the passcode prompt timed out, or
    /// UI Automation is off (tapwright#27 logged the same line). Only a person can answer it.
    Refused,
    /// iOS would not open the developer service (`InvalidService`, then the DTX handshake times out): seen on a locked
    /// phone until its owner unlocked it (2026-12-22).
    Locked,
    /// usbmux has no device with this UDID (the cable or the phone is gone).
    Unplugged,
    /// The userspace tunnel closed under a running runner.
    Tunnel,
}

pub fn classify(tail: &str) -> Option<RunnerEvent> {
    // Order matters: a start that later lost its tunnel is `Tunnel`, and a refusal is final.
    if tail.contains("initializationForUITestingDidFailWithError") {
        return Some(RunnerEvent::Refused);
    }
    if tail.contains("Device not found") || tail.contains("no device matching udid") {
        return Some(RunnerEvent::Unplugged);
    }
    let started = tail.contains("testCaseDidStart");
    if !started
        && (tail.contains("InvalidServiceError: InvalidService")
            || tail.contains("DTX capability handshake timed out"))
    {
        return Some(RunnerEvent::Locked);
    }
    if tail.contains("tunnel transport closed")
        || tail.contains("Connection was terminated abruptly")
    {
        return Some(RunnerEvent::Tunnel);
    }
    started.then_some(RunnerEvent::Started)
}

/// The next wait after a quick failed start: doubles from 5 s to 5 min.
pub fn backoff_s(prev: u64) -> u64 {
    if prev == 0 {
        5
    } else {
        (prev.saturating_mul(2)).min(300)
    }
}

// ── the wedge rule ─────────────────────────────────────────────────────────────────────────────

/// WDA is probed every 30 s (`GET /status`).
pub const PROBE_EVERY_MS: i64 = 30_000;
/// A runner is replaced only when WDA was silent this long...
pub const WEDGED_MS: i64 = 10 * 60_000;
/// ...and at least this many probes after the forward was restarted.
pub const WEDGED_PROBES: u32 = 5;
/// A start that shows no `testCaseDidStart` line in this long is killed and retried.
pub const START_WAIT_MS: i64 = 180_000;
/// A refused start is retried once an hour.
pub const REFUSED_RETRY_MS: i64 = 60 * 60_000;

/// What one probe means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Answers,
    Miss,
    /// The second miss in a row: restart the port forward.
    RestartForward,
    /// The only replacement of a live runner: stop it and start again with the backoff.
    Replace,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Health {
    pub fails: u32,
    pub fail_since_ms: i64,
    pub probes_since_forward: u32,
}

impl Health {
    /// An adopted runner whose WDA does not answer yet: one failure counted, so the wedge rule decides, not a log line.
    pub fn adopted_silent(now_ms: i64) -> Health {
        Health {
            fails: 1,
            fail_since_ms: now_ms,
            probes_since_forward: 0,
        }
    }

    pub fn probe(&mut self, answered: bool, now_ms: i64) -> Verdict {
        if answered {
            self.fails = 0;
            return Verdict::Answers;
        }
        if self.fails == 0 {
            self.fail_since_ms = now_ms;
        }
        self.fails += 1;
        self.probes_since_forward += 1;
        if self.fails == 2 {
            self.probes_since_forward = 0;
            return Verdict::RestartForward;
        }
        if self.fails > 2
            && self.probes_since_forward >= WEDGED_PROBES
            && now_ms - self.fail_since_ms > WEDGED_MS
        {
            return Verdict::Replace;
        }
        Verdict::Miss
    }
}

// ── process identity ───────────────────────────────────────────────────────────────────────────

/// Is `argv` exactly `<program> <tail...>`? `program` is the file name of the program. A script (pymobiledevice3 is
/// one) shows as `<interpreter> <script> <tail...>`, so the program may be argv[0], or argv[1] behind a python or
/// shell interpreter. The tail must match word for word: the daemon adopts and signals nothing else.
pub fn argv_is(argv: &[String], program: &str, tail: &[String]) -> bool {
    let base = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let at = |i: usize| {
        argv.get(i).is_some_and(|a| base(a) == program) && argv.get(i + 1..) == Some(tail)
    };
    // A framework Python shows as `Python`: the interpreter is matched without regard to case.
    let interpreter = argv.first().is_some_and(|a| {
        let b = base(a).to_ascii_lowercase();
        b.starts_with("python") || matches!(b.as_str(), "sh" | "bash" | "zsh" | "dash")
    });
    at(0) || (interpreter && at(1))
}

// ── leases ─────────────────────────────────────────────────────────────────────────────────────

pub const DEFAULT_TTL_S: u64 = 20 * 60;
pub const MIN_TTL_S: u64 = 30;
/// A forgotten lease ends on its own.
pub const MAX_TTL_S: u64 = 6 * 3600;
pub const MAX_WAIT_S: u64 = 3600;
pub const OWNER_MAX: usize = 80;

text_enum!(Mode, as_str {
    Wda = "wda",
    Bench = "bench",
    Inspector = "inspector",
    Capture = "capture",
});

impl Mode {
    /// No health probes during the lease, and the wedge clock restarts after it.
    pub fn quiet(self) -> bool {
        matches!(self, Mode::Bench | Mode::Capture)
    }

    /// A `bench` waiter is served before the others.
    pub fn priority(self) -> bool {
        self == Mode::Bench
    }

    /// Only a `wda` lease needs WDA to answer.
    pub fn needs_ready(self) -> bool {
        self == Mode::Wda
    }

    /// The grant carries the daemon's WDA session id.
    pub fn has_session(self) -> bool {
        matches!(self, Mode::Wda | Mode::Inspector)
    }
}

/// The TTL in seconds: the default when none is given, at least 30 s, at most 6 h.
pub fn clamp_ttl(s: Option<u64>) -> u64 {
    s.unwrap_or(DEFAULT_TTL_S).clamp(MIN_TTL_S, MAX_TTL_S)
}

/// The owner text of a lease: no control characters, at most 80 bytes (cut at a character).
pub fn clean_owner(t: &str) -> String {
    let mut out = String::new();
    for c in t.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > OWNER_MAX {
            break;
        }
        out.push(c);
    }
    if out.trim().is_empty() {
        "unnamed".to_string()
    } else {
        out
    }
}

/// Which phones a waiter may take: a list of names (in its order), or every enrolled phone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sel {
    Any,
    Names(Vec<String>),
}

impl Sel {
    pub fn parse(t: &str) -> Result<Sel, String> {
        if t == "any" {
            return Ok(Sel::Any);
        }
        let mut names: Vec<String> = Vec::new();
        for w in t.split(',') {
            if !name_ok(w) {
                return Err(format!(
                    "'{w}' is not a phone name: give names with commas, or any"
                ));
            }
            if !names.iter().any(|x| x == w) {
                names.push(w.to_string());
            }
        }
        Ok(Sel::Names(names))
    }

    pub fn text(&self) -> String {
        match self {
            Sel::Any => "any".to_string(),
            Sel::Names(v) => v.join(","),
        }
    }

    pub fn from_json(v: &Value) -> Result<Sel, String> {
        match v {
            Value::Str(t) => Sel::parse(t),
            Value::Arr(a) => {
                let names: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                if names.is_empty() || names.len() != a.len() {
                    return Err("the selector is a list of phone names, or \"any\"".to_string());
                }
                Sel::parse(&names.join(","))
            }
            _ => Err("the selector is a list of phone names, or \"any\"".to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub token: String,
    pub device: String,
    pub mode: Mode,
    pub owner: String,
    pub pid: Option<u32>,
    /// The start time of `pid`, so a reused pid does not keep the lease alive.
    pub pid_start: Option<u64>,
    pub since_ms: i64,
    pub expires_ms: i64,
}

impl Lease {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("token", s(&self.token)),
            ("device", s(&self.device)),
            ("mode", s(self.mode.as_str())),
            ("owner", s(&self.owner)),
            ("pid", self.pid.map_or(Value::Null, n)),
            (
                "pid_start",
                self.pid_start.map_or(Value::Null, |p| n(p as f64)),
            ),
            ("since_ms", n(self.since_ms as f64)),
            ("expires_ms", n(self.expires_ms as f64)),
        ])
    }

    pub fn from_json(v: &Value) -> Option<Lease> {
        Some(Lease {
            token: v.str_of("token")?,
            device: v.str_of("device").filter(|d| name_ok(d))?,
            mode: Mode::parse(&v.str_of("mode")?)?,
            owner: clean_owner(&v.str_of("owner")?),
            pid: v.num_of("pid").map(|p| p as u32),
            pid_start: v.num_of("pid_start").map(|p| p as u64),
            since_ms: v.num_of("since_ms")? as i64,
            expires_ms: v.num_of("expires_ms")? as i64,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiter {
    pub ticket: String,
    pub sel: Sel,
    pub mode: Mode,
    pub owner: String,
    pub pid: Option<u32>,
    pub pid_start: Option<u64>,
    pub since_ms: i64,
    pub deadline_ms: i64,
    pub ttl_s: u64,
}

/// The holders (one per phone) and the queue (one list, in arrival order).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Leases {
    pub holders: Vec<Lease>,
    pub queue: Vec<Waiter>,
}

/// What a grant pass knows about an enrolled phone.
#[derive(Clone, Copy, Debug)]
pub struct Phone<'a> {
    pub name: &'a str,
    /// WDA answers: a `wda` lease can be served now.
    pub ready: bool,
    /// The rung is one that only a person leaves (`Rung::dead`).
    pub dead: bool,
    /// The owner's own phone: `ready` and `dead` are its session's (lent, not lent).
    pub personal: bool,
    /// It has a passcode: no `capture` lease, which ends the runner.
    pub passcode: bool,
}

impl Phone<'_> {
    /// Can this phone serve a lease of this mode now? A personal phone serves none before it is lent, and never a
    /// `capture`: a USB capture ends the runner, and each runner costs its owner a passcode.
    fn serves(&self, m: Mode) -> bool {
        if self.personal {
            self.ready && m != Mode::Capture
        } else {
            self.ready || !m.needs_ready()
        }
    }

    /// No waiting helps: only a person can make this phone serve a lease of this mode.
    fn dead_for(&self, m: Mode) -> bool {
        (self.passcode && m == Mode::Capture) || (self.dead && (self.personal || m.needs_ready()))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Granted(Lease),
    /// No phone of the waiter can serve it until a person acts: exit 5 with the status, now.
    Dead,
    /// None of the waiter's phones is enrolled (any more).
    NoPhone,
}

#[derive(Debug, Default)]
pub struct Reaped {
    pub ended: Vec<Lease>,
    pub dropped: Vec<Waiter>,
}

/// No holder has the phone `name`.
fn free(holders: &[Lease], name: &str) -> bool {
    !holders.iter().any(|h| h.device == name)
}

impl Leases {
    pub fn holder_of(&self, device: &str) -> Option<&Lease> {
        self.holders.iter().find(|h| h.device == device)
    }

    /// Ends a holder whose TTL passed or whose pid died, and drops the waiters past their deadline or dead. `alive`
    /// gets the pid and the start time that was recorded with it.
    pub fn reap(&mut self, now_ms: i64, alive: &dyn Fn(u32, Option<u64>) -> bool) -> Reaped {
        let mut r = Reaped::default();
        let (keep, gone): (Vec<Lease>, Vec<Lease>) = std::mem::take(&mut self.holders)
            .into_iter()
            .partition(|h| now_ms < h.expires_ms && h.pid.is_none_or(|p| alive(p, h.pid_start)));
        self.holders = keep;
        r.ended = gone;
        let (keep, gone): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(|w| now_ms < w.deadline_ms && w.pid.is_none_or(|p| alive(p, w.pid_start)));
        self.queue = keep;
        r.dropped = gone;
        r
    }

    pub fn enqueue(&mut self, w: Waiter) {
        self.queue.retain(|q| q.ticket != w.ticket);
        self.queue.push(w);
    }

    /// A waiter whose client left.
    pub fn leave(&mut self, ticket: &str) -> bool {
        let before = self.queue.len();
        self.queue.retain(|q| q.ticket != ticket);
        self.queue.len() != before
    }

    pub fn release(&mut self, token: &str) -> Option<Lease> {
        let i = self.holders.iter().position(|h| h.token == token)?;
        Some(self.holders.remove(i))
    }

    /// With no TTL the lease gets the default from now, and never ends sooner than it did.
    pub fn renew(&mut self, token: &str, now_ms: i64, ttl_s: Option<u64>) -> Option<Lease> {
        let h = self.holders.iter_mut().find(|h| h.token == token)?;
        let until = now_ms + clamp_ttl(ttl_s) as i64 * 1000;
        h.expires_ms = match ttl_s {
            Some(_) => until,
            None => until.max(h.expires_ms),
        };
        Some(h.clone())
    }

    /// The queue in the order it is served: the `bench` waiters first, each group in arrival order.
    pub fn served_order(&self) -> Vec<&Waiter> {
        let (bench, rest): (Vec<&Waiter>, Vec<&Waiter>) =
            self.queue.iter().partition(|w| w.mode.priority());
        bench.into_iter().chain(rest).collect()
    }

    /// The grant pass. It walks the waiters in order and keeps a set of claimed phones.
    ///
    /// - A waiter gets the first phone of its selector that is free, servable for its mode (`wda` needs `ready`) and
    ///   not claimed. One holder per phone, in every mode.
    /// - A waiter that gets nothing claims the free phones of its selector that it could use later (a `wda` waiter
    ///   does not claim a phone in a dead rung), so a later waiter cannot take them first.
    /// - So a waiter never blocks a phone that it cannot use: another waiter takes that phone.
    /// - A `wda` waiter whose phones are all in a dead rung is answered now with `Dead`. A waiter with no enrolled
    ///   phone gets `NoPhone`. Both leave the queue.
    /// - `any` never means a personal phone: a job names it. One that is not lent is `Dead` in every mode.
    pub fn pass(
        &mut self,
        now_ms: i64,
        phones: &[Phone],
        mut token: impl FnMut() -> String,
    ) -> Vec<(String, Answer)> {
        let order: Vec<Waiter> = self.served_order().into_iter().cloned().collect();
        let mut claimed: HashSet<&str> = HashSet::new();
        let mut out = Vec::new();
        for w in order {
            let cands: Vec<&Phone> = match &w.sel {
                Sel::Any => phones.iter().filter(|p| !p.personal).collect(),
                Sel::Names(names) => names
                    .iter()
                    .filter_map(|n| phones.iter().find(|p| p.name == n))
                    .collect(),
            };
            if cands.is_empty() {
                self.leave(&w.ticket);
                out.push((w.ticket, Answer::NoPhone));
                continue;
            }
            if cands.iter().all(|p| p.dead_for(w.mode)) {
                self.leave(&w.ticket);
                out.push((w.ticket, Answer::Dead));
                continue;
            }
            let pick = cands.iter().find(|p| {
                free(&self.holders, p.name) && p.serves(w.mode) && !claimed.contains(p.name)
            });
            if let Some(p) = pick {
                let lease = Lease {
                    token: token(),
                    device: p.name.to_string(),
                    mode: w.mode,
                    owner: w.owner.clone(),
                    pid: w.pid,
                    pid_start: w.pid_start,
                    since_ms: now_ms,
                    expires_ms: now_ms + clamp_ttl(Some(w.ttl_s)) as i64 * 1000,
                };
                self.leave(&w.ticket);
                self.holders.push(lease.clone());
                out.push((w.ticket, Answer::Granted(lease)));
            } else {
                let usable: Vec<&str> = cands
                    .iter()
                    .filter(|p| free(&self.holders, p.name) && !p.dead_for(w.mode))
                    .map(|p| p.name)
                    .collect();
                claimed.extend(usable);
            }
        }
        out
    }
}

/// A notice goes out at most once a day for the same phone and rung.
pub const NOTIFY_EVERY_MS: i64 = 24 * 3_600_000;

pub fn notify_due(last_ms: Option<i64>, now_ms: i64) -> bool {
    last_ms.is_none_or(|l| now_ms - l >= NOTIFY_EVERY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(ticket: &str, mode: Mode, sel: &str, t: i64) -> Waiter {
        Waiter {
            ticket: ticket.into(),
            sel: Sel::parse(sel).unwrap(),
            mode,
            owner: ticket.into(),
            pid: None,
            pid_start: None,
            since_ms: t,
            deadline_ms: t + 60_000,
            ttl_s: 60,
        }
    }

    fn ready(name: &str) -> Phone<'_> {
        Phone {
            name,
            ready: true,
            dead: false,
            personal: false,
            passcode: false,
        }
    }
    fn starting(name: &str) -> Phone<'_> {
        Phone {
            name,
            ready: false,
            dead: false,
            personal: false,
            passcode: false,
        }
    }
    fn dead(name: &str) -> Phone<'_> {
        Phone {
            name,
            ready: false,
            dead: true,
            personal: false,
            passcode: false,
        }
    }

    fn pass(st: &mut Leases, now: i64, phones: &[Phone]) -> Vec<(String, Answer)> {
        let mut k = 0;
        st.pass(now, phones, || {
            k += 1;
            format!("T{k}")
        })
    }

    fn granted(a: &[(String, Answer)], ticket: &str) -> Option<String> {
        a.iter().find_map(|(t, x)| match x {
            Answer::Granted(l) if t == ticket => Some(l.device.clone()),
            _ => None,
        })
    }

    // Ported from Mes `rig.test.mts`: one holder, first come first served, a bench waiter goes first.
    #[test]
    fn one_holder_per_phone_first_come_first_served_bench_first_release_passes_it_on() {
        let p = [ready("a")];
        let mut s = Leases::default();
        s.enqueue(w("w1", Mode::Wda, "any", 0));
        s.enqueue(w("w2", Mode::Wda, "any", 1));
        s.enqueue(w("bn", Mode::Bench, "any", 2));
        let g = pass(&mut s, 10, &p);
        assert_eq!(
            granted(&g, "bn"),
            Some("a".into()),
            "the bench waiter is served first"
        );
        assert_eq!(g.len(), 1, "held: nobody else gets it");
        assert!(pass(&mut s, 11, &p).is_empty());
        assert!(s.release("wrong").is_none(), "only the holder releases");
        let held = s.holders[0].token.clone();
        assert!(s.release(&held).is_some());
        let g = pass(&mut s, 12, &p);
        assert_eq!(granted(&g, "w1"), Some("a".into()), "w2 waits behind w1");
        assert_eq!(s.queue.len(), 1);
    }

    // Ported: a wda waiter that cannot be served yet keeps its place; nobody jumps it.
    #[test]
    fn a_wda_waiter_that_cannot_be_served_yet_keeps_its_place_and_nobody_jumps_it() {
        let mut s = Leases::default();
        s.enqueue(w("a", Mode::Wda, "any", 0));
        s.enqueue(w("b", Mode::Inspector, "any", 1));
        assert!(
            pass(&mut s, 5, &[starting("p")]).is_empty(),
            "p is starting: a waits, b is not next"
        );
        let g = pass(&mut s, 6, &[ready("p")]);
        assert_eq!(granted(&g, "a"), Some("p".into()));
        assert_eq!(s.queue.len(), 1, "b still waits");
    }

    // Ported: a TTL that ran out or a dead holder pid ends the lease; dead or late waiters leave.
    #[test]
    fn reap_ends_a_lease_by_ttl_or_by_a_dead_pid_and_a_reused_pid_does_not_count() {
        let mut s = Leases::default();
        let mut a = w("a", Mode::Wda, "any", 0);
        a.pid = Some(42);
        a.pid_start = Some(7);
        s.enqueue(a);
        pass(&mut s, 0, &[ready("p")]);
        let mut b = w("b", Mode::Wda, "any", 0);
        b.deadline_ms = 5_000;
        s.enqueue(b);
        let mut c = w("c", Mode::Wda, "any", 0);
        c.pid = Some(43);
        s.enqueue(c);
        let alive = |p: u32, _: Option<u64>| p != 43;
        let r = s.reap(10_000, &alive);
        assert!(r.ended.is_empty(), "a lives and its 60 s TTL runs");
        assert_eq!(
            r.dropped
                .iter()
                .map(|d| d.ticket.as_str())
                .collect::<Vec<_>>(),
            ["b", "c"]
        );
        let r = s.reap(61_000, &alive);
        assert_eq!(r.ended[0].owner, "a", "the 60 s TTL ran out");
        let mut s2 = Leases::default();
        let mut a = w("a", Mode::Wda, "any", 0);
        a.pid = Some(42);
        a.pid_start = Some(7);
        s2.enqueue(a);
        pass(&mut s2, 0, &[ready("p")]);
        // The pid is alive, but its start time is another: the pid was reused.
        assert_eq!(s2.reap(1_000, &|_, st| st != Some(7)).ended.len(), 1);
        let mut s3 = Leases::default();
        s3.enqueue(w("a", Mode::Wda, "any", 0));
        pass(&mut s3, 0, &[ready("p")]);
        let t = s3.holders[0].token.clone();
        assert_eq!(
            s3.renew(&t, 50_000, Some(120)).unwrap().expires_ms,
            50_000 + 120_000
        );
        // With no TTL a renewal gives the default, and never takes time off a longer lease.
        let left = |l: &mut Leases, ttl| l.renew(&t, 60_000, ttl).unwrap().expires_ms - 60_000;
        assert_eq!(left(&mut s3, None), DEFAULT_TTL_S as i64 * 1000);
        assert_eq!(left(&mut s3, Some(6 * 3600)), 6 * 3_600_000);
        assert_eq!(left(&mut s3, None), 6 * 3_600_000);
        assert_eq!(
            left(&mut s3, Some(60)),
            60_000,
            "a TTL that is given counts"
        );
        assert_eq!(clamp_ttl(Some(10 * 3600)), MAX_TTL_S);
        assert_eq!(clamp_ttl(Some(1)), MIN_TTL_S);
        assert_eq!(clamp_ttl(None), DEFAULT_TTL_S);
    }

    // New: several phones. A waiter never blocks a phone that it cannot use.
    #[test]
    fn a_waiter_never_blocks_a_phone_it_cannot_use_and_claims_the_free_ones_it_can() {
        let mut s = Leases::default();
        // The first holder takes phone a.
        s.enqueue(w("h", Mode::Wda, "a", 0));
        let p = [ready("a"), ready("b"), starting("c"), dead("d")];
        assert_eq!(granted(&pass(&mut s, 1, &p), "h"), Some("a".into()));
        // w1 wants a (busy). w2 wants b: w1 does not block it, because w1 cannot use b.
        s.enqueue(w("w1", Mode::Wda, "a", 2));
        s.enqueue(w("w2", Mode::Wda, "b", 3));
        let g = pass(&mut s, 4, &p);
        assert_eq!(granted(&g, "w2"), Some("b".into()));
        assert_eq!(s.queue.len(), 1, "w1 still waits for a");
        // w3 takes any: the first free, ready phone that no earlier waiter claimed. a and b are held; c is starting.
        s.enqueue(w("w3", Mode::Wda, "any", 5));
        s.enqueue(w("w4", Mode::Capture, "c", 6));
        let g = pass(&mut s, 7, &p);
        assert!(
            g.is_empty(),
            "w3 claims c (free, could be ready soon), so w4 may not take it first"
        );
        // c becomes ready: w3 gets it. w4 waits behind.
        let mut p2 = p;
        p2[2] = ready("c");
        let g = pass(&mut s, 8, &p2);
        assert_eq!(granted(&g, "w3"), Some("c".into()));
        // A wda waiter does not claim a phone in a dead rung, so a capture waiter takes it (no ready needed).
        s.enqueue(w("w5", Mode::Wda, "d,c", 9));
        s.enqueue(w("w6", Mode::Capture, "d", 10));
        let g = pass(&mut s, 11, &p2);
        assert_eq!(granted(&g, "w6"), Some("d".into()));
        assert!(
            granted(&g, "w5").is_none(),
            "w5 waits for c, which w3 holds"
        );
    }

    #[test]
    fn a_wda_waiter_with_only_dead_phones_is_answered_at_once_and_an_unknown_phone_too() {
        let mut s = Leases::default();
        s.enqueue(w("a", Mode::Wda, "d,e", 0));
        s.enqueue(w("b", Mode::Wda, "any", 1));
        s.enqueue(w("c", Mode::Wda, "gone", 2));
        s.enqueue(w("d2", Mode::Capture, "d", 3));
        let g = pass(&mut s, 5, &[dead("d"), dead("e")]);
        let kind = |t: &str| g.iter().find(|(x, _)| x == t).map(|(_, a)| a);
        assert_eq!(kind("a"), Some(&Answer::Dead));
        assert_eq!(kind("b"), Some(&Answer::Dead));
        assert_eq!(kind("c"), Some(&Answer::NoPhone));
        assert_eq!(
            granted(&g, "d2"),
            Some("d".into()),
            "a mode that needs no ready is not answered dead"
        );
        // One phone that is not dead keeps a wda waiter waiting.
        s.enqueue(w("e2", Mode::Wda, "d,f", 6));
        assert!(pass(&mut s, 7, &[dead("d"), starting("f")]).is_empty());
        assert_eq!(s.queue.len(), 1);
    }

    #[test]
    fn a_personal_phone_is_named_lent_and_never_captured() {
        let mine = |ready: bool, dead: bool| Phone {
            name: "mine",
            ready,
            dead,
            personal: true,
            passcode: true,
        };
        // (selector, mode, the personal phone, the answer), with a test phone that is starting beside it.
        let (lent, starting, off) = (mine(true, false), mine(false, false), mine(false, true));
        for (sel, mode, p, want) in [
            ("any", Mode::Wda, lent, None),
            ("mine", Mode::Wda, lent, Some("mine")),
            ("mine", Mode::Bench, lent, Some("mine")),
            ("mine", Mode::Bench, starting, None),
            ("mine", Mode::Bench, off, Some("dead")),
            ("mine", Mode::Inspector, off, Some("dead")),
            ("mine", Mode::Capture, lent, Some("dead")),
            ("mine,p", Mode::Capture, lent, Some("p")),
        ] {
            let mut s = Leases::default();
            s.enqueue(w("x", mode, sel, 0));
            let g = pass(&mut s, 1, &[p, super::tests::starting("p")]);
            let got = g.first().map(|(_, a)| match a {
                Answer::Granted(l) => l.device.as_str(),
                Answer::Dead => "dead",
                Answer::NoPhone => "no phone",
            });
            assert_eq!(got, want, "{sel} {mode:?} {p:?}");
        }
        // The record: a personal phone has a passcode, and a test phone's record has no new key.
        let t = r#"{"v":1,"devices":[
            {"name":"mine","udid":"00008150-000A1B2C3D4E5F60","wda_port":18102,"personal":{"home":"ai.example.home","apps":["ai.example.app"]}},
            {"name":"p","udid":"00008110-000A1B2C3D4E5F60","wda_port":18101}]}"#;
        let reg = Registry::parse(t).unwrap();
        assert!(reg.devices[0].passcode && reg.devices[0].personal.is_some());
        assert_eq!(
            Registry::parse(&json::to_string(&reg.to_json())).unwrap(),
            reg
        );
        assert!(!json::to_string(&reg.devices[1].to_json()).contains("personal"));
        assert!(Registry::parse(&t.replace("ai.example.home", "-x")).is_err());
    }

    // Ported from `rig.test.mts`: the runner log lines we have seen, and the backoff.
    #[test]
    fn classify_the_runner_log_lines_and_the_backoff() {
        let p = "2026-12-12 13:29:08 host pymobiledevice3.services.dvt.testmanaged.dtx_services[70878] INFO [IDE] ";
        let ready = format!("{p}testRunnerReadyWithCapabilities: {{}}\n");
        assert_eq!(classify(&ready), None, "still starting");
        let started = format!("{ready}{p}testCaseDidStart: UITestingUITests/testRunner (iter=1)\n");
        assert_eq!(classify(&started), Some(RunnerEvent::Started));
        let refused = format!("{ready}2026-12-12 13:26:20 host x[51444] ERROR [IDE] initializationForUITestingDidFailWithError: <NSError>\n");
        assert_eq!(classify(&refused), Some(RunnerEvent::Refused));
        let gone = "ERROR Device not found: usbmux has no device matching udid 00008110-0000000000000000\n";
        assert_eq!(classify(gone), Some(RunnerEvent::Unplugged));
        let tunnel = format!("{p}testCaseDidStart: x\n... userspace tunnel transport closed (device disconnected?)\n");
        assert_eq!(classify(&tunnel), Some(RunnerEvent::Tunnel));
        // The no-root tunnel notice at every start is not a tunnel loss.
        assert_eq!(classify("WARNING Trying again over a no-root userspace tunnel since it is a developer command\n"), None);
        assert_eq!([0, 5, 160, 300].map(backoff_s), [5, 10, 300, 300]);
    }

    #[test]
    fn the_wedge_rule_restarts_the_forward_on_the_second_miss_and_replaces_only_after_10_min_and_5_probes(
    ) {
        let mut h = Health::default();
        assert_eq!(h.probe(false, 0), Verdict::Miss);
        assert_eq!(h.probe(false, 30_000), Verdict::RestartForward);
        // Many probes after the forward restart, but not 10 min: never a replacement on the count alone.
        for i in 0..6 {
            assert_eq!(
                h.probe(false, 60_000 + i * 30_000),
                Verdict::Miss,
                "probe {i}"
            );
        }
        // 10 min passed and 5 probes since the restart: the only replacement of a live runner.
        assert_eq!(h.probe(false, 10 * 60_000 + 1), Verdict::Replace);
        assert_eq!(h.probe(true, 11 * 60_000), Verdict::Answers);
        assert_eq!(h.fails, 0);
        // An adopted runner that does not answer starts with one miss counted, so the next miss restarts the forward.
        let mut a = Health::adopted_silent(0);
        assert_eq!(a.probe(false, 30_000), Verdict::RestartForward);
        // 10 min without 5 probes after the restart is not enough either.
        for i in 0..3 {
            assert_eq!(a.probe(false, 11 * 60_000 + i * 30_000), Verdict::Miss);
        }
    }

    #[test]
    fn the_ladder_names_the_first_failed_rung_and_never_asks_a_phone_that_is_not_plugged() {
        let asked = &std::cell::Cell::new(0);
        let ask = |c: Check| {
            move || {
                asked.set(asked.get() + 1);
                c
            }
        };
        let r = first_failed(
            || false,
            ask(Check::Fail),
            ask(Check::Fail),
            ask(Check::Fail),
        );
        assert_eq!((r, asked.get()), (Some(Rung::Unplugged), 0));
        let r = first_failed(
            || true,
            ask(Check::Fail),
            ask(Check::Fail),
            ask(Check::Fail),
        );
        assert_eq!(r, Some(Rung::Unpaired));
        let r = first_failed(
            || true,
            ask(Check::Pass),
            ask(Check::Fail),
            ask(Check::Fail),
        );
        assert_eq!(r, Some(Rung::DevmodeOff));
        let r = first_failed(
            || true,
            ask(Check::Pass),
            ask(Check::Pass),
            ask(Check::Fail),
        );
        assert_eq!(r, Some(Rung::NoRunner));
        // A tool that fails in a way that says nothing about the phone (Unknown) never stops the start.
        let r = first_failed(
            || true,
            ask(Check::Unknown),
            ask(Check::Unknown),
            ask(Check::Pass),
        );
        assert_eq!(r, None);
        assert_eq!(
            paired(
                false,
                "ERROR: Could not connect to lockdownd, error code -17 Invalid HostID"
            ),
            Check::Fail
        );
        assert_eq!(paired(true, "18.2\n"), Check::Pass);
        assert_eq!(paired(false, "usbmuxd is not running"), Check::Unknown);
        assert_eq!(
            (
                devmode("Developer Mode: disabled"),
                devmode("enabled\n"),
                devmode("")
            ),
            (Check::Fail, Check::Pass, Check::Unknown)
        );
        assert_eq!(
            installed(
                r#"{"com.apple.mobilesafari":{}}"#,
                "ai.example.wda.xctrunner"
            ),
            Check::Fail
        );
        assert_eq!(
            installed(
                r#"{"ai.example.wda.xctrunner":{}}"#,
                "ai.example.wda.xctrunner"
            ),
            Check::Pass
        );
        assert_eq!(installed("Traceback ...", "x"), Check::Unknown);
        let reg = Registry::parse(r#"{"v":1,"devices":[{"name":"mini","udid":"00008110-000A1B2C3D4E5F60","wda_port":18101}]}"#).unwrap();
        assert_eq!(
            unenrolled(
                "00008110-000A1B2C3D4E5F60\n00008120-AAAA0000BBBB1111\n",
                &reg
            ),
            ["00008120-AAAA0000BBBB1111"]
        );
        assert!(udid_listed(
            "a\n00008110-000A1B2C3D4E5F60\n",
            &reg.devices[0].udid
        ));
        assert!(Rung::Refused
            .human("mini", true)
            .unwrap()
            .contains("passcode"));
        assert!(Rung::Refused
            .human("mini", false)
            .unwrap()
            .contains("Enable UI Automation"));
        assert!(Rung::Ready.human("mini", true).is_none());
        for r in Rung::ALL {
            assert_eq!(Rung::parse(r.as_str()), Some(r));
            assert_eq!(r.human("x", false).is_some(), r.dead(), "{r:?}");
        }
    }

    #[test]
    fn records_are_checked_and_unique_and_adoption_needs_the_exact_argv() {
        let text = r#"{"v":1,"devices":[
            {"name":"mini","udid":"00008110-000A1B2C3D4E5F60","kind":"ios-usb","wda_port":18101,"runner":"ai.example.wda.xctrunner","passcode":true,"tags":["ios18"]}]}"#;
        let mut reg = Registry::parse(text).unwrap();
        assert_eq!(
            Registry::parse(&json::to_string(&reg.to_json())).unwrap(),
            reg
        );
        assert_eq!(reg.free_ports().next(), Some(FIRST_PORT));
        let mut d = reg.devices[0].clone();
        d.name = "spare".into();
        assert!(reg.check_new(&d).unwrap_err().contains("UDID"), "same UDID");
        d.udid = "00008120-AAAA0000BBBB1111".into();
        assert!(reg.check_new(&d).unwrap_err().contains("port"), "same port");
        d.wda_port = 18110;
        reg.add(d).unwrap();
        assert_eq!(reg.free_ports().next(), Some(18111));
        // An argv word is never an option: names, UDIDs, bundle ids and paths are checked.
        assert!(
            !name_ok("-x")
                && !name_ok("any")
                && !name_ok("Mini")
                && !name_ok(&"a".repeat(25))
                && name_ok("mini-2")
        );
        assert!(
            !udid_ok("--help")
                && !udid_ok("-aaaaaaaaaaaa")
                && !runner_ok("-x")
                && !ipa_ok("relative.ipa")
                && ipa_ok("/a/b.ipa")
        );
        assert!(Registry::parse(
            r#"{"v":1,"devices":[{"name":"x","udid":"short","wda_port":18101}]}"#
        )
        .is_err());
        assert!(Registry::parse(r#"{"v":2,"devices":[]}"#).is_err());
        let dev = &reg.devices[0];
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            dev.runner_tail(),
            [
                dev.runner_tail_open(),
                vec![
                    "--env".into(),
                    "USE_IP=127.0.0.1".into(),
                    "--env".into(),
                    "MJPEG_SERVER_PORT=8100".into()
                ]
            ]
            .concat()
        );
        let tail = dev.runner_tail_open();
        // A script shows as `interpreter script tail...`; a native tool as `tool tail...`.
        let script = [
            v(&[
                "/opt/py/bin/python3.12",
                "/home/o/.local/bin/pymobiledevice3",
            ]),
            tail.clone(),
        ]
        .concat();
        assert!(argv_is(&script, "pymobiledevice3", &tail));
        let framework = [
            v(&[
                "/opt/py/Python.app/Contents/MacOS/Python",
                "/home/o/.local/bin/pymobiledevice3",
            ]),
            tail.clone(),
        ]
        .concat();
        assert!(argv_is(&framework, "pymobiledevice3", &tail));
        assert!(argv_is(
            &[v(&["/x/pymobiledevice3"]), tail.clone()].concat(),
            "pymobiledevice3",
            &tail
        ));
        assert!(argv_is(
            &v(&[
                "/opt/homebrew/bin/iproxy",
                "18101:8100",
                "-u",
                "00008110-000A1B2C3D4E5F60"
            ]),
            "iproxy",
            &dev.forward_tail()
        ));
        // Not exact: an extra word, another udid, a shell that only quotes the pattern, another program.
        assert!(!argv_is(
            &[script.clone(), v(&["--extra"])].concat(),
            "pymobiledevice3",
            &tail
        ));
        assert!(!argv_is(
            &v(&[
                "sh",
                "-c",
                "pgrep -f 'pymobiledevice3 developer dvt xcuitest'"
            ]),
            "pymobiledevice3",
            &tail
        ));
        assert!(!argv_is(
            &[v(&["/usr/bin/vim", "pymobiledevice3"]), tail.clone()].concat(),
            "pymobiledevice3",
            &tail
        ));
        assert!(!argv_is(
            &v(&[
                "/opt/homebrew/bin/iproxy",
                "18101:8100",
                "-u",
                "00008120-AAAA0000BBBB1111"
            ]),
            "iproxy",
            &dev.forward_tail()
        ));
        assert_eq!(clean_owner("a\nb"), "ab");
        assert_eq!(clean_owner(&"é".repeat(100)).len(), 80);
        assert_eq!(clean_owner("  "), "unnamed");
        assert!(
            notify_due(None, 0)
                && !notify_due(Some(0), NOTIFY_EVERY_MS - 1)
                && notify_due(Some(0), NOTIFY_EVERY_MS)
        );
    }
}
