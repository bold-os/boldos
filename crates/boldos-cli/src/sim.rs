//! `boldos sim run|list|clean` (`docs/parts/sim.md`): a throwaway iOS simulator for one agent job. It runs as the caller
//! (the owner), never root and never through helperd: `simctl` must run as the owner.
//!
//! `run` creates a new simulator, records it by its full UDID (`bold_proto::sim`), slims it with simslim when asked
//! (a third-party tool the owner installs; BoldOS only calls it), runs the command with `BOLD_SIM_UDID`, and then
//! deletes exactly that UDID: after a failure, a timeout, Ctrl-C, TERM or HUP too. The command runs in its own
//! process group, so a stop reaches what it started. The exit code is the command's.
//!
//! Signals and how the command starts: `child.rs`. A HUP that was ignored at the start (`nohup`) stays ignored.
//! Admission control is composed, not built in: `boldos slot run --mem 6 -- boldos sim run --slim -- CMD`.

use crate::child::{self, fail};
use crate::helper::{self, Helper};
use crate::job;
use bold_proto::json::{self, arr, b, n, obj, s, Value};
use bold_proto::sim::{self, Owned, Record};
use bold_proto::ExitCode;
use nix::sys::signal::Signal;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Receiver;
use std::time::Duration;

/// The env var that carries the job's simulator.
pub const UDID_ENV: &str = "BOLD_SIM_UDID";
/// The default limit of the command.
const DEFAULT_TIMEOUT_S: u64 = 6 * 3600;
/// A command or a run stopped by signal n exits `SIGNAL_BASE + n`.
const SIGNAL_BASE: i32 = bold_proto::exit::SIGNAL_BASE;
/// `simslim on` boots, slims and boots again: give it longer than one simctl call.
const SLIM_LIMIT: Duration = Duration::from_secs(15 * 60);

const USAGE: &str = "usage: boldos sim run [--slim] [--except GROUPS] [--keep LABELS] [--runtime ID] [--device TYPE] \
                     [--timeout 6h] -- CMD... | boldos sim [--json] | boldos sim clean [--older 2d] [--dry-run] [--json]";

/// The first `name` on PATH that is a file.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

pub fn cmd(words: &[String], helper: &dyn Helper, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if nix::unistd::getuid().is_root() {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            "boldos sim runs as the owner, never root (simctl must run as the owner)",
        );
    }
    if words.first().map(String::as_str) == Some(child::EXEC_WORD) {
        return child::exec_unblocked(&words[1..], err)
            .unwrap_or_else(|| fail(err, ExitCode::Usage, USAGE));
    }
    let dir = match job::record_dir("BOLD_TEST_SIM_DIR", sim::DIR_UNDER_HOME) {
        Ok(d) => d,
        Err(m) => return fail(err, ExitCode::Internal, &m),
    };
    match words.first().map(String::as_str) {
        Some("run") => run(&words[1..], &dir, err),
        // `sim` lists, `sim clean` acts.
        None | Some("clean") | Some("--json") => {
            let clean = words.first().map(String::as_str) == Some("clean");
            let mut o = ListOpts {
                json: false,
                dry_run: false,
                older: None,
            };
            let mut i = usize::from(clean);
            while i < words.len() {
                match words[i].as_str() {
                    "--json" => o.json = true,
                    "--dry-run" if clean => o.dry_run = true,
                    "--older" if clean => {
                        let Some(t) = words
                            .get(i + 1)
                            .and_then(|v| crate::parse_duration(v))
                            .filter(|t| *t >= 0)
                        else {
                            return fail(err, ExitCode::Usage, "--older takes 30m, 6h or 2d");
                        };
                        o.older = Some(t as u64);
                        i += 1;
                    }
                    w => {
                        return fail(
                            err,
                            ExitCode::Usage,
                            &format!("unknown option {w}; {USAGE}"),
                        )
                    }
                }
                i += 1;
            }
            if clean {
                let older = o.older.unwrap_or_else(|| clean_days(helper) * 86_400);
                list_or_clean(&dir, Some(older), &o, out, err)
            } else {
                list_or_clean(&dir, None, &o, out, err)
            }
        }
        _ => fail(err, ExitCode::Usage, USAGE),
    }
}

