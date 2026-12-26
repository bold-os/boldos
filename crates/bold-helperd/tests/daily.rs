//! The daily disk report (`docs/parts/disk.md`, "The daily report"), with scripted readings in the test owner's home: its
//! gate (due, power, quiet, the preference, a cleanup or an asked report that runs), what it leaves, and that it gives way.

use bold_helperd::contention::Readings;
use bold_helperd::{daily, dailystop, disk, diskbase, Config, Ctx};
use bold_proto::json::{self, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const HOUR: i64 = 3_600_000;
/// The stop flag of the daily report is one for the process, so one test at a time.
static ONE: Mutex<()> = Mutex::new(());

struct Rig {
    _one: MutexGuard<'static, ()>,
    ctx: Ctx,
    root: PathBuf,
}

fn rig(tag: &str) -> Rig {
    let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::env::temp_dir().join(format!("bh-daily-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("state/approvals")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let mut cfg = Config::under(&root, Path::new("/nonexistent"));
    cfg.test_mode = true;
    cfg.owner_uid = Some(4242);
    fs::create_dir_all(root.join("state/test-owner-home/work")).unwrap();
    fs::write(root.join("state/test-owner-home/work/x"), "x").unwrap();
    Rig {
        _one: one,
        ctx: Ctx::open(cfg).unwrap(),
        root,
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn calm() -> Readings {
    Readings {
        disk: Some((500, 1000)),
        load1: Some(1.0),
        cores: Some(10),
        pressure: Some(1),
        ac: Some(true),
        thermal: Some(0),
        low_power: Some(false),
        input_idle_s: Some(3600),
        io_mbs: Some(1.0),
        builders: Some(vec![]),
    }
}

fn busy() -> Readings {
    Readings {
        builders: Some(vec!["cargo".into()]),
        ..calm()
    }
}

impl Rig {
    fn tick(&self, r: &Readings) -> Option<Value> {
        daily::tick(&self.ctx, &|_| r.clone())
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.join("state/disk").join(name)
    }

    fn state(&self) -> Value {
        json::parse(&fs::read_to_string(self.file("daily.json")).unwrap()).unwrap()
    }

    fn why(&self) -> String {
        self.state().str_of("skip").unwrap()
    }

    fn points(&self) -> usize {
        fs::read_to_string(self.file("history.json"))
            .map(|t| t.matches("\"at_ms\"").count())
            .unwrap_or(0)
    }

    /// Move the times in the state and in the history back.
    fn later(&self, by_ms: i64) {
        for f in ["daily.json", "history.json"] {
            let Ok(t) = fs::read_to_string(self.file(f)) else {
                continue;
            };
            let mut v = json::parse(&t).unwrap();
            let back = |v: &mut Value, k: &str| {
                if let Some(t) = v.num_of(k).filter(|t| *t > 0.0) {
                    v.set(k, json::n(t - by_ms as f64));
                }
            };
            for k in ["try_ms", "wait_since_ms"] {
                back(&mut v, k);
            }
            if let Some(Value::Arr(mut ps)) = v.get("points").cloned() {
                ps.iter_mut().for_each(|p| back(p, "at_ms"));
                v.set("points", Value::Arr(ps));
            }
            fs::write(self.file(f), json::to_string(&v)).unwrap();
        }
    }
}

#[test]
fn it_runs_once_a_day_and_leaves_a_point_and_no_delete() {
    let r = rig("day");
    let sm = r.tick(&calm()).expect("no report yet: it is due");
    assert_eq!(sm.str_of("result").as_deref(), Some("done"), "{sm:?}");
    assert_eq!(r.points(), 1);
    assert!(r.file("facts.json").is_file() && !r.file("deletes.jsonl").exists());
    assert!(r.root.join("state/test-owner-home/work/x").is_file());
    r.later(23 * HOUR);
    assert!(r.tick(&calm()).is_none());
    r.later(HOUR);
    assert!(r.tick(&calm()).is_some());
    assert_eq!(r.points(), 2);
    // A report a person asked for counts: the daily one waits a day from it.
    r.later(24 * HOUR);
    disk::report(&r.ctx);
    assert!(r.tick(&calm()).is_none());
    assert_eq!(r.points(), 3);
}

#[test]
fn it_needs_power_and_quiet_and_after_six_hours_only_power() {
    let r = rig("gate");
    let mut battery = calm();
    battery.ac = Some(false);
    assert!(r.tick(&battery).is_none());
    assert_eq!(r.why(), "on battery");
    assert!(r.tick(&busy()).is_none());
    assert_eq!(r.why(), "cargo is running");
    let mut unknown = calm();
    unknown.ac = None;
    assert!(r.tick(&unknown).is_none());
    r.later(daily::MAX_WAIT_S * 1000 + 1);
    // The wait is never a way round the power rule.
    assert!(r.tick(&battery).is_none());
    assert_eq!(r.points(), 0);
    let sm = r.tick(&busy()).expect("waited long enough");
    assert_eq!(sm.field("starved").and_then(Value::as_bool), Some(true));
    // The next day the wait starts again.
    r.later(24 * HOUR);
    assert!(r.tick(&busy()).is_none());
}

/// Only the time with power and no quiet counts as the wait.
#[test]
fn time_on_battery_or_turned_off_is_no_wait_for_quiet() {
    let r = rig("wait");
    let mut battery = calm();
    battery.ac = Some(false);
    assert!(r.tick(&battery).is_none());
    r.later(daily::MAX_WAIT_S * 1000 + 1);
    assert!(r.tick(&busy()).is_none(), "plugged in, and at work");
    let set = |v: &str| {
        let t = format!("{{\"prefs\":{{\"disk.daily-report\":\"{v}\"}}}}\n");
        fs::write(r.root.join("state/decisions.json"), t).unwrap();
    };
    set("off");
    assert!(r.tick(&busy()).is_none());
    r.later(daily::MAX_WAIT_S * 1000 + 1);
    set("on");
    assert!(r.tick(&busy()).is_none(), "turned on, and at work");
    // Negative control: six hours with power and no quiet.
    r.later(daily::MAX_WAIT_S * 1000 + 1);
    assert!(r.tick(&busy()).is_some());
}

#[test]
fn the_preference_turns_it_off() {
    let r = rig("off");
    let set = |v: &str| {
        let t = format!("{{\"prefs\":{{\"disk.daily-report\":\"{v}\"}}}}\n");
        fs::write(r.root.join("state/decisions.json"), t).unwrap();
    };
    set("off");
    assert!(r.tick(&calm()).is_none());
    assert_eq!(
        (r.points(), r.why().as_str()),
        (0, "disk.daily-report is off")
    );
    set("on");
    assert!(r.tick(&calm()).is_some());
}

#[test]
fn it_never_starts_beside_a_cleanup_or_another_report() {
    let r = rig("alone");
    let lock = r
        .ctx
        .try_app_lock(diskbase::LOCK, "t", "disk.clean")
        .unwrap();
    assert!(r.tick(&calm()).is_none());
    assert_eq!(r.why(), "a disk cleanup is running");
    // To give way is for the daily report: another holder of the lock keeps it.
    dailystop::give_way(&r.ctx);
    assert!(r.ctx.app_holder(diskbase::LOCK).is_some());
    drop(lock);
    r.ctx.disk_reports.fetch_add(1, Ordering::SeqCst);
    assert!(r.tick(&calm()).is_none());
    assert_eq!(
        (r.points(), r.why().as_str()),
        (0, "a disk report is running")
    );
    assert!(
        r.ctx.app_holder(diskbase::LOCK).is_none(),
        "the lock is free"
    );
    r.ctx.disk_reports.fetch_sub(1, Ordering::SeqCst);
    assert!(r.tick(&calm()).is_some());
}

/// The real worker program as the daily report's worker. It writes its pid, and it hangs on a simulator record that is a
/// pipe with no writer, until it is killed.
fn hung_worker(r: &mut Rig) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let home = r.root.join("state/test-owner-home");
    let sims = bold_proto::sim::records_dir(&home);
    fs::create_dir_all(&sims).unwrap();
    let pipe = sims.join("01234567-89AB-CDEF-0123-456789ABCDEF.json");
    let made = Command::new("/usr/bin/mkfifo").arg(&pipe).status().unwrap();
    assert!(made.success());
    // A stop that does not work fails the test in a minute: with a writer on the pipe, the worker goes on and ends.
    std::thread::spawn(move || {
        while pipe.exists() {
            std::thread::sleep(Duration::from_secs(60));
            let _ = fs::OpenOptions::new().read(true).write(true).open(&pipe);
        }
    });
    let (exe, pid) = (r.root.join("worker"), r.root.join("worker.pid"));
    let real = env!("CARGO_BIN_EXE_bold-helperd");
    let text = format!(
        "#!/bin/sh\necho $$ > '{0}.new'\nmv '{0}.new' '{0}'\nexec '{real}' \"$@\"\n",
        pid.display()
    );
    fs::write(&exe, text).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    r.ctx.cfg.test_disk_worker = exe;
    pid
}

/// The worker's pid, once it runs.
fn pid_in(file: &Path) -> String {
    let t = Instant::now();
    while !file.is_file() {
        assert!(t.elapsed() < Duration::from_secs(60), "no worker started");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::read_to_string(file).unwrap().trim().to_string()
}

fn alive(pid: &str) -> bool {
    let o = Command::new("/bin/kill").args(["-0", pid]).output();
    o.unwrap().status.success()
}

/// The worker is gone (it is reaped on a thread of its own).
fn gone(pid: &str) {
    let t = Instant::now();
    while alive(pid) {
        assert!(t.elapsed() < Duration::from_secs(20), "the worker lives");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs that failed: the wait counts from the end of the run, not from its start, and doubles with each failure.
#[test]
fn failed_runs_wait_from_their_end_and_longer_each_time() {
    let mut r = rig("fail");
    // A worker that takes 1.5 s to fail.
    let exe = r.root.join("worker");
    fs::write(&exe, "#!/bin/sh\nsleep 1.5\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    r.ctx.cfg.test_disk_worker = exe;
    let start = bold_proto::time::now_ms() as f64;
    let sm = r.tick(&calm()).unwrap();
    assert_eq!(sm.str_of("result").as_deref(), Some("failed"), "{sm:?}");
    let end = r.state().num_of("try_ms").unwrap();
    assert!(end - start >= 1500.0, "stamped {} ms in", end - start);
    r.later(HOUR - 60_000);
    assert!(r.tick(&calm()).is_none());
    r.later(60_000);
    assert!(r.tick(&calm()).is_some(), "an hour after the end");
    // The second failure: two hours.
    r.later(2 * HOUR - 60_000);
    assert!(r.tick(&calm()).is_none());
    r.later(60_000);
    r.ctx.cfg.test_disk_worker = PathBuf::new();
    let sm = r.tick(&calm()).unwrap();
    assert_eq!(sm.str_of("result").as_deref(), Some("done"));
    assert_eq!(r.state().num_of("fails"), Some(0.0));
}

/// `disk clean`, an asked report and a pass at critical free space (`give_way`) end the real worker process, and the lock
/// is free for them.
#[test]
fn it_gives_way() {
    let mut r = rig("way");
    let file = hung_worker(&mut r);
    let r = &r;
    std::thread::scope(|sc| {
        let run = sc.spawn(|| daily::tick(&r.ctx, &|_| calm()));
        let pid = pid_in(&file);
        // Negative control: nothing else ends it.
        std::thread::sleep(Duration::from_millis(300));
        assert!(alive(&pid) && dailystop::running(&r.ctx));
        dailystop::give_way(&r.ctx);
        assert!(!dailystop::running(&r.ctx));
        drop(
            r.ctx
                .try_app_lock(diskbase::LOCK, "t", "disk.clean")
                .unwrap(),
        );
        gone(&pid);
        let sm = run.join().unwrap().unwrap();
        assert_eq!(sm.str_of("result").as_deref(), Some("gave-way"));
    });
    // It is no failure, and it waits an hour.
    assert_eq!(r.state().num_of("fails"), Some(0.0));
    assert!(r.tick(&calm()).is_none());
}

/// One bad power reading does not stop a run.
#[test]
fn one_bad_power_reading_stops_nothing() {
    let mut r = rig("blip");
    let (exe, started) = (r.root.join("worker"), r.root.join("started"));
    let text = format!("#!/bin/sh\n: > '{}'\nsleep 1\nexit 1\n", started.display());
    fs::write(&exe, text).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    r.ctx.cfg.test_disk_worker = exe;
    let blipped = std::sync::atomic::AtomicBool::new(false);
    let read = |_| {
        if started.is_file() && !blipped.swap(true, Ordering::SeqCst) {
            Readings { ac: None, ..calm() }
        } else {
            calm()
        }
    };
    let sm = daily::tick_with(&r.ctx, &read, Duration::from_millis(50)).unwrap();
    assert!(blipped.load(Ordering::SeqCst));
    assert_eq!(sm.str_of("result").as_deref(), Some("failed"), "{sm:?}");
}

/// A run ends when the Mac goes on battery, and when the owner turns the report off.
#[test]
fn it_stops_on_battery_and_when_turned_off() {
    let mut r = rig("stop");
    let file = hung_worker(&mut r);
    let every = Duration::from_millis(50);
    let battery = Readings {
        ac: Some(false),
        ..calm()
    };
    let read = |_| {
        if file.is_file() {
            battery.clone()
        } else {
            calm()
        }
    };
    let sm = daily::tick_with(&r.ctx, &read, every).unwrap();
    assert_eq!(sm.str_of("result").as_deref(), Some("stopped"), "{sm:?}");
    gone(&pid_in(&file));
    assert!(!dailystop::running(&r.ctx));
    fs::remove_file(&file).unwrap();
    r.later(HOUR);
    let decisions = r.root.join("state/decisions.json");
    let read = |_| {
        if file.is_file() {
            fs::write(&decisions, "{\"prefs\":{\"disk.daily-report\":\"off\"}}\n").unwrap();
        }
        calm()
    };
    let sm = daily::tick_with(&r.ctx, &read, every).unwrap();
    assert_eq!(sm.str_of("result").as_deref(), Some("stopped"), "{sm:?}");
    gone(&pid_in(&file));
    assert_eq!(r.state().num_of("fails"), Some(0.0));
}
