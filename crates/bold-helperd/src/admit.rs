//! R1.8 admission (`docs/parts/room.md`): the `room` verb, and the shared slot directory that `boldos slot` locks in.
//!
//! The lifeboat acts after an overload (demote, then kill). `room` is the gate before one: may a heavy job start
//! now? One verdict (`bold_proto::room::Verdict`) and the readings behind it.
//!
//! - **The readings** are the lifeboat's own, read through `bold-sys` (no second sensor stack): the kernel's memory
//!   pressure level, the two percent-available numbers (`bold_sys::mem_avail`), compressed memory, free memory, the
//!   1-minute load against the cores, and free space on the data volume (the volume of the state root).
//! - **The memory lines** come from the lifeboat's thresholds (`bold_lifeboat_contract::rules::Thresholds`, the
//!   armed rules file when it reads, else the defaults): STOP at or below `act_avail_pct` (the lifeboat would act),
//!   WAIT below `clear_avail_pct`. Compressed memory above a quarter of RAM is WAIT, above half is STOP: memory, not
//!   load, was the limit in the prior art (29-32 GB compressed on a 64 GB Mac at load under 10).
//! - **Swap that cannot grow** is STOP: swap is in use and one more swap file does not fit. The rule is the
//!   lifeboat's own (`bold_lifeboat_contract::swap::stuck`). An unreadable swap reading is not judged (not UNKNOWN).
//! - **The disk lines** are owner preferences (`room.low-disk-gb`, `room.stop-disk-gb`; `auto`: 15% of the volume
//!   at most 50 GB, and 5% at most 15 GB).
//! - **UNKNOWN**: a required reading failed. It wins over WAIT and LOW-DISK, never over a STOP that a reading shows.
//!
//! Test mode reads `<state>/test-room.json` instead of the Mac (a missing key is an unreadable reading), so the
//! golden transcript does not move with the box.

use crate::{prefs, Config, Ctx};
use bold_lifeboat_contract::rules::Thresholds;
use bold_proto::json::{arr, n, obj, s, Value};
use bold_proto::room::{self, Verdict};
use bold_proto::vm;
use bold_proto::{Envelope, ExitCode};
use std::path::{Path, PathBuf};

use bold_proto::room::GB;

/// What `room` reads. None: the reading failed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Readings {
    /// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warning, 4 critical. Any other value is unreadable.
    pub pressure: Option<i32>,
    pub avail: bold_sys::MemAvail,
    pub ram: Option<u64>,
    pub compressed: Option<u64>,
    /// Free pages times the page size. Shown, never judged.
    pub free_mem: Option<u64>,
    pub load1: Option<f64>,
    pub cores: Option<u64>,
    /// (free, total) bytes of the data volume.
    pub disk: Option<(u64, u64)>,
    /// Swap. None: unreadable (then it is not judged).
    pub swap: Option<Swap>,
}

/// What the swap rule reads (`bold_lifeboat_contract::swap`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Swap {
    /// Bytes of swap in use.
    pub used: u64,
    /// One more swap file fits (`swap::headroom`).
    pub headroom: bool,
    /// Free MB on the swap volume (`u64::MAX`: unknown).
    pub vm_free_mb: u64,
}

/// The owner's disk lines, in GB; None is `auto`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskPrefs {
    pub low_gb: Option<i64>,
    pub stop_gb: Option<i64>,
}

/// The state of one reading group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ok,
    Wait,
    /// Disk only: below the LOW-DISK line.
    Low,
    Stop,
    Unknown,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Wait => "wait",
            State::Low => "low",
            State::Stop => "stop",
            State::Unknown => "unknown",
        }
    }
}

/// The verdict and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Judged {
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub missing: Vec<&'static str>,
    pub memory: State,
    pub load: State,
    pub disk: State,
    /// Bytes a new job may take before memory says WAIT, when the readings give it.
    pub headroom: Option<u64>,
    /// The disk lines in force, bytes: (low, stop).
    pub disk_lines: Option<(u64, u64)>,
}

