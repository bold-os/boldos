//! The rules file (`docs/history/lifeboat-design-and-experiments.md` section 3): `/Library/Application Support/BoldOS/lifeboat/rules.json`.
//!
//! Read with `crate::strict`: from a checked descriptor, owned by root (the effective uid when the lifeboat itself does not
//! run as root, which only a test does), at most 64 KiB. A file that fails a check, or does not parse, or carries a key
//! this version does not know, is refused as a whole: the caller keeps the last good rules (or the defaults in dry-run).
//!
//! Parsing allocates. It runs at start and when the file's `Stamp` changes, never inside the decide-and-kill loop.

use crate::strict::{only_keys, ranged, read_checked, uint, Refused, Stamp};
use bold_proto::json::{self, Value};
use std::path::Path;

/// Where the pkg writes the rules.
pub const RULES_PATH: &str = bold_proto::paths::LIFEBOAT_RULES;
/// The largest rules file read.
pub const MAX_LEN: u64 = 64 << 10;
/// At most this many uids, and this many protect and disposable entries each.
pub const MAX_UIDS: usize = 16;
pub const MAX_MATCHERS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Logs `would-kill` with the full reason; never signals. The default, and what the pkg installs.
    DryRun,
    /// Signals.
    Armed,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Armed => "armed",
        }
    }
}

/// The last-resort tier (`docs/history/lifeboat-design-and-experiments.md`, "The last-resort tier"): may SIGKILL the largest process of ANY uid
/// when swap has no room left. Its own mode, independent of `mode`; absent in a good file means armed (since
/// 2026-12-12), and no good file means dry run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastResort {
    /// The tier is not evaluated.
    Off,
    /// Logs `would-kill` with `"tier":"last-resort"`; never signals. Only with no good rules file (`Rules::default`):
    /// a good file without `"last_resort"` is armed (`parse`).
    DryRun,
    /// Signals (SIGKILL).
    Armed,
}

impl LastResort {
    pub fn name(self) -> &'static str {
        match self {
            LastResort::Off => "off",
            LastResort::DryRun => "dry-run",
            LastResort::Armed => "armed",
        }
    }
}

/// The numbers of `docs/history/lifeboat-design-and-experiments.md` section 4. Percentages are of `kern.memorystatus_level` (percent available).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thresholds {
    pub act_avail_pct: u32,
    pub act_samples: u32,
    pub critical_avail_pct: u32,
    pub clear_avail_pct: u32,
    pub runaway_min_pct_ram: u32,
    pub runaway_growth_mb_min: u64,
    pub runaway_windows: u32,
    pub runaway_window_s: u64,
    pub runaway_gate_avail_pct: u32,
    pub disk_floor_mb: u64,
    pub grower_min_mb: u64,
    /// A disposable is killed only when its tree holds at least this much (a shed that frees nothing does not
    /// help: `docs/history/lifeboat-design-and-experiments.md` section 7).
    pub disposable_min_mb: u64,
    /// Thrash counts toward act (and the grower kill) only on this many consecutive polls, and only inside the
    /// runaway gate (2026-12-12 review: one poll of swap-ins must not start kills).
    pub thrash_polls: u32,
    /// The disk rule's least write rate, MB/s, held on 2 consecutive polls (2026-12-12 review).
    pub disk_min_write_mb_s: u64,
    pub poll_ms: u64,
    pub watch_poll_ms: u64,
    /// The last-resort tier: swap has no room when free space on the VM volume is below this (MB) while swap is
    /// in use.
    pub last_resort_swap_floor_mb: u64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            act_avail_pct: 15,
            act_samples: 3,
            critical_avail_pct: 8,
            clear_avail_pct: 25,
            runaway_min_pct_ram: 15,
            runaway_growth_mb_min: 1536,
            runaway_windows: 3,
            runaway_window_s: 30,
            runaway_gate_avail_pct: 40,
            disk_floor_mb: 1024,
            grower_min_mb: 1024,
            disposable_min_mb: 256,
            thrash_polls: 3,
            disk_min_write_mb_s: 1,
            poll_ms: 10_000,
            watch_poll_ms: 2_000,
            last_resort_swap_floor_mb: 2048,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// The exact executable path (`PROC_PIDPATHINFO`).
    Path,
    /// A path prefix.
    Prefix,
    /// The basename of the executable path.
    Name,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matcher {
    pub kind: MatchKind,
    pub text: String,
}

impl Matcher {
    /// Does an executable path match? No regex (`docs/history/lifeboat-design-and-experiments.md` section 5).
    pub fn hit(&self, path: &[u8]) -> bool {
        let t = self.text.as_bytes();
        match self.kind {
            MatchKind::Path => path == t,
            MatchKind::Prefix => path.starts_with(t),
            MatchKind::Name => basename(path) == t,
        }
    }
}

/// The part of a path after its last `/`.
pub fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|c| *c == b'/') {
        Some(i) => path.get(i.saturating_add(1)..).unwrap_or(&[]),
        None => path,
    }
}

/// The CPU runaway rule: a tree over `cores` cores for `minutes` minutes while the load is high. Off by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuRunaway {
    pub enabled: bool,
    pub cores: u32,
    pub minutes: u32,
}

impl Default for CpuRunaway {
    fn default() -> Self {
        CpuRunaway {
            enabled: false,
            cores: 4,
            minutes: 10,
        }
    }
}

/// Does this lifeboat run inside a guest VM? `auto` asks the kernel (`kern.hv_vmm_present`); `yes` and `no` force it
/// (`docs/parts/lifeboat.md`, "Guest mode and the host hint").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestMode {
    Auto,
    Yes,
    No,
}

impl GuestMode {
    pub fn name(self) -> &'static str {
        match self {
            GuestMode::Auto => "auto",
            GuestMode::Yes => "yes",
            GuestMode::No => "no",
        }
    }
    /// The answer, given what the kernel said (`detected`).
    pub fn resolve(self, detected: bool) -> bool {
        match self {
            GuestMode::Auto => detected,
            GuestMode::Yes => true,
            GuestMode::No => false,
        }
    }
}

/// Where the owner's policy file is and whose it is (`"hints": {"path": "...", "uid": N}`; `crate::hints`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HintsRef {
    pub path: String,
    /// The file must be owned by this uid, and it names only this uid's processes. Never 0, and one of `uids`.
    pub uid: u32,
}

/// Where the host hint file is (`"host": {"path": "..."}`; `bold-lifeboat` `host.rs`). The file is written by the
/// guest link daemon and checked like the rules file (owner: the lifeboat's own uid).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRef {
    pub path: String,
}

/// Who the CPU ladder (`cpu_spin`) may kill. Every mode but `off` demotes any eligible process of the policy's uid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpinMode {
    /// No CPU ladder at all: no demotion, no kill.
    Off,
    /// Kill only a process a policy tier names whose tier allows it (`"cpu": "kill"`, after `kill_tier_after_s`); an
    /// unclassified process is only demoted. The default.
    Policy,
    /// Also kill an unclassified process of the policy's uid (after `kill_after_s`, and only while the host is loaded:
    /// the 1-minute load at least one per core). The owner's reaper did this.
    Uid,
}

