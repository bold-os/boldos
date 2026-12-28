//! `boldos battery` (`docs/parts/battery.md`): hold a plugged-in MacBook near a charge limit, and say what it does.
//!
//! - `battery` (a CLI-local verb, so `boldos mcp` has it as a read tool) shows the charge, why it charges or not, the
//!   method and Apple's own limit. It writes nothing.
//! - `battery run [--once]` is the controller. A row of the root supervisor tree runs it (`modules/battery`). Every 60 s it reads
//!   `bold-power charge status` and turns charging on or off with `bold-power charge set` (or sets the firmware window).
//!   It never changes sleep, a power assertion, pmset or the discharge keys: it only turns charging on or off.
//!   On the `native` family (no usable SMC key, macOS 27 beta 4+) it asserts Apple's own Manual Charge Limit through
//!   `bold-power charge set-limit` and releases it (the owner's own setting is put back) through `charge set on`.
//!   On exit, on a signal, on a panic and on every error it turns charging back ON (fail safe: a normal Mac).
//!   Run as a normal user, `run --once` only prints what it would do.

use crate::child;
use crate::dirs;
use crate::helper::{self, Helper};
use bold_proto::exec;
use bold_proto::json::{self, arr, b, n, obj, opt_n, opt_s, s, Value};
use bold_proto::Envelope;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Seconds between two passes.
pub const TICK_S: u64 = 60;
/// Charging resumes after a heat pause this many degrees below `battery.max-temp`.
pub const HEAT_BAND: f64 = 3.0;
/// After a refused write that holds, none is tried for this many passes (an hour). A release is tried on every pass.
const REFUSED_PASSES: u32 = 60;
/// A status file older than this is "the controller is not running" (five passes).
const FRESH_S: i64 = 300;
/// The steps of Apple's own Charge Limit (System Settings > Battery).
pub const APPLE_STEPS: [u8; 5] = [80, 85, 90, 95, 100];

// ── the settings and the decision (pure) ──────────────────────────────────────────────────────────

/// The owner's three battery preferences.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// None: `battery.limit off`, BoldOS never limits charging.
    pub limit: Option<u8>,
    pub sail: u8,
    pub max_temp: f64,
    /// `laptop.use` is `stationary`. Anything else (`portable`, or `auto`, which is portable) releases the hold: the
    /// controller turns charging on and idles, so a MacBook that was set back to portable stops being limited.
    pub stationary: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            limit: Some(80),
            sail: 5,
            max_temp: 40.0,
            stationary: true,
        }
    }
}

impl Settings {
    /// From a lookup of the owner's set preferences. A missing, `auto` or bad value is the default.
    pub fn from_prefs(get: &dyn Fn(&str) -> Option<String>) -> Settings {
        let d = Settings::default();
        let limit = match get("battery.limit").as_deref() {
            Some("off") => None,
            Some(v) => v
                .parse::<u8>()
                .ok()
                .filter(|x| (50..=100).contains(x))
                .or(d.limit),
            None => d.limit,
        };
        let num = |k: &str, lo: u8, hi: u8, dflt: u8| {
            get(k)
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|x| (lo..=hi).contains(x))
                .unwrap_or(dflt)
        };
        Settings {
            limit,
            sail: num("battery.sail", 1, 20, 5),
            max_temp: f64::from(num("battery.max-temp", 30, 50, 40)),
            stationary: get("laptop.use").as_deref() == Some("stationary"),
        }
    }
}

/// Is charging wanted?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    On,
    Off,
}

/// What the last pass decided, kept to give the sailing band and the heat band their hysteresis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub want: Want,
    pub heat: bool,
}

impl Default for Memory {
    fn default() -> Self {
        Memory {
            want: Want::On,
            heat: false,
        }
    }
}

/// What a pass found, and why the Mac charges or not. `as_str` is the word in `status.json` and in the answer of
/// `battery`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Holding,
    Sailing,
    Charging,
    HeatPause,
    Released,
    Conflict,
    Refused,
    NoKeys,
    Error,
    NativeHolding,
    NativeOverride,
    OwnerSet,
    /// This one and the next are said by `battery` alone.
    Desktop,
    NotRunning,
}

