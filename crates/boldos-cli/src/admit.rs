//! R1.8 admission in the CLI (`docs/parts/room.md`): `boldos room` (the verdict as the exit code) and `boldos slot`, the
//! heavy-job queue. `slot` runs as the caller, never root, and never through helperd: it only asks `room`.
//!
//! A slot is a kernel lock (`flock(2)`, through std's `File::try_lock`) on one of the files helperd makes in the
//! shared slot directory. The locked descriptor is inherited by the command (its close-on-exec flag is cleared with
//! nix's `fcntl`), and `slot` then becomes the command (`exec`), so the command's exit code is the exit code. The
//! kernel frees the slot when the last process that holds the descriptor exits, also after a crash or `kill -9`.
//!
//! The rule: slots 1 to the floor start at once (unless `room` says the disk is below its STOP line). Slots above
//! the floor, up to the ceiling, start only when `room` says OK or LOW-DISK, and the memory that recent starts
//! declared (`--mem`, else `DEFAULT_MEM_GB`), and this one, fits in `room`'s headroom. A start counts for
//! `RECENT_S`: a new job needs minutes to show in the readings. When `room` cannot be read, only the floor opens,
//! and the floor is 1. After `--timeout` (default 6 h) nothing ran and the exit code is 75.
//!
//! The command gets per-tool job caps (`job_caps`): `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, `GOMAXPROCS` and
//! `MAKEFLAGS=-jN`, N = max(2, cores / ceiling), each only when the caller has not set it.

use crate::child;
use crate::helper::{self, Helper, HelperError};
use crate::slot_file;
use bold_proto::json::{self, arr, n, obj, s, Value};
use bold_proto::room::{self, Verdict};
use bold_proto::time::now_s;
use bold_proto::ExitCode;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use bold_proto::room::GB;
/// A start that declares no size counts as this many GB (a typical build or test run).
pub const DEFAULT_MEM_GB: u64 = 4;
/// How long a start counts against the headroom.
pub const RECENT_S: u64 = 300;
/// The default wait before giving up.
pub const DEFAULT_TIMEOUT_S: u64 = 6 * 3600;
/// Nothing ran: no slot came in time (`bold_proto::exit::SLOT_TIMEOUT`).
pub const EXIT_TIMEOUT: i32 = bold_proto::exit::SLOT_TIMEOUT;
/// Seconds between looks while waiting.
const POLL_S: u64 = 10;
/// The env var a held slot passes on: `<slot>:<fd>`. A nested `boldos slot` inside it does not wait again.
const HELD_ENV: &str = "BOLD_SLOT";

fn ask_room(helper: &dyn Helper) -> Result<bold_proto::Response, HelperError> {
    helper.call(&helper::request("room", obj(vec![])))
}

/// `boldos room [--json]`: the verdict and the readings. The exit code is 0 when a job may start (OK, LOW-DISK) and 5
/// when it may not (`Verdict::code`); a helper that does not answer is exit 6 as always, and means "do not start".
pub fn cmd_room(
    words: &[String],
    json_mode: bool,
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if let Some(w) = words.first() {
        let _ = writeln!(err, "boldos: room takes no argument ({w})");
        return ExitCode::Usage.code();
    }
    let r = match ask_room(helper) {
        Ok(r) => r,
        Err(HelperError::Unreachable(m)) => {
            let _ = writeln!(
                err,
                "boldos: helper unreachable: {m}; verdict: UNKNOWN (do not start heavy work)"
            );
            return ExitCode::HelperUnreachable.code();
        }
        Err(HelperError::Bad(m)) => {
            let _ = writeln!(err, "boldos: {m}");
            return ExitCode::Internal.code();
        }
    };
    let data = r.envelope.data.clone().unwrap_or(Value::Null);
    let verdict = data.str_of("verdict").as_deref().and_then(Verdict::parse);
    if json_mode {
        let _ = writeln!(out, "{}", json::to_string(&r.envelope.to_json()));
    } else {
        let _ = writeln!(out, "{}", room_text(&data));
    }
    match (r.exit, verdict) {
        (ExitCode::Ok, Some(v)) => v.code(),
        (ExitCode::Ok, None) => {
            let _ = writeln!(err, "boldos: the helper's room answer has no verdict");
            ExitCode::Internal.code()
        }
        (c, _) => {
            if let Some(m) = &r.envelope.error {
                let _ = writeln!(err, "boldos: {m}");
            }
            c.code()
        }
    }
}

