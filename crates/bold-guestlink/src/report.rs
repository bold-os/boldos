//! The `GuestReport` from the guest lifeboat's own files (`status.json`, `lifeboat.jsonl`) and a process sample.
//! The builders are pure; `read_status` and `read_log_tail` are the two file reads, both through the checked open
//! (a regular file, one link, owned by the daemon's uid, no group or world write).
//!
//! Names only: a process is its short name, never a path, an argument or a uid. In a dry-run guest the lifeboat logs
//! `would-demote` and `would-kill`. They are reported as `demote` and `kill` with `dry: true`, so the host can tell
//! them from a real action, also after the lifeboat is armed.

use bold_lifeboat_contract::checked::{checked_open, Refusal, Want};
use bold_lifeboat_contract::log::{recent_text, LOG, LOG_OLD, STATUS};
use bold_proto::guestlink::{
    name_ok, reason_ok, ActEv, ActedEv, GuestLevel, GuestReport, ReportMode, TopProc, ACTED_MAX,
    NAME_MAX, REASON_MAX,
};
use bold_proto::json::{self, Value};
use std::io::Read;
use std::path::Path;

/// The newest part of `lifeboat.jsonl` that is read. 10 minutes of a busy lifeboat is far less.
pub const LOG_TAIL: u64 = 256 << 10;
/// `status.json` is a few KiB; a bigger one is not the lifeboat's.
pub const STATUS_MAX: u64 = 64 << 10;
/// The events in `acted` are from the last 10 minutes.
pub const ACTED_WINDOW_MS: u64 = 600_000;
/// `still_hot` looks at the last 2 windows. The window is the lifeboat's default, `runaway_window_s` (30 s).
pub const HOT_WINDOW_MS: u64 = 60_000;
/// A `status.json` whose last poll is older than this is not a lifeboat that runs.
pub const STATUS_STALE_MS: u64 = 120_000;

fn want(owner: u32, max_len: Option<u64>) -> Want {
    Want {
        owner: Some(owner),
        one_link: true,
        no_other_write: true,
        max_len,
    }
}

/// `status.json`, parsed. Err: absent, unsafe, not JSON.
pub fn read_status(dir: &Path, owner: u32) -> Result<Value, String> {
    let p = dir.join(STATUS);
    let (mut f, _) = checked_open(&p, want(owner, Some(STATUS_MAX)))
        .map_err(|e| format!("{}: {e:?}", p.display()))?;
    let mut s = String::new();
    f.read_to_string(&mut s)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    json::parse(&s).map_err(|e| format!("{}: {e}", p.display()))
}

/// The last `LOG_TAIL` bytes of `lifeboat.jsonl`, and of the rotated file before it when the live one is shorter, in
/// whole lines. An absent log is an empty tail; one that the checked open refuses is an error.
pub fn read_log_tail(dir: &Path, owner: u32) -> Result<String, String> {
    let mut why = None;
    let open = |name: &str| match checked_open(&dir.join(name), want(owner, None)) {
        Ok((f, _)) => Some(f),
        Err(e) => {
            why = Some(e);
            None
        }
    };
    match (recent_text(open, LOG, LOG_OLD, LOG_TAIL), why) {
        (Some(text), _) => Ok(text),
        (None, Some(Refusal::Absent)) => Ok(String::new()),
        (None, Some(e)) => Err(format!("{}: {e:?}", dir.join(LOG).display())),
        (None, None) => Err(format!("{}: cannot be read", dir.join(LOG).display())),
    }
}

/// A process name that passes `name_ok`: printable ASCII without `/`, cut to `NAME_MAX`. Other bytes become `?`.
/// None when nothing is left.
pub fn clean_name(s: &str) -> Option<String> {
    let t: String = s
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && c != '/' {
                c
            } else {
                '?'
            }
        })
        .take(NAME_MAX)
        .collect();
    let t = t.trim().to_string();
    name_ok(&t).then_some(t)
}

/// The last path component, cleaned.
fn base_name(path: &str) -> Option<String> {
    clean_name(path.rsplit('/').next().unwrap_or(path))
}

/// A log `rule` as a report reason: lower case, `[a-z0-9_-]`, at most `REASON_MAX`. `tier:emu` becomes `tier_emu`.
pub fn clean_reason(s: &str) -> Option<String> {
    let t: String = s
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(REASON_MAX)
        .collect();
    reason_ok(&t).then_some(t)
}

/// The event and whether it is a dry-run one.
fn act_of(ev: &str) -> Option<(ActEv, bool)> {
    match ev {
        "demote" => Some((ActEv::Demote, false)),
        "would-demote" => Some((ActEv::Demote, true)),
        "kill" => Some((ActEv::Kill, false)),
        "would-kill" => Some((ActEv::Kill, true)),
        "lift" => Some((ActEv::Lift, false)),
        _ => None,
    }
}

