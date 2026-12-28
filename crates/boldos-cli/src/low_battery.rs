//! `boldos battery low [--once]` (`docs/parts/low-battery.md`): the row `low-battery` of the root supervisor tree
//! (`modules/low-battery`), on each laptop. When the charge falls past 20% and 10% it tells every live agent-deck session,
//! with the time that is left. At `battery.sleep-at` (5%) it puts the Mac to sleep, but never while somebody uses it.
//!
//! It goes by the current of the battery, not by "AC Power": on a charger that is too weak macOS says "AC Power" down to 0%
//! and warns nobody. `parse` reads, `step` decides (both pure), `run` does it.

use crate::{child, dirs};
use bold_proto::json::{self, b, n, obj, opt_n, Value};
use bold_proto::{exec, fsx, paths};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant, SystemTime};

/// The charges at which sessions are told, highest first.
const LEVELS: [u8; 2] = [20, 10];
/// The charge must rise this far above a level before that level counts again.
const REARM: u8 = 3;
/// Looks in a row that see the battery fall before anything is done: a charger can drop out for a few seconds.
const LOOKS: usize = 2;
/// Looks whose current is averaged for the time that is left.
const AVERAGED: usize = 6;
/// A smaller current out of a plugged-in battery is noise, in mA.
const NOISE_MA: f64 = 50.0;
const SLEEP_AT: u8 = 5;
/// No key and no pointer for this long, and no sound: nobody uses the Mac (the owner, 2026-12-27: no sleep under a person).
const QUIET_S: u64 = 300;
/// Looks in a row that must find nobody: between two films, or two calls, there is no sound for a moment (seen on a real Mac).
const FREE_LOOKS: u8 = 3;
const TICK: Duration = Duration::from_secs(60);
/// After a wake the battery's numbers can be old for 30 s (its own key `BatteryInvalidWakeSeconds`): no look before this.
const SETTLE: Duration = Duration::from_secs(35);
/// Near a level.
const TICK_LOW: Duration = Duration::from_secs(20);
const LOW: u8 = 25;
const LIMIT: Duration = Duration::from_secs(20);
/// The agents that take a message. Never a plain shell: it would run the text.
const AGENTS: [&str; 5] = ["claude", "codex", "gemini", "opencode", "pi"];

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub percent: u8,
    pub plugged: bool,
    /// Into the battery, in mA; negative: out of it.
    pub ma: f64,
    /// What is in it, and what a full one holds, in mAh.
    pub mah: Option<(f64, f64)>,
    /// What the charger says that it can give.
    pub charger_w: Option<f64>,
}

impl Reading {
    /// Is the battery running down, also behind a charger?
    pub fn drains(&self) -> bool {
        !self.plugged || self.ma <= -NOISE_MA
    }

    /// Minutes until `target` percent at `ma`.
    pub fn minutes_to(&self, target: u8, ma: f64) -> Option<u32> {
        let (now, full) = self.mah?;
        let left = now - full * f64::from(target) / 100.0;
        (ma <= -NOISE_MA && left > 0.0).then(|| (left / -ma * 60.0) as u32)
    }
}

/// `ioreg -rn AppleSmartBattery -w0`. A key is there as `"Key" = 1`, or inside a dictionary as `"Key"=1`. None: no battery.
pub fn parse(text: &str) -> Option<Reading> {
    let word = |key: &str| {
        let (_, rest) = text.split_once(&format!("\"{key}\""))?;
        let rest = rest.trim_start().strip_prefix('=')?.trim_start();
        let end = rest.find([',', '}', ')', '\n']).unwrap_or(rest.len());
        Some(rest[..end].trim())
    };
    let num = |key: &str| {
        let w = word(key)?;
        // A negative number is printed as an unsigned one of 64 bits.
        let i = w.parse::<i64>().ok();
        i.or_else(|| w.parse::<u64>().ok().map(|u| u as i64))
            .map(|x| x as f64)
    };
    // Percent on Apple silicon (the full one is 100), mAh on Intel.
    let full = num("MaxCapacity").filter(|m| *m > 0.0)?;
    let percent = num("CurrentCapacity")? / full * 100.0;
    // An M1 Max on macOS 27 has only the second pair.
    let raw = num("AppleRawCurrentCapacity")
        .zip(num("AppleRawMaxCapacity"))
        .or_else(|| num("RemainingCapacity").zip(num("FullChargeCapacity")));
    Some(Reading {
        percent: percent.clamp(0.0, 100.0) as u8,
        plugged: word("ExternalConnected")? == "Yes",
        ma: num("Amperage")?,
        mah: raw.filter(|(now, full)| *now >= 0.0 && *full > 0.0),
        charger_w: num("Watts").filter(|w| *w > 0.0),
    })
}