fn gb(v: Option<f64>) -> String {
    v.map_or("?".to_string(), |b| format!("{:.1} GB", b / GB as f64))
}

/// `room` in plain words: the verdict word and what it means first, then one line per reading with its state, the
/// numbers and the reason for that state. A reason that belongs to no reading (a reading that failed) ends the view.
fn room_text(d: &Value) -> String {
    let get = |g: &str, k: &str| {
        d.field(g)
            .and_then(|x| x.field(k))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let st = |g: &str| get(g, "state").as_str().unwrap_or("?").to_string();
    let mut reasons: Vec<String> = d
        .field("reasons")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(String::from))
        .collect();
    let verdict = d.str_of("verdict").unwrap_or_else(|| "?".into());
    let meaning = match Verdict::parse(&verdict) {
        Some(Verdict::Ok) => "there is room; start the work",
        Some(Verdict::Wait) => "the Mac is busy; wait, or queue the work with boldos slot run",
        Some(Verdict::Stop) => "do not start heavy work; fix the reason below first",
        Some(Verdict::Unknown) => "a reading failed; do not start heavy work",
        Some(Verdict::LowDisk) => "start the work, and free disk space soon (boldos disk)",
        None => "the helper gave no verdict",
    };
    let mut t = format!("{verdict}: {meaning}");
    // The helper starts each reason with its reading's name (`memory: ...`, `load ...`, `disk: ...`).
    let mut line = |t: &mut String, g: &str, facts: String| {
        let (mine, rest): (Vec<String>, Vec<String>) =
            reasons.drain(..).partition(|r| r.starts_with(g));
        reasons = rest;
        t.push_str(&format!("\n  {g} {}: {facts}", st(g)));
        if !mine.is_empty() {
            t.push_str(&format!(" (why: {})", mine.join("; ")));
        }
    };
    let num = |g: &str, k: &str| get(g, k).as_f64();
    line(
        &mut t,
        "memory",
        format!(
            "pressure {}, {}% available, compressed {} of {} RAM, free {}",
            get("memory", "pressure").as_str().unwrap_or("?"),
            num("memory", "available_pct").map_or("?".into(), |x| format!("{x}")),
            gb(num("memory", "compressed_bytes")),
            gb(num("memory", "ram_bytes")),
            gb(num("memory", "free_bytes")),
        ),
    );
    line(
        &mut t,
        "load",
        format!(
            "{} on {} cores",
            num("load", "load1").map_or("?".into(), |x| format!("{x:.1}")),
            num("load", "cores").map_or("?".into(), |x| format!("{x}")),
        ),
    );
    line(
        &mut t,
        "disk",
        format!(
            "{} free; LOW-DISK below {}, STOP below {}",
            gb(num("disk", "free_bytes")),
            gb(num("disk", "low_below_bytes")),
            gb(num("disk", "stop_below_bytes")),
        ),
    );
    if !reasons.is_empty() {
        t.push_str(&format!("\n  why: {}", reasons.join("; ")));
    }
    t
}

/// What `slot` needs from one `room` answer.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Room {
    /// None: `room` could not be read (helper down, a bad answer). Acts like UNKNOWN.
    verdict: Option<Verdict>,
    /// `room` says the disk is below its STOP line: not even the floor opens.
    disk_stop: bool,
    floor: u32,
    ceiling: u32,
    headroom: Option<u64>,
    /// `room`'s core count (`hw.logicalcpu`).
    cores: Option<u64>,
}

