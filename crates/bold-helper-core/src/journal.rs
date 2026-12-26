//! The transaction journal: `journal/<ts>-<txn>.jsonl`, root 0600, synced after every line, so a crash
//! leaves a record of how far a change got (`docs/history/logging-design.md` section 3.3). A journal with no `commit`
//! and no `rolled_back` line is open: helperd rolls it back at start. A change with an armed dead-man
//! (`deadman begin`) stays open after `commit` until `confirm ok` or `rolled_back`.

use bold_proto::json::{self, obj, s, Value};
use bold_proto::time::{fmt_stamp, fmt_ts};
use bold_proto::VerifyLine;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub struct Journal {
    file: File,
    pub path: PathBuf,
    txn: String,
    boot: String,
}

impl Journal {
    pub fn create(dir: &Path, txn: &str, now_ms: i64, boot: &str) -> io::Result<Journal> {
        let path = dir.join(format!("{}-{txn}.jsonl", fmt_stamp(now_ms)));
        let file = crate::room::critical(0, || {
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .append(true)
                .mode(0o600)
                .open(&path)
        })?;
        Ok(Journal {
            file,
            path,
            txn: txn.to_string(),
            boot: boot.to_string(),
        })
    }

    /// Reopen an open journal to finish it.
    pub fn reopen(path: &Path, txn: &str, boot: &str) -> io::Result<Journal> {
        Ok(Journal {
            file: OpenOptions::new().read(true).append(true).open(path)?,
            path: path.to_path_buf(),
            txn: txn.to_string(),
            boot: boot.to_string(),
        })
    }

    pub fn step(
        &mut self,
        (step, state, module): (&str, &str, Option<&str>),
        mono: i64,
        now_ms: i64,
        detail: Value,
        exit: Option<i32>,
    ) -> io::Result<()> {
        let line = obj(vec![
            ("v", json::n(1)),
            ("ts", s(&fmt_ts(now_ms))),
            ("mono", json::n(mono as f64)),
            ("boot", s(&self.boot)),
            ("txn", s(&self.txn)),
            ("step", s(step)),
            ("state", s(state)),
            ("module", module.map_or(Value::Null, s)),
            ("detail", detail),
            ("exit", exit.map_or(Value::Null, json::n)),
        ]);
        crate::room::append_line(&mut self.file, &format!("{}\n", json::to_string(&line)))
    }
}

/// A journal that never reached `commit` or `rolled_back`.
#[derive(Debug, PartialEq)]
pub struct OpenJournal {
    pub txn: String,
    /// True when the change was a `module.repair`: its rollback never calls `remove`.
    pub repair: bool,
    /// The change's preset (`plan`).
    pub preset: Option<String>,
    /// Modules whose `apply` began, in order. Each needs a rollback.
    pub applied: Vec<String>,
    /// The verify lines of the `snapshot` step: the state a rollback must restore.
    pub baseline: Vec<VerifyLine>,
    pub reach: Reach,
}

/// How far an open change got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// No dead-man and no `commit`.
    Running,
    /// A dead-man was armed (`deadman begin`): the change waits for `confirm`.
    Armed,
    /// Armed, and it reached `commit`. Its rollback never calls `remove`.
    AwaitsConfirm,
}

