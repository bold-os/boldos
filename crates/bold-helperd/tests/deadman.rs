//! The dead-man of a `lockout_risk` change, end to end: a real helperd in a temp directory, the fixture
//! modules in `tests/fixtures/lockout` (they write only under the temp state directory) and a fake
//! launchctl that only records its argv. No test runs the real launchctl, sh job or module.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bd{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A launchctl that appends its argv to `<root>/launchctl.log` and exits with `<root>/launchctl.exit` (0).
fn fake_launchctl(root: &Path) -> PathBuf {
    let p = root.join("fake-launchctl");
    let text = format!(
        "#!/bin/sh\necho \"$*\" >> '{0}/launchctl.log'\nexit \"$(cat '{0}/launchctl.exit' 2>/dev/null || echo 0)\"\n",
        root.display()
    );
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn config(root: &Path) -> Config {
    config_in(root, "lockout")
}

fn config_in(root: &Path, fixtures: &str) -> Config {
    let modules = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixtures);
    let mut cfg = Config::under(root, &modules);
    cfg.test_mode = true;
    cfg.script_timeout = Duration::from_secs(20);
    cfg.launchctl = fake_launchctl(root);
    cfg
}

struct Rig {
    root: PathBuf,
    server: Option<Server>,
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
    fn start_root_row() -> Rig {
        let root = temp_root();
        let server = Server::start(config_in(&root, "rootrow"))
            .unwrap()
            .reconciled();
        Rig {
            root,
            server: Some(server),
        }
    }
    fn restart(&mut self) {
        self.server.take().unwrap().stop();
        self.server = Some(Server::start(config(&self.root)).unwrap().reconciled());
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
            id: format!("d{}", N.fetch_add(1, Ordering::SeqCst)),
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
    fn owner(&self, verb: &str, args: Value) -> Response {
        self.call(Class::Owner, verb, args)
    }
    fn repair(&self, module: &str) -> Response {
        self.owner("module.repair", obj(vec![("module", s(module))]))
    }
    fn fake(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.state().join("fake").join(name)).ok()
    }
    fn launchctl_log(&self) -> String {
        std::fs::read_to_string(self.root.join("launchctl.log")).unwrap_or_default()
    }
    fn plist(&self) -> PathBuf {
        self.root.join("LaunchDaemons/co.boldos.deadman.plist")
    }
    fn dm(&self, txn: &str) -> PathBuf {
        self.state().join("deadman").join(txn)
    }
    fn journal(&self, txn: &str) -> Vec<Value> {
        let file = std::fs::read_dir(self.state().join("journal"))
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().contains(txn))
            .expect("journal file")
            .path();
        std::fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|l| json::parse(l).unwrap())
            .collect()
    }
    fn steps(&self, txn: &str) -> Vec<(String, String)> {
        self.journal(txn)
            .iter()
            .map(|v| (v.str_of("step").unwrap(), v.str_of("state").unwrap()))
            .collect()
    }
    fn last_step(&self, txn: &str) -> (String, String) {
        self.steps(txn).last().cloned().unwrap()
    }
    fn event_ids(&self, txn: &str) -> Vec<String> {
        let dir = self.state().join("events/helperd");
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .flat_map(|f| {
                std::fs::read_to_string(f.path())
                    .unwrap()
                    .lines()
                    .map(|l| json::parse(l).unwrap())
                    .collect::<Vec<_>>()
            })
            .filter(|e| e.str_of("txn").as_deref() == Some(txn))
            .filter_map(|e| e.str_of("id"))
            .collect()
    }
    fn lock(&self) -> Value {
        self.owner("status", obj(vec![]))
            .envelope
            .data
            .unwrap()
            .get("lock")
            .cloned()
            .unwrap()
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

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 2026-12-14 review: a confirm whose receipt cannot be written keeps the snapshot and says so (it removed the
/// snapshot first and only logged the failed receipt, so uninstall could not find the module).
#[test]
fn a_confirm_whose_receipt_cannot_be_written_keeps_the_snapshot_and_reports() {
    let rig = Rig::start();
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let snap = rig.state().join("snapshots").join(&txn);
    assert!(snap.is_dir(), "an armed change keeps its snapshot");
    let receipts = rig.state().join("receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(c.exit, ExitCode::Internal);
    let err = c.envelope.error.unwrap_or_default();
    assert!(
        err.contains("receipt for remote") && err.contains("snapshot stays"),
        "{err}"
    );
    assert!(snap.is_dir(), "the snapshot stays");
    assert!(!receipts.join("module-remote.json").exists());
    assert_eq!(rig.lock(), Value::Null, "the lock is free");

    // Negative control: a confirm with a writable receipts directory removes the snapshot.
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(c.exit, ExitCode::Ok, "{:?}", c.envelope.error);
    assert!(!rig.state().join("snapshots").join(&txn).exists());
    assert!(receipts.join("module-remote.json").is_file());
}

/// Review r2, finding 3 / Astra #15: a confirm whose receipt failed closed the journal, and nothing ever wrote the
/// receipt ("helperd finishes it at start" was not true). Now the receipts are owed in `receipts-owed/`, verify is red,
/// and the next start writes them and drops the snapshot.
#[test]
fn a_confirm_whose_receipt_fails_owes_it_and_the_next_start_writes_it() {
    let mut rig = Rig::start();
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let receipts = rig.state().join("receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(c.exit, ExitCode::Internal);
    let owed = rig.state().join(format!("receipts-owed/{txn}.json"));
    assert!(owed.is_file(), "the receipts are owed");
    let lines = bold_helperd::txn::verify_lines(&config(&rig.root));
    assert!(
        lines
            .iter()
            .any(|l| l.check == "receipts-owed" && !l.ok && l.got == txn),
        "{lines:?}"
    );
    // the owner sees it: the verify verb carries the same red line
    let v = rig.owner("verify", obj(vec![])).envelope.checks;
    assert!(
        v.iter()
            .any(|l| l.check == "receipts-owed" && !l.ok && l.got == txn),
        "{v:?}"
    );
    rig.restart();
    assert!(
        receipts.join("module-remote.json").is_file(),
        "written at start"
    );
    assert!(!owed.exists());
    assert!(!rig.state().join("snapshots").join(&txn).exists());
    assert!(bold_helperd::txn::verify_lines(&config(&rig.root)).is_empty());
    // Negative control: a confirm that writes its receipt owes nothing.
    let r = rig.repair("remote");
    let txn2 = txn_of(&r);
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn2))]));
    assert_eq!(c.exit, ExitCode::Ok, "{:?}", c.envelope.error);
    assert!(!rig
        .state()
        .join(format!("receipts-owed/{txn2}.json"))
        .exists());
}

