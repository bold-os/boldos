//! Kernel tables and non-memory exhaustion (`docs/history/survival-scenarios.md` rows 7, 9, 12, 15-21; `docs/parts/lifeboat.md`,
//! "Kernel tables and other resources"). One call per poll (`Sensors::poll`), after the process table is read and
//! before the memory decision.
//!
//! Each poll reads about 15 sysctls and one `PROC_PIDTASKINFO` per process (the thread count). No child process, no
//! file I/O (a line at a crossing or a kill goes through `Log::event_with` into the writer's ring), no allocation
//! (the buffers are made in `new`).
//!
//! | key | reading | crossing | action (last-resort tier armed; dry run logs `would-kill`) |
//! |---|---|---|---|
//! | `procs` | table rows / `kern.maxproc` | >= 90 % | SIGSTOP, check, SIGKILL the largest process group by PROCESS COUNT (a fork bomb) |
//! | `procs_uid` | the largest uid's rows / `kern.maxprocperuid` | >= 95 % | log only |
//! | `threads` | sum of `pti_threadnum` / `kern.num_threads` (thread_max) | >= 90 % | SIGKILL the top thread holder |
//! | `files` | `kern.num_files` / `kern.maxfiles` | >= 95 % | SIGKILL the top descriptor holder (`PROC_PIDLISTFDS`) |
//! | `vnodes` | (`kern.num_vnodes` - `kern.free_vnodes`) / `kern.maxvnodes` | >= 90 % | log only (the kernel recycles) |
//! | `compressor_segments` | `vm.compressor.segment.total` / `.limit` | >= 80 % | swap has no headroom (feeds the tier) |
//! | `compressor_pages` | `vm.compressor.pages_compressed` / `_limit` | >= 80 % | swap has no headroom (feeds the tier) |
//! | `wired` | `vm.page_wired_count` x `hw.pagesize` / `hw.memsize` | >= 60 % | log only |
//! | `mbuf_denied` | `kern.ipc.mbstat` m_drops, growth since the last poll | any growth | log only |
//! | `zone_map_warn` | zone map wired / its limit (`bold_sys::jetsam_snapshot_into`, root only) | >= 80 % | log only |
//! | `zone_map` | the same | >= 90 % | SIGKILL the top VM map entry holder when the largest zone is `VM.map.entries`; else log only |
//!
//! A key leaves its state 5 points under its line (the mbuf key after 6 polls without growth). One `resource` line
//! on entry and one on exit, never one per poll. While an acting key (procs, threads, files, zone_map) is over and
//! nothing is done, one `skip` line per key per minute says which check refused (`Sensors::skip`).
//!
//! Thermal (added 2026-12-13): the kernel's thermal pressure level from libnotify (`bold_sys::thermal_register`,
//! `notify_changed`, `notify_state`; no sysctl gives it on Apple silicon). A rise shows at once, a fall only after
//! `THERMAL_DOWN_POLLS` polls below the shown level; one `thermal` line per change. At heavy or worse the CPU ladder
//! demotes after one window and kills a tier member after three (`crate::demote`, `THERMAL_KILL_WINDOWS`); nothing
//! else changes.
//!
//! Victims follow the last-resort tier's rules: any uid when the lifeboat is root (inside
//! `BOLD_TEST_LIFEBOAT_ONLY_TREE_OF` when set; none when not root and not set), never `protect::last_resort` (pid 0
//! and 1, the lifeboat, the box's daemons, the BoldOS control plane), never our own process group.
//!
//! Rate limit (`TableGate`; changed 2026-12-14, the owner: a table key must not wait behind another key's kill): each
//! acting key has its own gap, one action per `TABLE_GAP_MS` (10 s) for that key, and no key waits for another. More
//! than one key may act in one poll, each on its own top holder, in the order procs, threads, files, zone_map. A
//! victim signalled (or, in dry run, chosen) in the last `RECENT_MS` by any key or by the memory tier (`Recent`,
//! matched on pid and start time, or on the pgid of a group kill) is passed over like a
//! protected one, so the next holder is tried, and the memory tier does not choose it either
//! (`Recent::exclude`); the uid-scoped rules do not read it. A key's gap starts only when a SIGKILL
//! was sent or failed, a procs group was refused after its SIGSTOP, or in dry run (`Did`); a changed identity, a
//! protected path or a group refused before any signal spends nothing.
//! A victim that a signal did not end stays in `Recent` for `STUCK_MS` (60 s), and the uid-scoped rules pass over it
//! too (`Proc::stuck`): one process that cannot be killed must not take the turn of every other candidate.
//! The memory tier's gap and cap
//! (`Engine::last_resort_ready_memory`) are its own: a table kill does not start them, and a memory kill does not
//! start these. Until 2026-12-14 one action per poll and one 10 s gap and 6-per-60 s cap shared with the memory tier:
//! threads at 107 % and files at 99 % in the same poll left the file table full for about 12 s.

use crate::buf::Buf;
use crate::decide::{Engine, Sys};
use crate::kill::{self, KillOutcome, List, RealOs};
use crate::log::{tier_mode, Log, Repeat, Victim, TIER_LAST_RESORT, TIER_LAST_RESORT_GROUP};
use crate::readings::{pct, Key, Snapshot, Thermal, ThermalSnap, ACTING, KEYS};
use crate::recent::{Recent, RecentVictim};
use crate::rules::{LastResort, Mode, Rules};
use crate::table::{Proc, Table};
use std::fmt::Write as _;

/// A key leaves its state this many points under its line.
pub const HYSTERESIS_PCT: u64 = 5;
/// The mbuf key leaves its state after this many polls without a new denied request.
pub const MBUF_QUIET_POLLS: u32 = 6;
/// One `skip` line (a key over its line and nothing done, with the reason) per key at most this often.
pub const SKIP_REPEAT_MS: u64 = 60_000;
/// Each acting key's own gap: after its kill or would-kill, that key (and no other) waits this long. The same 10 s as
/// the memory tier's `decide::LR_GAP_MS`, so one key alone acts at its old pace (6 per 60 s). There is no cap over the
/// four keys together: a cap of 12 let two stuck keys take every freed slot, and files never acted (review 2026-12-14).
pub const TABLE_GAP_MS: u64 = 10_000;
/// Candidates kept per pick (the next one is tried when the first is protected).
pub const TOP: usize = 4;
/// `PROC_PIDLISTFDS` reads at most this many descriptors of one process (512 KiB, allocated at start).
pub const FD_BUF_ENTRIES: usize = 65_536;
/// A process group is a fork bomb only with at least max(this, 10 % of `kern.maxproc`) live members.
pub const GROUP_MIN_PROCS: u64 = 64;
/// A thread victim holds at least max(this, 2 % of thread_max) threads; a descriptor victim at least
/// max(`FD_MIN`, 2 % of `kern.maxfiles`) descriptors.
pub const THREAD_MIN: u64 = 256;
pub const FD_MIN: u64 = 1024;
/// SIGSTOP twice, this far apart, before the group is listed (a fork in flight at the first one).
const STOP_SETTLE_MS: u64 = 20;
/// A zone-map victim holds at least max(this, `MAP_ENTRY_SHARE_PCT` % of every process's map entries together).
pub const MAP_ENTRY_MIN: u64 = 1_000_000;
pub const MAP_ENTRY_SHARE_PCT: u64 = 10;
/// The one zone the lifeboat can attribute to a process: VM map entries, counted per process in the snapshot
/// (`jse_memory_region_count`), the same count the kernel's own zone-map kill uses (`kill_process_in_largest_zone`).
pub const MAP_ENTRY_ZONE: &[u8] = b"VM.map.entries";
/// The same zone as the kernel's jetsam snapshot names it on macOS 27 (seen on the test Mac 2026-12-13: "VM map entries",
/// with spaces; `zprint` prints the dotted form). Both are accepted, exactly.
pub const MAP_ENTRY_ZONE_SNAPSHOT: &[u8] = b"VM map entries";

const ESRCH: i32 = 3;

/// A fall of the thermal level shows only after this many polls in a row below the shown level (a rise shows at once).
pub const THERMAL_DOWN_POLLS: u32 = 3;

/// The thermal hysteresis: the level shown (and acted on), and a fall in progress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThermalHyst {
    pub shown: Option<Thermal>,
    /// The highest level read during the current run of polls below `shown`, and the run's length.
    lower: Option<Thermal>,
    lower_polls: u32,
}

impl ThermalHyst {
    /// Heavy or worse, as shown.
    pub fn heavy(&self) -> bool {
        self.shown.is_some_and(|t| t >= Thermal::Heavy)
    }
}

/// One reading into the hysteresis. Returns (from, to) when the shown level changed. A rise shows at once; a fall
/// after `THERMAL_DOWN_POLLS` polls in a row below the shown level, to the highest level read in that run; a reading
/// equal to or above the shown level ends a fall in progress. The first reading sets the level and is a change only
/// when it is not nominal. An unreadable or unknown reading (None) changes nothing. Pure.
pub fn thermal_step(
    h: &mut ThermalHyst,
    now: Option<Thermal>,
) -> Option<(Option<Thermal>, Thermal)> {
    let now = now?;
    let Some(shown) = h.shown else {
        h.shown = Some(now);
        return (now != Thermal::Nominal).then_some((None, now));
    };
    if now >= shown {
        (h.lower, h.lower_polls) = (None, 0);
        if now > shown {
            h.shown = Some(now);
            return Some((Some(shown), now));
        }
        return None;
    }
    h.lower = Some(h.lower.map_or(now, |l| l.max(now)));
    h.lower_polls = h.lower_polls.saturating_add(1);
    if h.lower_polls < THERMAL_DOWN_POLLS {
        return None;
    }
    let to = h.lower.unwrap_or(now);
    (h.shown, h.lower, h.lower_polls) = (Some(to), None, 0);
    Some((Some(shown), to))
}

/// The state change of a key: Some(true) when it enters (at or over `enter`), Some(false) when it leaves (under
/// `enter` minus `HYSTERESIS_PCT`), None otherwise and when the percent is unknown. Pure.
pub fn edge(over: bool, pct: Option<u64>, enter: u64) -> Option<bool> {
    let p = pct?;
    if !over && p >= enter {
        Some(true)
    } else if over && p < enter.saturating_sub(HYSTERESIS_PCT) {
        Some(false)
    } else {
        None
    }
}

/// The mbuf key: enters when the kernel's denied count grew since the last poll, leaves after
/// `MBUF_QUIET_POLLS` polls without growth. Returns (over, quiet polls, edge). Pure.
pub fn mbuf_step(over: bool, quiet: u32, grew: bool) -> (bool, u32, Option<bool>) {
    match (over, grew) {
        (false, true) => (true, 0, Some(true)),
        (false, false) => (false, 0, None),
        (true, true) => (true, 0, None),
        (true, false) => {
            let q = quiet.saturating_add(1);
            if q >= MBUF_QUIET_POLLS {
                (false, 0, Some(false))
            } else {
                (true, q, None)
            }
        }
    }
}

/// The raw numbers one poll read (None: unreadable).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Raw {
    pub procs: Option<u64>,
    pub maxproc: Option<u64>,
    pub uid_top: Option<(u32, u64)>,
    pub maxprocperuid: Option<u64>,
    pub threads: Option<u64>,
    pub maxthreads: Option<u64>,
    pub files: Option<u64>,
    pub maxfiles: Option<u64>,
    pub vnodes: Option<u64>,
    pub free_vnodes: Option<u64>,
    pub maxvnodes: Option<u64>,
    pub segs: Option<u64>,
    pub seg_limit: Option<u64>,
    pub pages: Option<u64>,
    pub page_limit: Option<u64>,
    pub wired_pages: Option<u64>,
    pub pagesize: Option<u64>,
    pub mem_bytes: Option<u64>,
    pub mbuf_drops: Option<u64>,
    /// (zone map wired bytes, its limit) from the jetsam snapshot.
    pub zone: Option<(u64, u64)>,
}

/// (value, limit) of each key, in `KEYS` order; None when a reading is missing or the limit is 0. Vnodes count
/// those in use (all minus free): `kern.num_vnodes` sits at `kern.maxvnodes` on a box that has run a while (seen on a
/// dev Mac: 263168 of 263168, 188588 free). Pure.
pub fn values(r: &Raw) -> [Option<(u64, u64)>; 11] {
    let pair = |v: Option<u64>, l: Option<u64>| v.zip(l.filter(|l| *l > 0));
    let wired = r
        .wired_pages
        .zip(r.pagesize)
        .map(|(w, p)| w.saturating_mul(p));
    [
        pair(r.procs, r.maxproc),
        pair(r.uid_top.map(|u| u.1), r.maxprocperuid),
        pair(r.threads, r.maxthreads),
        pair(r.files, r.maxfiles),
        pair(
            r.vnodes
                .zip(r.free_vnodes)
                .map(|(n, f)| n.saturating_sub(f)),
            r.maxvnodes,
        ),
        pair(r.segs, r.seg_limit),
        pair(r.pages, r.page_limit),
        pair(wired, r.mem_bytes),
        r.mbuf_drops.map(|d| (d, 0)),
        r.zone.filter(|z| z.1 > 0),
        r.zone.filter(|z| z.1 > 0),
    ]
}

