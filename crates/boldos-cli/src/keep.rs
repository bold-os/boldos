//! `boldos keep`: one command of the owner that BoldOS keeps running (docs/parts/keep.md).
//!
//! It runs as the owner, in the owner's login session, and helperd has no part in it. Each command is one LaunchAgent in
//! `~/Library/LaunchAgents`, and that file is the only record: the command, its folder and `PATH`, and `Disabled` when a
//! person stopped it. launchd does the rest: it starts the command at the login and 10 s after it ends.
//!
//! The job's script writes a start line into the command's log, starts `boldos keep cap` beside it (launchd does not
//! limit a log file) and becomes the command, so launchd, the Keychain and the permission prompts see the command itself.
//! The start lines tell a command that ends again and again from one that runs: launchd counts starts, not when.

use crate::child::fail;
use crate::plain_text;
use bold_proto::envelope::{Envelope, Request, Response};
use bold_proto::json::{self, arr, n, obj, opt_s, s, Value};
use bold_proto::launchagent::{no_session, render, unxml, xml, NO_SUCH_SERVICE};
use bold_proto::{ident, logcap, paths, time, ExitCode, VerifyLine};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const USAGE: &str =
    "usage: boldos keep [--json] | keep add NAME -- CMD... | keep start|stop|remove NAME";
/// `$1` is the log, the rest is the command. The start line begins on its own line, whatever the last run printed.
const SCRIPT: &str = r#"l=$1; shift; printf '\n== boldos keep: start %s\n' "$(/bin/date -u +%Y-%m-%dT%H:%M:%SZ)"; (/Library/BoldOS/bin/boldos keep cap "$l" $$ >/dev/null 2>&1 &); exec "$@""#;
const MARK: &str = "== boldos keep: ";
const START_LINE: &str = "== boldos keep: start ";
/// `keep stop` writes it: the starts before it are a person's, not a loop.
const STOP_LINE: &str = "== boldos keep: stopped";
/// So many starts in this time are a command that ends again and again.
const LOOP_STARTS: usize = 3;
const LOOP_MS: i64 = 10 * 60 * 1000;
const TAIL_LINES: usize = 5;
/// More starts than launchd makes in `LOOP_MS`.
const STARTS_KEPT: usize = 100;
const LINE_MAX: usize = 4096;
/// launchd kills a job that does not end 20 s after the stop.
const GONE: Duration = Duration::from_secs(30);
/// So long launchctl may give an answer that is none.
const NO_ANSWER: Duration = Duration::from_secs(5);
const CAP_EVERY: Duration = Duration::from_secs(30);

type Failure = (ExitCode, String);

struct Keeper {
    home: PathBuf,
    uid: u32,
    launchctl: PathBuf,
    /// When the Mac started: a start from before is no part of a loop.
    boot_ms: i64,
}

/// What launchd says of a job.
#[derive(Debug, PartialEq, Eq)]
enum Job {
    Running(String),
    /// Loaded and not running now, for example in the 10 s before the next start.
    Loaded,
    /// launchd cannot start it: its folder or its log is gone.
    CannotStart,
    Absent,
    /// The owner is not logged in at the screen.
    NoSession,
    Unknown(String),
}

/// One kept command, as `keep` shows it.
struct Shown {
    name: String,
    state: String,
    red: bool,
    pid: Option<String>,
    last_exit: Option<String>,
    command: Vec<String>,
    tail: Vec<String>,
}

fn label(name: &str) -> String {
    format!("{}{name}", paths::KEEP_AGENT_PREFIX)
}

/// The value after `key = ` in `launchctl print`.
fn print_field(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix(" = "))
        .map(str::to_string)
}

/// How the last run ended: `exit 3`, `Killed: 9`. None when it did not end yet or ended with 0.
fn last_exit(text: &str) -> Option<String> {
    print_field(text, "last terminating signal").or_else(|| {
        let c = print_field(text, "last exit code")?;
        let code = c.split(':').next()?.trim().parse::<i32>().ok()?;
        (code != 0).then(|| format!("exit {code}"))
    })
}

/// The command of a plist that `keep add` wrote.
fn command_of(plist: &str) -> Option<Vec<String>> {
    let (_, rest) = plist.split_once("<key>ProgramArguments</key>")?;
    let (args, _) = rest.split_once("</array>")?;
    let args: Vec<String> = args
        .split("<string>")
        .skip(1)
        .filter_map(|a| Some(unxml(a.split_once("</string>")?.0)))
        .collect();
    // sh -c SCRIPT NAME LOG CMD...
    (args.len() > 5).then(|| args[5..].to_vec())
}

