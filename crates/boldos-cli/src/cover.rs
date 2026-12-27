//! `boldos cover` (`docs/parts/cover.md`): Cover, the owner's app that blacks out the displays of a Mac while agents use it.
//!
//! Cover alone decides when to cover and when to lock. Here BoldOS reads its status file, passes the orders `up` and `lock`
//! to the app's own binary, and tells a person about a lock that nobody asked for (`cover watch`). No command uncovers or
//! unlocks: only macOS's lock screen ends a cover. It runs as the owner, never root, and never through helperd.

use crate::child::fail;
use crate::dirs;
use bold_proto::envelope::{AskUser, AskWhere, Envelope, Response};
use bold_proto::json::{self, b, n, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{exec, fsx, verb, ExitCode};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// `boldos cover` with a word. `cover` alone is the verb (`read`).
pub const WORDS: [&str; 3] = ["up", "lock", "watch"];
const USAGE: &str = "usage: boldos cover [up|lock] [--json] | boldos cover watch --notify CMD...";
/// Swift's dates count from 2001-01-01 UTC: that moment in Unix seconds.
const SWIFT_EPOCH_S: f64 = 978_307_200.0;
/// A lock is told after this long: a person who comes back at once needs no message.
const SETTLE_S: f64 = 60.0;
const TICK: Duration = Duration::from_secs(5);
/// A message that did not go out is tried again after this long, at most `TRIES` times in all.
const RETRY_S: f64 = 60.0;
const TRIES: u32 = 5;
const NOTIFY_LIMIT: Duration = Duration::from_secs(60);
/// The app starts itself when it does not run (10 s at most) and answers in 15 s.
const ORDER_LIMIT: Duration = Duration::from_secs(40);
/// Cover's word and macOS's own state can differ for this long after an order. Then the order did not work.
const AGREE: Duration = Duration::from_secs(3);
/// A Cover that crashed: its guard process locks the Mac within this long (it asks macOS again after 2 s).
const GUARD_S: f64 = 30.0;

/// What the status file says of a Cover that runs.
#[derive(Clone, Debug, PartialEq)]
struct Status {
    state: String,
    detail: String,
    /// Unix seconds.
    changed: f64,
    dry: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Seen {
    NotInstalled,
    /// No status file, or the app that wrote it is gone.
    NotRunning,
    /// The file is there and does not say what it must.
    Unreadable,
    Runs(Status),
}

/// Where Cover and macOS are read: the real places, or a test's fakes.
struct Places {
    /// The app's own binary, by its fixed path. Never `open`: to open the app covers the screen.
    app: PathBuf,
    status: PathBuf,
    ioreg: PathBuf,
    /// `AGREE`; shorter in a test.
    agree: Duration,
}

impl Places {
    fn real() -> Option<Places> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        Some(Places {
            app: "/Applications/Cover.app/Contents/MacOS/Cover".into(),
            status: Path::new(&home).join("Library/Application Support/Cover/status.json"),
            ioreg: "/usr/sbin/ioreg".into(),
            agree: AGREE,
        })
    }

    fn cover(&self) -> Seen {
        if !self.app.is_file() {
            return Seen::NotInstalled;
        }
        let text = match std::fs::read_to_string(&self.status) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Seen::NotRunning,
            Err(_) => return Seen::Unreadable,
        };
        parse(&text, |pid| {
            bold_sys::identity(pid).map(|(start_us, _)| start_us as f64 / 1e6)
        })
    }

    /// Is this login's screen locked, or not the one at the display? None: macOS did not say.
    fn locked(&self) -> Option<bool> {
        let mut cmd = Command::new(&self.ioreg);
        cmd.args(["-n", "Root", "-d1", "-w0"]);
        let o = exec::run(cmd, Duration::from_secs(10), exec::Opts::default());
        if !o.whole() {
            return None;
        }
        console_locked(&o.stdout, nix::unistd::getuid().as_raw())
    }
}

/// The status file. `started`: when the process of a pid started (Unix seconds), None when it is gone. A process that is
/// younger than the file is another one with the same pid.
fn parse(text: &str, started: impl Fn(i32) -> Option<f64>) -> Seen {
    let read = || {
        let v = json::parse(text).ok()?;
        let pid = v.num_of("pid").filter(|p| *p > 0.0)? as i32;
        let status = Status {
            state: v.str_of("state").filter(|x| !x.is_empty())?,
            detail: v.str_of("detail")?,
            changed: v.num_of("changed")? + SWIFT_EPOCH_S,
            dry: v.field("dry").and_then(Value::as_bool)?,
        };
        Some((pid, status))
    };
    let Some((pid, status)) = read() else {
        return Seen::Unreadable;
    };
    match started(pid) {
        // One second for the rounding of the two clocks.
        Some(t) if t <= status.changed + 1.0 => Seen::Runs(status),
        _ => Seen::NotRunning,
    }
}