// ── run ────────────────────────────────────────────────────────────────────────────────────────

struct RunOpts {
    slim: bool,
    except: Option<String>,
    keep: Option<String>,
    runtime: Option<String>,
    device: Option<String>,
    timeout: u64,
    cmd: Vec<String>,
}

/// A simslim group or launchd label list: `a,b.c,d-e`. Never an option.
fn plain_list(v: &str) -> bool {
    !v.is_empty()
        && !v.starts_with('-')
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b",.-_".contains(&c))
}

fn parse_run(words: &[String]) -> Result<RunOpts, String> {
    let mut o = RunOpts {
        slim: false,
        except: None,
        keep: None,
        runtime: None,
        device: None,
        timeout: DEFAULT_TIMEOUT_S,
        cmd: vec![],
    };
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let val = || {
            words
                .get(i + 1)
                .cloned()
                .ok_or(format!("{w} needs a value"))
        };
        match w {
            "--" => {
                o.cmd = words[i + 1..].to_vec();
                break;
            }
            "--slim" => o.slim = true,
            "--except" | "--keep" => {
                let v = val()?;
                if !plain_list(&v) {
                    return Err(format!(
                        "{w} takes a comma list of simslim groups or labels"
                    ));
                }
                if w == "--except" {
                    o.except = Some(v);
                } else {
                    o.keep = Some(v);
                }
                i += 1;
            }
            "--runtime" | "--device" => {
                let v = val()?;
                if v.is_empty() || v.starts_with('-') {
                    return Err(format!("{w} takes a simctl identifier or name"));
                }
                if w == "--runtime" {
                    o.runtime = Some(v);
                } else {
                    o.device = Some(v);
                }
                i += 1;
            }
            "--timeout" => {
                let t = crate::parse_duration(&val()?)
                    .filter(|t| *t >= 1)
                    .ok_or("--timeout takes 30s, 10m, 6h or 2d")?;
                o.timeout = t as u64;
                i += 1;
            }
            _ => return Err(format!("unknown option {w}; {USAGE}")),
        }
        i += 1;
    }
    if o.cmd.is_empty() {
        return Err("give a command after --: boldos sim run [--slim] -- CMD...".into());
    }
    if !o.slim && (o.except.is_some() || o.keep.is_some()) {
        return Err("--except and --keep go with --slim".into());
    }
    Ok(o)
}

/// Compare dotted versions as numbers ("26.10" after "26.9").
fn version_key(v: &str) -> Vec<u64> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// The runtime and device type to create: the given ones, else the newest available iOS runtime and the first
/// iPhone it supports (read-only `simctl list -j runtimes`).
fn pick(xcrun: &dyn Fn() -> Command, o: &RunOpts) -> Result<(String, String), String> {
    if let (Some(r), Some(d)) = (&o.runtime, &o.device) {
        return Ok((r.clone(), d.clone()));
    }
    let list = sim::simctl(xcrun, &["list", "-j", "runtimes"])?;
    let v = json::parse(list.trim()).map_err(|e| format!("simctl list runtimes: {e}"))?;
    let rts: Vec<&Value> = v
        .field("runtimes")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter(|r| r.get("isAvailable").and_then(Value::as_bool) == Some(true))
        .collect();
    let rt = match &o.runtime {
        Some(want) => rts
            .into_iter()
            .find(|r| {
                [
                    r.str_of("identifier"),
                    r.str_of("name"),
                    r.str_of("version"),
                ]
                .contains(&Some(want.clone()))
            })
            .ok_or(format!(
                "no available runtime {want}: see xcrun simctl list runtimes"
            ))?,
        None => rts
            .into_iter()
            .filter(|r| r.str_of("platform").as_deref() == Some("iOS"))
            .max_by_key(|r| version_key(&r.str_of("version").unwrap_or_default()))
            .ok_or("no available iOS simulator runtime: install one in Xcode")?,
    };
    let id = rt
        .str_of("identifier")
        .ok_or("simctl list runtimes: a runtime has no identifier")?;
    let dev = match &o.device {
        Some(d) => d.clone(),
        None => rt
            .field("supportedDeviceTypes")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
            .find(|d| d.str_of("productFamily").as_deref() == Some("iPhone"))
            .and_then(|d| d.str_of("identifier"))
            .ok_or(format!("{id} supports no iPhone: give --device"))?,
    };
    Ok((id, dev))
}

