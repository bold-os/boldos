//! The real `boldos` binary against a real helperd server on real sockets (the server runs in this
//! process, on fixture modules that write only under a temp directory). No fake helper is involved.

mod common;

use bold_helperd::{Config, Server};
use bold_proto::json;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Output;

fn boldos(sock: &Path, args: &[&str]) -> Output {
    common::boldos_bin()
        .args(args)
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .env("BOLD_SOCKET", sock)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn the_cli_reaches_helperd_over_the_socket() {
    let root: PathBuf = std::env::temp_dir().join(format!("bc{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let modules =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../bold-helperd/tests/fixtures/modules");
    let mut cfg = Config::under(&root, &modules);
    cfg.test_mode = true;
    let server = Server::start(cfg).unwrap().reconciled();
    let owner = server.socket();

    let status = boldos(&owner, &["status", "--json"]);
    assert_eq!(status.status.code(), Some(0));
    let v = json::parse(text(&status).trim()).unwrap();
    assert_eq!(
        v.get("data").unwrap().str_of("preset").as_deref(),
        Some("server")
    );

    // A red verify line from the fixtures is exit 2, one line per check.
    let verify = boldos(&owner, &["verify", "--json"]);
    assert_eq!(verify.status.code(), Some(2));
    assert!(text(&verify)
        .lines()
        .all(|l| bold_proto::VerifyLine::parse(l).is_ok()));

    // plan, then apply by plan id, then verify is green: the whole path through the socket.
    let plan = boldos(&owner, &["plan", "--json"]);
    let pid = json::parse(text(&plan).trim())
        .unwrap()
        .str_of("plan")
        .unwrap();
    assert_eq!(
        boldos(&owner, &["apply", "--plan", &pid]).status.code(),
        Some(0)
    );
    assert_eq!(boldos(&owner, &["verify"]).status.code(), Some(0));

    // Tier 2 from a CLI with no terminal: exit 3 and the exact words for the human.
    let ask = boldos(&owner, &["module", "repair", "disruptive"]);
    assert_eq!(ask.status.code(), Some(3));
    assert!(
        text(&ask).contains("run: sudo boldos approval ok module-repair-disruptive_"),
        "{}",
        text(&ask)
    );
    assert!(text(&ask).contains("\n  expires: 20"), "{}", text(&ask));
    // The same in JSON: one ask_user object, the four keys, `expires` set for an approval.
    let ask = boldos(&owner, &["module", "repair", "disruptive", "--json"]);
    assert_eq!(ask.status.code(), Some(3));
    let a = json::parse(text(&ask).trim()).unwrap();
    let a = a.get("ask_user").unwrap();
    for k in ["why", "run", "where", "expires"] {
        assert!(a.str_of(k).is_some(), "ask_user.{k} in {a:?}");
    }

    // `boldos mcp` over stdio against the same helperd: a Tier 2 call returns the ask_user and does not run.
    let mut child = common::boldos_bin()
        .arg("mcp")
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .env("BOLD_SOCKET", &owner)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let mut rpc = |msg: &str| -> json::Value {
        writeln!(stdin, "{msg}").unwrap();
        json::parse(&lines.next().unwrap().unwrap()).unwrap()
    };
    let init = rpc(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    );
    assert_eq!(
        init.get("result")
            .unwrap()
            .get("serverInfo")
            .unwrap()
            .str_of("name")
            .as_deref(),
        Some("boldos")
    );
    let list = rpc(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let tools = list
        .get("result")
        .unwrap()
        .get("tools")
        .and_then(json::Value::as_arr)
        .unwrap();
    // Every verb the table marks for MCP: not `secret.resolve` (it returns a secret value, R1.3), nor the plugin
    // changes (only the command line installs or trusts a plugin). The rig records no plugin, so no plugin tools.
    let mcp = bold_proto::VERBS.iter().filter(|v| v.surfaces.mcp).count();
    assert_eq!(tools.len(), mcp);
    let tier2 = rpc(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"module_repair","arguments":{"module":"disruptive"}}}"#,
    );
    let res = tier2.get("result").unwrap();
    let sc = res.get("structuredContent").unwrap();
    assert_eq!(sc.get("exit").and_then(json::Value::as_i64), Some(3));
    let run = sc
        .get("envelope")
        .unwrap()
        .get("ask_user")
        .unwrap()
        .str_of("run")
        .unwrap();
    assert!(
        run.starts_with("sudo boldos approval ok module-repair-disruptive_"),
        "{run}"
    );
    drop(stdin);
    assert!(
        child.wait().unwrap().success(),
        "the server ends at end of input"
    );

    // No socket at the path: exit 6, as before.
    let none = boldos(&root.join("none.sock"), &["status"]);
    assert_eq!(none.status.code(), Some(6));
    server.stop();
    // The root stays until the next run: `room` is process-global and measures the state volume of the last
    // server started, so deleting it here turns a parallel test's `disk.free` line red.
}

/// `BOLD_TIMING=1` prints one timing line on stderr and only then. Negative control: with the variable unset
/// the same call prints none, and code from before this change prints none either, so the `on` half fails there.
#[test]
fn bold_timing_prints_one_line_only_when_asked() {
    let root: PathBuf = std::env::temp_dir().join(format!("bt{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let modules =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../bold-helperd/tests/fixtures/modules");
    let mut cfg = Config::under(&root, &modules);
    cfg.test_mode = true;
    let server = Server::start(cfg).unwrap().reconciled();
    let owner = server.socket();

    let off = boldos(&owner, &["status", "--json"]);
    assert_eq!(off.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&off.stderr).contains("bold_timing"));

    let on = common::boldos_bin()
        .args(["status", "--json"])
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .env("BOLD_SOCKET", &owner)
        .env("BOLD_TIMING", "1")
        .output()
        .unwrap();
    assert_eq!(on.status.code(), Some(0));
    assert!(json::parse(text(&on).trim()).is_ok());
    let err = String::from_utf8_lossy(&on.stderr).to_string();
    let lines: Vec<&str> = err.lines().filter(|l| l.contains("bold_timing")).collect();
    assert_eq!(lines.len(), 1, "{err}");
    let v = json::parse(lines[0]).unwrap();
    let get = |k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(-1.0);
    let order = [
        "main_entry_wall_us",
        "connect_wall_us",
        "request_written_wall_us",
        "first_byte_wall_us",
        "response_complete_wall_us",
        "exit_wall_us",
    ];
    for w in order.windows(2) {
        assert!(
            get(w[0]) > 0.0 && get(w[1]) >= get(w[0]),
            "{w:?} in {}",
            lines[0]
        );
    }
}

/// R1.3 through the real binary and a real helperd: `secret run` gives the child the value and masks it in the
/// output, `secret redact` and the PostToolUse hook redact it, and nothing the CLI prints holds it.
#[test]
fn secret_run_masks_and_the_cli_never_prints_a_value() {
    let root: PathBuf = std::env::temp_dir().join(format!("bs{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let modules =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../bold-helperd/tests/fixtures/modules");
    let mut cfg = Config::under(&root, &modules);
    cfg.test_mode = true;
    let server = Server::start(cfg).unwrap().reconciled();
    let sock = server.socket();
    let val = "sk-proj-SocketTestValue0123456789abcdefghijKLMNOPQRST";
    let with_stdin = |args: &[&str], input: &str, env: &[(&str, &str)]| {
        let mut c = common::boldos_bin()
            .args(args)
            .env_remove("BOLD_TEST_FAKE_HELPER")
            .env("BOLD_SOCKET", &sock)
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    };
    // A value from a pipe asks a person first (no terminal): exit 3, and nothing is stored.
    let piped = with_stdin(
        &["secret", "add", "openai", "--stdin"],
        &format!("{val}\n"),
        &[],
    );
    assert_eq!(piped.status.code(), Some(3), "{}", text(&piped));
    // The record as the person's approved add would leave it.
    let vault = root.join("state/vault");
    std::fs::create_dir_all(&vault).unwrap();
    let rec = format!(
        r#"{{"v":1,"name":"openai","mode":"inject","value":"{val}","created":"2026-12-16T00:00:00.000Z","rotated":null,"grants":[],"previous":null}}"#
    );
    std::fs::write(vault.join("openai.json"), rec).unwrap();

    let run = with_stdin(
        &[
            "secret",
            "run",
            "--",
            "/bin/sh",
            "-c",
            &format!("test \"$K\" = '{val}' && echo same; echo \"$K\" --json"),
        ],
        "",
        &[("K", "bold://openai")],
    );
    assert_eq!(run.status.code(), Some(0), "{:?}", run);
    assert_eq!(text(&run), "same\n[secret:openai] --json\n");
    // The reader ends first, as in `| head -1`: the command gets the broken pipe and ends (128 + SIGPIPE).
    let mut yes = common::boldos_bin()
        .args(["secret", "run", "--", "/usr/bin/yes"])
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .env("BOLD_SOCKET", &sock)
        .env("K", "bold://openai")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 2];
    std::io::Read::read_exact(&mut yes.stdout.take().unwrap(), &mut first).unwrap();
    let ended = (0..600).find_map(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        yes.try_wait().unwrap()
    });
    let _ = yes.kill();
    assert_eq!(ended.and_then(|st| st.code()), Some(141));
    let red = with_stdin(&["secret", "redact"], &format!("a {val} b"), &[]);
    assert_eq!(text(&red), "a [secret:openai] b");
    let hook_in = format!(
        r#"{{"tool_name":"Bash","tool_response":{{"stdout":"{val}","stderr":"","interrupted":false,"isImage":false}}}}"#
    );
    let hook = with_stdin(&["secret", "hook"], &hook_in, &[]);
    assert!(text(&hook).contains("[secret:openai]"), "{}", text(&hook));
    for args in [
        &["secret", "list", "--json"][..],
        &["secret", "peek", "openai", "--json"],
        &["secret", "resolve", "openai"],
        &["secret", "resolve", "openai", "--json"],
    ] {
        let o = boldos(&sock, args);
        let all = format!("{}{}", text(&o), String::from_utf8_lossy(&o.stderr));
        assert!(!all.contains(val), "{args:?}: {all}");
    }
    assert_eq!(
        boldos(&sock, &["secret", "resolve", "openai"])
            .status
            .code(),
        Some(64)
    );
    for o in [&piped, &run, &red, &hook] {
        assert!(!String::from_utf8_lossy(&o.stderr).contains(val));
    }
    server.stop();
    // The root stays until the next run: `room` is process-global and measures the state volume of the last
    // server started, so deleting it here turns a parallel test's `disk.free` line red.
}
