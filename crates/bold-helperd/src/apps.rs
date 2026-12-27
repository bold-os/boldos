//! Catalogue apps (`docs/history/architecture-v0.1.md` section 9, wire in `docs/contract.md` "Apps"): the verbs
//! `app`, `app.install`, `app.start`, `app.stop`, `app.remove` and `model.pull`. What they share is below them: the
//! app's files (`appfiles.rs`, `appdirs.rs`), its LaunchAgent (`appagent.rs`), its trees' supervisors (`apptree.rs`),
//! the undo list (`appundo.rs`) and the verify lines (`applines.rs`).
//!
//! An install is: the component (`component.rs`), the data dirs (owned `_boldsvc`), the registry fragment
//! `registry.d/app-<id>.json` with the placeholders filled in, `regen::regen`, a supervisor `start` of each
//! row (the verify after), the session agent's plist, then `receipts/app-<id>.json` and `config/desired.json`.
//! Each step that made something pushes its undo; any failure runs the undos newest first, so a failed install
//! leaves what was there before.
//!
//! **A package app** (`app.package`, `bold_proto::package`) gets its rows from the manifest its pkg ships. The pkg
//! is checked and expanded by `component.rs`; in the work dir, before anything is placed, helperd reads the manifest
//! (`<payload>/<package.manifest>`, no link, at most 256 KiB), checks it against the grant (`package::parse_manifest`,
//! a refusal is exit 4, check `manifest`) and checks its `needs` against the Mac (`memory_gb` against RAM, `disk_gb`
//! against free space on the data volume, `admit::readings`; more than the Mac has is exit 5, check `needs`). The
//! rows are `Manifest::registry_rows(payload)`, then the usual steps. The receipt keeps the manifest's row ids,
//! priority, VM reserve, settings and privacy needs; every verb that acts on an installed app's rows reads them from
//! the receipt (`installed_rows`), not from the catalogue.
//!
//! **A package's session row** (`needs.session: "aqua"`, `pkgsession.rs`) is not a registry row: it is the app's
//! LaunchAgent (the session agent's plist and label), and its data dirs (`needs.session_data`) belong to the owner.
//! The receipt keeps it as `session_row` and `session_data`; every verb below that acts on the session agent acts on
//! it too (`has_agent`).

use crate::appagent::{
    agent_bootout, agent_label, agent_launchctl, agent_load, plist_path, render_agent_plist,
    write_agent,
};
use crate::appcatalog::Catalog;
use crate::appdirs::data_dir;
use crate::appfiles::{
    desired, installed_ids, installed_rows, installed_version, load_desired, receipt, receipt_path,
    row_ids, set_desired, set_stopped, stopped_path,
};
use crate::applines::{agent_line, declined_by_preset, lines_for};
use crate::applookup::{catalogue_or_fail, fail, installed_app, load, unknown};
use crate::apptree::{children_with, fragment_path, sup_children, sup_row, sup_row_sent};
use crate::appundo::{
    after_receipts_change, as_app_user, await_retired, internal, mkdir_as_rows, remove_data,
    set_outcome, undo_left, StepErr, Undo, Undos,
};
use crate::component::{self, Failed};
use crate::deadman::sh_quote;
use crate::pkgsession::has_agent;
use crate::rowsandbox::program_roots;
use crate::store::{self, ni};
use crate::tree::Budget;
use crate::{expose, pkgneeds, pkgsession, registry, Config, Ctx};
use bold_proto::catalog::{self, App, Component, SessionAgent, Vars};
use bold_proto::envelope::{AskUser, AskWhere};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::package::{self, Manifest};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{ident, Envelope, ExitCode, VerifyLine};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const PULL_TIMEOUT: Duration = Duration::from_secs(4 * 3600);
/// The one app `model.pull` serves in v0.1.
pub const PULL_APP: &str = "ollama";

pub(crate) fn vars(cfg: &Config, app: &App, comp_dir: Option<&Path>) -> Vars {
    let component = match (&app.bundled, comp_dir) {
        (Some(b), _) => Some(cfg.boldos_root.join("current/libexec").join(b)),
        (None, Some(d)) => Some(d.to_path_buf()),
        (None, None) => None,
    };
    Vars {
        component: component.map(|p| p.to_string_lossy().into_owned()),
        data: data_dir(cfg, &app.id).to_string_lossy().into_owned(),
        bin: cfg.boldos_root.join("bin").to_string_lossy().into_owned(),
    }
}

// ── verbs ──────────────────────────────────────────────────────────────────────────────────────

/// The vault secret that the app's private download needs and does not have.
fn missing_secret<'a>(cfg: &Config, cat: &'a Catalog, app: &App) -> Option<&'a str> {
    let secret = cat.comp(app)?.auth.as_deref()?;
    crate::vault::value_of(&cfg.state, secret)
        .is_none()
        .then_some(secret)
}

/// Is the app's bundled program in this release? True for an app that has none.
fn in_release(cfg: &Config, app: &App) -> bool {
    let Some(dir) = &app.bundled else { return true };
    cfg.boldos_root.join("current/libexec").join(dir).is_dir()
}

/// Why an app cannot run on this kind of Mac, in words for a person, or None (docs/parts/intel.md).
fn wrong_mac(app: &App, intel: bool) -> Option<String> {
    (intel && app.apple_silicon).then(|| {
        format!(
            "{} does not run on this Mac: it needs a Mac with Apple silicon, and this one has an Intel processor",
            app.name
        )
    })
}
const INTEL: bool = cfg!(target_arch = "x86_64");

pub fn list(cfg: &Config) -> (ExitCode, Envelope) {
    let cat = match catalogue_or_fail(cfg, "app") {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let items = cat
        .apps
        .iter()
        .map(|a| {
            let secret = missing_secret(cfg, &cat, a);
            let mut o = obj(vec![
                ("id", s(&a.id)),
                ("name", s(&a.name)),
                ("summary", s(&a.summary)),
                ("tier", s(&a.tier)),
                ("installed", b(receipt(cfg, &a.id).is_some())),
                // `true` is no promise: nothing is fetched here.
                (
                    "installable",
                    b(secret.is_none() && in_release(cfg, a) && wrong_mac(a, INTEL).is_none()),
                ),
                ("needs_secret", json::opt_s(&secret.map(str::to_string))),
                ("desired", json::opt_s(&desired(cfg, &a.id))),
                ("session_agent", b(a.session_agent.is_some())),
            ]);
            if let Some(why) = wrong_mac(a, INTEL) {
                o.set("why_not", s(&why));
            }
            o
        })
        .collect();
    let mut e = Envelope::new("app", true);
    e.data = Some(obj(vec![("apps", arr(items))]));
    (ExitCode::Ok, e)
}

pub fn info(cfg: &Config, id: &str) -> (ExitCode, Envelope) {
    let cat = match catalogue_or_fail(cfg, "app") {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let Some(app) = cat.app(id) else {
        return unknown("app");
    };
    let mut data = obj(vec![
        ("app", app.to_json()),
        (
            "component",
            cat.comp(app).map_or(Value::Null, Component::to_json),
        ),
        ("installed", b(receipt(cfg, id).is_some())),
        ("receipt", receipt(cfg, id).unwrap_or(Value::Null)),
        ("desired", json::opt_s(&desired(cfg, id))),
    ]);
    if let (Some(sa), true) = (&app.session_agent, receipt(cfg, id).is_some()) {
        data.set("session_agent", s(&agent_line(cfg, app, sa).got));
    }
    if let Some((row, _)) = receipt(cfg, id).and_then(|r| pkgsession::row_of(&r)) {
        data.set("session_row", s(&pkgsession::row_line(cfg, id, &row).got));
    }
    let mut e = Envelope::new("app", true);
    e.data = Some(data);
    (ExitCode::Ok, e)
}

/// Make `${data}` and each declared dir as the user the app's rows run as (`/bin/mkdir -p -m 0750`), but the dirs in `skip` (a package's
/// session data: `pkgsession::make` and `own` make them the owner's). Returns the dirs this call made.
pub(crate) fn make_data(cfg: &Config, app: &App, skip: &[String]) -> Result<Vec<PathBuf>, String> {
    let top = data_dir(cfg, &app.id);
    let mut want = vec![top.clone()];
    want.extend(
        app.data
            .iter()
            .filter(|d| !skip.contains(d))
            .map(|d| top.join(d)),
    );
    // `symlink_metadata`: a link `_boldsvc` left in place of a dir is not a dir.
    let missing: Vec<PathBuf> = want
        .into_iter()
        .filter(|d| !fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()))
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    mkdir_as_rows(cfg, &app.id, &missing)?;
    // Keep only the outermost dirs this call made: removing them removes the rest.
    let all = missing.clone();
    Ok(missing
        .into_iter()
        .filter(|d| !all.iter().any(|o| o != d && d.starts_with(o)))
        .collect())
}

/// `app.install` inside a job: see the module comment for the steps. Any failure runs the undos.
/// Who is behind an app call that may need a person: an install of an app that may run a row in the owner's session,
/// an upgrade that asks for more. `Behind::default()` is no person (an agent, helperd's own call, a `needs.set`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Behind<'a> {
    /// A person: root at a terminal, a spent approval or the passphrase.
    pub person: bool,
    /// The person is a spent approval: it covers only what it named (`approved`), and nothing when it named none.
    pub spent: bool,
    /// What the spent approval named. The call goes on only for that artifact and those asks.
    pub approved: Option<&'a crate::appjournal::Binding>,
    /// Who decided, for the receipt: `person`, or `delegate <name>`.
    pub by: &'a str,
}

