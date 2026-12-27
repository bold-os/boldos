//! The audited system calls of the supervisor (`boldos`) and the lifeboat (`bold-lifeboat`): the one workspace crate
//! with unsafe code; every other member forbids it. macOS only. Moved out of `boldos/src/sys.rs` on 2026-12-12 (decision
//! D3, addendum: audited FFI lives in one crate) and, the rest of it, on 2026-12-20 (the owner: "Bold-sys and no fork"),
//! not copied: `boldos` re-exports these names, so its call sites did not change.
//!
//! - `nix` (2026-12-20) where it has a safe form: posix_spawn with SETEXEC (`exec_spawn`), and signal(3), its unsafe
//!   fn (`catch`).
//! - `rustix` where it has a safe form: kill, kill(pid, 0), kill(-pgid, 0), statvfs.
//! - `rustix::mm::mlock` (an `unsafe fn` in rustix), behind the safe `lock_range` (2026-12-12, the owner approved this one
//!   site for the lifeboat).
//! - The rest is declared by hand below (no `libc` crate as a direct dependency): `sysctlbyname`, `proc_pidinfo`,
//!   `proc_pid_rusage`, and (2026-12-13, the owner: "ffi approved", for the lifeboat's thermal sensor)
//!   `notify_register_check`, `notify_check`, `notify_get_state`, for the zone map sensor `memorystatus_control`,
//!   and (2026-12-13, the owner approved this one call for the lifeboat's demotions) `setpriority`, and (2026-12-18, the
//!   owner: "ffi approved, start the BoldOS lane", for the CPU ledger in `bold-cpu`) `proc_listcoalitions` and
//!   `coalition_info_resource_usage` (the resource coalitions and their counters, exited tasks included), with the host
//!   tick pair `mach_host_self` and `host_statistics(HOST_CPU_LOAD_INFO)` that the ledger closes against, and
//!   (2026-12-20, from boldos) `sysctl` by mib, `localtime_r` and `dlsym` for the private responsibility_* calls. Every
//!   `unsafe` in this crate is in this file, marked
//!   `UNSAFE-REMAINS (b)`: no safe form in std, rustix or nix; the new ones carry a `SAFETY:` comment each. The site list is
//!   `crates/bold-sys/unsafe-sites.txt`; `scripts/rust-safety.sh` checks it.
//!
//! Every buffer the kernel writes is one Rust slice passed with its own length, so the kernel cannot write past it.
//! The non-allocating forms (`sysctl_raw_c`, `kinfo_records`, `exe_path_into`) exist for the lifeboat, whose
//! decide-and-kill loop works in buffers allocated once at start.
//!
//! Struct offsets were checked against the SDK headers with a C probe (Darwin 27): `proc_bsdinfo` is 136 bytes with
//! `pbi_start_tvsec` at 120; `proc_taskinfo` is 96 bytes with `pti_resident_size` at 8. `kinfo_proc`
//! (kern.proc.all) is 648 bytes with `p_starttime` at 0 (i64 sec, i32 usec at 8), `p_stat` at 36, `p_pid` at 40,
//! `p_comm` (17 bytes) at 243, `e_ucred.cr_uid` at 420, `e_ppid` at 560 and `e_pgid` at 564; `struct loadavg` is
//! 24 bytes with `fscale` at 16 (2026-12-11; `kinfo_proc_layout_matches_the_probe` pins them). `proc_regioninfo`
//! (PROC_PIDREGIONINFO = 7) is 96 bytes with `pri_protection` at 0, `pri_address` at 80 and `pri_size` at 88
//! (2026-12-12, the same kind of probe). The coalition layouts (2026-12-18) were read in the xnu source
//! (xnu-12377.121.6, the newest published; the kernel on the dev Mac is newer) and run through a C probe on Darwin 27:
//! `procinfo_coalinfo` is 16 bytes (`coalition_id` at 0, `coalition_type` at 8, `coalition_tasks` at 12),
//! `proc_pidcoalitioninfo` is 40 bytes with the resource coalition id first, `coalition_resource_usage` is 360 bytes
//! in the source (45 u64 slots) and the live kernel wrote 50 slots, the extra ones after `cpu_cycles`; `host_cpu_load_info`
//! is four u32 (user 0, system 1, idle 2, nice 3). `coalition_layouts_match_the_probe` pins them.

// The one `allow(unsafe_code)` in the crate (Cargo.toml denies it everywhere else).
#![allow(unsafe_code)]
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

/// Lock a daemon's code and stack in RAM at start (safe code; the one call it makes is `lock_range` below).
pub mod memlock;

pub const SIGHUP: c_int = 1;
pub const SIGINT: c_int = 2;
pub const SIGKILL: c_int = 9;
pub const SIGSTOP: c_int = 17;
pub const SIGCONT: c_int = 19;
pub const SIGTERM: c_int = 15;
const EINVAL: i32 = 22;
const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PIDTASKINFO: c_int = 4;
const PROC_PIDPATHINFO: c_int = 11;
const PROC_PIDREGIONINFO: c_int = 7;
const PROC_PIDTHREADINFO: c_int = 5;
const PROC_PIDLISTTHREADS: c_int = 6;
/// MAXPATHLEN on macOS: the largest path `PROC_PIDPATHINFO` writes (with its NUL).
pub const PATH_MAX: usize = 1024;

extern "C" {
    fn sysctlbyname(name: *const c_char, oldp: *mut c_void, oldlenp: *mut usize, newp: *mut c_void, newlen: usize) -> c_int;
    fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, size: c_int) -> c_int;
    fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    // libnotify (`<notify.h>`, libsystem_notify): the thermal pressure level (2026-12-13, the owner: "ffi approved").
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_check(token: c_int, check: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state64: *mut u64) -> u32;
    // The memorystatus syscall (`<sys/kern_memorystatus.h>`, private in the SDK; libsystem_kernel exports it): the
    // zone map (2026-12-13, the owner: "ffi approved").
    fn memorystatus_control(command: u32, pid: i32, flags: u32, buffer: *mut c_void, buffersize: usize) -> c_int;
    // setpriority(2) with PRIO_DARWIN_PROCESS: the lifeboat's demotion and its lift (2026-12-13, the owner approved this
    // one call: `setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG)` and `setpriority(PRIO_DARWIN_PROCESS, pid, 0)`).
    fn setpriority(which: c_int, who: u32, prio: c_int) -> c_int;
    // The resource coalitions (`libsystem_kernel`, private: no public header; the layouts are in xnu `bsd/sys/proc_info.h`,
    // `osfmk/mach/coalition.h` and `libsyscall/wrappers/coalition.c`) for the CPU ledger (2026-12-18, the owner: "ffi
    // approved, start the BoldOS lane"). `proc_listcoalitions` lists them; `coalition_info_resource_usage` reads one's
    // counters, the CPU of its exited tasks included.
    fn proc_listcoalitions(flavor: c_int, coaltype: c_int, buffer: *mut c_void, buffersize: c_int) -> c_int;
    fn coalition_info_resource_usage(cid: u64, cru: *mut c_void, sz: usize) -> c_int;
    // The host tick pair (`<mach/mach_host.h>`, public): the busy ticks that the ledger's total is measured against.
    // Counted under the same approval as the coalition calls (docs/decisions.md, 2026-12-18).
    fn mach_host_self() -> u32;
    fn host_statistics(host: u32, flavor: c_int, info: *mut c_void, count: *mut u32) -> c_int;
    // Moved from boldos/src/sys.rs on 2026-12-20 (boldos holds no unsafe since): sysctl by numeric mib
    // (KERN_PROCARGS2), local time, and dlsym for the private responsibility_* calls.
    fn sysctl(name: *mut c_int, namelen: u32, oldp: *mut c_void, oldlenp: *mut usize, newp: *mut c_void, newlen: usize) -> c_int;
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

// ── signals (rustix: no unsafe) ─────────────────────────────────────────────────────────────────

/// kill(2). Ok(()) or the errno.
/// A pid > 0 is that process; a pid < -1 is the process group -pid (rustix `kill_process` /
/// `kill_process_group`: the same kill(2)). The pids are not our children, so std's `Child::kill` does
/// not apply. Narrower than the raw call on purpose, and no caller passed these: pid 0 (our own
/// group) and pid -1 (every process we may signal) are EINVAL, and so is a signal number with no
/// name (0 included: `alive` is the existence probe).
pub fn send_signal(pid: i32, sig: i32) -> Result<(), i32> {
    use rustix::process::{kill_process, kill_process_group, Pid, Signal};
    let sig = Signal::from_named_raw(sig).ok_or(EINVAL)?;
    let r = match pid {
        p if p > 0 => kill_process(Pid::from_raw(p).ok_or(EINVAL)?, sig),
        p if p < -1 => kill_process_group(p.checked_neg().and_then(Pid::from_raw).ok_or(EINVAL)?, sig),
        _ => return Err(EINVAL),
    };
    r.map_err(rustix::io::Errno::raw_os_error)
}
/// Is the pid alive (EPERM counts: it exists, it is not ours)? kill(pid, 0) through rustix.
pub fn alive(pid: i32) -> bool {
    use rustix::process::{test_kill_process, Pid};
    let Some(p) = (pid > 1).then(|| Pid::from_raw(pid)).flatten() else { return false };
    match test_kill_process(p) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    }
}
/// Does any process still belong to the process group `pgid`? kill(-pgid, 0) through rustix. EPERM
/// counts as yes (a member exists that we may not signal). Never true for 0 or 1 (our own group, init).
pub fn group_alive(pgid: i32) -> bool {
    use rustix::process::{test_kill_process_group, Pid};
    let Some(p) = (pgid > 1).then(|| Pid::from_raw(pgid)).flatten() else { return false };
    match test_kill_process_group(p) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    }
}
/// The process group of this process (getpgrp).
pub fn own_pgid() -> i32 {
    rustix::process::getpgrp().as_raw_nonzero().get()
}
/// The effective uid (geteuid), through rustix.
pub fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

// ── disk (rustix: no unsafe) ────────────────────────────────────────────────────────────────────

/// Free bytes for an unprivileged writer on the volume holding `path` (`statvfs`: `f_bavail * f_frsize`), or None.
/// A `&CStr` path is passed to the kernel as is: no allocation.
pub fn free_bytes(path: &CStr) -> Option<u64> {
    let st = rustix::fs::statvfs(path).ok()?;
    Some(st.f_bavail.saturating_mul(st.f_frsize))
}

/// (free, total) bytes of the volume holding `path` (`statvfs`: `f_bavail` and `f_blocks`, times `f_frsize`), or
/// None. `boldos room` reads the data volume with it (R1.8).
pub fn disk_space(path: &CStr) -> Option<(u64, u64)> {
    let st = rustix::fs::statvfs(path).ok()?;
    Some((st.f_bavail.saturating_mul(st.f_frsize), st.f_blocks.saturating_mul(st.f_frsize)))
}

// ── sysctl by name ──────────────────────────────────────────────────────────────────────────────

/// sysctlbyname(name) into `buf`: the byte count written, or None. The one `sysctlbyname` site (docs/parts/logging.md
/// section 9), so a new sysctl adds no unsafe block. A `&CStr` name (a `c"..."` literal) needs no allocation.
pub fn sysctl_raw_c(name: &CStr, buf: &mut [u8]) -> Option<usize> {
    let mut len = buf.len();
    // UNSAFE-REMAINS (b): sysctlbyname(3); rustix has no sysctl, std none. The buffer and its length
    // are one Rust slice, so the kernel cannot write past it. Listed in unsafe-sites.txt.
    let r = unsafe { sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast::<c_void>(), &raw mut len, std::ptr::null_mut(), 0) };
    (r == 0 && len <= buf.len()).then_some(len)
}

/// `sysctl_raw_c` for a Rust string name (allocates the C string).
pub fn sysctl_raw(name: &str, buf: &mut [u8]) -> Option<usize> {
    let name = CString::new(name).ok()?;
    sysctl_raw_c(&name, buf)
}

/// A C int (4 bytes) or 64-bit int sysctl, as i64, from the bytes the kernel wrote.
fn int_of(b: &[u8; 8], n: usize) -> Option<i64> {
    match n {
        4 => Some(i64::from(i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))),
        8 => Some(i64::from_ne_bytes(*b)),
        _ => None,
    }
}

/// A sysctl that is a C int (4 bytes) or a 64-bit int, as i64.
pub fn sysctl_int(name: &str) -> Option<i64> {
    let mut b = [0u8; 8];
    let n = sysctl_raw(name, &mut b)?;
    int_of(&b, n)
}

/// `sysctl_int` for a `&CStr` name: no allocation.
pub fn sysctl_int_c(name: &CStr) -> Option<i64> {
    let mut b = [0u8; 8];
    let n = sysctl_raw_c(name, &mut b)?;
    int_of(&b, n)
}

/// The kernel's major version (`kern.osrelease`: 21 is macOS 12, 24 is 15, 25 is 26), or None.
pub fn darwin_major() -> Option<u32> {
    let mut b = [0u8; 32];
    let n = sysctl_raw_c(c"kern.osrelease", &mut b)?;
    std::str::from_utf8(b.get(..n)?).ok()?.split('.').next()?.parse().ok()
}

/// `vm.swapusage` (`xsw_usage`: total, avail, used as u64, then the page size): (total, avail) bytes, or None.
pub fn swap_usage() -> Option<(u64, u64)> {
    let mut b = [0u8; 32];
    (sysctl_raw_c(c"vm.swapusage", &mut b)? >= 16).then_some(())?;
    Some((u64::from_ne_bytes(b[0..8].try_into().ok()?), u64::from_ne_bytes(b[8..16].try_into().ok()?)))
}

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical (0 when it cannot be read).
pub fn vm_pressure_level() -> i32 {
    sysctl_int_c(c"kern.memorystatus_vm_pressure_level").map_or(0, |l| i32::try_from(l).unwrap_or(0))
}

/// The percent of RAM the VM can hand out without compressing or swapping, from page counts: free + speculative +
/// purgeable + file-backed (external) + reusable pages, over all pages. Saturating, clamped to 0-100; 0 total pages
/// reads 0.
///
/// Why: `kern.memorystatus_level` is not a gauge. On the test Mac (16 GB, macOS 27.0) one process growing 1 GB every 3 s
/// from 2 to 13 GB left the level at 91 the whole way while free pages fell to about 0, then it jumped to 37 at
/// exhaustion. This number fell 74, 68, 61, 55, 49, 43, 36, 30, 24, 18, 11, 9, 5 on the same run.
pub fn avail_pct(free: u64, spec: u64, purgeable: u64, external: u64, reusable: u64, total_pages: u64) -> u8 {
    let avail = free.saturating_add(spec).saturating_add(purgeable).saturating_add(external).saturating_add(reusable);
    let pct = avail.saturating_mul(100).checked_div(total_pages).unwrap_or(0).min(100);
    u8::try_from(pct).unwrap_or(100)
}

/// The two memory readings: `level` is `kern.memorystatus_level`, `vm` is `avail_pct` from the page counts. Either is
/// None when its sysctls cannot be read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemAvail {
    pub level: Option<u8>,
    pub vm: Option<u8>,
}

