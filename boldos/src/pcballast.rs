//! The pcontrol ballast (docs/history/resource-guard-full.md, "The pcontrol ballast"). A memory ballast for the kernel, not for
//! us: one idle process that holds N MB of incompressible bytes and carries the `taskpolicy -P kill` mark. At swap
//! exhaustion XNU's `no_paging_space_action` (xnu-12377 `bsd/kern/kern_proc.c`) kills the largest unmarked process
//! only when it holds more than 50 % of the compressed pages; otherwise it acts on the marked process with the most
//! compressed pages. On the test Mac about 20 unmarked root holders of about 1 GB each filled swap, none qualified, and the
//! box reached a free-page deadlock and a watchdog panic. With the ballast there is always a marked victim, and the
//! kernel kills it by itself, even when every userspace thread (the lifeboat's too) waits for a page.
//!
//! It buys time (its size over the growth rate of swap); it is not the fix. A larger marked process (a marked row, a
//! GUI app that LaunchServices marked) has more compressed pages and goes first.
//!
//! The supervisor starts it as a direct child: `/usr/sbin/taskpolicy -P kill <bin>/bold-safety-ballast safety-ballast <mb>`, the argv of
//! `guard::wrap_argv`, no shell between (a second exec drops the mark). It is not a registry row, so the footprint
//! cap, the shed and the write budget never see it. The lifeboat skips it by name and path (`bold`, `bold-sup`,
//! `/Library/BoldOS/`). When it dies by SIGKILL the supervisor emits `guard.pc_ballast` and starts it again only when
//! free disk is above `ROOM_MB` and memory pressure has read normal for `CALM_MS`: no restart loop under pressure.

use crate::json::Value::{self, Bool, Null};
use crate::json::{n, obj, s};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The hidden subcommand of the `bold` binary that is the ballast itself (no new binary).
pub const VERB: &str = "safety-ballast";
/// Its name up to 0.1.91. A 0.1.91 supervisor that still runs after `current` has moved starts its ballast from the new
/// release's `bold-sup` with this verb. Delete it when no 0.1.91 is updated any more.
const OLD_VERB: &str = "pc-ballast";

/// Is this first argument the ballast's?
pub fn is_fill(arg: &str) -> bool {
    arg == VERB || arg == OLD_VERB
}

/// The program the ballast runs as (the owner, 2026-12-21), so Activity Monitor names it and not a second `bold-sup`. It
/// is a copy of `bold-sup` beside it in the release (`scripts/release/build-pkg`): macOS names a process by the file a
/// link points to, so a link would still read `bold-sup`. The event id (`guard.pc_ballast`), `status.guard.pcBallast`,
/// `BOLD_PC_BALLAST_MB` and the pid file keep the old name: other releases read them.
pub const PROGRAM: &str = "bold-safety-ballast";
pub const DEFAULT_MB: u64 = 1536;
/// On the owner's own Mac (the `personal` preset; the owner, 2026-12-21). It is still a
/// marked victim for the kernel, but it frees 100 MB and so buys far less time than the server's size.
pub const PERSONAL_MB: u64 = 100;
/// At most this share of RAM (1/10): on an 8 GB box the ballast is 819 MB.
pub const RAM_DIV: u64 = 10;
/// The largest size the fill accepts (a typo guard).
pub const MAX_MB: u64 = 65_536;
/// The ballast starts (and comes back after a kill) only above this free disk: the lifeboat's swap reserve band.
pub const ROOM_MB: u64 = 4096;
/// ... and only after memory pressure has read normal for this long (the shed's restore calm).
pub const CALM_MS: f64 = 120_000.0;
/// After an exit that was not a SIGKILL (a failed fill), wait this long before the next try.
pub const RETRY_MS: f64 = 60_000.0;
/// The fill checks its parent this often; a ballast whose supervisor is gone exits.
const ORPHAN_CHECK_S: u64 = 30;

