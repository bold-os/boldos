//! Finds the caller's Linux VM engines, OrbStack and Colima (`docs/parts/vm.md`, "Linux VM engines"). It reads their
//! files and the process list. It never runs `orb` or `colima` (either may start a VM) and never writes.
//!
//! What it reads, checked on 2026-12-21 against OrbStack 2.2.3 and the source of Colima 0.6 to 0.10.3 and Lima 1.2
//! and 2.0:
//!
//! - OrbStack: `~/.orbstack/vmconfig.json`. `~/.orbstack/run/vmcontrol.sock` is made at each VM start.
//! - Colima: `<home>/<profile>/colima.yaml` is what the owner asks for. In the instance folder `<home>/_lima/<instance>`,
//!   `lima.yaml` is what Colima wrote for the last start, `ha.pid` is the pid of the `limactl` that runs the VM, and
//!   `vz.pid` holds the same pid only from when Virtualization.framework says that the VM runs.

use bold_proto::json::{arr, n, obj, s, Value};
use bold_proto::verify::{Severity, VerifyLine};
use bold_proto::vm::GUEST_EXE;
use bold_proto::vmengine::{self, Engine, Host, Kind, Limits};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Test hook: a file with `ps -axo uid=,pid=,comm=` output, in place of the process list.
const TEST_PS_ENV: &str = "BOLD_TEST_VM_PS";
/// Test hook: `<cores>:<memory MB>`, in place of this Mac's.
const TEST_HOST_ENV: &str = "BOLD_TEST_VM_HOST";
/// No settings file is near this size.
const MAX_FILE: u64 = 256 * 1024;

pub struct Proc {
    uid: u32,
    pid: u32,
    name: String,
}

fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Every process. None when they cannot be listed.
pub fn procs() -> Option<Vec<Proc>> {
    let text = match std::env::var_os(TEST_PS_ENV) {
        Some(p) => std::fs::read_to_string(p).ok(),
        // `comm` is the executable's path (the kernel's own name is cut at 16 bytes).
        None => output("/bin/ps", &["-axo", "uid=,pid=,comm="]),
    }?;
    Some(parse_ps(&text))
}

fn parse_ps(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|l| {
            let (uid, rest) = l.trim_start().split_once(' ')?;
            let (pid, comm) = rest.trim_start().split_once(' ')?;
            Some(Proc {
                uid: uid.parse().ok()?,
                pid: pid.parse().ok()?,
                name: comm.trim().rsplit('/').next()?.to_string(),
            })
        })
        .collect()
}

/// The running guests: Virtualization.framework's VM processes, one for each VM. All of them, and the caller's.
pub fn guests(procs: &[Proc]) -> (u32, u32) {
    let me = nix::unistd::getuid().as_raw();
    let count = |own: bool| {
        let k = procs
            .iter()
            .filter(|p| p.name == GUEST_EXE && (!own || p.uid == me))
            .count();
        u32::try_from(k).unwrap_or(u32::MAX)
    };
    (count(false), count(true))
}

/// This Mac's cores and memory. None when `sysctl` does not answer.
pub fn host() -> Option<Host> {
    if let Some(v) = std::env::var_os(TEST_HOST_ENV) {
        let (c, m) = v.to_str()?.split_once(':')?;
        return Some(Host {
            cpus: c.parse().ok()?,
            mem_mb: m.parse().ok()?,
        });
    }
    let text = output("/usr/sbin/sysctl", &["-n", "hw.logicalcpu", "hw.memsize"])?;
    let mut l = text.lines();
    Some(Host {
        cpus: l.next()?.trim().parse().ok()?,
        mem_mb: l.next()?.trim().parse::<u64>().ok()? >> 20,
    })
}

/// A plain file's text. A pipe, a device or a huge file is None: the open must not hang and the read is bounded.
fn read(p: &Path) -> Option<String> {
    if !std::fs::metadata(p).ok()?.is_file() {
        return None;
    }
    let mut t = String::new();
    std::fs::File::open(p)
        .ok()?
        .take(MAX_FILE)
        .read_to_string(&mut t)
        .ok()?;
    Some(t)
}

fn modified(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Was `file` written after `mark`, a file that the VM's start makes?
fn newer(file: &Path, mark: &Path) -> bool {
    matches!((modified(file), modified(mark)), (Some(f), Some(m)) if f > m)
}

fn orbstack(home: &Path, procs: &[Proc], uid: u32) -> Option<Engine> {
    let dir = home.join(".orbstack");
    if !dir.is_dir() {
        return None;
    }
    let file = dir.join("vmconfig.json");
    let set = match read(&file) {
        Some(t) => vmengine::parse_orbstack(&t).ok(),
        None if file.exists() => None,
        // No file: every setting is OrbStack's default.
        None => Some(Limits::default()),
    };
    Some(Engine {
        kind: Kind::OrbStack,
        profile: None,
        running: procs
            .iter()
            .any(|p| p.uid == uid && p.name == "OrbStack Helper"),
        set,
        active: None,
        newer_file: newer(&file, &dir.join("run/vmcontrol.sock")),
        vz_guest: false,
    })
}

fn env_dir(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|v: &OsString| !v.is_empty())
        .map(PathBuf::from)
}

/// Colima's own order (`config/files.go`): `COLIMA_HOME` when it exists, `~/.colima` when it exists, then XDG. With no
/// XDG variable, versions after 0.10.3 also use a `~/.config/colima` that exists.
fn colima_home(home: &Path) -> PathBuf {
    let dot = home.join(".colima");
    if let Some(d) = env_dir("COLIMA_HOME").filter(|d| d.exists()) {
        return d;
    }
    if dot.exists() {
        return dot;
    }
    match env_dir("XDG_CONFIG_HOME") {
        Some(x) => x.join("colima"),
        None => home.join(".config/colima"),
    }
}

