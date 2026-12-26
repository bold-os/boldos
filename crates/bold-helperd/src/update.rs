//! The update verbs (`docs/history/architecture-v0.1.md` section 5, wire in `docs/contract.md` "Update"):
//! - `update` (Tier 0): read the public feed and its signature (curl as `_boldsvc`), check the signature with
//!   `codesign --verify --detached` against a Developer ID requirement with the pinned Team ID (`feed::requirement`)
//!   before the feed is parsed, check its signed times (`feed::check_times`), and write the update status;
//! - `update.apply` (Tier 1): take a release staged by a double-clicked pkg, or download the feed's offer as
//!   `_boldsvc`, check its size and SHA-256 while root copies it, check `pkgutil --check-signature` against the
//!   pinned Team ID before anything else reads the file, read the version inside the pkg (`pkgutil --expand`) and
//!   refuse one that is not the feed's or not above the installed, run `/usr/sbin/installer`, then the switch engine;
//! - `update.rollback` (Tier 1): stop a soaking switch, or switch to `previous`.
//!
//! helperd owns the daily timer (a thread, not a `StartInterval` job), and resumes an open switch at start (`start`).
//! The status that all of it writes is in `update_status.rs`.
//!
//! `updates: host` (`anchor/updates`, `docs/parts/profiles.md`): the host, not the BoldOS feed, brings new releases. The
//! state is then `host_managed`: `update` reads no feed, `update.apply` takes only a release the host staged
//! (`installer -pkg` of a pkg signed by the pinned Team ID writes `staged.json`), and the daily check does not run.
//! The switch, health, soak and rollback are unchanged for that release.

