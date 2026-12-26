//! The "what slowed the Mac" log (`<state>/overload.jsonl`, docs/history/lifeboat-design-and-experiments.md, "The overload log").
//!
//! While the Mac is fine this does nothing: no file write, no process read. The test is a few comparisons on numbers
//! the poll read already (`overloaded`), plus one sysctl the daemon reads for it (`vm.compressor_bytes_used`).
//! Each poll also copies a few of those numbers into the run-up ring (`RUNUP` readings, one per `RUNUP_STEP_MS`), a
//! fixed array in the recorder: the open line carries it, so the log shows the two minutes before the overload.
//!
//! A window opens when the Mac is overloaded: the 1-minute load over the core count, compressed memory over a
//! quarter of RAM, the kernel's memory pressure at warn or worse, or the lifeboat's own level at act or critical.
//! It closes after `CALM_MS` with none of them. One JSON line at the open, one each `SAMPLE_MS` while it lasts, one
//! at the close: the readings, the peaks since the open, and the top processes by memory and by CPU (any uid), each
//! with its program name only (the last part of the executable path: never a path, never an argument), its uid class
//! and its amount.
//!
//! The process numbers come from the poll's table (the rows in scope have them already); a row out of scope gets one
//! `proc_pid_rusage`, only on a poll that writes a line (at most one a minute, plus the edges). CPU is the process's
//! own CPU between two such reads, so the open line waits one poll after the first overloaded poll (the first read).
//! The daemon calls this after the poll acted (signals, demotions): it never delays a kill or a demotion. The line
//! goes to the writer thread like every other line (`Log::overload`): the poll thread does no file I/O.

use crate::buf::{Buf, LINE};
use crate::decide::{Level, Sys};
use crate::table::{Proc, Table};
use std::fmt::Write as _;

/// The file, in the lifeboat's state folder (root:wheel 0644, like `lifeboat.jsonl`).
pub const FILE: &str = bold_lifeboat_contract::log::OVERLOAD;
/// Rotated to `overload.jsonl.1` above this size (one old file kept).
pub const CAP: u64 = 5 << 20;
/// At most one line this often while a window lasts (the edges excepted).
pub const SAMPLE_MS: u64 = 60_000;
/// A window closes after this long with no overload.
pub const CALM_MS: u64 = 30_000;
/// A first read for a window that did not open (the next poll was fine) is not repeated sooner than this.
pub const ARM_GAP_MS: u64 = 10_000;
/// Processes listed by memory and by CPU.
pub const TOP: usize = 5;
/// A name is cut to this many bytes.
pub const NAME_MAX: usize = 64;
/// The run-up ring: this many readings, at most one per `RUNUP_STEP_MS`. The lifeboat polls every `poll_ms` (10 s by
/// default) at rest and every `watch_poll_ms` (2 s) while a level is up; the step keeps the span near 2 minutes at
/// both rates (12 x 10 s). A slower `poll_ms` makes the span longer, never shorter than 12 polls.
pub const RUNUP: usize = 12;
pub const RUNUP_STEP_MS: u64 = 10_000;
/// The columns of one run-up row in the open line (`runup_cols`), oldest row first.
pub const RUNUP_COLS: &str = "[\"ago_s\",\"kernel_level\",\"avail_pct\",\"compressed_mb\",\"swap_used_mb\",\"swapin_delta\",\"swapout_delta\",\"load1\"]";

/// What makes the Mac overloaded now, as a bit set (`why_text`). 0: fine. Pure.
pub fn overloaded(s: &Sys, compressed: Option<u64>, level: Level) -> u8 {
    let mut why = 0u8;
    if s.load1 > f64::from(s.ncpu.max(1)) {
        why |= 1;
    }
    if compressed.is_some_and(|c| s.mem_bytes > 0 && c > s.mem_bytes >> 2) {
        why |= 2;
    }
    if s.kernel_level >= 2 {
        why |= 4;
    }
    if level != Level::Normal {
        why |= 8;
    }
    why
}

