//! What `boldos device serve` runs and talks to: the phone tools, the processes it starts, and WDA over loopback HTTP.
//!
//! - **Tools are detected, not shipped.** `pymobiledevice3` (the runner, the developer disk image mount, the app list and
//!   install) and libimobiledevice (`idevice_id`, `ideviceinfo`, `idevicedevmodectl`) and libusbmuxd (`iproxy`). A missing
//!   tool is a status line with the install hint, never a crash. It is never `xcrun devicectl` (that needs the owner's
//!   session and Xcode).
//! - **A process it starts is recorded by pid and start time**, with its argv (`Rec`). It signals only a pid whose start
//!   time and argv still match (`verified`). The one adoption from outside is by exact argv (`scan`): a process of
//!   its own uid that is exactly `pymobiledevice3 developer dvt xcuitest <runner> --udid <udid>` or
//!   `iproxy <port>:8100 -u <udid>`. Any other process is never touched. No `pgrep`: an app row runs with process
//!   info denied, and a pattern also matches a shell that only quotes it.
//! - **WDA** is loopback JSON: a small HTTP/1.1 client on `TcpStream` (`Connection: close`).

use bold_proto::device::{argv_is, Device};
use bold_proto::exec::{self, Opts, Outcome};
use bold_proto::http_client;
use bold_proto::json::{self, arr, n, obj, s, Value};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ── the tools ──────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// The runner, the disk image mount, the app list and install.
    Pmd,
    /// The WDA port forward.
    Iproxy,
    /// The plug check.
    IdeviceId,
    /// The pairing check.
    Ideviceinfo,
    /// The Developer Mode check.
    Devmodectl,
}

impl Tool {
    pub const ALL: [Tool; 5] = [
        Tool::Pmd,
        Tool::Iproxy,
        Tool::IdeviceId,
        Tool::Ideviceinfo,
        Tool::Devmodectl,
    ];

    pub fn file(self) -> &'static str {
        match self {
            Tool::Pmd => "pymobiledevice3",
            Tool::Iproxy => "iproxy",
            Tool::IdeviceId => "idevice_id",
            Tool::Ideviceinfo => "ideviceinfo",
            Tool::Devmodectl => "idevicedevmodectl",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Tool::Pmd => "pipx install pymobiledevice3",
            _ => "brew install libimobiledevice libusbmuxd",
        }
    }
}

fn executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// Where each tool is. `pmd`, `iproxy` and `idevice_id` may be named by the owner (`serve --pmd ...`); a named path
/// that is not an executable file means "missing" (no silent fallback). `ideviceinfo` and `idevicedevmodectl` come
/// with `idevice_id` (libimobiledevice), so they are looked up in its folder first. Otherwise: `PATH`, then
/// `~/.local/bin`, `/opt/homebrew/bin` and `/usr/local/bin` (a supervisor row has a short `PATH`). A tool is looked up
/// at each use: one that is installed while the daemon runs needs no restart.
#[derive(Clone, Debug, Default)]
pub struct Tools {
    pmd: Option<PathBuf>,
    iproxy: Option<PathBuf>,
    idevice_id: Option<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Tools {
    pub fn resolve(
        pmd: Option<PathBuf>,
        iproxy: Option<PathBuf>,
        idevice_id: Option<PathBuf>,
        home: Option<&Path>,
        path_var: Option<OsString>,
    ) -> Tools {
        let mut dirs: Vec<PathBuf> = path_var
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        if let Some(h) = home {
            dirs.push(h.join(".local/bin"));
        }
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        Tools {
            pmd,
            iproxy,
            idevice_id,
            dirs,
        }
    }

    fn find(&self, t: Tool) -> Option<PathBuf> {
        let (named, beside) = match t {
            Tool::Pmd => (self.pmd.as_ref(), None),
            Tool::Iproxy => (self.iproxy.as_ref(), None),
            Tool::IdeviceId => (self.idevice_id.as_ref(), None),
            Tool::Ideviceinfo | Tool::Devmodectl => (None, self.find(Tool::IdeviceId)),
        };
        if let Some(p) = named {
            return executable(p).then(|| p.clone());
        }
        beside
            .as_deref()
            .and_then(Path::parent)
            .into_iter()
            .chain(self.dirs.iter().map(PathBuf::as_path))
            .map(|d| d.join(t.file()))
            .find(|p| executable(p))
    }

    /// The path of a tool, or the words for a person: what is missing and how to install it.
    pub fn path(&self, t: Tool) -> Result<PathBuf, String> {
        self.find(t)
            .ok_or_else(|| format!("{} is not installed: {}", t.file(), t.hint()))
    }

    /// Run a tool with a time limit. Err: the tool is missing. The outcome says how the run went.
    pub fn run(&self, t: Tool, args: &[&str], limit: Duration) -> Result<Outcome, String> {
        let mut c = Command::new(self.path(t)?);
        c.args(args);
        Ok(exec::run(c, limit, Opts::default()))
    }

    /// `[{"name","path","hint"}]` for `status`: a missing tool has a null path and its install hint.
    pub fn status(&self) -> Value {
        arr(Tool::ALL
            .iter()
            .map(|t| {
                let p = self.find(*t);
                let mut o = obj(vec![
                    ("name", s(t.file())),
                    (
                        "path",
                        p.as_ref().map_or(Value::Null, |p| s(&p.to_string_lossy())),
                    ),
                ]);
                if p.is_none() {
                    o.set("hint", s(t.hint()));
                }
                o
            })
            .collect())
    }
}

/// Both streams of a finished tool, in one text, for the parsers.
pub fn text(o: &Outcome) -> String {
    format!("{}{}", o.stdout, o.stderr)
}

// ── processes it starts ────────────────────────────────────────────────────────────────────────

/// What a process is, for the exact-argv rule: the program's file name and the argv after it.
pub struct Want {
    pub program: &'static str,
    /// Each argv that counts: the one this version starts, then those of older versions.
    pub tails: Vec<Vec<String>>,
}

impl Want {
    pub fn runner(d: &Device) -> Want {
        Want {
            program: "pymobiledevice3",
            tails: match d.personal {
                // The owner's own phone never keeps a runner that is open to the network.
                Some(_) => vec![d.runner_tail()],
                None => vec![d.runner_tail(), d.runner_tail_open()],
            },
        }
    }