impl MemAvail {
    /// The lower of the two; one alone when the other is missing; None when both are. This is `gate`; see `emergency`.
    pub fn effective(&self) -> Option<u8> {
        match (self.level, self.vm) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// For an early, harmless decision (the lifeboat's runaway gate): the min of the two. Early is fine there.
    pub fn gate(&self) -> Option<u8> {
        self.effective()
    }

    /// For a decision that acts (the lifeboat's act, critical and clear; the guard's shed and release): the min of the
    /// two only while the kernel says it is compressing or swapping now (`kern.memorystatus_vm_pressure_level` >= 2),
    /// else the level alone. `kernel_level` 0 means unreadable: the level alone (never toward killing).
    ///
    /// Why both halves: the level is a cliff (91 until RAM was gone on the test Mac, then 37), and the page count overstates
    /// pressure on a box with idle anonymous memory (a busy 64 GB Mac rests at 34 with the level at 76 and pressure 1).
    /// On the test Mac's ramp the pressure level stayed 1 until exhaustion and read 2 from the first sample after it.
    pub fn emergency(&self, kernel_level: i32) -> Option<u8> {
        if kernel_level >= 2 {
            self.effective()
        } else {
            self.level
        }
    }
}

/// Read both memory percents through `sysctl_int_c` (no allocation). A missing page-count sysctl makes `vm` None, so
/// the caller falls back to the level alone, never to 100.
pub fn mem_avail() -> MemAvail {
    let u = |n: &CStr| sysctl_int_c(n).and_then(|v| u64::try_from(v).ok());
    let level = u(c"kern.memorystatus_level").map(|v| u8::try_from(v.min(100)).unwrap_or(100));
    let vm = (|| {
        let page = u(c"hw.pagesize").filter(|p| *p > 0)?;
        let total = u(c"hw.memsize")?.checked_div(page)?;
        Some(avail_pct(
            u(c"vm.page_free_count")?,
            u(c"vm.page_speculative_count")?,
            u(c"vm.page_purgeable_count")?,
            u(c"vm.page_pageable_external_count")?,
            u(c"vm.page_reusable_count")?,
            total,
        ))
    })();
    MemAvail { level, vm }
}

/// load1 from `vm.loadavg` (`struct loadavg`: three u32 fixed-point averages, then an i64 `fscale` at 16).
pub fn load1() -> f64 {
    loadavg1().unwrap_or(0.0)
}

/// `load1`, or None when `vm.loadavg` cannot be read (so a caller can tell "unreadable" from "idle").
pub fn loadavg1() -> Option<f64> {
    let mut b = [0u8; 24];
    if sysctl_raw_c(c"vm.loadavg", &mut b) != Some(24) {
        return None;
    }
    let (Ok(l0), Ok(fs)) = (<[u8; 4]>::try_from(&b[0..4]), <[u8; 8]>::try_from(&b[16..24])) else { return None };
    let fscale = i64::from_ne_bytes(fs);
    (fscale > 0).then(|| f64::from(u32::from_ne_bytes(l0)) / fscale as f64)
}

// ── libproc ─────────────────────────────────────────────────────────────────────────────────────

/// `proc_pidinfo(pid, flavor, arg)` into `buf`: the byte count the kernel returned (0 for PROC_PIDPATHINFO, which
/// fills the buffer with a C string and returns 0), or None (the pid is gone, or the call failed). The one
/// libproc info site: every flavor goes through it, and each caller checks the size it expects. `arg` is 0 for
/// every flavor but PROC_PIDREGIONINFO (an address) and PROC_PIDTHREADINFO (a thread handle): the kernel only
/// compares either, it never dereferences it.
fn proc_info_raw(pid: i32, flavor: c_int, arg: u64, buf: &mut [u8]) -> Option<usize> {
    let size = c_int::try_from(buf.len()).ok()?;
    // UNSAFE-REMAINS (b): libproc proc_pidinfo (PROC_PIDTBSDINFO, PROC_PIDTASKINFO, PROC_PIDPATHINFO,
    // PROC_PIDREGIONINFO, PROC_PIDLISTFDS); no safe form in std or rustix. Listed in unsafe-sites.txt.
    let r = unsafe { proc_pidinfo(pid, flavor, arg, buf.as_mut_ptr().cast::<c_void>(), size) };
    usize::try_from(r).ok().filter(|&n| n <= buf.len())
}

/// `proc_bsdinfo` (136 bytes), or None.
fn bsd_info(pid: i32) -> Option<[u8; 136]> {
    let mut buf = [0u8; 136];
    (proc_info_raw(pid, PROC_PIDTBSDINFO, 0, &mut buf)? == 136).then_some(buf)
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(o..o.checked_add(8)?)?.try_into().ok()?))
}

/// The process start time in microseconds since the epoch (`proc_bsdinfo`), or None if gone.
/// This is the identity half of a pid record: a pid alone can be reused (umami-pg, section D).
pub fn start_time_us(pid: i32) -> Option<u64> {
    let buf = bsd_info(pid)?;
    // pbi_status at offset 4; SZOMB = 5. A zombie is not a running process.
    if u32_at(&buf, 4)? == 5 {
        return None;
    }
    let sec = u64_at(&buf, 120)?;
    let usec = u64_at(&buf, 128)?;
    Some(sec.saturating_mul(1_000_000).saturating_add(usec))
}
/// The identity of `pid` in one `proc_bsdinfo` read: (start time in microseconds, effective uid `pbi_uid` at
/// offset 20), or None when it is gone or a zombie. The lifeboat re-checks both before every signal.
pub fn identity(pid: i32) -> Option<(u64, u32)> {
    let buf = bsd_info(pid)?;
    if u32_at(&buf, 4)? == 5 {
        return None;
    }
    let sec = u64_at(&buf, 120)?;
    let usec = u64_at(&buf, 128)?;
    Some((sec.saturating_mul(1_000_000).saturating_add(usec), u32_at(&buf, 20)?))
}
/// The parent pid of `pid` (`proc_bsdinfo`), or None.
pub fn ppid_of(pid: i32) -> Option<i32> {
    let buf = bsd_info(pid)?;
    Some(u32_at(&buf, 16)? as i32)
}
/// The short command name of `pid` (`proc_bsdinfo` `pbi_comm`, 16 bytes at offset 48), or None.
pub fn comm_of(pid: i32) -> Option<String> {
    let buf = bsd_info(pid)?;
    let c = buf.get(48..64)?;
    let n = c.iter().position(|b| *b == 0).unwrap_or(16);
    Some(String::from_utf8_lossy(c.get(..n)?).into())
}
/// `pbi_flags` of `pid` (`proc_bsdinfo`, offset 0), or None. `guard::is_marked_kill` reads the process-control bits.
pub fn pbi_flags(pid: i32) -> Option<u32> {
    let buf = bsd_info(pid)?;
    u32_at(&buf, 0)
}
/// Resident memory in bytes (`proc_taskinfo`), or None.
pub fn rss_bytes(pid: i32) -> Option<u64> {
    let mut buf = [0u8; 96];
    (proc_info_raw(pid, PROC_PIDTASKINFO, 0, &mut buf)? == 96).then_some(())?;
    u64_at(&buf, 8)
}
/// The thread count of `pid` (`proc_taskinfo` `pti_threadnum`, an i32 at offset 84 of the 96 bytes; checked with a C
/// probe against the Darwin 27 SDK on 2026-12-12), or None (gone, or the caller may not look: as non-root, another
/// uid's process). The same libproc site as `rss_bytes`: no new FFI.
pub fn thread_count(pid: i32) -> Option<u32> {
    let mut buf = [0u8; 96];
    (proc_info_raw(pid, PROC_PIDTASKINFO, 0, &mut buf)? == 96).then_some(())?;
    u32_at(&buf, 84)
}
/// What the lifeboat's demotion rules read from `proc_taskinfo` (96 bytes; checked with a C probe against the Darwin
/// 27 SDK on 2026-12-13: `pti_threadnum` at 84, `pti_numrunning` at 88, `pti_priority` at 92).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskInfo {
    pub threads: u32,
    /// Threads runnable now (a starved but runnable spinner still counts).
    pub running: u32,
    /// The task's base priority: 4 (`MAXPRI_THROTTLE`) while `PRIO_DARWIN_BG` is set on it.
    pub priority: i32,
}

/// `proc_taskinfo` of `pid`, or None (gone, or the caller may not look). The same libproc site: no new FFI.
pub fn task_info(pid: i32) -> Option<TaskInfo> {
    let mut buf = [0u8; 96];
    (proc_info_raw(pid, PROC_PIDTASKINFO, 0, &mut buf)? == 96).then_some(())?;
    Some(TaskInfo { threads: u32_at(&buf, 84)?, running: u32_at(&buf, 88)?, priority: u32_at(&buf, 92)? as i32 })
}

/// The base priority of `pid`'s first thread (`PROC_PIDLISTTHREADS` for its handle, then `PROC_PIDTHREADINFO`:
/// `proc_threadinfo` is 112 bytes with `pth_priority` at 40, the same probe), or None. The same libproc site.
pub fn main_thread_priority(pid: i32) -> Option<i32> {
    let mut tid = [0u8; 8];
    (proc_info_raw(pid, PROC_PIDLISTTHREADS, 0, &mut tid)? >= 8).then_some(())?;
    let handle = u64::from_ne_bytes(tid);
    let mut buf = [0u8; 112];
    (proc_info_raw(pid, PROC_PIDTHREADINFO, handle, &mut buf)? == 112).then_some(())?;
    Some(u32_at(&buf, 40)? as i32)
}

/// The priority at or below which a task or thread is in the background band (`MAXPRI_THROTTLE`).
pub const BACKGROUND_PRIORITY: i32 = 4;

/// Is `pid` in the background band already (`PRIO_DARWIN_BG`, App Nap, `taskpolicy -b`)? The task's base priority is 4
/// while `PRIO_DARWIN_BG` is set on it (measured with a C probe on a dev Mac, 2026-12-13: 20, then 4, then 20 again after
/// the lift). A child forked while its parent was in the background inherits it per thread, so its first thread's base
/// priority counts too (the owner's reaper measured that on 2026-11-20). None: neither could be read.
pub fn is_background(pid: i32) -> Option<bool> {
    let task = task_info(pid).map(|t| t.priority);
    if task.is_some_and(|p| p <= BACKGROUND_PRIORITY) {
        return Some(true);
    }
    match main_thread_priority(pid) {
        Some(p) => Some(p <= BACKGROUND_PRIORITY),
        None => task.map(|_| false),
    }
}

/// `PRIO_DARWIN_PROCESS` and `PRIO_DARWIN_BG` (`<sys/resource.h>`; the probe printed 4 and 0x1000).
const PRIO_DARWIN_PROCESS: c_int = 4;
const PRIO_DARWIN_BG: c_int = 0x1000;

/// Move `pid` into the background band (`on`: lowest CPU priority, the efficiency cores, throttled disk I/O) or back
/// out of it (`setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG | 0)`). Ok(()) or the errno (ESRCH 3: gone; EPERM 1:
/// another uid and not root). Refuses pid 0 and 1 (EINVAL), like the signals. The caller re-checks the identity first.
pub fn set_background(pid: i32, on: bool) -> Result<(), i32> {
    let who = u32::try_from(pid).ok().filter(|p| *p > 1).ok_or(EINVAL)?;
    let prio = if on { PRIO_DARWIN_BG } else { 0 };
    // UNSAFE-REMAINS (b): setpriority(2) with PRIO_DARWIN_PROCESS; rustix's setpriority_process sets PRIO_PROCESS (a
    // nice value) only, and std has no form. Integers in, an int out: no pointer crosses. Approved by the owner 2026-12-13
    // (the one site for the lifeboat's demotions).
    let r = unsafe { setpriority(PRIO_DARWIN_PROCESS, who, prio) };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(EINVAL))
    }
}

/// The open file descriptors of `pid` (`PROC_PIDLISTFDS`: one 8-byte `proc_fdinfo` per descriptor) into `buf`: the
/// count, or None. The kernel fills at most `buf.len() / 8` entries, so a count equal to that means "at least". A
/// pid that does not exist reads None or 0 (the kernel returns 0 bytes for it on Darwin 27).
/// The same libproc site: no new FFI, no allocation.
pub fn fd_count_into(pid: i32, buf: &mut [u8]) -> Option<usize> {
    Some(proc_info_raw(pid, PROC_PIDLISTFDS, 0, buf)? / 8)
}
/// `kern.ipc.mbstat` (`struct mbstat`, u32 fields: m_mbufs 0, m_clusters 4, m_spare 8, m_clfree 12, m_drops 16,
/// m_wait 20, m_drain 24): (m_drops, m_wait), what `netstat -m` prints as "requests for memory denied" and
/// "delayed" (checked against `netstat -m` on 2026-12-12: 584 bytes, m_drops 1983 = "1983 requests ... denied").
pub fn mbuf_denied() -> Option<(u32, u32)> {
    let mut b = [0u8; 1024];
    let n = sysctl_raw_c(c"kern.ipc.mbstat", &mut b)?;
    let b = b.get(..n)?;
    Some((u32_at(b, 16)?, u32_at(b, 20)?))
}
/// The full path of the executable image of `pid` (`PROC_PIDPATHINFO`, what `proc_pidpath` calls) written into
/// `buf` (at least `PATH_MAX` bytes is enough): the length without the NUL, or None when the pid is gone, the caller
/// may not look, or the text is not an absolute path. No allocation.
pub fn exe_path_into(pid: i32, buf: &mut [u8]) -> Option<usize> {
    buf.fill(0);
    proc_info_raw(pid, PROC_PIDPATHINFO, 0, buf)?;
    let end = buf.iter().position(|c| *c == 0)?;
    (end > 0 && buf.first() == Some(&b'/')).then_some(end)
}
/// The full path of the executable image of `pid` (`PROC_PIDPATHINFO`), or None. No process is spawned.
pub fn exe_path(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    let end = exe_path_into(pid, &mut buf)?;
    Some(String::from_utf8_lossy(buf.get(..end)?).into_owned())
}

/// One VM region of a process (`proc_regioninfo`): its start, its length in bytes and its protection
/// (`pri_protection`: 1 read, 2 write, 4 execute).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: usize,
    pub len: usize,
    pub prot: u32,
}

impl Region {
    /// One past the last byte (saturating).
    pub fn end(&self) -> usize {
        self.start.saturating_add(self.len)
    }
    pub fn contains(&self, addr: usize) -> bool {
        addr >= self.start && addr < self.end()
    }
}

/// The VM region of `pid` that holds `addr` (`proc_pidinfo(PROC_PIDREGIONINFO)`, through the one libproc site), or
/// None: the pid is gone, the caller may not look, or no region holds `addr` (the kernel returns the NEXT region then;
/// that one is refused here). No allocation.
pub fn region_of(pid: i32, addr: usize) -> Option<Region> {
    let mut buf = [0u8; 96];
    (proc_info_raw(pid, PROC_PIDREGIONINFO, u64::try_from(addr).ok()?, &mut buf)? == 96).then_some(())?;
    let r = Region {
        start: usize::try_from(u64_at(&buf, 80)?).ok()?,
        len: usize::try_from(u64_at(&buf, 88)?).ok()?,
        prot: u32_at(&buf, 0)?,
    };
    r.contains(addr).then_some(r)
}

/// `hw.pagesize` (16384 on Apple silicon, 4096 on Intel), or None.
pub fn page_size() -> Option<usize> {
    sysctl_int_c(c"hw.pagesize").and_then(|v| usize::try_from(v).ok()).filter(|p| p.is_power_of_two())
}

/// mlock(2) on `[addr, addr + len)`: wire those pages of this process in RAM, so they are never paged out. Ok(()) or
/// the errno (ENOMEM 12: part of the range is not mapped, or the wired limit is reached; EPERM 1: not allowed; EINVAL
/// 22: the range wraps). macOS rounds `addr` down and `addr + len` up to pages. mlockall(2) is not an option: macOS
/// returns ENOSYS (78) for it. Nothing ever unlocks; the pages stay wired until the process exits.
///
/// Why this safe fn is sound for any input: mlock(2) is a VM call on the address range. The kernel looks the range up
/// in this task's map and wires the pages it finds (faulting them in); it never reads or writes the bytes through
/// the pointer in user space, and it changes no page's contents or protection. A range that is not mapped returns
/// ENOMEM; a range that wraps returns EINVAL. So no Rust object is read, written, freed or aliased by any call, which
/// is the only way it could break memory safety. rustix marks `mlock` `unsafe fn` and asks that the range be valid to
/// read with the pointer's provenance; that is stricter than the system call needs (it holds for the lifeboat's
/// calls, which pass only regions mapped in this process: its text and its stack, from `region_of`). The address is
/// turned into a pointer with `with_exposed_provenance_mut`, as the lifeboat's addresses come from `as usize` casts of
/// real pointers.
pub fn lock_range(addr: usize, len: usize) -> Result<(), i32> {
    let p = std::ptr::with_exposed_provenance_mut::<c_void>(addr);
    // UNSAFE-REMAINS (b): mlock(2), rustix::mm::mlock is an `unsafe fn` and std has no form. Sound as above: the
    // kernel never dereferences the range. Approved by the owner 2026-12-12 (the one site this raised the ceiling for).
    let r = unsafe { rustix::mm::mlock(p, len) };
    r.map_err(rustix::io::Errno::raw_os_error)
}

