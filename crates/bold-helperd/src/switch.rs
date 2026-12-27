//! The switch engine (`docs/history/architecture-v0.1.md` section 5): one road for `update.apply`, `update.rollback` and a
//! double-clicked pkg (its `postinstall` stages the release and calls `update.apply`).
//!
//! `gate -> staged -> arm dead-man -> switch -> health-1 -> soak -> health-2 -> committed -> disarm`, with a
//! synced journal line (`<state>/update/journal/<ts>-<txn>.jsonl`) before every side effect. The switch flips
//! `previous` and `current`, restarts the supervisor when its binary changed, the dashboard, and only the rows
//! whose resolved executable (the supervisor's `exe`) lies in the old release and changed, then restarts helperd
//! itself. The engine is resumable: the new helperd reads the open journal at start and goes on with health-1.
//!
//! Health counts only a new pid running from the new path (helperd, web, a restarted supervisor and each
//! restarted row) plus a verify with no red line. Red health flips back, restarts, and marks the version bad
//! (`anchor/bad-versions`); a machinery failure (a flip, a restart command, a switch cut short) rolls back
//! without marking it. The dead-man (`deadman.rs`, its own label) is a root sh job that does the same flip, mark
//! and restart if helperd never comes back; one claim (`mkdir claimed`) decides between it and helperd's commit.
//! A missing dead-man refuses the switch. Every effect on processes goes through `Host`, so tests use a fake.

use crate::component;
use crate::deadman::{self, Claim};
use crate::feed::{self, Version};
use crate::journal::Journal;
use crate::store::{self, ni};
use crate::tree::Tree;
use crate::{Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::ident::team_ok;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::now_ms;
use bold_proto::{ExitCode, VerifyLine};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The release layout and the switch journal as others read it live in `layout.rs`; the old paths stay.
pub use crate::layout::{
    anchor, deadman_dir, dir, excusable_switch, installed, journal_dir, open_switch, operator_path,
    parse_open, record_stop, releases, requested_stops, target_of, version_of_target, Mode, Open,
    Phase, RedBefore, Rollback, Row, NAMESPACE,
};

/// A running process: its pid and its resolved executable (`lsof -d txt`, never argv[0]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub exe: String,
}

/// Everything the engine does to processes. Production: `host::RealHost` (launchctl, lsof, the supervisor
/// client as `_boldsvc`, the full verify). Tests: a fake.
pub trait Host {
    /// helperd itself, its executable resolved when it started.
    fn me(&self) -> Proc;
    /// A daemon by its short name (`web`, `supd`), or None when it does not run.
    fn daemon(&self, name: &str) -> Option<Proc>;
    fn restart_daemon(&self, name: &str) -> Result<(), String>;
    /// Start a daemon that is not running (`launchctl kickstart` without `-k`: a running one is left alone; a job that
    /// is not loaded is loaded from its installed plist, which `kickstart` cannot do). The
    /// rollback's second try after launchd's throttle, so it can never kill a process that came up meanwhile.
    fn start_daemon(&self, name: &str) -> Result<(), String>;
    /// Does launchd have this daemon's job? A job that waits out its throttle has no process but is loaded. Only a
    /// clear "not found" is false.
    fn loaded(&self, name: &str) -> bool;
    /// Load a daemon's job from its installed plist when launchd does not have it. True: it was loaded now.
    fn ensure_loaded(&self, name: &str) -> Result<bool, String>;
    /// Restart a daemon from its plist as it is on disk now: `launchctl bootout` then `bootstrap`
    /// (`kickstart` does not reread a plist). Used when the switch or a rollback rewrote that plist.
    fn reload_daemon(&self, name: &str) -> Result<(), String>;
    /// Restart the supervisor so that every `s6-supervise` it adopted is a new process too: drain the rows,
    /// shut the tree down, start supd, then undrain. A plain `restart_daemon("supd")` leaves the adopted
    /// supervisors running the old s6 binaries.
    /// `reload`: the final start is a `reload_daemon("supd")` (the supervisor's plist changed).
    fn restart_supervisor_clean(&self, reload: bool) -> Result<(), String>;
    /// Restart helperd. Production exits a moment later and launchd's KeepAlive starts the `current` one.
    fn restart_me(&self);
    /// Restart helperd from its rewritten plist. helperd cannot `bootout` itself (launchd would kill the
    /// `launchctl` child with it), so production hands the bootout and bootstrap to a job outside helperd's
    /// own (`launchctl submit`). Same phase in the journal as `restart_me` (`restart` step, `who: helperd`).
    fn reload_me(&self);
    fn rows(&self) -> Result<Vec<Row>, String>;
    /// Restart one row onto `current`, never a row a person stopped: that one is `Skipped`, not restarted.
    fn restart_row(&self, id: &str) -> Result<RowRestart, String>;
    /// The full verify (modules, apps, exposure).
    fn verify(&self) -> Vec<VerifyLine>;
    /// The module lines only, judged as `verify` judges them (`modrun::judged_all`). The switch keeps their red lines
    /// before it moves anything (`red_before`), so health can tell the owner's own drift from the release's.
    fn verify_modules(&self) -> Vec<VerifyLine>;
    /// The app lines only. The switch keeps the red ones too: `rows` has the main supervisor's rows alone (`down_before`).
    fn verify_apps(&self) -> Vec<VerifyLine>;
    /// One line for each row of the root tree (`rootsup::verify_lines`).
    fn verify_root_rows(&self) -> Vec<VerifyLine>;
    /// Does the feed's server answer now? Asked only after a red health check (`fault_outside`).
    fn online(&self) -> bool {
        true
    }
    /// Can the load gate of the start of the Mac still hold a service back? Asked only after a red health check.
    fn just_started(&self) -> bool;
}

/// What `Host::restart_row` did. A skipped row (a person stopped it) has no new process, so the forward switch must
/// not count it as restarted (2026-12-14 review r3, O-R5: health-1 then read it "not running" and rolled a good
/// release back, marking it bad).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowRestart {
    Restarted,
    Skipped,
}

/// A switch that did not start. `check` names what refused it (`docs/history/contract-v1-full.md`, "Update").
#[derive(Debug)]
pub struct Refusal {
    pub exit: ExitCode,
    pub check: &'static str,
    pub why: String,
}

pub fn refusal(exit: ExitCode, check: &'static str, why: impl Into<String>) -> Refusal {
    Refusal {
        exit,
        check,
        why: why.into(),
    }
}

/// `releases/<v>/VERSION` holds `v`.
pub fn release_present(cfg: &Config, v: Version) -> bool {
    std::fs::read_to_string(releases(cfg).join(v.to_string()).join("VERSION"))
        .is_ok_and(|t| t.trim() == v.to_string())
}

pub fn bad_versions(cfg: &Config) -> Vec<Version> {
    feed::parse_bad(&std::fs::read_to_string(anchor(cfg).join("bad-versions")).unwrap_or_default())
}

pub fn mark_bad(cfg: &Config, v: Version) -> std::io::Result<()> {
    if bad_versions(cfg).contains(&v) {
        return Ok(());
    }
    std::fs::create_dir_all(anchor(cfg))?;
    let path = anchor(cfg).join("bad-versions");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let sep = if old.is_empty() || old.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    store::write_text(&path, &format!("{old}{sep}{v}\n"), 0o644)
}

/// The pinned Team ID (`anchor/team_id`): ten upper-case letters or digits.
pub fn team_pin(cfg: &Config) -> Option<String> {
    let t = std::fs::read_to_string(anchor(cfg).join("team_id")).ok()?;
    let t = t.trim();
    team_ok(t).then(|| t.to_string())
}

