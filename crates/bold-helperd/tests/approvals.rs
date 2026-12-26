//! Build step 5 end to end: `setup.apply`, the approval passphrase and its rate limit, and the args SHA-256
//! binding of an approval. A real server on a real socket in a temp directory, test mode, fixture modules that
//! write only under the temp state directory (`tests/fixtures/modules`).

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, obj, s, Value};
use bold_proto::{ExitCode, Request, Response, Secret};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Option<Server>,
}

fn config(root: &Path) -> Config {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules");
    let mut cfg = Config::under(root, &fixtures);
    cfg.test_mode = true;
    cfg.script_timeout = std::time::Duration::from_secs(20);
    cfg
}

impl Rig {
    fn start() -> Rig {
        // A short name: a Unix socket path holds at most 104 bytes.
        let root = std::env::temp_dir().join(format!(
            "ba{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let server = Some(Server::start(config(&root)).unwrap().reconciled());
        let rig = Rig { root, server };
        // What postinstall leaves: the box waits for decisions.
        std::fs::write(
            rig.state().join("status.json"),
            "{\"v\":1,\"state\":\"needs_decisions\"}\n",
        )
        .unwrap();
        rig
    }

    fn restart(&mut self) {
        self.server.take().unwrap().stop();
        self.server = Some(Server::start(config(&self.root)).unwrap().reconciled());
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn call(
        &self,
        class: Class,
        (verb, args): (&str, Value),
        tty: bool,
        passphrase: Option<&str>,
        plan: Option<&str>,
    ) -> Response {
        self.call_d(class, (verb, args), tty, passphrase, plan, None)
    }

    /// A call that also carries a delegate's token.
    fn call_d(
        &self,
        class: Class,
        (verb, args): (&str, Value),
        tty: bool,
        passphrase: Option<&str>,
        plan: Option<&str>,
        token: Option<&str>,
    ) -> Response {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {}\n", class.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("t{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: plan.map(String::from),
            caller: bold_proto::Caller::Cli,
            tty,
            passphrase: passphrase.map(|p| Secret::new(p.to_string())),
            delegate: token.map(|t| Secret::new(t.to_string())),
        };
        let sock = self.server.as_ref().unwrap().socket();
        client::call(&sock, &req).unwrap_or_else(|e| panic!("{verb}: {e:?}"))
    }

    fn json(&self, rel: &str) -> Option<Value> {
        json::parse(&std::fs::read_to_string(self.state().join(rel)).ok()?).ok()
    }

    fn install_state(&self) -> Option<String> {
        self.json("status.json")?.str_of("state")
    }

    /// Every file under the state directory, as text.
    fn all_text(&self) -> String {
        fn walk(dir: &Path, out: &mut String) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if let Ok(b) = std::fs::read(&p) {
                    out.push_str(&String::from_utf8_lossy(&b));
                }
            }
        }
        let mut out = String::new();
        walk(&self.state(), &mut out);
        out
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

fn setup_args(preset: &str, filevault: &str) -> (&'static str, Value) {
    (
        "setup.apply",
        obj(vec![("preset", s(preset)), ("filevault", s(filevault))]),
    )
}

fn approval_of(r: &Response) -> String {
    r.envelope
        .data
        .as_ref()
        .unwrap()
        .str_of("approval")
        .unwrap()
}

#[test]
fn setup_apply_binds_its_args_commits_and_records_the_decisions() {
    let rig = Rig::start();
    let first = rig.call(
        Class::Owner,
        setup_args("server", "keep"),
        false,
        None,
        None,
    );
    assert_eq!(first.exit, ExitCode::NeedsHuman);
    let id = approval_of(&first);
    // `approval` (Tier 0, any class) shows it, with the words the person types.
    let listed = |rig: &Rig| -> Vec<(String, String, String)> {
        let r = rig.call(Class::Web, ("approval", obj(vec![])), false, None, None);
        assert_eq!(r.exit, ExitCode::Ok);
        let data = r.envelope.data.unwrap();
        data.get("approvals")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a.str_of("id").unwrap(),
                    a.str_of("state").unwrap(),
                    a.str_of("run").unwrap(),
                )
            })
            .collect()
    };
    assert_eq!(
        listed(&rig),
        [(
            id.clone(),
            "pending".into(),
            format!("sudo boldos approval ok {id}")
        )]
    );
    let file = rig.json(&format!("approvals/{id}.json")).unwrap();
    assert_eq!(file.str_of("args_sha256").map(|h| h.len()), Some(64));
    let ok = rig.call(
        Class::Root,
        ("approval.ok", obj(vec![("approval", s(&id))])),
        true,
        None,
        None,
    );
    assert_eq!(ok.exit, ExitCode::Ok);
    assert_eq!(listed(&rig)[0].1, "approved");
    assert_eq!(
        ok.envelope
            .data
            .unwrap()
            .get("args")
            .unwrap()
            .str_of("filevault")
            .as_deref(),
        Some("keep"),
        "the person sees what they approve"
    );