/// The program to run: `bold-safety-ballast` beside the supervisor's own binary, or that binary itself where there is none
/// (a developer's build, the tests, a release made before the rename).
pub fn program(own: PathBuf) -> PathBuf {
    let named = own.with_file_name(PROGRAM);
    if named.is_file() {
        named
    } else {
        own
    }
}

/// The size the install's preset asks for: `PERSONAL_MB` when `<state>/preset` says `personal`, else none (the default).
/// `<state>` is two levels above the registry document helperd hands over (`<state>/registry/registry.json`). It is read
/// when the daemon starts: a preset changed later holds from the next start.
pub fn preset_mb(registry_json: Option<&Path>) -> Option<u64> {
    let preset = std::fs::read_to_string(registry_json?.parent()?.parent()?.join("preset")).ok()?;
    (preset.trim() == bold_proto::verb::PERSONAL).then_some(PERSONAL_MB)
}

/// The size in MB. 0: off. `configured` is `BOLD_PC_BALLAST_MB`; `swap_enabled` is `vm.swap_enabled` (unreadable:
/// assumed on, the macOS default). Default: min(`DEFAULT_MB`, RAM / `RAM_DIV`).
pub fn size_mb(configured: Option<u64>, memsize: Option<u64>, swap_enabled: Option<i64>) -> u64 {
    if swap_enabled == Some(0) {
        return 0;
    }
    match configured {
        Some(mb) => mb.min(MAX_MB),
        None => memsize.map_or(DEFAULT_MB, |m| (m >> 20) / RAM_DIV).min(DEFAULT_MB),
    }
}

/// May the ballast start now? Free disk above `ROOM_MB` (unknown: no), the guard's level normal, and normal since
/// `calm_since` for `CALM_MS` (times `scale`, the guard's test scale). The same rule for the first start and after
/// a kernel kill, so a box under pressure never sees a ballast refilled into it.
pub fn should_start(free_mb: Option<u64>, level: i32, calm_since: Option<f64>, now: f64, scale: f64) -> bool {
    free_mb.is_some_and(|f| f > ROOM_MB) && level < crate::guard::PRESSURE_WARN && calm_since.is_some_and(|c| now - c >= CALM_MS * scale)
}

/// Did the ballast die the way the kernel's low-swap action kills it? Any SIGKILL counts: a SIGKILL from someone
/// else (the lifeboat, an operator) cannot be told apart, and it is held the same way.
pub fn killed(signal: Option<i32>) -> bool {
    signal == Some(crate::sys::SIGKILL)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Size 0, no swap, or a macOS that has no kill mark (the ballast would only hold memory).
    Off,
    /// Not started yet: no room on the disk, or pressure not normal long enough.
    Waiting,
    Running,
    /// Killed by SIGKILL; held until `should_start`.
    Spent,
    /// It exited another way (a failed fill or spawn); tried again after `RETRY_MS`.
    Down,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Off => "off",
            Phase::Waiting => "waiting",
            Phase::Running => "running",
            Phase::Spent => "spent",
            Phase::Down => "down",
        }
    }
}

/// What a tick did, for the supervisor's event and log.
#[derive(Debug, PartialEq)]
pub enum Note {
    Started { pid: i32, after: Phase },
    Killed { pid: i32 },
    Exited { pid: i32, why: String },
    SpawnFailed(String),
}

pub struct PcBallast {
    mb: u64,
    /// The `bold` binary the fill runs from (this process's own).
    exe: PathBuf,
    /// The fill's cwd: the supervisor's directory, so the integration test finds it among its processes.
    cwd: PathBuf,
    pidfile: PathBuf,
    child: Option<Child>,
    phase: Phase,
    /// When it entered `Spent` or `Down` (wall ms).
    since: f64,
    last_exit: Option<String>,
    starts: u64,
    kills: u64,
}