impl Behind<'_> {
    /// Does this cover `want`? A person, and when it is a spent approval, the approval named exactly `want`: a spent
    /// approval that named nothing (its binding could not be read) covers nothing.
    pub fn covers(&self, want: &crate::appjournal::Binding) -> bool {
        self.person && (!self.spent || self.approved == Some(want))
    }
}

/// The owner-session permission of an install (`pkgsession::ASK`): the app's grant lets its package run a row in
/// the owner's login session (`session: true`), and it is not installed. The binding names the pin's version and
/// SHA-256, so the approval covers that artifact only. None for any other app, or when it is installed.
pub fn install_binding(
    cfg: &Config,
    cat: &Catalog,
    id: &str,
) -> Option<crate::appjournal::Binding> {
    let app = cat.app(id)?;
    let grant = &app.package.as_ref()?.grant;
    if !grant.session || receipt(cfg, id).is_some() {
        return None;
    }
    let c = cat.comp(app)?;
    Some(crate::appjournal::Binding {
        to: c.version.clone(),
        sha256: c.sha256.clone(),
        asks_more: vec![pkgsession::ASK.to_string()],
    })
}

/// Does an `app.install` of `id` need a person (dispatch raises it to tier 2)? When `install_binding` has one.
pub fn install_rises(cfg: &Config, id: &str) -> bool {
    load(cfg).is_ok_and(|cat| install_binding(cfg, &cat, id).is_some())
}

