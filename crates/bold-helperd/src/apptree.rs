//! Which supervisor tree an app's rows run in (step 3b part 3c of `docs/plans/2026-12-21-app-trust.md`). An app whose
//! receipt says `runs_as: pool` (`Tree::of_app`) runs in the apps tree (`co.boldos.appsupd`, each row as the app's
//! own pool user); any other app runs in the main tree as `_boldsvc`. Every place that writes an app's fragment,
//! rebuilds its registry, or starts, stops or reads its rows goes through here, so the two trees never disagree about
//! an app.
//!
//! Only the move (`boldos app isolate`, `appmove.rs`) sets `runs_as: pool`.

use crate::regen::{regen, Regen};
use crate::tree::{Budget, Tree};
use crate::{appfiles, store, Config, Ctx};
use bold_proto::json::{self, Value};
use std::path::PathBuf;
use std::time::Duration;

/// The file a release ships when its helper runs a moved app (`runs_as: pool`) in the apps tree:
/// `<release>/share/features/apps-tree`. The switch refuses a release without it while an app is moved.
pub const APPS_MARK: &str = "share/features/apps-tree";

/// The installed apps whose receipt says their rows run as their pool user (`runs_as: pool`), whether or not this
/// install has an apps tree: their data is the pool user's, and a release that does not know it would run them as
/// `_boldsvc`.
pub fn moved_ids(cfg: &Config) -> Vec<String> {
    appfiles::installed_ids(cfg)
        .into_iter()
        .filter(|id| {
            // Also one whose move is open: only a release that knows moves can finish its rollback.
            crate::appjournal::open_move(cfg, id)
                || appfiles::receipt(cfg, id).is_some_and(|r| crate::appdata::runs_as_pool(&r))
        })
        .collect()
}

/// The installed apps whose rows run in the apps tree.
pub fn pool_ids(cfg: &Config) -> Vec<String> {
    appfiles::installed_ids(cfg)
        .into_iter()
        .filter(|id| Tree::of_app(cfg, id) == Tree::Apps)
        .collect()
}

/// The fragment of an app's rows in its own tree: `registry.d/app-<id>.json` or `apps.d/app-<id>.json`.
pub fn fragment_path(cfg: &Config, id: &str) -> PathBuf {
    Tree::of_app(cfg, id)
        .fragments_dir(cfg)
        .join(format!("app-{id}.json"))
}

/// Rebuild the registry of `id`'s tree and reload that supervisor.
pub fn regen_for(
    ctx: &Ctx,
    txn: Option<&str>,
    id: &str,
    budget: Budget,
) -> Result<Regen, Vec<String>> {
    regen(ctx, Tree::of_app(&ctx.cfg, id), txn, budget)
}

/// Rebuild both trees: the main one always, the apps one when an app runs there or it has fragments (an undo that
/// names no app). The main tree's result is returned; what the apps tree refused, also its reload, is added to it.
pub fn regen_all(ctx: &Ctx, txn: Option<&str>, budget: Budget) -> Result<Regen, Vec<String>> {
    let main = regen(ctx, Tree::Main, txn, budget);
    if !uses_apps_tree(&ctx.cfg) {
        return main;
    }
    match (main, regen(ctx, Tree::Apps, txn, budget)) {
        (Ok(mut main), Ok(apps)) => {
            main.reload = match (main.reload, apps.reload) {
                (Err(a), Err(b)) => Err(format!("{a}; {b}")),
                (a, b) => a.and(b),
            };
            Ok(main)
        }
        (Err(mut p), Ok(apps)) => {
            p.extend(apps.reload.err());
            Err(p)
        }
        (Ok(_), Err(p)) => Err(p),
        (Err(mut p), Err(q)) => {
            p.extend(q);
            Err(p)
        }
    }
}

/// Does the apps tree hold anything: an app runs there, a fragment is in `apps.d`, or `apps.json` still has a row (a
/// rollback just took the last app out, and the regen must clear it)? No apps tree: never.
fn uses_apps_tree(cfg: &Config) -> bool {
    Tree::Apps.exists(cfg)
        && (!pool_ids(cfg).is_empty()
            || std::fs::read_dir(Tree::Apps.fragments_dir(cfg))
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".json"))
            || store::read_json(&Tree::Apps.registry_path(cfg))
                .and_then(|d| {
                    d.field("rows")
                        .and_then(Value::as_arr)
                        .map(|r| !r.is_empty())
                })
                .unwrap_or(false))
}

