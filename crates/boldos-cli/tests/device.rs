//! `boldos device` (`docs/parts/devices.md`) against a fake toolchain. `idevice_id`, `ideviceinfo`,
//! `idevicedevmodectl`, `iproxy` and `pymobiledevice3` are shell scripts in a temp folder, and WDA is a loopback
//! server on a thread of the test. PATH is that folder and `/bin` only, and every tool is also named by path, so no
//! real phone, `usbmuxd` or runner is reachable. The timings are the daemon's own, scaled down by
//! `BOLD_TEST_DEVICE_TIMING`.

mod common;

use bold_proto::json::{self, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A UDID of its own for each test and phone: the daemon adopts any process of the owner that runs exactly a phone's
/// runner argv, so two tests that ran in parallel on one UDID would adopt each other's fake runner.
/// Unique to this test process: the daemon finds a runner by its argv, and another run of these tests on the same Mac
/// must not offer it one.
fn udid(test: char, phone: char) -> String {
    format!("0000811{test}-000{phone}1B2C{:08X}", std::process::id())
}

const RUNNER: &str = "ai.example.wda.xctrunner";
const TIMING: &str =
    "tick=100,probe=300,recheck=300,settle=100,debounce=100,backoff=100,kill_grace=500,renew=300,check=150,ui=5,idle=1500";

const IDEVICE_ID: &str =
    "#!/bin/sh\n[ -f \"$FAKE_DEV/usb_fails\" ] && exit 1\n[ \"$1\" = -l ] && cat \"$FAKE_DEV/plugged\" 2>/dev/null\nexit 0\n";
const IDEVICEINFO: &str = "#!/bin/sh\nif [ -f \"$FAKE_DEV/unpaired\" ]; then echo 'ERROR: lockdown: Invalid HostID' >&2; exit 255; fi\n[ \"$4\" = BootSessionID ] && { echo BOOT-1; exit 0; }\necho 18.2\n";
const IDEVICEDEVMODECTL: &str =
    "#!/bin/sh\nif [ -f \"$FAKE_DEV/devmode_off\" ]; then echo disabled; else echo enabled; fi\n";
// The forward only has to exist and end on TERM: the fake WDA listens on the port itself.
const IPROXY: &str = "#!/bin/sh\ntrap 'exit 0' TERM\nwhile :; do sleep 0.2; done\n";
const PMD: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_DEV/calls"
case "$1 $2" in
  "apps list")
    if [ -f "$FAKE_DEV/no_runner" ]; then echo '{"com.apple.mobilesafari":{}}'; else echo '{"com.apple.mobilesafari":{},"ai.example.wda.xctrunner":{}}'; fi
    exit 0 ;;
  "apps install") rm -f "$FAKE_DEV/no_runner"; exit 0 ;;
  "mounter auto-mount") exit 0 ;;
  "crash ls") cat "$FAKE_DEV/crashes" 2>/dev/null; exit 0 ;;
  "developer dvt")
    [ "$3" = launch ] && exit 0
    if [ "$3" = proclist ]; then
      [ -f "$FAKE_DEV/locked" ] && { echo "InvalidServiceError: InvalidService" >&2; exit 1; }
      echo '[]'; exit 0
    fi
    echo "$$" >> "$FAKE_DEV/starts"
    if [ -f "$FAKE_DEV/locked" ]; then echo "InvalidServiceError: InvalidService"; exit 1; fi
    if [ -f "$FAKE_DEV/refuse" ]; then
      echo "initializationForUITestingDidFailWithError: the passcode prompt timed out"
      exit 1
    fi
    echo "testCaseDidStart"
    trap 'exit 0' TERM
    while :; do sleep 0.2; done ;;
esac
exit 9
"#;

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn left_s(v: &Value) -> i64 {
    let at = bold_proto::time::parse(&v.str_of("expires_at").unwrap()).unwrap();
    (at - bold_proto::time::now_ms()) / 1000
}

fn wait_for(secs: u64, mut ok: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ok()
}

