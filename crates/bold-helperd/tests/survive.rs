//! Survival end to end: `survive.pre`, the boot-time `post` and the badge, in a temp directory with fakes for
//! everything that touches the box: `sw_vers`, `sysctl` (a boot time read from a file), `launchctl` (records its
//! argv), the supervisor client (prints a file) and a health command. A fixture module is green until a flag
//! file exists. No real launchctl, reboot or module runs.

use bold_helperd::{survive, Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, Value};
use bold_proto::{ExitCode, Request};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static N: AtomicU32 = AtomicU32::new(0);

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Rig {
    root: PathBuf,
    cfg: Config,
}

impl Rig {
    fn new() -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bs{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let r = root.display();
        for d in ["state/receipts", "state/registry", "modules/probe"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("modules/probe/module.json"),
            r#"{"name":"probe","category":"fixture","summary":"Fixture probe","presets":["server","shared"],"platforms":["macos","linux"],"changes":"none","lockout_risk":false,"commands":{"apply":"apply.sh","verify":"verify.sh","repair":"apply.sh","remove":"remove.sh"}}"#,
        )
        .unwrap();
        for f in ["apply.sh", "remove.sh"] {
            script(&root.join("modules/probe").join(f), "exit 0\n");
        }
        script(
            &root.join("modules/probe/verify.sh"),
            "if [ -e \"$BOLD_STATE/red\" ]; then ok=false; got=off; else ok=true; got=on; fi\n\
             echo \"{\\\"module\\\":\\\"probe\\\",\\\"check\\\":\\\"state\\\",\\\"want\\\":\\\"on\\\",\\\"got\\\":\\\"$got\\\",\\\"ok\\\":$ok,\\\"detail\\\":\\\"\\\"}\"\n\
             [ \"$ok\" = true ]\n",
        );
        script(&root.join("sw_vers"), &format!("cat '{r}/macos'\n"));
        script(&root.join("sysctl"), &format!("cat '{r}/boottime'\n"));
        script(
            &root.join("launchctl"),
            &format!("echo \"$*\" >> '{r}/launchctl.log'\nexit 0\n"),
        );
        script(&root.join("sup"), &format!("cat '{r}/sup.json'\n"));
        script(
            &root.join("canary"),
            &format!("exit \"$(cat '{r}/canary.exit' 2>/dev/null || echo 0)\"\n"),
        );
        std::fs::write(root.join("console"), "").unwrap();
        std::fs::write(root.join("macos"), "25A100\n").unwrap();
        std::fs::write(
            root.join("state/registry/registry.json"),
            format!(
                r#"{{"format":1,"rows":[{{"id":"ollama","managed":"sup","expect":"up","health":{{"cmd":["{r}/canary"]}}}}]}}"#
            ),
        )
        .unwrap();
        let mut cfg = Config::under(&root, &root.join("modules"));
        cfg.test_mode = true;
        // The probe has no root grant, like the shipped owner-run modules (autologin, backup, home, qs, tailnet): it
        // runs as the owner, so the rig has one (round-5 review #2, 2026-12-14; it granted root before and hid that
        // the survival job had no owner uid).
        cfg.owner_uid = Some(std::fs::metadata(&root).unwrap().uid());
        cfg.launchctl = root.join("launchctl");
        cfg.sw_vers = root.join("sw_vers");
        cfg.sysctl = root.join("sysctl");
        cfg.sup_exe = root.join("sup");
        cfg.console = root.join("console");
        cfg.script_timeout = Duration::from_secs(20);
        cfg.survive_wait = Duration::from_millis(200);
        cfg.survive_poll = Duration::from_millis(20);
        let rig = Rig { root, cfg };
        rig.boot(100, 500);
        rig
    }

    /// The box as the next `look` sees it: its boot time and the pid of the one row.
    fn boot(&self, sec: i64, pid: i64) {
        std::fs::write(
            self.root.join("boottime"),
            format!("{{ sec = {sec}, usec = 0 }} Mon Dec 10 09:08:20 2026\n"),
        )
        .unwrap();
        std::fs::write(
            self.root.join("sup.json"),
            format!(
                r#"{{"children":[{{"id":"ollama","state":"running","pid":{pid},"ready":true}}]}}"#
            ),
        )
        .unwrap();
    }

    fn set(&self, name: &str, text: &str) {
        std::fs::write(self.root.join(name), text).unwrap();
    }