/// May the zone map's largest zone be attributed to a process? Only `VM.map.entries` (exact name: a zone of a kalloc
/// heap carries the heap's prefix, and none of those is per process). Pure.
pub fn zone_attributable(largest: &[u8]) -> bool {
    largest == MAP_ENTRY_ZONE || largest == MAP_ENTRY_ZONE_SNAPSHOT
}

/// The least VM map entries of a zone-map victim: max(`MAP_ENTRY_MIN`, `MAP_ENTRY_SHARE_PCT` % of `total`, every
/// process's entries together). Pure.
pub fn map_entry_min(total: u64) -> u64 {
    (total / 100)
        .saturating_mul(MAP_ENTRY_SHARE_PCT)
        .max(MAP_ENTRY_MIN)
}

/// The `TOP` VM map entry holders of a snapshot that the tier may choose (`ok` on the table row of the entry's pid),
/// and every entry's map entries summed. Pure (the closure reads the table only).
pub fn map_entry_top(
    entries: impl Iterator<Item = bold_sys::JetsamEntry>,
    t: &Table,
    mut ok: impl FnMut(usize) -> bool,
) -> (Top, u64) {
    let mut top = Top::default();
    let mut total = 0u64;
    for e in entries {
        total = total.saturating_add(e.regions);
        if let Some(i) = t.find(e.pid).filter(|i| ok(*i)) {
            top.offer(e.regions, i);
        }
    }
    (top, total)
}

/// The `TOP` largest (count, row) offered, largest first. No allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Top {
    pub k: [(u64, usize); TOP],
    pub n: usize,
}

impl Top {
    pub fn offer(&mut self, count: u64, row: usize) {
        if self.n < TOP {
            if let Some(s) = self.k.get_mut(self.n) {
                *s = (count, row);
            }
            self.n = self.n.saturating_add(1);
        } else if self.k.last().is_some_and(|l| count > l.0) {
            if let Some(s) = self.k.last_mut() {
                *s = (count, row);
            }
        } else {
            return;
        }
        let mut j = self.n.saturating_sub(1);
        while let Some(up) = j.checked_sub(1) {
            let (Some(a), Some(b)) = (self.k.get(j), self.k.get(up)) else {
                break;
            };
            if a.0 <= b.0 {
                break;
            }
            self.k.swap(j, up);
            j = up;
        }
    }
    pub fn items(&self) -> &[(u64, usize)] {
        self.k.get(..self.n).unwrap_or(&[])
    }
}

/// An open-addressing count of live processes per process group, allocated once.
pub struct PgCount {
    /// (pgid, live members, every member allowed). pgid 0: an empty slot (pgid 0 is never a candidate).
    slots: Vec<(i32, u64, bool)>,
}

impl PgCount {
    pub fn with_capacity(rows: usize) -> PgCount {
        PgCount {
            slots: vec![(0, 0, true); rows.saturating_mul(2).max(16).next_power_of_two()],
        }
    }
    fn slot(&mut self, pg: i32) -> Option<&mut (i32, u64, bool)> {
        let mask = self.slots.len().saturating_sub(1);
        let mut s = (pg as u32).wrapping_mul(2_654_435_761) as usize & mask;
        for _ in 0..self.slots.len() {
            let e = self.slots.get(s).copied()?;
            if e.0 == pg || e.0 == 0 {
                let e = self.slots.get_mut(s)?;
                e.0 = pg;
                return Some(e);
            }
            s = s.wrapping_add(1) & mask;
        }
        None
    }
    /// The (pgid, live members, every member allowed) entry of `pg`, if the last count saw it.
    pub fn find(&self, pg: i32) -> Option<(i32, u64, bool)> {
        let mask = self.slots.len().saturating_sub(1);
        let mut s = (pg as u32).wrapping_mul(2_654_435_761) as usize & mask;
        for _ in 0..self.slots.len() {
            let e = self.slots.get(s).copied()?;
            if e.0 == pg {
                return Some(e);
            }
            if e.0 == 0 {
                return None;
            }
            s = s.wrapping_add(1) & mask;
        }
        None
    }
}

/// The fork-bomb candidates: the `TOP` process groups with the most live members, at least `min` each, where every
/// live member is `ok` (allowed by the tier's scope) and pid > 1, and the pgid is not 0, 1 or `own_pgid`. Zombies do
/// not count (a zombie holds a slot, but SIGKILL frees nothing of it). Returns (pgid, members) rows: `Top`'s row
/// field holds the pgid. Pure (the closure reads the table only).
pub fn groups_by_count(
    t: &Table,
    map: &mut PgCount,
    own_pgid: i32,
    min: u64,
    mut ok: impl FnMut(usize) -> bool,
) -> Top {
    map.slots.fill((0, 0, true));
    for (i, p) in t.procs.iter().enumerate() {
        if p.stat == 5 || p.pgid <= 1 {
            continue;
        }
        let good = p.pid > 1 && ok(i);
        if let Some(e) = map.slot(p.pgid) {
            e.1 = e.1.saturating_add(1);
            e.2 &= good;
        }
    }
    let mut top = Top::default();
    for &(pg, n, good) in &map.slots {
        if pg > 1 && pg != own_pgid && good && n >= min {
            top.offer(n, usize::try_from(pg).unwrap_or(0));
        }
    }
    top
}

/// The least live members of a fork-bomb group: max(`GROUP_MIN_PROCS`, 10 % of `kern.maxproc`).
pub fn group_min(maxproc: u64) -> u64 {
    (maxproc / 10).max(GROUP_MIN_PROCS)
}
/// The least threads of a thread victim: max(`THREAD_MIN`, 2 % of thread_max).
pub fn thread_min(maxthreads: u64) -> u64 {
    (maxthreads / 50).max(THREAD_MIN)
}
/// The least descriptors of a descriptor victim: max(`FD_MIN`, 2 % of `kern.maxfiles`).
pub fn fd_min(maxfiles: u64) -> u64 {
    (maxfiles / 50).max(FD_MIN)
}

/// The first candidate (largest first) that holds at least `min` and is not `protected`. Pure apart from the
/// closure (the daemon reads the path there).
pub fn first_unprotected(
    top: &Top,
    min: u64,
    mut protected: impl FnMut(usize) -> bool,
) -> Option<(u64, usize)> {
    top.items()
        .iter()
        .copied()
        .find(|&(n, i)| n >= min && !protected(i))
}

/// One table row, checked against the last-resort protect list now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Member {
    /// Not protected.
    Free,
    /// The process the table saw is gone (its path cannot be read and its start time is gone or changed): it
    /// protects nothing. A fork bomb's members exit all the time (the test Mac 2026-12-13: two groups of ~1,950 perl
    /// children, each living 5 s), so between the table read and the path read some always have.
    Gone,
    /// Protected, and why (`protect::last_resort`).
    Protected(&'static str),
}

/// The protect check of one row: `path` is its executable path read now (empty: it could not be read);
/// `start_now` reads its start time now, and is called only when the path is empty. An unreadable path still
/// protects while the same process (pid and start time) is alive: the lifeboat never kills what it cannot name.
/// Pure apart from the closure.
pub fn member(
    pid: i32,
    start_then: u64,
    self_pid: i32,
    path: &[u8],
    start_now: impl FnOnce() -> Option<u64>,
) -> Member {
    if path.is_empty() && pid > 1 && pid != self_pid && start_now() != Some(start_then) {
        return Member::Gone;
    }
    match crate::protect::last_resort(pid, self_pid, path) {
        Some(why) => Member::Protected(why),
        None => Member::Free,
    }
}

/// A group's protect check: its first protected live member, and how many members were gone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupCheck {
    pub protector: Option<(i32, &'static str)>,
    pub gone: u64,
}

/// Every live member of group `pg` in `t` through `check`, stopping at the first protected one. Pure apart from the
/// closure (the daemon reads the path and the start time there).
pub fn group_check(t: &Table, pg: i32, mut check: impl FnMut(&Proc) -> Member) -> GroupCheck {
    let mut g = GroupCheck::default();
    for p in t.procs.iter().filter(|p| p.pgid == pg && p.stat != 5) {
        match check(p) {
            Member::Free => {}
            Member::Gone => g.gone = g.gone.saturating_add(1),
            Member::Protected(why) => {
                g.protector = Some((p.pid, why));
                break;
            }
        }
    }
    g
}

/// The member check against the live system: the path into `buf`, the start time only when the path is empty.
/// `member` with the path read now, and the rules' `protect` list after it (`protect::last_resort_listed`).
fn member_now(
    p: &Proc,
    self_pid: i32,
    protect: &[crate::rules::Matcher],
    buf: &mut [u8],
) -> Member {
    let len = bold_sys::exe_path_into(p.pid, buf).unwrap_or(0);
    let path = buf.get(..len).unwrap_or(&[]);
    match member(p.pid, p.start_us, self_pid, path, || {
        bold_sys::start_time_us(p.pid)
    }) {
        Member::Free if protect.iter().any(|m| m.hit(path)) => {
            Member::Protected("the rules' protect list")
        }
        m => m,
    }
}

/// The `n` largest groups in `map` (as `groups_by_count` last filled it), whatever their size or scope: for a skip
/// line. ` pgid <pg> (<count>[, our own group][, not all in scope])`, comma separated.
pub fn write_largest_groups<const N: usize>(
    b: &mut Buf<N>,
    map: &PgCount,
    own_pgid: i32,
    n: usize,
) {
    let mut top = Top::default();
    for &(pg, count, _) in &map.slots {
        if pg > 1 {
            top.offer(count, usize::try_from(pg).unwrap_or(0));
        }
    }
    if top.n == 0 {
        let _ = write!(b, " none");
    }
    for (k, &(count, pg)) in top.items().iter().take(n).enumerate() {
        let pg = i32::try_from(pg).unwrap_or(0);
        let _ = write!(b, "{} pgid {pg} ({count}", if k == 0 { "" } else { "," });
        if pg == own_pgid {
            let _ = write!(b, ", our own group");
        }
        if map.find(pg).is_some_and(|e| !e.2) {
            let _ = write!(b, ", not all in scope");
        }
        let _ = write!(b, ")");
    }
}

/// Is a `skip` line for a key due now? Its last one (None: none since the key went over) is at least
/// `SKIP_REPEAT_MS` old. Records `now` when it is.
pub fn skip_due(last: &mut Option<u64>, now: u64) -> bool {
    if last.is_some_and(|t| now.saturating_sub(t) < SKIP_REPEAT_MS) {
        return false;
    }
    *last = Some(now);
    true
}

/// `path` as text for a reason (`?` when empty or not UTF-8).
fn path_text(path: &[u8]) -> &str {
    std::str::from_utf8(path)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or("?")
}

/// What a fork-bomb group kill needs from the system (a fake in the tests).
pub trait GroupOs {
    /// kill(2); a negative pid is a process group.
    fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32>;
    fn sleep_ms(&mut self, ms: u64);
    /// List the live members of group `pg` now: None when the list cannot be read.
    fn scan(&mut self, pg: i32) -> Option<Scan>;
}

/// A fresh listing of one process group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub listed: usize,
    /// Members on `protect::last_resort` (or whose path cannot be read while the same process is alive), and members
    /// with pid 0 or 1. A member gone before its path was read is not listed.
    pub protected: usize,
}

/// What a fork-bomb group kill did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupKill {
    /// Nothing was killed, and why (the group was resumed with SIGCONT when it had been stopped).
    pub refused: Option<&'static str>,
    /// Live members in the listing taken while the group was stopped.
    pub listed: usize,
    /// kill(-pgid, SIGKILL) succeeded.
    pub killed: bool,
    /// kill(-pgid, SIGKILL) failed with this errno; the group was resumed with SIGCONT.
    pub kill_errno: Option<i32>,
    /// The first SIGSTOP reached the group (so a refusal came after the stop, the settle and a listing).
    pub stopped: bool,
}

/// What a fork-bomb group kill counts as, for the gap and `Recent` (review 2026-12-14). Killed: `Signalled`. Any
/// other outcome after the first SIGSTOP (a protected member in the stopped listing, a listing that failed, the
/// group gone while stopped, a SIGKILL that failed): `Failed`, so the 10 s gap starts and the group is not stopped,
/// listed and resumed again at every poll; it is not dying, so not in `Recent`. A refusal before any signal (pgid
/// 0, 1 or ours, the group gone, the SIGSTOP failed): `Nothing`.
fn group_did(o: &GroupKill) -> Did {
    if o.killed {
        Did::Signalled
    } else if o.stopped {
        Did::Failed
    } else {
        Did::Nothing
    }
}

