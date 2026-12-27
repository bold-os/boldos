//! `expose.tailnet`, `expose.off`, the guard and the listener audit, end to end: a real helperd in a temp
//! directory, a catalogue written by the test, and fakes for everything that touches the box: a `tailscale`
//! that keeps its serve entries in a file, a `launchctl` that records its argv, and an `lsof` that prints a
//! file. No real tailscale, launchctl or lsof runs.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Rig {
    root: PathBuf,
    cfg: Config,
    server: Option<Server>,
}

impl Rig {
    fn new() -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bx{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state/receipts", "state/registry/registry.d", "catalog"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("catalog/catalog.json"),
            r#"{"format":1,"apps":[
 {"format":1,"id":"demo","name":"Demo","summary":"A test server","tier":"verified","component":null,"bundled":null,
  "data":[],"ports":[11434],"rows":[],
  "session_agent":{"run":["${bin}/bold-sess","--port","11434"],"port":11434,"env":{"HOST":"127.0.0.1"},"health":{"http":"/v1/models"}}},
 {"format":1,"id":"other","name":"Other","summary":"Not installed","tier":"verified","component":null,"bundled":null,
  "data":[],"ports":[9000],"rows":[],
  "session_agent":{"run":["${bin}/bold-sess","--port","9000"],"port":9000,"env":{"HOST":"127.0.0.1"},"health":{"http":"/v1/models"}}},
 {"format":1,"id":"lanapp","name":"Lan app","summary":"A row app that can bind the LAN","tier":"verified","component":null,"bundled":null,
  "data":[],"ports":[12000],
  "rows":[{"id":"lanapp","kind":"server","managed":"sup","expect":"up","port":12000,"run":["${bin}/bold-x"],
           "env":{"HOST":"127.0.0.1:12000"},"ready":{"port":12000},"health":{"cmd":["${bin}/bold-canary","x"]}}],
  "session_agent":null,
  "lan":{"env":{"HOST":"${lan}:12000"},"health_args":["--host","${lan}:12000"]}}
]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("state/receipts/app-demo.json"),
            "{\"v\":1,\"kind\":\"app\",\"id\":\"demo\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/receipts/app-lanapp.json"),
            "{\"v\":1,\"kind\":\"app\",\"id\":\"lanapp\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/registry/registry.d/app-lanapp.json"),
            r#"{"format":1,"rows":[{"id":"lanapp","kind":"server","managed":"sup","expect":"up","port":12000,"run":["/Library/BoldOS/bin/bold-x"],"env":{"HOST":"127.0.0.1:12000"},"ready":{"port":12000},"health":{"cmd":["/Library/BoldOS/bin/bold-canary","x"]}}]}"#,
        )
        .unwrap();
        let r = root.display();
        // The supervisor client records each call; a start fails while the registry has the text in
        // `start.fail` (a missing file: no start fails). The LAN address of `en0` is the file `ip.en0` (a missing file: no address).
        script(
            &root.join("fake-sup"),
            &format!(
                "echo \"$1 $2\" >> '{r}/sup.log'
if [ \"$1\" = start ] && [ -e '{r}/start.fail' ] && grep -q \"$(cat '{r}/start.fail')\" '{r}/state/registry/registry.json'; then echo '{{\"ok\":false,\"error\":\"boom\"}}'; exit 1; fi
echo '{{\"ok\":true}}'
"
            ),
        );
        script(
            &root.join("fake-ipconfig"),
            &format!("[ \"$1\" = getifaddr ] && cat '{r}/ip.'\"$2\" 2>/dev/null\n"),
        );
        // serve entries live in <root>/serving, one line per proxy; the log keeps every argv.
        script(
            &root.join("fake-tailscale"),
            &format!(
                "echo \"$*\" >> '{r}/ts.log'
case \"$*\" in
  'serve status') cat '{r}/serving' 2>/dev/null; exit \"$(cat '{r}/status.exit' 2>/dev/null || echo 0)\" ;;
  'serve --bg --https='*) [ -e '{r}/serve.fail' ] && exit 1
    port=${{3#--https=}}; echo \"|-- / proxy http://127.0.0.1:$port\" >> '{r}/serving'; exit 0 ;;
  'serve --https='*' off') port=${{2#--https=}}
    [ -e '{r}/off.fail' ] && exit 1
    grep -v \"127.0.0.1:$port\" '{r}/serving' > '{r}/serving.new' 2>/dev/null; mv -f '{r}/serving.new' '{r}/serving' 2>/dev/null; exit 0 ;;
esac
exit 1
"
            ),
        );
        // `print` of a session agent: not in the domain (113), so an `app.remove`'s bootout finds it gone.
        script(
            &root.join("fake-launchctl"),
            &format!("echo \"$*\" >> '{r}/launchctl.log'\ncase \"$1 $2\" in 'print gui/'*) exit 113;; esac\nexit \"$(cat '{r}/launchctl.exit' 2>/dev/null || echo 0)\"\n"),
        );
        script(
            &root.join("fake-lsof"),
            &format!("cat '{r}/lsof.out' 2>/dev/null\nexit 0\n"),
        );
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        // The owner the Tailscale CLI runs as (2026-12-14 P1). Test mode does not switch uid.
        cfg.owner_uid = Some(std::fs::metadata(&root).unwrap().uid());
        cfg.catalog = root.join("catalog");
        cfg.tailscale = vec![
            PathBuf::from("/nonexistent/tailscale"),
            root.join("fake-tailscale"),
        ];
        cfg.launchctl = root.join("fake-launchctl");
        cfg.lsof = root.join("fake-lsof");
        cfg.sup_exe = root.join("fake-sup");
        cfg.ipconfig = root.join("fake-ipconfig");
        cfg.script_timeout = Duration::from_secs(20);
        let server = Some(Server::start(cfg.clone()).unwrap().reconciled());
        Rig { root, cfg, server }
    }

    fn restart(&mut self) {
        self.server.take().unwrap().stop();
        self.server = Some(Server::start(self.cfg.clone()).unwrap().reconciled());
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn call(&self, class: Class, verb: &str, args: Value) -> Response {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {}\n", class.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("x{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req)
            .unwrap_or_else(|e| panic!("{verb}: {e:?}"))
    }

    fn expose(&self, app: &str, via: Option<&str>) -> Response {
        let mut a = obj(vec![("app", s(app))]);
        if let Some(v) = via {
            a.set("via", s(v));
        }
        self.call(Class::Owner, "expose.tailnet", a)
    }

    fn off(&self, app: &str) -> Response {
        self.call(Class::Owner, "expose.off", obj(vec![("app", s(app))]))
    }

    /// `app.remove` is Tier 2: the root class on a terminal is the human factor.
    fn remove(&self, app: &str) -> Response {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(self.state().join("test-uid-map"), format!("{uid} root\n")).unwrap();
        let req = Request {
            id: format!("x{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: "app.remove".to_string(),
            args: obj(vec![("app", s(app))]),
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: true,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req).unwrap()
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    fn receipt(&self, app: &str) -> Option<Value> {
        json::parse(
            &std::fs::read_to_string(self.state().join(format!("receipts/expose-{app}.json")))
                .ok()?,
        )
        .ok()
    }

    fn expose_lines(&self) -> Vec<bold_proto::VerifyLine> {
        self.call(Class::Owner, "verify", obj(vec![("module", s("expose"))]))
            .envelope
            .checks
    }

    fn dm(&self, txn: &str) -> PathBuf {
        self.state().join("deadman").join(txn)
    }

    fn wait(&self, what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn event_ids(&self) -> Vec<String> {
        std::fs::read_dir(self.state().join("events/helperd"))
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|f| {
                std::fs::read_to_string(f.path())
                    .unwrap_or_default()
                    .lines()
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .filter_map(|l| json::parse(&l).ok()?.str_of("id"))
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

fn txn_of(r: &Response) -> String {
    r.envelope.data.as_ref().unwrap().str_of("txn").unwrap()
}

#[test]
fn expose_serves_the_loopback_port_with_a_receipt_and_off_removes_both() {
    let rig = Rig::new();
    let r = rig.expose("demo", None);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(r.envelope.changed);
    assert!(rig
        .file("ts.log")
        .contains("serve --bg --https=11434 http://127.0.0.1:11434"));
    assert!(rig.file("serving").contains("127.0.0.1:11434"));
    let rec = rig.receipt("demo").expect("a receipt per serve entry");
    assert_eq!(rec.get("port").and_then(Value::as_i64), Some(11434));
    assert_eq!(
        rec.str_of("target").as_deref(),
        Some("http://127.0.0.1:11434")
    );
    // No tailnet origin, so no guard: nothing armed, no lock kept.
    assert!(std::fs::read_dir(rig.state().join("deadman"))
        .unwrap()
        .next()
        .is_none());
    assert!(rig.file("launchctl.log").is_empty());
    let l = rig.expose_lines();
    assert!(l.iter().any(|x| x.check == "serve_demo" && x.ok), "{l:?}");

    let off = rig.off("demo");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope.error);
    assert!(!rig.file("serving").contains("11434"));
    assert!(rig.receipt("demo").is_none());
    // Off again, and off for an app that was never exposed: nothing to do, not an error.
    assert_eq!(rig.off("demo").exit, ExitCode::Ok);
    assert_eq!(rig.off("other").exit, ExitCode::Ok);
    assert_eq!(rig.off("nope").exit, ExitCode::Usage);
}

#[test]
fn app_remove_takes_the_serve_entry_and_receipt_down_first() {
    let rig = Rig::new();
    assert_eq!(rig.expose("demo", None).exit, ExitCode::Ok);
    assert!(rig.file("serving").contains("127.0.0.1:11434"));
    // A serve entry that will not go off stops the remove before anything else changes.
    std::fs::write(rig.root.join("off.fail"), "").unwrap();
    let r = rig.remove("demo");
    assert_ne!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert!(rig.receipt("demo").is_some());
    assert!(rig.state().join("receipts/app-demo.json").exists());
    std::fs::remove_file(rig.root.join("off.fail")).unwrap();
    let r = rig.remove("demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert!(rig.receipt("demo").is_none(), "the expose receipt is gone");
    assert!(
        !rig.file("serving").contains("11434"),
        "the tailscale serve entry is gone"
    );
    assert!(!rig.state().join("receipts/app-demo.json").exists());
}

#[test]
fn expose_refuses_what_it_cannot_serve() {
    let rig = Rig::new();
    assert_eq!(
        rig.expose("other", None).exit,
        ExitCode::Usage,
        "not installed"
    );
    assert_eq!(
        rig.expose("nope", None).exit,
        ExitCode::Usage,
        "not in the catalogue"
    );
    std::fs::write(rig.root.join("serve.fail"), "").unwrap();
    let r = rig.expose("demo", None);
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert!(
        rig.receipt("demo").is_none(),
        "no receipt for a serve that failed"
    );
    // `expose.tailnet` is not a dashboard verb (`Surfaces::web`), so helperd refuses it to the web class before
    // the verb runs (2026-12-16; before, the web class reached it and got the usage error).
    assert_eq!(
        rig.call(Class::Web, "expose.tailnet", obj(vec![("app", s("other"))]))
            .exit,
        ExitCode::RefusedByPolicy
    );
}

#[test]
fn a_missing_tailscale_is_a_state_conflict_not_a_crash() {
    let mut rig = Rig::new();
    rig.server.take().unwrap().stop();
    rig.cfg.tailscale = vec![PathBuf::from("/nonexistent/tailscale")];
    rig.server = Some(Server::start(rig.cfg.clone()).unwrap().reconciled());
    let r = rig.expose("demo", None);
    assert_eq!(r.exit, ExitCode::StateConflict);
    assert!(r.envelope.error.unwrap().contains("Tailscale"));
}

/// Privilege review P1 (2026-12-14): the CLI the rig finds is the test's own file, not root-only. helperd ran such a
/// CLI as root; now it runs it as the owner, and with no owner uid it does not run it at all.
#[test]
fn an_owner_writable_tailscale_with_no_owner_is_not_run() {
    let mut rig = Rig::new();
    rig.server.take().unwrap().stop();
    rig.cfg.owner_uid = None;
    rig.server = Some(Server::start(rig.cfg.clone()).unwrap().reconciled());
    let r = rig.expose("demo", None);
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope.error);
    assert!(r.envelope.error.unwrap().contains("not root-only"));
    assert!(
        !rig.file("ts.log").contains("serve --bg"),
        "the CLI did not run"
    );
    assert!(!rig.root.join("state/receipts/expose-demo.json").exists());
}

#[test]
fn a_tailnet_call_is_guarded_and_confirm_keeps_it() {
    let rig = Rig::new();
    let r = rig.expose("demo", Some("tailnet"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let d = r.envelope.data.as_ref().unwrap();
    assert_eq!(d.str_of("outcome").as_deref(), Some("awaiting_confirm"));
    assert!(rig.dm(&txn).join("committed").is_file());
    assert!(rig.dm(&txn).join("fire.sh").is_file());
    let arm =
        json::parse(&std::fs::read_to_string(rig.dm(&txn).join("arm.json")).unwrap()).unwrap();
    assert_eq!(arm.str_of("kind").as_deref(), Some("expose"));
    assert!(rig.file("launchctl.log").contains("bootstrap system"));
    assert!(rig
        .root
        .join("LaunchDaemons/co.boldos.deadman.plist")
        .is_file());
    // The fire script puts back exactly the one serve entry, and removes the receipt only when that worked.
    let sh = std::fs::read_to_string(rig.dm(&txn).join("fire.sh")).unwrap();
    assert!(
        sh.contains("'serve' '--https=11434' 'off'") && sh.contains("expose-demo.json"),
        "{sh}"
    );
    // While it waits, another change is refused: the guard holds the single-flight lock.
    assert_eq!(rig.off("demo").exit, ExitCode::StateConflict);
    // Only the class that started it may confirm.
    let other = rig.call(Class::Root, "confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(other.exit, ExitCode::RefusedByPolicy);

    let c = rig.call(Class::Owner, "confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(c.exit, ExitCode::Ok, "{:?}", c.envelope.error);
    assert!(
        rig.file("serving").contains("127.0.0.1:11434"),
        "confirm keeps the entry"
    );
    assert!(rig.receipt("demo").is_some());
    assert!(!rig.dm(&txn).exists());
    assert!(rig
        .file("launchctl.log")
        .contains("bootout system/co.boldos.deadman"));
    // The same call again changes nothing, so it arms no guard that would close the door.
    let again = rig.expose("demo", Some("tailnet"));
    let d = again.envelope.data.as_ref().unwrap();
    assert_eq!(d.str_of("outcome").as_deref(), Some("already_exposed"));
    // The lock is free again.
    assert_eq!(rig.off("demo").exit, ExitCode::Ok);
}

#[test]
fn without_a_confirm_the_deadline_puts_the_serve_entry_back() {
    let rig = Rig::new();
    let r = rig.expose("demo", Some("tailnet"));
    let txn = txn_of(&r);
    assert!(rig.file("serving").contains("11434"));
    // Move the deadline into the past, as the watcher would see it after the window.
    let p = rig.dm(&txn).join("arm.json");
    let mut arm = json::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
    arm.set("deadline_ms", json::n(1.0));
    std::fs::write(&p, json::to_string(&arm)).unwrap();
    rig.wait("the guard to fire", || !rig.dm(&txn).exists());
    assert!(
        !rig.file("serving").contains("11434"),
        "serve entry reverted"
    );
    assert!(rig.receipt("demo").is_none(), "receipt dropped");
    assert!(rig.event_ids().contains(&"txn.deadman.fire".to_string()));
    // Too late to confirm, and the lock is free.
    let late = rig.call(Class::Owner, "confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(late.exit, ExitCode::StateConflict);
    assert_eq!(rig.off("demo").exit, ExitCode::Ok);
}

#[test]
fn a_guard_whose_revert_fails_leaves_the_receipt_and_status_degraded_until_off() {
    let rig = Rig::new();
    let txn = txn_of(&rig.expose("demo", Some("tailnet")));
    std::fs::write(rig.root.join("off.fail"), "").unwrap();
    let p = rig.dm(&txn).join("arm.json");
    let mut arm = json::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
    arm.set("deadline_ms", json::n(1.0));
    std::fs::write(&p, json::to_string(&arm)).unwrap();
    rig.wait("the guard to fire", || !rig.dm(&txn).exists());
    assert!(
        rig.receipt("demo").is_some(),
        "the revert failed: the receipt stays"
    );
    let st = rig.call(Class::Owner, "status", obj(vec![]));
    let last = st
        .envelope
        .data
        .as_ref()
        .unwrap()
        .get("last_change")
        .unwrap()
        .clone();
    assert_eq!(last.str_of("last_result").as_deref(), Some("degraded"));
    assert_eq!(last.str_of("app").as_deref(), Some("demo"));
    assert_eq!(
        st.envelope.next[0],
        "boldos expose off demo, then boldos verify expose"
    );
    // The person fixes it with the next step: the box reads restored again.
    std::fs::remove_file(rig.root.join("off.fail")).unwrap();
    assert_eq!(rig.off("demo").exit, ExitCode::Ok);
    let st = rig.call(Class::Owner, "status", obj(vec![]));
    let last = st
        .envelope
        .data
        .as_ref()
        .unwrap()
        .get("last_change")
        .unwrap()
        .clone();
    assert_eq!(last.str_of("last_result").as_deref(), Some("restored"));
    assert_eq!(st.envelope.next, ["boldos verify --json"]);
}

#[test]
fn an_armed_guard_fires_at_start_after_a_restart() {
    let mut rig = Rig::new();
    let txn = txn_of(&rig.expose("demo", Some("tailnet")));
    assert!(rig.file("serving").contains("11434"));
    rig.restart();
    assert!(
        !rig.file("serving").contains("11434"),
        "a restart inside the window reverts it"
    );
    assert!(rig.receipt("demo").is_none());
    assert!(!rig.dm(&txn).exists());
}

#[test]
fn a_call_that_cannot_be_guarded_does_not_run() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("launchctl.exit"), "1").unwrap();
    let r = rig.expose("demo", Some("tailnet"));
    assert_eq!(r.exit, ExitCode::Internal);
    assert!(
        !rig.file("ts.log").contains("--bg"),
        "serve ran although the guard was not armed"
    );
    assert!(rig.receipt("demo").is_none());
    // The control: the same call with a working launchctl arms and runs.
    std::fs::remove_file(rig.root.join("launchctl.exit")).unwrap();
    assert_eq!(rig.expose("demo", Some("tailnet")).exit, ExitCode::Ok);
}

#[test]
fn the_listener_audit_flags_a_boldos_listener_without_a_receipt() {
    let rig = Rig::new();
    let lsof =
        "p10\ncollama\nL_boldsvc\nn127.0.0.1:11434\np11\ncControlCenter\nLsomeone\nn*:7000\n";
    std::fs::write(rig.root.join("lsof.out"), lsof).unwrap();
    let green = |rig: &Rig| {
        rig.expose_lines()
            .iter()
            .find(|l| l.check == "listeners")
            .map(|l| l.ok)
    };
    assert_eq!(
        green(&rig),
        Some(true),
        "loopback and a foreign listener are fine"
    );
    // The app's port now listens on every address, as a hand-made `tailscale serve` or a bad bind would.
    let lsof = "p10\ncollama\nL_boldsvc\nn*:11434\np11\ncControlCenter\nLsomeone\nn*:7000\n";
    std::fs::write(rig.root.join("lsof.out"), lsof).unwrap();
    let lines = rig.expose_lines();
    let red = lines.iter().find(|l| l.check == "listeners").unwrap();
    assert!(!red.ok && red.got.contains("ollama@*:11434"), "{red:?}");
    // A receipt for the port (the serve entry BoldOS made) clears it. Control: the same listener, with a receipt.
    assert_eq!(rig.expose("demo", None).exit, ExitCode::Ok);
    assert_eq!(green(&rig), Some(true));
    // A receipt whose serve entry vanished is red.
    std::fs::write(rig.root.join("serving"), "").unwrap();
    let lines = rig.expose_lines();
    assert!(
        lines.iter().any(|l| l.check == "serve_demo" && !l.ok),
        "{lines:?}"
    );
    // The audit is part of the plain `verify`, and a red line makes it exit 2.
    assert_eq!(
        rig.call(Class::Owner, "verify", obj(vec![])).exit,
        ExitCode::VerifyFailed
    );
}

/// `ports` and the info line of `verify expose`: a program that is not the app's holds the app's port. The holder is this
/// test itself, a real process that is no row of the supervisor.
#[test]
fn a_strange_program_on_an_apps_port_is_named_and_never_red() {
    let rig = Rig::new();
    // The supervisor answers, and the app's row does not run.
    script(
        &rig.root.join("fake-sup"),
        r#"echo '{"ok":true,"children":[{"id":"lanapp","state":"backoff"}]}'"#,
    );
    let me = std::process::id();
    let lsof = format!("p{me}\ncnode\nLsomeone\nn127.0.0.1:12000\nn[::1]:12000\nn*:3000\n");
    std::fs::write(rig.root.join("lsof.out"), lsof).unwrap();
    let r = rig.call(Class::Owner, "ports", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let d = r.envelope.data.unwrap();
    let ports: Vec<Option<f64>> = d.items("listeners").map(|l| l.num_of("port")).collect();
    assert_eq!(
        ports,
        [Some(3000.0), Some(12000.0)],
        "one entry for two addresses"
    );
    let app = |d: &Value, id: &str| {
        let a = d
            .items("apps")
            .find(|a| a.str_of("app").as_deref() == Some(id));
        let a = a.unwrap();
        (
            a.str_of("state").unwrap(),
            a.str_of("holder").unwrap_or_default(),
        )
    };
    let (state, holder) = app(&d, "lanapp");
    assert_eq!(state, "taken");
    assert!(
        holder.starts_with(&format!("node (pid {me}, user someone, since ")),
        "{holder}"
    );
    assert_eq!(app(&d, "demo").0, "free");
    // One port.
    let one = rig.call(Class::Owner, "ports", obj(vec![("port", json::n(3000.0))]));
    let one = one.envelope.data.unwrap();
    assert_eq!(
        (one.items("listeners").count(), one.items("apps").count()),
        (1, 0)
    );
    // verify: an info line, not a red one.
    let lines = rig.expose_lines();
    let l = lines
        .iter()
        .find(|l| l.check == "port_lanapp_12000")
        .unwrap();
    assert!(!l.failed() && l.detail.contains("held by node"), "{l:?}");
    // The app's own red line says why its row does not come up.
    let apps = rig.call(Class::Owner, "verify", obj(vec![("module", s("apps"))]));
    let row = apps
        .envelope
        .checks
        .iter()
        .find(|l| l.check == "row.lanapp");
    let row = row.unwrap();
    assert!(
        row.failed() && row.detail.starts_with("port 12000 is held by node"),
        "{row:?}"
    );
    // The web page does not get the list.
    assert_ne!(
        rig.call(Class::Web, "ports", obj(vec![])).exit,
        ExitCode::Ok
    );
    // Nothing on the app's port: no line.
    std::fs::write(rig.root.join("lsof.out"), "").unwrap();
    assert!(!rig
        .expose_lines()
        .iter()
        .any(|l| l.check.starts_with("port_")));
}

// ── expose.lan ──────────────────────────────────────────────────────────────────────────────────

impl Rig {
    fn lan(&self, class: Class, tty: bool, app: &str) -> Response {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {}\n", class.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("x{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: "expose.lan".to_string(),
            args: obj(vec![("app", s(app))]),
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req).unwrap()
    }

    fn fragment(&self) -> String {
        std::fs::read_to_string(self.state().join("registry/registry.d/app-lanapp.json")).unwrap()
    }

    fn lan_line(&self) -> bold_proto::VerifyLine {
        self.expose_lines()
            .into_iter()
            .find(|l| l.check == "lan_lanapp")
            .expect("a lan_lanapp line")
    }
}

const LISTEN_LAN: &str = "p1\ncbold-x\nL_boldsvc\nn192.168.1.5:12000\n";

#[test]
fn expose_lan_needs_a_human_binds_the_lan_address_and_off_reverses_it() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    std::fs::write(rig.root.join("loopback.json"), rig.fragment()).unwrap();
    // Tier 2: an owner without a terminal gets an approval request, and nothing changes.
    let ask = rig.lan(Class::Owner, false, "lanapp");
    assert_eq!(ask.exit, ExitCode::NeedsHuman, "{:?}", ask.envelope);
    assert!(rig.receipt("lanapp").is_none());
    assert!(rig.fragment().contains("127.0.0.1:12000"));
    assert!(rig.file("sup.log").is_empty());

    let r = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(r.envelope.changed);
    let rec = rig.receipt("lanapp").expect("a receipt");
    assert_eq!(rec.str_of("mode").as_deref(), Some("lan"));
    assert_eq!(rec.str_of("host").as_deref(), Some("192.168.1.5"));
    assert_eq!(rec.get("port").and_then(Value::as_i64), Some(12000));
    // The app binds the one address, not a wildcard; its probes follow it; the rows were restarted.
    let frag = rig.fragment();
    assert!(
        frag.contains("192.168.1.5:12000") && !frag.contains("0.0.0.0"),
        "{frag}"
    );
    assert!(frag.contains("\"--host\",\"192.168.1.5:12000\""), "{frag}");
    assert!(
        frag.contains("\"host\":\"192.168.1.5\""),
        "ready probe: {frag}"
    );
    let sup = rig.file("sup.log");
    assert!(
        sup.contains("stop lanapp") && sup.contains("start lanapp"),
        "{sup}"
    );
    let reg = std::fs::read_to_string(rig.state().join("registry/registry.json")).unwrap();
    assert!(reg.contains("192.168.1.5:12000"), "{reg}");

    // verify reports the exposure: green on the receipt's address, red on a wildcard bind or no listener.
    std::fs::write(rig.root.join("lsof.out"), LISTEN_LAN).unwrap();
    let l = rig.lan_line();
    assert!(l.ok && l.got == "listening", "{l:?}");
    let lines = rig.expose_lines();
    assert!(
        lines.iter().any(|x| x.check == "listeners" && x.ok),
        "{lines:?}"
    );
    std::fs::write(
        rig.root.join("lsof.out"),
        "p1\ncbold-x\nL_boldsvc\nn*:12000\n",
    )
    .unwrap();
    let l = rig.lan_line();
    assert!(!l.ok && l.got == "wrong address", "{l:?}");
    let lines = rig.expose_lines();
    assert!(
        lines
            .iter()
            .any(|x| x.check == "listeners" && !x.ok && x.got.contains("*:12000")),
        "a wildcard bind of a LAN-exposed port is red: {lines:?}"
    );
    std::fs::write(rig.root.join("lsof.out"), "").unwrap();
    assert_eq!(rig.lan_line().got, "missing");

    // The same address again changes nothing.
    let again = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(again.exit, ExitCode::Ok);
    assert!(!again.envelope.changed);
    // The address moved (DHCP): the same command binds the new one, keeping the original loopback fragment.
    std::fs::write(rig.root.join("ip.en0"), "10.0.0.7\n").unwrap();
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    assert!(rig.fragment().contains("10.0.0.7:12000") && !rig.fragment().contains("192.168"));

    // The receipt's loopback copy is wrapped in the row's profile (docs/parts/sandbox.md). A receipt kept from before
    // the row sandbox (review round 2, finding 3: its copy is unwrapped) must not bring the row back unwrapped.
    let rp = rig.state().join("receipts/expose-lanapp.json");
    let rec_text = std::fs::read_to_string(&rp).unwrap();
    assert!(rec_text.contains("sandbox-exec"), "{rec_text}");
    let mut rec = json::parse(&rec_text).unwrap();
    rec.set(
        "fragment",
        json::parse(&std::fs::read_to_string(rig.root.join("loopback.json")).unwrap()).unwrap(),
    );
    std::fs::write(&rp, json::to_string(&rec)).unwrap();
    assert!(!std::fs::read_to_string(&rp)
        .unwrap()
        .contains("sandbox-exec"));
    // With no catalogue entry for the app there is no policy to plan the copy with: the off is refused, and the LAN
    // bind and the receipt stay (review round 3, finding 4).
    let cat = rig.root.join("catalog/catalog.json");
    let cat_text = std::fs::read_to_string(&cat).unwrap();
    std::fs::write(
        &cat,
        cat_text.replace(r#""id":"lanapp""#, r#""id":"lanapq""#),
    )
    .unwrap();
    let before = rig.fragment();
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::StateConflict, "{:?}", off.envelope);
    assert!(rig.receipt("lanapp").is_some());
    assert_eq!(rig.fragment(), before);
    std::fs::write(&cat, &cat_text).unwrap();
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope.error);
    assert!(rig.receipt("lanapp").is_none());
    let frag = rig.fragment();
    let row = &json::parse(&frag)
        .unwrap()
        .field("rows")
        .and_then(Value::as_arr)
        .unwrap()[0]
        .clone();
    for f in [
        row.field("run"),
        row.field("health").and_then(|h| h.field("cmd")),
    ] {
        let w: Vec<String> = f
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        assert!(
            matches!(bold_proto::sandbox::split(&w), Some(Ok(_))),
            "{w:?}"
        );
    }
    assert!(
        frag.contains("127.0.0.1:12000") && !frag.contains("10.0.0.7"),
        "{frag}"
    );
    assert!(!frag.contains("--host"), "{frag}");
    assert!(rig.expose_lines().iter().all(|l| l.check != "lan_lanapp"));
}

#[test]
fn expose_lan_refuses_what_it_cannot_do_and_changes_nothing() {
    let rig = Rig::new();
    // No LAN address at all, then a public or tailnet address: not a LAN.
    let r = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope);
    for bad in ["8.8.8.8\n", "100.64.0.9\n", "169.254.3.3\n"] {
        std::fs::write(rig.root.join("ip.en0"), bad).unwrap();
        assert_eq!(
            rig.lan(Class::Root, true, "lanapp").exit,
            ExitCode::StateConflict,
            "{bad}"
        );
    }
    // en1 is the second choice.
    std::fs::write(rig.root.join("ip.en1"), "172.16.4.2\n").unwrap();
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    assert!(rig.fragment().contains("172.16.4.2:12000"));
    assert_eq!(rig.off("lanapp").exit, ExitCode::Ok);
    assert!(rig.file("sup.log").matches("start lanapp").count() >= 2);
    // An app whose catalogue entry has no `lan` block, one that is not installed, one that is unknown.
    assert_eq!(
        rig.lan(Class::Root, true, "demo").exit,
        ExitCode::RefusedByPolicy
    );
    assert_eq!(rig.lan(Class::Root, true, "other").exit, ExitCode::Usage);
    assert_eq!(rig.lan(Class::Root, true, "nope").exit, ExitCode::Usage);
    // One app has one exposure: a tailnet entry blocks the LAN door and the other way round.
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    assert_eq!(rig.expose("lanapp", None).exit, ExitCode::Ok);
    assert_eq!(
        rig.lan(Class::Root, true, "lanapp").exit,
        ExitCode::StateConflict
    );
    assert_eq!(rig.off("lanapp").exit, ExitCode::Ok);
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    let t = rig.expose("lanapp", None);
    assert_eq!(t.exit, ExitCode::StateConflict, "{:?}", t.envelope);
    assert!(rig.receipt("lanapp").unwrap().str_of("mode").as_deref() == Some("lan"));
}

#[test]
fn a_row_that_does_not_come_up_on_the_lan_is_put_back_on_loopback() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    std::fs::write(rig.root.join("start.fail"), "192.168").unwrap();
    let r = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    assert!(
        rig.receipt("lanapp").is_none(),
        "no receipt for a bind that failed"
    );
    let frag = rig.fragment();
    assert!(
        frag.contains("127.0.0.1:12000") && !frag.contains("192.168"),
        "{frag}"
    );
    let reg = std::fs::read_to_string(rig.state().join("registry/registry.json")).unwrap();
    assert!(
        !reg.contains("192.168"),
        "the registry is loopback again: {reg}"
    );
    // The rows stop before the files return and start after.
    let sup = rig.file("sup.log");
    let calls: Vec<&str> = sup.lines().filter(|l| l.ends_with(" lanapp")).collect();
    assert_eq!(
        calls,
        ["stop lanapp", "start lanapp", "stop lanapp", "start lanapp"]
    );
    // Control: without the failure the same call commits.
    std::fs::remove_file(rig.root.join("start.fail")).unwrap();
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
}

/// The receipt comes before the bind, so a bind with no receipt cannot be: when it cannot be written, nothing restarts.
#[test]
fn a_lan_receipt_that_cannot_be_written_leaves_the_row_on_loopback() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    // A dir where the receipt goes.
    std::fs::create_dir_all(rig.state().join("receipts/expose-lanapp.json")).unwrap();
    let before = rig.fragment();
    let r = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    let why = r.envelope.error.unwrap();
    assert!(why.starts_with("cannot write the receipt: "), "{why}");
    assert_eq!(rig.fragment(), before);
    assert!(!rig.file("sup.log").contains(" lanapp"));
}

/// helperd dies while the rows restart. The fake supervisor keeps the receipt as it is at each start, and `crash` puts
/// that one back. The door still closes, and neither half of a change reads as done.
#[test]
fn a_lan_change_that_a_crash_cut_off_is_finished_by_the_next_call() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    let (r, rec) = (
        rig.root.display(),
        rig.state().join("receipts/expose-lanapp.json"),
    );
    script(
        &rig.root.join("fake-sup"),
        &format!(
            "[ \"$1\" = start ] && {{ rm -f '{r}/mid.json'; cp '{}' '{r}/mid.json'; }}\necho '{{\"ok\":true}}'\n",
            rec.display()
        ),
    );
    let crash = || {
        let _ = std::fs::remove_file(&rec);
        let _ = std::fs::copy(rig.root.join("mid.json"), &rec);
    };
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    crash();
    assert!(rig.fragment().contains("192.168.1.5:12000"));
    let l = rig.lan_line();
    assert!(!l.ok && l.got == "unfinished", "{l:?}");
    let off = rig.off("lanapp");
    assert!(off.envelope.changed, "{:?}", off.envelope);
    let frag = rig.fragment();
    assert!(
        frag.contains("127.0.0.1:12000") && !frag.contains("192.168"),
        "{frag}"
    );
    assert!(rig.receipt("lanapp").is_none());

    // The same in an off: the LAN command does not answer that the app is there already.
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    assert_eq!(rig.off("lanapp").exit, ExitCode::Ok);
    crash();
    let again = rig.lan(Class::Root, true, "lanapp");
    assert!(again.envelope.changed, "{:?}", again.envelope);
    assert!(rig.fragment().contains("192.168.1.5:12000"));
}

/// A person stopped the app: a new bind, there or back, does not start it, and verify accepts the silent port.
#[test]
fn a_stopped_app_stays_stopped_through_a_lan_change() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    std::fs::write(rig.root.join("lsof.out"), "").unwrap();
    let stop = rig.call(Class::Owner, "app.stop", obj(vec![("app", s("lanapp"))]));
    assert!(stop.envelope.changed, "{:?}", stop.envelope);
    let r = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.fragment().contains("192.168.1.5:12000"));
    let l = rig.lan_line();
    assert!(l.ok && l.got == "stopped", "{l:?}");
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope.error);
    assert!(rig.fragment().contains("127.0.0.1:12000"));
    let sup = rig.file("sup.log");
    assert!(!sup.contains("start lanapp"), "{sup}");
}

/// A LAN app that cannot start on loopback (another program has the port) can still be closed and removed.
#[test]
fn a_lan_exposure_ends_with_no_start_on_loopback() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    std::fs::write(rig.root.join("start.fail"), "127.0.0.1:12000").unwrap();
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::VerifyFailed, "{:?}", off.envelope);
    let d = off.envelope.data.as_ref().unwrap();
    assert_eq!(d.str_of("outcome").as_deref(), Some("off"));
    assert!(off.envelope.error.unwrap().contains("start lanapp: boom"));
    assert!(rig.receipt("lanapp").is_none());
    assert!(!rig.fragment().contains("192.168"));

    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    let r = rig.remove("lanapp");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert!(rig.receipt("lanapp").is_none());
    assert!(!rig
        .state()
        .join("registry/registry.d/app-lanapp.json")
        .exists());
}

