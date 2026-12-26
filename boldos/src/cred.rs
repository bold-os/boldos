//! The drop to a row's `user` and `group` (docs/parts/supervisor.md, "The apps tree"). Safe calls only: nix's
//! `setgid` and `setuid`, `bold_sys::set_groups_only` (a safe wrapper of the one audited `setgroups` site), rustix's
//! getters.
//!
//! std's `CommandExt::uid` is not used: it calls `setgroups(0, NULL)` after `setgid`, and on macOS a group list of
//! length 0 becomes the one group 0, which is also the effective gid (`cr_groups[0]`), so the process would keep gid
//! 0 (wheel) (review of 2026-12-21). The drop is `setgroups` with the row's one group (`bold_sys::set_groups_only`,
//! the one audited call the owner approved on 2026-12-21; nix and rustix have no setgroups on macOS), `setgid`,
//! `setuid`, then a check of the result: every id the row's, no group but the row's, and no way back to uid or gid 0.
//! Any other result refuses the start (exit 78).

use std::os::unix::process::CommandExt;

/// The internal verb a root supervisor runs a row's cmd probe through.
pub const DROP_EXEC: &str = "drop-exec";

/// Become `uid` and `gid` for good, or say why not. Never root or wheel (0) and never -1 (to `setuid` and `setgid` on
/// macOS, "no change"), whoever calls. As root: the group list becomes `[gid]`, then `setgid`, then `setuid` (which on
/// macOS sets the real, effective and saved uid), then `check`, then a `setuid(0)` and a `setgid(0)` that must both
/// fail (no saved uid or gid of 0 is left). Not root: nothing changes, and the ids must already be the row's (`registry::run_as` refused any other).
pub fn become_user(uid: u32, gid: u32) -> Result<(), String> {
    use nix::unistd::{setgid, setuid, Gid, Uid};
    if [uid, gid].iter().any(|x| *x == 0 || *x == u32::MAX) {
        return Err(format!("{uid}:{gid} is not a row user (0 is root and wheel, 4294967295 is no change)"));
    }
    if rustix::process::geteuid().as_raw() != 0 {
        return own(uid, gid);
    }
    bold_sys::set_groups_only(gid).map_err(|e| format!("setgroups [{gid}]: {}", std::io::Error::from_raw_os_error(e)))?;
    setgid(Gid::from_raw(gid)).map_err(|e| format!("setgid {gid}: {e}"))?;
    setuid(Uid::from_raw(uid)).map_err(|e| format!("setuid {uid}: {e}"))?;
    let groups: Vec<u32> = rustix::process::getgroups()
        .map_err(|e| format!("getgroups: {e}"))?
        .into_iter()
        .map(|g| g.as_raw())
        .collect();
    check(uid, gid, ids(), &groups)?;
    if setuid(Uid::from_raw(0)).is_ok() {
        return Err("setuid 0 still works after the drop".into());
    }
    if setgid(Gid::from_raw(0)).is_ok() {
        return Err("setgid 0 still works after the drop".into());
    }
    Ok(())
}

/// (real uid, effective uid, real gid, effective gid) of this process.
fn ids() -> (u32, u32, u32, u32) {
    use rustix::process::{getegid, geteuid, getgid, getuid};
    (getuid().as_raw(), geteuid().as_raw(), getgid().as_raw(), getegid().as_raw())
}

/// Not root: the row's ids must be this process's own (a personal tree, the tests). The groups are left as they are:
/// nothing was switched. Changes nothing, so a supervisor may call it on itself.
pub fn own(uid: u32, gid: u32) -> Result<(), String> {
    let (ru, eu, rg, eg) = ids();
    if (ru, eu) != (uid, uid) || (rg, eg) != (gid, gid) {
        return Err(format!("the row runs as {uid}:{gid}; this supervisor is {eu}:{eg} and not root, so it cannot switch"));
    }
    Ok(())
}

/// The ids after a drop from root: every uid and gid the row's, and no supplementary group but the row's gid. Pure.
pub fn check(uid: u32, gid: u32, (ru, eu, rg, eg): (u32, u32, u32, u32), groups: &[u32]) -> Result<(), String> {
    if (ru, eu) != (uid, uid) {
        return Err(format!("uid is {ru} (effective {eu}), not {uid}"));
    }
    if (rg, eg) != (gid, gid) {
        return Err(format!("gid is {rg} (effective {eg}), not {gid}"));
    }
    let other: Vec<String> = groups.iter().filter(|g| **g != gid).map(u32::to_string).collect();
    if !other.is_empty() {
        return Err(format!("supplementary groups {} remain after setgroups: the start is refused", other.join(",")));
    }
    Ok(())
}

/// `bold-sup drop-exec <uid> <gid> -- <argv...>` (internal): a cmd probe of a row with a user, started by a root
/// supervisor. Drop (`become_user`), then exec the argv in place with the env and cwd this process was given.
/// Exit 78 when the drop is refused, 127 when the exec fails, 64 on a usage error.
pub fn cmd_drop_exec(args: &[String]) -> ! {
    let die = |code: i32, msg: &str| -> ! {
        logeln!("bold-sup drop-exec: {msg}");
        std::process::exit(code)
    };
    let parsed = (|| Some((args.first()?.parse::<u32>().ok()?, args.get(1)?.parse::<u32>().ok()?, (args.get(2)? == "--").then_some(())?, args.get(3)?)))();
    let Some((uid, gid, (), prog)) = parsed else { die(64, "needs <uid> <gid> -- <argv...>") };
    if let Err(e) = become_user(uid, gid) {
        die(78, &e);
    }
    let err = std::process::Command::new(prog).args(&args[4..]).exec();
    die(127, &format!("exec {prog}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_is_good_only_with_every_id_the_rows_and_no_other_group() {
        assert_eq!(check(901, 7, (901, 901, 7, 7), &[7]), Ok(()));
        assert_eq!(check(901, 7, (901, 901, 7, 7), &[]), Ok(()));
        // The macOS case std's drop leaves: the effective gid is 0 (wheel).
        assert!(check(901, 7, (901, 901, 7, 0), &[0]).unwrap_err().contains("gid is 7 (effective 0)"));
        assert!(check(901, 7, (901, 0, 7, 7), &[7]).is_err());
        assert!(check(901, 7, (0, 901, 7, 7), &[7]).is_err());
        let e = check(901, 7, (901, 901, 7, 7), &[7, 0, 80]).unwrap_err();
        assert!(e.contains("supplementary groups 0,80 remain"), "{e}");
    }

    #[test]
    fn not_root_a_row_runs_only_as_this_processs_own_ids() {
        let (_, eu, _, eg) = ids();
        if eu == 0 {
            return;
        }
        assert_eq!(become_user(eu, eg), Ok(()));
        assert!(become_user(eu + 1, eg).is_err());
        assert!(become_user(eu, eg.wrapping_add(1)).is_err());
    }

    #[test]
    fn never_root_wheel_or_no_change_whoever_calls() {
        for (u, g) in [(0, 7), (901, 0), (u32::MAX, 7), (901, u32::MAX)] {
            assert!(become_user(u, g).unwrap_err().contains("not a row user"), "{u}:{g}");
        }
    }
}