impl Phase {
    pub const ALL: [Phase; 14] = [
        Phase::Holding,
        Phase::Sailing,
        Phase::Charging,
        Phase::HeatPause,
        Phase::Released,
        Phase::Conflict,
        Phase::Refused,
        Phase::NoKeys,
        Phase::Error,
        Phase::NativeHolding,
        Phase::NativeOverride,
        Phase::OwnerSet,
        Phase::Desktop,
        Phase::NotRunning,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Holding => "holding",
            Phase::Sailing => "sailing",
            Phase::Charging => "charging",
            Phase::HeatPause => "heat-pause",
            Phase::Released => "released",
            Phase::Conflict => "conflict",
            Phase::Refused => "refused",
            Phase::NoKeys => "no-keys",
            Phase::Error => "error",
            Phase::NativeHolding => "native-holding",
            Phase::NativeOverride => "native-override",
            Phase::OwnerSet => "owner-set",
            Phase::Desktop => "desktop",
            Phase::NotRunning => "not-running",
        }
    }

    pub fn parse(word: &str) -> Option<Phase> {
        Phase::ALL.into_iter().find(|p| p.as_str() == word)
    }

    /// The sentence for a person.
    pub fn why(
        self,
        limit: Option<u8>,
        sail: u8,
        temp: Option<f64>,
        max: f64,
        who: &str,
    ) -> String {
        let l = limit.map_or("?".to_string(), |l| l.to_string());
        match self {
            Phase::Holding => format!("held at {l}%"),
            Phase::Sailing => format!(
                "held at {l}%, sailing down to {}% before it charges again",
                limit.map_or(0, |x| x.saturating_sub(sail))
            ),
            Phase::Charging => format!("charging up to {l}%"),
            Phase::HeatPause => format!(
                "heat pause: the battery is {} C, over {max:.0} C",
                temp.map_or("?".to_string(), |t| format!("{t:.1}"))
            ),
            Phase::Released => {
                "charging as a normal Mac (no limit now: the limit is off, or the Mac is on battery)"
                    .to_string()
            }
            Phase::Conflict => format!("another tool controls charging: {who}"),
            Phase::NativeHolding => format!(
                "macOS holds the charge at {l}% (its own limit; it may drain toward it on AC and charges to 100% now and then; no heat pause on this family)"
            ),
            Phase::NativeOverride => {
                "macOS is charging to 100% once, over the limit; the limit comes back after".to_string()
            }
            Phase::Refused => "this macOS refuses charge control: use the native limit".to_string(),
            Phase::OwnerSet => "you changed the limit in System Settings; BoldOS stepped back".to_string(),
            Phase::NoKeys => {
                "this Mac has no charge keys that BoldOS can use: use the native limit".to_string()
            }
            Phase::Error => "the controller met an error and turned charging on".to_string(),
            Phase::Desktop => "this Mac has no battery".to_string(),
            Phase::NotRunning => {
                "the controller has not reported (it runs as root, in the battery module)".to_string()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decision {
    pub want: Want,
    pub heat: bool,
    /// `Released` (no limit, or not on AC, or no reading), `Holding`, `Sailing`, `Charging` or `HeatPause`.
    pub state: Phase,
}

/// The legacy (switch) decision: off at the limit, on again `sail` points below it, off above `max_temp` until
/// `HEAT_BAND` below it. Anything that cannot be read, or an unplugged Mac, is "charging on" (fail safe).
pub fn decide(
    st: &Settings,
    percent: Option<f64>,
    on_ac: bool,
    temp_c: Option<f64>,
    mem: Memory,
) -> Decision {
    let released = |state| Decision {
        want: Want::On,
        heat: false,
        state,
    };
    let Some(limit) = st.limit else {
        return released(Phase::Released);
    };
    let (true, Some(p)) = (on_ac, percent) else {
        return released(Phase::Released);
    };
    let heat = match temp_c {
        Some(t) if t >= st.max_temp => true,
        Some(t) if t <= st.max_temp - HEAT_BAND => false,
        Some(_) => mem.heat,
        None => false,
    };
    let limit = f64::from(limit);
    let low = limit - f64::from(st.sail);
    let (want, state) = if heat {
        (Want::Off, Phase::HeatPause)
    } else if p >= limit {
        (Want::Off, Phase::Holding)
    } else if p <= low {
        (Want::On, Phase::Charging)
    } else if mem.want == Want::Off {
        (Want::Off, Phase::Sailing)
    } else {
        (Want::On, Phase::Charging)
    };
    Decision { want, heat, state }
}

/// The firmware window for the settings, or None when nothing is held (no limit, or 100).
pub fn window_for(st: &Settings) -> Option<(u8, u8)> {
    let up = st.limit.filter(|l| *l < 100)?;
    Some((up.saturating_sub(st.sail).max(1), up))
}

/// The limit to write on the native family for a wanted `limit` (1 to 99), or None when it cannot be met: the limit
/// itself on the exact path, else the smallest step at or above it. Mirrors `nativeTarget` in `bold-power`.
pub fn native_target(limit: u8, exact: bool, steps: &[u8]) -> Option<u8> {
    if !(10..=99).contains(&limit) {
        return None;
    }
    if exact {
        return Some(limit);
    }
    steps
        .iter()
        .copied()
        .filter(|s| *s >= limit && *s < 100)
        .min()
}

/// Apple's Charge Limit step for a limit: the smallest step at or above it (80 at the least).
pub fn apple_step(limit: u8) -> u8 {
    APPLE_STEPS.into_iter().find(|s| *s >= limit).unwrap_or(100)
}

// ── the tools that may already control charging ───────────────────────────────────────────────────

/// A charge controller that fights ours: its name, its LaunchDaemon label and plist.
pub const TOOLS: [(&str, &str, &str); 2] = [
    (
        "AlDente",
        "com.apphousekitchen.aldente-pro.helper",
        "/Library/LaunchDaemons/com.apphousekitchen.aldente-pro.helper.plist",
    ),
    (
        "batt",
        "cc.chlc.batt",
        "/Library/LaunchDaemons/cc.chlc.batt.plist",
    ),
];

/// The first other controller that is installed AND whose daemon is loaded. `loaded(label)` asks launchd. The third
/// tool, actuallymentor/battery, has no LaunchDaemon: it is a loaded process (`battery maintain`).
pub fn find_conflict(
    exists: &dyn Fn(&str) -> bool,
    loaded: &dyn Fn(&str) -> bool,
    process: &dyn Fn(&str) -> bool,
) -> Option<String> {
    for (name, label, plist) in TOOLS {
        if exists(plist) && loaded(label) {
            return Some(name.to_string());
        }
    }
    (exists("/usr/local/bin/battery") && process("battery maintain")).then(|| "battery".to_string())
}

fn real_conflict() -> Option<String> {
    let run_ok = |prog: &str, args: &[&str]| {
        let mut c = Command::new(prog);
        c.args(args);
        exec::run(c, Duration::from_secs(5), exec::Opts::default()).success()
    };
    find_conflict(
        &|p| Path::new(p).exists(),
        &|label| run_ok("/bin/launchctl", &["print", &format!("system/{label}")]),
        &bold_host::procs::runs,
    )
}

// ── the reader and the writer: `bold-power charge` ────────────────────────────────────────────────

/// One `bold-power charge status`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub percent: Option<f64>,
    pub charging: Option<bool>,
    pub on_ac: Option<bool>,
    pub temp_c: Option<f64>,
    /// `bf`, `CHTE`, `CH0B+CH0C`, `native` or `none`.
    pub family: String,
    pub native_limit: Option<u8>,
    pub window: Option<(u8, u8)>,
    /// The SMC lists charge keys but hides them (not privileged, macOS 27 beta 4+): present, and refused.
    pub gated: bool,
    /// Apple's Manual Charge Limit through PowerUI; None when `bold-power` did not say.
    pub native: Option<Native>,
}

/// The `native` object of `bold-power charge status`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Native {
    pub supported: bool,
    pub enabled: bool,
    pub limit: Option<u8>,
    pub steps: Vec<u8>,
    /// An exact target (10 to 99) can be set (macOS 27, root); else only the steps.
    pub exact: bool,
    /// macOS is charging to 100% once, over the limit.
    pub full_charge_override: bool,
    /// The last limit BoldOS wrote and still holds (its state folder); None when it holds none.
    pub target: Option<u8>,
    /// The owner changed the limit while BoldOS held it: BoldOS stepped back at this `battery.limit`.
    pub stepped_back: Option<u8>,
}

pub fn parse_status(line: &str) -> Result<Status, String> {
    let v = json::parse(line.trim()).map_err(|e| format!("bold-power gave no JSON: {e}"))?;
    let window = v.field("window").and_then(Value::as_arr).and_then(|a| {
        Some((
            u8::try_from(a.first()?.as_f64()? as i64).ok()?,
            u8::try_from(a.get(1)?.as_f64()? as i64).ok()?,
        ))
    });
    Ok(Status {
        percent: v.num_of("percent"),
        charging: v.field("charging").and_then(Value::as_bool),
        on_ac: v.field("on_ac").and_then(Value::as_bool),
        temp_c: v.num_of("temp_c"),
        family: v
            .str_of("family")
            .ok_or("bold-power charge status has no family")?,
        native_limit: v.num_of("native_limit").map(|x| x as u8),
        window,
        gated: v
            .field("gated")
            .and_then(Value::as_arr)
            .is_some_and(|a| !a.is_empty()),
        native: v.field("native").map(|n| Native {
            supported: n.field("supported").and_then(Value::as_bool) == Some(true),
            enabled: n.field("enabled").and_then(Value::as_bool) == Some(true),
            limit: n.num_of("limit").map(|x| x as u8),
            steps: n
                .field("steps")
                .and_then(Value::as_arr)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_f64().map(|f| f as u8))
                        .collect()
                })
                .unwrap_or_default(),
            exact: n.field("exact").and_then(Value::as_bool) == Some(true),
            full_charge_override: n.field("override").and_then(Value::as_bool) == Some(true),
            target: n.num_of("target").map(|x| x as u8),
            stepped_back: n.num_of("stepped_back").map(|x| x as u8),
        }),
    })
}

/// What a `charge set` or `set-window` came to (the exit codes of `bold-power charge`).
#[derive(Clone, Debug, PartialEq)]
pub enum SetResult {
    Ok,
    NotRoot,
    KeysAbsent,
    Refused,
    WrongFamily,
    Failed(String),
}

fn set_result(code: i32) -> SetResult {
    match code {
        0 => SetResult::Ok,
        65 => SetResult::NotRoot,
        66 => SetResult::KeysAbsent,
        67 => SetResult::Refused,
        68 => SetResult::WrongFamily,
        c => SetResult::Failed(format!("bold-power charge exited {c}")),
    }
}

/// Everything the controller touches, so a test can stand a fake in.
pub trait Io {
    fn settings(&mut self) -> Settings;
    fn status(&mut self) -> Result<Status, String>;
    fn set_charging(&mut self, on: bool) -> SetResult;
    fn set_window(&mut self, lower: u8, upper: u8) -> SetResult;
    /// The native family: assert the limit (`charge set-limit`). `set_charging(true)` is its release too (and the SMC
    /// "on"); `release_native` is the release alone, a no-op where BoldOS holds no native limit.
    fn set_limit(&mut self, limit: u8) -> SetResult;
    fn release_native(&mut self) -> SetResult;
    /// The owner changed the limit while BoldOS held it: drop BoldOS's copy and keep a marker at `limit`.
    fn forget(&mut self, limit: u8) -> SetResult;
    fn conflict(&mut self) -> Option<String>;
}

struct RealIo {
    bin: PathBuf,
    /// The controller's state folder, given to `bold-power` so that it and every fail-safe caller use one owner file.
    dir: Option<PathBuf>,
    /// A pass without root writes nothing: it only says what it would do.
    dry: bool,
}

impl RealIo {
    fn charge(&self, args: &[&str]) -> (i32, String) {
        let mut c = Command::new(&self.bin);
        c.arg("charge");
        if let Some(d) = &self.dir {
            c.arg("--state-dir").arg(d);
        }
        c.args(args);
        let o = exec::run(c, Duration::from_secs(10), exec::Opts::default());
        (o.code.unwrap_or(-1), o.stdout)
    }
}

