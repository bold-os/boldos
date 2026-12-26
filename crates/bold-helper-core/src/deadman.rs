//! The dead-man of a `lockout_risk` change (`docs/history/architecture-v0.1.md` sections 5 and 6): a change that could
//! cut off the remote human (Remote Login, tailnet exposure, binds) is armed before its first side effect
//! and kept only when `boldos confirm <txn>` arrives from the class that started it.
//!
//! Two parties can fire it, and both go through one claim, `mkdir <dir>/claimed` (atomic):
//! - helperd's watcher thread, at the deadline: the full rollback of `txn.rs` (restore, or a targeted
//!   repair; never `remove`);
//! - a root sh script run by a one-shot LaunchDaemon (`co.boldos.deadman`, loaded only while armed), at the
//!   deadline plus `GRACE_SECS`. It needs only sh and launchctl, so it fires when helperd is dead or wedged:
//!   it runs each module's `restore` with the snapshot files written at arm time, then removes its own plist.
//!   The plist sits in the LaunchDaemons directory, so after a reboot it runs at load and fires at once.
//!
//! `confirm` takes the claim first, so a late fire does nothing; a fire takes it first, so a late confirm is
//! refused. Whoever holds the claim writes its name to `<dir>/claimed/by`. The script and the plist are
//! rendered by the pure functions below; the launchctl and sh paths come from `Config`, so tests use fakes.

use crate::exec::{self, Outcome};
use crate::store;
use crate::Config;
use bold_proto::launchagent::xml;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The window when the call names none.
pub const DEFAULT_SECS: i64 = 300;
/// The sh backstop fires this long after helperd's own deadline, so a live helperd always goes first.
pub const GRACE_SECS: i64 = 30;
/// How long helperd waits for the sh script to finish a fire it claimed, per module.
pub const SCRIPT_WAIT_PER_MODULE: Duration = Duration::from_secs(150);

pub fn dir(cfg: &Config, txn: &str) -> PathBuf {
    cfg.state.join("deadman").join(txn)
}

pub fn plist_path(cfg: &Config) -> PathBuf {
    cfg.launch_daemons
        .join(format!("{}.plist", cfg.deadman_label))
}

/// One module the script puts back: its `restore` command and the files written at arm time.
#[derive(Clone, Debug)]
pub struct Restore {
    pub module: String,
    pub restore: PathBuf,
    /// `<module>.verify.jsonl`: the snapshot's verify lines for the module.
    pub snapshot: PathBuf,
    /// `<module>.state`: the module's own capture, passed only when the file exists at fire time.
    pub state: PathBuf,
}

/// What the fire script needs. Every path is absolute.
pub struct Script<'a> {
    pub txn: &'a str,
    pub dir: &'a Path,
    /// `$BOLD_STATE` for the module scripts.
    pub state_root: &'a Path,
    pub preset: &'a str,
    pub restores: &'a [Restore],
    pub launchctl: &'a Path,
    pub label: &'a str,
    pub plist: &'a Path,
    /// Seconds each `restore` may run in the script before it is killed (TERM, then KILL 2 s later) and counted
    /// as failed (exit 124). Keep it below `SCRIPT_WAIT_PER_MODULE`, which is how long helperd waits per module.
    pub restore_timeout_secs: u64,
}

/// One sh word: single-quoted, with each `'` written as `'\''`.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub fn q(p: &Path) -> String {
    sh_quote(&p.to_string_lossy())
}

/// The fire script. It waits until the epoch second in `<dir>/deadline` (a missing or unreadable file means
/// now: fail closed), leaves at once if `<dir>/claimed` exists, else claims, restores newest module first,
/// writes `script-outcome` (`restored` when every restore exited 0, else `partial`; helperd's verify against
/// the snapshot is the real outcome), removes its plist and boots its own job out.
pub fn render_script(s: &Script<'_>) -> String {
    let mut t = script_head(s.txn, s.dir, s.state_root);
    t.push_str(&run_to(s.restore_timeout_secs));
    for r in s.restores.iter().rev() {
        let (restore, snap, state) = (q(&r.restore), q(&r.snapshot), q(&r.state));
        let preset = sh_quote(s.preset);
        t.push_str(&format!("if [ -f {state} ]; then\n"));
        t.push_str(&format!(
            "  run_to {restore} --preset {preset} --snapshot {snap} --state {state}\n"
        ));
        t.push_str("else\n");
        t.push_str(&format!(
            "  run_to {restore} --preset {preset} --snapshot {snap}\n"
        ));
        t.push_str("fi\n");
        t.push_str("rc=$?\n");
        t.push_str(&format!(
            "echo {} \"$rc\" >> \"$D/script-result\"\n",
            sh_quote(&r.module)
        ));
        t.push_str("[ \"$rc\" -eq 0 ] || ok=0\n");
    }
    t.push_str(&script_tail(s.plist, s.launchctl, s.label));
    t
}