/// Review r3, O-R7 / Astra #19: an owed receipt replayed after a newer change of the same module rewrote that newer
/// receipt with the older txn, and took `last_seq + 1`, after the newer change. Now the confirm reserves its `seq` in
/// the marker, later changes number after it, and the replay leaves a newer receipt alone.
#[test]
fn an_owed_receipt_keeps_its_seq_and_never_replaces_a_newer_receipt() {
    let rig = Rig::start();
    let receipt = rig.state().join("receipts/module-remote.json");
    let read = || json::parse(&std::fs::read_to_string(&receipt).unwrap()).unwrap();
    let receipts = rig.state().join("receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    // A: confirmed, receipt owed.
    let a = txn_of(&rig.repair("remote"));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&a))]));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(c.exit, ExitCode::Internal);
    let owed = rig.state().join(format!("receipts-owed/{a}.json"));
    let marker = json::parse(&std::fs::read_to_string(&owed).unwrap()).unwrap();
    let reserved = marker.get("seqs").and_then(|v| v.as_arr()).map(|a| a.len());
    assert_eq!(reserved, Some(1), "the marker reserves the seq: {marker:?}");
    // B: a newer change of the same module, confirmed; its confirm then settles A.
    let b = txn_of(&rig.repair("remote"));
    let c = rig.owner("confirm", obj(vec![("txn", s(&b))]));
    assert_eq!(c.exit, ExitCode::Ok, "{:?}", c.envelope.error);
    let r = read();
    assert_eq!(
        r.str_of("txn").as_deref(),
        Some(b.as_str()),
        "B's receipt stands: {r:?}"
    );
    assert_eq!(
        r.get("seq").and_then(Value::as_i64),
        Some(2),
        "B numbers after A's reserved 1"
    );
    assert!(!owed.exists(), "A is settled (nothing left to write)");

    // Negative control: with no newer change, the replay writes A's receipt with its reserved seq.
    let a2 = txn_of(&rig.repair("remote"));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&a2))]));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(c.exit, ExitCode::Internal);
    let mut rig = rig;
    rig.restart();
    let r = read();
    assert_eq!(r.str_of("txn").as_deref(), Some(a2.as_str()));
    assert_eq!(r.get("seq").and_then(Value::as_i64), Some(3));
}

