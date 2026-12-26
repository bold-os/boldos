//! The guard's slow work, off the supervisor's request thread.
//!
//! The main loop serves `svc stop` and runs the tick on one thread. A tick that spawned `ioreg` (3 s) or
//! 16 `taskpolicy` calls (2 s each) held a stop for up to ~38 s. Now those spawns run on ONE worker thread:
//! the tick queues a job and returns; it reads the result at the next tick. The memory decision never
//! comes here: it stays first in the tick and spawns nothing.
//!
//! - The volume counter (`ioreg`): at most one read in flight. The tick takes the latest finished value.
//! - `taskpolicy -b|-B -p <pid>`: jobs go in a bounded queue; a job over the queue cap is refused (`policy` is
//!   false) and counted, and the guard queues it again at a later tick.
//! - Every spawn has its own time limit, and a job has a budget: the pids past it are answered `NotRun`.
//! - Each process is named by (pid, start time) and answered (review round 3, Astra #29, 2026-12-14): `Gone` when
//!   the pid no longer has that start time (nothing is run), `Done` only when `pbi_flags` reads the wanted
//!   `EXT_DARWINBG` bit after the call, else `Failed`. The guard takes the answers with `take_policy`. Before, a job
//!   named bare pids, nothing came back, and the guard counted a refused or failed job as done.
//!
//! Test hooks (the integration test makes the spawns slow): `BOLD_TEST_IOREG` and `BOLD_TEST_TASKPOLICY`
//! name a program to run in place of `/usr/sbin/ioreg` and `/usr/sbin/taskpolicy`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Jobs waiting for the worker. A job is one row's pids (at most `MAX_TASKPOLICY_PER_TICK`) or one volume read.
const QUEUE_MAX: usize = 32;
/// One `ioreg` read and one `taskpolicy` call: the limit on each spawn.
const IOREG_LIMIT: Duration = Duration::from_secs(3);
const POLICY_LIMIT: Duration = Duration::from_secs(2);
/// The time budget of one `taskpolicy` job: past it, the rest of its pids are skipped.
const JOB_BUDGET: Duration = Duration::from_secs(10);

enum Job {
    Volume,
    Policy { row: String, on: bool, targets: Vec<(i32, u64)> },
}

/// The worker's answer for one process of a policy job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `pbi_flags` reads the wanted background bit after the call.
    Done,
    /// The pid no longer has the start time the job named: nothing was run.
    Gone,
    /// The call ran (or could not) and the bit is not as wanted.
    Failed,
    /// Past the job's time budget: not tried.
    NotRun,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyDone {
    pub row: String,
    pub on: bool,
    pub target: (i32, u64),
    pub outcome: Outcome,
}

/// One process: check its identity, run `taskpolicy`, read the bit back.
fn apply_policy(taskpolicy: &std::path::Path, on: bool, (pid, start): (i32, u64)) -> Outcome {
    if crate::sys::start_time_us(pid) != Some(start) {
        return Outcome::Gone;
    }
    let mut c = std::process::Command::new(taskpolicy);
    c.args([if on { "-b" } else { "-B" }, "-p", &pid.to_string()]);
    let _ = bounded_output(c, POLICY_LIMIT);
    if crate::sys::start_time_us(pid) != Some(start) {
        return Outcome::Gone;
    }
    match crate::sys::pbi_flags(pid) {
        Some(f) if (f & crate::guard::EXT_DARWINBG != 0) == on => Outcome::Done,
        _ => Outcome::Failed,
    }
}

#[derive(Default)]
struct Shared {
    /// A volume read is queued or running.
    busy: bool,
    /// A finished read the tick has not taken.
    ready: Option<u64>,
    /// Bytes the processes' counters explained since the last read that was taken.
    observed: u64,
    /// Answers of policy jobs the tick has not taken.
    policy: Vec<PolicyDone>,
}

pub struct Slow {
    ioreg: PathBuf,
    tx: SyncSender<Job>,
    shared: Arc<Mutex<Shared>>,
    /// Jobs dropped because the queue was full.
    dropped: Arc<AtomicU64>,
}

/// How a bounded command ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    /// It exited: whether with status 0 and all of its stdout (at most 16 MiB), and that stdout.
    Exited { ok: bool, out: String },
    /// Past the limit: killed and reaped.
    TimedOut,
    /// It could not be started.
    NotRun,
}

