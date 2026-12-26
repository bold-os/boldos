//! The row sandbox (`docs/parts/sandbox.md`): a Seatbelt profile for each native supervisor row of an app.
//!
//! At an app's install, upgrade and sandbox refresh helperd writes one profile per row, `<state>/sandbox/<row>.sb`,
//! from the one template (`bold_proto::sandbox`). The file is root's, 0644, in a root-owned 0755 dir, so the row cannot
//! change it. The row's run and its command probes (`ready.cmd`, `health.cmd`) become
//! `sandbox-exec -f <profile> -D DATA=<path> ... <command>`: every path is a `-D` parameter
//! (`bold_helper_core::rowsandbox`). The row gets its own `TMPDIR` and cache dir in its app's data dir.
//!
//! Not wrapped, by rule: a row the catalogue turns off (`sandbox.off`, with its reason); a row the catalogue names a VM
//! launcher (`sandbox.vm_launcher`) whose run is exactly `<bin>/boldos vm run [options] -- <payload>/<tool> <args>`
//! with the catalogue's tool and arguments, in an app with VM slots (only its run: a command probe on such a row is
//! refused); the session agent and a package's session row (owner LaunchAgents); every row in the workstation profile
//! (its rows run as the owner); and every new row while the release a rollback would go back to cannot read a
//! sandboxed run (`rowsandbox::gate`). A row that already has a profile keeps it while that gate is closed.

use crate::appcatalog::Catalog;
use crate::appundo::{self, StepErr, Undo, Undos};
use crate::tree::{Budget, Tree};
use crate::{appfiles, apptree, exec, rowsandbox as rs, store, Config};
use bold_proto::catalog::App;
use bold_proto::json::{arr, n, obj, s, Value};
use bold_proto::sandbox::{self as sb, Net};
use bold_proto::verify::{Severity, VerifyLine};
use bold_proto::ExitCode;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use rs::{applies, dir, params, profile_path, Gate};

/// How far back the denial read looks, and how long it may take.
pub const DENIAL_WINDOW: &str = "10m";
const DENIAL_TIMEOUT: Duration = Duration::from_secs(8);
/// At most this many denials are named in the verify line.
const DENIALS_SHOWN: usize = 3;
/// The env a wrapped row gets (unless its entry names it): its own temp and cache dirs.
const TMP_ENV: &str = "TMPDIR";
const CACHE_ENV: &str = "XDG_CACHE_HOME";
/// How long a sandbox refresh waits for the rows' verify lines to be green (as `app upgrade`).
pub(crate) const REFRESH_WAIT: Duration = Duration::from_secs(90);
pub(crate) const REFRESH_WAIT_TEST: Duration = Duration::from_secs(2);

/// The ports of the app's profiles: its own catalogue ports (to listen on and to connect to), the ports of the
/// catalogue apps its `sandbox.connect` names, or every port with `sandbox.any_local_port`; and its `sandbox.gpu`.
pub fn net(cat: &Catalog, app: &App) -> Net {
    // The catalogue holds ports as 1..=65535 (`catalog::parse_app`); anything else is dropped, never widened.
    let ports = |a: &App| -> Vec<u16> {
        a.ports
            .iter()
            .filter_map(|p| u16::try_from(*p).ok())
            .filter(|p| *p > 0)
            .collect()
    };
    let mut connect = ports(app);
    for other in &app.sandbox.connect {
        if let Some(o) = cat.app(other) {
            connect.extend(ports(o));
        }
    }
    Net {
        bind: ports(app),
        connect,
        any: app.sandbox.any_local_port.is_some(),
        gpu: app.sandbox.gpu.is_some(),
    }
}

/// The profile text of one row: the app's ports, and the idle-clock rules for an on-demand row.
pub fn profile_text(cat: &Catalog, app: &App, row: &Value) -> String {
    sb::render(&net(cat, app), row.field("onDemand").is_some())
}

/// The package payload root of an installed app (`${package}` resolved): its receipt's component dir and payload.
pub fn pkg_root_of(receipt: &Value) -> Option<PathBuf> {
    let dir = receipt.field("component")?.str_of("dir")?;
    let payload = receipt
        .field("package")
        .and_then(|p| p.str_of("payload"))
        .unwrap_or_default();
    Some(if payload.is_empty() {
        PathBuf::from(dir)
    } else {
        Path::new(&dir).join(payload)
    })
}

/// The options of `boldos vm run` a launcher row may pass before `--`, each with a value. Not `--link`: it names a
/// host socket path for the guest.
const VM_OPTS: [&str; 3] = ["--app", "--timeout", "--mem-mb"];

