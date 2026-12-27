//! The decision, pure (`docs/history/lifeboat-design-and-experiments.md` section 4): the level with its hysteresis, the runaway growth rule, the
//! victim order, the disk rule and the CPU runaway rule. No system call and no allocation: the daemon samples the
//! world into a `Sys` and a `Table`, and this module only reads them (and the scratch `mark` bits).

use crate::growth;
use crate::hints::{At, Policy};
use crate::rules::{Rules, Thresholds};
use crate::table::{Proc, Table};

pub const MB: u64 = 1 << 20;
/// After a kill, the next one waits this long (one victim per kill, then 5 s).
pub const KILL_GAP_MS: u64 = 5_000;
/// The disk rule acts at most once per this.
pub const DISK_GAP_MS: u64 = 30_000;
/// A "grower" (critical pressure only) grew at least this much in the last window.
pub const GROWER_MIN_GROWTH: i64 = 64 << 20;
/// The last-resort memory tier: after a kill (or would-kill), the next one waits this long, unless the short gap
/// applies. The kernel-table keys have their own gaps (`crate::sensors::TableGate`, 2026-12-14).
pub const LR_GAP_MS: u64 = 10_000;
/// The last-resort tier's short gap (2026-12-14, after the test Mac choke run 2): after an armed memory-tier kill, the next
/// one may come this soon when, at a poll this long or more after the kill, the trigger still holds and no poll since
/// the kill showed relief (`Relief`). One watch poll (`watch_poll_ms`, 2 s).
pub const LR_FAST_GAP_MS: u64 = 2_000;
/// The last-resort memory tier's hard cap: at most this many of its kills (or would-kills) in any `LR_CAP_WINDOW_MS`.
/// The same count the 10 s gap allowed per minute, so the cap never slows the tier below its old pace. Until
/// 2026-12-14 the kernel-table keys counted here too; they now have only their own gaps
/// (`crate::sensors::TABLE_GAP_MS`).
pub const LR_MAX_PER_MIN: usize = 6;
pub const LR_CAP_WINDOW_MS: u64 = 60_000;
/// Relief after a last-resort kill: available rose this many percentage points over its reading at the kill.
pub const LR_RELIEF_PCT: u32 = 10;
/// The last-resort tier: swap "grew" when it is at least `LR_GROWTH_MIN` bytes above its value this many polls ago.
pub const LR_GROWTH_POLLS: usize = 3;
pub const LR_GROWTH_MIN: u64 = 128 << 20;
/// The last-resort tier: the victim holds at least max(this, `LR_MIN_PCT_RAM` % of RAM).
pub const LR_MIN_BYTES: u64 = 1 << 30;
pub const LR_MIN_PCT_RAM: u64 = 10;
/// The last-resort tier's early trigger: act when the VM volume fills within this, at the swap growth rate over the
/// last `LR_GROWTH_POLLS` polls (L9 run 2 on the test Mac: the lifeboat's last line was at 2044 MB free, 2.5 min before the
/// panic; the no-room trigger needs swap to stop growing first).
pub const LR_HORIZON_MS: u64 = 120_000;
/// With more time than this to a full disk, a role uid's process waits for the growth readings that tell who grows
/// (`Engine::wait_for_readings`). In a VM the trigger came 16 s after the gate opened, and an idle service went (2026-12-26).
pub const LR_KNOW_TTF_MS: u64 = 60_000;
/// That wait ends after this long, however late the polls are, and the next one can begin only so long after it began.
pub const LR_WAIT_MS: u64 = 20_000;
pub const LR_WAIT_AGAIN_MS: u64 = 300_000;
/// The early trigger also holds below this much free space on the VM volume while swap still grows.
pub const LR_EARLY_FREE_MB: u64 = 2048;

/// What the daemon read from the kernel this poll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sys {
    /// The percent act, critical and clear use (`MemAvail::emergency`: the min of `level_pct` and `vm_avail_pct` at
    /// kernel pressure 2 or more, else the level alone; or the test override).
    pub avail_pct: u32,
    /// The percent the runaway gate uses (`gate_pct`: the level, and the page count only when it is low in percent or
    /// in bytes; until 2026-12-14 always the min, `MemAvail::gate`; or the test override).
    pub gate_avail_pct: u32,
    /// `kern.memorystatus_level`, raw (None: unreadable or overridden by a test).
    pub level_pct: Option<u8>,
    /// The page-count percent (`bold_sys::avail_pct`), raw (None: a sysctl is missing, or overridden by a test).
    pub vm_avail_pct: Option<u8>,
    /// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical.
    pub kernel_level: i32,
    /// Swap can still grow (a swap file can be added and the VM volume has room for one), or swap is not full.
    pub swap_headroom: bool,
    pub swap_used: u64,
    /// Free MB on the volume swap uses (`/System/Volumes/VM`; the test override of `free_mb` replaces it too).
    pub vm_free_mb: u64,
    /// The lifeboat deleted its swap reserve (`crate::reserve`) since it started.
    pub reserve_released: bool,
    /// `wakeups.thrashing_detected` moved, or swap-ins ran at the thrash rate, since the last poll.
    pub thrash: bool,
    /// Swap-ins since the last poll (`vm.compressor.swapper.swapins_total`). None: unreadable, or the first poll.
    pub swapin_delta: Option<u64>,
    /// Swap-outs since the last poll (`vm.compressor.swapper.swapouts_total`). None as above. Logged only: no rule
    /// reads it (its lead time before an overload is not measured yet).
    pub swapout_delta: Option<u64>,
    /// Free MB on the data volume.
    pub free_mb: u64,
    /// The supervisor's ballast.
    pub ballast: Ballast,
    pub load1: f64,
    pub ncpu: u32,
    /// `hw.memsize`.
    pub mem_bytes: u64,
}

/// The supervisor's disk ballast, as the disk rule sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ballast {
    /// The file is there and not empty: the supervisor has not freed it yet.
    Present,
    /// Its directory exists and the file is gone or empty: the supervisor freed it.
    Spent,
    /// The directory is not there (or cannot be read): the lifeboat cannot tell. Never counts as spent.
    Unknown,
    /// The rules say this box has no ballast (`"ballast": null`): the floor alone decides.
    None,
}

impl Ballast {
    pub fn name(self) -> &'static str {
        match self {
            Ballast::Present => "present",
            Ballast::Spent => "spent",
            Ballast::Unknown => "unknown",
            Ballast::None => "none",
        }
    }
    /// May the disk rule act?
    pub fn spent(self) -> bool {
        matches!(self, Ballast::Spent | Ballast::None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Normal,
    Act,
    Critical,
}

impl Level {
    pub const ALL: [Level; 3] = [Level::Normal, Level::Act, Level::Critical];

    pub fn name(self) -> &'static str {
        match self {
            Level::Normal => "normal",
            Level::Act => "act",
            Level::Critical => "critical",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A rules `disposable` entry, at act (with growth or thrash) or critical.
    Disposable,
    /// The runaway growth rule.
    Runaway,
    /// At critical: the largest tree that grew in the last window and holds at least `grower_min_mb`.
    Grower,
    /// The disk rule (off by default): below the floor, the ballast spent, free space falling, and a writer at
    /// `disk_min_write_mb_s` or more on 2 consecutive polls.
    Disk,
    /// The CPU runaway rule (off by default).
    Cpu,
    /// A target of the owner's policy file (`crate::hints`): at act (no growth needed) a tier with level act, at
    /// critical every tier; the lowest (tier rank, line rank) first, then the largest tree.
    Policy,
    /// The CPU ladder's last step (`rules.json` `cpu_spin`; `crate::demote`): a process of the policy's uid stuck at
    /// `pct` % of one core, demoted first and still stuck at `kill_tier_after_s` (a tier with `"cpu": "kill"`) or
    /// `kill_after_s` (unclassified, mode `uid`, the host loaded). SIGKILL, the process alone.
    CpuSpin,
    /// The I/O-rate rule's last step (`io_hog`): a tier member with `"cpu": "kill"` over `mb_s` for `kill_tier_after_s`.
    /// SIGKILL, the process alone.
    IoHog,
    /// The disk-fill stage's last step (`disk_fill`, needs `disk_rule`): under `kill_below_mb` free, the biggest writer of
    /// the policy's uid in its fill streak (a `demote-only` tier is never chosen). SIGKILL, the process alone.
    DiskFill,
}

impl Why {
    /// Every kind: `kills::Book::load` drops a saved kill whose kind is not here.
    pub const ALL: [Why; 9] = [
        Why::Disposable,
        Why::Runaway,
        Why::Grower,
        Why::Disk,
        Why::Cpu,
        Why::Policy,
        Why::CpuSpin,
        Why::IoHog,
        Why::DiskFill,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Why::Disposable => "disposable",
            Why::Runaway => "runaway",
            Why::Grower => "grower",
            Why::Disk => "disk",
            Why::Cpu => "cpu",
            Why::Policy => "policy",
            Why::CpuSpin => "cpu-spin",
            Why::IoHog => "io-hog",
            Why::DiskFill => "disk-fill",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Decision {
    /// The level changed to this.
    pub transition: Option<Level>,
    /// A tree that meets the runaway rule (logged once per (pid, start) by the daemon).
    pub runaway: Option<usize>,
    /// The row to kill now, and why.
    pub victim: Option<(usize, Why)>,
    /// Poll at the watch cadence.
    pub watch: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub level: Level,
    /// Consecutive samples at or below `act_avail_pct`.
    low: u32,
    /// Consecutive polls with thrash.
    thrash_run: u32,
    /// Thrash held for `thrash_polls` polls inside the runaway gate (set by `level_step`).
    pub thrashing: bool,
    /// Free MB at the previous poll (0: none yet), and whether it fell since.
    prev_free_mb: u64,
    pub free_falling: bool,
    next_kill_ms: u64,
    next_disk_ms: u64,
    last_window_ms: u64,
    /// The last poll that read every footprint (`reading_due`); 0 before the first.
    last_reading_ms: u64,
    /// How many readings came one after the other, none older than `growth::MAX_AGE_MS` at the next.
    readings: u32,
    /// When the last wait for readings began (`wait_for_readings`).
    lr_wait_ms: Option<u64>,
    /// The length of the window that closed last (`window_due`), ms; 0 before the first.
    pub last_window_len_ms: u64,
    /// Swap used at the last `LR_GROWTH_POLLS` polls (a ring) and when each was read, how many are filled, and the
    /// oldest slot.
    swap_hist: [u64; LR_GROWTH_POLLS],
    swap_ms: [u64; LR_GROWTH_POLLS],
    swap_n: usize,
    swap_at: usize,
    /// Set by `last_resort_step`: why the tier's trigger held this poll (None: it did not), and the time until the
    /// VM volume is full at the swap growth seen (None: swap did not grow, or not enough polls yet).
    pub lr_cause: Option<LastResortCause>,
    pub lr_ttf_ms: Option<u64>,
    /// The memory tier's last kill (`note_last_resort`). A kernel-table kill (`crate::sensors`) does not change it.
    lr_last: LastKill,
    /// The times of the memory tier's last `LR_MAX_PER_MIN` kills (a ring), how many are filled, and the oldest slot.
    lr_times: [u64; LR_MAX_PER_MIN],
    lr_times_n: usize,
    lr_times_at: usize,
    /// The thermal pressure level is heavy or worse (set by `crate::sensors` each poll, after its hysteresis): the
    /// CPU ladder demotes after one window and kills a tier member after `demote::THERMAL_KILL_WINDOWS`.
    pub thermal_heavy: bool,
    /// What the host hint in force changes (`crate::host`; set by the daemon each poll; all false: no hint). Only
    /// `shed` is read here: it makes the policy tiers with level act targets. It never touches the last-resort tier.
    pub host: crate::host::Effects,
    /// The recent victims of both tiers. The last-resort tier passes over each one, the uid-scoped rules only over one
    /// that a signal did not end (`Proc::stuck`).
    pub recent: crate::recent::Recent,
}

/// Why the last-resort trigger held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastResortCause {
    /// Swap has no room and grew (or is stuck): `last_resort_trigger`.
    NoRoom,
    /// The VM volume fills within `LR_HORIZON_MS` at the swap growth rate.
    TimeToFull,
    /// Under `LR_EARLY_FREE_MB` free on the VM volume while swap still grows.
    LowFree,
}

impl LastResortCause {
    pub fn name(self) -> &'static str {
        match self {
            LastResortCause::NoRoom => "swap has no room",
            LastResortCause::TimeToFull => "disk full within 120 s at the swap growth rate",
            LastResortCause::LowFree => "under 2048 MB free and swap growing",
        }
    }
}

/// The memory tier's last kill, and what the polls since say about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LastKill {
    #[default]
    None,
    /// A would-kill: the 10 s gap holds (a dry run frees nothing, so its evidence would always say "not relieved").
    Would { at_ms: u64 },
    /// An armed kill, the reading at it, and the first sign of relief that a poll since showed (`relief`; latched).
    /// None: the short gap may apply. Some: the 10 s gap holds, so the kernel gets time to reclaim.
    Armed {
        at_ms: u64,
        base: LrBase,
        relief: Option<Relief>,
    },
}

/// A sign that a last-resort kill relieved the pressure (`relief`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relief {
    /// The kernel pressure level fell below its level at the kill.
    KernelFell,
    /// Available (`avail_pct`) rose `LR_RELIEF_PCT` points or more.
    AvailRose,
    /// Swap used fell by the victim floor (`last_resort_min`) or more.
    SwapFell,
    /// Swap had no room at the kill and has room now (`swap_no_room`).
    SwapRoom,
}

impl Relief {
    pub fn name(self) -> &'static str {
        match self {
            Relief::KernelFell => "the kernel level fell",
            Relief::AvailRose => "available rose 10 points or more",
            Relief::SwapFell => "swap used fell by the victim floor or more",
            Relief::SwapRoom => "swap has room again",
        }
    }
}

/// The reading at a last-resort kill that the short gap compares with (`relief`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LrBase {
    pub kernel_level: i32,
    pub avail_pct: u32,
    pub swap_used: u64,
    /// `swap_no_room` at the kill.
    pub no_room: bool,
    /// The victim floor (`last_resort_min`) at the kill.
    pub floor: u64,
}

impl LrBase {
    pub fn of(s: &Sys, th: &Thresholds) -> Self {
        LrBase {
            kernel_level: s.kernel_level,
            avail_pct: s.avail_pct,
            swap_used: s.swap_used,
            no_room: swap_no_room(s, th),
            floor: last_resort_min(s.mem_bytes),
        }
    }
}

/// Did the pressure fall from `base` (the reading at a last-resort kill) to `now`? The first sign that holds, in the
/// order of `Relief`. Pure.
pub fn relief(base: &LrBase, now: &Sys, th: &Thresholds) -> Option<Relief> {
    if now.kernel_level < base.kernel_level {
        Some(Relief::KernelFell)
    } else if now.avail_pct >= base.avail_pct.saturating_add(LR_RELIEF_PCT) {
        Some(Relief::AvailRose)
    } else if now.swap_used.saturating_add(base.floor) <= base.swap_used {
        Some(Relief::SwapFell)
    } else if base.no_room && !swap_no_room(now, th) {
        Some(Relief::SwapRoom)
    } else {
        None
    }
}

impl Default for Engine {
    fn default() -> Self {
        Engine {
            level: Level::Normal,
            low: 0,
            thrash_run: 0,
            thrashing: false,
            prev_free_mb: 0,
            free_falling: false,
            next_kill_ms: 0,
            next_disk_ms: 0,
            last_window_ms: 0,
            last_reading_ms: 0,
            readings: 0,
            lr_wait_ms: None,
            last_window_len_ms: 0,
            swap_hist: [0; LR_GROWTH_POLLS],
            swap_ms: [0; LR_GROWTH_POLLS],
            swap_n: 0,
            swap_at: 0,
            lr_cause: None,
            lr_ttf_ms: None,
            lr_last: LastKill::None,
            lr_times: [0; LR_MAX_PER_MIN],
            lr_times_n: 0,
            lr_times_at: 0,
            thermal_heavy: false,
            host: crate::host::Effects::default(),
            recent: crate::recent::Recent::default(),
        }
    }
}