/// Point a link at `target` atomically: a new link, then a rename over the old one.
fn flip(cfg: &Config, link: &str, target: Option<&str>) -> std::io::Result<()> {
    let path = cfg.boldos_root.join(link);
    let Some(target) = target else {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    let tmp = cfg
        .boldos_root
        .join(format!(".{link}.new-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    std::fs::rename(&tmp, &path)
}

fn under(cfg: &Config, exe: &str, target: &str) -> bool {
    !exe.is_empty() && Path::new(exe).starts_with(cfg.boldos_root.join(target))
}

/// Two files with the same bytes (a missing one differs).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::read(a), std::fs::read(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// A release's `DIGESTS` file (build-pkg: the SHA-256 of each Mach-O before signing): path under the release ->
/// hex digest. `None` when the release has no such file (an older release, a dev tree).
fn digests(cfg: &Config, target: &str) -> Option<BTreeMap<String, String>> {
    let text = std::fs::read_to_string(cfg.boldos_root.join(target).join("DIGESTS")).ok()?;
    let mut m = BTreeMap::new();
    for line in text.lines() {
        let (hex, path) = line.split_once("  ")?;
        if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) || path.is_empty() {
            return None; // a malformed file is no evidence: fall back to the bytes
        }
        m.insert(path.to_string(), hex.to_string());
    }
    Some(m)
}

/// The same program in both releases: by the unsigned digests when both releases carry `DIGESTS` and list it,
/// else by the bytes. A signed binary's bytes differ on every build (the secure timestamp), so bytes alone would
/// call every program changed.
fn same_program(cfg: &Config, old: &str, new: &str, rel: &Path) -> bool {
    let key = rel.to_string_lossy();
    if let (Some(a), Some(b)) = (digests(cfg, old), digests(cfg, new)) {
        if let (Some(x), Some(y)) = (a.get(key.as_ref()), b.get(key.as_ref())) {
            return x == y;
        }
    }
    same_file(
        &cfg.boldos_root.join(old).join(rel),
        &cfg.boldos_root.join(new).join(rel),
    )
}

/// A digest of the s6 binaries of one release (`libexec/s6/bin`: the sorted names and the bytes of every file).
/// `None` when the release has none (a dev tree, a test rig).
fn s6_digest(cfg: &Config, target: &str) -> Option<[u8; 32]> {
    let dir = cfg.boldos_root.join(target).join("libexec/s6/bin");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name())
        .collect();
    names.sort();
    let mut all = Vec::new();
    for n in names {
        let bytes = std::fs::read(dir.join(&n)).unwrap_or_default();
        all.extend_from_slice(&crate::crypto::sha256(n.to_string_lossy().as_bytes()));
        all.extend_from_slice(&crate::crypto::sha256(&bytes));
    }
    Some(crate::crypto::sha256(&all))
}

/// The s6 binaries of the two releases differ (or only one of them has any). The supervisor adopts live
/// `s6-supervise` processes across its own restart, so such a change needs the clean restart.
pub fn s6_changed(cfg: &Config, old: &str, new: &str) -> bool {
    // Both releases carry unsigned digests: compare the s6 lines of them (signing changes the bytes).
    if let (Some(a), Some(b)) = (digests(cfg, old), digests(cfg, new)) {
        let s6 = |m: &BTreeMap<String, String>| {
            m.iter()
                .filter(|(p, _)| p.starts_with("libexec/s6/"))
                .map(|(p, h)| (p.clone(), h.clone()))
                .collect::<Vec<_>>()
        };
        return s6(&a) != s6(&b);
    }
    s6_digest(cfg, old) != s6_digest(cfg, new)
}

/// The rows to restart: a running row whose executable sits in the old release and whose counterpart in the new
/// release is another program (unsigned digests, else bytes; or is gone). A component's row (outside the release tree) is not touched.
pub fn changed_rows(cfg: &Config, rows: &[Row], old: &str, new: &str) -> Vec<String> {
    let old_dir = cfg.boldos_root.join(old);
    rows.iter()
        .filter_map(|r| {
            let exe = Path::new(r.exe.as_deref()?);
            let rel = exe.strip_prefix(&old_dir).ok()?;
            (!same_program(cfg, old, new, rel)).then(|| r.id.clone())
        })
        .collect()
}

/// Does a row of the root tree (`root.json`) run a program of the release that is another program in the new one?
/// The root tree has no per-row restart: a changed row restarts with its supervisor (`reload_daemon("rootsupd")` stops
/// the rows first, so the battery controller turns charging on, and the new daemon starts them from the new release).
pub fn root_rows_changed(cfg: &Config, old: &str, new: &str) -> bool {
    let rows = crate::store::read_json(&Tree::Root.registry_path(cfg))
        .and_then(|d| d.field("rows").and_then(Value::as_arr).cloned())
        .unwrap_or_default();
    rows.iter().any(|r| {
        let Some(run0) = r
            .field("run")
            .and_then(Value::as_arr)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        else {
            return false;
        };
        let p = Path::new(run0);
        let rel = p
            .strip_prefix(&cfg.boldos_root)
            .or_else(|_| p.strip_prefix(crate::registry::INSTALL_ROOT));
        rel.is_ok_and(|rel| !same_program(cfg, old, new, rel))
    })
}

/// The registry rows whose program is `boldos vm run [...] -- CMD`. The CLI takes a VM slot and execs CMD, so the
/// row's process is the app's VM, never a program of the release: an update restarts none of them (a restart would
/// stop the guest), and health does not look for them under the new release. Seen on m6, 2026-12-18: the Mes cell
/// row was sampled in the instant before its exec, so it was planned for a restart, and health-1 then read
/// "row mes-cell runs /bin/bash, not from releases/0.1.70" and rolled a good release back.
pub fn vm_launcher_rows(cfg: &Config) -> Vec<String> {
    let rows = crate::store::read_json(&Tree::Main.registry_path(cfg))
        .and_then(|d| d.field("rows").and_then(Value::as_arr).cloned())
        .unwrap_or_default();
    rows.iter()
        .filter(|r| {
            let run: Vec<String> = r
                .field("run")
                .and_then(Value::as_arr)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            // The program after a row's sandbox wrapper. This is a restart plan, not a permission: whether a row may
            // start with no profile is the catalogue's `sandbox.vm_launcher` (`sandbox::vm_check`).
            let run = bold_proto::sandbox::program(&run);
            run.len() >= 3
                && Path::new(&run[0])
                    .file_name()
                    .is_some_and(|n| n == "boldos")
                && run[1] == "vm"
                && run[2] == "run"
        })
        .filter_map(|r| r.str_of("id"))
        .collect()
}

/// The timer rows of both registries (the health report of an app, for example): programs that run and end again.
pub fn timer_rows(cfg: &Config) -> Vec<String> {
    [Tree::Main, Tree::Apps]
        .map(|t| t.registry_path(cfg))
        .iter()
        .filter_map(|p| store::read_json(p)?.field("rows")?.as_arr().cloned())
        .flatten()
        .filter(|r| r.str_of("kind").as_deref() == Some("timer"))
        .filter_map(|r| r.str_of("id"))
        .collect()
}

/// A red row of an app that says nothing about a release: a timer job that gave up. Its program ended with an error
/// five times, as it does with no internet; the supervisor runs it again later. An answer that is missing
/// (`no_supervisor`, `absent`) still counts: that is the supervisor's fault, not the job's.
pub fn timer_gave_up(timers: &[String], l: &VerifyLine) -> bool {
    l.module == "apps"
        && matches!(l.got.as_str(), "failed" | "held" | "backoff")
        && l.check
            .strip_prefix("row.")
            .is_some_and(|id| timers.iter().any(|t| t == id))
}

/// A row that waits out a pause after crashes has a process, but it is the supervisor's `bold run`, asleep. For the
/// switch the row is down: it is not restarted onto the new release, and health does not count it (`down_before`).
fn awake(r: Row) -> Row {
    match r.state.as_deref() {
        Some("backoff") => Row {
            pid: None,
            exe: None,
            ..r
        },
        _ => r,
    }
}

/// A red service of an app that did not run before the switch either. The journal's `rows`, which every release writes,
/// say it for a row of the main supervisor. A session row, a session agent and a row of the apps tree are not in there:
/// for them it is the app line in `red_before`. A line that could not tell the state is no evidence.
fn down_before(o: &Open, l: &VerifyLine) -> bool {
    if l.module != "apps" || matches!(l.got.as_str(), "no_supervisor" | "absent") {
        return false;
    }
    let row = l.check.strip_prefix("row.");
    if let Some(r) = o.rows.iter().find(|r| Some(r.id.as_str()) == row) {
        return r.pid.is_none();
    }
    (row.is_some() || l.check.starts_with("session_agent."))
        && o.red_before.iter().flatten().any(|b| {
            b.module == l.module
                && b.check == l.check
                && !matches!(b.got.as_str(), "no_supervisor" | "absent" | "unknown")
        })
}

fn proc_json(p: &Option<Proc>) -> Value {
    p.as_ref().map_or(Value::Null, |p| {
        obj(vec![("pid", ni(i64::from(p.pid))), ("exe", s(&p.exe))])
    })
}

/// One journal line (synced), then its `update.step` event and `o`, the switch in memory. A line that cannot be written
/// stops the caller: nothing it says has happened.
fn step(
    ctx: &Ctx,
    j: &mut Journal,
    o: &mut Open,
    name: &str,
    state: &str,
    detail: Value,
) -> Result<(), String> {
    // Tests only: `<state>/update/test-fail-steps` names `<step> <state>` lines that fail as a full disk would.
    if ctx.cfg.test_mode
        && std::fs::read_to_string(crate::layout::dir(&ctx.cfg).join("test-fail-steps"))
            .is_ok_and(|t| t.lines().any(|l| l == format!("{name} {state}")))
    {
        return Err("the update journal cannot be written: No space left on device (test)".into());
    }
    j.step(
        (name, state, None),
        ctx.mono(),
        now_ms(),
        detail.clone(),
        None,
    )
    .map_err(|e| format!("the update journal cannot be written: {e}"))?;
    o.apply(name, state, &detail);
    let sev = match state {
        "fail" | "refused" | "rolled_back" => Sev::Warn,
        _ => Sev::Info,
    };
    ctx.event(
        "update.step",
        sev,
        &format!("update {name} {state}"),
        Some(&o.txn),
        obj(vec![
            ("step", s(name)),
            ("state", s(state)),
            ("detail", detail),
        ]),
        None,
    );
    Ok(())
}

/// `step` for what has happened whether or not the journal takes it: a refused line is reported, `o` has it, and the
/// engine goes on (the dead-man is the backstop).
fn jot(ctx: &Ctx, j: &mut Journal, o: &mut Open, name: &str, state: &str, detail: Value) {
    if let Err(e) = step(ctx, j, o, name, state, detail.clone()) {
        bold_proto::logeln!("bold-helperd: {e}");
        o.apply(name, state, &detail);
    }
}

// ── the dead-man ────────────────────────────────────────────────────────────────────────────────

/// The dead-man's deadline, epoch seconds, in `<dir>/deadline`. helperd moves it forward as the switch goes on.
fn set_deadline(cfg: &Config, txn: &str, from_now: Duration) -> std::io::Result<i64> {
    let at = now_ms() / 1000 + from_now.as_secs() as i64 + 1;
    store::write_text(
        &deadman_dir(cfg, txn).join("deadline"),
        &format!("{at}\n"),
        0o600,
    )?;
    Ok(at)
}

/// The fire script (root sh, launchctl only): wait for the deadline, claim, point `current` and `previous` back,
/// mark the version bad (an update only), restart the three daemons, then the outcome and the job's own removal
/// (`deadman::script_tail`). The old helperd that launchd then starts finishes the rollback (rows, journal).
pub fn render_fire(cfg: &Config, txn: &str, o: &Open, mark_bad: bool) -> String {
    let dir = deadman_dir(cfg, txn);
    let mut t = deadman::script_head(txn, &dir, &cfg.state);
    t.push_str(&format!("L={}\n", deadman::q(&cfg.boldos_root)));
    t.push_str(&fire_note_fn(cfg));
    t.push_str(&on_old_fn(cfg, &o.old_target));
    let point = |t: &mut String, link: &str, target: Option<&str>| {
        match target {
        Some(tg) => t.push_str(&format!(
            "rm -f \"$L/.{link}.dm\"; ln -s {} \"$L/.{link}.dm\" && mv -fh \"$L/.{link}.dm\" \"$L/{link}\" || ok=0\n",
            deadman::sh_quote(tg)
        )),
        None => t.push_str(&format!("rm -f \"$L/{link}\" || ok=0\n")),
    }
    };
    point(&mut t, "current", Some(&o.old_target));
    point(&mut t, "previous", o.prev_before.as_deref());
    if mark_bad {
        // helperd writes `no-bad` when a rollback that blames no release begins (`go_back`): a fire in the
        // middle of that rollback still points the links back but leaves the release unmarked.
        let v = deadman::sh_quote(&o.to);
        t.push_str("if [ ! -e \"$D/no-bad\" ]; then\n");
        t.push_str("  mkdir -p \"$L/anchor\"\n");
        t.push_str(&format!(
            "  grep -qx {v} \"$L/anchor/bad-versions\" 2>/dev/null || echo {v} >> \"$L/anchor/bad-versions\" || ok=0\n"
        ));
        t.push_str("fi\n");
    }
    for d in ["supd", "web", "helperd"] {
        t.push_str(&render_fire_daemon(cfg, txn, d));
    }
    t.push_str(&render_fire_lifeboat(cfg, txn));
    for tree in [Tree::Root, Tree::Apps] {
        t.push_str(&render_fire_tree(cfg, txn, o, tree));
    }
    let plist = cfg
        .launch_daemons
        .join(format!("{}.plist", cfg.update_label));
    t.push_str(&deadman::script_outcome());
    t.push_str(&render_fire_helperd_retry(cfg));
    t.push_str(&deadman::script_remove(
        &plist,
        &cfg.launchctl,
        &cfg.update_label,
    ));
    t
}

/// `<deadman>/helperd-unloaded`: the fire booted helperd out and could not load its saved plist again.
pub const HELPERD_UNLOADED: &str = "helperd-unloaded";

/// Seconds between the fire's bootstrap retries of an unloaded helperd (1 in test mode).
pub fn fire_retry_secs(cfg: &Config) -> u32 {
    if cfg.test_mode {
        1
    } else {
        10
    }
}

/// The fire never leaves helperd unloaded (2026-12-14 review r4, Astra #2: after five failed bootstraps the script
/// removed its own plist and booted itself out, so nothing was left to load helperd, and the old helperd is what
/// finishes the rollback). With `helperd-unloaded` set, the outcome is written (`partial`), then the job stays loaded
/// with its plist and retries `bootstrap` every `fire_retry_secs` until launchd has the job (`print`), never booting a
/// loaded helperd out. Only then does it remove its own job. After a reboot launchd loads helperd's (restored) plist
/// itself, and the claim makes this script exit at once; the old helperd's rollback then disarms the job.
fn render_fire_helperd_retry(cfg: &Config) -> String {
    let lc = deadman::q(&cfg.launchctl);
    let l = crate::plists::label("helperd");
    let job = deadman::sh_quote(&format!("system/{l}"));
    let p = deadman::q(&crate::plists::path(cfg, "helperd"));
    let n = fire_retry_secs(cfg);
    let log = ">>\"$D/fire.log\" 2>&1";
    [
        format!("if [ -e \"$D/{HELPERD_UNLOADED}\" ]; then"),
        format!("  note \"{l}: retrying the bootstrap every {n} s; this dead-man job stays loaded until helperd is loaded\""),
        format!("  until {lc} print {job} >/dev/null 2>&1 || {lc} bootstrap system {p} {log}; do sleep {n}; done"),
        format!("  rm -f \"$D/{HELPERD_UNLOADED}\""),
        "  : > \"$D/reloaded-helperd\"".to_string(),
        format!("  note \"{l}: loaded again on a retry\""),
        "fi".to_string(),
    ]
    .iter()
    .map(|x| format!("{x}\n"))
    .collect()
}

/// The fire script's block for one of supd, web and helperd. When the switch rewrote its plist (the saved copy is in
/// the plist backup when the script runs: the plists are applied after the dead-man is armed), put the copy back and
/// load it (`fire_reload`), then `reloaded-<name>` tells helperd; `kickstart` does not reread a plist, so the old
/// program would otherwise start with the new release's arguments (an older `bold-sup` exits on an unknown flag, and
/// a helperd that cannot start leaves nobody to finish the rollback; 2026-12-14 review). Else `kickstart -k`.
fn render_fire_daemon(cfg: &Config, txn: &str, d: &str) -> String {
    fire_reload(cfg, txn, d, "", true)
}

/// How long the fire script waits for a booted-out job to leave launchd before it bootstraps the restored plist.
pub const FIRE_GONE_WAIT_S: u32 = 30;

/// One daemon's reload in the fire script (2026-12-14 review r2, findings 1, 2 and 10; review r3, O-R4 / Astra #13 and
/// O-R1), indented by `ind`:
/// - a saved copy in the backup means the switch rewrote this plist. Then the old program is never started under the
///   release's plist (its arguments may not suit it: an older `bold-sup` exits on an unknown flag, and a helperd that
///   cannot start leaves nobody to finish the rollback). The copy must be non-empty and pass `plutil -lint`, and `cp`,
///   `chmod` and `mv` must put it in place; else the job is left as it is (no `kickstart`), with a note;
/// - after `bootout` it waits (up to `FIRE_GONE_WAIT_S`) until `launchctl print` no longer finds the job, then
///   bootstraps with retries, and `reloaded-<name>` tells helperd. A bootstrap that still fails leaves the job NOT
///   loaded, with a loud note. It no longer falls back to the release's plist (`.plist.cur`), which loaded the new
///   release's arguments against the old program;
/// - no saved copy (the plist did not change): a job launchd does not have is loaded from its installed plist
///   (2026-12-22: `kickstart` cannot start it, and the rollback stayed open); else `kickstart -k`, unless the job already runs a program in the old release
///   (`on_old`: launchd's pid, then `lsof -d txt`), so a fire after the rollback put it back does not bounce it. helperd
///   is always kickstarted: its start is what finishes the rollback.
///
/// Every refusal writes a `fire: ` line to `fire.log` (and to the system log; helperd copies the lines into the
/// journal, step `fire-notes`) and, when `strict`, makes the outcome `partial`.
fn fire_reload(cfg: &Config, txn: &str, d: &str, ind: &str, strict: bool) -> String {
    let lc = deadman::q(&cfg.launchctl);
    let plutil = deadman::q(&cfg.plutil);
    let l = crate::plists::label(d);
    let job = deadman::sh_quote(&format!("system/{l}"));
    let p = deadman::q(&crate::plists::path(cfg, d));
    let saved = deadman::q(&crate::plists::backup_dir(cfg, txn).join(format!("{l}.plist")));
    let bad = if strict { "ok=0; " } else { "" };
    let kick_fail = if strict { "ok=0" } else { "true" };
    let log = ">>\"$D/fire.log\" 2>&1";
    let as_is = "left the job as it is, not restarted under the release's plist";
    // helperd only: the tail keeps retrying (`render_fire_helperd_retry`), so the fire never leaves it unloaded.
    let unloaded = if d == "helperd" {
        format!(": > \"$D/{HELPERD_UNLOADED}\"; ")
    } else {
        String::new()
    };
    // 113 is launchd's "not found"; another error says nothing about the job.
    let gone = crate::probe::NOT_FOUND;
    let start = format!(
        "{lc} print {job} >/dev/null 2>&1; if [ $? -ne {gone} ]; then {lc} kickstart -k {job} {log} || {kick_fail}; \
         elif {lc} bootstrap system {p} {log}; then note \"{l}: was not loaded; loaded from its installed plist\"; \
         else {bad}{unloaded}note \"{l}: NOT LOADED: its installed plist did not load (launchctl bootstrap system {p})\"; fi"
    );
    let kick = if d == "helperd" {
        format!("  {start}")
    } else {
        format!(
            "  if on_old {job}; then echo \"{l}: already runs from the old release\" {log}; else {start}; fi"
        )
    };
    let lines = [
        format!("if [ -e {saved} ]; then"),
        format!("  if [ -s {saved} ] && {plutil} -lint {saved} {log}; then"),
        format!("    rm -f {p}.dm"),
        format!("    if cp {saved} {p}.dm && chmod 644 {p}.dm && mv -f {p}.dm {p}; then"),
        format!("      {lc} bootout {job} {log}"),
        "      w=0".to_string(),
        format!("      while {lc} print {job} >/dev/null 2>&1; do w=$((w + 1)); [ \"$w\" -ge {FIRE_GONE_WAIT_S} ] && break; sleep 1; done"),
        "      n=0".to_string(),
        format!("      until {lc} bootstrap system {p} {log}; do n=$((n + 1)); [ \"$n\" -ge 5 ] && break; sleep 1; done"),
        "      if [ \"$n\" -lt 5 ]; then".to_string(),
        format!("        : > \"$D/reloaded-{d}\""),
        "      else".to_string(),
        format!("        {bad}{unloaded}note \"{l}: NOT LOADED: the saved plist did not load (launchctl bootstrap system {p}); the release's plist was not loaded against the old release\""),
        "      fi".to_string(),
        "    else".to_string(),
        format!("      rm -f {p}.dm"),
        format!("      {bad}note \"{l}: the saved plist could not be put back: {as_is}\""),
        "    fi".to_string(),
        "  else".to_string(),
        format!("    {bad}note \"{l}: the saved plist is empty or does not lint: {as_is}\""),
        "  fi".to_string(),
        "else".to_string(),
        kick,
        "fi".to_string(),
    ];
    lines.iter().map(|x| format!("{ind}{x}\n")).collect()
}

/// The fire script's `on_old <job>`: true when launchd shows a pid for the job and `lsof -d txt` resolves its program
/// inside the old release (`$L/$OLD/`). No pid, no lsof, or no answer: false (the job gets its `kickstart -k`).
fn on_old_fn(cfg: &Config, old_target: &str) -> String {
    let lc = deadman::q(&cfg.launchctl);
    let lsof = deadman::q(&cfg.lsof);
    let old = deadman::sh_quote(old_target);
    format!(
        "OLD={old}\n\
         on_old() {{ p=$({lc} print \"$1\" 2>/dev/null | sed -n 's/^[[:space:]]*pid = \\([0-9][0-9]*\\).*/\\1/p' | head -n 1); \
         [ -n \"$p\" ] || return 1; \
         x=$({lsof} -w -a -p \"$p\" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | head -n 1); \
         case \"$x\" in \"$L/$OLD\"/*) return 0 ;; esac; return 1; }}\n"
    )
}

/// The fire script's `note`: a `fire: ` line in `fire.log` (helperd copies those into the journal) and, outside
/// tests, the system log, so a job left unloaded is never silent.
fn fire_note_fn(cfg: &Config) -> String {
    let sys = if cfg.test_mode {
        ""
    } else {
        " logger -t boldos-deadman \"$*\" 2>/dev/null;"
    };
    format!("note() {{ echo \"fire: $*\" >> \"$D/fire.log\";{sys} :; }}\n")
}

/// `<deadman>/moved`: the daemons the switch restarted, one per line, written before the first restart.
pub const MOVED: &str = "moved";

/// `<deadman>/reloaded-<name>`: the fire script put this daemon's saved plist back and loaded it, so helperd's
/// rollback does not load it a second time.
pub fn script_reloaded(cfg: &Config, txn: &str, name: &str) -> PathBuf {
    deadman_dir(cfg, txn).join(format!("reloaded-{name}"))
}

/// The fire script's lifeboat block. The lifeboat is the last-resort killer, so the fire touches it at most once
/// and only when the switch moved it (`<deadman>/moved`, read at fire time):
/// - the switch CREATED its plist (a box from before 0.1.17: the `.created` marker in the plist backup,
///   `plists.rs`): the old release has no binary for it, so boot the job out and remove the plist, or launchd
///   respawns a missing program forever (KeepAlive);
/// - the switch rewrote or removed its plist (the saved copy in the backup): put the copy back and load it
///   (`bootout`, `bootstrap`; `kickstart` does not reread a plist), then `reloaded-lifeboat` tells helperd;
/// - else `kickstart -k` it.
///
/// Then, if launchd shows no pid (the job sits in its `ThrottleInterval`), the script waits that out once and sends
/// a plain `kickstart` (never `-k`, which would kill a lifeboat that came up in the meantime). The lifeboat is not
/// on every box, so a failed kickstart is not a failed fire. The marker files are looked for when the script runs,
/// as the plists are applied after the dead-man is armed.
pub fn render_fire_lifeboat(cfg: &Config, txn: &str) -> String {
    let lb_label = crate::plists::label("lifeboat");
    let backup = crate::plists::backup_dir(cfg, txn);
    let lc = deadman::q(&cfg.launchctl);
    let job = deadman::sh_quote(&format!("system/{lb_label}"));
    let p = deadman::q(&crate::plists::path(cfg, "lifeboat"));
    let created = deadman::q(&backup.join(format!("{lb_label}.plist.created")));
    let wait = DEFAULT_THROTTLE.as_secs() + 1;
    let mut t = String::new();
    t.push_str(&format!("if [ -e {created} ]; then\n"));
    t.push_str(&format!(
        "  {lc} bootout {job} >>\"$D/fire.log\" 2>&1 || true\n"
    ));
    t.push_str(&format!("  rm -f {p} || ok=0\n"));
    t.push_str(&format!(
        "elif grep -qx lifeboat \"$D/{MOVED}\" 2>/dev/null; then\n"
    ));
    t.push_str(&fire_reload(cfg, txn, "lifeboat", "  ", false));
    t.push_str(&format!(
        "  if ! {lc} print {job} 2>/dev/null | grep -q 'pid = '; then\n"
    ));
    t.push_str(&format!("    sleep {wait}\n"));
    t.push_str(&format!(
        "    {lc} kickstart {job} >>\"$D/fire.log\" 2>&1 || true\n"
    ));
    t.push_str("  fi\n");
    t.push_str("fi\n");
    t
}

/// How long helperd waits for the fire's `script-outcome` after the dead-man claimed the switch, before it finishes the
/// rollback itself. It covers the fire's two tree blocks at their worst: each gives `bold-sup shutdown` up to
/// `FIRE_ROOT_SHUTDOWN_WAIT_S`, waits up to `FIRE_GONE_WAIT_S` for the job to go, then tries the bootstrap 5 times a
/// second apart. On top of them, the 60 s the rest of the fire had before the trees (the review of the apps tree,
/// 2026-12-21: a shorter wait let helperd's own reload race the fire's). The wait ends as soon as the outcome is there.
pub fn fire_outcome_wait() -> Duration {
    let tree = u64::from(FIRE_ROOT_SHUTDOWN_WAIT_S) + u64::from(FIRE_GONE_WAIT_S) + 5;
    Duration::from_secs(60 + 2 * tree)
}

/// Seconds the fire waits for `bold-sup shutdown` of the root tree before it goes on (the script has no `timeout`).
pub const FIRE_ROOT_SHUTDOWN_WAIT_S: u32 = 90;

/// The fire script's block for the root or the apps supervisor (`rootsup.rs`, `appsup.rs`), only when the switch moved it
/// (`<deadman>/moved`, read at fire time). A bootout or `kickstart` of the daemon leaves its rows running, and the
/// battery row holds charging off, so the block first does what `rootsup::stop_before_bootout` does:
/// - `bold-sup shutdown` with the tree's flags (the new release's binary, the one the daemon runs, else the
///   launcher), in the background and cut off after `FIRE_ROOT_SHUTDOWN_WAIT_S`, so a tree that does not answer cannot
///   hold up the rollback. The daemon exits 0 and KeepAlive starts it again from `current`, now the old release;
/// - then, for the root tree and when `root.json` has the battery row, `bold-power charge set on` (the launcher, else the
///   new release's copy), the last act whatever the shutdown said; a failure makes the outcome `partial`, with a note;
/// - then the daemon is put back as any other: a plist the switch created is booted out and removed (the old release
///   has no such tree), else `fire_reload`.
pub fn render_fire_tree(cfg: &Config, txn: &str, o: &Open, tree: Tree) -> String {
    let (name, daemon) = (tree.name(), tree.daemon());
    let lc = deadman::q(&cfg.launchctl);
    let label = crate::plists::label(daemon);
    let job = deadman::sh_quote(&format!("system/{label}"));
    let p = deadman::q(&crate::plists::path(cfg, daemon));
    let created =
        deadman::q(&crate::plists::backup_dir(cfg, txn).join(format!("{label}.plist.created")));
    let log = ">>\"$D/fire.log\" 2>&1";
    let flags = tree
        .client_args(cfg)
        .iter()
        .map(|a| deadman::sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let new_rel = |bin: &str| {
        if o.new_target.is_empty() {
            String::new()
        } else {
            format!(" \"$L\"/{}/bin/{bin}", deadman::sh_quote(&o.new_target))
        }
    };
    let mut t = format!(
        "if grep -qx {daemon} \"$D/{MOVED}\" 2>/dev/null; then\n  for b in{} \"$L/bin/bold-sup\"; do [ -x \"$b\" ] && break; done\n",
        new_rel("bold-sup")
    );
    t.push_str(&format!(
        "  if [ -x \"$b\" ]; then\n    \"$b\" shutdown --json {flags} {log} & sp=$!\n    w=0\n    while kill -0 $sp 2>/dev/null && [ \"$w\" -lt {FIRE_ROOT_SHUTDOWN_WAIT_S} ]; do w=$((w + 1)); sleep 1; done\n    if kill -0 $sp 2>/dev/null; then kill $sp 2>/dev/null; note \"{label}: the {name} tree did not confirm its shutdown in {FIRE_ROOT_SHUTDOWN_WAIT_S} s; going on\"; fi\n  else\n    note \"{label}: no bold-sup to shut the {name} tree down; going on\"\n  fi\n"
    ));
    if tree == Tree::Root {
        let reg = deadman::q(&tree.registry_path(cfg));
        t.push_str(&format!(
            "  if grep -q '\"battery\"' {reg} 2>/dev/null; then\n    pw=0\n    for b in \"$L/bin/bold-power\"{}; do [ -x \"$b\" ] && \"$b\" charge set on {log} && {{ pw=1; break; }}; done\n",
            new_rel("bold-power")
        ));
        t.push_str(&format!(
            "    [ \"$pw\" = 1 ] || {{ ok=0; note \"{label}: charging was NOT confirmed on (bold-power charge set on failed)\"; }}\n  fi\n"
        ));
    }
    t.push_str(&format!("  if [ -e {created} ]; then\n"));
    t.push_str(&format!("    {lc} bootout {job} {log} || true\n"));
    t.push_str(&format!("    rm -f {p} || ok=0\n  else\n"));
    t.push_str(&fire_reload(cfg, txn, daemon, "    ", false));
    t.push_str("  fi\nfi\n");
    t
}

fn disarm(cfg: &Config, txn: &str) -> String {
    let dir = deadman_dir(cfg, txn);
    let _ = deadman::claim(&dir, "helperd");
    let how = deadman::remove_job_as(cfg, &cfg.update_label);
    let _ = std::fs::remove_dir_all(&dir);
    how
}

// ── begin ───────────────────────────────────────────────────────────────────────────────────────

/// Gate, stage, arm, switch, restart helperd. Ok: the data of the answer (`outcome: switching`); the rest runs in
/// the new helperd (`resume`). A refusal before the flip changes nothing; a failure after it rolls back.
pub fn begin(
    ctx: &Ctx,
    host: &dyn Host,
    mode: Mode,
    to: Version,
    txn: &str,
) -> Result<Value, Refusal> {
    let cfg = &ctx.cfg;
    // The switch, its health checks and the dead-man restart `system/co.boldos.*` daemons. The workstation's
    // supervisor is a LaunchAgent in `gui/<owner>`, which none of them knows yet: refuse before anything moves.
    if cfg.profile != crate::Profile::Appliance {
        return Err(refusal(
            ExitCode::Internal,
            "profile",
            format!(
                "the update switch is built for the appliance profile only, not {} (docs/parts/profiles.md)",
                cfg.profile.name()
            ),
        ));
    }
    let internal = |why: String| refusal(ExitCode::Internal, "journal", why);
    deadman::mkdir_private(&journal_dir(cfg)).map_err(|e| internal(e.to_string()))?;
    let mut j = Journal::create(&journal_dir(cfg), txn, now_ms(), &cfg.boot)
        .map_err(|e| internal(e.to_string()))?;
    let mut o = Open {
        txn: txn.to_string(),
        path: j.path.clone(),
        ..Open::default()
    };
    match gate_and_arm(ctx, host, mode, to, &mut o, &mut j) {
        Ok(v) => Ok(v),
        // After the flip the rollback has run: it ended the journal itself, or left the switch open for a retry
        // (2026-12-14 review r2, Astra #6: an `end refused` here closed a failed rollback for good).
        Err((r, After::RolledBack)) => Err(r),
        Err((r, after)) => {
            if after == After::Armed {
                disarm(cfg, txn);
            }
            jot(
                ctx,
                &mut j,
                &mut o,
                "end",
                "refused",
                obj(vec![("check", s(r.check)), ("why", s(&r.why))]),
            );
            Err(r)
        }
    }
}

/// Where a failed `gate_and_arm` left things, so `begin` knows what is still its job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum After {
    /// Before the dead-man: nothing to undo.
    Nothing,
    /// The dead-man is armed, the links have not moved: disarm.
    Armed,
    /// The links moved and the rollback ran (it ends the journal, or leaves it open when it did not finish).
    RolledBack,
}

/// The daemons a switch between these releases restarts, in this order. `plists`: the short names whose plist it
/// rewrites, creates or removes.
fn moved_daemons(
    cfg: &Config,
    old_target: &str,
    new_target: &str,
    plists: &[String],
) -> Vec<String> {
    let sup = s6_changed(cfg, old_target, new_target)
        || !same_program(cfg, old_target, new_target, Path::new("bin/bold-sup"));
    let plist = |d: &str| plists.iter().any(|n| n == d);
    let installed = |d: &str| crate::plists::path(cfg, d).exists();
    let mut daemons = Vec::new();
    if sup || plist("supd") {
        daemons.push("supd".to_string());
    }
    daemons.push("web".to_string());
    // The root supervisor (`rootsup.rs`): loaded when its plist was created or rewritten; restarted (never drained: a new
    // daemon adopts the live s6-supervise of its rows) when the supervisor program or the s6 binaries changed. Only
    // where it is installed.
    if plist("rootsupd")
        || (installed("rootsupd") && (sup || root_rows_changed(cfg, old_target, new_target)))
    {
        daemons.push("rootsupd".to_string());
    }
    // The apps tree (`appsup.rs`): the same rule. A new daemon adopts the live s6-supervise of its rows. A row of an app
    // restarts with the app's own upgrade, not with BoldOS's.
    if plist("appsupd") || (installed("appsupd") && sup) {
        daemons.push("appsupd".to_string());
    }
    // The lifeboat: loaded when its plist was created or rewritten, restarted when the new release carries another
    // program (`same_program`: the unsigned digests, as for a row; the signed bytes differ on every build, so a byte
    // compare restarted the last-resort killer on every update and again on every rollback).
    let lb_rel = Path::new("bin/bold-lifeboat");
    if plist("lifeboat")
        || (installed("lifeboat")
            && cfg.boldos_root.join(new_target).join(lb_rel).is_file()
            && !same_program(cfg, old_target, new_target, lb_rel))
    {
        daemons.push("lifeboat".to_string());
    }
    daemons
}

fn gate_and_arm(
    ctx: &Ctx,
    host: &dyn Host,
    mode: Mode,
    to: Version,
    o: &mut Open,
    j: &mut Journal,
) -> Result<Value, (Refusal, After)> {
    let cfg = &ctx.cfg;
    let txn = &o.txn.clone();
    let no = |exit, check, why: String| Err((refusal(exit, check, why), After::Nothing));
    let jerr = |e: String| (refusal(ExitCode::Internal, "journal", e), After::Nothing);
    // gate
    let Some(from) = installed(cfg) else {
        return no(ExitCode::Internal, "current", "no current release".into());
    };
    if mode == Mode::Update && to <= from {
        return no(
            ExitCode::RefusedByPolicy,
            "version",
            format!("{to} is not higher than the installed {from}"),
        );
    }
    if mode == Mode::Update && bad_versions(cfg).contains(&to) {
        return no(
            ExitCode::RefusedByPolicy,
            "bad_release",
            format!("{to} is marked bad on this Mac"),
        );
    }
    if to == from {
        return no(
            ExitCode::StateConflict,
            "version",
            format!("{to} is already current"),
        );
    }
    if !release_present(cfg, to) {
        return no(
            ExitCode::Internal,
            "staged",
            format!("releases/{to} is not on disk with a matching VERSION"),
        );
    }
    // The reader gate (`rowsandbox::gate`): a release whose helper cannot read a sandboxed run would refuse every
    // registry rebuild (and `model pull`) after the switch. helperd writes one only while the rollback release reads
    // it, so this refuses only a hand-made state, or a release built without `share/`. A fragment or a mark that cannot
    // be read refuses too: the answer is not known.
    let target = format!("releases/{to}");
    let refuse = match crate::rowsandbox::any_wrapped(cfg) {
        Err(e) => Some(format!(
            "whether a row runs in a profile is not known ({e})"
        )),
        Ok(false) => None,
        Ok(true) => match crate::rowsandbox::reads_wrapped(cfg, &target) {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "{target} has no {}: its helper cannot read the sandboxed rows this Mac runs",
                crate::rowsandbox::READER_MARK
            )),
            Err(e) => Some(format!(
                "whether {target} reads a sandboxed row is not known ({e})"
            )),
        },
    };
    if let Some(why) = refuse {
        return no(ExitCode::RefusedByPolicy, "sandbox", why);
    }
    // The apps-tree gate (step 3b): while an app runs as its own pool user, a release whose helper does not know the
    // apps tree would put its rows back in the main tree as _boldsvc, on data it cannot read. A rollback to it would
    // leave the app down, so it is refused until the app is moved back or removed.
    let moved = crate::apptree::moved_ids(cfg);
    if !moved.is_empty() {
        let why = match crate::rowsandbox::has_mark(cfg, &target, crate::apptree::APPS_MARK) {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "{target} has no {}: its helper cannot run {} as {} own user",
                crate::apptree::APPS_MARK,
                moved.join(", "),
                if moved.len() == 1 { "its" } else { "their" }
            )),
            Err(e) => Some(format!(
                "whether {target} runs an app in the apps tree is not known ({e})"
            )),
        };
        if let Some(why) = why {
            return no(ExitCode::RefusedByPolicy, "apps_tree", why);
        }
    }
    let Some(team) = team_pin(cfg) else {
        return no(
            ExitCode::RefusedByPolicy,
            "no_anchor",
            "no pinned Team ID in anchor/team_id".into(),
        );
    };
    let exe = releases(cfg).join(to.to_string()).join("bin/bold-helperd");
    if let Err(f) = component::check_signature(cfg, &exe, &team) {
        return no(ExitCode::RefusedByPolicy, f.check, f.why);
    }
    if cfg.launchctl.as_os_str().is_empty() {
        return no(
            ExitCode::Internal,
            "no_deadman",
            "no launchctl, so no dead-man: the switch refuses (fail closed)".into(),
        );
    }
    let gate = obj(vec![
        ("mode", s(mode.name())),
        ("from", s(&from.to_string())),
        ("to", s(&to.to_string())),
        ("team_id", s(&team)),
    ]);
    step(ctx, j, o, "gate", "ok", gate).map_err(jerr)?;
    // staged
    let old_target = target_of(cfg, "current").unwrap_or_default();
    let new_target = format!("releases/{to}");
    let prev_before = target_of(cfg, "previous");
    let staged = obj(vec![
        ("old_target", s(&old_target)),
        ("new_target", s(&new_target)),
        ("prev_before", json::opt_s(&prev_before)),
    ]);
    step(ctx, j, o, "staged", "ok", staged).map_err(jerr)?;
    // Every job this switch restarts must be in launchd (2026-12-22: web had left it, `kickstart` could start it neither
    // for the switch nor for the rollback, and the switch stayed open and shut every later update out). A missing one is
    // loaded; one that cannot be loaded refuses here, before anything moves.
    let mut loaded_now = Vec::new();
    for d in moved_daemons(
        cfg,
        &old_target,
        &new_target,
        &crate::plists::would_change(cfg, &new_target),
    ) {
        // The switch creates this one's plist: there is nothing to load yet.
        if crate::plists::CREATABLE.contains(&d.as_str()) && !crate::plists::path(cfg, &d).exists()
        {
            continue;
        }
        match host.ensure_loaded(&d) {
            Ok(false) => {}
            Ok(true) => loaded_now.push(d),
            Err(e) => {
                let l = crate::plists::label(&d);
                let why = format!(
                    "{l} is not loaded in launchd and cannot be loaded ({e}); nothing was changed. \
                     Run sudo launchctl enable system/{l}, then try again"
                );
                return no(ExitCode::Internal, "job_not_loaded", why);
            }
        }
    }
    if !loaded_now.is_empty() {
        let names = arr(loaded_now.iter().map(|d| s(d)).collect());
        step(ctx, j, o, "load-jobs", "ok", obj(vec![("loaded", names)])).map_err(jerr)?;
        // launchd has just started it: a restart inside its throttle would time out and fail the switch.
        let wait = loaded_now.iter().map(|d| window_of(cfg, d)).max();
        if !cfg.test_mode {
            std::thread::sleep(wait.unwrap_or_default());
        }
        // One look, with no second wait: a program that cannot start would fail the switch after the links moved.
        if let Some(d) = loaded_now.iter().find(|d| host.daemon(d).is_none()) {
            let l = crate::plists::label(d);
            let why = format!(
                "{l} was not loaded in launchd; it is loaded now but does not run; nothing else was changed. \
                 See launchctl print system/{l}"
            );
            return no(ExitCode::Internal, "job_not_running", why);
        }
    }
    // The module and app lines red before anything moves: the owner's state, not the release's. Taken before the dead-man is
    // armed, so the module verifies do not use its deadline. Journaled in `switch begin`, so the new helperd has it.
    let red_before: Vec<Value> = host
        .verify_modules()
        .iter()
        .chain(&host.verify_apps())
        .filter(|l| l.failed())
        .map(|l| {
            obj(vec![
                ("module", s(&l.module)),
                ("check", s(&l.check)),
                ("got", s(&l.got)),
            ])
        })
        .collect();
    let root_rows: Vec<Value> = host
        .verify_root_rows()
        .iter()
        .filter(|l| l.ok)
        .filter_map(|l| l.check.strip_prefix(ROOT_ROW).map(s))
        .collect();
    // arm
    let dm = deadman_dir(cfg, txn);
    let made = deadman::mkdir_private(&dm)
        .and_then(|()| set_deadline(cfg, txn, cfg.update_return + cfg.update_health));
    let deadline = made.map_err(|e| {
        (
            refusal(ExitCode::Internal, "deadman", e.to_string()),
            After::Nothing,
        )
    })?;
    step(
        ctx,
        j,
        o,
        "arm",
        "begin",
        obj(vec![("deadline", ni(deadline))]),
    )
    .map_err(jerr)?;
    let script = render_fire(cfg, txn, o, mode == Mode::Update);
    let plist = deadman::render_plist(
        &cfg.update_label,
        &cfg.sh,
        &dm.join("fire.sh"),
        &dm.join("launchd.log"),
    );
    if let Err(e) = deadman::install_as(cfg, &cfg.update_label, &dm, &script, &plist) {
        let _ = std::fs::remove_dir_all(&dm);
        return no(ExitCode::Internal, "deadman", e);
    }
    let armed = |e: String| (refusal(ExitCode::Internal, "journal", e), After::Armed);
    step(
        ctx,
        j,
        o,
        "arm",
        "ok",
        obj(vec![("label", s(&cfg.update_label))]),
    )
    .map_err(armed)?;
    // switch: what runs now, then the flip
    let rows: Vec<Row> = host
        .rows()
        .map_err(|e| (refusal(ExitCode::Internal, "supervisor", e), After::Armed))?
        .into_iter()
        .map(awake)
        .collect();
    let (me, web, supd) = (host.me(), host.daemon("web"), host.daemon("supd"));
    let row_list = rows
        .iter()
        .map(|r| {
            obj(vec![
                ("id", s(&r.id)),
                ("pid", r.pid.map_or(Value::Null, |p| ni(i64::from(p)))),
                ("exe", json::opt_s(&r.exe)),
            ])
        })
        .collect();
    let begin = obj(vec![
        ("me", proc_json(&Some(me))),
        ("web", proc_json(&web)),
        ("supd", proc_json(&supd)),
        ("rows", arr(row_list)),
        ("root_rows", arr(root_rows)),
        ("red_before", arr(red_before)),
    ]);
    hold_retry(cfg, &to.to_string());
    step(ctx, j, o, "switch", "begin", begin).map_err(armed)?;
    let flipped = flip(cfg, "previous", Some(&old_target))
        .and_then(|()| flip(cfg, "current", Some(&new_target)));
    let mut restarted = Vec::new();
    let mut daemons = Vec::new();
    let mut s6 = false;
    let mut failure = flipped.err().map(|e| format!("flip: {e}"));
    if failure.is_none() {
        // Refresh the stable launchers (`launchers.rs`). Not part of the health or the rollback: the launcher is
        // version independent, so a rolled-back release keeps the new one. A failure is reported and goes on.
        let l = crate::launchers::refresh(cfg, &new_target);
        if !l.no_source {
            let detail = obj(vec![
                ("replaced", arr(l.replaced.iter().map(|n| s(n)).collect())),
                (
                    "refused",
                    arr(l
                        .refused
                        .iter()
                        .map(|(n, w)| s(&format!("{n}: {w}")))
                        .collect()),
                ),
            ]);
            jot(
                ctx,
                j,
                o,
                "launchers",
                if l.clean() { "ok" } else { "fail" },
                detail,
            );
        }
    }
    if failure.is_none() {
        // The daemons' plists (`plists.rs`): a launchd key the release changed. Unlike a launcher this is part
        // of the rollback: the old bytes are saved first and a failure here rolls the update back.
        let p = crate::plists::apply(cfg, &new_target, &crate::plists::backup_dir(cfg, txn));
        if !p.no_source {
            let detail = obj(vec![
                ("changed", arr(p.changed.iter().map(|n| s(n)).collect())),
                (
                    "refused",
                    arr(p
                        .refused
                        .iter()
                        .map(|(n, w)| s(&format!("{n}: {w}")))
                        .collect()),
                ),
            ]);
            jot(
                ctx,
                j,
                o,
                "plists",
                if p.clean() { "ok" } else { "fail" },
                detail,
            );
            if !p.clean() {
                failure = Some(format!(
                    "plists: {}",
                    p.refused
                        .iter()
                        .map(|(n, w)| format!("{n}: {w}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }
        }
        // Also when the release has no renderer, and the line above was not written.
        o.plists = p.changed;
        // A lifeboat plist the switch created (a box from before 0.1.17) needs its rules file before the job
        // loads: dry run, scoped to _boldsvc, as postinstall writes it.
        if failure.is_none()
            && o.plists.iter().any(|n| n == "lifeboat")
            && crate::plists::path(cfg, "lifeboat").exists()
        {
            match crate::lifeboat::ensure_rules(cfg) {
                Ok(wrote) => jot(
                    ctx,
                    j,
                    o,
                    "lifeboat-rules",
                    "ok",
                    obj(vec![("written", b(wrote))]),
                ),
                Err(e) => failure = Some(format!("lifeboat rules: {e}")),
            }
        }
    }
    let mut planned_rows = changed_rows(cfg, &rows, &old_target, &new_target);
    let launchers = vm_launcher_rows(cfg);
    planned_rows.retain(|id| !launchers.contains(id));
    if failure.is_none() {
        s6 = s6_changed(cfg, &old_target, &new_target);
        daemons = moved_daemons(cfg, &old_target, &new_target, &o.plists);
        if o.plists.iter().any(|n| n == "rootsupd") {
            if let Err(e) = Tree::Root.ensure_layout(cfg) {
                failure = Some(format!("root supervisor folders: {e}"));
            }
        }
        if o.plists.iter().any(|n| n == "appsupd") {
            if let Err(e) = Tree::Apps.ensure_layout(cfg) {
                failure = Some(format!("apps supervisor folders: {e}"));
            }
        }
        // The fire script reads this list at fire time (it is rendered before the switch decides): it restarts the
        // lifeboat only when the switch moved it. Written before the first restart, so a crash cannot lose it.
        if let Err(e) = store::write_text(
            &deadman_dir(cfg, txn).join(MOVED),
            &daemons.iter().map(|d| format!("{d}\n")).collect::<String>(),
            0o600,
        ) {
            failure = Some(format!("dead-man moved list: {e}"));
        }
        // The plan, journaled before the first restart (2026-12-14 review r3, Astra #14): a crash between the restarts
        // and `switch ok` left the rollback with no inventory (only `switch ok` and `switch fail` carried it), so the
        // rows and daemons already moved stayed on the new release. `parse_open` reads this line; the later ones win.
        if failure.is_none() {
            let plan = obj(vec![
                ("daemons", arr(daemons.iter().map(|d| s(d)).collect())),
                ("rows", arr(planned_rows.iter().map(|r| s(r)).collect())),
                ("s6_changed", b(s6)),
            ]);
            if let Err(e) = step(ctx, j, o, "restarts", "begin", plan) {
                failure = Some(format!("journal: {e}"));
            }
        }
        let to_restart = if failure.is_none() {
            daemons.clone()
        } else {
            Vec::new()
        };
        for d in to_restart {
            let reload = o.plists.contains(&d);
            let r = if d == "supd" && s6 {
                host.restart_supervisor_clean(reload)
            } else if reload {
                host.reload_daemon(&d)
            } else {
                host.restart_daemon(&d)
            };
            if let Err(e) = r {
                failure = Some(format!("restart {d}: {e}"));
                break;
            }
        }
    }
    let mut kept_stopped: Vec<String> = Vec::new();
    if failure.is_none() {
        for id in planned_rows {
            // Listed before the command: a restart that fails half way is still put back by the rollback.
            restarted.push(id.clone());
            match host.restart_row(&id) {
                Ok(RowRestart::Restarted) => {}
                // A person stopped it: no new process to wait for in health, nothing to put back. Only when the
                // supervisor shows it with no process (2026-12-14 review r4, Astra #5: a stop that failed left the
                // old process running, and taking it out of `restarted` took it out of the release check, so a mixed
                // release could commit). A live one is a machinery failure: roll back, mark nothing.
                Ok(RowRestart::Skipped) if verified_stopped(host, &id) => {
                    restarted.pop();
                    kept_stopped.push(id);
                }
                Ok(RowRestart::Skipped) => {
                    failure = Some(format!(
                        "restart row {id}: the supervisor marks it stopped by a person, but its process still runs"
                    ));
                    break;
                }
                Err(e) => {
                    failure = Some(format!("restart row {id}: {e}"));
                    break;
                }
            }
        }
    }
    let done = obj(vec![
        ("restarted", arr(restarted.iter().map(|r| s(r)).collect())),
        (
            "kept_stopped",
            arr(kept_stopped.iter().map(|r| s(r)).collect()),
        ),
        ("daemons", arr(daemons.iter().map(|d| s(d)).collect())),
        ("s6_changed", b(s6)),
    ]);
    // After the flip a journal line that cannot be written is a failure like any other: roll back, never the
    // pre-flip `end refused` with the dead-man disarmed (2026-12-14 review r2, Astra #7: a full disk at `switch ok`
    // left a new `current`, an old helperd and a mix of services, with no dead-man).
    if failure.is_none() {
        if let Err(e) = step(ctx, j, o, "switch", "ok", done.clone()) {
            failure = Some(format!("journal: {e}"));
        }
    }
    let reload_me = o.plists.iter().any(|n| n == "helperd");
    if failure.is_none() {
        if let Err(e) = step(
            ctx,
            j,
            o,
            "restart",
            "begin",
            obj(vec![
                ("who", s("helperd")),
                ("phase", s("switch")),
                ("reload", b(reload_me)),
            ]),
        ) {
            failure = Some(format!("journal: {e}"));
        }
    }
    if let Some(why) = failure {
        // A machinery failure: flip back and restart what moved, without marking the version bad.
        jot(
            ctx,
            j,
            o,
            "switch",
            "fail",
            obj(vec![("why", s(&why)), ("partial", done)]),
        );
        let how = rollback(ctx, host, o, j, &why, false, "helperd");
        let said = match how {
            End::RolledBack => format!("{why}; rolled back"),
            _ => format!(
                "{why}; the rollback did not finish ({}): the switch stays open, helperd tries again at its next \
                 start and verify is red (update.state)",
                how.as_str()
            ),
        };
        return Err((
            refusal(ExitCode::Internal, "switch", said),
            After::RolledBack,
        ));
    }
    if reload_me {
        host.reload_me();
    } else {
        host.restart_me();
    }
    Ok(obj(vec![
        ("outcome", s("switching")),
        ("txn", s(txn)),
        ("from", s(&from.to_string())),
        ("to", s(&to.to_string())),
        ("restarted", arr(restarted.iter().map(|r| s(r)).collect())),
    ]))
}

// ── health ──────────────────────────────────────────────────────────────────────────────────────

/// What a health check saw.
pub struct Seen {
    pub me: Proc,
    pub web: Option<Proc>,
    /// The other daemons that the switch restarted, by their short names.
    pub moved: Vec<(String, Option<Proc>)>,
    pub rows: Result<Vec<Row>, String>,
    pub verify: Vec<VerifyLine>,
    /// The rows a person stopped during this switch (`operator.jsonl`).
    pub requested: Vec<String>,
}

/// The requested stops health accepts: a recorded row the supervisor reads exactly `stopped`. A recorded row
/// that reads `failed`, `held`, `blocked`, `running` or is absent is not excused, and nothing is when the
/// supervisor does not answer. `Host::rows` has the main tree's rows only (the switch restarts no other); the state of a
/// row of the apps tree is what its verify line read.
pub fn excused(seen: &Seen) -> Vec<String> {
    let Ok(rows) = &seen.rows else {
        return Vec::new();
    };
    seen.requested
        .iter()
        .filter(|id| match rows.iter().find(|r| &r.id == *id) {
            Some(r) => r.state.as_deref() == Some("stopped"),
            None => seen.verify.iter().any(|l| reads_stopped(l, id)),
        })
        .cloned()
        .collect()
}

/// The check of a root row's verify line, before its id (`rootsup::verify_lines`).
const ROOT_ROW: &str = "root.row.";

/// The verify line of the app row `id`, reading `stopped`.
fn reads_stopped(l: &VerifyLine, id: &str) -> bool {
    l.module == "apps" && l.check == format!("row.{id}") && l.got == "stopped"
}

/// Every reason the new release is not healthy (empty: healthy). `first` (health-1) also requires a new pid
/// for each restarted process; health-2 only requires that they still run from the new path.
///
/// A row in `excused` (a person stopped it during the switch and it reads `stopped`) drops its own lines: the
/// `row <id>` process check, `verify apps.row.<id>` reading `stopped` and `verify *.canary.<id>`. Every other
/// line still counts.
pub fn problems(cfg: &Config, o: &Open, seen: &Seen, first: bool) -> Vec<String> {
    let new = &o.new_target;
    let ex = excused(seen);
    let mut p = Vec::new();
    let mut proc_check = |name: &str, got: Option<&Proc>, old: Option<u32>| match got {
        None => p.push(format!("{name} is not running")),
        Some(g) if !under(cfg, &g.exe, new) => {
            p.push(format!("{name} runs {}, not from {new}", g.exe))
        }
        Some(g) if first && old == Some(g.pid) => {
            p.push(format!("{name} kept its old pid {}", g.pid))
        }
        Some(_) => {}
    };
    proc_check("helperd", Some(&seen.me), o.old_me);
    proc_check("web", seen.web.as_ref(), o.old_web);
    for (d, got) in &seen.moved {
        // The journal has no old pid for the others: the path tells the release.
        let old = o.old_supd.filter(|_| d == "supd");
        proc_check(d, got.as_ref(), old);
    }
    let timers = timer_rows(cfg);
    match &seen.rows {
        Err(e) => {
            if !o.restarted.is_empty() {
                p.push(format!("the supervisor does not answer: {e}"));
            }
        }
        Ok(rows) => {
            // A `boldos vm run` row is the app's VM once it execs, never a program of the release. An older release
            // plans it for a restart (it read the row in the instant before the exec), so health skips it here too:
            // the new release judges the switch, whichever release planned it (m6, 2026-12-18: 0.1.68 -> 0.1.71).
            // A timer's program ended by itself meanwhile: that is no fault either.
            let launchers = vm_launcher_rows(cfg);
            for id in o
                .restarted
                .iter()
                .filter(|id| !ex.contains(id) && !launchers.contains(id) && !timers.contains(id))
            {
                let old = o.rows.iter().find(|r| &r.id == id).and_then(|r| r.pid);
                let got = rows.iter().find(|r| &r.id == id);
                let got = got.and_then(|r| {
                    Some(Proc {
                        pid: r.pid?,
                        exe: r.exe.clone().unwrap_or_default(),
                    })
                });
                proc_check(&format!("row {id}"), got.as_ref(), old);
            }
        }
    }
    let excused_line = |l: &VerifyLine| {
        ex.iter()
            .any(|id| reads_stopped(l, id) || l.check == format!("canary.{id}"))
    };
    for l in seen.verify.iter().filter(|l| {
        l.failed()
            && !excused_line(l)
            && !already_red(o, l)
            && !timer_gave_up(&timers, l)
            && !down_before(o, l)
    }) {
        let held = if l.got == "waiting" && l.detail.starts_with("load gate:") {
            HELD_BY_GATE
        } else {
            ""
        };
        p.push(format!(
            "verify {}.{}: want {} got {}{held}",
            l.module, l.check, l.want, l.got
        ));
    }
    p
}

/// After a problem's `got waiting`: the load gate holds the row. Other reasons to wait are not an excuse (`fault_outside`).
const HELD_BY_GATE: &str = " (load gate)";

/// A line the update owns: a row (`apps`), a canary, the exposure audit, the update's own lines (launchers, plists,
/// the switch state) and the survival lines. Health always counts these, red before or not.
fn update_owned(l: &VerifyLine) -> bool {
    matches!(l.module.as_str(), "apps" | "expose" | "update" | "survive")
        || l.check.starts_with("canary.")
}

/// The line was red before the switch: the same module and check is in the switch's `red_before` snapshot, and the
/// update does not own it. Its `got` may differ now: the owner moved the setting away from `want` before the switch,
/// and the update does not change module settings, so another wrong value is still the owner's. A line that turns
/// red only after the switch still counts. With no snapshot (a journal from an older release) nothing is excused:
/// health then fails on every red line, the old rule.
pub fn already_red(o: &Open, l: &VerifyLine) -> bool {
    let Some(before) = &o.red_before else {
        return false;
    };
    !update_owned(l)
        && before
            .iter()
            .any(|b| b.module == l.module && b.check == l.check)
}

/// The red lines health did not count: red before the switch, a timer job that gave up, or a row that was down
/// before. They stay red in `verify`; the switch record names them as information, never as a reason.
pub fn already_red_lines(cfg: &Config, o: &Open, seen: &Seen) -> Vec<String> {
    let timers = timer_rows(cfg);
    seen.verify
        .iter()
        .filter(|l| l.failed())
        .filter_map(|l| {
            let why = if already_red(o, l) {
                "already red before the switch"
            } else if timer_gave_up(&timers, l) {
                "a timer job, not counted"
            } else if down_before(o, l) {
                "not running before the switch"
            } else {
                return None;
            };
            Some(format!(
                "verify {}.{}: want {} got {} ({why})",
                l.module, l.check, l.want, l.got
            ))
        })
        .collect()
}

/// Health failed for a reason outside the release: only app rows are red, or root rows that only wait for their first
/// start (the load gate of a busy Mac), or only verify lines are red while the feed's server does not answer. The switch still goes back, but the version is not marked bad: `retry_at` tries it
/// again. A program of the release that does not run, a supervisor that does not answer or does not know a row, or a red
/// module line with the network up, is the release's.
fn fault_outside(host: &dyn Host, p: &[String]) -> Option<&'static str> {
    if p.iter()
        .any(|x| x.contains(" got no_supervisor") || x.contains(" got absent"))
    {
        return None;
    }
    let app = |x: &String| {
        [
            "verify apps.row.",
            "verify apps.session_agent.",
            "verify survive.canary.",
        ]
        .iter()
        .any(|p| x.starts_with(p))
    };
    let gated =
        |x: &String| x.starts_with("verify services.root.row.") && x.ends_with(HELD_BY_GATE);
    if p.iter().all(app) {
        Some("app")
    } else if p.iter().all(|x| app(x) || gated(x)) && host.just_started() {
        Some("load_gate")
    } else if p.iter().all(|x| x.starts_with("verify ")) && !host.online() {
        Some("no_network")
    } else {
        None
    }
}

// ── a release that went back for a reason outside it is tried again ──────────────────────────────

/// The pause before the automatic apply takes the version again, after the first, second ... try that went back.
/// After the last one it stops: `boldos update apply`, or a newer version.
const RETRY_PAUSES: [Duration; 4] = [
    Duration::from_secs(3600),
    Duration::from_secs(6 * 3600),
    Duration::from_secs(24 * 3600),
    Duration::from_secs(72 * 3600),
];

/// `<state>/update/retry.json` (root): `{version, tries, reason, next_ms}`. Written by the release that went back, read
/// by the one that runs afterwards. `next_ms` is null while a switch runs or when a person asked for the rollback.
fn retry_path(cfg: &Config) -> PathBuf {
    dir(cfg).join("retry.json")
}

fn write_retry(cfg: &Config, v: &str, tries: usize, reason: &str, next_ms: Option<i64>) {
    let doc = obj(vec![
        ("version", s(v)),
        ("tries", ni(tries as i64)),
        ("reason", s(reason)),
        ("next_ms", next_ms.map_or(Value::Null, ni)),
    ]);
    let _ = store::write_json(&retry_path(cfg), &doc, 0o600);
}

/// The record for `v`: `(tries, next_ms)`.
fn read_retry(cfg: &Config, v: &str) -> Option<(usize, Option<i64>)> {
    let d =
        store::read_json(&retry_path(cfg)).filter(|d| d.str_of("version").as_deref() == Some(v))?;
    let n = |k: &str| d.field(k).and_then(Value::as_i64);
    Some((n("tries")?.max(0) as usize, n("next_ms")))
}

/// `v` went back for `reason`: plan the next try, or none after the last pause.
fn plan_retry(cfg: &Config, v: &str, reason: &str) {
    let tries = read_retry(cfg, v).map_or(0, |r| r.0) + 1;
    let next = RETRY_PAUSES
        .get(tries - 1)
        .map(|p| now_ms() + p.as_millis() as i64);
    write_retry(cfg, v, tries, reason, next);
}

/// A switch to `v` starts, or a person asked for the rollback: no try is planned. The count stays.
fn hold_retry(cfg: &Config, v: &str) {
    if let Some((tries, Some(_))) = read_retry(cfg, v) {
        write_retry(cfg, v, tries, "", None);
    }
}

/// When the automatic apply may take `v` again, in ms. A time further ahead than the longest pause comes from a clock
/// that moved: then it is due now.
pub fn retry_at(cfg: &Config, v: &str) -> Option<i64> {
    let at = read_retry(cfg, v)?.1?;
    let longest = RETRY_PAUSES[RETRY_PAUSES.len() - 1].as_millis() as i64;
    Some(if at > now_ms() + longest { 0 } else { at })
}

fn observe(cfg: &Config, host: &dyn Host, o: &Open) -> Seen {
    // The record first: a stop is recorded before it is sent, so a row seen stopped below has its record here.
    let requested = requested_stops(cfg, &o.txn);
    // The switch removes the plist of a daemon that the release does not have: it is gone on purpose.
    let removed =
        |d: &str| crate::plists::CREATABLE.contains(&d) && !crate::plists::path(cfg, d).exists();
    let mut verify = host.verify();
    // A root row restarts with its supervisor, so the switch answers for one that ran before.
    if o.daemons.iter().any(|d| d == "rootsupd") && !removed("rootsupd") {
        verify.extend(host.verify_root_rows().into_iter().filter(|l| {
            let id = l.check.strip_prefix(ROOT_ROW);
            id.is_some_and(|id| o.root_rows.iter().any(|r| r == id))
        }));
    }
    Seen {
        me: host.me(),
        web: host.daemon("web"),
        moved: o
            .daemons
            .iter()
            .filter(|d| *d != "web" && !removed(d))
            .map(|d| (d.clone(), host.daemon(d)))
            .collect(),
        rows: host.rows(),
        verify,
        requested,
    }
}

/// What a health check found besides its verdict: the rows it excused and the lines already red before the switch.
struct Found {
    excused: Vec<String>,
    already_red: Vec<String>,
}

impl Found {
    /// The journal detail of a passed check: `Null` when there is nothing to say.
    fn json(&self) -> Value {
        let mut f = Vec::new();
        if !self.excused.is_empty() {
            f.push(("excused", arr(self.excused.iter().map(|x| s(x)).collect())));
        }
        if !self.already_red.is_empty() {
            f.push((
                "already_red",
                arr(self.already_red.iter().map(|x| s(x)).collect()),
            ));
        }
        if f.is_empty() {
            Value::Null
        } else {
            obj(f)
        }
    }
}

/// Poll until healthy or `update_health` passes. Healthy gives the rows it excused; both give the lines that were
/// already red before the switch (information only).
fn health(
    cfg: &Config,
    host: &dyn Host,
    o: &Open,
    first: bool,
) -> Result<Found, (Vec<String>, Vec<String>)> {
    let start = Instant::now();
    let pause = (cfg.update_health / 20).clamp(Duration::from_millis(50), Duration::from_secs(2));
    loop {
        let seen = observe(cfg, host, o);
        let p = problems(cfg, o, &seen, first);
        let already_red = already_red_lines(cfg, o, &seen);
        if p.is_empty() {
            return Ok(Found {
                excused: excused(&seen),
                already_red,
            });
        }
        if start.elapsed() >= cfg.update_health {
            return Err((p, already_red));
        }
        std::thread::sleep(pause);
    }
}

/// Health failed with `p`. True when the reason is outside the release (`fault_outside`): the next try is planned.
fn tried_again(cfg: &Config, host: &dyn Host, o: &Open, p: &[String]) -> bool {
    let Some(reason) = fault_outside(host, p).filter(|_| o.mode == Mode::Update) else {
        return false;
    };
    plan_retry(cfg, &o.to, reason);
    true
}

// ── resume (the new helperd), rollback, commit ──────────────────────────────────────────────────

/// The commit gate: the switch's last abort check and its claim, and `update.rollback`'s check and abort file, each
/// run under it, so a request is either honoured or refused (review r4, Astra #23). Both sides run in helperd.
pub fn commit_gate() -> std::sync::MutexGuard<'static, ()> {
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GATE.lock().unwrap_or_else(|p| p.into_inner())
}

/// The longest soak of a rollback that a person asked for. The full soak guards a Mac against a release it never ran;
/// this one goes back to the release that ran here before, so it gets the time of an app's upgrade.
const BACK_SOAK: Duration = Duration::from_secs(120);

/// A release that failed here once (`bad-versions`) gets the full soak also then.
fn soak_of(cfg: &Config, mode: Mode, to: Option<Version>) -> Duration {
    match mode {
        Mode::Rollback if !to.is_some_and(|v| bad_versions(cfg).contains(&v)) => {
            cfg.update_soak.min(BACK_SOAK)
        }
        _ => cfg.update_soak,
    }
}

/// The file `update.rollback` writes to stop a soak.
pub fn abort_path(cfg: &Config) -> PathBuf {
    dir(cfg).join("abort")
}

/// `update.rollback` asked to stop switch `txn`: the abort file holds that txn id. The request is spent here (the file
/// goes), and a file naming another txn (or nothing) is stale and goes too (2026-12-14 review r3, Astra #16: only its
/// existence was checked, so a request accepted too late for one switch rolled back the next one).
fn take_abort(cfg: &Config, txn: &str) -> bool {
    let p = abort_path(cfg);
    let Ok(text) = std::fs::read_to_string(&p) else {
        return false;
    };
    let _ = std::fs::remove_file(&p);
    text.trim() == txn
}

/// How a turn of the engine on an open switch came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Committed,
    /// A healthy switch could not write its commit down: it stays open and armed.
    CommitPending,
    /// helperd restarts itself to finish.
    Restarting,
    RolledBack,
    /// The rollback did not finish: the switch stays open.
    RollbackFailed,
    /// The switch had not begun: nothing changed.
    Refused,
}

impl End {
    pub fn as_str(self) -> &'static str {
        match self {
            End::Committed => "committed",
            End::CommitPending => "commit_pending",
            End::Restarting => "restarting",
            End::RolledBack => "rolled_back",
            End::RollbackFailed => "rollback_failed",
            End::Refused => "refused",
        }
    }
}

