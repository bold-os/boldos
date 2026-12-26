//! Admission (R1.8, `docs/parts/room.md`): the `room` verdict and the slot directory, as helperd and the CLI agree on them.
//!
//! `room` answers one question before a heavy job starts: does this Mac have room for it now? helperd computes the
//! verdict (`bold_helperd::admit`). `boldos room` exits 0 when a job may start and 5 when it may not (the verdict is in
//! the output), and `boldos slot run -- CMD` asks it before a start above the floor.

/// The verdict of `room`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Start the work.
    Ok,
    /// Busy: wait, or queue the work (`boldos slot`).
    Wait,
    /// Overloaded, or the disk is nearly full: do not start; fix that first.
    Stop,
    /// A reading could not be read. A caller treats it like `Stop`.
    Unknown,
    /// Start, but free disk space soon: waiting does not free disk.
    LowDisk,
}

impl Verdict {
    pub const ALL: [Verdict; 5] = [
        Verdict::Ok,
        Verdict::Wait,
        Verdict::Stop,
        Verdict::Unknown,
        Verdict::LowDisk,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Verdict::Ok => "OK",
            Verdict::Wait => "WAIT",
            Verdict::Stop => "STOP",
            Verdict::Unknown => "UNKNOWN",
            Verdict::LowDisk => "LOW-DISK",
        }
    }

    /// What a caller does on the verdict (`docs/parts/room.md`).
    pub fn meaning(self) -> &'static str {
        match self {
            Verdict::Ok => "Start the work.",
            Verdict::Wait => "The Mac is busy. Wait, or queue the work with boldos slot run.",
            Verdict::Stop => "Overloaded, or the disk is below its STOP line. Do not start.",
            Verdict::Unknown => "A reading failed. Treat it like STOP.",
            Verdict::LowDisk => "Start, but free disk space soon (boldos disk).",
        }
    }

    pub fn parse(s: &str) -> Option<Verdict> {
        Verdict::ALL.into_iter().find(|v| v.name() == s)
    }

    /// The exit code of `boldos room`, from the contract's table: 0 (`ok`) when a job may start (`go`), else 5
    /// (`state_conflict`: not now). The verdict itself is in the output (`data.verdict`), so `boldos room && make`
    /// starts on OK and LOW-DISK only. Before 2026-12-16 the verdicts had their own codes, 10 to 13.
    pub fn code(self) -> i32 {
        if self.go() {
            crate::ExitCode::Ok.code()
        } else {
            crate::ExitCode::StateConflict.code()
        }
    }

    /// May a heavy job start? `Ok` and `LowDisk` only.
    pub fn go(self) -> bool {
        matches!(self, Verdict::Ok | Verdict::LowDisk)
    }
}

/// The shared slot directory (`docs/parts/room.md`, "Where the slots live"). helperd makes it at each start, root-owned and
/// `_boldctl` group, with the slot files in it; the CLI only opens them. `BOLD_TEST_SLOT_DIR` names another (tests).
pub const SLOT_DIR: &str = crate::paths::SLOT_DIR;
/// The most slots any setting can open. helperd makes `slot1` .. `slot<MAX_SLOTS>`.
pub const MAX_SLOTS: u32 = 8;

/// One GB in owner text and in the `*-gb` preferences: 10^9 bytes, as Finder and `boldos disk` count. A Mac sold as
/// "16 GB" of RAM (16 x 2^30 bytes) therefore reads as 17.2 GB.
pub const GB: u64 = 1_000_000_000;

/// `auto` for the LOW-DISK line (`room.low-disk-gb`): this percent of the volume, at most `LOW_DISK_CAP_GB`.
pub const LOW_DISK_PCT: u64 = 15;
pub const LOW_DISK_CAP_GB: u64 = 50;
/// `auto` for the STOP disk line (`room.stop-disk-gb`): this percent of the volume, at most `STOP_DISK_CAP_GB`.
pub const STOP_DISK_PCT: u64 = 5;
pub const STOP_DISK_CAP_GB: u64 = 15;
/// The disk bands of the resource guard (`docs/parts/guard.md`): below the floor free space is low, below the second line it
/// is critical. helperd's reserve and the supervisor's ballast are two reserves with two owners on the same lines.
pub const DISK_FLOOR: u64 = 5_000_000_000;
pub const DISK_CRITICAL: u64 = 1_000_000_000;
/// The bytes either reserve gives back for one write that met a full disk.
pub const DISK_PIECE: u64 = 8 << 20;
/// `auto` for the slot floor and ceiling, by RAM: `(at least this many GB, floor, ceiling)`, largest first. A Mac
/// with less RAM than every row (but some) takes `SLOTS_SMALL`; unknown RAM takes 1 and 1.
pub const SLOTS_BY_RAM_GB: [(u64, u32, u32); 2] = [(64, 2, 4), (32, 2, 3)];
pub const SLOTS_SMALL: (u32, u32) = (1, 2);
/// The file that records recent starts, and whose lock serializes a start above the floor.
pub const STARTS_FILE: &str = "starts";

/// The name of slot `n` (1-based) in the slot directory.
pub fn slot_file(n: u32) -> String {
    format!("slot{n}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_codes_are_the_contracts_go_or_not_now() {
        let codes: Vec<i32> = Verdict::ALL.iter().map(|v| v.code()).collect();
        assert_eq!(codes, [0, 5, 5, 5, 0]);
        for v in Verdict::ALL {
            assert_eq!(Verdict::parse(v.name()), Some(v));
            assert!(crate::ExitCode::from_code(i64::from(v.code())).is_some());
        }
        assert!(Verdict::LowDisk.go() && !Verdict::Unknown.go() && !Verdict::Wait.go());
    }
}