/// The tree a row runs in: the apps tree when `apps.json` has it, else the main tree.
pub fn of_row(cfg: &Config, row: &str) -> Tree {
    let in_apps = store::read_json(&Tree::Apps.registry_path(cfg))
        .and_then(|d| d.field("rows").and_then(Value::as_arr).cloned())
        .unwrap_or_default()
        .iter()
        .any(|r| r.str_of("id").as_deref() == Some(row));
    if in_apps && Tree::Apps.exists(cfg) {
        Tree::Apps
    } else {
        Tree::Main
    }
}

/// `bold-sup status --json` of the main tree, and of the apps tree when an app runs there: the children of both, or
/// None when a tree that should answer does not (a stop is never sent after a failed read: the status read made for a
/// stop passes `Budget::Long`).
pub fn children_with(cfg: &Config, budget: Budget) -> Option<Vec<Value>> {
    let mut kids = Tree::Main.children(cfg, budget)?;
    if uses_apps_tree(cfg) {
        kids.extend(Tree::Apps.children(cfg, budget)?);
    }
    Some(kids)
}

const START_TIMEOUT: Duration = Duration::from_secs(120);

/// `bold-sup status --json` (as root): the children, or None when it does not answer. A read that only reports:
/// `Budget::Short`.
pub(crate) fn sup_children(cfg: &Config) -> Option<Vec<Value>> {
    children_with(cfg, Budget::Short)
}

/// `bold-sup start|stop <row> --json` as root. Err: why the row did not get there.
pub(crate) fn sup_row(cfg: &Config, verb: &str, row: &str) -> Result<(), String> {
    sup_row_with(cfg, verb, row, Budget::for_verb(Some(verb)))
}

/// `sup_row` with the caller's budget for `launchctl print`. An operation that stops a row and starts it again
/// (`expose.lan`, the LAN `expose.off`, their undo) passes `Budget::Long` for both (round-8 review, H1, 2026-12-14):
/// the stop is recorded as a stop by request (persisted), so a start refused at 5 s left the row held stopped, also
/// across reboots.
pub(crate) fn sup_row_with(
    cfg: &Config,
    verb: &str,
    row: &str,
    budget: Budget,
) -> Result<(), String> {
    match sup_row_sent(cfg, verb, row, budget) {
        Ok(None) => Ok(()),
        Ok(Some(unsaved)) | Err((unsaved, _)) => Err(unsaved),
    }
}

/// The rows the supervisor holds stopped by request (`userStopped`: `svc.stop`, `app.stop`, a drain). A change that
/// stops rows itself reads this before its first stop: after it, its own stops read the same.
pub(crate) fn held_stopped(children: &[Value]) -> Vec<String> {
    children
        .iter()
        .filter(|c| c.get("userStopped").and_then(Value::as_bool) == Some(true))
        .filter_map(|c| c.str_of("id"))
        .collect()
}

/// Does `row` need a stop: the supervisor has it, and it is not down by request already? (A second stop would take a
/// drained row out of its drain.)
pub(crate) fn needs_stop(children: &[Value], row: &str) -> bool {
    children.iter().any(|c| {
        c.str_of("id").as_deref() == Some(row)
            && !(c.get("userStopped").and_then(Value::as_bool) == Some(true)
                && c.str_of("state").as_deref() == Some("stopped"))
    })
}

/// Start `row` for a change (an upgrade, a rollback), not for a person. A stop by request that comes while the row
/// starts is a person's: it stands, and is no failure of the change.
pub(crate) fn start_row(cfg: &Config, row: &str, budget: Budget) -> Result<(), String> {
    match sup_row_sent(cfg, "start", row, budget) {
        Ok(None) | Err((_, true)) => Ok(()),
        Ok(Some(why)) | Err((why, _)) => Err(why),
    }
}