    fn reports(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.root.join("state"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("survival-") && n.ends_with(".json"))
            .collect();
        v.sort();
        v
    }

    /// pre, then a reboot with the given boot time and pid, then post. Returns the newest report.
    fn run(&self, boot: i64, pid: i64) -> Value {
        let (code, env) = survive::pre(&self.cfg, "server");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        self.boot(boot, pid);
        assert_eq!(survive::post(&self.cfg), 0);
        let (_, doc) = survive::latest_report(&self.cfg).expect("a report");
        doc
    }

    fn failing(doc: &Value) -> Vec<String> {
        doc.field("checks")
            .unwrap()
            .as_arr()
            .unwrap()
            .iter()
            .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(false))
            .filter_map(|c| c.str_of("check"))
            .collect()
    }

    fn badge(&self) -> String {
        let (_, env) = survive::status(&self.cfg);
        env.data.unwrap().str_of("state").unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_real_reboot_passes_and_the_badge_is_proven() {
    let rig = Rig::new();
    let (code, env) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::Ok);
    assert!(env.changed);
    // pre armed the one-shot: a plist at load, bootstrapped into the system domain.
    let plist = std::fs::read_to_string(survive::plist_path(&rig.cfg)).unwrap();
    assert!(plist.contains("<key>RunAtLoad</key><true/>") && plist.contains("--survive-post"));
    assert!(std::fs::read_to_string(rig.root.join("launchctl.log"))
        .unwrap()
        .contains("bootstrap system"));
    assert_eq!(rig.badge(), "never");
    rig.boot(200, 600);
    assert_eq!(survive::post(&rig.cfg), 0);
    let (_, doc) = survive::latest_report(&rig.cfg).unwrap();
    assert_eq!(doc.str_of("verdict").as_deref(), Some("PASS"), "{doc:?}");
    assert!(Rig::failing(&doc).is_empty());
    assert!(doc.get("boot_to_green_s").and_then(Value::as_i64).is_some());
    assert!(!doc.str_of("console_user").unwrap().is_empty());
    // Both files landed and the one-shot is gone.
    let name = &rig.reports()[0];
    assert!(rig
        .root
        .join("state")
        .join(name.replace(".json", ".md"))
        .is_file());
    assert!(!survive::plist_path(&rig.cfg).exists());
    assert!(std::fs::read_to_string(rig.root.join("launchctl.log"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .contains("bootout system/co.boldos.survive-post"));
    assert_eq!(rig.badge(), "proven");
}

#[test]
fn a_post_in_the_baselines_boot_writes_nothing_and_keeps_the_job() {
    // launchctl bootstrap starts a RunAtLoad job at once, before the reboot (the test Mac, 2026-12-13).
    let rig = Rig::new();
    let (code, _) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::Ok);
    rig.boot(100, 500);
    assert_eq!(survive::post(&rig.cfg), 0);
    assert!(rig.reports().is_empty(), "no report in the same boot");
    assert!(
        survive::plist_path(&rig.cfg).exists(),
        "the job stays for the next boot"
    );
    assert_eq!(rig.badge(), "never");
    rig.boot(200, 600);
    assert_eq!(survive::post(&rig.cfg), 0);
    let (_, doc) = survive::latest_report(&rig.cfg).unwrap();
    assert_eq!(doc.str_of("verdict").as_deref(), Some("PASS"), "{doc:?}");
    assert!(!survive::plist_path(&rig.cfg).exists());
}

#[test]
fn an_older_boot_time_fails() {
    let rig = Rig::new();
    let doc = rig.run(50, 600);
    assert_eq!(doc.str_of("verdict").as_deref(), Some("FAIL"));
    assert_eq!(Rig::failing(&doc), ["boot_time"]);
    assert_eq!(rig.badge(), "failed");
}

#[test]
fn an_old_pid_fails() {
    let rig = Rig::new();
    let doc = rig.run(200, 500);
    assert_eq!(Rig::failing(&doc), ["row.ollama"]);
}

#[test]
fn a_red_check_fails_and_pre_refuses_a_red_baseline() {
    let rig = Rig::new();
    rig.set("state/red", "");
    let (code, env) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::VerifyFailed);
    assert!(env.checks.iter().any(|c| c.check == "state"));
    assert!(!survive::plist_path(&rig.cfg).exists(), "nothing armed");
    std::fs::remove_file(rig.root.join("state/red")).unwrap();
    let (code, _) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::Ok);
    rig.set("state/red", "");
    rig.boot(200, 600);
    assert_eq!(survive::post(&rig.cfg), 0);
    let (_, doc) = survive::latest_report(&rig.cfg).unwrap();
    assert_eq!(Rig::failing(&doc), ["checks"]);
}

