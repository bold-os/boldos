//! `bold-launch`: the stable launcher at `/Library/BoldOS/bin/<name>` (architecture.md section 5).
//!
//! build-pkg installs one copy of this binary per program name, each signed with that name as its identifier
//! (2026-12-17; before, every copy carried the identifier `bold-launch`). Each copy reads the name it was started
//! under (`argv[0]`'s file name) and execs `/Library/BoldOS/current/bin/<name>` with the same arguments, so launchd
//! plists and `/usr/local/bin/boldos` never change across updates.
//!
//! Why a binary and not `#!/bin/sh exec ...` (the test Mac, macOS 27, 2026-12-11): Background Task Management
//! attributes a LaunchDaemon to the program in its plist. A shell script carries no signature, so every BoldOS
//! daemon showed as "Unknown Developer" and `AssociatedBundleIdentifiers` (BoldOS.app) was ignored. A copy of
//! this binary is signed with the same Developer ID as the app.
//!
//! Only the names in `NAMES` are accepted: the launcher never builds a path from anything but that list.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// The programs a launcher may start, each from `<ROOT>/current/bin/<name>`.
pub const NAMES: [&str; 9] = ["bold-sup", "bold-helperd", "bold-web", "boldos", "bold-canary", "bold-lifeboat", "bold-mdexclude", "bold-power", "bold-cpu"];
const ROOT: &str = "/Library/BoldOS";

/// The target for the name this copy was started under, or `None` for a name not in `NAMES`.
fn target(argv0: &str, root: &str) -> Option<String> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    NAMES.contains(&name).then(|| format!("{root}/current/bin/{name}"))
}

/// One line to stderr; a failed write (full disk, closed pipe) is dropped, never a panic. std only, as this crate is.
fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn main() {
    let mut args = std::env::args_os();
    let argv0 = args.next().and_then(|a| a.into_string().ok()).unwrap_or_default();
    let Some(t) = target(&argv0, ROOT) else {
        say(&format!("bold-launch: unknown program name {argv0:?} (expected one of {NAMES:?})"));
        std::process::exit(64);
    };
    // exec returns only on failure.
    let err = Command::new(&t).arg0(&argv0).args(args).exec();
    say(&format!("bold-launch: cannot run {t}: {err}"));
    std::process::exit(if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_known_name_maps_into_current() {
        assert_eq!(
            target("/Library/BoldOS/bin/bold-helperd", ROOT).as_deref(),
            Some("/Library/BoldOS/current/bin/bold-helperd")
        );
        assert_eq!(target("boldos", ROOT).as_deref(), Some("/Library/BoldOS/current/bin/boldos"));
        for n in NAMES {
            assert!(target(n, ROOT).unwrap().ends_with(&format!("/current/bin/{n}")));
        }
    }

    /// This crate is std only, so its root is a copy: it must be the install directory every other crate imports.
    #[test]
    fn the_root_is_the_install_dir() {
        assert_eq!(ROOT, bold_proto::paths::INSTALL);
    }

    #[test]
    fn an_unknown_or_tricky_name_is_refused() {
        // Negative controls: the launcher's own name, a path trick, an empty name.
        for bad in ["bold-launch", "/x/../bold-sup2", "", "/", "sh", "bold-helperd/..", "..", "bold-web.bak"] {
            assert_eq!(target(bad, ROOT), None, "{bad:?}");
        }
    }
}
