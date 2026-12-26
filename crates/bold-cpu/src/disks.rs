//! The host's disk totals, for the `io` block's identity: the guard's wear monitor samples the physical disks every 60 s
//! and writes `<sup>/disks-status.json` (`sinceBootWrittenBytes`, `sinceBootReadBytes`, `sampledAtMs` per disk). The
//! ledger reads that file at each pass: no FFI and no child process. The total is up to a minute old; the row says when it
//! was taken. Pure parsing plus one file read.

use bold_proto::json::{self, Value};
use std::collections::HashMap;
use std::path::Path;

/// A sample older than this is not used (the guard writes every 60 s; three missed samples is a stopped guard).
pub const STALE_MS: u64 = 180_000;

/// One reading of the file: when it was taken, and each attached disk's counters since its driver attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevSample {
    pub at_ms: u64,
    /// (disk id, bytes read, bytes written).
    pub disks: Vec<(String, u64, u64)>,
}

/// The sample in the text of `disks-status.json`. None when it is not that file, has no `sampledAtMs`, or no attached disk
/// has both counters (a guard from before 2026-12-19 has no read counter: then there is no read total and no sample).
pub fn parse(text: &str) -> Option<DevSample> {
    let v = json::parse(text.lines().next().unwrap_or("")).ok()?;
    let at = v.num_of("sampledAtMs").filter(|x| *x > 0.0)? as u64;
    let mut disks = Vec::new();
    for d in v.get("disks")?.as_arr()? {
        if d.field("attached").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let (Some(id), Some(w), Some(r)) = (
            d.str_of("id"),
            d.num_of("sinceBootWrittenBytes").filter(|x| *x >= 0.0),
            d.num_of("sinceBootReadBytes").filter(|x| *x >= 0.0),
        ) else {
            continue;
        };
        disks.push((id, r as u64, w as u64));
    }
    (!disks.is_empty()).then_some(DevSample { at_ms: at, disks })
}

/// The file's sample, or None (missing, unreadable, not the file).
pub fn read(path: &Path) -> Option<DevSample> {
    parse(&std::fs::read_to_string(path).ok()?)
}

/// What the host's disks did between two samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevDelta {
    pub read: u64,
    pub written: u64,
    /// When the newer sample was taken.
    pub at_ms: u64,
}

/// The last sample, to difference against. A disk that is new is a baseline only; one whose counter went down was attached
/// again (its counters restarted), so the new value is all new; a disk that is gone counts nothing.
#[derive(Default)]
pub struct DevBase {
    last: Option<DevSample>,
}

impl DevBase {
    /// Forget the last sample (a restart of the ledger: the next sample is a baseline).
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// When the base sample was taken.
    pub fn at_ms(&self) -> Option<u64> {
        self.last.as_ref().map(|s| s.at_ms)
    }

