//! Timer math (scripts/sup/schedule.mjs). Pure, local time via `localtime_r`.
//!
//!   { every: <s> }                 slots on a fixed grid (multiples of `every` since the epoch)
//!   { at: [{Hour, Minute, ...}] }  launchd `StartCalendarInterval`; a missing key is a wildcard;
//!                                  Weekday 0 and 7 are both Sunday
//! plus `jitterS` (a fixed per-id offset) and `catchUp`. The §D rule: a timer NEVER fires at boot.
//! Its first run is its next slot + jitter, except a catchUp timer that missed a slot.

use crate::registry::{Row, Schedule, Slot};
use crate::sys;

const MIN: f64 = 60_000.0;

/// FNV-1a over the id (same as jitterFor in schedule.mjs), in ms.
pub fn jitter_for(id: &str, jitter_s: u64) -> f64 {
    if jitter_s == 0 {
        return 0.0;
    }
    let mut h: u32 = 0x811c9dc5;
    for c in id.encode_utf16() {
        h ^= u32::from(c);
        h = h.wrapping_mul(0x01000193);
    }
    ((u64::from(h) % (jitter_s + 1)) * 1000) as f64
}

fn slot_matches(s: &Slot, ms: f64) -> bool {
    let tm = sys::local_tm((ms / 1000.0).floor() as i64);
    if s.minute.is_some_and(|m| m != tm.min) {
        return false;
    }
    if s.hour.is_some_and(|h| h != tm.hour) {
        return false;
    }
    if s.day.is_some_and(|d| d != tm.mday) {
        return false;
    }
    if s.month.is_some_and(|m| m != tm.mon + 1) {
        return false;
    }
    if s.weekday.is_some_and(|w| w % 7 != tm.wday) {
        return false;
    }
    true
}

fn floor_min(ms: f64) -> f64 {
    (ms / MIN).floor() * MIN
}

/// The first calendar minute strictly after `after_ms` that any slot matches (searches 366 days).
pub fn next_calendar(at: &[Slot], after_ms: f64) -> Option<f64> {
    let limit = after_ms + 366.0 * 24.0 * 60.0 * MIN;
    let mut d = floor_min(after_ms) + MIN;
    while d <= limit {
        if at.iter().any(|s| slot_matches(s, d)) {
            return Some(d);
        }
        d += MIN;
    }
    None
}

/// The most recent calendar slot at or before `at_or_before`, searching back to (not incl.) `since`.
pub fn prev_calendar(at: &[Slot], at_or_before: f64, since: f64) -> Option<f64> {
    let mut d = floor_min(at_or_before);
    while d > since {
        if at.iter().any(|s| slot_matches(s, d)) {
            return Some(d);
        }
        d -= MIN;
    }
    None
}

/// Next fire time strictly after `now`, with the row's jitter applied.
pub fn next_fire(s: &Schedule, now: f64, id: &str) -> Option<f64> {
    let j = jitter_for(id, s.jitter_s);
    if let Some(every) = s.every {
        let p = every as f64 * 1000.0;
        return Some((((now - j) / p).floor() + 1.0) * p + j);
    }
    next_calendar(&s.at, now - j).map(|n| n + j)
}

/// Did a catchUp calendar timer miss a slot while it could not run? A slot whose jittered time is ahead is not missed:
/// `next_fire` gives it. A run covers the slots whose jittered time it reached. No record = no catch-up.
pub fn missed_slot(s: &Schedule, last_run: Option<f64>, now: f64, id: &str) -> bool {
    let j = jitter_for(id, s.jitter_s);
    match last_run {
        Some(lr) if s.catch_up && !s.at.is_empty() => prev_calendar(&s.at, now - j, lr - j).is_some(),
        _ => false,
    }
}

