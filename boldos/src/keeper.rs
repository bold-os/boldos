//! THE KEEPER BOUNDARY. A keeper is the small native process that is a service's parent: it
//! starts it, holds its exit status, restarts it, and outlives a Bold restart. Bold talks to keepers
//! only through the `Keeper` trait, so another keeper can be dropped in later (runit's `runsv` is
//! the obvious second backend: same shape, `sv` control letters, supervise/status). Only the s6
//! backend exists today.
//!
//! The s6 backend uses the smallest, oldest parts of s6: s6-supervise (one per service, one per
//! logger), s6-log, and the supervise/control + supervise/status files (s6.rs). It does NOT use
//! s6-svscan: on macOS s6-svscan died on its first SIGCHLD (the skalibs select backend reports
//! POLLHUP as an exception; vendor/s6/README.md), and the scanning job is small, so Bold owns it.
//!
//! What Bold now does that s6-svscan did (s6-svscan.c, read 2026-11-03):
//!   * one pipe per logged service, created close-on-exec and HELD BY BOLD; the service's
//!     s6-supervise gets the write end as fd 1, the logger's s6-supervise (`<id>/log`) gets the read
//!     end as fd 0; both run with cwd = the scan dir and argv `s6-supervise <name>`;
//!   * reap a dead s6-supervise and respawn it one second later, on the SAME pipe (the reason Bold
//!     holds both ends): the service's output keeps reaching the same logger.
//! What it does that s6-svscan cannot: ADOPT. A new Bold (restart, upgrade, crash) finds each
//! service dir's live s6-supervise (s6-svok's test: the control FIFO has a reader) and keeps it.
//! It spawns a supervisor only where none is alive, so nothing is ever started twice.
//! The one thing a new Bold cannot recover is the pipe of an adopted pair: if one supervisor of an
//! adopted pair dies, the survivor's pipe end cannot be handed to a new peer. Bold then restarts
//! the PAIR cleanly (service down + both supervisors exit, then a fresh pair on a fresh pipe).

use crate::s6::{self, SvStatus};
use crate::sys;
use std::collections::BTreeMap;
use std::io::{PipeReader, PipeWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

#[derive(Clone, Debug, PartialEq)]
pub enum Kept {
    /// A live keeper was already running (a previous Bold started it): adopted, nothing spawned.
    Adopted,
    /// No keeper was alive: one was spawned.
    Spawned,
    /// Half of a logged pair was alive: the pair was restarted (see the module doc).
    PairRestarted(String),
}

pub trait Keeper {
    fn backend(&self) -> &'static str;
    /// Make sure a keeper runs for `id` (and its logger when `logged`): adopt, else spawn.
    fn keep(&mut self, id: &str, logged: bool) -> Result<Kept, String>;
    /// Reap dead keepers and respawn them; returns human lines for the log.
    fn tick(&mut self) -> Vec<String>;
    /// Want the service up and clear its down marker (it restarts on crash from now on).
    fn up(&self, id: &str) -> Result<(), String>;
    /// Want it down and set the down marker (stays down even if its keeper restarts).
    fn down(&self, id: &str) -> Result<(), String>;
    /// Run it once now (timers): no restart when it exits.
    fn once(&self, id: &str) -> Result<(), String>;
    /// Restart a running service: SIGTERM, SIGKILL after its stop grace, and the keeper starts it again. A service that is
    /// not wanted up (a timer's run, a row that is being stopped) gets the SIGTERM alone and does not come back. Each call
    /// starts the grace again.
    fn restart(&self, id: &str) -> Result<(), String>;
    fn status(&self, id: &str) -> Option<SvStatus>;
    fn is_kept(&self, id: &str) -> bool;
    /// Bring the services down and make their keepers exit; forget them. One shared wait of up to `wait_ms`
    /// (+`LOG_WAIT_MS` for the loggers; none when `wait_ms` is 0). Returns (id, why) for each that did not go.
    /// `keep_failed`: such an id stays kept (its pair, pipe and logger untouched) instead of being forgotten.
    fn release_all(&mut self, ids: &[String], wait_ms: u64, keep_failed: bool) -> Vec<(String, String)>;
    /// Which ids were adopted / spawned since this Bold started (status + the integration test).
    fn counts(&self) -> (Vec<String>, Vec<String>, Vec<String>);
}

struct Sup {
    name: String,
    pid: Option<i32>,
    /// The std handle of a supervisor this Bold spawned (None when adopted or not running):
    /// `tick()` reaps it with `Child::try_wait`, which is waitpid(pid, WNOHANG).
    child: Option<Child>,
    respawn_at: f64,
}

/// `Child::try_wait` as the old waitpid(pid, WNOHANG) read it: Some(raw wait status) once the child
/// has exited (now reaped), Some(-1) on ECHILD (already gone), None while it runs or on another
/// error (EINTR: try again next tick).
fn reap(c: &mut Child) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    match c.try_wait() {
        Ok(Some(st)) => Some(st.into_raw()),
        Ok(None) => None,
        Err(e) if e.raw_os_error() == Some(nix::libc::ECHILD) => Some(-1),
        Err(_) => None,
    }
}

