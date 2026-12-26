//! `audit.jsonl`: one line per verb call, written and synced before the call is allowed to go on
//! (`docs/history/logging-design.md` section 3.2). Step 2 writes plain lines. The hash chain (`prev`), segment seals and
//! the 2 s deadline come with the audit hardening step; the fields below are the final ones minus those.
//!
//! The file has a cap: over `CAP` it is cut to its newest `KEEP` bytes, at the open and at an append. No program reads
//! it back (a change that was cut off is recovered from `journal/`), so only its age is lost. A cut that fails (a full
//! disk) is tried again `KEEP` bytes later: the record must go on.

use bold_proto::json::{self, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Over this size the audit log is cut (about 100,000 calls).
pub const CAP: u64 = 32 << 20;
/// What a cut keeps.
const KEEP: u64 = CAP / 2;
/// How far back the last whole line is looked for.
const LAST: u64 = 1 << 20;

pub struct Audit {
    path: PathBuf,
    file: File,
    /// The file is cut when it reaches this size.
    cut_at: u64,
    seq: i64,
    boot: String,
    pid: i64,
}

impl Audit {
    pub fn open(path: &Path, boot: &str) -> io::Result<Audit> {
        drop_cut_off_copies(path);
        let mut a = Audit {
            path: path.to_path_buf(),
            file: append_to(path)?,
            cut_at: CAP,
            seq: last_seq(path).unwrap_or(0),
            boot: boot.to_string(),
            pid: i64::from(std::process::id()),
        };
        a.cap();
        Ok(a)
    }

    fn cap(&mut self) {
        let len = self.file.metadata().map_or(0, |m| m.len());
        if len < self.cut_at {
            return;
        }
        match tail(&self.path, KEEP)
            .and_then(|t| bold_proto::fsx::write_atomic(&self.path, &t, 0o640, true))
            .and_then(|()| append_to(&self.path))
        {
            Ok(f) => {
                self.file = f;
                self.cut_at = CAP;
            }
            Err(e) => {
                self.cut_at = len + KEEP;
                bold_proto::logeln!(
                    "bold-helperd: the audit log is over its cap and could not be cut: {e}"
                );
            }
        }
    }

    /// Append one line; with `sync`, sync it and, on ENOSPC, spend the reserve (`room::critical`). An error
    /// with `sync` means the verb must not go on. Without `sync` (a Tier 0 line) a full disk just fails.
    pub fn append(
        &mut self,
        mono: i64,
        msg: &str,
        txn: Option<&str>,
        data: Value,
        sync: bool,
    ) -> io::Result<()> {
        self.cap();
        self.seq += 1;
        let mut o = obj(vec![
            ("v", json::n(1)),
            ("ts", s(&fmt_ts(now_ms()))),
            ("mono", json::n(mono as f64)),
            ("boot", s(&self.boot)),
            ("src", s("helperd")),
            ("seq", json::n(self.seq as f64)),
            ("pid", json::n(self.pid as f64)),
            ("id", s("audit.verb")),
            ("sev", s("info")),
            ("msg", s(&msg.chars().take(256).collect::<String>())),
        ]);
        if let Some(t) = txn {
            o.set("txn", s(t));
        }
        o.set("data", data);
        let line = format!("{}\n", json::to_string(&o));
        let file = &mut self.file;
        if sync {
            crate::room::append_line(file, &line)
        } else {
            crate::room::plain(line.len() as u64, || crate::room::write_line(file, &line))
        }
    }
}

/// A helperd that was killed in a cut left its copy (`audit.tmp-<pid>-<n>`, up to `KEEP` bytes). helperd is alone, so no
/// copy is in use at the open.
fn drop_cut_off_copies(path: &Path) {
    let Some((dir, stem)) = path.parent().zip(path.file_stem()) else {
        return;
    };
    let head = format!("{}.tmp-", stem.to_string_lossy());
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&head) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn append_to(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o640)
        .open(path)
}

/// The newest `n` bytes, from the first whole line in them.
fn tail(path: &Path, n: u64) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let from = f.metadata()?.len().saturating_sub(n);
    f.seek(SeekFrom::Start(from))?;
    let mut t = Vec::new();
    f.take(n).read_to_end(&mut t)?;
    if from > 0 {
        let cut = t
            .iter()
            .position(|b| *b == b'\n')
            .map_or(t.len(), |i| i + 1);
        t.drain(..cut);
    }
    Ok(t)
}

/// The number of the last whole line (a crash can leave half a line after it).
fn last_seq(path: &Path) -> Option<i64> {
    let t = tail(path, LAST).ok()?;
    t.rsplit(|b| *b == b'\n')
        .filter_map(|l| json::parse(std::str::from_utf8(l).ok()?).ok())
        .find_map(|l| l.get("seq")?.as_i64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A log from before the cap (200 MB) opens at once, is under the cap from then on, and the numbers go on.
    #[test]
    fn an_old_log_is_cut_to_its_newest_lines() {
        let dir = std::env::temp_dir().join(format!("bold-audit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audit.jsonl");
        let pad = "x".repeat(980);
        let mut f = io::BufWriter::new(File::create(&path).unwrap());
        for i in 1..=200_000 {
            writeln!(f, r#"{{"seq":{i},"msg":"{pad}"}}"#).unwrap();
        }
        // A crash left half a line.
        f.write_all(br#"{"seq":2000"#).unwrap();
        drop(f);
        // And its copy, from a kill in an earlier cut.
        std::fs::write(dir.join("audit.tmp-1-0"), "x").unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 190 << 20);
        let t0 = std::time::Instant::now();
        let mut a = Audit::open(&path, "b").unwrap();
        assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
        a.append(1, "after", None, json::Value::Null, true).unwrap();
        assert_eq!(last_seq(&path), Some(200_001), "not behind half a line");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!((text.len() as u64) <= KEEP + 1024);
        assert!(text.starts_with(r#"{"seq":"#));
        assert!(text.contains(r#"{"seq":200000,"#), "the newest line stays");
        assert_eq!(a.seq, 200_001);
        // An append at the cap cuts too.
        a.cut_at = 1;
        a.append(2, "again", None, json::Value::Null, true).unwrap();
        assert_eq!(last_seq(&path), Some(200_002));
        let left = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(left, 1, "only the log is left");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
