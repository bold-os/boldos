//! `app.upgrade` (`boldos app upgrade <id>`; `docs/parts/apps.md`, "Upgrade"): move an installed catalogue app to the
//! component its catalogue pin names now, in one transaction in the style of `app.install` (a job, an undo per step,
//! the undos newest first on a failure).
//!
//! 1. **Stage.** The new pin is fetched and checked exactly as an install checks it (`component::fetch`: download
//!    as `_boldsvc`, size, sha256; for a pkg the Developer ID Installer signature with the pinned Team ID before the
//!    expand, one Payload with the manifest, `PackageInfo` identifier == `pkg_id`, no vendor script run; the tree walk;
//!    codesign on `exe`). It is placed at `components/<name>/<new version>/`, beside the installed version, which is
//!    never overwritten. A package's new manifest is checked against the grant, its `needs` against the Mac, and its
//!    secrets against the vault, as at install: a missing secret is exit 3 before anything is stopped.
//! 2. **What it asks beyond the install** (`Asks`): a new secret, host setting or privacy grant, more VM slots or
//!    reserved slots, `session: aqua` newly, a new session data dir, a guest network newly, a new port. Anything there
//!    needs a person (tier 2, `rises`): without one the upgrade stops here, keeps the staged dir and a record
//!    (`<state>/apps/<id>.upgrade.json`), and asks for an approval; the same call after the approval goes on from the
//!    staged dir (checked again, not downloaded again). Nothing beyond: tier 1, the catalogue (signed in the release)
//!    pinned it.
//! 3. **Switch.** The rows stop (bold-sup), then the session agent or row (a bootout, with its grace), as `app.stop`.
//!    The component receipt, the data dirs (made when new, never emptied or deleted), the session data (a dir that
//!    becomes session data is re-owned to the owner with the ACL entry, `pkgsession::adopt`; one that stops being it
//!    goes back to `_boldsvc`, `pkgsession::give_back`; neither follows a link), the backup exclusions, the secrets,
//!    the fragment (regen and reload), the LaunchAgent, the app receipt (`upgraded_from`, `upgraded_ts`), the guest
//!    network anchor and `vm-reserve.json` from the receipts. Then the rows and the session row start.
//! 4. **Health.** The app's verify lines must all be green within `HEALTH_WAIT`. A red line, or any failed step, runs
//!    the undos: the old component receipt, app receipt, fragment and LaunchAgent come back, the dir ownership goes
//!    back, the old rows start, the staged dir goes, and the answer is exit 2 (a failed security check exit 4) with
//!    what failed.
//! 5. **Soak.** After the first green, the app runs for `SOAK` and its lines are checked again (`RECHECK_WAIT` to be
//!    green): a guest that converged once and then fell over is rolled back the same way. The old component dir is
//!    kept until the soak passes.
//! 6. **Commit.** The old component dir is removed once the soak passed (kept when a process still runs from it, or
//!    another installed app names it: `drop_unused`, the one rule for a dir that nothing needs). There is no downgrade
//!    verb, so a kept previous version would have no user.
//!
//! **The journal** (`journal_path`, root 0600): every undo entry is written there before the step it undoes runs
//! (`appundo::Undos::journaled`), with the phase (`steps`, `soak`, `committed`). A helperd that dies part way through
//! leaves it, and the next start replays it (`apprecover::recover`, from `update::start`, under the change lock, once the
//! supervisor answers): the same undos a failed step would have run, newest first, then an `update.step` event (`step: app-recover`) and a
//! back-off for that version (`channel::back_off`: 1 h, then 6 h), so a crash does not loop. A journal in phase
//! `committed` only finishes the commit (the old dir). A verb that panics replays its journal at once. A journal
//! that cannot be written stops the upgrade before anything is stopped.
//!
//! **The journal goes only when every undo worked** (2026-12-21; before, it was deleted after a partial rollback too,
//! and the app could stay stopped with nothing left to try again). A rollback with a problem, at a failed step or in a
//! replay, keeps what is left to do (`appundo::undo_left`) and says why in `waits`; a supervisor that does not answer
//! within `apprecover::SUP_WAIT` keeps the whole journal, and nothing is replayed without it. helperd tries again while it runs
//! (`apprecover.rs`), verify is red meanwhile, and the app's start, upgrade and exposure are refused
//! (`refuse_open`). `app.stop` works and stands, and `app.remove` ends it.

use crate::appcatalog::Catalog;
use crate::appjournal::{
    journal_path, refuse_open, short_sha, staged_path, test_die, Binding, TEST_CRASH,
};
use crate::apprecover::{drop_old, drop_unused, recover_one};
use crate::appundo::{self, StepErr, Undo, Undos};
use crate::component::{self, Failed};
use crate::store::{self, ni};
use crate::tree::Budget;
use crate::{
    appagent, appdirs, appfiles, applines, applookup, apps, apptree, pkgneeds, pkgsession, Config,
    Ctx,
};
use bold_proto::catalog::{self, App, Component};
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::package::Manifest;
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{ident, Envelope, ExitCode};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::{Duration, Instant};