use crate::component::{self, attr, pkg_team, tags, Failed};
use crate::feed::{self, Offer, Release, Version};
use crate::feedfetch::{
    check_name, curl_svc, feed_url, last_accepted, note_accepted, read_staged, verify_signed,
    Staging, FEED_TIMEOUT,
};
use crate::host::RealHost;
use crate::switch::{self, End, Host, Mode, Open, Phase, Refusal};
use crate::update_status::{
    back_failure, blocked, check_due, check_every, end_cut_download, host_managed, host_why, label,
    last_ended, read_status, record, record_eval, record_timer, staged_version, summary, timer_due,
    Eval, UpdateState,
};
use crate::{exec, store, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::time::now_ms;
use bold_proto::{Envelope, ExitCode, Response};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(900);

/// `update.apply` writes this while it runs the Installer, so the pkg's `postinstall` leaves the switch to it.
pub fn installing_path(cfg: &Config) -> PathBuf {
    switch::dir(cfg).join("installing")
}

// ── the feed ────────────────────────────────────────────────────────────────────────────────────

fn fetch(cfg: &Config, url: &str) -> Result<String, String> {
    let max = feed::MAX_FEED.to_string();
    let o = curl_svc(
        cfg,
        &["--max-filesize", &max, "--max-time", "60", url],
        FEED_TIMEOUT,
    );
    if !o.success() {
        return Err(format!("curl {}: {}", o.why(), o.stderr_tail()));
    }
    Ok(o.stdout)
}

/// The times of the last feed accepted (`<state>/update/feed-accepted.json`). A later feed must not be older.
pub fn feed_accepted_path(cfg: &Config) -> PathBuf {
    switch::dir(cfg).join("feed-accepted.json")
}

/// The feed's signature (`docs/parts/update.md`, "The feed is signed"). curl fetches `<feed_url>.sig` as `_boldsvc`
/// into the staging dir; root reads it from there without following a link and checks it (`verify_signed`).
fn check_feed_signature(cfg: &Config, url: &str, feed: &str, team: &str) -> Result<(), String> {
    let st = Staging::open(cfg).map_err(|e| format!("staging: {e}"))?;
    let id = check_name();
    let name = format!("feed-{id}.sig.download");
    let _ = st.remove(&name);
    let sig_url = format!("{url}{}", feed::SIG_SUFFIX);
    let max = feed::MAX_SIG.to_string();
    let o = curl_svc(
        cfg,
        &[
            "--max-filesize",
            &max,
            "--max-time",
            "60",
            "--output",
            &cfg.staging.join(&name).to_string_lossy(),
            &sig_url,
        ],
        FEED_TIMEOUT,
    );
    let sig = match o.success() {
        true => read_staged(&st, &name, feed::MAX_SIG),
        false => Err(format!("curl {}: {}", o.why(), o.stderr_tail())),
    };
    let _ = st.remove(&name);
    let sig = sig.map_err(|e| format!("no feed signature at {sig_url}: {e}"))?;
    let dir = switch::dir(cfg).join(format!("feed-check-{id}"));
    verify_signed(cfg, &dir, feed.as_bytes(), &sig, team)
}

fn eval_blocked(reason: &'static str, why: impl Into<String>) -> Eval {
    Eval {
        state: UpdateState::Blocked,
        reason: Some(reason),
        why: why.into(),
        release: None,
        newer_bad: None,
    }
}

/// Read the feed and decide the state. Never `current` unless the feed was read and offers nothing above
/// the installed version.
pub fn evaluate(cfg: &Config) -> Eval {
    let Some(installed) = switch::installed(cfg) else {
        return eval_blocked("no_release", "no current release");
    };
    if host_managed(cfg) {
        return Eval {
            state: UpdateState::HostManaged,
            reason: None,
            why: host_why(cfg).into(),
            release: None,
            newer_bad: None,
        };
    }
    let Some(team) = switch::team_pin(cfg) else {
        return eval_blocked("no_anchor", "no pinned Team ID in anchor/team_id");
    };
    let Some(url) = feed_url(cfg) else {
        return eval_blocked("no_feed", "no feed URL in anchor/feed_url");
    };
    let text = match fetch(cfg, &url) {
        Ok(t) => t,
        Err(e) => return eval_blocked("feed_unreachable", e),
    };
    // The signature first: the parser reads only signed bytes.
    if let Err(e) = check_feed_signature(cfg, &url, &text, &team) {
        return eval_blocked("feed_signature", e);
    }
    let f = match feed::parse(&text) {
        Ok(f) => f,
        Err(e) => return eval_blocked("feed_invalid", e),
    };
    if let Err(r) = feed::check_times(
        f.times,
        now_ms() / 1000,
        last_accepted(&feed_accepted_path(cfg)),
    ) {
        return eval_blocked(r.check, r.why);
    }
    note_accepted(&feed_accepted_path(cfg), f.times);
    let last = read_status(cfg).field("last").cloned();
    let none = |state| Eval {
        state,
        reason: None,
        why: String::new(),
        release: None,
        newer_bad: None,
    };
    match feed::offer(&f, installed, &switch::bad_versions(cfg)) {
        Offer::None => none(UpdateState::Current),
        Offer::Take { release, newer_bad } => Eval {
            state: if switch::release_present(cfg, release.version) {
                UpdateState::Staged
            } else {
                UpdateState::Available
            },
            reason: None,
            why: String::new(),
            release: Some(release),
            newer_bad,
        },
        Offer::OnlyBad(v) => {
            let rolled = last.as_ref().is_some_and(|l| {
                l.str_of("result").as_deref() == Some("rolled-back")
                    && l.str_of("to").as_deref() == Some(v.to_string().as_str())
            });
            let mut e = none(if rolled {
                UpdateState::RolledBack
            } else {
                UpdateState::BadRelease
            });
            e.newer_bad = Some(v);
            e
        }
    }
}

// ── the verbs ───────────────────────────────────────────────────────────────────────────────────

fn answer(action: &str, ok: bool, data: Value) -> Envelope {
    let mut e = Envelope::new(action, ok);
    e.data = Some(data);
    e
}

/// `evaluate`, and its answer in the status file. False when a switch ended meanwhile and the answer was dropped.
fn check_feed(ctx: &Ctx) -> (Eval, bool) {
    let ended = last_ended(&ctx.cfg);
    let ev = evaluate(&ctx.cfg);
    let kept = record_eval(ctx, &ev, ended);
    (ev, kept)
}

/// `update` (Tier 0).
pub fn check(ctx: &Ctx) -> (ExitCode, Envelope) {
    let (ev, _) = check_feed(ctx);
    let mut e = answer("update", true, summary(&ctx.cfg));
    e.next = match ev.state {
        UpdateState::Available | UpdateState::Staged => vec!["boldos update apply".to_string()],
        _ => vec![],
    };
    (ExitCode::Ok, e)
}

fn refused(action: &str, r: &Refusal) -> (ExitCode, Envelope) {
    let mut e = Envelope::new(action, false);
    e.error = Some(r.why.clone());
    e.data = Some(obj(vec![("check", s(r.check))]));
    (r.exit, e)
}

fn trust_check(check: &str) -> bool {
    [
        "size",
        "sha256",
        "signature",
        "team_id",
        "codesign",
        "version",
        "bad_release",
        "no_anchor",
        "no_feed",
        "feed_signature",
        "feed_expired",
        "feed_time",
        "feed_rollback",
    ]
    .contains(&check)
}

fn exit_for(check: &str) -> ExitCode {
    if trust_check(check) {
        ExitCode::RefusedByPolicy
    } else {
        ExitCode::Internal
    }
}

/// A release a double-clicked pkg staged (`<state>/staged.json`, written by `postinstall`) that may be switched to.
fn staged(cfg: &Config, installed: Version) -> Option<Version> {
    let v = staged_version(cfg)?;
    (v > installed && !switch::bad_versions(cfg).contains(&v) && switch::release_present(cfg, v))
        .then_some(v)
}

/// `update.apply` (Tier 1), under the single-flight lock. Answers `outcome: switching` when the switch began; the
/// new helperd finishes it.
pub fn apply(ctx: &Ctx, host: &dyn Host, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let act = "update.apply";
    if let Some(o) = switch::open_switch(cfg) {
        let r = switch::refusal(
            ExitCode::StateConflict,
            "switching",
            format!("switch {} to {} is still running", o.txn, o.to),
        );
        return refused(act, &r);
    }
    if cfg.profile != crate::Profile::Appliance {
        // Before any download or Installer run: the switch would refuse it anyway (`switch::begin`).
        let r = switch::refusal(
            ExitCode::Internal,
            "profile",
            format!(
                "update.apply is built for the appliance profile only, not {} (docs/parts/profiles.md)",
                cfg.profile.name()
            ),
        );
        return refused(act, &r);
    }
    let Some(team) = switch::team_pin(cfg) else {
        blocked(ctx, "no_anchor", "no pinned Team ID");
        let r = switch::refusal(
            ExitCode::RefusedByPolicy,
            "no_anchor",
            "no pinned Team ID in anchor/team_id",
        );
        return refused(act, &r);
    };
    let Some(installed) = switch::installed(cfg) else {
        let r = switch::refusal(ExitCode::Internal, "no_release", "no current release");
        return refused(act, &r);
    };
    if let Some(v) = staged_version(cfg).filter(|v| switch::bad_versions(cfg).contains(v)) {
        let _ = std::fs::remove_file(cfg.state.join("staged.json"));
        let r = switch::refusal(
            ExitCode::RefusedByPolicy,
            "bad_release",
            format!("the staged {v} is marked bad on this Mac"),
        );
        return refused(act, &r);
    }
    let target = match staged(cfg, installed) {
        Some(v) => v,
        None if host_managed(cfg) => {
            // No release the host staged, and the feed is not ours to read: nothing to switch to.
            let r = switch::refusal(
                ExitCode::RefusedByPolicy,
                UpdateState::HostManaged.as_str(),
                host_why(cfg),
            );
            return refused(act, &r);
        }
        None => {
            let (ev, _) = check_feed(ctx);
            let release = match (ev.state, ev.release) {
                (UpdateState::Available | UpdateState::Staged, Some(r)) => r,
                (UpdateState::Current, _) => {
                    let mut e = answer(act, true, summary(cfg));
                    e.next = vec!["nothing newer is offered".to_string()];
                    return (ExitCode::Ok, e);
                }
                (st, _) => {
                    let check = match st {
                        UpdateState::RolledBack | UpdateState::BadRelease => "bad_release",
                        _ => ev.reason.unwrap_or("blocked"),
                    };
                    let why = if ev.why.is_empty() {
                        format!("the update is {}", label(st, ev.reason))
                    } else {
                        ev.why.clone()
                    };
                    return refused(act, &switch::refusal(exit_for(check), check, why));
                }
            };
            if !switch::release_present(cfg, release.version) {
                record(
                    ctx,
                    vec![
                        ("state", s(UpdateState::Downloading.as_str())),
                        ("reason", Value::Null),
                    ],
                );
                if let Err(f) = download_install(ctx, &release, &team, installed) {
                    blocked(ctx, f.check, &f.why);
                    let r = switch::refusal(exit_for(f.check), f.check, f.why);
                    return refused(act, &r);
                }
            }
            release.version
        }
    };
    match switch::begin(ctx, host, Mode::Update, target, txn) {
        Ok(data) => {
            let _ = std::fs::remove_file(cfg.state.join("staged.json"));
            let mut e = answer(act, true, data);
            e.changed = true;
            e.next = vec!["boldos update".to_string()];
            (ExitCode::Ok, e)
        }
        Err(r) => {
            if r.check != "switch" {
                blocked(ctx, r.check, &r.why);
            }
            refused(act, &r)
        }
    }
}

/// `update.rollback` (Tier 1): to `previous`, through the same engine. While a switch soaks, the
/// dispatcher calls `ask_abort` instead (the switch holds the lock).
pub fn rollback(ctx: &Ctx, host: &dyn Host, txn: &str) -> (ExitCode, Envelope) {
    let act = "update.rollback";
    let prev = switch::target_of(&ctx.cfg, "previous").and_then(|t| switch::version_of_target(&t));
    let Some(prev) = prev else {
        let r = switch::refusal(
            ExitCode::StateConflict,
            "previous",
            "there is no previous release",
        );
        return refused(act, &r);
    };
    match switch::begin(ctx, host, Mode::Rollback, prev, txn) {
        Ok(data) => {
            let mut e = answer(act, true, data);
            e.changed = true;
            e.next = vec!["boldos update".to_string()];
            (ExitCode::Ok, e)
        }
        Err(r) => refused(act, &r),
    }
}

/// `update.rollback` while a switch is open: a soaking one is stopped and rolled back (the version is not marked
/// bad); a rollback that did not finish is tried again (`retry_back`); any other phase answers exit 5. `accept_as_is`
/// is the person's `boldos update rollback --accept-as-is`.
pub fn ask_abort_with(
    ctx: &Ctx,
    host: &dyn Host,
    o: &Open,
    accept_as_is: bool,
) -> (ExitCode, Envelope) {
    let act = "update.rollback";
    if back_failure(&ctx.cfg, o).is_some() {
        return retry_back(ctx, host, o, accept_as_is);
    }
    // `--accept-as-is` closes a rollback that did not finish, and nothing else (2026-12-14 review r4, O-R2 / Astra
    // #6): on a soaking switch it stopped a healthy update.
    if accept_as_is {
        return nothing_to_accept(Some(o));
    }
    // Under the commit gate to the abort file's write: the switch's last abort check and its claim are one step under
    // it too, so the request is either seen there or refused here (review r4, Astra #23).
    let _gate = switch::commit_gate();
    // The journal again, under the gate (round-5 review, Astra #14, 2026-12-14): `o` was read before it, and the commit
    // may have finished meanwhile (end line written, claim gone). With the old reading the request was answered
    // `rolling_back` for a switch that had ended, and no worker was left to read the abort file.
    let fresh = switch::open_switch(&ctx.cfg).filter(|f| f.txn == o.txn);
    let Some(fresh) = fresh else {
        let r = switch::refusal(
            ExitCode::StateConflict,
            "ended",
            format!(
                "switch {} has ended meanwhile; nothing was changed. See boldos update",
                o.txn
            ),
        );
        return refused(act, &r);
    };
    let o = &fresh;
    // helperd holds the claim: it has decided to commit (only the commit's lines may be missing: a full disk, and it
    // tries again). The abort file would never be read (review r4, O-R3 / Astra #7 and #23). The dead-man's claim: it
    // is rolling back already.
    match switch::claimed_by(&ctx.cfg, &o.txn).as_deref() {
        // The commit retries ran out (round-5 review, Astra #8, 2026-12-14): the rollback is accepted, and helperd's
        // retry loop runs it at its next turn.
        Some("helperd") if o.back().is_none() && switch::request_stalled_abort(&o.txn) => {
            let mut e = answer(
                act,
                true,
                obj(vec![("outcome", s("rolling_back")), ("txn", s(&o.txn))]),
            );
            e.changed = true;
            e.next = vec!["boldos update".to_string()];
            return (ExitCode::Ok, e);
        }
        Some("helperd") if o.back().is_none() => {
            let r = switch::refusal(
                ExitCode::StateConflict,
                "committing",
                format!(
                    "switch {} is committing: helperd holds its dead-man claim and is writing the commit down; a \
                     rollback can no longer stop it. When it has committed, run boldos update rollback to go back to {}; \
                     if the commit is still not written down after {} tries, a rollback is accepted",
                    o.txn, o.from, switch::COMMIT_RETRIES
                ),
            );
            return refused(act, &r);
        }
        None | Some("helperd") => {}
        Some(_) => {
            let r = switch::refusal(
                ExitCode::StateConflict,
                "switching",
                format!(
                    "switch {} is being rolled back by its dead-man; see boldos update",
                    o.txn
                ),
            );
            return refused(act, &r);
        }
    }
    if !matches!(o.phase, Phase::Healthy | Phase::Soaking { .. }) {
        let r = switch::refusal(
            ExitCode::StateConflict,
            "switching",
            format!(
                "switch {} is not soaking (it is switching or rolling back); try again in a minute",
                o.txn
            ),
        );
        return refused(act, &r);
    }
    if let Err(e) = store::write_text(
        &switch::abort_path(&ctx.cfg),
        &format!("{}\n", o.txn),
        0o600,
    ) {
        let r = switch::refusal(ExitCode::Internal, "abort", e.to_string());
        return refused(act, &r);
    }
    let mut e = answer(
        act,
        true,
        obj(vec![("outcome", s("rolling_back")), ("txn", s(&o.txn))]),
    );
    e.changed = true;
    e.next = vec!["boldos update".to_string()];
    (ExitCode::Ok, e)
}

/// `update.rollback --accept-as-is` with no rollback that did not finish: exit 5, and nothing starts or stops (2026-12-14
/// review r4, O-R2 / Astra #6). With no open switch the flag was ignored and an ordinary rollback to `previous` began:
/// a person who followed the advice after helperd had finished the rollback itself reversed a healthy release.
pub fn nothing_to_accept(o: Option<&Open>) -> (ExitCode, Envelope) {
    let why = match o {
        None => "nothing to accept: no switch is open (no rollback is waiting to be accepted); nothing was changed"
            .to_string(),
        Some(o) => format!(
            "nothing to accept: switch {} has no rollback that did not finish; nothing was changed",
            o.txn
        ),
    };
    let mut e = Envelope::new("update.rollback", false);
    e.error = Some(why);
    e.suggestion = Some(
        "run boldos update; to go back to the previous release, run boldos update rollback without \
         --accept-as-is"
            .to_string(),
    );
    e.data = Some(obj(vec![("check", s("nothing_to_accept"))]));
    (ExitCode::StateConflict, e)
}

/// A person's way out of a rollback that did not finish (2026-12-14 review r3, O-R1: `update.rollback` answered "not
/// soaking, try again" for ever, and only a helperd restart retried). One retry now, under the lock (`switch::resume`).
/// Still not finished: with `accept_as_is` the switch is closed as `rollback-accepted` (`switch::accept_as_is`), and
/// `verify` stays red until the next good update; without it, exit 70 says what failed and how to accept.
fn retry_back(ctx: &Ctx, host: &dyn Host, o: &Open, accept_as_is: bool) -> (ExitCode, Envelope) {
    let act = "update.rollback";
    let cfg = &ctx.cfg;
    let _guard = match ctx.try_lock(&o.txn, act) {
        Ok(g) => g,
        Err(h) => {
            let r = switch::refusal(
                ExitCode::StateConflict,
                "switching",
                format!(
                    "the rollback of {} is being worked on ({}); try again in a minute",
                    o.txn, h.verb
                ),
            );
            return refused(act, &r);
        }
    };
    let fail = |why: String| {
        let mut e = Envelope::new(act, false);
        e.error = Some(why);
        e.suggestion = Some(
            "fix the cause (boldos update says more), then run boldos update rollback again".into(),
        );
        e.data = Some(obj(vec![
            ("txn", s(&o.txn)),
            ("outcome", s(UpdateState::RollbackFailed.as_str())),
        ]));
        (ExitCode::Internal, e)
    };
    // `resume` gives None for no open switch and for a journal it cannot reopen: neither is a rollback that finished
    // (2026-12-14 review r4, Astra #15: both answered `rolled_back`). Success needs the journal's own end line.
    let how = match switch::resume(ctx, host) {
        Some(h) => h,
        None if switch::open_switch(cfg).is_some() => {
            return fail(format!(
                "the rollback of {} was not tried again: its journal cannot be reopened ({}); nothing was done",
                o.txn,
                o.path.display()
            ))
        }
        None => match ended_as(&o.path).as_deref() {
            Some("rolled_back") => End::RolledBack,
            other => {
                return fail(format!(
                    "the switch {} is closed, but not as rolled back ({}); nothing was done",
                    o.txn,
                    other.unwrap_or("no end line")
                ))
            }
        },
    };
    let done = |outcome: &str| {
        let mut e = answer(
            act,
            true,
            obj(vec![("outcome", s(outcome)), ("txn", s(&o.txn))]),
        );
        e.changed = true;
        e.next = vec!["boldos update".to_string()];
        (ExitCode::Ok, e)
    };
    match how {
        End::RolledBack => return done("rolled_back"),
        // The new helperd put things back and restarts into the old one, which finishes it.
        End::Restarting => return done("rolling_back"),
        End::Committed | End::CommitPending | End::RollbackFailed | End::Refused => {}
    }
    let Some(now) = switch::open_switch(cfg) else {
        return match ended_as(&o.path).as_deref() {
            Some("rolled_back") => done("rolled_back"),
            other => fail(format!(
                "the switch {} ended {}, not rolled back",
                o.txn,
                other.unwrap_or(how.as_str())
            )),
        };
    };
    let why =
        back_failure(cfg, &now).unwrap_or_else(|| format!("the switch ended {}", how.as_str()));
    if !accept_as_is {
        let mut e = Envelope::new(act, false);
        e.error = Some(format!(
            "the rollback of {} did not finish after one more try: {why}",
            o.txn
        ));
        e.suggestion = Some(
            "fix the cause and run boldos update rollback again, or close the switch as it is (verify stays red \
             until the next good update): boldos update rollback --accept-as-is"
                .to_string(),
        );
        e.data = Some(obj(vec![
            ("txn", s(&o.txn)),
            ("outcome", s(UpdateState::RollbackFailed.as_str())),
        ]));
        return (ExitCode::Internal, e);
    }
    match switch::accept_as_is(ctx, &now, &why) {
        Ok(()) => {
            let (code, mut e) = done(UpdateState::RollbackAccepted.as_str());
            e.next = vec!["boldos verify".to_string()];
            (code, e)
        }
        Err(e) => {
            let r = switch::refusal(ExitCode::Internal, "journal", e);
            refused(act, &r)
        }
    }
}

/// The state of a switch journal's last `end` line (`rolled_back`, `committed`, ...), when it has one.
fn ended_as(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .filter_map(|l| json::parse(l).ok())
        .rfind(|v| v.str_of("step").as_deref() == Some("end"))
        .and_then(|v| v.str_of("state"))
}

/// The release version a pkg carries inside its signed archive, from its `Distribution` and the `PackageInfo` of each
/// component (`pkgutil --expand`). Each `pkg-ref` and `pkg-info` must name the one identifier
/// `<NAMESPACE>.release.<v>` (one per version, `scripts/release/build-pkg`), and each version they give must be `<v>`.
/// Anything else is refused: the version decides whether the Installer may run the pkg's scripts as root.
pub fn pkg_version(distribution: &str, infos: &[String]) -> Result<Version, String> {
    let mut ids = Vec::new();
    let mut versions = Vec::new();
    for t in tags(distribution, "pkg-ref") {
        ids.push(attr(t, "id").ok_or("a pkg-ref in the Distribution has no id")?);
        versions.extend(attr(t, "version"));
    }
    if infos.is_empty() {
        return Err("the pkg has no component PackageInfo".into());
    }
    for info in infos {
        let t = tags(info, "pkg-info");
        let [t] = t.as_slice() else {
            return Err("a PackageInfo does not hold exactly one pkg-info".into());
        };
        ids.push(attr(t, "identifier").ok_or("a pkg-info has no identifier")?);
        versions.push(attr(t, "version").ok_or("a pkg-info has no version")?);
    }
    let Some(first) = versions.first() else {
        return Err("the pkg names no version".into());
    };
    let v = Version::parse(first)
        .ok_or_else(|| format!("the pkg version {first:?} is not a version"))?;
    if let Some(x) = versions.iter().find(|x| Version::parse(x) != Some(v)) {
        return Err(format!("the pkg names two versions: {v} and {x:?}"));
    }
    let want = format!("{}.release.{v}", bold_proto::paths::NAMESPACE);
    if let Some(x) = ids.iter().find(|x| **x != want) {
        return Err(format!("the pkg identifier {x:?} is not {want}"));
    }
    Ok(v)
}

/// Read a file of an expanded pkg as root: no link is followed, and the size is capped.
fn read_plain(p: &Path) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(p)
        .map_err(|e| format!("cannot open {}: {e}", p.display()))?;
    let mut text = String::new();
    f.take(1 << 20)
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read {}: {e}", p.display()))?;
    Ok(text)
}

