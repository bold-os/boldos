//! An exclusion that was made keeps its receipt, also when the list cannot be read back after it: without the receipt
//! `include` and uninstall leave it in the list for good. Fakes stand in for `bold-mdexclude` and `tmutil`.

use bold_helperd::{Config, Ctx};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A root with the fake `name` (a shell script; `$d` is the root) and the config that runs it.
fn rig(tag: &str, name: &str, script: &str) -> (Config, PathBuf) {
    let root = std::env::temp_dir().join(format!("bhex{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("state")).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let fake = root.join(name);
    let text = format!("#!/bin/sh\nd=\"$(dirname \"$0\")\"\n{script}");
    std::fs::write(&fake, text).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    (cfg, root)
}

/// The add makes the change and answers success or a failure, and every `list` after it fails.
#[test]
fn a_spotlight_receipt_stays_when_the_list_cannot_be_read_back() {
    spotlight_receipt_stays("spot", "echo '{\"ok\":true}'");
    spotlight_receipt_stays("spotfail", "exit 75");
}

fn spotlight_receipt_stays(tag: &str, answer: &str) {
    let script = format!(
        "case \"$1\" in\n\
         list) [ -e \"$d/added\" ] && exit 1; echo '{{\"ok\":true,\"paths\":[]}}' ;;\n\
         add) touch \"$d/added\"; {answer} ;;\nesac\n"
    );
    let (mut cfg, root) = rig(tag, "bold-mdexclude", &script);
    cfg.mdexclude = root.join("bold-mdexclude");
    let ctx = Ctx::open(cfg).unwrap();
    let r = bold_helperd::spotlight::exclude_path(&ctx, "one", &root.join("data"), "t-1");
    assert!(r.is_err(), "still a failure");
    assert!(root.join("added").exists());
    assert!(root.join("state/receipts/spotlight-one.json").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

/// `addexclusion` makes the change and answers success or a failure, and every `isexcluded` after it fails.
#[test]
fn a_time_machine_receipt_stays_when_the_exclusion_cannot_be_read_back() {
    for (tag, answer) in [("tm", "exit 0"), ("tmfail", "exit 1")] {
        let (code, receipt) = tm_exclude(tag, "exit 1", &format!("touch \"$d/added\"; {answer}"));
        assert_ne!(code, bold_proto::ExitCode::Ok, "{tag}: still a failure");
        assert!(receipt, "{tag}");
    }
}

/// The read-back decides after a failed `addexclusion`: an exclusion it shows is made, one it does not show is not.
#[test]
fn a_failed_time_machine_exclude_is_what_the_read_back_shows() {
    let shows = "echo \"[Excluded]    $2\"; exit 0";
    let (code, receipt) = tm_exclude("tmmade", shows, "touch \"$d/added\"; exit 1");
    assert_eq!((code, receipt), (bold_proto::ExitCode::Ok, true));
    let (code, receipt) = tm_exclude("tmnot", shows, "exit 1");
    assert_eq!((code, receipt), (bold_proto::ExitCode::VerifyFailed, false));
}

/// `tmutil addexclusion` waits up to 11 s for Spotlight: it runs only when `isexcluded` does not show the attribute that
/// BoldOS set itself.
#[test]
fn an_exclusion_that_shows_needs_no_slow_tmutil() {
    let shows = "/usr/bin/xattr -px com.apple.metadata:com_apple_backup_excludeItem \"$2\" | /usr/bin/xxd -r -p \
                 | /usr/bin/plutil -p - | grep -q com.apple.backupd";
    for (tag, seen, slow) in [("tmfast", shows, false), ("tmslow", "false", true)] {
        let script = format!(
            "case \"$1\" in\n\
             isexcluded) if {seen}; then echo \"[Excluded]    $2\"; else echo \"[Included]    $2\"; fi ;;\n\
             addexclusion) touch \"$d/slow\" ;;\nesac\n"
        );
        let (mut cfg, root) = rig(tag, "tmutil", &script);
        cfg.tmutil = root.join("tmutil");
        let folder = root.join("a folder");
        std::fs::create_dir(&folder).unwrap();
        assert!(bold_helperd::tmutil::add_exclusion(&cfg, None, &folder).success());
        assert_eq!(root.join("slow").exists(), slow, "{tag}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// `disk.tm.exclude` of one place with a fake `tmutil`: `add` is its `addexclusion`, `after` its `isexcluded` once
/// `$d/added` is there. The exit code, and whether the receipt is there.
fn tm_exclude(tag: &str, after: &str, add: &str) -> (bold_proto::ExitCode, bool) {
    let script = format!(
        "case \"$1\" in\n\
         isexcluded) [ -e \"$d/added\" ] && {{ {after}; }}; echo \"[Included]    $2\" ;;\n\
         addexclusion) {add} ;;\nesac\n"
    );
    let (mut cfg, root) = rig(tag, "tmutil", &script);
    cfg.tmutil = root.join("tmutil");
    let ctx = Ctx::open(cfg).unwrap();
    let target = root.join("state/test-owner-home/git/app/target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(
        target.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )
    .unwrap();
    std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
    let data = bold_helperd::disk::report(&ctx).1.data.unwrap();
    let place = data
        .field("places")
        .and_then(|p| p.as_arr())
        .unwrap()
        .iter()
        .filter_map(|p| p.str_of("place"))
        .find(|p| p.starts_with("target-app-"))
        .unwrap();
    let (code, _) = bold_helperd::tm::run(&ctx, true, &place, false, "t-1");
    let receipt = root.join(format!("state/receipts/tm-{place}.json"));
    let there = receipt.is_file();
    let _ = std::fs::remove_dir_all(&root);
    (code, there)
}
