//! What the daemon reads from the kernel at each poll: the memory and disk signals (`World::sample_sys`), the process
//! table with each row's protection and policy marks (`World::fill_table`), and the old reaper's file. The buffers are
//! made once. The `BOLD_TEST_LIFEBOAT_*` overrides (`TestEnv`) are here too.
//!
//! Test overrides (documented in docs/history/lifeboat-design-and-experiments.md, section 10), honoured only when the lifeboat does not run as
//! root, or its executable is not under `/Library/BoldOS/`, or the rules file sets `"test": true`:
//! - `BOLD_TEST_LIFEBOAT_AVAIL_FILE`: a file holding the percent available, read instead of the sysctl;
//! - `BOLD_TEST_LIFEBOAT_LEVEL_FILE`: the kernel pressure level (1, 2, 4);
//! - `BOLD_TEST_LIFEBOAT_FREE_MB_FILE`: the free MB on the data volume;
//! - `BOLD_TEST_LIFEBOAT_ONLY_TREE_OF`: a pid; only it and its descendants are in scope (this one only narrows,
//!   and it narrows the last-resort tier too);
//! - `BOLD_TEST_LIFEBOAT_SWAP_USED_MB_FILE`: swap used, in MB;
//! - `BOLD_TEST_LIFEBOAT_LAST_RESORT_MIN_MB`: the last-resort footprint floor, in MB (a value, not a file).
//!
//! The last-resort tier (any uid) chooses only inside `ONLY_TREE_OF` when it is set, and never when the lifeboat
//! does not run as root and it is not set: a test (or a dev run) can never last-resort a process it did not start.

use crate::decide::{self, Ballast, Sys};
use crate::hints::{self, Policy};
use crate::kill;
use crate::rules::{self, Rules};
use crate::table::{capacity_for, Proc, Table};
use bold_lifeboat_contract::strict;
use std::path::{Path, PathBuf};

/// Swap-ins per second that count as thrashing (16 KB pages: about 24 MB/s; the old reaper's number).
const THRASH_SWAPINS_PER_S: u64 = 1500;
/// The old reaper's contract file is fresh when its `ts` is younger than this (the supervisor's rule).
const OLD_REAPER_FRESH_MS: u64 = 180_000;

#[derive(Clone, Debug, Default)]
pub struct TestEnv {
    pub avail_file: Option<PathBuf>,
    pub level_file: Option<PathBuf>,
    pub free_file: Option<PathBuf>,
    pub only_tree_of: Option<i32>,
    pub swap_file: Option<PathBuf>,
    pub last_resort_min_mb: Option<u64>,
    /// A file of pids that read as using one whole core, whatever they really use (the CPU ladder's tests).
    pub spin_file: Option<PathBuf>,
}

impl TestEnv {
    pub fn from_env() -> TestEnv {
        let path = |k: &str| std::env::var_os(k).map(PathBuf::from);
        TestEnv {
            avail_file: path("BOLD_TEST_LIFEBOAT_AVAIL_FILE"),
            level_file: path("BOLD_TEST_LIFEBOAT_LEVEL_FILE"),
            free_file: path("BOLD_TEST_LIFEBOAT_FREE_MB_FILE"),
            only_tree_of: std::env::var("BOLD_TEST_LIFEBOAT_ONLY_TREE_OF")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            swap_file: path("BOLD_TEST_LIFEBOAT_SWAP_USED_MB_FILE"),
            last_resort_min_mb: std::env::var("BOLD_TEST_LIFEBOAT_LAST_RESORT_MIN_MB")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            spin_file: path("BOLD_TEST_LIFEBOAT_SPIN_FILE"),
        }
    }
    pub fn any(&self) -> bool {
        self.avail_file.is_some()
            || self.level_file.is_some()
            || self.free_file.is_some()
            || self.only_tree_of.is_some()
            || self.swap_file.is_some()
            || self.last_resort_min_mb.is_some()
            || self.spin_file.is_some()
    }
}

