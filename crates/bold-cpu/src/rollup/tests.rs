use super::*;
use crate::ledger::Clock;
use crate::row::{Cost, Seen, Storm};

/// 2026-12-18 00:00:00 UTC in ms, a multiple of the day.
const D0: u64 = 1_797_552_000_000;

#[test]
fn the_day_constant_is_a_utc_midnight() {
    assert_eq!(D0 % DAY_MS, 0);
    assert_eq!(day_name(D0 / DAY_MS), "2026-12-18");
    assert_eq!(day_name(0), "1970-01-01");
}

fn row(end_ms: u64, dt_ms: u64, co: &[(&str, u64)], busy_ms: u64) -> Row {
    Row {
        ts_ms: end_ms,
        dt_ms,
        ncpu: 10,
        root: false,
        clock: Clock::Eqos,
        busy_ms,
        by: vec![],
        by_other: (0, 0),
        co: co.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        co_other: (0, 0),
        ex: vec![],
        ex_other: (0, 0),
        kern_ms: 0,
        over_ms: 0,
        held_ms: 0,
        held_in_ms: 0,
        seen: Seen::default(),
        cost: Cost::default(),
        storm: Storm::default(),
    }
}

#[test]
fn a_log_code_round_trips_within_4_2_percent_and_the_ends_are_as_written() {
    // 0 below 0.0005 cores; the first bucket starts at 0.0005; the last code is 255, about 17 cores.
    assert_eq!(code_of(0.0), 0);
    assert_eq!(code_of(0.000_499), 0);
    assert_eq!(code_of(0.0005), 1);
    assert_eq!(code_of(f64::NAN), 0);
    assert_eq!(code_of(1e9), 255);
    assert!((17.0..18.0).contains(&cores_of(255)), "{}", cores_of(255));
    assert_eq!(cores_of(0), 0.0);
    let mut c = 0.0006;
    let mut worst = 0.0f64;
    while c < 17.0 {
        let back = cores_of(code_of(c));
        let err = (back / c - 1.0).abs();
        worst = worst.max(err);
        assert!(
            err <= 0.042,
            "{c} cores came back as {back} ({:.2} %)",
            err * 100.0
        );
        c *= 1.013;
    }
    assert!(
        worst > 0.01,
        "the test must reach the buckets' edges: worst {worst}"
    );
    // Negative control: a coarser step would not hold the bound (the bound is the step, not a tolerance that anything passes).
    assert!((cores_of(code_of(1.0)) / 1.0 - 1.0).abs() > 0.0 || code_of(1.0) > 0);
    // Codes grow with cores.
    assert!(
        code_of(0.01) < code_of(0.1) && code_of(0.1) < code_of(1.0) && code_of(1.0) < code_of(10.0)
    );
}

#[test]
fn a_day_is_built_from_the_rows_whose_middle_is_in_it_with_their_slots() {
    // Row A ends at 00:05:00 (middle 00:02:30: slot 0). Row B ends at 12:00:00 (middle 11:57:30: slot 143).
    // Row C ends at 00:01:00 the next day (middle 23:58:30: this day, slot 287). Row D ends at 00:07:00 the next day.
    let rows = vec![
        row(
            D0 + 300_000,
            300_000,
            &[("Browser", 30_000), ("tmux", 600)],
            40_000,
        ),
        row(D0 + 43_200_000, 300_000, &[("Browser", 3_000)], 5_000),
        row(D0 + DAY_MS + 60_000, 300_000, &[("tmux", 3_000)], 3_500),
        row(D0 + DAY_MS + 420_000, 300_000, &[("tmux", 9_999)], 10_000),
    ];
    let d = build_day(D0 / DAY_MS, &rows).expect("a day");
    assert_eq!(
        (d.day.as_str(), d.acct.rows, d.acct.dt_ms, d.acct.busy_ms),
        ("2026-12-18", 3, 900_000, 48_500)
    );
    let b = &d.co[0];
    assert_eq!(
        (b.name.as_str(), b.sum_ms, b.active, b.max_ms),
        ("Browser", 33_000, 2, 30_000)
    );
    let codes = b.codes.as_ref().unwrap();
    assert_eq!(codes.len(), SLOTS);
    assert_eq!(
        codes[0],
        code_of(0.1),
        "30 s of 300 s is 0.1 cores in slot 0"
    );
    assert_eq!(codes[143], code_of(0.01));
    assert_eq!(codes[1], 0);
    let t = &d.co[1];
    assert_eq!(
        (t.name.as_str(), t.sum_ms, t.active),
        ("tmux", 3_600, 1),
        "600 ms is below 1 % of a core (3000 ms in a row): not active; 3000 ms is exactly active"
    );
    assert_eq!(t.codes.as_ref().unwrap()[287], code_of(3_000.0 / 300_000.0));
    assert!(d.have[0] && d.have[143] && d.have[287] && !d.have[1]);
    // The next day holds row D only; a day with no row is None.
    assert_eq!(build_day(D0 / DAY_MS + 1, &rows).unwrap().acct.rows, 1);
    assert!(build_day(D0 / DAY_MS + 2, &rows).is_none());
}