/// The first fire after a supervisor (or box) start: (at, "catch-up" | "next-slot").
pub fn first_fire(row: &Row, now: f64, last_run: Option<f64>) -> (Option<f64>, &'static str) {
    let Some(s) = &row.schedule else { return (None, "next-slot") };
    if missed_slot(s, last_run, now, &row.id) {
        return (Some(now), "catch-up");
    }
    (next_fire(s, now, &row.id), "next-slot")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local wall time → ms in this machine's zone (sys::local_secs), so the tests hold in any TZ.
    fn l(y: i32, mo: i32, d: i32, h: i32, mi: i32) -> f64 {
        sys::local_secs(y.into(), mo.into(), d.into(), h.into(), mi.into(), 0) as f64 * 1000.0
    }
    fn slot(h: Option<i32>, m: Option<i32>, wd: Option<i32>) -> Slot {
        Slot { minute: m, hour: h, day: None, weekday: wd, month: None }
    }
    fn every(s: u64, j: u64) -> Schedule {
        Schedule { every: Some(s), at: vec![], jitter_s: j, catch_up: false }
    }

    #[test]
    fn jitter_is_stable_bounded_and_matches_the_node_hash() {
        assert_eq!(jitter_for("weather", 60), jitter_for("weather", 60));
        for id in ["a", "weather", "tududi-sync", &"x".repeat(40)] {
            let j = jitter_for(id, 37);
            assert!((0.0..=37_000.0).contains(&j), "{id}: {j}");
        }
        assert_eq!(jitter_for("weather", 0), 0.0);
        assert_ne!(jitter_for("a-one", 1000), jitter_for("b-two", 1000));
        // Pinned against node: jitterFor('weather', 60) and jitterFor('tududi-sync', 360).
        assert_eq!(jitter_for("weather", 60), crate::schedule::tests::NODE_WEATHER_60);
        assert_eq!(jitter_for("tududi-sync", 360), crate::schedule::tests::NODE_TUDUDI_360);
    }
    pub const NODE_WEATHER_60: f64 = 10000.0;
    pub const NODE_TUDUDI_360: f64 = 228000.0;

    #[test]
    fn every_next_slot_is_on_the_grid_strictly_after_now() {
        let p = 300_000.0;
        let now = 1_799_999_999_000.0 - (1_799_999_999_000.0f64 % p) + 123_000.0;
        assert_eq!(next_fire(&every(300, 0), now, "x"), Some(now - 123_000.0 + p));
        let on_slot = now - 123_000.0;
        assert_eq!(next_fire(&every(300, 0), on_slot, "x"), Some(on_slot + p), "on a slot → the NEXT one");
    }

    #[test]
    fn every_with_jitter_uses_this_periods_jittered_slot_while_ahead() {
        let p = 600_000.0;
        let id = "jit-row";
        let j = jitter_for(id, 59);
        assert!(j > 1000.0);
        let slot = 1_800_000_000_000.0 - (1_800_000_000_000.0f64 % p);
        assert_eq!(next_fire(&every(600, 59), slot + 1.0, id), Some(slot + j));
        assert_eq!(next_fire(&every(600, 59), slot + j, id), Some(slot + p + j));
    }

    #[test]
    fn a_jitter_longer_than_the_period_skips_no_slot() {
        let id = "jit-row";
        let j = jitter_for(id, 300);
        assert!(j > 60_000.0, "{j}");
        let minutely = Schedule { every: None, at: vec![slot(None, None, None)], jitter_s: 300, catch_up: false };
        for s in [every(60, 300), minutely] {
            let mut at = l(2027, 3, 9, 10, 0);
            for i in 0..10 {
                let next = next_fire(&s, at, id).unwrap();
                assert!(next > at && next - at <= 60_000.0, "{s:?}: {at} then {next}");
                assert!(i == 0 || next - at == 60_000.0, "{s:?}: {at} then {next}");
                at = next;
            }
        }
    }

    #[test]
    fn a_start_between_a_slot_and_its_jitter_runs_the_slot_once() {
        let mut r = Row::test("jit-row", "timer", "useful");
        r.schedule = Some(Schedule { every: None, at: vec![slot(Some(20), Some(0), None)], jitter_s: 3600, catch_up: true });
        let j = jitter_for(&r.id, 3600);
        assert!(j > 120_000.0, "{j}");
        let (yesterday, slot) = (l(2027, 3, 9, 20, 0), l(2027, 3, 10, 20, 0));
        let last = Some(yesterday + j + 500.0);
        assert_eq!(first_fire(&r, slot + j / 2.0, last), (Some(slot + j), "next-slot"), "its time is still ahead");
        // Negative control: once that time has passed, the slot was missed.
        let late = slot + j + 60_000.0;
        assert_eq!(first_fire(&r, late, last), (Some(late), "catch-up"));
        assert_eq!(first_fire(&r, late + 1.0, Some(late)), (Some(l(2027, 3, 11, 20, 0) + j), "next-slot"));
    }

    #[test]
    fn a_missed_slot_is_seen_when_the_jitter_is_longer_than_the_gap() {
        let mut r = Row::test("jit-row", "timer", "useful");
        r.schedule = Some(Schedule { every: None, at: vec![slot(None, Some(0), None)], jitter_s: 14_400, catch_up: true });
        let j = jitter_for(&r.id, 14_400);
        assert!(j > 2.0 * 3_600_000.0, "{j}");
        let (eight, nine) = (l(2027, 3, 9, 8, 0) + j, l(2027, 3, 9, 9, 0) + j);
        // The run of 08:00 came at its time, and the supervisor was down over the time of 09:00.
        let late = nine + 5.0 * 60_000.0;
        assert_eq!(first_fire(&r, late, Some(eight + 500.0)), (Some(late), "catch-up"));
        // Negative controls: before that time nothing was missed, and one run makes it good.
        assert_eq!(first_fire(&r, nine - 60_000.0, Some(eight + 500.0)), (Some(nine), "next-slot"));
        assert_eq!(first_fire(&r, late + 1.0, Some(late)), (Some(nine + 3_600_000.0), "next-slot"));
    }

    #[test]
    fn calendar_daily_hourly_weekly() {
        assert_eq!(next_calendar(&[slot(Some(23), Some(45), None)], l(2027, 3, 9, 10, 0)), Some(l(2027, 3, 9, 23, 45)));
        assert_eq!(next_calendar(&[slot(Some(23), Some(45), None)], l(2027, 3, 9, 23, 45)), Some(l(2027, 3, 10, 23, 45)));
        assert_eq!(next_calendar(&[slot(None, Some(5), None)], l(2027, 3, 9, 10, 7)), Some(l(2027, 3, 9, 11, 5)));
        let sun = next_calendar(&[slot(Some(20), Some(0), Some(0))], l(2027, 3, 9, 10, 0)).unwrap();
        assert_eq!(sys::local_tm((sun / 1000.0) as i64).wday, 0);
        assert_eq!(next_calendar(&[slot(Some(20), Some(0), Some(7))], l(2027, 3, 9, 10, 0)), Some(sun));
        let two = [slot(Some(4), Some(30), None), slot(Some(9), Some(30), None)];
        assert_eq!(next_calendar(&two, l(2027, 3, 9, 5, 0)), Some(l(2027, 3, 9, 9, 30)));
        let never = Slot { minute: None, hour: None, day: Some(31), weekday: None, month: Some(2) };
        assert_eq!(next_calendar(&[never], l(2027, 3, 9, 5, 0)), None, "an impossible slot ends");
    }

    #[test]
    fn first_fire_never_at_boot_catch_up_fires_once() {
        let now = l(2027, 3, 10, 7, 0);
        let mut w = Row::test("witness", "timer", "useful");
        w.schedule = Some(Schedule { every: None, at: vec![slot(Some(23), Some(45), None)], jitter_s: 0, catch_up: true });
        assert_eq!(first_fire(&w, now, Some(l(2027, 3, 8, 23, 46))), (Some(now), "catch-up"));
        assert_eq!(first_fire(&w, now, Some(l(2027, 3, 9, 23, 46))), (Some(l(2027, 3, 10, 23, 45)), "next-slot"));
        let mut nc = w.clone();
        nc.schedule.as_mut().unwrap().catch_up = false;
        assert_eq!(first_fire(&nc, now, Some(l(2027, 3, 8, 23, 46))).1, "next-slot");
        assert!(!missed_slot(w.schedule.as_ref().unwrap(), None, now, &w.id), "no record is not evidence of a miss");
        let mut p = Row::test("p", "timer", "useful");
        p.schedule = Some(every(60, 0));
        assert!(first_fire(&p, now, None).0.unwrap() > now);
    }
}
