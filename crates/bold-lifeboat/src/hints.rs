//! The owner's policy file ("hints", `docs/history/lifeboat-design-and-experiments.md`, "The policy file"): kill tiers, pid lines and protect
//! entries written by a user-level tool of ONE uid, for that uid's processes only.
//!
//! `rules.json` names the file and its uid (`"hints": {"path": "...", "uid": 501}`); the lifeboat never looks for a
//! policy file by itself. The file is checked like `rules.json` (`strict::read_checked`): opened with `O_NOFOLLOW`
//! and `O_NONBLOCK`, a regular file with one link, owned by exactly that uid, no group or world write bit, at most
//! 64 KiB; before the open, `lstat` must already show a regular file owned by that uid. Unknown keys are refused at
//! every level. A refused file is ignored with one `refuse` line and the last good policy is kept; an absent file
//! means no policy.
//!
//! What a policy may do (the owner, 2026-12-12; this reverses "a hint may only narrow the kill
//! set"): ADD kill targets (tiers and pid lines) and protect entries, limited to processes of the policy's uid.
//! The uid can already signal its own processes, so the file grants no new power; the lifeboat checks (pid, start,
//! uid) again before every signal, so a pid reused by another uid is never reached. The compiled-in protect list
//! and the rules' `protect` list still win, with one exception: a pid line with `"unit": "group"` that names a
//! `/bin/` shell leading its own process group (a terminal session) makes that group killable (`kill::group_plan`).
//!
//! Matching is exact path, path prefix and basename (no regex: std has none). `argv_contains` is refused: the lifeboat
//! reads no argv (bold-sys `proc_argv` exists since 2026-12-20, but a 16 KiB read per process does not belong in the
//! decide-and-kill loop, and argv can hold a secret).
//!
//! Parsing allocates. It runs at start and when the file's stamp (`strict::Stamp`) changes, never inside the
//! decide-and-kill loop.

use crate::rules;
use bold_lifeboat_contract::strict::{self, only_keys, uint, Refused, Stamp};
use bold_proto::json::{self, Value};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// At most this many tiers, pid lines and protect entries.
pub const MAX_TIERS: usize = 32;
pub const MAX_PIDS: usize = 512;
pub const MAX_PROTECT: usize = 512;
/// At most this many `cpu_ok` and `io_ok` matchers each.
pub const MAX_OK: usize = 128;
/// The longest tier or pid-line name, in bytes (the log's `rule` is `tier:<name>` or `pid:<name>`).
pub const MAX_NAME: usize = 64;
/// A pid line's start time matches the process's when they differ by at most this many seconds. The writer reads
/// a start time in whole seconds (`now - etime` is good to about a second); the old reaper used the same 2 s.
pub const START_SLACK_S: u64 = 2;

/// When a policy target may be killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    /// At the act level (no growth or thrash needed) and at critical.
    Act,
    /// Only at critical.
    Critical,
    /// Never (`"level": "none"`, 2026-12-13): a class-only tier. Its members get the tier's `cpu` class and
    /// `boundary`, and it is never a memory target (`decide::policy_pick` skips it). A pid line may not name it.
    Never,
}

/// What a kill of a policy target signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// The process and its descendants (the lifeboat's ordinary kill set, walls respected).
    Process,
    /// The process group it leads, with every descendant (`kill::group_plan`). Only when the target is its group's
    /// leader; otherwise it is killed as a process.
    Group,
}

/// What the CPU and I/O demotion rules may do to a tier's members (`"cpu"`; docs/history/lifeboat-design-and-experiments.md, "Demotion and
/// escalation"). Replaces the tier's `"spin"` bool of 2026-12-12, which still parses: `true` is `Kill`, `false`
/// `Exempt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuClass {
    /// Demoted, then killed later (the CPU ladder after `kill_tier_after_s`, the I/O rule after its own). The default.
    Kill,
    /// Demoted, never killed by the CPU, I/O or disk-fill rules (an idle session).
    DemoteOnly,
    /// Never demoted or killed by the CPU, swarm or I/O-rate rules: its owner tool manages its priority (a
    /// simulator). The disk-fill stage still covers it: a disk-filling simulator is an emergency.
    Exempt,
}

impl CpuClass {
    pub fn name(self) -> &'static str {
        match self {
            CpuClass::Kill => "kill",
            CpuClass::DemoteOnly => "demote-only",
            CpuClass::Exempt => "exempt",
        }
    }
}

/// An executable-path matcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Match {
    Exe(String),
    ExePrefix(String),
    Basename(String),
}