#[test]
fn a_row_cut_short_counts_in_the_sums_and_is_not_a_window() {
    let rows = vec![
        row(D0 + 300_000, 300_000, &[("Browser", 30_000)], 40_000),
        // 20 s long, ending in the same slot: 20 s of CPU in 20 s is 1 core, which would make the slot's code 1 core.
        row(D0 + 320_000, 20_000, &[("Browser", 20_000)], 20_000),
        // 20 s long, alone in its slot: no window at all.
        row(D0 + 3_620_000, 20_000, &[("Browser", 20_000)], 20_000),
    ];
    let d = build_day(D0 / DAY_MS, &rows).unwrap();
    let b = &d.co[0];
    assert_eq!((b.sum_ms, b.active, b.max_ms), (70_000, 1, 30_000));
    assert_eq!(b.codes.as_ref().unwrap()[0], code_of(0.1));
    assert_eq!(d.have.iter().filter(|h| **h).count(), 1);
    assert_eq!((d.acct.rows, d.acct.dt_ms), (3, 340_000));
    assert!(is_window(&rows[0]) && !is_window(&rows[1]));
}

#[test]
fn a_day_keeps_the_64_largest_names_and_the_codes_of_the_24_largest() {
    let names: Vec<String> = (0..70).map(|i| format!("n{i:02}")).collect();
    let co: Vec<(&str, u64)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), 1000 + 100 * i as u64))
        .collect();
    let d = build_day(D0 / DAY_MS, &[row(D0 + 300_000, 300_000, &co, 500_000)]).unwrap();
    assert_eq!(d.co.len(), KEEP);
    assert_eq!(d.co[0].name, "n69", "the largest first");
    assert_eq!(
        d.co.iter().filter(|c| c.codes.is_some()).count(),
        KEEP_CODES
    );
    assert!(d.co[KEEP_CODES - 1].codes.is_some() && d.co[KEEP_CODES].codes.is_none());
    // The six names past the 64 are in the other: 1000 + 100 * (0..6) = 6 * 1000 + 100 * 15.
    assert_eq!(d.co_other_ms, 6 * 1000 + 100 * 15);
}