impl SpinMode {
    pub fn name(self) -> &'static str {
        match self {
            SpinMode::Off => "off",
            SpinMode::Policy => "policy",
            SpinMode::Uid => "uid",
        }
    }
}

/// The CPU ladder (`docs/history/lifeboat-design-and-experiments.md`, "Demotion and escalation"; this replaced the 3-window spin kill on
/// 2026-12-13): a process of the policy's uid at `pct` % or more of one core, with under 256 KB of disk I/O per window
/// and its footprint not climbing, is demoted after `demote_after_s` of such windows, and killed later as `mode`
/// allows. It needs a policy (`hints`): without one it never fires. The key keeps its old name so an old file parses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuSpin {
    pub mode: SpinMode,
    pub pct: u32,
    /// Deprecated on 2026-12-13 (it was the kill's window count): parsed so an old file still loads, not used.
    pub windows: u32,
    pub demote_after_s: u64,
    pub kill_tier_after_s: u64,
    pub kill_after_s: u64,
    /// A process younger than this is never counted (a busy start is not a stuck process).
    pub min_age_s: u64,
}

impl Default for CpuSpin {
    fn default() -> Self {
        CpuSpin {
            mode: SpinMode::Policy,
            pct: 90,
            windows: 3,
            demote_after_s: 180,
            kill_tier_after_s: 600,
            kill_after_s: 1800,
            min_age_s: 180,
        }
    }
}

/// The I/O-rate rule (`io_hog`): read plus write at `mb_s` or more sustained for `demote_after_s` demotes; a process
/// a tier names with `"cpu": "kill"` is killed after `kill_tier_after_s` only when `kill` is true (off by default,
/// 2026-12-13 review: "demote instead of killing", so an old policy with no `cpu` key gains no I/O kill); anything else
/// is only demoted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoHog {
    pub on: bool,
    pub kill: bool,
    pub mb_s: u64,
    pub demote_after_s: u64,
    pub kill_tier_after_s: u64,
}

impl Default for IoHog {
    fn default() -> Self {
        IoHog {
            on: true,
            kill: false,
            mb_s: 100,
            demote_after_s: 120,
            kill_tier_after_s: 600,
        }
    }
}

/// The swarm rule (`cpu_swarm`): CPU charged to a process-tree unit (its reaped children included). At a 1-minute
/// load of `load_per_core` per core AND the host `busy_pct` % busy, for `after_s`, the busiest unit holding
/// `unit_cores` cores or more for 2 windows is demoted (at most `max_units` at once). Never a kill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuSwarm {
    pub on: bool,
    pub load_per_core: u32,
    pub busy_pct: u32,
    pub unit_cores: u32,
    pub after_s: u64,
    pub max_units: u32,
}

impl Default for CpuSwarm {
    fn default() -> Self {
        CpuSwarm {
            on: true,
            load_per_core: 3,
            busy_pct: 85,
            unit_cores: 2,
            after_s: 180,
            max_units: 4,
        }
    }
}

/// The disk-fill stage (`disk_fill`): below `demote_below_mb` free, a process whose current write streak (windows at
/// `min_write_mb_s` or more) holds `min_streak_mb` is demoted; below `kill_below_mb`, the biggest such writer is
/// killed, but only when `disk_rule` is true (the one switch for every disk kill).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskFill {
    pub on: bool,
    pub demote_below_mb: u64,
    pub kill_below_mb: u64,
    pub min_write_mb_s: u64,
    pub min_streak_mb: u64,
}

impl Default for DiskFill {
    fn default() -> Self {
        DiskFill {
            on: true,
            demote_below_mb: 25_600,
            kill_below_mb: 10_240,
            min_write_mb_s: 20,
            min_streak_mb: 1024,
        }
    }
}

/// The path of macOS's file-system events daemon, the one default maintenance target (`docs/parts/lifeboat.md`,
/// "Maintenance restarts").
pub const FSEVENTSD_PATH: &str = "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/FSEvents.framework/Versions/A/Support/fseventsd";

/// A maintenance target's own mode. The effective mode is the strictest of this, `mode` and `last_resort`
/// (`MaintMode::capped`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MaintMode {
    Off,
    DryRun,
    Armed,
}

impl MaintMode {
    pub fn name(self) -> &'static str {
        match self {
            MaintMode::Off => "off",
            MaintMode::DryRun => "dry-run",
            MaintMode::Armed => "armed",
        }
    }
    /// The strictest of the target's mode, the normal tier's mode and the last-resort tier's mode: armed only when
    /// all three are armed; `last_resort: off` turns the rule off.
    pub fn capped(self, mode: Mode, lr: LastResort) -> MaintMode {
        let m = match mode {
            Mode::DryRun => MaintMode::DryRun,
            Mode::Armed => MaintMode::Armed,
        };
        let l = match lr {
            LastResort::Off => MaintMode::Off,
            LastResort::DryRun => MaintMode::DryRun,
            LastResort::Armed => MaintMode::Armed,
        };
        self.min(m).min(l)
    }
}

/// One evidence step, from a closed list: the tool, its argv and its time limit are compiled in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    Footprint,
    Vmmap,
    Heap,
}

impl Evidence {
    pub fn name(self) -> &'static str {
        match self {
            Evidence::Footprint => "footprint",
            Evidence::Vmmap => "vmmap",
            Evidence::Heap => "heap",
        }
    }
}

/// A leaking launchd daemon the lifeboat restarts when its footprint stays over a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintTarget {
    pub id: String,
    /// The exact executable path.
    pub path: String,
    pub uid: u32,
    pub mode: MaintMode,
    pub footprint_mb: u64,
    pub sustain_checks: u32,
    pub max_per_day: u32,
    pub min_gap_s: u64,
    pub evidence: Vec<Evidence>,
    pub term_wait_s: u64,
    pub respawn_s: u64,
}

impl MaintTarget {
    /// The default target: fseventsd, in dry run.
    pub fn fseventsd() -> Self {
        MaintTarget {
            id: "fseventsd".into(),
            path: FSEVENTSD_PATH.into(),
            uid: 0,
            mode: MaintMode::DryRun,
            footprint_mb: 4096,
            sustain_checks: 3,
            max_per_day: 3,
            min_gap_s: 3600,
            evidence: vec![Evidence::Footprint, Evidence::Vmmap],
            term_wait_s: 10,
            respawn_s: 30,
        }
    }
}

/// Maintenance restarts (`"maintenance"`): the targets and how often they are checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Maintenance {
    pub check_s: u64,
    pub targets: Vec<MaintTarget>,
}

impl Default for Maintenance {
    fn default() -> Self {
        Maintenance {
            check_s: 60,
            targets: vec![MaintTarget::fseventsd()],
        }
    }
}