/// Expand the checked pkg (`pkgutil --expand`, which runs none of its scripts) into a root-only directory and read
/// the version it carries. Refused unless it is the feed's version and above the installed one. The expanded copy is
/// removed on every path out.
fn check_pkg_version(
    cfg: &Config,
    pkg: &Path,
    want: Version,
    installed: Version,
) -> Result<(), Failed> {
    let dir = pkg.with_extension("expanded");
    // remove_dir_all removes a link, never what it names. The parent is root-only (0700).
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&dir);
    let o = component::tool(
        &cfg.pkgutil,
        &["--expand", &pkg.to_string_lossy(), &dir.to_string_lossy()],
    );
    let read = || -> Result<Version, String> {
        if !o.success() {
            return Err(format!("pkgutil --expand {}: {}", o.why(), o.stderr_tail()));
        }
        let dist = read_plain(&dir.join("Distribution"))?;
        let mut infos = Vec::new();
        for e in std::fs::read_dir(&dir)
            .map_err(|e| e.to_string())?
            .flatten()
        {
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && e.file_name().to_string_lossy().ends_with(".pkg") {
                infos.push(read_plain(&e.path().join("PackageInfo"))?);
            }
        }
        pkg_version(&dist, &infos)
    };
    let got = read();
    let _ = std::fs::remove_dir_all(&dir);
    let v = got.map_err(|e| {
        fail(
            "version",
            format!("cannot read the version in the pkg: {e}"),
        )
    })?;
    if v != want {
        return Err(fail(
            "version",
            format!("the feed names {want}, but the signed pkg it points at is {v}; nothing was installed"),
        ));
    }
    if v <= installed {
        return Err(fail(
            "version",
            format!("the pkg is {v}, not above the installed {installed}; nothing was installed"),
        ));
    }
    Ok(())
}

