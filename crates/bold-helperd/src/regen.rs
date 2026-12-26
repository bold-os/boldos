//! Rebuild one supervisor tree's registry from its fragments and reload that supervisor. The trees differ in what a
//! fragment may say (`registry::merge`, `rootsup::merge`, `appsup::build`); the rest is the same.

use crate::tree::{Budget, Tree};
use crate::{appsup, registry, rootsup, store, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{arr, obj, s, Value};
use std::path::PathBuf;
use std::time::Duration;

/// What a registry regeneration did.
#[derive(Debug)]
pub struct Regen {
    pub rows: usize,
    pub sources: Vec<String>,
    /// `Err(why)` when the supervisor did not take the reload. The registry is written either way, and the
    /// supervisor reads it at its next reload or start.
    pub reload: Result<(), String>,
}

/// The id of the event, and the first word of its message and of the audit line.
fn event(tree: Tree) -> &'static str {
    match tree {
        Tree::Main => "registry.regen",
        Tree::Root => "rootregistry.regen",
        Tree::Apps => "appsregistry.regen",
    }
}

/// How a failed reload names the supervisor, and how long the reload may take.
fn reload_of(tree: Tree) -> (&'static str, Duration) {
    match tree {
        Tree::Main => ("supervisor", Duration::from_secs(30)),
        Tree::Root => ("root supervisor", Duration::from_secs(30)),
        Tree::Apps => ("apps supervisor", Duration::from_secs(60)),
    }
}

/// Rebuild `tree`'s registry from its fragments and reload its supervisor. On refused fragments nothing is written (the
/// last good registry stays, and the supervisor keeps its own last good copy) and the problems come back. Callers hold
/// the single-flight lock and pass their txn. Writes one audit line and one event.
///
/// `budget`: the reload's. An operation that stops rows and must start them again after the reload (`expose.lan`,
/// `expose.off` of a LAN exposure, and their undo) passes `Budget::Long` (round-8 review, H1, 2026-12-14): one long and
/// one short call in one operation is the gap that left a row stopped.
pub fn regen(
    ctx: &Ctx,
    tree: Tree,
    txn: Option<&str>,
    budget: Budget,
) -> Result<Regen, Vec<String>> {
    let result = write_and_reload(&ctx.cfg, tree, budget);
    let (outcome, how, sev, mut data) = match &result {
        Ok(r) => {
            let (outcome, how, sev) = match r.reload {
                Ok(()) => ("ok", "ok", Sev::Info),
                Err(_) => ("reload_failed", "written, reload failed", Sev::Warn),
            };
            let data = vec![
                ("rows", store::ni(r.rows as i64)),
                ("sources", arr(r.sources.iter().map(|x| s(x)).collect())),
                (
                    "reload",
                    r.reload.as_ref().err().map_or(Value::Null, |e| s(e)),
                ),
            ];
            (outcome, how, sev, data)
        }
        Err(p) => {
            let problems = arr(p.iter().take(20).map(|x| s(x)).collect());
            (
                "refused",
                "refused",
                Sev::Warn,
                vec![("problems", problems)],
            )
        }
    };
    // Only the main tree's event has the outcome as a field too.
    if tree == Tree::Main {
        data.insert(0, ("result", s(outcome)));
    }
    let data = obj(data);
    let id = event(tree);
    let msg = format!("{id} -> {how}");
    if let Err(e) = ctx.audit(&msg, txn, data.clone()) {
        bold_proto::logeln!("bold-helperd: audit write failed: {e}");
    }
    ctx.event(id, sev, &msg, txn, data, None);
    result
}

fn write_and_reload(cfg: &Config, tree: Tree, budget: Budget) -> Result<Regen, Vec<String>> {
    if !tree.exists(cfg) {
        return Err(vec![tree.absent()]);
    }
    tree.ensure_layout(cfg).map_err(|e| vec![e])?;
    let frags = registry::read_fragments(cfg, &tree.fragments_dir(cfg))?;
    let mut roots = cfg.registry_roots.clone();
    roots.push(cfg.boldos_root.clone());
    let doc = match tree {
        Tree::Main => {
            let doc = registry::merge(&frags, &roots)?;
            // A sandboxed command must name its own row's profile and parameters: the merge checks only its shape.
            let wrong = crate::rowsandbox::check_fragments(cfg, &frags);
            if !wrong.is_empty() {
                return Err(wrong);
            }
            doc
        }
        Tree::Root => {
            // The installed release only: `registry_roots` are for apps.
            let release = [
                PathBuf::from(registry::INSTALL_ROOT),
                cfg.boldos_root.clone(),
            ];
            rootsup::merge(&frags, &rootsup::allowed_sources(cfg), &release)?
        }
        Tree::Apps => appsup::build(cfg, &frags, &roots)?,
    };
    let rows = doc
        .field("rows")
        .and_then(Value::as_arr)
        .map_or(0, Vec::len);
    let mut sources: Vec<String> = frags.into_iter().map(|(s, _)| s).collect();
    sources.sort();
    let path = tree.registry_path(cfg);
    store::write_json(&path, &doc, 0o644).map_err(|e| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        vec![format!("cannot write {name}: {e}")]
    })?;
    match tree {
        // Before the reload: a row must not run as a user the lifeboat does not act on.
        Tree::Apps => appsup::lifeboat_scope(cfg, &doc).map_err(|e| vec![e])?,
        Tree::Main | Tree::Root => {}
    }
    let (who, limit) = reload_of(tree);
    let o = tree.call(cfg, &["reload"], limit, budget);
    let reload = if o.success() {
        Ok(())
    } else {
        Err(format!("{who} reload {}: {}", o.why(), o.stderr_tail()))
    };
    Ok(Regen {
        rows,
        sources,
        reload,
    })
}
