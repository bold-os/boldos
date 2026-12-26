//! The automatic cleanup (`docs/parts/disk.md`, "The pass"): a timer in helperd that deletes, without a person's
//! command, what `disk.proposals` calls `auto`, one place per worker call, when the Mac allows it. The owner asked for
//! it (2026-12-20); `autoclean.mode off` stops it and `propose` keeps it to proposals.
//!
//! **Opportunity.** Free space picks the band (`cleanplan::band`); the band picks the gate. `plenty` and `moderate`
//! need AC power and a quiet Mac (`quiet`); `low` needs AC power; `critical` needs nothing. A Mac that is never quiet
//! still gets its quiet-only work after `autoclean.max-wait-hours` of waiting, on AC power, throttled, and the record
//! says `starved`.
//!
//! **Execution.** The `disk` lock; an intent line in `deletes.jsonl` before each delete (unwritable: nothing starts);
//! the worker checks everything again, holds cargo's locks, renames aside, runs under `taskpolicy -b`. Between two
//! deletes the readings are taken again: a pass that needed quiet stops when contention rises, a starved one when its
//! power rule does not hold. A pass that started low goes on with the urgent rules until the plenty mark, a critical one
//! until the low mark. The run and day caps (`autoclean.run-gb`, `day-gb`) bound it; a place larger than what is left is proposed. The volume is read after the
//! cooldown; a gain under half of what the worker freed stops an urgent pass (a snapshot or a clone holds the blocks)
//! and is recorded as `held` otherwise.

use crate::cleanplan::{self, Band, Mode, Rule, Settings, Verdict};
use crate::contention::Readings;
use crate::disk::{self, Op, Step, Work};
use crate::diskbase;
use crate::outcomes::EVENT;
use crate::proposals;
use crate::{prefs, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms, now_s};
use bold_proto::verify::VerifyLine;
use std::time::Duration;

pub const COOLDOWN: Duration = Duration::from_secs(10);
/// How often a pass may run: urgent (low, critical), moderate, plenty.
const URGENT_EVERY_S: i64 = 10 * 60;
const MODERATE_EVERY_S: i64 = 3600;
const PLENTY_EVERY_S: i64 = 6 * 3600;
/// After a delete that freed under half (urgent band), urgent passes wait this long.
const HELD_PAUSE_S: i64 = 24 * 3600;
/// The gain rule judges only deletes of at least this many KiB (1 GiB): small ones are noise.
pub const MEASURE_MIN_KB: u64 = 1 << 20;
/// The quiet lines.
pub const QUIET_LOAD_PCT: f64 = 50.0;
pub const QUIET_IO_MBS: f64 = 50.0;
pub const QUIET_IDLE_S: u64 = 600;
/// The thermal pressure level from which the Mac is hot (0 nominal, 1 moderate, 2 heavy).
pub const HOT_LEVEL: u32 = 2;

/// The pass's own settings past `cleanplan::Settings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caps {
    pub run_kb: u64,
    pub day_kb: u64,
    pub max_wait_s: i64,
}

pub fn caps(state: &std::path::Path) -> Caps {
    let gb = |id: &str| prefs::number(state, id) * bold_proto::room::GB / 1024;
    Caps {
        run_kb: gb("autoclean.run-gb"),
        day_kb: gb("autoclean.day-gb"),
        max_wait_s: prefs::number(state, "autoclean.max-wait-hours") as i64 * 3600,
    }
}

// ── the gate ───────────────────────────────────────────────────────────────────────────────────

pub fn power_ok(r: &Readings) -> Result<(), String> {
    match r.ac {
        Some(true) => {}
        Some(false) => return Err("on battery".into()),
        None => return Err("the power source is unknown".into()),
    }
    match r.thermal {
        Some(t) if t >= HOT_LEVEL => return Err(format!("the thermal pressure level is {t}")),
        None => return Err("the thermal state is unknown".into()),
        _ => {}
    }
    match r.low_power {
        Some(true) => Err("Low Power Mode is on".into()),
        None => Err("Low Power Mode is unknown".into()),
        Some(false) => Ok(()),
    }
}

