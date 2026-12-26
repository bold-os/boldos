//! The six LaunchDaemon plists (`co.boldos.{helperd,web,supd,rootsupd,appsupd,lifeboat}`) and the update switch (`docs/architecture.md`
//! sections 3 and 5). The pkg's `postinstall` writes them on a first install only, so without this module a
//! change to a launchd key (`Nice`, `ThrottleInterval`, a limit, an argument) never reached an installed box.
//!
//! One source of text: the release carries `libexec/plists.sh` (`scripts/release/pkg/plists.sh`), the same file
//! `postinstall` sources. helperd renders each plist by running its `render_<name>` function in `sh`, with the
//! ids it was started with (`--owner-uid`, `--web-uid`, `--ctl-gid`, `--svc-uid`, `--svc-gid`). The switch then
//! rewrites each plist that differs, atomically (temp name, `plutil -lint`, rename; 0644 root:wheel; a symlink
//! is refused), after saving the old bytes under `<state>/update/plists/<txn>/` (every copy saved atomically and read
//! back before the first live plist changes). A rollback puts them back, linted
//! (unlike a launcher, a plist key can belong to one version). Loading is the caller's job: `launchctl
//! bootout` then `bootstrap`, because `kickstart` does not reread a plist (`host::RealHost::reload_*`).

use crate::tree::Tree;
use crate::{exec, Config, Profile};
use bold_proto::event::Sev;
use bold_proto::json::{obj, s, Value};
use bold_proto::VerifyLine;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The short names, in `postinstall`'s bootstrap order (`bold_proto::paths::DAEMONS`).
pub const NAMES: [&str; 6] = bold_proto::paths::DAEMONS;

/// The plists that an update may CREATE (the lifeboat joined in 0.1.17 and the root supervisor `rootsupd` after it, so
/// a box installed earlier has none; the apps tree `appsupd` after them, 2026-12-21). The others are only rewritten; a missing one stays missing (a first install is
/// `postinstall`'s). A release whose renderer has no `render_<name>` (an older one) leaves it alone. A rollback removes a plist the switch created
/// (a `<label>.plist.created` marker in the backup), and `host::RealHost::reload_daemon` then boots the job out.
///
/// The other way: a switch to a release with no lifeboat (its renderer has no `render_lifeboat`, or it has no
/// renderer at all, as before 0.1.17) REMOVES an installed lifeboat plist, its bytes saved in the backup like a
/// rewrite, so the job is booted out instead of respawning a program that release does not have; a rollback of
/// that switch puts it back. A box that got its lifeboat from `reconcile` is covered the same way.
pub const CREATABLE: [&str; 3] = ["lifeboat", "rootsupd", "appsupd"];

pub fn label(name: &str) -> String {
    bold_proto::paths::label(name)
}

/// The plists of this helperd's profile, in bootstrap order. The appliance: all of `NAMES`. The workstation
/// (`docs/parts/profiles.md`): no root and no apps tree (`Tree::exists`), no `web` unless helperd has a `--web-uid` (the dashboard is optional), and `supd` is the
/// owner-mode supervisor's LaunchAgent (`render_supd_owner`).
pub fn names(cfg: &Config) -> Vec<&'static str> {
    NAMES
        .into_iter()
        .filter(|n| cfg.profile == Profile::Appliance || *n != "web" || cfg.web_uid.is_some())
        .filter(|n| Tree::of_daemon(n).is_none_or(|t| t.exists(cfg)))
        .collect()
}

/// The workstation's supervisor is an agent in the owner's session, so its plist is in `LaunchAgents`.
fn is_agent(cfg: &Config, name: &str) -> bool {
    cfg.profile == Profile::Workstation && name == "supd"
}

pub fn path(cfg: &Config, name: &str) -> PathBuf {
    let dir = if is_agent(cfg, name) {
        &cfg.launch_agents
    } else {
        &cfg.launch_daemons
    };
    dir.join(format!("{}.plist", label(name)))
}

