//! The undo list of an app change: each step that made something pushes its undo, and a failure runs them newest first.

use crate::appagent::{agent_bootout, agent_launchctl, agent_load, plist_path};
use crate::appdirs::real_dirs;
use crate::appfiles::{desired, receipt, set_desired, stopped_path};
use crate::apptree::{children_with, held_stopped, needs_stop, start_row, sup_row};
use crate::store::{self, ni};
use crate::tree::Budget;
use crate::{component, pkgneeds, pkgsession, registry, Config, Ctx};
use bold_proto::json::{arr, obj, s, Value};
use bold_proto::ExitCode;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const MKDIR: &str = "/bin/mkdir";

const RM: &str = "/bin/rm";

/// The one hook after an app receipt is written or removed (install, a rolled-back install, remove). Files built from
/// the receipts go here: the VM slot reservations (`vm-reserve.json`, from each receipt's top-level `vm_reserve`) are
/// wired in when the VM-slots lane is merged (`admit::write_vm_reserve`). Today it does nothing.
pub(crate) fn after_receipts_change(cfg: &Config) {
    // A package's reserved VM slots follow its receipt (`docs/parts/vm.md`). A failed write keeps the last file and is
    // logged: the install or remove itself is not undone for it.
    if let Err(e) = crate::admit::write_vm_reserve(cfg) {
        bold_proto::logeln!("bold-helperd: vm-reserve.json not rewritten: {e}");
    }
}

/// One thing an install made, undone newest first on a failure.
pub(crate) enum Undo {
    Remove(PathBuf),
    /// A dir under `data/apps` (`make_data`): removed by `remove_data`, never by root through a path.
    RemoveData(PathBuf),
    Component(String),
    /// The app's desired state before the install (None: no entry).
    Desired(String, Option<String>),
    Regen,
    Agent(String),
    /// A package app's data dir kept out of Time Machine and Spotlight (`pkgneeds::exclude`): (app, dir).
    Exclusion(String, String),
    /// A secret delivered to `${data}/secrets/<name>`: (app, name).
    Secret(String, String),
    /// The guest network anchor, made again from the receipts (the failed install's app has none by then).
    VmNet,
    /// A session data dir this install made: removed while it is empty (app, dir).
    SessionDir(String, String),
    /// The app user this install took from the pool: swept and freed again (`pool::free`), never deleted (app, user).
    PoolUser(String, crate::pool::User),
    /// `app.upgrade`: one version dir of a component, `components/<name>/<version>` (the staged new one).
    ComponentVersion(String, String),
    /// `app.upgrade`: a file as it was before (its text), or absent (None): the receipts, the fragment, the plist.
    Restore(PathBuf, Option<String>),
    /// `app.upgrade`: a dir the upgrade made session data goes back to `_boldsvc` (app, dir).
    GiveBack(String, String),
    /// `app.upgrade`: a dir the upgrade gave back to `_boldsvc` is the owner's session data again (app, dir).
    Adopt(String, String),
    /// `app.upgrade`: a backup exclusion the upgrade took back is made again (app, dir, txn).
    Reexclude(String, String, String),
    /// `app.upgrade`: every secret of the old receipt is delivered again from the vault (app, old receipt).
    Redeliver(String, Value),
    /// `app.upgrade`: the new rows are stopped.
    StopRows(Vec<String>),
    /// `app.upgrade`: the new session agent or session row is booted out.
    Bootout(String),
    /// `app.upgrade`: the old rows and the old session agent or row start again, when the app is wanted started. `rows`
    /// has no row that a person stopped (before the change, or since: `undo_left`).
    StartOld {
        id: String,
        rows: Vec<String>,
        agent: bool,
        started: bool,
    },
    /// `app.isolate`: the app's data and session data go back from its pool user to `_boldsvc` (app, user, dirs).
    DataBack(String, crate::pool::User, Vec<String>),
    /// `app.isolate`: the apps tree is rebuilt without the app, and its rows there are retired (none can still write).
    RetireApps(Vec<String>),
}

/// The undo list of one transaction. With a journal (install, upgrade, move), every push is written to the journal file
/// before the step it undoes runs (each push comes before its step), so a helperd that dies part way through leaves
/// exactly the list the failure path would have run (`apprecover::recover`).
#[derive(Default)]
pub(crate) struct Undos {
    list: Vec<Undo>,
    journal: Option<(PathBuf, Value)>,
    /// A journal write that failed: the steps stop at the next push (`push` cannot fail, `check` says so).
    lost: Option<String>,
    /// The rows this change started (`start`; the journal's `up`): from there on a stop by request is a person's.
    up: Vec<String>,
}