/// Review r3, O-B1 / Astra #22: a confirm whose owed marker cannot be written returned before it removed the job and
/// freed the lock, so the dead-man stayed loaded and every later change was refused until helperd restarted, while
/// the reply promised "the next start or commit". Now every exit removes the job and frees the lock, the snapshot
/// and `arm.json` stay, the reply says how it is finished, and a second confirm finishes it.
#[test]
fn a_confirm_whose_owed_marker_cannot_be_written_frees_the_lock_and_can_be_finished() {
    let mut rig = Rig::start();
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let owed_dir = rig.state().join("receipts-owed");
    std::fs::create_dir_all(&owed_dir).unwrap();
    std::fs::set_permissions(&owed_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(c.exit, ExitCode::Internal);
    assert_eq!(rig.lock(), Value::Null, "the lock is free");
    let err = c.envelope.error.unwrap_or_default();
    assert!(
        err.contains("cannot record the receipts as owed")
            && err.contains("next start")
            && err.contains(&format!("boldos confirm {txn}"))
            && !err.contains("or commit"),
        "{err}"
    );
    assert!(!rig.plist().exists(), "the job is removed");
    assert!(rig
        .launchctl_log()
        .contains("bootout system/co.boldos.deadman"));
    assert!(
        rig.state().join("snapshots").join(&txn).is_dir(),
        "the snapshot stays"
    );
    assert!(rig.dm(&txn).join("arm.json").is_file());
    // A later change is not refused by a stranded lock.
    let other = rig.repair("remote");
    assert_eq!(other.exit, ExitCode::Ok, "{:?}", other.envelope.error);
    std::fs::set_permissions(&owed_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let newer = txn_of(&other);
    let c3 = rig.owner("confirm", obj(vec![("txn", s(&newer))]));
    assert_eq!(c3.exit, ExitCode::Ok, "{:?}", c3.envelope.error);
    // The watcher does not fire over a confirmed change.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(rig.fake("remote").as_deref(), Some("key"));
    // A second confirm, with room again, finishes it.
    std::fs::set_permissions(&owed_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let c2 = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(c2.exit, ExitCode::Ok, "{:?}", c2.envelope.error);
    assert_eq!(rig.last_step(&txn), ("confirm".into(), "ok".into()));
    // Review r4, Astra #19: the file existed either way; its owner is what counts. The older change's replay had no
    // reservation (its marker was never written), took a `seq` above the newer receipt's and replaced it.
    let rec = json::parse(
        &std::fs::read_to_string(rig.state().join("receipts/module-remote.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rec.str_of("txn").as_deref(),
        Some(newer.as_str()),
        "the newer change's receipt stands: {rec:?}"
    );
    assert!(!rig.dm(&txn).exists());
    assert_eq!(rig.lock(), Value::Null);

    // The next start finishes one too (negative control for the retry: the restart path, untouched).
    let r = rig.repair("remote");
    let txn2 = txn_of(&r);
    std::fs::set_permissions(&owed_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn2))]));
    assert_eq!(c.exit, ExitCode::Internal);
    std::fs::set_permissions(&owed_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    rig.restart();
    assert_eq!(rig.last_step(&txn2), ("confirm".into(), "ok".into()));
    assert_eq!(
        rig.fake("remote").as_deref(),
        Some("key"),
        "kept, not restored"
    );
    assert!(!rig.dm(&txn2).exists());
}

/// Review r1 #7 (rest): a recorded module with no manifest at confirm time was dropped by a filter: the other
/// receipts were written, the snapshot deleted and the confirm answered ok. Now its receipt is owed and the snapshot
/// stays.
#[test]
fn a_confirm_with_a_missing_manifest_owes_the_receipt_and_keeps_the_snapshot() {
    let rig = Rig::start();
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let arm = rig.dm(&txn).join("arm.json");
    let mut v = json::parse(&std::fs::read_to_string(&arm).unwrap()).unwrap();
    v.set("modules", json::arr(vec![s("remote"), s("ghost")]));
    std::fs::write(&arm, json::to_string(&v)).unwrap();
    let c = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(c.exit, ExitCode::Internal, "{:?}", c.envelope.error);
    assert!(c
        .envelope
        .error
        .unwrap_or_default()
        .contains("no manifest for ghost"));
    assert!(
        rig.state().join("snapshots").join(&txn).is_dir(),
        "the snapshot stays"
    );
    assert!(rig
        .state()
        .join(format!("receipts-owed/{txn}.json"))
        .is_file());
}

#[test]
fn an_armed_change_waits_for_confirm_from_the_class_that_started_it() {
    let rig = Rig::start();
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    let data = r.envelope.data.clone().unwrap();
    assert_eq!(data.str_of("outcome").as_deref(), Some("awaiting_confirm"));
    assert_eq!(
        data.get("deadman").unwrap().num_of("seconds"),
        Some(300.0),
        "the default window"
    );
    assert_eq!(r.envelope.next, [format!("boldos confirm {txn}")]);
    assert_eq!(rig.fake("remote").as_deref(), Some("key"));
    // Armed before the first side effect, and the job is loaded from a plist that runs the script.
    let steps = rig.steps(&txn);
    let pos = |st: (&str, &str)| {
        steps
            .iter()
            .position(|(a, b)| a == st.0 && b == st.1)
            .unwrap()
    };
    assert!(pos(("deadman", "begin")) < pos(("deadman", "ok")));
    assert!(pos(("deadman", "ok")) < pos(("apply", "begin")));
    assert_eq!(rig.last_step(&txn), ("commit".into(), "ok".into()));
    let plist = std::fs::read_to_string(rig.plist()).unwrap();
    assert!(plist.contains(&format!("deadman/{txn}/fire.sh")));
    assert!(rig
        .launchctl_log()
        .contains(&format!("bootstrap system {}", rig.plist().display())));
    // The change holds the lock: another change waits.
    assert_eq!(rig.lock().str_of("txn").as_deref(), Some(txn.as_str()));
    assert_eq!(rig.repair("remote").exit, ExitCode::StateConflict);
    // Another class may not keep it.
    let web = rig.call(Class::Web, "confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(web.exit, ExitCode::RefusedByPolicy);
    // The starting class confirms: disarmed, journal closed, receipts written, lock free.
    let ok = rig.owner("confirm", obj(vec![("txn", s(&txn))]));
    assert_eq!(ok.exit, ExitCode::Ok, "{:?}", ok.envelope.error);
    assert_eq!(rig.last_step(&txn), ("confirm".into(), "ok".into()));
    assert!(!rig.plist().exists());
    assert!(rig
        .launchctl_log()
        .contains("bootout system/co.boldos.deadman"));
    assert!(!rig.dm(&txn).exists());
    assert!(rig.state().join("receipts/module-remote.json").is_file());
    assert_eq!(rig.lock(), Value::Null);
    assert_eq!(rig.fake("remote").as_deref(), Some("key"), "kept");
    assert_eq!(
        rig.owner("confirm", obj(vec![("txn", s(&txn))])).exit,
        ExitCode::StateConflict,
        "a confirm is spent"
    );
    let ids = rig.event_ids(&txn);
    assert!(ids.iter().any(|i| i == "txn.deadman.arm"));
    assert!(ids.iter().any(|i| i == "txn.deadman.confirm"));
}

/// The root registry (`root.json`) is rebuilt after a confirm (the commit path returned before it) and after a
/// rollback (the module's fragment is gone again), as the main registry's is. Without the `regen_fragments` calls
/// the first stays empty and the second keeps its stale row.
#[test]
fn the_root_registry_is_rebuilt_after_a_confirm_and_after_a_rollback() {
    let rig = Rig::start_root_row();
    let root_json =
        || std::fs::read_to_string(rig.state().join("registry/root.json")).unwrap_or_default();
    let r = rig.repair("rootrow");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let txn = txn_of(&r);
    assert!(!root_json().contains("rootrow"), "not before the confirm");
    assert_eq!(
        rig.owner("confirm", obj(vec![("txn", s(&txn))])).exit,
        ExitCode::Ok
    );
    assert!(
        root_json().contains("\"id\":\"rootrow\""),
        "after the confirm: {}",
        root_json()
    );
    // The next change fails its verify: its rollback takes the fragment out, and root.json follows.
    std::fs::write(rig.state().join("fake/rootrow.red"), "").unwrap();
    let r = rig.repair("rootrow");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    assert!(!rig.state().join("registry/root.d/rootrow.json").exists());
    assert!(
        !root_json().contains("rootrow"),
        "after the rollback: {}",
        root_json()
    );
}

#[test]
fn no_confirm_by_the_deadline_restores_the_snapshot_and_never_removes() {
    let rig = Rig::start();
    let r = rig.owner(
        "module.repair",
        obj(vec![("module", s("remote")), ("deadline", json::n(30))]),
    );
    assert_eq!(r.exit, ExitCode::Ok);
    let txn = txn_of(&r);
    // Move the deadline into the past: the watcher fires within a tick.
    let arm = rig.dm(&txn).join("arm.json");
    let text = std::fs::read_to_string(&arm).unwrap();
    let mut v = json::parse(&text).unwrap();
    v.set("deadline_ms", json::n(1.0));
    std::fs::write(&arm, json::to_string(&v)).unwrap();
    wait_until("the fire", || rig.last_step(&txn).0 == "rolled_back");
    // `rolled_back` is written inside the rollback; the fire event, the cleanup and the lock release
    // come after it. The release is the last step of the fire, so wait for it before reading those.
    wait_until("the fire to finish and free the lock", || {
        rig.lock() == Value::Null
    });
    assert_eq!(rig.last_step(&txn), ("rolled_back".into(), "ok".into()));
    assert_eq!(
        rig.fake("remote").as_deref(),
        Some("on"),
        "back to the snapshot"
    );
    assert!(rig.fake("remote.removed").is_none(), "remove never ran");
    let fire = rig
        .journal(&txn)
        .into_iter()
        .find(|j| {
            j.str_of("step").as_deref() == Some("deadman")
                && j.str_of("state").as_deref() == Some("fire")
        })
        .unwrap();
    let d = fire.get("detail").unwrap();
    assert_eq!(d.str_of("reason").as_deref(), Some("deadline"));
    assert_eq!(d.str_of("by").as_deref(), Some("helperd"));
    assert!(!rig.plist().exists());
    assert!(rig.event_ids(&txn).iter().any(|i| i == "txn.deadman.fire"));
    assert_eq!(rig.lock(), Value::Null, "the fire frees the lock");
    assert_eq!(
        rig.owner("confirm", obj(vec![("txn", s(&txn))])).exit,
        ExitCode::StateConflict,
        "too late"
    );
    let last = rig
        .owner("status", obj(vec![]))
        .envelope
        .data
        .unwrap()
        .get("last_change")
        .cloned()
        .unwrap();
    assert_eq!(last.str_of("last_result").as_deref(), Some("restored"));
}

#[test]
fn a_missing_or_failed_arm_refuses_the_change() {
    let rig = Rig::start();
    std::fs::write(rig.root.join("launchctl.exit"), "5").unwrap();
    let r = rig.repair("remote");
    assert_eq!(r.exit, ExitCode::Internal);
    assert!(r
        .envelope
        .error
        .clone()
        .unwrap()
        .contains("nothing changed"));
    assert_eq!(rig.fake("remote"), None, "apply never ran");
    let txn = txn_of(&r);
    assert_eq!(rig.last_step(&txn), ("rolled_back".into(), "ok".into()));
    assert!(!rig.plist().exists() && !rig.dm(&txn).exists());
    assert_eq!(rig.lock(), Value::Null);
    std::fs::remove_file(rig.root.join("launchctl.exit")).unwrap();
    // A lockout module with no restore cannot be put back by the dead-man: refused by policy.
    let r = rig.repair("norestore");
    assert_eq!(r.exit, ExitCode::RefusedByPolicy);
    assert_eq!(rig.fake("norestore"), None);
}

#[test]
fn a_restart_inside_the_window_restores_at_start() {
    let mut rig = Rig::start();
    let txn = txn_of(&rig.repair("remote"));
    assert_eq!(rig.fake("remote").as_deref(), Some("key"));
    rig.restart();
    assert_eq!(rig.fake("remote").as_deref(), Some("on"));
    assert_eq!(rig.last_step(&txn), ("rolled_back".into(), "ok".into()));
    let fire = rig
        .journal(&txn)
        .into_iter()
        .find(|j| j.str_of("state").as_deref() == Some("fire"))
        .unwrap();
    assert_eq!(
        fire.get("detail").unwrap().str_of("reason").as_deref(),
        Some("start")
    );
    assert!(!rig.plist().exists());
    assert_eq!(rig.lock(), Value::Null);
}

#[test]
fn the_sh_script_fires_without_helperd_and_helperd_finishes_at_start() {
    let mut rig = Rig::start();
    let txn = txn_of(&rig.repair("remote"));
    // helperd is gone (stopped, not recovered), and the deadline passed.
    rig.server.take().unwrap().stop();
    let dir = rig.dm(&txn);
    std::fs::write(dir.join("deadline"), "0\n").unwrap();
    let st = std::process::Command::new("/bin/sh")
        .arg(dir.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        rig.fake("remote").as_deref(),
        Some("on"),
        "the script restored"
    );
    assert!(rig.fake("remote.removed").is_none());
    assert_eq!(
        std::fs::read_to_string(dir.join("claimed/by"))
            .unwrap()
            .trim(),
        "deadman"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("script-outcome"))
            .unwrap()
            .trim(),
        "restored"
    );
    assert!(!rig.plist().exists(), "the script removed its plist");
    assert!(rig
        .launchctl_log()
        .ends_with("bootout system/co.boldos.deadman\n"));
    // A second run (launchd at the next boot, say) finds the claim and does nothing.
    std::fs::write(rig.state().join("fake/remote"), "x").unwrap();
    let st = std::process::Command::new("/bin/sh")
        .arg(dir.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(rig.fake("remote").as_deref(), Some("x"));
    std::fs::write(rig.state().join("fake/remote"), "on").unwrap();
    // helperd comes back: it sees the script's claim, verifies against the snapshot and closes the journal.
    rig.server = Some(Server::start(config(&rig.root)).unwrap().reconciled());
    assert_eq!(rig.last_step(&txn), ("rolled_back".into(), "ok".into()));
    let fire = rig
        .journal(&txn)
        .into_iter()
        .find(|j| j.str_of("state").as_deref() == Some("fire"))
        .unwrap();
    let d = fire.get("detail").unwrap();
    assert_eq!(d.str_of("by").as_deref(), Some("deadman"));
    assert_eq!(d.str_of("script_outcome").as_deref(), Some("restored"));
    assert!(!dir.exists());
}

/// With no room for file data (a file size limit of 0 stands in for a full disk) the script still names itself as the
/// holder of the claim, so helperd knows whom to wait for and takes the change back.
#[test]
fn the_sh_script_names_its_claim_when_no_file_can_grow() {
    let mut rig = Rig::start();
    let txn = txn_of(&rig.repair("remote"));
    rig.server.take().unwrap().stop();
    let dir = rig.dm(&txn);
    std::fs::write(dir.join("deadline"), "0\n").unwrap();
    let st = std::process::Command::new("/bin/sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec /bin/sh \"$1\"", "sh"])
        .arg(dir.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert!(
        !dir.join("script-outcome").exists(),
        "the control: no file grew"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("claimed/by")).unwrap(),
        "deadman\n"
    );
}

#[test]
fn the_sh_script_kills_a_restore_that_hangs_and_ends_partial() {
    let root = temp_root();
    let mut cfg = config(&root);
    cfg.script_timeout = Duration::from_secs(2);
    let server = Server::start(cfg).unwrap().reconciled();
    let mut rig = Rig {
        root,
        server: Some(server),
    };
    let txn = txn_of(&rig.repair("remote"));
    // helperd is gone, the deadline passed, and the module's restore never returns.
    rig.server.take().unwrap().stop();
    std::fs::write(rig.state().join("fake/restore-hang"), "1").unwrap();
    let dir = rig.dm(&txn);
    std::fs::write(dir.join("deadline"), "0\n").unwrap();
    let t0 = std::time::Instant::now();
    let st = std::process::Command::new("/bin/sh")
        .arg(dir.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "the script waited on the hung restore for {:?}",
        t0.elapsed()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("script-outcome"))
            .unwrap()
            .trim(),
        "partial"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("script-result"))
            .unwrap()
            .trim(),
        "remote 124"
    );
    assert!(std::fs::read_to_string(dir.join("fire.log"))
        .unwrap()
        .contains("killing it"));
    assert!(
        !rig.plist().exists(),
        "a timed-out restore still ends the job"
    );
}

