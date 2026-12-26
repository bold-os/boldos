//! The event writer (`docs/history/logging-design.md` section 9): one stream, one process, synchronous.
//! Each `emit` is one `write()` of one line on an append-mode file. A segment is named
//! `<seq8>-<first ts>-<boot8>.jsonl` and holds the first `seq` it carries. A restart opens a new segment.
//!
//! The resource guard (`docs/history/resource-guard-full.md`, layers 3 and 4) bounds it:
//! - **Caps.** A segment closes at `Limits::segment` bytes; before a new one opens, the oldest closed segments
//!   go until the stream is under `Limits::total` (at least `KEEP_MIN` stay). Only this writer's own files.
//! - **Daily budget.** Past `Limits::day` bytes in a UTC day, only `warn` and up are written; the rest are counted.
//! - **The floor.** The owner gives a `space` check. `Low` (below the free-space floor): no new segment opens,
//!   and `debug`/`info` are dropped and counted. `Full`, or a failed write (ENOSPC, EIO): the line is held in
//!   memory (the last `HOLD_MAX` `warn`+ lines), every other line is counted, and each later `emit` retries.
//!   When a write works again, the held lines go first, then the new line, then `log.dropped {n, reason}`.
//!
//! Not built: age caps, the token bucket, the heartbeat file and torn-tail repair. `mono` is milliseconds since
//! the writer opened, not the boot clock.

use crate::event::{id_registered, Event, Sev, Src, LINE_MAX, MSG_MAX};
use crate::json::{n, obj, s, Value};
use crate::time::{fmt_ts, now_ms};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The `warn`+ lines kept in memory while the disk refuses writes.
pub const HOLD_MAX: usize = 256;
/// Closed segments always kept, whatever the cap (svlogd `N`).
pub const KEEP_MIN: usize = 2;

/// Byte limits of one stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub segment: u64,
    pub total: u64,
    pub day: u64,
}

impl Default for Limits {
    /// helperd's stream (`docs/parts/logging.md` 4.2: 128 MB, segments of cap/8) and a 32 MB daily budget.
    fn default() -> Limits {
        Limits {
            segment: 16 << 20,
            total: 128 << 20,
            day: 32 << 20,
        }
    }
}

/// What the owner's free-space check says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    Ok,
    /// Below the free-space floor: write only `warn`+, and only into an open segment.
    Low,
    /// No room at all (or a test that says so): hold `warn`+ in memory, count the rest.
    Full,
}

/// How the stream has fared, for `status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub written: u64,
    /// Lines dropped and counted (below the floor, over the daily budget, or held lines pushed out).
    pub dropped: u64,
    pub held: u64,
    pub bytes_today: u64,
}

type SpaceFn = Box<dyn Fn() -> Space + Send>;

pub struct Writer {
    dir: PathBuf,
    src: Src,
    boot: String,
    pid: i64,
    next_seq: i64,
    started: Instant,
    file: Option<File>,
    seg_bytes: u64,
    limits: Limits,
    space: Option<SpaceFn>,
    held: VecDeque<(i64, String)>,
    /// Lines lost since the last successful write: `(count, first reason)`.
    lost: u64,
    lost_why: Option<&'static str>,
    day: i64,
    counts: Counts,
}

impl Writer {
    /// Open the stream directory (created when missing) and find the next `seq` from the newest segment.
    pub fn open(dir: &Path, src: Src, boot: &str, pid: u32) -> io::Result<Writer> {
        std::fs::create_dir_all(dir)?;
        Ok(Writer {
            dir: dir.to_path_buf(),
            src,
            boot: boot.to_string(),
            pid: i64::from(pid),
            next_seq: last_seq(dir) + 1,
            started: Instant::now(),
            file: None,
            seg_bytes: 0,
            limits: Limits::default(),
            space: None,
            held: VecDeque::new(),
            lost: 0,
            lost_why: None,
            day: 0,
            counts: Counts::default(),
        })
    }

    #[cfg(test)]
    fn set_limits(&mut self, l: Limits) {
        self.limits = l;
    }

    /// The owner's free-space check, asked before each write.
    pub fn set_space(&mut self, f: SpaceFn) {
        self.space = Some(f);
    }

    pub fn counts(&self) -> Counts {
        Counts {
            held: self.held.len() as u64,
            ..self.counts
        }
    }

    fn lose(&mut self, why: &'static str) {
        self.lost += 1;
        self.counts.dropped += 1;
        self.lost_why.get_or_insert(why);
    }

    /// Keep a `warn`+ line for later; the oldest goes (and is counted) when the hold is full.
    fn hold(&mut self, seq: i64, line: String, why: &'static str) {
        if self.held.len() >= HOLD_MAX {
            self.held.pop_front();
            self.lose(why);
        }
        self.held.push_back((seq, line));
        self.lost_why.get_or_insert(why);
    }

