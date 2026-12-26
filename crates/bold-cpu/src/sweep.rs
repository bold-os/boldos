//! The kernel reads: a coalition sweep and a process pass. Effects only; the arithmetic is in `ledger`.
//!
//! A sweep reads the host's ticks, lists the resource coalitions, reads each one's counters, and reads the host's ticks
//! again, so the ledger can put the coalitions at the midpoint. A pass is a sweep, then the rusage of every process, then
//! the process table, in that order (see `ledger::Pass`). The process list for the rusage reads comes from a first table
//! read, because the table is the only list of pids the audited calls give; the second read is the one that counts. A
//! process born between the two reads has no rusage this pass and is `Unread` until the next one.

use crate::books::Cid;
use crate::cumul::ProcIn;
use crate::ledger::{Clock, CoalReading, Pass, Proc, ProcRead, Sweep};
use crate::names;
use bold_sys::CoalUsage;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// The per-process counters: disk bytes written, logical writes, CPU energy (nJ).
pub const P: usize = 3;

/// `p_stat` of a zombie.
const SZOMB: u8 = 5;
/// The largest buffer for the coalition list (a Mac holds about a thousand coalitions, 16 bytes each) and for the table.
const LIST_MAX: usize = 16 << 20;
const TABLE_MAX: usize = 64 << 20;

/// One sweep, with the counters it read (since-boot needs more than the ledger does).
pub struct SweepData {
    pub sweep: Sweep,
    pub usage: Vec<(Cid, CoalUsage)>,
    /// The wall time of the sweep, microseconds.
    pub us: u64,
}

/// What the jetsam snapshot of one pass gave (root only: a normal user is refused).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Jetsam {
    /// Not asked: this daemon is not root.
    NotRoot,
    /// Asked and refused or too small: the errno.
    Failed(i32),
    /// The snapshot: every process's memory words, and the zone map, if the header held it.
    Read {
        procs: Vec<bold_sys::JetsamEntry>,
        zone: Option<bold_sys::ZoneMap>,
    },
}

/// One process pass.
pub struct PassData {
    pub pass: Pass,
    pub usage: Vec<(Cid, CoalUsage)>,
    /// The per-process counters of the resource blocks (disk bytes written, logical writes, CPU energy), one per process
    /// of `pass.procs` in the same order; `vals` is None for a process that was not `Read`.
    pub res_procs: Vec<ProcIn<P>>,
    pub jetsam: Jetsam,
    /// The wall time of the sweep inside the pass, and of the whole pass, microseconds.
    pub sweep_us: u64,
    pub us: u64,
}

type NameKey = (i32, u64, [u8; 17]);

/// The buffers and caches that the reads reuse.
pub struct Collector {
    list: Vec<u8>,
    table_a: Vec<u8>,
    table_b: Vec<u8>,
    path: Vec<u8>,
    /// The jetsam snapshot's buffer (root only), reused.
    jet: Vec<u8>,
    root: bool,
    /// (pid, start, comm) -> the name the process is charged under. The executable path is read once per process, and
    /// again after an exec: that keeps the pid and the start time.
    names: HashMap<NameKey, String>,
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> u64 {
    u64::try_from(bold_proto::time::now_ms()).unwrap_or(0)
}

fn us_since(t: Instant) -> u64 {
    u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// `kern.proc.all` into `buf`, growing it while the kernel says it is too small.
fn read_table(buf: &mut Vec<u8>) -> Result<usize, &'static str> {
    loop {
        if let Some(n) = bold_sys::proc_table_into(buf) {
            return Ok(n);
        }
        if buf.len() >= TABLE_MAX {
            return Err("kern.proc.all could not be read");
        }
        let next = buf.len().saturating_mul(4);
        buf.resize(next, 0);
    }
}

impl Collector {
    pub fn new() -> Collector {
        Collector {
            list: vec![0; 64 << 10],
            table_a: vec![0; 2 << 20],
            table_b: vec![0; 2 << 20],
            path: vec![0; bold_sys::PATH_MAX],
            jet: Vec::new(),
            root: bold_sys::euid() == 0,
            names: HashMap::new(),
        }
    }

    /// The jetsam snapshot, once a pass, as root only (the call needs it). The buffer is sized for the table's process count
    /// and grown once if the kernel says it is too small.
    fn jetsam(&mut self, procs: usize) -> Jetsam {
        if !self.root {
            return Jetsam::NotRoot;
        }
        let want = bold_sys::jetsam_buf_len(procs.saturating_add(procs / 8).saturating_add(64));
        if self.jet.len() < want {
            self.jet.resize(want, 0);
        }
        match bold_sys::jetsam_snapshot_into(&mut self.jet) {
            Ok(n) => {
                let snap = self.jet.get(..n).unwrap_or(&[]);
                Jetsam::Read {
                    procs: bold_sys::jetsam_entries(snap).collect(),
                    zone: bold_sys::zone_map_of(snap),
                }
            }
            Err(e) => {
                // Too small (EINVAL): grow once for the next pass.
                if e == 22 {
                    self.jet.resize(self.jet.len().saturating_mul(2), 0);
                }
                Jetsam::Failed(e)
            }
        }
    }

