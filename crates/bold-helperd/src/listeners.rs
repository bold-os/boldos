//! The TCP listeners of this Mac, read with `lsof`: for the exposure audit (`expose.rs`) and `ports` (`ports.rs`).

use crate::{exec, Config};
use std::time::Duration;

const LSOF_TIMEOUT: Duration = Duration::from_secs(20);

/// One process's listener, from `lsof -F pcLn`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub cmd: String,
    /// 0 when the `p` line is not a number.
    pub pid: i32,
    pub user: String,
    pub host: String,
    pub port: u16,
}

/// Parse `lsof -b -w -nP -iTCP -sTCP:LISTEN -F pcLn`: a `p` line starts a process, `c` and `L` name it, each `n`
/// line is one listener (`127.0.0.1:8480`, `*:80`, `[::1]:80`).
pub fn parse_lsof(text: &str) -> Vec<Listener> {
    let (mut cmd, mut user, mut pid) = (String::new(), String::new(), 0);
    let mut v = Vec::new();
    for line in text.lines() {
        let (tag, rest) = line.split_at(line.chars().next().map_or(0, char::len_utf8));
        match tag {
            "p" => {
                pid = rest.parse().unwrap_or(0);
                cmd.clear();
                user.clear();
            }
            "c" => cmd = rest.to_string(),
            "L" => user = rest.to_string(),
            "n" => {
                if let Some((host, port)) = rest.rsplit_once(':') {
                    if let Ok(port) = port.parse::<u16>() {
                        v.push(Listener {
                            cmd: cmd.clone(),
                            pid,
                            user: user.clone(),
                            host: host.to_string(),
                            port,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    v
}

pub fn is_loopback(host: &str) -> bool {
    host.starts_with("127.") || host == "[::1]" || host == "localhost"
}

/// Every TCP listener on this Mac. None: no `lsof` is configured (a test rig). Err: why the table could not be read whole.
pub(crate) fn listeners(cfg: &Config) -> Option<Result<Vec<Listener>, String>> {
    if cfg.lsof.as_os_str().is_empty() {
        return None;
    }
    // `-b`: no stat/lstat/readlink, so a hung network mount cannot hang verify (survival scenario 10); `-w`:
    // no warning for what `-b` skips. `-n -P`: no DNS or port-name lookups.
    let o = exec::run(
        &cfg.lsof,
        &["-b", "-w", "-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcLn"],
        &cfg.state,
        LSOF_TIMEOUT,
    );
    // lsof exits 1 when it finds nothing; only a failure to run, or a part of the list, is a problem.
    Some(if o.spawn_error.is_none() && !o.timed_out && !o.cut() {
        Ok(parse_lsof(&o.stdout))
    } else {
        Err(o.why())
    })
}
