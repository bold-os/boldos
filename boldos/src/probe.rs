//! Ready and health probes: a TCP connect, an HTTP GET that passes on any status < 500
//! (the Node daemon's rule), or a command that passes on exit 0. Loopback unless the row says
//! ready.host.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn connect(host: &str, port: u16, timeout: Duration) -> Option<TcpStream> {
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let s = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    Some(s)
}

fn tcp(host: &str, port: u16, timeout: Duration) -> bool {
    connect(host, port, timeout).is_some()
}

fn http(host: &str, port: u16, path: &str, timeout: Duration) -> bool {
    let Some(mut s) = connect(host, port, timeout) else { return false };
    let req = format!("GET {path} HTTP/1.0\r\nHost: {host}:{port}\r\nUser-Agent: bold-probe\r\nConnection: close\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    let mut got = 0;
    while got < 12 {
        match s.read(&mut buf[got..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => got += k,
        }
    }
    status_ok(&buf[..got])
}

fn status_ok(head: &[u8]) -> bool {
    let t = String::from_utf8_lossy(head);
    let mut it = t.split_whitespace();
    match (it.next(), it.next().and_then(|c| c.parse::<u16>().ok())) {
        (Some(v), Some(code)) if v.starts_with("HTTP/") => code < 500,
        _ => false,
    }
}

/// A cmd probe's argv as it runs: argv[0] resolves like a row's `run[0]` (relative to the root,
/// `~/` to the home), and a leading `~/` in an argument is the home.
fn cmd_argv(cmd: &[String], root: &Path) -> Vec<String> {
    let h = crate::ctx::home();
    cmd.iter().enumerate().map(|(i, a)| if i == 0 { crate::ctx::resolve_arg0(a, root, &h) } else { crate::ctx::tilde(a, &h) }).collect()
}

/// Run a command probe (cwd = `root`, no stdin, output dropped, `env` added): true on exit 0 within `timeout`.
/// It runs in its own process group, and the whole group is SIGKILLed on timeout, so a hung
/// probe script cannot leave children behind (`bold_proto::exec::run`, `kill_group`). With `cred` (the row's `user`
/// and `group`) it runs as that uid and gid: a root supervisor starts it through `bold-sup drop-exec`, which drops and
/// checks the ids before the exec (cred.rs; never std's `CommandExt::uid`, which leaves gid 0 on macOS). A supervisor
/// that is not root runs it only when the ids are its own; any other fails the probe, never runs it as the supervisor.
fn cmd(argv: &[String], root: &Path, timeout: Duration, env: &[(String, String)], cred: Option<(u32, u32)>) -> bool {
    let Some((prog, args)) = argv.split_first() else { return false };
    let mut c = match cred {
        Some((uid, gid)) if rustix::process::geteuid().as_raw() == 0 => {
            // The kernel's exec path of this binary (never argv[0]); a relative one (a development start) is refused.
            let Some(exe) = std::env::current_exe().ok().filter(|p| p.is_absolute()) else { return false };
            let mut c = Command::new(exe);
            c.arg(crate::cred::DROP_EXEC).arg(uid.to_string()).arg(gid.to_string()).arg("--").arg(prog).args(args);
            c
        }
        // Not root: only the supervisor's own ids (`own` changes nothing in this process).
        Some((uid, gid)) if crate::cred::own(uid, gid).is_err() => return false,
        _ => {
            let mut c = Command::new(prog);
            c.args(args);
            c
        }
    };
    c.current_dir(root).envs(env.iter().map(|(k, v)| (k, v)));
    fn group(pid: u32) {
        let _ = crate::sys::send_signal(-(pid as i32), crate::sys::SIGKILL);
    }
    let opts = bold_proto::exec::Opts { stdout: false, stderr: false, kill_group: Some(group), ..Default::default() };
    bold_proto::exec::run(c, timeout, opts).success()
}

/// The row's probe: cmd when it has one (capped at `timeout`), else http when http is set, else tcp.
pub fn ready(r: &crate::registry::Ready, root: &Path, timeout: Duration) -> bool {
    if !r.cmd.is_empty() {
        return cmd(&cmd_argv(&r.cmd, root), root, timeout.min(Duration::from_secs_f64(r.timeout_s)), &r.env, r.cred);
    }
    match &r.http {
        Some(p) => http(&r.host, r.port, p, timeout),
        None => tcp(&r.host, r.port, timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn status_line_rule() {
        assert!(status_ok(b"HTTP/1.1 200 OK"));
        assert!(status_ok(b"HTTP/1.0 404 Not Found"));
        assert!(!status_ok(b"HTTP/1.1 503 Busy"));
        assert!(!status_ok(b"garbage"));
    }

    #[test]
    fn a_closed_port_fails_an_open_one_passes() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(tcp("127.0.0.1", port, Duration::from_millis(500)));
        drop(l);
        // Not the freed ephemeral port: a connect to it can self-connect (same source port).
        // Port 1 is privileged and unused on these boxes.
        assert!(!tcp("127.0.0.1", 1, Duration::from_millis(500)));
    }

    fn t_nanos() -> u32 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos())
    }

    /// The pids of live `/bin/sleep <marker>` processes, read from `ps` (a zombie is not live).
    fn sleepers(marker: &str) -> Vec<i32> {
        let out = std::process::Command::new("/bin/ps").args(["-axo", "pid=,stat=,command="]).output().unwrap();
        let want = format!("/bin/sleep {marker}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                let pid = w.next()?.parse().ok()?;
                let stat = w.next()?;
                let cmd = w.collect::<Vec<_>>().join(" ");
                (cmd == want && !stat.starts_with('Z')).then_some(pid)
            })
            .collect()
    }

    #[test]
    fn a_cmd_probe_passes_on_exit_0_and_a_hung_one_is_killed_with_its_children() {
        let root = std::env::temp_dir();
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(cmd(&v(&["/usr/bin/true"]), &root, Duration::from_secs(5), &[], None));
        assert!(!cmd(&v(&["/usr/bin/false"]), &root, Duration::from_secs(5), &[], None));
        assert!(!cmd(&v(&["/nonexistent/probe"]), &root, Duration::from_secs(5), &[], None));
        // The row's own temp dir reaches the probe (review round 3, Opus 4).
        let env = vec![("TMPDIR".to_string(), "/private/x/tmp".to_string())];
        assert!(cmd(&v(&["/bin/sh", "-c", "test \"$TMPDIR\" = /private/x/tmp"]), &root, Duration::from_secs(5), &env, None));
        // A shell whose child holds on: the group kill must take both, within the timeout. The child is found by its own
        // command line (a sleep length no other process has), not by a pid the shell writes: under load the timeout can
        // kill the shell before it writes one. A shell killed before it forked leaves no child, which also passes.
        let marker = format!("30.{}{}", std::process::id(), t_nanos());
        // The scan sees a live sleeper (its own, killed and reaped here), so an empty answer below means none is left.
        let mut own = std::process::Command::new("/bin/sleep").arg(format!("{marker}1")).spawn().unwrap();
        assert_eq!(sleepers(&format!("{marker}1")), vec![own.id() as i32]);
        own.kill().unwrap();
        own.wait().unwrap();
        let t = Instant::now();
        assert!(!cmd(&v(&["/bin/sh", "-c", &format!("/bin/sleep {marker} & wait")]), &root, Duration::from_millis(500), &[], None));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        let end = Instant::now() + Duration::from_secs(2);
        while !sleepers(&marker).is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(sleepers(&marker), Vec::<i32>::new(), "the probe's child survived the timeout");
    }

    /// A probe of a row with a user runs as that uid and gid. The tests run as one uid that is not root, so the user is
    /// the test's own (a no-op switch that still goes through the drop), and another uid is refused: the probe fails,
    /// never runs as the supervisor instead. The drop from root is a test Mac check (docs/plans/2026-12-21-app-trust.md).
    #[test]
    fn a_cmd_probe_runs_as_the_rows_user() {
        let root = std::env::temp_dir();
        let (uid, gid) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
        let me = vec!["/bin/sh".to_string(), "-c".to_string(), format!("test \"$(/usr/bin/id -u)\" = {uid} && test \"$(/usr/bin/id -g)\" = {gid}")];
        assert!(cmd(&me, &root, Duration::from_secs(5), &[], Some((uid, gid))));
        if uid != 0 {
            assert!(!cmd(&["/usr/bin/true".to_string()], &root, Duration::from_secs(5), &[], Some((uid + 1, gid))));
        }
    }

    #[test]
    fn cmd_argv_resolves_like_run() {
        let h = crate::ctx::home();
        let a = cmd_argv(&["bin/canary".into(), "~/m".into(), "x".into()], Path::new("/r"));
        assert_eq!(a, vec!["/r/bin/canary".to_string(), h.join("m").to_string_lossy().into(), "x".into()]);
    }
}