impl Match {
    pub fn hit(&self, path: &[u8]) -> bool {
        match self {
            Match::Exe(t) => path == t.as_bytes(),
            Match::ExePrefix(t) => path.starts_with(t.as_bytes()),
            Match::Basename(t) => rules::basename(path) == t.as_bytes(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tier {
    pub name: String,
    /// Lower is killed first.
    pub rank: u32,
    pub at: At,
    /// None: the tier has only pid lines.
    pub m: Option<Match>,
    pub unit: Unit,
    /// What the CPU and I/O rules may do to a member (`"cpu"`, or the older `"spin"` bool). Default `Kill`.
    pub cpu: CpuClass,
    /// `"boundary": true`: a swarm unit's walk up stops below a member (the owner's agent binary, so each command
    /// it runs through a shell is its own unit; `table::Table::unit_parent`). Default false.
    pub boundary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PidLine {
    pub pid: i32,
    pub start_s: u64,
    /// Index into `Policy::tiers`.
    pub tier: usize,
    /// Orders lines of one tier (lower first).
    pub rank: u32,
    pub unit: Unit,
    pub name: String,
}

/// A `protect`, `cpu_ok` or `io_ok` entry: a matcher, or a pid line (pid and start time, matched within 2 s).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Protect {
    Match(Match),
    Pid { pid: i32, start_s: u64 },
}

impl Protect {
    pub fn hits(&self, pid: i32, start_us: u64, path: &[u8]) -> bool {
        match self {
            Protect::Match(m) => m.hit(path),
            Protect::Pid { pid: q, start_s } => *q == pid && start_matches(start_us, *start_s),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub uid: u32,
    pub tiers: Vec<Tier>,
    pub pids: Vec<PidLine>,
    pub protect: Vec<Protect>,
    /// May burn CPU (compilers, inference): never demoted or killed by the CPU ladder, the swarm rule or the I/O-rate
    /// rule. The disk-fill stage still covers them. A matcher, or a pid line (an interpreter told apart only by argv).
    pub cpu_ok: Vec<Protect>,
    /// May do heavy I/O (indexing, backup): never demoted or killed by the I/O-rate rule or the disk-fill stage.
    pub io_ok: Vec<Protect>,
}

/// Does a process that started at `start_us` (µs) match a line's `start_s` (s)?
pub fn start_matches(start_us: u64, start_s: u64) -> bool {
    (start_us / 1_000_000).abs_diff(start_s) <= START_SLACK_S
}

impl Policy {
    /// Does a protect entry name this process? (The caller checks the uid.)
    pub fn protects(&self, pid: i32, start_us: u64, path: &[u8]) -> bool {
        self.protect.iter().any(|p| p.hits(pid, start_us, path))
    }

    /// Do the `cpu_ok` entries name this process? (The caller checks the uid.)
    pub fn cpu_ok_hits(&self, pid: i32, start_us: u64, path: &[u8]) -> bool {
        self.cpu_ok.iter().any(|p| p.hits(pid, start_us, path))
    }

    /// Do the `io_ok` entries name this process? (The caller checks the uid.)
    pub fn io_ok_hits(&self, pid: i32, start_us: u64, path: &[u8]) -> bool {
        self.io_ok.iter().any(|p| p.hits(pid, start_us, path))
    }

    /// The pid line naming this process (pid and start), if any: the first one.
    pub fn pid_line(&self, pid: i32, start_us: u64) -> Option<usize> {
        self.pids
            .iter()
            .position(|l| l.pid == pid && start_matches(start_us, l.start_s))
    }

    /// The tier whose matcher hits this path, the lowest rank first (ties: the first listed).
    pub fn tier_of(&self, path: &[u8]) -> Option<usize> {
        let mut best: Option<(usize, u32)> = None;
        for (i, t) in self.tiers.iter().enumerate() {
            if t.m.as_ref().is_some_and(|m| m.hit(path)) && best.is_none_or(|(_, r)| t.rank < r) {
                best = Some((i, t.rank));
            }
        }
        best.map(|(i, _)| i)
    }

    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} tiers, {} pid lines, {} protect",
            self.tiers.len(),
            self.pids.len(),
            self.protect.len()
        );
        // Only when present, so the line of a policy without them reads as before.
        if !self.cpu_ok.is_empty() || !self.io_ok.is_empty() {
            s.push_str(&format!(
                ", {} cpu_ok, {} io_ok",
                self.cpu_ok.len(),
                self.io_ok.len()
            ));
        }
        s
    }
}

fn rank(v: Option<&Value>, what: &str) -> Result<u32, Refused> {
    match v {
        None => Ok(0),
        Some(x) => Ok(u32::try_from(uint(x, what, 1_000_000)?).unwrap_or(0)),
    }
}

fn pid(v: Option<&Value>, what: &str) -> Result<i32, Refused> {
    let p = uint(v, what, u64::from(i32::MAX.unsigned_abs()))?;
    let p = i32::try_from(p).unwrap_or(0);
    if p <= 1 {
        return Err(Refused::Invalid(format!("{what} must be above 1")));
    }
    Ok(p)
}

fn start_s(v: Option<&Value>, what: &str) -> Result<u64, Refused> {
    let s = uint(v, what, 1 << 40)?;
    if s == 0 {
        return Err(Refused::Invalid(format!("{what} must be above 0")));
    }
    Ok(s)
}

/// A name: 1 to `MAX_NAME` bytes of letters, digits and `._:@/-`.
fn name(v: Option<&Value>, what: &str) -> Result<String, Refused> {
    let s = v
        .and_then(Value::as_str)
        .ok_or_else(|| Refused::Invalid(format!("{what} is not a string")))?;
    let ok = !s.is_empty()
        && s.len() <= MAX_NAME
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:@/-".contains(&c));
    if !ok {
        return Err(Refused::Invalid(format!(
            "{what} must be 1-{MAX_NAME} letters, digits or ._:@/-"
        )));
    }
    Ok(s.to_string())
}

fn unit(v: Option<&Value>, what: &str) -> Result<Unit, Refused> {
    match v.and_then(Value::as_str) {
        Some("process") => Ok(Unit::Process),
        Some("group") => Ok(Unit::Group),
        _ => Err(Refused::Invalid(format!("{what} is not process or group"))),
    }
}

const MATCH_KEYS: [&str; 4] = ["exe", "exe_prefix", "basename", "argv_contains"];

/// One matcher object: exactly one of `exe`, `exe_prefix`, `basename` (`argv_contains` is refused, see the module
/// doc).
fn matcher(v: &Value, what: &str) -> Result<Match, Refused> {
    only_keys(v, &MATCH_KEYS, what)?;
    let o = v.as_obj().map_or(&[][..], Vec::as_slice);
    let [(k, t)] = o else {
        return Err(Refused::Invalid(format!(
            "{what} must have exactly one key"
        )));
    };
    if k == "argv_contains" {
        return Err(Refused::Invalid(format!(
            "{what}.argv_contains is not supported: the lifeboat reads no argv (it can hold a secret)"
        )));
    }
    let text = t
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 1024)
        .ok_or_else(|| Refused::Invalid(format!("{what}.{k} is not a short string")))?;
    match k.as_str() {
        "exe" | "exe_prefix" if !text.starts_with('/') => Err(Refused::Invalid(format!(
            "{what}.{k} is not an absolute path"
        ))),
        "exe" => Ok(Match::Exe(text.to_string())),
        "exe_prefix" => Ok(Match::ExePrefix(text.to_string())),
        _ if text.contains('/') => Err(Refused::Invalid(format!("{what}.basename has a slash"))),
        _ => Ok(Match::Basename(text.to_string())),
    }
}

/// A `protect`, `cpu_ok` or `io_ok` entry: `{"pid", "start_s", "name"}` (name optional) or one matcher.
fn entry(e: &Value, what: &str) -> Result<Protect, Refused> {
    if e.field("pid").is_none() {
        return Ok(Protect::Match(matcher(e, what)?));
    }
    only_keys(e, &["pid", "start_s", "name"], what)?;
    if e.field("name").is_some() {
        name(e.field("name"), &format!("{what}.name"))?;
    }
    Ok(Protect::Pid {
        pid: pid(e.field("pid"), &format!("{what}.pid"))?,
        start_s: start_s(e.field("start_s"), &format!("{what}.start_s"))?,
    })
}

fn list<'a>(v: Option<&'a Value>, what: &str, max: usize) -> Result<&'a [Value], Refused> {
    let Some(v) = v else { return Ok(&[]) };
    let a = v
        .as_arr()
        .ok_or_else(|| Refused::Invalid(format!("{what} is not a list")))?;
    if a.len() > max {
        return Err(Refused::Invalid(format!(
            "{what} has {} entries, over {max}",
            a.len()
        )));
    }
    Ok(a.as_slice())
}

