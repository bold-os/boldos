//! The watchdog (storm S8, docs/parts/cpu.md): the ledger runs at `control` priority in the root tree, so nothing else
//! stops it, and a protected row must bound itself. A thread wakes every `CHECK_EVERY`, reads the clock and the daemon's
//! own CPU, and asks `decide`. It ends the process with exit code 70 when:
//!
//! - **it spins**: its own CPU over the last 60 s is above 25 % of one core. The ledger costs about 0.2 % of one core, so
//!   this is about 100 times its normal cost; or
//! - **it hangs**: no tick has finished for 15 minutes on the monotonic clock. The clock does not count a system sleep
//!   (`Instant` is `CLOCK_UPTIME_RAW` on macOS), so a Mac that slept for a night is not a hang.
//!
//! The supervisor restarts the row with its backoff, and repeated failures stop it (`failed`). The decision is a pure
//! function with tests; the thread only reads the clock and the CPU and calls it.

use crate::row::ticks_us;
use bold_proto::logeln;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The exit code of a watchdog stop (EX_SOFTWARE).
pub const EXIT_CODE: i32 = 70;
/// The span of the CPU rule.
pub const SPIN_WINDOW_MS: u64 = 60_000;
/// The CPU rule: more than this many percent of one core over `SPIN_WINDOW_MS`.
pub const SPIN_PERCENT: u64 = 25;
/// The hang rule: no tick finished for this long.
pub const STALL_MS: u64 = 15 * 60_000;
/// How often the thread looks.
pub const CHECK_EVERY: Duration = Duration::from_secs(10);

/// One look: the monotonic time and the daemon's own CPU so far (microseconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub at_ms: u64,
    pub cpu_us: u64,
}

/// What `decide` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    /// `cpu_us` of CPU in `wall_ms` of wall time.
    Spinning {
        cpu_us: u64,
        wall_ms: u64,
    },
    /// No tick has finished for `idle_ms`.
    Hung {
        idle_ms: u64,
    },
}

impl Verdict {
    /// The log line of a stop, or None for `Fine`.
    pub fn line(&self) -> Option<String> {
        match *self {
            Verdict::Fine => None,
            Verdict::Spinning { cpu_us, wall_ms } => Some(format!(
                "bold-cpu: watchdog: {} ms of CPU in {} s is over {SPIN_PERCENT} % of one core; exit {EXIT_CODE}",
                cpu_us / 1000,
                wall_ms / 1000
            )),
            Verdict::Hung { idle_ms } => Some(format!(
                "bold-cpu: watchdog: no tick finished for {} s; exit {EXIT_CODE}",
                idle_ms / 1000
            )),
        }
    }
}

/// The decision, pure. `history` is oldest first and ends with the look just taken; `last_tick_done_ms` is when the loop
/// last finished a tick. The CPU rule needs a baseline look at least `SPIN_WINDOW_MS` old (the youngest such), so a
/// daemon younger than that is not judged on its CPU: the start-up work (the rollup over the rows file) is not a spin.
pub fn decide(history: &[Sample], last_tick_done_ms: u64) -> Verdict {
    let Some(now) = history.last() else {
        return Verdict::Fine;
    };
    let idle_ms = now.at_ms.saturating_sub(last_tick_done_ms);
    if idle_ms > STALL_MS {
        return Verdict::Hung { idle_ms };
    }
    let base = history
        .iter()
        .rev()
        .find(|s| now.at_ms.saturating_sub(s.at_ms) >= SPIN_WINDOW_MS);
    if let Some(base) = base {
        let wall_ms = now.at_ms.saturating_sub(base.at_ms);
        let cpu_us = now.cpu_us.saturating_sub(base.cpu_us);
        // cpu / wall > SPIN_PERCENT / 100, with cpu in microseconds and wall in milliseconds.
        if u128::from(cpu_us) * 100 > u128::from(wall_ms) * 1000 * u128::from(SPIN_PERCENT) {
            return Verdict::Spinning { cpu_us, wall_ms };
        }
    }
    Verdict::Fine
}

/// The looks the thread keeps (about two windows' worth, so the baseline is 60 to 70 s old).
#[derive(Debug, Default)]
pub struct Watch {
    history: VecDeque<Sample>,
}

impl Watch {
    /// Take a look and decide.
    pub fn look(&mut self, at_ms: u64, cpu_us: u64, last_tick_done_ms: u64) -> Verdict {
        self.history.push_back(Sample { at_ms, cpu_us });
        // Keep one look older than the window (the baseline), drop the rest.
        while self.history.len() > 2
            && self.history.get(1).is_some_and(|s| {
                at_ms.saturating_sub(s.at_ms) >= SPIN_WINDOW_MS + CHECK_EVERY.as_millis() as u64
            })
        {
            self.history.pop_front();
        }
        let v: Vec<Sample> = self.history.iter().copied().collect();
        decide(&v, last_tick_done_ms)
    }
}