impl Io for RealIo {
    fn settings(&mut self) -> Settings {
        let p = Path::new(bold_proto::paths::STATE).join("decisions.json");
        let prefs = std::fs::read_to_string(p)
            .ok()
            .and_then(|t| json::parse(&t).ok())
            .and_then(|v| v.get("prefs").cloned());
        Settings::from_prefs(&|k| prefs.as_ref().and_then(|m| m.str_of(k)))
    }
    fn status(&mut self) -> Result<Status, String> {
        let (code, out) = self.charge(&["status"]);
        if code != 0 {
            return Err(format!("bold-power charge status exited {code}"));
        }
        parse_status(&out)
    }
    fn set_charging(&mut self, on: bool) -> SetResult {
        if self.dry {
            return SetResult::Ok;
        }
        set_result(self.charge(&["set", if on { "on" } else { "off" }]).0)
    }
    fn set_window(&mut self, lower: u8, upper: u8) -> SetResult {
        if self.dry {
            return SetResult::Ok;
        }
        set_result(
            self.charge(&["set-window", &lower.to_string(), &upper.to_string()])
                .0,
        )
    }
    fn set_limit(&mut self, limit: u8) -> SetResult {
        if self.dry {
            return SetResult::Ok;
        }
        set_result(self.charge(&["set-limit", &limit.to_string()]).0)
    }
    fn release_native(&mut self) -> SetResult {
        if self.dry {
            return SetResult::Ok;
        }
        match self.charge(&["release"]).0 {
            // 66 no native limit, 68 an SMC family is usable: nothing native to release.
            66 | 68 => SetResult::Ok,
            c => set_result(c),
        }
    }
    fn forget(&mut self, limit: u8) -> SetResult {
        if self.dry {
            return SetResult::Ok;
        }
        set_result(self.charge(&["forget", &limit.to_string()]).0)
    }
    fn conflict(&mut self) -> Option<String> {
        real_conflict()
    }
}

// ── one pass ──────────────────────────────────────────────────────────────────────────────────────

/// What BoldOS believes it did to the charge hardware. `write` changes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Held {
    /// This process wrote nothing and saw no hold of ours: a stop has nothing to undo.
    #[default]
    Untouched,
    /// Charging is on: the last release took, or a pass saw that nothing of ours is held.
    Released,
    /// A hold is in, or may be: a write that holds was tried, or one was found in place.
    Holding,
}

/// The controller's memory between passes.
#[derive(Clone, Debug, Default)]
pub struct State {
    held: Held,
    /// The last decision on a switch family.
    mem: Memory,
    /// Passes left before a refused hold is tried again.
    backoff: u32,
}

/// What one pass wants done with the hardware.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// No hold of ours is wanted, and none is in place: nothing is written.
    Nothing,
    /// Our hold is in place: nothing is written.
    Keep,
    Off,
    Window(u8, u8),
    Limit(u8),
    /// Charging on (on the native family, the owner's own limit back too).
    On,
    /// The native limit alone.
    Release,
    /// The owner changed the limit: drop BoldOS's copy, and leave a marker at this `battery.limit`.
    Forget(u8),
}

impl Action {
    /// A write that limits charging. Only these wait after a refusal.
    fn holds(self) -> bool {
        matches!(self, Action::Off | Action::Window(..) | Action::Limit(_))
    }
}

/// Every write of a pass, and what it does to `held`. A write that holds may be partly in whatever it answers (a
/// read-back that differs); only a release that took says that charging is on.
fn write(io: &mut dyn Io, state: &mut State, w: Action) -> SetResult {
    let r = match w {
        Action::Nothing => {
            if state.held == Held::Holding {
                state.held = Held::Released;
            }
            return SetResult::Ok;
        }
        Action::Keep => {
            state.held = Held::Holding;
            return SetResult::Ok;
        }
        Action::Off => io.set_charging(false),
        Action::Window(lower, upper) => io.set_window(lower, upper),
        Action::Limit(limit) => io.set_limit(limit),
        Action::On => io.set_charging(true),
        Action::Release => io.release_native(),
        Action::Forget(limit) => io.forget(limit),
    };
    if w.holds() {
        state.held = Held::Holding;
    } else if r == SetResult::Ok {
        state.held = Held::Released;
    }
    r
}

/// What one pass found and did: written to `status.json`, read by `boldos battery`.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub state: Phase,
    pub method: String,
    pub detail: String,
    pub conflict: Option<String>,
    pub settings: Settings,
    pub status: Option<Status>,
    /// The native limit BoldOS wrote (state `native-holding`).
    pub target: Option<u8>,
}

impl Report {
    /// The same pass with another answer.
    fn instead(mut self, state: Phase, detail: &str, target: Option<u8>) -> Report {
        self.state = state;
        self.detail = detail.to_string();
        self.target = target;
        self
    }
}

fn method_of(family: &str) -> &'static str {
    match family {
        "bf" => "firmware window (bfF0, bfD0, bfE0)",
        "CHTE" => "charge switch CHTE",
        "CH0B+CH0C" => "charge switch CH0B and CH0C",
        "native" => "macOS native charge limit (PowerUI)",
        _ => "none",
    }
}

/// The fail-safe: charging on. Idempotent. A write that did not take leaves the hold known, so that it is tried again.
pub fn fail_safe(io: &mut dyn Io, state: &mut State) -> SetResult {
    state.mem = Memory::default();
    write(io, state, Action::On)
}

fn report(
    settings: &Settings,
    state: Phase,
    method: &str,
    detail: String,
    conflict: Option<String>,
    status: Option<Status>,
) -> Report {
    Report {
        state,
        method: method.to_string(),
        detail,
        conflict,
        settings: settings.clone(),
        status,
        target: None,
    }
}

/// What the write of a pass came to: `done` when it took, else why not. A refused hold waits an hour, and a write that
/// failed turns charging on. `kept` is the native limit that BoldOS had written.
fn outcome(
    io: &mut dyn Io,
    state: &mut State,
    w: Action,
    r: SetResult,
    done: Report,
    refusal: &str,
    kept: Option<u8>,
) -> Report {
    match r {
        SetResult::Ok => done,
        SetResult::Refused | SetResult::WrongFamily | SetResult::KeysAbsent => {
            if w.holds() {
                state.backoff = REFUSED_PASSES;
            }
            done.instead(Phase::Refused, refusal, kept)
        }
        SetResult::NotRoot => done.instead(Phase::Error, "charge control needs root", kept),
        SetResult::Failed(e) => {
            fail_safe(io, state);
            done.instead(Phase::Error, &e, None)
        }
    }
}