/// Quiet: every contention reading known and under its line. With `io` false the disk IO is not judged (it costs a
/// second to read, so it is read only when the rest is quiet). Err names the first that is not.
pub fn quiet(r: &Readings, io: bool) -> Result<(), String> {
    match (r.load1, r.cores) {
        (Some(l), Some(c)) if c > 0 => {
            let pct = l / c as f64 * 100.0;
            if pct >= QUIET_LOAD_PCT {
                return Err(format!("load {l:.1} is {pct:.0}% of {c} cores"));
            }
        }
        _ => return Err("the load is unknown".into()),
    }
    match r.pressure {
        Some(1) => {}
        Some(p) => return Err(format!("memory pressure level {p}")),
        None => return Err("memory pressure is unknown".into()),
    }
    match &r.builders {
        Some(b) if !b.is_empty() => return Err(format!("{} is running", b.join(", "))),
        None => return Err("the process list is unknown".into()),
        _ => {}
    }
    match r.input_idle_s {
        Some(i) if i < QUIET_IDLE_S => {
            return Err(format!("the keyboard or mouse was used {i} s ago"))
        }
        None => return Err("the input idle time is unknown".into()),
        _ => {}
    }
    if io {
        match r.io_mbs {
            Some(x) if x >= QUIET_IO_MBS => return Err(format!("the disks move {x:.0} MB/s")),
            None => return Err("disk IO is unknown".into()),
            _ => {}
        }
    }
    Ok(())
}

/// May work of band `bd` run now? Ok(true): only because quiet-only work waited `max_wait_s` (starved: throttled).
pub fn gate(bd: Band, r: &Readings, waited_s: i64, max_wait_s: i64) -> Result<bool, String> {
    match bd {
        Band::Critical => Ok(false),
        Band::Low => power_ok(r).map(|()| false),
        _ => {
            power_ok(r)?;
            match quiet(r, true) {
                Ok(()) => Ok(false),
                Err(_) if waited_s >= max_wait_s => Ok(true),
                Err(why) => Err(why),
            }
        }
    }
}

// ── the state ──────────────────────────────────────────────────────────────────────────────────

/// The state in `<state>/disk/<file>`, for the daily report (`daily.rs`) too.
pub(crate) fn load_state(ctx: &Ctx, file: &str) -> Value {
    crate::store::read_json(&ctx.dir("disk").join(file))
        .filter(|v| v.as_obj().is_some())
        .unwrap_or_else(|| obj(vec![]))
}

pub(crate) fn save_state(ctx: &Ctx, file: &str, v: &Value) {
    let p = ctx.dir("disk").join(file);
    let r = std::fs::create_dir_all(ctx.dir("disk"))
        .and_then(|()| crate::store::write_json(&p, v, 0o644));
    if let Err(e) = r {
        bold_proto::logeln!("bold-helperd: {} not written: {e}", p.display());
    }
}

fn load(ctx: &Ctx) -> Value {
    load_state(ctx, "auto.json")
}

fn save(ctx: &Ctx, v: &Value) {
    save_state(ctx, "auto.json", v);
}

fn ms(v: &Value, k: &str) -> i64 {
    v.num_of(k).map_or(0, |x| x as i64)
}

/// The deletes of the last 24 hours: `[[ms, kb], ...]`.
fn recent(v: &Value, now: i64) -> Vec<(i64, u64)> {
    v.field("recent")
        .and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let p = x.as_arr()?;
                    Some((p.first()?.as_f64()? as i64, p.get(1)?.as_f64()? as u64))
                })
                .filter(|(t, _)| now - t < 24 * 3600 * 1000)
                .collect()
        })
        .unwrap_or_default()
}

