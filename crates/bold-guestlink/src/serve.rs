//! One exchange: check the hint line, write the hint file, build the report, decide on a shutdown.
//!
//! Rules:
//! - A hint line is at most `HINT_MAX` bytes and passes `HostHint::parse` (strict). Anything else: no file, no
//!   answer, an error for the log.
//! - A hint older than 60 s (`HostHint::stale`) is not written (the lifeboat would read it as no hint) and never
//!   starts a shutdown. A replayed old `request: shutdown` does nothing.
//! - `request: shutdown` with a fresh hint and a `seq` not used for a shutdown before: answer `started`, then the
//!   caller runs the shutdown after the answer is written. The same `seq` again: `refused`. Another request or none:
//!   `none`.
//! - The report is built from the lifeboat's own files. When they cannot be read (no lifeboat, a stale
//!   `status.json`) there is no answer: the host reads no report as "no information". A shutdown still runs.
//! - When the hint file cannot be written, the log says so; the answer and a shutdown go on.

use crate::report::{self, Env};
use crate::sample::Sampler;
use bold_proto::guestlink::{Ack, AckResult, GuestReport, HostHint, Request, HINT_MAX, REPORT_MAX};
use bold_proto::{fsx, guestlink};
use std::path::PathBuf;

/// How the shutdown runs.
#[derive(Clone, Debug)]
pub enum Shutdown {
    /// `/sbin/shutdown -h +0`.
    System,
    /// A program to run in its place, with no arguments (tests, `--shutdown-cmd`).
    Command(PathBuf),
}

pub struct Config {
    /// The lifeboat's state folder (`status.json`, `lifeboat.jsonl`).
    pub state: PathBuf,
    /// The hint file the lifeboat's `host.path` names.
    pub hint: PathBuf,
    /// The uid that must own the lifeboat's files: the daemon's own.
    pub owner: u32,
    pub shutdown: Shutdown,
}

/// What an exchange decided.
#[derive(Debug, PartialEq)]
pub struct Outcome {
    /// The line to answer, if a report could be built.
    pub answer: Option<String>,
    /// Run the shutdown after the answer is written.
    pub shutdown: bool,
    /// Notes for the log (why there is no answer, a refused shutdown).
    pub notes: Vec<String>,
}

pub struct Server {
    pub cfg: Config,
    sampler: Sampler,
    shutdown_seq: Option<u64>,
}

fn host_env(now_s: u64) -> Env {
    Env {
        now_s,
        load1: bold_sys::loadavg1().unwrap_or(0.0),
        ncpu: bold_sys::sysctl_int("hw.ncpu")
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .unwrap_or(1),
    }
}

impl Server {
    pub fn new(cfg: Config) -> Server {
        Server {
            cfg,
            sampler: Sampler::default(),
            shutdown_seq: None,
        }
    }

    /// Handle one hint line at `now_s` (Unix seconds, the guest clock). Err: the line is not a good hint (nothing
    /// was written, nothing is answered).
    pub fn exchange(&mut self, line: &[u8], now_s: u64) -> Result<Outcome, String> {
        if line.len() > HINT_MAX {
            return Err(format!("hint line is longer than {HINT_MAX} bytes"));
        }
        let text = std::str::from_utf8(line).map_err(|_| "hint line is not UTF-8".to_string())?;
        let hint = HostHint::parse(text)?;
        let mut notes = Vec::new();
        let fresh = !hint.stale(now_s);
        if fresh {
            let (p, text) = (&self.cfg.hint, format!("{}\n", hint.render()));
            // A full disk must not stop the shutdown below. The lifeboat reads the old hint until it is stale.
            if let Err(e) = fsx::write_atomic(p, text.as_bytes(), 0o644, true) {
                notes.push(format!("hint not written: {}: {e}", p.display()));
            }
        } else {
            notes.push(format!(
                "hint seq {} is older than {} s by its ts: not written, no shutdown",
                hint.seq,
                guestlink::STALE_SECS
            ));
        }
        let mut start_shutdown = false;
        let result = if hint.request == Request::Shutdown {
            if !fresh {
                AckResult::Refused
            } else if self.shutdown_seq == Some(hint.seq) {
                notes.push(format!("shutdown seq {} was already used", hint.seq));
                AckResult::Refused
            } else {
                self.shutdown_seq = Some(hint.seq);
                start_shutdown = true;
                AckResult::Started
            }
        } else {
            AckResult::None
        };
        let ack = Ack {
            seq: hint.seq,
            request: hint.request,
            result,
        };
        let answer = match self.report(&hint, ack, now_s) {
            Ok(r) => Some(r),
            Err(e) => {
                notes.push(format!("no report: {e}"));
                None
            }
        };
        Ok(Outcome {
            answer,
            shutdown: start_shutdown,
            notes,
        })
    }

    fn report(&mut self, hint: &HostHint, ack: Ack, now_s: u64) -> Result<String, String> {
        let status = report::read_status(&self.cfg.state, self.cfg.owner)?;
        let tail = report::read_log_tail(&self.cfg.state, self.cfg.owner)?;
        let top = self.sampler.top();
        let r: GuestReport =
            report::build(&status, &tail, top, host_env(now_s), hint.seq, Some(ack))?;
        let line = r.render()?;
        debug_assert!(line.len() <= REPORT_MAX);
        Ok(line)
    }

    /// Run the shutdown. Returns when the command has returned.
    pub fn run_shutdown(&self) -> Result<(), String> {
        let mut c = match &self.cfg.shutdown {
            Shutdown::System => {
                let mut c = std::process::Command::new("/sbin/shutdown");
                c.args(["-h", "+0"]);
                c
            }
            Shutdown::Command(p) => std::process::Command::new(p),
        };
        let st = c
            .stdin(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("shutdown: {e}"))?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("shutdown exited with {st}"))
        }
    }
}
