//! `bold-lifeboat` (docs/history/lifeboat-design-and-experiments.md, section 10):
//!
//!   bold-lifeboat daemon [--rules F] [--state D] [--polls N]
//!   bold-lifeboat plan [--rules F] --json
//!   bold-lifeboat check-rules F
//!   bold-lifeboat check-hints F
//!
//! `daemon` runs the loop (what launchd starts); `--polls N` stops after N polls (tests). `plan --json` prints one
//! evaluation and never signals. `check-rules F` parses F and checks it as the daemon would (owner: the effective
//! uid, so root for a root caller); exit 0 when the daemon would use it, 1 when it would refuse it. `check-hints F` does
//! the same for a policy file (owner: the effective uid; the daemon checks it against `hints.uid` in its rules).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use bold_lifeboat::{daemon, hints, rules};
use bold_proto::{logeln, outln};
use std::path::PathBuf;

const STATE: &str = bold_proto::paths::LIFEBOAT_DIR;
const USAGE: &str = "usage: bold-lifeboat daemon [--rules F] [--state D] [--polls N] | plan [--rules F] --json | check-rules F | check-hints F";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut rules_path = PathBuf::from(rules::RULES_PATH);
    let mut state = PathBuf::from(STATE);
    let mut polls = None;
    let mut json = false;
    let mut rest = Vec::new();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--rules" => rules_path = it.next().map(PathBuf::from).unwrap_or_default(),
            "--state" => state = it.next().map(PathBuf::from).unwrap_or_default(),
            "--polls" => polls = it.next().and_then(|v| v.parse().ok()),
            "--json" => json = true,
            other => rest.push(other.to_string()),
        }
    }
    let code = match args.first().map(String::as_str) {
        Some("daemon") if rest.is_empty() => daemon::daemon(&daemon::Opts {
            rules: rules_path,
            state,
            polls,
        }),
        Some("plan") if json && rest.is_empty() => {
            outln!(
                "{}",
                bold_proto::json::to_string(&daemon::plan(&rules_path))
            );
            0
        }
        Some("check-rules") if rest.len() == 1 => {
            let p = rest.first().map(PathBuf::from).unwrap_or_default();
            match rules::load(&p, bold_sys::euid()) {
                Ok((r, _)) => {
                    outln!(
                        "ok: mode {}, last resort {}, uids {:?}, {} protect, {} disposable, cpu rule {}, cpu ladder {}, io-hog {}, cpu-swarm {}, disk-fill {}, maintenance: {}",
                        r.mode.name(),
                        r.last_resort.name(),
                        r.uids,
                        r.protect.len(),
                        r.disposable.len(),
                        if r.cpu_runaway.enabled { "on" } else { "off" },
                        r.cpu_spin.mode.name(),
                        if r.io_hog.on { "on" } else { "off" },
                        if r.cpu_swarm.on { "on" } else { "off" },
                        if r.disk_fill.on { "on" } else { "off" },
                        maint_summary(&r)
                    );
                    0
                }
                Err(e) => {
                    outln!("refused: {}", e.text_as("rules file"));
                    1
                }
            }
        }
        Some("check-hints") if rest.len() == 1 => {
            let p = rest.first().map(PathBuf::from).unwrap_or_default();
            match hints::load(&p, bold_sys::euid()) {
                Ok(pol) => {
                    outln!("ok: {}", pol.summary());
                    0
                }
                Err(e) => {
                    outln!("refused: {}", e.text_as("policy file"));
                    1
                }
            }
        }
        _ => {
            logeln!("{USAGE}");
            64
        }
    };
    std::process::exit(code);
}

/// `fseventsd dry-run (4096 MB)`, one item per maintenance target, the mode being the effective one; `none`.
fn maint_summary(r: &rules::Rules) -> String {
    let items: Vec<String> = r
        .maintenance
        .targets
        .iter()
        .map(|t| {
            format!(
                "{} {} ({} MB)",
                t.id,
                t.mode.capped(r.mode, r.last_resort).name(),
                t.footprint_mb
            )
        })
        .collect();
    if items.is_empty() {
        "none".into()
    } else {
        items.join(", ")
    }
}