// ── the process table (kern.proc.all) ───────────────────────────────────────────────────────────

/// One row of the process table (`kern.proc.all`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub uid: u32,
    /// `p_stat`: 1 SIDL, 2 SRUN, 3 SSLEEP, 4 SSTOP, 5 SZOMB.
    pub stat: u8,
    /// `p_starttime`, microseconds since the epoch.
    pub start_us: u64,
    /// `p_comm`: the short name (at most 16 bytes).
    pub comm: String,
}

/// One `kinfo_proc` record, copied out without allocation (the lifeboat's form of `ProcRow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KinfoRec {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub uid: u32,
    pub stat: u8,
    pub start_us: u64,
    /// `p_comm`, NUL-padded (17 bytes in the kernel; the last is always NUL).
    pub comm: [u8; 17],
}

impl KinfoRec {
    /// The short name, up to its first NUL.
    pub fn comm_bytes(&self) -> &[u8] {
        let n = self.comm.iter().position(|b| *b == 0).unwrap_or(self.comm.len());
        self.comm.get(..n).unwrap_or(&[])
    }
}

pub const KINFO_PROC_SIZE: usize = 648;

fn kinfo_one(r: &[u8]) -> Option<KinfoRec> {
    let i32_at = |o: usize| u32_at(r, o).map(|v| v as i32);
    let pid = i32_at(40)?;
    if pid <= 0 {
        return None;
    }
    let sec = i64::from_ne_bytes(r.get(0..8)?.try_into().ok()?);
    let usec = i32_at(8)?;
    let comm: [u8; 17] = r.get(243..260)?.try_into().ok()?;
    Some(KinfoRec {
        pid,
        ppid: i32_at(560)?,
        pgid: i32_at(564)?,
        uid: u32_at(r, 420)?,
        stat: *r.get(36)?,
        start_us: u64::try_from(sec).unwrap_or(0).saturating_mul(1_000_000).saturating_add(u64::try_from(usec).unwrap_or(0)),
        comm,
    })
}

/// The `kinfo_proc` records in `buf` (a whole number of 648-byte records), without allocation. A short trailing
/// record is ignored. A record with pid 0 (an empty slot) is skipped.
pub fn kinfo_records(buf: &[u8]) -> impl Iterator<Item = KinfoRec> + '_ {
    buf.as_chunks::<KINFO_PROC_SIZE>().0.iter().filter_map(|r| kinfo_one(r))
}

/// The `kinfo_proc` records in `buf` as `ProcRow`s (see `kinfo_records`).
pub fn parse_kinfo(buf: &[u8]) -> Vec<ProcRow> {
    kinfo_records(buf)
        .map(|k| ProcRow {
            pid: k.pid,
            ppid: k.ppid,
            pgid: k.pgid,
            uid: k.uid,
            stat: k.stat,
            start_us: k.start_us,
            comm: String::from_utf8_lossy(k.comm_bytes()).into_owned(),
        })
        .collect()
}

/// `kern.proc.all` into a buffer the caller owns: the byte count, or None (the buffer is too small, or the sysctl
/// failed). No allocation.
pub fn proc_table_into(buf: &mut [u8]) -> Option<usize> {
    sysctl_raw_c(c"kern.proc.all", buf)
}

/// Every process (`sysctlbyname("kern.proc.all")`), or None when the sysctl fails (it does not wait for a
/// process slot, unlike the `ps` it replaces). The buffer grows from 2 MiB to 64 MiB while the kernel says it
/// is too small; a box holds about 600 bytes per process.
pub fn proc_table() -> Option<Vec<ProcRow>> {
    let mut size = 2usize << 20;
    while size <= 64 << 20 {
        let mut buf = vec![0u8; size];
        if let Some(n) = proc_table_into(&mut buf) {
            return Some(parse_kinfo(buf.get(..n)?));
        }
        size = size.saturating_mul(4);
    }
    None
}

// ── rusage ──────────────────────────────────────────────────────────────────────────────────────

/// What the guard, the lifeboat and the resource ledger read from `proc_pid_rusage` (flavor 6, `RUSAGE_INFO_V6`; its
/// first 20 fields are the V2 ones, so every field a caller had before is the same number).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Usage {
    /// `ri_phys_footprint`: the number Activity Monitor, `footprint`, the OOM reaper and box-resources use.
    /// RSS leaves out compressed pages: Parakeet showed 13 MB RSS against a 15 GB footprint (2026-11-04).
    pub footprint: u64,
    /// `ri_diskio_byteswritten`: bytes this process has written to disk since it started (v2 and later).
    pub disk_written: u64,
    /// `ri_diskio_bytesread`: bytes this process has read from disk since it started (v2 and later).
    pub disk_read: u64,
    /// `ri_child_elapsed_abstime` (v1): the run time of the children this process has reaped. It grows when a
    /// short-lived child is waited for, so a change shows that the process reaped children (the disk counters
    /// of those children are gone). Mach absolute time units: use it as a weight, not as seconds.
    pub child_elapsed: u64,
    /// `ri_user_time + ri_system_time + ri_child_user_time + ri_child_system_time`, in Mach absolute time units
    /// (`hw.tbfrequency` ticks per second): this process's CPU plus that of the children it reaped, so a tree's
    /// sum does not lose a short-lived child once it is reaped (and does not count it twice before).
    pub cpu_ticks: u64,
    /// `ri_user_time + ri_system_time` alone: this process's own CPU, without the children it reaped (the
    /// lifeboat's one-core spin rule: a parent that waits for many short children is not spinning).
    pub own_cpu_ticks: u64,
    /// `ri_logical_writes` (v4): bytes this process dirtied, by the process that caused the write (not the one that
    /// flushed it). 0 when the kernel answered only the V2 flavor (`v6` false).
    pub logical_writes: u64,
    /// `ri_energy_nj` (v6): the CPU energy of this process, nanojoules. 0 when `v6` is false.
    pub energy_nj: u64,
    /// True when the kernel answered flavor 6, so the two fields above are real readings and not zeros.
    pub v6: bool,
}

/// The u64 slots of `rusage_info_v6` that `usage` reads (xnu `bsd/sys/resource.h`, and the dev Mac's SDK header): a
/// 16-byte uuid, then user time (index 2), system time 3, pkg idle wakeups 4, interrupt wakeups 5, pageins 6, wired 7,
/// resident 8, phys_footprint 9, start 10, exit 11; v1 adds the child_* fields (child user 12, child system 13, child
/// elapsed 17); v2 adds diskio_bytesread 18 and diskio_byteswritten 19; v3 adds nine QoS and service times (20..=28); v4
/// adds logical_writes 29, lifetime max footprint 30, instructions 31, cycles 32, billed and serviced energy 33 and 34,
/// interval max footprint 35 and runnable time 36; v5 adds flags 37; v6 adds the P-core times 38 and 39, P-core
/// instructions and cycles 40 and 41, energy_nj 42 and penergy_nj 43, and more up to the end (the SDK's struct is a
/// little over 464 bytes). The buffer is 512 bytes.
const RUSAGE_WORDS: usize = 64;

/// A `Usage` from the u64 words a `proc_pid_rusage` call filled (the V2 words are at the same indexes in V6).
fn usage_of(b: &[u64; RUSAGE_WORDS], v6: bool) -> Usage {
    let cpu = b[2].saturating_add(b[3]).saturating_add(b[12]).saturating_add(b[13]);
    let own = b[2].saturating_add(b[3]);
    Usage {
        footprint: b[9],
        disk_written: b[19],
        disk_read: b[18],
        child_elapsed: b[17],
        cpu_ticks: cpu,
        own_cpu_ticks: own,
        logical_writes: if v6 { b[29] } else { 0 },
        energy_nj: if v6 { b[42] } else { 0 },
        v6,
    }
}

/// `proc_pid_rusage(pid, RUSAGE_INFO_V6)`, or None. The V2 fields sit at the same offsets in V6 (see `RUSAGE_WORDS`),
/// so a caller that read V2 before gets the same numbers. A kernel that does not know flavor 6 answers EINVAL; the same
/// call is then made once with flavor 2 and `v6` is false. Any other failure (a pid that is gone, another uid) is None
/// at once: it is not retried, so an unreadable process costs one call, as before.
pub fn usage(pid: i32) -> Option<Usage> {
    const RUSAGE_INFO_V2: c_int = 2;
    const RUSAGE_INFO_V6: c_int = 6;
    let mut buf = [0u64; RUSAGE_WORDS];
    // UNSAFE-REMAINS (b): libproc proc_pid_rusage; no safe form in std or rustix.
    // Listed in unsafe-sites.txt.
    // SAFETY: `pid` and the flavor are integers (an unknown pid is ESRCH, an unknown flavor EINVAL). The buffer is one
    // Rust array of 512 bytes: the kernel copies out the size of the flavor's struct (`rusage_info_v6` is a little over
    // 464 bytes in the SDK, V2 160), which is below 512, writes nothing past it and keeps no pointer after the call.
    let (r, v6) = unsafe {
        let ptr = buf.as_mut_ptr().cast::<c_void>();
        let r = proc_pid_rusage(pid, RUSAGE_INFO_V6, ptr);
        if r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(EINVAL) {
            (proc_pid_rusage(pid, RUSAGE_INFO_V2, ptr), false)
        } else {
            (r, r == 0)
        }
    };
    if r != 0 {
        return None;
    }
    Some(usage_of(&buf, v6))
}

/// `hw.tbfrequency`: Mach absolute time ticks per second (24 MHz on Apple silicon, 1 GHz on Intel), or None.
pub fn timebase_hz() -> Option<u64> {
    sysctl_int_c(c"hw.tbfrequency").and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0)
}

// ── resource coalitions and the host's busy ticks (the CPU ledger, `bold-cpu`) ───────────────────
//
// launchd puts each job and app in a resource coalition of its own, a forked child inherits its parent's, and the
// kernel itself and launchd share coalition 1. A coalition's counters include the tasks that already EXITED, which
// no per-process read can give. Measured on the dev Mac (macOS 27, 2026-12-18): a normal user reads every coalition (the
// kernel makes no privilege check: `coalition_info` has "TODO: priv check?" in xnu `sys_coalition.c`), and the sum of
// the CPU by effective QoS over all coalitions was 95.9 to 99.2 % of the host's busy ticks over five 30 s windows with no
// coalition born or reaped. `cpu_time` (slot 3) is the scheduler ledger clock and ran 82.6 to 97.3 % in the same
// windows: the host ticks and `proc_pid_rusage` use the recount clock, and so does `cpu_time_eqos` (CPU by effective
// QoS, exited tasks included), so the ledger uses that sum and keeps slot 3 only as a fallback.
//
// Layouts (xnu-12377.121.6 source, then a C probe and a live run on Darwin 27, 2026-12-18):
// - `proc_listcoalitions(LISTCOALITIONS_SINGLE_TYPE = 2, COALITION_TYPE_RESOURCE = 0, buf, size)` fills 16-byte
//   `procinfo_coalinfo` records (`u64 coalition_id`, `u32 coalition_type`, `u32 coalition_tasks`) and returns the bytes
//   it wrote. When `buf` is too small the kernel does NOT fail: it copies `min(size, count * 16)` bytes and returns that
//   (`proc_info.c` `proc_listcoalitions`; a 160-byte buffer returned 160 on the dev Mac). A size of 0 (or a NULL buffer)
//   is a size query that returns the full size and writes nothing. So a result that fills the buffer is a cut list.
// - `coalition_info_resource_usage(cid, buf, size)` copies `min(size, sizeof(struct coalition_resource_usage))` bytes
//   and says nothing about how many. The struct is u64 slots: 0 tasks_started, 1 tasks_exited, 2 time_nonempty (in
//   NANOSECONDS, unlike the CPU slots), 3 cpu_time (ledger clock, Mach ticks), 22 cpu_ptime, 23 cpu_time_eqos_len,
//   24..=30 cpu_time_eqos[7] (recount clock, Mach ticks), 31 cpu_instructions, 32 cpu_cycles. The wrapper passes a
//   64-slot buffer filled with a sentinel and counts the slots that changed. A field inserted before the eqos slots
//   (it happened in xnu-3789 and xnu-6153) would move them, so the eqos sum is refused unless `cpu_time_eqos_len` is 1
//   to 7 and at least 31 slots were written.
// - `PROC_PIDCOALITIONINFO = 20` goes through the `proc_info_raw` site: 40 bytes, `u64 coalition_id[2]` (index 0 is the
//   resource coalition, 1 the jetsam one), then three reserved u64.
// - `host_statistics(host, HOST_CPU_LOAD_INFO = 3, info, &count)` with `count = 4` fills `natural_t cpu_ticks[4]` =
//   user, system, idle, nice, in 1/100 s, SUMMED OVER ALL CPUs, as u32. On a 10-core Mac a counter wraps after about
//   49.7 days of uptime (the idle counter, first), so every difference is a `wrapping_sub`.
// CPU times are Mach ticks: seconds = ticks / `timebase_hz()`.

const PROC_PIDCOALITIONINFO: c_int = 20;
const LISTCOALITIONS_SINGLE_TYPE: c_int = 2;
const COALITION_TYPE_RESOURCE: c_int = 0;
const HOST_CPU_LOAD_INFO: c_int = 3;
const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;
/// The size of one `procinfo_coalinfo` record.
pub const COALITION_RECORD: usize = 16;
/// The coalition of the kernel: kernel_task (pid 0) and launchd (`COALITION_ID_KERNEL` in xnu `coalition.h`).
pub const KERNEL_COALITION: u64 = 1;
/// The slots passed to `coalition_info_resource_usage`: more than the 45 of the xnu-12377 source and the 50 the dev Mac's
/// kernel wrote, so a larger struct from a later kernel still shows as written slots.
const CRU_SLOTS: usize = 64;
/// What the buffer is filled with before the call: a slot the kernel did not write still holds it.
const CRU_SENTINEL: u64 = 0xDEAD_BEEF_DEAD_BEEF;
const CRU_TASKS_STARTED: usize = 0;
const CRU_TASKS_EXITED: usize = 1;
const CRU_TIME_NONEMPTY: usize = 2;
const CRU_CPU_TIME: usize = 3;
const CRU_EQOS_LEN: usize = 23;
const CRU_EQOS: usize = 24;
/// The most slots `cpu_time_eqos` holds (`COALITION_NUM_THREAD_QOS_TYPES`).
const CRU_EQOS_MAX: usize = 7;
/// The slots up to and including the last eqos slot: fewer written means the layout is not the one read here.
const CRU_NEED_SLOTS: usize = CRU_EQOS + CRU_EQOS_MAX;

/// One live resource coalition from `proc_listcoalitions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalRec {
    pub id: u64,
    /// `coalition_tasks`: the live tasks in it when the list was made.
    pub tasks: u32,
}

/// The live resource coalitions into `buf`: the byte count of the whole list, or None when the call failed or `buf` is too
/// small. The kernel does not fail on a small buffer: it cuts the list and returns the cut length (see the note above),
/// so a result that fills `buf` is read as too small, and so is an empty `buf` (a size 0 call writes nothing and returns
/// the size needed, which is not a count of bytes written). Read the records with `coalition_records`. No allocation.
pub fn resource_coalitions_into(buf: &mut [u8]) -> Option<usize> {
    let size = c_int::try_from(buf.len()).ok().filter(|s| *s > 0)?;
    // UNSAFE-REMAINS (b): proc_listcoalitions (libsystem_kernel, private); no safe form in std or rustix.
    // SAFETY: flavor and type are integers fixed here. The buffer and its length are one Rust slice: the kernel copies out
    // at most `size` bytes (`copyout(.., MIN(buffersize, ncoals * 16))`) and keeps no pointer after the call returns.
    let r = unsafe { proc_listcoalitions(LISTCOALITIONS_SINGLE_TYPE, COALITION_TYPE_RESOURCE, buf.as_mut_ptr().cast::<c_void>(), size) };
    usize::try_from(r).ok().filter(|n| *n < buf.len())
}