/// Go on with an open switch at helperd's start. None: no switch is open, or its journal cannot be reopened.
pub fn resume(ctx: &Ctx, host: &dyn Host) -> Option<End> {
    let cfg = &ctx.cfg;
    let mut o = open_switch(cfg)?;
    let mut j = match Journal::reopen(&o.path, &o.txn, &cfg.boot) {
        Ok(j) => j,
        Err(e) => {
            bold_proto::logeln!("bold-helperd: the open update journal cannot be reopened: {e}");
            return None;
        }
    };
    let mark = o.mode == Mode::Update;
    let dm = deadman_dir(cfg, &o.txn);
    let by = std::fs::read_to_string(dm.join("claimed/by")).unwrap_or_default();
    if by.trim() == "deadman" && o.back().is_none() {
        let why = "the dead-man fired: helperd did not finish the switch in time";
        return Some(after_the_fire(ctx, host, &mut o, &mut j, why));
    }
    let me = host.me();
    let on_new = under(cfg, &me.exe, &o.new_target);
    match &mut o.phase {
        Phase::Back(r) => {
            if r.by.is_empty() {
                // The line that began it was refused: `bad-versions` knows whether that rollback marked the release.
                let to = Version::parse(&o.to);
                r.mark_bad = mark && to.is_some_and(|v| bad_versions(cfg).contains(&v));
            }
            return Some(go_back(ctx, host, &mut o, &mut j));
        }
        Phase::Committed => return Some(commit_end(ctx, &mut o, &mut j)),
        Phase::Planned => {
            let why = "helperd stopped before the switch";
            disarm(cfg, &o.txn);
            let detail = obj(vec![("why", s(&format!("{why}; nothing changed")))]);
            jot(ctx, &mut j, &mut o, "end", "refused", detail);
            crate::update_status::record_end(ctx, &o, "refused", why, false);
            return Some(End::Refused);
        }
        Phase::Switched | Phase::Healthy | Phase::Soaking { .. } if on_new => {}
        Phase::Begun | Phase::Switched | Phase::Healthy | Phase::Soaking { .. } => {
            let why = format!(
                "the switch did not finish (helperd runs {}); machinery, not the release",
                me.exe
            );
            return Some(rollback(ctx, host, &mut o, &mut j, &why, false, "helperd"));
        }
    }
    if o.phase == Phase::Switched {
        match health(cfg, host, &o, true) {
            Ok(found) => {
                let _ = set_deadline(
                    cfg,
                    &o.txn,
                    soak_of(cfg, o.mode, Version::parse(&o.to))
                        + cfg.update_health
                        + cfg.update_return,
                );
                jot(ctx, &mut j, &mut o, "health-1", "ok", found.json());
            }
            Err((p, already)) => {
                let detail = problems_json(&p, &already);
                jot(ctx, &mut j, &mut o, "health-1", "fail", detail);
                let why = format!("health-1: {}", p.join("; "));
                let mark = mark && !tried_again(cfg, host, &o, &p);
                return Some(rollback(ctx, host, &mut o, &mut j, &why, mark, "helperd"));
            }
        }
    }
    let until = o.soak_until().unwrap_or_else(|| {
        now_ms() + soak_of(cfg, o.mode, Version::parse(&o.to)).as_millis() as i64
    });
    if o.soak_until().is_none() {
        let detail = obj(vec![("until_ms", ni(until))]);
        jot(ctx, &mut j, &mut o, "soak", "begin", detail);
    }
    while now_ms() < until {
        if take_abort(cfg, &o.txn) {
            let why = "update.rollback asked for it during the soak";
            return Some(rollback(ctx, host, &mut o, &mut j, why, false, "request"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let found = match health(cfg, host, &o, false) {
        Ok(found) => found,
        Err((p, already)) => {
            let detail = problems_json(&p, &already);
            jot(ctx, &mut j, &mut o, "health-2", "fail", detail);
            let why = format!("health-2: {}", p.join("; "));
            let mark = mark && !tried_again(cfg, host, &o, &p);
            return Some(rollback(ctx, host, &mut o, &mut j, &why, mark, "helperd"));
        }
    };
    let mut detail = found.json();
    if detail == Value::Null {
        detail = excused_json(&[]);
    }
    jot(ctx, &mut j, &mut o, "health-2", "ok", detail);
    // The last abort check and the claim are one step under the commit gate, which `update.rollback` also takes
    // (2026-12-14 review r4, Astra #23): a request that landed between them was answered `rolling_back` and then
    // dropped by the commit. Now a request is either seen here or refused once the claim is taken.
    let gate = commit_gate();
    // A request `update.rollback` accepted while health-2 ran (it accepts until the commit): honour it now, right
    // before the commit, so it cannot outlive this switch (review r3, Astra #16).
    if take_abort(cfg, &o.txn) {
        drop(gate);
        let why = "update.rollback asked for it during the soak";
        return Some(rollback(ctx, host, &mut o, &mut j, why, false, "request"));
    }
    if cfg.test_mode {
        // Tests only: `<state>/update/test-commit-pause` (milliseconds) widens the window between the last abort
        // check and the claim.
        if let Some(ms) = std::fs::read_to_string(dir(cfg).join("test-commit-pause"))
            .ok()
            .and_then(|t| t.trim().parse::<u64>().ok())
        {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
    // A claim that cannot be taken for an I/O reason is not the dead-man's win (review r3, Astra #15: it rolled a
    // healthy release back). An empty name is a holder that died before writing it: here, an earlier helperd.
    let claimed = deadman::claim(&dm, "helperd");
    drop(gate);
    let mine = match claimed {
        Ok(Claim::Mine) => true,
        Ok(Claim::Taken(who)) => who == "helperd" || who.is_empty(),
        Err(e) => {
            return Some(commit_pending(
                ctx,
                &o,
                &format!("the dead-man claim cannot be taken: {e}"),
            ))
        }
    };
    match mine {
        true => {
            // The commit decision must be durable before anything irreversible (review r3, Astra #15): a refused
            // `committed` line leaves the switch open, armed, with its saved plists, for the next start.
            if let Err(e) = step(ctx, &mut j, &mut o, "committed", "ok", Value::Null) {
                return Some(commit_pending(ctx, &o, &e));
            }
            Some(commit_end(ctx, &mut o, &mut j))
        }
        false => {
            // The dead-man claimed first (the soak overran its deadline): it is flipping back.
            let why = "the dead-man claimed the switch before the commit";
            Some(after_the_fire(ctx, host, &mut o, &mut j, why))
        }
    }
}

/// The dead-man holds the claim: it points `current` back, marks the version and restarts the daemons. Wait for its
/// outcome, then finish the rollback.
fn after_the_fire(ctx: &Ctx, host: &dyn Host, o: &mut Open, j: &mut Journal, why: &str) -> End {
    let mark = o.mode == Mode::Update;
    let back = back_detail(why, mark, "deadman");
    jot(ctx, j, o, "rollback", "begin", back);
    let outcome = deadman_dir(&ctx.cfg, &o.txn).join("script-outcome");
    let t0 = Instant::now();
    while !outcome.is_file() && t0.elapsed() < fire_outcome_wait() {
        std::thread::sleep(Duration::from_millis(100));
    }
    finish_back(ctx, host, o, j)
}

fn excused_json(ex: &[String]) -> Value {
    obj(vec![("excused", arr(ex.iter().map(|x| s(x)).collect()))])
}

fn problems_json(p: &[String], already_red: &[String]) -> Value {
    let mut f = vec![("problems", arr(p.iter().map(|x| s(x)).collect()))];
    if !already_red.is_empty() {
        f.push((
            "already_red",
            arr(already_red.iter().map(|x| s(x)).collect()),
        ));
    }
    obj(f)
}

fn back_detail(why: &str, mark_bad: bool, by: &str) -> Value {
    obj(vec![
        ("why", s(why)),
        ("mark_bad", b(mark_bad)),
        ("by", s(by)),
    ])
}

/// How many times helperd tries again to write down a commit that was refused (`resume_retrying`).
pub const COMMIT_RETRIES: u32 = 20;

/// The pause before commit retry `n` (from 0): 5 s, doubling, at most 300 s (about 80 min for all of them); 100 ms in
/// test mode.
pub fn commit_retry_pause(cfg: &Config, n: u32) -> Duration {
    if cfg.test_mode {
        return Duration::from_millis(100);
    }
    Duration::from_secs((5u64 << n.min(6)).min(300))
}

/// `resume`, then, while the switch is `commit_pending`, up to `COMMIT_RETRIES` more tries of the commit
/// (`finish_pending`), with `commit_retry_pause` between them. The caller holds the change lock for all of it
/// (2026-12-14 review r4, O-R3 / Astra #7: after a refused `committed` or `end` line the claim, which is helperd's,
/// stops the dead-man, and nothing tried again until helperd restarted; meanwhile `update.apply` was refused,
/// uninstall exited 75 and the switch stayed open after the disk had room again).
///
/// After the `COMMIT_RETRIES` it does not give up (round-5 review, Astra #8, 2026-12-14: it released the lock and
/// exited, the claim still stopped the dead-man, `update.rollback` answered `committing` for good, and a disk freed the
/// next morning restarted nothing until helperd did). The switch is then *stalled* (`commit_stalled`): the commit is
/// tried again every `COMMIT_SLOW_PAUSE` while helperd runs, and `update.rollback` is accepted (`request_stalled_abort`,
/// held in memory, since the disk may be full): the next turn of the loop rolls the switch back instead.
///
/// That rollback is tried once here. When it fails, its `rollback begin` line is on disk, so the loop ends, the caller
/// frees the change lock, and the switch is an open rollback like any other: `update::retry_failed` tries it again while
/// helperd runs, and `update.rollback` and `--accept-as-is` act on it at once.
pub fn resume_retrying(ctx: &Ctx, host: &dyn Host) -> Option<End> {
    let mut how = resume(ctx, host);
    let mut n = 0;
    let mut txn: Option<String> = None;
    while how == Some(End::CommitPending) {
        if n == COMMIT_RETRIES {
            txn = open_switch(&ctx.cfg).map(|o| o.txn);
            if let Some(t) = &txn {
                bold_proto::logeln!(
                    "bold-helperd: switch {t}: the commit is still not written down after {COMMIT_RETRIES} tries; \
                     trying every {} s, and update.rollback is accepted now",
                    COMMIT_SLOW_PAUSE.as_secs()
                );
                stalled().insert(t.clone(), Ask::Waiting);
            }
        }
        let pause = if n < COMMIT_RETRIES {
            commit_retry_pause(&ctx.cfg, n)
        } else if ctx.cfg.test_mode {
            Duration::from_millis(100)
        } else {
            COMMIT_SLOW_PAUSE
        };
        // Sleep in short steps, so an accepted rollback does not wait out a 10-minute pause. Only a request not tried
        // yet ends the sleep: one that is kept after a try waits for the next turn like a commit.
        let t0 = Instant::now();
        while t0.elapsed() < pause && !stalled_abort_asked(txn.as_deref()) {
            std::thread::sleep(pause.min(Duration::from_secs(1)));
        }
        n += 1;
        // The request stays in STALLED until `rollback begin` is on disk, which ends this loop (round-7 review, Astra N1,
        // 2026-12-14). It was dropped before the try: when the same full disk refused the line, the journal had no
        // rollback, and once the disk had room the next turn committed the candidate instead.
        how = match txn.as_deref() {
            Some(t) if try_stalled_ask(t) => rollback_stalled(ctx, host, t),
            _ => finish_pending(ctx, host),
        };
    }
    if let Some(t) = &txn {
        stalled().remove(t);
    }
    how
}

/// The pace of the commit retries after `COMMIT_RETRIES` (100 ms in test mode).
pub const COMMIT_SLOW_PAUSE: Duration = Duration::from_secs(600);

/// Whether `update.rollback` asked a stalled switch to go back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Waiting,
    /// Asked, and not tried yet.
    Asked,
    /// Tried, but the disk refused `rollback begin`: every later turn tries it again.
    Tried,
}

/// The stalled switches (their commit retries ran out; at most one in production), by txn.
static STALLED: std::sync::Mutex<BTreeMap<String, Ask>> = std::sync::Mutex::new(BTreeMap::new());

fn stalled() -> std::sync::MutexGuard<'static, BTreeMap<String, Ask>> {
    STALLED.lock().unwrap_or_else(|p| p.into_inner())
}

/// Switch `txn` is stalled: helperd holds its claim, its commit retries ran out, and it still tries slowly.
pub fn commit_stalled(txn: &str) -> bool {
    stalled().contains_key(txn)
}

/// `update.rollback` on a stalled switch: the retry loop rolls it back at its next turn. False when `txn` is not a
/// stalled switch (the caller refuses then).
pub fn request_stalled_abort(txn: &str) -> bool {
    stalled()
        .get_mut(txn)
        .map(|ask| *ask = Ask::Asked)
        .is_some()
}

fn stalled_abort_asked(txn: Option<&str>) -> bool {
    txn.is_some_and(|txn| stalled().get(txn) == Some(&Ask::Asked))
}

/// Whether this turn must roll `txn` back. The request stays, marked tried.
fn try_stalled_ask(txn: &str) -> bool {
    match stalled().get_mut(txn) {
        None | Some(Ask::Waiting) => false,
        Some(ask) => {
            *ask = Ask::Tried;
            true
        }
    }
}

/// Roll back a stalled switch on request. The claim is helperd's, so the dead-man stays out of it; the rollback is the
/// ordinary one (`by: request`, nothing marked bad).
fn rollback_stalled(ctx: &Ctx, host: &dyn Host, txn: &str) -> Option<End> {
    let cfg = &ctx.cfg;
    let mut o = open_switch(cfg)?;
    if o.txn != txn || o.back().is_some() {
        return resume(ctx, host);
    }
    let mut j = match Journal::reopen(&o.path, &o.txn, &cfg.boot) {
        Ok(j) => j,
        Err(e) => return Some(commit_pending(ctx, &o, &format!("journal: {e}"))),
    };
    let why = "update.rollback asked for it while the commit could not be written down";
    // The decision first, and nothing moves without it (round-7 review, Astra N1, 2026-12-14): with no `rollback begin`
    // on disk a later turn (or the next helperd) reads a switch that is committing. The request stays
    // (`Ask::Tried`) and the next turn writes the line again.
    let back = back_detail(why, false, "request");
    hold_retry(cfg, &o.to);
    if let Err(e) = step(ctx, &mut j, &mut o, "rollback", "begin", back) {
        bold_proto::logeln!(
            "bold-helperd: switch {txn}: the requested rollback is not written down ({e}); it stays asked"
        );
        return Some(commit_pending(ctx, &o, &e));
    }
    Some(go_back(ctx, host, &mut o, &mut j))
}

/// Who holds a switch's dead-man claim (`claimed/by`, trimmed), when the claim exists.
pub fn claimed_by(cfg: &Config, txn: &str) -> Option<String> {
    let c = deadman_dir(cfg, txn).join("claimed");
    c.is_dir().then(|| {
        std::fs::read_to_string(c.join("by"))
            .unwrap_or_default()
            .trim()
            .to_string()
    })
}

/// One more try of a `commit_pending` switch. helperd holds the claim and health-2 passed: write the `committed` line
/// (when it is not there yet) and the end (`commit_end`), with no second soak or health check. Any other state (the
/// claim is not helperd's: the claim itself failed, or the dead-man won) goes through `resume`.
fn finish_pending(ctx: &Ctx, host: &dyn Host) -> Option<End> {
    let cfg = &ctx.cfg;
    let mut o = open_switch(cfg)?;
    if o.back().is_some() || claimed_by(cfg, &o.txn).as_deref() != Some("helperd") {
        return resume(ctx, host);
    }
    let mut j = match Journal::reopen(&o.path, &o.txn, &cfg.boot) {
        Ok(j) => j,
        Err(e) => return Some(commit_pending(ctx, &o, &format!("journal: {e}"))),
    };
    if o.phase != Phase::Committed {
        if let Err(e) = step(ctx, &mut j, &mut o, "committed", "ok", Value::Null) {
            return Some(commit_pending(ctx, &o, &e));
        }
    }
    Some(commit_end(ctx, &mut o, &mut j))
}

/// The switch could not write down its commit: it stays open (no disarm, no forgotten plists, no prune). The next
/// helperd start reads the journal again and finishes it, and `resume_retrying` tries again while helperd runs. helperd's
/// claim stops the dead-man, so it is no backstop meanwhile.
fn commit_pending(ctx: &Ctx, o: &Open, why: &str) -> End {
    bold_proto::logeln!(
        "bold-helperd: switch {} is healthy but its commit is not written down ({why}); it stays open",
        o.txn
    );
    ctx.event(
        "update.step",
        Sev::Warn,
        "update commit not written down: the switch stays open",
        Some(&o.txn),
        obj(vec![("why", s(why))]),
        None,
    );
    End::CommitPending
}

/// The end line first: once it is on disk the switch is closed, and only then is the dead-man disarmed and the saved
/// plists forgotten (review r3, Astra #15: they went first, and a refused end line left an open switch with its
/// recovery material deleted).
fn commit_end(ctx: &Ctx, o: &mut Open, j: &mut Journal) -> End {
    let detail = obj(vec![("to", s(&o.to))]);
    if let Err(e) = step(ctx, j, o, "end", "committed", detail) {
        return commit_pending(ctx, o, &e);
    }
    let how = disarm(&ctx.cfg, &o.txn);
    jot(ctx, j, o, "disarm", "ok", obj(vec![("job", s(&how))]));
    // A request that came after the last check is stale now: it must not reach the next switch.
    let _ = std::fs::remove_file(abort_path(&ctx.cfg));
    crate::update_status::record_end(ctx, o, "committed", "", false);
    crate::plists::forget(&ctx.cfg, &o.txn);
    crate::prune::run(ctx);
    End::Committed
}

/// Start a rollback: journal it, mark the version (red health of an update only), move the dead-man's deadline,
/// point the links back. The old helperd finishes it here; a new helperd restarts what it moved and then itself.
fn rollback(
    ctx: &Ctx,
    host: &dyn Host,
    o: &mut Open,
    j: &mut Journal,
    why: &str,
    mark_bad: bool,
    by: &str,
) -> End {
    if by == "request" {
        hold_retry(&ctx.cfg, &o.to);
    }
    jot(
        ctx,
        j,
        o,
        "rollback",
        "begin",
        back_detail(why, mark_bad, by),
    );
    go_back(ctx, host, o, j)
}

/// The rollback that the journal has begun (`Phase::Back`).
fn go_back(ctx: &Ctx, host: &dyn Host, o: &mut Open, j: &mut Journal) -> End {
    let cfg = &ctx.cfg;
    let back = o.back().cloned().unwrap_or_default();
    if back.mark_bad {
        if let Some(v) = o.to_version() {
            let (state, detail) = match mark_bad(cfg, v) {
                Ok(()) => ("ok", obj(vec![("version", s(&o.to))])),
                Err(e) => ("fail", obj(vec![("why", s(&e.to_string()))])),
            };
            jot(ctx, j, o, "bad", state, detail);
        }
    }
    if !back.mark_bad {
        // The release is not at fault (machinery, or `update.rollback`): tell the dead-man script, which
        // was armed with the mark-bad step, not to mark it if it fires before this rollback ends.
        let _ = store::write_text(&deadman_dir(cfg, &o.txn).join("no-bad"), "1\n", 0o600);
    }
    if !back.self_restart {
        let _ = set_deadline(cfg, &o.txn, cfg.update_return + cfg.update_health);
    }
    if let Err(e) = links_back(cfg, o) {
        return back_failed(ctx, j, o, &e);
    }
    links_ok_again(ctx, j, o);
    // A failure here is journaled; the old helperd's `finish_back` tries again and decides.
    let restored = restore_plists(ctx, j, o);
    let me = host.me();
    if !under(cfg, &me.exe, &o.new_target) || back.self_restart {
        return finish_back(ctx, host, o, j);
    }
    // This is the new helperd: put the old processes back, then restart into the old helperd. A daemon whose plist was
    // not put back is not reloaded, and the line is `fail`, so the old helperd's pass reloads it.
    let _ = restart_moved(ctx, host, o, j, &restored);
    // helperd's own saved plist was not put back: reloading itself would load the release's plist against the old
    // program (2026-12-14 review r4, Astra #10), and a plain restart keeps launchd's loaded (release) plist. It stays
    // as it runs, and the rollback is not finished: the next start or `update.rollback` tries again.
    if restored.names().iter().any(|n| n == "helperd") {
        return back_incomplete(
            ctx,
            j,
            o,
            &[
                "helperd: its saved plist was not put back, so helperd did not reload itself"
                    .to_string(),
            ],
        );
    }
    let reload = o.plists.iter().any(|n| n == "helperd");
    let detail = obj(vec![
        ("who", s("helperd")),
        ("phase", s("rollback")),
        ("reload", b(reload)),
    ]);
    jot(ctx, j, o, "restart", "begin", detail);
    if reload {
        host.reload_me();
    } else {
        host.restart_me();
    }
    End::Restarting
}

/// Point `current` and `previous` back at what they were before the switch, then read both links back. A link
/// already right is not touched. Err names each link that is not where it should be (a full disk can refuse the
/// new link: `symlink` needs a directory entry).
fn links_back(cfg: &Config, o: &Open) -> Result<(), String> {
    let mut bad = Vec::new();
    for (link, want) in [
        ("current", Some(o.old_target.as_str())),
        ("previous", o.prev_before.as_deref()),
    ] {
        if target_of(cfg, link).as_deref() == want {
            continue;
        }
        if let Err(e) = flip(cfg, link, want) {
            bad.push(format!("{link}: {e}"));
            continue;
        }
        let got = target_of(cfg, link);
        if got.as_deref() != want {
            bad.push(format!(
                "{link} reads {} after the flip, not {}",
                got.as_deref().unwrap_or("nothing"),
                want.unwrap_or("nothing")
            ));
        }
    }
    match bad.is_empty() {
        true => Ok(()),
        false => Err(bad.join("; ")),
    }
}

/// The rollback could not point the links back, so it did not happen. It is not recorded as `rolled_back`: the
/// dead-man stays armed (when it has not fired yet), the saved plists stay, no daemon is restarted onto a release
/// the links still name, and the switch stays open, so the next helperd start (or the dead-man) tries again. The
/// journal (`links-back: fail`), the status (`rollback-failed`) and `verify` (a red `update.state`) say so.
fn back_failed(ctx: &Ctx, j: &mut Journal, o: &mut Open, why: &str) -> End {
    let detail = obj(vec![("why", s(why))]);
    jot(ctx, j, o, "links-back", "fail", detail);
    End::RollbackFailed
}

/// The links are back but a plist could not be put back or a moved daemon or row did not come back on the old
/// release (2026-12-14 review r2, Astra #9: this ended `rolled_back`, disarmed the dead-man and dropped the saved
/// plists). Like `back_failed`: `rollback-incomplete fail` (`detail.failed`), no `end` line, the dead-man (when it has
/// not fired) and the saved plists stay, the status is `rollback-failed` and `verify` is red; the next helperd start
/// (or the dead-man) tries again.
fn back_incomplete(ctx: &Ctx, j: &mut Journal, o: &mut Open, failed: &[String]) -> End {
    let detail = obj(vec![("failed", arr(failed.iter().map(|f| s(f)).collect()))]);
    jot(ctx, j, o, "rollback-incomplete", "fail", detail);
    End::RollbackFailed
}

/// Close a rollback that did not finish as it is: a person's `update.rollback --accept-as-is`, after one more try
/// failed (2026-12-14 review r3, O-R1). The `end` line first (state `rollback-accepted`, `by: owner`), then the dead-man
/// is disarmed (a later fire would bounce what runs now) and the status keeps `verify` red until the next good update.
/// The saved plists stay (a person may need them), and nothing is pruned.
pub fn accept_as_is(ctx: &Ctx, o: &Open, why: &str) -> Result<(), String> {
    let cfg = &ctx.cfg;
    let mut o = o.clone();
    let mut j = Journal::reopen(&o.path, &o.txn, &cfg.boot).map_err(|e| e.to_string())?;
    step(
        ctx,
        &mut j,
        &mut o,
        "end",
        crate::update_status::UpdateState::RollbackAccepted.as_str(),
        obj(vec![("why", s(why)), ("by", s("owner"))]),
    )?;
    let how = disarm(cfg, &o.txn);
    jot(
        ctx,
        &mut j,
        &mut o,
        "disarm",
        "ok",
        obj(vec![("job", s(&how))]),
    );
    let _ = std::fs::remove_file(abort_path(cfg));
    crate::update_status::record_accepted(ctx, &o, why);
    Ok(())
}

/// A retry after `back_failed` got the links back: say so, so the status no longer reads `rollback-failed`.
fn links_ok_again(ctx: &Ctx, j: &mut Journal, o: &mut Open) {
    if o.back().is_some_and(|b| b.failed.is_some()) {
        jot(ctx, j, o, "links-back", "ok", Value::Null);
    }
}

/// The dead-man's `fire: ` lines (`fire_reload`: a saved plist it refused, a job it could not load) into the journal,
/// so they outlive the dead-man directory.
fn fire_notes(ctx: &Ctx, j: &mut Journal, o: &mut Open) {
    let text =
        std::fs::read_to_string(deadman_dir(&ctx.cfg, &o.txn).join("fire.log")).unwrap_or_default();
    let notes: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("fire: "))
        .map(s)
        .collect();
    if !notes.is_empty() {
        jot(
            ctx,
            j,
            o,
            "fire-notes",
            "fail",
            obj(vec![("notes", arr(notes))]),
        );
    }
}

/// What `restore_plists` did: the short names it rewrote now, and the failures (`<name>`, `<why>`).
struct Restored {
    done: Vec<String>,
    failed: Vec<(String, String)>,
}

impl Restored {
    /// `<name>: <why>` per failure.
    fn lines(&self) -> Vec<String> {
        self.failed
            .iter()
            .map(|(n, w)| format!("{n}: {w}"))
            .collect()
    }
    fn names(&self) -> Vec<String> {
        self.failed.iter().map(|(n, _)| n.clone()).collect()
    }
}

/// Put the plists back from the copies saved before the switch rewrote them (idempotent; `plists.rs`). A plist the
/// switch rewrote with no saved copy is a failure.
fn restore_plists(ctx: &Ctx, j: &mut Journal, o: &mut Open) -> Restored {
    let (done, failed) = crate::plists::restore(
        &ctx.cfg,
        &crate::plists::backup_dir(&ctx.cfg, &o.txn),
        &o.plists,
    );
    let r = Restored { done, failed };
    let out = r.lines();
    let done = &r.done;
    if done.is_empty() && r.failed.is_empty() {
        return r;
    }
    jot(
        ctx,
        j,
        o,
        "plists-restore",
        if r.failed.is_empty() { "ok" } else { "fail" },
        obj(vec![
            ("restored", arr(done.iter().map(|n| s(n)).collect())),
            ("failed", arr(out.iter().map(|f| s(f)).collect())),
        ]),
    );
    r
}

// ── the rollback's daemon restarts ──────────────────────────────────────────────────────────────

/// launchd's `ThrottleInterval` when a plist names none.
pub const DEFAULT_THROTTLE: Duration = Duration::from_secs(10);
/// How long past a job's throttle the rollback still waits for launchd to start it.
pub const THROTTLE_SLACK: Duration = Duration::from_secs(2);
/// How often the rollback looks at a job it is waiting for.
pub const SETTLE_POLL: Duration = Duration::from_millis(500);

/// A plist's `ThrottleInterval` (`DEFAULT_THROTTLE` when it has none or it does not parse).
pub fn throttle_of(plist: &str) -> Duration {
    plist
        .split_once("<key>ThrottleInterval</key>")
        .and_then(|(_, rest)| rest.trim_start().strip_prefix("<integer>"))
        .and_then(|rest| rest.split_once("</integer>"))
        .and_then(|(n, _)| n.trim().parse::<u64>().ok())
        .map_or(DEFAULT_THROTTLE, Duration::from_secs)
}

/// How a rollback puts one daemon that the switch moved back on the old release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackMove {
    /// It already runs from the old release (the dead-man script restarted it, or an earlier pass of this
    /// rollback did): a second restart would only take it down again, inside launchd's throttle.
    Skip,
    /// supd with changed s6 binaries: the clean restart, until one has worked (a kickstart leaves the old
    /// `s6-supervise`, so supd on the old release alone proves nothing). It takes every row down, so it is not repeated.
    Clean,
    /// Its plist was rewritten: bootout and bootstrap from the restored plist.
    Reload,
    /// Running from the new release: `kickstart -k`, then wait out the throttle if that fails.
    Restart,
    /// launchd shows no pid (the job waits out its throttle, or it crashes in a loop): no `-k`; wait for KeepAlive
    /// to start it from `current`, then one plain `kickstart`.
    AwaitRespawn,
}

/// The decision for one moved daemon. `running`: launchd shows a pid. `on_old`: that process's executable lies in
/// the old release. `script_reloaded`: the dead-man script already loaded the restored plist (`reloaded-<name>`).
/// `put_back`: an earlier try of this rollback did its Clean or Reload to the end.
pub fn back_move(
    reload: bool,
    clean: bool,
    running: bool,
    on_old: bool,
    script_reloaded: bool,
    put_back: bool,
) -> BackMove {
    if put_back && running && on_old {
        return BackMove::Skip;
    }
    if clean {
        return BackMove::Clean;
    }
    if reload {
        return if script_reloaded && running && on_old {
            BackMove::Skip
        } else {
            BackMove::Reload
        };
    }
    match (running, on_old) {
        (true, true) => BackMove::Skip,
        (true, false) => BackMove::Restart,
        (false, _) => BackMove::AwaitRespawn,
    }
}

/// One step of waiting for a daemon to come back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    Done,
    Wait,
    /// The throttle has passed with no process: send one plain `kickstart`.
    Start,
    Fail,
}

/// `elapsed`: since the first restart command. `pid`: what launchd shows now; `before`: the pid before that
/// command (a pid equal to it is the old process, not a restart). `started`: when the plain `kickstart` went out.
/// `window`: the job's throttle plus `THROTTLE_SLACK`.
pub fn settle(
    elapsed: Duration,
    pid: Option<u32>,
    before: Option<u32>,
    started: Option<Duration>,
    window: Duration,
) -> Settle {
    if pid.is_some() && pid != before {
        return Settle::Done;
    }
    match started {
        None if elapsed < window => Settle::Wait,
        None => Settle::Start,
        Some(at) if elapsed < at + window => Settle::Wait,
        Some(_) => Settle::Fail,
    }
}

/// How a settled restart went, for the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// The first command did it.
    Kicked,
    /// It came back by itself (launchd's KeepAlive, after its throttle).
    Respawned,
    /// It came back after the plain `kickstart`.
    Started,
}