fn event(ctx: &Ctx, decision: &str, sev: Sev, msg: &str, mut data: Vec<(&str, Value)>) {
    data.insert(0, ("decision", s(decision)));
    ctx.event(EVENT, sev, msg, None, obj(data), None);
}

/// A pass that did not run: in the state always, as an event only when the reason changed (a tick every 5 minutes).
fn skip(ctx: &Ctx, stv: &mut Value, bd: Option<Band>, why: &str) {
    let changed = stv.str_of("skip").as_deref() != Some(why);
    stv.set("skip", s(why));
    stv.set("skip_ms", json::n(now_ms() as f64));
    if changed {
        let mut d = vec![("why", s(why))];
        if let Some(bd) = bd {
            d.push(("band", s(bd.name())));
        }
        event(
            ctx,
            "skip",
            Sev::Info,
            &format!("automatic cleanup waits: {why}"),
            d,
        );
    }
}

// ── the pass ───────────────────────────────────────────────────────────────────────────────────

/// How a tick runs: the pause between deletes, the gain rule's floor, and the readings (`io`: read the disk IO too).
/// A test passes its own.
pub struct Env<'a> {
    pub cooldown: Duration,
    pub measure_min_kb: u64,
    pub read: &'a dyn Fn(bool) -> Readings,
}

/// The readings for the gate of `bd`: the disk IO only when the rest of a quiet gate holds.
pub(crate) fn read_gate(read: &dyn Fn(bool) -> Readings, bd: Band) -> Readings {
    with_io(read, read(false), bd)
}

/// `r`, or for a quiet gate that holds without the disk IO, the readings with it.
fn with_io(read: &dyn Fn(bool) -> Readings, r: Readings, bd: Band) -> Readings {
    if bd < Band::Low && power_ok(&r).is_ok() && quiet(&r, false).is_ok() {
        read(true)
    } else {
        r
    }
}

/// One tick of the timer: read the volume, pick the band, run a pass when one is due and its gate is open. Returns the
/// pass's summary, or None when none ran.
pub fn tick(ctx: &Ctx, env: &Env) -> Option<Value> {
    let mut stv = load(ctx);
    if Mode::of(&prefs::text(&ctx.cfg.state, cleanplan::MODE)) == Mode::Off {
        skip(ctx, &mut stv, None, "autoclean.mode is off");
        save(ctx, &stv);
        return None;
    }
    let probe = (env.read)(false);
    let Some((free, total)) = probe.disk else {
        skip(
            ctx,
            &mut stv,
            None,
            "the free space of the data volume is unknown",
        );
        save(ctx, &stv);
        return None;
    };
    let rubric = match crate::rubric::active(&ctx.cfg.state) {
        Ok(r) => r,
        Err(e) => {
            skip(ctx, &mut stv, None, &e);
            save(ctx, &stv);
            return None;
        }
    };
    let st = cleanplan::settings(&ctx.cfg.state, total, &rubric);
    let cp = caps(&ctx.cfg.state);
    let bd = cleanplan::band(free, &st);
    let now = now_ms();
    let since = |k: &str| (now - ms(&stv, k)) / 1000;
    let due = match bd {
        Band::Critical | Band::Low => {
            if now < ms(&stv, "held_until_ms") {
                Err("a delete freed under half its size (a snapshot or clone holds the blocks): urgent passes wait")
            } else if since("urgent_ms") < URGENT_EVERY_S {
                Err("the last urgent pass was under 10 minutes ago")
            } else {
                Ok("urgent_ms")
            }
        }
        Band::Moderate if since("quiet_ms") < MODERATE_EVERY_S => {
            Err("the last pass was under an hour ago")
        }
        Band::Plenty if since("quiet_ms") < PLENTY_EVERY_S => {
            Err("free space is plenty and the last pass was under 6 hours ago")
        }
        _ => Ok("quiet_ms"),
    };
    let key = match due {
        Ok(k) => k,
        Err(why) => {
            // Not due is no news: kept in the state, no event.
            stv.set("skip", s(why));
            save(ctx, &stv);
            return None;
        }
    };
    if bd == Band::Critical {
        crate::dailystop::give_way(ctx);
    } else if crate::dailystop::running(ctx) {
        skip(ctx, &mut stv, Some(bd), "the daily disk report is running");
        save(ctx, &stv);
        return None;
    }
    let r = read_gate(env.read, bd);
    let wait_since = ms(&stv, "wait_since_ms");
    let waited = if wait_since > 0 {
        (now - wait_since) / 1000
    } else {
        0
    };
    let starved = match gate(bd, &r, waited, cp.max_wait_s) {
        Ok(x) => x,
        Err(why) => {
            start_wait(&mut stv, bd, &r, now);
            skip(ctx, &mut stv, Some(bd), &why);
            save(ctx, &stv);
            return None;
        }
    };
    let quiet_now = bd < Band::Low && !starved;
    let ran = pass(
        ctx,
        bd,
        &st,
        &cp,
        (free, total),
        starved,
        quiet_now,
        (key, now),
        env,
    );
    match ran {
        Ok(summary) => Some(summary),
        Err(why) => {
            // Read again: the pass may have started the wait.
            let mut stv = load(ctx);
            skip(ctx, &mut stv, Some(bd), &why);
            save(ctx, &stv);
            None
        }
    }
}

