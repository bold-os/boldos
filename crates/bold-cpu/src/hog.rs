//! Power hogs (docs/parts/cpu.md, "Power hogs"): an app (a coalition: an app and its helpers) that draws well over its usual
//! power for an hour. Pure: no I/O, no clock, no kernel. It is fed one closed `en` row at a time, with the full
//! per-coalition values (before the row's top-N cut). It notes: each episode is recorded when it opens and when it closes.
//! It alerts nobody and acts on nothing (the owner, 2026-12-21): it never restarts, quits, demotes or kills.
//!
//! The energy is the kernel's estimate of CPU, GPU and ANE energy. The display, memory, radios and SSD are not in it, and
//! GPU work that WindowServer does for an app is booked to WindowServer.
//!
//! - An app's watts in a row: (CPU + GPU + ANE mJ) / the row's time.
//! - Its usual: the 90th percentile of its watts over its active rows of 14 days, without the rows of a hog episode and
//!   without the hour now being judged (`Usuals`). The rows of an episode that had no usual count once the app has a day
//!   of active rows.
//! - Its line: `max(0.5 W, 2 x usual)`. With no usual: 3 W while the ledger is new, and 0.5 W once it holds a day of rows.
//! - Open: 10 of the last 12 full rows at or above the line. Close: 3 rows in a row under it. The line is frozen while open.

use crate::ledger::KERNEL_COALITION_NAME;
use std::collections::{BTreeMap, HashMap, VecDeque};

// ── the constants, each with its reason. They are ours: not tuned on real history. ──────────────────

/// The lowest line. One stuck core measured 1.1 W on an M1 Max and 0.97 W on an M5 Pro: a loop at 80 % of a core there is
/// about 0.78 W.
pub const LINE_FLOOR_W: f64 = 0.5;
/// The line of an app with no usual while the ledger is new: it must be plainly heavy (about three stuck cores).
pub const LINE_NEW_W: f64 = 3.0;
/// Twice the app's own busy level.
pub const USUAL_TIMES: f64 = 2.0;
/// The usual is the busy level of the app, not its idle level.
pub const USUAL_PCTL: f64 = 0.90;
/// Two weeks: work days and weekends, twice.
pub const USUAL_DAYS: u64 = 14;
/// Two hours of active rows before a usual is believed.
pub const USUAL_MIN_ROWS: usize = 24;
/// A day of 5-minute rows. A ledger that holds this many has a history: an app with no usual has drawn little in it. An
/// app with this many active rows takes the rows of its no-usual episodes as its own.
pub const DAY_ROWS: usize = 288;
/// A row is active from a tenth of a watt: idle rows would drag every usual to zero.
pub const ACTIVE_W: f64 = 0.1;
/// The window that is judged: 12 rows of 5 minutes, an hour.
pub const WINDOW_ROWS: usize = 12;
/// 10 of the 12: a dip does not reset the count, a burst of work does not reach it.
pub const HOT_ROWS: usize = 10;
/// Three rows under the line (15 minutes) close a hog: one quiet row is not its end.
pub const COLD_ROWS: u32 = 3;
/// Names that keep a usual. Past it, the ones with the most active rows stay.
pub const MAX_USUALS: usize = 512;
/// Apps watched for the hour before an open. Past it, the fewest hot rows go first, then the least energy.
pub const MAX_WATCHED: usize = 64;
/// Open hogs. A Mac cannot hold this many apps over 0.5 W for an hour; past it nothing new opens.
pub const MAX_OPEN: usize = 32;
/// Processes named in an episode.
pub const MAX_PROCS: usize = 5;
/// A `hogs.json` older than this says nothing about now (three rows of 5 minutes).
pub const STALE_MS: u64 = 900_000;
/// The name of WindowServer's coalition: its hog text says what it can mean.
pub const WINDOW_SERVER: &str = "WindowServer";

/// The energy of one app, millijoules.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Energy {
    pub cpu_mj: u64,
    pub gpu_mj: u64,
    pub ane_mj: u64,
}

impl Energy {
    pub fn total(&self) -> u64 {
        self.cpu_mj
            .saturating_add(self.gpu_mj)
            .saturating_add(self.ane_mj)
    }

    pub fn add(&mut self, o: Energy) {
        self.cpu_mj = self.cpu_mj.saturating_add(o.cpu_mj);
        self.gpu_mj = self.gpu_mj.saturating_add(o.gpu_mj);
        self.ane_mj = self.ane_mj.saturating_add(o.ane_mj);
    }
}