impl Undos {
    /// An undo list in memory only (a LAN change: its receipt says that it is open).
    pub(crate) fn new() -> Undos {
        Undos {
            list: Vec::new(),
            journal: None,
            lost: None,
            up: Vec::new(),
        }
    }

    /// An undo list that is also written to `path` (root, 0600), with `head` (an object) as its other fields.
    pub(crate) fn journaled(path: PathBuf, head: Value) -> Undos {
        Undos {
            list: Vec::new(),
            journal: Some((path, head)),
            lost: None,
            up: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, u: Undo) {
        self.list.push(u);
        self.write();
    }

    /// Start a row of the changed app (`apptree::start_row`).
    pub(crate) fn start(&mut self, cfg: &Config, row: &str, budget: Budget) -> Result<(), String> {
        start_row(cfg, row, budget)?;
        self.up.push(row.to_string());
        self.write();
        Ok(())
    }

    /// Nothing is left to do: the list is empty. A problem that no later try can end leaves no entry (`undo_left`).
    pub(crate) fn done(&self) -> bool {
        self.list.is_empty()
    }

    /// The change is over. Nothing is left to undo: the journal goes. Else what is left stays in it, and helperd tries
    /// it again (`apprecover::retry_loop`); `failed` is the step that failed, which the caller's answer names.
    pub(crate) fn close(&mut self, failed: &str, left: &[String]) {
        if left.is_empty() || self.done() {
            if let Some((path, _)) = self.journal.take() {
                let _ = fs::remove_file(path);
            }
        } else {
            self.set_head(|h| {
                h.set("failed", s(failed));
                h.set("waits", s(&left.join("; ")));
            });
        }
    }

    /// Write the journal now (with `head` changed by `f`).
    pub(crate) fn set_head(&mut self, f: impl FnOnce(&mut Value)) {
        if let Some((_, head)) = self.journal.as_mut() {
            f(head);
        }
        self.write();
    }

    /// The journal's folder is synced after the rename, so that a power cut keeps the last entry (not proven by a
    /// test here). A failed sync counts as a failed write (`lost`).
    fn write(&mut self) {
        let Some((path, head)) = &self.journal else {
            return;
        };
        let mut doc = head.clone();
        doc.set(
            "undo",
            bold_proto::json::arr(self.list.iter().map(Undo::to_json).collect()),
        );
        doc.set(
            "up",
            bold_proto::json::arr(self.up.iter().map(|r| s(r)).collect()),
        );
        let wrote = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| store::write_json(path, &doc, 0o600))
            .and_then(|()| match path.parent() {
                Some(dir) => fs::File::open(dir)?.sync_all(),
                None => Ok(()),
            });
        if let Err(e) = wrote {
            self.lost.get_or_insert(format!("{}: {e}", path.display()));
        }
    }

    /// Err when a journal write failed: the caller stops before its next step (and runs the undos it has).
    pub(crate) fn check(&self, step: &'static str) -> Result<(), StepErr> {
        match &self.lost {
            None => Ok(()),
            Some(e) => Err((
                ExitCode::Internal,
                step,
                format!("the journal of this change was not written: {e}"),
            )),
        }
    }

    /// The list goes on writing to the journal it was read from (`from_journal`): `path`, whose document is `doc`.
    pub(crate) fn on_journal(mut self, path: PathBuf, doc: Value) -> Undos {
        self.journal = Some((path, doc));
        self
    }

    /// The entries, oldest first (the journal, if any, stays as it is).
    pub(crate) fn into_list(mut self) -> Vec<Undo> {
        std::mem::take(&mut self.list)
    }

    /// The list read back from a journal's `undo` field (`apprecover::recover`). None: an entry is not one this
    /// release writes (nothing is replayed then).
    pub(crate) fn from_journal(doc: &Value) -> Option<Undos> {
        let list = doc
            .field("undo")?
            .as_arr()?
            .iter()
            .map(Undo::from_json)
            .collect::<Option<Vec<_>>>()?;
        Some(Undos {
            list,
            journal: None,
            lost: None,
            // A journal of a release before 2026-12-24 has none.
            up: doc
                .field("up")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|r| r.as_str().map(String::from))
                .collect(),
        })
    }
}

impl From<Vec<Undo>> for Undos {
    fn from(list: Vec<Undo>) -> Undos {
        Undos {
            list,
            ..Undos::default()
        }
    }
}