/// Round-8 review, H1 (2026-12-14): `expose.lan` rebinds a row by a stop and then a start. The stop is a stop by
/// request, which the supervisor persists. On a swapping Mac `launchctl print` takes 6 to 30 s. Before, the stop had
/// the long budget and the start the 5 s, one-try budget: the stop went through, the start was refused, the undo was
/// refused the same way, and the app stayed held stopped, also across reboots. Here the Mac starts to swap as the stop
/// runs (the stop makes every later print take 6 s). The row must be started again.
#[test]
fn a_lan_rebind_starts_the_row_again_when_the_print_slows_after_the_stop() {
    let mut rig = Rig::new();
    let r = rig.root.display().to_string();
    script(
        &rig.root.join("fake-sup"),
        &format!("echo \"$1 $2\" >> '{r}/sup.log'\n[ \"$1\" = stop ] && : > '{r}/swapping'\necho '{{\"ok\":true}}'\n"),
    );
    // The appliance: every supervisor call asks launchd for supd's pid first (P5).
    script(
        &rig.root.join("slow-launchctl"),
        &format!(
            "if [ \"$1\" = print ]; then [ -e '{r}/swapping' ] && /bin/sleep 6
  printf 'system/co.boldos.supd = {{\\n\\tstate = running\\n\\tpid = 4321\\n}}\\n'; exit 0; fi
echo \"$*\" >> '{r}/launchctl.log'
exit 0
"
        ),
    );
    rig.cfg.launchctl = rig.root.join("slow-launchctl");
    rig.cfg.sup_judge = true;
    rig.restart();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    let res = rig.lan(Class::Root, true, "lanapp");
    let sup = rig.file("sup.log");
    let last = sup.lines().rfind(|l| l.ends_with(" lanapp"));
    assert_eq!(last, Some("start lanapp"), "the row is left stopped: {sup}");
    assert_eq!(res.exit, ExitCode::Ok, "{:?}", res.envelope.error);
    assert_eq!(
        rig.receipt("lanapp").unwrap().str_of("mode").as_deref(),
        Some("lan")
    );
    // `expose.off` of the LAN exposure rebinds the same way.
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope.error);
    // Its registry rebuild is logged under the off, not under the exposure it ends.
    let audit = rig.file("state/audit.jsonl");
    let lines: Vec<Value> = audit.lines().filter_map(|l| json::parse(l).ok()).collect();
    let txn_of = |msg: &str| {
        let l = lines
            .iter()
            .rfind(|l| l.str_of("msg").as_deref() == Some(msg));
        l.and_then(|l| l.str_of("txn"))
    };
    assert!(txn_of("expose.off -> ok").is_some(), "{audit}");
    assert_eq!(txn_of("registry.regen -> ok"), txn_of("expose.off -> ok"));
    let sup = rig.file("sup.log");
    assert_eq!(sup.matches("start lanapp").count(), 2, "{sup}");
    assert!(sup.ends_with("start lanapp\n"), "{sup}");
    // Negative control: a plain start keeps the short budget. On the same slow print its status read fails at 5 s and
    // nothing is sent, so the rebind above passed because of its budget, not because this rig's print is fast.
    let before = rig.file("sup.log");
    let r = rig.call(Class::Owner, "svc.start", obj(vec![("row", s("lanapp"))]));
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope.error);
    assert_eq!(rig.file("sup.log"), before);
}

