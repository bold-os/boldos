//! `setup.apply` hands the answers (`name`, `filevault`) to the modules of the same name, and a `verify_only`
//! module is left to the person. A real server in a temp directory, test mode, fixture modules under
//! `tests/fixtures/answers*` that write only under the temp state directory.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Option<Server>,
}

impl Rig {
    fn start(fixture: &str) -> Rig {
        Rig::start_with(fixture, |_, _| {})
    }

    fn start_with(fixture: &str, tweak: impl FnOnce(&mut Config, &Path)) -> Rig {
        // A short name: a Unix socket path holds at most 104 bytes.
        let root = std::env::temp_dir().join(format!(
            "bs{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let modules = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture);
        let mut cfg = Config::under(&root, &modules);
        cfg.test_mode = true;
        cfg.script_timeout = std::time::Duration::from_secs(20);
        tweak(&mut cfg, &root);
        let server = Some(Server::start(cfg).unwrap().reconciled());
        Rig { root, server }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn call(&self, verb: &str, args: Value) -> Response {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {}\n", Class::Root.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("t{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: true,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req)
            .unwrap_or_else(|e| panic!("{verb}: {e:?}"))
    }

    fn setup(&self, filevault: &str, name: Option<&str>) -> Response {
        let mut a = obj(vec![("preset", s("server")), ("filevault", s(filevault))]);
        if let Some(n) = name {
            a.set("name", s(n));
        }
        self.call("setup.apply", a)
    }

    fn fake(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.state().join("fake").join(name)).ok()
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

#[test]
fn the_answers_reach_the_name_and_filevault_modules() {
    let rig = Rig::start("answers");
    let r = rig.setup("keep", Some("lab"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    // Both modules were green before the answers: they ran because the answers named them.
    assert_eq!(rig.fake("name").as_deref(), Some("lab"));
    assert_eq!(rig.fake("filevault").as_deref(), Some("keep"));
    assert_eq!(
        rig.fake("name.argv").unwrap().trim(),
        "--preset server --name lab"
    );
    assert_eq!(
        rig.fake("filevault.argv").unwrap().trim(),
        "--preset server --filevault keep"
    );
    let d = std::fs::read_to_string(rig.state().join("decisions.json")).unwrap();
    assert!(d.contains(r#""name":"lab""#) && d.contains(r#""filevault":"keep""#));
}

/// A Mac that cannot run a service (0.1.91 on macOS 26: `s6-supervise` died at once) gets no setup that ends well: exit
/// 2, the reason, nothing applied. The same for a supervisor that does not answer. Control: with both, setup commits.
#[test]
fn setup_fails_when_no_service_can_start() {
    let script = |path: &Path, body: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let mut s6 = PathBuf::new();
    let rig = Rig::start_with("answers", |cfg, root| {
        s6 = cfg.boldos_root.join("current/libexec/s6/bin/s6-supervise");
        cfg.launchctl = root.join("fake-launchctl");
        script(
            &cfg.launchctl,
            "printf 'system/x = {\\n\\tstate = running\\n\\tpid = 4321\\n}\\n'",
        );
        cfg.sup_exe = root.join("fake-sup");
        // The root tree's supervisor answers only while `<root>/rootsup` is there.
        script(
            &cfg.sup_exe,
            &format!(
                "case \"$*\" in *'--tree root '*) [ -e '{}/rootsup' ] || exit 1;; esac\necho '{{\"children\":[]}}'",
                root.display()
            ),
        );
        cfg.sup_judge = true;
        cfg.svc_settle = std::time::Duration::from_secs(1);
    });
    let refused = |want: &str| {
        let r = rig.setup("keep", Some("lab"));
        assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
        let why = r.envelope.error.unwrap_or_default();
        assert!(why.contains(want), "{why}");
        assert_eq!(rig.fake("name"), None, "nothing is applied");
        assert!(!rig.state().join("decisions.json").exists());
    };
    script(&s6, "kill -ABRT $$");
    refused("s6-supervise does not run");
    script(&s6, "exit 100");
    refused("co.boldos.rootsupd does not answer");
    std::fs::write(rig.root.join("rootsup"), "").unwrap();
    let r = rig.setup("keep", Some("lab"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

/// The answer about automatic updates is the owner's preference `update.auto`; a setup without it changes nothing.
#[test]
fn the_answer_about_updates_is_recorded() {
    let rig = Rig::start("answers");
    let auto = || {
        let p = bold_helperd::prefs::spec("update.auto").unwrap();
        bold_helperd::prefs::value(&bold_helperd::prefs::read(&rig.state()), &p)
    };
    let args = obj(vec![
        ("preset", s("server")),
        ("filevault", s("keep")),
        ("update_auto", s("apply")),
    ]);
    let r = rig.call("setup.apply", args);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(auto(), "apply");
    assert_eq!(rig.setup("keep", None).exit, ExitCode::Ok);
    assert_eq!(auto(), "apply", "no answer, no change");
}

#[test]
fn no_name_in_the_answers_means_the_name_module_does_not_run() {
    let rig = Rig::start("answers");
    let r = rig.setup("off", None);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.fake("name.argv").is_none(), "the name module ran");
    assert_eq!(rig.fake("filevault").as_deref(), Some("off"));
}

#[test]
fn a_verify_only_module_is_shown_but_never_applied() {
    let rig = Rig::start("answers");
    // `human` is red and only a person can fix it. setup and plan both leave it alone.
    let r = rig.setup("keep", Some("lab"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(
        rig.fake("human.ran").is_none(),
        "setup applied a verify_only module"
    );
    let plan = rig.call("plan", obj(vec![("preset", s("server"))]));
    assert_eq!(plan.exit, ExitCode::Ok);
    let data = plan.envelope.data.unwrap();
    let human = data
        .get("modules")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .find(|m| m.str_of("name").as_deref() == Some("human"))
        .cloned()
        .unwrap();
    assert_eq!(human.str_of("state").as_deref(), Some("needs_human"));
    assert!(
        plan.envelope.plan.is_none(),
        "a plan holds only what apply can change"
    );
    // verify still reports it red: nothing hides the human step.
    let v = rig.call("verify", obj(vec![]));
    assert_eq!(v.exit, ExitCode::VerifyFailed);
}

#[test]
fn setup_refuses_a_module_that_can_lock_the_owner_out() {
    let rig = Rig::start("lockout");
    let r = rig.setup("keep", None);
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert!(rig.fake("remote").is_none(), "setup applied it");
    assert!(!rig.state().join("decisions.json").exists());
}

#[test]
fn a_module_with_nothing_to_run_answers_with_its_guidance() {
    let rig = Rig::start("guidance");
    let steps = |v: &Value| format!("{:?}", v.get("steps").and_then(Value::as_arr).unwrap());
    let plan = rig.call("plan", obj(vec![("preset", s("server"))]));
    let data = plan.envelope.data.unwrap();
    let look = &data.get("modules").and_then(Value::as_arr).unwrap()[0];
    assert_eq!(look.str_of("state").as_deref(), Some("needs_human"));
    assert!(steps(look).contains("turn it on in System Settings"));
    let r = rig.call("module.repair", obj(vec![("module", s("look"))]));
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    let ask = r
        .envelope
        .ask_user
        .expect("the CLI turns an exit 3 without it into exit 70");
    assert_eq!(ask.run, "boldos verify look");
    assert!(steps(&r.envelope.data.unwrap()).contains("turn it on in System Settings"));
    assert!(!rig.state().join("receipts/module-look.json").exists());
}

/// A setup that commits and one that rolls back keep the pkg's install time (`installed_at`) and the install `state`,
/// and each state change writes `state_at` (decided 2026-12-17: status.json keeps both times). Every key written is one
/// that `docs/schemas/status-file.json` declares.
#[test]
fn a_setup_rewrite_keeps_the_fields_it_does_not_own() {
    let schema =
        bold_proto::json::parse(&bold_proto::schema::schema("status-file").unwrap()).unwrap();
    let declared = schema.get("properties").unwrap().clone();
    let pkg = r#"{"v":1,"state":"needs_decisions","installed_at":"2026-12-01T00:00:00.000Z"}"#;
    for (fixture, filevault, want_exit, want_state) in [
        ("answers", "keep", ExitCode::Ok, "ready"),
        (
            "answers_red",
            "on",
            ExitCode::VerifyFailed,
            "needs_decisions",
        ),
    ] {
        let rig = Rig::start(fixture);
        let file = rig.state().join("status.json");
        std::fs::write(&file, pkg).unwrap();
        assert_eq!(rig.setup(filevault, None).exit, want_exit, "{fixture}");
        let v = bold_proto::json::parse(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            v.str_of("installed_at").as_deref(),
            Some("2026-12-01T00:00:00.000Z"),
            "{fixture}: the pkg's install time was dropped: {v:?}"
        );
        assert_eq!(v.str_of("state").as_deref(), Some(want_state), "{fixture}");
        // The committed setup moved the state to ready: state_at is new. The rolled-back one left it at
        // needs_decisions, and a file from before state_at existed does not say since when: none is made up.
        let state_at = v.str_of("state_at");
        if want_state == "ready" {
            assert!(
                state_at.as_deref().unwrap_or_default() > "2026-12-01T00:00:00.000Z",
                "{fixture}: no state_at after a state change: {v:?}"
            );
        } else {
            assert_eq!(
                state_at, None,
                "{fixture}: a state_at with no state change: {v:?}"
            );
        }
        if let Value::Obj(kv) = &v {
            for (k, _) in kv {
                assert!(
                    declared.get(k).is_some(),
                    "{fixture}: '{k}' is not in the status-file schema"
                );
            }
        }
        // The committed setup wrote a last change; the rolled-back one wrote nothing.
        let want_result = (want_exit == ExitCode::Ok).then(|| "committed".to_string());
        assert_eq!(v.str_of("last_result"), want_result, "{fixture}: {v:?}");
    }
}

#[test]
fn a_filevault_choice_the_disk_contradicts_fails_the_setup_and_is_rolled_back() {
    let rig = Rig::start("answers_red");
    // Control: the same modules accept "keep", so the failure below comes from the choice and not the rig.
    assert_eq!(rig.setup("keep", None).exit, ExitCode::Ok);
    let rig = Rig::start("answers_red");
    // What postinstall leaves: a failed first setup stays there.
    let pkg = r#"{"v":1,"state":"needs_decisions"}"#;
    std::fs::write(rig.state().join("status.json"), pkg).unwrap();
    let r = rig.setup("on", None);
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    let status = std::fs::read_to_string(rig.state().join("status.json")).unwrap();
    assert!(status.contains("needs_decisions"), "{status}");
    assert!(!rig.state().join("decisions.json").exists());
    assert!(
        rig.fake("filevault").is_none(),
        "the recorded choice was removed"
    );
}