/// `run_to <cmd> <args>`: run one command (stdin closed, output to `fire.log`) for at most `T` seconds, in plain
/// POSIX sh (macOS has no `timeout`). A watcher subshell polls once a second; when `T` passes it writes
/// `restore-timedout.<n>`, sends TERM and, 2 s later, KILL. The function returns the command's status, or 124 after a
/// timeout. The watcher ends within a second of the command, through the `restore-done.<n>` marker. Each call has its
/// own markers (`n`), so a watcher never misses its marker and never judges a later command.
pub fn run_to(secs: u64) -> String {
    let mut t = format!("T={}\nN=0\n", secs.max(1));
    t.push_str(concat!(
        "run_to() {\n",
        "  N=$((N + 1))\n",
        "  rm -f \"$D/restore-done.$N\" \"$D/restore-timedout.$N\"\n",
        "  \"$@\" </dev/null >>\"$D/fire.log\" 2>&1 &\n",
        "  p=$!\n",
        "  (\n",
        "    n=0\n",
        "    while [ \"$n\" -lt \"$T\" ]; do\n",
        "      sleep 1; n=$((n + 1))\n",
        "      [ -e \"$D/restore-done.$N\" ] && exit 0\n",
        "    done\n",
        "    : > \"$D/restore-timedout.$N\"\n",
        "    echo \"restore still running after ${T}s: killing it\" >> \"$D/fire.log\"\n",
        "    kill -TERM \"$p\" 2>/dev/null\n",
        "    sleep 2\n",
        "    kill -KILL \"$p\" 2>/dev/null\n",
        "  ) >/dev/null 2>&1 &\n",
        "  wait \"$p\"; r=$?\n",
        "  : > \"$D/restore-done.$N\"\n",
        "  [ -e \"$D/restore-timedout.$N\" ] && r=124\n",
        "  return \"$r\"\n",
        "}\n",
    ));
    t
}

/// The first half of a fire script: wait for the deadline, leave if something claimed, claim, and set up
/// `ok=1` and an empty `script-result`. `expose.rs` writes its own revert between head and tail.
pub fn script_head(txn: &str, dir: &Path, state_root: &Path) -> String {
    let mut t = String::new();
    t.push_str("#!/bin/sh\n");
    t.push_str(&format!(
        "# BoldOS dead-man for {txn}. Written by bold-helperd when it armed the change; removed by\n"
    ));
    t.push_str("# `boldos confirm`. Runs from launchd without helperd: sh and launchctl only. Do not edit.\n");
    t.push_str("PATH=/usr/bin:/bin:/usr/sbin:/sbin\n");
    t.push_str(&format!("BOLD_STATE={}\n", q(state_root)));
    t.push_str("export PATH BOLD_STATE\n");
    t.push_str(&format!("D={}\n", q(dir)));
    t.push_str("while :; do\n");
    t.push_str("  [ -d \"$D/claimed\" ] && exit 0\n");
    t.push_str("  deadline=$(cat \"$D/deadline\" 2>/dev/null)\n");
    t.push_str("  case \"$deadline\" in ''|*[!0-9]*) deadline=0 ;; esac\n");
    t.push_str("  [ \"$(date +%s)\" -ge \"$deadline\" ] && break\n");
    t.push_str("  sleep 2\n");
    t.push_str("done\n");
    t.push_str("mkdir \"$D/claimed\" 2>/dev/null || exit 0\n");
    // The name was written at arm time (`install_as`): on a full disk a move still works and a write does not.
    t.push_str(
        "mv -f \"$D/by\" \"$D/claimed/by\" 2>/dev/null || echo deadman > \"$D/claimed/by\"\n",
    );
    t.push_str("ok=1\n");
    t.push_str(": > \"$D/script-result\"\n");
    t
}