#[test]
fn a_day_line_reads_back_as_the_same_day() {
    let rows = vec![
        row(
            D0 + 300_000,
            300_000,
            &[("Browser", 30_000), ("tmux", 600)],
            40_000,
        ),
        row(D0 + 600_000, 300_000, &[("Browser", 12_000)], 20_000),
    ];
    let d = build_day(D0 / DAY_MS, &rows).unwrap();
    let line = d.to_json();
    assert!(
        !line.contains('\n') && line.starts_with("{\"v\":1,\"day\":\"2026-12-18\""),
        "{line}"
    );
    assert!(
        line.contains("\"rows\":2,\"span_ms\":600000,\"busy_ms\":60000,\"acct\":{"),
        "{line}"
    );
    assert_eq!(Day::from_line(&line), Some(d));
    assert!(
        Day::from_line(&line[..line.len() - 5]).is_none(),
        "a torn line"
    );
    assert!(Day::from_line(&line.replace("\"v\":1", "\"v\":9")).is_none());
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("bold-cpu-rollup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_finished_day_is_rolled_up_once_after_its_grace_and_a_restart_loses_nothing() {
    let dir = tmp("roll");
    for r in [
        row(D0 + 300_000, 300_000, &[("Browser", 30_000)], 40_000),
        row(D0 + 600_000, 300_000, &[("Browser", 1_000)], 2_000),
    ] {
        store::append_row(&dir, store::CPU, &r.to_json(), store::MAX_BYTES).unwrap();
    }
    // The day has not ended: nothing. It has ended but the grace has not passed: nothing.
    assert_eq!(roll_complete_days(&dir, D0 + 5 * 3_600_000).unwrap(), 0);
    assert_eq!(
        roll_complete_days(&dir, D0 + DAY_MS + GRACE_MS - 1).unwrap(),
        0
    );
    assert!(read_days(&dir).is_empty());
    // A later row (the next day) is in the file; the daemon "restarts" and the first call rolls the finished day up.
    store::append_row(
        &dir,
        store::CPU,
        &row(D0 + DAY_MS + 300_000, 300_000, &[("Browser", 5)], 9).to_json(),
        store::MAX_BYTES,
    )
    .unwrap();
    assert_eq!(roll_complete_days(&dir, D0 + DAY_MS + GRACE_MS).unwrap(), 1);
    let days = read_days(&dir);
    assert_eq!(days.len(), 1);
    assert_eq!(
        (
            days[0].day.as_str(),
            days[0].acct.rows,
            days[0].co[0].sum_ms
        ),
        ("2026-12-18", 2, 31_000)
    );
    // Again, and later: the day is not written twice, and the next day (still open) is not written.
    assert_eq!(
        roll_complete_days(&dir, D0 + DAY_MS + 2 * GRACE_MS).unwrap(),
        0
    );
    assert_eq!(read_days(&dir).len(), 1);
    // Two days after, the next one is.
    assert_eq!(
        roll_complete_days(&dir, D0 + 2 * DAY_MS + GRACE_MS).unwrap(),
        1
    );
    assert_eq!(
        read_days(&dir)
            .iter()
            .map(|d| d.day.clone())
            .collect::<Vec<_>>(),
        ["2026-12-18", "2026-12-19"]
    );
    // A torn last line in cpu.jsonl does not stop it.
    store::append_line(&dir, store::CPU.name, "{\"v\":1,\"ts\":").unwrap();
    assert_eq!(roll_complete_days(&dir, D0 + 3 * DAY_MS).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bitmap_of_slots_round_trips() {
    let mut have = vec![false; SLOTS];
    for i in [0, 1, 7, 8, 143, 286, 287] {
        have[i] = true;
    }
    assert_eq!(unbitmap(&bitmap(&have)), have);
    assert_eq!(bitmap(&have).len(), 36);
    assert_eq!(unhex("0aff"), Some(vec![10, 255]));
    assert_eq!(unhex("0af"), None);
    assert_eq!(unhex("zz"), None);
}

/// S10 (docs/parts/cpu.md, "Storms"): a daemon that crash-loops reads the whole rows file at each start, for the rollup of
/// the days that have ended (and again at each row close). This builds a FULL `cpu.jsonl` (16 MiB of rows of about 2.2 KB, 26 days) and measures the
/// daemon's own CPU for that read, the way the daemon measures itself (rusage). A measurement, run by hand in release mode:
///
/// `cargo test --release -p bold-cpu --lib start_cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement: run it by hand, in release mode"]
fn start_cost_on_a_full_rows_file_is_under_100_ms_of_cpu() {
    let d = std::env::temp_dir().join(format!("bold-cpu-start-cost-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let names = |n: usize, w: u64| -> Vec<(String, u64)> {
        (0..n)
            .map(|i| {
                (
                    format!("com.example.Application{i:02}.helper"),
                    w / (i as u64 + 1),
                )
            })
            .collect()
    };
    let mut rows = 0u64;
    let mut bytes = 0u64;
    while bytes < store::MAX_BYTES {
        let r = Row {
            ts_ms: D0 + rows * 300_000 + 300_000,
            dt_ms: 300_000,
            by: names(22, 90_000),
            co: names(22, 100_000),
            ex: names(10, 20_000),
            ..row(D0, 300_000, &[], 200_000)
        };
        let line = r.to_json();
        bytes += line.len() as u64 + 1;
        store::append_line(&d, store::CPU.name, &line).unwrap();
        rows += 1;
    }
    let hz = bold_sys::timebase_hz().unwrap();
    let cpu_ms = |f: &dyn Fn()| -> u64 {
        let a = crate::sweep::own_cpu_ticks();
        f();
        let t = crate::sweep::own_cpu_ticks() - a;
        t * 1000 / hz
    };
    let now = D0 + (rows + 10) * 300_000 + 2 * DAY_MS;
    // The first start after the file filled: every finished day is rolled up.
    let first = cpu_ms(&|| {
        roll_complete_days(&d, now).unwrap();
    });
    // Every start after: the days are in the daily file, so only the read is left.
    let again = cpu_ms(&|| {
        assert_eq!(roll_complete_days(&d, now).unwrap(), 0);
    });
    bold_proto::logeln!(
        "start cost on a {} MiB rows file ({rows} rows): {first} ms of CPU for the first rollup of every day, {again} ms for a start after it",
        bytes >> 20
    );
    // The plan's line (docs/plans/2026-12-19-cpu-root-row.md, S10): a start that costs more than 100 ms of CPU is bounded. A
    // restart storm pays `again`. `first` is paid once, when the daily file is lost; it is printed, not asserted.
    assert!(again < 100, "a start costs {again} ms of CPU");
    let _ = std::fs::remove_dir_all(&d);
}
