//! `boldos vm` (`docs/parts/vm.md`): the two macOS guest slots. `vm run` takes one, then becomes the command; `vm`
//! lists them. A local command: it runs as the caller, never root, and never asks helperd.
//!
//! A VM slot works as a `boldos slot` does (`admit.rs`): a `flock(2)` on `vm-1` or `vm-2` in the slot directory, a
//! descriptor the command inherits (`BOLD_VM_SLOT=<slot>:<fd>`), and an `exec`, so the command's exit code is the
//! exit code and the kernel frees the slot when the VM process exits. The rules (reservations, guests that hold no
//! slot) are `bold_proto::vm`. After `--timeout` (default 10 m) nothing ran and the exit code is 75, "no VM slot".
//!
//! Free slots are read with a shared lock that is let go at once, so two callers that look at the same time do not
//! see each other as holders. Only a held slot has the exclusive lock.
//!
//! Two options belong to the guest lifeboat (`docs/plans/2026-12-18-guest-lifeboat.md`, section 3). `--link <socket>`
//! records the path of the runner's vsock socket in the holder file, so helperd can talk to the guest (it never
//! records an argument). `--mem-mb N` waits like a busy slot while `room`'s readings say N MB does not fit
//! (`admit::memory_gate`). `vm` shows the link and the guest's last report (`guests.json`, when the lifeboat's state
//! folder holds a fresh one), and the answer to `boldos vm shutdown <slot>` (a helperd verb, `vm.shutdown`, Tier 2).

use crate::admit::memory_gate;
use crate::child;
use crate::helper::Helper;
use crate::slot_file;
use crate::vm_engines;
use bold_lifeboat_contract::guests as guests_file;
use bold_proto::guestlink::stale;
use bold_proto::json::{self, arr, n, obj, s, Value};
use bold_proto::time::now_s;
use bold_proto::vm::{self, Reserve};
use bold_proto::vmengine::{self, Engine};
use bold_proto::ExitCode;
use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The default wait before giving up.
pub const DEFAULT_TIMEOUT_S: u64 = 600;
/// Seconds between looks while waiting.
const POLL_S: u64 = 3;
/// The supervisor sets this to the row id for each row it runs.
const SUP_ID_ENV: &str = "BOLD_SUP_ID";
/// Test hook: the number of running guests, in place of the process list.
const TEST_GUESTS_ENV: &str = "BOLD_TEST_VM_GUESTS";
/// Test hook: the `guests.json` to read (its owner is then the caller), in place of the lifeboat's.
const TEST_GUESTS_FILE_ENV: &str = "BOLD_TEST_GUESTS_FILE";
/// The longest socket path a macOS `sockaddr_un` holds (`sun_path` is 104 bytes with the NUL).
pub const LINK_MAX: usize = 103;
/// `--mem-mb` takes at most this (1 TiB).
pub const MEM_MB_MAX: u64 = 1 << 20;

/// The reservations. No file: none. A bad file: none, and the reason (the slots still work, in order of asking).
fn read_reserve(dir: &Path) -> (Reserve, Option<String>) {
    match std::fs::read_to_string(dir.join(vm::RESERVE_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Reserve::default(), None),
        Err(e) => (
            Reserve::default(),
            Some(format!("cannot read {}: {e}", vm::RESERVE_FILE)),
        ),
        Ok(t) => match vm::parse_reserve(&t) {
            Ok(r) => (r, None),
            Err(e) => (Reserve::default(), Some(e)),
        },
    }
}

/// The guests running on this Mac. None when the processes cannot be listed.
struct Running {
    /// Every guest of Virtualization.framework.
    all: Option<u32>,
    /// Those that count toward Apple's limit: `all` less the caller's Linux guests.
    macos: Option<u32>,
    engines: Vec<Engine>,
}