#[test]
fn a_red_canary_fails() {
    let rig = Rig::new();
    let (code, _) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::Ok);
    rig.boot(200, 600);
    rig.set("canary.exit", "1");
    assert_eq!(survive::post(&rig.cfg), 0);
    let (_, doc) = survive::latest_report(&rig.cfg).unwrap();
    assert_eq!(Rig::failing(&doc), ["canary.ollama"]);
}

#[test]
fn the_badge_goes_stale_after_a_registry_receipt_or_macos_change() {
    for change in ["registry", "receipt", "macos"] {
        let rig = Rig::new();
        assert_eq!(rig.run(200, 600).str_of("verdict").as_deref(), Some("PASS"));
        assert_eq!(rig.badge(), "proven");
        match change {
            "registry" => rig.set("state/registry/registry.json", r#"{"format":1,"rows":[]}"#),
            "receipt" => rig.set("state/receipts/module-power.json", "{\"v\":1}\n"),
            _ => rig.set("macos", "25A200\n"),
        }
        assert_eq!(rig.badge(), "stale", "after a {change} change");
        let (_, env) = survive::status(&rig.cfg);
        let d = env.data.unwrap();
        assert_eq!(d.str_of("badge").as_deref(), Some("stale: re-run"));
        // A new run on the new state proves it again.
        assert_eq!(rig.run(300, 700).str_of("verdict").as_deref(), Some("PASS"));
        assert_eq!(rig.badge(), "proven");
    }
}

#[test]
fn the_verbs_answer_through_helperd() {
    let rig = Rig::new();
    let server = Server::start(rig.cfg.clone()).unwrap().reconciled();
    let state = rig.root.join("state");
    let uid = std::fs::metadata(&state).unwrap().uid();
    std::fs::write(state.join("test-uid-map"), format!("{uid} owner\n")).unwrap();
    let call = |verb: &str| {
        let req = Request {
            id: format!("x{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args: json::obj(vec![]),
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&server.socket(), &req).unwrap()
    };
    let _ = Class::Owner;
    let st = call("status");
    let hash = st
        .envelope
        .data
        .as_ref()
        .unwrap()
        .str_of("state_hash")
        .unwrap();
    assert_eq!(hash.len(), 64);
    let before = call("survive");
    assert_eq!(before.exit, ExitCode::Ok);
    assert_eq!(
        before
            .envelope
            .data
            .as_ref()
            .unwrap()
            .str_of("state_hash")
            .unwrap(),
        hash
    );
    let pre = call("survive.pre");
    assert_eq!(pre.exit, ExitCode::Ok, "{:?}", pre.envelope.error);
    let after = call("survive");
    assert_eq!(
        after
            .envelope
            .data
            .as_ref()
            .unwrap()
            .get("armed")
            .and_then(Value::as_bool),
        Some(true)
    );
    server.stop();
}

/// The job's `post` as main.rs builds it from the plist argv: only the ids the argv carries (no helperd plist here).
fn post_cfg(rig: &Rig) -> Config {
    let args = survive::post_args(&rig.cfg);
    let id = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse::<u32>().ok())
    };
    let mut cfg = rig.cfg.clone();
    cfg.owner_uid = id("--owner-uid");
    cfg.svc_uid = id("--svc-uid");
    cfg.svc_gid = id("--svc-gid");
    survive::fill_owner(&mut cfg);
    cfg
}

#[test]
fn the_job_carries_the_owner_so_an_owner_module_passes_after_a_reboot() {
    // Round-5 review #2 (2026-12-14): the argv had no --owner-uid, so every module without a root grant was refused
    // and the survival check was red on the shipped presets.
    let rig = Rig::new();
    let (code, _) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::Ok);
    let plist = std::fs::read_to_string(survive::plist_path(&rig.cfg)).unwrap();
    let uid = rig.cfg.owner_uid.unwrap();
    assert!(
        plist.contains(&format!(
            "<string>--owner-uid</string>\n    <string>{uid}</string>"
        )),
        "{plist}"
    );
    let cfg = post_cfg(&rig);
    rig.boot(200, 600);
    assert_eq!(survive::post(&cfg), 0);
    let (_, doc) = survive::latest_report(&cfg).unwrap();
    assert_eq!(doc.str_of("verdict").as_deref(), Some("PASS"), "{doc:?}");
}

