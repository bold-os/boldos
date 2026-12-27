//! R1.4 Spotlight exclusions (`docs/parts/disk.md`): `spotlight.exclude` and `spotlight.include`, as root.
//!
//! An exclusion is one path in Spotlight's exclusion list (System Settings, Spotlight, "Search Privacy"). helperd reads
//! and changes the list only through `bold-mdexclude` (`Config::mdexclude`, built from `vendor/mdexclude`), with a
//! fixed argv, no shell and a timeout. That program calls the private CoreServices functions System Settings uses
//! (`_MDCopyExclusionList`, `_MDSetExclusion`) and reads the list back after each change. The path comes from a place
//! id of the disk report, found again as the owner, or it is a folder that the caller named, checked as the owner
//! (`disk::resolve`). It must be inside the owner's home folder. It is stored in the firmlinked form (`/Users/...`), the
//! form Spotlight stores.
//!
//! Reversible by design: before BoldOS adds a path it writes a receipt, `<state>/receipts/spotlight-<place>.json`
//! (the path, the txn, the time); for a named folder `<place>` is `folder-` and a part of the SHA-256 of its path. `spotlight.include` removes only a path that has a BoldOS receipt, then the
//! receipt. A path that was in the list before BoldOS came gets no receipt, so `include` never removes the owner's
//! own exclusion. A dry run answers with the plan (the path, and whether the list changes) and changes nothing.
//!
//! Measured on the test Mac (macOS 27.2.1, 2026-12-17): the calls work as root with no Full Disk Access and act on the
//! one machine-wide list. A change takes effect in under 5 s (files already there and new ones are hidden), a removal
//! in 5 to 8 s; both survive an `mds` restart, and System Settings shows the same list. `_MDSetExclusion` answered
//! false every time, also on success, so only the read-back counts. Editing `VolumeConfiguration.plist` instead needs
//! Full Disk Access and an `mds` restart, and removals did not hold: rejected (`docs/decisions.md`).
//!
//! Not verified on a real Mac: a macOS without the two functions (`bold-mdexclude` exits 69 and both verbs refuse
//! with `UNSUPPORTED`), and `mds` dropping a request while busy (the program waits up to 3.5 s, then sends once more).

use crate::answer::{done, refuse};
pub use crate::diskbase::firmlink_form;
use crate::exclusion::{self, Failed, Unmade};
use crate::exec;
use crate::Ctx;
use bold_proto::json::{self, b, obj, s, Value};
use bold_proto::{Envelope, ExitCode};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The lock both verbs hold: one edit of the list at a time.
pub const LOCK: &str = "spotlight";
/// One run of `bold-mdexclude`: its read-back waits at most about 7 s, with the list's own retries.
const TIMEOUT: Duration = Duration::from_secs(30);
/// `bold-mdexclude`'s exit when this macOS has no `_MDCopyExclusionList` or `_MDSetExclusion`.
const EXIT_UNSUPPORTED: i32 = 69;
/// `bold-mdexclude`'s exit when no read-back showed the change.
const EXIT_NOT_APPLIED: i32 = 75;
/// The answer when this macOS lacks the calls.
pub const UNSUPPORTED: &str =
    "This macOS does not have the calls System Settings uses for Spotlight's exclusion list, so BoldOS \
cannot change the list here. Nothing changed.";
/// The answer when the program is not installed (or not configured).
pub const NO_TOOL: &str =
    "bold-mdexclude, the program that changes Spotlight's exclusion list, is not installed. Nothing changed.";

pub fn receipt_path(ctx: &Ctx, place: &str) -> PathBuf {
    ctx.dir("receipts").join(format!("spotlight-{place}.json"))
}

/// The receipt with `path` in it, whatever id it was made under: a folder can be named by its place id and by its path. An
/// app's own (`pkgneeds.rs`) belongs to the app.
fn receipt_of(ctx: &Ctx, path: &str) -> Option<PathBuf> {
    let all = std::fs::read_dir(ctx.dir("receipts")).ok()?;
    all.flatten().map(|e| e.path()).find(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        name.starts_with("spotlight-")
            && !name.starts_with("spotlight-app-")
            && name.ends_with(".json")
            && exclusion::path_of(p).as_deref() == Some(path)
    })
}

