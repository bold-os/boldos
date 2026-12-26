//! A change as a transaction (`docs/history/architecture-v0.1.md` sections 4 and 6): journal, snapshot, apply and verify
//! each module in order, then commit. A red verify or a failed apply rolls back to the snapshot, in reverse
//! order, and checks that the machine reads as it did at the snapshot. The target is always the snapshot,
//! never the module's pre-BoldOS values: a module with a `restore` command is restored with it; a failed
//! first apply otherwise calls `remove`; a failed repair, or a failed apply of a module that an earlier change
//! applied (it has a receipt), runs nothing. The result is `restored` or `partial` (some checks still differ:
//! the journal stays for `boldos timeline` and the state is flagged degraded). Every step goes to the journal
//! (synced) and to the event stream (`txn.step`).
//!
//! A change that holds a `lockout_risk` module arms the dead-man (`deadman.rs`) before its first side
//! effect and, once committed, waits for `confirm` from the class that started it. It keeps the lock until
//! then. No confirm by the deadline: the watcher (or, with helperd down, the LaunchDaemon's sh script) puts
//! the snapshot back and the outcome is `restored` or `partial`. The rollback after a commit never calls
//! `remove`. An armed journal found at start (a restart or a reboot inside the window) is fired at once.

use crate::deadman::{self, Claim};
use crate::expose;
use crate::journal::{self, Journal, OpenJournal, Reach};
use crate::manifest::{self, Cmd, Loaded, Manifest};
use crate::modrun;
use crate::regen::regen;
use crate::status_file;
use crate::store::{self, ni};
use crate::tree::{Budget, Tree};
use crate::{Class, Config, Ctx, Holder};

/// The `status.json` writers and the saved preset live in `status_file.rs`; the old paths stay.
pub use crate::status_file::{
    clear_expose_degraded, read_preset, set_ready, write_expose_degraded,
};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode, VerifyLine};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// `apply <plan>`: each module's `apply` command.
    Apply,
    /// `module.repair <name>`: the module's `repair` command.
    Repair,
    /// `setup.apply`: each selected module's `apply` command, then the decisions are recorded.
    Setup,
}

impl Action {
    pub fn verb(self) -> &'static str {
        match self {
            Action::Apply => "apply",
            Action::Repair => "module.repair",
            Action::Setup => "setup.apply",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Action::Apply => "apply",
            Action::Repair => "repair",
            Action::Setup => "setup",
        }
    }
    fn cmd(self) -> Cmd {
        match self {
            Action::Apply | Action::Setup => Cmd::Apply,
            Action::Repair => Cmd::Repair,
        }
    }
}

/// `t-20261208t220231z-apply-91c2`. Lowercase, so `events --txn <id>` passes the id check.
pub fn new_txn_id(verb: &str) -> std::io::Result<String> {
    Ok(format!(
        "t-{}-{verb}-{}",
        bold_proto::time::fmt_stamp(now_ms()),
        store::short_hex()?
    ))
}

struct Tx<'a> {
    ctx: &'a Ctx,
    j: Journal,
    txn: &'a str,
    /// The first journal write error. A change that cannot be journaled is rolled back.
    err: Option<String>,
}

impl Tx<'_> {
    fn step(
        &mut self,
        (step, state, module): (&str, &str, Option<&str>),
        detail: Value,
        exit: Option<i32>,
    ) {
        // Tests only: `<state>/test-fail-txn-steps` names `<step> <state>` lines that fail as a full disk would.
        let faked = self.ctx.cfg.test_mode
            && std::fs::read_to_string(self.ctx.cfg.state.join("test-fail-txn-steps"))
                .is_ok_and(|t| t.lines().any(|l| l == format!("{step} {state}")));
        let written = if faked {
            Err(std::io::Error::from_raw_os_error(28))
        } else {
            self.j.step(
                (step, state, module),
                self.ctx.mono(),
                now_ms(),
                detail,
                exit,
            )
        };
        if let Err(e) = written {
            self.err.get_or_insert_with(|| e.to_string());
        }
        let sev = match (step, state) {
            ("rolled_back", "fail") => Sev::Error,
            (_, "fail") | ("rolled_back", _) => Sev::Warn,
            _ => Sev::Info,
        };
        let mut data = obj(vec![("step", s(step)), ("state", s(state))]);
        if let Some(m) = module {
            data.set("module", s(m));
        }
        let msg = format!(
            "{step} {state}{}",
            module.map_or(String::new(), |m| format!(" {m}"))
        );
        self.ctx
            .event("txn.step", sev, &msg, Some(self.txn), data, None);
    }
}

fn checks_json(lines: &[VerifyLine]) -> Value {
    arr(lines.iter().map(VerifyLine::to_json).collect())
}

fn internal(msg: &str) -> (ExitCode, Envelope) {
    let mut e = Envelope::new("apply", false);
    e.error = Some(msg.to_string());
    (ExitCode::Internal, e)
}

/// Who started a change, and the dead-man window it asked for.
pub struct Opts {
    pub class: Class,
    pub deadline_s: i64,
    /// Extra arguments for a module's `apply` in a `setup.apply` (the answers: `name`, `filevault`), by module.
    pub setup_args: Vec<(String, Vec<String>)>,
}

impl Opts {
    fn apply_extra(&self, action: Action, module: &str) -> Vec<&str> {
        if action != Action::Setup {
            return Vec::new();
        }
        self.setup_args
            .iter()
            .filter(|(m, _)| m == module)
            .flat_map(|(_, a)| a.iter().map(String::as_str))
            .collect()
    }
}

