//! `logs` and `svc.*` end to end in test mode: a real helperd in a temp dir, a fake supervisor client that
//! answers from files, and row logs written by the test. No real supervisor, no launchctl.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{n, obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Server,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(|_| {})
    }

    /// A rig whose config `tweak` changes before the server starts.
    fn with(tweak: impl FnOnce(&mut Config)) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bhsv{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state/registry", "var/boldos/sup/logs/demo"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("state/registry/registry.json"),
            r#"{"format":1,"rows":[{"id":"demo"},{"id":"quiet"}]}"#,
        )
        .unwrap();
        // status answers from <root>/rowstate; start, stop and restart record the call and (unless told to
        // keep the state) set it, so the verdict follows the action.
        let r = root.display();
        let fake = root.join("fake-sup");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$1 $2\" >> '{r}/sup.log'\ncase \"$1\" in\n  status) printf '{{\"ok\":true,\"children\":[{{\"id\":\"demo\",\"state\":\"%s\",\"why\":\"%s\"}}]}}\\n' \"$(cat '{r}/rowstate')\" \"$(cat '{r}/why' 2>/dev/null)\";;\n  start|restart) [ -f '{r}/stuck' ] || echo running > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  stop) echo stopped > '{r}/rowstate'; if [ -f '{r}/unsaved' ]; then echo '{{\"ok\":true,\"persisted\":false,\"persistError\":\"No space left on device\"}}'; else echo '{{\"ok\":true}}'; fi;;\nesac\nexit 0\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.join("rowstate"), "stopped").unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.sup_exe = fake;
        cfg.svc_settle = Duration::from_millis(600);
        tweak(&mut cfg);
        let server = Server::start(cfg).unwrap().reconciled();
        Rig { root, server }
    }

    fn call(&self, class: Class, verb: &str, args: Value) -> Response {
        let state = self.root.join("state");
        let uid = std::fs::metadata(&state).unwrap().uid();
        std::fs::write(
            state.join("test-uid-map"),
            format!("{uid} {}\n", class.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("a{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.socket(), &req).unwrap()
    }

    fn row(&self, verb: &str, row: &str) -> Response {
        self.call(Class::Owner, verb, obj(vec![("row", s(row))]))
    }

    fn lines(r: &Response) -> Vec<String> {
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .field("lines")
            .unwrap()
            .as_arr()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().to_string())
            .collect()
    }

    fn sup_log(&self) -> String {
        std::fs::read_to_string(self.root.join("sup.log")).unwrap_or_default()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn logs_tails_caps_and_refuses_a_planted_link() {
    let rig = Rig::new();
    let dir = rig.root.join("var/boldos/sup/logs/demo");
    let body: String = (1..=300).map(|i| format!("line {i}\n")).collect();
    std::fs::write(dir.join("current"), &body).unwrap();
    // The newest archive fills in older lines when `current` is short.
    std::fs::write(dir.join("@4000000000000001.s"), "older 1\nolder 2\n").unwrap();

    let r = rig.row("logs", "demo");
    assert_eq!(r.exit, ExitCode::Ok);
    let l = Rig::lines(&r);
    assert_eq!(l.len(), 200, "default limit");
    assert_eq!(l.last().unwrap(), "line 300");
    let d = r.envelope.data.as_ref().unwrap();
    assert_eq!(d.field("truncated").and_then(Value::as_bool), Some(true));
    assert_eq!(d.field("untrusted").and_then(Value::as_bool), Some(true));

    let r = rig.call(
        Class::Web,
        "logs",
        obj(vec![("row", s("demo")), ("limit", n(3))]),
    );
    assert_eq!(Rig::lines(&r), ["line 298", "line 299", "line 300"]);

    std::fs::write(dir.join("current"), "only\n").unwrap();
    let r = rig.row("logs", "demo");
    assert_eq!(Rig::lines(&r), ["older 1", "older 2", "only"]);
    let truncated = |r: &Response| {
        let d = r.envelope.data.as_ref().unwrap();
        d.field("truncated").and_then(Value::as_bool)
    };
    assert_eq!(truncated(&r), Some(false));
    // `current` alone fills the limit: the archive is not read, and the answer says that there is more.
    let r = rig.call(
        Class::Owner,
        "logs",
        obj(vec![("row", s("demo")), ("limit", n(1))]),
    );
    assert_eq!(Rig::lines(&r), ["only"]);
    assert_eq!(truncated(&r), Some(true));

    // Byte cap: a file bigger than the cap is read only from its end, and the cut line is dropped.
    let big: String = (0..40_000)
        .map(|i| format!("row-{i:06} padding padding\n"))
        .collect();
    assert!(big.len() as u64 > bold_helperd::rowlog::BYTE_CAP);
    std::fs::write(dir.join("current"), &big).unwrap();
    let r = rig.call(
        Class::Owner,
        "logs",
        obj(vec![("row", s("demo")), ("limit", n(5000))]),
    );
    let d = r.envelope.data.as_ref().unwrap();
    assert!(
        d.field("bytes_read").and_then(Value::as_f64).unwrap()
            <= bold_helperd::rowlog::BYTE_CAP as f64
    );
    assert_eq!(d.field("truncated").and_then(Value::as_bool), Some(true));
    let l = Rig::lines(&r);
    assert!(
        l.iter().all(|x| x.starts_with("row-")),
        "a fragment of a cut line leaked"
    );
    assert_eq!(l.last().unwrap(), "row-039999 padding padding");

    // Unknown row, a row with no log, and `around`.
    assert_eq!(rig.row("logs", "nope").exit, ExitCode::Usage);
    let r = rig.row("logs", "quiet");
    assert_eq!(r.exit, ExitCode::Ok);
    assert!(Rig::lines(&r).is_empty());
    let r = rig.call(
        Class::Owner,
        "logs",
        obj(vec![("row", s("demo")), ("around", s("x"))]),
    );
    assert_eq!(r.exit, ExitCode::Usage);

    // A row's own code plants a link at `current`: it is never read.
    std::fs::remove_file(dir.join("current")).unwrap();
    std::fs::write(rig.root.join("secret"), "root only\n").unwrap();
    std::os::unix::fs::symlink(rig.root.join("secret"), dir.join("current")).unwrap();
    let r = rig.row("logs", "demo");
    assert!(!Rig::lines(&r).iter().any(|x| x.contains("root only")));

    // A row hard-links a root-owned file into its log dir. The link cannot be told from a file by a path
    // check; the open descriptor has two links, so it is refused. The negative control: the same bytes as a
    // plain one-link file ARE read, so the refusal is the link count and not a missing file.
    std::fs::remove_file(dir.join("current")).unwrap();
    std::fs::hard_link(rig.root.join("secret"), dir.join("current")).unwrap();
    let r = rig.row("logs", "demo");
    assert!(
        !Rig::lines(&r).iter().any(|x| x.contains("root only")),
        "a hard link was read"
    );
    std::fs::remove_file(dir.join("current")).unwrap();
    std::fs::copy(rig.root.join("secret"), dir.join("current")).unwrap();
    let r = rig.row("logs", "demo");
    assert!(Rig::lines(&r).iter().any(|x| x.contains("root only")));
}

#[test]
fn svc_verbs_run_through_the_supervisor_and_verify_the_verdict() {
    let rig = Rig::new();
    let r = rig.row("svc.start", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(r.envelope.changed);
    assert!(r.envelope.job.is_some());
    assert!(rig.sup_log().contains("start demo"), "{}", rig.sup_log());
    // The audit file has the started line and the result.
    let audit = std::fs::read_to_string(rig.root.join("state/audit.jsonl")).unwrap();
    assert!(
        audit.contains("svc.start started") && audit.contains("svc.start -> ok"),
        "{audit}"
    );

    // A start of a running row changes nothing; a restart always runs.
    assert!(!rig.row("svc.start", "demo").envelope.changed);
    let r = rig.row("svc.restart", "demo");
    assert_eq!(r.exit, ExitCode::Ok);
    assert!(rig.sup_log().contains("restart demo"));

    let r = rig.row("svc.stop", "demo");
    assert_eq!(r.exit, ExitCode::Ok);
    assert_eq!(r.envelope.checks[0].got, "stopped");

    // Negative control: a row that never reaches `running` is red, with the row's reason, not a green exit.
    std::fs::write(rig.root.join("stuck"), "").unwrap();
    std::fs::write(rig.root.join("rowstate"), "failed").unwrap();
    std::fs::write(rig.root.join("why"), "exit 78").unwrap();
    let r = rig.row("svc.restart", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert_eq!(r.envelope.checks[0].detail, "exit 78");
    assert!(!r.envelope.ok);

    // Unknown row: usage, and the supervisor is not asked to act.
    let before = rig.sup_log();
    assert_eq!(rig.row("svc.stop", "nope").exit, ExitCode::Usage);
    assert!(!rig.sup_log().replace(&before, "").contains("stop"));
}

/// Round-2 #13 (2026-12-14): the supervisor stopped the row but could not save "stopped by request" in its
/// state.json. svc.stop says so (exit 2, the row reads stopped) instead of a clean exit 0.
#[test]
fn a_stop_the_supervisor_could_not_save_is_reported() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    std::fs::write(rig.root.join("unsaved"), "").unwrap();
    let r = rig.row("svc.stop", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    let err = r.envelope.error.unwrap_or_default();
    assert!(err.contains("could not save"), "{err}");
    assert_eq!(r.envelope.checks[0].got, "stopped", "the stop acted");
    // Negative control: a saved stop is exit 0.
    std::fs::remove_file(rig.root.join("unsaved")).unwrap();
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    let r = rig.row("svc.stop", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

/// Round-7 review, Astra N2 (2026-12-14): on a swapping Mac `launchctl print` takes 6 s while the supervisor is
/// healthy. The whole `svc.stop` (dispatch, the status read that finds the row, the stop, the reads that verify it)
/// must reach the supervisor. Before, the status read before the stop had the 5 s, one-try budget: it failed, and
/// `svc::run` returned "the supervisor does not answer" without sending the stop.
#[test]
fn an_emergency_stop_reaches_the_supervisor_when_the_print_takes_six_seconds() {
    let rig = Rig::with(|cfg| {
        // The appliance: every supervisor call asks launchd for supd's pid first (P5). This print takes 6 s.
        let lc = cfg.state.parent().unwrap().join("slow-launchctl");
        std::fs::write(
            &lc,
            "#!/bin/sh\n/bin/sleep 6\nprintf 'system/co.boldos.supd = {\\n\\tstate = running\\n\\tpid = 4321\\n}\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&lc, std::fs::Permissions::from_mode(0o755)).unwrap();
        cfg.launchctl = lc;
        cfg.sup_judge = true;
    });
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    let r = rig.row("svc.stop", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.sup_log().contains("stop demo"), "{}", rig.sup_log());
    assert_eq!(r.envelope.checks[0].got, "stopped");
    // Negative control: a start keeps the short budget. Its status read fails at 5 s and nothing is sent, so the
    // stop above passed because of its budget, not because this rig's print is fast.
    let before = rig.sup_log();
    let r = rig.row("svc.start", "demo");
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope.error);
    assert!(
        !rig.sup_log().replace(&before, "").contains("start"),
        "{}",
        rig.sup_log()
    );
}

/// A timer row between its runs reads `scheduled`. A start fires one run, and a short run is over before the first
/// look: the start is done, at once. A server that reads `scheduled` did not start.
#[test]
fn a_start_of_a_timer_whose_run_is_over_is_done() {
    for (kind, exit) in [("timer", ExitCode::Ok), ("server", ExitCode::VerifyFailed)] {
        let rig = Rig::new();
        let r = rig.root.display();
        std::fs::write(
            rig.root.join("fake-sup"),
            format!(
                "#!/bin/sh\necho \"$1 $2\" >> '{r}/sup.log'\n[ \"$1\" = status ] && echo '{{\"ok\":true,\"children\":[{{\"id\":\"demo\",\"kind\":\"{kind}\",\"state\":\"scheduled\"}}]}}' || echo '{{\"ok\":true}}'\n"
            ),
        )
        .unwrap();
        for verb in ["svc.start", "svc.restart"] {
            let r = rig.row(verb, "demo");
            assert_eq!(r.exit, exit, "{kind} {verb}: {:?}", r.envelope.error);
            assert_eq!(r.envelope.checks[0].got, "scheduled");
        }
        assert!(rig.sup_log().contains("start demo"), "{}", rig.sup_log());
        // A stop still wants `stopped`.
        assert_eq!(rig.row("svc.stop", "demo").exit, ExitCode::VerifyFailed);
    }
}
