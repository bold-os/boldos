//! Local APFS snapshots on a full disk (survival scenario 5, `docs/history/resource-guard-full.md`, "Local snapshots"). A Time
//! Machine local snapshot (or an OS update's) keeps the blocks of every file deleted after it was taken, so when the
//! lifeboat deletes its swap reserve, or helperd releases its own, the space may not come back: the release is
//! "pinned". helperd then asks macOS to thin the local snapshots.
//!
//! - **When.** Only below the disk floor (`bold_proto::room::DISK_FLOOR`). There helperd lists the local snapshots
//!   (`tmutil listlocalsnapshots /`, at most once a minute) and, when there are some, thins them
//!   (`tmutil thinlocalsnapshots / <bytes> 4`, at most once per `THIN_EVERY`) if the lifeboat released the swap reserve
//!   at least `SETTLE` ago and free space did not rise by `RISE_MIN_MB` over the last sample before the release (with
//!   no such sample: free space is still below the lifeboat's release line), or if helperd's own reserve release freed
//!   nothing (`room`'s pinned check).
//! - **Off the guard thread.** The list and the thin run on a worker thread (fallible spawn, one at a time), each a
//!   child with a hard timeout, so a slow `tmutil` never holds up the disk tick.
//! - **Logged.** Each thin is the event `disk.snapshots_thinned` with free space before and after.
//! - **Verify** `disk/local-snapshots`: ok with the count (a warning in `detail` when there are some and less than
//!   20 GB is free); red when the list cannot be read.
//!
//! `decide` is pure and unit tested; the tests run no `tmutil` (a fake script stands in).

use crate::room;
use crate::{exec, lock, Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{n, obj, s, Value};
use bold_proto::VerifyLine;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Act only below this much free space (the disk floor, in MB).
pub const LOW_MB: u64 = bold_proto::room::DISK_FLOOR >> 20;
/// The verify line warns about snapshots below this much free space.
pub const WARN_FREE_MB: u64 = 20_000;
/// Thinning asks for free space back up to this (at least `THIN_MIN_BYTES`).
pub const THIN_TARGET_MB: u64 = 20_000;
pub const THIN_MIN_BYTES: u64 = 1 << 30;
/// After the lifeboat's release, wait this long before judging whether free space rose.
pub const SETTLE_MS: u64 = 20_000;
/// A release that brought back less than this (half the 500 MiB reserve) did not free its space.
pub const RISE_MIN_MB: u64 = 250;
pub const LIST_EVERY: Duration = Duration::from_secs(60);
pub const THIN_EVERY: Duration = Duration::from_secs(600);
pub const LIST_TIMEOUT: Duration = Duration::from_secs(10);
pub const THIN_TIMEOUT: Duration = Duration::from_secs(120);
/// Free-space samples kept (one per guard tick, 5 s): about two minutes.
const HISTORY: usize = 24;

/// The local snapshots by kind. Thinning (`tmutil thinlocalsnapshots`) acts on Time Machine snapshots only: an OS
/// update snapshot (`com.apple.os.update-*`) stays until macOS itself removes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    /// `com.apple.TimeMachine.*`
    pub time_machine: usize,
    /// `com.apple.os.update-*`
    pub os_update: usize,
    pub other: usize,
}

impl Kinds {
    pub fn total(&self) -> usize {
        self.time_machine + self.os_update + self.other
    }

    /// "3 local snapshot(s): 2 Time Machine, 1 OS update" (a kind with none is left out).
    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        for (n, what) in [
            (self.time_machine, "Time Machine"),
            (self.os_update, "OS update"),
            (self.other, "other"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        if parts.is_empty() {
            "0 local snapshot(s)".to_string()
        } else {
            format!("{} local snapshot(s): {}", self.total(), parts.join(", "))
        }
    }
}

/// The local snapshots in `tmutil listlocalsnapshots /` output, by kind: one name per line, after an optional
/// `Snapshots for disk /:` header.
pub fn parse_list(text: &str) -> Kinds {
    let mut k = Kinds::default();
    for l in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.ends_with(':') && !l.contains(' '))
    {
        if l.starts_with("com.apple.TimeMachine.") {
            k.time_machine += 1;
        } else if l.starts_with("com.apple.os.update-") {
            k.os_update += 1;
        } else {
            k.other += 1;
        }
    }
    k
}