    // A changed arg does not spend the approval: it asks for a new one, and the first stays approved.
    let changed = rig.call(Class::Owner, setup_args("server", "on"), false, None, None);
    assert_eq!(changed.exit, ExitCode::NeedsHuman);
    assert_ne!(approval_of(&changed), id);
    assert_eq!(
        rig.json(&format!("approvals/{id}.json"))
            .unwrap()
            .str_of("state")
            .as_deref(),
        Some("approved")
    );
    assert_eq!(rig.install_state().as_deref(), Some("needs_decisions"));

    let done = rig.call(
        Class::Owner,
        setup_args("server", "keep"),
        false,
        None,
        None,
    );
    assert_eq!(done.exit, ExitCode::Ok, "{:?}", done.envelope.error);
    assert!(
        listed(&rig).iter().all(|(i, _, _)| *i != id),
        "a spent approval is not listed"
    );
    assert_eq!(done.envelope.action, "setup.apply");
    assert!(done.envelope.changed && done.envelope.job.is_some());
    assert_eq!(rig.install_state().as_deref(), Some("ready"));
    let d = rig.json("decisions.json").unwrap();
    assert_eq!(d.str_of("preset").as_deref(), Some("server"));
    assert_eq!(d.str_of("filevault").as_deref(), Some("keep"));
    assert_eq!(
        std::fs::read_to_string(rig.state().join("preset")).unwrap(),
        "server\n"
    );
    // The server preset's fixtures (power, boot, disruptive) were applied in one transaction.
    assert_eq!(
        std::fs::read_to_string(rig.state().join("fake/power")).unwrap(),
        "0"
    );
    let st = rig.json("status.json").unwrap();
    assert_eq!(st.str_of("last_result").as_deref(), Some("committed"));
    assert_eq!(
        st.str_of("state").as_deref(),
        Some("ready"),
        "kept by the commit"
    );
}

#[test]
fn a_failed_setup_rolls_back_and_keeps_the_install_state() {
    let rig = Rig::start();
    // The shared preset adds `flaky`, whose verify stays red after apply.
    let r = rig.call(Class::Root, setup_args("shared", "off"), true, None, None);
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert_eq!(rig.install_state().as_deref(), Some("needs_decisions"));
    assert!(rig.json("decisions.json").is_none());
    assert!(!rig.state().join("preset").exists());

    // With a plan: the plan's preset must be the answers' preset, and a moved fact is a stale plan.
    let plan = rig.call(
        Class::Owner,
        ("plan", obj(vec![("preset", s("server"))])),
        false,
        None,
        None,
    );
    let pid = plan.envelope.plan.clone().unwrap();
    let other = rig.call(
        Class::Root,
        setup_args("shared", "off"),
        true,
        None,
        Some(&pid),
    );
    assert_eq!(other.exit, ExitCode::Usage);
    std::fs::create_dir_all(rig.state().join("fake")).unwrap();
    std::fs::write(rig.state().join("fake/power"), "5").unwrap();
    let stale = rig.call(
        Class::Root,
        setup_args("server", "off"),
        true,
        None,
        Some(&pid),
    );
    assert_eq!(stale.exit, ExitCode::StateConflict);
    assert_eq!(rig.install_state().as_deref(), Some("needs_decisions"));

    // On a box that is `ready`, the same two failures leave it ready: before 2026-12-24 each took it back, the
    // dashboard asked for its decisions again, and the red lines of a module with no receipt turned green.
    std::fs::write(
        rig.state().join("status.json"),
        "{\"v\":1,\"state\":\"ready\"}\n",
    )
    .unwrap();
    for (preset, plan, exit) in [
        ("shared", None, ExitCode::VerifyFailed),
        ("server", Some(pid.as_str()), ExitCode::StateConflict),
    ] {
        let r = rig.call(Class::Root, setup_args(preset, "off"), true, None, plan);
        assert_eq!(r.exit, exit);
        assert_eq!(rig.install_state().as_deref(), Some("ready"), "{preset}");
    }
}

