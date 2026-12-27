//! The supervisor watchdog (decisions D7 and D8, `docs/parts/guard.md`). helperd judges whether `bold-sup`
//! is alive from kernel facts, never from the mtime of `status.json`: a supervisor row runs as `_boldsvc`, the
//! owner of that file, and can `touch` it.
//!
//! The facts, read as root: the pid launchd reports for the supervisor job (`launchctl print system/<label>`),
//! the process state (`ps -o state=`: `T` is SSTOP, `Z` a zombie), and its CPU time (`ps -o time=`), which must
//! advance over the window. A supervisor ticks every 2 s, so a live one always spends some CPU time.
//!
//! Verdicts (`Health`) feed two places: the `sup` verify line (`guard::sup_line`), and the watchdog in the
//! guard thread (`step`). The watchdog acts only when the process is stopped or has spent no CPU for
//! `sup_wedge` AND `status.json` is stale. A live supervisor on a full disk has a stale file and an advancing
//! CPU clock: the watchdog never touches it ("free space first; do not restart bold-sup").
//!
//! Action: SIGCONT, wait `sup_cont_wait`, look again; still stuck: `launchctl kickstart -k system/<label>`.
//! Each step is an event. At most one action per `sup_cooldown`; inside it the watchdog only reports.

use crate::{deadman, exec, lock, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{n, obj, s};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// CPU time (hundredths of a second) the supervisor must spend after SIGCONT to count as running again.
const CONT_CPU_MIN_CS: u64 = 3;

/// What the kernel and launchd say about the supervisor job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    /// No launchctl is configured (a test rig): nothing is known, and `status.json` is all there is.
    Unconfigured,
    /// launchd has no running process for the job, or `ps` cannot see it. The text says which.
    NoJob(String),
    /// SSTOP (`ps` state `T`): something sent SIGSTOP.
    Stopped(u32),
    /// A zombie (`Z`).
    Zombie(u32),
    /// Running but with no CPU time for this many seconds (at least `sup_wedge`).
    Idle(u32, u64),
    /// Running and spending CPU time.
    Progressing(u32),
    /// No fresh launchd answer (`probe.rs`): nothing is known, and the text says why. Red, never healthy.
    Unknown(String),
}

impl Health {
    /// A stuck process: stopped, or no CPU for the whole window.
    pub fn stuck(&self) -> bool {
        matches!(self, Health::Stopped(_) | Health::Idle(..))
    }
}

/// `ps -o state=,time=` for one pid: the state letter(s) and the CPU time in hundredths of a second.
/// `time=` is `[[d-]h:]m:ss.cc` (macOS prints `m:ss.cc`).
pub fn parse_ps(text: &str) -> Option<(String, u64)> {
    let mut it = text.split_whitespace();
    let state = it.next()?.to_string();
    let t = it.next()?;
    let (days, rest) = t
        .split_once('-')
        .map_or((0u64, t), |(d, r)| (d.parse().unwrap_or(0), r));
    let mut cs = 0u64;
    let mut parts: Vec<&str> = rest.split(':').collect();
    let secs = parts.pop()?;
    let (whole, frac) = secs.split_once('.').unwrap_or((secs, "0"));
    cs += whole.parse::<u64>().ok()? * 100;
    let frac2: String = frac.chars().chain("00".chars()).take(2).collect();
    cs += frac2.parse::<u64>().ok()?;
    let mut mult = 60u64 * 100;
    for p in parts.iter().rev() {
        cs += p.parse::<u64>().ok()? * mult;
        mult *= 60;
    }
    cs += days * 86_400 * 100;
    Some((state, cs))
}

/// What one look at the process gave.
struct Sample {
    pid: u32,
    state: String,
    cpu_cs: u64,
}

