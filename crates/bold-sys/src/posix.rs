//! The calls that each Unix has: signals, process groups, free disk space, local time, mlock, the group list.

use std::ffi::{c_void, CStr};
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};

// By name, never by number: SIGCONT is 19 on macOS, and 19 is SIGSTOP on Linux (scripts/platform-boundary.mts).
use nix::libc::EINVAL;
pub use nix::libc::{ESRCH, SIGCONT, SIGHUP, SIGINT, SIGKILL, SIGSTOP, SIGTERM};

extern "C" {
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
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

// ── memory lock ─────────────────────────────────────────────────────────────────────────────────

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

// ── local time ──────────────────────────────────────────────────────────────────────────────────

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

// ── the signal flags and the group list ─────────────────────────────────────────────────────────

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
    use super::*;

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

    #[test]
    fn a_caught_signal_is_reported_once_and_others_are_refused() {
        assert_eq!(catch(SIGKILL), Err(EINVAL));
        catch(SIGHUP).unwrap();
        send_signal(std::process::id() as i32, SIGHUP).unwrap();
        let seen = (0..100).any(|_| caught(SIGHUP) || { std::thread::sleep(std::time::Duration::from_millis(10)); false });
        assert!(seen, "SIGHUP was caught");
        assert!(!caught(SIGHUP), "reported once");
        assert!(!caught(SIGINT), "another signal stays clear");
    }
}
