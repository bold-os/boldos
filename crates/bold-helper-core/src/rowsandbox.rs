//! The paths of the row sandbox (`docs/parts/sandbox.md`), shared by helperd's writer (`bold-helperd/src/sandbox.rs`)
//! and the registry's check at regen (helperd's `regen`): a sandboxed run in an app fragment must name the profile
//! and the parameters that helperd derives for that app and row, never others.
//!
//! Also the reader gate (`gate`): a release whose helper cannot read a sandboxed run must not be the rollback
//! target while any fragment holds one. A release that can read them ships `READER_MARK`.

use crate::tree::Tree;
use crate::{Config, Profile};
use bold_proto::json::Value;
use bold_proto::sandbox as sb;
use std::path::{Path, PathBuf};

/// The file a release ships when its helper reads (merges, pulls through, removes) a sandboxed run:
/// `<release>/share/features/sandboxed-runs` (the repo's `share/` is copied into every release).
pub const READER_MARK: &str = "share/features/sandboxed-runs";

/// Does this install sandbox app rows? The appliance does; the workstation profile (rows as the owner, not shipped)
/// does not.
pub fn applies(cfg: &Config) -> bool {
    cfg.profile == Profile::Appliance
}

fn real(p: &Path) -> String {
    sb::real_path(&p.to_string_lossy())
}

/// `<state>/sandbox`, as a real path (`/private/var/...`, never `/var/...`): the profile path is checked as one.
pub fn dir(cfg: &Config) -> PathBuf {
    PathBuf::from(real(&cfg.state.join("sandbox")))
}

pub fn profile_path(cfg: &Config, row: &str) -> PathBuf {
    dir(cfg).join(format!("{row}{}", sb::EXT))
}

/// `<state>/data/apps/<app>`, as the install makes it.
pub fn data_dir(cfg: &Config, app: &str) -> PathBuf {
    cfg.state.join("data").join("apps").join(app)
}

/// A row's own temp dir (`TMPDIR`) and cache dir (`XDG_CACHE_HOME`), in its app's data dir.
pub fn tmp_dir(cfg: &Config, app: &str, row: &str) -> PathBuf {
    data_dir(cfg, app)
        .join(sb::PRIVATE_DIR)
        .join("tmp")
        .join(row)
}
pub fn cache_dir(cfg: &Config, app: &str, row: &str) -> PathBuf {
    data_dir(cfg, app)
        .join(sb::PRIVATE_DIR)
        .join("cache")
        .join(row)
}

/// The `-D` parameters of one row, in `bold_proto::sandbox::PARAMS` order. Each is a real path: Seatbelt matches the
/// resolved path, and `/var` is a link to `/private/var`. `SUP_ROOT` and `LAST_USED` are the row's own tree's: the apps
/// tree's root (`/var/boldos-apps`) for an app that runs there, so the profile closes that tree's state, sockets and
/// other apps' logs to the row. The main tree's root stays closed to a pool user by its mode (`_boldsvc:_boldctl`
/// 0750). The same six parameters either way, so the wrapped shape an older release reads does not change.
pub fn params(cfg: &Config, app: &str, row: &str) -> Vec<(&'static str, String)> {
    let tree = Tree::of_app(cfg, app);
    let last_used = tree
        .sup_dir(cfg)
        .join("svc")
        .join(format!("{row}.last-used"));
    vec![
        ("DATA", real(&data_dir(cfg, app))),
        ("STATE", real(&cfg.state)),
        ("SUP_ROOT", real(tree.root(cfg))),
        ("ROOT_DATA", real(&cfg.root_data)),
        ("SLOTS", real(&cfg.run.join("slots"))),
        ("LAST_USED", real(&last_used)),
    ]
}