    /// A runner from an older version, whose WDA the whole network reaches.
    pub fn open_runner(d: &Device) -> Want {
        Want {
            program: "pymobiledevice3",
            tails: vec![d.runner_tail_open()],
        }
    }

    pub fn forward(d: &Device) -> Want {
        Want {
            program: "iproxy",
            tails: vec![d.forward_tail()],
        }
    }

    pub fn is(&self, argv: &[String]) -> bool {
        self.tails.iter().any(|t| argv_is(argv, self.program, t))
    }
}

/// A process this daemon started or adopted: pid, start time (so a reused pid is not mistaken for it) and argv.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rec {
    pub pid: i32,
    pub start_us: u64,
    pub argv: Vec<String>,
}

impl Rec {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("pid", n(self.pid)),
            ("start_us", n(self.start_us as f64)),
            ("argv", arr(self.argv.iter().map(|a| s(a)).collect())),
        ])
    }

    pub fn from_json(v: &Value) -> Option<Rec> {
        Some(Rec {
            pid: i32::try_from(v.num_of("pid")? as i64)
                .ok()
                .filter(|p| *p > 1)?,
            start_us: v.num_of("start_us")? as u64,
            argv: v
                .field("argv")?
                .as_arr()?
                .iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect(),
        })
    }

    /// Is it still the process that was recorded (same pid, same start time, not a zombie)?
    pub fn alive(&self) -> bool {
        bold_sys::identity(self.pid).is_some_and(|(start, _)| start == self.start_us)
    }

    /// Alive, ours (the daemon's uid), and still running exactly `want`. Only such a pid is ever signalled.
    pub fn verified(&self, want: &Want) -> bool {
        bold_sys::identity(self.pid)
            .is_some_and(|(start, uid)| start == self.start_us && uid == bold_sys::euid())
            && bold_sys::proc_argv(self.pid).is_some_and(|a| want.is(&a))
    }

    /// TERM now, KILL after `grace` if it is still that process. Never another process. Returns false when it was not
    /// verified and so was left alone.
    pub fn stop(&self, want: Want, grace: Duration) -> bool {
        if !self.verified(&want) {
            return false;
        }
        let _ = bold_sys::send_signal(self.pid, bold_sys::SIGTERM);
        let rec = self.clone();
        let _ = std::thread::Builder::new()
            .name("device-kill".into())
            .spawn(move || {
                let end = Instant::now() + grace;
                while Instant::now() < end {
                    if !rec.alive() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if rec.verified(&want) {
                    let _ = bold_sys::send_signal(rec.pid, bold_sys::SIGKILL);
                }
            });
        true
    }
}

/// Ask WDA to end. When only its runner on the Mac ends, WDA goes on answering on the phone for up to a minute. Its
/// answer is not JSON, and an unplugged phone gives none: the caller stops the runner in any case.
pub fn wda_shutdown(port: u16) {
    let _ = http(port, "GET", "/wda/shutdown", None, Duration::from_secs(3));
}

/// The live processes of this uid that run exactly `want`, oldest first. The only adoption from outside.
pub fn scan(want: &Want) -> Vec<Rec> {
    let me = std::process::id() as i32;
    let uid = bold_sys::euid();
    let mut rows: Vec<_> = bold_sys::proc_table()
        .into_iter()
        .flatten()
        .filter(|r| r.uid == uid && r.pid != me && r.stat != 5 && r.pid > 1)
        .collect();
    rows.sort_by_key(|r| r.start_us);
    rows.into_iter()
        .filter_map(|r| {
            let argv = bold_sys::proc_argv(r.pid)?;
            want.is(&argv).then_some(Rec {
                pid: r.pid,
                start_us: r.start_us,
                argv,
            })
        })
        .collect()
}