    fn list_coalitions(&mut self) -> Result<usize, &'static str> {
        loop {
            if let Some(n) = bold_sys::resource_coalitions_into(&mut self.list) {
                return Ok(n);
            }
            if self.list.len() >= LIST_MAX {
                return Err("proc_listcoalitions failed");
            }
            let next = self.list.len().saturating_mul(4);
            self.list.resize(next, 0);
        }
    }

    /// A coalition sweep: host ticks, the coalitions' counters, host ticks.
    pub fn sweep(&mut self) -> Result<SweepData, &'static str> {
        let started = Instant::now();
        let t0 = now_ms();
        let host_a = bold_sys::host_cpu_ticks().ok_or("host_statistics failed")?;
        let n = self.list_coalitions()?;
        let mut usage = Vec::with_capacity(n / bold_sys::COALITION_RECORD);
        for rec in bold_sys::coalition_records(self.list.get(..n).unwrap_or(&[])) {
            // A coalition reaped between the list and the read is skipped.
            if let Some(u) = bold_sys::coalition_usage(rec.id) {
                usage.push((rec.id, u));
            }
        }
        let host_b = bold_sys::host_cpu_ticks().ok_or("host_statistics failed")?;
        let t1 = now_ms();
        if usage.is_empty() {
            return Err("no coalition could be read");
        }
        // One clock for the whole sweep: the recount clock when every coalition's layout checks out, else the ledger clock.
        let eqos = usage.iter().all(|(_, u)| u.eqos_ticks.is_some());
        let clock = if eqos { Clock::Eqos } else { Clock::Ledger };
        let coals = usage
            .iter()
            .map(|(id, u)| CoalReading {
                id: *id,
                ticks: u.eqos_ticks.filter(|_| eqos).unwrap_or(u.ledger_ticks),
            })
            .collect();
        let sweep = Sweep {
            ts_ms: t0 + t1.saturating_sub(t0) / 2,
            host_a,
            host_b,
            clock,
            coals,
        };
        Ok(SweepData {
            sweep,
            usage,
            us: us_since(started),
        })
    }

    /// A process pass.
    pub fn pass(&mut self) -> Result<PassData, &'static str> {
        let started = Instant::now();
        let sw = self.sweep()?;
        // 1. The rusage of every pid in a first table read.
        let n = read_table(&mut self.table_a)?;
        let mut read: HashMap<i32, (u64, u64, u64, [u64; P])> = HashMap::new();
        for rec in bold_sys::kinfo_records(self.table_a.get(..n).unwrap_or(&[])) {
            if rec.stat == SZOMB {
                continue;
            }
            if let Some(u) = bold_sys::usage(rec.pid) {
                read.insert(
                    rec.pid,
                    (
                        rec.start_us,
                        u.own_cpu_ticks,
                        u.cpu_ticks.saturating_sub(u.own_cpu_ticks),
                        [u.disk_written, u.logical_writes, u.energy_nj],
                    ),
                );
            }
        }
        // 2. The table that counts, read after every rusage.
        let n = read_table(&mut self.table_b)?;
        let Collector {
            table_b,
            names: cache,
            path,
            ..
        } = self;
        let mut procs = Vec::with_capacity(read.len() + 64);
        let mut res_procs = Vec::with_capacity(read.len() + 64);
        let mut present: HashSet<NameKey> = HashSet::new();
        for rec in bold_sys::kinfo_records(table_b.get(..n).unwrap_or(&[])) {
            let key = (rec.pid, rec.start_us, rec.comm);
            present.insert(key);
            let name = cache
                .entry(key)
                .or_insert_with(|| {
                    let comm = names::clean(&String::from_utf8_lossy(rec.comm_bytes()));
                    let exe = bold_sys::exe_path_into(rec.pid, path)
                        .and_then(|len| path.get(..len))
                        .and_then(|b| std::str::from_utf8(b).ok());
                    names::clean(&names::process_name(&comm, exe))
                })
                .clone();
            let (kind, own, kids, vals) = if rec.stat == SZOMB {
                (ProcRead::Zombie, 0, 0, None)
            } else {
                match read.get(&rec.pid) {
                    // The pid read in step 1 is this process only if its start time agrees (a pid can be reused in between).
                    Some((start, own, kids, v)) if *start == rec.start_us => {
                        (ProcRead::Read, *own, *kids, Some(*v))
                    }
                    _ => (ProcRead::Unread, 0, 0, None),
                }
            };
            let cid = bold_sys::coalition_of(rec.pid).unwrap_or(0);
            res_procs.push(ProcIn {
                pid: rec.pid,
                start_us: rec.start_us,
                cid,
                vals,
            });
            procs.push(Proc {
                pid: rec.pid,
                ppid: rec.ppid,
                start_us: rec.start_us,
                cid,
                read: kind,
                own,
                kids,
                name,
            });
        }
        cache.retain(|k, _| present.contains(k));
        let jetsam = self.jetsam(procs.len());
        let SweepData {
            sweep,
            usage,
            us: sweep_us,
        } = sw;
        Ok(PassData {
            pass: Pass { sweep, procs },
            usage,
            res_procs,
            jetsam,
            sweep_us,
            us: us_since(started),
        })
    }
}

