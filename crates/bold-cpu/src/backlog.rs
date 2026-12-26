//! Rows that could not be written (storms S4 and S6: a full disk, no file descriptors left), and the log lines about it.
//!
//! A row that cannot be written is kept in memory and written at the next row close, oldest first. At most
//! `MAX_BYTES` are held: past that the oldest rows are dropped and counted, so a long failure costs a bounded amount of
//! memory (the row cap of the root tree is 64 MB; this is 1 MiB of it).
//!
//! A failing disk used to make one log line every 30 s for as long as it lasted. Now each kind of write failure (each rows
//! file, the status files, the daily file) is logged once when it starts and once when it ends (`Edges`).

use crate::store::{self, RowFile};
use bold_proto::{logeln, logln};
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::Path;

/// The most row text kept in memory (about 480 rows, about 40 hours).
pub const MAX_BYTES: usize = 1 << 20;

/// Rows waiting to be written, oldest first.
#[derive(Debug, Default)]
pub struct Backlog {
    rows: VecDeque<String>,
    bytes: usize,
    dropped: u64,
}

impl Backlog {
    /// Hold one more row. When the total passes `MAX_BYTES`, the oldest rows are dropped (and counted) until it fits; the
    /// newest row is always kept, even alone over the limit.
    pub fn push(&mut self, row: String) {
        self.bytes = self.bytes.saturating_add(row.len());
        self.rows.push_back(row);
        while self.bytes > MAX_BYTES && self.rows.len() > 1 {
            if let Some(old) = self.rows.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.len());
                self.dropped += 1;
            }
        }
    }

    /// Write the held rows, oldest first, with `write`. A row that was written is gone; the first error stops the
    /// drain, and that row and the ones after it stay.
    pub fn drain(&mut self, mut write: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        while let Some(row) = self.rows.front() {
            write(row)?;
            if let Some(done) = self.rows.pop_front() {
                self.bytes = self.bytes.saturating_sub(done.len());
            }
        }
        Ok(())
    }

    /// Rows held now.
    pub fn unwritten(&self) -> usize {
        self.rows.len()
    }

    /// Rows dropped since the daemon started, because the backlog was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// The rows of one rows file that are not on disk yet, and whether that file is failing now.
#[derive(Debug)]
pub struct Held {
    file: RowFile,
    backlog: Backlog,
    edges: Edges,
}

impl Held {
    pub fn new(file: RowFile) -> Held {
        Held {
            file,
            backlog: Backlog::default(),
            edges: Edges::default(),
        }
    }

    pub fn file(&self) -> RowFile {
        self.file
    }

    pub fn push(&mut self, row: String) {
        self.backlog.push(row);
    }

    /// Write the held rows, oldest first, with the rotation of `store::append_row`. A row that cannot be written stays held
    /// until the next flush. The start and the end of a failure are logged once each.
    pub fn flush(&mut self, dir: &Path, max_bytes: u64) {
        let (file, before) = (self.file, self.backlog.unwritten());
        let r = self
            .backlog
            .drain(|line| store::append_row(dir, file, line, max_bytes));
        let (held, dropped) = (self.backlog.unwritten(), self.backlog.dropped());
        let began = format!(
            "{held} row(s) held, {dropped} dropped so far (the most kept is {} KiB)",
            MAX_BYTES >> 10
        );
        let ended = format!(
            "{} row(s) written now; {dropped} dropped since the daemon started",
            before.saturating_sub(held)
        );
        self.edges.log(file.name, &r, &began, &ended);
    }

    pub fn unwritten(&self) -> usize {
        self.backlog.unwritten()
    }

    pub fn dropped(&self) -> u64 {
        self.backlog.dropped()
    }
}

/// What a write did to the failure state of its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edge {
    /// It failed and the last one did not: log once.
    Began(String),
    /// It worked and the last one failed: log once.
    Ended,
}

/// The kinds of write that are failing now. A kind is logged when it starts failing and when it works again, never in
/// between.
#[derive(Debug, Default)]
pub struct Edges {
    failing: BTreeSet<&'static str>,
}