/// Parse and validate a policy for `uid`. Unknown keys are refused, so a typo never silently means a default.
pub fn parse(text: &str, uid: u32) -> Result<Policy, Refused> {
    let v = json::parse(text).map_err(|e| Refused::Invalid(format!("not JSON: {e}")))?;
    only_keys(
        &v,
        &["v", "tiers", "pids", "protect", "cpu_ok", "io_ok"],
        "policy",
    )?;
    if v.field("v").and_then(Value::as_i64) != Some(1) {
        return Err(Refused::Invalid("v is not 1".into()));
    }
    let mut p = Policy {
        uid,
        tiers: Vec::new(),
        pids: Vec::new(),
        protect: Vec::new(),
        cpu_ok: Vec::new(),
        io_ok: Vec::new(),
    };
    for t in list(v.field("tiers"), "tiers", MAX_TIERS)? {
        only_keys(
            t,
            &[
                "name", "rank", "level", "match", "unit", "spin", "cpu", "boundary",
            ],
            "tiers[]",
        )?;
        let n = name(t.field("name"), "tiers[].name")?;
        if p.tiers.iter().any(|x| x.name == n) {
            return Err(Refused::Invalid(format!("tier {n} is listed twice")));
        }
        let at = match t.str_of("level").as_deref() {
            Some("act") => At::Act,
            Some("critical") => At::Critical,
            Some("none") => At::Never,
            _ => {
                return Err(Refused::Invalid(format!(
                    "tiers[{n}].level is not act, critical or none"
                )))
            }
        };
        let m = match t.field("match") {
            None => None,
            Some(m) => Some(matcher(m, "tiers[].match")?),
        };
        let cpu = match (t.field("spin"), t.field("cpu")) {
            (Some(_), Some(_)) => {
                return Err(Refused::Invalid(format!(
                    "tiers[{n}] has both spin and cpu: write cpu only"
                )))
            }
            (None, None) => CpuClass::Kill,
            (Some(x), None) => match x.as_bool() {
                Some(true) => CpuClass::Kill,
                Some(false) => CpuClass::Exempt,
                None => return Err(Refused::Invalid(format!("tiers[{n}].spin is not a bool"))),
            },
            (None, Some(x)) => match x.as_str() {
                Some("kill") => CpuClass::Kill,
                Some("demote-only") => CpuClass::DemoteOnly,
                Some("exempt") => CpuClass::Exempt,
                _ => {
                    return Err(Refused::Invalid(format!(
                        "tiers[{n}].cpu is not kill, demote-only or exempt"
                    )))
                }
            },
        };
        let boundary = match t.field("boundary") {
            None => false,
            Some(x) => x
                .as_bool()
                .ok_or_else(|| Refused::Invalid(format!("tiers[{n}].boundary is not a bool")))?,
        };
        p.tiers.push(Tier {
            rank: rank(t.field("rank"), "tiers[].rank")?,
            at,
            m,
            unit: unit(t.field("unit"), "tiers[].unit")?,
            cpu,
            boundary,
            name: n,
        });
    }
    for l in list(v.field("pids"), "pids", MAX_PIDS)? {
        only_keys(
            l,
            &["pid", "start_s", "tier", "rank", "unit", "name"],
            "pids[]",
        )?;
        let tn = name(l.field("tier"), "pids[].tier")?;
        let tier =
            p.tiers.iter().position(|t| t.name == tn).ok_or_else(|| {
                Refused::Invalid(format!("pids[].tier {tn} is not a listed tier"))
            })?;
        // A pid line is a kill target; a class-only tier has none. Refused rather than ignored, so a writer that
        // meant a kill learns at once (`check-hints`).
        if p.tiers.get(tier).is_some_and(|t| t.at == At::Never) {
            return Err(Refused::Invalid(format!(
                "pids[].tier {tn} has level none: a pid line may not name a class-only tier"
            )));
        }
        let unit = match l.field("unit") {
            None => p.tiers.get(tier).map_or(Unit::Process, |t| t.unit),
            Some(u) => unit(Some(u), "pids[].unit")?,
        };
        p.pids.push(PidLine {
            pid: pid(l.field("pid"), "pids[].pid")?,
            start_s: start_s(l.field("start_s"), "pids[].start_s")?,
            tier,
            rank: rank(l.field("rank"), "pids[].rank")?,
            unit,
            name: name(l.field("name"), "pids[].name")?,
        });
    }
    for e in list(v.field("protect"), "protect", MAX_PROTECT)? {
        p.protect.push(entry(e, "protect[]")?);
    }
    for e in list(v.field("cpu_ok"), "cpu_ok", MAX_OK)? {
        p.cpu_ok.push(entry(e, "cpu_ok[]")?);
    }
    for e in list(v.field("io_ok"), "io_ok", MAX_OK)? {
        p.io_ok.push(entry(e, "io_ok[]")?);
    }
    Ok(p)
}

