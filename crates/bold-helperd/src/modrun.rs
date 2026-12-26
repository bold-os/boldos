//! The module runner's three small operations: run a command, read verify lines, and compare states.
//! A module script is trusted code. What it prints is not: every verify line goes through the JSON parser,
//! and a line that does not parse is a failed check (`docs/parts/modules.md`).

use crate::exec::{self, Outcome};
use crate::manifest::{Cmd, Manifest};
use crate::Config;
use bold_proto::schema::InstallState;
use bold_proto::VerifyLine;
use std::collections::BTreeMap;

/// Who a command runs as (2026-12-14 privilege review P1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunAs {
    Root,
    /// The owner's uid and primary gid.
    Owner(u32, u32),
    /// It does not run: why.
    Refused(String),
}

/// The owner's uid and primary gid (`--owner-uid`; the gid from the user database). An owner uid with no user record
/// is no owner, except in test mode (a rig's made-up uid; test mode never switches uid).
pub fn owner_ids(cfg: &Config) -> Option<(u32, u32)> {
    let uid = cfg.owner_uid?;
    match nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) {
        Ok(Some(user)) => Some((uid, user.gid.as_raw())),
        _ if cfg.test_mode => Some((uid, nix::unistd::getgid().as_raw())),
        _ => None,
    }
}

/// The owner's home directory from the user database (`HOME` of an owner-run command), when the record has one.
pub fn owner_home(uid: u32) -> Option<std::path::PathBuf> {
    match nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) {
        Ok(Some(user)) if !user.dir.as_os_str().is_empty() => Some(user.dir),
        _ => None,
    }
}

/// A module with `[grants] root = true` runs as root; any other runs as the owner, and not at all when there is no
/// owner uid. Before, every module script ran as root whatever its grant said.
pub fn run_as(cfg: &Config, m: &Manifest) -> RunAs {
    if m.root {
        return RunAs::Root;
    }
    match owner_ids(cfg) {
        Some((u, g)) => RunAs::Owner(u, g),
        None => RunAs::Refused(format!(
            "{} has no root grant and there is no owner uid to run it as",
            m.name
        )),
    }
}

