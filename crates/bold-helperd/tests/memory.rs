//! The resident size of helperd (own-Mac step B4c, `docs/parts/profiles.md`, "Memory on the owner's Mac"). The real
//! binary runs in test mode under a temp root, answers verify, prefs and 200 status calls over its socket, and its
//! resident set must stay under `BUDGET_MB`. A debug build is measured here (a release build is smaller); a failure
//! names the figure.

use bold_proto::{Caller, Request};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The most a test-mode debug helperd may hold resident after the calls. Measured 2026-12-21: about 9 MB.
const BUDGET_MB: u64 = 40;

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rss_kb(pid: u32) -> u64 {
    let o = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
}

fn req(verb: &str) -> Request {
    Request {
        id: "m".into(),
        verb: verb.into(),
        args: bold_proto::json::obj(vec![]),
        plan: None,
        caller: Caller::Cli,
        tty: false,
        passphrase: None,
        delegate: None,
    }
}

#[test]
fn helperd_stays_small_while_it_answers() {
    let root: PathBuf = std::env::temp_dir().join(format!("bhmem{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let modules = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules");
    let d = Daemon(
        Command::new(env!("CARGO_BIN_EXE_bold-helperd"))
            .arg("--test-mode")
            .arg("--root")
            .arg(&root)
            .arg("--modules")
            .arg(&modules)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let sock = root.join("run/helper.sock");
    let t0 = Instant::now();
    while !sock.exists() {
        assert!(t0.elapsed() < Duration::from_secs(30), "no socket");
        std::thread::sleep(Duration::from_millis(50));
    }
    let call = |verb: &str| {
        let r = bold_proto::client::call(&sock, &req(verb)).unwrap();
        assert!(
            r.envelope.error.is_none() || verb == "verify",
            "{verb}: {:?}",
            r.envelope.error
        );
    };
    call("verify");
    call("prefs");
    for _ in 0..200 {
        call("status");
    }
    let mb = rss_kb(d.0.id()) / 1024;
    assert!(
        mb < BUDGET_MB,
        "helperd resident after verify, prefs and 200 status calls: {mb} MB (debug build)"
    );
    drop(d);
    let _ = std::fs::remove_dir_all(&root);
}
