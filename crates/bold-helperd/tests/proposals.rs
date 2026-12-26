//! `disk.proposals` on real git (`docs/parts/disk.md`, "Proposals"): one cargo target dir per clear-win rule, each with
//! a negative control, in the test owner's home. The verdicts follow the facts, the free-space band and
//! `autoclean.mode`; nothing is deleted.
//!
//! Skipped when this Mac has no git to run.

use bold_helperd::dispatch::handle;
use bold_helperd::policy::{Class, Peer};
use bold_helperd::{Config, Ctx};
use bold_proto::json::{obj, Value};
use bold_proto::{Caller, ExitCode, Request};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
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

/// A cargo target dir by proof, with an `incremental/` dir.
fn target(dir: &Path) {
    fs::create_dir_all(dir.join("debug/incremental/demo-1")).unwrap();
    fs::write(
        dir.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
}

/// Set every mtime under `p` (no link followed) to `ago` seconds before now.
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

fn proposals(ctx: &Ctx) -> Value {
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
    r.envelope.data.unwrap()
}

/// The verdict of each candidate, by the end of its path: `auto CW3`, `propose`, `never`.
fn verdicts(d: &Value) -> HashMap<String, String> {
    d.field("candidates")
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

fn room(root: &Path, free: u64) {
    fs::write(
        root.join("state/test-room.json"),
        format!("{{\"disk_free\":{free},\"disk_total\":{}}}", 1000 * GB),
    )
    .unwrap();
}

#[test]
fn each_clear_win_rule_follows_its_git_facts_and_nothing_is_deleted() {
    let Some(gitx) = bold_helperd::disk::git_exe() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("bh-proposals-{}", std::process::id()));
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
    let wt = home.join("git/app-wt");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&wt).unwrap();
    // A repo with a remote; its target is ignored, as a real one is.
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
    // done: a linked worktree, clean, nothing unpushed (CW3). wip: one commit on no remote (its control).
    // dirty: a change not committed (another control). gone: its branch is deleted (CW2).
    for lane in ["done", "wip", "dirty", "gone"] {
        let p = wt.join(lane);
        git(
            &gitx,
            &root,
            &app,
            &["worktree", "add", "-q", "-b", lane, &p.to_string_lossy()],
        );
        target(&p.join("target"));
    }
    fs::write(wt.join("wip/a.txt"), "a").unwrap();
    git(&gitx, &root, &wt.join("wip"), &["add", "a.txt"]);
    git(
        &gitx,
        &root,
        &wt.join("wip"),
        &["commit", "-q", "-m", "wip"],
    );
    fs::write(wt.join("dirty/b.txt"), "b").unwrap();
    fs::remove_file(app.join(".git/refs/heads/gone")).unwrap();
    // The main worktree's target: never CW3, so only CW4 (long idle) holds for it.
    target(&app.join("target"));
    // A leftover of an earlier delete (CW1).
    target(&app.join("target.bold-reap-1-0"));
    // Ages: everything 20 days; the lanes 4 days (lane-done is 72 h, dead is 14 d); the orphan 2 days (its rule is
    // 24 h).
    age(&home, 20 * 86_400);
    for lane in ["done", "wip", "dirty"] {
        age(&wt.join(lane), 4 * 86_400);
        age(&app.join(".git/worktrees").join(lane), 4 * 86_400);
    }
    age(&wt.join("gone"), 2 * 86_400);
    age(&app.join(".git/worktrees/gone"), 2 * 86_400);
    // A target used now, with no git (its control: no rule holds, and it is small).
    target(&home.join("git/scratch/target"));
    let before: Vec<PathBuf> = ["app/target", "app/target.bold-reap-1-0", "scratch/target"]
        .iter()
        .map(|p| home.join("git").join(p))
        .chain(
            ["done", "wip", "dirty", "gone"]
                .iter()
                .map(|l| wt.join(l).join("target")),
        )
        .collect();

    // Plenty of free space: only the clear wins go.
    room(&root, 500 * GB);
    let d = proposals(&ctx);
    assert_eq!(d.str_of("band").as_deref(), Some("plenty"), "{d:?}");
    let v = verdicts(&d);
    let want = |k: &str| v.get(k).map(String::as_str).unwrap_or("missing");
    assert_eq!(want("app/target.bold-reap-1-0"), "auto CW1", "{v:?}");
    assert_eq!(want("app-wt/gone/target"), "auto CW2", "{v:?}");
    assert_eq!(want("app-wt/done/target"), "auto CW3", "{v:?}");
    assert_eq!(want("app/target"), "auto CW4", "{v:?}");
    assert_eq!(want("app-wt/wip/target"), "never", "unpushed: {v:?}");
    assert_eq!(want("app-wt/dirty/target"), "never", "dirty: {v:?}");
    assert_eq!(want("scratch/target"), "never", "{v:?}");
    let c = d.field("candidates").and_then(Value::as_arr).unwrap();
    let done = c
        .iter()
        .find(|c| c.str_of("path").is_some_and(|p| p.ends_with("done/target")))
        .unwrap();
    assert!(done.num_of("kb").is_some(), "sized: {done:?}");
    assert!(done
        .field("terms")
        .and_then(Value::as_arr)
        .is_some_and(|t| !t.is_empty()));
    assert!(root.join("state/disk/proposals.json").is_file());
    assert!(root.join("state/disk/sizes.json").is_file());

    // Low free space: the lanes past the idle rule (72 h) go by rank; the fresh one is still left alone.
    room(&root, 30 * GB);
    let v = verdicts(&proposals(&ctx));
    assert_eq!(v["app-wt/wip/target"], "auto low-space", "{v:?}");
    assert_eq!(v["app-wt/dirty/target"], "auto low-space", "{v:?}");
    assert_eq!(v["app-wt/done/target"], "auto CW3", "{v:?}");
    assert_eq!(v["scratch/target"], "never", "{v:?}");

    // autoclean.mode propose: every clear win is only proposed.
    fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"autoclean.mode\":\"propose\"}}",
    )
    .unwrap();
    room(&root, 500 * GB);
    let v = verdicts(&proposals(&ctx));
    for k in [
        "app/target.bold-reap-1-0",
        "app-wt/gone/target",
        "app-wt/done/target",
        "app/target",
    ] {
        assert_eq!(v[k], "propose", "{k}: {v:?}");
    }
    for p in &before {
        assert!(p.is_dir(), "{} was deleted", p.display());
    }
    let _ = fs::remove_dir_all(&root);
}