/// At most this many maintenance targets.
pub const MAX_MAINT_TARGETS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    pub mode: Mode,
    /// The uids whose processes may be chosen. Never 0.
    pub uids: Vec<u32>,
    pub thresholds: Thresholds,
    pub protect: Vec<Matcher>,
    pub disposable: Vec<Matcher>,
    pub cpu_runaway: CpuRunaway,
    /// Lets the `BOLD_TEST_LIFEBOAT_*` overrides work when the lifeboat runs as root from the pkg path.
    pub test: bool,
    /// The old reaper's contract file (`reaper-state.json`). While its heartbeat is fresh and it is not a dry run,
    /// the lifeboat logs `skip` instead of acting (`docs/history/lifeboat-design-and-experiments.md` section 5). Absent: no old reaper.
    pub old_reaper_state: Option<String>,
    /// The supervisor's disk ballast. The disk rule acts only when it is spent: its directory exists and the
    /// file is gone or empty. A missing directory is unknown and does not count as spent. `null`: this box has no
    /// ballast, and the floor alone decides.
    pub ballast: Option<String>,
    /// The disk rule (kill the top writer below the floor). Off by default: a kill frees no space by itself, and
    /// a writer stuck on ENOSPC writes nothing (2026-12-12 review).
    pub disk_rule: bool,
    /// The last-resort tier's mode (`"last_resort"`): armed when a good file leaves it out; dry run with no good file.
    /// Forced to dry run whenever the rules file is refused.
    pub last_resort: LastResort,
    /// The owner's policy file (None: no policy).
    pub hints: Option<HintsRef>,
    /// Guest VM mode (`"guest": "auto"|"yes"|"no"`, default auto).
    pub guest: GuestMode,
    /// The host hint file (None: no hint input).
    pub host: Option<HostRef>,
    /// The CPU ladder (needs `hints`).
    pub cpu_spin: CpuSpin,
    /// The I/O-rate rule, the swarm rule and the disk-fill stage (each needs `hints`).
    pub io_hog: IoHog,
    pub cpu_swarm: CpuSwarm,
    pub disk_fill: DiskFill,
    /// Maintenance restarts of leaking launchd daemons (`"maintenance"`; absent: fseventsd in dry run; null: none).
    pub maintenance: Maintenance,
}

impl Default for Rules {
    /// Dry run, nothing in scope: what runs when no good rules file was ever read.
    fn default() -> Self {
        Rules {
            mode: Mode::DryRun,
            uids: Vec::new(),
            thresholds: Thresholds::default(),
            protect: Vec::new(),
            disposable: Vec::new(),
            cpu_runaway: CpuRunaway::default(),
            test: false,
            old_reaper_state: None,
            // The supervisor's ballast (boldos/src/ballast.rs: <ctx.sup()>/ballast/, and ctx.sup() is <state>/sup with the
            // pkg's --state /var/boldos/sup). A missing file in an existing directory reads as spent; a missing
            // directory reads as unknown, never spent (bold-lifeboat world.rs `ballast_state`), so a wrong path
            // holds the disk rule.
            ballast: Some("/var/boldos/sup/sup/ballast/supervisor.ballast".into()),
            disk_rule: false,
            last_resort: LastResort::DryRun,
            hints: None,
            guest: GuestMode::Auto,
            host: None,
            cpu_spin: CpuSpin::default(),
            io_hog: IoHog::default(),
            cpu_swarm: CpuSwarm::default(),
            disk_fill: DiskFill::default(),
            maintenance: Maintenance::default(),
        }
    }
}

fn pct(v: &Value, what: &str) -> Result<u32, Refused> {
    // At most 100, so the conversion cannot fail.
    Ok(u32::try_from(uint(v, what, 100)?).unwrap_or(100))
}

fn matchers(v: &Value, what: &str) -> Result<Vec<Matcher>, Refused> {
    let a = v
        .as_arr()
        .ok_or_else(|| Refused::Invalid(format!("{what} is not a list")))?;
    if a.len() > MAX_MATCHERS {
        return Err(Refused::Invalid(format!(
            "{what} has {} entries, over {MAX_MATCHERS}",
            a.len()
        )));
    }
    let mut out = Vec::new();
    for e in a {
        only_keys(e, &["path", "prefix", "name"], &format!("{what}[]"))?;
        let [(k, t)] = e.as_obj().map_or(&[][..], Vec::as_slice) else {
            return Err(Refused::Invalid(format!(
                "a {what} entry must have exactly one key"
            )));
        };
        let kind = match k.as_str() {
            "path" => MatchKind::Path,
            "prefix" => MatchKind::Prefix,
            _ => MatchKind::Name,
        };
        let text = t
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .ok_or_else(|| Refused::Invalid(format!("{what}[].{k} is not a short string")))?;
        if kind != MatchKind::Name && !text.starts_with('/') {
            return Err(Refused::Invalid(format!(
                "{what}[].{k} is not an absolute path"
            )));
        }
        out.push(Matcher {
            kind,
            text: text.to_string(),
        });
    }
    Ok(out)
}

fn path_or_null(v: Option<&Value>, what: &str) -> Result<Option<String>, Refused> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(s)) if s.starts_with('/') && s.len() <= 1024 => Ok(Some(s.clone())),
        Some(_) => Err(Refused::Invalid(format!("{what} is not an absolute path"))),
    }
}

/// A duration in seconds under key `k` of `c` (at most one day), into `slot` when present.
fn secs_into(c: &Value, k: &str, slot: &mut u64, what: &str) -> Result<(), Refused> {
    if let Some(x) = c.field(k) {
        *slot = uint(x, &format!("{what}.{k}"), 86_400)?;
    }
    Ok(())
}

/// `"mode": "on" | "off"` of a demotion rule (absent: `dflt`).
fn on_off(c: &Value, what: &str, dflt: bool) -> Result<bool, Refused> {
    match c.get("mode") {
        None => Ok(dflt),
        Some(m) => match m.as_str() {
            Some("on") => Ok(true),
            Some("off") => Ok(false),
            _ => Err(Refused::Invalid(format!("{what}.mode is not on or off"))),
        },
    }
}

const TOP: [&str; 20] = [
    "v",
    "mode",
    "uids",
    "thresholds",
    "protect",
    "disposable",
    "cpu_runaway",
    "test",
    "old_reaper_state",
    "ballast",
    "disk_rule",
    "last_resort",
    "hints",
    "guest",
    "host",
    "cpu_spin",
    "io_hog",
    "cpu_swarm",
    "disk_fill",
    "maintenance",
];
const THRESHOLDS: [&str; 17] = [
    "act_avail_pct",
    "act_samples",
    "critical_avail_pct",
    "clear_avail_pct",
    "runaway_min_pct_ram",
    "runaway_growth_mb_min",
    "runaway_windows",
    "runaway_window_s",
    "runaway_gate_avail_pct",
    "disk_floor_mb",
    "grower_min_mb",
    "disposable_min_mb",
    "thrash_polls",
    "disk_min_write_mb_s",
    "poll_ms",
    "watch_poll_ms",
    "last_resort_swap_floor_mb",
];

