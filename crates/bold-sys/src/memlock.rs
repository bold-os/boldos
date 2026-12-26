//! Lock a daemon's own code and stack in RAM, once at start. SAFE code: the one audited call it makes is
//! `crate::lock_range` (and `region_of`, `page_size`), which live in `lib.rs` and carry the `unsafe`. This module forbids
//! `unsafe_code` itself, so it can never grow a site of its own (`scripts/rust-safety.sh` counts none here).
//!
//! Moved here from `bold-lifeboat/src/mlock.rs` on 2026-12-19, the generic part only, so that the lifeboat and the CPU
//! ledger (`bold-cpu`, a row of the root supervisor tree) lock the same way. What stayed in the lifeboat: the JSON
//! writer for its status.json, the `mlock` log line and the guest note. The behavior is the same.
//!
//! Why (docs/history/lifeboat-design-and-experiments.md, section 10, "Memory locking"): in L9 on the test Mac free pages
//! fell to 885-988 against the kernel reserve (about 906). A process that faults on a page of its own code or stack there
//! waits for a free page like every other thread. Wired pages never fault. `mlockall` returns ENOSYS on macOS, so two
//! explicit ranges are locked through `lock_range`:
//!
//! - **text**: the VM region (`region_of`) that holds the daemon's code, and the region of `lock_range` when that is
//!   another one. Both are this binary's `__TEXT`. The caller passes one code address.
//! - **stack**: `STACK_BYTES` below the current stack position, and `ABOVE_BYTES` above it (the frames of `main` and
//!   the daemon that are already live), page-aligned and clamped to the stack region. The range is touched first in
//!   safe Rust (`touch_stack`), so its pages exist before they are wired. It is the stack of the CALLING thread.
//!
//! Not fatal: a failure is returned and the daemon runs unlocked. What it cannot do: the code of the system libraries
//! (libsystem in the shared cache) is not locked, the heap is not locked, and a system call can still wait for pages
//! inside the kernel.
//!
//! **The text lock is refused on Apple silicon (EPERM), root or not.** XNU's `vm_map_wire_nested` (osfmk/vm/vm_map.c)
//! rejects wiring any executable entry of a user map "to preserve code-signing" (KERN_PROTECTION_FAILURE, which
//! mlock returns as EPERM) unless the code-signing monitor exempts the address space. Seen on a dev Mac as non-root
//! (text EPERM, stack locked); read in the source for root. It is still tried: an exempt box would lock it. The
//! stack lock is the part that works.

#![forbid(unsafe_code)]

/// The stack locked below the position at start (a poll loop runs a few frames deep from there).
pub const STACK_BYTES: usize = 256 << 10;
/// The live frames above the position at start (`main`, `daemon`, the std start code).
pub const ABOVE_BYTES: usize = 64 << 10;
/// A text region larger than this is not the daemon's own code: it is not locked.
pub const TEXT_MAX: usize = 64 << 20;

/// What `lock_self` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Locked {
    /// KiB of text wired (0: none).
    pub text_kb: u64,
    /// KiB of stack wired (0: none).
    pub stack_kb: u64,
    /// The first failure: which range, and the errno (0: the range could not be found).
    pub error: Option<(&'static str, i32)>,
}

impl Locked {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.text_kb > 0 && self.stack_kb > 0
    }

    /// The first failure as text, `"<range>: <why>"` (`text: errno 1 (EPERM)`), or None when nothing failed. This is the
    /// `error` of a status.json `mlock` object.
    pub fn error_text(&self) -> Option<String> {
        self.error.map(|(what, e)| format!("{what}: {}", why(e)))
    }
}

/// The errno as text (`errno 12 (ENOMEM)`), or "no region" for 0.
pub fn why(e: i32) -> String {
    let name = match e {
        0 => return "no region".into(),
        1 => "EPERM",
        12 => "ENOMEM",
        22 => "EINVAL",
        35 => "EAGAIN",
        78 => "ENOSYS",
        _ => "",
    };
    if name.is_empty() {
        format!("errno {e}")
    } else {
        format!("errno {e} ({name})")
    }
}

fn page_down(x: usize, page: usize) -> usize {
    x & !page.wrapping_sub(1)
}

fn page_up(x: usize, page: usize) -> usize {
    page_down(x.saturating_add(page.wrapping_sub(1)), page)
}

/// The stack range to lock, pure: `[pos - below, pos + above)` rounded out to pages and clamped to the region
/// `[start, end)`. None when the region does not hold `pos`, the page size is not a power of two, or the range is
/// empty.
pub fn stack_range(
    pos: usize,
    start: usize,
    end: usize,
    page: usize,
    below: usize,
    above: usize,
) -> Option<(usize, usize)> {
    if !page.is_power_of_two() || pos < start || pos >= end {
        return None;
    }
    let lo = page_down(pos.saturating_sub(below), page).max(start);
    let hi = page_up(pos.saturating_add(above), page).min(end);
    (hi > lo).then(|| (lo, hi.saturating_sub(lo)))
}

/// Write every byte of a `STACK_BYTES` buffer on the stack below the caller's frame, so those pages exist.
/// `black_box` keeps the buffer and its writes.
#[inline(never)]
fn touch_stack() {
    let mut buf = [1u8; STACK_BYTES];
    std::hint::black_box(&mut buf);
}

/// The text region holding `addr`, locked whole: Ok(region) or Err(errno; 0: no region, or one over `TEXT_MAX`).
fn lock_text(pid: i32, addr: usize) -> Result<crate::Region, i32> {
    let r = crate::region_of(pid, addr).ok_or(0)?;
    if r.len > TEXT_MAX {
        return Err(0);
    }
    crate::lock_range(r.start, r.len)?;
    Ok(r)
}

