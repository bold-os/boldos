//! One request to one response. The order is fixed: find the verb, check the arguments against the verb
//! table, refuse a CLI-local verb (`Surfaces::local`: helperd does not build it, exit 70), resolve the tier (a plan
//! can raise it), apply the policy for the caller's class, run, then write the audit line and the `verb.call` event.

use crate::answer::refuse;
use crate::applines;
use crate::applookup;
use crate::approver;
use crate::apps;
use crate::expose;
use crate::host::RealHost;
use crate::manifest::{self, Cmd, Loaded, Manifest};
use crate::modrun;
use crate::policy::{self, Class, Decision, Peer, Proof};
use crate::store::{self, ni, Approval, Refused};
use crate::survive;
use crate::txn::{self, Action};
use crate::update;
use crate::update_status;
use crate::{AppLockGuard, Ctx, Holder, LockGuard};
use bold_proto::envelope::{AskUser, AskWhere};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::schema::InstallState;
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::verb::{self, Tier};
use bold_proto::{Envelope, ExitCode, Request, Response, VerifyLine};
use std::time::{Duration, Instant};

struct Outcome {
    exit: ExitCode,
    env: Envelope,
    tier: Option<Tier>,
    proof: Proof,
    txn: Option<String>,
    /// Who approved the call: `person` or `delegate <name>` (an approval it gave, or one it spent).
    approved_by: Option<String>,
    /// The call was refused at a lock, before it wrote or changed anything: an approval it spent goes back (`route`).
    untouched: bool,
}

/// The answer of a call that a lock refused before it did anything.
fn refused_at_lock(verb: &str, h: &Holder) -> Outcome {
    let mut e = txn::conflict(h);
    e.action = verb.to_string();
    let mut o = Outcome::from((ExitCode::StateConflict, e));
    o.untouched = true;
    o
}

impl From<(ExitCode, Envelope)> for Outcome {
    fn from((exit, env): (ExitCode, Envelope)) -> Outcome {
        Outcome {
            exit,
            env,
            tier: None,
            proof: Proof::None,
            txn: None,
            approved_by: None,
            untouched: false,
        }
    }
}

fn fail(action: &str, exit: ExitCode, msg: &str, hint: Option<&str>) -> Outcome {
    refuse(action, exit, msg, hint).into()
}

fn result_name(c: ExitCode) -> &'static str {
    match c {
        ExitCode::Ok => "ok",
        ExitCode::VerifyFailed => "failed",
        ExitCode::NeedsHuman => "needs_human",
        ExitCode::RefusedByPolicy => "refused",
        ExitCode::StateConflict => "conflict",
        ExitCode::Usage => "usage",
        ExitCode::HelperUnreachable | ExitCode::Internal => "error",
    }
}

fn tier_from(n: u8) -> Tier {
    if n >= 2 {
        Tier::Disruptive
    } else {
        Tier::Reversible
    }
}

/// A peer uid with no class: audit it and answer exit 4 with no id (the request was never read).
pub fn refuse_peer(ctx: &Ctx, uid: Option<u32>) -> Response {
    let why = "this uid may not use the helper";
    let audit = obj(vec![
        (
            "peer_uid",
            uid.map_or(Value::Null, |u| json::n(f64::from(u))),
        ),
        ("class", Value::Null),
        ("verb", Value::Null),
        ("result", s("refused")),
        ("exit", json::n(ExitCode::RefusedByPolicy.code())),
    ]);
    if let Err(e) = ctx.audit("connection -> refused", None, audit.clone()) {
        bold_proto::logeln!("bold-helperd: audit write failed: {e}");
    }
    ctx.event(
        "verb.call",
        Sev::Warn,
        "connection -> refused",
        None,
        audit,
        None,
    );
    let mut e = Envelope::new("request", false);
    e.error = Some(why.to_string());
    Response {
        id: String::new(),
        exit: ExitCode::RefusedByPolicy,
        envelope: e,
    }
}

/// One request, from a caller with no guard thread (a test that drives a `Ctx` without a server): the guard's
/// memory (`guard::State`) starts empty for this call.
pub fn handle(ctx: &Ctx, peer: Peer, req: &Request) -> Response {
    handle_in(ctx, &crate::guard::State::default(), peer, req)
}

/// One request. `gs`: the running server's guard memory, which `verify` reads and updates.
pub fn handle_in(ctx: &Ctx, gs: &crate::guard::State, peer: Peer, req: &Request) -> Response {
    respond(ctx, gs, peer, req, false)
}

/// A call helperd makes of itself (`auto.rs`, the owner's automatic updates): root with no terminal, through the same
/// path as a socket call (tier, lock, job, audit line, `verb.call` event). It never makes or spends an approval: a
/// call that would need one answers exit 3 at once, and stays a person's step. The audit line says `auto: true`. No
/// socket peer can make this call: `auto` is not in the request.
pub fn handle_auto(ctx: &Ctx, verb: &str, args: Value) -> Response {
    let req = Request {
        id: "auto".into(),
        verb: verb.into(),
        args,
        plan: None,
        caller: bold_proto::envelope::Caller::Cli,
        tty: false,
        passphrase: None,
        delegate: None,
    };
    let peer = Peer {
        uid: 0,
        class: Class::Root,
        accepted: Instant::now(),
    };
    respond(ctx, &crate::guard::State::default(), peer, &req, true)
}

fn respond(ctx: &Ctx, gs: &crate::guard::State, peer: Peer, req: &Request, auto: bool) -> Response {
    let class = peer.class;
    let start = Instant::now();
    let mut o = route(ctx, gs, peer.uid, class, req, auto);
    let dur = start.elapsed().as_millis() as i64;
    let result = result_name(o.exit);
    let tier_n = o.tier.map(|t| t.number());
    // A secret value never reaches the audit line: `{verb, secret, value: fp:<8 hex>}` (R1.3).
    let mut audit = obj(vec![
        ("peer_uid", json::n(f64::from(peer.uid))),
        ("class", s(class.name())),
        ("caller", s(req.caller.name())),
        ("verb", s(&req.verb)),
        ("tier", tier_n.map_or(Value::Null, json::n)),
        ("args", crate::vault::safe_args(ctx, &req.verb, &req.args)),
        ("plan", json::opt_s(&req.plan)),
        ("approval", s(o.proof.name())),
        ("result", s(result)),
        ("exit", json::n(o.exit.code())),
        ("dur_ms", ni(dur)),
    ]);
    // Who approved it, by name: `delegate <name>` is never recorded as the person. Never the token.
    if let Some(by) = &o.approved_by {
        audit.set("approved_by", s(by));
    }
    if auto {
        audit.set("auto", b(true));
    }
    let msg = format!("{} -> {result}", req.verb);
    // A Tier 0 call (it changes nothing) is audited best effort: coalesced, not synced, and never failed for
    // a full disk or a busy audit file (docs/history/resource-guard-full.md, "Tier 0 never waits").
    let observe = o.tier == Some(Tier::Observe);
    if observe && o.exit == ExitCode::Ok {
        if !ctx.audit_observe(&format!("{} {}", class.name(), req.verb), &msg, audit) {
            return Response {
                id: req.id.clone(),
                exit: o.exit,
                envelope: o.env,
            };
        }
    } else if observe {
        // A failed read: always a line, never synced, never waited for (Tier 0 never waits).
        ctx.audit_unsynced(&msg, audit);
    } else if let Err(e) = ctx.audit(&msg, o.txn.as_deref(), audit) {
        // Fail closed: a call with no audit line is reported as an error, whatever it did.
        let ran = o
            .txn
            .as_ref()
            .map_or(String::new(), |t| format!(" (the change ran: {t})"));
        let acted = (o.env.data.take(), std::mem::take(&mut o.env.checks));
        let who = (o.txn.take(), o.approved_by.take());
        o = fail(
            &req.verb,
            ExitCode::Internal,
            &format!("audit write failed: {e}{ran}"),
            None,
        );
        // The event is this call's record now: it names the change and who approved it.
        (o.txn, o.approved_by) = who;
        // A stop that acted on a full disk keeps what it did and what it could not record (`data.unrecorded`,
        // round-2 #12, 2026-12-14): the answer stays exit 70, but the caller can see the rows were stopped.
        if ACT_FIRST.contains(&req.verb.as_str()) {
            (o.env.data, o.env.checks) = acted;
        }
    }
    // From the answer as it is now: a failed audit write has changed it.
    let result = result_name(o.exit);
    let msg = format!("{} -> {result}", req.verb);
    let sev = match o.exit {
        ExitCode::Ok => Sev::Info,
        ExitCode::Internal => Sev::Error,
        _ => Sev::Warn,
    };
    let mut data = obj(vec![
        ("verb", s(&req.verb)),
        ("peer_uid", json::n(f64::from(peer.uid))),
        ("class", s(class.name())),
        ("tier", tier_n.map_or(Value::Null, json::n)),
        ("result", s(result)),
        ("exit", json::n(o.exit.code())),
        // Accept to reply, in ms: reading the request, the verb and the audit write. `dur_ms` is the verb alone.
        ("accept_ms", ni(peer.accepted.elapsed().as_millis() as i64)),
    ]);
    if let Some(by) = &o.approved_by {
        data.set("approved_by", s(by));
    }
    ctx.event("verb.call", sev, &msg, o.txn.as_deref(), data, Some(dur));
    Response {
        id: req.id.clone(),
        exit: o.exit,
        envelope: o.env,
    }
}

/// The verbs that download into the state volume (docs/history/resource-guard-full.md, layer 3).
pub const DOWNLOAD_VERBS: [&str; 4] = ["model.pull", "app.install", "app.upgrade", "update.apply"];

/// Below the free-space floor a download is refused at once: exit 4, no approval asked, the reason and what
/// to do. The band is measured now, not taken from the guard thread's last look.
fn download_gate(ctx: &Ctx, verb: &str) -> Option<Outcome> {
    if !DOWNLOAD_VERBS.contains(&verb) {
        return None;
    }
    let (free, band) = crate::room::refresh();
    if band == crate::room::Band::Ok {
        return None;
    }
    let gb = |b: u64| b as f64 / 1e9;
    let msg = format!(
        "{verb} refused: {:.1} GB free, below the {:.0} GB floor",
        gb(free),
        gb(bold_proto::room::DISK_FLOOR)
    );
    ctx.event(
        "guard.refuse",
        Sev::Warn,
        &msg,
        None,
        obj(vec![
            ("verb", s(verb)),
            ("free", json::n(free as f64)),
            ("floor", json::n(bold_proto::room::DISK_FLOOR as f64)),
        ]),
        None,
    );
    Some(fail(
        verb,
        ExitCode::RefusedByPolicy,
        &msg,
        Some("free disk space (boldos status --json shows guard.disk.top, the largest BoldOS directories), then try again"),
    ))
}

