//! helperd's own boot lines (survival scenario 3, `docs/history/survival-scenarios.md`): will this Mac come back by itself
//! after a panic, a reboot or a power loss? Reads, never a change: `fdesetup status` with
//! `fdesetup supportsauthrestart` for `boot/filevault-unlock`, `fdesetup list` (root) for `boot/filevault-owner`, and
//! `pmset -g` for `boot/power-autorestart`.
//!
//! FileVault on is the owner's choice: with no authrestart the line is a fact (ok, severity low), not a failure.
//!
//! They are not the `boot` module's lines (`modules/boot/verify.sh` already emits `boot/filevault`, the state as a
//! fact, and `boot/autorestart`, only on the server profile). These run on every box,
//! from helperd, as children with a hard timeout, and an answer that cannot be read is red ("unknown"), never ok.
//! The parsers are pure and tested on captured text; the tests run neither tool.

use crate::exec;
use crate::Config;
use bold_proto::verify::Severity;
use bold_proto::VerifyLine;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Each tool gets this long (both answer in milliseconds on a healthy Mac).
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(5);

/// What `fdesetup status` says, from its first line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileVault {
    On,
    Off,
    /// Encryption or decryption under way: the volume is encrypted now, so a boot stops at the pre-boot screen.
    Converting,
}

pub fn parse_fdesetup_status(text: &str) -> Option<FileVault> {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first.starts_with("FileVault is On") {
        Some(FileVault::On)
    } else if first.starts_with("FileVault is Off") {
        Some(FileVault::Off)
    } else if first.starts_with("Encryption in progress")
        || first.starts_with("Decryption in progress")
    {
        Some(FileVault::Converting)
    } else {
        None
    }
}

/// `fdesetup supportsauthrestart`: `true` or `false`.
pub fn parse_bool(text: &str) -> Option<bool> {
    match text.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// The `autorestart` value of `pmset -g` (` autorestart          1`); None when the line is not there.
pub fn parse_autorestart(text: &str) -> Option<u32> {
    text.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next() == Some("autorestart"))
            .then(|| f.next()?.parse().ok())
            .flatten()
    })
}

fn line(check: &str, want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine::new("boot", check, want, got, ok, detail).cut(80, 240)
}

const FV_WANT: &str = "whether this Mac comes back by itself: with FileVault on, a panic or power loss stops at the pre-boot screen";

/// `boot/filevault-unlock`, pure. `status`: `fdesetup status` output, or why it did not answer. `authrestart`: the
/// same for `fdesetup supportsauthrestart`. Red: anything unknown. On with no authrestart is a fact (ok, severity
/// low): FileVault on is the owner's choice. Ok with FileVault on and authrestart says only planned reboots come back
/// unattended.
pub fn filevault_line(
    status: Result<&str, String>,
    authrestart: Result<&str, String>,
) -> VerifyLine {
    let l = |got: &str, ok: bool, detail: &str| line("filevault-unlock", FV_WANT, got, ok, detail);
    let fv = match status {
        Err(why) => {
            return l(
                &format!("unknown: {why}"),
                false,
                "fdesetup status did not answer",
            )
        }
        Ok(t) => match parse_fdesetup_status(t) {
            Some(v) => v,
            None => {
                let first = t.lines().next().unwrap_or("").trim();
                return l(
                    &format!("unknown: fdesetup status said {first:?}"),
                    false,
                    "an fdesetup status line helperd does not know",
                );
            }
        },
    };
    let state = match fv {
        FileVault::Off => {
            return l(
                "off",
                true,
                "unattended boot works; the disk is not encrypted at rest",
            )
        }
        FileVault::On => "on",
        FileVault::Converting => "converting (encrypted now)",
    };
    let after = "a panic or power loss stops at the pre-boot screen: unlock at the keyboard, or by SSH (password) \
                 from the same local network; the tailnet starts only after the unlock";
    match authrestart.map(|t| parse_bool(t).ok_or(t.trim().to_string())) {
        Ok(Ok(true)) => l(
            &format!("{state}; authrestart supported (planned reboots only)"),
            true,
            &format!("plan every reboot with fdesetup authrestart; {after}"),
        ),
        Ok(Ok(false)) => VerifyLine {
            severity: Severity::Low,
            ..l(
                &format!("{state}; no authrestart"),
                true,
                &format!("FileVault on is your choice; every reboot waits for an unlock; {after}"),
            )
        },
        Ok(Err(said)) => l(
            &format!("{state}; authrestart unknown: {said:?}"),
            false,
            &format!("fdesetup supportsauthrestart said neither true nor false; {after}"),
        ),
        Err(why) => l(
            &format!("{state}; authrestart unknown: {why}"),
            false,
            &format!("fdesetup supportsauthrestart did not answer; {after}"),
        ),
    }
}