/// The gate of `bd` was shut at `now`: quiet-only work that has power waits for a quiet Mac from here on.
fn start_wait(stv: &mut Value, bd: Band, r: &Readings, now: i64) {
    if ms(stv, "wait_since_ms") == 0 && bd < Band::Low && power_ok(r).is_ok() {
        stv.set("wait_since_ms", json::n(now as f64));
    }
}

/// The pass uses its turn: when it ran (`key`, at `now`), and the wait for quiet starts again.
fn use_turn(stv: &mut Value, (key, now): (&str, i64)) {
    stv.set(key, json::n(now as f64));
    stv.set("wait_since_ms", json::n(0.0));
}

/// The band a pass judges by now: one that started low keeps its urgent rules until the plenty mark, a critical one
/// until the low mark.
fn effective(start: Band, free: u64, st: &Settings) -> Band {
    let now = cleanplan::band(free, st);
    match start {
        Band::Low if free < st.plenty => now.max(Band::Low),
        Band::Critical if free < st.low => Band::Critical,
        _ => now,
    }
}

/// One pass: the candidates and their verdicts, then one delete at a time, reading again before each. Its summary, or
/// Err with why it did not start (the lock, the worker, the readings before its first delete): then it did not use its `turn`,
/// and the next tick tries again.
#[allow(clippy::too_many_arguments)]
pub fn pass(
    ctx: &Ctx,
    bd: Band,
    st: &Settings,
    cp: &Caps,
    disk_now: (u64, u64),
    starved: bool,
    quiet_now: bool,
    turn: (&str, i64),
    env: &Env,
) -> Result<Value, String> {
    let txn = crate::txn::new_txn_id("disk.auto").unwrap_or_else(|_| format!("auto-{}", now_ms()));
    let proposed: std::cell::RefCell<Vec<Value>> = std::cell::RefCell::new(Vec::new());
    let finish = |stopped: &str, n: usize, kb: u64| {
        let sm = obj(vec![
            ("at", s(&fmt_ts(now_ms()))),
            ("band", s(bd.name())),
            ("txn", s(&txn)),
            ("starved", b(starved)),
            ("deleted", json::n(n as f64)),
            ("kb_freed", json::n(kb as f64)),
            ("freed_about", s(&diskbase::human(kb))),
            ("proposed", arr(proposed.borrow().clone())),
            ("stopped", s(stopped)),
        ]);
        let mut stv = load(ctx);
        use_turn(&mut stv, turn);
        stv.set("last", sm.clone());
        stv.set("skip", s(""));
        save(ctx, &stv);
        event(
            ctx,
            "done",
            Sev::Info,
            &format!(
                "automatic cleanup ({}): {n} deleted, {} freed; {stopped}",
                bd.name(),
                diskbase::human(kb)
            ),
            vec![("band", s(bd.name())), ("summary", sm.clone())],
        );
        sm
    };
    let Ok(_lock) = ctx.try_app_lock(diskbase::LOCK, &txn, "disk.auto") else {
        return Err("a disk cleanup is running".into());
    };
    let home = disk::home(ctx)?;
    // The proposals view, rebuilt; sizes are walked only when the Mac is quiet.
    let built = proposals::build(ctx, Some(disk_now), quiet_now)
        .map_err(|e| format!("the disk worker failed: {e}"))?;
    // Where the turn is used: a pass that stops before that did not run.
    let run_event = || {
        event(
            ctx,
            "run",
            Sev::Info,
            &format!(
                "automatic cleanup: free space is {} ({})",
                bd.name(),
                diskbase::human(disk_now.0 / 1024)
            ),
            vec![
                ("band", s(bd.name())),
                ("free_kb", json::n((disk_now.0 / 1024) as f64)),
                ("starved", b(starved)),
            ],
        );
    };
    if !st.mode.deletes() {
        run_event();
        return Ok(finish(
            &format!("autoclean.mode is {}: proposals only", st.mode.name()),
            0,
            0,
        ));
    }
    let day_done: u64 = recent(&load(ctx), now_ms()).iter().map(|(_, k)| k).sum();
    let (mut n, mut run_done) = (0usize, 0u64);
    let mut stopped = "nothing more to delete".to_string();
    let mut started = false;
    for j in built
        .judged
        .iter()
        .filter(|j| matches!(j.verdict, Verdict::Auto { .. }))
    {
        let c = &j.c;
        // Read again: the band and the gate of this moment decide this delete.
        let r = (env.read)(false);
        let Some((free_now, _)) = r.disk else {
            let why = "the free space became unknown";
            if !started {
                return Err(why.into());
            }
            stopped = why.into();
            break;
        };
        let eff = effective(bd, free_now, st);
        // For the gate of this band, not of the one the pass started in: past its mark a pass needs a quiet Mac.
        let r = with_io(env.read, r, eff);
        // A starved pass goes on without quiet, never without its power rule.
        let waited = if starved { i64::MAX } else { 0 };
        if let Err(why) = gate(eff, &r, waited, i64::MAX) {
            if !started {
                let mut stv = load(ctx);
                start_wait(&mut stv, eff, &r, turn.1);
                save(ctx, &stv);
                return Err(why);
            }
            stopped = format!("contention rose: {why}");
            break;
        }
        if !started {
            // Before the first delete, so that a helperd that dies in it does not start a pass at every tick.
            started = true;
            let mut stv = load(ctx);
            use_turn(&mut stv, turn);
            save(ctx, &stv);
            run_event();
        }
        let verdict = proposals::decide(ctx, c, eff, st, now_s(), &built.rubric, &home);
        let Verdict::Auto { rule, step, why } = verdict else {
            continue;
        };
        let left = cp
            .run_kb
            .saturating_sub(run_done)
            .min(cp.day_kb.saturating_sub(day_done + run_done));
        if left == 0 {
            stopped = "the run or day cap is spent".into();
            break;
        }
        // An owner's auto rule has its own idle rule, at least the worker's floor.
        let idle_h = if rule == Rule::Rubric {
            crate::rubric::rule_for(&built.rubric, c, &home, now_s())
                .and_then(|(_, r)| r.when.idle_days_min)
                .map_or(disk::MIN_IDLE_HOURS, |d| (d * 24).max(disk::MIN_IDLE_HOURS))
        } else {
            rule.idle_h(st)
        };
        let line = |state: &str, extra: Vec<(&str, Value)>| {
            let mut l = obj(vec![
                ("ts", s(&fmt_ts(now_ms()))),
                ("ts_ms", json::n(now_ms() as f64)),
                ("txn", s(&txn)),
                ("by", s("autoclean")),
                ("state", s(state)),
                ("place", s(&c.place)),
                ("path", s(&c.path)),
                ("class", s(&c.class)),
                ("kind", s(&c.kind)),
                ("step", s(step.name())),
                ("band", s(eff.name())),
                ("rule", s(rule.name())),
                ("why", s(&why)),
                ("score", json::n(j.score)),
                ("rubric", s(&built.rubric.id)),
                ("terms", crate::rubric::terms_json(&j.terms)),
                ("idle_hours", json::n(idle_h as f64)),
                ("last_used", s(&fmt_ts(c.last_used as i64 * 1000))),
                ("starved", b(starved)),
            ]);
            if let Some(kb) = c.kb {
                l.set("kb_est", json::n(kb as f64));
            }
            for (k, v) in extra {
                l.set(k, v);
            }
            l
        };
        if c.kb.is_some_and(|kb| kb > left) && step == Step::Whole {
            let rec = line("proposed", vec![("over_cap_kb", json::n(left as f64))]);
            let _ = disk::record(ctx, std::slice::from_ref(&rec));
            proposed.borrow_mut().push(obj(vec![
                ("place", s(&c.place)),
                (
                    "why",
                    s(&format!(
                        "larger than the {} the caps leave",
                        diskbase::human(left)
                    )),
                ),
            ]));
            continue;
        }
        if let Err(e) = disk::record(ctx, &[line("intent", vec![])]) {
            stopped = format!("cannot record the delete, so none started: {e}");
            break;
        }
        let mut w = Work::new(Op::Delete, home.clone());
        w.class = c.class.clone();
        w.places = vec![c.place.clone()];
        w.step = Some(step);
        w.idle_hours = idle_h;
        w.max_kb = left;
        let before = r.disk.map(|d| d.0);
        let started_ms = now_ms();
        let out = disk::run_worker_as(ctx, &w, true);
        std::thread::sleep(env.cooldown);
        // The volume after the cooldown: APFS may free blocks late.
        let after = (env.read)(false).disk.map(|d| d.0);
        let res = match out {
            Ok(v) => v
                .field("results")
                .and_then(Value::as_arr)
                .and_then(|a| a.first().cloned())
                .unwrap_or_else(|| obj(vec![("ok", b(false)), ("error", s("no result"))])),
            Err(e) => obj(vec![("ok", b(false)), ("error", s(&e))]),
        };
        let ok = res.field("ok").and_then(Value::as_bool) == Some(true);
        let freed = res.num_of("kb_freed").unwrap_or(0.0) as u64;
        let gain = match (before, after) {
            (Some(a), Some(z)) => Some(z.saturating_sub(a) / 1024),
            _ => None,
        };
        let held = gain.is_some_and(|g| freed >= env.measure_min_kb && freed > 0 && g < freed / 2);
        let state = match (ok, freed > 0) {
            (false, _) => "failed",
            (true, true) => "deleted",
            (true, false) => "kept",
        };
        let mut extra = vec![
            ("kb", json::n(res.num_of("kb").unwrap_or(0.0))),
            ("kb_freed", json::n(freed as f64)),
            ("held", b(held)),
            // The path is free from here on: a build can make it again before this line is written (`outcomes.rs`).
            ("started_ms", json::n(started_ms as f64)),
        ];
        for k in ["kept", "error", "tool_output"] {
            if let Some(x) = res.get(k) {
                extra.push((k, x.clone()));
            }
        }
        if let Some(g) = gain {
            extra.push(("volume_freed_kb", json::n(g as f64)));
        }
        let rec = line(state, extra);
        if let Err(e) = disk::record(ctx, std::slice::from_ref(&rec)) {
            bold_proto::logeln!(
                "bold-helperd: the automatic delete's result line was not written: {e}"
            );
        }
        event(
            ctx,
            "delete",
            if ok { Sev::Info } else { Sev::Warn },
            &format!(
                "automatic cleanup {state} {} ({}, {step}): {}",
                c.place,
                rule.name(),
                diskbase::human(freed)
            ),
            vec![("band", s(eff.name())), ("record", rec)],
        );
        let mut stv = load(ctx);
        if freed > 0 {
            n += 1;
            run_done += freed;
            let mut rc: Vec<Value> = recent(&stv, now_ms())
                .into_iter()
                .map(|(t, k)| arr(vec![json::n(t as f64), json::n(k as f64)]))
                .collect();
            rc.push(arr(vec![json::n(now_ms() as f64), json::n(freed as f64)]));
            stv.set("recent", arr(rc));
        }
        if held && eff >= Band::Low {
            stv.set(
                "held_until_ms",
                json::n((now_ms() + HELD_PAUSE_S * 1000) as f64),
            );
            save(ctx, &stv);
            stopped = format!(
                "the volume gained {} of about {}: a local snapshot or an APFS clone holds the blocks",
                diskbase::human(gain.unwrap_or(0)),
                diskbase::human(freed)
            );
            break;
        }
        save(ctx, &stv);
    }
    if !started {
        // No candidate at all: the pass ran.
        run_event();
    }
    Ok(finish(&stopped, n, run_done))
}