struct Pair {
    svc: Sup,
    log: Option<Sup>,
    /// Held while this Bold spawned the pair; None for an adopted pair (the ends live in the
    /// adopted supervisors only).
    pipe: Option<(PipeReader, PipeWriter)>,
    adopted: bool,
    /// Its service supervisor left during a `release_all` with `keep_failed`, its logger was sent its exit (`dx`) and
    /// has not left yet (review round 5, Astra #13, 2026-12-14): the pair is kept, in `exiting`, until the logger goes.
    /// The `dx` is not sent again (s6-supervise restarts its timeout-kill timer on every `d`), and `keep` does not
    /// adopt such a pair (its pipe is gone): it restarts it.
    draining: bool,
}

/// How long `release_all` waits for the loggers, after the service supervisors left (when it waits at all).
pub const LOG_WAIT_MS: u64 = 5_000;

pub struct S6Keeper {
    scan: PathBuf,
    s6bin: PathBuf,
    pairs: BTreeMap<String, Pair>,
    adopted: Vec<String>,
    spawned: Vec<String>,
    respawned: Vec<String>,
    /// Ids whose service supervisor was sent its exit (`dx`) and has not been seen to leave. Review round 4 (Astra #24,
    /// 2026-12-14): a retried release looks again but does NOT send `dx` again: s6-supervise restarts its
    /// timeout-kill timer on every `d`, so a `dx` per tick kept a TERM-proof service alive for ever (seen in the
    /// integration test, scenario rr). Such a pair is not respawned by `tick` either: it is leaving.
    exiting: std::collections::BTreeSet<String>,
    /// `std::io::pipe`; a test makes it fail.
    make_pipe: fn() -> std::io::Result<(PipeReader, PipeWriter)>,
}

impl S6Keeper {
    pub fn new(scan: &Path, s6bin: &Path) -> S6Keeper {
        S6Keeper { scan: scan.into(), s6bin: s6bin.into(), pairs: BTreeMap::new(), adopted: vec![], spawned: vec![], respawned: vec![], exiting: Default::default(), make_pipe: std::io::pipe }
    }
    fn dir(&self, name: &str) -> PathBuf {
        self.scan.join(name)
    }

    fn spawn_sup(&self, name: &str, stdin: Option<Stdio>, stdout: Option<Stdio>) -> Result<Child, String> {
        let path = format!("{}:{}", self.s6bin.display(), std::env::var("PATH").unwrap_or_default());
        let mut c = Command::new(self.s6bin.join("s6-supervise"));
        c.arg(name).current_dir(&self.scan).env("PATH", path).stdin(stdin.unwrap_or(Stdio::null()));
        if let Some(o) = stdout {
            c.stdout(o);
        }
        // Own process group: a signal to Bold's group (a terminal ^C in a test) never reaches a
        // keeper. Bold's launchd plist keeps AbandonProcessGroup as well.
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        // Reaped by tick() through Child::try_wait (dropping a Child neither kills nor waits).
        bold_proto::exec::spawn_alone(&mut c).map_err(|e| format!("spawn s6-supervise {name}: {e}"))
    }

    /// Spawn whichever supervisors of this pair are not running, on the held pipe.
    fn spawn_missing(&mut self, id: &str) -> Result<(), String> {
        let (need_log, need_svc, rd, wr) = {
            let p = self.pairs.get(id).ok_or("no pair")?;
            let rd = p.pipe.as_ref().map(|(r, _)| r.try_clone()).transpose().map_err(|e| e.to_string())?;
            let wr = p.pipe.as_ref().map(|(_, w)| w.try_clone()).transpose().map_err(|e| e.to_string())?;
            (p.log.as_ref().is_some_and(|l| l.pid.is_none()), p.svc.pid.is_none(), rd, wr)
        };
        if need_log {
            let name = format!("{id}/log");
            let child = self.spawn_sup(&name, rd.map(Stdio::from), None)?;
            let l = self.pairs.get_mut(id).unwrap().log.as_mut().unwrap();
            l.pid = Some(child.id() as i32);
            l.child = Some(child);
        }
        if need_svc {
            let child = self.spawn_sup(id, None, wr.map(Stdio::from))?;
            let s = &mut self.pairs.get_mut(id).unwrap().svc;
            s.pid = Some(child.id() as i32);
            s.child = Some(child);
        }
        Ok(())
    }

