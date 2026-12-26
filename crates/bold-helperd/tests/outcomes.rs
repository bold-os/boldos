//! Outcomes (`docs/parts/disk.md`, "Outcomes") with a real cargo: the pass deletes a long-idle target (CW4), cargo
//! builds it again, the next pass writes one `regret`, and from then on the place is a proposal even when CW4 holds
//! again. The regret is written once.
//!
//! Skipped when the test does not run under cargo (no `CARGO`).

use bold_helperd::autoclean::{self, Env};
use bold_helperd::contention::Readings;
use bold_helperd::dispatch::handle;
use bold_helperd::policy::{Class, Peer};
use bold_helperd::{Config, Ctx};
use bold_proto::json::{self, obj, Value};
use bold_proto::{Caller, ExitCode, Request};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const GB: u64 = 1_000_000_000;

fn age(p: &Path, ago: u64) {
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - ago;
    let stamp = Command::new("/bin/date")
        .args(["-r", &when.to_string(), "+%Y%m%d%H%M.%S"])
        .output()
        .unwrap();
    let stamp = String::from_utf8(stamp.stdout).unwrap();
    let st = Command::new("/usr/bin/find")
        .arg(p)
        .args(["-exec", "touch", "-h", "-t", stamp.trim(), "{}", "+"])
        .status()
        .unwrap();
    assert!(st.success());
}

fn calm() -> Readings {
    Readings {
        disk: Some((500 * GB, 1000 * GB)),
        load1: Some(1.0),
        cores: Some(10),
        pressure: Some(1),
        ac: Some(true),
        thermal: Some(0),
        low_power: Some(false),
        input_idle_s: Some(3600),
        io_mbs: Some(1.0),
        builders: Some(vec![]),
    }
}

fn verdict_of(ctx: &Ctx, tail: &str) -> Value {
    let req = Request {
        id: "t".to_string(),
        verb: "disk.proposals".to_string(),
        args: obj(vec![]),
        plan: None,
        caller: Caller::Cli,
        tty: false,
        passphrase: None,
        delegate: None,
    };
    let peer = Peer {
        uid: 4242,
        class: Class::Owner,
        accepted: Instant::now(),
    };
    let r = handle(ctx, peer, &req);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    r.envelope
        .data
        .unwrap()
        .field("candidates")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .find(|c| c.str_of("path").is_some_and(|p| p.ends_with(tail)))
        .cloned()
        .unwrap_or_else(|| panic!("no candidate {tail}"))
}

#[test]
fn a_target_built_again_after_its_delete_is_a_regret_and_then_proposed() {
    let Some(cargo) = std::env::var_os("CARGO").map(PathBuf::from) else {
        return;
    };
    let rustc = cargo.with_file_name("rustc");
    let root = std::env::temp_dir().join(format!("bh-outcomes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    let ctx = Ctx::open(cfg).unwrap();
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"clear-wins\"}}",
    )
    .unwrap();
    let home = root.join("state/test-owner-home");
    let lane = home.join("git/demo");
    fs::create_dir_all(lane.join("src")).unwrap();
    fs::write(
        lane.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(lane.join("src/main.rs"), "fn main() {}\n").unwrap();
    let build = || {
        let st = Command::new(&cargo)
            .args(["build", "--offline", "--quiet"])
            .current_dir(&lane)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("CARGO_HOME", root.join("cargo-home"))
            .env("RUSTC", &rustc)
            .status()
            .unwrap();
        assert!(st.success(), "the demo build failed");
    };
    let target = lane.join("target");
    build();
    age(&target, 20 * 86_400);
    let read = |_: bool| calm();
    let env = Env {
        cooldown: Duration::ZERO,
        measure_min_kb: 0,
        read: &read,
    };
    let due = || fs::write(root.join("state/disk/auto.json"), "{}").unwrap();
    // The pass deletes it (CW4).
    let sm = autoclean::tick(&ctx, &env).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    assert!(!target.exists());
    // cargo builds it again: the next pass finds one regret, and the place is proposed.
    build();
    due();
    autoclean::tick(&ctx, &env).unwrap();
    let out = fs::read_to_string(root.join("state/disk/outcomes.jsonl")).unwrap();
    let regrets: Vec<Value> = out.lines().map(|l| json::parse(l).unwrap()).collect();
    assert_eq!(regrets.len(), 1, "{out}");
    assert_eq!(regrets[0].str_of("kind").as_deref(), Some("regret"));
    assert_eq!(regrets[0].str_of("rule").as_deref(), Some("CW4"));
    // Idle 20 days again: CW4 would hold, but the regret makes it a proposal, and the rank has its term.
    age(&target, 20 * 86_400);
    due();
    let sm = autoclean::tick(&ctx, &env).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(0.0), "{sm:?}");
    assert!(target.is_dir());
    let c = verdict_of(&ctx, "git/demo/target");
    assert_eq!(c.str_of("verdict").as_deref(), Some("propose"), "{c:?}");
    assert!(c.str_of("why").unwrap().starts_with("regret"), "{c:?}");
    let terms = c.field("terms").and_then(Value::as_arr).unwrap();
    assert!(
        terms
            .iter()
            .any(|t| t.str_of("t").as_deref() == Some("regret")),
        "{c:?}"
    );
    // Written once.
    let out = fs::read_to_string(root.join("state/disk/outcomes.jsonl")).unwrap();
    assert_eq!(out.lines().count(), 1, "{out}");
    let _ = fs::remove_dir_all(&root);
}

/// A build can make the target again while the pass still waits for the volume (the cooldown), before the record of the
/// delete is written. That is a regret too.
#[test]
fn a_target_built_again_before_the_pass_records_its_delete_is_a_regret() {
    let root = std::env::temp_dir().join(format!("bh-outcomes-soon-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    let ctx = Ctx::open(cfg).unwrap();
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"clear-wins\"}}",
    )
    .unwrap();
    let target = root.join("state/test-owner-home/git/demo/target");
    let build = || {
        fs::create_dir_all(target.join("debug/incremental/demo-1")).unwrap();
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
        fs::write(target.join("CACHEDIR.TAG"), tag).unwrap();
        fs::write(target.join(".rustc_info.json"), "{}").unwrap();
    };
    build();
    age(&target, 20 * 86_400);
    // The readings after the delete: the build comes first, and the record more than a second later.
    let read = |_: bool| {
        if !target.exists() {
            build();
            std::thread::sleep(Duration::from_millis(2100));
        }
        calm()
    };
    let env = Env {
        cooldown: Duration::ZERO,
        measure_min_kb: 0,
        read: &read,
    };
    let sm = autoclean::tick(&ctx, &env).unwrap();
    assert_eq!(sm.num_of("deleted"), Some(1.0), "{sm:?}");
    let c = verdict_of(&ctx, "git/demo/target");
    let out = fs::read_to_string(root.join("state/disk/outcomes.jsonl")).unwrap_or_default();
    assert_eq!(out.lines().count(), 1, "{c:?}");
    let _ = fs::remove_dir_all(&root);
}
