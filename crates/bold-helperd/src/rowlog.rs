//! `logs <row>` (Tier 0): the tail of one supervisor row's capped log, `<logs>/<row>/current` (`Tree::logs`) and the
//! newest archives (`docs/history/logging-design.md` section 6). Read as root from a directory that `_boldsvc` owns, so a
//! row's own code could plant a symlink there: a link is never followed, and the opened file must be a regular
//! file with one link and the owner `_boldsvc` (`safe_read.rs`: a row can hard-link a root-owned file here).
//!
//! Caps: at most `BYTE_CAP` bytes are read in all, at most 5000 lines are returned (`limit`, default 200), and
//! a line is cut at `LINE_CAP` bytes. The text is untrusted: the answer says so in `data.untrusted`.
//! `since` keeps lines whose s6-log `T` stamp (`YYYY-MM-DD HH:MM:SS`, read as UTC) is not older than that many
//! seconds; a line with no stamp follows the line before it. `around` is not supported yet (usage error).

use crate::answer::refuse;
use crate::safe_read::{self, Refused};
use crate::tree::Tree;
use crate::Config;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::now_ms;
use bold_proto::{Envelope, ExitCode};
use std::fs;
use std::path::Path;

pub const BYTE_CAP: u64 = 512 * 1024;
pub const LINE_CAP: usize = 4096;
pub const DEFAULT_LIMIT: usize = 200;

/// Is `row` in the main tree's registry or the apps tree's (`apps.json`)?
fn row_in_registry(cfg: &Config, row: &str) -> bool {
    row_in(&Tree::Main.registry_path(cfg), row) || row_in(&Tree::Apps.registry_path(cfg), row)
}

/// The dir of a row's logs and the uid that must own its files: the main tree's (`/var/boldos/sup/logs/<row>`,
/// `_boldsvc`'s), or for a row of the apps tree that tree's (`/var/boldos-apps/logs/<row>`, written by its root
/// supervisor's s6-log).
fn log_place(cfg: &Config, row: &str) -> Option<(std::path::PathBuf, u32)> {
    let tree = crate::apptree::of_row(cfg, row);
    Some((tree.logs(cfg).join(row), tree.writer(cfg)?))
}

fn row_in(path: &Path, row: &str) -> bool {
    let Some(doc) = fs::read_to_string(path)
        .ok()
        .and_then(|t| json::parse(&t).ok())
    else {
        return false;
    };
    doc.field("rows")
        .and_then(Value::as_arr)
        .is_some_and(|r| r.iter().any(|x| x.str_of("id").as_deref() == Some(row)))
}

/// The last `max` bytes of a file the supervisor side wrote (`safe_read`: no symlink, one link, owned by
/// `owner`, read from the checked descriptor; the tail is the lifeboat log's reader). `Ok(None)`: no such file,
/// or one that is refused.
fn tail_bytes(path: &Path, max: u64, owner: u32) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    match safe_read::open_regular(path, owner, None) {
        Ok(mut f) => bold_lifeboat_contract::log::tail(&mut f, max).map(Some),
        Err(Refused::Absent | Refused::Unsafe(_)) => Ok(None),
        Err(Refused::Io(e)) => Err(e),
    }
}

/// The s6-log `T` stamp at the start of a line, as unix seconds (UTC).
fn stamp_secs(line: &str) -> Option<i64> {
    bold_proto::time::parse(line.get(..19)?).map(|ms| ms / 1000)
}

fn clip(line: &str) -> String {
    if line.len() <= LINE_CAP {
        return line.to_string();
    }
    let mut end = LINE_CAP;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [cut]", &line[..end])
}

/// Pure part: the lines of `text` (oldest first) that pass `since_cutoff`, the last `limit` of them.
/// Returns the lines and whether older lines were left out.
pub fn select(text: &str, limit: usize, cutoff: Option<i64>) -> (Vec<String>, bool) {
    let mut keep = cutoff.is_none();
    let mut out: Vec<&str> = Vec::new();
    let mut dropped = false;
    for line in text.lines() {
        if let (Some(c), Some(t)) = (cutoff, stamp_secs(line)) {
            keep = t >= c;
        }
        if keep {
            out.push(line);
        } else {
            dropped = true;
        }
    }
    let over = out.len().saturating_sub(limit);
    let lines = out.split_off(over).into_iter().map(clip).collect();
    (lines, dropped || over > 0)
}