/// Where a release keeps the renderer.
pub fn source(cfg: &Config, target: &str) -> PathBuf {
    cfg.boldos_root.join(target).join("libexec/plists.sh")
}

pub fn backup_dir(cfg: &Config, txn: &str) -> PathBuf {
    crate::layout::dir(cfg).join("plists").join(txn)
}

/// The plist text `target`'s release would write for `name` on this machine. The appliance needs all five ids. The
/// workstation needs no web uid (the dashboard is optional) and renders its `supd` with `render_supd_owner`.
pub fn render(cfg: &Config, target: &str, name: &str) -> Result<String, String> {
    let web = match cfg.profile {
        Profile::Appliance => cfg.web_uid,
        Profile::Workstation if name == "web" => cfg.web_uid,
        Profile::Workstation => Some(cfg.web_uid.unwrap_or_default()),
    };
    let ids = [cfg.owner_uid, web, cfg.ctl_gid, cfg.svc_uid, cfg.svc_gid];
    if ids.iter().any(Option::is_none) {
        return Err("helperd was started without the ids a plist needs".into());
    }
    let id = |v: Option<u32>| v.unwrap_or_default().to_string();
    let func = if is_agent(cfg, name) {
        "supd_owner"
    } else {
        name
    };
    let mut cmd = Command::new(&cfg.sh);
    cmd.args(["-c", r#". "$0"; "render_$1""#])
        .arg(source(cfg, target))
        .arg(func)
        .env_clear()
        .env("PATH", exec::PATH)
        .env("NAMESPACE", crate::layout::NAMESPACE)
        .env("RLIB", &cfg.boldos_root)
        .env("RAS", &cfg.state)
        .env("P_OWNER_UID", id(cfg.owner_uid))
        .env(
            "P_WEB_UID",
            cfg.web_uid.map(|u| u.to_string()).unwrap_or_default(),
        )
        .env("P_CTL_GID", id(cfg.ctl_gid))
        .env("P_SVC_UID", id(cfg.svc_uid))
        .env("P_SVC_GID", id(cfg.svc_gid));
    if cfg.profile == Profile::Workstation {
        cmd.env("P_PROFILE", cfg.profile.name())
            .env("P_SVC_HOME", &cfg.svc_home)
            .env("P_SVC_ROOT", &cfg.svc_root);
    }
    let o = exec::run_command(cmd, Duration::from_secs(20));
    if !o.whole() || !o.stdout.contains("<plist") {
        return Err(format!("render_{name}: {} {}", o.why(), o.stderr_tail()));
    }
    Ok(o.stdout)
}

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

/// Write `text` over `dst` atomically (`store::write_owned`): a temp name in the same directory (0644, written,
/// synced), optionally `plutil -lint`, then rename. Owner is root in production (the process, and the directory's
/// group, wheel).
pub(crate) fn write_atomic(cfg: &Config, dst: &Path, text: &str, lint: bool) -> Result<(), String> {
    crate::store::write_owned(dst, text.as_bytes(), 0o644, !cfg.test_mode, false, |tmp| {
        if !lint {
            return Ok(());
        }
        let mut c = Command::new(&cfg.plutil);
        c.arg("-lint").arg(tmp);
        let o = exec::run_command(c, Duration::from_secs(20));
        if o.success() {
            Ok(())
        } else {
            Err(format!("plutil -lint {}", o.why()))
        }
    })
}

/// One plist write: (name, path, Some(text to write) | None to remove, the old bytes when there were any).
type Todo<'a> = (&'a str, PathBuf, Option<String>, Option<Vec<u8>>);

/// What `apply` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The release carries no renderer (an older release) or helperd has no ids: the plists were left alone.
    pub no_source: bool,
    /// Short names whose plist was rewritten.
    pub changed: Vec<String>,
    /// Names not rewritten, with the reason. Any entry fails the switch.
    pub refused: Vec<(String, String)>,
}

