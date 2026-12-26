//! `<state>/status.json`, the box's last change and install state (`docs/roadmap.md`, milestone 1b): the writers
//! `txn` (apply, repair, setup, recover) and `expose` (a guard that could not take its serve entry down) share,
//! and the saved preset. A writer takes module names, not manifests, so `expose` needs nothing of `txn`.

use crate::store::{self, ni};
use crate::Ctx;
use bold_proto::json::{arr, obj, s, Value};
use bold_proto::schema::InstallState;
use bold_proto::time::{fmt_ts, now_ms};

/// The preset saved by the last apply (`<state>/preset`), else `server`.
pub fn read_preset(ctx: &Ctx) -> String {
    preset_in(&ctx.cfg.state)
}

/// `read_preset` for a state directory. The install seeds `<state>/preset` before the pkg runs (`personal` on the
/// owner's own Mac: `scripts/release/install-from-feed.sh --preset`), so the preset is known before the first setup.
/// A value that is not a preset reads as `server`.
pub fn preset_in(state: &std::path::Path) -> String {
    std::fs::read_to_string(state.join("preset"))
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|p| bold_proto::verb::PRESETS.contains(&p.as_str()))
        .unwrap_or_else(|| "server".to_string())
}

/// The fields of `status.json` that a last-change write owns. A write replaces all of them (a key it does not set
/// is gone, so a `degraded` record's `next` does not outlive it) and keeps every other field: the install `state`,
/// `state_at` and `installed_at`.
const LAST_CHANGE_FIELDS: &[&str] = &[
    "v",
    "at",
    "preset",
    "last_txn",
    "last_result",
    "modules",
    "differences",
    "app",
    "next",
];

/// When the install `state` last got its current value. Every writer that changes `state` sets it; a write that
/// leaves `state` as it was keeps it. A file from before 2026-12-17 has none until its `state` next changes.
pub const STATE_AT: &str = "state_at";

/// `status.json`, which `boldos status` shows as `last_change`.
pub fn read(state: &std::path::Path) -> Option<Value> {
    store::read_json(&state.join("status.json"))
}

/// Set `state_at` to `now` when `v`'s `state` differs from the one in `old` (or `old` has none).
pub fn stamp_state(old: Option<&Value>, v: &mut Value, now: &str) {
    let new = v.str_of("state");
    if new.is_some() && new != old.and_then(|o| o.str_of("state")) {
        v.set(STATE_AT, s(now));
    }
}

/// Write `status.json` (0644): the last-change fields of `v`, and the fields already there that a last change
/// does not own (the install `state`, `state_at`, `installed_at`). A last change does not
/// set `state` (its time is `at`); if `v` ever does, `v` wins and `state_at` moves.
pub fn write(ctx: &Ctx, mut v: Value) {
    let path = ctx.cfg.state.join("status.json");
    let old = store::read_json(&path);
    if let Some(Value::Obj(kv)) = &old {
        for (k, val) in kv {
            if !LAST_CHANGE_FIELDS.contains(&k.as_str()) && v.get(k).is_none() {
                v.set(k, val.clone());
            }
        }
    }
    stamp_state(old.as_ref(), &mut v, &fmt_ts(now_ms()));
    if let Err(e) = store::write_json(&path, &v, 0o644) {
        bold_proto::logeln!("bold-helperd: status.json not written: {e}");
    }
}

/// Set the install `state` in `status.json` to `ready` and keep the rest (a setup that committed). `state_at` moves when
/// the state changes. Nothing here writes `needs_decisions`: only the pkg does, on a new install.
pub fn set_ready(ctx: &Ctx) {
    let path = ctx.cfg.state.join("status.json");
    let old = store::read_json(&path);
    let mut v = old.clone().unwrap_or_else(|| obj(vec![("v", ni(1))]));
    v.set("state", s(InstallState::Ready.as_str()));
    stamp_state(old.as_ref(), &mut v, &fmt_ts(now_ms()));
    if let Err(e) = store::write_json(&path, &v, 0o644) {
        bold_proto::logeln!("bold-helperd: status.json not written: {e}");
    }
}

/// `result`: `committed`, `awaiting_confirm` (an armed dead-man) or `restored` (the dead-man fired and the
/// box reads as at the snapshot).
pub fn write_result(ctx: &Ctx, preset: &str, txn: &str, modules: &[&str], result: &str) {
    let v = obj(vec![
        ("v", ni(1)),
        ("at", s(&fmt_ts(now_ms()))),
        ("preset", s(preset)),
        ("last_txn", s(txn)),
        ("last_result", s(result)),
        ("modules", arr(modules.iter().map(|m| s(m)).collect())),
    ]);
    write(ctx, v);
}

/// An expose guard that fired but could not take its serve entry down: the receipt stays, the lock is free,
/// and `status` must not read as healthy. `status.json` says `degraded`, names the app and the next step,
/// until `expose.off` for that app (or a later commit) writes it again.
pub fn write_expose_degraded(ctx: &Ctx, txn: &str, app: &str) {
    let v = obj(vec![
        ("v", ni(1)),
        ("at", s(&fmt_ts(now_ms()))),
        ("preset", s(&read_preset(ctx))),
        ("last_txn", s(txn)),
        ("last_result", s("degraded")),
        ("modules", arr(vec![])),
        ("differences", arr(vec![s(&format!("serve_{app}"))])),
        ("app", s(app)),
        (
            "next",
            s(&format!(
                "boldos expose off {app}, then boldos verify expose"
            )),
        ),
    ]);
    write(ctx, v);
}

/// `expose.off` for the app that `write_expose_degraded` named finished the revert: the box reads `restored`.
pub fn clear_expose_degraded(ctx: &Ctx, app: &str) {
    let Some(last) = store::read_json(&ctx.cfg.state.join("status.json")) else {
        return;
    };
    if last.str_of("last_result").as_deref() == Some("degraded")
        && last.str_of("app").as_deref() == Some(app)
    {
        let txn = last.str_of("last_txn").unwrap_or_default();
        write_result(ctx, &read_preset(ctx), &txn, &[], "restored");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json;

    #[test]
    fn state_at_moves_only_when_the_state_changes() {
        let old = json::parse(r#"{"state":"needs_decisions","state_at":"T0"}"#).unwrap();
        let mut same = old.clone();
        stamp_state(Some(&old), &mut same, "T1");
        assert_eq!(same.str_of(STATE_AT).as_deref(), Some("T0"));
        let mut moved = old.clone();
        moved.set("state", s("ready"));
        stamp_state(Some(&old), &mut moved, "T1");
        assert_eq!(moved.str_of(STATE_AT).as_deref(), Some("T1"));
        // No file before: the first state is a change.
        let mut first = json::parse(r#"{"state":"ready"}"#).unwrap();
        stamp_state(None, &mut first, "T2");
        assert_eq!(first.str_of(STATE_AT).as_deref(), Some("T2"));
        // A write with no state sets no time.
        let mut none = json::parse(r#"{"at":"T3"}"#).unwrap();
        stamp_state(Some(&old), &mut none, "T3");
        assert_eq!(none.str_of(STATE_AT), None);
    }
}