/// What the caller named: a place id, or a folder (`/…`, `~/…`).
enum Named {
    Place(String),
    /// As Spotlight stores it: absolute, firmlinked, no slash at its end.
    Folder(String),
}

fn named(ctx: &Ctx, arg: &str) -> Result<Named, String> {
    let path = match arg.strip_prefix("~/") {
        Some(rest) => crate::disk::real_home(ctx)?.join(rest.trim_start_matches('/')),
        None if arg.starts_with('/') => PathBuf::from(arg),
        None => return Ok(Named::Place(arg.to_string())),
    };
    // `components` drops a double slash and the one at the end.
    let plain: PathBuf = firmlink_form(&path).components().collect();
    Ok(Named::Folder(plain.to_string_lossy().into_owned()))
}

/// Run `bold-mdexclude` with `args`: its JSON answer, or the exit code and the sentence for the caller.
fn tool(ctx: &Ctx, args: &[&str]) -> Result<Value, Failed> {
    let exe = &ctx.cfg.mdexclude;
    if exe.as_os_str().is_empty() || !exe.is_file() {
        return Err((ExitCode::RefusedByPolicy, NO_TOOL.to_string()));
    }
    let mut cmd = Command::new(exe);
    cmd.args(args).env_clear().env("PATH", exec::PATH);
    let o = exec::run_command(cmd, TIMEOUT);
    let v = json::parse(o.stdout.trim()).ok();
    let said = v
        .as_ref()
        .and_then(|v| v.str_of("message"))
        .unwrap_or_else(|| format!("{} {}", o.why(), o.stderr_tail()));
    if o.timed_out {
        return Err((ExitCode::Internal, format!("bold-mdexclude {}", o.why())));
    }
    match o.code {
        Some(0) => v
            .filter(|v| v.field("ok").and_then(Value::as_bool) == Some(true))
            .ok_or((
                ExitCode::Internal,
                "bold-mdexclude gave no answer".to_string(),
            )),
        Some(EXIT_UNSUPPORTED) => Err((ExitCode::RefusedByPolicy, UNSUPPORTED.to_string())),
        Some(EXIT_NOT_APPLIED) => Err((
            ExitCode::VerifyFailed,
            format!("Spotlight did not take the change: {said}"),
        )),
        _ => Err((ExitCode::Internal, format!("bold-mdexclude: {said}"))),
    }
}

/// The exclusion list, through `bold-mdexclude list`.
pub fn read_list(ctx: &Ctx) -> Result<Vec<String>, Failed> {
    let v = tool(ctx, &["list"])?;
    let list = v.field("paths").and_then(Value::as_arr).ok_or((
        ExitCode::Internal,
        "bold-mdexclude gave no list".to_string(),
    ))?;
    Ok(list
        .iter()
        .filter_map(|x| x.as_str().map(String::from))
        .collect())
}

