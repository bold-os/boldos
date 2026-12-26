//! The daily disk report (`docs/parts/disk.md`, "The daily report"): once a day helperd runs the report of `boldos disk`
//! by itself, so the growth always has an earlier point. It writes only the history and the facts of that report. It
//! deletes nothing and sends nothing off the Mac. `disk.daily-report off` stops it.
//!
//! **When.** `EVERY_S` after the newest report of the same never-touch list, whoever asked for it. The gate is the
//! automatic cleanup's for quiet work (`autoclean::gate`): AC power, not hot, no Low Power Mode, and a quiet Mac; after
//! `MAX_WAIT_S` of waiting for quiet, power alone. After a run that gave way or was stopped the next one waits `RETRY_S`
//! from its end; after failed ones twice as long each time, a day at most.
//!
//! **Alone.** It holds the `disk` lock, so no cleanup starts beside it, and it does not start while a cleanup or an asked
//! report runs. It is never in the way: an asked report, `disk clean` and the automatic cleanup at critical free space
//! stop its worker (`dailystop::give_way`) and go on. A run also stops when the power part of the gate ends or the owner turns it off.
//!
//! **Bounded.** The worker is throttled (`taskpolicy -b`), stops sizing after `BUDGET`, and is killed 5 minutes later
//! (`disk::worker_limit`). A worker that a kill does not end is left behind, so the lock is free all the same.

use crate::autoclean::{gate, load_state, power_ok, read_gate, read_now, save_state, timer};
use crate::cleanplan::Band;
use crate::contention::Readings;
use crate::dailystop::{HOLDER, STOP};
use crate::disk::{self, Op, Work};
use crate::diskbase::LOCK;
use crate::{growth, prefs, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::verify::VerifyLine;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub const EVENT: &str = "disk.daily";
const EVERY_S: i64 = 24 * 3600;
/// With `EVERY_S`, well inside the 48 hours the growth of a day looks back.
pub const MAX_WAIT_S: i64 = 6 * 3600;
const RETRY_S: i64 = 3600;
/// How often a run looks at the power and the owner's preference.
const WATCH: Duration = Duration::from_secs(30);
/// The time the throttled worker may take to size.
const BUDGET: Duration = Duration::from_secs(60 * 60);

fn load(ctx: &Ctx) -> Value {
    load_state(ctx, "daily.json")
}

fn save(ctx: &Ctx, v: &Value) {
    save_state(ctx, "daily.json", v);
}

/// A time in the state, or 0; one in the future (the clock went back) is 0 too.
fn ms(v: &Value, k: &str) -> i64 {
    let t = v.num_of(k).map_or(0, |x| x as i64);
    if t > now_ms() {
        0
    } else {
        t
    }
}

/// How long after the end of the last run the next one waits, after `fails` failed runs in a row.
fn retry_s(fails: u32) -> i64 {
    EVERY_S.min(RETRY_S << fails.saturating_sub(1).min(10))
}

fn off(ctx: &Ctx) -> Option<String> {
    (prefs::text(&ctx.cfg.state, prefs::DAILY_REPORT) != "on")
        .then(|| "disk.daily-report is off".to_string())
}

/// Not run: the reason goes in the state, for `verify`. No event: a busy Mac has another reason at every tick.
fn wait(ctx: &Ctx, mut stv: Value, why: &str) {
    if stv.str_of("skip").as_deref() != Some(why) {
        stv.set("skip", s(why));
        save(ctx, &stv);
    }
}

/// The wait for quiet starts again with the next one.
fn end_wait(ctx: &Ctx, stv: &mut Value) {
    if ms(stv, "wait_since_ms") != 0 {
        stv.set("wait_since_ms", json::n(0.0));
        save(ctx, stv);
    }
}

/// One tick of the timer: run the report when it is due and its gate is open. `read`: the readings (true: the disk IO
/// too). The answer is the run's summary, or None when none ran.
pub fn tick(ctx: &Ctx, read: &dyn Fn(bool) -> Readings) -> Option<Value> {
    tick_with(ctx, read, WATCH)
}

/// `tick`, with how often the run looks at the power and the preference.
pub fn tick_with(ctx: &Ctx, read: &dyn Fn(bool) -> Readings, watch: Duration) -> Option<Value> {
    let mut stv = load(ctx);
    if let Some(why) = off(ctx) {
        end_wait(ctx, &mut stv);
        wait(ctx, stv, &why);
        return None;
    }
    let now = now_ms();
    let last = growth::last_ms(ctx, &disk::never_key(ctx)).unwrap_or(0);
    if now - last < EVERY_S * 1000 {
        end_wait(ctx, &mut stv);
        wait(ctx, stv, "the last report is under a day old");
        return None;
    }
    let fails = stv.num_of("fails").unwrap_or(0.0) as u32;
    if now - ms(&stv, "try_ms") < retry_s(fails) * 1000 {
        return None;
    }
    let since = ms(&stv, "wait_since_ms");
    let waited = if since > 0 { (now - since) / 1000 } else { 0 };
    let r = read_gate(read, Band::Plenty);
    let starved = match gate(Band::Plenty, &r, waited, MAX_WAIT_S) {
        Ok(x) => x,
        Err(why) => {
            if since == 0 && power_ok(&r).is_ok() {
                stv.set("wait_since_ms", json::n(now as f64));
                save(ctx, &stv);
            }
            wait(ctx, stv, &why);
            return None;
        }
    };
    STOP.store(false, Ordering::SeqCst);
    let txn = crate::txn::new_txn_id(HOLDER).unwrap_or_else(|_| format!("daily-{now}"));
    let Ok(_lock) = ctx.try_app_lock(LOCK, &txn, HOLDER) else {
        wait(ctx, stv, "a disk cleanup is running");
        return None;
    };
    // After the lock: a report asked for from here on sees it, and stops this one.
    if ctx.disk_reports.load(Ordering::SeqCst) > 0 {
        wait(ctx, stv, "a disk report is running");
        return None;
    }
    // Written first, as a failure: a run that ends helperd is not tried again at once.
    stv.set("try_ms", json::n(now as f64));
    stv.set("fails", json::n(f64::from(fails.saturating_add(1))));
    stv.set("skip", s(""));
    save(ctx, &stv);
    let start = Instant::now();
    let run = || {
        let mut w = Work::new(Op::Report, disk::home(ctx)?);
        w.budget_s = BUDGET.as_secs();
        disk::measure(ctx, w, true, Some(&STOP))
    };
    // Why this run was stopped from here; None when another task did it.
    let mut stopped: Option<String> = None;
    let res = std::thread::scope(|sc| {
        let worker = sc.spawn(run);
        let mut looked = Instant::now();
        // One bad reading can be a slow `pmset`: two in a row stop the run.
        let mut bad = 0;
        while !worker.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
            if stopped.is_none() && looked.elapsed() >= watch {
                let power = power_ok(&read(false)).err();
                bad = if power.is_some() { bad + 1 } else { 0 };
                stopped = off(ctx).or(power.filter(|_| bad >= 2));
                if stopped.is_some() {
                    STOP.store(true, Ordering::SeqCst);
                }
                looked = Instant::now();
            }
        }
        worker
            .join()
            .unwrap_or_else(|_| Err("it panicked".to_string()))
    });
    let (decision, sev, msg) = match (&res, &stopped) {
        (Ok(_), _) => (
            "done",
            Sev::Info,
            "the daily disk report is done".to_string(),
        ),
        (Err(e), Some(why)) if e.contains(crate::exec::STOPPED) => (
            "stopped",
            Sev::Info,
            format!("the daily disk report stopped: {why}"),
        ),
        (Err(e), None) if e.contains(crate::exec::STOPPED) => (
            "gave-way",
            Sev::Info,
            "the daily disk report gave way to another disk task".to_string(),
        ),
        (Err(e), _) => (
            "failed",
            Sev::Warn,
            format!("the daily disk report failed: {e}"),
        ),
    };
    let mut sm = obj(vec![
        ("at", s(&fmt_ts(now))),
        ("result", s(decision)),
        ("seconds", json::n(start.elapsed().as_secs() as f64)),
        ("starved", b(starved)),
    ]);
    if let Ok(v) = &res {
        sm.set(
            "complete",
            v.get("complete").cloned().unwrap_or(Value::Null),
        );
        stv.set("wait_since_ms", json::n(0.0));
    }
    // The wait counts from the end: a run can take longer than the wait.
    stv.set("try_ms", json::n(now_ms() as f64));
    let fails = match decision {
        "done" => 0,
        "failed" => fails.saturating_add(1),
        _ => fails,
    };
    stv.set("fails", json::n(f64::from(fails)));
    stv.set("last", sm.clone());
    save(ctx, &stv);
    // No name from the report goes in the event.
    let d = obj(vec![("decision", s(decision)), ("summary", sm.clone())]);
    ctx.event(EVENT, sev, &msg, None, d, None);
    Some(sm)
}

