//! `bold-cpu sample`: one window now, the ledger closed against the host's busy ticks. It runs the same sweeps and the same
//! two passes as the daemon, for `--secs` seconds, and prints what used the CPU.

use crate::ledger::Ledger;
use crate::report::secs;
use crate::row::{accounted, pct, ticks_us, Accounted, Cost, Meta, Row, RowAcc, Storm};
use crate::sweep::{self, Collector};
use bold_proto::json::{self, Value};
use std::time::{Duration, Instant};

/// A finished sample.
pub struct Sample {
    pub row: Row,
    pub sweeps: Vec<u64>,
    pub pass_us: (u64, u64),
}

fn wait_until(t: Instant) {
    if let Some(d) = t.checked_duration_since(Instant::now()) {
        std::thread::sleep(d);
    }
}

/// Run one sample: a baseline pass, a sweep every `sweep_ms`, a last pass `secs` seconds after the first.
pub fn run(secs: u64, sweep_ms: u64) -> Result<Sample, String> {
    let hz = bold_sys::timebase_hz().ok_or("hw.tbfrequency cannot be read")?;
    let sweep_ms = sweep_ms.max(100);
    let mut col = Collector::new();
    let mut ledger = Ledger::new(hz, secs.saturating_mul(10_000).max(600_000));
    let own0 = sweep::own_cpu_ticks();
    let start = Instant::now();
    let end = start + Duration::from_secs(secs);
    let first = col.pass().map_err(str::to_string)?;
    let mut clock = first.pass.sweep.clock;
    ledger.pass(&first.pass);
    let mut sweeps = Vec::new();
    let mut next = start + Duration::from_millis(sweep_ms);
    while next + Duration::from_millis(sweep_ms / 2) < end {
        wait_until(next);
        let d = col.sweep().map_err(str::to_string)?;
        sweeps.push(d.us);
        clock = d.sweep.clock;
        if let Some(why) = ledger.sweep(&d.sweep) {
            return Err(format!(
                "the baseline restarted during the sample ({why:?}); run it again"
            ));
        }
        next += Duration::from_millis(sweep_ms);
    }
    wait_until(end);
    let last = col.pass().map_err(str::to_string)?;
    let out = ledger.pass(&last.pass);
    let window = match (out.window, out.restart) {
        (Some(w), _) => w,
        (None, Some(why)) => {
            return Err(format!(
                "no window: the baseline restarted ({why:?}); run it again"
            ))
        }
        (None, None) => return Err("no window".to_string()),
    };
    let self_ticks = sweep::own_cpu_ticks().saturating_sub(own0);
    let sweep_max = sweeps
        .iter()
        .copied()
        .chain([first.sweep_us, last.sweep_us])
        .max()
        .unwrap_or(0);
    let mut acc = RowAcc::new(hz);
    acc.add(&window);
    let cost = Cost {
        self_us: ticks_us(self_ticks, hz),
        sweep_us_max: sweep_max,
        pass_us_max: first.us.max(last.us),
    };
    let row = acc.finish(Meta {
        ncpu: sweep::ncpu(),
        root: bold_sys::euid() == 0,
        clock,
        cost,
        storm: Storm::default(),
    });
    Ok(Sample {
        row,
        sweeps,
        pass_us: (first.us, last.us),
    })
}

fn top(
    lines: &mut Vec<String>,
    title: &str,
    v: &[(String, u64)],
    other: (u64, u64),
    dt_ms: u64,
    busy_ms: u64,
    n: usize,
) {
    if v.is_empty() && other.1 == 0 {
        return;
    }
    lines.push(title.to_string());
    for (name, ms) in v.iter().take(n) {
        lines.push(format!(
            "  {:>8} cpu-s  {:>5.2} cores  {:>5.1} %  {name}",
            secs(*ms as i64),
            *ms as f64 / dt_ms.max(1) as f64,
            pct(*ms as i64, busy_ms as i64)
        ));
    }
    let shown = v.len().min(n);
    let rest_ms: u64 = v.iter().skip(n).map(|(_, ms)| *ms).sum::<u64>() + other.1;
    let rest_n = (v.len() - shown) as u64 + other.0;
    if rest_n > 0 {
        lines.push(format!(
            "  {:>8} cpu-s  {:>5.2} cores  {:>5.1} %  {rest_n} more",
            secs(rest_ms as i64),
            rest_ms as f64 / dt_ms.max(1) as f64,
            pct(rest_ms as i64, busy_ms as i64)
        ));
    }
}

impl Sample {
    pub fn accounted(&self) -> Accounted {
        accounted(std::slice::from_ref(&self.row))
    }

    /// The text for a person: the closure line first, then who used the CPU, then what the sample cost.
    pub fn lines(&self, n: usize) -> Vec<String> {
        let r = &self.row;
        let a = self.accounted();
        let mut l = vec![
            format!(
                "window {} s, {} CPUs, mode {}, clock {}: busy {} cpu-s = {:.2} cores ({:.1} % of the Mac)",
                secs(r.dt_ms as i64),
                r.ncpu,
                if r.root { "root" } else { "user" },
                r.clock.name(),
                secs(r.busy_ms as i64),
                a.cores(),
                a.cores() * 100.0 / f64::from(r.ncpu.max(1))
            ),
            format!("accounted: {}", a.line()),
            format!(
                "  exited includes {} cpu-s held at the end of the window (booked as exited CPU one window later)",
                secs(r.held_ms as i64 - r.held_in_ms as i64)
            ),
        ];
        top(
            &mut l,
            "processes (CPU charged to the process, its reaped children included):",
            &r.by,
            r.by_other,
            r.dt_ms,
            r.busy_ms,
            n,
        );
        top(
            &mut l,
            "coalitions (a job or an app with all its processes, exited ones included):",
            &r.co,
            r.co_other,
            r.dt_ms,
            r.busy_ms,
            n,
        );
        top(
            &mut l,
            "exited (CPU of tasks that are gone, or of processes that could not be read):",
            &r.ex,
            r.ex_other,
            r.dt_ms,
            r.busy_ms,
            n,
        );
        let mean = if self.sweeps.is_empty() {
            0
        } else {
            self.sweeps.iter().sum::<u64>() / self.sweeps.len() as u64
        };
        l.push(format!(
            "cost: sweep mean {mean} us, max {} us ({} sweeps); process pass {} us and {} us; own CPU {} ms = {:.3} % of one core",
            r.cost.sweep_us_max,
            self.sweeps.len() + 2,
            self.pass_us.0,
            self.pass_us.1,
            r.cost.self_us / 1000,
            r.cost.self_us as f64 * 100.0 / (r.dt_ms as f64 * 1000.0).max(1.0)
        ));
        l.push(format!(
            "seen: coalitions new {}, gone {}, ids issued {}, shrink {}, unread processes {}",
            r.seen.co_new, r.seen.co_gone, r.seen.ids_issued, r.seen.shrink, r.seen.unread
        ));
        l
    }

    pub fn to_json(&self) -> Value {
        json::obj(vec![
            ("v", json::n(1)),
            ("accounted", self.accounted().to_value()),
            ("row", self.row.to_value()),
            (
                "cost",
                json::obj(vec![
                    ("sweeps", json::n((self.sweeps.len() + 2) as f64)),
                    ("sweep_us_max", json::n(self.row.cost.sweep_us_max as f64)),
                    ("first_pass_us", json::n(self.pass_us.0 as f64)),
                    ("last_pass_us", json::n(self.pass_us.1 as f64)),
                    ("self_us", json::n(self.row.cost.self_us as f64)),
                ]),
            ),
        ])
    }
}