/// One look at the processes, for both the guests and the engines: two looks could disagree while a VM starts.
/// `every` also finds the engines when none of the caller's guests can be one (`vm run` asks every 3 s).
fn running(every: bool) -> Running {
    let procs = vm_engines::procs();
    let (all, own) = match &procs {
        Some(p) => {
            let (a, o) = vm_engines::guests(p);
            (Some(a), o)
        }
        None => (None, 0),
    };
    let all = match std::env::var_os(TEST_GUESTS_ENV) {
        Some(v) => v.to_str().and_then(|v| v.parse().ok()),
        None => all,
    };
    let engines = if every || own > 0 {
        vm_engines::find(procs.as_deref().unwrap_or_default())
    } else {
        vec![]
    };
    Running {
        all,
        macos: all.map(|a| vmengine::macos_guests(a, own, &engines)),
        engines,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Free,
    Busy,
    /// No slot file (helperd has not made it), or it cannot be locked.
    Missing,
}

/// Look at slot `n` without holding it: a shared lock, let go when the file closes.
fn probe(dir: &Path, n: u32) -> (State, Option<File>) {
    let Some(name) = vm::slot_file(n) else {
        return (State::Missing, None);
    };
    let Ok(f) = File::open(dir.join(name)) else {
        return (State::Missing, None);
    };
    let st = match f.try_lock_shared() {
        Ok(()) => State::Free,
        Err(TryLockError::WouldBlock) => State::Busy,
        Err(TryLockError::Error(_)) => State::Missing,
    };
    (st, Some(f))
}

/// The app a run is for: `--app`, else the supervisor row's app (`BOLD_SUP_ID` up to its first `-`), else none.
fn app_for(flag: Option<String>) -> Option<String> {
    flag.or_else(|| {
        std::env::var(SUP_ID_ENV)
            .ok()
            .and_then(|r| vm::app_of_row(&r))
    })
}

struct Opts {
    json: bool,
    app: Option<String>,
    timeout: u64,
    link: Option<String>,
    mem_mb: Option<u64>,
    cmd: Vec<String>,
}

const USAGE: &str = "usage: boldos vm run [--app ID] [--timeout 10m] [--link SOCKET] [--mem-mb N] -- CMD... | boldos vm [--json] | boldos vm check";

/// A link is one absolute socket path: no arguments, no relative part, no control character, short enough for a
/// `sockaddr_un`. The path is only recorded: `vm run` never opens it.
pub fn link_ok(v: &str) -> Result<(), String> {
    if !v.starts_with('/') {
        return Err("--link takes an absolute socket path".into());
    }
    if v.len() > LINK_MAX {
        return Err(format!(
            "--link path is {} bytes; a socket path holds at most {LINK_MAX}",
            v.len()
        ));
    }
    if v.chars().any(char::is_control) {
        return Err("--link path holds a control character".into());
    }
    if v.split('/')
        .skip(1)
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err("--link path must be plain: no '.', '..' or empty part".into());
    }
    Ok(())
}

fn parse(words: &[String], run: bool) -> Result<Opts, String> {
    let mut o = Opts {
        json: false,
        app: None,
        timeout: DEFAULT_TIMEOUT_S,
        link: None,
        mem_mb: None,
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
            "--" if run => {
                o.cmd = words[i + 1..].to_vec();
                break;
            }
            "--json" if !run => o.json = true,
            "--app" if run => {
                let v = val()?;
                if !bold_proto::ident::id_ok(&v) {
                    return Err(format!("--app takes an app id, not '{v}'"));
                }
                o.app = Some(v);
                i += 1;
            }
            "--timeout" if run => {
                let v = val()?;
                let t = crate::parse_duration(&v)
                    .filter(|t| *t >= 1)
                    .ok_or("--timeout takes 30s, 10m, 6h or 2d")?;
                o.timeout = u64::try_from(t).unwrap_or(DEFAULT_TIMEOUT_S);
                i += 1;
            }
            "--link" if run => {
                let v = val()?;
                link_ok(&v)?;
                o.link = Some(v);
                i += 1;
            }
            "--mem-mb" if run => {
                let v = val()?;
                let mb: u64 = v
                    .parse()
                    .ok()
                    .filter(|m| (1..=MEM_MB_MAX).contains(m))
                    .ok_or(format!("--mem-mb takes whole MB, 1 to {MEM_MB_MAX}"))?;
                o.mem_mb = Some(mb);
                i += 1;
            }
            _ => return Err(format!("unknown option {w}; {USAGE}")),
        }
        i += 1;
    }
    Ok(o)
}