/// One app in one row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppRow {
    pub name: String,
    pub energy: Energy,
    /// Its live processes with the most CPU energy: (name, mJ), at most `MAX_PROCS`.
    pub procs: Vec<(String, u64)>,
}

/// One closed `en` row, every app of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnergyRow {
    pub ts_ms: u64,
    pub dt_ms: u64,
    pub apps: Vec<AppRow>,
}

/// Rows added up.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sum {
    pub energy: Energy,
    /// The time of the rows, not the wall clock from the first to the last: a gap is not time held.
    pub ms: u64,
    pub max_w: f64,
    pub procs: BTreeMap<String, u64>,
}

impl Sum {
    pub fn mean_w(&self) -> f64 {
        watts(self.energy.total(), self.ms)
    }

    fn add_row(&mut self, energy: Energy, dt_ms: u64, procs: &[(String, u64)]) {
        self.energy.add(energy);
        self.ms = self.ms.saturating_add(dt_ms);
        self.max_w = self.max_w.max(watts(energy.total(), dt_ms));
        for (n, mj) in procs {
            let e = self.procs.entry(n.clone()).or_insert(0);
            *e = e.saturating_add(*mj);
        }
        bound_procs(&mut self.procs);
    }

    fn merge(&mut self, o: &Sum) {
        self.energy.add(o.energy);
        self.ms = self.ms.saturating_add(o.ms);
        self.max_w = self.max_w.max(o.max_w);
        for (n, mj) in &o.procs {
            let e = self.procs.entry(n.clone()).or_insert(0);
            *e = e.saturating_add(*mj);
        }
        bound_procs(&mut self.procs);
    }

    /// The processes with the most energy, largest first.
    pub fn top_procs(&self) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = self.procs.iter().map(|(k, m)| (k.clone(), *m)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v.truncate(MAX_PROCS);
        v
    }
}

/// A long episode does not keep every process name it ever saw.
fn bound_procs(m: &mut BTreeMap<String, u64>) {
    if m.len() <= MAX_PROCS * 8 {
        return;
    }
    let mut v: Vec<(String, u64)> = std::mem::take(m).into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(MAX_PROCS * 4);
    m.extend(v);
}

/// mJ over ms is watts.
pub fn watts(mj: u64, ms: u64) -> f64 {
    if ms == 0 {
        0.0
    } else {
        mj as f64 / ms as f64
    }
}

/// The line of an app. `seasoned`: the ledger holds `DAY_ROWS` full rows.
pub fn line_of(usual: Option<f64>, seasoned: bool) -> f64 {
    let none = if seasoned { LINE_FLOOR_W } else { LINE_NEW_W };
    usual.map_or(none, |u| (u * USUAL_TIMES).max(LINE_FLOOR_W))
}

/// One hog episode, open or closed.
#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    pub app: String,
    /// The start of its first row at or above the line, and the end of its last one.
    pub start_ms: u64,
    pub end_ms: u64,
    pub line_w: f64,
    pub usual_w: Option<f64>,
    /// The rows from `start_ms` to `end_ms`, the dips between them included.
    pub sum: Sum,
    /// The rows under the line since `end_ms`: part of the episode only if the app comes back.
    pub cold: Sum,
    pub cold_rows: u32,
}

/// Why an episode closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Three rows under the line.
    Under,
    /// Its last row at the line is over 90 minutes old (a sleep, a daemon that was down): what comes after is another
    /// episode.
    Gap,
    /// The owner set `energy.hogs off`.
    Off,
    /// It opened with no usual, and the app has one now: the line it was held to was not its own.
    Learned,
}