/// Round-5 review, Astra #9 (2026-12-14): an entry made as root by 0.1.52 may refuse `serve off` from the owner (an
/// open-source tailscaled without `--operator`), and BoldOS no longer runs an owner-writable CLI as root (P1). The
/// refusal now names the owner's exact recovery: `sudo <cli> serve --https=<port> off`, then `boldos expose off <app>`.
#[test]
fn an_off_the_owner_cannot_make_names_the_owners_recovery() {
    let rig = Rig::new();
    assert_eq!(rig.expose("demo", None).exit, ExitCode::Ok);
    std::fs::write(rig.root.join("off.fail"), "").unwrap();
    let r = rig.off("demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    let hint = r.envelope.suggestion.clone().unwrap_or_default();
    let cli = std::fs::canonicalize(rig.root.join("fake-tailscale")).unwrap();
    assert!(
        hint.contains(&format!("sudo {} serve --https=11434 off", cli.display()))
            && hint.contains("boldos expose off demo"),
        "{hint}"
    );
    assert!(rig.receipt("demo").is_some(), "the receipt stays");
    // The recovery: the entry goes (as root, by the owner), then the same off removes the receipt.
    std::fs::remove_file(rig.root.join("off.fail")).unwrap();
    std::fs::write(rig.root.join("serving"), "").unwrap();
    std::fs::write(rig.root.join("off.fail"), "").unwrap();
    let r = rig.off("demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.receipt("demo").is_none());
}

/// A LAN change whose rollback did not finish leaves its own stop behind, and that reads as a person's
/// (`userStopped`). The next change starts the row all the same: the receipt says who was held before.
#[test]
fn an_off_after_a_lan_rollback_that_did_not_finish_starts_the_row() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    let r = rig.root.display();
    // As bold-sup: a stop is held until a start. The first start fails, and from then on a reload is refused.
    script(
        &rig.root.join("fake-sup"),
        &format!(
            r#"case "$1" in
 status) u=false; st=running; [ -e '{r}/held' ] && u=true && st=stopped
  echo "{{\"ok\":true,\"children\":[{{\"id\":\"lanapp\",\"state\":\"$st\",\"userStopped\":$u}}]}}"; exit 0;;
 reload) [ -e '{r}/no-reload' ] && {{ echo '{{"ok":false,"error":"busy"}}'; exit 1; }};;
 stop) touch '{r}/held';;
 start) rm -f '{r}/held'; [ -e '{r}/bad' ] && {{ touch '{r}/no-reload'; echo '{{"ok":false,"error":"boom"}}'; exit 1; }};;
