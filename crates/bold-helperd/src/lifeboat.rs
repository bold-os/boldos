//! helperd's side of the lifeboat (`docs/parts/lifeboat.md`): the `lifeboat` verify line, the `lifeboat` block of
//! `status`, and the verbs `lifeboat.arm` (Tier 2) / `lifeboat.disarm` (Tier 1: the safe direction needs no
//! person), which change `mode` in the root-owned rules file. The lifeboat itself (`crates/bold-lifeboat`) has no
//! socket: the rules file is its only input.
//!
//! The rules are checked with the lifeboat's own parser (`bold_lifeboat_contract::rules::parse`), so helperd never arms a
//! file the lifeboat would refuse. Disarm always lands: a file that does not parse is replaced by the default
//! dry-run rules (and the lifeboat itself runs dry on any refused file).
//!
//! What status and verify report is the daemon's EFFECTIVE state from its `status.json` (mode, rules accepted or
//! refused), not what the rules file asks for. Alive means the pid launchd reports for `co.boldos.lifeboat`,
//! checked in the process table (root, named `bold-lifeboat`); with no launchctl (a test rig), the process table
//! alone. A stale `status.json` on a full disk is reported as unknown, with the reason, and not red: the lifeboat
//! cannot write it there and still runs.

use crate::plists::Reconciled;
use crate::room::Band;
use crate::Config;
use bold_proto::json::{self, b, n, obj, s, Value};
use bold_proto::VerifyLine;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// status.json older than this, with the process running, is stale (the lifeboat rewrites it every poll, at
/// most every 10 s by default).
pub const STATUS_STALE_MS: i64 = 90_000;
const RULES_MAX: u64 = 64 << 10;

pub fn dir(cfg: &Config) -> PathBuf {
    cfg.state.join("lifeboat")
}

pub fn rules_path(cfg: &Config) -> PathBuf {
    dir(cfg).join("rules.json")
}

/// The owner a rules file must have: root (the test's own uid in test mode).
pub(crate) fn rules_owner(cfg: &Config) -> u32 {
    if cfg.test_mode {
        nix::unistd::Uid::effective().as_raw()
    } else {
        0
    }
}

/// The rules the pkg installs: dry run, scoped to `_boldsvc`. `postinstall`'s `write_lifeboat_rules` writes the same text
/// (a test below compares them).
pub fn default_rules(svc_uid: u32) -> String {
    format!("{{\"v\":1,\"mode\":\"dry-run\",\"uids\":[{svc_uid}]}}\n")
}

/// What disarm writes over a file that does not parse: the default rules with the last-resort tier in dry run too
/// (an absent `last_resort` is armed since 2026-12-12, and disarm is the safe side for both tiers). `uninstall`'s
/// `dry_rules` writes the same text (the test below).
pub fn disarmed_rules(svc_uid: u32) -> String {
    format!("{{\"v\":1,\"mode\":\"dry-run\",\"last_resort\":\"dry-run\",\"uids\":[{svc_uid}]}}\n")
}

/// The rules the pkg installs under the `personal` preset (the owner's own Mac, `docs/parts/profiles.md`): the default
/// rules with the last-resort tier in dry run (it may pick the largest process of any uid: on the owner's Mac that is
/// the owner's browser, editor or VM) and no maintenance restarts. Only the owner arms either one, by a root edit of
/// the rules file. `postinstall`'s `write_lifeboat_rules` writes the same text when the install seeded `personal`.
pub fn personal_rules(svc_uid: u32) -> String {
    format!(
        "{{\"v\":1,\"mode\":\"dry-run\",\"last_resort\":\"dry-run\",\"maintenance\":null,\"uids\":[{svc_uid}]}}\n"
    )
}

/// The rules a fresh install writes for `preset`.
pub fn rules_for(preset: &str, svc_uid: u32) -> String {
    if preset == crate::prefs::PERSONAL {
        personal_rules(svc_uid)
    } else {
        default_rules(svc_uid)
    }
}

/// The `personal` preset's pins on a rules file that exists: an absent `last_resort` (which means armed) becomes
/// `dry-run`, and an absent `maintenance` (fseventsd, in dry run) becomes `null`. A value that is in the file is the
/// owner's (or an earlier pin's) and is kept, so an owner who armed the last resort stays armed. Pure: the new text, or
/// None when nothing changes or the text does not parse (the lifeboat runs a refused file in dry run; disarm repairs
/// it). The result is parsed again, so it is never a file the lifeboat would refuse.
pub fn personal_pins(current: &str) -> Option<String> {
    bold_lifeboat_contract::rules::parse(current).ok()?;
    let mut v = json::parse(current).ok()?;
    let mut changed = false;
    if v.get("last_resort").is_none() {
        v.set("last_resort", s("dry-run"));
        changed = true;
    }
    if v.get("maintenance").is_none() {
        v.set("maintenance", Value::Null);
        changed = true;
    }
    if !changed {
        return None;
    }
    let out = json::to_pretty(&v) + "\n";
    bold_lifeboat_contract::rules::parse(&out).ok()?;
    Some(out)
}

/// Every read and write of the rules file in this process: arm and disarm hold no job lock (a disarm must not wait for a
/// long change), so a call that read the old text could write it over a disarm that answered ok.
static RULES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Apply `personal_pins` to the rules file (setup with the `personal` preset). Ok(true) when it wrote.
pub fn pin_personal(cfg: &Config) -> Result<bool, String> {
    let _one = crate::lock(&RULES);
    let Ok(text) = read_rules_text(cfg) else {
        return Ok(false);
    };
    match personal_pins(&text) {
        Some(t) => write_atomic(cfg, &rules_path(cfg), &t).map(|()| true),
        None => Ok(false),
    }
}

/// After setup recorded `preset`: the `personal` preset pins the lifeboat's last resort and maintenance in dry run
/// (`pin_personal`). Never fatal: a failure is logged, and the lifeboat runs on as before.
pub fn pin_for_preset(cfg: &Config, preset: &str) {
    if preset != crate::prefs::PERSONAL {
        return;
    }
    if let Err(e) = pin_personal(cfg) {
        bold_proto::logeln!("bold-helperd: lifeboat rules not pinned for the personal preset: {e}");
    }
}

/// Write `text` over `dst` atomically (`store::write_owned`: temp name in the same directory, 0644, synced,
/// root:wheel unless test mode, the directory synced).
pub(crate) fn write_atomic(cfg: &Config, dst: &Path, text: &str) -> Result<(), String> {
    crate::store::write_owned(
        dst,
        text.as_bytes(),
        0o644,
        !cfg.test_mode,
        true,
        |_| Ok(()),
    )
}

/// Create the rules file with the defaults when it is missing (a box updated from a release without the
/// lifeboat: the switch calls this before it loads the new job). Ok(true) when it wrote one.
pub fn ensure_rules(cfg: &Config) -> Result<bool, String> {
    let _one = crate::lock(&RULES);
    let p = rules_path(cfg);
    if std::fs::symlink_metadata(&p).is_ok() {
        return Ok(false);
    }
    let svc = cfg.svc_uid.ok_or("helperd was started without --svc-uid")?;
    let d = dir(cfg);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755));
    let preset = bold_helper_core::status_file::preset_in(&cfg.state);
    write_atomic(cfg, &p, &rules_for(&preset, svc))?;
    Ok(true)
}

/// The rules file's text, read from a checked descriptor (owner root, one link, no symlink).
fn read_rules_text(cfg: &Config) -> Result<String, String> {
    crate::safe_read::read_to_string(&rules_path(cfg), rules_owner(cfg), RULES_MAX)
        .map(|(t, _)| t)
        .map_err(|e| match e {
            crate::safe_read::Refused::Absent => {
                "no lifeboat rules file: the lifeboat is not installed on this box".to_string()
            }
            crate::safe_read::Refused::Unsafe(w) => format!("the rules file {w}"),
            crate::safe_read::Refused::Io(e) => e.to_string(),
        })
}

