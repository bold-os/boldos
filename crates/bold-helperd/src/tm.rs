//! Time Machine and the disk report's places (`docs/parts/disk.md`, "Time Machine"): `disk.tm.exclude` and
//! `disk.tm.include`, and the `backed_up` fact of each place in `disk`.
//!
//! - **The fact.** When Time Machine has a destination (`tmutil destinationinfo` lists a `Name`), the report gives
//!   each listed place `backed_up`: `yes` (`tmutil isexcluded` says `[Included]`) or `no` (`[Excluded]`). The check
//!   runs as the owner and only reads. With no destination, or no `tmutil`, there is no such fact.
//! - **The verbs.** `disk tm exclude` adds a sticky exclusion (`tmutil addexclusion <path>`, an attribute on the folder,
//!   no root needed), as the owner, for one place of a regenerable class. It is asked by default: the owner's
//!   preference `backup.exclude-regenerable` (`ask` or `free`) decides. `disk tm include` (`tmutil removeexclusion`) undoes
//!   only an exclusion that has a BoldOS receipt (`<state>/receipts/tm-<place>.json`), the same way as Spotlight's.
//!   Each verb reads the result back with `isexcluded`. A dry run changes nothing.
//! - A sticky exclusion goes with its folder: when a cleanup or a build deletes the folder, the exclusion is gone too.
//!
//! The vault's best-effort exclusion (`vault.rs`) uses `add_exclusion` here too, as root.

use crate::answer::{done, refuse};
use crate::exclusion::{self, Unmade};
use crate::tmutil::{add_exclusion, excluded, owner, tmutil};
use crate::Ctx;
use bold_proto::json::{b, obj, s};
use bold_proto::{Envelope, ExitCode};
use std::path::Path;

/// The lock both verbs hold.
pub const LOCK: &str = "tm";
/// The owner's preference that decides whether `disk tm exclude` is asked.
pub const PREF: &str = "backup.exclude-regenerable";

/// Is `disk tm exclude` free (the owner's rule), or asked?
pub fn free(state: &Path) -> bool {
    crate::prefs::spec(PREF)
        .is_some_and(|p| crate::prefs::value(&crate::prefs::read(state), &p) == "free")
}

pub fn receipt_path(ctx: &Ctx, place: &str) -> std::path::PathBuf {
    ctx.dir("receipts").join(format!("tm-{place}.json"))
}

