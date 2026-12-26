//! The system calls Bold needs. macOS only. No unsafe code: the crate sets `unsafe_code = "forbid"` (2026-12-20).
//! - std where std does it exactly: `parent_id`, `Child::try_wait`, /dev/fd.
//! - `bold-sys` (crates/bold-sys): every audited call, the only crate with unsafe code. Re-exported below so the
//!   call sites did not change: the calls shared with the lifeboat (moved 2026-12-12), and since 2026-12-20 the
//!   supervisor's own (exec in place, the responsibility_* calls, argv by KERN_PROCARGS2, local time, the signal
//!   flags), which left this file with their unsafe sites.
//! - `rustix` (the owner 2026-11-24; Cargo.toml), where it has a safe form: getuid, dup2 onto fd 2.
//! - One precondition the compiler does not see: `take_inherited` closes a raw fd number through nix's safe `close`.

pub use bold_sys::{
    alive, catch, caught, comm_of, exe_path, exec_spawn, group_alive, load1, local_tm, mem_avail, own_pgid, pbi_flags, ppid_of, proc_argv, proc_table, responsible_pid, rss_bytes, send_signal, start_time_us, swap_usage, sysctl_int, sysctl_raw, usage, vm_pressure_level, ExecErr, MemAvail, ProcRow, SIGCONT, SIGHUP, SIGINT, SIGKILL, SIGSTOP, SIGTERM,
};

pub const O_NONBLOCK: i32 = 4;

pub fn parent_pid() -> i32 {
    std::os::unix::process::parent_id() as i32
}
/// getuid(2), the real uid, through rustix (std has no getuid).
pub fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// dup2(1, 2): stderr joins stdout (rustix, on std's stdout handle).
pub fn dup2_stdout_onto_stderr() -> bool {
    rustix::stdio::dup2_stderr(std::io::stdout()).is_ok()
}
/// Take an fd number this process inherited across its exec (the s6 notification fd) away from it: a copy as a
/// File we own (opening /dev/fd/<n> is dup(n) on macOS, fdesc(4)), then close(n) through nix. None, and `n` left
/// alone, for fds 0-2 (std's stdio), a closed number, or a failed close. The caller passes only a number s6 handed
/// down, which nothing in this process holds: close(n) of a number an OwnedFd or File holds would close it twice.
pub fn take_inherited(n: i32) -> Option<std::fs::File> {
    if n < 3 {
        return None;
    }
    let copy = std::fs::OpenOptions::new().write(true).open(format!("/dev/fd/{n}")).ok()?;
    nix::unistd::close(n).ok()?;
    Some(copy)
}
/// Is this fd number open? fstat through /dev/fd/<n> (macOS fdesc), which fails exactly when
/// fcntl(fd, `F_GETFD`) would (EBADF): no unsafe. Tests only since 2026-12-20.
#[cfg(test)]
pub fn fd_is_open(fd: i32) -> bool {
    fd >= 0 && std::fs::metadata(format!("/dev/fd/{fd}")).is_ok()
}
pub fn ncpu() -> usize {
    std::thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1)
}



/// `kern.bootsessionuuid`, the boot key of every event (docs/history/logging-design.md section 4.6).
pub fn boot_session() -> Option<String> {
    let mut b = [0u8; 64];
    let n = sysctl_raw("kern.bootsessionuuid", &mut b)?;
    let t = String::from_utf8_lossy(&b[..n]).trim_end_matches('\0').trim().to_string();
    (!t.is_empty()).then_some(t)
}


/// kern.boottime as ms since the epoch.
pub fn boot_time_ms() -> Option<f64> {
    // struct timeval on arm64 and x86_64: i64 seconds, i32 microseconds, 4 bytes of padding.
    let mut b = [0u8; 16];
    if sysctl_raw("kern.boottime", &mut b)? != 16 {
        return None;
    }
    let sec = i64::from_ne_bytes(b[..8].try_into().ok()?);
    let usec = i32::from_ne_bytes(b[8..12].try_into().ok()?);
    (sec > 0).then(|| sec as f64 * 1000.0 + f64::from(usec) / 1000.0)
}