/// The account names in `fdesetup list` (`name,UUID` per line).
pub fn parse_fdesetup_list(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|l| l.trim().split_once(','))
        .map(|(name, _)| name)
        .filter(|n| !n.is_empty())
        .collect()
}

/// `boot/filevault-owner`, pure, an info line: may the owner's account unlock the disk at the pre-boot screen?
/// `list`: `fdesetup list` output (it needs root), or why it did not answer. `owner`: the owner's short name.
pub fn owner_line(list: Result<&str, String>, owner: Option<&str>) -> VerifyLine {
    let l = |got: &str, detail: &str| VerifyLine {
        want: "info".to_string(),
        ..line("filevault-owner", "", got, true, detail)
    };
    match (list, owner) {
        (_, None) => l("unknown", "there is no owner account to look for"),
        (Err(why), _) => l(
            "unknown",
            &format!("fdesetup list did not answer (it needs root): {why}"),
        ),
        (Ok(t), Some(o)) if parse_fdesetup_list(t).contains(&o) => l(
            "yes",
            "the owner's account is in fdesetup list: it can unlock at the pre-boot screen",
        ),
        (Ok(_), Some(_)) => l(
            "no",
            "the owner's account is not in fdesetup list: a pre-boot unlock (keyboard or SSH) needs an account that is",
        ),
    }
}

const AR_WANT: &str =
    "autorestart 1: start again after a power loss (read only; BoldOS never sets pmset)";

/// `boot/power-autorestart`, pure. `pmset`: `pmset -g` output, or why it did not answer. `chassis`:
/// `manifest::host_chassis`. A MacBook has no such setting, so its absence there is a fact, not a failure
/// (a MacBook, 2026-12-21: `verify` could never pass), and so in a virtual Mac (`guest`). On a desktop, or with no settings in the text, it stays red.
pub fn autorestart_line(pmset: Result<&str, String>, chassis: &str, guest: bool) -> VerifyLine {
    let l = |got: &str, ok: bool, detail: &str| line("power-autorestart", AR_WANT, got, ok, detail);
    let settings = pmset
        .as_ref()
        .is_ok_and(|t| t.contains("Currently in use:"));
    match pmset.map(parse_autorestart) {
        Ok(None) if chassis == "laptop" && settings => l(
            "not applicable",
            true,
            "a MacBook has no autorestart setting; its battery carries it through a power cut",
        ),
        Ok(None) if guest && settings => l(
            "not applicable",
            true,
            "a virtual Mac has no autorestart setting; the Mac that runs it decides when it starts",
        ),
        Err(why) => l(&format!("unknown: {why}"), false, "pmset -g did not answer"),
        Ok(Some(0)) => l(
            "autorestart 0",
            false,
            "after a power loss this Mac stays off until someone presses the button; a person sets it (pmset -a autorestart 1)",
        ),
        Ok(Some(v)) => l(&format!("autorestart {v}"), true, "setting only; a real power cut is not tested"),
        Ok(None) => l(
            "not listed by pmset -g",
            false,
            "this Mac's pmset has no autorestart: a power loss does not restart it",
        ),
    }
}