/// The resource coalitions in `buf` (whole 16-byte records; a cut trailing record is ignored). A record of another
/// type or with id 0 is skipped.
pub fn coalition_records(buf: &[u8]) -> impl Iterator<Item = CoalRec> + '_ {
    buf.as_chunks::<COALITION_RECORD>().0.iter().filter_map(|r| {
        let id = u64_at(r, 0).filter(|id| *id != 0)?;
        (u32_at(r, 8)? == 0).then_some(())?;
        Some(CoalRec { id, tasks: u32_at(r, 12)? })
    })
}

/// The resource coalition of `pid` (`PROC_PIDCOALITIONINFO`, through the one libproc site), or None (gone, or the caller
/// may not look). Any uid reads any pid's coalition on the dev Mac. Pid 0 (kernel_task) is in coalition 1.
pub fn coalition_of(pid: i32) -> Option<u64> {
    let mut buf = [0u8; 40];
    (proc_info_raw(pid, PROC_PIDCOALITIONINFO, 0, &mut buf)? == 40).then_some(())?;
    u64_at(&buf, 0).filter(|id| *id != 0)
}

/// What the ledger reads from one coalition's `coalition_resource_usage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalUsage {
    pub tasks_started: u64,
    pub tasks_exited: u64,
    /// `time_nonempty`: how long the coalition has had a member, in NANOSECONDS.
    pub nonempty_ns: u64,
    /// `cpu_time` (slot 3), Mach ticks, the scheduler ledger clock: 82.6 to 97.3 % of the host's busy time on the dev Mac.
    /// It misses much of a short process (500 runs of `true`: 0.12 s here, 0.59 s in `eqos_ticks`; the M4 mini, 2026-12-24).
    pub ledger_ticks: u64,
    /// The sum of `cpu_time_eqos` (the recount clock, the one the host ticks use), Mach ticks, exited tasks included. None
    /// when the layout check failed (see the note above).
    pub eqos_ticks: Option<u64>,
    /// `cpu_time_eqos_len` as the kernel wrote it.
    pub eqos_len: u64,
    /// How many u64 slots the kernel wrote (50 on the dev Mac's kernel).
    pub slots: usize,
    /// The first `CRU_RAW` slots as the kernel wrote them; a slot it did not write is 0 (`slots` says how many it did).
    /// The resource ledger (`bold-cpu`, the `io`, `lw`, `en`, `mem` and `churn` blocks) reads the slots of `cru` from here.
    pub raw: [u64; CRU_RAW],
}

/// How many slots `CoalUsage::raw` keeps: past the last one the ledger books (`cru::SWAPINS`, 44).
pub const CRU_RAW: usize = 48;

/// The slots of `coalition_resource_usage` that the resource ledger books (xnu-12377 `osfmk/mach/coalition.h`, and a
/// live read on the dev Mac's kernel, 2026-12-19: docs/history/resource-ledger-research-2026-12.md). The layout is
/// trusted only when the kernel wrote at least `NEED` slots (a field inserted early moves every later one).
pub mod cru {
    pub const TASKS_STARTED: usize = 0;
    pub const INTERRUPT_WAKEUPS: usize = 4;
    pub const PLATFORM_IDLE_WAKEUPS: usize = 5;
    pub const BYTES_READ: usize = 6;
    pub const BYTES_WRITTEN: usize = 7;
    /// GPU time in nanoseconds (credited on Apple silicon too).
    pub const GPU_TIME: usize = 8;
    /// CPU energy in nanojoules.
    pub const ENERGY_NJ: usize = 11;
    /// Logical writes: immediate, deferred, invalidated, metadata (bytes), then the four `_to_external` ones.
    pub const LOGICAL_IMMEDIATE: usize = 12;
    pub const LOGICAL_DEFERRED: usize = 13;
    pub const LOGICAL_INVALIDATED: usize = 14;
    pub const LOGICAL_METADATA: usize = 15;
    pub const LOGICAL_EXTERNAL: [usize; 4] = [16, 17, 18, 19];
    pub const ANE_ENERGY_NJ: usize = 39;
    /// The footprint of the LIVE tasks (a level, not a counter), bytes.
    pub const PHYS_FOOTPRINT: usize = 40;
    pub const GPU_ENERGY_NJ: usize = 41;
    /// Bytes swapped in (cumulative).
    pub const SWAPINS: usize = 44;
    /// The slots needed for the numbers above: 0 to `SWAPINS`.
    pub const NEED: usize = SWAPINS + 1;
}

impl CoalUsage {
    /// Slot `i` of the kernel's struct, or None when the kernel did not write it (or `i` is past `CRU_RAW`).
    pub fn slot(&self, i: usize) -> Option<u64> {
        if i < self.slots {
            self.raw.get(i).copied()
        } else {
            None
        }
    }

    /// Does this kernel's layout hold every slot of `cru`?
    pub fn has_resource_slots(&self) -> bool {
        self.slots >= cru::NEED
    }
}

/// The counters of a 64-slot buffer that the kernel filled over a sentinel. Pure: the layout rules are tested on
/// hand-made buffers. None when fewer than 4 slots changed (not even `cpu_time` was written).
fn coal_usage_of(s: &[u64; CRU_SLOTS]) -> Option<CoalUsage> {
    let slots = s.iter().rposition(|v| *v != CRU_SENTINEL).map_or(0, |i| i + 1);
    (slots > CRU_CPU_TIME).then_some(())?;
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let eqos_len = at(CRU_EQOS_LEN);
    let len = usize::try_from(eqos_len).ok().filter(|l| (1..=CRU_EQOS_MAX).contains(l));
    let eqos_ticks = match len {
        Some(l) if slots >= CRU_NEED_SLOTS => Some(s.get(CRU_EQOS..CRU_EQOS + l)?.iter().fold(0u64, |a, v| a.saturating_add(*v))),
        _ => None,
    };
    Some(CoalUsage {
        tasks_started: at(CRU_TASKS_STARTED),
        tasks_exited: at(CRU_TASKS_EXITED),
        nonempty_ns: at(CRU_TIME_NONEMPTY),
        ledger_ticks: at(CRU_CPU_TIME),
        eqos_ticks,
        eqos_len,
        slots,
        raw: std::array::from_fn(|i| if i < slots { at(i) } else { 0 }),
    })
}

/// The counters of resource coalition `cid`, or None (it was reaped, or the call failed). Any uid may read any coalition.
pub fn coalition_usage(cid: u64) -> Option<CoalUsage> {
    let mut s = [CRU_SENTINEL; CRU_SLOTS];
    // UNSAFE-REMAINS (b): coalition_info_resource_usage (libsystem_kernel, private); no safe form in std or rustix.
    // SAFETY: `cid` is an integer (an unknown one is ESRCH). The buffer and its length are one Rust array: the kernel
    // copies out `min(size, sizeof(struct coalition_resource_usage))` bytes (360 in the xnu source) and keeps no pointer.
    let r = unsafe { coalition_info_resource_usage(cid, s.as_mut_ptr().cast::<c_void>(), std::mem::size_of_val(&s)) };
    if r != 0 {
        return None;
    }
    coal_usage_of(&s)
}

/// The host's CPU ticks in 1/100 s, summed over all CPUs (`host_statistics(HOST_CPU_LOAD_INFO)`): u32 counters that wrap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostTicks {
    pub user: u32,
    pub system: u32,
    pub idle: u32,
    pub nice: u32,
}

impl HostTicks {
    /// The busy ticks (user + system + nice) since `earlier`, each counter's difference taken with `wrapping_sub` (a counter
    /// wraps after about 49.7 days on a 10-core Mac) and added as u64. Right for any gap shorter than one wrap.
    pub fn busy_since(&self, earlier: &HostTicks) -> u64 {
        u64::from(self.user.wrapping_sub(earlier.user)) + u64::from(self.system.wrapping_sub(earlier.system)) + u64::from(self.nice.wrapping_sub(earlier.nice))
    }
    /// All four counters' growth since `earlier` (busy and idle), the same way.
    #[cfg(test)]
    fn total_since(&self, earlier: &HostTicks) -> u64 {
        self.busy_since(earlier) + u64::from(self.idle.wrapping_sub(earlier.idle))
    }
}

/// The host port, taken once: every `mach_host_self` call adds a send-right reference that is never dropped here.
fn host_port() -> Option<u32> {
    static HOST: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // UNSAFE-REMAINS (b): mach_host_self (libsystem_kernel); no safe form in std or rustix.
    // SAFETY: no argument, returns a port name (an integer) that this process owns for its lifetime. The OnceLock makes
    // the call once, so the reference count grows by one.
    let p = *HOST.get_or_init(|| unsafe { mach_host_self() });
    (p != 0).then_some(p)
}

/// The host's CPU ticks now, or None when the call fails.
///
/// **The answer can be up to one second old.** For a caller that is not an Apple platform binary, the kernel serves
/// `host_statistics` from a cache once more than a random 2 to 10 calls (all such callers together, per flavor) have been
/// made in the same one-second window (`rate_limit_host_statistics`, xnu `osfmk/kern/host.c`). Measured here: a call
/// every 50 ms was stale in 10 of 40 reads, a call every 400 ms in none. Two reads a few milliseconds apart can return the
/// same numbers. A reader that needs a fresh pair checks the total against the wall clock (the ticks sum to about
/// 100 a second for each CPU).
pub fn host_cpu_ticks() -> Option<HostTicks> {
    let host = host_port()?;
    let mut t = [0u32; 4];
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    // UNSAFE-REMAINS (b): host_statistics (libsystem_kernel); no safe form in std or rustix.
    // SAFETY: `host` is the port from `host_port`. `info` points at a local array of four u32 (16 bytes) and `count` says
    // 4: the kernel writes at most `*count` integers there, sets `count` to what it wrote and keeps no pointer.
    let r = unsafe { host_statistics(host, HOST_CPU_LOAD_INFO, t.as_mut_ptr().cast::<c_void>(), &raw mut count) };
    (r == 0 && count == HOST_CPU_LOAD_INFO_COUNT).then_some(HostTicks { user: t[0], system: t[1], idle: t[2], nice: t[3] })
}

// ── the thermal pressure level (libnotify) ──────────────────────────────────────────────────────
//
// No sysctl gives it on Apple silicon (macOS 27: `sysctl -a` has no `kern.thermal*` and no `machdep.xcpm`, and
// `kern.thermal_pressure_level` / `machdep.xcpm.cpu_thermal_level` are unknown oids). thermalmonitord posts the level
// as the state of the notify(3) key `kOSThermalNotificationPressureLevelName` ("com.apple.system.thermalpressurelevel",
// `<libkern/OSThermalNotification.h>`); on macOS the values are 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping.
// Three sites, each one call with integers in and out (the owner approved new FFI for this sensor on 2026-12-13).
// Read as a user on a dev Mac (macOS 27.0): registered, state 0. Root is not needed.

/// The notify(3) key of the thermal pressure level (`kOSThermalNotificationPressureLevelName`; compiled in here so the
/// wrapper takes no name from a caller).
pub const THERMAL_KEY: &CStr = c"com.apple.system.thermalpressurelevel";

/// Register a check token for `THERMAL_KEY` (`notify_register_check`): the token, or the libnotify status (1 invalid
/// name, 9 server not found, 1000000 failed, ...). Call once at start and keep the token for the process lifetime
/// (it is an integer; libnotify keeps the state behind it). It talks to notifyd once (Mach IPC) and allocates in
/// libnotify, so it does not belong in a poll loop.
pub fn thermal_register() -> Result<i32, u32> {
    let mut token: c_int = -1;
    // UNSAFE-REMAINS (b): notify_register_check(3); no safe form in std or rustix.
    // SAFETY: `name` is a NUL-terminated static C string that libnotify only reads during the call (it copies the
    // name into its own registration). `out_token` points at a local c_int that lives across the call; libnotify
    // writes one int there and keeps no pointer to it.
    let r = unsafe { notify_register_check(THERMAL_KEY.as_ptr(), &raw mut token) };
    if r == 0 && token >= 0 { Ok(token) } else { Err(if r == 0 { 1_000_000 } else { r }) }
}

/// Has the key's state been posted since the last check of `token` (`notify_check`)? Ok(true) the first time, Ok(false)
/// when nothing was posted, Err(status) for a bad token (2). For a token from `notify_register_check` libnotify reads
/// a shared-memory slot under its own mutex: no IPC to notifyd (Libnotify-348 `notify_client.c`, NOTIFY_TYPE_MEMORY),
/// so this is the one call a poll loop makes every poll. Any i32 is a valid input: an unknown token is an error.
pub fn notify_changed(token: i32) -> Result<bool, u32> {
    let mut check: c_int = 0;
    // UNSAFE-REMAINS (b): notify_check(3); no safe form in std or rustix.
    // SAFETY: `token` is a plain integer (libnotify looks it up and returns NOTIFY_STATUS_INVALID_TOKEN when it is not
    // one of ours). `check` points at a local c_int that lives across the call; libnotify writes one int and keeps
    // no pointer.
    let r = unsafe { notify_check(token, &raw mut check) };
    if r == 0 { Ok(check != 0) } else { Err(r) }
}

/// The state last posted for `token`'s key (`notify_get_state`), or the libnotify status. This is a Mach IPC to
/// notifyd, so the lifeboat calls it only when `notify_changed` says the state moved (and once at start). Any i32 is a
/// valid input.
pub fn notify_state(token: i32) -> Result<u64, u32> {
    let mut state: u64 = 0;
    // UNSAFE-REMAINS (b): notify_get_state(3); no safe form in std or rustix.
    // SAFETY: `token` is a plain integer (an unknown one returns NOTIFY_STATUS_INVALID_TOKEN). `state64` points at a
    // local u64 that lives across the call; libnotify writes one u64 there and keeps no pointer.
    let r = unsafe { notify_get_state(token, &raw mut state) };
    if r == 0 { Ok(state) } else { Err(r) }
}

// ── the zone map (memorystatus_control, an on-demand jetsam snapshot) ───────────────────────────
//
// The "zone map exhausted" panic (`zalloc.c`, xnu-12377) fires when zone memory cannot grow. No sysctl gives the zone
// map's use or its limit on macOS 27 (`sysctl -a | grep -i zone` finds nothing; `kern.zone_map_size_and_capacity` is
// DEVELOPMENT/DEBUG only), and `mach_memory_info` hands back out-of-line arrays (pointers to free) with the sizes
// redacted for a non-root caller. The kernel's own jetsam snapshot carries exactly the numbers the kernel uses:
// `memorystatus_init_snapshot_vmstats` fills `zone_map_size` = `zone_pages_wired` and `zone_map_capacity` =
// `zone_pages_wired_max` (`get_zone_map_size`), and the largest zone's name and size (`get_largest_zone_info`); each
// entry holds the process's VM map entry count (`jse_memory_region_count` = `get_map_nentries`, the count the kernel's
// own zone-map kill uses). MEMORYSTATUS_CMD_GET_JETSAM_SNAPSHOT with MEMORYSTATUS_SNAPSHOT_ON_DEMAND builds a fresh
// one into a kernel buffer, copies it out and frees it; it changes no kernel state (`kern_memorystatus.c`). It needs
// root (or the memorystatus entitlement): a user gets EPERM. Layout from the xnu-12377 header, rebuilt in a C probe
// on Darwin 27 (2026-12-13): header 200 bytes (`stats` at 24, `entry_count` at 192, entries at 200); in `stats`
// `zone_map_size` at 64, `zone_map_capacity` 72, `largest_zone_size` 80, `largest_zone_name` (80 bytes) 88; an entry
// is 288 bytes: `pid` 0, `name` (33) 4, `fds` 48, `pages` 88, `jse_memory_region_count` 176.