/// The new rules text for `lifeboat.arm` / `lifeboat.disarm`, or why not. Pure. `current`: the file's text, or
/// why it could not be read. `svc_uid`: the default scope.
///
/// - Arm: the current file must pass the lifeboat's own parser; only `mode` changes, every other key is kept.
///   The result is parsed again, so helperd never writes a file the lifeboat would refuse.
/// - Disarm: a file that parses gets `mode: dry-run` (the rest kept), and an armed `last_resort` becomes
///   `dry-run` too (disarm is the safe side for both tiers; arm never touches `last_resort`); one that does not
///   parse (or is missing or unsafe) is replaced by the default dry-run rules. Disarm cannot fail on the content.
///
/// Returns (text to write or None when nothing changes, mode).
pub fn next_rules(
    current: Result<&str, &str>,
    armed: bool,
    svc_uid: Option<u32>,
) -> Result<Option<String>, String> {
    let parsed = current.map_err(str::to_string).and_then(|t| {
        bold_lifeboat_contract::rules::parse(t)
            .map(|r| (t, r))
            .map_err(|e| e.text_as("rules file"))
    });
    match (parsed, armed) {
        (Ok((text, r)), _) => {
            let want = if armed {
                bold_lifeboat_contract::rules::Mode::Armed
            } else {
                bold_lifeboat_contract::rules::Mode::DryRun
            };
            let lr_armed = r.last_resort == bold_lifeboat_contract::rules::LastResort::Armed;
            if r.mode == want && (armed || !lr_armed) {
                return Ok(None);
            }
            let mut v =
                json::parse(text).map_err(|e| format!("the rules file is not JSON: {e}"))?;
            v.set("mode", s(want.name()));
            if !armed && lr_armed {
                v.set("last_resort", s("dry-run"));
            }
            let out = json::to_pretty(&v) + "\n";
            bold_lifeboat_contract::rules::parse(&out).map_err(|e| {
                format!(
                    "the new rules would be refused: {}",
                    e.text_as("rules file")
                )
            })?;
            Ok(Some(out))
        }
        (Err(why), true) => Err(format!("not armed: {why}")),
        (Err(_), false) => {
            let svc = svc_uid.ok_or("helperd was started without --svc-uid")?;
            Ok(Some(disarmed_rules(svc)))
        }
    }
}

/// `lifeboat.arm` / `lifeboat.disarm`: Ok((changed, mode)).
pub fn set_mode(cfg: &Config, armed: bool) -> Result<(bool, &'static str), String> {
    let _one = crate::lock(&RULES);
    let text = read_rules_text(cfg);
    let next = next_rules(text.as_deref().map_err(String::as_str), armed, cfg.svc_uid)?;
    let changed = next.is_some();
    if let Some(t) = next {
        if !armed {
            let d = dir(cfg);
            std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
            // A disarm over an unsafe file (a symlink, two links): take the name back first.
            if std::fs::symlink_metadata(rules_path(cfg)).is_ok() && text.is_err() {
                let _ = std::fs::remove_file(rules_path(cfg));
            }
        }
        write_atomic(cfg, &rules_path(cfg), &t)?;
    }
    Ok((changed, if armed { "armed" } else { "dry-run" }))
}

/// Install the lifeboat when the current release ships it and this box has none (`plists::reconcile`), with rules, and
/// make its swap reserve. Rules that exist are never overwritten (they may be armed). The receipt
/// `<state>/lifeboat/receipt.json` records who created it and when.
pub fn reconcile(ctx: &crate::Ctx) -> Reconciled {
    let cfg = &ctx.cfg;
    let release = crate::layout::target_of(cfg, "current");
    // The binary too, not only the renderer: launchd would respawn a missing program for ever.
    let shipped = release.as_ref().is_some_and(|t| {
        let exe = cfg.boldos_root.join(t).join("bin/bold-lifeboat");
        exe.is_file()
    });
    if !shipped {
        return Reconciled::NotShipped;
    }
    let mut rules_written = false;
    let out = crate::plists::reconcile(cfg, "lifeboat", |present| {
        if !present {
            rules_written = ensure_rules(cfg).map_err(|e| format!("rules: {e}"))?;
        }
        Ok(())
    });
    let created = out == Reconciled::Created;
    let release = release.map_or(Value::Null, |t| s(&t));
    if created {
        let receipt = obj(vec![
            ("v", n(1)),
            ("by", s("helperd")),
            ("how", s("reconcile")),
            ("release", release.clone()),
            ("rules_written", b(rules_written)),
            (
                "ts",
                s(&bold_proto::time::fmt_ts(bold_proto::time::now_ms())),
            ),
        ]);
        let _ = write_atomic(
            cfg,
            &dir(cfg).join("receipt.json"),
            &(json::to_pretty(&receipt) + "\n"),
        );
    }
    if created || matches!(out, Reconciled::Present | Reconciled::Loaded) {
        reserve_event(ctx, &ensure_reserve(cfg, free_mb()));
    }
    let more = vec![
        ("rules_written", b(created && rules_written)),
        ("release", release),
    ];
    crate::plists::reconcile_event(ctx, "lifeboat.reconcile", "lifeboat", &out, more);
    out
}

/// Make the swap reserve again once free space allows (`ensure_reserve`), called every minute by the probe thread.
/// Before 2026-12-12 only `reconcile` made it, at a helperd start with no open switch or at a switch's end, and a
/// switch still in its soak skipped it: on the test Mac the reserve the lifeboat released in an L9 run stayed missing
/// through two updates (verify RED with 160 GB free). Quiet unless it makes or fails to make the file.
pub fn keep_reserve(ctx: &crate::Ctx) {
    let cfg = &ctx.cfg;
    if crate::layout::open_switch(cfg).is_some()
        || std::fs::symlink_metadata(crate::plists::path(cfg, "lifeboat")).is_err()
    {
        return;
    }
    reserve_event(ctx, &ensure_reserve(cfg, free_mb()));
}

/// The lifeboat's swap reserve (`bold_lifeboat_contract::reserve`): `<state>/lifeboat/swap.reserve`.
pub fn reserve_path(cfg: &Config) -> PathBuf {
    dir(cfg).join(bold_lifeboat_contract::reserve::FILE)
}

/// Is the swap reserve made by this helperd? Not when its size is 0, nor in test mode without a fake disk (as
/// helperd's own reserve: a test run must not write 500 MB).
fn reserve_on(cfg: &Config) -> bool {
    cfg.swap_reserve_bytes > 0 && !(cfg.test_mode && cfg.disk_fake.is_none())
}

/// Free MB on the state volume (`room`), `u64::MAX` when unknown (as the lifeboat's `free_mb`).
fn free_mb() -> u64 {
    match crate::room::refresh().0 {
        u64::MAX => u64::MAX,
        b => b >> 20,
    }
}

/// What `ensure_reserve` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Reserve {
    Off,
    Present,
    /// Not made: free space (MB) is not above `CREATE_ABOVE_MB`.
    LowDisk(u64),
    /// Made, this many bytes.
    Made(u64),
    Failed(String),
}

