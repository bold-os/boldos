//! The lifeboat against real processes, as the user running the tests (never root, never another user's process).
//!
//! Every victim is a process tree the test starts from copies of this test program in a fresh temp directory: the
//! copy's file name says what it does (`victim_program`). Not copies of /bin/bash or /bin/sleep: with SIP on, macOS
//! kills a copy of a system program at its start (launch constraints), 2026-12-23. Two fences keep anything else out:
//! the rules' only `disposable` entry is that directory's prefix (the only rule that can fire here: the runaway and
//! grower rules need 30 s growth windows, the disk rule needs the disk floor, the CPU rule is off), and
//! `BOLD_TEST_LIFEBOAT_ONLY_TREE_OF` narrows the scope to the tree.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use bold_proto::json::{self, Value};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_bold-lifeboat");

/// The arguments that make a copy of this test program run `victim_program` alone, on its main thread.
const VICTIM: [&str; 4] = ["--exact", "victim_program", "--test-threads=1", "--quiet"];

/// Not a test: what a victim does, by its file name. In the test program itself it returns at once.
/// - `lbtest-lead`: hold `LBTEST_HOLD` bytes, start the `LBTEST_KIDS` (names in its own directory), wait for them;
/// - `lbtest-hold`: hold 16 MB, start one `lbtest-sleep`, wait for it;
/// - `lbtest-sleep`, `lrg-keep`: sleep.
#[test]
fn victim_program() {
    let exe = std::env::current_exe().unwrap();
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let (hold, names) = match exe.file_name().and_then(|n| n.to_str()).unwrap() {
        "lbtest-lead" => (env("LBTEST_HOLD").parse().unwrap(), env("LBTEST_KIDS")),
        "lbtest-hold" => (16_000_000, "lbtest-sleep".into()),
        "lbtest-sleep" | "lrg-keep" => {
            std::thread::sleep(Duration::from_secs(300));
            std::process::exit(0);
        }
        _ => return,
    };
    let held = vec![1u8; hold];
    let started: Vec<Child> = names
        .split_whitespace()
        .map(|n| {
            Command::new(exe.with_file_name(n))
                .args(VICTIM)
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in started {
        let _ = c.wait();
    }
    std::hint::black_box(&held);
    std::process::exit(0);
}

fn lead(c: &mut Command, hold: usize, names: &str) {
    c.env("LBTEST_HOLD", hold.to_string())
        .env("LBTEST_KIDS", names)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
}

struct Rig {
    dir: PathBuf,
    lead: PathBuf,
    sleep: PathBuf,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("lifeboat-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // PROC_PIDPATHINFO reports the resolved path (/private/var/..., not /var/...).
        let dir = std::fs::canonicalize(&dir).unwrap();
        let rig = Rig {
            lead: dir.join("bin/lbtest-lead"),
            sleep: dir.join("bin/lbtest-sleep"),
            dir,
        };
        rig.program("lbtest-lead");
        rig.program("lbtest-sleep");
        rig
    }

    /// Put a victim in the test's `bin`: `name` is one that `victim_program` knows. Once for each name: macOS kills a
    /// program whose file is written again while it runs.
    fn program(&self, name: &str) {
        let to = self.dir.join("bin").join(name);
        std::fs::copy(std::env::current_exe().unwrap(), to).unwrap();
    }

    /// The command for a leader that holds `hold` bytes and starts `names`.
    fn leader(&self, hold: usize, names: &str) -> Command {
        let mut c = Command::new(&self.lead);
        c.args(VICTIM);
        lead(&mut c, hold, names);
        c
    }

    fn rules(&self, mode: &str) -> PathBuf {
        let p = self.dir.join(format!("rules-{mode}.json"));
        let text = format!(
            r#"{{"v":1,"mode":"{mode}","uids":[{}],
              "thresholds":{{"disposable_min_mb":0,"poll_ms":500,"watch_poll_ms":200}},
              "disposable":[{{"prefix":"{}/bin/"}}],"ballast":null}}"#,
            bold_sys::euid(),
            self.dir.display()
        );
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        p
    }

    /// A leader with two sleep children. `ignore_term`: the leader (and so its children) ignore SIGTERM.
    fn tree(&self, ignore_term: bool, own_group: bool) -> Child {
        let two = "lbtest-sleep lbtest-sleep";
        let mut c = if ignore_term {
            // The shell sets the signal to "ignored", which stays so over the exec: the same pid, now the leader.
            let mut c = Command::new("/bin/sh");
            c.args(["-c", r#"trap '' TERM; exec "$0" "$@""#])
                .arg(&self.lead)
                .args(VICTIM);
            lead(&mut c, 0, two);
            c
        } else {
            self.leader(0, two)
        };
        if own_group {
            c.process_group(0);
        }
        let child = c.spawn().unwrap();
        let pid = child.id() as i32;
        let end = Instant::now() + Duration::from_secs(5);
        while kids(pid).len() < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(kids(pid).len(), 2, "the two sleeps started");
        child
    }

    fn lifeboat(&self, rules: &Path, state: &Path, avail: u32, tree: i32, polls: u32) {
        let f = self.dir.join("avail");
        std::fs::write(&f, avail.to_string()).unwrap();
        let st = Command::new(BIN)
            .args(["daemon", "--rules"])
            .arg(rules)
            .arg("--state")
            .arg(state)
            .args(["--polls", &polls.to_string()])
            .env("BOLD_TEST_LIFEBOAT_AVAIL_FILE", &f)
            .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", tree.to_string())
            .status()
            .unwrap();
        assert!(st.success(), "{st:?}");
    }

    /// Like `lifeboat`, but the daemon runs until the state log holds an `until` line (or `within` has passed), then
    /// the test stops it. For a rule whose clock needs real CPU time, which a loaded box gives late: the poll count
    /// of `lifeboat` would be a guess at that delay. The daemon is ours, so the test may kill it. Returns whether
    /// the line appeared.
    fn lifeboat_until(
        &self,
        rules: &Path,
        state: &Path,
        tree: i32,
        until: &str,
        within: Duration,
    ) -> bool {
        let f = self.dir.join("avail");
        std::fs::write(&f, "60").unwrap();
        let mut d = Command::new(BIN)
            .args(["daemon", "--rules"])
            .arg(rules)
            .arg("--state")
            .arg(state)
            .args(["--polls", "100000"])
            .env("BOLD_TEST_LIFEBOAT_AVAIL_FILE", &f)
            .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", tree.to_string())
            .env("BOLD_TEST_LIFEBOAT_SPIN_FILE", self.dir.join("spin"))
            .spawn()
            .unwrap();
        let end = Instant::now() + within;
        let mut seen = false;
        while Instant::now() < end && d.try_wait().unwrap().is_none() {
            if line(&events(state), until).is_some() {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let _ = d.kill();
        let _ = d.wait();
        seen
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The child pids of `pid` (start time included), from the kernel's process table.
fn kids(pid: i32) -> Vec<(i32, u64)> {
    bold_sys::proc_table()
        .unwrap()
        .iter()
        .filter(|r| r.ppid == pid && r.stat != 5)
        .map(|r| (r.pid, r.start_us))
        .collect()
}

/// Wait for our own child, at most 30 s; on a timeout kill it (it is ours) and fail.
fn wait(c: &mut Child) -> std::process::ExitStatus {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if let Some(st) = c.try_wait().unwrap() {
            return st;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = c.kill();
    let _ = c.wait();
    panic!("the tree was not killed within 30 s");
}

/// Kill a tree the test started, if a failed assertion left it running.
struct Reap(Vec<(i32, u64)>);
impl Drop for Reap {
    fn drop(&mut self) {
        for &p in &self.0 {
            if alive(p) {
                let _ = bold_sys::send_signal(p.0, 9);
            }
        }
    }
}

fn alive(p: (i32, u64)) -> bool {
    bold_sys::start_time_us(p.0) == Some(p.1)
}

fn events(state: &Path) -> Vec<Value> {
    std::fs::read_to_string(state.join("lifeboat.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| json::parse(l).unwrap_or_else(|e| panic!("not JSON: {e}: {l}")))
        .collect()
}

fn evs(v: &[Value]) -> Vec<String> {
    v.iter().filter_map(|e| e.str_of("ev")).collect()
}

fn pos(v: &[String], ev: &str) -> usize {
    v.iter()
        .position(|e| e == ev)
        .unwrap_or_else(|| panic!("no {ev} in {v:?}"))
}

#[test]
fn dry_run_never_signals_and_armed_does() {
    let rig = Rig::new("dry");
    let mut tree = rig.tree(false, true);
    let pid = tree.id() as i32;
    let sleeps = kids(pid);
    let _reap = Reap(
        [
            sleeps.clone(),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    let state = rig.dir.join("state-dry");
    rig.lifeboat(&rig.rules("dry-run"), &state, 5, pid, 3);
    let e = events(&state);
    let names = evs(&e);
    let would = e
        .iter()
        .find(|x| x.str_of("ev").as_deref() == Some("would-kill"))
        .unwrap_or_else(|| panic!("no would-kill in {names:?}"));
    assert_eq!(would.num_of("pid"), Some(f64::from(pid)));
    assert_eq!(would.str_of("mode").as_deref(), Some("dry-run"));
    // The rule that chose it, the process group (the shell leads its own) and the start in seconds as well as µs.
    assert_eq!(would.str_of("rule").as_deref(), Some("disposable"));
    assert_eq!(would.num_of("pgid"), Some(f64::from(pid)));
    let start_us = bold_sys::start_time_us(pid).unwrap();
    assert_eq!(would.num_of("start"), Some(start_us as f64));
    assert_eq!(would.num_of("start_s"), Some((start_us / 1_000_000) as f64));
    assert!(would
        .str_of("reason")
        .unwrap()
        .starts_with("disposable: level critical"));
    for ev in ["stop", "term", "kill", "gone"] {
        assert!(
            !names.iter().any(|n| n == ev),
            "dry run logged {ev}: {names:?}"
        );
    }
    assert!(
        tree.try_wait().unwrap().is_none(),
        "dry run: the shell is alive"
    );
    assert!(
        sleeps.iter().all(|s| alive(*s)),
        "dry run: the sleeps are alive"
    );
    let st = json::parse(&std::fs::read_to_string(state.join("status.json")).unwrap()).unwrap();
    assert_eq!(st.str_of("mode").as_deref(), Some("dry-run"));
    // The writes went through the writer thread (the poll thread did no file I/O), and the stall counters exist.
    let w = st.field("writer").unwrap();
    assert_eq!(w.field("thread").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(w.num_of("dropped"), Some(0.0));
    assert!(st.field("stall").and_then(|s| s.num_of("count")).is_some());
    // kills.json (docs/history/lifeboat-design-and-experiments.md, "The kill record"): a dry run writes the file, 0644, with no kills.
    let kills = |state: &Path| {
        let p = state.join("kills.json");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        (
            json::parse(&std::fs::read_to_string(&p).unwrap()).unwrap(),
            mode,
        )
    };
    let (k, m) = kills(&state);
    assert_eq!(m, 0o644);
    assert_eq!(k.str_of("mode").as_deref(), Some("dry-run"));
    assert!(k.field("kills").unwrap().as_arr().unwrap().is_empty());

    // Negative control: the same tree and rules, armed, are signalled. The shell leaves on SIGTERM.
    let state = rig.dir.join("state-armed");
    rig.lifeboat(&rig.rules("armed"), &state, 5, pid, 1);
    let status = wait(&mut tree);
    assert_eq!(
        status.signal(),
        Some(15),
        "the shell died of SIGTERM: {status:?}"
    );
    let names = evs(&events(&state));
    assert!(pos(&names, "stop") < pos(&names, "term") && pos(&names, "term") < pos(&names, "gone"));
    assert!(
        !names.iter().any(|n| n == "kill"),
        "no SIGKILL was needed: {names:?}"
    );
    let e = events(&state);
    let stop = e
        .iter()
        .find(|x| x.str_of("ev").as_deref() == Some("stop"))
        .unwrap();
    assert!(stop
        .str_of("reason")
        .unwrap()
        .contains("3 processes, as a process group"));
    for ev in ["stop", "term", "gone"] {
        let l = e
            .iter()
            .find(|x| x.str_of("ev").as_deref() == Some(ev))
            .unwrap();
        assert_eq!(l.str_of("rule").as_deref(), Some("disposable"), "{ev}");
        assert_eq!(l.num_of("pgid"), Some(f64::from(pid)), "{ev}");
    }
    let end = Instant::now() + Duration::from_secs(3);
    while sleeps.iter().any(|s| alive(*s)) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !sleeps.iter().any(|s| alive(*s)),
        "the sleeps went with the tree"
    );
    // The group was listed again before each group signal and was whole: no fallback. The SIGTERM exit is
    // counted, and status.json carries the poll counter and the poll time.
    let gone = e
        .iter()
        .find(|x| x.str_of("ev").as_deref() == Some("gone"))
        .unwrap();
    assert!(
        gone.str_of("reason").unwrap().contains("group fallbacks 0"),
        "{:?}",
        gone.str_of("reason")
    );
    let st = json::parse(&std::fs::read_to_string(state.join("status.json")).unwrap()).unwrap();
    assert_eq!(
        st.field("counts").and_then(|c| c.num_of("term_exits")),
        Some(1.0)
    );
    assert_eq!(st.num_of("polls"), Some(1.0), "one poll (--polls 1)");
    assert!(st.num_of("last_poll_ms").is_some_and(|t| t > 1e12));
    assert_eq!(st.str_of("mode").as_deref(), Some("armed"));
    // The kill is in kills.json: this process, its group, the TERM path, the rule's kind and the level.
    let (k, _) = kills(&state);
    assert_eq!(k.str_of("mode").as_deref(), Some("armed"));
    assert_eq!(k.str_of("level").as_deref(), Some("critical"));
    assert_eq!(k.field("acting").and_then(|v| v.as_bool()), Some(true));
    let list = k.field("kills").unwrap().as_arr().unwrap();
    assert_eq!(list.len(), 1, "{k:?}");
    assert_eq!(list[0].num_of("pid"), Some(f64::from(pid)));
    assert_eq!(list[0].num_of("start"), Some(start_us as f64));
    assert_eq!(list[0].num_of("pgid"), Some(f64::from(pid)));
    assert_eq!(list[0].num_of("signal"), Some(15.0));
    assert_eq!(list[0].str_of("why").as_deref(), Some("disposable"));
    // It was written before the first signal: its ts is not after the stop line's.
    let ts = list[0].num_of("ts").unwrap();
    assert!(
        ts <= stop.num_of("ts").unwrap(),
        "{ts} vs {:?}",
        stop.num_of("ts")
    );
    // A later daemon on the same state keeps it (reloaded, under 10 min old), a dry-run one too: the kill was armed,
    // and every armed kill is listed whatever the header's mode.
    rig.lifeboat(&rig.rules("armed"), &state, 5, pid, 1);
    let (k, _) = kills(&state);
    assert_eq!(
        k.field("kills").unwrap().as_arr().unwrap().len(),
        1,
        "reloaded"
    );
    rig.lifeboat(&rig.rules("dry-run"), &state, 5, pid, 1);
    let (k, _) = kills(&state);
    assert_eq!(k.str_of("mode").as_deref(), Some("dry-run"));
    assert_eq!(k.field("kills").unwrap().as_arr().unwrap().len(), 1);
}

#[test]
fn a_tree_that_ignores_term_gets_stop_then_term_then_kill() {
    let rig = Rig::new("kill");
    // Not its own process group: it shares the test's group, so the lifeboat must signal each process alone.
    let mut tree = rig.tree(true, false);
    let pid = tree.id() as i32;
    let sleeps = kids(pid);
    let _reap = Reap(
        [
            sleeps.clone(),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    let state = rig.dir.join("state");
    let t0 = Instant::now();
    rig.lifeboat(&rig.rules("armed"), &state, 5, pid, 1);
    let status = wait(&mut tree);
    assert_eq!(
        status.signal(),
        Some(9),
        "TERM was ignored, so SIGKILL: {status:?}"
    );
    assert!(
        t0.elapsed() >= Duration::from_secs(5),
        "SIGKILL came after the 5 s wait"
    );
    let e = events(&state);
    let names = evs(&e);
    let (s, t, k, g) = (
        pos(&names, "stop"),
        pos(&names, "term"),
        pos(&names, "kill"),
        pos(&names, "gone"),
    );
    assert!(s < t && t < k && k < g, "{names:?}");
    let stop = &e[s];
    assert!(
        !stop.str_of("reason").unwrap().contains("process group"),
        "the test's group is never signalled"
    );
    assert_eq!(stop.num_of("pid"), Some(f64::from(pid)));
    assert!(e[g].str_of("reason").unwrap().contains("survivors 0"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !sleeps.iter().any(|s| alive(*s)),
        "every descendant got SIGKILL"
    );
}

/// Structure says the loop does not allocate; this checks the footprint stays flat over ~100 polls at the
/// watch cadence (a leak per poll of even 10 KB would show as 1 MB).
#[test]
fn the_footprint_stays_flat_over_many_polls() {
    let rig = Rig::new("soak");
    let rules = rig.rules("dry-run");
    let state = rig.dir.join("state");
    let f = rig.dir.join("avail");
    std::fs::write(&f, "30").unwrap(); // under the 40 % gate: polls every 200 ms
    let mut c = Command::new(BIN)
        .args(["daemon", "--rules"])
        .arg(&rules)
        .arg("--state")
        .arg(&state)
        .args(["--polls", "110"])
        .env("BOLD_TEST_LIFEBOAT_AVAIL_FILE", &f)
        // Scope the uid, but narrow it to a tree that does not exist: every row is read, none can be chosen.
        .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", "999999")
        .spawn()
        .unwrap();
    let pid = c.id() as i32;
    std::thread::sleep(Duration::from_secs(3));
    let early = bold_sys::usage(pid).unwrap().footprint;
    std::thread::sleep(Duration::from_secs(16));
    let late = bold_sys::usage(pid).map_or(early, |u| u.footprint);
    assert!(c.wait().unwrap().success());
    let grew = late.saturating_sub(early);
    assert!(grew < 1 << 20, "footprint {early} -> {late} over ~80 polls");
    assert!(early < 32 << 20, "footprint {early}");
    let names = evs(&events(&state));
    assert!(
        names.contains(&"watch".to_string()) && !names.contains(&"would-kill".to_string()),
        "{names:?}"
    );
}

/// The swap reserve is deleted below 2 GB free in dry run (no kill involved), logged as `reserve` with free_mb, and
/// recorded in status.json. Negative control: the same run with free space above the floor keeps it.
#[test]
fn the_swap_reserve_is_deleted_below_the_floor_even_in_dry_run() {
    let rig = Rig::new("reserve");
    let rules = rig.rules("dry-run");
    let run = |name: &str, free_mb: u64| {
        let state = rig.dir.join(name);
        std::fs::create_dir_all(&state).unwrap();
        let reserve = state.join("swap.reserve");
        std::fs::write(&reserve, vec![0u8; 4096]).unwrap();
        let f = rig.dir.join(format!("free-{name}"));
        std::fs::write(&f, free_mb.to_string()).unwrap();
        let st = Command::new(BIN)
            .args(["daemon", "--rules"])
            .arg(&rules)
            .arg("--state")
            .arg(&state)
            .args(["--polls", "2"])
            .env("BOLD_TEST_LIFEBOAT_FREE_MB_FILE", &f)
            .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", "999999")
            .status()
            .unwrap();
        assert!(st.success(), "{st:?}");
        let status = std::fs::read_to_string(state.join("status.json")).unwrap();
        (
            reserve.exists(),
            events(&state),
            json::parse(&status).unwrap(),
        )
    };
    let (kept, e, st) = run("high", 5_000);
    assert!(kept, "free space above the floor keeps the reserve");
    assert!(!evs(&e).contains(&"reserve".to_string()));
    assert_eq!(st.str_of("reserve").as_deref(), Some("present"));
    let (kept, e, st) = run("low", 600);
    assert!(!kept, "below 2 GB the reserve is deleted, in dry run");
    let r: Vec<&Value> = e
        .iter()
        .filter(|v| v.str_of("ev").as_deref() == Some("reserve"))
        .collect();
    assert_eq!(r.len(), 1, "one line, not one per poll");
    assert_eq!(r[0].num_of("free_mb"), Some(600.0));
    assert_eq!(r[0].str_of("mode").as_deref(), Some("dry-run"));
    assert_eq!(st.str_of("reserve").as_deref(), Some("released"));
    assert!(st.num_of("reserve_released_ts").is_some_and(|t| t > 1e12));
}

/// A leader holding 40 MB, with two sleep children: the leader is the only process of the tree over a 16 MB floor.
/// Returns once both sleeps run and the leader holds its memory.
fn big_tree(rig: &Rig) -> Child {
    let child = rig
        .leader(40_000_000, "lbtest-sleep lbtest-sleep")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let end = Instant::now() + Duration::from_secs(20);
    let big = || bold_sys::usage(pid).is_some_and(|u| u.footprint >= 32 << 20);
    while (kids(pid).len() != 2 || !big()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        big() && kids(pid).len() == 2,
        "the leader holds its memory and the sleeps run"
    );
    child
}

/// The last-resort tier against our own tree, with the kernel pressure, the free space and swap used faked: the
/// m6 state (pressure 2, swap in use, 500 MB free: swap cannot grow). The rules scope a uid that runs nothing, so
/// the uid-scoped rules have nothing to choose; `ONLY_TREE_OF` narrows the tier (any uid) to the test's tree.
#[test]
fn the_last_resort_tier_kills_only_when_armed_and_only_the_largest_over_the_floor() {
    let rig = Rig::new("lastresort");
    let mut tree = big_tree(&rig);
    let pid = tree.id() as i32;
    let sleeps = kids(pid);
    let _reap = Reap(
        [
            sleeps.clone(),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    // `name` "protected": the rules' protect list names the shell (the tier honours it since 2026-12-13).
    let rules = |name: &str, lr: &str| {
        let p = rig.dir.join(format!("rules-lr-{name}.json"));
        let protect = if name == "protected" {
            format!(r#","protect":[{{"path":"{}"}}]"#, rig.lead.display())
        } else {
            String::new()
        };
        let text = format!(
            r#"{{"v":1,"mode":"armed","last_resort":"{lr}","uids":[4000000],
              "thresholds":{{"poll_ms":500,"watch_poll_ms":200}},"ballast":null{protect}}}"#
        );
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        p
    };
    let run = |name: &str, lr: &str, level: u32, floor_mb: u64| {
        let state = rig.dir.join(name);
        let file = |k: &str, v: String| {
            let f = rig.dir.join(format!("{name}-{k}"));
            std::fs::write(&f, v).unwrap();
            f
        };
        let st = Command::new(BIN)
            .args(["daemon", "--rules"])
            .arg(rules(name, lr))
            .arg("--state")
            .arg(&state)
            .args(["--polls", "2"])
            .env(
                "BOLD_TEST_LIFEBOAT_LEVEL_FILE",
                file("level", level.to_string()),
            )
            .env(
                "BOLD_TEST_LIFEBOAT_FREE_MB_FILE",
                file("free", "500".into()),
            )
            .env(
                "BOLD_TEST_LIFEBOAT_SWAP_USED_MB_FILE",
                file("swap", "6000".into()),
            )
            .env(
                "BOLD_TEST_LIFEBOAT_LAST_RESORT_MIN_MB",
                floor_mb.to_string(),
            )
            .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", pid.to_string())
            .status()
            .unwrap();
        assert!(st.success(), "{st:?}");
        let status = std::fs::read_to_string(state.join("status.json")).unwrap();
        (events(&state), json::parse(&status).unwrap())
    };
    let tiered = |e: &[Value]| -> Vec<(String, f64)> {
        e.iter()
            .filter(|x| x.str_of("tier").as_deref() == Some("last-resort"))
            .map(|x| (x.str_of("ev").unwrap(), x.num_of("pid").unwrap()))
            .collect()
    };

    // Dry run (what ships): one would-kill for the shell, nothing signalled.
    let (e, st) = run("dry", "dry-run", 2, 16);
    assert_eq!(
        tiered(&e),
        [("would-kill".to_string(), f64::from(pid))],
        "{:?}",
        evs(&e)
    );
    let w = e
        .iter()
        .find(|x| x.str_of("ev").as_deref() == Some("would-kill"))
        .unwrap();
    assert_eq!(w.str_of("mode").as_deref(), Some("dry-run"));
    assert!(w
        .str_of("reason")
        .unwrap()
        .starts_with("last-resort: any uid; kernel 2"));
    assert_eq!(st.str_of("last_resort").as_deref(), Some("dry-run"));
    assert_eq!(
        st.field("last_resort_trigger").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        st.field("counts")
            .and_then(|c| c.num_of("last_resort_would_kill")),
        Some(1.0)
    );
    assert!(tree.try_wait().unwrap().is_none() && sleeps.iter().all(|s| alive(*s)));
    // Negative controls, armed: kernel pressure 1 never triggers; a floor above the shell chooses nothing.
    let (e, st) = run("calm", "armed", 1, 16);
    assert!(tiered(&e).is_empty(), "{:?}", evs(&e));
    assert_eq!(
        st.field("last_resort_trigger").and_then(|v| v.as_bool()),
        Some(false)
    );
    let (e, _) = run("floor", "armed", 2, 100_000);
    assert!(tiered(&e).is_empty(), "{:?}", evs(&e));
    // The rules' protect list names the shell: it is not chosen; the small sleeps are under the floor.
    let (e, _) = run("protected", "armed", 2, 16);
    assert!(tiered(&e).is_empty(), "{:?}", evs(&e));
    assert!(tree.try_wait().unwrap().is_none() && sleeps.iter().all(|s| alive(*s)));

    // Armed: SIGKILL to the shell alone (no SIGTERM, no 5 s wait); the small sleeps are not chosen.
    let t0 = Instant::now();
    let (e, st) = run("armed", "armed", 2, 16);
    let status = wait(&mut tree);
    assert_eq!(status.signal(), Some(9), "SIGKILL: {status:?}");
    assert!(t0.elapsed() < Duration::from_secs(5), "no TERM grace");
    assert_eq!(
        tiered(&e),
        [("kill".to_string(), f64::from(pid))],
        "{:?}",
        evs(&e)
    );
    assert!(!evs(&e).iter().any(|n| n == "stop" || n == "term"));
    assert_eq!(
        st.field("counts")
            .and_then(|c| c.num_of("last_resort_kill")),
        Some(1.0)
    );
    assert!(
        sleeps.iter().all(|s| alive(*s)),
        "one process, not its tree"
    );
}

#[test]
fn check_rules_says_yes_or_no_like_the_daemon() {
    let rig = Rig::new("check");
    let good = rig.rules("dry-run");
    let out = Command::new(BIN)
        .arg("check-rules")
        .arg(&good)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let bad = rig.dir.join("bad.json");
    std::fs::write(&bad, "{\"v\":1,\"mode\":\"armed\",\"uids\":[0]}").unwrap();
    let out = Command::new(BIN)
        .arg("check-rules")
        .arg(&bad)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("uid 0"));
    // A bad file at start: dry run with the defaults, and a refuse line.
    let state = rig.dir.join("state");
    let st = Command::new(BIN)
        .args(["daemon", "--rules"])
        .arg(&bad)
        .arg("--state")
        .arg(&state)
        .args(["--polls", "1"])
        .status()
        .unwrap();
    assert!(st.success());
    let e = events(&state);
    assert_eq!(e[0].str_of("mode").as_deref(), Some("dry-run"));
    assert!(evs(&e).contains(&"refuse".to_string()));
}

/// At the end of a test, SIGKILL whatever is left in these process groups, but only processes running a binary
/// from the test's own directory (our copies), so a reused pgid can never reach anything else.
struct ReapGroups(Vec<i32>, PathBuf);
impl Drop for ReapGroups {
    fn drop(&mut self) {
        for &pg in &self.0 {
            for m in group_of(pg) {
                if bold_sys::exe_path(m.0).is_some_and(|x| Path::new(&x).starts_with(&self.1)) {
                    let _ = bold_sys::send_signal(m.0, 9);
                }
            }
        }
    }
}

/// The live, non-zombie processes of process group `pg`: (pid, start, own footprint).
fn group_of(pg: i32) -> Vec<(i32, u64, u64)> {
    bold_sys::proc_table()
        .unwrap()
        .iter()
        .filter(|r| r.pgid == pg && r.stat != 5)
        .map(|r| {
            let fp = bold_sys::usage(r.pid).map_or(0, |u| u.footprint);
            (r.pid, r.start_us, fp)
        })
        .collect()
}

/// A leader of its own process group, with three children that each hold 16 MB and wait on a sleep (so seven
/// processes in the group). `extra`: one more program in the group (the mixed-group control). No
/// single member reaches the floor the test sets; the group's total does.
fn holder_group(rig: &Rig, extra: Option<&str>) -> Child {
    let names = format!(
        "lbtest-hold lbtest-hold lbtest-hold {}",
        extra.unwrap_or_default()
    );
    let child = rig.leader(0, &names).process_group(0).spawn().unwrap();
    let pid = child.id() as i32;
    let want = if extra.is_some() { 8 } else { 7 };
    let end = Instant::now() + Duration::from_secs(60);
    // Ready: each holder runs its sleep and holds its memory.
    let sleeps = |g: &[(i32, u64, u64)]| {
        g.iter()
            .filter(|m| bold_sys::exe_path(m.0).is_some_and(|x| Path::new(&x) == rig.sleep))
            .count()
    };
    let ready = || {
        let g = group_of(pid);
        g.len() == want && sleeps(&g) == 3 && g.iter().filter(|m| m.2 >= 14 << 20).count() == 3
    };
    while !ready() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready(), "the group is up: {:?}", group_of(pid));
    child
}

/// The group victim against our own process groups, with the m6 state faked (pressure 2, swap in use, 500 MB free).
/// The floor is set between the largest member and the group's total, so only the group can be chosen.
#[test]
fn the_last_resort_tier_kills_a_whole_group_when_no_process_reaches_the_floor() {
    let rig = Rig::new("lrgroup");
    // The mixed group's protected member: a name on the rules' protect list. Until 2026-12-14 it was a copy of
    // sleep named `sshd`; since privilege review P6 a protected name counts only in a root-owned system place.
    rig.program("lrg-keep");
    rig.program("lbtest-hold");
    let mut tree = holder_group(&rig, None);
    let mut mixed = holder_group(&rig, Some("lrg-keep"));
    let (pg, mpg) = (tree.id() as i32, mixed.id() as i32);
    let members = group_of(pg);
    let _reap = Reap(
        members
            .iter()
            .chain(group_of(mpg).iter())
            .map(|m| (m.0, m.1))
            .collect(),
    );
    let _reap_groups = ReapGroups(vec![pg, mpg], rig.dir.clone());
    let largest = members.iter().map(|m| m.2).max().unwrap();
    let total: u64 = members.iter().map(|m| m.2).sum();
    let floor_mb = ((largest + total) / 2) >> 20;
    assert!(
        largest >> 20 < floor_mb && floor_mb < total >> 20,
        "{largest} {total}"
    );
    let rules = |lr: &str| {
        let p = rig.dir.join(format!("rules-lrg-{lr}.json"));
        let text = format!(
            r#"{{"v":1,"mode":"armed","last_resort":"{lr}","uids":[4000000],
              "thresholds":{{"poll_ms":500,"watch_poll_ms":200}},"ballast":null,
              "protect":[{{"name":"lrg-keep"}}]}}"#
        );
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        p
    };
    let run = |name: &str, lr: &str, root: i32| {
        let state = rig.dir.join(name);
        let file = |k: &str, v: &str| {
            let f = rig.dir.join(format!("{name}-{k}"));
            std::fs::write(&f, v).unwrap();
            f
        };
        let st = Command::new(BIN)
            .args(["daemon", "--rules"])
            .arg(rules(lr))
            .arg("--state")
            .arg(&state)
            .args(["--polls", "2"])
            .env("BOLD_TEST_LIFEBOAT_LEVEL_FILE", file("level", "2"))
            .env("BOLD_TEST_LIFEBOAT_FREE_MB_FILE", file("free", "500"))
            .env("BOLD_TEST_LIFEBOAT_SWAP_USED_MB_FILE", file("swap", "6000"))
            .env(
                "BOLD_TEST_LIFEBOAT_LAST_RESORT_MIN_MB",
                floor_mb.to_string(),
            )
            .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", root.to_string())
            .status()
            .unwrap();
        assert!(st.success(), "{st:?}");
        events(&state)
    };
    let tiered = |e: &[Value]| -> Vec<(String, String, f64)> {
        e.iter()
            .filter(|x| {
                x.str_of("tier")
                    .is_some_and(|t| t.starts_with("last-resort"))
            })
            .map(|x| {
                (
                    x.str_of("ev").unwrap(),
                    x.str_of("tier").unwrap(),
                    x.num_of("pid").unwrap(),
                )
            })
            .collect()
    };
    let group = "last-resort-group".to_string();

    // Dry run: one would-kill for the group, named by its leader, with the group's total; nothing signalled.
    let e = run("dry", "dry-run", pg);
    assert_eq!(
        tiered(&e),
        [("would-kill".to_string(), group.clone(), f64::from(pg))],
        "{:?}",
        evs(&e)
    );
    let w = e
        .iter()
        .find(|x| x.str_of("ev").as_deref() == Some("would-kill"))
        .unwrap();
    let reason = w.str_of("reason").unwrap();
    assert!(
        reason.starts_with(&format!("last-resort-group: any uid; pgid {pg}, 7 members")),
        "{reason}"
    );
    assert!(w.num_of("tree_footprint_mb").unwrap() >= floor_mb as f64);
    assert_eq!(group_of(pg).len(), 7, "nothing signalled");
    // Negative control, armed: a mixed group (one member on the rules' protect list) is never
    // chosen, and nothing in it is signalled.
    let e = run("mixed", "armed", mpg);
    assert!(tiered(&e).is_empty(), "{:?}", evs(&e));
    assert!(mixed.try_wait().unwrap().is_none());
    assert_eq!(group_of(mpg).len(), 8);

    // Armed: SIGKILL to every member of the group at once; the mixed group lives.
    let t0 = Instant::now();
    let e = run("armed", "armed", pg);
    let status = wait(&mut tree);
    assert_eq!(status.signal(), Some(9), "SIGKILL: {status:?}");
    assert!(t0.elapsed() < Duration::from_secs(5), "no TERM grace");
    assert_eq!(
        tiered(&e),
        [("kill".to_string(), group, f64::from(pg))],
        "{:?}",
        evs(&e)
    );
    let k = e
        .iter()
        .find(|x| x.str_of("ev").as_deref() == Some("kill"))
        .unwrap();
    assert!(
        k.str_of("reason")
            .unwrap()
            .contains("SIGKILL sent to 7 of 7 members, and to the process group"),
        "{:?}",
        k.str_of("reason")
    );
    let end = Instant::now() + Duration::from_secs(5);
    while !group_of(pg).is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(group_of(pg).is_empty(), "every member is gone");
    assert!(mixed.try_wait().unwrap().is_none() && group_of(mpg).len() == 8);
}

/// Rules with no `disposable` entry (so only the owner's policy can choose a victim), act after one sample, and
/// `hints` naming `policy` for the test's own uid.
fn policy_rules(rig: &Rig, mode: &str, policy: &Path) -> PathBuf {
    let p = rig.dir.join(format!("rules-policy-{mode}.json"));
    let me = bold_sys::euid();
    let text = format!(
        r#"{{"v":1,"mode":"{mode}","uids":[{me}],"last_resort":"off",
          "thresholds":{{"act_samples":1,"poll_ms":500,"watch_poll_ms":200}},
          "ballast":null,"hints":{{"path":"{}","uid":{me}}}}}"#,
        policy.display()
    );
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    p
}

fn write_policy(p: &Path, text: &str, mode: u32) {
    let _ = std::fs::remove_file(p);
    std::fs::write(p, text).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn line<'a>(e: &'a [Value], ev: &str) -> Option<&'a Value> {
    e.iter().find(|x| x.str_of("ev").as_deref() == Some(ev))
}

#[test]
fn a_policy_tier_kills_at_act_with_no_growth_only_from_a_good_file() {
    let rig = Rig::new("policy");
    let mut tree = rig.tree(false, true);
    let pid = tree.id() as i32;
    let sleeps = kids(pid);
    let _reap = Reap(
        [
            sleeps.clone(),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    let pol = rig.dir.join("policy.json");
    let text = format!(
        r#"{{"v":1,"tiers":[{{"name":"test","rank":1,"level":"act","match":{{"exe_prefix":"{}/bin/"}},"unit":"process"}}]}}"#,
        rig.dir.display()
    );
    write_policy(&pol, &text, 0o644);
    // Dry run at act (12 %): one would-kill for the tree's leader, rule tier:test, and no signal.
    let state = rig.dir.join("state-dry");
    rig.lifeboat(&policy_rules(&rig, "dry-run", &pol), &state, 12, pid, 2);
    let e = events(&state);
    let names = evs(&e);
    assert!(names.contains(&"hints".to_string()), "{names:?}");
    let would = line(&e, "would-kill").unwrap_or_else(|| panic!("no would-kill in {names:?}"));
    assert_eq!(would.num_of("pid"), Some(f64::from(pid)));
    assert_eq!(would.str_of("rule").as_deref(), Some("tier:test"));
    let reason = would.str_of("reason").unwrap();
    assert!(reason.starts_with("policy: level act"), "{reason}");
    assert!(
        reason.contains("growth 0 MB"),
        "no growth was needed: {reason}"
    );
    for ev in ["stop", "term", "kill"] {
        assert!(!names.iter().any(|n| n == ev), "dry run logged {ev}");
    }
    assert!(tree.try_wait().unwrap().is_none() && sleeps.iter().all(|s| alive(*s)));
    let st = json::parse(&std::fs::read_to_string(state.join("status.json")).unwrap()).unwrap();
    assert!(st.str_of("hints").unwrap().starts_with("ok: 1 tiers"));
    // The policy's age (just written): a number, not null.
    assert!(
        st.num_of("hints_age_s").is_some_and(|a| a < 300.0),
        "{:?}",
        st.num_of("hints_age_s")
    );

    // Negative controls, armed: at the normal level (60 %) nothing; a world-writable policy and an unknown key are
    // refused and kill nothing (another owner is a unit test: a test cannot chown).
    let armed = policy_rules(&rig, "armed", &pol);
    let state = rig.dir.join("state-calm");
    rig.lifeboat(&armed, &state, 60, pid, 2);
    assert!(line(&events(&state), "stop").is_none());
    for (i, (body, mode)) in [
        (text.clone(), 0o666),
        (text.replace("\"v\":1", "\"v\":1,\"x\":1"), 0o644),
    ]
    .into_iter()
    .enumerate()
    {
        write_policy(&pol, &body, mode);
        let state = rig.dir.join(format!("state-bad-{i}"));
        rig.lifeboat(&armed, &state, 12, pid, 2);
        let e = events(&state);
        let refuse = line(&e, "refuse").unwrap_or_else(|| panic!("no refuse in {:?}", evs(&e)));
        assert!(refuse.str_of("reason").unwrap().contains("policy file"));
        assert!(line(&e, "stop").is_none(), "{:?}", evs(&e));
    }
    assert!(
        tree.try_wait().unwrap().is_none(),
        "still alive after the refusals"
    );

    // Armed with the good file: the tree is signalled and leaves on SIGTERM.
    write_policy(&pol, &text, 0o644);
    let state = rig.dir.join("state-armed");
    rig.lifeboat(&armed, &state, 12, pid, 1);
    let status = wait(&mut tree);
    assert_eq!(status.signal(), Some(15), "{status:?}");
    let e = events(&state);
    let stop = line(&e, "stop").unwrap();
    assert_eq!(stop.str_of("rule").as_deref(), Some("tier:test"));
    assert_eq!(stop.num_of("pgid"), Some(f64::from(pid)));
}

#[test]
fn a_shell_led_group_dies_only_for_a_pid_line_with_its_start() {
    let rig = Rig::new("session");
    let s = format!("{} {}", rig.sleep.display(), VICTIM.join(" "));
    // A real /bin/bash leading its own group (a terminal session's shape), with two children.
    let mut sh = Command::new("/bin/bash")
        .args(["-c", &format!("{s} & {s} & wait")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = sh.id() as i32;
    let end = Instant::now() + Duration::from_secs(5);
    while kids(pid).len() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let sleeps = kids(pid);
    assert_eq!(sleeps.len(), 2);
    let start_us = bold_sys::start_time_us(pid).unwrap();
    let _reap = Reap([sleeps.clone(), vec![(pid, start_us)]].concat());
    let pol = rig.dir.join("policy.json");
    let tier = r#"{"name":"session","rank":1,"level":"act","unit":"group"}"#;
    let armed = policy_rules(&rig, "armed", &pol);
    // Negative controls, armed: a tier that matches bash by name, a pid line with the wrong start, and a pid line
    // with unit process never reach the shell (the /bin/ wall stands), and so its group lives.
    for (i, body) in [
        r#"{"v":1,"tiers":[{"name":"session","rank":1,"level":"act","match":{"basename":"bash"},"unit":"group"}]}"#
            .to_string(),
        format!(
            r#"{{"v":1,"tiers":[{tier}],"pids":[{{"pid":{pid},"start_s":{},"tier":"session","name":"session:t"}}]}}"#,
            start_us / 1_000_000 + 60
        ),
        format!(
            r#"{{"v":1,"tiers":[{tier}],"pids":[{{"pid":{pid},"start_s":{},"tier":"session","unit":"process","name":"session:t"}}]}}"#,
            start_us / 1_000_000
        ),
    ]
    .iter()
    .enumerate()
    {
        write_policy(&pol, body, 0o644);
        let state = rig.dir.join(format!("state-no-{i}"));
        rig.lifeboat(&armed, &state, 12, pid, 2);
        let e = events(&state);
        assert!(line(&e, "hints").is_some(), "{:?}", evs(&e));
        assert!(line(&e, "stop").is_none(), "case {i}: {:?}", evs(&e));
    }
    assert!(sh.try_wait().unwrap().is_none() && sleeps.iter().all(|s| alive(*s)));
    // The pid line with its start time and unit group: dry run names the group, armed kills it.
    let body = format!(
        r#"{{"v":1,"tiers":[{tier}],"pids":[{{"pid":{pid},"start_s":{},"tier":"session","name":"session:t"}}]}}"#,
        start_us / 1_000_000
    );
    write_policy(&pol, &body, 0o644);
    let state = rig.dir.join("state-dry");
    rig.lifeboat(&policy_rules(&rig, "dry-run", &pol), &state, 12, pid, 2);
    let e = events(&state);
    let would = line(&e, "would-kill").unwrap_or_else(|| panic!("{:?}", evs(&e)));
    assert_eq!(would.str_of("rule").as_deref(), Some("pid:session:t"));
    assert_eq!(would.str_of("path").as_deref(), Some("/bin/bash"));
    assert!(sh.try_wait().unwrap().is_none());
    let state = rig.dir.join("state-armed");
    rig.lifeboat(&armed, &state, 12, pid, 1);
    let status = wait(&mut sh);
    assert_eq!(status.signal(), Some(15), "{status:?}");
    let e = events(&state);
    let stop = line(&e, "stop").unwrap();
    assert!(stop
        .str_of("reason")
        .unwrap()
        .contains("3 processes, as a process group"));
    let end = Instant::now() + Duration::from_secs(3);
    while sleeps.iter().any(|s| alive(*s)) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!sleeps.iter().any(|s| alive(*s)), "the group went with it");
}

#[test]
fn the_cpu_ladder_demotes_a_named_spinner_then_kills_it_and_spares_a_protected_one() {
    let rig = Rig::new("spin");
    let mut sh = rig
        .leader(0, "lbtest-sleep lbtest-sleep")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = sh.id() as i32;
    let end = Instant::now() + Duration::from_secs(5);
    while kids(pid).len() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let spinners = kids(pid);
    assert_eq!(spinners.len(), 2);
    let sh_id = (pid, bold_sys::start_time_us(pid).unwrap());
    let _reap = Reap([spinners.clone(), vec![sh_id]].concat());
    let (victim, kept) = (spinners[0], spinners[1]);
    // The "spinners" sleep: both pids are in the spin file, so the daemon reads each as one whole core. A real spinner
    // that is demoted to the efficiency cores of a loaded Mac gets too little of one, is lifted, and is never killed.
    // The tier names everything in the test's bin; the policy protects one spinner by pid and start. The level
    // stays normal (60 %), so no memory rule can fire: only the CPU ladder. 5 s windows: demoted after 2 windows
    // (10 s), killed at 15 s stuck.
    std::fs::write(rig.dir.join("spin"), format!("{} {}", victim.0, kept.0)).unwrap();
    let pol = rig.dir.join("policy.json");
    write_policy(
        &pol,
        &format!(
            r#"{{"v":1,"tiers":[{{"name":"test","rank":1,"level":"act","match":{{"exe_prefix":"{}/bin/"}},"unit":"process"}}],
              "protect":[{{"pid":{},"start_s":{}}}]}}"#,
            rig.dir.display(),
            kept.0,
            kept.1 / 1_000_000
        ),
        0o644,
    );
    let rules = |mode: &str| {
        let p = rig.dir.join(format!("rules-spin-{mode}.json"));
        let me = bold_sys::euid();
        std::fs::write(
            &p,
            format!(
                r#"{{"v":1,"mode":"{mode}","uids":[{me}],"last_resort":"off",
                  "thresholds":{{"runaway_window_s":5,"poll_ms":500,"watch_poll_ms":200}},
                  "cpu_spin":{{"pct":5,"demote_after_s":5,"kill_tier_after_s":15,"min_age_s":0}},
                  "ballast":null,"hints":{{"path":"{}","uid":{me}}}}}"#,
                pol.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        p
    };
    let within = Duration::from_secs(240);
    let state = rig.dir.join("state-dry");
    assert!(
        rig.lifeboat_until(&rules("dry-run"), &state, pid, "would-kill", within),
        "no would-kill in {:?}",
        evs(&events(&state))
    );
    let e = events(&state);
    // Dry run: one would-demote for the spinner (never for the protected one), and nothing moved.
    let wd: Vec<&Value> = e
        .iter()
        .filter(|x| x.str_of("ev").as_deref() == Some("would-demote"))
        .collect();
    assert_eq!(wd.len(), 1, "one would-demote in {:?}", evs(&e));
    assert_eq!(wd[0].num_of("pid"), Some(f64::from(victim.0)));
    assert_eq!(wd[0].str_of("rule").as_deref(), Some("cpu-stuck"));
    assert_eq!(wd[0].str_of("kinds").as_deref(), Some("cpu-stuck"));
    assert_eq!(
        bold_sys::is_background(victim.0),
        Some(false),
        "dry run moves nothing"
    );
    let would: Vec<&Value> = e
        .iter()
        .filter(|x| x.str_of("ev").as_deref() == Some("would-kill"))
        .collect();
    assert!(!would.is_empty(), "no would-kill in {:?}", evs(&e));
    for w in &would {
        assert_eq!(w.str_of("rule").as_deref(), Some("cpu-spin"));
        assert_eq!(
            w.num_of("pid"),
            Some(f64::from(victim.0)),
            "never the protected one"
        );
        assert!(w
            .str_of("reason")
            .unwrap()
            .starts_with("cpu-spin: level normal"));
    }
    assert!(alive(victim) && alive(kept), "dry run signals nothing");
    // Armed: the spinner is demoted first, then dies of SIGKILL alone; the protected spinner and the shell live.
    let state = rig.dir.join("state-armed");
    let killed = rig.lifeboat_until(&rules("armed"), &state, pid, "kill", within);
    let e = events(&state);
    let names = evs(&e);
    assert!(killed, "no kill in {names:?}");
    let at = |n: &str| names.iter().position(|x| x == n);
    let demote = line(&e, "demote").unwrap_or_else(|| panic!("no demote in {names:?}"));
    assert_eq!(demote.num_of("pid"), Some(f64::from(victim.0)));
    assert!(
        at("demote") < at("kill"),
        "demoted before the kill: {names:?}"
    );
    assert_eq!(
        bold_sys::is_background(kept.0),
        Some(false),
        "the protected spinner is never demoted"
    );
    let kill = line(&e, "kill").unwrap_or_else(|| panic!("no kill in {:?}", evs(&e)));
    assert_eq!(kill.num_of("pid"), Some(f64::from(victim.0)));
    assert_eq!(kill.str_of("rule").as_deref(), Some("cpu-spin"));
    assert!(
        !evs(&e).iter().any(|n| n == "stop" || n == "term"),
        "SIGKILL at once"
    );
    let end = Instant::now() + Duration::from_secs(3);
    while alive(victim) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive(victim), "the spinner is gone");
    assert!(alive(kept), "the protected spinner lives");
    assert!(sh.try_wait().unwrap().is_none(), "the shell lives");
}

/// The standalone contract (docs/parts/profiles.md, "The lifeboat standalone contract"): a host that gives no usable rules
/// file still gets a running daemon that kills nothing and says why, in `status.json` and in a `refuse` line. Two
/// cases: no file at all, and an armed file the daemon must refuse (group and world writable). Negative control: the
/// same armed file with mode 0644 kills the same tree, so the refusals are what kept it alive.
#[test]
fn with_no_usable_rules_file_the_daemon_runs_dry_kills_nothing_and_says_why() {
    let rig = Rig::new("norules");
    let mut tree = rig.tree(false, true);
    let pid = tree.id() as i32;
    let sleeps = kids(pid);
    let _reap = Reap(
        [
            sleeps.clone(),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    let armed = rig.rules("armed");
    std::fs::set_permissions(&armed, std::fs::Permissions::from_mode(0o666)).unwrap();
    for (name, rules) in [
        ("missing", rig.dir.join("no-such-rules.json")),
        ("writable", armed.clone()),
    ] {
        // The state dir does not exist yet: the daemon makes it.
        let state = rig.dir.join(format!("state-{name}"));
        rig.lifeboat(&rules, &state, 5, pid, 2);
        let names = evs(&events(&state));
        assert!(
            names.iter().any(|n| n == "refuse"),
            "{name}: no refuse line in {names:?}"
        );
        for ev in ["would-kill", "stop", "term", "kill"] {
            assert!(
                !names.iter().any(|n| n == ev),
                "{name}: logged {ev}: {names:?}"
            );
        }
        let st = json::parse(&std::fs::read_to_string(state.join("status.json")).unwrap()).unwrap();
        assert_eq!(st.str_of("mode").as_deref(), Some("dry-run"), "{name}");
        assert_eq!(
            st.field("rules_ok").and_then(|v| v.as_bool()),
            Some(false),
            "{name}"
        );
        assert!(
            st.str_of("rules").is_some_and(|r| r.contains("dry run")),
            "{name}: {:?}",
            st.str_of("rules")
        );
        let k = json::parse(&std::fs::read_to_string(state.join("kills.json")).unwrap()).unwrap();
        assert!(
            k.field("kills").unwrap().as_arr().unwrap().is_empty(),
            "{name}"
        );
        assert!(
            tree.try_wait().unwrap().is_none(),
            "{name}: the shell is alive"
        );
        assert!(
            sleeps.iter().all(|s| alive(*s)),
            "{name}: the sleeps are alive"
        );
    }
    // Negative control: the same armed file, made safe by a chmod alone (no rewrite) while the daemon that refused it
    // runs. The next poll reads it again and kills the tree.
    let state = rig.dir.join("state-chmod");
    let mut daemon = Command::new(BIN)
        .args(["daemon", "--rules"])
        .arg(&armed)
        .arg("--state")
        .arg(&state)
        .args(["--polls", "240"])
        .env("BOLD_TEST_LIFEBOAT_AVAIL_FILE", rig.dir.join("avail"))
        .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", pid.to_string())
        .spawn()
        .unwrap();
    let refused = until(20, || line(&events(&state), "refuse").map(|_| ()));
    let alive_until_then = tree.try_wait().unwrap().is_none();
    std::fs::set_permissions(&armed, std::fs::Permissions::from_mode(0o644)).unwrap();
    let killed = until(20, || tree.try_wait().unwrap());
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert!(refused.is_some() && alive_until_then, "refused at first");
    assert_eq!(
        killed.and_then(|st| st.signal()),
        Some(15),
        "the good armed file killed the tree: {:?}",
        evs(&events(&state))
    );
}

/// Wait at most `secs` for `f` to give Some.
fn until<T>(secs: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Some(x) = f() {
            return Some(x);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// A reload to dry run lifts every demotion in the poll that reads it (2026-12-14, review round 2): the uninstall
/// script writes dry-run rules and waits for status.json `"demoted":0`. Before, the lift waited for the next window.
/// The windows here are 5 s and the polls 0.5 s, so the old code lifted in the reload's poll at most 1 time in 10.
#[test]
fn a_reload_to_dry_run_lifts_every_demotion_in_the_same_poll() {
    let rig = Rig::new("unarm");
    let mut sh = rig
        .leader(0, "lbtest-sleep")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = sh.id() as i32;
    let spinner = until(5, || kids(pid).first().copied()).expect("the spinner started");
    let _reap = Reap(vec![spinner, (pid, bold_sys::start_time_us(pid).unwrap())]);
    let pol = rig.dir.join("policy.json");
    write_policy(
        &pol,
        &format!(
            r#"{{"v":1,"tiers":[{{"name":"test","rank":1,"level":"act","match":{{"exe_prefix":"{}/bin/"}},"unit":"process"}}]}}"#,
            rig.dir.display()
        ),
        0o644,
    );
    let me = bold_sys::euid();
    let text = |mode: &str| {
        format!(
            r#"{{"v":1,"mode":"{mode}","uids":[{me}],"last_resort":"off",
              "thresholds":{{"runaway_window_s":5,"poll_ms":500,"watch_poll_ms":200}},
              "cpu_spin":{{"pct":30,"demote_after_s":5,"kill_tier_after_s":1800,"min_age_s":0}},
              "ballast":null,"hints":{{"path":"{}","uid":{me}}}}}"#,
            pol.display()
        )
    };
    let rules = rig.dir.join("rules.json");
    let put = |mode: &str| {
        let tmp = rig.dir.join("rules.json.new");
        std::fs::write(&tmp, text(mode)).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::rename(&tmp, &rules).unwrap();
    };
    put("armed");
    let avail = rig.dir.join("avail");
    std::fs::write(&avail, "60").unwrap();
    let spin = rig.dir.join("spin");
    std::fs::write(&spin, spinner.0.to_string()).unwrap();
    let state = rig.dir.join("state");
    let mut daemon = Command::new(BIN)
        .args(["daemon", "--rules"])
        .arg(&rules)
        .arg("--state")
        .arg(&state)
        .args(["--polls", "240"])
        .env("BOLD_TEST_LIFEBOAT_AVAIL_FILE", &avail)
        .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", pid.to_string())
        .env("BOLD_TEST_LIFEBOAT_SPIN_FILE", &spin)
        .spawn()
        .unwrap();
    let status = || {
        std::fs::read_to_string(state.join("status.json"))
            .ok()
            .and_then(|s| json::parse(&s).ok())
    };
    let demoted = until(60, || {
        status().filter(|st| st.num_of("demoted").is_some_and(|n| n >= 1.0))
    });
    if demoted.is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
        panic!("never demoted: {:?}", evs(&events(&state)));
    }
    assert_eq!(bold_sys::is_background(spinner.0), Some(true));
    // The rules file each status.json was written after (review round 3): the uninstall script tells a status written
    // after its own rules change from a stale one by `rules_ino` and `rules_mtime` (`stat -f %i`, `stat -f %m`).
    let seen = |st: &Value| (st.num_of("rules_ino"), st.num_of("rules_mtime"));
    let stamp = || {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(&rules).unwrap();
        (Some(m.ino() as f64), Some(m.mtime() as f64))
    };
    let armed_stamp = stamp();
    assert_eq!(
        demoted.as_ref().map(&seen),
        Some(armed_stamp),
        "the armed rules"
    );
    put("dry-run");
    let dry_stamp = stamp();
    assert_ne!(dry_stamp, armed_stamp, "a new file (rename): a new inode");
    let lift = until(20, || {
        let e = events(&state);
        let reload = e.iter().find(|x| {
            x.str_of("ev").as_deref() == Some("rules")
                && x.str_of("mode").as_deref() == Some("dry-run")
        })?;
        let lift = e.iter().find(|x| {
            x.str_of("ev").as_deref() == Some("lift")
                && x.num_of("pid") == Some(f64::from(spinner.0))
        })?;
        Some((reload.num_of("mono"), lift.num_of("mono")))
    });
    let after = until(10, || {
        let (r, l) = lift?;
        status().filter(|st| st.num_of("mono") >= l && r.is_some())
    });
    let _ = daemon.kill();
    let _ = daemon.wait();
    let (reload_mono, lift_mono) =
        lift.unwrap_or_else(|| panic!("no lift: {:?}", evs(&events(&state))));
    assert_eq!(
        reload_mono, lift_mono,
        "lifted in the poll that read the dry-run rules"
    );
    assert_eq!(
        after.as_ref().and_then(|st| st.num_of("demoted")),
        Some(0.0)
    );
    assert_eq!(
        after.as_ref().map(&seen),
        Some(dry_stamp),
        "the status of the lift names the dry-run rules"
    );
    assert_eq!(
        bold_sys::is_background(spinner.0),
        Some(false),
        "out of the band"
    );
    assert!(
        sh.try_wait().unwrap().is_none() && alive(spinner),
        "nothing killed"
    );
}

/// Rules for the guest-mode tests: dry run, nothing in scope but the test's own uid, `extra` after `"v":1`.
fn guest_rules(rig: &Rig, extra: &str) -> PathBuf {
    let p = rig.dir.join("rules-guest.json");
    let me = bold_sys::euid();
    let text = format!(
        r#"{{"v":1,{extra}"mode":"dry-run","uids":[{me}],"last_resort":"off",
          "thresholds":{{"poll_ms":500,"watch_poll_ms":200}},"ballast":null}}"#
    );
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    p
}

#[test]
fn guest_mode_follows_the_rules_key_and_drops_the_thermal_reading() {
    let rig = Rig::new("guest");
    let mut tree = rig.tree(false, true);
    let pid = tree.id() as i32;
    let _reap = Reap(
        [
            kids(pid),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    let status = |state: &Path| {
        json::parse(&std::fs::read_to_string(state.join("status.json")).unwrap()).unwrap()
    };
    // Forced on: status says so, the start log says why, the mlock line says it pins guest pages only, and no
    // thermal reading is reported.
    let on = rig.dir.join("state-on");
    rig.lifeboat(&guest_rules(&rig, r#""guest":"yes","#), &on, 60, pid, 2);
    let st = status(&on);
    assert_eq!(st.field("guest").and_then(Value::as_bool), Some(true));
    assert!(
        st.field("resources")
            .is_some_and(|r| matches!(r.get("thermal"), Some(Value::Null))),
        "no thermal reading in a guest"
    );
    let e = events(&on);
    let g = line(&e, "guest").expect("a guest line");
    assert!(g.str_of("reason").unwrap().contains("guest mode on"));
    let m = line(&e, "mlock").expect("an mlock line");
    assert!(m.str_of("reason").unwrap().contains("guest pages"), "{m:?}");
    // Forced off: no guest line text of "on", and the mlock line has no guest note (negative control).
    let off = rig.dir.join("state-off");
    rig.lifeboat(&guest_rules(&rig, r#""guest":"no","#), &off, 60, pid, 2);
    assert_eq!(
        status(&off).field("guest").and_then(Value::as_bool),
        Some(false)
    );
    let e = events(&off);
    assert!(!line(&e, "mlock")
        .unwrap()
        .str_of("reason")
        .unwrap()
        .contains("guest pages"));
    // A bad value refuses the file.
    let bad = rig.dir.join("state-bad");
    rig.lifeboat(&guest_rules(&rig, r#""guest":"maybe","#), &bad, 60, pid, 2);
    assert!(line(&events(&bad), "refuse").is_some());
    let _ = tree.kill();
    let _ = tree.wait();
}

/// Rules for the host-hint tests: dry run, `hints` for the policy and `host` for the hint file.
fn host_rules(rig: &Rig, policy: &Path, hint: &Path) -> PathBuf {
    let p = rig.dir.join("rules-host.json");
    let me = bold_sys::euid();
    let text = format!(
        r#"{{"v":1,"mode":"dry-run","uids":[{me}],"last_resort":"off",
          "thresholds":{{"act_samples":1,"poll_ms":500,"watch_poll_ms":200}},
          "ballast":null,"hints":{{"path":"{}","uid":{me}}},"host":{{"path":"{}"}}}}"#,
        policy.display(),
        hint.display()
    );
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    p
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn hint_text(ts: u64, level: &str, mem: &str, request: &str) -> String {
    format!(
        r#"{{"v":1,"seq":4,"ts":{ts},"host_level":"{level}","host_mem":"{mem}","priority":"normal","request":"{request}"}}"#
    )
}

#[test]
fn a_host_hint_makes_act_tiers_targets_at_a_normal_guest_level_and_only_while_fresh() {
    let rig = Rig::new("hosthint");
    let mut tree = rig.tree(false, true);
    let pid = tree.id() as i32;
    let sleeps = kids(pid);
    let _reap = Reap(
        [
            sleeps.clone(),
            vec![(pid, bold_sys::start_time_us(pid).unwrap())],
        ]
        .concat(),
    );
    let pol = rig.dir.join("policy.json");
    write_policy(
        &pol,
        &format!(
            r#"{{"v":1,"tiers":[{{"name":"test","rank":1,"level":"act","match":{{"exe_prefix":"{}/bin/"}},"unit":"process"}}]}}"#,
            rig.dir.display()
        ),
        0o644,
    );
    let hint = rig.dir.join("hint.json");
    let rules = host_rules(&rig, &pol, &hint);
    let would = |state: &Path| line(&events(state), "would-kill").cloned();
    let status = |state: &Path| {
        json::parse(&std::fs::read_to_string(state.join("status.json")).unwrap()).unwrap()
    };
    let plan_rule = || {
        let out = Command::new(BIN)
            .args(["plan", "--json", "--rules"])
            .arg(&rules)
            .env("BOLD_TEST_LIFEBOAT_AVAIL_FILE", rig.dir.join("avail"))
            .env("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF", pid.to_string())
            .output()
            .unwrap();
        let v = json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
        assert_eq!(v.str_of("level").as_deref(), Some("normal"));
        v.field("victim").and_then(|x| x.str_of("rule"))
    };
    // No hint file: the guest is at level normal (60 % available): no target. The "host" status says absent.
    let s0 = rig.dir.join("s0");
    rig.lifeboat(&rules, &s0, 60, pid, 2);
    assert!(would(&s0).is_none());
    assert_eq!(status(&s0).str_of("host").as_deref(), Some("absent"));
    assert_eq!(plan_rule(), None);
    // A fresh shed request: the act tier is a target, still dry run, the reason names the hint.
    write_policy(&hint, &hint_text(now_s(), "calm", "normal", "shed"), 0o644);
    let s1 = rig.dir.join("s1");
    rig.lifeboat(&rules, &s1, 60, pid, 2);
    let w = would(&s1).expect("a would-kill from the shed hint");
    assert_eq!(
        plan_rule().as_deref(),
        Some("tier:test"),
        "plan says it too"
    );
    assert_eq!(w.str_of("rule").as_deref(), Some("tier:test"));
    assert!(w.str_of("reason").unwrap().contains("host hint: shed"));
    assert!(line(&events(&s1), "host").is_some_and(|h| h
        .str_of("reason")
        .unwrap()
        .starts_with("host hint read: seq 4")));
    let st = status(&s1);
    assert!(st.str_of("host").unwrap().starts_with("ok: seq 4"));
    assert_eq!(st.str_of("mode").as_deref(), Some("dry-run"), "never arms");
    for ev in ["stop", "term", "kill"] {
        assert!(line(&events(&s1), ev).is_none(), "dry run logged {ev}");
    }
    assert!(tree.try_wait().unwrap().is_none() && sleeps.iter().all(|s| alive(*s)));
    // Host memory warn does the same; a busy host alone does not (it only shortens the CPU ladder).
    write_policy(&hint, &hint_text(now_s(), "calm", "warn", "none"), 0o644);
    let s2 = rig.dir.join("s2");
    rig.lifeboat(&rules, &s2, 60, pid, 2);
    assert!(would(&s2).is_some());
    write_policy(
        &hint,
        &hint_text(now_s(), "overloaded", "normal", "none"),
        0o644,
    );
    let s3 = rig.dir.join("s3");
    rig.lifeboat(&rules, &s3, 60, pid, 2);
    assert!(would(&s3).is_none(), "a busy host chooses no policy target");
    // A stale hint (ts 2 minutes old) is no hint, and is logged once as stale.
    write_policy(
        &hint,
        &hint_text(now_s() - 120, "calm", "critical", "shed"),
        0o644,
    );
    let s4 = rig.dir.join("s4");
    rig.lifeboat(&rules, &s4, 60, pid, 2);
    assert!(would(&s4).is_none());
    let h = line(&events(&s4), "host").expect("a host line").clone();
    assert!(h.str_of("reason").unwrap().contains("stale"), "{h:?}");
    // A refused file (group-writable, then an unknown key) is no hint, and is logged as refused.
    write_policy(&hint, &hint_text(now_s(), "calm", "normal", "shed"), 0o664);
    let s5 = rig.dir.join("s5");
    rig.lifeboat(&rules, &s5, 60, pid, 2);
    assert!(would(&s5).is_none());
    assert!(status(&s5).str_of("host").unwrap().starts_with("refused:"));
    write_policy(
        &hint,
        &hint_text(now_s(), "calm", "normal", "shed").replace('}', ",\"x\":1}"),
        0o644,
    );
    let s6 = rig.dir.join("s6");
    rig.lifeboat(&rules, &s6, 60, pid, 2);
    assert!(would(&s6).is_none());
    assert!(line(&events(&s6), "host")
        .unwrap()
        .str_of("reason")
        .unwrap()
        .contains("unknown key"));
    let _ = tree.kill();
    let _ = tree.wait();
}
