//! Run a command with a time limit (std only). The one runner for the root helper's module scripts and tools
//! (`bold-helper-core` `exec`), the supervisor's bounded commands and the simulator calls.
//!
//! - stdin is closed; stdout and stderr are read on threads of their own, so a full pipe cannot hang the child.
//! - Each pipe keeps at most `Opts::cap` bytes; the rest is read and dropped (`Outcome::stdout_cut`, `stderr_cut`).
//! - At the limit the child is killed (its whole process group first, when `Opts::kill_group` is set).
//! - After the child ends, the readers get a short grace (2 s, or 100 ms after a kill). A grandchild that still holds
//!   a pipe cannot hold the caller: the output read so far comes back, marked as cut, and the run goes on.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// The default output cap for each pipe.
pub const OUTPUT_CAP: u64 = 1024 * 1024;
/// How long the readers may take together after the child exited, and after it was killed.
pub const GRACE: Duration = Duration::from_millis(2000);
pub const GRACE_KILLED: Duration = Duration::from_millis(100);

/// `Outcome::why` of a child that `Opts::stop` ended.
pub const STOPPED: &str = "stopped by its caller";

/// How a run differs from the default (both pipes read, 1 MiB each, wait for a killed child).
#[derive(Clone, Copy, Debug)]
pub struct Opts {
    /// The cap for each pipe.
    pub cap: u64,
    /// Read stdout and stderr (false: that one goes to /dev/null).
    pub stdout: bool,
    pub stderr: bool,
    /// Start the child in a process group of its own and call this with the child's pid before the kill at the
    /// limit (the caller signals the group: std has no call for that).
    pub kill_group: Option<fn(u32)>,
    /// After the kill at the limit, reap the child on a thread of its own instead of waiting here: a child stuck
    /// in the kernel (a wedged volume) does not die on SIGKILL.
    pub reap_detached: bool,
    /// Kill the child early when this is true (`Outcome::stopped`): the caller wants its place.
    pub stop: Option<&'static AtomicBool>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            cap: OUTPUT_CAP,
            stdout: true,
            stderr: true,
            kill_group: None,
            reap_detached: false,
            stop: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// None when the command did not start or was killed.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// Killed because `Opts::stop` was set.
    pub stopped: bool,
    /// Why the command did not start.
    pub spawn_error: Option<String>,
    /// The text may be only its start: the pipe gave more than the cap, or it was still open after the grace. A caller
    /// that reads something from what the text does not say asks for `whole`.
    pub stdout_cut: bool,
    pub stderr_cut: bool,
}

impl Outcome {
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }
    /// Exit 0, and all of the output is here.
    pub fn whole(&self) -> bool {
        self.success() && !self.cut()
    }
    /// Only a part of stdout or stderr is here.
    pub fn cut(&self) -> bool {
        self.stdout_cut || self.stderr_cut
    }
    /// The lines of stdout that came to their end: the last one of a cut text may be a part.
    pub fn full_lines(&self) -> &str {
        let end = if self.stdout_cut {
            self.stdout.rfind('\n').map_or(0, |i| i + 1)
        } else {
            self.stdout.len()
        };
        self.stdout.get(..end).unwrap_or_default()
    }
    /// The last lines of stderr, for a journal or an error text.
    pub fn stderr_tail(&self) -> String {
        let lines: Vec<&str> = self.stderr.lines().collect();
        let from = lines.len().saturating_sub(3);
        let tail = lines.get(from..).unwrap_or_default().join(" | ");
        tail.chars().take(240).collect()
    }
    /// A short reason for a failed run.
    pub fn why(&self) -> String {
        if let Some(e) = &self.spawn_error {
            format!("did not start: {e}")
        } else if self.timed_out {
            "timed out".to_string()
        } else if self.stopped {
            STOPPED.to_string()
        } else {
            match self.code {
                Some(c) if self.cut() => format!("exit {c}, with only a part of its output read"),
                Some(c) => format!("exit {c}"),
                None => "killed by a signal".to_string(),
            }
        }
    }
}

/// What a reader has of its pipe.
#[derive(Default)]
struct Got {
    text: Vec<u8>,
    /// More than the cap came.
    more: bool,
    /// The pipe was read to its end.
    end: bool,
    /// The caller took the text and went on: nothing is kept any more.
    taken: bool,
}