/// Run a fixed command with a time limit, stdin and stderr closed (`bold_proto::exec::run`). Past the limit the child
/// is killed and reaped on a thread of its own: a child stuck in the kernel (a wedged volume) does not die on
/// SIGKILL, and a `wait` here would hold this worker for as long.
fn run_limited(c: std::process::Command, limit: Duration) -> Ran {
    let opts = bold_proto::exec::Opts { cap: 16 << 20, stderr: false, reap_detached: true, ..Default::default() };
    let o = bold_proto::exec::run(c, limit, opts);
    if o.spawn_error.is_some() {
        Ran::NotRun
    } else if o.timed_out {
        Ran::TimedOut
    } else {
        Ran::Exited { ok: o.code == Some(0) && !o.stdout_cut, out: o.stdout }
    }
}

/// Run a fixed command with a time limit; its stdout on exit 0.
fn bounded_output(c: std::process::Command, limit: Duration) -> Option<String> {
    match run_limited(c, limit) {
        Ran::Exited { ok: true, out } => Some(out),
        _ => None,
    }
}

/// The internal disk's written-bytes counter: `ioreg` (see `guard::parse_ioreg_writes`), or None. Tests only
/// (`BOLD_TEST_GUARD_VOLUME_FILE`): a file holding the counter is read instead. Blocks: call it from a thread of its own.
pub fn read_volume(ioreg: &std::path::Path) -> Option<u64> {
    if let Some(f) = std::env::var_os("BOLD_TEST_GUARD_VOLUME_FILE") {
        return std::fs::read_to_string(f).ok()?.trim().parse().ok();
    }
    let mut c = std::process::Command::new(ioreg);
    c.args(crate::guard::IOREG_ARGS).arg("-w0");
    bounded_output(c, IOREG_LIMIT).and_then(|t| crate::guard::parse_ioreg_writes(&t))
}

impl Slow {
    pub fn ioreg(&self) -> &std::path::Path {
        &self.ioreg
    }

    /// Start the worker. `ioreg` and `taskpolicy` are the programs to run (the real paths, or a test hook).
    pub fn new(ioreg: PathBuf, taskpolicy: PathBuf) -> Slow {
        let (tx, rx) = sync_channel::<Job>(QUEUE_MAX);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let dropped = Arc::new(AtomicU64::new(0));
        let sh = shared.clone();
        let ioreg_path = ioreg.clone();
        let _ = std::thread::Builder::new().name("guard-slow".into()).spawn(move || {
            for job in rx {
                match job {
                    Job::Volume => {
                        let v = read_volume(&ioreg);
                        if let Ok(mut s) = sh.lock() {
                            s.busy = false;
                            if v.is_some() {
                                s.ready = v;
                            }
                        }
                    }
                    Job::Policy { row, on, targets } => {
                        let end = Instant::now() + JOB_BUDGET;
                        for target in targets {
                            let outcome = if Instant::now() >= end { Outcome::NotRun } else { apply_policy(&taskpolicy, on, target) };
                            if let Ok(mut s) = sh.lock() {
                                s.policy.push(PolicyDone { row: row.clone(), on, target, outcome });
                            }
                        }
                    }
                }
            }
        });
        Slow { ioreg: ioreg_path, tx, shared, dropped }
    }

