//! An app's LaunchAgent in the owner's session (SPIKE-9, `docs/history/architecture-v0.1.md` section 16): its plist, and
//! the `launchctl` calls.
//!
//! **The session agent's guard.** A LaunchAgent in `/Library/LaunchAgents` loads in every user's Aqua
//! session. Its program is `/bin/sh -c '[ "$(/usr/bin/id -u)" = "<owner uid>" ] || exit 0; exec <run>'`, and
//! `KeepAlive` is `{SuccessfulExit: false}`: in any other user's session it exits 0 at once and launchd does
//! not start it again; in the owner's session it execs the server, which launchd restarts only after a
//! failure. The owner uid is fixed at install from `--owner-uid` (`install.json`). It needs no extra binary.
//!
//! **The owner's session** is the launchd domain `gui/<owner uid>` (`AgentRun::NoSession` when there is none). It is
//! there from the owner's login to their logout, also while another user or the login window has the console (fast user
//! switching). Before 2026-12-24 the owner of `/dev/console` decided a start but not a stop, so an upgrade meanwhile
//! left the agent down: the switch back is not a login, and launchd loads nothing then.

use crate::deadman::sh_quote;
use crate::Config;
use bold_proto::catalog::SessionAgent;
use bold_proto::launchagent::{no_session, NO_SUCH_SERVICE};
use bold_proto::package;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The LaunchAgent label of an app's session agent: `co.boldos.app.<id>`.
pub const AGENT_PREFIX: &str = bold_proto::paths::APP_AGENT_PREFIX;

pub fn agent_label(id: &str) -> String {
    format!("{AGENT_PREFIX}{id}")
}

pub(crate) fn plist_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.launch_agents.join(format!("{}.plist", agent_label(id)))
}

/// The agent plist: `/bin/sh -c` with the uid guard (see the module comment), Aqua only, restarted only after
/// a failure.
///
/// The script exits 0 (so `SuccessfulExit` keeps the job down) when the uid is not the owner's, or when the
/// root-owned `stopped` marker exists: that is how `app.stop` survives the next login.
pub fn render_agent_plist(
    label: &str,
    owner_uid: u32,
    stopped_marker: &Path,
    sa: &SessionAgent,
) -> String {
    render_plist(label, owner_uid, stopped_marker, &sa.run, &sa.env, "")
}

/// The plist of an app's LaunchAgent (the catalogue's session agent and a package's session row):
/// the uid guard, the stopped marker, `exec` of `run`, and `extra` (already XML: `WorkingDirectory`, `ExitTimeOut`)
/// before the fixed keys.
pub(crate) fn render_plist(
    label: &str,
    owner_uid: u32,
    stopped_marker: &Path,
    run: &[String],
    env: &[(String, String)],
    extra: &str,
) -> String {
    let argv: Vec<String> = run.iter().map(|a| sh_quote(a)).collect();
    let script = format!(
        "[ \"$(/usr/bin/id -u)\" = \"{owner_uid}\" ] || exit 0; [ ! -e {} ] || exit 0; exec {}",
        sh_quote(&stopped_marker.to_string_lossy()),
        argv.join(" ")
    );
    let argv = ["/bin/sh".to_string(), "-c".to_string(), script];
    bold_proto::launchagent::render(label, &argv, env, extra, false)
}

/// Write the plist in `launch_agents` (`plists::write_atomic`, with the lint).
pub(crate) fn write_agent(cfg: &Config, id: &str, text: &str) -> Result<PathBuf, String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&cfg.launch_agents)
        .map_err(|e| format!("cannot create {}: {e}", cfg.launch_agents.display()))?;
    let path = plist_path(cfg, id);
    crate::plists::write_atomic(cfg, &path, text, true)?;
    Ok(path)
}

/// `launchctl <verb> gui/<owner>...` for the session agent, only while the owner is logged in (`AgentRun::NoSession`)
/// and a launchctl is configured (tests leave it empty, so nothing runs). Returns what happened, for the envelope.
pub(crate) fn agent_launchctl(cfg: &Config, id: &str, verb: &str) -> String {
    let run = agent_running(cfg, id);
    let (Some(uid), Some(run)) = (cfg.owner_uid, run) else {
        return "not_loaded (no owner uid, or no launchctl configured)".to_string();
    };
    if run == AgentRun::NoSession {
        return "needs_login".to_string();
    }
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{}", agent_label(id));
    let plist = plist_path(cfg, id).to_string_lossy().into_owned();
    let args: Vec<&str> = match verb {
        "bootstrap" => vec!["bootstrap", &domain, &plist],
        "kickstart" => vec!["kickstart", &target],
        _ => vec!["bootout", &target],
    };
    let o = crate::deadman::launchctl(cfg, &args);
    if o.success() {
        format!("{verb}: ok")
    } else {
        format!("{verb}: {}", o.why())
    }
}