/// One pass on the native family. macOS does the hold: a pass asserts the target when the limit is wanted and releases
/// (the owner's own setting is put back) when it is not (limit off, 100, portable). There is no sail band, no switch and
/// no heat pause (releasing would raise the charge toward the owner's limit). Rules:
/// - the owner wins: if the limit is no longer the one BoldOS wrote and macOS is not charging to 100% once, the owner
///   changed it in System Settings. BoldOS drops its copy, says `owner-set`, and holds again only when `battery.limit`
///   changes (or the module is applied again, which clears the marker);
/// - a limit that could not be read changes nothing: BoldOS keeps its hold and its copy, and reads again on the next pass;
/// - while macOS charges to 100% once (`native-override`) nothing is written;
/// - a write is made only when the status differs; a refused `set-limit` is not tried again for an hour, but a release
///   is tried on every pass, and a refusal never forgets that BoldOS holds the limit.
fn native_pass(
    io: &mut dyn Io,
    state: &mut State,
    settings: Settings,
    st: Status,
    portable: bool,
) -> Report {
    const REFUSAL: &str = "macOS refused the native charge limit write";
    const UNREAD: &str = "macOS's charge limit could not be read; BoldOS's limit stays as it was";
    // A stop releases on this family whatever the passes find: a restarted controller may find a limit in place.
    if state.held == Held::Untouched {
        state.held = Held::Released;
    }
    let method = method_of(&st.family);
    let nat = st.native.clone().unwrap_or_default();
    let target = settings
        .limit
        .and_then(|l| native_target(l, nat.exact, &nat.steps));
    let done = report(
        &settings,
        Phase::OwnerSet,
        method,
        String::new(),
        None,
        Some(st),
    );
    // No limit is a read that failed: it does not say that the owner changed anything.
    let owner_changed = nat.limit.is_some()
        && nat
            .target
            .is_some_and(|t| !(nat.enabled && nat.limit == Some(t)));
    if owner_changed
        && !nat.full_charge_override
        && write(io, state, Action::Forget(settings.limit.unwrap_or(100))) == SetResult::Ok
    {
        let detail = "you changed the limit in System Settings; BoldOS stepped back";
        return done.instead(Phase::OwnerSet, detail, None);
    }
    let stepped_back = settings.limit.is_some() && nat.stepped_back == settings.limit;
    let (w, phase, detail, tgt) = match target {
        Some(_) if stepped_back => (
            Action::Nothing,
            Phase::OwnerSet,
            "you changed the limit in System Settings; BoldOS stepped back until battery.limit changes",
            None,
        ),
        Some(_) if nat.full_charge_override => (
            if nat.target.is_some() {
                Action::Keep
            } else {
                Action::Nothing
            },
            Phase::NativeOverride,
            "macOS is charging to 100% once; the limit is asserted again after it",
            nat.target,
        ),
        Some(_) if nat.limit.is_none() && nat.target.is_some() => {
            (Action::Keep, Phase::Error, UNREAD, nat.target)
        }
        Some(t) if nat.enabled && nat.limit == Some(t) && nat.target == Some(t) => {
            (Action::Keep, Phase::NativeHolding, "", Some(t))
        }
        Some(t) => (Action::Limit(t), Phase::NativeHolding, "", Some(t)),
        // Every pass: a release without a saved owner copy is a cheap no-op.
        None => {
            let detail = if portable {
                "this MacBook is portable (laptop.use): no charge limit, your own setting is back"
            } else {
                ""
            };
            (Action::Release, Phase::Released, detail, None)
        }
    };
    if w.holds() && state.backoff > 0 {
        state.backoff -= 1;
        return done.instead(Phase::Refused, REFUSAL, nat.target);
    }
    let r = write(io, state, w);
    let done = done.instead(phase, detail, tgt);
    outcome(io, state, w, r, done, REFUSAL, nat.target)
}

/// What a stop does: charging back on (on the native family, the owner's own limit back), unless this controller has
/// nothing to undo. A release that does not take is tried once more; the answer is that of the last try.
pub fn on_stop(io: &mut dyn Io, state: &mut State, panicked: bool) -> SetResult {
    if state.held == Held::Untouched && !panicked {
        return SetResult::Ok;
    }
    match fail_safe(io, state) {
        SetResult::Ok => SetResult::Ok,
        _ => fail_safe(io, state),
    }
}

/// One pass. Any error turns charging back on.
pub fn pass(io: &mut dyn Io, state: &mut State) -> Report {
    let mut settings = io.settings();
    // Read each pass: `boldos prefs set laptop.use portable` releases a running controller within one tick.
    let portable = !settings.stationary;
    if portable {
        settings.limit = None;
    }
    let mk = |state: Phase,
              method: &str,
              detail: String,
              conflict: Option<String>,
              status: Option<Status>| {
        report(&settings, state, method, detail, conflict, status)
    };
    if let Some(who) = io.conflict() {
        // Another tool owns charging: write nothing, except to undo our own hold. A native limit of ours is released
        // on every pass (a no-op when BoldOS holds none; it says nothing about a switch, so `held` stays).
        if state.held == Held::Holding {
            fail_safe(io, state);
        }
        io.release_native();
        return mk(
            Phase::Conflict,
            "none",
            format!("another tool controls charging: {who}"),
            Some(who),
            None,
        );
    }
    let st = match io.status() {
        Ok(st) => st,
        Err(e) => {
            fail_safe(io, state);
            return mk(Phase::Error, "none", e, None, None);
        }
    };
    let method = method_of(&st.family);
    if st.family == "none" || st.percent.is_none() {
        // No charge keys (or no battery): nothing to write. A hold of ours from before is undone.
        if state.held == Held::Holding {
            fail_safe(io, state);
        }
        io.release_native();
        let (kind, detail) = if st.percent.is_none() {
            (Phase::NoKeys, "this Mac has no battery")
        } else if st.gated {
            (Phase::Refused, "this macOS hides the SMC charge keys")
        } else {
            (
                Phase::NoKeys,
                "this Mac has no charge keys that BoldOS can use",
            )
        };
        return mk(kind, "none", detail.to_string(), None, Some(st));
    }
    if st.family == "native" {
        return native_pass(io, state, settings, st, portable);
    }
    // The back-off after a refused hold gates the writes that hold, never a release.
    let waiting = state.backoff > 0;
    state.backoff = state.backoff.saturating_sub(1);
    let on_ac = st.on_ac.unwrap_or(false);
    let (w, phase, mem) = if st.family == "bf" {
        // The firmware holds the window itself. Write it once; re-check it on each pass. The heat pause needs a
        // switch, and the firmware window has none, so it does not apply here.
        let (w, phase) = match window_for(&settings).filter(|_| on_ac) {
            Some(window) if st.window == Some(window) => (Action::Keep, Phase::Holding),
            Some((lower, upper)) => (Action::Window(lower, upper), Phase::Holding),
            None if st.window.is_some() => (Action::On, Phase::Released),
            None => (Action::Nothing, Phase::Released),
        };
        (w, phase, state.mem)
    } else {
        let d = decide(&settings, st.percent, on_ac, st.temp_c, state.mem);
        let w = match d.want {
            // Every pass: a hibernation resets the key.
            Want::Off => Action::Off,
            Want::On if state.held != Held::Released => Action::On,
            Want::On => Action::Nothing,
        };
        let mem = Memory {
            want: d.want,
            heat: d.heat,
        };
        (w, d.state, mem)
    };
    let detail = if portable {
        "this MacBook is portable (laptop.use): no charge limit, charging is on"
    } else {
        ""
    };
    let done = mk(phase, method, detail.to_string(), None, Some(st));
    const REFUSAL: &str = "this macOS refuses charge control";
    if w.holds() && waiting {
        return done.instead(Phase::Refused, REFUSAL, None);
    }
    state.mem = mem;
    let r = write(io, state, w);
    outcome(io, state, w, r, done, REFUSAL, None)
}

impl Report {
    /// The status file: one JSON object.
    pub fn to_json(&self, now: i64) -> Value {
        let st = self.status.as_ref();
        obj(vec![
            ("t", n(now as f64)),
            ("state", s(self.state.as_str())),
            ("method", s(&self.method)),
            ("detail", s(&self.detail)),
            ("conflict", opt_s(&self.conflict)),
            ("limit", opt_n(self.settings.limit.map(f64::from))),
            ("sail", n(f64::from(self.settings.sail))),
            ("max_temp", n(self.settings.max_temp)),
            ("percent", opt_n(st.and_then(|x| x.percent))),
            (
                "charging",
                st.and_then(|x| x.charging).map_or(Value::Null, b),
            ),
            ("temp_c", opt_n(st.and_then(|x| x.temp_c))),
            ("target", opt_n(self.target.map(f64::from))),
        ])
    }
}

// ── the controller loop ───────────────────────────────────────────────────────────────────────────

/// Where the status file is: `BOLD_BATTERY_DIR`, else `/var/boldos-root/battery` (the root tree's folder) when it
/// exists, else under the home.
pub fn status_dir() -> Result<PathBuf, String> {
    dirs::module(
        "BOLD_BATTERY_DIR",
        Some(bold_proto::paths::ROOT_DATA),
        "battery",
    )
    .ok_or_else(|| "HOME is not set".to_string())
}

fn write_status(dir: &Path, r: &Report, now: i64) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = dir.join("status.json.new");
    let text = json::to_string(&r.to_json(now));
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::rename(&tmp, dir.join("status.json"));
    }
}

