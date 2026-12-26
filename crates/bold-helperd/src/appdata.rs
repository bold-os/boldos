//! An app's data moves to its own pool user (step 3b part 2 of `docs/plans/2026-12-21-app-trust.md`). The move
//! (`boldos app isolate`, `appmove.rs`) takes the app's rows to the apps tree, calls `to_pool` and sets the receipt's
//! `runs_as` to `pool`; its undo calls `back_to_svc`. Data and rows move together: data that is the pool user's would
//! be out of the reach of rows that run as `_boldsvc`.
//!
//! `to_pool`: `${data}` becomes the pool user's, mode 0700. An app with session data gets 0710 instead, because the
//! session row (the owner, a member of `_boldctl`, the group `${data}` keeps) must pass through to `${data}/<dir>`. It
//! may not list `${data}`. Then each entry inside that `_boldsvc` owns becomes the pool user's, with the walk of
//! `pkgsession::reown`:
//! - nothing is followed and nothing is copied;
//! - a link, a file with more than one link, a fifo, a socket or a device is left as it is and named;
//! - an entry of another uid is left as it is and not entered (the session data is the owner's: it stays so);
//! - a setuid or setgid bit is cleared.
//!
//! root opens `${data}` from `<state>` down without following a link (`appdirs::open_data`) and changes only the open
//! descriptor. `back_to_svc` is the other way: `_boldsvc`'s, 0750, and each entry the pool user owns becomes `_boldsvc`'s.
//!
//! The session data dirs keep their owner; their rows' user changes, in the ACL entries and for the files the rows made
//! (`pkgsession::change_user`). The secrets are in `${data}` and move with it. What helperd writes later (a secret, a
//! dir, the ACL entry at a start) goes to the user the rows run as (`pkgneeds::row_user`).
//!
//! Not closed: `data/apps` itself, which `_boldsvc` owns, so a `_boldsvc` row could rename an app's `${data}` away. It
//! cannot read inside it.

use crate::appdirs;
use crate::appdirs::SVC_USER;
use crate::appdirs::{open_data, svc_ids};
use crate::pkgsession::{change_user, reown, Acl, Reowned, Walk};
use crate::pool::User;
use crate::Config;
use bold_proto::json::Value;
use bold_proto::verify::VerifyLine;
use nix::sys::stat::Mode;
use std::os::unix::fs::MetadataExt;

/// The receipt key that says where an app's rows run (`tree::RUNS_AS`).
pub use crate::tree::RUNS_AS;

/// Do the app's rows run as its pool user (the receipt says `runs_as: pool`)?
pub fn runs_as_pool(receipt: &Value) -> bool {
    receipt.str_of(RUNS_AS).as_deref() == Some("pool")
}

/// The mode of `${data}` when it is the pool user's: 0700, or 0710 when the app has session data (the owner's session
/// row passes through to `${data}/<dir>`; it may not list `${data}`).
pub fn pool_mode(has_session: bool) -> u32 {
    if has_session {
        0o710
    } else {
        0o700
    }
}

fn at(app: &str, what: &str, e: &dyn std::fmt::Display) -> String {
    format!("{app}: data: {what}: {e}")
}

/// `${data}` and what `_boldsvc` owns in it become the pool user's, mode `pool_mode`, and each session data dir of
/// `dirs` changes its rows' user (`pkgsession::change_user`). Run again it finishes a half-done one. A failure leaves
/// some of both: the caller's undo is `back_to_svc`.
pub fn to_pool(cfg: &Config, app: &str, user: &User, dirs: &[String]) -> Result<Reowned, String> {
    let (svc, _) = svc_ids(cfg)?;
    let uid = crate::pool::run_uid(cfg, user);
    let (from, to) = ((svc, SVC_USER), (uid, user.name.as_str()));
    let mut out = move_data(cfg, app, (svc, uid), pool_mode(!dirs.is_empty()), false)?;
    for d in dirs {
        add(&mut out, app, d, change_user(cfg, app, d, from, to, false)?);
    }
    Ok(out)
}