/// The level the owner's policy is read at: the engine's level, but at least act while the host asks to shed
/// (`crate::host::Effects::shed`). Pure. It never moves the engine's own level, so the memory rules, the last-resort
/// tier and the mode are as they were.
pub fn policy_level(level: Level, shed: bool) -> Level {
    match level {
        Level::Normal if shed => Level::Act,
        other => other,
    }
}

/// Critical conditions: available at or below the critical line, the kernel at critical, or swap in use that
/// cannot grow WITH a memory signal (available at or below the act line, or the kernel at warn or worse). The m6
/// case (kernel level 4 at 23-27 % available, swap pinned, the disk full) is critical through the kernel level.
/// Swap that cannot grow alone is a full disk, not a memory emergency (2026-12-12 review: a full disk at 76 %
/// available must not start kills).
pub fn critical_now(s: &Sys, th: &Thresholds) -> bool {
    let memory_signal = s.avail_pct <= th.act_avail_pct || s.kernel_level >= 2;
    s.avail_pct <= th.critical_avail_pct
        || s.kernel_level >= 4
        || (!s.swap_headroom && s.swap_used > 0 && memory_signal)
}

/// The last-resort tier's "swap has no headroom": swap is in use AND (it cannot add a swap file, or free space on
/// its volume is below `last_resort_swap_floor_mb`, or the swap reserve was released and free space has not come
/// back above the line where helperd would make it again). Stricter than `swap_headroom` alone, which is false only
/// when not even one swap file fits; `critical_now` keeps the narrow reading.
pub fn swap_no_room(s: &Sys, th: &Thresholds) -> bool {
    s.swap_used > 0
        && (!s.swap_headroom
            || s.vm_free_mb < th.last_resort_swap_floor_mb
            || (s.reserve_released && s.vm_free_mb <= crate::reserve::CREATE_ABOVE_MB))
}

/// Below this much free space on the swap volume, swap counts as stuck: one 1 GB swap file no longer fits. Its own
/// constant: the reserve's release line (`reserve::RELEASE_BELOW_MB`, 2 GB) is earlier on purpose. It lives in
/// `bold_lifeboat_contract::swap` with the rule, which helperd's `room` also uses.
pub use bold_lifeboat_contract::swap::STUCK_BELOW_MB;

/// Swap is at the floor: in use, and no swap file can be added (or less than `STUCK_BELOW_MB` is free).
/// Swap that cannot grow does not grow, so this stands in for growth. The rule is `bold_lifeboat_contract::swap::stuck`.
pub fn swap_stuck(s: &Sys) -> bool {
    bold_lifeboat_contract::swap::stuck(s.swap_used, s.swap_headroom, s.vm_free_mb)
}

/// The last-resort trigger: the kernel at warn or worse, swap with no room, and swap growing (or stuck).
pub fn last_resort_trigger(s: &Sys, th: &Thresholds, swap_grew: bool) -> bool {
    s.kernel_level >= 2 && swap_no_room(s, th) && (swap_grew || swap_stuck(s))
}

/// The time until the VM volume is full, in ms: `vm_free_mb` against swap that grew `grown` bytes in `dt_ms`. None
/// when swap did not grow, the interval is 0, or free space is unknown (`u64::MAX`). Pure.
pub fn time_to_full_ms(vm_free_mb: u64, grown: u64, dt_ms: u64) -> Option<u64> {
    if grown == 0 || dt_ms == 0 || vm_free_mb == u64::MAX {
        return None;
    }
    let ms = u128::from(vm_free_mb)
        .saturating_mul(u128::from(MB))
        .saturating_mul(u128::from(dt_ms))
        .checked_div(u128::from(grown))?;
    Some(u64::try_from(ms).unwrap_or(u64::MAX))
}

/// The early trigger: the kernel at warn or worse, swap in use, and either the VM volume fills within
/// `LR_HORIZON_MS` at the growth seen (`ttf_ms`), or less than `LR_EARLY_FREE_MB` is free while swap still grows
/// (`swap_grew`: at least `LR_GROWTH_MIN` over `LR_GROWTH_POLLS` polls). It does not wait for swap to stop growing.
pub fn last_resort_early(s: &Sys, ttf_ms: Option<u64>, swap_grew: bool) -> Option<LastResortCause> {
    if s.kernel_level < 2 || s.swap_used == 0 {
        return None;
    }
    if ttf_ms.is_some_and(|t| t < LR_HORIZON_MS) {
        Some(LastResortCause::TimeToFull)
    } else if swap_grew && s.vm_free_mb < LR_EARLY_FREE_MB {
        Some(LastResortCause::LowFree)
    } else {
        None
    }
}

/// The whole last-resort trigger: the no-room trigger first, then the early one. Pure.
pub fn last_resort_cause(
    s: &Sys,
    th: &Thresholds,
    swap_grew: bool,
    ttf_ms: Option<u64>,
) -> Option<LastResortCause> {
    if last_resort_trigger(s, th, swap_grew) {
        Some(LastResortCause::NoRoom)
    } else {
        last_resort_early(s, ttf_ms, swap_grew)
    }
}

/// The least footprint a last-resort victim holds: max(1 GB, 10 % of RAM).
pub fn last_resort_min(mem_bytes: u64) -> u64 {
    (mem_bytes / 100)
        .saturating_mul(LR_MIN_PCT_RAM)
        .max(LR_MIN_BYTES)
}

/// A row the last-resort tier may choose: marked `lr_ok`, not pid 0 or 1, not a zombie.
fn lr_live(p: &Proc) -> bool {
    p.lr_ok && p.pid > 1 && p.stat != 5
}

/// Is `p` a scoped process of a role uid (`protect::is_role`: exactly `roles.json`'s `role_uids`, which postinstall
/// writes as `_boldsvc`; never a uid range)?
fn role_row(p: &Proc, roles: &[u32]) -> bool {
    p.scoped && crate::protect::is_role(p.uid, roles)
}

/// The own footprint the role uids' choosable processes hold together (`role_row`, `lr_live`). `roles`: from
/// `roles.json`; empty: 0.
pub fn role_hold(t: &Table, roles: &[u32]) -> u64 {
    t.procs
        .iter()
        .filter(|p| role_row(p, roles) && lr_live(p))
        .fold(0u64, |a, p| a.saturating_add(p.lr_fp))
}

/// The last-resort victim: the single process (not a tree) with the largest own footprint, of any uid, among rows
/// the daemon marked `lr_ok`, holding at least `min`. But while the role uids' processes together hold `min` or more
/// (`role_hold`), the largest of THEIRS, whatever its size, before any process of another uid (privilege review P6,
/// 2026-12-14): a `_boldsvc` row split into many processes, each under the floor, drove the pressure, and the tier
/// then killed the owner's largest app. `roles` is `roles.json`'s `role_uids`; with none (an owner's Mac, or no
/// `roles.json`) the order is the one before P6. Pure.
pub fn last_resort_pick(t: &Table, min: u64, roles: &[u32]) -> Option<usize> {
    if !roles.is_empty() && role_hold(t, roles) >= min {
        let mut best: Option<(usize, u64)> = None;
        for (i, p) in t.procs.iter().enumerate() {
            if role_row(p, roles) && lr_live(p) && best.is_none_or(|(_, fp)| p.lr_fp > fp) {
                best = Some((i, p.lr_fp));
            }
        }
        if let Some((i, _)) = best {
            return Some(i);
        }
    }
    // The guests (`crate::guests`): a VM is one process whose footprint is its whole guest RAM, so it is usually the
    // largest, but killing it frees memory without stopping a real grower (2026-12-18, the guest lifeboat design,
    // section 3). Among processes over the floor: a growing process or guest goes before a guest that did not grow; a guest
    // whose slot is `critical` goes after every other candidate. Without a guest the order is the one above.
    let (mut other, mut growing, mut guest, mut crit): (Cand, Cand, Cand, Cand) =
        (None, None, None, None);
    for (i, p) in t.procs.iter().enumerate() {
        if !lr_live(p) || p.lr_fp < min {
            continue;
        }
        let slot = match (p.guest, p.guest_crit) {
            (true, true) => &mut crit,
            (true, false) => &mut guest,
            (false, _) => &mut other,
        };
        keep_largest(slot, i, p.lr_fp);
        let grew = if p.guest {
            p.guest_grew && !p.guest_crit
        } else {
            lr_growing(p)
        };
        if grew {
            keep_largest(&mut growing, i, p.lr_fp);
        }
    }
    let guest_idle = guest
        .and_then(|(i, _)| t.get(i))
        .is_some_and(|p| !p.guest_grew);
    let pick = match (other, guest) {
        _ if guest_idle && growing.is_some() => growing,
        (Some((_, ofp)), Some((_, gfp))) if gfp > ofp => guest,
        _ => other.or(guest).or(crit),
    };
    pick.map(|(i, _)| i)
}

/// A last-resort victim: one process, or a whole process group (then `row` is its leader).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LrPick {
    pub row: usize,
    pub group: Option<LrGroup>,
}

/// Did the role uids' choosable processes grow together: by `growth::FLAT_BYTES` since the last reading, or in one of
/// the `growth::FLAT_STEPS` steps before it? Summed, so many small processes that grow a little each count (privilege
/// review P6). A process with no reading yet counts with its whole footprint: what is not known is not "did not grow".
fn roles_grew(t: &Table, roles: &[u32]) -> bool {
    let sum = |f: &dyn Fn(&Proc) -> i64| {
        t.procs
            .iter()
            .filter(|p| role_row(p, roles) && lr_live(p))
            .fold(0i64, |a, p| a.saturating_add(f(p)))
    };
    sum(&|p| p.reads.since(p.lr_fp)) >= growth::FLAT_BYTES
        || (0..growth::FLAT_STEPS).any(|k| sum(&|p| p.reads.step(k)) >= growth::FLAT_BYTES)
}

/// Do readings already show that the role uids grow? Unlike `roles_grew`, a process with nothing to compare is no growth.
pub fn roles_seen_growing(t: &Table, roles: &[u32]) -> bool {
    (0..growth::FLAT_STEPS).any(|k| {
        t.procs
            .iter()
            .filter(|p| role_row(p, roles) && lr_live(p))
            .fold(0i64, |a, p| a.saturating_add(p.reads.known_step(k)))
            >= growth::FLAT_BYTES
    })
}

/// `Engine::wait_for_readings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    No,
    /// This poll is the first of the wait: one log line.
    Begins,
    Goes,
}

/// The exception to "role uids first" (`last_resort_pick`): the role uids hold `min` together but did not grow
/// (`roles_grew`), and a process of another uid that holds `min` itself grows fast (`growth::Readings::fast`): that one,
/// the largest if there are more. Without one, a process group that does so as a whole (as `last_resort_group_pick`, but
/// none with a guest or a role uid's process). Never a guest: it grows while it boots, up to its RAM, and a reading
/// cannot tell that from a runaway. None: the order is the usual one. The readings are `growth::GAP_MS` apart and a kill
/// changes none, so two kills 2 s apart see the same growers. Pure, no allocation.
pub fn last_resort_grower(t: &mut Table, min: u64, roles: &[u32], own_pgid: i32) -> Option<LrPick> {
    if roles.is_empty() || role_hold(t, roles) < min || roles_grew(t, roles) {
        return None;
    }
    let mut best: Cand = None;
    for (i, p) in t.procs.iter().enumerate() {
        let other = !p.guest && !crate::protect::is_role(p.uid, roles);
        if other && lr_live(p) && p.lr_fp >= min && p.reads.fast() {
            keep_largest(&mut best, i, p.lr_fp);
        }
    }
    if let Some((row, _)) = best {
        return Some(LrPick { row, group: None });
    }
    group_pick(t, min, own_pgid, Some(roles)).map(|g| LrPick {
        row: g.leader,
        group: Some(g),
    })
}

type Cand = Option<(usize, u64)>;

fn keep_largest(slot: &mut Cand, i: usize, fp: u64) {
    if slot.is_none_or(|(_, best)| fp > best) {
        *slot = Some((i, fp));
    }
}

/// A process the memory rules see growing: its tree grew by this much over the last window (bytes).
pub const LR_GROWING_BYTES: u64 = 32 << 20;

fn lr_growing(p: &Proc) -> bool {
    p.growth >= i64::try_from(LR_GROWING_BYTES).unwrap_or(i64::MAX)
}

/// A last-resort group victim (`last_resort_group_pick`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LrGroup {
    pub pgid: i32,
    /// The leader's row (its pid is the pgid).
    pub leader: usize,
    /// Live members (zombies are left out).
    pub members: usize,
    /// The sum of the members' own footprints.
    pub total: u64,
    /// The largest member's own footprint.
    pub largest: u64,
}

/// The last-resort group victim, for a poll where no single process reaches `min`: the process group (pgid) whose
/// live members' own footprints sum to at least `min`, the largest such total. A group qualifies only when EVERY
/// live member is marked `lr_ok` (so none is on `protect::last_resort`, and each is inside the test tree when one is
/// set), its leader (pid == pgid) is in the table and live, the pgid is not 0, 1 or `own_pgid` (the lifeboat's), no
/// member is pid 0 or 1, and it has at most `kill::MAX_KILL` live members. Pure: it reads the table and uses the
/// scratch `mark` bits (one pass per group; no allocation).
pub fn last_resort_group_pick(t: &mut Table, min: u64, own_pgid: i32) -> Option<LrGroup> {
    group_pick(t, min, own_pgid, None)
}

/// `last_resort_group_pick`. `growing` (the role uids): only a group whose total grows fast, with no guest and no process
/// of a role uid in it (`last_resort_grower`).
fn group_pick(t: &mut Table, min: u64, own_pgid: i32, growing: Option<&[u32]>) -> Option<LrGroup> {
    for p in &mut t.procs {
        p.mark = false;
    }
    let n = t.procs.len();
    // A group with a `critical` guest only when no other group qualifies (`last_resort_pick`).
    let (mut best, mut best_crit): (Option<LrGroup>, Option<LrGroup>) = (None, None);
    for i in 0..n {
        let Some(first) = t.procs.get(i).copied() else {
            break;
        };
        if first.mark {
            continue;
        }
        let pg = first.pgid;
        // Before the pass over the table: few groups grow, so this order stays cheap with many groups.
        let fast = |t: &Table| t.get(t.find(pg)?).map(|l| l.group_reads.fast());
        if growing.is_some() && fast(t) != Some(true) {
            continue;
        }
        let mut ok = pg > 1 && pg != own_pgid;
        let mut crit = false;
        let mut g = LrGroup {
            pgid: pg,
            leader: usize::MAX,
            members: 0,
            total: 0,
            largest: 0,
        };
        for j in i..n {
            let Some(q) = t.procs.get_mut(j) else { break };
            if q.pgid != pg {
                continue;
            }
            q.mark = true;
            if q.stat == 5 {
                continue;
            }
            let out = growing.is_some_and(|roles| q.guest || crate::protect::is_role(q.uid, roles));
            if !q.lr_ok || q.pid <= 1 || out {
                ok = false;
                continue;
            }
            crit |= q.guest_crit;
            g.members = g.members.saturating_add(1);
            g.total = g.total.saturating_add(q.lr_fp);
            g.largest = g.largest.max(q.lr_fp);
            if q.pid == pg {
                g.leader = j;
            }
        }
        if ok && g.leader != usize::MAX && g.members <= crate::kill::MAX_KILL && g.total >= min {
            let slot = if crit { &mut best_crit } else { &mut best };
            if slot.is_none_or(|b| g.total > b.total) {
                *slot = Some(g);
            }
        }
    }
    best.or(best_crit)
}

/// The page count (`vm_avail_pct`) opens the runaway gate only at or below this percent, or (`RUNAWAY_GATE_VM_MAX_MB`)
/// when what it counts as available is that small in bytes (2026-12-14, the dry run on the owner's Mac: `docs/parts/lifeboat.md`,
/// "The runaway gate on a big Mac").
pub const RUNAWAY_GATE_VM_FLOOR_PCT: u8 = 10;
/// The page count also counts for the gate when its available bytes (`vm_avail_pct` of RAM) are at most this. On a
/// 16 GB box that is 50 %, above the 40 % gate line, so the test Mac (L8b: the gate opened at 38 % with the level at 91) is
/// unchanged; on a 64 GB box it is 12.5 %, so a busy workstation resting at 21-39 % stays closed.
pub const RUNAWAY_GATE_VM_MAX_MB: u64 = 8192;

