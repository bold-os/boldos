//! The replay of an open app journal (install, upgrade, move) that a dead helperd, a failed step or a panic left: at
//! helperd's start, again while it runs, and before a new install of the same app. Also the verify lines of the open
//! journals, and the one rule that deletes a component version that nothing needs. `appupgrade.rs` says how a journal
//! is written and when it goes.

use crate::appjournal::{
    change_of, install_journal_path, journal_path, open_journals, open_move, staged_path,
    INSTALL_OPEN, UPGRADE_OPEN,
};
use crate::appundo::{self, Undos};
use crate::component;
use crate::store;
use crate::tree::Budget;
use crate::{appfiles, apptree, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::{ident, VerifyLine};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a recovery at start waits for the supervisor to answer before it replays (a reload needs it).
const SUP_WAIT: Duration = Duration::from_secs(120);

/// The versions of component `name` that something needs, each with why, read from the receipts, the staged records and
/// the open journals. Err: one of them cannot be read, so nothing is known to be unused.
fn needed_versions(cfg: &Config, name: &str) -> Result<Vec<(String, &'static str)>, String> {
    // None: the file is not there.
    let read = |p: &Path| match (store::read_json(p), p.exists()) {
        (None, true) => Err(format!("{} cannot be read", p.display())),
        (doc, _) => Ok(doc),
    };
    let mut out = Vec::new();
    let mut need = |v: Option<String>, why| out.extend(v.map(|v| (v, why)));
    if let Some(r) = read(&component::receipt_path(cfg, name))? {
        need(r.str_of("version"), "it is the installed version");
    }
    for id in appfiles::installed_ids(cfg) {
        if let Some(r) = read(&appfiles::receipt_path(cfg, &id))? {
            let c = r.field("component");
            if c.and_then(|c| c.str_of("name")).as_deref() == Some(name) {
                need(c.and_then(|c| c.str_of("version")), "an app runs it");
            }
        }
        if let Some(r) = read(&staged_path(cfg, &id))? {
            let c = r.field("component").and_then(|c| c.str_of("id"));
            if c.as_deref() == Some(name) {
                need(r.str_of("to"), "a person has yet to approve it");
            }
        }
    }
    for p in open_journals(cfg) {
        let Some(d) = read(&p)? else { continue };
        if d.str_of("component").as_deref() == Some(name)
            && d.str_of("phase").as_deref() != Some("committed")
        {
            need(d.str_of("from"), "an open upgrade can go back to it");
            need(d.str_of("to"), "an open upgrade moves to it");
        }
    }
    Ok(out)
}

/// Delete each version dir of component `name` that nothing needs (`needed_versions`) and no process runs from. The one
/// rule for a dir that is left over: the old version after the soak, a staged version that the pin moved past, one that
/// was kept before. The caller holds the change lock. Returns each version with `removed`, or `kept: <why>`.
pub(crate) fn drop_unused(cfg: &Config, name: &str) -> Vec<(String, String)> {
    let dir = component::root(cfg).join(name);
    let needed = needed_versions(cfg, name);
    let state = |v: &str| -> Result<(), String> {
        if let Some((_, why)) = needed.as_ref()?.iter().find(|(n, _)| n == v) {
            return Err((*why).to_string());
        }
        if component::in_use(cfg, &dir.join(v))? {
            return Err("a process still runs from it".to_string());
        }
        component::remove_version(cfg, name, v).map_err(|e| e.to_string())
    };
    fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .map(|v| {
            let s = state(&v).map_or_else(|why| format!("kept: {why}"), |()| "removed".into());
            (v, s)
        })
        .collect()
}

/// `drop_unused` after an upgrade: what became of the old version's dir, for the answer.
pub(crate) fn drop_old(cfg: &Config, name: &str, from: &str, to: &str) -> String {
    drop_unused(cfg, name)
        .into_iter()
        .find(|(v, _)| v == from && from != to)
        .map_or_else(|| "none".to_string(), |(_, state)| state)
}

/// The journal at `path`, checked: its app and its document. Err: it must not be replayed (not a plain file of the
/// state root's owner, mode 0600, or it names no app or another one).
fn open_doc(cfg: &Config, path: &Path) -> Result<(String, Value), String> {
    use std::os::unix::fs::MetadataExt;
    let owner = fs::metadata(&cfg.state).map_err(|e| e.to_string())?.uid();
    let m = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !m.file_type().is_file() || m.uid() != owner || m.mode() & 0o077 != 0 {
        return Err(format!(
            "{} is not a 0600 file of the state root's owner: not replayed",
            path.display()
        ));
    }
    let doc = store::read_json(path).ok_or_else(|| format!("{}: not JSON", path.display()))?;
    let id = doc.str_of("app").unwrap_or_default();
    let same_file = path == journal_path(cfg, &id) || path == install_journal_path(cfg, &id);
    if id.is_empty() || !same_file || !ident::id_ok(&id) {
        return Err(format!(
            "{}: it names no app, or another app",
            path.display()
        ));
    }
    Ok((id, doc))
}

/// The undo list of a journal. Err: an entry this release does not read (nothing is replayed then).
fn undos_of(path: &Path, doc: &Value) -> Result<Undos, String> {
    Undos::from_journal(doc)
        .ok_or_else(|| format!("{}: an entry this release does not read", path.display()))
}

/// Replay one journal (`recover`): what was done, as the event's data. Err: it was not replayed (`open_doc`, or an
/// entry this release does not read); the file stays for a person.
pub(crate) fn recover_one(ctx: &Ctx, path: &Path) -> Result<Value, String> {
    let cfg = &ctx.cfg;
    let (id, doc) = open_doc(cfg, path)?;
    let f = |k: &str| doc.str_of(k).unwrap_or_default();
    let (name, from, to, txn, phase) = (f("component"), f("from"), f("to"), f("txn"), f("phase"));
    let mut data = vec![
        ("app", s(&id)),
        ("from", s(&from)),
        ("to", s(&to)),
        ("phase", s(&phase)),
        ("txn", s(&txn)),
    ];
    let change = change_of(&doc);
    data.push(("change", s(change)));
    if change == "install"
        && appfiles::receipt(cfg, &id).is_some_and(|r| r.str_of("txn").as_deref() != Some(&txn))
    {
        // Another change installed the app since (a release that does not read this journal): that one stands.
        fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
        data.push(("outcome", s("superseded")));
        return Ok(obj(data));
    }
    if phase == "committed" && change != "upgrade" {
        // Nothing is left to do: only an upgrade has an old component to delete.
        fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
        data.push(("outcome", s("committed")));
        return Ok(obj(data));
    }
    if phase == "committed" {
        // The soak passed before the restart: only the old dir is left to go (when nothing uses it).
        // The staged record goes too, or the next call for this version would ask a person again.
        let state = drop_old(cfg, &name, &from, &to);
        let _ = fs::remove_file(staged_path(cfg, &id));
        let _ = fs::remove_file(path);
        data.push(("outcome", s("committed")));
        data.push(("old_component", s(&state)));
        return Ok(obj(data));
    }
    let mut undo = undos_of(path, &doc)?.on_journal(path.to_path_buf(), doc.clone());
    let problems = appundo::undo_left(ctx, &txn, &mut undo);
    appundo::after_receipts_change(cfg);
    if !problems.is_empty() {
        data.push((
            "undo_problems",
            arr(problems.iter().map(|p| s(p)).collect()),
        ));
    }
    if !undo.done() {
        // What is left stays for the next try (`retry_loop`).
        undo.set_head(|h| h.set("waits", s(&problems.join("; "))));
        data.push(("outcome", s("partial")));
        data.push(("backoff", json::b(false)));
        return Ok(obj(data));
    }
    let _ = fs::remove_file(path);
    if change == "upgrade" {
        let _ = fs::remove_file(staged_path(cfg, &id));
    }
    // A crash must not loop: the version waits (1 h, then 6 h), as a download that did not arrive whole. A step that
    // failed was answered to its caller: no back-off for it.
    let backoff = !to.is_empty()
        && doc.str_of("failed").is_none()
        && crate::channel::back_off(cfg, &id, &to).is_ok();
    data.push(("outcome", s("restored")));
    data.push(("backoff", json::b(backoff)));
    Ok(obj(data))
}

/// `verify` (and `verify apps`): a line `<id>.upgrade_open` for each open journal. Info while an upgrade runs, or until
/// helperd's start replays one that a dead helperd left. Red when a rollback did not finish (`waits`: helperd tries it
/// again) and when the journal cannot be replayed (a person must look).
pub fn journal_lines(cfg: &Config) -> Vec<VerifyLine> {
    open_journals(cfg)
        .into_iter()
        .map(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let id = name
                .trim_end_matches(UPGRADE_OPEN)
                .trim_end_matches(INSTALL_OPEN);
            let mut l = VerifyLine {
                module: "apps".into(),
                check: format!("{id}.upgrade_open"),
                want: "closed".into(),
                ..Default::default()
            };
            let doc = open_doc(cfg, &p).and_then(|(_, d)| {
                if d.str_of("phase").as_deref() != Some("committed") {
                    undos_of(&p, &d)?;
                }
                Ok(d)
            });
            match doc {
                Err(why) => {
                    l.got = "not_replayable".into();
                    let end = if open_move(cfg, id) {
                        "a person must look: its data may be its own user's"
                    } else if name.ends_with(INSTALL_OPEN) {
                        "a person must look, then delete the file"
                    } else {
                        "boldos app remove --app <id> ends it"
                    };
                    l.detail = format!(
                        "an open journal that helperd cannot replay: {why}; {}",
                        end.replace("<id>", id)
                    );
                }
                Ok(d) => {
                    let f = |k: &str| d.str_of(k).unwrap_or_default();
                    let what = change_of(&d);
                    l.got = match what {
                        "upgrade" => format!("{} {} -> {}", f("phase"), f("from"), f("to")),
                        _ => format!("{} {what}", f("phase")),
                    };
                    if let Some(why) = d.str_of("waits") {
                        l.detail = format!(
                            "the rollback of this {what} is not finished, and the app may be stopped: {why}; helperd tries it again while it runs"
                        );
                    } else {
                        l.want = "info".into();
                        l.ok = true;
                        l.detail = format!(
                            "an open {what} journal ({}): a change that runs, or one that helperd's start rolls back",
                            p.display()
                        );
                    }
                }
            }
            l
        })
        .collect()
}