/// The folder of a plist that `keep add` wrote.
fn folder_of(plist: &str) -> Option<String> {
    let (_, rest) = plist.split_once("<key>WorkingDirectory</key><string>")?;
    Some(unxml(rest.split_once("</string>")?.0))
}

/// launchd gives a job 256 open files, which is little for an agent with file watchers and many children.
const FILES: &str =
    "  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>10240</integer></dict>\n";
const ON: &str = "  <key>Disabled</key><false/>\n";
const OFF: &str = "  <key>Disabled</key><true/>\n";

impl Keeper {
    fn here() -> Result<Keeper, Failure> {
        let sudo = std::env::var_os("SUDO_USER").is_some();
        let uid = nix::unistd::getuid().as_raw();
        if uid == 0 || sudo {
            return Err((
                ExitCode::RefusedByPolicy,
                "boldos keep runs a command as you: run it as yourself, without sudo".into(),
            ));
        }
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .ok_or((ExitCode::Usage, "HOME is not set".to_string()))?;
        Ok(Keeper {
            home: home.into(),
            uid,
            launchctl: "/bin/launchctl".into(),
            boot_ms: bold_cpu::since_boot::boot_secs().map_or(0, |t| t as i64 * 1000),
        })
    }

    fn agents(&self) -> PathBuf {
        self.home.join("Library/LaunchAgents")
    }

    fn plist(&self, name: &str) -> PathBuf {
        self.agents().join(format!("{}.plist", label(name)))
    }

    fn log(&self, name: &str) -> PathBuf {
        self.home
            .join("Library/Logs/BoldOS")
            .join(format!("keep-{name}.log"))
    }

    fn launchctl(&self, args: &[&str]) -> bold_proto::exec::Outcome {
        let mut c = Command::new(&self.launchctl);
        c.args(args);
        bold_proto::exec::run(
            c,
            Duration::from_secs(40),
            bold_proto::exec::Opts::default(),
        )
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self, name: &str) -> String {
        format!("gui/{}/{}", self.uid, label(name))
    }

    /// The job, and the text of `launchctl print`.
    fn job(&self, name: &str) -> (Job, String) {
        let o = self.launchctl(&["print", &self.target(name)]);
        let job = match o.code {
            Some(0) => match print_field(o.full_lines(), "pid") {
                Some(pid) => Job::Running(pid),
                None if o.stdout.contains("job state = spawn failed") => Job::CannotStart,
                None if o.stdout_cut => Job::Unknown(format!("launchctl: {}", o.why())),
                None => Job::Loaded,
            },
            Some(NO_SUCH_SERVICE) => Job::Absent,
            Some(c) if no_session(c) => Job::NoSession,
            _ => Job::Unknown(format!("launchctl: {}", o.why())),
        };
        (job, o.stdout)
    }

    fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.agents())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let f = e.file_name().into_string().ok()?;
                let name = f
                    .strip_prefix(paths::KEEP_AGENT_PREFIX)?
                    .strip_suffix(".plist")?;
                Some(name.to_string())
            })
            .collect();
        v.sort();
        v
    }

    fn read(&self, name: &str) -> Result<String, Failure> {
        std::fs::read_to_string(self.plist(name)).map_err(|e| {
            let why = if e.kind() == std::io::ErrorKind::NotFound {
                format!("nothing is kept under the name '{name}': see boldos keep")
            } else {
                format!("{}: {e}", self.plist(name).display())
            };
            (ExitCode::StateConflict, why)
        })
    }

    fn write(&self, name: &str, text: &str) -> Result<(), Failure> {
        // 0600: a command line can hold a key.
        bold_proto::fsx::write_atomic(&self.plist(name), text.as_bytes(), 0o600, true).map_err(
            |e| {
                (
                    ExitCode::Internal,
                    format!("{}: {e}", self.plist(name).display()),
                )
            },
        )
    }

    fn show(&self, name: &str, now_ms: i64) -> Shown {
        let mut v = Shown {
            name: name.to_string(),
            state: String::new(),
            red: false,
            pid: None,
            last_exit: None,
            command: Vec::new(),
            tail: Vec::new(),
        };
        let text = match self.read(name) {
            Ok(t) => t,
            Err((_, why)) => {
                (v.state, v.red) = (format!("unknown: {why}"), true);
                return v;
            }
        };
        v.command = command_of(&text).unwrap_or_default();
        let (job, print) = self.job(name);
        if text.contains(OFF) {
            // Red after `launchctl enable` by hand, or after a stop that did not end it.
            (v.state, v.red) = match job {
                Job::Absent | Job::NoSession => ("stopped".into(), false),
                Job::Running(pid) => {
                    v.pid = Some(pid);
                    ("stopped, but it still runs".into(), true)
                }
                Job::Loaded | Job::CannotStart => {
                    ("stopped, but launchd still starts it".into(), true)
                }
                Job::Unknown(why) => (format!("unknown: {why}"), true),
            };
            return v;
        }
        v.last_exit = last_exit(&print);
        let (starts, tail) = log_facts(&self.log(name));
        let since = self.boot_ms.max(now_ms - LOOP_MS);
        let recent = starts
            .iter()
            .filter(|t| **t > since && **t <= now_ms)
            .count();
        // launchd says it only after some tries, so the folder is looked at here too.
        let gone = folder_of(&text).filter(|d| !Path::new(d).is_dir());
        (v.state, v.red) = match job {
            Job::NoSession => ("needs login".into(), false),
            Job::Absent => (format!("not loaded: run boldos keep start {name}"), true),
            Job::Unknown(why) => (format!("unknown: {why}"), true),
            Job::Loaded | Job::CannotStart if gone.is_some() => (
                format!(
                    "launchd cannot start it: the folder {} is not there",
                    gone.unwrap_or_default()
                ),
                true,
            ),
            Job::CannotStart => ("launchd cannot start it".into(), true),
            Job::Running(_) | Job::Loaded if recent >= LOOP_STARTS => (
                format!("ends again and again: {recent} starts in 10 minutes"),
                true,
            ),
            Job::Running(ref pid) => {
                v.pid = Some(pid.clone());
                ("running".into(), false)
            }
            Job::Loaded => ("starting".into(), false),
        };
        if v.red {
            v.tail = tail;
        }
        v
    }

    fn all(&self) -> Vec<Shown> {
        let now = time::now_ms();
        self.names().iter().map(|x| self.show(x, now)).collect()
    }

    /// Load the job. Ok(false): nobody is logged in, so launchd starts it at the login.
    fn load(&self, name: &str) -> Result<bool, Failure> {
        match self.job(name).0 {
            Job::NoSession => return Ok(false),
            Job::Running(_) => return Ok(true),
            Job::Loaded | Job::CannotStart => {
                let o = self.launchctl(&["kickstart", &self.target(name)]);
                return if o.success() || matches!(self.job(name).0, Job::Running(_)) {
                    Ok(true)
                } else {
                    Err((
                        ExitCode::Internal,
                        format!("launchd did not start it: {} {}", o.why(), o.stderr_tail()),
                    ))
                };
            }
            Job::Absent | Job::Unknown(_) => {}
        }
        let plist = self.plist(name);
        let o = self.launchctl(&["bootstrap", &self.domain(), &plist.to_string_lossy()]);
        if o.success() {
            Ok(true)
        } else {
            Err((
                ExitCode::Internal,
                format!("launchd did not take it: {} {}", o.why(), o.stderr_tail()),
            ))
        }
    }

    /// End the job, and wait until launchd does not have it.
    fn unload(&self, name: &str) -> Result<(), Failure> {
        let t0 = Instant::now();
        loop {
            match self.job(name).0 {
                Job::Absent | Job::NoSession => return Ok(()),
                Job::Unknown(why) if t0.elapsed() > NO_ANSWER => {
                    return Err((ExitCode::Internal, format!("'{name}': {why}")))
                }
                _ if t0.elapsed() > GONE => {
                    return Err((
                        ExitCode::StateConflict,
                        format!("'{name}' still runs {} s after the stop", GONE.as_secs()),
                    ))
                }
                _ => {
                    self.launchctl(&["bootout", &self.target(name)]);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn add(&self, name: &str, cmd: &[String]) -> Result<bool, Failure> {
        if !ident::plugin_id_ok(name) {
            return Err((
                ExitCode::Usage,
                "a name has 1 to 40 of a-z, 0-9 and -, a letter first".into(),
            ));
        }
        if self.plist(name).exists() {
            return Err((
                ExitCode::StateConflict,
                format!("'{name}' is there already: boldos keep remove {name} first"),
            ));
        }
        let cwd = std::env::current_dir()
            .map_err(|e| (ExitCode::Usage, format!("the current folder: {e}")))?;
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let mut cmd = cmd.to_vec();
        cmd[0] = program(&cmd[0], &cwd, &path).ok_or_else(|| {
            (
                ExitCode::Usage,
                format!("there is no program '{}'", plain_text(&cmd[0])),
            )
        })?;
        let log = self.log(name);
        for d in [Some(self.agents()), log.parent().map(Path::to_path_buf)]
            .iter()
            .flatten()
        {
            std::fs::create_dir_all(d)
                .map_err(|e| (ExitCode::Internal, format!("{}: {e}", d.display())))?;
        }
        let key = |k: &str, p: &Path| {
            format!(
                "  <key>{k}</key><string>{}</string>\n",
                xml(&p.to_string_lossy())
            )
        };
        let extra = [
            key("WorkingDirectory", &cwd),
            key("StandardOutPath", &log),
            key("StandardErrorPath", &log),
            FILES.to_string(),
            ON.to_string(),
        ]
        .concat();
        let mut argv: Vec<String> = ["/bin/sh", "-c", SCRIPT, name].map(String::from).to_vec();
        argv.push(log.to_string_lossy().into_owned());
        argv.extend(cmd);
        let text = render(&label(name), &argv, &[("PATH".into(), path)], &extra, true);
        // A job whose file somebody deleted by hand still runs the old command.
        self.unload(name)?;
        self.mark_stopped(name);
        self.write(name, &text)?;
        self.load(name).inspect_err(|_| {
            let _ = std::fs::remove_file(self.plist(name));
        })
    }

    fn start(&self, name: &str) -> Result<bool, Failure> {
        let text = self.read(name)?;
        if let Some(d) = folder_of(&text).filter(|d| !Path::new(d).is_dir()) {
            return Err((
                ExitCode::StateConflict,
                format!("launchd cannot start it: the folder {d} is not there"),
            ));
        }
        if text.contains(OFF) {
            self.write(name, &text.replace(OFF, ON))?;
        }
        self.load(name)
    }

    /// The file first: whatever happens to the stop, the next login does not start it.
    fn stop(&self, name: &str) -> Result<(), Failure> {
        let text = self.read_or_loaded(name)?;
        if !text.is_empty() && !text.contains(OFF) {
            if !text.contains(ON) {
                return Err((
                    ExitCode::StateConflict,
                    format!(
                        "{} was changed by hand: boldos keep remove {name}",
                        self.plist(name).display()
                    ),
                ));
            }
            self.write(name, &text.replace(ON, OFF))?;
        }
        self.unload(name)?;
        self.mark_stopped(name);
        Ok(())
    }

    /// Without the line the next starts can read as a loop for 10 minutes; the stop itself is done.
    fn mark_stopped(&self, name: &str) {
        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(self.log(name))
            .and_then(|mut f| write!(f, "\n{STOP_LINE}\n"));
    }

    /// The file; empty when somebody deleted it by hand and launchd still has the job.
    fn read_or_loaded(&self, name: &str) -> Result<String, Failure> {
        match self.read(name) {
            // Only a file that is not there: one that cannot be read would start the command at the next login.
            Err(_)
                if !self.plist(name).exists()
                    && !matches!(self.job(name).0, Job::Absent | Job::NoSession) =>
            {
                Ok(String::new())
            }
            r => r,
        }
    }

    /// The file is switched off first, as in `stop`: the command can remove itself, and launchd then ends this process
    /// with it.
    fn remove(&self, name: &str) -> Result<(), Failure> {
        let text = self.read_or_loaded(name)?;
        // No room for the change, or a file changed by hand: it goes now.
        let off = text.contains(OFF)
            || text.contains(ON) && self.write(name, &text.replace(ON, OFF)).is_ok();
        if !off {
            let _ = std::fs::remove_file(self.plist(name));
        }
        self.unload(name)?;
        let log = self.log(name);
        // The plist last: with it the command is still in the list, and a second remove finishes.
        for p in [logcap::old_name(&log), log, self.plist(name)] {
            match std::fs::remove_file(&p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err((ExitCode::Internal, format!("{}: {e}", p.display())))
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The command's last starts since a person stopped it, oldest first, and the last lines that it printed. The part that
/// the cap put aside is read first. The cap writes a start line again, so each start counts once.
fn log_facts(log: &Path) -> (Vec<i64>, Vec<String>) {
    let mut starts = Vec::new();
    let mut tail: VecDeque<String> = VecDeque::new();
    for p in [logcap::old_name(log), log.to_path_buf()] {
        each_line(&p, |l| {
            if l == STOP_LINE {
                starts.clear();
            } else if let Some(t) = l.strip_prefix(START_LINE).and_then(time::parse) {
                if !starts.contains(&t) {
                    starts.push(t);
                }
                if starts.len() > STARTS_KEPT {
                    starts.remove(0);
                }
            } else if !l.starts_with(MARK) && !l.trim().is_empty() {
                tail.push_back(plain_text(l).chars().take(200).collect());
                if tail.len() > TAIL_LINES {
                    tail.pop_front();
                }
            }
        });
    }
    (starts, tail.into())
}

/// Each line of a file that can be very large: a piece at a time, and no more than the first `LINE_MAX` bytes of a line.
fn each_line(path: &Path, mut f: impl FnMut(&str)) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let mut r = std::io::BufReader::with_capacity(1 << 16, file);
    let mut line: Vec<u8> = Vec::new();
    loop {
        let (used, end) = match r.fill_buf() {
            Ok(b) if !b.is_empty() => {
                let nl = b.iter().position(|c| *c == b'\n');
                let part = &b[..nl.unwrap_or(b.len())];
                line.extend_from_slice(&part[..part.len().min(LINE_MAX - line.len())]);
                (part.len() + usize::from(nl.is_some()), nl.is_some())
            }
            _ => break,
        };
        r.consume(used);
        if end {
            f(&String::from_utf8_lossy(&line));
            line.clear();
        }
    }
    if !line.is_empty() {
        f(&String::from_utf8_lossy(&line));
    }
}

/// The full path of the program: from the folder when it has a `/`, else from `PATH`. launchd has neither.
fn program(word: &str, cwd: &Path, path: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &PathBuf| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let found = if word.contains('/') {
        Some(cwd.join(word)).filter(runs)
    } else {
        std::env::split_paths(path)
            .map(|d| cwd.join(d).join(word))
            .find(runs)
    };
    Some(found?.to_string_lossy().into_owned())
}

/// Cut the log at `bytes`. The last start lines go into the new one: without them a command that prints much and ends
/// again and again looks healthy.
fn cut(log: &Path, bytes: u64) {
    if !std::fs::metadata(log).is_ok_and(|m| m.len() > bytes) {
        return;
    }
    let (starts, _) = log_facts(log);
    if !matches!(logcap::cap_file(log, bytes), Ok(logcap::Capped::Rotated(_))) {
        return;
    }
    let last: String = starts[starts.len().saturating_sub(LOOP_STARTS)..]
        .iter()
        .map(|t| format!("\n{START_LINE}{}", time::fmt_ts(*t)))
        .collect();
    let _ = std::fs::OpenOptions::new()
        .append(true)
        .open(log)
        .and_then(|mut f| writeln!(f, "{last}"));
}

/// `keep cap LOG PID`: hold the log under its limit while the command runs.
fn cap(log: &Path, pid: i32) -> i32 {
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
        cut(log, logcap::CAP_BYTES);
        std::thread::sleep(CAP_EVERY);
    }
    0
}

fn to_json(v: &Shown) -> Value {
    obj(vec![
        ("name", s(&v.name)),
        ("state", s(&v.state)),
        ("ok", json::b(!v.red)),
        (
            "pid",
            v.pid
                .as_ref()
                .and_then(|p| p.parse::<f64>().ok())
                .map_or(Value::Null, n),
        ),
        ("last_exit", opt_s(&v.last_exit)),
        ("command", arr(v.command.iter().map(|c| s(c)).collect())),
        ("log_tail", arr(v.tail.iter().map(|c| s(c)).collect())),
    ])
}

fn text(list: &[Shown]) -> String {
    if list.is_empty() {
        return "nothing is kept. Add a command: boldos keep add NAME -- CMD...\n".into();
    }
    let mut out = String::new();
    for v in list {
        let mark = if v.red { "RED " } else { "ok  " };
        out.push_str(&format!("{mark} {}: {}", v.name, v.state));
        if let Some(e) = &v.last_exit {
            out.push_str(&format!(" (the last run ended with {e})"));
        }
        out.push_str(&format!("\n       {}\n", v.command.join(" ")));
        for l in &v.tail {
            out.push_str(&format!("       | {l}\n"));
        }
    }
    out
}

/// The kept commands in the answer to a full `verify`, one line each, for the command line and `mcp` alike. Nothing for
/// another verb, for the verify of one module, for root, and when nothing is kept.
pub fn add_lines(req: &Request, r: &mut Response) {
    if req.verb != "verify" || req.args.field("module").is_some() {
        return;
    }
    let Ok(k) = Keeper::here() else { return };
    for v in k.all() {
        let detail = [v.last_exit.clone().unwrap_or_default(), v.tail.join(" | ")].join(" ");
        let want = if v.state.starts_with("stopped,") {
            "stopped"
        } else if v.state == "stopped" {
            "info"
        } else {
            "running"
        };
        if v.red {
            r.envelope.ok = false;
            if r.exit == ExitCode::Ok {
                r.exit = ExitCode::VerifyFailed;
            }
        }
        let l = VerifyLine::new("keep", &v.name, want, &v.state, !v.red, detail.trim());
        r.envelope.checks.push(l.cut(80, 240));
    }
}

pub fn cmd(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if let ["cap", log, pid] = words[..] {
        return pid
            .parse()
            .map_or(ExitCode::Usage.code(), |p| cap(Path::new(log), p));
    }
    let k = match Keeper::here() {
        Ok(k) => k,
        Err((code, m)) => return fail(err, code, &m),
    };
    let at_login = |name: &str, now: bool| {
        if now {
            format!("'{name}' is started. Look: boldos keep")
        } else {
            format!("'{name}' needs login: it starts when you log in at the screen")
        }
    };
    let done = match words[..] {
        [] | ["--json"] => {
            let list = k.all();
            let red = list.iter().any(|v| v.red);
            if words.is_empty() {
                let _ = write!(out, "{}", text(&list));
            } else {
                let mut e = Envelope::new("keep", !red);
                e.data = Some(obj(vec![("keep", arr(list.iter().map(to_json).collect()))]));
                let _ = writeln!(out, "{}", json::to_string(&e.to_json()));
            }
            return if red {
                ExitCode::VerifyFailed
            } else {
                ExitCode::Ok
            }
            .code();
        }
        ["add", name, "--", _, ..] => k.add(name, &args[3..]).map(|now| at_login(name, now)),
        ["start", name] => k.start(name).map(|now| at_login(name, now)),
        ["stop", name] => k
            .stop(name)
            .map(|()| format!("'{name}' is stopped, also after a restart")),
        ["remove", name] => k.remove(name).map(|()| format!("'{name}' is removed")),
        _ => return fail(err, ExitCode::Usage, USAGE),
    };
    match done {
        Ok(m) => {
            let _ = writeln!(out, "{m}");
            0
        }
        Err((code, m)) => fail(err, code, &m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake launchd: a job is loaded while the file `loaded` is there; `gone` is a session that is not there.
    fn rig(tag: &str) -> (Keeper, PathBuf) {
        let home = std::env::temp_dir().join(format!("boldos-keep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let ctl = home.join("launchctl");
        let h = home.display();
        std::fs::write(
            &ctl,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{h}/calls'\n[ -e '{h}/gone' ] && exit 125\ncase $1 in\n\
                 print) [ -e '{h}/loaded' ] || exit 113; cat '{h}/loaded';;\n\
                 bootstrap) printf '\\tpid = 41\\n' > '{h}/loaded';;\nbootout) rm -f '{h}/loaded';;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let k = Keeper {
            home: home.clone(),
            uid: 501,
            launchctl: ctl,
            boot_ms: 0,
        };
        (k, home)
    }

    /// Of a part of the answer, a full line with the pid counts; without one the state is not known.
    #[test]
    fn a_part_of_the_launchd_answer_is_a_pid_or_unknown() {
        let (k, home) = rig("part");
        let ctl = std::fs::read_to_string(&k.launchctl).unwrap();
        std::fs::write(&k.launchctl, ctl.replace("print)", "print) sleep 8 &\n")).unwrap();
        std::fs::write(home.join("loaded"), "\tstate = x\n\tpid = 41\n\tpid").unwrap();
        assert!(matches!(k.job("bot").0, Job::Running(p) if p == "41"));
        std::fs::write(home.join("loaded"), "\tstate = x\n\tpid = 4").unwrap();
        assert!(matches!(k.job("bot").0, Job::Unknown(_)));
        let _ = std::fs::remove_dir_all(&home);
    }

    fn cmd_of(w: &[&str]) -> Vec<String> {
        w.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_command_is_one_file_from_add_to_remove() {
        let (k, home) = rig("life");
        let cmd = cmd_of(&["sh", "-c", "echo \"a & b\" > '<x>'"]);
        assert_eq!(k.add("bot", &cmd), Ok(true));
        let v = k.show("bot", 0);
        assert_eq!(
            (v.state.as_str(), v.red, v.pid.as_deref()),
            ("running", false, Some("41"))
        );
        assert_eq!(v.command[1..], cmd[1..]);
        assert!(v.command[0].ends_with("/sh") && v.command[0].starts_with('/'));
        let mode = std::fs::metadata(k.plist("bot"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(k.read("bot").unwrap().contains(FILES));
        assert_eq!(k.add("bot", &cmd).unwrap_err().0, ExitCode::StateConflict);
        // Stopped is in the file, so it holds after a restart.
        assert_eq!(k.stop("bot"), Ok(()));
        assert!(!home.join("loaded").exists());
        assert_eq!(k.show("bot", 0).state, "stopped");
        std::fs::write(home.join("loaded"), "\tpid = 9\n").unwrap();
        let v = k.show("bot", 0);
        assert!(v.red && v.state.contains("still runs"), "{}", v.state);
        // It ended a moment ago, and launchd starts it again.
        std::fs::write(home.join("loaded"), "\tstate = spawn scheduled\n").unwrap();
        let v = k.show("bot", 0);
        assert!(v.red && v.state.contains("still starts"), "{}", v.state);
        std::fs::remove_file(home.join("loaded")).unwrap();
        // Nobody is logged in: never "running".
        std::fs::write(home.join("gone"), "").unwrap();
        assert_eq!(k.start("bot"), Ok(false));
        assert_eq!(k.show("bot", 0).state, "needs login");
        std::fs::remove_file(home.join("gone")).unwrap();
        let v = k.show("bot", 0);
        assert!(v.red && v.state.starts_with("not loaded"), "{}", v.state);
        std::fs::write(k.log("bot"), "x\n").unwrap();
        assert_eq!(k.remove("bot"), Ok(()));
        assert!(!k.plist("bot").exists() && !k.log("bot").exists());
        assert!(k.names().is_empty());
        assert_eq!(k.remove("bot").unwrap_err().0, ExitCode::StateConflict);
        // The file is deleted by hand and the job still runs: remove ends it, and add never takes the old command.
        for by in ["remove", "stop", "add"] {
            std::fs::write(home.join("loaded"), "\tpid = 7\n").unwrap();
            if by == "add" {
                assert_eq!(k.add("bot", &cmd), Ok(true));
                assert_eq!(k.show("bot", 0).pid.as_deref(), Some("41"));
            } else {
                let done = if by == "stop" {
                    k.stop("bot")
                } else {
                    k.remove("bot")
                };
                assert_eq!(done, Ok(()));
                assert!(!home.join("loaded").exists());
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A command that removes itself: launchd ends the job's processes, and the one that asked for it is one of them.
    #[test]
    fn a_remove_that_is_cut_off_does_not_leave_a_command_that_comes_back() {
        let (k, home) = rig("self");
        assert_eq!(k.add("bot", &cmd_of(&["/bin/sh"])), Ok(true));
        // The caller is gone in the `bootout`: here the fake launchctl keeps the job, so `remove` cannot finish.
        let at_bootout = home.join("at-bootout");
        std::fs::write(
            &k.launchctl,
            format!(
                "#!/bin/sh\ncase $1 in\nprint) printf '\\tpid = 41\\n';;\nbootout) cp '{}' '{}'; exec sleep 60;;\nesac\n",
                k.plist("bot").display(),
                at_bootout.display()
            ),
        )
        .unwrap();
        let (plist, ctl) = (k.plist("bot"), k.launchctl.clone());
        std::thread::spawn(move || k.remove("bot"));
        let t0 = Instant::now();
        while !std::fs::metadata(&at_bootout).is_ok_and(|m| m.len() > 0) {
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "no bootout: {ctl:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(std::fs::read_to_string(&plist).unwrap().contains(OFF));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// No new file can be made (a full disk): `remove` still ends the command. And a start with no folder is refused.
    #[test]
    fn remove_needs_no_room_and_start_needs_the_folder() {
        let (k, home) = rig("room");
        assert_eq!(k.add("bot", &cmd_of(&["/bin/sh"])), Ok(true));
        let p = k.plist("bot");
        let text = std::fs::read_to_string(&p).unwrap();
        let folder = folder_of(&text).unwrap();
        std::fs::write(&p, text.replace(&xml(&folder), "/nonexistent/folder")).unwrap();
        let (code, why) = k.start("bot").unwrap_err();
        assert_eq!(code, ExitCode::StateConflict);
        assert!(why.contains("/nonexistent/folder"), "{why}");
        let mode = |m| std::fs::set_permissions(k.agents(), std::fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        let r = k.remove("bot");
        mode(0o700).unwrap();
        assert!(r.is_err(), "the test folder lets nothing go");
        assert!(
            !home.join("loaded").exists(),
            "the command ended all the same"
        );
        assert_eq!(k.remove("bot"), Ok(()));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_cap_keeps_the_last_starts() {
        let (k, home) = rig("cap");
        let log = k.log("bot");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        // Three runs, each longer than the cap, and a cut after each.
        for t in ["10:09:00", "10:09:12", "10:09:24"] {
            let run = format!("\n{START_LINE}2026-12-24T{t}Z\n{}", "x".repeat(2000));
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)
                .and_then(|mut f| f.write_all(run.as_bytes()))
                .unwrap();
            cut(&log, 1000);
        }
        assert_eq!(log_facts(&log).0.len(), 3);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The real script: a start line is whole behind output that has no newline.
    #[test]
    fn the_start_line_begins_a_line() {
        let o = Command::new("/bin/sh")
            .args(["-c", SCRIPT, "bot", "/dev/null", "/bin/echo", "x"])
            .output()
            .unwrap();
        let t = format!("no token{}", String::from_utf8_lossy(&o.stdout));
        let l: Vec<&str> = t.lines().collect();
        assert_eq!((l[0], l[2]), ("no token", "x"));
        assert!(time::parse(l[1].strip_prefix(START_LINE).unwrap()).is_some());
    }

    #[test]
    fn a_command_that_ends_again_and_again_is_red_with_its_last_lines() {
        let (mut k, home) = rig("loop");
        assert_eq!(k.add("bot", &cmd_of(&["/bin/sh"])), Ok(true));
        std::fs::write(
            home.join("loaded"),
            "\tstate = spawn scheduled\n\tlast exit code = 3\n",
        )
        .unwrap();
        let path = k.log("bot");
        let log = |times: &[&str]| {
            let t: String = times
                .iter()
                .map(|t| format!("{START_LINE}2026-12-24T{t}Z\nno \u{1b}[31mtoken\n"))
                .collect();
            std::fs::write(&path, t).unwrap();
        };
        let now = time::parse("2026-12-24T10:10:00Z").unwrap();
        log(&["10:09:00", "10:09:12", "10:09:24"]);
        let v = k.show("bot", now);
        assert!(v.red && v.state.contains("3 starts"), "{}", v.state);
        assert_eq!(v.last_exit.as_deref(), Some("exit 3"));
        assert_eq!(v.tail.last().unwrap(), "no ?[31mtoken");
        // The Mac started after the second one: no loop.
        k.boot_ms = time::parse("2026-12-24T10:09:20Z").unwrap();
        assert!(!k.show("bot", now).red);
        k.boot_ms = 0;
        // A person stopped it after these starts: no loop.
        let t = std::fs::read_to_string(k.log("bot")).unwrap();
        std::fs::write(k.log("bot"), format!("{t}\n{STOP_LINE}\n")).unwrap();
        assert!(!k.show("bot", now).red);
        // The control: the same three ends in a longer time are no loop.
        log(&["08:09:00", "09:09:12", "10:09:24"]);
        let v = k.show("bot", now);
        assert_eq!((v.state.as_str(), v.red), ("starting", false));
        // launchd cannot start it at all, so the log has no start line.
        std::fs::write(home.join("loaded"), "\tjob state = spawn failed\n").unwrap();
        let v = k.show("bot", now);
        assert!(
            v.red && v.state.starts_with("launchd cannot"),
            "{}",
            v.state
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