    /// Delete this stream's oldest closed segments until it is under the total cap (at least `KEEP_MIN` stay).
    fn prune(&self) {
        let mut segs: Vec<(String, u64)> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let len = e.metadata().ok()?.len();
                name.ends_with(".jsonl").then_some((name, len))
            })
            .collect();
        segs.sort();
        let mut total: u64 = segs.iter().map(|x| x.1).sum();
        let mut i = 0;
        while total > self.limits.total && segs.len() - i > KEEP_MIN {
            if std::fs::remove_file(self.dir.join(&segs[i].0)).is_ok() {
                total = total.saturating_sub(segs[i].1);
            }
            i += 1;
        }
    }

    /// Append one line to the open segment, opening one if allowed. Err: the line did not reach the file.
    fn append(
        &mut self,
        seq: i64,
        line: &str,
        first_ts: &str,
        sync: bool,
        may_open: bool,
    ) -> io::Result<()> {
        if self.file.is_some() && self.seg_bytes + line.len() as u64 > self.limits.segment {
            self.file = None;
        }
        if self.file.is_none() {
            if !may_open {
                return Err(io::Error::other(
                    "below the free-space floor: no new segment",
                ));
            }
            self.prune();
            let name = format!(
                "{:08}-{}-{}.jsonl",
                seq,
                first_ts,
                self.boot.chars().take(8).collect::<String>().to_lowercase()
            );
            self.file = Some(
                OpenOptions::new()
                    .create_new(true)
                    .append(true)
                    .mode(0o640)
                    .open(self.dir.join(name))?,
            );
            self.seg_bytes = 0;
        }
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("no segment"))?;
        f.write_all(line.as_bytes())?;
        if sync {
            f.sync_all()?;
        }
        self.seg_bytes += line.len() as u64;
        self.counts.written += 1;
        self.counts.bytes_today += line.len() as u64;
        Ok(())
    }

    /// Milliseconds on this writer's clock (the event `mono`).
    pub fn mono(&self) -> i64 {
        self.started.elapsed().as_millis() as i64
    }

    pub fn boot(&self) -> &str {
        &self.boot
    }

    /// Write one event. The id must be in the closed registry. An over-long message is cut at 256 bytes,
    /// and `data` is dropped (and named in `trunc`) when the line would pass 8 KB.
    pub fn emit(
        &mut self,
        id: &str,
        sev: Sev,
        msg: &str,
        txn: Option<&str>,
        data: Value,
        dur_ms: Option<i64>,
    ) -> io::Result<()> {
        if !id_registered(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("event id '{id}' is not in the registry"),
            ));
        }
        let ts_ms = now_ms();
        let mut ev = Event {
            ts: fmt_ts(ts_ms),
            obs: None,
            mono: self.mono(),
            mono_est: None,
            boot: self.boot.clone(),
            src: self.src,
            seq: self.next_seq,
            pid: self.pid,
            id: id.to_string(),
            sev,
            msg: one_line(msg, MSG_MAX),
            // The row an event is about travels in `data.row`; the top-level `row` is what `events --row` matches.
            row: data.str_of("row"),
            txn: txn.map(String::from),
            data,
            err: None,
            reference: None,
            dur_ms,
            corrects: None,
            untrusted: None,
            trunc: None,
        };
        if ev.emit().len() + 1 > LINE_MAX {
            ev.data = obj(vec![]);
            ev.trunc = Some(vec!["data".to_string()]);
        }
        ev.validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let day = ts_ms.div_euclid(86_400_000);
        if day != self.day {
            self.day = day;
            self.counts.bytes_today = 0;
        }
        let important = sev.rank() >= Sev::Warn.rank();
        let space = self.space.as_ref().map_or(Space::Ok, |f| f());
        let line = format!("{}\n", ev.emit());
        let seq = ev.seq;
        self.next_seq += 1;
        if !important && self.counts.bytes_today + line.len() as u64 > self.limits.day {
            self.lose("daily_budget");
            return Ok(());
        }
        if space != Space::Ok && !important {
            self.lose(if space == Space::Full {
                "disk_full"
            } else {
                "disk_floor"
            });
            return Ok(());
        }
        if space == Space::Full {
            self.hold(seq, line, "disk_full");
            return Ok(());
        }
        let may_open = space == Space::Ok;
        // Something was held or lost: the held lines go first (their seq is lower), then this line, then one
        // `log.dropped` line that counts the loss. seq stays in order in the file.
        while let Some((hs, h)) = self.held.pop_front() {
            if self.append(hs, &h, &ev.ts, false, may_open).is_err() {
                self.held.push_front((hs, h));
                self.hold(seq, line, "write_failed");
                return Ok(());
            }
        }
        if let Err(e) = self.append(
            seq,
            &line,
            &ev.ts,
            sev.rank() >= Sev::Error.rank(),
            may_open,
        ) {
            if important {
                self.hold(seq, line, "write_failed");
            } else {
                self.lose("write_failed");
            }
            return Err(e);
        }
        if self.lost > 0 {
            let (ns, note) = self.note_line(&ev.ts);
            if self.append(ns, &note, &ev.ts, true, may_open).is_ok() {
                self.lost = 0;
                self.lost_why = None;
            }
        }
        Ok(())
    }

    /// The `log.dropped` line that follows the first line written after a loss.
    fn note_line(&mut self, ts: &str) -> (i64, String) {
        let ev = Event {
            ts: ts.to_string(),
            obs: None,
            mono: self.mono(),
            mono_est: None,
            boot: self.boot.clone(),
            src: self.src,
            seq: self.next_seq,
            pid: self.pid,
            id: "log.dropped".to_string(),
            sev: Sev::Warn,
            msg: format!(
                "{} line(s) dropped while the disk refused writes or the budget was spent",
                self.lost
            ),
            row: None,
            txn: None,
            data: obj(vec![
                ("n", n(self.lost as f64)),
                ("reason", s(self.lost_why.unwrap_or("unknown"))),
            ]),
            err: None,
            reference: None,
            dur_ms: None,
            corrects: None,
            untrusted: None,
            trunc: None,
        };
        self.next_seq += 1;
        (ev.seq, format!("{}\n", ev.emit()))
    }

    /// Flush to disk. Call it at shutdown.
    pub fn sync(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |f| f.sync_all())
    }
}