/// The percent the runaway gate reads (`Sys::gate_avail_pct`): `kern.memorystatus_level`, and the page count with it
/// (the min) only when the page count is at most `RUNAWAY_GATE_VM_FLOOR_PCT` or counts at most
/// `RUNAWAY_GATE_VM_MAX_MB` available. The level alone when the page count does not count; the page count alone
/// when the level is missing; None when both are. Pure.
///
/// Before 2026-12-14 this was the min of the two always (`MemAvail::gate`, 0.1.21). On the owner's Mac (64 GB) the page count
/// rests at about 39 % and read 21-24 % with the level at 56-65 % and kernel pressure 1, so the gate was open on a
/// healthy Mac and the dry run would have killed 6 image-generation runs (13 GB, growing 2-5.6 GB/min).
pub fn gate_pct(m: bold_sys::MemAvail, mem_bytes: u64) -> Option<u8> {
    let vm = m.vm.filter(|&v| {
        let bytes = (mem_bytes / 100).saturating_mul(u64::from(v));
        v <= RUNAWAY_GATE_VM_FLOOR_PCT || bytes <= RUNAWAY_GATE_VM_MAX_MB.saturating_mul(MB)
    });
    match (m.level, m.vm) {
        (Some(l), _) => Some(vm.map_or(l, |v| l.min(v))),
        (None, v) => v,
    }
}

/// The two percents the rules use: (gate, emergency). A test override (`BOLD_TEST_LIFEBOAT_AVAIL_FILE`) replaces both.
/// Otherwise the gate is `gate_pct` (the level, and the page count with it only when that is low in percent or
/// in bytes; the runaway gate only; `mem_bytes` is `hw.memsize`) and the emergency value is
/// that min while the kernel pressure level is 2 or more, else the level alone (`MemAvail::emergency`: act, critical,
/// clear). 100 only when the reading needed cannot be read (as before).
pub fn avails(
    overridden: Option<u64>,
    mem: bold_sys::MemAvail,
    kernel_level: i32,
    mem_bytes: u64,
) -> (u32, u32) {
    match overridden {
        Some(v) => {
            let v = u32::try_from(v.min(100)).unwrap_or(100);
            (v, v)
        }
        None => (
            gate_pct(mem, mem_bytes).map_or(100, u32::from),
            mem.emergency(kernel_level).map_or(100, u32::from),
        ),
    }
}

/// The runaway gate: short memory (`gate_avail_pct`, from `gate_pct`) or kernel pressure. Swap size alone never arms
/// it (decision D10).
pub fn runaway_gate(s: &Sys, th: &Thresholds) -> bool {
    s.gate_avail_pct <= th.runaway_gate_avail_pct || s.kernel_level >= 2
}

/// The largest `tree_fp` among rows that pass `pred`. `minimal`: skip a row with a passing descendant (the
/// descendant holds the growth: kill the smallest tree that explains it). A stuck row is not chosen, but it still counts
/// as that descendant: its parent must not die for the growth of a child that no signal ends.
fn pick(t: &mut Table, pred: impl Fn(&Proc) -> bool + Copy, minimal: bool) -> Option<usize> {
    if minimal {
        t.mark_ancestors(pred);
    }
    let mut best: Option<(usize, u64)> = None;
    for (i, p) in t.procs.iter().enumerate() {
        if p.stuck || !pred(p) || (minimal && p.mark) {
            continue;
        }
        if best.is_none_or(|(_, fp)| p.tree_fp > fp) {
            best = Some((i, p.tree_fp));
        }
    }
    best.map(|(i, _)| i)
}

/// May the policy choose this row at `level`? Its tier names it (by a matcher or a pid line), it is eligible, or it
/// is a shell a pid line made a group unit (`Proc::shell_unit`), and its tier's level is reached.
fn policy_ok(p: &Proc, pol: &Policy, level: Level) -> bool {
    let Some(t) = p.tier(pol) else { return false };
    let reachable = match level {
        Level::Normal => false,
        Level::Act => t.at == At::Act,
        Level::Critical => t.at != At::Never,
    };
    let live = p.eligible() || (p.shell_unit && p.scoped && p.stat != 5 && p.pid > 1);
    reachable && live && p.uid == pol.uid
}

/// The order key of a policy target: (tier rank, line rank). A row a matcher named has line rank 0.
pub fn policy_key(p: &Proc, pol: &Policy) -> (u32, u32) {
    let tier = p.tier(pol).map_or(u32::MAX, |t| t.rank);
    let line = p.pid_line(pol).map_or(0, |l| l.rank);
    (tier, line)
}

/// The policy victim at `level`: the lowest key, then the largest tree. Pure.
pub fn policy_pick(t: &Table, pol: &Policy, level: Level) -> Option<usize> {
    let mut best: Option<(usize, (u32, u32), u64)> = None;
    for (i, p) in t.procs.iter().enumerate() {
        if p.stuck || !policy_ok(p, pol, level) {
            continue;
        }
        let k = policy_key(p, pol);
        if best.is_none_or(|(_, bk, fp)| k < bk || (k == bk && p.tree_fp > fp)) {
            best = Some((i, k, p.tree_fp));
        }
    }
    best.map(|(i, _, _)| i)
}

impl Engine {
    /// One sample into the level machine. Returns the new level when it changed.
    pub fn level_step(&mut self, s: &Sys, th: &Thresholds) -> Option<Level> {
        self.low = if s.avail_pct <= th.act_avail_pct {
            self.low.saturating_add(1)
        } else {
            0
        };
        self.thrash_run = if s.thrash {
            self.thrash_run.saturating_add(1)
        } else {
            0
        };
        self.thrashing = self.thrash_run >= th.thrash_polls && runaway_gate(s, th);
        let act = self.low >= th.act_samples || self.thrashing;
        let clear = s.avail_pct >= th.clear_avail_pct && s.kernel_level <= 1;
        let next = if critical_now(s, th) {
            Level::Critical
        } else if act {
            Level::Act
        } else if clear {
            Level::Normal
        } else if self.level == Level::Critical {
            Level::Act
        } else {
            self.level
        };
        let changed = next != self.level;
        self.level = next;
        changed.then_some(next)
    }

    /// Does a growth window close at `now_ms`? (The first call opens the first window.)
    pub fn window_due(&mut self, now_ms: u64, th: &Thresholds) -> bool {
        let len = th.runaway_window_s.saturating_mul(1000);
        if self.last_window_ms == 0 {
            self.last_window_ms = now_ms.max(1);
            return false;
        }
        if now_ms.saturating_sub(self.last_window_ms) >= len {
            self.last_window_len_ms = now_ms.saturating_sub(self.last_window_ms);
            self.last_window_ms = now_ms;
            return true;
        }
        false
    }

    /// Does this poll read the footprint of every process (`crate::growth`)? While the runaway gate is `open` (the
    /// last-resort trigger holds only then), `growth::GAP_MS` after the last time. Returns the ms since then.
    pub fn reading_due(&mut self, now_ms: u64, open: bool) -> Option<u64> {
        let since = now_ms.saturating_sub(self.last_reading_ms);
        if !open || since < growth::GAP_MS {
            return None;
        }
        self.readings = if since > growth::MAX_AGE_MS {
            1
        } else {
            self.readings.saturating_add(1)
        };
        self.last_reading_ms = now_ms;
        Some(since)
    }

    /// Does the kill of a role uid's process wait, because the readings cannot name a grower yet
    /// (`growth::KNOWN_READINGS`)? Only when the trigger is a forecast with time left (`LR_KNOW_TTF_MS`), the volume is not
    /// low, and no reading shows that the role uids grow (`roles_grow`). Else, and after `LR_WAIT_MS`, the usual order acts.
    pub fn wait_for_readings(&mut self, now_ms: u64, s: &Sys, roles_grow: bool) -> Wait {
        if self.lr_cause != Some(LastResortCause::TimeToFull)
            || self.lr_ttf_ms.is_none_or(|t| t <= LR_KNOW_TTF_MS)
            || s.vm_free_mb < LR_EARLY_FREE_MB
            || self.readings >= growth::KNOWN_READINGS
            || roles_grow
        {
            return Wait::No;
        }
        match self.lr_wait_ms.map(|at| now_ms.saturating_sub(at)) {
            Some(gone) if gone < LR_WAIT_MS => Wait::Goes,
            Some(gone) if gone < LR_WAIT_AGAIN_MS => Wait::No,
            _ => {
                self.lr_wait_ms = Some(now_ms);
                Wait::Begins
            }
        }
    }

    /// The bytes a tree must grow in one window to count toward the streak.
    pub fn window_need(th: &Thresholds) -> u64 {
        th.runaway_growth_mb_min
            .saturating_mul(MB)
            .saturating_mul(th.runaway_window_s)
            / 60
    }

    /// A kill (or a would-kill in dry run) happened: the next one waits `KILL_GAP_MS`.
    pub fn note_kill(&mut self, now_ms: u64, why: Why) {
        self.next_kill_ms = now_ms.saturating_add(KILL_GAP_MS);
        if why == Why::Disk {
            self.next_disk_ms = now_ms.saturating_add(DISK_GAP_MS);
        }
    }

    /// The last-resort step for one poll at `now_ms` (call it once per poll): records swap used and says whether the
    /// tier's trigger holds (`last_resort_cause`; the cause and the time to full are kept in `lr_cause` and
    /// `lr_ttf_ms`). Swap "grew" when it is at least `LR_GROWTH_MIN` above its value `LR_GROWTH_POLLS` polls ago; the
    /// growth rate is over the same polls. No allocation.
    pub fn last_resort_step(&mut self, now_ms: u64, s: &Sys, th: &Thresholds) -> bool {
        let len = self.swap_hist.len();
        // Full ring: the slot this poll overwrites holds the sample from `LR_GROWTH_POLLS` polls ago.
        let then = self
            .swap_hist
            .get(self.swap_at)
            .copied()
            .unwrap_or(u64::MAX);
        let then_ms = self.swap_ms.get(self.swap_at).copied().unwrap_or(now_ms);
        let full = self.swap_n >= len;
        let grew = full && s.swap_used >= then.saturating_add(LR_GROWTH_MIN);
        self.lr_ttf_ms = if full {
            time_to_full_ms(
                s.vm_free_mb,
                s.swap_used.saturating_sub(then),
                now_ms.saturating_sub(then_ms),
            )
        } else {
            None
        };
        if let Some(slot) = self.swap_hist.get_mut(self.swap_at) {
            *slot = s.swap_used;
        }
        if let Some(slot) = self.swap_ms.get_mut(self.swap_at) {
            *slot = now_ms;
        }
        self.swap_at = self.swap_at.saturating_add(1).checked_rem(len).unwrap_or(0);
        self.swap_n = self.swap_n.saturating_add(1).min(len);
        self.lr_cause = last_resort_cause(s, th, grew, self.lr_ttf_ms);
        // The evidence about the last kill: the first poll that shows relief latches it.
        if let LastKill::Armed {
            base,
            relief: seen @ None,
            ..
        } = &mut self.lr_last
        {
            *seen = relief(base, s, th);
        }
        self.lr_cause.is_some()
    }

    /// Does the cap (`LR_MAX_PER_MIN` kills in any `LR_CAP_WINDOW_MS`) let the tier act at `now_ms`?
    pub fn last_resort_cap_ok(&self, now_ms: u64) -> bool {
        if self.lr_times_n < LR_MAX_PER_MIN {
            return true;
        }
        let oldest = self.lr_times.get(self.lr_times_at).copied().unwrap_or(0);
        now_ms >= oldest.saturating_add(LR_CAP_WINDOW_MS)
    }

    /// Does the short gap apply at `now_ms`? After an armed memory-tier kill `LR_FAST_GAP_MS` or more ago, the trigger
    /// holds this poll (`last_resort_step` ran first), and no poll since the kill showed relief.
    pub fn last_resort_fast(&self, now_ms: u64) -> bool {
        match self.lr_last {
            LastKill::Armed {
                at_ms,
                relief: None,
                ..
            } => self.lr_cause.is_some() && now_ms >= at_ms.saturating_add(LR_FAST_GAP_MS),
            LastKill::Armed { .. } | LastKill::Would { .. } | LastKill::None => false,
        }
    }

    /// The memory tier's check (call it after `last_resort_step`): the 10 s gap, or the short gap
    /// (`last_resort_fast`), and always inside the cap.
    pub fn last_resort_ready_memory(&self, now_ms: u64) -> bool {
        let gap_over = match self.lr_last {
            LastKill::None => true,
            LastKill::Would { at_ms } | LastKill::Armed { at_ms, .. } => {
                now_ms >= at_ms.saturating_add(LR_GAP_MS)
            }
        };
        (gap_over || self.last_resort_fast(now_ms)) && self.last_resort_cap_ok(now_ms)
    }

    /// The memory tier's last kill (or would-kill).
    pub fn last_kill(&self) -> LastKill {
        self.lr_last
    }

    /// A memory-tier kill happened at `now_ms`. `armed`: the poll's reading, for the short gap; None: a would-kill.
    pub fn note_last_resort(&mut self, now_ms: u64, armed: Option<LrBase>) {
        self.lr_last = match armed {
            None => LastKill::Would { at_ms: now_ms },
            Some(base) => LastKill::Armed {
                at_ms: now_ms,
                base,
                relief: None,
            },
        };
        if let Some(slot) = self.lr_times.get_mut(self.lr_times_at) {
            *slot = now_ms;
        }
        self.lr_times_at = self
            .lr_times_at
            .saturating_add(1)
            .checked_rem(LR_MAX_PER_MIN)
            .unwrap_or(0);
        self.lr_times_n = self.lr_times_n.saturating_add(1).min(LR_MAX_PER_MIN);
    }