/// `boldos setup --passphrase-stdin` (2026-12-17): root with no terminal sets the first passphrase
/// (`first_setup`), then `setup.apply` passes with it as the human factor. Refused for another class, refused once
/// a passphrase is set, and the same strength rules as `approval passphrase set`.
#[test]
fn root_sets_the_first_passphrase_without_a_terminal_only_once() {
    let rig = Rig::start();
    let first = |class, pass: &str| {
        rig.call(
            class,
            (
                "approval.passphrase.set",
                obj(vec![("first_setup", Value::Bool(true))]),
            ),
            false,
            Some(pass),
            None,
        )
    };
    let pass = "first-pass-123";
    for class in [Class::Owner, Class::Web] {
        assert_eq!(first(class, pass).exit, ExitCode::RefusedByPolicy);
    }
    for weak in ["short", "          ", ""] {
        assert_eq!(first(Class::Root, weak).exit, ExitCode::Usage, "{weak:?}");
    }
    assert!(!rig.state().join("approval.hash").exists());
    let ok = first(Class::Root, pass);
    assert_eq!(ok.exit, ExitCode::Ok);
    let data = ok.envelope.data.unwrap();
    assert_eq!(data.get("first_setup"), Some(&Value::Bool(true)));
    let audit = last_audit(&rig, "approval.passphrase.set");
    assert_eq!(audit.str_of("approval").as_deref(), Some("first_setup"));
    assert_eq!(audit.str_of("class").as_deref(), Some("root"));

    // Set: first setup refuses, whatever the passphrase; the person-only verb without it still needs a terminal.
    assert_eq!(
        first(Class::Root, "other-pass-123").exit,
        ExitCode::RefusedByPolicy
    );
    let plain = rig.call(
        Class::Root,
        ("approval.passphrase.set", obj(vec![])),
        false,
        Some("other-pass-123"),
        None,
    );
    assert_eq!(plain.exit, ExitCode::RefusedByPolicy);

    // The passphrase set this way is the human factor of setup.apply from root with no terminal.
    let setup = rig.call(
        Class::Root,
        setup_args("server", "keep"),
        false,
        Some(pass),
        None,
    );
    assert_eq!(setup.exit, ExitCode::Ok, "{:?}", setup.envelope.error);
    assert_eq!(rig.install_state().as_deref(), Some("ready"));
    assert!(
        !rig.all_text().contains(pass),
        "the passphrase reached a file"
    );
}