/// Make the swap reserve when it is missing and free space is above the high mark; never below it. Written as a
/// temp file of real zero blocks (`room::write_zeros`), synced, then renamed, so a crash never leaves a short file
/// that reads as present. 0600, owned by helperd (root). `free`: free MB on the state volume (`free_mb`).
///
/// One maker at a time: the start reconcile and the probe thread both call it, and each removed the other's temp file.
/// The second waits, and then finds the file present.
pub fn ensure_reserve(cfg: &Config, free: u64) -> Reserve {
    use bold_lifeboat_contract::reserve;
    if !reserve_on(cfg) {
        return Reserve::Off;
    }
    static MAKER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = crate::lock(&MAKER);
    let p = reserve_path(cfg);
    let here = reserve::present(&p, rules_owner(cfg));
    if !reserve::should_create(free, here) {
        return if here {
            Reserve::Present
        } else {
            Reserve::LowDisk(free)
        };
    }
    let tmp = dir(cfg).join(format!(".{}.new", reserve::FILE));
    let _ = std::fs::remove_file(&tmp);
    let r = (|| -> std::io::Result<u64> {
        std::fs::create_dir_all(dir(cfg))?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let n = crate::room::write_zeros(&mut f, 0, cfg.swap_reserve_bytes)?;
        std::fs::rename(&tmp, &p)?;
        Ok(n)
    })();
    match r {
        Ok(n) => Reserve::Made(n),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Reserve::Failed(e.to_string())
        }
    }
}

/// The `lifeboat.reserve` event, for a reserve made or failed (the other outcomes are quiet).
fn reserve_event(ctx: &crate::Ctx, r: &Reserve) {
    let (sev, msg, result) = match r {
        Reserve::Made(n) => (
            bold_proto::event::Sev::Info,
            format!("swap reserve made: {} MiB", n >> 20),
            "made",
        ),
        Reserve::Failed(e) => (
            bold_proto::event::Sev::Warn,
            format!("swap reserve not made: {e}"),
            "failed",
        ),
        _ => return,
    };
    let data = obj(vec![
        ("result", s(result)),
        ("path", s(&reserve_path(&ctx.cfg).to_string_lossy())),
    ]);
    ctx.event("lifeboat.reserve", sev, &msg, None, data, None);
}

/// The `swap-reserve` verify line, pure. `present`: the file is there. `lifeboat_says`: the `reserve` field of the
/// lifeboat's status.json. Released by the lifeboat is not red (it did its job); missing with room to make it is.
pub fn reserve_line(
    present: bool,
    lifeboat_says: Option<&str>,
    free_mb: u64,
    want: u64,
) -> VerifyLine {
    use bold_lifeboat_contract::reserve::CREATE_ABOVE_MB;
    let l = |got: String, ok: bool, detail: &str| {
        let want = format!(
            "{} MiB, released by the lifeboat below 2 GB free",
            want >> 20
        );
        VerifyLine::new("guard", "swap-reserve", want, got, ok, detail)
    };
    let free = if free_mb == u64::MAX {
        "unknown".to_string()
    } else {
        format!("{free_mb} MB")
    };
    if present {
        return l("present".into(), true, "");
    }
    if lifeboat_says == Some("released") {
        return l(
            format!("released by the lifeboat (free now {free})"),
            true,
            "the lifeboat deleted it so swap could grow; helperd makes it again within a minute once free space is above 4 GB",
        );
    }
    if free_mb != u64::MAX && free_mb > CREATE_ABOVE_MB {
        return l(
            format!("missing with {free} free"),
            false,
            "helperd makes it within a minute once free space is above 4 GB (lifeboat.reserve event); see the helperd log",
        );
    }
    if free_mb == u64::MAX {
        // Missing, and whether that is expected depends on a measurement that failed: unknown is red.
        return l(
            "missing; free space unknown".into(),
            false,
            "statvfs of the state volume failed, so helperd cannot say the reserve should be missing",
        );
    }
    l(
        format!("not made: free {free} is not above {CREATE_ABOVE_MB} MB"),
        true,
        "helperd makes it only above 4 GB free",
    )
}

/// The `swap-reserve` line from the live box: none when the lifeboat is not installed or the reserve is off.
pub fn reserve_verify_now(cfg: &Config) -> Option<VerifyLine> {
    if !reserve_on(cfg) || !installed(cfg) {
        return None;
    }
    let present = bold_lifeboat_contract::reserve::present(&reserve_path(cfg), rules_owner(cfg));
    let says = read_status(cfg).and_then(|v| v.str_of("reserve"));
    Some(reserve_line(
        present,
        says.as_deref(),
        free_mb(),
        cfg.swap_reserve_bytes,
    ))
}

/// The pid of the running lifeboat: Ok(Some) running, Ok(None) not running, Err(why) not known. With launchctl
/// configured: the pid launchd reported for `co.boldos.lifeboat` (the probe thread's cached answer, `probe.rs`:
/// `status` never runs `launchctl` itself), and only when the process table shows it as root's `bold-lifeboat`.
/// Without (a test rig): a process named `bold-lifeboat` owned by this uid.
pub fn running_pid(
    cfg: &Config,
    probe: Option<&crate::probe::Cache>,
) -> Result<Option<i32>, String> {
    let uid = rules_owner(cfg);
    let launchd = if !cfg.launchctl.as_os_str().is_empty() && !cfg.test_mode {
        match crate::probe::launchd(
            probe,
            &crate::plists::label("lifeboat"),
            crate::probe::STALE,
        ) {
            crate::probe::Fact::Known { pid: None, .. } => return Ok(None),
            crate::probe::Fact::Known { pid: Some(p), .. } => Some(p),
            crate::probe::Fact::Unknown(why) => return Err(why),
        }
    } else {
        None
    };
    let table = bold_sys::proc_table().ok_or("the process table could not be read")?;
    let is_ours = |r: &&bold_sys::ProcRow| r.comm == "bold-lifeboat" && r.uid == uid && r.stat != 5;
    Ok(match launchd {
        Some(p) => {
            let pid = i32::try_from(p).map_err(|_| format!("launchd pid {p} is out of range"))?;
            table
                .iter()
                .filter(is_ours)
                .any(|r| r.pid == pid)
                .then_some(pid)
        }
        None => table.iter().find(is_ours).map(|r| r.pid),
    })
}

/// When the lifeboat released the swap reserve (wall-clock ms, its `status.json`): None when it says the reserve is
/// not released, or there is no readable status.
pub fn reserve_released_ts(cfg: &Config) -> Option<u64> {
    let st = read_status(cfg)?;
    if st.str_of("reserve").as_deref() != Some("released") {
        return None;
    }
    st.field("reserve_released_ts")
        .and_then(Value::as_f64)
        .filter(|t| *t > 0.0)
        .map(|t| t as u64)
}

pub(crate) fn read_status(cfg: &Config) -> Option<Value> {
    let (text, _) = crate::safe_read::read_to_string(
        &dir(cfg).join(bold_lifeboat_contract::log::STATUS),
        rules_owner(cfg),
        RULES_MAX,
    )
    .ok()?;
    json::parse(&text).ok()
}

/// For the verify line: is the lifeboat installed, and if not, does this release ship it?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// Its plist or its rules file exists.
    Installed,
    /// Not installed, but the current release ships `bin/bold-lifeboat`: red.
    Missing,
    /// Not installed and not shipped: no line.
    NotShipped,
}

/// Does the current release ship the lifeboat (`<current>/bin/bold-lifeboat`)?
pub fn ships(cfg: &Config) -> bool {
    crate::layout::target_of(cfg, "current")
        .is_some_and(|t| cfg.boldos_root.join(t).join("bin/bold-lifeboat").is_file())
}

/// Is the lifeboat installed at all (its plist or its rules file exists)?
pub fn installed(cfg: &Config) -> bool {
    crate::plists::path(cfg, "lifeboat").exists() || rules_path(cfg).exists()
}

/// The daemon's effective state from its status.json: (mode, rules accepted, rules text).
fn effective(st: Option<&Value>) -> (Option<String>, Option<bool>, Option<String>) {
    let Some(v) = st else {
        return (None, None, None);
    };
    (
        v.str_of("mode"),
        v.field("rules_ok").and_then(Value::as_bool),
        v.str_of("rules"),
    )
}