/// The fork-bomb kill: SIGSTOP the group twice (`STOP_SETTLE_MS` apart: no member can fork while stopped), list it
/// again, and SIGKILL the group only when no member is protected; else SIGCONT and nothing more. A fork bomb's
/// leader is often gone, and it has more members than any fixed plan holds, so unlike
/// `kill::last_resort_group_kill` this needs no leader and no member list: the stop is what makes the listing
/// final. The stop reaches every member, checked or not; a refused group is resumed at once. Never pgid 0 or 1,
/// never `own_pgid`. No allocation, no file I/O.
pub fn group_count_kill(os: &mut impl GroupOs, pg: i32, own_pgid: i32) -> GroupKill {
    let mut o = GroupKill::default();
    if pg <= 1 || pg == own_pgid {
        o.refused = Some("pgid 0, 1 or our own group");
        return o;
    }
    let target = pg.saturating_neg();
    match os.signal(target, kill::SIGSTOP) {
        Ok(()) => o.stopped = true,
        Err(ESRCH) => {
            o.refused = Some("the group is gone");
            return o;
        }
        Err(_) => {
            o.refused = Some("SIGSTOP to the group failed");
            return o;
        }
    }
    os.sleep_ms(STOP_SETTLE_MS);
    let _ = os.signal(target, kill::SIGSTOP);
    let refuse = match os.scan(pg) {
        None => Some("the group could not be listed"),
        Some(s) => {
            o.listed = s.listed;
            if s.protected > 0 {
                Some("a member is protected")
            } else if s.listed == 0 {
                Some("the group is gone")
            } else {
                None
            }
        }
    };
    if let Some(why) = refuse {
        let _ = os.signal(target, kill::SIGCONT);
        o.refused = Some(why);
        return o;
    }
    // A SIGKILL that fails must not leave the group stopped after BoldOS stops acting (2026-12-14, review round 3,
    // Astra #7): resume it, as a refusal does.
    match os.signal(target, kill::SIGKILL) {
        Ok(()) => o.killed = true,
        Err(e) => {
            o.kill_errno = Some(e);
            let _ = os.signal(target, kill::SIGCONT);
        }
    }
    o
}

/// The line of a fork-bomb group kill: (`ev`, the resource `action`, whether its kill record stays), with the
/// outcome added to `reason`. A SIGKILL that failed is a `kill-failed` line and its kill record goes (2026-12-14,
/// review round 3): before, it was a `kill` line, counted as a kill, with the record of a death that did not happen.
fn group_kill_line<const N: usize>(
    out: &GroupKill,
    reason: &mut Buf<N>,
) -> (&'static str, &'static str, bool) {
    if let Some(why) = out.refused {
        let _ = write!(reason, "; not signalled: {why}");
        return ("skip", "skip", false);
    }
    if !out.killed {
        let _ = write!(
            reason,
            "; SIGSTOP, then SIGKILL to the process group ({} members listed while stopped): the SIGKILL failed \
             (errno {}); the group was resumed with SIGCONT",
            out.listed,
            out.kill_errno.unwrap_or(0)
        );
        return ("kill-failed", "kill-failed", false);
    }
    let _ = write!(
        reason,
        "; SIGSTOP, then SIGKILL to the process group ({} members listed while stopped)",
        out.listed
    );
    ("kill", "kill-group", true)
}

impl GroupOs for RealOs<'_> {
    fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32> {
        bold_sys::send_signal(pid, sig)
    }
    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    fn scan(&mut self, pg: i32) -> Option<Scan> {
        let n = bold_sys::proc_table_into(self.kinfo)?;
        let recs = self.kinfo.get(..n)?;
        let mut s = Scan::default();
        for k in bold_sys::kinfo_records(recs).filter(|k| k.pgid == pg && k.stat != 5) {
            // A member that exited between the listing and its path read (it was already exiting at the SIGSTOP)
            // protects nothing; an unreadable path of a member still alive does.
            let row = Proc {
                pid: k.pid,
                start_us: k.start_us,
                ..Proc::default()
            };
            match member_now(&row, self.self_pid, self.protect, self.path) {
                Member::Gone => {}
                Member::Free => s.listed = s.listed.saturating_add(1),
                Member::Protected(_) => {
                    s.listed = s.listed.saturating_add(1);
                    s.protected = s.protected.saturating_add(1);
                }
            }
        }
        Some(s)
    }
}

/// The slot of an acting key in `ACTING` (None: the key does not act).
pub fn acting_slot(k: Key) -> Option<usize> {
    ACTING.iter().position(|a| *a == k)
}

/// The acting keys' rate limit, pure: one gap per key. Only the sensors read or move it; the memory tier's gap and cap
/// are in `decide::Engine`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableGate {
    /// Per `ACTING` slot: the time its gap ends.
    next_ms: [u64; ACTING.len()],
}

impl TableGate {
    /// May the key in `slot` act at `now`? Err: the milliseconds until its gap ends.
    pub fn check(&self, slot: usize, now: u64) -> Result<(), u64> {
        let next = self.next_ms.get(slot).copied().unwrap_or(u64::MAX);
        if now < next {
            return Err(next.saturating_sub(now));
        }
        Ok(())
    }

    /// The key in `slot` killed or would-kill at `now`: its gap starts.
    pub fn note(&mut self, slot: usize, now: u64) {
        if let Some(s) = self.next_ms.get_mut(slot) {
            *s = now.saturating_add(TABLE_GAP_MS);
        }
    }
}

/// What one action did, for the gap and `Recent` (`Sensors::acted`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Did {
    /// A signal was sent: the gap starts and the victim goes into `Recent`.
    Signalled,
    /// The SIGKILL failed, or a procs group was refused after its SIGSTOP (`group_did`): the gap starts (the attempt
    /// counts). One process goes into `Recent` as stuck. A group does not: often one member or one listing refused it.
    Failed,
    /// Dry run: a would-kill or its repeat. As `Signalled`, so dry run chooses what armed would.
    Dry,
    /// Nothing sent (the identity or path changed, or the group was refused before any signal): no gap, nothing kept.
    Nothing,
}

/// What the poll hook needs from the daemon (one struct, so the daemon's call stays one line).
pub struct Ctx<'a, 'b> {
    pub now: u64,
    pub sys: &'a mut Sys,
    pub table: &'a Table,
    pub rules: &'a Rules,
    pub engine: &'a mut Engine,
    pub log: &'a mut Log,
    pub own_pgid: i32,
    pub os: RealOs<'b>,
    pub euid: u32,
    pub only_tree_of: Option<i32>,
}

/// The state kept between polls, and the buffers allocated at start.
pub struct Sensors {
    snap: Snapshot,
    mbuf_quiet: u32,
    last_drops: Option<u64>,
    pgs: PgCount,
    uids: [(u32, u64); 64],
    fds: Vec<u8>,
    pagesize: Option<u64>,
    /// Per `ACTING` slot: the last dry-run victim (pid, start) and when its `would-kill` was written.
    last_would: [Repeat; ACTING.len()],
    /// The acting keys' rate limit.
    gate: TableGate,
    /// Per key: when its last `skip` line (not acting while over) was written; cleared when the key is not over.
    last_skip: [Option<u64>; KEYS.len()],
    /// The libnotify check token of the thermal key (None: registration failed), the last raw level, the hysteresis.
    thermal_token: Option<i32>,
    thermal_raw: Option<u64>,
    thermal: ThermalHyst,
    /// The jetsam snapshot buffer (empty when not root: the call is root only) and the bytes of this poll's snapshot.
    jetsam: Vec<u8>,
    jetsam_len: usize,
    /// A guest VM: the thermal level is the host's, so it is not read (the level stays calm, `docs/parts/lifeboat.md`).
    pub guest: bool,
}

fn int(n: &std::ffi::CStr) -> Option<u64> {
    bold_sys::sysctl_int_c(n).and_then(|v| u64::try_from(v).ok())
}

impl Sensors {
    /// `rows`: the process table's capacity. Allocates the group counter and the descriptor buffer (lazily backed
    /// pages: they cost memory only when used).
    pub fn new(rows: usize) -> Sensors {
        Sensors {
            snap: Snapshot::default(),
            mbuf_quiet: 0,
            last_drops: None,
            pgs: PgCount::with_capacity(rows),
            uids: [(0, 0); 64],
            fds: vec![0; FD_BUF_ENTRIES.saturating_mul(8)],
            pagesize: int(c"hw.pagesize"),
            last_would: [Repeat::default(); ACTING.len()],
            gate: TableGate::default(),
            last_skip: [None; KEYS.len()],
            // Once at start: notify_register_check talks to notifyd and allocates in libnotify.
            thermal_token: bold_sys::thermal_register().ok(),
            thermal_raw: None,
            thermal: ThermalHyst::default(),
            // Root only (EPERM otherwise): no buffer, no call, `zone_map` null. Lazily backed pages: the kernel's
            // copy-out touches only what the snapshot fills (at most 288 bytes per process).
            jetsam: if bold_sys::euid() == 0 {
                vec![0; bold_sys::jetsam_buf_len(rows)]
            } else {
                Vec::new()
            },
            jetsam_len: 0,
            guest: false,
        }
    }

    /// This poll's jetsam snapshot (the zone map and the per-process map entries); None when not root or failed.
    fn read_zone(&mut self) -> Option<bold_sys::ZoneMap> {
        self.jetsam_len = 0;
        if self.jetsam.is_empty() {
            return None;
        }
        let n = bold_sys::jetsam_snapshot_into(&mut self.jetsam).ok()?;
        let z = bold_sys::zone_map_of(self.jetsam.get(..n)?)?;
        self.jetsam_len = n;
        Some(z)
    }

    /// The thermal level: `notify_check` each poll (shared memory, no IPC), `notify_get_state` only when it moved (an
    /// IPC to notifyd; the first check of a new token always reports a move). A failed read keeps the last value.
    fn read_thermal(&mut self) -> Option<u64> {
        if self.guest {
            return None;
        }
        let tok = self.thermal_token?;
        if bold_sys::notify_changed(tok) == Ok(true) {
            if let Ok(v) = bold_sys::notify_state(tok) {
                self.thermal_raw = Some(v);
            }
        }
        self.thermal_raw
    }

    /// The key `k` acted on (`pid`, `start_us`) (and for procs the group `pgid`) at `now`, with outcome `did`.
    fn acted(
        &mut self,
        recent: &mut Recent,
        k: Key,
        (pid, start_us): (i32, u64),
        pgid: Option<i32>,
        did: Did,
        now: u64,
    ) {
        if did == Did::Nothing {
            return;
        }
        if let Some(slot) = acting_slot(k) {
            self.gate.note(slot, now);
        }
        let stuck = did == Did::Failed;
        if !(stuck && pgid.is_some()) {
            recent.note(RecentVictim {
                pid,
                start_us,
                pgid,
                by: k.name(),
                at_ms: now,
                stuck,
            });
        }
    }

    /// The readings of the last poll.
    pub fn snapshot(&self) -> Snapshot {
        self.snap
    }

    /// The sysctls and the per-process thread counts. Also returns the `TOP` thread holders the tier may choose.
    fn sample(&mut self, c: &Ctx) -> (Raw, Top) {
        let t = c.table;
        let mut threads = 0u64;
        let mut tops = Top::default();
        self.uids = [(0, 0); 64];
        for (i, p) in t.procs.iter().enumerate() {
            if let Some(slot) = self.uids.iter_mut().find(|u| u.1 == 0 || u.0 == p.uid) {
                *slot = (p.uid, slot.1.saturating_add(1));
            }
            if p.stat == 5 {
                continue;
            }
            if let Some(n) = bold_sys::thread_count(p.pid) {
                threads = threads.saturating_add(u64::from(n));
                if t.in_tier_scope(i, c.euid, c.only_tree_of) {
                    tops.offer(u64::from(n), i);
                }
            }
        }
        let uid_top = self
            .uids
            .iter()
            .filter(|u| u.1 > 0)
            .max_by_key(|u| u.1)
            .copied();
        let pages = int(c"vm.compressor.pages_compressed")
            .or_else(|| int(c"vm.compressor_segment_pages_compressed"));
        let page_limit = int(c"vm.compressor.pages_compressed_limit")
            .or_else(|| int(c"vm.compressor_segment_pages_compressed_limit"));
        let raw = Raw {
            procs: u64::try_from(t.procs.len()).ok(),
            maxproc: int(c"kern.maxproc"),
            uid_top,
            maxprocperuid: int(c"kern.maxprocperuid"),
            threads: Some(threads),
            maxthreads: int(c"kern.num_threads"),
            files: int(c"kern.num_files"),
            maxfiles: int(c"kern.maxfiles"),
            vnodes: int(c"kern.num_vnodes"),
            free_vnodes: int(c"kern.free_vnodes"),
            maxvnodes: int(c"kern.maxvnodes"),
            segs: int(c"vm.compressor.segment.total"),
            seg_limit: int(c"vm.compressor.segment.limit"),
            pages,
            page_limit,
            // macOS 12 and 15 have only the second name.
            wired_pages: int(c"vm.page_wired_count").or_else(|| int(c"vm.page_wire_count")),
            pagesize: self.pagesize,
            mem_bytes: Some(c.sys.mem_bytes).filter(|m| *m > 0),
            mbuf_drops: bold_sys::mbuf_denied().map(|d| u64::from(d.0)),
            zone: None,
        };
        (raw, tops)
    }

