//! The daemon: sweeps and passes on a cadence, windows into rows, rows into `cpu.jsonl`, and `status.json`. `Runner` holds
//! the logic and takes its readings as arguments, so a test can feed it fixtures; `daemon` is the loop around it.

use crate::backlog::{Edges, Held};
use crate::hog_store::Hogs;
use crate::ledger::{Clock, Ledger, Why};
use crate::res::Res;
use crate::row::{accounted, ticks_us, Cost, Meta, Row, RowAcc, Storm};
use crate::sweep::{self, Collector, PassData, SweepData};
use crate::{pref, schedule, store, watchdog};
use bold_proto::json::{self, Value};
use bold_proto::{logeln, logln};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The daemon's options (`bold-cpu daemon --state D [--sweep-ms 5000] [--pass-s 30] [--row-s 300] [--rows N]`).
#[derive(Clone, Debug)]
pub struct Opts {
    pub state: PathBuf,
    pub sweep_ms: u64,
    pub pass_s: u64,
    pub row_s: u64,
    /// Stop after this many rows (tests and the live checks).
    pub rows: Option<u64>,
    /// The owner's choices (`decisions.json`), read at each pass for `cpu.ledger`: `off` idles the ledger.
    pub prefs: PathBuf,
    /// The guard's disk view (`disks-status.json`): the host's disk total that the `io` block closes against.
    pub disks: PathBuf,
}

impl Opts {
    pub fn new(state: PathBuf) -> Opts {
        Opts {
            state,
            sweep_ms: 5000,
            pass_s: 30,
            row_s: 300,
            rows: None,
            prefs: Path::new(bold_proto::paths::STATE).join("decisions.json"),
            // The root tree writes it as `ROOT_SUP/disks-status.json` (root, mode 0600): the ledger is a row of that tree.
            disks: Path::new(bold_proto::paths::ROOT_SUP).join("disks-status.json"),
        }
    }
}

/// What the daemon keeps between readings.
pub struct Runner {
    dir: PathBuf,
    hz: u64,
    ncpu: u32,
    root: bool,
    ledger: Ledger,
    acc: RowAcc,
    windows_per_row: u32,
    max_bytes: u64,
    clock: Clock,
    started_ms: u64,
    pub sweeps: u64,
    pub passes: u64,
    pub rows: u64,
    failures: u64,
    last_row_ts: u64,
    sweep_us_max: u64,
    pass_us_max: u64,
    self_ticks_at_row: u64,
    last_window: Value,
    /// What the row in progress has seen of the Mac's trouble (reset when it closes).
    storm: Storm,
    /// The CPU rows that are not on disk yet, and the ones of each resource file (`io.jsonl` and the others).
    cpu_rows: Held,
    res_rows: [Held; 5],
    /// The resource blocks beside CPU (`res`).
    res: Res,
    /// The power-hog rule and its files (`hog_store`).
    hogs: Hogs,
    /// Which of the status file and the daily file are failing.
    edges: Edges,
    /// What the stack lock did at start, for status.json (`null` until it ran).
    mlock: Value,
    /// The `rollup::complete_through` key of the last roll that worked: the rows file is re-read only when it moves.
    rolled_through: Option<u64>,
    /// Rolls that read the rows file (a test counts them).
    pub rolls: u64,
    /// How the last closed row closed against the host's busy time (`last_row` in status.json; `null` before one closed).
    last_row: Value,
}

impl Runner {
    /// `late_ms`: a sweep or pass later than this after the last restarts the baseline (ten pass intervals).
    pub fn new(
        dir: &Path,
        hz: u64,
        ncpu: u32,
        root: bool,
        o: &Opts,
        self_ticks: u64,
        now_ms: u64,
    ) -> Runner {
        let pass_s = o.pass_s.max(1);
        let windows_per_row = u32::try_from(o.row_s.max(1).div_ceil(pass_s))
            .unwrap_or(u32::MAX)
            .max(1);
        // A row's nominal length: the rule calls a row under half of it short.
        let row_ms = u64::from(windows_per_row)
            .saturating_mul(pass_s)
            .saturating_mul(1000);
        Runner {
            dir: dir.to_path_buf(),
            hz,
            ncpu,
            root,
            ledger: Ledger::new(hz, pass_s.saturating_mul(10_000)),
            acc: RowAcc::new(hz),
            windows_per_row,
            max_bytes: store::MAX_BYTES,
            clock: Clock::Eqos,
            started_ms: now_ms,
            sweeps: 0,
            passes: 0,
            rows: 0,
            failures: 0,
            last_row_ts: 0,
            sweep_us_max: 0,
            pass_us_max: 0,
            self_ticks_at_row: self_ticks,
            last_window: Value::Null,
            storm: Storm::default(),
            cpu_rows: Held::new(store::CPU),
            res_rows: store::RESOURCE_FILES.map(Held::new),
            res: Res::new(root, o.disks.clone()),
            hogs: Hogs::new(dir, row_ms, store::MAX_BYTES),
            edges: Edges::default(),
            mlock: Value::Null,
            rolled_through: None,
            rolls: 0,
            last_row: Value::Null,
        }
    }