impl Reason {
    pub fn name(self) -> &'static str {
        match self {
            Reason::Under => "under",
            Reason::Gap => "gap",
            Reason::Off => "off",
            Reason::Learned => "learned",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Opened(Episode),
    Closed(Episode, Reason),
}

/// One row of a watched app.
#[derive(Clone, Debug)]
struct Slot {
    ts_ms: u64,
    dt_ms: u64,
    hot: bool,
    energy: Energy,
    procs: Vec<(String, u64)>,
}

/// The rule's state. Bounded: `MAX_USUALS` usuals, `MAX_WATCHED` rings of at most `WINDOW_ROWS`, `MAX_OPEN` episodes.
#[derive(Debug, Default)]
pub struct Detector {
    /// The nominal length of a row: a row under half of it was cut by a restart or a sleep.
    row_ms: u64,
    usual: HashMap<String, f64>,
    /// The ledger held `DAY_ROWS` full rows when the usuals were last read.
    seasoned: bool,
    watch: BTreeMap<String, VecDeque<Slot>>,
    open: BTreeMap<String, Episode>,
}

impl Detector {
    pub fn new(row_ms: u64) -> Detector {
        Detector {
            row_ms: row_ms.max(1),
            ..Detector::default()
        }
    }

    /// The window in time: the 12 rows and half as much again, so a short row or a late one does not cost a count, and
    /// a long sleep does.
    fn span_ms(&self) -> u64 {
        self.row_ms.saturating_mul(WINDOW_ROWS as u64 * 3 / 2)
    }

    /// New usuals. An open episode that had no usual closes when its app has one now (`Reason::Learned`), and the hour of
    /// each watched app is judged again against its new line.
    pub fn set_usuals(&mut self, usual: HashMap<String, f64>, seasoned: bool) -> Vec<Change> {
        self.usual = usual;
        self.seasoned = seasoned;
        for (name, ring) in &mut self.watch {
            let line = line_of(self.usual.get(name).copied(), seasoned);
            for s in ring.iter_mut() {
                s.hot = watts(s.energy.total(), s.dt_ms) >= line;
            }
        }
        self.watch.retain(|_, ring| ring.iter().any(|s| s.hot));
        let learned: Vec<String> = self
            .open
            .iter()
            .filter(|(n, e)| e.usual_w.is_none() && self.usual.contains_key(*n))
            .map(|(n, _)| n.clone())
            .collect();
        learned
            .into_iter()
            .filter_map(|n| self.open.remove(&n))
            .map(|e| Change::Closed(e, Reason::Learned))
            .collect()
    }

    pub fn seasoned(&self) -> bool {
        self.seasoned
    }

    fn line(&self, name: &str) -> f64 {
        line_of(self.usual.get(name).copied(), self.seasoned)
    }

    /// Is an episode open for an app that had no usual?
    pub fn waits_for_usual(&self) -> bool {
        self.open.values().any(|e| e.usual_w.is_none())
    }

    pub fn open(&self) -> impl Iterator<Item = &Episode> + Clone {
        self.open.values()
    }

    /// An open episode from `hogs.json`, after a restart.
    pub fn restore(&mut self, e: Episode) {
        if self.open.len() < MAX_OPEN {
            self.open.insert(e.app.clone(), e);
        }
    }

    /// The owner turned the check off: every open episode closes, and the watch starts from nothing.
    pub fn clear(&mut self) -> Vec<Change> {
        self.watch.clear();
        std::mem::take(&mut self.open)
            .into_values()
            .map(|e| Change::Closed(e, Reason::Off))
            .collect()
    }

    /// The row in the units of the rule: is it long enough to count?
    pub fn full(&self, dt_ms: u64) -> bool {
        dt_ms > 0 && dt_ms >= self.row_ms / 2
    }