    /// One poll: read, log the crossings, feed the compressor state into `sys.swap_headroom`, write the snapshot to
    /// `log.resources`, and act on each exhausted table whose gap allows it.
    pub fn poll(&mut self, mut c: Ctx) {
        let (mut raw, thread_top) = self.sample(&c);
        // Not at kernel pressure 4: the kernel allocates the snapshot with Z_WAITOK, which can wait for free pages,
        // and this is the decision thread. The zone keys keep their state; the reading is null for that poll.
        self.snap.zone = if c.sys.kernel_level >= 4 {
            self.jetsam_len = 0;
            None
        } else {
            self.read_zone()
        };
        raw.zone = self.snap.zone.map(|z| (z.size, z.capacity));
        let lr = c.rules.last_resort;
        let mode = tier_mode(lr);
        let vals = values(&raw);
        let mut line: Buf<1024> = Buf::default();
        let mut tail: Buf<512> = Buf::default();
        for k in KEYS {
            let Some(r) = self.snap.r.get_mut(k.idx()) else {
                continue;
            };
            let Some((value, limit)) = vals.get(k.idx()).copied().flatten() else {
                r.known = false;
                continue;
            };
            let e = if k == Key::MbufDenied {
                let grew = self.last_drops.is_some_and(|d| value > d);
                self.last_drops = Some(value);
                let (over, q, e) = mbuf_step(r.over, self.mbuf_quiet, grew);
                (r.over, self.mbuf_quiet) = (over, q);
                e
            } else {
                let e = edge(r.over, pct(value, limit), k.enter_pct());
                if let Some(now_over) = e {
                    r.over = now_over;
                }
                e
            };
            (r.known, r.value, r.limit) = (true, value, limit);
            if let Some(enter) = e {
                let r = *r;
                tail_for(&mut tail, k, r.value, r.limit, Some(enter), k.action());
                line.clear();
                let _ = write!(line, "{} ", k.name());
                if k == Key::MbufDenied {
                    let _ = write!(
                        line,
                        "{}: {} requests for memory denied in all",
                        if enter {
                            "denied requests grew"
                        } else {
                            "no new denied requests"
                        },
                        r.value
                    );
                } else {
                    let _ = write!(
                        line,
                        "{} {} %: {} of {}",
                        if enter { "over" } else { "back under" },
                        k.enter_pct(),
                        r.value,
                        r.limit
                    );
                }
                if let (Key::ZoneMapWarn | Key::ZoneMap, Some(z)) = (k, self.snap.zone) {
                    let _ = write!(line, "; the largest zone is ");
                    line.push_json_str(z.largest());
                    let _ = write!(line, " ({} bytes)", z.largest_size);
                }
                let _ = write!(line, "; {}", k.action());
                c.log.event_with(
                    "resource",
                    mode,
                    c.now,
                    None,
                    Some(c.sys),
                    line.as_str(),
                    tail.bytes(),
                );
            }
        }
        self.snap.top_uid = raw.uid_top.map(|u| u.0);
        if self.guest {
            // The host's heat is not the guest's: forget a level read before the guest mode was on.
            self.thermal = ThermalHyst::default();
            self.thermal_raw = None;
        }
        let traw = self.read_thermal();
        if let Some((from, to)) = thermal_step(&mut self.thermal, traw.and_then(Thermal::from_raw))
        {
            let heavy = to >= Thermal::Heavy;
            line.clear();
            let _ = write!(
                line,
                "thermal pressure {} (raw {}), was {}; {}",
                to.name(),
                traw.unwrap_or(0),
                from.map_or("unknown", Thermal::name),
                if heavy {
                    "the CPU ladder demotes after 1 window and kills a tier member after 3"
                } else {
                    "the CPU ladder uses its configured times"
                }
            );
            tail.clear();
            let _ = write!(
                tail,
                ",\"key\":\"thermal\",\"value\":{},\"limit\":null,\"pct\":null,\"edge\":\"{}\",\"action\":\"{}\"",
                traw.unwrap_or(0),
                if from.is_none_or(|f| to > f) { "up" } else { "down" },
                if heavy { "cpu ladder: 1 window" } else { "none" }
            );
            c.log.event_with(
                "thermal",
                c.rules.mode,
                c.now,
                None,
                Some(c.sys),
                line.as_str(),
                tail.bytes(),
            );
        }
        c.engine.thermal_heavy = self.thermal.heavy();
        self.snap.thermal = self
            .thermal_token
            .filter(|_| !self.guest)
            .map(|_| ThermalSnap {
                raw: traw,
                shown: self.thermal.shown,
            });
        let comp = [Key::CompressorSegments, Key::CompressorPages];
        if comp.iter().any(|k| self.snap.get(*k).over) {
            c.sys.swap_headroom = false;
        }
        c.log.resources = Some(self.snap);
        for k in KEYS {
            if !self.snap.get(k).over {
                if let Some(s) = self.last_skip.get_mut(k.idx()) {
                    *s = None;
                }
            }
        }
        // The keys that act, in their order. Each has its own gap (`TableGate`): more than one may act in a poll,
        // each on its own top holder. Every way of not acting while one is over writes one `skip` line per key per
        // minute, with the reason (`skip`).
        let mut over = [None; ACTING.len()];
        for (slot, k) in over.iter_mut().zip(ACTING) {
            if self.snap.get(k).over {
                *slot = Some(k);
            }
        }
        let mut why: Buf<256> = Buf::default();
        if lr == LastResort::Off {
            let _ = write!(
                why,
                "the last-resort tier is off (the rules' last_resort is off)"
            );
            for k in over.into_iter().flatten() {
                self.skip(&mut c, mode, k, why.as_str());
            }
            return;
        }
        for (slot, k) in over.into_iter().enumerate() {
            let Some(k) = k else { continue };
            if let Err(wait) = self.gate.check(slot, c.now) {
                why.clear();
                let _ = write!(
                    why,
                    "{}'s own gap: one kill or would-kill per {} s for this key (no other key's kill and no \
                     memory-tier kill starts it); the gap ends in {wait} ms",
                    k.name(),
                    TABLE_GAP_MS / 1000
                );
                self.skip(&mut c, mode, k, why.as_str());
                continue;
            }
            match k {
                Key::Procs => self.act_procs(&mut c, mode, &raw),
                Key::Threads => {
                    let th = raw.maxthreads.unwrap_or(0);
                    self.act_one(
                        &mut c,
                        mode,
                        Key::Threads,
                        &thread_top,
                        thread_min(th),
                        th,
                        None,
                    );
                }
                Key::Files => {
                    let mut top = Top::default();
                    for i in 0..c.table.procs.len() {
                        let Some(p) = c.table.get(i) else { break };
                        if c.table.in_tier_scope(i, c.euid, c.only_tree_of) {
                            if let Some(n) = bold_sys::fd_count_into(p.pid, &mut self.fds) {
                                top.offer(u64::try_from(n).unwrap_or(u64::MAX), i);
                            }
                        }
                    }
                    let mf = raw.maxfiles.unwrap_or(0);
                    self.act_one(&mut c, mode, Key::Files, &top, fd_min(mf), mf, None);
                }
                _ => self.act_zone(&mut c, mode),
            }
        }
    }

    /// A `skip` line for `k` is due at `now` (`skip_due` on the key's timer): the same one-per-minute limit for a
    /// kill attempt that sent nothing (a changed identity, a protected path, a refused group) as for `skip`.
    fn skip_line_due(&mut self, k: Key, now: u64) -> bool {
        self.last_skip
            .get_mut(k.idx())
            .is_some_and(|last| skip_due(last, now))
    }

    /// Not acting while `k` is over: one `skip` line per key per `SKIP_REPEAT_MS`, with no process, the key's tail
    /// (`action` `skip`) and `why`.
    fn skip(&mut self, c: &mut Ctx, mode: Mode, k: Key, why: &str) {
        let Some(last) = self.last_skip.get_mut(k.idx()) else {
            return;
        };
        if !skip_due(last, c.now) {
            return;
        }
        let r = self.snap.get(k);
        let mut reason: Buf<1024> = Buf::default();
        let mut tail: Buf<512> = Buf::default();
        let _ = write!(
            reason,
            "last-resort-{}: not acting while {} is at {} of {} ({} %): {why}",
            k.name(),
            k.name(),
            r.value,
            r.limit,
            r.pct().unwrap_or(0)
        );
        tail_for(&mut tail, k, r.value, r.limit, None, "skip");
        c.log.event_with(
            "skip",
            mode,
            c.now,
            None,
            Some(c.sys),
            reason.as_str(),
            tail.bytes(),
        );
    }

    /// The zone map at 90 %: when the largest zone is `VM.map.entries`, SIGKILL the process with the most map entries
    /// (from the same snapshot), if it holds at least `map_entry_min`; any other largest zone is logged only (at the
    /// crossing), because no per-process count covers it.
    fn act_zone(&mut self, c: &mut Ctx, mode: Mode) {
        let Some(z) = self.snap.zone else {
            self.skip(
                c,
                mode,
                Key::ZoneMap,
                "no zone map reading this poll (kernel pressure 4, or the jetsam snapshot failed)",
            );
            return;
        };
        if !zone_attributable(z.largest()) {
            let mut why: Buf<256> = Buf::default();
            let _ = write!(why, "the largest zone is ");
            why.push_json_str(z.largest());
            let _ = write!(
                why,
                " ({} bytes): only VM.map.entries is counted per process, so nothing is chosen",
                z.largest_size
            );
            self.skip(c, mode, Key::ZoneMap, why.as_str());
            return;
        }
        let t = c.table;
        let (euid, tree) = (c.euid, c.only_tree_of);
        let snap = self.jetsam.get(..self.jetsam_len).unwrap_or(&[]);
        let (top, total) = map_entry_top(bold_sys::jetsam_entries(snap), t, |i| {
            t.in_tier_scope(i, euid, tree)
        });
        let r = self.snap.get(Key::ZoneMap);
        let mut note: Buf<256> = Buf::default();
        let _ = write!(
            note,
            "the zone map holds {} of {} bytes ({} %) and its largest zone is VM.map.entries ({} bytes); {total} map entries in all",
            r.value,
            r.limit,
            r.pct().unwrap_or(0),
            z.largest_size
        );
        self.act_one(
            c,
            mode,
            Key::ZoneMap,
            &top,
            map_entry_min(total),
            total,
            Some(note.as_str()),
        );
    }

    /// A dry-run line for this (pid, start) was written for key `k` less than a minute ago.
    /// Per key: with more than one key acting in a poll, one shared slot would let two keys reset each other's repeat.
    fn repeat(&mut self, k: Key, pid: i32, start: u64, now: u64) -> bool {
        acting_slot(k)
            .and_then(|i| self.last_would.get_mut(i))
            .is_some_and(|last| last.again(pid, start, now))
    }

