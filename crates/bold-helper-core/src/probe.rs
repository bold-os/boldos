//! Slow facts kept off the request path (`docs/history/resource-guard-full.md`, "helperd itself"). `launchctl print` can take
//! its whole 30 s timeout when launchd is busy or blocked (survival scenario 7), and `status` used to run it for the
//! lifeboat's pid on every call. Now a background thread (`probe_thread.rs`) asks launchd every `EVERY` and keeps the answer here;
//! `status` and `verify` read the answer with its age. An answer older than `STALE`, or none at all (the thread did
//! not start, or launchd never answered), reads as unknown with the reason: never as running, never as healthy.
//!
//! The supervisor's answer comes from the watchdog's own look in the guard thread (`supwatch::step`), which records
//! it here too, so `verify` reads it without a `launchctl` of its own. The answers live in the helperd's `Ctx`
//! (`GuardCounters::probe`), one cache per helperd (tests run several in one process).

use crate::exec::Outcome;
use crate::lock;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// An answer older than this is unknown.
pub const STALE: Duration = Duration::from_secs(60);
/// `launchctl print` of a label launchd does not know.
pub const NOT_FOUND: i32 = 113;

/// What one `launchctl print system/<label>` said: Ok(the pid, or None when the job is not loaded or has no
/// process), or Err(why there is no answer: a timeout, a failed start, an unexpected exit).
pub fn classify(o: &Outcome) -> Result<Option<u32>, String> {
    if let Some(e) = &o.spawn_error {
        return Err(format!("launchctl did not start: {e}"));
    }
    if o.timed_out {
        return Err("launchctl print timed out".to_string());
    }
    match o.code {
        Some(0) if o.cut() => Err(format!("launchctl print: {}", o.why())),
        Some(0) => Ok(launchd_pid(&o.stdout)),
        Some(NOT_FOUND) => Ok(None),
        Some(c) => Err(format!("launchctl print exit {c}")),
        None => Err("launchctl print was killed by a signal".to_string()),
    }
}

/// `launchctl print` text: the job's `pid = N`.
pub fn launchd_pid(text: &str) -> Option<u32> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("pid = "))
        .and_then(|p| p.trim().parse().ok())
}

/// The last answer for one label.
#[derive(Clone, Debug)]
struct Entry {
    label: String,
    /// The last good answer and when it came.
    answer: Option<(Option<u32>, Instant)>,
    /// Why the latest look gave no answer (cleared by a good one).
    error: Option<String>,
}

/// The kept answers, one per label.
#[derive(Default)]
pub struct Cache(Mutex<Vec<Entry>>);

/// What `status` and `verify` get.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
    /// launchd answered `age` ago: the pid, or None (not loaded, or no process).
    Known { pid: Option<u32>, age: Duration },
    /// No answer younger than the limit: why.
    Unknown(String),
}

/// Keep one look's result.
pub fn record(cache: &Cache, label: &str, o: &Outcome) {
    record_at(&mut lock(&cache.0), label, classify(o), Instant::now());
}

fn record_at(c: &mut Vec<Entry>, label: &str, r: Result<Option<u32>, String>, now: Instant) {
    let i = match c.iter().position(|e| e.label == label) {
        Some(i) => i,
        None => {
            c.push(Entry {
                label: label.to_string(),
                answer: None,
                error: None,
            });
            c.len() - 1
        }
    };
    match r {
        Ok(pid) => {
            c[i].answer = Some((pid, now));
            c[i].error = None;
        }
        // A failed look keeps the last good answer, which then ages out.
        Err(e) => c[i].error = Some(e),
    }
}