    /// One closed row.
    pub fn on_row(&mut self, row: &EnergyRow) -> Vec<Change> {
        // A short row is neither at the line nor under it: a restart or a sleep cut it.
        if !self.full(row.dt_ms) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let span = self.span_ms();
        let oldest = row.ts_ms.saturating_sub(span);
        let apps: HashMap<&str, &AppRow> = row
            .apps
            .iter()
            .filter(|a| a.name != KERNEL_COALITION_NAME)
            .map(|a| (a.name.as_str(), a))
            .collect();

        // The open ones first: stale, then this row.
        let names: Vec<String> = self.open.keys().cloned().collect();
        for name in names {
            let Some(mut e) = self.open.remove(&name) else {
                continue;
            };
            if row.ts_ms.saturating_sub(e.end_ms) > span {
                out.push(Change::Closed(e, Reason::Gap));
                continue;
            }
            let app = apps.get(name.as_str());
            let energy = app.map_or_else(Energy::default, |a| a.energy);
            let procs: &[(String, u64)] = app.map_or(&[], |a| a.procs.as_slice());
            if watts(energy.total(), row.dt_ms) >= e.line_w {
                let cold = std::mem::take(&mut e.cold);
                e.sum.merge(&cold);
                e.cold_rows = 0;
                e.sum.add_row(energy, row.dt_ms, procs);
                e.end_ms = row.ts_ms;
                self.open.insert(name, e);
            } else {
                e.cold_rows += 1;
                e.cold.add_row(energy, row.dt_ms, procs);
                if e.cold_rows >= COLD_ROWS {
                    out.push(Change::Closed(e, Reason::Under));
                } else {
                    self.open.insert(name, e);
                }
            }
        }
        // An app that just closed starts its hour again from the next row.
        let closed: Vec<String> = out
            .iter()
            .filter_map(|c| match c {
                Change::Closed(e, Reason::Under) => Some(e.app.clone()),
                _ => None,
            })
            .collect();

        // The watched ones: every full row is a slot, hot or not.
        for (name, ring) in &mut self.watch {
            let app = apps.get(name.as_str());
            let energy = app.map_or_else(Energy::default, |a| a.energy);
            let line = line_of(self.usual.get(name).copied(), self.seasoned);
            ring.push_back(Slot {
                ts_ms: row.ts_ms,
                dt_ms: row.dt_ms,
                hot: watts(energy.total(), row.dt_ms) >= line,
                energy,
                procs: app.map_or_else(Vec::new, |a| a.procs.clone()),
            });
        }
        // New ones: at or above the line for the first time.
        for (name, a) in &apps {
            if self.watch.contains_key(*name)
                || self.open.contains_key(*name)
                || closed.iter().any(|c| c == name)
                || watts(a.energy.total(), row.dt_ms) < self.line(name)
            {
                continue;
            }
            self.watch.insert(
                (*name).to_string(),
                VecDeque::from([Slot {
                    ts_ms: row.ts_ms,
                    dt_ms: row.dt_ms,
                    hot: true,
                    energy: a.energy,
                    procs: a.procs.clone(),
                }]),
            );
        }
        self.watch.retain(|_, ring| {
            while ring.len() > WINDOW_ROWS || ring.front().is_some_and(|s| s.ts_ms < oldest) {
                ring.pop_front();
            }
            ring.iter().any(|s| s.hot)
        });

        let ready: Vec<String> = self
            .watch
            .iter()
            .filter(|(_, ring)| ring.iter().filter(|s| s.hot).count() >= HOT_ROWS)
            .map(|(n, _)| n.clone())
            .collect();
        for name in ready {
            if self.open.len() >= MAX_OPEN {
                break;
            }
            let Some(ring) = self.watch.remove(&name) else {
                continue;
            };
            out.push(Change::Opened(self.open_from(name, ring, row.ts_ms)));
        }
        self.bound_watch();
        out
    }

    /// The episode of an app whose ring reached 10 hot rows. The row that made it is hot, so it ends now.
    fn open_from(&mut self, name: String, ring: VecDeque<Slot>, now_ms: u64) -> Episode {
        let usual = self.usual.get(&name).copied();
        let line_w = self.line(&name);
        let mut sum = Sum::default();
        let mut start = now_ms;
        let mut first = true;
        for s in ring.iter().skip_while(|s| !s.hot) {
            if first {
                start = s.ts_ms.saturating_sub(s.dt_ms);
                first = false;
            }
            sum.add_row(s.energy, s.dt_ms, &s.procs);
        }
        let e = Episode {
            app: name.clone(),
            start_ms: start,
            end_ms: now_ms,
            line_w,
            usual_w: usual,
            sum,
            cold: Sum::default(),
            cold_rows: 0,
        };
        self.open.insert(name, e.clone());
        e
    }

