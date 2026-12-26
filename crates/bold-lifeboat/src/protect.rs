//! The hard protect list (`docs/history/lifeboat-design-and-experiments.md` section 5). Compiled in; a rules file cannot override it: the rules'
//! own `protect` list only adds to it, and `disposable` never outranks it.

use bold_proto::paths;

/// Executable path prefixes that are never chosen: the OS. `/bin/` holds the shells: a row's run script, a harness and
/// a login shell are `/bin/sh` or `/bin/zsh` (2026-12-12 review: a uid-501 scope made the login shell eligible). The
/// BoldOS control plane is `control_plane` below. Not for a role uid (`is_role`, privilege review P6, 2026-12-14).
pub const PREFIXES: [&[u8]; 6] = [
    b"/System/",
    b"/bin/",
    b"/usr/libexec/",
    b"/usr/sbin/",
    b"/sbin/",
    b"/usr/bin/",
];

/// The BoldOS control plane: every release, its s6 binaries and its launchers live under `/Library/BoldOS/`. Installed
/// components (`/Library/BoldOS/components/<name>/<version>/`, e.g. Ollama) are workloads, not the control plane: a
/// review on 2026-12-12 found the whole prefix protected, so no rule could ever stop `ollama serve`.
pub fn control_plane(path: &[u8]) -> bool {
    path.starts_with(paths::INSTALL_PREFIX.as_bytes())
        && !path.starts_with(paths::COMPONENTS_PREFIX.as_bytes())
}

/// Is `uid` a BoldOS role account that runs workloads (`_boldsvc`)? Exactly `roles.json`'s `role_uids` (`roles`),
/// which the installer writes from the account it made: never a numeric range, because macOS's own service accounts
/// (`_windowserver` 88, `_coreaudiod` 202, `_spotlight`, ...) are under 500 too (2026-12-14: the first P6 fix,
/// 90dbdb5, used 1..499). A role uid runs third-party code (a row's workload), so it gets no exemption from an OS
/// binary's path: it can run `/usr/bin/perl` or `/bin/sh` with its own script (privilege review P6). No role uids
/// known (`roles` empty): every uid keeps the rules it had before.
pub fn is_role(uid: u32, roles: &[u32]) -> bool {
    uid != 0 && roles.contains(&uid)
}

/// A root-owned place whose files a role user cannot write: the sealed system volume (`/System/`, `/bin/`, `/sbin/`,
/// `/usr/` but not `/usr/local/`, which Homebrew owns on Intel). A protected name counts only
/// here (privilege review P6, 2026-12-14: a `_boldsvc` row could run a hog as `/var/boldos/x/sshd` or `s6-foo` and be
/// spared by both tiers).
fn system_place(path: &[u8]) -> bool {
    path.starts_with(b"/System/")
        || path.starts_with(b"/bin/")
        || path.starts_with(b"/sbin/")
        || (path.starts_with(b"/usr/") && !path.starts_with(b"/usr/local/"))
}

/// Why a process is protected, or None. `path` is the executable path (`PROC_PIDPATHINFO`); an empty path (it
/// could not be read) protects: the lifeboat never kills what it cannot name. `roles`: `roles.json`'s `role_uids`.
pub fn hard(pid: i32, uid: u32, self_pid: i32, path: &[u8], roles: &[u32]) -> Option<&'static str> {
    if pid <= 1 {
        return Some("pid 0 or 1");
    }
    if uid == 0 {
        return Some("uid 0");
    }
    if pid == self_pid {
        return Some("the lifeboat itself");
    }
    if path.is_empty() {
        return Some("no executable path");
    }
    if control_plane(path) {
        return Some("a protected path");
    }
    // A role uid gets no exemption from an OS binary's path (P6): only the control plane above.
    if !is_role(uid, roles) && PREFIXES.iter().any(|p| path.starts_with(p)) {
        return Some("a protected path");
    }
    None
}

/// Is the process protected ONLY because it runs from `/bin/` (a shell), by no other hard rule? The one hard rule a
/// policy pid line may pass (`docs/history/lifeboat-design-and-experiments.md`, "The policy file": a session's process group led by a shell).
pub fn shell_only(pid: i32, uid: u32, self_pid: i32, path: &[u8], roles: &[u32]) -> bool {
    path.starts_with(b"/bin/") && hard(pid, uid, self_pid, path, roles) == Some("a protected path")
}

