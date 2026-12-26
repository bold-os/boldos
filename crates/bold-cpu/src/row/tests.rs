use super::*;

const HZ: u64 = 1_000_000;

fn map(kv: &[(&str, u64)]) -> BTreeMap<String, u64> {
    kv.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}
fn meta() -> Meta {
    Meta {
        ncpu: 10,
        root: false,
        clock: Clock::Eqos,
        cost: Cost {
            self_us: 1200,
            sweep_us_max: 900,
            pass_us_max: 31_000,
        },
        storm: Storm::default(),
    }
}

#[test]
fn the_top_n_and_the_other_add_up_to_the_total_exactly_in_ticks() {
    let m = map(&[
        ("a", 50),
        ("b", 40),
        ("c", 40),
        ("d", 7),
        ("e", 3),
        ("zero", 0),
    ]);
    let (top, other) = split_top(&m, 3);
    assert_eq!(
        top,
        vec![
            ("a".to_string(), 50),
            ("b".to_string(), 40),
            ("c".to_string(), 40)
        ],
        "largest first, ties by name"
    );
    assert_eq!(other, (2, 10), "the two names left over, `zero` dropped");
    let total: u64 = m.values().sum();
    assert_eq!(top.iter().map(|(_, t)| t).sum::<u64>() + other.1, total);
    // Negative control: N = 0 puts everything in the other; N past the end leaves it empty.
    assert_eq!(split_top(&m, 0).1, (5, total));
    assert_eq!(split_top(&m, 99).1, (0, 0));
}

/// A window of 40 names for `by`, all different sizes.
fn window(n: u64) -> Window {
    let by: BTreeMap<String, u64> = (0..40u64)
        .map(|i| (format!("p{i:02}"), (i + 1) * 12_345 + n))
        .collect();
    let ex: BTreeMap<String, u64> = (0..20u64)
        .map(|i| (format!("e{i:02}"), (i + 1) * 4_321))
        .collect();
    let co: BTreeMap<String, u64> = (0..40u64)
        .map(|i| (format!("c{i:02}"), (i + 1) * 6_000))
        .collect();
    let held = 9_000;
    let held_in = if n == 0 { 7_000 } else { 9_000 };
    let by_t: u64 = by.values().sum();
    let ex_t: u64 = ex.values().sum();
    let kern = 2_222;
    // busy is what the identity says it must be.
    let busy = by_t + ex_t + kern as u64 + held - held_in;
    Window {
        ts_ms: 1_000 * (n + 1),
        dt_ms: 30_000,
        book: Book {
            by,
            co,
            ex,
            kern,
            held,
            held_in,
            host: Some(busy),
            ..Book::default()
        },
        ..Window::default()
    }
}

#[test]
fn a_row_of_ten_windows_keeps_the_identity_in_ticks_and_within_rounding_in_ms() {
    let mut acc = RowAcc::new(HZ);
    for n in 0..10 {
        let w = window(n);
        assert_eq!(w.book.identity_gap(), 0);
        acc.add(&w);
    }
    assert_eq!(
        acc.identity_gap(),
        0,
        "windows that satisfy the identity add up to a row that does"
    );
    let row = acc.finish(meta());
    // 40 names in `by`: 32 are kept, 8 are folded; 20 in `ex`: 16 kept and 4 folded.
    assert_eq!((row.by.len(), row.by_other.0), (32, 8));
    assert_eq!((row.ex.len(), row.ex_other.0), (16, 4));
    assert_eq!(row.co.len(), 32);
    assert_eq!(row.dt_ms, 300_000);
    assert_eq!(
        (row.held_in_ms, row.held_ms),
        (ms_of(7_000, HZ), ms_of(9_000, HZ)),
        "the first window's held_in, the last window's held"
    );
    assert!(
        row.identity_gap_ms().abs() <= row.identity_slack_ms(),
        "gap {} slack {}",
        row.identity_gap_ms(),
        row.identity_slack_ms()
    );
    // Negative control: a row that left out the held remainders would not close.
    let mut bad = row.clone();
    bad.held_ms = 0;
    bad.held_in_ms = 0;
    assert!(bad.identity_gap_ms().abs() > 0 || row.held_ms == row.held_in_ms);
    let mut broken = row.clone();
    broken.kern_ms += 500;
    assert!(
        broken.identity_gap_ms().abs() > broken.identity_slack_ms(),
        "an error of 500 ms is seen"
    );
}

#[test]
fn a_row_round_trips_through_its_json_line() {
    let mut acc = RowAcc::new(HZ);
    acc.add(&window(0));
    acc.add(&window(1));
    let row = acc.finish(meta());
    let line = row.to_json();
    assert!(!line.contains('\n'));
    assert!(line.starts_with("{\"v\":1,\"ts\":"), "{line}");
    let back = Row::from_line(&line).expect("the row parses back");
    assert_eq!(back, row);
    // The field names the readers rely on.
    for k in [
        "\"dt_ms\":",
        "\"mode\":\"user\"",
        "\"clock\":\"eqos\"",
        "\"busy_ms\":",
        "\"by_other\":[",
        "\"kern_ms\":",
        "\"held_in_ms\":",
        "\"seen\":{\"co_new\":",
        "\"cost\":{\"self_us\":1200",
    ] {
        assert!(line.contains(k), "{k} in {line}");
    }
    // A signed kern survives; another version and a torn line do not parse.
    let mut neg = row.clone();
    neg.kern_ms = -1234;
    assert_eq!(Row::from_line(&neg.to_json()).unwrap().kern_ms, -1234);
    assert!(Row::from_line(&line.replace("\"v\":1", "\"v\":2")).is_none());
    assert!(Row::from_line(&line[..line.len() / 2]).is_none());
    assert!(Row::from_line("").is_none());
}