/// Is `run` the VM launcher row the catalogue names: exactly `<bin>/boldos vm run [options] -- <payload>/<tool> <args>`
/// with the catalogue's tool and arguments word for word, in a package app whose grant has VM slots? Err: why not.
/// The catalogue's `vm_launcher` key decides that a row is one; this checks that its run is what the key names, so a
/// manifest cannot run anything else with no profile, nor give the tool other arguments (a shared host dir, a command
/// run on the host). `--app`, when given, is the app's own id.
pub fn vm_check(
    cfg: &Config,
    app: &App,
    row: &str,
    run: &[String],
    pkg_root: Option<&Path>,
) -> Result<String, String> {
    let Some(cmd) = app.sandbox.vm_command(row) else {
        return Err("the catalogue does not name it a VM launcher".into());
    };
    if app.package.as_ref().map_or(0, |p| p.grant.vm_slots) < 1 {
        return Err("the app's grant has no VM slots".into());
    }
    let launcher = cfg.boldos_root.join("bin/boldos");
    if run.first().map(Path::new) != Some(launcher.as_path()) {
        return Err(format!(
            "run[0] is not this release's {}",
            launcher.display()
        ));
    }
    if run.get(1..3) != Some(&["vm".to_string(), "run".to_string()][..]) {
        return Err("the run is not 'boldos vm run'".into());
    }
    let Some(root) = pkg_root else {
        return Err("the package's payload dir is not known".into());
    };
    let mut i = 3;
    loop {
        match run.get(i).map(String::as_str) {
            Some("--") => break,
            Some(o) if VM_OPTS.contains(&o) => {
                let Some(v) = run.get(i + 1) else {
                    return Err(format!("the option {o} has no value"));
                };
                if o == "--app" && v != &app.id {
                    return Err(format!("--app {v} is not the app's own id ({})", app.id));
                }
                i += 2;
            }
            Some(o) => {
                return Err(format!(
                    "the option {o} of boldos vm run is not one a launcher row may pass ({})",
                    VM_OPTS.join(", ")
                ))
            }
            None => return Err("the run has no command after --".into()),
        }
    }
    let mut want = vec![root.join(&cmd[0]).to_string_lossy().into_owned()];
    want.extend(cmd[1..].iter().cloned());
    if run[i + 1..] != want[..] {
        return Err(format!(
            "the command after -- is '{}', not the catalogue's '{}'",
            run[i + 1..].join(" "),
            want.join(" ")
        ));
    }
    Ok(format!(
        "a VM launcher: boldos vm run starts '{}' as the catalogue pins it. The launcher and the tool are host processes with no profile (the uid is their wall)",
        cmd.join(" ")
    ))
}

/// What one install, upgrade or refresh decided for the app's rows: kept in its receipt (`sandbox`), so verify knows
/// which rows should have a profile, and a removal finds the profiles even after the fragment is gone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub profiles: Vec<PathBuf>,
    /// Rows with no profile, and why (the catalogue's `off`, a VM launcher).
    pub unwrapped: Vec<(String, String)>,
    /// No row has a profile: the reader gate is closed (`rowsandbox::gate`), or the workstation profile.
    pub deferred: Option<String>,
}

impl Summary {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("template", n(f64::from(sb::VERSION))),
            (
                "profiles",
                arr(self
                    .profiles
                    .iter()
                    .map(|p| s(&p.to_string_lossy()))
                    .collect()),
            ),
            (
                "unwrapped",
                Value::Obj(
                    self.unwrapped
                        .iter()
                        .map(|(r, w)| (r.clone(), s(w)))
                        .collect(),
                ),
            ),
            ("deferred", self.deferred.as_deref().map_or(Value::Null, s)),
        ])
    }
}

/// One row's plan: the row as it goes into the fragment, and its profile (path, text) when it has one.
pub(crate) struct Planned {
    pub(crate) row: Value,
    pub(crate) profile: Option<(PathBuf, String)>,
    dirs: Vec<PathBuf>,
}

fn set_words(row: &mut Value, field: &str, words: &[String]) {
    let a = arr(words.iter().map(|x| s(x)).collect());
    if field == "run" {
        row.set("run", a);
    } else if let Some(mut p) = row.field(field).cloned() {
        p.set("cmd", a);
        row.set(field, p);
    }
}

