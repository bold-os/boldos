//! Boot waves and the load gate (scripts/sup/boot.mjs, §D "Boot ordering + load gate"). Pure.
//!
//!   wave `core`    tier-core servers start at once (only `after` deps must be ready);
//!   wave `useful`  every other non-on-demand server starts when its `after` deps are ready AND the
//!                  load gate is open: load1 < 1 per core, or 10 min have passed since boot;
//!   timers         never fire at boot (schedule.rs);
//!   on-demand      not started until something calls ensure(id).
//! The planner runs again on every tick, so a waiting row starts on the tick its blocker clears.

use crate::registry::Row;
use std::collections::{HashMap, HashSet};

pub const GATE_AFTER_MS: f64 = 10.0 * 60_000.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Gate {
    pub open: bool,
    pub why: String,
}

pub fn gate(now: f64, boot_at: f64, load1: f64, ncpu: usize, gate_after_ms: f64) -> Gate {
    let since = now - boot_at;
    if since >= gate_after_ms {
        return Gate { open: true, why: format!("{} min since boot", (since / 60_000.0).round()) };
    }
    if load1 < ncpu as f64 {
        return Gate { open: true, why: format!("load1 {load1:.1} < {ncpu}") };
    }
    let by = crate::sys::local_tm(((boot_at + gate_after_ms) / 1000.0) as i64);
    Gate { open: false, why: format!("load1 {:.1} >= {}; opens by {:02}:{:02} at the latest", load1, ncpu, by.hour, by.min) }
}

/// Order ids so each comes after its `after` deps (stable; ignores deps outside the set).
fn topo(rows: &[&Row]) -> Vec<String> {
    let by: HashMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), *r)).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    fn visit<'a>(id: &'a str, by: &HashMap<&'a str, &'a Row>, seen: &mut HashSet<&'a str>, out: &mut Vec<String>) {
        if !seen.insert(id) {
            return;
        }
        for d in &by[id].after {
            if by.contains_key(d.as_str()) {
                visit(d.as_str(), by, seen, out);
            }
        }
        out.push(id.to_string());
    }
    for r in rows {
        visit(r.id.as_str(), &by, &mut seen, &mut out);
    }
    out
}

/// The order `drain` stops `rows` in: each row before the rows it is `after` (the start order,
/// reversed). Kahn's algorithm, stable on the input order; deps outside the set are ignored.
/// Returns (order, stuck): `stuck` are rows on an `after` cycle or behind one. They cannot be
/// ordered, so they stop first (no ordered row depends on them), in input order, and the caller
/// reports them.
pub fn stop_order(rows: &[&Row]) -> (Vec<String>, Vec<String>) {
    let ids: HashSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    let mut done: HashSet<&str> = HashSet::new();
    let mut start: Vec<&str> = Vec::new();
    while let Some(r) = rows.iter().find(|r| !done.contains(r.id.as_str()) && r.after.iter().all(|d| !ids.contains(d.as_str()) || done.contains(d.as_str()))) {
        done.insert(r.id.as_str());
        start.push(r.id.as_str());
    }
    let stuck: Vec<String> = rows.iter().filter(|r| !done.contains(r.id.as_str())).map(|r| r.id.clone()).collect();
    let order = stuck.iter().cloned().chain(start.iter().rev().map(|s| (*s).to_string())).collect();
    (order, stuck)
}

pub struct Facts<'a> {
    pub now: f64,
    pub boot_at: f64,
    pub load1: f64,
    pub ncpu: usize,
    pub gate_after_ms: f64,
    pub ready: &'a HashSet<String>,
    pub running: &'a HashSet<String>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub gate: Option<Gate>,
    pub waves: Vec<(String, Vec<String>)>,
    pub start: Vec<String>,
    pub waiting: Vec<(String, String)>,
    pub adopt: Vec<String>,
    pub on_demand: Vec<String>,
}