fn read_room(helper: &dyn Helper) -> Room {
    let unknown = Room {
        verdict: None,
        disk_stop: false,
        floor: 1,
        ceiling: 1,
        headroom: None,
        cores: None,
    };
    let Ok(r) = ask_room(helper) else {
        return unknown;
    };
    let Some(d) = r.envelope.data.filter(|_| r.exit == ExitCode::Ok) else {
        return unknown;
    };
    let slot = |k: &str| {
        d.field("slots")
            .and_then(|x| x.field(k))
            .and_then(Value::as_f64)
            .map(|x| (x.max(0.0) as u32).min(room::MAX_SLOTS))
    };
    let ceiling = slot("ceiling").unwrap_or(1).max(1);
    Room {
        verdict: d.str_of("verdict").as_deref().and_then(Verdict::parse),
        disk_stop: d.field("disk").and_then(|x| x.str_of("state")).as_deref() == Some("stop"),
        floor: slot("floor").unwrap_or(1).min(ceiling),
        ceiling,
        headroom: d
            .field("memory")
            .and_then(|m| m.field("headroom_bytes"))
            .and_then(Value::as_f64)
            .map(|x| x.max(0.0) as u64),
        cores: d
            .field("load")
            .and_then(|l| l.field("cores"))
            .and_then(Value::as_f64)
            .filter(|x| *x >= 1.0)
            .map(|x| x as u64),
    }
}

/// The job caps a slot's command gets: N = max(2, cores / ceiling) for each tool's own variable, so the jobs in the
/// slots share the cores. A variable the caller has set (`set`) is left alone: the owner's choice wins. `MAKEFLAGS`
/// is left alone when the caller has it at all, whatever it holds. Unknown cores: the process's own count.
fn job_caps(
    cores: Option<u64>,
    ceiling: u32,
    set: impl Fn(&str) -> bool,
) -> Vec<(&'static str, String)> {
    let cores = cores.unwrap_or_else(|| {
        std::thread::available_parallelism().map_or(2, |n| u64::try_from(n.get()).unwrap_or(2))
    });
    let n = (cores / u64::from(ceiling.max(1))).max(2);
    [
        ("CARGO_BUILD_JOBS", n.to_string()),
        ("NEXTEST_TEST_THREADS", n.to_string()),
        ("GOMAXPROCS", n.to_string()),
        ("MAKEFLAGS", format!("-j{n}")),
    ]
    .into_iter()
    .filter(|(k, _)| !set(k))
    .collect()
}

/// The memory that starts in the last `RECENT_S` declared, bytes. Lines: `<unix s> <bytes>`.
fn recent_bytes(text: &str, now: u64) -> u64 {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((
                w.next()?.parse::<u64>().ok()?,
                w.next()?.parse::<u64>().ok()?,
            ))
        })
        .filter(|(t, _)| *t <= now && now - t < RECENT_S)
        .fold(0u64, |a, (_, b)| a.saturating_add(b))
}

/// Does a guest of `need` bytes fit now? `room` must say go (OK or LOW-DISK), and the starts of the last `RECENT_S`
/// (they have not shown in the readings yet) plus this one must fit in `room`'s headroom. Pure.
pub(crate) fn memory_fits(
    verdict: Option<Verdict>,
    headroom: Option<u64>,
    recent: u64,
    need: u64,
) -> Result<(), String> {
    let Some(v) = verdict else {
        return Err("room cannot be read (the helper is down or gave a bad answer)".into());
    };
    if !v.go() {
        return Err(format!("room says {}", v.name()));
    }
    let Some(h) = headroom else {
        return Err("room gave no memory headroom".into());
    };
    let total = recent.saturating_add(need);
    if total > h {
        return Err(format!(
            "{} MB needed ({} MB of recent starts and {} MB for this VM), room's headroom is {} MB",
            total >> 20,
            recent >> 20,
            need >> 20,
            h >> 20
        ));
    }
    Ok(())
}

/// The admission of a start whose size is declared (`boldos vm run --mem-mb`): holds the starts file's lock until
/// `record` (one start at a time, as `slot run` does above its floor) or until it is dropped.
pub(crate) struct MemGate {
    starts: Option<File>,
    bytes: u64,
}