    /// The whole decision for one poll. `t` has been through `table::derive` (and its policy fields were set from
    /// `pol` by the daemon). Updates the CPU clocks in `t`.
    pub fn evaluate(
        &mut self,
        now_ms: u64,
        s: &Sys,
        t: &mut Table,
        r: &Rules,
        pol: Option<&Policy>,
    ) -> Decision {
        let th = &r.thresholds;
        let mut d = Decision {
            transition: self.level_step(s, th),
            ..Decision::default()
        };
        let gate = runaway_gate(s, th);
        d.watch = self.level != Level::Normal || gate;

        // The victims that a signal did not end: no rule below chooses one.
        for p in &mut t.procs {
            p.stuck = self.recent.stuck(p.pid, p.start_us, p.pgid, now_ms);
        }
        // The CPU clocks, kept for every eligible row whether or not the rule is on (cheap, and it keeps the
        // rule's state honest when the rules are reloaded with it switched on).
        let cpu_line = u64::from(r.cpu_runaway.cores).saturating_mul(1000);
        let loaded = s.load1 >= f64::from(s.ncpu.max(1));
        for p in &mut t.procs {
            if p.eligible() && p.cpu_milli >= cpu_line && loaded {
                if p.cpu_hot_since == 0 {
                    p.cpu_hot_since = now_ms.max(1);
                }
            } else {
                p.cpu_hot_since = 0;
            }
        }

        let min_runaway = s
            .mem_bytes
            .saturating_mul(u64::from(th.runaway_min_pct_ram))
            / 100;
        let windows = th.runaway_windows;
        let is_runaway =
            move |p: &Proc| p.eligible() && p.streak >= windows && p.tree_fp >= min_runaway;
        d.runaway = if gate {
            pick(t, is_runaway, true)
        } else {
            None
        };

        self.free_falling = self.prev_free_mb > 0 && s.free_mb < self.prev_free_mb;
        self.prev_free_mb = s.free_mb.max(1);
        if now_ms < self.next_kill_ms {
            return d;
        }
        let disp_min = th.disposable_min_mb.saturating_mul(MB);
        let is_disposable = move |p: &Proc| p.eligible() && p.disposable && p.tree_fp >= disp_min;
        let grow_min = th.grower_min_mb.saturating_mul(MB);
        let is_grower =
            move |p: &Proc| p.eligible() && p.tree_fp >= grow_min && p.growth >= GROWER_MIN_GROWTH;

        // The owner's policy first (its tiers are the owner's disposables): at act with no growth or thrash needed,
        // as the owner's user-level reaper does; at critical every tier.
        if let Some(i) =
            pol.and_then(|pol| policy_pick(t, pol, policy_level(self.level, self.host.shed)))
        {
            d.victim = Some((i, Why::Policy));
            return d;
        }
        let memory = match self.level {
            Level::Critical => true,
            Level::Act => d.runaway.is_some() || self.thrashing,
            Level::Normal => false,
        };
        if memory {
            if let Some(i) = pick(t, is_disposable, false) {
                d.victim = Some((i, Why::Disposable));
            } else if let Some(i) = d.runaway {
                d.victim = Some((i, Why::Runaway));
            } else if self.level == Level::Critical || self.thrashing {
                d.victim = pick(t, is_grower, true).map(|i| (i, Why::Grower));
            }
        } else if let Some(i) = d.runaway {
            d.victim = Some((i, Why::Runaway));
        }
        if d.victim.is_some() {
            return d;
        }
        if r.disk_rule
            && s.free_mb < th.disk_floor_mb
            && s.ballast.spent()
            && self.free_falling
            && now_ms >= self.next_disk_ms
        {
            // The highest own write rate among writers at the least rate on 2 consecutive polls.
            let min_rate = th.disk_min_write_mb_s.saturating_mul(MB);
            let mut best: Option<(usize, u64)> = None;
            for (i, p) in t.procs.iter().enumerate() {
                if !p.stuck
                    && p.eligible()
                    && p.write_rate >= min_rate.max(1)
                    && p.write_streak >= 2
                    && best.is_none_or(|(_, w)| p.write_rate > w)
                {
                    best = Some((i, p.write_rate));
                }
            }
            d.victim = best.map(|(i, _)| (i, Why::Disk));
            if d.victim.is_some() {
                return d;
            }
        }
        if r.cpu_runaway.enabled {
            let need = u64::from(r.cpu_runaway.minutes).saturating_mul(60_000);
            let hot = move |p: &Proc| {
                p.eligible()
                    && p.cpu_hot_since > 0
                    && now_ms.saturating_sub(p.cpu_hot_since) >= need
            };
            d.victim = pick(t, hot, true).map(|i| (i, Why::Cpu));
            if d.victim.is_some() {
                return d;
            }
        }
        // The demotion rules' last steps (`crate::demote::step` set each row's wishes at its window; they need a policy).
        // Each wish is checked against the current policy (`demote::kill_ok`): it may have been reloaded since.
        if let Some(pol) = pol {
            use crate::demote::kill_pick;
            use crate::ladder::{K_CPU, K_FILL, K_IO};
            let fill = r.disk_rule.then(|| kill_pick(t, K_FILL, r, pol)).flatten();
            d.victim = fill
                .map(|i| (i, Why::DiskFill))
                .or_else(|| kill_pick(t, K_IO, r, pol).map(|i| (i, Why::IoHog)))
                .or_else(|| kill_pick(t, K_CPU, r, pol).map(|i| (i, Why::CpuSpin)));
        }
        d
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::rules::Mode;
    use crate::table::tests::{p, table, GB};
    use crate::table::{derive, read_footprints, Clock};

    fn calm() -> Sys {
        Sys {
            avail_pct: 60,
            gate_avail_pct: 60,
            level_pct: Some(91),
            vm_avail_pct: Some(60),
            kernel_level: 1,
            swap_headroom: true,
            swap_used: 0,
            vm_free_mb: 100_000,
            reserve_released: false,
            thrash: false,
            swapin_delta: None,
            swapout_delta: None,
            free_mb: 100_000,
            ballast: Ballast::Present,
            load1: 1.0,
            ncpu: 8,
            mem_bytes: 64 * GB,
        }
    }
    fn rules() -> Rules {
        Rules {
            mode: Mode::Armed,
            uids: vec![501],
            ..Rules::default()
        }
    }

    /// The test Mac's ramp (16 GB, one process growing 1 GB every 3 s): the level, the page-count percent and the kernel
    /// pressure level at each step. Pressure stayed 1 to exhaustion and read 2 from the first sample after it.
    const M6_LEVEL: [u8; 15] = [91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 91, 37, 37, 37];
    const M6_VM: [u8; 15] = [74, 68, 61, 55, 49, 43, 36, 30, 24, 18, 11, 9, 5, 5, 5];
    const M6_KP: [i32; 15] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2];

    /// A Sys from the two readings and the pressure level, as `sample_sys` builds it.
    type How = fn(bold_sys::MemAvail, i32, u64) -> (u32, u32);
    fn from_mem(level: u8, vm: u8, kp: i32, how: How) -> Sys {
        from_mem_on(level, vm, kp, calm().mem_bytes, how)
    }
    /// As `from_mem`, on a box with `mem` bytes of RAM.
    fn from_mem_on(level: u8, vm: u8, kp: i32, mem: u64, how: How) -> Sys {
        let (gate, emergency) = how(
            bold_sys::MemAvail {
                level: Some(level),
                vm: Some(vm),
            },
            kp,
            mem,
        );
        Sys {
            avail_pct: emergency,
            gate_avail_pct: gate,
            level_pct: Some(level),
            vm_avail_pct: Some(vm),
            kernel_level: kp,
            mem_bytes: mem,
            ..calm()
        }
    }
    fn now(m: bold_sys::MemAvail, kp: i32, mem: u64) -> (u32, u32) {
        avails(None, m, kp, mem)
    }
    /// 0.1.21 to 2026-12-14: the gate is the min of the two always (`MemAvail::gate`).
    fn gate_min(m: bold_sys::MemAvail, kp: i32, mem: u64) -> (u32, u32) {
        let (_, e) = now(m, kp, mem);
        (m.gate().map_or(100, u32::from), e)
    }
    /// The previous commit: the min everywhere.
    fn min_everywhere(m: bold_sys::MemAvail, _: i32, _: u64) -> (u32, u32) {
        let v = m.effective().map_or(100, u32::from);
        (v, v)
    }
    /// The first index at which the level reaches act or critical, and the first at which the gate is open.
    fn run(series: &[(u8, u8, i32)], how: How) -> (Option<usize>, Option<usize>) {
        run_on(series, calm().mem_bytes, how)
    }
    fn run_on(series: &[(u8, u8, i32)], mem: u64, how: How) -> (Option<usize>, Option<usize>) {
        let th = Thresholds::default();
        let mut e = Engine::default();
        let (mut act, mut gate) = (None, None);
        let mut lv = Level::Normal;
        for (i, (l, v, k)) in series.iter().enumerate() {
            let s = from_mem_on(*l, *v, *k, mem, how);
            if let Some(n) = e.level_step(&s, &th) {
                lv = n;
            }
            if lv != Level::Normal && act.is_none() {
                act = Some(i);
            }
            if runaway_gate(&s, &th) && gate.is_none() {
                gate = Some(i);
            }
        }
        (act, gate)
    }

    #[test]
    fn on_the_m6_ramp_the_gate_opens_at_36_and_act_waits_for_the_kernel() {
        let ramp: Vec<_> = (0..M6_LEVEL.len())
            .map(|i| (M6_LEVEL[i], M6_VM[i], M6_KP[i]))
            .collect();
        let (act, gate) = run_on(&ramp, 16 * GB, now);
        assert_eq!(
            gate,
            Some(6),
            "the gate opens at the 36 % step, while the level says 91"
        );
        // Act (here critical at once: 5 % <= 8 %) only after exhaustion, when pressure reads 2.
        assert_eq!(act, Some(12));
        // The level alone (before the page count) opens the gate only at exhaustion.
        let level_only = |m: bold_sys::MemAvail, _: i32, _: u64| {
            let v = m.level.map_or(100, u32::from);
            (v, v)
        };
        assert_eq!(run_on(&ramp, 16 * GB, level_only).1, Some(12));
        // On 16 GB the page count counts from 50 % (8 GB): the 2026-12-14 gate is the 0.1.21 gate there.
        assert_eq!(run_on(&ramp, 16 * GB, gate_min), (act, gate));
    }

    #[test]
    fn a_resting_busy_box_never_acts_but_the_gate_may_open() {
        // vm 34 falling to 12 and held there, the level 76, kernel pressure 1, 64 GB: idle anonymous memory, no
        // pressure.
        let mut rest: Vec<(u8, u8, i32)> = (0..12u8).map(|i| (76, 34 - 2 * i, 1)).collect();
        rest.extend(std::iter::repeat_n((76, 12, 1), 30));
        let (act, gate) = run(&rest, now);
        assert_eq!(act, None, "no act at rest");
        assert_eq!(
            gate,
            Some(11),
            "the page count counts only at 12 % (7.7 GB of 64 GB, under 8 GB)"
        );
        // 0.1.21 to 2026-12-14: the min opened the gate from the first sample (34 <= 40).
        assert_eq!(run(&rest, gate_min).1, Some(0));
        // Negative control: the min everywhere (the previous commit) acts on this box.
        assert!(run(&rest, min_everywhere).0.is_some());
        // Pressure unreadable (0): the level alone, never the page count.
        let unread: Vec<_> = rest.iter().map(|(l, v, _)| (*l, *v, 0)).collect();
        assert_eq!(run(&unread, now).0, None);
        assert_eq!(from_mem(76, 5, 0, now).avail_pct, 76);
    }

    #[test]
    fn levels_need_three_low_samples_and_clear_needs_25_and_kernel_normal() {
        let th = Thresholds::default();
        let mut e = Engine::default();
        let s = |a, k| Sys {
            avail_pct: a,
            gate_avail_pct: a,
            kernel_level: k,
            ..calm()
        };
        assert_eq!(e.level_step(&s(14, 1), &th), None);
        assert_eq!(e.level_step(&s(14, 1), &th), None);
        assert_eq!(
            e.level_step(&s(14, 1), &th),
            Some(Level::Act),
            "the third sample at 15 % or less"
        );
        assert_eq!(
            e.level_step(&s(20, 1), &th),
            None,
            "between 15 and 25: hold at act"
        );
        assert_eq!(
            e.level_step(&s(30, 2), &th),
            None,
            "25 % but the kernel is at warn: hold"
        );
        assert_eq!(e.level_step(&s(30, 1), &th), Some(Level::Normal), "clear");
        assert_eq!(
            e.level_step(&s(8, 1), &th),
            Some(Level::Critical),
            "8 % acts at once"
        );
        assert_eq!(
            e.level_step(&s(20, 1), &th),
            Some(Level::Act),
            "out of critical, not clear"
        );
        // Negative control: two low samples and one high one never reach act.
        let mut f = Engine::default();
        for a in [14, 14, 16, 14, 14] {
            assert_eq!(f.level_step(&s(a, 1), &th), None);
        }
        // Kernel critical is critical at any percent; pinned swap with the kernel at warn too; free swap that
        // cannot grow is not.
        let mut g = Engine::default();
        assert_eq!(g.level_step(&s(60, 4), &th), Some(Level::Critical));
        let pinned = Sys {
            swap_headroom: false,
            swap_used: GB,
            avail_pct: 27,
            gate_avail_pct: 27,
            kernel_level: 2,
            ..calm()
        };
        assert!(critical_now(&pinned, &th));
        let unused = Sys {
            swap_headroom: false,
            swap_used: 0,
            ..calm()
        };
        assert!(!critical_now(&unused, &th));
        // Swap that cannot grow with no memory signal (a full disk at 76 % available) is not critical
        // (2026-12-12 review); the same pinned swap at the act line, or with the kernel at warn, is.
        let full_disk = Sys {
            swap_headroom: false,
            swap_used: GB,
            avail_pct: 76,
            gate_avail_pct: 76,
            ..calm()
        };
        assert!(!critical_now(&full_disk, &th));
        let mut e2 = Engine::default();
        assert_eq!(e2.level_step(&full_disk, &th), None);
        assert!(critical_now(
            &Sys {
                kernel_level: 2,
                ..full_disk
            },
            &th
        ));
        assert!(critical_now(
            &Sys {
                avail_pct: 15,
                gate_avail_pct: 15,
                ..full_disk
            },
            &th
        ));
        // The m6 swap-exhaustion case: kernel level 4 at 27 % with pinned swap stays critical.
        assert!(critical_now(
            &Sys {
                kernel_level: 4,
                avail_pct: 27,
                gate_avail_pct: 27,
                ..full_disk
            },
            &th
        ));
    }

    #[test]
    fn thrash_counts_only_when_held_for_three_polls_inside_the_gate() {
        let th = Thresholds::default();
        let gated = Sys {
            thrash: true,
            avail_pct: 35,
            gate_avail_pct: 35,
            ..calm()
        };
        let mut e = Engine::default();
        assert_eq!(e.level_step(&gated, &th), None, "one poll of thrash");
        assert_eq!(e.level_step(&gated, &th), None, "two");
        assert_eq!(
            e.level_step(&gated, &th),
            Some(Level::Act),
            "three in a row"
        );
        assert!(e.thrashing);
        // Negative controls: a break in the run starts it over; outside the gate (60 %, kernel normal) it
        // never counts however long it lasts.
        let mut f = Engine::default();
        for t in [true, true, false, true, true] {
            assert_eq!(f.level_step(&Sys { thrash: t, ..gated }, &th), None);
        }
        let mut g = Engine::default();
        for _ in 0..10 {
            assert_eq!(
                g.level_step(
                    &Sys {
                        thrash: true,
                        ..calm()
                    },
                    &th
                ),
                None
            );
        }
        assert!(!g.thrashing);
    }

    /// Feed one row's footprint per 30 s window and return the decision after the last one.
    fn run_windows(fps: &[u64], s: &Sys) -> (Decision, Table) {
        let r = rules();
        let mut e = Engine::default();
        let mut prev = Table::new();
        let mut d = Decision::default();
        for (k, fp) in fps.iter().enumerate() {
            let now = 1 + k as u64 * 30_000;
            let mut cur = table(&[p(50, 1, *fp)]);
            let window = e.window_due(now, &r.thresholds);
            let c = Clock {
                now_ms: now,
                prev_ms: if k == 0 { 0 } else { now - 30_000 },
                window,
                window_need: Engine::window_need(&r.thresholds),
                hz: 24_000_000,
                write_min: MB,
            };
            derive(&mut cur, &prev, &c);
            d = e.evaluate(now, s, &mut cur, &r, None);
            prev = cur;
        }
        (d, prev)
    }

    #[test]
    fn the_growth_rule_fires_on_three_windows_and_ignores_one_jump() {
        let pressed = Sys {
            avail_pct: 35,
            gate_avail_pct: 35,
            ..calm()
        };
        // 10 GB growing 1 GB per 30 s (2 GB/min) for three windows: fires.
        let (d, _) = run_windows(&[10 * GB, 11 * GB, 12 * GB, 13 * GB], &pressed);
        assert_eq!(d.runaway, Some(0));
        assert_eq!(d.victim, Some((0, Why::Runaway)));
        // A model load: one 6 GB jump, then flat. Never fires.
        let (d, t) = run_windows(&[4 * GB, 10 * GB, 10 * GB, 10 * GB, 10 * GB], &pressed);
        assert_eq!((d.runaway, d.victim), (None, None));
        assert_eq!(t.procs[0].streak, 0);
        // Two growing windows are not enough.
        let (d, _) = run_windows(&[10 * GB, 11 * GB, 12 * GB], &pressed);
        assert_eq!(d.runaway, None);
        // The same growth on a calm box (60 % available, kernel normal) is not gated in: D10.
        let (d, _) = run_windows(&[10 * GB, 11 * GB, 12 * GB, 13 * GB], &calm());
        assert_eq!((d.runaway, d.victim), (None, None));
        // Under 15 % of RAM (64 GB box: 9.6 GB) it is not a runaway either.
        let (d, _) = run_windows(&[5 * GB, 6 * GB, 7 * GB, 8 * GB], &pressed);
        assert_eq!(d.runaway, None);
    }