pub fn look() -> Option<Reading> {
    let mut c = Command::new("/usr/sbin/ioreg");
    c.args(["-rn", "AppleSmartBattery", "-w0"]);
    let o = exec::run(c, LIMIT, exec::Opts::default());
    o.whole().then(|| parse(&o.stdout)).flatten()
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Memory {
    /// The currents of the last looks in a row that saw the battery fall.
    falls: Vec<f64>,
    /// The lowest level that was told.
    told: Option<u8>,
    /// The charge at the last sleep, or at the wake after it when that is lower. A person who wakes the Mac keeps it until one
    /// percent more is gone.
    slept_at: Option<u8>,
    /// The Mac woke, or this program started, and no look came since.
    woke: bool,
    /// Whether a charger was in at the last look.
    plugged: Option<bool>,
}

impl Memory {
    fn ma(&self) -> f64 {
        self.falls.iter().sum::<f64>() / self.falls.len().max(1) as f64
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Nothing,
    Tell(u8),
    Sleep,
}

fn step(r: &Reading, m: &mut Memory, sleep_at: Option<u8>) -> Act {
    if std::mem::take(&mut m.woke) {
        m.falls.clear();
        if sleep_at.is_some_and(|at| r.percent <= at) {
            m.slept_at = Some(r.percent);
        }
    }
    // A charger that was just put in: the current can still flow out for a moment, and the looks from before do not count.
    if m.plugged.replace(r.plugged) != Some(r.plugged) {
        m.falls.clear();
    }
    if m.slept_at.is_some_and(|p| r.percent >= p + REARM) {
        m.slept_at = None;
    }
    // After a charge to 14% the 10% line counts again, and the 20% line does not.
    m.told = LEVELS
        .into_iter()
        .filter(|l| m.told.is_some_and(|t| *l >= t) && r.percent < l + REARM)
        .min();
    if !r.drains() {
        m.falls.clear();
        return Act::Nothing;
    }
    m.falls.push(r.ma);
    if m.falls.len() > AVERAGED {
        m.falls.remove(0);
    }
    if m.falls.len() < LOOKS {
        return Act::Nothing;
    }
    if sleep_at.is_some_and(|at| r.percent <= at) && m.slept_at.is_none_or(|p| r.percent < p) {
        return Act::Sleep;
    }
    match LEVELS.into_iter().filter(|l| r.percent <= *l).min() {
        Some(l) if m.told.is_none_or(|t| l < t) => {
            m.told = Some(l);
            Act::Tell(l)
        }
        _ => Act::Nothing,
    }
}

/// How many looks in a row found nobody at the Mac.
fn free_looks(before: u8, in_use: Option<bool>) -> u8 {
    match in_use {
        Some(false) => before.saturating_add(1),
        _ => 0,
    }
}

fn span(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// What a session is told. `can_sleep`: nothing on this Mac turned sleep off.
fn message(r: &Reading, ma: f64, level: u8, sleep_at: Option<u8>, can_sleep: bool) -> String {
    let why = match (r.plugged, r.charger_w) {
        (false, _) => "It is not plugged in.".to_string(),
        (true, Some(w)) => {
            format!("It is plugged in, but the charger ({w:.0} W) gives less than the Mac uses.")
        }
        (true, None) => "It is plugged in, but the charger gives less than the Mac uses.".into(),
    };
    let about = |t| {
        r.minutes_to(t, ma)
            .map_or("soon".to_string(), |x| format!("in about {}", span(x)))
    };
    let end = match sleep_at {
        Some(at) if can_sleep => format!(
            "The Mac goes to sleep at {at}%, {}, when nobody is using it.",
            about(at)
        ),
        Some(_) => format!(
            "Something turned sleep off on this Mac (pmset disablesleep), so it can run until it is empty, {}.",
            about(0)
        ),
        None => format!("The battery is empty {}.", about(0)),
    };
    let ask = if level > 10 {
        "Commit or save your work soon, and start nothing long or heavy."
    } else {
        "Commit or save your work now and stop heavy jobs."
    };
    format!(
        "[BoldOS] The battery of this Mac is at {}% and falls. {why} {end} {ask} With no work under way, do nothing. No answer is needed.",
        r.percent
    )
}

// ── what it does ──────────────────────────────────────────────────────────────────────────────────

/// Who gets the messages: the owner of the install when this runs as root, else the caller.
struct Owner {
    /// Set when root must become the owner first.
    ids: Option<(u32, u32)>,
    home: PathBuf,
}

impl Owner {
    fn find() -> Option<Owner> {
        if !nix::unistd::getuid().is_root() {
            let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
            let home = home.into();
            return Some(Owner { ids: None, home });
        }
        let text = std::fs::read_to_string(Path::new(paths::STATE).join("install.json")).ok()?;
        let uid = json::parse(&text).ok()?.num_of("owner_uid")? as u32;
        let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)).ok()??;
        (uid != 0).then(|| Owner {
            ids: Some((uid, user.gid.as_raw())),
            home: user.dir,
        })
    }

    /// agent-deck, run as the owner. The program is the owner's own, so root never runs it as root.
    fn deck(&self) -> Option<Command> {
        let bin = [
            self.home.join(".local/bin/agent-deck"),
            self.home.join("go/bin/agent-deck"),
            "/opt/homebrew/bin/agent-deck".into(),
            "/usr/local/bin/agent-deck".into(),
        ]
        .into_iter()
        .find(|p| p.is_file())?;
        let mut c = Command::new(bin);
        c.env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            )
            .current_dir("/");
        if let Some((uid, gid)) = self.ids {
            c.gid(gid).uid(uid);
        }
        Some(c)
    }
}

