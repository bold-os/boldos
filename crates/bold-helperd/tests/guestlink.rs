//! The guest link from helperd's side, against the real guest daemon: `bold-guestlink daemon --test-unix` stands in for
//! the guest and its vsock port (no VM, no vsock). helperd's poller runs one cycle at a time (`poll_once`) on a test
//! root. The "holder" of the VM slot is this test process: it holds the slot's flock and its pid is alive, as a
//! `boldos vm run` that became the runner would be. Nothing here shuts anything down: the guest's shutdown command is a
//! script that appends a line to a marker file.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use bold_helperd::guestlink::{poll_once, read_holders, request_shutdown, Memory};
use bold_helperd::Config;
use bold_lifeboat_contract::guests as gfile;
use bold_proto::guestlink::{stale, GuestLevel, HostHint, Priority};
use std::fs::{File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The guest daemon's binary, in the same target folder as this test. A test run of only this package does not build
/// it, so build it when it is missing (offline, as the gate does).
fn guest_bin() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let exe = std::env::current_exe().unwrap();
        // The profile folder (`target/debug`) above this test's binary: cargo may keep test binaries deeper.
        let dir = exe
            .ancestors()
            .find(|a| {
                a.file_name()
                    .is_some_and(|n| n == "debug" || n == "release")
            })
            .expect("a debug or release folder above the test binary")
            .to_path_buf();
        let bin = dir.join("bold-guestlink");
        if !bin.exists() {
            let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
            c.args(["build", "--offline", "--locked", "-p", "bold-guestlink"]);
            if dir.file_name().is_some_and(|n| n == "release") {
                c.arg("--release");
            }
            let o = c.output().unwrap();
            assert!(
                o.status.success() && bin.exists(),
                "cannot build bold-guestlink: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        }
        bin
    })
    .clone()
}

fn put(p: &Path, text: &str, mode: u32) {
    std::fs::write(p, text).unwrap();
    std::fs::set_permissions(p, Permissions::from_mode(mode)).unwrap();
}