    fn wait_gone(&self, name: &str, ms: u64) -> bool {
        let end = sys::now_ms() + ms as f64;
        while sys::now_ms() < end {
            if !s6::svok(&self.dir(name)) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        !s6::svok(&self.dir(name))
    }

    /// Down + exit both supervisors of `id`, then a fresh pair on a fresh pipe.
    /// The pipe first: with none, the old pair stays as it is and the caller tries again.
    fn restart_pair(&mut self, id: &str, logged: bool, why: &str) -> Result<Kept, String> {
        let pipe = self.pipe(logged)?;
        self.respawned.push(id.into());
        let _ = s6::control(&self.dir(id), "dx");
        self.wait_gone(id, 15_000);
        if logged {
            let _ = s6::control(&self.dir(&format!("{id}/log")), "dx");
            self.wait_gone(&format!("{id}/log"), 5_000);
        }
        self.pairs.remove(id);
        self.fresh(id, pipe)?;
        // The fresh service supervisor reads ./down: if the service was wanted up, ask again.
        Ok(Kept::PairRestarted(why.into()))
    }

    /// The pipe of a logged pair; None without a logger.
    fn pipe(&self, logged: bool) -> Result<Option<(PipeReader, PipeWriter)>, String> {
        logged.then(|| (self.make_pipe)().map_err(|e| format!("pipe: {e}"))).transpose()
    }

    fn fresh(&mut self, id: &str, pipe: Option<(PipeReader, PipeWriter)>) -> Result<(), String> {
        self.pairs.insert(id.into(), Pair {
            svc: Sup { name: id.into(), pid: None, child: None, respawn_at: 0.0 },
            log: pipe.is_some().then(|| Sup { name: format!("{id}/log"), pid: None, child: None, respawn_at: 0.0 }),
            pipe,
            adopted: false,
            draining: false,
        });
        self.spawn_missing(id)
    }
}

impl Keeper for S6Keeper {
    fn backend(&self) -> &'static str {
        "s6-supervise"
    }

    fn keep(&mut self, id: &str, logged: bool) -> Result<Kept, String> {
        // Kept again (a failed shutdown, a row added back): a later release sends its exit afresh.
        self.exiting.remove(id);
        match self.pairs.get(id).map(|p| p.draining) {
            Some(false) => return Ok(Kept::Adopted),
            // Half retired (its service supervisor left, its logger was told to exit): not adoptable. Forget it and go on
            // as for a dir with no pair (restart the pair when the logger is still there, else a fresh one).
            Some(true) => {
                if let Some(mut p) = self.pairs.remove(id) {
                    for s in std::iter::once(&mut p.svc).chain(p.log.iter_mut()) {
                        if let Some(c) = s.child.as_mut() {
                            let _ = reap(c);
                        }
                    }
                }
            }
            None => {}
        }
        let svc_ok = s6::svok(&self.dir(id));
        let log_ok = logged && s6::svok(&self.dir(&format!("{id}/log")));
        if svc_ok && (log_ok || !logged) {
            self.pairs.insert(id.into(), Pair {
                svc: Sup { name: id.into(), pid: None, child: None, respawn_at: 0.0 },
                log: logged.then(|| Sup { name: format!("{id}/log"), pid: None, child: None, respawn_at: 0.0 }),
                pipe: None,
                adopted: true,
                draining: false,
            });
            self.adopted.push(id.into());
            return Ok(Kept::Adopted);
        }
        if svc_ok || log_ok {
            let why = if svc_ok { "its logger's supervisor is gone" } else { "its service supervisor is gone" };
            return self.restart_pair(id, logged, why);
        }
        let pipe = self.pipe(logged)?;
        self.fresh(id, pipe)?;
        self.spawned.push(id.into());
        Ok(Kept::Spawned)
    }

