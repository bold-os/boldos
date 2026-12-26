//! `bold-cpu`: the CPU ledger (`docs/parts/cpu.md`). Every busy CPU-second on the Mac in a window is charged to a process,
//! to the coalition of a process that already exited, or to a named kernel remainder, and the charges close against the
//! host's busy ticks.
//!
//! - `ledger`: the pure core (the sweeps, the window, the carry, the owed rule). No I/O, no clock, no kernel.
//! - `books`: one account: who was charged, and how that closes against the host's total. Pure.
//! - `names`: names from executable paths. Pure.
//! - `cumul`, `res`, `disks`: the resource blocks beside CPU (docs/parts/cpu.md, "More than CPU"): the generic cumulative
//!   core, the five blocks and their rows, and the guard's disk total.
//! - `row`: the 5-minute row (top-N and an "other", the row identity, its JSON). Pure.
//! - `sweep`: the kernel reads (a coalition sweep, a process pass). Effects.
//! - `store`: the files (the rows files and their rotation, `status.json`). Effects.
//! - `daemon`: the loop, and the `Runner` that turns readings into rows and files.
//! - `schedule`, `watchdog`, `backlog`, `pref`: how the daemon holds up in a storm (docs/parts/cpu.md, "Storms"): the
//!   loop that never bursts, the thread that ends a spinning or hung daemon, the rows held when a disk fails, and the
//!   owner's `cpu.ledger` choice. The decisions are pure functions.
//! - `sample`, `since_boot`: the two commands that read the kernel once and print.
//! - `report`: what the rows say, as text and JSON. Pure.
//! - `read`: the one reader of a ledger folder that `bold-cpu report` and `boldos cpu` share.
//!
//! No child process is ever started. No print macro (`bold_proto::quiet`). `unsafe_code` is forbidden here: the kernel
//! reads are in `bold-sys`.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

pub mod backlog;
pub mod books;
pub mod cumul;
pub mod daemon;
pub mod disks;
pub mod hog;
pub mod hog_store;
pub mod ledger;
pub mod names;
pub mod pref;
pub mod read;
pub mod report;
pub mod res;
pub mod res_report;
pub mod rollup;
pub mod row;
pub mod sample;
pub mod schedule;
pub mod since_boot;
pub mod store;
pub mod sweep;
pub mod watchdog;