/// Run one change. The caller holds the lock; when the answer's `data.outcome` is `awaiting_confirm` the
/// caller keeps it (`LockGuard::keep`). Returns the exit code and the envelope.
pub fn run(
    ctx: &Ctx,
    txn: &str,
    action: Action,
    preset: &str,
    mods: &[&Manifest],
    opts: &Opts,
) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let journal = match Journal::create(&ctx.dir("journal"), txn, now_ms(), &cfg.boot) {
        Ok(j) => j,
        Err(e) => return internal(&format!("cannot open the journal: {e}")),
    };
    let mut tx = Tx {
        ctx,
        j: journal,
        txn,
        err: None,
    };
    let names: Vec<Value> = mods.iter().map(|m| s(&m.name)).collect();
    tx.step(
        ("plan", "ok", None),
        obj(vec![
            ("action", s(action.verb())),
            ("preset", s(preset)),
            ("modules", arr(names.clone())),
        ]),
        None,
    );
    tx.step(("staged", "ok", None), obj(vec![]), None);
    tx.step(("snapshot", "begin", None), obj(vec![]), None);
    let baseline: Vec<VerifyLine> = mods
        .iter()
        .flat_map(|m| modrun::verify(cfg, m, preset))
        .collect();
    tx.step(
        ("snapshot", "ok", None),
        obj(vec![("checks", checks_json(&baseline))]),
        None,
    );

    capture(&mut tx, mods, preset);

    // Before the first side effect: a change that could cut off the remote human arms the dead-man, or
    // does not run (fail closed).
    let armed = if mods.iter().any(|m| m.lockout_risk) {
        match arm(&mut tx, mods, preset, &baseline, opts) {
            Ok(deadline_ms) => Some(deadline_ms),
            Err((code, why)) => return refuse_unarmed(&mut tx, action, code, &why),
        }
    } else {
        None
    };

    let mut applied: Vec<&Manifest> = Vec::new();
    let mut passed: Vec<VerifyLine> = Vec::new();
    let mut red: Vec<VerifyLine> = Vec::new();
    for m in mods {
        if tx.err.is_some() {
            break;
        }
        tx.step(("apply", "begin", Some(&m.name)), obj(vec![]), None);
        // Write-ahead: the start rebuilds the applied set from the `apply begin` lines, so a module whose line the
        // disk refused must not run (2026-12-14 review r3, Astra #21: it ran, and a crash then left it out).
        if tx.err.is_some() {
            break;
        }
        // The module counts as applied from the moment `apply` starts: a half-applied module is removed too.
        applied.push(m);
        let o = modrun::command(
            cfg,
            m,
            action.cmd(),
            preset,
            &opts.apply_extra(action, &m.name),
        );
        let state = if o.success() { "ok" } else { "fail" };
        tx.step(
            ("apply", state, Some(&m.name)),
            obj(vec![("detail", s(&o.stderr_tail()))]),
            o.code,
        );
        if !o.success() {
            red.push(modrun::failed_run(&m.name, "apply", &o));
            break;
        }
        tx.step(("verify", "begin", Some(&m.name)), obj(vec![]), None);
        let lines = modrun::verify(cfg, m, preset);
        let bad: Vec<VerifyLine> = lines.iter().filter(|l| l.failed()).cloned().collect();
        let state = if bad.is_empty() { "ok" } else { "fail" };
        tx.step(
            ("verify", state, Some(&m.name)),
            obj(vec![("red", ni(bad.len() as i64))]),
            None,
        );
        if !bad.is_empty() {
            red = bad;
            break;
        }
        passed.extend(lines);
    }
    if red.is_empty() && armed.is_some() {
        // `confirm` reads this marker: before it, the change is still running and cannot be confirmed.
        if let Err(e) = std::fs::write(deadman::dir(cfg, txn).join("committed"), "") {
            tx.err
                .get_or_insert_with(|| format!("dead-man commit marker: {e}"));
        }
    }
    if red.is_empty() {
        if let Some(e) = &tx.err {
            red.push(helperd_red("journal", e));
        }
    }
    let mut undo: Option<Undo> = None;
    if red.is_empty() && armed.is_none() {
        // Uninstall finds a module only through its receipt: written while the snapshot is still there, so a
        // failure rolls the change back instead of leaving an applied module that uninstall cannot see.
        match write_module_receipts(ctx, txn, mods, Seqs::Next) {
            Ok(u) => undo = Some(u),
            Err(e) => red.push(helperd_red("receipt", &e)),
        }
    }
    if red.is_empty() {
        let detail = match armed {
            Some(_) => obj(vec![
                ("modules", arr(names.clone())),
                ("awaiting_confirm", b(true)),
            ]),
            None => obj(vec![("modules", arr(names.clone()))]),
        };
        tx.step(("commit", "ok", None), detail, None);
        // A commit line the disk refused is no commit: at the next start the open journal rolls the change back,
        // so roll it back now, receipts first (2026-12-14 review r2, Astra #14: success was returned and the
        // snapshot deleted, then the start rolled back without it).
        if let Some(e) = tx.err.clone() {
            red.push(helperd_red("journal", &e));
            if let Some(u) = undo.take() {
                undo_receipts(u);
            }
        }
    }

    let mut env = Envelope::new(action.verb(), false);
    if let (true, Some(deadline_ms)) = (red.is_empty(), armed) {
        write_status(ctx, preset, txn, mods, "awaiting_confirm");
        let confirm = format!("boldos confirm {txn}");
        env.ok = true;
        env.changed = true;
        env.checks = passed;
        env.next = vec![confirm.clone()];
        env.data = Some(obj(vec![
            ("txn", s(txn)),
            ("outcome", s("awaiting_confirm")),
            (
                "deadman",
                obj(vec![
                    ("deadline", s(&fmt_ts(deadline_ms))),
                    ("seconds", ni(opts.deadline_s)),
                    ("confirm", s(&confirm)),
                ]),
            ),
        ]));
        return (ExitCode::Ok, env);
    }
    if red.is_empty() {
        let _ = std::fs::remove_dir_all(snap_dir(ctx, txn));
        write_status(ctx, preset, txn, mods, "committed");
        settle_owed(ctx);
        regen_fragments(ctx, txn, mods);
        env.ok = true;
        env.changed = true;
        env.checks = passed;
        env.next = vec!["boldos verify".to_string()];
        env.data = Some(obj(vec![("txn", s(txn)), ("outcome", s("committed"))]));
        return (ExitCode::Ok, env);
    }

    let names_applied: Vec<String> = applied.iter().map(|m| m.name.clone()).collect();
    if armed.is_some() {
        // Our own rollback goes first: take the claim so the sh script stands down.
        take_over(&mut tx, applied.len());
    }
    let repair = action == Action::Repair;
    let (verified, differences) = rollback(&mut tx, &applied, &[], preset, &baseline, repair);
    // The rollback put each module's fragment back as it was: rebuild the registries from them, so a root row (or a
    // main row) that the failed change had added does not stay in root.json or registry.json.
    regen_fragments(ctx, txn, &applied);
    let failed_module = red.first().map(|l| l.module.clone()).unwrap_or_default();
    let journal_failed = tx.err.is_some()
        && red
            .first()
            .is_some_and(|l| l.module == "helperd" && l.check == "journal");
    env.changed = !verified;
    env.error = Some(if verified {
        format!(
            "{failed_module} failed; {} failed, box unchanged",
            action.name()
        )
    } else {
        format!(
            "{failed_module} failed; the rollback restored only part of the box ({} check(s) differ from the snapshot)",
            differences.len()
        )
    });
    env.suggestion = Some(format!("boldos events --txn {txn}"));
    if !verified {
        env.next = vec!["boldos timeline".to_string(), "boldos verify".to_string()];
        write_degraded(ctx, preset, txn, &names_applied, &differences);
    } else if tx.err.is_none() {
        // The snapshot goes only with a journal that says the rollback ended: an open journal is rolled back again
        // at the next start, from this snapshot.
        let _ = std::fs::remove_dir_all(snap_dir(ctx, txn));
    }
    if armed.is_some() {
        let _ = std::fs::remove_dir_all(deadman::dir(cfg, txn));
    }
    env.checks = red;
    env.data = Some(obj(vec![
        ("txn", s(txn)),
        ("outcome", s(if verified { "restored" } else { "partial" })),
        ("rollback_verified", b(verified)),
        ("applied", arr(names_applied.iter().map(|n| s(n)).collect())),
        (
            "differences",
            arr(differences.iter().map(|d| s(&d.check)).collect()),
        ),
        (
            "diff",
            arr(differences
                .iter()
                .map(|d| {
                    obj(vec![
                        ("check", s(&d.check)),
                        ("snapshot", s(&d.was)),
                        ("now", s(&d.now)),
                    ])
                })
                .collect()),
        ),
    ]));
    let code = if journal_failed {
        ExitCode::Internal
    } else {
        ExitCode::VerifyFailed
    };
    (code, env)
}

/// After a commit, a confirm or a rollback: rebuild the registry of each tree a module with a row fragment writes to
/// (the root one for `registry_tree = "root"`, else the main one) and reload that supervisor. A failure is
/// audited and evented by `regen`; the commit (or the rollback) stands and the row follows at the next reload.
fn regen_fragments(ctx: &Ctx, txn: &str, mods: &[&Manifest]) {
    if mods.iter().any(|m| m.registry_fragment && m.root_tree) {
        let _ = regen(ctx, Tree::Root, Some(txn), Budget::Short);
    }
    if mods.iter().any(|m| m.registry_fragment && !m.root_tree) {
        let _ = regen(ctx, Tree::Main, Some(txn), Budget::Short);
    }
}

