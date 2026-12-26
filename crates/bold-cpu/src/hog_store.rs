//! The files of the power-hog rule (`hog`): `hogs.json` (the open hogs, replaced at each row close), `hogs.jsonl` (each
//! open and close), and the usuals, re-read from `en.jsonl` at start and once a day. The daemon calls it at each row close.
//! It notes; it alerts nobody and acts on nothing.
//! It reads and writes its own folder only; it starts no process and opens no socket. docs/parts/cpu.md, "Power hogs".

use crate::backlog::{Edges, Held};
use crate::hog::{self, Change, Detector, EnergyRow, Usuals};
use crate::store;
use bold_proto::json::{self, Value};
use bold_proto::logln;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// The open hogs.
pub const STATUS: &str = "hogs.json";

/// While the ledger is new, or an episode of an app with no usual is open, the usuals are read again this often (an hour
/// of rows).
const RELEARN_ROWS: u32 = hog::WINDOW_ROWS as u32;

/// The rule and its files.
pub struct Hogs {
    dir: PathBuf,
    det: Detector,
    row_ms: u64,
    on: bool,
    /// The day the usuals were last built for (the daemon's once-a-day key).
    usual_day: Option<u64>,
    /// Rows since the usuals were last read.
    since_rebuild: u32,
    max_bytes: u64,
    /// The lines of `hogs.jsonl` that are not on disk yet.
    lines: Held,
    /// Whether `hogs.json` is failing.
    edges: Edges,
    /// Times the usuals were rebuilt (a test counts them).
    pub rebuilds: u64,
}

impl Hogs {
    /// What a restart must not forget is read back here: the open hogs, so that none is lost or recorded twice.
    pub fn new(dir: &Path, row_ms: u64, max_bytes: u64) -> Hogs {
        let mut det = Detector::new(row_ms);
        if let Ok(text) = std::fs::read_to_string(dir.join(STATUS)) {
            for e in hog::open_from_text(&text) {
                det.restore(e);
            }
        }
        Hogs {
            dir: dir.to_path_buf(),
            det,
            row_ms,
            on: true,
            usual_day: None,
            since_rebuild: 0,
            max_bytes,
            lines: Held::new(store::HOGS),
            edges: Edges::default(),
            rebuilds: 0,
        }
    }

    /// The owner's `energy.hogs`, as read at a pass. Off closes what is open at once.
    pub fn set_on(&mut self, on: bool, now_ms: u64) {
        if on == self.on {
            return;
        }
        self.on = on;
        let changes = if on { Vec::new() } else { self.det.clear() };
        // Turned on again: the usuals are built afresh at the next chance.
        self.usual_day = None;
        self.log(now_ms, &changes);
        self.save(now_ms);
    }

    /// Build the usuals again when `day` moved (the daemon's once-a-day key), and at start.
    pub fn rebuild_if(&mut self, day: u64, now_ms: u64) {
        if !self.on || self.usual_day == Some(day) {
            return;
        }
        self.usual_day = Some(day);
        self.rebuild(now_ms);
    }

    fn rebuild(&mut self, now_ms: u64) {
        let (usual, seasoned) = usuals(&self.dir, self.row_ms, now_ms, self.episodes());
        let changes = self.det.set_usuals(usual, seasoned);
        self.since_rebuild = 0;
        self.rebuilds += 1;
        if !changes.is_empty() {
            self.log(now_ms, &changes);
            self.save(now_ms);
        }
    }

    /// One closed `en` row. `hogs.json` is written at every row, so a reader can tell a live file from a stale one.
    pub fn on_row(&mut self, row: &EnergyRow) {
        if self.on {
            let changes = self.det.on_row(row);
            self.log(row.ts_ms, &changes);
            // Within an hour, not the next day: the ledger's 288th row, and a usual for an app that opened with none.
            self.since_rebuild = self.since_rebuild.saturating_add(1);
            if self.since_rebuild >= RELEARN_ROWS
                && (!self.det.seasoned() || self.det.waits_for_usual())
            {
                self.rebuild(row.ts_ms);
            }
        }
        self.save(row.ts_ms);
    }