fn gb_text(b: u64) -> String {
    format!("{:.1} GB", b as f64 / GB as f64)
}

/// The disk lines for a volume of `total` bytes: (low, stop). `auto` is 15% at most 50 GB, and 5% at most 15 GB
/// (`room::LOW_DISK_PCT` and the others). The LOW-DISK line is never below the STOP line.
pub fn disk_lines(total: u64, p: DiskPrefs) -> (u64, u64) {
    let pick = |gb: Option<i64>, pct: u64, cap: u64| match gb.and_then(|g| u64::try_from(g).ok()) {
        Some(g) => g.saturating_mul(GB),
        None => (total / 100).saturating_mul(pct).min(cap * GB),
    };
    let stop = pick(p.stop_gb, room::STOP_DISK_PCT, room::STOP_DISK_CAP_GB);
    (
        pick(p.low_gb, room::LOW_DISK_PCT, room::LOW_DISK_CAP_GB).max(stop),
        stop,
    )
}

/// Readings and lines to a verdict. Pure: the tests drive it.
pub fn judge(r: &Readings, th: &Thresholds, dp: DiskPrefs) -> Judged {
    let mut missing = Vec::new();
    let mut reasons = Vec::new();
    let pressure = r.pressure.filter(|p| matches!(p, 1 | 2 | 4));
    if pressure.is_none() {
        missing.push("pressure-level");
    }
    if r.avail.effective().is_none() {
        missing.push("available-memory");
    }
    let ram = r.ram.filter(|x| *x > 0);
    if ram.is_none() {
        missing.push("ram");
    }
    if r.compressed.is_none() {
        missing.push("compressed-memory");
    }
    let load = r.load1.filter(|l| l.is_finite() && *l >= 0.0);
    if load.is_none() {
        missing.push("load");
    }
    let cores = r.cores.filter(|c| *c > 0);
    if cores.is_none() {
        missing.push("cores");
    }
    let disk = r.disk.filter(|(_, total)| *total > 0);
    if disk.is_none() {
        missing.push("free-disk");
    }

    // Memory. The STOP test uses the lifeboat's acting number (`emergency`), the WAIT test its early one (`gate`).
    let mut memory = State::Ok;
    let mut why_mem = Vec::new();
    let act = u8::try_from(th.act_avail_pct.min(100)).unwrap_or(100);
    let clear = u8::try_from(th.clear_avail_pct.min(100)).unwrap_or(100);
    let lvl = pressure.unwrap_or(0);
    if lvl == 4 {
        memory = State::Stop;
        why_mem.push("pressure critical".to_string());
    }
    if let Some(a) = r.avail.emergency(lvl).filter(|a| *a <= act) {
        memory = State::Stop;
        why_mem.push(format!("{a}% available, the lifeboat acts at {act}%"));
    }
    if let (Some(c), Some(m)) = (r.compressed, ram) {
        if c > m / 2 {
            memory = State::Stop;
            why_mem.push(format!("compressed {} > half of RAM", gb_text(c)));
        } else if c > m / 4 {
            memory = memory.max_with(State::Wait);
            why_mem.push(format!("compressed {} > a quarter of RAM", gb_text(c)));
        }
    }
    if let Some(sw) = r
        .swap
        .filter(|w| bold_lifeboat_contract::swap::stuck(w.used, w.headroom, w.vm_free_mb))
    {
        memory = State::Stop;
        why_mem.push(format!(
            "swap {} in use and it cannot grow (no room for one more swap file)",
            gb_text(sw.used)
        ));
    }
    if lvl == 2 {
        memory = memory.max_with(State::Wait);
        why_mem.push("pressure warning".to_string());
    }
    // The early number under the clear line waits, even at or below the act line: the lifeboat acts on that only
    // once the kernel says it is compressing (`emergency`), and a page count alone overstates pressure.
    if let Some(a) = r.avail.gate().filter(|a| *a < clear) {
        if memory != State::Stop {
            memory = State::Wait;
            why_mem.push(format!("{a}% available, under {clear}%"));
        }
    }
    if !why_mem.is_empty() {
        reasons.push(format!("memory: {}", why_mem.join(", ")));
    }

    // Load: secondary to memory. WAIT above the cores, STOP above three times the cores.
    let mut load_state = State::Ok;
    if let (Some(l), Some(c)) = (load, cores) {
        let c = c as f64;
        if l > 3.0 * c {
            load_state = State::Stop;
            reasons.push(format!("load {l:.1} > 3 x {c} cores"));
        } else if l > c {
            load_state = State::Wait;
            reasons.push(format!("load {l:.1} > {c} cores"));
        }
    }

    // Disk.
    let mut disk_state = State::Unknown;
    let mut lines = None;
    if let Some((free, total)) = disk {
        let (low, stop) = disk_lines(total, dp);
        lines = Some((low, stop));
        disk_state = if free < stop {
            reasons.push(format!(
                "disk: {} free, STOP below {}",
                gb_text(free),
                gb_text(stop)
            ));
            State::Stop
        } else if free < low {
            reasons.push(format!(
                "disk: {} free, LOW-DISK below {}; waiting does not free it: boldos disk",
                gb_text(free),
                gb_text(low)
            ));
            State::Low
        } else {
            State::Ok
        };
    }
    let mem_missing = pressure.is_none()
        || r.avail.effective().is_none()
        || ram.is_none()
        || r.compressed.is_none();
    if mem_missing && memory != State::Stop {
        memory = State::Unknown;
    }
    if (load.is_none() || cores.is_none()) && load_state != State::Stop {
        load_state = State::Unknown;
    }

    let headroom = ram.and_then(|m| {
        let by_avail = r.avail.gate().map(|a| {
            u64::from(a.saturating_sub(clear))
                .saturating_mul(m)
                .checked_div(100)
                .unwrap_or(0)
        });
        let by_comp = r.compressed.map(|c| (m / 4).saturating_sub(c));
        match (by_avail, by_comp) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    });

    let any = |st: State| [memory, load_state, disk_state].contains(&st);
    let verdict = if any(State::Stop) {
        Verdict::Stop
    } else if !missing.is_empty() {
        reasons.push(format!("could not read: {}", missing.join(", ")));
        Verdict::Unknown
    } else if any(State::Wait) {
        Verdict::Wait
    } else if disk_state == State::Low {
        Verdict::LowDisk
    } else {
        Verdict::Ok
    };
    Judged {
        verdict,
        reasons,
        missing,
        memory,
        load: load_state,
        disk: disk_state,
        headroom,
        disk_lines: lines,
    }
}