fn fail(check: &'static str, why: impl Into<String>) -> Failed {
    Failed {
        check,
        why: why.into(),
    }
}

/// Download as `_boldsvc`, copy and hash as root, check the signature and the version inside the pkg, run the
/// Installer. Nothing reads the pkg before its size and SHA-256 match and `pkgutil` names the pinned Team ID.
fn download_install(ctx: &Ctx, r: &Release, team: &str, installed: Version) -> Result<(), Failed> {
    let cfg = &ctx.cfg;
    let v = r.version.to_string();
    // Root reads and removes the download only through the checked staging dir (`feedfetch::Staging`).
    let st = Staging::open(cfg).map_err(|e| fail("download", format!("staging: {e}")))?;
    let name = format!("boldos-{v}.pkg.download");
    let file = cfg.staging.join(&name);
    let _ = st.remove(&name);
    let size = r.size.to_string();
    let o = curl_svc(
        cfg,
        &[
            "--max-filesize",
            &size,
            "--output",
            &file.to_string_lossy(),
            &r.url,
        ],
        DOWNLOAD_TIMEOUT,
    );
    if !o.success() {
        let _ = st.remove(&name);
        return Err(fail(
            "download",
            format!("curl {}: {}", o.why(), o.stderr_tail()),
        ));
    }
    let dir = switch::dir(cfg).join("pkg");
    if let Err(e) = crate::deadman::mkdir_private(&dir) {
        // The download goes on every road out, this one too: a full volume is the likely cause (2026-12-14
        // review r2, Astra #27: the `?` here skipped the removal below).
        let _ = st.remove(&name);
        return Err(fail("install", e.to_string()));
    }
    let pkg = dir.join(format!("BoldOS-{v}.pkg"));
    let _ = std::fs::remove_file(&pkg);
    let copied = component::copy_and_hash_pinned(&st, &name, &pkg, r.size, &r.sha256);
    let _ = st.remove(&name);
    // The signature first, then the version inside the signed pkg, then the Installer. The feed is signed too, but a feed
    // that names an older signed pkg must not run that pkg's install scripts as root: the pkg's own version decides.
    let result = copied
        .and_then(|()| check_pkg(cfg, &pkg, team))
        .and_then(|()| check_pkg_version(cfg, &pkg, r.version, installed))
        .and_then(|()| run_installer(cfg, &pkg, r.version));
    let _ = std::fs::remove_file(&pkg);
    result
}