fn run(words: &[String], dir: &Path, err: &mut dyn Write) -> i32 {
    let o = match parse_run(words) {
        Ok(o) => o,
        Err(m) => return fail(err, ExitCode::Usage, &m),
    };
    let Some(xcrun) = on_path("xcrun") else {
        return fail(
            err,
            ExitCode::Usage,
            "xcrun is not on PATH: install Xcode and its command line tools. Nothing ran.",
        );
    };
    let simslim = if o.slim {
        match on_path("simslim") {
            Some(p) => Some(p),
            None => {
                return fail(
                    err,
                    ExitCode::Usage,
                    "--slim needs simslim, which is not installed (an optional tool BoldOS does not manage): \
                     brew install mobai-app/tap/simslim, or run without --slim. Nothing ran.",
                )
            }
        }
    } else {
        None
    };
    let x = xcrun.clone();
    let mk = move || Command::new(&x);
    let (runtime, device) = match pick(&mk, &o) {
        Ok(p) => p,
        Err(m) => return fail(err, ExitCode::Internal, &format!("{m}. Nothing ran.")),
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        return fail(
            err,
            ExitCode::Internal,
            &format!("cannot make {}: {e}", dir.display()),
        );
    }
    let Some(stops) = child::catch_stops() else {
        return fail(
            err,
            ExitCode::Internal,
            "cannot set the signal mask. Nothing ran.",
        );
    };
    let name = format!(
        "{}{}-{}",
        sim::NAME_PREFIX,
        std::process::id(),
        sim::now_s()
    );
    let mut rec = Record {
        udid: String::new(),
        name: name.clone(),
        created: sim::now_s(),
        runtime: runtime.clone(),
        device_type: device.clone(),
        slim: o.slim,
        command: child::name_of(&o.cmd[0]),
    };
    // A pending record first: a crash between create and the record leaves the name, never an unlisted simulator.
    let pending = dir.join(format!("{}{name}.json", sim::PENDING_PREFIX));
    let pending_lock = match job::write_record(&pending, &rec.to_json()) {
        Ok(f) => f,
        Err(m) => return fail(err, ExitCode::Internal, &format!("{m}. Nothing ran.")),
    };
    let created = sim::simctl(&mk, &["create", &name, &device, &runtime]);
    let udid = match created {
        Ok(t) => t.trim().to_ascii_uppercase(),
        Err(m) => {
            let _ = std::fs::remove_file(&pending);
            return fail(err, ExitCode::Internal, &format!("{m}. Nothing ran."));
        }
    };
    if !sim::valid_udid(&udid) {
        // Keep the pending record: simctl may have made a simulator it did not name.
        return fail(
            err,
            ExitCode::Internal,
            &format!(
                "simctl create gave no UDID; a simulator named {name} may exist (boldos sim). Nothing ran."
            ),
        );
    }
    rec.udid = udid.clone();
    let _lock = match job::write_record(&dir.join(format!("{udid}.json")), &rec.to_json()) {
        Ok(f) => f,
        Err(m) => {
            return fail(
                err,
                ExitCode::Internal,
                &format!("{m}; simulator {udid} ({name}) is not recorded: delete it by its UDID. Nothing ran."),
            )
        }
    };
    let _ = std::fs::remove_file(&pending);
    drop(pending_lock);
    let owned = match Owned::check(dir, &udid) {
        Ok(w) => w,
        Err(m) => return fail(err, ExitCode::Internal, &m),
    };
    let _ = writeln!(
        err,
        "boldos: simulator {udid} ({device}, {runtime}) for this job"
    );
    let mut code = job(&o, &owned, simslim.as_deref(), &stops, err);
    match sim::delete(&mk, &owned) {
        Ok(_) => {
            let _ = writeln!(err, "boldos: simulator {udid} deleted");
        }
        Err(m) => {
            let _ = writeln!(
                err,
                "boldos: the simulator {udid} was not deleted ({m}); it stays recorded: boldos sim clean"
            );
            if code == 0 {
                code = ExitCode::Internal.code();
            }
        }
    }
    code
}