/// This process's own CPU, in Mach ticks (its own `usage`).
pub fn own_cpu_ticks() -> u64 {
    i32::try_from(std::process::id())
        .ok()
        .and_then(bold_sys::usage)
        .map_or(0, |u| u.own_cpu_ticks)
}

/// The number of CPUs (`hw.ncpu`).
pub fn ncpu() -> u32 {
    bold_sys::sysctl_int_c(c"hw.ncpu")
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real kernel, as a user: a sweep reads coalitions on one clock, and the pass finds this process with its
    /// coalition, its name, its parent, and a rusage reading of its own.
    #[test]
    fn a_pass_reads_this_process_the_coalitions_and_the_names() {
        let mut c = Collector::new();
        let me = i32::try_from(std::process::id()).unwrap();
        // Some CPU of our own, so the readings are above zero.
        let mut x = 0u64;
        for i in 0..5_000_000u64 {
            x = std::hint::black_box(x.wrapping_add(i));
        }
        let d = c.pass().expect("a pass");
        let mine = d
            .pass
            .procs
            .iter()
            .find(|p| p.pid == me)
            .expect("the table lists this process");
        assert_eq!(mine.read, ProcRead::Read);
        assert!(mine.own > 0, "{mine:?}");
        assert_eq!(Some(mine.cid), bold_sys::coalition_of(me));
        assert!(
            mine.start_us > 0 && mine.name.starts_with("bold_cpu"),
            "{mine:?}"
        );
        assert!(
            d.pass.procs.iter().any(|p| p.pid == 1),
            "launchd is in the table"
        );
        assert!(
            d.pass.sweep.coals.iter().any(|r| r.id == mine.cid),
            "the own coalition is in the sweep"
        );
        assert!(d
            .pass
            .sweep
            .coals
            .iter()
            .any(|r| r.id == crate::books::KERNEL_COALITION));
        assert_eq!(
            d.pass.sweep.clock,
            Clock::Eqos,
            "the eqos layout is the one this kernel has"
        );
        assert!(d.pass.sweep.ts_ms > 1_700_000_000_000);
        assert_eq!(d.usage.len(), d.pass.sweep.coals.len());
        // The time of a sweep is inside the pass; both are measured.
        assert!(
            d.sweep_us > 0 && d.us >= d.sweep_us,
            "sweep {} us, pass {} us",
            d.sweep_us,
            d.us
        );
        std::hint::black_box(x);
        // Every process is in exactly one state, and a normal user cannot read root's rusage (the Unread ones).
        assert!(d.pass.procs.iter().all(|p| p.pid > 0));
        let ids: HashSet<i32> = d.pass.procs.iter().map(|p| p.pid).collect();
        assert_eq!(ids.len(), d.pass.procs.len(), "no pid twice");
        if bold_sys::euid() != 0 {
            assert!(
                d.pass
                    .procs
                    .iter()
                    .any(|p| p.pid == 1 && p.read == ProcRead::Unread),
                "launchd's rusage is not ours to read"
            );
        }
        // The second pass differs from the first by CPU this process spent in between, seen through the ledger.
        let mut l = crate::ledger::Ledger::new(bold_sys::timebase_hz().unwrap(), 600_000);
        assert_eq!(l.pass(&d.pass).restart, Some(crate::ledger::Why::Start));
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let d2 = c.pass().unwrap();
        let out = l.pass(&d2.pass);
        let w = out.window.expect("a window");
        assert_eq!(w.book.identity_gap(), 0, "{w:?}");
        assert!(w.dt_ms >= 1000 && w.dt_ms < 30_000, "{}", w.dt_ms);
        assert!(w.book.host.unwrap() > 0);
    }

    /// An exec keeps the pid and the start time: the next pass charges the process under its new name.
    #[test]
    fn a_process_that_execs_gets_its_new_name() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo up; read x; exec /bin/cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let mut to = child.stdin.take().unwrap();
        let mut from = BufReader::new(child.stdout.take().unwrap());
        let mut c = Collector::new();
        let mut seen = |line: &mut String| {
            from.read_line(line).unwrap();
            let procs = c.pass().unwrap().pass.procs;
            let p = procs.into_iter().find(|p| p.pid == pid).unwrap();
            (p.start_us, p.name)
        };
        let mut line = String::new();
        let before = seen(&mut line);
        // The shell takes the first line, and `cat` answers the second one.
        to.write_all(b"go\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        to.write_all(b"back\n").unwrap();
        let after = seen(&mut line);
        drop(to);
        child.wait().unwrap();
        assert_eq!(line, "up\nback\n");
        assert_eq!(before.0, after.0, "the same process");
        assert_ne!(before.1, "cat");
        assert_eq!(after.1, "cat");
    }

    #[test]
    fn own_cpu_and_cpu_count_read() {
        assert!(own_cpu_ticks() > 0);
        assert!(ncpu() >= 1);
    }
}