/// Are the test overrides honoured? Not for root running the pkg's binary, unless the rules say `test`; and never
/// when the lifeboat cannot read its own executable path (it cannot tell whether it is the pkg's binary: fail
/// closed, 2026-12-12 review).
pub fn tests_allowed(euid: u32, exe: &[u8], rules: &Rules) -> bool {
    if exe.is_empty() {
        return false;
    }
    euid != 0 || !exe.starts_with(bold_proto::paths::INSTALL_PREFIX.as_bytes()) || rules.test
}

/// The ballast as the disk rule sees it. `null` in the rules: no ballast on this box. Spent only when its
/// directory exists and the file is gone or empty; a missing directory is unknown (never spent).
pub fn ballast_state(path: Option<&str>) -> Ballast {
    let Some(p) = path else {
        return Ballast::None;
    };
    let p = Path::new(p);
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.len() > 0 => Ballast::Present,
        Ok(_) => Ballast::Spent,
        Err(_) => match p.parent().map(std::fs::symlink_metadata) {
            Some(Ok(d)) if d.is_dir() => Ballast::Spent,
            _ => Ballast::Unknown,
        },
    }
}

fn read_num(p: &Path) -> Option<u64> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// What a poll reads of every process, also of a uid out of scope (root reads every uid, but the normal tier acts only
/// on the uids in scope). One `bold_sys::usage` call per process gives both.
#[derive(Clone, Copy, Debug, Default)]
pub struct Every {
    /// The CPU (`World::all_cpu`, `Proc::out_cpu`): a window poll, for the swarm rule.
    pub cpu: bool,
    /// The footprint (`Proc::lr_fp`): a reading poll, for the last-resort order (`crate::growth`).
    pub fp: bool,
}

/// What stays between polls besides the tables.
pub struct World {
    kinfo: Vec<u8>,
    path: [u8; bold_sys::PATH_MAX],
    kill_path: [u8; bold_sys::PATH_MAX],
    /// Table capacity, from `kern.maxproc` at start.
    pub cap: usize,
    pub self_pid: i32,
    pub own_pgid: i32,
    pub hz: u64,
    mem_bytes: u64,
    ncpu: u32,
    last_thrash: Option<i64>,
    last_swapins: Option<i64>,
    last_swapouts: Option<i64>,
    last_ms: u64,
    old_reaper_mtime: Option<strict::Stamp>,
    old_reaper_ts: u64,
    old_reaper_dry: bool,
    /// The rules' `protect` list, for the last-resort tier (`protect::last_resort_listed`): a copy, set at start and
    /// at each rules load (`set_protect`), so the kill path can borrow it with the buffers.
    lr_protect: Vec<rules::Matcher>,
    /// The role uids (`roles.json`, `protect::is_role`), copied with `lr_protect` for the kill path's protect check.
    roles: Vec<u32>,
    /// Ms the last `sample_sys` spent in statvfs and the ballast stat (the `stall` line's `disk stat`).
    pub disk_stat_ms: u64,
    /// The CPU ticks (own plus reaped children) of every process this poll could read, any uid, summed: read by
    /// `fill_table` only on a window poll (`Every::cpu`), for the swarm rule's host busy share. None otherwise.
    pub all_cpu: Option<u64>,
    /// `TestEnv::spin_file`, read by `sample_sys`.
    test_spin: Vec<i32>,
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

impl World {
    pub fn new() -> World {
        let cap = capacity_for(bold_sys::sysctl_int_c(c"kern.maxproc"));
        World {
            kinfo: vec![0; cap.saturating_mul(bold_sys::KINFO_PROC_SIZE)],
            path: [0; bold_sys::PATH_MAX],
            kill_path: [0; bold_sys::PATH_MAX],
            cap,
            self_pid: i32::try_from(std::process::id()).unwrap_or(0),
            own_pgid: bold_sys::own_pgid(),
            hz: bold_sys::timebase_hz().unwrap_or(24_000_000),
            mem_bytes: bold_sys::sysctl_int_c(c"hw.memsize")
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
            ncpu: std::thread::available_parallelism()
                .map_or(1, |n| u32::try_from(n.get()).unwrap_or(1)),
            last_thrash: None,
            last_swapins: None,
            last_swapouts: None,
            last_ms: 0,
            old_reaper_mtime: None,
            old_reaper_ts: 0,
            old_reaper_dry: true,
            lr_protect: Vec::new(),
            roles: Vec::new(),
            disk_stat_ms: 0,
            all_cpu: None,
            test_spin: Vec::new(),
        }
    }

