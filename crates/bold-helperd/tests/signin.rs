//! Apple's sign-in pop-up through a real helperd on a real socket (`docs/parts/signin.md`). This test process plays
//! bold-prompt: `prompt_bin` is this very program, so helperd's check of the peer's program is the real one. The place
//! and the codes are invented.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::{Caller, ExitCode, Request, Response, Secret};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

static N: AtomicU32 = AtomicU32::new(0);
const PASS: &str = "correct horse battery staple";
const PLACE: &str = "Exampleville";
const DIGITS: &str = "012345";
const ONE: &str = r#"{"v":1,"state":"one","bind":"b1","title":"","texts":["Your Apple Account is being used to sign in on the web near Exampleville, ZZ."]}"#;

struct Rig {
    root: PathBuf,
    server: Option<Server>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.take().unwrap().stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn start(change: impl Fn(&mut Config)) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bs{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::under(
            &root,
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules"),
        );
        cfg.test_mode = true;
        cfg.owner_uid = Some(std::fs::metadata(&root).unwrap().uid());
        cfg.prompt_bin = std::env::current_exe().unwrap().canonicalize().unwrap();
        change(&mut cfg);
        let rig = Rig {
            server: Some(Server::start(cfg).unwrap().reconciled()),
            root,
        };
        let set = rig.call(
            Class::Root,
            "approval.passphrase.set",
            None,
            true,
            Some(PASS),
        );
        assert_eq!(set.exit, ExitCode::Ok);
        rig
    }

    fn call(
        &self,
        class: Class,
        verb: &str,
        popup: Option<&str>,
        tty: bool,
        pass: Option<&str>,
    ) -> Response {
        let state = self.root.join("state");
        let uid = std::fs::metadata(&state).unwrap().uid();
        std::fs::write(
            state.join("test-uid-map"),
            format!("{uid} {}\n", class.name()),
        )
        .unwrap();
        let args = obj(popup.map(|p| ("popup", s(p))).into_iter().collect());
        let req = Request {
            tty,
            passphrase: pass.map(|p| Secret::new(p.to_string())),
            delegate: Some(Secret::new("bdt_not-for-this-verb".to_string())),
            ..Request::new("t".into(), verb, args, Caller::Cli)
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req).unwrap()
    }

    /// bold-prompt for one order: it waits for the socket, reads the order and answers `lines`.
    fn prompt(&self, lines: &[&str]) -> JoinHandle<Value> {
        let sock = self.root.join("run/apple-signin.sock");
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::thread::spawn(move || {
            let mut c = (0..500)
                .find_map(|_| {
                    std::thread::sleep(Duration::from_millis(10));
                    UnixStream::connect(&sock).ok()
                })
                .expect("helperd opened no socket");
            let mut order = String::new();
            c.read_to_string(&mut order).unwrap();
            c.write_all(text.as_bytes()).unwrap();
            json::parse(&order).unwrap()
        })
    }

    fn seen(&self) -> String {
        let p = self.prompt(&[ONE]);
        let r = self.call(Class::Owner, "apple.signin", None, false, None);
        assert_eq!(p.join().unwrap().str_of("op").as_deref(), Some("look"));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        let d = r.envelope.data.unwrap();
        assert!(
            json::to_string(&d).contains(PLACE),
            "the owner sees the real text"
        );
        d.str_of("popup").unwrap()
    }

    /// Every file under the root (state, run, logs), as text.
    fn files(&self) -> String {
        fn walk(d: &Path, out: &mut String) {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.is_file() {
                    out.push_str(&String::from_utf8_lossy(
                        &std::fs::read(&p).unwrap_or_default(),
                    ));
                }
            }
        }
        let mut out = String::new();
        walk(&self.root, &mut out);
        out
    }
}

fn state(r: &Response) -> String {
    r.envelope
        .data
        .as_ref()
        .and_then(|d| d.str_of("state"))
        .unwrap_or_default()
}

