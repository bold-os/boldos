use super::*;
use crate::cumul::ProcIn;
use crate::ledger::{CoalReading, Pass, Proc, ProcRead, Sweep};
use crate::store::{CHURN, EN, IO, LW, MEM};
use bold_sys::HostTicks;
use std::path::Path;

const T0: u64 = 1_797_600_000_000;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bold-cpu-res-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A coalition's counters with the given slots set; the kernel "wrote" 50 slots.
fn usage(slots: &[(usize, u64)]) -> CoalUsage {
    let mut raw = [0u64; bold_sys::CRU_RAW];
    for (i, v) in slots {
        raw[*i] = *v;
    }
    CoalUsage {
        tasks_started: 0,
        tasks_exited: 0,
        nonempty_ns: 0,
        ledger_ticks: 0,
        eqos_ticks: Some(0),
        eqos_len: 7,
        slots: 50,
        raw,
    }
}

struct P {
    pid: i32,
    cid: Cid,
    name: &'static str,
    /// Disk bytes written, logical writes, energy nJ.
    v: [u64; 3],
}

fn pass(n: u64, coals: &[(Cid, Vec<(usize, u64)>)], procs: &[P], jetsam: Jetsam) -> PassData {
    let h = HostTicks {
        user: 1_000_000 + 1000 * n as u32,
        system: 0,
        idle: 5,
        nice: 0,
    };
    let sweep = Sweep {
        ts_ms: T0 + n * 30_000,
        host_a: h,
        host_b: h,
        clock: crate::ledger::Clock::Eqos,
        coals: coals
            .iter()
            .map(|(id, _)| CoalReading { id: *id, ticks: n })
            .collect(),
    };
    PassData {
        pass: Pass {
            sweep,
            procs: procs
                .iter()
                .map(|p| Proc {
                    pid: p.pid,
                    ppid: 1,
                    start_us: (T0 - 5_000_000) * 1000,
                    cid: p.cid,
                    read: ProcRead::Read,
                    own: 0,
                    kids: 0,
                    name: p.name.to_string(),
                })
                .collect(),
        },
        usage: coals.iter().map(|(id, s)| (*id, usage(s))).collect(),
        res_procs: procs
            .iter()
            .map(|p| ProcIn {
                pid: p.pid,
                start_us: (T0 - 5_000_000) * 1000,
                cid: p.cid,
                vals: Some(p.v),
            })
            .collect(),
        jetsam,
        sweep_us: 1,
        us: 2,
    }
}

fn disks_file(dir: &Path, at: u64, read: u64, written: u64) -> PathBuf {
    let p = dir.join("disks-status.json");
    std::fs::write(
        &p,
        format!(
            r#"{{"sampledAtMs":{at},"disks":[{{"id":"d1","attached":true,"sinceBootReadBytes":{read},"sinceBootWrittenBytes":{written}}}]}}"#
        ),
    )
    .unwrap();
    p
}

fn line(rows: &[(RowFile, String)], file: RowFile) -> Value {
    let l = &rows.iter().find(|(f, _)| *f == file).expect(file.name).1;
    json::parse(l).unwrap()
}

fn sum_named(v: &Value, key: &str) -> u64 {
    v.get(key)
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .map(|e| e.as_arr().unwrap()[1].as_f64().unwrap() as u64)
        .sum()
}

fn other(v: &Value, key: &str) -> u64 {
    v.get(key).unwrap().as_arr().unwrap()[1].as_f64().unwrap() as u64
}