/// One pipe, read on its own thread.
struct Drain {
    got: Arc<Mutex<Got>>,
    done: mpsc::Receiver<()>,
}

impl Drain {
    /// The text until now, and whether it is only a part: waits for the end until `until`.
    fn take(&self, until: Instant) -> (String, bool) {
        let _ = self
            .done
            .recv_timeout(until.saturating_duration_since(Instant::now()));
        let mut g = self.got.lock().unwrap_or_else(PoisonError::into_inner);
        g.taken = true;
        let text = std::mem::take(&mut g.text);
        (
            String::from_utf8_lossy(&text).into_owned(),
            g.more || !g.end,
        )
    }
}

/// Read one pipe to its end on its own thread; at most `cap` bytes are kept. Err when no thread can be had (the process
/// or the box is out of threads): the caller then kills the child rather than read the pipe itself, which could block
/// forever.
fn drain<R: Read + Send + 'static>(r: Option<R>, cap: u64) -> std::io::Result<Drain> {
    let got = Arc::new(Mutex::new(Got::default()));
    let (tx, done) = mpsc::channel();
    let to = got.clone();
    std::thread::Builder::new()
        .name("exec-drain".into())
        .spawn(move || {
            let lock = || to.lock().unwrap_or_else(PoisonError::into_inner);
            let mut buf = [0u8; 16 * 1024];
            let mut end = r.is_none();
            if let Some(mut r) = r {
                loop {
                    match r.read(&mut buf) {
                        Ok(0) => {
                            end = true;
                            break;
                        }
                        Ok(n) => {
                            let mut g = lock();
                            if !g.taken {
                                let room = usize::try_from(cap)
                                    .unwrap_or(usize::MAX)
                                    .saturating_sub(g.text.len());
                                g.text.extend_from_slice(&buf[..n.min(room)]);
                                g.more |= n > room;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            lock().end = end;
            let _ = tx.send(());
        })?;
    Ok(Drain { got, done })
}

fn kill(mut child: Child, opts: &Opts) {
    if let Some(group) = opts.kill_group {
        group(child.id());
    }
    let _ = child.kill();
    if opts.reap_detached {
        let spawned = std::thread::Builder::new()
            .name("exec-reap".into())
            .spawn(move || {
                let _ = child.wait();
            });
        // No thread: the child stays a zombie until this process ends, which is better than a hang.
        drop(spawned);
    } else {
        let _ = child.wait();
    }
}

/// How long a start waits for another start (`spawn_alone`). The tests of this crate start many at once on a busy Mac.
const SPAWN_WAIT: Duration = Duration::from_millis(if cfg!(test) { 5000 } else { 200 });

/// One start at a time.
struct Turn {
    one: Mutex<()>,
    /// A wait ran out: until that start ends, no other start waits for it.
    hung: AtomicBool,
}

impl Turn {
    const fn new() -> Turn {
        Turn {
            one: Mutex::new(()),
            hung: AtomicBool::new(false),
        }
    }

    /// None when another start still runs after `wait`.
    fn take(&self, wait: Duration) -> Option<MutexGuard<'_, ()>> {
        let until = Instant::now() + wait;
        let got = loop {
            match self.one.try_lock() {
                Ok(g) => break g,
                Err(TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    if self.hung.load(Ordering::SeqCst) || Instant::now() >= until {
                        self.hung.store(true, Ordering::SeqCst);
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        self.hung.store(false, Ordering::SeqCst);
        Some(got)
    }
}

/// Start `cmd` while no other `spawn_alone` starts one. On macOS std makes a pipe and marks it close-on-exec after
/// that, so a child that another thread starts in between inherits it and holds it for its whole life. For every
/// child of `run`, and for a long-lived one. The wait has a limit: a start that hangs (a dead volume) does not hold
/// the others, and many starts in a row wait for it once.
pub fn spawn_alone(cmd: &mut Command) -> std::io::Result<Child> {
    static TURN: Turn = Turn::new();
    let _turn = TURN.take(SPAWN_WAIT);
    cmd.spawn()
}

/// Run `cmd` (its argv, environment, directory and uid are the caller's) with stdin closed, killed after `limit`.
pub fn run(cmd: Command, limit: Duration, opts: Opts) -> Outcome {
    run_with_stdin(cmd, Stdio::null(), limit, opts)
}

/// `run` with `stdin` as the child's fd 0 instead of `/dev/null`. helperd passes an open directory this way, so a
/// tool acts on `/dev/fd/0` (that very directory) and never resolves a path a workload could swap for a link.
pub fn run_with_stdin(mut cmd: Command, stdin: Stdio, limit: Duration, opts: Opts) -> Outcome {
    let pipe = |on: bool| if on { Stdio::piped() } else { Stdio::null() };
    cmd.stdin(stdin)
        .stdout(pipe(opts.stdout))
        .stderr(pipe(opts.stderr));
    if opts.kill_group.is_some() {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    let mut child = match spawn_alone(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            return Outcome {
                spawn_error: Some(e.to_string()),
                ..Outcome::default()
            }
        }
    };
    let readers = drain(child.stdout.take(), opts.cap)
        .and_then(|o| Ok((o, drain(child.stderr.take(), opts.cap)?)));
    let (out, err) = match readers {
        Ok(r) => r,
        Err(e) => {
            kill(child, &opts);
            return Outcome {
                spawn_error: Some(format!("no thread for the output reader: {e}")),
                ..Outcome::default()
            };
        }
    };
    let start = Instant::now();
    let mut o = Outcome::default();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                o.code = status.code();
                break;
            }
            Ok(None) if start.elapsed() >= limit => {
                kill(child, &opts);
                o.timed_out = true;
                break;
            }
            Ok(None) if opts.stop.is_some_and(|s| s.load(Ordering::SeqCst)) => {
                kill(child, &opts);
                o.stopped = true;
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => {
                o.spawn_error = Some(e.to_string());
                break;
            }
        }
    }
    // A grandchild may still hold a pipe: wait a short time for the readers and then go on.
    let grace = if o.timed_out || o.stopped {
        GRACE_KILLED
    } else {
        GRACE
    };
    let until = Instant::now() + grace;
    (o.stdout, o.stdout_cut) = out.take(until);
    (o.stderr, o.stderr_cut) = err.take(until);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn output_exit_code_and_the_cap() {
        let o = run(
            sh("echo hi; echo err >&2; exit 3"),
            Duration::from_secs(10),
            Opts::default(),
        );
        assert_eq!(
            (o.code, o.stdout.as_str(), o.stderr.as_str()),
            (Some(3), "hi\n", "err\n")
        );
        assert!(!o.success() && !o.cut() && o.why() == "exit 3");
        let o = run(
            sh("echo 0123456789"),
            Duration::from_secs(10),
            Opts {
                cap: 4,
                stderr: false,
                ..Opts::default()
            },
        );
        assert_eq!(
            (o.stdout.as_str(), o.cut(), o.success()),
            ("0123", true, true)
        );
        let o = run(
            Command::new("/nonexistent/x"),
            Duration::from_secs(1),
            Opts::default(),
        );
        assert!(o.spawn_error.is_some() && o.why().starts_with("did not start"));
    }

    #[test]
    fn a_hung_child_is_killed_at_the_limit() {
        let t = Instant::now();
        let o = run(
            sh("exec sleep 30"),
            Duration::from_millis(200),
            Opts::default(),
        );
        assert!(o.timed_out && o.code.is_none() && o.why() == "timed out");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[test]
    fn a_child_is_killed_when_its_caller_wants_it_to_stop() {
        static STOP: AtomicBool = AtomicBool::new(false);
        let opts = Opts {
            stop: Some(&STOP),
            ..Opts::default()
        };
        assert!(run(sh("exit 0"), Duration::from_secs(10), opts).success());
        let t = Instant::now();
        let child =
            std::thread::spawn(move || run(sh("exec sleep 30"), Duration::from_secs(30), opts));
        STOP.store(true, Ordering::SeqCst);
        let o = child.join().unwrap();
        assert!(o.stopped && !o.timed_out && !o.success(), "{o:?}");
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    /// A grandchild that keeps the pipe open after its parent exits does not hold the run: the readers get the
    /// grace, and then the run goes on with the text until then. Before 2026-12-25 that text came back empty. Before 2026-12-16 the simulator and supervisor runners joined the readers
    /// with no grace and waited for the grandchild.
    #[test]
    fn a_grandchild_that_holds_the_pipe_does_not_hold_the_run() {
        let t = Instant::now();
        let o = run(
            sh("sleep 8 & echo started"),
            Duration::from_secs(10),
            Opts::default(),
        );
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), "started\n"), "{o:?}");
        assert!(o.success() && o.cut() && !o.whole(), "{o:?}");
        assert!(o.why().contains("a part of its output"), "{}", o.why());
        let took = t.elapsed();
        assert!(
            took >= GRACE && took < GRACE * 2,
            "one grace for both pipes, not the grandchild: {took:?}"
        );
    }

    #[test]
    fn a_silent_child_gives_a_whole_empty_text() {
        let o = run(sh("exit 0"), Duration::from_secs(10), Opts::default());
        assert!(o.whole() && o.stdout.is_empty(), "{o:?}");
    }

    /// One flag for each pipe, and the lines that came whole.
    #[test]
    fn each_pipe_has_its_own_flag_and_a_part_of_a_line_is_left_out() {
        let o = run(
            sh("sleep 8 >/dev/null & echo all"),
            Duration::from_secs(10),
            Opts::default(),
        );
        assert!(o.stderr_cut && !o.stdout_cut && !o.whole(), "{o:?}");
        assert_eq!(o.full_lines(), "all\n");
        let o = run(
            sh("sleep 8 2>/dev/null & printf 'pid = 12\\npid = 3'"),
            Duration::from_secs(10),
            Opts::default(),
        );
        assert!(o.stdout_cut && !o.stderr_cut, "{o:?}");
        assert_eq!(o.full_lines(), "pid = 12\n");
    }

    /// A start that hangs holds the others once, for the wait; when it ends, they take turns again.
    #[test]
    fn a_hung_start_is_waited_for_once() {
        let turn = Turn::new();
        let hung = turn.take(Duration::ZERO).unwrap();
        let took = |wait| {
            let t = Instant::now();
            assert!(turn.take(wait).is_none());
            t.elapsed()
        };
        assert!(took(Duration::from_millis(200)) >= Duration::from_millis(200));
        assert!(took(Duration::from_secs(20)) < Duration::from_secs(10));
        drop(hung);
        let next = turn.take(Duration::ZERO).unwrap();
        assert!(took(Duration::from_millis(200)) >= Duration::from_millis(200));
        drop(next);
    }

    /// A long child that another thread starts at the same moment does not get this one's pipe.
    #[test]
    fn a_child_started_at_the_same_moment_does_not_hold_the_pipe() {
        for _ in 0..5 {
            let gate = std::sync::Barrier::new(16);
            std::thread::scope(|s| {
                for i in 0..16 {
                    let gate = &gate;
                    s.spawn(move || {
                        gate.wait();
                        let text = if i % 2 == 0 { "exec sleep 3" } else { "echo x" };
                        let o = run(sh(text), Duration::from_secs(10), Opts::default());
                        assert!(o.whole(), "{text}: {o:?}");
                    });
                }
            });
        }
    }

    /// More than the cap, in many reads and with the pipe held open: the first `cap` bytes, and it says that it is cut.
    #[test]
    fn output_above_the_cap_is_its_start_also_when_the_pipe_stays_open() {
        for hold in ["", "sleep 8 &"] {
            let o = run(
                sh(&format!("{hold} head -c 300000 /dev/zero | tr '\\0' x")),
                Duration::from_secs(10),
                Opts {
                    cap: 100_000,
                    ..Opts::default()
                },
            );
            assert!(o.success() && o.cut() && !o.whole(), "{hold}: {:?}", o.code);
            assert_eq!(o.stdout, "x".repeat(100_000), "{hold}");
        }
        // Exactly the cap is whole.
        let o = run(
            sh("printf 0123"),
            Duration::from_secs(10),
            Opts {
                cap: 4,
                ..Opts::default()
            },
        );
        assert!(o.whole() && o.stdout == "0123", "{o:?}");
    }

    /// The text of a child that is killed at the limit comes back too.
    #[test]
    fn a_killed_child_gives_the_text_until_then() {
        let o = run(
            sh("echo first; exec sleep 30"),
            Duration::from_secs(3),
            Opts::default(),
        );
        assert!(o.timed_out && o.stdout == "first\n", "{o:?}");
    }
}