struct Rig {
    root: PathBuf,
    cfg: Config,
    /// The guest's own folders.
    guest: PathBuf,
    sock: PathBuf,
    hint: PathBuf,
    mark: PathBuf,
    child: Option<Child>,
    /// The slot lock this test holds as the "runner".
    lock: Option<File>,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("hd-link-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "run/slots",
            "state/lifeboat",
            "state/receipts",
            "guest/state",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for d in ["", "run", "run/slots", "state", "state/lifeboat", "guest"] {
            std::fs::set_permissions(root.join(d), Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        let guest = root.join("guest");
        let rig = Rig {
            cfg,
            sock: guest.join("vsock-7484.sock"),
            hint: guest.join("hint.json"),
            mark: guest.join("shutdowns"),
            guest,
            root,
            child: None,
            lock: None,
        };
        // The host lifeboat: busy host (swarm trigger busy, memory level act), polled now.
        rig.host_status("act", "busy");
        // The guest lifeboat's files: act level, dry run, one demote 20 s ago.
        let t = now_s();
        put(
            &rig.guest.join("state/status.json"),
            &format!(
                r#"{{"v":1,"ts":{ms},"last_poll_ms":{ms},"mode":"dry-run","level":"act","avail_pct":41}}"#,
                ms = t * 1000
            ),
            0o644,
        );
        put(
            &rig.guest.join("state/lifeboat.jsonl"),
            &format!(
                "{{\"ts\":{},\"ev\":\"demote\",\"mode\":\"dry-run\",\"path\":\"/usr/libexec/mds_stores\",\"rule\":\"cpu-stuck\",\"reason\":\"x\"}}\n",
                (t - 20) * 1000
            ),
            0o644,
        );
        // The app's grant: critical.
        put(
            &rig.root.join("state/receipts/app-mes.json"),
            r#"{"id":"mes","package":{"version":"1","priority":"critical","payload":"x"}}"#,
            0o644,
        );
        rig
    }

    fn host_status(&self, level: &str, swarm: &str) {
        let ms = now_s() * 1000;
        put(
            &self.root.join("state/lifeboat/status.json"),
            &format!(
                r#"{{"v":1,"ts":{ms},"last_poll_ms":{ms},"mode":"dry-run","level":"{level}","swarm_trigger":"{swarm}","demoted":0}}"#
            ),
            0o644,
        );
    }

    fn start_guest(&mut self) {
        let cmd = self.guest.join("shutdown.sh");
        put(
            &cmd,
            &format!("#!/bin/sh\necho x >> '{}'\n", self.mark.display()),
            0o755,
        );
        let _ = std::fs::remove_file(&self.sock);
        self.child = Some(
            Command::new(guest_bin())
                .arg("daemon")
                .args(["--state"])
                .arg(self.guest.join("state"))
                .arg("--hint")
                .arg(&self.hint)
                .arg("--test-unix")
                .arg(&self.sock)
                .arg("--shutdown-cmd")
                .arg(&cmd)
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let end = Instant::now() + Duration::from_secs(10);
        while !self.sock.exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(self.sock.exists(), "the guest daemon did not listen");
    }

    fn stop_guest(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Take VM slot 1 as `boldos vm run` does: the lock, then the holder line.
    fn hold_slot(&mut self, link: Option<&Path>, app: Option<&str>) {
        let p = self.root.join("run/slots/vm-1");
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&p)
            .unwrap();
        f.try_lock().unwrap();
        let js = |o: Option<String>| o.map_or("null".to_string(), |v| format!("\"{v}\""));
        put(
            &p,
            &format!(
                r#"{{"pid":{},"uid":{},"name":"tart","since":{},"app":{},"link":{},"mem_mb":null}}"#,
                std::process::id(),
                bold_sys::euid(),
                now_s(),
                js(app.map(String::from)),
                js(link.map(|l| l.display().to_string()))
            ),
            0o600,
        );
        self.lock = Some(f);
    }

    fn free_slot(&mut self) {
        self.lock = None;
    }

    fn cycle(&self) -> Option<gfile::Guests> {
        poll_once(&self.cfg, now_s(), &mut Memory::default());
        gfile::load(
            &self.root.join("state/lifeboat").join(gfile::FILE),
            bold_sys::euid(),
        )
        .ok()
    }

    fn guest_hint(&self) -> HostHint {
        HostHint::parse(&std::fs::read_to_string(&self.hint).unwrap()).unwrap()
    }

    fn shutdowns(&self) -> usize {
        std::fs::read_to_string(&self.mark).map_or(0, |t| t.lines().count())
    }

    fn wait_shutdowns(&self, n: usize) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while self.shutdowns() < n && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.shutdowns() == n
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop_guest();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_cycle_sends_the_hint_and_writes_the_report_to_guests_json() {
    let mut r = Rig::new("cycle");
    r.start_guest();
    r.hold_slot(Some(&r.sock.clone()), Some("mes"));
    let g = r.cycle().expect("guests.json");
    assert_eq!(g.guests.len(), 1);
    let e = &g.guests[0];
    assert_eq!(
        (e.slot.as_str(), e.app.as_deref().expect("app")),
        ("vm-1", "mes")
    );
    assert_eq!(e.priority, Priority::Critical, "from the app's receipt");
    assert_eq!(e.holder_pid, std::process::id());
    assert!(e.holder_start > 0);
    let rep = e.report.expect("the guest answered");
    assert_eq!(rep.guest_level, GuestLevel::Act, "the guest's own level");
    // `still_hot` depends on this Mac's load (the guest daemon reads it), so it is not asserted.
    assert!(!stale(rep.ts, now_s()));
    assert_eq!(e.shutdown, None);
    // What the guest got: a busy host (swarm trigger busy) with memory at warn (the host lifeboat's level is act), the app's priority.
    let h = r_hint(&r);
    assert_eq!(
        (
            h.host_level.as_str(),
            h.host_mem.as_str(),
            h.priority.as_str(),
            h.request.as_str()
        ),
        ("busy", "warn", "critical", "none")
    );
    assert_eq!(h.seq, 1);
    // The next cycle's seq is higher, and a calmer host is reported as such.
    r.host_status("normal", "calm");
    r.cycle().unwrap();
    let h = r_hint(&r);
    assert_eq!(
        (h.seq, h.host_level.as_str(), h.host_mem.as_str()),
        (2, "calm", "normal")
    );
    // The file is the lifeboat's kind: root-owned mode, 0644 in a test.
    let m = std::fs::metadata(r.root.join("state/lifeboat/guests.json")).unwrap();
    assert_eq!(m.permissions().mode() & 0o7777, 0o644);
}

fn r_hint(r: &Rig) -> HostHint {
    r.guest_hint()
}

#[test]
fn the_seq_never_goes_back_after_a_restart_of_the_poller() {
    let mut r = Rig::new("seq");
    r.start_guest();
    r.hold_slot(Some(&r.sock.clone()), Some("mes"));
    r.cycle().unwrap();
    r.cycle().unwrap();
    assert_eq!(r_hint(&r).seq, 2);
    // A new `Memory` is a new poller; the state file holds the seq.
    r.cycle().unwrap();
    assert_eq!(r_hint(&r).seq, 3);
    let st = std::fs::read_to_string(r.root.join("state/guestlink.json")).unwrap();
    assert!(st.contains("\"seq\":3"), "{st}");
}

#[test]
fn a_clean_shutdown_goes_in_the_next_hint_once_and_its_ack_shows_in_the_file() {
    let mut r = Rig::new("shutdown");
    r.start_guest();
    r.hold_slot(Some(&r.sock.clone()), Some("mes"));
    r.cycle().unwrap();
    assert_eq!(r.shutdowns(), 0);
    let h = request_shutdown(&r.cfg, 1, now_s()).unwrap();
    assert_eq!((h.slot.as_str(), h.pid), ("vm-1", std::process::id()));
    let g = r.cycle().unwrap();
    assert_eq!(g.guests[0].shutdown, Some(gfile::Shutdown::Started));
    assert_eq!(r_hint(&r).request.as_str(), "shutdown");
    assert!(
        r.wait_shutdowns(1),
        "the guest ran its shutdown command once"
    );
    // The ask is answered: the next hints do not repeat it, and the answer stays in the file.
    let g = r.cycle().unwrap();
    assert_eq!(g.guests[0].shutdown, Some(gfile::Shutdown::Started));
    assert_eq!(r_hint(&r).request.as_str(), "none");
    assert!(r.wait_shutdowns(1));
}

#[test]
fn a_shutdown_needs_a_holder_with_a_link() {
    let mut r = Rig::new("nolink");
    assert!(request_shutdown(&r.cfg, 1, now_s())
        .unwrap_err()
        .contains("no verified holder"));
    assert!(request_shutdown(&r.cfg, 3, now_s()).is_err());
    r.hold_slot(None, Some("mes"));
    assert!(request_shutdown(&r.cfg, 1, now_s())
        .unwrap_err()
        .contains("no link"));
    // A holder with no link is still a guest in the file, with no report: its app's priority still counts.
    let g = r.cycle().unwrap();
    assert_eq!(g.guests[0].report, None);
    assert_eq!(g.guests[0].priority, Priority::Critical);
}

#[test]
fn a_guest_that_does_not_answer_gets_a_null_report_and_a_free_slot_removes_the_file() {
    let mut r = Rig::new("fail");
    r.start_guest();
    r.hold_slot(Some(&r.sock.clone()), Some("mes"));
    assert!(r.cycle().unwrap().guests[0].report.is_some());
    // The daemon dies; its socket file stays, and nothing listens: a connect is refused.
    r.stop_guest();
    assert!(r.sock.exists());
    let g = r.cycle().unwrap();
    assert_eq!(g.guests.len(), 1, "the holder is still a guest");
    assert_eq!(g.guests[0].report, None);
    // The slot is free: no guests.json at all.
    r.free_slot();
    assert!(r.cycle().is_none());
    assert!(!r.root.join("state/lifeboat/guests.json").exists());
}

#[test]
fn a_guest_without_fresh_lifeboat_files_sends_no_report() {
    let mut r = Rig::new("blind");
    r.start_guest();
    r.hold_slot(Some(&r.sock.clone()), Some("mes"));
    std::fs::remove_file(r.guest.join("state/status.json")).unwrap();
    let g = r.cycle().unwrap();
    assert_eq!(g.guests[0].report, None, "no information is not 'calm'");
}

#[test]
fn an_unsafe_link_is_not_connected_to() {
    let mut r = Rig::new("unsafe");
    r.start_guest();
    // The guest is listening, but the socket sits in a folder that others can write to: refused, never connected.
    let bad = r.root.join("open");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::set_permissions(&bad, Permissions::from_mode(0o777)).unwrap();
    let moved = bad.join("vsock-7484.sock");
    std::fs::rename(&r.sock, &moved).unwrap();
    r.hold_slot(Some(&moved), Some("mes"));
    let g = r.cycle().unwrap();
    assert_eq!(g.guests[0].report, None);
    assert!(!r.hint.exists(), "the guest never saw a hint");
}

#[test]
fn a_dead_or_reused_pid_is_not_a_holder() {
    let mut r = Rig::new("pid");
    r.hold_slot(Some(&r.sock.clone()), Some("mes"));
    let p = r.root.join("run/slots/vm-1");
    // A pid that does not exist.
    let text = std::fs::read_to_string(&p)
        .unwrap()
        .replace(&std::process::id().to_string(), "999999");
    put(&p, &text, 0o600);
    let (ok, refused) = read_holders(&r.cfg);
    assert!(ok.is_empty());
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(r.cycle().is_none(), "no verified holder, no file");
}
