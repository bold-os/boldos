//! Can swap grow? The lifeboat's rule (`decide::swap_stuck`, its critical and last-resort tests), shared with helperd's
//! `room`, so both read "swap is in use and one more swap file does not fit" the same way. Pure: the callers read the
//! kernel (`bold_sys::swap_usage`, `bold_sys::sysctl_int_c`, `bold_sys::free_bytes`) and pass the numbers in.

use std::ffi::CStr;

/// Below this much free space on the swap volume, swap counts as stuck: one 1 GB swap file no longer fits.
pub const STUCK_BELOW_MB: u64 = 1024;

/// The volume swap files live on. When it cannot be read, the callers read `/`.
pub const VM_VOLUME: &CStr = c"/System/Volumes/VM";

/// The kernel's swap-file limits (`vm.compressor.swapper.*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Files {
    /// Swap files now (`swapfile_cnt`; when unreadable, as many as the swap in place needs).
    pub count: i64,
    /// The most swap files (`swapfile_limit`; `OLD_LIMIT` when unreadable).
    pub limit: i64,
    /// The size of one swap file, bytes (`swapfile_size_max`; 1 GB when unreadable).
    pub size_max: u64,
}

/// The most swap files of a kernel that does not say (macOS 12: `VM_MAX_SWAP_FILE_NUM`, a constant in the kernel).
pub const OLD_LIMIT: i64 = 100;

impl Files {
    /// Read through `int`, a sysctl reader (`bold_sys::sysctl_int_c`). `total` is the size of all swap now, bytes: a
    /// kernel without these names (macOS 12) still gets a limit, so swap never counts as "can always grow".
    pub fn read(int: impl Fn(&CStr) -> Option<i64>, total: u64) -> Files {
        let size_max = int(c"vm.compressor.swapper.swapfile_size_max")
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0)
            .unwrap_or(1 << 30);
        Files {
            count: int(c"vm.compressor.swapper.swapfile_cnt")
                .unwrap_or_else(|| i64::try_from(total.div_ceil(size_max)).unwrap_or(i64::MAX)),
            limit: int(c"vm.compressor.swapper.swapfile_limit").unwrap_or(OLD_LIMIT),
            size_max,
        }
    }
}

/// Swap can still grow: the free part of swap holds one more file, or a file can be added and its volume has room
/// for it. `avail_swap` and `vm_free` are bytes (`vm_free`: `u64::MAX` when unknown).
pub fn headroom(avail_swap: u64, f: &Files, vm_free: u64) -> bool {
    avail_swap >= f.size_max || (f.count < f.limit && vm_free >= f.size_max)
}

/// Swap is stuck: it is in use, and one more swap file does not fit (no `headroom`, or less than `STUCK_BELOW_MB`
/// free on its volume).
pub fn stuck(used: u64, headroom: bool, vm_free_mb: u64) -> bool {
    used > 0 && (!headroom || vm_free_mb < STUCK_BELOW_MB)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn swap_is_stuck_only_when_in_use_and_no_file_fits() {
        let f = Files {
            count: 4,
            limit: 100,
            size_max: GB,
        };
        assert!(headroom(0, &f, 50 * GB), "a file can be added");
        assert!(!headroom(0, &f, GB / 2), "its volume has no room");
        assert!(headroom(2 * GB, &f, 0), "free swap holds a file");
        let full = Files { count: 100, ..f };
        assert!(!headroom(0, &full, 50 * GB), "at the file limit");
        assert!(stuck(GB, false, 50_000));
        assert!(stuck(GB, true, 512), "under 1 GB free");
        assert!(!stuck(0, false, 0), "swap not in use");
        assert!(!stuck(GB, true, 50_000));
    }

    #[test]
    fn unreadable_limits_still_end_swap() {
        let f = Files::read(|_| None, 5 * GB / 2);
        assert_eq!((f.count, f.limit, f.size_max), (3, OLD_LIMIT, GB));
        assert!(headroom(0, &f, 50 * GB), "3 of 100 files: swap can grow");
        let full = Files::read(|_| None, 100 * GB);
        assert!(!headroom(0, &full, 50 * GB), "all files in use: it cannot");
        let said = Files::read(|_| Some(7), 100 * GB);
        assert_eq!(
            (said.count, said.limit),
            (7, 7),
            "the kernel's own numbers win"
        );
    }
}
