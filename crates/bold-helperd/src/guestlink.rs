//! The host side of the guest link (`docs/parts/vm.md`, "The guest link"; design: `docs/plans/2026-12-18-guest-lifeboat.md`,
//! section 4). Every 10 s, for each busy VM slot whose holder is a live process, helperd sends the guest one `HostHint`
//! through the runner's vsock socket (the holder file's `link`), reads one `GuestReport`, and writes `guests.json` in
//! the lifeboat's state folder. The lifeboat reads that file (`docs/parts/lifeboat.md`, "Guests"); `boldos vm` shows it.
//!
//! The holder file belongs to `_boldsvc`, so its words are not trusted. Before helperd connects it checks (`holder_ok`,
//! `check_socket`): the slot is locked (a live `vm run` holds it), the holder pid is alive, owned by the uid the file
//! says, not root, and started no later than the file says; the socket path is absolute and short; every directory above
//! it is not group or world writable (unless sticky); its own folder belongs to root or to the holder; the last part is a
//! socket (`lstat`, no follow), owned by the holder. A refused link is logged once and the guest gets `report: null`.
//!
//! What the host tells the guest (`host_view`, pure):
//! - `host_level` follows the swarm rule's host trigger at the lifeboat's last window (`status.json` `swarm_trigger`):
//!   `hot` is `overloaded`, `busy` is `busy`, `calm` is `calm`. The word is null before the first window and when the
//!   swarm rule is off: that reads as `calm`. The host lifeboat's guest rule reads the same trigger.
//! - `host_mem`: the lifeboat's memory level: `normal`, `act` is `warn`, `critical`.
//! - No `status.json`, or one older than 90 s: `calm` and `normal`. That is the neutral value (the guest then acts as it
//!   always did), and the hint still carries the request and fetches the report.
//!
//! The state (`<state>/guestlink.json`, root, 0600): per slot, the last `seq` sent and the clean shutdown that was asked
//! for. `seq` never goes down, also across holders and restarts of helperd.

use crate::Config;
use bold_guestlink::link;
use bold_lifeboat_contract::guests as gfile;
use bold_proto::guestlink::{
    AckResult, GuestReport, HostHint, HostLevel, HostMem, Priority, Request, REPORT_MAX,
};
use bold_proto::json::{self, n, obj, s, Value};
use bold_proto::{logeln, vm};
use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// How often the poller runs.
pub const EVERY: Duration = Duration::from_secs(10);
/// A shutdown that no guest answered is dropped after this many seconds (the hint would be stale by then).
pub const SHUTDOWN_WAIT_S: u64 = 60;
/// `status.json` older than this is no information (the lifeboat's own limit, `lifeboat::STATUS_STALE_MS`).
const STATUS_STALE_MS: i64 = 90_000;
/// The longest the poller waits for one guest: the connect, then 2 s to write and 2 s to read, and a margin.
const GUEST_WAIT: Duration = Duration::from_secs(6);
const STATE_FILE: &str = "guestlink.json";
const HOLDER_MAX: u64 = 4096;

/// The lifeboat's view of the host, as `host_view` needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostFacts<'a> {
    /// `status.json` `level`: `normal`, `act` or `critical`; None: no fresh status.
    pub level: Option<&'a str>,
    /// `status.json` `swarm_trigger`: `hot`, `busy` or `calm`; None: no window yet, the rule is off, or no fresh status.
    pub swarm: Option<&'a str>,
}

/// The two host words of a hint. Pure; the mapping is in the module doc.
pub fn host_view(f: HostFacts) -> (HostLevel, HostMem) {
    let mem = match f.level {
        Some("critical") => HostMem::Critical,
        Some("act") => HostMem::Warn,
        _ => HostMem::Normal,
    };
    let level = match f.swarm {
        Some("hot") => HostLevel::Overloaded,
        Some("busy") => HostLevel::Busy,
        _ => HostLevel::Calm,
    };
    (level, mem)
}

