//! The reader of a ledger folder: `bold-cpu report` and `boldos cpu` ask the same question of the same files, so the
//! question lives here once. It reads `cpu.jsonl` (rows) or `cpu-daily.jsonl` (days) and builds the `Report`.

use crate::report::{self, Report};
use crate::{rollup, store};
use std::path::Path;

/// The span a reader asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    /// The rows that ended in the last N hours.
    Hours(u64),
    /// The last N complete days of the daily rollup.
    Days(u64),
}

impl Span {
    /// `--hours` and `--days` as a span: at most one of them; none is the last 24 hours.
    pub fn from_flags(hours: Option<u64>, days: Option<u64>) -> Result<Span, String> {
        match (hours, days) {
            (Some(_), Some(_)) => Err("give --hours or --days, not both".to_string()),
            (None, Some(d)) => Ok(Span::Days(d)),
            (Some(h), None) => Ok(Span::Hours(h)),
            (None, None) => Ok(Span::Hours(24)),
        }
    }
}

/// What the folder says over `span`. `Ok(None)` when there is nothing to say yet (no row, or no complete day): not a
/// fault, the ledger writes its first row five minutes after it starts. `now_ms` is the wall clock, for the hours.
pub fn report(dir: &Path, span: Span, now_ms: u64) -> Option<Report> {
    match span {
        Span::Days(days) => {
            let all = rollup::read_days(dir);
            (!all.is_empty())
                .then(|| report::from_days(&all, usize::try_from(days).unwrap_or(usize::MAX)))
        }
        Span::Hours(hours) => {
            let rows = store::read_rows(dir);
            (!rows.is_empty()).then(|| report::from_rows(&rows, now_ms, hours))
        }
    }
}

/// The sentence for an empty answer.
pub fn nothing_yet(span: Span) -> String {
    match span {
        Span::Days(_) => format!(
            "no complete day in {} yet (a day is rolled up after it ends); try --hours",
            store::DAILY
        ),
        Span::Hours(_) => format!("no row in {} yet", store::CPU.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flags_make_one_span() {
        assert_eq!(Span::from_flags(None, None), Ok(Span::Hours(24)));
        assert_eq!(Span::from_flags(Some(3), None), Ok(Span::Hours(3)));
        assert_eq!(Span::from_flags(None, Some(7)), Ok(Span::Days(7)));
        assert!(Span::from_flags(Some(3), Some(7)).is_err());
    }

    #[test]
    fn an_empty_folder_has_nothing_to_say_and_says_which_file() {
        let d = std::env::temp_dir().join(format!("bcpu-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(report(&d, Span::Hours(24), 1).is_none());
        assert!(report(&d, Span::Days(7), 1).is_none());
        assert!(nothing_yet(Span::Hours(1)).contains(store::CPU.name));
        assert!(nothing_yet(Span::Days(1)).contains(store::DAILY));
        let _ = std::fs::remove_dir_all(&d);
    }
}
