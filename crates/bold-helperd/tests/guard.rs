//! The resource guard in helperd (`docs/parts/guard.md`): Tier 0 keeps answering when the disk is full
//! (only the reserve left), when 200 idle connections are open, and while a Tier 1 change holds the lock; and
//! `svc.stop` of an offender still works in each case. A real helperd in test mode, a fake supervisor client,
//! a fake free-space number (`Config::disk_fake`). No real disk is filled.
//!
//! One test function: the disk guard's state is process-wide (`room.rs`), so the scenarios run in order.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Option<Server>,
}

/// A short directory name: a Unix socket path holds at most 104 bytes.
fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bhg{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

impl Rig {
    fn new(edit: &dyn Fn(&mut Config, &Path)) -> Rig {
        let root = temp_root();
        for d in ["state/registry", "state/fake", "var/boldos/sup/logs/demo"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("state/registry/registry.json"),
            r#"{"format":1,"rows":[{"id":"demo"}]}"#,
        )
        .unwrap();
        let r = root.display();
        let fake = root.join("fake-sup");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$1 $2\" >> '{r}/sup.log'\ncase \"$1\" in\n  status) printf '{{\"ok\":true,\"children\":[{{\"id\":\"demo\",\"state\":\"%s\"}}]}}\\n' \"$(cat '{r}/rowstate')\";;\n  start|restart) echo running > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  stop) echo stopped > '{r}/rowstate'; echo '{{\"ok\":true}}';;\nesac\nexit 0\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.join("rowstate"), "running").unwrap();
        let modules = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules");
        let mut cfg = Config::under(&root, &modules);
        cfg.test_mode = true;
        cfg.sup_exe = fake;
        cfg.svc_settle = Duration::from_millis(600);
        cfg.script_timeout = Duration::from_secs(20);
        edit(&mut cfg, &root);
        let server = Server::start(cfg).unwrap().reconciled();
        Rig {
            root,
            server: Some(server),
        }
    }

    fn sock(&self) -> PathBuf {
        self.server.as_ref().unwrap().socket()
    }

    fn call(&self, verb: &str, args: Value) -> Response {
        let state = self.root.join("state");
        let uid = std::fs::metadata(&state).unwrap().uid();
        std::fs::write(
            state.join("test-uid-map"),
            format!("{uid} {}\n", Class::Owner.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("g{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.sock(), &req).unwrap()
    }

    /// A call that must answer within `limit`.
    fn timed(&self, verb: &str, args: Value, limit: Duration) -> Response {
        let t = Instant::now();
        let r = self.call(verb, args);
        assert!(t.elapsed() < limit, "{verb} took {:?}", t.elapsed());
        r
    }

    fn guard(&self) -> Value {
        let r = self.call("status", obj(vec![]));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        r.envelope.data.unwrap().get("guard").cloned().unwrap()
    }

    fn num(v: &Value, path: &[&str]) -> f64 {
        let mut x = v.clone();
        for k in path {
            x = x.get(k).cloned().unwrap_or(Value::Null);
        }
        x.as_f64().unwrap_or(-1.0)
    }

    fn events(&self) -> String {
        std::fs::read_dir(self.root.join("state/events/helperd"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn row(r: &str) -> Value {
    obj(vec![("row", s(r))])
}

fn until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

const RESERVE: u64 = 2 << 20;

/// (a) The disk is full: every write fails with ENOSPC except what the reserve gives back.
fn full_disk() {
    let rig = Rig::new(&|c, root| {
        std::fs::write(root.join("free"), "100000000000").unwrap();
        c.disk_fake = Some(root.join("free"));
        c.reserve_bytes = RESERVE;
    });
    let reserve = rig.root.join("state/reserve/helperd.reserve");
    assert_eq!(
        std::fs::metadata(&reserve).unwrap().len(),
        RESERVE,
        "the reserve is written at start"
    );
    // Enough space: the green line does not say that downloads stop.
    let v = rig.call("verify", obj(vec![("module", s("guard"))]));
    let disk = v.envelope.checks.iter().find(|l| l.check == "disk.free");
    let disk = disk.expect("a disk.free line");
    assert!(disk.ok && disk.detail.is_empty(), "{disk:?}");
    std::fs::write(rig.root.join("free"), "0").unwrap();
    assert!(
        until(Duration::from_secs(10), || rig
            .guard()
            .get("disk")
            .and_then(|d| d.str_of("band"))
            .as_deref()
            == Some("critical")),
        "the guard thread sees the full disk"
    );
    for _ in 0..3 {
        let st = rig.timed("status", obj(vec![]), Duration::from_secs(3));
        assert_eq!(st.exit, ExitCode::Ok, "Tier 0 answers on a full disk");
    }
    let v = rig.timed(
        "verify",
        obj(vec![("module", s("guard"))]),
        Duration::from_secs(10),
    );
    assert_eq!(
        v.exit,
        ExitCode::VerifyFailed,
        "verify answers, red for the disk"
    );
    assert!(v
        .envelope
        .checks
        .iter()
        .any(|l| l.check == "disk.free" && !l.ok && l.detail.starts_with("below the floor")));
    // A download is refused at once with exit 4 and no approval.
    let p = rig.timed(
        "model.pull",
        obj(vec![("model", s("llama3"))]),
        Duration::from_secs(3),
    );
    assert_eq!(p.exit, ExitCode::RefusedByPolicy, "{:?}", p.envelope.error);
    assert!(p.envelope.ask_user.is_none());
    assert!(p.envelope.error.unwrap().contains("floor"));
    // A Tier 1 stop writes its job record and its synced audit line from the reserve.
    let stop = rig.timed("svc.stop", row("demo"), Duration::from_secs(10));
    assert_eq!(stop.exit, ExitCode::Ok, "{:?}", stop.envelope.error);
    assert!(
        std::fs::metadata(&reserve).unwrap().len() < RESERVE,
        "the reserve gave a chunk back"
    );
    let audit = std::fs::read_to_string(rig.root.join("state/audit.jsonl")).unwrap();
    assert!(audit.contains("svc.stop started"), "the audit line landed");
    // No temp files left behind by the failed tries.
    let tmp = std::fs::read_dir(rig.root.join("state/jobs"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
        .count();
    assert_eq!(tmp, 0);
    // Room again: the events that were counted are reported in a log.dropped line, and the reserve fills.
    std::fs::write(rig.root.join("free"), "100000000000").unwrap();
    assert!(
        until(Duration::from_secs(10), || rig
            .events()
            .contains("\"log.dropped\"")),
        "log.dropped after the disk recovers"
    );
    assert!(
        until(Duration::from_secs(10), || std::fs::metadata(&reserve)
            .map_or(0, |m| m.len())
            == RESERVE),
        "the reserve is whole again"
    );
    drop(rig);

    // No reserve left (2026-12-14 review): the stop still acts (docs/history/resource-guard-full.md, goal 4) though neither its
    // job record nor an audit line can be written; the answer stays fail-closed (exit 70, "the change ran").
    let rig = Rig::new(&|c, root| {
        std::fs::write(root.join("free"), "0").unwrap();
        c.disk_fake = Some(root.join("free"));
        c.reserve_bytes = 0;
        // An installed app whose one row is `demo`, for app.stop (round-2 #12).
        std::fs::create_dir_all(root.join("catalog")).unwrap();
        std::fs::write(
            root.join("catalog/catalog.json"),
            r#"{"format":1,"apps":[{"format":1,"id":"demo","name":"Demo","summary":"A test server","tier":"verified",
              "component":null,"bundled":null,"data":[],"ports":[11434],
              "rows":[{"id":"demo","kind":"server","managed":"sup","expect":"up","port":11434,"run":["${bin}/demo","serve"]}],
              "session_agent":null}]}"#,
        )
        .unwrap();
        c.catalog = root.join("catalog");
        std::fs::create_dir_all(root.join("state/receipts")).unwrap();
        std::fs::write(
            root.join("state/receipts/app-demo.json"),
            r#"{"kind":"app","id":"demo"}"#,
        )
        .unwrap();
    });
    let sup_log = || std::fs::read_to_string(rig.root.join("sup.log")).unwrap_or_default();
    let stop = rig.call("svc.stop", row("demo"));
    assert!(
        sup_log().contains("stop demo"),
        "the stop acted: {}",
        sup_log()
    );
    assert_eq!(
        std::fs::read_to_string(rig.root.join("rowstate"))
            .unwrap()
            .trim(),
        "stopped"
    );
    assert_eq!(stop.exit, ExitCode::Internal, "no audit line: fail closed");
    let err = stop.envelope.error.unwrap_or_default();
    assert!(err.contains("the change ran"), "{err}");
    // app.stop acts the same way (round-2 #12): the rows are stopped before desired.json is written, and the
    // failed write is reported, not a reason to leave the app running.
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    let app = rig.call("app.stop", obj(vec![("app", s("demo"))]));
    assert_eq!(
        sup_log().matches("stop demo").count(),
        2,
        "app.stop reached the supervisor: {} {:?}",
        sup_log(),
        app.envelope.error
    );
    assert_eq!(
        std::fs::read_to_string(rig.root.join("rowstate"))
            .unwrap()
            .trim(),
        "stopped"
    );
    assert_eq!(app.exit, ExitCode::Internal, "no audit line: fail closed");
    let unrecorded = app
        .envelope
        .data
        .as_ref()
        .and_then(|d| d.get("unrecorded"))
        .map(bold_proto::json::to_string)
        .unwrap_or_default();
    assert!(unrecorded.contains("desired.json"), "{unrecorded}");
    // Negative control: a start is not a stop, and stays fail-closed before it acts.
    let start = rig.call("svc.start", row("demo"));
    assert_eq!(start.exit, ExitCode::Internal);
    let start = rig.call("app.start", obj(vec![("app", s("demo"))]));
    assert_eq!(start.exit, ExitCode::Internal);
    assert!(
        !sup_log().contains("start demo"),
        "a start without its records never reaches the supervisor: {}",
        sup_log()
    );
    assert_eq!(
        rig.timed("status", obj(vec![]), Duration::from_secs(3))
            .exit,
        ExitCode::Ok
    );
}

/// (b) 200 idle connections: the oldest idle ones are closed to make room, and status still answers.
fn idle_connections() {
    let rig = Rig::new(&|_, _| {});
    // The listen backlog is finite: a refused connect waits for the accept loop to catch up.
    let connect = || {
        for _ in 0..500 {
            match UnixStream::connect(rig.sock()) {
                Ok(c) => return c,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("cannot connect");
    };
    let mut held: Vec<UnixStream> = (0..200).map(|_| connect()).collect();
    let st = rig.timed("status", obj(vec![]), Duration::from_secs(3));
    assert_eq!(st.exit, ExitCode::Ok);
    let g = rig.guard();
    assert!(Rig::num(&g, &["connections", "evicted"]) >= 72.0, "{g:?}");
    assert!(Rig::num(&g, &["connections", "open"]) <= 128.0, "{g:?}");
    // The first connections were the ones closed: a read sees the end.
    // (macOS answers EINVAL to setsockopt on a socket the peer has shut down; the read then sees the end.)
    let _ = held[0].set_read_timeout(Some(Duration::from_secs(2)));
    let mut b = [0u8; 1];
    assert!(matches!(held[0].read(&mut b), Ok(0) | Err(_)));
    held.clear();
    drop(rig);

    // A trickling client (one byte per 300 ms, never a newline) is closed at the 1 s deadline; a whole
    // request on another connection in the same window is answered (negative control).
    let rig = Rig::new(&|c, _| c.read_deadline = Duration::from_secs(1));
    let mut slow = UnixStream::connect(rig.sock()).unwrap();
    let t = Instant::now();
    let mut closed = false;
    while t.elapsed() < Duration::from_secs(4) {
        if slow.write_all(b" ").is_err() {
            closed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(rig.call("status", obj(vec![])).exit, ExitCode::Ok);
    assert!(
        closed || Rig::num(&rig.guard(), &["connections", "timed_out"]) >= 1.0,
        "the trickler was closed"
    );
}

/// (c) A Tier 1 change holds the single-flight lock: status answers, svc.stop works, svc.start waits (exit 5).
fn lock_held() {
    let rig = Rig::new(&|_, _| {});
    std::fs::write(rig.root.join("state/fake/delay"), "6").unwrap();
    let plan = rig.call("plan", obj(vec![])).envelope.plan.unwrap();
    let sock = rig.sock();
    let slow = std::thread::spawn(move || {
        let req = Request {
            id: "slow".into(),
            verb: "apply".into(),
            args: obj(vec![("plan", s(&plan))]),
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&sock, &req).unwrap()
    });
    assert!(
        until(Duration::from_secs(5), || rig
            .call("status", obj(vec![]))
            .envelope
            .data
            .unwrap()
            .get("lock")
            != Some(&Value::Null)),
        "the lock never showed"
    );
    let st = rig.timed("status", obj(vec![]), Duration::from_secs(2));
    assert_eq!(st.exit, ExitCode::Ok);
    let stop = rig.timed("svc.stop", row("demo"), Duration::from_secs(5));
    assert_eq!(
        stop.exit,
        ExitCode::Ok,
        "svc.stop does not wait for the lock: {:?}",
        stop.envelope.error
    );
    assert_eq!(
        std::fs::read_to_string(rig.root.join("rowstate"))
            .unwrap()
            .trim(),
        "stopped"
    );
    // Negative control: svc.start still takes the single-flight lock.
    let start = rig.call("svc.start", row("demo"));
    assert_eq!(start.exit, ExitCode::StateConflict);
    assert_eq!(slow.join().unwrap().exit, ExitCode::Ok);
}

#[test]
fn tier0_answers_on_a_full_disk_under_idle_connections_and_while_the_lock_is_held() {
    full_disk();
    idle_connections();
    lock_held();
}