/// Executable basenames the last-resort tier never chooses, in a root-owned system place (`docs/history/lifeboat-design-and-experiments.md`, "The
/// last-resort tier"): the processes the box needs to stay up and reachable. `kernel_task` is pid 0 (no path),
/// listed for a path read that names it anyway.
/// The `_PanicOnCrash` daemons (launchd panics the Mac when one crashes twice in a row; their plists on macOS 27:
/// kernelmanagerd, kernelmanager_helper, logd, usermanagerd, remoted, watchdogd, opendirectoryd) are all here: a
/// SIGKILL is a crash to launchd (2026-12-12 Opus review).
pub const LAST_RESORT_NAMES: [&[u8]; 15] = [
    b"launchd",
    b"kernel_task",
    b"WindowServer",
    b"loginwindow",
    b"watchdogd",
    b"logd",
    b"configd",
    b"securityd",
    b"opendirectoryd",
    b"sshd",
    b"sshd-session",
    b"kernelmanagerd",
    b"kernelmanager_helper",
    b"usermanagerd",
    b"remoted",
];

/// Why the last-resort tier must not choose a process, or None. Unlike `hard`, uid 0 and the OS paths are NOT
/// protected here: the tier exists for root holders, and the m6 holders were `/usr/bin/perl` as root. Protected:
/// pid 0 and 1, the lifeboat itself, an unreadable path, the control plane under `/Library/BoldOS/`, and the names
/// above in a system place only (`system_place`; privilege review P6, 2026-12-14).
pub fn last_resort(pid: i32, self_pid: i32, path: &[u8]) -> Option<&'static str> {
    if pid <= 1 {
        return Some("pid 0 or 1");
    }
    if pid == self_pid {
        return Some("the lifeboat itself");
    }
    if path.is_empty() {
        return Some("no executable path");
    }
    if control_plane(path) {
        return Some("a BoldOS binary");
    }
    if system_place(path) && LAST_RESORT_NAMES.contains(&crate::rules::basename(path)) {
        return Some("a protected name");
    }
    None
}