/// What `decide` sees.
#[derive(Clone, Debug, Default)]
pub struct Input {
    /// Free MB on the state volume; None: unknown (then nothing is done).
    pub free_mb: Option<u64>,
    /// The lifeboat released its swap reserve at this wall-clock ms (its `status.json`).
    pub released_ts: Option<u64>,
    pub now_ms: u64,
    /// Free MB at the last sample before the release; None when there is none.
    pub free_before_release_mb: Option<u64>,
    /// helperd's own reserve release freed nothing (`room::reserve_state().2`).
    pub reserve_pinned: bool,
    /// The last list's count of Time Machine snapshots (the ones a thin can act on), and how long ago it was taken.
    pub count: Option<usize>,
    pub listed_ago: Option<Duration>,
    pub thinned_ago: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Nothing,
    List,
    /// Thin, asking for this many bytes; `why` is `released` or `pinned`.
    Thin {
        bytes: u64,
        why: &'static str,
    },
}

/// The decision, pure.
pub fn decide(i: &Input) -> Act {
    let Some(free) = i.free_mb else {
        return Act::Nothing;
    };
    if free >= LOW_MB {
        return Act::Nothing;
    }
    if i.listed_ago.is_none_or(|a| a >= LIST_EVERY) {
        return Act::List;
    }
    if i.count.unwrap_or(0) == 0 || i.thinned_ago.is_some_and(|a| a < THIN_EVERY) {
        return Act::Nothing;
    }
    let did_not_rise = i.released_ts.is_some_and(|ts| {
        i.now_ms >= ts.saturating_add(SETTLE_MS)
            && match i.free_before_release_mb {
                Some(b) => free < b.saturating_add(RISE_MIN_MB),
                None => free < bold_lifeboat_contract::reserve::RELEASE_BELOW_MB,
            }
    });
    let why = if did_not_rise {
        "released"
    } else if i.reserve_pinned {
        "pinned"
    } else {
        return Act::Nothing;
    };
    let bytes = (THIN_TARGET_MB.saturating_sub(free) << 20).max(THIN_MIN_BYTES);
    Act::Thin { bytes, why }
}

/// The free-space samples, the last list and the last thin. Lives in `guard::State`.
#[derive(Default)]
pub struct Watch {
    /// (wall ms, free MB), oldest first.
    history: Vec<(u64, u64)>,
    count: Option<usize>,
    listed: Option<Instant>,
    thinned: Option<Instant>,
}

/// One worker at a time.
static BUSY: AtomicBool = AtomicBool::new(false);

/// Free MB at the last sample taken before `ts`.
fn before(history: &[(u64, u64)], ts: u64) -> Option<u64> {
    history
        .iter()
        .rev()
        .find(|(at, _)| *at < ts)
        .map(|(_, f)| *f)
}

fn free_now_mb() -> Option<u64> {
    match room::refresh().0 {
        u64::MAX => None,
        b => Some(b >> 20),
    }
}

/// The input from the watch now. `free_mb`: this tick's measurement.
fn input(ctx: &Ctx, w: &Watch, free_mb: Option<u64>, now_ms: u64) -> Input {
    let released_ts = crate::lifeboat::reserve_released_ts(&ctx.cfg);
    let now = Instant::now();
    Input {
        free_mb,
        released_ts,
        now_ms,
        free_before_release_mb: released_ts.and_then(|ts| before(&w.history, ts)),
        reserve_pinned: room::reserve_state().2,
        count: w.count,
        listed_ago: w.listed.map(|t| now.saturating_duration_since(t)),
        thinned_ago: w.thinned.map(|t| now.saturating_duration_since(t)),
    }
}

/// From the guard thread, after its tick: keep a sample, decide, and hand any work to a worker thread.
pub fn step(ctx: &Arc<Ctx>, watch: &Arc<Mutex<Watch>>) {
    if ctx.cfg.tmutil.as_os_str().is_empty() {
        return;
    }
    let free = match room::free() {
        u64::MAX => None,
        b => Some(b >> 20),
    };
    let now_ms = bold_proto::time::now_ms().max(0) as u64;
    let inp = {
        let mut w = lock(watch);
        if let Some(f) = free {
            w.history.push((now_ms, f));
            if w.history.len() > HISTORY {
                w.history.remove(0);
            }
        }
        input(ctx, &w, free, now_ms)
    };
    if decide(&inp) == Act::Nothing || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let (c, cw) = (ctx.clone(), watch.clone());
    let spawned = std::thread::Builder::new()
        .name("helperd-snapshots".into())
        .spawn(move || {
            work(&c, &cw, inp, &free_now_mb);
            BUSY.store(false, Ordering::SeqCst);
        });
    if let Err(e) = spawned {
        BUSY.store(false, Ordering::SeqCst);
        crate::report::thread_failed(ctx, "the snapshot worker", &e);
    }
}