/// The events of the last `ACTED_WINDOW_MS` before `now_ms`, oldest first. `tail` is `lifeboat.jsonl` text; a line
/// that is not JSON, or lacks a name, is skipped.
pub fn acted_from_log(tail: &str, now_ms: u64) -> Vec<ActedEv> {
    let from = now_ms.saturating_sub(ACTED_WINDOW_MS);
    tail.lines()
        .filter_map(|l| json::parse(l).ok())
        .filter_map(|v| {
            let ts = u64::try_from(v.get("ts")?.as_i64()?).ok()?;
            if ts < from || ts > now_ms.saturating_add(60_000) {
                return None;
            }
            let (ev, dry) = act_of(v.get("ev")?.as_str()?)?;
            let name = base_name(v.get("path")?.as_str()?)?;
            let reason = clean_reason(v.get("rule").and_then(Value::as_str).unwrap_or("none"))?;
            Some(ActedEv {
                ts: ts / 1000,
                ev,
                name,
                reason,
                dry,
            })
        })
        .collect()
}

/// The guest really demoted something (not a `would-demote`) in the last 2 windows and its load is still at or above `ncpu`. Pure.
pub fn still_hot(acted: &[ActedEv], now_s: u64, load1: f64, ncpu: u32) -> bool {
    let from = now_s.saturating_sub(HOT_WINDOW_MS / 1000);
    load1 >= f64::from(ncpu.max(1))
        && acted
            .iter()
            .any(|a| a.ev == ActEv::Demote && !a.dry && a.ts >= from)
}

/// What the report needs from the guest besides the lifeboat's files.
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub now_s: u64,
    pub load1: f64,
    pub ncpu: u32,
}

