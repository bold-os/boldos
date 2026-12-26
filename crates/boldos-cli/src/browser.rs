//! `boldos browser run|list|clean` (`docs/parts/browser.md`): a throwaway headless Chromium-family browser for one
//! agent job. It runs as the caller, never root and never through helperd. BoldOS installs no browser.
//!
//! The browser's argv is fixed (`browser_args`): the profile is always a new folder of this run, the keychain is a
//! mock one, and the caller can add no flag. So the job never sees the owner's profile, cookies or Keychain. The
//! browser has its own process group; at the end that group is stopped and that folder deleted. A record, locked
//! while the run lives, lets `clean` remove what a killed run left: only the process whose pid and start time it
//! holds, and only the folder whose device and inode it holds.

use crate::child::{self, fail};
use crate::job;
use bold_proto::json::{self, arr, b, n, obj, s, Value};
use bold_proto::ExitCode;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use std::fs::{self, File};
use std::io::{Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// The env vars that give the command its browser.
const URL_ENV: &str = "BOLD_BROWSER_URL";
const WS_ENV: &str = "BOLD_BROWSER_WS_URL";
/// The default limit of the command.
const DEFAULT_TIMEOUT_S: u64 = 30 * 60;
/// The browser has this long (or `--timeout`, when that is shorter) to give its debugging port.
const START_LIMIT: Duration = Duration::from_secs(60);
/// A run's profile folder and record have this name: `boldos-browser-<pid>-<unix s>`.
const NAME_PREFIX: &str = "boldos-browser-";
/// The browser's own output, inside its profile folder.
const LOG_FILE: &str = "boldos-browser.log";

const USAGE: &str =
    "usage: boldos browser run [--timeout 30m] -- CMD... | boldos browser [--json] | \
                     boldos browser clean [--dry-run] [--json]";

/// The browsers looked for in `/Applications`, in this order: name, program, bundle id.
const APPS: [(&str, &str, &str); 5] = [
    (
        "Google Chrome for Testing",
        "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "com.google.chrome.for.testing",
    ),
    (
        "Chromium",
        "Chromium.app/Contents/MacOS/Chromium",
        "org.chromium.Chromium",
    ),
    (
        "Google Chrome",
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "com.google.Chrome",
    ),
    (
        "Brave",
        "Brave Browser.app/Contents/MacOS/Brave Browser",
        "com.brave.Browser",
    ),
    (
        "Microsoft Edge",
        "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "com.microsoft.Edge",
    ),
];

struct Browser {
    name: &'static str,
    path: PathBuf,
    bundle: &'static str,
}

/// A managed Mac can force a browser's data folder over `--user-data-dir` (the `UserDataDir` policy): the job would
/// then open that folder. Forced values are in `/Library/Managed Preferences`, and a plist holds the key's bytes.
fn forced_profile(root: &Path, user: &str, bundle: &str) -> bool {
    let managed = root.join("Library/Managed Preferences");
    [managed.clone(), managed.join(user)].iter().any(|dir| {
        fs::read(dir.join(format!("{bundle}.plist")))
            .is_ok_and(|t| t.windows(11).any(|w| w == b"UserDataDir"))
    })
}

fn executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The first installed browser: the automation builds (Playwright's newest, then `/Applications`) before the owner's
/// daily browsers. `root` is `/`. Playwright's headless shell is not one.
fn find(root: &Path, home: &Path) -> Option<Browser> {
    let mut revisions: Vec<(u64, PathBuf)> =
        fs::read_dir(home.join("Library/Caches/ms-playwright"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let rev = e.file_name().to_str()?.strip_prefix("chromium-")?.parse();
                Some((rev.ok()?, e.path()))
            })
            .collect();
    revisions.sort_by_key(|r| std::cmp::Reverse(r.0));
    let playwright = revisions.iter().flat_map(|(_, dir)| {
        ["chrome-mac-arm64", "chrome-mac"]
            .into_iter()
            .flat_map(move |os| {
                // The first two of APPS are the builds Playwright ships.
                APPS[..2].iter().map(move |(_, exe, bundle)| Browser {
                    name: "Playwright's Chromium",
                    path: dir.join(os).join(exe),
                    bundle,
                })
            })
    });
    let apps = APPS.iter().map(|(name, exe, bundle)| Browser {
        name,
        path: root.join("Applications").join(exe),
        bundle,
    });
    playwright.chain(apps).find(|b| executable(&b.path))
}

/// The whole argv of the browser after its path. Nothing of the caller is in it.
fn browser_args(profile: &str) -> Vec<String> {
    vec![
        "--headless=new".to_string(),
        format!("--user-data-dir={profile}"),
        "--use-mock-keychain".to_string(),
        "--password-store=basic".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        // No crash handler: it would leave the process group and write beside the owner's browser data.
        "--disable-crashpad-for-testing".to_string(),
    ]
}

/// `DevToolsActivePort`: the port on line 1, the path of the browser's websocket on line 2.
fn parse_port(text: &str) -> Option<(u16, Option<&str>)> {
    let mut lines = text.lines();
    let port = lines.next()?.trim().parse().ok().filter(|p| *p != 0)?;
    let ws = lines
        .next()
        .map(str::trim)
        .filter(|p| p.starts_with("/devtools/"));
    Some((port, ws))
}

struct Record {
    name: String,
    profile: String,
    /// `<device>:<inode>` of the profile folder as it was made.
    folder: String,
    /// The browser, and its group. 0 until it has started.
    pid: i32,
    start_us: u64,
    browser: String,
    created: u64,
    /// The command name only, never a path or an argument.
    command: String,
}

impl Record {
    fn to_json(&self) -> Value {
        obj(vec![
            ("v", n(1)),
            ("name", s(&self.name)),
            ("profile", s(&self.profile)),
            ("folder", s(&self.folder)),
            ("pid", n(self.pid)),
            ("start_us", n(self.start_us as f64)),
            ("browser", s(&self.browser)),
            ("created", n(self.created as f64)),
            ("command", s(&self.command)),
        ])
    }

    fn parse(text: &str) -> Option<Record> {
        let v = json::parse(text.trim()).ok()?;
        Some(Record {
            name: v.str_of("name")?,
            profile: v.str_of("profile")?,
            folder: v.str_of("folder")?,
            pid: v.num_of("pid")? as i32,
            start_us: v.num_of("start_us")? as u64,
            browser: v.str_of("browser")?,
            created: v.num_of("created")? as u64,
            command: v.str_of("command")?,
        })
    }
}

fn folder_id(m: &fs::Metadata) -> String {
    format!("{}:{}", m.dev(), m.ino())
}

/// A new 0700 folder in the caller's temp folder: its real path and its identity.
fn make_profile(name: &str) -> Result<(String, String), String> {
    let dir = std::env::temp_dir().join(name);
    let cannot = |e: std::io::Error| format!("cannot make the profile {}: {e}", dir.display());
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(cannot)?;
    // The umask may have taken the owner's own bits.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(cannot)?;
    let real = dir.canonicalize().map_err(cannot)?;
    let id = folder_id(&fs::symlink_metadata(&real).map_err(cannot)?);
    match real.to_str() {
        Some(p) => Ok((p.to_string(), id)),
        None => {
            let _ = fs::remove_dir(&real);
            Err("TMPDIR is not UTF-8".to_string())
        }
    }
}

/// Delete the profile folder of a record: only the folder that the run made (its name, a real folder, the same device
/// and inode). Ok says what was done with it; a folder that is not there is fine.
fn remove_profile(r: &Record) -> Result<&'static str, String> {
    let p = Path::new(&r.profile);
    let m = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok("record removed"),
        Err(e) => return Err(format!("cannot read {}: {e}", r.profile)),
    };
    let ours = r.name.starts_with(NAME_PREFIX)
        && p.file_name() == Some(r.name.as_ref())
        && m.is_dir()
        && folder_id(&m) == r.folder;
    if !ours {
        return Ok("record removed; the folder is not the one the run made and stays");
    }
    fs::remove_dir_all(p).map_err(|e| format!("cannot delete {}: {e}", r.profile))?;
    Ok("deleted")
}

