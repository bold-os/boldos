//! `bold finish <id> <exitcode> <signal> [name pid]`: the ./finish of every service. s6-supervise
//! runs it after each exit with the exit code (256 when killed by a signal) and the signal number.
//! This is where the restart policy (backoff.rs) runs, ONCE PER EXIT, so it holds even while the
//! Bold daemon is down or restarting:
//!   * an asked-for exit (a fresh intent marker from stop/restart, or a plain `s6-svc -d` on a
//!     server) is not a failure;
//!   * restart → write not-before = now + delay; `bold run` sleeps until then;
//!   * failed (5 in 10 min, or exit 78) / hold (a lifeboat memory kill: its log names the row's own process,
//!     `backoff::lifeboat_exit`, or its kill record explains the exit, `backoff::record_exit`; its CPU or disk kill counts) → touch ./down and exit 125, which tells
//!     s6-supervise to stop wanting the service up (s6-supervise.c `finish_z`). The down file keeps it
//!     down even if its supervisor is replaced.

use crate::backoff::{exit_hold, lifeboat_exit, line_decides, on_exit, pcontrol_shed, record_exit, signal_name, Action, Exit, LifeboatExit};
use crate::ctx::Ctx;
use crate::state::{self, Bo, LastExit, Policy};
use crate::sys;