/// The facts from `status.json`: (level, swarm trigger). Anything unreadable or stale reads as no information.
fn host_facts(cfg: &Config, now_ms: i64) -> (Option<String>, Option<String>) {
    let st = crate::lifeboat::read_status(cfg).filter(|v| {
        v.num_of("last_poll_ms")
            .is_some_and(|t| (now_ms - t as i64).abs() <= STATUS_STALE_MS)
    });
    let Some(st) = st else {
        return (None, None);
    };
    (st.str_of("level"), st.str_of("swarm_trigger"))
}

/// One busy slot whose holder is a live process of the right user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub n: u32,
    pub slot: String,
    pub pid: u32,
    pub uid: u32,
    pub start_us: u64,
    pub app: Option<String>,
    pub link: Option<String>,
}

/// Is the holder file's claim true? `live`: the process table's answer for the pid (start time in microseconds and
/// effective uid), None when the pid is gone. Pure.
pub fn holder_ok(uid: u32, since_s: u64, live: Option<(u64, u32)>) -> Result<u64, String> {
    let Some((start_us, euid)) = live else {
        return Err("the holder pid is not alive".into());
    };
    if euid != uid {
        return Err(format!(
            "the holder pid runs as uid {euid}, the file says {uid}"
        ));
    }
    if euid == 0 {
        return Err("the holder runs as root".into());
    }
    // A pid that started after the file says it took the slot is a reused pid. One second of slack for rounding.
    if start_us / 1_000_000 > since_s.saturating_add(1) {
        return Err("the holder pid started after the slot was taken (a reused pid)".into());
    }
    Ok(start_us)
}

/// The path helperd may connect to, or why not. `holder_uid`: the uid of the live holder process. Reads the file
/// system: `lstat` on the socket itself (no follow) and on each directory above it.
pub fn check_socket(link: &str, holder_uid: u32) -> Result<PathBuf, String> {
    let p = Path::new(link);
    if !p.is_absolute() || link.chars().any(char::is_control) {
        return Err("the link is not an absolute plain path".into());
    }
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
        return Err("the link has no folder or no name".into());
    };
    // Every folder above the socket, with links resolved once. After this the path has no link in it.
    let dir = fs::canonicalize(dir).map_err(|e| format!("the link's folder: {e}"))?;
    let full = dir.join(name);
    if full.as_os_str().len() > 103 {
        return Err("the link's real path is over 103 bytes".into());
    }
    for d in dir.ancestors() {
        let m = fs::symlink_metadata(d).map_err(|e| format!("{}: {e}", d.display()))?;
        if !m.is_dir() {
            return Err(format!("{} is not a folder", d.display()));
        }
        let mode = m.mode();
        if mode & 0o022 != 0 && mode & 0o1000 == 0 {
            return Err(format!(
                "{} is group or world writable (mode {:o})",
                d.display(),
                mode & 0o7777
            ));
        }
        // The socket's own folder is where the holder's runner made it: root's or the holder's.
        if d == dir && m.uid() != 0 && m.uid() != holder_uid {
            return Err(format!(
                "{} belongs to uid {}, not the holder or root",
                d.display(),
                m.uid()
            ));
        }
    }
    let m = fs::symlink_metadata(&full).map_err(|e| format!("{}: {e}", full.display()))?;
    if !m.file_type().is_socket() {
        return Err(format!("{} is not a socket", full.display()));
    }
    if m.uid() != holder_uid {
        return Err(format!(
            "{} belongs to uid {}, not the holder's {holder_uid}",
            full.display(),
            m.uid()
        ));
    }
    Ok(full)
}

