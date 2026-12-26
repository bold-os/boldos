//! The resource guard in helperd (`docs/parts/guard.md`): the guard thread, the `guard` part of `status`,
//! and the `guard` verify lines. Disk mechanics are in `room.rs`; the supervisor's half (memory shed, write
//! budgets, spawn priorities) is in `boldos/src/guard.rs` and reaches here through its `status.json`.

use crate::room::{self, Band};
use crate::safe_read;
use crate::supwatch::{self, Health};
use crate::tree::Tree;
use crate::{lock, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, b, n, obj, s, Value};
use bold_proto::VerifyLine;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The guard thread's memory (`docs/roadmap.md`, milestone 1a): the supervisor watchdog's and the snapshot
/// watch's. Not in `Ctx`: the server makes one, hands it to the guard thread, and to `verify`, the one request
/// that reads and updates it (a `verify` look counts as the watchdog's latest sample).
#[derive(Default)]
pub struct State {
    /// The supervisor watchdog's memory (`supwatch.rs`).
    pub sup_watch: Mutex<supwatch::Watch>,
    /// Free-space samples and the last snapshot list and thin (`snapshots.rs`); shared with its worker thread.
    pub snapshots: std::sync::Arc<Mutex<crate::snapshots::Watch>>,
    /// The CPU ledger's `hogs.json` last read (`hog_events.rs`).
    pub hogs: Mutex<crate::hog_events::Watch>,
    /// When the network row's `status.json` last read was written (`net_events.rs`).
    pub net: Mutex<Option<std::time::SystemTime>>,
}

/// The guard thread's period (kept in `defaults.rs`, beside `Config`).
pub const TICK: Duration = crate::defaults::GUARD_TICK;
/// How often the top consumers are walked again while the disk is below the floor.
pub const TOP_EVERY: Duration = Duration::from_secs(600);
/// A walk stops after this many entries (a huge tree must not stall the guard thread).
pub const WALK_MAX: usize = 50_000;
/// The supervisor's status document older than this is stale (it writes it every 2 s).
pub const SUP_STALE_MS: i64 = 60_000;

/// The last walk of BoldOS's own directories: `(when, [(path, bytes, complete)])`, largest first.
type Top = Option<(Instant, i64, Vec<(PathBuf, u64, bool)>)>;
static TOP: Mutex<Top> = Mutex::new(None);

/// The stale limit: `SUP_STALE_MS`, or `BOLD_SUP_STALE_MS` when set (tests).
pub fn sup_stale_ms() -> i64 {
    std::env::var("BOLD_SUP_STALE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SUP_STALE_MS)
}

/// The supervisor's status document: its text and its age in ms. `None` when there is no file, or when the
/// file is not one the supervisor side could have written (`safe_read`: a link, a second hard link, a stranger's
/// owner, over 4 MiB). helperd reads it as root from a directory a row can write.
fn sup_status(cfg: &Config) -> Option<(String, i64)> {
    sup_file(cfg, "status.json")
}

/// A file of the main tree's supervisor (`<state>/sup/<name>`): its text and its age in ms, read as `sup_status`.
pub fn sup_file(cfg: &Config, name: &str) -> Option<(String, i64)> {
    let p = Tree::Main.sup_dir(cfg).join(name);
    let owner = safe_read::svc_owner(cfg)?;
    let (text, f) = safe_read::read_to_string(&p, owner, 4 << 20).ok()?;
    let age = f
        .metadata()
        .ok()?
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(i64::MAX, |d| d.as_millis() as i64);
    Some((text, age))
}

/// The age of the supervisor's status file in ms; `None` when there is no readable file.
fn sup_age_ms(cfg: &Config) -> Option<i64> {
    sup_status(cfg).map(|(_, age)| age)
}

/// The supervisor's `guard` section from its status file, if it is fresh.
pub fn sup_guard(cfg: &Config) -> Option<Value> {
    let (text, age) = sup_status(cfg)?;
    if age > sup_stale_ms() {
        return None;
    }
    json::parse(&text).ok()?.get("guard").cloned()
}

/// Bytes under `dir`, counting allocated blocks (a sparse file counts what it uses), at most `max` entries.
/// Returns `(bytes, complete)`. Symlinks are not followed.
pub fn du(dir: &Path, max: usize) -> (u64, bool) {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0u64;
    let mut seen = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > max {
                return (total, false);
            }
            let Ok(m) = e.path().symlink_metadata() else {
                continue;
            };
            total += m.blocks() * 512;
            if m.is_dir() {
                stack.push(e.path());
            }
        }
    }
    (total, true)
}

