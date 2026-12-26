//! `BOLD_TIMING=1`: a diagnostic that prints one JSON line to stderr saying where the client's time went.
//! It is off unless the variable is set (not empty, not `0`). It changes no result and no exit code.
//!
//! Every point has a wall-clock time (`*_wall_us`, microseconds since the Unix epoch, read once at the first line
//! of `main` and advanced by the monotonic clock) and an offset on the monotonic clock from that first line
//! (`*_mono_us`). An outside wrapper (`scripts/dev/client-timing.sh`) takes its own clock right before `exec`:
//! `main_entry_wall_us` minus that is the exec, dyld and process-start cost. A point the call never reached
//! (the fake helper has no socket; an error before the answer) is `null`.

use bold_proto::client::Phase;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The points, in the order the line lists them. `main_entry` is the time zero.
const POINTS: [&str; 5] = [
    "connect",
    "request_written",
    "first_byte",
    "response_complete",
    "exit",
];

#[derive(Clone, Copy)]
pub struct Timing {
    wall0_us: u64,
    mono0: Instant,
    /// Offsets from `mono0` in microseconds, indexed like `POINTS`.
    at_us: [Option<u64>; 5],
}

static STATE: Mutex<Option<Timing>> = Mutex::new(None);

/// `BOLD_TIMING` is on when it is set, not empty and not `0`.
pub fn enabled_in(value: Option<&str>) -> bool {
    matches!(value, Some(v) if !v.is_empty() && v != "0")
}

/// Call first in `main`. The wall clock is read before anything else, so the gap to the wrapper's clock holds as
/// little of our own work as possible.
pub fn start() {
    let wall = SystemTime::now();
    let mono0 = Instant::now();
    if !enabled_in(std::env::var("BOLD_TIMING").ok().as_deref()) {
        return;
    }
    let wall0_us = wall
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64);
    if let Ok(mut s) = STATE.lock() {
        *s = Some(Timing {
            wall0_us,
            mono0,
            at_us: [None; 5],
        });
    }
}

fn set(index: usize) {
    if let Ok(mut s) = STATE.lock() {
        if let Some(t) = s.as_mut() {
            t.at_us[index] = Some(t.mono0.elapsed().as_micros() as u64);
        }
    }
}

/// Record a phase of the socket call (a no-op when the diagnostic is off).
pub fn mark(p: Phase) {
    set(match p {
        Phase::Connected => 0,
        Phase::RequestWritten => 1,
        Phase::FirstByte => 2,
        Phase::ResponseComplete => 3,
    });
}

/// Call last, after the output is flushed: record the exit point and print the line to `err`.
pub fn finish(err: &mut dyn Write) {
    set(4);
    let t = STATE.lock().ok().and_then(|mut s| s.take());
    if let Some(t) = t {
        let _ = writeln!(err, "{}", line(&t));
    }
}

/// The JSON line: `main_entry_wall_us`, each point's `_wall_us`, then each point's `_mono_us`.
pub fn line(t: &Timing) -> String {
    let mut s = format!(
        "{{\"bold_timing\":1,\"pid\":{},\"main_entry_wall_us\":{}",
        std::process::id(),
        t.wall0_us
    );
    for (name, at) in POINTS.iter().zip(t.at_us) {
        match at {
            Some(us) => s.push_str(&format!(",\"{name}_wall_us\":{}", t.wall0_us + us)),
            None => s.push_str(&format!(",\"{name}_wall_us\":null")),
        }
    }
    for (name, at) in POINTS.iter().zip(t.at_us) {
        match at {
            Some(us) => s.push_str(&format!(",\"{name}_mono_us\":{us}")),
            None => s.push_str(&format!(",\"{name}_mono_us\":null")),
        }
    }
    s.push('}');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_set_and_non_zero_value_turns_it_on() {
        assert!(!enabled_in(None));
        assert!(!enabled_in(Some("")));
        assert!(!enabled_in(Some("0")));
        assert!(enabled_in(Some("1")));
    }

    #[test]
    fn the_line_lists_its_fields_in_order_and_names_a_missed_point_null() {
        let t = Timing {
            wall0_us: 1_000_000,
            mono0: Instant::now(),
            at_us: [Some(10), Some(20), Some(30), None, Some(50)],
        };
        let l = line(&t);
        let keys = [
            "\"bold_timing\"",
            "\"pid\"",
            "\"main_entry_wall_us\":1000000",
            "\"connect_wall_us\":1000010",
            "\"request_written_wall_us\":1000020",
            "\"first_byte_wall_us\":1000030",
            "\"response_complete_wall_us\":null",
            "\"exit_wall_us\":1000050",
            "\"connect_mono_us\":10",
            "\"request_written_mono_us\":20",
            "\"first_byte_mono_us\":30",
            "\"response_complete_mono_us\":null",
            "\"exit_mono_us\":50",
        ];
        let mut from = 0;
        for k in keys {
            let at = l[from..]
                .find(k)
                .unwrap_or_else(|| panic!("{k} missing or out of order in {l}"));
            from += at + k.len();
        }
        assert!(bold_proto::json::parse(&l).is_ok(), "{l}");
    }
}