pub fn cmd(words: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if nix::unistd::getuid().is_root() {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            "boldos browser runs as the caller, never root",
        );
    }
    let under_home = format!("{}/browsers", bold_proto::paths::STATE_UNDER_HOME);
    let dir = match job::record_dir("BOLD_TEST_BROWSER_DIR", &under_home) {
        Ok(d) => d,
        Err(m) => return fail(err, ExitCode::Internal, &m),
    };
    match words.first().map(String::as_str) {
        Some("run") => run(&words[1..], &dir, err),
        // `browser` lists, `browser clean` acts.
        None | Some("clean") | Some("--json") => {
            let clean = words.first().map(String::as_str) == Some("clean");
            let (mut as_json, mut dry_run) = (false, false);
            for w in &words[usize::from(clean)..] {
                match w.as_str() {
                    "--json" => as_json = true,
                    "--dry-run" if clean => dry_run = true,
                    w => {
                        return fail(
                            err,
                            ExitCode::Usage,
                            &format!("unknown option {w}; {USAGE}"),
                        )
                    }
                }
            }
            list_or_clean(&dir, clean.then_some(dry_run), as_json, out)
        }
        _ => fail(err, ExitCode::Usage, USAGE),
    }
}

// ── run────────────────────────────────────────────────────────────────────────────────────────

