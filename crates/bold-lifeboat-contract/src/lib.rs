//! `bold-lifeboat-contract`: what `bold-helperd` and the lifeboat (`bold-lifeboat`, `docs/parts/lifeboat.md`) must agree
//! on, in one small crate both depend on (`docs/roadmap.md`, milestone 1). helperd arms, disarms and checks the rules
//! file the lifeboat reads, makes the swap reserve the lifeboat deletes, and reads the lifeboat's `status.json`.
//!
//! - `rules`: the root-owned rules file, read from a checked descriptor (helperd never arms a file the lifeboat would
//!   refuse).
//! - `reserve`: the swap reserve's file, size and thresholds.
//! - `strict`: the strict reader of the small JSON files the lifeboat acts on (the checked read, the stamp for the re-read,
//!   the key and number checks).
//! - `checked`: the checked open (no link followed, then `fstat` checks on the open descriptor), shared with
//!   helper-core's `safe_read`.
//! - `log`: the one reader of the lifeboat's log (its kill lines and the tail of the live and rotated files).
//! - `guests`: `guests.json`, the host's list of macOS guests (helperd writes it, the lifeboat reads it).
//! - `swap`: can swap grow? The lifeboat's "swap is stuck" rule, which helperd's `room` also uses.
//! - `mlock::TEXT_REFUSED` and `demote::MAX_UNITS`: the two constants of the lifeboat's other modules that the rules
//!   parser or helperd's verify line need.
//!
//! `bold-lifeboat` re-exports `rules` and `reserve` and these constants at their old paths. Moved code keeps the
//! lifeboat's lint rule (the deny list below), because the lifeboat runs it.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

pub mod checked;
pub mod guests;
pub mod log;
pub mod reserve;
pub mod rules;
pub mod strict;
pub mod swap;

/// The lifeboat's memory lock (`bold-lifeboat` `mlock.rs`).
pub mod mlock {
    /// status.json's `error` for the refusal XNU gives for wiring executable pages (text, EPERM): expected on Apple
    /// silicon (see the module comment of `bold-lifeboat` `mlock.rs`). helperd's verify line matches it.
    pub const TEXT_REFUSED: &str = "text: errno 1 (EPERM)";
}

/// The lifeboat's demotions (`bold-lifeboat` `demote.rs`).
pub mod demote {
    /// At most this many swarm units are held at once (`cpu_swarm.max_units` is at most this).
    pub const MAX_UNITS: u32 = 16;
}