impl State {
    /// The worse of two memory or load states (Stop > Wait > Ok).
    fn max_with(self, o: State) -> State {
        let rank = |x: State| match x {
            State::Ok => 0,
            State::Low | State::Wait => 1,
            State::Unknown => 2,
            State::Stop => 3,
        };
        if rank(o) > rank(self) {
            o
        } else {
            self
        }
    }
}

/// Read the Mac.
pub fn read_mac(data_volume: &Path) -> Readings {
    let u =
        |name: &std::ffi::CStr| bold_sys::sysctl_int_c(name).and_then(|v| u64::try_from(v).ok());
    let page = u(c"hw.pagesize").filter(|p| *p > 0);
    let path = std::ffi::CString::new(data_volume.as_os_str().as_encoded_bytes()).ok();
    Readings {
        pressure: bold_sys::sysctl_int_c(c"kern.memorystatus_vm_pressure_level")
            .and_then(|l| i32::try_from(l).ok()),
        avail: bold_sys::mem_avail(),
        ram: u(c"hw.memsize"),
        compressed: u(c"vm.compressor_bytes_used"),
        free_mem: page.and_then(|p| u(c"vm.page_free_count").map(|f| f.saturating_mul(p))),
        load1: bold_sys::loadavg1(),
        cores: u(c"hw.logicalcpu").or_else(|| u(c"hw.ncpu")),
        disk: path.and_then(|p| bold_sys::disk_space(&p)),
        swap: bold_sys::swap_usage().map(|(total, avail)| {
            use bold_lifeboat_contract::swap;
            let vm_free = bold_sys::free_bytes(swap::VM_VOLUME)
                .or_else(|| bold_sys::free_bytes(c"/"))
                .unwrap_or(u64::MAX);
            let files = swap::Files::read(bold_sys::sysctl_int_c, total);
            Swap {
                used: total.saturating_sub(avail),
                headroom: swap::headroom(avail, &files, vm_free),
                vm_free_mb: if vm_free == u64::MAX {
                    u64::MAX
                } else {
                    vm_free >> 20
                },
            }
        }),
    }
}

