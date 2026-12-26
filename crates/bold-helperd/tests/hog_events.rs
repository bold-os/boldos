//! `energy.hog` (docs/parts/cpu.md, "Power hogs"): the guard thread of a real helperd in test mode says the open and the
//! close of a hog that the ledger's `hogs.json` holds, once each, also across a helperd restart.

use bold_helperd::{Config, Server};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn start(root: &Path) -> Server {
    let modules = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules");
    let mut cfg = Config::under(root, &modules);
    cfg.test_mode = true;
    cfg.guard_tick = Duration::from_millis(100);
    Server::start(cfg).unwrap().reconciled()
}

/// The `energy.hog` lines of helperd's event stream, oldest first: each helperd start has a file of its own, and each
/// line begins with its time.
fn said(root: &Path) -> Vec<String> {
    let mut lines: Vec<String> = std::fs::read_dir(root.join("state/events/helperd"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| {
            std::fs::read_to_string(e.path())
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("\"id\":\"energy.hog\""))
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .collect();
    lines.sort();
    lines
}

/// Wait up to 20 s for `n` lines, then a little longer to see that no more follow.
fn wait_for(root: &Path, n: usize) -> Vec<String> {
    let t = Instant::now();
    while said(root).len() < n && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    said(root)
}

#[test]
fn an_open_and_a_close_are_each_said_once_also_across_a_restart() {
    let root: PathBuf = std::env::temp_dir().join(format!("bhh{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("state")).unwrap();
    let hogs = root.join("var/boldos-root/cpu/hogs.json");
    std::fs::create_dir_all(hogs.parent().unwrap()).unwrap();
    let write = |open: &str| {
        let text = format!(r#"{{"v":1,"ts":1,"on":true,"note":null,"open":[{open}]}}"#);
        // Atomic, as the ledger writes it: a half-written file would not be read again.
        let tmp = hogs.with_extension("tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, &hogs).unwrap();
    };

    write(r#"{"app":"Spotify","start":10,"w_mean":2.4,"text":"Spotify has used 2.4 W for 3 h."}"#);
    let server = start(&root);
    let lines = wait_for(&root, 1);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("power hog noted: Spotify has used 2.4 W for 3 h.")
            && lines[0].contains("\"sev\":\"info\"")
            && lines[0].contains("\"state\":\"opened\""),
        "{lines:?}"
    );
    server.stop();

    // A new helperd reads the same open hog and says nothing.
    let server = start(&root);
    assert_eq!(wait_for(&root, 1).len(), 1);
    write("");
    let lines = wait_for(&root, 2);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[1].contains("power hog closed: Spotify") && lines[1].contains("\"state\":\"closed\""),
        "{lines:?}"
    );
    server.stop();
    let _ = std::fs::remove_dir_all(&root);
}