impl MemGate {
    /// The start happened: it counts against the headroom for `RECENT_S`.
    pub(crate) fn record(mut self) {
        if let Some(f) = self.starts.as_mut() {
            record_start(f, now_s(), self.bytes);
        }
    }
}

/// `Ok` when `bytes` fits now (`memory_fits` on `room`'s answer and the recent starts), else the reason. It never
/// changes anything until `MemGate::record`. A starts file that does not exist counts as no recent starts; one that
/// another start holds is a "not now".
pub(crate) fn memory_gate(helper: &dyn Helper, dir: &Path, bytes: u64) -> Result<MemGate, String> {
    let r = read_room(helper);
    let starts = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(room::STARTS_FILE))
        .ok();
    let mut recent = 0;
    if let Some(st) = starts.as_ref() {
        if st.try_lock().is_err() {
            return Err("another start is being admitted".into());
        }
        let mut text = String::new();
        let _ = (&*st).read_to_string(&mut text);
        recent = recent_bytes(&text, now_s());
    }
    memory_fits(r.verdict, r.headroom, recent, bytes)?;
    Ok(MemGate { starts, bytes })
}

/// The starts file's lock for a start in a floor slot. Another start holds it only for a short read and write, so this
/// waits for it. The wait has an end: a floor slot opens also when a holder hangs.
fn lock_starts(starts: &File) -> bool {
    let began = Instant::now();
    while starts.try_lock().is_err() {
        if began.elapsed() >= Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Record a start in the starts file. Under its lock, it is also pruned to the recent lines once it grows.
fn record_start(starts: &mut File, now: u64, bytes: u64) {
    let mut text = String::new();
    let _ = starts.seek(SeekFrom::Start(0));
    let _ = starts.read_to_string(&mut text);
    if text.len() > 16 << 10 {
        let keep: String = text
            .lines()
            .filter(|l| {
                l.split_whitespace()
                    .next()
                    .and_then(|t| t.parse::<u64>().ok())
                    .is_some_and(|t| now.saturating_sub(t) < RECENT_S)
            })
            .map(|l| format!("{l}\n"))
            .collect();
        let _ = starts.set_len(0);
        let _ = starts.seek(SeekFrom::Start(0));
        let _ = starts.write_all(keep.as_bytes());
    }
    let _ = starts.seek(SeekFrom::End(0));
    let _ = starts.write_all(format!("{now} {bytes}\n").as_bytes());
}

/// The slot is held: say who holds it (in the slot file) and become the command.
fn start(
    f: File,
    n: u32,
    cmd: &[String],
    mem: Option<u64>,
    caps: &[(&'static str, String)],
    err: &mut dyn Write,
) -> i32 {
    let info = obj(vec![
        ("pid", n_u(u64::from(std::process::id()))),
        ("uid", n_u(u64::from(nix::unistd::getuid().as_raw()))),
        ("name", s(&child::name_of(&cmd[0]))),
        ("since", n_u(now_s())),
        ("mem_gb", mem.map_or(Value::Null, |m| n_u(m / GB))),
    ]);
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .env(HELD_ENV, format!("{n}:{}", f.as_raw_fd()))
        .envs(caps.iter().map(|(k, v)| (*k, v.as_str())));
    slot_file::become_holder(f, &format!("slot {n}"), &info, command, err)
}

fn n_u(x: u64) -> Value {
    n(x as f64)
}

/// A slot is already held by this process tree: `BOLD_SLOT=<n>:<fd>`, and that descriptor is open on slot n's file
/// (checked by device and inode through `/dev/fd`). A stale variable alone does not count.
fn already_held(dir: &Path) -> bool {
    let Some((n, fd)) = std::env::var(HELD_ENV).ok().and_then(|v| {
        let (a, b) = v.split_once(':')?;
        Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))
    }) else {
        return false;
    };
    let (Ok(a), Ok(b)) = (
        std::fs::metadata(format!("/dev/fd/{fd}")),
        std::fs::metadata(dir.join(room::slot_file(n))),
    ) else {
        return false;
    };
    a.dev() == b.dev() && a.ino() == b.ino()
}

struct Opts {
    json: bool,
    mem: Option<u64>,
    timeout: u64,
    cmd: Vec<String>,
}

fn parse(words: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        json: false,
        mem: None,
        timeout: DEFAULT_TIMEOUT_S,
        cmd: vec![],
    };
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let val = || {
            words
                .get(i + 1)
                .cloned()
                .ok_or(format!("{w} needs a value"))
        };
        match w {
            "--" => {
                o.cmd = words[i + 1..].to_vec();
                break;
            }
            "--json" => o.json = true,
            "--mem" => {
                let v = val()?;
                let g: u64 = v.parse().ok().filter(|g| (1..=4096).contains(g)).ok_or("--mem takes whole GB, 1 to 4096")?;
                o.mem = Some(g * GB);
                i += 1;
            }
            "--timeout" => {
                let v = val()?;
                let t = crate::parse_duration(&v).filter(|t| *t >= 1).ok_or("--timeout takes 30s, 10m, 6h or 2d")?;
                o.timeout = u64::try_from(t).unwrap_or(DEFAULT_TIMEOUT_S);
                i += 1;
            }
            _ => return Err(format!("unknown option {w}; usage: boldos slot run [--mem GB] [--timeout 6h] -- CMD... | boldos slot [--json]")),
        }
        i += 1;
    }
    Ok(o)
}