/// The busy slots whose holder is real. A slot that is busy but whose holder is refused is listed in the second
/// value, with the reason (logged by the caller).
pub fn read_holders(cfg: &Config) -> (Vec<Holder>, Vec<(String, String)>) {
    let dir = crate::admit::slot_dir(cfg);
    let mut ok = Vec::new();
    let mut refused = Vec::new();
    let Some(owner) = crate::safe_read::svc_owner(cfg) else {
        return (ok, refused);
    };
    for k in 1..=vm::MAX_VM_SLOTS {
        let Some(slot) = vm::slot_file(k) else {
            continue;
        };
        let path = dir.join(&slot);
        // Busy: another process holds the lock. The shared lock is let go at once, with the file.
        let busy = match File::open(&path) {
            Ok(f) => matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)),
            Err(_) => false,
        };
        if !busy {
            continue;
        }
        let Ok((text, _)) = crate::safe_read::read_to_string(&path, owner, HOLDER_MAX) else {
            refused.push((slot, "the holder file is not safe to read".into()));
            continue;
        };
        // A half-written file (the holder writes it after it takes the lock) parses to nothing: next cycle.
        let Ok(v) = json::parse(text.trim()) else {
            continue;
        };
        let num = |key: &str| v.num_of(key).filter(|x| *x >= 0.0 && x.fract() == 0.0);
        let (Some(pid), Some(uid), Some(since)) = (num("pid"), num("uid"), num("since")) else {
            refused.push((slot, "the holder file lacks pid, uid or since".into()));
            continue;
        };
        let (pid, uid, since) = (pid as u32, uid as u32, since as u64);
        let live = bold_sys::identity(i32::try_from(pid).unwrap_or(0));
        match holder_ok(uid, since, live) {
            Ok(start_us) => {
                let name = |key: &str| {
                    v.str_of(key).filter(|t| {
                        !t.is_empty()
                            && t.len() <= 64
                            && t.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    })
                };
                ok.push(Holder {
                    n: k,
                    slot,
                    pid,
                    uid,
                    start_us,
                    app: name("app"),
                    link: v.str_of("link"),
                });
            }
            Err(why) => refused.push((slot, why)),
        }
    }
    (ok, refused)
}

// ── state ──────────────────────────────────────────────────────────────────────────────────────

/// One guest's clean shutdown, as asked for and answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub pid: u32,
    pub ts: u64,
    pub state: gfile::Shutdown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotState {
    pub seq: u64,
    pub ask: Option<Ask>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub slots: HashMap<String, SlotState>,
}

fn state_path(cfg: &Config) -> PathBuf {
    cfg.state.join(STATE_FILE)
}

fn state_from(v: &Value) -> State {
    let mut st = State::default();
    let Some(slots) = v.field("slots").and_then(Value::as_obj) else {
        return st;
    };
    for (name, e) in slots {
        if !name.starts_with("vm-") {
            continue;
        }
        let ask = e.field("ask").and_then(|a| {
            Some(Ask {
                pid: a.num_of("pid")? as u32,
                ts: a.num_of("ts")? as u64,
                state: gfile::Shutdown::parse(&a.str_of("state")?)?,
            })
        });
        st.slots.insert(
            name.clone(),
            SlotState {
                seq: e.num_of("seq").map_or(0, |x| x as u64),
                ask,
            },
        );
    }
    st
}

fn state_to(st: &State) -> Value {
    let mut names: Vec<&String> = st.slots.keys().collect();
    names.sort();
    let slots = names
        .into_iter()
        .map(|k| {
            let e = &st.slots[k];
            let ask = e.ask.as_ref().map_or(Value::Null, |a| {
                obj(vec![
                    ("pid", n(f64::from(a.pid))),
                    ("ts", n(a.ts as f64)),
                    ("state", s(a.state.name())),
                ])
            });
            (
                k.as_str(),
                obj(vec![("seq", n(e.seq as f64)), ("ask", ask)]),
            )
        })
        .collect();
    obj(vec![("v", n(1.0)), ("slots", obj(slots))])
}

/// Serialises the read-modify-write of the state file between the poller and the `vm.shutdown` verb.
static STATE_LOCK: Mutex<()> = Mutex::new(());

fn load_state(cfg: &Config) -> State {
    crate::store::read_json(&state_path(cfg)).map_or_else(State::default, |v| state_from(&v))
}