impl PcBallast {
    /// Also ends a ballast an earlier supervisor left behind (its pid file, matched by pid and start time).
    pub fn new(sup: &Path, mb: u64, exe: PathBuf) -> PcBallast {
        let pidfile = sup.join("pc-ballast.pid");
        if let Some((pid, start)) = std::fs::read_to_string(&pidfile).ok().as_deref().and_then(parse_pidfile) {
            if crate::sys::start_time_us(pid) == Some(start) {
                let _ = crate::sys::send_signal(pid, crate::sys::SIGKILL);
                crate::quiet::log(&format!("safety-ballast: ended the ballast of an earlier supervisor (pid {pid})"));
            }
        }
        let _ = std::fs::remove_file(&pidfile);
        let phase = if mb == 0 || !crate::guard::kill_mark_known() { Phase::Off } else { Phase::Waiting };
        PcBallast { mb, exe, cwd: sup.to_path_buf(), pidfile, child: None, phase, since: 0.0, last_exit: None, starts: 0, kills: 0 }
    }

    pub fn mb(&self) -> u64 {
        self.mb
    }

    pub fn pid(&self) -> Option<i32> {
        self.child.as_ref().and_then(|c| i32::try_from(c.id()).ok())
    }

    /// The argv: taskpolicy is the last exec before the fill, so the mark is on the process that holds the memory.
    pub fn argv(exe: &str, mb: u64, taskpolicy_exists: bool) -> (String, Vec<String>) {
        let own = [exe.to_string(), VERB.to_string(), mb.to_string()];
        crate::guard::wrap_argv(exe, &own, None, true, taskpolicy_exists)
    }

    /// One guard tick. `free_mb` is the data volume's free space; `level` and `calm_since` the guard's.
    pub fn tick(&mut self, now: f64, free_mb: Option<u64>, level: i32, calm_since: Option<f64>, scale: f64) -> Option<Note> {
        if self.phase == Phase::Off {
            return None;
        }
        if let Some(c) = self.child.as_mut() {
            let pid = i32::try_from(c.id()).unwrap_or(0);
            match c.try_wait() {
                Ok(None) => return None,
                Ok(Some(st)) => {
                    self.child = None;
                    let _ = std::fs::remove_file(&self.pidfile);
                    self.since = now;
                    if killed(st.signal()) {
                        self.phase = Phase::Spent;
                        self.kills += 1;
                        self.last_exit = Some("SIGKILL".into());
                        return Some(Note::Killed { pid });
                    }
                    let why = st.signal().map_or_else(|| format!("exit {}", st.code().unwrap_or(-1)), |g| format!("signal {g}"));
                    self.phase = Phase::Down;
                    self.last_exit = Some(why.clone());
                    return Some(Note::Exited { pid, why });
                }
                Err(e) => {
                    crate::quiet::log(&format!("safety-ballast: wait for pid {pid}: {e}"));
                    return None;
                }
            }
        }
        let retry_ok = self.phase != Phase::Down || now - self.since >= RETRY_MS * scale;
        if !retry_ok || !should_start(free_mb, level, calm_since, now, scale) {
            return None;
        }
        let after = self.phase;
        let (path, words) = Self::argv(&self.exe.to_string_lossy(), self.mb, Path::new(crate::guard::TASKPOLICY).is_file());
        let mut c = Command::new(&path);
        c.args(words.iter().skip(1))
            .env_clear()
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match bold_proto::exec::spawn_alone(&mut c) {
            Ok(c) => {
                let pid = i32::try_from(c.id()).unwrap_or(0);
                if let Some(start) = crate::sys::start_time_us(pid) {
                    let _ = std::fs::write(&self.pidfile, format!("{pid} {start}\n"));
                }
                self.child = Some(c);
                self.phase = Phase::Running;
                self.starts += 1;
                Some(Note::Started { pid, after })
            }
            Err(e) => {
                self.phase = Phase::Down;
                self.since = now;
                self.last_exit = Some(format!("spawn: {e}"));
                Some(Note::SpawnFailed(e.to_string()))
            }
        }
    }

