//! `bold-guestlink` (docs/parts/guestlink.md):
//!
//!   bold-guestlink daemon --state D --hint F [--test-unix SOCK] [--shutdown-cmd P]
//!   bold-guestlink send SOCKET HINT-FILE
//!
//! `daemon` is what the guest's LaunchDaemon starts: it listens on vsock port 7484 and serves only the host (CID 2).
//! `D` is the guest lifeboat's state folder and `F` the hint file its rules name (`"host": {"path": "F"}`). With
//! `--test-unix SOCK` it listens on a Unix socket instead (tests); `--shutdown-cmd P` runs `P` in place of
//! `/sbin/shutdown -h +0`. `send` is the host side: it sends the hint in HINT-FILE to a Unix socket (tart makes one
//! per vsock port, `vsock-7484.sock`), and prints the guest's report. Exit 0: a report came back. Exit 3: the guest
//! closed with no report. Exit 1: an error.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use bold_guestlink::link::{self, Accepted, Listener};
use bold_guestlink::serve::{Config, Server, Shutdown};
use bold_proto::guestlink::{GuestReport, HostHint, HINT_MAX, REPORT_MAX};
use bold_proto::time::now_s;
use bold_proto::{logeln, outln};
use std::path::PathBuf;

const USAGE: &str = "usage: bold-guestlink daemon --state D --hint F [--test-unix SOCK] [--shutdown-cmd P] | send SOCKET HINT-FILE";

fn daemon(args: &[String]) -> i32 {
    let (mut state, mut hint, mut unix, mut cmd) = (None, None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next().map(PathBuf::from);
        match a.as_str() {
            "--state" => state = v,
            "--hint" => hint = v,
            "--test-unix" => unix = v,
            "--shutdown-cmd" => cmd = v,
            _ => {
                logeln!("{USAGE}");
                return 64;
            }
        }
    }
    let (Some(state), Some(hint)) = (state, hint) else {
        logeln!("{USAGE}");
        return 64;
    };
    let listener = match &unix {
        Some(p) => link::listen_unix(p),
        None => link::listen_vsock(),
    };
    let listener: Listener = match listener {
        Ok(l) => l,
        Err(e) => {
            logeln!("bold-guestlink: {e}");
            return 1;
        }
    };
    let mut server = Server::new(Config {
        state,
        hint,
        owner: bold_sys::euid(),
        shutdown: cmd.map_or(Shutdown::System, Shutdown::Command),
    });
    logeln!(
        "bold-guestlink: listening on {} as uid {}",
        unix.as_ref()
            .map_or("vsock port 7484".to_string(), |p| p.display().to_string()),
        server.cfg.owner
    );
    loop {
        let mut conn = match listener.accept() {
            Ok(Accepted::Serve(f)) => f,
            Ok(Accepted::Refused(why)) => {
                logeln!("bold-guestlink: refused a peer: {why}");
                continue;
            }
            Err(e) => {
                logeln!("bold-guestlink: {e}");
                // A failing accept must not spin.
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        let line = match link::read_line(&mut conn, HINT_MAX) {
            Ok(l) => l,
            Err(e) => {
                logeln!("bold-guestlink: no hint: {e}");
                continue;
            }
        };
        let out = match server.exchange(&line, now_s()) {
            Ok(o) => o,
            Err(e) => {
                logeln!("bold-guestlink: refused a hint: {e}");
                continue;
            }
        };
        for n in &out.notes {
            logeln!("bold-guestlink: {n}");
        }
        if let Some(a) = &out.answer {
            if let Err(e) = link::write_line(&mut conn, a) {
                logeln!("bold-guestlink: answer not written: {e}");
            }
        }
        drop(conn);
        logeln!(
            "bold-guestlink: exchange done: answer {}, shutdown {}",
            if out.answer.is_some() { "sent" } else { "none" },
            if out.shutdown { "started" } else { "no" }
        );
        if out.shutdown {
            if let Err(e) = server.run_shutdown() {
                logeln!("bold-guestlink: {e}");
            }
        }
    }
}

fn send(args: &[String]) -> i32 {
    let [socket, hint_file] = args else {
        logeln!("{USAGE}");
        return 64;
    };
    let text = match std::fs::read_to_string(hint_file) {
        Ok(t) => t,
        Err(e) => {
            logeln!("bold-guestlink: {hint_file}: {e}");
            return 1;
        }
    };
    let hint = match HostHint::parse(&text) {
        Ok(h) => h,
        Err(e) => {
            logeln!("bold-guestlink: {hint_file}: {e}");
            return 1;
        }
    };
    match link::exchange(std::path::Path::new(socket), &hint.render(), REPORT_MAX) {
        Ok(Some(answer)) => match GuestReport::parse(&answer) {
            Ok(r) => match r.render() {
                Ok(line) => {
                    outln!("{line}");
                    0
                }
                Err(e) => {
                    logeln!("bold-guestlink: {e}");
                    1
                }
            },
            Err(e) => {
                logeln!("bold-guestlink: the guest's answer is refused: {e}");
                1
            }
        },
        Ok(None) => {
            logeln!("bold-guestlink: the guest closed with no report");
            3
        }
        Err(e) => {
            logeln!("bold-guestlink: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("daemon") => daemon(args.get(1..).unwrap_or_default()),
        Some("send") => send(args.get(1..).unwrap_or_default()),
        _ => {
            logeln!("{USAGE}");
            64
        }
    };
    std::process::exit(code);
}