/// `ioreg -n Root`: the line `"IOConsoleUsers" = ({"kCGSSessionUserIDKey"=501,...},...)`. `CGSSessionScreenIsLocked` is there
/// only while the screen is locked. A login that is not in the list, or not on the console, cannot use the screen.
fn console_locked(text: &str, uid: u32) -> Option<bool> {
    let users = text.lines().find_map(|l| {
        l.trim_start_matches([' ', '|'])
            .strip_prefix("\"IOConsoleUsers\" = ")
    })?;
    let id = format!("\"kCGSSessionUserIDKey\"={uid}");
    let mine = users.split("},{").find(|u| {
        u.split_once(&id)
            .is_some_and(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit()))
    });
    Some(mine.is_none_or(|u| {
        u.contains("\"CGSSessionScreenIsLocked\"=Yes")
            || !u.contains("\"kCGSSessionOnConsoleKey\"=Yes")
    }))
}

/// Can an agent use the screen? None: not known, and never `true` in its place.
fn usable(cover: &Seen, locked: Option<bool>) -> Option<bool> {
    let by_cover = match cover {
        // With no Cover, macOS alone decides. A dry run locks nothing, and an agent works under its cover too.
        Seen::NotInstalled | Seen::NotRunning => Some(true),
        Seen::Runs(st) if st.dry => Some(true),
        Seen::Runs(st) => match st.state.as_str() {
            // `refused`: the screen was locked when a cover was asked for. The word can stay long after the unlock.
            "off" | "covered" | "refused" => Some(true),
            "starting" | "locking" | "locked" => Some(false),
            _ => None,
        },
        Seen::Unreadable => None,
    };
    match (by_cover, locked) {
        (Some(false), _) | (_, Some(true)) => Some(false),
        (Some(true), Some(false)) => Some(true),
        _ => None,
    }
}

fn data(cover: &Seen, locked: Option<bool>) -> Value {
    let tri = |x: Option<bool>| x.map_or(Value::Null, b);
    let word = match cover {
        Seen::NotInstalled => "not installed",
        Seen::NotRunning => "not running",
        Seen::Unreadable => "unknown",
        Seen::Runs(st) => &st.state,
    };
    let mut d = obj(vec![
        ("state", s(word)),
        ("screen_usable", tri(usable(cover, locked))),
        ("macos_locked", tri(locked)),
    ]);
    if let Seen::Runs(st) = cover {
        d.set("reason", s(&st.detail));
        d.set("since", s(&fmt_ts((st.changed * 1000.0) as i64)));
        d.set("dry_run", b(st.dry));
    }
    d
}

/// `boldos cover`, on the command line and as an MCP tool. Exit 0 also without the app: an agent asks this before screen work
/// on any Mac.
pub fn read() -> Response {
    if nix::unistd::getuid().is_root() {
        // Root is no login at the display, so the answer would be "locked" on an open Mac.
        let e = Envelope::fail("cover", NOT_ROOT, None);
        return answer(ExitCode::RefusedByPolicy, e);
    }
    let Some(p) = Places::real() else {
        return no_home("cover");
    };
    let mut e = Envelope::new("cover", true);
    e.data = Some(data(&p.cover(), p.locked()));
    answer(ExitCode::Ok, e)
}

fn answer(exit: ExitCode, envelope: Envelope) -> Response {
    Response {
        id: String::new(),
        exit,
        envelope,
    }
}

const NOT_ROOT: &str =
    "boldos cover runs as the owner, never root (Cover is an app of the owner's login)";

fn no_home(action: &str) -> Response {
    let e = Envelope::fail(action, "HOME is not set", None);
    answer(ExitCode::Internal, e)
}

pub fn view(d: &Value) -> String {
    let f = |k: &str| d.str_of(k).unwrap_or_default();
    let mut t = format!("Cover: {}", f("state"));
    if !f("reason").is_empty() {
        t.push_str(&format!(" ({})", f("reason")));
    }
    if !f("since").is_empty() {
        t.push_str(&format!(", since {}", f("since")));
    }
    if d.field("dry_run").and_then(Value::as_bool) == Some(true) {
        t.push_str(", a dry run: it never locks");
    }
    let word = match d.field("screen_usable").and_then(Value::as_bool) {
        Some(true) => "usable",
        Some(false) => "not usable: it is locked, or a lock or a cover is on its way",
        None => "not known",
    };
    format!("{t}\nscreen: {word}")
}

