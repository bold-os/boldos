//! The root supervisor tree (`co.boldos.rootsupd`, `docs/parts/supervisor.md`, "The root tree"): a second `bold-sup
//! daemon`, tree `root`, that runs as root and runs only BoldOS's own root jobs (the battery controller).
//!
//! The rules, in code:
//! - Only helperd writes the tree's registry, `<state>/registry/root.json`, and only from fragments in
//!   `<state>/registry/root.d/<module>.json` (root-owned). A fragment counts only when its source is a module whose
//!   manifest says `registry_tree = "root"` (`Manifest::root_tree`, which `parse` allows only with `[grants] root`).
//! - An app can never reach it: the main registry's `merge` refuses any row that names the root tree, and an app's
//!   fragments go to the main registry only.
//! - A root row's `run[0]` is a file inside the installed BoldOS release, never under `components/` (third-party
//!   binaries) and never an owner path. `merge` refuses any other.
//! - The supervisor refuses every state-changing verb unless the peer is root (`--svc-uid 0`).
//!
//! `reconcile` installs the daemon on a box whose update was switched by a helperd that did not know it, as the
//! lifeboat's `reconcile` does.

use crate::plists::Reconciled;
use crate::registry;
use crate::tree::{Budget, Tree};
use crate::{layout, store, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::VerifyLine;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The modules whose manifest puts a fragment in the root tree.
pub fn allowed_sources(cfg: &Config) -> Vec<String> {
    crate::manifest::load_all(&cfg.modules)
        .modules
        .into_iter()
        .filter(|m| m.root_tree)
        .map(|m| m.name)
        .collect()
}

/// Is `run0` a file inside the installed release (`/Library/BoldOS`, or the release root a test uses), and not in
/// `components/`?
pub fn run_ok(run0: &str, roots: &[PathBuf]) -> bool {
    registry::run_root_ok(run0, roots)
        && !roots
            .iter()
            .any(|r| Path::new(run0).starts_with(r.join("components")))
}

/// Join the root fragments `(source, text)` into the root tree's registry, or return every problem. Pure. `allowed`
/// are the sources a manifest names; `roots` the release roots `run[0]` may sit under. Every row gets `"tree":"root"`
/// (a row naming another tree is refused) and `"managed":"sup"` (any other value is refused).
pub fn merge(
    frags: &[(String, String)],
    allowed: &[String],
    roots: &[PathBuf],
) -> Result<Value, Vec<String>> {
    let source_ok = |source: &str| {
        if allowed.iter().any(|a| a == source) {
            Ok(())
        } else {
            Err("not a module whose manifest says registry_tree = \"root\"".into())
        }
    };
    let row = |_: &str, row: &Value| {
        let run = registry::run_of(row).unwrap_or_default();
        match run.first() {
            None => return Err("run must be a non-empty array of strings".into()),
            Some(p) if !run_ok(p, roots) => {
                return Err(format!(
                    "run[0] '{p}' is not a file inside the installed BoldOS release (not components/, no '.' or '..')"
                ))
            }
            Some(_) => {}
        }
        // `run[0]` is not the only thing a row executes or lets a caller steer: `env` (DYLD_*, BOLD_POWER_BIN), `cwd`
        // and a probe's `cmd` (a ready or health command) all run as root. A root row sets none of them.
        let cmd = |probe: &str| row.get(probe).and_then(|p| p.get("cmd")).is_some();
        let steers = [
            ("env", row.get("env").is_some()),
            ("cwd", row.get("cwd").is_some()),
            ("ready.cmd", cmd("ready")),
            ("health.cmd", cmd("health")),
        ];
        if let Some((what, _)) = steers.iter().find(|(_, on)| *on) {
            return Err(format!(
                "a root row may not set {what} (it would run or steer a program as root)"
            ));
        }
        // A root row runs as root: a user or group of its own belongs to the apps tree, whose merge sets them.
        if let Some(k) = registry::own_user(row) {
            return Err(format!("a root row may not set {k}"));
        }
        if row
            .str_of("tree")
            .is_some_and(|t| t != bold_proto::paths::ROOT_TREE)
        {
            return Err("a root row's tree is root".into());
        }
        if row.str_of("managed").is_some_and(|m| m != "sup") {
            return Err("a root row is managed by sup".into());
        }
        let mut row = row.clone();
        row.set("tree", s(bold_proto::paths::ROOT_TREE));
        row.set("managed", s("sup"));
        Ok(row)
    };
    registry::join(Vec::new(), frags, source_ok, row)
}

/// The id of the root row that holds charging off (`modules/battery/row.json`).
const BATTERY_ROW: &str = "battery";

/// The launcher of `bold-power` (it execs `current/bin/bold-power`): the program `root_tree_stop` of the uninstall
/// script runs as its last act.
pub fn power_exe(cfg: &Config) -> PathBuf {
    cfg.boldos_root.join("bin/bold-power")
}

/// The programs `charge_on_fallback` tries, in order: the launcher (it execs `current/bin/bold-power`), then each
/// release's own `bold-power`, newest name first. After a rollback to a release that has no native family, `current`
/// cannot release a native limit; a newer release's binary can.
fn power_candidates(cfg: &Config) -> Vec<PathBuf> {
    let mut out = vec![power_exe(cfg)];
    let mut rels: Vec<PathBuf> = std::fs::read_dir(cfg.boldos_root.join("releases"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join("bin/bold-power"))
        .filter(|p| p.is_file())
        .collect();
    rels.sort();
    rels.reverse();
    out.extend(rels);
    out
}

/// The invariant's last resort: `bold-power charge set on`, run by helperd itself. Only when the root registry has
/// the battery row (no row, nothing holds charging off). `Ok(true)` ran it, `Ok(false)` no battery row, `Err` it failed.
/// If the launcher's `bold-power` fails, the releases' own binaries are tried too (as the dead-man fire script does).
/// A downgrade to a release before the native family leaves a native limit held: undo it with `sudo bold-power charge
/// release` from a newer release, or in System Settings > Battery.
pub fn charge_on_fallback(cfg: &Config) -> Result<bool, String> {
    if !row_ids(cfg).iter().any(|i| i == BATTERY_ROW) {
        return Ok(false);
    }
    let mut last = String::new();
    for exe in power_candidates(cfg) {
        let o = crate::exec::run(
            &exe,
            &["charge", "set", "on"],
            &cfg.state,
            Duration::from_secs(30),
        );
        if o.success() {
            return Ok(true);
        }
        last = format!("bold-power charge set on {} {}", o.why(), o.stderr_tail());
    }
    Err(last)
}

/// `Tree::shutdown` for a caller that goes on to boot the daemon out, whatever the answer: when the tree did not confirm
/// that its rows stopped (timeout, no socket, an error), helperd turns charging on itself (`charge_on_fallback`), so
/// a battery row that never got its SIGTERM cannot leave charging held off. Never fails; the outcome is logged,
/// audited and sent as one event. Call this before EVERY bootout of `co.boldos.rootsupd`.
pub fn stop_before_bootout(ctx: &Ctx) {
    let cfg = &ctx.cfg;
    let Err(why) = Tree::Root.shutdown(cfg) else {
        return;
    };
    bold_proto::logeln!("bold-helperd: root tree shutdown before bootout: {why}");
    let (sev, how) = match charge_on_fallback(cfg) {
        Ok(true) => (Sev::Warn, "charging turned on by helperd".to_string()),
        Ok(false) => (Sev::Warn, "no battery row, nothing to release".to_string()),
        Err(e) => (Sev::Error, format!("charging NOT confirmed on: {e}")),
    };
    let msg = format!("rootsup.shutdown -> not confirmed ({how})");
    let data = obj(vec![("why", s(&why)), ("fallback", s(&how))]);
    if let Err(e) = ctx.audit(&msg, None, data.clone()) {
        bold_proto::logeln!("bold-helperd: audit write failed: {e}");
    }
    ctx.event("rootsup.shutdown", sev, &msg, None, data, None);
}

/// The ids of the rows in `root.json` (empty when the file is missing or has none).
pub fn row_ids(cfg: &Config) -> Vec<String> {
    store::read_json(&Tree::Root.registry_path(cfg))
        .and_then(|d| d.field("rows").and_then(Value::as_arr).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r.str_of("id"))
        .collect()
}

/// `boldos status`: the root tree, read from files only (never a supervisor call). `installed` is the plist.
pub fn view(cfg: &Config) -> Value {
    obj(vec![
        ("label", s(&crate::plists::label("rootsupd"))),
        ("tree", s(bold_proto::paths::ROOT_TREE)),
        (
            "installed",
            json::b(crate::plists::path(cfg, "rootsupd").exists()),
        ),
        ("rows", arr(row_ids(cfg).iter().map(|i| s(i)).collect())),
    ])
}

/// What `boldos status` counts: the root tree's services, a registered one that the supervisor does not have as `absent`.
/// None: the supervisor does not answer. No rows registered: no supervisor call.
pub(crate) fn children(cfg: &Config) -> Option<Vec<Value>> {
    let ids = row_ids(cfg);
    if ids.is_empty() || !Tree::Root.exists(cfg) {
        return Some(Vec::new());
    }
    let mut c = Tree::Root.children(cfg, Budget::Short)?;
    for id in ids {
        if !c.iter().any(|x| x.str_of("id").as_deref() == Some(&id)) {
            c.push(obj(vec![("id", s(&id)), ("state", s("absent"))]));
        }
    }
    Some(c)
}

/// `boldos verify` and the dashboard's services list: one line per row of the root tree, read-only (no verb of
/// helperd changes a root row; only the root supervisor's own client does, and only as root). No rows registered: no
/// lines, and no supervisor call.
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    verify_lines_with(cfg, Budget::Short)
}

/// `verify_lines` with the caller's budget for the supervisor read. The update passes `Budget::Long`, as for the app rows.
pub fn verify_lines_with(cfg: &Config, budget: Budget) -> Vec<VerifyLine> {
    let ids = row_ids(cfg);
    if ids.is_empty() {
        return Vec::new();
    }
    let children = Tree::Root.children(cfg, budget);
    let line = |id: &str, got: &str, ok: bool, detail: String| {
        let check = format!("root.row.{id}");
        VerifyLine::new("services", check, "running", got, ok, detail)
    };
    ids.iter()
        .map(|id| match &children {
            None => line(
                id,
                "unknown",
                false,
                "the root supervisor does not answer (co.boldos.rootsupd)".into(),
            ),
            Some(c) => match c.iter().find(|x| x.str_of("id").as_deref() == Some(id)) {
                Some(x) => {
                    let st = x.str_of("state").unwrap_or_else(|| "unknown".into());
                    line(
                        id,
                        &st,
                        st == "running",
                        x.str_of("why").unwrap_or_default(),
                    )
                }
                None => line(
                    id,
                    "absent",
                    false,
                    "not one of the root supervisor's services".into(),
                ),
            },
        })
        .collect()
}

/// The battery module wrote its own LaunchDaemon, `co.boldos.battery`, before the root tree existed. Once the running
/// release carries the module that makes a row of the root tree (so a switch that rolled back to the old release does
/// not lose its daemon), the old daemon goes: it is booted out (the controller turns charging back on as it stops),
/// its plist and receipts are removed. A box that ran that daemon limited its charge on purpose, so `laptop.use` is
/// first set to `stationary` (when it is still `auto`), or the module would stop applying to this MacBook. The row
/// itself is the module's `apply`, which asks a person. Only a plist whose first program is BoldOS's own launcher; any
/// other is left. Returns the one line to tell the owner, or None when there was nothing to do.
pub fn retire_old_battery(cfg: &Config) -> Option<String> {
    if !Tree::Root.exists(cfg) || !allowed_sources(cfg).iter().any(|m| m == "battery") {
        return None;
    }
    let label = format!("{}.battery", layout::NAMESPACE);
    let plist = cfg.launch_daemons.join(format!("{label}.plist"));
    let m = std::fs::symlink_metadata(&plist).ok()?;
    if m.file_type().is_symlink() {
        return None;
    }
    let text = std::fs::read_to_string(&plist).ok()?;
    let first = text
        .split_once("ProgramArguments")
        .and_then(|(_, rest)| rest.split_once("<string>"))
        .and_then(|(_, rest)| rest.split_once("</string>"))
        .map(|(p, _)| p.trim().to_string())?;
    if first != cfg.boldos_root.join("bin/boldos").to_string_lossy() {
        return None;
    }
    let mut note = String::new();
    if let Some(p) = crate::prefs::spec("laptop.use") {
        if crate::prefs::value(&crate::prefs::read(&cfg.state), &p) == "auto" {
            match crate::prefs::set(
                &cfg.state,
                &p,
                "stationary",
                &bold_proto::time::fmt_ts(bold_proto::time::now_ms()),
            ) {
                Ok(_) => {
                    note = " laptop.use is now stationary (this Mac ran the charge limit).".into()
                }
                Err(e) => {
                    return Some(format!(
                        "old battery daemon left: laptop.use was not recorded: {e}"
                    ))
                }
            }
        }
    }
    let _ = crate::deadman::launchctl(cfg, &["bootout", &format!("system/{label}")]);
    let _ = std::fs::remove_file(&plist);
    // Its status folder, from when the controller kept it under /var/boldos (now /var/boldos-root/battery).
    let old_dir = cfg.svc_root.join("battery");
    if std::fs::symlink_metadata(&old_dir).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(&old_dir);
    }
    for r in ["launchd", "plist"] {
        let _ = std::fs::remove_file(cfg.state.join("receipts").join(format!("{r}-{label}.json")));
    }
    Some(format!(
        "the old battery daemon ({label}) is removed;{note} run `boldos module repair battery` to start its row in the root tree"
    ))
}

