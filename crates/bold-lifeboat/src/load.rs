//! Loading the rules file, and the two uid files beside it (`roles.json`, `pool-uids.json`).

use crate::rules::{self, LastResort, Mode, Rules};
use bold_lifeboat_contract::strict;
use std::path::Path;

/// What the rules in force are. The texts say why the file was refused and what runs instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RulesState {
    /// The file as it is on disk.
    Good,
    /// The file was refused: dry run, the other keys from the last good file.
    KeptLast(String),
    /// The file was refused and none was good since the start: dry run with the defaults.
    Defaults(String),
}

impl RulesState {
    /// status.json `rules`.
    pub fn text(&self) -> &str {
        match self {
            RulesState::Good => "ok",
            RulesState::KeptLast(why) | RulesState::Defaults(why) => why,
        }
    }
}

/// The stamps of the rules file and of the two uid files beside it: a change to any of them reloads all three. A file
/// that could not be read (`strict::Refused::Io`) has none, so the next poll sees a change and tries again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamps {
    pub rules: Option<strict::Stamp>,
    roles: Option<strict::Stamp>,
    pool: Option<strict::Stamp>,
}

impl Stamps {
    pub fn now(rules_path: &Path) -> Stamps {
        Stamps {
            rules: strict::stamp_of(rules_path),
            roles: strict::stamp_of(&roles_path(rules_path)),
            pool: strict::stamp_of(&pool_path(rules_path)),
        }
    }
}

pub struct Loaded {
    pub rules: Rules,
    pub state: RulesState,
    pub stamps: Stamps,
    /// The role uids (`protect::is_role`) from `roles.json` and the pool uids. Empty: no role uids.
    pub roles: Vec<u32>,
    /// One line for the log when a uid file was not used whole (absent, unsafe, invalid, a uid out of scope).
    pub roles_note: Option<String>,
}

/// The role-account file: `roles.json` in the rules file's directory.
fn roles_path(rules_path: &Path) -> std::path::PathBuf {
    rules_path.with_file_name("roles.json")
}

/// The list `key` of a uid file `{"v":1,"<key>":[...]}`, read with the rules file's checks (`strict::read_checked`: owned
/// by `owner`, no group or world write, one link, not a symlink, the size cap). `Ok(None)`: no such file. An item that is
/// no uid at all is None. Takes `stamp` away on a read error (`Stamps`).
fn read_uids(
    path: &Path,
    owner: u32,
    key: &str,
    stamp: &mut Option<strict::Stamp>,
) -> Result<Option<Vec<Option<u32>>>, String> {
    use bold_proto::json::Value;
    let text = match strict::read_checked(path, owner, rules::MAX_LEN) {
        Ok((t, _)) => t,
        Err(strict::Refused::Absent) => return Ok(None),
        Err(e) => {
            if matches!(e, strict::Refused::Io(_)) {
                *stamp = None;
            }
            return Err(e.text_as("rules file"));
        }
    };
    let v = bold_proto::json::parse(&text).map_err(|_| "not JSON")?;
    let keys_ok = v
        .as_obj()
        .is_some_and(|o| o.iter().all(|(k, _)| k == "v" || k == key));
    let list = v.field(key).and_then(Value::as_arr);
    let (true, Some(1), Some(list)) = (keys_ok, v.field("v").and_then(Value::as_i64), list) else {
        return Err(format!("want {{\"v\":1,\"{key}\":[...]}}"));
    };
    let uid = |x: &Value| x.as_i64().and_then(|n| u32::try_from(n).ok());
    Ok(Some(list.iter().map(uid).collect()))
}

/// `roles.json` (2026-12-14, privilege review P6): `{"v":1,"role_uids":[201,...]}`, written by postinstall from the
/// role account that runs workloads (`_boldsvc` only: `_boldweb` runs only the dashboard, and a role uid outside the
/// rules' `uids` is dropped below). It is a separate file, not a key of `rules.json`, so a rollback to a release that
/// does not know it still reads its rules (an older lifeboat refuses an unknown rules key, and a refused file would
/// leave the Mac without its lifeboat). Never refuses the rules: a missing, unsafe or invalid file gives no role uids,
/// and a uid not in `uids` (the rules' scope) is left out for this load; each case returns one line for the log.
/// Returns (role uids, note); `stamp` as in `read_uids`.
fn load_roles(
    path: &Path,
    owner: u32,
    uids: &[u32],
    stamp: &mut Option<strict::Stamp>,
) -> (Vec<u32>, Option<String>) {
    let bad = |why: &str| {
        (
            Vec::new(),
            Some(format!("roles.json ignored, no role uids: {why}")),
        )
    };
    let list = match read_uids(path, owner, "role_uids", stamp) {
        Ok(Some(l)) => l,
        Ok(None) => return (Vec::new(), Some("roles.json absent: no role uids".into())),
        Err(why) => return bad(&why),
    };
    if list.len() > rules::MAX_UIDS {
        return bad("too many role_uids");
    }
    let mut roles = Vec::new();
    let mut out: Vec<u32> = Vec::new();
    for u in list {
        let Some(u) = u.filter(|u| *u != 0) else {
            return bad("a role uid is not a uid above 0");
        };
        if uids.contains(&u) {
            roles.push(u);
        } else {
            out.push(u);
        }
    }
    let note = (!out.is_empty()).then(|| {
        format!("roles.json: role uids {out:?} are not in the rules' uids: ignored for this load")
    });
    (roles, note)
}

