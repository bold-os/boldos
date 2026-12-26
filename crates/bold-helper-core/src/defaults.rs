//! Defaults `Config::under` reads that belong to modules above the core (`docs/roadmap.md`, milestone 1a): the
//! values live here, beside `Config`, and those modules name them from here.

use std::time::Duration;

/// How long `survive::post` waits for the box to come green, and how often it looks (`survive.rs`).
pub const SURVIVE_WAIT: Duration = Duration::from_secs(300);
pub const SURVIVE_POLL: Duration = Duration::from_secs(5);

/// The guard thread's period (`guard.rs`).
pub const GUARD_TICK: Duration = Duration::from_secs(5);
