//! The swap reserve (`docs/history/lifeboat-design-and-experiments.md`, "The swap reserve"). A root-owned file of real zero blocks,
//! `<state>/swap.reserve` (500 MiB, mode 0600), on the data volume. Swap lives on the VM volume, which shares its
//! APFS container with the data volume, so deleting this file gives swap room to grow a swap file (XNU makes 1 GB
//! swap files and falls back to smaller ones, down to 256 MB).
//!
//! - helperd makes it at its lifeboat reconcile, only while free space is above `CREATE_ABOVE_MB`.
//! - The lifeboat deletes it (one unlink, no allocation) when free space falls below `RELEASE_BELOW_MB`. It does so
//!   in dry run too: deleting its own file is not a kill. It is independent of the disk rule (which ships off).
//!
//! This is a margin, not the fix: at 1 GB of swap growth every 3 s, 500 MB buys seconds.
//!
//! Free space is in MB (2^20 bytes), the lifeboat's `Sys::free_mb`. `u64::MAX` means unknown: neither function acts.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The file name in the lifeboat's state directory.
pub const FILE: &str = "swap.reserve";
/// The reserve's size.
pub const BYTES: u64 = 500 << 20;
/// The lifeboat deletes the reserve when free space is below this. 2 GB, not 1: after a failed swap-file create XNU
/// waits `vm_swapfile_creation_delay_ns` (15 s, xnu-12377) before it tries again, so the room must exist before the
/// first 1 GB create fails (2026-12-12 Codex review; at 1 GB the reserve came after the failure).
pub const RELEASE_BELOW_MB: u64 = 2048;
/// helperd makes the reserve only when free space is above this.
pub const CREATE_ABOVE_MB: u64 = 4096;

/// Delete the reserve now?
pub fn should_release(free_mb: u64, present: bool) -> bool {
    present && free_mb < RELEASE_BELOW_MB
}

/// Make the reserve now?
pub fn should_create(free_mb: u64, present: bool) -> bool {
    !present && free_mb != u64::MAX && free_mb > CREATE_ABOVE_MB
}

/// Is the reserve there: a regular file (not a link), owned by `owner`, not empty. `symlink_metadata` builds its
/// C path on the stack for a path this short: no allocation.
pub fn present(path: &Path, owner: u32) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_type().is_file() && m.uid() == owner && m.len() > 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn released_only_below_the_floor_and_made_only_above_the_high_mark() {
        assert!(should_release(500, true), "below 2 GB: delete it");
        assert!(!should_release(500, false), "nothing to delete");
        assert!(!should_release(RELEASE_BELOW_MB, true), "at the floor");
        assert!(!should_release(u64::MAX, true), "unknown: keep it");
        assert!(should_create(CREATE_ABOVE_MB + 1, false), "above 4 GB");
        assert!(!should_create(CREATE_ABOVE_MB + 1, true), "already there");
        assert!(!should_create(CREATE_ABOVE_MB, false), "at the mark");
        assert!(!should_create(2_000, false), "between the two: never");
        assert!(!should_create(u64::MAX, false), "unknown: do not make it");
    }

    #[test]
    fn only_our_own_regular_file_counts_as_present() {
        let d = std::env::temp_dir().join(format!("lifeboat-reserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(FILE);
        let me = bold_sys::euid();
        assert!(!present(&f, me), "absent");
        std::fs::write(&f, b"").unwrap();
        assert!(!present(&f, me), "empty");
        std::fs::write(&f, b"x").unwrap();
        assert!(present(&f, me));
        // Negative controls: another owner, and a link to our own file.
        assert!(!present(&f, me.wrapping_add(1)));
        let l = d.join("link");
        std::os::unix::fs::symlink(&f, &l).unwrap();
        assert!(!present(&l, me), "a link is not the reserve");
        let _ = std::fs::remove_dir_all(&d);
    }
}