/// `boldos slot ...` (the words after `slot`): `slot [--json]` shows who holds the slots, `slot run [...] -- CMD`
/// runs CMD in one.
pub fn cmd_slot(
    words: &[String],
    helper: &dyn Helper,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let run = words.first().map(String::as_str) == Some("run");
    let o = match parse(if run { &words[1..] } else { words }) {
        Ok(o) => o,
        Err(m) => {
            let _ = writeln!(err, "boldos: {m}");
            return ExitCode::Usage.code();
        }
    };
    // A command without `run`, or `run` without a command.
    if run == o.cmd.is_empty() {
        let _ = writeln!(
            err,
            "boldos: give a command after --: boldos slot run -- CMD..."
        );
        return ExitCode::Usage.code();
    }
    let dir = slot_file::dir();
    if !run {
        return status(&dir, o.json, helper, out);
    }
    if !dir.is_dir() {
        let _ = writeln!(
            err,
            "boldos: the slot directory {} is missing: helperd makes it when it starts. Nothing ran.",
            dir.display()
        );
        return ExitCode::Internal.code();
    }
    if already_held(&dir) {
        // Nested inside a held slot: run in it, never wait for a second one (a floor of 1 would wait forever).
        let e = Command::new(&o.cmd[0]).args(&o.cmd[1..]).exec();
        return child::cannot_run(err, &o.cmd[0], &e);
    }
    let began = Instant::now();
    let mut said: Option<Instant> = None;
    let declared = o.mem.unwrap_or(DEFAULT_MEM_GB * GB);
    loop {
        let r = read_room(helper);
        let caps = job_caps(r.cores, r.ceiling, |k| std::env::var_os(k).is_some());
        if !r.disk_stop {
            for k in 1..=r.floor {
                if let Some(f) = slot_file::take(&dir.join(room::slot_file(k))) {
                    if let Ok(mut st) = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(dir.join(room::STARTS_FILE))
                    {
                        if lock_starts(&st) {
                            record_start(&mut st, now_s(), declared);
                        }
                    }
                    return start(f, k, &o.cmd, o.mem, &caps, err);
                }
            }
            if r.verdict.is_some_and(Verdict::go) && r.floor < r.ceiling {
                // One start above the floor at a time: the starts file's lock. Busy: look again next time.
                if let Ok(mut st) = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(dir.join(room::STARTS_FILE))
                {
                    if st.try_lock().is_ok() {
                        let mut text = String::new();
                        let _ = st.read_to_string(&mut text);
                        let now = now_s();
                        let need = recent_bytes(&text, now).saturating_add(declared);
                        if r.headroom.is_some_and(|h| need <= h) {
                            for k in r.floor + 1..=r.ceiling {
                                if let Some(f) = slot_file::take(&dir.join(room::slot_file(k))) {
                                    record_start(&mut st, now, declared);
                                    drop(st);
                                    return start(f, k, &o.cmd, o.mem, &caps, err);
                                }
                            }
                        }
                    }
                }
            }
        }
        let waited = began.elapsed();
        if waited.as_secs() >= o.timeout {
            let why = if r.disk_stop {
                ": the disk is below its STOP line (boldos disk)"
            } else {
                ""
            };
            let _ = writeln!(
                err,
                "boldos: no slot within {}s{why}; nothing ran",
                o.timeout
            );
            return EXIT_TIMEOUT;
        }
        let tell = said.is_none_or(|t| t.elapsed() >= Duration::from_secs(300));
        if tell {
            let v = r.verdict.map_or("UNKNOWN", Verdict::name);
            let _ = writeln!(
                err,
                "boldos: waiting for a heavy slot ({} always open, {} at most; room: {v}). This is normal: do not retry \
                 or bypass it. boldos slot shows the holders.",
                r.floor, r.ceiling
            );
            said = Some(Instant::now());
        }
        let left = o.timeout.saturating_sub(waited.as_secs()).max(1);
        std::thread::sleep(Duration::from_secs(POLL_S.min(left)));
    }
}