/// Is a sandboxed command (`run`, `ready.cmd`, `health.cmd`) of row `row` of app `app` the shape helperd writes,
/// with the profile and the parameters helperd derives for them? Err: why not.
pub fn check_wrapped(cfg: &Config, app: &str, row: &str, words: &[String]) -> Result<(), String> {
    let w = match sb::split(words) {
        None => return Ok(()),
        Some(Err(e)) => return Err(e),
        Some(Ok(w)) => w,
    };
    let want = profile_path(cfg, row);
    if Path::new(w.profile) != want {
        return Err(format!(
            "the profile '{}' is not the row's own ({})",
            w.profile,
            want.display()
        ));
    }
    let want_params = params(cfg, app, row);
    if let Some(((k, v), (_, wv))) = w
        .params
        .iter()
        .zip(&want_params)
        .find(|((_, v), (_, wv))| v != wv)
    {
        return Err(format!(
            "the sandbox parameter {k}={v} is not the row's own ({k}={wv})"
        ));
    }
    Ok(())
}

/// The words of a row's field as strings: `run`, or the `cmd` of `ready` / `health`. Empty when absent, and when the
/// field is not a list of strings (`words_strict` says so).
pub fn words(row: &Value, field: &str) -> Vec<String> {
    words_strict(row, field).unwrap_or_default()
}

/// The words of a row's field (`words`). Err when the field is there but is not a list of strings: a word that is a
/// number or an object is never dropped, so the command checked is the command that runs.
pub fn words_strict(row: &Value, field: &str) -> Result<Vec<String>, String> {
    let v = match field {
        "run" => row.field("run"),
        f => match row.field(f) {
            None | Some(Value::Null) => None,
            Some(p) => p.field("cmd"),
        },
    };
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Arr(a)) => a
            .iter()
            .map(|w| w.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("{field}: every word must be a string")),
        Some(_) => Err(format!("{field}: the command must be a list of strings")),
    }
}

/// The roots a program of a row may be under: the ones `registry::merge` holds every `run[0]` to at regen.
pub fn program_roots(cfg: &Config) -> Vec<PathBuf> {
    let mut r = vec![PathBuf::from(crate::registry::INSTALL_ROOT)];
    r.extend(cfg.registry_roots.iter().cloned());
    r.push(cfg.boldos_root.clone());
    r
}

/// The problems of one row's sandboxed commands: each wrapper names the row's own profile and parameters, and when
/// the run is sandboxed, so is every command probe (a probe is the vendor's program too, and runs as often as every
/// second). `app`: the app of the fragment, None for a fragment that is not an app's.
pub fn check_row(cfg: &Config, app: Option<&str>, row: &Value) -> Vec<String> {
    let id = row.str_of("id").unwrap_or_default();
    let mut out = Vec::new();
    let mut run_wrapped = false;
    for f in WRAPPED_FIELDS {
        let w = match words_strict(row, f) {
            Ok(w) => w,
            Err(e) => {
                out.push(format!("row {id}: {e}"));
                continue;
            }
        };
        match sb::split(&w) {
            None if f != "run" && run_wrapped && !w.is_empty() => out.push(format!(
                "row {id}: {f}: the run starts in a profile, so its command probe must too"
            )),
            None => {}
            Some(_) => {
                if f == "run" {
                    run_wrapped = true;
                }
                let r = match app {
                    None => Err("only an app fragment may start a command in a row profile".into()),
                    Some(a) => check_wrapped(cfg, a, &id, &w),
                };
                // The program in the profile is held to the roots of any `run[0]` (`registry::merge`): a probe's
                // too, so a probe cannot start a program from a dir the row can write.
                let roots = program_roots(cfg);
                let r = r.and_then(|()| match sb::program(&w).first() {
                    Some(p) if crate::registry::run_root_ok(p, &roots) => Ok(()),
                    Some(p) => Err(format!("the program '{p}' is not under the roots of a run")),
                    None => Err("no program after the wrapper".into()),
                });
                if let Err(e) = r {
                    out.push(format!("row {id}: {f}: {e}"));
                }
            }
        }
    }
    out
}

/// The fields of a row that may start through `sandbox-exec`.
pub const WRAPPED_FIELDS: [&str; 3] = ["run", "ready", "health"];

