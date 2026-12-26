//! Rate-limited error reports (`docs/parts/guard.md`): a failed `accept` or a failed thread spawn is reported
//! at once, then at most once per `ERROR_REPORT_EVERY` with the count since. `thread_failed` is the one report
//! every place that spawns a thread uses (the server, the snapshot worker), behind one shared rate limit.

use crate::Ctx;
use bold_proto::json;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// At most one `guard.accept.error` or `guard.thread.failed` event (and log line) per this long; each carries the
/// count since the last one.
pub const ERROR_REPORT_EVERY: Duration = Duration::from_secs(60);

/// A rate-limited error report: the first now, then at most one per `ERROR_REPORT_EVERY`, with the count since.
#[derive(Default)]
pub struct Reporter {
    last: Option<Instant>,
    since: u64,
}

impl Reporter {
    /// Count one error; Some(count since the last report) when this one should be reported.
    pub fn hit(&mut self, now: Instant) -> Option<u64> {
        self.since += 1;
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < ERROR_REPORT_EVERY)
        {
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.since))
    }
}

/// Report a failed thread spawn, rate-limited across every place that spawns: event
/// `guard.thread.failed {what, error, count}`.
pub fn thread_failed(ctx: &Ctx, what: &str, e: &std::io::Error) {
    ctx.guard.no_thread.fetch_add(1, Ordering::Relaxed);
    let Some(count) = crate::lock(&THREAD_REPORTS).0.hit(Instant::now()) else {
        return;
    };
    bold_proto::logeln!("bold-helperd: no thread for {what}: {e} ({count} since the last report)");
    ctx.event(
        "guard.thread.failed",
        bold_proto::event::Sev::Error,
        &format!("no thread could be started for {what}: {e}"),
        None,
        json::obj(vec![
            ("what", json::s(what)),
            ("error", json::s(&e.to_string())),
            ("count", json::n(count as f64)),
        ]),
        None,
    );
}

/// The rate limit of `guard.thread.failed`, shared by every place that spawns.
#[derive(Default)]
pub struct ThreadReports(Reporter);

static THREAD_REPORTS: Mutex<ThreadReports> = Mutex::new(ThreadReports(Reporter {
    last: None,
    since: 0,
}));
