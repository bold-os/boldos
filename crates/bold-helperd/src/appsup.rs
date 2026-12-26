//! The apps tree (`co.boldos.appsupd`, `docs/parts/supervisor.md`, "The apps tree"): a third `bold-sup daemon`, tree
//! `apps`, that runs as root and runs only app rows, each as its app's own pool user (`docs/parts/apps.md`, "The app's
//! own user"). Step 3b of `docs/plans/2026-12-21-app-trust.md`; this part is the merge and its rules. Part 3a
//! adds the tree's layout and `shutdown` (`tree::Tree`) and its regen (`regen.rs`: write `apps.json`, reload). Part 3b
//! installs the daemon with an empty registry (the pkg, the update switch, the uninstall). An app's first fragment in
//! `apps.d` comes with its move (`boldos app isolate`, `appmove.rs`).
//!
//! The rules, in code:
//! - Only helperd writes the tree's registry, `<state>/registry/apps.json`, and only from fragments in
//!   `<state>/registry/apps.d/app-<id>.json` (root-owned).
//! - A fragment counts only when its app has its own pool user: the app's receipt names a `_boldapp<n>` whose uid is
//!   in the BoldOS block (`pool::of_app`). The merge sets every row's `user` to that uid and its `group` to the pool's
//!   gid -2 (`POOL_GID`); a fragment that names a user, a group or another tree is refused, never corrected.
//! - Each row passes the main registry's own checks (`registry::join`: the id; `registry::run_ok`: `run[0]` under the
//!   release or a component, the sandbox wrap), and `build` also holds a wrapped row to its own profile and paths
//!   (`rowsandbox::check_fragment`, as the main tree's regen does). A row may not `disclaim`, hand over a socket, bind the
//!   tailnet or be on demand (each is something root would do for the row on its word, `boldos/src/registry.rs`,
//!   `apps_row`), and is `managed` by sup. Two apps never share a uid.
//! - The main registry refuses any row that names this tree or a user (`registry::merge`), so an app's fragment in
//!   `registry.d` cannot reach it or pick a uid.
//! - `bold-sup` refuses a row of this tree that names no user (`can_act`), so a hand-written `apps.json` cannot run
//!   vendor code as root either.

use crate::plists::Reconciled;
use crate::registry;
use crate::tree::Tree;
use crate::{pool, store, Config, Ctx};
use bold_proto::json::{arr, n, obj, s, Value};
use bold_proto::paths::{APPS_TREE, ID_MAX, ID_MIN};
use std::path::PathBuf;

/// Install the apps supervisor when the current release ships it and this box has none (`plists::reconcile`). Its folders
/// are checked at every call.
pub fn reconcile(ctx: &Ctx) -> Reconciled {
    let cfg = &ctx.cfg;
    if !Tree::Apps.exists(cfg) {
        return Reconciled::NotShipped;
    }
    let out = crate::plists::reconcile(cfg, Tree::Apps.daemon(), |_| {
        let made = Tree::Apps.ensure_layout(cfg);
        made.map_err(|e| format!("folders: {e}"))
    });
    crate::plists::reconcile_event(ctx, "appsup.reconcile", "apps supervisor", &out, vec![]);
    out
}

