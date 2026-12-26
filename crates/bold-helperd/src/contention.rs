//! The contention readings (`docs/parts/disk.md`, "Contention readings"): how busy the Mac is now, read only, from
//! what BoldOS already reads (`admit::readings`: the 1-minute load, the cores, memory pressure, the data volume) and
//! from the thermal pressure level the lifeboat reads (`bold_sys::thermal_register`, notify(3): 0 nominal, 1 moderate, 2
//! heavy, 3 trapping, 4 sleeping), and from read-only tools: `pmset` (AC power, Low Power Mode), `ioreg` (the owner's input idle time,
//! `HIDIdleTime`), `iostat` (disk IO over one second) and `ps` (a build tool running, `BUILDERS`).
//!
//! These are facts only. What counts as quiet, and what a cleanup does with it, is decided elsewhere: the automatic
//! cleanup's design is still open (`docs/parts/disk.md`, "Not built yet"). A reading that fails is None, never a guess.

use crate::admit;
use bold_proto::json::{obj, Value};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// The processes whose run means a build is going on (the executable's name).
pub const BUILDERS: &[&str] = &[
    "cargo",
    "rustc",
    "xcodebuild",
    "swift-build",
    "swift-frontend",
    "clang",
    "gradle",
    "bazel",
];

/// The readings. None: that reading failed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Readings {
    /// (free, total) bytes of the data volume (`admit::readings`, as `boldos room`).
    pub disk: Option<(u64, u64)>,
    pub load1: Option<f64>,
    pub cores: Option<u64>,
    pub pressure: Option<i32>,
    pub ac: Option<bool>,
    /// The thermal pressure level (0 nominal to 4 sleeping).
    pub thermal: Option<u32>,
    pub low_power: Option<bool>,
    /// Seconds since the last keyboard or mouse input.
    pub input_idle_s: Option<u64>,
    pub io_mbs: Option<f64>,
    /// The build tools running now, by name; None: `ps` failed.
    pub builders: Option<Vec<String>>,
}

/// `pmset -g batt`: AC or battery.
pub fn parse_batt(t: &str) -> Option<bool> {
    if t.contains("'AC Power'") {
        Some(true)
    } else if t.contains("'Battery Power'") || t.contains("'UPS Power'") {
        Some(false)
    } else {
        None
    }
}

/// The thermal pressure level: one notify(3) token per process (registered once, as the lifeboat does), its state
/// read at each call.
fn thermal_level() -> Option<u32> {
    static TOKEN: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    let t = (*TOKEN.get_or_init(|| bold_sys::thermal_register().ok()))?;
    bold_sys::notify_state(t)
        .ok()
        .and_then(|s| u32::try_from(s).ok())
}

/// `pmset -g`: `lowpowermode 1`, or `powermode 1` on a Mac that also has High Power Mode (2). A list of settings with
/// neither line is of a Mac with no Low Power Mode: off. No list, or a value that is no number: None.
pub fn parse_low_power(t: &str) -> Option<bool> {
    let value = |k: &str| {
        t.lines().find_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some(k)).then(|| w.next().and_then(|v| v.parse::<u32>().ok()))
        })
    };
    match value("lowpowermode").or_else(|| value("powermode")) {
        Some(v) => v.map(|v| v == 1),
        None => value("sleep").map(|_| false),
    }
}

/// `ioreg -c IOHIDSystem -r -d 1 -k HIDIdleTime`: `"HIDIdleTime" = <ns>`, in seconds.
pub fn parse_hid_idle(t: &str) -> Option<u64> {
    t.lines()
        .find(|l| l.contains("\"HIDIdleTime\""))
        .and_then(|l| l.split('=').nth(1))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ns| ns / 1_000_000_000)
}

/// `iostat -d -c 2 -w 1`: the MB/s of every disk in the last sample line, summed.
pub fn parse_iostat(t: &str) -> Option<f64> {
    let last = t.lines().rev().find(|l| !l.trim().is_empty())?;
    let cols: Vec<f64> = last
        .split_whitespace()
        .map(|c| c.parse::<f64>())
        .collect::<Result<_, _>>()
        .ok()?;
    if cols.is_empty() || !cols.len().is_multiple_of(3) {
        return None;
    }
    Some(cols.iter().skip(2).step_by(3).sum())
}

/// The build tools in `ps -axo comm=` output (the executable path's last part).
pub fn parse_builders(t: &str) -> Vec<String> {
    let mut out: Vec<String> = t
        .lines()
        .filter_map(|l| l.trim().rsplit('/').next())
        .filter(|n| BUILDERS.contains(n))
        .map(String::from)
        .collect();
    out.sort();
    out.dedup();
    out
}

