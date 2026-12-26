//! `bold-cpu since-boot`: every live coalition's lifetime CPU over how long it has had a member, which is its average in
//! cores. Most launchd jobs and apps were created at boot, so this is the perpetual view that needs no history. One pass.

use crate::books::Cid;
use crate::ledger::{coalition_names, Clock, ProcRead};
use crate::row::pct;
use crate::sweep::{Collector, PassData};
use bold_proto::json::{self, Value};
use std::collections::HashMap;

/// One coalition's lifetime.
#[derive(Clone, Debug, PartialEq)]
pub struct Lifetime {
    pub cid: Cid,
    pub name: String,
    pub cpu_s: f64,
    /// How long it has had a member (`time_nonempty`), seconds.
    pub age_s: f64,
    /// `cpu_s / age_s`: its average in cores since it was created, exited tasks included.
    pub cores: f64,
    /// Its share of the host's busy CPU since boot, percent.
    pub share: f64,
    pub tasks_started: u64,
    pub tasks_exited: u64,
    /// The live members with the most CPU of their own and of their reaped children (the ones that could be read).
    pub top: Vec<(String, f64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SinceBoot {
    pub clock: Clock,
    /// The host's busy CPU since boot, and what the live coalitions hold of it, seconds. The rest is coalitions that were
    /// reaped (a job that ran and ended) and the kernel's uncharged time.
    pub busy_s: f64,
    pub live_s: f64,
    pub uptime_s: f64,
    pub ncpu: u32,
    pub rows: Vec<Lifetime>,
}

/// The lifetimes from one pass. Pure. `uptime_s`: seconds since boot (`kern.boottime`). `top_members`: how many members to
/// name for each coalition.
pub fn since_boot(
    d: &PassData,
    hz: u64,
    ncpu: u32,
    uptime_s: f64,
    top_members: usize,
) -> SinceBoot {
    let hz_f = hz.max(1) as f64;
    let host = d.pass.sweep.host_b;
    let busy_cs = host.busy_since(&bold_sys::HostTicks::default());
    let busy_s = busy_cs as f64 / 100.0;
    let names = coalition_names(&d.pass);
    let mut members: HashMap<Cid, HashMap<&str, f64>> = HashMap::new();
    for p in &d.pass.procs {
        if p.read == ProcRead::Read {
            *members
                .entry(p.cid)
                .or_default()
                .entry(p.name.as_str())
                .or_insert(0.0) += (p.own.saturating_add(p.kids)) as f64 / hz_f;
        }
    }
    let by_cid: HashMap<Cid, u64> = d.pass.sweep.coals.iter().map(|c| (c.id, c.ticks)).collect();
    let mut live_s = 0.0;
    let mut rows = Vec::new();
    for (cid, u) in &d.usage {
        let ticks = by_cid.get(cid).copied().unwrap_or(0);
        let cpu_s = ticks as f64 / hz_f;
        live_s += cpu_s;
        let age_s = u.nonempty_ns as f64 / 1e9;
        let mut top: Vec<(String, f64)> = members
            .get(cid)
            .map(|m| m.iter().map(|(k, v)| ((*k).to_string(), *v)).collect())
            .unwrap_or_default();
        top.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(top_members);
        rows.push(Lifetime {
            cid: *cid,
            name: names
                .get(cid)
                .cloned()
                .unwrap_or_else(|| format!("coalition {cid} (no live member)")),
            cpu_s,
            age_s,
            cores: if age_s > 0.0 { cpu_s / age_s } else { 0.0 },
            share: pct((cpu_s * 1000.0) as i64, (busy_s * 1000.0) as i64),
            tasks_started: u.tasks_started,
            tasks_exited: u.tasks_exited,
            top,
        });
    }
    rows.sort_by(|a, b| b.cpu_s.total_cmp(&a.cpu_s).then_with(|| a.cid.cmp(&b.cid)));
    SinceBoot {
        clock: d.pass.sweep.clock,
        busy_s,
        live_s,
        uptime_s,
        ncpu,
        rows,
    }
}

/// Read one pass and build the lifetimes.
pub fn run(top_members: usize) -> Result<SinceBoot, String> {
    let hz = bold_sys::timebase_hz().ok_or("hw.tbfrequency cannot be read")?;
    let d = Collector::new().pass().map_err(str::to_string)?;
    let now = u64::try_from(bold_proto::time::now_ms()).unwrap_or(0) as f64 / 1000.0;
    let uptime = boot_secs().map_or(0.0, |b| (now - b).max(0.0));
    Ok(since_boot(
        &d,
        hz,
        crate::sweep::ncpu(),
        uptime,
        top_members,
    ))
}

/// When the Mac booted, in seconds since 1970 (`kern.boottime` is a `struct timeval`: seconds first, 64 bits).
pub fn boot_secs() -> Option<f64> {
    let mut b = [0u8; 16];
    let n = bold_sys::sysctl_raw("kern.boottime", &mut b)?;
    let sec = i64::from_ne_bytes(b.get(..8)?.try_into().ok()?);
    (n >= 8 && sec > 0).then_some(sec as f64)
}

impl SinceBoot {
    pub fn lines(&self, n: usize) -> Vec<String> {
        let mut l = vec![
            format!(
                "since boot: host busy {:.0} cpu-s in {:.1} days up ({} CPUs, {:.1} % busy); live coalitions hold {:.0} cpu-s ({:.1} %), clock {}",
                self.busy_s,
                self.uptime_s / 86_400.0,
                self.ncpu,
                pct((self.busy_s * 1000.0) as i64, (self.uptime_s * f64::from(self.ncpu) * 1000.0) as i64),
                self.live_s,
                pct((self.live_s * 1000.0) as i64, (self.busy_s * 1000.0) as i64),
                self.clock.name()
            ),
            "  the rest is coalitions that were reaped and the kernel's uncharged time. A host counter is a u32 of 1/100 s: a state that passes 497 CPU-days wraps, and the busy total then reads low.".to_string(),
            format!("{:>10} {:>9} {:>7} {:>6}  name (top members by CPU)", "cpu-s", "age", "cores", "share"),
        ];
        for r in self.rows.iter().take(n) {
            let members: Vec<String> = r.top.iter().map(|(k, v)| format!("{k} {v:.0}")).collect();
            l.push(format!(
                "{:>10.0} {:>8.1}d {:>7.3} {:>5.1}%  {}{}",
                r.cpu_s,
                r.age_s / 86_400.0,
                r.cores,
                r.share,
                r.name,
                if members.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", members.join(", "))
                }
            ));
        }
        l
    }

    pub fn to_json(&self, n: usize) -> Value {
        let rows = self
            .rows
            .iter()
            .take(n)
            .map(|r| {
                json::obj(vec![
                    ("cid", json::n(r.cid as f64)),
                    ("name", json::s(&r.name)),
                    ("cpu_s", json::n((r.cpu_s * 10.0).round() / 10.0)),
                    ("age_s", json::n(r.age_s.round())),
                    ("cores", json::n((r.cores * 1000.0).round() / 1000.0)),
                    ("share_pct", json::n((r.share * 10.0).round() / 10.0)),
                    ("tasks_started", json::n(r.tasks_started as f64)),
                    ("tasks_exited", json::n(r.tasks_exited as f64)),
                    (
                        "top",
                        json::arr(
                            r.top
                                .iter()
                                .map(|(k, v)| {
                                    json::arr(vec![json::s(k), json::n((v * 10.0).round() / 10.0)])
                                })
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect();
        json::obj(vec![
            ("v", json::n(1)),
            ("clock", json::s(self.clock.name())),
            ("busy_s", json::n(self.busy_s.round())),
            ("live_s", json::n(self.live_s.round())),
            ("uptime_s", json::n(self.uptime_s.round())),
            ("ncpu", json::n(self.ncpu)),
            ("coalitions", json::arr(rows)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{CoalReading, Pass, Proc, Sweep};
    use bold_sys::{CoalUsage, HostTicks};

    const HZ: u64 = 1_000_000;

    fn usage(nonempty_s: u64) -> CoalUsage {
        CoalUsage {
            tasks_started: 10,
            tasks_exited: 4,
            nonempty_ns: nonempty_s * 1_000_000_000,
            ledger_ticks: 0,
            eqos_ticks: Some(0),
            eqos_len: 7,
            slots: 50,
            raw: [0; bold_sys::CRU_RAW],
        }
    }

    fn proc(pid: i32, ppid: i32, cid: Cid, read: ProcRead, cpu_s: u64, name: &str) -> Proc {
        Proc {
            pid,
            ppid,
            start_us: 1_000_000 * pid as u64,
            cid,
            read,
            own: cpu_s * HZ,
            kids: 0,
            name: name.to_string(),
        }
    }

    #[test]
    fn a_coalition_lifetime_is_its_cpu_over_the_time_it_has_had_a_member() {
        let h = HostTicks {
            user: 600_000,
            system: 200_000,
            idle: 1_000_000,
            nice: 0,
        };
        let sweep = Sweep {
            ts_ms: 1,
            host_a: h,
            host_b: h,
            clock: Clock::Eqos,
            coals: vec![
                CoalReading {
                    id: 1,
                    ticks: 3000 * HZ,
                },
                CoalReading {
                    id: 600,
                    ticks: 1000 * HZ,
                },
                CoalReading {
                    id: 700,
                    ticks: 5 * HZ,
                },
            ],
        };
        let procs = vec![
            proc(1, 0, 1, ProcRead::Unread, 0, "launchd"),
            proc(10, 1, 600, ProcRead::Read, 300, "Browser"),
            proc(11, 10, 600, ProcRead::Read, 500, "Browser Helper"),
            proc(12, 10, 600, ProcRead::Unread, 0, "other uid"),
            proc(20, 1, 700, ProcRead::Read, 5, "tiny"),
        ];
        let d = PassData {
            pass: Pass { sweep, procs },
            usage: vec![(1, usage(8000)), (600, usage(5000)), (700, usage(0))],
            res_procs: Vec::new(),
            jetsam: crate::sweep::Jetsam::NotRoot,
            sweep_us: 1,
            us: 2,
        };
        let s = since_boot(&d, HZ, 10, 1800.0, 2);
        // The host's busy CPU: (600000 + 200000) ticks of 1/100 s = 8000 s. Uptime: 1.8M ticks / 100 / 10 CPUs = 1800 s.
        assert_eq!((s.busy_s, s.uptime_s, s.live_s), (8000.0, 1800.0, 4005.0));
        let names: Vec<&str> = s.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["kernel_task + launchd", "Browser", "tiny"],
            "largest CPU first"
        );
        let b = &s.rows[1];
        assert_eq!(
            (b.cpu_s, b.age_s, b.cores, b.share),
            (1000.0, 5000.0, 0.2, 12.5)
        );
        assert_eq!(
            b.top,
            vec![
                ("Browser Helper".to_string(), 500.0),
                ("Browser".to_string(), 300.0)
            ],
            "the unread member is not named"
        );
        assert_eq!((b.tasks_started, b.tasks_exited), (10, 4));
        // Negative control: a coalition with no time as non-empty has no average (not a division by zero).
        assert_eq!(s.rows[2].cores, 0.0);
        let text = s.lines(10).join("\n");
        assert!(
            text.contains("Browser (Browser Helper 500, Browser 300)"),
            "{text}"
        );
        assert!(s
            .to_json(2)
            .get("coalitions")
            .and_then(|c| c.as_arr())
            .is_some_and(|c| c.len() == 2));
    }

    /// The real kernel: one pass, the own coalition has CPU and age, and the kernel coalition leads or is near the top.
    #[test]
    fn the_real_kernel_gives_lifetimes_that_make_sense() {
        let s = run(3).expect("since-boot");
        assert!(s.rows.len() > 10 && s.busy_s > 0.0 && s.live_s > 0.0);
        assert!(
            s.live_s <= s.busy_s * 1.5,
            "live {} busy {}",
            s.live_s,
            s.busy_s
        );
        assert!(
            s.rows.iter().all(|r| r.cores >= 0.0 && r.cores < 64.0),
            "cores are bounded by the CPUs"
        );
        assert!(s.rows.windows(2).all(|w| w[0].cpu_s >= w[1].cpu_s));
        assert!(s
            .rows
            .iter()
            .any(|r| r.cid == 1 && r.name == "kernel_task + launchd"));
    }
}