/// Plan the servers among `rows` (rows of ONE tree, already filtered to the ones Bold may own).
pub fn plan_boot(rows: &[Row], f: &Facts) -> Plan {
    let g = gate(f.now, f.boot_at, f.load1, f.ncpu, f.gate_after_ms);
    let mut p = Plan::default();
    let live: Vec<&Row> = rows.iter().filter(|r| r.is_live() && r.outside.is_none() && (r.managed == "sup" || r.managed == "launchd")).collect();
    let servers: Vec<&Row> = live.iter().copied().filter(|r| r.is_server() && !r.on_demand()).collect();
    p.on_demand = live.iter().filter(|r| r.on_demand()).map(|r| r.id.clone()).collect();
    let core = topo(&servers.iter().copied().filter(|r| r.tier == "core").collect::<Vec<_>>());
    let rest = topo(&servers.iter().copied().filter(|r| r.tier != "core").collect::<Vec<_>>());
    p.waves = vec![("core".into(), core.clone()), ("useful".into(), rest.clone())];
    let by: HashMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
    for id in core.iter().chain(rest.iter()) {
        let r = by[id.as_str()];
        if f.running.contains(id) {
            p.adopt.push(id.clone());
            continue;
        }
        let blocked: Vec<&str> = r.after.iter().filter(|d| !f.ready.contains(*d)).map(std::string::String::as_str).collect();
        if !blocked.is_empty() {
            p.waiting.push((id.clone(), format!("after {}", blocked.join(", "))));
            continue;
        }
        if r.tier != "core" && !g.open {
            p.waiting.push((id.clone(), format!("load gate: {}", g.why)));
            continue;
        }
        p.start.push(id.clone());
    }
    p.gate = Some(g);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_822_000_000_000.0;
    fn n(id: &str, kind: &str, tier: &str, after: &[&str]) -> Row {
        let mut r = Row::test(id, kind, tier);
        r.managed = "launchd".into();
        r.after = after.iter().map(std::string::ToString::to_string).collect();
        r
    }
    fn rows() -> Vec<Row> {
        let mut d = n("d-model", "server", "disposable", &[]);
        d.on_demand_idle_min = Some(15.0);
        let mut o = n("o-reaper", "server", "core", &[]);
        o.outside = Some("own job".into());
        let mut old = n("r-old", "server", "useful", &[]);
        old.expect = "retired".into();
        vec![
            n("c-db", "server", "core", &[]),
            n("c-api", "server", "core", &["c-db"]),
            n("u-web", "server", "useful", &[]),
            n("u-ui", "server", "useful", &["u-web"]),
            d, o,
            n("t-pull", "timer", "useful", &[]),
            old,
        ]
    }
    fn facts<'a>(load1: f64, ready: &'a HashSet<String>, running: &'a HashSet<String>) -> Facts<'a> {
        Facts { now: NOW, boot_at: NOW - 60_000.0, load1, ncpu: 10, gate_after_ms: GATE_AFTER_MS, ready, running }
    }
    fn set(x: &[&str]) -> HashSet<String> {
        x.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn gate_closed_under_load_in_the_first_10_min_open_when_load_drops_or_time_passes() {
        assert!(!gate(NOW, NOW - 60_000.0, 31.5, 10, GATE_AFTER_MS).open);
        assert!(gate(NOW, NOW - 60_000.0, 3.25, 10, GATE_AFTER_MS).open);
        assert!(gate(NOW - 60_000.0 + GATE_AFTER_MS, NOW - 60_000.0, 31.5, 10, GATE_AFTER_MS).open);
    }

    #[test]
    fn cold_boot_under_load_core_starts_deps_first_useful_waits_on_the_gate() {
        let (e, e2) = (set(&[]), set(&[]));
        let p = plan_boot(&rows(), &facts(31.5, &e, &e2));
        assert_eq!(p.waves[0].1, vec!["c-db", "c-api"]);
        assert_eq!(p.start, vec!["c-db"]);
        let mut w: Vec<&str> = p.waiting.iter().map(|(i, _)| i.as_str()).collect();
        w.sort_unstable();
        assert_eq!(w, vec!["c-api", "u-ui", "u-web"]);
        assert!(p.waiting.iter().find(|(i, _)| i == "u-web").unwrap().1.contains("load gate"));
        assert!(p.waiting.iter().find(|(i, _)| i == "c-api").unwrap().1.contains("after c-db"));
    }

    #[test]
    fn sibling_once_deps_are_ready_and_the_gate_opens_they_start() {
        let (r, e) = (set(&["c-db"]), set(&[]));
        let mut s = plan_boot(&rows(), &facts(3.25, &r, &e)).start;
        s.sort();
        assert_eq!(s, vec!["c-api", "c-db", "u-web"]);
        let r2 = set(&["c-db", "u-web"]);
        assert!(plan_boot(&rows(), &facts(3.25, &r2, &e)).start.contains(&"u-ui".to_string()));
    }

    #[test]
    fn on_demand_outside_retired_and_timers_never_start_a_running_child_is_adopted() {
        let (e, run) = (set(&[]), set(&["u-web"]));
        let p = plan_boot(&rows(), &facts(3.25, &e, &run));
        for id in ["d-model", "o-reaper", "r-old", "t-pull", "u-web"] {
            assert!(!p.start.contains(&id.to_string()), "{id}");
        }
        assert_eq!(p.on_demand, vec!["d-model"]);
        assert_eq!(p.adopt, vec!["u-web"]);
    }

    #[test]
    fn stop_order_is_the_start_order_reversed_and_stable() {
        let rs = [n("a", "server", "core", &[]), n("b", "server", "core", &["a"]), n("c", "server", "core", &["b", "outside"]), n("x", "server", "core", &[]), n("y", "server", "core", &["a"])];
        let refs: Vec<&Row> = rs.iter().collect();
        let (order, stuck) = stop_order(&refs);
        // start order: a b c x y (each first-ready in input order); stop = reversed
        assert_eq!(order, vec!["y", "x", "c", "b", "a"]);
        assert!(stuck.is_empty());
        let pos = |id: &str| order.iter().position(|x| x == id).unwrap();
        for r in &rs {
            for d in r.after.iter().filter(|d| d.as_str() != "outside") {
                assert!(pos(&r.id) < pos(d), "{} stops before its dep {d}", r.id);
            }
        }
        assert_eq!(stop_order(&[]), (vec![], vec![]));
    }

    #[test]
    fn stop_order_survives_a_cycle_and_reports_it() {
        let rs = [n("a", "server", "core", &[]), n("p", "server", "core", &["q", "a"]), n("q", "server", "core", &["p"]), n("r", "server", "core", &["q"]), n("s", "server", "core", &["s"])];
        let refs: Vec<&Row> = rs.iter().collect();
        let (order, stuck) = stop_order(&refs);
        assert_eq!(stuck, vec!["p", "q", "r", "s"], "on a cycle, behind one, or after itself");
        assert_eq!(order, vec!["p", "q", "r", "s", "a"], "stuck rows first in input order, then the ordered rows");
    }

    #[test]
    fn a_manual_row_is_not_planned_the_same_row_as_launchd_is() {
        let mut m = n("m-board", "server", "core", &[]);
        m.managed = "manual".into();
        let (e, e2) = (set(&[]), set(&[]));
        assert!(plan_boot(&[m.clone()], &facts(3.0, &e, &e2)).start.is_empty());
        m.managed = "launchd".into();
        assert_eq!(plan_boot(&[m], &facts(3.0, &e, &e2)).start, vec!["m-board"]);
    }
}