fn why_text<const N: usize>(b: &mut Buf<N>, why: u8) {
    let names = [
        (1, "load"),
        (2, "compressed"),
        (4, "kernel-pressure"),
        (8, "lifeboat-level"),
    ];
    let mut first = true;
    for (bit, name) in names {
        if why & bit != 0 {
            if !first {
                b.push(b",");
            }
            b.push(name.as_bytes());
            first = false;
        }
    }
}

/// The uid class of a process: `boldos` (a role uid), `owner` (a uid in the rules' scope), `system` (below 500),
/// `other`.
pub fn class(uid: u32, roles: &[u32], owners: &[u32]) -> &'static str {
    if roles.contains(&uid) {
        "boldos"
    } else if owners.contains(&uid) {
        "owner"
    } else if uid < 500 {
        "system"
    } else {
        "other"
    }
}

/// The program name in an executable path: its last part. Never the folders, never an argument.
pub fn name_of(path: &[u8]) -> &[u8] {
    let last = path.rsplit(|c| *c == b'/').next().unwrap_or(&[]);
    last.get(..last.len().min(NAME_MAX)).unwrap_or(&[])
}

/// What the recorder reads beyond the table (a trait, so a test can stand in for the kernel).
pub trait Probe {
    /// Own footprint (bytes) and own CPU (Mach ticks) of a process the table did not read.
    fn usage(&mut self, pid: i32) -> Option<(u64, u64)>;
    /// The executable path into `buf`; its length (0: unknown).
    fn path(&mut self, pid: i32, buf: &mut [u8]) -> usize;
}

/// The kernel.
pub struct RealProbe;

impl Probe for RealProbe {
    fn usage(&mut self, pid: i32) -> Option<(u64, u64)> {
        bold_sys::usage(pid).map(|u| (u.footprint, u.own_cpu_ticks))
    }
    fn path(&mut self, pid: i32, buf: &mut [u8]) -> usize {
        bold_sys::exe_path_into(pid, buf).unwrap_or(0)
    }
}

/// What the daemon passes each poll.
pub struct Ctx<'a> {
    /// Monotonic ms, and wall ms.
    pub now: u64,
    pub wall_ms: u64,
    pub sys: &'a Sys,
    /// `vm.compressor_bytes_used` (None: unreadable).
    pub compressed: Option<u64>,
    pub level: Level,
    /// Mach ticks per second.
    pub hz: u64,
    pub roles: &'a [u32],
    pub owners: &'a [u32],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Row {
    pid: i32,
    uid: u32,
    fp: u64,
    cpu_milli: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Peak {
    load1: f64,
    compressed: u64,
    avail_pct: u32,
    kernel_level: i32,
    free_mb: u64,
    why: u8,
}

impl Peak {
    fn of(c: &Ctx, why: u8) -> Peak {
        Peak {
            load1: c.sys.load1,
            compressed: c.compressed.unwrap_or(0),
            avail_pct: c.sys.avail_pct,
            kernel_level: c.sys.kernel_level,
            free_mb: c.sys.free_mb,
            why,
        }
    }
    fn add(&mut self, c: &Ctx, why: u8) {
        self.load1 = self.load1.max(c.sys.load1);
        self.compressed = self.compressed.max(c.compressed.unwrap_or(0));
        self.avail_pct = self.avail_pct.min(c.sys.avail_pct);
        self.kernel_level = self.kernel_level.max(c.sys.kernel_level);
        self.free_mb = self.free_mb.min(c.sys.free_mb);
        self.why |= why;
    }
}

/// One run-up reading. The swap counts are summed over the polls since the reading before (None: no poll could read
/// the counter).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Snap {
    mono: u64,
    kernel_level: i32,
    avail_pct: u32,
    compressed: Option<u64>,
    swap_used: u64,
    swapins: Option<u64>,
    swapouts: Option<u64>,
    load1: f64,
}

/// A position in the run-up ring.
fn ring_at(i: usize) -> usize {
    i.checked_rem(RUNUP).unwrap_or(0)
}

/// Sum two counts; None only when both are None.
fn add_count(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    }
}