fn tool(exe: &Path, args: &[&str]) -> Option<String> {
    if exe.as_os_str().is_empty() {
        return None;
    }
    let mut c = Command::new(exe);
    c.args(args).env_clear().env("PATH", crate::exec::PATH);
    let o = crate::exec::run_with(
        c,
        Duration::from_secs(10),
        crate::exec::Opts {
            cap: 4 << 20,
            stderr: false,
            ..Default::default()
        },
    );
    (o.success() && !o.cut()).then_some(o.stdout)
}

/// The readings now. Test mode: `<state>/test-room.json` (`admit::readings`), with `ac`, `thermal` (the level),
/// `low_power` (0 or 1), `input_idle_s`, `io_mbs` and `builders` (comma separated); a missing key failed.
pub fn read(cfg: &crate::Config) -> Readings {
    let a = admit::readings(cfg);
    let mut r = Readings {
        disk: a.disk,
        load1: a.load1,
        cores: a.cores,
        pressure: a.pressure,
        ..Readings::default()
    };
    if cfg.test_mode {
        let v = crate::store::read_json(&cfg.state.join("test-room.json"))
            .unwrap_or_else(|| obj(vec![]));
        let n = |k: &str| v.field(k).and_then(Value::as_f64);
        r.ac = n("ac").map(|x| x > 0.0);
        r.thermal = n("thermal").map(|x| x as u32);
        r.low_power = n("low_power").map(|x| x > 0.0);
        r.input_idle_s = n("input_idle_s").map(|x| x as u64);
        r.io_mbs = n("io_mbs");
        r.builders = v.str_of("builders").map(|b| {
            b.split(',')
                .filter(|x| !x.is_empty())
                .map(String::from)
                .collect()
        });
        return r;
    }
    r.ac = tool(&cfg.pmset, &["-g", "batt"]).and_then(|t| parse_batt(&t));
    r.thermal = thermal_level();
    r.low_power = tool(&cfg.pmset, &["-g"]).and_then(|t| parse_low_power(&t));
    r.input_idle_s = tool(
        &cfg.ioreg,
        &["-c", "IOHIDSystem", "-r", "-d", "1", "-k", "HIDIdleTime"],
    )
    .and_then(|t| parse_hid_idle(&t));
    r.builders = tool(&cfg.ps, &["-axo", "comm="]).map(|t| parse_builders(&t));
    r
}

/// The disk IO reading, which takes a second, so `read` leaves it out: the caller asks for it when it needs it.
pub fn read_io(cfg: &crate::Config, r: &mut Readings) {
    if !cfg.test_mode {
        r.io_mbs = tool(&cfg.iostat, &["-d", "-c", "2", "-w", "1"]).and_then(|t| parse_iostat(&t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tool_outputs_parse() {
        assert_eq!(parse_batt("Now drawing from 'AC Power'\n"), Some(true));
        assert_eq!(
            parse_batt("Now drawing from 'Battery Power'\n"),
            Some(false)
        );
        assert_eq!(parse_batt(""), None);
        // A Mac that also has High Power Mode says `powermode` (0 automatic, 1 low, 2 high).
        for (line, want) in [
            (" lowpowermode         1", Some(true)),
            (" lowpowermode         0", Some(false)),
            (" powermode            1", Some(true)),
            (" powermode            0", Some(false)),
            (" powermode            2", Some(false)),
            (" powermode            x", None),
            // A Mac with no such mode (a VM) lists its settings without either line.
            (" womp                 1", Some(false)),
        ] {
            let t = format!("Currently in use:\n sleep                0\n{line}\n");
            assert_eq!(parse_low_power(&t), want, "{line}");
        }
        assert_eq!(parse_low_power(""), None, "no list of settings");
        assert_eq!(
            parse_hid_idle("    |   \"HIDIdleTime\" = 130361526903541\n"),
            Some(130361)
        );
        let io = "  disk0   disk4\n KB/t tps MB/s KB/t tps MB/s\n 30.9 886 26.80 8.0 1 0.01\n \
                  19.8 463 8.96 0.0 0 0.50\n";
        assert!((parse_iostat(io).unwrap() - 9.46).abs() < 1e-9);
        assert_eq!(
            parse_builders(
                "/sbin/launchd\n/Users/x/.rustup/toolchains/t/bin/cargo\nrustc\n/bin/zsh\n"
            ),
            ["cargo", "rustc"]
        );
    }
}
