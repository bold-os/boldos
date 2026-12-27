//! The supervisor watchdog and the `sup` verify line (`supwatch.rs`, decisions D7 and D8). A real helperd in
//! test mode; the "supervisor" is a real `sleep` process that the test stops with SIGSTOP; launchctl is a fake
//! that prints `pid = N` for `print` and records every other call. Nothing here touches a real service.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{obj, s};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Option<Server>,
    sup: Child,
}

fn state_of(pid: u32) -> String {
    let o = Command::new("/bin/ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn signal(pid: u32, sig: &str) {
    let st = Command::new("/bin/kill")
        .args([sig, &pid.to_string()])
        .status()
        .unwrap();
    assert!(st.success());
}

fn wait_for(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while t.elapsed() < limit {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

impl Rig {
    /// `launchctl_on`: configure the fake launchctl (the watchdog and the process-based verify line need it).
    fn new(launchctl_on: bool) -> Rig {
        Rig::with(launchctl_on, false, "")
    }

    /// The fake launchctl holds the watchdog's look (`print` of `supd`; the probe thread asks for other jobs): it writes
    /// `<root>/looking` and waits for `<root>/go`, at most 10 s.
    fn held() -> Rig {
        let hold = "case \"$2\" in *.supd) : > looking; n=0; while [ ! -e go ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done;; esac; ";
        Rig::with(true, false, hold)
    }

    /// `fresh`: `status.json` is there before helperd starts. A file written after the start can come after the first look
    /// has ended: that look then rightly sees no file and a stopped process (a full gate failed here on 2026-12-22).
    /// `hold`: shell text at the start of the fake launchctl's `print`.
    fn with(launchctl_on: bool, fresh: bool, hold: &str) -> Rig {
        Rig::sampled(launchctl_on, fresh, hold, Duration::from_millis(100))
    }

    /// `sample`: the time between two looks of the watchdog.
    fn sampled(launchctl_on: bool, fresh: bool, hold: &str, sample: Duration) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bhw{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state/registry", "var/boldos/sup/sup"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        if fresh {
            std::fs::write(root.join("var/boldos/sup/sup/status.json"), "{}").unwrap();
        }
        let sup = Command::new("/bin/sleep").arg("600").spawn().unwrap();
        std::fs::write(root.join("supd.pid"), sup.id().to_string()).unwrap();
        let fake = root.join("fake-launchctl");
        let r = root.display();
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = print ]; then cd '{r}'; {hold}printf 'system/x = {{\\n\\tstate = running\\n\\tpid = %s\\n}}\\n' \"$(cat '{r}/supd.pid')\"; exit 0; fi\necho \"$*\" >> '{r}/launchctl.log'\nexit 0\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let modules = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules");
        let mut cfg = Config::under(&root, &modules);
        cfg.test_mode = true;
        if launchctl_on {
            cfg.launchctl = fake;
            cfg.sup_judge = true;
        }
        cfg.guard_tick = Duration::from_millis(100);
        cfg.sup_sample = sample;
        cfg.sup_wedge = Duration::from_secs(3600);
        cfg.sup_cont_wait = Duration::from_millis(500);
        cfg.sup_cooldown = Duration::from_secs(3600);
        let server = Server::start(cfg).unwrap().reconciled();
        Rig {
            root,
            server: Some(server),
            sup,
        }
    }

    fn call(&self, verb: &str, args: bold_proto::json::Value) -> Response {
        let state = self.root.join("state");
        let uid = std::fs::metadata(&state).unwrap().uid();
        std::fs::write(
            state.join("test-uid-map"),
            format!("{uid} {}\n", Class::Owner.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("w{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req).unwrap()
    }

    fn sup_line(&self) -> bold_proto::VerifyLine {
        let v = self.call("verify", obj(vec![("module", s("guard"))]));
        v.envelope
            .checks
            .iter()
            .find(|l| l.check == "sup")
            .cloned()
            .unwrap_or_else(|| panic!("no sup line in {:?}", v.envelope.checks))
    }

    fn launchctl_log(&self) -> String {
        std::fs::read_to_string(self.root.join("launchctl.log")).unwrap_or_default()
    }

    fn events(&self) -> String {
        std::fs::read_dir(self.root.join("state/events/helperd"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .collect()
    }

    fn touch_status(&self) {
        std::fs::write(self.root.join("var/boldos/sup/sup/status.json"), "{}").unwrap();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        let _ = Command::new("/bin/kill")
            .args(["-CONT", &self.sup.id().to_string()])
            .status();
        let _ = self.sup.kill();
        let _ = self.sup.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_fresh_status_file_does_not_keep_verify_green_for_a_stopped_supervisor() {
    let rig = Rig::new(true);
    rig.touch_status();
    let pid = rig.sup.id();
    wait_for("sleep to be visible", Duration::from_secs(5), || {
        !state_of(pid).is_empty()
    });
    // Running, status fresh: ok. (The control for the red below: the file is the same in both.) verify reads the
    // watchdog's last launchd answer, so until its first look the line is "unknown" (red), never ok.
    wait_for("the watchdog's first look", Duration::from_secs(5), || {
        rig.sup_line().ok
    });
    // Stop it, and touch the file again, as a row could: red, the cause named.
    signal(pid, "-STOP");
    wait_for("state T", Duration::from_secs(5), || {
        state_of(pid).starts_with('T')
    });
    rig.touch_status();
    let v = rig.call("verify", obj(vec![("module", s("guard"))]));
    assert_eq!(v.exit, ExitCode::VerifyFailed);
    let l = v.envelope.checks.iter().find(|l| l.check == "sup").unwrap();
    assert!(!l.ok && l.got.contains("stopped"), "{l:?}");
}

#[test]
fn a_stopped_supervisor_with_a_stale_status_gets_sigcont_then_one_kickstart_per_cooldown() {
    let rig = Rig::new(true);
    let pid = rig.sup.id();
    // No status.json at all: stale. Stop the process.
    signal(pid, "-STOP");
    // SIGCONT arrives: the state leaves T (the stopped process would stay T without the watchdog). No wait for T first: on
    // a loaded Mac the watchdog was faster than the first look. The events below prove the SIGCONT.
    wait_for("SIGCONT", Duration::from_secs(10), || {
        !state_of(pid).starts_with('T')
    });
    // `sleep` writes no status and spends no CPU: still stuck after the wait, so launchd is asked to restart.
    wait_for("kickstart", Duration::from_secs(10), || {
        rig.launchctl_log()
            .contains("kickstart -k system/co.boldos.supd")
    });
    wait_for("kickstart event", Duration::from_secs(5), || {
        rig.events().contains("guard.sup.kickstart")
    });
    let ev = rig.events();
    assert!(
        ev.contains("guard.sup.wedged") && ev.contains("SIGCONT sent"),
        "{ev}"
    );
    assert!(ev.contains("guard.sup.kickstart"), "{ev}");
    // Rate limit: stop it again. No second SIGCONT or kickstart inside the cooldown, only a report.
    signal(pid, "-STOP");
    wait_for("report", Duration::from_secs(10), || {
        rig.events().contains("only reporting")
    });
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        state_of(pid).starts_with('T'),
        "no second SIGCONT inside the cooldown"
    );
    assert_eq!(rig.launchctl_log().matches("kickstart").count(), 1);
}

#[test]
fn a_stopped_supervisor_with_a_fresh_status_is_left_alone_by_the_watchdog() {
    // The watchdog acts only when the file is stale too. A fresh file does not make verify green (test above),
    // but it does mean the watchdog does not act on its own: the two judgements are separate.
    let rig = Rig::with(true, true, "");
    let pid = rig.sup.id();
    rig.touch_status();
    signal(pid, "-STOP");
    wait_for("state T", Duration::from_secs(5), || {
        state_of(pid).starts_with('T')
    });
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1200) {
        rig.touch_status();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        state_of(pid).starts_with('T'),
        "no SIGCONT while the file is fresh"
    );
    assert!(rig.launchctl_log().is_empty());
}

#[test]
fn without_launchctl_the_watchdog_does_nothing() {
    let rig = Rig::new(false);
    let pid = rig.sup.id();
    signal(pid, "-STOP");
    wait_for("state T", Duration::from_secs(5), || {
        state_of(pid).starts_with('T')
    });
    std::thread::sleep(Duration::from_millis(800));
    assert!(state_of(pid).starts_with('T'));
}

/// The watchdog's look takes two child processes. A status file that is written during the look counts: the age is read
/// after the look. Before 2026-12-22 it was read first, so the watchdog joined an old age with a new process state and
/// sent SIGCONT (found by work4). The fake launchctl holds the first look open until the test has done both.
#[test]
fn a_status_written_during_the_look_keeps_the_watchdog_off() {
    let rig = Rig::held();
    let pid = rig.sup.id();
    wait_for("the first look", Duration::from_secs(10), || {
        rig.root.join("looking").exists()
    });
    rig.touch_status();
    signal(pid, "-STOP");
    wait_for("state T", Duration::from_secs(5), || {
        state_of(pid).starts_with('T')
    });
    std::fs::write(rig.root.join("go"), "").unwrap();
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1200) {
        rig.touch_status();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        state_of(pid).starts_with('T'),
        "SIGCONT, though the file was fresh when the look ended"
    );
    assert!(!rig.events().contains("guard.sup.wedged"));
}

/// After SIGCONT the watchdog looks again. While launchctl gives no answer, nothing is known: no restart, and the watchdog
/// looks once more. The fake gives no answer from the `wedged` event on, which the watchdog writes before its next look,
/// until `<root>/speak` is there. `status.json` stays stale meanwhile, so a watchdog that takes no answer for a dead
/// supervisor restarts it here. Before 2026-12-25 the fake looked for a stopped process: a SIGSTOP between its look and
/// the watchdog's own never made it mute.
#[test]
fn no_answer_from_launchctl_after_sigcont_restarts_nothing() {
    let rig = Rig::with(
        true,
        false,
        "[ \"$2\" = system/co.boldos.supd ] && [ ! -e speak ] && grep -qs guard.sup.wedged state/events/helperd/* && { echo >> muted; exit 5; }; ",
    );
    let limit = Duration::from_secs(60);
    let muted = || std::fs::read(rig.root.join("muted")).map_or(0, |b| b.len());
    signal(rig.sup.id(), "-STOP");
    wait_for("SIGCONT", limit, || {
        rig.events().contains("guard.sup.wedged")
    });
    // The wait after SIGCONT (`sup_cont_wait`, 500 ms) is over. The look after the next one began later than that, and
    // the third shows that it ended.
    std::thread::sleep(Duration::from_millis(600));
    let n = muted();
    wait_for("three looks with no answer", limit, || muted() >= n + 3);
    assert!(!rig.launchctl_log().contains("kickstart"));
    assert!(!rig.events().contains("guard.sup.recovered"));
    // The supervisor writes its status again, and launchctl answers.
    rig.touch_status();
    std::fs::write(rig.root.join("speak"), "").unwrap();
    wait_for("recovered", limit, || {
        rig.touch_status();
        rig.events().contains("guard.sup.recovered")
    });
    assert!(!rig.launchctl_log().contains("kickstart"));
}

#[test]
fn a_verify_asked_all_the_time_does_not_keep_the_watchdog_from_looking() {
    // Longer than one `verify`, so that the calls below come well inside it.
    let sample = Duration::from_secs(1);
    let rig = Rig::sampled(true, true, "echo look >> looks; ", sample);
    let looks = || {
        std::fs::read_to_string(rig.root.join("looks"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    wait_for("the watchdog's first look", Duration::from_secs(5), || {
        rig.sup_line().ok
    });
    let before = looks();
    wait_for("two more looks", Duration::from_secs(8), || {
        rig.sup_line();
        looks() >= before + 2
    });
}