/// The supervisor's pid from launchd. `live`: ask now (the guard thread; the answer is kept in `probe`), else the
/// kept answer (`verify`: no `launchctl` on the request path). Err(true, why): no pid; Err(false, why): unknown.
fn pid_of(ctx: &Ctx, live: bool) -> Result<u32, (bool, String)> {
    let label = crate::plists::label("supd");
    if live {
        let o = deadman::launchctl(&ctx.cfg, &["print", &format!("system/{label}")]);
        crate::probe::record(&ctx.guard.probe, &label, &o);
        return match crate::probe::classify(&o) {
            Ok(Some(pid)) => Ok(pid),
            Ok(None) => Err((true, format!("launchd shows no pid for {label}"))),
            Err(why) => Err((false, why)),
        };
    }
    // The watchdog looks every `sup_sample`; three of those (at least `probe::STALE`) without one is unknown.
    let max = crate::probe::STALE.max(ctx.cfg.sup_sample.saturating_mul(3));
    match crate::probe::launchd(Some(&ctx.guard.probe), &label, max) {
        crate::probe::Fact::Known { pid: Some(p), .. } => Ok(p),
        crate::probe::Fact::Known { pid: None, .. } => {
            Err((true, format!("launchd shows no pid for {label}")))
        }
        crate::probe::Fact::Unknown(why) => Err((false, why)),
    }
}

/// The process now. The errors are as in `pid_of`.
fn look(ctx: &Ctx, pid: u32) -> Result<Sample, (bool, String)> {
    let cfg = &ctx.cfg;
    let o = exec::run(
        &cfg.ps,
        &["-o", "state=,time=", "-p", &pid.to_string()],
        &cfg.state,
        Duration::from_secs(5),
    );
    match parse_ps(&o.stdout) {
        Some((state, cpu_cs)) if o.success() => Ok(Sample { pid, state, cpu_cs }),
        _ if o.timed_out || o.spawn_error.is_some() || o.cut() => {
            Err((false, format!("ps gave no answer: {}", o.why())))
        }
        _ => Err((true, format!("ps cannot see pid {pid}"))),
    }
}

/// `s6-supervise` with no argument says its usage and exits with this.
const S6_USAGE: i32 = 100;