const MAINT_TARGET: [&str; 11] = [
    "id",
    "path",
    "uid",
    "mode",
    "footprint_mb",
    "sustain_checks",
    "max_per_day",
    "min_gap_s",
    "evidence",
    "term_wait_s",
    "respawn_s",
];

/// The `"maintenance"` block (absent: the default; null: no targets).
fn maintenance(v: Option<&Value>) -> Result<Maintenance, Refused> {
    let v = match v {
        None => return Ok(Maintenance::default()),
        Some(Value::Null) => {
            return Ok(Maintenance {
                check_s: 60,
                targets: Vec::new(),
            })
        }
        Some(v) => v,
    };
    only_keys(v, &["check_s", "targets"], "maintenance")?;
    let mut m = Maintenance {
        check_s: 60,
        targets: Vec::new(),
    };
    if let Some(x) = v.field("check_s") {
        m.check_s = ranged(x, "maintenance.check_s", 10, 3600)?;
    }
    let ts = v
        .field("targets")
        .and_then(Value::as_arr)
        .ok_or_else(|| Refused::Invalid("maintenance.targets is not a list".into()))?;
    if ts.len() > MAX_MAINT_TARGETS {
        return Err(Refused::Invalid(format!(
            "maintenance.targets has more than {MAX_MAINT_TARGETS} entries"
        )));
    }
    for t in ts {
        only_keys(t, &MAINT_TARGET, "maintenance.targets[]")?;
        let w = |k: &str| format!("maintenance.targets[].{k}");
        let id = t
            .str_of("id")
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 32
                    && s.bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
            .ok_or_else(|| Refused::Invalid(format!("{} is not [a-z0-9-]{{1,32}}", w("id"))))?;
        if m.targets.iter().any(|x| x.id == id) {
            return Err(Refused::Invalid(format!("maintenance target {id} twice")));
        }
        let path = path_or_null(t.get("path"), &w("path"))?
            .ok_or_else(|| Refused::Invalid(format!("{} is missing", w("path"))))?;
        let uid = u32::try_from(uint(
            t.get("uid").unwrap_or(&Value::Null),
            &w("uid"),
            u64::from(u32::MAX),
        )?)
        .unwrap_or(0);
        let mut x = MaintTarget {
            id,
            path,
            uid,
            ..MaintTarget::fseventsd()
        };
        if let Some(md) = t.get("mode") {
            x.mode = match md.as_str() {
                Some("off") => MaintMode::Off,
                Some("dry-run") => MaintMode::DryRun,
                Some("armed") => MaintMode::Armed,
                _ => {
                    return Err(Refused::Invalid(format!(
                        "{} is not off, dry-run or armed",
                        w("mode")
                    )))
                }
            };
        }
        if let Some(n) = t.field("footprint_mb") {
            x.footprint_mb = ranged(n, &w("footprint_mb"), 256, 1 << 20)?;
        }
        if let Some(n) = t.field("sustain_checks") {
            x.sustain_checks = u32::try_from(ranged(n, &w("sustain_checks"), 1, 60)?).unwrap_or(1);
        }
        if let Some(n) = t.field("max_per_day") {
            x.max_per_day = u32::try_from(ranged(n, &w("max_per_day"), 1, 24)?).unwrap_or(1);
        }
        if let Some(n) = t.field("min_gap_s") {
            x.min_gap_s = ranged(n, &w("min_gap_s"), 600, 86_400)?;
        }
        if let Some(n) = t.field("term_wait_s") {
            x.term_wait_s = ranged(n, &w("term_wait_s"), 1, 60)?;
        }
        if let Some(n) = t.field("respawn_s") {
            x.respawn_s = ranged(n, &w("respawn_s"), 1, 300)?;
        }
        // After a SIGKILL at `term_wait_s`, launchd needs time to start the new instance.
        if x.respawn_s < x.term_wait_s.saturating_add(5) {
            return Err(Refused::Invalid(format!(
                "want {} + 5 <= {}",
                w("term_wait_s"),
                w("respawn_s")
            )));
        }
        // One daemon, one cap: a second id for the same process would have a cap of its own.
        if m.targets.iter().any(|y| y.path == x.path && y.uid == x.uid) {
            return Err(Refused::Invalid(format!(
                "maintenance targets {} and another name the same path and uid",
                x.id
            )));
        }
        if let Some(e) = t.field("evidence") {
            let a = e
                .as_arr()
                .ok_or_else(|| Refused::Invalid(format!("{} is not a list", w("evidence"))))?;
            let mut ev = Vec::new();
            for s in a {
                let one = match s.as_str() {
                    Some("footprint") => Evidence::Footprint,
                    Some("vmmap") => Evidence::Vmmap,
                    Some("heap") => Evidence::Heap,
                    _ => {
                        return Err(Refused::Invalid(format!(
                            "{} names a step other than footprint, vmmap or heap",
                            w("evidence")
                        )))
                    }
                };
                if ev.contains(&one) {
                    return Err(Refused::Invalid(format!(
                        "{} repeats a step",
                        w("evidence")
                    )));
                }
                ev.push(one);
            }
            x.evidence = ev;
        }
        m.targets.push(x);
    }
    Ok(m)
}