#[test]
fn a_fire_that_cannot_restore_is_partial_and_degraded() {
    let mut rig = Rig::start();
    let txn = txn_of(&rig.repair("remote"));
    std::fs::write(rig.state().join("fake/restore-broken"), "1").unwrap();
    rig.restart();
    assert_eq!(rig.last_step(&txn), ("rolled_back".into(), "fail".into()));
    assert_eq!(rig.fake("remote").as_deref(), Some("key"));
    assert!(rig.fake("remote.removed").is_none(), "still never remove");
    let last = rig
        .owner("status", obj(vec![]))
        .envelope
        .data
        .unwrap()
        .get("last_change")
        .cloned()
        .unwrap();
    assert_eq!(last.str_of("last_result").as_deref(), Some("degraded"));
}

// ── an approval and the change lock (2026-12-22) ───────────────────────────────────────────────

/// The `lockout` fixtures and the Tier 2 module `disruptive`, so a waiting `remote` change can hold the change lock while
/// a call that needs an approval comes.
fn start_with_disruptive() -> Rig {
    let root = temp_root();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    // `remote` reads `../../modules/lib`, `disruptive` reads `../lib`.
    let modules = root.join("fx/modules");
    std::fs::create_dir_all(&modules).unwrap();
    for m in ["modules/lib", "lockout/remote", "modules/disruptive"] {
        let st = std::process::Command::new("/bin/cp")
            .arg("-R")
            .arg(fixtures.join(m))
            .arg(&modules)
            .status()
            .unwrap();
        assert!(st.success());
    }
    let mut cfg = Config::under(&root, &modules);
    cfg.test_mode = true;
    cfg.script_timeout = Duration::from_secs(20);
    cfg.launchctl = fake_launchctl(&root);
    let server = Some(Server::start(cfg).unwrap().reconciled());
    Rig { root, server }
}

