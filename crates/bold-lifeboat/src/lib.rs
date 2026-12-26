//! `bold-lifeboat`: a last-resort root memory and disk killer (`docs/parts/lifeboat.md`). Ships disarmed (`dry-run`).
//!
//! - `rules`: the root-owned rules file, read from a checked descriptor.
//! - `guests`: the macOS guests (VZ processes) as units: matched to their VM slots by `guests.json`, ordered last in
//!   the last-resort tier, and demoted whole when the host is overloaded.
//! - `hints`: the owner's policy file (one uid's kill tiers, pid lines and protect entries), checked like the rules.
//! - `host`: the host hint file a guest link daemon writes (busy, overloaded, memory, shed): an input, never a trigger.
//! - `protect`: the compiled-in protect list (pid 1, uid 0, the OS paths, the BoldOS control plane, itself).
//! - `table`: the process table in fixed buffers, with tree accounting.
//! - `growth`: the footprint readings of every uid, for the last-resort order: who grows fast now.
//! - `decide`: the level, the growth rule, the victim order, the disk and CPU rules, and the last-resort tier's
//!   trigger (swap has no room, or the VM volume fills within 120 s) and victim (any uid: one process, else a
//!   whole process group). Pure.
//! - `kill`: STOP, TERM, 5 s, KILL, with (pid, start) checked before every signal; and the last-resort SIGKILL (one
//!   process, or every member of one process group).
//! - `log`: the JSON lines log and status.json, from fixed buffers.
//! - `reserve`: the swap reserve, deleted below 2 GB free (shared with helperd, which makes it).
//! - `daemon`: the loop and `plan`.
//! - `world`: what a poll reads: the memory and disk signals, the process table's rows, and the test overrides.
//! - `load`: the rules file and the two uid files beside it.
//! - `say`: the words of the daemon's log lines.
//! - `mlock`: the daemon's text and stack locked in RAM at start (`bold_sys::lock_range`); not fatal.
//! - `overload`: the "what slowed the Mac" log (`overload.jsonl`): the readings and the top processes by name at the
//!   edges of an overload window and once a minute while it lasts; nothing while the Mac is fine.
//! - `writer`: the persistence thread; the poll thread only copies lines into its fixed ring (no file I/O).
//! - `escalate`: the TERM grace as a deadline checked each tick, not a sleep on the poll thread.
//! - `stall`: the poll loop's own wall time, phase times and gaps; a gap over 2x the cadence logs `stall`.
//! - `sensors`: the kernel tables and other non-memory limits (processes, threads, files, vnodes, the compressor,
//!   wired memory, mbufs): one log line per crossing, `status.json` `resources`, and a last-resort kill of a fork
//!   bomb's group, the top thread holder or the top descriptor holder.
//!
//! - `maint`: maintenance restarts of a leaking launchd daemon (fseventsd by default, in dry run), on their own
//!   thread: evidence first, then SIGTERM, then launchd's new instance is confirmed; capped per day.
//!
//! The decision thread starts no child process. The maintenance thread starts only the compiled-in evidence tools
//! (`footprint`, `vmmap`, `heap`), each bounded in time. No print macro (bold_proto::quiet). The kill path denies unwrap, expect,
//! panic, indexing and unchecked arithmetic
//! (`clippy::arithmetic_side_effects`): every integer operation saturates, wraps on purpose, or is checked.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

pub mod buf;
pub mod daemon;
pub mod decide;
pub mod demote;
pub mod escalate;
pub mod growth;
pub mod guests;
pub mod hints;
pub mod host;
pub mod kill;
pub mod kills;
pub mod ladder;
pub mod load;
pub mod log;
pub mod maint;
pub mod mlock;
pub mod overload;
pub mod ownfile;
pub mod protect;
pub mod readings;
pub mod recent;
pub mod say;
pub mod sensors;
pub mod stall;
pub mod table;
pub mod world;
pub mod writer;

/// The rules file and the swap reserve are shared with helperd: they live in `bold-lifeboat-contract`.
pub use bold_lifeboat_contract::{reserve, rules};