fn save_state(cfg: &Config, st: &State) -> Result<(), String> {
    crate::store::write_json(&state_path(cfg), &state_to(st), 0o600)
        .map_err(|e| format!("cannot write {}: {e}", state_path(cfg).display()))
}

/// `vm.shutdown <slot>`: ask for a clean shutdown of the guest that slot `k` holds. It goes in the guest's next hint.
/// Needs a verified holder with a link: nothing else can carry the request.
pub fn request_shutdown(cfg: &Config, k: u32, now_s: u64) -> Result<Holder, String> {
    let Some(slot) = vm::slot_file(k) else {
        return Err(format!("there is no VM slot {k}"));
    };
    let (holders, refused) = read_holders(cfg);
    let Some(h) = holders.into_iter().find(|h| h.n == k) else {
        let why = refused
            .iter()
            .find(|(sl, _)| *sl == slot)
            .map_or("no VM runs in it".to_string(), |(_, w)| w.clone());
        return Err(format!("{slot} has no verified holder: {why}"));
    };
    if h.link.is_none() {
        return Err(format!(
            "{slot} has no link: the VM was not started with `boldos vm run --link SOCKET`"
        ));
    }
    let _g = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = load_state(cfg);
    st.slots.entry(slot).or_default().ask = Some(Ask {
        pid: h.pid,
        ts: now_s,
        state: gfile::Shutdown::Pending,
    });
    save_state(cfg, &st)?;
    Ok(h)
}

// ── the cycle ──────────────────────────────────────────────────────────────────────────────────

fn priority_of(cfg: &Config, app: Option<&str>) -> Priority {
    let p = app
        .and_then(|a| crate::appfiles::receipt(cfg, a))
        .and_then(|r| r.field("package").and_then(|p| p.str_of("priority")));
    match p.as_deref() {
        Some("background") => Priority::Background,
        Some("critical") => Priority::Critical,
        _ => Priority::Normal,
    }
}

/// One exchange with a deadline for the whole of it, connect included. The work runs on its own thread: a connect has
/// no timer of its own. `stuck` is the slot's flag: a thread that does not come back keeps it set, so the slot is
/// skipped and threads do not pile up.
fn exchange(
    stuck: &Arc<AtomicBool>,
    sock: PathBuf,
    line: String,
) -> Result<Option<String>, String> {
    if stuck.swap(true, Ordering::SeqCst) {
        return Err("the last exchange with this guest has not come back".into());
    }
    let (tx, rx) = mpsc::channel();
    let flag = stuck.clone();
    let spawned = std::thread::Builder::new()
        .name("helperd-guest".into())
        .spawn(move || {
            let r = link::exchange(&sock, &line, REPORT_MAX);
            flag.store(false, Ordering::SeqCst);
            let _ = tx.send(r);
        });
    if spawned.is_err() {
        stuck.store(false, Ordering::SeqCst);
        return Err("no thread for the exchange".into());
    }
    rx.recv_timeout(GUEST_WAIT)
        .unwrap_or_else(|_| Err("no answer in time".into()))
}

/// What the poller remembers between cycles: the last line it logged for each slot, so a steady refusal is one line.
#[derive(Default)]
pub struct Memory {
    said: HashMap<String, String>,
    /// Per slot: an exchange is still running on its thread.
    stuck: [Arc<AtomicBool>; vm::MAX_VM_SLOTS as usize],
}

impl Memory {
    fn say(&mut self, slot: &str, text: String) {
        if self.said.get(slot) != Some(&text) {
            logeln!("bold-helperd: guest link {slot}: {text}");
            self.said.insert(slot.to_string(), text);
        }
    }
    fn clear(&mut self, slot: &str) {
        self.said.remove(slot);
    }
}

/// The text of `guests.json` for these results. Pure.
pub fn file_text(now_s: u64, guests: Vec<gfile::Guest>) -> String {
    gfile::render(&gfile::Guests { ts: now_s, guests })
}