/// `run [--timeout 30m] -- CMD...`: the limit and the command. There is no option for the browser or its profile.
fn parse_run(words: &[String]) -> Result<(u64, &[String]), String> {
    let mut timeout = DEFAULT_TIMEOUT_S;
    let mut rest = words;
    loop {
        match rest {
            [dd, cmd @ ..] if dd == "--" && !cmd.is_empty() => return Ok((timeout, cmd)),
            [flag, value, more @ ..] if flag == "--timeout" => {
                timeout = crate::parse_duration(value)
                    .filter(|t| *t >= 1)
                    .ok_or("--timeout takes 30s, 10m or 1h")? as u64;
                rest = more;
            }
            [w, ..] if w != "--" && w != "--timeout" => {
                return Err(format!(
                    "unknown option {w}: the browser's profile and flags are fixed; {USAGE}"
                ))
            }
            _ => return Err(format!("give a command after --; {USAGE}")),
        }
    }
}

fn run(words: &[String], dir: &Path, err: &mut dyn Write) -> i32 {
    let (timeout, argv) = match parse_run(words) {
        Ok(o) => o,
        Err(m) => return fail(err, ExitCode::Usage, &m),
    };
    let root = std::env::var_os("BOLD_TEST_BROWSER_ROOT").unwrap_or_else(|| "/".into());
    let home = std::env::var_os("HOME").unwrap_or_default();
    let Some(browser) = find(Path::new(&root), Path::new(&home)) else {
        return fail(
            err,
            ExitCode::Usage,
            "no Chromium-family browser is installed, and BoldOS installs none: install Google Chrome, or run \
             `npx playwright install chromium`. Nothing ran.",
        );
    };
    let user = nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map_or_else(String::new, |u| u.name);
    if forced_profile(Path::new(&root), &user, browser.bundle) {
        return fail(
            err,
            ExitCode::RefusedByPolicy,
            &format!(
                "a management policy on this Mac sets UserDataDir for {}, which overrides the temporary profile. \
                 Nothing ran.",
                browser.name
            ),
        );
    }
    if let Err(e) = fs::create_dir_all(dir) {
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
    let created = bold_proto::time::now_s();
    let name = format!("{NAME_PREFIX}{}-{created}", std::process::id());
    let (profile, folder) = match make_profile(&name) {
        Ok(p) => p,
        Err(m) => return fail(err, ExitCode::Internal, &format!("{m}. Nothing ran.")),
    };
    let mut rec = Record {
        name: name.clone(),
        profile,
        folder,
        pid: 0,
        start_us: 0,
        browser: browser.name.to_string(),
        created,
        command: child::name_of(&argv[0]),
    };
    let file = dir.join(format!("{name}.json"));
    let mut record = match job::write_record(&file, &rec.to_json()) {
        Ok(f) => f,
        Err(m) => {
            let _ = remove_profile(&rec);
            return fail(err, ExitCode::Internal, &format!("{m}. Nothing ran."));
        }
    };
    let mut code = match start(&browser, &rec.profile) {
        Ok(mut child) => {
            let code = with_browser(
                &mut child,
                &browser,
                &mut rec,
                &mut record,
                argv,
                timeout,
                &stops,
                err,
            );
            child::stop_group(Pid::from_raw(child.id() as i32), &mut || {
                let _ = child.try_wait();
            });
            let _ = child.wait();
            code
        }
        Err(m) => fail(err, ExitCode::Internal, &format!("{m}. Nothing ran.")),
    };
    match remove_profile(&rec) {
        Ok(_) => {
            let _ = fs::remove_file(&file);
        }
        Err(m) => {
            let _ = writeln!(err, "boldos: {m}; it stays recorded: boldos browser clean");
            if code == 0 {
                code = ExitCode::Internal.code();
            }
        }
    }
    code
}

/// Start the browser in its own process group, its output in its profile folder. Through `sim __exec`, which gives it
/// back the stop signals that are blocked here: it then becomes the browser, with the same pid.
fn start(browser: &Browser, profile: &str) -> Result<Child, String> {
    let me = std::env::current_exe().map_err(|e| format!("cannot find the boldos binary ({e})"))?;
    let exe = browser
        .path
        .to_str()
        .ok_or("the browser's path is not UTF-8")?;
    let mut argv = vec![exe.to_string()];
    argv.extend(browser_args(profile));
    let cannot = |e: std::io::Error| format!("cannot start {}: {e}", browser.name);
    let log = File::create(Path::new(profile).join(LOG_FILE)).map_err(cannot)?;
    child::through_exec(&me, &argv)
        // A second guard for the crash files: should a handler start anyway, it writes in here.
        .env("BREAKPAD_DUMP_LOCATION", Path::new(profile).join("crash"))
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(cannot)?)
        .stderr(log)
        .spawn()
        .map_err(cannot)
}