/// The readings of this Mac (test mode: `<state>/test-room.json`). The data volume is the state root's.
pub fn readings(cfg: &Config) -> Readings {
    if cfg.test_mode {
        read_fake(&cfg.state)
    } else {
        read_mac(&cfg.state)
    }
}

/// Test mode: `<state>/test-room.json`, one key per reading (`pressure`, `level`, `vm`, `ram`, `compressed`,
/// `free_mem`, `load1`, `cores`, `disk_free`, `disk_total`; swap: `swap_used`, `swap_headroom` (0 or 1),
/// `vm_free_mb`). A missing key is a failed reading.
fn read_fake(state: &Path) -> Readings {
    let v = crate::store::read_json(&state.join("test-room.json")).unwrap_or_else(|| obj(vec![]));
    let num = |k: &str| v.field(k).and_then(Value::as_f64);
    let int = |k: &str| num(k).filter(|x| *x >= 0.0).map(|x| x as u64);
    let pct = |k: &str| int(k).map(|x| u8::try_from(x.min(100)).unwrap_or(100));
    Readings {
        pressure: num("pressure").map(|x| x as i32),
        avail: bold_sys::MemAvail {
            level: pct("level"),
            vm: pct("vm"),
        },
        ram: int("ram"),
        compressed: int("compressed"),
        free_mem: int("free_mem"),
        load1: num("load1"),
        cores: int("cores"),
        disk: int("disk_free").zip(int("disk_total")),
        swap: int("swap_used")
            .zip(int("swap_headroom"))
            .map(|(used, h)| Swap {
                used,
                headroom: h != 0,
                vm_free_mb: int("vm_free_mb").unwrap_or(u64::MAX),
            }),
    }
}

/// The lifeboat's thresholds: from its rules file when it reads (root-owned, checked), else the defaults.
fn thresholds(cfg: &Config) -> (Thresholds, &'static str) {
    match bold_lifeboat_contract::rules::load(
        &crate::lifeboat::rules_path(cfg),
        crate::lifeboat::rules_owner(cfg),
    ) {
        Ok((r, _)) => (r.thresholds, "lifeboat rules"),
        Err(_) => (Thresholds::default(), "lifeboat defaults"),
    }
}

pub(crate) fn disk_prefs(state: &Path) -> DiskPrefs {
    let d = prefs::read(state);
    DiskPrefs {
        low_gb: prefs::amount_of(&d, "room.low-disk-gb"),
        stop_gb: prefs::amount_of(&d, "room.stop-disk-gb"),
    }
}

/// The slot floor and ceiling: the owner's preferences, else by RAM (`room::SLOTS_BY_RAM_GB`: 1 and 2 below 32 GB,
/// 2 and 3 below 64 GB, else 2 and 4). Unknown RAM: 1 and 1. The floor is never above the ceiling.
pub fn slots(ram: Option<u64>, floor_pref: Option<i64>, ceiling_pref: Option<i64>) -> (u32, u32) {
    let (f, c) = match ram {
        Some(m) if m > 0 => room::SLOTS_BY_RAM_GB
            .iter()
            .find(|(gb, ..)| m >= gb * GB)
            .map_or(room::SLOTS_SMALL, |&(_, f, c)| (f, c)),
        _ => (1, 1),
    };
    let max = i64::from(room::MAX_SLOTS);
    let take =
        |p: Option<i64>, d: u32| p.map_or(d, |x| u32::try_from(x.clamp(0, max)).unwrap_or(d));
    let ceiling = take(ceiling_pref, c).max(1);
    (take(floor_pref, f).min(ceiling), ceiling)
}