/// The directories BoldOS writes, each walked on its own: the state root's subdirectories, the row logs, the
/// staging dir and the installed components.
fn owned_dirs(cfg: &Config) -> Vec<PathBuf> {
    owned_dirs_of(
        &cfg.state,
        &[
            Tree::Main.logs(cfg),
            cfg.staging.clone(),
            cfg.boldos_root.join("components"),
        ],
    )
}

/// A real directory, not a symlink to one (privilege review P5, 2026-12-14). Before, `is_dir()` followed a symlink:
/// a row (`_boldsvc` owns its logs) could put a symlink at the row logs or under the state root and make root's `du`
/// walk another tree.
fn real_dir(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn owned_dirs_of(state: &Path, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(state)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| real_dir(p))
        .collect();
    for p in extra {
        if real_dir(p) {
            v.push(p.clone());
        }
    }
    v
}

fn walk_top(cfg: &Config) {
    let mut v: Vec<(PathBuf, u64, bool)> = owned_dirs(cfg)
        .into_iter()
        .map(|p| {
            let (n, done) = du(&p, WALK_MAX);
            (p, n, done)
        })
        .collect();
    v.sort_by_key(|r| std::cmp::Reverse(r.1));
    v.truncate(8);
    *lock(&TOP) = Some((Instant::now(), bold_proto::time::now_ms(), v));
}

/// One guard tick: measure the disk, write an event on a band change, keep the reserve whole, and walk the
/// top consumers (below the floor, at most every `TOP_EVERY`).
pub fn tick(ctx: &Ctx, st: &State) {
    let (free, band) = room::refresh();
    let was = ctx.guard.band_seen.swap(band as u8, Ordering::SeqCst);
    if was != band as u8 {
        let sev = match band {
            Band::Ok => Sev::Info,
            Band::Low => Sev::Warn,
            Band::Critical => Sev::Error,
        };
        ctx.event(
            "guard.disk",
            sev,
            &format!("disk {}: {:.1} GB free", band.name(), free as f64 / 1e9),
            None,
            obj(vec![
                ("band", s(band.name())),
                ("free", n(free as f64)),
                ("floor", n(bold_proto::room::DISK_FLOOR as f64)),
            ]),
            None,
        );
    }
    let (_, _, pinned_before) = room::reserve_state();
    if band == Band::Ok {
        let _ = room::fill_reserve(&ctx.cfg.state);
    }
    let (have, released, pinned) = room::reserve_state();
    if pinned && !pinned_before {
        ctx.event(
            "guard.reserve",
            Sev::Error,
            "the reserve freed nothing when released: a snapshot holds its blocks",
            None,
            obj(vec![
                ("bytes", n(have as f64)),
                ("released", n(released as f64)),
            ]),
            None,
        );
    }
    let stale = lock(&TOP)
        .as_ref()
        .is_none_or(|(at, _, _)| at.elapsed() >= TOP_EVERY);
    if band != Band::Ok && stale {
        walk_top(&ctx.cfg);
    }
    // The supervisor watchdog: it acts only on a stuck process with a stale status file.
    supwatch::step(ctx, &st.sup_watch, || {
        sup_age_ms(&ctx.cfg).is_none_or(|a| a > sup_stale_ms())
    });
}