/// `boldos vm ...` (the words after `vm`).
pub fn cmd(words: &[String], helper: &dyn Helper, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if words.len() == 1 && words[0] == "check" {
        return vm_engines::check(out);
    }
    let run = words.first().map(String::as_str) == Some("run");
    let o = match parse(if run { &words[1..] } else { words }, run) {
        Ok(o) => o,
        Err(m) => {
            let _ = writeln!(err, "boldos: {m}");
            return ExitCode::Usage.code();
        }
    };
    let dir = slot_file::dir();
    if !run {
        return status(&dir, o.json, out);
    }
    if o.cmd.is_empty() {
        let _ = writeln!(
            err,
            "boldos: give a command after --: boldos vm run -- CMD..."
        );
        return ExitCode::Usage.code();
    }
    if !dir.is_dir() {
        let _ = writeln!(
            err,
            "boldos: the slot directory {} is missing: helperd makes it when it starts. Nothing ran.",
            dir.display()
        );
        return ExitCode::Internal.code();
    }
    let app = app_for(o.app.clone());
    let began = Instant::now();
    let mut said: Option<Instant> = None;
    let mut warned = false;
    loop {
        let (reserve, bad) = read_reserve(&dir);
        let guests = running(false).macos;
        if !warned {
            if let Some(b) = &bad {
                let _ = writeln!(err, "boldos: warning: {b}; no slot is reserved");
            }
            if guests.is_none() {
                let _ = writeln!(
                    err,
                    "boldos: warning: cannot list the running VMs; guests outside BoldOS are not counted"
                );
            }
            warned = true;
        }
        let states: Vec<State> = (1..=vm::MAX_VM_SLOTS).map(|k| probe(&dir, k).0).collect();
        let not_free: Vec<u32> = (1..=vm::MAX_VM_SLOTS)
            .zip(&states)
            .filter(|(_, st)| **st != State::Free)
            .map(|(k, _)| k)
            .collect();
        let held = states.iter().filter(|st| **st == State::Busy).count();
        let free = vm::free_for(app.as_deref(), &reserve, &not_free);
        let outside = vm::outside_guests(guests.unwrap_or(0), u32::try_from(held).unwrap_or(0));
        let room = vm::room_for_guest(u32::try_from(free.len()).unwrap_or(0), outside);
        // A slot is free for this caller. With `--mem-mb`, the guest's RAM must also fit now (it is committed for the
        // guest's life, so the start is the cheap moment to say no): the wait is the same as for a busy slot.
        let mut no_memory: Option<String> = None;
        if room {
            if let Some(k) = free.first() {
                let gate = match o.mem_mb {
                    Some(mb) => match memory_gate(helper, &dir, mb << 20) {
                        Ok(g) => Some(g),
                        Err(why) => {
                            no_memory = Some(why);
                            None
                        }
                    },
                    None => None,
                };
                if no_memory.is_none() {
                    if let Some(f) =
                        vm::slot_file(*k).and_then(|file| slot_file::take(&dir.join(file)))
                    {
                        if let Some(g) = gate {
                            g.record();
                        }
                        return start(f, *k, &o, app.as_deref(), err);
                    }
                    // Taken between the look and the lock: look again at once.
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            }
        }
        let waited = began.elapsed();
        if waited.as_secs() >= o.timeout {
            let why = no_memory.as_deref().map_or(String::new(), |w| {
                format!("; a slot is free but the memory does not fit: {w}")
            });
            let _ = writeln!(
                err,
                "boldos: no VM slot within {}s ({} running VMs hold no slot){why}; nothing ran",
                o.timeout, outside
            );
            return crate::admit::EXIT_TIMEOUT;
        }
        if said.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            let _ = match &no_memory {
                Some(w) => writeln!(
                    err,
                    "boldos: a VM slot is free, but waiting for memory: {w}. boldos room shows the readings."
                ),
                None => writeln!(
                    err,
                    "boldos: waiting for a VM slot (macOS runs 2 VMs at most; {} hold no slot). boldos vm shows the holders.",
                    outside
                ),
            };
            said = Some(Instant::now());
        }
        let left = o.timeout.saturating_sub(waited.as_secs()).max(1);
        std::thread::sleep(Duration::from_secs(POLL_S.min(left)));
    }
}

/// The slot is held: say who holds it (in the slot file) and become the command.
fn start(f: File, k: u32, o: &Opts, app: Option<&str>, err: &mut dyn Write) -> i32 {
    let cmd = &o.cmd;
    let info = obj(vec![
        ("pid", n(f64::from(std::process::id()))),
        ("uid", n(f64::from(nix::unistd::getuid().as_raw()))),
        ("name", s(&child::name_of(&cmd[0]))),
        ("since", n(now_s() as f64)),
        ("app", app.map_or(Value::Null, s)),
        // The runner's vsock socket (`--link`): only the path, never an argument. helperd reads it (lane `wt/link`).
        ("link", o.link.as_deref().map_or(Value::Null, s)),
        ("mem_mb", o.mem_mb.map_or(Value::Null, |m| n(m as f64))),
    ]);
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .env(vm::HELD_ENV, format!("{k}:{}", f.as_raw_fd()));
    slot_file::become_holder(f, &format!("VM slot {k}"), &info, command, err)
}