/// What `boldos status` shows. `mode` is what the daemon acts on (status.json); `configured_mode` is what the
/// rules file asks for. They differ when the daemon refused the file (it then runs dry).
/// `probe`: the running helperd's launchd answers (`Ctx::guard.probe`).
pub fn view(cfg: &Config, probe: Option<&crate::probe::Cache>) -> Value {
    if !installed(cfg) {
        return obj(vec![("installed", b(false)), ("ships", b(ships(cfg)))]);
    }
    let configured = read_rules_text(cfg)
        .ok()
        .and_then(|t| bold_lifeboat_contract::rules::parse(&t).ok())
        .map(|r| r.mode.name());
    let st = read_status(cfg);
    let (mode, rules_ok, rules) = effective(st.as_ref());
    let pid = running_pid(cfg, probe);
    let launchd_age = (!cfg.launchctl.as_os_str().is_empty() && !cfg.test_mode).then(|| {
        match crate::probe::launchd(
            probe,
            &crate::plists::label("lifeboat"),
            crate::probe::STALE,
        ) {
            crate::probe::Fact::Known { age, .. } => n(age.as_millis() as f64),
            crate::probe::Fact::Unknown(_) => Value::Null,
        }
    });
    let opt = |o: Option<String>| o.map_or(Value::Null, |x| s(&x));
    let field = |k: &str| {
        st.as_ref()
            .and_then(|v| v.field(k).cloned())
            .unwrap_or(Value::Null)
    };
    obj(vec![
        ("installed", b(true)),
        // null: not known (no fresh launchd answer, or no process table), with the reason in `running_unknown`.
        (
            "running",
            pid.as_ref().map_or(Value::Null, |p| b(p.is_some())),
        ),
        (
            "pid",
            pid.as_ref().ok().copied().flatten().map_or(Value::Null, n),
        ),
        (
            "running_unknown",
            pid.as_ref().err().map_or(Value::Null, |w| s(w)),
        ),
        ("launchd_age_ms", launchd_age.unwrap_or(Value::Null)),
        ("mode", opt(mode)),
        ("configured_mode", configured.map_or(Value::Null, s)),
        ("rules_ok", rules_ok.map_or(Value::Null, b)),
        ("rules", opt(rules)),
        ("last_resort", field("last_resort")),
        ("level", field("level")),
        ("last_event", field("last_event")),
        ("blind", field("blind")),
        ("polls", field("polls")),
        ("last_poll_ms", field("last_poll_ms")),
        ("counts", field("counts")),
        ("recent_kills", recent_kills(cfg)),
        ("last_overload", last_overload(cfg)),
    ])
}

/// How many kills `status.lifeboat.recent_kills` lists.
const RECENT_KILLS: usize = 5;
/// How much of the end of `lifeboat.jsonl` is read for them (a kill line is about 600 bytes).
const KILLS_TAIL: u64 = 256 << 10;

/// The last armed kills in the text of `lifeboat.jsonl` (`bold_lifeboat_contract::log::kills`), newest first, at
/// most `max`. Pure. Each entry: `ts` (wall ms), `tier`, `why` (the reason's first word), `name` (the program's file
/// name, no path), `pid`.
pub fn kills_from(text: &str, max: usize) -> Value {
    let out = bold_lifeboat_contract::log::kills(text)
        .into_iter()
        .rev()
        .take(max)
        .map(|k| {
            let name = k.path.rsplit('/').next().unwrap_or("");
            obj(vec![
                ("ts", n(k.ts)),
                ("tier", k.tier.as_deref().map_or(Value::Null, s)),
                ("why", s(&k.why)),
                ("name", s(name)),
                ("pid", n(f64::from(k.pid))),
            ])
        })
        .collect();
    Value::Arr(out)
}

/// Opens a file in the lifeboat's folder for reading: owned by the rules' owner, not a link. None: absent or refused.
fn open_log(cfg: &Config, name: &str) -> Option<std::fs::File> {
    crate::safe_read::open_regular(&dir(cfg).join(name), rules_owner(cfg), None).ok()
}

/// The last kills from the log and, right after a rotation, the rotated file (read-only; no new verb). null: the
/// log cannot be read; `[]`: no armed kill in its tail.
fn recent_kills(cfg: &Config) -> Value {
    use bold_lifeboat_contract::log::{recent_text, LOG, LOG_OLD};
    recent_text(|f| open_log(cfg, f), LOG, LOG_OLD, KILLS_TAIL)
        .map_or(Value::Null, |t| kills_from(&t, RECENT_KILLS))
}

/// How much of the end of the overload log (`crates/bold-lifeboat/src/overload.rs`, docs/parts/lifeboat.md "The overload
/// log") is read (a line is about 1-2 KiB).
const OVERLOAD_TAIL: u64 = 32 << 10;

/// The last overload window in the text of `overload.jsonl`: its last valid line. Pure. null: no line.
/// `{since_ts, ts, edge, open, minutes, why, worst: {name, class, mb}}`; `open` is true while the window has no
/// `close` line yet (the Mac is overloaded now, or the lifeboat stopped during it).
pub fn overload_from(text: &str) -> Value {
    let Some(v) = text
        .lines()
        .rev()
        .filter_map(|l| json::parse(l).ok())
        .find(|v| v.str_of("ev").as_deref() == Some("overload"))
    else {
        return Value::Null;
    };
    let num = |k: &str| v.num_of(k).map_or(Value::Null, n);
    let edge = v.str_of("edge").unwrap_or_default();
    let worst = v.field("worst").map_or(Value::Null, |w| {
        obj(vec![
            ("name", w.str_of("name").map_or(Value::Null, |x| s(&x))),
            ("class", w.str_of("class").map_or(Value::Null, |x| s(&x))),
            ("mb", w.num_of("mb").map_or(Value::Null, n)),
        ])
    });
    obj(vec![
        ("since_ts", num("since_ts")),
        ("ts", num("ts")),
        ("edge", s(&edge)),
        ("open", b(edge != "close")),
        ("minutes", num("minutes")),
        ("why", v.str_of("why").map_or(Value::Null, |x| s(&x))),
        ("worst", worst),
    ])
}

/// The last overload window (read-only; no new verb): the live file, else the rotated one. null: none, or unreadable.
pub(crate) fn last_overload(cfg: &Config) -> Value {
    use bold_lifeboat_contract::log::{tail_text, OVERLOAD, OVERLOAD_OLD};
    for name in [OVERLOAD, OVERLOAD_OLD] {
        if let Some(t) = open_log(cfg, name).and_then(|mut f| tail_text(&mut f, OVERLOAD_TAIL).ok())
        {
            let v = overload_from(&t);
            if !matches!(v, Value::Null) {
                return v;
            }
        }
    }
    Value::Null
}

fn line(want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine::new("guard", "lifeboat", want, got, ok, detail)
}