/// The last `RUNUP` readings: a fixed array, filled in place (a poll allocates nothing).
#[derive(Clone, Copy, Debug, Default)]
struct Runup {
    ring: [Snap; RUNUP],
    /// The next slot to write, and how many slots hold a reading.
    head: usize,
    len: usize,
    /// When the last reading was kept (None: never).
    last: Option<u64>,
    /// Swap counts of the polls since the last kept reading.
    swapins: Option<u64>,
    swapouts: Option<u64>,
}

impl Runup {
    fn note(&mut self, c: &Ctx) {
        self.swapins = add_count(self.swapins, c.sys.swapin_delta);
        self.swapouts = add_count(self.swapouts, c.sys.swapout_delta);
        if self
            .last
            .is_some_and(|l| c.now.saturating_sub(l) < RUNUP_STEP_MS)
        {
            return;
        }
        let s = c.sys;
        if let Some(slot) = self.ring.get_mut(self.head) {
            *slot = Snap {
                mono: c.now,
                kernel_level: s.kernel_level,
                avail_pct: s.avail_pct,
                compressed: c.compressed,
                swap_used: s.swap_used,
                swapins: self.swapins.take(),
                swapouts: self.swapouts.take(),
                load1: s.load1,
            };
        }
        self.head = ring_at(self.head.saturating_add(1));
        self.len = self.len.saturating_add(1).min(RUNUP);
        self.last = Some(c.now);
    }

    /// The readings, oldest first.
    fn iter(&self) -> impl Iterator<Item = &Snap> {
        let start = ring_at(self.head.saturating_add(RUNUP).saturating_sub(self.len));
        (0..self.len).filter_map(move |i| self.ring.get(ring_at(start.saturating_add(i))))
    }

    /// `"runup_cols":[...],"runup":[[...],...],`. False when the buffer is full.
    fn write<const N: usize>(&self, b: &mut Buf<N>, now: u64) -> bool {
        let mut ok = write!(b, "\"runup_cols\":{RUNUP_COLS},\"runup\":[").is_ok();
        for (i, r) in self.iter().enumerate() {
            let comp = r
                .compressed
                .map_or(-1, |v| i64::try_from(v >> 20).unwrap_or(i64::MAX));
            ok &= write!(
                b,
                "{}[{},{},{},{comp},{},",
                if i > 0 { "," } else { "" },
                now.saturating_sub(r.mono) / 1000,
                r.kernel_level,
                r.avail_pct,
                r.swap_used >> 20
            )
            .is_ok();
            b.push_opt(r.swapins);
            ok &= b.push(b",");
            b.push_opt(r.swapouts);
            ok &= write!(b, ",{:.2}]", finite(r.load1)).is_ok();
        }
        ok & b.push(b"],")
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Idle,
    /// The first read is taken; the open line comes at the next poll if the Mac is still overloaded.
    Arming {
        since: u64,
        since_wall: u64,
    },
    Open {
        since: u64,
        since_wall: u64,
        last_line: u64,
        calm_since: Option<u64>,
    },
}

/// The window state, the last CPU read, and fixed buffers (allocated at start: a poll allocates nothing).
pub struct Recorder {
    state: State,
    last_arm: Option<u64>,
    peak: Peak,
    /// (pid, start µs, own CPU ticks) of every row at the last read, sorted by pid; when (mono ms, wall µs).
    base: Vec<(i32, u64, u64)>,
    next: Vec<(i32, u64, u64)>,
    base_ms: u64,
    /// A read was taken (the mono clock starts at 0, so `base_ms` cannot say it).
    has_base: bool,
    base_wall_us: u64,
    rows: Vec<Row>,
    /// The biggest process seen in this window (by memory): name, class, bytes.
    worst_name: [u8; NAME_MAX],
    worst_len: usize,
    worst_class: &'static str,
    worst_fp: u64,
    path: Vec<u8>,
    runup: Runup,
    line: Box<Buf<LINE>>,
    /// Process reads taken (tests: none while the Mac is fine).
    pub reads: u64,
}

impl Recorder {
    /// `cap`: the table's capacity.
    /// The buffers are filled once and emptied, so their pages exist before the first overload (a fault then, under
    /// memory pressure, could wait).
    pub fn new(cap: usize) -> Recorder {
        let touched = |v: &mut Vec<(i32, u64, u64)>| {
            v.resize(cap, (1, 1, 1));
            v.clear();
        };
        let mut r = Recorder {
            state: State::Idle,
            last_arm: None,
            peak: Peak {
                load1: 0.0,
                compressed: 0,
                avail_pct: 100,
                kernel_level: 0,
                free_mb: u64::MAX,
                why: 0,
            },
            base: Vec::with_capacity(cap),
            next: Vec::with_capacity(cap),
            base_ms: 0,
            has_base: false,
            base_wall_us: 0,
            rows: Vec::with_capacity(cap),
            worst_name: [0; NAME_MAX],
            worst_len: 0,
            worst_class: "",
            worst_fp: 0,
            path: vec![0; bold_sys::PATH_MAX],
            runup: Runup::default(),
            line: Box::default(),
            reads: 0,
        };
        touched(&mut r.base);
        touched(&mut r.next);
        r.rows.resize(
            cap,
            Row {
                pid: 1,
                uid: 1,
                fp: 1,
                cpu_milli: 1,
            },
        );
        r.rows.clear();
        r
    }