fn opt_n(x: Option<u64>) -> Value {
    x.map_or(Value::Null, |v| n(v as f64))
}

/// `room` (Tier 0).
pub fn show(ctx: &Ctx) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let r = readings(cfg);
    let (th, th_src) = thresholds(cfg);
    let dp = disk_prefs(&cfg.state);
    let j = judge(&r, &th, dp);
    let d = prefs::read(&cfg.state);
    let pref = |id: &str| prefs::amount_of(&d, id);
    let (floor, ceiling) = slots(r.ram, pref("slot.floor"), pref("slot.ceiling"));
    let level = match r.pressure {
        Some(1) => s("normal"),
        Some(2) => s("warning"),
        Some(4) => s("critical"),
        _ => Value::Null,
    };
    let pct = |x: Option<u8>| x.map_or(Value::Null, |v| n(f64::from(v)));
    let ram = r.ram.filter(|m| *m > 0);
    let mut e = Envelope::new("room", true);
    e.data = Some(obj(vec![
        ("verdict", s(j.verdict.name())),
        ("exit", n(f64::from(j.verdict.code()))),
        ("reasons", arr(j.reasons.iter().map(|x| s(x)).collect())),
        ("missing", arr(j.missing.iter().map(|x| s(x)).collect())),
        (
            "memory",
            obj(vec![
                ("state", s(j.memory.name())),
                ("pressure", level),
                (
                    "available_pct",
                    pct(r.avail.emergency(r.pressure.unwrap_or(0))),
                ),
                ("level_pct", pct(r.avail.level)),
                ("vm_pct", pct(r.avail.vm)),
                ("ram_bytes", opt_n(ram)),
                ("compressed_bytes", opt_n(r.compressed)),
                ("free_bytes", opt_n(r.free_mem)),
                ("headroom_bytes", opt_n(j.headroom)),
                ("swap_used_bytes", opt_n(r.swap.map(|w| w.used))),
                (
                    "swap_can_grow",
                    r.swap.map_or(Value::Null, |w| {
                        Value::Bool(!bold_lifeboat_contract::swap::stuck(
                            w.used,
                            w.headroom,
                            w.vm_free_mb,
                        ))
                    }),
                ),
                ("stop_at_or_below_pct", n(f64::from(th.act_avail_pct))),
                ("wait_below_pct", n(f64::from(th.clear_avail_pct))),
                ("thresholds", s(th_src)),
            ]),
        ),
        (
            "load",
            obj(vec![
                ("state", s(j.load.name())),
                ("load1", r.load1.map_or(Value::Null, n)),
                ("cores", opt_n(r.cores)),
            ]),
        ),
        (
            "disk",
            obj(vec![
                ("state", s(j.disk.name())),
                ("free_bytes", opt_n(r.disk.map(|x| x.0))),
                ("total_bytes", opt_n(r.disk.map(|x| x.1))),
                ("low_below_bytes", opt_n(j.disk_lines.map(|x| x.0))),
                ("stop_below_bytes", opt_n(j.disk_lines.map(|x| x.1))),
            ]),
        ),
        (
            "slots",
            obj(vec![
                ("floor", n(f64::from(floor))),
                ("ceiling", n(f64::from(ceiling))),
            ]),
        ),
    ]));
    e.next = match j.verdict {
        Verdict::Ok => vec![],
        Verdict::LowDisk | Verdict::Stop if j.disk != State::Ok => vec!["boldos disk".to_string()],
        _ => vec!["boldos slot run -- <command>".to_string()],
    };
    (ExitCode::Ok, e)
}

/// The slot directory of this helperd: `<run>/slots`.
pub fn slot_dir(cfg: &Config) -> PathBuf {
    cfg.run.join("slots")
}

