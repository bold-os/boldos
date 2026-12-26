//! The slot files that helperd makes: a slot is a kernel lock on one file, and the holder's command keeps it.
//! `boldos slot run` and `boldos vm run` take one and hand it over here.

use crate::child;
use bold_proto::json::{self, Value};
use bold_proto::room;
use bold_proto::ExitCode;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The slot directory: `BOLD_TEST_SLOT_DIR` (tests), else helperd's.
pub fn dir() -> PathBuf {
    match std::env::var_os("BOLD_TEST_SLOT_DIR") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(room::SLOT_DIR),
    }
}

/// Take a slot: the open file with the exclusive lock, or None (taken, or no such file).
pub fn take(path: &Path) -> Option<File> {
    let f = OpenOptions::new().read(true).write(true).open(path).ok()?;
    f.try_lock().ok().map(|()| f)
}

/// The slot is held: write `info` (who holds it) into its file, hand the descriptor to the command, and become it.
/// `cmd` already tells the command which slot and descriptor it holds; `what` is the slot's name in a message.
pub fn become_holder(
    mut slot: File,
    what: &str,
    info: &Value,
    mut cmd: Command,
    err: &mut dyn Write,
) -> i32 {
    let _ = slot.set_len(0);
    let _ = slot.write_all(json::to_string(info).as_bytes());
    if let Err(e) = nix::fcntl::fcntl(
        &slot,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    ) {
        return child::fail(
            err,
            ExitCode::Internal,
            &format!("{what}: cannot pass the lock to the command ({e}); nothing ran"),
        );
    }
    let _ = err.flush();
    let e = cmd.exec();
    // exec returned: the command did not start. The lock goes with this process.
    child::cannot_run(err, &cmd.get_program().to_string_lossy(), &e)
}