    /// The hog episodes, each with whether it was held to a usual: the closed ones on file, the open ones, and an `opened`
    /// line that no `closed` line followed. `Usuals` says which of their rows count.
    fn episodes(&self) -> Vec<(String, u64, u64, bool)> {
        let mut v = Vec::new();
        let mut closed: HashSet<(String, u64)> = HashSet::new();
        // (app, start, last known end, held to a usual), oldest first.
        let mut opens: Vec<(String, u64, u64, bool)> = Vec::new();
        for l in logged(&self.dir) {
            let (Some(app), Some(start)) = (l.str_of("app"), l.num_of("start")) else {
                continue;
            };
            let start = start as u64;
            let had_usual = l.num_of("usual_w").is_some();
            // The safe end when a line names none: an hour, about the shortest an episode can be.
            let end = l.num_of("end").or_else(|| l.num_of("ts")).map_or(
                start.saturating_add(self.row_ms.saturating_mul(hog::WINDOW_ROWS as u64)),
                |x| x as u64,
            );
            match l.str_of("event").as_deref() {
                Some("closed") => {
                    closed.insert((app.clone(), start));
                    v.push((app, start, end, had_usual));
                }
                Some("opened") => opens.push((app, start, end, had_usual)),
                _ => {}
            }
        }
        for (i, (app, start, end, had_usual)) in opens.iter().enumerate() {
            if closed.contains(&(app.clone(), *start)) {
                continue;
            }
            // The close was lost: it ends where the app's next episode starts, else at its last known end.
            let next = opens
                .iter()
                .skip(i + 1)
                .find(|(a, s, ..)| a == app && s > start)
                .map(|(_, s, ..)| *s);
            v.push((app.clone(), *start, next.unwrap_or(*end), *had_usual));
        }
        v.extend(
            self.det
                .open()
                .map(|e| (e.app.clone(), e.start_ms, u64::MAX, e.usual_w.is_some())),
        );
        v
    }

    /// Append each change to `hogs.jsonl` and say it in the daemon's log. A line that cannot be written is held.
    fn log(&mut self, ts_ms: u64, changes: &[Change]) {
        for c in changes {
            let (what, verb, e) = match c {
                Change::Opened(e) => ("opened", "has used", e),
                Change::Closed(e, _) => ("closed", "used", e),
            };
            logln!("bold-cpu: power hog {what}: {}", hog::sentence(e, verb));
            self.lines.push(hog::log_line(ts_ms, c));
        }
        self.lines.flush(&self.dir, self.max_bytes);
    }

    fn save(&mut self, ts_ms: u64) {
        let text = hog::status_text(ts_ms, self.on, self.det.open());
        let r =
            bold_proto::fsx::write_atomic(&self.dir.join(STATUS), text.as_bytes(), 0o644, false);
        self.edges.log(STATUS, &r, "", "");
    }
}

/// The lines of `hogs.1.jsonl` and `hogs.jsonl`, parsed, oldest first.
fn logged(dir: &Path) -> impl Iterator<Item = Value> + '_ {
    store::lines(dir, store::HOGS).filter_map(|l| json::parse(&l).ok())
}

/// What `hogs.json` says about now.
pub fn now(dir: &Path, now_ms: u64) -> hog::Now {
    hog::read_now(
        std::fs::read_to_string(dir.join(STATUS)).ok().as_deref(),
        now_ms,
    )
}

/// The last `n` closed episodes of `hogs.jsonl`, newest first.
pub fn closed(dir: &Path, n: usize) -> Vec<Value> {
    let mut v: VecDeque<Value> = VecDeque::with_capacity(n + 1);
    for line in logged(dir).filter(|v| v.str_of("event").as_deref() == Some("closed")) {
        v.push_back(line);
        if v.len() > n {
            v.pop_front();
        }
    }
    v.into_iter().rev().collect()
}

/// (name, mJ) for every app the lists of an `en` block name: CPU, GPU and ANE added.
pub fn apps_of(en: &Value) -> Vec<(String, u64)> {
    let mut m: BTreeMap<&str, u64> = BTreeMap::new();
    for key in ["cpu_co", "gpu_co", "ane_co"] {
        for p in en.get(key).and_then(Value::as_arr).into_iter().flatten() {
            let Some([name, mj]) = p.as_arr().map(Vec::as_slice) else {
                continue;
            };
            if let (Some(n), Some(mj)) = (name.as_str(), mj.as_f64()) {
                *m.entry(n).or_insert(0) += mj.max(0.0) as u64;
            }
        }
    }
    m.into_iter().map(|(n, v)| (n.to_string(), v)).collect()
}

/// Each app's usual from `en.1.jsonl` and `en.jsonl`, and whether they hold a day of full rows.
pub fn usuals(
    dir: &Path,
    row_ms: u64,
    now_ms: u64,
    episodes: Vec<(String, u64, u64, bool)>,
) -> (HashMap<String, f64>, bool) {
    let mut u = Usuals::new(row_ms, now_ms, episodes);
    for line in store::lines(dir, store::EN) {
        let Ok(v) = json::parse(&line) else {
            continue;
        };
        let (Some(1.0), Some(ts), Some(dt), Some(en)) = (
            v.num_of("v"),
            v.num_of("ts"),
            v.num_of("dt_ms"),
            v.get("en"),
        ) else {
            continue;
        };
        if ts as u64 >= u.since_ms() {
            u.add(ts as u64, dt as u64, apps_of(en));
        }
    }
    let seasoned = u.seasoned();
    (u.finish(), seasoned)
}

#[cfg(test)]
mod tests;
