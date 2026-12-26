//! `boldos slot` and `boldos room` (R1.8, `docs/parts/room.md`) against a fake helper whose `room` answer the test writes,
//! and a slot directory in a temp dir (`BOLD_TEST_SLOT_DIR`). No helperd, no root.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let root = std::env::temp_dir().join(format!("bslot-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fake")).unwrap();
        std::fs::create_dir_all(root.join("slots")).unwrap();
        for n in 1..=8 {
            std::fs::write(root.join(format!("slots/slot{n}")), "").unwrap();
        }
        std::fs::write(root.join("slots/starts"), "").unwrap();
        Rig { root }
    }

    /// The fake helper's `room` answer: this verdict, this floor and ceiling, 64 GB of headroom.
    fn room(&self, verdict: &str, floor: u32, ceiling: u32) {
        let disk = if verdict == "STOP" { "stop" } else { "ok" };
        let text = format!(
            r#"{{"v":1,"id":"fixture","exit":0,"envelope":{{"ok":true,"action":"room","changed":false,"job":null,"plan":null,"checks":[],"next":[],"ask_user":null,"error":null,"suggestion":null,"data":{{"verdict":"{verdict}","reasons":[],"memory":{{"state":"ok","headroom_bytes":68719476736}},"disk":{{"state":"{disk}"}},"slots":{{"floor":{floor},"ceiling":{ceiling}}}}}}}}}"#
        );
        std::fs::write(self.root.join("fake/room.json"), text).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::boldos_bin();
        c.args(args)
            .env("BOLD_TEST_FAKE_HELPER", self.root.join("fake"))
            .env("BOLD_TEST_SLOT_DIR", self.root.join("slots"))
            .env_remove("BOLD_SLOT");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn slots(&self) -> &Path {
        &self.root
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

/// Wait until `pid` holds slot 1: the holder writes its pid into the slot file right after it takes the lock. Never
/// a lock from the test itself, which could make the holder miss its turn.
fn wait_busy(dir: &Path, pid: u32) {
    let want = format!("\"pid\":{pid},");
    let t = Instant::now();
    while !std::fs::read_to_string(dir.join("slots/slot1"))
        .unwrap()
        .contains(&want)
    {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "slot 1 never became busy"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_floor_admits_when_room_says_wait_and_the_exit_code_passes_through() {
    let rig = Rig::new("floor");
    rig.room("WAIT", 1, 2);
    let o = rig.run(&["slot", "run", "--", "sh", "-c", "exit 7"]);
    assert_eq!(code(&o), 7, "{}", String::from_utf8_lossy(&o.stderr));
    // Above the floor, WAIT opens nothing: with slot 1 held, a second job times out (75) and runs nothing.
    let mut holder: Child = rig
        .cmd(&["slot", "run", "--", "sleep", "30"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_busy(rig.slots(), holder.id());
    let marker = rig.root.join("ran");
    let o = rig.run(&[
        "slot",
        "run",
        "--timeout",
        "1s",
        "--",
        "touch",
        marker.to_str().unwrap(),
    ]);
    assert_eq!(code(&o), 75);
    assert!(!marker.exists(), "nothing ran");
    // With room OK the second slot opens.
    rig.room("OK", 1, 2);
    let o = rig.run(&["slot", "run", "--timeout", "5s", "--", "true"]);
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    // `slot` names the holder by its command name and pid.
    let st = rig.run(&["slot"]);
    let text = String::from_utf8(st.stdout).unwrap();
    assert!(
        text.contains("slot 1 (always open): busy by sleep (pid"),
        "{text}"
    );
    holder.kill().unwrap();
    holder.wait().unwrap();
}

#[test]
fn a_crashed_holder_frees_its_slot() {
    let rig = Rig::new("crash");
    rig.room("STOP", 1, 1);
    // A disk STOP closes even the floor.
    let o = rig.run(&["slot", "run", "--timeout", "1s", "--", "true"]);
    assert_eq!(code(&o), 75);
    rig.room("WAIT", 1, 1);
    let mut holder = rig
        .cmd(&["slot", "run", "--", "sleep", "30"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_busy(rig.slots(), holder.id());
    assert_eq!(
        code(&rig.run(&["slot", "run", "--timeout", "1s", "--", "true"])),
        75
    );
    // kill -9: the kernel drops the lock with the process.
    holder.kill().unwrap();
    holder.wait().unwrap();
    let o = rig.run(&["slot", "run", "--timeout", "5s", "--", "true"]);
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn room_exits_go_or_not_now_and_unknown_when_the_helper_is_gone() {
    let rig = Rig::new("room");
    // 0 starts (OK, LOW-DISK); 5 is "not now" (the contract's state_conflict); the verdict is in the output.
    for (v, c) in [
        ("OK", 0),
        ("WAIT", 5),
        ("STOP", 5),
        ("UNKNOWN", 5),
        ("LOW-DISK", 0),
    ] {
        rig.room(v, 1, 2);
        let o = rig.run(&["room"]);
        assert_eq!(code(&o), c, "{v}");
        assert!(String::from_utf8_lossy(&o.stdout).starts_with(&format!("{v}: ")));
    }
    // No helper at all: exit 6, and slot opens only the floor (here: slot 1 runs, the exit passes through).
    let mut c = common::boldos_bin();
    let o = c
        .args(["room"])
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .output()
        .unwrap();
    assert_eq!(code(&o), 6);
    let o = common::boldos_bin()
        .args(["slot", "run", "--", "sh", "-c", "exit 3"])
        .env_remove("BOLD_TEST_FAKE_HELPER")
        .env("BOLD_TEST_SLOT_DIR", rig.root.join("slots"))
        .output()
        .unwrap();
    assert_eq!(code(&o), 3);
    // Without `run` a command is refused, never dropped in silence.
    assert_eq!(code(&rig.run(&["slot", "--", "true"])), 64);
}

#[test]
fn a_start_in_a_floor_slot_is_recorded_when_another_start_records_too() {
    let rig = Rig::new("record");
    rig.room("OK", 1, 1);
    let starts = rig.root.join("slots/starts");
    let other = std::fs::File::open(&starts).unwrap();
    other.lock().unwrap();
    let mut job = rig
        .cmd(&["slot", "run", "--mem", "3", "--", "true"])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    drop(other);
    assert!(job.wait().unwrap().success());
    let text = std::fs::read_to_string(&starts).unwrap();
    assert!(text.trim_end().ends_with(" 3000000000"), "{text:?}");
}

#[test]
fn the_name_of_a_holder_cannot_carry_a_terminal_escape() {
    let rig = Rig::new("escape");
    rig.room("OK", 1, 1);
    let slot = rig.root.join("slots/slot1");
    std::fs::write(&slot, r#"{"pid":1,"name":"x\u001b[2Jy"}"#).unwrap();
    let held = std::fs::File::open(&slot).unwrap();
    held.lock().unwrap();
    let text = String::from_utf8(rig.run(&["slot"]).stdout).unwrap();
    assert!(text.contains("busy by x?[2Jy (pid 1"), "{text:?}");
}