/// Start the guard thread. It ends with the process. Err when no thread can be had (helperd then refuses to start).
pub fn start(
    ctx: std::sync::Arc<Ctx>,
    st: std::sync::Arc<State>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("helperd-guard".into())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                tick(&ctx, &st);
                crate::snapshots::step(&ctx, &st.snapshots);
                crate::hog_events::step(&ctx, &st.hogs);
                crate::net_events::step(&ctx, &st.net);
                let until = Instant::now() + ctx.cfg.guard_tick;
                while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        })
}

/// `status.guard`.
pub fn view(ctx: &Ctx) -> Value {
    let g = &ctx.guard;
    let (have, released, pinned) = room::reserve_state();
    let top = lock(&TOP).as_ref().map_or(Value::Null, |(_, at, v)| {
        obj(vec![
            ("at_ms", n(*at as f64)),
            (
                "dirs",
                arr(v
                    .iter()
                    .map(|(p, bytes, done)| {
                        obj(vec![
                            ("path", s(&p.to_string_lossy())),
                            ("bytes", n(*bytes as f64)),
                            ("complete", b(*done)),
                        ])
                    })
                    .collect()),
            ),
        ])
    });
    let ev = ctx.event_counts();
    let free = room::free();
    obj(vec![
        (
            "disk",
            obj(vec![
                (
                    "band",
                    s(if free == u64::MAX {
                        "unknown"
                    } else {
                        room::band().name()
                    }),
                ),
                (
                    "free",
                    if free == u64::MAX {
                        Value::Null
                    } else {
                        n(free as f64)
                    },
                ),
                ("floor", n(bold_proto::room::DISK_FLOOR as f64)),
                ("critical", n(bold_proto::room::DISK_CRITICAL as f64)),
                ("top", top),
            ]),
        ),
        (
            "reserve",
            obj(vec![
                ("bytes", n(have as f64)),
                ("released", n(released as f64)),
                ("pinned", b(pinned)),
            ]),
        ),
        (
            "connections",
            obj(vec![
                ("open", n(g.conns.load(Ordering::Relaxed) as f64)),
                ("max", n(ctx.cfg.conn_max as f64)),
                ("evicted", n(g.evicted.load(Ordering::Relaxed) as f64)),
                (
                    "refused_busy",
                    n(g.refused_busy.load(Ordering::Relaxed) as f64),
                ),
                ("timed_out", n(g.timed_out.load(Ordering::Relaxed) as f64)),
                (
                    "accept_errors",
                    n(g.accept_errors.load(Ordering::Relaxed) as f64),
                ),
                ("no_thread", n(g.no_thread.load(Ordering::Relaxed) as f64)),
            ]),
        ),
        (
            "audit",
            obj(vec![
                (
                    "tier0_coalesced",
                    n(g.audit_coalesced.load(Ordering::Relaxed) as f64),
                ),
                (
                    "tier0_failed",
                    n(g.audit_failed.load(Ordering::Relaxed) as f64),
                ),
            ]),
        ),
        (
            "events",
            obj(vec![
                ("written", n(ev.written as f64)),
                ("dropped", n(ev.dropped as f64)),
                ("held", n(ev.held as f64)),
                ("bytes_today", n(ev.bytes_today as f64)),
            ]),
        ),
        ("sup", sup_guard(&ctx.cfg).unwrap_or(Value::Null)),
    ])
}

fn line(check: &str, want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine::new("guard", check, want, got, ok, detail).cut(80, 160)
}

/// A row that should carry the kill mark and does not: the exec wrapper did not run (no taskpolicy, or an exec path that
/// skipped it). None when the row needs no mark, carries it, or is not running (`marked` None).
fn pcontrol_line(id: &str, expected: bool, marked: Option<bool>) -> Option<VerifyLine> {
    (expected && marked == Some(false)).then(|| {
        line(
            &format!("pcontrol.{id}"),
            "main process marked taskpolicy -P kill",
            "not marked",
            false,
            "the row has priority background or pcontrolKill, but its main process has no process-control kill mark (docs/parts/guard.md, pcontrol)",
        )
    })
}