/// The `lifeboat` verify line, pure. `pid`: from launchd and the process table (`running_pid`; Err: not known, red
/// with the reason). `mode`: from the rules file (or status.json). `age_ms`: status.json's age (None: unreadable).
/// Returns None when the lifeboat is not installed.
pub fn verify_line(
    presence: Presence,
    pid: Result<Option<i32>, String>,
    mode: Option<&str>,
    rules_ok: Option<bool>,
    level: Option<&str>,
    age_ms: Option<i64>,
    band: Band,
) -> Option<VerifyLine> {
    let want = "bold-lifeboat running (process table)";
    if presence != Presence::Installed {
        // Silence only when this release has no lifeboat; one that ships it and is not installed is red.
        return (presence == Presence::Missing).then(|| {
            line(
                want,
                &format!(
                    "not installed: this release ships bold-lifeboat, but there is no {} plist and no rules file",
                    crate::plists::label("lifeboat")
                ),
                false,
                "helperd installs it at its next start (lifeboat.reconcile event); restart helperd, or see \
                 status.lifeboat and the helperd log",
            )
        });
    }
    let mode = mode.unwrap_or("unknown");
    let pid = match pid {
        Ok(p) => p,
        Err(why) => {
            return Some(line(
                want,
                &format!("unknown: {why}"),
                false,
                &format!(
                    "helperd has no fresh launchd answer for {l}, so it cannot say the last-resort killer runs; \
                     launchctl print system/{l} (it may hang if launchd is blocked)",
                    l = crate::plists::label("lifeboat")
                ),
            ))
        }
    };
    let Some(pid) = pid else {
        return Some(line(
            want,
            &format!("no running bold-lifeboat process (mode {mode})"),
            false,
            &format!(
                "the last-resort killer is down; launchctl print system/{}, then its log in {}/lifeboat.jsonl",
                crate::plists::label("lifeboat"),
                bold_proto::paths::LIFEBOAT_DIR
            ),
        ));
    };
    let stale = age_ms.is_none_or(|a| a > STATUS_STALE_MS);
    let level = level.unwrap_or("unknown");
    if !stale {
        if rules_ok == Some(false) {
            return Some(line(
                want,
                &format!("pid {pid}, mode {mode} (rules refused), level {level}"),
                false,
                "the lifeboat refused its rules file and runs dry; see status lifeboat.rules, then \
                 boldos lifeboat disarm to write the default rules",
            ));
        }
        return Some(line(
            want,
            &format!("pid {pid}, mode {mode}, level {level}"),
            true,
            "",
        ));
    }
    let age = age_ms.map_or("no readable status.json".into(), |a| {
        format!("status.json is {} s old", a / 1000)
    });
    if band == Band::Critical {
        return Some(line(
            want,
            &format!("pid {pid}, mode {mode}, level unknown"),
            true,
            &format!(
                "{age} on a full disk: the lifeboat cannot write its status there; it runs (process table)"
            ),
        ));
    }
    Some(line(
        want,
        &format!("pid {pid} runs, mode {mode}, but {age}"),
        false,
        "bold-lifeboat runs on a disk with room yet does not write status.json: it may be stuck",
    ))
}

/// The modes as the verify line shows them. The lifeboat has two tiers with separate modes: the normal tier (`mode`)
/// and the last-resort tier (`last_resort`, armed by default). The last-resort tier may kill while the rules are in
/// dry run (the test Mac, 2026-12-14: "mode dry-run" stood beside two last-resort kills), so both are always named.
/// A status.json with no `last_resort` key (an older daemon) gives the normal tier only.
pub fn mode_label(mode: Option<&str>, last_resort: Option<&str>) -> Option<String> {
    let m = mode?;
    Some(match last_resort {
        Some(lr) => format!("normal tier {m}, last-resort tier {lr}"),
        None => format!("normal tier {m}"),
    })
}

/// The line from the live box. `probe`: as for `view`.
pub fn verify_now(
    cfg: &Config,
    probe: Option<&crate::probe::Cache>,
    band: Band,
) -> Option<VerifyLine> {
    let st = read_status(cfg);
    let age = std::fs::metadata(dir(cfg).join(bold_lifeboat_contract::log::STATUS))
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let (mode, rules_ok, _) = effective(st.as_ref());
    let last_resort = st.as_ref().and_then(|v| v.str_of("last_resort"));
    let mode = mode_label(mode.as_deref(), last_resort.as_deref());
    let presence = if installed(cfg) {
        Presence::Installed
    } else if ships(cfg) {
        Presence::Missing
    } else {
        Presence::NotShipped
    };
    verify_line(
        presence,
        running_pid(cfg, probe),
        mode.as_deref(),
        rules_ok,
        st.as_ref().and_then(|v| v.str_of("level")).as_deref(),
        age.filter(|_| st.is_some()),
        band,
    )
}

/// The `lifeboat-mlock` verify line, pure. `m`: the `mlock` object of the lifeboat's status.json
/// (`{text_kb, stack_kb, error}`, `bold_lifeboat_contract::mlock`). None when there is none (a lifeboat from before the
/// lock, or no status yet). Always ok: a lock that failed leaves the lifeboat running unlocked, which is how it ran
/// before, so it never turns verify red; `got` and `detail` say what is locked and why the rest is not.
pub fn mlock_line(m: Option<&Value>) -> Option<VerifyLine> {
    let m = m?;
    let kb = |k: &str| m.num_of(k).map_or(0, |v| v as u64);
    let (text, stack) = (kb("text_kb"), kb("stack_kb"));
    let err = m.str_of("error");
    let (got, detail) = match err.as_deref() {
        None => (format!("locked: text {text} KiB, stack {stack} KiB"), String::new()),
        Some(e) if e == bold_lifeboat_contract::mlock::TEXT_REFUSED => (
            format!("stack {stack} KiB locked; text not locked (EPERM)"),
            "expected on Apple silicon: XNU refuses to wire the executable pages of a signed process \
             (code signing), root or not; the stack lock is the part that works"
                .to_string(),
        ),
        Some(e) => (
            format!("not all locked ({e}); text {text} KiB, stack {stack} KiB locked"),
            "not red: the lifeboat runs, with the unlocked part able to fault near the kernel reserve; \
             see the mlock line in lifeboat.jsonl"
                .to_string(),
        ),
    };
    Some(VerifyLine {
        module: "guard".into(),
        check: "lifeboat-mlock".into(),
        want: "the lifeboat's text and stack locked in RAM (mlock at start)".into(),
        got,
        ok: true,
        detail,
        ..Default::default()
    })
}