const VERB: &str = "app.upgrade";
/// How long the new rows have to reach their wanted state (the svc verbs wait 30 s, an update's health 120 s).
const HEALTH_WAIT: Duration = Duration::from_secs(90);
const HEALTH_WAIT_TEST: Duration = Duration::from_secs(2);
/// How long the app runs after its first green before the second check (`docs/parts/apps.md`, "Upgrade"). An OS
/// switch soaks 600 s; an app's rows restart in seconds, and the change lock is held meanwhile.
const SOAK: Duration = Duration::from_secs(120);
const SOAK_TEST: Duration = Duration::from_millis(600);
/// The second check's own wait: a line that is red after the soak has this long to be green again.
const RECHECK_WAIT: Duration = Duration::from_secs(30);
const RECHECK_WAIT_TEST: Duration = Duration::from_millis(500);
/// Every line of the app green within `wait` (`applines::red_for_change`), else the red ones in words.
fn healthy_within(cfg: &Config, cat: &Catalog, id: &str, wait: Duration) -> Result<(), String> {
    let t0 = Instant::now();
    loop {
        let kids = apptree::children_with(cfg, Budget::Long);
        let red = applines::red_for_change(cfg, cat, id, kids.as_deref());
        if red.is_empty() {
            return Ok(());
        }
        if t0.elapsed() >= wait {
            return Err(red.join("; "));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// What a package manifest asks for that only a person may give an app. Read from the manifest's own JSON, so the
/// installed version's manifest (in its component dir) and the new one are read the same way.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Asks {
    pub secrets: Vec<String>,
    /// `<key>=<want>`
    pub settings: Vec<String>,
    /// `<service> for <row>`
    pub tcc: Vec<String>,
    pub vms: i64,
    pub vm_reserve: i64,
    pub session: bool,
    pub session_data: Vec<String>,
    pub vm_net: bool,
    /// The guest network's host ports (`needs.vms.net.host_ports`): ports of the Mac a guest may reach.
    pub host_ports: Vec<i64>,
    pub ports: Vec<i64>,
    /// The data dirs kept out of Time Machine and Spotlight (`needs.backup_exclude`).
    pub backup_exclude: Vec<String>,
    /// The package's priority class (`priority`, the highest any row takes); empty when unknown.
    pub priority: String,
    /// A timer row (`kind: timer`): the app runs code on a schedule.
    pub timers: bool,
    /// The outbound kinds (`needs.network.outbound`).
    pub outbound: Vec<String>,
}

/// The rank of a priority class (`grant::PRIORITIES`), one above its index; an unknown or empty one (a receipt that
/// does not record it) ranks 0, below `background`, so any known one asks.
fn rank(p: &str) -> usize {
    bold_proto::grant::PRIORITIES
        .iter()
        .position(|x| *x == p)
        .map_or(0, |i| i + 1)
}

/// A short form of a SHA-256 for the person's words: its first 12 hex digits.
/// What an upgrade's new receipt keeps from the old one: the app's user from the pool, and the tree its rows run in
/// (`runs_as`). Without `runs_as` an app in the apps tree would fall back to the main tree with its fragment still in
/// `apps.d`.
pub fn carry_over(old: &Value, new: &mut Value) {
    for k in ["user", crate::appdata::RUNS_AS] {
        if let Some(v) = old.field(k) {
            new.set(k, v.clone());
        }
    }
}

fn strs(v: Option<&Value>, key: Option<&str>) -> Vec<String> {
    v.and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|x| match key {
            Some(k) => x.str_of(k),
            None => x.as_str().map(String::from),
        })
        .collect()
}

/// Each entry of a list as `<a><sep><b>`.
fn pairs(v: Option<&Value>, a: &str, sep: &str, b: &str) -> Vec<String> {
    let text = |x: &Value, k: &str| x.str_of(k).unwrap_or_default();
    v.and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .map(|x| format!("{}{sep}{}", text(x, a), text(x, b)))
        .collect()
}

fn ints(v: Option<&Value>) -> Vec<i64> {
    v.and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

// A manifest and a receipt hold these three in the same form.

fn settings_of(v: Option<&Value>) -> Vec<String> {
    pairs(v, "key", "=", "want")
}

fn tcc_of(v: Option<&Value>) -> Vec<String> {
    pairs(v, "service", " for ", "row")
}

fn host_ports_of(net: Option<&Value>) -> Vec<i64> {
    ints(net.and_then(|n| n.field("host_ports")))
}

/// The asks of a manifest's JSON (`boldos.json`).
pub fn asks_of(m: &Value) -> Asks {
    let needs = m.field("needs");
    let n = |k: &str| needs.and_then(|n| n.field(k));
    let vms = n("vms");
    let int = |v: Option<&Value>, k: &str| {
        v.and_then(|v| v.field(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    Asks {
        secrets: strs(n("secrets"), Some("name")),
        settings: settings_of(m.field("settings")),
        tcc: tcc_of(n("tcc")),
        vms: int(vms, "macos"),
        vm_reserve: int(vms, "reserve"),
        session: n("session").and_then(Value::as_str) == Some("aqua"),
        session_data: strs(n("session_data"), None),
        vm_net: vms
            .and_then(|v| v.field("net"))
            .is_some_and(|x| x.as_obj().is_some()),
        host_ports: host_ports_of(vms.and_then(|v| v.field("net"))),
        ports: ints(n("network").and_then(|x| x.field("listen"))),
        backup_exclude: strs(n("backup_exclude"), None),
        // The parser's default (`package.rs`): an absent priority is `normal`.
        priority: m.str_of("priority").unwrap_or_else(|| "normal".into()),
        timers: m
            .field("rows")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
            .any(|r| r.str_of("kind").as_deref() == Some("timer")),
        outbound: strs(n("network").and_then(|x| x.field("outbound")), None),
    }
}

/// The asks of an installed package when its manifest cannot be read: what its receipt records. It does not record
/// the VM slots, the ports, the timers or the outbound kinds, so those read as none, and a new version that has any
/// asks a person (fails safe).
fn asks_of_receipt(r: &Value) -> Asks {
    Asks {
        secrets: strs(r.field("secrets"), Some("name")),
        settings: settings_of(r.field("settings")),
        tcc: tcc_of(r.field("tcc")),
        vms: 0,
        vm_reserve: r.field("vm_reserve").and_then(Value::as_i64).unwrap_or(0),
        session: pkgsession::row_of(r).is_some(),
        session_data: pkgsession::dirs_of(r),
        vm_net: r.field("vm_net").is_some_and(|n| n.as_obj().is_some()),
        host_ports: host_ports_of(r.field("vm_net")),
        ports: Vec::new(),
        backup_exclude: strs(r.field("backup_exclude"), Some("dir")),
        priority: r
            .field("package")
            .and_then(|p| p.str_of("priority"))
            .unwrap_or_default(),
        timers: false,
        outbound: Vec::new(),
    }
}

/// What `new` asks beyond `old`, one line each, in words for the person.
pub fn asks_more(old: &Asks, new: &Asks) -> Vec<String> {
    let mut out = Vec::new();
    let more = |a: &[String], b: &[String]| -> Vec<String> {
        b.iter().filter(|x| !a.contains(x)).cloned().collect()
    };
    out.extend(
        more(&old.secrets, &new.secrets)
            .into_iter()
            .map(|x| format!("the secret {x}")),
    );
    out.extend(
        more(&old.settings, &new.settings)
            .into_iter()
            .map(|x| format!("the host setting {x}")),
    );
    out.extend(
        more(&old.tcc, &new.tcc)
            .into_iter()
            .map(|x| format!("the privacy grant {x}")),
    );
    if new.vms > old.vms {
        out.push(format!("macOS VM slots {} (was {})", new.vms, old.vms));
    }
    if new.vm_reserve > old.vm_reserve {
        out.push(format!(
            "reserved VM slots {} (was {})",
            new.vm_reserve, old.vm_reserve
        ));
    }
    if new.session && !old.session {
        out.push(pkgsession::ASK.into());
    }
    out.extend(
        more(&old.session_data, &new.session_data)
            .into_iter()
            .map(|x| format!("the data dir {x} as the owner's session data")),
    );
    if new.vm_net && !old.vm_net {
        out.push("an isolated guest network (needs.vms.net)".into());
    }
    out.extend(
        new.host_ports
            .iter()
            .filter(|p| !old.host_ports.contains(p))
            .map(|p| format!("the Mac's port {p} open to the app's guests")),
    );
    out.extend(
        new.ports
            .iter()
            .filter(|p| !old.ports.contains(p))
            .map(|p| format!("the port {p}")),
    );
    out.extend(
        more(&old.backup_exclude, &new.backup_exclude)
            .into_iter()
            .map(|x| format!("the data dir {x} kept out of Time Machine and Spotlight")),
    );
    if rank(&new.priority) > rank(&old.priority) {
        out.push(format!(
            "the priority {} (was {})",
            new.priority,
            if old.priority.is_empty() {
                "unknown"
            } else {
                old.priority.as_str()
            }
        ));
    }
    if new.timers && !old.timers {
        out.push("a timer row: code that runs on a schedule".into());
    }
    out.extend(
        more(&old.outbound, &new.outbound)
            .into_iter()
            .map(|x| format!("outbound {x} traffic")),
    );
    out
}

/// The installed package's asks: its manifest from its installed component dir, else its receipt.
fn installed_asks(cfg: &Config, app: &App, c: &Component, rc: &Value, from: &str) -> Asks {
    let Some(pk) = &app.package else {
        return Asks::default();
    };
    let payload = rc
        .field("package")
        .and_then(|p| p.str_of("payload"))
        .filter(|p| ident::rel_ok(p));
    let path = payload.map(|p| {
        component::root(cfg)
            .join(&c.name)
            .join(from)
            .join(p)
            .join(&pk.manifest)
    });
    path.and_then(|p| component::read_small(&p, apps::MANIFEST_MAX).ok())
        .and_then(|t| json::parse(&t).ok())
        .map(|m| asks_of(&m))
        .unwrap_or_else(|| asks_of_receipt(rc))
}

/// Does an `app.upgrade` of `id` need a person (dispatch raises it to tier 2)? Yes when a staged upgrade of this very
/// pin waits for one: the first call found that its manifest asks for more than the install has.
pub fn rises(cfg: &Config, id: &str) -> bool {
    let Some(rec) = store::read_json(&staged_path(cfg, id)) else {
        return false;
    };
    let Ok(cat) = applookup::load(cfg) else {
        return true;
    };
    let Some(c) = cat.app(id).and_then(|a| cat.comp(a)) else {
        return false;
    };
    rec.str_of("to").as_deref() == Some(c.version.as_str())
        && rec.str_of("sha256").as_deref() == Some(c.sha256.as_str())
        && rec
            .field("asks_more")
            .and_then(Value::as_arr)
            .is_some_and(|a| !a.is_empty())
}

/// The binding of the staged upgrade of `id`, when it is for the catalogue's current pin and asks for more.
pub fn binding(cfg: &Config, id: &str) -> Option<Binding> {
    let rec = store::read_json(&staged_path(cfg, id))?;
    let cat = applookup::load(cfg).ok()?;
    let c = cat.app(id).and_then(|a| cat.comp(a))?;
    let b = Binding {
        to: rec.str_of("to")?,
        sha256: rec.str_of("sha256")?,
        asks_more: strs(rec.field("asks_more"), None),
    };
    (b.to == c.version && b.sha256 == c.sha256 && !b.asks_more.is_empty()).then_some(b)
}

/// What the steps return when they do not fail: done, or stopped before anything changed for a person's approval.
enum Done {
    Upgraded(Value),
    NeedsPerson(Value),
}

/// `app.upgrade` inside a job. `person`: a person is behind this call (root on a terminal, or a spent approval or the
/// passphrase), so an upgrade that asks for more goes on. `behind.approved`: when the person is a spent approval, what
/// it named (`binding`); the upgrade goes on only for that very artifact and those very asks, and anything else stops
/// as an agent's call would, so a fresh approval names what is asked now. A NeedsHuman answer with `data.asks_more`
/// is turned into an approval by dispatch.
pub fn upgrade(ctx: &Ctx, id: &str, txn: &str, behind: apps::Behind) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    // An upgrade that a dead helperd left open is rolled back first (`recover`, at start): nothing begins over it,
    // not even an "up to date" answer (its receipts may already name the new version).
    let journal = journal_path(cfg, id);
    if let Some(f) = refuse_open(cfg, VERB, id) {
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
    let unchanged = |state: &str, why: &str| {
        let mut e = Envelope::new(VERB, true);
        e.data = Some(obj(vec![
            ("app", s(id)),
            ("state", s(state)),
            ("why", s(why)),
        ]));
        e.next = vec!["boldos verify apps".to_string()];
        (ExitCode::Ok, e)
    };
    // The component stays: the row sandbox may still differ from what this release writes (an app installed before
    // it, or a later template or catalogue policy). Then the upgrade is a sandbox refresh, with its own health check.
    // A state the refresh cannot read (no fragment, a row missing from it, a malformed wrapper) is never up_to_date.
    let same = |state: &str, why: &str| match crate::sandbox::drift(cfg, &cat, app) {
        Err(e) => applookup::fail(
            VERB,
            ExitCode::StateConflict,
            &format!("the app's row sandbox cannot be checked: {e}"),
            Some("boldos verify apps"),
        ),
        Ok(drift) if drift.is_empty() => unchanged(state, why),
        Ok(drift) => refreshed(ctx, &cat, app, txn, &drift),
    };
    let Some(c) = cat.comp(app) else {
        return same(
            "no_component",
            "the app has no pinned component: it comes with the BoldOS release and updates with it",
        );
    };
    let Some(rc) = appfiles::receipt(cfg, id) else {
        return applookup::unknown(VERB);
    };
    let from = appfiles::installed_version(cfg, id).unwrap_or_default();
    // A newer channel release that needs a newer BoldOS (`min_boldos`) is said, so a person knows the next step.
    let waiting = crate::channel::waiting_why(cfg, id)
        .map(|w| format!("; {w} (boldos update apply)"))
        .unwrap_or_default();
    let current = from == c.version && component::installed(cfg, c);
    let newer = crate::channel::newer_installed(c, &from);
    // A staged version that this pin does not name is never used: its record goes, and then its dir.
    let staged = store::read_json(&staged_path(cfg, id)).is_some_and(|r| {
        r.str_of("to").as_deref() == Some(c.version.as_str())
            && r.str_of("sha256").as_deref() == Some(c.sha256.as_str())
    });
    if current || newer || !staged {
        let _ = fs::remove_file(staged_path(cfg, id));
    }
    drop_unused(cfg, &c.name);
    if current {
        return same(
            "up_to_date",
            &format!("{id} runs {from}, the catalogue's pin{waiting}"),
        );
    }
    if newer {
        return same(
            "newer_installed",
            &format!(
                "{id} runs {from}, above {}: a channel component never moves down{waiting}",
                c.version
            ),
        );
    }
    // The dir of the installed version is the only copy of what runs: other bytes are never put in its place. A dir that
    // cannot be looked at counts as there.
    if from == c.version && component::dir_of(cfg, c).try_exists().unwrap_or(true) {
        return applookup::fail(
            VERB,
            ExitCode::StateConflict,
            &format!(
                "{id} runs {from}, and its component receipt does not name the bytes that the catalogue pins under this same version; nothing was changed"
            ),
            Some(&format!(
                "boldos app remove {id}, then boldos app install {id} (the app's data stays)"
            )),
        );
    }
    let mut undo = Undos::journaled(
        journal.clone(),
        obj(vec![
            ("v", ni(1)),
            ("app", s(id)),
            ("component", s(&c.name)),
            ("from", s(&from)),
            ("to", s(&c.version)),
            ("sha256", s(&c.sha256)),
            ("txn", s(txn)),
            ("boldos", s(crate::VERSION)),
            ("ts", s(&fmt_ts(now_ms()))),
            ("phase", s("steps")),
        ]),
    );
    let mut problems = Vec::new();
    let mut no_secret = Vec::new();
    // A panic in the steps (the daemon survives it, `server.rs`) replays the journal at once, as the next start would.
    // A test's simulated crash (`TEST_CRASH`) goes on as if the process had died.
    let steps = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        steps(
            ctx,
            (&cat, app, c),
            (&rc, &from),
            txn,
            behind,
            &mut undo,
            (&mut problems, &mut no_secret),
        )
    }));
    let steps = match steps {
        Ok(s) => s,
        Err(p) if p.downcast_ref::<&str>() == Some(&TEST_CRASH) => std::panic::resume_unwind(p),
        Err(_) => {
            drop(undo);
            let r = recover_one(ctx, &journal);
            let (code, mut e) = applookup::fail(
                VERB,
                ExitCode::Internal,
                "internal error: the upgrade panicked; data.outcome says what the replay of its journal did",
                Some("boldos verify apps"),
            );
            e.data = Some(r.unwrap_or_else(|why| obj(vec![("app", s(id)), ("why", s(&why))])));
            return (code, e);
        }
    };
    match steps {
        Ok(Done::NeedsPerson(data)) => {
            // Nothing was stopped; the staged dir stays for the approval (the staged record names it).
            let _ = fs::remove_file(&journal);
            let more: Vec<String> = data
                .field("asks_more")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
            let mut e = Envelope::new(VERB, false);
            e.error = Some(format!(
                "{id} {} (sha256 {}) asks for more than {from} has: {}; a person must approve",
                c.version,
                short_sha(&c.sha256),
                more.join("; ")
            ));
            e.data = Some(data);
            (ExitCode::NeedsHuman, e)
        }
        Ok(Done::Upgraded(data)) => {
            let _ = fs::remove_file(staged_path(cfg, id));
            let _ = fs::remove_file(&journal);
            let mut e = Envelope::new(VERB, true);
            e.changed = true;
            e.checks = applines::lines_for(cfg, &cat, id, apptree::sup_children(cfg).as_deref());
            e.next = vec![format!("boldos app {id}"), "boldos verify apps".to_string()];
            e.next
                .extend(apps::request_next(&data, &crate::prefs::read(&cfg.state)));
            e.data = Some(data);
            (ExitCode::Ok, e)
        }
        Err((code, what, why)) => {
            let undo_problems = appundo::undo_left(ctx, txn, &mut undo);
            let _ = fs::remove_file(staged_path(cfg, id));
            // The step that failed is the caller's answer, so the version gets no crash back-off when a later try
            // completes.
            undo.close(what, &undo_problems);
            drop_unused(cfg, &c.name);
            appundo::after_receipts_change(cfg);
            let (code, mut e) =
                applookup::fail(VERB, code, &format!("{what} check failed: {why}"), None);
            let mut data = obj(vec![
                ("app", s(id)),
                ("from", s(&from)),
                ("to", s(&c.version)),
                ("failed", s(what)),
            ]);
            appundo::set_outcome(&mut data, &undo_problems);
            if !problems.is_empty() {
                data.set("problems", arr(problems.iter().map(|p| s(p)).collect()));
            }
            if let Some(first) = no_secret.first() {
                let why = format!(
                    "{id} {} needs the secret {first} in the BoldOS vault; nothing was stopped. Add it, then run boldos app upgrade {id} again",
                    c.version
                );
                apps::ask_secrets(&mut e, &mut data, &no_secret, &why);
                e.next.push(format!("boldos app upgrade {id}"));
            } else {
                e.next = vec![
                    format!("boldos logs <row of {id}>"),
                    "boldos verify apps".to_string(),
                ];
            }
            e.data = Some(data);
            (code, e)
        }
    }
}

/// The answer of a sandbox refresh (`sandboxrefresh::refresh`): `sandbox_refreshed`, or the failure with what was put back.
fn refreshed(
    ctx: &Ctx,
    cat: &Catalog,
    app: &App,
    txn: &str,
    drift: &[String],
) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let id = app.id.as_str();
    match crate::sandboxrefresh::refresh(ctx, cat, app, txn) {
        Ok(mut data) => {
            data.set("drift", arr(drift.iter().map(|x| s(x)).collect()));
            let mut e = Envelope::new(VERB, true);
            e.changed = true;
            e.checks = applines::lines_for(cfg, cat, id, apptree::sup_children(cfg).as_deref());
            e.next = vec!["boldos verify apps".to_string()];
            e.data = Some(data);
            (ExitCode::Ok, e)
        }
        Err(((code, what, why), undo_problems)) => {
            appundo::after_receipts_change(cfg);
            let (code, mut e) = applookup::fail(
                VERB,
                code,
                &format!("the sandbox refresh's {what} check failed: {why}"),
                None,
            );
            let mut data = obj(vec![
                ("app", s(id)),
                ("state", s("sandbox_refresh_failed")),
                ("failed", s(what)),
                ("drift", arr(drift.iter().map(|x| s(x)).collect())),
            ]);
            appundo::set_outcome(&mut data, &undo_problems);
            e.data = Some(data);
            e.next = vec![
                format!("boldos logs <row of {id}>"),
                "boldos verify apps".to_string(),
            ];
            (code, e)
        }
    }
}

/// The row ids of the app's fragment as it is now (a catalogue app's rows can change with the release).
fn fragment_rows(cfg: &Config, id: &str) -> Option<Vec<String>> {
    let f = store::read_json(&apptree::fragment_path(cfg, id))?;
    Some(
        f.field("rows")?
            .as_arr()?
            .iter()
            .filter_map(|r| r.str_of("id"))
            .collect(),
    )
}

fn read_text(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

/// Write a root-owned file and push its undo (the text it had, or absent).
fn replace_json(
    undo: &mut Undos,
    path: &Path,
    doc: &Value,
    step: &'static str,
) -> Result<(), StepErr> {
    if let Some(d) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(d)
            .map_err(|e| appundo::internal(step)(e.to_string()))?;
    }
    undo.push(Undo::Restore(path.to_path_buf(), read_text(path)));
    store::write_json(path, doc, 0o644).map_err(|e| appundo::internal(step)(e.to_string()))
}

/// The steps (see the module comment). `out`: the manifest's problems when it is refused, the vault secrets it lacks.
fn steps(
    ctx: &Ctx,
    (cat, app, c): (&Catalog, &App, &Component),
    (rc, from): (&Value, &str),
    txn: &str,
    behind: apps::Behind,
    undo: &mut Undos,
    out: (&mut Vec<String>, &mut Vec<String>),
) -> Result<Done, StepErr> {
    let (manifest_problems, no_secret) = out;
    let cfg = &ctx.cfg;
    let id = app.id.as_str();

    // 1. Stage the new pin beside the installed one, with the install's checks.
    let staged = store::read_json(&staged_path(cfg, id));
    let mut manifest: Option<Manifest> = None;
    let mut raw: Option<Value> = None;
    let stg = {
        let mut check = |tree: &Path, payload: &str| -> Result<(), Failed> {
            let out = (&mut *manifest_problems, &mut *no_secret);
            let (m, text) = apps::check_package(cfg, app, (tree, payload), out)?;
            raw = json::parse(&text).ok();
            manifest = Some(m);
            Ok(())
        };
        let want = app.package.as_ref().map(|pk| component::PkgWant {
            pkg_id: &pk.pkg_id,
            manifest: &pk.manifest,
            check: &mut check,
        });
        component::fetch(
            cfg,
            c,
            txn,
            want,
            staged.as_ref().and_then(|r| r.field("component")),
        )
        .map_err(|Failed { check, why }| {
            (
                apps::component_exit(check),
                check,
                format!("component {} {}: {why}", c.name, c.version),
            )
        })?
    };
    undo.push(Undo::ComponentVersion(c.name.clone(), c.version.clone()));
    if app.package.is_some() && (manifest.is_none() || stg.payload.is_none() || raw.is_none()) {
        return Err((
            ExitCode::Internal,
            "manifest",
            "the new manifest was not read".into(),
        ));
    }

    // 2. What the new manifest asks beyond the install. A person decides on more.
    let more = match &raw {
        Some(m) => asks_more(&installed_asks(cfg, app, c, rc, from), &asks_of(m)),
        None => Vec::new(),
    };
    // A spent approval covers only what it named: this pin's artifact and these asks.
    let person = behind.covers(&Binding {
        to: c.version.clone(),
        sha256: c.sha256.clone(),
        asks_more: more.clone(),
    });
    if !more.is_empty() && !person {
        let rec = obj(vec![
            ("v", ni(1)),
            ("app", s(id)),
            ("from", s(from)),
            ("to", s(&c.version)),
            ("sha256", s(&c.sha256)),
            ("component", stg.receipt.clone()),
            ("asks_more", arr(more.iter().map(|x| s(x)).collect())),
            ("txn", s(txn)),
            ("ts", s(&fmt_ts(now_ms()))),
        ]);
        let p = staged_path(cfg, id);
        DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(p.parent().unwrap_or(&p))
            .and_then(|()| store::write_json(&p, &rec, 0o644))
            .map_err(|e| appundo::internal("staged")(e.to_string()))?;
        return Ok(Done::NeedsPerson(obj(vec![
            ("app", s(id)),
            ("from", s(from)),
            ("to", s(&c.version)),
            ("asks_more", arr(more.iter().map(|x| s(x)).collect())),
            ("staged", s(&stg.dir.to_string_lossy())),
            ("stopped", json::b(false)),
        ])));
    }

    // The new rows, resolved before anything stops (a bad placeholder stops nothing).
    let vars = apps::vars(cfg, app, Some(&stg.dir));
    let (catalog_rows, row_list) = match (&manifest, &stg.payload) {
        (Some(m), Some(p)) => (
            m.registry_rows(p)
                .map_err(|e| (ExitCode::RefusedByPolicy, "manifest", e))?,
            m.row_ids(),
        ),
        _ => (app.rows.clone(), appfiles::row_ids(app)),
    };
    let mut rows: Vec<Value> = catalog_rows
        .iter()
        .map(|r| catalog::resolve(r, &vars))
        .collect::<Result<_, _>>()
        .map_err(|e| (ExitCode::Internal, "placeholders", e))?;
    let session_row = match (&manifest, &stg.payload) {
        (Some(m), Some(p)) => m
            .session_row(p)
            .map_err(|e| (ExitCode::RefusedByPolicy, "manifest", e))?
            .map(|r| catalog::resolve(&r, &vars))
            .transpose()
            .map_err(|e| (ExitCode::Internal, "placeholders", e))?,
        _ => None,
    };
    let agent_text = match (&session_row, &app.session_agent, cfg.owner_uid) {
        (Some(row), _, Some(owner)) => Some(
            pkgsession::render(cfg, id, owner, row)
                .map_err(|e| (ExitCode::RefusedByPolicy, "session_row", e))?,
        ),
        (None, Some(sa), Some(owner)) => {
            let sa = apps::resolved_agent(cfg, sa, &vars)?;
            Some(appagent::render_agent_plist(
                &appagent::agent_label(id),
                owner,
                &appfiles::stopped_path(cfg, id),
                &sa,
            ))
        }
        (Some(_), _, None) | (None, Some(_), None) => {
            return Err((
                ExitCode::Internal,
                "session_row",
                "no --owner-uid: the LaunchAgent cannot be bound to the owner".to_string(),
            ))
        }
        (None, None, _) => None,
    };

    // 3. Stop the old rows, then the old session agent or row (the order and the grace of app stop). Not without the
    // journal: a crash from here on must leave the undo list behind.
    undo.check("journal")?;
    let started = appfiles::desired(cfg, id).as_deref() != Some("stopped");
    let old_rows = if app.package.is_some() {
        appfiles::installed_rows(cfg, app)
    } else {
        fragment_rows(cfg, id).unwrap_or_else(|| appfiles::row_ids(app))
    };
    let old_agent =
        crate::pkgsession::has_agent(cfg, app) || appagent::plist_path(cfg, id).exists();
    // What a person stopped (`svc.stop`) stays stopped, in the new version and after a rollback. Read before the first
    // stop, because a stop by this upgrade reads the same.
    let children = apptree::children_with(cfg, Budget::Long).ok_or_else(|| {
        (
            ExitCode::VerifyFailed,
            "supervisor",
            "bold-sup status did not answer, so which rows a person stopped is not known: nothing was stopped"
                .to_string(),
        )
    })?;
    let held = applines::held_rows(cfg, id, &children);
    undo.push(Undo::StartOld {
        id: id.to_string(),
        rows: old_rows
            .iter()
            .filter(|r| !held.contains(r))
            .cloned()
            .collect(),
        agent: old_agent,
        started,
    });
    for row in old_rows
        .iter()
        .filter(|r| apptree::needs_stop(&children, r))
    {
        apptree::sup_row_with(cfg, "stop", row, Budget::Long)
            .map_err(|e| (ExitCode::VerifyFailed, "stop", e))?;
    }
    if old_agent {
        appagent::agent_bootout(cfg, id).map_err(|e| (ExitCode::VerifyFailed, "stop", e))?;
    }

    // 3b. The component receipt names the new version.
    replace_json(
        undo,
        &component::receipt_path(cfg, &c.name),
        &stg.receipt,
        "receipt",
    )?;

    // 3c. Data dirs: made when new, never emptied or deleted. Then the session data, moved either way.
    let new_dirs: Vec<String> = manifest
        .as_ref()
        .map(|m| m.needs.session_data.clone())
        .unwrap_or_default();
    let old_dirs = pkgsession::dirs_of(rc);
    for d in apps::make_data(cfg, app, &new_dirs).map_err(appundo::internal("data"))? {
        undo.push(Undo::RemoveData(d));
    }
    let mut reowned = Vec::new();
    for dir in &new_dirs {
        if old_dirs.contains(dir) {
            pkgsession::make(cfg, id, dir).map_err(appundo::internal("session_data"))?;
            pkgsession::own(cfg, id, dir).map_err(appundo::internal("session_data"))?;
        } else if pkgsession::make(cfg, id, dir).map_err(appundo::internal("session_data"))? {
            undo.push(Undo::SessionDir(id.to_string(), dir.clone()));
            pkgsession::own(cfg, id, dir).map_err(appundo::internal("session_data"))?;
        } else {
            // A link in place of the dir is refused before anything changes (so there is nothing to give back).
            appdirs::real_dirs(cfg, &appdirs::data_dir(cfg, id).join(dir))
                .map_err(appundo::internal("session_data"))?;
            undo.push(Undo::GiveBack(id.to_string(), dir.clone()));
            let r = pkgsession::adopt(cfg, id, dir, false)
                .map_err(appundo::internal("session_data"))?;
            reowned.push(r.to_json(dir, "owner"));
        }
    }
    for dir in old_dirs.iter().filter(|d| !new_dirs.contains(d)) {
        undo.push(Undo::Adopt(id.to_string(), dir.clone()));
        let r = pkgsession::give_back(cfg, id, dir).map_err(appundo::internal("session_data"))?;
        reowned.push(r.to_json(dir, "_boldsvc"));
    }

    // 3d. A package's install needs, as the new manifest asks: exclusions, secrets (the guest network follows the
    // receipt, below).
    let mut needs_fields = Vec::new();
    if let Some(m) = &manifest {
        let old_ex: Vec<Value> = rc
            .field("backup_exclude")
            .and_then(Value::as_arr)
            .cloned()
            .unwrap_or_default();
        let mut excluded = Vec::new();
        for dir in &m.needs.backup_exclude {
            match old_ex
                .iter()
                .find(|e| e.str_of("dir").as_deref() == Some(dir.as_str()))
            {
                Some(e) => excluded.push(e.clone()),
                None => {
                    let e = pkgneeds::exclude(ctx, id, dir, txn)
                        .map_err(appundo::internal("backup_exclude"))?;
                    undo.push(Undo::Exclusion(id.to_string(), dir.clone()));
                    excluded.push(e);
                }
            }
        }
        for e in &old_ex {
            let Some(dir) = e.str_of("dir") else { continue };
            if !m.needs.backup_exclude.contains(&dir) {
                undo.push(Undo::Reexclude(
                    id.to_string(),
                    dir.clone(),
                    txn.to_string(),
                ));
                pkgneeds::include(ctx, id, &dir).map_err(appundo::internal("backup_exclude"))?;
            }
        }
        undo.push(Undo::Redeliver(id.to_string(), rc.clone()));
        let old_secrets = strs(rc.field("secrets"), Some("name"));
        let mut fps = Vec::new();
        for r in &m.needs.secrets {
            let vault_name = r.vault(id);
            if !old_secrets.contains(&r.name) {
                undo.push(Undo::Secret(id.to_string(), r.name.clone()));
            }
            let fp = pkgneeds::deliver_vault(cfg, id, &r.name, &vault_name).ok_or_else(|| {
                (
                    ExitCode::StateConflict,
                    "secrets",
                    format!("the vault no longer has {vault_name}"),
                )
            })?;
            fps.push(fp.map_err(appundo::internal("secrets"))?);
        }
        for name in old_secrets
            .iter()
            .filter(|n| !m.needs.secrets.iter().any(|r| &r.name == *n))
        {
            pkgneeds::undeliver(cfg, id, name).map_err(appundo::internal("secrets"))?;
        }
        needs_fields = pkgneeds::receipt_fields(id, m, &excluded, &fps);
        // Who authorized the session row: this person when the row is new here, else the install's record kept.
        let authorized = if more.iter().any(|m| m == pkgsession::ASK) {
            Some(pkgsession::authorization(behind.by, &c.version, &c.sha256))
        } else {
            pkgsession::authorized_of(rc)
        };
        needs_fields.extend(pkgsession::receipt_fields(
            cfg,
            id,
            session_row.as_ref(),
            &new_dirs,
            authorized,
        ));
    }

    // 3e. The row profiles (`sandbox.rs`: written for the new rows, gone for an old row the new fragment does not
    // wrap), the fragment, then regen and reload. `Undo::Regen` comes first, so a rollback rebuilds the registry and
    // reloads only after every old profile and the old fragment are back (the undo runs newest first).
    undo.push(Undo::Regen);
    let frag = apptree::fragment_path(cfg, id);
    let old_frag = store::read_json(&frag);
    let pkg_root = stg
        .payload
        .as_ref()
        .filter(|_| app.package.is_some())
        .map(|p| stg.dir.join(p));
    let sandbox = crate::sandbox::wrap_rows(cfg, cat, app, &mut rows, pkg_root.as_deref(), undo)?;
    let new_frag = obj(vec![("format", ni(1)), ("rows", arr(rows))]);
    crate::sandbox::drop_stale(cfg, old_frag.as_ref(), &new_frag, undo)?;
    // A LAN exposure keeps its bind across the upgrade: its receipt's loopback copy becomes the new fragment, and the
    // file on disk is the new fragment with the LAN bind (before, `expose off` put back the copy from before the
    // upgrade: the old component's run, and no profile).
    let lan_path = crate::expose::receipt_path(cfg, id);
    let on_disk = match store::read_json(&lan_path)
        .filter(|r| r.str_of("mode").as_deref() == Some("lan"))
    {
        Some(mut rec) => {
            // The whole receipt follows the new fragment: its rows (a row can be renamed) and its port, so `expose
            // off` restarts the rows that exist and names the port the app has.
            let new_ids: Vec<Value> = new_frag
                .get("rows")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
                .filter_map(|r| r.str_of("id"))
                .map(|r| s(&r))
                .collect();
            rec.set("fragment", new_frag.clone());
            rec.set("rows", arr(new_ids));
            if let Some(p) = app.ports.first() {
                rec.set("port", ni(*p));
            }
            replace_json(undo, &lan_path, &rec, "expose")?;
            match (&app.lan, rec.str_of("host")) {
                (Some(block), Some(host)) => crate::expose::lan_fragment(&new_frag, block, &host),
                _ => new_frag.clone(),
            }
        }
        None => new_frag.clone(),
    };
    replace_json(undo, &frag, &on_disk, "registry")?;
    let regen = crate::apptree::regen_for(ctx, Some(txn), id, Budget::for_verb(Some("reload")))
        .map_err(|p| (ExitCode::Internal, "registry", p.join("; ")))?;
    regen
        .reload
        .map_err(|e| (ExitCode::Internal, "registry", e))?;

    test_die(cfg, id, "registry");

    // 3f. The LaunchAgent: the new one written (not loaded yet), or the old one gone.
    let plist = appagent::plist_path(cfg, id);
    undo.push(Undo::Restore(plist.clone(), read_text(&plist)));
    match &agent_text {
        Some(text) => {
            appagent::write_agent(cfg, id, text)
                .map_err(|e| appundo::internal("session_row")(e))?;
        }
        None if plist.exists() => {
            fs::remove_file(&plist).map_err(|e| appundo::internal("session_row")(e.to_string()))?;
        }
        None => {}
    }

    // 3g. The app receipt, with where it came from. The guest network and the VM reservations follow it.
    let comp_json = obj(vec![
        ("name", s(&c.name)),
        ("version", s(&c.version)),
        ("dir", s(&stg.dir.to_string_lossy())),
        ("fresh", json::b(stg.fresh)),
    ]);
    let mut comp_json = comp_json;
    if let Some(p) = &stg.payload {
        comp_json.set("payload", s(p));
    }
    let now = fmt_ts(now_ms());
    let mut r = obj(vec![
        ("v", ni(1)),
        ("kind", s("app")),
        ("id", s(id)),
        ("component", comp_json.clone()),
        ("bundled", json::opt_s(&app.bundled)),
        ("rows", arr(row_list.iter().map(|x| s(x)).collect())),
        ("data", s(&appdirs::data_dir(cfg, id).to_string_lossy())),
        (
            "session_agent",
            app.session_agent
                .as_ref()
                .map_or(Value::Null, |_| s(&appagent::agent_label(id))),
        ),
        ("txn", s(txn)),
        ("ts", s(rc.str_of("ts").as_deref().unwrap_or(&now))),
        ("by", s("bold-helperd")),
        (
            "upgraded_from",
            obj(vec![
                ("version", s(from)),
                ("txn", json::opt_s(&rc.str_of("txn"))),
            ]),
        ),
        ("upgraded_ts", s(&now)),
    ]);
    carry_over(rc, &mut r);
    r.set("sandbox", sandbox.to_json());
    let requests = match (&manifest, &stg.payload) {
        (Some(m), Some(p)) => apps::package_receipt(m, p),
        _ => Vec::new(),
    };
    for (k, v) in requests.iter().chain(&needs_fields) {
        r.set(k, v.clone());
    }
    undo.push(Undo::VmNet);
    replace_json(undo, &appfiles::receipt_path(cfg, id), &r, "receipt")?;
    // Again, now that a rotate finds a new secret by the receipt (as at an install). A bad one is a red line in step 4.
    pkgneeds::deliver_from_receipt(cfg, id, &r);
    appundo::after_receipts_change(cfg);
    let had_net = rc.field("vm_net").is_some_and(|n| n.as_obj().is_some());
    if had_net || r.field("vm_net").is_some_and(|n| n.as_obj().is_some()) {
        pkgneeds::sync(cfg, None).map_err(appundo::internal("vm_net"))?;
    }

    // 3h. Start the new rows and the new LaunchAgent, but not what a person stopped (the app, or one row).
    undo.push(Undo::StopRows(row_list.clone()));
    if agent_text.is_some() {
        undo.push(Undo::Bootout(id.to_string()));
    }
    for row in &row_list {
        if started && !held.contains(row) {
            undo.start(cfg, row, Budget::for_verb(Some("start")))
                .map_err(|e| (ExitCode::VerifyFailed, "start", e))?;
        } else if !old_rows.contains(row) {
            // New to the supervisor: stopped by request there too.
            apptree::sup_row(cfg, "stop", row).map_err(|e| (ExitCode::VerifyFailed, "stop", e))?;
        }
    }
    if agent_text.is_some() {
        // The stopped marker keeps it down, also at the next login. One that is there with no old agent is left over
        // from an earlier version.
        let down = !started
            || session_row
                .as_ref()
                .and_then(|r| r.str_of("id"))
                .is_some_and(|r| held.contains(&r));
        if down || !old_agent {
            appfiles::set_stopped(cfg, id, down)
                .map_err(|e| appundo::internal("session_row")(e.to_string()))?;
        }
        appundo::start_rows(cfg, id, &[], true, !down)
            .map_err(|e| (ExitCode::VerifyFailed, "start", e))?;
    }

    // 4. Health: every line of the app green, within the wait.
    test_die(cfg, id, "health");
    let (wait, soak, recheck) = if cfg.test_mode {
        let wait = cfg.test_app_wait.unwrap_or(HEALTH_WAIT_TEST);
        (wait, SOAK_TEST, RECHECK_WAIT_TEST)
    } else {
        (HEALTH_WAIT, SOAK, RECHECK_WAIT)
    };
    healthy_within(cfg, cat, id, wait).map_err(|why| (ExitCode::VerifyFailed, "health", why))?;

    // 4b. The soak (module comment, 5): the app runs, then every line is checked again. The old component dir stays until it passes.
    undo.set_head(|h| h.set("phase", s("soak")));
    undo.check("journal")?;
    std::thread::sleep(soak);
    test_die(cfg, id, "soak");
    healthy_within(cfg, cat, id, recheck).map_err(|why| {
        (
            ExitCode::VerifyFailed,
            "soak",
            format!(
                "green at first, then red after {} s: {why}",
                soak.as_secs_f32()
            ),
        )
    })?;
    // Committed: from here a restart only finishes the clean-up.
    undo.set_head(|h| h.set("phase", s("committed")));
    test_die(cfg, id, "commit");

    // 5. The soak passed: the old version's dir goes, unless something still uses it. When `committed` did not reach the
    // disk, a stop before the journal is gone makes the next start roll back, and that needs the old dir: it stays.
    let old_state = match undo.check("journal") {
        Ok(()) => drop_old(cfg, &c.name, from, &c.version),
        Err((_, _, why)) => format!("kept: {why}"),
    };
    let mut out = obj(vec![
        ("app", s(id)),
        ("from", s(from)),
        ("to", s(&c.version)),
        ("component", comp_json),
        ("old_component", s(&old_state)),
        ("rows", arr(row_list.iter().map(|x| s(x)).collect())),
        ("asked", arr(more.iter().map(|x| s(x)).collect())),
        ("reowned", arr(reowned)),
        ("data", s(&appdirs::data_dir(cfg, id).to_string_lossy())),
        ("registry_rows", ni(regen.rows as i64)),
    ]);
    for (k, v) in requests.into_iter().chain(needs_fields) {
        out.set(k, v);
    }
    Ok(Done::Upgraded(out))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_upgrade_keeps_the_apps_user_and_its_tree() {
        let old = bold_proto::json::parse(
            r#"{"user":{"name":"_boldapp2","uid":902},"runs_as":"pool","version":"1"}"#,
        )
        .unwrap();
        let mut new = bold_proto::json::parse(r#"{"version":"2"}"#).unwrap();
        super::carry_over(&old, &mut new);
        assert_eq!(new.str_of("runs_as").as_deref(), Some("pool"));
        assert_eq!(
            new.field("user").and_then(|u| u.str_of("name")).as_deref(),
            Some("_boldapp2")
        );
        assert_eq!(
            new.str_of("version").as_deref(),
            Some("2"),
            "the rest is the new receipt's"
        );
        // An app still in the main tree gets no runs_as.
        let mut plain = bold_proto::json::parse("{}").unwrap();
        super::carry_over(&bold_proto::json::parse("{}").unwrap(), &mut plain);
        assert!(plain.field("runs_as").is_none());
    }

    use super::*;

    fn asks(m: &str) -> Asks {
        asks_of(&json::parse(m).unwrap())
    }

    #[test]
    fn every_grant_key_that_widens_is_asked_and_a_narrowing_is_not() {
        let old = asks(
            r#"{"priority":"normal","rows":[{"id":"a","kind":"server"}],
                "needs":{"backup_exclude":["cell"],"network":{"listen":[1],"outbound":["https"]},
                         "vms":{"macos":1,"net":{"isolate":true,"host_ports":[1]}}}}"#,
        );
        let new = asks(
            r#"{"priority":"critical","rows":[{"id":"a","kind":"server"},{"id":"b","kind":"timer"}],
                "needs":{"backup_exclude":["cell","state"],"network":{"listen":[1],"outbound":["https","iroh"]},
                         "vms":{"macos":1,"net":{"isolate":true,"host_ports":[1,2]}}}}"#,
        );
        let more = asks_more(&old, &new);
        for want in [
            "the data dir state kept out of Time Machine and Spotlight",
            "the Mac's port 2 open to the app's guests",
            "the priority critical (was normal)",
            "a timer row: code that runs on a schedule",
            "outbound iroh traffic",
        ] {
            assert!(more.iter().any(|m| m == want), "{want}: {more:?}");
        }
        assert_eq!(more.len(), 5, "{more:?}");
        // Back the other way nothing is asked: each is less.
        assert_eq!(asks_more(&new, &old), Vec::<String>::new());
        assert_eq!(asks_more(&old, &old), Vec::<String>::new());
    }

    #[test]
    fn a_receipt_without_a_priority_or_timers_fails_safe() {
        let rc = json::parse(
            r#"{"backup_exclude":[{"dir":"cell"}],"vm_net":{"isolate":true,"host_ports":[8495]}}"#,
        )
        .unwrap();
        let old = asks_of_receipt(&rc);
        assert_eq!(old.backup_exclude, vec!["cell".to_string()]);
        assert_eq!(old.host_ports, vec![8495]);
        let new = asks(
            r#"{"priority":"normal","rows":[{"kind":"timer"}],
                "needs":{"backup_exclude":["cell"],"vms":{"macos":1,"net":{"isolate":true,"host_ports":[8495]}}}}"#,
        );
        let more = asks_more(&old, &new);
        assert!(
            more.iter()
                .any(|m| m.starts_with("the priority normal (was unknown)")),
            "{more:?}"
        );
        assert!(
            more.iter().any(|m| m.starts_with("a timer row")),
            "{more:?}"
        );
        assert!(
            !more
                .iter()
                .any(|m| m.contains("Time Machine") || m.contains("guests")),
            "{more:?}"
        );
    }

    #[test]
    fn a_receipt_and_its_manifest_name_the_same_asks_in_the_same_words() {
        let settings = r#""settings":[{"key":"sshd.password","want":"no"}]"#;
        let tcc = r#""tcc":[{"service":"ScreenCapture","row":"mes-hub"}]"#;
        let net = r#"{"isolate":true,"host_ports":[8495,8496]}"#;
        let m = asks(&format!(
            r#"{{{settings},"needs":{{{tcc},"vms":{{"net":{net}}}}}}}"#
        ));
        let rc = json::parse(&format!(r#"{{{settings},{tcc},"vm_net":{net}}}"#)).unwrap();
        let r = asks_of_receipt(&rc);
        assert_eq!(m.settings, ["sshd.password=no"]);
        assert_eq!(m.tcc, ["ScreenCapture for mes-hub"]);
        assert_eq!(m.host_ports, [8495, 8496]);
        assert_eq!(
            (&r.settings, &r.tcc, &r.host_ports),
            (&m.settings, &m.tcc, &m.host_ports)
        );
    }

    #[test]
    fn a_short_sha_is_its_first_12_digits() {
        assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_sha("abc"), "abc");
    }
}