    /// Is a window open now?
    pub fn open(&self) -> bool {
        matches!(self.state, State::Open { .. })
    }

    /// One poll. Returns the line to write, if this poll has one.
    pub fn poll(&mut self, c: &Ctx, t: &Table, probe: &mut impl Probe) -> Option<&[u8]> {
        let why = overloaded(c.sys, c.compressed, c.level);
        self.runup.note(c);
        match self.state {
            State::Idle => {
                let gap_ok = self
                    .last_arm
                    .is_none_or(|a| c.now.saturating_sub(a) >= ARM_GAP_MS);
                if why != 0 && gap_ok {
                    self.last_arm = Some(c.now);
                    self.read(c, t, probe);
                    self.state = State::Arming {
                        since: c.now,
                        since_wall: c.wall_ms,
                    };
                    self.peak = Peak::of(c, why);
                }
                None
            }
            State::Arming { since, since_wall } => {
                if why == 0 {
                    self.state = State::Idle;
                    return None;
                }
                self.peak.add(c, why);
                (self.worst_len, self.worst_fp) = (0, 0);
                self.state = State::Open {
                    since,
                    since_wall,
                    last_line: c.now,
                    calm_since: None,
                };
                self.write_line(c, t, probe, "open", since, since_wall, why)
            }
            State::Open {
                since,
                since_wall,
                last_line,
                calm_since,
            } => {
                let calm_since = if why == 0 {
                    Some(calm_since.unwrap_or(c.now))
                } else {
                    self.peak.add(c, why);
                    None
                };
                let close = calm_since.is_some_and(|s| c.now.saturating_sub(s) >= CALM_MS);
                let sample = c.now.saturating_sub(last_line) >= SAMPLE_MS;
                self.state = if close {
                    State::Idle
                } else {
                    State::Open {
                        since,
                        since_wall,
                        last_line: if sample { c.now } else { last_line },
                        calm_since,
                    }
                };
                if close {
                    self.write_line(c, t, probe, "close", since, since_wall, why)
                } else if sample {
                    self.write_line(c, t, probe, "sample", since, since_wall, why)
                } else {
                    None
                }
            }
        }
    }