/// The second half: the outcome (`restored` when `ok` is still 1, else `partial`), then the script removes
/// its plist and boots its own job out.
pub fn script_tail(plist: &Path, launchctl: &Path, label: &str) -> String {
    let mut t = script_outcome();
    t.push_str(&script_remove(plist, launchctl, label));
    t
}

/// The outcome half of `script_tail`: `restored` when `ok` is still 1, else `partial`.
pub fn script_outcome() -> String {
    let mut t = String::new();
    t.push_str("if [ \"$ok\" -eq 1 ]; then o=restored; else o=partial; fi\n");
    t.push_str("echo \"$o\" > \"$D/script-outcome.tmp\" && mv -f \"$D/script-outcome.tmp\" \"$D/script-outcome\"\n");
    t
}

/// The removal half of `script_tail`: the script removes its plist and boots its own job out.
pub fn script_remove(plist: &Path, launchctl: &Path, label: &str) -> String {
    let mut t = String::new();
    t.push_str(&format!("rm -f {}\n", q(plist)));
    t.push_str(&format!(
        "{} bootout {} >/dev/null 2>&1\n",
        q(launchctl),
        sh_quote(&format!("system/{label}"))
    ));
    t.push_str("exit 0\n");
    t
}

/// The one-shot LaunchDaemon: run the script at load (and so at boot), and again only if it did not exit 0.
pub fn render_plist(label: &str, sh: &Path, script: &Path, log: &Path) -> String {
    let str_of = |p: &Path| xml(&p.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>{}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml(label),
        str_of(sh),
        str_of(script),
        str_of(log),
        str_of(log)
    )
}

/// Who holds the claim on a txn's dead-man.
#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Mine,
    /// Someone else claimed first: `confirm`, `helperd` or `deadman` (the script). Empty when the holder
    /// died before it wrote its name.
    Taken(String),
}

/// How long the loser of a claim waits for the winner's name. The winner writes it right after its `mkdir`
/// (helperd, and the sh script with one `echo`); an empty name after this long is a holder that died.
pub const CLAIM_NAME_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Take the claim, `mkdir <dir>/claimed`, and write `by` into it. The loser waits up to `CLAIM_NAME_WAIT` for the
/// winner's name: the `mkdir` and the write are two steps, and `fire` reads an empty name as a dead holder.
///
/// A name that cannot be written (a full disk) gives the claim up again (`claimed` is removed) and is an error
/// (2026-12-14 review r4, Astra #16): a claim with no name stopped the script, the watcher and a second `confirm`
/// alike, so a confirm whose `by` write failed kept its change's lock until helperd restarted. With the claim given
/// up, a retried confirm can take it, and the dead-man fires at the deadline and frees the lock.
pub fn claim(dir: &Path, by: &str) -> std::io::Result<Claim> {
    claim_with(dir, by, |p, text| std::fs::write(p, text))
}