/// Build the report. `seq`: the hint's, echoed. `ack`: the daemon's answer to the hint's request.
pub fn build(
    status: &Value,
    log_tail: &str,
    top: Vec<TopProc>,
    env: Env,
    seq: u64,
    ack: Option<bold_proto::guestlink::Ack>,
) -> Result<GuestReport, String> {
    let now_ms = env.now_s.saturating_mul(1000);
    let last = status
        .get("last_poll_ms")
        .and_then(Value::as_f64)
        .ok_or("status.json has no last_poll_ms")?;
    if last < 0.0 || now_ms.abs_diff(last as u64) > STATUS_STALE_MS {
        return Err("status.json is stale: the lifeboat is not polling".into());
    }
    let word = |k: &str| status.get(k).and_then(Value::as_str);
    let guest_level = word("level")
        .and_then(GuestLevel::parse)
        .ok_or("status.json level is not normal, act or critical")?;
    let mode = word("mode")
        .and_then(ReportMode::parse)
        .ok_or("status.json mode is not dry-run or armed")?;
    // `avail_pct` is the emergency value; null when no memory reading was made. Read as "no information": 100 would
    // be a claim, so refuse the report instead.
    let avail = status
        .get("avail_pct")
        .and_then(Value::as_f64)
        .filter(|a| (0.0..=100.0).contains(a))
        .ok_or("status.json has no avail_pct")?;
    let mut acted = acted_from_log(log_tail, now_ms);
    let hot = still_hot(&acted, env.now_s, env.load1, env.ncpu);
    // The report shows the last `ACTED_MAX` only.
    acted.drain(..acted.len().saturating_sub(ACTED_MAX));
    Ok(GuestReport {
        seq,
        ts: env.now_s,
        guest_level,
        avail_pct: avail as u32,
        load1: (env.load1.clamp(0.0, 1.0e6) * 100.0).round() / 100.0,
        ncpu: env.ncpu,
        mode,
        top,
        acted,
        still_hot: hot,
        ack,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use bold_proto::guestlink::{Ack, AckResult, ProcState, Request};

    const NOW: u64 = 1_766_080_000;

    fn status(level: &str, mode: &str, avail: &str, last_ms: u64) -> Value {
        json::parse(&format!(
            r#"{{"v":1,"level":"{level}","mode":"{mode}","avail_pct":{avail},"last_poll_ms":{last_ms}}}"#
        ))
        .unwrap()
    }
    fn env() -> Env {
        Env {
            now_s: NOW,
            load1: 2.456,
            ncpu: 2,
        }
    }
    fn line(ts_s: u64, ev: &str, path: &str, rule: &str) -> String {
        format!(
            r#"{{"ts":{},"ev":"{ev}","path":"{path}","rule":"{rule}","reason":"x"}}"#,
            ts_s * 1000
        )
    }

    #[test]
    fn names_are_names_only() {
        assert_eq!(clean_name("mds_stores").as_deref(), Some("mds_stores"));
        assert_eq!(clean_name("a/b").as_deref(), Some("a?b"));
        assert_eq!(clean_name("caf\u{e9}").as_deref(), Some("caf?"));
        assert_eq!(clean_name("  ").as_deref(), None);
        assert_eq!(clean_name(&"x".repeat(200)).unwrap().len(), NAME_MAX);
        assert_eq!(
            base_name("/usr/libexec/mds_stores").as_deref(),
            Some("mds_stores")
        );
        assert_eq!(clean_reason("tier:Emu").as_deref(), Some("tier_emu"));
        assert_eq!(clean_reason("cpu-spin").as_deref(), Some("cpu-spin"));
        assert_eq!(clean_reason("").as_deref(), None);
    }

    #[test]
    fn acted_keeps_the_last_5_events_of_10_minutes_by_name() {
        let mut log = String::new();
        log += &line(NOW - 700, "demote", "/old/oldone", "cpu-spin"); // too old
        log.push('\n');
        for i in 0..7 {
            log += &line(
                NOW - 500 + i * 10,
                "demote",
                &format!("/bin/p{i}"),
                "cpu-spin",
            );
            log.push('\n');
        }
        log += &line(NOW - 5, "lift", "/bin/p6", "cpu-spin");
        log.push('\n');
        log += "not json\n";
        log += &line(NOW - 4, "heartbeat", "/bin/h", "x");
        log.push('\n');
        log += &format!(
            r#"{{"ts":{},"ev":"kill","path":null,"rule":null}}"#,
            (NOW - 3) * 1000
        );
        log.push('\n');
        log += &line(NOW - 2, "would-kill", "/bin/spin", "tier:emu");
        let st = status("act", "armed", "41", NOW * 1000);
        let a = build(&st, &log, vec![], env(), 1, None).unwrap().acted;
        assert_eq!(a.len(), ACTED_MAX);
        // Oldest first: of p0..p6, the lift and the would-kill, the last 5.
        let names: Vec<_> = a.iter().map(|e| (e.ev, e.name.as_str())).collect();
        assert_eq!(
            names,
            [
                (ActEv::Demote, "p4"),
                (ActEv::Demote, "p5"),
                (ActEv::Demote, "p6"),
                (ActEv::Lift, "p6"),
                (ActEv::Kill, "spin"),
            ]
        );
        assert_eq!(a.last().unwrap().reason, "tier_emu");
        // Negative controls: an empty log, and a log of other events only.
        assert!(acted_from_log("", NOW * 1000).is_empty());
        assert!(acted_from_log(&line(NOW, "heartbeat", "/x", "y"), NOW * 1000).is_empty());
    }

    #[test]
    fn still_hot_needs_a_recent_demote_and_a_loaded_guest() {
        let a = |ev, ago| ActedEv {
            ts: NOW - ago,
            ev,
            name: "p".into(),
            reason: "r".into(),
            dry: false,
        };
        assert!(still_hot(&[a(ActEv::Demote, 30)], NOW, 2.0, 2));
        assert!(
            !still_hot(&[a(ActEv::Demote, 30)], NOW, 1.99, 2),
            "load under ncpu"
        );
        assert!(
            !still_hot(&[a(ActEv::Demote, 61)], NOW, 9.0, 2),
            "older than 2 windows"
        );
        assert!(!still_hot(
            &[a(ActEv::Lift, 5), a(ActEv::Kill, 5)],
            NOW,
            9.0,
            2
        ));
        assert!(!still_hot(&[], NOW, 9.0, 2));
        let mut dry = a(ActEv::Demote, 5);
        dry.dry = true;
        assert!(
            !still_hot(&[dry], NOW, 9.0, 2),
            "a would-demote is no demotion"
        );
    }

    #[test]
    fn a_mixed_log_marks_dry_events_and_counts_only_real_demotions() {
        let mut log = String::new();
        log += &line(NOW - 300, "would-kill", "/bin/spin", "cpu-spin");
        log.push('\n');
        log += &line(NOW - 200, "would-demote", "/bin/spin", "cpu-spin");
        log.push('\n');
        let dry_only = acted_from_log(&log, NOW * 1000);
        assert!(dry_only.iter().all(|e| e.dry));
        assert!(!still_hot(&dry_only, NOW, 9.0, 2), "dry events only");
        log += &line(NOW - 30, "demote", "/bin/spin", "cpu-spin");
        log.push('\n');
        log += &line(NOW - 10, "kill", "/bin/spin", "cpu-spin");
        let a = acted_from_log(&log, NOW * 1000);
        let got: Vec<_> = a.iter().map(|e| (e.ev, e.dry)).collect();
        assert_eq!(
            got,
            [
                (ActEv::Kill, true),
                (ActEv::Demote, true),
                (ActEv::Demote, false),
                (ActEv::Kill, false),
            ]
        );
        assert!(still_hot(&a, NOW, 9.0, 2));
    }

    #[test]
    fn later_events_do_not_hide_a_recent_demotion_from_still_hot() {
        let mut log = line(NOW - 40, "demote", "/bin/spin", "cpu-spin");
        for i in 0..ACTED_MAX as u64 {
            log.push('\n');
            log += &line(NOW - 30 + i, "lift", "/bin/child", "cpu-spin");
        }
        let st = status("act", "armed", "41", NOW * 1000);
        let r = build(&st, &log, vec![], env(), 1, None).unwrap();
        assert!(r.still_hot);
        // The report still shows the last events only.
        assert_eq!(r.acted.len(), ACTED_MAX);
        assert!(r.acted.iter().all(|a| a.ev == ActEv::Lift));
    }

    #[test]
    fn the_report_comes_from_status_and_the_log_and_refuses_bad_status() {
        let ack = Some(Ack {
            seq: 9,
            request: Request::None,
            result: AckResult::None,
        });
        let top = vec![TopProc {
            name: "yes".into(),
            cpu_pct: 99,
            mb: 1,
            state: ProcState::None,
        }];
        let log = line(NOW - 20, "demote", "/bin/yes", "cpu-spin");
        let r = build(
            &status("act", "dry-run", "41", NOW * 1000 - 5000),
            &log,
            top.clone(),
            env(),
            9,
            ack.clone(),
        )
        .unwrap();
        assert_eq!((r.seq, r.ts, r.avail_pct, r.ncpu), (9, NOW, 41, 2));
        assert_eq!(r.guest_level, GuestLevel::Act);
        assert_eq!(r.mode, ReportMode::DryRun);
        assert!((r.load1 - 2.46).abs() < 1e-9);
        assert!(r.still_hot);
        assert_eq!(r.top, top);
        assert_eq!(r.acted.len(), 1);
        assert_eq!(GuestReport::parse(&r.render().unwrap()).unwrap(), r);
        let bad = |s: Value| build(&s, "", vec![], env(), 1, None).is_err();
        assert!(
            bad(status("act", "dry-run", "41", (NOW - 300) * 1000)),
            "stale"
        );
        assert!(bad(status("high", "dry-run", "41", NOW * 1000)));
        assert!(bad(status("act", "off", "41", NOW * 1000)));
        assert!(bad(status("act", "dry-run", "null", NOW * 1000)));
        assert!(bad(status("act", "dry-run", "101", NOW * 1000)));
        assert!(bad(json::parse("{}").unwrap()));
    }

    #[test]
    fn the_file_reads_are_checked_and_the_tail_starts_on_a_line() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("gl-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let me = bold_sys::euid();
        assert!(read_status(&d, me).is_err(), "absent");
        assert_eq!(read_log_tail(&d, me).unwrap(), "", "an absent log is empty");
        let st = d.join(STATUS);
        std::fs::write(&st, json::to_string(&status("normal", "armed", "80", 1))).unwrap();
        std::fs::set_permissions(&st, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_status(&d, me).unwrap().str_of("mode").as_deref(),
            Some("armed")
        );
        std::fs::set_permissions(&st, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(read_status(&d, me).is_err(), "world writable");
        std::fs::set_permissions(&st, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_status(&d, me.wrapping_add(1)).is_err(), "wrong owner");
        // A log longer than the tail: the first line of the tail is whole.
        let lg = d.join(LOG);
        let one = format!("{}\n", line(NOW, "demote", "/bin/yes", "cpu-spin"));
        let n = (LOG_TAIL as usize / one.len()) + 50;
        std::fs::write(&lg, one.repeat(n)).unwrap();
        std::fs::set_permissions(&lg, std::fs::Permissions::from_mode(0o644)).unwrap();
        let tail = read_log_tail(&d, me).unwrap();
        assert!(tail.len() as u64 <= LOG_TAIL);
        assert!(tail.lines().all(|l| json::parse(l).is_ok()), "no cut line");
        // Just rotated: the end of the old file comes before the short live one.
        std::fs::rename(&lg, d.join(LOG_OLD)).unwrap();
        let new = line(NOW, "kill", "/bin/new", "cpu-spin");
        std::fs::write(&lg, format!("{new}\n")).unwrap();
        std::fs::set_permissions(&lg, std::fs::Permissions::from_mode(0o644)).unwrap();
        let tail = read_log_tail(&d, me).unwrap();
        assert!(tail.starts_with(&one) && tail.ends_with(&format!("\n{new}\n")));
        std::fs::set_permissions(&lg, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(read_log_tail(&d, me).is_err(), "a log that is not safe");
        let _ = std::fs::remove_dir_all(&d);
    }
}