/// `sup_row` that tells a done-but-unsaved call (`Ok(Some(why))`: the supervisor acted) from one it did not take.
/// `Err((why, recorded))`: `recorded` when the supervisor recorded the stop all the same (round-7 review, Astra N8,
/// 2026-12-14): a stop it took but that did not reach `down` in time, or whose `down` it could not send, answers
/// `ok: false` with a `persisted` field (true or false): the row is stopped by request from then on. For a start: the
/// supervisor took it (which clears a stop by request), and its `child` is stopped by request again.
pub(crate) fn sup_row_sent(
    cfg: &Config,
    verb: &str,
    row: &str,
    budget: Budget,
) -> Result<Option<String>, (String, bool)> {
    let o = call_row(cfg, &[verb, row, "--json"], row, START_TIMEOUT, budget);
    let doc = json::parse(o.stdout.trim()).ok();
    let ok = doc
        .as_ref()
        .and_then(|d| d.field("ok"))
        .and_then(Value::as_bool)
        == Some(true);
    if o.success() && ok {
        // A stop the supervisor did but could not save in its state.json (round-2 #13, 2026-12-14): the row is down
        // now, but a supervisor restart before its next good write would start it again. The caller says so.
        if let Some(e) = doc.as_ref().and_then(|d| d.str_of("persistError")) {
            return Ok(Some(format!(
                "{verb} {row}: done, but the supervisor could not save it ({e}); it tries again each tick, and a restart of the supervisor before then forgets it"
            )));
        }
        return Ok(None);
    }
    let recorded = match verb {
        "stop" => doc
            .as_ref()
            .and_then(|d| d.get("persisted"))
            .and_then(Value::as_bool)
            .is_some(),
        "start" => doc
            .as_ref()
            .and_then(|d| d.field("child"))
            .is_some_and(|c| !held_stopped(std::slice::from_ref(c)).is_empty()),
        _ => false,
    };
    let why = doc
        .and_then(|d| d.str_of("error"))
        .unwrap_or_else(|| format!("{} {}", o.why(), o.stderr_tail()));
    Err((format!("{verb} {row}: {why}"), recorded))
}

/// A supervisor verb about one row (`start`, `stop`, ...), sent to the row's tree.
pub fn call_row(
    cfg: &Config,
    words: &[&str],
    row: &str,
    timeout: Duration,
    budget: Budget,
) -> crate::exec::Outcome {
    of_row(cfg, row).call(cfg, words, timeout, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn rig(tag: &str) -> (Config, PathBuf) {
        let root = std::env::temp_dir().join(format!("bh-apptree-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/receipts")).unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        (cfg, root)
    }

    #[test]
    fn an_app_is_in_the_main_tree_until_its_receipt_says_pool() {
        let (cfg, root) = rig("of");
        let rc = |id: &str, extra: &str| {
            std::fs::write(
                appfiles::receipt_path(&cfg, id),
                format!(r#"{{"id":"{id}"{extra}}}"#),
            )
            .unwrap()
        };
        rc("old", "");
        rc("moved", r#","runs_as":"pool""#);
        assert_eq!(Tree::of_app(&cfg, "old"), Tree::Main);
        assert_eq!(Tree::of_app(&cfg, "none"), Tree::Main, "no receipt");
        assert_eq!(Tree::of_app(&cfg, "moved"), Tree::Apps);
        assert_eq!(pool_ids(&cfg), ["moved"]);
        assert!(fragment_path(&cfg, "old").ends_with("registry/registry.d/app-old.json"));
        assert!(fragment_path(&cfg, "moved").ends_with("registry/apps.d/app-moved.json"));
        // A row is in the apps tree only when apps.json has it, and only where there is an apps tree.
        std::fs::create_dir_all(Tree::Apps.registry_path(&cfg).parent().unwrap()).unwrap();
        std::fs::write(
            Tree::Apps.registry_path(&cfg),
            r#"{"rows":[{"id":"moved-row"}]}"#,
        )
        .unwrap();
        assert_eq!(of_row(&cfg, "moved-row"), Tree::Apps);
        assert_eq!(of_row(&cfg, "old-row"), Tree::Main);
        let mut ws = cfg.clone();
        ws.profile = crate::Profile::Workstation;
        assert_eq!(of_row(&ws, "moved-row"), Tree::Main);
        assert!(uses_apps_tree(&cfg) && !uses_apps_tree(&ws));
        let _ = std::fs::remove_dir_all(&root);
    }
}