    /// The kernel's memory and disk signals.
    pub fn sample_sys(&mut self, now_ms: u64, rules: &Rules, test: Option<&TestEnv>) -> Sys {
        let overridden = test
            .and_then(|t| t.avail_file.as_deref())
            .and_then(read_num);
        let mem = bold_sys::mem_avail();
        let level = test
            .and_then(|t| t.level_file.as_deref())
            .and_then(read_num)
            .map_or_else(bold_sys::vm_pressure_level, |v| {
                i32::try_from(v).unwrap_or(1)
            });
        let (gate, emergency) = decide::avails(overridden, mem, level, self.mem_bytes);
        let (total, avail_swap) = bold_sys::swap_usage().unwrap_or((0, 0));
        let used = test
            .and_then(|t| t.swap_file.as_deref())
            .and_then(read_num)
            .map_or(total.saturating_sub(avail_swap), |mb| {
                mb.saturating_mul(1 << 20)
            });
        let int = |n: &std::ffi::CStr| bold_sys::sysctl_int_c(n);
        let files = bold_lifeboat_contract::swap::Files::read(int, total);
        // statvfs can wait on a wedged volume: it stays here (it is not a write), and its time is kept.
        let t_disk = std::time::Instant::now();
        let vm_free = bold_sys::free_bytes(bold_lifeboat_contract::swap::VM_VOLUME)
            .or_else(|| bold_sys::free_bytes(c"/"))
            .unwrap_or(u64::MAX);
        let headroom = bold_lifeboat_contract::swap::headroom(avail_swap, &files, vm_free);
        let thrash_n = int(c"vm.compressor.swapper.wakeups.thrashing_detected");
        let swapins = int(c"vm.compressor.swapper.swapins_total");
        let swapouts = int(c"vm.compressor.swapper.swapouts_total");
        let dt = now_ms.saturating_sub(self.last_ms);
        // Counts since the last poll (None: the counter is unreadable, or this is the first poll). Logged only.
        let since = |a: Option<i64>, b: Option<i64>| match (a, b) {
            (Some(a), Some(b)) if self.last_ms > 0 => u64::try_from(a.saturating_sub(b)).ok(),
            _ => None,
        };
        let (swapin_delta, swapout_delta) = (
            since(swapins, self.last_swapins),
            since(swapouts, self.last_swapouts),
        );
        let mut thrash = matches!((thrash_n, self.last_thrash), (Some(a), Some(b)) if a > b);
        if let (Some(a), Some(b)) = (swapins, self.last_swapins) {
            if dt > 0 && self.last_ms > 0 {
                let per_s = u64::try_from(a.saturating_sub(b))
                    .unwrap_or(0)
                    .saturating_mul(1000)
                    .checked_div(dt)
                    .unwrap_or(0);
                thrash |= per_s >= THRASH_SWAPINS_PER_S;
            }
        }
        (self.last_thrash, self.last_swapins, self.last_ms) = (thrash_n, swapins, now_ms);
        self.last_swapouts = swapouts;
        let free_override = test.and_then(|t| t.free_file.as_deref()).and_then(read_num);
        let vm_free_mb = free_override.unwrap_or(if vm_free == u64::MAX {
            u64::MAX
        } else {
            vm_free >> 20
        });
        let free_mb = free_override
            .or_else(|| {
                bold_sys::free_bytes(c"/System/Volumes/Data")
                    .or_else(|| bold_sys::free_bytes(c"/"))
                    .map(|b| b >> 20)
            })
            .unwrap_or(u64::MAX);
        let ballast = ballast_state(rules.ballast.as_deref());
        self.test_spin = test
            .and_then(|t| t.spin_file.as_deref())
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map_or_else(Vec::new, |s| {
                s.split_whitespace()
                    .filter_map(|p| p.parse().ok())
                    .collect()
            });
        self.disk_stat_ms = u64::try_from(t_disk.elapsed().as_millis()).unwrap_or(u64::MAX);
        Sys {
            avail_pct: emergency,
            gate_avail_pct: gate,
            level_pct: mem.level,
            vm_avail_pct: mem.vm,
            kernel_level: level,
            swap_headroom: headroom,
            swap_used: used,
            vm_free_mb,
            // The daemon sets this from its own record of the reserve (`plan` has none).
            reserve_released: false,
            thrash,
            swapin_delta,
            swapout_delta,
            free_mb,
            ballast,
            load1: bold_sys::load1(),
            ncpu: self.ncpu,
            mem_bytes: self.mem_bytes,
        }
    }