/// The timer thread: every `Config::daily_tick` (a Mac: 5 minutes; None in tests and the golden run).
pub fn start(ctx: &std::sync::Arc<Ctx>) {
    let Some(every) = ctx.cfg.daily_tick else {
        return;
    };
    let ctx = ctx.clone();
    timer("helperd-daily", "the daily disk report", every, move || {
        let _ = tick(&ctx, &|io| read_now(&ctx.cfg, io));
    });
}

/// `verify`: one info line, when the last daily report ran and why the next one waits. A choice is never a failure.
pub fn verify_line(ctx: &Ctx) -> VerifyLine {
    let stv = load(ctx);
    let mut detail = match stv.field("last") {
        Some(l) => format!(
            "last run {}: {}, {} s",
            l.str_of("at").unwrap_or_default(),
            l.str_of("result").unwrap_or_default(),
            l.num_of("seconds").unwrap_or(0.0)
        ),
        None => "no run yet".to_string(),
    };
    if let Some(w) = stv.str_of("skip").filter(|w| !w.is_empty()) {
        detail.push_str(&format!("; now: {w}"));
    }
    detail.push_str("; boldos disk shows what grew");
    VerifyLine {
        module: "disk".into(),
        check: "daily".into(),
        want: "info".into(),
        got: prefs::text(&ctx.cfg.state, prefs::DAILY_REPORT),
        ok: true,
        detail,
        ..Default::default()
    }
}