fn tmutil(cfg: &Config, args: &[&str], timeout: Duration) -> exec::Outcome {
    let mut c = Command::new(&cfg.tmutil);
    c.args(args).env_clear().env("PATH", exec::PATH);
    exec::run_command(c, timeout)
}

/// List the local snapshots of `/`: Ok(the count by kind) or why not.
pub fn list(cfg: &Config) -> Result<Kinds, String> {
    let o = tmutil(cfg, &["listlocalsnapshots", "/"], LIST_TIMEOUT);
    if o.whole() {
        Ok(parse_list(&o.stdout))
    } else {
        Err(format!(
            "tmutil listlocalsnapshots: {} {}",
            o.why(),
            o.stderr_tail()
        ))
    }
}

/// The worker: list when due, decide again with the fresh count, thin when that says so. `free`: free MB now.
pub fn work(ctx: &Ctx, watch: &Mutex<Watch>, mut inp: Input, free: &dyn Fn() -> Option<u64>) {
    if decide(&inp) == Act::List {
        let got = list(&ctx.cfg);
        let mut w = lock(watch);
        w.listed = Some(Instant::now());
        w.count = got.as_ref().ok().map(|k| k.time_machine);
        inp.count = w.count;
        inp.listed_ago = Some(Duration::ZERO);
    }
    let Act::Thin { bytes, why } = decide(&inp) else {
        return;
    };
    lock(watch).thinned = Some(Instant::now());
    let before_mb = free();
    let o = tmutil(
        &ctx.cfg,
        &["thinlocalsnapshots", "/", &bytes.to_string(), "4"],
        THIN_TIMEOUT,
    );
    let after_mb = free();
    let after_count = list(&ctx.cfg).ok().map(|k| k.time_machine);
    lock(watch).count = after_count;
    let ok = o.success();
    let mb = |x: Option<u64>| x.map_or(Value::Null, |v| n(v as f64));
    let txt = |x: Option<u64>| x.map_or("unknown".to_string(), |v| format!("{v} MB"));
    let msg = if ok {
        format!(
            "local snapshots thinned ({why}): free {} -> {}",
            txt(before_mb),
            txt(after_mb)
        )
    } else {
        format!(
            "tmutil thinlocalsnapshots failed ({why}): {} {}",
            o.why(),
            o.stderr_tail()
        )
    };
    ctx.event(
        "disk.snapshots_thinned",
        if ok { Sev::Warn } else { Sev::Error },
        &msg,
        None,
        obj(vec![
            ("ok", bold_proto::json::b(ok)),
            ("why", s(why)),
            ("bytes", n(bytes as f64)),
            ("before_mb", mb(before_mb)),
            ("after_mb", mb(after_mb)),
            ("snapshots_before", mb(inp.count.map(|c| c as u64))),
            ("snapshots_after", mb(after_count.map(|c| c as u64))),
        ]),
        None,
    );
}

/// `disk/local-snapshots`, pure. `count`: the list's count by kind or why it failed. `free_mb`: None unknown.
pub fn snapshots_line(count: Result<Kinds, String>, free_mb: Option<u64>) -> VerifyLine {
    let l = |got: String, ok: bool, detail: String| VerifyLine {
        module: "disk".to_string(),
        check: "local-snapshots".to_string(),
        want: "the local snapshot count (they can pin what a release frees)".to_string(),
        got: got.chars().take(80).collect(),
        ok,
        detail: detail.chars().take(240).collect(),
        ..Default::default()
    };
    match count {
        Err(why) => l(
            format!("unknown: {why}"),
            false,
            "tmutil listlocalsnapshots / did not answer".to_string(),
        ),
        Ok(k) => {
            let c = k.total();
            let warn = c > 0 && free_mb.is_some_and(|f| f < WARN_FREE_MB);
            let detail = if warn {
                let thin = if k.os_update > 0 {
                    "helperd thins the Time Machine ones below the floor (disk.snapshots_thinned); an OS update \
                     snapshot is not thinned"
                } else {
                    "helperd thins them below the floor (disk.snapshots_thinned)"
                };
                format!(
                    "warning: {c} local snapshot(s) with {} MB free: they keep deleted files' blocks, so a release may \
                     free nothing; {thin}",
                    free_mb.unwrap_or(0)
                )
            } else if free_mb.is_none() {
                "free space is unknown".to_string()
            } else {
                String::new()
            };
            l(k.text(), true, detail)
        }
    }
}