fn guests_path(cfg: &Config) -> PathBuf {
    crate::lifeboat::dir(cfg).join(gfile::FILE)
}

/// One cycle. With no busy slot, `guests.json` is removed: an absent file is the lifeboat's "no information", the same
/// as before the link existed, and an idle Mac keeps no file that could age.
pub fn poll_once(cfg: &Config, now_s: u64, mem: &mut Memory) {
    let (holders, refused) = read_holders(cfg);
    for (slot, why) in &refused {
        mem.say(slot, format!("holder refused: {why}"));
    }
    let path = guests_path(cfg);
    if holders.is_empty() {
        let _ = fs::remove_file(&path);
        return;
    }
    let (level, swarm) = host_facts(cfg, (now_s as i64).saturating_mul(1000));
    let (host_level, host_mem) = host_view(HostFacts {
        level: level.as_deref(),
        swarm: swarm.as_deref(),
    });
    // The seq of this cycle is saved before anything is sent, so it never goes back.
    let _g = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = load_state(cfg);
    let live: Vec<&str> = holders.iter().map(|h| h.slot.as_str()).collect();
    for e in &mut st.slots {
        if !live.contains(&e.0.as_str()) {
            e.1.ask = None;
        }
    }
    let mut sent: Vec<(u64, Option<Request>)> = Vec::new();
    // The lock is let go before any exchange: a verb must not wait for a slow guest.
    for h in &holders {
        let e = st.slots.entry(h.slot.clone()).or_default();
        // A shutdown asked for another holder, or too long ago, is dropped.
        if let Some(a) = &e.ask {
            let old =
                a.state == gfile::Shutdown::Pending && now_s.saturating_sub(a.ts) > SHUTDOWN_WAIT_S;
            if a.pid != h.pid || old {
                e.ask = None;
            }
        }
        e.seq = e.seq.saturating_add(1);
        let asking = e
            .ask
            .as_ref()
            .is_some_and(|a| a.state == gfile::Shutdown::Pending);
        sent.push((e.seq, asking.then_some(Request::Shutdown)));
    }
    if let Err(e) = save_state(cfg, &st) {
        logeln!("bold-helperd: guest link: {e}");
        // A seq that cannot be kept is a seq that may repeat: send nothing this cycle.
        return;
    }
    drop(_g);
    let mut acks: Vec<(String, u32, gfile::Shutdown)> = Vec::new();
    let mut out = Vec::new();
    for (h, (seq, ask)) in holders.iter().zip(sent) {
        let priority = priority_of(cfg, h.app.as_deref());
        let mut report = None;
        if let Some(link_path) = &h.link {
            let hint = HostHint {
                seq,
                ts: now_s,
                host_level,
                host_mem,
                priority,
                request: ask.unwrap_or(Request::None),
            };
            match check_socket(link_path, h.uid).and_then(|sock| {
                let flag =
                    h.n.checked_sub(1)
                        .and_then(|i| mem.stuck.get(i as usize))
                        .cloned()
                        .ok_or_else(|| "no such slot".to_string());
                flag.and_then(|f| exchange(&f, sock, hint.render()))
                    .and_then(|a| a.ok_or_else(|| "the guest sent no report".to_string()))
            }) {
                Ok(text) => match GuestReport::parse(&text) {
                    Ok(r) if r.seq == seq => {
                        mem.clear(&h.slot);
                        if ask.is_some() {
                            if let Some(ack) = r
                                .ack
                                .as_ref()
                                .filter(|a| a.seq == seq && a.request == Request::Shutdown)
                            {
                                let res = match ack.result {
                                    AckResult::Started => Some(gfile::Shutdown::Started),
                                    AckResult::Refused => Some(gfile::Shutdown::Refused),
                                    AckResult::None => None,
                                };
                                if let Some(res) = res {
                                    acks.push((h.slot.clone(), h.pid, res));
                                }
                            }
                        }
                        // The time is the host's own: a guest clock that is wrong would make a good report stale.
                        report = Some(gfile::Report {
                            guest_level: r.guest_level,
                            still_hot: r.still_hot,
                            ts: now_s,
                        });
                    }
                    Ok(r) => mem.say(
                        &h.slot,
                        format!("the report answers seq {}, not {seq}", r.seq),
                    ),
                    Err(e) => mem.say(&h.slot, format!("the report is refused: {e}")),
                },
                Err(why) => mem.say(&h.slot, format!("no report: {why}")),
            }
        }
        out.push(gfile::Guest {
            slot: h.slot.clone(),
            app: h.app.clone(),
            priority,
            holder_pid: h.pid,
            holder_start: h.start_us,
            report,
            shutdown: None,
        });
    }
    // The answers go into the state as it is now (a verb may have changed it meanwhile), and the file shows it.
    {
        let _g = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = load_state(cfg);
        for (slot, pid, res) in acks {
            if let Some(a) = st
                .slots
                .get_mut(&slot)
                .and_then(|e| e.ask.as_mut())
                .filter(|a| a.pid == pid && a.state == gfile::Shutdown::Pending)
            {
                a.state = res;
            }
        }
        for g in &mut out {
            g.shutdown = st
                .slots
                .get(&g.slot)
                .and_then(|e| e.ask.as_ref())
                .filter(|a| a.pid == g.holder_pid)
                .map(|a| a.state);
        }
        if let Err(e) = save_state(cfg, &st) {
            logeln!("bold-helperd: guest link: {e}");
        }
    }
    if let Err(e) = crate::lifeboat::write_atomic(cfg, &path, &file_text(now_s, out)) {
        logeln!("bold-helperd: guests.json not written: {e}");
    }
}