/// `last_resort`, and then the rules' `protect` list (`rules.json`, root-written; roadmap milestone 2, N4): an owner
/// keeps a terminal multiplexer, or anything else, out of the tier there. It applies to every uid, like the tier. The
/// policy file's `protect` does NOT apply here: the policy is written by one uid, and the tier chooses among every
/// uid, so a policy protect entry would steer a root kill toward other uids' processes, a power the uid does not have
/// (`docs/history/lifeboat-design-and-experiments.md`, "The last-resort tier").
pub fn last_resort_listed(
    pid: i32,
    self_pid: i32,
    path: &[u8],
    protect: &[crate::rules::Matcher],
) -> Option<&'static str> {
    last_resort(pid, self_pid, path).or_else(|| {
        protect
            .iter()
            .any(|m| m.hit(path))
            .then_some("the rules' protect list")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_resort_list_spares_the_box_and_boldos_but_not_root_or_usr_bin() {
        let me = 4242;
        for (pid, path) in [
            (0, &b"kernel_task"[..]),
            (1, b"/sbin/launchd"),
            (me, b"/opt/x"),
            (900, b""),
            (
                900,
                b"/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer",
            ),
            (
                900,
                b"/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow",
            ),
            (900, b"/usr/libexec/watchdogd"),
            (900, b"/usr/libexec/logd"),
            (900, b"/usr/libexec/configd"),
            (900, b"/usr/sbin/securityd"),
            (900, b"/usr/libexec/opendirectoryd"),
            (900, b"/usr/sbin/sshd"),
            (900, b"/usr/libexec/sshd-session"),
            (900, b"/usr/libexec/kernelmanagerd"),
            (900, b"/usr/libexec/kernelmanager_helper"),
            (900, b"/usr/libexec/usermanagerd"),
            (900, b"/usr/libexec/remoted"),
            (900, b"/Library/BoldOS/releases/0.1.21/bin/anything"),
        ] {
            assert!(
                last_resort(pid, me, path).is_some(),
                "{pid} {:?}",
                std::str::from_utf8(path)
            );
        }
        // Negative controls: the m6 holders (/usr/bin/perl, run as root) and other OS paths are eligible here,
        // though `hard` protects them from every uid-scoped rule.
        for path in [
            &b"/usr/bin/perl"[..],
            b"/usr/bin/python3",
            b"/opt/homebrew/bin/ollama",
            b"/Library/BoldOS/components/ollama/0.40.21/ollama",
            // A BoldOS name outside a system place (since 2026-12-14, privilege review P6).
            b"/home/dev/target/release/bold-sup",
        ] {
            assert_eq!(
                last_resort(900, me, path),
                None,
                "{:?}",
                std::str::from_utf8(path)
            );
        }
        assert!(hard(900, 0, me, b"/usr/bin/perl", &[]).is_some());
    }

    /// The supervisor's safety ballast (`bold-safety-ballast safety-ballast <mb>`, a `_boldsvc` process) exists for the kernel's
    /// low-swap action to kill. Neither tier may choose it: a kill of it frees memory the kernel would free anyway
    /// and is no win (`docs/history/resource-guard-full.md`, "The pcontrol ballast"). It is spared by its path.
    #[test]
    fn the_pcontrol_ballast_is_never_chosen() {
        let me = 4242;
        for path in [
            &b"/Library/BoldOS/releases/0.1.23/bin/bold-sup"[..],
            b"/Library/BoldOS/bin/bold-sup",
            b"/Library/BoldOS/releases/0.1.92/bin/bold-safety-ballast",
        ] {
            assert!(hard(900, 501, me, path, &[]).is_some());
            assert!(last_resort(900, me, path).is_some());
        }
        // Negative control: the same uid with a workload's path is eligible in both tiers.
        assert!(hard(900, 501, me, b"/opt/homebrew/bin/ollama", &[]).is_none());
        assert!(last_resort(900, me, b"/opt/homebrew/bin/ollama").is_none());
    }

    #[test]
    fn a_protected_name_counts_only_in_a_root_owned_system_place_and_a_role_uid_has_no_path_exemption(
    ) {
        // Privilege review P6 (a), 2026-12-14: a `_boldsvc` row could run its memory hog as /var/boldos/x/sshd or
        // s6-foo and be spared by both tiers.
        let me = 4242;
        for path in [
            &b"/var/boldos/x/sshd"[..],
            b"/var/boldos/x/s6-foo",
            b"/var/boldos/x/WindowServer",
            b"/usr/local/bin/sshd",
            b"/Users/x/launchd",
        ] {
            let s = std::str::from_utf8(path);
            assert_eq!(hard(900, 501, me, path, &[]), None, "{s:?}");
            assert_eq!(hard(900, 300, me, path, &[300]), None, "{s:?}");
            assert_eq!(last_resort(900, me, path), None, "{s:?}");
        }
        // A role uid (`_boldsvc`, 300, named in `roles.json`) running an OS binary (/usr/bin/perl with its
        // own script) is not exempt from the uid-scoped rules because of the binary's path.
        let roles = [300];
        for path in [&b"/usr/bin/perl"[..], b"/bin/sh", b"/usr/libexec/x"] {
            let s = std::str::from_utf8(path);
            assert_eq!(hard(900, 300, me, path, &roles), None, "{s:?}");
            assert!(!shell_only(900, 300, me, path, &roles), "{s:?}");
        }
        // Negative controls for the numeric 1..499 rule of 90dbdb5: macOS's own service accounts, not in
        // `role_uids`, keep the OS-path exemption (_windowserver 88, _coreaudiod 202), and with no role uids known
        // the role uid 300 keeps it too.
        let ws = b"/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer";
        assert!(hard(900, 88, me, ws, &roles).is_some());
        assert!(hard(900, 202, me, b"/usr/sbin/coreaudiod", &roles).is_some());
        assert!(hard(900, 300, me, b"/usr/bin/perl", &[]).is_some());
        assert!(shell_only(900, 300, me, b"/bin/sh", &[]));
        // The real names in the system places are still spared; the owner's uid keeps the OS paths; the control
        // plane is spared for a role uid too.
        assert!(last_resort(900, me, b"/usr/sbin/sshd").is_some());
        assert!(last_resort(900, me, b"/usr/libexec/sshd-session").is_some());
        assert!(last_resort(900, me, ws).is_some());
        assert!(last_resort(
            900,
            me,
            b"/Library/BoldOS/releases/0.1.17/libexec/s6/bin/s6-supervise"
        )
        .is_some());
        assert!(hard(900, 501, me, b"/usr/bin/perl", &roles).is_some());
        assert!(shell_only(900, 501, me, b"/bin/zsh", &roles));
        assert!(hard(
            900,
            300,
            me,
            b"/Library/BoldOS/releases/0.1.17/bin/bold-sup",
            &roles
        )
        .is_some());
        assert!(hard(900, 0, me, b"/var/boldos/x/y", &[]).is_some());
    }

    #[test]
    fn the_last_resort_tier_honours_the_rules_protect_list() {
        let me = 4242;
        use crate::rules::{MatchKind, Matcher};
        let list = [
            Matcher {
                kind: MatchKind::Name,
                text: "tmux".into(),
            },
            Matcher {
                kind: MatchKind::Prefix,
                text: "/opt/keep/".into(),
            },
        ];
        for path in [&b"/opt/homebrew/bin/tmux"[..], b"/opt/keep/x"] {
            assert_eq!(
                last_resort_listed(900, me, path, &list),
                Some("the rules' protect list")
            );
        }
        // The compiled-in list still answers first; negative controls: an unlisted path, or no list at all.
        assert_eq!(
            last_resort_listed(1, me, b"/opt/keep/x", &list),
            Some("pid 0 or 1")
        );
        assert_eq!(last_resort_listed(900, me, b"/usr/bin/perl", &list), None);
        assert_eq!(
            last_resort_listed(900, me, b"/opt/homebrew/bin/tmux", &[]),
            None
        );
    }

    #[test]
    fn only_a_plain_bin_shell_is_shell_only() {
        let me = 4242;
        assert!(
            shell_only(900, 501, me, b"/bin/zsh", &[])
                && shell_only(900, 501, me, b"/bin/bash", &[])
        );
        // Negative controls: uid 0, pid 1, the lifeboat itself, other OS paths and a shell elsewhere are not.
        assert!(!shell_only(900, 0, me, b"/bin/zsh", &[]));
        assert!(!shell_only(1, 501, me, b"/bin/zsh", &[]));
        assert!(!shell_only(me, 501, me, b"/bin/zsh", &[]));
        assert!(!shell_only(900, 501, me, b"/usr/bin/python3", &[]));
        assert!(!shell_only(900, 501, me, b"/opt/homebrew/bin/bash", &[]));
    }

    #[test]
    fn the_os_the_control_plane_and_pid_1_are_protected() {
        let me = 4242;
        for (pid, uid, path) in [
            (1, 501, &b"/sbin/launchd"[..]),
            (0, 501, b"/x"),
            (900, 0, b"/opt/anything"),
            (me, 501, b"/opt/bold-lifeboat"),
            (900, 501, b""),
            (900, 501, b"/System/Library/CoreServices/x"),
            (900, 501, b"/usr/libexec/sshd-keygen-wrapper"),
            (900, 501, b"/usr/bin/python3"),
            (900, 501, b"/bin/sh"),
            (900, 501, b"/bin/zsh"),
            (900, 501, b"/Library/BoldOS/releases/0.1.17/bin/bold-sup"),
            (
                900,
                501,
                b"/Library/BoldOS/releases/0.1.17/libexec/s6/bin/s6-supervise",
            ),
        ] {
            assert!(
                hard(pid, uid, me, path, &[]).is_some(),
                "{pid} {uid} {:?}",
                std::str::from_utf8(path)
            );
        }
        // Negative controls: an ordinary scoped process is not protected, nor a name that only looks close.
        for path in [
            &b"/opt/homebrew/bin/ollama"[..],
            b"/Library/BoldOS/components/ollama/0.40.21/ollama",
            b"/Users/x/bin/s6x",
            b"/opt/boldish",
            b"/opt/bin/sh",
            // A protected name outside a system place (since 2026-12-14, privilege review P6).
            b"/home/dev/target/release/bold-helperd",
            b"/opt/s6/bin/s6-svscan",
            b"/opt/homebrew/sbin/sshd",
        ] {
            assert_eq!(
                hard(900, 501, me, path, &[]),
                None,
                "{:?}",
                std::str::from_utf8(path)
            );
        }
    }
}
