//! Why this Mac last restarted (`status.restart`). It keeps no record of its own: macOS already has the facts, and they
//! are read when somebody asks.
//!
//! - `last reboot shutdown`: one line for each start and for each shutdown that ran to its end. A start with no shutdown
//!   before it was not clean. A power cut, a freeze and a forced restart look the same from here, so the answer never
//!   names one of them.
//! - `InstallHistory.plist`: a macOS update writes its line about a minute after the start that ends it. Its restarts
//!   leave no shutdown line (seen on macOS 27.3), so this is read before that rule.
//! - The panic reports: macOS writes one at the first start after a panic.
//! - Until both had their time, a start with no shutdown before it is `unknown`. With FileVault the Mac waits for the
//!   unlock first, and macOS can write only after it: the time counts from when the disk was open. helperd's folder in
//!   `/var/run` tells it: each start makes it new.
//!
//! What does not fit together is `unknown`, with the reason: a wrong cause is worse than none.

use crate::{exec, Config};
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::time::{days, fmt_ts, now_s, parse};
use bold_proto::VerifyLine;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

const HISTORY: &str = "/Library/Receipts/InstallHistory.plist";
const PANICS: &str = "/Library/Logs/DiagnosticReports";
const LAST_TIMEOUT: Duration = Duration::from_secs(5);
/// macOS writes the update's line and the panic report within this time after the disk is open.
const SETTLED_S: i64 = 30 * 60;
/// `last` shows minutes, and the clock can be set a little right after a start.
const SAME_S: i64 = 180;

/// A line of `last`: a start (true) or a shutdown, in Unix seconds.
type Mark = (bool, i64);

/// The start and shutdown lines of `TZ=UTC last -y reboot shutdown`, newest first.
fn parse_last(text: &str) -> Vec<Mark> {
    text.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let [what, "time", _, month, day, year, clock] = w[..] else {
                return None;
            };
            let start = match what {
                "reboot" => true,
                "shutdown" => false,
                _ => return None,
            };
            let month = "JanFebMarAprMayJunJulAugSepOctNovDec".find(month)? / 3 + 1;
            let (h, m) = clock.split_once(':')?;
            let day = days(year.parse().ok()?, month as i64, day.parse().ok()?);
            let mins = h.parse::<i64>().ok()? * 60 + m.parse::<i64>().ok()?;
            Some((start, day * 86_400 + mins * 60))
        })
        .collect()
}

/// The macOS updates of `InstallHistory.plist` (XML): when, and the name (`macOS 27.3`).
fn parse_history(text: &str) -> Vec<(i64, String)> {
    let between = |t: &str, a: &str, z: &str| Some(t.split_once(a)?.1.split_once(z)?.0.to_string());
    text.split("<dict>")
        .filter_map(|d| {
            let name = d.split_once("<key>displayName</key>")?.1;
            let name = between(name, "<string>", "</string>")?;
            let at = parse(&between(d, "<date>", "</date>")?)? / 1000;
            // `macOS 27.3`. Not `macOS Ventura`, a download of the installer app.
            let version = name.strip_prefix("macOS ")?;
            version
                .starts_with(|c: char| c.is_ascii_digit())
                .then_some((at, name))
        })
        .collect()
}

/// The panic reports: when each was written, and its file name.
fn panic_reports(dir: &Path) -> Vec<(i64, String)> {
    [dir.to_path_buf(), dir.join("Retired")]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !name.ends_with(".panic") {
                return None;
            }
            let at = e.metadata().ok()?.modified().ok()?;
            Some((at.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64, name))
        })
        .collect()
}

/// When the disk was open in this start: the birth of helperd's folder in `/var/run`. None: not known.
fn disk_open(run: &Path, boot: i64) -> Option<i64> {
    let born = std::fs::metadata(run).ok()?.created().ok()?;
    let at = born.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    (at >= boot - 60).then_some(at)
}