fn one_line(r: &Report) -> String {
    let st = r.status.as_ref();
    format!(
        "{}% {} limit {}: {}{}{}",
        st.and_then(|x| x.percent)
            .map_or("?".to_string(), |p| format!("{p:.0}")),
        match st.and_then(|x| x.charging) {
            Some(true) => "charging",
            Some(false) => "not charging",
            None => "?",
        },
        r.settings
            .limit
            .map_or("off".to_string(), |l| format!("{l}%")),
        r.state.as_str(),
        if r.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", r.detail)
        },
        if r.method == "none" {
            String::new()
        } else {
            format!(" [{}]", r.method)
        },
    )
}

/// `battery run [--once]`. 0 on a clean stop, 70 when a stop could not turn charging on.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let once = args.iter().any(|a| a == "--once");
    let root = nix::unistd::getuid().is_root();
    if !once && !root {
        let _ = writeln!(
            err,
            "boldos: battery run needs root (the root supervisor tree runs it); try --once"
        );
        return 77;
    }
    let Some(bin) = crate::energy::reader_path() else {
        let _ = writeln!(err, "boldos: bold-power was not found (BOLD_POWER_BIN)");
        return 69;
    };
    let mut io = RealIo {
        bin,
        dir: status_dir().ok(),
        dry: !root,
    };
    let mut state = State::default();
    if once {
        let r = pass(&mut io, &mut state);
        let _ = writeln!(out, "{}", one_line(&r));
        if !root {
            let _ = writeln!(out, "not root: nothing was written");
        }
        return 0;
    }
    let dir = match status_dir() {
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
    let Some(stops) = child::catch_stops() else {
        let _ = writeln!(err, "boldos: cannot catch the stop signals; not starting");
        return 70;
    };
    // A panic must still turn charging back on, so the loop runs inside catch_unwind.
    let looped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop_passes(&mut io, &mut state, &dir, &stops)
    }));
    let released = on_stop(&mut io, &mut state, looped.is_err());
    let _ = match &released {
        SetResult::Ok => writeln!(err, "boldos: battery run stopped; charging is on"),
        why => writeln!(
            err,
            "boldos: battery run stopped, but charging could not be turned on ({why:?}); the limit may still be in place"
        ),
    };
    if looped.is_err() || released != SetResult::Ok {
        70
    } else {
        0
    }
}

fn loop_passes(
    io: &mut dyn Io,
    state: &mut State,
    dir: &Path,
    stops: &Receiver<nix::sys::signal::Signal>,
) {
    loop {
        let r = pass(io, state);
        write_status(dir, &r, bold_proto::time::now_s() as i64);
        match stops.recv_timeout(Duration::from_secs(TICK_S)) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    }
}

// ── the verb ──────────────────────────────────────────────────────────────────────────────────────

fn prefs_via_helper(helper: &dyn Helper) -> (Settings, Option<String>) {
    match helper::prefs(helper) {
        Some(get) => (Settings::from_prefs(&get), None),
        None => (
            Settings::default(),
            Some("the preferences could not be read: the defaults are used".to_string()),
        ),
    }
}

/// The controller's last report, if it wrote one in the last five minutes.
fn fresh_report(dir: &Path, now: i64) -> Option<Value> {
    let p = dir.join("status.json");
    let v = json::parse(&std::fs::read_to_string(p).ok()?).ok()?;
    (0..=FRESH_S)
        .contains(&(now - v.num_of("t")? as i64))
        .then_some(v)
}

/// The answer of the `battery` verb (CLI and MCP). It writes nothing.
pub fn read(helper: &dyn Helper, now: i64) -> Result<Envelope, String> {
    let (settings, note) = prefs_via_helper(helper);
    let live = match crate::energy::reader_path() {
        Some(bin) => {
            let mut c = Command::new(bin);
            c.args(["charge", "status"]);
            let o = exec::run(c, Duration::from_secs(10), exec::Opts::default());
            if o.success() {
                parse_status(&o.stdout)
            } else {
                Err(format!("bold-power charge status {}", o.why()))
            }
        }
        None => Err("bold-power was not found".to_string()),
    };
    let rep = status_dir().ok().and_then(|d| fresh_report(&d, now));
    let conflict = real_conflict();
    let st = live.as_ref().ok();
    let desktop = st.is_some_and(|s| s.percent.is_none());
    let found = if desktop {
        Some(Phase::Desktop)
    } else if conflict.is_some() {
        Some(Phase::Conflict)
    } else if rep.is_some() {
        None
    } else if st.is_some_and(|s| s.family == "none" && s.gated) {
        Some(Phase::Refused)
    } else if st.is_some_and(|s| s.family == "none") {
        // As a normal user the probe may see fewer keys than root does; the controller's report has the last word.
        Some(Phase::NoKeys)
    } else {
        Some(Phase::NotRunning)
    };
    // Without one of these, the word of the controller's report, passed on as it is: a newer release may know more.
    let state = match found {
        Some(p) => p.as_str().to_string(),
        None => rep
            .as_ref()
            .and_then(|r| r.str_of("state"))
            .unwrap_or_default(),
    };
    let phase = Phase::parse(&state);
    let who = conflict.clone().unwrap_or_default();
    // The limit the sentence names: on the native family, the one BoldOS wrote (a step may differ from battery.limit).
    let why_limit = rep
        .as_ref()
        .and_then(|r| r.num_of("target"))
        .map(|x| x as u8)
        .or(settings.limit);
    let mut why = phase.unwrap_or(Phase::NotRunning).why(
        why_limit,
        settings.sail,
        st.and_then(|s| s.temp_c),
        settings.max_temp,
        &who,
    );
    let method = match (&rep, st) {
        (Some(r), _) => r.str_of("method").unwrap_or_default(),
        (None, Some(s)) => method_of(&s.family).to_string(),
        _ => "none".to_string(),
    };
    let on_native = method.contains("native");
    if on_native && phase == Some(Phase::Refused) {
        why = "macOS refused the native charge limit write".to_string();
    }
    let detail = rep
        .as_ref()
        .and_then(|r| r.str_of("detail"))
        .unwrap_or_default();
    // An error that kept the native limit did not turn charging on.
    let kept = rep.as_ref().is_some_and(|r| r.num_of("target").is_some());
    if on_native && phase == Some(Phase::Error) && kept {
        why.clone_from(&detail);
    }
    let native_target = settings.limit.filter(|l| *l < 100).map(apple_step);
    let mut info: Vec<String> = Vec::new();
    if let Some(n) = note {
        info.push(n);
    }
    if matches!(phase, Some(Phase::Refused | Phase::NoKeys)) && !on_native {
        if let Some(t) = native_target {
            info.push(format!(
                "set System Settings > Battery > Charge Limit to {t}% (Apple's own limit; BoldOS does not set it)"
            ));
        }
    }
    if phase == Some(Phase::NotRunning) {
        info.push(
            "the battery module is not applied or not running; run `boldos module repair battery`"
                .to_string(),
        );
    }
    let mut data = obj(vec![
        ("state", s(&state)),
        ("why", s(&why)),
        ("method", s(&method)),
        ("percent", opt_n(st.and_then(|x| x.percent))),
        (
            "charging",
            st.and_then(|x| x.charging).map_or(Value::Null, b),
        ),
        ("on_ac", st.and_then(|x| x.on_ac).map_or(Value::Null, b)),
        ("temp_c", opt_n(st.and_then(|x| x.temp_c))),
        ("limit", opt_n(settings.limit.map(f64::from))),
        ("sail", n(f64::from(settings.sail))),
        ("max_temp", n(settings.max_temp)),
        (
            "native_limit",
            opt_n(st.and_then(|x| x.native_limit).map(f64::from)),
        ),
        ("native_target", opt_n(native_target.map(f64::from))),
        ("detail", s(&detail)),
        ("conflict", opt_s(&conflict)),
        ("controller_running", b(rep.is_some())),
        ("info", arr(info.iter().map(|i| s(i)).collect())),
    ]);
    if let Err(e) = &live {
        data.set("error", s(e));
    }
    if let Some((weak, left)) = crate::low_battery::facts() {
        data.set("weak_charger", b(weak));
        data.set("minutes_left", left);
    }
    let mut e = Envelope::new("battery", true);
    e.data = Some(data);
    Ok(e)
}