    /// Read every row's memory and own CPU into `rows` (CPU since the last read), and the CPU ticks into the next
    /// base. Rows in scope reuse the poll's numbers; the others get one usage read each.
    fn read(&mut self, c: &Ctx, t: &Table, probe: &mut impl Probe) {
        self.reads = self.reads.saturating_add(1);
        self.rows.clear();
        self.next.clear();
        let dt = c.now.saturating_sub(self.base_ms);
        let denom = c.hz.saturating_mul(dt).max(1);
        for p in &t.procs {
            if p.stat == 5 {
                continue;
            }
            let (fp, cpu) = if p.scoped {
                (p.fp, p.own_cpu)
            } else {
                match probe.usage(p.pid) {
                    Some(u) => u,
                    None => continue,
                }
            };
            let before = match self.base.binary_search_by_key(&p.pid, |b| b.0) {
                Ok(i) => self.base.get(i).filter(|b| b.1 == p.start_us).map(|b| b.2),
                Err(_) => None,
            };
            // A process the last read did not see counts from 0 only if it started after that read.
            let used = match before {
                Some(b) => cpu.saturating_sub(b),
                None if self.has_base && p.start_us >= self.base_wall_us => cpu,
                None => 0,
            };
            let cpu_milli = if self.has_base && dt > 0 {
                used.saturating_mul(1_000_000)
                    .checked_div(denom)
                    .unwrap_or(0)
            } else {
                0
            };
            if self.rows.len() < self.rows.capacity() {
                self.rows.push(row_of(p, fp, cpu_milli));
            }
            if self.next.len() < self.next.capacity() {
                self.next.push((p.pid, p.start_us, cpu));
            }
        }
        self.next.sort_unstable_by_key(|b| b.0);
        std::mem::swap(&mut self.base, &mut self.next);
        self.base_ms = c.now;
        self.has_base = true;
        self.base_wall_us = c.wall_ms.saturating_mul(1000);
    }