/// The time source of `restart_settled`: real sleeps in production, a counter in tests and test mode.
pub struct Pacer {
    t0: Instant,
    fake: Option<Duration>,
}

impl Pacer {
    pub fn real() -> Pacer {
        Pacer {
            t0: Instant::now(),
            fake: None,
        }
    }
    pub fn fake() -> Pacer {
        Pacer {
            t0: Instant::now(),
            fake: Some(Duration::ZERO),
        }
    }
    fn elapsed(&self) -> Duration {
        self.fake.unwrap_or_else(|| self.t0.elapsed())
    }
    fn pause(&mut self, d: Duration) {
        match &mut self.fake {
            Some(t) => *t += d,
            None => std::thread::sleep(d),
        }
    }
}

/// Put one daemon back and wait out launchd's throttle when the first try does not do it (the test Mac, 2026-12-12: the
/// rollback's `kickstart -k system/co.boldos.web` timed out while web sat in its 30 s throttle, and web came back
/// by itself). `kick`: send `kickstart -k` first (the daemon runs); else start by waiting (it does not). `pid` is
/// what launchd shows now. An error only when no new process runs after the throttle and one plain `kickstart`.
pub fn restart_settled(
    kick: Option<&mut dyn FnMut() -> Result<(), String>>,
    start: &mut dyn FnMut() -> Result<(), String>,
    pid: &mut dyn FnMut() -> Option<u32>,
    before: Option<u32>,
    window: Duration,
    pacer: &mut Pacer,
) -> Result<Settled, String> {
    let mut first = String::new();
    if let Some(kick) = kick {
        match kick() {
            Ok(()) => return Ok(Settled::Kicked),
            Err(e) => first = e,
        }
    }
    let mut started: Option<Duration> = None;
    let mut start_err = String::new();
    loop {
        match settle(pacer.elapsed(), pid(), before, started, window) {
            Settle::Done if started.is_some() => return Ok(Settled::Started),
            Settle::Done => return Ok(Settled::Respawned),
            Settle::Wait => pacer.pause(SETTLE_POLL),
            Settle::Start => {
                started = Some(pacer.elapsed());
                if let Err(e) = start() {
                    start_err = format!("; kickstart: {e}");
                }
            }
            Settle::Fail => {
                let head = if first.is_empty() {
                    "not running".to_string()
                } else {
                    first
                };
                return Err(format!(
                    "{head}; still no new process {}s after the throttle and a plain kickstart{start_err}",
                    window.as_secs()
                ));
            }
        }
    }
}