fn approval_file(rig: &Rig, id: &str) -> Value {
    let p = rig.state().join("approvals").join(format!("{id}.json"));
    json::parse(&std::fs::read_to_string(p).unwrap()).unwrap()
}

/// `module.repair disruptive` up to an approved approval: its id.
fn approved_disruptive(rig: &Rig) -> String {
    let first = rig.repair("disruptive");
    assert_eq!(first.exit, ExitCode::NeedsHuman, "{:?}", first.envelope);
    let id = first.envelope.data.unwrap().str_of("approval").unwrap();
    // As the person: root on a terminal.
    let uid = std::fs::metadata(rig.state()).unwrap().uid();
    std::fs::write(rig.state().join("test-uid-map"), format!("{uid} root\n")).unwrap();
    let req = Request {
        id: format!("d{}", N.fetch_add(1, Ordering::SeqCst)),
        verb: "approval.ok".to_string(),
        args: obj(vec![("approval", s(&id))]),
        plan: None,
        caller: bold_proto::Caller::Cli,
        tty: true,
        passphrase: None,
        delegate: None,
    };
    let ok = client::call(&rig.server.as_ref().unwrap().socket(), &req).unwrap();
    assert_eq!(ok.exit, ExitCode::Ok, "{:?}", ok.envelope.error);
    id
}