    fn tick(&mut self) -> Vec<String> {
        let now = sys::now_ms();
        let mut out = Vec::new();
        let mut broken_adopted = Vec::new();
        for (id, p) in &mut self.pairs {
            if self.exiting.contains(id) {
                continue;
            }
            for s in std::iter::once(&mut p.svc).chain(p.log.iter_mut()) {
                if let (Some(pid), Some(c)) = (s.pid, s.child.as_mut()) {
                    if let Some(st) = reap(c) {
                        out.push(format!("keeper: s6-supervise {} (pid {pid}) died (wait status {st}); respawning in 1 s", s.name));
                        s.pid = None;
                        s.child = None;
                        s.respawn_at = now + 1000.0;
                    }
                }
            }
            if p.adopted {
                let svc_ok = s6::svok(&self.scan.join(id));
                let log_ok = p.log.is_none() || s6::svok(&self.scan.join(format!("{id}/log")));
                if !(svc_ok && log_ok) {
                    broken_adopted.push((id.clone(), p.log.is_some()));
                }
            }
        }
        for (id, logged) in broken_adopted {
            out.push(format!("keeper: a supervisor of adopted {id} died; its pipe cannot be recovered, restarting the pair"));
            if let Err(e) = self.restart_pair(&id, logged, "adopted supervisor died") {
                out.push(format!("keeper: {id}: {e}"));
            }
        }
        let due: Vec<String> = self
            .pairs
            .iter()
            .filter(|(id, _)| !self.exiting.contains(*id))
            .filter(|(_, p)| !p.adopted && std::iter::once(&p.svc).chain(p.log.iter()).any(|s| s.pid.is_none() && s.respawn_at <= now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if let Err(e) = self.spawn_missing(&id) {
                out.push(format!("keeper: respawn {id}: {e}"));
            } else {
                self.respawned.push(id.clone());
            }
        }
        out
    }

    fn up(&self, id: &str) -> Result<(), String> {
        s6::control(&self.dir(id), "U")
    }
    fn down(&self, id: &str) -> Result<(), String> {
        s6::control(&self.dir(id), "D")
    }
    fn once(&self, id: &str) -> Result<(), String> {
        s6::control(&self.dir(id), "o")
    }
    fn restart(&self, id: &str) -> Result<(), String> {
        // Only `d` arms s6's kill timer (`r` is one signal), and `u` then wants the service up again.
        let wanted = self.status(id).is_some_and(|s| s.want_up);
        s6::control(&self.dir(id), if wanted { "du" } else { "r" })
    }
    fn status(&self, id: &str) -> Option<SvStatus> {
        s6::read_status(&self.dir(id))
    }
    fn is_kept(&self, id: &str) -> bool {
        self.pairs.contains_key(id)
    }

    /// Every id at once: `dx` to each service supervisor, ONE wait of `wait_ms` for all of them, then the loggers
    /// the same way (`LOG_WAIT_MS`; none when `wait_ms` is 0: a tick's retry looks once and never blocks). Review round
    /// 5 (Astra #13, 2026-12-14): with `keep_failed`, a logger still there at the end keeps its pair (`draining`) and
    /// is reported each time until it goes; before, the pair was removed anyway, so the next retry found no logger to
    /// wait for and the row was retired with its logger alive. The retry also waited a hard-coded 5 s. Review round 3, Astra #28 (2026-12-14): before, `release` ignored whether the supervisor
    /// left (`wait_gone`'s result was dropped) and shutdown released the rows one after another, up to 20 s each.
    /// A supervisor that is still there at the end is an error; one that was already gone is not.
    fn release_all(&mut self, ids: &[String], wait_ms: u64, keep_failed: bool) -> Vec<(String, String)> {
        let mut errs: BTreeMap<String, String> = BTreeMap::new();
        let wait_all = |names: &[String], ms: u64, scan: &Path| -> Vec<String> {
            let end = sys::now_ms() + ms as f64;
            loop {
                let left: Vec<String> = names.iter().filter(|n| s6::svok(&scan.join(n))).cloned().collect();
                if left.is_empty() || sys::now_ms() >= end {
                    return left;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        for id in ids {
            if !self.exiting.insert(id.clone()) {
                continue; // sent before: only look again (see `exiting`)
            }
            if let Err(e) = s6::control(&self.dir(id), "dx") {
                if s6::svok(&self.dir(id)) {
                    errs.insert(id.clone(), e);
                    self.exiting.remove(id);
                }
            }
        }
        let left = wait_all(ids, wait_ms, &self.scan);
        for id in &left {
            errs.entry(id.clone()).or_insert_with(|| format!("its s6-supervise did not exit within {wait_ms} ms (the service may still be running)"));
        }
        // `keep_failed`: a row whose service supervisor is still there keeps its pair, its pipe and its logger, so the
        // caller can go on keeping it (a failed shutdown). Otherwise (a row leaving the registry) it is forgotten.
        let ids: Vec<String> = ids.iter().filter(|id| !(keep_failed && left.contains(id))).cloned().collect();
        // Drop Bold's pipe ends first, so the logger sees EOF once the service side is gone.
        for id in &ids {
            if let Some(p) = self.pairs.get_mut(id) {
                p.pipe = None;
            }
        }
        // By its FIFO, not by our pair: a row that left the registry while the supervisor was down has no pair here, and
        // its logger's supervisor would start s6-log again each second until a reboot.
        let logs: Vec<String> = ids.iter().map(|id| format!("{id}/log")).filter(|l| s6::svok(&self.dir(l))).collect();
        for l in &logs {
            let id = l.trim_end_matches("/log");
            // Sent once: a draining pair's logger was told before.
            if !self.pairs.get(id).is_some_and(|p| p.draining) {
                let _ = s6::control(&self.dir(l), "dx");
            }
        }
        let log_wait = if wait_ms == 0 { 0 } else { LOG_WAIT_MS };
        let log_left = wait_all(&logs, log_wait, &self.scan);
        for l in &log_left {
            let id = l.trim_end_matches("/log").to_string();
            errs.entry(id).or_insert_with(|| format!("its logger's s6-supervise has not exited (waited {log_wait} ms)"));
        }
        for id in &ids {
            if keep_failed && log_left.contains(&format!("{id}/log")) {
                if let Some(p) = self.pairs.get_mut(id) {
                    p.draining = true; // kept, and still in `exiting`: `tick` does not respawn it
                }
                continue;
            }
            self.exiting.remove(id);
            if let Some(mut p) = self.pairs.remove(id) {
                for s in std::iter::once(&mut p.svc).chain(p.log.iter_mut()) {
                    if let Some(c) = s.child.as_mut() {
                        let _ = reap(c);
                    }
                }
            }
        }
        errs.into_iter().collect()
    }

    fn counts(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        (self.adopted.clone(), self.spawned.clone(), self.respawned.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// The `supervise/control` FIFO of `name` under `scan`, with no reader: a supervisor that is not running.
    fn control_fifo(scan: &Path, name: &str) -> PathBuf {
        let sup = scan.join(name).join("supervise");
        std::fs::create_dir_all(&sup).unwrap();
        let fifo = sup.join("control");
        assert!(Command::new("/usr/bin/mkfifo").arg(&fifo).status().unwrap().success());
        fifo
    }

    /// A fake s6-supervise for `name`: its own process holds the control FIFO open for reading (what `s6::svok` asks)
    /// and copies each byte it reads to its stdout. It is a process of its own, as the real one is: a reader held in
    /// this test process is copied into any child another test spawns at that moment, and that copy kept the FIFO
    /// "running" for up to 2 ms after the test dropped it (the flake of 2026-12-21). Dropping it is the supervisor
    /// exiting: killed and reaped, so no reader is left.
    struct FakeSup {
        child: std::process::Child,
        out: std::process::ChildStdout,
        fifo: PathBuf,
    }

    impl FakeSup {
        fn start(scan: &Path, name: &str) -> FakeSup {
            let fifo = control_fifo(scan, name);
            let mut child = Command::new("/bin/sh")
                .args(["-c", "exec 3<>\"$1\" || exit 1; echo ready; exec /bin/cat <&3", "sh"])
                .arg(&fifo)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut out = child.stdout.take().unwrap();
            let mut ready = [0u8; 6];
            out.read_exact(&mut ready).unwrap();
            assert_eq!(&ready, b"ready\n", "the fake supervisor holds its FIFO");
            FakeSup { child, out, fifo }
        }

        /// The next `n` bytes the supervisor was sent, in order (it blocks until they are there).
        fn next(&mut self, n: usize) -> String {
            let mut b = vec![0u8; n];
            self.out.read_exact(&mut b).unwrap();
            String::from_utf8_lossy(&b).into_owned()
        }

        /// Nothing was sent since the last `next`: a marker written now is the next thing the supervisor reads.
        fn nothing_more(&mut self) -> bool {
            std::fs::OpenOptions::new().write(true).open(&self.fifo).unwrap().write_all(b"##").unwrap();
            self.next(2) == "##"
        }
    }

    impl Drop for FakeSup {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn pair(id: &str) -> Pair {
        Pair {
            svc: Sup { name: id.into(), pid: None, child: None, respawn_at: 0.0 },
            log: Some(Sup { name: format!("{id}/log"), pid: None, child: None, respawn_at: 0.0 }),
            pipe: None,
            adopted: false,
            draining: false,
        }
    }

    #[test]
    fn a_pair_that_got_no_pipe_is_kept_and_restarted_at_a_later_tick() {
        let scan = std::env::temp_dir().join(format!("bold-keeper-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scan);
        let mut k = S6Keeper::new(&scan, Path::new("/nonexistent"));
        // An adopted pair whose logger died; its service supervisor lives.
        let mut svc = FakeSup::start(&scan, "a");
        control_fifo(&scan, "a/log");
        k.pairs.insert("a".into(), Pair { adopted: true, ..pair("a") });
        k.make_pipe = || Err(std::io::Error::from_raw_os_error(24)); // EMFILE
        assert!(k.tick().iter().any(|l| l.contains("os error 24")));
        assert!(k.is_kept("a"), "still a pair, so the next tick tries again");
        assert!(svc.nothing_more(), "the service is not stopped for a pair that cannot be made");
        assert!(k.respawned.is_empty());
        // Descriptors are free again.
        drop(svc);
        k.make_pipe = std::io::pipe;
        k.tick();
        assert!(k.pairs.get("a").is_some_and(|p| !p.adopted && p.pipe.is_some()), "a fresh pair");
        let _ = std::fs::remove_dir_all(&scan);
    }

    /// Review round 5 (Astra #13, 2026-12-14): a row leaves the registry; its service supervisor exits, its logger's
    /// takes longer. The retirement must keep waiting for the logger until it goes, and a tick's retry (wait 0) must
    /// not block. Red on the old code: the first call removed the pair, so the retry reported nothing (the row was
    /// retired with its logger alive), and each call blocked a hard-coded 5 s for the logger.
    #[test]
    fn a_slow_logger_is_waited_for_until_it_goes_and_a_retry_never_blocks() {
        let scan = std::env::temp_dir().join(format!("bold-keeper-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scan);
        let mut k = S6Keeper::new(&scan, Path::new("/nonexistent"));
        // "a": its service supervisor is already gone (a FIFO with no reader); its logger is still there.
        control_fifo(&scan, "a");
        let mut log = FakeSup::start(&scan, "a/log");
        k.pairs.insert("a".into(), pair("a"));
        // "b", the negative control: both supervisors gone; forgotten at once, no error.
        control_fifo(&scan, "b");
        control_fifo(&scan, "b/log");
        k.pairs.insert("b".into(), pair("b"));
        let ids = vec!["a".to_string(), "b".to_string()];
        let t0 = std::time::Instant::now();
        let failed = k.release_all(&ids, 0, true);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "a retry blocked {:?}", t0.elapsed());
        assert_eq!(failed.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["a"], "{failed:?}");
        assert!(!k.is_kept("b"), "negative control: a row whose supervisors left is forgotten");
        assert_eq!(log.next(2), "dx");
        // The next tick's retry: the logger is still there, so the row is still pending, and its `dx` is not sent again.
        let failed = k.release_all(&ids[..1], 0, true);
        assert_eq!(failed.len(), 1, "the logger was forgotten while it is still alive");
        assert!(k.is_kept("a") && k.exiting.contains("a"));
        assert!(log.nothing_more(), "the logger's exit is sent once");
        // Marked half retired: `keep` (the row added back) does not adopt it, and `tick` does not respawn it.
        assert_eq!(k.pairs.get("a").map(|p| p.draining), Some(true));
        // The logger exits: the retry succeeds and the pair is forgotten.
        drop(log);
        assert!(k.release_all(&ids[..1], 0, true).is_empty());
        assert!(!k.is_kept("a") && !k.exiting.contains("a"));
        // "c" left the registry while the supervisor was down: this keeper has no pair for it, and its logger must go too.
        control_fifo(&scan, "c");
        let mut log = FakeSup::start(&scan, "c/log");
        assert_eq!(k.release_all(&["c".to_string()], 0, true).len(), 1);
        assert_eq!(log.next(2), "dx");
        drop(log);
        assert!(k.release_all(&["c".to_string()], 0, true).is_empty());
        let _ = std::fs::remove_dir_all(&scan);
    }
}