/// `msg` is one line of at most `max` bytes, cut on a character boundary.
fn one_line(msg: &str, max: usize) -> String {
    let flat: String = msg
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut end = flat.len().min(max);
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    flat[..end].to_string()
}

/// The highest `seq` in the newest segment, or the segment's first `seq` minus one, or 0.
fn last_seq(dir: &Path) -> i64 {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".jsonl"))
        .collect();
    names.sort();
    let Some(newest) = names.last() else { return 0 };
    let first: i64 = newest
        .split('-')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(1);
    let best = std::fs::read_to_string(dir.join(newest))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| Event::parse(l).ok())
        .map(|e| e.seq)
        .max();
    best.unwrap_or(first - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::s;

    #[test]
    fn events_are_valid_and_seq_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("bp-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let boot = "8F3A21C0-5B7E-4C11-9D2A-0E6F1B2C3D4E";
        let mut w = Writer::open(&dir, Src::Helperd, boot, 7).unwrap();
        w.emit(
            "verb.call",
            Sev::Info,
            "status -> ok",
            None,
            obj(vec![("verb", s("status"))]),
            Some(3),
        )
        .unwrap();
        assert!(w
            .emit("made.up", Sev::Info, "x", None, obj(vec![]), None)
            .is_err());
        w.emit(
            "txn.step",
            Sev::Error,
            "a\nb",
            Some("t-1"),
            obj(vec![]),
            None,
        )
        .unwrap();
        drop(w);
        let mut w = Writer::open(&dir, Src::Helperd, boot, 8).unwrap();
        w.emit("verb.call", Sev::Info, "again", None, obj(vec![]), None)
            .unwrap();
        let mut seqs = Vec::new();
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        files.sort_by_key(|e| e.file_name());
        assert_eq!(files.len(), 2, "a restart opens a new segment");
        assert!(files[1]
            .file_name()
            .to_string_lossy()
            .starts_with("00000003-"));
        for f in files {
            for l in std::fs::read_to_string(f.path()).unwrap().lines() {
                seqs.push(Event::parse(l).unwrap().seq);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(seqs, [1, 2, 3]);
    }

    #[test]
    fn the_row_in_data_is_the_event_row() {
        let dir = std::env::temp_dir().join(format!("bp-writer-row-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut w =
            Writer::open(&dir, Src::Sup, "8F3A21C0-5B7E-4C11-9D2A-0E6F1B2C3D4E", 7).unwrap();
        let data = obj(vec![("row", s("ollama"))]);
        w.emit("guard.cap", Sev::Warn, "ollama: over", None, data, None)
            .unwrap();
        w.emit("verb.call", Sev::Info, "status", None, obj(vec![]), None)
            .unwrap();
        drop(w);
        let mut rows = Vec::new();
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            for l in std::fs::read_to_string(f.path()).unwrap().lines() {
                rows.push(Event::parse(l).unwrap().row);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(rows, [Some("ollama".to_string()), None]);
    }

    fn ids(dir: &Path) -> Vec<(i64, String)> {
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        files.sort_by_key(|e| e.file_name());
        files
            .iter()
            .flat_map(|f| {
                std::fs::read_to_string(f.path())
                    .unwrap()
                    .lines()
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .map(|l| {
                let e = Event::parse(&l).unwrap();
                (e.seq, e.id)
            })
            .collect()
    }

    fn rig(tag: &str) -> (PathBuf, Writer, std::sync::Arc<std::sync::Mutex<Space>>) {
        let dir = std::env::temp_dir().join(format!("bp-wguard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut w = Writer::open(
            &dir,
            Src::Helperd,
            "8F3A21C0-5B7E-4C11-9D2A-0E6F1B2C3D4E",
            7,
        )
        .unwrap();
        let sp = std::sync::Arc::new(std::sync::Mutex::new(Space::Ok));
        let sp2 = sp.clone();
        w.set_space(Box::new(move || *sp2.lock().unwrap()));
        (dir, w, sp)
    }

    fn put(w: &mut Writer, sev: Sev) {
        let _ = w.emit("verb.call", sev, "x", None, obj(vec![]), None);
    }

    /// Full disk: info is counted, warn is held; when writes work again the held lines come first, in seq
    /// order, then the new line, then one log.dropped with the count.
    #[test]
    fn a_full_disk_holds_warn_lines_and_counts_the_rest() {
        let (dir, mut w, sp) = rig("full");
        put(&mut w, Sev::Info); // seq 1, written
        *sp.lock().unwrap() = Space::Full;
        put(&mut w, Sev::Info); // 2 dropped
        put(&mut w, Sev::Warn); // 3 held
        put(&mut w, Sev::Info); // 4 dropped
        assert_eq!(w.counts().held, 1);
        assert_eq!(ids(&dir).len(), 1, "nothing reaches the file while full");
        *sp.lock().unwrap() = Space::Ok;
        put(&mut w, Sev::Info); // 5 this line, 6 = log.dropped
        let got = ids(&dir);
        let seqs: Vec<i64> = got.iter().map(|x| x.0).collect();
        assert_eq!(seqs, [1, 3, 5, 6]);
        assert_eq!(got[3].1, "log.dropped");
        let text: String = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|f| std::fs::read_to_string(f.path()).unwrap())
            .collect();
        assert!(text.contains(r#""n":2"#), "{text}");
        assert_eq!(w.counts().held, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Below the floor: warn still goes into the open segment, info does not, and no new segment opens.
    #[test]
    fn below_the_floor_no_new_segment_opens() {
        let (dir, mut w, sp) = rig("floor");
        w.set_limits(Limits {
            segment: 1200,
            total: 1 << 20,
            day: 1 << 20,
        });
        put(&mut w, Sev::Warn);
        *sp.lock().unwrap() = Space::Low;
        put(&mut w, Sev::Info);
        put(&mut w, Sev::Warn);
        assert_eq!(
            ids(&dir).len(),
            3,
            "the warn line (and a log.dropped for the info) went into the open segment"
        );
        for _ in 0..8 {
            put(&mut w, Sev::Warn); // the segment fills; no new one opens; the lines are held
        }
        let segs = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(segs, 1, "no new segment below the floor");
        assert!(w.counts().held > 0);
        // Negative control: with room, the same lines open a new segment.
        *sp.lock().unwrap() = Space::Ok;
        put(&mut w, Sev::Warn);
        assert!(std::fs::read_dir(&dir).unwrap().count() > 1);
        assert_eq!(w.counts().held, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stream stays under its total cap (oldest segments go first, KEEP_MIN stay), and info stops at the
    /// daily budget while warn goes on.
    #[test]
    fn the_caps_hold_and_warn_passes_the_daily_budget() {
        let (dir, mut w, _sp) = rig("caps");
        w.set_limits(Limits {
            segment: 700,
            total: 2100,
            day: 1 << 20,
        });
        for _ in 0..60 {
            put(&mut w, Sev::Info);
        }
        let total: u64 = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|f| f.metadata().unwrap().len())
            .sum();
        assert!(total <= 2100 + 700, "total {total}");
        assert!(std::fs::read_dir(&dir).unwrap().count() >= KEEP_MIN);
        let (dir2, mut w2, _s2) = rig("day");
        w2.set_limits(Limits {
            segment: 1 << 20,
            total: 1 << 20,
            day: 600,
        });
        for _ in 0..10 {
            put(&mut w2, Sev::Info);
        }
        let n_info = ids(&dir2).len();
        assert!(n_info < 10 && n_info > 0, "{n_info}");
        put(&mut w2, Sev::Warn);
        assert_eq!(
            ids(&dir2).len(),
            n_info + 2,
            "warn passes, after a log.dropped line"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }
}