/// Slim (when asked) and run the command; its exit code. A stop that came before the command started skips it.
fn job(
    o: &RunOpts,
    owned: &Owned,
    simslim: Option<&Path>,
    stops: &Receiver<Signal>,
    err: &mut dyn Write,
) -> i32 {
    if let Ok(sg) = stops.try_recv() {
        return SIGNAL_BASE + sg as i32;
    }
    if let Some(slim) = simslim {
        let mut c = Command::new(slim);
        c.arg("on").arg(owned.udid());
        if let Some(e) = &o.except {
            c.args(["--except", e]);
        }
        if let Some(k) = &o.keep {
            c.args(["--keep", k]);
        }
        match sim::run_limited(c, SLIM_LIMIT) {
            Ok(r) if r.ok => {}
            Ok(r) => {
                let tail = r.stderr.trim().lines().last().unwrap_or("").to_string();
                let _ = writeln!(
                    err,
                    "boldos: simslim on failed ({tail}); the command did not run"
                );
                return ExitCode::Internal.code();
            }
            Err(m) => {
                let _ = writeln!(err, "boldos: simslim on: {m}; the command did not run");
                return ExitCode::Internal.code();
            }
        }
    }
    job::run_command(
        &o.cmd,
        &[(UDID_ENV, Some(owned.udid()))],
        o.timeout,
        stops,
        err,
    )
}

// ── list and clean ─────────────────────────────────────────────────────────────────────────────

struct ListOpts {
    json: bool,
    dry_run: bool,
    older: Option<u64>,
}

/// `sim.clean-days` from the owner's preferences (`boldos prefs`), else the default. Read-only.
fn clean_days(helper: &dyn Helper) -> u64 {
    helper::prefs(helper)
        .and_then(|get| get("sim.clean-days")?.parse().ok())
        .unwrap_or(sim::DEFAULT_CLEAN_DAYS)
}

/// `list` (older None) or `clean`. States: running (its `boldos sim run` holds the record), orphaned (the run ended
/// and simctl still has it), gone (simctl has no such device: only the record is left), pending (the run ended
/// between create and the record), unknown (simctl could not be read, or the record is bad).
/// The simulator runtimes in `xcrun simctl runtime list -j` (an object keyed by id, each with `sizeBytes`): (count,
/// bytes). Report only: BoldOS never deletes a runtime.
fn runtime_sizes(list_json: &str) -> Option<(usize, u64)> {
    let v = json::parse(list_json.trim()).ok()?;
    let rts = v.as_obj()?;
    let bytes = rts
        .iter()
        .filter_map(|(_, r)| r.num_of("sizeBytes"))
        .map(|b| b.max(0.0) as u64)
        .sum();
    Some((rts.len(), bytes))
}