fn route(
    ctx: &Ctx,
    gs: &crate::guard::State,
    uid: u32,
    class: Class,
    req: &Request,
    auto: bool,
) -> Outcome {
    let Some(verb) = verb::find(&req.verb) else {
        return fail(
            &req.verb,
            ExitCode::Usage,
            "unknown verb",
            Some("boldos schema verbs"),
        );
    };
    if let Err(e) = verb::validate_args(verb, &req.args) {
        return fail(verb.name, ExitCode::Usage, &e, None);
    }
    // The web class (the dashboard) calls only the verbs the table marks for it (`Surfaces::web`). bold-web checks
    // the same list; this is the wall, because bold-web is the less trusted process.
    if class == Class::Web && verb.surfaces.web == verb::Web::No {
        let mut o = fail(
            verb.name,
            ExitCode::RefusedByPolicy,
            "the dashboard may not call this verb",
            Some("run it with boldos on the Mac"),
        );
        o.tier = Some(verb.tier);
        return o;
    }
    if verb.surfaces.local {
        let mut o = fail(
            verb.name,
            ExitCode::Internal,
            &format!(
                "{} is in the verb table but helperd does not implement it yet",
                verb.name
            ),
            None,
        );
        o.tier = Some(verb.tier);
        return o;
    }
    if let Some(mut o) = download_gate(ctx, verb.name) {
        o.tier = Some(verb.tier);
        return o;
    }
    let loaded = manifest::load_enabled(&ctx.cfg.modules, &ctx.cfg.state, ctx.cfg.profile);
    let preset = txn::read_preset(ctx);
    let arg = |k: &str| req.args.str_of(k).unwrap_or_default();
    let opts = txn::Opts {
        class,
        deadline_s: req
            .args
            .get("deadline")
            .and_then(Value::as_i64)
            .unwrap_or(crate::deadman::DEFAULT_SECS),
        setup_args: Vec::new(),
    };

    // Resolve the tier. A plan or a module can raise it above the verb's floor.
    let mut tier = verb.tier;
    let mut plan: Option<Plan> = None;
    let mut module: Option<&Manifest> = None;
    match verb.name {
        "apply" => match Plan::load(ctx, &arg("plan")) {
            Some(p) => {
                if p.tier >= 2 {
                    tier = Tier::Disruptive;
                }
                plan = Some(p);
            }
            None => {
                return fail(
                    "apply",
                    ExitCode::Usage,
                    "unknown plan id",
                    Some("boldos plan"),
                )
            }
        },
        "setup.apply" => {
            if let Some(id) = &req.plan {
                match Plan::load(ctx, id) {
                    Some(p) if p.preset == arg("preset") => plan = Some(p),
                    Some(_) => {
                        return fail(
                            verb.name,
                            ExitCode::Usage,
                            "the plan was made for another preset",
                            Some("boldos plan --preset <the answers' preset>"),
                        )
                    }
                    None => {
                        return fail(
                            verb.name,
                            ExitCode::Usage,
                            "unknown plan id",
                            Some("boldos plan"),
                        )
                    }
                }
            }
        }
        "module.repair" => match loaded.modules.iter().find(|m| m.name == arg("module")) {
            Some(m) if m.applies(&ctx.cfg.state, &preset, std::env::consts::OS) => {
                tier = tier_from(m.tier);
                module = Some(m);
            }
            _ => {
                return fail(
                    verb.name,
                    ExitCode::Usage,
                    "unknown module, or it does not apply to this preset",
                    Some("boldos status"),
                )
            }
        },
        // The first passphrase without a terminal (`boldos setup --passphrase-stdin`): root only, and only while none
        // is set. Here, before the policy, because the person-only rule would refuse it (decisions, 2026-12-17).
        "approval.passphrase.set"
            if req.args.get("first_setup").and_then(Value::as_bool) == Some(true) =>
        {
            let mut o = first_passphrase(ctx, class, req.passphrase.as_ref());
            o.tier = Some(tier);
            return o;
        }
        // The calls that rise above the verb's floor. R1.2 needs: `needs.set`, `prefs.set`.
        "needs.set" | "prefs.set" => {
            if crate::needs::rises(ctx, verb.name, &req.args) {
                tier = Tier::Disruptive;
            }
        }
        // R1.3 secrets: the strength floor, and each of these four rises when `vault::rises` says so.
        "secret.grant" | "secret.add" | "secret.rotate" | "secret.remove" => {
            // The strength floor first: a weak value is refused before it could wait for an approval.
            if let Some((code, e)) = crate::vault::weak_refusal(verb.name, &req.args) {
                return Outcome::from((code, e));
            }
            let person = req.tty && req.caller == bold_proto::envelope::Caller::Cli;
            if crate::vault::rises(ctx, verb.name, &req.args, person) {
                tier = Tier::Disruptive;
            }
        }
        // R1.4 disk: `disk.clean`.
        // Floor rule 4: a class that is not regenerable, and that no owner rule frees, is asked. A dry run is not.
        "disk.clean" => match crate::disk::class(&arg("class")) {
            None => {
                return fail(
                    verb.name,
                    ExitCode::Usage,
                    "unknown cleanup class",
                    Some("boldos disk"),
                )
            }
            Some(c) if c.report_only => {
                return fail(
                    verb.name,
                    ExitCode::Usage,
                    "this class is report only: disk.clean never deletes it",
                    Some("boldos disk"),
                )
            }
            Some(c) => {
                let dry = req.args.get("dry_run").and_then(Value::as_bool) == Some(true);
                // A prune only a person starts is asked by its place, also in a class that goes free.
                let person = crate::disk::person_only(&arg("place"));
                if !dry && (person || crate::disk::free_rule(&ctx.cfg.state, c.id).is_none()) {
                    tier = Tier::Disruptive;
                }
            }
        },
        "disk.rubric.set" => {
            let home = crate::disk::home(ctx).ok();
            if crate::rubric::rises(&ctx.cfg.state, home.as_deref(), &req.args) {
                tier = Tier::Disruptive;
            }
        }
        "disk.mark" => match crate::marks::rises(ctx, &req.args) {
            Err(e) => return fail(verb.name, ExitCode::Usage, &e, Some("boldos disk")),
            Ok(true) => tier = Tier::Disruptive,
            Ok(false) => {}
        },
        // A Time Machine exclusion is asked unless the owner's rule frees it. A dry run is not; the undo never is.
        "disk.tm.exclude"
            if req.args.get("dry_run").and_then(Value::as_bool) != Some(true)
                && !crate::tm::free(&ctx.cfg.state) =>
        {
            tier = Tier::Disruptive;
        }
        // An upgrade whose staged manifest asks for more than the install has (`appupgrade::rises`).
        "app.upgrade" if crate::appupgrade::rises(&ctx.cfg, &arg("app")) => {
            tier = Tier::Disruptive;
        }
        // An install of an app whose package may run a row in the owner's session: its own permission
        // (`apps::install_rises`, `pkgsession::ASK`).
        "app.install" if apps::install_rises(&ctx.cfg, &arg("app")) => {
            tier = Tier::Disruptive;
        }
        // Plugins: a changed `touches` or source, a new source, a purge (`plugins::rises`).
        "plugin.record" | "plugin.trust" | "plugin.forget"
            if crate::plugins::rises(ctx, verb.name, &req.args) =>
        {
            tier = Tier::Disruptive;
        }
        _ => {}
    }

    // A delegate's token on a verb a delegate may call (`approval.ok`), when no person is on a root terminal.
    if verb.surfaces.delegate && !(class == Class::Root && req.tty) {
        if let Some(token) = &req.delegate {
            let mut o = delegated_ok(ctx, &arg("approval"), token.expose());
            o.tier = Some(tier);
            return o;
        }
    }
    let plan_id = plan.as_ref().map(|p| p.id.clone());
    let mut spent = None;
    // What an approval of an app call binds, read once: the same value makes the approval's key and is what the job
    // checks a spent approval against (`apps::Behind`), so a pin that moves in between cannot slip through.
    let bound = binding_for(ctx, verb.name, &req.args);
    let proof = match policy::decide(class, verb.name, tier, req.tty) {
        Decision::Allow(p) => p,
        Decision::Refuse(why) => {
            let mut o = fail(verb.name, ExitCode::RefusedByPolicy, why, None);
            o.tier = Some(tier);
            return o;
        }
        // helperd's own call (`handle_auto`): no approval is made or spent; the change waits for a person.
        Decision::NeedsApproval if auto => {
            let mut o = fail(
                verb.name,
                ExitCode::NeedsHuman,
                "this change needs a person's approval, and an automatic call never asks for one",
                Some(&format!("boldos {}", verb.name.replace('.', " "))),
            );
            o.tier = Some(tier);
            return o;
        }
        // The owner's own act (`Surfaces::by_hand`): the passphrase in this request or nothing, never an approval.
        Decision::NeedsPassphrase => {
            let checked = match &req.passphrase {
                None => Err(Box::new(fail(
                    verb.name,
                    ExitCode::RefusedByPolicy,
                    "this needs the approval passphrase, typed for this one answer",
                    None,
                ))),
                Some(p) => {
                    let locked = "or answer on the Mac's screen, or with sudo boldos on a terminal";
                    passphrase_proof(ctx, verb.name, p.expose(), locked)
                }
            };
            match checked {
                Ok(p) => p,
                Err(mut o) => {
                    o.tier = Some(tier);
                    return *o;
                }
            }
        }
        Decision::NeedsApproval if req.passphrase.is_some() => {
            let pass = req.passphrase.as_ref().map_or("", |p| p.expose());
            let locked = "or approve on a terminal: sudo boldos approval ok <id>";
            match passphrase_proof(ctx, verb.name, pass, locked) {
                Ok(p) => p,
                Err(mut o) => {
                    o.tier = Some(tier);
                    return *o;
                }
            }
        }
        Decision::NeedsApproval => {
            // The approval binds a value by its fingerprint, never the value itself (R1.3), and an upgrade's the
            // artifact and asks it names (`approval_args`).
            let key = (
                verb.name,
                approval_args(ctx, verb.name, &req.args, bound.as_ref()),
                plan_id.as_deref(),
                class.name(),
            );
            let want = (key.0, key.1.as_str(), key.2, key.3);
            let dir = ctx.dir("approvals");
            match store::spend_approval(&dir, want, now_ms()) {
                Ok(Some(a)) => {
                    spent = Some(a);
                    Proof::Approval
                }
                Ok(None) => {
                    let mut o = needs_approval(ctx, verb.name, &key.1, plan_id.as_deref(), class);
                    o.tier = Some(tier);
                    return o;
                }
                Err(e) => {
                    return fail(
                        verb.name,
                        ExitCode::Internal,
                        &format!("cannot spend the approval: {e}"),
                        None,
                    );
                }
            }
        }
    };

    let spent_by = spent
        .as_ref()
        .and_then(|a| a.state().by().map(String::from));
    let mut o = match verb.name {
        "status" => status(ctx, &loaded, &preset),
        "verify" => verify(ctx, gs, &loaded, &preset, req.args.str_of("module")),
        "plan" => make_plan(
            ctx,
            &loaded,
            &req.args.str_of("preset").unwrap_or(preset),
            laptop_use_arg(&req.args),
        ),
        "apply" => match plan {
            Some(p) => apply(ctx, &loaded, &p, &opts),
            None => fail("apply", ExitCode::Internal, "no plan", None),
        },
        "module.repair" => match module {
            Some(m) if m.script(Cmd::Repair).is_none() => by_hand(verb.name, m),
            Some(m) => change(ctx, Action::Repair, &preset, &[m], None, &opts),
            None => fail(verb.name, ExitCode::Internal, "no module", None),
        },
        "logs" => {
            let int = |k: &str| req.args.get(k).and_then(Value::as_i64);
            crate::rowlog::read(
                &ctx.cfg,
                &arg("row"),
                int("limit"),
                int("since"),
                req.args.get("around").is_some(),
            )
            .into()
        }
        // A stop takes only the row's own lock, so the offender of a choked box can be stopped while a long
        // change holds the single-flight lock (docs/parts/guard.md). During an update's soak it is recorded
        // as the caller's intent and health accepts the row stopped (`switch::record_stop`).
        "svc.stop" => {
            let row = arg("row");
            job(ctx, verb.name, Scope::App(&format!("row:{row}")), |t| {
                crate::svc::run(ctx, verb.name, &row, uid, t)
            })
        }
        // Start and restart take the single-flight lock and the row's lock, so a stop of the same row waits.
        "svc.start" | "svc.restart" => {
            let row = arg("row");
            let key = format!("row:{row}");
            job(ctx, verb.name, Scope::Global(Some(&key)), |t| {
                crate::svc::run(ctx, verb.name, &row, uid, t)
            })
        }
        "job" => job_show(ctx, &arg("job")),
        "job.wait" => job_wait(
            ctx,
            &arg("job"),
            req.args
                .get("timeout")
                .and_then(Value::as_i64)
                .unwrap_or(30),
        ),
        "approval.ok" => {
            let mut o = approve(ctx, &arg("approval"), "person");
            o.approved_by = (o.exit == ExitCode::Ok).then(|| "person".to_string());
            o
        }
        "approval" => approval_list(ctx),
        "approval.delegate.add" => {
            let until = req.args.get("until").and_then(Value::as_i64);
            crate::delegate::add(
                ctx,
                &arg("name"),
                req.args.str_of("scope").as_deref(),
                until,
            )
            .into()
        }
        "approval.delegate.remove" => crate::delegate::remove(ctx, &arg("name")).into(),
        // `app` lists the catalogue; `app <id>` shows the one app.
        "app" => match req.args.str_of("app") {
            None => apps::list(&ctx.cfg),
            Some(id) => apps::info(&ctx.cfg, &id),
        }
        .into(),
        "app.install" => {
            let app = arg("app");
            let by = spent_by.clone().unwrap_or_else(|| "person".to_string());
            let behind = apps::Behind {
                person: person_behind(proof, class, req.tty),
                spent: proof == Proof::Approval,
                approved: bound.as_ref(),
                by: &by,
            };
            job(ctx, verb.name, Scope::Global(Some(&app)), |t| {
                let (code, e) = apps::install(ctx, &app, t, behind);
                // The channel moved the pin after the approval, or no person is behind it: a fresh approval.
                if auto
                    || code != ExitCode::NeedsHuman
                    || e.data.as_ref().and_then(|d| d.get("asks_more")).is_none()
                {
                    return (code, e);
                }
                asks_approval(ctx, verb.name, &req.args, class, e)
            })
        }
        // Tier 1, or 2 when its staged manifest asks for more (above). A call with no person behind it whose new
        // manifest asks for more stops before anything is stopped, and its answer becomes an approval here.
        "app.upgrade" => {
            let app = arg("app");
            let by = spent_by.clone().unwrap_or_else(|| "person".to_string());
            // A spent approval covers only the artifact and the asks it named (its key's binding, read once).
            let behind = apps::Behind {
                person: person_behind(proof, class, req.tty),
                spent: proof == Proof::Approval,
                approved: bound.as_ref(),
                by: &by,
            };
            job(ctx, verb.name, Scope::Global(Some(&app)), |t| {
                // Not helperd's own call: the versions an automatic upgrade held (`appfiles::held`) go.
                if !auto {
                    crate::auto::clear_held(&ctx.cfg, &app);
                    crate::channel::clear_backoff(&ctx.cfg, &app);
                    // A person never waits for the tick: a channel component is checked fresh first.
                    let _ = crate::channel::check(ctx, &app);
                }
                let (code, e) = crate::appupgrade::upgrade(ctx, &app, t, behind);
                // helperd's own call makes no approval: the staged record stays, and a person upgrades.
                if auto
                    || code != ExitCode::NeedsHuman
                    || e.data.as_ref().and_then(|d| d.get("asks_more")).is_none()
                {
                    return (code, e);
                }
                asks_approval(ctx, verb.name, &req.args, class, e)
            })
        }
        "app.start" | "app.stop" => {
            let app = arg("app");
            if verb.name == "app.stop" {
                preempt_start(ctx, &app, uid);
            }
            let mut o = job(ctx, verb.name, start_stop_scope(verb.name, &app), |t| {
                apps::start_stop(ctx, &app, verb.name == "app.start", uid, t)
            });
            // `preempt_start` may have cancelled a start before the lock refused the stop: not untouched.
            o.untouched &= verb.name == "app.start";
            o
        }
        "app.remove" => {
            let purge = req.args.get("purge").and_then(Value::as_bool) == Some(true);
            job(ctx, verb.name, Scope::Global(Some(&arg("app"))), |t| {
                apps::remove(ctx, &arg("app"), purge, t)
            })
        }
        "app.isolate" => job(ctx, verb.name, Scope::Global(Some(&arg("app"))), |t| {
            crate::appmove::isolate(ctx, &arg("app"), t)
        }),
        // A pull can run for hours: it holds the ollama app's lock, not the single-flight lock.
        "model.pull" => job(ctx, verb.name, Scope::App(apps::PULL_APP), |_| {
            apps::pull(ctx, &arg("model"))
        }),
        // Apple's sign-in pop-up (`signin.rs`): no job record, because the answer holds the code.
        "apple.signin" => crate::signin::look(ctx).into(),
        "apple.signin.allow" | "apple.signin.deny" => {
            crate::signin::answer(ctx, verb.name, &arg("popup")).into()
        }
        "dashboard.link" => crate::dashboard::link(
            &ctx.cfg.state,
            ctx.cfg.test_mode,
            class,
            req.passphrase.as_ref(),
            now_ms(),
        )
        .into(),
        "expose.tailnet" => {
            // A call that came over the tailnet is guarded: it waits for `confirm` or the serve entry goes.
            let guard = req.args.str_of("via").as_deref() == Some("tailnet");
            job(ctx, verb.name, Scope::Global(Some(&arg("app"))), |t| {
                expose::tailnet(ctx, class.name(), &arg("app"), guard, opts.deadline_s, t)
            })
        }
        // Tier 2: policy has already asked for the human factor. No guard: a person is at the keyboard.
        "expose.lan" => job(ctx, verb.name, Scope::Global(Some(&arg("app"))), |t| {
            expose::lan(ctx, &arg("app"), t)
        }),
        "expose.off" => job(ctx, verb.name, Scope::Global(Some(&arg("app"))), |t| {
            let app = arg("app");
            // An open upgrade puts the app's LAN bind and its receipt back, so an off now would not last. The tailnet's
            // entry is not the upgrade's: its off goes on. (`app.remove` closes both doors itself and ends the upgrade.)
            let lan = expose::on_lan(&ctx.cfg, &app);
            if let Some(f) =
                crate::appjournal::refuse_open(&ctx.cfg, verb.name, &app).filter(|_| lan)
            {
                return f;
            }
            expose::off(ctx, &app, t)
        }),
        "survive.pre" => job(ctx, verb.name, Scope::Global(None), |_| {
            survive::pre(&ctx.cfg, &preset)
        }),
        "survive" => survive::status(&ctx.cfg).into(),
        "update" => update::check(ctx).into(),
        "update.apply" => job(ctx, verb.name, Scope::Global(None), |t| {
            update::apply(ctx, &RealHost { ctx }, t)
        }),
        // A soaking switch holds the lock: the rollback asks it to stop instead of waiting for the lock.
        "update.rollback" => {
            let accept = req.args.get("accept_as_is").and_then(Value::as_bool) == Some(true);
            match crate::switch::open_switch(&ctx.cfg) {
                Some(o) => update::ask_abort_with(ctx, &RealHost { ctx }, &o, accept).into(),
                // Nothing to accept: never an ordinary rollback in its place (review r4, O-R2 / Astra #6).
                None if accept => update::nothing_to_accept(None).into(),
                None => job(ctx, verb.name, Scope::Global(None), |t| {
                    update::rollback(ctx, &RealHost { ctx }, t)
                }),
            }
        }
        "setup.apply" => setup(ctx, &loaded, &req.args, plan.as_ref(), &opts),
        "approval.passphrase.set" => passphrase_set(ctx, req.passphrase.as_ref()),
        "approval.reset" => approver_reset(ctx),
        "lifeboat.arm" => lifeboat_mode(ctx, true),
        "lifeboat.disarm" => lifeboat_mode(ctx, false),
        "vm.shutdown" => vm_shutdown(ctx, &arg("slot")),
        "confirm" => {
            let mut o: Outcome = txn::confirm(ctx, class, &arg("txn")).into();
            o.txn = Some(arg("txn"));
            o
        }
        // Wave 1: a lane adds its handler arms below its own line (new code goes in the lane's own module).
        // R1.2 needs (`needs.rs`).
        "needs" => crate::needs::show(ctx, &loaded, &preset, req.args.str_of("need")).into(),
        "needs.set" => {
            let tool = req.args.str_of("tool");
            let app = crate::needs::lock_app(&arg("need"), &arg("answer"), tool.as_deref());
            job(ctx, verb.name, Scope::Global(app.as_deref()), |t| {
                crate::needs::set(
                    ctx,
                    &loaded,
                    &preset,
                    &arg("need"),
                    &arg("answer"),
                    tool.as_deref(),
                    t,
                )
            })
        }
        "prefs" => crate::needs::prefs_show(ctx, req.args.str_of("pref")).into(),
        "prefs.set" => job(ctx, verb.name, Scope::Global(None), |_| {
            crate::needs::prefs_set(ctx, &arg("pref"), &arg("value"))
        }),
        // R1.3 secrets (`vault.rs`).
        name if crate::vault::answers(name) => {
            let changed =
                |secret: &str, value: &str| crate::pkgneeds::vault_changed(ctx, secret, value);
            crate::vault::handle(ctx, name, &req.args, class, req.caller, &changed).into()
        }
        // R1.4 disk.
        "disk" => crate::disk::report(ctx).into(),
        "disk.proposals" => crate::proposals::show(ctx).into(),
        "disk.rubric" => {
            let shown = match crate::rubric::show(&ctx.cfg.state) {
                Ok(v) => v,
                Err(e) => return fail(verb.name, ExitCode::Internal, &e, None),
            };
            let mut e = Envelope::new(verb.name, true);
            e.data = Some(shown);
            e.next = vec!["boldos disk rubric set <file>".to_string()];
            Outcome::from((ExitCode::Ok, e))
        }
        "disk.rubric.set" => {
            let person = req.tty && req.caller == bold_proto::envelope::Caller::Cli;
            let by = if person { "person" } else { "agent" };
            let v = req.args.get("rubric").cloned().unwrap_or(Value::Null);
            let (home, now) = (crate::disk::home(ctx).ok(), bold_proto::time::now_ms());
            match crate::rubric::set(&ctx.cfg.state, home.as_deref(), &v, by, now) {
                Ok(r) => {
                    let mut e = Envelope::new(verb.name, true);
                    e.changed = true;
                    e.data = Some(obj(vec![("id", s(&r.id)), ("rubric", r.to_json())]));
                    e.next = vec!["boldos disk proposals".to_string()];
                    Outcome::from((ExitCode::Ok, e))
                }
                Err(why) => fail(
                    verb.name,
                    ExitCode::Usage,
                    &format!("rubric refused, the one in force stays: {why}"),
                    Some("boldos disk rubric"),
                ),
            }
        }
        "disk.mark" => {
            let person = req.tty && req.caller == bold_proto::envelope::Caller::Cli;
            crate::marks::set(ctx, &req.args, proof, person).into()
        }
        "disk.clean" => {
            let dry = req.args.get("dry_run").and_then(Value::as_bool) == Some(true);
            let place = req.args.str_of("place");
            let step = match crate::disk::Step::parse(&req.args.str_of("step").unwrap_or_default())
            {
                Ok(x) => x,
                Err(e) => return fail(verb.name, ExitCode::Usage, &e, None),
            };
            crate::dailystop::give_way(ctx);
            job(ctx, verb.name, Scope::App(crate::diskbase::LOCK), |t| {
                crate::disk::clean(ctx, &arg("class"), place, step, dry, proof, t)
            })
        }
        "disk.tm.exclude" | "disk.tm.include" => {
            let dry = req.args.get("dry_run").and_then(Value::as_bool) == Some(true);
            let exclude = verb.name == "disk.tm.exclude";
            job(ctx, verb.name, Scope::App(crate::tm::LOCK), |t| {
                crate::tm::run(ctx, exclude, &arg("place"), dry, t)
            })
        }
        "spotlight.exclude" | "spotlight.include" => {
            let dry = req.args.get("dry_run").and_then(Value::as_bool) == Some(true);
            let exclude = verb.name == "spotlight.exclude";
            job(ctx, verb.name, Scope::App(crate::spotlight::LOCK), |t| {
                crate::spotlight::run(ctx, exclude, &arg("place"), dry, t)
            })
        }
        // R1.8 admission.
        "room" => crate::admit::show(ctx).into(),
        "ports" => crate::ports::show(ctx, req.args.get("port").and_then(Value::as_i64)).into(),
        // Plugins (`plugins.rs`): the receipts and the trusted sources, under one lock.
        "plugin" => crate::plugins::show(ctx, req.args.str_of("plugin")).into(),
        "plugin.record" => job(ctx, verb.name, Scope::App(crate::plugins::LOCK), |t| {
            crate::plugins::record(ctx, &req.args, t, class.name())
        }),
        "plugin.forget" => {
            let purge = req.args.get("purge").and_then(Value::as_bool) == Some(true);
            job(ctx, verb.name, Scope::App(crate::plugins::LOCK), |_| {
                crate::plugins::forget(ctx, &arg("plugin"), purge)
            })
        }
        "plugin.trust" | "plugin.untrust" => {
            let add = verb.name == "plugin.trust";
            job(ctx, verb.name, Scope::App(crate::plugins::LOCK), |_| {
                crate::plugins::trust(ctx, &arg("source"), add, class.name())
            })
        }
        _ => fail(verb.name, ExitCode::Internal, "not implemented", None),
    };
    o.tier = Some(tier);
    o.proof = proof;
    // A lock refused the call before it did anything: the approval goes back, with its own expiry. If that write fails it
    // stays spent, which is the safe side.
    if let Some(a) = spent.as_ref().filter(|_| o.untouched) {
        match store::give_back_approval(&ctx.dir("approvals"), a) {
            Ok(true) => {
                o.proof = Proof::None;
                let mut d = o.env.data.take().unwrap_or_else(|| obj(vec![]));
                d.set("approval_kept", s(&a.id));
                o.env.data = Some(d);
                return o;
            }
            Ok(false) => {}
            Err(e) => bold_proto::logeln!("bold-helperd: approval {} stays spent: {e}", a.id),
        }
    }
    if let Some(by) = spent_by {
        // The receipt of the call says who approved it.
        let mut d = o.env.data.take().unwrap_or_else(|| obj(vec![]));
        if matches!(d, Value::Obj(_)) {
            d.set("approved_by", s(&by));
        }
        o.env.data = Some(d);
        o.approved_by = Some(by);
    }
    o
}