    /// The owner's `energy.hogs`, as read at a pass.
    pub fn set_hogs(&mut self, on: bool, now_ms: u64) {
        self.hogs.set_on(on, now_ms);
    }

    /// A read that failed (the kernel call answered no).
    pub fn failed(&mut self) {
        self.failures += 1;
    }

    /// A sweep or pass started `lag_ms` after its due time (`schedule::lag_ms`).
    pub fn note_lag(&mut self, lag_ms: u64) {
        let s = Storm {
            lag_ms_max: Some(lag_ms),
            ..Storm::default()
        };
        self.storm = self.storm.max(s);
    }

    /// The host at a pass: the one-minute load average (None when unreadable) and the memory pressure level (0 when
    /// unreadable).
    pub fn note_host(&mut self, load1: Option<f64>, pressure: i32) {
        let s = Storm {
            lag_ms_max: None,
            load1_max_c: load1.map(Storm::centi),
            pressure_max: Some(u32::try_from(pressure).unwrap_or(0)),
            thermal_max: None,
        };
        self.storm = self.storm.max(s);
    }

    /// The thermal pressure level at a pass (None when unreadable: the row then has no `thermal_max` at all).
    pub fn note_thermal(&mut self, level: Option<u32>) {
        let s = Storm {
            thermal_max: level,
            ..Storm::default()
        };
        self.storm = self.storm.max(s);
    }

    /// What the stack lock did at start (status.json `mlock`).
    pub fn set_mlock(&mut self, l: &bold_sys::memlock::Locked) {
        self.mlock = mlock_value(l);
    }

    /// Rows held in memory because they could not be written, and rows dropped from the backlog since start.
    pub fn unwritten(&self) -> (usize, u64) {
        let all = || std::iter::once(&self.cpu_rows).chain(&self.res_rows);
        (
            all().map(Held::unwritten).sum(),
            all().map(Held::dropped).sum(),
        )
    }

    /// A coalition sweep between passes. Returns the row it closed, if a restart closed one.
    pub fn on_sweep(&mut self, d: &SweepData, self_ticks: u64) -> Option<Row> {
        self.sweeps += 1;
        self.sweep_us_max = self.sweep_us_max.max(d.us);
        self.clock = d.sweep.clock;
        let why = self.ledger.sweep(&d.sweep);
        let closed = why.and_then(|w| self.restarted(w, d.sweep.ts_ms, self_ticks));
        self.res.sweep(&d.usage, why.is_some());
        closed
    }

    /// A process pass. Returns the row it closed, if it closed one.
    pub fn on_pass(&mut self, d: &PassData, self_ticks: u64) -> Option<Row> {
        self.sweeps += 1;
        self.passes += 1;
        self.sweep_us_max = self.sweep_us_max.max(d.sweep_us);
        self.pass_us_max = self.pass_us_max.max(d.us);
        self.clock = d.pass.sweep.clock;
        let out = self.ledger.pass(&d.pass);
        let mut closed = out
            .restart
            .and_then(|why| self.restarted(why, d.pass.sweep.ts_ms, self_ticks));
        // After a restart closed the row, so the pass's memory level belongs to the next row.
        self.res.on_pass(d, &self.ledger, out.restart.is_some());
        if let Some(w) = out.window {
            self.last_window = window_summary(&w, self.hz);
            self.acc.add(&w);
            if self.acc.windows >= self.windows_per_row {
                closed = self.flush(self_ticks, w.ts_ms).or(closed);
            }
        }
        self.write_status(d.pass.sweep.ts_ms);
        closed
    }