/// One check that does not read as it did at the snapshot.
pub struct Diff {
    pub check: String,
    pub was: String,
    pub now: String,
}

fn snap_dir(ctx: &Ctx, txn: &str) -> PathBuf {
    ctx.dir("snapshots").join(txn)
}

/// Keep the saved preset as `<snapshots>/<txn>/preset` (empty: there was none). A module's `apply` writes the change's
/// own preset over it (`modules/boot`, `modules/power`).
fn keep_preset(ctx: &Ctx, txn: &str) -> std::io::Result<()> {
    let old = match std::fs::read(ctx.cfg.state.join("preset")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        r => r?,
    };
    let dir = snap_dir(ctx, txn);
    std::fs::create_dir_all(&dir)?;
    store::write_text(&dir.join("preset"), &String::from_utf8_lossy(&old), 0o644)
}

/// Put back the saved preset that `keep_preset` kept, when it reads `preset`, the one of the change that is rolled back,
/// or the start of it. A later change that committed owns it: it stays. So does it when nothing was
/// kept (a journal of an older helperd).
fn put_preset_back(ctx: &Ctx, txn: &str, preset: &str) -> std::io::Result<()> {
    let absent = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let old = match std::fs::read_to_string(snap_dir(ctx, txn).join("preset")) {
        Err(e) if absent(&e) => return Ok(()),
        r => r?,
    };
    let path = ctx.cfg.state.join("preset");
    let now = match std::fs::read_to_string(&path) {
        Err(e) if absent(&e) => return Ok(()),
        r => r?,
    };
    // The module writes the file in place: a cut write leaves it empty, or a part of the word. With nothing kept, an
    // empty file goes too.
    if (now == old && !old.is_empty())
        || !preset.starts_with(now.trim())
        || later_receipt(ctx, txn)?
    {
        return Ok(());
    }
    if old.is_empty() {
        std::fs::remove_file(&path)
    } else {
        store::write_text(&path, &old, 0o644)
    }
}

/// Did a change that began in a later second than `txn` write a module receipt? Within one second the ids do not sort by
/// time.
fn later_receipt(ctx: &Ctx, txn: &str) -> std::io::Result<bool> {
    let dir = match std::fs::read_dir(ctx.dir("receipts")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        r => r?,
    };
    let stamp = |t: &str| t.split('-').nth(1).map(String::from);
    for e in dir {
        let name = e?.file_name().to_string_lossy().into_owned();
        let module = name
            .strip_prefix("module-")
            .and_then(|n| n.strip_suffix(".json"));
        let by = module.and_then(|m| receipt_txn(ctx, m));
        if by.is_some_and(|t| stamp(&t) > stamp(txn)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ask each module that offers `capture` for its own state, into `<snapshots>/<txn>/<module>.state`.
/// A failed capture is journaled and the module is rolled back without it. The saved preset is kept there too; when it
/// cannot be, no module runs.
fn capture(tx: &mut Tx<'_>, mods: &[&Manifest], preset: &str) {
    if let Err(e) = keep_preset(tx.ctx, tx.txn) {
        tx.err
            .get_or_insert_with(|| format!("the saved preset was not kept: {e}"));
    }
    let dir = snap_dir(tx.ctx, tx.txn);
    for m in mods.iter().filter(|m| m.script(Cmd::Capture).is_some()) {
        let out = dir.join(format!("{}.state", m.name));
        let made = std::fs::create_dir_all(&dir).is_ok();
        let o = modrun::command(
            &tx.ctx.cfg,
            m,
            Cmd::Capture,
            preset,
            &["--out", &out.to_string_lossy()],
        );
        let state = if made && o.success() { "ok" } else { "fail" };
        tx.step(
            ("capture", state, Some(&m.name)),
            obj(vec![("detail", s(&o.stderr_tail()))]),
            o.code,
        );
    }
}

/// The verify lines of the snapshot for one module, one JSON line each: the file a `restore` command reads.
fn write_snapshot_file(dir: &Path, module: &str, baseline: &[VerifyLine]) -> Option<PathBuf> {
    let path = dir.join(format!("{module}.verify.jsonl"));
    let text: String = baseline
        .iter()
        .filter(|l| l.module == module)
        .map(|l| format!("{}\n", bold_proto::json::to_string(&l.to_json())))
        .collect();
    std::fs::create_dir_all(dir).ok()?;
    std::fs::write(&path, text).ok()?;
    Some(path)
}

/// Put one module back to the snapshot. Returns how it was done and whether every step succeeded.
fn restore_module(
    tx: &Tx<'_>,
    m: &Manifest,
    preset: &str,
    baseline: &[VerifyLine],
    repair: bool,
) -> (&'static str, bool, String) {
    let cfg = &tx.ctx.cfg;
    let dir = snap_dir(tx.ctx, tx.txn);
    if m.script(Cmd::Restore).is_some() {
        let Some(file) = write_snapshot_file(&dir, &m.name, baseline) else {
            return (
                "restore",
                false,
                "cannot write the snapshot file".to_string(),
            );
        };
        let file = file.to_string_lossy().into_owned();
        let state = dir.join(format!("{}.state", m.name));
        let mut extra = vec!["--snapshot", file.as_str()];
        let state_s = state.to_string_lossy().into_owned();
        if state.is_file() {
            extra.extend(["--state", state_s.as_str()]);
        }
        let o = modrun::command(cfg, m, Cmd::Restore, preset, &extra);
        return ("restore", o.success(), o.stderr_tail());
    }
    // `remove` goes back to before BoldOS, so it is only for a module that no earlier change applied: with a receipt
    // (`run` puts the old ones back before it rolls back, `recover` commits when this change wrote one) the snapshot
    // was BoldOS's own state.
    if !repair && !modrun::module_applied(cfg, &m.name) {
        let o = modrun::command(cfg, m, Cmd::Remove, preset, &[]);
        return ("remove", o.success(), o.stderr_tail());
    }
    (
        "none",
        true,
        "the module has no restore command".to_string(),
    )
}

/// Roll back to the snapshot, newest first, then read every touched module again and compare it with the
/// snapshot. Returns whether the machine reads as it did, and the checks that still differ.
fn rollback(
    tx: &mut Tx<'_>,
    applied: &[&Manifest],
    missing: &[String],
    preset: &str,
    baseline: &[VerifyLine],
    repair: bool,
) -> (bool, Vec<Diff>) {
    let cfg = &tx.ctx.cfg;
    let names: Vec<Value> = applied
        .iter()
        .map(|m| s(&m.name))
        .chain(missing.iter().map(|n| s(n)))
        .collect();
    tx.step(
        ("rollback", "begin", None),
        obj(vec![("modules", arr(names))]),
        None,
    );
    let mut ok = missing.is_empty();
    for m in applied.iter().rev() {
        tx.step(("rollback", "begin", Some(&m.name)), obj(vec![]), None);
        let (how, done, detail) = restore_module(tx, m, preset, baseline, repair);
        tx.step(
            ("rollback", if done { "ok" } else { "fail" }, Some(&m.name)),
            obj(vec![("how", s(how)), ("detail", s(&detail))]),
            None,
        );
        ok &= done;
    }
    let after: Vec<VerifyLine> = applied
        .iter()
        .flat_map(|m| modrun::verify(cfg, m, preset))
        .collect();
    let mine: Vec<VerifyLine> = baseline
        .iter()
        .filter(|l| applied.iter().any(|m| m.name == l.module))
        .cloned()
        .collect();
    let now = modrun::state_map(&after);
    let mut diff: Vec<Diff> = modrun::differences(&mine, &after)
        .into_iter()
        .map(|check| {
            let line = mine
                .iter()
                .find(|l| format!("{}/{}", l.module, l.check) == check);
            let now = now
                .iter()
                .find(|((m, c), _)| format!("{m}/{c}") == check)
                .map_or("missing".to_string(), |(_, g)| g.clone());
            Diff {
                was: line.map_or(String::new(), |l| l.got.clone()),
                now,
                check,
            }
        })
        .collect();
    diff.extend(missing.iter().map(|n| Diff {
        check: format!("{n}/missing"),
        was: String::new(),
        now: "module not found".to_string(),
    }));
    if let Err(e) = put_preset_back(tx.ctx, tx.txn, preset) {
        diff.push(Diff {
            check: "helperd/preset".to_string(),
            was: "saved".to_string(),
            now: format!("not put back: {e}"),
        });
    }
    ok &= diff.is_empty();
    let state = if ok { "ok" } else { "fail" };
    tx.step(
        ("rolled_back", state, None),
        obj(vec![(
            "differences",
            arr(diff.iter().map(|d| s(&d.check)).collect()),
        )]),
        None,
    );
    (ok, diff)
}

/// A rollback that left checks different from the snapshot: `status.json` says so until the next commit.
fn write_degraded(ctx: &Ctx, preset: &str, txn: &str, modules: &[String], diff: &[Diff]) {
    let v = obj(vec![
        ("v", ni(1)),
        ("at", s(&fmt_ts(now_ms()))),
        ("preset", s(preset)),
        ("last_txn", s(txn)),
        ("last_result", s("degraded")),
        ("modules", arr(modules.iter().map(|m| s(m)).collect())),
        (
            "differences",
            arr(diff.iter().map(|d| s(&d.check)).collect()),
        ),
    ]);
    status_file::write(ctx, v);
}

fn helperd_red(check: &str, e: &str) -> VerifyLine {
    VerifyLine::new("helperd", check, "written", e, false, "").cut(80, 0)
}

/// What `write_module_receipts` replaced: each receipt file and its bytes before (None: it was not there).
pub struct Undo(Vec<(PathBuf, Option<Vec<u8>>)>);

/// Put the receipts back as they were before `write_module_receipts` (a later step of the change failed).
fn undo_receipts(u: Undo) {
    for (f, before) in u.0.into_iter().rev() {
        match before {
            Some(b) => {
                let _ = store::write_text(&f, &String::from_utf8_lossy(&b), 0o644);
            }
            None => {
                let _ = std::fs::remove_file(&f);
            }
        }
    }
}

/// The highest `seq` of the module receipts in `dir` (0 when none has one).
fn last_seq(dir: &Path) -> i64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("module-") && n.ends_with(".json")
        })
        .filter_map(|e| store::read_json(&e.path()))
        .filter_map(|v| v.get("seq").and_then(Value::as_i64))
        .max()
        .unwrap_or(0)
}