/// Parse and validate the rules text. Unknown keys are refused, so a typo never silently means a default.
pub fn parse(text: &str) -> Result<Rules, Refused> {
    let v = json::parse(text).map_err(|e| Refused::Invalid(format!("not JSON: {e}")))?;
    only_keys(&v, &TOP, "rules")?;
    if v.field("v").and_then(Value::as_i64) != Some(1) {
        return Err(Refused::Invalid("v is not 1".into()));
    }
    let mode = match v.str_of("mode").as_deref() {
        Some("dry-run") => Mode::DryRun,
        Some("armed") => Mode::Armed,
        _ => return Err(Refused::Invalid("mode is not dry-run or armed".into())),
    };
    // A good file without "last_resort" arms the any-uid tier (the owner, 2026-12-12, after
    // L9 PASS 3/3 armed on the test Mac). No good file at all (Rules::default) and a refused file stay dry run.
    let mut r = Rules {
        mode,
        last_resort: LastResort::Armed,
        ..Rules::default()
    };
    let uids = v
        .field("uids")
        .and_then(Value::as_arr)
        .ok_or_else(|| Refused::Invalid("uids is not a list".into()))?;
    if uids.len() > MAX_UIDS {
        return Err(Refused::Invalid(format!("more than {MAX_UIDS} uids")));
    }
    for u in uids {
        let u = u32::try_from(uint(u, "uids[]", u64::from(u32::MAX))?).unwrap_or(0);
        if u == 0 {
            return Err(Refused::Invalid("uid 0 is never in scope".into()));
        }
        r.uids.push(u);
    }
    if let Some(t) = v.field("thresholds") {
        only_keys(t, &THRESHOLDS, "thresholds")?;
        let th = &mut r.thresholds;
        for (k, x) in t.as_obj().into_iter().flatten() {
            let w = format!("thresholds.{k}");
            match k.as_str() {
                "act_avail_pct" => th.act_avail_pct = pct(x, &w)?,
                "act_samples" => th.act_samples = pct(x, &w)?,
                "critical_avail_pct" => th.critical_avail_pct = pct(x, &w)?,
                "clear_avail_pct" => th.clear_avail_pct = pct(x, &w)?,
                "runaway_min_pct_ram" => th.runaway_min_pct_ram = pct(x, &w)?,
                "runaway_gate_avail_pct" => th.runaway_gate_avail_pct = pct(x, &w)?,
                "runaway_windows" => th.runaway_windows = pct(x, &w)?,
                "runaway_growth_mb_min" => th.runaway_growth_mb_min = uint(x, &w, 1 << 30)?,
                "runaway_window_s" => th.runaway_window_s = uint(x, &w, 3600)?,
                "disk_floor_mb" => th.disk_floor_mb = uint(x, &w, 1 << 30)?,
                "grower_min_mb" => th.grower_min_mb = uint(x, &w, 1 << 30)?,
                "disposable_min_mb" => th.disposable_min_mb = uint(x, &w, 1 << 30)?,
                "thrash_polls" => th.thrash_polls = pct(x, &w)?,
                "disk_min_write_mb_s" => th.disk_min_write_mb_s = uint(x, &w, 1 << 20)?,
                "poll_ms" => th.poll_ms = uint(x, &w, 600_000)?,
                "watch_poll_ms" => th.watch_poll_ms = uint(x, &w, 600_000)?,
                "last_resort_swap_floor_mb" => th.last_resort_swap_floor_mb = uint(x, &w, 1 << 20)?,
                _ => {}
            }
        }
    }
    let th = &r.thresholds;
    let bad = |w: &str| Err(Refused::Invalid(w.to_string()));
    if th.critical_avail_pct > th.act_avail_pct || th.act_avail_pct >= th.clear_avail_pct {
        return bad("want critical_avail_pct <= act_avail_pct < clear_avail_pct");
    }
    if th.act_samples == 0 || th.runaway_windows == 0 || th.thrash_polls == 0 {
        return bad("act_samples, runaway_windows and thrash_polls must be at least 1");
    }
    if th.runaway_window_s < 5 || th.poll_ms < 500 || th.watch_poll_ms < 200 {
        return bad("runaway_window_s >= 5, poll_ms >= 500 and watch_poll_ms >= 200");
    }
    if let Some(p) = v.field("protect") {
        r.protect = matchers(p, "protect")?;
    }
    if let Some(d) = v.field("disposable") {
        r.disposable = matchers(d, "disposable")?;
    }
    if let Some(c) = v.field("cpu_runaway") {
        only_keys(c, &["enabled", "cores", "minutes"], "cpu_runaway")?;
        if let Some(e) = c.field("enabled") {
            r.cpu_runaway.enabled = e
                .as_bool()
                .ok_or_else(|| Refused::Invalid("cpu_runaway.enabled is not a bool".into()))?;
        }
        if let Some(x) = c.field("cores") {
            r.cpu_runaway.cores = pct(x, "cpu_runaway.cores")?.max(1);
        }
        if let Some(x) = c.field("minutes") {
            r.cpu_runaway.minutes = pct(x, "cpu_runaway.minutes")?.max(1);
        }
    }
    if let Some(t) = v.field("test") {
        r.test = t
            .as_bool()
            .ok_or_else(|| Refused::Invalid("test is not a bool".into()))?;
    }
    r.old_reaper_state = path_or_null(v.get("old_reaper_state"), "old_reaper_state")?;
    if v.get("ballast").is_some() {
        r.ballast = path_or_null(v.get("ballast"), "ballast")?;
    }
    if let Some(d) = v.field("disk_rule") {
        r.disk_rule = d
            .as_bool()
            .ok_or_else(|| Refused::Invalid("disk_rule is not a bool".into()))?;
    }
    if let Some(x) = v.get("last_resort") {
        r.last_resort = match x.as_str() {
            Some("off") => LastResort::Off,
            Some("dry-run") => LastResort::DryRun,
            Some("armed") => LastResort::Armed,
            _ => {
                return Err(Refused::Invalid(
                    "last_resort is not off, dry-run or armed".into(),
                ))
            }
        };
    }
    if let Some(g) = v.get("guest") {
        r.guest = match g.as_str() {
            Some("auto") => GuestMode::Auto,
            Some("yes") => GuestMode::Yes,
            Some("no") => GuestMode::No,
            _ => return Err(Refused::Invalid("guest is not auto, yes or no".into())),
        };
    }
    match v.get("host") {
        None | Some(Value::Null) => {}
        Some(h) => {
            only_keys(h, &["path"], "host")?;
            let path = path_or_null(h.get("path"), "host.path")?
                .ok_or_else(|| Refused::Invalid("host.path is missing".into()))?;
            r.host = Some(HostRef { path });
        }
    }
    match v.get("hints") {
        None | Some(Value::Null) => {}
        Some(h) => {
            only_keys(h, &["path", "uid"], "hints")?;
            let path = path_or_null(h.get("path"), "hints.path")?
                .ok_or_else(|| Refused::Invalid("hints.path is missing".into()))?;
            let uid = u32::try_from(uint(
                h.get("uid").unwrap_or(&Value::Null),
                "hints.uid",
                u64::from(u32::MAX),
            )?)
            .unwrap_or(0);
            if uid == 0 {
                return Err(Refused::Invalid("hints.uid 0 is never in scope".into()));
            }
            if !r.uids.contains(&uid) {
                return Err(Refused::Invalid(format!(
                    "hints.uid {uid} is not one of uids"
                )));
            }
            r.hints = Some(HintsRef { path, uid });
        }
    }
    if let Some(c) = v.field("cpu_spin") {
        only_keys(
            c,
            &[
                "mode",
                "pct",
                "windows",
                "demote_after_s",
                "kill_tier_after_s",
                "kill_after_s",
                "min_age_s",
            ],
            "cpu_spin",
        )?;
        let cs = &mut r.cpu_spin;
        if let Some(m) = c.get("mode") {
            cs.mode = match m.as_str() {
                Some("off") => SpinMode::Off,
                Some("policy") => SpinMode::Policy,
                Some("uid") => SpinMode::Uid,
                _ => {
                    return Err(Refused::Invalid(
                        "cpu_spin.mode is not off, policy or uid".into(),
                    ))
                }
            };
        }
        if let Some(x) = c.field("pct") {
            cs.pct = pct(x, "cpu_spin.pct")?;
        }
        if let Some(x) = c.field("windows") {
            cs.windows = pct(x, "cpu_spin.windows")?;
        }
        secs_into(c, "demote_after_s", &mut cs.demote_after_s, "cpu_spin")?;
        secs_into(
            c,
            "kill_tier_after_s",
            &mut cs.kill_tier_after_s,
            "cpu_spin",
        )?;
        secs_into(c, "kill_after_s", &mut cs.kill_after_s, "cpu_spin")?;
        secs_into(c, "min_age_s", &mut cs.min_age_s, "cpu_spin")?;
        if cs.pct == 0 || cs.windows == 0 || cs.demote_after_s == 0 {
            return bad(
                "cpu_spin.pct, cpu_spin.windows and cpu_spin.demote_after_s must be at least 1",
            );
        }
        if cs.kill_tier_after_s < cs.demote_after_s || cs.kill_after_s < cs.kill_tier_after_s {
            return bad("want cpu_spin demote_after_s <= kill_tier_after_s <= kill_after_s");
        }
    }
    if let Some(c) = v.field("io_hog") {
        only_keys(
            c,
            &[
                "mode",
                "kill",
                "mb_s",
                "demote_after_s",
                "kill_tier_after_s",
            ],
            "io_hog",
        )?;
        let io = &mut r.io_hog;
        io.on = on_off(c, "io_hog", io.on)?;
        if let Some(x) = c.field("kill") {
            io.kill = x
                .as_bool()
                .ok_or_else(|| Refused::Invalid("io_hog.kill is not a bool".into()))?;
        }
        if let Some(x) = c.field("mb_s") {
            io.mb_s = uint(x, "io_hog.mb_s", 1 << 20)?;
        }
        secs_into(c, "demote_after_s", &mut io.demote_after_s, "io_hog")?;
        secs_into(c, "kill_tier_after_s", &mut io.kill_tier_after_s, "io_hog")?;
        if io.mb_s == 0 || io.demote_after_s == 0 || io.kill_tier_after_s < io.demote_after_s {
            return bad("want io_hog mb_s >= 1 and 1 <= demote_after_s <= kill_tier_after_s");
        }
    }
    if let Some(c) = v.field("cpu_swarm") {
        only_keys(
            c,
            &[
                "mode",
                "load_per_core",
                "busy_pct",
                "unit_cores",
                "after_s",
                "max_units",
            ],
            "cpu_swarm",
        )?;
        let sw = &mut r.cpu_swarm;
        sw.on = on_off(c, "cpu_swarm", sw.on)?;
        if let Some(x) = c.field("load_per_core") {
            sw.load_per_core = pct(x, "cpu_swarm.load_per_core")?;
        }
        if let Some(x) = c.field("busy_pct") {
            sw.busy_pct = pct(x, "cpu_swarm.busy_pct")?;
        }
        if let Some(x) = c.field("unit_cores") {
            sw.unit_cores = pct(x, "cpu_swarm.unit_cores")?;
        }
        if let Some(x) = c.field("max_units") {
            sw.max_units = pct(x, "cpu_swarm.max_units")?;
        }
        secs_into(c, "after_s", &mut sw.after_s, "cpu_swarm")?;
        if sw.load_per_core == 0
            || sw.busy_pct == 0
            || sw.unit_cores == 0
            || sw.after_s == 0
            || sw.max_units == 0
            || sw.max_units > crate::demote::MAX_UNITS
        {
            return bad("cpu_swarm numbers must be at least 1, and max_units at most 16");
        }
    }
    if let Some(c) = v.field("disk_fill") {
        only_keys(
            c,
            &[
                "mode",
                "demote_below_mb",
                "kill_below_mb",
                "min_write_mb_s",
                "min_streak_mb",
            ],
            "disk_fill",
        )?;
        let df = &mut r.disk_fill;
        df.on = on_off(c, "disk_fill", df.on)?;
        for (k, slot) in [
            ("demote_below_mb", &mut df.demote_below_mb),
            ("kill_below_mb", &mut df.kill_below_mb),
            ("min_write_mb_s", &mut df.min_write_mb_s),
            ("min_streak_mb", &mut df.min_streak_mb),
        ] {
            if let Some(x) = c.field(k) {
                *slot = uint(x, &format!("disk_fill.{k}"), 1 << 30)?;
            }
        }
        if df.kill_below_mb > df.demote_below_mb || df.min_write_mb_s == 0 || df.min_streak_mb == 0
        {
            return bad("want disk_fill kill_below_mb <= demote_below_mb, min_write_mb_s and min_streak_mb >= 1");
        }
    }
    r.maintenance = maintenance(v.get("maintenance"))?;
    Ok(r)
}