/// The cause and its detail. `boot`: when this start began. `open`: when the disk was open. `now`: when somebody asks. The
/// rest is as the parsers above give it.
fn judge(
    boot: i64,
    open: Option<i64>,
    now: i64,
    marks: &[Mark],
    updates: &[(i64, String)],
    panics: &[(i64, String)],
) -> (&'static str, String) {
    let settled = open.map(|o| o.max(boot) + SETTLED_S);
    let after = |l: &[(i64, String)]| {
        l.iter()
            .find(|(at, _)| (boot - 60..=settled.unwrap_or(boot + SETTLED_S)).contains(at))
            .map(|(_, name)| name.clone())
    };
    if let Some(name) = after(panics) {
        return ("panic", name);
    }
    if let Some(name) = after(updates) {
        return ("update", name);
    }
    let Some(i) = marks
        .iter()
        .position(|(start, at)| *start && (at - boot).abs() <= SAME_S)
    else {
        return ("unknown", "macOS has no record of this start".into());
    };
    match (marks.get(i + 1), settled) {
        (Some((false, _)), _) => ("asked", String::new()),
        (Some((true, _)), None) => (
            "unknown",
            "no shutdown before it, and it is not known when the disk was open".into(),
        ),
        (Some((true, _)), Some(end)) if now <= end => {
            let until = fmt_ts(end * 1000);
            let clock = until.get(11..16).unwrap_or_default();
            (
                "unknown",
                format!("no shutdown before it; macOS can still record an update or a crash, ask again after {clock} UTC"),
            )
        }
        (Some((true, _)), _) => ("no_shutdown", String::new()),
        (None, _) => (
            "unknown",
            "macOS has no record from before this start".into(),
        ),
    }
}

/// The answer, and if it can be kept: `last` answered, and macOS had its time to write.
fn read(last: &Path, history: &Path, panics: &Path, boot: i64, open: Option<i64>) -> (Value, bool) {
    let now = now_s() as i64;
    let mut c = Command::new(last);
    c.args(["-y", "reboot", "shutdown"])
        .env_clear()
        .env("PATH", exec::PATH)
        .env("TZ", "UTC");
    let o = exec::run_command(c, LAST_TIMEOUT);
    let (cause, detail) = if o.whole() {
        judge(
            boot,
            open,
            now,
            &parse_last(&o.stdout),
            &parse_history(&std::fs::read_to_string(history).unwrap_or_default()),
            &panic_reports(panics),
        )
    } else {
        ("unknown", format!("last: {}", o.why()))
    };
    let v = obj(vec![
        ("at", s(&fmt_ts(boot * 1000))),
        ("cause", s(cause)),
        ("detail", s(&detail)),
    ]);
    let settled = open.is_some_and(|t| now > t.max(boot) + SETTLED_S);
    (v, o.whole() && settled)
}

/// The services that should run and do not, with the state that the supervisor gives. A service that a person stopped,
/// one that starts on demand and a timer are as they should be.
fn not_running(children: &[Value]) -> Vec<Value> {
    children
        .iter()
        .filter(|c| !c.is("userStopped") && c.str_of("why").as_deref() != Some("on demand"))
        .filter_map(|c| {
            let state = c
                .str_of("state")
                .filter(|x| !matches!(x.as_str(), "running" | "scheduled"))?;
            // `waiting, load gate: ...`, `backoff, restart in 3600s ...`: it starts by itself, and the reason says when.
            let state = match c.str_of("why") {
                Some(why) if matches!(state.as_str(), "waiting" | "backoff") => {
                    format!("{state}, {why}")
                }
                _ => state,
            };
            Some(obj(vec![("id", s(&c.str_of("id")?)), ("state", s(&state))]))
        })
        .collect()
}

/// A supervisor's load gate holds a service back for 10 minutes after the Mac's start at most (`GATE_AFTER_MS`,
/// boldos/src/plan.rs), and the next tick starts it.
const FIRST_START_S: i64 = 11 * 60;