/// The `seq` values an owed marker reserved for its modules, in its module order (empty: a marker from before
/// 2026-12-14 r3, which has none).
fn reserved_seqs(v: &Value) -> Vec<i64> {
    v.field("seqs")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

/// A reserved `seq` that means "a newer change owns this module's receipt": the replay leaves it alone.
const SUPERSEDED: i64 = -1;

/// The module's receipt names another txn and was written after `since` (the confirm's first claim).
fn superseded(ctx: &Ctx, module: &str, txn: &str, since: Option<std::time::SystemTime>) -> bool {
    let f = ctx.dir("receipts").join(format!("module-{module}.json"));
    let other = store::read_json(&f)
        .and_then(|v| v.str_of("txn"))
        .is_some_and(|t| t != txn);
    let newer = std::fs::metadata(&f)
        .and_then(|m| m.modified())
        .ok()
        .zip(since)
        .is_some_and(|(m, s)| m > s);
    other && newer
}

/// The change that wrote the module's receipt.
fn receipt_txn(ctx: &Ctx, module: &str) -> Option<String> {
    store::read_json(&ctx.dir("receipts").join(format!("module-{module}.json")))
        .and_then(|v| v.str_of("txn"))
}

/// The module's receipt is of a change that began after `txn`: the ids start with their UTC stamp, so they sort by time.
fn receipt_after(ctx: &Ctx, module: &str, txn: &str) -> bool {
    receipt_txn(ctx, module).is_some_and(|t| t.as_str() > txn)
}

/// The highest `seq` in use: the receipts', and the ones owed markers reserved. A new receipt takes one more, so a
/// later change never gets a `seq` below an owed one (2026-12-14 review r3, O-R7 / Astra #19).
fn last_used_seq(ctx: &Ctx) -> i64 {
    let owed = std::fs::read_dir(owed_dir(&ctx.cfg))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| store::read_json(&e.path()))
        .flat_map(|v| reserved_seqs(&v))
        .max()
        .unwrap_or(0);
    last_seq(&ctx.dir("receipts")).max(owed)
}

/// Where a receipt's `seq` comes from: the next free number (a commit), or the numbers a confirm reserved in its owed
/// marker (a confirm, and every retry of it).
enum Seqs<'a> {
    Next,
    Reserved(&'a [i64]),
}

/// The contract with `libexec/uninstall' (docs/parts/modules.md, "Receipts"): a committed apply or repair leaves
/// `<state>/receipts/module-<name>.json`, and uninstall runs the `remove` of exactly the modules that have one.
/// Written atomically, BEFORE the snapshot is removed (2026-12-14): a receipt that cannot be written fails the
/// transaction (a plain commit) or is owed (a confirm, `settle_owed`), never a silent log line.
///
/// `mods` is in apply order. Each receipt gets `seq`, a strict apply sequence number, so uninstall removes newest `seq`
/// first (2026-12-14 review r2, Astra #18: it sorted by millisecond `ts`, and equal stamps fell back to the file name).
/// A commit takes the next free numbers in that order; a confirm takes the numbers its owed marker reserved, so a
/// retry after later changes keeps its place (review r3, O-R7 / Astra #19: it took `last_seq + 1`, after the newer
/// modules). A receipt this txn already wrote is left as it is. A receipt a newer change wrote (a higher `seq` than the
/// reserved one; for a marker with no reservation, a later txn id) is left too: replaying an older confirm must not
/// replace it. On an error every receipt this call wrote is put back as it was (a re-apply's receipt was left with the
/// failed txn's id), and `Undo` does the same for a later failure.
fn write_module_receipts(
    ctx: &Ctx,
    txn: &str,
    mods: &[&Manifest],
    seqs: Seqs<'_>,
) -> Result<Undo, String> {
    let dir = ctx.dir("receipts");
    std::fs::create_dir_all(&dir).map_err(|e| format!("receipts dir: {e}"))?;
    let mut next = last_used_seq(ctx);
    let mut undo = Undo(Vec::new());
    for (i, m) in mods.iter().enumerate() {
        let f = dir.join(format!("module-{}.json", m.name));
        let before = std::fs::read(&f).ok();
        let cur = before
            .as_deref()
            .and_then(|b| json::parse(&String::from_utf8_lossy(b)).ok());
        let cur_txn = cur.as_ref().and_then(|v| v.str_of("txn"));
        let cur_seq = cur
            .as_ref()
            .and_then(|v| v.get("seq").and_then(Value::as_i64))
            .unwrap_or(0);
        if cur_txn.as_deref() == Some(txn) {
            continue;
        }
        let seq = match seqs {
            Seqs::Next => {
                next += 1;
                next
            }
            Seqs::Reserved(r) => {
                let mine = r.get(i).copied();
                let newer = match mine {
                    Some(n) => cur_seq > n,
                    // No reservation (an older marker): the txn ids start with their UTC stamp, so they sort by time.
                    None => cur_txn.as_deref().is_some_and(|c| c > txn),
                };
                if newer {
                    continue;
                }
                match mine {
                    Some(n) => n,
                    None => {
                        next += 1;
                        next
                    }
                }
            }
        };
        // modules/<name> sits in releases/<version>/modules, next to the release's VERSION file
        let version = m
            .dir
            .canonicalize()
            .ok()
            .and_then(|d| std::fs::read_to_string(d.join("../../VERSION")).ok())
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let v = obj(vec![
            ("v", ni(1)),
            ("kind", s("module")),
            ("id", s(&m.name)),
            ("version", s(&version)),
            ("txn", s(txn)),
            ("seq", ni(seq)),
            ("ts", s(&fmt_ts(now_ms()))),
            ("by", s("bold-helperd")),
        ]);
        if let Err(e) = store::write_json(&f, &v, 0o644) {
            undo_receipts(undo);
            return Err(format!("receipt for {}: {e}", m.name));
        }
        undo.0.push((f, before));
    }
    Ok(undo)
}