#[test]
fn allow_gives_the_owner_the_code_and_no_file_holds_it_or_the_place() {
    let rig = Rig::start(|_| {});
    let shown = format!(r#"{{"v":1,"result":"allowed","code":"shown","digits":"{DIGITS}"}}"#);
    for (class, tty, pass) in [(Class::Root, true, None), (Class::Web, false, Some(PASS))] {
        let id = rig.seen();
        assert_eq!(rig.seen(), id, "a second look keeps the id");
        let p = rig.prompt(&[&shown, r#"{"v":1,"closed":true}"#]);
        let r = rig.call(class, "apple.signin.allow", Some(&id), tty, pass);
        let order = p.join().unwrap();
        assert_eq!(
            (
                order.str_of("op").as_deref(),
                order.str_of("bind").as_deref()
            ),
            (Some("allow"), Some("b1"))
        );
        assert_eq!(r.exit, ExitCode::Ok);
        let d = r.envelope.data.unwrap();
        assert_eq!(d.str_of("digits").as_deref(), Some(DIGITS));
        assert!(d.is("window_closed"));
        // One id, one answer: no prompt runs now, and the answer is a refusal at once.
        let again = rig.call(class, "apple.signin.allow", Some(&id), tty, pass);
        assert_eq!(
            (again.exit, state(&again).as_str()),
            (ExitCode::StateConflict, "changed")
        );
    }
    let all = rig.files();
    assert!(
        all.contains("apple.signin: allowed, code shown"),
        "the audit says what was answered"
    );
    for secret in [DIGITS, "012 345", PLACE, "\"b1\"", PASS] {
        assert!(!all.contains(secret), "{secret} is in a file");
    }
}

#[test]
fn an_agent_and_another_admin_are_refused_and_no_approval_is_made() {
    let rig = Rig::start(|_| {});
    let id = rig.seen();
    for verb in ["apple.signin.allow", "apple.signin.deny"] {
        for (class, tty, pass) in [
            (Class::Owner, false, None),
            (Class::Owner, true, None),
            (Class::Owner, true, Some(PASS)),
            (Class::Root, false, None),
            (Class::Root, false, Some(PASS)),
            (Class::Web, true, None),
            (Class::Web, false, Some("wrong passphrase")),
        ] {
            let r = rig.call(class, verb, Some(&id), tty, pass);
            assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{verb} {class:?} {tty}");
        }
    }
    let approvals = std::fs::read_dir(rig.root.join("state/approvals")).map_or(0, |d| d.count());
    assert_eq!(approvals, 0, "nothing a delegate could approve");

    // sudo on a terminal by someone who is not the install owner.
    let other = Rig::start(|c| c.owner_uid = Some(c.owner_uid.unwrap() + 1));
    let r = other.call(
        Class::Root,
        "apple.signin.allow",
        Some("p_00000000"),
        true,
        None,
    );
    assert_eq!(r.exit, ExitCode::RefusedByPolicy);
}

#[test]
fn allowed_with_no_code_is_said_and_is_not_ok() {
    let rig = Rig::start(|_| {});
    let id = rig.seen();
    let p = rig.prompt(&[r#"{"v":1,"result":"allowed","code":"none"}"#]);
    let r = rig.call(Class::Root, "apple.signin.allow", Some(&id), true, None);
    p.join().unwrap();
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert!(r.envelope.changed);
    let e = r.envelope.error.unwrap();
    assert!(
        e.contains("no code was shown") && e.contains("ask for a new code"),
        "{e}"
    );
    assert!(rig.files().contains("apple.signin: allowed, no code"));
}

#[test]
fn deny_and_every_state_with_nothing_to_press() {
    let rig = Rig::start(|_| {});
    let id = rig.seen();
    let p = rig.prompt(&[r#"{"v":1,"result":"denied"}"#]);
    let r = rig.call(Class::Root, "apple.signin.deny", Some(&id), true, None);
    p.join().unwrap();
    assert_eq!((r.exit, r.envelope.changed), (ExitCode::Ok, true));

    for (word, exit) in [
        ("none", ExitCode::Ok),
        ("many", ExitCode::StateConflict),
        ("unknown", ExitCode::StateConflict),
        ("code_open", ExitCode::StateConflict),
        ("no_grant", ExitCode::NeedsHuman),
    ] {
        let p = rig.prompt(&[&format!(r#"{{"v":1,"state":"{word}"}}"#)]);
        let r = rig.call(Class::Owner, "apple.signin", None, false, None);
        p.join().unwrap();
        assert_eq!((r.exit, state(&r).as_str()), (exit, word));
    }
    let id = rig.seen();
    let p = rig.prompt(&[r#"{"v":1,"result":"refused","state":"changed"}"#]);
    let r = rig.call(Class::Root, "apple.signin.allow", Some(&id), true, None);
    p.join().unwrap();
    assert_eq!(
        (r.exit, r.envelope.changed),
        (ExitCode::StateConflict, false)
    );
}

#[test]
fn a_silent_or_strange_bold_prompt_is_never_a_success() {
    let rig = Rig::start(|_| {});
    for lines in [
        vec![],
        vec!["not json"],
        vec![r#"{"result":"denied"}"#],
        vec![r#"{"result":"allowed","code":"shown","digits":"12"}"#],
    ] {
        let id = rig.seen();
        let p = rig.prompt(&lines);
        let r = rig.call(Class::Root, "apple.signin.allow", Some(&id), true, None);
        p.join().unwrap();
        assert_ne!(r.exit, ExitCode::Ok, "{lines:?}");
    }
}

/// A process of the owner that is not bold-prompt reaches the socket: it gets no order and shows nothing.
#[test]
fn another_program_at_the_socket_is_dropped() {
    let rig = Rig::start(|c| c.prompt_bin = PathBuf::from("/bin/ls"));
    let p = rig.prompt(&[ONE]);
    let r = rig.call(Class::Owner, "apple.signin", None, false, None);
    assert!(p.join().is_err(), "it read no order");
    assert_eq!(r.exit, ExitCode::Internal);
    assert!(r.envelope.data.is_none());
}