/// Start `path args...` in its own process group, stdout and stderr to `log` (appended, mode 0600), with `header`
/// first. It outlives this daemon: the next daemon adopts it. A thread waits for it, so it never stays a zombie.
pub fn spawn_detached(
    path: &Path,
    args: &[String],
    log: &Path,
    header: &str,
) -> Result<Rec, String> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)
        .map_err(|e| format!("cannot open {}: {e}", log.display()))?;
    let _ = f.write_all(header.as_bytes());
    let out = f.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(f)
        .process_group(0);
    let mut child =
        exec::spawn_alone(&mut cmd).map_err(|e| format!("cannot start {}: {e}", path.display()))?;
    let pid = child.id() as i32;
    let start_us = bold_sys::identity(pid).map(|(s, _)| s);
    let _ = std::thread::Builder::new()
        .name("device-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    let start_us = start_us.ok_or(format!(
        "{} ended at once: see {}",
        path.display(),
        log.display()
    ))?;
    let mut argv = vec![path.to_string_lossy().into_owned()];
    argv.extend(args.iter().cloned());
    Ok(Rec {
        pid,
        start_us,
        argv,
    })
}

// ── WDA over loopback HTTP ─────────────────────────────────────────────────────────────────────

const MAX_ANSWER: usize = 1 << 20;

/// One request and its answer: the HTTP status and the body as JSON (`Null` when the body is not JSON). `limit`
/// covers the connect, the write and every read.
pub fn http(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    limit: Duration,
) -> Result<(u16, Value), String> {
    let (code, answer) = http_client::request(
        SocketAddr::from(([127, 0, 0, 1], port)),
        method,
        path,
        body.map(json::to_string).as_deref(),
        Instant::now() + limit,
        MAX_ANSWER,
    )?;
    Ok((code, json::parse(answer.trim()).unwrap_or(Value::Null)))
}

/// `GET /status` answers with `value.ready == true`.
pub fn wda_ready(port: u16) -> bool {
    wda_status(port).0
}

/// `GET /status`: is WDA ready, and the id of its one live session.
pub fn wda_status(port: u16) -> (bool, Option<String>) {
    let Ok((_, v)) = http(port, "GET", "/status", None, Duration::from_secs(5)) else {
        return (false, None);
    };
    let ready = v
        .field("value")
        .and_then(|x| x.get("ready"))
        .and_then(Value::as_bool)
        == Some(true);
    (ready, v.str_of("sessionId"))
}

/// The WDA session of the daemon: `current` when it still answers, else a new one with the settings that keep a test
/// from waiting for the screen to idle. None when WDA does not give one.
pub fn wda_session(port: u16, current: Option<&str>) -> Option<String> {
    if let Some(id) = current {
        let live = http(
            port,
            "GET",
            &format!("/session/{id}"),
            None,
            Duration::from_secs(5),
        )
        .is_ok_and(|(_, v)| v.field("value").is_some_and(|x| x.field("error").is_none()));
        if live {
            return Some(id.to_string());
        }
    }
    let caps = obj(vec![(
        "capabilities",
        obj(vec![(
            "alwaysMatch",
            obj(vec![("shouldWaitForQuiescence", Value::Bool(false))]),
        )]),
    )]);
    let (_, v) = http(
        port,
        "POST",
        "/session",
        Some(&caps),
        Duration::from_secs(60),
    )
    .ok()?;
    let id = v
        .str_of("sessionId")
        .or_else(|| v.field("value").and_then(|x| x.str_of("sessionId")))?;
    let settings = obj(vec![(
        "settings",
        obj(vec![
            ("waitForIdleTimeout", n(0)),
            ("animationCoolOffTimeout", n(0)),
        ]),
    )]);
    let _ = http(
        port,
        "POST",
        &format!("/session/{id}/appium/settings"),
        Some(&settings),
        Duration::from_secs(5),
    );
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_resolve_by_name_then_path_and_a_named_path_that_is_not_there_is_missing() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("bdt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for f in ["idevice_id", "ideviceinfo", "iproxy"] {
            std::fs::write(d.join(f), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(d.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(d.join("pymobiledevice3"), "not executable").unwrap();
        let t = Tools::resolve(
            Some(d.join("pymobiledevice3")),
            None,
            Some(d.join("idevice_id")),
            None,
            Some(d.clone().into_os_string()),
        );
        assert!(t.path(Tool::IdeviceId).is_ok());
        assert!(t.path(Tool::Ideviceinfo).is_ok(), "found beside idevice_id");
        assert!(t.path(Tool::Iproxy).is_ok(), "found on PATH");
        let m = t.path(Tool::Pmd).unwrap_err();
        assert!(
            m.contains("pymobiledevice3 is not installed") && m.contains("pipx install"),
            "{m}"
        );
        assert!(json::to_string(&t.status()).contains("\"hint\""));
        // Installed while the daemon runs, as the hint says.
        let exe = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(d.join("pymobiledevice3"), exe).unwrap();
        assert_eq!(
            t.path(Tool::Pmd).unwrap().file_name().unwrap(),
            "pymobiledevice3"
        );
        assert!(json::to_string(&t.status()).contains("/pymobiledevice3\""));
        let _ = std::fs::remove_dir_all(&d);
    }
}
