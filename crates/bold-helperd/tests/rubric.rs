//! The owner's rubric (`docs/parts/disk.md`, "The rubric"): `disk.rubric` prints the one in force; `disk.rubric.set`
//! refuses an unknown key and keeps the last good one, raises `rev` and keeps the old revision; a `never` rule beats a
//! clear win; a new `auto` rule is asked (exit 3); removing one is free; an `auto` rule lets go what no other rule does.

use bold_helperd::dispatch::handle;
use bold_helperd::policy::{Class, Peer};
use bold_helperd::{Config, Ctx};
use bold_proto::json::{self, obj, Value};
use bold_proto::{Caller, ExitCode, Request, Response};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const GB: u64 = 1_000_000_000;

fn call(ctx: &Ctx, verb: &str, args: Value) -> Response {
    let req = Request {
        id: "t".to_string(),
        verb: verb.to_string(),
        args,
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
    handle(ctx, peer, &req)
}

fn set(ctx: &Ctx, text: &str) -> Response {
    call(
        ctx,
        "disk.rubric.set",
        obj(vec![("rubric", json::parse(text).unwrap())]),
    )
}

fn target(dir: &Path, ago: u64) {
    fs::create_dir_all(dir.join("debug")).unwrap();
    fs::write(
        dir.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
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
        .arg(dir)
        .args(["-exec", "touch", "-h", "-t", stamp.trim(), "{}", "+"])
        .status()
        .unwrap();
    assert!(st.success());
}

/// (verdict with rule, why, rubric id, the first term's source) of the candidate whose path ends with `tail`.
fn verdict(ctx: &Ctx, tail: &str) -> (String, String, String, String) {
    let r = call(ctx, "disk.proposals", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let d = r.envelope.data.unwrap();
    let c = d
        .field("candidates")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .find(|c| c.str_of("path").is_some_and(|p| p.ends_with(tail)))
        .cloned()
        .unwrap_or_else(|| panic!("no {tail}"));
    let mut v = c.str_of("verdict").unwrap();
    if let Some(r) = c.str_of("rule") {
        v = format!("{v} {r}");
    }
    let src = c
        .field("terms")
        .and_then(Value::as_arr)
        .and_then(|t| t.first())
        .and_then(|t| t.str_of("src"))
        .unwrap_or_default();
    (
        v,
        c.str_of("why").unwrap(),
        c.str_of("rubric").unwrap(),
        src,
    )
}

#[test]
fn the_rubric_is_checked_versioned_and_an_auto_rule_is_asked() {
    let root = std::env::temp_dir().join(format!("bh-rubric-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    let ctx = Ctx::open(cfg).unwrap();
    let home = root.join("state/test-owner-home");
    target(&home.join("git/app/target"), 20 * 86_400);
    target(&home.join("git/fresh/target"), 0);
    fs::write(
        root.join("state/test-room.json"),
        format!(
            "{{\"disk_free\":{},\"disk_total\":{}}}",
            500 * GB,
            1000 * GB
        ),
    )
    .unwrap();
    // The owner turned the automatic cleanup on: it is off by default, and an `auto` verdict then reads `propose`.
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"clear-wins\"}}",
    )
    .unwrap();
    let file = root.join("state/disk/rubric.json");

    // The built-in one, in the file's form.
    let r = call(&ctx, "disk.rubric", obj(vec![]));
    let d = r.envelope.data.unwrap();
    assert_eq!(d.str_of("id").as_deref(), Some("builtin#1"));
    assert_eq!(
        d.field("rubric")
            .and_then(|x| x.field("weights"))
            .and_then(|w| w.num_of("dead")),
        Some(40.0)
    );
    assert_eq!(verdict(&ctx, "git/app/target").0, "auto CW4");

    // An unknown key: refused, nothing written.
    let r = set(&ctx, r#"{"v":1,"weights":{"dead":10,"freshness":3}}"#);
    assert_eq!(r.exit, ExitCode::Usage, "{:?}", r.envelope);
    assert!(r.envelope.error.unwrap().contains("weights.freshness"));
    // An absolute path outside home: no candidate is there, so the rule would protect nothing. Refused too.
    let r = set(
        &ctx,
        r#"{"v":1,"rules":[{"when":{"under":"/git/app"},"then":"never"}]}"#,
    );
    assert_eq!(r.exit, ExitCode::Usage, "{:?}", r.envelope);
    // A full path in home without its first slash: it would be read as a folder in home, and protect nothing.
    let home = ctx.cfg.state.join("test-owner-home");
    let slashless = home.to_str().unwrap().trim_start_matches('/');
    let r = set(
        &ctx,
        &format!(r#"{{"v":1,"rules":[{{"when":{{"under":"{slashless}/git"}},"then":"never"}}]}}"#),
    );
    assert_eq!(r.exit, ExitCode::Usage, "{:?}", r.envelope);
    assert!(!file.exists());

    // Weights and a never rule are free: rev 1; the never rule beats CW4; the terms name the rubric.
    let r = set(
        &ctx,
        r#"{"v":1,"weights":{"dead":10},"rules":[{"when":{"under":"git/app"},"then":"never","why":"the app's build is kept warm"}]}"#,
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let (v, why, id, src) = verdict(&ctx, "git/app/target");
    assert_eq!(
        (v.as_str(), id.as_str(), src.as_str()),
        ("never", "rubric#1", "rubric"),
        "{why}"
    );
    assert!(why.starts_with("rubric#1 rule 1: the app's build"), "{why}");

    // Without the never rule CW4 would apply again: asked, and the rule stays in force.
    let r = set(&ctx, r#"{"v":1,"weights":{"dead":10}}"#);
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope);
    assert_eq!(verdict(&ctx, "git/app/target").0, "never");

    // A new auto rule is asked: exit 3, the one in force stays.
    let auto = r#"{"v":1,"rules":[{"when":{"under":"git/fresh","kind":"cargo"},"then":"auto","why":"scratch"}]}"#;
    let r = set(&ctx, auto);
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope);
    let d = call(&ctx, "disk.rubric", obj(vec![]))
        .envelope
        .data
        .unwrap();
    assert_eq!(d.str_of("id").as_deref(), Some("rubric#1"));

    // As if a person had approved it (written in place): the auto rule lets go a target no other rule does.
    let mut with_auto = json::parse(auto).unwrap();
    with_auto.set("rev", json::n(2.0));
    fs::write(&file, json::to_string(&with_auto)).unwrap();
    let (v, why, ..) = verdict(&ctx, "git/fresh/target");
    assert_eq!(v, "auto rubric", "{why}");

    // Removing the auto rule only tightens: free. The revision in force is kept.
    let r = set(&ctx, r#"{"v":1,"weights":{"idle_days":3}}"#);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let d = call(&ctx, "disk.rubric", obj(vec![]))
        .envelope
        .data
        .unwrap();
    assert_eq!(d.str_of("id").as_deref(), Some("rubric#3"));
    let revs: Vec<f64> = d
        .field("revisions")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    assert_eq!(revs, [2.0]);
    assert_eq!(verdict(&ctx, "git/fresh/target").0, "never");
    assert!(home.join("git/app/target").is_dir() && home.join("git/fresh/target").is_dir());
    let _ = fs::remove_dir_all(&root);
}