/// Read, check and parse the policy at `path` for `uid` (see the module doc). The `lstat` first refuses a link or
/// another owner before the file is even opened.
pub fn load(path: &Path, uid: u32) -> Result<Policy, Refused> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refused::Absent),
        Err(e) => return Err(Refused::Io(format!("lstat: {e}"))),
        Ok(m) if m.file_type().is_symlink() => return Err(Refused::Unsafe("is a symlink".into())),
        Ok(m) if !m.file_type().is_file() => {
            return Err(Refused::Unsafe("is not a regular file".into()))
        }
        Ok(m) if m.uid() != uid => {
            return Err(Refused::Unsafe(format!(
                "is owned by uid {}, not {uid}",
                m.uid()
            )))
        }
        Ok(_) => {}
    }
    let (text, _) = strict::read_checked(path, uid, rules::MAX_LEN)?;
    parse(&text, uid)
}

/// What the daemon keeps about the policy between polls.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// The (path, uid) the rules named when this was loaded.
    pub cfg: Option<rules::HintsRef>,
    /// The policy in force (the last good one after a refusal).
    pub policy: Option<Policy>,
    /// The stamp of the file at the last look (None: absent).
    pub stamp: Option<Stamp>,
    /// The file as `stamp` names it was read. False after an I/O error, so the next poll tries again.
    pub read_once: bool,
    /// "off", "absent", "ok: ...", or "refused: ...".
    pub text: String,
}