/// Record the started browser, wait for its port, and run the command; the exit code of the run.
#[allow(clippy::too_many_arguments)]
fn with_browser(
    child: &mut Child,
    browser: &Browser,
    rec: &mut Record,
    record: &mut File,
    argv: &[String],
    timeout: u64,
    stops: &Receiver<Signal>,
    err: &mut dyn Write,
) -> i32 {
    rec.pid = child.id() as i32;
    rec.start_us = bold_sys::start_time_us(rec.pid).unwrap_or(0);
    // Over the same open file, so that the lock stays.
    let written = record
        .set_len(0)
        .and_then(|()| record.rewind())
        .and_then(|()| record.write_all(json::to_string(&rec.to_json()).as_bytes()));
    if let Err(e) = written {
        return fail(
            err,
            ExitCode::Internal,
            &format!("cannot record the browser ({e}); the command did not run"),
        );
    }
    let limit = START_LIMIT.min(Duration::from_secs(timeout));
    let (port, ws) = match wait_for_port(child, &rec.profile, limit, stops) {
        Ok(found) => found,
        Err(NoPort::Stopped(code)) => return code,
        Err(NoPort::Failed(m)) => {
            let log = fs::read(Path::new(&rec.profile).join(LOG_FILE)).unwrap_or_default();
            return fail(
                err,
                ExitCode::Internal,
                &format!("{m}; the command did not run{}", last_lines(&log)),
            );
        }
    };
    let url = format!("http://127.0.0.1:{port}");
    let ws = ws.map(|p| format!("ws://127.0.0.1:{port}{p}"));
    let _ = writeln!(
        err,
        "boldos: {} ({}) on {url}, with an empty profile for this job",
        browser.name,
        browser.path.display()
    );
    job::run_command(
        argv,
        &[(URL_ENV, Some(url.as_str())), (WS_ENV, ws.as_deref())],
        timeout,
        stops,
        err,
    )
}