esac
echo '{{"ok":true}}'
"#
        ),
    );
    std::fs::write(rig.root.join("bad"), "").unwrap();
    assert_eq!(
        rig.lan(Class::Root, true, "lanapp").exit,
        ExitCode::VerifyFailed
    );
    assert!(rig.root.join("held").exists());
    std::fs::remove_file(rig.root.join("bad")).unwrap();
    std::fs::remove_file(rig.root.join("no-reload")).unwrap();
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope.error);
    assert!(!rig.root.join("held").exists(), "nobody stopped it");
    // The control: a row that a person stopped stays down through both.
    std::fs::write(rig.root.join("held"), "").unwrap();
    assert_eq!(rig.lan(Class::Root, true, "lanapp").exit, ExitCode::Ok);
    assert_eq!(rig.off("lanapp").exit, ExitCode::Ok);
    assert!(rig.root.join("held").exists());
}

/// `other` (port 9000) is in the release's catalogue and has no app receipt: a program of the person on that port is not
/// BoldOS's. Once the app is installed, its port is.
#[test]
fn a_persons_own_service_on_the_port_of_an_app_that_is_not_installed_is_not_red() {
    let rig = Rig::new();
    std::fs::write(
        rig.root.join("lsof.out"),
        "p11\ncmyserver\nLsomeone\nn*:9000\n",
    )
    .unwrap();
    let audit = || {
        let lines = rig.expose_lines();
        lines.into_iter().find(|l| l.check == "listeners").unwrap()
    };
    let l = audit();
    assert!(l.ok, "{l:?}");
    // Negative control, and a receipt that does not parse is still an installed app.
    std::fs::write(rig.state().join("receipts/app-other.json"), "{").unwrap();
    let l = audit();
    assert!(!l.ok && l.got.contains("myserver@*:9000"), "{l:?}");
}

