//! The release layout and the update switch's journal as others read it (`docs/roadmap.md`, milestone 1b): the
//! release tree (`releases/`, `current`, `previous`, `anchor/`), the switch's state directory, the open switch, and
//! a person's requested stop during it (`record_stop`, from `svc.stop` and `app.stop`). The switch engine that
//! writes all this is `switch.rs`, which re-exports these names.

use crate::deadman;
use crate::feed::Version;
use crate::store::ni;
use crate::{Config, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::now_ms;
use std::path::{Path, PathBuf};

/// The launchd namespace (`bold_proto::paths::NAMESPACE`). The pkg moves a Mac from the old one (`postinstall`,
/// `migrate_namespace`), never the update switch (`preinstall` refuses).
pub use bold_proto::paths::NAMESPACE;

/// One supervisor row as `bold-sup status --json` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub pid: Option<u32>,
    pub exe: Option<String>,
    /// The supervisor's verdict (`running`, `stopped`, `failed`, ...), when it gave one.
    pub state: Option<String>,
    /// `userStopped`: a person stopped it, and the supervisor keeps it stopped.
    pub user_stopped: bool,
    /// `drained`: an owner's `bold-sup drain` holds it stopped.
    pub drained: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// To a higher version; red health marks it bad.
    #[default]
    Update,
    /// `update.rollback` to `previous`: no version gate, and red health marks nothing bad.
    Rollback,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Update => "update",
            Mode::Rollback => "rollback",
        }
    }
}

// ── the release tree ────────────────────────────────────────────────────────────────────────────

pub fn releases(cfg: &Config) -> PathBuf {
    cfg.boldos_root.join("releases")
}

pub fn anchor(cfg: &Config) -> PathBuf {
    cfg.boldos_root.join("anchor")
}