/// `<state>/receipts-owed/<txn>.json`: a confirmed change whose module receipts are not written yet.
fn owed_dir(cfg: &Config) -> PathBuf {
    cfg.state.join("receipts-owed")
}

/// Write the receipts every owed marker names, in its recorded order, and drop the marker and the change's snapshot
/// once they are all written. helperd calls it at start and after each successful commit or confirm. Returns the
/// markers still owed, with why.
pub fn settle_owed(ctx: &Ctx) -> Vec<(String, String)> {
    let mut left = Vec::new();
    let markers: Vec<PathBuf> = std::fs::read_dir(owed_dir(&ctx.cfg))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    if markers.is_empty() {
        return left;
    }
    let loaded = manifest::load_all(&ctx.cfg.modules);
    // In confirm order (review r3, Astra #19: `read_dir` order): the reserved `seq`, then the txn id (its stamp).
    let mut read: Vec<(PathBuf, Option<Value>)> = markers
        .into_iter()
        .map(|p| {
            let v = store::read_json(&p);
            (p, v)
        })
        .collect();
    read.sort_by_key(|(p, v)| {
        let v = v.as_ref();
        (
            v.and_then(|v| reserved_seqs(v).into_iter().min())
                .unwrap_or(i64::MAX),
            v.and_then(|v| v.str_of("txn")).unwrap_or_default(),
            p.clone(),
        )
    });
    for (p, v) in read {
        let Some(v) = v else {
            left.push((p.display().to_string(), "the marker cannot be read".into()));
            continue;
        };
        let txn = v.str_of("txn").unwrap_or_default();
        let names = strs_of(&v, "modules");
        let seqs = reserved_seqs(&v);
        let r = ordered(&loaded, &names)
            .and_then(|mods| write_module_receipts(ctx, &txn, &mods, Seqs::Reserved(&seqs)));
        match r {
            Ok(_) => {
                let _ = std::fs::remove_file(&p);
                if !txn.is_empty() {
                    let _ = std::fs::remove_dir_all(snap_dir(ctx, &txn));
                }
                ctx.event(
                    "txn.receipts",
                    Sev::Info,
                    "owed receipts written",
                    Some(&txn),
                    obj(vec![("modules", arr(names.iter().map(|n| s(n)).collect()))]),
                    None,
                );
            }
            Err(e) => left.push((txn, e)),
        }
    }
    left
}

/// A red `helperd receipts-owed` line per confirmed change whose receipts are still owed.
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    std::fs::read_dir(owed_dir(cfg))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| store::read_json(&e.path()))
        .map(|v| VerifyLine {
            module: "helperd".into(),
            check: "receipts-owed".into(),
            want: "none".into(),
            got: v.str_of("txn").unwrap_or_default(),
            ok: false,
            detail: format!(
                "confirmed, but the receipts of {} are not written yet: uninstall cannot see them; helperd retries at \
                 start and after the next commit (the snapshot stays)",
                strs_of(&v, "modules").join(", ")
            ),
            ..Default::default()
        })
        .collect()
}

fn strs_of(v: &Value, k: &str) -> Vec<String> {
    v.field(k)
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(String::from))
        .collect()
}

/// The manifests of `names`, in that order, and the names with no manifest.
fn split<'a>(loaded: &'a Loaded, names: &[String]) -> (Vec<&'a Manifest>, Vec<String>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for n in names {
        match loaded.modules.iter().find(|m| &m.name == n) {
            Some(m) => found.push(m),
            None => missing.push(n.clone()),
        }
    }
    (found, missing)
}

/// The manifests of `names`, in that order. A name with no manifest is an error (its receipt cannot be written).
fn ordered<'a>(loaded: &'a Loaded, names: &[String]) -> Result<Vec<&'a Manifest>, String> {
    let (out, missing) = split(loaded, names);
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(format!("no manifest for {}", missing.join(", ")))
    }
}

/// `result`: `committed`, `awaiting_confirm` (an armed dead-man) or `restored` (the dead-man fired and the
/// box reads as at the snapshot).
fn write_status(ctx: &Ctx, preset: &str, txn: &str, mods: &[&Manifest], result: &str) {
    let names: Vec<&str> = mods.iter().map(|m| m.name.as_str()).collect();
    status_file::write_result(ctx, preset, txn, &names, result);
}

/// At start, roll back every journal that never reached `commit` or `rolled_back`
/// (`docs/architecture.md`, rule 4). An armed change that was never confirmed counts: its dead-man fires
/// now. Nothing else runs yet, so no lock is needed.
///
/// A module that a later change committed is not touched: its state is that change's, and the old snapshot is stale. A
/// journal can stay open that long when its last line could not be written (a full disk).
pub fn recover(ctx: &Ctx) {
    let loaded = manifest::load_all(&ctx.cfg.modules);
    for (path, mut open) in journal::open_journals(&ctx.dir("journal")) {
        let preset = open.preset.clone().unwrap_or_else(|| read_preset(ctx));
        let own = |m: &String| !receipt_after(ctx, m, &open.txn);
        open.applied = open.applied.iter().filter(|m| own(m)).cloned().collect();
        if open.reach != Reach::Running {
            fire(ctx, &path, &open, "start", &loaded);
            continue;
        }
        let Ok(j) = Journal::reopen(&path, &open.txn, &ctx.cfg.boot) else {
            continue;
        };
        let mut tx = Tx {
            ctx,
            j,
            txn: &open.txn,
            err: None,
        };
        let (mods, missing) = split(&loaded, &open.applied);
        // The receipts come after the last green verify and just before the `commit` line. With one of this change
        // there and every module still green, the change is whole: the rest is written, not rolled back. (Not green: a
        // rollback on a full disk that could not put the old receipt back.)
        let mine = |m: &&Manifest| receipt_txn(ctx, &m.name).as_ref() == Some(&open.txn);
        if missing.is_empty()
            && mods.iter().any(mine)
            && mods.iter().all(|m| {
                !modrun::verify(&ctx.cfg, m, &preset)
                    .iter()
                    .any(VerifyLine::failed)
            })
            && write_module_receipts(ctx, &open.txn, &mods, Seqs::Next).is_ok()
        {
            let names = arr(mods.iter().map(|m| s(&m.name)).collect());
            tx.step(("commit", "ok", None), obj(vec![("modules", names)]), None);
            if tx.err.is_none() {
                let _ = std::fs::remove_dir_all(snap_dir(ctx, &open.txn));
                write_status(ctx, &preset, &open.txn, &mods, "committed");
                regen_fragments(ctx, &open.txn, &mods);
                continue;
            }
        }
        ctx.event(
            "txn.step",
            Sev::Warn,
            "open journal found at start",
            Some(&open.txn),
            obj(vec![("step", s("recover")), ("state", s("begin"))]),
            None,
        );
        let (ok, diff) = rollback(
            &mut tx,
            &mods,
            &missing,
            &preset,
            &open.baseline,
            open.repair,
        );
        if !ok {
            write_degraded(ctx, &preset, &open.txn, &open.applied, &diff);
        } else if tx.err.is_none() {
            let _ = std::fs::remove_dir_all(snap_dir(ctx, &open.txn));
        }
    }
    for (txn, why) in settle_owed(ctx) {
        bold_proto::logeln!("bold-helperd: the receipts of {txn} are still owed: {why}");
    }
}