fn alive(pid: i64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

const HOME: &str = "ai.example.home";

/// The screen of a personal phone: the app in front, the battery, the lock, and the Settings app with one Auto-Lock
/// page. A row of its first page shows only after a drag.
struct Screen {
    front: String,
    battery: u8,
    locked: bool,
    page: &'static str,
    dragged: bool,
    autolock: String,
    /// The value with the checkmark on the Auto-Lock page. As on iOS, only its Back button saves it.
    chosen: String,
    /// How often WDA was asked to end.
    shutdowns: u32,
    /// The Auto-Lock page shows no checkmark.
    blind: bool,
    /// How many WDA sessions were made.
    sessions: u32,
    /// How long WDA thinks before it says that a session is live.
    slow_ms: u64,
}

impl Screen {
    /// The `value` of the answer to one request.
    fn answer(&mut self, m: &str, path: &str, body: &str) -> Option<String> {
        let find = |labels: &[&str]| {
            let ids: Vec<String> = labels
                .iter()
                .filter(|l| body.contains(&format!("'{l}'")))
                .map(|l| format!(r#"{{"ELEMENT":"{}"}}"#, l.replace([' ', '&'], "_")))
                .collect();
            format!("[{}]", ids.join(","))
        };
        let app = json::parse(body).ok().and_then(|v| v.str_of("bundleId"));
        let (id, leaf) = path
            .strip_prefix("/element/")
            .and_then(|r| r.split_once('/'))
            .unwrap_or_default();
        let label = id.replace('_', " ");
        Some(match (m, path) {
            ("POST", "/session") => {
                self.sessions += 1;
                return None;
            }
            ("GET", "/wda/activeAppInfo") => format!(r#"{{"bundleId":"{}"}}"#, self.front),
            ("GET", "/wda/shutdown") => {
                self.shutdowns += 1;
                "null".into()
            }
            ("GET", "/wda/locked") => self.locked.to_string(),
            ("GET", "/wda/batteryInfo") => format!(r#"{{"level":0.5,"state":{}}}"#, self.battery),
            ("GET", "/window/size") => r#"{"width":390,"height":844}"#.into(),
            ("POST", "/wda/apps/terminate") => {
                self.page = "root";
                "true".into()
            }
            ("POST", "/wda/apps/launch" | "/wda/apps/activate") => {
                self.front = app?;
                (self.page, self.dragged) = ("root", false);
                "null".into()
            }
            ("POST", "/wda/dragfromtoforduration") => {
                self.dragged = true;
                "null".into()
            }
            ("POST", "/elements") if self.front != "com.apple.Preferences" => "[]".into(),
            ("POST", "/elements") => match self.page {
                "root" if self.dragged => find(&["Display & Brightness"]),
                "display" => find(&["Auto-Lock", self.autolock.as_str()]),
                "autolock" => find(&["30 seconds", "1 minute", "Never", "BackButton"]),
                _ => "[]".into(),
            },
            ("POST", _) if leaf == "click" => {
                match self.page {
                    "root" => self.page = "display",
                    "display" => (self.page, self.chosen) = ("autolock", self.autolock.clone()),
                    _ if label == "BackButton" => {
                        (self.page, self.autolock) = ("display", self.chosen.clone())
                    }
                    _ => self.chosen = label,
                }
                "null".into()
            }
            ("GET", _) if leaf == "rect" => r#"{"x":0,"y":300,"width":390,"height":44}"#.into(),
            ("GET", _) if leaf == "attribute/label" => format!("\"{label}\""),
            ("GET", _) if leaf == "attribute/value" => {
                if self.chosen == label && !self.blind {
                    "\"1\"".into()
                } else {
                    "null".into()
                }
            }
            ("GET", _) if leaf == "attribute/selected" => "\"false\"".into(),
            _ => return None,
        })
    }
}

/// A WDA on a loopback port. While `up` is false it takes a connection and closes it without a word.
struct Wda {
    port: u16,
    up: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    screen: Arc<Mutex<Screen>>,
}

impl Wda {
    fn screen(&self) -> std::sync::MutexGuard<'_, Screen> {
        self.screen.lock().unwrap()
    }

    fn start(up: bool) -> Wda {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let port = l.local_addr().unwrap().port();
        let (upf, stop) = (
            Arc::new(AtomicBool::new(up)),
            Arc::new(AtomicBool::new(false)),
        );
        let (u2, s2) = (upf.clone(), stop.clone());
        let screen = Arc::new(Mutex::new(Screen {
            front: RUNNER.into(),
            battery: 2,
            locked: false,
            page: "root",
            dragged: false,
            autolock: "30 seconds".into(),
            chosen: String::new(),
            shutdowns: 0,
            blind: false,
            sessions: 0,
            slow_ms: 0,
        }));
        let scr = screen.clone();
        std::thread::spawn(move || {
            while !s2.load(Ordering::SeqCst) {
                let Ok((mut c, _)) = l.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                if !u2.load(Ordering::SeqCst) {
                    continue;
                }
                let _ = c.set_nonblocking(false);
                let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut b = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&b[..k]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let (head, mut sent) = head
                    .split_once("\r\n\r\n")
                    .map(|(h, b)| (h.to_string(), b.to_string()))
                    .unwrap_or_default();
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|k| k.parse::<usize>().ok())
                    .unwrap_or(0);
                while sent.len() < want {
                    match c.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => sent.push_str(&String::from_utf8_lossy(&b[..k])),
                    }
                }
                let mut line = head.lines().next().unwrap_or("").split_whitespace();
                let (m, p) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
                if (m, p) == ("GET", "/session/S1") {
                    let ms = scr.lock().unwrap().slow_ms;
                    std::thread::sleep(Duration::from_millis(ms));
                }
                let on_screen = scr.lock().unwrap().answer(
                    m,
                    p.strip_prefix("/session/S1").unwrap_or(p),
                    &sent,
                );
                let shown = on_screen.map(|v| format!(r#"{{"value":{v},"sessionId":"S1"}}"#));
                let (status, body) = match (m, p) {
                    _ if shown.is_some() => (200, shown.as_deref().unwrap_or_default()),
                    ("GET", "/status") => (
                        200,
                        r#"{"value":{"ready":true,"state":"success"},"sessionId":null}"#,
                    ),
                    ("POST", "/session") => (
                        200,
                        r#"{"value":{"sessionId":"S1","capabilities":{}},"sessionId":"S1"}"#,
                    ),
                    ("GET", "/session/S1") => {
                        (200, r#"{"value":{"capabilities":{}},"sessionId":"S1"}"#)
                    }
                    ("POST", "/session/S1/appium/settings") => (200, r#"{"value":null}"#),
                    _ => (404, r#"{"value":{"error":"unknown command"}}"#),
                };
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Wda {
            port,
            up: upf,
            stop,
            screen,
        }
    }
}

impl Drop for Wda {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct Rig {
    root: PathBuf,
    daemon: Option<Child>,
    names: Vec<String>,
    timing: String,
}

impl Rig {
    /// The folder is short: a Unix socket path may be at most 103 bytes on macOS.
    fn new(tag: &str) -> Rig {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bdv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "f"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for (name, body) in [
            ("idevice_id", IDEVICE_ID),
            ("ideviceinfo", IDEVICEINFO),
            ("idevicedevmodectl", IDEVICEDEVMODECTL),
            ("iproxy", IPROXY),
            ("pymobiledevice3", PMD),
        ] {
            let p = root.join("bin").join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Rig {
            root,
            daemon: None,
            names: vec![],
            timing: TIMING.into(),
        }
    }

    fn state(&self) -> PathBuf {
        self.root.join("s")
    }

    fn plug(&self, udids: &[&str]) {
        std::fs::write(self.root.join("f/plugged"), udids.join("\n")).unwrap();
    }

    fn flag(&self, name: &str, on: bool) {
        let p = self.root.join("f").join(name);
        if on {
            std::fs::write(p, "").unwrap();
        } else {
            let _ = std::fs::remove_file(p);
        }
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join("f").join(name)).unwrap_or_default()
    }

    fn starts(&self) -> usize {
        self.file("starts").lines().count()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::boldos_bin();
        c.args(args)
            .env("PATH", format!("{}:/bin", self.root.join("bin").display()))
            .env("FAKE_DEV", self.root.join("f"))
            .env("BOLD_DEVICE_STATE", self.state())
            .env("BOLD_TEST_DEVICE_TIMING", &self.timing)
            .env("BOLD_TEST_FAKE_HELPER", self.root.join("no-helper"))
            .env_remove("BOLD_CALLER");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn start_daemon(&mut self, notify: &[&str]) {
        let bin = self.root.join("bin");
        let mut args = vec![
            "device".to_string(),
            "serve".into(),
            "--state".into(),
            self.state().display().to_string(),
            "--pmd".into(),
            bin.join("pymobiledevice3").display().to_string(),
            "--iproxy".into(),
            bin.join("iproxy").display().to_string(),
            "--idevice-id".into(),
            bin.join("idevice_id").display().to_string(),
        ];
        if !notify.is_empty() {
            args.push("--notify".into());
            args.extend(notify.iter().map(|s| s.to_string()));
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("daemon.log"))
            .unwrap();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let child = self
            .cmd(&args)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.daemon = Some(child);
        assert!(
            wait_for(20, || self.state().join("ctl.sock").exists()
                && code(&self.run(&["device", "--json"])) == 0),
            "the daemon did not answer: {}",
            self.daemon_log()
        );
    }

    fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
    }

    /// The runner of `a` dies. The daemon's one line about it, with no "not known": the facts were noted when it was ready.
    fn assert_loss_has_facts(&self) {
        let pid = self.runner_pid("a").to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        let lost = || self.daemon_log().contains("lost the runner");
        assert!(wait_for(20, lost), "{}", self.daemon_log());
        let log = self.daemon_log();
        let line = log.lines().find(|l| l.contains("lost the runner"));
        let line = line.unwrap_or_default();
        assert!(line.contains("no reboot; no new crash files"), "{line}");
    }

    /// SIGTERM: it saves, exits 0 and leaves the runners and forwards running.
    fn stop_daemon(&mut self) {
        let mut d = self.daemon.take().unwrap();
        let _ = Command::new("kill").arg(d.id().to_string()).status();
        assert!(
            wait_for(10, || d.try_wait().unwrap().is_some()),
            "the daemon did not stop on SIGTERM"
        );
        assert_eq!(d.wait().unwrap().code(), Some(0), "{}", self.daemon_log());
    }

    fn data(&self) -> Value {
        let o = self.run(&["device", "--json"]);
        json::parse(String::from_utf8_lossy(&o.stdout).trim())
            .ok()
            .and_then(|v| v.field("data").cloned())
            .unwrap_or(Value::Null)
    }

    fn phone(&self, name: &str) -> Option<Value> {
        self.data()
            .field("devices")
            .and_then(Value::as_arr)
            .and_then(|a| {
                a.iter()
                    .find(|d| d.str_of("name").as_deref() == Some(name))
                    .cloned()
            })
    }

    fn rung(&self, name: &str) -> String {
        self.phone(name)
            .and_then(|p| p.str_of("rung"))
            .unwrap_or_default()
    }

    fn wait_rung(&self, name: &str, want: &str) {
        assert!(
            wait_for(30, || self.rung(name) == want),
            "{name} is {:?}, wanted {want}\n{}",
            self.rung(name),
            self.daemon_log()
        );
    }

    fn enroll(&mut self, udid: &str, name: &str, port: u16, more: &[&str]) {
        let port = port.to_string();
        let mut a = vec![
            "device", "enroll", udid, "--name", name, "--port", &port, "--runner", RUNNER,
        ];
        a.extend_from_slice(more);
        let o = self.run(&a);
        assert_eq!(code(&o), 0, "{}", text(&o));
        self.names.push(name.to_string());
    }

    fn runner_pid(&self, name: &str) -> i64 {
        self.phone(name)
            .and_then(|p| p.num_of("runner_pid"))
            .map_or(0, |p| p as i64)
    }

    fn last_error(&self, name: &str) -> String {
        self.phone(name)
            .and_then(|p| p.str_of("last_error"))
            .unwrap_or_default()
    }

    /// How long the lease on a phone still runs, in seconds. None: no lease.
    fn lease_left_s(&self, name: &str) -> Option<i64> {
        let h = self.phone(name)?.field("holder")?.clone();
        Some(left_s(&h))
    }

    /// The state and the `why` of a personal phone.
    fn session(&self, name: &str) -> (String, String) {
        let p = self
            .phone(name)
            .and_then(|p| p.field("personal").cloned())
            .unwrap_or(Value::Null);
        (
            p.str_of("state").unwrap_or_default(),
            p.str_of("why").unwrap_or_default(),
        )
    }

    fn wait_session(&self, name: &str, state: &str, why: &str) {
        assert!(
            wait_for(30, || self.session(name) == (state.into(), why.into())),
            "{name} is {:?}, wanted {state} {why}\n{}",
            self.session(name),
            self.daemon_log()
        );
    }

    /// A granted lease's token.
    fn lease(&self, sel: &str) -> (String, String) {
        let o = self.run(&[
            "device", "lease", sel, "--mode", "wda", "--wait", "20s", "--json",
        ]);
        assert_eq!(code(&o), 0, "{}", text(&o));
        let v = json::parse(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
        let d = v.field("data").unwrap();
        (d.str_of("token").unwrap(), d.str_of("device").unwrap())
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // The daemon's own stop: forget each phone (its runner and forward end), then the daemon.
        if self.daemon.is_some() {
            for n in self.names.clone() {
                if !self.session(&n).0.is_empty() {
                    let _ = self.run(&["device", "reclaim", &n]);
                    wait_for(10, || {
                        matches!(self.session(&n).0.as_str(), "off" | "ended")
                    });
                }
                let _ = self.run(&["device", "forget", &n]);
            }
        } else {
            // No daemon: end what its last run left, by the pids it recorded.
            for n in &self.names {
                let t = std::fs::read_to_string(self.state().join(n).join("rig.json"))
                    .unwrap_or_default();
                if let Ok(v) = json::parse(t.trim()) {
                    for k in ["runner", "forward"] {
                        if let Some(p) = v.field(k).and_then(|r| r.num_of("pid")) {
                            let _ = Command::new("kill").arg((p as i64).to_string()).status();
                        }
                    }
                }
            }
        }
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
        if std::env::var_os("BDV_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
fn a_phone_goes_ready_is_leased_and_its_runner_outlives_the_daemon() {
    let mut r = Rig::new("life");
    let ua = udid('1', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    // The runner is not on the phone: the enrolled ipa installs it.
    r.flag("no_runner", true);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &["--ipa", "/x/wda.ipa"]);
    r.wait_rung("a", "ready");
    assert!(
        r.file("calls").contains("apps install"),
        "{}",
        r.file("calls")
    );
    assert!(
        r.file("calls").contains("mounter auto-mount"),
        "the disk image is mounted before a start"
    );
    assert_eq!(r.starts(), 1);
    assert_eq!(code(&r.run(&["device", "lend", "a"])), 64, "a test phone");
    let pid = r.runner_pid("a");
    assert!(pid > 1 && alive(pid));

    // `with`: the lease is in the command's environment, the exit code is the command's, the lease ends after it.
    let o = r.run(&[
        "device",
        "with",
        "a",
        "--mode",
        "wda",
        "--",
        "sh",
        "-c",
        "echo $BOLD_DEVICE:$BOLD_DEVICE_SESSION:$BOLD_DEVICE_MODE; exit 7",
    ]);
    assert_eq!(code(&o), 7, "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "a:S1:wda\n");
    assert!(
        r.phone("a").unwrap().field("holder").is_none(),
        "the lease ended with the command"
    );

    // One holder at a time: the second lease waits and then gets "not now" (5), and a release of the first ends it.
    let (token, _) = r.lease("a");
    let o = r.run(&["device", "lease", "a", "--mode", "bench", "--wait", "1s"]);
    assert_eq!(code(&o), 5, "{}", text(&o));
    assert_eq!(code(&r.run(&["device", "release", &token])), 0);
    assert_eq!(
        code(&r.run(&["device", "release", &token])),
        5,
        "a second release is not the holder"
    );
    let (token, _) = r.lease("a");
    assert_eq!(code(&r.run(&["device", "release", &token])), 0);

    // SIGTERM leaves the runner running; the next daemon adopts it, starts no second one.
    r.stop_daemon();
    assert!(alive(pid), "the runner outlives the daemon");
    r.start_daemon(&[]);
    r.wait_rung("a", "ready");
    assert_eq!(r.runner_pid("a"), pid);
    assert_eq!(r.starts(), 1, "adopted, not started again");
    assert_eq!(
        r.phone("a")
            .unwrap()
            .get("adopted")
            .and_then(Value::as_bool),
        Some(true)
    );

    // `down --force` stops the runner, and `up` starts one again (a second start, by the owner's word).
    assert_eq!(code(&r.run(&["device", "down", "a", "--force"])), 0);
    assert_eq!(r.rung("a"), "stopped");
    assert!(wait_for(10, || !alive(pid)));
    assert_eq!(code(&r.run(&["device", "up", "a"])), 0);
    r.wait_rung("a", "ready");
    assert_eq!(r.starts(), 2);

    // `forget` ends a lease that a `with` still holds: its next renewal is refused, and it stops the command (5).
    let mut w = r
        .cmd(&[
            "device", "with", "a", "--mode", "wda", "--ttl", "30s", "--", "sleep", "30",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // What it says, read while it runs.
    let said = Arc::new(Mutex::new(String::new()));
    let (mut pipe, to) = (w.stderr.take().unwrap(), said.clone());
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            let s = String::from_utf8_lossy(&buf[..n]).into_owned();
            to.lock().unwrap().push_str(&s);
        }
    });
    // It has its answer: the status shows the holder before that, while the connection of `with` is still one of the 64.
    let granted = || said.lock().unwrap().contains("for this job");
    assert!(wait_for(20, granted), "no lease");
    // A daemon with every connection taken cannot renew it for a moment: that is not the end of the lease.
    let sock = r.state().join("ctl.sock");
    let full: Vec<_> = (0..64)
        .map(|_| std::os::unix::net::UnixStream::connect(&sock).unwrap())
        .collect();
    assert_eq!(code(&r.run(&["device"])), 5, "it is full");
    let again = || said.lock().unwrap().contains("trying again");
    assert!(wait_for(20, again), "no renewal was refused");
    assert!(w.try_wait().unwrap().is_none(), "the command runs on");
    drop(full);
    assert!(wait_for(20, || code(&r.run(&["device"])) == 0));
    assert_eq!(code(&r.run(&["device", "forget", "a"])), 0);
    assert!(r.phone("a").is_none());
    r.names.clear();
    assert!(
        wait_for(30, || w.try_wait().unwrap().is_some()),
        "the command was not stopped"
    );
    reader.join().unwrap();
    let err = said.lock().unwrap().clone();
    assert_eq!(w.wait().unwrap().code(), Some(5), "{err}");
    assert!(err.contains("the lease ended"), "{err}");
    assert!(
        !err.contains("was not released"),
        "a lease that is gone needs no release: {err}"
    );
}

#[test]
fn a_refused_start_waits_for_a_person_tells_the_hook_and_is_not_retried_in_a_loop() {
    let mut r = Rig::new("refuse");
    let ua = udid('2', 'A');
    let wda = Wda::start(false);
    r.plug(&[&ua]);
    r.flag("refuse", true);
    let hook = "{ echo \"words: $*\"; cat; } >> \"$FAKE_DEV/notices\"";
    r.start_daemon(&["/bin/sh", "-c", hook, "hook", "--json"]);
    r.enroll(&ua, "a", wda.port, &["--passcode"]);
    r.wait_rung("a", "refused");
    assert!(
        wait_for(10, || r.file("notices").contains("\"rung\":\"refused\"")),
        "{}",
        r.daemon_log()
    );
    assert!(
        r.file("notices").contains("\"device\":\"a\"") && r.file("notices").contains("passcode")
    );
    assert!(
        r.file("notices").contains("words: --json\n"),
        "every word after --notify is the hook's: {}",
        r.file("notices")
    );

    // A wda lease is answered at once with "not now" and the words for a person; the runner is not started again.
    let t = Instant::now();
    let o = r.run(&["device", "lease", "a", "--mode", "wda", "--wait", "30s"]);
    assert_eq!(code(&o), 5, "{}", text(&o));
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "a dead phone is answered at once"
    );
    assert!(text(&o).contains("passcode"), "{}", text(&o));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(r.starts(), 1, "a refused start is not retried in a loop");

    // The person types the passcode, the owner runs `up`: ready, and the hook hears about it.
    r.flag("refuse", false);
    wda.up.store(true, Ordering::SeqCst);
    assert_eq!(code(&r.run(&["device", "up", "a"])), 0);
    r.wait_rung("a", "ready");
    assert_eq!(r.starts(), 2);
    assert!(
        wait_for(10, || r.file("notices").contains("\"rung\":\"ready\"")),
        "{}",
        r.file("notices")
    );
}

#[test]
fn a_locked_phone_is_said_so_a_loss_is_one_line_and_a_passcode_phone_is_never_captured() {
    let mut r = Rig::new("lock");
    let ua = udid('7', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&["/bin/sh", "-c", "cat >> \"$FAKE_DEV/notices\""]);
    r.enroll(&ua, "a", wda.port, &["--passcode"]);
    r.wait_rung("a", "ready");
    for sel in ["a", "any"] {
        let o = r.run(&["device", "lease", sel, "--mode", "capture"]);
        assert_eq!(code(&o), 4, "{}", text(&o));
    }
    r.lease("a");

    // The phone locks, SpringBoard leaves a report, and the runner dies.
    std::fs::write(
        r.root.join("f/crashes"),
        "/SpringBoard-1.ips\n/Other-1.ips\n",
    )
    .unwrap();
    r.flag("locked", true);
    wda.up.store(false, Ordering::SeqCst);
    let pid = r.runner_pid("a").to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    r.wait_rung("a", "locked");
    let log = r.daemon_log();
    let line = log
        .lines()
        .find(|l| l.contains("lost the runner"))
        .unwrap_or_default();
    for part in [
        "(wda)",
        "locked (DVT refused)",
        "no reboot",
        "new crash files: SpringBoard-1.ips",
    ] {
        assert!(line.contains(part), "{part}: {log}");
    }
    assert!(
        wait_for(20, || r.file("notices").contains("\"rung\":\"locked\"")),
        "{}",
        r.daemon_log()
    );
    assert!(
        r.file("notices").contains("Unlock a"),
        "{}",
        r.file("notices")
    );
}

#[test]
fn two_phones_are_two_leases_a_dead_one_does_not_block_and_an_unplugged_one_comes_back() {
    let mut r = Rig::new("two");
    let (ua, ub, uc) = (udid('3', 'A'), udid('3', 'B'), udid('3', 'C'));
    let (wa, wb) = (Wda::start(true), Wda::start(true));
    r.plug(&[&ua, &ub, &uc]);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wa.port, &[]);
    r.enroll(&ub, "b", wb.port, &["--tag", "spare"]);
    r.wait_rung("a", "ready");
    r.wait_rung("b", "ready");
    let unenrolled = r
        .data()
        .field("unenrolled")
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        unenrolled.len(),
        1,
        "the third phone on USB is listed by UDID and nothing else"
    );
    assert_eq!(unenrolled[0].as_str(), Some(uc.as_str()));

    let (t1, d1) = r.lease("any");
    let (t2, d2) = r.lease("any");
    assert_ne!(d1, d2, "two phones, two holders");
    let o = r.run(&["device", "lease", "any", "--mode", "wda", "--wait", "1s"]);
    assert_eq!(code(&o), 5, "the third waiter gets nothing: {}", text(&o));
    // The text list names the holder and has the same rows as the JSON.
    let list = text(&r.run(&["device"]));
    assert!(list.contains("held by"), "{list}");
    for t in [t1, t2] {
        assert_eq!(code(&r.run(&["device", "release", &t])), 0);
    }

    // b is stopped, then unplugged: `up` finds the ladder's first failed rung. a still serves a lease for `any`.
    assert_eq!(code(&r.run(&["device", "down", "b", "--force"])), 0);
    r.plug(&[&ua, &uc]);
    assert_eq!(code(&r.run(&["device", "up", "b"])), 0);
    assert_eq!(r.rung("b"), "unplugged");
    let o = r.run(&["device", "lease", "b", "--mode", "wda", "--wait", "30s"]);
    assert_eq!(code(&o), 5, "{}", text(&o));
    assert!(text(&o).contains("Plug b into this Mac"), "{}", text(&o));
    let (t, d) = r.lease("any");
    assert_eq!(d, "a");
    assert_eq!(code(&r.run(&["device", "release", &t])), 0);

    // Plugged in again, it starts by itself and is ready.
    r.plug(&[&ua, &ub, &uc]);
    r.wait_rung("b", "ready");
}

#[test]
fn a_personal_phone_is_lent_by_its_owner_and_given_back_as_it_was() {
    let mut r = Rig::new("mine");
    let ua = udid('5', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&["/bin/sh", "-c", "cat >> \"$FAKE_DEV/notices\""]);
    r.enroll(
        &ua,
        "me",
        wda.port,
        &["--personal", "--home", HOME, "--apps", "ai.example.app"],
    );
    // Not lent: nothing touches the phone, and no lease waits for it.
    let refused = |mode: &str, sel: &str, want: i32| {
        let o = r.run(&["device", "lease", sel, "--mode", mode, "--wait", "20s"]);
        assert_eq!(code(&o), want, "{mode} {sel}: {}", text(&o));
        text(&o)
    };
    assert!(refused("wda", "me", 5).contains("device lend me"));
    refused("bench", "me", 5);
    refused("wda", "any", 5);
    for up in [
        ["device", "up", "me"].as_slice(),
        &["device", "down", "me", "--force"],
    ] {
        assert_eq!(code(&r.run(up)), 64);
    }
    assert_eq!(r.file("calls"), "", "no tool ran against the phone");
    assert_eq!(r.session("me"), ("off".into(), "".into()));
    assert_eq!(
        code(&r.run(&["device", "reclaim", "me"])),
        0,
        "nothing to end"
    );

    // Start: one runner, the home app in front. A second lend changes nothing.
    let changed = |o: &Output| text(o).contains("\"changed\":true");
    let o = r.run(&["device", "lend", "me", "--json"]);
    assert!(code(&o) == 0 && changed(&o), "{}", text(&o));
    r.wait_session("me", "lent", "");
    let o = r.run(&["device", "lend", "me", "--json"]);
    assert!(code(&o) == 0 && !changed(&o), "{}", text(&o));
    assert_eq!(r.starts(), 1);
    assert_eq!(wda.screen().front, HOME);
    assert_eq!(wda.screen().autolock, "30 seconds", "lazy: no lease yet");
    refused("wda", "any", 5);
    refused("capture", "me", 4);
    assert_eq!(code(&r.run(&["device", "forget", "me"])), 5, "it is lent");

    // The first lease sets Never, with the owner's value on disk. The daemon may die here: the next one knows it.
    let o = r.run(&["device", "lease", "me", "--mode", "wda", "--json"]);
    assert_eq!(code(&o), 0, "{}\n{}", text(&o), r.daemon_log());
    let g = json::parse(text(&o).trim()).unwrap();
    let g = g.field("data").unwrap().clone();
    assert_eq!(g.get("personal").and_then(Value::as_bool), Some(true));
    assert_eq!(
        json::to_string(g.get("apps").unwrap()),
        "[\"ai.example.app\"]"
    );
    let saved = || std::fs::read_to_string(r.state().join("me/personal.json")).unwrap();
    assert_eq!(wda.screen().autolock, "Never");
    assert_eq!(wda.screen().front, HOME, "Settings is not left in front");
    assert!(saved().contains("30 seconds"));
    let pid = r.runner_pid("me");
    r.stop_daemon();
    r.start_daemon(&["/bin/sh", "-c", "cat >> \"$FAKE_DEV/notices\""]);
    r.wait_session("me", "lent", "");
    assert_eq!((r.starts(), r.runner_pid("me")), (1, pid), "adopted");

    // The fence: an app in it is fine, one outside ends the lease and not the session.
    wda.screen().front = "ai.example.app".into();
    std::thread::sleep(Duration::from_millis(1000));
    let held = || r.phone("me").unwrap().field("holder").is_some();
    assert!(held(), "{}", r.daemon_log());
    wda.screen().front = "com.example.bank".into();
    assert!(wait_for(20, || !held()), "{}", r.daemon_log());
    assert!(wait_for(20, || wda.screen().front == HOME));
    r.wait_session("me", "lent", "");

    // With no lease for a while the owner's value is back, and the phone is still lent.
    assert!(
        wait_for(20, || wda.screen().autolock == "30 seconds"),
        "{}",
        r.daemon_log()
    );
    r.wait_session("me", "lent", "");

    assert_eq!(wda.screen().shutdowns, 0);
    assert!(
        r.file("calls")
            .contains("--env USE_IP=127.0.0.1 --env MJPEG_SERVER_PORT=8100"),
        "neither port of WDA may listen on the network"
    );

    // Stop during a lease: the lease is over at once, the value is back, the runner is gone, and no notice goes out.
    r.lease("me");
    assert_eq!(wda.screen().autolock, "Never");
    let o = r.run(&["device", "reclaim", "me", "--json"]);
    assert!(text(&o).contains("\"state\":\"ending\""), "{}", text(&o));
    assert!(!held());
    r.wait_session("me", "ended", "reclaimed");
    assert_eq!(wda.screen().autolock, "30 seconds");
    assert_eq!(wda.screen().front, HOME);
    assert_eq!(wda.screen().shutdowns, 1);
    assert!(!alive(pid), "WDA must not drive a phone that is not lent");
    assert_eq!(r.file("notices"), "");
    assert_eq!(r.starts(), 1);
}

/// A runner from an older version leaves WDA open to the whole network. A phone with a passcode keeps it and says so,
/// a free one gets a new runner, and the owner's own phone never keeps it.
#[test]
fn a_runner_that_is_open_to_the_network_is_reported_replaced_or_ended() {
    let mut r = Rig::new("open");
    let (ua, ub, uc) = (udid('8', 'A'), udid('8', 'B'), udid('8', 'C'));
    let (wa, wb, wc) = (Wda::start(true), Wda::start(true), Wda::start(true));
    r.plug(&[&ua, &ub, &uc]);
    let old = |u: &str| {
        Command::new(r.root.join("bin/pymobiledevice3"))
            .args(["developer", "dvt", "xcuitest", RUNNER, "--udid", u])
            .env("FAKE_DEV", r.root.join("f"))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let (mut a, mut b, mut c) = (old(&ua), old(&ub), old(&uc));
    assert!(wait_for(10, || r.starts() == 3));
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wa.port, &["--passcode"]);
    r.enroll(&ub, "b", wb.port, &[]);
    r.enroll(&uc, "c", wc.port, &["--personal", "--home", HOME]);
    let open = |n: &str| {
        let p = r.phone(n).unwrap();
        p.get("network_open").and_then(Value::as_bool).unwrap()
    };
    assert!(
        wait_for(10, || c.try_wait().unwrap().is_some()),
        "a personal phone"
    );
    assert_eq!(r.rung("c"), "stopped");
    assert!(
        wait_for(10, || b.try_wait().unwrap().is_some()),
        "a free phone"
    );
    assert!(wait_for(20, || r.rung("b") == "ready" && !open("b")));
    assert_eq!(r.starts(), 4, "one new runner, for b");
    r.wait_rung("a", "ready");
    assert!(open("a") && r.runner_pid("a") == i64::from(a.id()));
    assert!(text(&r.run(&["device"])).contains("a: OPEN TO THE NETWORK"));
    let _ = a.kill();
    let _ = a.wait();
}

#[test]
fn down_right_after_an_adoption_leaves_the_phone_stopped() {
    let mut r = Rig::new("down");
    let ua = udid('9', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    // A runner that is alive already, as this version starts it: `enroll` adopts it and runs no step.
    let mut live = Command::new(r.root.join("bin/pymobiledevice3"))
        .args(["developer", "dvt", "xcuitest", RUNNER, "--udid", &ua])
        .args([
            "--env",
            "USE_IP=127.0.0.1",
            "--env",
            "MJPEG_SERVER_PORT=8100",
        ])
        .env("FAKE_DEV", r.root.join("f"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(10, || r.starts() == 1));
    // A tick so long that no step runs between `enroll` and `down`.
    r.timing = format!("{TIMING},tick=3000");
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &[]);
    assert_eq!(r.runner_pid("a"), i64::from(live.id()), "adopted");
    assert_eq!(code(&r.run(&["device", "down", "a", "--force"])), 0);
    assert!(wait_for(10, || live.try_wait().unwrap().is_some()));
    // Two ticks: nothing brings it back.
    std::thread::sleep(Duration::from_millis(6500));
    assert_eq!(r.rung("a"), "stopped", "{}", r.daemon_log());
    let adopted = r
        .phone("a")
        .unwrap()
        .get("adopted")
        .and_then(Value::as_bool);
    assert_eq!(adopted, Some(false), "no runner, so none is adopted");
    let o = r.run(&["device", "lease", "a", "--mode", "wda", "--wait", "1s"]);
    assert_eq!(code(&o), 5, "{}", text(&o));
}

#[test]
fn a_personal_session_ends_by_itself_and_tells_the_hook() {
    let mut r = Rig::new("mine2");
    let ua = udid('6', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&["/bin/sh", "-c", "cat >> \"$FAKE_DEV/notices\""]);
    r.enroll(&ua, "me", wda.port, &["--personal", "--home", HOME]);
    let lend = |r: &Rig| {
        assert_eq!(code(&r.run(&["device", "lend", "me"])), 0);
        r.wait_session("me", "lent", "");
    };
    let told = |r: &Rig, why: &str| {
        let line = || {
            let all = r.file("notices");
            let l = all
                .lines()
                .find(|l| l.contains(&format!("\"why\":\"{why}\"")));
            l.map(String::from)
        };
        assert!(
            wait_for(10, || line().is_some()),
            "{why}: {}",
            r.file("notices")
        );
        let l = line().unwrap();
        assert!(l.contains("\"personal\":true") && l.contains("\"device\":\"me\""));
        l
    };

    // A page that shows no checkmark: nothing is changed, and the lease is refused with the reason.
    lend(&r);
    wda.screen().blind = true;
    let o = r.run(&["device", "lease", "me", "--mode", "wda"]);
    assert_eq!(code(&o), 5, "{}", text(&o));
    assert!(
        text(&o).contains("Auto-Lock could not be set"),
        "{}",
        text(&o)
    );
    assert_eq!(wda.screen().autolock, "30 seconds");
    assert!(r.phone("me").unwrap().field("holder").is_none());
    wda.screen().blind = false;

    // Off power with a lease: the session ends, and the value is back.
    r.lease("me");
    wda.screen().battery = 1;
    r.wait_session("me", "ended", "off-power");
    assert_eq!(wda.screen().autolock, "30 seconds");
    assert!(told(&r, "off-power").contains("\"autolock_pending\":false"));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(r.starts(), 1, "nothing starts again without a lend");

    // The runner dies while the phone is on Never: the home app is opened without WDA, and the value waits.
    wda.screen().battery = 2;
    lend(&r);
    r.lease("me");
    let _ = Command::new("kill")
        .arg(r.runner_pid("me").to_string())
        .status();
    r.wait_session("me", "ended", "runner-died");
    assert!(r
        .file("calls")
        .contains(&format!("developer dvt launch {HOME}")));
    let l = told(&r, "runner-died");
    assert!(
        l.contains("\"autolock_pending\":true") && l.contains("30 seconds"),
        "{l}"
    );
    let o = r.run(&["device", "forget", "me"]);
    assert_eq!(code(&o), 5, "the record holds the value: {}", text(&o));
    // The next session puts it back at its start, but not over a newer choice of the owner. Then the owner opens
    // another app.
    assert_eq!(wda.screen().autolock, "Never");
    wda.screen().autolock = "1 minute".into();
    lend(&r);
    assert_eq!(wda.screen().autolock, "1 minute");
    let p = r.phone("me").unwrap();
    let pending = p.field("personal").unwrap().get("autolock_pending");
    assert_eq!(pending.and_then(Value::as_bool), Some(false));
    assert!(r.file("notices").lines().count() == 2);
    wda.screen().front = "com.example.mail".into();
    r.wait_session("me", "ended", "owner-using");
    assert_eq!(
        wda.screen().front,
        "com.example.mail",
        "the owner keeps the app"
    );
    told(&r, "owner-using");

    // A refused passcode, and a phone that leaves.
    r.flag("refuse", true);
    assert_eq!(code(&r.run(&["device", "lend", "me"])), 0);
    // The fake WDA answers without a runner, so only the runner's end counts here.
    r.wait_session("me", "ended", "refused");
    r.flag("refuse", false);
    lend(&r);
    r.plug(&[]);
    r.wait_session("me", "ended", "unplugged");
    told(&r, "unplugged");
    // `status` reads the session live, and the rung as the engine last published it, a moment later.
    assert!(wait_for(5, || r.rung("me") == "unplugged"));
}

/// The daemon stopped between a start and its record: the next one judges only what this session's start wrote.
#[test]
fn a_personal_start_that_lost_its_runner_reads_only_its_own_log() {
    let mut r = Rig::new("lost");
    let ua = udid('7', 'A');
    let wda = Wda::start(false);
    r.plug(&[&ua]);
    r.start_daemon(&[]);
    r.enroll(&ua, "me", wda.port, &["--personal", "--home", HOME]);
    r.stop_daemon();
    let dir = r.state().join("me");
    let old = "initializationForUITestingDidFailWithError: an earlier session\n";
    std::fs::write(dir.join("wda.log"), old).unwrap();
    let session = format!(
        r#"{{"v":1,"state":"starting","started":true,"log_offset":{}}}"#,
        old.len()
    );
    std::fs::write(dir.join("personal.json"), session).unwrap();
    r.start_daemon(&[]);
    r.wait_session("me", "ended", "runner-died");

    // A damaged list of phones is never written over: an enroll would leave only its own phone in it.
    r.stop_daemon();
    let list = r.state().join("devices.json");
    let good = std::fs::read(&list).unwrap();
    let damaged = &good[..good.len() / 2];
    std::fs::write(&list, damaged).unwrap();
    r.start_daemon(&[]);
    let ub = udid('7', 'B');
    let o = r.run(&["device", "enroll", &ub, "--name", "b", "--port", "18117"]);
    assert_ne!(code(&o), 0);
    assert!(
        text(&o).contains("devices.json is unreadable"),
        "{}",
        text(&o)
    );
    assert_eq!(std::fs::read(&list).unwrap(), damaged);
}

#[test]
fn a_started_runner_whose_wda_stays_silent_gets_a_new_forward() {
    let mut r = Rig::new("silent");
    let ua = udid('A', 'A');
    let wda = Wda::start(false);
    r.plug(&[&ua]);
    r.timing = format!("{TIMING},start_wait=500");
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &["--passcode"]);
    assert!(
        wait_for(15, || r.daemon_log().contains("restarted the forward")),
        "{}",
        r.daemon_log()
    );
    assert_eq!(r.starts(), 1, "a new runner would ask for the passcode");
    wda.up.store(true, Ordering::SeqCst);
    assert!(wait_for(15, || r.last_error("a").is_empty()));
    assert_eq!((r.rung("a"), r.starts()), ("ready".into(), 1));
    r.assert_loss_has_facts();
}

#[test]
fn an_enrolled_ipa_is_installed_after_the_owner_taps_trust() {
    let mut r = Rig::new("trust");
    let ua = udid('B', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.flag("no_runner", true);
    r.flag("unpaired", true);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &["--ipa", "/x/wda.ipa"]);
    r.wait_rung("a", "unpaired");
    r.flag("unpaired", false);
    assert!(
        wait_for(15, || r.rung("a") == "ready"),
        "{}",
        r.daemon_log()
    );
    assert!(r.file("calls").contains("apps install"));
}

#[test]
fn a_daemon_restart_during_a_lease_makes_no_new_wda_session() {
    let mut r = Rig::new("held");
    let ua = udid('C', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &[]);
    r.wait_rung("a", "ready");
    let (token, _) = r.lease("a");
    r.stop_daemon();
    // The job made a session of its own, so the daemon's is over.
    let rig = r.state().join("a/rig.json");
    let t = std::fs::read_to_string(&rig).unwrap();
    assert!(t.contains("\"S1\""), "{t}");
    std::fs::write(&rig, t.replace("\"S1\"", "\"S0\"")).unwrap();
    let before = wda.screen().sessions;
    r.start_daemon(&[]);
    r.wait_rung("a", "ready");
    assert_eq!(wda.screen().sessions, before, "the job keeps its session");
    assert_eq!(code(&r.run(&["device", "release", &token])), 0);
    r.lease("a");
    assert_eq!(wda.screen().sessions, before + 1, "the next grant has one");
    r.assert_loss_has_facts();
}

#[test]
fn a_failed_plug_check_is_shown_only_while_it_fails() {
    let mut r = Rig::new("usb");
    let (ua, ub) = (udid('D', 'A'), udid('D', 'B'));
    r.plug(&[]);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", 18118, &[]);
    r.enroll(&ub, "me", 18119, &["--personal", "--home", HOME]);
    r.wait_rung("a", "unplugged");
    r.wait_rung("me", "unplugged");
    r.flag("usb_fails", true);
    let shown = |n: &str| r.last_error(n).contains("idevice_id -l failed");
    assert!(wait_for(10, || shown("a") && shown("me")));
    r.flag("usb_fails", false);
    assert!(
        wait_for(10, || !shown("a") && !shown("me")),
        "a: {}, me: {}",
        r.last_error("a"),
        r.last_error("me")
    );
}

/// A ready test phone whose WDA takes 3 s to say that its session is live.
fn slow_rig(tag: &str, test: char) -> (Rig, Wda) {
    let mut r = Rig::new(tag);
    let ua = udid(test, 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &[]);
    r.wait_rung("a", "ready");
    wda.screen().slow_ms = 3000;
    (r, wda)
}

#[test]
fn a_client_that_leaves_while_the_session_is_made_gives_the_phone_back() {
    let (r, _wda) = slow_rig("left", 'E');
    let mut c = r
        .cmd(&["device", "lease", "a", "--mode", "wda"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(10, || r.lease_left_s("a").is_some()));
    c.kill().unwrap();
    c.wait().unwrap();
    assert!(
        wait_for(10, || r.lease_left_s("a").is_none()),
        "{}",
        r.daemon_log()
    );
}

#[test]
fn the_ttl_of_a_lease_starts_when_its_client_gets_it() {
    let (r, _wda) = slow_rig("ttl", 'F');
    let c = r
        .cmd(&[
            "device", "lease", "a", "--mode", "wda", "--ttl", "30s", "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(10, || r.lease_left_s("a").is_some()));
    let during = r.lease_left_s("a").unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(code(&o), 0, "{}", r.daemon_log());
    let g = json::parse(text(&o).trim()).unwrap();
    let left = left_s(g.field("data").unwrap());
    assert!((28..=30).contains(&left), "{left} s at the grant");
    assert!(during > 60, "{during} s while the session was made");
}

#[test]
fn a_short_lease_on_a_personal_phone_lasts_through_its_preparation() {
    let mut r = Rig::new("prep");
    let ua = udid('4', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&[]);
    r.enroll(&ua, "me", wda.port, &["--personal", "--home", HOME]);
    assert_eq!(code(&r.run(&["device", "lend", "me"])), 0);
    r.wait_session("me", "lent", "");
    wda.screen().slow_ms = 2000;
    let c = r
        .cmd(&[
            "device", "lease", "me", "--mode", "wda", "--ttl", "30s", "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(10, || r.lease_left_s("me").is_some()));
    let during = r.lease_left_s("me").unwrap();
    let o = c.wait_with_output().unwrap();
    wda.screen().slow_ms = 0;
    assert_eq!(code(&o), 0, "{}", r.daemon_log());
    assert!(during > 60, "{during} s while the phone was prepared");
    let left = r.lease_left_s("me").unwrap();
    assert!((25..=30).contains(&left), "{left} s after the grant");
}

#[test]
fn a_run_with_a_damaged_list_of_phones_keeps_the_leases() {
    let mut r = Rig::new("keep");
    let ua = udid('0', 'A');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &[]);
    r.wait_rung("a", "ready");
    let (token, _) = r.lease("a");
    r.stop_daemon();
    let list = r.state().join("devices.json");
    let good = std::fs::read(&list).unwrap();
    std::fs::write(&list, &good[..good.len() / 2]).unwrap();
    r.start_daemon(&[]);
    r.stop_daemon();
    std::fs::write(&list, good).unwrap();
    r.start_daemon(&[]);
    let o = r.run(&["device", "renew", &token]);
    assert_eq!(code(&o), 0, "{}", text(&o));
}

#[test]
fn the_logs_of_a_ready_phone_have_a_cap_and_its_runner_is_still_read() {
    let mut r = Rig::new("logs");
    let ua = udid('1', 'B');
    let wda = Wda::start(true);
    r.plug(&[&ua]);
    r.start_daemon(&[]);
    r.enroll(&ua, "a", wda.port, &[]);
    r.wait_rung("a", "ready");
    // The second start begins later in the log.
    assert_eq!(code(&r.run(&["device", "down", "a", "--force"])), 0);
    assert_eq!(code(&r.run(&["device", "up", "a"])), 0);
    r.wait_rung("a", "ready");
    let dir = r.state().join("a");
    let open = |f: &str| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(f))
            .unwrap()
    };
    let size = |f: &str| std::fs::metadata(dir.join(f)).map_or(0, |m| m.len());
    let over = bold_proto::logcap::CAP_BYTES + 1;
    for f in ["wda.log", "iproxy.log"] {
        open(f).set_len(over).unwrap();
        assert!(wait_for(10, || size(f) < 1024), "{f}: {}", size(f));
        assert_eq!(size(&format!("{f}.1")), over);
    }
    open("wda.log").write_all(b"Device not found\n").unwrap();
    let pid = r.runner_pid("a").to_string();
    let _ = Command::new("kill").arg(pid).status();
    assert!(
        wait_for(10, || r.daemon_log().contains("a: ready -> unplugged")),
        "{}",
        r.daemon_log()
    );
}

#[test]
fn the_contract_exit_codes_and_the_owner_only_commands() {
    let r = Rig::new("contract");
    let ua = udid('4', 'A');
    // No daemon: 6, and `with` runs nothing.
    assert_eq!(code(&r.run(&["device"])), 6);
    assert_eq!(
        code(&r.run(&["device", "lease", "any", "--mode", "wda"])),
        6
    );
    let mark = r.root.join("ran");
    let o = r.run(&[
        "device",
        "with",
        "any",
        "--mode",
        "wda",
        "--",
        "touch",
        &mark.display().to_string(),
    ]);
    assert_eq!(code(&o), 6, "{}", text(&o));
    assert!(!mark.exists(), "the command did not run");
    // Usage.
    assert_eq!(
        code(&r.run(&["device", "lease", "any"])),
        64,
        "a mode is needed"
    );
    assert_eq!(
        code(&r.run(&["device", "lease", "--mode", "wda"])),
        64,
        "a selector is needed"
    );
    assert_eq!(
        code(&r.run(&["device", "lease", "any", "--mode", "wda", "--ttl", "soon"])),
        64
    );
    assert_eq!(code(&r.run(&["device", "up"])), 64);
    // Only `with` takes a command: the others refuse one instead of leaving it out.
    for words in [
        ["lease", "any", "--mode", "wda", "--", "true"].as_slice(),
        &["renew", "T", "--", "true"],
        &["up", "a", "--", "true"],
    ] {
        let o = r.run(&[["device"].as_slice(), words].concat());
        assert_eq!(code(&o), 64, "{words:?}: {}", text(&o));
    }
    // An agent may not enroll or forget; `down` needs --force.
    for args in [
        vec!["device", "enroll", &ua, "--name", "a"],
        vec!["device", "forget", "a"],
        vec!["device", "lend", "a"],
        vec!["device", "reclaim", "a"],
    ] {
        let o = r.cmd(&args).env("BOLD_CALLER", "mcp").output().unwrap();
        assert_eq!(code(&o), 4, "{}", text(&o));
    }
    assert_eq!(code(&r.run(&["device", "down", "a"])), 4);
    // A personal phone needs its home app, and only a personal phone has one.
    for more in [
        ["--personal", "--port", "18110"],
        ["--home", HOME, "--passcode"],
    ] {
        let args = [["device", "enroll", &ua, "--name", "a"].as_slice(), &more].concat();
        assert_eq!(code(&r.run(&args)), 64);
    }
}
