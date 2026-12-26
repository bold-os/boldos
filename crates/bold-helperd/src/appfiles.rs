//! An app's small files in the state folder: its receipt, whether it is wanted (`config/desired.json`), its stopped
//! marker and its held versions. Read and written here only; nothing here acts on the app.

use crate::store::{self, ni};
use crate::Config;
use bold_proto::catalog::App;
use bold_proto::ident;
use bold_proto::json::{obj, s, Value};
use std::fs;
use std::path::PathBuf;

pub(crate) fn receipt_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("receipts").join(format!("app-{id}.json"))
}

fn desired_path(cfg: &Config) -> PathBuf {
    cfg.state.join("config").join("desired.json")
}

/// The root-owned marker the agent's sh guard checks: present means "stopped on purpose".
pub fn stopped_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("apps").join(format!("{id}.stopped"))
}

/// Create (stop) or delete (start) the marker.
pub(crate) fn set_stopped(cfg: &Config, id: &str, stopped: bool) -> std::io::Result<()> {
    let p = stopped_path(cfg, id);
    if stopped {
        if let Some(d) = p.parent() {
            fs::create_dir_all(d)?;
            fs::set_permissions(d, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        }
        store::write_text(&p, "", 0o644)
    } else {
        match fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

pub fn receipt(cfg: &Config, id: &str) -> Option<Value> {
    store::read_json(&receipt_path(cfg, id))
}

/// The ids with a receipt, sorted.
pub fn installed_ids(cfg: &Config) -> Vec<String> {
    let mut ids: Vec<String> = fs::read_dir(cfg.state.join("receipts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.strip_prefix("app-")?
                .strip_suffix(".json")
                .map(String::from)
        })
        .filter(|id| ident::id_ok(id))
        .collect();
    ids.sort();
    ids
}

/// The desired state of an app: `started`, `stopped`, or None when it is not in `desired.json`.
pub fn desired(cfg: &Config, id: &str) -> Option<String> {
    store::read_json(&desired_path(cfg))?
        .field("apps")?
        .field(id)?
        .str_of("state")
}

/// Every read-modify-write of `desired.json` in this process (round-2 #23, 2026-12-14). Two apps' changes hold only
/// their own app locks, so two stops (or a stop and an install of another app) can write at once; the atomic rename
/// kept the file whole, but the last writer dropped the other's entry.
static DESIRED: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `desired.json` for a change of it, always with an `apps` object; a missing file is an empty one. Err: it is damaged
/// (`store::load_choices`), and nothing may be written over the other apps' choices.
pub(crate) fn load_desired(cfg: &Config) -> std::io::Result<Value> {
    let path = desired_path(cfg);
    let mut doc = store::load_choices(&path)
        .map_err(std::io::Error::other)?
        .unwrap_or_else(|| obj(vec![("v", ni(1))]));
    match doc.get("apps") {
        Some(Value::Obj(_)) => {}
        None => doc.set("apps", obj(vec![])),
        Some(_) => {
            let why = store::damaged(&path, "its apps is not an object");
            return Err(std::io::Error::other(why));
        }
    }
    Ok(doc)
}

/// Set (or with None, drop) one app's desired state. Returns this app's previous state, for an undo (only this
/// app's entry is put back: a whole-file undo would drop another app's change made meanwhile).
pub(crate) fn set_desired(
    cfg: &Config,
    id: &str,
    state: Option<&str>,
) -> std::io::Result<Option<String>> {
    let _one = DESIRED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = desired_path(cfg);
    let mut doc = load_desired(cfg)?;
    let mut apps = match doc.get("apps") {
        Some(Value::Obj(kv)) => kv.clone(),
        _ => Vec::new(),
    };
    let prev = apps
        .iter()
        .find(|(k, _)| k == id)
        .and_then(|(_, v)| v.str_of("state"));
    apps.retain(|(k, _)| k != id);
    if let Some(st) = state {
        apps.push((id.to_string(), obj(vec![("state", s(st))])));
        apps.sort_by(|a, b| a.0.cmp(&b.0));
    }
    doc.set("apps", Value::Obj(apps));
    fs::create_dir_all(path.parent().unwrap_or(&path))?;
    store::write_json(&path, &doc, 0o644)?;
    Ok(prev)
}

pub(crate) fn row_ids(app: &App) -> Vec<String> {
    app.rows.iter().filter_map(|r| r.str_of("id")).collect()
}

/// The rows of an installed app: a package app's from its receipt (the manifest it was installed with), any other
/// app's from the catalogue.
pub(crate) fn installed_rows(cfg: &Config, app: &App) -> Vec<String> {
    if app.package.is_none() {
        return row_ids(app);
    }
    receipt(cfg, &app.id)
        .and_then(|r| r.field("rows").and_then(Value::as_arr).cloned())
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(String::from))
        .filter(|id| ident::id_ok(id))
        .collect()
}

/// The component version an installed app runs, from its app receipt.
pub(crate) fn installed_version(cfg: &Config, id: &str) -> Option<String> {
    receipt(cfg, id)?.field("component")?.str_of("version")
}

/// The versions of app `id` that an automatic upgrade failed to reach: `<state>/apps/<id>.bad-versions` (root, 0644),
/// one line per version, `<version> <BoldOS release>`, in the style of `anchor/bad-versions`. The release is the one
/// whose automatic upgrade failed. The automatic upgrade skips a version held under the release that runs; a new pin
/// is tried as usual, and so is a held version once after a new BoldOS release (a line of an older release, or one
/// with no release, written before 0.1.89): the failure may have been the release's. Any other `app.upgrade` call (a
/// person's, an agent's) removes the file first (`clear_held`).
pub fn held_path(cfg: &Config, id: &str) -> std::path::PathBuf {
    cfg.state.join("apps").join(format!("{id}.bad-versions"))
}

/// Every line of the held file: `(version, release)`; the release is empty on a line written before 0.1.89.
pub(crate) fn held_entries(cfg: &Config, id: &str) -> Vec<(String, String)> {
    std::fs::read_to_string(held_path(cfg, id))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let v = w.next()?.to_string();
            Some((v, w.next().unwrap_or_default().to_string()))
        })
        .collect()
}

