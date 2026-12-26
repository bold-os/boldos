//! `boldos browser run` (`docs/parts/browser.md`) against a fake browser script. No real browser is started: the
//! fake lies where Playwright keeps its Chromium in a temp `HOME`, which comes before every installed browser, and
//! `BOLD_TEST_BROWSER_ROOT` moves `/Applications` into the temp dir too.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Writes its argv, its profile and the pids of its group (itself and one helper), then the port file as Chrome does.
const FAKE_BROWSER: &str = r#"#!/bin/sh
d="$FAKE_STATE"
printf '%s\n' "$@" > "$d/argv"
for a in "$@"; do case "$a" in --user-data-dir=*) p="${a#--user-data-dir=}" ;; esac; done
echo "$p" > "$d/profile"
sleep 30 &
echo "$$ $!" > "$d/pids"
[ -f "$d/no-port" ] || { printf '49152\n/devtools/browser/fake' > "$p/port.tmp" && mv "$p/port.tmp" "$p/DevToolsActivePort"; }
wait
"#;

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let root = std::env::temp_dir().join(format!("bbrowser-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join(
            "home/Library/Caches/ms-playwright/chromium-1/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS",
        );
        for d in [&bin, &root.join("tmp"), &root.join("state")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exe = bin.join("Google Chrome for Testing");
        std::fs::write(&exe, FAKE_BROWSER).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        Rig {
            root: root.canonicalize().unwrap(),
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::boldos_bin();
        c.args(args)
            .env("PATH", "/bin:/usr/bin")
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("FAKE_STATE", self.root.join("state"))
            .env("BOLD_TEST_BROWSER_DIR", self.root.join("records"))
            .env("BOLD_TEST_BROWSER_ROOT", self.root.join("system"));
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn read(&self, f: &str) -> String {
        std::fs::read_to_string(self.root.join("state").join(f)).unwrap_or_default()
    }

    fn wait_for(&self, f: &str) {
        let t = Instant::now();
        while self.read(f).is_empty() {
            assert!(t.elapsed() < Duration::from_secs(20), "no {f}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn entries(&self, d: &str) -> Vec<String> {
        std::fs::read_dir(self.root.join(d))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// The browser and its helper are gone, and so are the profile and the record.
    fn assert_nothing_left(&self) {
        let pids = self.read("pids");
        assert_eq!(pids.split_whitespace().count(), 2, "{pids}");
        for pid in pids.split_whitespace() {
            assert!(gone(pid), "pid {pid} still runs");
        }
        assert_eq!(self.entries("tmp"), Vec::<String>::new(), "profile left");
        assert_eq!(self.entries("records"), Vec::<String>::new(), "record left");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn alive(pid: &str) -> bool {
    Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Ended, within the moment launchd may take to collect an orphan.
fn gone(pid: &str) -> bool {
    let t = Instant::now();
    while alive(pid) {
        if t.elapsed() > Duration::from_secs(3) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

#[test]
fn a_run_has_its_own_browser_and_removes_everything() {
    let r = Rig::new("run");
    let o = r.run(&[
        "browser",
        "run",
        "--",
        "sh",
        "-c",
        "echo \"$BOLD_BROWSER_URL $BOLD_BROWSER_WS_URL\" > \"$FAKE_STATE/url\"; \
         ls -ld \"$(cat \"$FAKE_STATE/profile\")\" > \"$FAKE_STATE/ls\"; exit 3",
    ]);
    let said = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(3), "{said}");
    assert_eq!(
        r.read("url").trim(),
        "http://127.0.0.1:49152 ws://127.0.0.1:49152/devtools/browser/fake"
    );
    assert!(said.contains("Playwright's Chromium"), "{said}");
    // The fixed argv: a mock keychain, and a profile of this run that is never a browser's own folder.
    let argv = r.read("argv");
    let argv: Vec<&str> = argv.lines().collect();
    for flag in [
        "--headless=new",
        "--use-mock-keychain",
        "--password-store=basic",
        "--remote-debugging-address=127.0.0.1",
        "--remote-debugging-port=0",
    ] {
        assert!(argv.contains(&flag), "{flag} is not in {argv:?}");
    }
    let profiles: Vec<&str> = argv
        .iter()
        .filter_map(|a| a.strip_prefix("--user-data-dir="))
        .collect();
    assert_eq!(profiles.len(), 1, "{argv:?}");
    assert!(
        Path::new(profiles[0]).starts_with(r.root.join("tmp"))
            && !profiles[0].contains("Application Support"),
        "{profiles:?}"
    );
    assert!(r.read("ls").starts_with("drwx------"), "{}", r.read("ls"));
    r.assert_nothing_left();
}

#[test]
fn a_running_job_is_kept_by_clean_and_term_removes_everything() {
    let r = Rig::new("term");
    let child = r
        .cmd(&[
            "browser",
            "run",
            "--",
            "sh",
            "-c",
            "echo up > \"$FAKE_STATE/up\"; exec sleep 30",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    r.wait_for("up");
    let o = r.run(&["browser", "clean"]);
    let said = String::from_utf8_lossy(&o.stdout);
    assert!(
        said.contains("running") && said.contains("-> kept"),
        "{said}"
    );
    assert!(Path::new(r.read("profile").trim()).is_dir());
    let t = Instant::now();
    let k = Command::new("/bin/kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(k.success());
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(143));
    // TERM reached the browser too (it starts with the stop signals unblocked): no 10 s wait for KILL.
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    r.assert_nothing_left();
}

#[test]
fn a_browser_that_gives_no_port_runs_nothing_and_leaves_nothing() {
    let r = Rig::new("noport");
    std::fs::write(r.root.join("state/no-port"), "x").unwrap();
    let o = r.run(&[
        "browser",
        "run",
        "--timeout",
        "5s",
        "--",
        "sh",
        "-c",
        "echo ran > \"$FAKE_STATE/ran\"",
    ]);
    let said = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(70), "{said}");
    assert!(said.contains("no debugging port"), "{said}");
    assert_eq!(r.read("ran"), "");
    r.assert_nothing_left();
    // A flag or a profile of the caller's is refused, and no browser starts.
    std::fs::remove_file(r.root.join("state/argv")).unwrap();
    let o = r.run(&["browser", "run", "--user-data-dir=/x", "--", "true"]);
    assert_eq!(o.status.code(), Some(64));
    assert_eq!(r.read("argv"), "");
    // So is a management policy that would force another data folder over ours.
    let managed = r.root.join("system/Library/Managed Preferences");
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::write(
        managed.join("com.google.chrome.for.testing.plist"),
        "<plist><dict><key>UserDataDir</key><string>/x</string></dict></plist>",
    )
    .unwrap();
    let o = r.run(&["browser", "run", "--", "true"]);
    assert_eq!(o.status.code(), Some(4));
    assert_eq!(r.read("argv"), "");
}

#[test]
fn clean_removes_what_a_killed_run_left_and_only_what_its_record_proves() {
    let r = Rig::new("clean");
    let mut run = r
        .cmd(&[
            "browser",
            "run",
            "--",
            "sh",
            "-c",
            "echo up > \"$FAKE_STATE/up\"; exec sleep 3",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    r.wait_for("up");
    // SIGKILL to the boldos this test started: no cleanup runs. Its command ends by itself.
    run.kill().unwrap();
    run.wait().unwrap();
    let profile = PathBuf::from(r.read("profile").trim());
    let pids = r.read("pids");
    assert!(profile.is_dir() && pids.split_whitespace().all(alive));

    // Two made-up records. The first names a live process of this test with another start time, and its own folder.
    // The second names a folder that is not the one it recorded.
    let mut stranger = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let made_up = |name: &str, pid: u32, folder: Option<&str>| {
        let dir = r.root.join("tmp").join(name);
        std::fs::create_dir(&dir).unwrap();
        let m = std::fs::metadata(&dir).unwrap();
        let folder = folder.map_or(format!("{}:{}", m.dev(), m.ino()), str::to_string);
        let text = format!(
            r#"{{"v":1,"name":"{name}","profile":"{}","folder":"{folder}","pid":{pid},"start_us":1,"browser":"x","created":1,"command":"x"}}"#,
            dir.display()
        );
        std::fs::write(r.root.join(format!("records/{name}.json")), text).unwrap();
        dir
    };
    let reused = made_up("boldos-browser-1-1", stranger.id(), None);
    let other = made_up("boldos-browser-2-2", 0, Some("1:1"));

    let o = r.run(&["browser", "clean", "--dry-run"]);
    let said = String::from_utf8_lossy(&o.stdout);
    assert_eq!(said.matches("would delete").count(), 3, "{said}");
    assert!(profile.is_dir() && reused.is_dir());

    let o = r.run(&["browser", "clean"]);
    let said = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{said}");
    for pid in pids.split_whitespace() {
        assert!(gone(pid), "pid {pid} still runs\n{said}");
    }
    assert!(!profile.exists() && !reused.exists(), "{said}");
    assert!(
        matches!(stranger.try_wait(), Ok(None)),
        "a process the record does not prove was stopped\n{said}"
    );
    assert!(
        other.is_dir(),
        "a folder the record does not prove was deleted\n{said}"
    );
    assert_eq!(r.entries("records"), Vec::<String>::new(), "{said}");
    stranger.kill().unwrap();
    stranger.wait().unwrap();
}