    /// Feed a new sample (None: no usable file). `now_ms` is the pass's clock: a sample older than `STALE_MS` is not
    /// used, and the base is dropped, so the next sample is a baseline, not a delta over the gap. Some(delta) when there
    /// was a base to difference against.
    pub fn feed(&mut self, now_ms: u64, s: Option<DevSample>) -> Option<DevDelta> {
        let fresh = s.filter(|s| {
            s.at_ms <= now_ms.saturating_add(STALE_MS) && now_ms.saturating_sub(s.at_ms) <= STALE_MS
        });
        let Some(new) = fresh else {
            self.last = None;
            return None;
        };
        let out = self.last.as_ref().map(|old| {
            let was: HashMap<&str, (u64, u64)> = old
                .disks
                .iter()
                .map(|(i, r, w)| (i.as_str(), (*r, *w)))
                .collect();
            let (mut read, mut written) = (0u64, 0u64);
            for (id, r, w) in &new.disks {
                if let Some((or, ow)) = was.get(id.as_str()) {
                    read = read.saturating_add(if r >= or { r - or } else { *r });
                    written = written.saturating_add(if w >= ow { w - ow } else { *w });
                }
            }
            DevDelta {
                read,
                written,
                at_ms: new.at_ms,
            }
        });
        self.last = Some(new);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(at: u64, disks: &[(&str, Option<u64>, Option<u64>, bool)]) -> String {
        let d: Vec<String> = disks
            .iter()
            .map(|(id, r, w, att)| {
                let n = |x: &Option<u64>| x.map_or("null".to_string(), |v| v.to_string());
                format!(
                    r#"{{"id":"{id}","attached":{att},"sinceBootReadBytes":{},"sinceBootWrittenBytes":{},"rate7":null}}"#,
                    n(r),
                    n(w)
                )
            })
            .collect();
        format!(
            r#"{{"sampledAtMs":{at},"smartctl":null,"disks":[{}]}}"#,
            d.join(",")
        )
    }

    fn sample(at: u64, disks: &[(&str, u64, u64)]) -> DevSample {
        DevSample {
            at_ms: at,
            disks: disks
                .iter()
                .map(|(i, r, w)| ((*i).to_string(), *r, *w))
                .collect(),
        }
    }

    #[test]
    fn the_guards_file_parses_and_a_disk_without_both_counters_is_left_out() {
        let t = text(
            5_000,
            &[
                ("a", Some(10), Some(20), true),
                ("b", None, Some(5), true),
                ("c", Some(1), Some(2), false),
            ],
        );
        assert_eq!(parse(&t), Some(sample(5_000, &[("a", 10, 20)])));
        // A guard from before 2026-12-19 has no read counter: no sample at all.
        assert_eq!(parse(&text(5_000, &[("a", None, Some(20), true)])), None);
        assert_eq!(parse("nothing"), None);
        assert_eq!(parse(r#"{"disks":[]}"#), None);
    }

    #[test]
    fn deltas_are_summed_over_disks_with_new_disks_as_baselines_and_restarted_counters_whole() {
        let mut b = DevBase::default();
        assert_eq!(
            b.feed(
                1_000,
                Some(sample(1_000, &[("a", 100, 1000), ("b", 5, 50)]))
            ),
            None,
            "the first is a baseline"
        );
        // a grew, b's driver attached again (counters restarted lower), c is new.
        let d = b
            .feed(
                2_000,
                Some(sample(
                    2_000,
                    &[("a", 150, 1300), ("b", 2, 10), ("c", 9, 9)],
                )),
            )
            .unwrap();
        assert_eq!((d.read, d.written, d.at_ms), (50 + 2, 300 + 10, 2_000));
        // The same sample again (the guard has not sampled): nothing grew.
        let d = b
            .feed(
                2_500,
                Some(sample(
                    2_000,
                    &[("a", 150, 1300), ("b", 2, 10), ("c", 9, 9)],
                )),
            )
            .unwrap();
        assert_eq!((d.read, d.written), (0, 0));
        // c is counted from now on; a vanished disk counts nothing.
        let d = b
            .feed(
                3_000,
                Some(sample(3_000, &[("a", 160, 1310), ("c", 19, 29)])),
            )
            .unwrap();
        assert_eq!((d.read, d.written), (10 + 10, 10 + 20));
    }

    #[test]
    fn a_stale_or_missing_sample_drops_the_base_so_a_gap_is_never_booked_as_one_window() {
        let mut b = DevBase::default();
        b.feed(1_000, Some(sample(1_000, &[("a", 1, 1)])));
        assert_eq!(
            b.feed(1_000 + STALE_MS + 1, Some(sample(1_000, &[("a", 99, 99)]))),
            None,
            "stale"
        );
        assert_eq!(b.at_ms(), None);
        // The next fresh sample is a baseline, then a delta.
        assert_eq!(
            b.feed(300_000, Some(sample(300_000, &[("a", 100, 100)]))),
            None
        );
        assert_eq!(b.feed(330_000, None), None, "a missing file");
        assert_eq!(
            b.feed(360_000, Some(sample(360_000, &[("a", 110, 120)]))),
            None,
            "baseline again"
        );
        assert_eq!(
            b.feed(390_000, Some(sample(390_000, &[("a", 111, 125)])))
                .map(|d| (d.read, d.written)),
            Some((1, 5))
        );
        // Negative control: a sample just inside the limit is used.
        let mut c = DevBase::default();
        c.feed(0, Some(sample(0, &[("a", 1, 1)])));
        assert!(c.feed(STALE_MS, Some(sample(0, &[("a", 2, 3)]))).is_some());
    }
}