    #[allow(clippy::too_many_arguments)]
    fn write_line(
        &mut self,
        c: &Ctx,
        t: &Table,
        probe: &mut impl Probe,
        edge: &str,
        since: u64,
        since_wall: u64,
        why: u8,
    ) -> Option<&[u8]> {
        let over_ms = c.now.saturating_sub(self.base_ms);
        self.read(c, t, probe);
        let s = c.sys;
        let mb = |b: u64| b >> 20;
        let dur_ms = c.now.saturating_sub(since);
        let b = &mut *self.line;
        b.clear();
        let mut ok = write!(
            b,
            "{{\"ts\":{},\"mono\":{},\"ev\":\"overload\",\"edge\":\"{edge}\",\"since_ts\":{since_wall},\
             \"minutes\":{}.{},\"why\":\"",
            c.wall_ms,
            c.now,
            dur_ms / 60_000,
            (dur_ms % 60_000) / 6_000
        )
        .is_ok();
        why_text(b, why);
        ok &= write!(
            b,
            "\",\"level\":\"{}\",\"kernel_level\":{},\"load1\":{:.2},\"ncpu\":{},\"avail_pct\":{},\"mem_mb\":{},\
             \"compressed_mb\":{},\"swap_used_mb\":{},\"free_mb\":{},\"cpu_over_s\":{},",
            c.level.name(),
            s.kernel_level,
            finite(s.load1),
            s.ncpu,
            s.avail_pct,
            mb(s.mem_bytes),
            c.compressed.map_or(-1, |v| i64::try_from(mb(v)).unwrap_or(i64::MAX)),
            mb(s.swap_used),
            free(s.free_mb),
            over_ms / 1000
        )
        .is_ok();
        ok &= b.push(b"\"swapin_delta\":");
        b.push_opt(s.swapin_delta);
        ok &= b.push(b",\"swapout_delta\":");
        b.push_opt(s.swapout_delta);
        ok &= b.push(b",");
        if edge == "open" {
            ok &= self.runup.write(b, c.now);
        }
        let p = self.peak;
        ok &= write!(
            b,
            "\"peak\":{{\"load1\":{:.2},\"compressed_mb\":{},\"avail_pct_min\":{},\"kernel_level\":{},\
             \"free_mb_min\":{},\"why\":\"",
            finite(p.load1),
            mb(p.compressed),
            p.avail_pct,
            p.kernel_level,
            free(p.free_mb)
        )
        .is_ok();
        why_text(b, p.why);
        ok &= b.push(b"\"},\"top_mem\":[");
        self.rows
            .sort_unstable_by(|x, y| y.fp.cmp(&x.fp).then(x.pid.cmp(&y.pid)));
        if let Some(r) = self.rows.first().copied() {
            if r.fp > self.worst_fp {
                let n = probe.path(r.pid, &mut self.path);
                let name = if n == 0 && r.pid == 0 {
                    b"kernel_task".as_slice()
                } else {
                    name_of(self.path.get(..n).unwrap_or(&[]))
                };
                let k = name.len().min(NAME_MAX);
                if let (Some(dst), Some(src)) = (self.worst_name.get_mut(..k), name.get(..k)) {
                    dst.copy_from_slice(src);
                }
                self.worst_len = k;
                self.worst_fp = r.fp;
                self.worst_class = class(r.uid, c.roles, c.owners);
            }
        }
        ok &= top(b, &self.rows, probe, &mut self.path, c, |r| {
            ("mb", mb(r.fp))
        });
        ok &= b.push(b"],\"top_cpu\":[");
        self.rows
            .sort_unstable_by(|x, y| y.cpu_milli.cmp(&x.cpu_milli).then(x.pid.cmp(&y.pid)));
        let rows: &[Row] = if over_ms > 0 { &self.rows } else { &[] };
        ok &= top(b, rows, probe, &mut self.path, c, |r| {
            ("cpu_pct", r.cpu_milli / 10)
        });
        ok &= b.push(b"],\"worst\":{\"name\":\"");
        b.push_json_str(self.worst_name.get(..self.worst_len).unwrap_or(&[]));
        ok &= writeln!(
            b,
            "\",\"class\":\"{}\",\"mb\":{}}}}}",
            self.worst_class,
            mb(self.worst_fp)
        )
        .is_ok();
        if !ok || b.len() >= LINE {
            // Too long for one line (names full of escapes): the readings alone, still valid JSON.
            b.clear();
            let _ = writeln!(
                b,
                "{{\"ts\":{},\"mono\":{},\"ev\":\"overload\",\"edge\":\"{edge}\",\"since_ts\":{since_wall},\
                 \"load1\":{:.2},\"cut\":true}}",
                c.wall_ms,
                c.now,
                finite(s.load1)
            );
        }
        Some(b.bytes())
    }
}

fn row_of(p: &Proc, fp: u64, cpu_milli: u64) -> Row {
    Row {
        pid: p.pid,
        uid: p.uid,
        fp,
        cpu_milli,
    }
}

fn finite(x: f64) -> f64 {
    if x.is_finite() {
        x
    } else {
        -1.0
    }
}

/// `u64::MAX` (unreadable) as -1.
fn free(mb: u64) -> i64 {
    if mb == u64::MAX {
        -1
    } else {
        i64::try_from(mb).unwrap_or(i64::MAX)
    }
}

/// The first `TOP` rows with an amount over 0: `{"name":"","class":"","<key>":n}`. False when the buffer is full.
fn top<const N: usize>(
    b: &mut Buf<N>,
    rows: &[Row],
    probe: &mut impl Probe,
    path: &mut [u8],
    c: &Ctx,
    amount: impl Fn(&Row) -> (&'static str, u64),
) -> bool {
    let mut ok = true;
    for (i, r) in rows
        .iter()
        .filter(|r| amount(r).1 > 0)
        .take(TOP)
        .enumerate()
    {
        if i > 0 {
            ok &= b.push(b",");
        }
        let n = probe.path(r.pid, path);
        ok &= b.push(b"{\"name\":\"");
        if n == 0 && r.pid == 0 {
            b.push(b"kernel_task");
        }
        b.push_json_str(name_of(path.get(..n).unwrap_or(&[])));
        let (key, v) = amount(r);
        ok &= write!(
            b,
            "\",\"class\":\"{}\",\"{key}\":{v}}}",
            class(r.uid, c.roles, c.owners)
        )
        .is_ok();
    }
    ok
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::table::tests::{p, table, GB};
    use bold_proto::json;

    fn sys(load1: f64) -> Sys {
        Sys {
            avail_pct: 60,
            gate_avail_pct: 60,
            level_pct: Some(60),
            vm_avail_pct: Some(60),
            kernel_level: 1,
            swap_headroom: true,
            swap_used: 0,
            vm_free_mb: 50_000,
            reserve_released: false,
            thrash: false,
            swapin_delta: None,
            swapout_delta: None,
            free_mb: 50_000,
            ballast: crate::decide::Ballast::None,
            load1,
            ncpu: 8,
            mem_bytes: 16 * GB,
        }
    }

    /// Paths with folders and a fake argument after a space, so a test can see that only the name is kept.
    struct Fake {
        usage_reads: u64,
        /// The CPU ticks every out-of-scope process reports now (24M ticks = one core-second at 24 MHz).
        ticks: u64,
    }

    impl Probe for Fake {
        fn usage(&mut self, _pid: i32) -> Option<(u64, u64)> {
            self.usage_reads += 1;
            Some((3 * GB, self.ticks))
        }
        fn path(&mut self, pid: i32, buf: &mut [u8]) -> usize {
            let s = format!("/Users/someone/Secret Folder/tool-{pid}");
            buf[..s.len()].copy_from_slice(s.as_bytes());
            s.len()
        }
    }

    fn ctx<'a>(now: u64, s: &'a Sys) -> Ctx<'a> {
        Ctx {
            now,
            wall_ms: 1_700_000_000_000 + now,
            sys: s,
            compressed: Some(GB),
            level: Level::Normal,
            hz: 24_000_000,
            roles: &[201],
            owners: &[501, 201],
        }
    }