/// A person stops a row while the LAN change waits for it to come up. The stop stands: it is no failure of the change,
/// and when another row fails, the way back does not start the stopped row.
#[test]
fn a_row_that_a_person_stops_during_a_lan_change_stays_stopped() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("ip.en0"), "192.168.1.5\n").unwrap();
    // A second row, `lanapp-two`, on port 12001.
    let row = |id: &str, port: u16, bin: &str| {
        format!(
            r#"{{"id":"{id}","kind":"server","managed":"sup","expect":"up","port":{port},"run":["{bin}/bold-x"],"env":{{"HOST":"127.0.0.1:{port}"}},"ready":{{"port":{port}}}}}"#
        )
    };
    let cat = rig.root.join("catalog/catalog.json");
    let text = std::fs::read_to_string(&cat).unwrap();
    let two = text
        .replace(r#""ports":[12000]"#, r#""ports":[12000,12001]"#)
        .replace(
            r#""rows":[{"id":"lanapp""#,
            &format!(
                r#""rows":[{},{{"id":"lanapp""#,
                row("lanapp-two", 12001, "${bin}")
            ),
        );
    assert_ne!(text, two);
    std::fs::write(&cat, two).unwrap();
    let bin = "/Library/BoldOS/bin";
    std::fs::write(
        rig.state().join("registry/registry.d/app-lanapp.json"),
        format!(
            r#"{{"format":1,"rows":[{},{}]}}"#,
            row("lanapp", 12000, bin),
            row("lanapp-two", 12001, bin)
        ),
    )
    .unwrap();
    // As bold-sup: a stop is held until a start. With `person`, the next start of `lanapp` is stopped by request while
    // it waits. With `bad`, a start of `lanapp-two` fails. With `quiet`, the status after that
    // failure does not answer, once.
    let r = rig.root.display();
    script(
        &rig.root.join("fake-sup"),
        &format!(
            r#"kid() {{ u=false; st=running; [ -e '{r}/held-'"$1" ] && u=true && st=stopped
  printf '{{"id":"%s","state":"%s","userStopped":%s}}' "$1" "$st" "$u"; }}
case "$1 $2" in
 status*) [ -e '{r}/quiet' ] && [ ! -e '{r}/bad' ] && {{ rm '{r}/quiet'; exit 1; }}
  echo "{{\"ok\":true,\"children\":[$(kid lanapp),$(kid lanapp-two)]}}"; exit 0;;
 'start lanapp-two') [ -e '{r}/bad' ] && {{ rm '{r}/bad'; echo '{{"ok":false,"error":"boom"}}'; exit 1; }};;
 'start lanapp') [ -e '{r}/person' ] && {{ rm '{r}/person'; touch '{r}/held-lanapp'
  echo "{{\"ok\":false,\"error\":\"stopped by request while starting\",\"child\":$(kid lanapp)}}"; exit 1; }};;