/// Read a journal's text. `None` when it is finished or holds nothing readable.
pub fn parse_open(text: &str) -> Option<OpenJournal> {
    let mut txn = None;
    let mut applied: Vec<String> = Vec::new();
    let mut baseline: Vec<VerifyLine> = Vec::new();
    let (mut repair, mut reach) = (false, Reach::Running);
    let mut preset = None;
    for line in text.lines() {
        let Ok(v) = json::parse(line) else { continue };
        txn = txn.or_else(|| v.str_of("txn"));
        match (v.str_of("step").as_deref(), v.str_of("state").as_deref()) {
            (Some("rolled_back"), _) | (Some("confirm"), Some("ok")) => return None,
            // A commit ends a change with no dead-man.
            (Some("commit"), _) => match reach {
                Reach::Running => return None,
                Reach::Armed | Reach::AwaitsConfirm => reach = Reach::AwaitsConfirm,
            },
            (Some("deadman"), Some("begin")) if reach == Reach::Running => reach = Reach::Armed,
            (Some("plan"), _) => {
                let of = |k: &str| v.get("detail").and_then(|d| d.str_of(k));
                repair = of("action").is_some_and(|a| a == "module.repair");
                preset = of("preset");
            }
            (Some("apply"), Some("begin")) => {
                if let Some(m) = v.str_of("module") {
                    if !applied.contains(&m) {
                        applied.push(m);
                    }
                }
            }
            (Some("snapshot"), Some("ok")) => {
                baseline = v
                    .get("detail")
                    .and_then(|d| d.field("checks"))
                    .and_then(Value::as_arr)
                    .into_iter()
                    .flatten()
                    .filter_map(|c| VerifyLine::from_json(c).ok())
                    .collect();
            }
            _ => {}
        }
    }
    txn.map(|txn| OpenJournal {
        txn,
        repair,
        preset,
        applied,
        baseline,
        reach,
    })
}

/// Every open journal under `dir`, oldest first, with its path.
pub fn open_journals(dir: &Path) -> Vec<(PathBuf, OpenJournal)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|p| {
            let j = parse_open(&std::fs::read_to_string(&p).ok()?)?;
            Some((p, j))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full disk or a crash can leave part of a line. The next step is a line of its own, so the change is closed.
    #[test]
    fn a_step_after_a_part_of_a_line_is_read() {
        let d = std::env::temp_dir().join(format!("bh-journal-torn-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut j = Journal::create(&d, "t-1", 1, "b").unwrap();
        j.step(("plan", "ok", None), 1, 1, Value::Null, None)
            .unwrap();
        let tear = || {
            use std::io::Write;
            let mut f = OpenOptions::new().append(true).open(&j.path).unwrap();
            f.write_all(br#"{"v":1,"step":"sta"#).unwrap();
        };
        tear();
        let mut again = Journal::reopen(&j.path, "t-1", "b").unwrap();
        again
            .step(("staged", "ok", None), 2, 2, Value::Null, None)
            .unwrap();
        tear();
        j.step(("commit", "ok", None), 3, 3, Value::Null, None)
            .unwrap();
        let text = std::fs::read_to_string(&j.path).unwrap();
        assert_eq!(parse_open(&text), None, "{text}");
        // Three whole lines and two torn ones; a line after a whole one gets no blank line before it.
        assert_eq!(text.lines().count(), 5, "{text}");
        assert_eq!(text.lines().filter(|l| json::parse(l).is_ok()).count(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_journal_is_open_until_commit_or_rolled_back() {
        let line = |step: &str, state: &str, m: &str| {
            format!(r#"{{"txn":"t-1","step":"{step}","state":"{state}","module":"{m}"}}"#)
        };
        let open = [
            line("plan", "ok", ""),
            line("apply", "begin", "boot"),
            line("apply", "ok", "boot"),
            line("apply", "begin", "power"),
        ]
        .join("\n");
        assert_eq!(
            parse_open(&open),
            Some(OpenJournal {
                txn: "t-1".into(),
                repair: false,
                preset: None,
                applied: vec!["boot".into(), "power".into()],
                baseline: vec![],
                reach: Reach::Running,
            })
        );
        assert_eq!(
            parse_open(&format!("{open}\n{}", line("commit", "ok", ""))),
            None
        );
        assert_eq!(
            parse_open(&format!("{open}\n{}", line("rolled_back", "fail", ""))),
            None
        );
        assert_eq!(parse_open("not json\n"), None);
        // An armed change stays open across its commit, until confirm or a rollback.
        let armed = [
            line("plan", "ok", ""),
            line("deadman", "begin", ""),
            line("apply", "begin", "access"),
            line("commit", "ok", ""),
        ]
        .join("\n");
        let j = parse_open(&armed).expect("open after commit");
        assert_eq!(j.reach, Reach::AwaitsConfirm);
        assert_eq!(
            parse_open(&format!("{armed}\n{}", line("confirm", "ok", ""))),
            None
        );
        assert_eq!(
            parse_open(&format!("{armed}\n{}", line("rolled_back", "ok", ""))),
            None
        );
    }
}