    #[test]
    fn a_healthy_big_mac_with_a_growing_image_generation_run_is_not_a_runaway() {
        // The owner's Mac 2026-12-14 (64 GB): kern.memorystatus_level 62, page count 21, kernel pressure 1, and a 13 GB
        // image-generation run growing 2-5 GB/min. The dry run logged would-kills: wrong, the Mac was healthy.
        let th = Thresholds::default();
        let grow = [13 * GB, 14 * GB, 16 * GB, 18 * GB + GB / 2];
        let big_mac = from_mem(62, 21, 1, now);
        assert_eq!(big_mac.gate_avail_pct, 62, "the page count: 21 % of 64 GB");
        assert!(!runaway_gate(&big_mac, &th));
        let (d, t) = run_windows(&grow, &big_mac);
        assert_eq!((d.runaway, d.victim), (None, None));
        assert!(t.procs[0].streak >= 3, "it does grow like a runaway");
        // Red on the 0.1.21 gate (the min): 21 <= 40 opens it and the run is killed.
        let (d, _) = run_windows(&grow, &from_mem(62, 21, 1, gate_min));
        assert_eq!(d.victim, Some((0, Why::Runaway)));
        // Resting at 39 % with the level at 76: closed too.
        assert!(!runaway_gate(&from_mem(76, 39, 1, now), &th));
        // Negative controls: real pressure opens it. Kernel pressure 2 with the same readings:
        let (d, _) = run_windows(&grow, &from_mem(62, 21, 2, now));
        assert_eq!(d.runaway, Some(0));
        // The level at 35 (<= 40) with kernel pressure 1:
        let (d, _) = run_windows(&grow, &from_mem(35, 21, 1, now));
        assert_eq!((d.runaway, d.victim), (Some(0), Some((0, Why::Runaway))));
        // The page count at the floor (10 %) with the level high:
        assert!(runaway_gate(&from_mem(62, 10, 1, now), &th));
        assert!(!runaway_gate(&from_mem(62, 13, 1, now), &th));
        // The test Mac's L8b (16 GB): the page count at 38 % (6 GB), the level 91, kernel 1: the gate stays open there.
        let l8b = from_mem_on(91, 38, 1, 16 * GB, now);
        assert_eq!(l8b.gate_avail_pct, 38);
        assert!(runaway_gate(&l8b, &th));
        // gate_pct: a missing reading.
        let m = |level, vm| bold_sys::MemAvail { level, vm };
        assert_eq!(gate_pct(m(None, Some(21)), 64 * GB), Some(21));
        assert_eq!(gate_pct(m(Some(62), None), 64 * GB), Some(62));
        assert_eq!(gate_pct(m(None, None), 64 * GB), None);
    }

    fn eval(rows: &[Proc], s: &Sys, r: &Rules, level: Level) -> Decision {
        let mut t = table(rows);
        derive(
            &mut t,
            &Table::new(),
            &Clock {
                now_ms: 10,
                prev_ms: 0,
                window: false,
                window_need: 1,
                hz: 1,
                write_min: MB,
            },
        );
        // derive starts growth at 0; set it back from the rows given.
        for (i, row) in rows.iter().enumerate() {
            t.procs[i].growth = row.growth;
            t.procs[i].streak = row.streak;
            t.procs[i].write_rate = row.write_rate;
            t.procs[i].write_streak = row.write_streak;
        }
        // Free space was higher at the previous poll (falling), unless a test says otherwise.
        let mut e = Engine {
            level,
            prev_free_mb: s.free_mb.saturating_add(100),
            ..Engine::default()
        };
        e.evaluate(1_000_000, s, &mut t, r, None)
    }

    #[test]
    fn victim_order_disposable_then_runaway_then_grower() {
        let crit = Sys {
            avail_pct: 5,
            gate_avail_pct: 5,
            ..calm()
        };
        let mut disp = p(60, 1, GB);
        disp.disposable = true;
        let mut run = p(61, 1, 20 * GB);
        run.streak = 3;
        let mut grow = p(62, 1, 30 * GB);
        grow.growth = GB as i64;
        let r = rules();
        let d = eval(&[disp, run, grow], &crit, &r, Level::Critical);
        assert_eq!(d.victim, Some((0, Why::Disposable)));
        let d = eval(&[run, grow], &crit, &r, Level::Critical);
        assert_eq!(d.victim, Some((0, Why::Runaway)));
        let d = eval(&[grow], &crit, &r, Level::Critical);
        assert_eq!(d.victim, Some((0, Why::Grower)));
        // A tiny disposable frees nothing: skipped (256 MB floor).
        let mut tiny = disp;
        tiny.fp = 10 << 20;
        let d = eval(&[tiny, grow], &crit, &r, Level::Critical);
        assert_eq!(d.victim, Some((1, Why::Grower)));
        // At act with no growth and no thrash nothing is killed, not even a disposable.
        let act = Sys {
            avail_pct: 12,
            gate_avail_pct: 12,
            ..calm()
        };
        assert_eq!(eval(&[disp, grow], &act, &r, Level::Act).victim, None);
        // At act with thrash held for three polls, the order runs; one poll of thrash does not.
        let thr = Sys {
            thrash: true,
            ..act
        };
        assert_eq!(eval(&[disp], &thr, &r, Level::Act).victim, None);
        let mut t = table(&[disp]);
        derive(
            &mut t,
            &Table::new(),
            &Clock {
                now_ms: 10,
                prev_ms: 0,
                window: false,
                window_need: 1,
                hz: 1,
                write_min: MB,
            },
        );
        let mut e = Engine {
            level: Level::Act,
            ..Engine::default()
        };
        for k in 0..2 {
            assert_eq!(e.evaluate(1_000 + k, &thr, &mut t, &r, None).victim, None);
        }
        assert_eq!(
            e.evaluate(1_002, &thr, &mut t, &r, None).victim,
            Some((0, Why::Disposable))
        );
    }

    #[test]
    fn protect_and_scope_win_over_every_rule() {
        let crit = Sys {
            avail_pct: 5,
            gate_avail_pct: 5,
            ..calm()
        };
        let r = rules();
        let mut base = p(70, 1, 40 * GB);
        base.growth = GB as i64;
        base.streak = 9;
        base.disposable = true;
        base.write_rate = 1 << 30;
        // Protected (a /System path, the control plane: the daemon sets the flag from protect::hard).
        let mut prot = base;
        prot.protected = true;
        assert_eq!(eval(&[prot], &crit, &r, Level::Critical).victim, None);
        // Out of scope (another uid).
        let mut out = base;
        out.scoped = false;
        assert_eq!(eval(&[out], &crit, &r, Level::Critical).victim, None);
        // pid 1 and a zombie.
        let mut init = base;
        init.pid = 1;
        assert_eq!(eval(&[init], &crit, &r, Level::Critical).victim, None);
        let mut z = base;
        z.stat = 5;
        assert_eq!(eval(&[z], &crit, &r, Level::Critical).victim, None);
        // The disk rule obeys the same.
        let disk = Sys {
            free_mb: 100,
            ballast: Ballast::Spent,
            ..calm()
        };
        let disk_on = Rules {
            disk_rule: true,
            ..r.clone()
        };
        let (mut prot2, mut out2) = (prot, out);
        prot2.write_streak = 5;
        out2.write_streak = 5;
        assert_eq!(
            eval(&[prot2, out2], &disk, &disk_on, Level::Normal).victim,
            None
        );
        // Negative control: the same row, unprotected and in scope, is chosen.
        assert_eq!(
            eval(&[base], &crit, &r, Level::Critical).victim,
            Some((0, Why::Disposable))
        );
    }

    #[test]
    fn a_runaway_parent_yields_to_its_growing_child() {
        let pressed = Sys {
            avail_pct: 30,
            gate_avail_pct: 30,
            ..calm()
        };
        let mut parent = p(80, 1, 1 << 20);
        parent.streak = 3;
        let mut child = p(81, 80, 20 * GB);
        child.streak = 3;
        let d = eval(&[parent, child], &pressed, &rules(), Level::Normal);
        assert_eq!(
            d.victim,
            Some((1, Why::Runaway)),
            "the child holds the growth"
        );
        // A parent whose workers each grow a little: only the parent's tree meets the rule.
        let mut w1 = p(82, 80, 6 * GB);
        w1.streak = 0;
        let mut w2 = p(83, 80, 6 * GB);
        w2.streak = 0;
        let d = eval(&[parent, w1, w2], &pressed, &rules(), Level::Normal);
        assert_eq!(
            d.victim,
            Some((0, Why::Runaway)),
            "tree accounting: 12 GB under the parent"
        );
    }

    #[test]
    fn the_disk_rule_is_off_by_default_and_needs_floor_spent_ballast_falling_space_and_a_steady_writer(
    ) {
        let r = Rules {
            disk_rule: true,
            ..rules()
        };
        let mut w = p(90, 1, GB);
        w.write_rate = 50 << 20;
        w.write_streak = 2;
        let mut w2 = p(91, 1, 2 * GB);
        w2.write_rate = 10 << 20;
        w2.write_streak = 2;
        let low = Sys {
            free_mb: 500,
            ballast: Ballast::Spent,
            ..calm()
        };
        assert_eq!(
            eval(&[w, w2], &low, &r, Level::Normal).victim,
            Some((0, Why::Disk)),
            "highest write rate"
        );
        // Negative controls, one condition at a time.
        assert_eq!(
            eval(&[w, w2], &low, &rules(), Level::Normal).victim,
            None,
            "off by default"
        );
        for b in [Ballast::Present, Ballast::Unknown] {
            let held = Sys { ballast: b, ..low };
            assert_eq!(
                eval(&[w, w2], &held, &r, Level::Normal).victim,
                None,
                "ballast {b:?}"
            );
        }
        let none = Sys {
            ballast: Ballast::None,
            ..low
        };
        assert!(
            eval(&[w], &none, &r, Level::Normal).victim.is_some(),
            "no ballast configured: floor alone"
        );
        let roomy = Sys {
            free_mb: 5_000,
            ..low
        };
        assert_eq!(eval(&[w, w2], &roomy, &r, Level::Normal).victim, None);
        let mut slow = w;
        slow.write_rate = 512 << 10; // under 1 MB/s
        assert_eq!(
            eval(&[slow], &low, &r, Level::Normal).victim,
            None,
            "a tiny writer"
        );
        let mut once = w;
        once.write_streak = 1;
        assert_eq!(
            eval(&[once], &low, &r, Level::Normal).victim,
            None,
            "one poll of writing"
        );
        // Free space not falling (a writer stuck on ENOSPC frees and takes nothing): no kill.
        let mut t = table(&[w]);
        let mut e = Engine {
            prev_free_mb: 500,
            ..Engine::default()
        };
        assert_eq!(e.evaluate(1_000_000, &low, &mut t, &r, None).victim, None);
        assert!(!e.free_falling);
    }

    #[test]
    fn the_write_streak_needs_the_rate_on_consecutive_polls() {
        let mut a = p(92, 1, GB);
        let c = |now, prev| Clock {
            now_ms: now,
            prev_ms: prev,
            window: false,
            window_need: 1,
            hz: 1,
            write_min: MB,
        };
        let mut t0 = table(&[a]);
        derive(&mut t0, &Table::new(), &c(1000, 0));
        a.written = 4 * MB; // 4 MB in 2 s
        let mut t1 = table(&[a]);
        derive(&mut t1, &t0, &c(3000, 1000));
        a.written = 8 * MB;
        let mut t2 = table(&[a]);
        derive(&mut t2, &t1, &c(5000, 3000));
        assert_eq!((t1.procs[0].write_streak, t2.procs[0].write_streak), (1, 2));
        // Negative control: a poll under the rate resets it.
        a.written = 8 * MB + 1024;
        let mut t3 = table(&[a]);
        derive(&mut t3, &t2, &c(7000, 5000));
        assert_eq!(t3.procs[0].write_streak, 0);
    }

    #[test]
    fn one_kill_then_five_seconds_and_disk_once_per_30_s() {
        let r = rules();
        let crit = Sys {
            avail_pct: 5,
            gate_avail_pct: 5,
            ..calm()
        };
        let mut g = p(95, 1, 30 * GB);
        g.tree_fp = g.fp;
        g.growth = GB as i64;
        let mut t = table(&[g]);
        let mut e = Engine {
            level: Level::Critical,
            ..Engine::default()
        };
        assert!(e
            .evaluate(100_000, &crit, &mut t, &r, None)
            .victim
            .is_some());
        e.note_kill(100_000, Why::Grower);
        assert!(
            e.evaluate(104_999, &crit, &mut t, &r, None)
                .victim
                .is_none(),
            "inside the gap"
        );
        assert!(e
            .evaluate(105_000, &crit, &mut t, &r, None)
            .victim
            .is_some());
        let r = Rules {
            disk_rule: true,
            ..r
        };
        let mut w = p(96, 1, GB);
        w.write_rate = 1 << 20;
        w.write_streak = 2;
        let mut t = table(&[w]);
        let low = |free| Sys {
            free_mb: free,
            ballast: Ballast::Spent,
            ..calm()
        };
        let mut e = Engine {
            prev_free_mb: 100,
            ..Engine::default()
        };
        assert!(e
            .evaluate(200_000, &low(90), &mut t, &r, None)
            .victim
            .is_some());
        e.note_kill(200_000, Why::Disk);
        assert!(
            e.evaluate(210_000, &low(80), &mut t, &r, None)
                .victim
                .is_none(),
            "disk waits 30 s"
        );
        assert!(e
            .evaluate(230_000, &low(70), &mut t, &r, None)
            .victim
            .is_some());
    }

    #[test]
    fn the_cpu_rule_is_off_by_default_and_needs_load_and_minutes() {
        let mut r = rules();
        let busy = Sys {
            load1: 20.0,
            ..calm()
        };
        let mut hog = p(97, 1, GB);
        hog.cpu_milli = 6000;
        let mut t = table(&[hog]);
        let mut e = Engine::default();
        for k in 0..=20u64 {
            assert_eq!(
                e.evaluate(1 + k * 60_000, &busy, &mut t, &r, None).victim,
                None,
                "off by default"
            );
        }
        r.cpu_runaway.enabled = true;
        let mut t = table(&[hog]);
        let mut e = Engine::default();
        assert_eq!(
            e.evaluate(1, &busy, &mut t, &r, None).victim,
            None,
            "just started"
        );
        assert_eq!(
            e.evaluate(9 * 60_000, &busy, &mut t, &r, None).victim,
            None,
            "9 minutes"
        );
        assert_eq!(
            e.evaluate(10 * 60_000 + 1, &busy, &mut t, &r, None).victim,
            Some((0, Why::Cpu))
        );
        // A light load resets the clock.
        let light = Sys {
            load1: 2.0,
            ..calm()
        };
        let mut t = table(&[hog]);
        let mut e = Engine::default();
        e.evaluate(1, &busy, &mut t, &r, None);
        e.evaluate(5 * 60_000, &light, &mut t, &r, None);
        assert_eq!(
            e.evaluate(11 * 60_000, &busy, &mut t, &r, None).victim,
            None
        );
    }

    /// The m6 panic state (L9 run 2): kernel pressure 2+, swap 6.6 GB with 6 GB of disk free and growing.
    fn exhausted() -> Sys {
        Sys {
            avail_pct: 27,
            gate_avail_pct: 5,
            kernel_level: 2,
            swap_used: 6 * GB,
            vm_free_mb: 1_500,
            free_mb: 1_500,
            mem_bytes: 16 * GB,
            ..calm()
        }
    }