/// What a reload did, for the log.
#[derive(Debug, PartialEq, Eq)]
pub enum Reload {
    /// Nothing changed.
    Same,
    /// Loaded: the summary.
    Loaded(String),
    /// No file (or no `hints` in the rules): no policy.
    Off(String),
    /// Refused: the reason (the last good policy, if any, is kept).
    Refused(String),
}

impl State {
    /// Seconds since the policy file's mtime (status.json `hints_age_s`), at `now_s` (wall clock). None: no `hints`
    /// in the rules, or no file. The stamp is taken at each poll's `refresh`, so this is the file as it is now. A
    /// file stamped in the future reads 0. The owner's health check alarms on it (the owner's writer died, so the
    /// policy in force grows stale; roadmap milestone 2).
    pub fn age_s(&self, now_s: u64) -> Option<u64> {
        let stamp = self.stamp?;
        self.cfg.as_ref()?;
        let m = u64::try_from(stamp.mtime_s()).unwrap_or(0);
        Some(now_s.saturating_sub(m))
    }

    /// Look at the file again when the rules' `hints` changed or the file's stamp changed. Allocates only then.
    pub fn refresh(&mut self, cfg: Option<&rules::HintsRef>) -> Reload {
        if self.cfg.as_ref() != cfg {
            *self = State {
                cfg: cfg.cloned(),
                ..State::default()
            };
        }
        let Some(c) = cfg else {
            if self.read_once {
                return Reload::Same;
            }
            self.read_once = true;
            self.text = "off".into();
            return Reload::Off("no hints in the rules".into());
        };
        let path = Path::new(&c.path);
        // The stamp from before the read: a change during the read is seen at the next poll.
        let stamp = strict::stamp_of(path);
        if self.read_once && stamp == self.stamp {
            return Reload::Same;
        }
        self.read_once = true;
        self.stamp = stamp;
        match load(path, c.uid) {
            Ok(p) => {
                let sum = p.summary();
                self.text = format!("ok: {sum}");
                self.policy = Some(p);
                Reload::Loaded(sum)
            }
            Err(Refused::Absent) => {
                self.policy = None;
                self.text = "absent".into();
                Reload::Off(format!("{}: no policy file", c.path))
            }
            Err(e) => {
                let kept = if self.policy.is_some() {
                    "the last good policy is kept"
                } else {
                    "no policy"
                };
                let text = format!("refused: {}; {kept}", e.text_as("policy file"));
                if matches!(e, Refused::Io(_)) {
                    self.read_once = false;
                    if self.text == text {
                        return Reload::Same;
                    }
                }
                self.text = text;
                Reload::Refused(format!(
                    "policy {}: {}; {kept}",
                    c.path,
                    e.text_as("policy file")
                ))
            }
        }
    }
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

