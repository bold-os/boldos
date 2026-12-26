use super::*;

const NOW: u64 = 1_797_600_000_000;

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("bold-cpu-resrep-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn put(d: &Path, file: &str, lines: &[String]) {
    std::fs::write(d.join(file), lines.join("\n") + "\n").unwrap();
}

fn io_row(ts: u64, dev_w: &str, w_by: &str, w_ex: &str, kern: i64) -> String {
    format!(
        r#"{{"v":1,"ts":{ts},"dt_ms":300000,"windows":60,"mode":"normal","io":{{"dev_w":{dev_w},"dev_r":1000,"dev_windows":60,"dev_at_ms":{ts},"dev_from_ms":{ts},"w_by":{w_by},"w_by_other":[2,100],"w_co":[],"w_co_other":[0,0],"w_ex":{w_ex},"w_ex_other":[0,0],"w_kern":{kern},"w_over":0,"w_held":0,"w_held_in":0,"w_sum":0,"r_sum":600,"r_co":[["a",600]],"r_co_other":[0,0]}}}}"#
    )
}

#[test]
fn rows_of_a_span_add_up_by_name_and_the_io_share_is_against_the_host_total() {
    let d = dir("io");
    put(
        &d,
        "io.jsonl",
        &[
            io_row(
                NOW - 600_000,
                "1000",
                r#"[["jobd",500],["cc",300]]"#,
                r#"[["jobd",50]]"#,
                50,
            ),
            io_row(
                NOW - 300_000,
                "2000",
                r#"[["jobd",700],["xx",100]]"#,
                "[]",
                100,
            ),
            // Too old: outside the one-hour span.
            io_row(NOW - 7_200_000, "9999", r#"[["old",9999]]"#, "[]", 0),
        ],
    );
    let r = report(&d, "io", 1, NOW, 8).unwrap();
    assert_eq!(
        r.num_of("rows"),
        Some(2.0),
        "the old row is outside the span"
    );
    assert_eq!(r.num_of("span_h"), Some(0.2), "two rows of 5 minutes");
    let secs = r.get("sections").and_then(Value::as_arr).unwrap();
    let w_by = secs.first().unwrap();
    let items = w_by.get("items").and_then(Value::as_arr).unwrap();
    assert_eq!(
        items.first().unwrap().str_of("name").as_deref(),
        Some("jobd")
    );
    assert_eq!(
        items.first().unwrap().num_of("value"),
        Some(1200.0),
        "500 + 700"
    );
    // Total = named (500 + 300 + 700 + 100 = 1600) + the two `other` sums (100 each) = 1800.
    assert_eq!(w_by.num_of("total"), Some(1800.0));
    let lines = r.get("lines").and_then(Value::as_arr).unwrap();
    let w = lines.first().unwrap().as_str().unwrap();
    // by = 1800, ex = 50, kern 150, of 3000: 60 %, 1.7 %, 5 %.
    assert!(
        w.contains("process 60 %") && w.contains("of 3000 bytes") && w.contains("in 2 of 2 rows"),
        "{w}"
    );
    assert!(
        w.contains("exited 1.7 %") && w.contains("kernel 5 %"),
        "{w}"
    );
    // The reads line: coalitions hold 1200 of 2000.
    assert!(
        lines
            .get(1)
            .unwrap()
            .as_str()
            .unwrap()
            .contains("60 % of 2000"),
        "{lines:?}"
    );
    // A span with no row: None, and the sentence says what to do.
    assert!(report(&d, "io", 1, NOW - 86_400_000, 8).is_none());
    assert!(nothing_yet("io").contains("io.jsonl"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_row_without_a_host_total_is_attribution_only_and_never_a_percentage() {
    let d = dir("nodev");
    put(
        &d,
        "io.jsonl",
        &[io_row(NOW - 1000, "null", r#"[["jobd",500]]"#, "[]", 0)],
    );
    let r = report(&d, "io", 1, NOW, 8).unwrap();
    let w = r
        .get("lines")
        .and_then(Value::as_arr)
        .unwrap()
        .first()
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert!(w.contains("no host disk total") && !w.contains('%'), "{w}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_level_takes_the_largest_and_the_last_row_only_and_a_counter_adds() {
    let d = dir("mem");
    let row = |ts: u64, max: &str, last: &str| {
        format!(
            r#"{{"v":1,"ts":{ts},"dt_ms":300000,"windows":60,"mode":"normal","mem":{{"passes":10,"host":{{"ram_mb":16384,"free_mb":100,"file_mb":2000,"anon_mb":5000,"cmp_mb":300,"cmp_logical_mb":900,"rest_mb":9000,"swap_used_mb":0,"zone_mb":null}},"fp_sum_last_mb":4000,"fp_co_max":{max},"fp_co_max_other":[0,0],"fp_co_last":{last},"fp_co_last_other":[0,0],"fp_p":null,"fp_p_why":"needs root: x","swapin_co":[],"swapin_other":[0,0]}}}}"#
        )
    };
    put(
        &d,
        "mem.jsonl",
        &[
            row(NOW - 600_000, r#"[["a",900]]"#, r#"[["a",800]]"#),
            row(NOW - 300_000, r#"[["a",700]]"#, r#"[["b",50]]"#),
        ],
    );
    let r = report(&d, "mem", 1, NOW, 8).unwrap();
    let secs = r.get("sections").and_then(Value::as_arr).unwrap();
    let item = |i: usize| {
        secs.get(i)
            .unwrap()
            .get("items")
            .and_then(Value::as_arr)
            .unwrap()
            .first()
            .unwrap()
            .clone()
    };
    assert_eq!(
        item(0).num_of("value"),
        Some(900.0),
        "the largest, not 1600"
    );
    assert_eq!(
        item(1).str_of("name").as_deref(),
        Some("b"),
        "the last row only"
    );
    let swap = secs.get(3).unwrap();
    assert_eq!(
        (
            swap.str_of("title").as_deref(),
            swap.str_of("unit").as_deref()
        ),
        (Some("swapped in by coalition"), Some("bytes"))
    );
    let l = r.get("lines").and_then(Value::as_arr).unwrap();
    assert!(
        l.first()
            .unwrap()
            .as_str()
            .unwrap()
            .contains("rest 9000 (RAM less those four"),
        "{l:?}"
    );
    assert!(l.iter().any(|x| x
        .as_str()
        .is_some_and(|s| s.starts_with("no process list: needs root"))));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_other_resources_say_their_sums_and_an_unknown_name_is_none() {
    let d = dir("en");
    put(
        &d,
        "en.jsonl",
        &[format!(
            r#"{{"v":1,"ts":{},"dt_ms":300000,"windows":60,"mode":"normal","en":{{"sum":{{"cpu_mj":3000000,"gpu_mj":300000,"ane_mj":0,"gpu_ms":1500}},"cpu_by":[["x",3000000]],"cpu_by_other":[0,0]}}}}"#,
            NOW - 1000
        )],
    );
    let r = report(&d, "en", 1, NOW, 8).unwrap();
    let l = r
        .get("lines")
        .and_then(Value::as_arr)
        .unwrap()
        .first()
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        l.contains("CPU 3000.0 J (10.00 W)") && l.contains("GPU 300.0 J (1.00 W)"),
        "{l}"
    );
    assert!(
        report(&d, "cpu", 1, NOW, 8).is_none(),
        "cpu has its own report"
    );
    assert!(report(&d, "nope", 1, NOW, 8).is_none());
    assert!(
        r.get("notes")
            .and_then(Value::as_arr)
            .is_some_and(|n| !n.is_empty()),
        "the shared-coalition caveat"
    );
    let _ = std::fs::remove_dir_all(&d);
}
