//! `svc.start`, `svc.stop` and `svc.restart` (Tier 1): one supervisor row, through `bold-sup` as root (the control socket takes a state change only from uid 0).
//! The caller (`dispatch::job`) holds the single-flight lock, writes the job record and the audit lines.
//!
//! Verify after: the row's own verdict must read `running` (start, restart) or `stopped` (stop) before the
//! settle time ends (`scheduled` is the running state of a timer between its runs). A row that reads `failed`, `held` or `blocked` is red at once.
//!
//! No rollback. The change is the person's intent for one row, and its undo would be the opposite of what they
//! asked: a stop that is put back to start, or a restart that is put back to stopped, hides the failure and
//! fights the request. A red verdict is reported with the row's reason, and the row stays as the supervisor
//! left it. This follows `app.start` and `app.stop`.

use crate::answer::refuse;
use crate::applines::as_wanted;
use crate::apptree::{children_with, sup_row};
use crate::tree::Budget;
use crate::Ctx;
use bold_proto::json::{b, obj, s, Value};
use bold_proto::{Envelope, ExitCode, VerifyLine};
use std::thread::sleep;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(200);

fn child<'a>(children: &'a [Value], row: &str) -> Option<&'a Value> {
    children
        .iter()
        .find(|c| c.str_of("id").as_deref() == Some(row))
}

fn state_of(c: Option<&Value>) -> (String, String) {
    match c {
        Some(c) => (
            c.str_of("state").unwrap_or_else(|| "unknown".into()),
            c.str_of("why").unwrap_or_default(),
        ),
        None => (
            "absent".into(),
            "not one of the supervisor's services".into(),
        ),
    }
}

/// `verb` is `svc.start`, `svc.stop` or `svc.restart`; `uid` is the caller's, `txn` the job's. A stop while an update switch is
/// open is recorded as the person's intent first (`layout::record_stop`), so health accepts the row stopped.
///
/// A package's session row is not a supervisor row: it goes to `pkgsession::svc` (the app's LaunchAgent).
pub fn run(ctx: &Ctx, verb: &str, row: &str, uid: u32, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let action = verb.trim_start_matches("svc.");
    if let Some(app) = crate::pkgsession::app_of_row(cfg, row) {
        let soak = if action == "stop" {
            crate::layout::record_stop(ctx, verb, &[row.to_string()], uid)
        } else {
            None
        };
        let (code, mut e) = crate::pkgsession::svc(ctx, verb, &app, row, txn);
        if let (Some(v), Some(d)) = (soak, e.data.as_mut()) {
            d.set("soak", v);
        }
        return (code, e);
    }
    if action != "stop" {
        if let Some(f) = crate::appjournal::open_move_of_row(cfg, row)
            .and_then(|app| crate::appjournal::refuse_open(cfg, verb, &app))
        {
            return f;
        }
    }
    let want = if action == "stop" {
        "stopped"
    } else {
        "running"
    };
    // Every supervisor call of a stop has the stop's budget (round-7 review, Astra N2, 2026-12-14): the status read
    // before it and the reads that verify it, not only the `stop` itself. A 6 s `launchctl print` failed the first
    // read at 5 s, and the stop that would free memory was never sent.
    let budget = if action == "stop" {
        Budget::Long
    } else {
        Budget::Short
    };
    let Some(before) = children_with(cfg, budget) else {
        return refuse(
            verb,
            ExitCode::Internal,
            "the supervisor does not answer",
            Some("boldos status"),
        );
    };
    let Some(first) = child(&before, row) else {
        return refuse(
            verb,
            ExitCode::Usage,
            "unknown service",
            Some("boldos status --json lists the services"),
        );
    };
    let (was, _) = state_of(Some(first));
    let timer = first.str_of("kind").as_deref() == Some("timer");
    let changed = action == "restart" || was != want;
    // Before the stop is sent: health must never see the stop without its record.
    let soak = if action == "stop" {
        crate::layout::record_stop(ctx, verb, &[row.to_string()], uid)
    } else {
        None
    };
    let mut e = Envelope::new(verb, true);
    if let Err(why) = sup_row(cfg, action, row) {
        e.ok = false;
        e.error = Some(why);
    }
    // Verify: poll the verdict until it settles.
    let deadline = Instant::now() + cfg.svc_settle;
    let (got, why) = loop {
        let cur = children_with(cfg, budget);
        let (st, why) = state_of(cur.as_deref().and_then(|c| child(c, row)));
        let bad = matches!(st.as_str(), "failed" | "held" | "blocked");
        if as_wanted(want, &st, timer) || (bad && action != "stop") || Instant::now() >= deadline {
            break (st, why);
        }
        sleep(POLL);
    };
    let ok = as_wanted(want, &got, timer);
    e.checks = vec![VerifyLine {
        module: "svc".into(),
        check: format!("row.{row}"),
        want: want.into(),
        got: got.clone(),
        ok,
        detail: why,
        ..Default::default()
    }];
    e.changed = changed;
    let mut data = vec![
        ("row", s(row)),
        ("action", s(action)),
        ("before", s(&was)),
        ("after", s(&got)),
        ("rolled_back", b(false)),
    ];
    if let Some(v) = soak {
        data.push(("soak", v));
    }
    e.data = Some(obj(data));
    if !ok && e.error.is_none() {
        e.error = Some(format!("{row} reads {got}, not {want}"));
    }
    e.ok = ok && e.error.is_none();
    if !e.ok {
        e.next = vec![format!("boldos logs {row}")];
        return (ExitCode::VerifyFailed, e);
    }
    (ExitCode::Ok, e)
}