    /// The fork bomb: the largest process group by process count.
    fn act_procs(&mut self, c: &mut Ctx, mode: Mode, raw: &Raw) {
        let t = c.table;
        let (euid, tree) = (c.euid, c.only_tree_of);
        let maxproc = raw.maxproc.unwrap_or(0);
        let min = group_min(maxproc);
        let top = groups_by_count(t, &mut self.pgs, c.own_pgid, min, |i| {
            t.in_tier_scope(i, euid, tree)
        });
        // Every live member against the tier's protect list, largest group first. A member gone since the table
        // was read protects nothing (`Member::Gone`); the stopped listing in `group_count_kill` checks again.
        let path = &mut *c.os.path;
        let (self_pid, protect) = (c.os.self_pid, c.os.protect);
        let mut refused = [(0i32, 0u64, 0i32, ""); TOP];
        let mut nref = 0usize;
        let mut gone = 0u64;
        let (recent, now) = (&c.engine.recent, c.now);
        let pick = first_unprotected(&top, min, |pg| {
            let pg = i32::try_from(pg).unwrap_or(0);
            if let Some(rv) = recent.group(pg, now) {
                let n = top
                    .items()
                    .iter()
                    .find(|e| e.1 == pg as usize)
                    .map_or(0, |e| e.0);
                if let Some(s) = refused.get_mut(nref) {
                    *s = (pg, n, rv.pid, rv.why());
                    nref = nref.saturating_add(1);
                }
                return true;
            }
            let g = group_check(t, pg, |p| member_now(p, self_pid, protect, path));
            gone = gone.saturating_add(g.gone);
            if let Some((pid, why)) = g.protector {
                let n = top
                    .items()
                    .iter()
                    .find(|e| e.1 == pg as usize)
                    .map_or(0, |e| e.0);
                if let Some(s) = refused.get_mut(nref) {
                    *s = (pg, n, pid, why);
                    nref = nref.saturating_add(1);
                }
            }
            g.protector.is_some()
        });
        let mut pbuf = [0u8; bold_sys::PATH_MAX];
        let Some((count, pg)) = pick else {
            let mut why: Buf<1024> = Buf::default();
            if top.n == 0 {
                let _ = write!(
                    why,
                    "no process group reaches the floor of {min} live members (max({GROUP_MIN_PROCS}, 10 % of kern.maxproc {maxproc})) with every member in scope"
                );
                if euid != 0 && tree.is_none() {
                    let _ = write!(
                        why,
                        " (the lifeboat is not root and no test tree is set: nothing is in scope)"
                    );
                }
            } else {
                let _ = write!(
                    why,
                    "every group over the floor of {min} holds a protected member or is a recent victim:"
                );
                for (k, &(pg, n, pid, w)) in refused.get(..nref).unwrap_or(&[]).iter().enumerate() {
                    let len = bold_sys::exe_path_into(pid, &mut pbuf).unwrap_or(0);
                    let _ = write!(
                        why,
                        "{} pgid {pg} ({n}): pid {pid} {} ({w})",
                        if k == 0 { "" } else { ";" },
                        path_text(pbuf.get(..len).unwrap_or(&[]))
                    );
                }
            }
            if gone > 0 {
                let _ = write!(why, "; {gone} members exited since the table was read");
            }
            let _ = write!(why, "; the largest groups:");
            write_largest_groups(&mut why, &self.pgs, c.own_pgid, 3);
            self.skip(c, mode, Key::Procs, why.as_str());
            return;
        };
        let pg = i32::try_from(pg).unwrap_or(0);
        // The line's process: the leader when it is alive, else the first member.
        let Some(lead) = t
            .find(pg)
            .and_then(|i| t.get(i))
            .filter(|p| p.pgid == pg && p.stat != 5)
            .or_else(|| t.procs.iter().find(|p| p.pgid == pg && p.stat != 5))
            .copied()
        else {
            let mut why: Buf<128> = Buf::default();
            let _ = write!(
                why,
                "pgid {pg} ({count} members) has no live member left in the table"
            );
            self.skip(c, mode, Key::Procs, why.as_str());
            return;
        };
        let n = bold_sys::exe_path_into(lead.pid, &mut pbuf).unwrap_or(0);
        let v = victim(
            &lead,
            pbuf.get(..n).unwrap_or(&[]),
            TIER_LAST_RESORT_GROUP,
            "last-resort-procs",
        );
        let mut reason: Buf<1024> = Buf::default();
        let mut tail: Buf<512> = Buf::default();
        let r = self.snap.get(Key::Procs);
        let did: Did;
        let _ = write!(
            reason,
            "last-resort-procs: the process table is at {} of {} ({} %); pgid {pg}, {count} live members (floor {min})",
            r.value,
            r.limit,
            r.pct().unwrap_or(0)
        );
        let ev = if mode == Mode::DryRun {
            if self.repeat(Key::Procs, lead.pid, lead.start_us, c.now) {
                self.acted(
                    &mut c.engine.recent,
                    Key::Procs,
                    (lead.pid, lead.start_us),
                    Some(pg),
                    Did::Dry,
                    c.now,
                );
                return;
            }
            tail_for(&mut tail, Key::Procs, count, r.limit, None, "would-kill");
            did = Did::Dry;
            "would-kill"
        } else {
            let k = crate::kills::Kill::new(
                lead.pid,
                lead.start_us,
                pg,
                crate::log::wall_ms(),
                9,
                c.engine.level.name(),
                crate::kills::WHY_LAST_RESORT,
                "last-resort-procs",
            );
            let h = crate::kills::Head::of(c.rules, c.engine.level);
            c.log.record_kill(h, k, mode, c.now);
            let out = group_count_kill(&mut c.os, pg, c.own_pgid);
            let (ev, action, kept) = group_kill_line(&out, &mut reason);
            if !kept {
                c.log.forget_kill(lead.pid, lead.start_us);
            }
            did = group_did(&out);
            tail_for(&mut tail, Key::Procs, count, r.limit, None, action);
            ev
        };
        if ev != "skip" || self.skip_line_due(Key::Procs, c.now) {
            c.log.event_with(
                ev,
                mode,
                c.now,
                Some(&v),
                Some(c.sys),
                reason.as_str(),
                tail.bytes(),
            );
        }
        self.acted(
            &mut c.engine.recent,
            Key::Procs,
            (lead.pid, lead.start_us),
            Some(pg),
            did,
            c.now,
        );
    }

    /// The top thread, descriptor or VM map entry holder: one process, SIGKILL (`Log::kill_one`). `note`
    /// replaces the reason's "the system holds ..." part (the zone map: its bytes, while `limit` counts map entries).
    #[allow(clippy::too_many_arguments)]
    fn act_one(
        &mut self,
        c: &mut Ctx,
        mode: Mode,
        k: Key,
        top: &Top,
        min: u64,
        limit: u64,
        note: Option<&str>,
    ) {
        let t = c.table;
        let path = &mut *c.os.path;
        let (self_pid, protect) = (c.os.self_pid, c.os.protect);
        // One process each: a holder that is gone, or a recent victim of either tier (`Recent`: it may still be
        // exiting), is passed over like a protected one (the next is tried).
        let mut refused = [(0usize, ""); TOP];
        let mut nref = 0usize;
        let (recent, now) = (&c.engine.recent, c.now);
        let pick = first_unprotected(top, min, |i| {
            let Some(p) = t.get(i) else { return true };
            let why = if let Some(rv) = recent.covers(p.pid, p.start_us, p.pgid, now) {
                rv.why()
            } else {
                match member_now(p, self_pid, protect, path) {
                    Member::Free => return false,
                    Member::Gone => "gone since the table was read",
                    Member::Protected(w) => w,
                }
            };
            if let Some(s) = refused.get_mut(nref) {
                *s = (i, why);
                nref = nref.saturating_add(1);
            }
            true
        });
        let mut pbuf = [0u8; bold_sys::PATH_MAX];
        let Some((count, i)) = pick else {
            let mut why: Buf<1024> = Buf::default();
            if nref == 0 {
                let _ = write!(why, "no holder reaches the floor of {min}");
                if c.euid != 0 && c.only_tree_of.is_none() {
                    let _ = write!(
                        why,
                        " (the lifeboat is not root and no test tree is set: nothing is in scope)"
                    );
                }
            } else {
                let _ = write!(
                    why,
                    "every holder over the floor of {min} is protected, gone or a recent victim:"
                );
                for (k, &(i, w)) in refused.get(..nref).unwrap_or(&[]).iter().enumerate() {
                    let pid = t.get(i).map_or(0, |p| p.pid);
                    let len = bold_sys::exe_path_into(pid, &mut pbuf).unwrap_or(0);
                    let _ = write!(
                        why,
                        "{} pid {pid} {} ({w})",
                        if k == 0 { "" } else { ";" },
                        path_text(pbuf.get(..len).unwrap_or(&[]))
                    );
                }
            }
            let _ = write!(why, "; the largest holders in scope:");
            if top.n == 0 {
                let _ = write!(why, " none");
            }
            for (k, &(n, i)) in top.items().iter().take(3).enumerate() {
                let pid = t.get(i).map_or(0, |p| p.pid);
                let len = bold_sys::exe_path_into(pid, &mut pbuf).unwrap_or(0);
                let _ = write!(
                    why,
                    "{} pid {pid} {} ({n})",
                    if k == 0 { "" } else { "," },
                    path_text(pbuf.get(..len).unwrap_or(&[]))
                );
            }
            self.skip(c, mode, k, why.as_str());
            return;
        };
        let Some(p) = t.get(i).copied() else {
            self.skip(c, mode, k, "the chosen holder's row is gone from the table");
            return;
        };
        let n = bold_sys::exe_path_into(p.pid, &mut pbuf).unwrap_or(0);
        let mut rule: Buf<48> = Buf::default();
        let _ = write!(rule, "last-resort-{}", k.name());
        let v = victim(
            &p,
            pbuf.get(..n).unwrap_or(&[]),
            TIER_LAST_RESORT,
            rule.as_str(),
        );
        let r = self.snap.get(k);
        let mut reason: Buf<1024> = Buf::default();
        let mut tail: Buf<512> = Buf::default();
        let _ = write!(reason, "last-resort-{}: ", k.name());
        match note {
            Some(n) => {
                let _ = write!(reason, "{n}");
            }
            None => {
                let _ = write!(
                    reason,
                    "the system holds {} of {} ({} %)",
                    r.value,
                    limit,
                    r.pct().unwrap_or(0)
                );
            }
        }
        let _ = write!(reason, "; this process holds {count} (floor {min})");
        let did: Did;
        let ev = if mode == Mode::DryRun {
            if self.repeat(k, p.pid, p.start_us, c.now) {
                self.acted(
                    &mut c.engine.recent,
                    k,
                    (p.pid, p.start_us),
                    None,
                    Did::Dry,
                    c.now,
                );
                return;
            }
            tail_for(&mut tail, k, count, limit, None, "would-kill");
            did = Did::Dry;
            "would-kill"
        } else {
            let rec = crate::kills::Kill::new(
                p.pid,
                p.start_us,
                p.pgid,
                crate::log::wall_ms(),
                9,
                c.engine.level.name(),
                crate::kills::WHY_LAST_RESORT,
                rule.as_str(),
            );
            let h = crate::kills::Head::of(c.rules, c.engine.level);
            let list = List::LastResort;
            let out = c
                .log
                .kill_one(&mut c.os, h, rec, p.uid, list, mode, c.now, &mut reason);
            did = match out {
                KillOutcome::Killed => Did::Signalled,
                KillOutcome::Failed(_) => Did::Failed,
                KillOutcome::Mismatch | KillOutcome::Spared => Did::Nothing,
            };
            let ev = out.ev();
            tail_for(&mut tail, k, count, limit, None, ev);
            ev
        };
        if ev != "skip" || self.skip_line_due(k, c.now) {
            c.log.event_with(
                ev,
                mode,
                c.now,
                Some(&v),
                Some(c.sys),
                reason.as_str(),
                tail.bytes(),
            );
        }
        self.acted(
            &mut c.engine.recent,
            k,
            (p.pid, p.start_us),
            None,
            did,
            c.now,
        );
    }
}

/// `rule`: the log's `rule` field, `last-resort-procs` or `last-resort-<key>` (the reason's first word).
fn victim<'a>(p: &Proc, path: &'a [u8], tier: &'static str, rule: &'a str) -> Victim<'a> {
    Victim {
        pid: p.pid,
        start_us: p.start_us,
        uid: p.uid,
        path,
        tree_fp: 0,
        growth_mb_min: 0,
        tier,
        pgid: p.pgid,
        rule,
    }
}

