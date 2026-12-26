//! The supervisor's registry (`docs/history/architecture-v0.1.md` section 7). helperd owns the fragments
//! `<state>/registry/registry.d/<source>.json` (core rows, one file per app), each `{"rows":[...]}`.
//! `merge` (the main tree's; `join` is the part the other trees share) is pure: it joins the fragments in source-name order into `{"format":1,"rows":[...]}`, or
//! returns every problem it found. helperd's `regen` reads the fragments, merges them, writes `registry.json`
//! atomically (0644) and then asks the supervisor to reload.
//!
//! A refused row refuses the whole registry: nothing is written, and the last good `registry.json` stays.
//! The supervisor's own last-good rule is the second guard.

use crate::exec::{self, Outcome};
use crate::Config;
use bold_proto::json::{self, arr, obj, Value};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Every first-party and verified third-party binary lives under this root (section 12).
pub const INSTALL_ROOT: &str = bold_proto::paths::INSTALL;
/// The supervisor client: the stable launcher of the current release.
pub const SUP_EXE: &str = bold_proto::paths::SUP_EXE;
/// `_boldsvc`'s home, the supervisor's root and `HOME` in the appliance profile (`Config::svc_home`, `svc_root`).
pub const SVC_HOME: &str = bold_proto::paths::DATA;

pub fn dir(cfg: &Config) -> PathBuf {
    cfg.state.join("registry")
}

/// The supervisor's rule for an id: 1 to 64 bytes of `a-z`, `0-9`, `.` and `-`, starting with a letter
/// (`bold_proto::ident::id_ok`, the one definition).
pub fn valid_id(id: &str) -> bool {
    bold_proto::ident::id_ok(id)
}

/// An absolute path with no `.` or `..` component.
fn plain_abs(p: &str) -> bool {
    p.starts_with('/') && !p.split('/').any(|seg| seg == ".." || seg == ".")
}

/// Is `run0` strictly under one of the roots? Compared by component, so `/Library/BoldOSx` is not under
/// `/Library/BoldOS`.
pub fn run_root_ok(run0: &str, roots: &[PathBuf]) -> bool {
    if !plain_abs(run0) {
        return false;
    }
    let p = Path::new(run0);
    roots.iter().any(|r| {
        p != r.as_path() && p.starts_with(r) && p.components().count() > r.components().count()
    })
}

/// The roots `run[0]` may sit under, `/Library/BoldOS` and `extra`, and a problem for each `extra` that is not one.
pub fn run_roots(extra: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    let mut problems = Vec::new();
    let mut roots = vec![PathBuf::from(INSTALL_ROOT)];
    for r in extra {
        let t = r.to_string_lossy();
        if plain_abs(&t) && r.components().any(|c| matches!(c, Component::Normal(_))) {
            roots.push(r.clone());
        } else {
            problems.push(format!("allowed root '{t}' is not a plain absolute path"));
        }
    }
    (roots, problems)
}

/// Join the fragments `(source, text)` into one registry document, or return every problem (`problems` are the
/// caller's own, first). Pure. The order is stable: sources by name, then rows in their fragment's order.
///
/// Every tree's merge is this one with two rules of its own: `source_ok` says whose fragments count, `row` checks one
/// row (its id is already sound) and returns it as the registry gets it. What holds in each tree is here: a sound
/// source name, JSON of format 1 with a rows array, rows that are objects with a sound id, no id twice.
pub fn join(
    mut problems: Vec<String>,
    frags: &[(String, String)],
    source_ok: impl Fn(&str) -> Result<(), String>,
    row: impl Fn(&str, &Value) -> Result<Value, String>,
) -> Result<Value, Vec<String>> {
    let mut order: Vec<&(String, String)> = frags.iter().collect();
    order.sort_by(|a, b| a.0.cmp(&b.0));
    let mut rows: Vec<Value> = Vec::new();
    let mut seen: Vec<(String, &str)> = Vec::new(); // (id, source)
    for (source, text) in order {
        let sound = source_ok(source).and_then(|()| {
            if valid_id(source) {
                Ok(())
            } else {
                Err("the name is not a valid source id".into())
            }
        });
        if let Err(e) = sound {
            problems.push(format!("fragment '{source}': {e}"));
            continue;
        }
        let doc = match json::parse(text) {
            Ok(d) => d,
            Err(e) => {
                problems.push(format!("{source}: not JSON: {e}"));
                continue;
            }
        };
        if doc.get("format").is_some_and(|f| f.as_i64() != Some(1)) {
            problems.push(format!("{source}: unknown format (want 1)"));
            continue;
        }
        let Some(list) = doc.field("rows").and_then(Value::as_arr) else {
            problems.push(format!("{source}: no rows array"));
            continue;
        };
        for (i, r) in list.iter().enumerate() {
            let id = r.str_of("id");
            let at = format!("{source}: row {i} ({})", id.as_deref().unwrap_or("no id"));
            if r.as_obj().is_none() {
                problems.push(format!("{at}: not an object"));
                continue;
            }
            let Some(id) = id.filter(|i| valid_id(i)) else {
                problems.push(format!("{at}: no valid id"));
                continue;
            };
            let r = match row(source, r) {
                Ok(r) => r,
                Err(e) => {
                    problems.push(format!("{at}: {e}"));
                    continue;
                }
            };
            if let Some((_, first)) = seen.iter().find(|(i, _)| *i == id) {
                problems.push(format!("duplicate id '{id}' in {first} and {source}"));
                continue;
            }
            seen.push((id, source));
            rows.push(r);
        }
    }
    if problems.is_empty() {
        Ok(obj(vec![("format", json::n(1)), ("rows", arr(rows))]))
    } else {
        Err(problems)
    }
}