/// Make the slot directory and its files at helperd's start (`docs/parts/room.md`, "Where the slots live"). Production:
/// the directory root:`_boldctl` 0751 and each heavy-job slot file root:`_boldctl` 0660, so a member of the group (the
/// owner and the owner's agents; the same group that may call helperd) can open and lock a slot but cannot add,
/// remove or replace one. The two VM slot files (`docs/parts/vm.md`) are `_boldsvc`:`_boldctl` 0660, so the
/// supervisor's rows (which run as `_boldsvc`, not in the group) can lock them too; the directory's search bit for
/// others lets `_boldsvc` reach them by name, and lists nothing. An existing file is never truncated: a job may hold
/// it across a helperd restart. Then `vm-reserve.json` from the receipts (`write_vm_reserve`). Test mode: 0700 and
/// 0600, the test's own uid.
pub fn prepare_slots(cfg: &Config) -> Result<(), String> {
    use std::os::unix::fs::{chown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let dir = slot_dir(cfg);
    let (dmode, fmode) = if cfg.test_mode {
        (0o700, 0o600)
    } else {
        (0o751, 0o660)
    };
    if let Ok(m) = std::fs::symlink_metadata(&dir) {
        if !m.is_dir() {
            return Err(format!("{} exists and is not a directory", dir.display()));
        }
    }
    std::fs::DirBuilder::new()
        .mode(dmode)
        .create(&dir)
        .or_else(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => Ok(()),
            _ => Err(e),
        })
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // `svc`: the file belongs to `_boldsvc` (a VM slot), else to root.
    let own = |p: &Path, mode: u32, svc: bool| -> Result<(), String> {
        if !cfg.test_mode {
            let gid = cfg.ctl_gid.ok_or("--ctl-gid is required")?;
            let uid = if svc {
                cfg.svc_uid.ok_or("--svc-uid is required")?
            } else {
                0
            };
            chown(p, Some(uid), Some(gid))
                .map_err(|e| format!("cannot chown {}: {e}", p.display()))?;
        }
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("cannot chmod {}: {e}", p.display()))
    };
    own(&dir, dmode, false)?;
    let mut names: Vec<(String, bool)> = (1..=room::MAX_SLOTS)
        .map(|k| (room::slot_file(k), false))
        .collect();
    names.push((room::STARTS_FILE.to_string(), false));
    names.extend((1..=vm::MAX_VM_SLOTS).filter_map(|k| Some((vm::slot_file(k)?, true))));
    for (name, svc) in names {
        let p = dir.join(&name);
        // O_NOFOLLOW: a link put in the place is refused, never followed.
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(fmode)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&p)
            .map_err(|e| format!("cannot open {}: {e}", p.display()))?;
        let m = f.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(format!("{} is not a plain file", p.display()));
        }
        own(&p, fmode, svc)?;
    }
    write_vm_reserve(cfg)
}

/// The VM slots each installed app reserves: the receipt's `vm_reserve`, a whole number (absent: none).
fn vm_asks(cfg: &Config) -> Vec<(String, u32)> {
    crate::appfiles::installed_ids(cfg)
        .into_iter()
        .filter_map(|id| {
            let k = crate::appfiles::receipt(cfg, &id)?.num_of("vm_reserve")?;
            (k.fract() == 0.0 && (0.0..=f64::from(vm::MAX_VM_SLOTS)).contains(&k))
                .then_some((id, k as u32))
        })
        .collect()
}

