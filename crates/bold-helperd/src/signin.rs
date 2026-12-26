//! Apple's pop-up "Your Apple Account is being used to sign in to a new device" on this Mac's screen
//! (`docs/parts/signin.md`): `apple.signin` shows it, `apple.signin.allow` and `apple.signin.deny` press its button.
//!
//! The screen work is `bold-prompt signin` (`tools/bold-prompt`), which has the Accessibility grant and runs as a launchd
//! job of its own in the owner's session. Any process of the owner can start that program, so it takes its order only
//! from a root listener on one fixed socket: this module. The order and the answer cross that socket only.
//!
//! **The code and the pop-up's text go into the answer of the call and nowhere else**: no job record, event, audit line,
//! log line, argument or file. The audit names a random pop-up id and what was answered. Never add either one to an
//! error text: error texts reach logs.

use crate::answer::{done, refuse};
use crate::store::new_id;
use crate::{Ctx, ShownPopup};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::launchagent::{no_session, xml};
use bold_proto::paths::{SIGNIN_LABEL, SIGNIN_SOCKET_NAME};
use bold_proto::{Envelope, ExitCode};
use nix::sys::socket::{getsockopt, sockopt::LocalPeerPid};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{chown, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a shown pop-up may be answered by its id. Apple's own pop-up does not live longer than that either.
const SHOWN_FOR: Duration = Duration::from_secs(600);
/// bold-prompt has to connect within this, and to answer a look, and an Allow (it waits up to 25 s for the code).
const START: Duration = Duration::from_secs(10);
const LOOK: Duration = Duration::from_secs(15);
const ANSWER: Duration = Duration::from_secs(45);
const LINE_MAX: u64 = 64 * 1024;

const AGAIN: Option<&str> = Some("boldos apple signin");

type Answer = (ExitCode, Envelope);

/// The uid of the login a root peer came from: the first process that is not root, from the peer up. `sudo` keeps the
/// person's shell above it. None for a root with no login of a person above it (a daemon, root over ssh).
pub fn login_uid(pid: i32, look: &dyn Fn(i32) -> Option<(i32, u32)>) -> Option<u32> {
    let mut at = pid;
    for _ in 0..64 {
        let (parent, uid) = look(at)?;
        if uid != 0 {
            return Some(uid);
        }
        if parent <= 1 {
            return None;
        }
        at = parent;
    }
    None
}

/// Is the person at this connection the install owner? Another admin of the Mac can also use sudo; the Apple Account is
/// the owner's, so that person is refused. The dashboard's proof is the owner's passphrase, not this.
pub fn from_the_owner(ctx: &Ctx, conn: &UnixStream) -> bool {
    let look = |p: i32| Some((bold_sys::ppid_of(p)?, bold_sys::identity(p)?.1));
    let who = getsockopt(conn, LocalPeerPid)
        .ok()
        .and_then(|p| login_uid(p, &look));
    who.is_some() && who == ctx.cfg.owner_uid
}

/// What a run of bold-prompt gives: its answer lines, in order.
enum Ran {
    Lines(Vec<Value>),
    /// The owner is not logged in at the screen.
    NoSession,
    /// The order was given and no answer came: a button may have been pressed.
    Silent,
    /// bold-prompt never took the order: nothing was pressed.
    NotRun(String),
}

fn plist(bin: &Path) -> String {
    // No KeepAlive: one run for one order.
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{SIGNIN_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>signin</string></array>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ProcessType</key><string>Interactive</string>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#,
        xml(&bin.to_string_lossy())
    )
}

/// The socket, and the job in the owner's session. Both go when this is dropped.
struct Run<'a> {
    ctx: &'a Ctx,
    sock: PathBuf,
    target: Option<String>,
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
        if let Some(t) = &self.target {
            let _ = crate::deadman::launchctl(&self.ctx.cfg, &["bootout", t]);
        }
    }
}