fn needs_approval(ctx: &Ctx, verb: &str, args: &str, plan: Option<&str>, class: Class) -> Outcome {
    let dir = ctx.dir("approvals");
    let call = (verb, args, plan, class.name());
    let a = match store::pending_approval(&dir, call, now_ms()) {
        Some(a) => a,
        None => {
            let id = match store::new_approval_id(&dir, verb, args) {
                Ok(i) => i,
                Err(e) => {
                    return fail(
                        verb,
                        ExitCode::Internal,
                        &format!("no random id: {e}"),
                        None,
                    )
                }
            };
            match Approval::request(&dir, id, call, now_ms()) {
                Ok(a) => a,
                Err(e) => {
                    return fail(
                        verb,
                        ExitCode::Internal,
                        &format!("cannot write the approval: {e}"),
                        None,
                    )
                }
            }
        }
    };
    let mut e = Envelope::new(verb, false);
    // An app call that binds an artifact and its asks (`approval_args`) says what they are.
    let bound = json::parse(args)
        .ok()
        .filter(|v| v.field("asks_more").is_some());
    let why = match &bound {
        Some(v) => format!(
            "{verb} of {} {} (sha256 {}) asks for: {}. A person must approve it.",
            v.str_of("app").unwrap_or_default(),
            v.str_of("to").unwrap_or_default(),
            crate::appjournal::short_sha(&v.str_of("sha256").unwrap_or_default()),
            v.field("asks_more")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
                .join("; ")
        ),
        None => format!("{verb} changes settings on this Mac. A person must approve it."),
    };
    e.ask_user = Some(
        AskUser::new(
            &why,
            &format!("sudo boldos approval ok {}", a.id),
            AskWhere::OwnTerminal,
        )
        .until(&fmt_ts(a.expires_ms)),
    );
    e.next = vec!["after the person approves, run the same command again".to_string()];
    let mut data = obj(vec![
        ("approval", s(&a.id)),
        ("expires", s(&fmt_ts(a.expires_ms))),
    ]);
    // What the approval binds, for the caller as for the person.
    for k in ["to", "sha256", "asks_more"] {
        if let Some(v) = bound.as_ref().and_then(|b| b.field(k)) {
            data.set(k, v.clone());
        }
    }
    e.data = Some(data);
    Outcome::from((ExitCode::NeedsHuman, e))
}