/// The `safety-ballast` line, from the supervisor's `guard.pcBallast` (docs/history/resource-guard-full.md, "The pcontrol ballast").
/// None when the supervisor has no such block (an older release) or the ballast is off. Ok: running and marked;
/// spent (killed by SIGKILL, held until there is room); waiting for room. Red: running without the kill mark (or
/// with flags that cannot be read), or down (a failed fill or spawn).
fn pc_ballast_line(pb: Option<&Value>) -> Option<VerifyLine> {
    let pb = pb?;
    let phase = pb.str_of("phase")?;
    let mb = pb.field("mb").and_then(Value::as_f64).unwrap_or(0.0);
    let want = format!("{mb:.0} MB marked taskpolicy -P kill");
    let room = pb.field("roomMb").and_then(Value::as_f64).unwrap_or(4096.0);
    let l =
        |got: &str, ok: bool, detail: &str| Some(line("safety-ballast", &want, got, ok, detail));
    match phase.as_str() {
        "off" => None,
        "running" => match pb.field("marked").and_then(Value::as_bool) {
            Some(true) => l("running, marked", true, ""),
            Some(false) => l(
                "running, not marked",
                false,
                "no kill mark: the kernel will not pick it at low swap (is /usr/sbin/taskpolicy there?); docs/parts/guard.md",
            ),
            None => l(
                "running, mark unreadable",
                false,
                "the supervisor could not read the ballast's pbi_flags",
            ),
        },
        "spent" => l(
            "spent",
            true,
            &format!("killed by SIGKILL (the kernel's low-swap action); back above {room:.0} MB free and 2 min of normal pressure"),
        ),
        "waiting" => l(
            "waiting",
            true,
            &format!("starts above {room:.0} MB free disk after 2 min of normal memory pressure"),
        ),
        _ => l(
            &format!(
                "{phase}: {}",
                pb.str_of("lastExit").unwrap_or_default()
            ),
            false,
            "the ballast exited without a SIGKILL (a failed fill); the supervisor tries again every 60 s",
        ),
    }
}