/// Start bold-prompt in the owner's session, give it `order`, and read its answer lines.
fn run(ctx: &Ctx, order: &Value, wait: Duration) -> Ran {
    let cfg = &ctx.cfg;
    let not = |m: &str| Ran::NotRun(m.to_string());
    let Some(uid) = cfg.owner_uid else {
        return not("no owner is known");
    };
    // The real file: TCC and the check of the peer below both name it, not the `current` link.
    let Ok(bin) = cfg.prompt_bin.canonicalize() else {
        return not("bold-prompt is not in this release");
    };
    let sock = cfg.run.join(SIGNIN_SOCKET_NAME);
    let _ = std::fs::remove_file(&sock);
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => return Ran::NotRun(format!("cannot open the socket for bold-prompt: {e}")),
    };
    let mut held = Run {
        ctx,
        sock,
        target: None,
    };
    let mine = std::fs::set_permissions(&held.sock, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| chown(&held.sock, Some(uid), None))
        .and_then(|()| listener.set_nonblocking(true));
    if let Err(e) = mine {
        return Ran::NotRun(format!("cannot set up the socket for bold-prompt: {e}"));
    }
    // Empty in tests: there the test itself is bold-prompt.
    if !cfg.launchctl.as_os_str().is_empty() {
        let domain = format!("gui/{uid}");
        let target = format!("{domain}/{SIGNIN_LABEL}");
        let file = cfg.state.join("apple-signin.plist");
        if let Err(e) = crate::store::write_text(&file, &plist(&bin), 0o644) {
            return Ran::NotRun(format!("cannot write the job of bold-prompt: {e}"));
        }
        let print = crate::deadman::launchctl(cfg, &["print", &target]);
        if print.code.is_some_and(no_session) {
            return Ran::NoSession;
        }
        if print.success() {
            // Left by a helperd that died in a run.
            let _ = crate::deadman::launchctl(cfg, &["bootout", &target]);
        }
        let o = crate::deadman::launchctl(cfg, &["bootstrap", &domain, &file.to_string_lossy()]);
        if !o.success() {
            return Ran::NotRun(format!("launchctl did not start bold-prompt: {}", o.why()));
        }
        held.target = Some(target);
    }
    let Some(conn) = accept(&listener, &bin) else {
        return not("bold-prompt did not connect");
    };
    exchange(conn, order, wait)
}