/// Before 2026-12-22 the approval was spent before the call tried the change lock: a refused call did nothing, and the
/// person had to approve again. Now that call gives it back, as it was, and it still buys one change only.
#[test]
fn a_call_that_the_change_lock_refuses_keeps_its_approval() {
    let rig = start_with_disruptive();
    let held = txn_of(&rig.repair("remote"));
    let id = approved_disruptive(&rig);
    let before = approval_file(&rig, &id);

    let refused = rig.repair("disruptive");
    assert_eq!(
        refused.exit,
        ExitCode::StateConflict,
        "{:?}",
        refused.envelope
    );
    assert_eq!(rig.fake("disruptive"), None, "nothing ran");
    assert_eq!(
        approval_file(&rig, &id),
        before,
        "the same approval, with the same expiry"
    );

    let ok = rig.owner("confirm", obj(vec![("txn", s(&held))]));
    assert_eq!(ok.exit, ExitCode::Ok, "{:?}", ok.envelope.error);
    let ran = rig.repair("disruptive");
    assert_eq!(ran.exit, ExitCode::Ok, "{:?}", ran.envelope);
    assert_eq!(
        approval_file(&rig, &id).str_of("state").as_deref(),
        Some("used")
    );
    assert_eq!(
        rig.repair("disruptive").exit,
        ExitCode::NeedsHuman,
        "one approval, one change"
    );
}