/// Where `current` or `previous` points, as written: `releases/<version>`.
pub fn target_of(cfg: &Config, link: &str) -> Option<String> {
    std::fs::read_link(cfg.boldos_root.join(link))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

pub fn version_of_target(t: &str) -> Option<Version> {
    Version::parse(t.strip_prefix("releases/")?)
}

/// The installed version: the name `current` points at.
pub fn installed(cfg: &Config) -> Option<Version> {
    version_of_target(&target_of(cfg, "current")?)
}

// ── the journal ─────────────────────────────────────────────────────────────────────────────────

pub fn dir(cfg: &Config) -> PathBuf {
    cfg.state.join("update")
}

pub fn journal_dir(cfg: &Config) -> PathBuf {
    dir(cfg).join("journal")
}

pub fn deadman_dir(cfg: &Config, txn: &str) -> PathBuf {
    dir(cfg).join("deadman").join(txn)
}

// ── operator intent during the switch ───────────────────────────────────────────────────────────

/// `<deadman>/operator.jsonl`: one line `{row, verb, uid, at_ms}` for each row a person stopped with `svc.stop`
/// or `app.stop` while the switch was open. Health accepts such a row when it reads exactly `stopped`. It lives
/// in the switch's own directory, so it survives a reboot and a resume and goes when the switch is forgotten.
pub fn operator_path(cfg: &Config, txn: &str) -> PathBuf {
    deadman_dir(cfg, txn).join("operator.jsonl")
}

/// The switch a requested stop is recorded against: open, not committed, not rolling back.
pub fn excusable_switch(cfg: &Config) -> Option<Open> {
    open_switch(cfg).filter(|o| match o.phase {
        Phase::Planned
        | Phase::Begun
        | Phase::Switched
        | Phase::Healthy
        | Phase::Soaking { .. } => true,
        Phase::Committed | Phase::Back(_) => false,
    })
}

/// Record a requested stop of `rows` against the open switch, before the stop reaches the supervisor, so a
/// health check can never see the stop without its record. Returns the reply's `soak` field, or None when no
/// switch is open. A record that cannot be written gives `excused: false`: the stop still goes on (a stop must
/// work mid-incident), and health counts the row as red.
pub fn record_stop(ctx: &Ctx, verb: &str, rows: &[String], uid: u32) -> Option<Value> {
    let cfg = &ctx.cfg;
    let o = excusable_switch(cfg)?;
    let at = now_ms();
    let mut text = String::new();
    for r in rows {
        text.push_str(&json::to_string(&obj(vec![
            ("row", s(r)),
            ("verb", s(verb)),
            ("uid", ni(i64::from(uid))),
            ("at_ms", ni(at)),
        ])));
        text.push('\n');
    }
    let wrote = append_synced(&operator_path(cfg, &o.txn), &text);
    if let Err(e) = &wrote {
        bold_proto::logeln!("bold-helperd: the soak excuse for {verb} cannot be written: {e}");
    } else {
        for r in rows {
            ctx.event(
                "update.soak_excuse",
                Sev::Warn,
                &format!(
                    "{verb} {r} during update {}: health accepts it stopped",
                    o.to
                ),
                Some(&o.txn),
                obj(vec![
                    ("row", s(r)),
                    ("txn", s(&o.txn)),
                    ("verb", s(verb)),
                    ("uid", ni(i64::from(uid))),
                ]),
                None,
            );
        }
    }
    Some(obj(vec![
        ("txn", s(&o.txn)),
        ("to", s(&o.to)),
        ("rows", arr(rows.iter().map(|r| s(r)).collect())),
        ("excused", b(wrote.is_ok())),
        ("until_ms", o.soak_until().map_or(Value::Null, ni)),
    ]))
}

fn append_synced(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = path.parent() {
        deadman::mkdir_private(d)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// The rows recorded as stopped by a person during switch `txn` (re-read at every health poll).
pub fn requested_stops(cfg: &Config, txn: &str) -> Vec<String> {
    let text = std::fs::read_to_string(operator_path(cfg, txn)).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for l in text.lines() {
        if let Some(r) = json::parse(l).ok().and_then(|v| v.str_of("row")) {
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

/// How far an open switch has come. `Open::apply` makes every transition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Nothing has moved.
    #[default]
    Planned,
    /// The links, the plists, the daemons and the rows are being moved.
    Begun,
    /// All of it moved, and helperd restarts into the new release.
    Switched,
    /// Health-1 passed.
    Healthy,
    Soaking {
        until: i64,
    },
    /// The commit is written down; only the end line is missing.
    Committed,
    /// A rollback has begun. It never goes forward again.
    Back(Rollback),
}

/// A rollback in progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rollback {
    pub why: String,
    pub mark_bad: bool,
    /// Empty: the disk refused the line that began it, so `why` and `mark_bad` are not known from the journal.
    pub by: String,
    /// All that the switch moved was restarted (`rollback-restarts ok`).
    pub restarts_done: bool,
    /// The daemons that the rollback loaded again from their plist or restarted the clean way, to the end
    /// (`rollback-put-back ok`). A later try leaves one alone while it runs from the old release.
    pub put_back: Vec<String>,
    /// The new helperd put things back and restarts into the old one.
    pub self_restart: bool,
    /// The rollback could not point `current` and `previous` back (the last `links-back` line was `fail`), or it
    /// could not put a plist back or bring a moved daemon back (`rollback-incomplete fail`): its error. The switch
    /// stays open, so the next helperd start tries again (2026-12-14).
    pub failed: Option<String>,
}

/// A module or app line that was red when the switch began (the `red_before` list of the `switch begin` line).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RedBefore {
    pub module: String,
    pub check: String,
    pub got: String,
}

/// A switch journal with no `end` line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Open {
    pub txn: String,
    pub path: PathBuf,
    pub mode: Mode,
    pub from: String,
    pub to: String,
    pub old_target: String,
    pub new_target: String,
    pub prev_before: Option<String>,
    pub old_me: Option<u32>,
    pub old_web: Option<u32>,
    pub old_supd: Option<u32>,
    /// Every row as it ran before the switch.
    pub rows: Vec<Row>,
    /// The rows of the root tree that ran before the switch. Empty in a journal from a release that did not write them.
    pub root_rows: Vec<String>,
    /// The module lines that were red before the switch moved anything, judged as `verify` judges them. Health does
    /// not count them against the new release. The red app lines are in it too; only `down_before` reads those. `None`: a journal from a release that took no snapshot, and health
    /// then counts every red line (the old rule, which fails safe).
    pub red_before: Option<Vec<RedBefore>>,
    /// The rows and daemons the switch restarted.
    pub restarted: Vec<String>,
    pub daemons: Vec<String>,
    /// The s6 binaries differ between the two releases, so supd was restarted the clean way.
    pub s6_changed: bool,
    /// Short names (`helperd`, `web`, `supd`) whose plist the switch rewrote (the `plists` step).
    pub plists: Vec<String>,
    pub phase: Phase,
}

impl Open {
    pub fn to_version(&self) -> Option<Version> {
        Version::parse(&self.to)
    }
    /// The rollback, once one has begun.
    pub fn back(&self) -> Option<&Rollback> {
        match &self.phase {
            Phase::Back(r) => Some(r),
            Phase::Planned
            | Phase::Begun
            | Phase::Switched
            | Phase::Healthy
            | Phase::Soaking { .. }
            | Phase::Committed => None,
        }
    }

    /// Take a line of the rollback. With no begin line before it the disk refused that one: the rollback runs all the
    /// same.
    fn going_back(&mut self, change: impl FnOnce(&mut Rollback)) {
        let mut r = self.back().cloned().unwrap_or_else(|| Rollback {
            why: "not known: the journal line that began the rollback was refused".into(),
            ..Rollback::default()
        });
        change(&mut r);
        self.phase = Phase::Back(r);
    }

    pub fn soak_until(&self) -> Option<i64> {
        match self.phase {
            Phase::Soaking { until } => Some(until),
            Phase::Planned
            | Phase::Begun
            | Phase::Switched
            | Phase::Healthy
            | Phase::Committed
            | Phase::Back(_) => None,
        }
    }

    fn forward(&mut self, to: Phase) {
        if self.back().is_none() {
            self.phase = to;
        }
    }

    /// What the switch moved, or was about to: `switch ok`, `switch fail` and `restarts begin` say it.
    fn moved(&mut self, d: &Value, rows: &str) {
        self.restarted = strs(d.field(rows));
        self.daemons = strs(d.field("daemons"));
        self.s6_changed = d.get("s6_changed").and_then(Value::as_bool) == Some(true);
    }

    /// Take one journal line. `parse_open` gives it each line of the file, and the engine each line it writes, also one
    /// that a full disk refused: the copy in memory then knows more than the file.
    pub fn apply(&mut self, step: &str, state: &str, d: &Value) {
        let get = |k: &str| d.str_of(k).unwrap_or_default();
        match (step, state) {
            ("gate", "ok") => {
                self.mode = match get("mode").as_str() {
                    "rollback" => Mode::Rollback,
                    _ => Mode::Update,
                };
                (self.from, self.to) = (get("from"), get("to"));
            }
            ("staged", "ok") => {
                (self.old_target, self.new_target) = (get("old_target"), get("new_target"));
                self.prev_before = d.str_of("prev_before");
            }
            ("plists", _) => self.plists = strs(d.field("changed")),
            ("switch", "begin") => {
                self.old_me = pid_of(d.field("me"));
                self.old_web = pid_of(d.field("web"));
                self.old_supd = pid_of(d.field("supd"));
                self.rows = d
                    .field("rows")
                    .and_then(Value::as_arr)
                    .into_iter()
                    .flatten()
                    .map(|r| Row {
                        id: r.str_of("id").unwrap_or_default(),
                        pid: r.get("pid").and_then(Value::as_i64).map(|p| p as u32),
                        exe: r.str_of("exe"),
                        state: None,
                        user_stopped: false,
                        drained: false,
                    })
                    .collect();
                self.root_rows = strs(d.field("root_rows"));
                self.red_before = d.field("red_before").and_then(Value::as_arr).map(|a| {
                    a.iter()
                        .map(|r| RedBefore {
                            module: r.str_of("module").unwrap_or_default(),
                            check: r.str_of("check").unwrap_or_default(),
                            got: r.str_of("got").unwrap_or_default(),
                        })
                        .collect()
                });
                self.forward(Phase::Begun);
            }
            // The switch's plan, written before its first restart: what a crash before `switch ok` may have moved
            // (2026-12-14 review r3, Astra #14). `switch ok` or `switch fail` later replaces it with what it did.
            ("restarts", "begin") => self.moved(d, "rows"),
            ("switch", "ok") => self.moved(d, "restarted"),
            // A switch cut short: what it had moved is in `partial`, and the rollback must put that back
            // (2026-12-14 review r2, Astra #8: only `switch ok` was read, so the rollback restarted nothing).
            ("switch", "fail") => {
                self.moved(d.field("partial").unwrap_or(&Value::Null), "restarted")
            }
            ("restart", "begin") if get("phase") == "rollback" => {
                self.going_back(|r| r.self_restart = true)
            }
            ("restart", "begin") => self.forward(Phase::Switched),
            ("health-1", "ok") if self.phase == Phase::Switched => self.forward(Phase::Healthy),
            ("soak", "begin") => {
                if let Some(until) = d.get("until_ms").and_then(Value::as_i64) {
                    self.forward(Phase::Soaking { until });
                }
            }
            ("committed", "ok") => self.forward(Phase::Committed),
            ("rollback", "begin") => self.going_back(|r| {
                (r.why, r.by) = (get("why"), get("by"));
                r.mark_bad = d.get("mark_bad").and_then(Value::as_bool) == Some(true);
            }),
            ("rollback-restarts", "ok") => self.going_back(|r| r.restarts_done = true),
            ("rollback-put-back", "ok") => self.going_back(|r| r.put_back.push(get("daemon"))),
            // A plist put back after that: launchd may still hold the other one, so the daemon is loaded again.
            ("plists-restore", _) => {
                let again = strs(d.field("restored"));
                self.going_back(|r| r.put_back.retain(|n| !again.contains(n)));
            }
            ("links-back", "fail") => self.going_back(|r| r.failed = Some(get("why"))),
            ("links-back", "ok") => self.going_back(|r| r.failed = None),
            ("rollback-incomplete", "fail") => self.going_back(|r| {
                // The restarts are looked at again: a job can leave launchd after `rollback-restarts ok`.
                r.restarts_done = false;
                r.failed = Some(format!(
                    "the rollback did not finish: {}",
                    strs(d.field("failed")).join("; ")
                ));
            }),
            _ => {}
        }
    }
}

fn pid_of(v: Option<&Value>) -> Option<u32> {
    v?.get("pid")?.as_i64().map(|p| p as u32)
}

fn strs(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Read a switch journal. `None` when it ended (an `end` line) or holds nothing readable.
pub fn parse_open(text: &str) -> Option<Open> {
    let mut o = Open::default();
    for line in text.lines() {
        let Ok(v) = json::parse(line) else { continue };
        if o.txn.is_empty() {
            o.txn = v.str_of("txn").unwrap_or_default();
        }
        let (step, state) = (v.str_of("step"), v.str_of("state"));
        let step = step.unwrap_or_default();
        if step == "end" {
            return None;
        }
        o.apply(
            &step,
            &state.unwrap_or_default(),
            v.field("detail").unwrap_or(&Value::Null),
        );
    }
    (!o.txn.is_empty()).then_some(o)
}

/// Is it certain that no switch is open? Every journal was read, and each has its `end` line. `open_switch` passes over a
/// journal that it cannot read, so its `None` is not enough to take a switch's safety net away.
pub fn surely_none_open(cfg: &Config) -> bool {
    let ended = |p: &Path| std::fs::read_to_string(p).is_ok_and(|t| parse_open(&t).is_none());
    match std::fs::read_dir(journal_dir(cfg)) {
        Ok(mut files) => files.all(|e| {
            let p = e.map(|e| e.path());
            p.is_ok_and(|p| p.extension().is_none_or(|x| x != "jsonl") || ended(&p))
        }),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// The open switch, if any (at most one: a switch holds the single-flight lock).
pub fn open_switch(cfg: &Config) -> Option<Open> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(journal_dir(cfg))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files.into_iter().find_map(|p| {
        let mut o = parse_open(&std::fs::read_to_string(&p).ok()?)?;
        o.path = p;
        Some(o)
    })
}