    #[test]
    fn the_last_resort_trigger_needs_pressure_no_room_and_growing_or_stuck_swap() {
        let th = Thresholds::default();
        let s = exhausted();
        assert!(last_resort_trigger(&s, &th, true));
        // Negative controls, one condition at a time.
        assert!(
            !last_resort_trigger(
                &Sys {
                    kernel_level: 1,
                    ..s
                },
                &th,
                true
            ),
            "pressure 1: never"
        );
        assert!(
            !last_resort_trigger(&Sys { swap_used: 0, ..s }, &th, true),
            "no swap in use"
        );
        assert!(
            !last_resort_trigger(
                &Sys {
                    vm_free_mb: 50_000,
                    free_mb: 50_000,
                    ..s
                },
                &th,
                true
            ),
            "room on the VM volume"
        );
        assert!(
            !last_resort_trigger(&s, &th, false),
            "1.5 GB free, not growing: not stuck"
        );
        // Stuck stands in for growth: no swap file can be added, or under 1 GB free.
        assert!(last_resort_trigger(
            &Sys {
                swap_headroom: false,
                ..s
            },
            &th,
            false
        ));
        assert!(last_resort_trigger(
            &Sys {
                vm_free_mb: 900,
                ..s
            },
            &th,
            false
        ));
        // A released reserve means no room until free space is back above helperd's make line (4096 MB).
        let back = Sys {
            vm_free_mb: 3_000,
            reserve_released: true,
            ..s
        };
        assert!(swap_no_room(&back, &th));
        assert!(!swap_no_room(
            &Sys {
                reserve_released: false,
                ..back
            },
            &th
        ));
        assert!(!swap_no_room(
            &Sys {
                vm_free_mb: 5_000,
                ..back
            },
            &th
        ));
    }

    #[test]
    fn swap_grows_when_it_is_128_mb_above_three_polls_ago_and_the_tier_waits_10_s() {
        let th = Thresholds::default();
        let mut e = Engine::default();
        let at = |used| Sys {
            swap_used: used,
            ..exhausted()
        };
        // Three polls fill the ring: no growth can be seen yet.
        for (k, u) in [4 * GB, 5 * GB, 6 * GB].iter().enumerate() {
            assert!(
                !e.last_resort_step(1 + k as u64 * 2_000, &at(*u), &th),
                "poll {k}"
            );
        }
        assert!(
            e.last_resort_step(6_001, &at(7 * GB), &th),
            "7 GB against 4 GB three polls ago"
        );
        assert_eq!(e.lr_cause, Some(LastResortCause::NoRoom));
        assert!(e.last_resort_ready_memory(6_000));
        e.note_last_resort(6_000, None);
        assert!(!e.last_resort_ready_memory(15_999), "inside the 10 s gap");
        assert!(e.last_resort_ready_memory(16_000));
        // Negative control: slow swap growth (under 128 MB in three polls, 3.2 MB/s at the 10 s cadence) with
        // 1.5 GB left: not growth, and the volume fills in about 470 s, past the 120 s horizon.
        let mut f = Engine::default();
        for k in 0..6u64 {
            assert!(!f.last_resort_step(1 + k * 10_000, &at(6 * GB + k * (32 << 20)), &th));
        }
        assert!(f.lr_ttf_ms.unwrap() > LR_HORIZON_MS);
        // The same 32 MB per poll at the 2 s watch cadence is 16 MB/s: full in about 94 s, so the early trigger holds.
        let mut g = Engine::default();
        let mut held = false;
        for k in 0..6u64 {
            held = g.last_resort_step(1 + k * 2_000, &at(6 * GB + k * (32 << 20)), &th);
        }
        assert!(held);
        assert_eq!(g.lr_cause, Some(LastResortCause::TimeToFull));
    }

    /// The choke run 2 state on the test Mac (16 GB): kernel level 4, swap in use with no headroom (stuck), the trigger holds.
    fn choked() -> Sys {
        Sys {
            kernel_level: 4,
            swap_headroom: false,
            ..exhausted()
        }
    }

    /// Polls every 2 s (the watch cadence) from 1 ms to `end` ms; `at(t, kills so far)` is the reading. An armed
    /// memory-tier kill whenever the tier may act. Returns the kill times.
    fn lr_run(end: u64, at: impl Fn(u64, usize) -> Sys) -> Vec<u64> {
        let th = Thresholds::default();
        let mut e = Engine::default();
        let mut kills = Vec::new();
        let mut t = 1;
        while t <= end {
            let s = at(t, kills.len());
            if e.last_resort_step(t, &s, &th) && e.last_resort_ready_memory(t) {
                e.note_last_resort(t, Some(LrBase::of(&s, &th)));
                kills.push(t);
            }
            t += 2_000;
        }
        kills
    }

    #[test]
    fn a_kill_that_does_not_relieve_the_pressure_is_followed_by_the_next_after_one_poll() {
        // The pressure does not fall: kernel 4, swap stuck, available flat. The old 10 s gap killed at 1, 10 001,
        // 20 001 (choke run 2: 74 s, 87 s, 99 s with slower polls); the short gap kills at every 2 s poll.
        let kills = lr_run(12_000, |_, _| choked());
        assert_eq!(kills, vec![1, 2_001, 4_001, 6_001, 8_001, 10_001]);
        // Each kill after the first waited at least LR_FAST_GAP_MS.
        assert!(kills.windows(2).all(|w| w[1] - w[0] >= LR_FAST_GAP_MS));
    }

    #[test]
    fn a_kill_that_relieves_the_pressure_keeps_the_10_s_gap() {
        // Negative control, one sign at a time: from the poll after each kill the reading shows relief against the
        // kill's reading, while the trigger still holds. The next kill waits the whole 10 s.
        let base = choked();
        let signs: [(Relief, Sys); 4] = [
            (
                Relief::KernelFell,
                Sys {
                    kernel_level: 2,
                    ..base
                },
            ),
            (
                Relief::AvailRose,
                Sys {
                    avail_pct: base.avail_pct + 10,
                    ..base
                },
            ),
            (
                Relief::SwapFell,
                Sys {
                    swap_used: base.swap_used - last_resort_min(base.mem_bytes),
                    ..base
                },
            ),
            (
                Relief::SwapRoom,
                Sys {
                    kernel_level: 4,
                    swap_headroom: true,
                    vm_free_mb: 5_000,
                    swap_used: base.swap_used,
                    // Swap is flat, so the trigger stops holding here: the evidence still latches.
                    ..base
                },
            ),
        ];
        let th = Thresholds::default();
        for (want, after) in signs {
            assert_eq!(relief(&LrBase::of(&base, &th), &after, &th), Some(want));
            // The kill at 1 ms sees `base`; every poll after it sees `after` until 10 s have passed.
            let mut e = Engine::default();
            assert!(e.last_resort_step(1, &base, &th));
            e.note_last_resort(1, Some(LrBase::of(&base, &th)));
            for t in [2_001u64, 4_001, 6_001, 8_001] {
                e.last_resort_step(t, &after, &th);
                assert!(
                    matches!(e.last_kill(), LastKill::Armed { relief: Some(r), .. } if r == want),
                    "{want:?} at {t}"
                );
                assert!(
                    !e.last_resort_ready_memory(t),
                    "{want:?}: no short gap at {t}"
                );
            }
            assert!(e.last_resort_ready_memory(10_001) || e.lr_cause.is_none());
        }
        // Relief is latched: kernel 4 -> 2 at the first poll, back to 4 at the next: still no short gap.
        let kills = lr_run(20_000, |t, n| {
            if n == 1 && t == 2_001 {
                Sys {
                    kernel_level: 2,
                    ..base
                }
            } else {
                base
            }
        });
        assert_eq!(kills[..2], [1, 10_001]);
        // A would-kill (dry run) gives no reading to compare: the 10 s gap.
        let mut d = Engine::default();
        assert!(d.last_resort_step(1, &base, &th));
        d.note_last_resort(1, None);
        assert!(d.last_resort_step(2_001, &base, &th));
        assert_eq!(d.last_kill(), LastKill::Would { at_ms: 1 });
        assert!(!d.last_resort_ready_memory(9_999));
        assert!(d.last_resort_ready_memory(10_001));
        // The short gap never comes before LR_FAST_GAP_MS, even at a faster poll.
        let mut f = Engine::default();
        f.last_resort_step(1, &base, &th);
        f.note_last_resort(1, Some(LrBase::of(&base, &th)));
        f.last_resort_step(1_000, &base, &th);
        assert!(!f.last_resort_ready_memory(1_000));
        assert!(f.last_resort_ready_memory(2_001));
        // And it needs the trigger to hold at that poll.
        f.last_resort_step(2_001, &calm(), &th);
        assert!(!f.last_resort_ready_memory(2_001));
    }

    #[test]
    fn the_tier_kills_at_most_6_per_minute() {
        // The pressure never falls: six kills 2 s apart, then nothing until 60 s after the first.
        let kills = lr_run(75_000, |_, _| choked());
        assert_eq!(kills[..6], [1, 2_001, 4_001, 6_001, 8_001, 10_001]);
        assert_eq!(
            kills[6], 60_001,
            "the cap: the 7th waits for the 1st to leave the window"
        );
        assert_eq!(kills[7], 62_001);
        let in_any_minute = kills
            .iter()
            .map(|&a| {
                kills
                    .iter()
                    .filter(|&&b| b >= a && b < a + LR_CAP_WINDOW_MS)
                    .count()
            })
            .max()
            .unwrap();
        assert_eq!(in_any_minute, LR_MAX_PER_MIN);
        // The cap counts would-kills too (no short gap): six at the 10 s gap fill it.
        let mut e = Engine::default();
        for k in 0..6u64 {
            assert!(e.last_resort_ready_memory(1 + k * 10_000));
            e.note_last_resort(1 + k * 10_000, None);
        }
        assert!(
            !e.last_resort_ready_memory(59_999),
            "the gap has passed but not the cap"
        );
        assert!(!e.last_resort_cap_ok(60_000));
        assert!(e.last_resort_ready_memory(60_001));
    }

    #[test]
    fn time_to_full_is_free_space_over_the_swap_growth_rate() {
        // 6 GB free, swap grew 1 GB in 3 s (the m6 ramp): full in 18 s.
        assert_eq!(time_to_full_ms(6 * 1024, GB, 3_000), Some(18_000));
        assert_eq!(time_to_full_ms(0, GB, 3_000), Some(0));
        // Negative controls: no growth, no interval, unknown free space.
        assert_eq!(time_to_full_ms(6 * 1024, 0, 3_000), None);
        assert_eq!(time_to_full_ms(6 * 1024, GB, 0), None);
        assert_eq!(time_to_full_ms(u64::MAX, GB, 3_000), None);
        // No overflow at the extremes.
        assert_eq!(time_to_full_ms(u64::MAX - 1, 1, u64::MAX), Some(u64::MAX));
    }

    /// L9 run 2 (the test Mac, 0.1.24): kernel pressure 2, swap growing about 1 GB every 3 s, 6 GB free on the VM volume
    /// and the swap reserve still there. The no-room trigger waits (6 GB is above every floor); the early one holds.
    fn l9_run_2(vm_free_mb: u64, swap_used: u64) -> Sys {
        Sys {
            kernel_level: 2,
            swap_used,
            vm_free_mb,
            free_mb: vm_free_mb,
            ..exhausted()
        }
    }

    #[test]
    fn the_early_trigger_acts_on_time_to_full_before_swap_has_no_room() {
        let th = Thresholds::default();
        let mut e = Engine::default();
        // 2 s polls, swap +1 GB every 3 s, free space falling with it.
        let mut held = Vec::new();
        for k in 0..5u64 {
            let used = 2 * GB + k * (2 * GB / 3);
            let free = 6 * 1024 - k * 680;
            let s = l9_run_2(free, used);
            assert!(!last_resort_trigger(&s, &th, true), "poll {k}: room left");
            held.push(e.last_resort_step(1 + k * 2_000, &s, &th));
        }
        assert_eq!(
            held,
            [false, false, false, true, true],
            "from the first poll with 3 polls of history"
        );
        assert_eq!(e.lr_cause, Some(LastResortCause::TimeToFull));
        assert!(e.lr_ttf_ms.unwrap() < 20_000, "{:?}", e.lr_ttf_ms);

        // Negative controls.
        // A calm box: pressure 1, no swap.
        let mut c = Engine::default();
        for k in 0..6u64 {
            assert!(!c.last_resort_step(1 + k * 2_000, &calm(), &th));
        }
        // Growing swap with plenty of disk: 1 GB every 3 s against 200 GB free is 600 s.
        let mut p = Engine::default();
        for k in 0..6u64 {
            let s = l9_run_2(200 * 1024, 2 * GB + k * (2 * GB / 3));
            assert!(!p.last_resort_step(1 + k * 2_000, &s, &th), "poll {k}");
        }
        assert!(p.lr_ttf_ms.unwrap() > LR_HORIZON_MS);
        // The same growth and free space at pressure 1: never.
        let mut q = Engine::default();
        for k in 0..6u64 {
            let s = Sys {
                kernel_level: 1,
                ..l9_run_2(1_000, 2 * GB + k * (2 * GB / 3))
            };
            assert!(!q.last_resort_step(1 + k * 2_000, &s, &th));
        }
        // Flat swap at 1.5 GB free: neither trigger (the no-room one needs growth or stuck swap).
        let mut f = Engine::default();
        for k in 0..6u64 {
            assert!(!f.last_resort_step(1 + k * 2_000, &l9_run_2(1_500, 6 * GB), &th));
        }
        assert_eq!(f.lr_ttf_ms, None);
    }

    #[test]
    fn a_forecast_with_time_left_waits_for_the_readings_that_name_a_grower() {
        let th = Thresholds::default();
        // Swap grows 200 MB per poll of 2 s. The cause and the time come from the trigger itself: `free` MB / 100 MB a second.
        let forecast = |free: u64| {
            let s = |k: u64| l9_run_2(free, GB + k * (200 << 20));
            let mut e = Engine::default();
            for k in 0..4 {
                e.last_resort_step(90_000 + k * 2_000, &s(k), &th);
            }
            assert_eq!(e.lr_cause, Some(LastResortCause::TimeToFull), "{free}");
            (e, s(3))
        };
        // The gate opens at 100 s: readings at 100, 106, 112 and 118 s, and the fourth one is enough.
        let (mut e, s) = forecast(8_000);
        for (now, want) in [
            (100, Wait::Begins),
            (106, Wait::Goes),
            (112, Wait::Goes),
            (116, Wait::Goes),
            (118, Wait::No),
        ] {
            e.reading_due(now * 1_000, true);
            assert_eq!(e.wait_for_readings(now * 1_000, &s, false), want, "{now} s");
        }
        // Polls so late that each reading starts again: the wait still ends, and the next one begins only 5 minutes later.
        let (mut late, s) = forecast(8_000);
        for (now, want) in [
            (100, Wait::Begins),
            (140, Wait::No),
            (180, Wait::No),
            (400, Wait::Begins),
        ] {
            late.reading_due(now * 1_000, true);
            assert_eq!(
                late.wait_for_readings(now * 1_000, &s, false),
                want,
                "{now} s"
            );
        }
        // Never: a minute or less; under 2 GB free, also when the forecast has time; role uids that grow; another trigger.
        let (mut soon, s) = forecast(5_900);
        assert_eq!(soon.wait_for_readings(100_000, &s, false), Wait::No);
        let (mut low, s) = forecast(8_000);
        let little = Sys {
            vm_free_mb: 2_047,
            ..s
        };
        assert_eq!(low.wait_for_readings(100_000, &little, false), Wait::No);
        assert_eq!(low.wait_for_readings(100_000, &s, true), Wait::No);
        low.lr_cause = Some(LastResortCause::NoRoom);
        assert_eq!(low.wait_for_readings(100_000, &s, false), Wait::No);
    }

    #[test]
    fn the_early_trigger_rules_one_at_a_time() {
        let s = l9_run_2(1_500, 6 * GB);
        assert_eq!(
            last_resort_early(&s, Some(119_999), false),
            Some(LastResortCause::TimeToFull)
        );
        assert_eq!(
            last_resort_early(&s, Some(120_000), false),
            None,
            "at the horizon"
        );
        assert_eq!(
            last_resort_early(&s, Some(500_000), true),
            Some(LastResortCause::LowFree),
            "1.5 GB free, growing"
        );
        assert_eq!(
            last_resort_early(&l9_run_2(2_048, 6 * GB), Some(500_000), true),
            None,
            "at 2048 MB"
        );
        assert_eq!(last_resort_early(&s, None, false), None, "not growing");
        assert_eq!(
            last_resort_early(&Sys { swap_used: 0, ..s }, Some(1), true),
            None,
            "no swap in use"
        );
        assert_eq!(
            last_resort_early(
                &Sys {
                    kernel_level: 1,
                    ..s
                },
                Some(1),
                true
            ),
            None,
            "pressure 1"
        );
        // The no-room trigger is tried first and named as such.
        let th = Thresholds::default();
        assert_eq!(
            last_resort_cause(
                &Sys {
                    swap_headroom: false,
                    ..s
                },
                &th,
                false,
                Some(1)
            ),
            Some(LastResortCause::NoRoom)
        );
    }