/// The pool users that run app rows: `pool-uids.json` in the rules file's directory.
fn pool_path(rules_path: &Path) -> std::path::PathBuf {
    rules_path.with_file_name(bold_proto::paths::POOL_UIDS_FILE)
}

/// `pool-uids.json` (2026-12-21): `{"v":1,"uids":[902,...]}`, written by helperd from the rows of the apps tree. Such a
/// row ran as `_boldsvc`, a role uid in the rules' scope, before its app moved to its own user, so its uid is in scope
/// and a role uid too, or the lifeboat would no longer act on it. Only the uids listed, never the whole block, and only
/// ones in the block (`ID_MIN..=ID_MAX`). A separate file for the reasons of `roles.json`, with the same checks:
/// an older lifeboat ignores it. Absent is the usual case (no app has moved). Returns (uids, note); `stamp` as in
/// `read_uids`.
fn load_pool(
    path: &Path,
    owner: u32,
    stamp: &mut Option<strict::Stamp>,
) -> (Vec<u32>, Option<String>) {
    use bold_proto::paths::{ID_MAX, ID_MIN};
    let bad = |why: &str| {
        let note = format!("{} ignored: {why}", bold_proto::paths::POOL_UIDS_FILE);
        (Vec::new(), Some(note))
    };
    let list = match read_uids(path, owner, "uids", stamp) {
        Ok(Some(l)) => l,
        Ok(None) => return (Vec::new(), None),
        Err(why) => return bad(&why),
    };
    let mut uids: Vec<u32> = Vec::new();
    for u in list {
        match u {
            Some(u) if (ID_MIN..=ID_MAX).contains(&u) => {
                if !uids.contains(&u) {
                    uids.push(u);
                }
            }
            _ => return bad("a uid is not in the BoldOS block"),
        }
    }
    (uids, None)
}

pub fn owner_for_rules(euid: u32) -> u32 {
    // Root reads only root's rules. A lifeboat run as another user (a test) reads that user's.
    euid
}