/// The `lifeboat-mlock` line from the live box: none when the lifeboat is not installed or its status.json has no
/// `mlock`.
pub fn mlock_verify_now(cfg: &Config) -> Option<VerifyLine> {
    if !installed(cfg) {
        return None;
    }
    mlock_line(read_status(cfg).as_ref().and_then(|v| v.field("mlock")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pkg scripts write the same two rules files with `printf`: `postinstall` the default rules on a first
    /// install, `uninstall` the disarmed rules before it stops the lifeboat. Their text must be these functions'.
    #[test]
    fn the_pkg_scripts_write_the_same_rules_text() {
        let format_in = |file: &str, needle: &str| -> String {
            let path = format!(
                "{}/../../scripts/release/pkg/{file}",
                env!("CARGO_MANIFEST_DIR")
            );
            let text = std::fs::read_to_string(&path).unwrap();
            let line = text
                .lines()
                .find(|l| l.contains("printf '") && l.contains(needle))
                .unwrap_or_else(|| panic!("no printf of {needle} in {file}"));
            let from = line.find("printf '").unwrap() + "printf '".len();
            let len = line[from..].find('\'').unwrap();
            line[from..from + len]
                .replace("%s", "303")
                .replace("\\n", "\n")
        };
        assert_eq!(
            format_in("postinstall", r#"{"v":1,"mode":"dry-run","uids""#),
            default_rules(303)
        );
        assert_eq!(
            format_in("uninstall", r#""last_resort":"dry-run""#),
            disarmed_rules(303)
        );
        assert_eq!(
            format_in("postinstall", r#""maintenance":null"#),
            personal_rules(303)
        );
        // Negative control: the two texts differ, so each check is not vacuous.
        assert_ne!(default_rules(303), disarmed_rules(303));
    }

    /// status never waits for launchd: with a launchctl that would hang, `view` answers at once from the probe's
    /// cache, and with no answer there `running` is null with the reason (survival scenario 7).
    #[test]
    fn status_reads_the_cached_launchd_answer_and_never_runs_launchctl() {
        let root = std::env::temp_dir().join(format!("bhl-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/lifeboat")).unwrap();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        // Not test mode: the production path, the one that ran `launchctl print` with a 30 s timeout.
        cfg.test_mode = false;
        let hang = root.join("hang-launchctl");
        std::fs::write(
            &hang,
            format!(
                "#!/bin/sh\ntouch '{}'\nsleep 30\n",
                root.join("ran").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        cfg.launchctl = hang;
        std::fs::write(rules_path(&cfg), default_rules(1)).unwrap();
        let cache = crate::probe::Cache::default();
        let t = std::time::Instant::now();
        let v = view(&cfg, Some(&cache));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            t.elapsed()
        );
        assert!(!root.join("ran").exists(), "status ran launchctl");
        assert!(
            !matches!(v.field("running"), Some(Value::Bool(_))),
            "running is null, not a bool: {v:?}"
        );
        assert!(v
            .str_of("running_unknown")
            .is_some_and(|w| w.contains("has not run")));
        let l = verify_now(&cfg, Some(&cache), Band::Ok).unwrap();
        assert!(!l.ok && l.got.starts_with("unknown"), "{}", l.got);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn both_tiers_are_named_and_only_armed_kills_are_listed_newest_first() {
        assert_eq!(
            mode_label(Some("dry-run"), Some("armed")).as_deref(),
            Some("normal tier dry-run, last-resort tier armed")
        );
        assert_eq!(
            mode_label(Some("armed"), Some("armed")).as_deref(),
            Some("normal tier armed, last-resort tier armed")
        );
        // negative controls: no last-resort field (older daemon), no mode
        assert_eq!(
            mode_label(Some("dry-run"), None).as_deref(),
            Some("normal tier dry-run")
        );
        assert_eq!(mode_label(None, Some("armed")), None);
        let log = concat!(
            r#"{"ts":1000,"ev":"kill","mode":"armed","tier":"last-resort","pid":50,"path":"/usr/bin/perl","reason":"last-resort: 2 GB"}"#,
            "\n",
            r#"{"ts":2000,"ev":"would-kill","mode":"dry-run","tier":"normal","pid":51,"path":"/bin/a","reason":"cpu-spin"}"#,
            "\n",
            "not json\n",
            r#"{"ts":3000,"ev":"term","mode":"armed","tier":"normal","pid":52,"path":"/x/y/spinner","reason":"runaway: grew"}"#,
            "\n",
        );
        let k = kills_from(log, 5);
        let a = k.as_arr().unwrap();
        assert_eq!(a.len(), 2, "the would-kill and the junk line are skipped");
        assert_eq!(a[0].str_of("name").as_deref(), Some("spinner"));
        assert_eq!(a[0].str_of("why").as_deref(), Some("runaway"));
        assert_eq!(a[1].str_of("tier").as_deref(), Some("last-resort"));
        assert_eq!(kills_from(log, 1).as_arr().unwrap().len(), 1);
        let ov = concat!(
            r#"{"ts":5000,"ev":"overload","edge":"open","since_ts":4000,"minutes":0.0,"why":"load"}"#,
            "\n",
            r#"{"ts":9000,"ev":"overload","edge":"close","since_ts":4000,"minutes":12.5,"why":"load,compressed","worst":{"name":"Xcode","class":"owner","mb":9216}}"#,
            "\n",
            "cut li",
        );
        let v = overload_from(ov);
        assert_eq!(v.field("open").and_then(Value::as_bool), Some(false));
        assert_eq!(v.num_of("minutes"), Some(12.5));
        let w = v.field("worst").unwrap();
        assert_eq!(w.str_of("name").as_deref(), Some("Xcode"));
        assert!(matches!(overload_from("junk\n"), Value::Null));
    }

    #[test]
    fn the_line_follows_the_process_table_and_reads_a_stale_status_on_a_full_disk_as_unknown() {
        let l = |pid, age, band| {
            verify_line(
                Presence::Installed,
                pid,
                Some("dry-run"),
                Some(true),
                Some("normal"),
                age,
                band,
            )
        };
        assert!(
            verify_line(
                Presence::NotShipped,
                Ok(None),
                None,
                None,
                None,
                None,
                Band::Ok
            )
            .is_none(),
            "not installed and not shipped: no line"
        );
        // A release that ships the lifeboat with none installed is red, never silent.
        let missing = verify_line(
            Presence::Missing,
            Ok(None),
            None,
            None,
            None,
            None,
            Band::Ok,
        )
        .unwrap();
        assert!(
            !missing.ok && missing.got.starts_with("not installed"),
            "{}",
            missing.got
        );
        let down = l(Ok(None), Some(1_000), Band::Ok).unwrap();
        assert!(
            !down.ok && down.got.contains("no running"),
            "a fresh status file does not make it alive"
        );
        let ok = l(Ok(Some(7)), Some(1_000), Band::Ok).unwrap();
        assert!(ok.ok && ok.got.contains("mode dry-run"), "{}", ok.got);
        let full = l(Ok(Some(7)), Some(600_000), Band::Critical).unwrap();
        assert!(full.ok && full.got.contains("unknown") && full.detail.contains("full disk"));
        // Negative control: the same stale file on a disk with room is red.
        assert!(!l(Ok(Some(7)), Some(600_000), Band::Ok).unwrap().ok);
        assert!(
            !l(Ok(Some(7)), None, Band::Ok).unwrap().ok,
            "no status file at all"
        );
        // The daemon refused its rules (it runs dry): red, with the effective mode.
        let refused = verify_line(
            Presence::Installed,
            Ok(Some(7)),
            Some("dry-run"),
            Some(false),
            Some("normal"),
            Some(1_000),
            Band::Ok,
        )
        .unwrap();
        assert!(
            !refused.ok && refused.got.contains("rules refused"),
            "{}",
            refused.got
        );
        // No fresh launchd answer: red and says unknown, whatever status.json says (it was "not running" or, with
        // a stale cached pid, "running" before 2026-12-12).
        let unknown = l(
            Err("launchd's last answer is 95 s old".into()),
            Some(1_000),
            Band::Ok,
        )
        .unwrap();
        assert!(
            !unknown.ok && unknown.got.starts_with("unknown") && unknown.got.contains("95 s old"),
            "{}",
            unknown.got
        );
    }

    #[test]
    fn the_swap_reserve_line_is_red_only_when_missing_with_room_to_make_it() {
        let w = 500 << 20;
        let ok = reserve_line(true, Some("present"), 9_000, w);
        assert!(ok.ok && ok.check == "swap-reserve" && ok.got == "present");
        let rel = reserve_line(false, Some("released"), 9_000, w);
        assert!(rel.ok && rel.got.starts_with("released"), "{}", rel.got);
        let low = reserve_line(false, Some("absent"), 3_000, w);
        assert!(low.ok && low.got.starts_with("not made"), "{}", low.got);
        // Free space unknown: red and says so (it read as ok before 2026-12-12).
        let unknown = reserve_line(false, None, u64::MAX, w);
        assert!(
            !unknown.ok && unknown.got.contains("unknown"),
            "{}",
            unknown.got
        );
        // Negative control: the same missing file, not released, with room: red.
        let miss = reserve_line(false, Some("absent"), 9_000, w);
        assert!(!miss.ok && miss.got.starts_with("missing"), "{}", miss.got);
        assert!(!reserve_line(false, None, 9_000, w).ok, "no status");
    }

    #[test]
    fn the_swap_reserve_is_made_of_real_blocks_only_above_the_high_mark() {
        use std::os::unix::fs::MetadataExt;
        let d = std::env::temp_dir().join(format!("helperd-swapres-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut cfg = Config::under(&d, &d);
        cfg.test_mode = true;
        cfg.swap_reserve_bytes = 3 << 20;
        assert_eq!(
            ensure_reserve(&cfg, 9_000),
            Reserve::Off,
            "test mode, no fake disk"
        );
        cfg.disk_fake = Some(d.join("free"));
        // Negative control: below the high mark nothing is written.
        assert_eq!(ensure_reserve(&cfg, 4_096), Reserve::LowDisk(4_096));
        assert!(!reserve_path(&cfg).exists());
        assert_eq!(ensure_reserve(&cfg, 9_000), Reserve::Made(3 << 20));
        let m = std::fs::metadata(reserve_path(&cfg)).unwrap();
        assert_eq!((m.len(), m.mode() & 0o777), (3 << 20, 0o600));
        assert!(m.blocks() * 512 >= m.len(), "real blocks, not sparse");
        assert!(
            !dir(&cfg).join(".swap.reserve.new").exists(),
            "no temp left"
        );
        assert_eq!(ensure_reserve(&cfg, 9_000), Reserve::Present);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recent_kills_read_the_rotated_log_and_refuse_a_link() {
        let d = std::env::temp_dir().join(format!("helperd-lbkills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut cfg = Config::under(&d, &d);
        cfg.test_mode = true;
        std::fs::create_dir_all(dir(&cfg)).unwrap();
        let kill = |pid: i32| {
            format!(
                r#"{{"ts":5,"ev":"kill","mode":"armed","tier":"normal","pid":{pid},"path":"/x/a","reason":"disposable: x"}}"#
            )
        };
        std::fs::write(
            dir(&cfg).join("lifeboat.jsonl.1"),
            format!("{}\n", kill(11)),
        )
        .unwrap();
        std::fs::write(dir(&cfg).join("lifeboat.jsonl"), "").unwrap();
        let pids = |v: Value| -> Vec<f64> {
            v.as_arr()
                .unwrap()
                .iter()
                .filter_map(|k| k.num_of("pid"))
                .collect()
        };
        // Before 2026-12-16 only the live file was read: an empty one right after a rotation showed no kills.
        assert_eq!(pids(recent_kills(&cfg)), [11.0], "the rotated file is read");
        std::fs::write(dir(&cfg).join("lifeboat.jsonl"), format!("{}\n", kill(22))).unwrap();
        assert_eq!(pids(recent_kills(&cfg)), [22.0, 11.0], "newest first");
        // Negative control: a link in place of the live log is refused (the checked open).
        std::fs::remove_file(dir(&cfg).join("lifeboat.jsonl")).unwrap();
        std::os::unix::fs::symlink(
            dir(&cfg).join("lifeboat.jsonl.1"),
            dir(&cfg).join("lifeboat.jsonl"),
        )
        .unwrap();
        assert!(
            matches!(recent_kills(&cfg), Value::Null),
            "a link is not followed"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    const GOOD: &str = r#"{"v":1,"mode":"dry-run","uids":[201],"protect":[{"name":"x"}]}"#;

    #[test]
    fn arming_uses_the_lifeboat_parser_and_changes_only_the_mode() {
        let a = next_rules(Ok(GOOD), true, Some(201)).unwrap().unwrap();
        let r = bold_lifeboat_contract::rules::parse(&a).unwrap();
        assert_eq!(r.mode, bold_lifeboat_contract::rules::Mode::Armed);
        assert_eq!(r.protect.len(), 1, "the rest is kept");
        assert_eq!(
            next_rules(Ok(&a), true, Some(201)).unwrap(),
            None,
            "already armed"
        );
        // Negative controls: a file the lifeboat would refuse is never armed (a foreign version, an unknown key,
        // uid 0), nor a missing one.
        for bad in [
            r#"{"v":2,"mode":"dry-run","uids":[201]}"#,
            r#"{"v":1,"mode":"dry-run","uids":[201],"typo":1}"#,
            r#"{"v":1,"mode":"dry-run","uids":[0]}"#,
        ] {
            assert!(next_rules(Ok(bad), true, Some(201)).is_err(), "{bad}");
        }
        assert!(next_rules(Err("no file"), true, Some(201)).is_err());
    }

    #[test]
    fn disarm_always_lands_and_writes_defaults_over_a_bad_file() {
        let armed = next_rules(Ok(GOOD), true, Some(201)).unwrap().unwrap();
        let d = next_rules(Ok(&armed), false, Some(201)).unwrap().unwrap();
        let r = bold_lifeboat_contract::rules::parse(&d).unwrap();
        assert_eq!(r.mode, bold_lifeboat_contract::rules::Mode::DryRun);
        assert_eq!(r.protect.len(), 1, "a good file keeps its keys");
        // A file that does not parse, or no file at all: the default dry-run rules.
        for cur in [
            Ok("garbage"),
            Ok(r#"{"v":1,"mode":"armed","uids":[201],"typo":1}"#),
            Err("unsafe"),
        ] {
            let out = next_rules(cur, false, Some(201)).unwrap().unwrap();
            assert_eq!(out, disarmed_rules(201));
            let r = bold_lifeboat_contract::rules::parse(&out).unwrap();
            assert_eq!(
                r.last_resort,
                bold_lifeboat_contract::rules::LastResort::DryRun
            );
        }
        // GOOD has no last_resort, so its tier is armed: disarm writes last_resort dry-run.
        let d = next_rules(Ok(GOOD), false, Some(201)).unwrap().unwrap();
        assert_eq!(
            bold_lifeboat_contract::rules::parse(&d)
                .unwrap()
                .last_resort,
            bold_lifeboat_contract::rules::LastResort::DryRun
        );
        // Negative control: disarming a file with both tiers in dry run writes nothing.
        assert_eq!(next_rules(Ok(&d), false, Some(201)).unwrap(), None);
        // An armed last-resort tier is disarmed too, even when the main mode is already dry-run; arming leaves it.
        let lr = r#"{"v":1,"mode":"dry-run","last_resort":"armed","uids":[201]}"#;
        let d = next_rules(Ok(lr), false, Some(201)).unwrap().unwrap();
        let r = bold_lifeboat_contract::rules::parse(&d).unwrap();
        assert_eq!(
            r.last_resort,
            bold_lifeboat_contract::rules::LastResort::DryRun
        );
        let a = next_rules(Ok(lr), true, Some(201)).unwrap().unwrap();
        let r = bold_lifeboat_contract::rules::parse(&a).unwrap();
        assert_eq!(
            r.last_resort,
            bold_lifeboat_contract::rules::LastResort::Armed
        );
    }

    /// The write that arms and disarms (`store::write_owned`): the file lands whole, mode 0644, with no temp file
    /// left; a stale temp file does not block it; a disarm takes the name back from a symlink and does not write
    /// through it.
    #[test]
    fn arm_and_disarm_write_the_rules_file_atomically() {
        use std::os::unix::fs::MetadataExt;
        let d = std::env::temp_dir().join(format!("helperd-lbrules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut cfg = Config::under(&d, &d);
        cfg.test_mode = true;
        cfg.svc_uid = Some(201);
        assert!(ensure_rules(&cfg).unwrap(), "the defaults are written");
        let mode = |cfg: &Config| {
            let t = std::fs::read_to_string(rules_path(cfg)).unwrap();
            bold_lifeboat_contract::rules::parse(&t).unwrap().mode
        };
        assert_eq!(mode(&cfg), bold_lifeboat_contract::rules::Mode::DryRun);
        std::fs::write(dir(&cfg).join(".rules.json.new"), "stale").unwrap();
        assert_eq!(set_mode(&cfg, true).unwrap(), (true, "armed"));
        assert_eq!(mode(&cfg), bold_lifeboat_contract::rules::Mode::Armed);
        let m = std::fs::metadata(rules_path(&cfg)).unwrap();
        assert_eq!(m.mode() & 0o777, 0o644);
        let names: Vec<String> = std::fs::read_dir(dir(&cfg))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["rules.json"], "no temp file is left");
        assert_eq!(set_mode(&cfg, true).unwrap(), (false, "armed"), "no change");
        // A symlink in place of the file: arm refuses, disarm writes the defaults over the name, not the target.
        let victim = d.join("victim");
        std::fs::write(&victim, "precious").unwrap();
        std::fs::remove_file(rules_path(&cfg)).unwrap();
        std::os::unix::fs::symlink(&victim, rules_path(&cfg)).unwrap();
        assert!(set_mode(&cfg, true).is_err());
        assert_eq!(set_mode(&cfg, false).unwrap(), (true, "dry-run"));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert_eq!(
            std::fs::read_to_string(rules_path(&cfg)).unwrap(),
            disarmed_rules(201)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_default_rules_parse_as_dry_run_for_the_service_uid() {
        let r = bold_lifeboat_contract::rules::parse(&default_rules(201)).unwrap();
        assert_eq!(r.mode, bold_lifeboat_contract::rules::Mode::DryRun);
        assert_eq!(r.uids, vec![201]);
    }

    /// The personal preset: the rules hold both tiers in dry run, scoped to the service user, with no maintenance
    /// target. The default rules arm the last resort (an absent key), which is why the preset pins it.
    #[test]
    fn the_personal_rules_hold_the_last_resort_and_maintenance_in_dry_run() {
        use bold_lifeboat_contract::rules::{parse, LastResort, Mode};
        let r = parse(&personal_rules(201)).unwrap();
        assert_eq!(
            (r.mode, r.last_resort, r.uids.clone()),
            (Mode::DryRun, LastResort::DryRun, vec![201])
        );
        assert!(r.maintenance.targets.is_empty(), "maintenance: null");
        let d = parse(&default_rules(201)).unwrap();
        assert_eq!(
            d.last_resort,
            LastResort::Armed,
            "the control: the default arms it"
        );
        assert!(!d.maintenance.targets.is_empty());
        assert_eq!(rules_for("personal", 201), personal_rules(201));
        assert_eq!(rules_for("server", 201), default_rules(201));
        assert_eq!(rules_for("shared", 201), default_rules(201));
    }

    /// `personal_pins` fills only what is absent: the owner's armed last resort and an owner's maintenance list are
    /// kept, a second run changes nothing, and a file the lifeboat refuses is left alone.
    #[test]
    fn the_personal_pins_fill_absent_keys_and_keep_the_owners_values() {
        use bold_lifeboat_contract::rules::{parse, LastResort};
        let pinned = personal_pins(&default_rules(201)).expect("the default rules get both pins");
        let r = parse(&pinned).unwrap();
        assert_eq!(r.last_resort, LastResort::DryRun);
        assert!(r.maintenance.targets.is_empty());
        assert_eq!(personal_pins(&pinned), None, "idempotent");
        assert_eq!(personal_pins(&personal_rules(201)), None);
        let armed = r#"{"v":1,"mode":"armed","last_resort":"armed","uids":[201]}"#;
        let kept = parse(&personal_pins(armed).unwrap()).unwrap();
        assert_eq!(
            kept.last_resort,
            LastResort::Armed,
            "the owner armed it: kept"
        );
        assert!(
            kept.maintenance.targets.is_empty(),
            "the absent one is pinned"
        );
        assert_eq!(
            personal_pins(r#"{"v":1,"mode":"dry-run","uids":[0]}"#),
            None,
            "refused file"
        );
        assert_eq!(personal_pins("not json"), None);
    }

    /// A disarm at the same moment as setup's pins, or as an arm that read an armed file: the disarm that answered ok
    /// is never undone by the other call's copy of the old text.
    #[test]
    fn a_disarm_is_not_lost_to_a_rules_write_at_the_same_moment() {
        let d = std::env::temp_dir().join(format!("helperd-lbrace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut cfg = Config::under(&d, &d);
        cfg.test_mode = true;
        cfg.svc_uid = Some(201);
        std::fs::create_dir_all(dir(&cfg)).unwrap();
        for i in 0..200 {
            std::fs::write(rules_path(&cfg), r#"{"v":1,"mode":"armed","uids":[201]}"#).unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|t| {
                t.spawn(|| {
                    start.wait();
                    pin_personal(&cfg).unwrap();
                });
                start.wait();
                assert_eq!(set_mode(&cfg, false).unwrap(), (true, "dry-run"));
            });
            let t = std::fs::read_to_string(rules_path(&cfg)).unwrap();
            let r = bold_lifeboat_contract::rules::parse(&t).unwrap();
            assert_eq!(
                r.mode,
                bold_lifeboat_contract::rules::Mode::DryRun,
                "round {i}: {t}"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A box seeded `personal` gets the personal rules from `ensure_rules`, and setup with `personal` pins a file
    /// that a server-seeded install wrote; another preset changes nothing.
    #[test]
    fn ensure_rules_and_setup_follow_the_seeded_preset() {
        let d = std::env::temp_dir().join(format!("helperd-lbpersonal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut cfg = Config::under(&d, &d);
        cfg.test_mode = true;
        cfg.svc_uid = Some(201);
        std::fs::create_dir_all(&cfg.state).unwrap();
        std::fs::write(cfg.state.join("preset"), "personal\n").unwrap();
        assert!(ensure_rules(&cfg).unwrap());
        assert_eq!(
            std::fs::read_to_string(rules_path(&cfg)).unwrap(),
            personal_rules(201)
        );
        std::fs::write(rules_path(&cfg), default_rules(201)).unwrap();
        pin_for_preset(&cfg, "server");
        assert_eq!(
            std::fs::read_to_string(rules_path(&cfg)).unwrap(),
            default_rules(201)
        );
        pin_for_preset(&cfg, "personal");
        let r = bold_lifeboat_contract::rules::parse(
            &std::fs::read_to_string(rules_path(&cfg)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            r.last_resort,
            bold_lifeboat_contract::rules::LastResort::DryRun
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_mlock_line_is_never_red_and_says_what_is_locked() {
        let p = |t: &str| json::parse(t).unwrap();
        assert!(
            mlock_line(None).is_none(),
            "no mlock in status.json: no line"
        );
        let ok = mlock_line(Some(&p(r#"{"text_kb":1024,"stack_kb":304,"error":null}"#))).unwrap();
        assert!(ok.ok && ok.check == "lifeboat-mlock" && ok.module == "guard");
        assert_eq!(ok.got, "locked: text 1024 KiB, stack 304 KiB");
        let text = mlock_line(Some(&p(&format!(
            r#"{{"text_kb":0,"stack_kb":304,"error":"{}"}}"#,
            bold_lifeboat_contract::mlock::TEXT_REFUSED
        ))))
        .unwrap();
        assert!(
            text.ok && text.got.contains("text not locked") && text.detail.contains("code signing")
        );
        let other = mlock_line(Some(&p(
            r#"{"text_kb":0,"stack_kb":0,"error":"stack: errno 12 (ENOMEM)"}"#,
        )))
        .unwrap();
        assert!(other.ok, "a failed lock is not red");
        assert!(other.got.contains("ENOMEM") && other.detail.contains("not red"));
    }

    /// The start reconcile and the probe thread both make a missing reserve, at the same moment on a first start. On
    /// a MacBook (2026-12-21) each removed the other's temp file, both failed, and it was made a minute later.
    #[test]
    fn two_makers_at_once_make_one_reserve_and_neither_fails() {
        let d = std::env::temp_dir().join(format!("helperd-lbtwo-{}", std::process::id()));
        for round in 0..20 {
            let _ = std::fs::remove_dir_all(&d);
            let mut cfg = Config::under(&d, &d);
            cfg.test_mode = true;
            cfg.swap_reserve_bytes = 4 << 20;
            cfg.disk_fake = Some(d.join("free"));
            let go = std::sync::Barrier::new(2);
            let make = || {
                go.wait();
                ensure_reserve(&cfg, 9_000)
            };
            let (a, b) = std::thread::scope(|sc| {
                let (a, b) = (sc.spawn(make), sc.spawn(make));
                (a.join().unwrap(), b.join().unwrap())
            });
            let made = [&a, &b]
                .iter()
                .filter(|r| ***r == Reserve::Made(4 << 20))
                .count();
            let there = [&a, &b].iter().filter(|r| ***r == Reserve::Present).count();
            assert_eq!((made, there), (1, 1), "round {round}: {a:?} {b:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