esac
case "$1" in stop) touch '{r}/held-'"$2";; start) rm -f '{r}/held-'"$2";; esac
echo '{{"ok":true}}'
"#
        ),
    );
    let mark = |n: &str| std::fs::write(rig.root.join(n), "").unwrap();
    let held = |id: &str| rig.root.join(format!("held-{id}")).exists();
    // The other row fails: the change goes back, and only that row starts again.
    mark("person");
    mark("bad");
    let res = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(res.exit, ExitCode::VerifyFailed, "{:?}", res.envelope);
    let why = res.envelope.error.unwrap();
    assert!(why.contains("start lanapp-two: boom"), "{why}");
    assert!(!why.contains("by request"), "{why}");
    assert!(held("lanapp"), "the person's stop stands");
    assert!(!held("lanapp-two"));
    assert!(rig.receipt("lanapp").is_none());
    // The same, and the supervisor does not say which rows a person stopped: a row that the change had started stays
    // down and the answer names it. The change is open then, and an off ends it.
    std::fs::remove_file(rig.root.join("held-lanapp")).unwrap();
    mark("person");
    mark("bad");
    mark("quiet");
    let res = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(res.exit, ExitCode::VerifyFailed, "{:?}", res.envelope);
    let why = res.envelope.error.unwrap();
    assert!(!rig.root.join("quiet").exists());
    assert!(held("lanapp"), "{why}");
    assert!(why.contains("lanapp: not started again"), "{why}");
    assert!(!held("lanapp-two"));
    assert!(rig.receipt("lanapp").is_some());
    assert_eq!(rig.off("lanapp").exit, ExitCode::Ok);
    assert!(rig.receipt("lanapp").is_none() && !held("lanapp"));
    // Nothing else fails: the change commits, there and back.
    mark("person");
    let res = rig.lan(Class::Root, true, "lanapp");
    assert_eq!(res.exit, ExitCode::Ok, "{:?}", res.envelope);
    assert!(held("lanapp") && !held("lanapp-two"));
    std::fs::remove_file(rig.root.join("held-lanapp")).unwrap();
    mark("person");
    let off = rig.off("lanapp");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope);
    assert!(held("lanapp") && !held("lanapp-two"));
}