/// Write `vm-reserve.json` in the slot directory from the installed apps' receipts (`docs/parts/vm.md`): root:wheel
/// 0644 (test mode: the test's uid), replaced whole. An ask that would reserve more than the two slots is left out
/// and logged; the install check keeps that from happening.
pub fn write_vm_reserve(cfg: &Config) -> Result<(), String> {
    let (reserve, dropped) = vm::reserve_from(vm_asks(cfg));
    for d in dropped {
        bold_proto::logeln!("bold-helperd: vm reserve left out: {d}");
    }
    let dst = slot_dir(cfg).join(vm::RESERVE_FILE);
    crate::store::write_owned(
        &dst,
        format!("{}\n", reserve.to_json()).as_bytes(),
        0o644,
        !cfg.test_mode,
        false,
        |_| Ok(()),
    )
    .map_err(|e| format!("cannot write {}: {e}", dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helperd_makes_two_vm_slots_and_the_reserve_from_receipts() {
        let root = std::env::temp_dir().join(format!("bhvm{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, &root.join("modules"));
        cfg.test_mode = true;
        std::fs::create_dir_all(&cfg.run).unwrap();
        let receipts = cfg.state.join("receipts");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::write(
            receipts.join("app-mes.json"),
            r#"{"id":"mes","vm_reserve":1}"#,
        )
        .unwrap();
        std::fs::write(receipts.join("app-ollama.json"), r#"{"id":"ollama"}"#).unwrap();
        prepare_slots(&cfg).unwrap();
        let dir = slot_dir(&cfg);
        assert!(dir.join("vm-1").is_file() && dir.join("vm-2").is_file());
        assert!(!dir.join("vm-3").exists(), "a third VM slot is never made");
        let text = std::fs::read_to_string(dir.join(vm::RESERVE_FILE)).unwrap();
        let r = vm::parse_reserve(&text).unwrap();
        assert_eq!(r.entries(), [("mes".to_string(), 1)]);
        // A held slot keeps its holder line across a restart; a second app's ask past the two slots is left out.
        std::fs::write(dir.join("vm-2"), "{\"pid\":1}").unwrap();
        std::fs::write(
            receipts.join("app-slab.json"),
            r#"{"id":"slab","vm_reserve":2}"#,
        )
        .unwrap();
        prepare_slots(&cfg).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("vm-2")).unwrap(),
            "{\"pid\":1}"
        );
        let r = vm::parse_reserve(&std::fs::read_to_string(dir.join(vm::RESERVE_FILE)).unwrap())
            .unwrap();
        assert_eq!(r.entries(), [("mes".to_string(), 1)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn calm() -> Readings {
        Readings {
            pressure: Some(1),
            avail: bold_sys::MemAvail {
                level: Some(80),
                vm: Some(60),
            },
            ram: Some(64 * GB),
            compressed: Some(4 * GB),
            free_mem: Some(8 * GB),
            load1: Some(3.0),
            cores: Some(10),
            disk: Some((400 * GB, 1000 * GB)),
            swap: Some(Swap {
                used: 2 * GB,
                headroom: true,
                vm_free_mb: 400_000,
            }),
        }
    }

    fn verdict(r: Readings) -> Verdict {
        judge(&r, &Thresholds::default(), DiskPrefs::default()).verdict
    }

    #[test]
    fn readings_map_to_one_verdict() {
        assert_eq!(verdict(calm()), Verdict::Ok);
        // Memory is the main limit: compressed above a quarter of RAM waits at a low load.
        let mut r = calm();
        r.compressed = Some(20 * GB);
        assert_eq!(verdict(r), Verdict::Wait);
        r.compressed = Some(33 * GB);
        assert_eq!(verdict(r), Verdict::Stop);
        let mut r = calm();
        r.pressure = Some(2);
        assert_eq!(verdict(r), Verdict::Wait);
        r.pressure = Some(4);
        assert_eq!(verdict(r), Verdict::Stop);
        // The lifeboat's lines: under clear (25) waits, at act (15) stops (the level counts once pressure is 2).
        let mut r = calm();
        r.avail.vm = Some(20);
        assert_eq!(verdict(r), Verdict::Wait);
        r.avail.vm = Some(10);
        assert_eq!(
            verdict(r),
            Verdict::Wait,
            "pressure normal: the page count alone waits"
        );
        r.pressure = Some(2);
        r.avail.vm = Some(15);
        assert_eq!(verdict(r), Verdict::Stop);
        // Load: above the cores waits, above three times stops.
        let mut r = calm();
        r.load1 = Some(12.0);
        assert_eq!(verdict(r), Verdict::Wait);
        r.load1 = Some(31.0);
        assert_eq!(verdict(r), Verdict::Stop);
        // Disk: auto lines on 1000 GB are 50 GB (LOW-DISK) and 15 GB (STOP).
        let mut r = calm();
        r.disk = Some((40 * GB, 1000 * GB));
        assert_eq!(verdict(r), Verdict::LowDisk);
        r.load1 = Some(12.0);
        assert_eq!(
            verdict(r),
            Verdict::Wait,
            "LOW-DISK only when nothing else waits"
        );
        r.disk = Some((10 * GB, 1000 * GB));
        assert_eq!(verdict(r), Verdict::Stop);
        // The owner's lines win over auto.
        let mut r = calm();
        r.disk = Some((40 * GB, 1000 * GB));
        let dp = DiskPrefs {
            low_gb: Some(30),
            stop_gb: None,
        };
        assert_eq!(judge(&r, &Thresholds::default(), dp).verdict, Verdict::Ok);
    }

    #[test]
    fn a_failed_reading_is_unknown_but_never_hides_a_stop() {
        for k in 0..6 {
            let mut r = calm();
            match k {
                0 => r.pressure = None,
                1 => r.pressure = Some(3),
                2 => r.compressed = None,
                3 => r.load1 = None,
                4 => r.disk = None,
                _ => r.avail = bold_sys::MemAvail::default(),
            }
            let j = judge(&r, &Thresholds::default(), DiskPrefs::default());
            assert_eq!(j.verdict, Verdict::Unknown, "case {k}");
            assert!(!j.missing.is_empty() && !j.verdict.go());
        }
        let mut r = calm();
        r.load1 = None;
        r.disk = Some((GB, 1000 * GB));
        assert_eq!(
            verdict(r),
            Verdict::Stop,
            "a STOP that a reading shows wins"
        );
        let mut r = calm();
        r.load1 = None;
        r.compressed = Some(20 * GB);
        assert_eq!(verdict(r), Verdict::Unknown, "UNKNOWN wins over WAIT");
    }

    #[test]
    fn swap_in_use_that_cannot_grow_is_stop() {
        let stuck = |headroom, vm_free_mb| {
            let mut r = calm();
            r.swap = Some(Swap {
                used: 2 * GB,
                headroom,
                vm_free_mb,
            });
            judge(&r, &Thresholds::default(), DiskPrefs::default())
        };
        let j = stuck(false, 400_000);
        assert_eq!((j.verdict, j.memory), (Verdict::Stop, State::Stop));
        assert!(j.reasons[0].contains("cannot grow"), "{:?}", j.reasons);
        assert_eq!(stuck(true, 512).verdict, Verdict::Stop, "under 1 GB free");
        // Negative controls: room to grow, swap not in use, and an unreadable swap reading.
        assert_eq!(stuck(true, 400_000).verdict, Verdict::Ok);
        let mut r = calm();
        r.swap = Some(Swap {
            used: 0,
            headroom: false,
            vm_free_mb: 0,
        });
        assert_eq!(verdict(r), Verdict::Ok, "no swap in use");
        r.swap = None;
        assert_eq!(verdict(r), Verdict::Ok, "unreadable swap is not judged");
    }

    #[test]
    fn every_reading_reads_on_this_mac() {
        let r = read_mac(Path::new("/"));
        let j = judge(&r, &Thresholds::default(), DiskPrefs::default());
        assert!(j.missing.is_empty(), "{:?} {r:?}", j.missing);
        assert!(r.free_mem.is_some() && j.headroom.is_some() && r.swap.is_some());
    }

    #[test]
    fn slots_follow_ram_and_the_owner() {
        assert_eq!(slots(Some(16 * GB), None, None), (1, 2));
        assert_eq!(slots(Some(48 * GB), None, None), (2, 3));
        assert_eq!(slots(Some(64 * GB), None, None), (2, 4));
        assert_eq!(slots(None, None, None), (1, 1));
        assert_eq!(slots(Some(64 * GB), Some(5), Some(3)), (3, 3));
        assert_eq!(slots(Some(16 * GB), Some(0), None), (0, 2));
    }
}