/// The plan of the app's rows (`rows`: resolved, unwrapped, as they go into the fragment). Pure but for the reader
/// gate's read of the `previous` link. A gate that cannot be read refuses (`Gate::Unknown`); a closed gate keeps the
/// rows as given (the caller must not pass rows it unwrapped: `refresh` and `rewrap_fragment` keep wrapped rows then).
pub(crate) fn plan(
    cfg: &Config,
    cat: &Catalog,
    app: &App,
    rows: &[Value],
    pkg_root: Option<&Path>,
) -> Result<(Vec<Planned>, Summary), StepErr> {
    let mut sum = Summary::default();
    let keep = |rows: &[Value]| -> Vec<Planned> {
        rows.iter()
            .map(|r| Planned {
                row: r.clone(),
                profile: None,
                dirs: Vec::new(),
            })
            .collect()
    };
    if !applies(cfg) {
        sum.deferred = Some("the workstation profile runs no row in a profile".into());
        return Ok((keep(rows), sum));
    }
    match rs::gate(cfg) {
        Gate::Open => {}
        Gate::Closed(why) => {
            sum.deferred = Some(why);
            return Ok((keep(rows), sum));
        }
        Gate::Unknown(why) => return Err((ExitCode::StateConflict, "sandbox", why)),
    }
    let bad = |id: &str, e: String| (ExitCode::Internal, "sandbox", format!("row {id}: {e}"));
    let mut out = Vec::new();
    for r in rows {
        let Some(id) = r.str_of("id") else {
            out.push(Planned {
                row: r.clone(),
                profile: None,
                dirs: Vec::new(),
            });
            continue;
        };
        // Every command as it runs: a word that is not a string is refused, never dropped.
        let mut cmds = Vec::new();
        for f in rs::WRAPPED_FIELDS {
            cmds.push((f, rs::words_strict(r, f).map_err(|e| bad(&id, e))?));
        }
        let run = cmds[0].1.clone();
        if cmds.iter().any(|(_, w)| sb::split(w).is_some()) {
            return Err(bad(
                &id,
                format!("a command already starts with {}", sb::SANDBOX_EXEC),
            ));
        }
        if let Some(why) = app.sandbox.off_reason(&id) {
            sum.unwrapped.push((
                id.clone(),
                format!("the catalogue starts it with no profile: {why}"),
            ));
            out.push(Planned {
                row: r.clone(),
                profile: None,
                dirs: Vec::new(),
            });
            continue;
        }
        // A VM launcher the catalogue names, and its run is that launcher: its run has no profile. Only its run: a
        // command probe of the row is the vendor's program, so the row may have none. Any other run is wrapped.
        if let Ok(why) = vm_check(cfg, app, &id, &run, pkg_root) {
            if let Some((f, _)) = cmds.iter().skip(1).find(|(_, w)| !w.is_empty()) {
                return Err((
                    ExitCode::RefusedByPolicy,
                    "sandbox",
                    format!("row {id}: a VM launcher row starts with no profile, so its {f} must be a port or http probe, not a command"),
                ));
            }
            sum.unwrapped.push((id.clone(), why));
            out.push(Planned {
                row: r.clone(),
                profile: None,
                dirs: Vec::new(),
            });
            continue;
        }
        let path = profile_path(cfg, &id);
        let ps = params(cfg, &app.id, &id);
        let mut row = r.clone();
        for (f, w) in &cmds {
            if w.is_empty() {
                continue;
            }
            let wrapped = sb::wrap(&path.to_string_lossy(), &ps, w)
                .map_err(|e| bad(&id, format!("{f}: {e}")))?;
            set_words(&mut row, f, &wrapped);
        }
        // The row's own temp and cache dirs: the profile opens no shared one. Its command probes get them too.
        let (tmp, cache) = (
            rs::tmp_dir(cfg, &app.id, &id),
            rs::cache_dir(cfg, &app.id, &id),
        );
        let mut env = match row.field("env") {
            Some(Value::Obj(kv)) => kv.clone(),
            _ => Vec::new(),
        };
        for (k, d) in [(TMP_ENV, &tmp), (CACHE_ENV, &cache)] {
            if !env.iter().any(|(x, _)| x == k) {
                env.push((k.to_string(), s(&d.to_string_lossy())));
            }
        }
        row.set("env", Value::Obj(env));
        // The row as regen will check it: its own profile and paths, every probe wrapped, each program under a root.
        if let Some(e) = rs::check_row(cfg, Some(&app.id), &row).into_iter().next() {
            return Err((ExitCode::RefusedByPolicy, "sandbox", e));
        }
        let text = profile_text(cat, app, r);
        sum.profiles.push(path.clone());
        out.push(Planned {
            row,
            profile: Some((path, text)),
            dirs: vec![tmp, cache],
        });
    }
    Ok((out, sum))
}

/// Write the profile of each row in `rows` (resolved, as they go into the fragment), wrap its run and command probes,
/// and make its temp and cache dirs. The undo of each profile write is pushed: a removal at install, the old text at
/// upgrade (`Undo::Restore`). `pkg_root`: the package's payload dir (`${package}`), for a VM launcher row.
pub(crate) fn wrap_rows(
    cfg: &Config,
    cat: &Catalog,
    app: &App,
    rows: &mut [Value],
    pkg_root: Option<&Path>,
    undo: &mut Undos,
) -> Result<Summary, StepErr> {
    let (planned, sum) = plan(cfg, cat, app, rows, pkg_root)?;
    apply(cfg, &app.id, rows, planned, undo)?;
    Ok(sum)
}

/// Make the plan's dirs, write its profiles (each with its undo), and put its rows in `rows`.
pub(crate) fn apply(
    cfg: &Config,
    app: &str,
    rows: &mut [Value],
    planned: Vec<Planned>,
    undo: &mut Undos,
) -> Result<(), StepErr> {
    let dirs: Vec<PathBuf> = planned.iter().flat_map(|p| p.dirs.clone()).collect();
    if !dirs.is_empty() {
        appundo::mkdir_as_rows(cfg, app, &dirs).map_err(|e| (ExitCode::Internal, "sandbox", e))?;
    }
    for (slot, p) in rows.iter_mut().zip(planned) {
        if let Some((path, text)) = &p.profile {
            write_profile(cfg, path, text, undo).map_err(|e| {
                (
                    ExitCode::Internal,
                    "sandbox",
                    format!("{}: {e}", path.display()),
                )
            })?;
        }
        *slot = p.row;
    }
    Ok(())
}

fn write_profile(cfg: &Config, path: &Path, text: &str, undo: &mut Undos) -> Result<(), String> {
    let d = dir(cfg);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&d)
        .map_err(|e| format!("{}: {e}", d.display()))?;
    let m = fs::symlink_metadata(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    if !m.is_dir() || (!cfg.test_mode && m.uid() != 0) || m.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must be a root-owned dir that only root can write",
            d.display()
        ));
    }
    undo.push(Undo::Restore(
        path.to_path_buf(),
        fs::read_to_string(path).ok(),
    ));
    store::write_owned(path, text.as_bytes(), 0o644, !cfg.test_mode, true, |_| {
        Ok(())
    })
}

