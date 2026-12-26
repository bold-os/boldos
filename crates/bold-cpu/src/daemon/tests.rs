use super::*;
use crate::ledger::{CoalReading, Pass, Proc, ProcRead, Sweep};
use bold_sys::HostTicks;

const HZ: u64 = 1_000_000;
const T0: u64 = 1_797_600_000_000;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bold-cpu-daemon-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A pass `n` x 30 s after T0: coalition 600 grew 9 s per pass and its process 8 s; busy 10 s per pass.
fn pass(n: u64, shift_ms: u64) -> PassData {
    let h = HostTicks {
        user: 1_000_000 + 1000 * n as u32,
        system: 0,
        idle: 5,
        nice: 0,
    };
    let sweep = Sweep {
        ts_ms: T0 + n * 30_000 + shift_ms,
        host_a: h,
        host_b: h,
        clock: Clock::Eqos,
        coals: vec![CoalReading {
            id: 600,
            ticks: (50 + 9 * n) * HZ,
        }],
    };
    let proc = Proc {
        pid: 200,
        ppid: 1,
        start_us: T0 * 1000 - 5_000_000_000,
        cid: 600,
        read: ProcRead::Read,
        own: (40 + 8 * n) * HZ,
        kids: 0,
        name: "jobd".to_string(),
    };
    PassData {
        pass: Pass {
            sweep,
            procs: vec![proc],
        },
        usage: Vec::new(),
        res_procs: Vec::new(),
        jetsam: crate::sweep::Jetsam::NotRoot,
        sweep_us: 700,
        us: 20_000 + n,
    }
}

fn opts(dir: &Path) -> Opts {
    Opts {
        state: dir.to_path_buf(),
        sweep_ms: 5000,
        pass_s: 30,
        row_s: 90,
        rows: None,
        prefs: dir.join("no-decisions.json"),
        disks: dir.join("no-disks.json"),
    }
}