/// The text view of the answer.
pub fn view(d: &Value) -> String {
    let mut t = String::new();
    if d.str_of("state").as_deref() == Some("desktop") {
        t.push_str("battery  none: this Mac has no battery\n");
        return t;
    }
    let pct = d
        .num_of("percent")
        .map_or("?".to_string(), |p| format!("{p:.0}%"));
    let charging = match d.field("charging").and_then(Value::as_bool) {
        Some(true) => "charging",
        Some(false) => "not charging",
        None => "charging state unknown",
    };
    let ac = match d.field("on_ac").and_then(Value::as_bool) {
        Some(true) => ", on AC",
        Some(false) => ", on battery",
        None => "",
    };
    t.push_str(&format!("battery  {pct}, {charging}{ac}\n"));
    if d.field("weak_charger").and_then(Value::as_bool) == Some(true) {
        t.push_str("charger  it gives less than the Mac uses: the battery falls\n");
    }
    if let Some(m) = d.num_of("minutes_left") {
        t.push_str(&format!("left     about {m:.0} min until it is empty\n"));
    }
    t.push_str(&format!(
        "why      {}\n",
        d.str_of("why").unwrap_or_default()
    ));
    t.push_str(&format!(
        "method   {}\n",
        d.str_of("method").unwrap_or_default()
    ));
    if let Some(x) = d.str_of("detail").filter(|x| !x.is_empty()) {
        t.push_str(&format!("detail   {x}\n"));
    }
    if let Some(c) = d.num_of("temp_c") {
        t.push_str(&format!("temp     {c:.1} C\n"));
    }
    match d.num_of("limit") {
        Some(l) => t.push_str(&format!(
            "limit    {l:.0}% (sail {:.0}, heat pause above {:.0} C; the heat pause and the sail band are for the SMC families only)\n",
            d.num_of("sail").unwrap_or(0.0),
            d.num_of("max_temp").unwrap_or(0.0)
        )),
        None => t.push_str("limit    off (battery.limit)\n"),
    }
    t.push_str(&format!(
        "native   {}\n",
        d.num_of("native_limit")
            .map_or("no Apple Charge Limit found".to_string(), |l| format!(
                "{l:.0}% (Apple's own Charge Limit)"
            ))
    ));
    for i in d
        .field("info")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
    {
        if let Some(x) = i.as_str() {
            t.push_str(&format!("info     {x}\n"));
        }
    }
    if let Some(e) = d.str_of("error") {
        t.push_str(&format!("note     {e}\n"));
    }
    t
}

