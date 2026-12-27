//! The registry as the Rust Bold sees it: the registry document (docs/parts/supervisor.md; normalized rows
//! of every tree), plus THE ONE RULE (canAct / launchdConflict). Pure, except
//! `launchd_loaded`, which runs the only launchctl verb this crate ever runs: read-only `list`.
//!
//! THE ONE RULE: Bold acts on a row only when the registry
//! says `managed: 'sup'` for its own tree, and the row is live and not `outside`. A launchd-managed
//! row is never started, stopped or signalled, whatever a socket request asks. And a sup row is not
//! started while launchd still has its label loaded (the migration window).

use crate::json::{self, Value};
use bold_proto::exec::Outcome;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub minute: Option<i32>,
    pub hour: Option<i32>,
    pub day: Option<i32>,
    pub weekday: Option<i32>,
    pub month: Option<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    pub every: Option<u64>,
    pub at: Vec<Slot>,
    pub jitter_s: u64,
    pub catch_up: bool,
}

/// A probe (`ready`, `health`): TCP connect to `port`, HTTP GET of `http` on it, or a command.
#[derive(Clone, Debug, PartialEq)]
pub struct Ready {
    /// 0 for a cmd probe.
    pub port: u16,
    pub http: Option<String>,
    pub host: String,
    /// tcp/http `ready`: how long the ready wait lasts (default 60; then `run::READY_LATE_EVERY`). cmd: the limit of ONE run, after
    /// which the command is killed and the run fails (default 10).
    pub timeout_s: f64,
    /// `cmd`: the argv of a command probe; exit 0 = pass. Empty for a tcp/http probe.
    pub cmd: Vec<String>,
    /// `everyS`: seconds between two runs of a cmd probe (default 1 for `ready`, 30 for `health`).
    pub every_s: f64,
    /// A cmd probe's env: the row's own temp and cache dirs (`PROBE_ENV`, when the row's env names them), so a probe
    /// in the row's profile writes where the row may.
    pub env: Vec<(String, String)>,
    /// A cmd probe runs as the row's user (`user`, `group`): the probe is the row's code too, and a root supervisor
    /// must not run it as root. None: the supervisor's own uid.
    pub cred: Option<(u32, u32)>,
}

/// The keys of a row's env a cmd probe gets too (helperd gives a sandboxed row its own `TMPDIR` and cache dir).
pub const PROBE_ENV: [&str; 2] = ["TMPDIR", "XDG_CACHE_HOME"];

pub const CMD_TIMEOUT_S: f64 = 10.0;
pub const CMD_EVERY_S: f64 = 30.0;
pub const CMD_READY_EVERY_S: f64 = 1.0;
/// How long a cmd `ready` probe runs every `everyS` (its timeoutS is the limit of one run); then `run::READY_LATE_EVERY`.
pub const CMD_READY_WAIT_S: f64 = 60.0;

