//! Small per-service state files, shared between the processes that make up the tree: `bold run`
//! (writes the pid record), `bold finish` (writes the backoff record after every exit) and the Bold
//! daemon (reads all of them; writes intents and resets). Each write is tmp + rename.

use crate::ctx::{write_atomic, write_synced, Ctx};
use crate::json::{self, n, obj, opt_n, opt_s, s, Arr, Bool, Null, Value};
use std::collections::BTreeMap;

/// The backoff record: <sup>/svc/<id>.bo.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bo {
    pub failures: Vec<f64>,
    /// Pauses taken since the last healthy run (`backoff::PAUSES_MIN`). An older release does not know the field.
    pub pauses: u32,
    pub policy: Policy,
    pub why: Option<String>,
    pub last_exit: Option<LastExit>,
}

/// What the restart policy decided at the row's last exit. In the file it is `failed`, `held`, `heldBy` and `notBefore`,
/// the four fields of every release.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Policy {
    #[default]
    Ok,
    /// `bold run` sleeps until this time (wall ms) before it starts the row.
    Backoff { until: f64 },
    Failed,
    Held(HoldBy),
}

/// What a hold is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldBy {
    /// The lifeboat's log names the process: the row starts again only when the supervisor's own memory guard also reads
    /// normal (`backoff::hold_clears`). `heldBy: "lifeboat"` in the file.
    Lifeboat,
    /// A kill record names it. `heldBy: null`, as for `Pcontrol`: a file with a null reads as `Record`.
    Record,
    /// The kernel killed a row marked `taskpolicy -P kill`.
    Pcontrol,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LastExit {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub at: f64,
}

impl Bo {
    pub fn read(ctx: &Ctx, id: &str) -> Bo {
        let Ok(t) = std::fs::read_to_string(ctx.file(id, "bo")) else { return Bo::default() };
        let Ok(v) = json::parse(&t) else { return Bo::default() };
        let flag = |k: &str| v.field(k).and_then(super::json::Value::as_bool).unwrap_or(false);
        Bo {
            failures: v.field("failures").and_then(|a| a.as_arr()).map(|a| a.iter().filter_map(super::json::Value::as_f64).collect()).unwrap_or_default(),
            pauses: v.num_of("pauses").map_or(0, |x| x as u32),
            policy: match (flag("failed"), flag("held"), v.num_of("notBefore")) {
                (true, _, _) => Policy::Failed,
                (false, true, _) => Policy::Held(if v.str_of("heldBy").as_deref() == Some("lifeboat") { HoldBy::Lifeboat } else { HoldBy::Record }),
                (false, false, Some(until)) => Policy::Backoff { until },
                (false, false, None) => Policy::Ok,
            },
            why: v.str_of("why"),
            last_exit: v.field("lastExit").map(|e| LastExit {
                code: e.field("code").and_then(super::json::Value::as_i64).map(|c| c as i32),
                signal: e.str_of("signal"),
                at: e.num_of("at").unwrap_or(0.0),
            }),
        }
    }
    fn to_json(&self) -> Value {
        let (failed, held, held_by, until) = match self.policy {
            Policy::Ok => (false, false, Null, None),
            Policy::Backoff { until } => (false, false, Null, Some(until)),
            Policy::Failed => (true, false, Null, None),
            Policy::Held(HoldBy::Lifeboat) => (false, true, s("lifeboat"), None),
            Policy::Held(HoldBy::Record | HoldBy::Pcontrol) => (false, true, Null, None),
        };
        let mut v = vec![("failures", Arr(self.failures.iter().map(|x| n(*x)).collect()))];
        if self.pauses > 0 {
            v.push(("pauses", n(f64::from(self.pauses))));
        }
        v.extend([
            ("failed", Bool(failed)),
            ("held", Bool(held)),
            ("heldBy", held_by),
            ("why", opt_s(&self.why)),
            ("notBefore", opt_n(until)),
            ("lastExit", self.last_exit.as_ref().map_or(Null, LastExit::to_json)),
        ]);
        obj(v)
    }
    /// On a full disk a record that lets the row run is not saved. The old one goes then: it may say `failed` or `held`,
    /// and every later reader would keep the row down. No file reads as a row that may run.
    pub fn write(&self, ctx: &Ctx, id: &str) {
        let f = ctx.file(id, "bo");
        let _ = std::fs::create_dir_all(ctx.files());
        if write_atomic(&f, json::to_string(&self.to_json()).as_bytes()).is_err() && self.policy == Policy::Ok {
            let _ = std::fs::remove_file(&f);
        }
    }
}

impl LastExit {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("code", self.code.map_or(Null, n)),
            ("signal", opt_s(&self.signal)),
            ("at", n(self.at)),
        ])
    }
}

/// An intent marker: the next exit of this service was asked for (stop/restart), so `bold finish`
/// must not count it as a failure. A marker is good for `INTENT_FRESH_MS`, or for the row's stop grace and
/// `INTENT_MARGIN_MS` when that is longer; an older one is ignored.
pub const INTENT_FRESH_MS: f64 = 120_000.0;
const INTENT_MARGIN_MS: f64 = 30_000.0;
pub fn write_intent(ctx: &Ctx, id: &str, what: &str, now: f64) {
    let _ = std::fs::create_dir_all(ctx.files());
    let _ = write_atomic(&ctx.file(id, "intent"), format!("{what} {}\n", now as i64).as_bytes());
}
/// Read and remove the marker; Some(what) only if it was fresh for a row with this stop grace.
pub fn take_intent(ctx: &Ctx, id: &str, now: f64, grace_s: f64) -> Option<String> {
    let p = ctx.file(id, "intent");
    let t = std::fs::read_to_string(&p).ok()?;
    let _ = std::fs::remove_file(&p);
    let mut it = t.split_whitespace();
    let what = it.next()?.to_string();
    let at: f64 = it.next()?.parse().ok()?;
    if now - at <= INTENT_FRESH_MS.max(grace_s * 1000.0 + INTENT_MARGIN_MS) { Some(what) } else { None }
}