// ── tests ─────────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn st(limit: u8) -> Settings {
        Settings {
            limit: Some(limit),
            sail: 5,
            max_temp: 40.0,
            stationary: true,
        }
    }

    #[test]
    fn the_band_holds_off_at_the_limit_and_resumes_five_below() {
        let s = st(80);
        let mut m = Memory::default();
        let mut seq = vec![];
        for p in [70.0, 79.0, 80.0, 78.0, 76.0, 75.0, 77.0, 80.0] {
            let d = decide(&s, Some(p), true, Some(30.0), m);
            m = Memory {
                want: d.want,
                heat: d.heat,
            };
            seq.push((d.want == Want::Off, d.state.as_str()));
        }
        let off = |b| b;
        assert_eq!(
            seq,
            vec![
                (off(false), "charging"),
                (false, "charging"),
                (true, "holding"),
                (true, "sailing"),
                (true, "sailing"),
                (false, "charging"),
                (false, "charging"),
                (true, "holding"),
            ]
        );
        // Unplugged, no reading, or limit off: charging on.
        assert_eq!(decide(&s, Some(95.0), false, None, m).want, Want::On);
        assert_eq!(decide(&s, None, true, None, m).want, Want::On);
        let off_pref = Settings {
            limit: None,
            ..s.clone()
        };
        assert_eq!(decide(&off_pref, Some(99.0), true, None, m).want, Want::On);
    }

    #[test]
    fn heat_pauses_charging_until_three_degrees_below() {
        let s = st(80);
        let m0 = Memory::default();
        let hot = decide(&s, Some(50.0), true, Some(41.0), m0);
        assert_eq!((hot.want, hot.state), (Want::Off, Phase::HeatPause));
        let m1 = Memory {
            want: hot.want,
            heat: hot.heat,
        };
        // 38 C is inside the band: still paused. 37 C ends it.
        assert_eq!(
            decide(&s, Some(50.0), true, Some(38.0), m1).state,
            Phase::HeatPause
        );
        let cool = decide(&s, Some(50.0), true, Some(37.0), m1);
        assert_eq!((cool.want, cool.heat), (Want::On, false));
        // No temperature reading: no heat pause.
        assert!(!decide(&s, Some(50.0), true, None, m1).heat);
    }

    #[test]
    fn the_prefs_default_and_the_apple_step() {
        let none = |_: &str| None;
        assert_eq!(
            Settings::from_prefs(&none),
            Settings {
                stationary: false,
                ..Settings::default()
            }
        );
        let get = |k: &str| match k {
            "battery.limit" => Some("off".to_string()),
            "battery.sail" => Some("8".to_string()),
            "battery.max-temp" => Some("junk".to_string()),
            _ => None,
        };
        let s = Settings::from_prefs(&get);
        assert_eq!((s.limit, s.sail, s.max_temp), (None, 8, 40.0));
        assert_eq!(
            Settings::from_prefs(&|_| Some("auto".to_string())).limit,
            Some(80)
        );
        assert_eq!([60, 80, 81, 85, 99].map(apple_step), [80, 80, 85, 85, 100]);
        assert_eq!(window_for(&st(80)), Some((75, 80)));
        assert_eq!(window_for(&st(100)), None);
    }

    #[test]
    fn another_controller_counts_only_when_its_daemon_is_loaded() {
        let al = "/Library/LaunchDaemons/com.apphousekitchen.aldente-pro.helper.plist";
        let exists = |p: &str| p == al;
        let yes = |_: &str| true;
        let no = |_: &str| false;
        assert_eq!(
            find_conflict(&exists, &yes, &no),
            Some("AlDente".to_string())
        );
        assert_eq!(
            find_conflict(&exists, &no, &no),
            None,
            "installed but not loaded"
        );
        assert_eq!(find_conflict(&|_| false, &yes, &yes), None);
    }

    #[test]
    fn the_status_line_parses_and_a_window_is_read() {
        let line = r#"{"charging":false,"family":"bf","keys":["bfF0"],"native_limit":100,"on_ac":true,"percent":80.0,"t":1.0,"temp_c":null,"window":[75,80]}"#;
        let s = parse_status(line).unwrap();
        assert_eq!(
            (
                s.percent,
                s.charging,
                s.family.as_str(),
                s.native_limit,
                s.window,
                s.temp_c
            ),
            (
                Some(80.0),
                Some(false),
                "bf",
                Some(100),
                Some((75, 80)),
                None
            )
        );
        assert!(parse_status("junk").is_err());
        // macOS 27 beta 4+ on a MacBook Pro: the bf* keys are listed but hidden, even to root. That is "refused".
        let hidden = r#"{"charging":true,"family":"none","gated":["bfF0","bfD0","bfE0"],"keys":[],"native_limit":100,"on_ac":true,"percent":82.0,"t":1.0,"temp_c":34.9,"window":null}"#;
        let s = parse_status(hidden).unwrap();
        assert!(s.gated);
        let mut io = Fake::new("none", 82.0);
        io.status = Ok(s);
        let r = pass(&mut io, &mut State::default());
        assert_eq!(r.state, Phase::Refused);
        assert!(io.writes.is_empty());
    }

    /// A fake: records every write; the status and the conflict are set by the test.
    struct Fake {
        settings: Settings,
        status: Result<Status, String>,
        conflict: Option<String>,
        writes: Vec<String>,
        set: SetResult,
        releases: u32,
        forgets: Vec<u8>,
    }

    impl Fake {
        fn new(family: &str, percent: f64) -> Fake {
            Fake {
                settings: st(80),
                status: Ok(Status {
                    percent: Some(percent),
                    charging: Some(true),
                    on_ac: Some(true),
                    temp_c: Some(30.0),
                    family: family.to_string(),
                    native_limit: Some(100),
                    window: None,
                    gated: false,
                    native: None,
                }),
                conflict: None,
                writes: vec![],
                set: SetResult::Ok,
                releases: 0,
                forgets: vec![],
            }
        }
        fn set_native(&mut self, n: Native) {
            if let Ok(s) = &mut self.status {
                s.native = Some(n);
            }
        }
        fn at(&mut self, percent: f64) {
            if let Ok(s) = &mut self.status {
                s.percent = Some(percent);
            }
        }
    }

    impl Io for Fake {
        fn settings(&mut self) -> Settings {
            self.settings.clone()
        }
        fn status(&mut self) -> Result<Status, String> {
            self.status.clone()
        }
        fn set_charging(&mut self, on: bool) -> SetResult {
            self.writes.push(format!("charging {on}"));
            self.set.clone()
        }
        fn set_window(&mut self, l: u8, u: u8) -> SetResult {
            self.writes.push(format!("window {l} {u}"));
            self.set.clone()
        }
        fn set_limit(&mut self, l: u8) -> SetResult {
            self.writes.push(format!("limit {l}"));
            self.set.clone()
        }
        fn release_native(&mut self) -> SetResult {
            self.releases += 1;
            self.set.clone()
        }
        fn forget(&mut self, l: u8) -> SetResult {
            self.forgets.push(l);
            SetResult::Ok
        }
        fn conflict(&mut self) -> Option<String> {
            self.conflict.clone()
        }
    }

    #[test]
    fn a_switch_mac_writes_on_at_start_off_at_the_limit_and_on_below_the_band() {
        let mut io = Fake::new("CHTE", 70.0);
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::Charging);
        io.at(80.0);
        assert_eq!(pass(&mut io, &mut state).state, Phase::Holding);
        io.at(78.0);
        assert_eq!(pass(&mut io, &mut state).state, Phase::Sailing);
        io.at(75.0);
        assert_eq!(pass(&mut io, &mut state).state, Phase::Charging);
        io.at(76.0);
        pass(&mut io, &mut state);
        assert_eq!(
            io.writes,
            [
                "charging true",
                "charging false",
                "charging false",
                "charging true"
            ]
        );
    }

    #[test]
    fn setting_the_laptop_back_to_portable_releases_a_running_hold() {
        let mut io = Fake::new("CHTE", 85.0);
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::Holding);
        io.settings.stationary = false;
        let r = pass(&mut io, &mut state);
        assert_eq!(r.state, Phase::Released);
        assert_eq!(io.writes.last().unwrap(), "charging true");
        assert!(r.detail.contains("portable"));
        // The pref's `auto` is portable too.
        assert!(!Settings::from_prefs(&|_| Some("auto".to_string())).stationary);
        assert!(
            Settings::from_prefs(&|k| (k == "laptop.use").then(|| "stationary".to_string()))
                .stationary
        );
    }

    #[test]
    fn a_firmware_window_is_written_once_and_rechecked() {
        let mut io = Fake::new("bf", 80.0);
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::Holding);
        // The firmware kept the window: no second write.
        if let Ok(s) = &mut io.status {
            s.window = Some((75, 80));
        }
        pass(&mut io, &mut state);
        assert_eq!(io.writes, ["window 75 80"]);
        // Something reset it (a hibernation): it is written again.
        if let Ok(s) = &mut io.status {
            s.window = None;
        }
        pass(&mut io, &mut state);
        assert_eq!(io.writes, ["window 75 80", "window 75 80"]);
    }

    #[test]
    fn every_error_path_turns_charging_back_on() {
        // A status that cannot be read: charging on.
        let mut io = Fake::new("CHTE", 90.0);
        let mut state = State::default();
        pass(&mut io, &mut state);
        assert_eq!(io.writes.last().unwrap(), "charging false");
        io.status = Err("bold-power charge status exited 1".to_string());
        let r = pass(&mut io, &mut state);
        assert_eq!(
            (r.state, io.writes.last().unwrap().as_str()),
            (Phase::Error, "charging true")
        );
        // The explicit fail-safe on exit.
        let mut io = Fake::new("CHTE", 90.0);
        let mut state = State::default();
        pass(&mut io, &mut state);
        assert_eq!(state.held, Held::Holding);
        fail_safe(&mut io, &mut state);
        assert_eq!(io.writes.last().unwrap(), "charging true");
        // The limit turned off: charging on again.
        io.settings.limit = None;
        pass(&mut io, &mut state);
        assert_eq!(io.writes.last().unwrap(), "charging true");
        // Another tool is present: nothing is written (a hold of ours is undone once).
        let mut io = Fake::new("CHTE", 90.0);
        io.conflict = Some("AlDente".to_string());
        let mut state = State::default();
        let r = pass(&mut io, &mut state);
        assert_eq!((r.state, io.writes.len()), (Phase::Conflict, 0));
        // A refused write is reported and not repeated for an hour.
        let mut io = Fake::new("CHTE", 90.0);
        io.set = SetResult::Refused;
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::Refused);
        pass(&mut io, &mut state);
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn a_refused_or_failed_write_never_forgets_a_hold() {
        for bad in [SetResult::Refused, SetResult::Failed("x".to_string())] {
            // The release fails, or the repeat of the hold fails before the release: the release is still written.
            for release_fails in [true, false] {
                let mut io = Fake::new("CHTE", 90.0);
                let mut state = State::default();
                assert_eq!(pass(&mut io, &mut state).state, Phase::Holding);
                io.set = bad.clone();
                io.settings.stationary = !release_fails;
                pass(&mut io, &mut state);
                pass(&mut io, &mut state);
                io.settings.stationary = false;
                io.set = SetResult::Ok;
                io.writes.clear();
                let r = pass(&mut io, &mut state);
                assert_eq!(
                    (r.state, io.writes.as_slice()),
                    (Phase::Released, &["charging true".to_string()][..]),
                    "{bad:?}, release fails: {release_fails}"
                );
            }
        }
        // The first release of a controller (after one that was killed with charging off) is refused: still written.
        let mut io = Fake::new("CHTE", 70.0);
        io.set = SetResult::Refused;
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::Refused);
        io.set = SetResult::Ok;
        assert_eq!(pass(&mut io, &mut state).state, Phase::Charging);
        assert_eq!(io.writes, ["charging true", "charging true"]);
    }

    #[test]
    fn a_refused_hold_says_refused_until_it_is_tried_again() {
        for family in ["CHTE", "bf"] {
            let mut io = Fake::new(family, 90.0);
            io.set = SetResult::Refused;
            let mut state = State::default();
            for i in 1..=60 {
                assert_eq!(
                    pass(&mut io, &mut state).state,
                    Phase::Refused,
                    "{family} pass {i}"
                );
            }
            assert_eq!(io.writes.len(), 1, "{family}: not repeated for an hour");
            pass(&mut io, &mut state);
            pass(&mut io, &mut state);
            assert_eq!(io.writes.len(), 2, "{family}: tried again after it");
        }
    }

    #[test]
    fn the_view_says_the_state_the_method_and_the_native_limit() {
        let mut io = Fake::new("CHTE", 80.0);
        let mut state = State::default();
        let r = pass(&mut io, &mut state);
        let j = r.to_json(10);
        assert_eq!(j.str_of("state").as_deref(), Some("holding"));
        assert_eq!(j.num_of("limit"), Some(80.0));
        assert_eq!(
            Phase::Holding.why(Some(80), 5, None, 40.0, ""),
            "held at 80%"
        );
        assert!(Phase::Conflict
            .why(Some(80), 5, None, 40.0, "AlDente")
            .contains("AlDente"));
        assert!(Phase::Refused
            .why(Some(80), 5, None, 40.0, "")
            .contains("use the native limit"));
    }

    #[test]
    fn a_report_is_a_sign_of_life_for_five_minutes_and_never_from_the_future() {
        let d = std::env::temp_dir().join(format!("boldos-battery-fresh-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("status.json"), r#"{"t":1000,"state":"holding"}"#).unwrap();
        let at = |now| fresh_report(&d, now).is_some();
        assert!(at(1000) && at(1300));
        assert!(!at(1301));
        // The clock was set back after the controller stopped.
        assert!(!at(999));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn native(enabled: bool, limit: Option<u8>, over: bool) -> Native {
        Native {
            supported: true,
            enabled,
            limit,
            steps: vec![80, 85, 90, 95, 100],
            exact: false,
            full_charge_override: over,
            target: None,
            stepped_back: None,
        }
    }

    fn native_fake(n: Native) -> Fake {
        let mut io = Fake::new("native", 70.0);
        io.set_native(n);
        io
    }

    #[test]
    fn the_native_family_asserts_the_step_once_and_macos_does_the_hold() {
        let line = r#"{"charging":true,"family":"native","gated":["bfF0"],"keys":[],"native":{"enabled":false,"exact":false,"limit":100,"override":false,"stepped_back":null,"steps":[80,85,90,95,100],"supported":true,"target":null},"native_limit":100,"on_ac":true,"percent":70.0,"t":1.0,"temp_c":30.0,"window":null}"#;
        let s = parse_status(line).unwrap();
        assert_eq!(s.family, "native");
        assert_eq!(s.native, Some(native(false, Some(100), false)));
        let mut io = Fake::new("native", 70.0);
        io.status = Ok(s);
        io.settings.limit = Some(82);
        let mut state = State::default();
        let r = pass(&mut io, &mut state);
        assert_eq!((r.state, r.target), (Phase::NativeHolding, Some(85)));
        assert_eq!(io.writes, ["limit 85"], "82 rounds up to the step 85");
        // macOS took it and BoldOS recorded it: no second write.
        io.set_native(Native {
            target: Some(85),
            ..native(true, Some(85), false)
        });
        pass(&mut io, &mut state);
        assert_eq!(io.writes, ["limit 85"]);
        // Exact path: the limit itself. 96 to 99 on the steps path has no step: released.
        let mut io = native_fake(Native {
            exact: true,
            ..native(false, None, false)
        });
        pass(&mut io, &mut State::default());
        assert_eq!(io.writes, ["limit 80"]);
        assert_eq!(native_target(97, false, &[80, 85, 90, 95, 100]), None);
        assert_eq!(native_target(9, true, &[]), None);
        let mut io = native_fake(native(false, Some(100), false));
        io.settings.limit = Some(97);
        assert_eq!(pass(&mut io, &mut State::default()).state, Phase::Released);
    }

    #[test]
    fn a_refusal_never_forgets_the_hold_and_a_release_is_retried() {
        let held = Native {
            target: Some(80),
            ..native(true, Some(80), false)
        };
        let mut io = native_fake(held.clone());
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::NativeHolding);
        // Portable, and the release is refused: reported, the hold is still known, and it is retried every pass.
        io.settings.stationary = false;
        io.set = SetResult::Refused;
        assert_eq!(pass(&mut io, &mut state).state, Phase::Refused);
        assert_eq!(pass(&mut io, &mut state).state, Phase::Refused);
        assert_eq!(io.releases, 2, "retried on every pass");
        io.set = SetResult::Ok;
        let r = pass(&mut io, &mut state);
        assert_eq!(r.state, Phase::Released);
        assert_eq!(io.releases, 3);
        // A refused set-limit is not repeated for an hour, and a limit that is off releases at once afterwards.
        let mut io = native_fake(native(false, Some(100), false));
        io.set = SetResult::Refused;
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::Refused);
        pass(&mut io, &mut state);
        assert_eq!(io.writes.len(), 1);
        io.settings.limit = None;
        io.set = SetResult::Ok;
        assert_eq!(pass(&mut io, &mut state).state, Phase::Released);
        assert_eq!(io.releases, 1);
    }

    #[test]
    fn a_restarted_controller_that_finds_the_limit_in_place_releases_on_stop() {
        let held = Native {
            target: Some(80),
            ..native(true, Some(80), false)
        };
        let mut io = native_fake(held);
        let mut state = State::default();
        // Nothing to write (macOS holds it already), but the hold is ours to undo.
        assert_eq!(pass(&mut io, &mut state).state, Phase::NativeHolding);
        assert!(io.writes.is_empty() && state.held == Held::Holding);
        on_stop(&mut io, &mut state, false);
        assert_eq!(io.writes, ["charging true"]);
        // An SMC Mac that never wrote does nothing on stop.
        let mut io = Fake::new("CHTE", 70.0);
        let mut state = State::default();
        io.settings.limit = None;
        pass(&mut io, &mut state);
        let n = io.writes.len();
        let mut st2 = State::default();
        on_stop(&mut io, &mut st2, false);
        assert_eq!(io.writes.len(), n);
    }

    #[test]
    fn a_stop_that_cannot_turn_charging_on_tries_once_more_and_says_so() {
        let mut io = Fake::new("CHTE", 90.0);
        let mut state = State::default();
        pass(&mut io, &mut state);
        io.writes.clear();
        io.set = SetResult::Refused;
        assert_eq!(on_stop(&mut io, &mut state, false), SetResult::Refused);
        assert_eq!(io.writes, ["charging true", "charging true"]);
        // The control: a release that takes is written once.
        io.writes.clear();
        io.set = SetResult::Ok;
        assert_eq!(on_stop(&mut io, &mut state, false), SetResult::Ok);
        assert_eq!(io.writes, ["charging true"]);
    }

    #[test]
    fn the_owner_wins_when_the_limit_is_changed_in_system_settings() {
        let mut io = native_fake(Native {
            target: Some(80),
            ..native(true, Some(90), false)
        });
        let mut state = State::default();
        let r = pass(&mut io, &mut state);
        assert_eq!(r.state, Phase::OwnerSet);
        assert_eq!(
            io.forgets,
            [80],
            "BoldOS drops its copy and writes nothing to macOS"
        );
        assert!(io.writes.is_empty());
        // The marker holds it back while battery.limit is the same.
        io.set_native(Native {
            stepped_back: Some(80),
            ..native(true, Some(90), false)
        });
        assert_eq!(pass(&mut io, &mut state).state, Phase::OwnerSet);
        assert!(io.writes.is_empty() && io.forgets.len() == 1);
        // battery.limit changes: BoldOS holds again.
        io.settings.limit = Some(85);
        assert_eq!(pass(&mut io, &mut state).state, Phase::NativeHolding);
        assert_eq!(io.writes, ["limit 85"]);
        // During macOS's own full charge a different limit is not the owner's change.
        let mut io = native_fake(Native {
            target: Some(80),
            ..native(false, Some(100), true)
        });
        assert_eq!(
            pass(&mut io, &mut State::default()).state,
            Phase::NativeOverride
        );
        assert!(io.forgets.is_empty() && io.writes.is_empty());
    }

    /// A read that failed says nothing about the owner: the hold and the owner's saved setting stay.
    #[test]
    fn a_limit_that_cannot_be_read_is_not_the_owners_change() {
        let unread = Native {
            target: Some(80),
            ..native(false, None, false)
        };
        let mut io = native_fake(unread.clone());
        let mut state = State::default();
        let r = pass(&mut io, &mut state);
        assert!(io.forgets.is_empty() && io.writes.is_empty() && io.releases == 0);
        assert_eq!((r.state, r.target), (Phase::Error, Some(80)));
        assert!(r.detail.contains("could not be read"), "{}", r.detail);
        assert_eq!(state.held, Held::Holding, "a stop still releases it");
        // The next read works.
        io.set_native(Native {
            target: Some(80),
            ..native(true, Some(80), false)
        });
        assert_eq!(pass(&mut io, &mut state).state, Phase::NativeHolding);
        // The owner turns the limit off: released, also without a reading.
        io.set_native(unread);
        io.settings.limit = None;
        assert_eq!(pass(&mut io, &mut state).state, Phase::Released);
        assert!(io.forgets.is_empty() && io.releases == 1);
    }

    #[test]
    fn the_native_family_has_no_heat_pause() {
        let mut io = native_fake(Native {
            target: Some(80),
            ..native(true, Some(80), false)
        });
        if let Ok(s) = &mut io.status {
            s.temp_c = Some(45.0);
        }
        let mut state = State::default();
        assert_eq!(pass(&mut io, &mut state).state, Phase::NativeHolding);
        assert!(io.writes.is_empty(), "no release while hot");
    }
}