/// What `launchctl print gui/<owner>/<label>` says about the session agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentRun {
    /// Exit 0 and `state = running`.
    Running,
    /// Exit 0 with another state: still exiting, or its guard exited 0 at a login with the stopped marker.
    Loaded,
    /// Exit 113: the owner is logged in, and launchd has no such service.
    Absent,
    /// `launchagent::no_session`: the owner is not logged in at the screen, and nothing runs there.
    NoSession,
    /// Any other failure (a timeout, another exit code): whether it runs is not known (review round 3, Astra #25 and
    /// round-2 #22, 2026-12-14). Before, every failure read as "not running".
    Unknown(String),
}

impl AgentRun {
    /// Is the service out of the owner's domain (a job that is still exiting is not)?
    fn gone(&self) -> bool {
        matches!(self, AgentRun::Absent | AgentRun::NoSession)
    }
}

/// Does the session agent run in the owner's gui domain? None when it cannot be asked (no owner uid, no launchctl
/// configured).
pub(crate) fn agent_running(cfg: &Config, id: &str) -> Option<AgentRun> {
    let uid = cfg.owner_uid?;
    if cfg.launchctl.as_os_str().is_empty() {
        return None;
    }
    let target = format!("gui/{uid}/{}", agent_label(id));
    let o = crate::deadman::launchctl(cfg, &["print", &target]);
    Some(match o.code.filter(|_| !o.timed_out) {
        _ if o.whole() => {
            if o.stdout.lines().any(|l| l.trim() == "state = running") {
                AgentRun::Running
            } else {
                AgentRun::Loaded
            }
        }
        Some(NO_SUCH_SERVICE) => AgentRun::Absent,
        Some(c) if no_session(c) => AgentRun::NoSession,
        _ => AgentRun::Unknown(format!("launchctl print {target}: {}", o.why())),
    })
}

/// launchd's `ExitTimeOut` when the plist sets none, seconds.
const LAUNCHD_EXIT_TIMEOUT_S: u64 = 20;

/// How long after a bootout the service may take to leave the domain: the plist's `ExitTimeOut` (a session row's
/// `stopGraceS`, launchd's SIGTERM-to-SIGKILL time) and 30 s. Test mode: 10 s, so a
/// few shell calls fit in it on a very busy Mac.
fn bootout_limit(cfg: &Config, id: &str) -> Duration {
    if cfg.test_mode {
        return cfg.test_app_wait.unwrap_or(Duration::from_secs(10));
    }
    let grace = fs::read_to_string(plist_path(cfg, id))
        .ok()
        .and_then(|t| exit_timeout(&t))
        .unwrap_or(LAUNCHD_EXIT_TIMEOUT_S);
    Duration::from_secs(grace + 30)
}

/// The `ExitTimeOut` integer of an agent plist as `render_plist` writes it, at most `SESSION_GRACE_MAX`.
fn exit_timeout(plist: &str) -> Option<u64> {
    let (_, rest) = plist.split_once("<key>ExitTimeOut</key>")?;
    let (n, _) = rest
        .trim_start()
        .strip_prefix("<integer>")?
        .split_once("</integer>")?;
    let max = u64::try_from(package::SESSION_GRACE_MAX).unwrap_or(300);
    n.trim().parse::<u64>().ok().map(|g| g.min(max))
}

/// Boot the session agent out of the owner's gui domain (round-2 review #22, 2026-12-14).
/// Ok only when the service is gone from the domain (`AgentRun::gone`), whatever the bootout answered:
/// `launchctl bootout` gives up at 30 s while launchd still waits out the job's `ExitTimeOut`, and a job that is
/// still exiting is loaded but not running (m6, 2026-12-18: an upgrade took that for "out", its bootstrap of the new
/// plist failed against the old service, and nothing was loaded). So it polls until the service is gone, up to
/// `bootout_limit`; still loaded (or not known) at the limit is Err.
pub(crate) fn agent_bootout(cfg: &Config, id: &str) -> Result<String, String> {
    let Some(uid) = cfg.owner_uid else {
        return Ok("not_loaded (no owner uid)".to_string());
    };
    if cfg.launchctl.as_os_str().is_empty() {
        return Ok("not_loaded (no launchctl configured)".to_string());
    }
    let target = format!("gui/{uid}/{}", agent_label(id));
    let limit = bootout_limit(cfg, id);
    let t0 = std::time::Instant::now();
    let o = crate::deadman::launchctl(cfg, &["bootout", &target]);
    let how = if o.success() {
        "bootout: ok".to_string()
    } else {
        format!("bootout: {}", o.why())
    };
    let poll = Duration::from_millis(if cfg.test_mode { 50 } else { 500 });
    loop {
        let run = agent_running(cfg, id);
        if run.as_ref().is_some_and(AgentRun::gone) {
            return Ok(if o.success() {
                how
            } else {
                format!("{how}; gone")
            });
        }
        if t0.elapsed() >= limit {
            return Err(match run {
                Some(AgentRun::Unknown(why)) => format!(
                    "bootout {target}: {}; and {why}, so whether the session agent still runs is unknown",
                    o.why()
                ),
                _ => format!(
                    "{how}; the session agent {target} is still loaded after {} s (it still runs or is still exiting)",
                    limit.as_secs()
                ),
            });
        }
        std::thread::sleep(poll);
    }
}