/// Nothing is at `path`. A path that cannot be read is not gone.
fn gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// `disk.tm.exclude` (`exclude` true) or `disk.tm.include`, for one place.
pub fn run(
    ctx: &Ctx,
    exclude: bool,
    place: &str,
    dry_run: bool,
    txn: &str,
) -> (ExitCode, Envelope) {
    let act = if exclude {
        "disk.tm.exclude"
    } else {
        "disk.tm.include"
    };
    if ctx.cfg.tmutil.as_os_str().is_empty() {
        return refuse(act, ExitCode::Internal, "no tmutil is configured", None);
    }
    let ids = match owner(ctx) {
        Ok(i) => i,
        Err(e) => return refuse(act, ExitCode::Internal, &e, None),
    };
    let receipt = receipt_path(ctx, place);
    let (path, home) = if exclude {
        let mut w = crate::disk::Work::new(
            crate::disk::Op::Resolve,
            match crate::disk::home(ctx) {
                Ok(h) => h,
                Err(e) => return refuse(act, ExitCode::Internal, &e, None),
            },
        );
        w.place = place.to_string();
        let v = match crate::disk::run_worker(ctx, &w) {
            Ok(v) => v,
            Err(e) => return refuse(act, ExitCode::Usage, &e, Some("boldos disk")),
        };
        let class = v.str_of("class").unwrap_or_default();
        if !crate::disk::class(&class).is_some_and(|c| c.regenerable && !c.report_only) {
            return refuse(
                act,
                ExitCode::RefusedByPolicy,
                &format!("the place is in the class {class}, which is not regenerable: BoldOS excludes only regenerable places"),
                Some("boldos disk"),
            );
        }
        let home = std::fs::canonicalize(&w.home).unwrap_or(w.home);
        (v.str_of("path").unwrap_or_default(), home)
    } else {
        let Some(p) = exclusion::path_of(&receipt) else {
            return refuse(
                act,
                ExitCode::Usage,
                "BoldOS made no Time Machine exclusion for this place (no receipt), so it removes none",
                Some("boldos disk"),
            );
        };
        match crate::disk::home(ctx) {
            Ok(h) => (p, std::fs::canonicalize(&h).unwrap_or(h)),
            Err(e) => return refuse(act, ExitCode::Internal, &e, None),
        }
    };
    if !crate::spotlight::path_ok(Path::new(&path), &home) {
        return refuse(
            act,
            ExitCode::RefusedByPolicy,
            "the place is not inside the owner's home folder",
            None,
        );
    }
    let state_of = || -> Result<Option<bool>, String> {
        Ok(excluded(ctx, &home, std::slice::from_ref(&path))?
            .into_iter()
            .find(|(q, _)| *q == path)
            .map(|(_, ex)| ex))
    };
    let now = match state_of() {
        Ok(Some(x)) => x,
        // The folder is gone, and its exclusion with it: tmutil answers `[UNKNOWN]`.
        Ok(None) if !exclude && gone(Path::new(&path)) => false,
        Ok(None) => {
            return refuse(
                act,
                ExitCode::Internal,
                "tmutil isexcluded did not name the path",
                None,
            )
        }
        Err(e) => return refuse(act, ExitCode::Internal, &e, None),
    };
    let data = |changes: bool, note: &str| {
        obj(vec![
            ("place", s(place)),
            ("path", s(&path)),
            ("dry_run", b(dry_run)),
            ("changes", b(changes)),
            ("receipt", s(&receipt.to_string_lossy())),
            ("note", s(note)),
        ])
    };
    if exclude && now {
        let note = if receipt.is_file() {
            "excluded already, by BoldOS"
        } else {
            "excluded already, not by BoldOS: no receipt, so boldos disk tm include will not remove it"
        };
        return done(act, false, data(false, note));
    }
    if !exclude && !now {
        if dry_run {
            return done(
                act,
                false,
                data(false, "the path is not excluded; would drop the receipt"),
            );
        }
        let _ = std::fs::remove_file(&receipt);
        return done(
            act,
            true,
            data(
                false,
                "the path was not excluded any more; the receipt is dropped",
            ),
        );
    }
    if dry_run {
        let note = if exclude {
            "would exclude the path from Time Machine backups"
        } else {
            "would put the path back in Time Machine backups"
        };
        return done(act, false, data(true, note));
    }
    let change = || -> Result<(), Unmade> {
        let o = if exclude {
            add_exclusion(&ctx.cfg, ids, Path::new(&path))
        } else {
            tmutil(&ctx.cfg, ids, Some(&home), &["removeexclusion", &path])
        };
        let not = |why: String, unread| {
            let failed = (ExitCode::VerifyFailed, why);
            Err(Unmade { failed, unread })
        };
        // The read-back decides, whatever tmutil said: a run that failed or timed out can have made the change.
        let state = state_of();
        if state == Ok(Some(exclude)) {
            return Ok(());
        }
        let unread = !matches!(state, Ok(Some(_)));
        if !o.success() {
            return not(format!("tmutil: {} {}", o.why(), o.stderr_tail()), unread);
        }
        let shows_not = || "tmutil isexcluded does not show the change".to_string();
        not(state.err().unwrap_or_else(shows_not), unread)
    };
    let changed = if exclude {
        exclusion::add(&receipt, "tm", place, &path, txn, change)
    } else {
        change().map_err(|u| u.failed)
    };
    if let Err((code, why)) = changed {
        return refuse(act, code, &why, None);
    }
    if exclude {
        return done(act, true, data(true, "excluded from Time Machine backups"));
    }
    if let Err(e) = std::fs::remove_file(&receipt) {
        return refuse(
            act,
            ExitCode::Internal,
            &format!(
                "the exclusion is gone but the receipt stays: {e}; disk tm include again drops it"
            ),
            None,
        );
    }
    done(act, true, data(true, "back in Time Machine backups"))
}

#[cfg(test)]
mod tests {

    use crate::tmutil::parse_isexcluded;

    #[test]
    fn isexcluded_lines_parse_with_spaces_in_paths() {
        let t =
            "[Excluded]    /Users/o/My Stuff/target\n[Included]    /Users/o/.cache/pip\nnoise\n";
        assert_eq!(
            parse_isexcluded(t),
            vec![
                ("/Users/o/My Stuff/target".to_string(), true),
                ("/Users/o/.cache/pip".to_string(), false)
            ]
        );
    }
}