/// At start (`update::start`, under the change lock): each upgrade a helperd that died left open is rolled back (or,
/// past its soak, finished), each with an `update.step` event (`step: app-recover`). The supervisor is waited for
/// first (at most `SUP_WAIT`): the rollback reloads it and starts the old rows. When it does not answer, nothing is
/// undone and the journals stay for `retry`.
pub fn recover(ctx: &Ctx) {
    crate::appjournal::drop_leftovers(&ctx.cfg);
    replay(ctx, true);
}

/// One more try of every journal that is still open (`retry_loop`, under the change lock).
pub fn retry(ctx: &Ctx) {
    replay(ctx, false);
}

fn replay(ctx: &Ctx, at_start: bool) {
    let cfg = &ctx.cfg;
    let open = open_journals(cfg);
    if open.is_empty() {
        return;
    }
    let wait = if at_start && !cfg.test_mode {
        SUP_WAIT
    } else {
        Duration::ZERO
    };
    let t0 = Instant::now();
    let answers = loop {
        if apptree::children_with(cfg, Budget::Long).is_some() {
            break true;
        }
        if t0.elapsed() >= wait {
            break false;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    for path in open {
        let (id, before) = open_doc(cfg, &path).ok().unzip();
        // An `app.stop` holds only its app's lock and records the stop last: until it ends, the next try is soon enough.
        let Ok(_app) = id
            .map(|id| ctx.try_app_lock(&id, "app-recover", "app.upgrade"))
            .transpose()
        else {
            continue;
        };
        let waited = before.as_ref().and_then(|d| d.str_of("waits"));
        let committed = before
            .as_ref()
            .is_some_and(|d| d.str_of("phase").as_deref() == Some("committed"));
        let done = match before {
            // Past its soak only the old dir is left to go: that needs no supervisor.
            Some(mut d) if !answers && !committed => {
                let why = "the supervisor does not answer, so nothing was undone yet";
                if waited.as_deref() != Some(why) {
                    d.set("waits", s(why));
                    if let Err(e) = store::write_json(&path, &d, 0o600) {
                        bold_proto::logeln!("bold-helperd: {}: {e}", path.display());
                    }
                }
                Ok(obj(vec![
                    ("app", json::opt_s(&d.str_of("app"))),
                    ("to", json::opt_s(&d.str_of("to"))),
                    ("change", s(change_of(&d))),
                    ("outcome", s("waiting")),
                    ("why", s(why)),
                ]))
            }
            _ => recover_one(ctx, &path),
        };
        let now_waits = open_doc(cfg, &path)
            .ok()
            .and_then(|(_, d)| d.str_of("waits"));
        let (sev, msg, data) = match done {
            Ok(d) => {
                let id = d.str_of("app").unwrap_or_default();
                let to = d
                    .str_of("to")
                    .filter(|t| !t.is_empty())
                    .map(|t| format!(" to {t}"))
                    .unwrap_or_default();
                let what = d.str_of("change").unwrap_or_default();
                let outcome = d.str_of("outcome").unwrap_or_default();
                // The same problem again is not a new event.
                if !at_start && now_waits.is_some() && now_waits == waited {
                    continue;
                }
                match outcome.as_str() {
                    "committed" => (
                        Sev::Info,
                        format!("the {what} of {id}{to} had passed its soak before helperd restarted: finished"),
                        d,
                    ),
                    "superseded" => (
                        Sev::Info,
                        format!("an old journal of the {what} of {id} is gone: a later change installed the app"),
                        d,
                    ),
                    "restored" => (
                        Sev::Warn,
                        format!("the {what} of {id}{to} did not finish: rolled back ({outcome})"),
                        d,
                    ),
                    _ => (
                        Sev::Error,
                        format!(
                            "the rollback of {id}'s {what}{to} is not finished ({outcome}): {}; helperd tries it again while it runs",
                            now_waits.unwrap_or_default()
                        ),
                        d,
                    ),
                }
            }
            Err(_) if !at_start => continue,
            Err(why) => (
                Sev::Warn,
                format!("an open upgrade journal was not replayed: {why}"),
                obj(vec![("why", s(&why))]),
            ),
        };
        let mut data = data;
        data.set("step", s("app-recover"));
        ctx.event("update.step", sev, &msg, None, data, None);
    }
}

/// The pause before try `n` (from 0) of an open journal: 30 s, doubling, at most 5 min.
fn retry_pause(n: u32) -> Duration {
    Duration::from_secs((30u64 << n.min(4)).min(300))
}

/// While helperd runs: an open journal that no upgrade is using (the change lock is free) is tried again. A failed
/// step, a panic or a start that could not finish a rollback leaves one. The journals are read again under the lock,
/// so an upgrade that began meanwhile is never touched.
pub fn retry_loop(ctx: &Ctx) {
    let mut n = 0;
    loop {
        std::thread::sleep(retry_pause(n));
        if open_journals(&ctx.cfg).is_empty() {
            n = 0;
            continue;
        }
        if let Ok(_g) = ctx.try_lock("app-recover", "app.upgrade") {
            retry(ctx);
            n = n.saturating_add(1);
        }
    }
}