/// The contention readings of this moment; `io`: the disk IO too.
pub(crate) fn read_now(cfg: &crate::Config, io: bool) -> Readings {
    let mut r = crate::contention::read(cfg);
    if io {
        crate::contention::read_io(cfg, &mut r);
    }
    r
}

/// The timer thread: every `Config::autoclean_tick` (a Mac: 5 minutes; None in tests and the golden run).
pub fn start(ctx: &std::sync::Arc<Ctx>) {
    let Some(every) = ctx.cfg.autoclean_tick else {
        return;
    };
    let ctx = ctx.clone();
    timer(
        "helperd-autoclean",
        "the automatic cleanup",
        every,
        move || {
            let env = Env {
                cooldown: COOLDOWN,
                measure_min_kb: MEASURE_MIN_KB,
                read: &|io| read_now(&ctx.cfg, io),
            };
            let _ = tick(&ctx, &env);
        },
    );
}

/// A thread that does `work` after each `every`, also after a panic in it. `what` names it in the log.
pub(crate) fn timer(
    name: &str,
    what: &'static str,
    every: Duration,
    work: impl Fn() + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || loop {
            std::thread::sleep(every);
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(&work)).is_err() {
                bold_proto::logeln!("bold-helperd: {what} panicked; it tries again next tick");
            }
        });
    if let Err(e) = spawned {
        bold_proto::logeln!("bold-helperd: no thread for {what}: {e}");
    }
}