/// The `sup` line. Alive means kernel facts (`supwatch.rs`), never the mtime of `status.json`, which a row can
/// touch. `age_ms` is the status file's age (`None`: no readable file). Returns `None` for no line.
///
/// - Stopped, a zombie, no pid, or no CPU time for the window: red, whatever the file says.
/// - Alive and spending CPU, status fresh: ok.
/// - Alive and spending CPU, status stale: ok only on a full disk (the supervisor cannot rewrite the file
///   there, and a restart would not help); the detail says to free space and not restart. On a healthy disk
///   it is red: a running supervisor that does not write its status is not healthy.
/// - Launchctl not configured (a test rig): the file's age alone, as before, without any amber.
///
/// There is no amber: the verify line has `ok: bool` only, and `ok: true` with a hedge fails open (D8).
fn sup_line(health: &Health, age_ms: Option<i64>, stale_ms: i64, band: Band) -> Option<VerifyLine> {
    let want = "supervisor running and spending CPU";
    let stale = age_ms.is_none_or(|a| a > stale_ms);
    let age_txt = age_ms.map_or("no readable status.json".to_string(), |a| {
        format!("status.json is {} s old", a / 1000)
    });
    match health {
        Health::Unconfigured => match age_ms.filter(|a| *a > stale_ms) {
            None if age_ms.is_none() => Some(line(
                "sup",
                "a fresh status",
                "none",
                true,
                "the supervisor's guard state is not readable; svc lines report the supervisor itself",
            )),
            None => None,
            Some(age) => Some(line(
                "sup",
                &format!("status younger than {} s", stale_ms / 1000),
                &format!("supervisor status is {} s old", age / 1000),
                false,
                "bold-sup is stopped or wedged; its guard and memory lines are missing until it writes status.json again",
            )),
        },
        Health::NoJob(why) => Some(line(
            "sup",
            want,
            "no running process",
            false,
            &format!(
                "{why}; run boldos status --json, then launchctl print system/{}",
                bold_proto::paths::label("supd")
            ),
        )),
        Health::Stopped(pid) => Some(line(
            "sup",
            want,
            &format!("pid {pid} is stopped (SSTOP)"),
            false,
            "bold-sup was sent SIGSTOP; the watchdog sends SIGCONT, then kickstarts it. status.json is not evidence",
        )),
        Health::Zombie(pid) => Some(line(
            "sup",
            want,
            &format!("pid {pid} is a zombie"),
            false,
            "launchd has not reaped bold-sup; its status.json is not evidence",
        )),
        Health::Idle(pid, secs) => Some(line(
            "sup",
            want,
            &format!("pid {pid}: no CPU time for {secs} s"),
            false,
            "bold-sup is wedged (a live one ticks every 2 s); the watchdog restarts it when status.json is stale too",
        )),
        Health::Progressing(pid) if !stale => Some(line(
            "sup",
            want,
            &format!("pid {pid}, cpu advancing, {age_txt}"),
            true,
            "",
        )),
        Health::Progressing(pid) if band == Band::Critical => Some(line(
            "sup",
            want,
            &format!("pid {pid}, cpu advancing, {age_txt}"),
            true,
            "stale on a full disk; free space first; do not restart bold-sup",
        )),
        Health::Progressing(pid) => Some(line(
            "sup",
            &format!("status younger than {} s", stale_ms / 1000),
            &format!("pid {pid} runs but {age_txt}"),
            false,
            "bold-sup runs and the disk is not full, yet it does not write status.json; its guard and memory lines are missing",
        )),
        Health::Unknown(why) => Some(line(
            "sup",
            want,
            &format!("unknown: {why}"),
            false,
            &format!(
                "the watchdog has no fresh launchd answer for {} (is launchd blocked?); this is not evidence it runs",
                bold_proto::paths::label("supd")
            ),
        )),
    }
}