#[test]
fn ten_windows_make_a_row_that_closes_and_the_daemon_says_so_in_status() {
    let d = tmp("row");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    // Three windows of 30 s make a 90 s row (the baseline pass makes none).
    assert!(r.on_pass(&pass(0, 0), 0).is_none());
    assert!(r.on_pass(&pass(1, 0), 1_000).is_none());
    assert!(r.on_pass(&pass(2, 0), 2_000).is_none());
    let row = r
        .on_pass(&pass(3, 0), 90_000)
        .expect("the third window closes the row");
    assert_eq!(
        (row.dt_ms, row.ncpu, row.root, row.clock),
        (90_000, 10, false, Clock::Eqos)
    );
    assert_eq!(row.busy_ms, 30_000);
    assert_eq!(row.by, vec![("jobd".to_string(), 24_000)]);
    assert_eq!(row.co, vec![("jobd".to_string(), 27_000)]);
    // Each window leaves 1 s that no process explains: held one window, then booked as exited CPU. The row has three windows:
    // the first's 1 s is booked in the second, the second's in the third, the third's is held at the row's end.
    assert_eq!((row.held_ms, row.held_in_ms), (1_000, 0));
    assert_eq!(row.ex, vec![("jobd".to_string(), 2_000)]);
    assert_eq!(
        row.kern_ms, 3_000,
        "10 s busy in a window, 9 s in the coalition"
    );
    assert!(
        row.identity_gap_ms().abs() <= row.identity_slack_ms(),
        "{}",
        row.identity_gap_ms()
    );
    assert_eq!(
        row.cost.self_us, 90_000,
        "90000 ticks at 1 MHz is 90 ms of the daemon's own CPU"
    );
    assert_eq!((row.cost.sweep_us_max, row.cost.pass_us_max), (700, 20_003));
    // The line on disk is the row, and the file has exactly one line.
    let lines: Vec<String> = store::read_lines(&store::path(&d, store::CPU.name)).collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(Row::from_line(&lines[0]), Some(row));
    // status.json is valid JSON that names the counts.
    let st =
        json::parse(&std::fs::read_to_string(store::path(&d, store::STATUS)).unwrap()).unwrap();
    assert_eq!(
        (
            st.num_of("rows"),
            st.num_of("passes"),
            st.num_of("windows_in_row")
        ),
        (Some(1.0), Some(4.0), Some(0.0))
    );
    assert_eq!(st.str_of("clock").as_deref(), Some("eqos"));
    assert_eq!(
        st.get("last_window").and_then(|w| w.num_of("busy_ms")),
        Some(10_000.0)
    );
    // The last row: how it closed against the host's busy time (by 24 s, exited 3 s, kernel 3 s of 30 s).
    let lr = st.get("last_row").expect("last_row");
    assert_eq!(
        (
            lr.num_of("busy_ms"),
            lr.num_of("process_pct"),
            lr.num_of("exited_pct"),
            lr.num_of("kernel_pct"),
            lr.num_of("unread"),
            lr.num_of("dt_ms")
        ),
        (
            Some(30_000.0),
            Some(80.0),
            Some(10.0),
            Some(10.0),
            Some(0.0),
            Some(90_000.0)
        )
    );
    assert!(
        !lr.as_obj()
            .unwrap()
            .iter()
            .any(|(_, v)| v.as_obj().is_some()),
        "no nested object: a shell script cuts it out"
    );
    // The next row starts with the carry of the last: held_in is the previous held.
    r.on_pass(&pass(4, 0), 91_000);
    r.on_pass(&pass(5, 0), 92_000);
    let next = r.on_pass(&pass(6, 0), 93_000).unwrap();
    assert_eq!(
        (next.held_in_ms, next.held_ms),
        (1_000, 1_000),
        "held_in is the previous row's held_ms"
    );
    assert!(next.identity_gap_ms().abs() <= next.identity_slack_ms());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_restart_closes_the_row_in_progress_short_and_the_next_row_starts_from_nothing() {
    let d = tmp("restart");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.on_pass(&pass(0, 0), 0);
    assert!(r.on_pass(&pass(1, 0), 0).is_none());
    assert!(r.on_pass(&pass(2, 0), 0).is_none());
    // The Mac slept: the next pass comes 1000 s later, past the limit of ten pass intervals (300 s).
    let short = r
        .on_pass(&pass(3, 1_000_000), 0)
        .expect("the restart closes the row with the two windows it had");
    assert_eq!(short.dt_ms, 60_000);
    assert_eq!((short.held_ms, short.held_in_ms), (1_000, 0));
    assert!(short.identity_gap_ms().abs() <= short.identity_slack_ms());
    // The windows after the restart make a row whose held_in is 0, not the 1 s that was held before the sleep.
    // (the pass that restarted is a baseline: the windows are 4, 5 and 6)
    assert!(r.on_pass(&pass(4, 1_000_000), 0).is_none());
    assert!(r.on_pass(&pass(5, 1_000_000), 0).is_none());
    let after = r.on_pass(&pass(6, 1_000_000), 0).unwrap();
    assert_eq!((after.dt_ms, after.held_in_ms), (90_000, 0));
    assert!(after.identity_gap_ms().abs() <= after.identity_slack_ms());
    assert_eq!(
        store::read_lines(&store::path(&d, store::CPU.name)).count(),
        2
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_full_rows_file_rotates_under_the_runner() {
    let d = tmp("rotate");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.max_bytes = 1;
    for n in 0..=9 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.rows, 3);
    assert_eq!(
        store::read_lines(&store::path(&d, store::CPU.name)).count(),
        1,
        "the newest row is alone in cpu.jsonl"
    );
    assert_eq!(
        store::read_lines(&store::path(&d, store::CPU.old)).count(),
        1,
        "the one before it is in cpu.1.jsonl"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_failed_write_does_not_stop_the_runner() {
    // The state folder is gone: the row and the status cannot be written, and the runner goes on.
    let d = tmp("gone");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    std::fs::remove_dir_all(&d).unwrap();
    r.on_pass(&pass(0, 0), 0);
    r.on_pass(&pass(1, 0), 0);
    r.on_pass(&pass(2, 0), 0);
    let row = r.on_pass(&pass(3, 0), 0);
    assert!(
        row.is_some(),
        "the row is made even when it cannot be written"
    );
    assert!(!d.exists());
}

fn status(d: &Path) -> Value {
    json::parse(&std::fs::read_to_string(store::path(d, store::STATUS)).unwrap()).unwrap()
}

#[test]
fn a_row_carries_the_worst_lag_load_and_pressure_it_saw_and_the_next_row_starts_empty() {
    let d = tmp("storm");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.note_lag(0);
    r.note_host(Some(3.456), 1);
    r.on_pass(&pass(0, 0), 0);
    r.note_lag(40);
    r.note_host(Some(12.0), 2);
    r.on_pass(&pass(1, 0), 0);
    // The row in progress is in status.json while it is open.
    r.note_lag(2_500);
    r.note_host(None, 4);
    r.on_pass(&pass(2, 0), 0);
    let st = status(&d);
    assert_eq!(
        (
            st.num_of("lag_ms_max"),
            st.num_of("load1_max"),
            st.num_of("pressure_max")
        ),
        (Some(2_500.0), Some(12.0), Some(4.0))
    );
    r.note_lag(1);
    let row = r.on_pass(&pass(3, 0), 0).unwrap();
    assert_eq!(
        row.storm,
        Storm {
            lag_ms_max: Some(2_500),
            load1_max_c: Some(1_200),
            pressure_max: Some(4),
            thermal_max: None,
        }
    );
    // On disk: the three fields, flat, and the line reads back as the same row.
    let line = &store::read_lines(&store::path(&d, store::CPU.name)).collect::<Vec<_>>()[0];
    assert!(
        line.contains(r#""lag_ms_max":2500,"load1_max":12,"pressure_max":4"#),
        "{line}"
    );
    assert_eq!(Row::from_line(line), Some(row));
    // The next row starts empty: nothing was noted, so nothing is claimed (None is "unknown", not 0).
    r.on_pass(&pass(4, 0), 0);
    r.on_pass(&pass(5, 0), 0);
    let next = r.on_pass(&pass(6, 0), 0).unwrap();
    assert_eq!(next.storm, Storm::default());
    let line = &store::read_lines(&store::path(&d, store::CPU.name)).collect::<Vec<_>>()[1];
    assert!(
        !line.contains("lag_ms_max")
            && !line.contains("load1_max")
            && !line.contains("pressure_max"),
        "{line}"
    );
    assert!(status(&d).get("lag_ms_max").is_none());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_row_from_before_the_storm_fields_reads_as_unknown_not_zero() {
    let d = tmp("oldrow");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.on_pass(&pass(0, 0), 0);
    r.on_pass(&pass(1, 0), 0);
    r.on_pass(&pass(2, 0), 0);
    let row = r.on_pass(&pass(3, 0), 0).unwrap();
    // The line a daemon of the first lane wrote: this row's JSON has no storm fields either, and parses the same.
    let old = row.to_json();
    assert!(!old.contains("lag_ms_max"));
    let back = Row::from_line(&old).unwrap();
    assert_eq!(back.storm, Storm::default());
    assert_eq!(back.storm.lag_ms_max, None, "unknown, not 0");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn rows_that_cannot_be_written_are_held_and_written_in_order_when_the_disk_works_again() {
    let d = tmp("held");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    // The rows file cannot be opened (a directory is in its place); the status file still writes.
    std::fs::create_dir(store::path(&d, store::CPU.name)).unwrap();
    for n in 0..=6 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.rows, 2);
    assert_eq!(r.unwritten(), (2, 0), "both rows are held");
    let st = status(&d);
    assert_eq!(
        (st.num_of("unwritten"), st.num_of("dropped")),
        (Some(2.0), Some(0.0))
    );
    // The disk works again: the next row close writes the two held rows, oldest first, then its own.
    std::fs::remove_dir(store::path(&d, store::CPU.name)).unwrap();
    for n in 7..=9 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.unwritten(), (0, 0));
    let rows = store::read_rows(&d);
    assert_eq!(rows.len(), 3, "no row was lost");
    assert!(rows.windows(2).all(|w| w[0].ts_ms < w[1].ts_ms), "in order");
    assert_eq!(status(&d).num_of("unwritten"), Some(0.0));
    // Each row still closes: the identity holds in what was held and written late.
    assert!(rows
        .iter()
        .all(|r| r.identity_gap_ms().abs() <= r.identity_slack_ms()));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_long_failure_holds_at_most_a_mebibyte_and_counts_what_it_dropped() {
    let d = tmp("dropped");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    std::fs::create_dir(store::path(&d, store::CPU.name)).unwrap();
    // The disk failed long ago: four rows fill the backlog to its limit. The daemon then closes two rows of its own.
    for _ in 0..4 {
        r.cpu_rows.push("x".repeat(crate::backlog::MAX_BYTES / 4));
    }
    for n in 0..=6 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.rows, 2);
    let (held, dropped) = r.unwritten();
    assert!(dropped > 0, "{held} held, {dropped} dropped");
    assert_eq!(
        held as u64 + dropped,
        4 + r.rows,
        "every row is held or counted"
    );
    let st = status(&d);
    assert_eq!(st.num_of("dropped"), Some(dropped as f64));
    assert_eq!(st.num_of("unwritten"), Some(held as f64));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_eight_hour_sleep_closes_the_row_short_and_no_window_spans_it() {
    // S9: the Mac sleeps for a night between two passes. The wall clock jumps; the counters do not run.
    const SLEEP_MS: u64 = 8 * 3_600_000;
    let d = tmp("sleep8h");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.on_pass(&pass(0, 0), 0);
    r.on_pass(&pass(1, 0), 0);
    r.on_pass(&pass(2, 0), 0);
    let short = r
        .on_pass(&pass(3, SLEEP_MS), 0)
        .expect("the pass after the sleep closes the row in progress, short");
    assert_eq!(short.dt_ms, 60_000, "two windows: not the 8 hours");
    assert!(r.on_pass(&pass(4, SLEEP_MS), 0).is_none());
    r.on_pass(&pass(5, SLEEP_MS), 0);
    let after = r
        .on_pass(&pass(6, SLEEP_MS), 0)
        .expect("a full row after it");
    assert_eq!((after.dt_ms, after.held_in_ms), (90_000, 0));
    let rows = store::read_rows(&d);
    assert_eq!(rows.len(), 2);
    assert!(
        rows[1].ts_ms - rows[0].ts_ms >= SLEEP_MS,
        "the two rows lie either side of the sleep"
    );
    assert_eq!(
        rows.iter().map(|r| r.dt_ms).sum::<u64>(),
        150_000,
        "the sleep is in no row"
    );
    assert!(rows
        .iter()
        .all(|r| r.identity_gap_ms().abs() <= r.identity_slack_ms()));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn status_says_what_the_stack_lock_did() {
    let d = tmp("mlock");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.on_pass(&pass(0, 0), 0);
    assert!(
        matches!(status(&d).get("mlock"), Some(Value::Null)),
        "null before the lock ran"
    );
    r.set_mlock(&bold_sys::memlock::Locked {
        text_kb: 0,
        stack_kb: 320,
        error: Some(("text", 1)),
    });
    r.on_pass(&pass(1, 0), 0);
    let m = status(&d).get("mlock").cloned().unwrap();
    assert_eq!(
        (
            m.num_of("text_kb"),
            m.num_of("stack_kb"),
            m.str_of("error").as_deref()
        ),
        (Some(0.0), Some(320.0), Some("text: errno 1 (EPERM)"))
    );
    r.set_mlock(&bold_sys::memlock::Locked {
        text_kb: 1024,
        stack_kb: 320,
        error: None,
    });
    r.on_pass(&pass(2, 0), 0);
    assert!(matches!(
        status(&d).get("mlock").and_then(|m| m.get("error")),
        Some(Value::Null)
    ));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn each_resource_file_gets_a_line_at_every_row_close_and_rotates_like_the_cpu_file() {
    let d = tmp("res-rotate");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    r.max_bytes = 1;
    for n in 0..=9 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.rows, 3);
    for file in store::RESOURCE_FILES {
        assert_eq!(
            store::read_lines(&store::path(&d, file.name)).count(),
            1,
            "{}: the newest row is alone",
            file.name
        );
        assert_eq!(
            store::read_lines(&store::path(&d, file.old)).count(),
            1,
            "{}: the one before it",
            file.old
        );
        let rows = store::read_json_rows(&d, file);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].num_of("windows"), Some(3.0));
        assert!(rows[0].num_of("ts") < rows[1].num_of("ts"), "oldest first");
    }
    // Negative control: with the real limit nothing rotates.
    let e = tmp("res-norotate");
    let mut r = Runner::new(&e, HZ, 10, false, &opts(&e), 0, T0);
    for n in 0..=9 {
        r.on_pass(&pass(n, 0), 0);
    }
    for file in store::RESOURCE_FILES {
        assert_eq!(
            store::read_lines(&store::path(&e, file.name)).count(),
            3,
            "{}",
            file.name
        );
        assert!(!store::path(&e, file.old).exists());
    }
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&e);
}

#[test]
fn a_resource_file_that_cannot_be_written_holds_its_rows_and_the_others_go_on() {
    let d = tmp("res-held");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    // io.jsonl cannot be opened (a directory is in its place); the other files, cpu.jsonl and the status still write.
    std::fs::create_dir(store::path(&d, store::IO.name)).unwrap();
    for n in 0..=6 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.rows, 2);
    assert_eq!(
        r.unwritten(),
        (2, 0),
        "both io rows are held, nothing else is"
    );
    let st = std::fs::read_to_string(store::path(&d, store::STATUS)).unwrap();
    let st = json::parse(&st).unwrap();
    assert_eq!(
        (st.num_of("unwritten"), st.num_of("dropped")),
        (Some(2.0), Some(0.0)),
        "the status counts the held rows of every file"
    );
    assert_eq!(
        store::read_lines(&store::path(&d, store::MEM.name)).count(),
        2
    );
    assert_eq!(store::read_rows(&d).len(), 2);
    // The disk works again: the next close writes the two held io rows, oldest first, then its own.
    std::fs::remove_dir(store::path(&d, store::IO.name)).unwrap();
    for n in 7..=9 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.unwritten(), (0, 0));
    let rows = store::read_json_rows(&d, store::IO);
    assert_eq!(rows.len(), 3, "no row was lost");
    assert!(rows
        .windows(2)
        .all(|w| w[0].num_of("ts") < w[1].num_of("ts")));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_torn_last_line_of_a_resource_file_is_skipped_by_the_reader() {
    let d = tmp("res-torn");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    for n in 0..=3 {
        r.on_pass(&pass(n, 0), 0);
    }
    // A crash in the middle of a write leaves half a line at the end.
    let p = store::path(&d, store::EN.name);
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    std::io::Write::write_all(&mut f, b"{\"v\":1,\"ts\":99,\"en\":{\"sum\":").unwrap();
    assert_eq!(store::read_json_rows(&d, store::EN).len(), 1);
    // A line of another version, or without a ts, is skipped too (whole lines, then a torn one).
    std::fs::write(
        store::path(&d, store::LW.name),
        "{\"v\":1,\"ts\":7,\"lw\":{}}\n{\"v\":2,\"ts\":5}\n{\"v\":1}\nnot json\n{\"v\":1,\"ts\":9",
    )
    .unwrap();
    let rows = store::read_json_rows(&d, store::LW);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].num_of("ts"), Some(7.0));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_thermal_level_is_kept_as_the_worst_of_the_row_and_the_reader_answers_on_this_mac() {
    let d = tmp("thermal");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    for lvl in [Some(0), None, Some(2), Some(1)] {
        r.note_thermal(lvl);
    }
    for n in 0..=2 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(
        status(&d).num_of("thermal_max"),
        Some(2.0),
        "the row in progress"
    );
    // The reader: registered once, then a level of 0 to 4 (a normal user may read it; the lifeboat's own doc says so).
    let mut t = Thermal::new();
    assert!(matches!(t.read(), Some(0..=4)), "{:?}", t.read());
    assert_eq!(
        t.read(),
        t.read(),
        "an unchanged level is the same level, with no new notifyd call"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_rows_file_is_re_read_for_the_daily_rollup_only_when_a_new_day_has_ended() {
    let d = tmp("roll");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    // At start: one roll.
    r.maybe_roll(T0);
    assert_eq!(r.rolls, 1);
    // Three rows of the same day close without a read of the rows file.
    for n in 0..=9 {
        r.on_pass(&pass(n, 0), 0);
    }
    assert_eq!(r.rows, 3);
    assert_eq!(r.rolls, 1, "no roll for a second or third row of the day");
    // The key moves GRACE after midnight, not at midnight: a row at 00:10 UTC does not roll yesterday yet.
    let day = crate::rollup::DAY_MS;
    let midnight = (T0 / day + 1) * day;
    r.maybe_roll(midnight + 10 * 60_000);
    assert_eq!(r.rolls, 1, "the grace has not passed");
    r.maybe_roll(midnight + crate::rollup::GRACE_MS);
    assert_eq!(r.rolls, 2, "the day has ended and its grace has passed");
    r.maybe_roll(midnight + crate::rollup::GRACE_MS + 5 * 60_000);
    assert_eq!(r.rolls, 2);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_roll_that_failed_is_tried_again_at_the_next_row_and_one_that_worked_is_not() {
    let d = tmp("roll-fail");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    // A row from day 0 is there to be rolled up; the daily file cannot be written (a directory is in its place).
    let old = crate::row::RowAcc::new(HZ).finish(crate::row::Meta {
        ncpu: 1,
        root: false,
        clock: Clock::Eqos,
        cost: crate::row::Cost::default(),
        storm: Storm::default(),
    });
    store::append_line(&d, store::CPU.name, &old.to_json()).unwrap();
    std::fs::create_dir(store::path(&d, store::DAILY)).unwrap();
    r.maybe_roll(T0);
    r.maybe_roll(T0 + 1_000);
    assert_eq!(r.rolls, 2, "a failed roll is not remembered");
    std::fs::remove_dir(store::path(&d, store::DAILY)).unwrap();
    r.maybe_roll(T0 + 2_000);
    assert_eq!(r.rolls, 3);
    assert_eq!(store::read_lines(&store::path(&d, store::DAILY)).count(), 1);
    r.maybe_roll(T0 + 3_000);
    assert_eq!(
        r.rolls, 3,
        "a roll that worked is not repeated within the day"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_closed_row_reaches_the_power_hog_rule() {
    let d = tmp("hogs");
    let mut r = Runner::new(&d, HZ, 10, false, &opts(&d), 0, T0);
    for n in 0..3 {
        assert!(r.on_pass(&pass(n, 0), 0).is_none());
    }
    let file = d.join(crate::hog_store::STATUS);
    assert!(!file.exists(), "no row closed yet");
    assert!(r.on_pass(&pass(3, 0), 90_000).is_some());
    assert!(file.exists());
    let _ = std::fs::remove_dir_all(&d);
}