const MEMORYSTATUS_CMD_GET_JETSAM_SNAPSHOT: u32 = 3;
const MEMORYSTATUS_SNAPSHOT_ON_DEMAND: u32 = 1;
pub const JETSAM_HEADER: usize = 200;
/// The entry of macOS 26 and 27, and the largest known: the buffer is sized with it.
pub const JETSAM_ENTRY: usize = 288;
/// The entry sizes of Apple's kernels, largest first: macOS 26 and 27, macOS 15, macOS 12. Every offset read here is the
/// same in all of them (docs/history/prior-art/intel.md, 1.4).
const JETSAM_ENTRIES: [usize; 3] = [JETSAM_ENTRY, 280, 256];
const ZONE_STATS: usize = 24;

/// The buffer an on-demand snapshot needs for `procs` processes: the header and `procs` + 2 entries (the kernel adds
/// launchd and kernel_task).
pub fn jetsam_buf_len(procs: usize) -> usize {
    procs.saturating_add(2).saturating_mul(JETSAM_ENTRY).saturating_add(JETSAM_HEADER)
}

/// An on-demand jetsam snapshot into `buf`: the bytes written, or the errno (EPERM 1 when not root; EINVAL 22 when
/// `buf` is smaller than the snapshot, which is then not copied at all). No allocation in this process (the kernel
/// allocates and frees its own copy). The command and the flag are fixed here, not taken from a caller.
pub fn jetsam_snapshot_into(buf: &mut [u8]) -> Result<usize, i32> {
    // UNSAFE-REMAINS (b): memorystatus_control(2); no safe form in std or rustix.
    // SAFETY: the command (GET_JETSAM_SNAPSHOT), the pid (0) and the flag (ON_DEMAND) are integers fixed here. The
    // buffer and its length are one Rust slice: the kernel refuses a length below the snapshot's size (EINVAL) and
    // copies out exactly that size, at most `buf.len()`, with `copyout`; it keeps no pointer after the call returns.
    let r = unsafe {
        memorystatus_control(MEMORYSTATUS_CMD_GET_JETSAM_SNAPSHOT, 0, MEMORYSTATUS_SNAPSHOT_ON_DEMAND, buf.as_mut_ptr().cast::<c_void>(), buf.len())
    };
    match usize::try_from(r) {
        Ok(n) if n <= buf.len() => Ok(n),
        Ok(_) => Err(EINVAL),
        Err(_) => Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(EINVAL)),
    }
}

/// The zone map in a jetsam snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoneMap {
    /// Wired zone memory now (`zone_pages_wired` in bytes).
    pub size: u64,
    /// Its limit (`zone_pages_wired_max` in bytes: 3/8 of RAM, at most half of RAM and 32 GB on macOS).
    pub capacity: u64,
    /// The largest zone: its size and its name with the kalloc heap prefix (`zone_find_largest`), NUL-padded.
    pub largest_size: u64,
    pub largest_name: [u8; 80],
}

impl ZoneMap {
    /// The largest zone's name, up to its first NUL.
    pub fn largest(&self) -> &[u8] {
        let n = self.largest_name.iter().position(|b| *b == 0).unwrap_or(self.largest_name.len());
        self.largest_name.get(..n).unwrap_or(&[])
    }
}

/// The zone map from the first `n` bytes a snapshot call wrote, or None when they are shorter than the header.
pub fn zone_map_of(snap: &[u8]) -> Option<ZoneMap> {
    (snap.len() >= JETSAM_HEADER).then_some(())?;
    let s = ZONE_STATS;
    Some(ZoneMap {
        size: u64_at(snap, s.checked_add(64)?)?,
        capacity: u64_at(snap, s.checked_add(72)?)?,
        largest_size: u64_at(snap, s.checked_add(80)?)?,
        largest_name: snap.get(s.checked_add(88)?..s.checked_add(168)?)?.try_into().ok()?,
    })
}

/// One process of a jetsam snapshot (`memorystatus_jetsam_snapshot_entry`, xnu-12377 `kern_memorystatus.h`). A page is
/// `page_size()` bytes. A probe pinned every offset but the last two (`compressed_pages` at 120, `iokit_pages` at 160):
/// they come from the header, and as root on a test Mac (2026-12-19) they agreed with `footprint` to within 1 MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JetsamEntry {
    pub pid: i32,
    /// `p_name` (up to 32 bytes), NUL-padded.
    pub name: [u8; 33],
    /// `fd_nfiles`: the size of the descriptor table, not the count of open descriptors.
    pub fds: u32,
    /// The footprint.
    pub pages: u64,
    /// `jse_memory_region_count`: the entries in the process's VM map.
    pub regions: u64,
    /// `jse_internal_compressed_pages`.
    pub compressed_pages: u64,
    /// `jse_iokit_mapped_pages`.
    pub iokit_pages: u64,
}

impl JetsamEntry {
    pub fn name_bytes(&self) -> &[u8] {
        let n = self.name.iter().position(|b| *b == 0).unwrap_or(self.name.len());
        self.name.get(..n).unwrap_or(&[])
    }
}

/// The size of one entry in a body of `body` bytes that holds `count` entries: a known size that divides the body and has
/// room for `count`. When none has the room but today's size divides the body, that one (the count is then too high, and
/// the whole entries are read). None: a layout not known here, and then nothing is read (a wrong size gives false pids).
fn jetsam_stride(body: usize, count: usize) -> Option<usize> {
    let fits = |s: &usize| body.is_multiple_of(*s) && body.checked_div(*s).is_some_and(|n| n >= count);
    JETSAM_ENTRIES.into_iter().find(fits).or_else(|| body.is_multiple_of(JETSAM_ENTRY).then_some(JETSAM_ENTRY))
}

/// The entries of a snapshot (its first `entry_count`; `snap` is exactly the bytes the kernel wrote). None of them when
/// the entry size is not known. No allocation. Pure: it only reads bytes, so a fixture tests it as a normal user (the
/// snapshot itself needs root).
pub fn jetsam_entries(snap: &[u8]) -> impl Iterator<Item = JetsamEntry> + '_ {
    let count = u64_at(snap, 192).and_then(|c| usize::try_from(c).ok()).unwrap_or(0);
    let body = snap.get(JETSAM_HEADER..).unwrap_or(&[]);
    let (stride, count) = jetsam_stride(body.len(), count).map_or((JETSAM_ENTRY, 0), |s| (s, count));
    body.chunks_exact(stride)
        .take(count)
        .filter_map(|e| {
            Some(JetsamEntry {
                pid: u32_at(e, 0)? as i32,
                name: e.get(4..37)?.try_into().ok()?,
                fds: u32_at(e, 48)?,
                pages: u64_at(e, 88)?,
                regions: u64_at(e, 176)?,
                compressed_pages: u64_at(e, 120)?,
                iokit_pages: u64_at(e, 160)?,
            })
        })
}

// ── the supervisor's calls (moved from boldos/src/sys.rs on 2026-12-20) ────────────────────────────
// exec in place (nix::spawn), the private responsibility_* calls, argv by KERN_PROCARGS2, local time and the
// signal flags. boldos re-exports them and has `unsafe_code = "forbid"` since.

const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

/// A libSystem symbol by name, or None. The responsibility_* calls are private API: resolving them
/// at run time means a macOS that drops them makes Bold refuse loudly instead of failing to load.
fn sym(name: &CStr) -> Option<*mut c_void> {
    // UNSAFE-REMAINS (b): dlsym of a private libSystem symbol; no safe form in std, rustix or nix.
    // SAFETY: `name` is a NUL-terminated C string that outlives the call; RTLD_DEFAULT is a valid handle.
    let p = unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) };
    (!p.is_null()).then_some(p)
}

/// The TCC "responsible process" of `pid` (private `responsibility_get_pid_responsible_for_pid`).
/// Err when the call is missing; Ok(-1) when the kernel will not say (gone, or another uid's).
pub fn responsible_pid(pid: i32) -> Result<i32, String> {
    let f = sym(c"responsibility_get_pid_responsible_for_pid").ok_or("responsibility_get_pid_responsible_for_pid is not in libSystem")?;
    // UNSAFE-REMAINS (b): a function pointer from dlsym (private responsibility_* API).
    // SAFETY: the symbol is `int responsibility_get_pid_responsible_for_pid(pid_t)`; it reads no memory of ours.
    // The call is inside the block (the fn type is written safe only so the gate counts one site).
    Ok(unsafe { std::mem::transmute::<*mut c_void, extern "C" fn(c_int) -> c_int>(f)(pid) })
}

#[derive(Debug, PartialEq)]
pub enum ExecErr {
    /// `responsibility_spawnattrs_setdisclaim` is missing, or it refused (its return code).
    Disclaim(String),
    /// `posix_spawn`'s errno (ENOENT, EACCES…), as execve would have failed. 0 for an errno nix 0.32 has no name
    /// for (its Apple list ends at EQFULL, 106).
    Spawn(i32),
    /// posix_spawn returned a pid: SETEXEC did not take, so a child started. It was killed (it is ours and not
    /// reaped, so the pid was not reused).
    NotReplaced(i32),
}

// The disclaim cast below relies on nix's `#[repr(transparent)]` over posix_spawnattr_t (`void *` on macOS;
// nix 0.32 spawn.rs:24, a private field, so not a promise of its API). The assert catches a size or alignment
// change only; the =0.32.0 pin and the disclaim tests are the real guards.
const _: () = assert!(
    std::mem::size_of::<nix::spawn::PosixSpawnAttr>() == std::mem::size_of::<*mut c_void>()
        && std::mem::align_of::<nix::spawn::PosixSpawnAttr>() == std::mem::align_of::<*mut c_void>()
);

/// Replace this process with `path` (`POSIX_SPAWN_SETEXEC`: the pid and the start time stay, like
/// execve), optionally as its OWN TCC responsible process (`disclaim`). Returns only on failure.
/// Signals: SIGPIPE back to default (the Rust runtime ignores it) and an empty mask. Any other ignored signal
/// stays ignored, as with execve. fds: as execve (close-on-exec honoured).
pub fn exec_spawn(path: &CStr, argv: &[CString], envp: &[CString], disclaim: bool) -> ExecErr {
    match spawn_in_place(path, argv, envp, disclaim) {
        Err(e) => e,
        Ok(pid) => {
            let _ = send_signal(pid, SIGKILL);
            ExecErr::NotReplaced(pid)
        }
    }
}

/// posix_spawn with SETEXEC through nix. nix names no SETEXEC, so the bit comes from libc; bitflags keeps it.
/// Every setter returns before posix_spawn when it fails: without SETEXEC posix_spawn would start a child.
fn spawn_in_place(path: &CStr, argv: &[CString], envp: &[CString], disclaim: bool) -> Result<i32, ExecErr> {
    use nix::spawn::{posix_spawn, PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags};
    use nix::sys::signal::{SigSet, Signal};
    let errno = |e: nix::Error| ExecErr::Spawn(e as i32);
    let mut attr = PosixSpawnAttr::init().map_err(errno)?;
    if disclaim {
        let f = sym(c"responsibility_spawnattrs_setdisclaim").ok_or_else(|| ExecErr::Disclaim("responsibility_spawnattrs_setdisclaim is not in libSystem".into()))?;
        // UNSAFE-REMAINS (b): a function pointer from dlsym (private responsibility_* API).
        // SAFETY: the symbol is `int responsibility_spawnattrs_setdisclaim(posix_spawnattr_t *, int)`; the pointer
        // passed is `attr` itself (the const assert above pins the layout), live and initialised for the call.
        // The call is inside the block (the fn type is written safe only so the gate counts one site).
        let r = unsafe { std::mem::transmute::<*mut c_void, extern "C" fn(*mut *mut c_void, c_int) -> c_int>(f)((&raw mut attr).cast::<*mut c_void>(), 1) };
        if r != 0 {
            return Err(ExecErr::Disclaim(format!("responsibility_spawnattrs_setdisclaim returned {r}")));
        }
    }
    let mut def = SigSet::empty();
    def.add(Signal::SIGPIPE);
    attr.set_sigdefault(&def).map_err(errno)?;
    attr.set_sigmask(&SigSet::empty()).map_err(errno)?;
    let flags = PosixSpawnFlags::from_bits_retain(nix::libc::POSIX_SPAWN_SETEXEC) | PosixSpawnFlags::POSIX_SPAWN_SETSIGDEF | PosixSpawnFlags::POSIX_SPAWN_SETSIGMASK;
    attr.set_flags(flags).map_err(errno)?;
    let actions = PosixSpawnFileActions::init().map_err(errno)?;
    posix_spawn(path, &actions, &attr, argv, envp).map(nix::unistd::Pid::as_raw).map_err(errno)
}

/// sysctl by numeric mib (`CTL_KERN, KERN_PROCARGS2, pid`) into `buf`: the byte count written, or None
/// (ENOMEM when `buf` is too small counts as None). Private: only `proc_argv` (argv only, never the environment)
/// uses it.
fn sysctl_mib(mib: &[c_int], buf: &mut [u8]) -> Option<usize> {
    let mut mib: Vec<c_int> = mib.to_vec();
    let mut len = buf.len();
    // UNSAFE-REMAINS (b): sysctl(3) with a numeric mib (KERN_PROCARGS2 has no name); no sysctl in std, rustix or nix.
    // SAFETY: the mib is an owned Vec and its length is passed; the buffer and its length are one Rust slice, so the
    // kernel cannot write past it.
    let r = unsafe { sysctl(mib.as_mut_ptr(), u32::try_from(mib.len()).ok()?, buf.as_mut_ptr().cast::<c_void>(), &raw mut len, std::ptr::null_mut(), 0) };
    (r == 0 && len <= buf.len()).then_some(len)
}

/// The argv strings in a `KERN_PROCARGS2` buffer: `argc` (i32), the exec path, NUL padding, then `argc`
/// NUL-terminated strings, then the environment. Stops after `argc` strings, so the environment is never
/// read, copied or returned. A string that the buffer cuts off is dropped.
fn parse_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(0..4)?.try_into().ok()?)).ok()?;
    let mut rest = buf.get(4..)?;
    // The exec path, then the NULs that pad it.
    let end = rest.iter().position(|b| *b == 0)?;
    rest = &rest[end..];
    let skip = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    rest = &rest[skip..];
    let mut argv = Vec::new();
    for _ in 0..argc.min(256) {
        let Some(e) = rest.iter().position(|b| *b == 0) else { break };
        argv.push(String::from_utf8_lossy(&rest[..e]).into_owned());
        rest = &rest[e + 1..];
    }
    Some(argv)
}

/// The argv of `pid` (`KERN_PROCARGS2`), at most the first 16 KiB of it, or None (the pid is gone, or it is
/// another user's and we are not root). Argv only: the environment is never copied. A caller must not log or
/// store it (it can hold a secret passed as an argument): compare it and drop it.
pub fn proc_argv(pid: i32) -> Option<Vec<String>> {
    const CTL_KERN: c_int = 1;
    const KERN_PROCARGS2: c_int = 49;
    let mut buf = vec![0u8; 16 << 10];
    let n = sysctl_mib(&[CTL_KERN, KERN_PROCARGS2, pid], &mut buf);
    // A buffer that cannot hold the whole table of arguments is not an error for the kernel on every release:
    // read what we have. ENOMEM (None) means the call itself failed.
    let out = parse_procargs2(&buf[..n?]);
    buf.fill(0);
    out
}

/// struct tm (56 bytes: a C probe, Darwin 27, 2026-11-03).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Tm {
    pub sec: c_int,
    pub min: c_int,
    pub hour: c_int,
    pub mday: c_int,
    pub mon: c_int,
    pub year: c_int,
    pub wday: c_int,
    pub yday: c_int,
    pub isdst: c_int,
    pub gmtoff: std::os::raw::c_long,
    pub zone: *const c_char,
}

/// Local broken-down time for a Unix time in seconds.
pub fn local_tm(secs: i64) -> Tm {
    let mut tm = Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0, gmtoff: 0, zone: std::ptr::null() };
    // UNSAFE-REMAINS (b): localtime_r(3) (the TZ database). No local time in std, rustix or nix; the safe forms are
    // a time crate (jiff, chrono) or a hand-written TZif reader.
    // SAFETY: both pointers are to locals that outlive the call; `Tm` matches struct tm (above).
    unsafe {
        localtime_r(&raw const secs, &raw mut tm);
    }
    tm
}