/// Start the thread. `done_ms` holds the monotonic time (since `epoch`) at which the loop last finished a tick. `hz` is
/// the Mach tick rate, `own_cpu_ticks` reads this process's own CPU. The thread ends the process on a verdict.
pub fn spawn(
    epoch: Instant,
    done_ms: Arc<AtomicU64>,
    hz: u64,
    own_cpu_ticks: fn() -> u64,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || {
            let mut w = Watch::default();
            loop {
                std::thread::sleep(CHECK_EVERY);
                let at_ms = u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
                let cpu_us = ticks_us(own_cpu_ticks(), hz);
                let v = w.look(at_ms, cpu_us, done_ms.load(Ordering::Relaxed));
                if let Some(line) = v.line() {
                    logeln!("{line}");
                    std::process::exit(EXIT_CODE);
                }
            }
        })
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(at_s: u64, cpu_ms: u64) -> Sample {
        Sample {
            at_ms: at_s * 1000,
            cpu_us: cpu_ms * 1000,
        }
    }

    #[test]
    fn a_daemon_at_its_normal_cost_is_fine_and_one_over_a_quarter_core_spins() {
        // 0.2 % of a core: 120 ms of CPU in 60 s.
        let calm = [s(0, 0), s(30, 60), s(60, 120)];
        assert_eq!(decide(&calm, 60_000), Verdict::Fine);
        // 30 % of a core: 18 s of CPU in 60 s.
        let hot = [s(0, 0), s(30, 9_000), s(60, 18_000)];
        assert_eq!(
            decide(&hot, 60_000),
            Verdict::Spinning {
                cpu_us: 18_000_000,
                wall_ms: 60_000
            }
        );
        // The line is exactly 25 %: 15 s in 60 s is not over it; one more millisecond is.
        assert_eq!(
            decide(&[s(0, 0), s(60, 15_000)], 60_000),
            Verdict::Fine,
            "exactly 25 % is not over"
        );
        assert_eq!(
            decide(&[s(0, 0), s(60, 15_001)], 60_000),
            Verdict::Spinning {
                cpu_us: 15_001_000,
                wall_ms: 60_000
            }
        );
    }

    #[test]
    fn a_young_daemon_is_not_judged_on_its_cpu_whatever_it_burned() {
        // 50 s old: no baseline 60 s back. The start-up work is not a spin. (Negative control for the rule above.)
        let young = [s(0, 0), s(25, 20_000), s(50, 40_000)];
        assert_eq!(decide(&young, 50_000), Verdict::Fine);
        // The same CPU read 60 s apart is a spin.
        let old = [s(0, 0), s(60, 40_000)];
        assert!(matches!(decide(&old, 60_000), Verdict::Spinning { .. }));
    }

    #[test]
    fn the_baseline_is_the_youngest_look_at_least_a_window_old() {
        // A burst long ago, then calm: the youngest look 60 s or more back is the calm one, so the old burst is not held
        // against the daemon.
        let h = [s(0, 0), s(100, 50_000), s(160, 50_100)];
        assert_eq!(decide(&h, 160_000), Verdict::Fine);
    }

    #[test]
    fn no_finished_tick_for_fifteen_minutes_is_a_hang_and_a_sleep_is_not() {
        // 15 min and 1 s since the last finished tick, on the monotonic clock.
        let h = [s(900, 0), s(910, 0)];
        assert_eq!(
            decide(&h, 9_000),
            Verdict::Hung { idle_ms: 901_000 },
            "910 s - 9 s"
        );
        // Exactly 15 min is not over.
        assert_eq!(decide(&[s(910, 0)], 10_000), Verdict::Fine);
        // A system sleep does not move the monotonic clock: the look after a night asleep is 10 s after the last, and
        // the last tick finished just before it.
        assert_eq!(decide(&[s(100, 5), s(110, 6)], 105_000), Verdict::Fine);
        // No looks: nothing to decide.
        assert_eq!(decide(&[], 0), Verdict::Fine);
    }

    #[test]
    fn the_thread_state_drops_old_looks_and_still_finds_a_spin() {
        let mut w = Watch::default();
        let mut cpu = 0;
        let mut last = Verdict::Fine;
        // 10 minutes of looks every 10 s, at 40 % of a core from the 5th minute on.
        for i in 0..60u64 {
            let t = i * 10;
            if t >= 300 {
                cpu += 4_000;
            }
            last = w.look(t * 1000, cpu * 1000, t * 1000);
            if t < 300 {
                assert_eq!(last, Verdict::Fine, "calm until 300 s (at {t} s)");
            }
        }
        assert!(matches!(last, Verdict::Spinning { .. }), "{last:?}");
        assert!(w.history.len() <= 9, "{} looks kept", w.history.len());
    }

    #[test]
    fn a_stop_says_why_in_one_line() {
        assert_eq!(Verdict::Fine.line(), None);
        let l = Verdict::Hung { idle_ms: 901_000 }.line().unwrap();
        assert!(
            l.contains("no tick finished for 901 s") && l.contains("exit 70"),
            "{l}"
        );
        let l = Verdict::Spinning {
            cpu_us: 18_000_000,
            wall_ms: 60_000,
        }
        .line()
        .unwrap();
        assert!(
            l.contains("18000 ms of CPU in 60 s") && l.contains("exit 70"),
            "{l}"
        );
    }
}