/// The extra fields of a resource line: `,"key":..,"value":..,"limit":..,"pct":..,"edge":..,"action":..`. On a
/// crossing `value` and `limit` are the system's; on a kill line `value` is the victim's count.
pub fn tail_for<const N: usize>(
    b: &mut Buf<N>,
    k: Key,
    value: u64,
    limit: u64,
    enter: Option<bool>,
    action: &str,
) {
    b.clear();
    let _ = write!(
        b,
        ",\"key\":\"{}\",\"value\":{value},\"limit\":{limit},\"pct\":",
        k.name()
    );
    b.push_opt(pct(value, limit));
    let _ = write!(
        b,
        ",\"edge\":{},\"action\":\"",
        match enter {
            Some(true) => "\"enter\"",
            Some(false) => "\"exit\"",
            None => "null",
        }
    );
    b.push_json_str(action.as_bytes());
    b.push(b"\"");
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::readings::Reading;
    use crate::recent::{RECENT_MS, STUCK_MS};
    use crate::table::tests::{p as row, table};

    #[test]
    fn a_key_enters_at_its_line_and_leaves_five_points_under() {
        assert_eq!(pct(90, 100), Some(90));
        assert_eq!(pct(1, 0), None, "an unknown limit");
        assert_eq!(pct(u64::MAX, 3), Some(u64::MAX / 3), "saturating");
        // Negative control: below the line nothing happens.
        assert_eq!(edge(false, Some(89), 90), None);
        assert_eq!(edge(false, Some(90), 90), Some(true));
        assert_eq!(edge(true, Some(86), 90), None, "inside the hysteresis");
        assert_eq!(edge(true, Some(84), 90), Some(false));
        assert_eq!(
            edge(true, Some(99), 90),
            None,
            "no line per poll while over"
        );
        assert_eq!(edge(true, None, 90), None, "unknown keeps the state");
        // The mbuf key: growth enters, 6 quiet polls leave, growth in between restarts the count.
        let (mut over, mut q) = (false, 0);
        let (o, qq, e) = mbuf_step(over, q, true);
        assert_eq!((o, e), (true, Some(true)));
        (over, q) = (o, qq);
        for n in 1..MBUF_QUIET_POLLS {
            let (o, qq, e) = mbuf_step(over, q, false);
            assert_eq!((o, e), (true, None), "poll {n}");
            (over, q) = (o, qq);
        }
        assert_eq!(mbuf_step(over, q, true), (true, 0, None));
        assert_eq!(mbuf_step(over, q, false), (false, 0, Some(false)));
        assert_eq!(mbuf_step(false, 0, false), (false, 0, None));
    }

    #[test]
    fn thermal_rises_at_once_and_falls_after_three_polls() {
        use Thermal::*;
        assert_eq!(Thermal::from_raw(2), Some(Heavy));
        assert_eq!(
            Thermal::from_raw(20),
            None,
            "an iOS-style value is unknown, never heavy"
        );
        let mut h = ThermalHyst::default();
        // The first reading sets the level; nominal is not a change.
        assert_eq!(thermal_step(&mut h, Some(Nominal)), None);
        assert_eq!(h.shown, Some(Nominal));
        assert!(!h.heavy());
        // Negative controls: an unreadable reading and the same level change nothing.
        assert_eq!(thermal_step(&mut h, None), None);
        assert_eq!(thermal_step(&mut h, Some(Nominal)), None);
        // A rise shows at once, and again for a higher one.
        assert_eq!(
            thermal_step(&mut h, Some(Heavy)),
            Some((Some(Nominal), Heavy))
        );
        assert!(h.heavy());
        assert_eq!(
            thermal_step(&mut h, Some(Trapping)),
            Some((Some(Heavy), Trapping))
        );
        // A fall needs 3 polls in a row below; a reading back at the level starts the count over.
        assert_eq!(thermal_step(&mut h, Some(Moderate)), None);
        assert_eq!(thermal_step(&mut h, Some(Nominal)), None);
        assert_eq!(
            thermal_step(&mut h, Some(Trapping)),
            None,
            "back up: the fall is off"
        );
        assert_eq!(thermal_step(&mut h, Some(Nominal)), None);
        assert_eq!(thermal_step(&mut h, Some(Heavy)), None);
        assert!(h.heavy(), "still trapping until the third poll below");
        // The third poll below: to the highest level of the run (heavy), not the last one.
        assert_eq!(
            thermal_step(&mut h, Some(Nominal)),
            Some((Some(Trapping), Heavy))
        );
        assert!(h.heavy());
        for _ in 1..THERMAL_DOWN_POLLS {
            assert_eq!(thermal_step(&mut h, Some(Nominal)), None);
        }
        assert_eq!(
            thermal_step(&mut h, Some(Nominal)),
            Some((Some(Heavy), Nominal))
        );
        assert!(!h.heavy());
        // A box that starts hot: the first reading is a change.
        let mut h = ThermalHyst::default();
        assert_eq!(thermal_step(&mut h, Some(Moderate)), Some((None, Moderate)));
        assert!(!h.heavy(), "moderate is not heavy");
    }

    fn je(pid: i32, regions: u64) -> bold_sys::JetsamEntry {
        bold_sys::JetsamEntry {
            pid,
            name: [0; 33],
            fds: 0,
            pages: 0,
            regions,
            compressed_pages: 0,
            iokit_pages: 0,
        }
    }

    /// The zone map at 90 % on a 16 GB box (capacity 6 GB): the leaker's map entries are chosen only when the largest
    /// zone is VM.map.entries, only above the floor, only in the tier's scope.
    #[test]
    fn the_zone_map_victim_is_the_top_map_entry_holder_and_only_for_that_zone() {
        assert!(zone_attributable(b"VM.map.entries"));
        // The name the macOS 27 snapshot really carries (the test Mac): the dotted name alone made a live 90 % log only.
        assert!(zone_attributable(b"VM map entries"));
        assert!(!zone_attributable(b"VM map entries.ro"));
        assert!(!zone_attributable(b"vm map entries"));
        // Negative controls: zones no per-process count covers.
        for z in [
            &b"VM.map.entries.ro"[..],
            b"vm.objects",
            b"ipc.ports",
            b"knote.zone",
            b"kalloc.type3.64",
            b"data.kalloc.1024",
            b"",
        ] {
            assert!(!zone_attributable(z), "{}", String::from_utf8_lossy(z));
        }
        assert_eq!(map_entry_min(70_000_000), 7_000_000);
        assert_eq!(map_entry_min(2_000_000), MAP_ENTRY_MIN);
        // The leaker (pid 20) holds 70 M entries, a normal process 50 k, pid 30 is out of scope, pid 99 is not in the
        // table (it left), and launchd's entry (pid 1) is never a row the tier may choose.
        let t = table(&[row(10, 1, 0), row(20, 1, 0), row(30, 1, 0), row(1, 0, 0)]);
        let i30 = t.find(30).unwrap();
        let ok = |i: usize| i != i30 && t.in_tier_scope(i, 0, None);
        let snap = [
            je(10, 50_000),
            je(20, 70_000_000),
            je(30, 90_000_000),
            je(99, 80_000_000),
            je(1, 3_000),
        ];
        let (top, total) = map_entry_top(snap.iter().copied(), &t, ok);
        assert_eq!(total, 240_053_000, "every entry counts in the total");
        assert_eq!(top.items()[0], (70_000_000, t.find(20).unwrap()));
        assert_eq!(
            top.items().len(),
            2,
            "10 and 20; not 30 (scope), 99 (gone), 1 (pid 1)"
        );
        let floor = map_entry_min(total);
        assert_eq!(
            first_unprotected(&top, floor, |_| false),
            Some((70_000_000, t.find(20).unwrap()))
        );
        // Negative controls: the leaker protected (only the 50 k process is left, under the floor); every holder
        // under the floor; not root and no test tree (nothing allowed).
        assert_eq!(
            first_unprotected(&top, floor, |i| i == t.find(20).unwrap()),
            None
        );
        let calm = [je(10, 50_000), je(20, 60_000)];
        let (top, total) = map_entry_top(calm.iter().copied(), &t, |i| t.in_tier_scope(i, 0, None));
        assert_eq!(
            first_unprotected(&top, map_entry_min(total), |_| false),
            None
        );
        let (top, _) = map_entry_top(snap.iter().copied(), &t, |i| t.in_tier_scope(i, 501, None));
        assert!(
            top.items().is_empty(),
            "a non-root lifeboat chooses nothing"
        );
    }

    #[test]
    fn the_zone_keys_log_at_80_and_act_at_90() {
        let gb = 1u64 << 30;
        let r = Raw {
            zone: Some((5 * gb + gb / 2, 6 * gb)),
            ..Raw::default()
        };
        let v = values(&r);
        assert_eq!(v[Key::ZoneMapWarn.idx()], Some((5 * gb + gb / 2, 6 * gb)));
        assert_eq!(v[Key::ZoneMap.idx()], v[Key::ZoneMapWarn.idx()]);
        let p = pct(5 * gb + gb / 2, 6 * gb);
        assert_eq!(p, Some(91));
        assert_eq!(edge(false, p, Key::ZoneMapWarn.enter_pct()), Some(true));
        assert_eq!(edge(false, p, Key::ZoneMap.enter_pct()), Some(true));
        // Negative controls: 85 % enters only the warn key; an unknown or 0 limit is no reading.
        assert_eq!(edge(false, Some(85), Key::ZoneMap.enter_pct()), None);
        assert_eq!(
            edge(false, Some(85), Key::ZoneMapWarn.enter_pct()),
            Some(true)
        );
        assert_eq!(
            values(&Raw::default())[Key::ZoneMap.idx()],
            None,
            "not root"
        );
        let r0 = Raw {
            zone: Some((5, 0)),
            ..Raw::default()
        };
        assert_eq!(values(&r0)[Key::ZoneMap.idx()], None);
        assert!(Key::ZoneMapWarn.action() == "log only");
    }

    #[test]
    fn values_pair_each_reading_with_its_limit() {
        let r = Raw {
            procs: Some(900),
            maxproc: Some(1000),
            vnodes: Some(263_168),
            free_vnodes: Some(188_588),
            maxvnodes: Some(263_168),
            wired_pages: Some(1000),
            pagesize: Some(16_384),
            mem_bytes: Some(16_384_000),
            mbuf_drops: Some(7),
            maxfiles: Some(0),
            files: Some(5),
            ..Raw::default()
        };
        let v = values(&r);
        assert_eq!(v[Key::Procs.idx()], Some((900, 1000)));
        assert_eq!(
            v[Key::Vnodes.idx()],
            Some((74_580, 263_168)),
            "vnodes in use, not the count that sits at the max"
        );
        assert_eq!(v[Key::Wired.idx()], Some((16_384_000, 16_384_000)));
        assert_eq!(v[Key::MbufDenied.idx()], Some((7, 0)));
        assert_eq!(v[Key::Files.idx()], None, "a 0 limit is unknown");
        assert_eq!(v[Key::Threads.idx()], None, "missing");
    }

    #[test]
    fn top_keeps_the_four_largest_in_order() {
        let mut t = Top::default();
        for (c, i) in [(5, 0), (9, 1), (1, 2), (7, 3), (8, 4), (2, 5)] {
            t.offer(c, i);
        }
        assert_eq!(t.items(), &[(9, 1), (8, 4), (7, 3), (5, 0)]);
    }

    /// A fork bomb: group 300 with 200 members (its leader gone), a build in group 400 with 70, a group with one
    /// protected member, and our own group.
    fn bomb() -> Table {
        let mut rows = vec![];
        let mut add = |pid: i32, pg: i32| {
            let mut r = row(pid, 1, 0);
            r.pgid = pg;
            rows.push(r);
        };
        for k in 0..200 {
            add(1000 + k, 300);
        }
        for k in 0..70 {
            add(2000 + k, 400);
        }
        for k in 0..250 {
            add(3000 + k, 500);
        }
        for k in 0..260 {
            add(4000 + k, 600);
        }
        table(&rows)
    }

    #[test]
    fn the_fork_bomb_is_the_largest_group_by_count_never_ours_or_a_protected_one() {
        let t = bomb();
        let mut m = PgCount::with_capacity(t.capacity());
        let all = |_: usize| true;
        let top = groups_by_count(&t, &mut m, 600, 100, all);
        let pgs: Vec<_> = top.items().iter().map(|e| (e.0, e.1)).collect();
        assert_eq!(
            pgs,
            [(250, 500), (200, 300)],
            "600 is our group; 400 is under the floor"
        );
        // 500 holds a protected member (say sshd): the next one, 300, is chosen.
        let pick = first_unprotected(&top, 100, |pg| pg == 500);
        assert_eq!(pick, Some((200, 300)));
        // Negative controls: nothing over the floor, every candidate protected, a member out of the tier's scope.
        assert!(groups_by_count(&t, &mut m, 600, 1000, all)
            .items()
            .is_empty());
        assert_eq!(first_unprotected(&top, 100, |_| true), None);
        let i3000 = t.find(3000).unwrap();
        let top = groups_by_count(&t, &mut m, 600, 100, |i| i != i3000);
        assert_eq!(
            top.items(),
            &[(200, 300)],
            "one member out of scope rules out its group"
        );
        // A zombie does not count, and pid 1 in a group rules it out.
        let mut t2 = bomb();
        for p in t2.procs.iter_mut().filter(|p| p.pgid == 500).take(100) {
            p.stat = 5;
        }
        let top = groups_by_count(&t2, &mut m, 600, 100, all);
        assert_eq!(top.items()[0], (200, 300));
        let mut one = row(1, 0, 0);
        one.pgid = 300;
        let mut rows: Vec<Proc> = bomb().procs.clone();
        rows.push(one);
        let t3 = table(&rows);
        let top = groups_by_count(&t3, &mut m, 600, 100, all);
        assert!(top.items().iter().all(|e| e.1 != 300), "pid 1 is a member");
        // pgid 0 and 1 are never candidates.
        let mut rows = vec![];
        for k in 0..200 {
            let mut r = row(5000 + k, 1, 0);
            r.pgid = if k % 2 == 0 { 0 } else { 1 };
            rows.push(r);
        }
        assert!(groups_by_count(&table(&rows), &mut m, 9, 10, all)
            .items()
            .is_empty());
    }

    /// The test Mac 2026-12-13, the run that wrote `procs enter` and then nothing for 110 s: maxproc 4000, ~150 system
    /// processes (root and others, each its own group, launchd's group holding a few), and two perl fork loops
    /// (`nobody`, `daemon`), each `setpgrp` with its leader alive and ~1,950 children that sleep 5 s and exit. Rows
    /// in the table: 3,947.
    fn m6() -> Table {
        let mut rows = vec![];
        for k in 0..150 {
            let mut r = row(100 + k, 1, 0);
            r.uid = if k % 3 == 0 { 0 } else { 501 };
            if k < 10 {
                r.pgid = 100; // a group of 10 under one daemon
            }
            rows.push(r);
        }
        let mut launchd = row(1, 0, 0);
        launchd.uid = 0;
        rows.push(launchd);
        for (pg, uid, n) in [(20_000, u32::MAX - 1, 1_899), (40_000, 1, 1_895)] {
            let mut lead = row(pg, 1, 0);
            lead.uid = uid;
            rows.push(lead);
            for k in 0..n {
                let mut r = row(pg + 1 + k, pg, 0);
                (r.pgid, r.uid) = (pg, uid);
                rows.push(r);
            }
        }
        let mut t = Table::with_capacity(crate::table::capacity_for(Some(4000)));
        for r in &rows {
            assert!(t.push(*r));
        }
        t.build_index();
        t
    }

    /// The world the protect check sees after the table was read: `exited` members of each perl group are gone
    /// (no path, no start time); `alive_unnamed` live members' paths cannot be read; system rows run from
    /// `/usr/libexec/`, pid 105 is sshd (in no candidate group).
    fn m6_world(p: &Proc, exited: i32, alive_unnamed: i32, buf: &mut [u8]) -> Member {
        let perl = p.pgid >= 20_000;
        let off = p.pid - p.pgid;
        // Exited, then alive but unnamed: both have no path.
        let path: &[u8] = if perl && (1..=exited + alive_unnamed).contains(&off) {
            b""
        } else if perl {
            b"/usr/bin/perl"
        } else if p.pid == 105 {
            b"/usr/sbin/sshd"
        } else {
            b"/usr/libexec/somed"
        };
        let gone = perl && (1..=exited).contains(&off);
        buf[..path.len()].copy_from_slice(path);
        member(p.pid, p.start_us, 7, &buf[..path.len()], || {
            (!gone).then_some(p.start_us)
        })
    }

    #[test]
    fn a_churning_fork_bomb_is_chosen_though_members_exit_between_the_table_and_the_path_read() {
        let t = m6();
        assert_eq!(t.procs.len(), 3947);
        let mut m = PgCount::with_capacity(t.capacity());
        let min = group_min(4000);
        let top = groups_by_count(&t, &mut m, 999, min, |i| t.in_tier_scope(i, 0, None));
        // Both perl groups are candidates: uids nobody and daemon are in scope (root lifeboat), and the
        // open-addressing count separates 150 + 2 groups in 8,192+ slots.
        assert_eq!(top.items(), &[(1_900, 20_000), (1_896, 40_000)]);
        assert_eq!(m.find(100).map(|e| e.1), Some(10));
        let mut buf = [0u8; 64];
        let pick = |exited: i32, unnamed: i32, buf: &mut [u8]| {
            first_unprotected(&top, min, |pg| {
                let pg = i32::try_from(pg).unwrap();
                group_check(&t, pg, |p| m6_world(p, exited, unnamed, buf))
                    .protector
                    .is_some()
            })
        };
        // The cause: 25 children of each group exited after the table read. Before the fix an unreadable path
        // protected (`protect::last_resort` with an empty path), so every candidate was refused, silently.
        let old = first_unprotected(&top, min, |pg| {
            let pg = i32::try_from(pg).unwrap();
            t.procs.iter().filter(|p| p.pgid == pg).any(|p| {
                let gone = (1..=25).contains(&(p.pid - pg));
                let path: &[u8] = if gone { b"" } else { b"/usr/bin/perl" };
                crate::protect::last_resort(p.pid, 7, path).is_some()
            })
        });
        assert_eq!(old, None, "the m6 failure, reproduced with the old check");
        assert_eq!(pick(25, 0, &mut buf), Some((1_900, 20_000)));
        let g = group_check(&t, 20_000, |p| m6_world(p, 25, 0, &mut buf));
        assert_eq!((g.protector, g.gone), (None, 25));
        // Negative controls: no member gone also picks it (the passing runs); a LIVE member whose path cannot be
        // read still protects its group (the next group is chosen), and so does one in both.
        assert_eq!(pick(0, 0, &mut buf), Some((1_900, 20_000)));
        let g = group_check(&t, 20_000, |p| m6_world(p, 25, 1, &mut buf));
        assert_eq!(g.protector, Some((20_026, "no executable path")));
        let one = |pg: i32, p: &Proc, buf: &mut [u8]| {
            if p.pgid == pg {
                m6_world(p, 25, 1, buf)
            } else {
                m6_world(p, 25, 0, buf)
            }
        };
        let pick2 = first_unprotected(&top, min, |pg| {
            let pg = i32::try_from(pg).unwrap();
            group_check(&t, pg, |p| one(20_000, p, &mut buf))
                .protector
                .is_some()
        });
        assert_eq!(pick2, Some((1_896, 40_000)));
        assert_eq!(pick(25, 1, &mut buf), None);
    }

    #[test]
    fn each_table_key_has_its_own_gap_and_no_key_starves_behind_the_others() {
        let (threads, files) = (
            acting_slot(Key::Threads).unwrap(),
            acting_slot(Key::Files).unwrap(),
        );
        assert_eq!(acting_slot(Key::Vnodes), None, "a log-only key has no gap");
        // The test Mac, 2026-12-14: threads and files over in the same poll. Threads acts; files does not wait for it.
        let mut g = TableGate::default();
        assert_eq!(g.check(threads, 1_000), Ok(()));
        g.note(threads, 1_000);
        assert_eq!(g.check(files, 1_000), Ok(()), "files acts in the same poll");
        g.note(files, 1_000);
        assert_eq!(g.check(threads, 3_000), Err(8_000));
        assert_eq!(g.check(threads, 11_000), Ok(()), "its own 10 s, no more");
        // Polls every 2 s for 5 minutes, each over key acting whenever the gate allows (`Sensors::poll`'s loop).
        // procs and threads are stuck over from the start (a respawned fork bomb); files goes over at 31 s.
        let run = |files_from: u64, zone_from: u64| {
            let mut g = TableGate::default();
            let (mut first, mut last) = ([None; ACTING.len()], [None; ACTING.len()]);
            for t in (0..300_000u64).step_by(2_000) {
                let over = [true, true, t >= files_from, t >= zone_from];
                for (slot, on) in over.into_iter().enumerate() {
                    if !on {
                        continue;
                    }
                    if g.check(slot, t).is_ok() {
                        g.note(slot, t);
                        first[slot] = first[slot].or(Some(t));
                        // Each at its own pace: every 10 s, never sooner, and never held longer by the others.
                        assert!(
                            last[slot].is_none_or(|l| t == l + TABLE_GAP_MS),
                            "{slot} at {t}"
                        );
                        last[slot] = Some(t);
                    }
                }
            }
            first
        };
        assert_eq!(
            run(31_000, u64::MAX)[files],
            Some(32_000),
            "files acts at its first poll over, behind two stuck keys"
        );
        // Every key stuck.
        assert_eq!(run(0, 0), [Some(0); 4]);
    }

    #[test]
    fn a_recent_victim_is_passed_over_across_polls_by_both_tiers() {
        let mut r = Recent::default();
        // threads sends SIGKILL to pid 700 at 1 s; procs kills group 300 at 1 s (`p` rows start at 1000 + pid).
        r.note(RecentVictim {
            pid: 700,
            start_us: 1_700,
            pgid: None,
            by: "threads",
            at_ms: 1_000,
            stuck: false,
        });
        r.note(RecentVictim {
            pid: 300,
            start_us: 1_300,
            pgid: Some(300),
            by: "procs",
            at_ms: 1_000,
            stuck: false,
        });
        // The next poll: 700 is still exiting, so files passes over it to its next holder.
        assert_eq!(
            r.covers(700, 1_700, 700, 3_000).map(|v| v.by),
            Some("threads")
        );
        assert_eq!(
            r.covers(700, 9_999, 700, 3_000),
            None,
            "the pid reused: another process"
        );
        assert_eq!(
            r.covers(301, 1_301, 300, 3_000).map(|v| v.by),
            Some("procs")
        );
        assert_eq!(r.group(300, 3_000).map(|v| v.pid), Some(300));
        assert_eq!(
            r.covers(700, 1_700, 700, 11_000),
            None,
            "gone after RECENT_MS"
        );
        // The memory tier on those polls: the recent victims are not its candidates; the rest are untouched.
        let mut rows = [row(700, 1, 0), row(301, 1, 0), row(800, 1, 0)];
        rows[1].pgid = 300;
        for p in &mut rows {
            p.lr_ok = true;
        }
        let ok = |now| {
            let mut t = table(&rows);
            r.exclude(&mut t, now);
            t.procs.iter().map(|p| p.lr_ok).collect::<Vec<bool>>()
        };
        assert_eq!(ok(3_000), [false, false, true]);
        assert_eq!(ok(11_000), [true, true, true]);
        // And the reverse: the memory tier's victim is a recent victim for every key.
        r.note(RecentVictim {
            pid: 800,
            start_us: 1_800,
            pgid: None,
            by: "memory",
            at_ms: 11_000,
            stuck: false,
        });
        assert_eq!(
            r.covers(800, 1_800, 800, 13_000).map(|v| v.by),
            Some("memory")
        );
    }

    #[test]
    fn a_victim_whose_sigkill_failed_is_passed_over_for_60_s() {
        let (pid, start, at) = (700, 1_700, 1_000);
        let covered = |r: &Recent, ms| r.covers(pid, start, pid, at + ms).is_some();
        // The memory tier's kill: a failed SIGKILL (EPERM) holds for 60 s, for both tiers.
        let mut r = Recent::default();
        r.note_one((pid, start), KillOutcome::Failed(1), "memory", at);
        assert!(covered(&r, STUCK_MS - 1) && !covered(&r, STUCK_MS));
        assert!(r.stuck(pid, start, pid, at + STUCK_MS - 1));
        // A table key's kill. Its own gap is 10 s, so an entry of 10 s would let it take the same holder for ever.
        let mut s = Sensors::new(16);
        let mut r = Recent::default();
        s.acted(&mut r, Key::Threads, (pid, start), None, Did::Failed, at);
        assert!(covered(&r, STUCK_MS - 1) && r.stuck(pid, start, pid, at + STUCK_MS - 1));
        // Negative controls: a SIGKILL that was sent holds for 10 s and never for the uid-scoped rules (it may be
        // exiting); no signal sent holds nothing; a refused procs group stays a candidate.
        let mut r = Recent::default();
        r.note_one((pid, start), KillOutcome::Killed, "memory", at);
        assert!(covered(&r, RECENT_MS - 1) && !covered(&r, RECENT_MS));
        assert!(!r.stuck(pid, start, pid, at + 1));
        let mut r = Recent::default();
        r.note_one((pid, start), KillOutcome::Mismatch, "memory", at);
        s.acted(&mut r, Key::Procs, (pid, start), Some(pid), Did::Failed, at);
        assert_eq!(r, Recent::default());
    }

    #[test]
    fn a_skip_line_is_written_once_a_minute_per_key_and_again_after_the_key_leaves() {
        let mut last = None;
        assert!(skip_due(&mut last, 5_000), "the first poll over");
        assert!(!skip_due(&mut last, 15_000) && !skip_due(&mut last, 64_999));
        assert!(skip_due(&mut last, 65_000), "a minute later");
        // The key left (the poll clears it) and came back 10 s later: written at once.
        last = None;
        assert!(skip_due(&mut last, 75_000));
    }

    #[test]
    fn a_member_is_gone_only_when_its_path_and_its_start_time_are_both_gone() {
        let me = 7;
        let free = member(900, 5, me, b"/usr/bin/perl", || unreachable!());
        assert_eq!(free, Member::Free);
        assert_eq!(member(900, 5, me, b"", || None), Member::Gone);
        assert_eq!(
            member(900, 5, me, b"", || Some(6)),
            Member::Gone,
            "pid reused"
        );
        // Negative controls: the same process alive with no path protects; a protected name protects whatever the
        // clock says; pid 1 and the lifeboat itself protect with no path read.
        assert_eq!(
            member(900, 5, me, b"", || Some(5)),
            Member::Protected("no executable path")
        );
        assert_eq!(
            member(900, 5, me, b"/usr/sbin/sshd", || None),
            Member::Protected("a protected name")
        );
        assert!(matches!(
            member(1, 5, me, b"", || None),
            Member::Protected(_)
        ));
        assert!(matches!(
            member(me, 5, me, b"", || None),
            Member::Protected(_)
        ));
    }

    #[test]
    fn the_largest_groups_for_a_skip_line_name_our_group_and_scope() {
        let t = m6();
        let mut m = PgCount::with_capacity(t.capacity());
        let i = t.find(20_005).unwrap();
        let _ = groups_by_count(&t, &mut m, 40_000, 400, |k| k != i);
        let mut b: Buf<256> = Buf::default();
        write_largest_groups(&mut b, &m, 40_000, 3);
        assert_eq!(
            b.as_str(),
            " pgid 20000 (1900, not all in scope), pgid 40000 (1896, our own group), pgid 100 (10)"
        );
        let mut e = PgCount::with_capacity(4);
        let _ = groups_by_count(&Table::new(), &mut e, 1, 1, |_| true);
        b.clear();
        write_largest_groups(&mut b, &e, 1, 3);
        assert_eq!(b.as_str(), " none");
    }

    #[test]
    fn the_floors_of_a_group_and_of_a_holder() {
        assert_eq!(group_min(4000), 400);
        assert_eq!(group_min(100), GROUP_MIN_PROCS);
        assert_eq!(thread_min(81_920), 1638);
        assert_eq!(fd_min(10_000), FD_MIN);
    }

    /// A fake group: its members, whether any is protected, and every signal sent.
    struct FakeGroup {
        listed: Option<Scan>,
        gone: bool,
        sent: Vec<(i32, i32)>,
        /// (signal, errno): that signal fails (after it is recorded as sent).
        fail_sig: Option<(i32, i32)>,
    }

    impl GroupOs for FakeGroup {
        fn signal(&mut self, pid: i32, sig: i32) -> Result<(), i32> {
            if self.gone {
                return Err(ESRCH);
            }
            self.sent.push((pid, sig));
            match self.fail_sig {
                Some((s, e)) if s == sig => Err(e),
                _ => Ok(()),
            }
        }
        fn sleep_ms(&mut self, _: u64) {}
        fn scan(&mut self, _: i32) -> Option<Scan> {
            self.listed
        }
    }

    fn fake(listed: usize, protected: usize) -> FakeGroup {
        FakeGroup {
            listed: Some(Scan { listed, protected }),
            gone: false,
            sent: vec![],
            fail_sig: None,
        }
    }

    #[test]
    fn a_group_refused_after_the_stop_starts_the_gap_and_one_before_it_does_not() {
        assert_eq!(
            group_did(&group_count_kill(&mut fake(3510, 0), 300, 999)),
            Did::Signalled
        );
        // After the SIGSTOP: a protected member, a failed listing. Failed: the gap starts, not in `Recent`.
        assert_eq!(
            group_did(&group_count_kill(&mut fake(3510, 1), 300, 999)),
            Did::Failed
        );
        let mut f = fake(0, 0);
        f.listed = None;
        assert_eq!(group_did(&group_count_kill(&mut f, 300, 999)), Did::Failed);
        // Before any signal: our own group, or the group gone at the first SIGSTOP. Nothing spent.
        assert_eq!(
            group_did(&group_count_kill(&mut fake(3510, 0), 999, 999)),
            Did::Nothing
        );
        let mut f = fake(3510, 0);
        f.gone = true;
        assert_eq!(group_did(&group_count_kill(&mut f, 300, 999)), Did::Nothing);
    }

    #[test]
    fn the_group_kill_stops_lists_then_kills_and_resumes_a_refused_group() {
        let mut f = fake(3510, 0);
        let o = group_count_kill(&mut f, 300, 999);
        assert_eq!((o.refused, o.listed, o.killed), (None, 3510, true));
        assert_eq!(
            f.sent,
            [
                (-300, kill::SIGSTOP),
                (-300, kill::SIGSTOP),
                (-300, kill::SIGKILL)
            ]
        );
        // A protected member found while stopped: SIGCONT, no SIGKILL.
        let mut f = fake(3510, 1);
        let o = group_count_kill(&mut f, 300, 999);
        assert_eq!(o.refused, Some("a member is protected"));
        assert_eq!(f.sent.last(), Some(&(-300, kill::SIGCONT)));
        assert!(!f.sent.contains(&(-300, kill::SIGKILL)));
        // A listing that fails: resumed too.
        let mut f = fake(0, 0);
        f.listed = None;
        assert!(group_count_kill(&mut f, 300, 999).refused.is_some());
        assert_eq!(f.sent.last(), Some(&(-300, kill::SIGCONT)));
        // Review round 3, Astra #7: SIGKILL fails after the stop. The group is resumed (SIGCONT), and its line is a
        // failed kill with no kill record, not a `kill`.
        let mut f = fake(3510, 0);
        f.fail_sig = Some((kill::SIGKILL, 1));
        let o = group_count_kill(&mut f, 300, 999);
        assert!(!o.killed && o.refused.is_none());
        assert_eq!(
            f.sent.last(),
            Some(&(-300, kill::SIGCONT)),
            "resumed: {:?}",
            f.sent
        );
        let mut reason: Buf<256> = Buf::default();
        let (ev, action, kept) = group_kill_line(&o, &mut reason);
        assert_eq!((ev, action, kept), ("kill-failed", "kill-failed", false));
        assert!(reason.as_str().contains("errno 1") && reason.as_str().contains("SIGCONT"));
        // Negative control: a SIGKILL that works is a `kill` line with its record kept.
        let mut f = fake(3510, 0);
        let o = group_count_kill(&mut f, 300, 999);
        let mut reason: Buf<256> = Buf::default();
        assert_eq!(
            group_kill_line(&o, &mut reason),
            ("kill", "kill-group", true)
        );
        assert!(!f.sent.contains(&(-300, kill::SIGCONT)));
        // Negative controls: our own group, pgid 0 or 1, a group that is gone: nothing is sent.
        for (pg, own) in [(300, 300), (1, 999), (0, 999)] {
            let mut f = fake(10, 0);
            assert!(group_count_kill(&mut f, pg, own).refused.is_some());
            assert!(f.sent.is_empty(), "{pg}");
        }
        let mut f = fake(10, 0);
        f.gone = true;
        assert_eq!(
            group_count_kill(&mut f, 300, 999).refused,
            Some("the group is gone")
        );
        assert!(f.sent.is_empty());
    }

    #[test]
    fn the_snapshot_and_a_resource_tail_are_json() {
        use bold_proto::json;
        let mut s = Snapshot::default();
        s.r[Key::Procs.idx()] = Reading {
            known: true,
            value: 3600,
            limit: 4000,
            over: true,
        };
        s.r[Key::MbufDenied.idx()] = Reading {
            known: true,
            value: 1983,
            limit: 0,
            over: false,
        };
        s.top_uid = Some(501);
        let mut b: Buf<2048> = Buf::default();
        s.write_json(&mut b);
        let j = json::parse(b.as_str()).unwrap();
        assert!(
            j.get("thermal").is_some() && j.field("thermal").is_none(),
            "no token: null"
        );
        s.thermal = Some(ThermalSnap {
            raw: Some(2),
            shown: Some(Thermal::Heavy),
        });
        b.clear();
        s.write_json(&mut b);
        let th = json::parse(b.as_str()).unwrap();
        let th = th.field("thermal").unwrap();
        assert_eq!(th.num_of("raw"), Some(2.0));
        assert_eq!(th.str_of("level").as_deref(), Some("heavy"));
        assert_eq!(th.field("heavy").and_then(|v| v.as_bool()), Some(true));
        let mut name = [0u8; 80];
        name[..14].copy_from_slice(b"VM.map.entries");
        s.zone = Some(bold_sys::ZoneMap {
            size: 5 << 30,
            capacity: 6 << 30,
            largest_size: 4 << 30,
            largest_name: name,
        });
        s.r[Key::ZoneMap.idx()] = Reading {
            known: true,
            value: 5 << 30,
            limit: 6 << 30,
            over: false,
        };
        b.clear();
        s.write_json(&mut b);
        let j = json::parse(b.as_str()).unwrap();
        let z = j.field("zone_map").unwrap();
        assert_eq!(z.num_of("pct"), Some(83.0));
        assert_eq!(z.str_of("largest").as_deref(), Some("VM.map.entries"));
        assert_eq!(z.num_of("largest_bytes"), Some((4u64 << 30) as f64));
        assert!(j.get("zone_map_warn").is_some() && j.field("zone_map_warn").is_none());
        let p = j.field("procs").unwrap();
        assert_eq!(p.num_of("pct"), Some(90.0));
        assert_eq!(p.field("over").and_then(|v| v.as_bool()), Some(true));
        assert!(
            j.get("threads").is_some() && j.field("threads").is_none(),
            "unknown is null"
        );
        assert!(j.field("mbuf_denied").unwrap().field("pct").is_none());
        s.r[Key::ProcsUid.idx()] = s.r[Key::Procs.idx()];
        for (uid, raw, want) in [
            (Some(501), Some(2), [r#""uid":501}"#, r#"{"raw":2,"#]),
            (None, None, [r#""uid":null}"#, r#"{"raw":null,"#]),
        ] {
            s.top_uid = uid;
            s.thermal = Some(ThermalSnap { raw, shown: None });
            b.clear();
            s.write_json(&mut b);
            assert!(
                want.iter().all(|w| b.as_str().contains(w)),
                "{}",
                b.as_str()
            );
        }
        let mut t: Buf<512> = Buf::default();
        tail_for(
            &mut t,
            Key::Files,
            950,
            1000,
            Some(true),
            "kill the \"top\"",
        );
        let line = format!("{{\"a\":1{}}}", t.as_str());
        let j = json::parse(&line).unwrap();
        assert_eq!(j.str_of("key").as_deref(), Some("files"));
        assert_eq!(j.num_of("pct"), Some(95.0));
        t.clear();
        tail_for(&mut t, Key::Files, 950, 0, None, "x");
        assert!(t.as_str().contains(r#""limit":0,"pct":null,"edge""#));
        assert_eq!(j.str_of("edge").as_deref(), Some("enter"));
        assert_eq!(j.str_of("action").as_deref(), Some("kill the \"top\""));
    }

    /// The real sysctls on this Mac, tolerant of names that do not exist: the test prints which exist (run with
    /// --nocapture to see them). A thread count of this process's own table row is always readable.
    #[test]
    fn the_real_sysctls_that_exist_here() {
        let names = [
            c"kern.maxproc",
            c"kern.maxprocperuid",
            c"kern.num_tasks",
            c"kern.num_threads",
            c"kern.num_taskthreads",
            c"kern.num_files",
            c"kern.maxfiles",
            c"kern.maxfilesperproc",
            c"kern.num_vnodes",
            c"kern.free_vnodes",
            c"kern.maxvnodes",
            c"vm.compressor.segment.total",
            c"vm.compressor.segment.limit",
            c"vm.compressor.pages_compressed",
            c"vm.compressor.pages_compressed_limit",
            c"vm.page_wired_count",
            c"kern.ipc.nmbclusters",
            c"kern.thermal_pressure_level",
            c"machdep.xcpm.cpu_thermal_level",
        ];
        let mut have = 0;
        for n in names {
            let v = bold_sys::sysctl_int_c(n);
            if v.is_some() {
                have += 1;
            }
            bold_proto::quiet::err(format_args!("sysctl {n:?}: {v:?}"));
        }
        assert!(have >= 10, "most of the table sysctls exist on macOS");
        assert!(bold_sys::sysctl_int_c(c"kern.maxproc").unwrap() > 100);
        assert!(bold_sys::mbuf_denied().is_some());
        // The per-poll cost of the thread pass: one PROC_PIDTASKINFO per process of the real table (as non-root
        // only this uid's processes answer). Negative control: no process reads 0 threads.
        let rows = bold_sys::proc_table().unwrap();
        let start = std::time::Instant::now();
        let (mut read, mut sum) = (0u64, 0u64);
        for r in &rows {
            if let Some(n) = bold_sys::thread_count(r.pid) {
                assert!(n >= 1, "pid {} reads 0 threads", r.pid);
                (read, sum) = (read + 1, sum + u64::from(n));
            }
        }
        let ms = start.elapsed().as_millis();
        bold_proto::quiet::err(format_args!(
            "thread pass: {} processes, {read} readable, {sum} threads, {ms} ms",
            rows.len()
        ));
        assert!(read >= 1 && sum >= read);
        assert!(bold_sys::thread_count(std::process::id() as i32).unwrap() >= 1);
    }
}
