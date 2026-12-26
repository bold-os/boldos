//! Printers that never panic. `println!` and `eprintln!` panic when the write fails: ENOSPC on the file launchd
//! opened for a daemon's stderr, or EPIPE on a closed pipe (Rust ignores SIGPIPE). In a daemon that kills the
//! thread that logged, and on 2026-12-11 it dropped every bold-web response with a status of 400 or more.
//!
//! - `logeln!` and `logln!` are for a daemon's log lines: a failed write is dropped and the work goes on.
//! - `outln!` is for a short command that prints a result (`bold-helperd --check-modules`, `bold-canary`): on a
//!   broken pipe the process exits with 141 (128 + SIGPIPE), on any other failed write it goes on.
//!
//! The daemon crates deny `clippy::print_stdout` and `clippy::print_stderr`, so a raw print cannot return
//! (`scripts/ci.sh` runs clippy with `-D warnings`). std only.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};

/// The exit code of a process whose reader went away: 128 + SIGPIPE.
pub const EXIT_PIPE: i32 = 141;

/// Write one line to `w`. The error is returned so a caller (or a test) can look at it.
pub fn write_line(w: &mut impl Write, a: Arguments<'_>) -> io::Result<()> {
    w.write_fmt(a)?;
    w.write_all(b"\n")
}

/// A log line to stderr. A failed write is dropped.
pub fn err(a: Arguments<'_>) {
    let _ = write_line(&mut io::stderr().lock(), a);
}

/// A log line to stdout. A failed write is dropped.
pub fn log_out(a: Arguments<'_>) {
    let _ = write_line(&mut io::stdout().lock(), a);
}

/// A result line to stdout. A broken pipe ends the process quietly; another failure is dropped.
pub fn out(a: Arguments<'_>) {
    if let Err(e) = write_line(&mut io::stdout().lock(), a) {
        if e.kind() == ErrorKind::BrokenPipe {
            std::process::exit(EXIT_PIPE);
        }
    }
}

/// A log line to stderr; never panics.
#[macro_export]
macro_rules! logeln { ($($a:tt)*) => { $crate::quiet::err(format_args!($($a)*)) } }
/// A log line to stdout; never panics.
#[macro_export]
macro_rules! logln { ($($a:tt)*) => { $crate::quiet::log_out(format_args!($($a)*)) } }
/// A result line to stdout; exits 141 on a broken pipe, never panics.
#[macro_export]
macro_rules! outln { ($($a:tt)*) => { $crate::quiet::out(format_args!($($a)*)) } }

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer that fails every write, as a full disk or a closed pipe does.
    struct Failing(ErrorKind);
    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_write_is_an_error_value_not_a_panic() {
        let r = write_line(&mut Failing(ErrorKind::BrokenPipe), format_args!("x {}", 1));
        assert_eq!(r.unwrap_err().kind(), ErrorKind::BrokenPipe);
        let mut ok = Vec::new();
        write_line(&mut ok, format_args!("a {}", 2)).unwrap();
        assert_eq!(ok, b"a 2\n");
    }
}