/// The lifeboat's `guests.json`: None when absent, refused or older than a minute (a stale file is no information).
fn read_guests() -> Option<guests_file::Guests> {
    let (path, owner) = match std::env::var_os(TEST_GUESTS_FILE_ENV) {
        Some(p) if !p.is_empty() => (PathBuf::from(p), nix::unistd::getuid().as_raw()),
        _ => (
            Path::new(bold_proto::paths::LIFEBOAT_DIR).join(guests_file::FILE),
            0,
        ),
    };
    guests_file::load(&path, owner)
        .ok()
        .filter(|g| !stale(g.ts, now_s()))
}

/// The clean shutdown asked for in slot `k` (holder `pid`): `pending`, `started` or `refused`. None when none was asked
/// or `guests.json` is not fresh.
fn guest_shutdown(
    g: Option<&guests_file::Guests>,
    k: u32,
    pid: Option<u64>,
) -> Option<&'static str> {
    let slot = vm::slot_file(k)?;
    g?.guests
        .iter()
        .find(|e| e.slot == slot && Some(u64::from(e.holder_pid)) == pid)?
        .shutdown
        .map(guests_file::Shutdown::name)
}

/// The report of the guest in slot `k` whose holder is `pid`, as JSON with its age; None when there is no fresh one.
fn guest_report(
    g: Option<&guests_file::Guests>,
    k: u32,
    pid: Option<u64>,
    now: u64,
) -> Option<Value> {
    let slot = vm::slot_file(k)?;
    let e = g?
        .guests
        .iter()
        .find(|e| e.slot == slot && Some(u64::from(e.holder_pid)) == pid)?;
    let r = e.report.filter(|r| !stale(r.ts, now))?;
    Some(obj(vec![
        ("guest_level", s(r.guest_level.as_str())),
        ("still_hot", Value::Bool(r.still_hot)),
        ("ts", n(r.ts as f64)),
        ("age_s", n(now.saturating_sub(r.ts) as f64)),
    ]))
}