/// The ids of the live agent sessions in `agent-deck list --json`.
fn live(text: &str) -> Vec<String> {
    let v = json::parse(text).unwrap_or(Value::Null);
    let rows = v.as_arr().into_iter().flatten();
    let is = |r: &Value, k: &str, any: &[&str]| r.str_of(k).is_some_and(|x| any.contains(&&*x));
    rows.filter(|r| is(r, "status", &["running", "waiting", "idle"]) && is(r, "tool", &AGENTS))
        .filter(|r| r.field("archived").and_then(Value::as_bool) != Some(true))
        .filter_map(|r| r.str_of("id"))
        .collect()
}

/// Queued sends: a busy Claude reads it at its next step, and a prompt with a half-typed text is left alone.
fn tell(owner: &Owner, text: &str) -> String {
    let deck = |args: &[&str]| {
        let mut c = owner.deck()?;
        c.args(args);
        Some(exec::run(c, LIMIT, exec::Opts::default()))
    };
    let Some(o) = deck(&["list", "--json"]) else {
        return "agent-deck is not on this Mac: no session was told".into();
    };
    if !o.whole() {
        return format!("agent-deck list {}: no session was told", o.why());
    }
    let ids = live(&o.stdout);
    let told = ids.iter().filter(|id| {
        let send = ["session", "send", "--json", "--no-tag", "--ignore-budget"];
        let args: Vec<&str> = send.into_iter().chain([id.as_str(), text]).collect();
        deck(&args).is_some_and(|o| o.success())
    });
    format!("told {} of {} sessions", told.count(), ids.len())
}