impl Outcome {
    pub fn clean(&self) -> bool {
        self.refused.is_empty()
    }
}

/// The short names whose plist a switch to `new_target` would write or remove. Nothing is written.
pub fn would_change(cfg: &Config, new_target: &str) -> Vec<String> {
    let (_, todo) = plan(cfg, new_target);
    todo.iter().map(|(n, ..)| n.to_string()).collect()
}

/// The reading half of `apply`: every plist rendered and checked, nothing written.
fn plan(cfg: &Config, new_target: &str) -> (Outcome, Vec<Todo<'static>>) {
    let mut out = Outcome::default();
    let has_source = source(cfg, new_target).is_file();
    let defines = |n: &str| {
        std::fs::read_to_string(source(cfg, new_target))
            .is_ok_and(|t| t.contains(&format!("render_{n}()")))
    };
    let drops: Vec<&str> = CREATABLE
        .into_iter()
        .filter(|n| !defines(n) && std::fs::symlink_metadata(path(cfg, n)).is_ok())
        .collect();
    if !has_source {
        out.no_source = true;
        if drops.is_empty() {
            return (out, Vec::new());
        }
    }
    if is_link(&cfg.launch_daemons) {
        out.refused
            .push(("LaunchDaemons".into(), "a symlink".into()));
        return (out, Vec::new());
    }
    if cfg.profile == Profile::Workstation && is_link(&cfg.launch_agents) {
        out.refused
            .push(("LaunchAgents".into(), "a symlink".into()));
        return (out, Vec::new());
    }
    let mut todo: Vec<Todo> = Vec::new();
    for n in drops {
        let dst = path(cfg, n);
        if is_link(&dst) {
            out.refused.push((n.to_string(), "a symlink".into()));
        } else if let Ok(have) = std::fs::read(&dst) {
            todo.push((n, dst, None, Some(have)));
        }
    }
    for n in names(cfg) {
        if !has_source || (CREATABLE.contains(&n) && !defines(n)) {
            continue;
        }
        let want = match render(cfg, new_target, n) {
            Ok(t) => t,
            Err(e) => {
                out.refused.push((n.into(), e));
                continue;
            }
        };
        let dst = path(cfg, n);
        if is_link(&dst) {
            out.refused.push((n.into(), "a symlink".into()));
            continue;
        }
        match std::fs::read(&dst) {
            Ok(have) if have == want.as_bytes() => {}
            Ok(have) => todo.push((n, dst, Some(want), Some(have))),
            Err(_) if CREATABLE.contains(&n) => todo.push((n, dst, Some(want), None)),
            Err(_) => {} // missing: not ours to create here
        }
    }
    (out, todo)
}

/// Rewrite every installed plist that differs from what `new_target` would render. All of them are rendered and
/// checked before the first write; the old bytes of each are saved in `backup` before it is replaced. A missing
/// plist is left missing (a first install is `postinstall`'s), except `CREATABLE`, which is created when the new
/// release renders it and removed when it does not.
pub fn apply(cfg: &Config, new_target: &str, backup: &Path) -> Outcome {
    let (mut out, todo) = plan(cfg, new_target);
    if !out.clean() || todo.is_empty() {
        return out;
    }
    if let Err(e) = crate::deadman::mkdir_private(backup) {
        out.refused.push(("backup".into(), e.to_string()));
        return out;
    }
    // Every old plist is saved (atomically, then read back) before the first live one changes: a full disk that
    // refuses a copy fails the switch with every live plist as it was (2026-12-14 review: `fs::write` could leave
    // a 0-byte copy, which the rollback then put back as the plist).
    for (n, _, _, have) in &todo {
        let saved = match have {
            Some(h) => save_copy(backup, &format!("{}.plist", label(n)), h),
            None => save_copy(backup, &format!("{}.plist.created", label(n)), b""),
        };
        if let Err(e) = saved {
            out.refused
                .push((n.to_string(), format!("cannot save the old plist: {e}")));
            return out;
        }
    }
    for (n, dst, want, have) in todo {
        let r = match (&want, &have) {
            (Some(_), None) => launchd_receipt(cfg, n),
            _ => Ok(()),
        }
        .and_then(|()| match &want {
            Some(t) => write_atomic(cfg, &dst, t, true),
            None => std::fs::remove_file(&dst).map_err(|e| e.to_string()),
        });
        match r {
            Ok(()) => out.changed.push(n.to_string()),
            Err(e) => {
                out.refused.push((n.to_string(), e));
                break;
            }
        }
    }
    out
}