/// A row as it was before `plan` wrapped it: the program after each wrapper, and the env helperd added taken out.
/// None when a wrapper is malformed (a refresh refuses it).
fn unwrap_row(cfg: &Config, app: &str, row: &Value) -> Option<Value> {
    let mut r = row.clone();
    let id = row.str_of("id").unwrap_or_default();
    for f in rs::WRAPPED_FIELDS {
        let w = rs::words_strict(row, f).ok()?;
        match sb::split(&w) {
            None => {}
            Some(Err(_)) => return None,
            Some(Ok(x)) => {
                let inner = x.run.to_vec();
                set_words(&mut r, f, &inner);
            }
        }
    }
    let ours = [
        (TMP_ENV, rs::tmp_dir(cfg, app, &id)),
        (CACHE_ENV, rs::cache_dir(cfg, app, &id)),
    ];
    if let Some(Value::Obj(kv)) = r.field("env").cloned() {
        let kept: Vec<(String, Value)> = kv
            .into_iter()
            .filter(|(k, v)| {
                !ours
                    .iter()
                    .any(|(ek, d)| k == ek && v.as_str() == Some(&*d.to_string_lossy()))
            })
            .collect();
        r.set("env", Value::Obj(kept));
    }
    Some(r)
}

/// The rows of a fragment document.
fn rows_of(doc: &Value) -> Vec<Value> {
    doc.field("rows")
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default()
}

/// The profiles of the wrapped rows of a fragment document (run and command probes), each once.
pub fn profiles_of(doc: &Value) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for r in rows_of(doc) {
        for f in rs::WRAPPED_FIELDS {
            if let Some(Ok(w)) = sb::split(&rs::words(&r, f)) {
                let p = PathBuf::from(w.profile);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// `app.upgrade` and a refresh: remove the profiles of the old fragment's rows that the new one no longer wraps, each
/// with its undo (the old text comes back on a rollback).
pub(crate) fn drop_stale(
    cfg: &Config,
    old: Option<&Value>,
    new: &Value,
    undo: &mut Undos,
) -> Result<(), StepErr> {
    let d = dir(cfg);
    let keep = profiles_of(new);
    for p in old.map(profiles_of).unwrap_or_default() {
        if keep.contains(&p) || p.parent() != Some(d.as_path()) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&p) {
            undo.push(Undo::Restore(p.clone(), Some(text)));
            fs::remove_file(&p).map_err(|e| {
                (
                    ExitCode::Internal,
                    "sandbox",
                    format!("{}: {e}", p.display()),
                )
            })?;
        }
    }
    Ok(())
}

/// The profiles an installed app may have: those its fragment names, those its receipt records, and the profile path of
/// each of its rows. Only `<state>/sandbox/<row>.sb` of a row of the app counts: a path elsewhere is never removed.
pub fn inventory(
    cfg: &Config,
    frag: Option<&Value>,
    receipt: Option<&Value>,
    rows: &[String],
) -> Vec<PathBuf> {
    let d = dir(cfg);
    let mut all: Vec<PathBuf> = frag.map(profiles_of).unwrap_or_default();
    all.extend(
        receipt
            .and_then(|r| r.field("sandbox"))
            .and_then(|x| x.field("profiles"))
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from),
    );
    all.extend(rows.iter().map(|r| profile_path(cfg, r)));
    let mut out: Vec<PathBuf> = Vec::new();
    for p in all {
        let named_row = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(sb::EXT))
            .is_some_and(|r| rows.iter().any(|x| x == r) || frag.is_some_and(|f| frag_has(f, r)));
        if p.parent() == Some(d.as_path()) && named_row && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn frag_has(doc: &Value, row: &str) -> bool {
    rows_of(doc)
        .iter()
        .any(|r| r.str_of("id").as_deref() == Some(row))
}

/// Remove an app's profiles (`app remove`, after the supervisor has dropped its rows). Returns a note per failure.
pub fn remove_profiles(profiles: &[PathBuf]) -> Vec<String> {
    profiles
        .iter()
        .filter_map(|p| match fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Some(format!("{}: {e}", p.display()))
            }
            _ => None,
        })
        .collect()
}

// ── the refresh ───────────────────────────────────────────────────────────────────────────────────

/// The rows the app's fragment must hold: its installed rows (`appfiles::installed_rows`), less a package's session row
/// (an owner LaunchAgent, never in the fragment).
fn expected_rows(cfg: &Config, app: &App) -> Vec<String> {
    let session = appfiles::receipt(cfg, &app.id)
        .as_ref()
        .and_then(crate::pkgsession::row_of)
        .map(|(id, _)| id);
    appfiles::installed_rows(cfg, app)
        .into_iter()
        .filter(|r| Some(r) != session.as_ref())
        .collect()
}

/// A fragment's rows as they were before `plan` wrapped them. Err: a wrapper is malformed, or a command is not a list
/// of strings.
pub(crate) fn unwrap_rows(cfg: &Config, app: &str, doc: &Value) -> Result<Vec<Value>, StepErr> {
    rows_of(doc)
        .iter()
        .map(|r| unwrap_row(cfg, app, r))
        .collect::<Option<_>>()
        .ok_or_else(|| {
            (
                ExitCode::StateConflict,
                "sandbox",
                "a row's command starts with sandbox-exec in another shape, or is not a list of strings".to_string(),
            )
        })
}

/// The plan a refresh would write for the app now: the fragment's rows, unwrapped, then planned again.
fn replanned(
    cfg: &Config,
    cat: &Catalog,
    app: &App,
    doc: &Value,
    pkg_root: Option<&Path>,
) -> Result<(Vec<Planned>, Summary), StepErr> {
    let rows = unwrap_rows(cfg, &app.id, doc)?;
    plan(cfg, cat, app, &rows, pkg_root)
}