/// Local wall time → Unix seconds, for tests (replaced mktime(3) on 2026-12-20): the UTC seconds of the same
/// fields, less the zone offset `local_tm` reports there. The
/// second pass settles a DST change between the two instants. A time in a DST gap or overlap is not used.
#[cfg(test)]
pub fn local_secs(y: i64, mo: i64, d: i64, h: i64, mi: i64, sec: i64) -> i64 {
    let utc = bold_proto::time::days(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec;
    utc - local_tm(utc - local_tm(utc).gmtoff).gmtoff
}

/// Milliseconds on the monotonic clock since the first call. For cadence and elapsed time only: a wall clock
/// step (NTP, a manual change) must not freeze or burst the supervisor's loops. Timestamps stay on `now_ms`.
pub fn mono_ms() -> f64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1000.0
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

/// Days since the epoch, UTC, at a wall time in ms.
pub fn utc_day(now_ms: f64) -> i64 {
    (now_ms / 86_400_000.0).floor() as i64
}

/// Free bytes for unprivileged writes on the volume of `dir` (`bold_sys::free_bytes`), or None.
pub fn free_bytes(dir: &std::path::Path) -> Option<u64> {
    bold_sys::free_bytes(&std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::raw::c_int;

    /// The test binary again, running only test `name` with `BOLD_SYS_CHILD=name:arg`: that copy does what must not
    /// happen in this process (an exec in place, a dup2 onto stdio). It replaced fork(2) here on 2026-12-20.
    fn child(name: &str, arg: &str) -> std::process::Command {
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", &format!("sys::tests::{name}"), "--test-threads=1"]).env("BOLD_SYS_CHILD", format!("{name}:{arg}"));
        c
    }
    /// In the child copy of test `name`: its arg.
    fn child_arg(name: &str) -> Option<String> {
        std::env::var("BOLD_SYS_CHILD").ok()?.strip_prefix(&format!("{name}:")).map(String::from)
    }
    /// The number after the first `key` in the child's output (the test harness's own lines come first).
    fn marker(out: std::io::PipeReader, key: &str) -> Option<i64> {
        use std::io::BufRead;
        std::io::BufReader::new(out).lines().map_while(Result::ok).find_map(|l| l.split_once(key)?.1.trim().parse().ok())
    }
    /// Write a line straight to fd 1 (print! is captured by the test harness), before an exec replaces us.
    fn say(line: &str) {
        let mut o = std::io::stdout().lock();
        let _ = std::io::Write::write_all(&mut o, format!("{line}\n").as_bytes());
        let _ = std::io::Write::flush(&mut o);
    }
    /// The exit code of a child copy that reached its end (a filter that matches no test exits 0, never this).
    const REACHED: i32 = 42;

    #[test]
    fn argv_of_a_child_is_argv_only_never_the_environment() {
        let mut c = std::process::Command::new("/bin/sleep").arg("30").env("BOLD_PROCTAB_SECRET", "env-secret-value").spawn().unwrap();
        let pid = c.id() as i32;
        let argv = (0..50).find_map(|_| proc_argv(pid).filter(|a| a.len() == 2).or_else(|| { std::thread::sleep(std::time::Duration::from_millis(20)); None }));
        let _ = c.kill();
        let _ = c.wait();
        let argv = argv.expect("argv of a child of ours");
        assert_eq!(argv, ["/bin/sleep", "30"]);
        assert!(!argv.iter().any(|a| a.contains("env-secret")));
        assert!(proc_argv(999_999).is_none());
    }

    #[test]
    fn comm_and_responsible_pid_of_self() {
        let me = std::process::id() as i32;
        assert!(comm_of(me).unwrap().starts_with("bold"), "{:?}", comm_of(me));
        let r = responsible_pid(me).expect("the private call resolves on this macOS");
        assert!(r > 1 && alive(r), "responsible {r}");
        assert_eq!(responsible_pid(999_999), Ok(-1));
    }

    /// The step-4 claim: `POSIX_SPAWN_SETEXEC` + disclaim keeps the pid AND the start time (so the
    /// orphan guard's record stays true and s6-supervise keeps supervising the same pid), and makes
    /// the process its own responsible process. Without disclaim it keeps our responsible process.
    ///
    /// "Keeps ours" can only be seen when this test process HAS a responsible process other than
    /// itself (a run from a GUI terminal: the terminal app). With none (ssh, a `LaunchDaemon`, a
    /// headless agent shell) the kernel reports each pid as responsible for itself, so a child that
    /// did not disclaim reports its own pid too. The test then still pins the pid and the start
    /// time, but it cannot tell the two modes apart.
    #[test]
    fn exec_spawn_keeps_pid_and_start_time_and_disclaims_only_when_asked() {
        const NAME: &str = "exec_spawn_keeps_pid_and_start_time_and_disclaims_only_when_asked";
        if let Some(a) = child_arg(NAME) {
            say(&format!("start={}", start_time_us(std::process::id() as i32).unwrap_or(0)));
            let argv = [CString::new("sleep").unwrap(), CString::new("5").unwrap()];
            let _ = exec_spawn(&CString::new("/bin/sleep").unwrap(), &argv, &[], a == "true");
            std::process::exit(127);
        }
        let me = std::process::id() as i32;
        let mine = responsible_pid(me).unwrap();
        for disclaim in [true, false] {
            let (rd, wr) = std::io::pipe().unwrap();
            let mut c = child(NAME, &disclaim.to_string()).stdout(wr).spawn().unwrap();
            let child = c.id() as i32;
            // The start time the child read itself, before its exec.
            let st = marker(rd, "start=").and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0);
            let end = now_ms() + 3000.0;
            while now_ms() < end && comm_of(child).as_deref() != Some("sleep") {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(comm_of(child).as_deref(), Some("sleep"), "disclaim={disclaim}: the exec happened in place");
            assert!(st.is_some() && start_time_us(child) == st, "disclaim={disclaim}: start time unchanged by the exec ({st:?})");
            let r = responsible_pid(child).unwrap();
            if disclaim {
                assert_eq!(r, child, "disclaimed: its own responsible process");
            } else if mine == me {
                assert_eq!(r, child, "not disclaimed, and we have no responsible process to inherit: it reports itself");
            } else {
                assert_eq!(r, mine, "not disclaimed: it keeps ours");
            }
            let _ = send_signal(child, SIGKILL);
            let _ = c.wait();
        }
    }

    /// Discriminates in every environment: the shell is exec'd in place (disclaim or not), starts a
    /// background `sleep` and prints its pid. A disclaimed shell is its own responsible process, and
    /// its child inherits that, so the sleep must report the SHELL pid (not its own, not ours). A
    /// shell that did not disclaim passes our responsible process down; headless (ssh, an agent
    /// shell) there is none, so the child reports itself, which still differs from the shell pid.
    #[test]
    fn disclaim_is_inherited_by_the_shells_children() {
        const NAME: &str = "disclaim_is_inherited_by_the_shells_children";
        if let Some(a) = child_arg(NAME) {
            let argv = ["sh", "-c", "sleep 5 & echo sleeper=$!; wait"].map(|a| CString::new(a).unwrap());
            let _ = exec_spawn(&CString::new("/bin/sh").unwrap(), &argv, &[], a == "true");
            std::process::exit(127);
        }
        let me = std::process::id() as i32;
        let mine = responsible_pid(me).unwrap();
        for disclaim in [true, false] {
            let (rd, wr) = std::io::pipe().unwrap();
            let mut c = child(NAME, &disclaim.to_string()).stdout(wr).spawn().unwrap();
            let sh = c.id() as i32;
            let sleeper = marker(rd, "sleeper=").and_then(|v| i32::try_from(v).ok()).unwrap_or_else(|| panic!("disclaim={disclaim}: the shell printed no pid"));
            assert!(sleeper > 1 && sleeper != sh && sleeper != me, "disclaim={disclaim}: sleeper {sleeper} sh {sh}");
            assert_eq!(ppid_of(sleeper), Some(sh), "disclaim={disclaim}: the sleep is the exec'd shell's child");
            let r = responsible_pid(sleeper).unwrap();
            if disclaim {
                assert_eq!(r, sh, "disclaimed: the shell's child reports the shell, not itself ({sleeper}) or us ({me})");
            } else {
                assert_ne!(r, sh, "not disclaimed: the shell is not its child's responsible process");
                if mine != me {
                    assert_eq!(r, mine, "not disclaimed: the shell's child keeps our responsible process");
                } else {
                    // Headless: nothing above us, so the kernel reports the child as its own. That
                    // still differs from the disclaimed case (the shell), which the assert above pins.
                    assert!(r == sleeper || r == me, "not disclaimed, headless: sleeper {sleeper} reports {r}");
                }
            }
            let _ = send_signal(sleeper, SIGKILL);
            let _ = send_signal(sh, SIGKILL);
            let _ = c.wait();
        }
    }

    #[test]
    fn exec_spawn_failure_returns_the_errno() {
        let path = CString::new("/nonexistent/bold-test").unwrap();
        // ENOENT returns before any replacement, so this is safe in the test process itself.
        assert_eq!(exec_spawn(&path, &[CString::new("x").unwrap()], &[], true), ExecErr::Spawn(2));
    }

    /// daemon.rs no longer calls signal(SIGPIPE, `SIG_IGN`): std's runtime does it before main. A
    /// write to a pipe with no reader must come back as EPIPE, not kill the process.
    #[test]
    fn sigpipe_is_already_ignored_by_the_rust_runtime() {
        let (rd, mut wr) = std::io::pipe().unwrap();
        drop(rd);
        let e = std::io::Write::write_all(&mut wr, b"x").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// The rustix forms of kill, kill(pid, 0) and getuid: a pid, a process group, the refused pids (0, -1) and
    /// signal 0, and a dead pid's ESRCH.
    #[test]
    fn rustix_signals_uid_and_wait_status() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let me = std::process::id() as i32;
        assert!(alive(me) && !alive(0) && !alive(1) && !alive(-me) && !alive(999_999));
        let f = std::env::temp_dir().join(format!("bold-uid-{me}"));
        std::fs::write(&f, b"").unwrap();
        assert_eq!(uid(), std::fs::metadata(&f).unwrap().uid());
        let _ = std::fs::remove_file(&f);
        for by_group in [false, true] {
            let mut c = std::process::Command::new("/bin/sleep").arg("60").process_group(0).spawn().unwrap();
            let pid = c.id() as i32;
            assert!(alive(pid));
            assert_eq!(send_signal(pid, 0), Err(22), "signal 0 is not sent through send_signal");
            assert_eq!(send_signal(pid, 99), Err(22));
            assert_eq!(send_signal(if by_group { -pid } else { pid }, SIGTERM), Ok(()));
            assert_eq!(c.wait().unwrap().signal(), Some(SIGTERM), "by_group={by_group}");
            assert!(!alive(pid));
            assert_eq!(send_signal(pid, SIGKILL), Err(3), "ESRCH");
            assert_eq!(send_signal(-pid, SIGKILL), Err(3), "ESRCH for the group");
        }
        for pid in [0, -1, i32::MIN] {
            assert_eq!(send_signal(pid, SIGTERM), Err(22), "pid {pid} is refused, never passed to kill(2)");
        }
    }

    /// dup2 onto fd 2, in a child copy (so the test process keeps its own stdio): stderr writes where stdout points, and
    /// `take_inherited` gives a copy that reaches the same pipe and closes the number (one test per child copy, so no
    /// other thread can reuse the number in between).
    #[test]
    fn stderr_joins_stdout_and_an_inherited_fd_is_taken() {
        use std::io::{Read, Write};
        const NAME: &str = "stderr_joins_stdout_and_an_inherited_fd_is_taken";
        let step = || -> Option<()> {
            let mut b = [0u8; 1];
            let (mut rd2, wr2) = std::io::pipe().ok()?;
            rustix::stdio::dup2_stdout(&wr2).ok()?;
            dup2_stdout_onto_stderr().then_some(())?;
            std::io::stderr().write_all(b"e").ok()?;
            rd2.read_exact(&mut b).ok()?;
            (b == *b"e").then_some(())?;
            let (mut prd, pwr) = std::io::pipe().ok()?;
            let n = std::os::fd::IntoRawFd::into_raw_fd(pwr); // no owner left: as an fd inherited across exec
            let copy = take_inherited(n)?;
            (!fd_is_open(n)).then_some(())?;
            (&copy).write_all(b"t").ok()?;
            drop(copy);
            let mut got = Vec::new();
            prd.read_to_end(&mut got).ok()?; // EOF: the copy was the last write end
            (got == b"t" && take_inherited(1).is_none() && take_inherited(4095).is_none()).then_some(())
        };
        if child_arg(NAME).is_some() {
            std::process::exit(if step().is_some() { REACHED } else { 1 });
        }
        assert_eq!(child(NAME, "").stdout(std::process::Stdio::null()).status().unwrap().code(), Some(REACHED));
    }

    #[test]
    fn local_time_round_trips() {
        let t = 1_800_000_000i64;
        let tm = local_tm(t);
        let f = |v: c_int| i64::from(v);
        assert_eq!(local_secs(f(tm.year) + 1900, f(tm.mon) + 1, f(tm.mday), f(tm.hour), f(tm.min), f(tm.sec)), t);
        assert!(boot_time_ms().unwrap() < now_ms());
        assert!([1, 2, 4].contains(&vm_pressure_level()), "pressure {}", vm_pressure_level());
        assert!(sysctl_int("kern.maxprocperuid").unwrap() > 100);
        assert!(sysctl_int("kern.no.such.name").is_none());
        assert!(ncpu() >= 1);
    }
}