fn pmset(arg: &str) -> exec::Outcome {
    let mut c = Command::new("/usr/bin/pmset");
    c.arg(arg);
    exec::run(c, LIMIT, exec::Opts::default())
}

fn sleep_is_off(pmset_g: &str) -> bool {
    let mut lines = pmset_g.lines().map(|l| l.split_whitespace());
    lines.any(|mut w| w.next() == Some("SleepDisabled") && w.next() == Some("1"))
}

// ── the loop ──────────────────────────────────────────────────────────────────────────────────────

/// `battery.low`, and `battery.sleep-at` (None: off). Read at each look.
fn settings(text: &str) -> (bool, Option<u8>) {
    let v = json::parse(text).unwrap_or(Value::Null);
    let own = |id: &str| v.get("prefs").and_then(|p| p.str_of(id));
    let at = match own("battery.sleep-at").as_deref() {
        Some("off") => None,
        Some(x) => x.parse().ok().or(Some(SLEEP_AT)),
        None => Some(SLEEP_AT),
    };
    (own("battery.low").as_deref() != Some("off"), at)
}

fn decisions() -> String {
    std::fs::read_to_string(Path::new(paths::STATE).join("decisions.json")).unwrap_or_default()
}

fn load(dir: &Path) -> Memory {
    let text = std::fs::read_to_string(dir.join("status.json")).unwrap_or_default();
    let v = json::parse(&text).unwrap_or(Value::Null);
    let level = |k: &str| v.num_of(k).map(|x| x as u8);
    Memory {
        falls: vec![],
        told: level("told"),
        slept_at: level("slept_at"),
        woke: true,
        plugged: None,
    }
}

fn save(dir: &Path, r: &Reading, m: &Memory) {
    let level = |x: Option<u8>| opt_n(x.map(f64::from));
    let v = obj(vec![
        ("ts", n(bold_proto::time::now_s() as f64)),
        ("percent", n(f64::from(r.percent))),
        ("plugged", b(r.plugged)),
        ("drains", b(r.drains())),
        ("ma", n(r.ma)),
        ("told", level(m.told)),
        ("slept_at", level(m.slept_at)),
    ]);
    let text = json::to_string(&v);
    let _ = fsx::write_atomic(&dir.join("status.json"), text.as_bytes(), 0o644, false);
}

/// For `boldos battery`: whether the battery falls, and the minutes until it is empty.
pub fn facts() -> Option<(bool, Value)> {
    let r = look()?;
    let left = r.minutes_to(0, r.ma).map(f64::from);
    Some((r.plugged && r.drains(), opt_n(left)))
}

