//! The `boldos` binary against a fake helper (canned responses in tests/fixtures) and the contract.

mod common;

use bold_proto::json;
use bold_proto::{Event, ExitCode, VerifyLine};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixtures(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn boldos(fake: Option<&Path>, args: &[&str]) -> Output {
    let mut c = common::boldos_bin();
    c.args(args)
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .env("BOLD_EVENTS_DIR", fixtures("events"));
    if let Some(d) = fake {
        c.env("BOLD_TEST_FAKE_HELPER", d);
    }
    c.output().unwrap()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn verbs_come_from_the_helper_and_events_from_the_files() {
    let dir = fixtures("ok");
    let st = boldos(Some(&dir), &["status", "--json"]);
    assert_eq!(code(&st), 0);
    let v = json::parse(out(&st).trim()).unwrap();
    assert_eq!(
        v.get("ok").and_then(json::Value::as_bool),
        Some(true),
        "status prints one JSON object"
    );

    let ver = boldos(Some(&dir), &["verify", "--json"]);
    assert_eq!(code(&ver), 0);
    let lines: Vec<VerifyLine> = out(&ver)
        .lines()
        .map(|l| VerifyLine::parse(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "verify prints one verify line per check");

    let plain = boldos(Some(&dir), &["plan"]);
    assert_eq!(code(&plain), 0);
    assert!(out(&plain).contains("next: boldos apply --plan p_7f3a"));

    // events and timeline read the event files and need no helper at all.
    let ev = boldos(None, &["events", "--json"]);
    assert_eq!(code(&ev), 0);
    let text = out(&ev);
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 5, "four events, then the meta line");
    for r in &rows[..4] {
        Event::parse(r).unwrap();
    }
    assert!(json::parse(rows[4]).unwrap().get("next_cursor").is_some());
    assert_eq!(code(&boldos(None, &["timeline", "--json"])), 0);
}

#[test]
fn logs_and_svc_words_reach_the_helper_and_take_json() {
    let dir = fixtures("ok");
    let text = boldos(Some(&dir), &["logs", "demo", "--limit", "2"]);
    assert_eq!(code(&text), 0);
    let o = out(&text);
    assert!(
        o.contains("first\nsecond\n") && o.contains("older lines are left out"),
        "{o}"
    );
    let j = boldos(Some(&dir), &["logs", "demo", "--json"]);
    let v = json::parse(out(&j).trim()).unwrap();
    assert_eq!(
        v.get("data")
            .unwrap()
            .get("lines")
            .and_then(json::Value::as_arr)
            .unwrap()
            .len(),
        2
    );
    let svc = boldos(Some(&dir), &["svc", "restart", "demo", "--json"]);
    assert_eq!(code(&svc), 0);
    assert_eq!(
        json::parse(out(&svc).trim())
            .unwrap()
            .str_of("action")
            .as_deref(),
        Some("svc.restart")
    );
    // Negative control: the row id is checked before the helper is asked, and `svc` alone is not a command.
    assert_eq!(code(&boldos(Some(&dir), &["logs", "../etc"])), 64);
    assert_eq!(code(&boldos(Some(&dir), &["svc", "restart"])), 64);
    assert_eq!(code(&boldos(Some(&dir), &["svc", "nuke", "demo"])), 64);
}

#[test]
fn a_failing_verify_exits_2() {
    let o = boldos(Some(&fixtures("verify-red")), &["verify", "--json"]);
    assert_eq!(code(&o), ExitCode::VerifyFailed.code());
    assert!(out(&o).contains(r#""ok":false"#));
}

#[test]
fn no_helper_exits_6_and_says_so_in_json() {
    let o = boldos(None, &["status", "--json"]);
    assert_eq!(code(&o), ExitCode::HelperUnreachable.code());
    let v = json::parse(out(&o).trim()).unwrap();
    assert_eq!(v.get("ok").and_then(json::Value::as_bool), Some(false));
    assert!(v.str_of("error").unwrap().contains("helper unreachable"));
    // A fake directory with no canned answer is an internal error, never exit 1.
    let missing = boldos(Some(&fixtures("verify-red")), &["status"]);
    assert_eq!(code(&missing), ExitCode::Internal.code());
}

#[test]
fn bad_usage_exits_64() {
    for args in [
        &[][..],
        &["frobnicate"],
        &["status", "--nope"],
        &["events", "--after", "junk"],
        &["events", "--limit", "x"],
        &["schema", "nope"],
        &["skill", "nope"],
    ] {
        assert_eq!(code(&boldos(Some(&fixtures("ok")), args)), 64, "{args:?}");
    }
    assert_eq!(code(&boldos(None, &["--help"])), 0);
}

#[test]
fn committed_schemas_match_the_code_and_drift_exits_2() {
    let committed = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/schemas");
    let ok = boldos(None, &["schema", "--check", committed.to_str().unwrap()]);
    assert_eq!(
        code(&ok),
        0,
        "docs/schemas is stale: run `boldos schema --write docs/schemas`"
    );

    let tmp = std::env::temp_dir().join(format!("boldos-schema-drift-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    for e in std::fs::read_dir(&committed).unwrap() {
        let p = e.unwrap().path();
        std::fs::copy(&p, tmp.join(p.file_name().unwrap())).unwrap();
    }
    let ec = tmp.join("exit-codes.json");
    let text = std::fs::read_to_string(&ec).unwrap();
    std::fs::write(&ec, text.replace("\"integer\"", "\"number\"")).unwrap();
    let drift = boldos(None, &["schema", "--check", tmp.to_str().unwrap()]);
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(code(&drift), ExitCode::VerifyFailed.code());

    let skill = boldos(None, &["skill"]);
    assert_eq!(code(&skill), 0);
    assert!(out(&skill).starts_with("---\nname: boldos"));
}

#[test]
fn setup_checks_the_answers_then_needs_a_terminal() {
    let dir = std::env::temp_dir().join(format!("boldos-answers-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let good = dir.join("good.json");
    std::fs::write(
        &good,
        r#"{"format":"boldos.answers/1","preset":"server","filevault":"keep","apps":[]}"#,
    )
    .unwrap();
    let bad = dir.join("bad.json");
    std::fs::write(
        &bad,
        r#"{"format":"boldos.answers/1","preset":"server","filevault":"keep","password":"x"}"#,
    )
    .unwrap();
    // A bad file is a usage error, with or without a terminal.
    assert_eq!(
        code(&boldos(
            None,
            &["setup", "--answers", bad.to_str().unwrap()]
        )),
        64
    );
    assert_eq!(code(&boldos(None, &["setup"])), 64);
    // No terminal (the test's stdin is closed): exit 3 with the exact words for the human.
    let o = boldos(
        None,
        &["setup", "--answers", good.to_str().unwrap(), "--json"],
    );
    assert_eq!(code(&o), 3);
    let v = json::parse(out(&o).trim()).unwrap();
    let ask = v.get("ask_user").unwrap();
    assert_eq!(ask.str_of("where").as_deref(), Some("own_terminal"));
    assert!(ask
        .str_of("run")
        .unwrap()
        .starts_with("sudo boldos setup --answers "));
    // The passphrase verb asks on a terminal too, and never takes the passphrase in argv.
    let p = boldos(None, &["approval", "passphrase", "set", "--json"]);
    assert_eq!(code(&p), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skill_install_writes_the_whole_skill_to_a_temp_home_and_is_idempotent() {
    let home = std::env::temp_dir().join(format!("boldos-cli-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    // The first `claude` that is looked for: so the test never runs a real one.
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    let claude = home.join(".local/bin/claude");
    let entry = r#"{"mcpServers":{"boldos":{"command":"/usr/local/bin/boldos","args":["mcp"]}}}"#;
    let fake = format!("#!/bin/sh\n[ \"$2\" = add ] && t='{entry}' || t='{{}}'\necho \"$t\" > \"$HOME/.claude.json\"\n");
    std::fs::write(&claude, fake).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&claude, mode).unwrap();
    let mcp = |v: &json::Value| {
        let list = v.get("data").unwrap().items("mcp");
        list.filter_map(|m| m.str_of("state")).collect::<Vec<_>>()
    };
    let run = |extra: &[(&str, &str)], args: &[&str]| {
        let mut c = common::boldos_bin();
        c.args(args)
            .env("HOME", &home)
            .env_remove("SUDO_USER")
            .env_remove("SUDO_UID");
        for (k, v) in extra {
            c.env(k, v);
        }
        c.output().unwrap()
    };
    let o = run(&[], &["skill", "install", "--json"]);
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    let v = json::parse(out(&o).trim()).unwrap();
    let written = v
        .get("data")
        .unwrap()
        .get("written")
        .and_then(json::Value::as_arr)
        .unwrap()
        .len();
    assert_eq!(written, 11, "five files in two places, and CLAUDE.md");
    assert_eq!(mcp(&v), ["added"]);
    let printed = out(&run(&[], &["skill"]));
    for dir in [".claude/skills/boldos", ".agents/skills/boldos"] {
        assert_eq!(
            std::fs::read_to_string(home.join(dir).join("SKILL.md")).unwrap(),
            printed
        );
        assert!(home
            .join(dir)
            .join("references/apps-and-models.md")
            .is_file());
        assert!(home.join(dir).join("references/door-b.md").is_file());
        assert!(home.join(dir).join("hooks/post-tool-use.sh").is_file());
    }
    let again = json::parse(out(&run(&[], &["skill", "install", "--json"])).trim()).unwrap();
    assert_eq!(
        again.get("changed").and_then(json::Value::as_bool),
        Some(false)
    );
    assert_eq!(mcp(&again), ["unchanged"]);
    let gone = json::parse(out(&run(&[], &["skill", "remove", "--json"])).trim()).unwrap();
    assert_eq!(mcp(&gone), ["removed"]);
    let left = gone.get("data").unwrap().get("left").cloned();
    assert_eq!(left, Some(json::arr(vec![])));
    assert!(!home.join(".claude/skills/boldos").exists());
    // Control: under sudo it refuses with exit 4 and writes nothing new.
    let other = std::env::temp_dir().join(format!("boldos-cli-home2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&other);
    std::fs::create_dir_all(&other).unwrap();
    let o = run(
        &[("SUDO_USER", "someone"), ("HOME", other.to_str().unwrap())],
        &["skill", "install"],
    );
    assert_eq!(code(&o), 4);
    assert!(std::fs::read_dir(&other).unwrap().next().is_none());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&other);
}

/// `plugin verify` as helperd runs it: the receipts come in `BOLD_PLUGIN_RECEIPTS`, so a child that cannot reach the
/// helper still checks each plugin. Without the variable it asks the helper, and with none it gives no plugin line.
#[test]
fn plugin_verify_takes_the_receipts_helperd_passes_in() {
    let home = std::env::temp_dir().join(format!("boldos-cli-pv-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let no_helper = home.join("no-helper");
    let run = |receipts: Option<&str>| {
        let mut c = common::boldos_bin();
        c.args(["plugin", "verify", "--json"])
            .env("HOME", &home)
            .env("BOLD_TEST_FAKE_HELPER", &no_helper)
            .env_remove("BOLD_PLUGIN_RECEIPTS")
            .env_remove("SUDO_USER")
            .env_remove("SUDO_UID");
        if let Some(r) = receipts {
            c.env("BOLD_PLUGIN_RECEIPTS", r);
        }
        c.output().unwrap()
    };
    let r = r#"[{"v":1,"kind":"plugin","id":"kopia-watch","version":"1","sha256":"00"}]"#;
    let o = run(Some(r));
    let lines: Vec<VerifyLine> = out(&o)
        .lines()
        .map(|l| VerifyLine::parse(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.module == "plugin:kopia-watch" && l.check == "tree"),
        "{lines:?}"
    );
    // The control: no variable, no helper, no plugin line.
    let o = run(None);
    assert_ne!(code(&o), 0);
    assert!(!out(&o).contains("plugin:kopia-watch"), "{}", out(&o));
    let o = run(Some("{}"));
    assert_eq!(code(&o), ExitCode::Usage.code(), "{}", out(&o));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn secret_run_works_beside_a_variable_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let odd = std::ffi::OsStr::from_bytes(b"caf\xe9");
    let o = common::boldos_bin()
        .args(["secret", "run", "--", "/usr/bin/printenv", "API_KEY"])
        .env("BOLD_TEST_FAKE_HELPER", fixtures("ok"))
        .env("API_KEY", "bold://demo")
        .env("ODD", odd)
        .env(odd, "x")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        (code(&o), out(&o).as_str()),
        (0, "[secret:demo]\n"),
        "{err}"
    );
}

#[test]
fn the_staged_scan_reads_a_link_that_became_a_file() {
    let d = std::env::temp_dir().join(format!("bstaged{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let run = |mut program: Command, args: &[&str]| {
        program
            .args(args)
            .current_dir(&d)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap()
    };
    let git = |args: &[&str]| {
        assert!(
            run(Command::new("git"), args).status.success(),
            "git {args:?}"
        )
    };
    git(&["init", "-q"]);
    std::os::unix::fs::symlink("elsewhere", d.join("conf")).unwrap();
    git(&["add", "conf"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@localhost",
        "commit",
        "-qm",
        "link",
    ]);
    std::fs::remove_file(d.join("conf")).unwrap();
    let key = format!("ghp_{}", "Zz9".repeat(12));
    std::fs::write(d.join("conf"), format!("API_KEY={key}\n")).unwrap();
    git(&["add", "conf"]);
    let o = run(
        common::boldos_bin(),
        &["secret", "scan", "--staged", "--json"],
    );
    let _ = std::fs::remove_dir_all(&d);
    assert_eq!(code(&o), ExitCode::VerifyFailed.code(), "{}", out(&o));
    assert!(!out(&o).contains(&key));
}

/// The verify of an agent and the verify of the command line have the same red line for a kept command.
#[test]
fn a_verify_over_mcp_has_the_kept_commands() {
    use std::io::Write;
    let home = std::env::temp_dir().join(format!("boldos-mcp-keep-{}", std::process::id()));
    // A plist that cannot be read is red, and launchctl is not asked for it.
    let agents = home.join("Library/LaunchAgents");
    let bot = format!("{}bot.plist", bold_proto::paths::KEEP_AGENT_PREFIX);
    std::fs::create_dir_all(agents.join(bot)).unwrap();
    let mut c = common::boldos_bin()
        .arg("mcp")
        .env("BOLD_TEST_FAKE_HELPER", fixtures("ok"))
        .env("HOME", &home)
        .env_remove("SUDO_USER")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let calls = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verify","arguments":{"module":"power"}}}"#,
        "\n",
    );
    c.stdin.take().unwrap().write_all(calls.as_bytes()).unwrap();
    let text = out(&c.wait_with_output().unwrap());
    let _ = std::fs::remove_dir_all(&home);
    let answers: Vec<(Option<f64>, bool)> = text
        .lines()
        .map(|l| {
            let v = json::parse(l).unwrap();
            let sc = v.get("result").unwrap().get("structuredContent").unwrap();
            let checks = sc.get("envelope").unwrap();
            let keep = checks
                .items("checks")
                .any(|c| c.str_of("module").as_deref() == Some("keep"));
            (sc.num_of("exit"), keep)
        })
        .collect();
    // The verify of one module has no such line, as on the command line.
    assert_eq!(answers, [(Some(2.0), true), (Some(0.0), false)], "{text}");
}

/// Every test starts `boldos` through `common::boldos_bin`, which names a helper socket that does not exist.
#[test]
fn no_test_starts_boldos_past_the_common_helper() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    for f in std::fs::read_dir(dir).unwrap() {
        let p = f.unwrap().path();
        if p.extension().is_some_and(|e| e == "rs") {
            let direct = concat!("CARGO_BIN_", "EXE_boldos");
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(!text.contains(direct), "{}", p.display());
        }
    }
}