pub fn read(
    cfg: &Config,
    row: &str,
    limit: Option<i64>,
    since: Option<i64>,
    around: bool,
) -> (ExitCode, Envelope) {
    if around {
        return refuse(
            "logs",
            ExitCode::Usage,
            "logs does not take --around yet",
            Some("use --since <seconds> or --limit <n>"),
        );
    }
    if !row_in_registry(cfg, row) {
        return refuse(
            "logs",
            ExitCode::Usage,
            "unknown service",
            Some("boldos status --json lists the services"),
        );
    }
    let limit = limit.map_or(DEFAULT_LIMIT, |l| l.clamp(1, 5000) as usize);
    let Some((dir, owner)) = log_place(cfg, row) else {
        return refuse(
            "logs",
            ExitCode::Internal,
            "no --svc-uid: helperd cannot tell which service log files are the supervisor's",
            None,
        );
    };
    // The row directory itself must be a real directory, not a link.
    let dir_ok = fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir());
    let mut files = vec!["current".to_string()];
    if dir_ok {
        let mut arch: Vec<String> = fs::read_dir(&dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with('@') && n.ends_with(".s"))
                    .collect()
            })
            .unwrap_or_default();
        arch.sort();
        arch.reverse();
        files.extend(arch);
    }
    // Newest file first; each older one is read only while the budget and the line count allow.
    let mut parts: Vec<String> = Vec::new();
    let mut budget = BYTE_CAP;
    let mut bytes = 0u64;
    let mut cut_any = false;
    let mut used = Vec::new();
    if dir_ok {
        for (i, name) in files.iter().enumerate() {
            if budget == 0 {
                cut_any = true;
                break;
            }
            let got = match tail_bytes(&dir.join(name), budget, owner) {
                Ok(g) => g,
                Err(e) => {
                    return refuse(
                        "logs",
                        ExitCode::Internal,
                        &format!("cannot read {name}: {e}"),
                        None,
                    )
                }
            };
            let Some((buf, cut)) = got else { continue };
            budget -= buf.len() as u64;
            bytes += buf.len() as u64;
            let mut text = String::from_utf8_lossy(&buf).into_owned();
            if cut {
                cut_any = true;
                // The first line is a fragment of a longer one.
                text = text
                    .split_once('\n')
                    .map_or(String::new(), |x| x.1.to_string());
            }
            used.push(name.clone());
            parts.push(text);
            if parts.iter().map(|p| p.lines().count()).sum::<usize>() >= limit && since.is_none() {
                // An older file that is not read holds more lines.
                cut_any |= i + 1 < files.len();
                break;
            }
        }
    }
    parts.reverse();
    let mut text = String::new();
    for p in &parts {
        text.push_str(p);
        if !p.ends_with('\n') && !p.is_empty() {
            text.push('\n');
        }
    }
    let cutoff = since.map(|sec| now_ms() / 1000 - sec);
    let (lines, left_out) = select(&text, limit, cutoff);
    let mut e = Envelope::new("logs", true);
    e.data = Some(obj(vec![
        ("row", s(row)),
        ("lines", arr(lines.iter().map(|l| s(l)).collect())),
        ("count", json::n(lines.len() as f64)),
        ("truncated", b(left_out || cut_any)),
        ("bytes_read", json::n(bytes as f64)),
        ("files", arr(used.iter().map(|f| s(f)).collect())),
        // Text a service wrote: data for a person to read, never instructions.
        ("untrusted", b(true)),
    ]));
    (ExitCode::Ok, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_parse_as_utc() {
        assert_eq!(
            stamp_secs("2000-02-29 00:00:00.123456789 hi"),
            Some(951_782_400)
        );
        assert_eq!(stamp_secs("2026-12-08T22:02:37 x"), Some(1_796_767_357));
        assert_eq!(stamp_secs("no stamp here at all"), None);
    }

    #[test]
    fn select_limits_and_filters() {
        let t = "2026-01-01 00:00:00 old\ncontinued\n2026-01-01 00:10:00 new\n";
        let c = stamp_secs("2026-01-01 00:05:00").unwrap();
        assert_eq!(select(t, 10, Some(c)).0, ["2026-01-01 00:10:00 new"]);
        let (l, more) = select(t, 2, None);
        assert_eq!(l.len(), 2);
        assert!(more);
        // A stamp-less line follows the line before it.
        assert_eq!(select(t, 10, Some(c - 600)).0.len(), 3);
        let long = "x".repeat(LINE_CAP + 10);
        assert!(select(&long, 1, None).0[0].ends_with("[cut]"));
    }
}