/// Why the app's row sandbox differs from what this release writes (a refresh would change it), or empty: a row with
/// another run, env or probe; a profile missing or with other text. Empty while the reader gate is closed (a refresh
/// may change nothing then). Err: the state is not one a refresh can read (no fragment, a row of the app missing
/// from it, a malformed wrapper, a gate that cannot be read), so it is never `up_to_date`.
pub fn drift(cfg: &Config, cat: &Catalog, app: &App) -> Result<Vec<String>, String> {
    let expected = expected_rows(cfg, app);
    let Some(doc) = store::read_json(&apptree::fragment_path(cfg, &app.id)) else {
        if expected.is_empty() {
            return Ok(Vec::new());
        }
        return Err(
            "the app's registry fragment is missing or unreadable: boldos app remove, then install"
                .into(),
        );
    };
    let ids: Vec<String> = rows_of(&doc)
        .iter()
        .filter_map(|r| r.str_of("id"))
        .collect();
    if let Some(r) = expected.iter().find(|r| !ids.contains(r)) {
        return Err(format!(
            "the app's registry fragment has no row {r}: boldos app remove, then install"
        ));
    }
    if applies(cfg) {
        match rs::gate(cfg) {
            Gate::Open => {}
            Gate::Closed(_) => return Ok(Vec::new()),
            Gate::Unknown(why) => return Err(why),
        }
    }
    let rc = appfiles::receipt(cfg, &app.id);
    let root = rc.as_ref().and_then(pkg_root_of);
    let (planned, _) = replanned(cfg, cat, app, &doc, root.as_deref()).map_err(|(_, _, e)| e)?;
    let mut out = Vec::new();
    for (now, want) in rows_of(&doc).iter().zip(&planned) {
        let id = now.str_of("id").unwrap_or_default();
        if now != &want.row {
            out.push(format!("row {id}: its run, probes or env differ"));
        }
        if let Some((path, text)) = &want.profile {
            if fs::read_to_string(path).ok().as_deref() != Some(text.as_str()) {
                out.push(format!(
                    "row {id}: its profile is missing or has other text"
                ));
            }
        }
    }
    Ok(out)
}

/// The process of a row the supervisor runs now: its pid and its start time (a pid can be reused). None: no process.
pub(crate) fn generation(children: &[Value], row: &str) -> Option<(i64, String)> {
    let kid = children
        .iter()
        .find(|c| c.str_of("id").as_deref() == Some(row))?;
    let pid = kid.field("pid").and_then(Value::as_i64)?;
    Some((pid, kid.str_of("startTime").unwrap_or_default()))
}

/// The LAN fragment's loopback copy for `expose.lan` and `expose.off`: the rows unwrapped and planned again with this
/// release's profiles, so an old copy (made before the row sandbox, or before an upgrade) never comes back as it was.
/// The profiles are written, with their undo; the summary is for the app receipt. While the reader gate is closed the
/// copy is kept as it is (a wrapper in it must be the row's own): a profile is never stripped, and none is added; the
/// summary is None then. Err: a malformed wrapper, or a gate that cannot be read.
pub(crate) fn rewrap_fragment(
    cfg: &Config,
    cat: &Catalog,
    app: &App,
    doc: &Value,
    undo: &mut Undos,
) -> Result<(Value, Option<Summary>), StepErr> {
    if applies(cfg) {
        match rs::gate(cfg) {
            Gate::Open => {}
            Gate::Unknown(why) => return Err((ExitCode::StateConflict, "sandbox", why)),
            Gate::Closed(_) => {
                if let Some(e) = rows_of(doc)
                    .iter()
                    .flat_map(|r| rs::check_row(cfg, Some(&app.id), r))
                    .next()
                {
                    return Err((ExitCode::StateConflict, "sandbox", e));
                }
                return Ok((doc.clone(), None));
            }
        }
    }
    let mut rows = unwrap_rows(cfg, &app.id, doc)?;
    let root = appfiles::receipt(cfg, &app.id).and_then(|r| pkg_root_of(&r));
    let sum = wrap_rows(cfg, cat, app, &mut rows, root.as_deref(), undo)?;
    Ok((
        obj(vec![("format", store::ni(1)), ("rows", arr(rows))]),
        Some(sum),
    ))
}

// ── verify ────────────────────────────────────────────────────────────────────────────────────────

fn line(check: String, want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine::new("apps", check, want, got, ok, detail)
}

fn info(check: String, got: &str, detail: &str) -> VerifyLine {
    VerifyLine {
        severity: Severity::Low,
        ..line(check, "info", got, false, detail)
    }
}

/// The rows of a registry document by id, with their run. Err: why it was not read.
fn runs_of(doc: &Value) -> Vec<(String, Vec<String>)> {
    rows_of(doc)
        .iter()
        .filter_map(|r| Some((r.str_of("id")?, rs::words(r, "run"))))
        .collect()
}

/// The merged registry of the app's own tree (root's own file, in helperd's state): `registry.json`, or `apps.json` for
/// an app in the apps tree.
fn merged_runs(cfg: &Config, app: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let p = Tree::of_app(cfg, app).registry_path(cfg);
    store::read_json(&p)
        .map(|d| runs_of(&d))
        .ok_or_else(|| format!("{} is missing or does not parse", p.display()))
}