/// `ready` / `health`: absent = None; `{port, http?, host?, timeoutS?}` (no port = None, as before);
/// `{cmd:[..], timeoutS?, everyS?}`. A malformed cmd form is an error (Registry::parse names the row).
pub fn parse_probe(v: &Value, key: &str) -> Result<Option<Ready>, String> {
    let r = match v.field(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(r) => r,
    };
    let Some(c) = r.field("cmd") else {
        return Ok(r.field("port").and_then(Value::as_i64).map(|port| Ready {
            port: port as u16,
            http: r.str_of("http"),
            host: r.str_of("host").unwrap_or_else(|| "127.0.0.1".into()),
            timeout_s: r.num_of("timeoutS").unwrap_or(60.0),
            cmd: vec![],
            every_s: CMD_EVERY_S,
            env: vec![],
            cred: None,
        }));
    };
    let bad = |why: &str| Err(format!("{key}.{why}"));
    if r.field("port").is_some() || r.field("http").is_some() {
        return bad("cmd cannot be combined with port or http");
    }
    let argv: Vec<String> = match c.as_arr() {
        Some(a) if !a.is_empty() && a.iter().all(|x| x.as_str().is_some_and(|s| !s.is_empty())) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => return bad("cmd must be a non-empty array of non-empty strings"),
    };
    let num = |k: &str, def: f64, lo: f64, hi: f64| match r.field(k) {
        None | Some(Value::Null) => Ok(def),
        Some(x) => match x.as_f64() {
            Some(n) if (lo..=hi).contains(&n) => Ok(n),
            _ => Err(format!("{key}.{k} {} is not a number from {lo} to {hi}", json::to_string(x))),
        },
    };
    let every_def = if key == "ready" { CMD_READY_EVERY_S } else { CMD_EVERY_S };
    let env = v
        .field("env")
        .and_then(Value::as_obj)
        .map(|o| o.iter().filter(|(k, _)| PROBE_ENV.contains(&k.as_str())).filter_map(|(k, x)| Some((k.clone(), x.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    Ok(Some(Ready { port: 0, http: None, host: "127.0.0.1".into(), timeout_s: num("timeoutS", CMD_TIMEOUT_S, 0.1, 3600.0)?, cmd: argv, every_s: num("everyS", every_def, 0.1, 86_400.0)?, env, cred: parse_user(v).ok().flatten() }))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub tree: String,
    pub kind: String,
    pub tier: String,
    pub managed: String,
    pub expect: String,
    pub outside: Option<String>,
    pub label: Option<String>,
    pub port: Option<u16>,
    pub bind: String,
    pub run: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
    pub after: Vec<String>,
    /// `ready`: the probe s6 waits on. Kept for a server row only (a timer's `ready` is dropped when it parses), so
    /// the notification-fd file, the run's probe and every ready wait read this one field.
    pub ready: Option<Ready>,
    /// `health`: the probe run while the row is up; three failures in a row restart it. None = the
    /// `ready` probe when it is http (the old rule), else no health probe.
    pub health: Option<Ready>,
    pub on_demand_idle_min: Option<f64>,
    pub restart_max: u32,
    pub restart_window_min: f64,
    /// `restart.coolOffMin`: after `restart_max` failures in the window, wait this long and try
    /// again instead of giving up (backoff.rs). None = give up (`failed`), the default.
    pub restart_cool_off_min: Option<f64>,
    pub log_cap_mb: f64,
    pub schedule: Option<Schedule>,
    pub rss_cap_mb: Option<f64>,
    /// TCC: start the service as its OWN responsible process (step 4), as launchd does. Opt-in,
    /// default false (decided 2026-12-13): the call is a private SPI, and with it on by default one
    /// macOS change would stop every row (exit 78). Set `disclaim: true` only for a TCC-bound row.
    pub disclaim: bool,
    /// Seconds from a stop's SIGTERM to s6's SIGKILL (`stopGraceS`, the service dir's
    /// timeout-kill). Default `DEFAULT_STOP_GRACE_S`; 0 = never SIGKILL.
    pub stop_grace_s: f64,
    /// `priority`: `control`, `critical`, `normal` (the default) or `background` (guard.rs, docs/parts/guard.md). It sets
    /// the child's nice value and disk I/O policy at spawn and its place in the memory shed order.
    pub priority: crate::guard::Priority,
    /// `limits.nofile` and `limits.nproc`: the child's RLIMIT_NOFILE and RLIMIT_NPROC (soft = hard), set at spawn.
    /// None = the guard defaults.
    pub nofile: Option<u64>,
    pub nproc: Option<u64>,
    /// `writeBudgetGbDay`: the row's disk-write budget per UTC day. None = the guard default.
    pub write_budget_gb_day: Option<f64>,
    /// `pcontrolKill` (default false): start a `normal` row under `taskpolicy -P kill` too. A `background` row always is.
    /// Under a low-swap emergency the kernel may then SIGKILL the row's main process (docs/history/resource-guard-full.md, "pcontrol").
    /// `true` on a `critical` row is a row error.
    pub pcontrol_kill: bool,
    /// `user` and `group` (`parse_user`): the uid and gid `bold-sup run` drops to before the exec. A root supervisor
    /// only (or the supervisor's own uid). None = the supervisor's uid.
    pub cred: Option<(u32, u32)>,
}

impl Row {
    /// Would `bold-sup run` start the same process for `other`: the command, its environment, folder, user and TCC claim, server
    /// or timer (`finish` reads that), and whether a ready probe runs beside it (`notification-fd` waits for it)? A changed
    /// limit, schedule, tier or probe command is no reason to keep a service down.
    pub fn same_process(&self, other: &Row) -> bool {
        let how = |r: &Row| (r.cred, r.disclaim, r.is_timer(), r.ready.is_some());
        (&self.run, &self.env, &self.cwd, how(self)) == (&other.run, &other.env, &other.cwd, how(other))
    }
}

pub const DEFAULT_STOP_GRACE_S: f64 = 30.0;

/// `user` and `group`: the uid and gid the row runs as (`docs/parts/supervisor.md`, "Where it runs, and as whom").
/// Both absent: None, the supervisor's own uid. One without the other, a value that is not a whole number from 1 to
/// 4294967294, uid 0 or gid 0 (root and wheel), 4294967295 (to `setuid` and `setgid` on macOS, -1 means "no
/// change", so the row would stay root), or `disclaim: true` with a user is an error for the row (a row with a user is
/// an app's, and an app row does not leave BoldOS's TCC responsibility: no app grant asks for it).
pub fn parse_user(v: &Value) -> Result<Option<(u32, u32)>, String> {
    let id = |k: &str| match v.field(k) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => match x.as_f64() {
            Some(n) if n.fract() == 0.0 && (1.0..f64::from(u32::MAX)).contains(&n) => Ok(Some(n as u32)),
            _ => Err(format!("{k} {} is not a whole number from 1 to {} (0 is root, -1 is no change)", json::to_string(x), u32::MAX - 1)),
        },
    };
    match (id("user")?, id("group")?) {
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err("user and group go together".into()),
        (Some(_), Some(_)) if v.field("disclaim").and_then(Value::as_bool) == Some(true) => Err("disclaim cannot be combined with user".into()),
        (Some(u), Some(g)) => Ok(Some((u, g))),
    }
}
impl Row {
    pub fn is_live(&self) -> bool {
        self.expect != "retired"
    }
    pub fn is_server(&self) -> bool {
        self.kind == "server"
    }
    pub fn is_timer(&self) -> bool {
        self.kind == "timer"
    }
    pub fn on_demand(&self) -> bool {
        self.on_demand_idle_min.is_some()
    }
    /// How long a wait for the row's stop allows it to end: its stop grace, or the default for a row that s6 never kills.
    pub fn grace_s(&self) -> f64 {
        if self.stop_grace_s > 0.0 { self.stop_grace_s } else { DEFAULT_STOP_GRACE_S }
    }
    /// A minimal row for tests: everything else defaulted.
    #[cfg(test)]
    pub fn test(id: &str, kind: &str, tier: &str) -> Row {
        Row {
            id: id.into(), tree: "bold".into(), kind: kind.into(), tier: tier.into(), managed: "sup".into(),
            expect: "up".into(), outside: None, label: Some(format!("{}.{id}", crate::ctx::DEFAULT_NAMESPACE)), port: None, bind: "none".into(),
            run: vec!["bin/x".into()], env: vec![], cwd: None, after: vec![], ready: None, health: None, on_demand_idle_min: None,
            restart_max: 5, restart_window_min: 10.0, restart_cool_off_min: None, log_cap_mb: 64.0, schedule: None, rss_cap_mb: None, disclaim: false, stop_grace_s: DEFAULT_STOP_GRACE_S,
            priority: crate::guard::Priority::Normal, nofile: None, nproc: None, write_budget_gb_day: None, pcontrol_kill: false, cred: None,
        }
    }
}

fn opt_i(v: &Value, k: &str) -> Option<i32> {
    v.field(k).and_then(super::json::Value::as_i64).map(|x| x as i32)
}

fn schedule_from(v: &Value) -> Option<Schedule> {
    let every = v.field("every").and_then(super::json::Value::as_i64).filter(|x| *x > 0).map(|x| x as u64);
    let at: Vec<Slot> = v
        .field("at")
        .and_then(|a| a.as_arr())
        .map(|a| {
            a.iter()
                .map(|s| Slot { minute: opt_i(s, "Minute"), hour: opt_i(s, "Hour"), day: opt_i(s, "Day"), weekday: opt_i(s, "Weekday"), month: opt_i(s, "Month") })
                .collect()
        })
        .unwrap_or_default();
    if every.is_none() && at.is_empty() {
        return None;
    }
    // Same default as registry.mjs defaultJitterS, in case a row arrives un-normalized.
    let jitter_s = v.field("jitterS").and_then(super::json::Value::as_i64).map_or_else(|| 60.min(every.unwrap_or(600) / 10), |x| x.max(0) as u64);
    Some(Schedule { every, at, jitter_s, catch_up: v.field("catchUp").and_then(super::json::Value::as_bool).unwrap_or(false) })
}

pub fn row_from(v: &Value) -> Option<Row> {
    let id = v.str_of("id")?;
    let restart = v.field("restart");
    Some(Row {
        tree: v.str_of("tree").unwrap_or_else(|| "bold".into()),
        kind: v.str_of("kind").unwrap_or_default(),
        tier: v.str_of("tier").unwrap_or_default(),
        managed: v.str_of("managed").unwrap_or_else(|| "launchd".into()),
        expect: v.str_of("expect").unwrap_or_default(),
        outside: v.str_of("outside"),
        label: v.str_of("label"),
        port: v.field("port").and_then(super::json::Value::as_i64).map(|p| p as u16),
        bind: v.str_of("bind").unwrap_or_else(|| "none".into()),
        run: v.field("run").and_then(|a| a.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
        env: v
            .field("env")
            .and_then(|o| o.as_obj())
            .map(|o| {
                o.iter()
                    .map(|(k, x)| (k.clone(), match x { Value::Str(s) => s.clone(), other => json::to_string(other) }))
                    .collect()
            })
            .unwrap_or_default(),
        cwd: v.str_of("cwd"),
        after: v.field("after").and_then(|a| a.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
        // A bad probe is reported by Registry::parse; the row keeps no probe.
        ready: parse_probe(v, "ready").ok().flatten().filter(|_| v.str_of("kind").as_deref() == Some("server")),
        health: parse_probe(v, "health").ok().flatten(),
        on_demand_idle_min: v.field("onDemand").map(|o| o.num_of("idleMin").unwrap_or(0.0)),
        restart_max: restart.and_then(|r| r.num_of("max")).unwrap_or(5.0) as u32,
        restart_window_min: restart.and_then(|r| r.num_of("windowMin")).unwrap_or(10.0),
        restart_cool_off_min: restart.and_then(|r| r.num_of("coolOffMin")).filter(|m| *m > 0.0),
        log_cap_mb: v.field("log").and_then(|l| l.num_of("capMb")).unwrap_or(64.0),
        schedule: v.field("schedule").and_then(schedule_from),
        rss_cap_mb: v.num_of("rssCapMb"),
        disclaim: v.field("disclaim").and_then(super::json::Value::as_bool).unwrap_or(false),
        stop_grace_s: v.num_of("stopGraceS").filter(|g| *g >= 0.0).unwrap_or(DEFAULT_STOP_GRACE_S),
        // A bad priority, limit or budget is reported by Registry::parse; the row keeps the default.
        priority: crate::guard::parse_priority(v).unwrap_or_default(),
        nofile: crate::guard::parse_limit(v, "nofile").ok().flatten(),
        nproc: crate::guard::parse_limit(v, "nproc").ok().flatten(),
        write_budget_gb_day: crate::guard::parse_budget(v).ok().flatten(),
        pcontrol_kill: crate::guard::parse_pcontrol(v).ok().unwrap_or(false),
        // A bad user is reported by Registry::parse; the row keeps none, and `bold-sup run` refuses it (a bad id).
        cred: parse_user(v).ok().flatten(),
        id,
    })
}

#[derive(Clone, Debug, Default)]
pub struct Registry {
    pub rows: Vec<Row>,
    pub errors: Vec<String>,
}

impl Registry {
    pub fn parse(src: &str) -> Result<Registry, String> {
        let doc = json::parse(src)?;
        if doc.num_of("format") != Some(1.0) {
            return Err("registry export: unknown format (want 1)".into());
        }
        let rows = doc.field("rows").and_then(|r| r.as_arr()).ok_or("registry export: no rows")?;
        let mut errors: Vec<String> = doc.field("errors").and_then(|e| e.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        // Rust-side parse errors join the export's: "<id>: …", so bad_ids() keeps Bold off the row
        // and `bold run` refuses it (exit 78), exactly as for a registry.mjs validation error.
        for r in rows {
            let Some(id) = r.str_of("id") else { continue };
            let guard = [crate::guard::parse_priority(r).err(), crate::guard::parse_limit(r, "nofile").err(), crate::guard::parse_limit(r, "nproc").err(), crate::guard::parse_budget(r).err(), crate::guard::parse_pcontrol(r).err()];
            for e in [parse_probe(r, "ready").err(), parse_probe(r, "health").err(), parse_user(r).err()].into_iter().chain(guard).flatten() {
                errors.push(format!("{id}: {e}"));
            }
        }
        Ok(Registry { rows: rows.iter().filter_map(row_from).collect(), errors })
    }
    /// A row with no `label` gets `{namespace}.{id}`.
    pub fn with_namespace(mut self, namespace: &str) -> Registry {
        for r in &mut self.rows {
            if r.label.is_none() {
                r.label = Some(format!("{namespace}.{}", r.id));
            }
        }
        self
    }
    pub fn get(&self, id: &str) -> Option<&Row> {
        self.rows.iter().find(|r| r.id == id)
    }
    /// Ids named by a validation error ("<id>: …"); the Node daemon skipped these too.
    pub fn bad_ids(&self) -> HashSet<String> {
        self.errors.iter().filter_map(|e| e.split(':').next()).map(|s| s.trim().to_string()).collect()
    }
    /// The rows this tree's Bold may act on (canAct ok and not named by a validation error).
    pub fn mine(&self, tree: &str) -> Vec<Row> {
        let bad = self.bad_ids();
        self.rows.iter().filter(|r| can_act(Some(r), tree).is_ok() && !bad.contains(&r.id)).cloned().collect()
    }
}

/// May Bold act on this row at all? Same order and words as proto.mjs canAct.
pub fn can_act(row: Option<&Row>, tree: &str) -> Result<(), String> {
    let r = row.ok_or("no such registry id")?;
    if r.tree != tree {
        return Err(format!("row is in the {} tree, not {}", r.tree, tree));
    }
    if !r.is_live() {
        return Err("row is retired".into());
    }
    if let Some(o) = &r.outside {
        return Err(format!("outside the supervisor: {o}"));
    }
    if r.managed != "sup" {
        return Err(format!("managed by {}; bold-sup never touches it", r.managed));
    }
    if r.run.is_empty() {
        return Err("no run argv".into());
    }
    if tree == bold_proto::paths::APPS_TREE {
        apps_row(r)?;
    }
    Ok(())
}

/// The apps tree (`co.boldos.appsupd`) runs as root and runs only app rows, so each one must run as a pool user
/// (`bold_proto::paths::ID_MIN..=ID_MAX`, group `POOL_GID`): a row with no user, or another, would run the vendor's
/// code as root or as a role account. And it may use nothing that root does for the row on the row's word: no on-demand
/// idle clock (its file is root's). Nor may it name the tailnet: an app is on loopback.
pub fn apps_row(r: &Row) -> Result<(), String> {
    use bold_proto::paths::{ID_MAX, ID_MIN, POOL_GID};
    match r.cred {
        None => return Err("every row of the apps tree names a user and a group".into()),
        Some((u, g)) if !(ID_MIN..=ID_MAX).contains(&u) || g != POOL_GID => {
            return Err(format!("an apps row runs as a pool user ({ID_MIN}-{ID_MAX}, group {POOL_GID}), not {u}:{g}"))
        }
        Some(_) => {}
    }
    if r.bind == "tailnet" {
        return Err("an apps row may not bind the tailnet".into());
    }
    if r.on_demand() {
        return Err("an apps row may not be on demand".into());
    }
    Ok(())
}

/// The uid and gid a row runs as, checked against the supervisor's own (effective uid and gid): a root supervisor may
/// run a row as any user, any other only as itself (a personal tree, the tests). `Err`: the row is refused (exit 78),
/// never started as the supervisor instead.
pub fn run_as(row: &Row, (own_uid, own_gid): (u32, u32)) -> Result<Option<(u32, u32)>, String> {
    match row.cred {
        Some((uid, gid)) if own_uid != 0 && (uid, gid) != (own_uid, own_gid) => {
            Err(format!("the row runs as {uid}:{gid}; a supervisor that is not root ({own_uid}:{own_gid}) cannot switch to it"))
        }
        c => Ok(c),
    }
}

/// A sup row whose launchd label is still loaded must not be started (the migration window).
pub fn launchd_conflict(row: &Row, loaded: &HashSet<String>) -> Option<String> {
    let label = row.label.as_ref()?;
    if !loaded.contains(label) {
        return None;
    }
    Some(format!("launchd still has {label} loaded; boot it out first (`launchctl bootout gui/<uid>/{label}`, or `system/{label}` for a daemon), then start {} again", row.id))
}

/// Parse `launchctl list` output (PID\tStatus\tLabel) into the set of loaded labels.
pub fn parse_launchctl_list(out: &str) -> HashSet<String> {
    out.lines().skip(1).filter_map(|l| l.split('\t').nth(2)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// The labels launchd has loaded in this gui domain. `BOLD_TEST_LAUNCHD_LOADED` stands in for
/// `launchctl list` in the integration test. `list` is read-only and is the ONLY launchctl verb
/// anything in boldos runs; the argv is fixed here, never built from input.
pub fn launchd_loaded() -> HashSet<String> {
    if let Ok(fake) = std::env::var("BOLD_TEST_LAUNCHD_LOADED") {
        return fake.split(',').filter(|s| !s.is_empty()).map(String::from).collect();
    }
    // Bounded: a wedged gui domain (launchd gui/501 wedge, 2026-09-15) must not stall Bold.
    loaded_from(|| {
        let mut c = std::process::Command::new("/bin/launchctl");
        c.arg("list");
        output_within(c, std::time::Duration::from_secs(10))
    })
}

/// The labels in the answer of `ask`. No answer is an empty set: it stops no start. Of an answer that did not come whole,
/// the full lines count, and it is asked for once more.
fn loaded_from(mut ask: impl FnMut() -> Option<Outcome>) -> HashSet<String> {
    let mut all = HashSet::new();
    for _ in 0..2 {
        let Some(o) = ask().filter(Outcome::success) else { break };
        all.extend(parse_launchctl_list(o.full_lines()));
        if !o.stdout_cut {
            break;
        }
    }
    all
}

/// Run a command with stdout/stderr captured, killing it after `limit` (`bold_proto::exec::run`).
/// None when it could not run or timed out.
pub fn output_within(c: std::process::Command, limit: std::time::Duration) -> Option<Outcome> {
    let o = bold_proto::exec::run(c, limit, bold_proto::exec::Opts::default());
    (o.spawn_error.is_none() && !o.timed_out).then_some(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_process_is_about_how_a_row_starts() {
        let row = |more: &str| {
            let doc = format!(r#"{{"format":1,"rows":[{{"id":"a","tree":"bold","kind":"server","tier":"useful","managed":"sup","expect":"up","run":["x"]{more}}}]}}"#);
            Registry::parse(&doc).unwrap().get("a").unwrap().clone()
        };
        let old = row("");
        for other in [r#","disclaim":true"#, r#","env":{"A":"1"}"#, r#","cwd":"/tmp""#, r#","user":901,"group":901"#, r#","ready":{"port":80}"#] {
            assert!(!old.same_process(&row(other)), "{other}");
        }
        let mut timer = old.clone();
        timer.kind = "timer".into();
        assert!(!old.same_process(&timer));
        // Negative controls: these do not change how it starts.
        assert!(old.same_process(&row(r#","stopGraceS":5"#)));
        assert!(row(r#","ready":{"port":80}"#).same_process(&row(r#","ready":{"port":81}"#)));
    }

    fn sup() -> Row {
        let mut r = Row::test("wx", "timer", "useful");
        r.schedule = Some(Schedule { every: Some(3600), at: vec![], jitter_s: 0, catch_up: false });
        r
    }

    #[test]
    fn can_act_refuses_launchd_outside_retired_other_tree_and_runless_rows() {
        let r = sup();
        let m = |f: &dyn Fn(&mut Row)| {
            let mut x = r.clone();
            f(&mut x);
            can_act(Some(&x), "bold").unwrap_err()
        };
        assert!(m(&|x| x.managed = "launchd".into()).contains("managed by launchd; bold-sup never touches it"));
        assert!(m(&|x| x.outside = Some("cookie safety".into())).contains("outside the supervisor"));
        assert!(m(&|x| x.expect = "retired".into()).contains("retired"));
        assert!(m(&|x| x.tree = "mes".into()).contains("mes tree"));
        assert!(m(&|x| x.run = vec![]).contains("no run argv"));
        assert_eq!(can_act(None, "bold").unwrap_err(), "no such registry id");
    }

    #[test]
    fn sibling_the_same_row_as_a_live_sup_row_of_this_tree_is_allowed() {
        assert_eq!(can_act(Some(&sup()), "bold"), Ok(()));
        assert!(can_act(Some(&sup()), "mes").is_err(), "the other tree's supervisor refuses it");
    }

    #[test]
    fn launchd_conflict_blocks_only_a_loaded_label() {
        let r = sup();
        let loaded: HashSet<String> = ["co.boldos.wx".to_string()].into();
        let msg = launchd_conflict(&r, &loaded).unwrap();
        assert!(msg.contains("launchd still has co.boldos.wx loaded") && msg.contains("launchctl bootout gui/<uid>/co.boldos.wx") && msg.contains("start wx"));
        assert_eq!(launchd_conflict(&r, &["co.boldos.other".to_string()].into()), None);
        let mut nolabel = r.clone();
        nolabel.label = None;
        assert_eq!(launchd_conflict(&nolabel, &loaded), None);
    }

    #[test]
    fn parses_the_export_and_skips_rows_named_by_errors() {
        let src = r#"{"format":1,"tree":"bold","errors":["bad: timer has no schedule"],"rows":[
          {"id":"a","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"restart":{"max":3,"windowMin":2,"coolOffMin":5},"log":{"capMb":8},
           "ready":{"port":18701,"http":"/h"},"env":{"P":18701,"Q":"~/q"}},
          {"id":"bad","tree":"bold","kind":"timer","tier":"useful","managed":"sup","expect":"on-demand","run":["x"]},
          {"id":"l","tree":"bold","kind":"server","tier":"core","managed":"launchd","expect":"up"},
          {"id":"t","tree":"bold","kind":"timer","tier":"useful","managed":"sup","expect":"on-demand","run":["y"],"schedule":{"every":300},"disclaim":true,"stopGraceS":0},
          {"id":"m","tree":"mes","kind":"server","tier":"core","managed":"sup","expect":"up","run":["z"]}]}"#;
        let reg = Registry::parse(src).unwrap();
        let mine: Vec<String> = reg.mine("bold").into_iter().map(|r| r.id).collect();
        assert_eq!(mine, vec!["a", "t"]);
        let a = reg.get("a").unwrap();
        assert_eq!((a.restart_max, a.restart_window_min, a.log_cap_mb), (3, 2.0, 8.0));
        assert_eq!(a.restart_cool_off_min, Some(5.0));
        assert_eq!(a.ready.as_ref().unwrap().host, "127.0.0.1");
        assert_eq!(a.env, vec![("P".to_string(), "18701".to_string()), ("Q".to_string(), "~/q".to_string())]);
        assert!(!a.disclaim, "an omitted disclaim parses as false (opt-in)");
        assert!(reg.get("t").unwrap().disclaim, "disclaim: true parses as true");
        assert!(!reg.get("m").unwrap().disclaim, "an omitted disclaim parses as false");
        assert_eq!(a.stop_grace_s, DEFAULT_STOP_GRACE_S, "stop grace defaults to 30 s");
        assert_eq!(reg.get("t").unwrap().stop_grace_s, 0.0, "stopGraceS: 0 = never SIGKILL");
        assert_eq!(reg.get("t").unwrap().schedule.as_ref().unwrap().jitter_s, 30, "default jitter = every/10, max 60");
        assert_eq!(reg.mine("mes").len(), 1);
        assert!(Registry::parse(r#"{"format":2,"rows":[]}"#).is_err());
    }

    #[test]
    fn a_critical_row_parses_and_a_kill_mark_on_it_is_a_registry_error() {
        let src = r#"{"format":1,"tree":"bold","errors":[],"rows":[
          {"id":"mes","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"priority":"critical"},
          {"id":"mk","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"priority":"critical","pcontrolKill":true},
          {"id":"nk","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"priority":"normal","pcontrolKill":true}]}"#;
        let reg = Registry::parse(src).unwrap();
        assert_eq!(reg.get("mes").unwrap().priority, crate::guard::Priority::Critical);
        let bad = reg.bad_ids();
        // Negative control: the same flag on a normal row is no error.
        assert!(bad.contains("mk") && !bad.contains("mes") && !bad.contains("nk"), "{:?}", reg.errors);
    }

    #[test]
    fn a_cmd_probe_parses_with_defaults_and_a_bad_one_is_a_registry_error() {
        let src = r#"{"format":1,"tree":"bold","errors":[],"rows":[
          {"id":"c","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],
           "ready":{"cmd":["bin/check","--ready"]},"health":{"cmd":["bin/canary"],"timeoutS":60,"everyS":300}},
          {"id":"h","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"ready":{"port":18701},"health":{"port":18701,"http":"/h"}},
          {"id":"e1","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"health":{"cmd":[]}},
          {"id":"e2","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"ready":{"cmd":["a",""]}},
          {"id":"e3","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"health":{"cmd":["a"],"timeoutS":0}},
          {"id":"e4","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"health":{"cmd":["a"],"everyS":"5"}},
          {"id":"e5","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"health":{"cmd":["a"],"port":1}},
          {"id":"e6","tree":"bold","kind":"server","tier":"core","managed":"sup","expect":"up","run":["x"],"health":{"cmd":"a"}}]}"#;
        let reg = Registry::parse(src).unwrap();
        let c = reg.get("c").unwrap();
        let r = c.ready.as_ref().unwrap();
        assert_eq!((r.cmd.clone(), r.timeout_s, r.every_s, r.port), (vec!["bin/check".to_string(), "--ready".into()], CMD_TIMEOUT_S, CMD_READY_EVERY_S, 0));
        let h = c.health.as_ref().unwrap();
        assert_eq!((h.timeout_s, h.every_s), (60.0, 300.0));
        let hh = reg.get("h").unwrap().health.as_ref().unwrap();
        assert_eq!((hh.port, hh.http.as_deref(), hh.cmd.is_empty()), (18701, Some("/h"), true));
        let mine: Vec<String> = reg.mine("bold").into_iter().map(|r| r.id).collect();
        assert_eq!(mine, vec!["c", "h"], "{:?}", reg.errors);
        assert_eq!(reg.errors.len(), 6, "{:?}", reg.errors);
        assert!(reg.errors.iter().any(|e| e == "e1: health.cmd must be a non-empty array of non-empty strings"), "{:?}", reg.errors);
        assert!(reg.errors.iter().any(|e| e.starts_with("e3: health.timeoutS 0 ")), "{:?}", reg.errors);
        assert!(reg.errors.iter().any(|e| e.starts_with("e5: health.cmd cannot be combined")), "{:?}", reg.errors);
        assert!(reg.get("e1").unwrap().health.is_none(), "a bad probe is not kept");
    }

    #[test]
    fn output_within_returns_output_and_kills_a_hung_command() {
        let mut ok = std::process::Command::new("/bin/echo");
        ok.arg("hi");
        let o = output_within(ok, std::time::Duration::from_secs(5)).unwrap();
        assert!(o.whole() && o.stdout == "hi\n" && o.stderr.is_empty(), "{o:?}");
        let mut hung = std::process::Command::new("/bin/sleep");
        hung.arg("30");
        let t = std::time::Instant::now();
        assert!(output_within(hung, std::time::Duration::from_millis(300)).is_none());
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    /// A part of `launchctl list`: asked once more, and what each part says in full lines counts. No answer stops no start.
    #[test]
    fn a_part_of_the_launchctl_list_is_asked_for_once_more() {
        let list = |text: &str, cut: bool| Some(Outcome { code: Some(0), stdout: format!("PID\tStatus\tLabel\n{text}"), stdout_cut: cut, ..Default::default() });
        let set = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<HashSet<_>>();
        let run = |answers: Vec<Option<Outcome>>| {
            let (mut asked, mut it) = (0, answers.into_iter());
            let got = loaded_from(|| {
                asked += 1;
                it.next().unwrap()
            });
            (got, asked)
        };
        assert_eq!(run(vec![list("-\t0\ta\n-\t0\tb\n", false)]), (set(&["a", "b"]), 1));
        assert_eq!(run(vec![list("-\t0\ta\n-\t0\tco.bo", true), list("-\t0\ta\n-\t0\tco.boldos\n", false)]), (set(&["a", "co.boldos"]), 2));
        assert_eq!(run(vec![list("-\t0\ta\n", true), None]), (set(&["a"]), 2));
        assert_eq!(run(vec![None]), (set(&[]), 1));
    }

    /// `user` and `group` (docs/parts/supervisor.md, "Row fields"): both or neither, whole numbers from 1, never root,
    /// never with disclaim; a bad one is an error that keeps the supervisor off the row, and a cmd probe gets the same.
    #[test]
    fn a_row_user_parses_and_a_bad_one_is_a_registry_error() {
        let row = |extra: &str| json::parse(&format!(r#"{{"id":"x","kind":"server","run":["x"]{extra}}}"#)).unwrap();
        assert_eq!(parse_user(&row("")), Ok(None));
        assert_eq!(parse_user(&row(r#","user":901,"group":4294967294"#)), Ok(Some((901, 4_294_967_294))));
        for bad in [r#","user":4294967295,"group":1"#, r#","user":1,"group":4294967295"#, r#","user":901"#, r#","group":901"#, r#","user":0,"group":1"#, r#","user":1,"group":0"#, r#","user":-1,"group":1"#, r#","user":1.5,"group":1"#, r#","user":"901","group":1"#, r#","user":4294967296,"group":1"#, r#","user":901,"group":1,"disclaim":true"#] {
            assert!(parse_user(&row(bad)).is_err(), "{bad}");
            assert_eq!(row_from(&row(bad)).unwrap().cred, None, "{bad}");
        }
        let r = row_from(&row(r#","user":901,"group":1,"ready":{"cmd":["/usr/bin/true"]},"health":{"port":1}"#)).unwrap();
        assert_eq!(r.cred, Some((901, 1)));
        assert_eq!(r.ready.unwrap().cred, Some((901, 1)), "a cmd probe runs as the row's user");
        let src = r#"{"format":1,"rows":[
          {"id":"ok","tree":"apps","managed":"sup","run":["x"],"user":901,"group":4294967294},
          {"id":"half","tree":"apps","managed":"sup","run":["x"],"user":901}]}"#;
        let reg = Registry::parse(src).unwrap();
        assert!(reg.errors.iter().any(|e| e == "half: user and group go together"), "{:?}", reg.errors);
        let mine: Vec<String> = reg.mine("apps").into_iter().map(|r| r.id).collect();
        assert_eq!(mine, vec!["ok"]);
    }

    /// The apps tree runs only rows with a user (its supervisor is root); a supervisor that is not root runs a row as
    /// its own uid only.
    #[test]
    fn the_apps_tree_needs_a_user_and_only_root_switches_to_another() {
        use bold_proto::paths::POOL_GID;
        let mut r = sup();
        r.tree = "apps".into();
        assert!(can_act(Some(&r), "apps").unwrap_err().contains("names a user"));
        r.cred = Some((901, POOL_GID));
        assert_eq!(can_act(Some(&r), "apps"), Ok(()));
        // Not a pool user, not the pool group: refused in this tree.
        for c in [(501, POOL_GID), (899, POOL_GID), (1000, POOL_GID), (901, 0), (901, 20)] {
            r.cred = Some(c);
            assert!(can_act(Some(&r), "apps").unwrap_err().contains("pool user"), "{c:?}");
        }
        r.cred = Some((901, POOL_GID));
        for (f, why) in [
            (&(|x: &mut Row| x.bind = "tailnet".into()) as &dyn Fn(&mut Row), "tailnet"),
            (&|x: &mut Row| x.on_demand_idle_min = Some(5.0), "on demand"),
        ] {
            let mut x = r.clone();
            f(&mut x);
            assert!(can_act(Some(&x), "apps").unwrap_err().contains(why), "{why}");
        }
        assert_eq!(run_as(&r, (0, 0)), Ok(Some((901, POOL_GID))), "root switches to any user");
        assert_eq!(run_as(&r, (901, POOL_GID)), Ok(Some((901, POOL_GID))), "a supervisor runs a row as its own ids");
        assert!(run_as(&r, (902, POOL_GID)).unwrap_err().contains("cannot switch"));
        assert!(run_as(&r, (901, 20)).unwrap_err().contains("cannot switch"), "the gid counts too");
        r.cred = None;
        assert_eq!(run_as(&r, (902, 20)), Ok(None));
        r.tree = "bold".into();
        assert_eq!(can_act(Some(&r), "bold"), Ok(()), "the main tree's rows need no user");
    }

    #[test]
    fn launchctl_list_parse() {
        let out = "PID\tStatus\tLabel\n123\t0\tco.boldos.a\n-\t78\tco.boldos.supd\n";
        let s = parse_launchctl_list(out);
        assert!(s.contains("co.boldos.a") && s.contains("co.boldos.supd") && s.len() == 2);
    }
}