/// The orphan guard's record: "<pid> <start time in µs>", written by `bold run` before exec.
pub fn read_pid_record(ctx: &Ctx, id: &str) -> Option<(i32, u64)> {
    parse_pid_record(&std::fs::read_to_string(ctx.file(id, "pid")).ok()?)
}
pub fn parse_pid_record(t: &str) -> Option<(i32, u64)> {
    let mut it = t.split_whitespace();
    let pid: i32 = it.next()?.parse().ok()?;
    let st: u64 = it.next()?.parse().ok()?;
    if pid > 1 { Some((pid, st)) } else { None }
}
pub fn write_pid_record(ctx: &Ctx, id: &str, pid: i32, start_us: u64) {
    let _ = std::fs::create_dir_all(ctx.files());
    let _ = write_atomic(&ctx.file(id, "pid"), format!("{pid} {start_us}\n").as_bytes());
}

/// What a start ran: `<pid> <start time in us> <run digest> <profile digest or ->`, written by `bold run` before the
/// exec (the pid and its start time stay the same across it). The run digest is `bold_proto::sandbox::run_digest` of
/// the row's run; the profile digest is `file_digest` of the profile a sandboxed run names, as it was read at the
/// start. The status shows both for the running pid (`runDigest`, `profileDigest`), so helperd's verify can tell a
/// process that started from the registry's run and the profile on disk from one that started from an older run
/// (before its row sandbox) or an older profile: a reload keeps a running process.
///
/// The record is in the supervisor's state, which the row's uid can write. A row in its profile cannot (its writes
/// are its data dir only); a process with no profile can, and the record is no proof against it: it says what `bold
/// run` started, nothing more.
pub fn write_started(ctx: &Ctx, id: &str, pid: i32, start_us: u64, run: &[String]) -> std::io::Result<()> {
    let d = bold_proto::sandbox::run_digest(run);
    let prof = match bold_proto::sandbox::split(run) {
        Some(Ok(w)) => bold_proto::sandbox::file_digest(&std::fs::read(w.profile)?),
        _ => "-".to_string(),
    };
    write_atomic(&ctx.file(id, "started"), format!("{pid} {start_us} {d} {prof}\n").as_bytes())
}

/// A start record (`write_started`) that is the running pid's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub run: String,
    /// None: the run named no profile.
    pub profile: Option<String>,
}

/// The start record of `pid`, when it is that process's: the same pid AND the same start time (a pid can be reused).
/// The file is opened as the supervisor reads every file a row can reach: no link followed, no FIFO waited on, one
/// link, the supervisor's own uid, at most 4 KiB.
pub fn started_record(ctx: &Ctx, id: &str, pid: i32) -> Option<Started> {
    use std::io::Read;
    let want = bold_lifeboat_contract::checked::Want { owner: Some(crate::sys::uid()), one_link: true, no_other_write: false, max_len: Some(4096) };
    let (f, _) = bold_lifeboat_contract::checked::checked_open(&ctx.file(id, "started"), want).ok()?;
    let mut t = String::new();
    f.take(4096).read_to_string(&mut t).ok()?;
    parse_started(&t, pid, crate::sys::start_time_us(pid)?)
}

pub fn parse_started(t: &str, pid: i32, start_us: u64) -> Option<Started> {
    let hex = |d: &str| d.len() == 24 && d.bytes().all(|c| c.is_ascii_hexdigit());
    let mut it = t.split_whitespace();
    let p: i32 = it.next()?.parse().ok()?;
    let st: u64 = it.next()?.parse().ok()?;
    let run = it.next().filter(|d| hex(d))?;
    let prof = match it.next()? {
        "-" => None,
        d if hex(d) => Some(d.to_string()),
        _ => return None,
    };
    (p == pid && st == start_us && it.next().is_none()).then(|| Started { run: run.to_string(), profile: prof })
}

/// Whose stop a stopped row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopBy {
    /// A stop by request.
    Owner,
    /// The drain in force.
    Drain,
}

/// <sup>/state.json: {stopped:[ids], lastRuns:{id: ms}, drained?:{at, boot, session?, ids}}. `stopped` and `lastRuns` are the Node
/// boldd's shape, so a cutover keeps both "stopped by request" and the catch-up history.
#[derive(Clone, Debug, Default)]
pub struct Persist {
    pub last_runs: BTreeMap<String, f64>,
    stopped: BTreeMap<String, StopBy>,
    /// The drain in force (docs/parts/supervisor.md, "Drain"): set by `drain`, cleared by `undrain`, by a reboot, or when
    /// `start` has taken every drained row out of it.
    drain: Option<Drain>,
}

/// A drain: when it ran (wall ms) and the boot it ran in.
#[derive(Clone, Debug)]
struct Drain {
    at: f64,
    boot: Boot,
}

/// A boot: its time (kern.boottime, ms) and its identity (kern.bootsessionuuid; None when it was not read, or in a file
/// of an older release).
#[derive(Clone, Debug)]
pub struct Boot {
    pub at: f64,
    pub session: Option<String>,
}