    pub const GOOD: &str = r#"{"v":1,
      "tiers":[{"name":"sim","rank":2,"level":"act","match":{"exe_prefix":"/opt/sim/"},"unit":"group","spin":false},
               {"name":"emu","rank":1,"level":"act","match":{"basename":"qemu-system-aarch64"},"unit":"process"},
               {"name":"idle-session","rank":9,"level":"critical","unit":"group"}],
      "pids":[{"pid":4567,"start_s":1797000000,"tier":"idle-session","rank":1,"name":"session:abc"},
              {"pid":4568,"start_s":1797000100,"tier":"emu","unit":"group","name":"x"}],
      "protect":[{"basename":"tmux"},{"exe":"/opt/keep/bin/k"},{"pid":99,"start_s":1797000000,"name":"phone-path"}]}"#;

    #[test]
    fn the_schema_parses_and_matches() {
        let p = parse(GOOD, 501).unwrap();
        assert_eq!((p.tiers.len(), p.pids.len(), p.protect.len()), (3, 2, 3));
        assert_eq!(p.tiers[0].unit, Unit::Group);
        assert_eq!(
            (p.tiers[0].cpu, p.tiers[1].cpu),
            (CpuClass::Exempt, CpuClass::Kill),
            "the old spin:false is exempt; absent is kill"
        );
        assert!(p.cpu_ok.is_empty() && p.io_ok.is_empty());
        // The new keys: a tier's cpu class, and the cpu_ok and io_ok matcher lists.
        let q = parse(
            &GOOD
                .replace("\"spin\":false", "\"cpu\":\"demote-only\"")
                .replace(
                    "\"protect\":[",
                    "\"cpu_ok\":[{\"basename\":\"clang\"}],\"io_ok\":[{\"exe_prefix\":\"/opt/backup/\"}],\"protect\":[",
                ),
            501,
        )
        .unwrap();
        assert_eq!(q.tiers[0].cpu, CpuClass::DemoteOnly);
        let agent = parse(&GOOD.replace("\"spin\":false", "\"boundary\":true"), 501).unwrap();
        assert!(
            agent.tiers[0].boundary && !p.tiers[0].boundary,
            "boundary: given, or false"
        );
        assert!(
            q.cpu_ok_hits(1, 0, b"/usr/local/bin/clang") && q.io_ok_hits(1, 0, b"/opt/backup/x")
        );
        // By pid line, like protect: the start within 2 s; a wrong start or another pid does not match.
        let r = parse(
            &GOOD.replace(
                "\"protect\":[",
                "\"cpu_ok\":[{\"pid\":700,\"start_s\":1797000000,\"name\":\"py-train\"}],\
                 \"io_ok\":[{\"pid\":701,\"start_s\":1797000000}],\"protect\":[",
            ),
            501,
        )
        .unwrap();
        assert!(r.cpu_ok_hits(700, 1_797_000_001_000_000, b"/usr/bin/python3"));
        assert!(
            !r.cpu_ok_hits(700, 1_797_000_010_000_000, b"/usr/bin/python3"),
            "wrong start"
        );
        assert!(
            !r.cpu_ok_hits(702, 1_797_000_000_000_000, b"/usr/bin/python3"),
            "another pid"
        );
        assert!(
            r.io_ok_hits(701, 1_797_000_000_000_000, b"/x")
                && !r.cpu_ok_hits(701, 1_797_000_000_000_000, b"/x")
        );
        assert!(q.summary().ends_with(", 1 cpu_ok, 1 io_ok"));
        assert_eq!(
            p.summary(),
            "3 tiers, 2 pid lines, 3 protect",
            "unchanged without them"
        );
        assert_eq!(p.tiers[2].m, None);
        assert_eq!(p.pids[0].tier, 2);
        assert_eq!(
            p.pids[0].unit,
            Unit::Group,
            "a pid line takes its tier's unit"
        );
        assert_eq!(p.pids[1].unit, Unit::Group, "or its own");
        assert_eq!(p.tier_of(b"/opt/sim/bin/x"), Some(0));
        assert_eq!(p.tier_of(b"/usr/local/bin/qemu-system-aarch64"), Some(1));
        assert_eq!(p.tier_of(b"/opt/simulator"), None, "a prefix is a prefix");
        // pid lines: the start within 2 s; a wrong start or another pid does not match.
        assert_eq!(p.pid_line(4567, 1_797_000_001_500_000), Some(0));
        assert_eq!(p.pid_line(4567, 1_796_999_998_000_000), Some(0));
        assert_eq!(p.pid_line(4567, 1_797_000_010_000_000), None, "wrong start");
        assert_eq!(p.pid_line(4569, 1_797_000_000_000_000), None);
        assert!(p.protects(1, 0, b"/opt/homebrew/bin/tmux"));
        assert!(p.protects(1, 0, b"/opt/keep/bin/k"));
        assert!(p.protects(99, 1_797_000_000_000_000, b"/x/node"));
        assert!(
            !p.protects(99, 1_797_000_100_000_000, b"/x/node"),
            "wrong start"
        );
        assert!(!p.protects(98, 1_797_000_000_000_000, b"/x/node"));
    }

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        let invalid = |t: &str| matches!(parse(t, 501), Err(Refused::Invalid(_)));
        assert!(invalid("{"), "bad JSON");
        assert!(
            invalid(&GOOD.replace("\"v\":1", "\"v\":1,\"extra\":1")),
            "top"
        );
        assert!(
            invalid(&GOOD.replace("\"spin\":false", "\"spinn\":false")),
            "tier"
        );
        assert!(
            invalid(&GOOD.replace("\"rank\":1,\"name\"", "\"rnk\":1,\"name\"")),
            "pid line"
        );
        assert!(
            invalid(&GOOD.replace("{\"basename\":\"tmux\"}", "{\"regex\":\"t.*\"}")),
            "matcher"
        );
        assert!(invalid(&GOOD.replace(
            "{\"basename\":\"tmux\"}",
            "{\"basename\":\"tmux\",\"exe\":\"/x\"}"
        )));
        assert!(invalid(
            &GOOD.replace("\"name\":\"phone-path\"", "\"name\":\"p\",\"why\":1")
        ));
        assert!(
            invalid(&GOOD.replace("{\"basename\":\"tmux\"}", "{\"argv_contains\":\"tmux\"}")),
            "argv"
        );
        assert!(invalid(
            &GOOD.replace("\"level\":\"act\"", "\"level\":\"warn\"")
        ));
        assert!(invalid(
            &GOOD.replace("\"unit\":\"process\"", "\"unit\":\"tree\"")
        ));
        assert!(
            invalid(&GOOD.replace("\"tier\":\"emu\"", "\"tier\":\"nope\"")),
            "unknown tier"
        );
        assert!(
            invalid(&GOOD.replace(
                "\"level\":\"act\"",
                "\"level\":\"act\",\"level\":\"critical\""
            )),
            "a key twice"
        );
        assert!(
            invalid(&GOOD.replace("\"name\":\"emu\"", "\"name\":\"sim\"")),
            "duplicate tier"
        );
        assert!(invalid(&GOOD.replace("\"pid\":4567", "\"pid\":1")), "pid 1");
        assert!(invalid(&GOOD.replace("\"pid\":4567", "\"pid\":-3")));
        assert!(invalid(
            &GOOD.replace("\"start_s\":1797000100", "\"start_s\":0")
        ));
        assert!(
            invalid(&GOOD.replace(",\"start_s\":1797000100", "")),
            "a pid line needs a start"
        );
        assert!(
            invalid(&GOOD.replace("\"session:abc\"", "\"a b\"")),
            "a space in a name"
        );
        assert!(
            invalid(&GOOD.replace("\"/opt/sim/\"", "\"opt/sim/\"")),
            "relative prefix"
        );
        assert!(
            invalid(&GOOD.replace("\"tmux\"", "\"/x/tmux\"")),
            "a slash in a basename"
        );
        assert!(invalid(&GOOD.replace("\"v\":1", "\"v\":2")));
        assert!(
            invalid(&GOOD.replace("\"spin\":false", "\"spin\":false,\"cpu\":\"exempt\"")),
            "spin and cpu together"
        );
        assert!(invalid(
            &GOOD.replace("\"spin\":false", "\"cpu\":\"never\"")
        ));
        assert!(
            invalid(&GOOD.replace("\"spin\":false", "\"boundary\":1")),
            "boundary is a bool"
        );
        assert!(
            invalid(&GOOD.replace(
                "\"protect\":[",
                "\"cpu_ok\":[{\"argv_contains\":\"cc\"}],\"protect\":["
            )),
            "cpu_ok matchers are matchers"
        );
        assert!(
            invalid(&GOOD.replace(
                "\"protect\":[",
                "\"cpu_ok\":[{\"pid\":700,\"name\":\"x\"}],\"protect\":["
            )),
            "a cpu_ok pid line needs a start"
        );
        let many = |n: usize| {
            let e = vec!["{\"pid\":700,\"start_s\":1}"; n].join(",");
            GOOD.replace("\"protect\":[", &format!("\"io_ok\":[{e}],\"protect\":["))
        };
        assert!(
            invalid(&many(MAX_OK + 1)) && parse(&many(MAX_OK), 501).is_ok(),
            "the cap counts pid lines"
        );
        // A class-only tier parses; a pid line may not name it.
        let none = GOOD.replace("\"level\":\"critical\"", "\"level\":\"none\"");
        assert!(
            invalid(&none),
            "pid line 0 names the none tier idle-session"
        );
        let none_ok = none.replace("\"tier\":\"idle-session\"", "\"tier\":\"emu\"");
        assert_eq!(parse(&none_ok, 501).unwrap().tiers[2].at, At::Never);
        // Negative control: the untouched text passes, so the edits did the refusing.
        assert!(parse(GOOD, 501).is_ok());
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lifeboat-hints-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_wrong_owner_a_symlink_and_a_big_file_are_refused() {
        let me = bold_sys::euid();
        let d = dir("unsafe");
        let f = d.join("policy.json");
        assert_eq!(load(&f, me), Err(Refused::Absent));
        std::fs::write(&f, GOOD).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&f, me).is_ok(), "control: the plain file loads");
        let unsafe_ = |p: &Path, owner: u32| matches!(load(p, owner), Err(Refused::Unsafe(_)));
        assert!(unsafe_(&f, me + 1), "wrong owner");
        std::os::unix::fs::symlink(&f, d.join("link")).unwrap();
        assert!(unsafe_(&d.join("link"), me), "symlink");
        std::fs::write(&f, vec![b' '; (rules::MAX_LEN + 1) as usize]).unwrap();
        assert!(unsafe_(&f, me), "over the cap");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_policy_age_is_the_files_mtime_age_and_none_without_a_file() {
        let d = dir("age");
        let f = d.join("policy.json");
        let cfg = rules::HintsRef {
            path: f.to_str().unwrap().into(),
            uid: bold_sys::euid(),
        };
        let mut st = State::default();
        let now = std::time::SystemTime::now();
        let now_s = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        st.refresh(Some(&cfg));
        assert_eq!(st.age_s(now_s), None, "no file");
        std::fs::write(&f, GOOD).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        let file = std::fs::File::options().write(true).open(&f).unwrap();
        file.set_modified(now - std::time::Duration::from_secs(3600))
            .unwrap();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Loaded(_)));
        assert!((3599..=3601).contains(&st.age_s(now_s).unwrap()));
        // Negative control: with no `hints` in the rules there is no age, though the file is there.
        st.refresh(None);
        assert_eq!(st.age_s(now_s), None);
    }

    #[test]
    fn a_refused_file_keeps_the_last_good_policy_and_reports_once() {
        let me = bold_sys::euid();
        let d = dir("state");
        let f = d.join("policy.json");
        let cfg = rules::HintsRef {
            path: f.to_str().unwrap().into(),
            uid: me,
        };
        let mut st = State::default();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Off(_)), "absent");
        assert_eq!(st.refresh(Some(&cfg)), Reload::Same, "absent once");
        std::fs::write(&f, GOOD).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Loaded(_)));
        assert_eq!(st.refresh(Some(&cfg)), Reload::Same);
        let good = st.policy.clone().unwrap();
        // An unknown key: refused once, the last good policy kept. A long one is cut: the text goes into the fixed
        // buffer of status.json, and past its end the file is no JSON.
        let long = format!("\"v\":1,\"{}\":1", "x".repeat(3000));
        std::fs::write(&f, GOOD.replace("\"v\":1", &long)).unwrap();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Refused(_)));
        assert!(st.text.len() < 200, "{}", st.text);
        assert_eq!(st.refresh(Some(&cfg)), Reload::Same, "one line per change");
        assert_eq!(st.policy.as_ref(), Some(&good));
        assert!(st.text.starts_with("refused: ") && st.text.ends_with("kept"));
        // World writable: refused, still kept. A chmod back (no rewrite) is seen: the stamp holds the mode.
        std::fs::write(&f, GOOD.replace("\"rank\":2", "\"rank\":3")).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Refused(_)));
        assert_eq!(st.policy.as_ref(), Some(&good));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            matches!(st.refresh(Some(&cfg)), Reload::Loaded(_)),
            "chmod alone"
        );
        assert_eq!(st.policy.as_ref().unwrap().tiers[0].rank, 3);
        // Removed: no policy. A changed uid in the rules starts over.
        std::fs::remove_file(&f).unwrap();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Off(_)));
        assert!(st.policy.is_none());
        std::fs::write(&f, GOOD).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        let other = rules::HintsRef {
            uid: me + 1,
            ..cfg.clone()
        };
        assert!(
            matches!(st.refresh(Some(&other)), Reload::Refused(_)),
            "wrong owner"
        );
        assert!(st.policy.is_none(), "nothing good for that uid");
        assert!(matches!(st.refresh(None), Reload::Off(_)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_policy_file_removed_after_a_read_error_is_no_policy() {
        let d = std::env::temp_dir().join(format!("bold-lb-hints-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("hints.json");
        let mode = |m| std::fs::set_permissions(&f, std::fs::Permissions::from_mode(m)).unwrap();
        std::fs::write(&f, GOOD).unwrap();
        mode(0o644);
        let cfg = rules::HintsRef {
            path: f.to_str().unwrap().into(),
            uid: bold_sys::euid(),
        };
        let mut st = State::default();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Loaded(_)));
        // It cannot be opened: the last good policy is kept, said once, and tried again at each poll.
        mode(0o000);
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Refused(_)));
        assert_eq!(st.refresh(Some(&cfg)), Reload::Same);
        assert!(st.policy.is_some());
        std::fs::remove_file(&f).unwrap();
        assert!(matches!(st.refresh(Some(&cfg)), Reload::Off(_)));
        assert!(st.policy.is_none());
        assert_eq!(st.text, "absent");
        assert_eq!(st.refresh(Some(&cfg)), Reload::Same, "absent once");
        let _ = std::fs::remove_dir_all(&d);
    }
}