/// The conflict answer: another change holds the lock.
pub fn conflict(h: &Holder) -> Envelope {
    let mut e = Envelope::new("apply", false);
    e.error = Some(format!("another change is running: {} ({})", h.txn, h.verb));
    e.suggestion = Some("wait for it, then run the command again".to_string());
    e.data = Some(obj(vec![(
        "holder",
        obj(vec![("txn", s(&h.txn)), ("verb", s(&h.verb))]),
    )]));
    e
}

// ── the dead-man (build step 5) ─────────────────────────────────────────────────────────────────

/// Arm the dead-man: snapshot files for every module with `restore`, `arm.json`, the deadline file, the
/// script and the plist, then `launchctl bootstrap`. The `deadman begin` line is journaled before the
/// first side effect. Returns the deadline (ms). An error refuses the change.
fn arm(
    tx: &mut Tx<'_>,
    mods: &[&Manifest],
    preset: &str,
    baseline: &[VerifyLine],
    opts: &Opts,
) -> Result<i64, (ExitCode, String)> {
    let (ctx, txn) = (tx.ctx, tx.txn);
    let cfg = &ctx.cfg;
    if let Some(m) = mods
        .iter()
        .find(|m| m.lockout_risk && m.script(Cmd::Restore).is_none())
    {
        return Err((
            ExitCode::RefusedByPolicy,
            format!(
                "{} has lockout_risk but no restore command: no dead-man could put it back",
                m.name
            ),
        ));
    }
    let internal = |e: String| (ExitCode::Internal, e);
    let secs = opts.deadline_s;
    let deadline_ms = now_ms() + secs * 1000;
    let when = obj(vec![
        ("seconds", ni(secs)),
        ("deadline", s(&fmt_ts(deadline_ms))),
        ("class", s(opts.class.name())),
    ]);
    tx.step(("deadman", "begin", None), when.clone(), None);
    if let Some(e) = &tx.err {
        return Err(internal(format!("journal: {e}")));
    }
    let dir = deadman::dir(cfg, txn);
    let snap = snap_dir(ctx, txn);
    deadman::mkdir_private(&dir)
        .map_err(|e| internal(format!("cannot create the dead-man directory: {e}")))?;
    let mut restores = Vec::new();
    for m in mods {
        let Some(restore) = m.script(Cmd::Restore) else {
            continue;
        };
        let snapshot = write_snapshot_file(&snap, &m.name, baseline)
            .ok_or_else(|| internal(format!("cannot write the snapshot file of {}", m.name)))?;
        restores.push(deadman::Restore {
            module: m.name.clone(),
            restore: restore.to_path_buf(),
            snapshot,
            state: snap.join(format!("{}.state", m.name)),
        });
    }
    let record = obj(vec![
        ("v", ni(1)),
        ("txn", s(txn)),
        ("class", s(opts.class.name())),
        ("preset", s(preset)),
        ("deadline_ms", ni(deadline_ms)),
        ("journal", s(&tx.j.path.to_string_lossy())),
        ("modules", arr(mods.iter().map(|m| s(&m.name)).collect())),
    ]);
    store::write_json(&dir.join("arm.json"), &record, 0o600)
        .map_err(|e| internal(format!("cannot write arm.json: {e}")))?;
    let script_deadline = deadline_ms / 1000 + deadman::GRACE_SECS;
    store::write_text(
        &dir.join("deadline"),
        &format!("{script_deadline}\n"),
        0o600,
    )
    .map_err(|e| internal(format!("cannot write the deadline: {e}")))?;
    let plist = deadman::plist_path(cfg);
    let script = deadman::render_script(&deadman::Script {
        txn,
        dir: &dir,
        state_root: &cfg.state,
        preset,
        restores: &restores,
        launchctl: &cfg.launchctl,
        label: &cfg.deadman_label,
        plist: &plist,
        restore_timeout_secs: cfg.script_timeout.as_secs(),
    });
    let plist_text = deadman::render_plist(
        &cfg.deadman_label,
        &cfg.sh,
        &dir.join("fire.sh"),
        &dir.join("launchd.log"),
    );
    deadman::install(cfg, &dir, &script, &plist_text).map_err(internal)?;
    tx.step(("deadman", "ok", None), when.clone(), None);
    ctx.event(
        "txn.deadman.arm",
        Sev::Info,
        &format!("dead-man armed for {secs}s"),
        Some(txn),
        when,
        None,
    );
    Ok(deadline_ms)
}

/// The dead-man could not be armed: nothing ran. Close the journal and say so.
fn refuse_unarmed(
    tx: &mut Tx<'_>,
    action: Action,
    code: ExitCode,
    why: &str,
) -> (ExitCode, Envelope) {
    let (ctx, txn) = (tx.ctx, tx.txn);
    tx.step(
        ("deadman", "fail", None),
        obj(vec![("detail", s(why))]),
        None,
    );
    tx.step(
        ("rolled_back", "ok", None),
        obj(vec![("differences", arr(vec![]))]),
        None,
    );
    let _ = std::fs::remove_dir_all(snap_dir(ctx, txn));
    let _ = std::fs::remove_dir_all(deadman::dir(&ctx.cfg, txn));
    let _ = std::fs::remove_file(deadman::plist_path(&ctx.cfg));
    let mut env = Envelope::new(action.verb(), false);
    env.error = Some(format!(
        "the dead-man could not be armed, so nothing changed: {why}"
    ));
    env.suggestion = Some(format!("boldos events --txn {txn}"));
    env.data = Some(obj(vec![("txn", s(txn)), ("outcome", s("refused"))]));
    (code, env)
}

