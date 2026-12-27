//! `tmutil`: the calls, and the `backed_up` fact of each place in the disk report. The verbs are in `tm.rs`.

use crate::exec;
use crate::{Config, Ctx};
use bold_proto::json::{s, Value};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Paths per `isexcluded` call.
const CHUNK: usize = 100;

/// Run `tmutil` as `ids` (None: as this process), with a clean environment and `HOME` when given.
pub(crate) fn tmutil(
    cfg: &Config,
    ids: Option<(u32, u32)>,
    home: Option<&Path>,
    args: &[&str],
) -> exec::Outcome {
    let mut c = Command::new(&cfg.tmutil);
    c.args(args);
    let env: Vec<(&str, &Path)> = home.map(|h| ("HOME", h)).into_iter().collect();
    exec::run_as(c, ids, env, TIMEOUT)
}

/// The attribute that `tmutil addexclusion` sets, and its value: a binary plist with the string `com.apple.backupd`.
const EXCLUDE_ATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";
const EXCLUDE_VALUE: &str = "62706c69737430305f1011636f6d2e6170706c652e6261636b757064\
    08000000000000010100000000000000010000000000000000000000000000001c";

/// Exclude `path` from Time Machine (sticky), as `ids`. The vault calls it as root; the verbs as the owner.
///
/// `tmutil addexclusion` sets one attribute and then waits up to 11 s for Spotlight, on each call where Spotlight does
/// not index the folder. So BoldOS sets the attribute itself, and `tmutil isexcluded` must show it. When it does not,
/// `tmutil addexclusion` runs as before.
pub fn add_exclusion(cfg: &Config, ids: Option<(u32, u32)>, path: &Path) -> exec::Outcome {
    let mut c = Command::new("/usr/bin/xattr");
    c.args(["-s", "-w", "-x", EXCLUDE_ATTR, EXCLUDE_VALUE])
        .arg(path);
    let set = exec::run_as(c, ids, Vec::<(&str, &str)>::new(), TIMEOUT);
    if set.success() && is_excluded(cfg, ids, path) == Ok(true) {
        return set;
    }
    let p = path.to_string_lossy();
    tmutil(cfg, ids, None, &["addexclusion", &p])
}

/// `tmutil removeexclusion <path>`, as `ids`.
pub fn remove_exclusion(cfg: &Config, ids: Option<(u32, u32)>, path: &Path) -> exec::Outcome {
    let p = path.to_string_lossy();
    tmutil(cfg, ids, None, &["removeexclusion", &p])
}

/// Is `path` excluded (`tmutil isexcluded`), as `ids`? Err when tmutil fails or does not name the path.
pub fn is_excluded(cfg: &Config, ids: Option<(u32, u32)>, path: &Path) -> Result<bool, String> {
    let p = path.to_string_lossy().into_owned();
    let o = tmutil(cfg, ids, None, &["isexcluded", &p]);
    if !o.success() {
        return Err(format!(
            "tmutil isexcluded: {} {}",
            o.why(),
            o.stderr_tail()
        ));
    }
    parse_isexcluded(&o.stdout)
        .into_iter()
        .find(|(q, _)| *q == p)
        .map(|(_, ex)| ex)
        .ok_or_else(|| "tmutil isexcluded did not name the path".to_string())
}

/// Does Time Machine have a destination? Read-only (`tmutil destinationinfo`); false when it cannot tell.
pub fn configured(cfg: &Config) -> bool {
    if cfg.tmutil.as_os_str().is_empty() {
        return false;
    }
    let o = tmutil(cfg, None, None, &["destinationinfo"]);
    o.success() && o.stdout.lines().any(|l| l.trim_start().starts_with("Name"))
}

/// `tmutil isexcluded` output: one `[Included] <path>` or `[Excluded] <path>` per line. (path, excluded).
pub fn parse_isexcluded(text: &str) -> Vec<(String, bool)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (tag, rest) = l.strip_prefix('[')?.split_once(']')?;
            let ex = match tag {
                "Excluded" => true,
                "Included" => false,
                _ => return None,
            };
            Some((rest.trim().to_string(), ex))
        })
        .collect()
}

/// The ids to run as: the owner's, or None in test mode (test mode never switches uid).
pub(crate) fn owner(ctx: &Ctx) -> Result<Option<(u32, u32)>, String> {
    if ctx.cfg.test_mode {
        return Ok(None);
    }
    crate::modrun::owner_ids(&ctx.cfg)
        .map(Some)
        .ok_or_else(|| "there is no owner uid: Time Machine checks run as the owner".to_string())
}

/// Which of `paths` are excluded, as the owner. A path `tmutil` did not answer for is not in the list.
pub(crate) fn excluded(
    ctx: &Ctx,
    home: &Path,
    paths: &[String],
) -> Result<Vec<(String, bool)>, String> {
    let ids = owner(ctx)?;
    let mut out = Vec::new();
    for part in paths.chunks(CHUNK) {
        let mut args = vec!["isexcluded"];
        args.extend(part.iter().map(String::as_str));
        let o = tmutil(&ctx.cfg, ids, Some(home), &args);
        if !o.success() {
            return Err(format!(
                "tmutil isexcluded: {} {}",
                o.why(),
                o.stderr_tail()
            ));
        }
        out.extend(parse_isexcluded(&o.stdout));
    }
    Ok(out)
}

/// The report: give each place `backed_up` (`yes` or `no`) when Time Machine has a destination. Nothing otherwise.
pub fn annotate(ctx: &Ctx, home: &Path, report: &mut Value) {
    if !configured(&ctx.cfg) {
        return;
    }
    let Some(Value::Arr(places)) = report.get("places").cloned() else {
        return;
    };
    let paths: Vec<String> = places.iter().filter_map(|p| p.str_of("path")).collect();
    let list = match excluded(ctx, home, &paths) {
        Ok(l) => l,
        Err(e) => {
            report.set("backed_up_error", s(&e));
            return;
        }
    };
    let places = places
        .into_iter()
        .map(|mut p| {
            let path = p.str_of("path").unwrap_or_default();
            if let Some((_, ex)) = list.iter().find(|(q, _)| *q == path) {
                p.set("backed_up", s(if *ex { "no" } else { "yes" }));
            }
            p
        })
        .collect();
    report.set("places", Value::Arr(places));
}