fn check_pkg(cfg: &Config, pkg: &Path, team: &str) -> Result<(), Failed> {
    if cfg.pkgutil.as_os_str().is_empty() {
        return Err(fail("signature", "no pkgutil is configured"));
    }
    let o = component::tool(&cfg.pkgutil, &["--check-signature", &pkg.to_string_lossy()]);
    let text = format!("{}\n{}", o.stdout, o.stderr);
    if !o.success() {
        return Err(fail(
            "signature",
            format!("pkgutil --check-signature {}", o.why()),
        ));
    }
    match pkg_team(&text) {
        Ok(t) if t == team => Ok(()),
        Ok(t) => Err(fail(
            "team_id",
            format!("signed by Team ID {t}, the pin is {team}"),
        )),
        Err(e) => Err(fail("signature", e)),
    }
}

fn run_installer(cfg: &Config, pkg: &Path, v: Version) -> Result<(), Failed> {
    if cfg.installer.as_os_str().is_empty() {
        return Err(fail("installer", "no installer is configured"));
    }
    let marker = installing_path(cfg);
    store::write_text(&marker, &format!("{v}\n"), 0o644)
        .map_err(|e| fail("installer", e.to_string()))?;
    let mut cmd = Command::new(&cfg.installer);
    cmd.args(["-pkg", &pkg.to_string_lossy(), "-target", "/"])
        .env_clear()
        .env("PATH", exec::PATH);
    let o = exec::run_command(cmd, INSTALLER_TIMEOUT);
    let _ = std::fs::remove_file(&marker);
    if !o.success() {
        return Err(fail(
            "installer",
            format!("installer {}: {}", o.why(), o.stderr_tail()),
        ));
    }
    if !switch::release_present(cfg, v) {
        return Err(fail(
            "staged",
            format!("the installer did not put releases/{v} in place"),
        ));
    }
    Ok(())
}

