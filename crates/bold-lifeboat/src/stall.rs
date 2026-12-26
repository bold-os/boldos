//! The lifeboat watches itself (docs/history/lifeboat-design-and-experiments.md, section 10, "Self-stall logging"): the wall time of each poll, the
//! time spent in each of its phases, and the gap between poll starts, all on the monotonic clock (`Instant`, which
//! does not advance while the Mac sleeps, so a system sleep is not a stall).
//!
//! A stall: the gap from one poll's start to the next is more than `STALL_FACTOR` times the wait the first poll chose
//! (its cadence). It is judged at the start of the late poll, so the phases it reports are those of the slow poll
//! just finished, plus `overslept`: the part of the gap that was neither that poll's work nor its planned wait (the
//! thread was not scheduled, or it waited for a page). Nothing here allocates or does I/O; the free-page count for
//! the `stall` line is read by the caller after the stall (it says how deep the pressure still is, not what it was).

use crate::buf::Buf;
use std::fmt::Write as _;

/// A gap above this many cadences is a stall.
pub const STALL_FACTOR: u64 = 2;

/// The steps of one poll, in order. `Escalate` is the pending SIGKILL check at the poll's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Escalate,
    Rules,
    Sample,
    Reserve,
    Table,
    Sensors,
    Decide,
    Signal,
    LastResort,
    Status,
}

pub const PHASES: usize = 10;
const NAMES: [&str; PHASES] = [
    "escalate",
    "rules",
    "sample",
    "reserve",
    "table",
    "sensors",
    "decide",
    "signal",
    "last-resort",
    "status",
];

impl Phase {
    pub fn name(self) -> &'static str {
        NAMES.get(self as usize).copied().unwrap_or("?")
    }
}

/// What status.json reports (`"stall"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Stalls since start.
    pub stalls: u64,
    pub last_gap_ms: u64,
    pub max_gap_ms: u64,
    /// The longest poll (its own work, without the wait).
    pub max_poll_ms: u64,
    /// Monotonic ms of the last stall (0: none).
    pub last_stall_mono: u64,
}

impl Stats {
    /// `{"count":N,"last_gap_ms":N,"max_gap_ms":N,"max_poll_ms":N,"last_stall_mono":N}`.
    pub fn write_json<const N: usize>(&self, b: &mut Buf<N>) {
        let _ = write!(
            b,
            "{{\"count\":{},\"last_gap_ms\":{},\"max_gap_ms\":{},\"max_poll_ms\":{},\"last_stall_mono\":{}}}",
            self.stalls, self.last_gap_ms, self.max_gap_ms, self.max_poll_ms, self.last_stall_mono
        );
    }
}

/// One stall, for the `stall` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub gap_ms: u64,
    pub cadence_ms: u64,
    /// The slow poll's own work.
    pub poll_ms: u64,
    /// gap - poll - cadence (0 when the poll's work explains the gap).
    pub overslept_ms: u64,
    pub phases_ms: [u64; PHASES],
    /// Time inside the log calls during that poll (it overlaps the phases).
    pub log_ms: u64,
    /// Time in the statvfs and ballast stat calls (inside `sample`).
    pub disk_stat_ms: u64,
}

impl Report {
    /// The slowest phase, or `overslept` when the gap is mostly outside the poll's work.
    pub fn slowest(&self) -> (&'static str, u64) {
        let mut best = ("none", 0u64);
        for (i, ms) in self.phases_ms.iter().enumerate() {
            if *ms > best.1 {
                best = (NAMES.get(i).copied().unwrap_or("?"), *ms);
            }
        }
        if self.overslept_ms > best.1 {
            best = ("overslept", self.overslept_ms);
        }
        best
    }

    /// The line's reason: `gap 9000 ms (cadence 2000 ms, 4.5x); slowest: table 8500 ms; poll 8600 ms, overslept
    /// 0 ms; phases: ...; log calls 3 ms; disk stat 1 ms; free pages 885, wanted 3108`.
    pub fn write<const N: usize>(&self, b: &mut Buf<N>, free: Option<i64>, wanted: Option<i64>) {
        b.clear();
        let tenths = self
            .gap_ms
            .saturating_mul(10)
            .checked_div(self.cadence_ms.max(1))
            .unwrap_or(0);
        let (name, ms) = self.slowest();
        let _ = write!(
            b,
            "gap {} ms (cadence {} ms, {}.{}x); slowest: {name} {ms} ms; poll {} ms, overslept {} ms; phases:",
            self.gap_ms,
            self.cadence_ms,
            tenths / 10,
            tenths % 10,
            self.poll_ms,
            self.overslept_ms
        );
        for (i, ms) in self.phases_ms.iter().enumerate() {
            let _ = write!(b, " {} {ms}", NAMES.get(i).copied().unwrap_or("?"));
        }
        let _ = write!(
            b,
            "; log calls {} ms; disk stat {} ms; free pages ",
            self.log_ms, self.disk_stat_ms
        );
        let _ = match free {
            Some(v) => write!(b, "{v}"),
            None => write!(b, "unknown"),
        };
        let _ = match wanted {
            Some(v) => write!(b, ", wanted {v}"),
            None => write!(b, ", wanted unknown"),
        };
    }
}

/// The detector. Every time is monotonic ms from the caller's clock (tests pass numbers).
#[derive(Clone, Debug, Default)]
pub struct Stall {
    poll_start: Option<u64>,
    lap_at: u64,
    phases_ms: [u64; PHASES],
    poll_ms: u64,
    /// The wait chosen at the end of the last poll (0: none yet).
    cadence_ms: u64,
    log_ms: u64,
    disk_stat_ms: u64,
    pub stats: Stats,
}

