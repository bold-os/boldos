//! A command that `boldos` runs or becomes: how it starts, how a stop reaches it, and what is said when it cannot
//! start. `sim run`, `browser run` (which starts its browser this way too) and `device with` run it in its own process
//! group; `slot run` and `vm run` become it.
//!
//! Signals: INT, TERM and HUP are blocked in the process that waits and read by one thread (`sigwait`, no handler).
//! std keeps a blocked mask in a child, so a command in a group starts through `boldos sim __exec`, which unblocks
//! them and becomes it (no unsafe pre_exec hook).

use bold_proto::ExitCode;
use nix::sys::signal::{killpg, SigSet, SigmaskHow, Signal};
use nix::unistd::Pid;
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// The hidden step that starts the command with INT, TERM and HUP unblocked.
pub const EXEC_WORD: &str = "__exec";
/// After TERM, the command's group has this long before KILL.
const GRACE: Duration = Duration::from_secs(10);

/// `boldos: <message>` on stderr, and the exit code to leave with.
pub fn fail(err: &mut dyn Write, code: ExitCode, m: &str) -> i32 {
    let _ = writeln!(err, "boldos: {m}");
    code.code()
}

/// The command name only: the last path part of argv[0], printable, at most 32 bytes. Never a path or an argument.
pub fn name_of(cmd: &str) -> String {
    let base = cmd.rsplit('/').next().unwrap_or(cmd);
    base.chars()
        .filter(|c| c.is_ascii_graphic())
        .take(32)
        .collect()
}

/// Say that `cmd` did not start. The exit code is the shell's: 127 when there is no such program, else 126.
pub fn cannot_run(err: &mut dyn Write, cmd: &str, e: &std::io::Error) -> i32 {
    let _ = writeln!(err, "boldos: cannot run {}: {e}", name_of(cmd));
    if e.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

fn stop_set() -> SigSet {
    let mut set = SigSet::empty();
    for sg in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        set.add(sg);
    }
    set
}

/// Block INT, TERM and HUP here and read them on one thread. None when the mask cannot be set.
pub fn catch_stops() -> Option<Receiver<Signal>> {
    let set = stop_set();
    nix::sys::signal::pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None).ok()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(sg) = set.wait() {
            if tx.send(sg).is_err() {
                break;
            }
        }
    });
    Some(rx)
}

/// The command that [`run_group`] starts: `me` (this binary) `sim __exec -- argv`. The caller adds the environment.
pub fn through_exec(me: &Path, argv: &[String]) -> Command {
    let mut c = Command::new(me);
    c.args(["sim", EXEC_WORD, "--"]).args(argv).process_group(0);
    c
}

/// `boldos sim __exec -- CMD...`: unblock the stop signals, then become CMD. None when the words are not that form.
pub fn exec_unblocked(words: &[String], err: &mut dyn Write) -> Option<i32> {
    let cmd = match words.split_first() {
        Some((dd, cmd)) if dd == "--" && !cmd.is_empty() => cmd,
        _ => return None,
    };
    if nix::sys::signal::pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&stop_set()), None).is_err()
    {
        return Some(fail(
            err,
            ExitCode::Internal,
            "cannot unblock the stop signals; the command did not run",
        ));
    }
    let e = Command::new(&cmd[0]).args(&cmd[1..]).exec();
    Some(cannot_run(err, &cmd[0], &e))
}

/// Run `cmd` (from [`through_exec`]) and wait for it. A first stop signal is passed to its group and a second one is
/// KILL. `tick` is asked about every 100 ms until a stop: an exit code from it stops the command with TERM. A stopped
/// command has `GRACE` before KILL. Nothing of the group outlives this call. The result is the code of the stop, else
/// the command's own, else 128 + n for its signal. Err: it did not start.
pub fn run_group(
    mut cmd: Command,
    stops: &Receiver<Signal>,
    tick: &mut dyn FnMut() -> Option<i32>,
) -> std::io::Result<i32> {
    let mut child = cmd.spawn()?;
    let pg = Pid::from_raw(child.id() as i32);
    let mut stopped: Option<(i32, Instant)> = None;
    let mut killed = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {}
            Err(_) => break None,
        }
        if let Ok(sg) = stops.try_recv() {
            if stopped.is_some() {
                let _ = killpg(pg, Signal::SIGKILL);
                killed = true;
            } else {
                let _ = killpg(pg, sg);
                stopped = Some((bold_proto::exit::SIGNAL_BASE + sg as i32, Instant::now()));
            }
        }
        if stopped.is_none() {
            if let Some(code) = tick() {
                let _ = killpg(pg, Signal::SIGTERM);
                stopped = Some((code, Instant::now()));
            }
        }
        if let Some((_, t)) = stopped {
            if !killed && t.elapsed() >= GRACE {
                let _ = killpg(pg, Signal::SIGKILL);
                killed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // What the command left in its group must not outlive it (the simulator, the lease).
    stop_group(pg, &mut || {});
    if let Some((code, _)) = stopped {
        return Ok(code);
    }
    Ok(status
        .and_then(|st| {
            st.code()
                .or_else(|| st.signal().map(|sg| bold_proto::exit::SIGNAL_BASE + sg))
        })
        .unwrap_or(ExitCode::Internal.code()))
}

/// Is any process left in the group?
fn group_alive(pg: Pid) -> bool {
    killpg(pg, None).is_ok()
}

/// TERM the group, then KILL it after the grace time. Only a group this process made, or one that a record proves it
/// made (`browser clean`). `reap` runs before each look: a caller whose own child leads the group waits for it there,
/// so that a leader that ended does not count.
pub fn stop_group(pg: Pid, reap: &mut dyn FnMut()) {
    reap();
    if !group_alive(pg) {
        return;
    }
    let _ = killpg(pg, Signal::SIGTERM);
    let t = Instant::now();
    while group_alive(pg) && t.elapsed() < GRACE {
        std::thread::sleep(Duration::from_millis(100));
        reap();
    }
    if group_alive(pg) {
        let _ = killpg(pg, Signal::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_holder_shows_only_its_command_name() {
        assert_eq!(name_of("/Users/x/.cargo/bin/cargo"), "cargo");
        assert_eq!(name_of("make"), "make");
        assert_eq!(name_of("/a/b c\u{1b}[31m"), "bc[31m");
    }
}