pub fn install(ctx: &Ctx, id: &str, txn: &str, behind: Behind) -> (ExitCode, Envelope) {
    let verb = "app.install";
    let cfg = &ctx.cfg;
    if let Some(why) = load(cfg)
        .ok()
        .and_then(|c| c.app(id).and_then(|a| wrong_mac(a, INTEL)))
    {
        return fail(verb, ExitCode::RefusedByPolicy, &why, None);
    }
    // A channel component: a fresh check first, so the install takes the channel's offer (`channel.rs`).
    let channel = crate::channel::check(ctx, id);
    let cat = match catalogue_or_fail(cfg, verb) {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let Some(app) = cat.app(id) else {
        return unknown(verb);
    };
    // An install that a crash cut off: its undo runs first (the change lock is held), so this one begins clean. What
    // that undo could not finish is the first part of this one's list: tried again if this install fails too.
    let journal = crate::appjournal::install_journal_path(cfg, id);
    let mut left = Vec::new();
    if journal.exists() {
        let _ = crate::apprecover::recover_one(ctx, &journal);
        left = store::read_json(&journal)
            .and_then(|d| Undos::from_journal(&d))
            .map(Undos::into_list)
            .unwrap_or_default();
    }
    if receipt(cfg, id).is_some() {
        let mut e = Envelope::new(verb, true);
        // The catalogue pins another version than the installed one: an install does not move it, an upgrade does.
        let have = installed_version(cfg, id);
        if let (Some(c), Some(have)) = (cat.comp(app), &have) {
            if &c.version != have {
                e.data = Some(obj(vec![
                    ("app", s(id)),
                    ("state", s("upgrade_available")),
                    ("installed", s(have)),
                    ("pin", s(&c.version)),
                ]));
                e.suggestion = Some(format!(
                    "{id} is installed at {have}; the catalogue pins {}: boldos app upgrade {id}",
                    c.version
                ));
                e.next = vec![format!("boldos app upgrade {id}")];
                return (ExitCode::Ok, e);
            }
        }
        e.data = Some(obj(vec![("app", s(id)), ("state", s("already_installed"))]));
        e.next = vec!["boldos verify apps".to_string()];
        return (ExitCode::Ok, e);
    }
    // A failed check is not "nothing newer": the pin can be old, and nobody would know that it was taken instead.
    if let Some(st) = channel.filter(|st| st.state == "blocked") {
        let reason = st.reason.unwrap_or("channel");
        let why = format!(
            "the channel check of {id} failed ({reason}): {}; nothing was installed",
            st.why
        );
        let (code, mut e) = fail(verb, ExitCode::RefusedByPolicy, &why, None);
        e.data = Some(obj(vec![
            ("app", s(id)),
            ("failed", s("channel")),
            ("reason", s(reason)),
        ]));
        e.next = vec![format!("sudo boldos app install {id}")];
        return (code, e);
    }
    // The owner-session permission is its own ask, before anything is downloaded: a person, for this very artifact.
    let session = install_binding(cfg, &cat, id);
    if let Some(want) = &session {
        if !behind.covers(want) {
            let mut e = Envelope::new(verb, false);
            e.error = Some(format!(
                "{id} {} (sha256 {}) asks for {}; a person must approve",
                want.to,
                crate::appjournal::short_sha(&want.sha256),
                pkgsession::ASK
            ));
            let mut data = obj(vec![("app", s(id)), ("stopped", b(false))]);
            for (k, v) in want.fields() {
                data.set(k, v);
            }
            e.data = Some(data);
            e.next = vec![format!("sudo boldos app install {id}")];
            return (ExitCode::NeedsHuman, e);
        }
    }
    let authorized = session
        .as_ref()
        .map(|w| pkgsession::authorization(behind.by, &w.to, &w.sha256));
    let mut undo = Undos::journaled(
        journal,
        obj(vec![
            ("v", ni(1)),
            ("kind", s("install")),
            ("app", s(id)),
            ("txn", s(txn)),
            ("boldos", s(crate::VERSION)),
            ("ts", s(&fmt_ts(now_ms()))),
            ("phase", s("steps")),
        ]),
    );
    left.into_iter().for_each(|u| undo.push(u));
    let mut manifest_problems = Vec::new();
    let mut no_secret = Vec::new();
    let steps = install_steps(
        ctx,
        &cat,
        app,
        (txn, authorized),
        &mut undo,
        (&mut manifest_problems, &mut no_secret),
    );
    match steps {
        Ok(data) => {
            undo.set_head(|h| h.set("phase", s("committed")));
            undo.close("", &[]);
            let mut e = Envelope::new(verb, true);
            e.changed = true;
            e.checks = lines_for(cfg, &cat, id, sup_children(cfg).as_deref());
            e.next = vec![format!("boldos app {id}")];
            if id == PULL_APP {
                e.next.push("boldos model pull <model>".to_string());
            }
            e.next
                .extend(request_next(&data, &crate::prefs::read(&cfg.state)));
            e.data = Some(data);
            after_receipts_change(cfg);
            (ExitCode::Ok, e)
        }
        Err((code, what, why)) => {
            let problems = undo_left(ctx, txn, &mut undo);
            undo.close(what, &problems);
            let refused = std::mem::take(&mut manifest_problems);
            // The undo may have removed a receipt written by this install.
            after_receipts_change(cfg);
            let (code, mut e) = fail(verb, code, &format!("{what} check failed: {why}"), None);
            let mut data = obj(vec![("app", s(id)), ("failed", s(what))]);
            set_outcome(&mut data, &problems);
            if !refused.is_empty() {
                data.set("problems", arr(refused.iter().map(|p| s(p)).collect()));
            }
            // A secret the vault does not hold yet: a person adds it at a terminal (the value never passes an agent),
            // then runs the install again. Nothing was placed.
            if let Some(first) = no_secret.first() {
                let why = format!(
                    "{id} needs the secret {first} in the BoldOS vault before it installs; add it, then run boldos app install {id} again"
                );
                ask_secrets(&mut e, &mut data, &no_secret, &why);
                e.next.push(format!("boldos app install {id}"));
            }
            e.data = Some(data);
            (code, e)
        }
    }
}

/// Ask a person for the secrets that the vault lacks: the first in `ask_user`, the others in `next`.
pub(crate) fn ask_secrets(e: &mut Envelope, data: &mut Value, missing: &[String], why: &str) {
    data.set("missing", arr(missing.iter().map(|v| s(v)).collect()));
    let mut add = missing.iter().map(|v| format!("boldos secret add {v}"));
    e.ask_user = add
        .next()
        .map(|run| AskUser::new(why, &run, AskWhere::OwnTerminal));
    e.next = add.collect();
}

/// The `next` steps of a package app's requests: `boldos setup` for host settings, System Settings for each
/// privacy grant.
/// The next steps for an app's requests. A setting the preset declines (`declined_by_preset`) adds no `boldos setup`
/// step: setup would not apply it.
pub(crate) fn request_next(data: &Value, decisions: &Value) -> Vec<String> {
    let list = |k: &str| {
        data.field(k)
            .and_then(Value::as_arr)
            .cloned()
            .unwrap_or_default()
    };
    let mut next = Vec::new();
    let applies = |st: &Value| {
        st.str_of("module")
            .is_none_or(|m| !declined_by_preset(decisions, &m))
    };
    if list("settings").iter().any(applies) {
        next.push("boldos setup (applies the host settings the app asked for)".to_string());
    }
    for tc in list("tcc") {
        next.push(format!(
            "System Settings > Privacy & Security: allow {} for {}",
            tc.str_of("service").unwrap_or_default(),
            tc.str_of("row").unwrap_or_default()
        ));
    }
    next
}

/// The most a manifest may hold.
pub(crate) const MANIFEST_MAX: u64 = 256 << 10;
const GIB: u64 = 1 << 30;

/// Read and check a package's manifest at `<tree>/<payload>/<manifest>`: Err is a refusal (check `manifest`), with
/// every problem in `problems`. Its text comes with it.
fn read_manifest(
    app: &App,
    tree: &Path,
    payload: &str,
    problems: &mut Vec<String>,
) -> Result<(Manifest, String), Failed> {
    let pk = app.package.as_ref().ok_or(Failed {
        check: "manifest",
        why: "not a package app".into(),
    })?;
    let path = tree.join(payload).join(&pk.manifest);
    let text = component::read_small(&path, MANIFEST_MAX).map_err(|e| Failed {
        check: "manifest",
        why: e,
    })?;
    let m = package::parse_manifest(&text, app).map_err(|p| {
        *problems = p.clone();
        Failed {
            check: "manifest",
            why: format!("{} is refused: {}", pk.manifest, p.join("; ")),
        }
    })?;
    Ok((m, text))
}

/// The manifest's `needs` against this Mac: RAM, and free space on the data volume. A reading that fails refuses a
/// need above 0 (it cannot be shown to fit). Too little RAM has its own check, `memory`: it does not pass by itself, so an
/// automatic upgrade holds the version (`auto::holds`).
fn check_needs(cfg: &Config, m: &Manifest) -> Result<(), Failed> {
    let r = crate::admit::readings(cfg);
    let gb = |b: u64| b / GIB;
    let mut p = Vec::new();
    let mut check = "needs";
    let mem = m.needs.memory_gb.max(0) as u64;
    match r.ram {
        _ if mem == 0 => {}
        Some(ram) if mem * GIB <= ram => {}
        Some(ram) => {
            check = "memory";
            p.push(format!(
                "memory_gb {mem} is more than this Mac's {} GB of RAM",
                gb(ram)
            ));
        }
        None => p.push(format!("memory_gb {mem}: this Mac's RAM cannot be read")),
    }
    let disk = m.needs.disk_gb.max(0) as u64;
    match r.disk {
        _ if disk == 0 => {}
        Some((free, _)) if disk * GIB <= free => {}
        Some((free, _)) => p.push(format!(
            "disk_gb {disk} is more than the {} GB free on the data volume",
            gb(free)
        )),
        None => p.push(format!("disk_gb {disk}: the free space cannot be read")),
    }
    if p.is_empty() {
        Ok(())
    } else {
        Err(Failed {
            check,
            why: p.join("; "),
        })
    }
}

/// The checks of an unpacked package before it is placed: its manifest, its `needs` against this Mac, and its secrets
/// against the vault. `out`: the manifest's problems when it is refused, the secrets that the vault lacks.
pub(crate) fn check_package(
    cfg: &Config,
    app: &App,
    (tree, payload): (&Path, &str),
    out: (&mut Vec<String>, &mut Vec<String>),
) -> Result<(Manifest, String), Failed> {
    let (manifest_problems, no_secret) = out;
    let (m, text) = read_manifest(app, tree, payload, manifest_problems)?;
    check_needs(cfg, &m)?;
    *no_secret = pkgneeds::missing(cfg, &app.id, &m.needs.secrets);
    if !no_secret.is_empty() {
        return Err(Failed {
            check: "secrets",
            why: format!(
                "the vault has no {}: boldos secret add {}",
                no_secret.join(", "),
                no_secret[0]
            ),
        });
    }
    Ok((m, text))
}

/// The exit code of a failed check of a component.
pub(crate) fn component_exit(check: &str) -> ExitCode {
    match check {
        "download" | "install" | "receipt" | "unpack" => ExitCode::Internal,
        "needs" | "memory" => ExitCode::StateConflict,
        "secrets" => ExitCode::NeedsHuman,
        _ => ExitCode::RefusedByPolicy,
    }
}

/// The app's session agent with its placeholders filled. Its program must be under the roots of BoldOS.
pub(crate) fn resolved_agent(
    cfg: &Config,
    sa: &SessionAgent,
    vars: &Vars,
) -> Result<SessionAgent, StepErr> {
    let sa = sa
        .resolved(vars)
        .map_err(|e| (ExitCode::Internal, "placeholders", e))?;
    let run = sa.run.first();
    if !run.is_some_and(|r0| registry::run_root_ok(r0, &program_roots(cfg))) {
        return Err((
            ExitCode::RefusedByPolicy,
            "session_agent",
            "run[0] is not under /Library/BoldOS".to_string(),
        ));
    }
    Ok(sa)
}

/// `out`: the manifest's problems when it is refused, and the vault secrets it needs that the vault does not hold.
fn install_steps(
    ctx: &Ctx,
    cat: &Catalog,
    app: &App,
    (txn, authorized): (&str, Option<Value>),
    undo: &mut Undos,
    out: (&mut Vec<String>, &mut Vec<String>),
) -> Result<Value, StepErr> {
    let (manifest_problems, no_secret) = out;
    let cfg = &ctx.cfg;
    let id = app.id.as_str();

    // 1. The component (or the bundled dir). A package app's manifest and needs are checked in the work dir, before
    // the payload is placed.
    let mut comp_json = Value::Null;
    let mut manifest: Option<Manifest> = None;
    let mut payload_rel: Option<String> = None;
    let comp_dir = match (cat.comp(app), &app.bundled) {
        (Some(c), _) => {
            let mut check = |tree: &Path, payload: &str| -> Result<(), Failed> {
                let out = (&mut *manifest_problems, &mut *no_secret);
                manifest = Some(check_package(cfg, app, (tree, payload), out)?.0);
                Ok(())
            };
            let want = app.package.as_ref().map(|pk| component::PkgWant {
                pkg_id: &pk.pkg_id,
                manifest: &pk.manifest,
                check: &mut check,
            });
            let inst = component::install(cfg, c, txn, want).map_err(|Failed { check, why }| {
                (
                    component_exit(check),
                    check,
                    format!("component {}: {why}", c.name),
                )
            })?;
            payload_rel = inst.payload.clone();
            if inst.fresh {
                undo.push(Undo::Component(c.name.clone()));
            }
            comp_json = obj(vec![
                ("name", s(&c.name)),
                ("version", s(&c.version)),
                ("dir", s(&inst.dir.to_string_lossy())),
                ("fresh", b(inst.fresh)),
            ]);
            if let Some(p) = &inst.payload {
                comp_json.set("payload", s(p));
            }
            Some(inst.dir)
        }
        (None, Some(bd)) => {
            let d = cfg.boldos_root.join("current/libexec").join(bd);
            if !d.is_dir() {
                return Err(internal("bundled")(format!(
                    "{} is not in this release",
                    d.display()
                )));
            }
            None
        }
        (None, None) => None,
    };
    let vars = vars(cfg, app, comp_dir.as_deref());
    if app.package.is_some() && (manifest.is_none() || payload_rel.is_none()) {
        return Err((
            ExitCode::Internal,
            "manifest",
            "the package's manifest was not read".to_string(),
        ));
    }
    // A package app's rows: the manifest's, with `${package}` as the placed payload. Its session row is apart.
    let (catalog_rows, row_list) = match (&manifest, &payload_rel) {
        (Some(m), Some(p)) => (
            m.registry_rows(p)
                .map_err(|e| (ExitCode::RefusedByPolicy, "manifest", e))?,
            m.row_ids(),
        ),
        _ => (app.rows.clone(), row_ids(app)),
    };
    let session_row = match (&manifest, &payload_rel) {
        (Some(m), Some(p)) => m
            .session_row(p)
            .map_err(|e| (ExitCode::RefusedByPolicy, "manifest", e))?
            .map(|r| catalog::resolve(&r, &vars))
            .transpose()
            .map_err(|e| (ExitCode::Internal, "placeholders", e))?,
        _ => None,
    };

    // 1b. The app's own user, from the pool (`pool.rs`): taken after the component checks, so a refused download
    // makes no user. The rows still run as `_boldsvc` and the data dirs stay its: a pool user owns no process yet, so
    // a take that fails (dscl refused, a bad receipt) is a note on the install, and the receipt names no user.
    let (user, made, user_note) = match crate::pool::take(cfg, id, txn) {
        Ok((u, made)) => {
            undo.push(Undo::PoolUser(id.to_string(), u.clone()));
            (Some(u), made, None)
        }
        Err(e) => {
            bold_proto::logeln!("bold-helperd: {id}: no app user taken: {e}");
            (
                None,
                false,
                Some(format!(
                    "no app user was taken ({e}); the rows run as _boldsvc as before"
                )),
            )
        }
    };
    let user_json = user
        .as_ref()
        .map_or(Value::Null, crate::pool::User::to_json);

    // 2. Data dirs, owned _boldsvc; a package's session data dirs are the owner's, with an ACL entry for _boldsvc.
    let session_dirs: Vec<String> = manifest
        .as_ref()
        .map(|m| m.needs.session_data.clone())
        .unwrap_or_default();
    for d in make_data(cfg, app, &session_dirs).map_err(internal("data"))? {
        undo.push(Undo::RemoveData(d));
    }
    for dir in &session_dirs {
        if pkgsession::make(cfg, id, dir).map_err(internal("session_data"))? {
            undo.push(Undo::SessionDir(id.to_string(), dir.clone()));
        }
        pkgsession::own(cfg, id, dir).map_err(internal("session_data"))?;
    }

    // 2b. A package app's install needs: its backup exclusions, its secrets, its guest network.
    let mut needs_fields = Vec::new();
    if let Some(m) = &manifest {
        let mut excluded = Vec::new();
        for dir in &m.needs.backup_exclude {
            let e = pkgneeds::exclude(ctx, id, dir, txn).map_err(internal("backup_exclude"))?;
            undo.push(Undo::Exclusion(id.to_string(), dir.clone()));
            excluded.push(e);
        }
        let mut fps = Vec::new();
        for r in &m.needs.secrets {
            let vault_name = r.vault(id);
            undo.push(Undo::Secret(id.to_string(), r.name.clone()));
            let fp = pkgneeds::deliver_vault(cfg, id, &r.name, &vault_name).ok_or_else(|| {
                (
                    ExitCode::StateConflict,
                    "secrets",
                    format!("the vault no longer has {vault_name}"),
                )
            })?;
            fps.push(fp.map_err(internal("secrets"))?);
        }
        if let Some(net) = &m.needs.vm_net {
            undo.push(Undo::VmNet);
            pkgneeds::sync(cfg, Some((id, &net.host_ports))).map_err(internal("vm_net"))?;
        }
        needs_fields = pkgneeds::receipt_fields(id, m, &excluded, &fps);
    }

    // 3. The row profiles (`sandbox.rs`), the registry fragment, then regen and reload.
    let mut rows: Vec<Value> = catalog_rows
        .iter()
        .map(|r| catalog::resolve(r, &vars))
        .collect::<Result<_, _>>()
        .map_err(|e| (ExitCode::Internal, "placeholders", e))?;
    let pkg_root = match (&vars.component, &payload_rel) {
        (Some(c), Some(p)) if app.package.is_some() => Some(Path::new(c).join(p)),
        _ => None,
    };
    let sandbox = crate::sandbox::wrap_rows(cfg, cat, app, &mut rows, pkg_root.as_deref(), undo)?;
    let frag = fragment_path(cfg, id);
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(frag.parent().unwrap_or(&frag))
        .map_err(|e| internal("registry")(e.to_string()))?;
    let doc = obj(vec![("format", ni(1)), ("rows", arr(rows))]);
    undo.push(Undo::Regen);
    undo.push(Undo::Remove(frag.clone()));
    // Not without the journal: a crash from here on must leave the undo list behind.
    undo.check("journal")?;
    store::write_json(&frag, &doc, 0o644).map_err(|e| internal("registry")(e.to_string()))?;
    let regen = crate::apptree::regen_for(ctx, Some(txn), id, Budget::for_verb(Some("reload")))
        .map_err(|p| (ExitCode::Internal, "registry", p.join("; ")))?;
    regen
        .reload
        .map_err(|e| (ExitCode::Internal, "registry", e))?;

    // 4. Start each row through the supervisor: the verify after (it waits for the row's ready probe).
    for row in &row_list {
        sup_row(cfg, "start", row).map_err(|e| (ExitCode::VerifyFailed, "start", e))?;
    }

    crate::appjournal::test_die(cfg, id, "started");

    // 5. The owner-session agent.
    let mut agent_json = Value::Null;
    if let Some(sa) = &app.session_agent {
        let sa = resolved_agent(cfg, sa, &vars)?;
        let Some(owner) = cfg.owner_uid else {
            return Err((
                ExitCode::Internal,
                "session_agent",
                "no --owner-uid: the agent cannot be bound to the owner".to_string(),
            ));
        };
        let text = render_agent_plist(&agent_label(id), owner, &stopped_path(cfg, id), &sa);
        undo.push(Undo::Agent(id.to_string()));
        write_agent(cfg, id, &text).map_err(|e| internal("session_agent")(e))?;
        let loaded = agent_launchctl(cfg, id, "bootstrap");
        agent_json = obj(vec![
            ("label", s(&agent_label(id))),
            ("plist", s(&plist_path(cfg, id).to_string_lossy())),
            ("load", s(&loaded)),
        ]);
    }
    // 5b. A package's session row: the same LaunchAgent, from the row.
    if let Some(row) = &session_row {
        let Some(owner) = cfg.owner_uid else {
            return Err((
                ExitCode::Internal,
                "session_row",
                "no --owner-uid: the session row cannot be bound to the owner".to_string(),
            ));
        };
        let text = pkgsession::render(cfg, id, owner, row)
            .map_err(|e| (ExitCode::RefusedByPolicy, "session_row", e))?;
        let _ = set_stopped(cfg, id, false);
        undo.push(Undo::Agent(id.to_string()));
        write_agent(cfg, id, &text).map_err(|e| internal("session_row")(e))?;
        let loaded = agent_launchctl(cfg, id, "bootstrap");
        pkgsession::settle(cfg, id);
        agent_json = obj(vec![
            ("row", s(&row.str_of("id").unwrap_or_default())),
            ("label", s(&agent_label(id))),
            ("plist", s(&plist_path(cfg, id).to_string_lossy())),
            ("load", s(&loaded)),
        ]);
    }

    // 6. The receipt and the desired state.
    let mut r = obj(vec![
        ("v", ni(1)),
        ("kind", s("app")),
        ("id", s(id)),
        ("component", comp_json.clone()),
        ("bundled", json::opt_s(&app.bundled)),
        ("rows", arr(row_list.iter().map(|x| s(x)).collect())),
        ("data", s(&data_dir(cfg, id).to_string_lossy())),
        (
            "session_agent",
            app.session_agent
                .as_ref()
                .map_or(Value::Null, |_| s(&agent_label(id))),
        ),
        ("user", user_json.clone()),
        ("sandbox", sandbox.to_json()),
        ("txn", s(txn)),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
    ]);
    let requests = match (&manifest, &payload_rel) {
        (Some(m), Some(p)) => package_receipt(m, p),
        _ => Vec::new(),
    };
    if manifest.is_some() {
        needs_fields.extend(pkgsession::receipt_fields(
            cfg,
            id,
            session_row.as_ref(),
            &session_dirs,
            authorized,
        ));
    }
    for (k, v) in requests.iter().chain(&needs_fields) {
        r.set(k, v.clone());
    }
    fs::create_dir_all(cfg.state.join("receipts"))
        .map_err(|e| internal("receipt")(e.to_string()))?;
    undo.push(Undo::Remove(receipt_path(cfg, id)));
    store::write_json(&receipt_path(cfg, id), &r, 0o644)
        .map_err(|e| internal("receipt")(e.to_string()))?;
    // Again, now that a rotate finds the app by its receipt: one since step 2b is picked up. A secret that is not
    // there or not right is a red line below.
    pkgneeds::deliver_from_receipt(cfg, id, &r);
    // Damaged: nothing was changed, and its undo could not work either.
    load_desired(cfg).map_err(|e| internal("desired")(e.to_string()))?;
    undo.push(Undo::Desired(id.to_string(), desired(cfg, id)));
    set_desired(cfg, id, Some("started")).map_err(|e| internal("desired")(e.to_string()))?;
    crate::appjournal::test_die(cfg, id, "receipt");

    // 7. The verify lines must be green (a red line rolls the whole install back).
    let lines = lines_for(cfg, cat, id, sup_children(cfg).as_deref());
    if let Some(red) = lines.iter().find(|l| l.failed()) {
        return Err((
            ExitCode::VerifyFailed,
            "verify",
            format!(
                "{}: want {}, got {} ({})",
                red.check, red.want, red.got, red.detail
            ),
        ));
    }
    let mut out = obj(vec![
        ("app", s(id)),
        ("component", comp_json),
        ("rows", arr(row_list.iter().map(|x| s(x)).collect())),
        ("data", s(&data_dir(cfg, id).to_string_lossy())),
        ("session_agent", agent_json),
        ("registry_rows", ni(regen.rows as i64)),
        ("user", user_json),
        ("user_made", b(made)),
    ]);
    if let Some(n) = user_note {
        out.set("user_note", s(&n));
    }
    for (k, v) in requests.into_iter().chain(needs_fields) {
        out.set(k, v);
    }
    Ok(out)
}

/// A package app's receipt fields: `package` (version, priority, payload), `vm_reserve` (top level: helperd's VM
/// slot reservations are made from it), `settings` (each with the module that applies it) and `tcc`.
pub(crate) fn package_receipt(m: &Manifest, payload: &str) -> Vec<(&'static str, Value)> {
    let settings = m
        .settings
        .iter()
        .map(|r| {
            let module = bold_proto::grant::setting(&r.key).and_then(|st| st.module);
            obj(vec![
                ("key", s(&r.key)),
                ("want", s(&r.want)),
                ("why", s(&r.why)),
                ("module", module.map_or(Value::Null, s)),
            ])
        })
        .collect();
    let tcc = m
        .needs
        .tcc
        .iter()
        .map(|t| {
            obj(vec![
                ("service", s(&t.service)),
                ("row", s(&t.row)),
                ("why", s(&t.why)),
            ])
        })
        .collect();
    vec![
        (
            "package",
            obj(vec![
                ("version", s(&m.version)),
                ("priority", s(&m.priority)),
                ("payload", s(payload)),
            ]),
        ),
        ("vm_reserve", ni(m.needs.vm_reserve)),
        ("settings", arr(settings)),
        ("tcc", arr(tcc)),
    ]
}

/// `app.start` / `app.stop`: each row through the supervisor (as root), the session agent through
/// launchctl in the owner's session, and the desired state.
///
/// A start writes the desired state and removes the stopped marker first, and stops there when it cannot (it adds
/// load). A stop acts first and records after (round-2 review #12, 2026-12-14, as `dispatch::ACT_FIRST`): on a full
/// disk the `desired.json` write and the marker fail with ENOSPC, and before this the stop returned before any row was
/// stopped. A failed record is reported (`data.unrecorded`, and the answer is not exit 0), never a reason not to stop.
/// The `app.start` jobs an `app.stop` of the same app asked to give way, by txn (Opus round 3, O-R6, 2026-12-14).
static CANCELLED_STARTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn start_cancelled(txn: &str) -> bool {
    CANCELLED_STARTS
        .lock()
        .map(|v| v.iter().any(|t| t == txn))
        .unwrap_or(false)
}

/// An `app.stop` that finds an `app.start` of the same app holding the app's lock (Opus round 3, O-R6, 2026-12-14):
/// mark that start cancelled, record the stop for an open update switch, and stop the app's rows now. The start's
/// `bold-sup start` waits then end at once (the supervisor ends a start's wait when the row is stopped by request),
/// the start sees the mark, skips what is left and frees the lock; the stop then runs as usual under the lock.
/// Before, the stop answered exit 5 for as long as the start's probe waited (60 to 120 s).
pub fn preempt_start(ctx: &Ctx, id: &str, start_txn: &str, uid: u32) {
    if let Ok(mut v) = CANCELLED_STARTS.lock() {
        v.push(start_txn.to_string());
    }
    let cfg = &ctx.cfg;
    let Ok(cat) = catalogue_or_fail(cfg, "app.stop") else {
        return;
    };
    let Ok(app) = installed_app(cfg, &cat, "app.stop", id) else {
        return;
    };
    let rows = installed_rows(cfg, app);
    let _ = crate::layout::record_stop(ctx, "app.stop", &rows, uid);
    for row in rows {
        let _ = sup_row(cfg, "stop", &row);
    }
}

pub fn start_stop(ctx: &Ctx, id: &str, start: bool, uid: u32, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = if start { "app.start" } else { "app.stop" };
    let cat = match catalogue_or_fail(cfg, verb) {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let app = match installed_app(cfg, &cat, verb, id) {
        Ok(a) => a,
        Err(f) => return *f,
    };
    let state = if start { "started" } else { "stopped" };
    if start {
        if let Some(f) = crate::appjournal::refuse_open(cfg, verb, id) {
            return f;
        }
        if let Err(e) = set_desired(cfg, id, Some(state)) {
            return fail(
                verb,
                ExitCode::Internal,
                &format!("desired.json: {e}"),
                None,
            );
        }
        if has_agent(cfg, app) {
            if let Err(e) = set_stopped(cfg, id, false) {
                return fail(
                    verb,
                    ExitCode::Internal,
                    &format!("stopped marker: {e}"),
                    None,
                );
            }
        }
    }
    // A stop while an update switch is open: the app's rows are recorded as the person's intent before any
    // stop is sent (`layout::record_stop`), so health accepts them stopped.
    let soak = if start {
        None
    } else {
        crate::layout::record_stop(ctx, verb, &installed_rows(cfg, app), uid)
    };
    let mut problems = Vec::new();
    // A package app's secrets come from the vault again before its rows start (a rotate since is picked up).
    // Its session data dirs get their owner, mode and ACL entry again.
    if start && app.package.is_some() {
        if let Some(r) = receipt(cfg, id) {
            problems.extend(pkgsession::reapply(cfg, id, &r));
            problems.extend(pkgneeds::deliver_from_receipt(cfg, id, &r));
        }
    }
    for row in installed_rows(cfg, app) {
        if start && start_cancelled(txn) {
            break;
        }
        if let Err(e) = sup_row(cfg, if start { "start" } else { "stop" }, &row) {
            problems.push(e);
        }
    }
    if start && start_cancelled(txn) {
        if let Ok(mut v) = CANCELLED_STARTS.lock() {
            v.retain(|t| t != txn);
        }
        let mut e = Envelope::new(verb, false);
        e.changed = true;
        e.error = Some(format!(
            "app.start of {id} was cancelled by an app.stop of the same app"
        ));
        e.data = Some(obj(vec![
            ("app", s(id)),
            ("desired", s(state)),
            ("cancelled", b(true)),
        ]));
        return (ExitCode::StateConflict, e);
    }
    let agent = if !has_agent(cfg, app) {
        Value::Null
    } else if start {
        // The stop booted the agent out: load it again (fine when it is loaded), then start it. A bootstrap that
        // leaves it not loaded is a failed start.
        match agent_load(cfg, id) {
            Err(e) => {
                problems.push(e.clone());
                s(&e)
            }
            Ok(_) => {
                let how = agent_launchctl(cfg, id, "kickstart");
                if app.session_agent.is_none() {
                    pkgsession::settle(cfg, id);
                }
                s(&how)
            }
        }
    } else {
        // An agent that still runs is a failed stop, not a note (round-2 #22). A session row's bootout gives it its
        // stopGraceS (launchd's ExitTimeOut) before the kill.
        match agent_bootout(cfg, id) {
            Ok(how) => s(&how),
            Err(e) => {
                problems.push(e.clone());
                s(&e)
            }
        }
    };
    // The stop has acted: now its records. The marker keeps the agent down at the next login; `desired.json` says
    // what verify wants. Either one failing is reported, and the stop stays done.
    let mut unrecorded: Vec<String> = Vec::new();
    if !start {
        if let Err(e) = set_desired(cfg, id, Some(state)) {
            unrecorded.push(format!("desired.json: {e}"));
        }
        if has_agent(cfg, app) {
            if let Err(e) = set_stopped(cfg, id, true) {
                unrecorded.push(format!("stopped marker: {e}"));
            }
        }
        if !unrecorded.is_empty() {
            problems.push(format!(
                "stopped, but not recorded ({}): verify may want it up, and the session agent may start at the next login",
                unrecorded.join("; ")
            ));
        }
    }
    // The stop's verification reads with the stop's budget (round-7 review, Astra N2, 2026-12-14).
    let budget = if start { Budget::Short } else { Budget::Long };
    let lines = lines_for(cfg, &cat, id, children_with(cfg, budget).as_deref());
    let red = lines.iter().any(VerifyLine::failed);
    let mut e = Envelope::new(verb, problems.is_empty() && !red);
    e.changed = true;
    e.checks = lines;
    let mut data = vec![
        ("app", s(id)),
        ("desired", s(state)),
        ("session_agent", agent),
    ];
    if let Some(v) = soak {
        data.push(("soak", v));
    }
    if !unrecorded.is_empty() {
        data.push(("unrecorded", arr(unrecorded.iter().map(|u| s(u)).collect())));
    }
    e.data = Some(obj(data));
    if !problems.is_empty() {
        e.error = Some(problems.join("; "));
        return (ExitCode::VerifyFailed, e);
    }
    (
        if red {
            ExitCode::VerifyFailed
        } else {
            ExitCode::Ok
        },
        e,
    )
}

/// `app.remove` (Tier 2): stop the rows, drop the fragment and regen, remove the session agent, remove the
/// component when no other installed app names it and no process runs from it, and the data only with `purge`.
pub fn remove(ctx: &Ctx, id: &str, purge: bool, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = "app.remove";
    let cat = match catalogue_or_fail(cfg, verb) {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let app = match installed_app(cfg, &cat, verb, id) {
        Ok(a) => a,
        Err(f) => return *f,
    };
    // An open move: the receipt may say the main tree while the data is the pool user's, so a remove would not give it
    // back before it frees the user (`pool::free` gives it to root). The retries finish it first.
    if crate::appjournal::open_move(cfg, id) {
        if let Some(f) = crate::appjournal::refuse_open(cfg, verb, id) {
            return f;
        }
    }
    let mut notes: Vec<Value> = Vec::new();
    // The tailnet serve entry and its receipt go first: a removed app must not leave a published port.
    let lan = expose::on_lan(cfg, id);
    let had_exposure = !lan && expose::receipt_path(cfg, id).exists();
    if had_exposure {
        if let Some(stop) = expose_off_first(ctx, id, txn, &mut notes) {
            return stop;
        }
    }
    // The session agent next, before anything is deleted (review round 3, Astra #25, 2026-12-14): when it cannot be
    // confirmed gone (it still runs, or `launchctl print` failed), the remove stops here and keeps the rows, the
    // fragment, the plist, the component, the data and the receipt. Before, the error was a note, and the plist, the
    // data and the receipt were deleted beneath a running agent with exit 0.
    let mut agent_out = false;
    if has_agent(cfg, app) || plist_path(cfg, id).exists() {
        match agent_bootout(cfg, id) {
            Ok(how) => {
                agent_out = true;
                notes.push(s(&how));
            }
            Err(e) => {
                // The exposure went first, so a remove that stops here has already changed it: say so (2026-12-14
                // review r4, Astra #22: the answer read "nothing was removed" with the tailnet exposure gone).
                let (said, hint) = if had_exposure {
                    (
                        "the app stays installed, but its tailnet exposure was already turned off",
                        format!(
                            "boldos app remove --app {id} again, or boldos expose tailnet --app {id} to expose it again"
                        ),
                    )
                } else {
                    (
                        "nothing was removed",
                        format!("boldos app remove --app {id}"),
                    )
                };
                let mut f = fail(
                    verb,
                    ExitCode::VerifyFailed,
                    &format!("the session agent is not confirmed gone: {e}; {said}"),
                    Some(&hint),
                );
                // The envelope agrees with `data.exposure_changed` (round-5 review, Astra #15, 2026-12-14: it kept the
                // default `changed: false` after the exposure was turned off).
                f.1.changed = had_exposure;
                f.1.data = Some(obj(vec![
                    ("app", s(id)),
                    ("session_agent", s(&e)),
                    ("removed", b(false)),
                    ("exposure_changed", b(had_exposure)),
                    ("notes", arr(notes)),
                ]));
                return f;
            }
        }
    }
    // The supervisor must take every stop and the reload before the receipt goes or a purge runs (round-5 review,
    // Astra #6, 2026-12-14). A failed or refused call (no answer, P5's fail-closed `launchctl print`, exit 77) used to
    // be a note: the supervisor kept the live row from its in-memory registry, and the receipt and the data were
    // deleted beneath it with exit 0. A row the supervisor does not supervise is not running under it: not a failure.
    // That is read as a fact from `bold-sup status` before the stop (round-6 review, Opus B1, 2026-12-14): a row absent
    // from its children is stopped. Before, it was matched on the stop's error text ("is not a supervised child"),
    // and after a reload or a reboot dropped the row the stop answers "no such registry id" instead, so the retry of a
    // remove whose reload failed was refused forever. A status that does not answer leaves the stop to decide.
    // The read before the stops has the stop's budget (round-7 review, Astra N2, 2026-12-14).
    let children = children_with(cfg, Budget::Long);
    let mut stopped_any = false;
    for row in installed_rows(cfg, app) {
        if let Some(list) = &children {
            if !list
                .iter()
                .any(|c| c.str_of("id").as_deref() == Some(row.as_str()))
            {
                notes.push(s(&format!(
                    "stop {row}: not a child of the supervisor, so not running under it"
                )));
                continue;
            }
        }
        match sup_row_sent(cfg, "stop", &row, Budget::Long) {
            Ok(None) => stopped_any = true,
            Ok(Some(unsaved)) => {
                stopped_any = true;
                notes.push(s(&unsaved));
            }
            // A stop the supervisor recorded but did not finish changed the row (round-7 review, Astra N8): `changed`.
            Err((e, recorded)) => {
                return supervisor_refused(
                    id,
                    &format!("the supervisor did not take the stop: {e}"),
                    had_exposure || agent_out || stopped_any || recorded,
                    notes,
                )
            }
        }
    }
    let frag = fragment_path(cfg, id);
    // The profiles to remove, read before the fragment goes: also from the receipt and the rows, so a retry after a
    // failed reload (the fragment is already gone) still finds them.
    let profiles = crate::sandbox::inventory(
        cfg,
        store::read_json(&frag).as_ref(),
        receipt(cfg, id).as_ref(),
        &installed_rows(cfg, app),
    );
    // The rows are stopped and the app goes: an upgrade whose rollback did not finish has nothing left to put back. Its
    // journal goes before the first file does, or its next try would bring the removed app back.
    if let Err(e) = crate::appjournal::drop_journal(cfg, id) {
        return fail(
            verb,
            ExitCode::Internal,
            &format!("cannot remove the open upgrade journal: {e}; the app stays installed"),
            Some(&format!("boldos app remove --app {id}")),
        );
    }
    if frag.exists() {
        if let Err(e) = fs::remove_file(&frag) {
            return fail(
                verb,
                ExitCode::Internal,
                &format!("cannot remove the fragment: {e}"),
                None,
            );
        }
    }
    match crate::apptree::regen_for(ctx, Some(txn), id, Budget::for_verb(Some("reload"))) {
        Err(p) => {
            return fail(
                verb,
                ExitCode::Internal,
                &format!("registry: {}", p.join("; ")),
                None,
            )
        }
        Ok(r) => {
            if let Err(e) = r.reload {
                return supervisor_refused(
                    id,
                    &format!("the registry is written without the app, but the supervisor did not take the reload: {e}"),
                    true,
                    notes,
                );
            }
        }
    }
    // A LAN door is the rows themselves, so it closed with them (no restart on loopback first: a row that cannot start
    // there must not keep the app installed). The receipt goes before the app's own: a stale one would let `expose.off`
    // write the fragment of an app that is not there.
    if lan {
        if let Err(e) = fs::remove_file(expose::receipt_path(cfg, id)) {
            return fail(
                verb,
                ExitCode::Internal,
                &format!("cannot remove the LAN receipt: {e}; the rows are gone, and the receipt, the component and the data stay"),
                Some(&format!("boldos app remove --app {id} again")),
            );
        }
        notes.push(s("expose: the LAN exposure went with the rows"));
    }
    // The rows' profiles: the supervisor no longer has the rows, so nothing starts through them again.
    for n in crate::sandbox::remove_profiles(&profiles) {
        notes.push(s(&format!("a row profile was not removed: {n}")));
    }
    // A purge needs evidence that the rows' processes have exited (round-7 review, Astra N4, 2026-12-14). A row absent
    // from the supervisor's children was read as stopped, and the reload answers ok while a removed row's retirement is
    // still pending (it waits 3 s, then retries each tick): a service with a long grace (Ollama) could still be using
    // the data that the purge deleted. The supervisor moves a row's service dir aside only after its s6-supervise has
    // exited and its process group is reaped (`finish_retire`), so a service dir that is still there is a retirement
    // not finished: the remove stops before anything else is deleted, and a later remove finishes.
    // The app's tree, read while its receipt is still there (its rows have already left the tree's registry).
    let tree = crate::tree::Tree::of_app(cfg, id);
    let moved = tree == crate::tree::Tree::Apps;
    if purge || moved {
        let pending = await_retired(cfg, &installed_rows(cfg, app), tree);
        if !pending.is_empty() {
            return retire_pending(id, &pending, notes);
        }
    }
    // A moved app's data goes back to _boldsvc before anything is deleted: a purge runs as _boldsvc, kept data reads as an
    // unmoved app's does, and the pool user is freed only when nothing in the data is its own (the sweep of
    // `pool::free` gives that to root). A failure stops the remove here, and a later one goes on from it.
    if moved {
        let back = receipt(cfg, id)
            .ok_or_else(|| "no receipt".to_string())
            .and_then(|r| {
                let u = crate::pool::user_of(&r)?.ok_or("its receipt names no pool user")?;
                crate::appdata::back_to_svc(cfg, id, &u, &pkgsession::dirs_of(&r))
            });
        if let Err(e) = back {
            let mut f = fail(
                verb,
                ExitCode::VerifyFailed,
                &format!("{id}'s data did not go back from its own user: {e}; its rows are gone, and the receipt, the component and the data stay"),
                Some(&format!("boldos app remove --app {id} again")),
            );
            f.1.changed = true;
            f.1.data = Some(obj(vec![
                ("app", s(id)),
                ("removed", b(false)),
                ("notes", arr(notes)),
            ]));
            return f;
        }
    }
    if has_agent(cfg, app) || plist_path(cfg, id).exists() {
        let _ = fs::remove_file(plist_path(cfg, id));
        let _ = set_stopped(cfg, id, false);
    }
    let mut comp = Value::Null;
    if let Some(name) =
        receipt(cfg, id).and_then(|r| r.field("component").and_then(|c| c.str_of("name")))
    {
        let others = installed_ids(cfg).into_iter().filter(|o| o != id).any(|o| {
            receipt(cfg, &o)
                .and_then(|r| r.field("component").and_then(|c| c.str_of("name")))
                .as_deref()
                == Some(name.as_str())
        });
        let dir = component::root(cfg).join(&name);
        let busy = component::in_use(cfg, &dir);
        comp = match (others, busy) {
            (true, _) => s("kept: another app uses it"),
            (_, Ok(true)) => s("kept: a process still runs from it"),
            (_, Err(e)) => s(&format!("kept: {e}")),
            (false, Ok(false)) => match component::remove(cfg, &name) {
                Ok(()) => s("removed"),
                Err(e) => s(&format!("kept: {e}")),
            },
        };
    }
    // A package app's exclusions and delivered secrets go before the data (a purge) and the receipt.
    if let Some(r) = receipt(cfg, id) {
        for p in pkgneeds::take_back(ctx, id, &r) {
            notes.push(s(&p));
        }
    }
    let data = data_dir(cfg, id);
    // A purge runs as _boldsvc, which may not delete in the owner's session data dirs (the ACL entry has no delete):
    // those stay, and the answer names them and the owner's command.
    let data_state = if purge {
        match remove_data(cfg, &data, None) {
            Ok(()) => "purged".to_string(),
            Err(e) => {
                match receipt(cfg, id).and_then(|r| pkgsession::only_session_left(cfg, id, &r)) {
                    Some(left) => {
                        let paths: Vec<String> = left
                            .iter()
                            .map(|p| sh_quote(&p.to_string_lossy()))
                            .collect();
                        format!(
                        "purged but the owner's session data, which only the owner may delete: rm -rf {}",
                        paths.join(" ")
                    )
                    }
                    None => format!("not purged: {e}"),
                }
            }
        }
    } else {
        "kept".to_string()
    };
    // The app's user goes back to the pool once what it owns is swept (`pool::free`): in the kept data dir its files
    // go to root, elsewhere they are deleted. A sweep that fails keeps the user taken; the next install sweeps it again
    // before it hands it out.
    let mut user_state = Value::Null;
    if let Some(u) = receipt(cfg, id).and_then(|r| crate::pool::of_app(&r)) {
        let keep = if data_state == "purged" {
            crate::pool::Keep::Purge
        } else {
            crate::pool::Keep::Data
        };
        user_state = match crate::pool::free(cfg, &u, id, keep) {
            Ok(sw) => obj(vec![
                ("name", s(&u.name)),
                ("state", s("free")),
                ("swept", sw.to_json()),
            ]),
            Err(e) => {
                notes.push(s(&format!(
                    "user {}: not freed ({e}); it stays taken until the next install sweeps it",
                    u.name
                )));
                obj(vec![("name", s(&u.name)), ("state", s("taken"))])
            }
        };
    }
    let had_net = receipt(cfg, id)
        .and_then(|r| r.field("vm_net").cloned())
        .is_some_and(|n| n.as_obj().is_some());
    let _ = fs::remove_file(receipt_path(cfg, id));
    // An upgrade that waited for a person goes with the app (its staged dir went with the component above).
    let _ = fs::remove_file(crate::appjournal::staged_path(cfg, id));
    after_receipts_change(cfg);
    // The guest network anchor without this app; flushed when no other app asks.
    if had_net {
        match pkgneeds::sync(cfg, None) {
            Ok(how) => notes.push(s(&format!("vm_net: {how}"))),
            Err(e) => notes.push(s(&format!("vm_net: {e}"))),
        }
    }
    if let Err(e) = set_desired(cfg, id, None) {
        notes.push(s(&format!("desired.json: {e}")));
    }
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.data = Some(obj(vec![
        ("app", s(id)),
        ("component", comp),
        ("data", s(&data_state)),
        ("data_path", s(&data.to_string_lossy())),
        ("user", user_state),
        ("notes", arr(notes)),
    ]));
    (ExitCode::Ok, e)
}

/// `app.remove --purge` stopped because a row's retirement is not proven finished. The fragment is gone and the
/// supervisor took the reload (`changed`); the receipt, the plist, the component and the data stay.
fn retire_pending(
    id: &str,
    pending: &[(String, String)],
    notes: Vec<Value>,
) -> (ExitCode, Envelope) {
    let rows: Vec<String> = pending.iter().map(|(r, w)| format!("{r} ({w})")).collect();
    let mut f = fail(
        "app.remove",
        ExitCode::VerifyFailed,
        &format!(
            "the supervisor has not finished retiring {}, so its processes may still use the data; nothing was purged, \
             and the receipt, the component and the data stay",
            rows.join(", ")
        ),
        Some(&format!(
            "boldos app remove --app {id} --purge again in a minute"
        )),
    );
    f.1.changed = true;
    f.1.data = Some(obj(vec![
        ("app", s(id)),
        ("removed", b(false)),
        ("retiring", arr(pending.iter().map(|(r, _)| s(r)).collect())),
        ("notes", arr(notes)),
    ]));
    f
}

/// `app.remove` stopped because the supervisor did not take a stop or the reload: the receipt, the desired entry,
/// the component and the data stay, so a second `app.remove` finishes the job. `changed`: something already changed
/// (the exposure, a stop, the fragment).
fn supervisor_refused(
    id: &str,
    why: &str,
    changed: bool,
    notes: Vec<Value>,
) -> (ExitCode, Envelope) {
    let mut f = fail(
        "app.remove",
        ExitCode::VerifyFailed,
        &format!("{why}; the receipt, the component and the data stay"),
        Some(&format!(
            "boldos app remove --app {id} again when the supervisor answers"
        )),
    );
    f.1.changed = changed;
    f.1.data = Some(obj(vec![
        ("app", s(id)),
        ("removed", b(false)),
        ("supervisor", s(why)),
        ("notes", arr(notes)),
    ]));
    f
}

/// Take the app's `expose.tailnet` entry down before anything else is removed. `None`: go on. `Some`: the
/// serve entry could not be taken down, so nothing has changed yet and the remove stops with that answer.
fn expose_off_first(
    ctx: &Ctx,
    id: &str,
    txn: &str,
    notes: &mut Vec<Value>,
) -> Option<(ExitCode, Envelope)> {
    let (exit, off) = expose::off(ctx, id, txn);
    if exit != ExitCode::Ok {
        let mut e = Envelope::new("app.remove", false);
        e.error = Some(format!(
            "the exposure could not be turned off: {}",
            off.error.as_deref().unwrap_or("unknown error")
        ));
        e.suggestion = Some(format!("boldos expose off {id}, then run the remove again"));
        return Some((exit, e));
    }
    notes.push(s("expose: the exposure was turned off"));
    None
}

/// `model.pull <model>`: the Ollama component's `ollama pull <model>` as `_boldsvc`, with the installed row's
/// env (so the models land under `${data}/models` and it talks to the loopback server).
pub fn pull(ctx: &Ctx, model: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = "model.pull";
    if !ident::model_ok(model) {
        return fail(verb, ExitCode::Usage, "not a valid model name", None);
    }
    let frag = store::read_json(&fragment_path(cfg, PULL_APP));
    let row = frag
        .as_ref()
        .and_then(|f| f.field("rows"))
        .and_then(Value::as_arr)
        .and_then(|rows| {
            rows.iter()
                .find(|r| r.str_of("id").as_deref() == Some(PULL_APP))
        });
    let (Some(row), Some(_)) = (row, receipt(cfg, PULL_APP)) else {
        return fail(
            verb,
            ExitCode::Usage,
            "ollama is not installed",
            Some("boldos app install ollama"),
        );
    };
    let run: Vec<String> = row
        .field("run")
        .and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    // A sandboxed row's pull runs in the same profile: the wrapper, then the row's own program.
    let program = bold_proto::sandbox::program(&run);
    let wrapper = &run[..run.len() - program.len()];
    // A wrapper must name the row's own profile and paths (`rowsandbox::check_wrapped`), as at regen.
    let row_id = row.str_of("id").unwrap_or_default();
    let wrapper_ok = crate::rowsandbox::check_wrapped(cfg, PULL_APP, &row_id, &run).is_ok();
    let exe = program
        .first()
        .filter(|_| wrapper_ok)
        .filter(|r0| registry::run_root_ok(r0, &program_roots(cfg)));
    let Some(exe) = exe else {
        return fail(
            verb,
            ExitCode::Internal,
            "the ollama row has no allowed run[0]",
            None,
        );
    };
    let env: Vec<(String, String)> = row
        .field("env")
        .and_then(Value::as_obj)
        .map(|kv| {
            kv.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut cmd = match wrapper.split_first() {
        Some((w0, rest)) => {
            let mut c = Command::new(w0);
            c.args(rest).arg(exe);
            c
        }
        None => Command::new(exe),
    };
    cmd.args(["pull", model]);
    let o = as_app_user(cfg, PULL_APP, cmd, &env_ref, PULL_TIMEOUT);
    let mut e = Envelope::new(verb, o.success());
    e.data = Some(obj(vec![("app", s(PULL_APP)), ("model", s(model))]));
    if o.success() {
        e.changed = true;
        return (ExitCode::Ok, e);
    }
    e.error = Some(format!("ollama pull {}: {}", o.why(), o.stderr_tail()));
    (ExitCode::Internal, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real catalogue on an Intel Mac: Mes and the macOS models say that they need Apple silicon, Ollama installs.
    #[test]
    fn an_intel_mac_is_told_which_apps_it_cannot_run() {
        let app = |id: &str| {
            let p = format!(
                "{}/../../catalog/native/{id}/app.json",
                env!("CARGO_MANIFEST_DIR")
            );
            let v = json::parse(&fs::read_to_string(p).unwrap()).unwrap();
            catalog::parse_app(&v).unwrap()
        };
        let why = wrong_mac(&app("mes"), true).unwrap();
        assert!(why.contains("needs a Mac with Apple silicon"), "{why}");
        assert!(wrong_mac(&app("preowned"), true).is_some());
        assert_eq!(wrong_mac(&app("ollama"), true), None);
        for id in ["mes", "preowned", "ollama"] {
            assert_eq!(wrong_mac(&app(id), false), None, "{id} on Apple silicon");
        }
    }

    /// Under the personal preset an app's request for a power, boot or name setting is declined until the owner allows
    /// that module; then it is asked as on any other preset, and setup is the next step again.
    #[test]
    fn the_personal_preset_declines_a_daily_use_setting_until_the_owner_allows_it() {
        let d = |t: &str| json::parse(t).unwrap();
        let personal = d(r#"{"preset":"personal"}"#);
        let allowed = d(r#"{"preset":"personal","prefs":{"allow.power":"on"}}"#);
        assert!(declined_by_preset(&personal, "power"));
        assert!(declined_by_preset(&personal, "boot"));
        assert!(!declined_by_preset(&allowed, "power"));
        assert!(declined_by_preset(&allowed, "boot"), "one allow per module");
        assert!(!declined_by_preset(&d(r#"{"preset":"server"}"#), "power"));
        assert!(!declined_by_preset(&d("{}"), "power"));
        assert!(!declined_by_preset(&personal, "energy"));
        let data = d(r#"{"settings":[{"key":"power.sleep","want":"never","module":"power"}]}"#);
        assert!(
            request_next(&data, &personal).is_empty(),
            "setup would not apply it"
        );
        assert_eq!(request_next(&data, &allowed).len(), 1);
        let person = d(r#"{"settings":[{"key":"updates.auto-install-macos","want":"off"}]}"#);
        assert_eq!(
            request_next(&person, &personal).len(),
            1,
            "a person's setting is unchanged"
        );
    }
}
