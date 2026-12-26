//! `bold-web`: the dashboard daemon. Production runs it from the LaunchDaemon `co.boldos.web` as `_boldweb`.
//!
//!   bold-web [--port N] [--socket PATH] [--dir DIR] [--links DIR] [--host NAME]...
//!
//! It always binds 127.0.0.1. `--port 0` picks a free port and prints it (tests). `--host` adds an allowed Host
//! name (later the MagicDNS name). The defaults are the production paths.

use bold_web::{Config, Server};
use std::path::PathBuf;
use std::process::exit;

fn die(msg: &str) -> ! {
    bold_proto::logeln!("bold-web: {msg}");
    exit(64)
}

fn main() {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{flag} needs a value")))
        };
        match a.as_str() {
            "--port" => {
                cfg.port = value("--port")
                    .parse()
                    .unwrap_or_else(|_| die("--port needs a number"))
            }
            "--socket" => cfg.socket = PathBuf::from(value("--socket")),
            "--dir" => cfg.dir = PathBuf::from(value("--dir")),
            "--links" => cfg.links = PathBuf::from(value("--links")),
            "--host" => cfg.hosts.push(value("--host")),
            other => die(&format!("unknown argument '{other}'")),
        }
    }
    // launchd never rotates its stdout/stderr files: cap them now and every 10 minutes (the paths come from the plist).
    bold_proto::logcap::start(|m| bold_proto::logeln!("bold-web: {m}"));
    match Server::start(cfg) {
        Ok(s) => {
            bold_proto::logln!("bold-web: listening on 127.0.0.1:{}", s.port());
            s.wait();
        }
        Err(e) => {
            bold_proto::logeln!("bold-web: {e}");
            exit(70);
        }
    }
}