/// The problems of one fragment's sandboxed commands (helperd's `regen`, with the merge): only an app fragment
/// (`app-<id>`) may hold one, each must name the row's own profile and parameters, and a sandboxed run's command probes
/// are sandboxed too (`check_row`). A fragment that is not JSON is the merge's problem, not this one's.
///
/// The parameters are derived from this release's paths (`params`). A release that changes a derived path (the state
/// dir, the supervisor's root, a parameter of the template) must write the fragments again in its own first regen
/// (unwrap each row and wrap it again, as `app upgrade` does), or every app's regen is refused here.
pub fn check_fragment(cfg: &Config, source: &str, text: &str) -> Vec<String> {
    let Ok(doc) = bold_proto::json::parse(text) else {
        return Vec::new();
    };
    let app = source.strip_prefix("app-");
    doc.field("rows")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .flat_map(|row| check_row(cfg, app, row))
        .map(|e| format!("{source}: {e}"))
        .collect()
}

/// `check_fragment` over every fragment `(source, text)` of a tree.
pub fn check_fragments(cfg: &Config, frags: &[(String, String)]) -> Vec<String> {
    frags
        .iter()
        .flat_map(|(source, text)| check_fragment(cfg, source, text))
        .collect()
}

/// Does the release that `target` names (`releases/<v>`, as the `current` and `previous` links hold it) read a
/// sandboxed run? Ok(false): it has no mark. Err: the mark could not be read (a permission, an I/O error), so it is
/// not known.
pub fn reads_wrapped(cfg: &Config, target: &str) -> Result<bool, String> {
    has_mark(cfg, target, READER_MARK)
}