/// Two passes of a small Mac: coalition 600 ("jobd") wrote 5,000 bytes of which its one process 3,000; coalition 700 is new
/// and wrote 400 with no live process; coalition 1 (the kernel) wrote 2,000. The guard's file says the disks wrote 7,500.
fn two_passes(dir: &Path) -> (Res, Vec<(RowFile, String)>) {
    let mut led = Ledger::new(1_000_000, 300_000);
    let disks = dir.join("disks-status.json");
    let mut res = Res::new(false, disks);
    let w = cru::BYTES_WRITTEN;
    let r = cru::BYTES_READ;
    let procs0 = [P {
        pid: 200,
        cid: 600,
        name: "jobd",
        v: [800, 50, 1_000_000_000],
    }];
    let c0 = vec![
        (1u64, vec![(w, 10_000u64), (r, 5)]),
        (
            600,
            vec![
                (w, 1000),
                (r, 100),
                (cru::ENERGY_NJ, 1_000_000_000),
                (cru::GPU_ENERGY_NJ, 0),
            ],
        ),
    ];
    disks_file(dir, T0, 1_000, 1_000_000);
    let d0 = pass(0, &c0, &procs0, Jetsam::NotRoot);
    let o = led.pass(&d0.pass);
    res.on_pass(&d0, &led, o.restart.is_some());
    assert!(res.windows() == 0, "the first pass is a baseline");

    let procs1 = [P {
        pid: 200,
        cid: 600,
        name: "jobd",
        v: [3_800, 650, 4_000_000_000],
    }];
    let c1 = vec![
        (1u64, vec![(w, 12_000), (r, 5)]),
        (
            600,
            vec![
                (w, 6000),
                (r, 800),
                (cru::LOGICAL_IMMEDIATE, 400),
                (cru::LOGICAL_DEFERRED, 300),
                (cru::LOGICAL_METADATA, 100),
                (cru::LOGICAL_EXTERNAL[0], 11),
                (cru::ENERGY_NJ, 6_000_000_000),
                (cru::GPU_ENERGY_NJ, 2_000_000_000),
                (cru::GPU_TIME, 50_000_000),
                (cru::TASKS_STARTED, 7),
                (cru::INTERRUPT_WAKEUPS, 30),
                (cru::PHYS_FOOTPRINT, 300 << 20),
                (cru::SWAPINS, 4096),
            ],
        ),
        (700, vec![(w, 400), (cru::PHYS_FOOTPRINT, 100 << 20)]),
    ];
    // The host's disks wrote 100 bytes more than any coalition says.
    disks_file(dir, T0 + 30_000, 2_000, 1_000_000 + 7_500);
    let d1 = pass(1, &c1, &procs1, Jetsam::NotRoot);
    let o = led.pass(&d1.pass);
    res.on_pass(&d1, &led, o.restart.is_some());
    assert_eq!(res.windows(), 1);
    let rows = res.take_rows();
    (res, rows)
}

