//! Printers that do not panic. `println!` and `eprintln!` panic when the reader has gone (`bold status | grep -q`
//! closes the pipe after the first match, and the next write fails with EPIPE; Rust ignores SIGPIPE).
//!
//! - `outln!` and `errln!` are for the command-line printers: on a broken pipe the process exits quietly with
//!   141 (128 + SIGPIPE, the shell's own code for it).
//! - `log` and `logeln!` are for the daemon's log lines and the service wrappers: a failed write is dropped and
//!   the process goes on (a log that cannot be written must not stop a supervisor).

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};

/// What a failed write does: exit quietly on a broken pipe (a command-line printer), or nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OnPipe {
    Exit,
    Ignore,
}

/// The exit code of a process whose reader went away: 128 + SIGPIPE.
pub const EXIT_PIPE: i32 = 141;

/// Should this failed write end the process? Pure, so a test can check it.
pub fn ends_process(e: &io::Error, on: OnPipe) -> bool {
    on == OnPipe::Exit && e.kind() == ErrorKind::BrokenPipe
}

fn finish(r: io::Result<()>, on: OnPipe) {
    if let Err(e) = r {
        if ends_process(&e, on) {
            std::process::exit(EXIT_PIPE);
        }
    }
}

pub fn out(a: Arguments<'_>, on: OnPipe) {
    let mut o = io::stdout().lock();
    finish(o.write_fmt(a).and_then(|()| o.write_all(b"\n")), on);
}

pub fn err(a: Arguments<'_>, on: OnPipe) {
    let mut o = io::stderr().lock();
    finish(o.write_fmt(a).and_then(|()| o.write_all(b"\n")), on);
}

/// `2025-11-03T20:00:00.123Z` from wall ms.
pub fn iso(ms: f64) -> String {
    bold_proto::time::fmt_ts(ms.floor() as i64)
}

/// One line of the daemon's log.
pub fn log(msg: &str) {
    out(format_args!("{} bold-sup[{}] {msg}", iso(crate::sys::now_ms()), std::process::id()), OnPipe::Ignore);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_pipe_ends_a_cli_printer_and_nothing_else_does() {
        let pipe = io::Error::from(ErrorKind::BrokenPipe);
        let other = io::Error::from(ErrorKind::PermissionDenied);
        assert!(ends_process(&pipe, OnPipe::Exit));
        assert!(!ends_process(&pipe, OnPipe::Ignore), "a log write never stops the daemon");
        assert!(!ends_process(&other, OnPipe::Exit));
    }

    #[test]
    fn iso_format() {
        assert_eq!(iso(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_762_200_000_123.0), "2025-11-03T20:00:00.123Z");
    }
}