/// The canonical args an approval of this call binds (`args_sha256`): the call's own args, a value by its fingerprint
/// (R1.3). An `app.upgrade` with a staged upgrade of the current pin also binds what that upgrade is: the version, the
/// pin's SHA-256 and what it asks beyond the install (`appupgrade::binding`). So an approval given for one artifact
/// and one list of asks cannot be spent on another: a new pin, or a manifest that asks for something else, makes a
/// new approval with the new words.
///
/// An `app.install` of an app whose package may run a row in the owner's session binds the pin's version and SHA-256
/// and that ask (`apps::install_binding`) the same way.
fn approval_args(
    ctx: &Ctx,
    verb: &str,
    args: &Value,
    bound: Option<&crate::appjournal::Binding>,
) -> String {
    let mut a = crate::vault::safe_args(ctx, verb, args);
    if let Some(b) = bound {
        for (k, v) in b.fields() {
            a.set(k, v);
        }
    }
    verb::canonical_args(&a)
}

/// What an approval of this call binds beside its args (`approval_args`): an upgrade's staged artifact and asks
/// (`appupgrade::binding`), or an install's owner-session ask and artifact (`apps::install_binding`). None for any
/// other call, and when the catalogue cannot be read (then a spent approval covers nothing: `apps::Behind`).
fn binding_for(ctx: &Ctx, verb: &str, args: &Value) -> Option<crate::appjournal::Binding> {
    let id = args.str_of("app").unwrap_or_default();
    match verb {
        "app.upgrade" => crate::appupgrade::binding(&ctx.cfg, &id),
        "app.install" => applookup::load(&ctx.cfg)
            .ok()
            .and_then(|cat| apps::install_binding(&ctx.cfg, &cat, &id)),
        _ => None,
    }
}

/// Is a person behind this call: root at a terminal, a spent approval or the passphrase?
fn person_behind(proof: Proof, class: Class, tty: bool) -> bool {
    matches!(proof, Proof::Tty | Proof::Approval | Proof::Passphrase)
        || (class == Class::Root && tty)
}

/// An `app.upgrade` that asks for more than the install has, or an `app.install` that asks for the owner's session:
/// the approval a person gives (bound to the call's args, the artifact and the asks, `approval_args`), with the asks
/// in its words. The same call after the approval rises to Tier 2 (`appupgrade::rises`, `apps::install_rises`) and
/// spends it.
fn asks_approval(
    ctx: &Ctx,
    verb: &str,
    args: &Value,
    class: Class,
    mut e: Envelope,
) -> (ExitCode, Envelope) {
    let key = approval_args(ctx, verb, args, binding_for(ctx, verb, args).as_ref());
    let o = needs_approval(ctx, verb, &key, None, class);
    if o.exit != ExitCode::NeedsHuman {
        return (o.exit, o.env);
    }
    let why = e.error.clone().unwrap_or_default();
    if let Some(a) = o.env.ask_user {
        let mut ask = AskUser::new(&why, &a.run, a.at);
        ask.expires = a.expires;
        e.ask_user = Some(ask);
    }
    if let (Some(d), Some(od)) = (e.data.as_mut(), o.env.data.as_ref()) {
        for k in ["approval", "expires"] {
            if let Some(v) = od.get(k) {
                d.set(k, v.clone());
            }
        }
    }
    e.next = vec!["after the person approves, run the same command again".to_string()];
    (ExitCode::NeedsHuman, e)
}

/// `approval` (Tier 0): the approvals that wait for a person or wait to be spent. Each entry gives the
/// words the person types (`run`), and for a plan the modules it changes: its id alone tells a person nothing. The args
/// are ids and enums only (the verb table has no free text here).
fn approval_list(ctx: &Ctx) -> Outcome {
    let items: Vec<Value> = store::live_approvals(&ctx.dir("approvals"), now_ms())
        .iter()
        .map(|a| {
            let plan = a.plan.as_deref().and_then(|id| Plan::load(ctx, id));
            let modules = plan.iter().flat_map(|p| &p.modules).map(|(m, _)| s(m));
            obj(vec![
                ("modules", arr(modules.collect())),
                ("id", s(&a.id)),
                ("verb", s(&a.verb)),
                ("args", s(&a.args)),
                ("plan", json::opt_s(&a.plan)),
                ("class", s(&a.class)),
                ("state", s(a.state().name())),
                ("expires", s(&fmt_ts(a.expires_ms))),
                ("run", s(&format!("sudo boldos approval ok {}", a.id))),
                ("by", a.state().by().map_or(Value::Null, s)),
            ])
        })
        .collect();
    let mut e = Envelope::new("approval", true);
    e.data = Some(obj(vec![
        ("approvals", arr(items)),
        ("delegates", crate::delegate::views(&ctx.cfg.state)),
    ]));
    Outcome::from((ExitCode::Ok, e))
}

/// `approval.ok` from a delegate (`Request::delegate`): the token must belong to a live delegate, and the approval's
/// call must be in its scope. Anything else answers exit 3 with the person's line, as if no token came. No message
/// quotes the token.
fn delegated_ok(ctx: &Ctx, id: &str, token: &str) -> Outcome {
    let now = now_ms();
    let person = |why: &str| {
        let mut e = Envelope::new("approval.ok", false);
        e.error = Some(why.to_string());
        e.ask_user = Some(AskUser::new(
            why,
            &format!("sudo boldos approval ok {id}"),
            AskWhere::OwnTerminal,
        ));
        Outcome::from((ExitCode::NeedsHuman, e))
    };
    let Some(d) = crate::delegate::check(&ctx.cfg.state, token, now) else {
        return person("the delegate token is not valid (unknown, removed or expired): a person must approve it");
    };
    let Some(a) = Approval::load(&ctx.dir("approvals"), id) else {
        let mut o = fail("approval.ok", ExitCode::Usage, "unknown approval id", None);
        o.proof = Proof::Delegate;
        return o;
    };
    let args = json::parse(&a.args).unwrap_or(Value::Null);
    let mut o = if policy::never_delegable(&args) {
        person(
            "no delegate may approve a change to a delegate's own secret: a person must approve it",
        )
    } else if !policy::covers(&d.scope, policy::category(&a.verb, &args)) {
        person(&format!(
            "{} is outside the scope of {} ({}): a person must approve it",
            a.verb,
            d.label(),
            d.scope.join(", ")
        ))
    } else {
        let o = approve(ctx, id, &d.label());
        if o.exit == ExitCode::Ok {
            crate::delegate::note_use(&ctx.cfg.state, &d.name, now);
        }
        o
    };
    o.proof = Proof::Delegate;
    o.approved_by = (o.exit == ExitCode::Ok).then(|| d.label());
    o
}

/// Mark an approval approved by `by` (`person`, or `delegate <name>`).
fn approve(ctx: &Ctx, id: &str, by: &str) -> Outcome {
    let no = |exit, msg: &str, hint| fail("approval.ok", exit, msg, hint);
    let again = Some("run the original command again to get a new approval");
    let a = match store::approve_approval(&ctx.dir("approvals"), id, by, now_ms()) {
        Ok(a) => a,
        Err(Refused::Unknown) => return no(ExitCode::Usage, "unknown approval id", None),
        Err(Refused::Expired) => {
            return no(ExitCode::StateConflict, "the approval is expired", again)
        }
        Err(Refused::Used) => {
            return no(
                ExitCode::StateConflict,
                "the approval is already used",
                again,
            )
        }
        Err(Refused::Io(e)) => {
            return no(
                ExitCode::Internal,
                &format!("cannot write the approval: {e}"),
                None,
            )
        }
    };
    let mut e = Envelope::new("approval.ok", true);
    e.changed = true;
    e.next = vec![format!("run the {} command again", a.verb)];
    e.data = Some(obj(vec![
        ("approval", s(&a.id)),
        ("verb", s(&a.verb)),
        ("args", json::parse(&a.args).unwrap_or(Value::Null)),
        ("approved_by", s(by)),
    ]));
    Outcome::from((ExitCode::Ok, e))
}

// ── the approval passphrase ─────────────────────────────────────────────────────────────────────

/// The passphrase as the human factor of a Tier 2 call.
fn passphrase_proof(
    ctx: &Ctx,
    verb: &str,
    pass: &str,
    locked: &str,
) -> Result<Proof, Box<Outcome>> {
    let verdict = approver::verify(&ctx.cfg.state, ctx.cfg.test_mode, pass, now_ms());
    let damaged = Some("sudo boldos approval reset, then set it again");
    match verdict.refusal(verb, locked, damaged) {
        Some((exit, e)) => Err(Box::new(Outcome::from((exit, e)))),
        None => Ok(Proof::Passphrase),
    }
}

fn passphrase_set(ctx: &Ctx, pass: Option<&bold_proto::Secret>) -> Outcome {
    let verb = "approval.passphrase.set";
    let Some(pass) = pass else {
        return fail(
            verb,
            ExitCode::Usage,
            "the request carries no passphrase",
            Some("sudo boldos approval passphrase set (it asks on the terminal)"),
        );
    };
    if let Err(why) = approver::check_new(pass.expose()) {
        return fail(verb, ExitCode::Usage, why, None);
    }
    let had = approver::is_set(&ctx.cfg.state);
    if let Err(e) = approver::set(&ctx.cfg.state, ctx.cfg.test_mode, pass.expose()) {
        return fail(
            verb,
            ExitCode::Internal,
            &format!("cannot write approval.hash: {e}"),
            None,
        );
    }
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.data = Some(obj(vec![
        ("approval_passphrase", s("set")),
        ("replaced", b(had)),
    ]));
    Outcome::from((ExitCode::Ok, e))
}