impl Undo {
    fn to_json(&self) -> Value {
        use bold_proto::json::{arr, b, opt_s};
        let p = |p: &Path| s(&p.to_string_lossy());
        let strs = |v: &[String]| arr(v.iter().map(|x| s(x)).collect());
        let (k, mut f): (&str, Vec<(&str, Value)>) = match self {
            Undo::Remove(x) => ("remove", vec![("path", p(x))]),
            Undo::RemoveData(x) => ("remove_data", vec![("path", p(x))]),
            Undo::Component(n) => ("component", vec![("name", s(n))]),
            Undo::Desired(id, prev) => ("desired", vec![("id", s(id)), ("prev", opt_s(prev))]),
            Undo::Regen => ("regen", vec![]),
            Undo::Agent(id) => ("agent", vec![("id", s(id))]),
            Undo::Exclusion(id, d) => ("exclusion", vec![("id", s(id)), ("dir", s(d))]),
            Undo::Secret(id, n) => ("secret", vec![("id", s(id)), ("name", s(n))]),
            Undo::VmNet => ("vm_net", vec![]),
            Undo::SessionDir(id, d) => ("session_dir", vec![("id", s(id)), ("dir", s(d))]),
            Undo::PoolUser(id, u) => (
                "pool_user",
                vec![
                    ("id", s(id)),
                    ("user", s(&u.name)),
                    ("uid", ni(u.uid as i64)),
                ],
            ),
            Undo::ComponentVersion(n, v) => {
                ("component_version", vec![("name", s(n)), ("version", s(v))])
            }
            Undo::Restore(x, text) => ("restore", vec![("path", p(x)), ("text", opt_s(text))]),
            Undo::GiveBack(id, d) => ("give_back", vec![("id", s(id)), ("dir", s(d))]),
            Undo::Adopt(id, d) => ("adopt", vec![("id", s(id)), ("dir", s(d))]),
            Undo::Reexclude(id, d, txn) => (
                "reexclude",
                vec![("id", s(id)), ("dir", s(d)), ("txn", s(txn))],
            ),
            Undo::Redeliver(id, r) => ("redeliver", vec![("id", s(id)), ("receipt", r.clone())]),
            Undo::StopRows(rows) => ("stop_rows", vec![("rows", strs(rows))]),
            Undo::Bootout(id) => ("bootout", vec![("id", s(id))]),
            Undo::StartOld {
                id,
                rows,
                agent,
                started,
            } => (
                "start_old",
                vec![
                    ("id", s(id)),
                    ("rows", strs(rows)),
                    ("agent", b(*agent)),
                    ("started", b(*started)),
                ],
            ),
            Undo::DataBack(id, u, dirs) => (
                "data_back",
                vec![
                    ("id", s(id)),
                    ("user", s(&u.name)),
                    ("uid", ni(u.uid as i64)),
                    ("dirs", strs(dirs)),
                ],
            ),
            Undo::RetireApps(rows) => ("retire_apps", vec![("rows", strs(rows))]),
        };
        f.insert(0, ("k", s(k)));
        obj(f)
    }

    fn from_json(v: &Value) -> Option<Undo> {
        let st = |k: &str| v.str_of(k);
        let path = || st("path").map(PathBuf::from);
        let list = |k: &str| -> Option<Vec<String>> {
            v.field(k)?
                .as_arr()?
                .iter()
                .map(|x| x.as_str().map(String::from))
                .collect()
        };
        let opt = |k: &str| match v.get(k) {
            Some(Value::Null) | None => Some(None),
            Some(x) => x.as_str().map(|t| Some(t.to_string())),
        };
        let flag = |k: &str| v.get(k).and_then(Value::as_bool);
        let user = || {
            Some(crate::pool::User {
                name: st("user")?,
                uid: u32::try_from(v.get("uid")?.as_i64()?).ok()?,
            })
        };
        Some(match st("k")?.as_str() {
            "remove" => Undo::Remove(path()?),
            "remove_data" => Undo::RemoveData(path()?),
            "component" => Undo::Component(st("name")?),
            "desired" => Undo::Desired(st("id")?, opt("prev")?),
            "regen" => Undo::Regen,
            "agent" => Undo::Agent(st("id")?),
            "exclusion" => Undo::Exclusion(st("id")?, st("dir")?),
            "secret" => Undo::Secret(st("id")?, st("name")?),
            "vm_net" => Undo::VmNet,
            "session_dir" => Undo::SessionDir(st("id")?, st("dir")?),
            "pool_user" => Undo::PoolUser(st("id")?, user()?),
            "data_back" => Undo::DataBack(st("id")?, user()?, list("dirs")?),
            "retire_apps" => Undo::RetireApps(list("rows")?),
            "component_version" => Undo::ComponentVersion(st("name")?, st("version")?),
            "restore" => Undo::Restore(path()?, opt("text")?),
            "give_back" => Undo::GiveBack(st("id")?, st("dir")?),
            "adopt" => Undo::Adopt(st("id")?, st("dir")?),
            "reexclude" => Undo::Reexclude(st("id")?, st("dir")?, st("txn")?),
            "redeliver" => Undo::Redeliver(st("id")?, v.field("receipt")?.clone()),
            "stop_rows" => Undo::StopRows(list("rows")?),
            "bootout" => Undo::Bootout(st("id")?),
            "start_old" => Undo::StartOld {
                id: st("id")?,
                rows: list("rows")?,
                agent: flag("agent")?,
                started: flag("started")?,
            },
            _ => return None,
        })
    }
}

