//! `app.isolate` (`boldos app isolate <id>`): an installed app moves to its own pool user (the owner's six decisions of
//! 2026-12-21, `docs/decisions.md`). Tier 2, the command line only, outside the update switch, and only for an app the
//! signed catalogue marks as tested under a pool user (`pool_tested`).
//!
//! In order:
//! 1. **Look, change nothing** (`preflight`): the mark, an apps tree, no LAN exposure, the app started and green, and
//!    data the re-own can finish (`appdata::preflight`).
//! 2. **The user.** The receipt names one (refused when its account is gone or changed), or one is taken now, before
//!    anything stops. It is written to the receipt for
//!    good and no undo frees it: a pool user stays with its app, and freeing it (`pool::free`) would give root what it
//!    still owns in the data. So no failure here can leave app data owned by root.
//! 3. **Stop** the rows and the session agent, take the fragment out of the main tree, and wait until that tree has
//!    retired the rows: no process of the app is left that could write while the owner changes.
//! 4. **Re-own** the data and the session data (`appdata::to_pool`).
//! 5. **Switch**: the receipt says `runs_as: "pool"`, the fragment is planned again for the apps tree, that tree reloads.
//! 6. **Start and watch** for `SOAK`, looking every `POLL`: every line of the app green, every row a process of the pool
//!    uid, and the same process throughout. A row with no pid and a session row that waits for a login do not pass. A
//!    timer passes once a run of it was seen as the pool uid.
//!
//! **The journal** is the app's one open-change journal (`appjournal::journal_path`) with `kind: "move"`, so the replay at
//! the next start, the retries, the red line in verify and the block on other changes are the upgrade's. A move's undo
//! stops at its first failure (`appundo::undo_left`): the old rows never start over data that did not go back.