/// The throttle window of one daemon: its installed plist's `ThrottleInterval` plus the slack.
fn window_of(cfg: &Config, name: &str) -> Duration {
    let text = std::fs::read_to_string(crate::plists::path(cfg, name)).unwrap_or_default();
    throttle_of(&text) + THROTTLE_SLACK
}

/// How long the rollback's row inventory waits for the supervisor to answer (round-6 review, Opus #3, 2026-12-14).
pub const ROWS_WAIT: Duration = Duration::from_secs(30);

/// `host.rows()`, tried again every `SETTLE_POLL` for up to `ROWS_WAIT` while it gets no answer. Right after the
/// rollback's restart of supd (the clean road, or a kick) the control socket is not up yet, and one try recorded
/// "rows: no answer" and failed a rollback that had worked. The last error is returned when the wait runs out.
fn rows_settled(host: &dyn Host, pacer: &mut Pacer) -> Result<Vec<Row>, String> {
    loop {
        match host.rows() {
            Ok(rows) => return Ok(rows),
            Err(e) if pacer.elapsed() >= ROWS_WAIT => return Err(e),
            Err(_) => pacer.pause(SETTLE_POLL),
        }
    }
}

/// A row the host skipped (`RowRestart::Skipped`) whose process still runs.
const STILL_RUNS: &str = "the supervisor marks it stopped by a person, but its process still runs";