/// Two calls at the same moment with one approval: one change at most. Finding the approval and writing `used` were two
/// steps before 2026-12-22, so both calls could find it.
#[test]
fn two_calls_at_once_cannot_both_use_one_approval() {
    let rig = start_with_disruptive();
    for round in 0..20 {
        let id = approved_disruptive(&rig);
        // The caller's class is set once, for all the calls.
        let uid = std::fs::metadata(rig.state()).unwrap().uid();
        std::fs::write(rig.state().join("test-uid-map"), format!("{uid} owner\n")).unwrap();
        let sock = rig.server.as_ref().unwrap().socket();
        let go = std::sync::Barrier::new(4);
        let answers: Vec<_> = std::thread::scope(|sc| {
            let calls: Vec<_> = (0..4)
                .map(|_| {
                    sc.spawn(|| {
                        let req = Request {
                            id: format!("d{}", N.fetch_add(1, Ordering::SeqCst)),
                            verb: "module.repair".to_string(),
                            args: obj(vec![("module", s("disruptive"))]),
                            plan: None,
                            caller: bold_proto::Caller::Cli,
                            tty: false,
                            passphrase: None,
                            delegate: None,
                        };
                        go.wait();
                        client::call(&sock, &req).unwrap()
                    })
                })
                .collect();
            calls.into_iter().map(|c| c.join().unwrap()).collect()
        });
        let exits: Vec<ExitCode> = answers.iter().map(|a| a.exit).collect();
        // What a call that neither changed nor asked said (seen once: one Internal, under load).
        let said: Vec<_> = answers
            .iter()
            .filter_map(|a| a.envelope.error.as_ref())
            .collect();
        // One change, and every other call had no approval to use.
        let count = |x: ExitCode| exits.iter().filter(|e| **e == x).count();
        assert_eq!(count(ExitCode::Ok), 1, "round {round}: {exits:?} {said:?}");
        assert_eq!(
            count(ExitCode::NeedsHuman),
            3,
            "round {round}: {exits:?} {said:?}"
        );
        assert_eq!(
            approval_file(&rig, &id).str_of("state").as_deref(),
            Some("used")
        );
    }
}