/// `vm`: each slot, free (open or reserved for an app) or busy (pid, command name, app, since), and the guests that
/// hold no slot.
fn status(dir: &Path, json_mode: bool, out: &mut dyn Write) -> i32 {
    let (reserve, bad) = read_reserve(dir);
    let gfile = read_guests();
    let now = running(true);
    let host = vm_engines::host();
    let mut rows = Vec::new();
    let mut held = 0u32;
    for k in 1..=vm::MAX_VM_SLOTS {
        let (st, f) = probe(dir, k);
        let mut row = obj(vec![
            ("slot", n(f64::from(k))),
            (
                "state",
                s(match st {
                    State::Free => "free",
                    State::Busy => "busy",
                    State::Missing => "missing",
                }),
            ),
            ("reserved_for", reserve.owner(k).map_or(Value::Null, s)),
        ]);
        if let (State::Busy, Some(mut f)) = (st, f) {
            held += 1;
            let mut text = String::new();
            let _ = f.read_to_string(&mut text);
            if let Ok(info) = json::parse(text.trim()) {
                for key in ["pid", "name", "app", "since", "link", "mem_mb"] {
                    if let Some(v) = info.field(key) {
                        row.set(key, v.clone());
                    }
                }
            }
            // The guest's last report, when the lifeboat's `guests.json` is fresh and names this holder.
            let pid = row.num_of("pid").map(|x| x as u64);
            if let Some(r) = guest_report(gfile.as_ref(), k, pid, now_s()) {
                row.set("report", r);
            }
            if let Some(sd) = guest_shutdown(gfile.as_ref(), k, pid) {
                row.set("shutdown", s(sd));
            }
        }
        rows.push(row);
    }
    let outside = now.macos.map(|g| vm::outside_guests(g, held));
    if json_mode {
        let doc = obj(vec![
            ("slots", arr(rows)),
            (
                "running_vms",
                now.all.map_or(Value::Null, |g| n(f64::from(g))),
            ),
            (
                "macos_vms",
                now.macos.map_or(Value::Null, |g| n(f64::from(g))),
            ),
            (
                "outside_vms",
                outside.map_or(Value::Null, |g| n(f64::from(g))),
            ),
            ("reserve_error", bad.as_deref().map_or(Value::Null, s)),
            ("engines", vm_engines::to_json(&now.engines, host)),
        ]);
        let _ = writeln!(out, "{}", json::to_string(&doc));
        return 0;
    }
    for row in &rows {
        let f = |k: &str| row.str_of(k).unwrap_or_default();
        let num = |k: &str| row.num_of(k).map(|x| x as i64);
        let mut line = format!("vm slot {}: {}", num("slot").unwrap_or(0), f("state"));
        if let Some(a) = row.str_of("reserved_for") {
            line.push_str(&format!(" (reserved for {a})"));
        }
        match f("state").as_str() {
            "busy" => {
                let since = num("since").map_or("?".into(), |t| {
                    bold_proto::time::fmt_ts(t.saturating_mul(1000))
                });
                line.push_str(&format!(
                    " by {} (pid {}, app {}, since {since})",
                    f("name"),
                    num("pid").map_or("?".into(), |p| p.to_string()),
                    row.str_of("app").unwrap_or_else(|| "none".into()),
                ));
                if let Some(l) = row.str_of("link") {
                    line.push_str(&format!("; link {l}"));
                }
                if let Some(sd) = row.str_of("shutdown") {
                    line.push_str(&format!("; clean shutdown asked: {sd}"));
                }
                if let Some(r) = row.field("report") {
                    line.push_str(&format!(
                        "; guest report: level {}, still hot {}, {} s old",
                        r.str_of("guest_level").unwrap_or_default(),
                        if r.get("still_hot").and_then(Value::as_bool) == Some(true) {
                            "yes"
                        } else {
                            "no"
                        },
                        r.num_of("age_s")
                            .map_or("?".into(), |a| (a as i64).to_string()),
                    ));
                }
            }
            "missing" => line.push_str(": helperd makes the slot files when it starts"),
            _ => {}
        }
        let _ = writeln!(out, "{}", crate::plain_text(&line));
    }
    let _ = match outside {
        Some(o) => writeln!(out, "running VMs that hold no slot: {o}"),
        None => writeln!(
            out,
            "running VMs that hold no slot: unknown (cannot list processes)"
        ),
    };
    if let Some(b) = bad {
        let _ = writeln!(out, "warning: {b}; no slot is reserved");
    }
    vm_engines::print(&now.engines, host, out);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_belong_to_their_form() {
        let w = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let o = parse(
            &w(&["--app", "mes", "--timeout", "1m", "--", "tart", "--json"]),
            true,
        )
        .unwrap();
        assert_eq!((o.app.as_deref(), o.timeout), (Some("mes"), 60));
        assert_eq!(
            o.cmd,
            w(&["tart", "--json"]),
            "words after -- are the command's"
        );
        assert!(parse(&w(&["--app", "Mes"]), true).is_err());
        assert!(parse(&w(&["--json"]), true).is_err());
        assert!(parse(&w(&["--app", "mes"]), false).is_err());
        assert!(parse(&w(&["--json"]), false).unwrap().json);
        let o = parse(
            &w(&["--link", "/a/b.sock", "--mem-mb", "4096", "--", "tart"]),
            true,
        )
        .unwrap();
        assert_eq!(
            (o.link.as_deref(), o.mem_mb),
            (Some("/a/b.sock"), Some(4096))
        );
        for bad in [
            &["--link", "rel"][..],
            &["--mem-mb", "0"],
            &["--mem-mb"],
            &["--link"],
        ] {
            assert!(parse(&w(bad), true).is_err(), "{bad:?}");
        }
        assert!(parse(&w(&["--mem-mb", "5"]), false).is_err(), "run only");
    }

    #[test]
    fn a_link_is_one_plain_absolute_path_of_a_socket_length() {
        assert!(link_ok("/Users/a/.tart/vms/x/vsock-7484.sock").is_ok());
        assert!(
            link_ok(&format!("/{}", "a".repeat(LINK_MAX - 1))).is_ok(),
            "103 bytes"
        );
        for bad in [
            "", "x", "./x", "/a/../b", "/a/./b", "/a//b", "/a/", "/", "/a\tb", "/a\0b",
        ] {
            assert!(link_ok(bad).is_err(), "{bad:?}");
        }
        assert!(
            link_ok(&format!("/{}", "a".repeat(LINK_MAX))).is_err(),
            "104 bytes"
        );
    }
}
