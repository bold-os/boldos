//! Run one module script: fixed argv, an empty environment plus `BOLD_STATE` and a fixed `PATH`, closed
//! stdin, a timeout, and capped output (`docs/parts/modules.md`, "Script contract"). The runner itself (the limit, the
//! output readers and their grace) is `bold_proto::exec`, shared with the supervisor and the CLI.

use std::ffi::OsStr;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub use bold_proto::exec::{Opts, Outcome, OUTPUT_CAP, STOPPED};

pub fn run(script: &Path, args: &[&str], state: &Path, timeout: Duration) -> Outcome {
    let mut cmd = Command::new(script);
    cmd.args(args)
        .env_clear()
        .env("BOLD_STATE", state)
        .env("PATH", PATH);
    run_command(cmd, timeout)
}

pub const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Run a prepared command with closed stdin, from `/`, with the same timeout and output caps. The caller
/// sets the argv, the environment and, for non-root work, the uid and gid.
pub fn run_command(cmd: Command, timeout: Duration) -> Outcome {
    run_with(cmd, timeout, Opts::default())
}

/// `run_command` with other output options (a larger cap, stderr dropped).
pub fn run_with(mut cmd: Command, timeout: Duration, opts: Opts) -> Outcome {
    cmd.current_dir("/");
    bold_proto::exec::run(cmd, timeout, opts)
}

/// Run a prepared command with a clean environment (the fixed `PATH`, then `env`) as `ids` = (uid, gid), the one
/// place the root helper drops to another uid (`registry::as_svc`, owner-run modules, the disk worker). `None`: as
/// this process (a root grant, or test mode, which never switches uid: the caller decides). std sets the gid, drops
/// every supplementary group (`setgroups(0)`), then sets the uid, in the child; no `pre_exec`, so no unsafe.
pub fn run_as<K: AsRef<OsStr>, V: AsRef<OsStr>>(
    cmd: Command,
    ids: Option<(u32, u32)>,
    env: impl IntoIterator<Item = (K, V)>,
    timeout: Duration,
) -> Outcome {
    run_as_with(cmd, ids, env, timeout, Opts::default())
}

/// `run_as` with other output options, or a `stop`.
pub fn run_as_with<K: AsRef<OsStr>, V: AsRef<OsStr>>(
    mut cmd: Command,
    ids: Option<(u32, u32)>,
    env: impl IntoIterator<Item = (K, V)>,
    timeout: Duration,
    opts: Opts,
) -> Outcome {
    cmd.env_clear().env("PATH", PATH).envs(env);
    if let Some((uid, gid)) = ids {
        cmd.gid(gid).uid(uid);
    }
    run_with(cmd, timeout, opts)
}