/// `approval.passphrase.set` with `first_setup`: the first passphrase, set by root with no terminal (RigValet's form,
/// through `boldos setup --passphrase-stdin`). On a fresh Mac the person who runs root setup is the owner. Once a
/// passphrase is set (or its file is damaged), this refuses: a change stays person-only, on a terminal. The audit line
/// records the proof as `first_setup`, and the answer says `first_setup: true`.
fn first_passphrase(ctx: &Ctx, class: Class, pass: Option<&bold_proto::Secret>) -> Outcome {
    let verb = "approval.passphrase.set";
    if class != Class::Root {
        return fail(
            verb,
            ExitCode::RefusedByPolicy,
            "only root sets the first approval passphrase this way",
            Some("sudo boldos setup --answers <file> --passphrase-stdin"),
        );
    }
    if approver::is_set(&ctx.cfg.state) {
        return fail(
            verb,
            ExitCode::RefusedByPolicy,
            "an approval passphrase is already set, so first setup cannot set it",
            Some("to change it, run sudo boldos approval passphrase set on a terminal"),
        );
    }
    let mut o = passphrase_set(ctx, pass);
    if o.exit == ExitCode::Ok {
        o.proof = Proof::FirstSetup;
        if let Some(d) = o.env.data.as_mut() {
            d.set("first_setup", b(true));
        }
    }
    o
}

/// `lifeboat.arm` (Tier 2: policy has already asked for the human factor) / `lifeboat.disarm` (Tier 1: the safe
/// direction needs no person; `verb.rs`). Changes only `mode`
/// in the root-owned rules file; the lifeboat sees the new mtime at its next poll (`docs/parts/lifeboat.md`).
fn lifeboat_mode(ctx: &Ctx, armed: bool) -> Outcome {
    let verb = if armed {
        "lifeboat.arm"
    } else {
        "lifeboat.disarm"
    };
    match crate::lifeboat::set_mode(&ctx.cfg, armed) {
        Ok((changed, mode)) => {
            let mut e = Envelope::new(verb, true);
            e.changed = changed;
            e.data = Some(obj(vec![("mode", s(mode))]));
            e.next =
                vec!["boldos status --json (lifeboat.mode), then the lifeboat log".to_string()];
            Outcome::from((ExitCode::Ok, e))
        }
        Err(why) => fail(verb, ExitCode::Internal, &why, Some("boldos status --json")),
    }
}

/// `vm.shutdown <slot>` (Tier 2): the guest in that VM slot gets `request: shutdown` in its next hint (`guestlink.rs`).
/// The answer says the ask is queued; the guest's own answer shows in `boldos vm` within one cycle.
fn vm_shutdown(ctx: &Ctx, slot: &str) -> Outcome {
    const V: &str = "vm.shutdown";
    let Ok(k) = slot.parse::<u32>() else {
        return fail(V, ExitCode::Usage, "slot is 1 or 2", None);
    };
    let now = (bold_proto::time::now_ms() / 1000) as u64;
    match crate::guestlink::request_shutdown(&ctx.cfg, k, now) {
        Ok(h) => {
            let mut e = Envelope::new(V, true);
            e.changed = true;
            e.data = Some(obj(vec![
                ("slot", ni(i64::from(k))),
                ("app", h.app.as_deref().map_or(Value::Null, s)),
                ("holder_pid", ni(i64::from(h.pid))),
                ("state", s("pending")),
            ]));
            e.next = vec!["boldos vm (the guest's answer shows within 10 s)".to_string()];
            Outcome::from((ExitCode::Ok, e))
        }
        Err(why) => fail(V, ExitCode::StateConflict, &why, Some("boldos vm")),
    }
}

/// `approval.reset`: the passphrase goes, and every delegate with it (its token stops working).
fn approver_reset(ctx: &Ctx) -> Outcome {
    let dropped = match crate::delegate::reset(&ctx.cfg.state) {
        Ok(n) => n,
        Err(e) => {
            return fail(
                "approval.reset",
                ExitCode::Internal,
                &format!("cannot remove the delegates: {e}"),
                None,
            )
        }
    };
    match approver::reset(&ctx.cfg.state) {
        Ok(had) => {
            let mut e = Envelope::new("approval.reset", true);
            e.changed = had || dropped > 0;
            e.data = Some(obj(vec![
                ("approval_passphrase", s("unset")),
                ("delegates_removed", ni(dropped as i64)),
            ]));
            e.next = vec!["sudo boldos approval passphrase set".to_string()];
            Outcome::from((ExitCode::Ok, e))
        }
        Err(e) => fail(
            "approval.reset",
            ExitCode::Internal,
            &format!("cannot clear approval.hash: {e}"),
            None,
        ),
    }
}

// ── setup ───────────────────────────────────────────────────────────────────────────────────────

/// `module.repair` of a module with nothing to run: only a person can fix what it reports. Nothing changes.
fn by_hand(verb: &str, m: &Manifest) -> Outcome {
    let mut e = Envelope::new(verb, false);
    let why = format!("{} only reports: a person fixes what it finds", m.name);
    let show = format!("boldos verify {}", m.name);
    e.ask_user = Some(AskUser::new(&why, &show, AskWhere::OwnTerminal));
    e.error = Some(why);
    e.data = Some(obj(vec![
        ("module", s(&m.name)),
        ("steps", arr(lines_of(&m.guidance.join("\n"), 20))),
    ]));
    (ExitCode::NeedsHuman, e).into()
}

/// `setup.apply`: one transaction over the modules the answers select (the preset's modules with something to change,
/// `modrun::to_change`, or exactly the plan's), then the decisions are recorded and the install state becomes `ready`.
/// A failure leaves that state as it was: the pkg wrote `needs_decisions` before the first setup, and a later setup that
/// is refused or rolled back takes nothing from a box that is `ready`. Setup never applies a `lockout_risk` module: that change waits for `confirm`,
/// and `module repair` makes it.
fn setup(
    ctx: &Ctx,
    loaded: &Loaded,
    args: &Value,
    plan: Option<&Plan>,
    opts: &txn::Opts,
) -> Outcome {
    let verb = "setup.apply";
    // A damaged decisions file is refused before anything changes: the end of a setup writes it.
    if let Err(e) = crate::prefs::load(&ctx.cfg.state) {
        return fail(verb, ExitCode::Internal, &e, None);
    }
    // Nothing is changed on a Mac that cannot run a service.
    if let Err(why) = crate::supwatch::services_can_run(&ctx.cfg) {
        let why = format!("{why}; setup changed nothing");
        return fail(
            verb,
            ExitCode::VerifyFailed,
            &why,
            Some("boldos verify guard"),
        );
    }
    let preset = args.str_of("preset").unwrap_or_default();
    // The answer to "does this MacBook stay plugged in, or travel with you?" is the preference `laptop.use`. It is
    // recorded first, so the modules it selects (the battery module on a stationary MacBook) are in this setup. A
    // later failure leaves it set: it is the owner's answer, like `boldos prefs set`.
    if let Some(u) = laptop_use_arg(args) {
        if let Some(p) = crate::prefs::spec("laptop.use") {
            if let Err(e) = crate::prefs::set(&ctx.cfg.state, &p, u, &fmt_ts(now_ms())) {
                return fail(
                    verb,
                    ExitCode::Internal,
                    &format!("laptop.use was not recorded: {e}"),
                    None,
                );
            }
        }
    }
    let mods: Vec<&Manifest> = match plan {
        Some(p) => {
            let mut mods = Vec::new();
            for (name, _) in &p.modules {
                match loaded.modules.iter().find(|m| {
                    &m.name == name && m.applies(&ctx.cfg.state, &preset, std::env::consts::OS)
                }) {
                    Some(m) => mods.push(m),
                    None => {
                        let mut o = stale(&p.id, &format!("module {name} is gone"));
                        o.env.action = verb.to_string();
                        return o;
                    }
                }
            }
            mods
        }
        None => loaded
            .modules
            .iter()
            .filter(|m| m.applies(&ctx.cfg.state, &preset, std::env::consts::OS) && !m.verify_only)
            .filter(|m| {
                let lines = modrun::verify(&ctx.cfg, m, &preset);
                !modrun::to_change(&ctx.cfg, m, &preset, &lines).is_empty()
            })
            .collect(),
    };
    // The answers reach the `name` and `filevault` modules as arguments. They run even when their checks
    // are green before the answer is known: `name` sets the host name, `filevault` records the choice and
    // verifies that the disk matches it. A module this box does not have is skipped.
    let mut mods = mods;
    let mut setup_args: Vec<(String, Vec<String>)> = Vec::new();
    let mut answer =
        |module: &str, flag: &str, value: Option<String>| {
            let Some(value) = value else { return };
            let Some(m) = loaded.modules.iter().find(|m| {
                m.name == module && m.applies(&ctx.cfg.state, &preset, std::env::consts::OS)
            }) else {
                return;
            };
            if !mods.iter().any(|x| x.name == m.name) {
                mods.push(m);
            }
            setup_args.push((module.to_string(), vec![flag.to_string(), value]));
        };
    answer("name", "--name", args.str_of("name"));
    answer("filevault", "--filevault", args.str_of("filevault"));
    let opts = &txn::Opts {
        class: opts.class,
        deadline_s: opts.deadline_s,
        setup_args,
    };
    let mut o = match mods.iter().find(|m| m.lockout_risk) {
        Some(m) => fail(
            verb,
            ExitCode::RefusedByPolicy,
            &format!(
                "{} can cut the remote owner off: setup does not apply it",
                m.name
            ),
            Some(&format!(
                "run boldos module repair {} and confirm it, then setup again",
                m.name
            )),
        ),
        None => change(ctx, Action::Setup, &preset, &mods, plan, opts),
    };
    o.env.action = verb.to_string();
    // A setup that the lock refused has already recorded `laptop.use`: not untouched.
    o.untouched = false;
    if o.exit != ExitCode::Ok {
        return o;
    }
    let mut decisions = obj(vec![
        ("v", ni(1)),
        ("at", s(&fmt_ts(now_ms()))),
        ("preset", s(&preset)),
        (
            "filevault",
            s(&args.str_of("filevault").unwrap_or_default()),
        ),
        ("name", json::opt_s(&args.str_of("name"))),
        ("txn", json::opt_s(&o.txn)),
    ]);
    // The owner's preferences and needs answers stay (R1.2, `prefs::carry`).
    let state = &ctx.cfg.state;
    let auto = args.str_of("update_auto").and_then(|v| {
        let p = crate::prefs::spec(crate::auto::UPDATE_AUTO)?;
        Some(crate::prefs::set(state, &p, &v, &fmt_ts(now_ms())).map(|_| ()))
    });
    let written = store::write_text(&state.join("preset"), &format!("{preset}\n"), 0o644)
        .and(auto.unwrap_or(Ok(())))
        .and_then(|()| crate::prefs::carry(state, &mut decisions));
    if let Err(e) = written {
        let txn = o.txn.take();
        let mut f = fail(
            verb,
            ExitCode::Internal,
            &format!("the change committed but the decisions were not recorded: {e}"),
            Some("run sudo boldos setup again"),
        );
        f.txn = txn;
        return f;
    }
    crate::lifeboat::pin_for_preset(&ctx.cfg, &preset);
    txn::set_ready(ctx);
    let mut data = o.env.data.take().unwrap_or_else(|| obj(vec![]));
    data.set("decisions", decisions);
    data.set("state", s(InstallState::Ready.as_str()));
    o.env.data = Some(data);
    o
}

// ── plans ───────────────────────────────────────────────────────────────────────────────────────

struct Plan {
    id: String,
    preset: String,
    tier: u8,
    /// `(module, signature of its verify lines when the plan was made)`.
    modules: Vec<(String, String)>,
}

impl Plan {
    fn load(ctx: &Ctx, id: &str) -> Option<Plan> {
        let v = store::read_json(&store::file_of(&ctx.dir("plans"), id))?;
        let modules = v
            .field("modules")?
            .as_arr()?
            .iter()
            .filter_map(|m| Some((m.str_of("name")?, m.str_of("sig")?)))
            .collect();
        Some(Plan {
            id: v.str_of("id")?,
            preset: v.str_of("preset")?,
            tier: v.get("tier")?.as_i64()? as u8,
            modules,
        })
    }
}