/// `exec::run` as `who`: the same clean environment (`BOLD_STATE`, `PATH`), closed stdin and caps. Test mode never
/// switches uid (it is not root), so the decision is what the tests check.
///
/// As the owner, `HOME` is the owner's home directory too (round-5 review, Opus rec 3 and Astra, 2026-12-14: with no
/// `HOME`, `probe.sh` fell back to `/nonexistent` and the user-local discovery of the home and qs modules found
/// nothing). The owner's supplementary groups are NOT set: std sets the gid, drops every supplementary group
/// (`setgroups(0)`) and sets the uid in the child, and setting a group list there needs `pre_exec`, which is unsafe
/// (`docs/parts/modules.md`, "Who runs a script").
pub fn run_as_who(
    cfg: &Config,
    who: &RunAs,
    exe: &std::path::Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Outcome {
    run_as_who_env(cfg, who, exe, args, Vec::new(), timeout)
}

/// `run_as_who`, with more variables in the child's clean environment.
pub fn run_as_who_env(
    cfg: &Config,
    who: &RunAs,
    exe: &std::path::Path,
    args: &[&str],
    extra: Vec<(&'static str, std::ffi::OsString)>,
    timeout: std::time::Duration,
) -> Outcome {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    let mut env = vec![("BOLD_STATE", cfg.state.clone().into_os_string())];
    env.extend(extra);
    let ids = match who {
        RunAs::Root => None,
        RunAs::Owner(u, g) => {
            if let Some(home) = owner_home(*u) {
                env.push(("HOME", home.into_os_string()));
            }
            (!cfg.test_mode).then_some((*u, *g))
        }
        RunAs::Refused(why) => {
            return Outcome {
                spawn_error: Some(why.clone()),
                ..Outcome::default()
            }
        }
    };
    exec::run_as(cmd, ids, env, timeout)
}

/// Run one command of a module for a preset, as `run_as` says. `extra` is appended to the fixed argv.
pub fn command(cfg: &Config, m: &Manifest, cmd: Cmd, preset: &str, extra: &[&str]) -> Outcome {
    let Some(script) = m.script(cmd) else {
        return Outcome {
            spawn_error: Some(format!("{} has no {cmd:?} command", m.name)),
            ..Outcome::default()
        };
    };
    let mut args = vec!["--preset", preset];
    args.extend_from_slice(extra);
    run_as_who(cfg, &run_as(cfg, m), script, &args, cfg.script_timeout)
}

fn red(module: &str, check: &str, want: &str, got: &str, detail: &str) -> VerifyLine {
    VerifyLine::new(module, check, want, got, false, detail).cut(80, 160)
}

/// A command that failed to run, as one red line.
pub fn failed_run(module: &str, check: &str, o: &Outcome) -> VerifyLine {
    red(module, check, "exit 0", &o.why(), &o.stderr_tail())
}

/// The verify lines of one run. A script that prints nothing, prints a bad line, times out or exits
/// non-zero without a red line of its own gets a red line, so a broken verify never reads as green.
pub fn parse_verify(module: &str, o: &Outcome) -> Vec<VerifyLine> {
    parse_verify_with(module, o, |_| {})
}

/// `parse_verify`, with `own` run on each line that the script itself printed, after the whole output is judged.
fn parse_verify_with(module: &str, o: &Outcome, own: impl Fn(&mut VerifyLine)) -> Vec<VerifyLine> {
    let mut lines: Vec<VerifyLine> = Vec::new();
    let mut printed = Vec::new();
    for raw in o.stdout.lines().filter(|l| !l.trim().is_empty()) {
        lines.push(match VerifyLine::parse(raw) {
            Ok(l) => {
                printed.push(lines.len());
                l
            }
            Err(e) => red(module, "output", "a verify line", raw, &e),
        });
    }
    if o.timed_out || o.spawn_error.is_some() {
        lines.push(failed_run(module, "run", o));
    } else if o.code != Some(0) && !lines.iter().any(VerifyLine::failed) {
        lines.push(failed_run(module, "exit", o));
    } else if o.stdout_cut {
        // A red line may be in the part that did not come.
        lines.push(red(module, "output", "all of the output", &o.why(), ""));
    } else if lines.is_empty() {
        lines.push(red(
            module,
            "output",
            "at least one verify line",
            "none",
            "",
        ));
    }
    for i in printed {
        own(&mut lines[i]);
    }
    lines
}

/// The lines exactly as the module prints them. Plan, apply and rollback read these: they decide what to change and
/// compare snapshots. A reader that judges the box (the `verify` verb, update health, survive) uses `judged`.
pub fn verify(cfg: &Config, m: &Manifest, preset: &str) -> Vec<VerifyLine> {
    parse_verify(&m.name, &command(cfg, m, Cmd::Verify, preset, &[]))
}

/// What an apply of the module would change: its red lines and, for a module that adds a supervisor row and was never
/// applied, that row. No verify is red for a missing row, so before 2026-12-24 no plan and no setup held such a module,
/// and the CPU ledger, "on by default", never started on a new install. A row that its switch turns off
/// (`Manifest::row_switch`) is not wanted. `plan` and `setup.apply` choose their modules with this list.
pub fn to_change(
    cfg: &Config,
    m: &Manifest,
    preset: &str,
    lines: &[VerifyLine],
) -> Vec<VerifyLine> {
    let mut out: Vec<VerifyLine> = lines.iter().filter(|l| l.failed()).cloned().collect();
    // The preset that is about to be applied, not the recorded one: it decides the preference's default.
    let mut d = crate::prefs::read(&cfg.state);
    d.set("preset", bold_proto::json::s(preset));
    let off = m
        .row_switch
        .as_deref()
        .and_then(crate::prefs::spec)
        .is_some_and(|p| crate::prefs::value(&d, &p) == "off");
    if m.registry_fragment && !off && !module_applied(cfg, &m.name) {
        out.push(red(&m.name, "row", "present", "absent", "never applied"));
    }
    out
}

/// The owner has not applied a setup yet: `status.json` state `needs_decisions` (from the pkg until the first apply).
pub fn first_apply_due(cfg: &Config) -> bool {
    crate::store::read_json(&cfg.state.join("status.json"))
        .and_then(|v| v.str_of("state"))
        .as_deref()
        == Some(InstallState::NeedsDecisions.as_str())
}

/// A committed apply or repair left the module's receipt (`txn::write_module_receipts`).
pub fn module_applied(cfg: &Config, name: &str) -> bool {
    cfg.state
        .join("receipts")
        .join(format!("module-{name}.json"))
        .exists()
}

/// The one rule for every reader that judges the box. Before the owner's first apply, a module that was never applied
/// reads as macOS ships it, and that is not drift: its red lines become info lines (`ok` true) whose `detail` starts
/// "not applied yet". Only the lines that the script printed: one that did not run or printed no verify line read nothing,
/// so the runner's own line about that stays red. A `verify_only` module, an applied module that drifted, and any module once the box is `ready` stay red.
/// The `verify` verb and update health disagreed before (the test Mac, 2026-12-17: an upgrade before setup read the
/// never-applied boot/filevault, power/disksleep and power/powernap lines as red, rolled back and marked the release
/// bad). `first_apply_due` is read once by the caller, so one verify sees one state.
pub fn judged(cfg: &Config, m: &Manifest, preset: &str, first_apply_due: bool) -> Vec<VerifyLine> {
    if first_apply_due && !m.verify_only && !module_applied(cfg, &m.name) {
        let o = command(cfg, m, Cmd::Verify, preset, &[]);
        return parse_verify_with(&m.name, &o, not_applied_yet);
    }
    verify(cfg, m, preset)
}

/// The judged lines of every enabled module that applies to `preset`.
pub fn judged_all(cfg: &Config, preset: &str) -> Vec<VerifyLine> {
    let due = first_apply_due(cfg);
    crate::manifest::load_enabled(&cfg.modules, &cfg.state, cfg.profile)
        .modules
        .iter()
        .filter(|m| m.applies(&cfg.state, preset, std::env::consts::OS))
        .flat_map(|m| judged(cfg, m, preset, due))
        .collect()
}

/// A red line of a module never applied, as a fact: `want` info and `ok` true, the wanted value kept in `detail`. An
/// info line is never a failure, so it reads `ok` true like every other info line; before, it kept `ok` false and a
/// reader that counted `ok == false` (the test Mac's check.sh) said "3 red" while verify exited 0.
pub fn not_applied_yet(l: &mut VerifyLine) {
    if l.failed() {
        l.detail = format!(
            "not applied yet: {} sets {} on apply. {}",
            l.module, l.want, l.detail
        )
        .chars()
        .take(160)
        .collect();
        l.want = "info".to_string();
        l.ok = true;
    }
}

/// What a state looks like as a comparable map: `(module, check)` to `got`.
pub fn state_map(lines: &[VerifyLine]) -> BTreeMap<(String, String), String> {
    // `want:"info"` lines are facts (uptime, console user) that move on their own; they are not state.
    // Found in the first VM run: uptime_s made every plan stale a second after it was made.
    lines
        .iter()
        .filter(|l| l.want != "info")
        .map(|l| ((l.module.clone(), l.check.clone()), l.got.clone()))
        .collect()
}

/// The checks whose `got` differs from the baseline. After a rollback this list must be empty.
pub fn differences(baseline: &[VerifyLine], now: &[VerifyLine]) -> Vec<String> {
    let after = state_map(now);
    state_map(baseline)
        .into_iter()
        .filter(|(k, got)| after.get(k) != Some(got))
        .map(|((m, c), _)| format!("{m}/{c}"))
        .collect()
}

/// One string that changes when any check's `got` changes. A plan keeps it to detect stale facts.
pub fn signature(lines: &[VerifyLine]) -> String {
    state_map(lines)
        .into_iter()
        .map(|((m, c), g)| format!("{m}/{c}={g}"))
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_verify_never_reads_as_green() {
        let good = r#"{"module":"m","check":"c","want":"1","got":"1","ok":true,"detail":""}"#;
        let ok = Outcome {
            code: Some(0),
            stdout: format!("{good}\n"),
            ..Outcome::default()
        };
        assert!(parse_verify("m", &ok).iter().all(|l| !l.failed()));
        let junk = Outcome {
            code: Some(0),
            stdout: format!("{good}\nnot json\n"),
            ..Outcome::default()
        };
        assert!(parse_verify("m", &junk).iter().any(VerifyLine::failed));
        let silent = Outcome {
            code: Some(0),
            ..Outcome::default()
        };
        assert!(parse_verify("m", &silent).iter().any(VerifyLine::failed));
        let crashed = Outcome {
            code: Some(3),
            stdout: format!("{good}\n"),
            ..Outcome::default()
        };
        assert!(parse_verify("m", &crashed).iter().any(VerifyLine::failed));
        let part = Outcome {
            code: Some(0),
            stdout: format!("{good}\n"),
            stdout_cut: true,
            ..Outcome::default()
        };
        assert!(parse_verify("m", &part).iter().any(VerifyLine::failed));
        // A cut stderr alone: every verify line is here.
        let noise = Outcome {
            stdout_cut: false,
            stderr_cut: true,
            ..part
        };
        assert!(!parse_verify("m", &noise).iter().any(VerifyLine::failed));
        let late = Outcome {
            timed_out: true,
            ..Outcome::default()
        };
        assert!(parse_verify("m", &late).iter().any(VerifyLine::failed));
        let a = parse_verify("m", &ok);
        let mut b = a.clone();
        b[0].got = "2".into();
        assert_eq!(differences(&a, &b), ["m/c"]);
        assert_ne!(signature(&a), signature(&b));
        let mut fact = a.clone();
        fact[0].want = "info".into();
        let mut fact2 = fact.clone();
        fact2[0].got = "later".into();
        assert_eq!(signature(&fact), signature(&fact2));
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    /// Privilege review P1 (2026-12-14): `[grants] root = false` was parsed by nobody, so every module script ran as
    /// root, the tailnet verify too (it runs a Tailscale CLI from an owner-writable path). Now such a module runs as
    /// the owner, and not at all without an owner uid.
    #[test]
    fn a_module_without_the_root_grant_runs_as_the_owner() {
        // The shipped manifests, compiled to module.json as the release build does.
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let shipped = std::env::temp_dir().join(format!("bh-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&shipped);
        let st = std::process::Command::new("/bin/sh")
            .arg(repo.join("scripts/modules-json.sh"))
            .arg(repo.join("modules"))
            .arg(&shipped)
            .status()
            .unwrap();
        assert!(st.success());
        let loaded = crate::manifest::load_all(&shipped);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let m = |n: &str| loaded.modules.iter().find(|m| m.name == n).unwrap();
        let mut cfg = Config::under(std::path::Path::new("/tmp/x"), &shipped);
        let me = nix::unistd::getuid().as_raw();
        cfg.owner_uid = Some(me);
        let gid = nix::unistd::getgid().as_raw();
        for n in [
            "tailnet",
            "backup",
            "home",
            "qs",
            "tokens",
            "autologin",
            "vm",
        ] {
            assert!(!m(n).root, "{n}");
            assert_eq!(run_as(&cfg, m(n)), RunAs::Owner(me, gid), "{n}");
        }
        // Negative control: a module that declares the grant still runs as root.
        for n in ["power", "name", "boot", "filevault", "security"] {
            assert_eq!(run_as(&cfg, m(n)), RunAs::Root, "{n}");
        }
        // No owner uid: refused, never root.
        cfg.owner_uid = None;
        assert!(matches!(run_as(&cfg, m("tailnet")), RunAs::Refused(_)));
        let o = command(&cfg, m("tailnet"), Cmd::Verify, "server", &[]);
        assert!(o.spawn_error.unwrap_or_default().contains("no owner uid"));
        let _ = std::fs::remove_dir_all(&shipped);
    }

    /// Round-5 review (Opus rec 3, Astra, 2026-12-14): an owner-run script had no `HOME`, so `probe.sh` fell back to
    /// `/nonexistent`. It gets the owner's home directory now; a root-run script's environment is unchanged.
    #[test]
    fn an_owner_run_script_gets_the_owners_home() {
        let dir = std::env::temp_dir().join(format!("bh-home-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sh = dir.join("home.sh");
        std::fs::write(&sh, "#!/bin/sh\nprintf '%s' \"${HOME-unset}\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = Config::under(&dir, &dir);
        cfg.test_mode = true;
        let me = nix::unistd::getuid().as_raw();
        let home = owner_home(me).expect("the test user has a home directory");
        let t = std::time::Duration::from_secs(10);
        let o = run_as_who(&cfg, &RunAs::Owner(me, 0), &sh, &[], t);
        assert_eq!(o.stdout, home.to_string_lossy(), "{o:?}");
        // Negative control: as root, no HOME (the clean environment, as before).
        let o = run_as_who(&cfg, &RunAs::Root, &sh, &[], t);
        assert_eq!(o.stdout, "unset", "{o:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Before the first setup, a red line that the script printed is "not applied yet". A script that did not run to its
    /// end or printed no verify line read nothing, so that stays red.
    #[test]
    fn a_verify_that_did_not_work_is_red_before_the_first_apply_too() {
        let root = std::env::temp_dir().join(format!("bh-judged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("modules/demo");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = r#"{"name":"demo","category":"fixture","summary":"Demo","presets":["server"],"platforms":["macos","linux"],"changes":"none","lockout_risk":false,"commands":{"apply":"verify.sh","verify":"verify.sh","repair":"verify.sh","remove":"verify.sh"},"grants":{"root":true}}"#;
        std::fs::write(dir.join("module.json"), manifest).unwrap();
        let mut cfg = Config::under(&root, &root.join("modules"));
        cfg.test_mode = true;
        cfg.script_timeout = std::time::Duration::from_secs(2);
        let red = r#"echo '{"module":"demo","check":"state","want":"on","got":"off","ok":false,"detail":""}'"#;
        let failed = |script: &str| -> Vec<String> {
            use std::os::unix::fs::PermissionsExt;
            let f = dir.join("verify.sh");
            std::fs::write(&f, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
            let loaded = crate::manifest::load_all(&cfg.modules);
            assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
            judged(&cfg, &loaded.modules[0], "server", true)
                .into_iter()
                .filter(VerifyLine::failed)
                .map(|l| l.check)
                .collect()
        };
        assert!(failed(&format!("{red}; exit 1")).is_empty());
        assert_eq!(failed("exit 3"), ["exit"]);
        assert_eq!(failed("echo junk"), ["output"]);
        assert_eq!(failed("exit 0"), ["output"]);
        assert_eq!(failed(&format!("{red}; sleep 30")), ["run"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