use crate::appagent;
use crate::appcatalog::Catalog;
use crate::appfiles;
use crate::appjournal;
use crate::appjournal::journal_path;
use crate::appjournal::{test_die, TEST_CRASH};
use crate::applines;
use crate::applookup;
use crate::apptree;
use crate::appundo;
use crate::appundo::{StepErr, Undo, Undos};
use crate::regen::regen;
use crate::tree::{Budget, Tree};
use crate::{appdata, pkgsession, pool, store, Config, Ctx};
use bold_proto::catalog::App;
use bold_proto::json::{arr, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const VERB: &str = "app.isolate";
/// How long the rows have to be green as the pool user (the upgrade's wait).
const HEALTH_WAIT: Duration = Duration::from_secs(90);
/// How long the app is watched after that (the owner's decision 4 of 6).
const SOAK: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(500);

/// The fragment of `id` in `tree`, whatever its receipt says now.
fn fragment_in(cfg: &Config, id: &str, tree: Tree) -> PathBuf {
    tree.fragments_dir(cfg).join(format!("app-{id}.json"))
}

fn conflict(step: &'static str, why: impl Into<String>) -> StepErr {
    (ExitCode::StateConflict, step, why.into())
}

/// What must hold before anything changes: the receipt, and the app's rows.
fn preflight(cfg: &Config, cat: &Catalog, app: &App) -> Result<(Value, Vec<String>), StepErr> {
    let id = app.id.as_str();
    if !app.pool_tested {
        return Err((
            ExitCode::RefusedByPolicy,
            "tested",
            format!("this release's catalogue does not mark {id} as tested under its own user"),
        ));
    }
    if !Tree::Apps.exists(cfg) {
        return Err(conflict("tree", Tree::Apps.absent()));
    }
    let rc =
        appfiles::receipt(cfg, id).ok_or_else(|| conflict("receipt", "the app has no receipt"))?;
    if crate::expose::receipt_path(cfg, id).exists() {
        return Err(conflict(
            "expose",
            format!("{id} is exposed on the network: boldos expose off {id} first"),
        ));
    }
    if appfiles::desired(cfg, id).as_deref() == Some("stopped") {
        return Err(conflict(
            "stopped",
            format!(
                "{id} is stopped, so the move could not see it run: boldos app start {id} first"
            ),
        ));
    }
    let rows = appfiles::installed_rows(cfg, app);
    if rows.is_empty() {
        return Err(conflict(
            "rows",
            format!("{id} has no supervisor rows to move"),
        ));
    }
    let kids = apptree::children_with(cfg, Budget::Long);
    let red = red_lines(cfg, cat, id, kids.as_deref());
    if !red.is_empty() {
        return Err(conflict(
            "health",
            format!("{id} is not green before the move: {}", red.join("; ")),
        ));
    }
    let blocks =
        appdata::preflight(cfg, id, &pkgsession::dirs_of(&rc)).map_err(|e| conflict("data", e))?;
    if !blocks.is_empty() {
        let more = blocks.len().saturating_sub(10);
        let mut why = blocks.into_iter().take(10).collect::<Vec<_>>().join("; ");
        if more > 0 {
            why.push_str(&format!("; and {more} more"));
        }
        return Err(conflict("data", why));
    }
    Ok((rc, rows))
}

/// The app's lines that do not pass: a red one, and a session row that waits for a login (green in verify, but then
/// it was not seen to run).
fn red_lines(cfg: &Config, cat: &Catalog, id: &str, kids: Option<&[Value]>) -> Vec<String> {
    applines::lines_for(cfg, cat, id, kids)
        .iter()
        .filter(|l| l.failed() || l.got == "needs_login")
        .map(|l| format!("{}: want {}, got {} ({})", l.check, l.want, l.got, l.detail))
        .collect()
}

/// What was seen of the rows: each row's process (pid, start time), and the timers seen to run.
#[derive(Default)]
struct Seen {
    procs: BTreeMap<String, (i32, u64)>,
}

/// One look at the app: what does not pass now. `watch`: a row must be the process it was before.
fn look(
    (cfg, cat, id): (&Config, &Catalog, &str),
    (rows, uid): (&[String], u32),
    seen: &mut Seen,
    watch: bool,
) -> Vec<String> {
    let kids = apptree::children_with(cfg, Budget::Long);
    let mut why = red_lines(cfg, cat, id, kids.as_deref());
    for row in rows {
        let kid = kids
            .iter()
            .flatten()
            .find(|c| c.str_of("id").as_deref() == Some(row));
        let timer = kid.and_then(|c| c.str_of("kind")).as_deref() == Some("timer");
        let got = kid
            .and_then(|c| c.num_of("pid"))
            .filter(|p| *p > 1.0)
            .and_then(|p| bold_sys::identity(p as i32).map(|(start, u)| ((p as i32, start), u)));
        match (got, seen.procs.get(row)) {
            (Some((_, u)), _) if u != uid => why.push(format!("{row} runs as uid {u}, not {uid}")),
            (Some((p, _)), Some(old)) if watch && !timer && p != *old => why.push(format!(
                "{row} is another process than before: it restarted"
            )),
            (Some((p, _)), _) => {
                seen.procs.insert(row.clone(), p);
            }
            (None, Some(_)) if timer => {}
            (None, _) if timer => why.push(format!("{row}: no run of this timer was seen yet")),
            (None, _) => why.push(format!("{row} has no running process")),
        }
    }
    why
}

/// Green within the wait, then watched for the whole soak.
fn watched(
    at: (&Config, &Catalog, &str),
    rows: (&[String], u32),
    undo: &mut Undos,
) -> Result<(), StepErr> {
    let cfg = at.0;
    let (wait, soak, poll) = if cfg.test_mode {
        (
            Duration::from_secs(2),
            Duration::from_millis(600),
            Duration::from_millis(100),
        )
    } else {
        (HEALTH_WAIT, SOAK, POLL)
    };
    let mut seen = Seen::default();
    let t0 = Instant::now();
    loop {
        let why = look(at, rows, &mut seen, false);
        if why.is_empty() {
            break;
        }
        if t0.elapsed() >= wait {
            return Err((ExitCode::VerifyFailed, "health", why.join("; ")));
        }
        std::thread::sleep(poll);
    }
    undo.set_head(|h| h.set("phase", s("soak")));
    undo.check("journal")?;
    let t0 = Instant::now();
    while t0.elapsed() < soak {
        test_die(cfg, at.2, "soak");
        std::thread::sleep(poll);
        let why = look(at, rows, &mut seen, true);
        if !why.is_empty() {
            return Err((
                ExitCode::VerifyFailed,
                "soak",
                format!(
                    "green at first, then not after {} s: {}",
                    t0.elapsed().as_secs(),
                    why.join("; ")
                ),
            ));
        }
    }
    Ok(())
}

/// The app's pool user: the receipt's, when its account is there as BoldOS made it (else the move is refused), or one
/// taken now and written to the receipt for good (module comment, 2).
fn user_for(cfg: &Config, id: &str, rc: &Value, txn: &str) -> Result<(pool::User, Value), StepErr> {
    if let Some(u) = pool::user_of(rc).map_err(|e| conflict("user", e))? {
        pool::usable(cfg, id, &u).map_err(|e| conflict("user", e))?;
        return Ok((u, rc.clone()));
    }
    let (u, _) = pool::take(cfg, id, txn).map_err(|e| conflict("user", e))?;
    let mut rc = rc.clone();
    rc.set("user", u.to_json());
    store::write_json(&appfiles::receipt_path(cfg, id), &rc, 0o644)
        .map_err(|e| appundo::internal("receipt")(e.to_string()))?;
    Ok((u, rc))
}

/// `app.isolate`.
pub fn isolate(ctx: &Ctx, id: &str, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    if let Some(f) = appjournal::refuse_open(cfg, VERB, id) {
        return f;
    }
    let cat = match applookup::catalogue_or_fail(cfg, VERB) {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let app = match applookup::installed_app(cfg, &cat, VERB, id) {
        Ok(a) => a,
        Err(f) => return *f,
    };
    if appfiles::receipt(cfg, id).is_some_and(|r| appdata::runs_as_pool(&r)) {
        let mut e = Envelope::new(VERB, true);
        e.data = Some(obj(vec![("app", s(id)), ("state", s("already_isolated"))]));
        e.next = vec!["boldos verify apps".to_string()];
        return (ExitCode::Ok, e);
    }
    let refused = |(code, what, why): StepErr| {
        let (code, mut e) = applookup::fail(
            VERB,
            code,
            &format!("{what} check failed: {why}; nothing was stopped"),
            Some("boldos verify apps"),
        );
        e.data = Some(obj(vec![("app", s(id)), ("failed", s(what))]));
        (code, e)
    };
    let ready =
        preflight(cfg, &cat, app).and_then(|(rc, rows)| Ok((user_for(cfg, id, &rc, txn)?, rows)));
    let ((user, rc), rows) = match ready {
        Ok(x) => x,
        Err(e) => return refused(e),
    };
    let journal = journal_path(cfg, id);
    let mut undo = Undos::journaled(
        journal.clone(),
        obj(vec![
            ("v", store::ni(1)),
            ("kind", s("move")),
            ("app", s(id)),
            ("rows", arr(rows.iter().map(|r| s(r)).collect())),
            ("txn", s(txn)),
            ("boldos", s(crate::VERSION)),
            ("ts", s(&fmt_ts(now_ms()))),
            ("phase", s("steps")),
        ]),
    );
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        steps(ctx, (&cat, app), (&rc, &user, &rows), txn, &mut undo)
    }));
    let done = match done {
        Ok(d) => d,
        Err(p) if p.downcast_ref::<&str>() == Some(&TEST_CRASH) => std::panic::resume_unwind(p),
        Err(_) => Err((ExitCode::Internal, "panic", "the move panicked".to_string())),
    };
    match done {
        Ok(data) => {
            let _ = appjournal::drop_journal(cfg, id);
            let mut e = Envelope::new(VERB, true);
            e.changed = true;
            e.checks = applines::lines_for(cfg, &cat, id, apptree::sup_children(cfg).as_deref());
            e.next = vec!["boldos verify apps".to_string()];
            e.data = Some(data);
            (ExitCode::Ok, e)
        }
        Err((code, what, why)) => {
            let left = appundo::undo_left(ctx, txn, &mut undo);
            undo.close(what, &left);
            appundo::after_receipts_change(cfg);
            let (code, mut e) = applookup::fail(
                VERB,
                code,
                &format!("{what} check failed: {why}"),
                Some("boldos verify apps"),
            );
            let mut data = obj(vec![("app", s(id)), ("failed", s(what))]);
            appundo::set_outcome(&mut data, &left);
            if !left.is_empty() {
                e.changed = true;
            }
            e.data = Some(data);
            (code, e)
        }
    }
}