fn lines_of(text: &str, max: usize) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .take(max)
        .map(|l| s(&l.chars().take(160).collect::<String>()))
        .collect()
}

/// The chassis for the `laptop.use` info only: a test-mode helperd does not probe the real Mac.
fn host_chassis_unless_test(cfg: &bold_helper_core::Config) -> &'static str {
    if cfg.test_mode {
        "desktop"
    } else {
        crate::manifest::host_chassis()
    }
}

/// The `laptop_use` argument of `plan` and `setup.apply` (the verb table has already checked the two values).
fn laptop_use_arg(args: &Value) -> Option<&'static str> {
    match args.str_of("laptop_use").as_deref() {
        Some("stationary") => Some("stationary"),
        Some("portable") => Some("portable"),
        _ => None,
    }
}

/// `use_override`: the answer the owner gives in setup, taken as if `laptop.use` already said so, so that the plan
/// holds the modules that answer selects (the battery module on a stationary MacBook).
fn make_plan(
    ctx: &Ctx,
    loaded: &Loaded,
    preset: &str,
    use_override: Option<&'static str>,
) -> Outcome {
    let cfg = &ctx.cfg;
    let mut items = Vec::new();
    let mut todo: Vec<Value> = Vec::new();
    let mut tier = 1u8;
    for m in loaded
        .modules
        .iter()
        .filter(|m| m.applies_as(&ctx.cfg.state, preset, std::env::consts::OS, use_override))
    {
        let lines = modrun::verify(cfg, m, preset);
        let changes = modrun::to_change(cfg, m, preset, &lines);
        let mut item = obj(vec![
            ("name", s(&m.name)),
            ("tier", json::n(m.tier)),
            ("lockout_risk", b(m.lockout_risk)),
            (
                "state",
                s(if changes.is_empty() {
                    "ok"
                } else {
                    "needs_change"
                }),
            ),
        ]);
        if !changes.is_empty() {
            // What to do: the module's guidance, else what its own plan command says, else `apply --dry-run`.
            let text = if m.guidance.is_empty() {
                let o = if m.script(Cmd::Plan).is_some() {
                    modrun::command(cfg, m, Cmd::Plan, preset, &[])
                } else {
                    modrun::command(cfg, m, Cmd::Apply, preset, &["--dry-run"])
                };
                format!("{}\n{}", o.stdout, o.stderr)
            } else {
                m.guidance.join("\n")
            };
            item.set(
                "changes",
                arr(changes
                    .iter()
                    .map(|l| {
                        obj(vec![
                            ("check", s(&l.check)),
                            ("want", s(&l.want)),
                            ("got", s(&l.got)),
                        ])
                    })
                    .collect()),
            );
            item.set("steps", arr(lines_of(&text, 20)));
            item.set("footprint", m.footprint.clone());
            tier = tier.max(m.tier);
            if m.verify_only {
                // Only the person can fix it: the plan shows it and does not apply it.
                item.set("state", s("needs_human"));
            } else {
                todo.push(obj(vec![
                    ("name", s(&m.name)),
                    ("sig", s(&modrun::signature(&lines))),
                ]));
            }
        }
        items.push(item);
    }
    let mut e = Envelope::new("plan", true);
    let mut data = obj(vec![("preset", s(preset)), ("modules", arr(items))]);
    if !loaded.problems.is_empty() {
        data.set(
            "problems",
            arr(loaded.problems.iter().map(|p| s(p)).collect()),
        );
    }
    if todo.is_empty() {
        e.data = Some(data);
        e.next = vec!["nothing to change".to_string()];
        return Outcome::from((ExitCode::Ok, e));
    }
    let id = match store::new_id("p") {
        Ok(i) => i,
        Err(err) => {
            return fail(
                "plan",
                ExitCode::Internal,
                &format!("no random id: {err}"),
                None,
            )
        }
    };
    let doc = obj(vec![
        ("id", s(&id)),
        ("created", s(&fmt_ts(now_ms()))),
        ("preset", s(preset)),
        ("tier", json::n(tier)),
        ("modules", arr(todo)),
    ]);
    if let Err(err) = store::write_json(&store::file_of(&ctx.dir("plans"), &id), &doc, 0o600) {
        return fail(
            "plan",
            ExitCode::Internal,
            &format!("cannot write the plan: {err}"),
            None,
        );
    }
    data.set("tier", json::n(tier));
    e.plan = Some(id.clone());
    e.data = Some(data);
    e.next = vec![format!("boldos apply --plan {id}")];
    Outcome::from((ExitCode::Ok, e))
}

fn apply(ctx: &Ctx, loaded: &Loaded, plan: &Plan, opts: &txn::Opts) -> Outcome {
    let mut mods: Vec<&Manifest> = Vec::new();
    for (name, _) in &plan.modules {
        match loaded.modules.iter().find(|m| {
            &m.name == name && m.applies(&ctx.cfg.state, &plan.preset, std::env::consts::OS)
        }) {
            Some(m) => mods.push(m),
            None => return stale(&plan.id, &format!("module {name} is gone")),
        }
    }
    change(ctx, Action::Apply, &plan.preset, &mods, Some(plan), opts)
}

fn stale(plan: &str, why: &str) -> Outcome {
    fail(
        "apply",
        ExitCode::StateConflict,
        &format!("plan {plan} is stale: {why}"),
        Some("run boldos plan again"),
    )
}

/// Run a change as a job under the single-flight lock. A plan that no longer fits the Mac is refused after the lock
/// and before the job record.
fn change(
    ctx: &Ctx,
    action: Action,
    preset: &str,
    mods: &[&Manifest],
    plan: Option<&Plan>,
    opts: &txn::Opts,
) -> Outcome {
    let verb = action.verb();
    let locked = match lock(ctx, verb, Scope::Global(None)) {
        Ok(l) => l,
        Err(o) => return *o,
    };
    if let Some(p) = plan {
        for (m, (_, sig)) in mods.iter().zip(&p.modules) {
            if modrun::signature(&modrun::verify(&ctx.cfg, m, preset)) != *sig {
                return stale(&p.id, &format!("{} changed since the plan", m.name));
            }
        }
    }
    let plan_id = plan.map(|p| p.id.as_str());
    record(ctx, locked, Some(plan_id), |txn| {
        txn::run(ctx, txn, action, preset, mods, opts)
    })
}

/// What an app job locks.
enum Scope<'a> {
    /// The single-flight lock; with an app id, also that app's lock (exit 5 while a pull or a stop holds it).
    Global(Option<&'a str>),
    /// Only this app's lock: a long job (a model pull) that must not block every other change.
    App(&'a str),
}

/// The locks of `app.start` and `app.stop`. A start takes the single-flight lock and the app's lock (round-2 #23,
/// 2026-12-14; before, only the single-flight lock, so a stop of the same app, which takes only the app's lock, ran
/// beside it and the last `desired.json` write won). A stop of that app pre-empts the start first (`preempt_start`).
fn start_stop_scope<'a>(verb: &str, app: &'a str) -> Scope<'a> {
    if verb == "app.start" {
        Scope::Global(Some(app))
    } else {
        // Like svc.stop: only the app's lock, which every change of that app also takes.
        Scope::App(app)
    }
}

/// How long an `app.stop` waits for a cancelled `app.start` of the same app, or for a session row that loads, to free
/// the app's lock.
const PREEMPT_WAIT: Duration = Duration::from_secs(30);

/// A stop takes precedence over a start of the same app (Opus round 3, O-R6, 2026-12-14): when an `app.start` holds
/// the app's lock, cancel it (`apps::preempt_start` stops the rows at once) and wait up to `PREEMPT_WAIT` for the lock.
/// If the start still holds it then, `job` answers exit 5 as before, and the rows have been asked to stop. A `svc.start`
/// or `svc.restart` of the app's session row holds the lock only while it loads the agent (`pkgsession::svc`): that is
/// waited for and not cancelled.
fn preempt_start(ctx: &Ctx, app: &str, uid: u32) {
    let Some(h) = ctx.app_holder(app) else {
        return;
    };
    match h.verb.as_str() {
        "app.start" => apps::preempt_start(ctx, app, &h.txn, uid),
        "svc.start" | "svc.restart" => {}
        _ => return,
    }
    let end = Instant::now() + PREEMPT_WAIT;
    while ctx.app_holder(app).is_some_and(|x| x.txn == h.txn) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The stops: on a full disk they act even when the job record or the `started` audit line cannot be written
/// (`job`). A stop only takes away load, and the stop of the row that fills the disk is the way out
/// (`docs/history/resource-guard-full.md`, goal 4). Every other change stays fail-closed before it acts.
pub const ACT_FIRST: [&str; 2] = ["svc.stop", "app.stop"];

/// A job: a lock (see `Scope`), then a job record and a `started` audit line around `body` (which gets the txn id).
fn job(
    ctx: &Ctx,
    verb: &str,
    scope: Scope,
    body: impl FnOnce(&str) -> (ExitCode, Envelope),
) -> Outcome {
    match lock(ctx, verb, scope) {
        Ok(locked) => record(ctx, locked, None, body),
        Err(o) => *o,
    }
}

/// A job that holds its locks and has no record yet.
struct Locked<'a> {
    verb: &'a str,
    txn: String,
    /// The single-flight lock, when the scope takes it.
    global: Option<LockGuard<'a>>,
    _app: Option<AppLockGuard<'a>>,
}

/// A txn id and the locks of `scope`; the refusal when another call holds one.
fn lock<'a>(ctx: &'a Ctx, verb: &'a str, scope: Scope) -> Result<Locked<'a>, Box<Outcome>> {
    let txn = match txn::new_txn_id(verb) {
        Ok(t) => t,
        Err(e) => {
            return Err(Box::new(fail(
                verb,
                ExitCode::Internal,
                &format!("no random id: {e}"),
                None,
            )))
        }
    };
    let conflict = |h: Holder| Box::new(refused_at_lock(verb, &h));
    let (global, app) = match scope {
        Scope::Global(app) => {
            let g = ctx.lock_for_change(&txn, verb).map_err(conflict)?;
            let a = app.map(|a| ctx.try_app_lock(a, &txn, verb)).transpose();
            (Some(g), a.map_err(conflict)?)
        }
        Scope::App(app) => {
            let a = ctx.try_app_lock(app, &txn, verb).map_err(conflict)?;
            (None, Some(a))
        }
    };
    Ok(Locked {
        verb,
        txn,
        global,
        _app: app,
    })
}

