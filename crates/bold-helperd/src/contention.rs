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

/// The thermal pressure level: one notify(3) token per process (registered once, as the lifeboat does), its state
/// read at each call.
fn thermal_level() -> Option<u32> {
    static TOKEN: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    let t = (*TOKEN.get_or_init(|| bold_sys::thermal_register().ok()))?;
    bold_sys::notify_state(t)
        .ok()
        .and_then(|s| u32::try_from(s).ok())
}

/// The build tools among the running programs, by the last part of the path.
fn builders(programs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = programs
        .iter()
        .filter_map(|p| p.rsplit('/').next())
        .filter(|n| BUILDERS.contains(n))
        .map(String::from)
        .collect();
    out.sort();
    out.dedup();
    out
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
    r.ac = bold_host::power::on_ac(&cfg.pmset);
    r.thermal = thermal_level();
    r.low_power = bold_host::power::low_power(&cfg.pmset);
    r.input_idle_s = bold_host::system::input_idle_s(&cfg.ioreg);
    let programs = bold_host::procs::programs(&cfg.ps, Duration::from_secs(10));
    r.builders = programs.ok().map(|p| builders(&p));
    r
}

/// The disk IO reading, which takes a second, so `read` leaves it out: the caller asks for it when it needs it.
pub fn read_io(cfg: &crate::Config, r: &mut Readings) {
    if !cfg.test_mode {
        r.io_mbs = bold_host::system::disk_mbs(&cfg.iostat);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builders_are_found_by_name() {
        assert_eq!(
            builders(
                &[
                    "/sbin/launchd",
                    "/Users/x/.rustup/toolchains/t/bin/cargo",
                    "rustc",
                    "/bin/zsh"
                ]
                .map(String::from)
            ),
            ["cargo", "rustc"]
        );
    }
}