/// The main tree's registry from its fragments. `extra_roots` adds roots for `run[0]` besides `/Library/BoldOS`.
pub fn merge(frags: &[(String, String)], extra_roots: &[PathBuf]) -> Result<Value, Vec<String>> {
    let (roots, problems) = run_roots(extra_roots);
    let row = |_: &str, row: &Value| {
        // The root tree (`co.boldos.rootsupd`) is BoldOS's own: no app or core fragment of this registry may name
        // it. Its rows come only from `rootsup::merge`, from modules whose manifest says so.
        if row.str_of("tree").as_deref() == Some(bold_proto::paths::ROOT_TREE) {
            return Err("the root tree belongs to BoldOS's own modules; no app or fragment of this registry may target it".into());
        }
        // The apps tree's rows come only from `appsup::merge`, which sets each row's user to its app's own pool
        // user. A row here naming that tree, or a user of its own, would skip that rule.
        if row.str_of("tree").as_deref() == Some(bold_proto::paths::APPS_TREE) {
            return Err("the apps tree's rows come only from the apps registry (each as its app's own user)".into());
        }
        if let Some(k) = own_user(row) {
            return Err(format!(
                "a row may not set {k}: only the apps registry gives a row a user (its app's own)"
            ));
        }
        run_ok(row, &roots)?;
        Ok(row.clone())
    };
    join(problems, frags, |_| Ok(()), row)
}

/// The key with which a fragment's row picks its own user or group. No tree lets it.
pub fn own_user(row: &Value) -> Option<&'static str> {
    ["user", "group"].into_iter().find(|k| row.get(k).is_some())
}

/// `row`'s `run`, when it is an array of strings (it may be empty).
pub fn run_of(row: &Value) -> Option<Vec<String>> {
    let run = row.field("run").and_then(Value::as_arr)?;
    run.iter().map(|x| x.as_str().map(String::from)).collect()
}

/// Does an app's or a core row run a program under one of `roots`? A sandboxed row (`bold_proto::sandbox`) starts
/// through `sandbox-exec` in the one shape `wrap` makes; the program after the wrapper is held to the same roots as any
/// `run[0]`.
pub fn run_ok(row: &Value, roots: &[PathBuf]) -> Result<(), String> {
    let run = run_of(row).unwrap_or_default();
    let program = match bold_proto::sandbox::split(&run) {
        Some(w) => w?.run,
        None => &run[..],
    };
    match program.first() {
        None => Err("run must be a non-empty array of strings".into()),
        Some(p) if !run_root_ok(p, roots) => Err(format!(
            "run[0] '{p}' is not an absolute path under {} (no '.' or '..')",
            roots
                .iter()
                .map(|r| r.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" or ")
        )),
        Some(_) => Ok(()),
    }
}

/// Production only: a registry path must be owned by root and not writable by group or others.
pub fn root_owned(p: &Path) -> Result<(), String> {
    let m = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if m.uid() != 0 || m.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must be owned by root and not group or world writable (uid {}, mode {:o})",
            p.display(),
            m.uid(),
            m.mode() & 0o7777
        ));
    }
    Ok(())
}

