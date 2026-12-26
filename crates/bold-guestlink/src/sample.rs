//! The process sample behind `top`: the busiest processes by name, over the time between two samples. Names only.

use crate::report::clean_name;
use bold_proto::guestlink::{ProcState, TopProc, TOP_MAX};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One process at one sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub pid: i32,
    pub start_us: u64,
    pub name: String,
    /// The process's own CPU, Mach ticks.
    pub ticks: u64,
    pub mb: u32,
    /// In the background band (what a demotion does).
    pub bg: bool,
}

/// The busiest `TOP_MAX` by CPU over `elapsed_ms`, as a percent of one core (180 is a core and four fifths). A process
/// that is new since `prev` counts all its ticks. A row at 0 % is left out. Ties go to the lower pid. Pure.
pub fn rank(prev: &Ticks, cur: &[Row], elapsed_ms: u64, hz: u64) -> Vec<TopProc> {
    let per = u128::from(hz).saturating_mul(u128::from(elapsed_ms));
    if per == 0 {
        return Vec::new();
    }
    let mut v: Vec<(u32, i32, &Row)> = cur
        .iter()
        .filter_map(|r| {
            let before = prev.get(&(r.pid, r.start_us)).copied().unwrap_or(0);
            let d = u128::from(r.ticks.saturating_sub(before));
            let pct = u32::try_from(d.saturating_mul(100_000) / per).unwrap_or(u32::MAX);
            (pct > 0).then_some((pct, r.pid, r))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    v.into_iter()
        .filter_map(|(pct, _, r)| {
            Some(TopProc {
                name: clean_name(&r.name)?,
                cpu_pct: pct,
                mb: r.mb,
                state: if r.bg {
                    ProcState::Demoted
                } else {
                    ProcState::None
                },
            })
        })
        .take(TOP_MAX)
        .collect()
}

/// Read every process (the process table, then rusage per pid). A process that goes away mid-read is skipped.
pub fn take() -> Vec<Row> {
    let Some(rows) = bold_sys::proc_table() else {
        return Vec::new();
    };
    rows.into_iter()
        .filter(|r| r.pid > 0 && r.stat != 5)
        .filter_map(|r| {
            let u = bold_sys::usage(r.pid)?;
            Some(Row {
                pid: r.pid,
                start_us: r.start_us,
                name: r.comm,
                ticks: u.own_cpu_ticks,
                mb: u32::try_from(u.footprint >> 20).unwrap_or(u32::MAX),
                bg: bold_sys::is_background(r.pid) == Some(true),
            })
        })
        .collect()
}

fn keyed(rows: &[Row]) -> Ticks {
    rows.iter()
        .map(|r| ((r.pid, r.start_us), r.ticks))
        .collect()
}

/// (pid, start time) to the ticks at a sample.
type Ticks = HashMap<(i32, u64), u64>;

/// Keeps the last sample so an exchange needs no wait: the host asks every few seconds.
#[derive(Default)]
pub struct Sampler {
    last: Option<(Instant, Ticks)>,
}

/// A last sample older than this is not used (a pause, a clock jump): the sampler waits and takes a new one.
const MAX_AGE: Duration = Duration::from_secs(120);
/// A last sample younger than this is too short to divide by.
const MIN_AGE: Duration = Duration::from_millis(1000);
/// The wait for a first sample.
const GAP: Duration = Duration::from_millis(300);

impl Sampler {
    /// The `top` list now. The first call (or one after a long pause) takes two samples `GAP` apart.
    pub fn top(&mut self) -> Vec<TopProc> {
        let hz = bold_sys::timebase_hz().unwrap_or(0);
        let usable = self
            .last
            .take()
            .filter(|(at, _)| (MIN_AGE..=MAX_AGE).contains(&at.elapsed()));
        let (at, before) = match usable {
            Some(x) => x,
            None => {
                let first = take();
                let at = Instant::now();
                std::thread::sleep(GAP);
                (at, keyed(&first))
            }
        };
        let now = take();
        let elapsed = u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let out = rank(&before, &now, elapsed, hz);
        self.last = Some((Instant::now(), keyed(&now)));
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn row(pid: i32, name: &str, ticks: u64, bg: bool) -> Row {
        Row {
            pid,
            start_us: 7,
            name: name.into(),
            ticks,
            mb: 10,
            bg,
        }
    }

    #[test]
    fn the_top_is_by_cpu_over_the_interval_with_names_only() {
        let hz = 24_000_000u64;
        // 2 s: 2 cores' worth of ticks is 200 %, one core 100 %.
        let two_s = hz * 2;
        let prev: HashMap<_, _> = [((1, 7), 1000u64), ((2, 7), 0)].into();
        let cur = [
            row(1, "idle", 1000, false),
            row(2, "spin", two_s, true),
            row(3, "new", two_s * 2, false), // not in prev: all its ticks count
            row(4, "/odd/na\u{e9}me", two_s / 2, false),
            row(5, "other", two_s / 2, false),
        ];
        let t = rank(&prev, &cur, 2000, hz);
        let got: Vec<_> = t
            .iter()
            .map(|p| (p.name.as_str(), p.cpu_pct, p.state))
            .collect();
        assert_eq!(
            got,
            [
                ("new", 200, ProcState::None),
                ("spin", 100, ProcState::Demoted),
                ("?odd?na?me", 50, ProcState::None),
                ("other", 50, ProcState::None),
            ],
            "idle (0 %) is left out; ties go to the lower pid; a name is cleaned"
        );
        // At most TOP_MAX.
        let many: Vec<Row> = (10..30).map(|i| row(i, "p", two_s, false)).collect();
        assert_eq!(rank(&HashMap::new(), &many, 2000, hz).len(), TOP_MAX);
        // Negative controls: no interval, no clock rate: nothing (never a division by zero).
        assert!(rank(&prev, &cur, 0, hz).is_empty());
        assert!(rank(&prev, &cur, 2000, 0).is_empty());
        // A pid reused with another start time is a new process, not a negative delta.
        let reused: HashMap<_, _> = [((2, 8), u64::MAX)].into();
        assert_eq!(
            rank(&reused, &[row(2, "spin", two_s, false)], 2000, hz).len(),
            1
        );
    }

    #[test]
    fn a_live_sample_sees_this_process() {
        let rows = take();
        assert!(!rows.is_empty());
        assert!(rows.iter().any(|r| r.pid == std::process::id() as i32));
        // The sampler returns without panicking and within the list limit.
        let mut s = Sampler::default();
        assert!(s.top().len() <= TOP_MAX);
        assert!(s.top().len() <= TOP_MAX);
    }
}