/// The connection of bold-prompt itself. Another process of the owner can reach the socket: it is dropped, so it can
/// neither show the owner a made-up pop-up nor take the order.
fn accept(l: &UnixListener, bin: &Path) -> Option<UnixStream> {
    let until = Instant::now() + START;
    while Instant::now() < until {
        match l.accept() {
            Ok((c, _)) => {
                let exe = getsockopt(&c, LocalPeerPid)
                    .ok()
                    .and_then(bold_sys::exe_path);
                if exe.is_some_and(|e| Path::new(&e) == bin) {
                    return Some(c);
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    None
}

fn exchange(mut conn: UnixStream, order: &Value, wait: Duration) -> Ran {
    let sent = conn
        .set_nonblocking(false)
        .and_then(|()| conn.set_write_timeout(Some(START)))
        .and_then(|()| conn.write_all(json::to_string(order).as_bytes()))
        .and_then(|()| conn.shutdown(std::net::Shutdown::Write));
    if sent.is_err() {
        // It reads to the end of the order before it acts, but a full order may have arrived.
        return Ran::Silent;
    }
    let until = Instant::now() + wait;
    let mut lines = Vec::new();
    let mut r = BufReader::new((&conn).take(LINE_MAX));
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // It fails (EINVAL) once bold-prompt has closed its end: then a read never waits, and what it sent is still there.
        let _ = conn.set_read_timeout(Some(left));
        let mut line = String::new();
        match r.read_line(&mut line) {
            Ok(n) if n > 0 && line.ends_with('\n') => match json::parse(line.trim()) {
                Ok(v) => lines.push(v),
                Err(_) => break,
            },
            _ => break,
        }
    }
    if lines.is_empty() {
        Ran::Silent
    } else {
        Ran::Lines(lines)
    }
}

/// Why there is no one pop-up to answer: the exit, the words, the next step.
fn state_words(ctx: &Ctx, state: &str) -> (ExitCode, String, Option<&'static str>) {
    let c = ExitCode::StateConflict;
    match state {
        "none" => (c, "no Apple sign-in pop-up is on this Mac's screen now".into(), AGAIN),
        "many" => (c, "more than one Apple sign-in window is up, so nothing was pressed: answer them on the screen".into(), None),
        "changed" => (c, "the pop-up is not the one you saw, so nothing was pressed: look at it again".into(), AGAIN),
        "code_open" => (c, "a window with a verification code is open: read it on the screen and press Done there first".into(), None),
        "no_grant" => (
            ExitCode::NeedsHuman,
            format!(
                "bold-prompt has no Accessibility grant: add {} in System Settings > Privacy & Security > Accessibility",
                ctx.cfg.prompt_bin.canonicalize().unwrap_or_default().display()
            ),
            None,
        ),
        _ => (c, "Apple's window has a layout that BoldOS does not know, so nothing was pressed: answer it on the screen".into(), None),
    }
}

fn no_answer(verb: &str, ctx: &Ctx, state: &str) -> Answer {
    let (exit, msg, hint) = state_words(ctx, state);
    let (exit, mut e) = refuse(verb, exit, &msg, hint);
    if exit == ExitCode::NeedsHuman {
        e.ask_user = Some(bold_proto::envelope::AskUser::new(
            &msg,
            "open 'x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility'",
            bold_proto::envelope::AskWhere::OwnTerminal,
        ));
    }
    e.data = Some(obj(vec![("state", s(state))]));
    (exit, e)
}

fn not_run(verb: &str, r: &Ran) -> Answer {
    match r {
        Ran::NoSession => refuse(
            verb,
            ExitCode::StateConflict,
            "the owner is not logged in at this Mac's screen, so Apple shows no pop-up there",
            None,
        ),
        Ran::NotRun(why) => refuse(verb, ExitCode::Internal, why, None),
        _ => refuse(verb, ExitCode::Internal, "bold-prompt gave no answer", None),
    }
}

fn busy(verb: &str) -> Answer {
    refuse(
        verb,
        ExitCode::StateConflict,
        "another look or answer runs now",
        AGAIN,
    )
}

/// `apple.signin`: the pop-up on the screen, its text and the id an answer names. No pop-up is an ok answer too.
pub fn look(ctx: &Ctx) -> Answer {
    let verb = "apple.signin";
    let Ok(mut shown) = ctx.signin.try_lock() else {
        return busy(verb);
    };
    let ran = run(ctx, &obj(vec![("op", s("look"))]), LOOK);
    let Ran::Lines(lines) = ran else {
        return not_run(verb, &ran);
    };
    let l = &lines[0];
    let state = l.str_of("state").unwrap_or_default();
    let bind = l.str_of("bind").filter(|_| state == "one");
    let Some(bind) = bind else {
        *shown = None;
        if state == "none" {
            return done(
                verb,
                false,
                obj(vec![("state", s("none")), ("where", s("this Mac"))]),
            );
        }
        return no_answer(verb, ctx, if state == "one" { "unknown" } else { &state });
    };
    // The same pop-up keeps its id, so a second look (the dashboard's) does not void the first.
    let id = match shown.as_ref().filter(|p| p.bind == bind) {
        Some(p) => p.id.clone(),
        None => match new_id("p") {
            Ok(i) => i,
            Err(e) => {
                return refuse(
                    verb,
                    ExitCode::Internal,
                    &format!("no random id: {e}"),
                    None,
                )
            }
        },
    };
    *shown = Some(ShownPopup {
        id: id.clone(),
        bind,
        at: Instant::now(),
    });
    let mut texts: Vec<Value> = l
        .str_of("title")
        .filter(|t| !t.is_empty())
        .map(|t| s(&t))
        .into_iter()
        .collect();
    texts.extend(l.items("texts").cloned());
    done(
        verb,
        false,
        obj(vec![
            ("state", s("one")),
            ("where", s("this Mac")),
            ("popup", s(&id)),
            ("texts", arr(texts)),
        ]),
    )
}

/// `apple.signin.allow` and `apple.signin.deny`. Policy has already asked for the owner. An answer that pressed, or may
/// have, is one audit line of its own: what was answered and where, never what the pop-up or the code said.
pub fn answer(ctx: &Ctx, verb: &str, popup: &str) -> Answer {
    let allow = verb == "apple.signin.allow";
    let Ok(mut shown) = ctx.signin.try_lock() else {
        return busy(verb);
    };
    let known = shown
        .as_ref()
        .filter(|p| p.id == popup && p.at.elapsed() < SHOWN_FOR)
        .map(|p| p.bind.clone());
    let Some(bind) = known else {
        return no_answer(verb, ctx, "changed");
    };
    // One id, one answer.
    *shown = None;
    let audit = |answer: &str| {
        let data = obj(vec![
            ("popup", s(popup)),
            ("where", s("this Mac")),
            ("answer", s(answer)),
        ]);
        ctx.audit(&format!("apple.signin: {answer}"), None, data)
    };
    // No line, no press: every answer to an Apple Account sign-in is on record.
    if let Err(e) = audit(if allow { "allow asked" } else { "deny asked" }) {
        let m = format!("audit write failed, nothing was pressed: {e}");
        return refuse(verb, ExitCode::Internal, &m, None);
    }
    let op = if allow { "allow" } else { "deny" };
    let ran = run(ctx, &obj(vec![("op", s(op)), ("bind", s(&bind))]), ANSWER);
    let (word, out) = match &ran {
        Ran::Lines(lines) => judge(ctx, verb, allow, lines),
        Ran::Silent => (
            "unknown",
            refuse(
                verb,
                ExitCode::Internal,
                "bold-prompt gave no answer, and the button may have been pressed: look at the screen",
                None,
            ),
        ),
        _ => ("nothing pressed", not_run(verb, &ran)),
    };
    if let Err(e) = audit(word) {
        // The owner still gets the answer: a code that was made cannot be made again.
        bold_proto::logeln!("bold-helperd: apple.signin: audit write failed: {e}");
    }
    out
}

/// bold-prompt's answer lines as the owner's answer, and the word for the audit.
fn judge(ctx: &Ctx, verb: &str, allow: bool, lines: &[Value]) -> (&'static str, Answer) {
    let l = &lines[0];
    let f = |k: &str| l.str_of(k).unwrap_or_default();
    let look = |word, msg: &str| (word, refuse(verb, ExitCode::VerifyFailed, msg, None));
    match (f("result").as_str(), allow) {
        ("denied", false) => (
            "denied",
            done(verb, true, obj(vec![("answer", s("denied"))])),
        ),
        ("allowed", true) => {
            let data = |code: &str| obj(vec![("answer", s("allowed")), ("code", s(code))]);
            let digits = f("digits");
            let (word, msg) = match f("code").as_str() {
                "shown" if digits.len() == 6 && digits.bytes().all(|c| c.is_ascii_digit()) => {
                    let closed = lines.get(1).is_some_and(|x| x.is("closed"));
                    let mut d = data("shown");
                    d.set("digits", s(&digits));
                    d.set("window_closed", b(closed));
                    return ("allowed, code shown", done(verb, true, d));
                }
                "none" => (
                    "allowed, no code",
                    "allowed, but no code was shown. The other device cannot go on without one: ask for a new code there, and answer the new pop-up",
                ),
                _ => (
                    "allowed, code not read",
                    "allowed, but BoldOS could not read the code: read it in Apple's window on this Mac's screen",
                ),
            };
            let (exit, mut e) = refuse(verb, ExitCode::VerifyFailed, msg, None);
            e.changed = true;
            e.data = Some(data(if word == "allowed, no code" {
                "none"
            } else {
                "unreadable"
            }));
            (word, (exit, e))
        }
        ("refused", _) => ("nothing pressed", no_answer(verb, ctx, &f("state"))),
        _ => look(
            "unknown",
            "the button was pressed or tried, but the pop-up did not close: look at the screen",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_behind_a_root_peer() {
        // boldos <- sudo <- the person's shell <- launchd
        let sudo = |uid| {
            move |p| match p {
                40 => Some((30, 0)),
                30 => Some((20, 0)),
                20 => Some((1, uid)),
                _ => None,
            }
        };
        assert_eq!(login_uid(40, &sudo(501)), Some(501));
        assert_eq!(login_uid(40, &sudo(502)), Some(502), "another admin's sudo");
        assert_eq!(login_uid(40, &|_| Some((1, 0))), None, "a root daemon");
        assert_eq!(login_uid(40, &|_| None), None);
        assert_eq!(login_uid(40, &|_| Some((40, 0))), None, "a loop ends");
    }

    #[test]
    fn the_job_holds_no_order() {
        let p = plist(Path::new("/Library/BoldOS/releases/1/bin/bold-prompt"));
        assert!(p.contains(
            "<string>/Library/BoldOS/releases/1/bin/bold-prompt</string><string>signin</string>"
        ));
        assert!(!p.contains("KeepAlive") && !p.contains("StandardOut"));
    }
}