/// What `to_pool` could not finish or would leave out of the app's reach, found by a read of `${data}` that changes
/// nothing, so a move refuses before it stops the app: too many entries, too deep, a file with a second name, an entry
/// of another uid. A link and a socket are left as they are by the re-own and do not count (a row makes its socket
/// again). The rows still run, so an entry may go meanwhile; `to_pool` checks each one again.
pub fn preflight(cfg: &Config, app: &str, dirs: &[String]) -> Result<Vec<String>, String> {
    let (svc, _) = svc_ids(cfg)?;
    let top = appdirs::data_dir(cfg, app);
    crate::appdirs::real_dirs(cfg, &top)?;
    let mut out = Vec::new();
    let mut n = 0usize;
    let mut todo = vec![(top.clone(), 0usize)];
    while let Some((d, depth)) = todo.pop() {
        if depth >= crate::pkgsession::REOWN_DEPTH {
            out.push(format!("{}: too deep", d.display()));
            continue;
        }
        let rd = match std::fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", d.display())),
        };
        for e in rd {
            let p = e.map_err(|e| format!("{}: {e}", d.display()))?.path();
            let m = match std::fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", p.display())),
            };
            n += 1;
            if n > crate::pkgsession::REOWN_MAX {
                out.push(format!(
                    "more than {} entries",
                    crate::pkgsession::REOWN_MAX
                ));
                return Ok(out);
            }
            if !(m.is_dir() || m.is_file()) {
                continue;
            }
            // In the session data an entry is the owner's or `_boldsvc`'s.
            let session = p
                .strip_prefix(&top)
                .ok()
                .and_then(|r| r.iter().next())
                .is_some_and(|f| dirs.iter().any(|d| std::ffi::OsStr::new(d) == f));
            if m.uid() != svc && !(session && Some(m.uid()) == cfg.owner_uid) {
                out.push(format!("{}: it belongs to uid {}", p.display(), m.uid()));
            } else if m.is_file() && m.nlink() != 1 {
                out.push(format!("{}: it has {} names", p.display(), m.nlink()));
            } else if m.is_dir() {
                // A session dir is the top of a walk of its own (`change_user`).
                let level = if session && d == top { 0 } else { depth + 1 };
                todo.push((p, level));
            }
        }
    }
    Ok(out)
}

/// The other way (the move's rollback, and `app.remove`): `${data}` and what the pool user owns in it, and in the
/// session data, become `_boldsvc`'s again, 0750. Every part is tried, whatever failed before it, with no limit on the
/// entries (the app may have made more since). Err: something did not go back; run it again. Until it is Ok the pool
/// user must not be freed (`pool::free` gives what is left in the data to root).
pub fn back_to_svc(
    cfg: &Config,
    app: &str,
    user: &User,
    dirs: &[String],
) -> Result<Reowned, String> {
    let (svc, _) = svc_ids(cfg)?;
    let uid = crate::pool::run_uid(cfg, user);
    let (from, to) = ((uid, user.name.as_str()), (svc, SVC_USER));
    let mut out = Reowned::default();
    let mut failed = Vec::new();
    // The session data first: once `${data}` is `_boldsvc`'s 0750 again, its other rows can reach what is in it.
    for d in dirs {
        match change_user(cfg, app, d, from, to, true) {
            Ok(r) => add(&mut out, app, d, r),
            Err(e) => failed.push(e),
        }
    }
    match move_data(cfg, app, (uid, svc), 0o750, true) {
        Ok(r) => {
            out.entries += r.entries;
            out.skipped.extend(r.skipped);
        }
        Err(e) => failed.push(e),
    }
    if failed.is_empty() {
        Ok(out)
    } else {
        Err(failed.join("; "))
    }
}

/// Add the walk of the session dir `d` to `out`.
fn add(out: &mut Reowned, app: &str, d: &str, r: Reowned) {
    // `${data}`'s own walk names the dir as another uid's: it is the owner's, and was walked here.
    let own = format!("{app}/{d}: uid ");
    out.skipped.retain(|x| !x.starts_with(&own));
    out.entries += r.entries;
    out.skipped.extend(r.skipped);
}

