//! helperd end to end: a real server on real Unix sockets in a temp directory, driven through the shared
//! client. The modules are the fixtures in `tests/fixtures/modules`. They write only under the temp
//! state directory, so no test touches the machine (no pmset, no launchctl, no real module runs).

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Option<Server>,
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules")
}

/// A short directory name: a Unix socket path holds at most 104 bytes.
fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bh{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn config(root: &Path) -> Config {
    let mut cfg = Config::under(root, &fixtures());
    cfg.test_mode = true;
    cfg.script_timeout = std::time::Duration::from_secs(20);
    cfg
}

impl Rig {
    fn start() -> Rig {
        let root = temp_root();
        let server = Server::start(config(&root)).unwrap().reconciled();
        Rig {
            root,
            server: Some(server),
        }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn call(&self, class: Class, verb: &str, args: Value, tty: bool) -> Response {
        self.call_as(class.name(), verb, args, tty)
    }

    fn call_as(&self, class: &str, verb: &str, args: Value, tty: bool) -> Response {
        let req = Request {
            id: format!("t{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty,
            passphrase: None,
            delegate: None,
        };
        self.as_class(class);
        let sock = self.server.as_ref().unwrap().socket();
        client::call(&sock, &req).unwrap_or_else(|e| panic!("{verb}: {e:?}"))
    }

    /// Test mode maps the peer uid through `<state>/test-uid-map`; the test process is the one caller, so
    /// writing its own uid there with a class stands in for a root, owner, web or unknown peer. The caller
    /// calls this before each connection and never has two classes in flight.
    fn as_class(&self, class: &str) {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {class}\n"),
        )
        .unwrap();
    }

    /// The owner's call: the usual class of the CLI.
    fn owner(&self, verb: &str, args: Value) -> Response {
        self.call(Class::Owner, verb, args, false)
    }

    fn fake(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.state().join("fake").join(name)).ok()
    }

    fn lines(&self, rel: &str) -> Vec<Value> {
        std::fs::read_to_string(self.state().join(rel))
            .unwrap_or_default()
            .lines()
            .map(|l| json::parse(l).unwrap())
            .collect()
    }

    /// The journal of one txn as `(step, state, module)` triples.
    fn journal(&self, txn: &str) -> Vec<(String, String, String)> {
        let dir = self.state().join("journal");
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().contains(txn))
            .expect("journal file")
            .path();
        std::fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|l| {
                let v = json::parse(l).unwrap();
                (
                    v.str_of("step").unwrap(),
                    v.str_of("state").unwrap(),
                    v.str_of("module").unwrap_or_default(),
                )
            })
            .collect()
    }

    fn events(&self) -> Vec<Value> {
        let dir = self.state().join("events/helperd");
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        files.sort();
        files
            .iter()
            .flat_map(|f| {
                std::fs::read_to_string(f)
                    .unwrap()
                    .lines()
                    .map(|l| json::parse(l).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// Remove a test's folder. The disk room is one record per process (`room::init`), of the last server's state folder: it
/// moves off this one first, or the servers of the other tests measure a folder that is gone.
fn remove_root(root: &Path) {
    bold_helperd::room::init(&std::env::temp_dir(), None, 0);
    let _ = std::fs::remove_dir_all(root);
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        remove_root(&self.root);
    }
}

fn arg(k: &str, v: &str) -> Value {
    obj(vec![(k, s(v))])
}

fn txn_of(r: &Response) -> String {
    r.envelope.data.as_ref().unwrap().str_of("txn").unwrap()
}

/// A service that its supervisor holds back after the Mac's start (the load gate) says `waiting` in `boldos verify` and is
/// not red, while that can last. It is red after that, and when it was started and ended. The read of an update's health
/// has it red in each case: a program that has not run proves nothing about a release.
#[test]
fn a_service_before_its_first_start_is_waiting_and_not_red() {
    let root = temp_root();
    let mut cfg = config(&root);
    std::fs::create_dir_all(&root).unwrap();
    let cat = |name: &str, file: &str| {
        let p = root.join(name);
        std::fs::write(&p, format!("#!/bin/sh\ncat '{}/{file}'\n", root.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    cfg.sup_exe = cat("fake-sup", "status");
    cfg.sysctl = cat("fake-sysctl", "boottime");
    let rig = Rig {
        root: root.clone(),
        server: Some(Server::start(cfg.clone()).unwrap().reconciled()),
    };
    std::fs::create_dir_all(rig.state().join("registry")).unwrap();
    std::fs::write(
        rig.state().join("registry/root.json"),
        r#"{"format":1,"rows":[{"id":"cpu-ledger"}]}"#,
    )
    .unwrap();
    let gate = "load gate: load1 12.0 >= 10; opens by 09:10 at the latest";
    for (state, why, up_s, red) in [
        ("waiting", gate, 60, false),
        ("waiting", gate, 3600, true),
        ("waiting", "after db", 60, true),
        ("backoff", gate, 60, true),
        ("failed", gate, 60, true),
    ] {
        std::fs::write(
            root.join("status"),
            format!(
                r#"{{"ok":true,"children":[{{"id":"cpu-ledger","state":"{state}","why":"{why}"}}]}}"#
            ),
        )
        .unwrap();
        let boot = bold_proto::time::now_s() as i64 - up_s;
        std::fs::write(
            root.join("boottime"),
            format!("{{ sec = {boot}, usec = 0 }}\n"),
        )
        .unwrap();
        let checks = rig.owner("verify", obj(vec![])).envelope.checks;
        let l = checks
            .iter()
            .find(|l| l.check == "root.row.cpu-ledger")
            .unwrap();
        assert_eq!(
            (l.got.as_str(), l.failed()),
            (state, red),
            "{up_s} s: {l:?}"
        );
        assert!(bold_helperd::rootsup::verify_lines(&cfg)[0].failed());
    }
}

/// Security fix (audit 2026-12-16): helperd refuses the web class every verb the table does not mark for the
/// dashboard (`Surfaces::web`). Before, the web class could call any verb its tier allowed, and only bold-web held
/// the list. `secret.resolve` stays the command line's only.
#[test]
fn the_web_class_calls_only_the_dashboard_verbs() {
    let rig = Rig::start();
    for (verb, args) in [
        ("lifeboat.disarm", obj(vec![])),
        ("expose.off", arg("app", "demo")),
        ("secret", obj(vec![])),
        ("secret.resolve", arg("secret", "gh")),
        ("needs", obj(vec![])),
    ] {
        let r = rig.call(Class::Web, verb, args.clone(), false);
        assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{verb}");
        assert!(
            r.envelope.error.unwrap().contains("dashboard may not call"),
            "{verb}"
        );
        // Negative control: the owner class reaches the verb (it may still fail on its own terms).
        let own = rig.owner(verb, args);
        assert!(
            !own.envelope
                .error
                .unwrap_or_default()
                .contains("dashboard may not call"),
            "{verb}"
        );
    }
    // A dashboard verb still goes through, and sign-in's verb reaches its own passphrase check.
    assert_eq!(
        rig.call(Class::Web, "status", obj(vec![]), false).exit,
        ExitCode::Ok
    );
    let link = rig.call(Class::Web, "dashboard.link", obj(vec![]), false);
    assert!(link.envelope.error.unwrap().contains("signs in with"));
}

#[test]
fn tier_and_argument_rules_follow_the_socket_class() {
    let rig = Rig::start();
    // A verb that needs a person is refused (4) on every socket but root with a terminal.
    assert_eq!(
        rig.owner("approval.ok", arg("approval", "a_00000000")).exit,
        ExitCode::RefusedByPolicy
    );
    assert_eq!(
        rig.call(
            Class::Web,
            "approval.ok",
            arg("approval", "a_00000000"),
            true
        )
        .exit,
        ExitCode::RefusedByPolicy,
        "a web request cannot claim a terminal"
    );
    assert_eq!(
        rig.call(
            Class::Root,
            "approval.ok",
            arg("approval", "a_00000000"),
            false
        )
        .exit,
        ExitCode::RefusedByPolicy
    );
    // Tier 2 from a non-root class: an approval file, exit 3, exact words for the human.
    let r = rig.owner("module.repair", arg("module", "disruptive"));
    assert_eq!(r.exit, ExitCode::NeedsHuman);
    let ask = r.envelope.ask_user.clone().unwrap();
    let id = r
        .envelope
        .data
        .as_ref()
        .unwrap()
        .str_of("approval")
        .unwrap();
    assert_eq!(ask.run, format!("sudo boldos approval ok {id}"));
    let file = json::parse(
        &std::fs::read_to_string(rig.state().join("approvals").join(format!("{id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(file.str_of("verb").as_deref(), Some("module.repair"));
    assert_eq!(file.str_of("class").as_deref(), Some("owner"));
    assert_eq!(file.str_of("state").as_deref(), Some("pending"));
    let again = rig.owner("module.repair", arg("module", "disruptive"));
    assert_eq!(
        again.envelope.data.unwrap().str_of("approval").unwrap(),
        id,
        "the same call reuses its pending approval"
    );
    // Root on a terminal is the human factor: no approval needed.
    assert_eq!(
        rig.call(
            Class::Root,
            "module.repair",
            arg("module", "disruptive"),
            true
        )
        .exit,
        ExitCode::Ok
    );
    // Argument and verb checks run in helperd too: no path, no unknown key, no unbuilt verb.
    assert_eq!(
        rig.owner("verify", arg("module", "../../etc")).exit,
        ExitCode::Usage
    );
    assert_eq!(
        rig.owner("verify", arg("path", "/etc")).exit,
        ExitCode::Usage
    );
    assert_eq!(rig.owner("frobnicate", obj(vec![])).exit, ExitCode::Usage);
    // A CLI-local verb (the CLI reads the event files) is not built in helperd.
    let unbuilt = rig.owner("timeline", obj(vec![]));
    assert_eq!(unbuilt.exit, ExitCode::Internal);
    assert!(unbuilt
        .envelope
        .error
        .unwrap()
        .contains("does not implement"));
    // A peer uid with no class is refused before its request is read: exit 4, no id, an audit line.
    let none = rig.call_as("none", "status", obj(vec![]), false);
    assert_eq!(none.exit, ExitCode::RefusedByPolicy);
    assert!(none.envelope.error.unwrap().contains("may not use"));
    // Every call left one audit line that names the class and the peer uid.
    let audit = rig.lines("audit.jsonl");
    let uid = std::fs::metadata(rig.state()).unwrap().uid();
    assert!(audit.iter().any(|a| {
        let d = a.get("data").unwrap();
        d.get("class") == Some(&Value::Null)
            && d.get("verb") == Some(&Value::Null)
            && d.num_of("peer_uid") == Some(f64::from(uid))
    }));
    assert!(audit.iter().any(|a| {
        let d = a.get("data").unwrap();
        d.str_of("class").as_deref() == Some("web")
            && d.str_of("result").as_deref() == Some("refused")
    }));
    // A failed Tier 0 call is never coalesced away: it leaves its own (unsynced) audit line.
    let missing = rig.owner("app", arg("app", "no-such-app"));
    assert_ne!(missing.exit, ExitCode::Ok);
    let audit = rig.lines("audit.jsonl");
    assert!(
        audit.iter().any(|a| {
            let d = a.get("data").unwrap();
            d.str_of("verb").as_deref() == Some("app")
                && d.str_of("result").as_deref() != Some("ok")
        }),
        "a failed Tier 0 call writes its audit line"
    );
}

#[test]
fn an_approval_is_single_use_and_bound_to_its_caller() {
    let rig = Rig::start();
    let ask = |class| rig.call(class, "module.repair", arg("module", "disruptive"), false);
    let first = ask(Class::Owner);
    let id = first.envelope.data.unwrap().str_of("approval").unwrap();
    let web = ask(Class::Web);
    assert_ne!(
        web.envelope.data.unwrap().str_of("approval").unwrap(),
        id,
        "an approval binds the class that asked"
    );
    let approved = rig.call(Class::Root, "approval.ok", arg("approval", &id), true);
    assert_eq!(approved.exit, ExitCode::Ok);
    assert_eq!(
        ask(Class::Owner).exit,
        ExitCode::Ok,
        "the approved call goes through"
    );
    assert_eq!(
        ask(Class::Owner).exit,
        ExitCode::NeedsHuman,
        "and the approval is spent"
    );
    assert_eq!(
        rig.call(Class::Root, "approval.ok", arg("approval", &id), true)
            .exit,
        ExitCode::StateConflict
    );
    let audit = rig.lines("audit.jsonl");
    assert!(audit
        .iter()
        .any(|a| a.get("data").unwrap().str_of("approval").as_deref() == Some("approval")));
}

/// 2026-12-14 review: the snapshot was removed before the receipts were written, and a failed receipt was only
/// logged, so a "committed" module could be one that uninstall never finds. Now the receipt comes first.
#[test]
fn a_receipt_that_cannot_be_written_rolls_the_apply_back() {
    let rig = Rig::start();
    let before = rig.fake("power");
    let receipts = rig.state().join("receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o555)).unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(r.exit, ExitCode::Ok, "not committed without its receipts");
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("helperd failed"), "{err}");
    assert!(r
        .envelope
        .checks
        .iter()
        .any(|c| c.check == "receipt" && !c.ok));
    assert_eq!(rig.fake("power"), before, "rolled back");
    assert!(!receipts.join("module-power.json").exists());
    // Negative control: with a writable receipts directory the same plan commits and leaves the receipt.
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(receipts.join("module-power.json").is_file());
}

/// Review r2, Astra #14: a `commit ok` line the disk refused was stored in `tx.err` and never read again: the apply
/// answered success and deleted the snapshot, and the next start rolled the open journal back without it. Now the
/// change rolls back at once, receipts first.
#[test]
fn a_commit_line_the_disk_refuses_rolls_the_apply_back() {
    let rig = Rig::start();
    let before = rig.fake("power");
    std::fs::write(rig.state().join("test-fail-txn-steps"), "commit ok\n").unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope.error);
    assert!(r
        .envelope
        .checks
        .iter()
        .any(|c| c.check == "journal" && !c.ok));
    assert_eq!(rig.fake("power"), before, "rolled back");
    assert!(
        !rig.state().join("receipts/module-power.json").exists(),
        "no receipt left"
    );
    // Negative control: with the line written the same plan commits.
    std::fs::remove_file(rig.state().join("test-fail-txn-steps")).unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.state().join("receipts/module-power.json").is_file());
}

/// Review r3, Astra #21: an `apply begin` line the disk refused set `tx.err`, but the module's command ran anyway. The
/// start rebuilds the applied set from those lines, so a crash then left a changed module out of the rollback. Now the
/// command does not run.
#[test]
fn an_apply_begin_line_the_disk_refuses_stops_the_module_command() {
    let rig = Rig::start();
    let before = rig.fake("power");
    std::fs::write(rig.state().join("test-fail-txn-steps"), "apply begin\n").unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let ran: Vec<(String, String, String)> = rig
        .journal(&txn)
        .into_iter()
        .filter(|(a, b, _)| a == "apply" && b != "begin")
        .collect();
    assert!(ran.is_empty(), "no module command ran: {ran:?}");
    assert_eq!(rig.fake("power"), before);
    // Negative control: with the line written the same plan runs the commands and commits.
    std::fs::remove_file(rig.state().join("test-fail-txn-steps")).unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig
        .journal(&txn_of(&r))
        .iter()
        .any(|(a, b, _)| a == "apply" && b == "ok"));
}

/// Review r2, Astra #18: receipts carried only a millisecond `ts`, so uninstall's reverse order was a guess for modules
/// applied in one change. Each now has `seq`, strictly increasing in apply order.
#[test]
fn receipts_carry_a_strict_apply_sequence_in_apply_order() {
    let rig = Rig::start();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let order: Vec<String> = rig
        .journal(&txn)
        .into_iter()
        .filter(|(a, b, _)| a == "apply" && b == "begin")
        .map(|(_, _, m)| m)
        .collect();
    assert!(order.len() >= 2, "{order:?}");
    let seqs: Vec<i64> = order
        .iter()
        .map(|m| {
            let t = std::fs::read_to_string(rig.state().join(format!("receipts/module-{m}.json")))
                .unwrap();
            json::parse(&t)
                .unwrap()
                .get("seq")
                .and_then(Value::as_i64)
                .expect("seq")
        })
        .collect();
    let want: Vec<i64> = (1..=order.len() as i64).collect();
    assert_eq!(seqs, want, "{order:?}");
}

#[test]
fn apply_commits_with_journal_events_and_audit() {
    let rig = Rig::start();
    assert_eq!(
        rig.owner("verify", obj(vec![])).exit,
        ExitCode::VerifyFailed,
        "the fixtures start red"
    );
    let plan = rig.owner("plan", obj(vec![]));
    assert_eq!(plan.exit, ExitCode::Ok);
    let pid = plan.envelope.plan.clone().unwrap();
    assert_eq!(plan.envelope.next, [format!("boldos apply --plan {pid}")]);
    let mods = plan
        .envelope
        .data
        .as_ref()
        .unwrap()
        .get("modules")
        .unwrap()
        .as_arr()
        .unwrap()
        .clone();
    assert_eq!(
        mods.len(),
        3,
        "boot, disruptive and power apply to the server preset"
    );
    assert!(mods
        .iter()
        .any(|m| m.str_of("name").as_deref() == Some("power")
            && m.str_of("state").as_deref() == Some("needs_change")));

    let done = rig.owner("apply", arg("plan", &pid));
    assert_eq!(done.exit, ExitCode::Ok, "{:?}", done.envelope.error);
    assert!(done.envelope.changed && done.envelope.ok);
    assert!(done.envelope.checks.iter().all(|c| c.ok));
    assert_eq!(rig.fake("power").as_deref(), Some("0"));
    assert_eq!(rig.fake("boot").as_deref(), Some("on"));
    let after = rig.owner("verify", obj(vec![]));
    assert_eq!(after.exit, ExitCode::Ok, "{:?}", after.envelope.checks);
    assert_eq!(
        rig.owner("plan", obj(vec![])).envelope.plan,
        None,
        "nothing left to change"
    );

    let txn = txn_of(&done);
    // Uninstall's source of truth: one receipt per committed module, with the txn that wrote it.
    let receipt = rig.state().join("receipts/module-power.json");
    let r = std::fs::read_to_string(&receipt)
        .expect("a committed apply writes receipts/module-power.json");
    assert!(
        r.contains("\"kind\":\"module\"") && r.contains("\"id\":\"power\"") && r.contains(&txn),
        "{r}"
    );
    let steps: Vec<(String, String)> = rig
        .journal(&txn)
        .into_iter()
        .map(|(a, b, _)| (a, b))
        .collect();
    let first: Vec<&str> = steps.iter().take(4).map(|(a, _)| a.as_str()).collect();
    assert_eq!(first, ["plan", "staged", "snapshot", "snapshot"]);
    assert_eq!(
        steps.last().unwrap(),
        &("commit".to_string(), "ok".to_string())
    );
    // The same steps are txn.step events, and the verb left a verb.call event with no args.
    let ev = rig.events();
    let step_events = ev
        .iter()
        .filter(|e| {
            e.str_of("id").as_deref() == Some("txn.step")
                && e.str_of("txn").as_deref() == Some(&txn)
        })
        .count();
    assert_eq!(step_events, steps.len());
    let call = ev
        .iter()
        .find(|e| {
            e.str_of("id").as_deref() == Some("verb.call")
                && e.str_of("txn").as_deref() == Some(&txn)
        })
        .unwrap();
    assert!(call.get("data").unwrap().get("args").is_none());
    // One started line and one result line in the audit log, then job reads the finished job.
    let audit = rig.lines("audit.jsonl");
    let mine: Vec<String> = audit
        .iter()
        .filter(|a| a.str_of("txn").as_deref() == Some(&txn))
        .map(|a| a.get("data").unwrap().str_of("result").unwrap())
        .collect();
    assert_eq!(mine, ["started", "ok"]);
    let job = done.envelope.job.clone().unwrap();
    let shown = rig.owner("job", arg("job", &job));
    let data = shown.envelope.data.unwrap();
    assert_eq!(data.str_of("state").as_deref(), Some("done"));
    assert_eq!(
        rig.owner("job", arg("job", "j_ffffffff")).exit,
        ExitCode::Usage
    );
    // The summary files that a reader can see with the helper down.
    assert!(
        rig.state().join("status.json").is_file()
            && rig.state().join("verify/last.jsonl").is_file()
    );
}

#[test]
fn a_red_verify_rolls_back_in_reverse_order_and_exits_2() {
    let rig = Rig::start();
    std::fs::write(rig.state().join("preset"), "shared").unwrap();
    let plan = rig.owner("plan", obj(vec![]));
    let pid = plan.envelope.plan.clone().unwrap();
    let failed = rig.owner("apply", arg("plan", &pid));
    assert_eq!(failed.exit, ExitCode::VerifyFailed);
    assert!(
        !failed.envelope.ok && !failed.envelope.changed,
        "rolled back and verified, so nothing changed"
    );
    let red: Vec<&str> = failed
        .envelope
        .checks
        .iter()
        .filter(|c| c.failed())
        .map(|c| c.module.as_str())
        .collect();
    assert_eq!(red, ["flaky"]);
    let data = failed.envelope.data.clone().unwrap();
    assert_eq!(data.str_of("outcome").as_deref(), Some("restored"));
    assert!(failed
        .envelope
        .error
        .clone()
        .unwrap()
        .contains("apply failed, box unchanged"));
    // boot applied before flaky failed, and both are back at their snapshot values. boot has no `restore`,
    // so a failed apply falls back to `remove` (unset again); flaky has one, so it is restored from its
    // snapshot (verify reads 10 for an unset file) and `remove` is not called.
    assert_eq!(rig.fake("boot"), None, "boot is back to unset");
    assert_eq!(rig.fake("flaky").as_deref(), Some("10"));
    assert!(
        rig.fake("flaky.prior").is_some(),
        "flaky's remove did not run: its prior file is still there"
    );
    let rollback: Vec<String> = rig
        .journal(&txn_of(&failed))
        .into_iter()
        .filter(|(step, state, module)| step == "rollback" && state == "ok" && !module.is_empty())
        .map(|(_, _, m)| m)
        .collect();
    assert_eq!(rollback, ["flaky", "boot"], "newest first");
    assert_eq!(
        rig.journal(&txn_of(&failed)).last().unwrap().0,
        "rolled_back"
    );
    // job.wait answers with the job's own exit code.
    let waited = rig.owner(
        "job.wait",
        arg("job", failed.envelope.job.as_deref().unwrap()),
    );
    assert_eq!(waited.exit, ExitCode::VerifyFailed);
    // A rollback restores the facts, so the plan is not stale: it runs again and fails again.
    assert_eq!(
        rig.owner("apply", arg("plan", &pid)).exit,
        ExitCode::VerifyFailed
    );
}

/// `remove` is only for a failed first apply (decision of 2026-12-06). A failed apply of a module that has a receipt ran
/// it too, and put a set-up Mac back to before BoldOS: SSH off, sleep on.
#[test]
fn a_failed_second_apply_never_calls_remove() {
    let rig = Rig::start();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    assert_eq!(rig.owner("apply", arg("plan", &pid)).exit, ExitCode::Ok);
    // boot drifts, and the shared preset adds `flaky`, whose verify stays red after its apply.
    std::fs::write(rig.state().join("fake/boot"), "off").unwrap();
    std::fs::write(rig.state().join("preset"), "shared").unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert_eq!(rollback_how(&rig, &txn_of(&r)), ["restore", "none"]);
    assert_eq!(rig.fake("boot").as_deref(), Some("on"));
    assert!(
        rig.fake("boot.prior").is_some(),
        "boot's remove did not run"
    );
}

/// Run a repair of `flaky` that goes red (it sets 7, verify wants 0) from a start state of 3.
fn failed_repair(rig: &Rig) -> Response {
    std::fs::write(rig.state().join("preset"), "shared").unwrap();
    std::fs::create_dir_all(rig.state().join("fake")).unwrap();
    std::fs::write(rig.state().join("fake/flaky"), "3").unwrap();
    rig.owner("module.repair", arg("module", "flaky"))
}

fn rollback_how(rig: &Rig, txn: &str) -> Vec<String> {
    let dir = rig.state().join("journal");
    let file = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().contains(txn))
        .unwrap()
        .path();
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|l| json::parse(l).unwrap())
        .filter(|v| {
            v.str_of("step").as_deref() == Some("rollback")
                && v.str_of("state").as_deref() == Some("ok")
        })
        .filter_map(|v| v.get("detail").and_then(|d| d.str_of("how")))
        .collect()
}

#[test]
fn a_failed_repair_restores_the_snapshot_and_never_calls_remove() {
    let rig = Rig::start();
    let r = failed_repair(&rig);
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    let data = r.envelope.data.clone().unwrap();
    assert_eq!(data.str_of("outcome").as_deref(), Some("restored"));
    assert!(!r.envelope.changed);
    assert!(r
        .envelope
        .error
        .clone()
        .unwrap()
        .contains("repair failed, box unchanged"));
    // The box reads 3 again, the value before the repair, not flaky's pre-BoldOS value (unset).
    assert_eq!(rig.fake("flaky").as_deref(), Some("3"));
    assert!(rig.fake("flaky.prior").is_some(), "remove did not run");
    let txn = txn_of(&r);
    assert_eq!(rollback_how(&rig, &txn), ["restore"]);
    // The module's own capture ran before the change and its file was handed to restore.
    assert!(rig
        .journal(&txn)
        .iter()
        .any(|(step, state, m)| step == "capture" && state == "ok" && m == "flaky"));
    assert!(
        !rig.state().join("snapshots").join(&txn).exists(),
        "cleaned up when restored"
    );
}

#[test]
fn a_repair_that_cannot_be_fully_restored_is_partial_and_degraded() {
    let rig = Rig::start();
    std::fs::create_dir_all(rig.state().join("fake")).unwrap();
    std::fs::write(rig.state().join("fake/restore-broken"), "1").unwrap();
    let r = failed_repair(&rig);
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    let data = r.envelope.data.clone().unwrap();
    assert_eq!(data.str_of("outcome").as_deref(), Some("partial"));
    assert!(r.envelope.changed);
    assert!(r
        .envelope
        .error
        .clone()
        .unwrap()
        .contains("only part of the box"));
    assert!(r.envelope.next.iter().any(|n| n == "boldos timeline"));
    let diff = data.get("diff").and_then(Value::as_arr).unwrap();
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].str_of("check").as_deref(), Some("flaky/state"));
    assert_eq!(diff[0].str_of("snapshot").as_deref(), Some("3"));
    assert_eq!(diff[0].str_of("now").as_deref(), Some("7"));
    // The txn stays for `boldos timeline`, ends in rolled_back/fail, and the state says degraded.
    let txn = txn_of(&r);
    assert!(rig.state().join("snapshots").join(&txn).exists());
    assert_eq!(
        rig.journal(&txn)
            .last()
            .map(|(a, b, _)| (a.as_str(), b.as_str())),
        Some(("rolled_back", "fail"))
    );
    let status = rig.owner("status", obj(vec![]));
    let last = status
        .envelope
        .data
        .unwrap()
        .get("last_change")
        .cloned()
        .unwrap();
    assert_eq!(last.str_of("last_result").as_deref(), Some("degraded"));
}

#[test]
fn a_second_change_while_one_runs_exits_5_with_the_holder() {
    let rig = Rig::start();
    std::fs::create_dir_all(rig.state().join("fake")).unwrap();
    std::fs::write(rig.state().join("fake/delay"), "1").unwrap();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let sock = rig.server.as_ref().unwrap().socket();
    let slow = {
        let pid = pid.clone();
        std::thread::spawn(move || {
            let req = Request {
                id: "slow".into(),
                verb: "apply".into(),
                args: arg("plan", &pid),
                plan: None,
                caller: bold_proto::Caller::Cli,
                tty: false,
                passphrase: None,
                delegate: None,
            };
            client::call(&sock, &req).unwrap()
        })
    };
    // Tier 0 never blocks: poll status until the lock shows.
    let mut holder = Value::Null;
    for _ in 0..200 {
        let st = rig.owner("status", obj(vec![]));
        holder = st.envelope.data.unwrap().get("lock").cloned().unwrap();
        if holder != Value::Null {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_ne!(holder, Value::Null, "the lock never showed");
    let second = rig.owner("module.repair", arg("module", "power"));
    assert_eq!(second.exit, ExitCode::StateConflict);
    let seen = second
        .envelope
        .data
        .unwrap()
        .get("holder")
        .unwrap()
        .str_of("txn")
        .unwrap();
    assert_eq!(Some(seen), holder.str_of("txn"));
    let first = slow.join().unwrap();
    assert_eq!(first.exit, ExitCode::Ok);
    let lock_after = rig
        .owner("status", obj(vec![]))
        .envelope
        .data
        .unwrap()
        .get("lock")
        .cloned()
        .unwrap();
    assert_eq!(lock_after, Value::Null, "the lock is free again");
}

#[test]
fn a_plan_whose_facts_moved_is_stale_and_exits_5() {
    let rig = Rig::start();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    std::fs::create_dir_all(rig.state().join("fake")).unwrap();
    std::fs::write(rig.state().join("fake/power"), "5").unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::StateConflict);
    assert!(r.envelope.error.clone().unwrap().contains("stale"));
    assert_eq!(rig.fake("boot"), None, "a stale plan changes nothing");
    assert_eq!(
        rig.owner("apply", arg("plan", "p_00000000")).exit,
        ExitCode::Usage
    );
}

#[test]
fn an_open_journal_is_rolled_back_when_helperd_starts() {
    let root = temp_root();
    let state = root.join("state");
    std::fs::create_dir_all(state.join("journal")).unwrap();
    std::fs::create_dir_all(state.join("fake")).unwrap();
    // The state a crashed apply left: power was set to 0, its prior value 10 is saved, no commit line.
    std::fs::write(state.join("fake/power"), "0").unwrap();
    std::fs::write(state.join("fake/power.prior"), "10").unwrap();
    // It had set flaky too, and its journal could not be closed. A later change then committed flaky at 0.
    std::fs::write(state.join("fake/flaky"), "0").unwrap();
    std::fs::create_dir_all(state.join("receipts")).unwrap();
    std::fs::write(
        state.join("receipts/module-flaky.json"),
        r#"{"module":"flaky","txn":"t-20261210t000000z-apply-0000","seq":1}"#,
    )
    .unwrap();
    let line = |step: &str, st: &str, module: &str, detail: &str| {
        format!(
            r#"{{"v":1,"txn":"t-20261209t000000z-apply-0000","step":"{step}","state":"{st}","module":{module},"detail":{detail},"exit":null}}"#
        )
    };
    let snapshot = r#"{"checks":[{"module":"power","check":"state","want":"0","got":"10","ok":false,"detail":""},{"module":"flaky","check":"state","want":"0","got":"3","ok":false,"detail":""}]}"#;
    let text = [
        line("plan", "ok", "null", "{}"),
        line("snapshot", "ok", "null", snapshot),
        line("apply", "begin", r#""power""#, "{}"),
        line("apply", "begin", r#""flaky""#, "{}"),
    ]
    .join("\n");
    let file = state.join("journal/20261209t000000z-t-crash.jsonl");
    std::fs::write(&file, format!("{text}\n")).unwrap();

    // The audit log is over its cap, and the only line of the change is an old one: the cut loses it, the change is still
    // undone.
    let audit = state.join("audit.jsonl");
    let mut old = String::from("{\"seq\":1,\"txn\":\"t-20261209t000000z-apply-0000\"}\n");
    old.push_str(&format!("{{\"seq\":2,\"msg\":\"{}\"}}\n", "x".repeat(1000)).repeat(34_000));
    std::fs::write(&audit, old).unwrap();

    let server = Server::start(config(&root)).unwrap().reconciled();
    let len = std::fs::metadata(&audit).unwrap().len();
    assert!(len < 17 << 20, "the log is cut: {len}");
    assert_eq!(
        std::fs::read_to_string(state.join("fake/power")).unwrap(),
        "10",
        "remove restored the prior value"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("fake/flaky")).unwrap(),
        "0",
        "the later commit stays"
    );
    let last = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .to_string();
    let last = json::parse(&last).unwrap();
    assert_eq!(
        (
            last.str_of("step").as_deref(),
            last.str_of("state").as_deref()
        ),
        (Some("rolled_back"), Some("ok"))
    );
    server.stop();

    // A crash between the receipts and the `commit` line: the change was whole, so it is finished and `remove` never
    // runs (for the boot module that turns SSH off).
    std::fs::write(state.join("fake/power"), "0").unwrap();
    std::fs::write(state.join("fake/power.prior"), "10").unwrap();
    std::fs::write(
        state.join("receipts/module-power.json"),
        r#"{"module":"power","txn":"t-20261209t000000z-apply-0000","seq":2}"#,
    )
    .unwrap();
    std::fs::write(&file, format!("{text}\n")).unwrap();
    let server = Server::start(config(&root)).unwrap().reconciled();
    assert_eq!(
        std::fs::read_to_string(state.join("fake/power")).unwrap(),
        "0"
    );
    let end = std::fs::read_to_string(&file).unwrap();
    assert!(end.lines().last().unwrap().contains("\"commit\""), "{end}");
    server.stop();
    // The control: the same receipt, but the module was put back (a full disk kept the old receipt out). No commit.
    std::fs::write(state.join("fake/power"), "10").unwrap();
    std::fs::write(&file, format!("{text}\n")).unwrap();
    let server = Server::start(config(&root)).unwrap().reconciled();
    let end = std::fs::read_to_string(&file).unwrap();
    assert!(!end.contains("\"commit\""), "{end}");
    server.stop();
    remove_root(&root);
}

/// Fuzz finding: the request's `plan` field was never checked, and `setup.apply` read `plans/<plan>.json`
/// with it. `"plan":"../../evil"` made root read and trust a plan file outside the state root (here the
/// test root); the call went on to ask for an approval bound to that file. A plan is an id like any other.
#[test]
fn a_plan_field_that_is_not_an_id_is_refused_before_any_file_is_read() {
    let rig = Rig::start();
    std::fs::write(
        rig.root.join("evil.json"),
        r#"{"id":"p_00000000","preset":"server","tier":2,"modules":[]}"#,
    )
    .unwrap();
    rig.as_class("owner");
    for plan in ["../../evil", "/etc/passwd", "a/b", "p_1\n", ""] {
        let req = Request {
            id: "t-plan".to_string(),
            verb: "setup.apply".to_string(),
            args: obj(vec![("preset", s("server")), ("filevault", s("keep"))]),
            plan: Some(plan.to_string()),
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        let r = client::call(&rig.server.as_ref().unwrap().socket(), &req).unwrap();
        assert_eq!(
            r.exit,
            ExitCode::Usage,
            "plan {plan:?}: {:?}",
            r.envelope.error
        );
    }
    let approvals = std::fs::read_dir(rig.state().join("approvals"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(
        approvals, 0,
        "no approval may be bound to a plan outside the state root"
    );
}

/// Fuzz finding: a request line that is not UTF-8 closed the connection with no answer, where every other bad
/// line gets exit 64. The newline was found, so the stream is still in step: answer 64 and read on.
#[test]
fn a_line_that_is_not_utf8_gets_exit_64_and_the_connection_goes_on() {
    use std::io::{BufRead, BufReader, Write};
    let rig = Rig::start();
    rig.as_class("owner");
    let mut c =
        std::os::unix::net::UnixStream::connect(rig.server.as_ref().unwrap().socket()).unwrap();
    c.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    c.write_all(b"{\"v\":1,\"id\":\"a\xff\"}\n").unwrap();
    c.write_all(b"{\"v\":1,\"id\":\"b\",\"verb\":\"status\",\"args\":{},\"plan\":null,\"caller\":\"cli\"}\n").unwrap();
    let mut r = BufReader::new(c);
    let mut first = String::new();
    r.read_line(&mut first).unwrap();
    let first = Response::from_json(&json::parse(first.trim()).unwrap()).unwrap();
    assert_eq!(first.exit, ExitCode::Usage);
    let mut second = String::new();
    r.read_line(&mut second).unwrap();
    let second = Response::from_json(&json::parse(second.trim()).unwrap()).unwrap();
    assert_eq!((second.id.as_str(), second.exit), ("b", ExitCode::Ok));
}

/// Fuzz finding (slowloris): each read had a 30 s timeout but a line had no deadline, so a client that sent one
/// byte every few seconds held a helperd thread and its socket for as long as it liked. A line now has
/// `read_deadline` (30 s in production) from its first byte, and the connection closes when it passes.
#[test]
fn a_line_that_never_finishes_is_cut_at_its_deadline() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let root = temp_root();
    let mut cfg = config(&root);
    cfg.read_deadline = Duration::from_millis(800);
    let server = Server::start(cfg).unwrap().reconciled();
    let rig = Rig {
        root,
        server: Some(server),
    };
    rig.as_class("owner");
    let mut c =
        std::os::unix::net::UnixStream::connect(rig.server.as_ref().unwrap().socket()).unwrap();
    let start = Instant::now();
    let mut closed = false;
    while start.elapsed() < Duration::from_secs(4) {
        if c.write_all(b" ").is_err() {
            closed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        closed,
        "a line trickled for 4 s was not cut at an 800 ms deadline"
    );
    // Tier 0 still answers on a fresh connection.
    assert_eq!(rig.owner("status", obj(vec![])).exit, ExitCode::Ok);
}

/// An answer has `read_deadline` too: a client that does not read loses its connection, and the slot is free again.
#[test]
fn a_client_that_does_not_read_its_answers_is_cut_at_the_deadline() {
    use std::io::{Read, Write};
    use std::time::Duration;
    const CALLS: usize = 60;
    let root = temp_root();
    let mut cfg = config(&root);
    cfg.read_deadline = Duration::from_secs(1);
    let server = Server::start(cfg).unwrap().reconciled();
    let rig = Rig {
        root,
        server: Some(server),
    };
    rig.as_class("owner");
    // Sends every request at once, reads nothing for `wait`, then counts the whole answers until the end.
    let answers = |wait: Duration| {
        let mut c =
            std::os::unix::net::UnixStream::connect(rig.server.as_ref().unwrap().socket()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let one = "{\"v\":1,\"id\":\"b\",\"verb\":\"status\",\"args\":{},\"plan\":null,\"caller\":\"cli\"}\n";
        c.write_all(one.repeat(CALLS).as_bytes()).unwrap();
        std::thread::sleep(wait);
        let mut got = Vec::new();
        c.read_to_end(&mut got).expect("the connection closes");
        got.iter().filter(|b| **b == b'\n').count()
    };
    assert_eq!(answers(Duration::ZERO), CALLS, "a client that reads");
    let n = answers(Duration::from_secs(4));
    assert!(n < CALLS, "all {n} answers came: the write had no deadline");
    assert_eq!(rig.owner("status", obj(vec![])).exit, ExitCode::Ok);
}

/// Review r4, O-R2 / Astra #6: `update.rollback --accept-as-is` with no open switch ignored the flag and began an
/// ordinary rollback to `previous` (a person following the advice after helperd had finished the rollback reversed a
/// healthy release). Now it is refused at once (exit 5, nothing to accept) and no job starts.
#[test]
fn update_rollback_accept_as_is_with_no_open_switch_has_nothing_to_accept() {
    let rig = Rig::start();
    let r = rig.owner(
        "update.rollback",
        obj(vec![("accept_as_is", json::b(true))]),
    );
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope);
    assert!(
        r.envelope.job.is_none(),
        "no rollback job: {:?}",
        r.envelope
    );
    assert!(
        r.envelope
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("nothing to accept"),
        "{:?}",
        r.envelope.error
    );
    // Negative control: without the flag the ordinary rollback runs (as a job; here it finds no previous release).
    let r = rig.owner("update.rollback", obj(vec![]));
    assert!(
        r.envelope.job.is_some()
            || !r
                .envelope
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("nothing to accept"),
        "{:?}",
        r.envelope
    );
}

/// A rig that ends takes its state folder with it; the free space of the others is still measured.
#[test]
fn the_disk_is_still_measured_after_another_rig_ends() {
    let rig = Rig::start();
    drop(Rig::start());
    let v = rig.owner("verify", obj(vec![]));
    let free = v.envelope.checks.iter().find(|c| c.check == "disk.free");
    assert_ne!(free.expect("a disk.free line").got, "unknown");
}

/// A helperd whose start reconcile is held open: this release ships the lifeboat, the box has no plist for it, and the
/// shell that renders the plist waits for `<root>/go`. Returns once the reconcile runs, so it holds the change lock.
fn held_start(tweak: impl FnOnce(&mut Config)) -> Rig {
    use std::time::{Duration, Instant};
    let root = temp_root();
    let rel = root.join("BoldOS/releases/1.0.0");
    for d in ["bin", "libexec"] {
        std::fs::create_dir_all(rel.join(d)).unwrap();
    }
    std::fs::write(rel.join("bin/bold-lifeboat"), "").unwrap();
    std::fs::write(rel.join("libexec/plists.sh"), "render_lifeboat() {\n").unwrap();
    std::os::unix::fs::symlink("releases/1.0.0", root.join("BoldOS/current")).unwrap();
    let sh = root.join("fake-sh");
    std::fs::write(
        &sh,
        format!(
            "#!/bin/sh\ncd '{}' || exit 1\n: > waiting\nn=0\nwhile [ ! -e go ] && [ $n -lt 300 ]; do sleep 0.05; n=$((n+1)); done\nexit 1\n",
            root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = config(&root);
    cfg.boldos_root = root.join("BoldOS");
    cfg.sh = sh;
    (cfg.owner_uid, cfg.web_uid, cfg.ctl_gid) = (Some(501), Some(901), Some(302));
    (cfg.svc_uid, cfg.svc_gid) = (Some(900), Some(900));
    tweak(&mut cfg);
    let server = Some(Server::start(cfg).unwrap());
    let t = Instant::now();
    while !root.join("waiting").exists() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the reconcile never ran"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Rig { root, server }
}

fn set_a_pref(rig: &Rig) -> Response {
    let args = obj(vec![
        ("pref", s("update.check-minutes")),
        ("value", s("60")),
    ]);
    rig.owner("prefs.set", args)
}

/// The owner's first change after a restart, with no `reconciled` and no retry: it waits for the start reconcile and then
/// runs. Before 2026-12-22 it was refused with exit 5, "another change is running".
#[test]
fn the_first_change_after_a_start_waits_for_the_start_reconcile() {
    let rig = held_start(|_| {});
    let go = rig.root.join("go");
    std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(1));
            std::fs::write(&go, "").unwrap();
        });
        let r = set_a_pref(&rig);
        assert!(go.exists(), "it answered while the reconcile still ran");
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    });
}

/// The wait has a limit: a start reconcile that runs longer refuses the change, and the answer names it.
#[test]
fn a_change_waits_only_so_long_for_the_start_reconcile() {
    let mut rig = held_start(|cfg| cfg.start_wait = std::time::Duration::from_millis(300));
    let r = set_a_pref(&rig);
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope);
    let why = r.envelope.error.unwrap_or_default();
    assert!(why.contains("lifeboat.reconcile"), "{why}");
    std::fs::write(rig.root.join("go"), "").unwrap();
    rig.server = rig.server.take().map(Server::reconciled);
    assert_eq!(set_a_pref(&rig).exit, ExitCode::Ok);
}

/// A job that a restart cut kept its `running` record, and `job.wait` said "still running" for ever. The start ends it
/// with an error, leaves a finished one as it is, and drops a record of more than 30 days ago.
#[test]
fn a_job_that_a_restart_cut_is_ended_at_the_next_start() {
    let mut rig = Rig::start();
    rig.server.take().unwrap().stop();
    let file = |id: &str| rig.root.join(format!("state/jobs/{id}.json"));
    let write = |id: &str, state: &str| {
        let doc = format!(
            r#"{{"id":"{id}","verb":"app.install","state":"{state}","txn":"t-cut","started_ms":1}}"#
        );
        std::fs::write(file(id), doc).unwrap();
    };
    write("j_0000000a", "running");
    write("j_0000000b", "done");
    write("j_0000000c", "done");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 86_400);
    let f = std::fs::File::options()
        .write(true)
        .open(file("j_0000000c"))
        .unwrap();
    f.set_modified(old).unwrap();
    let kept = std::fs::read_to_string(file("j_0000000b")).unwrap();
    rig.server = Some(Server::start(config(&rig.root)).unwrap().reconciled());
    let r = rig.owner("job.wait", arg("job", "j_0000000a"));
    assert_eq!(r.exit, ExitCode::Internal);
    assert_eq!(r.envelope.action, "app.install");
    assert!(r.envelope.error.unwrap().contains("restarted"));
    let jobs = rig.state().join("jobs");
    assert_eq!(
        std::fs::read_to_string(jobs.join("j_0000000b.json")).unwrap(),
        kept
    );
    assert!(!jobs.join("j_0000000c.json").exists());
}

/// The job record of a change says when it started: the `done` record wrote its own time over it.
#[test]
fn the_job_record_of_an_apply_keeps_its_start_time() {
    let rig = Rig::start();
    let pid = rig.owner("plan", obj(vec![])).envelope.plan.unwrap();
    let r = rig.owner("apply", arg("plan", &pid));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let job = r.envelope.job.unwrap();
    let path = rig.state().join("jobs").join(format!("{job}.json"));
    let rec = json::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
    let ms = |k: &str| rec.get(k).and_then(Value::as_i64).unwrap();
    // The apply runs module scripts, which takes longer than this on any Mac.
    assert!(ms("finished_ms") - ms("started_ms") >= 5, "{rec:?}");
}

/// The fixture modules, with `boot` and `flaky` that also save the preset, as the real `boot` and `power` do.
fn modules_that_save_the_preset(root: &Path) -> PathBuf {
    let dir = root.join("modules");
    std::fs::create_dir_all(root).unwrap();
    let copied = std::process::Command::new("/bin/cp")
        .arg("-R")
        .args([&fixtures(), &dir])
        .status()
        .unwrap();
    assert!(copied.success());
    for m in ["boot", "flaky"] {
        let f = dir.join(m).join("apply.sh");
        let text = std::fs::read_to_string(&f).unwrap();
        let save = "case \" $* \" in *\" --dry-run \"*) ;; *) printf '%s\\n' \"$2\" > \"$BOLD_STATE/preset\" ;; esac\nfake_apply";
        assert!(text.contains("\nfake_apply"));
        std::fs::write(&f, text.replacen("fake_apply", save, 1)).unwrap();
    }
    dir
}

#[test]
fn a_change_that_rolls_back_puts_the_saved_preset_back() {
    let root = temp_root();
    let mut cfg = config(&root);
    cfg.modules = modules_that_save_the_preset(&root);
    let start = || Some(Server::start(cfg.clone()).unwrap().reconciled());
    let mut rig = Rig {
        root: root.clone(),
        server: start(),
    };
    let saved = root.join("state/preset");
    let preset = || std::fs::read_to_string(&saved).ok();
    let change = |rig: &Rig, p: &str| {
        let plan = rig.owner("plan", arg("preset", p)).envelope.plan.unwrap();
        rig.owner("apply", arg("plan", &plan)).exit
    };
    // The shared preset adds `flaky`, whose verify stays red after apply.
    assert_eq!(change(&rig, "shared"), ExitCode::VerifyFailed);
    assert_eq!(preset(), None, "there was none before");
    // Negative control: a change that commits keeps its preset.
    assert_eq!(change(&rig, "server"), ExitCode::Ok);
    assert_eq!(preset().as_deref(), Some("server\n"));
    assert_eq!(change(&rig, "shared"), ExitCode::VerifyFailed);
    assert_eq!(preset().as_deref(), Some("server\n"));

    // helperd died in the change: its next start puts the preset back too.
    let mut died_in = |txn: &str, kept: &str, left: &str| {
        rig.server.take().unwrap().stop();
        let state = root.join("state");
        std::fs::write(&saved, left).unwrap();
        std::fs::create_dir_all(state.join("snapshots").join(txn)).unwrap();
        std::fs::write(state.join("snapshots").join(txn).join("preset"), kept).unwrap();
        let line = |step: &str, st: &str, module: &str, detail: &str| {
            format!(
                "{{\"v\":1,\"txn\":\"{txn}\",\"step\":\"{step}\",\"state\":\"{st}\",\"module\":{module},\"detail\":{detail}}}\n"
            )
        };
        let text = [
            line(
                "plan",
                "ok",
                "null",
                r#"{"action":"apply","preset":"shared"}"#,
            ),
            line("snapshot", "ok", "null", r#"{"checks":[]}"#),
            line("apply", "begin", r#""flaky""#, "{}"),
        ]
        .concat();
        std::fs::write(state.join(format!("journal/{txn}.jsonl")), text).unwrap();
        rig.server = start();
        preset()
    };
    assert_eq!(
        died_in("t-20991231t000000z-apply-0000", "server\n", "shared\n").as_deref(),
        Some("server\n")
    );
    // The module's write of the preset was cut: the file is empty, or holds a part of the word.
    for (txn, left) in [
        ("t-20991231t000000z-apply-0001", ""),
        ("t-20991231t000000z-apply-0002", "sha"),
    ] {
        let now = died_in(txn, "server\n", left);
        assert_eq!(now.as_deref(), Some("server\n"), "{left:?}");
    }
    // The same when there was no preset before: no empty file stays.
    assert_eq!(died_in("t-20991231t000000z-apply-0003", "", ""), None);
    // A later change committed (the receipts of the server preset): the saved preset is that change's.
    assert_eq!(
        died_in("t-20200101t000000z-apply-0000", "server\n", "shared\n").as_deref(),
        Some("shared\n")
    );
}

#[test]
fn an_interrupted_change_is_finished_under_its_own_preset() {
    let root = temp_root();
    let state = root.join("state");
    for d in ["journal", "fake", "receipts"] {
        std::fs::create_dir_all(state.join(d)).unwrap();
    }
    // helperd died between the receipt and the `commit` line of a `shared` change. The saved preset is still `server`.
    let txn = "t-20261209t000000z-apply-0000";
    std::fs::write(state.join("preset"), "server\n").unwrap();
    std::fs::write(state.join("fake/power"), "0").unwrap();
    std::fs::write(
        state.join("receipts/module-power.json"),
        format!(r#"{{"module":"power","txn":"{txn}","seq":1}}"#),
    )
    .unwrap();
    std::fs::write(
        state.join("journal/20261209t000000z-t-crash.jsonl"),
        format!(
            "{{\"txn\":\"{txn}\",\"step\":\"plan\",\"state\":\"ok\",\"detail\":{{\"action\":\"apply\",\"preset\":\"shared\"}}}}\n\
             {{\"txn\":\"{txn}\",\"step\":\"apply\",\"state\":\"begin\",\"module\":\"power\"}}\n"
        ),
    )
    .unwrap();
    let server = Server::start(config(&root)).unwrap().reconciled();
    let status = std::fs::read_to_string(state.join("status.json")).unwrap();
    let status = json::parse(&status).unwrap();
    assert_eq!(status.str_of("last_result").as_deref(), Some("committed"));
    assert_eq!(status.str_of("preset").as_deref(), Some("shared"));
    server.stop();
    remove_root(&root);
}
