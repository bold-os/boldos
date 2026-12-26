//! Prune old releases (`docs/history/architecture-v0.1.md` section 5): keep 3 under `/Library/BoldOS/releases/`, and never
//! remove one that is `current`, `previous`, part of an open switch, or in use. In use means `ps` shows a process
//! whose executable lies in it, or `lsof +D` shows any file open in it (lsof resolves links, so a process started
//! through `current/` is seen in its real release). A tool that cannot answer counts as "in use": prune keeps it.
//!
//! The Installer's receipt for a pruned version (`co.boldos.release.<v>`) stays; uninstall forgets every one.

use crate::component;
use crate::exec;
use crate::feed::Version;
use crate::layout;
use crate::Config;
use crate::Ctx;
use bold_proto::event::Sev;
use bold_proto::json::{arr, obj, s};
use std::path::Path;
use std::time::Duration;

pub const KEEP: usize = 3;

/// The release names to remove: every version-named dir that is neither pinned nor among the newest that fill
/// `KEEP` places. A dir whose name is not a version is never touched.
pub fn choose(present: &[String], pinned: &[String]) -> Vec<String> {
    let mut versions: Vec<(Version, &String)> = present
        .iter()
        .filter_map(|n| Version::parse(n).map(|v| (v, n)))
        .collect();
    versions.sort_by_key(|r| std::cmp::Reverse(r.0));
    let mut keep: Vec<&String> = versions
        .iter()
        .map(|(_, n)| *n)
        .filter(|n| pinned.contains(n))
        .collect();
    for (_, n) in &versions {
        if keep.len() >= KEEP {
            break;
        }
        if !keep.contains(n) {
            keep.push(n);
        }
    }
    versions
        .iter()
        .map(|(_, n)| (*n).clone())
        .filter(|n| !keep.contains(&n))
        .collect()
}

/// Is anything running from, or holding a file open in, `dir`? Err when a tool cannot say.
pub fn in_use(cfg: &Config, dir: &Path) -> Result<bool, String> {
    if component::in_use(cfg, dir)? {
        return Ok(true);
    }
    if cfg.lsof.as_os_str().is_empty() {
        return Err("no lsof is configured".to_string());
    }
    let o = exec::run_command(
        {
            let mut c = std::process::Command::new(&cfg.lsof);
            c.args(["-w", "-Fp", "+D", &dir.to_string_lossy()])
                .env_clear()
                .env("PATH", exec::PATH);
            c
        },
        Duration::from_secs(60),
    );
    // lsof exits 1 when it lists nothing.
    match o.code {
        _ if o.cut() && o.stdout.trim().is_empty() => Err(format!("lsof {}", o.why())),
        Some(0) => Ok(!o.stdout.trim().is_empty()),
        Some(1) if o.stdout.trim().is_empty() && !o.timed_out => Ok(false),
        _ => Err(format!("lsof {}", o.why())),
    }
}

/// Prune now. Returns the names removed. Every decision is an `update.step` event.
pub fn run(ctx: &Ctx) -> Vec<String> {
    let cfg = &ctx.cfg;
    let present: Vec<String> = std::fs::read_dir(layout::releases(cfg))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let mut pinned: Vec<String> = ["current", "previous"]
        .iter()
        .filter_map(|l| layout::target_of(cfg, l))
        .filter_map(|t| t.strip_prefix("releases/").map(String::from))
        .collect();
    if let Some(o) = layout::open_switch(cfg) {
        pinned.push(o.from.clone());
        pinned.push(o.to.clone());
    }
    let (mut removed, mut kept) = (Vec::new(), Vec::new());
    for name in choose(&present, &pinned) {
        let dir = layout::releases(cfg).join(&name);
        match in_use(cfg, &dir) {
            Ok(false) => match std::fs::remove_dir_all(&dir) {
                Ok(()) => removed.push(name),
                Err(e) => kept.push(format!("{name}: {e}")),
            },
            Ok(true) => kept.push(format!("{name}: in use")),
            Err(e) => kept.push(format!("{name}: {e}")),
        }
    }
    if !removed.is_empty() || !kept.is_empty() {
        ctx.event(
            "update.step",
            Sev::Info,
            "update prune",
            None,
            obj(vec![
                ("step", s("prune")),
                ("state", s("ok")),
                ("removed", arr(removed.iter().map(|r| s(r)).collect())),
                ("kept", arr(kept.iter().map(|k| s(k)).collect())),
            ]),
            None,
        );
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// A part of the lists of `ps` and `lsof` does not say that nothing runs from a folder: it is kept.
    #[test]
    fn a_part_of_a_process_list_never_says_not_in_use() {
        let root = std::env::temp_dir().join(format!("bh-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.ps = root.join("ps");
        cfg.lsof = root.join("lsof");
        let tool = |p: &Path, text: &str| {
            std::fs::write(p, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        let dir = root.join("old");
        tool(&cfg.ps, "echo /bin/x");
        tool(&cfg.lsof, "exit 1");
        assert_eq!(in_use(&cfg, &dir), Ok(false));
        tool(&cfg.lsof, "sleep 8 & exit 1");
        assert!(in_use(&cfg, &dir).unwrap_err().contains("a part of"));
        tool(&cfg.lsof, "sleep 8 & echo p12");
        assert_eq!(in_use(&cfg, &dir), Ok(true));
        tool(&cfg.lsof, "exit 1");
        tool(&cfg.ps, "sleep 8 & echo /bin/x");
        assert!(in_use(&cfg, &dir).unwrap_err().contains("a part of"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn keeps_three_with_current_and_previous_whatever_their_age() {
        let present = v(&["0.1.0", "0.1.1", "0.2.0", "0.3.0", "0.4.0", "notes"]);
        // current 0.1.1 (a rollback), previous 0.4.0: the newest other fills the third place
        let mut gone = choose(&present, &v(&["0.1.1", "0.4.0"]));
        gone.sort();
        assert_eq!(gone, v(&["0.1.0", "0.2.0"]));
        assert!(choose(&v(&["0.1.0", "0.2.0"]), &v(&["0.2.0"])).is_empty());
        // pins beyond three are all kept
        assert!(choose(&present, &v(&["0.1.0", "0.1.1", "0.2.0", "0.3.0"])).len() == 1);
    }
}