impl Rig {
    /// `cmd` runs in the fake tailscale as soon as a serve entry is made.
    fn after_serve(&self, cmd: &str) {
        let ts = self.root.join("fake-tailscale");
        let old = std::fs::read_to_string(&ts).unwrap();
        let new = old.replace(
            "/serving'; exit 0 ;;",
            &format!("/serving'; {cmd}; exit 0 ;;"),
        );
        assert_ne!(old, new);
        std::fs::write(&ts, new).unwrap();
    }
}

/// helperd dies right after `tailscale serve` made the entry. The fake keeps the receipt as it is at that moment, and
/// `cut` puts that state back. Both ways to close the exposure still close it.
#[test]
fn a_tailnet_exposure_that_a_crash_cut_off_is_closed_by_off_and_by_remove() {
    let rig = Rig::new();
    let r = rig.root.display();
    let rec = rig.state().join("receipts/expose-demo.json");
    rig.after_serve(&format!(
        "rm -f '{r}/mid.json'; cp '{}' '{r}/mid.json' 2>/dev/null",
        rec.display()
    ));
    let cut = || {
        assert_eq!(rig.expose("demo", None).exit, ExitCode::Ok);
        std::fs::remove_file(&rec).unwrap();
        let _ = std::fs::copy(rig.root.join("mid.json"), &rec);
        assert!(rig.file("serving").contains("127.0.0.1:11434"));
    };
    cut();
    let off = rig.off("demo");
    assert!(off.envelope.changed, "{:?}", off.envelope);
    assert!(!rig.file("serving").contains("11434"));
    assert!(rig.receipt("demo").is_none());
    cut();
    let rm = rig.remove("demo");
    assert_eq!(rm.exit, ExitCode::Ok, "{:?}", rm.envelope);
    assert!(!rig.file("serving").contains("11434"));
}