/// How long ./finish may spend on the group: the row's grace, at most MAX_GROUP_WAIT_MS (s6's
/// timeout-finish is 10 s and would SIGKILL ./finish itself), and BOLD_GROUP_GRACE_MS overrides it for tests.
const MAX_GROUP_WAIT_MS: u64 = 7000;
fn group_grace_ms(grace_s: f64) -> u64 {
    std::env::var("BOLD_GROUP_GRACE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(((grace_s * 1000.0) as u64).min(MAX_GROUP_WAIT_MS))
}

/// s6-supervise runs ./run in its own session (setsid), so the service leads a group with pgid ==
/// its pid, and signals only that pid. When the main process has exited, SIGTERM what is left of its
/// group, then SIGKILL after `grace_ms`, and return when the group is empty (at most 3 s more).
/// Pid reuse: a group id cannot be reused while a member lives, and an empty group answers ESRCH, so
/// nothing is signalled then. A live process under the leader's pid with another start time than
/// the pid record means the pid was reused: skipped. Never the supervisor's own group, never 0 or 1.
/// A child that called setsid itself left the group and is not covered (docs/parts/guard.md).
pub fn reap_group(ctx: &Ctx, id: &str, pgid: i32, grace_ms: u64) -> Option<String> {
    if std::env::var("BOLD_TEST_DISABLE_GROUP_REAP").is_ok() {
        return Some(format!("group reap DISABLED (negative-control test): group {pgid} left running"));
    }
    if pgid <= 1 || pgid == sys::own_pgid() || !sys::group_alive(pgid) {
        return None;
    }
    if let Some((rp, start)) = state::read_pid_record(ctx, id) {
        if rp == pgid && sys::alive(pgid) && sys::start_time_us(pgid).is_some_and(|s| s != start) {
            return Some(format!("pid {pgid} was reused (start time differs); its group left alone"));
        }
    }
    let members = group_members(pgid);
    let _ = sys::send_signal(-pgid, sys::SIGTERM);
    let wait = |ms: u64| {
        let end = sys::now_ms() + ms as f64;
        while sys::now_ms() < end && sys::group_alive(pgid) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };
    wait(grace_ms);
    let mut how = "SIGTERM";
    if sys::group_alive(pgid) {
        let _ = sys::send_signal(-pgid, sys::SIGKILL);
        how = "SIGKILL after the grace";
        wait(3000);
    }
    Some(format!("process group {pgid} had {members} member(s) left; ended with {how}"))
}

/// How many processes are in group `pgid` (the in-process process table; 0 when the sysctl fails). Only for the
/// log line and the `row.remove` event: nothing decides on it. Until 2026-12-14 this spawned `/bin/ps` with a
/// blocking `output()`, inside the supervisor's request loop on a reload (review round 3, Astra #28).
pub fn group_members(pgid: i32) -> usize {
    sys::proc_table().map_or(0, |t| t.iter().filter(|r| r.pgid == pgid).count())
}

/// (total, avail) swap bytes. Tests only: `<state>/box-resources/swap` holding `total,avail` is read instead of the sysctl
/// (an environment variable does not reach ./finish, which s6-supervise starts).
fn swap_reading(ctx: &Ctx) -> Option<(u64, u64)> {
    match std::fs::read_to_string(ctx.state.join("box-resources/swap")) {
        Ok(t) => {
            let (a, b) = t.trim().split_once(',')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        }
        Err(_) => sys::swap_usage(),
    }
}

pub fn cmd_finish(ctx: &Ctx, id: &str, args: &[String]) -> i32 {
    let pid: Option<i32> = args.get(3).and_then(|a| a.parse().ok());
    let row = match crate::run::load_row(ctx, id) {
        Ok(r) => r,
        Err(_) => {
            // The row is no longer in the registry (it was removed, then reload released it), or the
            // registry cannot be read now. The group still ends with the main pid: before 2026-12-11 this
            // returned here, and 192 children of a removed row ran on as orphans. No backoff for it.
            if let Some(p) = pid {
                if let Some(line) = reap_group(ctx, id, p, group_grace_ms(crate::registry::DEFAULT_STOP_GRACE_S)) {
                    logeln!("bold-sup finish: {id}: not in the registry; {line}");
                }
            }
            return 0;
        }
    };
    let now = sys::now_ms();
    let code: i32 = args.first().and_then(|a| a.parse().ok()).unwrap_or(0);
    let signum: i32 = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(0);
    let (code, signal) = if code == 256 { (None, Some(signal_name(signum))) } else { (Some(code), None) };
    // Every exit of the row ends its whole process group, not only the main pid (s6 signals only that).
    if let Some(p) = pid {
        if let Some(line) = reap_group(ctx, id, p, group_grace_ms(row.grace_s())) {
            logeln!("bold-sup finish: {id}: {line}");
        }
    }
    let mut bo = Bo::read(ctx, id);
    bo.last_exit = Some(LastExit { code, signal: signal.clone(), at: now });
    // `bold run` slept until then: the sleep is no healthy run.
    let mut slept_until = 0.0;
    if let Policy::Backoff { until } = bo.policy {
        slept_until = until;
        bo.policy = Policy::Ok;
    }

    let rec = state::read_pid_record(ctx, id).filter(|(p, _)| pid.is_none_or(|x| x == *p));
    // s6 never kills a row with stop grace 0, so its stop may take the whole life of the process.
    let ran_s = rec.map_or(0.0, |(_, st)| (now - st as f64 / 1000.0) / 1000.0);
    let grace_s = if row.stop_grace_s > 0.0 { row.stop_grace_s } else { ran_s };
    if let Some(what) = state::take_intent(ctx, id, now, grace_s) {
        bo.write(ctx, id);
        logeln!("bold-sup finish: {id}: exit by request ({what}); not counted");
        return 0;
    }
    let st = crate::s6::read_status(std::path::Path::new("."));
    if row.is_server() && st.is_some_and(|s| !s.want_up) {
        bo.write(ctx, id);
        return 0; // a plain down (s6-svc -d / -D): not a failure
    }
    let started_at = rec.map_or(now, |(_, st)| st as f64 / 1000.0).max(slept_until).min(now);
    let (main_pid, start_us) = (pid.or(rec.map(|(p, _)| p)), rec.map(|(_, st)| st));
    // The lifeboat first: its line names this exact process (pid + start time). The last-resort tier writes its
    // `kill` line just after the SIGKILL, so a SIGKILL with no line yet gets one more look 250 ms later.
    let lifeboat = state::read_lifeboat(ctx).and_then(|k| {
        lifeboat_exit(main_pid, start_us, &k, now).or_else(|| {
            if signal.as_deref() != Some("SIGKILL") || start_us.is_none() {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            state::read_lifeboat(ctx).and_then(|k| lifeboat_exit(main_pid, start_us, &k, sys::now_ms()))
        })
    });
    if let Some(LifeboatExit::Count(why)) = &lifeboat {
        logeln!("bold-sup finish: {id}: {why}");
    }
    // kills.json as last read: the 500 ms second look below refreshes it, and the pcontrol rule reads it after.
    let record = std::cell::RefCell::new(state::read_kills(ctx, now));
    // A lifeboat CPU or disk kill decides alone (`exit_hold`): the memory rules and the pcontrol mark are not asked. The
    // same holds for a CPU or disk kill that only the structured record (kills.json) names (round-2 #26, 2026-12-14).
    let oom = exit_hold(
        lifeboat,
        || {
            let mut oom = record_exit(signal.as_deref(), main_pid, start_us, &record.borrow(), now);
            // kills.json is written before the lifeboat's first signal, but it waits at most 200 ms for a slow disk: a
            // row that died of SIGTERM or SIGKILL with no record yet gets one more look 500 ms later, when the lifeboat
            // runs armed. That look reads the lifeboat's own line again first (the exact match), then the records.
            // A `runaway` that the record names gets the same look: only the line can judge it (`line_decides`).
            let no_record = || oom.is_none() && main_pid.is_some() && matches!(signal.as_deref(), Some("SIGTERM" | "SIGKILL")) && state::kills_armed(state::read_kills_doc(ctx).as_ref(), now);
            if line_decides(signal.as_deref(), main_pid, start_us, &record.borrow(), now) || no_record() {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let later = sys::now_ms();
                if let Some(lb) = state::read_lifeboat(ctx).and_then(|k| lifeboat_exit(main_pid, start_us, &k, later)) {
                    oom = Some(lb);
                } else {
                    *record.borrow_mut() = state::read_kills(ctx, later);
                    oom = record_exit(signal.as_deref(), main_pid, start_us, &record.borrow(), later);
                }
            }
            if let Some(LifeboatExit::Count(why)) = &oom {
                logeln!("bold-sup finish: {id}: {why}");
            }
            oom
        },
        || {
            // A row started under `taskpolicy -P kill`: the kernel may SIGKILL it when swap runs low. That is a shed.
            let marked = crate::guard::spawn_policy(row.priority, None, None, None, row.pcontrol_kill).pcontrol_kill;
            let swap_low = marked && swap_reading(ctx).is_some_and(|(total, avail)| crate::backoff::swap_is_low(total, avail));
            pcontrol_shed(marked, signal.as_deref(), &record.borrow(), swap_low)
        },
    );
    let d = on_exit(&row, &bo.failures, bo.pauses, &Exit { code, signal, started_at, at: now }, oom);
    bo.failures = d.failures;
    bo.pauses = d.pauses;
    bo.why = Some(d.why.clone());
    let (policy, rc) = match d.action {
        Action::Done => (Policy::Ok, 0),
        Action::Restart(delay) => (if row.is_server() { Policy::Backoff { until: now + delay } } else { Policy::Ok }, 0),
        Action::Failed => {
            let _ = std::fs::write("down", "");
            logeln!("bold-sup finish: {id}: FAILED ({}); `bold-sup restart {id}` clears it", d.why);
            (Policy::Failed, 125)
        }
        Action::Hold(by) => {
            let _ = std::fs::write("down", "");
            logeln!("bold-sup finish: {id}: held ({})", d.why);
            (Policy::Held(by), 125)
        }
    };
    bo.policy = policy;
    bo.write(ctx, id);
    // Timers run with `s6-svc -o`: s6 never restarts them, so 0 vs 125 only matters for servers.
    if row.is_timer() { 0 } else { rc }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn ctx(name: &str) -> Ctx {
        let t = std::env::temp_dir().join(format!("bold-finish-{name}-{}", std::process::id()));
        Ctx { tree: "bold".into(), state: t.join(".state"), root: t.clone(), s6bin: "/nonexistent".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None }
    }

    #[test]
    fn an_exit_inside_a_long_stop_grace_is_still_by_request() {
        let ctx = ctx("grace");
        std::fs::create_dir_all(ctx.files()).unwrap();
        let row = |id: &str, grace: u32| format!(r#"{{"id":"{id}","kind":"server","managed":"sup","expect":"up","run":["/usr/bin/true"],"stopGraceS":{grace}}}"#);
        std::fs::write(ctx.registry_path(), format!(r#"{{"format":1,"rows":[{},{},{}]}}"#, row("slow", 300), row("quick", 5), row("never", 0))).unwrap();
        let failures = |id: &str, age_s: f64| {
            let _ = std::fs::remove_file(ctx.file(id, "bo"));
            state::write_intent(&ctx, id, "restart", sys::now_ms() - age_s * 1000.0);
            assert_eq!(cmd_finish(&ctx, id, &["1".into(), "0".into()]), 0);
            Bo::read(&ctx, id).failures.len()
        };
        assert_eq!(failures("slow", 150.0), 0, "it had 300 s to stop");
        assert_eq!(failures("slow", 400.0), 1, "negative control: the marker is older than its grace");
        assert_eq!(failures("quick", 150.0), 1, "negative control: 5 s to stop");
        assert_eq!(failures("quick", 100.0), 0);
        // s6 never kills "never": a stop takes as long as it takes, and the marker counts for the process that it was for.
        let started = |age_s: f64| state::write_pid_record(&ctx, "never", 999_999, ((sys::now_ms() - age_s * 1000.0) * 1000.0) as u64);
        started(900.0);
        assert_eq!(failures("never", 600.0), 0, "asked for while this process ran");
        started(10.0);
        assert_eq!(failures("never", 600.0), 1, "negative control: a marker from long before this process");
        let _ = std::fs::remove_dir_all(&ctx.root);
    }

    /// The hub is `core` and ends at once on SIGTERM: `finish` runs before the lifeboat's line is there.
    #[test]
    fn a_runaway_kill_of_a_core_row_waits_for_the_line_that_judges_it() {
        let ctx = ctx("runaway");
        let boat = ctx.state.join("box-resources/lifeboat");
        std::fs::create_dir_all(ctx.files()).unwrap();
        std::fs::create_dir_all(&boat).unwrap();
        std::fs::write(ctx.registry_path(), r#"{"format":1,"rows":[{"id":"hub","kind":"server","tier":"core","managed":"sup","expect":"up","run":["/usr/bin/true"]}]}"#).unwrap();
        // `level`: the kernel's level on the line, which comes 200 ms after `finish` started. None: no line comes.
        let ends = |level: Option<i32>, args: [&str; 2]| {
            let _ = std::fs::remove_file(ctx.file("hub", "bo"));
            let _ = std::fs::remove_file(boat.join("lifeboat.jsonl"));
            let now = sys::now_ms();
            let start_s = (now / 1000.0) as u64 - 60;
            state::write_pid_record(&ctx, "hub", 999_999, start_s * 1_000_000);
            let kills = format!(r#"{{"updated_ms":{now},"mode":"armed","last_resort":"armed","acting":true,"level":"act","kills":[{{"pid":999999,"pgid":999999,"start_s":{start_s},"ts":{now},"why":"runaway"}}]}}"#);
            std::fs::write(boat.join("kills.json"), kills).unwrap();
            let log = boat.join("lifeboat.jsonl");
            let late = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if let Some(l) = level {
                    let line = format!(r#"{{"ev":"term","mode":"armed","pid":999999,"start":{},"ts":{now},"tier":"normal","reason":"runaway: 3 GB","kernel_level":{l}}}"#, start_s * 1_000_000);
                    std::fs::write(log, line + "\n").unwrap();
                }
            });
            cmd_finish(&ctx, "hub", &args.map(String::from));
            late.join().unwrap();
            let bo = Bo::read(&ctx, "hub");
            let held = matches!(bo.policy, Policy::Held(state::HoldBy::Lifeboat));
            // A hold leaves a `down` file in the service's folder: here it is the crate's folder, so it goes away again.
            assert_eq!(std::fs::remove_file("down").is_ok(), held);
            (bo.failures.len(), held)
        };
        assert_eq!(ends(Some(2), ["256", "15"]), (0, true), "the kernel was under pressure: held");
        assert_eq!(ends(Some(2), ["143", "0"]), (0, true), "it handles SIGTERM and ends with a code");
        assert_eq!(ends(Some(1), ["256", "15"]), (1, false), "a calm kernel: the row misbehaved");
        assert_eq!(ends(None, ["256", "15"]), (1, false), "no line: the record alone does not hold a core row");
        let _ = std::fs::remove_dir_all(&ctx.root);
    }

    #[test]
    fn a_dead_leaders_children_are_ended_and_our_own_group_never() {
        // The shape s6 makes: a leader of its own group that forks a TERM-proof child and dies. The child prints its own
        // pid only once TERM is ignored (an ignored signal stays ignored across exec), so the reap below never lands
        // before the trap. The leader's `echo $!` came before the child's trap, and a TERM in that gap ended the child.
        let mut leader = Command::new("/bin/sh")
            .args(["-c", "(trap '' TERM; exec /bin/sh -c 'echo $$; exec sleep 60') & exit 0"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pgid = leader.id() as i32;
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(leader.stdout.take().unwrap()), &mut line).unwrap();
        let child: i32 = line.trim().parse().unwrap();
        leader.wait().unwrap();
        assert!(sys::group_alive(pgid) && sys::alive(child), "the orphan holds the group open");
        assert_eq!(reap_group(&ctx("own"), "x", sys::own_pgid(), 50), None, "our own group is never signalled");
        assert_eq!(reap_group(&ctx("one"), "x", 1, 50), None);
        let line = reap_group(&ctx("g"), "x", pgid, 300).expect("a group with a member is acted on");
        assert!(line.contains("SIGKILL after the grace"), "{line}");
        assert!(!sys::group_alive(pgid), "group empty on return");
        assert_eq!(reap_group(&ctx("g"), "x", pgid, 300), None, "an empty group is left alone (ESRCH)");
    }
}