// The signal flags: one handler for the three signals the supervisor acts on. Not a sigwait thread: std's Command
// keeps the parent's signal mask (std sys/process/unix/unix.rs, both the fork and the posix_spawn path), so every
// child would start with them blocked. Not kqueue EVFILT_SIGNAL: it needs the default action replaced, by SIG_IGN
// (which children inherit) or by a handler (this one).
static CAUGHT: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
fn flag(sig: c_int) -> Option<&'static AtomicBool> {
    CAUGHT.get(match sig {
        SIGHUP => 0,
        SIGINT => 1,
        SIGTERM => 2,
        _ => return None,
    })
}
extern "C" fn on_caught(sig: c_int) {
    // Async-signal-safe: a match and an atomic store.
    if let Some(f) = flag(sig) {
        f.store(true, Ordering::SeqCst);
    }
}

/// Catch SIGHUP, SIGINT or SIGTERM from now on: `caught` then reports it once. Any other signal is EINVAL.
pub fn catch(sig: c_int) -> Result<(), i32> {
    use nix::sys::signal::{signal, SigHandler, Signal};
    flag(sig).ok_or(EINVAL)?;
    let s = Signal::try_from(sig).map_err(|e| e as i32)?;
    // UNSAFE-REMAINS (b): signal(3) with a handler; nix's `signal` is an unsafe fn and std has no handler API.
    // SAFETY: the handler is async-signal-safe (above) and the signal is one of the three this crate owns.
    unsafe { signal(s, SigHandler::Handler(on_caught)) }.map(drop).map_err(|e| e as i32)
}

/// Make this process's supplementary group list exactly `[gid]` (`setgroups(2)` with one group). The drop of a row to
/// its pool user (`boldos/src/cred.rs`) calls it as root, before `setgid` and `setuid`, so no group of root's (wheel,
/// admin, ...) stays with the row. One group, never an empty list: on macOS `setgroups(0, NULL)` installs the one
/// group 0, which is also the effective gid. A plain `setgroups` also takes the process out of opendirectoryd's dynamic
/// group membership (XNU's `CRF_NOMEMBERD`), so after the later `setuid` the kernel's checks use only this one group
/// and never the pool uid's directory groups. So do not replace it with `initgroups`, which opts back in. Refuses gid
/// 0 (wheel) and 4294967295 (-1) with EINVAL. Ok(()) or the errno (EPERM 1: not root). The caller checks the whole
/// result after its own `setgid` and `setuid`.
pub fn set_groups_only(gid: u32) -> Result<(), i32> {
    if gid == 0 || gid == u32::MAX {
        return Err(EINVAL);
    }
    let groups: [nix::libc::gid_t; 1] = [gid];
    // UNSAFE-REMAINS (b): setgroups(2). nix and rustix have no setgroups on Apple targets, and std has one only through
    // the unstable `CommandExt::groups`. The declaration is the libc crate's, through nix: no new extern declaration.
    // SAFETY: `groups` is a live array of exactly one `gid_t` for the whole call, and the count passed is 1, so the
    // kernel reads one value inside it and writes nothing. Approved by the owner 2026-12-21 ("Yes fine in bold-sys").
    let r = unsafe { nix::libc::setgroups(1, groups.as_ptr()) };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(EINVAL))
    }
}

/// Did `sig` arrive since the last call? Clears it.
pub fn caught(sig: c_int) -> bool {
    flag(sig).is_some_and(|f| f.swap(false, Ordering::SeqCst))
}

#[cfg(test)]
mod tests {
    /// `set_groups_only` refuses wheel and -1 before any call, and a process that is not root gets EPERM from the kernel
    /// (the tests are not root; the drop from root is a test Mac check). Its group list is unchanged.
    #[test]
    fn set_groups_only_refuses_wheel_and_minus_one_and_needs_root() {
        assert_eq!(super::set_groups_only(0), Err(super::EINVAL));
        assert_eq!(super::set_groups_only(u32::MAX), Err(super::EINVAL));
        if rustix::process::geteuid().as_raw() != 0 {
            let before = rustix::process::getgroups().unwrap();
            assert_eq!(super::set_groups_only(rustix::process::getegid().as_raw()), Err(1));
            assert_eq!(rustix::process::getgroups().unwrap(), before);
        }
    }