    /// `kern.proc.all` into `t`, with usage, path and protection for every row in scope. Returns false when the
    /// process list could not be read whole (the sysctl failed, or more processes than the table holds): blind.
    /// `pol`: the owner's policy; its protect entries add to the protection of its uid's rows, and its `cpu_ok` and
    /// `io_ok` lists mark them. `every`: what is also read of a row out of scope.
    pub fn fill_table(
        &mut self,
        t: &mut Table,
        rules: &Rules,
        roles: &[u32],
        pol: Option<&Policy>,
        only_tree_of: Option<i32>,
        every: Every,
    ) -> bool {
        t.clear();
        let mut cpu_sum = 0u64;
        let Some(n) = bold_sys::proc_table_into(&mut self.kinfo) else {
            t.full = true;
            t.build_index();
            return false;
        };
        let recs = self.kinfo.get(..n).unwrap_or(&[]);
        for k in bold_sys::kinfo_records(recs) {
            let mut p = Proc {
                pid: k.pid,
                ppid: k.ppid,
                pgid: k.pgid,
                uid: k.uid,
                start_us: k.start_us,
                stat: k.stat,
                ..Proc::default()
            };
            p.scoped = k.uid != 0 && rules.uids.contains(&k.uid);
            if p.scoped {
                if let Some(u) = bold_sys::usage(k.pid) {
                    (p.fp, p.cpu, p.written) = (u.footprint, u.cpu_ticks, u.disk_written);
                    (p.own_cpu, p.read) = (u.own_cpu_ticks, u.disk_read);
                }
                p.lr_fp = if every.fp { p.fp } else { 0 };
                if self.test_spin.contains(&k.pid) {
                    // As many ticks as the clock has: one core, window after window.
                    p.own_cpu = self.last_ms.saturating_mul(self.hz / 1000);
                }
                let len = bold_sys::exe_path_into(k.pid, &mut self.path).unwrap_or(0);
                let path = self.path.get(..len).unwrap_or(&[]);
                let hard = crate::protect::hard(k.pid, k.uid, self.self_pid, path, roles).is_some();
                let mut listed = rules.protect.iter().any(|m| m.hit(path));
                if let Some(pol) = pol.filter(|pol| pol.uid == k.uid) {
                    listed |= pol.protects(k.pid, k.start_us, path);
                    if !listed {
                        policy_marks(&mut p, pol, hard, self.self_pid, path, roles);
                        p.cpu_ok = pol.cpu_ok_hits(k.pid, k.start_us, path);
                        p.io_ok = pol.io_ok_hits(k.pid, k.start_us, path);
                    }
                }
                p.protected = hard || listed;
                p.shell = hard
                    && !listed
                    && crate::protect::shell_only(k.pid, k.uid, self.self_pid, path, roles);
                p.disposable = !p.protected && rules.disposable.iter().any(|m| m.hit(path));
                cpu_sum = cpu_sum.saturating_add(p.cpu);
            } else if (every.cpu || every.fp) && k.stat != 5 {
                let (ticks, fp) =
                    bold_sys::usage(k.pid).map_or((0, 0), |u| (u.cpu_ticks, u.footprint));
                p.lr_fp = if every.fp { fp } else { 0 };
                if every.cpu {
                    cpu_sum = cpu_sum.saturating_add(ticks);
                    // launchd is not a unit: it reaps every orphan, and that CPU was not used now.
                    if k.pid > 1 {
                        p.out_cpu = ticks;
                    }
                }
            }
            if crate::guests::is_vz_comm(k.comm_bytes()) && k.uid != 0 && k.stat != 5 {
                let len = bold_sys::exe_path_into(k.pid, &mut self.path).unwrap_or(0);
                if crate::guests::is_vz_exe(self.path.get(..len).unwrap_or(&[])) {
                    p.guest = true;
                    if !p.scoped {
                        if let Some(u) = bold_sys::usage(k.pid) {
                            (p.fp, p.cpu, p.written) = (u.footprint, u.cpu_ticks, u.disk_written);
                        }
                    }
                }
            }
            if !t.push(p) {
                break;
            }
        }
        t.build_index();
        self.all_cpu = every.cpu.then_some(cpu_sum);
        if let Some(root) = only_tree_of {
            for i in 0..t.procs.len() {
                let keep = t.in_tree_of(i, root);
                if let Some(p) = t.procs.get_mut(i) {
                    p.scoped &= keep;
                }
            }
        }
        !t.full
    }