/// Steps 3 to 6 of the module comment. Each undo is in the journal before its step runs.
fn steps(
    ctx: &Ctx,
    (cat, app): (&Catalog, &App),
    (rc, user, rows): (&Value, &pool::User, &[String]),
    txn: &str,
    undo: &mut Undos,
) -> Result<Value, StepErr> {
    let cfg = &ctx.cfg;
    let id = app.id.as_str();
    let dirs = pkgsession::dirs_of(rc);
    let agent = crate::pkgsession::has_agent(cfg, app) || appagent::plist_path(cfg, id).exists();
    let main = fragment_in(cfg, id, Tree::Main);
    let old = store::read_json(&main)
        .ok_or_else(|| conflict("registry", "the app has no fragment in the main tree"))?;
    let regen_err = |p: Vec<String>| (ExitCode::Internal, "registry", p.join("; "));
    let reload_err = |e: String| (ExitCode::Internal, "registry", e);
    let text = |p: &PathBuf| std::fs::read_to_string(p).ok();

    // 3. Stopped, and gone from the main tree.
    undo.push(Undo::StartOld {
        id: id.to_string(),
        rows: rows.to_vec(),
        agent,
        started: true,
    });
    undo.check("journal")?;
    for row in rows {
        apptree::sup_row_with(cfg, "stop", row, Budget::Long)
            .map_err(|e| (ExitCode::VerifyFailed, "stop", e))?;
    }
    if agent {
        appagent::agent_bootout(cfg, id).map_err(|e| (ExitCode::VerifyFailed, "stop", e))?;
    }
    undo.push(Undo::Regen);
    undo.push(Undo::Restore(main.clone(), text(&main)));
    undo.check("journal")?;
    std::fs::remove_file(&main).map_err(|e| appundo::internal("registry")(e.to_string()))?;
    regen(ctx, Tree::Main, Some(txn), Budget::Long)
        .map_err(regen_err)?
        .reload
        .map_err(reload_err)?;
    appundo::retired(cfg, rows, Tree::Main).map_err(|e| (ExitCode::VerifyFailed, "retire", e))?;
    test_die(cfg, id, "stopped");

    // 4. The data.
    undo.push(Undo::DataBack(id.to_string(), user.clone(), dirs.clone()));
    undo.check("journal")?;
    let moved = appdata::to_pool(cfg, id, user, &dirs).map_err(appundo::internal("data"))?;
    test_die(cfg, id, "data");

    // 5. The switch. `RetireApps` runs after the files below are back: the apps tree without the app, its rows gone.
    undo.push(Undo::RetireApps(rows.to_vec()));
    let rp = appfiles::receipt_path(cfg, id);
    undo.push(Undo::Restore(rp.clone(), text(&rp)));
    undo.check("journal")?;
    let mut new_rc = rc.clone();
    new_rc.set("runs_as", s("pool"));
    store::write_json(&rp, &new_rc, 0o644)
        .map_err(|e| appundo::internal("receipt")(e.to_string()))?;
    // Planned again now that the receipt says so: the profiles' parameters name the apps tree.
    let (doc, sum) = crate::sandbox::rewrap_fragment(cfg, cat, app, &old, undo)?;
    if let Some(sum) = sum {
        new_rc.set("sandbox", sum.to_json());
        store::write_json(&rp, &new_rc, 0o644)
            .map_err(|e| appundo::internal("receipt")(e.to_string()))?;
    }
    Tree::Apps
        .ensure_layout(cfg)
        .map_err(appundo::internal("registry"))?;
    let frag = fragment_in(cfg, id, Tree::Apps);
    undo.push(Undo::Restore(frag.clone(), None));
    undo.check("journal")?;
    store::write_json(&frag, &doc, 0o644)
        .map_err(|e| appundo::internal("registry")(e.to_string()))?;
    undo.push(Undo::StopRows(rows.to_vec()));
    if agent {
        undo.push(Undo::Bootout(id.to_string()));
    }
    undo.check("journal")?;
    regen(ctx, Tree::Apps, Some(txn), Budget::Long)
        .map_err(regen_err)?
        .reload
        .map_err(reload_err)?;
    test_die(cfg, id, "registry");

    // 6. Started, then watched.
    for row in rows {
        undo.start(cfg, row, Budget::for_verb(Some("start")))
            .map_err(|e| (ExitCode::VerifyFailed, "start", e))?;
    }
    appundo::start_rows(cfg, id, &[], agent, true)
        .map_err(|e| (ExitCode::VerifyFailed, "start", e))?;
    let uid = pool::run_uid(cfg, user);
    watched((cfg, cat, id), (rows, uid), undo)?;
    // Nothing fails from here: an undo now would write `committed` beside its own entries, and a later try would drop
    // them. When the record did not reach the disk and the journal cannot go, a later try puts the whole app back.
    undo.set_head(|h| h.set("phase", s("committed")));
    if let Err((_, _, why)) = undo.check("journal") {
        bold_proto::logeln!("bold-helperd: the move of {id} passed: {why}");
    }
    test_die(cfg, id, "commit");
    appundo::after_receipts_change(cfg);
    Ok(obj(vec![
        ("app", s(id)),
        ("state", s("isolated")),
        ("user", user.to_json()),
        ("rows", arr(rows.iter().map(|r| s(r)).collect())),
        ("data", moved.to_json("", &user.name)),
    ]))
}
