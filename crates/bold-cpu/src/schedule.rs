//! The loop's schedule, as one pure function. All times are milliseconds on the monotonic clock (`Instant`, which does not
//! count a system sleep), counted from the daemon's start.
//!
//! The rule that matters in a storm: **the loop never bursts to catch up.** A tick that starts late (the Mac was stalled,
//! the disk blocked a write, the process was stopped) runs once, and the schedule starts over from it. The CPU time that
//! the late tick did not read is lost to nothing: the kernel's counters keep adding up, and the next read gets the whole
//! total (docs/parts/cpu.md, "Storms"). A burst of catch-up sweeps would only add load to a Mac that is already in trouble.

/// What to do after a tick: how long to wait, and when the next tick is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Next {
    /// 0 when the next tick is already due (the tick overran its slot).
    pub wait_ms: u64,
    /// When the next tick is due. The loop measures the lag of that tick against it.
    pub due_ms: u64,
}

/// The tick that was due at `due` started at `started` and finished at `finished`. Its successor is due one `period`
/// after `due`, so the cadence does not drift by the jitter of each wake-up. When the tick started a whole period or more
/// late, the grid is dropped and the successor is due one period after `started`: the ticks that were missed are not run.
pub fn step(due: u64, started: u64, finished: u64, period: u64) -> Next {
    let period = period.max(1);
    let base = if started.saturating_sub(due) >= period {
        started
    } else {
        due
    };
    let next = base.saturating_add(period);
    Next {
        wait_ms: next.saturating_sub(finished),
        due_ms: next,
    }
}

/// How late a tick started, in milliseconds (0 when it started on time or early).
pub fn lag_ms(due: u64, started: u64) -> u64 {
    started.saturating_sub(due)
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = 5_000;

    #[test]
    fn an_on_time_tick_waits_out_its_slot_and_the_grid_does_not_drift() {
        // Due at 0, started 3 ms late, 20 ms of work: the next is due at 5000 (not 5003), and the wait is the rest.
        assert_eq!(
            step(0, 3, 23, P),
            Next {
                wait_ms: P - 23,
                due_ms: P
            }
        );
        assert_eq!(lag_ms(0, 3), 3);
        // Early (a clock that reads before the due time) is no lag.
        assert_eq!(lag_ms(100, 90), 0);
    }

    #[test]
    fn a_tick_that_overran_its_slot_is_followed_at_once_and_once() {
        // 40 s of work in a 5 s slot (a write blocked): the next is due now, with no wait.
        let n = step(0, 0, 40_000, P);
        assert_eq!(
            n,
            Next {
                wait_ms: 0,
                due_ms: P
            }
        );
        // That next tick starts at 40 s, 35 s late; its lag is the truth, and the one after it is a period later.
        assert_eq!(lag_ms(n.due_ms, 40_000), 35_000);
        let n2 = step(n.due_ms, 40_000, 40_020, P);
        assert_eq!(
            n2,
            Next {
                wait_ms: P - 20,
                due_ms: 45_000
            }
        );
    }

    /// A clock for the loop: a stall (a stopped process, a frozen Mac) holds every wake-up inside it until it ends.
    fn run(stall: Option<(u64, u64)>, work_ms: u64, until_ms: u64) -> Vec<(u64, u64)> {
        let (mut due, mut now) = (0u64, 0u64);
        let mut ticks = Vec::new();
        while now < until_ms {
            if let Some((from, to)) = stall {
                if now >= from && now < to {
                    now = to;
                }
            }
            let started = now;
            ticks.push((started, lag_ms(due, started)));
            let finished = started + work_ms;
            let n = step(due, started, finished, P);
            now = finished + n.wait_ms;
            due = n.due_ms;
        }
        ticks
    }

    #[test]
    fn a_tick_hours_late_gives_one_tick_not_a_burst() {
        let hours3 = 3 * 3_600_000;
        // The loop is frozen from 12 s to 3 h 12 s (the process was stopped, the Mac was swamped).
        let ticks = run(Some((12_000, 12_000 + hours3)), 20, hours3 + 60_000);
        // The ticks before the freeze: 0, 5000, 10000. After it, exactly one tick starts at the end of the freeze, with
        // the stall as its lag, and every later tick is one period apart (a catch-up burst would start many at once).
        let after: Vec<&(u64, u64)> = ticks.iter().filter(|(t, _)| *t >= 12_000).collect();
        assert_eq!(
            after.first().map(|(t, l)| (*t, *l)),
            Some((12_000 + hours3, hours3 - 3_000)),
            "the first tick after the freeze is due at 15 s and starts at its end"
        );
        let starts: Vec<u64> = after.iter().map(|(t, _)| *t).collect();
        for w in starts.windows(2) {
            assert!(w[1] - w[0] >= P - 20, "a burst: {} then {}", w[0], w[1]);
        }
        // Over the 60 s after the freeze: at most 13 ticks (60 s / 5 s, plus one), never the 2160 a catch-up would run.
        assert!(after.len() <= 13, "{} ticks after the freeze", after.len());
        // Negative control: with no freeze the same run has no lag at all, so the lag above is the freeze.
        let calm = run(None, 20, 60_000);
        assert!(calm.iter().all(|(_, l)| *l == 0), "{calm:?}");
    }

    #[test]
    fn a_zero_period_cannot_spin_at_zero_wait() {
        // A period of 0 is read as 1 ms: the due time still moves forward.
        assert!(step(10, 10, 10, 0).due_ms > 10);
    }
}