#[test]
fn the_passphrase_is_a_human_factor_with_a_persisted_rate_limit() {
    const PASS: &str = "correct horse battery";
    const WRONG: &str = "wrong horse battery";
    let mut rig = Rig::start();
    let set = |rig: &Rig, class, tty| {
        rig.call(
            class,
            ("approval.passphrase.set", obj(vec![])),
            tty,
            Some(PASS),
            None,
        )
    };
    let repair = |rig: &Rig, pass| {
        rig.call(
            Class::Owner,
            ("module.repair", obj(vec![("module", s("disruptive"))])),
            false,
            pass,
            None,
        )
    };
    assert_eq!(
        set(&rig, Class::Owner, false).exit,
        ExitCode::RefusedByPolicy
    );
    assert_eq!(set(&rig, Class::Web, true).exit, ExitCode::RefusedByPolicy);
    assert_eq!(
        repair(&rig, Some(PASS)).exit,
        ExitCode::RefusedByPolicy,
        "no passphrase is set yet"
    );
    let short = rig.call(
        Class::Root,
        ("approval.passphrase.set", obj(vec![])),
        true,
        Some("short"),
        None,
    );
    assert_eq!(short.exit, ExitCode::Usage);
    assert_eq!(set(&rig, Class::Root, true).exit, ExitCode::Ok);
    let hash = rig.state().join("approval.hash");
    assert_eq!(
        std::fs::metadata(&hash).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let h = rig.json("approval.hash").unwrap();
    assert_eq!(h.str_of("format").as_deref(), Some("pbkdf2-sha256"));
    assert_eq!(h.str_of("salt").map(|x| x.len()), Some(32));
    assert_eq!(
        h.get("iter").and_then(Value::as_i64),
        Some(1000),
        "test mode"
    );
    let status = rig.call(Class::Web, ("status", obj(vec![])), false, None, None);
    assert_eq!(
        status
            .envelope
            .data
            .unwrap()
            .str_of("approval_passphrase")
            .as_deref(),
        Some("set")
    );

    // The right passphrase is the human factor: no approval file, and the audit names the proof.
    assert_eq!(repair(&rig, Some(PASS)).exit, ExitCode::Ok);
    assert!(rig.all_text().contains("\"approval\":\"passphrase\""));
    // It never unlocks a person-only verb.
    let approve = rig.call(
        Class::Owner,
        ("approval.ok", obj(vec![("approval", s("a_00000000"))])),
        false,
        Some(PASS),
        None,
    );
    assert_eq!(approve.exit, ExitCode::RefusedByPolicy);

    // Five wrong tries lock it, and a restart keeps the lock.
    for left in (1..5).rev() {
        let r = repair(&rig, Some(WRONG));
        assert_eq!(r.exit, ExitCode::RefusedByPolicy);
        assert!(r.envelope.error.unwrap().contains(&format!("{left} more")));
    }
    let locked = repair(&rig, Some(WRONG));
    assert!(locked.envelope.error.unwrap().contains("try again after"));
    rig.restart();
    let still = repair(&rig, Some(PASS));
    assert_eq!(still.exit, ExitCode::RefusedByPolicy);
    assert!(still.envelope.error.unwrap().contains("try again after"));

    // Reset needs root on a terminal and clears both files.
    let reset = |rig: &Rig, tty| {
        rig.call(
            Class::Root,
            ("approval.reset", obj(vec![])),
            tty,
            Some(PASS),
            None,
        )
    };
    assert_eq!(reset(&rig, false).exit, ExitCode::RefusedByPolicy);
    assert_eq!(reset(&rig, true).exit, ExitCode::Ok);
    assert!(!hash.exists() && !rig.state().join("approval.tries").exists());

    // The passphrase is in no file: not the audit, the events, a job or an approval.
    let text = rig.all_text();
    assert!(!text.contains("horse"), "a passphrase reached a file");
}

// ── delegates (2026-12-17) ──────────────────────────────────────────────────────────────────────

/// A person names a delegate: `approval.delegate.add` as root on a terminal. The token, read from its vault record.
fn add_delegate(rig: &Rig, name: &str, extra: Vec<(&str, Value)>) -> String {
    let mut args = vec![("name", s(name))];
    if !extra.iter().any(|(k, _)| *k == "scope") {
        args.push(("scope", s("all")));
    }
    args.extend(extra);
    let r = rig.call(
        Class::Root,
        ("approval.delegate.add", obj(args)),
        true,
        None,
        None,
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let rec = rig.json(&format!("vault/delegate-{name}.json")).unwrap();
    assert_eq!(rec.str_of("name").unwrap(), format!("delegate-{name}"));
    rec.str_of("value").unwrap()
}

fn ok_as_delegate(rig: &Rig, approval: &str, token: &str) -> Response {
    rig.call_d(
        Class::Owner,
        ("approval.ok", obj(vec![("approval", s(approval))])),
        false,
        None,
        None,
        Some(token),
    )
}

fn repair(rig: &Rig) -> Response {
    rig.call(
        Class::Owner,
        ("module.repair", obj(vec![("module", s("disruptive"))])),
        false,
        None,
        None,
    )
}

/// The last audit line whose verb is `verb`.
fn last_audit(rig: &Rig, verb: &str) -> Value {
    let text = std::fs::read_to_string(rig.state().join("audit.jsonl")).unwrap();
    text.lines()
        .filter_map(|l| json::parse(l).ok())
        .rfind(|v| v.get("data").and_then(|d| d.str_of("verb")).as_deref() == Some(verb))
        .map(|v| v.get("data").unwrap().clone())
        .unwrap()
}

/// Every file under the rig's root but the vault, as text (the audit log, the events, approvals, jobs).
fn all_but_vault(rig: &Rig) -> String {
    fn walk(dir: &Path, skip: &Path, out: &mut String) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.starts_with(skip) {
                continue;
            }
            if p.is_dir() {
                walk(&p, skip, out);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push_str(&String::from_utf8_lossy(&b));
            }
        }
    }
    let mut out = String::new();
    walk(&rig.root, &rig.state().join("vault"), &mut out);
    out
}