    /// The baseline restarted: the carry did not survive, so the row in progress is closed here, short.
    fn restarted(&mut self, why: Why, ts_ms: u64, self_ticks: u64) -> Option<Row> {
        if why != Why::Start {
            logln!("bold-cpu: the baseline restarted ({why:?}); the row in progress is closed");
        }
        self.flush(self_ticks, ts_ms)
    }

    /// Close the row in progress: write it, and start the next. None when it holds no window.
    fn flush(&mut self, self_ticks: u64, now_ms: u64) -> Option<Row> {
        if self.acc.is_empty() {
            return None;
        }
        let cost = Cost {
            self_us: ticks_us(self_ticks.saturating_sub(self.self_ticks_at_row), self.hz),
            sweep_us_max: self.sweep_us_max,
            pass_us_max: self.pass_us_max,
        };
        let meta = Meta {
            ncpu: self.ncpu,
            root: self.root,
            clock: self.clock,
            cost,
            storm: self.storm,
        };
        let row = self.acc.finish(meta);
        if self.acc.identity_gap() != 0 || row.identity_gap_ms().abs() > row.identity_slack_ms() {
            logeln!(
                "bold-cpu: the row identity is off: {} ticks, {} ms",
                self.acc.identity_gap(),
                row.identity_gap_ms()
            );
        }
        self.cpu_rows.push(row.to_json());
        self.cpu_rows.flush(&self.dir, self.max_bytes);
        for (file, line) in self.res.take_rows() {
            if let Some(held) = self.res_rows.iter_mut().find(|h| h.file() == file) {
                held.push(line);
            }
        }
        // One file failing does not hold the others.
        for held in &mut self.res_rows {
            held.flush(&self.dir, self.max_bytes);
        }
        if let Some(energy) = self.res.take_energy() {
            self.hogs.on_row(&energy);
        }
        self.rows += 1;
        self.last_row_ts = row.ts_ms;
        self.last_row = last_row_value(&row);
        self.acc = RowAcc::new(self.hz);
        self.sweep_us_max = 0;
        self.pass_us_max = 0;
        self.self_ticks_at_row = self_ticks;
        self.storm = Storm::default();
        self.maybe_roll(now_ms);
        Some(row)
    }

    /// Roll up the days that have ended, but only when a new one has ended since the last roll that worked, and at start.
    /// `roll_complete_days` reads the whole rows file (about 72 ms every 5 minutes, about 12 % of the daemon's cost), and
    /// nothing in it can change between two rows of one day. A roll that failed is tried again at the next row.
    pub fn maybe_roll(&mut self, now_ms: u64) {
        let key = crate::rollup::complete_through(now_ms);
        // The power-hog usuals move once a day too.
        self.hogs.rebuild_if(key, now_ms);
        if self.rolled_through == Some(key) {
            return;
        }
        self.rolls += 1;
        let rolled = crate::rollup::roll_complete_days(&self.dir, now_ms).map(|_| ());
        if rolled.is_ok() {
            self.rolled_through = Some(key);
        }
        self.edges.log(store::DAILY, &rolled, "", "");
    }

    fn write_status(&mut self, ts_ms: u64) {
        let n = |x: u64| json::n(x as f64);
        let (unwritten, dropped) = self.unwritten();
        let mut fields = vec![
            ("v", json::n(1)),
            ("ts", n(ts_ms)),
            ("pid", json::n(std::process::id())),
            ("mode", json::s(if self.root { "root" } else { "user" })),
            ("clock", json::s(self.clock.name())),
            ("ncpu", json::n(self.ncpu)),
            ("started", n(self.started_ms)),
            ("sweeps", n(self.sweeps)),
            ("passes", n(self.passes)),
            ("rows", n(self.rows)),
            ("failures", n(self.failures)),
            ("windows_in_row", json::n(self.acc.windows)),
            ("last_row_ts", n(self.last_row_ts)),
            ("last_window", self.last_window.clone()),
            ("last_row", self.last_row.clone()),
            // The row in progress: what the ledger has seen of the Mac's trouble since the last row closed.
        ];
        fields.extend(self.storm.members());
        fields.extend([
            // Of all rows files: rows held in memory (they could not be written), and rows dropped (the backlog was full).
            ("unwritten", json::n(unwritten as f64)),
            ("dropped", n(dropped)),
            ("mlock", self.mlock.clone()),
            // What the resource blocks could read: the layout of the coalition slots, the host disk total, the jetsam part.
            ("res", self.res.note()),
        ]);
        let v = json::obj(fields);
        let r = store::write_status(&self.dir, &v);
        self.edges.log(store::STATUS, &r, "", "");
    }
}