/// `launchctl bootstrap` of the session agent, checked (m6, 2026-12-18: an ignored failure left nothing loaded).
/// A failure while launchd has the service is fine (it is loaded: the caller kickstarts it). A failure with the
/// service absent is tried again for up to 10 s (test mode 2 s), then is Err. `needs_login` (the owner is not logged
/// in: it starts at their login) and no launchctl configured are Ok, as `agent_launchctl` says them.
pub(crate) fn agent_load(cfg: &Config, id: &str) -> Result<String, String> {
    let limit = if cfg.test_mode {
        cfg.test_app_wait.unwrap_or(Duration::from_secs(2))
    } else {
        Duration::from_secs(10)
    };
    let pause = Duration::from_millis(if cfg.test_mode { 100 } else { 1000 });
    let t0 = std::time::Instant::now();
    loop {
        let how = agent_launchctl(cfg, id, "bootstrap");
        if how == "bootstrap: ok" || !how.starts_with("bootstrap: ") {
            return Ok(how);
        }
        let run = agent_running(cfg, id);
        if matches!(run, Some(AgentRun::Running | AgentRun::Loaded)) {
            return Ok(format!("{how}; already loaded"));
        }
        if t0.elapsed() >= limit {
            let why = match run {
                Some(AgentRun::Unknown(w)) => format!(" ({w})"),
                _ => String::new(),
            };
            return Err(format!(
                "{how}; {} is not loaded after {} s of tries{why}",
                agent_label(id),
                limit.as_secs()
            ));
        }
        std::thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bootout_limit_reads_exit_timeout_from_the_plist() {
        let p = "<dict>\n  <key>ExitTimeOut</key><integer>120</integer>\n</dict>";
        assert_eq!(exit_timeout(p), Some(120));
        assert_eq!(exit_timeout(&p.replace("120", "9999")), Some(300));
        // Negative controls: no key, not an integer.
        assert_eq!(exit_timeout("<dict></dict>"), None);
        assert_eq!(exit_timeout(&p.replace("120", "x")), None);
    }

    #[test]
    fn a_plist_that_fails_its_lint_leaves_the_old_one_and_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bh-agent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        let good = "<plist version=\"1.0\"><dict/></plist>";
        let path = write_agent(&cfg, "mes", good).unwrap();
        assert_eq!(path, plist_path(&cfg, "mes"));
        let e = write_agent(&cfg, "mes", "<plist").unwrap_err();
        assert!(e.contains("plutil -lint"), "{e}");
        assert_eq!(fs::read_to_string(&path).unwrap(), good);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        assert_eq!(fs::read_dir(&cfg.launch_agents).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_agent_plist_guards_the_uid_and_escapes() {
        let sa = SessionAgent {
            run: vec![
                "/Library/BoldOS/x/preowned".into(),
                "--port".into(),
                "it's".into(),
            ],
            port: 11500,
            env: vec![("A".into(), "<b>&".into())],
            health_http: Some("/v1/models".into()),
        };
        // The label prefix is a literal (a const); it must stay under the one namespace (D7).
        assert_eq!(AGENT_PREFIX, format!("{}.app.", crate::layout::NAMESPACE));
        assert_eq!(
            crate::survive::LABEL,
            format!("{}.survive-post", crate::layout::NAMESPACE)
        );
        let t = render_agent_plist(
            "co.boldos.app.preowned",
            501,
            Path::new("/Library/Application Support/BoldOS/apps/preowned.stopped"),
            &sa,
        );
        assert!(
            t.contains("[ &quot;$(/usr/bin/id -u)&quot; = &quot;501&quot; ] || exit 0; [ ! -e"),
            "{t}"
        );
        assert!(t.contains("'it'\\''s'"), "{t}");
        assert!(
            t.contains("[ ! -e &apos;/Library/Application Support/BoldOS/apps/preowned.stopped&apos; ] || exit 0; exec")
                || t.contains("[ ! -e '/Library/Application Support/BoldOS/apps/preowned.stopped' ] || exit 0; exec"),
            "{t}"
        );
        assert!(
            t.contains("<key>A</key><string>&lt;b&gt;&amp;</string>"),
            "{t}"
        );
        assert!(t.contains("<key>LimitLoadToSessionType</key><string>Aqua</string>"));
        assert!(t.contains("<key>SuccessfulExit</key><false/>"));
    }
}
