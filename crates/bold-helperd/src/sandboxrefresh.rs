//! `boldos app upgrade` for an app whose component is current but whose row sandbox drifted (`sandbox::drift`).

use crate::appcatalog::Catalog;
use crate::appundo::{self, StepErr, Undo, Undos};
use crate::sandbox::{
    apply, drop_stale, generation, pkg_root_of, plan, unwrap_rows, REFRESH_WAIT, REFRESH_WAIT_TEST,
};
use crate::tree::Budget;
use crate::{appfiles, applines, apptree, rowsandbox as rs, store, Ctx};
use bold_proto::catalog::App;
use bold_proto::json::{arr, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::ExitCode;
pub use rs::{applies, dir, params, profile_path, Gate};
use std::fs;
use std::time::{Duration, Instant};

/// `boldos app upgrade <id>` when the component is current but the row sandbox drifted (`drift`): write the profiles
/// and the fragment this release writes, restart the app's rows that run now, and wait until verify is green and each
/// of them is a new process (for a timer, a run that is over already is enough); else put everything back (fragment, profiles, the LAN receipt, the app receipt) and start
/// the rows that ran as they were. A row that does not run now (an idle on-demand row, a timer between runs, a row
/// stopped) is not woken: its next start is in the new profile. The caller holds the app's job, and no journal of the
/// app is open: the undo list is one (`appjournal::journal_path`, `kind: "refresh"`), because a row that a crash left
/// between its stop and its start reads as stopped by a person. Ok: the answer's data.
pub(crate) fn refresh(
    ctx: &Ctx,
    cat: &Catalog,
    app: &App,
    txn: &str,
) -> Result<Value, (StepErr, Vec<String>)> {
    let mut undo = Undos::journaled(
        crate::appjournal::journal_path(&ctx.cfg, &app.id),
        obj(vec![
            ("v", store::ni(1)),
            ("kind", s("refresh")),
            ("app", s(&app.id)),
            ("txn", s(txn)),
            ("boldos", s(crate::VERSION)),
            ("ts", s(&fmt_ts(now_ms()))),
            ("phase", s("steps")),
        ]),
    );
    match refresh_steps(ctx, cat, app, txn, &mut undo) {
        Ok(v) => {
            undo.set_head(|h| h.set("phase", s("committed")));
            undo.close("", &[]);
            Ok(v)
        }
        Err(e) => {
            let left = appundo::undo_left(ctx, txn, &mut undo);
            undo.close(e.1, &left);
            Err((e, left))
        }
    }
}

fn refresh_steps(
    ctx: &Ctx,
    cat: &Catalog,
    app: &App,
    txn: &str,
    undo: &mut Undos,
) -> Result<Value, StepErr> {
    let cfg = &ctx.cfg;
    let id = app.id.as_str();
    let internal = |w: &'static str| move |e: String| (ExitCode::Internal, w, e);
    let conflict = |w: &'static str, e: String| (ExitCode::StateConflict, w, e);
    match rs::gate(cfg) {
        Gate::Open => {}
        Gate::Closed(why) | Gate::Unknown(why) => return Err(conflict("sandbox", why)),
    }
    let frag = apptree::fragment_path(cfg, id);
    let doc = store::read_json(&frag)
        .ok_or_else(|| conflict("registry", "the app has no registry fragment".to_string()))?;
    let rc = appfiles::receipt(cfg, id)
        .ok_or_else(|| conflict("receipt", "the app has no receipt".to_string()))?;
    let root = pkg_root_of(&rc);
    let unwrapped = unwrap_rows(cfg, id, &doc)?;
    let row_ids: Vec<String> = unwrapped.iter().filter_map(|r| r.str_of("id")).collect();
    // The rows that run now, and their processes: only they restart, and each must come back as a new process.
    let kids = apptree::children_with(cfg, Budget::Long).ok_or_else(|| {
        (
            ExitCode::VerifyFailed,
            "supervisor",
            "bold-sup status did not answer, so which rows run is not known: nothing was changed"
                .to_string(),
        )
    })?;
    let before: Vec<(String, (i64, String))> = row_ids
        .iter()
        .filter_map(|r| Some((r.clone(), generation(&kids, r)?)))
        .collect();
    let running: Vec<String> = before.iter().map(|(r, _)| r.clone()).collect();

    // The undo runs newest first: the rows that ran start again last, after the registry is rebuilt from the old
    // files (and only when that rebuild and its reload worked: `appundo::undo_all`).
    undo.push(Undo::StartOld {
        id: id.to_string(),
        rows: running.clone(),
        agent: false,
        started: true,
    });
    undo.push(Undo::Regen);
    let (planned, sum) = plan(cfg, cat, app, &unwrapped, root.as_deref())?;
    // A LAN exposure: the receipt's loopback copy is planned the same way, with no write of its own. Each profile it
    // names must be one this plan writes, with the same text: the copy is of the same rows.
    let lan = crate::expose::receipt_path(cfg, id);
    let lan_rec = store::read_json(&lan).filter(|r| r.str_of("mode").as_deref() == Some("lan"));
    let mut lan_new = None;
    if let Some(mut rec) = lan_rec {
        if let Some(lo) = rec.get("fragment").cloned() {
            let lo_rows = unwrap_rows(cfg, id, &lo)?;
            let (lo_planned, _) = plan(cfg, cat, app, &lo_rows, root.as_deref())?;
            if let Some(p) = lo_planned
                .iter()
                .filter_map(|p| p.profile.as_ref())
                .find(|p| !planned.iter().any(|q| q.profile.as_ref() == Some(p)))
            {
                return Err(conflict(
                    "expose",
                    format!(
                        "the LAN receipt's loopback copy names the profile {} that the app's fragment does not: boldos expose off {id}, then expose it again",
                        p.0.display()
                    ),
                ));
            }
            rec.set(
                "fragment",
                obj(vec![
                    ("format", store::ni(1)),
                    ("rows", arr(lo_planned.into_iter().map(|p| p.row).collect())),
                ]),
            );
            lan_new = Some(rec);
        }
    }
    let mut rows = unwrapped.clone();
    apply(cfg, id, &mut rows, planned, undo)?;
    let new_doc = obj(vec![("format", store::ni(1)), ("rows", arr(rows))]);
    drop_stale(cfg, Some(&doc), &new_doc, undo)?;
    if let Some(rec) = lan_new {
        undo.push(Undo::Restore(lan.clone(), fs::read_to_string(&lan).ok()));
        store::write_json(&lan, &rec, 0o644).map_err(|e| internal("expose")(e.to_string()))?;
    }
    undo.push(Undo::Restore(frag.clone(), fs::read_to_string(&frag).ok()));
    store::write_json(&frag, &new_doc, 0o644).map_err(|e| internal("registry")(e.to_string()))?;
    let mut r = rc.clone();
    r.set("sandbox", sum.to_json());
    let rp = appfiles::receipt_path(cfg, id);
    undo.push(Undo::Restore(rp.clone(), fs::read_to_string(&rp).ok()));
    store::write_json(&rp, &r, 0o644).map_err(|e| internal("receipt")(e.to_string()))?;
    let regen = crate::apptree::regen_for(ctx, Some(txn), id, Budget::Long)
        .map_err(|p| (ExitCode::Internal, "registry", p.join("; ")))?;
    regen
        .reload
        .map_err(|e| (ExitCode::Internal, "registry", e))?;

    // A reload keeps a running process: each row that runs restarts, so it runs in its new profile. A stop that is
    // refused leaves the old process (and its old profile): the refresh fails then.
    undo.push(Undo::StopRows(running.clone()));
    undo.check("journal")?;
    for row in &running {
        apptree::sup_row_with(cfg, "stop", row, Budget::Long).map_err(|e| {
            (
                ExitCode::VerifyFailed,
                "stop",
                format!("{row} did not stop, so it keeps its old profile: {e}"),
            )
        })?;
        crate::appjournal::test_die(cfg, id, "refresh");
        undo.start(cfg, row, Budget::Long)
            .map_err(|e| (ExitCode::VerifyFailed, "start", e))?;
    }
    let wait = if cfg.test_mode {
        REFRESH_WAIT_TEST
    } else {
        REFRESH_WAIT
    };
    let timer = |kids: Option<&[Value]>, row: &str| {
        let mut kids = kids.unwrap_or_default().iter();
        let kid = kids.find(|c| c.str_of("id").as_deref() == Some(row));
        kid.and_then(|c| c.str_of("kind")).as_deref() == Some("timer")
    };
    let t0 = Instant::now();
    loop {
        let kids = apptree::children_with(cfg, Budget::Long);
        let mut why = applines::red_for_change(cfg, cat, id, kids.as_deref());
        let held = apptree::held_stopped(kids.as_deref().unwrap_or_default());
        // Each restarted row is a new process: another pid, or the same pid with another start time. Not one that a
        // person stopped since.
        for (row, old) in before.iter().filter(|(r, _)| !held.contains(r)) {
            match kids.as_deref().and_then(|k| generation(k, row)) {
                Some(g) if &g != old => {}
                Some(_) => why.push(format!(
                    "{row}: the same process still runs (pid {}), not a new one",
                    old.0
                )),
                // The start of a timer fires one run, and it may be over: `red_for_change` judges the row's state.
                None if timer(kids.as_deref(), row) => {}
                None => why.push(format!("{row}: no process runs after its start")),
            }
        }
        if why.is_empty() {
            break;
        }
        if t0.elapsed() >= wait {
            return Err((ExitCode::VerifyFailed, "health", why.join("; ")));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(obj(vec![
        ("app", s(id)),
        ("state", s("sandbox_refreshed")),
        ("rows", arr(row_ids.iter().map(|x| s(x)).collect())),
        ("restarted", arr(running.iter().map(|x| s(x)).collect())),
        ("sandbox", sum.to_json()),
        ("registry_rows", store::ni(regen.rows as i64)),
    ]))
}