    fn rows() -> Table {
        let mut sysrow = p(90, 1, 0);
        (sysrow.uid, sysrow.scoped) = (0, false);
        let mut big = p(100, 1, 9 * GB);
        big.own_cpu = 0;
        table(&[sysrow, big, p(101, 1, GB)])
    }

    #[test]
    fn no_line_and_no_process_read_while_the_mac_is_fine() {
        let (s, t) = (sys(2.0), rows());
        let mut r = Recorder::new(64);
        let mut f = Fake {
            usage_reads: 0,
            ticks: 0,
        };
        for i in 0..500u64 {
            assert!(r.poll(&ctx(i * 1000, &s), &t, &mut f).is_none());
        }
        assert_eq!((r.reads, f.usage_reads), (0, 0));
        assert!(!r.open());
    }

    #[test]
    fn the_open_line_carries_the_run_up_one_reading_per_step() {
        let t = rows();
        let mut r = Recorder::new(64);
        let mut f = Fake {
            usage_reads: 0,
            ticks: 0,
        };
        // 30 calm polls 10 s apart (no swap-in counter), then 10 polls 2 s apart (a level is up).
        let mut now = 0;
        for i in 0..30u64 {
            now = 10_000 * (i + 1);
            let mut s = sys(1.0 + i as f64 / 10.0);
            s.swapout_delta = Some(i);
            assert!(r.poll(&ctx(now, &s), &t, &mut f).is_none());
        }
        let mut s = sys(2.0);
        (s.swapin_delta, s.swapout_delta) = (Some(1), Some(1));
        for _ in 0..10 {
            now += 2000;
            assert!(r.poll(&ctx(now, &s), &t, &mut f).is_none());
        }
        assert_eq!(
            (r.reads, f.usage_reads),
            (0, 0),
            "the ring reads no process"
        );
        let mut hot = sys(20.0);
        (hot.swapin_delta, hot.swapout_delta) = (Some(1), Some(1));
        assert!(r.poll(&ctx(now + 2000, &hot), &t, &mut f).is_none());
        let line = r.poll(&ctx(now + 4000, &hot), &t, &mut f).unwrap().to_vec();
        let v = json::parse(std::str::from_utf8(&line).unwrap().trim_end()).unwrap();
        assert_eq!(v.str_of("edge").as_deref(), Some("open"));
        let cols = v.field("runup_cols").and_then(|x| x.as_arr()).unwrap();
        assert_eq!(cols.len(), 8);
        let ru = v.field("runup").and_then(|x| x.as_arr()).unwrap();
        assert_eq!(ru.len(), RUNUP);
        let row = |i: usize| ru[i].as_arr().unwrap();
        let num = |x: &json::Value| x.as_f64();
        // Kept at 210 s .. 300 s (the calm polls), then 310 s and 320 s (each sums five 2 s polls). Now: 324 s.
        assert_eq!(num(&row(0)[0]), Some(114.0), "about two minutes back");
        assert_eq!(num(&row(0)[6]), Some(20.0), "the swap-outs of that poll");
        assert!(matches!(row(0)[5], json::Value::Null), "no swap-in counter");
        assert_eq!(num(&row(0)[7]), Some(3.0));
        assert_eq!(num(&row(RUNUP - 1)[0]), Some(4.0));
        assert_eq!(
            (num(&row(RUNUP - 1)[5]), num(&row(RUNUP - 1)[6])),
            (Some(5.0), Some(5.0)),
            "summed over the 2 s polls"
        );
        // The sample and close lines do not repeat it.
        f.ticks = 1;
        let close = r
            .poll(&ctx(now + 4000 + SAMPLE_MS, &hot), &t, &mut f)
            .unwrap()
            .to_vec();
        assert!(!std::str::from_utf8(&close).unwrap().contains("runup"));
    }