    /// The last-resort tier's view of every row in its scope (`Table::in_tier_scope`): its own footprint and whether
    /// the tier may choose it. Run only on a poll where the trigger holds (two reads per process: footprint and path).
    pub fn fill_last_resort(&mut self, t: &mut Table, only_tree_of: Option<i32>, euid: u32) {
        for i in 0..t.procs.len() {
            let Some(p) = t.get(i).copied() else { break };
            let (mut fp, mut ok) = (0u64, false);
            if t.in_tier_scope(i, euid, only_tree_of) {
                fp = bold_sys::usage(p.pid).map_or(0, |u| u.footprint);
                if fp > 0 {
                    let len = bold_sys::exe_path_into(p.pid, &mut self.path).unwrap_or(0);
                    let path = self.path.get(..len).unwrap_or(&[]);
                    ok = crate::protect::last_resort_listed(
                        p.pid,
                        self.self_pid,
                        path,
                        &self.lr_protect,
                    )
                    .is_none();
                }
            }
            if let Some(q) = t.procs.get_mut(i) {
                (q.lr_fp, q.lr_ok) = (fp, ok);
            }
        }
    }

    /// The kill path's view of the system, with the buffers allocated at start.
    pub fn os(&mut self) -> kill::RealOs<'_> {
        kill::RealOs {
            kinfo: &mut self.kinfo,
            path: &mut self.kill_path,
            self_pid: self.self_pid,
            protect: &self.lr_protect,
            roles: &self.roles,
        }
    }

    /// Copy the rules' `protect` list for the last-resort tier. Allocates only when the list changed (a rules load).
    pub fn set_protect(&mut self, r: &Rules, roles: &[u32]) {
        if self.lr_protect != r.protect {
            self.lr_protect = r.protect.clone();
        }
        if self.roles != roles {
            self.roles = roles.to_vec();
        }
    }

    /// The executable path of `pid` into the path buffer (for a log line).
    pub fn path_of(&mut self, pid: i32) -> &[u8] {
        let n = bold_sys::exe_path_into(pid, &mut self.path).unwrap_or(0);
        self.path.get(..n).unwrap_or(&[])
    }

    /// Is the old reaper acting? Its contract file is re-read only when its mtime changes. Fresh = `ts` within
    /// 3 minutes; `dry: true` means it does not kill (then the lifeboat may act).
    pub fn old_reaper_acting(&mut self, rules: &Rules) -> bool {
        let Some(p) = rules.old_reaper_state.as_deref() else {
            return false;
        };
        let p = Path::new(p);
        let m = strict::stamp_of(p);
        if m != self.old_reaper_mtime {
            self.old_reaper_mtime = m;
            self.old_reaper_ts = 0;
            self.old_reaper_dry = true;
            if let Some(v) = read_small(p).and_then(|t| bold_proto::json::parse(&t).ok()) {
                let ts = v.num_of("ts").unwrap_or(0.0);
                let ms = if ts < 1e12 { ts * 1000.0 } else { ts };
                self.old_reaper_ts = if ms.is_finite() && ms > 0.0 {
                    ms as u64
                } else {
                    0
                };
                self.old_reaper_dry = v.field("dry").and_then(|d| d.as_bool()) == Some(true);
            }
        }
        let age = crate::log::wall_ms().saturating_sub(self.old_reaper_ts);
        self.old_reaper_ts > 0 && age <= OLD_REAPER_FRESH_MS && !self.old_reaper_dry
    }
}