/// A job armed by 0.1.52: its argv has no --owner-uid.
fn old_job_post(rig: &Rig, helperd_plist: bool) -> Value {
    let (code, _) = survive::pre(&rig.cfg, "server");
    assert_eq!(code, ExitCode::Ok);
    let uid = rig.cfg.owner_uid.unwrap();
    if helperd_plist {
        let dir = &rig.cfg.launch_daemons;
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("co.boldos.helperd.plist"),
            format!(
                "<plist><dict><key>ProgramArguments</key><array>\n    <string>/Library/BoldOS/current/bin/bold-helperd</string>\n    <string>--owner-uid</string><string>{uid}</string>\n    <string>--web-uid</string><string>7</string>\n  </array></dict></plist>\n"
            ),
        )
        .unwrap();
    }
    let mut cfg = rig.cfg.clone();
    cfg.owner_uid = None;
    survive::fill_owner(&mut cfg);
    rig.boot(200, 600);
    assert_eq!(survive::post(&cfg), 0);
    survive::latest_report(&cfg).unwrap().1
}

#[test]
fn a_job_armed_by_0_1_52_finds_the_owner_in_helperds_plist() {
    let rig = Rig::new();
    let doc = old_job_post(&rig, true);
    assert_eq!(doc.str_of("verdict").as_deref(), Some("PASS"), "{doc:?}");
}

#[test]
fn with_no_owner_anywhere_an_owner_module_is_red() {
    // Negative control: no --owner-uid and no helperd plist, so the owner module is refused and post fails.
    let rig = Rig::new();
    let doc = old_job_post(&rig, false);
    assert_eq!(doc.str_of("verdict").as_deref(), Some("FAIL"));
    assert_eq!(Rig::failing(&doc), ["checks"]);
}

/// `status` names a dead service of the root tree, and says nothing of the services when one supervisor is silent. With
/// FileVault (the disk is open long after the start) a missing shutdown is not yet a hard stop.
#[test]
fn the_last_restart_counts_every_tree_and_waits_for_the_disk() {
    let mut rig = Rig::new();
    let r = rig.root.display().to_string();
    rig.cfg.last = rig.root.join("last");
    let now = bold_proto::time::now_s() as i64;
    let line = |at: i64| {
        let t = bold_proto::time::fmt_ts(at * 1000);
        let month = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ][t[5..7].parse::<usize>().unwrap() - 1];
        format!(
            "reboot time   Fri {month} {} {} {}\\n",
            &t[8..10],
            &t[..4],
            &t[11..16]
        )
    };
    let boot = now - 9 * 3600;
    script(
        &rig.root.join("last"),
        &format!("printf '{}{}'\n", line(boot), line(boot - 7200)),
    );
    rig.boot(boot, 500);
    std::fs::create_dir_all(&rig.cfg.run).unwrap();
    script(
        &rig.root.join("sup"),
        &format!(
            "case \"$*\" in *'--tree root'*) cat '{r}/root.json';; *) cat '{r}/sup.json';; esac\n"
        ),
    );
    rig.set(
        "state/registry/root.json",
        r#"{"rows":[{"id":"battery"},{"id":"cpu-ledger"}]}"#,
    );
    rig.set(
        "root.json",
        r#"{"children":[{"id":"battery","state":"failed"}]}"#,
    );
    let v = bold_helperd::restart::view(&rig.cfg).unwrap();
    let down: Vec<_> = v
        .items("not_running")
        .filter_map(|c| Some(format!("{} {}", c.str_of("id")?, c.str_of("state")?)))
        .collect();
    assert_eq!(down, ["battery failed", "cpu-ledger absent"]);
    assert_eq!(v.str_of("cause").as_deref(), Some("unknown"), "{v:?}");
    assert!(v.str_of("detail").unwrap().contains("ask again"), "{v:?}");
    // The root supervisor does not answer: not "all are back".
    std::fs::remove_file(rig.root.join("root.json")).unwrap();
    let v = bold_helperd::restart::view(&rig.cfg).unwrap();
    assert!(
        v.field("not_running").is_none_or(|x| x.as_arr().is_none()),
        "{v:?}"
    );
}