/// The fact for `label`, no older than `max`. Pure over the cache contents.
fn read_at(c: &[Entry], label: &str, now: Instant, max: Duration) -> Fact {
    let Some(e) = c.iter().find(|e| e.label == label) else {
        return Fact::Unknown(format!(
            "helperd has no launchd answer for {label} yet (its probe has not run)"
        ));
    };
    let last = e
        .error
        .as_deref()
        .map_or(String::new(), |x| format!(": {x}"));
    match e.answer {
        Some((pid, at)) if now.saturating_duration_since(at) <= max => Fact::Known {
            pid,
            age: now.saturating_duration_since(at),
        },
        Some((_, at)) => Fact::Unknown(format!(
            "launchd's last answer for {label} is {} s old{last}",
            now.saturating_duration_since(at).as_secs()
        )),
        None => Fact::Unknown(format!("launchd has not answered for {label}{last}")),
    }
}

/// The fact for `label`, no older than `max`. No cache (a caller outside a running helperd): unknown.
pub fn launchd(cache: Option<&Cache>, label: &str, max: Duration) -> Fact {
    match cache {
        Some(c) => read_at(&lock(&c.0), label, Instant::now(), max),
        None => Fact::Unknown("no launchd probe in this process".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(code: Option<i32>, stdout: &str) -> Outcome {
        Outcome {
            code,
            stdout: stdout.to_string(),
            ..Outcome::default()
        }
    }

    const PRINT: &str =
        "system/co.boldos.lifeboat = {\n\tactive count = 1\n\tstate = running\n\tpid = 412\n}\n";

    #[test]
    fn a_print_is_a_pid_a_not_loaded_job_is_none_and_anything_else_is_no_answer() {
        assert_eq!(classify(&out(Some(0), PRINT)), Ok(Some(412)));
        assert_eq!(
            classify(&out(Some(0), "system/x = {\n\tstate = not running\n}\n")),
            Ok(None)
        );
        assert_eq!(classify(&out(Some(113), "")), Ok(None));
        // Negative controls: none of these is "not running"; each is "no answer".
        assert!(classify(&out(Some(5), PRINT)).is_err());
        assert!(classify(&out(None, PRINT)).is_err());
        let part = Outcome {
            stdout_cut: true,
            ..out(Some(0), "system/x = {\n")
        };
        assert!(classify(&part).unwrap_err().contains("a part of"));
        let slow = Outcome {
            timed_out: true,
            stdout: PRINT.into(),
            ..Outcome::default()
        };
        assert!(classify(&slow).unwrap_err().contains("timed out"));
        let none = Outcome {
            spawn_error: Some("no such file".into()),
            ..Outcome::default()
        };
        assert!(classify(&none).is_err());
    }

    #[test]
    fn an_old_or_missing_answer_is_unknown_never_running() {
        let t = Instant::now();
        let mut c = Vec::new();
        assert!(matches!(
            read_at(&c, "l", t, STALE),
            Fact::Unknown(w) if w.contains("has not run")
        ));
        record_at(&mut c, "l", Ok(Some(7)), t);
        assert_eq!(
            read_at(&c, "l", t + Duration::from_secs(5), STALE),
            Fact::Known {
                pid: Some(7),
                age: Duration::from_secs(5)
            }
        );
        // A timeout keeps the last answer while it is young, then the fact is unknown with the reason.
        record_at(
            &mut c,
            "l",
            Err("launchctl print timed out".into()),
            t + Duration::from_secs(30),
        );
        assert!(matches!(
            read_at(&c, "l", t + Duration::from_secs(30), STALE),
            Fact::Known { pid: Some(7), .. }
        ));
        let old = read_at(&c, "l", t + STALE + Duration::from_secs(1), STALE);
        assert!(
            matches!(&old, Fact::Unknown(w) if w.contains("61 s old") && w.contains("timed out")),
            "{old:?}"
        );
        // A label that never answered is unknown, not "not loaded".
        record_at(&mut c, "m", Err("exit 5".into()), t);
        assert!(matches!(read_at(&c, "m", t, STALE), Fact::Unknown(w) if w.contains("exit 5")));
        // A good answer clears the error.
        record_at(&mut c, "m", Ok(None), t);
        assert_eq!(
            read_at(&c, "m", t, STALE),
            Fact::Known {
                pid: None,
                age: Duration::ZERO
            }
        );
    }
}