/// `slot`: each slot, free or busy, and who holds it (pid, command name, since), then the room verdict.
fn status(dir: &Path, json_mode: bool, helper: &dyn Helper, out: &mut dyn Write) -> i32 {
    let r = read_room(helper);
    let mut rows = Vec::new();
    for k in 1..=room::MAX_SLOTS {
        let Ok(mut f) = File::open(dir.join(room::slot_file(k))) else {
            continue;
        };
        let state = match f.try_lock_shared() {
            Ok(()) => "free",
            Err(TryLockError::WouldBlock) => "busy",
            Err(TryLockError::Error(_)) => "unknown",
        };
        if state == "free" && k > r.ceiling {
            continue;
        }
        let mut row = obj(vec![
            ("slot", n_u(u64::from(k))),
            (
                "kind",
                s(if k <= r.floor {
                    "always open"
                } else {
                    "opens with room"
                }),
            ),
            ("state", s(state)),
        ]);
        if state == "busy" {
            let mut text = String::new();
            let _ = f.read_to_string(&mut text);
            if let Ok(info) = json::parse(text.trim()) {
                for key in ["pid", "name", "since", "mem_gb"] {
                    if let Some(v) = info.field(key) {
                        row.set(key, v.clone());
                    }
                }
            }
        }
        rows.push(row);
    }
    let v = r.verdict.map_or("UNKNOWN", Verdict::name);
    if json_mode {
        let doc = obj(vec![
            ("slots", arr(rows)),
            ("floor", n_u(u64::from(r.floor))),
            ("ceiling", n_u(u64::from(r.ceiling))),
            ("room", s(v)),
        ]);
        let _ = writeln!(out, "{}", json::to_string(&doc));
        return 0;
    }
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "no slot files in {}: helperd makes them when it starts",
            dir.display()
        );
    }
    for row in &rows {
        let f = |k: &str| row.str_of(k).unwrap_or_default();
        let num = |k: &str| row.num_of(k).map(|x| x as i64);
        let mut line = format!(
            "slot {} ({}): {}",
            num("slot").unwrap_or(0),
            f("kind"),
            f("state")
        );
        if f("state") == "busy" {
            let since = num("since").map_or("?".into(), |t| {
                bold_proto::time::fmt_ts(t.saturating_mul(1000))
            });
            line.push_str(&format!(
                " by {} (pid {}, since {since}{})",
                f("name"),
                num("pid").map_or("?".into(), |p| p.to_string()),
                num("mem_gb").map_or(String::new(), |g| format!(", {g} GB declared")),
            ));
        }
        // The holder wrote its name into a file that the whole group can write.
        let _ = writeln!(out, "{}", crate::plain_text(&line));
    }
    let _ = writeln!(
        out,
        "room now: {v}; {} always open, {} at most",
        r.floor, r.ceiling
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_text_puts_the_verdict_first_and_a_reason_on_its_reading() {
        let d = json::parse(
            r#"{"verdict":"WAIT","reasons":["load 9.5 > 8 cores","could not read: ram"],
              "memory":{"state":"ok","pressure":"normal","available_pct":40,"compressed_bytes":1073741824,
                        "ram_bytes":17179869184,"free_bytes":2147483648},
              "load":{"state":"wait","load1":9.5,"cores":8},
              "disk":{"state":"ok","free_bytes":107374182400,"low_below_bytes":53687091200,
                      "stop_below_bytes":16106127360}}"#,
        )
        .unwrap();
        let want = "\
WAIT: the Mac is busy; wait, or queue the work with boldos slot run
  memory ok: pressure normal, 40% available, compressed 1.1 GB of 17.2 GB RAM, free 2.1 GB
  load wait: 9.5 on 8 cores (why: load 9.5 > 8 cores)
  disk ok: 107.4 GB free; LOW-DISK below 53.7 GB, STOP below 16.1 GB
  why: could not read: ram";
        assert_eq!(room_text(&d), want);
    }

    #[test]
    fn a_guest_fits_only_when_room_says_go_and_the_headroom_holds_it_with_the_recent_starts() {
        let gb = 1u64 << 30;
        let ok = Some(Verdict::Ok);
        assert!(memory_fits(ok, Some(10 * gb), 0, 4 * gb).is_ok());
        assert!(memory_fits(Some(Verdict::LowDisk), Some(10 * gb), 0, 4 * gb).is_ok());
        assert!(
            memory_fits(ok, Some(10 * gb), 6 * gb, 4 * gb).is_ok(),
            "exactly the headroom fits"
        );
        // Negative controls: each refusal has its own reason.
        let why = |r: Result<(), String>| r.unwrap_err();
        assert!(
            why(memory_fits(ok, Some(10 * gb), 7 * gb, 4 * gb)).contains("headroom is 10240 MB")
        );
        assert!(
            why(memory_fits(Some(Verdict::Wait), Some(100 * gb), 0, gb)).contains("room says WAIT")
        );
        assert!(why(memory_fits(Some(Verdict::Stop), Some(100 * gb), 0, gb)).contains("STOP"));
        assert!(why(memory_fits(None, Some(100 * gb), 0, gb)).contains("cannot be read"));
        assert!(why(memory_fits(ok, None, 0, gb)).contains("no memory headroom"));
        assert!(memory_fits(ok, Some(0), 0, 1).is_err());
    }

    #[test]
    fn recent_starts_count_for_five_minutes() {
        let text = "100 10\n350 20\nbad line\n399 5\n";
        assert_eq!(recent_bytes(text, 399), 35);
        assert_eq!(recent_bytes(text, 400), 25, "the start at 100 is 300 s old");
        assert_eq!(recent_bytes(text, 349), 10, "a future line does not count");
    }

    #[test]
    fn job_caps_share_the_cores_and_never_replace_the_callers_value() {
        let none = |_: &str| false;
        let caps = job_caps(Some(16), 4, none);
        let want: Vec<(&str, String)> = vec![
            ("CARGO_BUILD_JOBS", "4".into()),
            ("NEXTEST_TEST_THREADS", "4".into()),
            ("GOMAXPROCS", "4".into()),
            ("MAKEFLAGS", "-j4".into()),
        ];
        assert_eq!(caps, want);
        assert_eq!(job_caps(Some(4), 3, none)[0].1, "2", "never below 2");
        assert_eq!(job_caps(Some(10), 3, none)[0].1, "3", "rounded down");
        let caller = |k: &str| k == "GOMAXPROCS" || k == "MAKEFLAGS";
        let names: Vec<&str> = job_caps(Some(16), 2, caller).iter().map(|c| c.0).collect();
        assert_eq!(names, ["CARGO_BUILD_JOBS", "NEXTEST_TEST_THREADS"]);
        assert!(job_caps(None, 1, none)[0].1.parse::<u64>().unwrap() >= 2);
    }
}
