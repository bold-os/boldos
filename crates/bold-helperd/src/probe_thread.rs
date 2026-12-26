//! The launchd probe thread (`docs/history/resource-guard-full.md`, "helperd itself"): every `EVERY` it asks launchd about the
//! lifeboat's job and keeps the answer in `probe.rs`'s cache, which `status` and `verify` read with its age.

use crate::probe::record;
use crate::Ctx;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the probe thread asks launchd.
pub const EVERY: Duration = Duration::from_secs(10);

/// The labels the probe thread asks about: the lifeboat's, in production only (a test rig has no lifeboat job; the
/// supervisor's comes from the watchdog).
fn labels(ctx: &Ctx) -> Vec<String> {
    let cfg = &ctx.cfg;
    if cfg.launchctl.as_os_str().is_empty() || cfg.test_mode {
        return Vec::new();
    }
    vec![crate::plists::label("lifeboat")]
}

/// Start the probe thread (nothing to start when there is nothing to ask). Err when no thread can be had: the
/// caller reports it, and the facts then read as unknown.
pub fn start(ctx: Arc<Ctx>, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    let labels = labels(&ctx);
    if labels.is_empty() {
        return Ok(());
    }
    std::thread::Builder::new()
        .name("helperd-probe".into())
        .spawn(move || {
            let mut n: u32 = 0;
            while !stop.load(Ordering::SeqCst) {
                // Every 6th pass (about a minute): the swap reserve, made again once free space allows.
                if n.is_multiple_of(6) {
                    crate::lifeboat::keep_reserve(&ctx);
                }
                n = n.wrapping_add(1);
                for l in &labels {
                    let o = crate::deadman::launchctl(&ctx.cfg, &["print", &format!("system/{l}")]);
                    record(&ctx.guard.probe, l, &o);
                }
                let until = Instant::now() + EVERY;
                while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        })
        .map(|_| ())
}
