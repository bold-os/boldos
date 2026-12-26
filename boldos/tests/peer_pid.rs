//! Privilege finding P5 (2026-12-14): a `_boldsvc` row shares the supervisor's uid, so it can unlink the control
//! socket and bind its own listener. Root's client (`bold-sup <verb>`, run by helperd) then took the forged reply.
//! With `BOLD_SUP_PEER_PID` (the pid launchd reports for `system/co.boldos.supd`), the client checks the listener's
//! pid on the same connection and refuses a stranger with exit 77, before it writes the request.
//!
//! The fake listener here is this test process; the client is the real `bold-sup` binary, so the listener is another
//! process, as a forging row would be.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const FORGED: &str = r#"{"ok":true,"daemon":{"pid":4242,"tree":"bold"},"children":[{"id":"forged-row","state":"up","pid":4242,"exe":"/forged/exe"}]}"#;

fn scratch(name: &str) -> PathBuf {
    // Short: a unix socket path must stay under 104 bytes on macOS.
    let d = std::env::temp_dir().join(format!("bp5-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("sup")).unwrap();
    std::fs::write(d.join("boldos.toml"), "").unwrap();
    d
}

/// A forging listener at `<dir>/sup/sock`: it answers every request line with `FORGED` and counts the requests.
fn forge(dir: &Path) -> Arc<AtomicUsize> {
    let l = UnixListener::bind(dir.join("sup/sock")).unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for st in l.incoming().flatten() {
            let mut line = String::new();
            let mut r = BufReader::new(st.try_clone().unwrap());
            if r.read_line(&mut line).unwrap_or(0) > 0 {
                s2.fetch_add(1, Ordering::SeqCst);
                let mut w = st;
                let _ = w.write_all(format!("{FORGED}\n").as_bytes());
            }
        }
    });
    seen
}

fn bold(dir: &Path, peer: Option<&str>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_bold-sup"));
    c.args(["status", "--json", "--state"]).arg(dir).arg("--root").arg(dir);
    c.env_remove("BOLD_SUP_PEER_PID");
    if let Some(p) = peer {
        c.env("BOLD_SUP_PEER_PID", p);
    }
    c.output().unwrap()
}

fn text(o: &Output) -> (String, String) {
    (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

#[test]
fn a_listener_that_is_not_launchds_supervisor_is_refused_before_the_request() {
    let dir = scratch("wrong");
    let seen = forge(&dir);
    // launchd's supervisor is some other process: here, cargo (our parent), which does not listen on the socket.
    let other = std::os::unix::process::parent_id().to_string();
    let o = bold(&dir, Some(&other));
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(77), "stdout {out} stderr {err}");
    assert!(!out.contains("forged-row"), "the forged reply must not be printed: {out}");
    assert!(err.contains("REFUSED") && err.contains(&format!("launchd's supervisor is pid {other}")), "{err}");
    assert_eq!(seen.load(Ordering::SeqCst), 0, "the request must not reach the forger");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_matching_pid_and_an_absent_variable_are_answered_as_before() {
    let dir = scratch("match");
    let seen = forge(&dir);
    // Negative control: the same listener, named by its own pid, is the supervisor, and its reply is taken.
    let me = std::process::id().to_string();
    let o = bold(&dir, Some(&me));
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "stdout {out} stderr {err}");
    assert!(out.contains("forged-row"), "{out}");
    // No variable (a person, a test, the owner profile): no check, the old behaviour.
    let o = bold(&dir, None);
    assert_eq!(o.status.code(), Some(0));
    assert!(text(&o).0.contains("forged-row"));
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_checked_caller_gets_no_file_view_and_a_bad_value_is_refused() {
    let dir = scratch("none");
    // Nothing listens: a checked caller gets NO_ANSWER, not the view built from `_boldsvc`'s own files.
    let o = bold(&dir, Some(&std::process::id().to_string()));
    assert_eq!(o.status.code(), Some(70), "{:?}", text(&o));
    assert!(text(&o).0.is_empty());
    // Unchecked, the file view stays (exit 0, ok:false).
    let o = bold(&dir, None);
    assert_eq!(o.status.code(), Some(0));
    assert!(text(&o).0.contains("\"ok\": false"), "{:?}", text(&o));
    // A value that is not a pid refuses (fail closed), even before a connect.
    let o = bold(&dir, Some("supd"));
    assert_eq!(o.status.code(), Some(77), "{:?}", text(&o));
    let _ = std::fs::remove_dir_all(&dir);
}