    #[test]
    fn the_last_resort_victim_is_the_largest_eligible_process_of_any_uid_over_the_floor() {
        let min = last_resort_min(16 * GB);
        assert_eq!(min, 16 * GB / 100 * 10, "10 % of 16 GB is over 1 GB");
        assert_eq!(last_resort_min(4 * GB), GB, "at least 1 GB");
        let row = |pid, fp, ok, uid| {
            let mut r = p(pid, 1, 0);
            r.uid = uid;
            r.scoped = false; // out of every uid scope, like the m6 root holders
            r.lr_fp = fp;
            r.lr_ok = ok;
            r
        };
        // A root holder of 2 GB, a protected 8 GB process, a 1 GB process under the floor.
        let t = table(&[
            row(10, 2 * GB, true, 0),
            row(11, 8 * GB, false, 0),
            row(12, GB, true, 501),
        ]);
        assert_eq!(
            last_resort_pick(&t, min, &[]),
            Some(0),
            "the protected 8 GB row is never chosen"
        );
        // Negative controls: unprotected, the 8 GB row wins; with only small rows, nothing is chosen.
        let t = table(&[row(10, 2 * GB, true, 0), row(11, 8 * GB, true, 0)]);
        assert_eq!(last_resort_pick(&t, min, &[]), Some(1));
        let t = table(&[row(12, GB, true, 501), row(13, min - 1, true, 0)]);
        assert_eq!(
            last_resort_pick(&t, min, &[]),
            None,
            "below the floor: never"
        );
        // pid 1 and a zombie are never chosen, whatever the daemon marked.
        let mut z = row(14, 4 * GB, true, 0);
        z.stat = 5;
        let t = table(&[row(1, 9 * GB, true, 0), z]);
        assert_eq!(last_resort_pick(&t, min, &[]), None);
    }

    /// A last-resort row for the guest tests: any uid, choosable, `fp` own footprint, `growth` bytes over the window.
    fn gl_row(pid: i32, fp: u64, growth: i64) -> Proc {
        let mut r = p(pid, 1, 0);
        r.scoped = false;
        (r.lr_fp, r.lr_ok, r.growth) = (fp, true, growth);
        r
    }

    fn guest_row(pid: i32, fp: u64, grew: bool, crit: bool) -> Proc {
        let mut r = gl_row(pid, fp, 0);
        (r.guest, r.guest_grew, r.guest_crit) = (true, grew, crit);
        r
    }