#[test]
fn the_io_row_names_the_writers_and_closes_against_the_guards_total() {
    let d = tmp("io");
    let (_, rows) = two_passes(&d);
    let io = line(&rows, IO);
    let b = io.get("io").unwrap();
    assert_eq!(io.num_of("windows"), Some(1.0));
    assert_eq!(io.str_of("mode").as_deref(), Some("user"));
    assert_eq!(b.num_of("dev_w"), Some(7_500.0));
    assert_eq!(b.num_of("dev_r"), Some(1_000.0));
    // 600 and 700 wrote 5,400 together, the kernel 2,000: by the coalition, ΔC 7,400.
    assert_eq!(b.num_of("w_sum"), Some(7_400.0));
    assert_eq!(sum_named(b, "w_co"), 7_400);
    // By process: jobd 3,000, and kernel_task's own 2,000 (coalition 1's remainder).
    let by: Vec<(String, u64)> = b
        .get("w_by")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .map(|e| {
            let a = e.as_arr().unwrap();
            (
                a[0].as_str().unwrap().to_string(),
                a[1].as_f64().unwrap() as u64,
            )
        })
        .collect();
    assert_eq!(
        by,
        [
            ("jobd".to_string(), 3_000),
            ("kernel_task".to_string(), 2_000)
        ]
    );
    // The identity, from the row's own numbers: by + ex + kern + held - held_in = dev.
    let (held, held_in, kern) = (
        b.num_of("w_held").unwrap(),
        b.num_of("w_held_in").unwrap(),
        b.num_of("w_kern").unwrap(),
    );
    assert_eq!(
        (held, held_in, kern),
        (2_400.0, 0.0, 100.0),
        "jobd's 2,000 and 700's 400 are held; the host wrote 100 more"
    );
    let lhs = sum_named(b, "w_by")
        + other(b, "w_by_other")
        + sum_named(b, "w_ex")
        + other(b, "w_ex_other");
    assert_eq!(lhs as f64 + kern + held - held_in, 7_500.0);
    // Reads: coalition 600 read 700; the guard's file says 1,000 (the rest is other coalitions' not in this fixture).
    assert_eq!(b.num_of("r_sum"), Some(700.0));
    assert_eq!(sum_named(b, "r_co"), 700);
    assert_eq!(
        b.get("r_co").unwrap().as_arr().unwrap()[0]
            .as_arr()
            .unwrap()[0]
            .as_str(),
        Some("jobd")
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_missing_or_stale_host_total_makes_the_totals_null_and_says_so() {
    let d = tmp("nodev");
    let mut led = Ledger::new(1_000_000, 300_000);
    let mut res = Res::new(false, d.join("none.json"));
    let w = cru::BYTES_WRITTEN;
    for n in 0..2u64 {
        let c = vec![(600u64, vec![(w, 100 + 50 * n)])];
        let p = [P {
            pid: 9,
            cid: 600,
            name: "x",
            v: [100 + 50 * n, 0, 0],
        }];
        let dd = pass(n, &c, &p, Jetsam::NotRoot);
        let o = led.pass(&dd.pass);
        res.on_pass(&dd, &led, o.restart.is_some());
    }
    assert_eq!(res.note().str_of("dev").as_deref(), Some("no file"));
    let rows = res.take_rows();
    let b = line(&rows, IO);
    let b = b.get("io").unwrap();
    assert!(b.get("dev_w") == Some(&Value::Null) && b.get("dev_r") == Some(&Value::Null));
    assert_eq!(b.num_of("dev_windows"), Some(0.0));
    // Still attributed: the coalition and the process wrote 50.
    assert_eq!(sum_named(b, "w_co"), 50);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn logical_writes_and_energy_rows_are_in_their_units() {
    let d = tmp("lw-en");
    let (_, rows) = two_passes(&d);
    let lw = line(&rows, LW);
    let l = lw.get("lw").unwrap();
    let s = l.get("sum").unwrap();
    assert_eq!(
        (
            s.num_of("imm"),
            s.num_of("def"),
            s.num_of("inv"),
            s.num_of("meta"),
            s.num_of("ext")
        ),
        (Some(400.0), Some(300.0), Some(0.0), Some(100.0), Some(11.0))
    );
    // The coalition's logical writes are 800 (imm + def + inv + meta); its process says 600 of them.
    assert_eq!(sum_named(l, "co"), 800);
    assert_eq!(sum_named(l, "by"), 600);
    let en = line(&rows, EN);
    let e = en.get("en").unwrap();
    let s = e.get("sum").unwrap();
    assert_eq!(
        (
            s.num_of("cpu_mj"),
            s.num_of("gpu_mj"),
            s.num_of("ane_mj"),
            s.num_of("gpu_ms")
        ),
        (Some(5000.0), Some(2000.0), Some(0.0), Some(50.0))
    );
    assert_eq!(sum_named(e, "cpu_co"), 5000, "mJ");
    assert_eq!(sum_named(e, "cpu_by"), 3000);
    assert_eq!(sum_named(e, "gpu_co"), 2000);
    assert_eq!(sum_named(e, "gpu_ms_co"), 50);
    let ch = line(&rows, CHURN);
    let c = ch.get("churn").unwrap();
    assert_eq!(
        (c.num_of("born_sum"), c.num_of("iwk_sum")),
        (Some(7.0), Some(30.0))
    );
    assert_eq!(sum_named(c, "born"), 7);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_memory_row_is_a_level_with_the_host_books_and_says_why_it_has_no_process_list() {
    let d = tmp("mem");
    let (_, rows) = two_passes(&d);
    let mem = line(&rows, MEM);
    let m = mem.get("mem").unwrap();
    assert_eq!(m.num_of("passes"), Some(2.0));
    // Footprints at the last pass: 300 MB and 100 MB; the max over the row is the same names.
    assert_eq!(sum_named(m, "fp_co_last"), 400);
    assert_eq!(m.num_of("fp_sum_last_mb"), Some(400.0));
    assert_eq!(
        m.get("fp_co_max").unwrap().as_arr().unwrap()[0]
            .as_arr()
            .unwrap()[0]
            .as_str(),
        Some("jobd")
    );
    assert!(m.get("fp_p") == Some(&Value::Null));
    assert!(m.str_of("fp_p_why").unwrap().contains("needs root"));
    assert_eq!(sum_named(m, "swapin_co"), 4096);
    // The host books are the sysctls of this Mac: present and sane.
    let h = m.get("host").unwrap();
    assert!(h.num_of("ram_mb").unwrap() >= 1024.0);
    assert!(h.num_of("free_mb").is_some() && h.num_of("anon_mb").is_some());
    let _ = std::fs::remove_dir_all(&d);
}

/// The `mem` block of a row over passes with these footprints (MB by coalition).
fn mem_row(name: &str, passes: &[Vec<(Cid, u64)>], procs: &[P]) -> Value {
    let d = tmp(name);
    let mut led = Ledger::new(1_000_000, 300_000);
    let mut res = Res::new(false, d.join("none.json"));
    for (n, fps) in passes.iter().enumerate() {
        let c: Vec<_> = fps
            .iter()
            .map(|(id, mb)| (*id, vec![(cru::PHYS_FOOTPRINT, mb << 20)]))
            .collect();
        let dd = pass(n as u64, &c, procs, Jetsam::NotRoot);
        let o = led.pass(&dd.pass);
        res.on_pass(&dd, &led, o.restart.is_some());
    }
    let row = line(&res.take_rows(), MEM);
    let _ = std::fs::remove_dir_all(&d);
    row.get("mem").unwrap().clone()
}

#[test]
fn footprints_of_coalitions_with_one_name_are_added_at_each_pass() {
    let node = |pid, cid| P {
        pid,
        cid,
        name: "node",
        v: [0; 3],
    };
    let m = mem_row(
        "same-name",
        &[
            vec![(600, 4_000), (601, 50)],
            vec![(600, 3_000), (601, 500)],
        ],
        &[node(9, 600), node(10, 601)],
    );
    assert_eq!(sum_named(&m, "fp_co_last"), 3_500);
    assert_eq!(m.num_of("fp_sum_last_mb"), Some(3_500.0));
    // The largest sum at one pass, not the sum of each one's largest.
    assert_eq!(sum_named(&m, "fp_co_max"), 4_050);
}

#[test]
fn the_other_of_the_footprints_holds_every_name_past_the_list() {
    let fps: Vec<(Cid, u64)> = (0..40).map(|i| (600 + i, 100 + i)).collect();
    let m = mem_row("fp-other", &[fps.clone(), fps], &[]);
    let sum = (0..40).map(|i| 100 + i).sum::<u64>();
    assert_eq!(m.num_of("fp_sum_last_mb"), Some(sum as f64));
    for (list, rest) in [
        ("fp_co_last", "fp_co_last_other"),
        ("fp_co_max", "fp_co_max_other"),
    ] {
        assert_eq!(m.get(list).unwrap().as_arr().unwrap().len(), 16);
        let names = m.get(rest).unwrap().as_arr().unwrap()[0].as_f64();
        assert_eq!(names, Some(24.0), "{rest}");
        assert_eq!(sum_named(&m, list) + other(&m, rest), sum, "{list}");
    }
}

fn jm(pid: i32, name: &[u8], pages: u64, comp: u64, iok: u64) -> bold_sys::JetsamEntry {
    let mut n = [0u8; 33];
    n[..name.len()].copy_from_slice(name);
    bold_sys::JetsamEntry {
        pid,
        name: n,
        fds: 0,
        pages,
        regions: 0,
        compressed_pages: comp,
        iokit_pages: iok,
    }
}

/// The root part, from a hand-made snapshot (a normal user cannot take one): the largest footprints first, named by the
/// ledger's name when it has one and by the snapshot's own otherwise, in bytes from pages.
#[test]
fn the_biggest_processes_come_from_the_snapshot_largest_first_and_named() {
    let procs = [
        jm(5, b"small", 10, 1, 0),
        jm(7, b"windowserver", 5_000, 100, 40),
        jm(9, b"Safari", 9_000, 4_000, 3),
        jm(11, b"idle", 0, 0, 0),
    ];
    let top = fp_top(&procs, 16_384, 2, |pid| {
        (pid == 9).then(|| "Safari (bundle)".to_string())
    });
    assert_eq!(
        top,
        [
            (
                "Safari (bundle)".to_string(),
                9_000 * 16_384,
                4_000 * 16_384,
                3 * 16_384
            ),
            (
                "windowserver".to_string(),
                5_000 * 16_384,
                100 * 16_384,
                40 * 16_384
            )
        ]
    );
    // Negative control: a zero footprint is never listed, even with room.
    assert_eq!(fp_top(&procs, 16_384, 10, |_| None).len(), 3);
}

#[test]
fn a_root_pass_puts_the_process_list_and_the_zone_map_in_the_row() {
    let d = tmp("root");
    let mut led = Ledger::new(1_000_000, 300_000);
    let mut res = Res::new(true, d.join("none.json"));
    let w = cru::BYTES_WRITTEN;
    for n in 0..2u64 {
        let c = vec![(
            600u64,
            vec![(w, 100 + 50 * n), (cru::PHYS_FOOTPRINT, 64 << 20)],
        )];
        let p = [P {
            pid: 9,
            cid: 600,
            name: "jobd",
            v: [100 + 50 * n, 0, 0],
        }];
        let jet = Jetsam::Read {
            procs: vec![jm(9, b"jobd-snapshot", 4_096, 512, 8)],
            zone: None,
        };
        let dd = pass(n, &c, &p, jet);
        let o = led.pass(&dd.pass);
        res.on_pass(&dd, &led, o.restart.is_some());
    }
    assert_eq!(res.note().str_of("fp_p").as_deref(), Some("ok"));
    let rows = res.take_rows();
    let mem = line(&rows, MEM);
    let m = mem.get("mem").unwrap();
    let fp = m.get("fp_p").unwrap().as_arr().unwrap();
    assert_eq!(fp.len(), 1);
    let e = fp[0].as_arr().unwrap();
    assert_eq!(
        e[0].as_str(),
        Some("jobd"),
        "the ledger's name wins over the snapshot's"
    );
    // 16 KiB pages on Apple silicon, 4 KiB on Intel.
    let mb = |pages: usize| Some(((pages * bold_sys::page_size().unwrap()) >> 20) as f64);
    assert_eq!(
        (e[1].as_f64(), e[2].as_f64(), e[3].as_f64()),
        (mb(4_096), mb(512), Some(0.0)),
        "MB: 4096 pages of 16 KiB = 64 MB"
    );
    assert_eq!(mem.str_of("mode").as_deref(), Some("root"));
    assert!(m.get("fp_p_why").is_none());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_kernel_with_too_few_slots_is_refused_and_writes_no_row() {
    let d = tmp("layout");
    let mut led = Ledger::new(1_000_000, 300_000);
    let mut res = Res::new(false, d.join("none.json"));
    for n in 0..3u64 {
        let c = vec![(600u64, vec![(cru::BYTES_WRITTEN, 100 * n)])];
        let mut dd = pass(n, &c, &[], Jetsam::NotRoot);
        for (_, u) in &mut dd.usage {
            u.slots = 44;
        }
        let o = led.pass(&dd.pass);
        res.on_pass(&dd, &led, o.restart.is_some());
    }
    assert_eq!(
        res.note().get("layout").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(res.note().str_of("dev").as_deref(), Some("layout"));
    assert!(res.take_rows().is_empty());
    // Negative control: the same passes on a kernel with the slots make a window.
    let mut res = Res::new(false, d.join("none.json"));
    let mut led = Ledger::new(1_000_000, 300_000);
    for n in 0..3u64 {
        let c = vec![(600u64, vec![(cru::BYTES_WRITTEN, 100 * n)])];
        let dd = pass(n, &c, &[], Jetsam::NotRoot);
        let o = led.pass(&dd.pass);
        res.on_pass(&dd, &led, o.restart.is_some());
    }
    assert_eq!(res.windows(), 2);
    let _ = std::fs::remove_dir_all(&d);
}

fn named(m: &BTreeMap<String, u64>, n: usize, div: u64) -> (Value, Value) {
    let mut f = Vec::new();
    push_named(&mut f, ("list", "other"), m, n, div);
    let rest = f.pop().unwrap().1;
    (f.pop().unwrap().1, rest)
}

#[test]
fn every_list_is_bounded_whatever_the_number_of_names() {
    let mut m = BTreeMap::new();
    for i in 0..500u64 {
        m.insert(format!("name{i:03}"), 1_000_000 + i);
    }
    let (top, other) = named(&m, 16, 1);
    assert_eq!(top.as_arr().unwrap().len(), 16);
    assert_eq!(other.as_arr().unwrap()[0].as_f64(), Some(484.0));
    // A name that rounds to 0 in the row's unit joins the other: 400,000 nJ is 0 mJ.
    let mut e = BTreeMap::new();
    e.insert("big".to_string(), 3_000_000_000u64);
    e.insert("tiny".to_string(), 400_000);
    let (top, other) = named(&e, 8, 1_000_000);
    assert_eq!(top.as_arr().unwrap().len(), 1, "{top:?}");
    assert_eq!(other.as_arr().unwrap()[0].as_f64(), Some(1.0));
}

#[test]
fn the_slots_are_read_where_the_kernel_puts_them() {
    let mut raw = [0u64; bold_sys::CRU_RAW];
    for (i, w) in raw.iter_mut().enumerate() {
        *w = 1000 + i as u64;
    }
    let mut u = usage(&[]);
    u.raw = raw;
    let v = coal_vals(&u);
    assert_eq!(v[IO_R], 1006);
    assert_eq!(v[IO_W], 1007);
    assert_eq!(
        (v[LW_IMM], v[LW_DEF], v[LW_INV], v[LW_META]),
        (1012, 1013, 1014, 1015)
    );
    assert_eq!(v[LW_EXT], 1016 + 1017 + 1018 + 1019);
    assert_eq!(v[LW_ALL], 1012 + 1013 + 1014 + 1015);
    assert_eq!(
        (v[EN_CPU], v[EN_GPU], v[EN_ANE], v[GPU_NS]),
        (1011, 1041, 1039, 1008)
    );
    assert_eq!(
        (v[BORN], v[IWK], v[IDLE_WK], v[SWAPIN]),
        (1000, 1004, 1005, 1044)
    );
}

#[test]
fn the_energy_row_holds_every_app_before_the_cut_and_names_its_busy_processes() {
    const NAMES: [&str; 20] = [
        "a00", "a01", "a02", "a03", "a04", "a05", "a06", "a07", "a08", "a09", "a10", "a11", "a12",
        "a13", "a14", "a15", "a16", "a17", "a18", "a19",
    ];
    let d = tmp("energy-row");
    let mut led = Ledger::new(1_000_000, 300_000);
    let mut res = Res::new(false, d.join("no-disks.json"));
    // App i draws (i + 1) J of CPU, half of it in its one live process; the first also 5 J of GPU.
    let read = |n: u64| {
        let coals: Vec<(Cid, Vec<(usize, u64)>)> = (0..20u64)
            .map(|i| {
                let e = n * (i + 1) * 1_000_000_000;
                let gpu = if i == 0 { n * 5_000_000_000 } else { 0 };
                let slots = vec![(cru::ENERGY_NJ, e), (cru::GPU_ENERGY_NJ, gpu)];
                (600 + i, slots)
            })
            .collect();
        let procs: Vec<P> = NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| P {
                pid: 100 + i as i32,
                cid: 600 + i as u64,
                name,
                v: [0, 0, n * (i as u64 + 1) * 500_000_000],
            })
            .collect();
        pass(n, &coals, &procs, Jetsam::NotRoot)
    };
    for n in 0..2 {
        let p = read(n);
        let o = led.pass(&p.pass);
        res.on_pass(&p, &led, o.restart.is_some());
    }
    assert!(res.take_energy().is_none(), "no row closed yet");
    let rows = res.take_rows();
    let row = res.take_energy().expect("a row");
    assert_eq!(row.dt_ms, 30_000);
    assert_eq!(row.apps.len(), 20);
    // The file's list holds 16 of them.
    let en = line(&rows, EN);
    let listed = en
        .get("en")
        .and_then(|e| e.get("cpu_co"))
        .and_then(Value::as_arr);
    assert_eq!(listed.map(Vec::len), Some(16));
    let small = row
        .apps
        .iter()
        .find(|a| a.name == "a00")
        .expect("the smallest");
    assert_eq!((small.energy.cpu_mj, small.energy.gpu_mj), (1_000, 5_000));
    assert_eq!(small.procs, [("a00".to_string(), 500)]);
}