/// The line from the live box: none when no `tmutil` is configured (a test rig).
pub fn verify_lines(ctx: &Ctx, watch: &Mutex<Watch>) -> Vec<VerifyLine> {
    if ctx.cfg.tmutil.as_os_str().is_empty() {
        return Vec::new();
    }
    let got = list(&ctx.cfg);
    {
        let mut w = lock(watch);
        w.listed = Some(Instant::now());
        w.count = got.as_ref().ok().map(|k| k.time_machine);
    }
    let free = match room::refresh().0 {
        u64::MAX => None,
        b => Some(b >> 20),
    };
    vec![snapshots_line(got, free)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const LIST: &str = "Snapshots for disk /:\ncom.apple.TimeMachine.2026-12-12-101010.local\ncom.apple.TimeMachine.2026-12-12-111010.local\n";

    fn low() -> Input {
        Input {
            free_mb: Some(1_900),
            released_ts: Some(1_000_000),
            now_ms: 1_000_000 + SETTLE_MS,
            free_before_release_mb: Some(1_950),
            count: Some(2),
            listed_ago: Some(Duration::from_secs(5)),
            ..Input::default()
        }
    }

    #[test]
    fn the_list_counts_snapshot_names_only() {
        assert_eq!(parse_list(LIST).time_machine, 2);
        assert_eq!(parse_list("Snapshots for disk /:\n").total(), 0);
        assert_eq!(parse_list("").total(), 0);
        assert_eq!(
            parse_list("com.apple.TimeMachine.2019-04-09-131546\n").time_machine,
            1,
            "older macOS: no header"
        );
        let k = parse_list(&format!("{LIST}com.apple.os.update-0A1B2C3D4E5F\n"));
        assert_eq!((k.time_machine, k.os_update, k.other), (2, 1, 0));
        assert_eq!(k.text(), "3 local snapshot(s): 2 Time Machine, 1 OS update");
    }

    #[test]
    fn a_release_that_freed_nothing_thins_and_nothing_else_does() {
        let i = low();
        assert!(
            matches!(decide(&i), Act::Thin { why: "released", bytes } if bytes == (20_000 - 1_900) << 20)
        );
        // Negative controls, one change each.
        assert_eq!(
            decide(&Input {
                free_mb: None,
                ..low()
            }),
            Act::Nothing,
            "unknown free space"
        );
        assert_eq!(
            decide(&Input {
                free_mb: Some(LOW_MB),
                ..low()
            }),
            Act::Nothing,
            "above the floor"
        );
        assert_eq!(
            decide(&Input {
                count: Some(0),
                ..low()
            }),
            Act::Nothing,
            "no snapshots"
        );
        assert_eq!(
            decide(&Input {
                free_before_release_mb: Some(1_500),
                ..low()
            }),
            Act::Nothing,
            "free rose by 400 MB: the release worked"
        );
        assert_eq!(
            decide(&Input {
                now_ms: 1_000_000 + SETTLE_MS - 1,
                ..low()
            }),
            Act::Nothing,
            "too soon after the release"
        );
        assert_eq!(
            decide(&Input {
                released_ts: None,
                ..low()
            }),
            Act::Nothing,
            "no release"
        );
        assert_eq!(
            decide(&Input {
                thinned_ago: Some(Duration::from_secs(60)),
                ..low()
            }),
            Act::Nothing,
            "thinned a minute ago"
        );
        // A stale or missing list is listed first.
        assert_eq!(
            decide(&Input {
                listed_ago: None,
                ..low()
            }),
            Act::List
        );
        assert_eq!(
            decide(&Input {
                listed_ago: Some(LIST_EVERY),
                ..low()
            }),
            Act::List
        );
        // No sample before the release: judged against the lifeboat's release line.
        let nobase = Input {
            free_before_release_mb: None,
            ..low()
        };
        assert!(matches!(
            decide(&nobase),
            Act::Thin {
                why: "released",
                ..
            }
        ));
        assert_eq!(
            decide(&Input {
                free_mb: Some(2_100),
                ..nobase
            }),
            Act::Nothing
        );
        // helperd's own reserve pinned: thin, with no lifeboat release at all; at least 1 GiB asked.
        let pinned = Input {
            released_ts: None,
            reserve_pinned: true,
            free_mb: Some(4_700),
            ..low()
        };
        assert_eq!(
            decide(&pinned),
            Act::Thin {
                bytes: (20_000 - 4_700) << 20,
                why: "pinned"
            }
        );
        assert_eq!(
            decide(&Input {
                free_mb: Some(19_990),
                ..pinned.clone()
            }),
            Act::Nothing,
            "above the floor"
        );
    }

    #[test]
    fn the_verify_line_counts_warns_low_and_is_red_unknown() {
        let two = Kinds {
            time_machine: 2,
            ..Kinds::default()
        };
        let ok = snapshots_line(Ok(two), Some(30_000));
        assert!(
            ok.ok && ok.got == "2 local snapshot(s): 2 Time Machine" && ok.detail.is_empty(),
            "{ok:?}"
        );
        let warn = snapshots_line(Ok(two), Some(10_000));
        assert!(warn.ok && warn.detail.starts_with("warning"), "{warn:?}");
        assert!(!warn.detail.contains("OS update"));
        // An OS update snapshot: the line must not promise that a thin frees it.
        let os = snapshots_line(
            Ok(Kinds {
                os_update: 1,
                ..two
            }),
            Some(10_000),
        );
        assert!(
            os.detail.contains("an OS update snapshot is not thinned"),
            "{os:?}"
        );
        assert!(snapshots_line(Ok(Kinds::default()), Some(1_000))
            .detail
            .is_empty());
        let unk = snapshots_line(Err("timed out".into()), Some(10_000));
        assert!(!unk.ok && unk.got.starts_with("unknown"));
        assert_eq!(
            format!("{}/{}", ok.module, ok.check),
            "disk/local-snapshots"
        );
    }

    #[test]
    fn the_sample_before_the_release_is_the_baseline() {
        let h = [(1_000, 3_000), (6_000, 2_100), (11_000, 1_600)];
        assert_eq!(before(&h, 10_000), Some(2_100));
        assert_eq!(before(&h, 500), None);
    }

    #[test]
    fn the_worker_lists_then_thins_and_logs_before_and_after() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bhsn{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let fake = root.join("tmutil");
        let r = root.display();
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$*\" >> '{r}/calls'\nif [ \"$1\" = listlocalsnapshots ]; then printf 'Snapshots for disk /:\\ncom.apple.TimeMachine.2026-12-12-101010.local\\n'; fi\nexit 0\n"),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.tmutil = fake;
        let ctx = Ctx::open(cfg).unwrap();
        // The lifeboat's word for the release is its status.json.
        assert_eq!(crate::lifeboat::reserve_released_ts(&ctx.cfg), None);
        std::fs::create_dir_all(root.join("state/lifeboat")).unwrap();
        let st = root.join("state/lifeboat/status.json");
        std::fs::write(&st, "{\"reserve\":\"present\",\"reserve_released_ts\":0}").unwrap();
        assert_eq!(crate::lifeboat::reserve_released_ts(&ctx.cfg), None);
        std::fs::write(
            &st,
            "{\"reserve\":\"released\",\"reserve_released_ts\":1000000}",
        )
        .unwrap();
        assert_eq!(
            crate::lifeboat::reserve_released_ts(&ctx.cfg),
            Some(1_000_000)
        );
        let inp = Input {
            count: None,
            listed_ago: None,
            ..low()
        };
        let frees = Mutex::new(vec![Some(2_600), Some(1_900)]);
        let watch = Mutex::new(Watch::default());
        work(&ctx, &watch, inp, &|| lock(&frees).pop().flatten());
        let calls = std::fs::read_to_string(root.join("calls")).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines,
            [
                "listlocalsnapshots /",
                &format!("thinlocalsnapshots / {} 4", (20_000u64 - 1_900) << 20),
                "listlocalsnapshots /"
            ]
        );
        let ev: String = std::fs::read_dir(root.join("state/events/helperd"))
            .unwrap()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .collect();
        let line = ev
            .lines()
            .find(|l| l.contains("disk.snapshots_thinned"))
            .expect("an event");
        assert!(
            line.contains("\"before_mb\":1900") && line.contains("\"after_mb\":2600"),
            "{line}"
        );
        assert!(line.contains("\"why\":\"released\""), "{line}");
        // Within THIN_EVERY a second pass lists nothing new and does not thin again.
        let again = input(&ctx, &lock(&watch), Some(1_900), low().now_ms);
        assert_eq!(
            decide(&Input {
                released_ts: Some(1_000_000),
                ..again
            }),
            Act::Nothing
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