    /// The parser stops at argc: a buffer whose environment follows the argv never yields an env string.
    #[test]
    fn parse_procargs2_stops_at_argc() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend(b"/x/s6-supervise\0\0\0s6-supervise\0svc-a\0SECRET=1\0HOME=/\0");
        assert_eq!(super::parse_procargs2(&b).unwrap(), ["s6-supervise", "svc-a"]);
        // Negative control: with argc raised to 3 the parser would hand back the environment string.
        b[..4].copy_from_slice(&3i32.to_ne_bytes());
        assert!(super::parse_procargs2(&b).unwrap().iter().any(|a| a.starts_with("SECRET")), "this is what argc bounds");
        // A string cut off by the buffer end is dropped.
        let cut = [&2i32.to_ne_bytes()[..], b"/p\0\0argv0\0arg"].concat();
        assert_eq!(super::parse_procargs2(&cut).unwrap(), ["argv0"]);
    }

    #[test]
    fn a_caught_signal_is_reported_once_and_others_are_refused() {
        use super::{catch, caught, send_signal, EINVAL, SIGHUP, SIGINT, SIGKILL};
        assert_eq!(catch(SIGKILL), Err(EINVAL));
        catch(SIGHUP).unwrap();
        send_signal(std::process::id() as i32, SIGHUP).unwrap();
        let seen = (0..100).any(|_| caught(SIGHUP) || { std::thread::sleep(std::time::Duration::from_millis(10)); false });
        assert!(seen, "SIGHUP was caught");
        assert!(!caught(SIGHUP), "reported once");
        assert!(!caught(SIGINT), "another signal stays clear");
    }

    #[test]
    fn identity_is_the_start_time_and_the_uid() {
        let me = std::process::id() as i32;
        let (st, uid) = identity(me).unwrap();
        assert_eq!(Some(st), start_time_us(me));
        assert_eq!(uid, euid());
        // Negative control: a pid that does not exist has no identity.
        assert_eq!(identity(i32::MAX), None);
    }

    use super::*;

    /// The test Mac's ramp (16 GB, macOS 27.0, one process growing 1 GB every 3 s): the page-count percent at each
    /// step, rebuilt as page counts of a 16 GB / 16 KiB-page box, and the level the kernel reported meanwhile.
    pub(crate) const M6_VM: [u64; 14] = [74, 68, 61, 55, 49, 43, 36, 30, 24, 18, 11, 9, 5, 5];
    pub(crate) const M6_LEVEL: [u8; 14] = [91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 37, 37];

    #[test]
    fn avail_pct_follows_the_m6_ramp_and_the_min_catches_it_early() {
        let total = (16u64 << 30) / 16384;
        for (i, want) in M6_VM.iter().enumerate() {
            // Split the available pages over the five counters, as a real box does.
            let pages = want * total / 100 + 1;
            let (free, rest) = (pages / 3, pages - pages / 3);
            let got = avail_pct(free, rest / 4, rest / 4, rest / 4, rest - 3 * (rest / 4), total);
            assert_eq!(u64::from(got), *want, "step {i}");
            let m = MemAvail { level: Some(M6_LEVEL[i]), vm: Some(got) };
            assert_eq!(m.effective(), Some(M6_LEVEL[i].min(got)));
        }
        // The 9 % step: the min says 9, under any act threshold. Negative control: the level alone says 91 there and
        // never goes under 37 on the whole ramp.
        assert_eq!(MemAvail { level: Some(91), vm: Some(9) }.effective(), Some(9));
        assert!(M6_LEVEL.iter().all(|l| *l >= 37));
        // Saturating and clamped; no pages reads 0; one reading alone is used, none is None (never 100).
        assert_eq!(avail_pct(u64::MAX, u64::MAX, 1, 1, 1, 10), 100);
        assert_eq!(avail_pct(5, 0, 0, 0, 0, 0), 0);
        assert_eq!(MemAvail { level: Some(40), vm: None }.effective(), Some(40));
        assert_eq!(MemAvail { level: None, vm: Some(12) }.effective(), Some(12));
        assert_eq!(MemAvail::default().effective(), None);
        // emergency: the min only at pressure 2 or more; the level alone at 1 and when unreadable (0).
        let m = MemAvail { level: Some(76), vm: Some(12) };
        assert_eq!(m.emergency(1), Some(76));
        assert_eq!(m.emergency(0), Some(76), "unreadable pressure: the level alone");
        assert_eq!(m.emergency(2), Some(12));
        assert_eq!(m.emergency(4), Some(12));
        assert_eq!(m.gate(), Some(12), "the gate is always the min");
        // Negative control: the min everywhere (the previous commit) says 12 at pressure 1.
        assert_eq!(m.effective(), Some(12));
    }

    #[test]
    fn mem_avail_reads_both_on_this_mac() {
        let m = mem_avail();
        assert!(m.level.is_some_and(|l| l <= 100) && m.vm.is_some_and(|v| v <= 100), "{m:?}");
    }

    fn now_us() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
    }

    #[test]
    fn start_time_of_self_is_in_the_past_and_stable() {
        let me = std::process::id() as i32;
        let a = start_time_us(me).unwrap();
        let b = start_time_us(me).unwrap();
        assert_eq!(a, b);
        let now = now_us();
        assert!(a <= now && now - a < 3_600_000_000, "start {a} now {now}");
        assert_eq!(ppid_of(me), Some(std::os::unix::process::parent_id() as i32));
        assert!(rss_bytes(me).unwrap() > 1_000_000);
        let fp = usage(me).unwrap().footprint;
        assert!(fp > 1_000_000 && fp < 64 << 30, "footprint {fp}");
        assert!(usage(-7).is_none());
        // Write accounting (guard.rs): a file this process writes and syncs shows in its own counter.
        let before = usage(me).unwrap().disk_written;
        let f = std::env::temp_dir().join(format!("bold-sys-usage-{me}"));
        std::fs::write(&f, vec![7u8; 4 << 20]).unwrap();
        std::fs::File::open(&f).unwrap().sync_all().unwrap();
        let after = usage(me).unwrap().disk_written;
        let _ = std::fs::remove_file(&f);
        assert!(after >= before + (1 << 20), "diskio_byteswritten {before} -> {after}");
        assert!(start_time_us(999_999).is_none());
    }

    /// The V2 fields sit at the same indexes in V6 (rusage V6 is V2 with fields added after index 19): a buffer whose word
    /// `i` is `1000 + i` gives each field its own word. Negative control: a V2-only answer has no V6 numbers, never stale
    /// ones from the words past 19.
    #[test]
    fn the_v2_fields_are_at_their_v6_offsets_and_the_v6_ones_are_read_only_from_a_v6_answer() {
        let mut b = [0u64; RUSAGE_WORDS];
        for (i, w) in b.iter_mut().enumerate() {
            *w = 1000 + i as u64;
        }
        let u = usage_of(&b, true);
        assert_eq!(u.footprint, 1009, "ri_phys_footprint");
        assert_eq!(u.disk_read, 1018, "ri_diskio_bytesread");
        assert_eq!(u.disk_written, 1019, "ri_diskio_byteswritten");
        assert_eq!(u.child_elapsed, 1017, "ri_child_elapsed_abstime");
        assert_eq!(u.own_cpu_ticks, 1002 + 1003, "user + system");
        assert_eq!(u.cpu_ticks, 1002 + 1003 + 1012 + 1013, "plus the reaped children's");
        assert_eq!(u.logical_writes, 1029, "ri_logical_writes");
        assert_eq!(u.energy_nj, 1042, "ri_energy_nj");
        assert!(u.v6);
        let old = usage_of(&b, false);
        assert_eq!((old.logical_writes, old.energy_nj, old.v6), (0, 0, false));
        assert_eq!((old.footprint, old.disk_written, old.cpu_ticks), (u.footprint, u.disk_written, u.cpu_ticks));
    }

    /// The live V6 answer for this process: flavor 6 is answered, the energy grows with CPU work and the logical writes
    /// with a write (this test is the only reader of both, so a kernel that answered V2 only would fail it).
    #[test]
    fn this_process_answers_v6_with_energy_and_logical_writes() {
        let me = std::process::id() as i32;
        let before = usage(me).unwrap();
        assert!(before.v6, "the kernel answers rusage flavor 6");
        let mut x = 0u64;
        for i in 0..30_000_000u64 {
            x = std::hint::black_box(x.wrapping_add(i));
        }
        std::hint::black_box(x);
        let f = std::env::temp_dir().join(format!("bold-sys-lw-{me}"));
        std::fs::write(&f, vec![9u8; 8 << 20]).unwrap();
        let _ = std::fs::remove_file(&f);
        let after = usage(me).unwrap();
        assert!(after.energy_nj > before.energy_nj, "{} -> {}", before.energy_nj, after.energy_nj);
        assert!(after.logical_writes >= before.logical_writes + (4 << 20), "{} -> {}", before.logical_writes, after.logical_writes);
    }

    /// CPU ticks over `hw.tbfrequency` are seconds. The test spins until this thread's own CPU clock
    /// (`CLOCK_THREAD_CPUTIME_ID`, an independent measure) has 0.4 s, so a loaded box makes it slower, not wrong.
    /// The process's own ticks must lie between that thread time and the process CPU clock read around them.
    /// Negative control: read as nanoseconds (the Intel unit), the same ticks would be 24 times too small on Apple
    /// silicon.
    #[test]
    fn cpu_ticks_over_the_timebase_are_seconds() {
        use rustix::time::{clock_gettime, ClockId};
        use std::time::{Duration, Instant};
        let cpu = |c: ClockId| {
            let t = clock_gettime(c);
            Duration::new(t.tv_sec as u64, t.tv_nsec as u32).as_secs_f64()
        };
        let me = std::process::id() as i32;
        let hz = timebase_hz().expect("hw.tbfrequency");
        let (proc0, thread0) = (cpu(ClockId::ProcessCPUTime), cpu(ClockId::ThreadCPUTime));
        let before = usage(me).unwrap().own_cpu_ticks;
        let give_up = Instant::now() + Duration::from_secs(120);
        let mut x = 0u64;
        while cpu(ClockId::ThreadCPUTime) - thread0 < 0.4 {
            assert!(Instant::now() < give_up, "this thread got less than 0.4 s of CPU in 120 s");
            for _ in 0..10_000 {
                x = std::hint::black_box(x.wrapping_add(1));
            }
        }
        let thread = cpu(ClockId::ThreadCPUTime) - thread0;
        let ticks = usage(me).unwrap().own_cpu_ticks - before;
        let process = cpu(ClockId::ProcessCPUTime) - proc0;
        let secs = ticks as f64 / hz as f64;
        assert!(
            secs >= 0.8 * thread && secs <= 1.25 * process + 0.01,
            "ticks {ticks} / hz {hz} = {secs} s; this thread's CPU {thread} s, the process's {process} s"
        );
        // Against the process's CPU: under Rosetta the thread clock runs 42 times too slow (2026-12-27).
        if hz != 1_000_000_000 {
            let as_ns = ticks as f64 / 1e9;
            assert!(as_ns < 0.8 * process, "the wrong unit would not pass: {as_ns}");
        }
    }

    /// The process table finds this test process and its parent, with the fields the guard reads.
    #[test]
    fn proc_table_finds_this_process_and_its_parent() {
        let me = std::process::id() as i32;
        let parent = std::os::unix::process::parent_id() as i32;
        let rows = proc_table().expect("kern.proc.all answers");
        let mine = rows.iter().find(|r| r.pid == me).expect("the table lists this process");
        assert_eq!(mine.ppid, parent);
        assert_eq!(mine.start_us / 1_000_000, start_time_us(me).unwrap() / 1_000_000);
        assert!(mine.comm.starts_with("bold"), "{:?}", mine.comm);
        assert!(mine.comm.starts_with(&comm_of(me).unwrap()), "p_comm keeps 16 bytes, pbi_comm 15");
        assert_eq!(mine.uid, rustix::process::getuid().as_raw());
        assert!(matches!(mine.stat, 1..=3), "stat {}", mine.stat);
        assert_eq!(mine.pgid, own_pgid());
        assert!(rows.iter().any(|r| r.pid == parent), "the table lists the parent");
        assert!(rows.iter().any(|r| r.pid == 1 && r.ppid == 0), "launchd is pid 1");
        assert!(!rows.iter().any(|r| r.pid == 999_999));
        // The non-allocating form reads the same table.
        let mut buf = vec![0u8; 16 << 20];
        let n = proc_table_into(&mut buf).unwrap();
        assert!(kinfo_records(&buf[..n]).any(|k| k.pid == me && k.ppid == parent && k.comm_bytes().starts_with(b"bold")));
    }

    /// Negative control: a table cut at the wrong stride (or with the wrong offsets) does not find this process.
    #[test]
    fn parse_kinfo_needs_the_648_byte_stride() {
        let me = std::process::id() as i32;
        let mut buf = vec![0u8; 648 * 2];
        buf[648 + 40..648 + 44].copy_from_slice(&me.to_ne_bytes());
        buf[648 + 560..648 + 564].copy_from_slice(&7i32.to_ne_bytes());
        buf[648 + 243..648 + 247].copy_from_slice(b"abcd");
        let rows = parse_kinfo(&buf);
        assert_eq!(rows.len(), 1, "the empty first record (pid 0) is skipped");
        assert_eq!((rows[0].pid, rows[0].ppid, rows[0].comm.as_str()), (me, 7, "abcd"));
        assert!(parse_kinfo(&buf[..648 + 100]).is_empty(), "a short trailing record is dropped");
        // A stride that is off by 8 reads another record's bytes: pid 0, so nothing is found.
        let off: Vec<u8> = buf[8..].to_vec();
        assert!(!parse_kinfo(&off).iter().any(|r| r.pid == me));
    }

    /// The size and offsets this file reads, against the live kernel: the table has 648-byte records.
    #[test]
    fn kinfo_proc_layout_matches_the_probe() {
        let mut buf = vec![0u8; 2 << 20];
        let n = sysctl_raw("kern.proc.all", &mut buf).expect("kern.proc.all");
        assert_eq!(n % KINFO_PROC_SIZE, 0, "{n} bytes is not a whole number of 648-byte records");
    }

    #[test]
    fn load1_reads_vm_loadavg() {
        let l = load1();
        assert!(l > 0.0 && l < 10_000.0, "load1 {l}");
    }

    #[test]
    fn exe_path_is_the_full_path_of_a_running_pid() {
        let me = std::process::id() as i32;
        let got = exe_path(me).expect("PROC_PIDPATHINFO answers for this process");
        assert_eq!(std::fs::canonicalize(&got).unwrap(), std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap());
        assert_eq!(exe_path(999_999), None);
        let mut small = [0u8; PATH_MAX];
        let n = exe_path_into(me, &mut small).unwrap();
        assert_eq!(&small[..n], got.as_bytes());
    }

    /// The region of a function is executable and holds it; the region of a local is the writable stack. Negative
    /// control: an address in no region (0) has none. Then lock one page of the stack: as non-root on a dev box it may
    /// be refused, so either outcome passes, but an error must be a real errno (EPERM, ENOMEM or EAGAIN), never a
    /// crash. An unmapped range and a wrapping range are refused (ENOMEM or EINVAL). Page 0 is not a
    /// negative control: `__PAGEZERO` is a mapped (no-access) region, and mlock of it returns Ok on macOS 27.
    #[test]
    fn regions_and_a_stack_page_lock() {
        let me = std::process::id() as i32;
        let page = page_size().expect("hw.pagesize");
        let f = regions_and_a_stack_page_lock as *const () as usize;
        let text = region_of(me, f).expect("the region of this test's code");
        assert!(text.contains(f) && text.prot & 4 != 0 && text.prot & 2 == 0, "{text:?}");
        let local = 7u8;
        let a = std::ptr::addr_of!(local) as usize;
        let st = region_of(me, a).expect("the stack region");
        assert!(st.contains(a) && st.prot & 3 == 3 && st.prot & 4 == 0, "{st:?}");
        assert_ne!(st.start, text.start);
        assert_eq!(region_of(me, 0), None);
        assert_eq!(region_of(i32::MAX, f), None, "a pid that does not exist");
        match lock_range(a & !(page - 1), page) {
            Ok(()) => {}
            Err(e) => assert!([1, 12, 35].contains(&e), "lock_range: errno {e}"),
        }
        // An address in no region (checked first) is refused with ENOMEM. Not 1 << 56: arm64 ignores the top byte, so
        // that address is page 0 to the kernel.
        let hole = 1usize << 40;
        if region_of(me, hole).is_none() {
            assert_eq!(lock_range(hole, page), Err(12), "an unmapped range");
        }
        assert!(matches!(lock_range(usize::MAX - page, 4 * page), Err(12 | 22)), "a wrapping range");
        assert_eq!(std::hint::black_box(local), 7, "the locked page still reads the same");
    }

    #[test]
    fn sysctls_by_name_and_the_disk() {
        assert!([1, 2, 4].contains(&vm_pressure_level()), "pressure {}", vm_pressure_level());
        assert!(sysctl_int("kern.maxprocperuid").unwrap() > 100);
        assert_eq!(sysctl_int_c(c"kern.maxprocperuid"), sysctl_int("kern.maxprocperuid"));
        assert!(sysctl_int("kern.no.such.name").is_none());
        let lvl = sysctl_int_c(c"kern.memorystatus_level").unwrap();
        assert!((0..=100).contains(&lvl), "memorystatus_level {lvl}");
        assert!(swap_usage().is_some());
        assert!(free_bytes(c"/").unwrap() > 0);
        assert!(free_bytes(c"/no/such/dir/bold-sys").is_none());
    }

    /// Threads and descriptors of this test process, against a known change: 64 more threads parked on a barrier
    /// (other tests run threads in this process too, so only a lower bound holds; a wrong offset such as
    /// `pti_numrunning` would read about 1), 64 more open files. Negative controls: a pid that does not exist reads no
    /// thread count and no descriptors; a buffer of 2 entries reads at most 2.
    #[test]
    fn thread_and_fd_counts_follow_a_known_change() {
        let me = std::process::id() as i32;
        let before = thread_count(me).expect("PROC_PIDTASKINFO for this process");
        assert!(before >= 1);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(65));
        let hs: Vec<_> = (0..64)
            .map(|_| {
                let g = gate.clone();
                std::thread::spawn(move || {
                    g.wait();
                    g.wait();
                })
            })
            .collect();
        gate.wait();
        let during = thread_count(me).unwrap();
        gate.wait();
        for h in hs {
            h.join().unwrap();
        }
        assert!((65..10_000).contains(&during), "threads {before} -> {during}");
        assert_eq!(thread_count(i32::MAX), None);
        let mut buf = vec![0u8; 8 * 4096];
        let fds0 = fd_count_into(me, &mut buf).expect("PROC_PIDLISTFDS for this process");
        // The count is the whole process's, and tests in parallel close files while it runs: 64 opened, half must show.
        let files: Vec<_> = (0..64).map(|_| std::fs::File::open("/dev/null").unwrap()).collect();
        let fds1 = fd_count_into(me, &mut buf).unwrap();
        assert!(fds1 >= fds0 + 32, "fds {fds0} -> {fds1}");
        let mut small = [0u8; 16];
        assert!(fd_count_into(me, &mut small).unwrap() <= 2);
        drop(files);
        assert_eq!(fd_count_into(i32::MAX, &mut buf).unwrap_or(0), 0);
        let (drops, wait) = mbuf_denied().expect("kern.ipc.mbstat");
        assert!(drops < u32::MAX && wait < u32::MAX);
    }

    /// The thermal key as a user on this Mac: a token, a first check that reports a change (libnotify's rule for a
    /// new token), then no change, and a level in the macOS range 0-4. Negative controls: an unknown token is refused
    /// by both calls (status 2, NOTIFY_STATUS_INVALID_TOKEN), never read as level 0.
    #[test]
    fn the_thermal_level_reads_as_a_user() {
        let t = thermal_register().expect("notify_register_check for the thermal key");
        assert!(t >= 0);
        assert_eq!(notify_changed(t), Ok(true), "a new token reports a change once");
        assert_eq!(notify_changed(t), Ok(false), "then none until thermalmonitord posts (a post in between fails this)");
        let lvl = notify_state(t).expect("notify_get_state");
        assert!(lvl <= 4, "thermal level {lvl}: macOS uses 0-4");
        // A second token for the same key reads the same level.
        let t2 = thermal_register().unwrap();
        assert_ne!(t, t2);
        assert_eq!(notify_state(t2), Ok(lvl));
        for bad in [-1, i32::MAX, t2.saturating_add(10_000)] {
            assert_eq!(notify_changed(bad), Err(2), "token {bad}");
            assert_eq!(notify_state(bad), Err(2), "token {bad}");
        }
    }

    /// The memory part of a snapshot entry, from a hand-made buffer (the real call needs root): footprint, compressed and
    /// IOKit-mapped pages at 88, 120 and 160, in the entry `pid` and `regions` are read from. Negative
    /// control: an entry's neighbouring words are not mistaken for them.
    #[test]
    fn the_jetsam_memory_words_are_read_at_their_offsets() {
        let mut b = vec![0u8; jetsam_buf_len(2)];
        b[192..200].copy_from_slice(&2u64.to_ne_bytes());
        for (i, (pid, name)) in [(77i32, &b"Safari"[..]), (88, &b"kernel_task"[..])].into_iter().enumerate() {
            let e = JETSAM_HEADER + i * JETSAM_ENTRY;
            b[e..e + 4].copy_from_slice(&pid.to_ne_bytes());
            b[e + 4..e + 4 + name.len()].copy_from_slice(name);
            for (off, v) in [(88usize, 1000u64), (96, 9), (104, 9), (112, 9), (120, 300), (128, 9), (152, 9), (160, 40), (168, 9)] {
                b[e + off..e + off + 8].copy_from_slice(&(v * (i as u64 + 1)).to_ne_bytes());
            }
        }
        let m: Vec<_> = jetsam_entries(&b).collect();
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].pid, m[0].name_bytes(), m[0].pages, m[0].compressed_pages, m[0].iokit_pages), (77, &b"Safari"[..], 1000, 300, 40));
        assert_eq!((m[1].pid, m[1].pages, m[1].compressed_pages, m[1].iokit_pages), (88, 2000, 600, 80));
        assert_eq!(jetsam_entries(&b[..100]).count(), 0, "shorter than the header");
        assert_eq!(jetsam_entries(&b[..JETSAM_HEADER + JETSAM_ENTRY + 10]).count(), 0, "a cut snapshot is not guessed at");
    }

    /// Each kernel's entry size is found from the bytes: macOS 12, 15 and 26, with the process count of a real Mac and with
    /// a count that another size divides too. Negative control: a size of no known kernel reads as nothing.
    #[test]
    fn the_jetsam_entry_size_of_each_macos_is_found() {
        for size in JETSAM_ENTRIES {
            for count in [1usize, 9, 35, 36, 288, 610] {
                let mut b = vec![0u8; JETSAM_HEADER + size * count];
                b[192..200].copy_from_slice(&(count as u64).to_ne_bytes());
                for i in 0..count {
                    let e = JETSAM_HEADER + i * size;
                    b[e..e + 4].copy_from_slice(&(i as i32 + 1).to_ne_bytes());
                }
                let pids: Vec<i32> = jetsam_entries(&b).map(|e| e.pid).collect();
                assert_eq!(pids, (1..=count as i32).collect::<Vec<_>>(), "{size} bytes, {count} entries");
            }
        }
        let mut b = vec![0u8; JETSAM_HEADER + 304 * 7];
        b[192..200].copy_from_slice(&7u64.to_ne_bytes());
        assert_eq!(jetsam_entries(&b).count(), 0, "304 bytes is no known entry");
    }

    /// A snapshot built by hand at the probe's offsets parses back; a short or empty one does not. On this Mac as a
    /// user the call is refused with EPERM (root reads it); as root it reads a capacity of 3/8 of RAM or a clamp of
    /// it. Negative controls: a buffer too small for the snapshot is EINVAL and nothing is parsed from it; an entry
    /// count past the buffer yields only the whole entries inside it.
    #[test]
    fn the_jetsam_snapshot_parses_at_the_probe_offsets() {
        let mut b = vec![0u8; jetsam_buf_len(3)];
        b[24 + 64..24 + 72].copy_from_slice(&(5u64 << 30).to_ne_bytes());
        b[24 + 72..24 + 80].copy_from_slice(&(6u64 << 30).to_ne_bytes());
        b[24 + 80..24 + 88].copy_from_slice(&(4u64 << 30).to_ne_bytes());
        b[24 + 88..24 + 88 + 14].copy_from_slice(b"VM.map.entries");
        b[192..200].copy_from_slice(&5u64.to_ne_bytes());
        let e = JETSAM_HEADER + JETSAM_ENTRY;
        b[e..e + 4].copy_from_slice(&4242i32.to_ne_bytes());
        b[e + 4..e + 9].copy_from_slice(b"mapsy");
        b[e + 176..e + 184].copy_from_slice(&70_000_000u64.to_ne_bytes());
        let z = zone_map_of(&b).unwrap();
        assert_eq!((z.size, z.capacity, z.largest_size), (5 << 30, 6 << 30, 4 << 30));
        assert_eq!(z.largest(), b"VM.map.entries");
        let es: Vec<_> = jetsam_entries(&b).collect();
        assert_eq!(es.len(), 5);
        assert_eq!((es[1].pid, es[1].name_bytes(), es[1].regions), (4242, &b"mapsy"[..], 70_000_000));
        assert!(zone_map_of(&b[..199]).is_none(), "shorter than the header");
        b[192..200].copy_from_slice(&9u64.to_ne_bytes());
        assert_eq!(jetsam_entries(&b).count(), 5, "count 9, but only 5 whole entries fit the buffer");
        assert_eq!(jetsam_entries(&b[..100]).count(), 0);
        let mut small = vec![0u8; 64];
        match jetsam_snapshot_into(&mut small) {
            Err(e) => assert!(e == 1 || e == 22, "errno {e}"),
            Ok(n) => panic!("a 64-byte buffer took a {n}-byte snapshot"),
        }
        let mut buf = vec![0u8; jetsam_buf_len(65_536)];
        match jetsam_snapshot_into(&mut buf) {
            Err(e) => assert!(euid() != 0 && e == 1, "errno {e} as uid {}", euid()),
            Ok(n) => {
                assert!(n >= JETSAM_HEADER && (n - JETSAM_HEADER).is_multiple_of(JETSAM_ENTRY), "{n} bytes");
                let z = zone_map_of(&buf[..n]).unwrap();
                let ram = sysctl_int("hw.memsize").unwrap() as u64;
                assert!(z.size > 0 && z.size < z.capacity && z.capacity <= ram / 2, "{z:?}");
                assert!(!z.largest().is_empty());
                let me = std::process::id() as i32;
                assert!(jetsam_entries(&buf[..n]).any(|e| e.pid == me && e.regions > 10));
            }
        }
    }

    /// The coalition layouts the ledger reads, against the live kernel (the same numbers a C probe of the xnu-12377
    /// structs printed on Darwin 27, 2026-12-18): 16-byte list records (the list length is a whole number of them), 40-byte
    /// `proc_pidcoalitioninfo` with the resource id first, the eqos slots where the struct puts them, four u32 host ticks.
    #[test]
    fn coalition_layouts_match_the_probe() {
        let mut buf = vec![0u8; 1 << 20];
        let n = resource_coalitions_into(&mut buf).expect("proc_listcoalitions");
        assert!(n >= COALITION_RECORD && n.is_multiple_of(COALITION_RECORD), "{n} bytes is not a whole number of 16-byte records");
        let recs: Vec<_> = coalition_records(&buf[..n]).collect();
        assert_eq!(recs.len(), n / COALITION_RECORD, "every record is type 0 (resource) in a single-type list");
        // The kernel's own coalition is listed, with a task or more (kernel_task and launchd).
        assert!(recs.iter().any(|r| r.id == KERNEL_COALITION && r.tasks >= 1), "coalition 1 is in the list");
        let me = std::process::id() as i32;
        // Offsets in the 40-byte reply: id[0] (resource) at 0, id[1] (jetsam) at 8, the ids are distinct and the counter is shared.
        let mut raw = [0u8; 40];
        assert_eq!(proc_info_raw(me, PROC_PIDCOALITIONINFO, 0, &mut raw), Some(40));
        let (res, jet) = (u64_at(&raw, 0).unwrap(), u64_at(&raw, 8).unwrap());
        assert!(res != 0 && jet != 0 && res != jet, "resource {res}, jetsam {jet}");
        assert_eq!(coalition_of(me), Some(res));
        // The usage struct: the eqos slots are where the source says, so their sum is a real CPU time and the slot count covers them.
        let u = coalition_usage(res).expect("this process's coalition reads");
        assert!((1..=7).contains(&u.eqos_len), "cpu_time_eqos_len {}", u.eqos_len);
        assert!(u.slots >= 31, "the kernel wrote {} slots", u.slots);
        let eq = u.eqos_ticks.expect("the eqos layout check passes on this kernel");
        // Both clocks count CPU in Mach ticks. Each must grow by the CPU that one thread of this test burns, and by no
        // more than all the CPUs could run meanwhile (the other processes of the coalition count too). The totals are not
        // compared: `cpu_time` misses much of a short process, so in a young coalition made of those (a new ssh login, a
        // worker job) the two totals differ by 1.4 to 3.4 times.
        assert!(eq > 0 && u.ledger_ticks > 0, "{u:?}");
        use rustix::time::{clock_gettime, ClockId};
        use std::time::Instant;
        let thread_s = || {
            let t = clock_gettime(ClockId::ThreadCPUTime);
            t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
        };
        let hz = timebase_hz().unwrap() as f64;
        let start = Instant::now();
        let before = coalition_usage(res).unwrap();
        let own = std::thread::spawn(move || {
            let t0 = thread_s();
            while thread_s() - t0 < 0.5 {
                std::hint::spin_loop();
            }
            thread_s() - t0
        })
        .join()
        .unwrap();
        let after = coalition_usage(res).unwrap();
        let most = (start.elapsed().as_secs_f64() + 0.1) * std::thread::available_parallelism().unwrap().get() as f64;
        for (clock, ticks) in [("eqos", after.eqos_ticks.unwrap() - before.eqos_ticks.unwrap()), ("cpu_time", after.ledger_ticks - before.ledger_ticks)] {
            let secs = ticks as f64 / hz;
            assert!((0.75 * own..most).contains(&secs), "{clock} grew {secs} s over {own} s of this thread's CPU (at most {most} s)");
        }
        assert!(u.tasks_started >= 1 && u.tasks_started >= u.tasks_exited, "{u:?}");
        // time_nonempty is nanoseconds: the kernel coalition has been non-empty since boot, so far more than its CPU time in ticks / 24 would say.
        let k = coalition_usage(KERNEL_COALITION).unwrap();
        let up_ns = k.nonempty_ns as f64;
        assert!(up_ns > 1e9 && up_ns / 1e9 < 3.0e8, "coalition 1 non-empty for {up_ns} ns");
        assert!(k.ledger_ticks as f64 / hz <= up_ns / 1e9 * 64.0, "its CPU seconds are bounded by uptime times the CPUs");
        // Negative controls: pid 0 is in the kernel coalition when it can be read; a pid that does not exist and a
        // coalition id that was never issued read nothing.
        assert!(matches!(coalition_of(0), None | Some(KERNEL_COALITION)));
        assert_eq!(coalition_of(i32::MAX), None);
        assert_eq!(coalition_usage(u64::MAX), None);
        let h = host_cpu_ticks().expect("host_statistics");
        assert!(h.idle > 0 && h.user > 0, "{h:?}");
    }

    /// The list wrapper's rules, from the kernel's behaviour in the xnu source: a buffer that is too small is cut, not
    /// refused, so a full buffer is read as too small; an empty buffer is a size query and is refused.
    #[test]
    fn a_cut_coalition_list_is_not_taken_for_a_whole_one() {
        let mut big = vec![0u8; 1 << 20];
        let n = resource_coalitions_into(&mut big).unwrap();
        assert!(n >= 2 * COALITION_RECORD, "a Mac has more than one coalition");
        // One byte short of the list, exactly the list, and two records: the kernel fills them (cut), the wrapper says None.
        let mut one_short = vec![0u8; n - 1];
        assert_eq!(resource_coalitions_into(&mut one_short), None, "a cut list");
        let mut exact = vec![0u8; n];
        if let Some(m) = resource_coalitions_into(&mut exact) {
            // The list shrank between the two calls (a coalition was reaped); then it fits with room to spare.
            assert!(m < n);
        }
        let mut tiny = [0u8; 2 * COALITION_RECORD];
        assert_eq!(resource_coalitions_into(&mut tiny), None);
        assert_eq!(resource_coalitions_into(&mut []), None, "size 0 is a size query, never a count of bytes written");
        let all: Vec<_> = coalition_records(&big[..n]).collect();
        assert!(all.len() >= 2 && all.iter().any(|r| r.id == KERNEL_COALITION));
        assert!(all.windows(2).all(|w| w[0].id != w[1].id), "no coalition twice");
        // Hand-made records: a jetsam-type record, an id of 0 and a cut trailing record are skipped.
        let mut b = Vec::new();
        for (id, ty, tasks) in [(7u64, 0u32, 3u32), (8, 1, 1), (0, 0, 1), (9, 0, 2)] {
            b.extend_from_slice(&id.to_ne_bytes());
            b.extend_from_slice(&ty.to_ne_bytes());
            b.extend_from_slice(&tasks.to_ne_bytes());
        }
        b.extend_from_slice(&[1u8; 9]);
        let got: Vec<_> = coalition_records(&b).collect();
        assert_eq!(got, vec![CoalRec { id: 7, tasks: 3 }, CoalRec { id: 9, tasks: 2 }]);
    }

    /// The layout rules on hand-made 64-slot buffers: how many slots were written is read from the sentinel, and the
    /// eqos sum is refused unless the length is 1 to 7 and the slots reach the last eqos slot. Each refusal has a
    /// sibling that passes with the one fact flipped.
    #[test]
    fn the_eqos_sum_is_refused_on_a_layout_it_does_not_know() {
        let fill = |slots: usize, len: u64| {
            let mut s = [CRU_SENTINEL; CRU_SLOTS];
            for (i, v) in s.iter_mut().enumerate().take(slots) {
                *v = 1000 + i as u64;
            }
            if slots > CRU_EQOS_LEN {
                s[CRU_EQOS_LEN] = len;
            }
            s
        };
        // 50 slots, 7 QoS values 1000 + 24 + i: the sum of slots 24..31.
        let ok = coal_usage_of(&fill(50, 7)).unwrap();
        assert_eq!(ok.slots, 50);
        assert_eq!(ok.eqos_ticks, Some((24..31).map(|i| 1000 + i).sum::<u64>()));
        assert_eq!((ok.tasks_started, ok.tasks_exited, ok.nonempty_ns, ok.ledger_ticks), (1000, 1001, 1002, 1003));
        // length 3: only three slots are summed.
        assert_eq!(coal_usage_of(&fill(50, 3)).unwrap().eqos_ticks, Some(1024 + 1025 + 1026));
        // the length is out of 1..=7 (a field inserted before it moves it): refused, the ledger slot is still there.
        for bad in [0u64, 8, 1 << 40] {
            let u = coal_usage_of(&fill(50, bad)).unwrap();
            assert_eq!((u.eqos_ticks, u.ledger_ticks), (None, 1003), "len {bad}");
        }
        // an older kernel that wrote 30 slots (the struct ends inside the eqos array): refused; 31 slots is enough.
        assert_eq!(coal_usage_of(&fill(30, 7)).unwrap().eqos_ticks, None);
        assert!(coal_usage_of(&fill(31, 7)).unwrap().eqos_ticks.is_some());
        // an older kernel that wrote 20 slots: no eqos, and the slot count is what the sentinel says.
        let old = coal_usage_of(&fill(20, 7)).unwrap();
        assert_eq!((old.slots, old.eqos_ticks), (20, None));
        // nothing written (the call said success but the buffer is untouched), or only the first three slots: no usage.
        assert_eq!(coal_usage_of(&[CRU_SENTINEL; CRU_SLOTS]), None);
        assert_eq!(coal_usage_of(&fill(3, 7)), None);
        // the sum saturates instead of wrapping.
        let mut big = fill(50, 7);
        big[CRU_EQOS] = u64::MAX - 1;
        assert_eq!(coal_usage_of(&big).unwrap().eqos_ticks, Some(u64::MAX));
    }

    /// The resource ledger's slots come from `raw`: a slot the kernel wrote is there, one it did not write is None, and
    /// a kernel that wrote fewer than `cru::NEED` slots is refused for the resource blocks (the layout is not known).
    #[test]
    fn the_raw_slots_are_what_the_kernel_wrote_and_a_short_layout_is_refused() {
        let fill = |slots: usize| {
            let mut s = [CRU_SENTINEL; CRU_SLOTS];
            for (i, v) in s.iter_mut().enumerate().take(slots) {
                *v = 1000 + i as u64;
            }
            s[CRU_EQOS_LEN] = 7;
            s
        };
        let u = coal_usage_of(&fill(50)).unwrap();
        assert_eq!(u.slot(cru::BYTES_READ), Some(1006));
        assert_eq!(u.slot(cru::BYTES_WRITTEN), Some(1007));
        assert_eq!(u.slot(cru::PHYS_FOOTPRINT), Some(1040));
        assert_eq!(u.slot(cru::SWAPINS), Some(1044));
        assert!(u.has_resource_slots());
        // Past what the kernel wrote: None, and the raw copy holds 0 there (never the sentinel).
        let short = coal_usage_of(&fill(44)).unwrap();
        assert_eq!(short.slot(cru::SWAPINS), None);
        assert_eq!(short.raw[cru::SWAPINS], 0);
        assert!(!short.has_resource_slots());
        assert!(coal_usage_of(&fill(45)).unwrap().has_resource_slots());
        assert_eq!(u.slot(CRU_RAW), None, "past the copy");
    }

    /// The host ticks wrap at u32: a difference across the wrap is the true one. Negative control: a plain subtraction of
    /// the same readings is not.
    #[test]
    fn host_ticks_difference_wraps_on_u32() {
        let before = HostTicks { user: u32::MAX - 5, system: 100, idle: u32::MAX - 1, nice: 7 };
        let after = HostTicks { user: 10, system: 160, idle: 8, nice: 7 };
        assert_eq!(after.busy_since(&before), 16 + 60);
        assert_eq!(after.total_since(&before), 16 + 60 + 10);
        assert_eq!(after.busy_since(&after), 0);
        assert_ne!(u64::from(after.user) - u64::from(before.user.min(after.user)), 16, "a plain difference is not 16");
        assert!(host_cpu_ticks().unwrap().total_since(&HostTicks::default()) > 0);
    }

    /// A 0.5 s spin raises the host's busy ticks and the own coalition's CPU (recount clock) by at least 90 % of what this
    /// thread's own CPU clock says it used. Lower bounds only: other threads of this test process, and under CI other
    /// work in the same coalition, add to both. Ticks are centiseconds and truncated, so up to three ticks of the 50 can
    /// be lost between two reads. Negative control: an idle sleep of the same length does not raise this thread's
    /// CPU clock, so the spin is what the bound measures.
    #[test]
    fn a_spin_shows_in_the_host_ticks_and_the_own_coalition() {
        use rustix::time::{clock_gettime, ClockId};
        use std::time::{Duration, Instant};
        let thread_s = || {
            let t = clock_gettime(ClockId::ThreadCPUTime);
            Duration::new(t.tv_sec as u64, t.tv_nsec as u32).as_secs_f64()
        };
        let me = std::process::id() as i32;
        let cid = coalition_of(me).unwrap();
        let hz = timebase_hz().unwrap() as f64;
        let t0 = thread_s();
        std::thread::sleep(Duration::from_millis(100));
        assert!(thread_s() - t0 < 0.02, "sleeping used CPU");
        // `host_statistics` can answer from a cache that is up to a second old (see `host_cpu_ticks`), which makes a read pair
        // too old to see a 0.5 s spin. A pair is valid when its ticks add up to at least 95 % of 100 a second for each CPU over
        // the wall time between the reads (a read can lose only a tick or two to truncation); an invalid pair is taken again after the one-second window has passed.
        let ncpu = sysctl_int("hw.ncpu").unwrap() as f64;
        for _attempt in 0..8 {
            let (h0, c0) = (host_cpu_ticks().unwrap(), coalition_usage(cid).unwrap().eqos_ticks.unwrap());
            let (w0, t0) = (Instant::now(), thread_s());
            let give_up = Instant::now() + Duration::from_secs(120);
            let mut x = 0u64;
            while thread_s() - t0 < 0.5 {
                assert!(Instant::now() < give_up, "this thread got less than 0.5 s of CPU in 120 s");
                for _ in 0..10_000 {
                    x = std::hint::black_box(x.wrapping_add(1));
                }
            }
            let spun = thread_s() - t0;
            let (h1, c1) = (host_cpu_ticks().unwrap(), coalition_usage(cid).unwrap().eqos_ticks.unwrap());
            let wall = w0.elapsed().as_secs_f64();
            let coal_s = (c1 - c0) as f64 / hz;
            assert!(coal_s >= 0.9 * spun, "own coalition {coal_s} s (eqos), this thread spun {spun} s");
            if (h1.total_since(&h0) as f64) < 0.95 * wall * 100.0 * ncpu {
                std::thread::sleep(Duration::from_millis(1100));
                continue;
            }
            let host_s = h1.busy_since(&h0) as f64 / 100.0;
            assert!(host_s >= 0.9 * spun, "host busy {host_s} s, this thread spun {spun} s");
            return;
        }
        panic!("every read pair of host_statistics was stale (a cache more than a second old) in 8 attempts");
    }

    #[test]
    fn signals_refuse_the_dangerous_pids() {
        for pid in [0, -1, i32::MIN] {
            assert_eq!(send_signal(pid, SIGTERM), Err(22), "pid {pid} is refused, never passed to kill(2)");
        }
        assert!(!alive(0) && !alive(1) && !alive(999_999) && alive(std::process::id() as i32));
        assert!(!group_alive(0) && !group_alive(1));
        assert_eq!(euid(), rustix::process::geteuid().as_raw());
    }

    #[test]
    fn a_child_moves_into_the_background_band_and_back() {
        // This process: the probe offsets read a sane task (threads, a base priority above the band).
        let me = std::process::id() as i32;
        let t = task_info(me).unwrap();
        assert!(t.threads >= 1 && t.priority > BACKGROUND_PRIORITY, "{t:?}");
        // Pid 0 and 1, and a pid above PID_MAX (99999) that cannot exist: an errno, never a call on a real process.
        assert_eq!(set_background(1, true), Err(EINVAL));
        assert_eq!(set_background(0, false), Err(EINVAL));
        assert_eq!(set_background(9_999_999, false), Err(3), "ESRCH");
        assert_eq!(is_background(9_999_999), None);
        if is_background(me) != Some(false) {
            // Run under `taskpolicy -b` (or unreadable): a child would inherit the band, so the round trip is skipped.
            return;
        }
        // Our own child only: demote, read back, lift, read back.
        let mut c = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = c.id() as i32;
        assert_eq!(is_background(pid), Some(false));
        set_background(pid, true).unwrap();
        assert_eq!(task_info(pid).map(|t| t.priority), Some(BACKGROUND_PRIORITY));
        assert_eq!(is_background(pid), Some(true));
        set_background(pid, false).unwrap();
        assert_eq!(is_background(pid), Some(false));
        let _ = c.kill();
        let _ = c.wait();
    }
}
