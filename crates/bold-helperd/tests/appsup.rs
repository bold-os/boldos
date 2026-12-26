//! The apps tree's regen end to end in test mode (step 3b part 3a): fragments in `apps.d`, `apps.json` written with
//! each row's pool user, and the reload sent to the apps tree's client flags by a fake `bold-sup` (no real supervisor,
//! no uid switch).

use bold_helperd::regen::regen;
use bold_helperd::tree::{Budget, Tree};
use bold_helperd::{Config, Ctx};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bhapps{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state/receipts")).unwrap();
    dir
}

/// A fake `bold-sup`: records its argv, then exits with `code`.
fn ctx(root: &Path, code: i32) -> Ctx {
    let p = root.join("fake-sup");
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit {code}\n",
            root.join("sup.args").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = Config::under(root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.sup_exe = p;
    Ctx::open(cfg).unwrap()
}

fn receipt(root: &Path, id: &str, user: Option<(&str, u32)>) {
    let u = user.map_or(String::new(), |(n, uid)| {
        format!(r#","user":{{"name":"{n}","uid":{uid}}}"#)
    });
    std::fs::write(
        root.join(format!("state/receipts/app-{id}.json")),
        format!(r#"{{"id":"{id}"{u}}}"#),
    )
    .unwrap();
}

fn frag(c: &Ctx, id: &str, text: &str) {
    let d = Tree::Apps.fragments_dir(&c.cfg);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(format!("app-{id}.json")), text).unwrap();
}

const OLLAMA: &str = r#"{"rows":[{"id":"ollama","kind":"server","run":["/Library/BoldOS/components/ollama/1/ollama"]}]}"#;

#[test]
fn regen_writes_each_row_with_its_pool_user_and_reloads_the_apps_tree() {
    let root = temp_root("a");
    let c = ctx(&root, 0);
    receipt(&root, "ollama", Some(("_boldapp2", 902)));
    frag(&c, "ollama", OLLAMA);
    let r = regen(&c, Tree::Apps, None, Budget::Short).unwrap();
    assert_eq!(
        (r.rows, r.sources.clone()),
        (1, vec!["app-ollama".to_string()])
    );
    assert!(r.reload.is_ok(), "{:?}", r.reload);
    let doc = bold_proto::json::parse(
        &std::fs::read_to_string(Tree::Apps.registry_path(&c.cfg)).unwrap(),
    )
    .unwrap();
    let row = &doc.field("rows").and_then(|v| v.as_arr().cloned()).unwrap()[0];
    assert_eq!(row.num_of("user"), Some(902.0));
    assert_eq!(
        row.num_of("group"),
        Some(f64::from(bold_proto::paths::POOL_GID))
    );
    assert_eq!(row.str_of("tree").as_deref(), Some("apps"));
    // The reload went to the apps tree, not the main or root one.
    let args = std::fs::read_to_string(root.join("sup.args")).unwrap();
    assert!(
        args.starts_with("reload ") && args.contains("--tree apps"),
        "{args}"
    );
    for d in ["logs/_launchd", "events/sup"] {
        assert!(c.cfg.apps_data.join(d).is_dir(), "{d}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_fragment_of_an_app_with_no_pool_user_is_refused_and_the_last_good_registry_stays() {
    let root = temp_root("b");
    let c = ctx(&root, 0);
    receipt(&root, "ollama", Some(("_boldapp2", 902)));
    frag(&c, "ollama", OLLAMA);
    regen(&c, Tree::Apps, None, Budget::Short).unwrap();
    let good = std::fs::read_to_string(Tree::Apps.registry_path(&c.cfg)).unwrap();
    // A second app whose receipt names no pool user: its fragment is refused, nothing is written or reloaded.
    receipt(&root, "other", None);
    frag(
        &c,
        "other",
        r#"{"rows":[{"id":"other","kind":"server","run":["/Library/BoldOS/components/other/1/x"]}]}"#,
    );
    std::fs::remove_file(root.join("sup.args")).unwrap();
    let p = regen(&c, Tree::Apps, None, Budget::Short).unwrap_err();
    assert!(p.iter().any(|x| x.contains("app-other")), "{p:?}");
    assert_eq!(
        std::fs::read_to_string(Tree::Apps.registry_path(&c.cfg)).unwrap(),
        good
    );
    assert!(!root.join("sup.args").exists(), "no reload after a refusal");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failed_reload_still_writes_and_the_workstation_has_no_apps_tree() {
    let root = temp_root("c");
    let c = ctx(&root, 1);
    receipt(&root, "ollama", Some(("_boldapp2", 902)));
    frag(&c, "ollama", OLLAMA);
    let r = regen(&c, Tree::Apps, None, Budget::Short).unwrap();
    assert!(r.reload.unwrap_err().contains("apps supervisor reload"));
    assert!(Tree::Apps.registry_path(&c.cfg).is_file());
    // No apps tree: regen refuses, shutdown has nothing to do.
    let mut cfg = c.cfg.clone();
    cfg.profile = bold_helperd::Profile::Workstation;
    assert!(Tree::Apps.shutdown(&cfg).is_ok());
    let w = Ctx::open(cfg).unwrap();
    assert!(regen(&w, Tree::Apps, None, Budget::Short).unwrap_err()[0]
        .contains("no apps supervisor tree"));
    let _ = std::fs::remove_dir_all(&root);
}

/// A rollback (or a switch to an older renderer) removes a tree's plist BEFORE its bootout, so the shutdown must not
/// look at the plist: with none on disk, both trees still ask their own daemon to stop its rows.
#[test]
fn both_trees_are_shut_down_even_when_their_plist_is_gone() {
    let root = temp_root("d");
    let c = ctx(&root, 0);
    for name in ["rootsupd", "appsupd"] {
        assert!(!bold_helperd::plists::path(&c.cfg, name).exists());
    }
    Tree::Root.shutdown(&c.cfg).unwrap();
    Tree::Apps.shutdown(&c.cfg).unwrap();
    let args = std::fs::read_to_string(root.join("sup.args")).unwrap();
    let lines: Vec<&str> = args.lines().collect();
    assert_eq!(lines.len(), 2, "{args}");
    assert!(
        lines[0].starts_with("shutdown --json") && lines[0].contains("--tree root"),
        "{args}"
    );
    assert!(
        lines[1].starts_with("shutdown --json") && lines[1].contains("--tree apps"),
        "{args}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 3c-1: an app whose receipt says `runs_as: pool` is routed to the apps tree everywhere: its fragment is in `apps.d`,
/// its regen reloads the apps tree, a verb about its row goes to the apps tree, and the status read joins both
/// trees. An app without it stays in the main tree (the negative control).
#[test]
fn an_app_that_runs_as_its_pool_user_is_routed_to_the_apps_tree() {
    use bold_helperd::apptree;
    let root = temp_root("e");
    let c = ctx(&root, 0);
    // The fake answers `status` with one child named after its tree.
    std::fs::write(
        &c.cfg.sup_exe,
        format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\ncase \"$*\" in *'--tree apps'*) t=apps ;; *) t=main ;; esac\n[ \"$1\" = status ] && echo \"{{\\\"children\\\":[{{\\\"id\\\":\\\"$t-kid\\\"}}]}}\"\nexit 0\n",
            root.join("sup.args").display()
        ),
    )
    .unwrap();
    receipt(&root, "plain", None);
    assert_eq!(Tree::of_app(&c.cfg, "plain"), Tree::Main);
    let kids = apptree::children_with(&c.cfg, Budget::Short).unwrap();
    assert_eq!(
        kids.len(),
        1,
        "no app in the apps tree: only the main tree is asked"
    );
    std::fs::write(
        root.join("state/receipts/app-ollama.json"),
        r#"{"id":"ollama","runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#,
    )
    .unwrap();
    assert!(apptree::fragment_path(&c.cfg, "ollama").starts_with(Tree::Apps.fragments_dir(&c.cfg)));
    frag(&c, "ollama", OLLAMA);
    std::fs::remove_file(root.join("sup.args")).unwrap();
    let r = apptree::regen_for(&c, None, "ollama", Budget::Long).unwrap();
    assert_eq!(r.rows, 1);
    let args = std::fs::read_to_string(root.join("sup.args")).unwrap();
    assert!(
        args.starts_with("reload") && args.contains("--tree apps"),
        "{args}"
    );
    std::fs::remove_file(root.join("sup.args")).unwrap();
    let o = apptree::call_row(
        &c.cfg,
        &["start", "ollama", "--json"],
        "ollama",
        std::time::Duration::from_secs(5),
        Budget::Long,
    );
    assert!(o.success());
    let args = std::fs::read_to_string(root.join("sup.args")).unwrap();
    assert!(
        args.starts_with("start ollama") && args.contains("--tree apps"),
        "{args}"
    );
    let ids: Vec<String> = apptree::children_with(&c.cfg, Budget::Short)
        .unwrap()
        .iter()
        .filter_map(|k| k.str_of("id"))
        .collect();
    assert_eq!(ids, ["main-kid", "apps-kid"]);
    let _ = std::fs::remove_dir_all(&root);
}

/// The caller's budget reaches the apps tree too. One `launchctl print` with no answer (a loaded Mac) is tried again under
/// `Budget::Long`, so a status read before a stop, the stop's row verb and the reload are still sent to a moved app's tree.
#[test]
fn the_apps_tree_gets_the_callers_budget() {
    use bold_helperd::apptree;
    let root = temp_root("budget");
    let mut c = ctx(&root, 0);
    let r = root.display();
    let exe = |name: &str, body: String| {
        let p = root.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    c.cfg.sup_exe = exe("fake-sup", "echo '{\"children\":[]}'\n".into());
    // The next print about the apps tree's daemon fails while `<root>/busy` is there, and removes it.
    c.cfg.launchctl = exe(
        "launchctl",
        format!("case \"$2\" in *.appsupd) rm '{r}/busy' 2>/dev/null && exit 5;; esac\nprintf 'system/x = {{\\n\\tstate = running\\n\\tpid = 4321\\n}}\\n'\n"),
    );
    c.cfg.sup_judge = true;
    std::fs::write(
        root.join("state/receipts/app-ollama.json"),
        r#"{"id":"ollama","runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#,
    )
    .unwrap();
    frag(&c, "ollama", OLLAMA);
    let sent = |budget: Budget| {
        let busy = || std::fs::write(root.join("busy"), "").unwrap();
        busy();
        let reload = apptree::regen_for(&c, None, "ollama", budget)
            .unwrap()
            .reload;
        busy();
        let words = ["start", "ollama", "--json"];
        let limit = std::time::Duration::from_secs(5);
        let row = apptree::call_row(&c.cfg, &words, "ollama", limit, budget);
        busy();
        let kids = apptree::children_with(&c.cfg, budget);
        (reload.is_ok(), row.success(), kids.is_some())
    };
    assert_eq!(sent(Budget::Long), (true, true, true));
    // Negative control: a call with the short budget asks launchd once.
    assert_eq!(sent(Budget::Short), (false, false, false));
    let _ = std::fs::remove_dir_all(&root);
}

/// A rollback that takes the last app out of the apps tree leaves no pool receipt and no fragment in `apps.d`, but
/// `apps.json` still lists its rows: `regen_all` must clear them, or a row id would still route to the apps tree.
#[test]
fn regen_all_clears_the_rows_the_last_moved_app_left() {
    use bold_helperd::apptree;
    let root = temp_root("f");
    let c = ctx(&root, 0);
    std::fs::create_dir_all(root.join("state/registry/registry.d")).unwrap();
    let reg = Tree::Apps.registry_path(&c.cfg);
    std::fs::create_dir_all(reg.parent().unwrap()).unwrap();
    std::fs::write(
        &reg,
        r#"{"format":1,"rows":[{"id":"ollama","user":902,"group":4294967294}]}"#,
    )
    .unwrap();
    assert_eq!(apptree::of_row(&c.cfg, "ollama"), Tree::Apps);
    apptree::regen_all(&c, None, Budget::Long).unwrap();
    let doc = bold_proto::json::parse(&std::fs::read_to_string(&reg).unwrap()).unwrap();
    assert_eq!(
        doc.field("rows")
            .and_then(|r| r.as_arr().cloned())
            .unwrap()
            .len(),
        0
    );
    assert_eq!(apptree::of_row(&c.cfg, "ollama"), Tree::Main);
    let _ = std::fs::remove_dir_all(&root);
}

/// `boldos logs <row>` for a row of the apps tree reads that tree's log dir (`/var/boldos-apps/logs/<row>`); a row
/// in neither registry is unknown.
#[test]
fn the_logs_of_an_apps_tree_row_come_from_that_trees_log_dir() {
    let root = temp_root("g");
    let c = ctx(&root, 0);
    let reg = Tree::Apps.registry_path(&c.cfg);
    std::fs::create_dir_all(reg.parent().unwrap()).unwrap();
    std::fs::write(&reg, r#"{"format":1,"rows":[{"id":"ollama"}]}"#).unwrap();
    let dir = c.cfg.apps_data.join("logs/ollama");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("current"), "the apps tree's own line\n").unwrap();
    let (code, e) = bold_helperd::rowlog::read(&c.cfg, "ollama", None, None, false);
    assert_eq!(code, bold_proto::ExitCode::Ok, "{:?}", e.error);
    let text = bold_proto::json::to_string(&e.data.unwrap());
    assert!(text.contains("the apps tree's own line"), "{text}");
    let (code, _) = bold_helperd::rowlog::read(&c.cfg, "nope", None, None, false);
    assert_eq!(code, bold_proto::ExitCode::Usage);
    let _ = std::fs::remove_dir_all(&root);
}

/// The lifeboat acts only on the uids in its scope: each regen lists the moved apps' users beside its rules, before the
/// reload starts a row as one, and takes them off when the last app is gone. No app moved: no file.
#[test]
fn a_regen_tells_the_lifeboat_which_pool_users_run_rows() {
    let root = temp_root("h");
    let c = ctx(&root, 0);
    let file = bold_helperd::lifeboat::dir(&c.cfg).join(bold_proto::paths::POOL_UIDS_FILE);
    regen(&c, Tree::Apps, None, Budget::Short).unwrap();
    assert!(!file.exists(), "no app has moved");
    receipt(&root, "ollama", Some(("_boldapp2", 902)));
    frag(&c, "ollama", OLLAMA);
    // The fake supervisor copies the list as it is when the reload comes.
    let seen = root.join("seen");
    let text = format!("#!/bin/sh\ncp '{}' '{}'\n", file.display(), seen.display());
    std::fs::write(&c.cfg.sup_exe, text).unwrap();
    regen(&c, Tree::Apps, None, Budget::Short).unwrap();
    let want = "{\"v\":1,\"uids\":[902]}\n";
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), want);
    std::fs::remove_file(Tree::Apps.fragments_dir(&c.cfg).join("app-ollama.json")).unwrap();
    regen(&c, Tree::Apps, None, Budget::Short).unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "{\"v\":1,\"uids\":[]}\n"
    );
    // A new user that cannot be listed: refused before the reload.
    frag(&c, "ollama", OLLAMA);
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_file(&seen).unwrap();
    std::fs::create_dir_all(file.join("in-the-way")).unwrap();
    let e = regen(&c, Tree::Apps, None, Budget::Short).unwrap_err();
    assert!(e[0].contains("the lifeboat's"), "{e:?}");
    assert!(!seen.exists(), "no reload");
    let _ = std::fs::remove_dir_all(&root);
}