    #[test]
    fn a_window_writes_an_open_and_a_close_line_with_names_only() {
        let (mut hot, calm, t) = (sys(20.0), sys(1.0), rows());
        hot.swapout_delta = Some(5);
        let mut r = Recorder::new(64);
        let mut f = Fake {
            usage_reads: 0,
            ticks: 0,
        };
        // The first overloaded poll only reads; the next writes the open line (2 cores over 1 s for the system row).
        assert!(r.poll(&ctx(1000, &hot), &t, &mut f).is_none());
        f.ticks = 48_000_000;
        let open =
            String::from_utf8(r.poll(&ctx(2000, &hot), &t, &mut f).unwrap().to_vec()).unwrap();
        // Between lines nothing; calm for less than CALM_MS keeps it open.
        assert!(r.poll(&ctx(3000, &hot), &t, &mut f).is_none());
        assert!(r.poll(&ctx(4000, &calm), &t, &mut f).is_none());
        assert!(r.open());
        f.ticks = 96_000_000;
        let close = String::from_utf8(
            r.poll(&ctx(4000 + CALM_MS, &calm), &t, &mut f)
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!r.open());
        for (line, edge) in [(&open, "open"), (&close, "close")] {
            assert!(line.ends_with('\n'));
            let v = json::parse(line.trim_end()).unwrap();
            assert_eq!(v.str_of("edge").as_deref(), Some(edge), "{line}");
            // Names only: no folder, no path separator anywhere in the line.
            assert!(!line.contains('/') && !line.contains("Secret"), "{line}");
            let mem = v.field("top_mem").and_then(|x| x.as_arr()).unwrap();
            assert_eq!(mem[0].str_of("name").as_deref(), Some("tool-100"));
            assert_eq!(mem[0].str_of("class").as_deref(), Some("owner"));
            assert_eq!(mem[0].num_of("mb"), Some(9216.0));
            assert_eq!(mem[1].str_of("class").as_deref(), Some("system"));
            // Only the system row used CPU (the rows in scope report no own CPU).
            let cpu = v.field("top_cpu").and_then(|x| x.as_arr()).unwrap();
            assert_eq!(cpu.len(), 1, "{line}");
            assert_eq!(cpu[0].str_of("name").as_deref(), Some("tool-90"), "{line}");
        }
        let v = json::parse(open.trim_end()).unwrap();
        assert_eq!(v.str_of("why").as_deref(), Some("load"));
        assert!(matches!(v.get("swapin_delta"), Some(json::Value::Null)));
        assert_eq!(v.num_of("swapout_delta"), Some(5.0));
        assert_eq!(v.num_of("cpu_over_s"), Some(1.0));
        let cpu = v.field("top_cpu").and_then(|x| x.as_arr()).unwrap();
        assert_eq!(cpu[0].num_of("cpu_pct"), Some(200.0));
        let v = json::parse(close.trim_end()).unwrap();
        assert_eq!(v.field("peak").and_then(|p| p.num_of("load1")), Some(20.0));
        assert_eq!(
            v.field("worst").and_then(|w| w.str_of("name")).as_deref(),
            Some("tool-100")
        );
    }
}