fn move_data(
    cfg: &Config,
    app: &str,
    (from, to): (u32, u32),
    mode: u32,
    undo: bool,
) -> Result<Reowned, String> {
    let d = open_data(cfg, app).map_err(|e| at(app, "open (a link is refused)", &e))?;
    let m = d.metadata().map_err(|e| at(app, "stat", &e))?;
    // The top dir: only from the old owner or already the new one (a run again). Any other owner is not this app's
    // data as BoldOS made it, and nothing is changed.
    if m.uid() != from && m.uid() != to {
        return Err(at(
            app,
            "the data dir",
            &format!(
                "its uid is {}, neither {from} nor {to}: left as it is",
                m.uid()
            ),
        ));
    }
    nix::unistd::fchown(&d, Some(nix::unistd::Uid::from_raw(to)), None)
        .map_err(|e| at(app, "chown", &e))?;
    nix::sys::stat::fchmod(&d, Mode::from_bits_truncate(mode as _))
        .map_err(|e| at(app, "chmod", &e))?;
    let mut out = Reowned::default();
    let path = appdirs::data_dir(cfg, app);
    let walk = Walk {
        from,
        to,
        keep: None,
        acl: Acl::Leave,
        undo,
    };
    reown(cfg, (&d, &path), app, walk, 0, &mut out).map_err(|e| at(app, "re-own", &e))?;
    out.done().map_err(|e| at(app, "re-own", &e))
}

/// `boldos verify`: `<app>.isolation`, for an app whose rows run as its pool user (`runs_as_pool`): red unless
/// `${data}` is that user's with `pool_mode`.
pub fn line(cfg: &Config, app: &str, receipt: &Value) -> VerifyLine {
    let mut l = VerifyLine {
        module: "apps".into(),
        check: format!("{app}.isolation"),
        ..Default::default()
    };
    let Some(user) = crate::pool::of_app(receipt) else {
        l.want = "pool".into();
        l.got = "no_user".into();
        l.detail = "the receipt says the rows run as the app's pool user, but names none".into();
        return l;
    };
    let mode = pool_mode(!crate::pkgsession::dirs_of(receipt).is_empty());
    let uid = crate::pool::run_uid(cfg, &user);
    l.want = format!("{uid}:{mode:o}");
    match open_data(cfg, app).and_then(|d| d.metadata()) {
        Err(e) => {
            l.got = "unreadable".into();
            l.detail = format!("the data dir: {e}");
        }
        Ok(m) => {
            l.got = format!("{}:{:o}", m.uid(), m.mode() & 0o7777);
            l.ok = m.uid() == uid && m.mode() & 0o7777 == mode;
            l.detail = format!("the data dir belongs to {} ({uid})", user.name);
        }
    }
    l
}

/// `boldos verify`: `user.<row>` for each row of an app whose rows run as its pool user (`runs_as_pool`): the running
/// pid's uid (`bold_sys::identity`, bound to its start time) is the receipt's pool uid. Red when it runs as anyone
/// else, info when it is not running.
pub fn user_lines(
    cfg: &Config,
    receipt: &Value,
    rows: &[String],
    children: Option<&[Value]>,
) -> Vec<VerifyLine> {
    let want = crate::pool::of_app(receipt).map(|u| crate::pool::run_uid(cfg, &u));
    rows.iter()
        .map(|row| {
            let pid = children
                .unwrap_or_default()
                .iter()
                .find(|c| c.str_of("id").as_deref() == Some(row))
                .and_then(|c| c.num_of("pid"))
                .filter(|p| *p > 1.0)
                .map(|p| p as i32);
            user_line(
                row,
                want,
                pid.map(|p| bold_sys::identity(p).map(|(_, uid)| uid)),
            )
        })
        .collect()
}