/// An open switch that only helperd's retry can end while helperd runs: a rollback that did not finish, or a switch that
/// was refused before anything moved and whose `end` line the disk refused too. `begin` holds the change lock while its
/// switch is `Planned`, so whoever gets the lock knows that nobody works on it.
fn stuck_switch(cfg: &Config) -> Option<switch::Open> {
    switch::open_switch(cfg).filter(|o| o.back().is_some() || o.phase == switch::Phase::Planned)
}

/// Try a stuck switch again (`stuck_switch`), under the change lock. None: there is none, or the lock is taken (a switch
/// at work). `no_result`: tried, but the journal could not be reopened.
pub fn retry_failed(ctx: &Ctx, host: &dyn Host) -> Option<&'static str> {
    let cfg = &ctx.cfg;
    let txn = stuck_switch(cfg)?.txn;
    let _guard = ctx.try_lock(&txn, "update.rollback").ok()?;
    // Again under the lock: it may have ended meanwhile.
    stuck_switch(cfg).filter(|o| o.txn == txn)?;
    let how = switch::resume(ctx, host);
    if switch::open_switch(cfg).is_none() {
        reconcile_all(ctx);
    }
    Some(how.map_or("no_result", End::as_str))
}

/// No switch is open (a start, or a switch that committed or rolled back): remove the dead-man's job of a switch that
/// ended, then install each job that this release ships and the box has not (the old helperd that ran the switch knew
/// nothing of it). The caller holds the change lock.
fn reconcile_all(ctx: &Ctx) {
    // The dead-man's job outlives its switch when helperd stops between the `end` line and the disarm. While it is
    // loaded, uninstall refuses and the next switch cannot arm its own. The lock may come only after a new switch began.
    let cfg = &ctx.cfg;
    let plist = cfg
        .launch_daemons
        .join(format!("{}.plist", cfg.update_label));
    // A journal that cannot be read may be of an open switch: then the job stays.
    if plist.exists() && crate::layout::surely_none_open(cfg) {
        crate::deadman::remove_job_as(cfg, &cfg.update_label);
    }
    crate::lifeboat::reconcile(ctx);
    crate::rootsup::reconcile(ctx);
    crate::appsup::reconcile(ctx);
    // An app upgrade a dead helperd left open (none can begin while a switch is open; belt and braces).
    crate::apprecover::recover(ctx);
}

