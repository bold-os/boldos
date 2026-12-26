//! The daemon against real files and a real socket, as the user running the tests: `--test-unix` stands in for vsock
//! (the vsock listener needs a guest), `--shutdown-cmd` for `/sbin/shutdown`. Nothing here shuts anything down: the
//! override appends a line to a marker file.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use bold_guestlink::link;
use bold_proto::guestlink::{
    AckResult, ActEv, GuestLevel, GuestReport, HostHint, ReportMode, Request, HINT_MAX, REPORT_MAX,
    TOP_MAX,
};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_bold-guestlink");

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Rig {
    dir: PathBuf,
    state: PathBuf,
    hint: PathBuf,
    sock: PathBuf,
    mark: PathBuf,
    child: Option<Child>,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("gl-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let rig = Rig {
            state: dir.join("state"),
            hint: dir.join("hint.json"),
            sock: dir.join("s.sock"),
            mark: dir.join("shutdowns"),
            dir,
            child: None,
        };
        rig.write_status();
        rig.write_log();
        rig
    }

    fn put(&self, p: &Path, text: &str) {
        std::fs::write(p, text).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// A fake lifeboat status: act level, dry run, 41 % available, polled just now.
    fn write_status(&self) {
        self.put(
            &self.state.join("status.json"),
            &format!(
                r#"{{"v":1,"ts":{ms},"last_poll_ms":{ms},"mode":"dry-run","level":"act","avail_pct":41,"demoted":1}}"#,
                ms = now_s() * 1000
            ),
        );
    }

    /// A fake log: one demote 20 s ago, a heartbeat, a junk line.
    fn write_log(&self) {
        let t = now_s();
        self.put(
            &self.state.join("lifeboat.jsonl"),
            &format!(
                "{{\"ts\":{},\"ev\":\"demote\",\"mode\":\"dry-run\",\"path\":\"/usr/libexec/mds_stores\",\"rule\":\"cpu-stuck\",\"reason\":\"x\"}}\n\
                 {{\"ts\":{},\"ev\":\"heartbeat\",\"mode\":\"dry-run\",\"path\":null,\"rule\":null}}\n\
                 not json\n",
                (t - 20) * 1000,
                (t - 10) * 1000
            ),
        );
    }

    fn start(&mut self) {
        let cmd = self.dir.join("shutdown.sh");
        self.put(
            &cmd,
            &format!("#!/bin/sh\necho x >> '{}'\n", self.mark.display()),
        );
        std::fs::set_permissions(&cmd, std::fs::Permissions::from_mode(0o755)).unwrap();
        let child = Command::new(BIN)
            .arg("daemon")
            .arg("--state")
            .arg(&self.state)
            .arg("--hint")
            .arg(&self.hint)
            .arg("--test-unix")
            .arg(&self.sock)
            .arg("--shutdown-cmd")
            .arg(&cmd)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let end = Instant::now() + Duration::from_secs(10);
        while !self.sock.exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(self.sock.exists(), "the daemon did not listen");
    }

    fn shutdowns(&self) -> usize {
        std::fs::read_to_string(&self.mark).map_or(0, |t| t.lines().count())
    }

    /// Wait for the marker to hold `n` lines (the command runs after the answer is written).
    fn wait_shutdowns(&self, n: usize) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while self.shutdowns() < n && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.shutdowns() == n
    }

    /// One raw exchange. Ok(None): the daemon closed without an answer.
    fn raw(&self, line: &str) -> Result<Option<String>, String> {
        link::exchange(&self.sock, line, REPORT_MAX)
    }

    fn hint(&self, seq: u64, ts: u64, level: &str, mem: &str, req: &str) -> String {
        format!(
            r#"{{"v":1,"seq":{seq},"ts":{ts},"host_level":"{level}","host_mem":"{mem}","priority":"normal","request":"{req}"}}"#
        )
    }

    fn report(&self, line: &str) -> GuestReport {
        let a = self.raw(line).unwrap().expect("a report");
        GuestReport::parse(&a).unwrap()
    }

    fn alive(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_hint_is_written_and_the_report_comes_from_the_lifeboats_files() {
    let mut rig = Rig::new("report");
    rig.start();
    let line = rig.hint(17, now_s(), "busy", "warn", "none");
    let r = rig.report(&line);
    assert_eq!(
        (r.seq, r.guest_level, r.avail_pct),
        (17, GuestLevel::Act, 41)
    );
    assert_eq!(r.mode, ReportMode::DryRun);
    assert!(r.ncpu >= 1);
    assert!(r.top.len() <= TOP_MAX);
    assert!(
        r.top.windows(2).all(|w| w[0].cpu_pct >= w[1].cpu_pct),
        "top is by CPU"
    );
    // The one demote in the log, by name and rule only; the junk line and the heartbeat are not events.
    assert_eq!(r.acted.len(), 1);
    assert_eq!(
        (
            r.acted[0].ev,
            r.acted[0].name.as_str(),
            r.acted[0].reason.as_str()
        ),
        (ActEv::Demote, "mds_stores", "cpu-stuck")
    );
    let ack = r.ack.unwrap();
    assert_eq!(
        (ack.seq, ack.request, ack.result),
        (17, Request::None, AckResult::None)
    );
    // The hint file: the hint as sent (normalised), mode 0644, ours, and no temp file left behind.
    let text = std::fs::read_to_string(&rig.hint).unwrap();
    assert_eq!(
        HostHint::parse(&text).unwrap(),
        HostHint::parse(&line).unwrap()
    );
    let m = std::fs::metadata(&rig.hint).unwrap();
    assert_eq!(m.mode() & 0o7777, 0o644);
    assert_eq!(m.uid(), bold_sys::euid());
    let left: Vec<_> = std::fs::read_dir(&rig.dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // A newer hint replaces it.
    let r2 = rig.report(&rig.hint(18, now_s(), "calm", "normal", "shed"));
    assert_eq!(r2.seq, 18);
    assert!(std::fs::read_to_string(&rig.hint)
        .unwrap()
        .contains("\"seq\":18"));
    assert_eq!(rig.shutdowns(), 0, "no shutdown was asked for");
}

#[test]
fn the_send_subcommand_prints_the_report() {
    let mut rig = Rig::new("send");
    rig.start();
    let hf = rig.dir.join("h.json");
    rig.put(&hf, &rig.hint(5, now_s(), "calm", "normal", "none"));
    let out = Command::new(BIN)
        .arg("send")
        .arg(&rig.sock)
        .arg(&hf)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let r = GuestReport::parse(String::from_utf8(out.stdout).unwrap().trim()).unwrap();
    assert_eq!(r.seq, 5);
    // A hint file that is not a good hint is refused before anything is sent.
    rig.put(&hf, "{\"v\":1}");
    let out = Command::new(BIN)
        .arg("send")
        .arg(&rig.sock)
        .arg(&hf)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_shutdown_runs_once_per_seq_and_never_from_a_stale_hint() {
    let mut rig = Rig::new("shutdown");
    rig.start();
    let ack = |r: &GuestReport| {
        let a = r.ack.clone().unwrap();
        (a.seq, a.request, a.result)
    };
    // A new seq: started, and the command runs once, after the answer.
    let r = rig.report(&rig.hint(30, now_s(), "calm", "normal", "shutdown"));
    assert_eq!(ack(&r), (30, Request::Shutdown, AckResult::Started));
    assert!(rig.wait_shutdowns(1), "the override ran once");
    // The same seq again: refused, and no second run.
    let r = rig.report(&rig.hint(30, now_s(), "calm", "normal", "shutdown"));
    assert_eq!(ack(&r), (30, Request::Shutdown, AckResult::Refused));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(rig.shutdowns(), 1);
    // Another seq runs it again.
    let r = rig.report(&rig.hint(31, now_s(), "calm", "normal", "shutdown"));
    assert_eq!(ack(&r), (31, Request::Shutdown, AckResult::Started));
    assert!(rig.wait_shutdowns(2));
    // A stale hint (2 minutes old) with a new seq: refused, no run, and its file is not written.
    let r = rig.report(&rig.hint(32, now_s() - 120, "overloaded", "critical", "shutdown"));
    assert_eq!(ack(&r), (32, Request::Shutdown, AckResult::Refused));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(rig.shutdowns(), 2);
    assert!(
        std::fs::read_to_string(&rig.hint)
            .unwrap()
            .contains("\"seq\":31"),
        "the stale hint did not replace the fresh one"
    );
    // Negative control: shed and none never run the command.
    rig.report(&rig.hint(33, now_s(), "calm", "normal", "shed"));
    rig.report(&rig.hint(34, now_s(), "calm", "normal", "none"));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(rig.shutdowns(), 2);
}

#[test]
fn a_bad_line_gets_no_answer_and_changes_nothing() {
    let mut rig = Rig::new("bad");
    rig.start();
    let good = rig.hint(40, now_s(), "busy", "normal", "none");
    rig.report(&good);
    let before = std::fs::read_to_string(&rig.hint).unwrap();
    let bad = [
        "not json".to_string(),
        good.replace('}', ",\"extra\":1}"),
        good.replace("busy", "very busy"),
        good.replace("\"v\":1", "\"v\":2"),
        // Over 4 KiB.
        format!("{good}{}", " ".repeat(HINT_MAX + 1)),
    ];
    for b in &bad {
        assert_eq!(
            rig.raw(b).ok().flatten(),
            None,
            "{:?} got an answer",
            &b[..b.len().min(40)]
        );
    }
    assert!(rig.alive(), "the daemon survives bad lines");
    assert_eq!(std::fs::read_to_string(&rig.hint).unwrap(), before);
    // And it still answers a good one.
    assert_eq!(
        rig.report(&rig.hint(41, now_s(), "calm", "normal", "none"))
            .seq,
        41
    );
}

#[test]
fn without_a_running_lifeboat_there_is_no_report_but_the_hint_and_the_shutdown_still_work() {
    let mut rig = Rig::new("nolb");
    rig.start();
    // A stale status.json (the lifeboat stopped polling 5 minutes ago): no report.
    rig.put(
        &rig.state.join("status.json"),
        &format!(
            r#"{{"v":1,"last_poll_ms":{},"mode":"dry-run","level":"normal","avail_pct":90}}"#,
            (now_s() - 300) * 1000
        ),
    );
    assert_eq!(
        rig.raw(&rig.hint(50, now_s(), "busy", "normal", "none"))
            .unwrap(),
        None
    );
    assert!(std::fs::read_to_string(&rig.hint)
        .unwrap()
        .contains("\"seq\":50"));
    // No status.json at all, and a shutdown request: no report, and the shutdown runs.
    std::fs::remove_file(rig.state.join("status.json")).unwrap();
    assert_eq!(
        rig.raw(&rig.hint(51, now_s(), "calm", "normal", "shutdown"))
            .unwrap(),
        None
    );
    assert!(rig.wait_shutdowns(1));
    // The lifeboat is back: reports again.
    rig.write_status();
    assert_eq!(
        rig.report(&rig.hint(52, now_s(), "calm", "normal", "none"))
            .seq,
        52
    );
}

#[test]
fn a_shutdown_runs_when_the_hint_file_cannot_be_written() {
    let mut rig = Rig::new("nowrite");
    // A folder in the hint file's place: every write of the file fails, as on a full disk.
    std::fs::create_dir(&rig.hint).unwrap();
    rig.start();
    let r = rig.report(&rig.hint(70, now_s(), "calm", "normal", "shutdown"));
    let a = r.ack.unwrap();
    assert_eq!((a.seq, a.result), (70, AckResult::Started));
    assert!(rig.wait_shutdowns(1));
}

#[test]
fn a_group_writable_status_file_is_not_trusted() {
    let mut rig = Rig::new("unsafe");
    rig.start();
    let st = rig.state.join("status.json");
    std::fs::set_permissions(&st, std::fs::Permissions::from_mode(0o664)).unwrap();
    assert_eq!(
        rig.raw(&rig.hint(60, now_s(), "calm", "normal", "none"))
            .unwrap(),
        None
    );
    std::fs::set_permissions(&st, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        rig.report(&rig.hint(61, now_s(), "calm", "normal", "none"))
            .seq,
        61
    );
}