fn names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn pid_in(p: &Path) -> Option<u32> {
    read(p)?.trim().parse().ok()
}

fn colima(home: &Path, procs: &[Proc], uid: u32) -> Vec<Engine> {
    let base = colima_home(home);
    let lima = env_dir("LIMA_HOME").unwrap_or_else(|| base.join("_lima"));
    // A profile that was only ever started with `--save-config=false` has an instance and no settings file.
    let mut profiles = names(&base);
    profiles.extend(names(&lima).into_iter().filter_map(|i| match i.as_str() {
        "colima" => Some("default".to_string()),
        _ => i.strip_prefix("colima-").map(String::from),
    }));
    profiles.retain(|p| vmengine::profile_ok(p));
    profiles.sort();
    profiles.dedup();
    profiles
        .into_iter()
        .filter_map(|p| {
            let file = base.join(&p).join("colima.yaml");
            let inst = lima.join(if p == "default" {
                "colima".to_string()
            } else {
                format!("colima-{p}")
            });
            let started = read(&inst.join("lima.yaml")).map(|t| vmengine::parse_lima(&t));
            let set = match read(&file) {
                Some(t) => Some(vmengine::parse_colima(&t)),
                None if file.exists() => None,
                None => Some(started.clone()?),
            };
            // The pid may be left from before a crash and used again, so the process must also be a limactl.
            // Nix installs it behind a wrapper with this other name.
            let pid = pid_in(&inst.join("ha.pid"));
            let running = procs.iter().any(|q| {
                q.uid == uid
                    && Some(q.pid) == pid
                    && ["limactl", ".limactl-wrapped"].contains(&q.name.as_str())
            });
            Some(Engine {
                kind: Kind::Colima,
                running,
                set,
                active: started.filter(|_| running),
                newer_file: newer(&file, &inst.join("ha.pid")),
                vz_guest: running && pid_in(&inst.join("vz.pid")) == pid,
                profile: Some(p),
            })
        })
        .collect()
}

/// Every engine the caller has set up, running or not.
pub fn find(procs: &[Proc]) -> Vec<Engine> {
    let Some(home) = env_dir("HOME") else {
        return vec![];
    };
    let uid = nix::unistd::getuid().as_raw();
    let mut v: Vec<Engine> = orbstack(&home, procs, uid).into_iter().collect();
    v.extend(colima(&home, procs, uid));
    v
}

/// The `engines` array of `boldos vm --json`.
pub fn to_json(engines: &[Engine], host: Option<Host>) -> Value {
    let num = |x: Option<f64>| x.map_or(Value::Null, n);
    arr(engines
        .iter()
        .map(|e| {
            let l = e.limits();
            // A limit that is only saved is not what the running VM may use.
            let known = !e.only_saved();
            let cpus = host.and_then(|h| e.cpus(h)).filter(|_| known);
            obj(vec![
                ("id", s(&e.id())),
                ("running", Value::Bool(e.running)),
                ("cpus", num(cpus.map(f64::from))),
                ("host_cpus", num(host.map(|h| f64::from(h.cpus)))),
                ("mem_mb", num(l.mem_mb.filter(|_| known).map(|m| m as f64))),
                ("vm_type", l.vm_type.as_deref().map_or(Value::Null, s)),
                ("restart_needed", Value::Bool(e.pending())),
            ])
        })
        .collect())
}

/// The engine lines of `boldos vm`.
pub fn print(engines: &[Engine], host: Option<Host>, out: &mut dyn Write) {
    let Some(h) = host else { return };
    for f in engines.iter().flat_map(|e| e.facts(h)) {
        let _ = writeln!(out, "{}", f.detail);
    }
}

/// `boldos vm check`: the verify lines of the `vm` module. All are info: the limits are the owner's choice.
pub fn check(out: &mut dyn Write) -> i32 {
    let line = |check: &str, got: &str, detail: &str| VerifyLine {
        module: "vm".into(),
        check: check.into(),
        want: "info".into(),
        got: got.into(),
        ok: true,
        detail: detail.into(),
        ..VerifyLine::default()
    };
    let engines = find(&procs().unwrap_or_default());
    let lines: Vec<VerifyLine> = match host() {
        None => vec![line(
            "engines",
            "unknown",
            "cannot read this Mac's cores and memory",
        )],
        Some(_) if engines.is_empty() => vec![line(
            "engines",
            "none",
            "no OrbStack or Colima settings for this user",
        )],
        Some(h) => engines
            .iter()
            .flat_map(|e| e.facts(h))
            .map(|f| {
                let mut l = line(&f.check, &f.got, &f.detail);
                if f.warn {
                    l.severity = Severity::Low;
                    l.why =
                        "a Linux VM shares this Mac's cores and memory with everything else".into();
                }
                l
            })
            .collect(),
    };
    for l in lines {
        let _ = writeln!(out, "{}", l.emit());
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guests_are_counted_by_executable_name_and_owner() {
        let me = nix::unistd::getuid();
        let xpc = "/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices";
        let ps = format!(
            "    0     1 /sbin/launchd\n\
            {me}   10 {xpc}/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine\n\
            4242   11 com.apple.Virtualization.VirtualMachine\n\
            {me}   12 /usr/bin/com.apple.Virtualization.VirtualMachineX\n\
            {me}   13 {xpc}/com.apple.Virtualization.Installation.xpc/Contents/MacOS/com.apple.Virtualization.Installation\n"
        );
        assert_eq!(guests(&parse_ps(&ps)), (2, 1));
        assert_eq!(guests(&parse_ps("")), (0, 0));
    }
}