/// Load the rules. On ANY refusal (absent, unsafe, invalid) the mode is forced to dry-run: a disarm that wrote a
/// file the lifeboat cannot read must still disarm it (2026-12-12 review). The other keys keep the last good rules
/// (so the scope and protect list stay what they were), or the defaults when none was ever good.
pub fn load_rules(path: &Path, prev: Option<&Loaded>) -> (Loaded, Option<String>) {
    let owner = owner_for_rules(bold_sys::euid());
    // Before the reads: a change during them has another stamp, and the next poll reads it.
    let mut stamps = Stamps::now(path);
    let (mut rules, state, refused) = match rules::load(path, owner) {
        Ok((r, read)) => {
            stamps.rules = Some(read);
            (r, RulesState::Good, None)
        }
        Err(e) => {
            if matches!(e, strict::Refused::Io(_)) {
                stamps.rules = None;
            }
            let why = e.text_as("rules file");
            let (rules, state) = match prev {
                Some(Loaded {
                    rules,
                    state: RulesState::Good | RulesState::KeptLast(_),
                    ..
                }) => (
                    Rules {
                        mode: Mode::DryRun,
                        last_resort: LastResort::DryRun,
                        ..rules.clone()
                    },
                    RulesState::KeptLast(format!(
                        "{why}; dry run, with the last good rules otherwise"
                    )),
                ),
                Some(Loaded {
                    state: RulesState::Defaults(_),
                    ..
                })
                | None => (
                    Rules::default(),
                    RulesState::Defaults(format!("{why}; dry run with the defaults")),
                ),
            };
            (rules, state, Some(why))
        }
    };
    let (mut roles, mut roles_note) =
        load_roles(&roles_path(path), owner, &rules.uids, &mut stamps.roles);
    // Only where the rules cover the BoldOS workloads (a role uid in their scope): an owner who took `_boldsvc` out of
    // `uids` took the apps out, whichever user they run as.
    if !roles.is_empty() {
        let (pool, note) = load_pool(&pool_path(path), owner, &mut stamps.pool);
        for u in pool {
            for l in [&mut rules.uids, &mut roles] {
                if !l.contains(&u) {
                    l.push(u);
                }
            }
        }
        roles_note = match (roles_note.take(), note) {
            (Some(a), Some(b)) => Some(format!("{a}; {b}")),
            (a, b) => a.or(b),
        };
    }
    let loaded = Loaded {
        rules,
        state,
        stamps,
        roles,
        roles_note,
    };
    (loaded, refused)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lifeboat-d-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// An app that moved to its own pool user stays in the lifeboat's reach: the uids of `pool-uids.json` are in scope and
    /// role uids, on top of the rules, but only while the rules cover the BoldOS workloads. A bad file adds nothing and
    /// never refuses the rules.
    #[test]
    fn a_moved_apps_uid_is_in_scope_only_with_the_boldos_workloads() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("pool");
        let f = d.join("rules.json");
        let put = |name: &str, text: &str| {
            let p = d.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        put("rules.json", r#"{"v":1,"mode":"armed","uids":[201]}"#);
        put("roles.json", r#"{"v":1,"role_uids":[201]}"#);
        let load = || {
            let (ld, refused) = load_rules(&f, None);
            assert!(refused.is_none() && ld.rules.mode == Mode::Armed);
            (ld.rules.uids.clone(), ld.roles.clone(), ld.roles_note)
        };
        assert_eq!(load(), (vec![201], vec![201], None), "no app has moved");
        put("pool-uids.json", r#"{"v":1,"uids":[902,905,902]}"#);
        let all = vec![201, 902, 905];
        assert_eq!(load(), (all.clone(), all, None));
        for bad in [
            r#"{"v":1,"uids":[902,501]}"#,
            r#"{"v":1,"uids":[0]}"#,
            r#"{"v":1,"uids":[1000]}"#,
            r#"{"v":2,"uids":[902]}"#,
            r#"{"v":1,"uids":[902],"x":1}"#,
            "not json",
        ] {
            put("pool-uids.json", bad);
            let (uids, roles, note) = load();
            assert_eq!((uids, roles), (vec![201], vec![201]), "{bad}");
            assert!(note.unwrap().contains("pool-uids.json ignored"), "{bad}");
        }
        // Another scope (the owner's own uid, no BoldOS workload in it): the file adds nothing.
        put("pool-uids.json", r#"{"v":1,"uids":[902]}"#);
        put("rules.json", r#"{"v":1,"mode":"armed","uids":[501]}"#);
        let (uids, roles, _) = load();
        assert_eq!((uids, roles), (vec![501], vec![]));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The stamp of a file that could not be read is not kept, or its one failed read would stand until somebody writes
    /// the file again.
    #[test]
    fn a_file_that_could_not_be_read_is_read_again_at_the_next_poll() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("read-error");
        let f = d.join("rules.json");
        let texts = [
            ("rules.json", r#"{"v":1,"mode":"armed","uids":[201]}"#),
            ("roles.json", r#"{"v":1,"role_uids":[201]}"#),
            ("pool-uids.json", r#"{"v":1,"uids":[902]}"#),
        ];
        for (name, text) in texts {
            let p = d.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        // An ACL makes the open fail and leaves the stamp as it is, like a full file table.
        let chmod = |args: &[&str], p: &Path| {
            let ok = std::process::Command::new("/bin/chmod")
                .args(args)
                .arg(p)
                .status();
            assert!(ok.unwrap().success());
        };
        let good = load_rules(&f, None).0;
        assert_eq!(good.roles, [201, 902]);
        assert_eq!(Stamps::now(&f), good.stamps, "nothing to read");
        for (name, _) in texts {
            let p = d.join(name);
            chmod(&["+a", "everyone deny read"], &p);
            let failed = load_rules(&f, Some(&good)).0;
            assert_ne!(Stamps::now(&f), failed.stamps, "{name}: tried again");
            let again = load_rules(&f, Some(&failed)).0;
            assert_eq!(again.stamps, failed.stamps, "{name}: still not read");
            chmod(&["-N"], &p);
            let back = load_rules(&f, Some(&again)).0;
            assert_eq!((back.rules.mode, back.roles), (Mode::Armed, vec![201, 902]));
            assert_eq!(Stamps::now(&f), back.stamps);
        }
        // Negative control: a file that was read and refused waits for a change.
        std::fs::write(&f, "not json").unwrap();
        let bad = load_rules(&f, Some(&good)).0;
        assert_eq!(Stamps::now(&f), bad.stamps);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Both uid files refuse the same faults, each in its own words.
    #[test]
    fn each_uid_file_says_why_it_was_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("notes");
        let f = d.join("uids.json");
        let me = bold_sys::euid();
        let put = |text: &str| {
            std::fs::write(&f, text).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        let roles = || load_roles(&f, me, &[201], &mut None);
        let pool = || load_pool(&f, me, &mut None);
        assert_eq!(roles().1.unwrap(), "roles.json absent: no role uids");
        assert_eq!(pool(), (vec![], None));
        let many = vec!["201"; bold_lifeboat_contract::rules::MAX_UIDS + 1].join(",");
        for (text, why) in [
            ("no", "not JSON"),
            (
                r#"{"v":2,"role_uids":[]}"#,
                r#"want {"v":1,"role_uids":[...]}"#,
            ),
            (
                r#"{"v":1,"role_uids":[],"x":1}"#,
                r#"want {"v":1,"role_uids":[...]}"#,
            ),
            (
                &format!(r#"{{"v":1,"role_uids":[{many}]}}"#),
                "too many role_uids",
            ),
            (
                r#"{"v":1,"role_uids":[0]}"#,
                "a role uid is not a uid above 0",
            ),
            (
                r#"{"v":1,"role_uids":["201"]}"#,
                "a role uid is not a uid above 0",
            ),
        ] {
            put(text);
            let note = format!("roles.json ignored, no role uids: {why}");
            assert_eq!(roles(), (vec![], Some(note)));
        }
        for (text, why) in [
            ("no", "not JSON"),
            (r#"{"v":2,"uids":[]}"#, r#"want {"v":1,"uids":[...]}"#),
            (r#"{"v":1,"uids":[],"x":1}"#, r#"want {"v":1,"uids":[...]}"#),
            (r#"{"v":1,"uids":902}"#, r#"want {"v":1,"uids":[...]}"#),
            (
                r#"{"v":1,"uids":[501]}"#,
                "a uid is not in the BoldOS block",
            ),
            (
                r#"{"v":1,"uids":["902"]}"#,
                "a uid is not in the BoldOS block",
            ),
        ] {
            put(text);
            let note = format!("pool-uids.json ignored: {why}");
            assert_eq!(pool(), (vec![], Some(note)));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn role_uids_come_from_a_safe_roles_json_and_never_refuse_the_rules() {
        // 2026-12-14 (P6, rollback safety): the role uids live in roles.json beside rules.json, not in rules.json, so
        // a rollback to an older lifeboat (which refuses an unknown rules key) still reads its rules.
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("roles");
        let (f, rf) = (d.join("rules.json"), d.join("roles.json"));
        let me = bold_sys::euid();
        let (svc, web) = (me + 1, me + 2);
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        std::fs::write(
            &f,
            format!(r#"{{"v":1,"mode":"armed","uids":[{svc},{web}]}}"#),
        )
        .unwrap();
        mode(&f, 0o644);
        // Absent: no role uids (the behaviour before P6), one note, the rules good.
        let (ld, refused) = load_rules(&f, None);
        assert!(refused.is_none() && ld.rules.mode == Mode::Armed);
        assert!(ld.roles.is_empty());
        assert_eq!(
            ld.roles_note.as_deref(),
            Some("roles.json absent: no role uids")
        );
        // Valid: the role uids, here both in scope.
        std::fs::write(&rf, format!(r#"{{"v":1,"role_uids":[{svc},{web}]}}"#)).unwrap();
        mode(&rf, 0o644);
        let (ld, refused) = load_rules(&f, None);
        assert!(refused.is_none());
        assert_eq!(
            (ld.roles.clone(), ld.roles_note.clone()),
            (vec![svc, web], None)
        );
        // A uid not in the rules' uids is left out for this load, with a note; the rest stays.
        std::fs::write(&rf, format!(r#"{{"v":1,"role_uids":[{svc},88]}}"#)).unwrap();
        let (ld, refused) = load_rules(&f, None);
        assert!(refused.is_none() && ld.roles == [svc]);
        assert!(
            ld.roles_note.as_deref().unwrap().contains("[88]"),
            "{:?}",
            ld.roles_note
        );
        // Unsafe or invalid: ignored, no role uids, the rules still good and armed.
        std::fs::write(&rf, format!(r#"{{"v":1,"role_uids":[{svc}]}}"#)).unwrap();
        mode(&rf, 0o664);
        let (ld, refused) = load_rules(&f, None);
        assert!(refused.is_none() && ld.rules.mode == Mode::Armed && ld.roles.is_empty());
        assert!(ld
            .roles_note
            .as_deref()
            .unwrap()
            .contains("group or world writable"));
        mode(&rf, 0o644);
        // Owned by another uid than the one required (root on a box; here the test's uid + 1).
        let (roles, note) = load_roles(&rf, me + 1, &[svc], &mut None);
        assert!(roles.is_empty() && note.unwrap().contains("is owned by uid"));
        for bad in [
            "not json".to_string(),
            r#"{"v":2,"role_uids":[1]}"#.to_string(),
            format!(r#"{{"v":1,"role_uids":[{svc}],"x":1}}"#),
            r#"{"v":1,"role_uids":[0]}"#.to_string(),
            r#"{"v":1,"role_uids":"201"}"#.to_string(),
        ] {
            std::fs::write(&rf, &bad).unwrap();
            let (ld, refused) = load_rules(&f, None);
            assert!(refused.is_none() && ld.roles.is_empty(), "{bad}");
            assert!(ld.roles_note.is_some(), "{bad}");
        }
        // Negative control: the same valid text read again gives the roles (the checks above were the reason).
        std::fs::write(&rf, format!(r#"{{"v":1,"role_uids":[{svc}]}}"#)).unwrap();
        assert_eq!(load_rules(&f, None).0.roles, [svc]);
        // rules.json is parsed as on main: a role_uids key there is refused (an unknown key), as an older lifeboat
        // would refuse it.
        std::fs::write(
            &f,
            format!(r#"{{"v":1,"mode":"armed","uids":[{svc}],"role_uids":[{svc}]}}"#),
        )
        .unwrap();
        assert!(load_rules(&f, None).1.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn any_refused_rules_file_forces_dry_run_and_keeps_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("refuse");
        let f = d.join("rules.json");
        let me = bold_sys::euid();
        std::fs::write(
            &f,
            format!(
                r#"{{"v":1,"mode":"armed","last_resort":"armed","uids":[{}],"protect":[{{"name":"keepme"}}]}}"#,
                me + 1
            ),
        )
        .unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (good, refused) = load_rules(&f, None);
        assert!(refused.is_none(), "{:?}", good.state);
        assert_eq!(good.state.text(), "ok");
        assert_eq!(good.rules.mode, Mode::Armed);
        assert_eq!(good.rules.last_resort, LastResort::Armed);
        // Any user can hard-link a file they can read. A reload would refuse it, so the link must not cause one.
        std::fs::hard_link(&f, d.join("link")).unwrap();
        assert_eq!(Stamps::now(&f), good.stamps, "a new link is no change");
        std::fs::remove_file(d.join("link")).unwrap();
        // A broken file (a disarm that wrote garbage), a missing file, an unsafe file: each one disarms.
        for broken in ["not json", "", r#"{"v":1,"mode":"armed","uids":[0]}"#] {
            std::fs::write(&f, broken).unwrap();
            let (next, why) = load_rules(&f, Some(&good));
            let kept = format!(
                "{}; dry run, with the last good rules otherwise",
                why.unwrap()
            );
            assert_eq!(next.state, RulesState::KeptLast(kept));
            let again = load_rules(&f, Some(&next)).0;
            assert_eq!(again.state, next.state, "a second refusal");
            assert_eq!(again.rules, next.rules, "a second refusal keeps them too");
            assert_eq!(next.rules.mode, Mode::DryRun, "{broken:?}");
            assert_eq!(next.rules.last_resort, LastResort::DryRun, "{broken:?}");
            assert_eq!(next.rules.uids, good.rules.uids, "the scope is kept");
            assert_eq!(
                next.rules.protect, good.rules.protect,
                "the protect list is kept"
            );
        }
        std::fs::remove_file(&f).unwrap();
        let never_good = load_rules(&f, None).0;
        assert!(
            matches!(&never_good.state, RulesState::Defaults(t) if t.ends_with("; dry run with the defaults"))
        );
        let still = load_rules(&f, Some(&never_good)).0;
        assert_eq!(still.state, never_good.state);
        assert_eq!(still.rules, Rules::default());
        assert_eq!(
            load_rules(&f, Some(&good)).0.rules.mode,
            Mode::DryRun,
            "absent"
        );
        std::fs::write(&f, "{}").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            load_rules(&f, Some(&good)).0.rules.mode,
            Mode::DryRun,
            "world writable"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