/// Can this Mac run a service at all: does this release's `s6-supervise` run, and do both supervisors that a BoldOS
/// install always has answer? Asked by `setup.apply`: 0.1.91 on macOS 26 ended its setup with exit 0, and no service
/// could start. A supervisor that has just been started gets `svc_settle`. Err: a line for a person.
pub fn services_can_run(cfg: &crate::Config) -> Result<(), String> {
    use crate::tree::{Budget, Tree};
    if !cfg.sup_judge {
        return Ok(());
    }
    let exe = cfg.boldos_root.join("current/libexec/s6/bin/s6-supervise");
    let o = exec::run(&exe, &[], &cfg.state, Duration::from_secs(30));
    if o.code != Some(S6_USAGE) {
        return Err(format!(
            "no service can start on this Mac: s6-supervise does not run ({} {})",
            o.why(),
            o.stderr_tail()
        ));
    }
    let end = Instant::now() + cfg.svc_settle;
    for t in [Tree::Main, Tree::Root] {
        while t.children(cfg, Budget::Short).is_none() {
            if Instant::now() >= end {
                return Err(format!(
                    "no service can start on this Mac: the supervisor {} does not answer",
                    crate::plists::label(t.daemon())
                ));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    Ok(())
}

/// The watchdog's memory. Lives in `guard::State`.
#[derive(Default)]
pub struct Watch {
    pid: Option<u32>,
    cpu_cs: u64,
    /// When the CPU clock last moved (or the pid was first seen).
    moved: Option<Instant>,
    sampled: Option<Instant>,
    health: Option<Health>,
    /// SIGCONT sent at this time; the re-check is due `sup_cont_wait` later.
    conted: Option<Instant>,
    /// The CPU clock when SIGCONT was sent.
    cont_cpu: u64,
    last_action: Option<Instant>,
    last_report: Option<Instant>,
}

/// Pure part: fold one sample into the watch and name the health.
fn judge(w: &mut Watch, smp: &Result<Sample, String>, now: Instant, wedge: Duration) -> Health {
    let smp = match smp {
        Ok(x) => x,
        Err(why) => {
            w.pid = None;
            return Health::NoJob(why.clone());
        }
    };
    if w.pid != Some(smp.pid) {
        // A new process: its clock starts now.
        w.pid = Some(smp.pid);
        w.moved = Some(now);
    } else if smp.cpu_cs != w.cpu_cs {
        w.moved = Some(now);
    }
    w.cpu_cs = smp.cpu_cs;
    if smp.state.starts_with('Z') {
        return Health::Zombie(smp.pid);
    }
    if smp.state.starts_with('T') {
        return Health::Stopped(smp.pid);
    }
    let idle = now.saturating_duration_since(w.moved.unwrap_or(now));
    if idle >= wedge {
        Health::Idle(smp.pid, idle.as_secs())
    } else {
        Health::Progressing(smp.pid)
    }
}

/// Look now and return the health. `verify` calls this: the pid is the watchdog's last launchd answer (no
/// `launchctl` here), the process state and CPU clock are read now (`ps`, 5 s timeout).
pub fn observe(ctx: &Ctx, w: &Mutex<Watch>) -> Health {
    observe_with(ctx, w, false)
}

fn observe_with(ctx: &Ctx, w: &Mutex<Watch>, live: bool) -> Health {
    if !ctx.cfg.sup_judge || ctx.cfg.launchctl.as_os_str().is_empty() {
        return Health::Unconfigured;
    }
    let smp = pid_of(ctx, live).and_then(|pid| look(ctx, pid));
    let now = Instant::now();
    let mut w = lock(w);
    let smp = match smp {
        Ok(x) => Ok(x),
        Err((true, why)) => Err(why),
        Err((false, why)) => {
            if live {
                // The next look waits its turn: a launchd that does not answer is not asked at every tick.
                w.sampled = Some(now);
            }
            return Health::Unknown(why);
        }
    };
    let h = judge(&mut w, &smp, now, ctx.cfg.sup_wedge);
    // Only the watchdog's own look counts for its turn. Before, each `verify` did too: a `verify` every few seconds kept
    // the watchdog from asking launchd, and after `probe::STALE` the line was red (seen on a real Mac, 2026-12-26).
    if live {
        w.sampled = Some(now);
    }
    w.health = Some(h.clone());
    h
}

fn send_cont(pid: u32) -> Result<(), String> {
    if pid <= 1 {
        return Err(format!("refusing to signal pid {pid}"));
    }
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGCONT,
    )
    .map_err(|e| e.to_string())
}

/// One watchdog step, from the guard tick. `stale`: is `status.json` older than the stale limit, or unreadable? It is asked
/// after the look (`launchctl` and `ps`, two child processes), so a file written during the look counts.
pub fn step(ctx: &Ctx, w: &Mutex<Watch>, stale: impl FnOnce() -> bool) {
    let cfg = &ctx.cfg;
    if !cfg.sup_judge || cfg.launchctl.as_os_str().is_empty() {
        return;
    }
    let now = Instant::now();
    {
        let w = lock(w);
        if w.sampled
            .is_some_and(|t| now.saturating_duration_since(t) < cfg.sup_sample)
        {
            return;
        }
    }
    let health = observe_with(ctx, w, true);
    let stale = stale();
    let mut w = lock(w);
    let label = crate::plists::label("supd");
    // Phase 2: SIGCONT was sent; look again once `sup_cont_wait` has passed.
    if let Some(at) = w.conted {
        if now.saturating_duration_since(at) < cfg.sup_cont_wait {
            return;
        }
        if matches!(health, Health::Unknown(_)) {
            // Nobody knows: look again, and restart nothing.
            return;
        }
        w.conted = None;
        // Recovered: running, and either the file is fresh again or the CPU clock moved well past what the
        // signal itself costs (delivering SIGCONT spends a hundredth of a second or so).
        let moved = w.cpu_cs.saturating_sub(w.cont_cpu) >= CONT_CPU_MIN_CS;
        let alive = !matches!(
            health,
            Health::Stopped(_) | Health::Zombie(_) | Health::NoJob(_)
        );
        if alive && (!stale || moved) {
            drop(w);
            ctx.event(
                "guard.sup.recovered",
                Sev::Info,
                "the supervisor runs again after SIGCONT; no restart",
                None,
                obj(vec![("health", s(&format!("{health:?}")))]),
                None,
            );
            return;
        }
        w.last_action = Some(now);
        drop(w);
        let o = deadman::launchctl(cfg, &["kickstart", "-k", &format!("system/{label}")]);
        let ok = o.success();
        ctx.event(
            "guard.sup.kickstart",
            if ok { Sev::Warn } else { Sev::Error },
            &if ok {
                format!(
                    "the supervisor still did not run after SIGCONT: kickstart -k system/{label}"
                )
            } else {
                format!(
                    "kickstart -k system/{label} failed: {} {}",
                    o.why(),
                    o.stderr_tail()
                )
            },
            None,
            obj(vec![("ok", bold_proto::json::b(ok))]),
            None,
        );
        return;
    }
    // Phase 1: act only on a stuck process whose status file is also stale.
    if !(health.stuck() && stale) {
        return;
    }
    let (pid, what) = match &health {
        Health::Stopped(p) => (*p, "is stopped (SSTOP)".to_string()),
        Health::Idle(p, secs) => (*p, format!("has had no CPU time for {secs} s")),
        _ => return,
    };
    let limited = w
        .last_action
        .is_some_and(|t| now.saturating_duration_since(t) < cfg.sup_cooldown);
    if limited {
        let report = w
            .last_report
            .is_none_or(|t| now.saturating_duration_since(t) >= cfg.sup_cooldown);
        if report {
            w.last_report = Some(now);
            drop(w);
            ctx.event(
                "guard.sup.wedged",
                Sev::Error,
                &format!("the supervisor (pid {pid}) {what} and status.json is stale; acted less than {} s ago, so only reporting", cfg.sup_cooldown.as_secs()),
                None,
                obj(vec![("pid", n(f64::from(pid)))]),
                None,
            );
        }
        return;
    }
    w.last_action = Some(now);
    w.conted = Some(now);
    w.cont_cpu = w.cpu_cs;
    drop(w);
    let sent = send_cont(pid);
    ctx.event(
        "guard.sup.wedged",
        Sev::Error,
        &format!(
            "the supervisor (pid {pid}) {what} and status.json is stale: SIGCONT {}",
            match &sent {
                Ok(()) => "sent".to_string(),
                Err(e) => format!("failed ({e})"),
            }
        ),
        None,
        obj(vec![("pid", n(f64::from(pid)))]),
        None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(pid: u32, state: &str, cpu: u64) -> Result<Sample, String> {
        Ok(Sample {
            pid,
            state: state.into(),
            cpu_cs: cpu,
        })
    }

    #[test]
    fn ps_time_parses() {
        assert_eq!(parse_ps("S      0:01.23\n"), Some(("S".into(), 123)));
        assert_eq!(parse_ps("Ss  12:34.5"), Some(("Ss".into(), 75_450)));
        assert_eq!(parse_ps("T 1:02:03.04"), Some(("T".into(), 372_304)));
        assert_eq!(
            parse_ps("S 2-01:00:00"),
            Some(("S".into(), 17_280_000 + 360_000))
        );
        assert_eq!(parse_ps(""), None);
        assert_eq!(parse_ps("S abc"), None);
    }

    #[test]
    fn judge_reads_state_and_the_cpu_clock_not_the_status_file() {
        let wedge = Duration::from_secs(60);
        let t0 = Instant::now();
        let mut w = Watch::default();
        assert_eq!(
            judge(&mut w, &ok(7, "S", 100), t0, wedge),
            Health::Progressing(7)
        );
        // CPU moves: still progressing, and the window restarts.
        let t1 = t0 + Duration::from_secs(50);
        assert_eq!(
            judge(&mut w, &ok(7, "S", 101), t1, wedge),
            Health::Progressing(7)
        );
        // No CPU for 59 s: not yet. For 60 s: idle.
        assert_eq!(
            judge(
                &mut w,
                &ok(7, "S", 101),
                t1 + Duration::from_secs(59),
                wedge
            ),
            Health::Progressing(7)
        );
        assert_eq!(
            judge(
                &mut w,
                &ok(7, "S", 101),
                t1 + Duration::from_secs(60),
                wedge
            ),
            Health::Idle(7, 60)
        );
        // A stopped process is stopped at once, whatever its clock says.
        assert_eq!(
            judge(&mut w, &ok(7, "T", 500), t1, wedge),
            Health::Stopped(7)
        );
        assert_eq!(
            judge(&mut w, &ok(7, "Z", 500), t1, wedge),
            Health::Zombie(7)
        );
        // A new pid restarts the window; no pid is NoJob.
        assert_eq!(
            judge(&mut w, &ok(9, "S", 1), t1 + Duration::from_secs(500), wedge),
            Health::Progressing(9)
        );
        assert!(matches!(
            judge(&mut w, &Err("no".into()), t1, wedge),
            Health::NoJob(_)
        ));
    }
}
