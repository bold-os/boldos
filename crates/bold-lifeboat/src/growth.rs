//! The footprint readings of the last-resort order (`crate::decide::last_resort_grower`): did a process, or a process
//! group, grow fast over the last seconds? For every uid, unlike `Proc::growth` (the uids in scope, one 30 s window).
//! `World::fill_table` reads every footprint on the polls that `Engine::reading_due` names, only while the runaway gate
//! is open. `table::read_footprints` carries the readings between polls. Pure.

/// The least time between two readings: 3 polls at the watch cadence, as the swap growth (`decide::LR_GROWTH_POLLS`).
pub const GAP_MS: u64 = 6_000;
/// A reading older than this says nothing about now (the gate was closed, or the poll loop stood still): start again.
pub const MAX_AGE_MS: u64 = 30_000;
/// The steps kept.
const KEEP: usize = 4;
/// A grower grew fast in this many of the `KEEP` steps. Three, so one jump shorter than `GAP_MS` (a small model load)
/// never counts: it touches at most two steps. Not all four: a process that waits on a page stands still for a while.
const FAST_STEPS: usize = 3;
/// "Fast", in MB per minute: the default line of the runaway rule (`runaway_growth_mb_min`).
const FAST_MB_MIN: u64 = 1536;
/// The role uids together did not grow when none of this many last steps, nor the time since, shows `FLAT_BYTES`.
pub const FLAT_STEPS: usize = 3;
/// So many readings in a row can name a grower: `FAST_STEPS` and `FLAT_STEPS` steps, and the first has nothing to compare.
pub const KNOWN_READINGS: u32 = 4;
pub const FLAT_BYTES: i64 = 32 << 20;

/// The change from one reading to the next. `ms` 0: the first reading, with nothing to compare; `grew` is then the whole
/// footprint, which counts as growth of a role uid and never as a fast step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Step {
    grew: i64,
    ms: u32,
}

/// The last readings of one process or one process group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Readings {
    /// The footprint at the last reading; 0: none.
    last: u64,
    /// Newest first.
    steps: [Step; KEEP],
}

fn diff(now: u64, then: u64) -> i64 {
    let mag = |a: u64, b: u64| i64::try_from(a.saturating_sub(b)).unwrap_or(i64::MAX);
    mag(now, then).saturating_sub(mag(then, now))
}

fn fast_bytes(ms: u64) -> i64 {
    let b = FAST_MB_MIN.saturating_mul(1 << 20).saturating_mul(ms) / 60_000;
    i64::try_from(b).unwrap_or(i64::MAX)
}

impl Readings {
    /// One reading, `since_ms` after the last one. `fp` 0: it could not be read, so what came before is dropped too.
    pub fn read(&mut self, fp: u64, since_ms: u64) {
        if fp == 0 || since_ms > MAX_AGE_MS {
            *self = Readings::default();
        }
        if fp == 0 {
            return;
        }
        let ms = if self.last == 0 { 0 } else { since_ms };
        self.steps.rotate_right(1);
        if let Some(s) = self.steps.first_mut() {
            *s = Step {
                grew: diff(fp, self.last),
                ms: u32::try_from(ms).unwrap_or(0),
            };
        }
        self.last = fp;
    }

    /// The bytes gained over the steps kept, and the time they took. (0, 0): nothing to compare yet.
    pub fn net(&self) -> (i64, u64) {
        self.steps
            .iter()
            .filter(|s| s.ms > 0)
            .fold((0, 0), |(b, ms), s| {
                (b.saturating_add(s.grew), ms.saturating_add(u64::from(s.ms)))
            })
    }

    /// Growing fast: in `FAST_STEPS` steps, and in all of them taken together (a footprint that goes up and down is not
    /// growth). One that stopped is out after two flat steps.
    pub fn fast(&self) -> bool {
        let fast = |s: &&Step| s.ms > 0 && s.grew >= fast_bytes(u64::from(s.ms));
        let (grew, ms) = self.net();
        self.steps.iter().filter(fast).count() >= FAST_STEPS && grew >= fast_bytes(ms)
    }

    /// The bytes gained in the step `back` readings ago (0: the last one).
    pub fn step(&self, back: usize) -> i64 {
        self.steps.get(back).map_or(0, |s| s.grew)
    }

    /// `step`, but 0 for a first reading, which has nothing to compare.
    pub fn known_step(&self, back: usize) -> i64 {
        self.steps
            .get(back)
            .filter(|s| s.ms > 0)
            .map_or(0, |s| s.grew)
    }

    /// The bytes gained since the last reading; with no reading yet, the whole footprint.
    pub fn since(&self, now: u64) -> i64 {
        diff(now, self.last)
    }

    /// `net` in MB per minute, for a log line; 0 when nothing is known.
    pub fn mb_min(&self) -> i64 {
        let (grew, ms) = self.net();
        i64::try_from(ms)
            .ok()
            .and_then(|ms| grew.saturating_mul(60_000).checked_div(ms))
            .map_or(0, |b| b >> 20)
    }
}