/// The commit marker of a guarded call cannot be written (a dir has its name). The entry goes, and its receipt too.
#[test]
fn a_guarded_call_that_fails_at_its_marker_leaves_no_receipt() {
    let rig = Rig::new();
    let dm = rig.state().join("deadman");
    rig.after_serve(&format!(
        "for d in '{}'/*/; do mkdir \"$d/committed\"; done",
        dm.display()
    ));
    let r = rig.expose("demo", Some("tailnet"));
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    assert!(r.envelope.error.unwrap().contains("commit marker"));
    assert!(!rig.file("serving").contains("11434"));
    assert!(rig.receipt("demo").is_none());
    assert!(rig.expose_lines().iter().all(|l| l.check != "serve_demo"));
}

/// Tailscale stops answering after the entry was made, so its undo cannot be confirmed: the receipt stays, and the
/// answer names `expose off`, which closes it later. With no answer before the change, nothing changes.
#[test]
fn an_entry_that_is_not_confirmed_gone_keeps_its_receipt() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("status.exit"), "1").unwrap();
    assert_eq!(rig.expose("demo", None).exit, ExitCode::VerifyFailed);
    assert!(rig.receipt("demo").is_none());
    assert!(!rig.file("ts.log").contains("--bg"));

    std::fs::remove_file(rig.root.join("status.exit")).unwrap();
    let r = rig.root.display();
    rig.after_serve(&format!("echo 1 > '{r}/status.exit'; : > '{r}/off.fail'"));
    let res = rig.expose("demo", None);
    assert_eq!(res.exit, ExitCode::VerifyFailed, "{:?}", res.envelope);
    assert_eq!(
        res.envelope.suggestion.as_deref(),
        Some("boldos expose off demo")
    );
    assert!(rig.file("serving").contains("11434"));
    assert!(rig.receipt("demo").is_some());
    for f in ["status.exit", "off.fail"] {
        std::fs::remove_file(rig.root.join(f)).unwrap();
    }
    assert_eq!(rig.off("demo").exit, ExitCode::Ok);
    assert!(!rig.file("serving").contains("11434"));
    assert!(rig.receipt("demo").is_none());
}

/// The owner removed Tailscale from the Mac: nothing serves the port any more, so `expose off` drops the receipt, and
/// `app remove` goes on.
#[test]
fn an_exposure_ends_when_tailscale_is_gone_from_the_mac() {
    let rig = Rig::new();
    let (ts, away) = (rig.root.join("fake-tailscale"), rig.root.join("away"));
    assert_eq!(rig.expose("demo", None).exit, ExitCode::Ok);
    std::fs::rename(&ts, &away).unwrap();
    assert!(rig
        .expose_lines()
        .iter()
        .any(|l| l.check == "serve_demo" && !l.ok));
    let off = rig.off("demo");
    assert_eq!(off.exit, ExitCode::Ok, "{:?}", off.envelope);
    let d = off.envelope.data.unwrap();
    assert_eq!(d.str_of("outcome").as_deref(), Some("off"));
    assert!(d.str_of("note").unwrap().contains("no Tailscale"));
    assert!(rig.receipt("demo").is_none());
    assert!(rig.expose_lines().iter().all(|l| l.check != "serve_demo"));

    std::fs::rename(&away, &ts).unwrap();
    assert_eq!(rig.expose("demo", None).exit, ExitCode::Ok);
    std::fs::rename(&ts, &away).unwrap();
    let rm = rig.remove("demo");
    assert_eq!(rm.exit, ExitCode::Ok, "{:?}", rm.envelope);
    assert!(rig.receipt("demo").is_none());
}