/// Read, check and parse.
pub fn load(path: &Path, owner: u32) -> Result<(Rules, Stamp), Refused> {
    let (text, stamp) = read_checked(path, owner, MAX_LEN)?;
    Ok((parse(&text)?, stamp))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const GOOD: &str = r#"{"v":1,"mode":"dry-run","uids":[201],
      "thresholds":{"act_avail_pct":15,"act_samples":3,"critical_avail_pct":8,"clear_avail_pct":25,
        "runaway_min_pct_ram":15,"runaway_growth_mb_min":1536,"runaway_windows":3,"runaway_window_s":30,
        "runaway_gate_avail_pct":40,"disk_floor_mb":1024,"grower_min_mb":1024,"poll_ms":10000,"watch_poll_ms":2000},
      "protect":[{"path":"/opt/x/bin/keep"},{"prefix":"/opt/keep/"},{"name":"tmux"}],
      "disposable":[{"name":"ollama"}],
      "cpu_runaway":{"enabled":false,"cores":4,"minutes":10}}"#;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lifeboat-rules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn me() -> u32 {
        bold_sys::euid()
    }

    #[test]
    fn the_brief_schema_parses_with_its_numbers() {
        let r = parse(GOOD).unwrap();
        assert_eq!(r.mode, Mode::DryRun);
        assert_eq!(r.uids, [201]);
        assert_eq!(r.thresholds, Thresholds::default());
        assert_eq!(r.protect.len(), 3);
        assert!(r.protect[2].hit(b"/usr/local/bin/tmux") && !r.protect[2].hit(b"/x/tmux2"));
        assert!(r.protect[1].hit(b"/opt/keep/a") && !r.protect[1].hit(b"/opt/keeper"));
        assert!(r.protect[0].hit(b"/opt/x/bin/keep") && !r.protect[0].hit(b"/opt/x/bin/keep2"));
        assert!(!r.cpu_runaway.enabled);
        assert_eq!(
            r.last_resort,
            LastResort::Armed,
            "absent in a good file: armed"
        );
        assert_eq!(
            Rules::default().last_resort,
            LastResort::DryRun,
            "no good file: dry run"
        );
        for (t, want) in [
            ("off", LastResort::Off),
            ("dry-run", LastResort::DryRun),
            ("armed", LastResort::Armed),
        ] {
            let text = GOOD.replace("\"v\":1", &format!("\"v\":1,\"last_resort\":\"{t}\""));
            assert_eq!(parse(&text).unwrap().last_resort, want);
        }
        assert_eq!(
            parse(&GOOD.replace("dry-run", "armed")).unwrap().mode,
            Mode::Armed
        );
    }

    #[test]
    fn the_guest_key_is_auto_yes_or_no() {
        assert_eq!(parse(GOOD).unwrap().guest, GuestMode::Auto, "absent: auto");
        let with = |g: &str| GOOD.replace("\"v\":1", &format!("\"v\":1,\"guest\":{g}"));
        for (t, want) in [
            ("auto", GuestMode::Auto),
            ("yes", GuestMode::Yes),
            ("no", GuestMode::No),
        ] {
            assert_eq!(parse(&with(&format!("\"{t}\""))).unwrap().guest, want);
        }
        for bad in ["true", "\"maybe\"", "null", "1", "\"YES\""] {
            assert!(
                matches!(parse(&with(bad)), Err(Refused::Invalid(_))),
                "{bad}"
            );
        }
        assert!(GuestMode::Auto.resolve(true) && !GuestMode::Auto.resolve(false));
        assert!(GuestMode::Yes.resolve(false) && !GuestMode::No.resolve(true));
    }

    #[test]
    fn the_host_key_names_one_absolute_path_and_nothing_else() {
        assert_eq!(parse(GOOD).unwrap().host, None, "absent: no hint input");
        let with = |h: &str| GOOD.replace("\"v\":1", &format!("\"v\":1,\"host\":{h}"));
        assert_eq!(
            parse(&with(r#"{"path":"/Library/BoldOS-guest/hint.json"}"#))
                .unwrap()
                .host,
            Some(HostRef {
                path: "/Library/BoldOS-guest/hint.json".into()
            })
        );
        assert_eq!(parse(&with("null")).unwrap().host, None);
        for bad in [
            r#"{}"#,
            r#"{"path":null}"#,
            r#"{"path":"rel/hint.json"}"#,
            r#"{"path":"/h","uid":0}"#,
            r#""/h""#,
            "true",
        ] {
            assert!(
                matches!(parse(&with(bad)), Err(Refused::Invalid(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn bad_json_unknown_keys_and_bad_values_are_refused() {
        let invalid = |t: &str| matches!(parse(t), Err(Refused::Invalid(_)));
        assert!(invalid("{"), "bad JSON");
        assert!(invalid(
            &GOOD
                .replace("\"test\"", "x")
                .replace("\"v\":1", "\"v\":1,\"extra\":1")
        ));
        assert!(
            invalid(&GOOD.replace("\"poll_ms\"", "\"pol_ms\"")),
            "a typo in thresholds"
        );
        assert!(invalid(
            &GOOD.replace("{\"name\":\"tmux\"}", "{\"regex\":\"t.*\"}")
        ));
        assert!(invalid(&GOOD.replace(
            "{\"name\":\"tmux\"}",
            "{\"name\":\"a\",\"path\":\"/b\"}"
        )));
        assert!(invalid(
            &GOOD.replace("\"minutes\":10", "\"minutes\":10,\"x\":1")
        ));
        assert!(invalid(&GOOD.replace("[201]", "[0]")), "uid 0");
        assert!(invalid(&GOOD.replace("[201]", "[-5]")));
        assert!(invalid(&GOOD.replace("dry-run", "on")));
        assert!(invalid(&GOOD.replace("\"v\":1", "\"v\":2")));
        assert!(invalid(
            &GOOD.replace("\"clear_avail_pct\":25", "\"clear_avail_pct\":10")
        ));
        assert!(invalid(
            &GOOD.replace("\"act_avail_pct\":15", "\"act_avail_pct\":150")
        ));
        assert!(invalid(&GOOD.replace(
            "{\"prefix\":\"/opt/keep/\"}",
            "{\"prefix\":\"rel/\"}"
        )));
        assert!(invalid(&GOOD.replace("\"poll_ms\":10000", "\"poll_ms\":1")));
        assert!(invalid(
            &GOOD.replace("\"v\":1", "\"v\":1,\"last_resort\":\"on\"")
        ));
        assert!(invalid(
            &GOOD.replace("\"v\":1", "\"v\":1,\"last_resort\":true")
        ));
        // The policy file's place: an absolute path and a uid that is one of `uids` (never 0), nothing else.
        let hints = |h: &str| GOOD.replace("\"v\":1", &format!("\"v\":1,\"hints\":{h}"));
        assert_eq!(
            parse(&hints(r#"{"path":"/u/p.json","uid":201}"#))
                .unwrap()
                .hints,
            Some(HintsRef {
                path: "/u/p.json".into(),
                uid: 201
            })
        );
        assert_eq!(parse(&hints("null")).unwrap().hints, None);
        assert_eq!(parse(GOOD).unwrap().hints, None, "absent: no policy");
        assert!(invalid(&hints(r#"{"path":"/u/p.json","uid":0}"#)), "uid 0");
        assert!(
            invalid(&hints(r#"{"path":"/u/p.json","uid":202}"#)),
            "not in uids"
        );
        assert!(
            invalid(&hints(r#"{"path":"u/p.json","uid":201}"#)),
            "relative"
        );
        assert!(invalid(&hints(r#"{"uid":201}"#)), "no path");
        assert!(
            invalid(&hints(r#"{"path":"/u/p.json","uid":201,"x":1}"#)),
            "unknown key"
        );
        // The spin rule: on for policy targets by default; off, uid, a percent and a window count; bad values refused.
        assert_eq!(parse(GOOD).unwrap().cpu_spin, CpuSpin::default());
        let spin = |c: &str| GOOD.replace("\"v\":1", &format!("\"v\":1,\"cpu_spin\":{c}"));
        // An old file (before the ladder, 2026-12-13) still parses; `windows` is kept and not used.
        let c = parse(&spin(r#"{"mode":"uid","pct":95,"windows":4}"#))
            .unwrap()
            .cpu_spin;
        assert_eq!((c.mode, c.pct, c.windows), (SpinMode::Uid, 95, 4));
        assert_eq!(
            (c.demote_after_s, c.kill_tier_after_s, c.kill_after_s),
            (180, 600, 1800)
        );
        let c = parse(&spin(
            r#"{"demote_after_s":10,"kill_tier_after_s":20,"kill_after_s":30,"min_age_s":0}"#,
        ))
        .unwrap()
        .cpu_spin;
        assert_eq!(
            (
                c.demote_after_s,
                c.kill_tier_after_s,
                c.kill_after_s,
                c.min_age_s
            ),
            (10, 20, 30, 0)
        );
        assert_eq!(
            parse(&spin(r#"{"mode":"off"}"#)).unwrap().cpu_spin.mode,
            SpinMode::Off
        );
        for bad in [
            r#"{"mode":"all"}"#,
            r#"{"pct":0}"#,
            r#"{"pct":101}"#,
            r#"{"windows":0}"#,
            r#"{"mode":"off","x":1}"#,
            r#"{"demote_after_s":0}"#,
            r#"{"demote_after_s":700}"#,
            r#"{"kill_tier_after_s":700,"kill_after_s":600}"#,
            r#"{"min_age_s":86401}"#,
        ] {
            assert!(invalid(&spin(bad)), "{bad}");
        }
        // The other demotion rules: on by default, "off" and numbers parse, bad values and unknown keys refused.
        let r0 = parse(GOOD).unwrap();
        assert!(r0.io_hog.on && r0.cpu_swarm.on && r0.disk_fill.on);
        let with = |k: &str, c: &str| GOOD.replace("\"v\":1", &format!("\"v\":1,\"{k}\":{c}"));
        let r1 = parse(&with("io_hog", r#"{"mode":"off","mb_s":50,"kill":true}"#)).unwrap();
        assert_eq!(
            (r1.io_hog.on, r1.io_hog.mb_s, r1.io_hog.kill),
            (false, 50, true)
        );
        assert!(!r0.io_hog.kill, "the io-hog kill is opt-in");
        let r2 = parse(&with("cpu_swarm", r#"{"load_per_core":2,"max_units":2}"#)).unwrap();
        assert_eq!((r2.cpu_swarm.load_per_core, r2.cpu_swarm.max_units), (2, 2));
        let r3 = parse(&with(
            "disk_fill",
            r#"{"demote_below_mb":5000,"kill_below_mb":2000}"#,
        ))
        .unwrap();
        assert_eq!(
            (r3.disk_fill.demote_below_mb, r3.disk_fill.kill_below_mb),
            (5000, 2000)
        );
        for (k, bad) in [
            ("io_hog", r#"{"mode":"yes"}"#),
            ("io_hog", r#"{"kill":1}"#),
            ("io_hog", r#"{"mb_s":0}"#),
            ("io_hog", r#"{"demote_after_s":700}"#),
            ("cpu_swarm", r#"{"max_units":17}"#),
            ("cpu_swarm", r#"{"busy_pct":0}"#),
            ("disk_fill", r#"{"kill_below_mb":30000}"#),
            ("disk_fill", r#"{"x":1}"#),
        ] {
            assert!(invalid(&with(k, bad)), "{k} {bad}");
        }
        // Maintenance restarts: absent is fseventsd in dry run, null is none, the documented example parses,
        // bad values and unknown keys are refused.
        let mt = |c: &str| GOOD.replace("\"v\":1", &format!("\"v\":1,\"maintenance\":{c}"));
        assert_eq!(parse(GOOD).unwrap().maintenance, Maintenance::default());
        assert_eq!(
            Maintenance::default().targets[0].mode,
            MaintMode::DryRun,
            "the default target ships in dry run"
        );
        assert!(parse(&mt("null")).unwrap().maintenance.targets.is_empty());
        let ex = format!(
            r#"{{"check_s":60,"targets":[{{"id":"fseventsd","path":"{FSEVENTSD_PATH}","uid":0,"mode":"armed",
              "footprint_mb":4096,"sustain_checks":3,"max_per_day":3,"min_gap_s":3600,
              "evidence":["footprint","vmmap","heap"],"term_wait_s":10,"respawn_s":30}}]}}"#
        );
        let m = parse(&mt(&ex)).unwrap().maintenance;
        assert_eq!(
            (
                m.targets.len(),
                m.targets[0].mode,
                m.targets[0].evidence.len()
            ),
            (1, MaintMode::Armed, 3)
        );
        let one = |k: &str| {
            mt(&format!(
                r#"{{"targets":[{{"id":"a","path":"/x/a","uid":0{k}}}]}}"#
            ))
        };
        assert!(parse(&one("")).is_ok(), "the minimal target parses");
        assert!(
            parse(&one(",\"term_wait_s\":10,\"respawn_s\":15")).is_ok(),
            "5 s after the wait is enough"
        );
        for bad in [
            ",\"x\":1",
            ",\"footprint_mb\":100",
            ",\"evidence\":[\"sample\"]",
            ",\"evidence\":[\"heap\",\"heap\"]",
            ",\"term_wait_s\":20,\"respawn_s\":10",
            ",\"term_wait_s\":10,\"respawn_s\":14",
            ",\"mode\":\"armed\",\"mode\":\"off\"",
            ",\"min_gap_s\":60",
            ",\"mode\":\"on\"",
        ] {
            assert!(invalid(&one(bad)), "{bad}");
        }
        assert!(
            invalid(&mt(r#"{"targets":[{"id":"a","path":"x/a","uid":0}]}"#)),
            "relative"
        );
        assert!(
            invalid(&mt(r#"{"targets":[{"id":"A b","path":"/x","uid":0}]}"#)),
            "bad id"
        );
        assert!(
            invalid(&mt(
                r#"{"targets":[{"id":"a","path":"/x","uid":0},{"id":"a","path":"/y","uid":0}]}"#
            )),
            "duplicate id"
        );
        assert!(
            invalid(&mt(
                r#"{"targets":[{"id":"a","path":"/x","uid":0},{"id":"b","path":"/x","uid":0}]}"#
            )),
            "the same process under two ids"
        );
        assert!(
            parse(&mt(
                r#"{"targets":[{"id":"a","path":"/x","uid":0},{"id":"b","path":"/x","uid":501}]}"#
            ))
            .is_ok(),
            "the same path for another uid is another process"
        );
        assert!(invalid(&mt(r#"{"check_s":60}"#)), "no targets");
        assert!(invalid(&mt(r#"{"targets":[],"x":1}"#)), "unknown key");
        // The effective mode: armed only when all three are armed; last_resort off turns it off.
        let a = MaintMode::Armed;
        assert_eq!(a.capped(Mode::Armed, LastResort::Armed), MaintMode::Armed);
        assert_eq!(a.capped(Mode::DryRun, LastResort::Armed), MaintMode::DryRun);
        assert_eq!(a.capped(Mode::Armed, LastResort::DryRun), MaintMode::DryRun);
        assert_eq!(a.capped(Mode::Armed, LastResort::Off), MaintMode::Off);
        // Negative control: the untouched text passes, so the edits did the refusing.
        assert!(parse(GOOD).is_ok());
    }

    #[test]
    fn a_symlink_two_links_a_stranger_a_writable_mode_and_a_big_file_are_refused() {
        let d = dir("unsafe");
        let good = d.join("rules.json");
        std::fs::write(&good, GOOD).unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&good, me()).is_ok(), "control: the plain file loads");
        let unsafe_ = |p: &Path, owner: u32| matches!(load(p, owner), Err(Refused::Unsafe(_)));
        assert!(unsafe_(&good, me() + 1), "wrong owner");
        assert!(
            matches!(load(&good, 0), Err(Refused::Unsafe(_))) || me() == 0,
            "not root's"
        );
        std::os::unix::fs::symlink(&good, d.join("link")).unwrap();
        assert!(unsafe_(&d.join("link"), me()), "symlink");
        std::fs::hard_link(&good, d.join("hard")).unwrap();
        assert!(unsafe_(&good, me()), "two links");
        std::fs::remove_file(d.join("hard")).unwrap();
        assert!(load(&good, me()).is_ok(), "one link again");
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(unsafe_(&good, me()), "world writable");
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&good, me()).is_ok(), "tighter than 0644 is fine");
        let big = d.join("big.json");
        std::fs::write(&big, vec![b' '; (MAX_LEN + 1) as usize]).unwrap();
        assert!(unsafe_(&big, me()), "over the cap");
        std::fs::create_dir(d.join("dir")).unwrap();
        assert!(unsafe_(&d.join("dir"), me()), "a directory");
        assert_eq!(load(&d.join("none"), me()), Err(Refused::Absent));
        let _ = std::fs::remove_dir_all(&d);
    }
}
