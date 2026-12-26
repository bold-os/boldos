//! The stable launchers (`docs/history/architecture-v0.1.md` section 5): `<boldos_root>/bin/{bold-sup,bold-helperd,bold-web,
//! boldos,bold-canary,bold-lifeboat,bold-mdexclude,bold-power,bold-cpu}`, the paths the launchd plists, `/usr/local/bin` and helperd name.
//! Since b4b545a each one is a copy of the signed `bold-launch` binary (macOS Background Task Management attributes a
//! daemon to the program its plist names, and an unsigned `#!/bin/sh` script showed as "Unknown Developer"). The pkg
//! writes them, but a box installed from an older pkg keeps the scripts through every update, so the switch
//! refreshes them from the new release.
//!
//! Since 2026-12-17 a release carries one copy per name, `libexec/launch/<name>`, signed with the identifier
//! `<name>`. Before, one `libexec/bold-launch` went to every name, so every launcher carried the identifier
//! `bold-launch`. A release that has only `libexec/bold-launch` still works: every name gets that copy.
//!
//! The launcher is version independent: it execs `current/bin/<its name>`. So a rollback does NOT restore the old
//! launcher, and a new launcher keeps working when its release is rolled back. A failure here never fails or
//! rolls back an update.

use crate::Config;
use bold_proto::VerifyLine;
use std::path::{Path, PathBuf};

/// The nine names, the same list `bold-launch` accepts and `build-pkg` writes.
pub const NAMES: [&str; 9] = [
    "bold-sup",
    "bold-helperd",
    "bold-web",
    "boldos",
    "bold-canary",
    "bold-lifeboat",
    "bold-mdexclude",
    "bold-power",
    "bold-cpu",
];

/// Where a release keeps the copy for `name`: `libexec/launch/<name>`, or the one shared `libexec/bold-launch` of a
/// release from before 2026-12-17.
pub fn source(cfg: &Config, target: &str, name: &str) -> PathBuf {
    let rel = cfg.boldos_root.join(target);
    let own = rel.join("libexec/launch").join(name);
    if own.is_file() {
        own
    } else {
        rel.join("libexec/bold-launch")
    }
}

pub fn bin_dir(cfg: &Config) -> PathBuf {
    cfg.boldos_root.join("bin")
}

/// What `refresh` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The release carries no launcher (an older release): `bin/` was left alone.
    pub no_source: bool,
    pub replaced: Vec<String>,
    /// Names left alone or not replaced, with the reason.
    pub refused: Vec<(String, String)>,
}

impl Outcome {
    pub fn clean(&self) -> bool {
        self.refused.is_empty()
    }
}

/// Install `src` over `dst` atomically (`store::write_owned`): a temp name in the same directory (0755, written,
/// synced), then rename. The mode is set exactly: the launcher must be executable by every uid.
fn install(src: &[u8], dir: &Path, name: &str) -> Result<(), String> {
    crate::store::write_owned(&dir.join(name), src, 0o755, false, false, |_| Ok(()))
}

/// Replace each launcher that differs from the release's copy. Owner and group come from the process (root) and
/// the directory (`wheel`). A symlink at the destination (or as `bin/` itself) is refused, never followed.
pub fn refresh(cfg: &Config, new_target: &str) -> Outcome {
    let mut out = Outcome::default();
    let rel = cfg.boldos_root.join(new_target);
    if !rel.join("libexec/launch").is_dir() && !rel.join("libexec/bold-launch").is_file() {
        out.no_source = true;
        return out;
    }
    let dir = bin_dir(cfg);
    let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if is_link(&dir) {
        out.refused.push(("bin".into(), "bin is a symlink".into()));
        return out;
    }
    if !dir.is_dir() {
        out.refused.push(("bin".into(), "no bin directory".into()));
        return out;
    }
    for n in NAMES {
        let Ok(want) = std::fs::read(source(cfg, new_target, n)) else {
            out.refused
                .push((n.into(), "the release has no launcher for it".into()));
            continue;
        };
        let dst = dir.join(n);
        if is_link(&dst) {
            out.refused.push((n.into(), "a symlink".into()));
            continue;
        }
        if std::fs::read(&dst).is_ok_and(|have| have == want) {
            continue;
        }
        match install(&want, &dir, n) {
            Ok(()) => out.replaced.push(n.into()),
            Err(e) => out.refused.push((n.into(), e.to_string())),
        }
    }
    out
}

/// A file's kind by its first bytes: `binary` (a Mach-O, thin or fat), `script` (`#!`), `missing`, or `other`.
fn kind(p: &Path) -> &'static str {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(p) else {
        return "missing";
    };
    let mut m = [0u8; 4];
    if f.read_exact(&mut m).is_err() {
        return "other";
    }
    match m {
        [0xcf, 0xfa, 0xed, 0xfe] | [0xce, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] => "binary",
        [b'#', b'!', ..] => "script",
        _ => "other",
    }
}

/// One info line per launcher for `verify`: a Mach-O is as intended; a script is the old kind that Background
/// Task Management shows as "Unknown Developer". Never red (`want` is `info`). The line does not check the
/// signature itself: the pkg and the switch install the release's signed copy.
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    NAMES
        .iter()
        .map(|n| {
            let k = kind(&bin_dir(cfg).join(n));
            VerifyLine {
                module: "update".into(),
                check: format!("launcher {n}"),
                want: "info".into(),
                got: k.into(),
                ok: k == "binary",
                detail: match k {
                    "script" => {
                        "an unsigned script: the next update installs the signed launcher".into()
                    }
                    _ => String::new(),
                },
                ..Default::default()
            }
        })
        .collect()
}