/// The versions of `id` held under the release that runs now (`crate::VERSION`).
pub fn held(cfg: &Config, id: &str) -> Vec<String> {
    held_entries(cfg, id)
        .into_iter()
        .filter(|(_, rel)| rel == crate::VERSION)
        .map(|(v, _)| v)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Round-2 #23 (2026-12-14): two apps' changes write `desired.json` at once (each holds only its own app's lock).
    /// Every write must land: before the lock, each read-modify-write could replace the other's entry.
    #[test]
    fn concurrent_desired_writes_lose_nothing() {
        let root = std::env::temp_dir().join(format!("bhdes{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let cfg = Config::under(&root, Path::new("/nonexistent"));
        let ids: Vec<String> = (0..12).map(|i| format!("app{i}")).collect();
        std::thread::scope(|sc| {
            for id in &ids {
                let cfg = &cfg;
                sc.spawn(move || {
                    for st in ["started", "stopped", "started"] {
                        set_desired(cfg, id, Some(st)).unwrap();
                    }
                });
            }
        });
        let lost: Vec<&String> = ids
            .iter()
            .filter(|id| desired(&cfg, id).as_deref() != Some("started"))
            .collect();
        assert!(lost.is_empty(), "lost: {lost:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_damaged_desired_file_is_never_written_over() {
        let root = std::env::temp_dir().join(format!("bhdesbad{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = Config::under(&root, Path::new("/nonexistent"));
        let path = desired_path(&cfg);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for bad in [
            r#"{"v":1,"apps":{"other":{"state":"stopped"}"#,
            "[]",
            r#"{"v":1,"apps":[]}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            let e = set_desired(&cfg, "mes", Some("started")).unwrap_err();
            assert!(e.to_string().contains("repair the file"), "{e}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