// ── the start reconcile and a held change lock (2026-12-22) ─────────────────────────────────────

/// A config whose release ships the lifeboat on a box with no plist for it, so the start reconcile has work. The shell
/// writes `<root>/rendered` when the reconcile asks it for the plist, and runs everything else.
fn config_with_lifeboat(root: &Path) -> Config {
    let rel = root.join("BoldOS/releases/1.0.0");
    for d in ["bin", "libexec"] {
        std::fs::create_dir_all(rel.join(d)).unwrap();
    }
    std::fs::write(rel.join("bin/bold-lifeboat"), "").unwrap();
    std::fs::write(rel.join("libexec/plists.sh"), "render_lifeboat() {\n").unwrap();
    let _ = std::os::unix::fs::symlink("releases/1.0.0", root.join("BoldOS/current"));
    let sh = root.join("fake-sh");
    std::fs::write(
        &sh,
        format!(
            "#!/bin/sh\ncase \"$2\" in *render_*) : > '{}/rendered'; exit 1;; esac\nexec /bin/sh \"$@\"\n",
            root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = config(root);
    cfg.boldos_root = root.join("BoldOS");
    cfg.sh = sh;
    (cfg.owner_uid, cfg.web_uid, cfg.ctl_gid) = (Some(501), Some(901), Some(302));
    (cfg.svc_uid, cfg.svc_gid) = (Some(900), Some(900));
    cfg
}

/// The context of a helperd whose start reconcile has work, with no server: the test takes the change lock itself, before
/// `update::start`. A real holder is a caller that is quicker than the reconcile's thread.
fn ctx_with_lifeboat(tweak: impl FnOnce(&mut Config)) -> (Rig, std::sync::Arc<bold_helperd::Ctx>) {
    let mut rig = Rig::start();
    rig.server.take().unwrap().stop();
    let mut cfg = config_with_lifeboat(&rig.root);
    tweak(&mut cfg);
    let ctx = bold_helperd::Ctx::open(cfg).unwrap();
    (rig, std::sync::Arc::new(ctx))
}

/// Another caller has the lock when the start reconcile tries it: the reconcile waits and then does its work. Before
/// 2026-12-22 it tried once, and a missing lifeboat stayed missing until the next start, with no event.
#[test]
fn the_start_reconcile_waits_for_a_change_that_holds_the_lock() {
    let (rig, ctx) = ctx_with_lifeboat(|_| {});
    let rendered = rig.root.join("rendered");
    let held = ctx.try_lock("t-other", "app.install").unwrap();
    let reconcile = bold_helperd::update::start(&ctx, bold_helperd::dispatch::handle_auto).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!rendered.exists(), "the reconcile ran beside a change");
    drop(held);
    reconcile.join().unwrap();
    assert!(rendered.exists(), "the reconcile ended without its work");
}

/// It waits only so long, and then it says so.
#[test]
fn a_start_reconcile_that_gives_up_says_so() {
    let (rig, ctx) = ctx_with_lifeboat(|cfg| cfg.reconcile_wait = Duration::from_millis(100));
    let _held = ctx.try_lock("t-other", "app.install").unwrap();
    let reconcile = bold_helperd::update::start(&ctx, bold_helperd::dispatch::handle_auto).unwrap();
    reconcile.join().unwrap();
    assert!(!rig.root.join("rendered").exists());
    let said = std::fs::read_dir(rig.state().join("events/helperd"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .flat_map(|t| t.lines().map(String::from).collect::<Vec<_>>())
        .any(|l| l.contains("\"result\":\"gave_up\"") && l.contains("t-other"));
    assert!(said, "no give-up event");
}