#[test]
fn a_name_that_rounds_to_zero_milliseconds_joins_the_other() {
    // 400 ticks at 1 MHz is 0.4 ms: it rounds to 0 and does not take a slot.
    let w = Window {
        ts_ms: 1,
        dt_ms: 30_000,
        book: Book {
            by: map(&[("big", 5_000), ("tiny", 400)]),
            host: Some(5_400),
            ..Book::default()
        },
        ..Window::default()
    };
    let mut acc = RowAcc::new(HZ);
    acc.add(&w);
    let row = acc.finish(meta());
    assert_eq!(row.by, vec![("big".to_string(), 5)]);
    assert_eq!(row.by_other, (1, 0));
}

#[test]
fn ticks_become_milliseconds_rounded_to_nearest() {
    assert_eq!(ms_of(1_499, 1_000_000), 1);
    assert_eq!(ms_of(1_500, 1_000_000), 2);
    assert_eq!(ms_of(24_000_000, 24_000_000), 1000);
    assert!(ms_of(u64::MAX, 24_000_000) > 0, "no overflow");
    assert_eq!(signed_ms(-1_500, 1_000_000), -2);
}

#[test]
fn the_storm_fields_round_trip_flat_in_the_row_and_a_missing_one_stays_unknown() {
    let storm = Storm {
        lag_ms_max: Some(41_000),
        load1_max_c: Some(3_875),
        pressure_max: Some(2),
        thermal_max: None,
    };
    let row = RowAcc::new(HZ).finish(Meta { storm, ..meta() });
    let line = row.to_json();
    assert!(
        line.ends_with(r#","lag_ms_max":41000,"load1_max":38.75,"pressure_max":2}"#),
        "{line}"
    );
    assert_eq!(Row::from_line(&line).map(|r| r.storm), Some(storm));
    // One field alone: the other two are left out and read back as unknown, not 0.
    let one = Storm {
        pressure_max: Some(0),
        ..Storm::default()
    };
    let line = RowAcc::new(HZ)
        .finish(Meta {
            storm: one,
            ..meta()
        })
        .to_json();
    assert!(line.ends_with(r#","pressure_max":0}"#), "{line}");
    assert!(!line.contains("lag_ms_max") && !line.contains("load1_max"));
    assert_eq!(Row::from_line(&line).map(|r| r.storm), Some(one));
    // A negative or damaged value is unknown (a reader never trusts it).
    let bad = line.replace(r#""pressure_max":0"#, r#""pressure_max":-3"#);
    assert_eq!(
        Row::from_line(&bad).map(|r| r.storm),
        Some(Storm::default())
    );
    // The load average in hundredths: rounded, and a bad reading is 0.
    assert_eq!(
        (
            Storm::centi(12.345),
            Storm::centi(-1.0),
            Storm::centi(f64::NAN)
        ),
        (1235, 0, 0)
    );
    // `max` keeps the larger of each field, and an unknown never lowers a known one.
    assert_eq!(storm.max(Storm::default()), storm);
    assert_eq!(Storm::default().max(storm), storm);
    assert_eq!(
        storm
            .max(Storm {
                lag_ms_max: Some(5),
                load1_max_c: Some(9_999),
                pressure_max: Some(1),
                thermal_max: None,
            })
            .load1_max_c,
        Some(9_999)
    );
}

#[test]
fn the_thermal_level_is_a_flat_field_after_the_pressure_and_unknown_when_missing() {
    let storm = Storm {
        lag_ms_max: Some(10),
        load1_max_c: Some(100),
        pressure_max: Some(1),
        thermal_max: Some(2),
    };
    let line = RowAcc::new(HZ).finish(Meta { storm, ..meta() }).to_json();
    assert!(
        line.ends_with(r#","pressure_max":1,"thermal_max":2}"#),
        "{line}"
    );
    assert_eq!(Row::from_line(&line).map(|r| r.storm), Some(storm));
    // A row from before 2026-12-19 has no field: unknown, not nominal (0).
    let old = line.replace(r#","thermal_max":2"#, "");
    assert_eq!(
        Row::from_line(&old).map(|r| r.storm.thermal_max),
        Some(None)
    );
    // `max` keeps the hotter level, and a missing one never cools a known one.
    let hot = Storm {
        thermal_max: Some(3),
        ..Storm::default()
    };
    assert_eq!(storm.max(hot).thermal_max, Some(3));
    assert_eq!(hot.max(Storm::default()).thermal_max, Some(3));
    // The words: nominal to sleeping, and an unknown number is unknown.
    assert_eq!(
        [0, 1, 2, 3, 4, 9].map(crate::report::thermal_word),
        ["nominal", "moderate", "heavy", "trapping", "sleeping", "unknown"]
    );
    assert_eq!(hot.line().as_deref(), Some("thermal max trapping"));
}
