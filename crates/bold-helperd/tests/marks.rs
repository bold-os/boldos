//! `disk.mark` (`docs/parts/disk.md`, "Marks") on real git: `keep` beats every rule and band, a worktree's mark covers
//! its target, `expendable` makes a clear win (CW0), a proved mark survives a call with no proof (exit 3), and
//! `expendable` on a class `disk.clean` asks for rises. Nothing is deleted.
//!
//! Skipped when this Mac has no git to run.

use bold_helperd::dispatch::handle;
use bold_helperd::policy::{Class, Peer, Proof};
use bold_helperd::{Config, Ctx};
use bold_proto::json::{obj, s, Value};
use bold_proto::{Caller, ExitCode, Request, Response};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const GB: u64 = 1_000_000_000;

fn git(gitx: &Path, root: &Path, dir: &Path, args: &[&str]) {
    let st = Command::new(gitx)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "init.defaultBranch=main",
            "-C",
        ])
        .arg(dir)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

fn target(dir: &Path) {
    fs::create_dir_all(dir.join("debug/incremental/demo-1")).unwrap();
    fs::write(
        dir.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
}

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

fn verdicts(ctx: &Ctx) -> HashMap<String, String> {
    let r = call(ctx, "disk.proposals", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    r.envelope
        .data
        .unwrap()
        .field("candidates")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .map(|c| {
            let path = c.str_of("path").unwrap();
            let key = path.split("/git/").nth(1).unwrap_or(&path).to_string();
            let mut v = c.str_of("verdict").unwrap();
            if let Some(r) = c.str_of("rule") {
                v = format!("{v} {r}");
            }
            (key, v)
        })
        .collect()
}

/// The place id of the path that ends with `tail`, from the disk report.
fn place(ctx: &Ctx, tail: &str) -> String {
    let r = call(ctx, "disk", obj(vec![]));
    r.envelope
        .data
        .as_ref()
        .and_then(|d| d.field("places").and_then(Value::as_arr))
        .and_then(|a| {
            a.iter()
                .find(|p| p.str_of("path").is_some_and(|x| x.ends_with(tail)))
                .and_then(|p| p.str_of("place"))
        })
        .unwrap_or_else(|| panic!("no place {tail}: {:?}", r.envelope))
}

fn mark(ctx: &Ctx, place: &str, m: &str) -> Response {
    call(
        ctx,
        "disk.mark",
        obj(vec![
            ("place", s(place)),
            ("mark", s(m)),
            ("why", s("test-reason")),
        ]),
    )
}

#[test]
fn marks_beat_the_rules_and_a_proved_mark_holds() {
    let Some(gitx) = bold_helperd::disk::git_exe() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("bh-marks-{}", std::process::id()));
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
    let app = home.join("git/app");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(home.join("git/app-wt")).unwrap();
    let remote = root.join("remote.git");
    git(&gitx, &root, &root, &["init", "-q", "--bare", "remote.git"]);
    git(&gitx, &root, &app, &["init", "-q"]);
    fs::write(app.join(".gitignore"), "target/\n").unwrap();
    git(&gitx, &root, &app, &["add", ".gitignore"]);
    git(&gitx, &root, &app, &["commit", "-q", "-m", "one"]);
    git(
        &gitx,
        &root,
        &app,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&gitx, &root, &app, &["push", "-q", "origin", "main"]);
    // done: a clean, pushed lane idle 4 days (CW3); old: the main worktree's target, idle 20 days (CW4).
    let done = home.join("git/app-wt/done");
    git(
        &gitx,
        &root,
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "done",
            &done.to_string_lossy(),
        ],
    );
    target(&done.join("target"));
    target(&app.join("target"));
    age(&home, 20 * 86_400);
    age(&done, 4 * 86_400);
    age(&app.join(".git/worktrees/done"), 4 * 86_400);
    // fresh: used now, no rule holds.
    target(&home.join("git/scratch/target"));
    fs::write(
        root.join("state/test-room.json"),
        format!(
            "{{\"disk_free\":{},\"disk_total\":{}}}",
            500 * GB,
            1000 * GB
        ),
    )
    .unwrap();
    let v = verdicts(&ctx);
    assert_eq!(v["app-wt/done/target"], "auto CW3", "{v:?}");
    assert_eq!(v["app/target"], "auto CW4", "{v:?}");
    assert_eq!(v["scratch/target"], "never", "{v:?}");

    // keep on the worktree place covers its target; keep on the old target beats CW4, even when space is low.
    let lane = place(&ctx, "app-wt/done");
    let r = mark(&ctx, &lane, "keep");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let old = place(&ctx, "git/app/target");
    assert_eq!(mark(&ctx, &old, "keep").exit, ExitCode::Ok);
    fs::write(
        root.join("state/test-room.json"),
        format!("{{\"disk_free\":{},\"disk_total\":{}}}", 10 * GB, 1000 * GB),
    )
    .unwrap();
    let v = verdicts(&ctx);
    assert_eq!(v["app-wt/done/target"], "never", "{v:?}");
    assert_eq!(v["app/target"], "never", "{v:?}");

    // expendable on a free class: a clear win (CW0) for a place used now.
    let fresh = place(&ctx, "scratch/target");
    assert_eq!(mark(&ctx, &fresh, "expendable").exit, ExitCode::Ok);
    assert_eq!(verdicts(&ctx)["scratch/target"], "auto CW0");
    let marks = fs::read_to_string(root.join("state/disk/marks.json")).unwrap();
    assert!(
        marks.contains("\"why\":\"test-reason\"") && marks.contains("\"proof\":\"none\""),
        "{marks}"
    );

    // expendable on a class disk.clean asks for (the worktree place) rises: exit 3, nothing changes.
    let r = mark(&ctx, &lane, "expendable");
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope);
    // With autoclean.agent-expendable off, expendable on a free class rises too.
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"clear-wins\",\"autoclean.agent-expendable\":\"off\"}}",
    )
    .unwrap();
    assert_eq!(mark(&ctx, &old, "expendable").exit, ExitCode::NeedsHuman);
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"clear-wins\"}}",
    )
    .unwrap();

    // A keep made with a proof (an approval) is cleared only with a proof: a call with none waits for a person.
    let (c, _) = bold_helperd::marks::set(
        &ctx,
        &obj(vec![("place", s(&old)), ("mark", s("keep"))]),
        Proof::Approval,
        true,
    );
    assert_eq!(c, ExitCode::Ok);
    for m in ["clear", "expendable", "keep"] {
        let r = mark(&ctx, &old, m);
        assert_eq!(r.exit, ExitCode::NeedsHuman, "{m}: {:?}", r.envelope);
    }
    // The same when the person's mark came after the call was allowed with no proof.
    let (c, e) = bold_helperd::marks::set(
        &ctx,
        &obj(vec![("place", s(&old)), ("mark", s("clear"))]),
        Proof::None,
        false,
    );
    assert_eq!(c, ExitCode::StateConflict, "{e:?}");
    let marks = fs::read_to_string(root.join("state/disk/marks.json")).unwrap();
    assert!(marks.contains("\"proof\":\"approval\""), "{marks}");
    assert_eq!(verdicts(&ctx)["app/target"], "never");

    // A whole-class clean leaves what a keep covers (the old target is kept by the approved mark); it says why.
    let r = call(
        &ctx,
        "disk.clean",
        obj(vec![
            ("class", s("build-output")),
            ("dry_run", bold_proto::json::b(true)),
        ]),
    );
    let d = r.envelope.data.clone().unwrap();
    let kept = d.field("kept").and_then(Value::as_arr).unwrap();
    assert!(
        kept.iter().any(|p| p
            .str_of("why_not")
            .is_some_and(|w| w.starts_with("marked keep"))),
        "{d:?}"
    );
    let goes = d.field("would_delete").and_then(Value::as_arr).unwrap();
    assert!(
        !goes.iter().any(|p| p
            .str_of("path")
            .is_some_and(|x| x.ends_with("git/app/target"))),
        "{d:?}"
    );
    // clear on an unproved mark is free; the rule comes back.
    assert_eq!(mark(&ctx, &lane, "clear").exit, ExitCode::Ok);
    assert_eq!(verdicts(&ctx)["app-wt/done/target"], "auto CW3");
    // What an agent kept on a folder, an agent may free inside it. What an approval kept, only a proof frees.
    let inside = place(&ctx, "app-wt/done/target");
    assert_eq!(mark(&ctx, &lane, "keep").exit, ExitCode::Ok);
    assert_eq!(mark(&ctx, &inside, "expendable").exit, ExitCode::Ok);
    assert_eq!(mark(&ctx, &inside, "clear").exit, ExitCode::Ok);
    let set = |place: &str, m: &str, proof| {
        let args = obj(vec![("place", s(place)), ("mark", s(m))]);
        bold_helperd::marks::set(&ctx, &args, proof, false).0
    };
    assert_eq!(set(&lane, "keep", Proof::Approval), ExitCode::Ok);
    assert_eq!(mark(&ctx, &inside, "expendable").exit, ExitCode::NeedsHuman);
    assert_eq!(
        set(&inside, "expendable", Proof::None),
        ExitCode::StateConflict
    );
    assert_eq!(verdicts(&ctx)["app-wt/done/target"], "never");
    // The other order: the mark inside came first. The keep of an approval still holds, for the list and for a clean;
    // the keep of an agent does not.
    assert_eq!(set(&lane, "clear", Proof::Approval), ExitCode::Ok);
    assert_eq!(set(&inside, "expendable", Proof::None), ExitCode::Ok);
    assert_eq!(set(&lane, "keep", Proof::None), ExitCode::Ok);
    assert_eq!(verdicts(&ctx)["app-wt/done/target"], "auto CW0");
    assert_eq!(set(&lane, "keep", Proof::Approval), ExitCode::Ok);
    assert_eq!(verdicts(&ctx)["app-wt/done/target"], "never");
    let r = call(
        &ctx,
        "disk.clean",
        obj(vec![
            ("class", s("build-output")),
            ("dry_run", bold_proto::json::b(true)),
        ]),
    );
    let d = r.envelope.data.unwrap();
    let kept = d.field("kept").and_then(Value::as_arr).unwrap();
    assert!(
        kept.iter().any(|p| p
            .str_of("path")
            .is_some_and(|x| x.ends_with("app-wt/done/target"))),
        "{d:?}"
    );
    // With a proof it goes through.
    assert_eq!(set(&inside, "expendable", Proof::Approval), ExitCode::Ok);
    for p in [
        done.join("target"),
        app.join("target"),
        home.join("git/scratch/target"),
    ] {
        assert!(p.is_dir(), "{} was deleted", p.display());
    }
    let _ = fs::remove_dir_all(&root);
}