/// A row the supervisor lists as `stopped` with no process now. Only such a row may leave the release checks as stopped
/// (2026-12-14 review r4, Astra #5). No answer from the supervisor is not a verification, and neither is a row it no
/// longer lists, a null pid alone, or s6's `unknown` (an unreadable status: the process may still run; round-5 review,
/// Astra #7 and Opus rec 1, 2026-12-14).
///
/// A row held stopped (`userStopped`, or `drained` by an owner's `bold-sup drain`) with no pid is stopped too, whatever
/// its verdict (round-6 review, Opus #5, 2026-12-14): a drained row can read `failed`, `held`, `scheduled` or
/// `waiting`, and the rollback failed on it with "its process still runs". Its s6 status must have been read: the
/// supervisor says it was not with `unknown` (and a row with no verdict is not trusted either).
fn verified_stopped(host: &dyn Host, id: &str) -> bool {
    host.rows().is_ok_and(|rows| {
        rows.iter().any(|r| {
            r.id == id
                && r.pid.is_none()
                && match r.state.as_deref() {
                    Some("stopped") => true,
                    None | Some("unknown") => false,
                    Some(_) => r.user_stopped || r.drained,
                }
        })
    })
}

/// Restart every daemon and row the switch restarted, so they run from `current` (the old release) again. A
/// daemon that already runs from there is left alone (`back_move`), so the dead-man's fire followed by the old
/// helperd, or a second pass after a failed one, restarts nothing twice.
/// `restored`: what `restore_plists` did. A plist it put back now is loaded, whatever an earlier try did. One it could not
/// put back (`plist_failed`): such a daemon is not reloaded (that would load
/// the release's plist against the old program) and counts as a failure, so the line is never `ok` over it (review r3,
/// Astra #12: the restart under the candidate's plist recorded `ok`, and the old helperd then skipped the reload).
/// Returns the failures (`<daemon>: <why>`, `row <id>: <why>`).
fn restart_moved(
    ctx: &Ctx,
    host: &dyn Host,
    o: &mut Open,
    j: &mut Journal,
    restored: &Restored,
) -> Vec<String> {
    let cfg = &ctx.cfg;
    let plist_failed = &restored.names();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    let mut settled = Vec::new();
    for d in &o.daemons.clone() {
        let reload = o.plists.contains(d);
        if reload && plist_failed.contains(d) {
            failed.push(format!(
                "{d}: its saved plist was not put back, so it was not reloaded"
            ));
            continue;
        }
        if removed_with_its_plist(cfg, host, o, d) {
            skipped.push(d.clone());
            continue;
        }
        let clean = d == "supd" && o.s6_changed;
        let put_back =
            o.back().is_some_and(|b| b.put_back.contains(d)) && !restored.done.contains(d);
        let seen = host.daemon(d);
        let on_old = seen
            .as_ref()
            .is_some_and(|p| under(cfg, &p.exe, &o.old_target));
        let by_script = script_reloaded(cfg, &o.txn, d).is_file();
        let mut pacer = if cfg.test_mode {
            Pacer::fake()
        } else {
            Pacer::real()
        };
        let mut start = || host.start_daemon(d);
        let mut pid = || host.daemon(d).map(|p| p.pid);
        let how = back_move(reload, clean, seen.is_some(), on_old, by_script, put_back);
        let r = match how {
            BackMove::Skip => {
                skipped.push(d.clone());
                Ok(())
            }
            BackMove::Clean => host.restart_supervisor_clean(reload),
            BackMove::Reload => host.reload_daemon(d),
            BackMove::Restart | BackMove::AwaitRespawn => {
                let mut kick = || host.restart_daemon(d);
                let kick: Option<&mut dyn FnMut() -> Result<(), String>> = match seen {
                    Some(_) => Some(&mut kick),
                    None => None,
                };
                restart_settled(
                    kick,
                    &mut start,
                    &mut pid,
                    seen.as_ref().map(|p| p.pid),
                    window_of(cfg, d),
                    &mut pacer,
                )
                .map(|how| {
                    if how != Settled::Kicked {
                        settled.push(format!("{d}: {how:?}").to_lowercase());
                    }
                })
            }
        };
        match r {
            Err(e) => failed.push(format!("{d}: {e}")),
            // Only a whole one counts: a clean restart that stopped half way is done again.
            Ok(()) if matches!(how, BackMove::Clean | BackMove::Reload) => jot(
                ctx,
                j,
                o,
                "rollback-put-back",
                "ok",
                obj(vec![("daemon", s(d))]),
            ),
            Ok(()) => {}
        }
    }
    // A row a person stopped during this switch (`operator.jsonl`, the record health excuses) stays stopped: the
    // supervisor reads `restart` as a manual start and clears its `user_stopped` (2026-12-14 review r2, Astra #11:
    // the rollback undid an emergency stop made during the soak). Only when the supervisor reads it `stopped`
    // (review r3, Astra #9: a stop whose supervisor call failed left the candidate's process running, and the record
    // alone skipped it): the record is written before the stop is sent, so it proves a request, not a stop. The
    // host skips a row the supervisor marks `userStopped` itself (`RowRestart::Skipped`).
    let requested = requested_stops(cfg, &o.txn);
    let mut pacer = if cfg.test_mode {
        Pacer::fake()
    } else {
        Pacer::real()
    };
    let now = rows_settled(host, &mut pacer);
    let seen = Seen {
        me: Proc::default(),
        web: None,
        moved: Vec::new(),
        rows: now.clone(),
        verify: Vec::new(),
        requested,
    };
    let stopped = excused(&seen);
    let mut kept_stopped = Vec::new();
    for r in &o.restarted {
        if stopped.contains(r) {
            kept_stopped.push(r.clone());
            continue;
        }
        // Already back: its program lies in the old release (review r3, O-R1: every helperd start of a rollback that
        // did not finish restarted every row again). With no answer from the supervisor, restart as before.
        let back = now.as_ref().is_ok_and(|rows| {
            rows.iter().any(|x| {
                &x.id == r
                    && x.pid.is_some()
                    && x.exe
                        .as_deref()
                        .is_some_and(|e| under(cfg, e, &o.old_target))
            })
        });
        if back {
            skipped.push(format!("row {r}"));
            continue;
        }
        match host.restart_row(r) {
            Ok(RowRestart::Restarted) => {}
            Ok(RowRestart::Skipped) if verified_stopped(host, r) => kept_stopped.push(r.clone()),
            Ok(RowRestart::Skipped) => failed.push(format!("row {r}: {STILL_RUNS}")),
            Err(e) => failed.push(format!("row {r}: {e}")),
        }
    }
    // A row that runs a program in the new release but that the switch did not restart (2026-12-14 review r4, O-R4: the
    // switch skipped it because a person had stopped it, and the person started it again during the soak, so it came
    // up from `current`, the new release). It is restarted onto the old release too (`detail.late`), from the rows as
    // the supervisor reads them now; the host still skips a row the supervisor marks `userStopped`.
    let mut late = Vec::new();
    // No answer: the late rows are not known, so the rollback is not done (round-5 review, Astra #7, 2026-12-14: it
    // skipped silently and recorded `ok`). The failure keeps it open and a later pass retries.
    if now.is_err() {
        failed.push("rows: no answer, late rows not checked".to_string());
    }
    if let Ok(rows) = &now {
        for x in rows {
            let on_new = x.pid.is_some()
                && x.exe
                    .as_deref()
                    .is_some_and(|e| under(cfg, e, &o.new_target));
            if !on_new || o.restarted.contains(&x.id) {
                continue;
            }
            late.push(x.id.clone());
            match host.restart_row(&x.id) {
                Ok(RowRestart::Restarted) => {}
                Ok(RowRestart::Skipped) if verified_stopped(host, &x.id) => {
                    kept_stopped.push(x.id.clone())
                }
                Ok(RowRestart::Skipped) => failed.push(format!("row {}: {STILL_RUNS}", x.id)),
                Err(e) => failed.push(format!("row {}: {e}", x.id)),
            }
        }
    }
    let state = if failed.is_empty() { "ok" } else { "fail" };
    let list = |v: &[String]| arr(v.iter().map(|f| s(f)).collect());
    jot(
        ctx,
        j,
        o,
        "rollback-restarts",
        state,
        obj(vec![
            ("failed", list(&failed)),
            ("already_back", list(&skipped)),
            ("settled", list(&settled)),
            ("kept_stopped", list(&kept_stopped)),
            ("late", list(&late)),
        ]),
    );
    failed
}