    /// Queue a `taskpolicy` job for `targets` (pid, start time) of `row`. False when the queue is full (the job is
    /// refused and counted: nothing of it is in flight).
    pub fn policy(&self, row: &str, on: bool, targets: Vec<(i32, u64)>) -> bool {
        if targets.is_empty() {
            return true;
        }
        match self.tx.try_send(Job::Policy { row: row.to_string(), on, targets }) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// The answers of policy jobs since the last call.
    pub fn take_policy(&self) -> Vec<PolicyDone> {
        self.shared.lock().map(|mut s| std::mem::take(&mut s.policy)).unwrap_or_default()
    }

    /// One guard tick of the volume signal. `observed` is what the processes' counters explained this tick.
    /// Queues a read when none is in flight. Returns `(volume, observed since the last returned read)` when a
    /// read finished since the last call: the caller's delta between two returned volumes then spans the same
    /// interval as the observed bytes it is compared with.
    pub fn volume_step(&self, observed: u64) -> Option<(u64, u64)> {
        let mut s = self.shared.lock().ok()?;
        s.observed = s.observed.saturating_add(observed);
        let out = s.ready.take().map(|v| (v, std::mem::take(&mut s.observed)));
        if !s.busy {
            s.busy = true;
            if self.tx.try_send(Job::Volume).is_err() {
                s.busy = false;
            }
        }
        out
    }

    /// Forget the volume signal (memory is at warn or worse: no read is wanted, and the baseline is gone).
    pub fn volume_reset(&self) {
        if let Ok(mut s) = self.shared.lock() {
            s.ready = None;
            s.observed = 0;
        }
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

// ── the disk wear worker (wear.rs, docs/parts/guard.md) ────────────────────────────────────────────
//
// Its own thread, not the guard's: a `diskutil` or `smartctl` call may take seconds, and the guard's volume reads and
// `taskpolicy` calls must never wait behind one. At most one counter read and one health read per disk in flight.

/// One `ioreg` read of the block devices.
const WEAR_IOREG_LIMIT: Duration = Duration::from_secs(5);
/// One `diskutil info -plist <disk>`.
const DISKUTIL_LIMIT: Duration = Duration::from_secs(10);
/// One `smartctl -j -a /dev/<disk>`.
const SMARTCTL_LIMIT: Duration = Duration::from_secs(20);
/// Wear jobs waiting (a counter read and a few disks' health reads).
const WEAR_QUEUE_MAX: usize = 8;

enum WearJob {
    Disks,
    Health { id: String, bsd: String },
}

/// The answer of one health read.
#[derive(Clone, Debug, PartialEq)]
pub struct HealthDone {
    pub id: String,
    pub health: Option<crate::wear::Health>,
    /// Why there is no reading ("no SMART: ..."), or "".
    pub note: String,
    /// A tool ran past its limit: the next read of this disk backs off (`wear::SMART_BACKOFF_MS`).
    pub timed_out: bool,
}

#[derive(Default)]
struct WearShared {
    disks_busy: bool,
    disks: Option<Vec<crate::wear::Sample>>,
    health_busy: std::collections::BTreeSet<String>,
    health: Vec<HealthDone>,
}

pub struct WearWorker {
    tx: SyncSender<WearJob>,
    shared: Arc<Mutex<WearShared>>,
}

/// Read one disk's health: `diskutil info -plist <bsd>` (the NVMe health log on Apple silicon), then, when it has
/// none and `smartctl` is installed, `smartctl -j -a /dev/<bsd>` (its exit status is a bit mask: the JSON is read
/// whatever it is). Never a volume, never a mount: only the whole-disk device.
pub fn read_health(diskutil: &std::path::Path, smartctl: Option<&std::path::Path>, id: &str, bsd: &str) -> HealthDone {
    read_health_within(diskutil, smartctl, id, bsd, (DISKUTIL_LIMIT, SMARTCTL_LIMIT))
}

fn read_health_within(diskutil: &std::path::Path, smartctl: Option<&std::path::Path>, id: &str, bsd: &str, limits: (Duration, Duration)) -> HealthDone {
    let done = |health, note: &str, timed_out| HealthDone { id: id.to_string(), health, note: note.to_string(), timed_out };
    if !crate::wear::bsd_ok(bsd) {
        return done(None, "no SMART: not a whole-disk name", false);
    }
    let mut c = std::process::Command::new(diskutil);
    c.args(["info", "-plist", bsd]);
    let now = crate::sys::now_ms();
    let health = match run_limited(c, limits.0) {
        Ran::Exited { ok: true, out } => crate::wear::parse_diskutil(&out, now),
        Ran::TimedOut => return done(None, "no SMART: diskutil info timed out (next try in 6 h)", true),
        _ => None,
    };
    if let Some(h) = health {
        return done(Some(h), "", false);
    }
    let Some(sc) = smartctl else {
        return done(None, "no SMART: diskutil has no health log for it and smartctl is not installed", false);
    };
    let mut c = std::process::Command::new(sc);
    c.args(["-j", "-a", &format!("/dev/{bsd}")]);
    match run_limited(c, limits.1) {
        Ran::Exited { out, .. } => match crate::wear::parse_smartctl(&out, crate::sys::now_ms()) {
            Some(h) => done(Some(h), "", false),
            None => done(None, "no SMART: smartctl could not read it (a USB bridge often hides SMART)", false),
        },
        Ran::TimedOut => done(None, "no SMART: smartctl timed out (next try in 6 h)", true),
        Ran::NotRun => done(None, "no SMART: smartctl did not start", false),
    }
}

impl WearWorker {
    /// Start the worker. `ioreg`, `diskutil`: the programs (the real paths, or test hooks); `smartctl`: when installed.
    pub fn new(ioreg: PathBuf, diskutil: PathBuf, smartctl: Option<PathBuf>) -> WearWorker {
        let (tx, rx) = sync_channel::<WearJob>(WEAR_QUEUE_MAX);
        let shared = Arc::new(Mutex::new(WearShared::default()));
        let sh = shared.clone();
        let _ = std::thread::Builder::new().name("disk-wear".into()).spawn(move || {
            for job in rx {
                match job {
                    WearJob::Disks => {
                        let mut c = std::process::Command::new(&ioreg);
                        c.args(crate::wear::IOREG_ARGS);
                        let got = bounded_output(c, WEAR_IOREG_LIMIT).map(|t| crate::wear::parse_ioreg_disks(&t));
                        if let Ok(mut s) = sh.lock() {
                            s.disks_busy = false;
                            if got.is_some() {
                                s.disks = got;
                            }
                        }
                    }
                    WearJob::Health { id, bsd } => {
                        let d = read_health(&diskutil, smartctl.as_deref(), &id, &bsd);
                        if let Ok(mut s) = sh.lock() {
                            s.health_busy.remove(&id);
                            s.health.push(d);
                        }
                    }
                }
            }
        });
        WearWorker { tx, shared }
    }

    /// Queue a counter read unless one is in flight.
    pub fn sample(&self) {
        let Ok(mut s) = self.shared.lock() else { return };
        if !s.disks_busy {
            s.disks_busy = self.tx.try_send(WearJob::Disks).is_ok();
        }
    }

    /// The counter read that finished since the last call.
    pub fn take_disks(&self) -> Option<Vec<crate::wear::Sample>> {
        self.shared.lock().ok()?.disks.take()
    }

    /// Queue a health read of one disk unless one for it is in flight. True when queued.
    pub fn health(&self, id: &str, bsd: &str) -> bool {
        let Ok(mut s) = self.shared.lock() else { return false };
        if s.health_busy.contains(id) {
            return false;
        }
        let ok = self.tx.try_send(WearJob::Health { id: id.to_string(), bsd: bsd.to_string() }).is_ok();
        if ok {
            s.health_busy.insert(id.to_string());
        }
        ok
    }

    /// The health reads that finished since the last call.
    pub fn take_health(&self) -> Vec<HealthDone> {
        self.shared.lock().map(|mut s| std::mem::take(&mut s.health)).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(name: &str, body: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bold-slow-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let p = d.join("tool");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn a_slow_taskpolicy_and_a_slow_ioreg_do_not_hold_the_tick() {
        let slow = script("slow", "sleep 5");
        let w = Slow::new(slow.clone(), slow);
        let t0 = Instant::now();
        assert!(w.policy("r", true, (1..=16).map(|p| (p, 0)).collect()));
        assert_eq!(w.volume_step(100), None, "no read has finished yet");
        assert_eq!(w.volume_step(100), None, "and a second call does not queue another or wait");
        assert!(t0.elapsed() < Duration::from_millis(500), "the tick returned in {:?}", t0.elapsed());
    }

    /// Negative control: asked inline (the old way) the same slow tool holds the caller for its whole time.
    #[test]
    fn the_same_slow_tool_run_inline_holds_the_caller() {
        let slow = script("inline", "sleep 1");
        let t0 = Instant::now();
        let c = std::process::Command::new(&slow);
        let _ = bounded_output(c, Duration::from_secs(3));
        assert!(t0.elapsed() >= Duration::from_millis(900), "inline took {:?}", t0.elapsed());
    }

    #[test]
    fn the_volume_result_comes_back_at_a_later_tick_with_the_observed_bytes() {
        let ioreg = script("ioreg", "echo '+-o IOBlockStorageDriver  <class IOBlockStorageDriver>'; echo '\"Statistics\" = {\"Bytes (Write)\"=4096,\"Bytes (Read)\"=1}'; echo '\"IOMediaIcon\" = {\"IOBundleResourceFile\"=\"Internal.icns\"}'");
        let w = Slow::new(ioreg, PathBuf::from("/usr/bin/true"));
        assert_eq!(w.volume_step(10), None);
        let got = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(50));
            w.volume_step(5)
        });
        let (vol, obs) = got.expect("the read finished");
        assert_eq!(vol, 4096);
        assert!(obs >= 15, "observed bytes since the last read are summed: {obs}");
        w.volume_reset();
        assert_eq!(w.volume_step(1), None);
    }

    const DU: &str = include_str!("fixtures/diskutil-info-internal.plist");
    const SC: &str = include_str!("fixtures/smartctl-nvme-synthetic.json");

    fn fixture_tool(name: &str, text: &str, exit: i32) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bold-slow-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        std::fs::write(d.join("out"), text).unwrap();
        script(name, &format!("cat '{}'\nexit {exit}", d.join("out").display()))
    }

    #[test]
    fn a_health_read_takes_diskutil_first_then_smartctl() {
        let quick = (Duration::from_secs(3), Duration::from_secs(3));
        let du = fixture_tool("du-ok", DU, 0);
        let h = read_health_within(&du, None, "d1", "disk0", quick);
        assert_eq!(h.health.as_ref().map(|x| x.source.as_str()), Some("diskutil"));
        // diskutil without the health log (a USB bridge): smartctl is asked, and its exit bit mask does not matter.
        let start = DU.find("<key>SMARTDeviceSpecificKeysMayVaryNotGuaranteed</key>").unwrap();
        let end = DU[start..].find("</dict>").unwrap() + start + "</dict>".len();
        let du_bare = fixture_tool("du-bare", &format!("{}{}", &DU[..start], &DU[end..]), 0);
        let sc = fixture_tool("sc", SC, 4);
        let h = read_health_within(&du_bare, Some(&sc), "d1", "disk12", quick);
        assert_eq!(h.health.as_ref().map(|x| x.source.as_str()), Some("smartctl"), "{h:?}");
        // Neither: "no SMART", and not a timeout.
        let h = read_health_within(&du_bare, None, "d1", "disk12", quick);
        assert!(h.health.is_none() && h.note.starts_with("no SMART") && !h.timed_out, "{h:?}");
        let junk = fixture_tool("sc-junk", "{\"smartctl\":{\"exit_status\":2}}", 2);
        let h = read_health_within(&du_bare, Some(&junk), "d1", "disk12", quick);
        assert!(h.health.is_none() && h.note.contains("USB bridge"), "{h:?}");
        // A name that is not a whole disk is never passed to a tool.
        let h = read_health_within(&du, None, "d1", "disk0s1", quick);
        assert!(h.health.is_none());
    }

    /// A part of an answer is no answer: a disk may be in the part that did not come.
    #[test]
    fn a_part_of_the_output_is_no_answer() {
        let sh = |t: &str| {
            let mut c = std::process::Command::new("/bin/sh");
            c.args(["-c", t]);
            c
        };
        assert_eq!(bounded_output(sh("sleep 8 & echo disk0"), Duration::from_secs(10)), None);
        assert_eq!(bounded_output(sh("echo disk0"), Duration::from_secs(10)).as_deref(), Some("disk0\n"));
    }

    #[test]
    fn a_stuck_diskutil_times_out_and_asks_for_a_back_off() {
        let stuck = script("du-stuck", "sleep 30");
        let t0 = Instant::now();
        let h = read_health_within(&stuck, None, "d1", "disk0", (Duration::from_millis(300), Duration::from_millis(300)));
        assert!(h.timed_out && h.health.is_none(), "{h:?}");
        assert!(t0.elapsed() < Duration::from_secs(3), "the worker is not held: {:?}", t0.elapsed());
    }

    #[test]
    fn the_wear_worker_samples_off_the_caller() {
        let dev = include_str!("fixtures/ioreg-blockdevices-captured.txt");
        let ioreg = fixture_tool("wear-ioreg", dev, 0);
        let w = WearWorker::new(ioreg, fixture_tool("wear-du", DU, 0), None);
        w.sample();
        w.sample();
        assert!(w.health("d1", "disk0"));
        assert!(!w.health("d1", "disk0"), "one health read per disk in flight");
        let mut disks = None;
        let mut health = Vec::new();
        for _ in 0..200 {
            disks = disks.or_else(|| w.take_disks());
            health.extend(w.take_health());
            if disks.is_some() && !health.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(disks.expect("the read finished").len(), 1);
        assert_eq!(health.len(), 1);
        assert!(w.health("d1", "disk0"), "free again once answered");
    }

    /// A read-only probe of this Mac's disks (`BOLD_WEAR_LIVE=1 cargo test -p boldos live_wear -- --nocapture`): the
    /// real ioreg and diskutil (and smartctl when installed), one sample, the status view printed. Skipped otherwise.
    #[test]
    fn live_wear_probe_of_this_mac() {
        if std::env::var("BOLD_WEAR_LIVE").as_deref() != Ok("1") {
            return;
        }
        let mut c = std::process::Command::new("/usr/sbin/ioreg");
        c.args(crate::wear::IOREG_ARGS);
        let t0 = Instant::now();
        let disks = crate::wear::parse_ioreg_disks(&bounded_output(c, WEAR_IOREG_LIMIT).expect("ioreg ran"));
        println!("ioreg: {} physical disk(s) in {:?}", disks.len(), t0.elapsed());
        let now = crate::sys::now_ms();
        let mut l = crate::wear::Ledger::default();
        let boot = crate::wear::Boot { id: crate::sys::boot_session().unwrap_or_default(), at_ms: crate::sys::boot_time_ms().unwrap_or(now) };
        l.sample(now, &boot, &disks);
        let sc = crate::wear::find_smartctl();
        println!("smartctl: {sc:?}");
        for b in &mut l.disks {
            let t0 = Instant::now();
            let h = read_health(std::path::Path::new("/usr/sbin/diskutil"), sc.as_deref(), &b.id, &b.bsd);
            println!("{} ({}, {}): health {:?} in {:?}, note {:?}", b.bsd, b.name, b.bus, h.health.as_ref().map(|x| &x.source), t0.elapsed(), h.note);
            match h.health {
                Some(x) => b.set_health(x),
                None => b.smart_note = h.note,
            }
        }
        println!("{}", crate::json::to_pretty(&crate::wear::view(&l, now, &boot, sc.as_deref())));
    }

    fn answers(w: &Slow, n: usize) -> Vec<PolicyDone> {
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(w.take_policy());
            if got.len() >= n {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        got
    }

    /// Review round 3, Astra #29 (2026-12-14): each process of a policy job is answered, by identity, with the bit read back.
    #[test]
    fn a_policy_job_answers_each_process_by_identity() {
        let mut kid = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = kid.id() as i32;
        let start = crate::sys::start_time_us(pid).unwrap();
        let ext = |p: i32| crate::sys::pbi_flags(p).is_some_and(|f| f & crate::guard::EXT_DARWINBG != 0);
        assert!(!ext(pid), "a fresh child is not in the background");
        let w = Slow::new(PathBuf::from("/usr/bin/true"), PathBuf::from(crate::guard::TASKPOLICY));
        // The pid with another start time: Gone, and nothing is run on it.
        assert!(w.policy("r", true, vec![(pid, start + 1)]));
        let a = answers(&w, 1);
        assert_eq!(a, vec![PolicyDone { row: "r".into(), on: true, target: (pid, start + 1), outcome: Outcome::Gone }]);
        assert!(!ext(pid), "a stale identity changes nothing");
        // The real identity: Done, and the bit is set; then lifted.
        assert!(w.policy("r", true, vec![(pid, start)]));
        assert_eq!(answers(&w, 1)[0].outcome, Outcome::Done);
        assert!(ext(pid));
        assert!(w.policy("r", false, vec![(pid, start)]));
        assert_eq!(answers(&w, 1)[0].outcome, Outcome::Done);
        assert!(!ext(pid));
        // A taskpolicy that does nothing (exit 1): Failed, not done.
        let bad = Slow::new(PathBuf::from("/usr/bin/true"), script("tp-fail", "exit 1"));
        assert!(bad.policy("r", true, vec![(pid, start)]));
        assert_eq!(answers(&bad, 1)[0].outcome, Outcome::Failed);
        let _ = kid.kill();
        let _ = kid.wait();
    }

    #[test]
    fn a_full_queue_drops_the_job_and_counts_it() {
        let w = Slow::new(script("q", "sleep 5"), script("q2", "sleep 5"));
        // A process that is there, so the tool runs and holds the worker to the job's budget. With a pid that is gone
        // the worker ends each job at once, and the queue fills only when this thread is the faster one.
        let me = std::process::id() as i32;
        let target = (me, crate::sys::start_time_us(me).unwrap());
        let queued = (0..QUEUE_MAX + 8).filter(|_| w.policy("r", false, vec![target; 5])).count();
        assert!(queued <= QUEUE_MAX + 1, "queued {queued}");
        assert!(w.dropped() >= 7, "dropped {}", w.dropped());
    }
}