/// The supervisor's own registry: a file in `_boldsvc`'s state, so it is read as `guard::sup_file` reads one
/// (`safe_read`: no link followed, no FIFO waited on, one link, `_boldsvc`'s, at most 4 MiB). For an app in the apps
/// tree, that tree's file under `/var/boldos-apps`, root's (the test's own uid in test mode).
fn supervisor_runs(cfg: &Config, app: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let tree = Tree::of_app(cfg, app);
    let p = tree.sup_dir(cfg).join("registry.json");
    let owner = tree
        .writer(cfg)
        .ok_or("the supervisor's uid is not known")?;
    let (text, _) = crate::safe_read::read_to_string(&p, owner, 4 << 20).map_err(|e| {
        let why = match e {
            crate::safe_read::Refused::Absent => "missing".to_string(),
            crate::safe_read::Refused::Unsafe(w) => w,
            crate::safe_read::Refused::Io(e) => e.to_string(),
        };
        format!("{}: {why}", p.display())
    })?;
    bold_proto::json::parse(&text)
        .map(|d| runs_of(&d))
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// The `sandbox.<row>` lines of an installed app, from its fragment, its receipt, the merged registry, the supervisor's
/// own registry and its children (`runDigest` and `profileDigest`: the run and the profile each running pid started
/// from, bound to the pid and its start time).
///
/// Green: the row starts through `sandbox-exec` with a root-owned profile that only root can write, with the text and
/// paths this release writes; every command probe is wrapped the same way; the merged registry and the supervisor's
/// registry have that run; and a running process started from that run and that profile text. A row with no process
/// (stopped, an idle on-demand row, a timer between runs) needs no start record. Red: a wrapped row whose profile is
/// missing (`sandbox-exec` cannot start it), not root's or writable by others; a run or a probe in another shape; a
/// registry that is missing, unreadable or has another run; a supervisor that did not answer; a running process with
/// no start record, or one from another run or profile text; a row with no profile that should have one (its receipt
/// is of this template and no rule exempts it); a row of the app missing from its fragment; a missing fragment. Info,
/// never red: a profile with other text than this release writes (another template), a row with no profile by rule
/// (`off`, a VM launcher) and why, a row installed before the row sandbox, and a deferred sandbox (the reader gate),
/// each with the command that installs the profile.
pub fn lines(
    cfg: &Config,
    cat: &Catalog,
    app: &App,
    children: Option<&[Value]>,
) -> Vec<VerifyLine> {
    let id = app.id.as_str();
    let rc = appfiles::receipt(cfg, id);
    let Some(doc) = store::read_json(&apptree::fragment_path(cfg, id)) else {
        if rc.is_some() && !appfiles::installed_rows(cfg, app).is_empty() {
            return vec![line(
                format!("sandbox.{id}"),
                "fragment",
                "missing",
                false,
                "the app is installed but its registry fragment is missing or unreadable: boldos app remove, then install",
            )];
        }
        return Vec::new();
    };
    let refresh = format!("boldos app upgrade {id}");
    let rsum = rc.as_ref().and_then(|r| r.field("sandbox")).cloned();
    let template = rsum
        .as_ref()
        .and_then(|x| x.field("template"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    // Deferred: the gate now, or the install's own record of a closed gate (then the gate opened since).
    let deferred = match rs::gate(cfg) {
        Gate::Closed(why) | Gate::Unknown(why) => {
            Some(format!("{why}; then {refresh} installs its profile"))
        }
        Gate::Open => rsum
            .as_ref()
            .and_then(|x| x.str_of("deferred"))
            .map(|_| format!("gate open: {refresh}")),
    };
    let root = rc.as_ref().and_then(pkg_root_of);
    let merged = merged_runs(cfg, &app.id);
    let supd = supervisor_runs(cfg, &app.id);
    let mut out = Vec::new();
    let ids: Vec<String> = rows_of(&doc)
        .iter()
        .filter_map(|r| r.str_of("id"))
        .collect();
    for r in expected_rows(cfg, app).iter().filter(|r| !ids.contains(r)) {
        out.push(line(
            format!("sandbox.{r}"),
            "profile",
            "missing",
            false,
            &format!("the row is not in the app's registry fragment: {refresh}, or boldos app remove, then install"),
        ));
    }
    for row in rows_of(&doc) {
        let Some(rid) = row.str_of("id") else {
            continue;
        };
        let check = format!("sandbox.{rid}");
        let run = match rs::words_strict(&row, "run") {
            Ok(r) => r,
            Err(e) => {
                out.push(line(check, "profile", "malformed", false, &e));
                continue;
            }
        };
        let w = match sb::split(&run) {
            Some(Err(e)) => {
                out.push(line(check, "profile", "malformed", false, &e));
                continue;
            }
            Some(Ok(w)) => w,
            None => {
                if !applies(cfg) {
                    continue;
                }
                if let Some(why) = app.sandbox.off_reason(&rid) {
                    out.push(info(
                        check,
                        "off",
                        &format!("the catalogue starts it with no profile: {why}"),
                    ));
                } else if app.sandbox.vm_command(&rid).is_some() {
                    let probe = rs::WRAPPED_FIELDS[1..]
                        .iter()
                        .find(|f| !rs::words(&row, f).is_empty());
                    match (vm_check(cfg, app, &rid, &run, root.as_deref()), probe) {
                        (Ok(_), Some(f)) => out.push(line(
                            check,
                            "profile",
                            "unwrapped",
                            false,
                            &format!("a VM launcher row has a {f} command, which runs with no profile: {refresh}"),
                        )),
                        (Ok(why), None) => out.push(info(check, "vm_launcher", &why)),
                        (Err(why), _) => out.push(line(
                            check,
                            "profile",
                            "unwrapped",
                            false,
                            &format!("it starts with no profile, and its run is not the VM launcher the catalogue names ({why}): {refresh}"),
                        )),
                    }
                } else if let Some(why) = &deferred {
                    out.push(info(check, "deferred", why));
                } else if template < i64::from(sb::VERSION) {
                    out.push(info(
                        check,
                        "none",
                        &format!(
                            "installed before the row sandbox: {refresh} installs its profile"
                        ),
                    ));
                } else {
                    out.push(line(
                        check,
                        "profile",
                        "unwrapped",
                        false,
                        &format!("it starts with no profile, and no rule of its catalogue entry lets it: {refresh}"),
                    ));
                }
                continue;
            }
        };
        let path = Path::new(w.profile);
        let meta = fs::symlink_metadata(path);
        let bad = match &meta {
            Err(_) => Some((
                "missing",
                "the row cannot start: sandbox-exec cannot read its profile",
            )),
            Ok(m) if !m.is_file() => Some(("not_a_file", "the profile must be a plain file")),
            Ok(m) if !cfg.test_mode && m.uid() != 0 => {
                Some(("not_root", "the profile must be root's"))
            }
            Ok(m) if m.mode() & 0o022 != 0 => Some(("writable", "only root may write the profile")),
            Ok(_) => None,
        };
        if let Some((got, why)) = bad {
            out.push(line(
                check,
                "profile",
                got,
                false,
                &format!("{why}: {}", path.display()),
            ));
            continue;
        }
        // The run and every command probe: the row's own profile and paths, each program under a root.
        if let Some(e) = rs::check_row(cfg, Some(id), &row).into_iter().next() {
            out.push(line(check, "profile", "wrong_paths", false, &e));
            continue;
        }
        // What runs: the merged registry, the supervisor's own copy (it keeps the previous one when a new one does not
        // parse) and the running pid's start must all have this run, and the start this profile.
        let stale = |runs: &Result<Vec<(String, Vec<String>)>, String>,
                     got: &str|
         -> Option<(String, String)> {
            match runs {
                Err(e) => Some((format!("{got}_unread"), e.clone())),
                Ok(v) => match v.iter().find(|(i, _)| i == &rid) {
                    Some((_, r)) if r == &run => None,
                    Some(_) => Some((format!("{got}_stale"), "another run".into())),
                    None => Some((format!("{got}_stale"), "no such row".into())),
                },
            }
        };
        if let Some((got, how)) = stale(&merged, "registry") {
            out.push(line(
                check,
                "profile",
                &got,
                false,
                &format!("the merged registry: {how}: boldos verify registry"),
            ));
            continue;
        }
        if let Some((got, how)) = stale(&supd, "supervisor") {
            out.push(line(
                check,
                "profile",
                &got,
                false,
                &format!("the supervisor's registry: {how}: it did not take the last reload, or it cannot be read"),
            ));
            continue;
        }
        let bytes = fs::read(path).unwrap_or_default();
        let Some(list) = children else {
            out.push(line(
                check,
                "profile",
                "unverified",
                false,
                "bold-sup status did not answer, so what runs is not known",
            ));
            continue;
        };
        let kid = list
            .iter()
            .find(|c| c.str_of("id").as_deref() == Some(rid.as_str()));
        let Some(kid) = kid else {
            out.push(line(
                check,
                "profile",
                "unverified",
                false,
                "the supervisor's status does not list the row, so what runs is not known",
            ));
            continue;
        };
        // A process runs: its start record must say this run and this profile text. No process: nothing to check.
        if kid.field("pid").and_then(Value::as_i64).is_some() {
            let got = (kid.str_of("runDigest"), kid.str_of("profileDigest"));
            let bad = match got {
                (Some(r), Some(p)) if r == sb::run_digest(&run) && p == sb::file_digest(&bytes) => None,
                (Some(r), _) if r != sb::run_digest(&run) => Some((
                    "started_stale",
                    format!("the running process started from another run (an older one): boldos svc restart {rid}"),
                )),
                (Some(_), Some(_)) => Some((
                    "profile_stale",
                    format!("the running process started with another profile text than the one on disk: boldos svc restart {rid}"),
                )),
                _ => Some((
                    "unverified",
                    format!("the running process has no start record that is its own (pid and start time), so what it runs is not known: boldos svc restart {rid}"),
                )),
            };
            if let Some((got, why)) = bad {
                out.push(line(check, "profile", got, false, &why));
                continue;
            }
        }
        let text = String::from_utf8_lossy(&bytes);
        let want_text = profile_text(cat, app, &row);
        if text == want_text && app.sandbox.off_reason(&rid).is_none() {
            out.push(line(
                check,
                "profile",
                "profile",
                true,
                &path.to_string_lossy(),
            ));
            continue;
        }
        let why = if app.sandbox.off_reason(&rid).is_some() {
            "the catalogue now starts this row with no profile".to_string()
        } else if sb::version_of(&text) != Some(sb::VERSION) {
            format!(
                "the profile is template {}, this release writes {}",
                sb::version_of(&text).map_or_else(|| "unknown".into(), |v| v.to_string()),
                sb::VERSION
            )
        } else {
            "the profile's ports or its GPU rule differ from what this release writes".to_string()
        };
        out.push(info(
            check,
            "differs",
            &format!("{why}: {refresh} writes it"),
        ));
    }
    out
}

/// The program names of the wrapped rows of every installed app: what a Sandbox log line names (the process name).
fn wrapped_programs(cfg: &Config) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for id in appfiles::installed_ids(cfg) {
        let Some(doc) = store::read_json(&apptree::fragment_path(cfg, &id)) else {
            continue;
        };
        for row in rows_of(&doc) {
            let run = rs::words(&row, "run");
            if let (Some(rid), Some(Ok(w))) = (row.str_of("id"), sb::split(&run)) {
                if let Some(name) = w.run.first().and_then(|p| Path::new(p).file_name()) {
                    out.push((rid, name.to_string_lossy().into_owned()));
                }
            }
        }
    }
    out
}

/// One Sandbox log message: `Sandbox: <process>(<pid>) deny(<n>) <operation> <argument>`. Returns the process name and
/// the rest after `deny(n) `.
pub fn parse_denial(msg: &str) -> Option<(&str, &str)> {
    let rest = &msg[msg.find("Sandbox: ")? + "Sandbox: ".len()..];
    let open = rest.find('(')?;
    let name = &rest[..open];
    let after = &rest[open..];
    let d = after.find(") deny(")?;
    let tail = &after[d + ") deny(".len()..];
    let what = &tail[tail.find(") ")? + 2..];
    Some((name, what.trim()))
}

/// Does a log line's process name name this program? The kernel keeps at most 16 bytes of the name.
fn names(proc_name: &str, program: &str) -> bool {
    proc_name == program || (proc_name.len() >= 15 && program.starts_with(proc_name))
}

/// `sandbox.denials`: the Sandbox denials in the last `DENIAL_WINDOW` whose process name is a wrapped row's program
/// name, from `log show`. Best effort and info, never red: the match is by name, so it can count another process of
/// that name and miss a child with another name; the log keeps few Sandbox lines (`docs/parts/sandbox.md`, "Measured");
/// and the read is cut at the runner's output limit, which the line then says. Read only for `Budget::Short`
/// (`boldos verify`): an update's health does not wait for it.
pub fn denial_line(cfg: &Config, budget: Budget) -> Option<VerifyLine> {
    if cfg.log.as_os_str().is_empty() || !matches!(budget, Budget::Short) {
        return None;
    }
    let progs = wrapped_programs(cfg);
    if progs.is_empty() {
        return None;
    }
    let check = "sandbox.denials".to_string();
    let mut cmd = std::process::Command::new(&cfg.log);
    cmd.args([
        "show",
        "--last",
        DENIAL_WINDOW,
        "--style",
        "compact",
        "--predicate",
        "sender == \"Sandbox\" AND eventMessage CONTAINS \" deny(\"",
    ])
    .env_clear()
    .env("PATH", exec::PATH);
    let o = exec::run_command(cmd, DENIAL_TIMEOUT);
    if !o.success() {
        return Some(info(check, "unread", &format!("log show {}", o.why())));
    }
    let mut hits: Vec<String> = Vec::new();
    for l in o.stdout.lines() {
        let Some((name, what)) = parse_denial(l) else {
            continue;
        };
        if let Some((row, _)) = progs.iter().find(|(_, p)| names(name, p)) {
            hits.push(format!("{row}: {what}"));
        }
    }
    let cut = if o.cut() {
        "; the log read was cut, so there may be more"
    } else {
        ""
    };
    let note = format!("best effort, by process name; macOS keeps few Sandbox lines, so none here does not prove none happened{cut}");
    if hits.is_empty() {
        return Some(info(
            check,
            "none",
            &format!("no denial of a sandboxed row's program in the last {DENIAL_WINDOW} ({note})"),
        ));
    }
    let more = hits.len().saturating_sub(DENIALS_SHOWN);
    let mut detail = hits
        .iter()
        .take(DENIALS_SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if more > 0 {
        detail.push_str(&format!("; {more} more"));
    }
    detail.push_str(&format!(" ({note})"));
    Some(info(check, &hits.len().to_string(), &detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify reads the supervisor's registry of the app's own tree, where that tree's daemon writes it: the main tree's
    /// `<state>/sup/registry.json`, the apps tree's `<state>/apps-sup/registry.json` (not `sup/`).
    #[test]
    fn the_supervisors_registry_is_read_where_the_apps_own_tree_writes_it() {
        let root = std::env::temp_dir().join(format!("bh-sbx-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut c = Config::under(&root, Path::new("/nonexistent"));
        c.test_mode = true;
        std::fs::create_dir_all(c.state.join("receipts")).unwrap();
        std::fs::write(c.state.join("receipts/app-m.json"), r#"{"runs_as":"pool"}"#).unwrap();
        let doc = |id: &str| format!(r#"{{"rows":[{{"id":"{id}","run":["/x"]}}]}}"#);
        for (dir, id) in [("apps-sup", "right"), ("sup", "wrong")] {
            let d = c.apps_data.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("registry.json"), doc(id)).unwrap();
        }
        let runs = supervisor_runs(&c, "m").unwrap();
        assert_eq!(runs, [("right".to_string(), vec!["/x".to_string()])]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The lines are in the form `log show --style compact` prints them on macOS 27.
    #[test]
    fn a_sandbox_log_line_parses_and_names_its_row() {
        let l = "2026-12-20 01:58:03.120 E  kernel[0:1a2b] (Sandbox) Sandbox: ollama(5104) deny(1) network-outbound 127.0.0.1:8495";
        assert_eq!(
            parse_denial(l),
            Some(("ollama", "network-outbound 127.0.0.1:8495"))
        );
        let dup = "2026-12-20 01:58:03.121 E  kernel[0:1a2b] (Sandbox) 1 duplicate report for Sandbox: A Tool(83032) deny(1) file-read-data /x y";
        assert_eq!(parse_denial(dup), Some(("A Tool", "file-read-data /x y")));
        assert_eq!(
            parse_denial("Timestamp               Ty Process[PID:TID]"),
            None
        );
        assert_eq!(parse_denial("kernel: nothing"), None);
        assert!(names("demo-messages-e", "demo-messages-endpoint"));
        assert!(!names("demo", "demo-messages-endpoint"));
    }
}