/// This switch created the daemon's plist (the `.created` marker), the rollback removed it, and launchd has no such job
/// any more: it is gone on purpose. A plist that is missing for another reason is a failure (2026-12-22: the final check
/// waited for the removed job, and the switch stayed open for good).
fn removed_with_its_plist(cfg: &Config, host: &dyn Host, o: &Open, d: &str) -> bool {
    let marker = format!("{}.plist.created", crate::plists::label(d));
    crate::plists::backup_dir(cfg, &o.txn)
        .join(marker)
        .is_file()
        && !crate::plists::path(cfg, d).exists()
        && !host.loaded(d)
}

/// The moved daemons that do not run from the old release now (`<daemon>: <why>`).
fn not_back(cfg: &Config, host: &dyn Host, o: &Open) -> Vec<String> {
    o.daemons
        .iter()
        .filter(|d| !removed_with_its_plist(cfg, host, o, d))
        .filter_map(|d| match host.daemon(d) {
            None => Some(format!("{d}: not running after the rollback")),
            Some(p) if !under(cfg, &p.exe, &o.old_target) => Some(format!(
                "{d}: runs {} after the rollback, not from {}",
                p.exe, o.old_target
            )),
            Some(_) => None,
        })
        .collect()
}

/// The old helperd ends a rollback: rows back if nobody restarted them, the dead-man disarmed, the end line.
fn finish_back(ctx: &Ctx, host: &dyn Host, o: &mut Open, j: &mut Journal) -> End {
    let cfg = &ctx.cfg;
    // The links again (idempotent): the dead-man may have fired after helperd's own flip, or the reverse. A link
    // that is still not back means no rollback happened: nothing below may run (2026-12-14 review).
    if let Err(e) = links_back(cfg, o) {
        return back_failed(ctx, j, o, &e);
    }
    links_ok_again(ctx, j, o);
    fire_notes(ctx, j, o);
    let restored = restore_plists(ctx, j, o);
    let mut failed = restored.lines();
    // A plist put back now (an earlier pass could not) invalidates an earlier `rollback-restarts ok`: launchd may hold
    // the release's plist from that pass (review r3, Astra #12).
    let done = o.back().is_some_and(|b| b.restarts_done);
    if !done || !restored.done.is_empty() {
        failed.extend(restart_moved(ctx, host, o, j, &restored));
    }
    // The final check (2026-12-14 review r4, Astra #10): every daemon the switch moved runs again, from the old
    // release. A failed check keeps the rollback open, like a failed restart. The verify's red lines stay informational
    // (`red_after`): a module can be red for reasons that predate the update.
    if failed.is_empty() {
        failed.extend(not_back(cfg, host, o));
    }
    if !failed.is_empty() {
        return back_incomplete(ctx, j, o, &failed);
    }
    let red: Vec<String> = host
        .verify()
        .iter()
        .filter(|l| l.failed())
        .map(|l| format!("{}.{}", l.module, l.check))
        .collect();
    // The end line first, then the disarm and the clean-up (review r3, Astra #15: a refused end line had already
    // disarmed the dead-man and deleted the saved plists). Refused: the switch stays open for the next start.
    let back = o.back().cloned().unwrap_or_default();
    let ended = step(
        ctx,
        j,
        o,
        "end",
        "rolled_back",
        obj(vec![
            ("why", s(&back.why)),
            ("by", s(&back.by)),
            ("marked_bad", b(back.mark_bad)),
            ("red_after", arr(red.iter().map(|r| s(r)).collect())),
        ]),
    );
    if let Err(e) = ended {
        bold_proto::logeln!(
            "bold-helperd: the rollback of {} is not written down ({e}); the switch stays open",
            o.txn
        );
        return End::RollbackFailed;
    }
    let how = disarm(cfg, &o.txn);
    jot(ctx, j, o, "disarm", "ok", obj(vec![("job", s(&how))]));
    let _ = std::fs::remove_file(abort_path(cfg));
    crate::update_status::record_end(ctx, o, "rolled-back", &back.why, back.mark_bad);
    crate::plists::forget(cfg, &o.txn);
    crate::prune::run(ctx);
    End::RolledBack
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(step: &str, state: &str, detail: &str) -> String {
        format!(r#"{{"txn":"u-1","step":"{step}","state":"{state}","detail":{detail}}}"#)
    }

    #[test]
    fn a_rollback_by_hand_soaks_two_minutes_and_an_update_ten() {
        let dir = std::env::temp_dir().join(format!("bh-soak-{}", std::process::id()));
        let cfg = Config::under(&dir, &dir.join("modules"));
        let to = Version::parse("0.4.5");
        assert_eq!(soak_of(&cfg, Mode::Update, to).as_secs(), 600);
        assert_eq!(soak_of(&cfg, Mode::Rollback, to).as_secs(), 120);
        std::fs::create_dir_all(anchor(&cfg)).unwrap();
        std::fs::write(anchor(&cfg).join("bad-versions"), "0.4.5\n").unwrap();
        assert_eq!(soak_of(&cfg, Mode::Rollback, to).as_secs(), 600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_root_row_that_runs_a_changed_program_moves_the_root_supervisor() {
        let dir = std::env::temp_dir().join(format!("bh-rootrows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::under(&dir, &dir.join("modules"));
        cfg.boldos_root = dir.join("boldos");
        for (rel, body) in [("r1", "old"), ("r2", "old"), ("r3", "new")] {
            std::fs::create_dir_all(cfg.boldos_root.join(rel).join("bin")).unwrap();
            std::fs::write(cfg.boldos_root.join(rel).join("bin/boldos"), body).unwrap();
        }
        std::fs::create_dir_all(crate::registry::dir(&cfg)).unwrap();
        let run = cfg.boldos_root.join("bin/boldos");
        std::fs::write(
            Tree::Root.registry_path(&cfg),
            format!(r#"{{"format":1,"rows":[{{"id":"battery","tree":"root","run":["{}","battery","run"]}}]}}"#, run.display()),
        )
        .unwrap();
        assert!(
            !root_rows_changed(&cfg, "r1", "r2"),
            "same bytes: the row keeps running"
        );
        assert!(
            root_rows_changed(&cfg, "r1", "r3"),
            "another binary: the root supervisor restarts"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vm_run_row_is_never_restarted_by_an_update() {
        let dir = std::env::temp_dir().join(format!("bh-vmrows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Config::under(&dir, &dir.join("modules"));
        std::fs::create_dir_all(crate::registry::dir(&cfg)).unwrap();
        std::fs::write(
            crate::registry::dir(&cfg).join("registry.json"),
            r#"{"rows":[
              {"id":"mes-cell","run":["/Library/BoldOS/bin/boldos","vm","run","--app","mes","--","/x/mes-cell-row"]},
              {"id":"tokens-scan","run":["/usr/local/bin/boldos","tokens","scan"]},
              {"id":"web","run":["/Library/BoldOS/current/bin/bold-web"]},
              {"id":"odd","run":["/x/notboldos","vm","run"]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(vm_launcher_rows(&cfg), vec!["mes-cell".to_string()]);
        // Negative control: with no registry nothing is skipped.
        std::fs::remove_file(crate::registry::dir(&cfg).join("registry.json")).unwrap();
        assert!(vm_launcher_rows(&cfg).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_skips_a_vm_run_row_an_older_release_restarted() {
        let dir = std::env::temp_dir().join(format!("bh-vmhealth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Config::under(&dir, &dir.join("modules"));
        std::fs::create_dir_all(crate::registry::dir(&cfg)).unwrap();
        let reg = crate::registry::dir(&cfg).join("registry.json");
        std::fs::write(
            &reg,
            r#"{"rows":[{"id":"mes-cell","run":["/Library/BoldOS/bin/boldos","vm","run","--app","mes","--","/x/row"]}]}"#,
        )
        .unwrap();
        let o = Open {
            new_target: "releases/0.2.0".into(),
            restarted: vec!["mes-cell".into()],
            rows: vec![Row {
                id: "mes-cell".into(),
                pid: Some(5),
                exe: Some("/bin/bash".into()),
                state: Some("running".into()),
                user_stopped: false,
                drained: false,
            }],
            ..Open::default()
        };
        let seen = Seen {
            me: Proc {
                pid: 1,
                exe: "/x".into(),
            },
            web: None,
            moved: Vec::new(),
            rows: Ok(vec![Row {
                id: "mes-cell".into(),
                pid: Some(6),
                exe: Some("/bin/bash".into()),
                state: Some("running".into()),
                user_stopped: false,
                drained: false,
            }]),
            verify: Vec::new(),
            requested: Vec::new(),
        };
        let row_lines = |p: Vec<String>| {
            p.into_iter()
                .filter(|l| l.starts_with("row mes-cell"))
                .count()
        };
        assert_eq!(row_lines(problems(&cfg, &o, &seen, true)), 0);
        // Negative control: the same row, not a `boldos vm run` row, is held to the new release.
        std::fs::write(&reg, r#"{"rows":[{"id":"mes-cell","run":["/x/row"]}]}"#).unwrap();
        assert_eq!(row_lines(problems(&cfg, &o, &seen, true)), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_switch_journal_is_open_until_its_end_line() {
        let text = [
            line("gate", "ok", r#"{"mode":"update","from":"0.1.0","to":"0.2.0"}"#),
            line(
                "staged",
                "ok",
                r#"{"old_target":"releases/0.1.0","new_target":"releases/0.2.0","prev_before":null}"#,
            ),
            line("arm", "ok", "{}"),
            line(
                "switch",
                "begin",
                r#"{"me":{"pid":10,"exe":"/x"},"web":{"pid":11,"exe":"/y"},"supd":null,"rows":[{"id":"a","pid":5,"exe":"/z"}]}"#,
            ),
            line("switch", "ok", r#"{"restarted":["a"],"daemons":["web"]}"#),
            line("restart", "begin", r#"{"who":"helperd","phase":"switch"}"#),
        ]
        .join("\n");
        let o = parse_open(&text).unwrap();
        assert_eq!((o.from.as_str(), o.to.as_str()), ("0.1.0", "0.2.0"));
        assert_eq!(o.prev_before, None);
        assert_eq!(o.phase, Phase::Switched);
        assert_eq!(
            (o.old_me, o.old_web, o.old_supd),
            (Some(10), Some(11), None)
        );
        assert_eq!(o.restarted, vec!["a".to_string()]);
        assert_eq!(o.rows[0].pid, Some(5));
        let ended = format!("{text}\n{}", line("end", "committed", "{}"));
        assert_eq!(parse_open(&ended), None);
    }

    /// helperd's wait for the fire's outcome covers every tree block the fire script has (each a capped shutdown, the
    /// gone-wait and 5 bootstraps), so its own reload never races the fire's. A third tree block, or a longer cap,
    /// fails this until the wait grows with it.
    #[test]
    fn the_wait_for_the_fires_outcome_covers_its_tree_blocks() {
        let mut cfg = Config::under(Path::new("/tmp/x"), Path::new("/tmp/x/modules"));
        cfg.launchctl = PathBuf::from("/bin/launchctl");
        let o = Open {
            old_target: "releases/0.1.0".into(),
            new_target: "releases/0.2.0".into(),
            ..Open::default()
        };
        let t = render_fire(&cfg, "u-1", &o, true);
        let trees = t.matches(" shutdown --json ").count() as u64;
        assert_eq!(trees, 2, "the root and the apps tree");
        assert_eq!(
            t.matches(&format!("-lt {FIRE_ROOT_SHUTDOWN_WAIT_S} ]"))
                .count() as u64,
            trees,
            "each tree's shutdown is capped"
        );
        let per_tree = u64::from(FIRE_ROOT_SHUTDOWN_WAIT_S) + u64::from(FIRE_GONE_WAIT_S) + 5;
        assert!(fire_outcome_wait() >= Duration::from_secs(60 + trees * per_tree));
    }

    #[test]
    fn the_fire_script_points_back_marks_and_parses() {
        let mut cfg = Config::under(Path::new("/tmp/x"), Path::new("/tmp/x/modules"));
        cfg.boldos_root = PathBuf::from("/Library/BoldOS");
        cfg.launchctl = PathBuf::from("/bin/launchctl");
        let o = Open {
            to: "0.2.0".into(),
            old_target: "releases/0.1.0".into(),
            prev_before: None,
            ..Open::default()
        };
        let t = render_fire(&cfg, "u-1", &o, true);
        assert!(t.contains("ln -s 'releases/0.1.0' \"$L/.current.dm\""));
        assert!(t.contains("rm -f \"$L/previous\""));
        assert!(t.contains("echo '0.2.0' >> \"$L/anchor/bad-versions\""));
        for d in ["supd", "web", "helperd"] {
            assert!(
                t.contains(&format!("kickstart -k 'system/co.boldos.{d}'")),
                "{d}"
            );
        }
        assert!(t.contains("bootout 'system/co.boldos.deadman.update'"));
        assert!(!render_fire(&cfg, "u-1", &o, false).contains("bad-versions"));
        let tmp = std::env::temp_dir().join(format!("bh-up-{}.sh", std::process::id()));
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
    fn the_fire_puts_each_saved_daemon_plist_back_and_reloads_it_else_kickstarts() {
        let mut cfg = Config::under(Path::new("/tmp/x"), Path::new("/tmp/x/modules"));
        cfg.launchctl = PathBuf::from("/bin/launchctl");
        cfg.plutil = PathBuf::from("/usr/bin/plutil");
        let o = Open {
            to: "0.2.0".into(),
            old_target: "releases/0.1.0".into(),
            ..Open::default()
        };
        let t = render_fire(&cfg, "u-2", &o, true);
        let backup = crate::plists::backup_dir(&cfg, "u-2");
        for d in ["supd", "web", "helperd"] {
            let l = crate::plists::label(d);
            let saved = deadman::q(&backup.join(format!("{l}.plist")));
            let p = deadman::q(&crate::plists::path(&cfg, d));
            let block = render_fire_daemon(&cfg, "u-2", d);
            assert!(t.contains(&block), "{d}: the block is in the script");
            for want in [
                format!("if [ -s {saved} ] && '/usr/bin/plutil' -lint {saved}"),
                format!("if cp {saved} {p}.dm && chmod 644 {p}.dm && mv -f {p}.dm {p}; then"),
                format!("bootout 'system/{l}'"),
                format!("while '/bin/launchctl' print 'system/{l}' >/dev/null 2>&1; do"),
                format!("bootstrap system {p}"),
                format!(": > \"$D/reloaded-{d}\""),
                format!("{l}: NOT LOADED: the saved plist did not load"),
                format!("{l}: the saved plist could not be put back: left the job as it is"),
            ] {
                assert!(block.contains(&want), "{d}: {want}\n{block}");
            }
            // Review r3 (O-R4): the release's plist is never loaded against the old release.
            assert!(!block.contains(".plist.cur"), "{d}: {block}");
            // One `kickstart -k`, only when there is no saved copy; a daemon already on the old release is left
            // alone (O-R1 b), except helperd, which must restart into the old helperd.
            assert_eq!(block.matches("kickstart -k").count(), 1, "{d}");
            let (with_saved, without) = block.split_once("\nelse\n  ").unwrap_or_default();
            assert!(!with_saved.contains("kickstart"), "{d}: {block}");
            assert_eq!(
                without.contains(&format!("on_old 'system/{l}'")),
                d != "helperd",
                "{d}: {block}"
            );
        }
        assert!(
            t.contains("on_old() {"),
            "the on_old helper is in the script"
        );
    }

    #[test]
    fn the_fire_touches_the_lifeboat_only_when_the_switch_moved_it_and_never_twice() {
        let mut cfg = Config::under(Path::new("/tmp/x"), Path::new("/tmp/x/modules"));
        cfg.launchctl = PathBuf::from("/bin/launchctl");
        let t = render_fire_lifeboat(&cfg, "u-1");
        assert!(t.contains("grep -qx lifeboat \"$D/moved\""), "{t}");
        // One restart command per road: bootout (created), bootout + bootstrap (plist put back), or kickstart -k.
        assert_eq!(t.matches("kickstart -k").count(), 1, "{t}");
        // The second try after the throttle is a plain kickstart, never -k.
        assert!(t.contains("sleep 11\n"), "{t}");
        assert!(t.contains(
            "    '/bin/launchctl' kickstart 'system/co.boldos.lifeboat' >>\"$D/fire.log\" 2>&1 || true\n"
        ));
        assert!(t.contains(": > \"$D/reloaded-lifeboat\""));
    }

    #[test]
    fn the_fire_turns_charging_on_when_it_moved_the_root_supervisor_even_if_its_tree_does_not_answer(
    ) {
        let root = std::env::temp_dir().join(format!("bh-fire-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, &root.join("modules"));
        let bin = root.join("L/releases/0.2.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(root.join("L/bin")).unwrap();
        std::fs::create_dir_all(root.join("D")).unwrap();
        std::fs::create_dir_all(crate::registry::dir(&cfg)).unwrap();
        cfg.launchctl = root.join("launchctl");
        let tool = |p: &Path, body: &str| {
            std::fs::write(p, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        let calls = root.join("calls");
        let c = calls.display();
        // The root tree never answers (exit 1); the power tool answers.
        tool(
            &bin.join("bold-sup"),
            &format!("echo \"sup $1\" >> '{c}'\nexit 1\n"),
        );
        tool(
            &root.join("L/bin/bold-power"),
            &format!("echo \"power $*\" >> '{c}'\n"),
        );
        tool(&cfg.launchctl, &format!("echo \"launchctl $1\" >> '{c}'\n"));
        std::fs::write(
            Tree::Root.registry_path(&cfg),
            r#"{"format":1,"rows":[{"id":"battery"}]}"#,
        )
        .unwrap();
        let o = Open {
            old_target: "releases/0.1.0".into(),
            new_target: "releases/0.2.0".into(),
            ..Open::default()
        };
        let block = render_fire_tree(&cfg, "u-3", &o, Tree::Root);
        let run = |moved: &str| {
            let _ = std::fs::remove_file(&calls);
            std::fs::write(root.join("D/moved"), moved).unwrap();
            let script = format!(
                "D='{d}'\nL='{l}'\nok=1\nnote() {{ echo \"fire: $*\" >> \"$D/fire.log\"; }}\non_old() {{ return 0; }}\n{block}echo ok=$ok\n",
                d = root.join("D").display(),
                l = root.join("L").display()
            );
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            std::fs::read_to_string(&calls).unwrap_or_default()
        };
        let got = run("supd\nrootsupd\n");
        assert_eq!(
            got.lines().take(2).collect::<Vec<_>>(),
            ["sup shutdown", "power charge set on"],
            "{got}"
        );
        // Negative control: a switch that did not move the root supervisor leaves it, and charging, alone.
        assert_eq!(run("supd\n"), "");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_fire_stops_the_apps_tree_then_removes_a_plist_the_switch_created() {
        let root = std::env::temp_dir().join(format!("bh-fire-apps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, &root.join("modules"));
        let bin = root.join("L/releases/0.2.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(root.join("D")).unwrap();
        cfg.launchctl = root.join("launchctl");
        let tool = |p: &Path, body: &str| {
            std::fs::write(p, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        let calls = root.join("calls");
        let c = calls.display();
        tool(
            &bin.join("bold-sup"),
            &format!("echo \"sup $*\" >> '{c}'\n"),
        );
        tool(
            &cfg.launchctl,
            &format!("echo \"launchctl $1 $2\" >> '{c}'\n"),
        );
        let plist = crate::plists::path(&cfg, "appsupd");
        std::fs::create_dir_all(plist.parent().unwrap()).unwrap();
        std::fs::write(&plist, "<plist/>").unwrap();
        let bk = crate::plists::backup_dir(&cfg, "u-3");
        std::fs::create_dir_all(&bk).unwrap();
        std::fs::write(
            bk.join(format!("{}.plist.created", crate::plists::label("appsupd"))),
            "",
        )
        .unwrap();
        let o = Open {
            old_target: "releases/0.1.0".into(),
            new_target: "releases/0.2.0".into(),
            ..Open::default()
        };
        let block = render_fire_tree(&cfg, "u-3", &o, Tree::Apps);
        let run = |moved: &str| {
            let _ = std::fs::remove_file(&calls);
            std::fs::write(root.join("D/moved"), moved).unwrap();
            let script = format!(
                "D='{d}'\nL='{l}'\nok=1\nnote() {{ echo \"fire: $*\" >> \"$D/fire.log\"; }}\non_old() {{ return 0; }}\n{block}echo ok=$ok\n",
                d = root.join("D").display(),
                l = root.join("L").display()
            );
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            std::fs::read_to_string(&calls).unwrap_or_default()
        };
        // Negative control first: a switch that did not move the apps tree leaves it alone.
        assert_eq!(run("supd\nrootsupd\n"), "");
        assert!(plist.exists());
        let got = run("supd\nappsupd\n");
        let lines: Vec<&str> = got.lines().collect();
        assert!(
            lines[0].starts_with("sup shutdown --json") && lines[0].contains("--tree apps"),
            "{got}"
        );
        assert_eq!(
            lines[1],
            format!(
                "launchctl bootout system/{}",
                crate::plists::label("appsupd")
            ),
            "{got}"
        );
        assert!(!plist.exists(), "the plist the switch created is removed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_throttle_comes_from_the_plist_or_launchds_default() {
        let p = |n: &str| {
            format!("<dict>\n  <key>KeepAlive</key><true/>\n  <key>ThrottleInterval</key><integer>{n}</integer>\n</dict>")
        };
        assert_eq!(throttle_of(&p("30")), Duration::from_secs(30));
        assert_eq!(throttle_of(&p("10")), Duration::from_secs(10));
        assert_eq!(throttle_of(&p("x")), DEFAULT_THROTTLE);
        assert_eq!(throttle_of("<dict></dict>"), DEFAULT_THROTTLE);
        assert_eq!(throttle_of(""), DEFAULT_THROTTLE);
    }

    #[test]
    fn a_daemon_already_back_on_the_old_release_is_not_restarted_again() {
        use BackMove::*;
        // (reload, clean, running, on_old, script_reloaded, put_back)
        assert_eq!(back_move(false, false, true, true, false, false), Skip);
        // Negative controls: still on the new release, or not running.
        assert_eq!(back_move(false, false, true, false, false, false), Restart);
        assert_eq!(
            back_move(false, false, false, false, false, false),
            AwaitRespawn
        );
        // A rewritten plist: on the old release is not enough, the script must have loaded the restored plist.
        assert_eq!(back_move(true, false, true, true, false, false), Reload);
        assert_eq!(back_move(true, false, true, true, true, false), Skip);
        assert_eq!(back_move(true, false, false, false, true, false), Reload);
        // Changed s6 binaries: the clean restart, until an earlier try did it to the end and supd still runs from there.
        assert_eq!(back_move(false, true, true, true, true, false), Clean);
        assert_eq!(back_move(false, true, true, true, false, true), Skip);
        assert_eq!(back_move(false, true, true, false, false, true), Clean);
        assert_eq!(back_move(true, false, false, false, false, true), Reload);
    }

    #[test]
    fn settle_waits_out_the_throttle_then_starts_once_then_fails() {
        let w = Duration::from_secs(12);
        let at = Duration::from_secs;
        assert_eq!(settle(at(0), None, Some(5), None, w), Settle::Wait);
        // The old pid is not a restart.
        assert_eq!(settle(at(3), Some(5), Some(5), None, w), Settle::Wait);
        assert_eq!(settle(at(3), Some(6), Some(5), None, w), Settle::Done);
        assert_eq!(settle(at(12), None, Some(5), None, w), Settle::Start);
        // A kickstart that blocked 30 s: start at once, then a full window from the start.
        assert_eq!(settle(at(30), None, Some(5), None, w), Settle::Start);
        assert_eq!(settle(at(35), None, Some(5), Some(at(30)), w), Settle::Wait);
        assert_eq!(settle(at(42), None, Some(5), Some(at(30)), w), Settle::Fail);
        assert_eq!(
            settle(at(41), Some(9), Some(5), Some(at(30)), w),
            Settle::Done
        );
        // Nothing ran before (AwaitRespawn): any pid is the new process.
        assert_eq!(settle(at(1), Some(5), None, None, w), Settle::Done);
    }

    #[test]
    fn restart_settled_reports_how_it_came_back_and_fails_only_when_still_down() {
        let w = Duration::from_secs(12);
        let run = |kick_ok: bool, up_at: Option<u64>, start_up: bool| {
            let now = std::cell::Cell::new(None::<u32>);
            let polls = std::cell::Cell::new(0u64);
            let starts = std::cell::Cell::new(0u32);
            let mut kick = || {
                if kick_ok {
                    Ok(())
                } else {
                    Err("timed out".to_string())
                }
            };
            let mut start = || {
                starts.set(starts.get() + 1);
                if start_up {
                    now.set(Some(9));
                }
                Ok(())
            };
            let mut pid = || {
                polls.set(polls.get() + 1);
                // One poll is SETTLE_POLL (0.5 s) of fake time.
                if up_at.is_some_and(|t| polls.get() >= t * 2) {
                    now.set(Some(8));
                }
                now.get()
            };
            let mut p = Pacer::fake();
            let r = restart_settled(Some(&mut kick), &mut start, &mut pid, Some(5), w, &mut p);
            (r, starts.get())
        };
        assert_eq!(run(true, None, false), (Ok(Settled::Kicked), 0));
        assert_eq!(run(false, Some(3), false), (Ok(Settled::Respawned), 0));
        assert_eq!(run(false, None, true), (Ok(Settled::Started), 1));
        let (r, starts) = run(false, None, false);
        assert_eq!(starts, 1, "one plain kickstart, no more");
        assert!(r
            .unwrap_err()
            .starts_with("timed out; still no new process"));
    }
}