/// Lock the text and the stack (see the module comment). `code_addr` is the address of a function of the calling
/// binary (`my_daemon as *const () as usize`): the region that holds it is the text to lock. Call once, single-threaded,
/// before the main loop; the stack that is locked is the calling thread's. Never fails: a failure is returned in `error`
/// and the rest is still tried.
#[inline(never)]
pub fn lock_self(code_addr: usize) -> Locked {
    let mut out = Locked::default();
    let pid = i32::try_from(std::process::id()).unwrap_or(0);
    let Some(page) = crate::page_size() else {
        out.error = Some(("page size", 0));
        return out;
    };
    let lock_fn = crate::lock_range as *const () as usize;
    match lock_text(pid, code_addr) {
        Ok(r) => {
            out.text_kb = (r.len >> 10) as u64;
            if !r.contains(lock_fn) {
                match lock_text(pid, lock_fn) {
                    Ok(r2) => out.text_kb = out.text_kb.saturating_add((r2.len >> 10) as u64),
                    Err(e) => out.error = Some(("text", e)),
                }
            }
        }
        Err(e) => out.error = Some(("text", e)),
    }
    touch_stack();
    let marker = 0u8;
    let pos = std::hint::black_box(std::ptr::addr_of!(marker) as usize);
    let stack = crate::region_of(pid, pos)
        .and_then(|r| stack_range(pos, r.start, r.end(), page, STACK_BYTES, ABOVE_BYTES));
    match stack {
        Some((lo, len)) => match crate::lock_range(lo, len) {
            Ok(()) => out.stack_kb = (len >> 10) as u64,
            Err(e) => {
                out.error = out.error.or(Some(("stack", e)));
            }
        },
        None => out.error = out.error.or(Some(("stack", 0))),
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    const P: usize = 16384;

    #[test]
    fn the_stack_range_is_page_aligned_and_clamped_to_the_region() {
        let (start, end) = (0x1_0000_0000usize, 0x1_0080_0000usize);
        let pos = 0x1_007f_f123;
        let (lo, len) = stack_range(pos, start, end, P, STACK_BYTES, ABOVE_BYTES).unwrap();
        assert_eq!(lo % P, 0);
        assert_eq!(len % P, 0);
        assert!(
            lo <= pos - STACK_BYTES && lo + len <= end,
            "clamped to the top of the region"
        );
        assert_eq!(
            lo + len,
            end,
            "64 KiB above runs past the top: clamped there"
        );
        // Deep in the region: below and above in full.
        let mid = start + (4 << 20) + 5;
        let (lo, len) = stack_range(mid, start, end, P, STACK_BYTES, ABOVE_BYTES).unwrap();
        assert_eq!(lo, (mid - STACK_BYTES) & !(P - 1));
        assert_eq!(lo + len, (mid + ABOVE_BYTES + P - 1) & !(P - 1));
        // Near the bottom: clamped to the start.
        assert_eq!(
            stack_range(start + 100, start, end, P, STACK_BYTES, ABOVE_BYTES)
                .unwrap()
                .0,
            start
        );
        // Negative controls: a position outside the region, and a page size that is not a power of two.
        assert_eq!(
            stack_range(end, start, end, P, STACK_BYTES, ABOVE_BYTES),
            None
        );
        assert_eq!(
            stack_range(start - 1, start, end, P, STACK_BYTES, ABOVE_BYTES),
            None
        );
        assert_eq!(
            stack_range(mid, start, end, 3000, STACK_BYTES, ABOVE_BYTES),
            None
        );
        // Near the top of the address space: saturates, never wraps.
        assert!(stack_range(usize::MAX - 10, 0, usize::MAX, P, STACK_BYTES, ABOVE_BYTES).is_some());
    }

    #[test]
    fn the_error_text_names_the_failed_range_and_errno() {
        let l = |error| Locked {
            text_kb: 0,
            stack_kb: 0,
            error,
        };
        assert_eq!(l(None).error_text(), None);
        assert_eq!(
            l(Some(("text", 1))).error_text().as_deref(),
            Some("text: errno 1 (EPERM)")
        );
        assert_eq!(
            l(Some(("stack", 0))).error_text().as_deref(),
            Some("stack: no region")
        );
        assert_eq!(why(12), "errno 12 (ENOMEM)");
        assert_eq!(why(99), "errno 99");
        assert!(
            !Locked {
                text_kb: 1,
                stack_kb: 0,
                error: None
            }
            .ok(),
            "nothing locked on the stack is not ok"
        );
    }

    /// The real call on this process (not root on a dev box): it either locks both ranges or reports an errno that
    /// a non-root caller can get (EPERM, ENOMEM, EAGAIN), and it never crashes. When it locks, the sizes are real.
    #[test]
    fn lock_self_locks_or_reports_a_sane_errno() {
        let l = lock_self(lock_self as *const () as usize);
        match l.error {
            None => {
                assert!(l.ok(), "{l:?}");
                assert!(
                    l.text_kb >= 16 && (l.text_kb as usize) <= TEXT_MAX >> 10,
                    "{l:?}"
                );
                assert!(
                    l.stack_kb as usize >= STACK_BYTES >> 10
                        && l.stack_kb as usize <= (STACK_BYTES + ABOVE_BYTES + 2 * P) >> 10,
                    "{l:?}"
                );
            }
            Some((what, e)) => assert!(
                matches!(what, "text" | "stack") && [1, 12, 35].contains(&e),
                "{l:?}"
            ),
        }
    }
}