/// Run one read-only tool: Ok(all of its stdout) on exit 0, else why not.
fn read(tool: &Path, args: &[&str]) -> Result<String, String> {
    let mut c = Command::new(tool);
    c.args(args).env_clear().env("PATH", exec::PATH);
    let o = exec::run_command(c, TOOL_TIMEOUT);
    if o.whole() {
        Ok(o.stdout)
    } else {
        let tail = o.stderr_tail();
        Err(if tail.is_empty() {
            o.why()
        } else {
            format!("{}: {tail}", o.why())
        })
    }
}

/// The boot lines from the live box: none for a tool that is not configured (a test rig).
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    let mut v = Vec::new();
    if !cfg.fdesetup.as_os_str().is_empty() {
        let status = read(&cfg.fdesetup, &["status"]);
        // Only FileVault on needs the second question.
        let on = matches!(
            status.as_deref().map(parse_fdesetup_status),
            Ok(Some(FileVault::On | FileVault::Converting))
        );
        let auth = if on {
            read(&cfg.fdesetup, &["supportsauthrestart"])
        } else {
            Err("not asked".to_string())
        };
        v.push(filevault_line(
            status.as_deref().map_err(String::clone),
            auth.as_deref().map_err(String::clone),
        ));
        // Only with FileVault on: may the owner unlock at the pre-boot screen?
        if on {
            let owner = cfg.owner_uid.and_then(|uid| {
                nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
                    .ok()
                    .flatten()
                    .map(|u| u.name)
            });
            let list = read(&cfg.fdesetup, &["list"]);
            v.push(owner_line(
                list.as_deref().map_err(String::clone),
                owner.as_deref(),
            ));
        }
    }
    if !cfg.pmset.as_os_str().is_empty() {
        let p = read(&cfg.pmset, &["-g"]);
        v.push(autorestart_line(
            p.as_deref().map_err(String::clone),
            crate::manifest::host_chassis(),
            bold_sys::sysctl_int("kern.hv_vmm_present").is_some_and(|v| v != 0),
        ));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from macOS (shapes of `fdesetup status` and `pmset -g`; no names from a real box).
    const FV_ON: &str = "FileVault is On.\n";
    const FV_OFF: &str = "FileVault is Off.\n";
    const FV_OFF_DEFERRED: &str =
        "FileVault is Off.\nDeferred enablement appears to be active for user 'admin'.\n";
    const FV_ENCRYPTING: &str = "Encryption in progress: Percent completed = 34.5\n";
    const FV_DECRYPTING: &str = "Decryption in progress: Percent completed = 12.0\n";
    const PMSET: &str = "System-wide power settings:\nCurrently in use:\n standby              0\n Sleep On Power Button 1\n autorestart          1\n hibernatefile        /var/vm/sleepimage\n powernap             1\n sleep                0 (sleep prevented by sharingd, powerd)\n womp                 1\n";

    #[test]
    fn fdesetup_and_pmset_text_parse() {
        assert_eq!(parse_fdesetup_status(FV_ON), Some(FileVault::On));
        assert_eq!(parse_fdesetup_status(FV_OFF), Some(FileVault::Off));
        assert_eq!(parse_fdesetup_status(FV_OFF_DEFERRED), Some(FileVault::Off));
        assert_eq!(
            parse_fdesetup_status(FV_ENCRYPTING),
            Some(FileVault::Converting)
        );
        assert_eq!(
            parse_fdesetup_status(FV_DECRYPTING),
            Some(FileVault::Converting)
        );
        assert_eq!(parse_fdesetup_status(""), None);
        assert_eq!(parse_fdesetup_status("Error: something\n"), None);
        assert_eq!(parse_bool("true\n"), Some(true));
        assert_eq!(parse_bool("false"), Some(false));
        assert_eq!(parse_bool("yes"), None);
        assert_eq!(parse_autorestart(PMSET), Some(1));
        assert_eq!(
            parse_autorestart(&PMSET.replace("autorestart          1", "autorestart          0")),
            Some(0)
        );
        assert_eq!(
            parse_autorestart(&PMSET.replace(" autorestart          1\n", "")),
            None
        );
        // "Sleep On Power Button 1" and other lines do not match.
        assert_eq!(
            parse_autorestart(" Sleep On Power Button 1\n autorestartx 1\n"),
            None
        );
    }

    #[test]
    fn filevault_on_without_an_unattended_unlock_is_red_and_unknown_is_never_ok() {
        let ok = |s: Result<&str, String>, a: Result<&str, String>| filevault_line(s, a).ok;
        assert!(ok(Ok(FV_OFF), Err("not asked".into())));
        assert!(
            ok(Ok(FV_ON), Ok("true\n")),
            "planned reboots come back unattended"
        );
        let on = filevault_line(Ok(FV_ON), Ok("true\n"));
        assert!(
            on.got.contains("planned reboots only") && on.detail.contains("pre-boot"),
            "{on:?}"
        );
        assert!(
            on.want.contains("pre-boot screen"),
            "the want says what a panic does"
        );
        // On with no authrestart is the owner's choice: a low fact, not red. It never says "another device".
        let low = filevault_line(Ok(FV_ON), Ok("false\n"));
        assert!(low.ok && low.got == "on; no authrestart", "{low:?}");
        assert_eq!(low.severity, Severity::Low);
        assert!(
            low.detail.contains("same local network") && !low.detail.contains("another device")
        );
        assert!(ok(Ok(FV_ENCRYPTING), Ok("false")));
        // Red: every unknown.
        assert!(!ok(Ok(FV_ON), Ok("maybe")));
        assert!(!ok(Ok(FV_ON), Err("timed out".into())));
        let unk = filevault_line(Err("timed out".into()), Err("not asked".into()));
        assert!(!unk.ok && unk.got.starts_with("unknown"), "{unk:?}");
        assert!(!ok(Ok("Something new.\n"), Ok("true")));
    }

    #[test]
    fn the_owner_line_says_yes_no_or_unknown_and_is_never_red() {
        let list = "admin,0A1B2C3D-0000-0000-0000-000000000001\nowner,0A1B2C3D-0000-0000-0000-000000000002\n";
        assert_eq!(parse_fdesetup_list(list), ["admin", "owner"]);
        let got = |l: Result<&str, String>, o: Option<&str>| {
            let v = owner_line(l, o);
            assert!(v.ok && v.want == "info", "{v:?}");
            v.got
        };
        assert_eq!(got(Ok(list), Some("owner")), "yes");
        // Negative control: a name that is only a prefix of a listed one is not listed.
        assert_eq!(got(Ok(list), Some("own")), "no");
        assert_eq!(got(Err("exit 1".into()), Some("owner")), "unknown");
        assert_eq!(got(Ok(list), None), "unknown");
    }

    #[test]
    fn autorestart_0_is_red_and_a_missing_or_unread_value_is_not_ok() {
        assert!(autorestart_line(Ok(PMSET), "desktop", false).ok);
        let off = autorestart_line(
            Ok(&PMSET.replace("autorestart          1", "autorestart          0")),
            "laptop",
            false,
        );
        assert!(!off.ok && off.got == "autorestart 0", "{off:?}");
        let none = PMSET.replace(" autorestart          1\n", "");
        let gone = autorestart_line(Ok(&none), "desktop", false);
        assert!(!gone.ok && gone.got.contains("not listed"), "{gone:?}");
        let macbook = autorestart_line(Ok(&none), "laptop", false);
        assert!(macbook.ok && macbook.got == "not applicable", "{macbook:?}");
        // A virtual Mac has no such setting either; with the setting listed, it counts there too.
        let guest = autorestart_line(Ok(&none), "desktop", true);
        assert!(guest.ok && guest.got == "not applicable", "{guest:?}");
        assert!(!autorestart_line(Ok(""), "desktop", true).ok);
        assert!(
            !autorestart_line(
                Ok(&PMSET.replace("autorestart          1", "autorestart          0")),
                "desktop",
                true
            )
            .ok
        );
        // No settings in the answer: unknown is never ok, on a MacBook too.
        assert!(!autorestart_line(Ok(""), "laptop", false).ok);
        let unk = autorestart_line(Err("timed out".into()), "laptop", false);
        assert!(!unk.ok && unk.got.starts_with("unknown"));
        assert!(AR_WANT.contains("never sets"));
    }
}