/// `claim` with the write of the name given (tests: a write that fails as a full disk does).
pub fn claim_with(
    dir: &Path,
    by: &str,
    write: impl FnOnce(&Path, &str) -> std::io::Result<()>,
) -> std::io::Result<Claim> {
    let c = dir.join("claimed");
    match std::fs::create_dir(&c) {
        Ok(()) => match write(&c.join("by"), &format!("{by}\n")) {
            Ok(()) => Ok(Claim::Mine),
            Err(e) => {
                let _ = std::fs::remove_file(c.join("by"));
                let _ = std::fs::remove_dir(&c);
                Err(e)
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let until = std::time::Instant::now() + CLAIM_NAME_WAIT;
            loop {
                let name = std::fs::read_to_string(c.join("by")).unwrap_or_default();
                // A name is whole once its newline is there (both writers end it with one).
                if name.ends_with('\n') || std::time::Instant::now() >= until {
                    return Ok(Claim::Taken(name.trim().to_string()));
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        Err(e) => Err(e),
    }
}

/// Run launchctl with a fixed argv. Test mode has none unless a test sets a fake, so arming fails closed.
pub fn launchctl(cfg: &Config, args: &[&str]) -> Outcome {
    if cfg.launchctl.as_os_str().is_empty() {
        return Outcome {
            spawn_error: Some("no launchctl is configured".to_string()),
            ..Outcome::default()
        };
    }
    exec::run(&cfg.launchctl, args, &cfg.state, Duration::from_secs(30))
}

/// Write the script and the plist, then `launchctl bootstrap system <plist>`. Any failure removes the plist
/// and is an error: the caller refuses the change.
pub fn install(cfg: &Config, dir: &Path, script: &str, plist: &str) -> Result<(), String> {
    install_as(cfg, &cfg.deadman_label, dir, script, plist)
}

/// `install` under another label (the update switch has its own job, `Config::update_label`).
pub fn install_as(
    cfg: &Config,
    label: &str,
    dir: &Path,
    script: &str,
    plist: &str,
) -> Result<(), String> {
    store::write_text(&dir.join("by"), "deadman\n", 0o600)
        .map_err(|e| format!("cannot write the dead-man's name: {e}"))?;
    let script_path = dir.join("fire.sh");
    store::write_text(&script_path, script, 0o700)
        .map_err(|e| format!("cannot write the dead-man script: {e}"))?;
    let p = cfg.launch_daemons.join(format!("{label}.plist"));
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&cfg.launch_daemons)
        .map_err(|e| format!("cannot create the LaunchDaemons directory: {e}"))?;
    store::write_text(&p, plist, 0o644)
        .map_err(|e| format!("cannot write the dead-man plist: {e}"))?;
    let o = launchctl(cfg, &["bootstrap", "system", &p.to_string_lossy()]);
    if !o.success() {
        let _ = std::fs::remove_file(&p);
        return Err(format!(
            "launchctl bootstrap failed: {} {}",
            o.why(),
            o.stderr_tail()
        ));
    }
    Ok(())
}

/// Boot the job out and delete its plist. A job that is already gone is fine: the claim, not launchd, is
/// what stops a fire. Returns a short detail for the journal.
pub fn remove_job(cfg: &Config) -> String {
    remove_job_as(cfg, &cfg.deadman_label)
}

/// `remove_job` for another label.
pub fn remove_job_as(cfg: &Config, label: &str) -> String {
    let o = launchctl(cfg, &["bootout", &format!("system/{label}")]);
    let _ = std::fs::remove_file(cfg.launch_daemons.join(format!("{label}.plist")));
    if o.success() {
        "booted out".to_string()
    } else {
        format!("bootout: {}", o.why())
    }
}

pub fn mkdir_private(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fuzz finding (the bold-fuzz claim race): the loser of the `mkdir` read `claimed/by` before the winner
    /// had written it and got `Taken("")`. `fire` reads an empty name as its own claim (a holder that died),
    /// so a fire that lost to `confirm` by microseconds rolled back the change the person had just confirmed,
    /// while `confirm` committed it. The loser now waits for the name.
    #[test]
    fn the_loser_of_a_claim_learns_the_winner_even_mid_write() {
        let dir = std::env::temp_dir().join(format!("bh-claim-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("claimed")).unwrap();
        let d = dir.clone();
        let late = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            std::fs::write(d.join("claimed/by"), "confirm\n").unwrap();
        });
        assert_eq!(
            claim(&dir, "helperd").unwrap(),
            Claim::Taken("confirm".to_string())
        );
        late.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review r4, Astra #16: a claim whose name could not be written (a full disk) kept `claimed` with no `by`, which
    /// stopped every other party for good. Now the claim is given up and the error returned.
    #[test]
    fn a_claim_whose_name_cannot_be_written_is_given_up() {
        let d = std::env::temp_dir().join(format!("bh-claim-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let full = |_: &Path, _: &str| Err(std::io::Error::other("No space left on device"));
        assert!(claim_with(&d, "confirm", full).is_err());
        assert!(!d.join("claimed").exists(), "the claim is given up");
        // Negative control: the next taker (disk free again) gets it, with its name.
        assert_eq!(claim(&d, "deadman").unwrap(), Claim::Mine);
        assert_eq!(
            std::fs::read_to_string(d.join("claimed/by")).unwrap(),
            "deadman\n"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Two restores, each within its limit, that together take longer than it: both keep their own exit code.
    #[test]
    fn a_restore_is_timed_by_its_own_watcher_only() {
        let d = std::env::temp_dir().join(format!("bh-run-to-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let sh = format!(
            "D={}\n{}run_to sleep 1.5; echo $?\nrun_to sleep 3; echo $?\nrun_to sleep 30; echo $?\n",
            q(&d),
            run_to(4)
        );
        let o = std::process::Command::new("/bin/sh")
            .args(["-c", &sh])
            .output()
            .unwrap();
        // The third is the control: one that does run over its limit is stopped.
        assert_eq!(String::from_utf8_lossy(&o.stdout), "0\n0\n124\n");
        let log = std::fs::read_to_string(d.join("fire.log")).unwrap();
        assert_eq!(log.matches("killing it").count(), 1, "{log}");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn spec<'a>(dir: &'a Path, restores: &'a [Restore]) -> Script<'a> {
        Script {
            txn: "t-1",
            dir,
            state_root: Path::new("/Library/Application Support/BoldOS"),
            preset: "server",
            restores,
            launchctl: Path::new("/bin/launchctl"),
            label: "co.boldos.deadman",
            plist: Path::new("/Library/LaunchDaemons/co.boldos.deadman.plist"),
            restore_timeout_secs: 120,
        }
    }

    #[test]
    fn sh_words_survive_spaces_and_quotes() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn the_script_claims_restores_newest_first_and_removes_its_job() {
        let dir = Path::new("/Library/Application Support/BoldOS/deadman/t-1");
        let r = |m: &str| Restore {
            module: m.to_string(),
            restore: PathBuf::from(format!("/Library/BoldOS/current/modules/{m}/restore.sh")),
            snapshot: PathBuf::from(format!("/snap/{m}.verify.jsonl")),
            state: PathBuf::from(format!("/snap/{m}.state")),
        };
        let restores = [r("access"), r("tailnet")];
        let t = render_script(&spec(dir, &restores));
        assert!(t.starts_with("#!/bin/sh\n"));
        assert!(t.contains("D='/Library/Application Support/BoldOS/deadman/t-1'\n"));
        assert!(t.contains("mkdir \"$D/claimed\" 2>/dev/null || exit 0"));
        let (a, b) = (
            t.find("access/restore.sh").unwrap(),
            t.find("tailnet/restore.sh").unwrap(),
        );
        assert!(b < a, "newest module first");
        assert!(t.contains("'/bin/launchctl' bootout 'system/co.boldos.deadman'"));
        assert!(t.contains("rm -f '/Library/LaunchDaemons/co.boldos.deadman.plist'"));
        assert!(!t.contains("remove.sh"), "the dead-man never calls remove");
        assert!(
            t.contains("\nT=120\n") && t.contains("run_to() {"),
            "each restore has a timeout"
        );
        assert!(
            t.contains("  run_to '/Library/BoldOS/current/modules/tailnet/restore.sh' --preset")
        );
        // The script parses. `sh -n` reads it and runs nothing.
        let tmp = std::env::temp_dir().join(format!("bh-dm-{}.sh", std::process::id()));
        std::fs::write(&tmp, &t).unwrap();
        let st = std::process::Command::new("/bin/sh")
            .arg("-n")
            .arg(&tmp)
            .status()
            .unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert!(st.success());
    }

    #[test]
    fn the_plist_runs_the_script_at_load_and_escapes_paths() {
        let p = render_plist(
            "co.boldos.deadman",
            Path::new("/bin/sh"),
            Path::new("/x/a&b/fire.sh"),
            Path::new("/x/launchd.log"),
        );
        assert!(p.contains("<key>Label</key><string>co.boldos.deadman</string>"));
        assert!(p.contains("<string>/bin/sh</string>\n    <string>/x/a&amp;b/fire.sh</string>"));
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(p.contains("<key>SuccessfulExit</key><false/>"));
        assert!(!p.contains("StartInterval"), "no repeating job");
    }

    #[test]
    fn the_claim_goes_to_the_first_taker() {
        let d = std::env::temp_dir().join(format!("bh-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(claim(&d, "confirm").unwrap(), Claim::Mine);
        assert_eq!(
            claim(&d, "helperd").unwrap(),
            Claim::Taken("confirm".into())
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