/// `boldos verify`: a service that the load gate holds (`waiting`, "load gate: ...") is not red while the gate can hold it.
/// One that starts and fails reads `backoff` or `failed`, and one that waits for another service is red as before. The health
/// of an update and of an app's install does not come here: a program that has not run proves nothing, so there the line
/// stays red.
pub fn allow_first_start(cfg: &Config, lines: &mut [VerifyLine]) {
    let mut gated = lines
        .iter_mut()
        .filter(|l| l.want == "running" && l.got == "waiting" && l.detail.starts_with("load gate:"))
        .peekable();
    if gated.peek().is_none() {
        return;
    }
    if just_started(cfg) {
        gated.for_each(|l| l.ok = true);
    }
}

/// The load gate can still hold a service back. False when the time of the Mac's start is not known.
pub fn just_started(cfg: &Config) -> bool {
    let up = crate::survive::boot_sec(cfg).map(|boot| now_s() as i64 - boot);
    up.is_some_and(|s| (0..FIRST_START_S).contains(&s))
}

/// `status.restart`: `at`, `cause` (`asked`, `update`, `panic`, `no_shutdown`, `unknown`), `detail`, and
/// `not_running` (null when a supervisor that has services does not answer). None in a test rig.
pub fn view(cfg: &Config) -> Option<Value> {
    if cfg.last.as_os_str().is_empty() {
        return None;
    }
    // The facts of this start do not change once macOS has written them.
    static SETTLED: OnceLock<Value> = OnceLock::new();
    let mut v = match SETTLED.get() {
        Some(v) => v.clone(),
        None => {
            let boot = crate::survive::boot_sec(cfg)?;
            let (v, settled) = read(
                &cfg.last,
                Path::new(HISTORY),
                Path::new(PANICS),
                boot,
                disk_open(&cfg.run, boot),
            );
            if settled {
                let _ = SETTLED.set(v.clone());
            }
            v
        }
    };
    let kids = crate::apptree::sup_children(cfg).and_then(|mut c| {
        c.extend(crate::rootsup::children(cfg)?);
        Some(c)
    });
    v.set(
        "not_running",
        kids.map_or(json::Value::Null, |c| arr(not_running(&c))),
    );
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `last` on m5, 2026-12-18: an update (two starts, no shutdown), then a restart that a person asked for.
    const LAST: &str = "\
reboot time                                Fri Dec 18 2026 18:51
shutdown time                              Fri Dec 18 2026 18:50
reboot time                                Fri Dec 18 2026 17:36
reboot time                                Fri Dec 18 2026 17:27

wtmp begins Fri Dec 18 17:27:01 UTC 2026
";
    const HISTORY: &str = "<array>\n<dict>\n<key>date</key>\n<date>2026-12-18T14:18:50Z</date>\n\
<key>displayName</key>\n<string>XProtectPlistConfigData</string>\n</dict>\n<dict>\n<key>date</key>\n\
<date>2026-12-18T17:37:30Z</date>\n<key>displayName</key>\n<string>macOS 27.3</string>\n</dict>\n</array>";

    fn at(t: &str) -> i64 {
        parse(t).unwrap() / 1000
    }

    /// An answer of `last` that did not come whole is not kept: the next read asks again.
    #[test]
    fn a_part_of_the_answer_is_not_kept() {
        let root = std::env::temp_dir().join(format!("bh-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let last = root.join("last");
        let none = root.join("none");
        let boot = now_s() as i64 - 86_400;
        for (text, kept) in [("sleep 8 &", false), ("", true)] {
            std::fs::write(&last, format!("#!/bin/sh\n{text}\necho x\n")).unwrap();
            std::fs::set_permissions(&last, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let (v, settled) = read(&last, &none, &none, boot, Some(boot));
            assert_eq!(settled, kept, "{text}: {v:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn each_cause_needs_its_own_fact_and_a_gap_is_unknown() {
        let marks = parse_last(LAST);
        assert_eq!(marks.len(), 4);
        let updates = parse_history(HISTORY);
        assert_eq!(updates.len(), 1, "a config update is no macOS update");
        let cause = |boot: &str, marks: &[Mark], panics: &[(i64, String)]| {
            let b = at(boot);
            judge(b, Some(b + 30), b + 3600, marks, &updates, panics)
        };
        let person = "2026-12-18T18:51:28Z";
        assert_eq!(cause(person, &marks, &[]).0, "asked");
        assert_eq!(
            cause("2026-12-18T17:36:20Z", &marks[2..], &[]),
            ("update", "macOS 27.3".to_string())
        );
        // The same start list with no update near it: it stopped without a shutdown.
        let hard = parse_last(&LAST.replace("shutdown time", "reboot time   "));
        assert_eq!(cause(person, &hard, &[]).0, "no_shutdown");
        // Just after the start the update's line is not there yet: not guessed.
        let early = judge(
            at(person),
            Some(at(person)),
            at(person) + 60,
            &hard,
            &[],
            &[],
        );
        assert_eq!(early.0, "unknown");
        assert!(early.1.ends_with("after 19:21 UTC"), "{}", early.1);
        let app = HISTORY.replace("macOS 27.3", "macOS Ventura");
        assert!(parse_history(&app).is_empty(), "the installer app");
        // A report of this start, and the control: a report of an earlier one.
        let panic = |t: &str| vec![(at(t), "panic-full-x.panic".to_string())];
        assert_eq!(
            cause(person, &hard, &panic("2026-12-18T18:52:00Z")),
            ("panic", "panic-full-x.panic".to_string())
        );
        assert_eq!(
            cause(person, &hard, &panic("2026-12-18T17:52:00Z")).0,
            "no_shutdown"
        );
        // FileVault: the disk is open 6 hours after the start, and macOS writes only then.
        let open = Some(at("2026-12-19T00:51:00Z"));
        let late = |now, p: &[(i64, String)]| judge(at(person), open, now, &hard, &[], p).0;
        assert_eq!(
            late(at("2026-12-19T03:00:00Z"), &panic("2026-12-19T00:51:40Z")),
            "panic"
        );
        assert_eq!(late(at("2026-12-19T00:52:00Z"), &[]), "unknown");
        assert_eq!(late(at("2026-12-19T03:00:00Z"), &[]), "no_shutdown");
        let blind = judge(
            at(person),
            None,
            at("2026-12-19T03:00:00Z"),
            &hard,
            &[],
            &[],
        );
        assert_eq!(blind.0, "unknown", "not known when the disk was open");
        // Nothing before this start, or no line of this start: not guessed.
        assert_eq!(cause(person, &marks[..1], &[]).0, "unknown");
        assert_eq!(cause("2026-12-19T09:00:00Z", &marks, &[]).0, "unknown");
    }

    #[test]
    fn only_a_service_that_should_run_is_named() {
        let kids = json::parse(
            r#"[{"id":"a","state":"running"},{"id":"b","state":"scheduled"},{"id":"c","state":"backoff","why":"restart in 60s"},
                {"id":"d","state":"stopped","userStopped":true},{"id":"e","state":"stopped","why":"on demand"},
                {"id":"f","state":"starting"},{"id":"g","state":"waiting","why":"load gate: x"}]"#,
        )
        .unwrap();
        let named: Vec<_> = not_running(kids.as_arr().unwrap())
            .iter()
            .filter_map(|v| Some((v.str_of("id")?, v.str_of("state")?)))
            .collect();
        let want = [
            ("c", "backoff, restart in 60s"),
            ("f", "starting"),
            ("g", "waiting, load gate: x"),
        ];
        assert_eq!(named, want.map(|(a, b)| (a.to_string(), b.to_string())));
    }
}