    /// The supervisor is leaving: end the ballast (the next supervisor starts its own).
    pub fn stop(&self) {
        if let Some(pid) = self.pid() {
            let _ = crate::sys::send_signal(pid, crate::sys::SIGKILL);
        }
        let _ = std::fs::remove_file(&self.pidfile);
    }

    /// Does the running ballast carry the kill mark? None when it is not running or the flags cannot be read.
    pub fn marked(&self) -> Option<bool> {
        self.pid().and_then(crate::sys::pbi_flags).map(crate::guard::is_marked_kill)
    }

    /// `status.guard.pcBallast`.
    pub fn view(&self) -> Value {
        let pid = self.pid();
        obj(vec![
            ("phase", s(self.phase.name())),
            ("mb", n(self.mb as f64)),
            ("pid", pid.map_or(Null, n)),
            ("marked", self.marked().map_or(Null, Bool)),
            ("footprintMb", pid.and_then(crate::sys::usage).map_or(Null, |u| n((u.footprint >> 20) as f64))),
            ("since", if matches!(self.phase, Phase::Spent | Phase::Down) { n(self.since) } else { Null }),
            ("lastExit", self.last_exit.as_deref().map_or(Null, s)),
            ("starts", n(self.starts as f64)),
            ("kills", n(self.kills as f64)),
            ("roomMb", n(ROOM_MB as f64)),
        ])
    }
}

fn parse_pidfile(t: &str) -> Option<(i32, u64)> {
    let mut it = t.split_whitespace();
    let pid: i32 = it.next()?.parse().ok()?;
    let start: u64 = it.next()?.parse().ok()?;
    (pid > 1).then_some((pid, start))
}

