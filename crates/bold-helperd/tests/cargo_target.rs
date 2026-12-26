//! Cargo target dirs with a real cargo (`docs/parts/disk.md`, "Cargo target dirs"): a tiny crate builds into a hidden
//! `CARGO_TARGET_DIR` inside the test owner's home (a worktree-style path, no Cargo.toml beside the target dir); its
//! build script waits for a file, so the build holds cargo's locks while the test looks. The probe must call the dir
//! in use and `disk.clean --place` (through helperd's dispatch, with the real `ps` and `lsof`) must keep it and say
//! why. Once the build ends, `--step incremental` takes only `incremental/`, and a plain clean takes the dir and leaves
//! no renamed-aside leftover.
//!
//! Skipped when the test does not run under cargo (no `CARGO`), as the gate always does.

use bold_helperd::cargo_target as ct;
use bold_helperd::disk::{self, Op, Work};
use bold_helperd::dispatch::handle;
use bold_helperd::policy::{Class, Peer};
use bold_helperd::{Config, Ctx};
use bold_proto::json::{obj, s, Value};
use bold_proto::{Caller, ExitCode, Request, Response};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn age(dir: &Path) {
    let st = Command::new("/bin/sh")
        .arg("-c")
        .arg("find . -exec touch -h -t 202001010000 {} +")
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(st.success());
}

fn wait_for(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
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

/// The first result of a `disk.clean`.
fn first(r: &Response) -> Value {
    r.envelope
        .data
        .as_ref()
        .and_then(|d| d.field("results").and_then(Value::as_arr))
        .and_then(|a| a.first().cloned())
        .unwrap_or_else(|| panic!("{:?} {:?}", r.exit, r.envelope))
}

#[test]
fn a_real_build_holds_the_lock_and_the_probe_keeps_its_dir() {
    let Some(cargo) = std::env::var_os("CARGO").map(PathBuf::from) else {
        return;
    };
    let rustc = cargo.with_file_name("rustc");
    let root = std::env::temp_dir().join(format!("bh-realcargo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    let ctx = Ctx::open(cfg).unwrap();
    let home = root.join("state/test-owner-home");
    let lane = home.join("git/demo-wt/lane");
    fs::create_dir_all(lane.join("src")).unwrap();
    fs::write(
        lane.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    fs::write(lane.join("src/main.rs"), "fn main() {}\n").unwrap();
    // The build script waits (at most 120 s) for the gate file the test makes.
    fs::write(
        lane.join("build.rs"),
        "fn main() {\n    let g = std::env::var(\"BOLD_TEST_GATE\").unwrap();\n    \
         std::fs::write(format!(\"{g}.started\"), \"\").unwrap();\n    for _ in 0..1200 {\n        \
         if std::path::Path::new(&g).exists() { break; }\n        \
         std::thread::sleep(std::time::Duration::from_millis(100));\n    }\n    \
         println!(\"cargo:rerun-if-env-changed=BOLD_TEST_GATE\");\n}\n",
    )
    .unwrap();
    let target = lane.join(".state-target");
    let gate = root.join("go");
    let mut child = Command::new(&cargo)
        .args(["build", "--offline", "--quiet"])
        .current_dir(&lane)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("CARGO_HOME", root.join("cargo-home"))
        .env("RUSTC", &rustc)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_INCREMENTAL", "1")
        .env("BOLD_TEST_GATE", &gate)
        .spawn()
        .unwrap();
    // While the build script waits, cargo holds the build dir's locks and writes nothing (no fixed sleep: wait until
    // the script has started and the probe fails).
    let started = root.join("go.started");
    wait_for(
        "the build to hold its lock",
        Duration::from_secs(120),
        || started.exists() && ct::proof(&target).is_some() && ct::hold(&target).is_err(),
    );
    let busy = ct::hold(&target).unwrap_err();
    assert!(busy.contains("is locked"), "{busy}");
    // Found by proof (a hidden name, no Cargo.toml beside it). Aged, so the idle rule cannot be what keeps it.
    age(&target);
    let plan = disk::work(&Work {
        class: "build-output".to_string(),
        ..Work::new(Op::Plan, home.clone())
    });
    let id = plan
        .field("places")
        .and_then(Value::as_arr)
        .and_then(|a| {
            a.iter()
                .find(|p| {
                    p.str_of("path")
                        .is_some_and(|x| x.ends_with(".state-target"))
                })
                .and_then(|p| p.str_of("place"))
        })
        .unwrap_or_else(|| panic!("{plan:?}"));
    assert!(id.starts_with("target-lane-"), "{id}");
    let clean = |step: Option<&str>| {
        let mut a = obj(vec![("class", s("build-output")), ("place", s(&id))]);
        if let Some(st) = step {
            a.set("step", s(st));
        }
        call(&ctx, "disk.clean", a)
    };
    let r = clean(None);
    assert!(
        target.is_dir(),
        "the dir of a running build was deleted: {r:?}"
    );
    // The real ps or lsof can fail on a loaded Mac: then nothing is deleted and the answer says so.
    if r.envelope
        .data
        .as_ref()
        .and_then(|d| d.field("results"))
        .is_some()
    {
        let res = first(&r);
        assert_eq!(res.num_of("kb_freed"), Some(0.0), "{res:?}");
        let kept = res.str_of("kept").unwrap_or_default();
        assert!(
            kept.contains("is locked") || kept.contains("in use"),
            "{res:?}"
        );
    } else {
        let e = r.envelope.error.clone().unwrap_or_default();
        assert!(e.contains("in use") || e.contains("nothing"), "{e}");
    }
    // The build ends; its locks are free.
    fs::write(&gate, "").unwrap();
    let st = child.wait().unwrap();
    assert!(st.success(), "the demo build failed");
    age(&target);
    let incr = ct::incremental(&target);
    assert!(
        !incr.is_empty(),
        "a debug build with CARGO_INCREMENTAL=1 has incremental/"
    );
    let r = clean(Some("incremental"));
    if r.exit == ExitCode::Ok {
        assert!(incr.iter().all(|d| !d.exists()), "{r:?}");
        assert!(
            target.join("debug").is_dir(),
            "the incremental step took more: {r:?}"
        );
        let r = clean(None);
        assert_eq!(r.exit, ExitCode::Ok, "{r:?}");
        assert!(!target.exists(), "{r:?}");
        let left = fs::read_dir(&lane)
            .unwrap()
            .flatten()
            .any(|e| ct::is_reap_leftover(&e.file_name().to_string_lossy()));
        assert!(!left, "a renamed-aside leftover stayed");
        let recs = fs::read_to_string(root.join("state/disk/deletes.jsonl")).unwrap();
        assert!(recs.contains("\"step\":\"incremental\""), "{recs}");
    }
    let _ = fs::remove_dir_all(&root);
}
