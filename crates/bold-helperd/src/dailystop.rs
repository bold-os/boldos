//! How another disk task stops the daily report (`daily.rs`): the cleanup and an asked report come first. It is a module of
//! its own because `disk.rs` and `autoclean.rs` call it and `daily.rs` uses both.

use crate::diskbase::LOCK;
use crate::Ctx;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The daily report's name on the lock.
pub(crate) const HOLDER: &str = "disk.daily";
/// The worker of the daily report must stop. helperd has one daily report, so one flag.
pub(crate) static STOP: AtomicBool = AtomicBool::new(false);

/// Does the daily report run now?
pub fn running(ctx: &Ctx) -> bool {
    ctx.app_holder(LOCK).is_some_and(|h| h.verb == HOLDER)
}

/// Stop the daily report, if it runs, and wait until its lock is free (5 s at most).
pub fn give_way(ctx: &Ctx) {
    let start = Instant::now();
    while running(ctx) && start.elapsed() < Duration::from_secs(5) {
        STOP.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(10));
    }
}