/// `bold-safety-ballast safety-ballast <mb>`: the ballast itself. Fills `mb` MB with bytes from /dev/urandom (incompressible: the
/// compressor gains nothing from them, so when the kernel kills it the swap and compressor space really comes
/// back), each page written once, then sleeps with no further allocation. It exits when its parent is gone (the
/// supervisor died; launchd is the parent now). Prints nothing.
pub fn cmd_fill(arg: Option<&str>) -> i32 {
    use std::io::Read;
    let Some(mb) = arg.and_then(|a| a.parse::<u64>().ok()).filter(|m| (1..=MAX_MB).contains(m)) else { return 64 };
    let Ok(bytes) = usize::try_from(mb << 20) else { return 64 };
    let mut held: Vec<u8> = Vec::new();
    if held.try_reserve_exact(bytes).is_err() {
        return 71;
    }
    let Ok(f) = std::fs::File::open("/dev/urandom") else { return 72 };
    match f.take(bytes as u64).read_to_end(&mut held) {
        Ok(got) if got == bytes => {}
        _ => return 74,
    }
    std::hint::black_box(&held);
    let parent = std::os::unix::process::parent_id();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(ORPHAN_CHECK_S));
        let now = std::os::unix::process::parent_id();
        if now == 1 || now != parent {
            std::hint::black_box(&held);
            return 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn the_size_is_capped_by_ram_and_off_without_swap() {
        assert_eq!(size_mb(None, Some(16 * GB), Some(1)), 1536, "16 GB: the default (10 % would be 1638)");
        assert_eq!(size_mb(None, Some(8 * GB), Some(1)), 819, "8 GB: 10 % of RAM");
        assert_eq!(size_mb(None, None, None), DEFAULT_MB, "nothing readable: the default");
        assert_eq!(size_mb(Some(8), Some(16 * GB), Some(1)), 8, "configured wins");
        assert_eq!(size_mb(Some(0), Some(16 * GB), Some(1)), 0, "0 disables");
        assert_eq!(size_mb(None, Some(16 * GB), Some(0)), 0, "no swap: off");
        assert_eq!(size_mb(Some(8), Some(16 * GB), Some(0)), 0, "no swap: off even when configured");
        assert_eq!(size_mb(Some(1 << 30), None, None), MAX_MB);
    }

    #[test]
    fn personal_holds_100_mb_others_the_default_and_the_program_has_its_own_name() {
        let d = std::env::temp_dir().join(format!("pcb-preset-{}", std::process::id()));
        std::fs::create_dir_all(d.join("registry")).unwrap();
        let reg = d.join("registry/registry.json");
        let size = || size_mb(preset_mb(Some(&reg)), Some(64 * GB), Some(1));
        assert_eq!(size(), DEFAULT_MB, "no preset file");
        std::fs::write(d.join("preset"), "personal\n").unwrap();
        assert_eq!(size(), 100);
        std::fs::write(d.join("preset"), "server\n").unwrap();
        assert_eq!(size(), DEFAULT_MB);
        let own = d.join("bold-sup");
        assert_eq!(program(own.clone()), own, "no copy beside it: the supervisor's own binary");
        std::fs::write(d.join(PROGRAM), "").unwrap();
        assert_eq!(program(own), d.join("bold-safety-ballast"));
        assert_eq!(preset_mb(None), None, "a developer's own tree has no registry document");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn it_starts_only_with_room_and_two_calm_minutes() {
        let now = 1_000_000.0;
        let calm = Some(now - CALM_MS);
        assert!(should_start(Some(5000), 1, calm, now, 1.0), "room, normal, calm long enough");
        // Negative controls: each condition alone keeps it down.
        assert!(!should_start(Some(4096), 1, calm, now, 1.0), "at 4096 MB: not above the band");
        assert!(!should_start(Some(2000), 1, calm, now, 1.0), "low disk");
        assert!(!should_start(None, 1, calm, now, 1.0), "free space unknown");
        assert!(!should_start(Some(5000), 2, calm, now, 1.0), "pressure warn");
        assert!(!should_start(Some(5000), 4, calm, now, 1.0), "pressure critical");
        assert!(!should_start(Some(5000), 1, Some(now - CALM_MS + 1.0), now, 1.0), "calm 1 ms short");
        assert!(!should_start(Some(5000), 1, None, now, 1.0), "never calm");
        assert!(should_start(Some(5000), 1, Some(now - CALM_MS * 0.05), now, 0.05), "the test scale shortens the calm");
    }

    #[test]
    fn only_a_sigkill_is_spent() {
        assert!(killed(Some(9)));
        assert!(!killed(Some(15)) && !killed(Some(6)) && !killed(None));
    }

    #[test]
    fn the_mark_is_set_by_taskpolicy_exec_ing_the_fill_directly() {
        let (p, v) = PcBallast::argv("/x/bold", 8, true);
        assert_eq!(p, crate::guard::TASKPOLICY);
        assert_eq!(v, ["/usr/sbin/taskpolicy", "-P", "kill", "/x/bold", "safety-ballast", "8"]);
        // No taskpolicy: the fill runs unmarked (and verify says so), never through a shell.
        assert_eq!(PcBallast::argv("/x/bold", 8, false), ("/x/bold".to_string(), vec!["/x/bold".to_string(), "safety-ballast".into(), "8".into()]));
    }

    #[test]
    fn a_supervisor_from_before_the_rename_still_gets_its_ballast() {
        assert!(is_fill("safety-ballast") && is_fill("pc-ballast"));
        assert!(!is_fill("ballast") && !is_fill("--state"));
    }

    #[test]
    fn the_fill_refuses_a_bad_size() {
        assert_eq!(cmd_fill(None), 64);
        assert_eq!(cmd_fill(Some("0")), 64);
        assert_eq!(cmd_fill(Some("x")), 64);
        assert_eq!(cmd_fill(Some("65537")), 64);
    }

    #[test]
    fn a_pidfile_needs_a_pid_and_a_start() {
        assert_eq!(parse_pidfile("123 456\n"), Some((123, 456)));
        assert_eq!(parse_pidfile("1 456"), None, "never pid 1");
        assert_eq!(parse_pidfile("123"), None);
    }
}