#[test]
fn a_delegate_approves_only_in_scope_and_is_named_as_the_delegate() {
    let rig = Rig::start();
    // No token: exit 3 as today, and the owner cannot approve without sudo.
    let asked = repair(&rig);
    assert_eq!(asked.exit, ExitCode::NeedsHuman);
    let id = approval_of(&asked);
    let plain = rig.call(
        Class::Owner,
        ("approval.ok", obj(vec![("approval", s(&id))])),
        false,
        None,
        None,
    );
    assert_eq!(plain.exit, ExitCode::RefusedByPolicy);

    // A scope without the call's category: exit 3 with the person's line. A repair of a Tier 2 module has no ask
    // category (the module's own tier asks), so only `all` covers it.
    let narrow = add_delegate(&rig, "ci", vec![("scope", s("exposure.secret-reach"))]);
    assert!(narrow.starts_with("bdt_") && narrow.len() == 68);
    let out = ok_as_delegate(&rig, &id, &narrow);
    assert_eq!(out.exit, ExitCode::NeedsHuman);
    let ask = out.envelope.ask_user.as_ref().unwrap();
    assert_eq!(ask.run, format!("sudo boldos approval ok {id}"));
    assert_eq!(
        repair(&rig).exit,
        ExitCode::NeedsHuman,
        "still not approved"
    );

    // A second add gives a new token; the old one stops working.
    // No --scope: refused, so a broad grant is always typed on purpose (owner, 2026-12-17).
    let r = rig.call(
        Class::Root,
        ("approval.delegate.add", obj(vec![("name", s("ci"))])),
        true,
        None,
        None,
    );
    assert_ne!(r.exit, ExitCode::Ok, "a delegate without a scope was made");
    let token = add_delegate(&rig, "ci", vec![]);
    assert_ne!(token, narrow);
    assert_eq!(
        ok_as_delegate(&rig, &id, &narrow).exit,
        ExitCode::NeedsHuman
    );
    let ok = ok_as_delegate(&rig, &id, &token);
    assert_eq!(ok.exit, ExitCode::Ok, "{:?}", ok.envelope);
    let by = |r: &Response| r.envelope.data.as_ref().unwrap().str_of("approved_by");
    assert_eq!(by(&ok).as_deref(), Some("delegate ci"));
    let a = last_audit(&rig, "approval.ok");
    assert_eq!(a.str_of("approval").as_deref(), Some("delegate"));
    assert_eq!(a.str_of("approved_by").as_deref(), Some("delegate ci"));

    // The agent that asked runs its own command again: it runs, and the receipt names the delegate.
    let ran = repair(&rig);
    assert_eq!(ran.exit, ExitCode::Ok, "{:?}", ran.envelope);
    assert_eq!(by(&ran).as_deref(), Some("delegate ci"));
    let a = last_audit(&rig, "module.repair");
    assert_eq!(a.str_of("approval").as_deref(), Some("approval"));
    assert_eq!(a.str_of("approved_by").as_deref(), Some("delegate ci"));

    // `approval` lists the delegate with its last use, never the token.
    let list = rig.call(Class::Owner, ("approval", obj(vec![])), false, None, None);
    let text = json::to_string(&list.to_json());
    assert!(text.contains("\"name\":\"ci\"") && text.contains("\"scope\":[\"all\"]"));
    assert!(!text.contains(&token[4..]));
    let d = list
        .envelope
        .data
        .as_ref()
        .unwrap()
        .get("delegates")
        .unwrap();
    assert!(d.as_arr().unwrap()[0].str_of("last_use").is_some());

    // A delegate never manages delegations or the passphrase, with or without sudo's uid.
    for (class, verb, args) in [
        (
            Class::Owner,
            "approval.delegate.add",
            obj(vec![("name", s("me")), ("scope", s("all"))]),
        ),
        (
            Class::Owner,
            "approval.delegate.remove",
            obj(vec![("name", s("ci"))]),
        ),
        (Class::Owner, "approval.passphrase.set", obj(vec![])),
        (Class::Owner, "approval.reset", obj(vec![])),
        (
            Class::Root,
            "approval.delegate.add",
            obj(vec![("name", s("me")), ("scope", s("all"))]),
        ),
    ] {
        let r = rig.call_d(
            class,
            (verb, args),
            false,
            Some("x-pass-123"),
            None,
            Some(&token),
        );
        assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{verb}");
    }
    assert!(rig.json("vault/delegate-me.json").is_none());

    // The token reaches no file but its vault record: not the audit log, the events, the approvals.
    let rest = all_but_vault(&rig);
    assert!(rest.contains("delegate ci"), "the walk saw the audit log");
    assert!(!rest.contains(&token[4..]) && !rest.contains(&narrow[4..]));

    // Removed: the token answers exit 3 like no token, and its vault secret is gone.
    let r = rig.call(
        Class::Root,
        ("approval.delegate.remove", obj(vec![("name", s("ci"))])),
        true,
        None,
        None,
    );
    assert_eq!(r.exit, ExitCode::Ok);
    assert!(rig.json("vault/delegate-ci.json").is_none());
    let again = approval_of(&repair(&rig));
    assert_eq!(
        ok_as_delegate(&rig, &again, &token).exit,
        ExitCode::NeedsHuman
    );
}