/// `up` or `lock`: the app's own command does it. Only the state that the app then reports is success, and only when macOS
/// does not say the opposite: an app that hangs leaves its last word in the file. For `lock`, macOS's word is enough: the
/// app says nothing new when the Mac is locked already, or when its last cover was a dry run.
fn order(p: &Places, word: &str) -> Response {
    let action = format!("cover.{word}");
    if !p.app.is_file() {
        let mut e = Envelope::fail(&action, "Cover is not installed", None);
        e.ask_user = Some(AskUser::new(
            "Cover is an app of the owner, and BoldOS does not ship it. It must be in /Applications.",
            "ls /Applications/Cover.app",
            AskWhere::OwnTerminal,
        ));
        return answer(ExitCode::NeedsHuman, e);
    }
    let mut cmd = Command::new(&p.app);
    cmd.arg(word);
    let o = exec::run(cmd, ORDER_LIMIT, exec::Opts::default());
    let end = Instant::now() + p.agree;
    let (seen, locked) = loop {
        let (seen, locked) = (p.cover(), p.locked());
        let done = matches!(&seen, Seen::Runs(st) if !st.dry && matches!((word, st.state.as_str()), ("up", "covered") | ("lock", "locked")));
        if !done || locked != Some(word == "up") || Instant::now() >= end {
            break (seen, locked);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let state = match &seen {
        Seen::Runs(st) if !st.dry => st.state.as_str(),
        _ => "",
    };
    let (exit, error) = match (word, state) {
        ("lock", _) if locked == Some(true) => (ExitCode::Ok, None),
        ("up", "covered") if locked != Some(true) => (ExitCode::Ok, None),
        ("lock", "locked") if locked.is_none() => (ExitCode::Ok, None),
        ("up", "covered") | ("lock", "locked") => {
            let not = if word == "up" { "" } else { "not " };
            let e = format!(
                "Cover says {state}, but macOS says that the screen is {not}locked: Cover may hang"
            );
            (ExitCode::VerifyFailed, Some(e))
        }
        ("up", "locking" | "locked" | "refused") => {
            let why = match &seen {
                Seen::Runs(st) => st.detail.as_str(),
                _ => "",
            };
            let e = format!("the screen is not covered: Cover says {state} ({why})");
            (ExitCode::StateConflict, Some(e))
        }
        _ => {
            let dry = matches!(&seen, Seen::Runs(st) if st.dry);
            let why = if dry { "it is in a dry run" } else { "" };
            let e = format!("Cover did not do it: {} {} {why}", o.why(), o.stderr_tail());
            (ExitCode::VerifyFailed, Some(e.trim_end().to_string()))
        }
    };
    let mut e = Envelope::new(&action, error.is_none());
    e.changed = error.is_none();
    e.error = error;
    e.data = Some(data(&seen, locked));
    answer(exit, e)
}

pub fn cmd(words: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if nix::unistd::getuid().is_root() {
        return fail(err, ExitCode::RefusedByPolicy, NOT_ROOT);
    }
    let usage = |err: &mut dyn Write| fail(err, ExitCode::Usage, USAGE);
    match words {
        [w, flag, notify @ ..] if w == "watch" && flag == "--notify" && !notify.is_empty() => {
            watch(notify, err)
        }
        [w, rest @ ..] if w != "watch" && rest.iter().all(|x| x == "--json") => {
            let r = Places::real().map_or_else(|| no_home("cover"), |p| order(&p, w));
            let v = verb::find("cover").expect("in the verb table");
            crate::finish_response(v, r, !rest.is_empty(), out)
        }
        _ => usage(err),
    }
}

// ── the watcher ───────────────────────────────────────────────────────────────────────────────────

/// Did somebody ask for this lock, or did Cover tell the owner itself (a theft sign)?
fn known(detail: &str) -> bool {
    matches!(detail, "asked" | "touch: Touch ID button") || detail.starts_with("theft sign")
}

/// The lock that the watcher looks at now.
#[derive(Clone, Debug, PartialEq)]
struct Case {
    /// `changed` when it was first seen. Cover can write its file again during one lock.
    since: f64,
    reason: String,
    tries: u32,
    next: f64,
    done: bool,
}

/// The reason of a lock that Cover's file does not have: its guard process locks when the app crashes or hangs.
const LOST: &str = "Cover stopped or does not answer";
/// Cover's word when macOS locked first. It can be the owner too: a press of the Touch ID button, for one.
const BY_MACOS: &str = "macOS locked by itself";

#[derive(Debug, Default)]
struct Watch {
    case: Option<Case>,
    /// `since` of the last lock that was told, also from before this program started.
    told: Option<f64>,
    /// The Mac is still in the lock that was told, as far as this program and the one before it know. The times are not
    /// enough: Cover can write its file again, and a lock with no word from Cover has none.
    told_open: bool,
    /// `told` and `told_open` as `watch.json` has them, and whether the last write failed.
    kept: (Option<f64>, bool),
    unsaved: bool,
    /// Cover covers the screen, or was about to: a lock is looked for until then (Unix seconds). No end while the cover
    /// stands. The app that is gone gets `GUARD_S`, because its guard process locks a moment after it.
    covering: Option<f64>,
}

impl Watch {
    /// One look at `now` (Unix seconds): the lock to tell a person about, or None. `locked` (macOS's own state) is asked only
    /// when Cover's file is not enough.
    fn look(
        &mut self,
        seen: &Seen,
        locked: impl FnOnce() -> Option<bool>,
        now: f64,
    ) -> Option<Case> {
        let (since, reason) = match seen {
            // Half a file says nothing about the lock: it goes on.
            Seen::Unreadable => return None,
            Seen::Runs(st) if st.dry => {
                (self.case, self.covering, self.told_open) = (None, None, false);
                return None;
            }
            Seen::Runs(st) if st.state == "locked" => {
                self.covering = None;
                (st.changed, st.detail.as_str())
            }
            // Not `locked`, and the Mac can be locked all the same: the app is gone, or it writes `refused` over `locked`
            // when somebody asks for a cover.
            _ => {
                let on = matches!(seen, Seen::Runs(st) if matches!(st.state.as_str(), "starting" | "covered" | "locking"));
                if on {
                    self.covering = Some(f64::INFINITY);
                }
                let looks = self.covering.is_some_and(|until| now <= until);
                if !looks && self.case.is_none() && !self.told_open {
                    self.covering = None;
                    return None;
                }
                if !locked()? {
                    if !on {
                        let waits = *seen == Seen::NotRunning && self.case.is_none();
                        self.covering = self
                            .covering
                            .filter(|_| waits)
                            .map(|t| t.min(now + GUARD_S));
                    }
                    (self.case, self.told_open) = (None, false);
                    return None;
                }
                (now, LOST)
            }
        };
        let by_file = reason != LOST;
        // The lock that was told before this program started? Cover's own time can come a little after macOS's lock. One that
        // is much later is another lock, which came while no watcher ran: rather a second message than none.
        let slack = if self.told_open { SETTLE_S } else { 0.001 };
        let same = self.told.is_some_and(|t| (t - since).abs() < slack);
        let done = same || (self.told_open && !by_file);
        if self.case.is_none() {
            self.told_open &= done;
        }
        let c = self.case.get_or_insert_with(|| Case {
            since,
            reason: reason.into(),
            tries: 0,
            next: since + SETTLE_S,
            done,
        });
        // Cover wrote its file again during the lock that was told: the next watcher compares with this time.
        if self.told_open && by_file {
            self.told = Some(since);
        }
        if c.reason == LOST {
            c.reason = reason.into();
        }
        c.done |= known(reason);
        // A clock that moved back must not hold the message for longer than the wait itself.
        c.next = c.next.min(now + SETTLE_S);
        if c.done || now < c.next {
            return None;
        }
        c.tries += 1;
        c.next = now + RETRY_S;
        Some(c.clone())
    }

    /// The message of the open case went out (`ok`), or not. The last try closes the case too.
    fn sent(&mut self, ok: bool) {
        if let Some(c) = self.case.as_mut().filter(|c| ok || c.tries >= TRIES) {
            c.done = true;
            (self.told, self.told_open) = (Some(c.since), true);
        }
    }
}

fn message(c: &Case) -> [String; 2] {
    let (title, why) = match c.reason.as_str() {
        BY_MACOS => ("This Mac is locked", "macOS locked it, or you did"),
        "" => ("This Mac is locked and nobody asked for it", "not given"),
        why => ("This Mac is locked and nobody asked for it", why),
    };
    let text = format!(
        "It was covered. It is locked since {}. The reason: {why}. Agents cannot use its screen until you unlock it.",
        fmt_ts((c.since * 1000.0) as i64),
    );
    [title.into(), text]
}

/// Run CMD with the title and the text as its last two arguments.
fn notify(cmd: &[String], case: &Case) -> Result<(), String> {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).args(message(case));
    let o = exec::run(c, NOTIFY_LIMIT, exec::Opts::default());
    match o.success() {
        true => Ok(()),
        false => Err(format!("{} {}", o.why(), o.stderr_tail())),
    }
}

/// What the watcher before this one told, from `watch.json`.
fn read_told(file: &Path) -> Watch {
    let v = std::fs::read_to_string(file)
        .ok()
        .and_then(|t| json::parse(&t).ok());
    let v = v.as_ref();
    let told = v.and_then(|v| v.num_of("told"));
    let told_open = v.and_then(|v| v.field("open")).and_then(Value::as_bool) == Some(true);
    Watch {
        told,
        told_open,
        kept: (told, told_open),
        ..Watch::default()
    }
}

/// Write `watch.json` when it does not have what `w` knows. A write that failed is tried again at each look; the line for the
/// log comes once.
fn save_told(file: &Path, w: &mut Watch) -> Option<String> {
    let now = (w.told, w.told_open);
    if now == w.kept {
        return None;
    }
    let v = obj(vec![
        ("v", n(1)),
        ("told", w.told.map_or(Value::Null, n)),
        ("open", b(w.told_open)),
    ]);
    match fsx::write_atomic(file, json::to_string(&v).as_bytes(), 0o600, true) {
        Ok(()) => {
            (w.kept, w.unsaved) = (now, false);
            None
        }
        Err(e) => (!std::mem::replace(&mut w.unsaved, true))
            .then(|| format!("{} not written: {e}", file.display())),
    }
}

/// `cover watch --notify CMD...`: for ever, in the foreground (`boldos keep` holds it up). A stop signal just ends it: it
/// keeps nothing that a stop could break.
fn watch(cmd: &[String], err: &mut dyn Write) -> i32 {
    let (Some(p), Some(dir)) = (
        Places::real(),
        dirs::module("BOLD_COVER_DIR", None, "cover"),
    ) else {
        return fail(err, ExitCode::Internal, "HOME is not set");
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let m = format!("cannot make {}: {e}", dir.display());
        return fail(err, ExitCode::Internal, &m);
    }
    let file = dir.join("watch.json");
    let mut w = read_told(&file);
    loop {
        if let Some(line) = pass(&mut w, &p, cmd, &file, now_ms() as f64 / 1000.0) {
            let _ = writeln!(err, "{} {line}", fmt_ts(now_ms()));
        }
        std::thread::sleep(TICK);
    }
}

/// One look, and the message when one is due. The line for the log says what was done.
fn pass(w: &mut Watch, p: &Places, cmd: &[String], file: &Path, now: f64) -> Option<String> {
    let Some(case) = w.look(&p.cover(), || p.locked(), now) else {
        // An unlock ends the lock that was told: the next watcher must know it too.
        return save_told(file, w);
    };
    let sent = notify(cmd, &case);
    let mut line = match &sent {
        Ok(()) => format!("told a person about the lock ({})", case.reason),
        Err(e) => format!("the message did not go out: {e}"),
    };
    w.sent(sent.is_ok());
    if let Some(e) = save_told(file, w) {
        line.push_str(&format!("; {e}"));
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// 2026-12-26 12:00 UTC.
    const T: f64 = 1_798_286_400.0;

    fn file(state: &str, detail: &str, pid: u32, dry: bool, changed: f64) -> String {
        let at = changed - SWIFT_EPOCH_S;
        format!(
            r#"{{"pid":{pid},"state":"{state}","detail":"{detail}","changed":{at},"dry":{dry}}}"#
        )
    }

    fn runs(state: &str, detail: &str, changed: f64) -> Seen {
        parse(&file(state, detail, 7, false, changed), |_| Some(T - 1e6))
    }

    #[test]
    fn the_status_file_counts_only_while_the_app_that_wrote_it_runs() {
        let text = file("locked", "touch: key", 7, false, T);
        let of = |started: Option<f64>| parse(&text, |pid| started.filter(|_| pid == 7));
        let Seen::Runs(st) = of(Some(T - 100.0)) else {
            panic!("it runs")
        };
        assert_eq!((st.state.as_str(), st.changed), ("locked", T));
        assert_eq!(of(None), Seen::NotRunning, "the pid is gone");
        assert_eq!(of(Some(T + 60.0)), Seen::NotRunning, "the pid is reused");
        // Half a file, junk, a field that is missing.
        for bad in [
            &text[..text.len() / 2],
            "",
            "[]",
            r#"{"pid":7,"state":"off"}"#,
        ] {
            assert_eq!(parse(bad, |_| Some(0.0)), Seen::Unreadable, "{bad}");
        }
    }

    #[test]
    fn the_screen_is_usable_only_when_cover_and_macos_both_say_so() {
        let c = |state: &str| runs(state, "", T);
        for open in [
            c("off"),
            c("covered"),
            c("refused"),
            Seen::NotRunning,
            Seen::NotInstalled,
        ] {
            assert_eq!(usable(&open, Some(false)), Some(true), "{open:?}");
            assert_eq!(usable(&open, Some(true)), Some(false), "the owner locked");
            assert_eq!(usable(&open, None), None, "macOS did not say");
        }
        for shut in ["starting", "locking", "locked"] {
            assert_eq!(usable(&c(shut), Some(false)), Some(false), "{shut}");
            assert_eq!(usable(&c(shut), None), Some(false), "{shut}");
        }
        for odd in [c("a new state"), Seen::Unreadable] {
            assert_eq!(usable(&odd, Some(false)), None, "never true: {odd:?}");
            assert_eq!(usable(&odd, Some(true)), Some(false));
        }
        let dry = parse(&file("locked", "asked", 7, true, T), |_| Some(0.0));
        assert_eq!(
            usable(&dry, Some(false)),
            Some(true),
            "a dry run locks nothing"
        );
        let d = data(&Seen::Unreadable, Some(false));
        assert!(json::to_string(&d).contains(r#""screen_usable":null"#));
    }

    #[test]
    fn macos_says_whose_screen_is_locked() {
        let user = |uid: u32, more: &str| {
            format!(r#"{{"kCGSSessionOnConsoleKey"=Yes,"kCGSSessionUserIDKey"={uid}{more}}}"#)
        };
        let reg = |users: &str| {
            format!("+-o Root  <class IORegistryEntry>\n    {{\n      \"IOConsoleLocked\" = No\n      \"IOConsoleUsers\" = ({users})\n    }}\n")
        };
        let of = |users: &str| console_locked(&reg(users), 501);
        let locked = r#","CGSSessionScreenIsLocked"=Yes"#;
        assert_eq!(of(&user(501, "")), Some(false));
        assert_eq!(of(&user(501, locked)), Some(true));
        // Two logins: each one's own state. 5010 is not 501.
        let two = format!("{},{}", user(5010, locked), user(501, ""));
        assert_eq!(of(&two), Some(false));
        let away = user(501, "").replace("ConsoleKey\"=Yes", "ConsoleKey\"=No");
        assert_eq!(of(&away), Some(true), "another login is at the display");
        assert_eq!(of(&user(502, "")), Some(true), "this login is not there");
        assert_eq!(of(""), Some(true), "nobody is logged in");
        assert_eq!(console_locked("no such line", 501), None);
    }

    /// `play_as` on a Mac whose lock agrees with Cover's file.
    fn play(w: &mut Watch, seen: &Seen, from: i32, to: i32, ok: bool) -> Vec<i32> {
        let locked = matches!(seen, Seen::Runs(st) if st.state == "locked");
        play_as(w, seen, Some(locked), from, to, ok)
    }

    /// Looks every 5 s from `from` to `to` (seconds after T): when a message was due. `ok`: it goes out.
    fn play_as(
        w: &mut Watch,
        seen: &Seen,
        locked: Option<bool>,
        from: i32,
        to: i32,
        ok: bool,
    ) -> Vec<i32> {
        (from..=to)
            .step_by(5)
            .filter(|at| {
                let due = w.look(seen, || locked, T + f64::from(*at)).is_some();
                if due {
                    w.sent(ok);
                }
                due
            })
            .collect()
    }

    #[test]
    fn a_lock_that_nobody_asked_for_is_told_once_after_a_minute() {
        let lock = |why: &str, at: f64| runs("locked", why, T + at);
        let key = lock("touch: key", 0.0);
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &key, 0, 600, true), [60]);
        // Cover writes its file again during the same lock, and one read finds half a file: no second message.
        assert_eq!(play(&mut w, &lock("touch: key", 300.0), 605, 900, true), []);
        assert_eq!(play(&mut w, &Seen::Unreadable, 905, 910, true), []);
        assert_eq!(
            play(&mut w, &lock("touch: key", 300.0), 915, 1200, true),
            []
        );
        // An unlock ends the case, and the next lock is a new one.
        assert_eq!(
            play(&mut w, &runs("off", "", T + 1200.0), 1205, 1205, true),
            []
        );
        let next = lock("fault: the guard is gone", 1300.0);
        assert_eq!(play(&mut w, &next, 1300, 2000, true), [1360]);
        // Unlocked within the minute: no message.
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &key, 0, 55, true), []);
        assert_eq!(play(&mut w, &runs("off", "", T + 56.0), 60, 200, true), []);

        // A watcher that starts on an old lock: silent when it was told, one message at once when it was not.
        let started = |told| Watch {
            told,
            ..Watch::default()
        };
        assert_eq!(play(&mut started(Some(T)), &key, 5000, 9000, true), []);
        assert_eq!(
            play(&mut started(Some(T - 9.0)), &key, 5000, 9000, true),
            [5000]
        );
    }

    #[test]
    fn an_asked_lock_a_theft_sign_and_a_dry_run_are_not_told() {
        for why in [
            "asked",
            "touch: Touch ID button",
            "theft sign: the charger is out",
        ] {
            let mut w = Watch::default();
            assert_eq!(
                play(&mut w, &runs("locked", why, T), 0, 600, true),
                [],
                "{why}"
            );
        }
        for why in ["macOS locked by itself", "a display is not covered", ""] {
            let mut w = Watch::default();
            assert_eq!(
                play(&mut w, &runs("locked", why, T), 0, 600, true),
                [60],
                "{why}"
            );
        }
        let dry = parse(&file("locked", "touch: key", 7, true, T), |_| Some(0.0));
        for quiet in [dry, runs("locking", "touch: key", T), Seen::NotRunning] {
            assert_eq!(play(&mut Watch::default(), &quiet, 0, 600, true), []);
        }
    }

    /// What the real app does to its file during a lock (`mac-cover/Sources/Cover/App.swift`).
    #[test]
    fn a_lock_is_told_once_whatever_the_app_writes_over_it() {
        let yes = Some(true);
        let key = runs("locked", "touch: key", T);
        let refused = runs("refused", "the screen is locked already", T + 30.0);
        // An agent asks for a cover on the locked Mac: `refused` stands over `locked` until the unlock.
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &key, 0, 25, true), []);
        assert_eq!(play_as(&mut w, &refused, yes, 30, 900, true), [60]);
        assert_eq!(w.case.as_ref().unwrap().reason, "touch: key");
        // `asked`, written over with another reason during the same lock.
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &runs("locked", "asked", T), 0, 5, true), []);
        assert_eq!(
            play(&mut w, &runs("locked", BY_MACOS, T + 9.0), 10, 900, true),
            []
        );
        // A late correction of the reason counts too.
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &runs("locked", BY_MACOS, T), 0, 5, true), []);
        let button = runs("locked", "touch: Touch ID button", T + 9.0);
        assert_eq!(play(&mut w, &button, 10, 900, true), []);
    }

    #[test]
    fn a_lock_by_the_guard_of_a_cover_that_stopped_is_told() {
        let (yes, no) = (Some(true), Some(false));
        let (covered, off) = (runs("covered", "", T), runs("off", "", T + 100.0));
        for after in [&covered, &off, &Seen::NotRunning] {
            let mut w = Watch::default();
            assert_eq!(play_as(&mut w, &covered, no, 0, 95, true), []);
            assert_eq!(
                play_as(&mut w, after, yes, 100, 900, true),
                [160],
                "{after:?}"
            );
            assert_eq!(w.case.as_ref().unwrap().reason, LOST);
            // macOS does not say for a while: the case stays, and the unlock ends it.
            assert_eq!(play_as(&mut w, after, None, 905, 910, true), []);
            assert_eq!(play_as(&mut w, after, yes, 915, 990, true), []);
            play_as(&mut w, &off, no, 995, 995, true);
            assert_eq!(w.case, None);
        }
        // The app's own word comes one look later: its reason counts.
        let mut w = Watch::default();
        play_as(&mut w, &covered, no, 0, 95, true);
        assert_eq!(play_as(&mut w, &covered, yes, 100, 100, true), []);
        assert_eq!(
            play(&mut w, &runs("locked", "asked", T + 101.0), 105, 900, true),
            []
        );
        // One look lands between the end of the app and the lock.
        let gone = Seen::NotRunning;
        let mut w = Watch::default();
        play_as(&mut w, &covered, no, 0, 95, true);
        assert_eq!(play_as(&mut w, &gone, no, 100, 105, true), []);
        assert_eq!(play_as(&mut w, &gone, yes, 110, 900, true), [170]);
        // A lock long after the app ended is the owner's. So is one after Cover itself said `off`.
        for (idle, from) in [(&gone, 140), (&off, 110)] {
            let mut w = Watch::default();
            play_as(&mut w, &covered, no, 0, 95, true);
            assert_eq!(play_as(&mut w, idle, no, 100, from - 5, true), []);
            assert_eq!(play_as(&mut w, idle, yes, from, 900, true), [], "{idle:?}");
        }
        // Cover had no part in it: the owner locked a Mac that was not covered.
        for idle in [&off, &Seen::NotRunning, &Seen::NotInstalled] {
            let mut w = Watch::default();
            assert_eq!(play_as(&mut w, idle, yes, 0, 900, true), []);
        }
    }

    #[test]
    fn a_watcher_that_starts_again_during_a_told_lock_is_silent_until_the_unlock() {
        let (yes, no) = (Some(true), Some(false));
        let (covered, off) = (runs("covered", "", T), runs("off", "", T));
        let locked = runs("locked", "touch: key", T + 101.0);
        // Cover hangs and its file still says `covered`; or it is gone; or its own word came later, with another time.
        for during in [&covered, &Seen::NotRunning, &locked] {
            let mut w = Watch::default();
            play_as(&mut w, &covered, no, 0, 95, true);
            assert_eq!(play_as(&mut w, &covered, yes, 100, 200, true), [160]);
            let again = || Watch {
                told: w.told,
                told_open: w.told_open,
                ..Watch::default()
            };
            let mut next = again();
            assert_eq!(
                play_as(&mut next, during, yes, 205, 900, true),
                [],
                "{during:?}"
            );
            // The unlock ends it, and the next lock under a cover is told.
            play_as(&mut next, &off, no, 905, 905, true);
            assert!(!next.told_open);
            play_as(&mut next, &covered, no, 910, 910, true);
            assert_eq!(play_as(&mut next, &covered, yes, 915, 1200, true), [975]);
            // Unlocked while no watcher ran: the first look says so.
            let mut next = again();
            play_as(&mut next, &covered, no, 205, 205, true);
            assert_eq!(play_as(&mut next, &covered, yes, 210, 400, true), [270]);
            // Unlocked, covered and locked again while no watcher ran: Cover's time says that it is another lock.
            let later = runs("locked", "touch: key", T + 3600.0);
            assert_eq!(play(&mut again(), &later, 3610, 4000, true), [3660]);
        }
        // Cover wrote a later time during the lock that was told, and a watcher saw it: the next one is silent.
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &locked, 101, 200, true).len(), 1);
        let again = runs("locked", BY_MACOS, T + 900.0);
        assert_eq!(play(&mut w, &again, 900, 905, true), []);
        let mut next = Watch {
            told: w.told,
            told_open: w.told_open,
            ..Watch::default()
        };
        assert_eq!(play(&mut next, &again, 910, 2000, true), []);
    }

    #[test]
    fn a_message_that_does_not_go_out_is_tried_again_and_not_for_ever() {
        let key = runs("locked", "touch: key", T);
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &key, 0, 3600, false), [60, 120, 180, 240, 300]);
        assert_eq!(w.told, Some(T));
        let mut w = Watch::default();
        assert_eq!(play(&mut w, &key, 0, 100, false), [60]);
        assert_eq!(play(&mut w, &key, 105, 3600, true), [120]);
    }

    /// A fake app: `up` and `lock` write the state that the file `next` names, for the pid of this test.
    fn rig(tag: &str) -> (Places, PathBuf) {
        let d = std::env::temp_dir().join(format!("bold-cover-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let program = |name: &str, body: &str| {
            let p = d.join(name);
            std::fs::write(&p, format!("#!/bin/sh\nd=$(dirname \"$0\")\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let uid = nix::unistd::getuid();
        let p = Places {
            app: program(
                "Cover",
                "echo \"$*\" >> \"$d/argv\"\n[ -f \"$d/next\" ] || { echo 'no answer' >&2; exit 1; }\ncp \"$d/next\" \"$d/status.json\"",
            ),
            status: d.join("status.json"),
            agree: Duration::from_millis(300),
            ioreg: program(
                "ioreg",
                &format!("echo '  \"IOConsoleUsers\" = ({{\"kCGSSessionOnConsoleKey\"=Yes,\"kCGSSessionUserIDKey\"={uid}}})'"),
            ),
        };
        (p, d)
    }

    #[test]
    fn up_and_lock_succeed_only_when_the_app_says_so() {
        let (p, d) = rig("order");
        let next = |state: &str, dry: bool| {
            let now = now_ms() as f64 / 1000.0;
            let text = file(state, "why", std::process::id(), dry, now);
            std::fs::write(d.join("next"), text).unwrap();
        };
        let run = |word: &str| {
            let r = order(&p, word);
            assert_eq!(r.envelope.ok, r.exit == ExitCode::Ok);
            r.exit
        };
        assert_eq!(run("up"), ExitCode::VerifyFailed, "the app does not answer");
        next("covered", false);
        assert_eq!(run("up"), ExitCode::Ok);
        assert_eq!(run("lock"), ExitCode::VerifyFailed, "still covered");
        for state in ["locking", "locked", "refused"] {
            next(state, false);
            assert_eq!(run("up"), ExitCode::StateConflict, "{state}");
        }
        next("locked", false);
        assert_eq!(
            run("lock"),
            ExitCode::VerifyFailed,
            "macOS is open: the file is old"
        );
        next("covered", true);
        assert_eq!(
            run("up"),
            ExitCode::VerifyFailed,
            "a dry run covers nothing"
        );
        next("locked", true);
        assert_eq!(run("lock"), ExitCode::VerifyFailed, "macOS is not locked");
        let reg = std::fs::read_to_string(&p.ioreg).unwrap();
        let on = reg.replace("({", "({\\\"CGSSessionScreenIsLocked\\\"=Yes,");
        std::fs::write(&p.ioreg, on.replace("\\\"", "\"")).unwrap();
        assert_eq!(p.locked(), Some(true));
        assert_eq!(run("lock"), ExitCode::Ok, "macOS says that it is locked");
        next("locked", false);
        assert_eq!(run("lock"), ExitCode::Ok, "both say so");
        next("covered", false);
        assert_eq!(run("up"), ExitCode::VerifyFailed, "the guard locked it");
        std::fs::write(&p.ioreg, reg).unwrap();
        let argv = std::fs::read_to_string(d.join("argv")).unwrap();
        assert!(argv.lines().all(|l| l == "up" || l == "lock"), "{argv}");
        // No app: a person must act, and `boldos cover` still says whether the screen can be used.
        std::fs::remove_file(&p.app).unwrap();
        let r = order(&p, "up");
        assert_eq!(r.exit, ExitCode::NeedsHuman);
        assert!(r.envelope.ask_user.is_some());
        assert_eq!(p.cover(), Seen::NotInstalled);
        assert_eq!(usable(&p.cover(), p.locked()), Some(true));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_notify_command_gets_a_title_and_a_text_and_the_told_lock_is_kept() {
        let (p, d) = rig("notify");
        let now = now_ms() as f64 / 1000.0;
        let text = file("locked", "touch: key", std::process::id(), false, now);
        std::fs::write(&p.status, text).unwrap();
        let say = d.join("say");
        std::fs::write(
            &say,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$(dirname \"$0\")/said\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&say, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = [
            say.to_string_lossy().into_owned(),
            "--to".into(),
            "me".into(),
        ];
        let kept = d.join("watch.json");
        let mut w = Watch::default();
        assert_eq!(pass(&mut w, &p, &cmd, &kept, now), None);
        assert!(pass(&mut w, &p, &cmd, &kept, now + 61.0)
            .unwrap()
            .contains("told"));
        let said = std::fs::read_to_string(d.join("said")).unwrap();
        let said: Vec<&str> = said.lines().collect();
        assert_eq!(
            (said.len(), &said[..2]),
            (4, &["--to", "me"][..]),
            "{said:?}"
        );
        assert!(said[3].contains("touch: key"), "{said:?}");
        // The next watcher reads what this one kept.
        let mut again = read_told(&kept);
        assert!(again.told.is_some() && again.told_open);
        assert_eq!(pass(&mut again, &p, &cmd, &kept, now + 500.0), None);
        // Unlocked: the file says that the lock is over.
        std::fs::write(&p.status, file("off", "", std::process::id(), false, now)).unwrap();
        // The file cannot be written: one line, and it is tried again until it is.
        std::fs::remove_file(&kept).unwrap();
        std::fs::create_dir(&kept).unwrap();
        let line = pass(&mut again, &p, &cmd, &kept, now + 505.0).unwrap();
        assert!(line.contains("not written"), "{line}");
        assert_eq!(pass(&mut again, &p, &cmd, &kept, now + 510.0), None);
        std::fs::remove_dir(&kept).unwrap();
        assert_eq!(pass(&mut again, &p, &cmd, &kept, now + 515.0), None);
        assert!(kept.is_file() && !read_told(&kept).told_open);
        let _ = std::fs::remove_dir_all(&d);
    }
}
