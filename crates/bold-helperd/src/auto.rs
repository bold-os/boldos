//! Automatic updates: three owner preferences, all off by default (the owner's decision, 2026-12-19;
//! `docs/parts/update.md`, "Automatic updates"). Before then `update.apply` and `app.upgrade` ran only on a person's
//! command, so a Mac that nobody reaches over ssh never took a release.
//!
//! - `update.auto` = `apply`: after the periodic feed check finds a newer release (`available` or `staged`), helperd
//!   calls `update.apply` itself (`dispatch::handle_auto`): the same lock, job, audit line, feed and pkg checks,
//!   switch, soak, rollback and bad-versions list as `boldos update apply`. Nothing here repeats them.
//! - `update.check-minutes`: how often the check runs, read at each tick (`update_status::check_every`), so a change needs
//!   no restart.
//! - `apps.auto-upgrade` = `tier1`: after an update commits, and at each check, helperd calls `app.upgrade` for each
//!   installed app whose catalogue pin differs from what it runs, unless the upgrade asks for more than the install has
//!   (`appupgrade::rises`). `app.upgrade` keeps its own health check and rollback.
//!
//! An installed app can ask both to wait while a restart would cut its work (`asks_to_wait`).
//!
//! What needs a person stays a person's step: `handle_auto` never makes or spends an approval. Every decision is an
//! `update.step` event: `{step: "auto-apply" | "auto-upgrade", decision: "run" | "skip" | "done" | "failed", ...}`.

