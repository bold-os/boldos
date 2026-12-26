//! `boldos cpu` against a ledger folder made by hand (docs/parts/cpu.md). The folder is `BOLD_CPU_DIR`; no helper is asked.

mod common;

use bold_cpu::ledger::Clock;
use bold_cpu::row::{Cost, Row, Seen, Storm};
use bold_proto::json::{self, Value};
use std::path::{Path, PathBuf};
use std::process::Output;

fn boldos(dir: &Path, args: &[&str]) -> Output {
    common::boldos_bin()
        .args(args)
        .env("BOLD_CPU_DIR", dir)
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn folder(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("boldos-cli-cpu-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// One full window-row that ended `ago_ms` ago: 300 s, 12 cores busy for 30 cpu-s: 20 s to one app, 4 s to an exited job.
fn row(ago_ms: u64) -> Row {
    let now = u64::try_from(bold_proto::time::now_ms()).unwrap();
    Row {
        ts_ms: now - ago_ms,
        dt_ms: 300_000,
        ncpu: 10,
        root: true,
        clock: Clock::Eqos,
        busy_ms: 30_000,
        by: vec![("Safari".into(), 20_000)],
        by_other: (0, 0),
        co: vec![("Safari".into(), 20_000), ("kernel_task".into(), 3_000)],
        co_other: (0, 0),
        ex: vec![("cc1".into(), 4_000)],
        ex_other: (0, 0),
        kern_ms: 6_000,
        over_ms: 0,
        held_ms: 0,
        held_in_ms: 0,
        seen: Seen::default(),
        cost: Cost::default(),
        storm: Storm {
            lag_ms_max: Some(340),
            load1_max_c: Some(1234),
            pressure_max: Some(2),
            thermal_max: None,
        },
    }
}

#[test]
fn the_verb_reads_the_folder_in_json_and_in_words_and_refuses_two_spans() {
    let d = folder("verb");
    std::fs::write(d.join("cpu.jsonl"), format!("{}\n", row(60_000).to_json())).unwrap();
    let now = bold_proto::time::now_ms();
    std::fs::write(
        d.join("status.json"),
        format!(r#"{{"v":1,"ts":{now},"mode":"root","rows":1,"unwritten":0,"dropped":0}}"#) + "\n",
    )
    .unwrap();

    let j = boldos(&d, &["cpu", "--json", "--top", "1"]);
    assert_eq!(
        j.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&j.stderr)
    );
    let v = json::parse(out(&j).trim()).unwrap();
    let data = v.get("data").unwrap();
    let names: Vec<String> = data
        .get("consumers")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .filter_map(|c| c.str_of("name"))
        .collect();
    assert_eq!(names, ["Safari"], "--top 1 keeps the largest one");
    // Process 20 s + exited 4 s + kernel 6 s = 30 s: the identity the ledger closes on.
    let a = data.get("accounted").unwrap();
    assert_eq!(a.num_of("busy_ms"), Some(30_000.0));
    assert_eq!(
        (
            a.num_of("process_pct"),
            a.num_of("exited_pct"),
            a.num_of("kernel_pct")
        ),
        (Some(66.7), Some(13.3), Some(20.0))
    );
    let storm = data.get("storm").unwrap();
    assert_eq!(
        (
            storm.num_of("lag_ms_max"),
            storm.num_of("load1_max"),
            storm.num_of("pressure_max")
        ),
        (Some(340.0), Some(12.34), Some(2.0))
    );
    let l = data.get("ledger").unwrap();
    assert_eq!(l.str_of("mode").as_deref(), Some("root"));
    assert_eq!(l.get("fresh").and_then(Value::as_bool), Some(true));
    assert_eq!(data.str_of("state").as_deref(), d.to_str());

    let t = out(&boldos(&d, &["cpu", "--hours", "2"]));
    assert!(t.contains("1 windows over 0.1 h from rows"), "{t}");
    assert!(
        t.contains("storm: worst sweep lag 340 ms, load1 max 12.34, memory pressure max warn"),
        "{t}"
    );
    assert!(t.contains("Safari"), "{t}");
    assert!(
        t.contains("ledger: as root, reads every process, wrote its status"),
        "{t}"
    );

    // A span of hours that holds no row answers with an empty report, not an error.
    let none = boldos(&d, &["cpu", "--hours", "1"]);
    assert_eq!(none.status.code(), Some(0));
    // --days with no complete day says so and which file, and exits 0 (nothing is wrong yet).
    let days = boldos(&d, &["cpu", "--days", "3"]);
    assert_eq!(days.status.code(), Some(0));
    assert!(
        out(&days).contains("no complete day in cpu-daily.jsonl yet"),
        "{}",
        out(&days)
    );
    // Two spans, a zero and a word are usage errors (64), and nothing is read.
    for bad in [
        &["cpu", "--hours", "1", "--days", "1"][..],
        &["cpu", "--hours", "0"],
        &["cpu", "--top", "x"],
    ] {
        assert_eq!(boldos(&d, bad).status.code(), Some(64), "{bad:?}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_empty_folder_says_what_to_do_and_since_boot_reads_the_kernel_without_a_folder() {
    let d = folder("empty");
    let o = boldos(&d, &["cpu", "--json"]);
    assert_eq!(o.status.code(), Some(0));
    let v = json::parse(out(&o).trim()).unwrap();
    assert_eq!(
        v.get("next").and_then(Value::as_arr).map(|a| a.len()),
        Some(1)
    );
    assert!(v
        .get("data")
        .and_then(|x| x.str_of("nothing_yet"))
        .unwrap()
        .contains("no row in cpu.jsonl"));
    let words = out(&boldos(&d, &["cpu"]));
    assert!(
        words.contains("ledger: no status here")
            && words.contains("not applied, or it has not started"),
        "{words}"
    );

    // since-boot reads the live coalitions: a number of rows is not stable, the shape is.
    let s = boldos(&d, &["cpu", "since-boot", "--json", "--top", "2"]);
    assert_eq!(
        s.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&s.stderr)
    );
    let v = json::parse(out(&s).trim()).unwrap();
    assert!(
        v.get("coalitions")
            .and_then(Value::as_arr)
            .is_some_and(|r| r.len() <= 2),
        "{v:?}"
    );
    assert_eq!(
        boldos(&d, &["cpu", "since-boot", "--bogus"]).status.code(),
        Some(64)
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_resource_argument_reads_one_file_or_all_six_and_the_default_is_the_cpu_answer_of_before() {
    let d = folder("resource");
    std::fs::write(d.join("cpu.jsonl"), format!("{}\n", row(60_000).to_json())).unwrap();
    let ts = bold_proto::time::now_ms() - 60_000;
    let io = format!(
        r#"{{"v":1,"ts":{ts},"dt_ms":300000,"windows":60,"mode":"user","io":{{"dev_w":1000,"dev_r":null,"dev_windows":60,"dev_at_ms":{ts},"dev_from_ms":{ts},"w_by":[["jobd",800]],"w_by_other":[0,0],"w_co":[],"w_co_other":[0,0],"w_ex":[],"w_ex_other":[0,0],"w_kern":150,"w_over":0,"w_held":0,"w_held_in":0,"w_sum":0,"r_sum":0,"r_co":[],"r_co_other":[0,0]}}}}"#
    );
    std::fs::write(d.join("io.jsonl"), format!("{io}\n")).unwrap();

    // The default and `--resource cpu` are the same answer: no `resource` key, the consumers as before.
    let before = out(&boldos(&d, &["cpu", "--json"]));
    let cpu = out(&boldos(&d, &["cpu", "--json", "--resource", "cpu"]));
    assert_eq!(before, cpu);
    assert!(!before.contains("\"resource\""), "{before}");

    let j = boldos(&d, &["cpu", "--json", "--resource", "io"]);
    assert_eq!(
        j.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&j.stderr)
    );
    let v = json::parse(out(&j).trim()).unwrap();
    let data = v.get("data").unwrap();
    assert_eq!(data.str_of("resource").as_deref(), Some("io"));
    assert_eq!(data.num_of("rows"), Some(1.0));
    let text = out(&boldos(&d, &["cpu", "--resource", "io"]));
    assert!(
        text.contains("jobd") && text.contains("process 80 %") && text.contains("kernel 15 %"),
        "{text}"
    );
    assert!(
        text.contains("note: The supervisor's rows share one coalition"),
        "{text}"
    );

    // A resource with no file says what to do; `all` shows the cpu part first and the other five after it.
    let en = out(&boldos(&d, &["cpu", "--resource", "en"]));
    assert!(en.contains("no row in en.jsonl yet"), "{en}");
    let all = out(&boldos(&d, &["cpu", "--resource", "all"]));
    assert!(
        all.contains("accounted:")
            && all.contains("io: 1 rows")
            && all.contains("no row in churn.jsonl yet"),
        "{all}"
    );
    // Days are that many times 24 hours of rows (these resources have no daily rollup).
    let days = boldos(&d, &["cpu", "--json", "--resource", "io", "--days", "1"]);
    assert_eq!(days.status.code(), Some(0));
    // A name that is no resource is a usage error.
    let bad = boldos(&d, &["cpu", "--resource", "disk"]);
    assert_ne!(bad.status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&d);
}
