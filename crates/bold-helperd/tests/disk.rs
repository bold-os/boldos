//! R1.4 disk, through helperd's dispatch (test mode: the owner's home folder and Spotlight's configuration are under
//! a temp root, never the real ones).
//!
//! - Floor rule 4: a class that is not regenerable is never deleted without the raised tier (exit 3, nothing
//!   deleted); the owner's preference `cleanup.<class> free` frees it; every delete is recorded with its rule.
//! - A Spotlight exclusion round-trips through a fake `bold-mdexclude`: exclude adds the path with a receipt, include
//!   removes it and the receipt, and include never removes an exclusion BoldOS did not make.

use bold_helperd::dispatch::handle;
use bold_helperd::policy::{Class, Peer};
use bold_helperd::{Config, Ctx};
use bold_proto::json::{b, obj, s, Value};
use bold_proto::{Caller, ExitCode, Request, Response};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn rig(tag: &str) -> (Ctx, PathBuf) {
    let root = std::env::temp_dir().join(format!("bhdisk{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    (Ctx::open(cfg).unwrap(), root)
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

fn home(root: &Path) -> PathBuf {
    root.join("state/test-owner-home")
}

fn records(root: &Path) -> Vec<Value> {
    std::fs::read_to_string(root.join("state/disk/deletes.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| bold_proto::json::parse(l).unwrap())
        .collect()
}

/// A disk worker of `script`, for `Config::test_disk_worker`. `$2` is the op, `$REAL` the real program.
fn worker(root: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let exe = root.join("worker");
    let real = env!("CARGO_BIN_EXE_bold-helperd");
    std::fs::write(&exe, format!("#!/bin/sh\nREAL='{real}'\n{script}\n")).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    exe
}

/// Set every mtime under `dir` to 2020, so it reads as idle.
fn old(dir: &Path) {
    let st = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("find . -exec touch -h -t 202001010000 {} +")
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(st.success());
}

/// `~/.cache` holds models and tools' state beside caches. `disk.clean caches` empties only a known cache folder
/// (`pip`); a Hugging Face model and another tool's folder stay. Models are their own class, and it asks.
#[test]
fn clean_caches_keeps_models_and_tool_state() {
    let (ctx, root) = rig("models");
    let h = home(&root);
    let model = h.join(".cache/huggingface/hub/models--org--m");
    let state = h.join(".cache/some-agent/sessions");
    let pip = h.join(".cache/pip/http");
    for d in [&model, &state, &pip] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("f"), vec![1u8; 4096]).unwrap();
    }
    let st = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("find . -exec touch -h -t 202001010000 {} +")
        .current_dir(&h)
        .status()
        .unwrap();
    assert!(st.success());
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("caches"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    // Negative control: the known cache folder was emptied, so the clean did run.
    assert!(!pip.exists(), "{:?}", r.envelope.data);
    assert!(model.join("f").is_file() && state.join("f").is_file());
    // The models class asks (exit 3) and deletes nothing without the raised tier.
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("models"))]));
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert!(model.join("f").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_class_that_is_not_regenerable_is_never_deleted_without_the_raised_tier() {
    let (ctx, root) = rig("clean");
    let h = home(&root);
    let vm = h.join(".tart/vms/one");
    std::fs::create_dir_all(&vm).unwrap();
    std::fs::write(vm.join("disk.img"), vec![1u8; 4096]).unwrap();
    let proj = h.join("git/app");
    std::fs::create_dir_all(proj.join("node_modules/x")).unwrap();
    std::fs::write(proj.join("package.json"), "{}").unwrap();
    // Idle for more than 72 hours: every mtime in 2020.
    let st = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("find . -exec touch -h -t 202001010000 {} +")
        .current_dir(&h)
        .status()
        .unwrap();
    assert!(st.success());

    // The report gives each place a class and says which classes ask.
    let r = call(&ctx, "disk", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let data = r.envelope.data.unwrap();
    let asks = |id: &str| {
        data.field("classes")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .find(|c| c.str_of("class").as_deref() == Some(id))
            .and_then(|c| c.field("asks").and_then(Value::as_bool))
    };
    assert_eq!(asks("vm-disk"), Some(true));
    assert_eq!(asks("build-output"), Some(false));

    // A worktree class is report only: refused before any tier is asked.
    let r = call(
        &ctx,
        "disk.clean",
        obj(vec![("class", s("worktree-unpushed"))]),
    );
    assert_eq!(r.exit, ExitCode::Usage);

    // A VM disk: asked (exit 3), not deleted, nothing recorded.
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("vm-disk"))]));
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert!(vm.join("disk.img").is_file());
    assert!(records(&root).is_empty());
    // A dry run of it is not asked, and changes nothing.
    let r = call(
        &ctx,
        "disk.clean",
        obj(vec![("class", s("vm-disk")), ("dry_run", b(true))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(vm.join("disk.img").is_file());

    // Build output is regenerable: deleted, recorded before and after, with the rule.
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("build-output"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!proj.join("node_modules").exists());
    let rec = records(&root);
    let states: Vec<String> = rec.iter().filter_map(|l| l.str_of("state")).collect();
    assert_eq!(states, ["intent", "deleted"]);
    assert!(rec[1].str_of("rule").unwrap().starts_with("regenerable"));
    assert!(rec[1].str_of("path").unwrap().ends_with("node_modules"));

    // The owner's preference frees the VM class: deleted without asking, and the record names the rule.
    std::fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"cleanup.vm-disk\":\"free\"}}\n",
    )
    .unwrap();
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("vm-disk"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!h.join(".tart/vms").exists());
    let last = records(&root).pop().unwrap();
    assert_eq!(last.str_of("class").as_deref(), Some("vm-disk"));
    assert!(last.str_of("rule").unwrap().starts_with("owner rule"));
    let _ = std::fs::remove_dir_all(&root);
}

/// A fake `bold-mdexclude` (the real one changes the Mac's one Spotlight list): the list is `<root>/spot.list`, one
/// path a line, and each argv goes to `<root>/spot.argv`. Flags in `<root>`: `spot.unsupported` (exit 69, as on a
/// macOS without the calls), `spot.drop` (an add that never shows: exit 75), `spot.late` (the add is made, then a
/// later check fails: exit 70).
fn spot_rig(tag: &str) -> (Ctx, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("bhdisk{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let fake = root.join("bold-mdexclude");
    std::fs::write(
        &fake,
        "#!/bin/sh\nd=\"$(dirname \"$0\")\"; f=\"$d/spot.list\"; touch \"$f\"\n\
         echo \"$*\" >> \"$d/spot.argv\"\n\
         if [ -e \"$d/spot.unsupported\" ]; then \
         echo '{\"ok\":false,\"op\":\"'\"$1\"'\",\"error\":\"unsupported\",\"message\":\"unsupported: no _MDSetExclusion\"}'; exit 69; fi\n\
         case \"$1\" in\n\
         list) printf '{\"ok\":true,\"op\":\"list\",\"paths\":[%s]}\\n' \"$(sed 's/.*/\"&\"/' \"$f\" | paste -sd, -)\" ;;\n\
         add) if [ -e \"$d/spot.drop\" ]; then echo '{\"ok\":false,\"op\":\"add\",\"error\":\"not_applied\",\"message\":\"no read-back showed it\"}'; exit 75; fi\n\
         grep -qxF \"$2\" \"$f\" || echo \"$2\" >> \"$f\"\n\
         if [ -e \"$d/spot.late\" ]; then echo '{\"ok\":false,\"op\":\"add\",\"error\":\"unrelated_removed\",\"message\":\"other entries left\"}'; exit 70; fi\n\
         echo '{\"ok\":true,\"op\":\"add\",\"changed\":true}' ;;\n\
         remove) grep -vxF \"$2\" \"$f\" > \"$f.n\"; mv \"$f.n\" \"$f\"; echo '{\"ok\":true,\"op\":\"remove\",\"changed\":true}' ;;\n\
         *) exit 64 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    cfg.mdexclude = fake;
    (Ctx::open(cfg).unwrap(), root)
}

#[test]
fn a_spotlight_exclusion_round_trips() {
    let (ctx, root) = spot_rig("spot");
    let caches = home(&root).join("Library/Caches");
    std::fs::create_dir_all(&caches).unwrap();
    let text = caches.to_string_lossy().into_owned();
    let list = || bold_helperd::spotlight::read_list(&ctx).unwrap();
    let place = || obj(vec![("place", s("library-caches"))]);
    let receipt = root.join("state/receipts/spotlight-library-caches.json");
    let flag = |n: &str, on: bool| {
        if on {
            std::fs::write(root.join(n), "").unwrap();
        } else {
            let _ = std::fs::remove_file(root.join(n));
        }
    };

    // Include before any exclude: BoldOS made none, so it removes none.
    let r = call(&ctx, "spotlight.include", place());
    assert_eq!(r.exit, ExitCode::Usage);

    let r = call(&ctx, "spotlight.exclude", place());
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(r.envelope.changed);
    assert_eq!(list(), std::slice::from_ref(&text));
    assert!(receipt.is_file());
    // The program got a fixed argv: the verb and the one path, nothing else.
    let argv = std::fs::read_to_string(root.join("spot.argv")).unwrap();
    assert!(argv.lines().any(|l| l == format!("add {text}")), "{argv}");

    let r = call(&ctx, "spotlight.include", place());
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(list().is_empty());
    assert!(!receipt.exists());

    // An exclusion the owner made before: exclude changes nothing and writes no receipt; include leaves it.
    std::fs::write(root.join("spot.list"), format!("{text}\n")).unwrap();
    let r = call(&ctx, "spotlight.exclude", place());
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!r.envelope.changed);
    assert!(!receipt.exists());
    assert_eq!(
        call(&ctx, "spotlight.include", place()).exit,
        ExitCode::Usage
    );
    assert_eq!(list().len(), 1);
    std::fs::write(root.join("spot.list"), "").unwrap();

    // Spotlight never shows the change: no receipt, the list is as before.
    flag("spot.drop", true);
    let r = call(&ctx, "spotlight.exclude", place());
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    assert!(!receipt.exists());
    assert!(list().is_empty());
    flag("spot.drop", false);

    // The change is made but a later check fails: the list decides, so the receipt stays and include can undo it.
    flag("spot.late", true);
    let r = call(&ctx, "spotlight.exclude", place());
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(receipt.is_file());
    flag("spot.late", false);
    assert_eq!(call(&ctx, "spotlight.include", place()).exit, ExitCode::Ok);
    assert!(list().is_empty() && !receipt.exists());

    // A macOS without the calls: a calm refusal, nothing changed.
    flag("spot.unsupported", true);
    for dry in [true, false] {
        let a = obj(vec![("place", s("library-caches")), ("dry_run", b(dry))]);
        let r = call(&ctx, "spotlight.exclude", a);
        assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
        assert_eq!(
            r.envelope.error.as_deref(),
            Some(bold_helperd::spotlight::UNSUPPORTED)
        );
        assert!(!receipt.exists());
    }
    flag("spot.unsupported", false);
    assert!(std::fs::read_to_string(root.join("spot.list"))
        .unwrap()
        .is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// Any folder in the owner's home, by its path (card of 2026-12-26: `~/boldos-worker` was most of what Spotlight indexed on
/// one Mac, and no disk report has it as a place).
#[test]
fn a_named_folder_is_excluded_and_included_and_an_unsafe_one_is_refused() {
    let (ctx, root) = spot_rig("spot-folder");
    let h = home(&root);
    for d in [
        "my worker/build",
        "git/app",
        "Library/Caches",
        "Library/Mobile Documents/com~apple~CloudDocs/build",
        "Library/CloudStorage/Drive-a/build",
    ] {
        std::fs::create_dir_all(h.join(d)).unwrap();
    }
    std::fs::write(h.join("file"), "x").unwrap();
    std::os::unix::fs::symlink(h.join("my worker"), h.join("link")).unwrap();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    let text = h.join("my worker").to_string_lossy().into_owned();
    let list = || bold_helperd::spotlight::read_list(&ctx).unwrap();
    let ask = |verb: &str, p: &str| call(&ctx, verb, obj(vec![("place", s(p))]));
    let receipts = || {
        std::fs::read_dir(root.join("state/receipts")).map_or(0, |d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("spotlight-"))
                .count()
        })
    };

    // A dry run names the path and changes nothing.
    let dry = obj(vec![("place", s("~/my worker")), ("dry_run", b(true))]);
    let r = call(&ctx, "spotlight.exclude", dry);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let d = r.envelope.data.unwrap();
    assert_eq!(d.str_of("path").as_deref(), Some(text.as_str()));
    assert!(list().is_empty() && receipts() == 0);

    // `~/x/` and the full path are the same folder.
    let r = ask("spotlight.exclude", "~/my worker/");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(list(), std::slice::from_ref(&text));
    assert_eq!(receipts(), 1);
    let r = ask("spotlight.exclude", &text);
    assert!(r.exit == ExitCode::Ok && !r.envelope.changed);
    let note = r.envelope.data.unwrap().str_of("note").unwrap();
    assert_eq!(note, "excluded already, by BoldOS");
    // The folder may be gone when it is included.
    std::fs::remove_dir_all(h.join("my worker")).unwrap();
    let r = ask("spotlight.include", &text);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(list().is_empty() && receipts() == 0);
    std::fs::create_dir_all(h.join("my worker/build")).unwrap();

    // Excluded by its place id, included by its path.
    assert_eq!(
        ask("spotlight.exclude", "library-caches").exit,
        ExitCode::Ok
    );
    let r = ask("spotlight.include", "~/Library/Caches");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(list().is_empty() && receipts() == 0);

    // And the other way round.
    assert_eq!(
        ask("spotlight.exclude", "~/Library/Caches").exit,
        ExitCode::Ok
    );
    let r = ask("spotlight.include", "library-caches");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(list().is_empty() && receipts() == 0);
    // Taken out by hand and excluded again under its other name: still one receipt, so none outlives the include.
    ask("spotlight.exclude", "library-caches");
    std::fs::write(root.join("spot.list"), "").unwrap();
    let r = ask("spotlight.exclude", "~/Library/Caches");
    assert!(r.envelope.changed && receipts() == 1);
    ask("spotlight.include", "library-caches");
    assert!(list().is_empty() && receipts() == 0);

    // An app's own exclusion is not a folder of the owner's.
    let app = root.join("outside").to_string_lossy().into_owned();
    bold_helperd::spotlight::exclude_path(&ctx, "app-demo-data", Path::new(&app), "t").unwrap();
    assert_eq!(ask("spotlight.include", &app).exit, ExitCode::Usage);
    let r = ask("spotlight.include", "app-demo-data");
    assert_eq!(r.exit, ExitCode::Usage, "nor by the name of its receipt");
    assert_eq!(list().len(), 1);
    // A place that is not found says so, and how to name a folder that is gone.
    let r = ask("spotlight.include", "library-gone");
    assert_eq!(r.exit, ExitCode::Usage);
    assert!(r.envelope.error.unwrap().contains("name the folder"));
    bold_helperd::spotlight::include_path(&ctx, "app-demo-data").unwrap();
    assert!(list().is_empty() && receipts() == 0);

    // The owner's own exclusion stays.
    std::fs::write(root.join("spot.list"), format!("{text}\n")).unwrap();
    assert_eq!(ask("spotlight.exclude", &text).exit, ExitCode::Ok);
    assert_eq!(ask("spotlight.include", &text).exit, ExitCode::Usage);
    assert_eq!(list().len(), 1);
    std::fs::write(root.join("spot.list"), "").unwrap();

    // Refused, with nothing changed. `~/git/app` is never touched, so `~/git` around it is not excluded either.
    let p = bold_helperd::prefs::spec("disk.never-touch").unwrap();
    bold_helperd::prefs::set(&ctx.cfg.state, &p, "~/git/app", "t").unwrap();
    let _ = std::fs::remove_file(root.join("spot.argv"));
    let outside = root.join("outside").to_string_lossy().into_owned();
    let home_itself = h.to_string_lossy().into_owned();
    for (bad, why) in [
        ("~/link", "is really"),
        ("~/link/build", "is really"),
        ("~/file", "not a folder"),
        ("~/gone", "No such file"),
        ("~/git/app", "never touched"),
        ("~/git", "never touched"),
        ("~/Library", "standard folder"),
        ("~//Library", "standard folder"),
        ("~/Library/Mobile Documents", "standard folder"),
        (
            "~/Library/Mobile Documents/com~apple~CloudDocs",
            "standard folder",
        ),
        ("~/Library/CloudStorage", "standard folder"),
        ("~/Library/CloudStorage/Drive-a", "standard folder"),
        (outside.as_str(), "not inside"),
        (home_itself.as_str(), "not inside"),
        ("~/my worker/../git", "not a valid id"),
    ] {
        let r = ask("spotlight.exclude", bad);
        assert_eq!(r.exit, ExitCode::Usage, "{bad}: {:?}", r.envelope.error);
        let e = r.envelope.error.unwrap();
        assert!(e.contains(why), "{bad}: {e}");
    }
    assert!(list().is_empty() && receipts() == 0);
    let argv = std::fs::read_to_string(root.join("spot.argv")).unwrap();
    assert!(!argv.contains("add"), "{argv}");
    // Negative controls: a folder beside them, or inside a cloud drive, is taken.
    for good in [
        "~/my worker",
        "~/Library/Mobile Documents/com~apple~CloudDocs/build",
        "~/Library/CloudStorage/Drive-a/build",
    ] {
        let r = ask("spotlight.exclude", good);
        assert_eq!(r.exit, ExitCode::Ok, "{good}: {:?}", r.envelope.error);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// No `bold-mdexclude` (none configured, or the file is gone): a calm refusal, and no receipt.
#[test]
fn spotlight_without_the_program_refuses_calmly() {
    let (ctx, root) = rig("spot-none");
    std::fs::create_dir_all(home(&root).join("Library/Caches")).unwrap();
    let r = call(
        &ctx,
        "spotlight.exclude",
        obj(vec![("place", s("library-caches"))]),
    );
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(
        r.envelope.error.as_deref(),
        Some(bold_helperd::spotlight::NO_TOOL)
    );
    assert!(!root
        .join("state/receipts/spotlight-library-caches.json")
        .exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn spotlight_paths_take_the_firmlinked_form() {
    use bold_helperd::spotlight::firmlink_form;
    let f = |p: &str| firmlink_form(Path::new(p));
    assert_eq!(
        f("/System/Volumes/Data/Users/a/Library/Caches"),
        Path::new("/Users/a/Library/Caches")
    );
    // Negative controls: the firmlinked form stays, and another Data-volume path is not rewritten.
    assert_eq!(f("/Users/a/x"), Path::new("/Users/a/x"));
    assert_eq!(
        f("/System/Volumes/Data/private/tmp"),
        Path::new("/System/Volumes/Data/private/tmp")
    );
    assert_eq!(
        f("/System/Volumes/DataUsers/a"),
        Path::new("/System/Volumes/DataUsers/a")
    );
}

/// Time Machine (a fake `tmutil` keeps the excluded paths in a file): the report says `backed_up`, `disk.tm.exclude` is
/// asked by default, the owner's rule frees it, it refuses a place that is not regenerable, and `disk.tm.include` undoes
/// only what BoldOS did.
#[test]
fn a_time_machine_exclusion_round_trips() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("bhdisk{}-tm", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let fake = root.join("tmutil");
    std::fs::write(
        &fake,
        "#!/bin/sh\nf=\"$(dirname \"$0\")/excl\"; touch \"$f\"\ncase \"$1\" in\n\
         destinationinfo) echo 'Name          : Backup' ;;\n\
         isexcluded) shift; for p; do if [ ! -e \"$p\" ]; then echo \"[UNKNOWN]   $p\"; \
         elif grep -qxF \"$p\" \"$f\"; then echo \"[Excluded]    $p\"; \
         else echo \"[Included]    $p\"; fi; done ;;\n\
         addexclusion) echo \"$2\" >> \"$f\" ;;\n\
         removeexclusion) grep -vxF \"$2\" \"$f\" > \"$f.n\"; mv \"$f.n\" \"$f\" ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    cfg.tmutil = fake;
    let ctx = Ctx::open(cfg).unwrap();
    let h = home(&root);
    // A cargo target dir, by proof (its tag and `.rustc_info.json`).
    std::fs::create_dir_all(h.join("git/app/target/debug")).unwrap();
    std::fs::write(
        h.join("git/app/target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    std::fs::write(h.join("git/app/target/.rustc_info.json"), "{}").unwrap();
    std::fs::create_dir_all(h.join(".tart/vms/one")).unwrap();
    let excl = || std::fs::read_to_string(root.join("excl")).unwrap_or_default();
    let place_of = |prefix: &str| {
        let r = call(&ctx, "disk", obj(vec![]));
        let data = r.envelope.data.unwrap();
        let p = data
            .field("places")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .find(|p| p.str_of("place").unwrap().starts_with(prefix))
            .cloned()
            .unwrap();
        (p.str_of("place").unwrap(), p.str_of("backed_up"))
    };
    let (target, backed) = place_of("target-app-");
    assert_eq!(backed.as_deref(), Some("yes"));
    let a = |id: &str| obj(vec![("place", s(id))]);
    // Asked by default: nothing changes without the raised tier.
    let r = call(&ctx, "disk.tm.exclude", a(&target));
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert_eq!(excl(), "");
    std::fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"backup.exclude-regenerable\":\"free\"}}\n",
    )
    .unwrap();
    let r = call(&ctx, "disk.tm.exclude", a(&target));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(excl().contains("git/app/target"));
    let receipt = root.join(format!("state/receipts/tm-{target}.json"));
    assert!(receipt.is_file());
    assert_eq!(place_of("target-app-").1.as_deref(), Some("no"));
    // A VM disk is not regenerable: refused even with the owner's rule.
    let r = call(&ctx, "disk.tm.exclude", a("tart-vms"));
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    let r = call(&ctx, "disk.tm.include", a(&target));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(excl().trim(), "");
    assert!(!receipt.exists());
    // Negative control: an exclusion the owner made has no receipt, so include removes nothing.
    std::fs::write(
        root.join("excl"),
        format!("{}\n", h.join("git/app/target").display()),
    )
    .unwrap();
    let r = call(&ctx, "disk.tm.exclude", a(&target));
    assert_eq!(r.exit, ExitCode::Ok);
    assert!(!receipt.exists());
    assert_eq!(
        call(&ctx, "disk.tm.include", a(&target)).exit,
        ExitCode::Usage
    );
    assert!(excl().contains("git/app/target"));
    // The folder is deleted and its exclusion with it: `include` drops the receipt.
    std::fs::write(root.join("excl"), "").unwrap();
    let r = call(&ctx, "disk.tm.exclude", a(&target));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(receipt.is_file());
    std::fs::remove_dir_all(h.join("git/app/target")).unwrap();
    let r = call(&ctx, "disk.tm.include", a(&target));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!receipt.exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// The owner's never-touch paths (`disk.never-touch`, own-Mac step B4): a path in the list is not searched, sized,
/// cleaned or excluded from Spotlight. The report leaves it out with a `skipped` line, a clean of its place finds no
/// place, and `spotlight.exclude` of a fenced place refuses with nothing changed. A path out of the list is back.
#[test]
fn never_touch_paths_are_not_walked_cleaned_or_excluded() {
    let (ctx, root) = spot_rig("never");
    let h = home(&root);
    for d in ["git/app", "src/web"] {
        std::fs::create_dir_all(h.join(d).join("node_modules/x")).unwrap();
        std::fs::write(h.join(d).join("package.json"), "{}").unwrap();
    }
    std::fs::create_dir_all(h.join("Library/Caches/com.example.big")).unwrap();
    let set = |v: &str| {
        let p = bold_helperd::prefs::spec("disk.never-touch").unwrap();
        bold_helperd::prefs::set(&ctx.cfg.state, &p, v, "t").unwrap();
    };
    let report = || {
        let r = call(&ctx, "disk", obj(vec![]));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        r.envelope.data.unwrap()
    };
    let paths = |v: &Value| -> Vec<String> {
        v.field("places")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .filter_map(|p| p.str_of("path"))
            .collect()
    };
    // Negative control: with none, both projects and the caches are in the report.
    let v = report();
    let all = paths(&v);
    assert!(
        all.iter().any(|p| p.contains("/git/app/node_modules")),
        "{all:?}"
    );
    assert!(
        all.iter().any(|p| p.contains("/src/web/node_modules")),
        "{all:?}"
    );
    assert!(all.iter().any(|p| p.ends_with("Library/Caches")), "{all:?}");

    set("~/git:~/Library/Caches");
    let v = report();
    let fenced = paths(&v);
    assert!(!fenced.iter().any(|p| p.contains("/git/")), "{fenced:?}");
    assert!(
        !fenced.iter().any(|p| p.ends_with("Library/Caches")),
        "{fenced:?}"
    );
    assert!(
        fenced.iter().any(|p| p.contains("/src/web/node_modules")),
        "the rest stays: {fenced:?}"
    );
    let skipped = bold_proto::json::to_string(&v.field("skipped").cloned().unwrap_or(Value::Null));
    assert!(skipped.contains("never touched"), "{skipped}");

    let r = call(
        &ctx,
        "spotlight.exclude",
        obj(vec![("place", s("library-caches"))]),
    );
    assert_ne!(r.exit, ExitCode::Ok, "a fenced place is not excluded");
    assert!(
        !root.join("spot.argv").exists()
            || !std::fs::read_to_string(root.join("spot.argv"))
                .unwrap()
                .contains("add")
    );
    assert!(!root
        .join("state/receipts/spotlight-library-caches.json")
        .exists());

    // Taken out of the list, the place is back.
    set("~/git");
    assert!(paths(&report())
        .iter()
        .any(|p| p.ends_with("Library/Caches")));
    let _ = std::fs::remove_dir_all(&root);
}

/// What the owner never lets BoldOS touch, and a project marked `keep`, stay in a clean of the whole class around them,
/// and the dry run says so. What is beside them goes.
#[test]
fn a_clean_leaves_a_never_touch_folder_and_a_marked_project_inside_a_place() {
    let (ctx, root) = rig("inside");
    let h = home(&root);
    let dd = h.join("Library/Developer/Xcode/DerivedData");
    let caches = h.join("Library/Caches");
    for d in [
        caches.join("ms-playwright/chromium"),
        caches.join("com.example.old/x"),
        h.join("git/app/node_modules/mine"),
        h.join("git/web/node_modules/x"),
        dd.join("App/Build/x"),
        dd.join("Other/Build/x"),
    ] {
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f"), "x").unwrap();
    }
    for f in [
        "git/app/package.json",
        "git/web/package.json",
        "Library/Developer/Xcode/DerivedData/App/info.plist",
    ] {
        std::fs::write(h.join(f), "{}").unwrap();
    }
    let st = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("find . -exec touch -h -t 202001010000 {} +")
        .current_dir(&h)
        .status()
        .unwrap();
    assert!(st.success());
    let never = bold_helperd::prefs::spec("disk.never-touch").unwrap();
    let list = "~/Library/Caches/ms-playwright:~/git/app/node_modules/mine";
    bold_helperd::prefs::set(&ctx.cfg.state, &never, list, "t").unwrap();
    let app = bold_helperd::diskbase::place_id("derived", "App", &dd.join("App"));
    let r = call(
        &ctx,
        "disk.mark",
        obj(vec![("place", s(&app)), ("mark", s("keep"))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);

    let clean = |class: &str, dry: bool| {
        let args = obj(vec![("class", s(class)), ("dry_run", b(dry))]);
        let r = call(&ctx, "disk.clean", args);
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
        r.envelope.data.unwrap()
    };
    let says = |v: &Value, list: &str, path: &str, key: &str| {
        let all = v.field(list).and_then(Value::as_arr).unwrap();
        all.iter()
            .find(|p| p.str_of("path").is_some_and(|x| x.ends_with(path)))
            .and_then(|p| p.str_of(key))
            .unwrap_or_else(|| panic!("{path}: {v:?}"))
    };
    let v = clean("caches", true);
    let kept = says(&v, "would_delete", "Library/Caches", "kept");
    assert!(kept.contains("ms-playwright: never touched"), "{kept}");
    let v = clean("build-output", true);
    let kept = says(&v, "would_delete", "Xcode/DerivedData", "kept");
    assert!(
        kept.contains(&format!("App/Build: marked keep on {app}")),
        "{kept}"
    );
    let why = says(&v, "kept", "git/app/node_modules", "why_not");
    assert!(why.contains("a folder in it is never touched"), "{why}");

    clean("caches", false);
    clean("build-output", false);
    assert!(caches.join("ms-playwright/chromium/f").is_file());
    assert!(h.join("git/app/node_modules/mine/f").is_file());
    assert!(dd.join("App/Build/x/f").is_file());
    assert!(!caches.join("com.example.old").exists());
    assert!(!h.join("git/web/node_modules").exists());
    assert!(!dd.join("Other/Build").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// The production path: helperd's own binary as the worker (here as the test user, not switched). It prints one
/// JSON report, and refuses a relative home.
#[test]
fn the_worker_binary_prints_a_report() {
    let (_ctx, root) = rig("worker");
    let h = home(&root);
    std::fs::create_dir_all(h.join(".cache/pip/x")).unwrap();
    let run = |home: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_bold-helperd"))
            .args([
                "--disk-worker",
                "report",
                home,
                "",
                "",
                "",
                "",
                "",
                "",
                "0",
                "0",
                "",
                "",
                "0",
                r#"{"deep":true,"dirs":[]}"#,
                "[]",
            ])
            .output()
            .unwrap()
    };
    let o = run(&h.to_string_lossy());
    assert!(o.status.success(), "{o:?}");
    let v = bold_proto::json::parse(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    let places = v.field("places").and_then(Value::as_arr).unwrap();
    assert_eq!(places[0].str_of("place").as_deref(), Some("dot-cache-pip"));
    assert!(!run("relative").status.success());
    let _ = std::fs::remove_dir_all(&root);
}

/// A tool's own prune is a person's call: the report and a clean of all caches leave it and say why, and its place by name
/// is asked. A test never finds the Mac's real tools: they are looked for under `<state>/test-tool-root` only.
#[test]
fn a_native_prune_is_left_by_a_class_clean_and_asked_by_its_place() {
    use std::os::unix::fs::PermissionsExt;
    let (ctx, root) = rig("native");
    std::fs::create_dir_all(home(&root).join(".tart/cache/OCIs")).unwrap();
    let bin = root.join("state/test-tool-root/opt/homebrew/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("tart.log");
    let text = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display());
    std::fs::write(bin.join("tart"), text).unwrap();
    std::fs::set_permissions(bin.join("tart"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let all = call(&ctx, "disk.clean", obj(vec![("class", s("caches"))]));
    let report = call(&ctx, "disk", obj(vec![]));
    for (r, list) in [(all, "kept"), (report, "places")] {
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        let d = r.envelope.data.unwrap();
        let l = d.field(list).and_then(Value::as_arr).unwrap();
        let p = l
            .iter()
            .find(|p| p.str_of("place").as_deref() == Some("native-tart"))
            .unwrap();
        assert_eq!(p.field("safe_to_delete"), Some(&b(false)));
        let why = p.str_of("why_not").unwrap();
        assert!(why.starts_with("only a person starts tart prune"), "{why}");
    }
    let named = obj(vec![("class", s("caches")), ("place", s("native-tart"))]);
    let r = call(&ctx, "disk.clean", named);
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope);
    assert!(!log.exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// A prune that a check keeps, and one that BoldOS only shows, did not run: the call fails with the reason, and the record
/// says `kept`, never `deleted`.
#[test]
fn a_prune_that_did_not_run_is_no_success() {
    use std::os::unix::fs::PermissionsExt;
    let (ctx, root) = rig("refused");
    let bin = root.join("state/test-tool-root/opt/homebrew/bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (tool, cache) in [("go", "go-build"), ("brew", "Homebrew")] {
        std::fs::create_dir_all(home(&root).join("Library/Caches").join(cache)).unwrap();
        // It says that its cache is in `/`.
        std::fs::write(bin.join(tool), "#!/bin/sh\necho /\n").unwrap();
        let x = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join(tool), x).unwrap();
    }
    let clean = |place: &str, dry| {
        let proof = bold_helperd::policy::Proof::Tty;
        let place = Some(place.to_string());
        bold_helperd::disk::clean(&ctx, "caches", place, None, dry, proof, "t")
    };
    let (code, e) = clean("native-go", false);
    assert_eq!((code, e.ok), (ExitCode::StateConflict, false), "{e:?}");
    assert!(e.error.unwrap().contains("another folder"));
    let states: Vec<_> = records(&root).iter().map(|l| l.str_of("state")).collect();
    assert_eq!(states, [Some("intent".into()), Some("kept".into())]);
    let why = records(&root)[1].str_of("kept").unwrap();
    assert!(why.contains("another folder"), "{why}");
    let (code, e) = clean("native-brew", false);
    assert_eq!((code, e.ok), (ExitCode::StateConflict, false), "{e:?}");
    assert!(e.error.unwrap().contains("only shows it"));
    assert_eq!(records(&root).len(), 2);
    // A dry run asks what would go: no failure.
    assert_eq!(clean("native-brew", true).0, ExitCode::Ok);
    let _ = std::fs::remove_dir_all(&root);
}

/// The temp folders are in the report as families, their class is report only, and no clean takes them.
#[test]
fn temp_folders_are_reported_by_family_and_never_cleaned() {
    let (ctx, root) = rig("temp");
    std::fs::create_dir_all(home(&root)).unwrap();
    let t = root.join("state/test-temp-root/T");
    std::fs::create_dir_all(&t).unwrap();
    for i in 0..3 {
        std::fs::write(t.join(format!("trace{i}.ktrace")), vec![1u8; 65536]).unwrap();
    }
    let r = call(&ctx, "disk", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let d = r.envelope.data.unwrap();
    let list = |v: &Value, k: &str| v.field(k).and_then(Value::as_arr).unwrap().clone();
    let fams = list(d.field("temp").unwrap(), "families");
    assert_eq!(fams.len(), 1);
    assert_eq!(fams[0].str_of("family").as_deref(), Some("trace*.ktrace"));
    let class = list(&d, "classes")
        .into_iter()
        .find(|c| c.str_of("class").as_deref() == Some("temp"))
        .unwrap();
    assert!(class.num_of("kb").unwrap() >= 192.0);
    assert_eq!(class.num_of("kb"), fams[0].num_of("kb"));
    assert_eq!(d.num_of("total_kb"), class.num_of("kb"));
    // No place, so nothing to name in a clean; the class itself is refused, also when the owner freed it.
    assert!(list(&d, "places").is_empty());
    std::fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"cleanup.temp\":\"free\"}}\n",
    )
    .unwrap();
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("temp"))]));
    assert_eq!(r.exit, ExitCode::Usage);
    assert!(t.join("trace0.ktrace").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

/// The VM images are listed with what each frees, in a tart home BoldOS did not know too; `disk.clean vm-disk` still
/// takes `~/.tart/vms` as one place and never the other home.
#[test]
fn vm_images_are_reported_and_the_clean_of_vm_disks_is_as_before() {
    let (ctx, root) = rig("vmimg");
    let h = home(&root);
    let (known, other) = (h.join(".tart/vms/one"), h.join("lab/tart-home/vms/two"));
    for d in [&known, &other] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("config.json"), "{}").unwrap();
        std::fs::write(d.join("disk.img"), vec![7u8; 1 << 20]).unwrap();
    }
    let r = call(&ctx, "disk", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let d = r.envelope.data.unwrap();
    let v = d.field("vm_images").unwrap();
    let list = |v: &Value, k: &str| v.field(k).and_then(Value::as_arr).unwrap().clone();
    let mut names: Vec<String> = list(v, "images")
        .iter()
        .filter_map(|i| i.str_of("name"))
        .collect();
    names.sort();
    assert_eq!(names, ["one", "two"], "{v:?}");
    assert_eq!(list(v, "homes").len(), 2);
    assert!(list(v, "groups").is_empty());
    let places: Vec<String> = list(&d, "places")
        .iter()
        .filter_map(|p| p.str_of("place"))
        .collect();
    assert_eq!(places, ["tart-vms"]);
    std::fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"cleanup.vm-disk\":\"free\"}}\n",
    )
    .unwrap();
    let st = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("find . -exec touch -h -t 202001010000 {} +")
        .current_dir(&h)
        .status()
        .unwrap();
    assert!(st.success());
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("vm-disk"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!h.join(".tart/vms").exists());
    assert!(other.join("disk.img").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

/// The report says how much of the used space it does not explain: the volume's figure less what it located, with
/// the blocks of the VM images counted once, also of images no place holds.
#[test]
fn the_report_says_how_much_it_does_not_account_for() {
    let (ctx, root) = rig("rest");
    let h = home(&root);
    let vm = h.join("lab/tart-home/vms/two");
    std::fs::create_dir_all(&vm).unwrap();
    std::fs::write(vm.join("config.json"), "{}").unwrap();
    std::fs::write(vm.join("disk.img"), vec![7u8; 4 << 20]).unwrap();
    let acc = |ctx: &Ctx| {
        let r = call(ctx, "disk", obj(vec![]));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        let d = r.envelope.data.unwrap();
        d.field("accounting").unwrap().clone()
    };
    // The used space cannot be read: no number, and why.
    let a = acc(&ctx);
    assert_eq!(a.num_of("unaccounted_kb"), None);
    assert!(a.str_of("why").is_some());
    std::fs::create_dir_all(root.join("state/test-temp-root")).unwrap();
    std::fs::write(
        root.join("state/test-temp-root/volume.json"),
        "{\"used_kb\":1000000,\"free_kb\":5}\n",
    )
    .unwrap();
    let a = acc(&ctx);
    let located = a.num_of("located_kb").unwrap();
    assert!((4096.0..4200.0).contains(&located), "{a:?}");
    assert_eq!(a.num_of("unaccounted_kb"), Some(1_000_000.0 - located));
    assert_eq!(a.field("estimate").and_then(Value::as_bool), Some(true));
    let _ = std::fs::remove_dir_all(&root);
}

/// What grew since the report of a day ago, the largest first; the first report has nothing to compare with.
#[test]
fn the_report_says_what_grew_since_a_day_ago() {
    let (ctx, root) = rig("grow");
    std::fs::create_dir_all(home(&root)).unwrap();
    let t = root.join("state/test-temp-root/T");
    std::fs::create_dir_all(&t).unwrap();
    let big = |name: &str, mb: usize| std::fs::write(t.join(name), vec![1u8; mb << 20]).unwrap();
    big("old.log", 70);
    let day = |ctx: &Ctx| {
        let r = call(ctx, "disk", obj(vec![]));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        let d = r.envelope.data.unwrap();
        let w = d.field("growth").and_then(|g| g.field("windows")).unwrap();
        w.as_arr().unwrap()[0].clone()
    };
    let w = day(&ctx);
    assert!(w.str_of("since").is_none() && w.str_of("why").is_some());
    // Make that point 24 hours old.
    let path = root.join("state/disk/history.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut h = bold_proto::json::parse(&text).unwrap();
    let mut p = h.field("points").and_then(Value::as_arr).unwrap()[0].clone();
    let at = p.num_of("at_ms").unwrap() - 24.0 * 3_600_000.0;
    p.set("at_ms", bold_proto::json::n(at));
    h.set("points", Value::Arr(vec![p]));
    std::fs::write(&path, bold_proto::json::to_string(&h)).unwrap();
    big("new7.trace", 80);
    let w = day(&ctx);
    assert_eq!(w.num_of("hours"), Some(24.0));
    let grew = w.field("grew").and_then(Value::as_arr).unwrap();
    assert_eq!(grew.len(), 1, "{w:?}");
    assert_eq!(grew[0].str_of("name").as_deref(), Some("T/new*.trace"));
    assert_eq!(grew[0].field("new").and_then(Value::as_bool), Some(true));
    let _ = std::fs::remove_dir_all(&root);
}

/// `disk.proposals` answers with the last report's decision facts, and keeps them out of the file every user can read.
#[test]
fn the_proposals_carry_the_last_reports_facts() {
    use std::os::unix::fs::PermissionsExt;
    let (ctx, root) = rig("facts");
    std::fs::create_dir_all(home(&root)).unwrap();
    let t = root.join("state/test-temp-root/T");
    std::fs::create_dir_all(&t).unwrap();
    // Twelve families: more than the facts keep.
    for c in 'a'..='l' {
        std::fs::write(t.join(format!("family-{c}")), "x").unwrap();
    }
    let facts = || {
        let r = call(&ctx, "disk.proposals", obj(vec![]));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
        r.envelope.data.unwrap().get("disk_facts").cloned().unwrap()
    };
    assert_eq!(facts(), Value::Null, "no report yet");
    assert_eq!(call(&ctx, "disk", obj(vec![])).exit, ExitCode::Ok);
    let f = facts();
    for k in ["accounting", "growth", "vm_images"] {
        assert!(f.field(k).is_some(), "{k}: {f:?}");
    }
    let temp = f.field("temp").unwrap();
    assert_eq!(
        temp.field("families")
            .and_then(Value::as_arr)
            .unwrap()
            .len(),
        10
    );
    assert_eq!(temp.num_of("more_families"), Some(2.0));
    let file = std::fs::read_to_string(root.join("state/disk/proposals.json")).unwrap();
    assert!(!file.contains("family-"), "{file}");
    for n in ["facts.json", "history.json"] {
        let m = std::fs::metadata(root.join("state/disk").join(n)).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600, "{n}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn report_of(ctx: &Ctx) -> Value {
    let r = call(ctx, "disk", obj(vec![]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    r.envelope.data.unwrap()
}

fn list(v: &Value, k: &str) -> Vec<Value> {
    v.field(k).and_then(Value::as_arr).cloned().unwrap()
}

/// A tart VM folder with `mb` MiB of data.
fn vm(dir: &Path, mb: usize) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("config.json"), "{}").unwrap();
    std::fs::write(dir.join("disk.img"), vec![7u8; mb << 20]).unwrap();
}

/// Detaches the disk image also when an assert fails.
struct Mounted(PathBuf);
impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/usr/bin/hdiutil")
            .args(["detach", "-force", "-quiet"])
            .arg(&self.0)
            .status();
    }
}

/// A disk image mounted in a temp folder is another volume: it is counted as one and never walked. (A user may mount one;
/// no root.)
#[test]
fn a_volume_mounted_in_a_temp_folder_is_not_walked() {
    let (ctx, root) = rig("mount");
    std::fs::create_dir_all(home(&root)).unwrap();
    let t = root.join("state/test-temp-root/T");
    let mnt = t.join("mounted");
    std::fs::create_dir_all(&mnt).unwrap();
    std::fs::write(t.join("plain"), "x").unwrap();
    let dmg = root.join("v.dmg");
    let hdiutil = |args: &[&str]| {
        let o = std::process::Command::new("/usr/bin/hdiutil")
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "hdiutil {args:?}: {o:?}");
    };
    let (dmg, at) = (dmg.to_string_lossy(), mnt.to_string_lossy());
    hdiutil(&["create", "-quiet", "-size", "8m", "-fs", "HFS+", &dmg]);
    hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", &at, &dmg]);
    let _mounted = Mounted(mnt.clone());
    std::fs::write(mnt.join("inside"), vec![1u8; 2 << 20]).unwrap();
    let d = report_of(&ctx);
    let temp = d.field("temp").unwrap();
    let names: Vec<String> = list(temp, "families")
        .iter()
        .filter_map(|f| f.str_of("family"))
        .collect();
    assert_eq!(names, ["plain"], "{temp:?}");
    assert_eq!(list(temp, "roots")[0].num_of("other_volumes"), Some(1.0));
    drop(_mounted);
    let _ = std::fs::remove_dir_all(&root);
}

/// `~/.tart` is a link to a tart home that the search finds too: each image counts once, so its blocks are still its own.
/// A never-touch entry on the target holds through the link.
#[test]
fn a_linked_tart_home_counts_once_and_keeps_the_fence() {
    let (ctx, root) = rig("tartlink");
    let h = home(&root);
    vm(&h.join("lab/tart/vms/one"), 4);
    std::os::unix::fs::symlink(h.join("lab/tart"), h.join(".tart")).unwrap();
    let images = |ctx: &Ctx| list(report_of(ctx).field("vm_images").unwrap(), "images");
    let i = images(&ctx);
    assert_eq!(i.len(), 1, "{i:?}");
    assert!(i[0].num_of("alone_kb").unwrap() >= 4096.0, "{i:?}");
    std::fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"disk.never-touch\":\"~/lab\"}}\n",
    )
    .unwrap();
    assert!(images(&ctx).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// Make the history's one point a day old.
fn a_day_later(root: &Path) {
    let path = root.join("state/disk/history.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut h = bold_proto::json::parse(&text).unwrap();
    let mut p = list(&h, "points")[0].clone();
    let at = p.num_of("at_ms").unwrap() - 24.0 * 3_600_000.0;
    p.set("at_ms", bold_proto::json::n(at));
    h.set("points", Value::Arr(vec![p]));
    std::fs::write(&path, bold_proto::json::to_string(&h)).unwrap();
}

/// Two clones, then one is deleted: the other's `alone_kb` rises by the whole image, and the disk did not grow. Two
/// clones more: a walk counts them whole, and the disk did not grow either.
#[test]
fn a_deleted_or_a_new_clone_is_not_growth() {
    let (ctx, root) = rig("clones");
    let vms = home(&root).join(".tart/vms");
    vm(&vms.join("a"), 80);
    let clone = |to: &str| {
        let st = std::process::Command::new("/bin/cp")
            .arg("-cR")
            .args([vms.join("a"), vms.join(to)])
            .status()
            .unwrap();
        assert!(st.success());
    };
    clone("b");
    let alone = |d: &Value| {
        let i = list(d.field("vm_images").unwrap(), "images");
        i.iter().filter_map(|i| i.num_of("alone_kb")).sum::<f64>()
    };
    let day = |d: &Value| list(d.field("growth").unwrap(), "windows")[0].clone();
    assert!(alone(&report_of(&ctx)) < 1024.0);
    a_day_later(&root);
    std::fs::remove_dir_all(vms.join("b")).unwrap();
    let d = report_of(&ctx);
    assert!(alone(&d) >= 80.0 * 1024.0, "the figure did rise");
    let w = day(&d);
    assert_eq!(w.num_of("hours"), Some(24.0));
    assert!(list(&w, "grew").is_empty(), "{w:?}");

    std::fs::remove_file(root.join("state/disk/history.json")).unwrap();
    report_of(&ctx);
    a_day_later(&root);
    clone("c");
    clone("d");
    let w = day(&report_of(&ctx));
    assert!(list(&w, "grew").is_empty(), "{w:?}");
    assert_eq!(list(&w, "new_vm_images").len(), 2);
    // Negative control: a new image with its own blocks is growth.
    vm(&vms.join("e"), 80);
    let w = day(&report_of(&ctx));
    let grew = list(&w, "grew");
    assert_eq!(grew.len(), 1, "{w:?}");
    assert_eq!(grew[0].str_of("kind").as_deref(), Some("vm-images"));
    let _ = std::fs::remove_dir_all(&root);
}

/// The walk of `~/.tart/vms` was cut before it reached the image, so the image's size is not taken off the other places.
#[test]
fn a_cut_place_does_not_make_the_located_sum_smaller() {
    use std::os::unix::fs::PermissionsExt;
    let (ctx, root) = rig("cutplace");
    let h = home(&root);
    let one = h.join(".tart/vms/one");
    vm(&one, 8);
    std::fs::create_dir_all(h.join(".cache/pip")).unwrap();
    std::fs::write(h.join(".cache/pip/big"), vec![1u8; 16 << 20]).unwrap();
    // No read of the folder: the walk cannot list it, and the image is still found and mapped by its name.
    let mode = |m| std::fs::set_permissions(&one, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o311);
    let d = report_of(&ctx);
    mode(0o755);
    let a = d.field("accounting").unwrap();
    let located = a.num_of("located_kb").unwrap() / 1024.0;
    assert!((24.0..25.0).contains(&located), "{a:?}");
    assert_eq!(
        a.field("located_whole").and_then(Value::as_bool),
        Some(false)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A folder that goes on the never-touch list after a report is not named by `disk.proposals` any more.
#[test]
fn a_new_never_touch_entry_takes_the_kept_facts_away() {
    let (ctx, root) = rig("factsnever");
    vm(&home(&root).join("lab/tart/vms/private-name"), 1);
    report_of(&ctx);
    let facts = || {
        let r = call(&ctx, "disk.proposals", obj(vec![]));
        let f = r.envelope.data.unwrap().get("disk_facts").cloned().unwrap();
        bold_proto::json::to_string(&f)
    };
    assert!(facts().contains("private-name"));
    std::fs::write(
        root.join("state/decisions.json"),
        "{\"prefs\":{\"disk.never-touch\":\"~/lab\"}}\n",
    )
    .unwrap();
    assert!(!facts().contains("private-name"));
    // The next report has facts again, and the history drops the old names too.
    report_of(&ctx);
    assert!(facts().contains("accounting") && !facts().contains("private-name"));
    let kept = std::fs::read_to_string(root.join("state/disk/history.json")).unwrap();
    assert!(!kept.contains("private-name"), "{kept}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The located sum has each byte once: a place inside a home folder, a VM image in a folder that is no place, a hard link
/// that a place counted, and the temp folders beside the home folder. No row of the home folders is a place.
#[test]
fn the_home_folders_add_only_what_nothing_else_counted() {
    let (ctx, root) = rig("homeonce");
    let h = home(&root);
    let file = |p: PathBuf, mb: usize| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![5u8; mb << 20]).unwrap();
    };
    file(h.join("Library/Caches/tool/x"), 8);
    file(h.join("Library/App/x"), 4);
    file(h.join("Documents/x"), 2);
    // This Mac gives BoldOS Full Disk Access: the probe can be listed, so Documents is opened.
    std::fs::create_dir_all(h.join("Library/Application Support/com.apple.TCC")).unwrap();
    vm(&h.join("lab/tart/vms/one"), 16);
    // One file, in a cache place and outside it.
    std::fs::hard_link(h.join("Library/Caches/tool/x"), h.join("Documents/link")).unwrap();
    let t = root.join("state/test-temp-root");
    file(t.join("T/build.log"), 1);
    std::fs::write(t.join("volume.json"), "{\"used_kb\":1000000,\"free_kb\":5}").unwrap();
    let d = report_of(&ctx);
    let mb = |v: &Value, k: &str| (v.num_of(k).unwrap() / 1024.0).round();
    let a = d.field("accounting").unwrap();
    assert_eq!(mb(a, "located_kb"), 8.0 + 4.0 + 2.0 + 16.0 + 1.0, "{a:?}");
    assert_eq!(
        a.field("located_whole").and_then(Value::as_bool),
        Some(true)
    );
    let hf = d.field("home_folders").unwrap();
    let row = |v: &Value, n: &str| {
        let l = list(v, "folders");
        l.into_iter()
            .find(|r| r.str_of("folder").as_deref() == Some(n))
            .unwrap()
    };
    let lib = row(hf, "~/Library");
    // The whole folder, and the part in no place.
    assert_eq!((mb(&lib, "kb"), mb(&lib, "rest_kb")), (12.0, 4.0));
    let caches = row(&lib, "~/Library/Caches");
    assert_eq!((mb(&caches, "kb"), mb(&caches, "rest_kb")), (8.0, 0.0));
    let lab = row(hf, "~/lab");
    assert_eq!((mb(&lab, "kb"), mb(&lab, "rest_kb")), (16.0, 0.0));
    assert_eq!(mb(&row(hf, "~/Documents"), "kb"), 2.0);
    // Report only: no row has a place id, and the names of the rows are no places either.
    assert!(!bold_proto::json::to_string(hf).contains("\"place\""));
    for id in ["~/Documents", "Documents", "home-documents"] {
        for (verb, more) in [
            ("disk.mark", ("mark", "expendable")),
            ("disk.clean", ("class", "caches")),
        ] {
            let r = call(&ctx, verb, obj(vec![("place", s(id)), (more.0, s(more.1))]));
            assert_ne!(r.exit, ExitCode::Ok, "{verb} {id}");
        }
    }
    assert!(h.join("Documents/x").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

/// A denied home folder shows as denied, and the located sum says it is not whole.
#[test]
fn a_denied_home_folder_makes_the_sum_not_whole() {
    use std::os::unix::fs::PermissionsExt;
    let (ctx, root) = rig("homedenied");
    let shut = home(&root).join("Private");
    std::fs::create_dir_all(&shut).unwrap();
    std::fs::write(shut.join("x"), vec![1u8; 1 << 20]).unwrap();
    let mode = |m| std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let d = report_of(&ctx);
    mode(0o755);
    let row = list(d.field("home_folders").unwrap(), "folders")[0].clone();
    assert_eq!(row.field("denied").and_then(Value::as_bool), Some(true));
    assert_eq!(row.get("kb"), Some(&Value::Null));
    let whole = |d: &Value| {
        let a = d.field("accounting").unwrap();
        a.field("located_whole").and_then(Value::as_bool)
    };
    assert_eq!(whole(&d), Some(false));
    assert_eq!(whole(&report_of(&ctx)), Some(true), "negative control");
    let _ = std::fs::remove_dir_all(&root);
}

/// Clones of a VM image in a temp folder: the walk counts each whole, the located sum counts their blocks once, and a new
/// clone is no growth of the temp family.
#[test]
fn clones_in_a_temp_folder_count_once() {
    let (ctx, root) = rig("tempclones");
    std::fs::create_dir_all(home(&root)).unwrap();
    let t = root.join("state/test-temp-root");
    let vms = t.join("T/lab-run/vms");
    vm(&vms.join("a"), 80);
    std::fs::write(t.join("volume.json"), "{\"used_kb\":1000000,\"free_kb\":5}").unwrap();
    let clone = |to: &str| {
        let st = std::process::Command::new("/bin/cp")
            .arg("-cR")
            .args([vms.join("a"), vms.join(to)])
            .status()
            .unwrap();
        assert!(st.success());
    };
    clone("b");
    let d = report_of(&ctx);
    let mb = |v: &Value, k: &str| (v.num_of(k).unwrap() / 1024.0).round();
    assert_eq!(mb(d.field("temp").unwrap(), "kb"), 160.0, "the walk");
    assert_eq!(mb(d.field("accounting").unwrap(), "located_kb"), 80.0);
    let images = list(d.field("vm_images").unwrap(), "images");
    assert_eq!(images.len(), 2);
    assert!(images
        .iter()
        .all(|i| i.str_of("kind").as_deref() == Some("temp")));
    a_day_later(&root);
    clone("c");
    let w = list(report_of(&ctx).field("growth").unwrap(), "windows")[0].clone();
    assert!(list(&w, "grew").is_empty(), "{w:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The worker program gets the marks on its command line, and that does not make a marked place "in use": a clean of the
/// class deletes a folder marked `expendable`.
#[test]
fn a_mark_does_not_make_its_place_in_use() {
    let (mut ctx, root) = rig("self");
    ctx.cfg.test_disk_worker = PathBuf::from(env!("CARGO_BIN_EXE_bold-helperd"));
    let h = home(&root);
    let node = h.join("git/app/node_modules");
    std::fs::create_dir_all(node.join("x")).unwrap();
    std::fs::write(h.join("git/app/package.json"), "{}").unwrap();
    old(&h);
    let id = bold_helperd::diskbase::place_id("node-modules", "app", &node);
    let r = call(
        &ctx,
        "disk.mark",
        obj(vec![("place", s(&id)), ("mark", s("expendable"))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("build-output"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert!(!node.exists(), "{:?}", r.envelope.data);
    let _ = std::fs::remove_dir_all(&root);
}

/// A home with thousands of places: the worker's long answer is read in full.
#[test]
fn a_long_answer_of_the_worker_is_read_in_full() {
    let (mut ctx, root) = rig("long");
    let row = obj(vec![
        ("place", s("node-modules-x")),
        ("path", s(&"x".repeat(600))),
        ("why_not", s("changed")),
    ]);
    let all = obj(vec![("places", Value::Arr(vec![row; 3000]))]);
    let file = root.join("answer.json");
    std::fs::write(&file, bold_proto::json::to_string(&all)).unwrap();
    assert!(std::fs::metadata(&file).unwrap().len() > 1 << 20);
    ctx.cfg.test_disk_worker = worker(&root, &format!("exec cat '{}'", file.display()));
    let args = obj(vec![("class", s("build-output")), ("dry_run", b(true))]);
    let r = call(&ctx, "disk.clean", args);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let d = r.envelope.data.unwrap();
    assert_eq!(d.field("kept").and_then(Value::as_arr).unwrap().len(), 3000);
    let _ = std::fs::remove_dir_all(&root);
}

/// A delete worker that ends with no answer: each planned place gets a `failed` line with the reason, and the call says
/// that places may be gone. A failure before the delete does not say that.
#[test]
fn a_delete_with_no_answer_is_recorded_as_failed() {
    let (mut ctx, root) = rig("noanswer");
    let h = home(&root);
    std::fs::create_dir_all(h.join(".cache/pip/x")).unwrap();
    std::fs::create_dir_all(h.join(".cache/yarn/x")).unwrap();
    old(&h);
    let script = "if [ \"$2\" = delete ]; then exit 9; fi\nexec \"$REAL\" \"$@\"";
    ctx.cfg.test_disk_worker = worker(&root, script);
    let clean = |ctx: &Ctx| call(ctx, "disk.clean", obj(vec![("class", s("caches"))]));
    let r = clean(&ctx);
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope);
    let e = r.envelope.error.unwrap();
    assert!(
        e.contains("exit 9") && e.contains("may already be gone"),
        "{e}"
    );
    let rec = records(&root);
    let states: Vec<_> = rec.iter().filter_map(|l| l.str_of("state")).collect();
    assert_eq!(states, ["intent", "intent", "failed", "failed"]);
    for (a, z) in [(0, 2), (1, 3)] {
        assert_eq!(rec[a].str_of("place"), rec[z].str_of("place"));
        assert!(rec[z].str_of("error").unwrap().contains("exit 9"));
    }
    // The worker said that it deleted nothing.
    let said = "echo '{\"error\":\"nothing was deleted\"}'; exit 1";
    ctx.cfg.test_disk_worker = worker(&root, &script.replace("exit 9", said));
    assert_eq!(
        clean(&ctx).envelope.error.as_deref(),
        Some("nothing was deleted")
    );
    assert_eq!(
        records(&root).pop().unwrap().str_of("error").as_deref(),
        Some("nothing was deleted")
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A cargo target dir that a build holds is kept: the record says `kept`, not `deleted`.
#[test]
fn a_place_that_is_in_use_is_recorded_as_kept() {
    let (ctx, root) = rig("kept");
    let t = home(&root).join("git/app/target");
    std::fs::create_dir_all(t.join("debug")).unwrap();
    std::fs::write(
        t.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
    std::fs::write(t.join("debug/.cargo-lock"), "").unwrap();
    old(&home(&root));
    let build = std::fs::File::open(t.join("debug/.cargo-lock")).unwrap();
    build.try_lock().unwrap();
    let r = call(&ctx, "disk.clean", obj(vec![("class", s("build-output"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert!(t.is_dir());
    let rec = records(&root);
    let states: Vec<_> = rec.iter().filter_map(|l| l.str_of("state")).collect();
    assert_eq!(states, ["intent", "kept"]);
    assert!(rec[1].str_of("kept").unwrap().contains("is locked"));
    drop(build);
    let _ = std::fs::remove_dir_all(&root);
}

/// A cargo target dir by proof, with an empty repository that a build script made in it.
fn target(dir: &Path) {
    let git = dir.join("debug/build/btls-sys-0a1b/out/boringssl/.git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/master\n").unwrap();
    std::fs::write(
        dir.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    std::fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
}

/// 520 GB of cargo output sat in `~/rs-m5/target/<lane>` and no report showed it: the search knew only the code folders,
/// and the empty repositories that `btls-sys` makes would have held it. The first report sweeps the home folder, the next
/// one only lists the folders it kept, a new neighbour is found with no sweep, and a clean takes them.
#[test]
fn build_output_outside_the_code_folders_is_found_kept_in_mind_and_cleaned() {
    let (ctx, root) = rig("sweep");
    let h = home(&root);
    target(&h.join("rs-m5/target/lane-a"));
    target(&h.join("git/app/target"));
    std::fs::create_dir_all(h.join("rs-m5/target/corpus")).unwrap();
    std::fs::write(h.join("rs-m5/target/corpus/seed"), "mine").unwrap();
    old(&h);
    let report = || call(&ctx, "disk", obj(vec![])).envelope.data.unwrap();
    let found = |d: &Value, end: &str| -> Option<Value> {
        let all = d.field("places").and_then(Value::as_arr).unwrap();
        all.iter()
            .find(|p| p.str_of("path").unwrap().ends_with(end))
            .cloned()
    };
    let deep = |d: &Value| d.field("sweep").unwrap().field("deep").cloned();

    let d = report();
    assert_eq!(deep(&d), Some(b(true)));
    assert!(
        d.field("sweep").unwrap().get("dirs").is_none(),
        "the list of folders stays with helperd"
    );
    let a = found(&d, "rs-m5/target/lane-a").expect("the sweep finds it");
    assert_eq!(a.str_of("found_by").as_deref(), Some("sweep"));
    assert_eq!(a.field("safe_to_delete"), Some(&b(true)), "{a:?}");
    assert!(found(&d, "git/app/target")
        .unwrap()
        .get("found_by")
        .is_none());

    // The second report does not sweep, and still has it, with a neighbour made since.
    target(&h.join("rs-m5/target/lane-b"));
    target(&h.join("elsewhere/target"));
    old(&h.join("rs-m5"));
    let d = report();
    assert_eq!(deep(&d), Some(b(false)));
    assert!(found(&d, "lane-a").is_some() && found(&d, "lane-b").is_some());
    assert!(found(&d, "elsewhere/target").is_none(), "no sweep ran");

    // Another never-touch list: the next report sweeps again, and leaves what is fenced.
    let set = obj(vec![("pref", s("disk.never-touch")), ("value", s("~/git"))]);
    assert_eq!(call(&ctx, "prefs.set", set).exit, ExitCode::Ok);
    let d = report();
    assert_eq!(deep(&d), Some(b(true)));
    assert!(found(&d, "elsewhere/target").is_some() && found(&d, "git/app/target").is_none());

    let r = call(&ctx, "disk.clean", obj(vec![("class", s("build-output"))]));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert!(!h.join("rs-m5/target/lane-a").exists() && !h.join("rs-m5/target/lane-b").exists());
    assert!(
        h.join("rs-m5/target/corpus/seed").exists(),
        "not build output"
    );
    assert!(h.join("git/app/target").exists(), "never touched");
    assert!(records(&root)
        .iter()
        .any(|l| l.str_of("path").is_some_and(|p| p.ends_with("lane-a"))
            && l.str_of("state").as_deref() == Some("deleted")));
}
