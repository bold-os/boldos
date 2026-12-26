//! What the commands that run one job and clean up after it share (`sim run`, `browser run`): where their records
//! live, the locked record of a run, the command with its time limit, and the age in a list.

use crate::child;
use bold_proto::json::{self, Value};
use nix::sys::signal::Signal;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// The command did not end in time (`bold_proto::exit::JOB_TIMEOUT`, GNU timeout's code).
pub const EXIT_TIMEOUT: i32 = bold_proto::exit::JOB_TIMEOUT;

/// The record folder: the env var `test_env` (tests), else `under_home` in `$HOME`.
pub fn record_dir(test_env: &str, under_home: &str) -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os(test_env).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    match std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        Some(h) => Ok(Path::new(&h).join(under_home)),
        None => Err("HOME is not set: the records live under it".to_string()),
    }
}

/// Write a record file and hold its lock for the life of this process (`bold_proto::sim::running` reads it). Mode
/// 0600, never over another file.
pub fn write_record(path: &Path, record: &Value) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot write the record {}: {e}", path.display()))?;
    f.try_lock()
        .map_err(|e| format!("cannot lock the record {}: {e}", path.display()))?;
    f.write_all(json::to_string(record).as_bytes())
        .map_err(|e| format!("cannot write the record {}: {e}", path.display()))?;
    Ok(f)
}

/// Run a job's command in its own process group (`child.rs`) with `env` set (None: removed), and stop it after
/// `timeout_s`. The command's exit code, or that of the stop. A stop that came before the command started skips it.
pub fn run_command(
    argv: &[String],
    env: &[(&str, Option<&str>)],
    timeout_s: u64,
    stops: &Receiver<Signal>,
    err: &mut dyn Write,
) -> i32 {
    if let Ok(sg) = stops.try_recv() {
        return bold_proto::exit::SIGNAL_BASE + sg as i32;
    }
    let me = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(
                err,
                "boldos: cannot find the boldos binary ({e}); the command did not run"
            );
            return bold_proto::ExitCode::Internal.code();
        }
    };
    let mut command = child::through_exec(&me, argv);
    for (name, value) in env {
        match value {
            Some(v) => command.env(name, v),
            None => command.env_remove(name),
        };
    }
    let began = Instant::now();
    let ran = child::run_group(command, stops, &mut || {
        (began.elapsed() >= Duration::from_secs(timeout_s)).then(|| {
            let _ = writeln!(
                err,
                "boldos: the command ran past --timeout {timeout_s}s: stopping it"
            );
            EXIT_TIMEOUT
        })
    });
    ran.unwrap_or_else(|e| child::cannot_run(err, &argv[0], &e))
}

/// An age in a list: `12m`, `5h`, `3d`.
pub fn ago(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 2 * 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}
