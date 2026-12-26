use super::*;
use crate::hog::{AppRow, Energy};

const ROW: u64 = 300_000;
const T0: u64 = 1_797_600_000_000;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bold-cpu-hogs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Row `n` with Spotify at `w` watts, written to `en.jsonl` as the daemon writes it, then given to the rule.
fn row(dir: &Path, h: &mut Hogs, n: u64, w: f64) {
    let ts = T0 + n * ROW;
    let mj = (w * ROW as f64).round() as u64;
    let line = format!(
        r#"{{"v":1,"ts":{ts},"dt_ms":{ROW},"en":{{"cpu_co":[["Spotify",{mj}]],"gpu_co":[],"ane_co":[]}}}}"#
    );
    store::append_line(dir, store::EN.name, &line).unwrap();
    h.on_row(&EnergyRow {
        ts_ms: ts,
        dt_ms: ROW,
        apps: vec![AppRow {
            name: "Spotify".into(),
            energy: Energy {
                cpu_mj: mj,
                ..Energy::default()
            },
            procs: Vec::new(),
        }],
    });
}

fn events(dir: &Path) -> Vec<String> {
    logged(dir).filter_map(|v| v.str_of("event")).collect()
}

#[test]
fn a_restart_reads_the_open_hog_and_the_usual_back_and_says_nothing_twice() {
    let d = tmp("restart");
    let mut h = Hogs::new(&d, ROW, store::MAX_BYTES);
    for n in 1..=40 {
        row(&d, &mut h, n, 0.3);
    }
    h.rebuild_if(1, T0 + 40 * ROW);
    assert!(events(&d).is_empty());
    for n in 41..=50 {
        row(&d, &mut h, n, 1.2);
    }
    assert_eq!(events(&d), ["opened"]);
    let status = |d: &Path| std::fs::read_to_string(d.join(STATUS)).unwrap();
    assert!(
        status(&d).contains("4 times its usual 0.3 W"),
        "{}",
        status(&d)
    );

    // A new daemon: the same open hog, and the hog's own rows are not its usual.
    let mut h = Hogs::new(&d, ROW, store::MAX_BYTES);
    h.rebuild_if(2, T0 + 50 * ROW);
    for n in 51..=60 {
        row(&d, &mut h, n, 1.2);
    }
    assert_eq!(events(&d), ["opened"], "no second open");
    assert!(
        status(&d).contains("4 times its usual 0.3 W"),
        "{}",
        status(&d)
    );

    // Off: the open one closes at once, recorded once, and the file says so.
    h.set_on(false, T0 + 61 * ROW);
    assert_eq!(events(&d), ["opened", "closed"]);
    assert!(status(&d).contains("\"open\":[]"), "{}", status(&d));
    assert!(status(&d).contains("\"on\":false"), "{}", status(&d));
    // The record holds what a later choice about the app would need.
    let last = logged(&d).last().unwrap();
    for k in [
        "start", "end", "w_mean", "w_max", "usual_w", "line_w", "cpu_wh", "gpu_wh", "ane_wh",
        "procs",
    ] {
        assert!(last.get(k).is_some(), "{k}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_rows_of_a_closed_hog_are_not_in_the_usual() {
    let d = tmp("excluded");
    let mut h = Hogs::new(&d, ROW, store::MAX_BYTES);
    for n in 1..=40 {
        row(&d, &mut h, n, 0.3);
    }
    h.rebuild_if(1, T0 + 40 * ROW);
    // 30 hot rows, then quiet: the close, and 12 more so that no hot row is in the hour being judged.
    for n in 41..=70 {
        row(&d, &mut h, n, 1.2);
    }
    for n in 71..=85 {
        row(&d, &mut h, n, 0.3);
    }
    assert_eq!(events(&d), ["opened", "closed"]);
    let usual = |episodes| usuals(&d, ROW, T0 + 85 * ROW, episodes).0["Spotify"];
    assert!((usual(h.episodes()) - 0.3).abs() < 1e-6);
    assert!((usual(Vec::new()) - 1.2).abs() < 1e-6, "the control");
    let _ = std::fs::remove_dir_all(&d);
}

/// A quiet app (0.015 W for `quiet` rows), then `hot` rows of 0.8 W.
fn quiet_then_hot(name: &str, quiet: u64, hot: u64) -> (PathBuf, Hogs) {
    let d = tmp(name);
    let mut h = Hogs::new(&d, ROW, store::MAX_BYTES);
    h.rebuild_if(1, T0);
    for n in 1..=quiet + hot {
        row(&d, &mut h, n, if n <= quiet { 0.015 } else { 0.8 });
    }
    (d, h)
}

#[test]
fn a_quiet_app_that_runs_away_is_noted_once_the_ledger_has_a_day_of_rows() {
    let (d, _) = quiet_then_hot("quiet-nine", 300, 9);
    assert!(events(&d).is_empty());
    let (d2, h) = quiet_then_hot("quiet", 300, 40);
    // Open since the 10th hot row, through the hourly rebuilds: the runaway is not its usual.
    assert_eq!(events(&d2), ["opened"]);
    assert!(h.rebuilds > 20, "{}", h.rebuilds);
    let status = std::fs::read_to_string(d2.join(STATUS)).unwrap();
    assert!(
        status.contains("drawn too little here to have a usual, so the line is 0.5 W"),
        "{status}"
    );
    assert_eq!(h.det.open().next().map(|e| e.sum.ms), Some(40 * ROW));
    // A new ledger holds an app with no usual to 3 W.
    let (d3, _) = quiet_then_hot("quiet-new", 50, 40);
    assert!(events(&d3).is_empty());
    for d in [d, d2, d3] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn a_steady_heavy_app_from_a_fresh_start_is_noted_for_a_day_and_closes_as_learned() {
    let d = tmp("learned");
    let mut h = Hogs::new(&d, ROW, store::MAX_BYTES);
    h.rebuild_if(1, T0);
    for n in 1..=299 {
        row(&d, &mut h, n, 4.0);
    }
    assert_eq!(events(&d), ["opened"]);
    for n in 300..=400 {
        row(&d, &mut h, n, 4.0);
    }
    assert_eq!(events(&d), ["opened", "closed"]);
    let last = logged(&d).last().unwrap();
    assert_eq!(last.str_of("reason").as_deref(), Some("learned"));
    let mut h = Hogs::new(&d, ROW, store::MAX_BYTES);
    h.rebuild_if(2, T0 + 400 * ROW);
    for n in 401..=430 {
        row(&d, &mut h, n, 4.0);
    }
    assert_eq!(events(&d), ["opened", "closed"], "it does not open again");
    let _ = std::fs::remove_dir_all(&d);
}

/// The read of the usuals on FULL rows files (`en.jsonl` and `en.1.jsonl` of 16 MiB each), in the daemon's own CPU. It
/// runs at start and once a day. A measurement, run by hand in release mode:
///
/// `cargo test --release -p bold-cpu --lib usual_cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement: run it by hand, in release mode"]
fn usual_cost_on_full_rows_files() {
    let d = tmp("cost");
    let list = |n: usize, k: u64| {
        (0..n)
            .map(|i| {
                format!(
                    r#"["com.example.Application{i:02}",{}]"#,
                    k / (i as u64 + 1)
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let row = |n: u64| {
        format!(
            r#"{{"v":1,"ts":{},"dt_ms":{ROW},"windows":10,"mode":"root","en":{{"sum":{{"cpu_mj":900000,"gpu_mj":90000,"ane_mj":0,"gpu_ms":900}},"cpu_by":[{}],"cpu_by_other":[300,900],"cpu_co":[{}],"cpu_co_other":[200,900],"cpu_ex":[{}],"cpu_ex_other":[10,9],"gpu_co":[{}],"gpu_co_other":[1,9],"ane_co":[],"ane_co_other":[0,0],"gpu_ms_co":[{}],"gpu_ms_co_other":[1,9]}}}}"#,
            T0 + n * ROW,
            list(16, 900_000),
            list(16, 900_000),
            list(8, 90_000),
            list(8, 60_000),
            list(8, 900),
        )
    };
    let (mut n, mut bytes, mut file) = (0u64, 0u64, store::EN.old);
    loop {
        let line = row(n);
        bytes += line.len() as u64 + 1;
        store::append_line(&d, file, &line).unwrap();
        n += 1;
        if bytes >= store::MAX_BYTES {
            if file == store::EN.name {
                break;
            }
            (file, bytes) = (store::EN.name, 0);
        }
    }
    let hz = bold_sys::timebase_hz().unwrap();
    let now = T0 + n * ROW;
    // Two hour-long hogs a day for each app, over the whole span of the files (most are older than 14 days).
    let episodes: Vec<(String, u64, u64, bool)> = (0..n / 144)
        .flat_map(|k| {
            (0..16u64).map(move |i| {
                let start = T0 + k * 144 * ROW;
                (
                    format!("com.example.Application{i:02}"),
                    start,
                    start + 12 * ROW,
                    i % 2 == 0,
                )
            })
        })
        .collect();
    for _ in 0..3 {
        let list = episodes.clone();
        let a = crate::sweep::own_cpu_ticks();
        let u = usuals(&d, ROW, now, list);
        let ms = (crate::sweep::own_cpu_ticks() - a) * 1000 / hz;
        bold_proto::logeln!("{n} rows, {} apps with a usual, {ms} ms of CPU", u.0.len());
        assert_eq!(u.0.len(), 16);
    }
    let _ = std::fs::remove_dir_all(&d);
}