/// How long a stuck switch waits before helperd tries it again: `n` tries so far. While helperd holds the switch's
/// claim the dead-man does nothing, so it keeps the pace of the stalled commit it comes from.
fn retry_pause(n: u32, helperd_claims: bool) -> Duration {
    if n == 0 || helperd_claims {
        switch::COMMIT_SLOW_PAUSE
    } else {
        Duration::from_secs(3600)
    }
}

/// A stuck switch shuts every update out, so helperd tries it again while it runs (2026-12-22; before, only a start of
/// helperd did). Its own thread, not the feed timer: a Mac whose host brings the releases has no feed timer.
fn retry_loop(ctx: &Ctx) {
    let host = RealHost { ctx };
    // The switch that waits, since when, and the tries so far.
    let mut wait: Option<(String, Instant, u32)> = None;
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let Some(o) = stuck_switch(&ctx.cfg) else {
            wait = None;
            continue;
        };
        let (since, n) = match &wait {
            Some((txn, since, n)) if *txn == o.txn => (*since, *n),
            _ => {
                wait = Some((o.txn, Instant::now(), 0));
                continue;
            }
        };
        let ours = switch::claimed_by(&ctx.cfg, &o.txn).as_deref() == Some("helperd");
        if since.elapsed() < retry_pause(n, ours) {
            continue;
        }
        // None: the lock is taken, so nothing was tried. Again in a minute.
        let Some(how) = retry_failed(ctx, &host) else {
            continue;
        };
        ctx.event(
            "update.step",
            if ["rollback_failed", "no_result"].contains(&how) {
                Sev::Warn
            } else {
                Sev::Info
            },
            &format!("the open switch was tried again: {how}"),
            Some(&o.txn),
            obj(vec![
                ("step", s("rollback-retry")),
                ("state", s(how)),
                ("tries", store::ni(i64::from(n) + 1)),
            ]),
            None,
        );
        wait = Some((o.txn, Instant::now(), n + 1));
    }
}

/// `dispatch::handle_auto`: one verb and its arguments, run as helperd's own call.
pub type SelfCall = fn(&Ctx, &str, Value) -> Response;

// ── at start: resume and the timer ──────────────────────────────────────────────────────────────

/// Is the periodic check due? Not while the automatic apply waits after the Mac's start: a check then would be used up with
/// nothing applied, and a Mac that starts each morning would never update. A check by the dashboard or a person applies
/// nothing, so it does not put off the timer's own.
pub fn check_now(cfg: &Config, every: Duration) -> bool {
    !host_managed(cfg)
        && (timer_due(cfg, every) || check_due(cfg, every))
        && !crate::auto::waits_after_start(cfg)
}

/// The timer's check. Its time is written before the automatic apply, which can restart helperd.
pub fn timer_check(ctx: &Ctx, every: Duration) -> Eval {
    let (ev, kept) = check_feed(ctx);
    if kept {
        record_timer(ctx, every);
    }
    ev
}