/// A remove of something that is already gone worked: a push comes before its step, and an undo may run twice.
fn gone_ok(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Run an undo list, newest first: every problem, in words. A list with a journal is `undo_left`'s: what is left
/// must stay on disk.
pub(crate) fn undo_all(ctx: &Ctx, txn: &str, undo: impl Into<Undos>) -> Vec<String> {
    undo_left(ctx, txn, &mut undo.into())
}

/// `undo_all`, and what a next try still has to do stays in `undo` (and in its journal, written after each step). An
/// entry leaves the list only while nothing has failed: from the first failure on, that entry and every older one
/// stay, also those that worked, because they depend on the order (a `Regen` that ran before its `Restore` worked
/// must run again; the old rows start last). So an entry of a journaled list must be safe to run twice.
///
/// Two failures are said and leave no entry, because an open journal blocks the app (`appjournal::refuse_open`) and no
/// later try would help: data that cannot be deleted stays, as in a remove without purge, and an old row that the
/// supervisor took but that is not ready is the supervisor's now (perhaps the next upgrade is its repair).
///
/// The undo of a move (`app.isolate`) also stops at its first failure: the data must not change owner while a row of
/// the apps tree may still write, and the old rows must not be registered over data that did not go back. Only a stop
/// that failed does not stop it (`RetireApps`, next, proves the rows gone).
pub(crate) fn undo_left(ctx: &Ctx, txn: &str, undo: &mut Undos) -> Vec<String> {
    let journaled = undo.journal.is_some();
    let moving = undo
        .journal
        .as_ref()
        .is_some_and(|(_, h)| h.str_of("kind").as_deref() == Some("move"));
    let cfg = &ctx.cfg;
    // A row that a person stopped since this change started it stays stopped. Read before the undo's own stops, and
    // once: a later try would take those for a person's. A supervisor that does not answer has not said which rows are
    // held: a list with a journal waits for it then, whole, and the next try reads it. A list without one has no next try:
    // it does the rest and starts none of those rows.
    let mut problems = Vec::new();
    if !undo.up.is_empty() {
        let kids = children_with(cfg, Budget::Long);
        if kids.is_none() && journaled {
            return vec!["the supervisor does not answer, so nothing was undone yet".into()];
        }
        let up = std::mem::take(&mut undo.up);
        let held = match &kids {
            Some(kids) => held_stopped(kids),
            None => {
                problems.push(format!(
                    "{}: not started again, because the supervisor did not say whether a person stopped it",
                    up.join(", ")
                ));
                up.clone()
            }
        };
        let stays = |r: &String| up.contains(r) && held.contains(r);
        let mut stay = Vec::new();
        for u in &mut undo.list {
            if let Undo::StartOld { rows, .. } = u {
                stay.extend(rows.iter().filter(|r| stays(r)).cloned());
                rows.retain(|r| !stays(r));
            }
        }
        // A move registers the old rows again, and the main tree starts a row that is new to it: stopped once more, after
        // the reload (`StartOld`, the oldest entry, comes after this one).
        if moving && !stay.is_empty() {
            undo.list.insert(1, Undo::StopRows(stay));
        }
        undo.write();
    }
    let mut open = false;
    // A file put back (`Restore`) or the rebuild and reload (`Regen`) that failed: the old rows must not start.
    let mut unrestored = false;
    for i in (0..undo.list.len()).rev() {
        let u = &undo.list[i];
        let restoring = matches!(u, Undo::Restore(..) | Undo::Regen);
        let r: Result<(), String> = match u {
            Undo::Remove(p) => {
                let r = if p.is_dir() {
                    fs::remove_dir_all(p)
                } else {
                    fs::remove_file(p)
                };
                gone_ok(r).map_err(|e| format!("{}: {e}", p.display()))
            }
            // Anything the user owns in the app's data dir goes to root, never to the bin (`pool::free`).
            Undo::PoolUser(app, u) => {
                crate::pool::free(cfg, u, app, crate::pool::Keep::Data).map(|_| ())
            }
            Undo::RemoveData(p) => remove_data(cfg, p, app_of_data(cfg, p).as_deref()),
            Undo::Component(name) => component::remove(cfg, name).map_err(|e| e.to_string()),
            Undo::Desired(id, prev) => set_desired(cfg, id, prev.as_deref())
                .map(|_| ())
                .map_err(|e| format!("desired.json: {e}")),
            // The rebuild and the reload: a reload the supervisor refused is a problem of the rollback too.
            Undo::Regen => crate::apptree::regen_all(ctx, Some(txn), Budget::Long)
                .map_err(|p| p.join("; "))
                .and_then(|r| r.reload),
            Undo::Agent(id) => {
                let _ = agent_launchctl(cfg, id, "bootout");
                gone_ok(fs::remove_file(plist_path(cfg, id))).map_err(|e| e.to_string())
            }
            Undo::Exclusion(id, dir) => pkgneeds::include(ctx, id, dir),
            Undo::Secret(id, name) => pkgneeds::undeliver(cfg, id, name),
            Undo::VmNet => pkgneeds::sync(cfg, None).map(|_| ()),
            Undo::SessionDir(id, dir) => pkgsession::unprepare(cfg, id, dir),
            Undo::ComponentVersion(name, version) => {
                component::remove_version(cfg, name, version).map_err(|e| e.to_string())
            }
            Undo::Restore(path, text) => match text {
                Some(t) => store::write_text(path, t, 0o644)
                    .map_err(|e| format!("{}: {e}", path.display())),
                None => {
                    gone_ok(fs::remove_file(path)).map_err(|e| format!("{}: {e}", path.display()))
                }
            },
            Undo::GiveBack(id, dir) => pkgsession::give_back(cfg, id, dir).map(|_| ()),
            Undo::Adopt(id, dir) => pkgsession::adopt(cfg, id, dir, true).map(|_| ()),
            Undo::Reexclude(id, dir, t) => pkgneeds::exclude(ctx, id, dir, t).map(|_| ()),
            Undo::Redeliver(id, r) => {
                let p = pkgneeds::deliver_from_receipt(cfg, id, r);
                if p.is_empty() {
                    Ok(())
                } else {
                    Err(p.join("; "))
                }
            }
            // A row the supervisor does not have is not running under it: a second try after the registry went back
            // meets the rows that only the failed version had. A status that does not answer leaves the stop to decide.
            Undo::StopRows(rows) => {
                let kids = children_with(cfg, Budget::Long);
                let p: Vec<String> = rows
                    .iter()
                    .filter(|r| kids.as_ref().is_none_or(|l| needs_stop(l, r)))
                    .filter_map(|r| sup_row(cfg, "stop", r).err())
                    .collect();
                if p.is_empty() {
                    Ok(())
                } else {
                    Err(p.join("; "))
                }
            }
            Undo::Bootout(id) => agent_bootout(cfg, id).map(|_| ()),
            Undo::DataBack(id, u, dirs) => {
                crate::appdata::back_to_svc(cfg, id, u, dirs).map(|_| ())
            }
            // Always the rebuild and the reload: a first try may have written the registry and failed at the reload.
            Undo::RetireApps(rows) => {
                crate::regen::regen(ctx, crate::tree::Tree::Apps, Some(txn), Budget::Long)
                    .map_err(|p| p.join("; "))
                    .and_then(|r| r.reload)
                    .and_then(|()| retired(cfg, rows, crate::tree::Tree::Apps))
            }
            // The old rows start only when every step before it put its part back (the files, the rebuild and the
            // supervisor's reload): else the supervisor may still hold the failed configuration, and a start would
            // run it again. The rows stay stopped then, and the answer says so.
            Undo::StartOld {
                id,
                rows,
                agent,
                started,
            } if unrestored => {
                if *started && (!rows.is_empty() || *agent) {
                    Err(format!(
                        "partial recovery: {id}'s rows ({}) are not started again, because the rollback above did not finish",
                        rows.join(", ")
                    ))
                } else {
                    Ok(())
                }
            }
            Undo::StartOld {
                id,
                rows,
                agent,
                started,
            } => {
                // A later try (a journal) follows an `app.stop` made since: the owner's stop stands.
                let wanted =
                    *started && !(journaled && desired(cfg, id).as_deref() == Some("stopped"));
                start_rows(cfg, id, rows, *agent, wanted)
            }
        };
        if let Err(e) = r {
            let stop = moving && !matches!(u, Undo::StopRows(_));
            let over = !moving
                && match u {
                    Undo::RemoveData(_) | Undo::SessionDir(..) => true,
                    Undo::StartOld { rows, .. } => {
                        !unrestored
                            && children_with(cfg, Budget::Long).is_some_and(|kids| {
                                let held = held_stopped(&kids);
                                !rows.iter().any(|r| held.contains(r))
                            })
                    }
                    _ => false,
                };
            unrestored |= restoring;
            open |= !over;
            problems.push(e);
            if stop {
                break;
            }
        }
        if !open {
            undo.list.truncate(i);
            undo.write();
        }
    }
    problems
}

/// The app whose data dir `path` is or is in (`<state>/data/apps/<id>`).
fn app_of_data(cfg: &Config, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(cfg.state.join("data/apps")).ok()?;
    Some(rel.iter().next()?.to_string_lossy().into_owned())
}

/// Remove a dir under `<state>/data` (2026-12-14 privilege review P3). `_boldsvc` owns `data` and `data/apps`, so a row
/// could put a link in their place, and root's `remove_dir_all` then deleted `<target>/<id>` (for example a component
/// dir). Now every component below `<state>/data` must be a real directory (`real_dirs`, no link followed), and
/// the delete runs as `_boldsvc` (`/bin/rm -rf`), so a link swapped in after the check reaches only what `_boldsvc` may
/// delete anyway. A path that is already gone is fine. With `app`, the delete runs as the user of that app's rows, who
/// made the dir (`mkdir_as_rows`): `_boldsvc` cannot enter the data of an app that has its own user.
pub(crate) fn remove_data(cfg: &Config, path: &Path, app: Option<&str>) -> Result<(), String> {
    if !real_dirs(cfg, path)? {
        return Ok(());
    }
    let mut cmd = Command::new(RM);
    cmd.args(["-rf", "--"]).arg(path);
    let limit = Duration::from_secs(120);
    let (o, who) = match app {
        Some(id) => (
            as_app_user(cfg, id, cmd, &[], limit),
            format!("the user of {id}'s rows"),
        ),
        None => (registry::as_svc(cfg, cmd, &[], limit), "_boldsvc".into()),
    };
    if !o.success() {
        return Err(format!("rm as {who}: {} {}", o.why(), o.stderr_tail()));
    }
    Ok(())
}

/// Make dirs under `data/apps` (and their parents), mode 0750. `data/apps` belongs to `_boldsvc`, so the dirs are made by
/// `_boldsvc` itself: root never writes or chowns under a dir that a workload controls (a link planted there reaches
/// only what `_boldsvc` may write anyway). Once app `id` runs as its pool user, `${data}` and the dirs in it are that
/// user's, and it makes them.
pub(crate) fn mkdir_as_rows(cfg: &Config, id: &str, dirs: &[PathBuf]) -> Result<(), String> {
    let mut cmd = Command::new(MKDIR);
    cmd.args(["-p", "-m", "0750", "--"]).args(dirs);
    let o = as_app_user(cfg, id, cmd, &[], Duration::from_secs(30));
    if !o.success() {
        return Err(format!(
            "mkdir as the user of {id}'s rows: {} {}",
            o.why(),
            o.stderr_tail()
        ));
    }
    Ok(())
}

/// Start `rows` through the supervisor and, with `agent`, the session agent or session row (`bootstrap` and
/// `kickstart`), when `started` (the app is wanted started). The agent stays down while its stopped marker is there: a
/// person stopped it. Every problem, joined: a bootstrap that leaves the agent not loaded is one (`agent_load`).
pub(crate) fn start_rows(
    cfg: &Config,
    id: &str,
    rows: &[String],
    agent: bool,
    started: bool,
) -> Result<(), String> {
    if !started {
        return Ok(());
    }
    let mut p: Vec<String> = rows
        .iter()
        .filter_map(|r| start_row(cfg, r, Budget::for_verb(Some("start"))).err())
        .collect();
    if agent && !stopped_path(cfg, id).exists() {
        match agent_load(cfg, id) {
            Err(e) => p.push(format!("session agent: {e}")),
            Ok(_) => {
                let _ = agent_launchctl(cfg, id, "kickstart");
                pkgsession::settle(cfg, id);
            }
        }
    }
    if p.is_empty() {
        Ok(())
    } else {
        Err(p.join("; "))
    }
}

/// What the undo left, for the answer of a failed change: `outcome`, and each undo that failed.
pub(crate) fn set_outcome(data: &mut Value, problems: &[String]) {
    if problems.is_empty() {
        data.set("outcome", s("restored"));
        return;
    }
    data.set("outcome", s("partial"));
    data.set(
        "undo_problems",
        arr(problems.iter().map(|p| s(p)).collect()),
    );
}

/// A failed install step: the exit code, the step, and why.
pub(crate) type StepErr = (ExitCode, &'static str, String);

pub(crate) fn internal(step: &'static str) -> impl Fn(String) -> StepErr {
    move |why| (ExitCode::Internal, step, why)
}

/// How long a purge waits for the supervisor to finish retiring the app's rows (1 s in test mode). It retries a
/// pending retirement each tick, and its own wait for a stop's grace is at most 7 s.
const RETIRE_EVIDENCE_WAIT: Duration = Duration::from_secs(15);

/// The rows whose retirement is not proven finished after `RETIRE_EVIDENCE_WAIT`: the service dir is still there, or
/// its absence cannot be read (an error other than "not found"), each with why.
pub(crate) fn await_retired(
    cfg: &Config,
    rows: &[String],
    tree: crate::tree::Tree,
) -> Vec<(String, String)> {
    let wait = if cfg.test_mode {
        Duration::from_secs(1)
    } else {
        RETIRE_EVIDENCE_WAIT
    };
    let t0 = std::time::Instant::now();
    loop {
        let pending: Vec<(String, String)> = rows
            .iter()
            .filter_map(|row| {
                let d = tree.sup_dir(cfg).join("scan").join(row);
                let why = match fs::symlink_metadata(&d) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                    Err(e) => format!("{}: {e}", d.display()),
                    Ok(_) => format!("its service dir {} is still there", d.display()),
                };
                Some((row.clone(), why))
            })
            .collect();
        if pending.is_empty() || t0.elapsed() >= wait {
            return pending;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Every row of `rows` retired by `tree` (`await_retired`), else the ones that are not, in words.
pub(crate) fn retired(
    cfg: &Config,
    rows: &[String],
    tree: crate::tree::Tree,
) -> Result<(), String> {
    let pending = await_retired(cfg, rows, tree);
    if pending.is_empty() {
        return Ok(());
    }
    let p: Vec<String> = pending.iter().map(|(r, w)| format!("{r} ({w})")).collect();
    Err(format!(
        "the supervisor has not finished retiring {}",
        p.join(", ")
    ))
}

/// Run `cmd` as the user app `id`'s rows run as: `_boldsvc` for an app in the main tree (`registry::as_svc`), the app's
/// own pool user for one in the apps tree, through the supervisor's checked drop (`bold-sup drop-exec <uid> -2 --
/// <cmd>`, as root: the same drop and checks as the rows'). In test mode the command runs as the test, as `as_svc`'s does.
pub(crate) fn as_app_user(
    cfg: &Config,
    id: &str,
    cmd: Command,
    env: &[(&str, &str)],
    timeout: Duration,
) -> crate::exec::Outcome {
    if crate::tree::Tree::of_app(cfg, id) == crate::tree::Tree::Main || cfg.test_mode {
        return registry::as_svc(cfg, cmd, env, timeout);
    }
    let Some(u) = receipt(cfg, id).and_then(|r| crate::pool::of_app(&r)) else {
        return crate::exec::Outcome {
            spawn_error: Some(format!(
                "{id} runs in the apps tree, but its receipt names no pool user"
            )),
            ..crate::exec::Outcome::default()
        };
    };
    let d = drop_exec_cmd(&cfg.sup_exe, u.uid, &cmd);
    crate::exec::run_as(d, None, env.iter().copied(), timeout)
}

/// `<sup> drop-exec <uid> <POOL_GID> -- <cmd's program> <cmd's args>`.
fn drop_exec_cmd(sup: &Path, uid: u32, cmd: &Command) -> Command {
    let mut d = Command::new(sup);
    d.arg("drop-exec")
        .arg(uid.to_string())
        .arg(bold_proto::paths::POOL_GID.to_string())
        .arg("--")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ni;
    use bold_proto::json::{self, arr};

    #[test]
    fn a_command_as_the_apps_pool_user_goes_through_the_supervisors_drop() {
        let mut c = Command::new("/c/ollama");
        c.args(["pull", "m"]);
        let d = drop_exec_cmd(Path::new("/Library/BoldOS/bin/bold-sup"), 902, &c);
        assert_eq!(d.get_program(), "/Library/BoldOS/bin/bold-sup");
        let args: Vec<_> = d
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "drop-exec",
                "902",
                "4294967294",
                "--",
                "/c/ollama",
                "pull",
                "m"
            ]
        );
    }

    /// The undo of a data dir runs as the user who made it: for an app with its own pool user, through the supervisor's
    /// drop to that user.
    #[test]
    fn the_undo_of_a_data_dir_runs_as_the_apps_own_user() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bh-undo-data-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.profile = crate::Profile::Appliance;
        cfg.sup_exe = root.join("fake-sup");
        let dir = cfg.state.join("data/apps/mes/new");
        fs::create_dir_all(dir.join("deep")).unwrap();
        fs::create_dir_all(cfg.state.join("receipts")).unwrap();
        fs::write(
            cfg.state.join("receipts/app-mes.json"),
            r#"{"runs_as":"pool","user":{"name":"_boldapp1","uid":901}}"#,
        )
        .unwrap();
        fs::write(
            &cfg.sup_exe,
            format!(
                "#!/bin/sh\necho \"$*\" > '{}'\nshift 4\nexec \"$@\"\n",
                root.join("sup.log").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cfg.sup_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let ctx = Ctx::open(cfg).unwrap();
        let problems = undo_all(&ctx, "t_1", vec![Undo::RemoveData(dir.clone())]);
        assert_eq!(problems, Vec::<String>::new());
        assert!(!dir.exists() && dir.parent().unwrap().is_dir());
        let log = fs::read_to_string(root.join("sup.log")).unwrap();
        assert!(log.starts_with("drop-exec 901 "), "{log}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Every undo entry reads back from the journal as it was written (`Undos::from_journal`), and an entry of a
    /// kind this release does not know makes the whole journal unreadable (nothing half replayed).
    #[test]
    fn every_undo_entry_round_trips_through_the_journal() {
        let all = vec![
            Undo::Remove(PathBuf::from("/x/a")),
            Undo::RemoveData(PathBuf::from("/x/data/apps/mes")),
            Undo::Component("mes".into()),
            Undo::Desired("mes".into(), None),
            Undo::Desired("mes".into(), Some("stopped".into())),
            Undo::Regen,
            Undo::Agent("mes".into()),
            Undo::Exclusion("mes".into(), "cell".into()),
            Undo::Secret("mes".into(), "licence".into()),
            Undo::VmNet,
            Undo::SessionDir("mes".into(), "cell".into()),
            Undo::PoolUser(
                "mes".into(),
                crate::pool::User {
                    name: "_boldapp1".into(),
                    uid: 401,
                },
            ),
            Undo::ComponentVersion("mes".into(), "1.0-436".into()),
            Undo::Restore(PathBuf::from("/x/r.json"), Some("{\"v\":1}\n".into())),
            Undo::Restore(PathBuf::from("/x/none.json"), None),
            Undo::GiveBack("mes".into(), "cell".into()),
            Undo::Adopt("mes".into(), "cell".into()),
            Undo::Reexclude("mes".into(), "cell".into(), "t_1".into()),
            Undo::Redeliver("mes".into(), obj(vec![("v", ni(1))])),
            Undo::StopRows(vec!["mes-hub".into(), "mes-cell".into()]),
            Undo::Bootout("mes".into()),
            Undo::StartOld {
                id: "mes".into(),
                rows: vec!["mes-hub".into()],
                agent: true,
                started: false,
            },
        ];
        let written: Vec<Value> = all.iter().map(Undo::to_json).collect();
        let doc = obj(vec![("undo", arr(written.clone()))]);
        let back = Undos::from_journal(&json::parse(&json::to_string(&doc)).unwrap()).unwrap();
        let again: Vec<Value> = back.into_list().iter().map(Undo::to_json).collect();
        assert_eq!(again, written);
        let mut unknown = written;
        unknown.push(obj(vec![("k", s("format_disk"))]));
        assert!(Undos::from_journal(&obj(vec![("undo", arr(unknown))])).is_none());
    }
}