/// Save `bytes` as `<dir>/<name>`: a temp name (0600, written, synced), a rename, the directory synced, then the
/// file read back and compared. Any failure removes what it wrote and is an error.
fn save_copy(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let dst = dir.join(name);
    let tmp = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&tmp);
    let r = (|| -> Result<(), String> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        match std::fs::read(&dst) {
            Ok(back) if back == bytes => Ok(()),
            Ok(back) => Err(format!(
                "the saved copy reads back {} bytes, not {}",
                back.len(),
                bytes.len()
            )),
            Err(e) => Err(format!("the saved copy does not read back: {e}")),
        }
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
        if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(&dst);
        }
    }
    r
}

/// The pkg-format receipt `<state>/receipts/launchd-<label>.json` for a job helperd creates (the lifeboat). The pkg's
/// preinstall refuses any loaded `co.boldos.*` label without one, and before 0.1.21 helperd wrote none, so every
/// update after the one that created the lifeboat was refused (the test Mac, 2026-12-12). Written before the plist, never
/// replaced (postinstall's receipt for the same label is equally good).
pub fn launchd_receipt(cfg: &Config, name: &str) -> Result<(), String> {
    let l = label(name);
    let dir = cfg.state.join("receipts");
    let f = dir.join(format!("launchd-{l}.json"));
    if std::fs::symlink_metadata(&f).is_ok() {
        return Ok(());
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("receipts: {e}"))?;
    let ts = bold_proto::time::fmt_ts(bold_proto::time::now_ms());
    let line = format!(
        "{{\"v\":1,\"kind\":\"launchd\",\"id\":\"{l}\",\"ts\":\"{ts}\",\"by\":\"helperd\",\"label\":\"{l}\"}}\n"
    );
    write_atomic(cfg, &f, &line, false).map_err(|e| format!("receipt: {e}"))
}

/// Create `name`'s plist from `target`'s renderer, only when none is there (`reconcile`). Never
/// overwrites, refuses a symlink, and lints like a switch write.
pub fn create(cfg: &Config, target: &str, name: &str) -> Result<(), String> {
    let dst = path(cfg, name);
    if std::fs::symlink_metadata(&dst).is_ok() {
        return Err(format!("{} is already there", dst.display()));
    }
    if is_link(&cfg.launch_daemons) {
        return Err("LaunchDaemons is a symlink".into());
    }
    let text = render(cfg, target, name)?;
    launchd_receipt(cfg, name)?;
    write_atomic(cfg, &dst, &text, true)
}

/// What `reconcile` found or did.
#[derive(Debug, PartialEq, Eq)]
pub enum Reconciled {
    /// The current release does not ship the job (no renderer for its plist), or this install does not run it.
    NotShipped,
    /// The plist is there (installed by the pkg, a switch, or an earlier reconcile): it is not touched. launchd has the
    /// job, or gave no answer.
    Present,
    /// The plist was there and launchd did not have the job (helperd ended between the two): bootstrapped.
    Loaded,
    /// An update switch is open (the switch owns the plists until it ends), or this is not root: the next start tries.
    Later,
    /// Created the plist and bootstrapped the job.
    Created,
    /// Tried and failed; the next start tries again. A plist made here is removed again, unless launchd could not say
    /// that it does not have the job. The text says first whether the plist is there.
    Failed(String),
}