/// Wait until the sh script that claimed a fire has written its outcome (bounded).
fn wait_for_script(dir: &Path, modules: usize, wait_per_module: std::time::Duration) {
    let until = std::time::Instant::now() + wait_per_module * (modules.max(1) as u32);
    while !dir.join("script-outcome").is_file() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// helperd rolls back an armed change itself (a red verify): take the claim, remove the job. If the
/// script claimed first, let it finish before our rollback runs over the same modules.
fn take_over(tx: &mut Tx<'_>, modules: usize) {
    let cfg = &tx.ctx.cfg;
    let dir = deadman::dir(cfg, tx.txn);
    let by = match deadman::claim(&dir, "helperd") {
        Ok(Claim::Taken(by)) => by,
        _ => "helperd".to_string(),
    };
    if by == "deadman" {
        wait_for_script(&dir, modules, deadman::SCRIPT_WAIT_PER_MODULE);
    }
    let job = deadman::remove_job(cfg);
    tx.step(
        ("disarm", "ok", None),
        obj(vec![("by", s(&by)), ("job", s(&job))]),
        None,
    );
}

/// Fire an armed dead-man: at the deadline (the watcher) or at start (an armed journal that survived a
/// restart or a reboot). A claim by `confirm` is honoured (the person confirmed, then helperd died before it
/// wrote it down); a claim by the script is waited for, then helperd's own rollback runs over it (a restore
/// to the snapshot is idempotent) and its verify decides the outcome.
fn fire(ctx: &Ctx, path: &Path, open: &OpenJournal, reason: &str, loaded: &Loaded) {
    let cfg = &ctx.cfg;
    let txn = open.txn.as_str();
    let dir = deadman::dir(cfg, txn);
    let record = store::read_json(&dir.join("arm.json"));
    let by = match deadman::claim(&dir, "helperd") {
        Ok(Claim::Taken(by)) if !by.is_empty() => by,
        _ => "helperd".to_string(),
    };
    if by == "confirm" {
        if let Some(r) = &record {
            if let Err(e) = finish_confirm(ctx, &dir, r, loaded) {
                bold_proto::logeln!("bold-helperd: confirm of {txn} not finished: {e}");
            }
        }
        return;
    }
    if by == "deadman" {
        wait_for_script(&dir, open.applied.len(), deadman::SCRIPT_WAIT_PER_MODULE);
    }
    let job = deadman::remove_job(cfg);
    let Ok(j) = Journal::reopen(path, txn, &cfg.boot) else {
        bold_proto::logeln!("bold-helperd: journal of {txn} cannot be reopened");
        return;
    };
    let mut tx = Tx {
        ctx,
        j,
        txn,
        err: None,
    };
    let script_outcome = std::fs::read_to_string(dir.join("script-outcome"))
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    tx.step(
        ("deadman", "fire", None),
        obj(vec![
            ("reason", s(reason)),
            ("by", s(&by)),
            ("job", s(&job)),
            ("script_outcome", s(&script_outcome)),
        ]),
        None,
    );
    let preset = record
        .as_ref()
        .and_then(|v| v.str_of("preset"))
        .unwrap_or_else(|| read_preset(ctx));
    let (mods, missing) = split(loaded, &open.applied);
    // After a commit the change is a known-good state the person did not keep: put the snapshot back with
    // `restore`, never with `remove` (pre-BoldOS values).
    let never_remove = open.repair || open.reach == Reach::AwaitsConfirm;
    let (ok, diff) = rollback(
        &mut tx,
        &mods,
        &missing,
        &preset,
        &open.baseline,
        never_remove,
    );
    let outcome = if ok { "restored" } else { "partial" };
    ctx.event(
        "txn.deadman.fire",
        if ok { Sev::Warn } else { Sev::Error },
        &format!("dead-man fired ({reason}): {outcome}"),
        Some(txn),
        obj(vec![
            ("reason", s(reason)),
            ("by", s(&by)),
            ("outcome", s(outcome)),
        ]),
        None,
    );
    if ok {
        let _ = std::fs::remove_dir_all(snap_dir(ctx, txn));
        write_status(ctx, &preset, txn, &mods, "restored");
    } else {
        write_degraded(ctx, &preset, txn, &open.applied, &diff);
    }
    let _ = std::fs::remove_dir_all(&dir);
    ctx.release(txn);
}

/// The confirm holds the claim: remove the job, owe the receipts, close the journal, write the commit's status and
/// receipts, clean up, free the lock.
///
/// The receipts are owed durably before the journal closes (2026-12-14 review r2, findings 3 and Astra #15): a
/// marker in `<state>/receipts-owed/` names the txn and its modules in apply order (`arm.json`, never the manifest
/// directory's order). A receipt that cannot be written then, or a module whose manifest is gone, leaves the marker
/// and the snapshot; `settle_owed` writes them at start and after the next commit, and `verify` is red meanwhile. A
/// marker that cannot be written fails the confirm before the journal closes: the claim stays `confirm`, so the next
/// start finishes it here, and so does a second `boldos confirm <txn>`.
///
/// Every exit removes the job and frees the lock (2026-12-14 review r3, O-B1 / Astra #22: a failed marker write
/// returned before both, so the dead-man stayed loaded and every later change was refused until helperd restarted).
/// The snapshot and `arm.json` stay on an error. Each error says how it will be finished.
fn finish_confirm(ctx: &Ctx, dir: &Path, record: &Value, loaded: &Loaded) -> Result<(), String> {
    let txn = record.str_of("txn").unwrap_or_default();
    let r = finish_confirm_inner(ctx, dir, record, loaded);
    // `arm.json` gone: the inner path got past the journal and did its own clean-up.
    if r.is_err() && dir.join("arm.json").is_file() {
        // The person confirmed: the job must not fire over the change. The claim already stops the script; the
        // job goes too, so nothing respawns it.
        let _ = deadman::remove_job(&ctx.cfg);
        ctx.release(&txn);
    }
    r
}

fn finish_confirm_inner(
    ctx: &Ctx,
    dir: &Path,
    record: &Value,
    loaded: &Loaded,
) -> Result<(), String> {
    let cfg = &ctx.cfg;
    let txn = record.str_of("txn").ok_or("arm.json has no txn")?;
    let path = record.str_of("journal").ok_or("arm.json has no journal")?;
    let unfinished = |e: String| {
        format!(
            "{e}; the change stays confirmed and its snapshot stays; helperd finishes writing it down at its next \
             start, or run `boldos confirm {txn}` again"
        )
    };
    let class = record.str_of("class").unwrap_or_default();
    let preset = record.str_of("preset").unwrap_or_else(|| read_preset(ctx));
    let names = strs_of(record, "modules");
    let owed = owed_dir(cfg).join(format!("{txn}.json"));
    // The receipts' `seq` is reserved here, at confirm, and kept by every retry (review r3, O-R7 / Astra #19). A
    // marker a failed earlier attempt left keeps its numbers.
    //
    // With no marker yet, a module whose receipt was written after this confirm first claimed (a first confirm that could
    // not write its marker freed the lock, and a newer change of the module committed meanwhile) is superseded: it gets
    // `SUPERSEDED`, so this older change never replaces the newer receipt, now or at a later replay (2026-12-14 review
    // r4, Astra #19: the replay took a `seq` above the newer receipt's and overwrote it).
    let seqs = match store::read_json(&owed).map(|v| reserved_seqs(&v)) {
        Some(r) if r.len() == names.len() => r,
        _ => {
            let base = last_used_seq(ctx);
            let since = std::fs::metadata(dir.join("claimed"))
                .and_then(|m| m.modified())
                .ok();
            names
                .iter()
                .zip(1..)
                .map(|(n, i)| match superseded(ctx, n, &txn, since) {
                    true => SUPERSEDED,
                    false => base + i,
                })
                .collect()
        }
    };
    let marker = obj(vec![
        ("v", ni(1)),
        ("txn", s(&txn)),
        ("modules", arr(names.iter().map(|n| s(n)).collect())),
        ("seqs", arr(seqs.iter().map(|n| ni(*n)).collect())),
        ("preset", s(&preset)),
    ]);
    std::fs::create_dir_all(owed_dir(cfg))
        .and_then(|()| store::write_json(&owed, &marker, 0o600))
        .map_err(|e| unfinished(format!("cannot record the receipts as owed: {e}")))?;
    let job = deadman::remove_job(cfg);
    let j = Journal::reopen(Path::new(&path), &txn, &cfg.boot)
        .map_err(|e| unfinished(format!("journal: {e}")))?;
    let mut tx = Tx {
        ctx,
        j,
        txn: &txn,
        err: None,
    };
    tx.step(("disarm", "ok", None), obj(vec![("job", s(&job))]), None);
    tx.step(
        ("confirm", "ok", None),
        obj(vec![("class", s(&class))]),
        None,
    );
    if let Some(e) = tx.err {
        return Err(unfinished(format!("journal: {e}")));
    }
    ctx.event(
        "txn.deadman.confirm",
        Sev::Info,
        "dead-man disarmed by confirm",
        Some(&txn),
        obj(vec![("class", s(&class))]),
        None,
    );
    let found: Vec<&Manifest> = names
        .iter()
        .filter_map(|n| loaded.modules.iter().find(|m| &m.name == n))
        .collect();
    write_status(ctx, &preset, &txn, &found, "committed");
    // A change that waited for its confirm has not had its registries rebuilt yet (the commit path returned before it).
    regen_fragments(ctx, &txn, &found);
    // The change is confirmed and stays. Every receipt written: the marker and the snapshot go. Otherwise both stay
    // (the snapshot holds the prior values, so a person can still run the module's `restore` or `remove` by hand).
    let receipts = ordered(loaded, &names)
        .and_then(|mods| write_module_receipts(ctx, &txn, &mods, Seqs::Reserved(&seqs)));
    if receipts.is_ok() {
        let _ = std::fs::remove_file(&owed);
        let _ = std::fs::remove_dir_all(snap_dir(ctx, &txn));
    }
    let _ = std::fs::remove_dir_all(dir);
    ctx.release(&txn);
    match receipts {
        Ok(_) => {
            settle_owed(ctx);
            Ok(())
        }
        Err(e) => Err(format!(
            "{e}; the receipts are owed ({}) and the snapshot stays in {}; helperd writes them at its next start or \
             commit, and verify is red until then",
            owed.display(),
            snap_dir(ctx, &txn).display()
        )),
    }
}

/// `confirm <txn>`: keep an armed change. Only from the class that started it, only after its commit and
/// before its deadline, and only if no fire claimed it first.
pub fn confirm(ctx: &Ctx, class: Class, txn: &str) -> (ExitCode, Envelope) {
    let dir = deadman::dir(&ctx.cfg, txn);
    let no = |code: ExitCode, msg: String, hint: Option<String>| {
        let mut e = Envelope::new("confirm", false);
        e.error = Some(msg);
        e.suggestion = hint;
        e.data = Some(obj(vec![("txn", s(txn))]));
        (code, e)
    };
    let events = Some(format!("boldos events --txn {txn}"));
    let Some(record) = store::read_json(&dir.join("arm.json")) else {
        return no(
            ExitCode::StateConflict,
            format!("{txn} is not waiting for a confirm: unknown, already confirmed, or its dead-man fired"),
            events,
        );
    };
    let started = record.str_of("class").unwrap_or_default();
    if started != class.name() {
        return no(
            ExitCode::RefusedByPolicy,
            format!("only the class that started the change ({started}) may confirm it"),
            None,
        );
    }
    if !dir.join("committed").is_file() {
        return no(
            ExitCode::StateConflict,
            "the change has not committed yet".to_string(),
            Some("wait for the change to finish, then confirm".to_string()),
        );
    }
    // A confirm that claimed but could not write it down (2026-12-14 review r3, O-B1): the person may finish it.
    // The deadline does not apply (the change was confirmed in time). The lock keeps two finishers apart: while the
    // first confirm runs, its change holds it.
    let claimed_by = std::fs::read_to_string(dir.join("claimed/by")).map(|t| t.trim().to_string());
    if record.str_of("kind").as_deref() != Some(expose::KIND)
        && claimed_by.as_deref().is_ok_and(|b| b == "confirm")
    {
        let guard = match ctx.lock_for_change(txn, "confirm") {
            Ok(g) => g,
            Err(h) => {
                return no(
                    ExitCode::StateConflict,
                    format!(
                        "{txn} is being confirmed or another change runs ({})",
                        h.txn
                    ),
                    Some("wait for it, then run the command again".to_string()),
                )
            }
        };
        let loaded = manifest::load_all(&ctx.cfg.modules);
        let finished = finish_confirm(ctx, &dir, &record, &loaded);
        // `finish_confirm` frees the lock (ours, `txn`); dropping the guard after that could free a later change's.
        ctx.release(txn);
        guard.keep();
        if let Err(e) = finished {
            return no(
                ExitCode::Internal,
                format!("confirmed, but not fully written down: {e}"),
                None,
            );
        }
        let mut env = Envelope::new("confirm", true);
        env.next = vec!["boldos verify".to_string()];
        env.data = Some(obj(vec![("txn", s(txn)), ("outcome", s("confirmed"))]));
        return (ExitCode::Ok, env);
    }
    let deadline_ms = record
        .get("deadline_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if now_ms() > deadline_ms {
        return no(
            ExitCode::StateConflict,
            "too late: the deadline passed and the dead-man restores the snapshot".to_string(),
            events,
        );
    }
    match deadman::claim(&dir, "confirm") {
        Ok(Claim::Mine) => {}
        Ok(Claim::Taken(by)) => {
            return no(
                ExitCode::StateConflict,
                format!("too late: the dead-man fired ({by}) and restores the snapshot"),
                events,
            )
        }
        Err(e) => {
            return no(
                ExitCode::Internal,
                format!("cannot claim the dead-man: {e}"),
                None,
            )
        }
    }
    let loaded = manifest::load_all(&ctx.cfg.modules);
    if record.str_of("kind").as_deref() != Some(expose::KIND) {
        if let Err(e) = finish_confirm(ctx, &dir, &record, &loaded) {
            // Each error of `finish_confirm` says how and when it is finished.
            return no(
                ExitCode::Internal,
                format!("confirmed, but not fully written down: {e}"),
                None,
            );
        }
    } else if let Err(e) = expose::finish_confirm(ctx, &dir, &record) {
        return no(
            ExitCode::Internal,
            format!(
                "confirmed, but not fully written down (helperd finishes it at its next start or commit; verify is red until then): {e}"
            ),
            None,
        );
    }
    let mut env = Envelope::new("confirm", true);
    env.next = vec!["boldos verify".to_string()];
    env.data = Some(obj(vec![("txn", s(txn)), ("outcome", s("confirmed"))]));
    (ExitCode::Ok, env)
}

/// One tick of helperd's watcher thread: fire every committed dead-man whose deadline passed, or whose
/// script fired while helperd was wedged. A claim held by `confirm` or by helperd is in hand already.
pub fn watch(ctx: &Ctx) {
    let entries = std::fs::read_dir(ctx.dir("deadman"));
    for dir in entries.into_iter().flatten().flatten().map(|e| e.path()) {
        let Some(record) = store::read_json(&dir.join("arm.json")) else {
            continue;
        };
        if record.str_of("kind").as_deref() == Some(expose::KIND) {
            expose::tick(ctx, &dir, &record);
            continue;
        }
        if !dir.join("committed").is_file() {
            continue;
        }
        let by = std::fs::read_to_string(dir.join("claimed/by"))
            .map(|t| t.trim().to_string())
            .ok();
        let due = record
            .get("deadline_ms")
            .and_then(Value::as_i64)
            .is_some_and(|d| now_ms() >= d);
        let go = match by.as_deref() {
            None => due && !dir.join("claimed").exists(),
            Some("deadman") => true,
            Some(_) => false,
        };
        if !go {
            continue;
        }
        let Some(path) = record.str_of("journal").map(PathBuf::from) else {
            continue;
        };
        let open = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| journal::parse_open(&t));
        match open {
            Some(open) => {
                let loaded = manifest::load_all(&ctx.cfg.modules);
                fire(ctx, &path, &open, "deadline", &loaded);
            }
            // The journal is closed (confirmed or rolled back): only the directory was left.
            None => {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
}