/// The last closed row in `status.json`: its end, its length, and how it closed against the host's busy time (the
/// `accounted` object of `report`: process, exited and kernel as milliseconds and percent, and `unread`). It has no nested
/// object, so a shell script can cut it out of the status line (`modules/cpu/verify.sh`).
fn last_row_value(row: &Row) -> Value {
    let a = accounted(std::slice::from_ref(row)).to_value();
    let mut fields = vec![
        ("ts", json::n(row.ts_ms as f64)),
        ("dt_ms", json::n(row.dt_ms as f64)),
    ];
    if let Some(o) = a.as_obj() {
        fields.extend(o.iter().map(|(k, v)| (k.as_str(), v.clone())));
    }
    json::obj(fields)
}

/// What the stack lock did, as status.json says it: `{"text_kb":N,"stack_kb":N,"error":null|"<range>: <why>"}`, the
/// same object the lifeboat writes.
pub fn mlock_value(l: &bold_sys::memlock::Locked) -> Value {
    json::obj(vec![
        ("text_kb", json::n(l.text_kb as f64)),
        ("stack_kb", json::n(l.stack_kb as f64)),
        ("error", l.error_text().map_or(Value::Null, |t| json::s(&t))),
    ])
}

/// A window in `status.json`: its length, the busy time, and how it closed.
fn window_summary(w: &crate::ledger::Window, hz: u64) -> Value {
    let k = &w.book;
    let ms = |t: u64| json::n(crate::row::ms_of(t, hz) as f64);
    let by: u64 = k.by.values().sum();
    let ex: u64 = k.ex.values().sum();
    json::obj(vec![
        ("ts", json::n(w.ts_ms as f64)),
        ("dt_ms", json::n(w.dt_ms as f64)),
        ("busy_ms", ms(k.host.unwrap_or(0))),
        ("by_ms", ms(by)),
        ("ex_ms", ms(ex)),
        (
            "kern_ms",
            json::n(((k.kern as f64) * 1000.0 / hz.max(1) as f64).round()),
        ),
        ("over_ms", ms(k.over)),
        ("held_ms", ms(k.held)),
        ("unread", json::n(w.unread)),
    ])
}

/// The thermal pressure level (`com.apple.system.thermalpressurelevel`), through the lifeboat's reader in `bold-sys`: one
/// registration at start, then once a pass a shared-memory check that costs no IPC, and one `notify_get_state` only when the
/// level moved. No new unsafe site.
pub struct Thermal {
    token: Option<i32>,
    level: Option<u32>,
}

impl Default for Thermal {
    fn default() -> Self {
        Self::new()
    }
}

impl Thermal {
    pub fn new() -> Thermal {
        Thermal {
            token: bold_sys::thermal_register().ok(),
            level: None,
        }
    }

    /// The level now, or None when the key could not be registered or read.
    pub fn read(&mut self) -> Option<u32> {
        let t = self.token?;
        match bold_sys::notify_changed(t) {
            Ok(true) => {
                self.level = bold_sys::notify_state(t)
                    .ok()
                    .and_then(|s| u32::try_from(s).ok());
            }
            Ok(false) => {}
            Err(_) => self.level = None,
        }
        self.level
    }
}