    #[test]
    fn a_guest_that_did_not_grow_goes_after_a_growing_process_over_the_floor() {
        let min = last_resort_min(16 * GB);
        // Today (before this change) the 4 GB guest is the largest and the first SIGKILL. A 2 GB process that grew
        // 1 GB in the window is the real grower: it is chosen now.
        let rows = [
            guest_row(10, 4 * GB, false, false),
            gl_row(11, 2 * GB, GB as i64),
        ];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(1));
        // The same rows with the guest NOT marked as a guest: the largest, as before.
        let mut plain = rows;
        plain[0].guest = false;
        assert_eq!(last_resort_pick(&table(&plain), min, &[]), Some(0));
        // Negative controls: a guest that grew is an ordinary candidate (largest first)...
        let rows = [
            guest_row(10, 4 * GB, true, false),
            gl_row(11, 2 * GB, GB as i64),
        ];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(0));
        // ... and without a growing process the largest wins, guest or not.
        let rows = [guest_row(10, 4 * GB, false, false), gl_row(11, 2 * GB, 0)];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(0));
        let rows = [guest_row(10, 2 * GB, false, false), gl_row(11, 4 * GB, 0)];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(1));
        // A small growth (noise) is not a grower.
        let rows = [
            guest_row(10, 4 * GB, false, false),
            gl_row(11, 2 * GB, 1 << 20),
        ];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(0));
        // The growing process must itself be over the floor.
        let rows = [
            guest_row(10, 4 * GB, false, false),
            gl_row(11, min - 1, GB as i64),
        ];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(0));
    }

    #[test]
    fn a_growing_guest_goes_before_a_larger_guest_that_did_not_grow() {
        let min = last_resort_min(16 * GB);
        let idle = guest_row(10, 8 * GB, false, false);
        let grower = guest_row(11, 4 * GB, true, false);
        let pick = |rows: &[Proc]| last_resort_pick(&table(rows), min, &[]);
        assert_eq!(pick(&[idle, grower]), Some(1));
        assert_eq!(pick(&[idle, grower, gl_row(12, 2 * GB, 0)]), Some(1));
        // Of a growing guest and a growing process, the larger.
        let hog = |fp| gl_row(12, fp, GB as i64);
        assert_eq!(pick(&[idle, grower, hog(2 * GB)]), Some(1));
        assert_eq!(pick(&[idle, grower, hog(5 * GB)]), Some(2));
        // Negative controls: none grew, so the larger; a critical grower still goes last; one under the floor never goes.
        let calm = guest_row(11, 4 * GB, false, false);
        assert_eq!(pick(&[idle, calm]), Some(0));
        assert_eq!(pick(&[idle, guest_row(11, 4 * GB, true, true)]), Some(0));
        assert_eq!(pick(&[idle, guest_row(11, min - 1, true, false)]), Some(0));
    }

    #[test]
    fn a_critical_guest_comes_after_every_other_candidate_but_is_still_chosen_alone() {
        let min = last_resort_min(16 * GB);
        // The 8 GB critical guest is the largest; a 2 GB process that does not grow still goes first, and so does a
        // guest that is not critical.
        let rows = [guest_row(10, 8 * GB, true, true), gl_row(11, 2 * GB, 0)];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(1));
        let rows = [
            guest_row(10, 8 * GB, true, true),
            guest_row(12, 3 * GB, false, false),
        ];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(1));
        // Only the critical guest is over the floor: it is chosen (the tier must be able to free memory).
        let rows = [guest_row(10, 8 * GB, true, true), gl_row(11, min - 1, 0)];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(0));
        // Only a guest that did not grow: also chosen.
        let rows = [guest_row(10, 4 * GB, false, false)];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(0));
        // Two critical guests: the larger.
        let rows = [
            guest_row(10, 4 * GB, false, true),
            guest_row(12, 6 * GB, false, true),
        ];
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(1));
    }

    #[test]
    fn a_process_group_with_a_critical_guest_is_chosen_only_when_no_other_group_qualifies() {
        let min = last_resort_min(16 * GB);
        let mut a = guest_row(10, 3 * GB, false, true);
        a.pgid = 10;
        let mut b = gl_row(20, 2 * GB, 0);
        b.pgid = 20;
        let mut t = table(&[a, b]);
        assert_eq!(
            last_resort_group_pick(&mut t, min, 99).map(|g| g.pgid),
            Some(20)
        );
        let mut t = table(&[a]);
        assert_eq!(
            last_resort_group_pick(&mut t, min, 99).map(|g| g.pgid),
            Some(10)
        );
        // Negative control: the same larger group, with the guest not critical, wins by size.
        let mut a2 = a;
        a2.guest_crit = false;
        let mut t = table(&[a2, b]);
        assert_eq!(
            last_resort_group_pick(&mut t, min, 99).map(|g| g.pgid),
            Some(10)
        );
    }

    #[test]
    fn while_the_role_uids_hold_more_than_the_floor_the_last_resort_takes_theirs_first() {
        // Privilege review P6 (b), 2026-12-14. A `_boldsvc` row (uid 300, scoped) split into 20 processes of 500 MB,
        // each under the 1.6 GB floor; the owner's 3 GB app (uid 501, not scoped) is the largest process.
        let min = last_resort_min(16 * GB);
        let row = |pid, fp, uid, scoped| {
            let mut r = p(pid, 1, 0);
            (r.uid, r.scoped, r.lr_fp, r.lr_ok) = (uid, scoped, fp, true);
            r
        };
        let mut rows: Vec<Proc> = (100..120)
            .map(|pid| row(pid, 500 << 20, 300, true))
            .collect();
        rows[7].lr_fp = 600 << 20;
        rows.push(row(200, 3 * GB, 501, false));
        let t = table(&rows);
        let roles = [300];
        assert_eq!(
            last_resort_pick(&t, min, &roles),
            Some(7),
            "the role uid's largest process, not the owner's app"
        );
        // No role uids known (no `roles.json`): the order before P6.
        assert_eq!(last_resort_pick(&t, min, &[]), Some(20));
        // Negative controls: the role uid holds under the floor in all (3 x 500 MB): the owner's app as before. On an
        // owner's Mac the scoped uid is the owner (501): no order change (the tier exists for other uids' holders).
        let mut few: Vec<Proc> = (100..103)
            .map(|pid| row(pid, 500 << 20, 300, true))
            .collect();
        few.push(row(200, 3 * GB, 501, false));
        assert_eq!(last_resort_pick(&table(&few), min, &roles), Some(3));
        let mut owner: Vec<Proc> = (100..120)
            .map(|pid| row(pid, 500 << 20, 501, true))
            .collect();
        owner.push(row(200, 3 * GB, 0, false));
        assert_eq!(last_resort_pick(&table(&owner), min, &roles), Some(20));
        // A protected role-uid process (`lr_ok` false) is neither counted nor chosen.
        let mut prot = rows.clone();
        for r in prot.iter_mut().take(20) {
            r.lr_ok = false;
        }
        assert_eq!(last_resort_pick(&table(&prot), min, &roles), Some(20));
    }

    #[test]
    fn macos_service_accounts_are_never_role_uids() {
        // Review of 90dbdb5 (2026-12-14): a numeric 1..499 "role uid" made _windowserver (88) and _coreaudiod (202)
        // role uids, so the tier took the largest of them first. Here both are scoped and choosable (the worst case:
        // no protect list), 1.8 GB together, over the floor; the owner's app holds 3 GB. The rules name `_boldsvc`
        // (300) as the role uid.
        let min = last_resort_min(16 * GB);
        let row = |pid, fp, uid, scoped| {
            let mut r = p(pid, 1, 0);
            (r.uid, r.scoped, r.lr_fp, r.lr_ok) = (uid, scoped, fp, true);
            r
        };
        let rows = [
            row(88, 1200 << 20, 88, true),
            row(202, 600 << 20, 202, true),
            row(500, 3 * GB, 501, false),
        ];
        let roles = [300];
        assert_eq!(
            last_resort_pick(&table(&rows), min, &roles),
            Some(2),
            "uid 88 and 202 are not role accounts: the largest process, as before P6"
        );
        assert_eq!(last_resort_pick(&table(&rows), min, &[]), Some(2));
        // The same with `_boldsvc` rows over the floor (4 x 500 MB): they are still chosen first, never 88 or 202.
        let mut more = rows.to_vec();
        more.extend((600..604).map(|pid| row(pid, 500 << 20, 300, true)));
        more[4].lr_fp = 510 << 20;
        let pick = last_resort_pick(&table(&more), min, &roles);
        assert_eq!(pick, Some(4), "the largest _boldsvc process");
    }

    const ROLE: u32 = 300;

    /// A last-resort row alone in its group, and its footprint in MB at each reading (0: not there).
    fn series(pid: i32, uid: u32, mb: &[u64]) -> (Proc, Vec<u64>) {
        let mut r = p(pid, 1, 0);
        (r.uid, r.scoped, r.lr_ok) = (uid, uid == ROLE, true);
        (r, mb.to_vec())
    }

    /// The table after the readings of `rows`, `gap_ms` apart.
    fn after(rows: &[(Proc, Vec<u64>)], gap_ms: u64) -> Table {
        let mut prev = Table::new();
        for k in 0..rows[0].1.len() {
            let here = rows.iter().filter(|(_, mb)| mb[k] > 0);
            let here: Vec<Proc> = here
                .map(|(r, mb)| Proc {
                    lr_fp: mb[k] << 20,
                    ..*r
                })
                .collect();
            let mut cur = table(&here);
            read_footprints(&mut cur, &prev, Some(gap_ms));
            prev = cur;
        }
        prev
    }

    /// The pid of the grower that goes before the role uids (its leader for a group), on a 16 GB box (floor 1.6 GB).
    fn grower(t: &mut Table) -> Option<i32> {
        let g = last_resort_grower(t, last_resort_min(16 * GB), &[ROLE], 99)?;
        assert_eq!(g.group.map(|g| g.leader), g.group.map(|_| g.row));
        Some(t.procs[g.row].pid)
    }

    #[test]
    fn a_first_reading_is_not_yet_growth_of_the_role_uids() {
        let seen = |mb: &[u64]| {
            roles_seen_growing(
                &after(
                    &[series(10, ROLE, mb), series(12, 501, &[1000, 1400])],
                    2_000,
                ),
                &[ROLE],
            )
        };
        assert!(!seen(&[5000]), "an idle service, read once");
        assert!(!seen(&[5000, 5000]));
        assert!(!seen(&[5000, 5020]), "under 32 MB");
        assert!(seen(&[5000, 5040]));
    }

    #[test]
    fn a_fast_grower_of_another_uid_goes_before_role_uids_that_do_not_grow() {
        // Ollama with a loaded model (a role uid), an idle app of the owner, and a runaway: 4 GB a minute.
        let ollama = || series(10, ROLE, &[5000; 5]);
        let idle = || series(11, 501, &[4000; 5]);
        let up = [1000, 1400, 1800, 2200, 2600];
        let with = |mb: &[u64], gap| after(&[ollama(), idle(), series(12, 501, mb)], gap);
        let mut t = with(&up, 6_000);
        assert_eq!(
            last_resort_pick(&t, last_resort_min(16 * GB), &[ROLE]),
            Some(0)
        );
        assert_eq!(grower(&mut t), Some(12), "not Ollama, not the idle app");
        // A kill changes no reading: 2 s later the next grower, then the usual order again.
        let mut two = after(&[ollama(), series(12, 501, &up), series(13, 0, &up)], 6_000);
        two.procs[1].lr_ok = false;
        assert_eq!(grower(&mut two), Some(13));
        two.procs[2].lr_ok = false;
        assert_eq!(grower(&mut two), None);
        // Negative controls. No grower: it stopped; one jump; it goes up and down; too slow; under the floor.
        for mb in [
            [1000, 1700, 2400, 2400, 2400],
            [1000, 1000, 5000, 5000, 5000],
            [2000, 2400, 2800, 1700, 2100],
            [1700, 1800, 1900, 2000, 2100],
            [100, 400, 700, 1000, 1300],
        ] {
            assert_eq!(grower(&mut with(&mb, 6_000)), None, "{mb:?}");
        }
        // Not known: too few readings, readings too far apart, and a pid that another process took over.
        assert_eq!(
            grower(&mut after(
                &[series(10, ROLE, &[5000; 3]), series(12, 501, &up[..3])],
                6_000
            )),
            None
        );
        let far = [1000, 3000, 5000, 7000, 9000];
        assert_eq!(grower(&mut with(&far, 31_000)), None);
        assert_eq!(grower(&mut with(&far, 29_000)), Some(12));
        let mut reused = series(12, 501, &[0, 0, 0, 0, 2600]);
        reused.0.start_us += 1;
        let old = series(12, 501, &[1000, 1400, 1800, 2200, 0]);
        assert_eq!(grower(&mut after(&[ollama(), old, reused], 6_000)), None);
        // A guest that boots grows too: never before the role uids. Nor anything while they hold under the floor.
        let mut guest = with(&up, 6_000);
        guest.procs[2].guest = true;
        assert_eq!(grower(&mut guest), None);
        let small = [series(10, ROLE, &[1500; 5]), series(12, 501, &up)];
        assert_eq!(grower(&mut after(&small, 6_000)), None);
    }

    #[test]
    fn role_uids_that_grow_together_still_go_first() {
        // P6: 20 role processes of 500 MB, each under the floor and each 5 MB up per reading, beside a fast grower of
        // the owner.
        let split = |mb: [u64; 5]| {
            let mut rows: Vec<_> = (100..120).map(|pid| series(pid, ROLE, &mb)).collect();
            rows.push(series(12, 501, &[1000, 1400, 1800, 2200, 2600]));
            rows
        };
        let growing = [500, 505, 510, 515, 520];
        let mut t = after(&split(growing), 6_000);
        assert_eq!(grower(&mut t), None);
        let first = last_resort_pick(&t, last_resort_min(16 * GB), &[ROLE]).unwrap();
        assert_eq!(t.procs[first].uid, ROLE);
        // Negative control: the same rows, flat.
        let flat = split([500; 5]);
        assert_eq!(grower(&mut after(&flat, 6_000)), Some(12));
        // Growth 3 readings ago still counts, so the order does not turn at each kill; and so does growth since the last
        // reading, and a process that the role uid has just started.
        assert_eq!(
            grower(&mut after(&split([500, 505, 505, 505, 505]), 6_000)),
            Some(12)
        );
        assert_eq!(
            grower(&mut after(&split([500, 500, 505, 505, 505]), 6_000)),
            None
        );
        let mut now = after(&flat, 6_000);
        now.procs[3].lr_fp += 40 << 20;
        assert_eq!(grower(&mut now), None);
        let mut forked = flat;
        forked.push(series(130, ROLE, &[0, 0, 0, 0, 40]));
        assert_eq!(grower(&mut after(&forked, 6_000)), None);
    }

    #[test]
    fn a_group_of_another_uid_that_grows_as_a_whole_is_a_grower_too() {
        // A test runner (pid 20) and its workers, each under the floor; `mb(k)`: worker k's readings.
        let run = |mb: &dyn Fn(usize) -> [u64; 5]| {
            let mut rows = vec![series(10, ROLE, &[5000; 5]), series(20, 501, &[50; 5])];
            for k in 0..5 {
                let mut w = series(21 + k as i32, 501, &mb(k));
                w.0.pgid = 20;
                rows.push(w);
            }
            after(&rows, 6_000)
        };
        let mut t = run(&|_| [100, 200, 300, 400, 500]);
        assert_eq!(grower(&mut t), Some(20));
        // Negative controls: a role uid's process in the group; and a build whose compilers come and go: each is new and
        // big, the total stays the same.
        t.procs[3].uid = ROLE;
        assert_eq!(grower(&mut t), None);
        let mut build = run(&|k| std::array::from_fn(|at| if at == k { 2000 } else { 0 }));
        assert_eq!(grower(&mut build), None);
    }

    /// A last-resort row: pid, pgid, own footprint, uid 0 (out of every scope, like the m6 holders), eligible.
    fn lr_row(pid: i32, pgid: i32, fp: u64) -> Proc {
        let mut r = p(pid, 1, 0);
        r.pgid = pgid;
        r.uid = 0;
        r.scoped = false;
        r.lr_fp = fp;
        r.lr_ok = true;
        r
    }

    /// The m6 L9 load: a root shell leading group 500 with 20 perl holders of 1 GB each, a scoped 1 GB process in
    /// its own group, and the rest of the box small.
    fn m6_holders() -> Vec<Proc> {
        let mut rows = vec![lr_row(500, 500, 2 << 20)];
        for k in 0..20 {
            rows.push(lr_row(501 + k, 500, GB));
        }
        rows.push(lr_row(900, 900, GB));
        rows.push(lr_row(901, 901, 300 << 20));
        rows
    }

    #[test]
    fn the_group_victim_is_the_largest_group_over_the_floor_when_no_process_reaches_it() {
        let min = last_resort_min(16 * GB);
        let mut t = table(&m6_holders());
        assert_eq!(
            last_resort_pick(&t, min, &[]),
            None,
            "each holder is under the 1.6 GB floor (the m6 dry run)"
        );
        let g = last_resort_group_pick(&mut t, min, 77).unwrap();
        assert_eq!((g.pgid, g.leader, g.members), (500, 0, 21));
        assert_eq!(g.total, 20 * GB + (2 << 20));
        assert_eq!(g.largest, GB);
        // The largest of two qualifying groups wins.
        let mut rows = m6_holders();
        rows.push(lr_row(600, 600, GB));
        rows.push(lr_row(601, 600, GB));
        let mut t = table(&rows);
        assert_eq!(last_resort_group_pick(&mut t, min, 77).unwrap().pgid, 500);
        let mut t = table(&rows[21..]);
        assert_eq!(
            last_resort_group_pick(&mut t, min, 77).unwrap().pgid,
            600,
            "2 GB in group 600; the lone 1 GB process is under the floor"
        );
        // Zombies are left out of the count and do not disqualify.
        let mut rows = m6_holders();
        rows[3].stat = 5;
        let mut t = table(&rows);
        let g = last_resort_group_pick(&mut t, min, 77).unwrap();
        assert_eq!((g.members, g.total), (20, 19 * GB + (2 << 20)));
    }

    #[test]
    fn the_group_victim_never_has_a_protected_member_and_never_our_group_pid_1_or_pgid_0_or_1() {
        let min = last_resort_min(16 * GB);
        // A protected group: its leader (a BoldOS binary, or one outside the test tree) is not lr_ok.
        let mut rows = m6_holders();
        rows[0].lr_ok = false;
        let mut t = table(&rows);
        assert_eq!(
            last_resort_group_pick(&mut t, min, 77),
            None,
            "protected leader"
        );
        // A mixed group: one protected member among the holders (watchdogd, an unreadable path).
        let mut rows = m6_holders();
        rows[7].lr_ok = false;
        rows[7].lr_fp = 0;
        let mut t = table(&rows);
        assert_eq!(last_resort_group_pick(&mut t, min, 77), None, "mixed group");
        // The lifeboat's own group.
        let mut t = table(&m6_holders());
        assert_eq!(last_resort_group_pick(&mut t, min, 500), None, "our group");
        // pgid 0 and 1 (launchd's), and a group holding pid 1.
        for pg in [0, 1] {
            let rows: Vec<Proc> = m6_holders()
                .into_iter()
                .map(|mut r| {
                    if r.pgid == 500 {
                        r.pgid = pg;
                    }
                    r
                })
                .collect();
            let mut t = table(&rows);
            assert_eq!(last_resort_group_pick(&mut t, min, 77), None, "pgid {pg}");
        }
        let mut rows = m6_holders();
        rows.push(lr_row(1, 500, 0));
        let mut t = table(&rows);
        assert_eq!(
            last_resort_group_pick(&mut t, min, 77),
            None,
            "pid 1 in the group"
        );
        // A group whose leader is not in the table (it exited): not chosen.
        let mut t = table(&m6_holders()[1..]);
        assert_eq!(last_resort_group_pick(&mut t, min, 77), None, "no leader");
        // Under the floor in total: not chosen.
        let mut t = table(&m6_holders()[..2]);
        assert_eq!(last_resort_group_pick(&mut t, min, 77), None, "1 GB in all");
        // Negative control: the same table, nothing protected, our group elsewhere: chosen.
        let mut t = table(&m6_holders());
        assert_eq!(
            last_resort_group_pick(&mut t, min, 77).map(|g| g.pgid),
            Some(500)
        );
    }

    /// A policy: tier 0 "emu" (rank 1, act), tier 1 "sim" (rank 2, act), tier 2 "idle" (rank 9, critical); pid
    /// line 0 names pid 80 in "emu" with rank 5, pid line 1 names pid 81 in "emu" with rank 2.
    fn policy() -> Policy {
        crate::hints::parse(
            r#"{"v":1,"tiers":[
              {"name":"emu","rank":1,"level":"act","match":{"basename":"qemu"},"unit":"process"},
              {"name":"sim","rank":2,"level":"act","match":{"exe_prefix":"/sim/"},"unit":"group"},
              {"name":"idle","rank":9,"level":"critical","unit":"group"}],
              "pids":[{"pid":80,"start_s":1,"tier":"emu","rank":5,"name":"a"},
                      {"pid":81,"start_s":1,"tier":"emu","rank":2,"name":"b"}]}"#,
            501,
        )
        .unwrap()
    }
    fn hinted(pid: i32, fp: u64, tier: u16, line: u16) -> Proc {
        let mut r = p(pid, 1, fp);
        r.hint_tier = tier;
        r.hint_pid = line;
        r
    }
    fn eval_pol(rows: &[Proc], level: Level, pol: Option<&Policy>) -> Decision {
        eval_pol_host(rows, level, pol, crate::host::Effects::default())
    }
    fn eval_pol_host(
        rows: &[Proc],
        level: Level,
        pol: Option<&Policy>,
        host: crate::host::Effects,
    ) -> Decision {
        let mut t = table(rows);
        derive(
            &mut t,
            &Table::new(),
            &Clock {
                now_ms: 10,
                prev_ms: 0,
                window: false,
                window_need: 1,
                hz: 1,
                write_min: MB,
            },
        );
        let s = Sys {
            avail_pct: if level == Level::Critical { 5 } else { 12 },
            gate_avail_pct: 12,
            ..calm()
        };
        let mut e = Engine {
            level,
            host,
            ..Engine::default()
        };
        e.evaluate(1_000_000, &s, &mut t, &rules(), pol)
    }

    #[test]
    fn a_shed_hint_makes_the_act_tiers_targets_at_normal_and_nothing_else() {
        let pol = policy();
        let shed = crate::host::Effects {
            shed: true,
            ..Default::default()
        };
        let emu = hinted(60, GB, 1, 0);
        let sim = hinted(61, 4 * GB, 2, 0);
        let idle = hinted(62, 8 * GB, 3, 0);
        // Normal level, shed: the lowest-rank act tier is the target, as at act.
        let d = eval_pol_host(&[sim, emu, idle], Level::Normal, Some(&pol), shed);
        assert_eq!(d.victim, Some((1, Why::Policy)));
        // A critical-only tier is not an act tier: not a target at normal, shed or not.
        assert_eq!(
            eval_pol_host(&[idle], Level::Normal, Some(&pol), shed).victim,
            None
        );
        // Negative controls: no shed, no victim at normal; no policy, no victim; the level is unchanged.
        assert_eq!(
            eval_pol(&[sim, emu, idle], Level::Normal, Some(&pol)).victim,
            None
        );
        assert_eq!(
            eval_pol_host(&[sim, emu], Level::Normal, None, shed).victim,
            None
        );
        assert_eq!(policy_level(Level::Normal, true), Level::Act);
        assert_eq!(policy_level(Level::Critical, true), Level::Critical);
        assert_eq!(policy_level(Level::Act, false), Level::Act);
        // Already at critical, the hint adds nothing: the critical-only tier is a target either way.
        assert_eq!(
            eval_pol_host(&[idle], Level::Critical, Some(&pol), shed).victim,
            eval_pol(&[idle], Level::Critical, Some(&pol)).victim
        );
    }

    #[test]
    fn at_act_the_policy_kills_with_no_growth_lowest_rank_first() {
        let pol = policy();
        let sim = hinted(70, 4 * GB, 2, 0);
        let emu = hinted(71, GB, 1, 0);
        let idle = hinted(72, 8 * GB, 3, 0);
        // At act, no growth, no thrash: the emulator (tier rank 1) before the simulator (rank 2); the critical-only
        // tier waits.
        let d = eval_pol(&[sim, emu, idle], Level::Act, Some(&pol));
        assert_eq!(d.victim, Some((1, Why::Policy)));
        assert_eq!(
            eval_pol(&[sim, idle], Level::Act, Some(&pol)).victim,
            Some((0, Why::Policy))
        );
        assert_eq!(eval_pol(&[idle], Level::Act, Some(&pol)).victim, None);
        assert_eq!(
            eval_pol(&[idle], Level::Critical, Some(&pol)).victim,
            Some((0, Why::Policy)),
            "a critical tier at critical"
        );
        // Inside one tier: the line rank (pid 81, rank 2, before pid 80, rank 5; a matched row has rank 0), then the
        // largest tree.
        let a = hinted(80, 9 * GB, 1, 1);
        let b = hinted(81, GB, 1, 2);
        let m = hinted(82, GB, 1, 0);
        let m2 = hinted(83, 2 * GB, 1, 0);
        assert_eq!(
            eval_pol(&[a, b], Level::Act, Some(&pol)).victim,
            Some((1, Why::Policy))
        );
        assert_eq!(
            eval_pol(&[a, b, m, m2], Level::Act, Some(&pol)).victim,
            Some((3, Why::Policy))
        );
        // Never at the normal level; never a protected row, another uid or a zombie.
        assert_eq!(eval_pol(&[emu], Level::Normal, Some(&pol)).victim, None);
        let mut prot = emu;
        prot.protected = true;
        let mut other = emu;
        other.uid = 502;
        let mut zombie = emu;
        zombie.stat = 5;
        for row in [prot, other, zombie] {
            assert_eq!(eval_pol(&[row], Level::Act, Some(&pol)).victim, None);
        }
        // A shell made a group unit by a pid line is chosen although protected; the same shell without it is not.
        let mut shell = hinted(84, 10 * MB, 1, 1);
        shell.protected = true;
        shell.shell = true;
        assert_eq!(eval_pol(&[shell], Level::Act, Some(&pol)).victim, None);
        shell.shell_unit = true;
        assert_eq!(
            eval_pol(&[shell], Level::Act, Some(&pol)).victim,
            Some((0, Why::Policy))
        );
        // Negative control: without the policy, act with no growth kills nothing (the old behaviour).
        assert_eq!(eval_pol(&[sim, emu, idle], Level::Act, None).victim, None);
    }

    #[test]
    fn a_class_only_tier_is_never_a_policy_target() {
        // The idle tier (critical) as level none: its member (the largest tree) is skipped even at critical, and the
        // act tier's member is chosen instead.
        let mut pol = policy();
        pol.tiers[2].at = At::Never;
        let agent = hinted(72, 8 * GB, 3, 0);
        let emu = hinted(71, GB, 1, 0);
        assert_eq!(eval_pol(&[agent], Level::Critical, Some(&pol)).victim, None);
        assert_eq!(
            eval_pol(&[agent, emu], Level::Critical, Some(&pol)).victim,
            Some((1, Why::Policy))
        );
        // Negative control: the same tier at level critical is the target.
        assert_eq!(
            eval_pol(&[agent], Level::Critical, Some(&policy())).victim,
            Some((0, Why::Policy))
        );
    }

    #[test]
    fn the_ladder_kills_only_what_its_rules_marked_disk_fill_first_and_only_with_the_disk_rule() {
        use crate::ladder::{K_CPU, K_FILL, K_IO};
        let pol = policy();
        let marked = |pid: i32, kill: u8| {
            let mut r = hinted(pid, GB, 1, 0);
            r.lad.kill = kill;
            r
        };
        let run = |rows: &[Proc], disk_rule: bool, pol: Option<&Policy>| {
            let mut t = table(rows);
            let mut e = Engine::default();
            let mut r = Rules {
                disk_rule,
                ..rules()
            };
            // The I/O kill is opt-in; a wish counts only while the current rules allow it (`demote::kill_ok`).
            r.io_hog.kill = true;
            e.evaluate(1_000_000, &calm(), &mut t, &r, pol).victim
        };
        let rows = [marked(90, K_CPU), marked(91, K_IO), marked(92, K_FILL)];
        assert_eq!(run(&rows, true, Some(&pol)), Some((2, Why::DiskFill)));
        assert_eq!(
            run(&rows, false, Some(&pol)),
            Some((1, Why::IoHog)),
            "no disk rule: no fill kill"
        );
        assert_eq!(run(&rows[..1], false, Some(&pol)), Some((0, Why::CpuSpin)));
        // Negative controls: nothing marked; a marked row that is protected; no policy.
        assert_eq!(run(&[marked(90, 0)], true, Some(&pol)), None);
        let mut prot = marked(90, K_CPU);
        prot.protected = true;
        assert_eq!(run(&[prot], true, Some(&pol)), None);
        assert_eq!(run(&rows, true, None), None);
    }
}