/// Start the poller thread. Err when no thread can be had: the caller reports it, and the lifeboat then reads no file.
pub fn start(cfg: Arc<crate::Ctx>, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("helperd-guestlink".into())
        .spawn(move || {
            let mut mem = Memory::default();
            while !stop.load(Ordering::SeqCst) {
                poll_once(&cfg.cfg, bold_proto::time::now_ms() as u64 / 1000, &mut mem);
                let until = std::time::Instant::now() + EVERY;
                while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        })
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    fn facts<'a>(level: Option<&'a str>, swarm: Option<&'a str>) -> HostFacts<'a> {
        HostFacts { level, swarm }
    }

    #[test]
    fn the_host_level_follows_the_swarm_trigger_and_the_memory_the_level() {
        use HostLevel::*;
        use HostMem as M;
        let cases = [
            (facts(Some("normal"), Some("calm")), (Calm, M::Normal)),
            (facts(Some("normal"), Some("busy")), (Busy, M::Normal)),
            (facts(Some("normal"), Some("hot")), (Overloaded, M::Normal)),
            (facts(Some("act"), Some("calm")), (Calm, M::Warn)),
            (facts(Some("act"), Some("hot")), (Overloaded, M::Warn)),
            (facts(Some("critical"), Some("busy")), (Busy, M::Critical)),
            // The rule is off or no window yet (null): calm. The memory word still follows the level.
            (facts(Some("critical"), None), (Calm, M::Critical)),
            (facts(Some("normal"), None), (Calm, M::Normal)),
            // No fresh status (stale): the neutral hint.
            (facts(None, None), (Calm, M::Normal)),
            // Words the table does not know: neutral.
            (facts(Some("weird"), Some("weird")), (Calm, M::Normal)),
        ];
        for (f, want) in cases {
            assert_eq!(host_view(f), want, "{f:?}");
        }
    }

    #[test]
    fn a_holder_must_be_alive_the_right_user_not_root_and_not_a_reused_pid() {
        let t = 1_766_000_000u64;
        let started = (t - 50) * 1_000_000;
        assert_eq!(holder_ok(501, t, Some((started, 501))), Ok(started));
        assert!(holder_ok(501, t, None).is_err(), "gone");
        assert!(
            holder_ok(501, t, Some((started, 502))).is_err(),
            "other uid"
        );
        assert!(holder_ok(0, t, Some((started, 0))).is_err(), "root");
        assert!(
            holder_ok(501, t, Some(((t + 5) * 1_000_000, 501))).is_err(),
            "started after the slot was taken"
        );
        assert!(
            holder_ok(501, t, Some(((t + 1) * 1_000_000, 501))).is_ok(),
            "one second of slack"
        );
    }

    fn tmp(name: &str) -> PathBuf {
        let d = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("hd-gl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        d
    }

    #[test]
    fn a_socket_is_accepted_only_when_the_path_and_its_owner_are_safe() {
        let me = bold_sys::euid();
        let d = tmp("sock");
        let sock = d.join("vsock-7484.sock");
        let _l = UnixListener::bind(&sock).unwrap();
        let ok = check_socket(sock.to_str().unwrap(), me).unwrap();
        assert_eq!(ok, sock);
        // Another owner than the holder.
        assert!(check_socket(sock.to_str().unwrap(), me + 1)
            .unwrap_err()
            .contains("belongs to uid"));
        // A folder that others can write to, with no sticky bit.
        fs::set_permissions(&d, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(check_socket(sock.to_str().unwrap(), me)
            .unwrap_err()
            .contains("writable"));
        // The same with the sticky bit is allowed (as /tmp is).
        fs::set_permissions(&d, fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(check_socket(sock.to_str().unwrap(), me).is_ok());
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        // A regular file is not a socket.
        let file = d.join("plain");
        fs::write(&file, "x").unwrap();
        assert!(check_socket(file.to_str().unwrap(), me)
            .unwrap_err()
            .contains("not a socket"));
        // A symlink in the last place is not followed: lstat shows a link, not a socket.
        let link = d.join("linked.sock");
        std::os::unix::fs::symlink(&sock, &link).unwrap();
        assert!(check_socket(link.to_str().unwrap(), me)
            .unwrap_err()
            .contains("not a socket"));
        // Relative, empty and missing paths.
        assert!(check_socket("rel.sock", me).is_err());
        assert!(check_socket("/", me).is_err());
        assert!(check_socket(d.join("none.sock").to_str().unwrap(), me).is_err());
        // A folder that is a link is resolved first, so the check runs on the real folder.
        let alias = tmp("alias");
        std::os::unix::fs::symlink(&d, alias.join("dir")).unwrap();
        let via = alias.join("dir").join("vsock-7484.sock");
        assert_eq!(check_socket(via.to_str().unwrap(), me).unwrap(), sock);
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&alias);
    }

    #[test]
    fn the_state_round_trips_and_ignores_what_it_does_not_know() {
        let mut st = State::default();
        st.slots.insert(
            "vm-2".into(),
            SlotState {
                seq: 41,
                ask: Some(Ask {
                    pid: 812,
                    ts: 1_766_000_000,
                    state: gfile::Shutdown::Started,
                }),
            },
        );
        st.slots
            .insert("vm-1".into(), SlotState { seq: 3, ask: None });
        assert_eq!(state_from(&state_to(&st)), st);
        let junk = json::parse(r#"{"slots":{"x":{"seq":9},"vm-1":{"seq":"no","ask":{"pid":1}}}}"#)
            .unwrap();
        let got = state_from(&junk);
        assert_eq!(got.slots.len(), 1);
        assert_eq!(got.slots["vm-1"], SlotState::default());
    }

    #[test]
    fn the_file_text_parses_back_with_the_lifeboats_reader() {
        let g = gfile::Guest {
            slot: "vm-1".into(),
            app: None,
            priority: Priority::Normal,
            holder_pid: 7,
            holder_start: 9,
            report: None,
            shutdown: Some(gfile::Shutdown::Pending),
        };
        let back = gfile::parse(&file_text(100, vec![g.clone()])).unwrap();
        assert_eq!(back.guests, vec![g]);
    }
}