/// The monotonic time since `epoch`, in milliseconds (`Instant` does not count a system sleep).
fn mono_ms(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The daemon loop. Returns the exit code: 0 after `--rows N` rows, 1 when it cannot start.
pub fn daemon(o: &Opts) -> i32 {
    if let Err(e) = std::fs::create_dir_all(&o.state) {
        logeln!("bold-cpu: cannot create {}: {e}", o.state.display());
        return 1;
    }
    let Some(hz) = bold_sys::timebase_hz() else {
        logeln!("bold-cpu: hw.tbfrequency cannot be read");
        return 1;
    };
    // First, while the process is one thread: wire the stack, so a Mac that is out of memory does not stall the loop on
    // a page fault of its own stack (storm S3). The text lock is tried and refused on Apple silicon (bold_sys::memlock).
    let locked = bold_sys::memlock::lock_self(daemon as *const () as usize);
    match locked.error_text() {
        None => logln!(
            "bold-cpu: locked in RAM: text {} KiB, stack {} KiB",
            locked.text_kb,
            locked.stack_kb
        ),
        Some(why) => logln!(
            "bold-cpu: not all locked ({why}); runs with text {} KiB, stack {} KiB locked",
            locked.text_kb,
            locked.stack_kb
        ),
    }
    let now = u64::try_from(bold_proto::time::now_ms()).unwrap_or(0);
    let mut collector = Collector::new();
    let mut runner = Runner::new(
        &o.state,
        hz,
        sweep::ncpu(),
        bold_sys::euid() == 0,
        o,
        sweep::own_cpu_ticks(),
        now,
    );
    runner.set_mlock(&locked);
    runner.set_hogs(pref::hogs_on_in(&o.prefs), now);
    runner.maybe_roll(now);
    logln!(
        "bold-cpu: daemon, state {}, sweep {} ms, pass {} s, row {} s, mode {}",
        o.state.display(),
        o.sweep_ms,
        o.pass_s,
        o.row_s,
        if runner.root { "root" } else { "user" }
    );
    // The watchdog ends the process (exit 70) on a spin or a hang; the loop tells it when a tick finished.
    let epoch = Instant::now();
    let done = Arc::new(AtomicU64::new(0));
    if let Err(e) = watchdog::spawn(epoch, Arc::clone(&done), hz, sweep::own_cpu_ticks) {
        logeln!("bold-cpu: the watchdog thread did not start: {e}");
    }
    let sweep_ms = o.sweep_ms.max(100);
    let per_pass = (o.pass_s.saturating_mul(1000) / sweep_ms).max(1);
    let mut tick = 0u64;
    let mut due = 0u64;
    let mut off = false;
    let mut thermal = Thermal::new();
    loop {
        let started = mono_ms(epoch);
        if tick.is_multiple_of(per_pass) {
            // The owner's `cpu.ledger` choice, once a pass. Off: no read, no row, no status; the loop idles.
            let now_off = pref::ledger_off_in(&o.prefs);
            if now_off != off {
                off = now_off;
                if off {
                    logln!("bold-cpu: cpu.ledger is off; idle (no reads, no rows)");
                } else {
                    logln!("bold-cpu: cpu.ledger is on again");
                }
            }
        }
        if !off {
            runner.note_lag(schedule::lag_ms(due, started));
            if tick.is_multiple_of(per_pass) {
                let now = u64::try_from(bold_proto::time::now_ms()).unwrap_or(0);
                runner.set_hogs(pref::hogs_on_in(&o.prefs), now);
                runner.note_host(bold_sys::loadavg1(), bold_sys::vm_pressure_level());
                runner.note_thermal(thermal.read());
                match collector.pass() {
                    Ok(d) => {
                        runner.on_pass(&d, sweep::own_cpu_ticks());
                    }
                    Err(e) => fail(&mut runner, e),
                }
            } else {
                match collector.sweep() {
                    Ok(d) => {
                        runner.on_sweep(&d, sweep::own_cpu_ticks());
                    }
                    Err(e) => fail(&mut runner, e),
                }
            }
            if o.rows.is_some_and(|n| runner.rows >= n) {
                return 0;
            }
        }
        tick += 1;
        let finished = mono_ms(epoch);
        done.store(finished, Ordering::Relaxed);
        // The schedule never bursts to catch up (schedule::step).
        let next = schedule::step(due, started, finished, sweep_ms);
        due = next.due_ms;
        if next.wait_ms > 0 {
            std::thread::sleep(Duration::from_millis(next.wait_ms));
        }
    }
}

fn fail(runner: &mut Runner, e: &str) {
    runner.failed();
    if runner.failures == 1 || runner.failures.is_multiple_of(60) {
        logeln!("bold-cpu: a read failed ({} so far): {e}", runner.failures);
    }
}

#[cfg(test)]
mod tests;