/// Set a row's policy fields (`Proc::hint_tier`, `hint_pid`, `shell_unit`, `boundary`) from the owner's policy. `hard`: the
/// compiled-in list protects it. A hard-protected row gets nothing, except a `/bin/` shell that leads its own group
/// and that a pid line with `"unit": "group"` names (`docs/history/lifeboat-design-and-experiments.md`, "The policy file").
pub fn policy_marks(
    p: &mut Proc,
    pol: &Policy,
    hard: bool,
    self_pid: i32,
    path: &[u8],
    roles: &[u32],
) {
    let line = pol.pid_line(p.pid, p.start_us);
    let shell_unit = hard
        && p.pid == p.pgid
        && crate::protect::shell_only(p.pid, p.uid, self_pid, path, roles)
        && line
            .and_then(|l| pol.pids.get(l))
            .is_some_and(|l| l.unit == hints::Unit::Group);
    if hard && !shell_unit {
        return;
    }
    let idx = |i: usize| u16::try_from(i.saturating_add(1)).unwrap_or(0);
    match line.and_then(|l| pol.pids.get(l).map(|x| (l, x.tier))) {
        Some((l, tier)) => {
            p.hint_pid = idx(l);
            p.hint_tier = idx(tier);
        }
        None => {
            p.hint_tier = pol.tier_of(path).map_or(0, idx);
        }
    }
    p.shell_unit = shell_unit;
    p.boundary = p.tier(pol).is_some_and(|t| t.boundary);
}

