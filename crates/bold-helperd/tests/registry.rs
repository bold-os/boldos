//! Registry regeneration end to end in test mode: fragments in a temp state directory, `registry.json`
//! written atomically, and the supervisor reload run as a fake script (no uid switch, no real supervisor).

use bold_helperd::regen::regen;
use bold_helperd::tree::{Budget, Tree};
use bold_helperd::{Config, Ctx};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bhreg{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state/registry/registry.d")).unwrap();
    dir
}

/// A fake `bold-sup`: records its argv and HOME, then exits with `code`.
fn fake_sup(root: &Path, code: i32) -> PathBuf {
    let p = root.join("fake-sup");
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"$HOME $*\" > \"{}\"\necho 'nope' >&2\nexit {code}\n",
            root.join("reload.args").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn ctx(root: &Path, code: i32) -> Ctx {
    let mut cfg = Config::under(root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.sup_exe = fake_sup(root, code);
    Ctx::open(cfg).unwrap()
}

fn frag(root: &Path, source: &str, text: &str) {
    std::fs::write(
        root.join(format!("state/registry/registry.d/{source}.json")),
        text,
    )
    .unwrap();
}

#[test]
fn regen_writes_the_registry_and_reloads_then_keeps_the_last_good_one() {
    let root = temp_root("a");
    let c = ctx(&root, 0);
    frag(
        &root,
        "core",
        r#"{"rows":[{"id":"canary","run":["/Library/BoldOS/bin/bold-canary"]}]}"#,
    );
    std::fs::write(
        root.join("state/registry/registry.d/.core.json.swp"),
        "junk",
    )
    .unwrap();

    let r = regen(&c, Tree::Main, None, Budget::Short).unwrap();
    assert_eq!((r.rows, r.sources.clone()), (1, vec!["core".to_string()]));
    assert!(r.reload.is_ok(), "{:?}", r.reload);
    let reg = root.join("state/registry/registry.json");
    let good = std::fs::read_to_string(&reg).unwrap();
    assert!(
        good.starts_with(r#"{"format":1,"rows":[{"id":"canary""#),
        "{good}"
    );
    assert_eq!(
        std::fs::metadata(&reg).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let args = std::fs::read_to_string(root.join("reload.args")).unwrap();
    let data = root.join("var/boldos").display().to_string();
    assert_eq!(
        args.trim(),
        format!("{data} reload --namespace co.boldos --tree bold --state {data}/sup --root {data}")
    );

    // A refused fragment: nothing is written, the last good registry stays, the problem is named.
    std::fs::remove_file(root.join("reload.args")).unwrap();
    frag(
        &root,
        "evil",
        r#"{"rows":[{"id":"evil","run":["/bin/sh","-c","id"]}]}"#,
    );
    let p = regen(&c, Tree::Main, None, Budget::Short).unwrap_err();
    assert!(
        p.len() == 1 && p[0].starts_with("evil: row 0 (evil): run[0]"),
        "{p:?}"
    );
    assert_eq!(std::fs::read_to_string(&reg).unwrap(), good);
    assert!(
        !root.join("reload.args").exists(),
        "no reload after a refusal"
    );

    let audit = std::fs::read_to_string(root.join("state/audit.jsonl")).unwrap();
    assert!(audit.contains("registry.regen -> ok") && audit.contains("registry.regen -> refused"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failed_reload_is_reported_and_the_registry_is_still_written() {
    let root = temp_root("b");
    let c = ctx(&root, 64);
    let r = regen(&c, Tree::Main, Some("t-test"), Budget::Short).unwrap();
    assert_eq!(r.rows, 0);
    let why = r.reload.unwrap_err();
    assert!(why.contains("exit 64") && why.contains("nope"), "{why}");
    assert_eq!(
        std::fs::read_to_string(root.join("state/registry/registry.json")).unwrap(),
        "{\"format\":1,\"rows\":[]}\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}