#[cfg(test)]
mod behind_tests {
    use super::*;

    fn b(sha: &str) -> Binding {
        Binding {
            to: "2".into(),
            sha256: sha.into(),
            asks_more: vec!["x".into()],
        }
    }

    #[test]
    fn a_spent_approval_covers_only_what_it_named_and_nothing_when_it_named_none() {
        let want = b("aa");
        let other = b("bb");
        let spent = |approved| apps::Behind {
            person: true,
            spent: true,
            approved,
            by: "person",
        };
        assert!(spent(Some(&want)).covers(&want));
        assert!(!spent(Some(&other)).covers(&want));
        assert!(
            !spent(None).covers(&want),
            "no binding read: covers nothing"
        );
        // A person at a root terminal covers any; no person covers none.
        let tty = apps::Behind {
            person: true,
            spent: false,
            approved: None,
            by: "person",
        };
        assert!(tty.covers(&want));
        assert!(!apps::Behind::default().covers(&want));
    }

    #[test]
    fn an_absent_priority_is_normal() {
        let old = asks_of(&json::parse(r#"{"priority":"background"}"#).unwrap());
        let new = asks_of(&json::parse(r#"{}"#).unwrap());
        assert_eq!(
            asks_more(&old, &new),
            vec!["the priority normal (was background)".to_string()]
        );
        let old = asks_of(&json::parse(r#"{}"#).unwrap());
        let new = asks_of(&json::parse(r#"{"priority":"normal"}"#).unwrap());
        assert!(asks_more(&old, &new).is_empty());
    }
}