use crate::appcatalog;
use crate::appdirs;
use crate::appfiles;
use crate::appfiles::{held, held_entries, held_path};
use crate::applookup;
use crate::update_status::{self, check_every, Eval, UpdateState};
use crate::{appupgrade, prefs, safe_read, store, switch, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::time::now_ms;
use bold_proto::{ExitCode, Response, VerifyLine};
use std::path::PathBuf;

pub const UPDATE_AUTO: &str = "update.auto";
pub const APPS_AUTO: &str = "apps.auto-upgrade";

fn pref(cfg: &Config, id: &str) -> String {
    let p = prefs::spec(id).expect("a fixed preference");
    prefs::value(&prefs::read(&cfg.state), &p)
}

/// `update.auto` is `apply`.
pub fn apply_on(cfg: &Config) -> bool {
    pref(cfg, UPDATE_AUTO) == "apply"
}

/// `apps.auto-upgrade` is `tier1`.
pub fn upgrade_on(cfg: &Config) -> bool {
    pref(cfg, APPS_AUTO) == "tier1"
}

/// The longest lease that counts: an `until` further ahead is no lease.
const LEASE_MAX_S: i64 = 15 * 60;
/// The longest wait for leases that follow each other: a fault in an app must not keep the update that repairs it away.
const WAIT_MAX_MS: i64 = 6 * 3600 * 1000;

/// The live lease of app `id`: `update-hold.json` in its data dir, `{"until": <epoch seconds>, "reason": "<word>"}`,
/// which the app writes again while the work goes on. Its reason.
fn lease(cfg: &Config, id: &str) -> Option<String> {
    let path = appdirs::data_dir(cfg, id).join("update-hold.json");
    let owner = safe_read::svc_owner(cfg)?;
    let (text, _) = safe_read::read_to_string(&path, owner, 4096).ok()?;
    let v = json::parse(&text).ok()?;
    let left = v.get("until").and_then(Value::as_i64)? - now_ms() / 1000;
    let word = |r: &String| {
        (1..=32).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    };
    let reason = v.str_of("reason").filter(word);
    (left > 0 && left <= LEASE_MAX_S).then(|| reason.unwrap_or_else(|| "busy".into()))
}

fn waiting_since_path(cfg: &Config) -> PathBuf {
    cfg.state.join("apps/update-hold-since")
}

/// At each check: since when a check in a row found a lease. A check that finds none ends the wait.
fn note_leases(cfg: &Config) {
    let path = waiting_since_path(cfg);
    let any = appfiles::installed_ids(cfg)
        .iter()
        .any(|id| lease(cfg, id).is_some());
    if !any {
        let _ = std::fs::remove_file(path);
    } else if !path.exists() {
        let kept = std::fs::create_dir_all(cfg.state.join("apps"))
            .and_then(|()| store::write_text(&path, &now_ms().to_string(), 0o644));
        if let Err(e) = kept {
            bold_proto::logeln!("bold-helperd: {}: {e}", path.display());
        }
    }
}

/// Why an automatic update or upgrade that restarts app `id` waits now. None: it does not ask, or it asked too long. A
/// start that cannot be read (`note_leases` could not write it) or lies in the future (the clock moved back) shows no
/// end of the wait, so it counts as too long.
fn asks_to_wait(cfg: &Config, id: &str) -> Option<String> {
    let reason = lease(cfg, id)?;
    let since = std::fs::read_to_string(waiting_since_path(cfg))
        .ok()
        .and_then(|t| t.trim().parse::<i64>().ok());
    since
        .is_some_and(|t| (0..WAIT_MAX_MS).contains(&(now_ms() - t)))
        .then(|| format!("{id} is busy ({reason}): the next check tries again"))
}

/// What the automatic apply does after a check.
#[derive(Debug, PartialEq, Eq)]
pub enum Apply {
    /// The mode is off, or nothing newer is offered: no event.
    Nothing,
    /// Not now (`reason`, `why`); the next check decides again.
    Skip(&'static str, String),
    /// Run `update.apply` for this version.
    Run(String),
}

/// The last switch, from the status file: `(mode, from, to, result)`.
fn last_switch(cfg: &Config) -> Option<(String, String, String, String)> {
    let l = update_status::summary(cfg).field("last").cloned()?;
    let f = |k: &str| l.str_of(k).unwrap_or_default();
    Some((f("mode"), f("from"), f("to"), f("result")))
}

/// The Mac started just now, and the automatic apply waits. The periodic check waits with it (`update::check_now`).
pub fn waits_after_start(cfg: &Config) -> bool {
    apply_on(cfg) && crate::restart::just_started(cfg)
}

/// Decide the automatic apply after the check `ev`.
pub fn apply_decision(cfg: &Config, ev: &Eval) -> Apply {
    if !apply_on(cfg) || ev.state == UpdateState::Current {
        return Apply::Nothing;
    }
    if let Some(o) = switch::open_switch(cfg) {
        return Apply::Skip(
            "switch_open",
            format!("switch {} to {} is still open", o.txn, o.to),
        );
    }
    let release = match (ev.state, &ev.release) {
        (UpdateState::Available | UpdateState::Staged, Some(r)) => r,
        (UpdateState::RolledBack | UpdateState::BadRelease, _) => {
            let v = ev.newer_bad.map(|v| v.to_string()).unwrap_or_default();
            return Apply::Skip("bad_release", format!("{v} is marked bad on this Mac"));
        }
        (st, _) => {
            return Apply::Skip(
                "not_available",
                format!("the check says {}", update_status::label(st, ev.reason)),
            )
        }
    };
    let v = release.version.to_string();
    if switch::bad_versions(cfg).contains(&release.version) {
        return Apply::Skip("bad_release", format!("{v} is marked bad on this Mac"));
    }
    // A person rolled back from this version, or its switch rolled back without marking it bad (a person's abort
    // during the soak, a machinery failure): applying it again is the person's call.
    if let Some((mode, from, to, result)) = last_switch(cfg) {
        // Health went back for a reason outside the release: again after a pause (`switch::retry_at`).
        let retry = switch::retry_at(cfg, &v).filter(|_| result == "rolled-back" && to == v);
        if let Some(at) = retry.filter(|at| *at > bold_proto::time::now_ms()) {
            return Apply::Skip(
                "retry_later",
                format!(
                    "{v} went back for a reason outside it: tried again after {}",
                    bold_proto::time::fmt_ts(at)
                ),
            );
        }
        if retry.is_none()
            && ((mode == "rollback" && from == v) || (result == "rolled-back" && to == v))
        {
            return Apply::Skip(
                "rolled_back",
                format!("the last switch rolled back from {v}: boldos update apply takes it"),
            );
        }
    }
    if cfg.profile != crate::Profile::Appliance {
        return Apply::Skip(
            "profile",
            "update.apply is for the appliance profile only".into(),
        );
    }
    // A switch can restart a supervisor, and its services would then wait longer than the health check does.
    if waits_after_start(cfg) {
        return Apply::Skip(
            "just_started",
            "the Mac started less than 11 minutes ago: boldos update apply takes it now".into(),
        );
    }
    // The switch restarts every app.
    let busy = |id: &String| asks_to_wait(cfg, id);
    if let Some(why) = appfiles::installed_ids(cfg).iter().find_map(busy) {
        return Apply::Skip("app_busy", why);
    }
    Apply::Run(v)
}

/// `v` was held under an older release (or one before 0.1.89): this release tries it once.
fn held_before(cfg: &Config, id: &str, v: &str) -> bool {
    held_entries(cfg, id)
        .iter()
        .any(|(x, rel)| x == v && rel != crate::VERSION)
}

/// The lines of the held file for every version but `v`.
fn held_but(cfg: &Config, id: &str, v: &str) -> Vec<String> {
    held_entries(cfg, id)
        .into_iter()
        .filter(|(x, _)| x != v)
        .map(|(x, rel)| format!("{x} {rel}").trim_end().to_string())
        .collect()
}

fn hold(cfg: &Config, id: &str, v: &str) -> std::io::Result<()> {
    let mut list = held_but(cfg, id, v);
    list.push(format!("{v} {}", crate::VERSION));
    write_held(cfg, id, &list)
}

/// `v` runs now: it is held no more. The other held versions stay.
fn unhold(cfg: &Config, id: &str, v: &str) -> std::io::Result<()> {
    if !held_entries(cfg, id).iter().any(|(x, _)| x == v) {
        return Ok(());
    }
    let list = held_but(cfg, id, v);
    if list.is_empty() {
        return std::fs::remove_file(held_path(cfg, id));
    }
    write_held(cfg, id, &list)
}

fn write_held(cfg: &Config, id: &str, list: &[String]) -> std::io::Result<()> {
    let path = held_path(cfg, id);
    std::fs::create_dir_all(path.parent().expect("under apps/"))?;
    let tmp = path.with_extension("bad-versions.tmp");
    let mut text = list.join("\n");
    text.push('\n');
    std::fs::write(&tmp, text)?;
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    std::fs::rename(&tmp, &path)
}

/// Does a failed `app.upgrade` answer hold its version? Only when the new pin's bytes arrived and a later step failed
/// (a check of the bytes, too little RAM, the switch, a red health check). A missing secret or an unmet need goes into
/// back-off first (`lacks`). A failure before the bytes arrived never holds: the call never reached its steps (no
/// `failed`: the catalogue, the receipt, the disk floor), the staging dir or the vault's credential was not usable
/// (`download`, `auth`), or curl failed (the network, a DNS name, the feed's answer). The next check tries again; it
/// costs a request, never a stop of the app.
pub fn holds(r: &Response) -> bool {
    let failed = r.envelope.data.as_ref().and_then(|d| d.str_of("failed"));
    failed.is_some_and(|f| !matches!(f.as_str(), "download" | "auth"))
}

/// Did `app.upgrade` stop, before it stopped the app, on a secret that the vault lacks or a need that this Mac does not
/// meet now (its free disk, a reading that failed)? That can pass without a new version. Too little RAM cannot: it is
/// the check `memory`, which holds the version. A `secrets` step that fails later, with the app stopped, has another exit
/// code.
fn lacks(r: &Response) -> bool {
    let failed = r.envelope.data.as_ref().and_then(|d| d.str_of("failed"));
    match failed.as_deref() {
        Some("needs") => r.exit == ExitCode::StateConflict,
        Some("secrets") => r.exit == ExitCode::NeedsHuman,
        _ => false,
    }
}

/// A call of `app.upgrade` that is not helperd's own: the held versions of `id` go, and the upgrade runs as before.
pub fn clear_held(cfg: &Config, id: &str) {
    let _ = std::fs::remove_file(held_path(cfg, id));
}

/// What the automatic upgrade does for one installed app.
#[derive(Debug, PartialEq, Eq)]
pub enum Upgrade {
    Skip(&'static str, String),
    /// Run `app.upgrade` from the installed version to the pin.
    Run {
        from: String,
        to: String,
    },
}

/// Each installed app whose catalogue pin differs from the version it runs, and what the automatic upgrade does for
/// it. An app at its pin, or with no pinned component, is not listed.
pub fn upgrade_plan(cfg: &Config) -> Vec<(String, Upgrade)> {
    plan_of(cfg).unwrap_or_default()
}

/// `upgrade_plan`, or the catalogue's problems when the release's catalogue does not load: then no app's pin is
/// known, and `upgrades` says so (an event), as `verify apps` does (its red `catalog` line).
pub fn plan_of(cfg: &Config) -> Result<Vec<(String, Upgrade)>, Vec<String>> {
    let cat = applookup::load(cfg)?;
    let open = switch::open_switch(cfg);
    // After a rollback the release's pins can be older than what runs: an "upgrade" would go back. A person decides.
    let rolled_back = last_switch(cfg).is_some_and(|(mode, ..)| mode == "rollback");
    let mut out = Vec::new();
    for id in appfiles::installed_ids(cfg) {
        let Some(c) = cat.app(&id).and_then(|a| cat.comp(a)) else {
            continue;
        };
        let from = appfiles::installed_version(cfg, &id).unwrap_or_default();
        if from == c.version {
            continue;
        }
        let to = c.version.clone();
        let d = if let Some(o) = &open {
            Upgrade::Skip(
                "switch_open",
                format!("switch {} to {} is still open", o.txn, o.to),
            )
        } else if rolled_back {
            Upgrade::Skip(
                "after_rollback",
                format!("the last switch was a rollback: sudo boldos app upgrade {id} moves {from} to {to}"),
            )
        } else if crate::channel::newer_installed(c, &from) {
            Upgrade::Skip(
                "newer_installed",
                format!("{id} runs {from}, above {to}: a channel component never moves down"),
            )
        } else if held(cfg, &id).contains(&to) {
            Upgrade::Skip(
                "held",
                format!(
                    "an automatic upgrade of {id} to {to} failed before: a person runs sudo boldos app upgrade {id}"
                ),
            )
        } else if crate::channel::backoff(cfg, &id).contains(&to) {
            Upgrade::Skip(
                "backoff",
                format!(
                    "the last automatic upgrade of {id} to {to} got no whole download, or this Mac lacked a secret or \
                     a need of it: it waits, then tries again"
                ),
            )
        } else if appupgrade::rises(cfg, &id) {
            Upgrade::Skip(
                "asks_more",
                format!(
                    "{id} {to} asks for more than {from} has: a person runs sudo boldos app upgrade {id}"
                ),
            )
        } else if let Some(why) = asks_to_wait(cfg, &id) {
            Upgrade::Skip("app_busy", why)
        } else {
            Upgrade::Run { from, to }
        };
        out.push((id, d));
    }
    Ok(out)
}

/// The channel offer of `id` that lies over a release pin which is itself above what runs: while the offer asks for more
/// and waits for a person, that pin would never be taken. Held, the next check takes the pin.
fn hides_pin(cfg: &Config, id: &str) -> Option<String> {
    let cat = applookup::load(cfg).ok()?;
    let offer = cat.comp(cat.app(id)?)?.version.clone();
    crate::channel::hides_pin(cfg, id, &offer).then_some(offer)
}

/// The verb runner: `dispatch::handle_auto` on a Mac; a test passes its own.
pub type Call<'a> = &'a dyn Fn(&str, Value) -> Response;

fn event(ctx: &Ctx, step: &str, decision: &str, sev: Sev, msg: &str, mut data: Vec<(&str, Value)>) {
    data.insert(0, ("step", s(step)));
    data.insert(1, ("decision", s(decision)));
    ctx.event("update.step", sev, msg, None, obj(data), None);
}

fn result_of(r: &Response) -> (&'static str, Sev, Vec<(&'static str, Value)>) {
    let ok = r.exit == ExitCode::Ok;
    let mut d = vec![("exit", json::n(r.exit.code()))];
    if let Some(e) = &r.envelope.error {
        d.push(("why", s(e)));
    }
    if ok {
        ("done", Sev::Info, d)
    } else {
        ("failed", Sev::Warn, d)
    }
}

/// After a feed check: the automatic apply, then (when no switch began) the automatic upgrades.
pub fn after_check(ctx: &Ctx, ev: &Eval, call: Call) {
    note_leases(&ctx.cfg);
    match apply_decision(&ctx.cfg, ev) {
        Apply::Nothing => {}
        Apply::Skip(reason, why) => event(
            ctx,
            "auto-apply",
            "skip",
            Sev::Info,
            &format!("auto apply skipped: {why}"),
            vec![("reason", s(reason)), ("why", s(&why))],
        ),
        Apply::Run(v) => {
            event(
                ctx,
                "auto-apply",
                "run",
                Sev::Info,
                &format!("auto apply: update.apply to {v}"),
                vec![("version", s(&v))],
            );
            let r = call("update.apply", obj(vec![]));
            let (decision, sev, mut d) = result_of(&r);
            d.insert(0, ("version", s(&v)));
            event(
                ctx,
                "auto-apply",
                decision,
                sev,
                &format!("auto apply to {v}: {decision}"),
                d,
            );
        }
    }
    if switch::open_switch(&ctx.cfg).is_none() {
        upgrades(ctx, call);
    }
}

/// After a switch ended: when it committed an update (not a rollback, not during the soak), each channel is checked
/// again under the new BoldOS (a release that waited for it, `min_boldos`, is offered now), then the automatic
/// upgrades.
pub fn after_switch(ctx: &Ctx, call: Call) {
    let committed = last_switch(&ctx.cfg)
        .is_some_and(|(mode, _, _, result)| mode == "update" && result == "committed");
    if committed && switch::open_switch(&ctx.cfg).is_none() {
        crate::channel::check_all(ctx);
        upgrades(ctx, call);
    }
}

/// The automatic upgrades, when `apps.auto-upgrade` is `tier1`: one event per app, then the call's result.
pub fn upgrades(ctx: &Ctx, call: Call) {
    if !upgrade_on(&ctx.cfg) {
        return;
    }
    note_leases(&ctx.cfg);
    let plan = match plan_of(&ctx.cfg) {
        Ok(p) => p,
        Err(problems) => {
            let why = format!(
                "the release catalogue does not load ({}): no pin is known",
                problems.join("; ").chars().take(200).collect::<String>()
            );
            event(
                ctx,
                "auto-upgrade",
                "skip",
                Sev::Warn,
                &format!("auto upgrade skipped: {why}"),
                vec![("reason", s("catalogue")), ("why", s(&why))],
            );
            return;
        }
    };
    for (id, d) in plan {
        match d {
            Upgrade::Skip(reason, why) => {
                let mut data = vec![("app", s(&id)), ("reason", s(reason)), ("why", s(&why))];
                if let Some(v) = hides_pin(&ctx.cfg, &id).filter(|_| reason == "asks_more") {
                    let kept = hold(&ctx.cfg, &id, &v);
                    data.push(("held", json::b(kept.is_ok())));
                }
                event(
                    ctx,
                    "auto-upgrade",
                    "skip",
                    Sev::Info,
                    &format!("auto upgrade of {id} skipped: {why}"),
                    data,
                );
            }
            Upgrade::Run { from, to } => {
                // Held under an older release: this release tries it once (`held`).
                let again = held_before(&ctx.cfg, &id, &to);
                let fields = || {
                    let mut f = vec![("app", s(&id)), ("from", s(&from)), ("to", s(&to))];
                    if again {
                        f.push(("retry_after_release", json::b(true)));
                    }
                    f
                };
                event(
                    ctx,
                    "auto-upgrade",
                    "run",
                    Sev::Info,
                    &format!("auto upgrade: app.upgrade {id} {from} -> {to}"),
                    fields(),
                );
                let r = call("app.upgrade", obj(vec![("app", s(&id))]));
                if r.exit == ExitCode::Ok {
                    if let Err(e) = unhold(&ctx.cfg, &id, &to) {
                        bold_proto::logeln!("bold-helperd: {id}.bad-versions not written: {e}");
                    }
                }
                let (mut decision, sev, d) = result_of(&r);
                let mut all = fields();
                all.extend(d);
                let more = r
                    .envelope
                    .data
                    .as_ref()
                    .is_some_and(|d| d.get("asks_more").is_some());
                if r.exit == ExitCode::NeedsHuman {
                    decision = "skip";
                    all.push(("reason", s(if more { "asks_more" } else { "needs_person" })));
                }
                // The new manifest asks for more than the install has (found once it is staged, before anything is
                // stopped): no approval was made; the staged record makes the next plan skip it (`rises`).
                if r.exit != ExitCode::Ok && !more {
                    // It ran and did not commit. A channel offer whose bytes did not arrive whole (nothing was
                    // stopped) goes into back-off (`channel::back_off`). So does a version that lacks a secret or a
                    // need (`lacks`). While an offer waits, the next check takes a release's lower pin. Otherwise a
                    // failure before the new pin's bytes arrived (`holds`) stopped nothing, and the next check tries
                    // again. Otherwise (a red health check rolled it back, a failed step, a failed check of the bytes,
                    // too little RAM) hold this version under this release, so the next check does not download it and
                    // stop the app again. A lock conflict ran nothing and is tried at the next check.
                    let failed = r.envelope.data.as_ref().and_then(|d| d.str_of("failed"));
                    let channel = appcatalog::load_release(&ctx.cfg).ok().is_some_and(|cat| {
                        cat.app(&id)
                            .and_then(|a| cat.comp(a))
                            .is_some_and(|c| c.channel.is_some())
                    });
                    let partial = channel
                        && failed
                            .as_deref()
                            .is_some_and(|f| crate::channel::BACKOFF_CHECKS.contains(&f));
                    if partial || lacks(&r) {
                        let kept = crate::channel::back_off(&ctx.cfg, &id, &to);
                        all.push(("backoff", json::b(kept.is_ok())));
                        if let Err(e) = kept {
                            bold_proto::logeln!("bold-helperd: {id}.backoff.json not written: {e}");
                        }
                    } else if !holds(&r) {
                        all.push(("held", json::b(false)));
                    } else {
                        let kept = hold(&ctx.cfg, &id, &to);
                        all.push(("held", json::b(kept.is_ok())));
                        if let Err(e) = kept {
                            bold_proto::logeln!("bold-helperd: {id}.bad-versions not written: {e}");
                        }
                    }
                }
                event(
                    ctx,
                    "auto-upgrade",
                    decision,
                    sev,
                    &format!("auto upgrade of {id}: {decision}"),
                    all,
                );
            }
        }
    }
}

/// `verify`: the two modes as info lines, always (a choice is never a failure).
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    let every = check_every(cfg).map_or("There is no periodic check".to_string(), |d| {
        format!("The feed is checked every {} minutes", d.as_secs() / 60)
    });
    vec![
        VerifyLine {
            module: "update".into(),
            check: "auto".into(),
            want: "info".into(),
            got: pref(cfg, UPDATE_AUTO),
            ok: true,
            detail: format!(
                "apply: helperd applies a newer release after its check; off: boldos update apply. {every} \
                 (boldos prefs set {UPDATE_AUTO} apply|off)"
            ),
            ..Default::default()
        },
        VerifyLine {
            module: "apps".into(),
            check: "auto_upgrade".into(),
            want: "info".into(),
            got: pref(cfg, APPS_AUTO),
            ok: true,
            detail: format!(
                "tier1: helperd upgrades an app whose pin moved when it asks for nothing new; off: boldos app \
                 upgrade <id>. Not set, it follows update.auto (apply: tier1) (boldos prefs set {APPS_AUTO} \
                 tier1|off)"
            ),
            ..Default::default()
        },
    ]
}

/// `verify` (and `verify apps`): an info line `<id>.auto_held` for each app with a held version (`held`), and, while
/// `apps.auto-upgrade` is `tier1`, an info line `<id>.auto_upgrade` for each app that does not run its pin: what the
/// next check does and why, so a Mac that stays behind says so without reading the events.
pub fn held_lines(cfg: &Config) -> Vec<VerifyLine> {
    let mut out: Vec<VerifyLine> = appfiles::installed_ids(cfg)
        .into_iter()
        .filter_map(|id| {
            let h = held_entries(cfg, &id);
            (!h.is_empty()).then(|| VerifyLine {
                module: "apps".into(),
                check: format!("{id}.auto_held"),
                want: "info".into(),
                got: h
                    .iter()
                    .map(|(v, rel)| match rel.as_str() {
                        "" => v.clone(),
                        r => format!("{v} (under {r})"),
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                ok: true,
                detail: format!(
                    "an automatic upgrade to this version failed; apps.auto-upgrade skips it until a new pin or a new \
                     BoldOS release (tried once more), or sudo boldos app upgrade {id}"
                ),
                ..Default::default()
            })
        })
        .collect();
    if upgrade_on(cfg) {
        for (id, d) in upgrade_plan(cfg) {
            let (got, detail) = match d {
                Upgrade::Run { from, to } => (
                    "run".to_string(),
                    format!("runs {from}, the pin is {to}: the next check upgrades it"),
                ),
                Upgrade::Skip(reason, why) => (format!("skip:{reason}"), why),
            };
            out.push(VerifyLine {
                module: "apps".into(),
                check: format!("{id}.auto_upgrade"),
                want: "info".into(),
                got,
                ok: true,
                detail,
                ..Default::default()
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Class, Peer};
    use crate::update_status::CHECK_MINUTES;
    use bold_proto::envelope::Caller;
    use bold_proto::Request;
    use std::time::Duration;

    /// `update.check-minutes` replaces the built-in interval at once (no restart) and only when the owner set it; a
    /// value under 1 is refused. Turning a mode on is asked (Tier 2), turning it off and the interval are not.
    #[test]
    fn the_interval_is_read_each_tick_and_turning_a_mode_on_is_asked() {
        let root = std::env::temp_dir().join(format!("bauto{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["approvals", "jobs"] {
            std::fs::create_dir_all(root.join("state").join(d)).unwrap();
        }
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        // Negative control: no timer, no interval, whatever the preference says.
        assert_eq!(check_every(&cfg), None);
        cfg.update_every = Some(Duration::from_secs(24 * 3600));
        let ctx = Ctx::open(cfg).unwrap();
        let call = |pref: &str, value: &str| {
            let req = Request {
                id: "r".into(),
                verb: "prefs.set".into(),
                args: obj(vec![("pref", s(pref)), ("value", s(value))]),
                plan: None,
                caller: Caller::Mcp,
                tty: false,
                passphrase: None,
                delegate: None,
            };
            let peer = Peer {
                uid: 501,
                class: Class::Owner,
                accepted: std::time::Instant::now(),
            };
            crate::dispatch::handle(&ctx, peer, &req).exit
        };
        let every = || check_every(&ctx.cfg).unwrap().as_secs();
        assert_eq!(every(), 24 * 3600, "the default keeps the daily check");
        assert_eq!(call(CHECK_MINUTES, "15"), ExitCode::Ok);
        assert_eq!(every(), 15 * 60, "read from the file, no restart");
        assert_eq!(call(CHECK_MINUTES, "0"), ExitCode::Usage);
        assert_eq!(every(), 15 * 60);
        assert_eq!(call(CHECK_MINUTES, "1"), ExitCode::Ok);
        assert_eq!(every(), 60);
        assert_eq!(call(CHECK_MINUTES, "1440"), ExitCode::Ok);
        assert_eq!(every(), 24 * 3600);
        // The modes: off by default; on is asked and nothing is written; off again is free.
        assert!(!apply_on(&ctx.cfg) && !upgrade_on(&ctx.cfg));
        assert_eq!(call(UPDATE_AUTO, "apply"), ExitCode::NeedsHuman);
        assert_eq!(call(APPS_AUTO, "tier1"), ExitCode::NeedsHuman);
        assert!(!apply_on(&ctx.cfg) && !upgrade_on(&ctx.cfg));
        assert_eq!(call(UPDATE_AUTO, "off"), ExitCode::Ok);
        let lines = verify_lines(&ctx.cfg);
        let got: Vec<(&str, &str, bool)> = lines
            .iter()
            .map(|l| (l.check.as_str(), l.got.as_str(), l.ok))
            .collect();
        assert_eq!(got, [("auto", "off", true), ("auto_upgrade", "off", true)]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