impl Edges {
    /// Record the result of one write of `kind`. Some(edge) when the state of the kind changed.
    pub fn note(&mut self, kind: &'static str, result: &io::Result<()>) -> Option<Edge> {
        match result {
            Err(e) => self
                .failing
                .insert(kind)
                .then(|| Edge::Began(e.to_string())),
            Ok(()) => self.failing.remove(kind).then_some(Edge::Ended),
        }
    }

    /// `note`, and the log line when the state changed: `began` and `ended` are what the line adds (empty: nothing).
    pub fn log(&mut self, kind: &'static str, result: &io::Result<()>, began: &str, ended: &str) {
        let more = |s: &str| if s.is_empty() { "" } else { "; " };
        match self.note(kind, result) {
            Some(Edge::Began(e)) => {
                logeln!("bold-cpu: cannot write {kind}: {e}{}{began}", more(began))
            }
            Some(Edge::Ended) => {
                logln!(
                    "bold-cpu: {kind} can be written again{}{ended}",
                    more(ended)
                )
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err() -> io::Result<()> {
        Err(io::Error::from_raw_os_error(28))
    }

    #[test]
    fn rows_come_out_oldest_first_and_a_failure_keeps_the_failed_row_and_those_after() {
        let mut b = Backlog::default();
        for r in ["a", "b", "c"] {
            b.push(r.to_string());
        }
        let mut seen = Vec::new();
        let r = b.drain(|row| {
            if row == "b" {
                return err();
            }
            seen.push(row.to_string());
            Ok(())
        });
        assert!(r.is_err());
        assert_eq!(seen, ["a"], "the drain stops at the first error");
        assert_eq!(b.unwritten(), 2, "b and c stay");
        let mut seen = Vec::new();
        b.drain(|row| {
            seen.push(row.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, ["b", "c"], "order kept across the failure");
        assert_eq!((b.unwritten(), b.dropped()), (0, 0));
    }

    #[test]
    fn the_backlog_is_bounded_and_the_oldest_rows_are_dropped_and_counted() {
        let mut b = Backlog::default();
        let row = |i: usize| format!("{i:08}{}", "x".repeat(MAX_BYTES / 4 - 8));
        // Four rows of a quarter of the limit fit exactly; the fifth pushes the first out.
        for i in 0..4 {
            b.push(row(i));
        }
        assert_eq!((b.unwritten(), b.dropped()), (4, 0));
        b.push(row(4));
        assert_eq!((b.unwritten(), b.dropped()), (4, 1));
        for i in 5..10 {
            b.push(row(i));
        }
        assert_eq!((b.unwritten(), b.dropped()), (4, 6));
        // What is left is the newest four, in order.
        let mut left = Vec::new();
        b.drain(|r| {
            left.push(r[..8].to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(left, ["00000006", "00000007", "00000008", "00000009"]);
        // A single row over the limit is still kept (the newest row is never dropped).
        let mut one = Backlog::default();
        one.push("y".repeat(MAX_BYTES + 5));
        assert_eq!((one.unwritten(), one.dropped()), (1, 0));
    }

    #[test]
    fn a_failure_is_logged_once_at_its_start_and_once_at_its_end() {
        let mut e = Edges::default();
        assert_eq!(
            e.note("cpu.jsonl", &Ok(())),
            None,
            "a first success says nothing"
        );
        let first = e.note("cpu.jsonl", &err());
        assert!(
            matches!(first, Some(Edge::Began(ref m)) if m.contains("os error 28")),
            "{first:?}"
        );
        for _ in 0..100 {
            assert_eq!(
                e.note("cpu.jsonl", &err()),
                None,
                "no line while it keeps failing"
            );
        }
        assert_eq!(e.note("cpu.jsonl", &Ok(())), Some(Edge::Ended));
        assert_eq!(
            e.note("cpu.jsonl", &Ok(())),
            None,
            "and none after it works again"
        );
    }

    #[test]
    fn each_kind_of_failure_has_its_own_start_and_end() {
        let mut e = Edges::default();
        assert!(e.note("cpu.jsonl", &err()).is_some());
        assert!(
            e.note("status.json", &err()).is_some(),
            "a second kind is its own line"
        );
        assert_eq!(e.note("cpu.jsonl", &Ok(())), Some(Edge::Ended));
        assert_eq!(e.note("status.json", &Ok(())), Some(Edge::Ended));
    }
}