/// Run a locked job. A verb in `ACT_FIRST` runs `body` even when the job record or the `started` line cannot be written
/// (2026-12-14): the failures go to stderr and `data.unrecorded`, the `done` record is tried again after the stop, and
/// the result audit line in `handle_in` stays fail-closed (no line: exit 70, "the change ran"). With room on the disk
/// both lines are written as before. A change that waits for `confirm` keeps the single-flight lock until the confirm
/// or the dead-man's fire frees it. `plan` is a change's own: its `started` line and answer name the plan (null without
/// one).
fn record(
    ctx: &Ctx,
    locked: Locked,
    plan: Option<Option<&str>>,
    body: impl FnOnce(&str) -> (ExitCode, Envelope),
) -> Outcome {
    let Locked {
        verb,
        txn,
        global,
        _app,
    } = locked;
    let jobs = ctx.dir("jobs");
    let job = match store::new_id("j") {
        Ok(j) => j,
        Err(e) => {
            return fail(
                verb,
                ExitCode::Internal,
                &format!("no random id: {e}"),
                None,
            )
        }
    };
    let started = now_ms();
    let record = |result: Option<(ExitCode, &Envelope)>| {
        let mut o = obj(vec![
            ("id", s(&job)),
            ("verb", s(verb)),
            ("state", s("running")),
            ("txn", s(&txn)),
            ("started_ms", ni(started)),
        ]);
        if let Some((c, e)) = result {
            end_job(&mut o, c, e);
        }
        std::fs::create_dir_all(&jobs)
            .and_then(|()| store::write_json(&store::file_of(&jobs, &job), &o, 0o600))
    };
    let act_first = ACT_FIRST.contains(&verb);
    let mut unrecorded: Vec<String> = Vec::new();
    if let Err(e) = record(None) {
        if !act_first {
            return fail(
                verb,
                ExitCode::Internal,
                &format!("cannot write the job: {e}"),
                None,
            );
        }
        unrecorded.push(format!("job record: {e}"));
    }
    let plan = plan.map(|p| p.map(String::from));
    let mut begin = obj(vec![("verb", s(verb))]);
    if let Some(p) = &plan {
        begin.set("plan", json::opt_s(p));
    }
    begin.set("result", s("started"));
    begin.set("job", s(&job));
    let (code, mut env) = match ctx.audit(&format!("{verb} started"), Some(&txn), begin) {
        Ok(()) => body(&txn),
        Err(e) if act_first => {
            unrecorded.push(format!("started audit line: {e}"));
            body(&txn)
        }
        Err(e) => (ExitCode::Internal, {
            let mut env = Envelope::new(verb, false);
            env.error = Some(format!("audit write failed before the change: {e}"));
            env
        }),
    };
    if !unrecorded.is_empty() {
        bold_proto::logeln!(
            "bold-helperd: {verb} {txn} acted without: {}",
            unrecorded.join("; ")
        );
        let mut d = env.data.take().unwrap_or_else(|| obj(vec![]));
        // The body's own (an app.stop's desired.json) stay, after these.
        let mut all: Vec<Value> = unrecorded.iter().map(|u| s(u)).collect();
        if let Some(own) = d.get("unrecorded").and_then(Value::as_arr) {
            all.extend(own.iter().cloned());
        }
        d.set("unrecorded", arr(all));
        env.data = Some(d);
    }
    env.job = Some(job.clone());
    if let Some(p) = plan {
        env.plan = p;
    }
    // An armed expose guard keeps the lock until `confirm` or its fire frees it, as an armed change does. A switch keeps
    // it too: helperd exits a moment later, and the new helperd takes it again before it accepts a call.
    let awaiting = env
        .data
        .as_ref()
        .and_then(|d| d.str_of("outcome"))
        .is_some_and(|o| o == "awaiting_confirm" || o == "switching");
    if let Err(e) = record(Some((code, &env))) {
        bold_proto::logeln!("bold-helperd: job {job} not finished on disk: {e}");
    }
    if awaiting {
        if let Some(g) = global {
            g.keep();
        }
    }
    let mut o = Outcome::from((code, env));
    o.txn = Some(txn);
    o
}

// ── read verbs ──────────────────────────────────────────────────────────────────────────────────

fn status(ctx: &Ctx, loaded: &Loaded, preset: &str) -> Outcome {
    let cfg = &ctx.cfg;
    let mods = loaded.modules.iter().map(|m| {
        obj(vec![
            ("name", s(&m.name)),
            ("tier", json::n(m.tier)),
            (
                "applies",
                b(m.applies(&ctx.cfg.state, preset, std::env::consts::OS)),
            ),
            ("summary", s(&m.summary)),
        ])
    });
    let lock = ctx.holder().map_or(Value::Null, |h| {
        obj(vec![("txn", s(&h.txn)), ("verb", s(&h.verb))])
    });
    let open = crate::journal::open_journals(&ctx.dir("journal")).len();
    // Without the offered release's notes: they are long, and `boldos update` shows them.
    let mut update = update_status::summary(cfg);
    if let Value::Obj(kv) = &mut update {
        kv.retain(|(k, _)| k != "notes");
    }
    let mut data = obj(vec![
        ("version", s(&crate::survive::release_version(&ctx.cfg))),
        ("binary_version", s(crate::VERSION)),
        ("preset", s(preset)),
        (
            "roots",
            obj(vec![
                ("state", s(&cfg.state.to_string_lossy())),
                ("run", s(&cfg.run.to_string_lossy())),
                ("modules", s(&cfg.modules.to_string_lossy())),
            ]),
        ),
        ("modules", arr(mods.collect())),
        (
            "approval_passphrase",
            s(if approver::is_set(&cfg.state) {
                "set"
            } else {
                "unset"
            }),
        ),
        ("delegates", crate::delegate::views(&cfg.state)),
        ("lock", lock),
        ("journals_open", ni(open as i64)),
        ("deadman", armed(ctx)),
        ("apps", applines::status_summary(cfg)),
        ("state_hash", s(&survive::current_hash(cfg))),
        ("update", update),
        ("guard", crate::guard::view(ctx)),
        ("disks", crate::wear::view(cfg).unwrap_or(Value::Null)),
        (
            "lifeboat",
            crate::lifeboat::view(cfg, Some(&ctx.guard.probe)),
        ),
        ("root_tree", crate::rootsup::view(cfg)),
        (
            "laptop_use",
            // The chassis is read from the real Mac, so a test-mode helperd (the golden transcript) says null.
            match crate::manifest::laptop_use_of(&cfg.state, host_chassis_unless_test(cfg)) {
                Some((u, _)) => s(u),
                None => Value::Null,
            },
        ),
    ]);
    if let Some(r) = crate::restart::view(cfg) {
        data.set("restart", r);
    }
    if !loaded.problems.is_empty() {
        data.set(
            "problems",
            arr(loaded.problems.iter().map(|p| s(p)).collect()),
        );
    }
    let mut next = vec!["boldos verify --json".to_string()];
    // Without the pkg's stale `version`: the release is `version` above, from `current`.
    if let Some(last) = crate::status_file::read(&cfg.state) {
        // A degraded box says its next step first (an expose guard that could not revert).
        if last.str_of("last_result").as_deref() == Some("degraded") {
            if let Some(n) = last.str_of("next") {
                next.insert(0, n);
            }
        }
        data.set("last_change", last);
    }
    let mut e = Envelope::new("status", true);
    e.next = next;
    e.data = Some(data);
    Outcome::from((ExitCode::Ok, e))
}