/// A hint file (any owner: it can only stop the lifeboat from acting, never widen what it kills), opened
/// without following a link, at most 1 MiB.
fn read_small(p: &Path) -> Option<String> {
    use std::io::Read;
    let (f, _) = bold_lifeboat_contract::checked::checked_open(p, Default::default()).ok()?;
    let mut s = String::new();
    f.take(1 << 20).read_to_string(&mut s).ok()?;
    Some(s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lifeboat-d-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_overrides_are_off_for_root_running_the_pkg_binary_unless_the_rules_say_test() {
        let mut r = Rules::default();
        let pkg = b"/Library/BoldOS/releases/0.1.17/bin/bold-lifeboat";
        assert!(!tests_allowed(0, pkg, &r));
        assert!(tests_allowed(501, pkg, &r), "not root");
        assert!(
            tests_allowed(0, b"/tmp/x/target/debug/bold-lifeboat", &r),
            "not the pkg path"
        );
        r.test = true;
        assert!(tests_allowed(0, pkg, &r));
        // An unreadable own path fails closed, for root and for anyone (negative control above: readable passes).
        assert!(!tests_allowed(0, b"", &r));
        assert!(!tests_allowed(501, b"", &Rules::default()));
    }

    #[test]
    fn the_policy_marks_only_unprotected_rows_and_a_named_group_leading_shell() {
        let pol = hints::parse(
            r#"{"v":1,"tiers":[
              {"name":"emu","rank":1,"level":"act","match":{"basename":"qemu"},"unit":"process"},
              {"name":"zsh","rank":1,"level":"act","match":{"basename":"zsh"},"unit":"group"},
              {"name":"session","rank":9,"level":"critical","unit":"group"}],
              "pids":[{"pid":300,"start_s":1797000000,"tier":"session","name":"session:a"},
                      {"pid":301,"start_s":1797000000,"tier":"session","unit":"process","name":"session:b"}]}"#,
            501,
        )
        .unwrap();
        let me = 4242;
        let row = |pid: i32, pgid: i32| Proc {
            pid,
            ppid: 1,
            pgid,
            uid: 501,
            start_us: 1_797_000_000_500_000,
            stat: 2,
            scoped: true,
            ..Proc::default()
        };
        let mark = |mut p: Proc, path: &[u8]| {
            let hard = crate::protect::hard(p.pid, p.uid, me, path, &[]).is_some();
            policy_marks(&mut p, &pol, hard, me, path, &[]);
            (p.hint_tier, p.hint_pid, p.shell_unit)
        };
        // A matcher names an ordinary process.
        assert_eq!(mark(row(200, 200), b"/opt/x/qemu"), (1, 0, false));
        // A pid line names a /bin/ shell that leads its group, with unit group: it becomes a group unit.
        assert_eq!(mark(row(300, 300), b"/bin/zsh"), (3, 1, true));
        // Negative controls: a matcher on a shell never passes the wall; a shell the pid line names with the wrong
        // start, one that does not lead its group, and one named with unit process get nothing; nor does any other
        // hard-protected path a pid line names.
        assert_eq!(mark(row(250, 250), b"/bin/zsh"), (0, 0, false), "a matcher");
        let mut late = row(300, 300);
        late.start_us = 1_797_000_100_000_000;
        assert_eq!(mark(late, b"/bin/zsh"), (0, 0, false), "wrong start");
        assert_eq!(
            mark(row(300, 299), b"/bin/zsh"),
            (0, 0, false),
            "not the leader"
        );
        assert_eq!(
            mark(row(301, 301), b"/bin/zsh"),
            (0, 0, false),
            "unit process"
        );
        assert_eq!(mark(row(300, 300), b"/usr/bin/python3"), (0, 0, false));
        // The same pid line on an unprotected process names it (as a process or a group, whatever it runs).
        assert_eq!(mark(row(301, 301), b"/opt/x/node"), (3, 2, false));
    }

    #[test]
    fn the_ballast_is_spent_only_when_its_directory_exists_without_the_file() {
        let d = scratch("ballast");
        let f = d.join("supervisor.ballast");
        let fs = f.to_str().unwrap();
        assert_eq!(
            ballast_state(Some(fs)),
            Ballast::Spent,
            "the dir is there, the file is gone"
        );
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(ballast_state(Some(fs)), Ballast::Present);
        std::fs::write(&f, b"").unwrap();
        assert_eq!(
            ballast_state(Some(fs)),
            Ballast::Spent,
            "an empty file is spent"
        );
        // Negative control: a path whose directory does not exist is unknown, never spent.
        let gone = d.join("no-such-dir/supervisor.ballast");
        assert_eq!(ballast_state(gone.to_str()), Ballast::Unknown);
        assert!(!Ballast::Unknown.spent());
        assert_eq!(ballast_state(None), Ballast::None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_busy_process_out_of_scope_has_a_unit_cpu_at_a_window() {
        use crate::demote;
        // No uid is in scope: this test process is any other user's process to the lifeboat.
        let r = Rules::default();
        assert!(r.uids.is_empty());
        let mut w = World::new();
        let me = w.self_pid;
        let ms = 100;
        let clock = crate::table::Clock {
            now_ms: 2 * ms,
            prev_ms: ms,
            window: true,
            window_need: 1,
            hz: w.hz,
            write_min: 1,
        };
        let swarm_in = demote::SwarmIn {
            window_ms: ms,
            hz: w.hz,
            ncpu: 8,
            load1: 1.0,
            all_cpu: None,
        };
        let step_in = demote::StepIn {
            window_ms: Some(ms),
            hz: w.hz,
            now_us: 0,
            free_mb: 0,
            loaded: false,
            thermal_heavy: false,
            host_busy: false,
            host_overloaded: false,
        };
        let mut sw = demote::Swarm::default();
        let mut window = |w: &mut World, prev: &Table| {
            let mut t = Table::new();
            let every = Every {
                cpu: true,
                fp: true,
            };
            assert!(w.fill_table(&mut t, &r, &[], None, None, every));
            crate::table::derive(&mut t, prev, &clock);
            demote::step(&mut t, prev, &step_in, &r, None, &mut |_| 0);
            sw.step(&mut t, &swarm_in, &r, None);
            t
        };
        let first = window(&mut w, &Table::new());
        let ticks = || bold_sys::usage(me).unwrap().cpu_ticks;
        let until = ticks() + w.hz / 20;
        while ticks() < until {
            std::hint::spin_loop();
        }
        let t = window(&mut w, &first);
        let row = t.get(t.find(me).unwrap()).unwrap();
        // 50 ms or more of CPU over a 100 ms window.
        assert!(row.lad.unit_milli >= 400, "{}", row.lad.unit_milli);
        // Only this comparison sees it: the row is still out of scope, with no per-poll rate and no hold.
        assert!(!row.scoped && row.cpu_milli == 0 && !row.lad.swarm_on);
        assert!(row.lr_fp > 0, "and its footprint is read");
    }
}