fn list_or_clean(
    dir: &Path,
    older: Option<u64>,
    o: &ListOpts,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let xcrun = on_path("xcrun");
    let devices = xcrun.as_ref().and_then(|x| {
        let x = x.clone();
        sim::simctl(&move || Command::new(&x), &["list", "-j", "devices"]).ok()
    });
    let mut rows = Vec::new();
    let mut failed = false;
    for e in sim::entries(dir) {
        let r = e.record.as_ref();
        let state = match (e.running, e.pending, r, &devices) {
            (Some(true), _, _, _) => "running",
            (None, _, _, _) | (_, _, None, _) => "unknown",
            (_, true, _, _) => "pending",
            (_, _, Some(r), Some(d)) => match sim::find_device(d, &r.udid) {
                Ok(Some(_)) => "orphaned",
                Ok(None) => "gone",
                Err(_) => "unknown",
            },
            (_, _, Some(_), None) => "unknown",
        };
        let mut row = obj(vec![
            ("udid", s(r.map_or("", |r| r.udid.as_str()))),
            ("name", s(r.map_or("", |r| r.name.as_str()))),
            ("state", s(state)),
            ("age_s", n(e.age_s as f64)),
            ("slim", b(r.is_some_and(|r| r.slim))),
            ("command", s(r.map_or("", |r| r.command.as_str()))),
        ]);
        if let Some(limit) = older {
            let due = e.age_s >= limit && matches!(state, "orphaned" | "gone" | "pending");
            let did = if !due {
                "kept".to_string()
            } else if o.dry_run {
                "would delete".to_string()
            } else if state == "pending" {
                let _ = std::fs::remove_file(&e.file);
                "record removed; a simulator with this name may exist: check xcrun simctl list devices".to_string()
            } else {
                let x = xcrun.clone().unwrap_or_default();
                let res = Owned::check(dir, r.map_or("", |r| r.udid.as_str()))
                    .and_then(|w| sim::delete(&move || Command::new(&x), &w));
                match res {
                    Ok(sim::Gone::Deleted) => "deleted".to_string(),
                    Ok(sim::Gone::AlreadyGone) => "record removed".to_string(),
                    Err(m) => {
                        failed = true;
                        format!("failed: {m}")
                    }
                }
            };
            row.set("clean", s(&did));
        }
        rows.push(row);
    }
    // The list (not the clean) also says how much the installed runtimes take: read only.
    let runtimes = match (&xcrun, older) {
        (Some(x), None) => {
            let x = x.clone();
            sim::simctl(&move || Command::new(&x), &["runtime", "list", "-j"])
                .ok()
                .and_then(|t| runtime_sizes(&t))
        }
        _ => None,
    };
    if o.json {
        let mut v = obj(vec![
            ("dir", s(&dir.to_string_lossy())),
            ("sims", arr(rows)),
        ]);
        if let Some(l) = older {
            v.set("older_s", n(l as f64));
            v.set("dry_run", b(o.dry_run));
        }
        if let Some((count, bytes)) = runtimes {
            v.set(
                "runtimes",
                obj(vec![("count", n(count as f64)), ("bytes", n(bytes as f64))]),
            );
        }
        let _ = writeln!(out, "{}", json::to_string(&v));
    } else if rows.is_empty() {
        let _ = writeln!(out, "no simulators recorded by boldos sim run");
    } else {
        for r in &rows {
            let g = |k: &str| r.str_of(k).unwrap_or_default();
            let udid = g("udid");
            let id = if udid.is_empty() { g("name") } else { udid };
            let age = job::ago(r.num_of("age_s").unwrap_or(0.0) as u64);
            let mut line = format!("{id}  {}  {age} old  {}", g("state"), g("command"));
            if r.get("clean").is_some() {
                line.push_str(&format!("  -> {}", g("clean")));
            }
            let _ = writeln!(out, "{line}");
        }
    }
    if let (false, Some((count, bytes))) = (o.json, runtimes) {
        let _ = writeln!(
            out,
            "simulator runtimes: {count}, about {} (xcrun simctl runtime list; BoldOS never deletes them)",
            bold_proto::units::about_kb(bytes as f64 / 1024.0)
        );
    }
    if devices.is_none() {
        let _ = writeln!(
            err,
            "boldos: simctl list could not be read: states are unknown and nothing was deleted"
        );
    }
    if failed {
        ExitCode::Internal.code()
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_options() {
        let w = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let o = parse_run(&w(&[
            "--slim",
            "--except",
            "widgets,store",
            "--",
            "make",
            "--json",
        ]))
        .unwrap();
        assert!(o.slim);
        assert_eq!(o.except.as_deref(), Some("widgets,store"));
        assert_eq!(o.cmd, w(&["make", "--json"]));
        assert!(
            parse_run(&w(&["--except", "siri", "--", "x"])).is_err(),
            "--except needs --slim"
        );
        assert!(parse_run(&w(&["--slim", "--keep", "--all", "--", "x"])).is_err());
        assert!(parse_run(&w(&["--slim"])).is_err(), "no command");
        assert!(version_key("26.10") > version_key("26.9"));
    }

    #[test]
    fn runtime_sizes_add_up() {
        let stub = r#"{"A":{"identifier":"A","sizeBytes":8393503393,"state":"Ready"},
                       "B":{"identifier":"B","sizeBytes":8006076769},"C":{"identifier":"C"}}"#;
        assert_eq!(runtime_sizes(stub), Some((3, 16_399_580_162)));
        assert_eq!(runtime_sizes("{}"), Some((0, 0)));
        assert_eq!(runtime_sizes("not json"), None);
    }
}