/// Is a gap a stall at this cadence? Pure; a cadence of 0 (no poll yet) never is.
pub fn is_stall(gap_ms: u64, cadence_ms: u64) -> bool {
    cadence_ms > 0 && gap_ms > cadence_ms.saturating_mul(STALL_FACTOR)
}

impl Stall {
    /// A poll starts at `now`. Returns the stall the gap since the last poll's start shows, if any (the phases are
    /// the last poll's), then resets the phases for this poll.
    pub fn begin(&mut self, now: u64) -> Option<Report> {
        let mut out = None;
        if let Some(prev) = self.poll_start {
            let gap = now.saturating_sub(prev);
            self.stats.last_gap_ms = gap;
            self.stats.max_gap_ms = self.stats.max_gap_ms.max(gap);
            if is_stall(gap, self.cadence_ms) {
                self.stats.stalls = self.stats.stalls.saturating_add(1);
                self.stats.last_stall_mono = now;
                out = Some(Report {
                    gap_ms: gap,
                    cadence_ms: self.cadence_ms,
                    poll_ms: self.poll_ms,
                    overslept_ms: gap
                        .saturating_sub(self.poll_ms)
                        .saturating_sub(self.cadence_ms),
                    phases_ms: self.phases_ms,
                    log_ms: self.log_ms,
                    disk_stat_ms: self.disk_stat_ms,
                });
            }
        }
        self.poll_start = Some(now);
        self.lap_at = now;
        self.phases_ms = [0; PHASES];
        self.poll_ms = 0;
        self.log_ms = 0;
        self.disk_stat_ms = 0;
        out
    }

    /// The time since the last lap (or the poll's start) was spent in `p`.
    pub fn lap(&mut self, p: Phase, now: u64) {
        let d = now.saturating_sub(self.lap_at);
        if let Some(x) = self.phases_ms.get_mut(p as usize) {
            *x = x.saturating_add(d);
        }
        self.lap_at = now;
    }

    /// The poll's work ended at `now`; it will wait `wait_ms` before the next. `log_us`: time inside the log calls;
    /// `disk_stat_ms`: time in statvfs and the ballast stat.
    pub fn end(&mut self, now: u64, wait_ms: u64, log_us: u64, disk_stat_ms: u64) {
        self.poll_ms = now.saturating_sub(self.poll_start.unwrap_or(now));
        self.stats.max_poll_ms = self.stats.max_poll_ms.max(self.poll_ms);
        self.cadence_ms = wait_ms;
        self.log_ms = log_us.checked_div(1000).unwrap_or(0);
        self.disk_stat_ms = disk_stat_ms;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_over_twice_the_cadence_is_a_stall_and_at_or_under_it_is_not() {
        assert!(!is_stall(4000, 2000), "exactly 2x is not a stall");
        assert!(is_stall(4001, 2000));
        assert!(!is_stall(2100, 2000), "a normal poll");
        assert!(!is_stall(1_000_000, 0), "no cadence yet: never");
    }

    #[test]
    fn the_report_names_the_slow_phase_of_the_poll_that_was_slow() {
        let mut s = Stall::default();
        assert!(s.begin(1000).is_none(), "the first poll has no gap");
        s.lap(Phase::Rules, 1001);
        s.lap(Phase::Table, 1010);
        s.end(1012, 2000, 500, 0);
        // A normal gap: no report (negative control).
        assert!(s.begin(3020).is_none());
        assert_eq!(s.stats.stalls, 0);
        // This poll's table read takes 9 s (a page wait inside kern.proc.all).
        s.lap(Phase::Sample, 3021);
        s.lap(Phase::Table, 12_021);
        s.end(12_030, 2000, 4000, 1);
        let r = s.begin(14_040).unwrap();
        assert_eq!(r.gap_ms, 11_020);
        assert_eq!(r.slowest(), ("table", 9000));
        assert_eq!((r.poll_ms, r.overslept_ms, r.log_ms), (9010, 10, 4));
        assert_eq!(s.stats.stalls, 1);
        assert_eq!(s.stats.max_gap_ms, 11_020);
        assert_eq!(s.stats.max_poll_ms, 9010);
        let mut b: Buf<1024> = Buf::default();
        r.write(&mut b, Some(885), None);
        let t = b.as_str();
        assert!(
            t.starts_with("gap 11020 ms (cadence 2000 ms, 5.5x); slowest: table 9000 ms"),
            "{t}"
        );
        assert!(t.contains("free pages 885, wanted unknown"), "{t}");
        // A short poll then a long sleep: the gap is outside the poll's work.
        s.end(14_041, 2000, 0, 0);
        let r = s.begin(30_000).unwrap();
        assert_eq!(r.slowest().0, "overslept");
        assert_eq!(r.overslept_ms, 30_000 - 14_040 - 1 - 2000);
        assert_eq!(s.stats.stalls, 2);
    }

    #[test]
    fn the_status_json_parses() {
        let mut b: Buf<256> = Buf::default();
        Stats {
            stalls: 2,
            last_gap_ms: 5,
            max_gap_ms: 9,
            max_poll_ms: 3,
            last_stall_mono: 7,
        }
        .write_json(&mut b);
        let v = bold_proto::json::parse(b.as_str()).unwrap();
        assert_eq!(v.num_of("count"), Some(2.0));
        assert_eq!(v.num_of("max_gap_ms"), Some(9.0));
    }
}