/// `user.<row>` from the receipt's pool uid (`want`) and the running pid's uid (`got`: None, not running; Some(None),
/// the pid went before it was read).
pub fn user_line(row: &str, want: Option<u32>, got: Option<Option<u32>>) -> VerifyLine {
    let mut l = VerifyLine {
        module: "apps".into(),
        check: format!("user.{row}"),
        ..Default::default()
    };
    let Some(want) = want else {
        l.want = "pool".into();
        l.got = "no_user".into();
        l.detail = "the receipt says the rows run as the app's pool user, but names none".into();
        return l;
    };
    l.want = want.to_string();
    match got {
        None | Some(None) => {
            l.want = "info".into();
            l.got = "not_running".into();
            l.ok = true;
            l.detail =
                format!("{row} has no running process to check (it should run as uid {want})");
        }
        Some(Some(uid)) => {
            l.got = uid.to_string();
            l.ok = uid == want;
            l.detail = if l.ok {
                format!("{row} runs as its app's own user (uid {uid})")
            } else {
                format!("{row} runs as uid {uid}, not its app's own user (uid {want})")
            };
        }
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn pool(uid: u32) -> User {
        User {
            name: "_boldapp1".into(),
            uid,
        }
    }

    fn rig(tag: &str) -> (Config, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("bh-appdata-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        let data = appdirs::data_dir(&cfg, "demo");
        std::fs::create_dir_all(data.join("state/deep")).unwrap();
        (cfg, root)
    }

    /// The test runs as one uid, so it stands in for both `_boldsvc` and the pool user (as `test-sweep-uid` does for
    /// the pool's sweep): the chown is to the same uid, and the test checks the walk's rules, the mode and the undo.
    #[test]
    fn the_data_moves_to_the_pool_user_and_back_without_following_a_link() {
        let (cfg, root) = rig("move");
        let me = nix::unistd::geteuid().as_raw();
        let data = appdirs::data_dir(&cfg, "demo");
        std::fs::write(data.join("state/a"), "x").unwrap();
        std::fs::write(data.join("state/deep/b"), "y").unwrap();
        std::fs::set_permissions(
            data.join("state/a"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        // A link out of the data, and a second name of a file: both left as they are.
        let outside = root.join("outside");
        std::fs::write(&outside, "owner's").unwrap();
        std::os::unix::fs::symlink(&outside, data.join("state/out")).unwrap();
        std::fs::hard_link(&outside, data.join("state/twice")).unwrap();
        let out = to_pool(&cfg, "demo", &pool(me), &[]).unwrap();
        // state, state/a, state/deep, state/deep/b.
        assert_eq!(out.entries, 4, "{:?}", out.skipped);
        assert!(
            out.skipped.iter().any(|s| s.contains("state/out: a link")),
            "{:?}",
            out.skipped
        );
        assert!(
            out.skipped
                .iter()
                .any(|s| s.contains("state/twice: 2 links")),
            "{:?}",
            out.skipped
        );
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().mode() & 0o7777;
        assert_eq!(mode(&data), 0o700);
        assert_eq!(
            mode(&data.join("state/a")),
            0o755,
            "the setuid bit is cleared"
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "owner's");
        // With session data the owner passes through: 0710.
        assert_eq!(pool_mode(true), 0o710);
        // The undo.
        back_to_svc(&cfg, "demo", &pool(me), &[]).unwrap();
        assert_eq!(mode(&data), 0o750);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_data_dir_that_is_a_link_or_of_another_uid_is_left_as_it_is() {
        let (cfg, root) = rig("link");
        let me = nix::unistd::geteuid().as_raw();
        let data = appdirs::data_dir(&cfg, "demo");
        let elsewhere = root.join("elsewhere");
        std::fs::rename(&data, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &data).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(to_pool(&cfg, "demo", &pool(me), &[])
            .unwrap_err()
            .contains("a link is refused"));
        assert_eq!(
            std::fs::metadata(&elsewhere).unwrap().mode() & 0o7777,
            0o755,
            "the link's target is not changed"
        );
        std::fs::remove_file(&data).unwrap();
        std::fs::rename(&elsewhere, &data).unwrap();
        // Neither the old owner nor the new one: nothing changes.
        let e = move_data(&cfg, "demo", (me + 1, me + 2), 0o700, false).unwrap_err();
        assert!(e.contains("neither"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The look before a move: what the re-own would leave out blocks it, and a link or a socket does not.
    #[test]
    fn the_preflight_names_what_a_re_own_could_not_finish() {
        let (cfg, root) = rig("pre");
        let data = appdirs::data_dir(&cfg, "demo");
        std::fs::write(data.join("state/a"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", data.join("state/out")).unwrap();
        let _sock = std::os::unix::net::UnixListener::bind(data.join("s"));
        assert_eq!(preflight(&cfg, "demo", &[]), Ok(Vec::new()));
        std::fs::hard_link(data.join("state/a"), data.join("state/b")).unwrap();
        let p = preflight(&cfg, "demo", &[]).unwrap();
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p.iter().all(|x| x.contains("it has 2 names")), "{p:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The look before a move and the re-own have the same limit, in the data and in a session dir (its own walk).
    #[test]
    fn the_preflight_allows_exactly_the_depth_a_re_own_can_finish() {
        let (cfg, root) = rig("deep");
        let me = nix::unistd::geteuid().as_raw();
        let data = appdirs::data_dir(&cfg, "demo");
        let max = crate::pkgsession::REOWN_DEPTH;
        let nest = |top: &str, n: usize| {
            std::fs::create_dir_all((1..n).fold(data.join(top), |p, _| p.join("d"))).unwrap();
        };
        nest("x", max - 1);
        assert_eq!(preflight(&cfg, "demo", &[]), Ok(Vec::new()));
        to_pool(&cfg, "demo", &pool(me), &[]).unwrap();
        nest("x", max);
        let p = preflight(&cfg, "demo", &[]).unwrap();
        assert!(p.len() == 1 && p[0].contains("too deep"), "{p:?}");
        assert!(to_pool(&cfg, "demo", &pool(me), &[]).is_err());
        std::fs::remove_dir_all(data.join("x")).unwrap();
        // `cell` is level 0 of its own walk.
        let dirs = ["cell".to_string()];
        nest("cell", max);
        assert_eq!(preflight(&cfg, "demo", &dirs), Ok(Vec::new()));
        nest("cell", max + 1);
        let p = preflight(&cfg, "demo", &dirs).unwrap();
        assert!(p.len() == 1 && p[0].contains("too deep"), "{p:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_moved_row_must_run_as_its_apps_own_uid() {
        assert!(user_line("r", Some(902), Some(Some(902))).ok);
        let wrong = user_line("r", Some(902), Some(Some(0)));
        assert!(
            !wrong.ok && wrong.got == "0",
            "root is not the app's user: {wrong:?}"
        );
        let gone = user_line("r", Some(902), None);
        assert!(gone.ok && gone.got == "not_running");
        assert!(
            !user_line("r", None, Some(Some(902))).ok,
            "a receipt with no pool user"
        );
        let (cfg, root) = rig("user");
        // One line per row of a moved app, from the live pid.
        let moved =
            bold_proto::json::parse(r#"{"runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#)
                .unwrap();
        let me = std::process::id();
        let kids = vec![bold_proto::json::parse(&format!(r#"{{"id":"r","pid":{me}}}"#)).unwrap()];
        let l = user_lines(&cfg, &moved, &["r".into()], Some(&kids));
        assert_eq!(l.len(), 1);
        let my_uid = nix::unistd::geteuid().as_raw();
        assert_eq!(l[0].got, my_uid.to_string(), "read from the live pid");
        assert_eq!(l[0].ok, my_uid == 902);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_isolation_line_checks_the_data_dirs_owner_and_mode() {
        let (cfg, root) = rig("verify");
        let me = nix::unistd::geteuid().as_raw();
        // The receipt names a uid of the block; `test-sweep-uid` says which uid stands in for it.
        let rc =
            bold_proto::json::parse(r#"{"runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#)
                .unwrap();
        let stands_in = |uid: u32| {
            std::fs::create_dir_all(&cfg.state).unwrap();
            std::fs::write(cfg.state.join("test-sweep-uid"), uid.to_string()).unwrap();
        };
        stands_in(me);
        let data = appdirs::data_dir(&cfg, "demo");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o750)).unwrap();
        let l = line(&cfg, "demo", &rc);
        assert!(!l.ok, "0750 is not the pool mode: {l:?}");
        to_pool(&cfg, "demo", &pool(me), &[]).unwrap();
        assert!(line(&cfg, "demo", &rc).ok);
        stands_in(me + 1);
        let l = line(&cfg, "demo", &rc);
        assert!(!l.ok, "another uid owns the data: {l:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