/// Does the release at `<boldos_root>/<target>` ship the feature mark `mark` (a file under its `share/features`)? An
/// error other than "not found" is an error: the answer is not known.
pub fn has_mark(cfg: &Config, target: &str, mark: &str) -> Result<bool, String> {
    let p = cfg.boldos_root.join(target).join(mark);
    match std::fs::metadata(&p) {
        Ok(m) => Ok(m.is_file()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

/// The reader gate: may helperd write a sandboxed run now?
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    /// There is no rollback release, or it reads a sandboxed run.
    Open,
    /// The rollback release cannot read one (it has no `READER_MARK`): why, for the verify line.
    Closed(String),
    /// The `previous` link or the mark could not be read: no write and no strip may be decided on it.
    Unknown(String),
}

/// The reader gate. Open only when the release a rollback would go back to (`previous`) reads a sandboxed run, or there
/// is none: the helper of an older release refuses a fragment whose `run[0]` is `sandbox-exec`, so after a rollback no
/// registry could be rebuilt (no app install, upgrade, removal or LAN change) and `model pull` would refuse.
pub fn gate(cfg: &Config) -> Gate {
    let link = cfg.boldos_root.join("previous");
    let t = match std::fs::read_link(&link) {
        Ok(t) => t.to_string_lossy().into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Gate::Open,
        Err(e) => return Gate::Unknown(format!("{}: {e}", link.display())),
    };
    match reads_wrapped(cfg, &t) {
        Ok(true) => Gate::Open,
        Ok(false) => Gate::Closed(format!(
            "the release a rollback goes back to ({t}) cannot read a sandboxed row, so rows start with no profile until the next BoldOS update"
        )),
        Err(e) => Gate::Unknown(format!("whether {t} reads a sandboxed row is not known: {e}")),
    }
}

/// Does any app fragment hold a sandboxed command, in the main tree's `registry.d` or the apps tree's `apps.d`? (The
/// switch refuses a target that cannot read one.) Err: a fragment could not be listed, read or parsed, so the answer is
/// not known (the switch refuses then too).
pub fn any_wrapped(cfg: &Config) -> Result<bool, String> {
    for tree in [Tree::Main, Tree::Apps] {
        if any_wrapped_in(&tree.fragments_dir(cfg))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn any_wrapped_in(d: &std::path::Path) -> Result<bool, String> {
    let rd = match std::fs::read_dir(d) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", d.display())),
    };
    for e in rd {
        let e = e.map_err(|e| format!("{}: {e}", d.display()))?;
        if !e.file_name().to_string_lossy().ends_with(".json") {
            continue;
        }
        let p = e.path();
        let t = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let doc = bold_proto::json::parse(&t).map_err(|e| format!("{}: {e}", p.display()))?;
        let wrapped = doc
            .field("rows")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
            .any(|r| {
                // A command that is not a list of strings counts: what it would run is not known.
                WRAPPED_FIELDS.iter().any(|f| match words_strict(r, f) {
                    Err(_) => true,
                    Ok(w) => sb::split(&w).is_some(),
                })
            });
        if wrapped {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json::{arr, obj, s};

    fn cfg() -> Config {
        let mut c = Config::under(Path::new("/var/x"), Path::new("/nonexistent"));
        c.svc_root = PathBuf::from("/var/boldos");
        c
    }

    /// A sandboxed row counts in either tree: the main tree's `registry.d` or the apps tree's `apps.d`.
    #[test]
    fn a_wrapped_row_counts_in_either_trees_fragments() {
        let root = std::env::temp_dir().join(format!("bhc-wrapped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let c = Config::under(&root, Path::new("/nonexistent"));
        assert_eq!(any_wrapped(&c), Ok(false), "no fragments at all");
        let reg = crate::registry::dir(&c);
        std::fs::create_dir_all(reg.join("registry.d")).unwrap();
        std::fs::create_dir_all(reg.join("apps.d")).unwrap();
        std::fs::write(
            reg.join("registry.d/app-a.json"),
            r#"{"rows":[{"id":"a","run":["/x/a"]}]}"#,
        )
        .unwrap();
        assert_eq!(any_wrapped(&c), Ok(false), "a plain row");
        let wrapped = format!(
            r#"{{"rows":[{{"id":"b","run":["{}","-f"]}}]}}"#,
            sb::SANDBOX_EXEC
        );
        std::fs::write(reg.join("apps.d/app-b.json"), wrapped).unwrap();
        assert_eq!(any_wrapped(&c), Ok(true), "a wrapped row in apps.d");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An app in the apps tree gets that tree's root and idle-clock path; any other app the main tree's.
    #[test]
    fn an_apps_tree_row_gets_the_apps_trees_root() {
        let root = std::env::temp_dir().join(format!("bhc-params-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/receipts")).unwrap();
        let mut c = Config::under(&root, Path::new("/nonexistent"));
        c.state = root.join("state");
        std::fs::write(
            c.state.join("receipts/app-moved.json"),
            r#"{"runs_as":"pool"}"#,
        )
        .unwrap();
        std::fs::write(c.state.join("receipts/app-plain.json"), r#"{}"#).unwrap();
        let get = |c: &Config, app: &str, k: &str| {
            params(c, app, "r")
                .into_iter()
                .find(|(n, _)| *n == k)
                .unwrap()
                .1
        };
        assert!(
            get(&c, "moved", "SUP_ROOT").ends_with("boldos-apps"),
            "{}",
            get(&c, "moved", "SUP_ROOT")
        );
        assert!(get(&c, "moved", "LAST_USED").ends_with("boldos-apps/apps-sup/svc/r.last-used"));
        assert_eq!(get(&c, "plain", "SUP_ROOT"), real(&c.svc_root));
        // No apps tree (the workstation): the receipt alone does not move the row.
        c.profile = Profile::Workstation;
        assert_eq!(get(&c, "moved", "SUP_ROOT"), real(&c.svc_root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_params_are_real_paths_in_the_template_order() {
        let cfg = cfg();
        let p = params(&cfg, "ollama", "ollama");
        let keys: Vec<&str> = p.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, sb::PARAMS);
        assert!(p.iter().all(|(_, v)| sb::param_ok(v)), "{p:?}");
        assert_eq!(p[0].1, "/private/var/x/state/data/apps/ollama");
        assert_eq!(p[2].1, "/private/var/boldos");
        assert_eq!(p[5].1, "/private/var/boldos/sup/sup/svc/ollama.last-used");
    }

    /// A sandboxed run must name the row's own profile and parameters: another row's profile, another app's data dir,
    /// or a wrapper in a fragment that is not an app's is refused at regen.
    #[test]
    fn a_wrapped_run_must_name_its_own_profile_and_paths() {
        let cfg = cfg();
        let run = vec!["/Library/BoldOS/components/a/1/a".to_string()];
        let mk = |prof: &Path, params: Vec<(&'static str, String)>| {
            sb::wrap(&prof.to_string_lossy(), &params, &run).unwrap()
        };
        let good = mk(&profile_path(&cfg, "a"), params(&cfg, "a", "a"));
        assert_eq!(check_wrapped(&cfg, "a", "a", &good), Ok(()));
        assert_eq!(check_wrapped(&cfg, "a", "a", &run), Ok(()), "unwrapped");
        let other_prof = mk(&profile_path(&cfg, "b"), params(&cfg, "a", "a"));
        assert!(check_wrapped(&cfg, "a", "a", &other_prof).is_err());
        let mut wide = params(&cfg, "a", "a");
        wide[0].1 = "/private/var/x/state".into();
        assert!(
            check_wrapped(&cfg, "a", "a", &mk(&profile_path(&cfg, "a"), wide))
                .unwrap_err()
                .contains("DATA=")
        );
        let frag = |words: Vec<String>, field: &str| {
            let mut row = obj(vec![
                ("id", s("a")),
                ("run", arr(run.iter().map(|x| s(x)).collect())),
            ]);
            match field {
                "run" => row.set("run", arr(words.iter().map(|x| s(x)).collect())),
                f => row.set(
                    f,
                    obj(vec![("cmd", arr(words.iter().map(|x| s(x)).collect()))]),
                ),
            }
            bold_proto::json::to_string(&obj(vec![("rows", arr(vec![row]))]))
        };
        assert!(check_fragment(&cfg, "app-a", &frag(good.clone(), "run")).is_empty());
        assert!(check_fragment(&cfg, "app-a", &frag(good.clone(), "health")).is_empty());
        assert_eq!(
            check_fragment(&cfg, "core", &frag(good.clone(), "run")).len(),
            1
        );
        assert_eq!(
            check_fragment(&cfg, "app-a", &frag(other_prof.clone(), "ready")).len(),
            1
        );
        assert_eq!(
            check_fragment(&cfg, "app-b", &frag(good.clone(), "run")).len(),
            1,
            "another app's data dir"
        );
        // A sandboxed run with an unwrapped command probe; a probe word that is not a string.
        let row = |health: Value| {
            bold_proto::json::to_string(&obj(vec![(
                "rows",
                arr(vec![obj(vec![
                    ("id", s("a")),
                    ("run", arr(good.iter().map(|x| s(x)).collect())),
                    ("health", obj(vec![("cmd", health)])),
                ])]),
            )]))
        };
        let plain = check_fragment(&cfg, "app-a", &row(arr(vec![s("/bin/probe")])));
        assert!(plain[0].contains("must too"), "{plain:?}");
        let num = check_fragment(
            &cfg,
            "app-a",
            &row(arr(vec![s("/bin/probe"), bold_proto::json::n(1.0)])),
        );
        assert!(num[0].contains("string"), "{num:?}");
    }

    /// The gate tells absent, incompatible and unknown apart (review round 3, finding 5).
    #[test]
    fn the_reader_gate_has_three_answers() {
        let d = std::env::temp_dir().join(format!("rowsandbox-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("releases/0.1.1")).unwrap();
        let mut cfg = cfg();
        cfg.boldos_root = d.clone();
        assert_eq!(gate(&cfg), Gate::Open, "no previous");
        std::os::unix::fs::symlink("releases/0.1.1", d.join("previous")).unwrap();
        assert!(matches!(gate(&cfg), Gate::Closed(_)));
        std::fs::create_dir_all(d.join("releases/0.1.1/share/features")).unwrap();
        std::fs::write(d.join("releases/0.1.1").join(READER_MARK), "x").unwrap();
        assert_eq!(gate(&cfg), Gate::Open);
        // `previous` that is not a link: not known.
        std::fs::remove_file(d.join("previous")).unwrap();
        std::fs::create_dir_all(d.join("previous")).unwrap();
        assert!(matches!(gate(&cfg), Gate::Unknown(_)));
        let _ = std::fs::remove_dir_all(&d);
    }
}
