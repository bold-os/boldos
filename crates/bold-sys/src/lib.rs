//! The audited system calls of the supervisor (`boldos`) and the lifeboat (`bold-lifeboat`): the one workspace crate
//! with unsafe code; every other member forbids it. Moved out of `boldos/src/sys.rs` on 2026-12-12 (decision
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
//!   `unsafe` in this crate is marked `UNSAFE-REMAINS (b)`: no safe form in std, rustix or nix; the new ones carry a `SAFETY:` comment each. The site list is
//!   `crates/bold-sys/unsafe-sites.txt`; `scripts/rust-safety.sh` checks it.
//!
//! - `posix.rs`: the calls that each Unix has. It compiles for Linux too.
//! - `darwin.rs`: the kernel of macOS and iOS. Another system gets a file beside it with the same names
//!   (docs/plans/2026-12-27-any-hardware.md); until then a crate that asks for one of these names does not compile there,
//!   which is what we want: a missing reading must never read as a calm one.
//!
//! Every buffer the kernel writes is one Rust slice passed with its own length, so the kernel cannot write past it.
//! The non-allocating forms (`sysctl_raw_c`, `kinfo_records`, `exe_path_into`) exist for the lifeboat, whose
//! decide-and-kill loop works in buffers allocated once at start.

// The one `allow(unsafe_code)` in the crate (Cargo.toml denies it everywhere else).
#![allow(unsafe_code)]

mod posix;
pub use posix::*;

#[cfg(target_vendor = "apple")]
mod darwin;
#[cfg(target_vendor = "apple")]
pub use darwin::*;
/// Lock a daemon's code and stack in RAM at start (safe code; the one call it makes is `lock_range`).
#[cfg(target_vendor = "apple")]
pub mod memlock;