/// A path that may go in the list: absolute, inside the owner's home folder (not the folder itself), one line.
pub fn path_ok(path: &Path, home: &Path) -> bool {
    path.is_absolute()
        && path.starts_with(home)
        && path != home
        && !path.to_string_lossy().chars().any(char::is_control)
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

/// `spotlight.exclude` (`exclude` true) or `spotlight.include`, for one place or folder.
pub fn run(
    ctx: &Ctx,
    exclude: bool,
    place: &str,
    dry_run: bool,
    txn: &str,
) -> (ExitCode, Envelope) {
    if exclude {
        exclude_place(ctx, place, dry_run, txn)
    } else {
        include_place(ctx, place, dry_run)
    }
}

fn exclude_place(ctx: &Ctx, place: &str, dry_run: bool, txn: &str) -> (ExitCode, Envelope) {
    let act = "spotlight.exclude";
    let (asked, id) = match named(ctx, place) {
        Ok(Named::Place(id)) => (id.clone(), id),
        Ok(Named::Folder(p)) => {
            let sum = bold_proto::sha256::hex(&bold_proto::sha256::sha256(p.as_bytes()));
            (p, format!("folder-{}", &sum[..16]))
        }
        Err(e) => return refuse(act, ExitCode::Internal, &e, None),
    };
    let (path, home) = match crate::disk::resolve(ctx, &asked) {
        Ok((p, h)) => (firmlink_form(&p), firmlink_form(&h)),
        Err(e) => return refuse(act, ExitCode::Usage, &e, Some("boldos disk")),
    };
    if !path_ok(&path, &home) {
        return refuse(
            act,
            ExitCode::RefusedByPolicy,
            "the place is not inside the owner's home folder",
            None,
        );
    }
    let list = match read_list(ctx) {
        Ok(l) => l,
        Err((code, e)) => return refuse(act, code, &e, None),
    };
    let text = path.to_string_lossy().into_owned();
    let made = receipt_of(ctx, &text);
    // One receipt for a path: a second one would outlive the include, and then name an exclusion of the owner's.
    let receipt = made.clone().unwrap_or_else(|| receipt_path(ctx, &id));
    let data = |add: bool, note: &str| {
        obj(vec![
            ("place", s(place)),
            ("path", s(&text)),
            ("dry_run", b(dry_run)),
            ("adds", b(add)),
            ("receipt", s(&receipt.to_string_lossy())),
            ("note", s(note)),
        ])
    };
    if list.contains(&text) {
        let note = if made.is_some() {
            "excluded already, by BoldOS"
        } else {
            "excluded already, not by BoldOS: no receipt, so spotlight include will not remove it"
        };
        return done(act, false, data(false, note));
    }
    if dry_run {
        return done(
            act,
            false,
            data(true, "would add the path to Spotlight's exclusions"),
        );
    }
    let added = exclusion::add(&receipt, "spotlight", &id, &text, txn, || {
        change(ctx, &text, true)
    });
    match added {
        Ok(also) => {
            let note = match also {
                None => "added; Spotlight hides the folder within seconds".to_string(),
                Some(e) => format!("added; bold-mdexclude also said: {e}"),
            };
            done(act, true, data(true, &note))
        }
        Err((code, why)) => refuse(act, code, &why, None),
    }
}

/// Put `path` in the list (`on`) or take it out, and read the list back: it decides, whatever the program said, since
/// a failed check after the change (another program changed the list at the same time) can leave the change made.
/// Ok(Some): done, and the program also reported a failure.
fn change(ctx: &Ctx, path: &str, on: bool) -> Result<Option<String>, Unmade> {
    let sent = tool(ctx, &[if on { "add" } else { "remove" }, path]);
    let not = |failed, unread| Err(Unmade { failed, unread });
    match (read_list(ctx), sent) {
        (Ok(l), sent) if l.iter().any(|p| p == path) == on => Ok(sent.err().map(|(_, e)| e)),
        (l, Err(failed)) => not(failed, l.is_err()),
        (Ok(_), Ok(_)) => {
            let still = if on { "not" } else { "still" };
            let why = format!("the path is {still} in the list after the change");
            not((ExitCode::VerifyFailed, why), false)
        }
        (Err((_, e)), Ok(_)) => {
            let why = format!("the list could not be read back: {e}");
            not((ExitCode::VerifyFailed, why), true)
        }
    }
}

/// Add a path BoldOS chose itself (a package app's data dir, `pkgneeds.rs`), under the receipt id `id`, as
/// `exclude_place`. Ok(true): added, with its receipt. Ok(false):
/// in the list before, so no receipt (a remove leaves it). The uninstall removes it by its receipt like any other.
pub fn exclude_path(ctx: &Ctx, id: &str, path: &Path, txn: &str) -> Result<bool, String> {
    let text = path.to_string_lossy().into_owned();
    if !path.is_absolute() || text.chars().any(char::is_control) {
        return Err(format!("{text} is not a plain absolute path"));
    }
    if read_list(ctx).map_err(|(_, e)| e)?.contains(&text) {
        return Ok(false);
    }
    let receipt = receipt_path(ctx, id);
    exclusion::add(&receipt, "spotlight", id, &text, txn, || {
        change(ctx, &text, true)
    })
    .map(|_| true)
    .map_err(|(_, e)| e)
}

/// Remove the path of receipt `id` (`exclude_path`), then the receipt. No receipt: nothing to do.
pub fn include_path(ctx: &Ctx, id: &str) -> Result<(), String> {
    let receipt = receipt_path(ctx, id);
    let Some(path) = exclusion::path_of(&receipt) else {
        return Ok(());
    };
    if read_list(ctx).map_err(|(_, e)| e)?.contains(&path) {
        change(ctx, &path, false).map_err(|u| u.failed.1)?;
    }
    std::fs::remove_file(&receipt).map_err(|e| format!("the receipt stays: {e}"))
}

fn include_place(ctx: &Ctx, place: &str, dry_run: bool) -> (ExitCode, Envelope) {
    let act = "spotlight.include";
    // The folder may be gone, so nothing looks at it: its receipt is found by the path in it.
    let receipt = match named(ctx, place) {
        // By its place id: it may have been excluded by its path.
        // `app-…` is the name of an app's own receipt (`pkgneeds.rs`), which the app's remove takes back.
        Ok(Named::Place(id)) if id.starts_with("app-") => None,
        Ok(Named::Place(id)) => match Some(receipt_path(ctx, &id)).filter(|p| p.is_file()) {
            Some(r) => Some(r),
            None => match crate::disk::resolve(ctx, &id) {
                Ok((path, _)) => receipt_of(ctx, &firmlink_form(&path).to_string_lossy()),
                // The folder can be gone, or the report could not be made: its exclusion may still be there.
                Err(e) => {
                    let why = format!("{e}. If you excluded it by its folder, name the folder: spotlight include ~/...");
                    return refuse(act, ExitCode::Usage, &why, Some("boldos disk"));
                }
            },
        },
        Ok(Named::Folder(path)) => receipt_of(ctx, &path),
        Err(e) => return refuse(act, ExitCode::Internal, &e, None),
    };
    let found = receipt.and_then(|r| exclusion::path_of(&r).map(|path| (r, path)));
    let Some((receipt, path)) = found else {
        return refuse(
            act,
            ExitCode::Usage,
            "BoldOS made no Spotlight exclusion for this place (no receipt), so it removes none",
            Some("boldos disk"),
        );
    };
    let list = match read_list(ctx) {
        Ok(l) => l,
        Err((code, e)) => return refuse(act, code, &e, None),
    };
    let data = |removes: bool, note: &str| {
        obj(vec![
            ("place", s(place)),
            ("path", s(&path)),
            ("dry_run", b(dry_run)),
            ("removes", b(removes)),
            ("note", s(note)),
        ])
    };
    if !list.contains(&path) {
        if dry_run {
            return done(
                act,
                false,
                data(false, "the path is not in the list; would drop the receipt"),
            );
        }
        let _ = std::fs::remove_file(&receipt);
        return done(
            act,
            true,
            data(
                false,
                "the path was not in the list any more; the receipt is dropped",
            ),
        );
    }
    if dry_run {
        return done(
            act,
            false,
            data(true, "would remove the path from Spotlight's exclusions"),
        );
    }
    if let Err(Unmade {
        failed: (code, e), ..
    }) = change(ctx, &path, false)
    {
        return refuse(act, code, &e, None);
    }
    if let Err(e) = std::fs::remove_file(&receipt) {
        return refuse(
            act,
            ExitCode::Internal,
            &format!("the exclusion is gone but the receipt stays: {e}; include again drops it"),
            None,
        );
    }
    done(
        act,
        true,
        data(
            true,
            "removed; Spotlight indexes the folder again within seconds",
        ),
    )
}