/// The users of `doc`'s rows go to `pool-uids.json` beside the lifeboat's rules: it acts only on the uids in its scope,
/// and a moved app's rows are not `_boldsvc`'s any more. No app moved and no file: nothing is written. A list that only
/// got shorter and cannot be written is logged: a uid too many runs nothing.
pub(crate) fn lifeboat_scope(cfg: &Config, doc: &Value) -> Result<(), String> {
    let mut uids: Vec<i64> = doc
        .field("rows")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("user").and_then(Value::as_i64))
        .collect();
    uids.sort_unstable();
    uids.dedup();
    let path = crate::lifeboat::dir(cfg).join(bold_proto::paths::POOL_UIDS_FILE);
    let old: Option<Vec<i64>> = store::read_json(&path).and_then(|d| {
        let l = d.field("uids")?.as_arr()?;
        l.iter().map(Value::as_i64).collect()
    });
    let missing = std::fs::symlink_metadata(&path).is_err();
    if old.as_ref() == Some(&uids) || (uids.is_empty() && missing) {
        return Ok(());
    }
    let new = uids
        .iter()
        .any(|u| !old.as_ref().is_some_and(|o| o.contains(u)));
    let text = obj(vec![
        ("v", store::ni(1)),
        ("uids", arr(uids.into_iter().map(store::ni).collect())),
    ]);
    let wrote = std::fs::create_dir_all(crate::lifeboat::dir(cfg))
        .and_then(|()| store::write_json(&path, &text, 0o644));
    match wrote {
        Err(e) if new => Err(format!("the lifeboat's {}: {e}", path.display())),
        Err(e) => {
            bold_proto::logeln!("bold-helperd: {}: {e}", path.display());
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// The owner of a fragment: its source (`app-<id>`) and the uid of the app's own pool user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub source: String,
    pub uid: u32,
}

/// Each installed app with its own pool user, as `Owner`s. An app whose receipt names no pool user (none yet, or one
/// that is not sound) is left out, so its fragment is refused.
pub fn owners(cfg: &Config) -> Vec<Owner> {
    crate::appfiles::installed_ids(cfg)
        .into_iter()
        .filter_map(|id| {
            let rc = crate::store::read_json(&crate::appfiles::receipt_path(cfg, &id))?;
            pool::of_app(&rc).map(|u| Owner {
                source: format!("app-{id}"),
                uid: u.uid,
            })
        })
        .collect()
}

/// `merge` with the installed apps' owners, and each wrapped row held to its own profile and paths (`rowsandbox`): what
/// the apps tree's regen writes.
pub fn build(
    cfg: &Config,
    frags: &[(String, String)],
    roots: &[PathBuf],
) -> Result<Value, Vec<String>> {
    let wrong = crate::rowsandbox::check_fragments(cfg, frags);
    match merge(frags, &owners(cfg), roots) {
        Ok(doc) if wrong.is_empty() => Ok(doc),
        Ok(_) => Err(wrong),
        Err(mut p) => {
            p.extend(wrong);
            Err(p)
        }
    }
}

/// Join the apps fragments `(source, text)` into the apps tree's registry, or return every problem. Pure. `owners`
/// gives each source's pool uid; `extra_roots` are the roots `run[0]` may sit under besides `/Library/BoldOS` (as for
/// the main registry). Every row gets `"tree":"apps"`, `"managed":"sup"`, `"user":<the app's uid>` and
/// `"group":<POOL_GID>`.
pub fn merge(
    frags: &[(String, String)],
    owners: &[Owner],
    extra_roots: &[PathBuf],
) -> Result<Value, Vec<String>> {
    let (roots, problems) = registry::run_roots(extra_roots);
    let owner = |source: &str| {
        owners
            .iter()
            .find(|o| o.source == source)
            .ok_or("not an installed app with its own pool user")
    };
    let source_ok = |source: &str| {
        let uid = owner(source)?.uid;
        if !(ID_MIN..=ID_MAX).contains(&uid) {
            return Err(format!(
                "uid {uid} is not in the BoldOS block {ID_MIN}-{ID_MAX}"
            ));
        }
        match owners.iter().find(|o| o.uid == uid && o.source != source) {
            Some(o) => Err(format!("uid {uid} is also the user of {}", o.source)),
            None => Ok(()),
        }
    };
    let row = |source: &str, row: &Value| {
        if let Some(k) = registry::own_user(row) {
            return Err(format!(
                "a fragment may not set {k}: the merge gives a row its app's own user"
            ));
        }
        if row.str_of("tree").is_some_and(|t| t != APPS_TREE) {
            return Err(format!("an apps row's tree is {APPS_TREE}"));
        }
        if row.str_of("managed").is_some_and(|m| m != "sup") {
            return Err("an apps row is managed by sup".into());
        }
        let on = |k: &str| row.field(k).and_then(Value::as_bool) == Some(true);
        let refused = [
            ("disclaim", on("disclaim")),
            (
                "bind tailnet",
                row.str_of("bind").as_deref() == Some("tailnet"),
            ),
            (
                "onDemand",
                row.get("onDemand").is_some_and(|v| *v != Value::Null),
            ),
        ];
        if let Some((what, _)) = refused.iter().find(|(_, on)| *on) {
            return Err(format!(
                "an apps row may not use {what} (root would act for the row on its word)"
            ));
        }
        registry::run_ok(row, &roots)?;
        let mut row = row.clone();
        // At the end of the row, where the merge has always put it.
        if let Value::Obj(o) = &mut row {
            o.retain(|(k, _)| k != "tree");
        }
        row.set("tree", s(APPS_TREE));
        row.set("managed", s("sup"));
        row.set("user", n(f64::from(owner(source)?.uid)));
        row.set("group", n(f64::from(pool::NOGROUP)));
        Ok(row)
    };
    registry::join(problems, frags, source_ok, row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json;

    fn f(source: &str, text: &str) -> (String, String) {
        (source.to_string(), text.to_string())
    }
    fn owners() -> Vec<Owner> {
        vec![
            Owner {
                source: "app-mes".into(),
                uid: 901,
            },
            Owner {
                source: "app-ollama".into(),
                uid: 902,
            },
        ]
    }
    fn rows(doc: &Value) -> Vec<Value> {
        doc.field("rows").and_then(Value::as_arr).cloned().unwrap()
    }
    const MES: &str = r#"{"rows":[{"id":"mes-hub","kind":"server","run":["/Library/BoldOS/components/mes/1/bin/hub"]},
        {"id":"mes-iroh","kind":"server","run":["/Library/BoldOS/components/mes/1/bin/iroh"]}]}"#;
    const OLLAMA: &str = r#"{"rows":[{"id":"ollama","kind":"server","run":["/Library/BoldOS/components/ollama/1/ollama"]}]}"#;

    #[test]
    fn each_row_runs_as_its_own_apps_user() {
        let doc = merge(
            &[f("app-ollama", OLLAMA), f("app-mes", MES)],
            &owners(),
            &[],
        )
        .unwrap();
        let got: Vec<(String, f64, f64, String, String)> = rows(&doc)
            .iter()
            .map(|r| {
                (
                    r.str_of("id").unwrap(),
                    r.num_of("user").unwrap(),
                    r.num_of("group").unwrap(),
                    r.str_of("tree").unwrap(),
                    r.str_of("managed").unwrap(),
                )
            })
            .collect();
        let g = f64::from(pool::NOGROUP);
        assert_eq!(
            got,
            [
                ("mes-hub".into(), 901.0, g, "apps".into(), "sup".into()),
                ("mes-iroh".into(), 901.0, g, "apps".into(), "sup".into()),
                ("ollama".into(), 902.0, g, "apps".into(), "sup".into()),
            ]
        );
        // The supervisor reads the same rows with the same user (boldos/src/registry.rs, `parse_user`).
        assert!(json::to_string(&doc).contains(r#""user":901"#));
    }

    #[test]
    fn a_fragment_with_no_pool_user_or_a_uid_outside_the_block_is_refused() {
        let e = merge(&[f("app-other", OLLAMA)], &owners(), &[]).unwrap_err();
        assert!(e[0].contains("own pool user"), "{e:?}");
        for uid in [0, 501, 899, 1000] {
            let o = [Owner {
                source: "app-ollama".into(),
                uid,
            }];
            let e = merge(&[f("app-ollama", OLLAMA)], &o, &[]).unwrap_err();
            assert!(e[0].contains("BoldOS block"), "{uid}: {e:?}");
        }
    }

    #[test]
    fn a_fragment_of_an_unknown_format_is_refused() {
        let frag = |format: &str| {
            [f(
                "app-ollama",
                &OLLAMA.replacen('{', &format!("{{{format}"), 1),
            )]
        };
        for bad in [r#""format":2,"#, r#""format":"x","#] {
            let e = merge(&frag(bad), &owners(), &[]).unwrap_err();
            assert_eq!(e, ["app-ollama: unknown format (want 1)"]);
        }
        for good in ["", r#""format":1,"#] {
            assert!(merge(&frag(good), &owners(), &[]).is_ok(), "{good}");
        }
    }

    #[test]
    fn a_fragment_cannot_pick_a_user_a_tree_or_disclaim() {
        let row = |extra: &str| {
            format!(
                r#"{{"rows":[{{"id":"ollama","kind":"server","run":["/Library/BoldOS/components/ollama/1/ollama"],{extra}}}]}}"#
            )
        };
        for (bad, why) in [
            (r#""user":0"#, "may not set user"),
            (r#""user":902"#, "may not set user"),
            (r#""group":0"#, "may not set group"),
            (r#""tree":"root""#, "tree is apps"),
            (r#""tree":"bold""#, "tree is apps"),
            (r#""managed":"launchd""#, "managed by sup"),
            (r#""disclaim":true"#, "may not use disclaim"),
            (r#""bind":"tailnet""#, "may not use bind tailnet"),
            (r#""onDemand":{"idleMin":5}"#, "may not use onDemand"),
        ] {
            let e = merge(&[f("app-ollama", &row(bad))], &owners(), &[]).unwrap_err();
            assert!(e.iter().any(|p| p.contains(why)), "{bad}: {e:?}");
        }
        // Naming this tree is allowed: the merge sets it anyway.
        assert!(merge(&[f("app-ollama", &row(r#""tree":"apps""#))], &owners(), &[]).is_ok());
    }

    #[test]
    fn the_main_registrys_checks_hold_and_ids_stay_unique() {
        // run[0] outside the release, as in the main registry.
        let out = r#"{"rows":[{"id":"ollama","run":["/Users/someone/ollama"]}]}"#;
        let e = merge(&[f("app-ollama", out)], &owners(), &[]).unwrap_err();
        assert!(e[0].contains("run[0]"), "{e:?}");
        let dup =
            r#"{"rows":[{"id":"mes-hub","run":["/Library/BoldOS/components/ollama/1/ollama"]}]}"#;
        let e = merge(&[f("app-mes", MES), f("app-ollama", dup)], &owners(), &[]).unwrap_err();
        assert!(
            e.iter().any(|p| p.contains("duplicate id 'mes-hub'")),
            "{e:?}"
        );
    }

    #[test]
    fn two_apps_never_share_a_uid() {
        let mut o = owners();
        o[1].uid = 901;
        let e = merge(&[f("app-ollama", OLLAMA)], &o, &[]).unwrap_err();
        assert!(e[0].contains("also the user of app-mes"), "{e:?}");
    }

    /// `build` holds a wrapped row to its own app's profile, as the main registry's regen does: a fragment that runs
    /// its row in another app's profile is refused.
    #[test]
    fn build_refuses_a_row_in_another_apps_profile() {
        let root = std::env::temp_dir().join(format!("bh-appsup-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = Config::under(&root, &root.join("modules"));
        let run = vec!["/Library/BoldOS/components/ollama/1/ollama".to_string()];
        let wrap = |prof_app: &str| {
            let w = bold_proto::sandbox::wrap(
                &crate::rowsandbox::profile_path(&cfg, prof_app).to_string_lossy(),
                &crate::rowsandbox::params(&cfg, "ollama", "ollama"),
                &run,
            )
            .unwrap();
            let words: Vec<String> = w.iter().map(|x| format!("{x:?}")).collect();
            (
                "app-ollama".to_string(),
                format!(
                    r#"{{"rows":[{{"id":"ollama","run":[{}]}}]}}"#,
                    words.join(",")
                ),
            )
        };
        // No receipt names a pool user for ollama here, so the merge refuses both (no owner); the profile check adds a
        // second problem only for the other app's profile.
        let own = build(&cfg, &[wrap("ollama")], &[]).unwrap_err();
        assert_eq!(own.len(), 1, "{own:?}");
        assert!(own[0].contains("own pool user"), "{own:?}");
        let other = build(&cfg, &[wrap("mes-hub")], &[]).unwrap_err();
        assert_eq!(
            other.len(),
            2,
            "another app's profile is refused too: {other:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_main_registry_refuses_the_apps_tree_and_a_user() {
        for extra in [r#""tree":"apps""#, r#""user":901"#, r#""group":1"#] {
            let t = format!(
                r#"{{"rows":[{{"id":"ollama","run":["/Library/BoldOS/components/ollama/1/ollama"],{extra}}}]}}"#
            );
            assert!(
                registry::merge(&[f("app-ollama", &t)], &[]).is_err(),
                "{extra}"
            );
        }
    }
}