/// `battery low`: the loop. `--once`: one look and what a session would be told; it does nothing.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.iter().any(|a| a == "--once") {
        let (_, at) = settings(&decisions());
        let _ = match look() {
            None => writeln!(out, "this Mac has no battery"),
            Some(r) if !r.drains() => writeln!(out, "{}%, and it does not fall", r.percent),
            Some(r) => {
                let can = !sleep_is_off(&pmset("-g").stdout);
                writeln!(out, "{}", message(&r, r.ma, LEVELS[0], at, can))
            }
        };
        return 0;
    }
    let mut fail = |m: &str| {
        let _ = writeln!(err, "boldos: {m}");
        70
    };
    let Some(dir) = dirs::module(
        "BOLD_LOW_BATTERY_DIR",
        Some(paths::ROOT_DATA),
        "low-battery",
    ) else {
        return fail("HOME is not set");
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return fail(&format!("cannot make {}: {e}", dir.display()));
    }
    let Some(stops) = child::catch_stops() else {
        return fail("cannot catch the stop signals; not starting");
    };
    let mut m = load(&dir);
    // Said once for each sleep that does not come: the next look tries again.
    let mut said_awake = false;
    // Said once: somebody uses the Mac, so the sleep waits.
    let mut said_used = false;
    let mut free = 0;
    loop {
        let (wall, awake) = (SystemTime::now(), Instant::now());
        let (on, sleep_at) = settings(&decisions());
        let r = if on { look() } else { None };
        let tick = match &r {
            Some(r) if r.percent <= LOW => TICK_LOW,
            _ => TICK,
        };
        let act = r.as_ref().map_or(Act::Nothing, |r| {
            let act = step(r, &mut m, sleep_at);
            save(&dir, r, &m);
            act
        });
        // No answer counts as "somebody uses it".
        if act == Act::Sleep {
            free = free_looks(free, bold_host::system::in_use(QUIET_S));
        } else {
            free = 0;
        }
        let waits = act == Act::Sleep && free < FREE_LOOKS;
        match (act, &r) {
            (Act::Tell(level), Some(r)) => {
                let can = !sleep_is_off(&pmset("-g").stdout);
                let text = message(r, m.ma(), level, sleep_at, can);
                let _ = writeln!(err, "boldos: {text}");
                // Not in this loop: many sessions take a while, and the charge goes on falling.
                std::thread::spawn(move || {
                    let done = Owner::find().map_or("no owner".to_string(), |o| tell(&o, &text));
                    bold_proto::logeln!("boldos: {done}");
                });
            }
            (Act::Sleep, Some(r)) if waits => {
                if free == 0 && !said_used {
                    said_used = true;
                    let _ = writeln!(
                        err,
                        "boldos: the battery is at {}%, and somebody uses this Mac: no sleep until nobody does",
                        r.percent
                    );
                }
            }
            (Act::Sleep, Some(r)) => {
                said_used = false;
                if !said_awake {
                    let _ = writeln!(err, "boldos: the battery is at {}%: sleep now", r.percent);
                }
                pmset("sleepnow");
            }
            _ => {}
        }
        match stops.recv_timeout(tick) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return 0,
        }
        // `Instant` stands still while the Mac sleeps. Every sleep counts, also one by the lid.
        if wall.elapsed().unwrap_or_default() > awake.elapsed() + Duration::from_secs(2) {
            m.woke = true;
            said_awake = false;
            match stops.recv_timeout(SETTLE) {
                Err(RecvTimeoutError::Timeout) => {}
                _ => return 0,
            }
        } else if act == Act::Sleep && !waits && !said_awake {
            said_awake = true;
            let _ = writeln!(
                err,
                "boldos: the Mac did not sleep (pmset disablesleep?); trying again"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cut from a MacBook Pro on macOS 27.3; the current is one that flows out.
    const IOREG: &str = r#"+-o AppleSmartBattery  <class AppleSmartBattery, id 0x100000e5c, registered>
  | {
  |   "AdapterDetails" = {"IsWireless"=No,"AdapterVoltage"=20000,"Watts"=30,"Current"=1500}
  |   "ExternalConnected" = Yes
  |   "MaxCapacity" = 100
  |   "CurrentCapacity" = 20
  |   "BatteryData" = {"CurrentCapacity"=20,"AppleRawMaxCapacity"=8000,"AppleRawCurrentCapacity"=1600,"MaxCapacity"=100}
  |   "InstantAmperage" = 18446744073709551000
  |   "Amperage" = 18446744073709550416
"#;

    fn at(percent: u8, plugged: bool, ma: f64) -> Reading {
        Reading {
            percent,
            plugged,
            ma,
            mah: Some((80.0 * f64::from(percent), 8000.0)),
            charger_w: Some(30.0),
        }
    }

    /// What `step` asks for at each of these charges, two looks at each.
    fn play(m: &mut Memory, looks: &[(u8, bool, f64)]) -> Vec<(u8, Act)> {
        let mut out = vec![];
        for (p, plugged, ma) in looks {
            for _ in 0..2 {
                let act = step(&at(*p, *plugged, *ma), m, Some(5));
                if act != Act::Nothing {
                    out.push((*p, act));
                }
            }
        }
        out
    }

    #[test]
    fn it_reads_what_macos_prints() {
        let r = parse(IOREG).unwrap();
        assert_eq!(r, at(20, true, -1200.0));
        assert!(r.drains(), "behind a charger");
        // 1600 mAh less 400 at 1200 mA is an hour.
        assert_eq!(r.minutes_to(5, r.ma), Some(60));
        assert_eq!(r.minutes_to(0, 0.0), None);
        assert_eq!(parse(""), None, "a desktop");
        // An M1 Max on macOS 27.0 has other names for the two.
        let m1 = IOREG
            .replace("AppleRawMaxCapacity", "FullChargeCapacity")
            .replace("AppleRawCurrentCapacity", "RemainingCapacity");
        assert_eq!(parse(&m1), Some(r));
    }

    #[test]
    fn a_weak_charger_counts_as_draining_and_a_good_one_does_not() {
        assert!(!at(20, true, 5000.0).drains());
        assert!(!at(20, true, 0.0).drains(), "held at a limit");
        assert!(at(20, false, 0.0).drains());
        for plugged in [true, false] {
            let fall: Vec<_> = (3..=30).rev().map(|p| (p, plugged, -900.0)).collect();
            let acts = play(&mut Memory::default(), &fall);
            let told: Vec<_> = acts.iter().filter(|a| a.1 != Act::Sleep).collect();
            assert_eq!(told, [&(20, Act::Tell(20)), &(10, Act::Tell(10))]);
            assert_eq!(acts.iter().find(|a| a.1 == Act::Sleep).unwrap().0, 5);
        }
        let charge: Vec<_> = (3..=30).map(|p| (p, true, 3000.0)).collect();
        assert_eq!(play(&mut Memory::default(), &charge), []);
    }

    #[test]
    fn a_line_is_told_once_until_the_charge_rose_above_it() {
        let mut m = Memory::default();
        let out = -900.0;
        assert_eq!(play(&mut m, &[(20, true, out)]), [(20, Act::Tell(20))]);
        // Up and down around the line, and a charger that comes and goes.
        let wobble = [(21, true, 500.0), (22, true, out), (20, true, out)];
        assert_eq!(play(&mut m, &wobble), []);
        assert_eq!(play(&mut m, &[(9, true, out)]), [(9, Act::Tell(10))]);
        let up = [(14, true, 500.0), (10, true, out)];
        assert_eq!(play(&mut m, &up), [(10, Act::Tell(10))], "not 20 again");
        let up = [(40, true, 500.0), (19, false, out)];
        assert_eq!(play(&mut m, &up), [(19, Act::Tell(20))]);
        // It started late: only the lower line.
        let late = play(&mut Memory::default(), &[(8, true, out), (7, true, out)]);
        assert_eq!(late, [(8, Act::Tell(10))]);
        // One look is not enough.
        let mut m = Memory::default();
        assert_eq!(step(&at(9, false, out), &mut m, Some(5)), Act::Nothing);
        assert_eq!(step(&at(9, true, 900.0), &mut m, Some(5)), Act::Nothing);
        assert_eq!(step(&at(9, false, out), &mut m, Some(5)), Act::Nothing);
    }

    #[test]
    fn a_woken_mac_sleeps_again_only_one_percent_lower() {
        let mut m = Memory {
            slept_at: Some(5),
            told: Some(10),
            ..Memory::default()
        };
        assert_eq!(play(&mut m, &[(5, true, -900.0)]), []);
        let next = play(&mut m, &[(4, true, -900.0)]);
        assert_eq!(next[0], (4, Act::Sleep));
        // Charged, and down again.
        play(&mut m, &[(8, true, 900.0)]);
        assert_eq!(play(&mut m, &[(5, true, -900.0)])[0], (5, Act::Sleep));
        let mut m = Memory::default();
        step(&at(2, false, -900.0), &mut m, None);
        let off = step(&at(2, false, -900.0), &mut m, None);
        assert_eq!(off, Act::Tell(10), "battery.sleep-at off");
    }

    #[test]
    fn a_wake_or_a_start_low_gives_one_percent_more() {
        // Asleep at 5%, woken at 4%; or closed at 6% and opened at 4%; or started at 4%.
        for slept_at in [Some(5), None] {
            let mut m = Memory {
                slept_at,
                told: Some(10),
                falls: vec![-900.0, -900.0],
                plugged: Some(false),
                woke: true,
            };
            let acts = play(&mut m, &[(4, false, -900.0), (4, false, -900.0)]);
            assert_eq!(acts, [], "it does not sleep under the person's hands");
            assert_eq!(play(&mut m, &[(3, false, -900.0)])[0], (3, Act::Sleep));
        }
        // Above the line a wake changes nothing.
        let mut m = Memory {
            woke: true,
            told: Some(10),
            ..Memory::default()
        };
        assert_eq!(play(&mut m, &[(6, false, -900.0)]), []);
        assert_eq!(play(&mut m, &[(5, false, -900.0)])[0], (5, Act::Sleep));
    }

    #[test]
    fn one_quiet_look_is_not_nobody() {
        let (free, used, none) = (Some(false), Some(true), None);
        let run = |looks: &[Option<bool>]| looks.iter().fold(0, |n, l| free_looks(n, *l));
        assert!(run(&[used, free, free]) < FREE_LOOKS);
        assert!(run(&[free, free, used, free, free]) < FREE_LOOKS);
        assert!(run(&[free, free, none]) < FREE_LOOKS, "no answer");
        assert!(run(&[used, free, free, free]) >= FREE_LOOKS);
    }

    #[test]
    fn a_charger_that_was_just_put_in_gets_a_second_look() {
        let mut m = Memory {
            told: Some(10),
            ..Memory::default()
        };
        assert_eq!(play(&mut m, &[(6, false, -900.0)]), []);
        // The current still flows out at the first look.
        let first = step(&at(5, true, -900.0), &mut m, Some(5));
        assert_eq!(first, Act::Nothing);
        assert_eq!(step(&at(5, true, 2000.0), &mut m, Some(5)), Act::Nothing);
    }

    #[test]
    fn the_message_says_why_and_how_long() {
        let r = at(20, true, -1200.0);
        let text = message(&r, r.ma, 20, Some(5), true);
        for part in [
            "20% and falls",
            "(30 W)",
            "sleep at 5%, in about 1 h 0 min, when nobody",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let text = message(&at(10, false, -1200.0), -1200.0, 10, Some(5), false);
        for part in [
            "not plugged in",
            "turned sleep off",
            "empty, in about 40 min",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(message(&at(10, false, 0.0), 0.0, 10, None, true).contains("empty soon"));
    }

    #[test]
    fn only_live_agents_are_told_and_never_a_shell() {
        let row = |id: &str, tool: &str, status: &str, archived: bool| {
            format!(r#"{{"id":"{id}","tool":"{tool}","status":"{status}","archived":{archived}}}"#)
        };
        let rows = [
            row("a", "claude", "running", false),
            row("b", "codex", "waiting", false),
            row("c", "shell", "running", false),
            row("d", "claude", "stopped", false),
            row("e", "claude", "idle", true),
        ];
        assert_eq!(live(&format!("[{}]", rows.join(","))), ["a", "b"]);
        assert!(live("no JSON").is_empty());
    }

    #[test]
    fn the_settings_and_the_sleep_switch() {
        assert_eq!(settings(""), (true, Some(5)));
        let own = r#"{"prefs":{"battery.low":"off","battery.sleep-at":"off"}}"#;
        assert_eq!(settings(own), (false, None));
        let own = r#"{"prefs":{"battery.sleep-at":"8"}}"#;
        assert_eq!(settings(own), (true, Some(8)));
        assert!(sleep_is_off(" SleepDisabled\t\t1\nCurrently in use:\n"));
        assert!(!sleep_is_off(" SleepDisabled\t\t0\n sleep 1\n"));
    }
}