    fn bound_watch(&mut self) {
        while self.watch.len() > MAX_WATCHED {
            let weakest = self
                .watch
                .iter()
                .min_by_key(|(n, ring)| {
                    (
                        ring.iter().filter(|s| s.hot).count(),
                        ring.iter().map(|s| s.energy.total()).sum::<u64>(),
                        (*n).clone(),
                    )
                })
                .map(|(n, _)| n.clone());
            match weakest {
                Some(n) => self.watch.remove(&n),
                None => break,
            };
        }
    }
}

// ── the usual ─────────────────────────────────────────────────────────────────────────────────────

/// Builds each app's usual from the `en.jsonl` rows, oldest first, one at a time (the files are not held in memory).
/// A truncated list has no name for a small app: that row is "not seen", not 0 W.
pub struct Usuals {
    row_ms: u64,
    since_ms: u64,
    /// By app, the (start, end, held to a usual) of the hog episodes of the last 14 days.
    episodes: HashMap<String, Vec<(u64, u64, bool)>>,
    /// The newest 12 full rows: the hour being judged is never part of the usual.
    tail: VecDeque<HistRow>,
    watts: HashMap<String, Vec<f32>>,
    /// The active rows inside an episode that had no usual.
    held: HashMap<String, Vec<f32>>,
    /// Full rows seen, the newest 12 included.
    rows: usize,
}

struct HistRow {
    ts_ms: u64,
    dt_ms: u64,
    apps: Vec<(String, u64)>,
}

impl Usuals {
    /// `episodes`: (app, start_ms, end_ms, held to a usual); an open one ends at `u64::MAX`.
    pub fn new(row_ms: u64, now_ms: u64, episodes: Vec<(String, u64, u64, bool)>) -> Usuals {
        let since_ms = now_ms.saturating_sub(USUAL_DAYS * 86_400_000);
        let mut by_app: HashMap<String, Vec<(u64, u64, bool)>> = HashMap::new();
        for (app, start, end, had_usual) in episodes {
            if end >= since_ms {
                by_app.entry(app).or_default().push((start, end, had_usual));
            }
        }
        Usuals {
            row_ms: row_ms.max(1),
            since_ms,
            episodes: by_app,
            tail: VecDeque::new(),
            watts: HashMap::new(),
            held: HashMap::new(),
            rows: 0,
        }
    }

    /// Rows that end before this are too old to add.
    pub fn since_ms(&self) -> u64 {
        self.since_ms
    }

    /// One row: (name, mJ) for every name its lists hold (CPU, GPU and ANE added).
    pub fn add(&mut self, ts_ms: u64, dt_ms: u64, apps: Vec<(String, u64)>) {
        if ts_ms < self.since_ms || dt_ms == 0 || dt_ms < self.row_ms / 2 {
            return;
        }
        self.rows += 1;
        self.tail.push_back(HistRow { ts_ms, dt_ms, apps });
        while self.tail.len() > WINDOW_ROWS {
            let Some(row) = self.tail.pop_front() else {
                break;
            };
            for (name, mj) in row.apps {
                let w = watts(mj, row.dt_ms);
                if w < ACTIVE_W {
                    continue;
                }
                // None: outside every episode. Some(true): in one that had a usual, which wins over one that had none.
                let inside = self.episodes.get(&name).and_then(|spans| {
                    spans
                        .iter()
                        .filter(|(start, end, _)| {
                            row.ts_ms > *start && row.ts_ms.saturating_sub(row.dt_ms) < *end
                        })
                        .map(|(.., had_usual)| *had_usual)
                        .max()
                });
                match inside {
                    None => self.watts.entry(name).or_default().push(w as f32),
                    Some(false) => self.held.entry(name).or_default().push(w as f32),
                    Some(true) => {}
                }
            }
        }
    }

    /// Does the ledger hold a day of full rows?
    pub fn seasoned(&self) -> bool {
        self.rows >= DAY_ROWS
    }

    /// The usual of each app with enough active rows, for at most `MAX_USUALS` apps (the most active).
    pub fn finish(mut self) -> HashMap<String, f64> {
        // A steady new app: with a day of active rows, what it drew while noted is what it draws.
        for (name, held) in std::mem::take(&mut self.held) {
            if self.watts.get(&name).map_or(0, Vec::len) + held.len() >= DAY_ROWS {
                self.watts.entry(name).or_default().extend(held);
            }
        }
        let mut v: Vec<(String, Vec<f32>)> = self
            .watts
            .into_iter()
            .filter(|(_, w)| w.len() >= USUAL_MIN_ROWS)
            .collect();
        v.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        v.truncate(MAX_USUALS);
        v.into_iter()
            .map(|(name, mut w)| {
                w.sort_by(f32::total_cmp);
                // Nearest rank: the smallest value with at least 90 % of the rows at or under it.
                let rank = (w.len() as f64 * USUAL_PCTL).ceil() as usize;
                let u = w.get(rank.saturating_sub(1)).copied().unwrap_or(0.0);
                (name, f64::from(u))
            })
            .collect()
    }
}

mod text;
pub use text::*;

#[cfg(test)]
mod tests;