/// `verify` (and `verify --module disk`): one info line, what the automatic cleanup did in the last 24 hours and why
/// it last did or did not run. A choice is never a failure.
pub fn verify_line(ctx: &Ctx) -> VerifyLine {
    let stv = load(ctx);
    let rc = recent(&stv, now_ms());
    let kb: u64 = rc.iter().map(|(_, k)| k).sum();
    let mode = prefs::text(&ctx.cfg.state, cleanplan::MODE);
    let mut detail = format!(
        "last 24 h: {} deleted, {} freed (<state>/disk/deletes.jsonl)",
        rc.len(),
        diskbase::human(kb)
    );
    if let Some(l) = stv.field("last") {
        detail.push_str(&format!(
            "; last pass {} ({} free space): {} deleted, {}; {}",
            l.str_of("at").unwrap_or_default(),
            l.str_of("band").unwrap_or_default(),
            l.num_of("deleted").unwrap_or(0.0),
            l.str_of("freed_about").unwrap_or_default(),
            l.str_of("stopped").unwrap_or_default()
        ));
    } else {
        detail.push_str("; no pass yet");
    }
    if let Some(w) = stv.str_of("skip").filter(|w| !w.is_empty()) {
        detail.push_str(&format!("; now: {w}"));
    }
    let (dels, regrets) = crate::outcomes::counts(ctx);
    detail.push_str(&format!(
        "; last {} d: {dels} automatic deletes, {regrets} regrets (<state>/disk/outcomes.jsonl)",
        crate::outcomes::COOL_OFF_DAYS
    ));
    detail.push_str("; boldos disk proposals shows what goes next");
    VerifyLine {
        module: "disk".into(),
        check: "auto".into(),
        want: "info".into(),
        got: mode,
        ok: true,
        detail,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The gate table: plenty and moderate need power and quiet (or the max wait), low power only, critical nothing.
    /// An unknown reading is not quiet and not power.
    #[test]
    fn the_gate_follows_the_band() {
        let ok = calm();
        assert_eq!(gate(Band::Plenty, &ok, 0, 86_400), Ok(false));
        let mut busy = calm();
        busy.builders = Some(vec!["cargo".into()]);
        assert_eq!(
            gate(Band::Moderate, &busy, 0, 86_400),
            Err("cargo is running".into())
        );
        assert_eq!(
            gate(Band::Moderate, &busy, 86_400, 86_400),
            Ok(true),
            "starved"
        );
        assert_eq!(gate(Band::Low, &busy, 0, 86_400), Ok(false));
        let mut batt = calm();
        batt.ac = Some(false);
        assert!(
            gate(Band::Moderate, &batt, 86_400, 86_400).is_err(),
            "max wait never skips power"
        );
        assert!(gate(Band::Low, &batt, 0, 86_400).is_err());
        assert_eq!(gate(Band::Critical, &batt, 0, 86_400), Ok(false));
        let mut hot = calm();
        hot.thermal = Some(2);
        assert!(power_ok(&hot).is_err());
        hot.thermal = None;
        assert!(power_ok(&hot).is_err());
        let mut typing = calm();
        typing.input_idle_s = Some(5);
        assert!(quiet(&typing, true).is_err());
        let mut io = calm();
        io.io_mbs = None;
        assert!(quiet(&io, false).is_ok() && quiet(&io, true).is_err());
    }

    /// The urgent rules hold past the band's own edge: low until plenty, critical until low.
    #[test]
    fn an_urgent_pass_goes_on_to_its_mark() {
        let st = Settings {
            mode: Mode::ClearWins,
            idle_h: 72,
            dead_h: 336,
            lane_done: true,
            lane_done_h: 72,
            urgent_rank: true,
            floor: 15,
            low: 100,
            plenty: 160,
            propose_min_kb: 0,
        };
        assert_eq!(effective(Band::Low, 120, &st), Band::Low);
        assert_eq!(effective(Band::Low, 170, &st), Band::Plenty);
        assert_eq!(effective(Band::Critical, 50, &st), Band::Critical);
        assert_eq!(effective(Band::Critical, 120, &st), Band::Moderate);
        assert_eq!(effective(Band::Moderate, 50, &st), Band::Low);
    }
}

#[cfg(test)]
mod timer_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_timer_goes_on_after_a_panic_in_its_work() {
        let (tx, rx) = mpsc::channel();
        super::timer(
            "test-timer",
            "a test",
            Duration::from_millis(5),
            move || {
                // The thread has no end: once the test is over it stays here.
                while tx.send(()).is_err() {
                    std::thread::park();
                }
                panic!("in the work");
            },
        );
        for _ in 0..3 {
            rx.recv_timeout(Duration::from_secs(20)).unwrap();
        }
    }
}