/// Install the root supervisor when the current release ships it and this box has none (`plists::reconcile`). Its folders
/// are checked at every call.
pub fn reconcile(ctx: &Ctx) -> Reconciled {
    let cfg = &ctx.cfg;
    if let Some(msg) = retire_old_battery(cfg) {
        ctx.event(
            "rootsup.reconcile",
            Sev::Warn,
            &msg,
            None,
            obj(vec![("result", s("old-battery-retired"))]),
            None,
        );
    }
    if !Tree::Root.exists(cfg) {
        return Reconciled::NotShipped;
    }
    let out = crate::plists::reconcile(cfg, Tree::Root.daemon(), |_| {
        let made = Tree::Root.ensure_layout(cfg);
        made.map_err(|e| format!("folders: {e}"))
    });
    crate::plists::reconcile_event(ctx, "rootsup.reconcile", "root supervisor", &out, vec![]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(source: &str, text: &str) -> (String, String) {
        (source.to_string(), text.to_string())
    }
    fn roots() -> Vec<PathBuf> {
        vec![PathBuf::from("/Library/BoldOS")]
    }
    fn allowed() -> Vec<String> {
        vec!["battery".to_string()]
    }
    const GOOD: &str = r#"{"format":1,"rows":[{"id":"battery","kind":"server","run":["/Library/BoldOS/bin/boldos","battery","run"]}]}"#;

    #[test]
    fn a_module_row_inside_the_release_joins_the_root_tree() {
        let doc = merge(&[f("battery", GOOD)], &allowed(), &roots()).unwrap();
        let row = &doc.field("rows").and_then(Value::as_arr).unwrap()[0];
        assert_eq!(row.str_of("tree").as_deref(), Some("root"));
        assert_eq!(row.str_of("managed").as_deref(), Some("sup"));
    }

    /// The fragment the cpu module writes (`modules/cpu/row.json`) is what the merge
    /// accepts, as written: the row of docs/plans/2026-12-19-cpu-root-row.md needed no change for the merge.
    #[test]
    fn the_cpu_modules_row_joins_the_root_tree_as_written() {
        let text = include_str!("../../../modules/cpu/row.json");
        let doc = merge(&[f("cpu", text)], &["cpu".to_string()], &roots()).unwrap();
        let rows = doc.field("rows").and_then(Value::as_arr).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.str_of("id").as_deref(), Some("cpu-ledger"));
        assert_eq!(row.str_of("tree").as_deref(), Some("root"));
        assert_eq!(row.str_of("priority").as_deref(), Some("control"));
        let run: Vec<String> = row
            .field("run")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        assert_eq!(
            run,
            [
                "/Library/BoldOS/bin/bold-cpu",
                "daemon",
                "--state",
                "/var/boldos-root/cpu"
            ]
        );
        assert_eq!(row.num_of("rssCapMb"), Some(64.0));
        assert_eq!(row.num_of("stopGraceS"), Some(5.0));
        // Only a module whose manifest says registry_tree = "root" may add it (the battery's allow list does not).
        assert!(merge(&[f("cpu", text)], &allowed(), &roots()).is_err());
    }

    #[test]
    fn a_source_that_is_not_a_root_module_is_refused() {
        // An app fragment (or any module whose manifest does not say registry_tree = "root") cannot add a root row.
        let e = merge(&[f("app-ollama", GOOD)], &allowed(), &roots()).unwrap_err();
        assert!(e[0].contains("registry_tree"), "{e:?}");
        assert!(merge(&[f("battery", GOOD)], &[], &roots()).is_err());
    }

    #[test]
    fn a_root_row_must_run_a_file_inside_the_release() {
        for bad in [
            "/Users/someone/bin/x",
            "~/bin/x",
            "bin/x",
            "/Library/BoldOS/../etc/x",
            "/Library/BoldOS/components/ollama/1/ollama",
            "/Library/BoldOSx/bin/x",
            "/Library/BoldOS",
        ] {
            let t = format!(r#"{{"rows":[{{"id":"r","run":["{bad}"]}}]}}"#);
            assert!(
                merge(&[f("battery", &t)], &allowed(), &roots()).is_err(),
                "{bad}"
            );
        }
        let other_tree =
            r#"{"rows":[{"id":"r","tree":"bold","run":["/Library/BoldOS/bin/boldos"]}]}"#;
        assert!(merge(&[f("battery", other_tree)], &allowed(), &roots()).is_err());
    }

    #[test]
    fn the_old_battery_daemon_is_retired_with_laptop_use_stationary_first() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bhr-old-battery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mods = root.join("modules");
        let m = mods.join("battery");
        std::fs::create_dir_all(&m).unwrap();
        for f in ["apply.sh", "verify.sh", "repair.sh", "remove.sh"] {
            std::fs::write(m.join(f), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(m.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            m.join("module.json"),
            r#"{"name":"battery","presets":["server"],"platforms":["macos"],"registry_fragment":true,"registry_tree":"root",
            "grants":{"root":true},"commands":{"apply":"apply.sh","verify":"verify.sh","repair":"repair.sh","remove":"remove.sh"}}"#,
        )
        .unwrap();
        let mut cfg = Config::under(&root, &mods);
        cfg.svc_root = root.join("svc");
        std::fs::create_dir_all(&cfg.launch_daemons).unwrap();
        std::fs::create_dir_all(&cfg.state).unwrap();
        std::fs::create_dir_all(cfg.svc_root.join("battery")).unwrap();
        let plist = cfg.launch_daemons.join("co.boldos.battery.plist");
        let own = |prog: &str| {
            format!("<plist><dict><key>ProgramArguments</key><array><string>{prog}</string><string>battery</string></array></dict></plist>")
        };
        // Another program under the label: left alone, nothing recorded.
        std::fs::write(&plist, own("/usr/local/bin/other")).unwrap();
        assert!(retire_old_battery(&cfg).is_none() && plist.exists());
        // BoldOS's own launcher: the pref is set first, then the plist goes.
        std::fs::write(
            &plist,
            own(&cfg.boldos_root.join("bin/boldos").to_string_lossy()),
        )
        .unwrap();
        std::fs::set_permissions(&plist, std::fs::Permissions::from_mode(0o644)).unwrap();
        let msg = retire_old_battery(&cfg).expect("retired");
        assert!(
            msg.contains("laptop.use is now stationary") && msg.contains("module repair battery"),
            "{msg}"
        );
        assert!(!plist.exists());
        assert!(
            !cfg.svc_root.join("battery").exists(),
            "the old status folder goes too"
        );
        let d = crate::prefs::read(&cfg.state);
        assert_eq!(crate::prefs::laptop_use(&d), "stationary");
        assert!(retire_old_battery(&cfg).is_none(), "idempotent");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_root_row_sets_no_env_cwd_or_probe_command() {
        let row = |extra: &str| {
            format!(r#"{{"rows":[{{"id":"r","run":["/Library/BoldOS/bin/boldos"],{extra}}}]}}"#)
        };
        for bad in [
            r#""env":{"DYLD_INSERT_LIBRARIES":"/tmp/x"}"#,
            r#""cwd":"/tmp""#,
            r#""ready":{"cmd":["/tmp/x"]}"#,
            r#""health":{"cmd":["/tmp/x"]}"#,
            r#""user":901,"group":1"#,
        ] {
            let e = merge(&[f("battery", &row(bad))], &allowed(), &roots()).unwrap_err();
            assert!(e[0].contains("may not set"), "{bad}: {e:?}");
        }
        // A port probe runs nothing: it stays allowed.
        assert!(merge(
            &[f("battery", &row(r#""ready":{"port":1234}"#))],
            &allowed(),
            &roots()
        )
        .is_ok());
    }

    #[test]
    fn the_main_registry_refuses_a_row_that_targets_the_root_tree() {
        // An app's fragment goes through `registry::merge`; naming the root tree is refused there.
        let app = r#"{"rows":[{"id":"ollama","tree":"root","run":["/Library/BoldOS/components/ollama/1/ollama"]}]}"#;
        let e = registry::merge(&[f("app-ollama", app)], &[]).unwrap_err();
        assert!(e.iter().any(|p| p.contains("root tree")), "{e:?}");
        // Without the tree key the same row is an ordinary app row.
        let plain = app.replace(r#""tree":"root","#, "");
        assert!(registry::merge(&[f("app-ollama", &plain)], &[]).is_ok());
    }
}