enum NoPort {
    Stopped(i32),
    Failed(String),
}

fn wait_for_port(
    child: &mut Child,
    profile: &str,
    limit: Duration,
    stops: &Receiver<Signal>,
) -> Result<(u16, Option<String>), NoPort> {
    let file = Path::new(profile).join("DevToolsActivePort");
    let began = Instant::now();
    loop {
        let text = fs::read_to_string(&file).unwrap_or_default();
        if let Some((port, ws)) = parse_port(&text) {
            return Ok((port, ws.map(str::to_string)));
        }
        if let Ok(sg) = stops.try_recv() {
            return Err(NoPort::Stopped(bold_proto::exit::SIGNAL_BASE + sg as i32));
        }
        if !matches!(child.try_wait(), Ok(None)) {
            return Err(NoPort::Failed(
                "the browser ended before it gave a debugging port".to_string(),
            ));
        }
        if began.elapsed() >= limit {
            return Err(NoPort::Failed(format!(
                "the browser gave no debugging port in {}s",
                limit.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The browser's last three lines, printable and short: they say why it did not start.
fn last_lines(log: &[u8]) -> String {
    let text = String::from_utf8_lossy(log);
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .take(3)
        .map(|l| l.chars().filter(|c| !c.is_control()).take(200).collect())
        .collect();
    lines.reverse();
    lines.iter().map(|l| format!("\n  browser: {l}")).collect()
}

// ── list and clean ─────────────────────────────────────────────────────────────────────────────

/// What `clean` does with what an ended run left.
fn remove_left(r: &Record, file: &Path) -> Result<String, String> {
    if r.pid > 1 {
        match bold_sys::identity(r.pid) {
            // Ours: the same process by pid and start time. It leads its group.
            Some((start, uid)) if start == r.start_us && uid == bold_sys::euid() => {
                child::stop_group(Pid::from_raw(r.pid), &mut || {});
            }
            // Another process has the pid now. A pid is not given out while its group has members: ours is empty.
            Some(_) => {}
            // The browser is gone. Others of its group may live, and the record cannot prove that they are ours.
            None if bold_sys::group_alive(r.pid) => {
                return Ok(format!("kept: processes of group {} still run", r.pid))
            }
            None => {}
        }
    }
    let did = remove_profile(r)?;
    let _ = fs::remove_file(file);
    Ok(did.to_string())
}

/// `list` (`clean` None) or `clean` (Some(dry run)). States: running (its `boldos browser run` holds the record),
/// orphaned (the run ended and did not clean up), unknown (the record is bad).
fn list_or_clean(dir: &Path, clean: Option<bool>, as_json: bool, out: &mut dyn Write) -> i32 {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    let now = bold_proto::time::now_s();
    let mut failed = false;
    let mut rows = Vec::new();
    for file in files {
        let stem = file.file_stem().unwrap_or_default().to_string_lossy();
        let running = bold_proto::sim::running(&file);
        let r = fs::read_to_string(&file)
            .ok()
            .and_then(|t| Record::parse(&t))
            .filter(|r| r.name == stem);
        let state = match (running, &r) {
            (Some(true), _) => "running",
            (None, _) | (_, None) => "unknown",
            _ => "orphaned",
        };
        let age = r.as_ref().map_or(0, |r| now.saturating_sub(r.created));
        let get = |f: fn(&Record) -> &str| s(r.as_ref().map_or("", f));
        let mut row = obj(vec![
            ("name", s(&stem)),
            ("state", s(state)),
            ("age_s", n(age as f64)),
            ("browser", get(|r| &r.browser)),
            ("profile", get(|r| &r.profile)),
            ("command", get(|r| &r.command)),
        ]);
        if let Some(dry_run) = clean {
            let did = match &r {
                Some(r) if state == "orphaned" => {
                    if dry_run {
                        "would delete".to_string()
                    } else {
                        remove_left(r, &file).unwrap_or_else(|m| {
                            failed = true;
                            format!("failed: {m}")
                        })
                    }
                }
                _ => "kept".to_string(),
            };
            row.set("clean", s(&did));
        }
        rows.push(row);
    }
    if as_json {
        let mut v = obj(vec![
            ("dir", s(&dir.to_string_lossy())),
            ("browsers", arr(rows)),
        ]);
        if let Some(dry_run) = clean {
            v.set("dry_run", b(dry_run));
        }
        let _ = writeln!(out, "{}", json::to_string(&v));
    } else if rows.is_empty() {
        let _ = writeln!(out, "no browsers recorded by boldos browser run");
    } else {
        for r in &rows {
            let g = |k: &str| r.str_of(k).unwrap_or_default();
            let age = job::ago(r.num_of("age_s").unwrap_or(0.0) as u64);
            let mut line = format!("{}  {}  {age} old  {}", g("name"), g("state"), g("command"));
            if r.get("clean").is_some() {
                line.push_str(&format!("  -> {}", g("clean")));
            }
            let _ = writeln!(out, "{line}");
        }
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
    fn an_automation_build_comes_before_a_daily_browser() {
        let top = std::env::temp_dir().join(format!("bbrowser-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let (root, home) = (top.join("root"), top.join("home"));
        let put = |p: PathBuf, mode: u32| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        };
        let found = || find(&root, &home).map(|b| (b.name, b.path));
        assert_eq!(found(), None);
        let chrome = root.join("Applications").join(APPS[2].1);
        put(chrome.clone(), 0o644);
        assert_eq!(found(), None, "not executable");
        put(chrome.clone(), 0o755);
        assert_eq!(found(), Some(("Google Chrome", chrome)));
        let rev = |n: u32| {
            home.join(format!(
                "Library/Caches/ms-playwright/chromium-{n}/chrome-mac-arm64/{}",
                APPS[0].1
            ))
        };
        put(rev(9), 0o755);
        put(rev(10), 0o755);
        assert_eq!(found(), Some(("Playwright's Chromium", rev(10))));
        let _ = fs::remove_dir_all(&top);
    }

    #[test]
    fn the_port_file_and_the_run_options() {
        assert_eq!(
            parse_port("49152\n/devtools/browser/a-b"),
            Some((49152, Some("/devtools/browser/a-b")))
        );
        assert_eq!(parse_port("49152\n"), Some((49152, None)));
        for bad in ["", "0\n/devtools/browser", "x\n", "70000\n"] {
            assert_eq!(parse_port(bad), None, "{bad:?}");
        }
        let w = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let ok = w(&["--timeout", "2m", "--", "node", "--user-data-dir=x"]);
        assert_eq!(parse_run(&ok), Ok((120, &ok[3..])));
        for bad in [
            &["--user-data-dir", "/x", "--", "true"][..],
            &["--user-data-dir=/x", "--", "true"],
            &["--remote-debugging-port=9222", "--", "true"],
            &["--timeout", "0s", "--", "true"],
            &["--"],
            &["true"],
        ] {
            assert!(parse_run(&w(bad)).is_err(), "{bad:?}");
        }
    }
}