/// Install the job `name` (one of `CREATABLE`) on a box whose current release ships it but which has none: the first
/// update to such a release is switched by the OLD helperd, which knows nothing of the job, so its plist is not written
/// (the lifeboat on the test Mac, 0.1.16 -> 0.1.18). Called at helperd's start when no switch is open, and after a
/// switch ends. Idempotent. `prepare` makes what the job needs first; it is told whether the plist is already there.
///
/// Only when no switch is open, on purpose: a dead-man or a rollback run by the old release's code would not know
/// this plist. Once a switch has ended, a later switch to a release without the job removes the plist (`apply`, its
/// bytes saved for that switch's rollback), and uninstall boots it out and removes it whatever created it.
pub fn reconcile(
    cfg: &Config,
    name: &str,
    prepare: impl FnOnce(bool) -> Result<(), String>,
) -> Reconciled {
    let Some(target) = crate::layout::target_of(cfg, "current") else {
        return Reconciled::NotShipped;
    };
    let renders = std::fs::read_to_string(source(cfg, &target))
        .is_ok_and(|t| t.contains(&format!("render_{name}()")));
    if !renders {
        return Reconciled::NotShipped;
    }
    if crate::layout::open_switch(cfg).is_some()
        || (!cfg.test_mode && !nix::unistd::Uid::effective().is_root())
    {
        return Reconciled::Later;
    }
    let plist = path(cfg, name);
    let present = std::fs::symlink_metadata(&plist).is_ok();
    if let Err(e) = prepare(present) {
        let state = if present {
            "installed but not made ready"
        } else {
            "not installed"
        };
        return Reconciled::Failed(format!("{state}: {e}"));
    }
    if present && loaded(cfg, name) != Some(false) {
        return Reconciled::Present;
    }
    if !present {
        if let Err(e) = create(cfg, &target, name) {
            return Reconciled::Failed(format!("not installed: plist: {e}"));
        }
    }
    let o = crate::deadman::launchctl(cfg, &["bootstrap", "system", &plist.to_string_lossy()]);
    if !o.success() {
        // launchctl can give up on a job that launchd took.
        let has = loaded(cfg, name);
        if has != Some(true) {
            let state = if has.is_none() {
                "installed, but launchd did not say that it is loaded"
            } else if present {
                "installed but not loaded"
            } else {
                // Leave nothing loaded-looking behind: the next start tries again.
                let _ = std::fs::remove_file(&plist);
                "not installed"
            };
            return Reconciled::Failed(format!(
                "{state}: launchctl bootstrap: {} {}",
                o.why(),
                o.stderr_tail()
            ));
        }
    }
    if present {
        Reconciled::Loaded
    } else {
        Reconciled::Created
    }
}

/// Does launchd have the job `name`? None: it gave no answer.
fn loaded(cfg: &Config, name: &str) -> Option<bool> {
    let o = crate::deadman::launchctl(cfg, &["print", &format!("system/{}", label(name))]);
    crate::probe::classify(&o).ok()?;
    Some(o.code != Some(crate::probe::NOT_FOUND))
}

/// The event of a reconcile that made the job `who` or failed to; nothing for the other outcomes. `more`: fields after
/// `result`.
pub fn reconcile_event(
    ctx: &crate::Ctx,
    id: &str,
    who: &str,
    out: &Reconciled,
    more: Vec<(&str, Value)>,
) {
    let (sev, msg, result) = match out {
        Reconciled::Created => (
            Sev::Info,
            format!("{who} installed: the current release ships it and the box had none"),
            "created",
        ),
        Reconciled::Loaded => (
            Sev::Info,
            format!("{who} loaded: its plist was there and launchd did not have the job"),
            "loaded",
        ),
        Reconciled::Failed(e) => (Sev::Error, format!("{who} {e}"), "failed"),
        Reconciled::NotShipped | Reconciled::Present | Reconciled::Later => return,
    };
    let mut data = vec![("result", s(result))];
    data.extend(more);
    ctx.event(id, sev, &msg, None, obj(data), None);
}