/// Two boot times that differ by more than this are two boots.
const SAME_BOOT_MS: f64 = 2000.0;
impl Boot {
    /// The identity decides when both have one: a clock step moves kern.boottime.
    fn same(&self, other: &Boot) -> bool {
        match (&self.session, &other.session) {
            (Some(a), Some(b)) => a == b,
            _ => (self.at - other.at).abs() <= SAME_BOOT_MS,
        }
    }
}
impl Persist {
    /// Read `<sup>/state.json`. No file is an empty state. A file that cannot be read or parsed is an error: its stops
    /// are lost, and that must be said.
    pub fn read(ctx: &Ctx) -> Result<Persist, String> {
        let mut tries = 0;
        let t = loop {
            match std::fs::read_to_string(ctx.sup().join("state.json")) {
                Ok(t) => break t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Persist::default()),
                // Not damage yet: a read that failed may pass (a full file table).
                Err(e) if e.kind() != std::io::ErrorKind::InvalidData && tries < 5 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let v = json::parse(&t).map_err(|e| e.to_string())?;
        let ids = |v: &Value, k: &str| -> Vec<String> { v.field(k).and_then(|a| a.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
        let drain = v.field("drained").and_then(|d| Some((Drain { at: d.num_of("at")?, boot: Boot { at: d.num_of("boot")?, session: d.str_of("session") } }, ids(d, "ids"))));
        let by = |id: &String| if drain.as_ref().is_some_and(|(_, held)| held.contains(id)) { StopBy::Drain } else { StopBy::Owner };
        Ok(Persist {
            last_runs: v.field("lastRuns").and_then(|o| o.as_obj()).map(|o| o.iter().filter_map(|(k, x)| x.as_f64().map(|f| (k.clone(), f))).collect()).unwrap_or_default(),
            stopped: ids(&v, "stopped").into_iter().map(|id| (id.clone(), by(&id))).collect(),
            drain: drain.map(|(d, _)| d),
        })
    }
    /// Write `<sup>/state.json`. The error is the caller's to keep (round-2 #13, 2026-12-14): before, it was dropped,
    /// and a stop by request that could not be saved came back at the next supervisor start. Synced when there is a
    /// stop log: it is the only other record of a stop, and is removed after this. Else not (each timer run saves).
    pub fn write(&self, ctx: &Ctx) -> std::io::Result<()> {
        let mut v = obj(vec![
            ("stopped", Arr(self.stopped.keys().map(|x| s(x)).collect())),
            ("lastRuns", Value::Obj(self.last_runs.iter().map(|(k, x)| (k.clone(), n(*x))).collect())),
        ]);
        if let Some(d) = &self.drain {
            let mut drained = vec![("at", n(d.at)), ("boot", n(d.boot.at))];
            drained.extend(d.boot.session.as_deref().map(|x| ("session", s(x))));
            drained.push(("ids", Arr(self.drained_ids().iter().map(|x| s(x)).collect())));
            v.set("drained", obj(drained));
        }
        let write = if ctx.sup().join("stops.log").exists() { write_synced } else { write_atomic };
        write(&ctx.sup().join("state.json"), json::to_string(&v).as_bytes())
    }
    /// Why the row is stopped; None: it may run.
    pub fn stop_of(&self, id: &str) -> Option<StopBy> {
        self.stopped.get(id).copied()
    }
    pub fn stopped_ids(&self) -> impl Iterator<Item = &str> {
        self.stopped.keys().map(String::as_str)
    }
    /// When the drain in force began (wall ms).
    pub fn drained_at(&self) -> Option<f64> {
        self.drain.as_ref().map(|d| d.at)
    }
    fn drained_ids(&self) -> Vec<String> {
        self.stopped.iter().filter(|(_, by)| **by == StopBy::Drain).map(|(id, _)| id.clone()).collect()
    }
    /// A stop by request. During a drain it makes the stop the owner's, not the drain's: `undrain` must not free it
    /// (review round 3, Astra #8, 2026-12-14).
    pub fn stop(&mut self, id: &str) {
        self.stopped.insert(id.to_string(), StopBy::Owner);
        self.end_empty_drain();
    }
    /// A start by request: nothing here holds the row down any more.
    pub fn free(&mut self, id: &str) {
        self.stopped.remove(id);
        self.end_empty_drain();
    }
    /// A row left the registry: forget its stop. True when there was one. The drain stays in force.
    pub fn forget(&mut self, id: &str) -> bool {
        self.stopped.remove(id).is_some()
    }
    /// The drain ends when a start or a stop by request takes its last row.
    fn end_empty_drain(&mut self) {
        if self.drained_ids().is_empty() {
            self.drain = None;
        }
    }
    /// Hold `ids` stopped by a drain at `at` (a second drain adds to the first and keeps its time).
    ///
    /// A row already stopped by request does NOT join the drain (review round 3, Astra #8, 2026-12-14): the two
    /// reasons are kept apart, so `undrain` (and a reboot, and the update's clean supervisor restart, which is
    /// drain, shutdown, undrain) frees only the rows the drain stopped. Before, the drain took every row and
    /// `end_drain` cleared "stopped by request" for all of them: an owner-stopped server started again.
    pub fn drain(&mut self, ids: &[String], at: f64, boot: &Boot) {
        self.drain.get_or_insert_with(|| Drain { at, boot: boot.clone() });
        for id in ids {
            self.stopped.entry(id.clone()).or_insert(StopBy::Drain);
        }
    }
    /// `undrain`: the rows the drain held, now free to start. Ends the drain.
    pub fn end_drain(&mut self) -> Vec<String> {
        let ids = self.drained_ids();
        self.stopped.retain(|_, by| *by == StopBy::Owner);
        self.drain = None;
        ids
    }
    /// At daemon start: a drain from an earlier boot is over (a reboot is the way back from a drain). True when
    /// it ended here.
    pub fn end_drain_after_reboot(&mut self, boot: &Boot) -> bool {
        if self.drain.as_ref().is_some_and(|d| !d.boot.same(boot)) {
            self.end_drain();
            return true;
        }
        false
    }
    /// Forget the stop of every id that is not in `ids`. True when there was one. The drain stays in force.
    pub fn keep_only(&mut self, ids: &[String]) -> bool {
        let before = self.stopped.len();
        self.stopped.retain(|id, _| ids.contains(id));
        self.stopped.len() != before
    }
}

/// The stop log, `<sup>/stops.log` (review round 3, Astra #13, 2026-12-14): one line `stop <id> <ms>` or `start <id> <ms>`
/// appended BEFORE a stop or start by request acts, with no fsync. `state.json` is rewritten whole (a new temp file,
/// then a rename), which a full disk refuses; a short append to an existing file often still fits in its last block.
/// A supervisor that dies before its next good `state.json` write replays the log at start, so an owner's stop is not
/// lost. The log is removed after each good `state.json` write (it only holds what is not saved there yet).
pub fn append_stop_log(ctx: &Ctx, id: &str, stopped: bool, now: f64) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(ctx.sup().join("stops.log"))?;
    f.write_all(format!("{} {id} {}\n", if stopped { "stop" } else { "start" }, now as i64).as_bytes())
}

/// Apply the stop log to `p` in order; returns how many lines it applied. A line that does not parse is skipped.
pub fn replay_stop_log(ctx: &Ctx, p: &mut Persist) -> usize {
    let Ok(t) = std::fs::read_to_string(ctx.sup().join("stops.log")) else { return 0 };
    let mut n = 0;
    for line in t.lines() {
        let mut it = line.split_whitespace();
        let (Some(what), Some(id)) = (it.next(), it.next()) else { continue };
        if !bold_proto::ident::id_ok(id) || !matches!(what, "stop" | "start") {
            continue;
        }
        if what == "stop" { p.stop(id) } else { p.free(id) }
        n += 1;
    }
    n
}

/// After a good `state.json` write: the log holds nothing that is not saved.
pub fn clear_stop_log(ctx: &Ctx) {
    let _ = std::fs::remove_file(ctx.sup().join("stops.log"));
}

/// The lifeboat's kill record (`<lifeboat dir>/kills.json`, `crates/bold-lifeboat/src/kills.rs`; docs/history/lifeboat-design-and-experiments.md, "The
/// kill record"), written BEFORE each signal, on a level change and at least every 60 s:
/// {v, mode: armed|dry-run, acting, level: normal|act|critical, updated_ms, kills: [{pid, start (µs), start_s, pgid, ts,
/// signal, level, why, rule}]}. The default (calm, no kills) stands for a record that says nothing: see `parse_kills`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KillRecord {
    pub acting: bool,
    /// The lifeboat's memory level is act or critical.
    pub high: bool,
    pub kills: Vec<RecordedKill>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedKill {
    pub pid: i32,
    /// The killed process's group (0 = not in the record). A service leads its own group (s6 runs ./run with setsid), so
    /// pgid == the service pid means that one of the service's children was killed.
    pub pgid: i32,
    pub start_s: i64,
    pub ts: f64,
    /// The lifeboat's decision kind (`backoff::holds_for`).
    pub why: String,
}
/// The file is rewritten at least every 60 s; older than this = the lifeboat is not running.
pub const RECORD_FRESH_MS: f64 = 3.0 * 60_000.0;

/// Fresh (3 min) and armed: as the file says. A fresh dry run (the uid-scoped rules) that lists kills (the last-resort
/// tier's, armed on its own mode): the kills and the level, not acting, so a hold waits for the lifeboat's memory level to
/// be calm. A dry run with no kills, a missing or stale file, junk or another mode: nothing.
pub fn parse_kills(v: Option<&Value>, now: f64) -> KillRecord {
    let Some(v) = v else { return KillRecord::default() };
    if !v.num_of("updated_ms").is_some_and(|ts| ts > 0.0 && now - ts <= RECORD_FRESH_MS) {
        return KillRecord::default();
    }
    let kills: Vec<RecordedKill> = v.field("kills").and_then(|k| k.as_arr()).map(|a| {
        a.iter().filter_map(|k| Some(RecordedKill {
            pid: k.num_of("pid")? as i32,
            pgid: k.num_of("pgid").unwrap_or(0.0) as i32,
            start_s: k.num_of("start_s").unwrap_or(0.0) as i64,
            ts: k.num_of("ts").unwrap_or(0.0),
            why: k.str_of("why").unwrap_or_default(),
        })).collect()
    }).unwrap_or_default();
    let high = matches!(v.str_of("level").as_deref(), Some("act" | "critical"));
    match v.str_of("mode").as_deref() {
        Some("armed") => KillRecord { acting: v.field("acting").and_then(super::json::Value::as_bool).unwrap_or(false), high, kills },
        Some("dry-run") if !kills.is_empty() => KillRecord { acting: false, high, kills },
        _ => KillRecord::default(),
    }
}
pub fn read_kills_doc(ctx: &Ctx) -> Option<Value> {
    std::fs::read_to_string(lifeboat_dir(ctx).join(bold_lifeboat_contract::log::KILLS)).ok().and_then(|t| json::parse(&t).ok())
}
/// Can this fresh kill record hold an armed kill: the uid-scoped rules armed (`mode`), or the last-resort tier
/// armed (`last_resort`, which kills on its own mode)? `bold finish` re-reads the record once when a row died of a
/// signal before its record landed.
pub fn kills_armed(v: Option<&Value>, now: f64) -> bool {
    let Some(v) = v else { return false };
    let fresh = v.num_of("updated_ms").is_some_and(|t| t > 0.0 && now - t <= RECORD_FRESH_MS);
    fresh && (v.str_of("mode").as_deref() == Some("armed") || v.str_of("last_resort").as_deref() == Some("armed"))
}
/// The kill record as `bold finish` and the hold check read it.
pub fn read_kills(ctx: &Ctx, now: f64) -> KillRecord {
    parse_kills(read_kills_doc(ctx).as_ref(), now)
}

/// The lifeboat's folder (`bold-lifeboat`, root; docs/history/lifeboat-design-and-experiments.md, "Log"). The pkg makes it root:wheel 0755 and the
/// lifeboat writes `lifeboat.jsonl` 0644, so the supervisor (`_boldsvc`) can read it; nothing here writes to it.
pub const LIFEBOAT_DIR: &str = bold_proto::paths::LIFEBOAT_DIR;
/// How much of the end of the log `bold finish` reads. A kill line is about 600 bytes and `bold finish` runs about a
/// second after the kill, so the line is near the end; 256 KiB is hundreds of lines.
pub const LIFEBOAT_TAIL_BYTES: u64 = 256 << 10;

/// One armed `kill` or `term` line of `lifeboat.jsonl`: the lifeboat signalled this exact process.
#[derive(Clone, Debug, PartialEq)]
pub struct LifeboatKill {
    pub pid: i32,
    /// The process's start time in µs since the epoch (the kernel's p_start, the same clock as the pid record).
    pub start_us: u64,
    /// Wall ms of the line.
    pub ts: f64,
    /// `normal`, `last-resort` or `last-resort-group`.
    pub tier: String,
    /// The rule that chose it: the reason's first word (`disposable`, `runaway`, `grower`, `disk`, `cpu`, `policy`,
    /// `cpu-spin`, or the tier name on a last-resort line).
    pub why: String,
    /// `kern.memorystatus_vm_pressure_level` at the kill (0 when the line has none).
    pub kernel_level: i32,
}

/// The armed `kill` and `term` lines in `text` (lines of `lifeboat.jsonl`), read by the one parser
/// (`bold_lifeboat_contract::log::kills`). A line with no start time or no tier is skipped too: `bold finish` matches
/// a kill to its child by pid and start time. Pure.
pub fn parse_lifeboat(text: &str) -> Vec<LifeboatKill> {
    bold_lifeboat_contract::log::kills(text)
        .into_iter()
        .filter_map(|k| {
            Some(LifeboatKill {
                pid: k.pid,
                start_us: Some(k.start_us).filter(|s| *s > 0)?,
                ts: k.ts,
                tier: k.tier?,
                why: k.why,
                kernel_level: k.kernel_level,
            })
        })
        .collect()
}

/// The folder `bold finish` reads: `<state>/box-resources/lifeboat/` when it exists (tests only: an environment
/// variable does not reach ./finish), else `LIFEBOAT_DIR`.
pub fn lifeboat_dir(ctx: &Ctx) -> std::path::PathBuf {
    let t = ctx.state.join("box-resources/lifeboat");
    if t.is_dir() { t } else { std::path::PathBuf::from(LIFEBOAT_DIR) }
}

/// The lifeboat's recent kills: the end of `lifeboat.jsonl`, and of `lifeboat.jsonl.1` when the current file is shorter
/// than the tail (it was just rotated; `bold_lifeboat_contract::log::recent_text`). None when there is no log (no
/// lifeboat on this box, or it cannot be read).
pub fn read_lifeboat(ctx: &Ctx) -> Option<Vec<LifeboatKill>> {
    use bold_lifeboat_contract::log::{recent_text, LOG, LOG_OLD};
    let d = lifeboat_dir(ctx);
    let text = recent_text(|f| std::fs::File::open(d.join(f)).ok(), LOG, LOG_OLD, LIFEBOAT_TAIL_BYTES)?;
    Some(parse_lifeboat(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// A boot with no identity, as an older release saved it.
    fn at(at: f64) -> Boot {
        Boot { at, session: None }
    }

    #[test]
    fn a_drain_holds_its_rows_until_start_undrain_or_a_reboot() {
        let mut p = Persist::default();
        p.drain(&ids(&["a", "b"]), 100.0, &at(5000.0));
        p.drain(&ids(&["b", "c"]), 200.0, &at(5000.0)); // a row a reload added while drained
        assert_eq!((p.drained_at(), p.drained_ids()), (Some(100.0), ids(&["a", "b", "c"])), "the first drain's time stays");
        // `bold start a` frees one row; the drain lasts while another row is held
        p.free("a");
        assert!(p.stop_of("a").is_none() && p.drained_at().is_some());
        // the same boot: nothing changes; a later boot ends it and frees the rows
        assert!(!p.end_drain_after_reboot(&at(5500.0)));
        assert!(p.end_drain_after_reboot(&at(90_000.0)));
        assert!(p.drained_at().is_none() && p.stop_of("b").is_none());
        // undrain frees everything the drain held and nothing else
        let mut q = Persist::default();
        q.stop("by-hand");
        q.drain(&ids(&["x"]), 1.0, &at(1.0));
        assert_eq!(q.end_drain(), ids(&["x"]));
        assert_eq!(q.stopped_ids().collect::<Vec<_>>(), ["by-hand"]);
        // the last start ends the drain
        let mut r = Persist::default();
        r.drain(&ids(&["only"]), 1.0, &at(1.0));
        r.free("only");
        assert!(r.drained_at().is_none());
    }

    #[test]
    fn a_clock_step_does_not_end_a_drain() {
        let boot = |at: f64, id: &str| Boot { at, session: Some(id.into()) };
        let mut p = Persist::default();
        p.drain(&ids(&["a"]), 100.0, &boot(5000.0, "one"));
        assert!(!p.end_drain_after_reboot(&boot(3_605_000.0, "one")), "the same boot, and the clock was set an hour on");
        assert_eq!(p.stop_of("a"), Some(StopBy::Drain));
        assert!(p.end_drain_after_reboot(&boot(5000.0, "two")), "another boot, whatever its time");
        // With an identity on one side only, the time decides.
        p.drain(&ids(&["a"]), 100.0, &at(5000.0));
        assert!(!p.end_drain_after_reboot(&boot(5500.0, "one")));
        assert!(p.end_drain_after_reboot(&boot(90_000.0, "one")));
    }

    #[test]
    fn an_owner_stop_survives_a_drain_an_undrain_and_a_reboot() {
        // Review round 3, Astra #8 (2026-12-14): the update's clean supervisor restart is drain, shutdown, undrain.
        let mut p = Persist::default();
        p.stop("owner"); // stopped by request before the drain
        p.drain(&ids(&["owner", "run"]), 100.0, &at(5000.0));
        assert_eq!(p.stop_of("run"), Some(StopBy::Drain));
        assert_eq!(p.stop_of("owner"), Some(StopBy::Owner), "the owner's stop is not the drain's");
        assert_eq!(p.end_drain(), ids(&["run"]), "undrain frees only what the drain stopped");
        assert_eq!(p.stopped_ids().collect::<Vec<_>>(), ["owner"], "the owner's stop survives undrain");
        // the same across a reboot
        let mut q = Persist::default();
        q.stop("owner");
        q.drain(&ids(&["owner", "run"]), 100.0, &at(5000.0));
        assert!(q.end_drain_after_reboot(&at(90_000.0)));
        assert_eq!(q.stopped_ids().collect::<Vec<_>>(), ["owner"]);
        // negative control: a row the drain stopped (not stopped before) is freed
        let mut c = Persist::default();
        c.drain(&ids(&["run"]), 1.0, &at(1.0));
        c.end_drain();
        assert_eq!(c.stopped_ids().count(), 0);
    }

    #[test]
    fn the_stop_log_brings_back_a_stop_that_state_json_never_got() {
        // Review round 3, Astra #13 (2026-12-14): a stop by request whose state.json write failed, then the supervisor died.
        let state = std::env::temp_dir().join(format!("bold-stoplog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let ctx = crate::ctx::Ctx { tree: "bold".into(), state: state.clone(), root: "/r".into(), s6bin: "/b".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        std::fs::create_dir_all(ctx.sup()).unwrap();
        // Negative control: with no log, what was never saved is gone.
        let mut fresh = Persist::read(&ctx).unwrap();
        assert_eq!(replay_stop_log(&ctx, &mut fresh), 0);
        assert_eq!(fresh.stopped_ids().count(), 0);
        append_stop_log(&ctx, "a", true, 1.0).unwrap();
        append_stop_log(&ctx, "b", true, 2.0).unwrap();
        append_stop_log(&ctx, "b", false, 3.0).unwrap(); // started again: the order counts
        let mut p = Persist::read(&ctx).unwrap(); // no state.json at all
        assert_eq!(replay_stop_log(&ctx, &mut p), 3);
        assert_eq!(p.stopped_ids().collect::<Vec<_>>(), ["a"]);
        // A good write clears the log; a later replay changes nothing.
        p.write(&ctx).unwrap();
        clear_stop_log(&ctx);
        let mut q = Persist::read(&ctx).unwrap();
        assert_eq!(replay_stop_log(&ctx, &mut q), 0);
        assert_eq!(q.stop_of("a"), Some(StopBy::Owner));
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn state_json_of_another_release_reads_and_writes_back_the_same() {
        let state = std::env::temp_dir().join(format!("bold-statejson-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let ctx = crate::ctx::Ctx { tree: "bold".into(), state: state.clone(), root: "/r".into(), s6bin: "/b".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        std::fs::create_dir_all(ctx.sup()).unwrap();
        let path = ctx.sup().join("state.json");
        for doc in [
            r#"{"stopped":[],"lastRuns":{}}"#,
            r#"{"stopped":["a","b"],"lastRuns":{"t":1797249600000}}"#,
            r#"{"stopped":["a","b","c"],"lastRuns":{"t":1797249600000},"drained":{"at":1797249600500,"boot":1797000000000.25,"ids":["a","c"]}}"#,
            r#"{"stopped":["a"],"lastRuns":{},"drained":{"at":5,"boot":1,"ids":[]}}"#,
            r#"{"stopped":["a"],"lastRuns":{},"drained":{"at":5,"boot":1,"session":"8F3A21C0","ids":["a"]}}"#,
        ] {
            std::fs::write(&path, doc).unwrap();
            Persist::read(&ctx).unwrap().write(&ctx).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), doc);
        }
        // A damaged file is an error, not "nothing is stopped".
        for doc in [&b""[..], br#"{"stopped":["a"#, b"\xff\0\0"] {
            std::fs::write(&path, doc).unwrap();
            assert!(Persist::read(&ctx).is_err(), "{doc:?}");
        }
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_drain_keeps_its_rows_when_it_runs_twice() {
        let mut r = Persist::default();
        r.drain(&ids(&["only"]), 1.0, &at(1.0));
        r.drain(&ids(&["only"]), 2.0, &at(1.0));
        assert_eq!(r.stop_of("only"), Some(StopBy::Drain), "a second drain does not mistake the drain's own stop for an owner's");
        r.free("only");
        assert!(r.drained_at().is_none());
    }

    #[test]
    fn the_lifeboat_kill_record_parses_fresh_armed_and_reads_a_dry_run_calm() {
        let now = 1_900_000_000_000.0;
        let doc = |ts: f64, mode: &str| json::parse(&format!(
            r#"{{"v":1,"mode":"{mode}","acting":true,"level":"act","updated_ms":{ts},"kills":[{{"pid":4321,"start":1899999000400000,"start_s":1899999000,"pgid":77,"ts":{ts},"signal":15,"level":"act","why":"policy","rule":"tier:emu"}}]}}"#
        )).unwrap();
        let nothing = KillRecord::default();
        let r = parse_kills(Some(&doc(now - 30_000.0, "armed")), now);
        assert!(r.acting && r.high);
        assert_eq!(r.kills, vec![RecordedKill { pid: 4321, pgid: 77, start_s: 1_899_999_000, ts: now - 30_000.0, why: "policy".into() }]);
        assert!(kills_armed(Some(&doc(now - 30_000.0, "armed")), now));
        // A dry run with no kills says nothing, whatever its level; one that lists kills (the last-resort tier's) gives
        // them, not acting. Stale, another mode, junk or no file says nothing.
        let empty = |mode: &str| json::parse(&format!(r#"{{"v":1,"mode":"{mode}","acting":false,"level":"act","updated_ms":{},"kills":[]}}"#, now - 1000.0)).unwrap();
        assert_eq!(parse_kills(Some(&empty("dry-run")), now), nothing);
        assert!(parse_kills(Some(&empty("armed")), now).high, "negative control: an armed file with no kills gives its level");
        let d = parse_kills(Some(&doc(now - 30_000.0, "dry-run")), now);
        assert!(!d.acting && d.kills.len() == 1 && d.high);
        assert!(!kills_armed(Some(&doc(now - 30_000.0, "dry-run")), now));
        // The rules in dry run with the last-resort tier armed: its kills can be listed, so the re-read runs.
        let lr = json::parse(&format!(r#"{{"v":1,"mode":"dry-run","last_resort":"armed","acting":false,"level":"normal","updated_ms":{},"kills":[]}}"#, now - 1000.0)).unwrap();
        assert!(kills_armed(Some(&lr), now));
        assert_eq!(parse_kills(Some(&doc(now - 4.0 * 60_000.0, "armed")), now), nothing, "stale");
        assert!(!kills_armed(Some(&doc(now - 4.0 * 60_000.0, "armed")), now));
        assert_eq!(parse_kills(Some(&doc(now - 30_000.0, "x")), now), nothing);
        assert_eq!(parse_kills(Some(&json::parse("[1]").unwrap()), now), nothing, "junk");
        assert_eq!(parse_kills(None, now), nothing);
    }

    #[test]
    fn lifeboat_lines_parse_armed_kills_only() {
        let line = |ev: &str, mode: &str, tier: &str, reason: &str| format!(
            r#"{{"ts":1797102061000,"mono":5,"ev":"{ev}","mode":"{mode}","tier":"{tier}","pid":20351,"start":1797102060905683,"uid":201,"path":"/usr/bin/perl","tree_footprint_mb":2048,"growth_mb_min":0,"avail_pct":3,"gate_avail_pct":3,"level_pct":37,"vm_avail_pct":3,"kernel_level":4,"swap_headroom":false,"free_mb":900,"reason":"{reason}"}}"#
        );
        let none = r#"{"ts":1797102061000,"mono":5,"ev":"heartbeat","mode":"armed","tier":null,"pid":null,"start":null,"uid":null,"path":null,"reason":"level ok"}"#;
        let text = [
            line("kill", "armed", "last-resort", "last-resort: any uid; kernel 4; SIGKILL sent"),
            line("term", "armed", "normal", "grower: level critical, avail 3 %"),
            line("would-kill", "dry-run", "last-resort", "last-resort: any uid"),
            line("kill", "dry-run", "normal", "runaway: x"),
            line("gone", "armed", "normal", "stopped 1"),
            none.into(),
            r#"{"ts":1,"ev":"kill","#.into(), // a cut line
        ]
        .join("\n");
        let k = parse_lifeboat(&text);
        assert_eq!(k.len(), 2, "{k:?}");
        assert_eq!(k[0], LifeboatKill { pid: 20351, start_us: 1_797_102_060_905_683, ts: 1_797_102_061_000.0, tier: "last-resort".into(), why: "last-resort".into(), kernel_level: 4 });
        assert_eq!((k[1].tier.as_str(), k[1].why.as_str()), ("normal", "grower"));
    }

    #[test]
    fn the_lifeboat_tail_reads_the_end_and_the_rotated_file() {
        let t = std::env::temp_dir().join(format!("bold-lb-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let ctx = Ctx { tree: "bold".into(), state: t.join(".state"), root: t.clone(), s6bin: "/nonexistent".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        let d = ctx.state.join("box-resources/lifeboat");
        assert_ne!(lifeboat_dir(&ctx), d, "without the test folder the real one is read");
        std::fs::create_dir_all(&d).unwrap();
        assert!(read_lifeboat(&ctx).is_none(), "no log: None (the old behaviour)");
        let l = |pid: i32| format!(r#"{{"ts":5,"ev":"kill","mode":"armed","tier":"normal","pid":{pid},"start":9,"kernel_level":2,"reason":"disposable: x"}}"#);
        std::fs::write(d.join("lifeboat.jsonl.1"), format!("{}\n", l(11))).unwrap();
        std::fs::write(d.join("lifeboat.jsonl"), format!("{}\n", l(22))).unwrap();
        let pids: Vec<i32> = read_lifeboat(&ctx).unwrap().iter().map(|k| k.pid).collect();
        assert_eq!(pids, [11, 22], "a short current file: the rotated one is read too");
        // A long file: only its end, from a whole line (the cut first line is dropped).
        std::fs::write(d.join("lifeboat.jsonl"), format!("{}\n{}\n{}\n", l(33), "x".repeat(LIFEBOAT_TAIL_BYTES as usize), l(44))).unwrap();
        let pids: Vec<i32> = read_lifeboat(&ctx).unwrap().iter().map(|k| k.pid).collect();
        assert_eq!(pids, [44], "only the end; the old line before the tail is not read");
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn a_bo_file_of_another_release_reads_and_writes_back_the_same() {
        let state = std::env::temp_dir().join(format!("bold-bo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let ctx = Ctx { tree: "bold".into(), state: state.clone(), root: "/r".into(), s6bin: "/b".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        std::fs::create_dir_all(ctx.files()).unwrap();
        let path = ctx.file("a", "bo");
        for doc in [
            r#"{"failures":[],"failed":false,"held":false,"heldBy":null,"why":"clean exit","notBefore":null,"lastExit":{"code":0,"signal":null,"at":1797249600000}}"#,
            r#"{"failures":[1797249600000],"failed":false,"held":false,"heldBy":null,"why":"exit 1; attempt 1 of 5","notBefore":1797249601000.5,"lastExit":{"code":1,"signal":null,"at":1797249600000}}"#,
            r#"{"failures":[1],"pauses":2,"failed":false,"held":false,"heldBy":null,"why":"it keeps failing; try 2 after a pause of 15 min","notBefore":9,"lastExit":{"code":1,"signal":null,"at":1}}"#,
            r#"{"failures":[1,2],"failed":true,"held":false,"heldBy":null,"why":"exit 78 (EX_CONFIG): config error, not retried","notBefore":null,"lastExit":null}"#,
            r#"{"failures":[],"failed":false,"held":true,"heldBy":"lifeboat","why":"w","notBefore":null,"lastExit":{"code":null,"signal":"SIGKILL","at":5}}"#,
            r#"{"failures":[],"failed":false,"held":true,"heldBy":null,"why":"w","notBefore":null,"lastExit":{"code":null,"signal":"SIGKILL","at":5}}"#,
        ] {
            std::fs::write(&path, doc).unwrap();
            Bo::read(&ctx, "a").write(&ctx, "a");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), doc);
        }
        // No release means to write both; the old code could, and it read such a row as failed.
        std::fs::write(&path, r#"{"failures":[],"failed":true,"held":true,"heldBy":"lifeboat","why":"w","notBefore":7,"lastExit":null}"#).unwrap();
        assert_eq!(Bo::read(&ctx, "a").policy, Policy::Failed);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn pid_record_parse() {
        assert_eq!(parse_pid_record("4321 1800000000123456\n"), Some((4321, 1_800_000_000_123_456)));
        assert_eq!(parse_pid_record("1 5"), None, "pid 1 is never a child");
        assert_eq!(parse_pid_record("garbage"), None);
    }

    #[test]
    fn a_start_record_names_its_pid_and_run() {
        let dir = std::env::temp_dir().join(format!("bold-started-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = Ctx { tree: "bold".into(), state: dir.join(".state"), root: dir.clone(), s6bin: "/nonexistent".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        std::fs::create_dir_all(ctx.files()).unwrap();
        let run = vec!["/x".to_string(), "serve".into()];
        write_started(&ctx, "a", 4321, 99, &run).unwrap();
        let t = std::fs::read_to_string(ctx.file("a", "started")).unwrap();
        let want = Started { run: bold_proto::sandbox::run_digest(&run), profile: None };
        assert_eq!(parse_started(&t, 4321, 99), Some(want));
        assert_eq!(parse_started(&t, 4322, 99), None, "another pid's record says nothing");
        assert_eq!(parse_started(&t, 4321, 100), None, "a reused pid (another start time) says nothing");
        // A sandboxed run: the profile's bytes as read at the start.
        let prof = dir.join("a.sb");
        std::fs::write(&prof, "(version 1)").unwrap();
        let params: Vec<(&str, String)> = bold_proto::sandbox::PARAMS.iter().map(|k| (*k, format!("/p/{k}"))).collect();
        let wrapped = bold_proto::sandbox::wrap(&bold_proto::sandbox::real_path(&prof.to_string_lossy()), &params, &run).unwrap();
        write_started(&ctx, "a", 4321, 99, &wrapped).unwrap();
        let t = std::fs::read_to_string(ctx.file("a", "started")).unwrap();
        assert_eq!(parse_started(&t, 4321, 99).and_then(|s| s.profile), Some(bold_proto::sandbox::file_digest(b"(version 1)")));
        // The live read: this process, with its real start time.
        let me = std::process::id() as i32;
        write_started(&ctx, "a", me, crate::sys::start_time_us(me).unwrap(), &run).unwrap();
        assert!(started_record(&ctx, "a", me).is_some());
        write_started(&ctx, "a", me, 1, &run).unwrap();
        assert_eq!(started_record(&ctx, "a", me), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A full disk: the write fails. A record that lets the row run removes the old one; any other leaves it.
    #[test]
    fn a_cleared_record_that_cannot_be_saved_does_not_leave_the_old_one() {
        let state = std::env::temp_dir().join(format!("bold-bo-full-{}", std::process::id()));
        let ctx = crate::ctx::Ctx { tree: "bold".into(), state: state.clone(), root: "/r".into(), s6bin: "/b".into(), exe: "/x/bold".into(), registry_json: None, namespace: "co.boldos".into(), svc_uid: None };
        let failed = Bo { policy: Policy::Failed, ..Bo::default() };
        failed.write(&ctx, "a");
        // The temp file's name is taken by a folder, so no write of the record works.
        std::fs::create_dir_all(ctx.file("a", "bo").with_extension(format!("tmp{}", std::process::id()))).unwrap();
        Bo { policy: Policy::Backoff { until: 9.0 }, ..Bo::default() }.write(&ctx, "a");
        assert_eq!(Bo::read(&ctx, "a").policy, Policy::Failed);
        Bo::default().write(&ctx, "a");
        assert_eq!(Bo::read(&ctx, "a").policy, Policy::Ok);
        let _ = std::fs::remove_dir_all(&state);
    }
}