/// Called once by `Server::start`, before it accepts a connection: an open switch takes the lock first and
/// goes on in a thread; the daily check runs in another. Returns the thread of the start reconcile, whose end frees
/// the change lock (None: a switch is open, and its own thread does it at the switch's end). See `Server::reconciled`.
/// `run` is the call helperd makes of itself (`dispatch::handle_auto`) for the owner's automatic updates.
pub fn start(ctx: &Arc<Ctx>, run: SelfCall) -> Option<std::thread::JoinHandle<()>> {
    let mut reconcile = None;
    RealHost::init();
    let _ = std::fs::remove_file(installing_path(&ctx.cfg));
    end_cut_download(ctx);
    if let Some(o) = switch::open_switch(&ctx.cfg) {
        if let Ok(g) = ctx.try_lock(&o.txn, "update.switch") {
            g.keep();
        }
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let host = RealHost { ctx: &ctx };
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                switch::resume_retrying(&ctx, &host)
            }));
            if done.is_err() {
                bold_proto::logeln!(
                    "bold-helperd: the update switch panicked; the dead-man is the backstop"
                );
            }
            if switch::open_switch(&ctx.cfg).is_none() {
                reconcile_all(&ctx);
            }
            ctx.release(&o.txn);
            // A committed update: the owner's automatic app upgrades (`auto.rs`; off by default), after the soak.
            crate::auto::after_switch(&ctx, &|v, a| run(&ctx, v, a));
        });
    } else {
        // No switch: the same reconcile at every start (idempotent), under the change lock so an update cannot
        // begin meanwhile.
        // An app upgrade that a dead helperd left open (`apprecover::recover`) is rolled back here too, under the same
        // lock, and `app.upgrade` refuses to begin while a journal is open. The lock is waited for: the update timer or
        // a caller's quick first change may take it before this thread does. Before 2026-12-22 it was tried once when no
        // journal was open, and a missing lifeboat then stayed missing until the next start, with no word.
        let ctx = ctx.clone();
        reconcile = Some(std::thread::spawn(move || {
            let end = Instant::now() + ctx.cfg.reconcile_wait;
            loop {
                let holder = match ctx.try_lock("lifeboat-reconcile", crate::START_RECONCILE) {
                    Ok(_g) => {
                        reconcile_all(&ctx);
                        return;
                    }
                    Err(h) => h,
                };
                if Instant::now() >= end {
                    ctx.event(
                        "lifeboat.reconcile",
                        Sev::Warn,
                        &format!(
                            "the start reconcile gave up: {} ({}) held the change lock for {} s; it runs at the next start",
                            holder.txn,
                            holder.verb,
                            ctx.cfg.reconcile_wait.as_secs()
                        ),
                        None,
                        obj(vec![
                            ("result", s("gave_up")),
                            ("holder", s(&holder.txn)),
                            ("verb", s(&holder.verb)),
                        ]),
                        None,
                    );
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }));
    }
    // An app upgrade or move whose rollback did not finish is tried again while helperd runs. Not in test mode: a test
    // calls `retry` itself, and on a slow run this thread met its open journal at the same moment.
    if !ctx.cfg.test_mode {
        let ctx = ctx.clone();
        let c = ctx.clone();
        std::thread::spawn(move || crate::apprecover::retry_loop(&c));
        std::thread::spawn(move || retry_loop(&ctx));
    }
    // The periodic check (daily unless the owner set `update.check-minutes`, read at each tick). `anchor/updates` is read
    // at each tick too: while it is there the thread skips the feed, and once it is removed the check is due. After each check, the owner's automatic apply and upgrades (`auto.rs`).
    if let Some(daily) = ctx.cfg.update_every {
        let ctx = ctx.clone();
        std::thread::spawn(move || loop {
            let every = check_every(&ctx.cfg).unwrap_or(daily);
            if check_now(&ctx.cfg, every) {
                let ev = timer_check(&ctx, every);
                // Each installed app's channel (`channel.rs`; only a release whose catalogue has one), when no
                // switch is open: its offer is what the automatic upgrade then sees.
                if switch::open_switch(&ctx.cfg).is_none() {
                    crate::channel::check_all(&ctx);
                }
                crate::auto::after_check(&ctx, &ev, &|v, a| run(&ctx, v, a));
            }
            std::thread::sleep(Duration::from_secs(60));
        });
    }
    reconcile
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shapes are from `pkgutil --expand` of a pkgbuild + productbuild pkg (macOS 27, 2026-12-16).
    #[test]
    fn the_pkg_version_is_read_from_its_distribution_and_package_info() {
        let dist = |id: &str, v: &str| {
            format!(
                "<choice id=\"{id}\" visible=\"false\">\n        <pkg-ref id=\"{id}\"/>\n    </choice>\n    \
                 <pkg-ref id=\"{id}\" version=\"{v}\" onConclusion=\"none\" installKBytes=\"1\">#boldos-component.pkg</pkg-ref>\n    \
                 <pkg-ref id=\"{id}\">\n    </pkg-ref>\n"
            )
        };
        let info = |id: &str, v: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<pkg-info overwrite-permissions=\"true\" identifier=\"{id}\" \
                 postinstall-action=\"none\" version=\"{v}\" format-version=\"2\" auth=\"root\">\n"
            )
        };
        let id = |v: &str| format!("{}.release.{v}", bold_proto::paths::NAMESPACE);
        let good = pkg_version(&dist(&id("0.2.0"), "0.2.0"), &[info(&id("0.2.0"), "0.2.0")]);
        assert_eq!(good, Ok(Version(0, 2, 0)));
        // Two versions, a foreign identifier, no component, a pkg-ref that is not ours: each is refused.
        assert!(pkg_version(&dist(&id("0.2.0"), "0.2.0"), &[info(&id("0.1.0"), "0.1.0")]).is_err());
        assert!(pkg_version(
            &dist("com.other.pkg", "0.2.0"),
            &[info("com.other.pkg", "0.2.0")]
        )
        .is_err());
        assert!(pkg_version(&dist(&id("0.2.0"), "0.2.0"), &[]).is_err());
        assert!(pkg_version("<pkg-ref id=\"x\"/>", &[info(&id("0.2.0"), "0.2.0")]).is_err());
    }
}