/// Put every saved plist back where it differs from the file now. Returns the short names rewritten and the
/// failures. Idempotent: the old helperd and the new one may both call it. A saved copy that is empty, cannot be
/// read or does not pass `plutil -lint` is refused and the live plist is kept: a failure, never put back
/// (2026-12-14 review: a 0-byte copy from a full disk became the plist).
///
/// `expected`: the short names the switch rewrote (its `plists` step). A name there with neither a saved copy nor a
/// `.created` marker is a failure (2026-12-14 review r3, Astra #12: it was skipped without a word, and the rollback
/// went on with the release's plist in place).
pub fn restore(
    cfg: &Config,
    backup: &Path,
    expected: &[String],
) -> (Vec<String>, Vec<(String, String)>) {
    let (mut done, mut failed) = (Vec::new(), Vec::new());
    for n in names(cfg) {
        let have = backup.join(format!("{}.plist", label(n))).exists()
            || backup.join(format!("{}.plist.created", label(n))).exists();
        if !have && expected.iter().any(|e| e == n) {
            failed.push((
                n.to_string(),
                "the saved copy is missing: kept the live plist".into(),
            ));
            continue;
        }
        let dst = path(cfg, n);
        if backup.join(format!("{}.plist.created", label(n))).is_file() {
            // The switch created it: the old release had none.
            if is_link(&dst) {
                failed.push((n.to_string(), "a symlink".into()));
            } else if dst.exists() {
                match std::fs::remove_file(&dst) {
                    Ok(()) => done.push(n.to_string()),
                    Err(e) => failed.push((n.to_string(), e.to_string())),
                }
            }
            continue;
        }
        let saved = backup.join(format!("{}.plist", label(n)));
        let old = match std::fs::read(&saved) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                failed.push((
                    n.to_string(),
                    format!("the saved copy does not read ({e}): kept the live plist"),
                ));
                continue;
            }
        };
        if std::fs::read(&dst).is_ok_and(|h| h == old) {
            continue;
        }
        if old.is_empty() {
            failed.push((
                n.to_string(),
                "the saved copy is empty: kept the live plist".into(),
            ));
            continue;
        }
        if is_link(&dst) {
            failed.push((n.to_string(), "a symlink".into()));
            continue;
        }
        match write_atomic(cfg, &dst, &String::from_utf8_lossy(&old), true) {
            Ok(()) => done.push(n.to_string()),
            Err(e) => failed.push((
                n.to_string(),
                format!("the saved copy was not put back ({e}): kept the live plist"),
            )),
        }
    }
    (done, failed)
}

/// The saved copies are only for a rollback: drop them when the switch ends.
pub fn forget(cfg: &Config, txn: &str) {
    let d = backup_dir(cfg, txn);
    if d.starts_with(crate::layout::dir(cfg)) && d.ends_with(txn) {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// One info line per plist for `verify`: the installed file against what the current release would render
/// (drift: a launchd key the release changed that no update has applied). Never red.
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    let Some(target) = crate::layout::target_of(cfg, "current") else {
        return Vec::new();
    };
    if !source(cfg, &target).is_file() {
        return Vec::new();
    }
    names(cfg)
        .into_iter()
        .filter_map(|n| {
            let have = std::fs::read_to_string(path(cfg, n)).ok()?;
            let (got, detail) = match render(cfg, &target, n) {
                Ok(want) if want == have => ("current", String::new()),
                Ok(_) => (
                    "differs",
                    "the installed plist differs from this release's: the next update rewrites it"
                        .into(),
                ),
                Err(e) => ("unknown", e),
            };
            Some(VerifyLine {
                module: "update".into(),
                check: format!("plist {}", label(n)),
                want: "info".into(),
                got: got.into(),
                ok: got == "current",
                detail,
                ..Default::default()
            })
        })
        .collect()
}