/// The `guard` verify lines: disk, reserve, connections, events, and the supervisor's memory and write state.
pub fn verify_lines(ctx: &Ctx, st: &State) -> Vec<VerifyLine> {
    let (free, band) = room::refresh();
    let gb = |x: u64| format!("{:.1} GB", x as f64 / 1e9);
    let mut v = vec![line(
        "disk.free",
        &format!(">= {} free", gb(bold_proto::room::DISK_FLOOR)),
        &if free == u64::MAX {
            "unknown".to_string()
        } else {
            gb(free)
        },
        // An unmeasured disk is red: `room` keeps the Ok band for it (so downloads are not refused on a statvfs
        // error), but a verify line must not call it healthy.
        band == Band::Ok && free != u64::MAX,
        if free == u64::MAX {
            "statvfs of the state volume failed: free space is not known"
        } else if band == Band::Ok {
            ""
        } else {
            "below the floor: no downloads, no new log segments; boldos status --json shows guard.disk.top"
        },
    )];
    let (have, _released, pinned) = room::reserve_state();
    let want = if ctx.cfg.test_mode && ctx.cfg.disk_fake.is_none() {
        0
    } else {
        ctx.cfg.reserve_bytes
    };
    if want > 0 {
        v.push(line(
            "reserve",
            &format!("{} MiB, releasable", want >> 20),
            &format!("{} MiB{}", have >> 20, if pinned { ", pinned by a snapshot" } else { "" }),
            !pinned && (have >= want || band != Band::Ok),
            "the reserve keeps the journal and audit writable on a full disk; pinned: see docs/parts/guard.md",
        ));
    }
    let g = &ctx.guard;
    let open = g.conns.load(Ordering::Relaxed);
    v.push(line(
        "connections",
        &format!("< {}", ctx.cfg.conn_max),
        &format!(
            "{open} open, {} refused busy",
            g.refused_busy.load(Ordering::Relaxed)
        ),
        open < ctx.cfg.conn_max,
        "",
    ));
    let ev = ctx.event_counts();
    v.push(line(
        "events",
        "held 0",
        &format!("held {}, dropped {}", ev.held, ev.dropped),
        ev.held == 0,
        "held lines wait in memory for the disk; dropped lines are counted in a log.dropped event",
    ));
    v.extend(crate::lifeboat::verify_now(
        &ctx.cfg,
        Some(&ctx.guard.probe),
        band,
    ));
    v.extend(crate::lifeboat::reserve_verify_now(&ctx.cfg));
    v.extend(crate::lifeboat::mlock_verify_now(&ctx.cfg));
    let health = supwatch::observe(ctx, &st.sup_watch);
    v.extend(sup_line(
        &health,
        sup_age_ms(&ctx.cfg),
        sup_stale_ms(),
        band,
    ));
    // A stopped or wedged supervisor's guard section is not shown even when the file looks fresh: a row can
    // touch it, and the text in it came from a process that is not running.
    let trusted = matches!(health, Health::Unconfigured | Health::Progressing(_));
    match sup_guard(&ctx.cfg).filter(|_| trusted) {
        None => {}
        Some(gd) => {
            let shed: Vec<String> = gd
                .field("shed")
                .and_then(Value::as_arr)
                .map(|a| a.iter().filter_map(|x| x.str_of("id")).collect())
                .unwrap_or_default();
            // A missing pressure level is unknown, not normal (it read as 0 before 2026-12-12).
            let level = gd.field("pressure").and_then(Value::as_i64);
            v.push(line(
                "memory",
                "pressure normal, nothing shed",
                &format!(
                    "pressure {}, shed [{}]",
                    level.map_or("unknown".to_string(), |l| l.to_string()),
                    shed.join(", ")
                ),
                shed.is_empty() && level.is_some_and(|l| l < 2),
                "rows stopped for memory pressure come back after 2 minutes of normal pressure",
            ));
            v.extend(pc_ballast_line(gd.field("pcBallast")));
            for r in gd
                .field("rows")
                .and_then(Value::as_arr)
                .into_iter()
                .flatten()
            {
                let id = r.str_of("id").unwrap_or_default();
                let flag = |k: &str| r.field(k).and_then(Value::as_bool) == Some(true);
                if let Some(l) = pcontrol_line(
                    &id,
                    flag("pcontrolKill"),
                    r.field("pcontrolMarked").and_then(Value::as_bool),
                ) {
                    v.push(l);
                }
                if flag("throttled") || flag("stopped") {
                    let w = r
                        .field("writtenBytes")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let bud = r
                        .field("budgetBytes")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    v.push(line(
                        &format!("writes.{id}"),
                        &format!("<= {:.1} GB/day", bud / 1e9),
                        &format!(
                            "{:.1} GB today, {}",
                            w / 1e9,
                            if flag("stopped") {
                                "stopped"
                            } else {
                                "throttled"
                            }
                        ),
                        false,
                        "over its writeBudgetGbDay; it is lifted at the next UTC day",
                    ));
                }
            }
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Privilege review P5 (2026-12-14): a symlink at a walked path (the row logs, staging, a state subdirectory) is not
    /// walked. Red on the old `is_dir()`, which followed it.
    #[test]
    fn a_symlinked_dir_is_not_walked() {
        let t = std::env::temp_dir().join(format!("bold-owned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let (state, other) = (t.join("state"), t.join("other"));
        std::fs::create_dir_all(state.join("real")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, state.join("link")).unwrap();
        std::os::unix::fs::symlink(&other, t.join("logs")).unwrap();
        std::fs::create_dir_all(t.join("staging")).unwrap();
        let got = owned_dirs_of(&state, &[t.join("logs"), t.join("staging")]);
        assert!(
            !got.contains(&state.join("link")) && !got.contains(&t.join("logs")),
            "symlinks are not walked: {got:?}"
        );
        // Negative control: the real directories are.
        assert!(
            got.contains(&state.join("real")) && got.contains(&t.join("staging")),
            "{got:?}"
        );
        let _ = std::fs::remove_dir_all(&t);
    }

    fn red(h: &Health, age: Option<i64>, band: Band) -> bool {
        !sup_line(h, age, SUP_STALE_MS, band).unwrap().ok
    }

    #[test]
    fn a_marked_row_without_the_mark_is_red_and_nothing_else_is() {
        let red = pcontrol_line("r", true, Some(false)).expect("expected a mark, none found");
        assert!(!red.ok && red.check == "pcontrol.r");
        // Negative controls: marked, not running, or no mark wanted.
        assert!(pcontrol_line("r", true, Some(true)).is_none());
        assert!(pcontrol_line("r", true, None).is_none());
        assert!(pcontrol_line("r", false, Some(false)).is_none());
    }

    #[test]
    fn the_pc_ballast_line_is_red_only_when_it_should_run_and_does_not_or_is_unmarked() {
        let pb = |phase: &str, marked: Value| {
            Value::Obj(vec![
                ("phase".into(), Value::Str(phase.into())),
                ("mb".into(), Value::Num(1536.0)),
                ("marked".into(), marked),
                ("lastExit".into(), Value::Str("exit 71".into())),
            ])
        };
        let ok = |v: &Value| pc_ballast_line(Some(v)).map(|l| l.ok);
        assert_eq!(ok(&pb("running", Value::Bool(true))), Some(true));
        assert_eq!(
            ok(&pb("spent", Value::Null)),
            Some(true),
            "a kernel kill is the ballast working"
        );
        assert_eq!(ok(&pb("waiting", Value::Null)), Some(true));
        // Negative controls: not marked, mark unreadable, down.
        assert_eq!(ok(&pb("running", Value::Bool(false))), Some(false));
        assert_eq!(ok(&pb("running", Value::Null)), Some(false));
        let down = pc_ballast_line(Some(&pb("down", Value::Null))).unwrap();
        assert!(!down.ok && down.got.contains("exit 71"), "{}", down.got);
        assert!(pc_ballast_line(Some(&pb("off", Value::Null))).is_none());
        assert!(
            pc_ballast_line(None).is_none(),
            "an older supervisor has no block"
        );
    }

    #[test]
    fn the_sup_line_follows_the_process_not_the_status_file() {
        let fresh = Some(1_000);
        let old = Some(90_000);
        // A fresh status.json proves nothing: a stopped, zombie, wedged or missing process is red anyway.
        // (Negative control: the file-age rule of 176024d gave ok for every one of these.)
        assert!(red(&Health::Stopped(7), fresh, Band::Ok));
        assert!(red(&Health::Zombie(7), fresh, Band::Ok));
        assert!(red(&Health::Idle(7, 90), fresh, Band::Ok));
        assert!(red(&Health::NoJob("x".into()), fresh, Band::Ok));
        // Alive and spending CPU with a fresh file: ok.
        assert!(!red(&Health::Progressing(7), fresh, Band::Ok));
        // Alive, stale file: ok only on a full disk, and the detail says not to restart.
        let full = sup_line(&Health::Progressing(7), old, SUP_STALE_MS, Band::Critical).unwrap();
        assert!(
            full.ok && full.detail.contains("do not restart bold-sup"),
            "{}",
            full.detail
        );
        assert!(full.detail.contains("free space first"));
        assert!(red(&Health::Progressing(7), old, Band::Ok));
        assert!(red(&Health::Progressing(7), None, Band::Ok));
        // No amber anywhere (D8): every line is a plain bool and none says "amber" or "unknown".
        for h in [
            Health::Unconfigured,
            Health::Stopped(7),
            Health::Progressing(7),
            Health::Idle(7, 70),
        ] {
            for band in [Band::Ok, Band::Critical] {
                for age in [None, fresh, old] {
                    if let Some(l) = sup_line(&h, age, SUP_STALE_MS, band) {
                        assert!(!l.detail.contains("amber") && !l.got.starts_with("unknown"));
                    }
                }
            }
        }
    }

    #[test]
    fn no_fresh_launchd_answer_is_red_and_says_unknown() {
        for age in [None, Some(1_000)] {
            let l = sup_line(
                &Health::Unknown("launchd's last answer is 70 s old".into()),
                age,
                SUP_STALE_MS,
                Band::Ok,
            )
            .unwrap();
            assert!(
                !l.ok && l.got.starts_with("unknown") && l.got.contains("70 s"),
                "{l:?}"
            );
        }
    }

    #[test]
    fn without_launchctl_the_file_age_is_all_there_is_and_a_full_disk_is_not_amber() {
        let none = sup_line(&Health::Unconfigured, None, SUP_STALE_MS, Band::Ok).unwrap();
        assert!(none.ok && none.got == "none", "no file is not a stale file");
        assert!(sup_line(&Health::Unconfigured, Some(3_000), SUP_STALE_MS, Band::Ok).is_none());
        for band in [Band::Ok, Band::Critical] {
            let stale = sup_line(&Health::Unconfigured, Some(90_000), SUP_STALE_MS, band).unwrap();
            assert!(
                !stale.ok,
                "a stale file with no process facts is red, never amber"
            );
            assert!(stale.got.contains("90 s old"), "{}", stale.got);
        }
    }

    #[test]
    fn sup_age_reads_the_file_and_the_env_overrides_the_limit() {
        let d = std::env::temp_dir().join(format!("bh-sup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sup/sup")).unwrap();
        let mut cfg = Config::under(&d, &d);
        cfg.test_mode = true;
        cfg.svc_root = d.clone();
        assert_eq!(sup_age_ms(&cfg), None);
        std::fs::write(d.join("sup/sup/status.json"), "{}").unwrap();
        let age = sup_age_ms(&cfg).unwrap();
        assert!((0..5_000).contains(&age), "{age}");
        assert_eq!(sup_stale_ms(), SUP_STALE_MS);
        // A hard link to a file elsewhere, and a symlink, are not the supervisor's file: no age, no guard.
        std::fs::write(d.join("elsewhere"), "{\"guard\":{}}").unwrap();
        std::fs::remove_file(d.join("sup/sup/status.json")).unwrap();
        std::fs::hard_link(d.join("elsewhere"), d.join("sup/sup/status.json")).unwrap();
        assert_eq!(sup_age_ms(&cfg), None, "hard link");
        assert!(sup_guard(&cfg).is_none());
        std::fs::remove_file(d.join("sup/sup/status.json")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("sup/sup/status.json")).unwrap();
        assert_eq!(sup_age_ms(&cfg), None, "symlink");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn du_counts_blocks_and_stops_at_the_cap() {
        let d = std::env::temp_dir().join(format!("bh-du-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/b/f"), vec![1u8; 200_000]).unwrap();
        // A sparse file counts the blocks it uses, not its length (negative control for len-based counting).
        let sp = std::fs::File::create(d.join("sparse")).unwrap();
        sp.set_len(1 << 30).unwrap();
        let (bytes, done) = du(&d, 100);
        assert!(done);
        assert!((200_000..1 << 20).contains(&bytes), "{bytes}");
        let (_, done) = du(&d, 2);
        assert!(!done, "the cap ends the walk");
        let _ = std::fs::remove_dir_all(&d);
    }
}