/// When a verify shows a section of helperd's own lines: always in a verify of everything, and under `--module`
/// as follows.
enum Under {
    /// Not under any `--module`.
    Whole,
    /// `--module <name>`.
    Name(&'static str),
    /// `--module <name>` of the module with that name, after its script's lines. It must apply to the preset.
    Module(&'static str),
}

/// The lines, given guard's state and when the verify budget ends.
type Section = fn(&Ctx, &crate::guard::State, Instant) -> Vec<VerifyLine>;

/// helperd's own lines, in the order of the answer. They follow the modules' lines.
const SECTIONS: &[(Under, Section)] = &[
    (Under::Name("apps"), |ctx, _, _| {
        let mut l = applines::verify_lines(&ctx.cfg);
        l.extend(crate::auto::held_lines(&ctx.cfg));
        l.extend(crate::apprecover::journal_lines(&ctx.cfg));
        l.extend(crate::channel::verify_lines(&ctx.cfg));
        l
    }),
    (Under::Name("expose"), |ctx, _, _| {
        expose::verify_lines(&ctx.cfg)
    }),
    (Under::Whole, |ctx, _, _| {
        let mut l = crate::rootsup::verify_lines(&ctx.cfg);
        l.extend(crate::pool::account_lines(&ctx.cfg));
        l.extend(crate::manifest::laptop_use_line(
            &ctx.cfg.state,
            host_chassis_unless_test(&ctx.cfg),
        ));
        l.push(update_status::verify_line(&ctx.cfg));
        l.extend(crate::auto::verify_lines(&ctx.cfg));
        l.extend(txn::verify_lines(&ctx.cfg));
        l
    }),
    (Under::Name("guard"), |ctx, gs, _| {
        crate::guard::verify_lines(ctx, gs)
    }),
    (Under::Module("boot"), |ctx, _, _| {
        crate::boot::verify_lines(&ctx.cfg)
    }),
    (Under::Name("disk"), |ctx, gs, _| {
        let mut l = crate::snapshots::verify_lines(ctx, &gs.snapshots);
        l.extend(crate::wear::verify_lines(&ctx.cfg));
        l.push(crate::autoclean::verify_line(ctx));
        l.push(crate::daily::verify_line(ctx));
        l
    }),
    // R1.2 needs: the owner's preferences and needs answers, "your choice" (info, never red).
    (Under::Whole, |ctx, _, _| {
        crate::needs::verify_lines(&ctx.cfg)
    }),
    // Plugins: the owner-run `boldos plugin verify`, every red line a warning (`plugins::as_warning`), so a plugin
    // never fails BoldOS's own verify. Not in `survive::collect_verify`, so it never reaches a survival or an update.
    (Under::Name("plugins"), |ctx, _, end| {
        let left = end.saturating_duration_since(Instant::now());
        crate::plugins::verify_lines(&ctx.cfg, left)
    }),
];

fn verify(
    ctx: &Ctx,
    gs: &crate::guard::State,
    loaded: &Loaded,
    preset: &str,
    only: Option<String>,
) -> Outcome {
    let chosen: Vec<&Manifest> = loaded
        .modules
        .iter()
        .filter(|m| m.applies(&ctx.cfg.state, preset, std::env::consts::OS))
        .filter(|m| only.as_ref().is_none_or(|n| &m.name == n))
        .collect();
    let alone = |name: &str| {
        SECTIONS
            .iter()
            .any(|(under, _)| matches!(under, Under::Name(n) if *n == name))
    };
    if chosen.is_empty() && only.as_deref().is_some_and(|n| !alone(n)) {
        return fail(
            "verify",
            ExitCode::Usage,
            "unknown module, or it does not apply to this preset",
            Some("boldos status"),
        );
    }
    // A budget for the whole verify (docs/parts/guard.md): each module script gets what is left, at most
    // its own timeout; once the budget is spent the rest are red `skipped` lines, so a choked box still answers.
    let end = Instant::now() + ctx.cfg.verify_budget;
    let mut lines: Vec<VerifyLine> = Vec::new();
    let first_apply_due = modrun::first_apply_due(&ctx.cfg);
    for m in &chosen {
        let left = end.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(500) {
            lines.push(VerifyLine {
                module: m.name.clone(),
                check: "verify".to_string(),
                want: "run".to_string(),
                got: "skipped".to_string(),
                ok: false,
                detail: format!(
                    "the {} s verify budget was spent; run boldos verify --module {}",
                    ctx.cfg.verify_budget.as_secs(),
                    m.name
                ),
                ..Default::default()
            });
            continue;
        }
        let mut cfg = ctx.cfg.clone();
        cfg.script_timeout = cfg.script_timeout.min(left);
        // The one judging rule (`modrun::judged`), the same one update health and survive use.
        lines.extend(modrun::judged(&cfg, m, preset, first_apply_due));
    }
    for (under, section) in SECTIONS {
        let wanted = match under {
            Under::Whole => only.is_none(),
            Under::Name(n) | Under::Module(n) => only.as_deref().is_none_or(|o| o == *n),
        };
        if wanted {
            lines.extend(section(ctx, gs, end));
        }
    }
    crate::restart::allow_first_start(&ctx.cfg, &mut lines);
    if only.is_none() {
        let text: String = lines.iter().map(|l| format!("{}\n", l.emit())).collect();
        let dir = ctx.dir("verify");
        if let Err(e) = store::write_text_plain(&dir.join("last.jsonl"), &text, 0o644) {
            bold_proto::logeln!("bold-helperd: verify/last.jsonl not written: {e}");
        }
    }
    let red = lines.iter().any(VerifyLine::failed);
    let mut e = Envelope::new("verify", !red);
    e.checks = lines;
    let exit = if red {
        ExitCode::VerifyFailed
    } else {
        ExitCode::Ok
    };
    (exit, e).into()
}

/// The armed dead-men (at most one: an armed change holds the lock): `[{txn, class, deadline}]`.
fn armed(ctx: &Ctx) -> Value {
    let entries = std::fs::read_dir(ctx.dir("deadman"));
    arr(entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| store::read_json(&e.path().join("arm.json")))
        .map(|r| {
            let deadline = r.get("deadline_ms").and_then(Value::as_i64).unwrap_or(0);
            obj(vec![
                ("txn", s(&r.str_of("txn").unwrap_or_default())),
                ("class", s(&r.str_of("class").unwrap_or_default())),
                ("deadline", s(&fmt_ts(deadline))),
            ])
        })
        .collect())
}

// ── jobs ────────────────────────────────────────────────────────────────────────────────────────

fn job_doc(ctx: &Ctx, id: &str) -> Option<Value> {
    store::read_json(&store::file_of(&ctx.dir("jobs"), id))
}

/// The end of a job, into its record.
fn end_job(doc: &mut Value, exit: ExitCode, env: &Envelope) {
    doc.set("state", s("done"));
    doc.set("finished_ms", ni(now_ms()));
    doc.set("exit", json::n(exit.code()));
    doc.set("envelope", env.to_json());
}

/// How long a job record stays after its last write.
const JOB_KEEP: Duration = Duration::from_secs(30 * 86_400);

/// At start, before the first call and before any thread that makes a job: nothing runs, so a record that says `running`
/// is of a job that a restart cut. It ends here with an error; before 2026-12-24 nothing ended it, and `job.wait` said
/// "still running" for ever. A record older than `JOB_KEEP` goes.
pub fn settle_jobs(ctx: &Ctx) {
    for f in std::fs::read_dir(ctx.dir("jobs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = f.path();
        let age = f.metadata().and_then(|m| m.modified()).ok();
        if age.is_some_and(|t| t.elapsed().is_ok_and(|a| a > JOB_KEEP)) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let Some(mut doc) = store::read_json(&path) else {
            continue;
        };
        if doc.str_of("state").as_deref() != Some("running") {
            continue;
        }
        let mut e = Envelope::fail(
            &doc.str_of("verb").unwrap_or_default(),
            "helperd restarted before it recorded the end of this job: its result is not known",
            None,
        );
        e.suggestion = (doc.str_of("txn")).map(|t| format!("boldos events --txn {t}"));
        e.next = vec!["boldos verify".to_string()];
        e.job = doc.str_of("id");
        end_job(&mut doc, ExitCode::Internal, &e);
        if let Err(e) = store::write_json(&path, &doc, 0o600) {
            bold_proto::logeln!("bold-helperd: {} not ended: {e}", path.display());
        }
    }
}

fn job_show(ctx: &Ctx, id: &str) -> Outcome {
    let Some(doc) = job_doc(ctx, id) else {
        return fail("job", ExitCode::Usage, "unknown job id", None);
    };
    let mut e = Envelope::new("job", true);
    e.job = Some(id.to_string());
    e.data = Some(doc);
    Outcome::from((ExitCode::Ok, e))
}

/// Wait for a job to finish, then answer with the job's own exit code and envelope, so `boldos job wait J`
/// exits as the change did. A job still running at the timeout answers exit 5 (the lock is still held).
fn job_wait(ctx: &Ctx, id: &str, timeout_s: i64) -> Outcome {
    let deadline = Instant::now() + Duration::from_secs(timeout_s.max(1) as u64);
    loop {
        let Some(doc) = job_doc(ctx, id) else {
            return fail("job.wait", ExitCode::Usage, "unknown job id", None);
        };
        if doc.str_of("state").as_deref() == Some("done") {
            let exit = doc
                .get("exit")
                .and_then(Value::as_i64)
                .and_then(ExitCode::from_code);
            let env = doc.field("envelope").map(Envelope::from_json);
            return match (exit, env) {
                (Some(c), Some(Ok(e))) => Outcome::from((c, e)),
                _ => fail(
                    "job.wait",
                    ExitCode::Internal,
                    "the job record is damaged",
                    None,
                ),
            };
        }
        if Instant::now() >= deadline {
            return fail(
                "job.wait",
                ExitCode::StateConflict,
                &format!("job {id} is still running after {timeout_s}s"),
                Some(&format!("boldos job wait {id}")),
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use std::path::{Path, PathBuf};

    fn ctx(tag: &str) -> (Ctx, PathBuf) {
        let root = std::env::temp_dir().join(format!("bhd{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        (Ctx::open(cfg).unwrap(), root)
    }

    /// Each verb of the table has an arm in `route` (the vault's verbs: in `vault::handle`), except the ones the CLI answers
    /// itself (`Surfaces::local`), which have none. Without it a new verb would reach the last arm only after it had
    /// spent its approval. The arms are read from the two files, so there is no second list to keep.
    #[test]
    fn every_verb_is_built_or_cli_local() {
        // An arm starts at eight spaces: `"a" | "b" => ...`, `"a" if ...`, or one name a line.
        fn arms(file: &'static str, start: &str, end: &str) -> Vec<&'static str> {
            let (_, rest) = file.split_once(start).unwrap();
            let (body, _) = rest.split_once(end).unwrap();
            body.lines()
                .filter_map(|l| l.strip_prefix("        "))
                .filter(|l| l.starts_with('"') || l.starts_with("| \""))
                .flat_map(|l| l.split("=>").next().unwrap_or_default().split(" | "))
                .filter_map(|n| n.split('"').nth(1))
                .collect()
        }
        let route = arms(
            include_str!("dispatch.rs"),
            "let mut o = match verb.name {\n",
            "\n        _ => fail(",
        );
        let vault = arms(
            include_str!("vault.rs"),
            "pub fn handle(",
            "\n        _ => refuse(",
        );
        for v in verb::VERBS {
            let here = if crate::vault::answers(v.name) {
                &vault
            } else {
                &route
            };
            assert!(
                here.contains(&v.name) != v.surfaces.local,
                "{}: an arm and cli-local must differ",
                v.name
            );
        }
        for a in route.iter().chain(&vault) {
            assert!(
                verb::VERBS.iter().any(|v| v.name == *a),
                "{a}: no such verb"
            );
        }
    }

    /// The rows that are on by default are in the first plan of each preset, and no plan holds one that is off: the
    /// shipped manifests, with verify scripts that say what the real ones say on a new Mac (info lines only).
    #[test]
    fn a_plan_holds_each_row_that_is_on_and_was_never_applied() {
        let (ctx, root) = ctx("rows");
        std::fs::create_dir(ctx.dir("plans")).unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let shipped = root.join("modules");
        let st = std::process::Command::new("/bin/sh")
            .arg(repo.join("scripts/modules-json.sh"))
            .arg(repo.join("modules"))
            .arg(&shipped)
            .status()
            .unwrap();
        assert!(st.success());
        let mut loaded = manifest::load_all(&shipped);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        loaded.modules.retain(|m| m.registry_fragment);
        for m in &loaded.modules {
            assert!(m.row_switch.is_some(), "{}: no row_switch", m.name);
            let line = VerifyLine::new(&m.name, "row", "info", "off", true, "").to_json();
            std::fs::write(
                m.script(Cmd::Verify).unwrap(),
                format!("#!/bin/sh\necho '{}'\n", json::to_string(&line)),
            )
            .unwrap();
        }
        // A laptop is `portable` by default, so no Mac has `battery` here. `low-battery` is in the plan of each laptop.
        let laptop = manifest::host_chassis() == "laptop";
        let want = |rows: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
            v.extend(laptop.then(|| "low-battery".to_string()));
            v.sort();
            v
        };
        let planned = |preset: &str| -> Vec<String> {
            let o = make_plan(&ctx, &loaded, preset, None);
            let data = o.env.data.unwrap();
            data.items("modules")
                .filter(|m| m.items("changes").count() > 0)
                .filter_map(|m| m.str_of("name"))
                .collect()
        };
        assert_eq!(planned("server"), want(&["cpu", "energy"]));
        assert_eq!(planned("shared"), want(&["cpu", "energy"]));
        assert_eq!(
            planned("personal"),
            want(&["cpu"]),
            "energy.measure is off there"
        );
        std::fs::write(
            ctx.cfg.state.join("decisions.json"),
            r#"{"v":1,"preset":"server","prefs":{"cpu.ledger":"off","tcc.watch":"on"}}"#,
        )
        .unwrap();
        assert_eq!(planned("server"), want(&["energy", "tcc"]));
        std::fs::create_dir_all(ctx.cfg.state.join("receipts")).unwrap();
        for m in ["energy", "low-battery", "tcc"] {
            let f = ctx.cfg.state.join(format!("receipts/module-{m}.json"));
            std::fs::write(f, "{}").unwrap();
        }
        assert_eq!(
            planned("server"),
            [""; 0],
            "applied once: not planned again"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A long app job holds its own app's lock: another change to that app answers exit 5, a change to
    /// any other app, and the single-flight lock itself, stay free.
    #[test]
    fn a_pull_holds_the_app_lock_not_the_global_one() {
        let (ctx, root) = ctx("pull");
        let held = ctx.try_app_lock("ollama", "t1", "model.pull").unwrap();
        assert!(ctx.holder().is_none(), "the global lock must stay free");
        // app.remove of the same app is refused with exit 5 and names the pull
        let r = job(&ctx, "app.remove", Scope::Global(Some("ollama")), |_| {
            panic!("the body must not run")
        });
        assert_eq!(r.exit, ExitCode::StateConflict);
        // another app and a second pull of the same app
        let ok = job(&ctx, "app.remove", Scope::Global(Some("other")), |_| {
            (ExitCode::Ok, Envelope::new("app.remove", true))
        });
        assert_eq!(ok.exit, ExitCode::Ok);
        let again = job(&ctx, "model.pull", Scope::App("ollama"), |_| panic!("no"));
        assert_eq!(again.exit, ExitCode::StateConflict);
        // a global change in flight does not block a pull
        let g = ctx.try_lock("t2", "apply").unwrap();
        drop(held);
        let pulled = job(&ctx, "model.pull", Scope::App("ollama"), |_| {
            (ExitCode::Ok, Envelope::new("model.pull", true))
        });
        assert_eq!(pulled.exit, ExitCode::Ok);
        drop(g);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Round-2 #23 (2026-12-14): app.start and app.stop of one app exclude each other. A stop holds the app's lock
    /// (as it does while it runs): a start of that app answers exit 5 and does not run; a start of another app runs.
    #[test]
    fn a_start_waits_for_a_stop_of_the_same_app() {
        let (ctx, root) = ctx("startstop");
        let stop = ctx.try_app_lock("demo", "t1", "app.stop").unwrap();
        let r = job(
            &ctx,
            "app.start",
            start_stop_scope("app.start", "demo"),
            |_| panic!("the start must not run while the stop holds the app"),
        );
        assert_eq!(r.exit, ExitCode::StateConflict);
        // Negative control: another app starts.
        let ok = job(
            &ctx,
            "app.start",
            start_stop_scope("app.start", "other"),
            |_| (ExitCode::Ok, Envelope::new("app.start", true)),
        );
        assert_eq!(ok.exit, ExitCode::Ok);
        drop(stop);
        // And a stop of an app whose start is running (the start holds the global and the app lock) is refused.
        let g = ctx.try_lock("t2", "app.start").unwrap();
        let a = ctx.try_app_lock("demo", "t2", "app.start").unwrap();
        let r = job(
            &ctx,
            "app.stop",
            start_stop_scope("app.stop", "demo"),
            |_| panic!("the stop must not run while the start holds the app"),
        );
        assert_eq!(r.exit, ExitCode::StateConflict);
        drop((g, a));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A result line that cannot be written makes the answer exit 70. The event is then the call's record: it says the
    /// same exit in every field, and it has the change's transaction id.
    #[test]
    fn the_event_of_a_call_with_no_audit_line_agrees_with_its_answer() {
        let root = std::env::temp_dir().join(format!("bhd{}-noaudit", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        // A write to it cannot be synced, so every synced audit line fails.
        std::os::unix::fs::symlink("/dev/null", root.join("state/audit.jsonl")).unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        let ctx = Ctx::open(cfg).unwrap();
        let r = handle_auto(&ctx, "app.stop", obj(vec![("app", s("nope"))]));
        assert_eq!(r.exit, ExitCode::Internal);
        let why = r.envelope.error.unwrap_or_default();
        let (_, txn) = why.split_once("(the change ran: ").expect(&why);
        let events: Vec<Value> = std::fs::read_dir(root.join("state/events/helperd"))
            .unwrap()
            .flatten()
            .flat_map(|e| {
                let t = std::fs::read_to_string(e.path()).unwrap();
                t.lines()
                    .filter_map(|l| json::parse(l).ok())
                    .collect::<Vec<_>>()
            })
            .collect();
        let e = events
            .iter()
            .find(|e| e.str_of("id").as_deref() == Some("verb.call"))
            .unwrap();
        assert_eq!(e.str_of("msg").as_deref(), Some("app.stop -> error"));
        let data = e.get("data").unwrap();
        assert_eq!(data.str_of("result").as_deref(), Some("error"));
        assert_eq!(e.str_of("txn").as_deref(), txn.strip_suffix(')'));
        let _ = std::fs::remove_dir_all(root);
    }
}
