//! Reading the lifeboat's log (`docs/history/lifeboat-design-and-experiments.md`, "Log"): the one parser of its kill lines and the one tail reader.
//! `boldos` (`bold finish`) and `bold-helperd` (`status.lifeboat`) both read the log here, so they agree on what a
//! kill line is and on the rotated file. The lifeboat writes the log (`bold-lifeboat` `log.rs`); nothing here writes.
//!
//! The caller opens each file (helperd through its checked open, which refuses a link or a wrong owner), so this
//! module never decides what may be opened.

use bold_proto::json;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

/// The lifeboat's status, replaced as a whole.
pub const STATUS: &str = "status.json";
/// The record of the last kills.
pub const KILLS: &str = "kills.json";
/// The log the lifeboat appends to.
pub const LOG: &str = "lifeboat.jsonl";
/// The log after one rotation (the lifeboat keeps one old file).
pub const LOG_OLD: &str = "lifeboat.jsonl.1";
/// The overload log, and its rotated file.
pub const OVERLOAD: &str = "overload.jsonl";
pub const OVERLOAD_OLD: &str = "overload.jsonl.1";

/// One armed `kill` or `term` line: the lifeboat signalled this exact process.
#[derive(Clone, Debug, PartialEq)]
pub struct Kill {
    pub pid: i32,
    /// The process's start time in µs since the epoch (0 when the line has none).
    pub start_us: u64,
    /// Wall ms of the line.
    pub ts: f64,
    /// `normal`, `last-resort` or `last-resort-group` (None when the line has none).
    pub tier: Option<String>,
    /// The rule that chose it: the reason's first word (`disposable`, `runaway`, `grower`, ... or the tier name on a
    /// last-resort line).
    pub why: String,
    /// The program's path ("" when the line has none).
    pub path: String,
    /// `kern.memorystatus_vm_pressure_level` at the kill (0 when the line has none).
    pub kernel_level: i32,
}

/// The armed `kill` and `term` lines in `text` (lines of `lifeboat.jsonl`), oldest first. A dry-run line
/// (`would-kill`), a line with no pid above 1 or no time, a cut line and a junk line are skipped. Pure.
pub fn kills(text: &str) -> Vec<Kill> {
    text.lines()
        .filter_map(|l| json::parse(l).ok())
        .filter(|v| {
            matches!(v.str_of("ev").as_deref(), Some("kill" | "term"))
                && v.str_of("mode").as_deref() == Some("armed")
        })
        .filter_map(|v| {
            let reason = v.str_of("reason").unwrap_or_default();
            let why = reason
                .split([':', ';'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            Some(Kill {
                pid: v.num_of("pid").filter(|p| *p > 1.0)? as i32,
                start_us: v
                    .num_of("start")
                    .filter(|s| *s > 0.0)
                    .map_or(0, |s| s as u64),
                ts: v.num_of("ts").filter(|t| *t > 0.0)?,
                tier: v.str_of("tier"),
                why,
                path: v.str_of("path").unwrap_or_default(),
                kernel_level: v.num_of("kernel_level").map_or(0, |k| k as i32),
            })
        })
        .collect()
}

/// The last `max` bytes of an open file, and whether the start was cut (the file is longer than `max`).
pub fn tail(f: &mut File, max: u64) -> io::Result<(Vec<u8>, bool)> {
    let len = f.metadata()?.len();
    let cut = len > max;
    if cut {
        f.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    }
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    Ok((buf, cut))
}

/// The whole lines in the last `max` bytes of an open file, as text. When the file is longer, one more byte is read
/// before the cut, so a cut that falls on a line start keeps that line.
pub fn tail_text(f: &mut File, max: u64) -> io::Result<String> {
    let (buf, cut) = tail(f, max.saturating_add(1))?;
    let t = String::from_utf8_lossy(&buf).into_owned();
    Ok(if cut || buf.len() as u64 > max {
        t.split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.to_string())
    } else {
        t
    })
}

/// The end of a log and of its rotated file: the last `max` bytes of `live`, and when `live` is shorter than `max`
/// (it was just rotated), the end of `old` before it, so the two together are at most `max` bytes. `open` opens a
/// file by name (the caller's check); None: it cannot be opened. None when `live` cannot be opened or read.
pub fn recent_text(
    mut open: impl FnMut(&str) -> Option<File>,
    live: &str,
    old: &str,
    max: u64,
) -> Option<String> {
    let mut f = open(live)?;
    let len = f.metadata().ok()?.len();
    let cur = tail_text(&mut f, max).ok()?;
    let mut text = String::new();
    if len < max {
        if let Some(prev) =
            open(old).and_then(|mut o| tail_text(&mut o, max.saturating_sub(len)).ok())
        {
            text.push_str(&prev);
            if !prev.is_empty() && !prev.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    text.push_str(&cur);
    Some(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bold-lbc-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn kill_lines_parse_armed_kills_only() {
        let text = concat!(
            r#"{"ts":1000,"ev":"kill","mode":"armed","tier":"last-resort","pid":50,"start":7,"path":"/usr/bin/perl","kernel_level":4,"reason":"last-resort: 2 GB"}"#,
            "\n",
            r#"{"ts":2000,"ev":"would-kill","mode":"dry-run","tier":"normal","pid":51,"reason":"cpu-spin"}"#,
            "\n",
            r#"{"ts":2500,"ev":"kill","mode":"armed","tier":"normal","pid":1,"reason":"x"}"#,
            "\nnot json\n",
            r#"{"ts":3000,"ev":"term","mode":"armed","pid":52,"reason":"runaway; grew"}"#,
            "\n",
            r#"{"ts":1,"ev":"kill","#,
        );
        let k = kills(text);
        assert_eq!(k.len(), 2, "{k:?}");
        assert_eq!(
            k[0],
            Kill {
                pid: 50,
                start_us: 7,
                ts: 1000.0,
                tier: Some("last-resort".into()),
                why: "last-resort".into(),
                path: "/usr/bin/perl".into(),
                kernel_level: 4,
            }
        );
        assert_eq!(
            (
                k[1].pid,
                k[1].start_us,
                k[1].tier.as_deref(),
                k[1].why.as_str()
            ),
            (52, 0, None, "runaway")
        );
    }

    #[test]
    fn the_tail_reads_the_end_from_a_whole_line_and_the_rotated_file_when_short() {
        let d = tmp("tail");
        let open = |n: &str| File::open(d.join(n)).ok();
        assert!(
            recent_text(open, LOG, LOG_OLD, 64).is_none(),
            "no live log: None"
        );
        std::fs::write(d.join(LOG_OLD), "old1\nold2\n").unwrap();
        std::fs::write(d.join(LOG), "new1\n").unwrap();
        assert_eq!(
            recent_text(open, LOG, LOG_OLD, 64).unwrap(),
            "old1\nold2\nnew1\n"
        );
        // The rotated file is read only for the bytes the live one leaves: its cut first line is dropped.
        assert_eq!(recent_text(open, LOG, LOG_OLD, 10).unwrap(), "old2\nnew1\n");
        // A long live file: only its end, from a whole line; the rotated file is not read.
        std::fs::write(d.join(LOG), format!("first\n{}\nlast\n", "x".repeat(40))).unwrap();
        assert_eq!(recent_text(open, LOG, LOG_OLD, 10).unwrap(), "last\n");
        let mut f = File::open(d.join(LOG)).unwrap();
        let (b, cut) = tail(&mut f, 5).unwrap();
        assert_eq!((b.as_slice(), cut), (&b"last\n"[..], true));
        let _ = std::fs::remove_dir_all(&d);
    }
}