#[test]
fn an_expired_or_reset_delegate_answers_like_no_token() {
    let rig = Rig::start();
    let id = approval_of(&repair(&rig));
    let short = add_delegate(&rig, "brief", vec![("until", json::n(1.0))]);
    let long = add_delegate(&rig, "long", vec![]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(ok_as_delegate(&rig, &id, &short).exit, ExitCode::NeedsHuman);
    let reset = rig.call(
        Class::Root,
        ("approval.reset", obj(vec![])),
        true,
        None,
        None,
    );
    assert_eq!(reset.exit, ExitCode::Ok);
    assert_eq!(
        reset
            .envelope
            .data
            .as_ref()
            .unwrap()
            .get("delegates_removed")
            .and_then(Value::as_i64),
        Some(2)
    );
    assert!(rig.json("vault/delegate-long.json").is_none());
    assert_eq!(ok_as_delegate(&rig, &id, &long).exit, ExitCode::NeedsHuman);
}

/// Before the owner's first apply (`needs_decisions`), a module that was never applied is not red: its lines read
/// "not applied yet" (the test Mac, 2026-12-17). A module with a receipt that drifted stays red, and so does a module
/// with no receipt once the box is `ready`.
#[test]
fn verify_before_the_first_apply_is_not_red_for_a_module_never_applied() {
    let rig = Rig::start();
    let verify = || rig.call(Class::Owner, ("verify", obj(vec![])), false, None, None);
    let power = |r: &Response| {
        r.envelope
            .checks
            .iter()
            .find(|l| l.module == "power")
            .cloned()
            .unwrap()
    };
    let v = verify();
    assert_eq!(v.exit, ExitCode::Ok, "{:?}", v.envelope.checks);
    let p = power(&v);
    assert!(
        p.want == "info" && p.ok && p.detail.starts_with("not applied yet"),
        "{p:?}"
    );
    // Applied (a receipt), then drifted: red.
    std::fs::create_dir_all(rig.state().join("receipts")).unwrap();
    std::fs::write(
        rig.state().join("receipts/module-power.json"),
        "{\"v\":1}\n",
    )
    .unwrap();
    let v = verify();
    assert_eq!(v.exit, ExitCode::VerifyFailed);
    assert!(power(&v).failed(), "{:?}", power(&v));
    // No receipt, but the box is ready: red as before.
    std::fs::remove_file(rig.state().join("receipts/module-power.json")).unwrap();
    std::fs::write(
        rig.state().join("status.json"),
        "{\"v\":1,\"state\":\"ready\"}\n",
    )
    .unwrap();
    let v = verify();
    assert_eq!(v.exit, ExitCode::VerifyFailed);
    assert!(power(&v).failed(), "{:?}", power(&v));
}

/// Update health (`host::verify_all`) and survive (`survive::collect_verify`) judge the module lines with the same
/// rule as the `verify` verb. Before, health read the raw lines: an upgrade before setup found the never-applied
/// boot/filevault, power/disksleep and power/powernap red, rolled back and marked the release bad (the test Mac,
/// 2026-12-17, 0.1.61 to 0.1.62). An applied module that drifted stays red for health too.
#[test]
fn update_health_and_survive_judge_module_lines_as_the_verify_verb_does() {
    use bold_helperd::{host, status_file, survive, Ctx};
    let rig = Rig::start();
    let ctx = Ctx::open(config(&rig.root)).unwrap();
    let preset = status_file::read_preset(&ctx);
    let verb_power = || {
        let v = rig.call(Class::Owner, ("verify", obj(vec![])), false, None, None);
        v.envelope
            .checks
            .iter()
            .filter(|l| l.module == "power")
            .cloned()
            .collect::<Vec<_>>()
    };
    let power = |lines: Vec<bold_proto::VerifyLine>| {
        lines
            .into_iter()
            .filter(|l| l.module == "power")
            .collect::<Vec<_>>()
    };
    // Before setup, never applied: no red power line on any path, and every path reads the same lines.
    let verb = verb_power();
    assert!(
        !verb.is_empty() && !verb.iter().any(|l| l.failed()),
        "{verb:?}"
    );
    let health = power(host::verify_all(&ctx));
    assert_eq!(health, verb, "update health judges as the verb does");
    assert_eq!(power(survive::collect_verify(&ctx.cfg, &preset)), verb);
    // Applied (a receipt), then drifted: red for health as well as for the verb.
    std::fs::create_dir_all(rig.state().join("receipts")).unwrap();
    std::fs::write(
        rig.state().join("receipts/module-power.json"),
        "{\"v\":1}\n",
    )
    .unwrap();
    assert!(verb_power().iter().any(|l| l.failed()));
    assert!(power(host::verify_all(&ctx)).iter().any(|l| l.failed()));
    assert!(power(survive::collect_verify(&ctx.cfg, &preset))
        .iter()
        .any(|l| l.failed()));
}

/// One approval is approved once, however many approvers come at once (a person and a delegate). A second approver that
/// had read `pending` could write `approved` over a record that was spent in between, and it could be spent again.
#[test]
fn one_approval_is_approved_by_one_of_many_approvers_at_once() {
    let rig = Rig::start();
    let first = rig.call(
        Class::Owner,
        setup_args("server", "keep"),
        false,
        None,
        None,
    );
    let id = approval_of(&first);
    let file = rig.state().join(format!("approvals/{id}.json"));
    let pending = std::fs::read(&file).unwrap();
    let ok = ("approval.ok", obj(vec![("approval", s(&id))]));
    // One call first, so the socket's caller is root from here on.
    assert_eq!(
        rig.call(Class::Root, ok.clone(), true, None, None).exit,
        ExitCode::Ok
    );
    let sock = rig.server.as_ref().unwrap().socket();
    let go = std::sync::Barrier::new(4);
    for round in 0..100 {
        std::fs::write(&file, &pending).unwrap();
        let approve = |i: usize| {
            let req = Request {
                id: format!("race{round}-{i}"),
                verb: ok.0.to_string(),
                args: ok.1.clone(),
                plan: None,
                caller: bold_proto::Caller::Cli,
                tty: true,
                passphrase: None,
                delegate: None,
            };
            go.wait();
            usize::from(client::call(&sock, &req).unwrap().exit == ExitCode::Ok)
        };
        let got: usize = std::thread::scope(|sc| {
            let calls: Vec<_> = (0..4).map(|i| sc.spawn(move || approve(i))).collect();
            calls.into_iter().map(|c| c.join().unwrap()).sum()
        });
        assert_eq!(got, 1, "round {round}");
    }
}