/// The fragments in `fdir` (a tree's folder under the registry folder) as `(source, text)`: every `<source>.json`, no
/// hidden files. A missing folder is no fragments.
pub fn read_fragments(cfg: &Config, fdir: &Path) -> Result<Vec<(String, String)>, Vec<String>> {
    let entries = match std::fs::read_dir(fdir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(vec![format!("{}: {e}", fdir.display())]),
    };
    let mut problems = Vec::new();
    if !cfg.test_mode {
        for p in [&dir(cfg), fdir] {
            if let Err(e) = root_owned(p) {
                problems.push(e);
            }
        }
    }
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(source) = name.strip_suffix(".json") else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = e.path();
        if !cfg.test_mode {
            if let Err(err) = root_owned(&path) {
                problems.push(err);
                continue;
            }
        }
        match std::fs::read_to_string(&path) {
            Ok(t) => out.push((source.to_string(), t)),
            Err(err) => problems.push(format!("{source}: {err}")),
        }
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(problems)
    }
}

/// Run a prepared command as `_boldsvc` with a clean environment (`env` plus a fixed `PATH`). Test mode never
/// switches uid; production refuses without `--svc-uid` and `--svc-gid`.
pub fn as_svc(cfg: &Config, cmd: Command, env: &[(&str, &str)], timeout: Duration) -> Outcome {
    let ids = if cfg.test_mode {
        None
    } else {
        let (Some(uid), Some(gid)) = (cfg.svc_uid, cfg.svc_gid) else {
            return Outcome {
                spawn_error: Some(
                    "no --svc-uid and --svc-gid: helperd runs this only as _boldsvc".to_string(),
                ),
                ..Outcome::default()
            };
        };
        Some((uid, gid))
    };
    exec::run_as(cmd, ids, env.iter().copied(), timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json::s;

    fn f(source: &str, text: &str) -> (String, String) {
        (source.to_string(), text.to_string())
    }

    fn ids(doc: &Value) -> Vec<String> {
        doc.field("rows")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .filter_map(|r| r.str_of("id"))
            .collect()
    }

    #[test]
    fn merges_in_source_order_then_row_order() {
        let frags = [
            f(
                "ollama",
                r#"{"rows":[{"id":"ollama","run":["/Library/BoldOS/components/ollama/1/ollama","serve"]}]}"#,
            ),
            f(
                "core",
                r#"{"format":1,"rows":[{"id":"canary","run":["/Library/BoldOS/bin/bold-canary"]},{"id":"agent","run":["/Library/BoldOS/bin/a"]}]}"#,
            ),
        ];
        let doc = merge(&frags, &[]).unwrap();
        assert_eq!(doc.num_of("format"), Some(1.0));
        assert_eq!(ids(&doc), ["canary", "agent", "ollama"]);
        // The same input in another order gives the same bytes.
        let swapped = [frags[1].clone(), frags[0].clone()];
        assert_eq!(
            json::to_string(&merge(&swapped, &[]).unwrap()),
            json::to_string(&doc)
        );
    }

    #[test]
    fn a_duplicate_id_names_both_sources() {
        let frags = [
            f(
                "core",
                r#"{"rows":[{"id":"x","run":["/Library/BoldOS/bin/x"]}]}"#,
            ),
            f(
                "app",
                r#"{"rows":[{"id":"x","run":["/Library/BoldOS/bin/y"]}]}"#,
            ),
        ];
        let p = merge(&frags, &[]).unwrap_err();
        assert_eq!(p, ["duplicate id 'x' in app and core"]);
    }

    #[test]
    fn run0_must_be_under_an_allowed_root() {
        for bad in [
            "/usr/bin/python3",
            "bin/x",
            "/Library/BoldOSx/bin/x",
            "/Library/BoldOS",
            "/Library/BoldOS/../../usr/bin/x",
            "/Library/BoldOS/./bin/x",
        ] {
            let frag = f(
                "core",
                &format!(r#"{{"rows":[{{"id":"a","run":["{bad}"]}}]}}"#),
            );
            let p = merge(&[frag], &[]).unwrap_err();
            assert!(p.len() == 1 && p[0].contains("run[0]"), "{bad}: {p:?}");
        }
        let frag = f(
            "app",
            r#"{"rows":[{"id":"a","run":["/opt/boldapps/a/bin/a"]}]}"#,
        );
        assert!(merge(std::slice::from_ref(&frag), &[]).is_err());
        assert!(merge(&[frag], &[PathBuf::from("/opt/boldapps/a")]).is_ok());
        let p = merge(&[], &[PathBuf::from("/opt/../x")]).unwrap_err();
        assert!(p[0].contains("allowed root"), "{p:?}");
    }

    /// A sandboxed row starts with `sandbox-exec`, in the one shape `bold_proto::sandbox::wrap` makes, and the program
    /// after the wrapper is held to the roots: the wrapper cannot carry a program from elsewhere.
    #[test]
    fn a_sandboxed_run_is_held_to_the_roots_after_the_wrapper() {
        use bold_proto::sandbox;
        let params: Vec<(&str, String)> = sandbox::PARAMS
            .iter()
            .map(|k| (*k, format!("/Library/Application Support/BoldOS/{k}")))
            .collect();
        let frag_of = |run: Vec<String>| {
            let doc = obj(vec![(
                "rows",
                arr(vec![obj(vec![
                    ("id", s("a")),
                    ("run", arr(run.iter().map(|x| s(x)).collect())),
                ])]),
            )]);
            f("app-a", &json::to_string(&doc))
        };
        let prof = "/Library/Application Support/BoldOS/sandbox/a.sb";
        let wrapped =
            |prog: &str| sandbox::wrap(prof, &params, &[prog.to_string(), "serve".into()]).unwrap();
        assert!(merge(&[frag_of(wrapped("/Library/BoldOS/components/a/1/a"))], &[]).is_ok());
        let p = merge(&[frag_of(wrapped("/usr/bin/python3"))], &[]).unwrap_err();
        assert!(p[0].contains("run[0] '/usr/bin/python3'"), "{p:?}");
        let mut inline = wrapped("/Library/BoldOS/components/a/1/a");
        inline[1] = "-p".into();
        let p = merge(&[frag_of(inline)], &[]).unwrap_err();
        assert!(p[0].contains("sandboxed run"), "{p:?}");
        let p = merge(
            &[frag_of(vec![
                sandbox::SANDBOX_EXEC.into(),
                "/usr/bin/true".into(),
            ])],
            &[],
        )
        .unwrap_err();
        assert_eq!(p.len(), 1, "{p:?}");
    }

    #[test]
    fn every_bad_row_is_reported() {
        let frags = [
            f(
                "core",
                r#"{"rows":[{"id":"Bad","run":["/Library/BoldOS/x"]},{"id":"b"},{"id":"c","run":[]},7]}"#,
            ),
            f("app", "not json"),
            f("Up", r#"{"rows":[]}"#),
            f("old", r#"{"format":2,"rows":[]}"#),
        ];
        let p = merge(&frags, &[]).unwrap_err();
        assert_eq!(p.len(), 7, "{p:?}");
        assert!(p.iter().any(|x| x.starts_with("app: not JSON")));
        assert!(p.iter().any(|x| x.contains("'Up'")));
        assert!(p.iter().any(|x| x.contains("row 1 (b): run must be")));
        assert!(p.iter().any(|x| x.contains("row 3 (no id): not an object")));
        assert!(p.iter().any(|x| x.contains("old: unknown format")));
    }

    /// A package app's rows carry `priority: critical` and a timer's `schedule` (`bold_proto::package`); the merge
    /// passes row fields through unread, so it must not refuse them. Who may claim `critical` is decided before a
    /// fragment is written: the catalogue refuses it on a catalogue row, the package parser allows it only within
    /// the grant.
    #[test]
    fn a_package_rows_priority_and_schedule_pass_the_merge() {
        let frags = [f(
            "app-mes",
            r#"{"format":1,"rows":[{"id":"mes-hub","priority":"critical","run":["/Library/BoldOS/components/mes/1734/Payload/bin/hub"]},
              {"id":"mes-beat","kind":"timer","priority":"background","schedule":{"every":60},"run":["/Library/BoldOS/bin/x"]}]}"#,
        )];
        let doc = merge(&frags, &[]).unwrap();
        assert_eq!(ids(&doc), ["mes-hub", "mes-beat"]);
        assert!(json::to_string(&doc).contains(r#""priority":"critical""#));
    }

    #[test]
    fn no_fragments_is_an_empty_registry() {
        assert_eq!(
            json::to_string(&merge(&[], &[]).unwrap()),
            r#"{"format":1,"rows":[]}"#
        );
    }
}
