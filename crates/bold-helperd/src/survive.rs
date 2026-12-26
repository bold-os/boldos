//! Survival (`docs/history/architecture-v0.1.md` section 10): the proof that the box comes back from a reboot with nobody
//! logged in, and the badge that says whether the proof still fits the box.
//!
//! - **State hash.** SHA-256 over the release version, `registry.json`, the receipts and the macOS build, in
//!   a fixed order (`state_hash`, pure). A report carries the hash of the state it proved. Any committed
//!   transaction (it writes a receipt), a registry change or a macOS update changes the hash.
//! - **`survive.pre`** (`pre`): refuses a red baseline, saves `<state>/survive/baseline.json` (verify lines,
//!   boot time, every `expect: up` row with its pid, the state hash) and installs the one-shot LaunchDaemon
//!   `co.boldos.survive-post` (RunAtLoad, in the LaunchDaemons directory). The human then reboots.
//! - **`post`** runs from that job at boot, as root, with no login, as `bold-helperd --survive-post`. It
//!   watches for a bounded time and passes only with a changed boot time, zero red checks, every baseline row
//!   running on a new pid and every `health` command of those rows passing (`judge`, pure). A health command
//!   that exits 0 with a first line `skip: ...` (the `bold-canary` contract) is a skip, not a pass: the line stays
//!   green but reads `skip`, and the badge says that no generation ran (`skipped`, never `proven`). It writes
//!   `survival-<ts>.json` and `.md` under the state root, then removes its job. It never needs helperd.
//! - **`survive`** (`status`): the newest report and the badge.
//!
//! Every tool path comes from `Config` (`sw_vers`, `sysctl`, `launchctl`, `sup_exe`), so tests use fakes.

use crate::answer::refuse;
use crate::applines;
use crate::crypto::Sha256;
use crate::exec::{self, Outcome};
use crate::store::{self, ni};
use crate::tree::{Budget, Tree};
use crate::{deadman, expose, modrun, registry, Config};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_stamp, fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode, VerifyLine};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const LABEL: &str = bold_proto::paths::SURVIVE_LABEL;
/// The flag of `bold-helperd` that runs `post` and exits.
pub const POST_FLAG: &str = "--survive-post";
const CANARY_TIMEOUT_S: f64 = 10.0;

pub fn dir(cfg: &Config) -> PathBuf {
    cfg.state.join("survive")
}

pub fn plist_path(cfg: &Config) -> PathBuf {
    cfg.launch_daemons.join(format!("{LABEL}.plist"))
}

fn baseline_path(cfg: &Config) -> PathBuf {
    dir(cfg).join("baseline.json")
}

// ── the state hash ──────────────────────────────────────────────────────────────────────────────

/// What the hash covers. `receipts` is `(file name, bytes)` in any order: the hash sorts them.
pub struct HashInput<'a> {
    pub version: &'a str,
    pub registry: &'a [u8],
    pub receipts: &'a [(String, Vec<u8>)],
    pub macos: &'a str,
}

/// A hex SHA-256 over four fields in a fixed order (version, registry, receipts by file name, macOS build).
/// Each field is written as `tag NUL decimal-length ':' bytes`, so no field can bleed into the next.
pub fn state_hash(i: &HashInput<'_>) -> String {
    fn field(h: &mut Sha256, tag: &str, bytes: &[u8]) {
        h.update(tag.as_bytes());
        h.update(&[0]);
        h.update(bytes.len().to_string().as_bytes());
        h.update(b":");
        h.update(bytes);
    }
    let mut h = Sha256::default();
    field(&mut h, "boldos-state/1", b"");
    field(&mut h, "version", i.version.as_bytes());
    field(&mut h, "registry", i.registry);
    let sorted: BTreeMap<&str, &[u8]> = i
        .receipts
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    field(&mut h, "receipts", sorted.len().to_string().as_bytes());
    for (name, data) in sorted {
        field(&mut h, "receipt-name", name.as_bytes());
        field(&mut h, "receipt", data);
    }
    field(&mut h, "macos", i.macos.as_bytes());
    crate::crypto::hex(&h.finish())
}

/// `sw_vers -buildVersion`, or `unknown` when it does not run.
pub fn macos_build(cfg: &Config) -> String {
    let mut c = Command::new(&cfg.sw_vers);
    c.arg("-buildVersion");
    let o = exec::run_command(c, Duration::from_secs(10));
    let t = o.stdout.trim();
    if o.success() && !t.is_empty() {
        t.to_string()
    } else {
        "unknown".to_string()
    }
}

/// The installed release: `<boldos_root>/current/VERSION`, else this binary's version.
pub fn release_version(cfg: &Config) -> String {
    std::fs::read_to_string(cfg.boldos_root.join("current/VERSION"))
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| crate::VERSION.to_string())
}

fn registry_path(cfg: &Config) -> PathBuf {
    Tree::Main.registry_path(cfg)
}

/// The hash of the box as it is now.
pub fn current_hash(cfg: &Config) -> String {
    let receipts: Vec<(String, Vec<u8>)> = std::fs::read_dir(cfg.state.join("receipts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let data = std::fs::read(e.path()).ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), data))
        })
        .collect();
    state_hash(&HashInput {
        version: &release_version(cfg),
        registry: &std::fs::read(registry_path(cfg)).unwrap_or_default(),
        receipts: &receipts,
        macos: &macos_build(cfg),
    })
}

// ── the box now ─────────────────────────────────────────────────────────────────────────────────

/// The seconds in `sysctl kern.boottime` (`{ sec = 1765432100, usec = 12 } Mon Dec ...`).
pub fn parse_boot_sec(text: &str) -> Option<i64> {
    let rest = text.split("sec = ").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

pub fn boot_sec(cfg: &Config) -> Option<i64> {
    let mut c = Command::new(&cfg.sysctl);
    c.args(["-n", "kern.boottime"]);
    let o = exec::run_command(c, Duration::from_secs(10));
    if o.success() {
        parse_boot_sec(&o.stdout)
    } else {
        None
    }
}

/// The owner of the console file: the logged-in user, `root` or `unknown`.
fn console_owner(cfg: &Config) -> String {
    let mut c = Command::new("/usr/bin/stat");
    c.args(["-f", "%Su"]).arg(&cfg.console);
    let o = exec::run_command(c, Duration::from_secs(5));
    let t = o.stdout.trim();
    if o.success() && !t.is_empty() {
        t.to_string()
    } else {
        "unknown".to_string()
    }
}

fn red(check: &str, want: &str, got: &str, detail: &str) -> VerifyLine {
    VerifyLine {
        module: "survive".into(),
        check: check.into(),
        want: want.into(),
        got: got.chars().take(80).collect(),
        ok: false,
        detail: detail.chars().take(240).collect(),
        ..Default::default()
    }
}

fn line(check: &str, want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine {
        ok,
        ..red(check, want, got, detail)
    }
}

/// Every verify line of the box: the modules that apply, the apps and the exposure lines (what `verify`
/// answers with no module named, without the survival lines). The module lines are judged as the verb judges them
/// (`modrun::judged_all`).
pub fn collect_verify(cfg: &Config, preset: &str) -> Vec<VerifyLine> {
    let mut lines: Vec<VerifyLine> = modrun::judged_all(cfg, preset);
    lines.extend(applines::verify_lines(cfg));
    lines.extend(expose::verify_lines(cfg));
    // After a macOS update the accounts are the first thing to check (`accounts.rs`).
    lines.extend(crate::pool::account_lines(cfg));
    lines
}

/// One supervisor row as `bold-sup status --json` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub state: String,
    pub pid: Option<i64>,
    pub ready: bool,
}

pub fn parse_children(doc: &Value) -> Vec<Row> {
    doc.field("children")
        .and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    Some(Row {
                        id: c.str_of("id")?,
                        state: c.str_of("state").unwrap_or_default(),
                        pid: c.get("pid").and_then(Value::as_i64),
                        ready: c.get("ready").and_then(Value::as_bool) == Some(true),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `bold-sup status --json` as root; None when it does not answer.
fn sup_rows(cfg: &Config) -> Option<Vec<Row>> {
    let o = Tree::Main.call(
        cfg,
        &["status", "--json"],
        Budget::Short.status_timeout(),
        Budget::Short,
    );
    if !o.success() {
        return None;
    }
    Some(parse_children(&json::parse(o.stdout.trim()).ok()?))
}

fn registry_rows(cfg: &Config) -> Vec<Value> {
    store::read_json(&registry_path(cfg))
        .and_then(|d| d.field("rows").and_then(Value::as_arr).cloned())
        .unwrap_or_default()
}

/// The rows the supervisor acts on and the registry wants up.
pub fn expected_rows(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|r| r.str_of("expect").as_deref() == Some("up"))
        .filter(|r| r.str_of("managed").as_deref() == Some("sup"))
        .filter(|r| r.str_of("tree").is_none_or(|t| t == "bold"))
        .collect()
}

/// The argv and the limit of a row's `health` command probe, when it has one.
pub fn health_cmd(row: &Value) -> Option<(Vec<String>, Duration)> {
    let h = row.field("health")?;
    let argv: Vec<String> = h
        .field("cmd")?
        .as_arr()?
        .iter()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect();
    if argv.is_empty() {
        return None;
    }
    let secs = h
        .num_of("timeoutS")
        .filter(|t| *t > 0.0)
        .unwrap_or(CANARY_TIMEOUT_S);
    Some((argv, Duration::from_secs_f64(secs.min(3600.0))))
}

/// What one health command said.
#[derive(Clone, Debug, PartialEq)]
pub enum Canary {
    Pass,
    /// Exit 0 with a first stdout line `skip: <why>`: the row answered, but the command proved nothing (for
    /// `bold-canary`: no model installed, or Ollama busy, so no generation ran).
    Skip(String),
    Fail(String),
}

/// A finished health command, judged. Only exit 0 can be a pass or a skip.
pub fn canary_of(ok: bool, stdout: &str, why: impl FnOnce() -> String) -> Canary {
    if !ok {
        return Canary::Fail(why());
    }
    let first = stdout.lines().map(str::trim).find(|l| !l.is_empty());
    match first.and_then(|l| l.strip_prefix("skip:")) {
        Some(rest) => Canary::Skip(rest.trim().chars().take(160).collect()),
        None => Canary::Pass,
    }
}

/// One health command, once, as `_boldsvc`. A relative first item resolves against the supervisor's root.
fn run_canary(cfg: &Config, argv: &[String], limit: Duration) -> Canary {
    let first = &argv[0];
    let exe = if first.starts_with('/') {
        PathBuf::from(first)
    } else {
        cfg.svc_root.join(first)
    };
    let mut c = Command::new(exe);
    c.args(&argv[1..]);
    let home = cfg.svc_home.to_string_lossy();
    let o: Outcome = registry::as_svc(cfg, c, &[("HOME", &home)], limit);
    canary_of(o.success(), &o.stdout, || o.why())
}

// ── the baseline ────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct Baseline {
    pub ts_ms: i64,
    pub preset: String,
    pub boot_sec: i64,
    pub state_hash: String,
    pub macos: String,
    pub version: String,
    pub verify: Vec<VerifyLine>,
    /// Every `expect: up` row of the supervisor and the pid it ran on.
    pub expected: Vec<(String, i64)>,
}

impl Baseline {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("v", ni(1)),
            ("ts_ms", ni(self.ts_ms)),
            ("iso", s(&fmt_ts(self.ts_ms))),
            ("preset", s(&self.preset)),
            ("boot_sec", ni(self.boot_sec)),
            ("state_hash", s(&self.state_hash)),
            ("macos", s(&self.macos)),
            ("version", s(&self.version)),
            (
                "verify",
                arr(self.verify.iter().map(VerifyLine::to_json).collect()),
            ),
            (
                "expected",
                arr(self
                    .expected
                    .iter()
                    .map(|(id, pid)| obj(vec![("id", s(id)), ("pid", ni(*pid))]))
                    .collect()),
            ),
        ])
    }

    pub fn from_json(v: &Value) -> Option<Baseline> {
        Some(Baseline {
            ts_ms: v.get("ts_ms")?.as_i64()?,
            preset: v.str_of("preset")?,
            boot_sec: v.get("boot_sec")?.as_i64()?,
            state_hash: v.str_of("state_hash")?,
            macos: v.str_of("macos")?,
            version: v.str_of("version")?,
            verify: v
                .field("verify")?
                .as_arr()?
                .iter()
                .filter_map(|l| VerifyLine::from_json(l).ok())
                .collect(),
            expected: v
                .field("expected")?
                .as_arr()?
                .iter()
                .filter_map(|r| Some((r.str_of("id")?, r.get("pid")?.as_i64()?)))
                .collect(),
        })
    }
}

// ── the verdict (pure) ──────────────────────────────────────────────────────────────────────────

/// What `post` saw at one look.
pub struct Obs {
    pub boot_sec: Option<i64>,
    pub verify: Vec<VerifyLine>,
    /// None: the supervisor did not answer.
    pub rows: Option<Vec<Row>>,
    /// `(row id, result)` of each health command that was run.
    pub canaries: Vec<(String, Canary)>,
}

/// The survival rules as verify lines. All green means PASS. The rules: the boot time changed, no red
/// check, every baseline row is `running` and ready on a pid other than its baseline pid, every health
/// command passed (a skip is green but reads `skip`).
pub fn judge(base: &Baseline, obs: &Obs) -> Vec<VerifyLine> {
    let mut out = Vec::new();
    out.push(match obs.boot_sec {
        Some(post) => line(
            "boot_time",
            "changed",
            &format!("{} -> {post}", base.boot_sec),
            post > base.boot_sec,
            "kern.boottime before and after",
        ),
        None => red("boot_time", "changed", "unreadable", "sysctl kern.boottime"),
    });
    let reds: Vec<String> = obs
        .verify
        .iter()
        .filter(|l| l.failed())
        .map(|l| format!("{}.{}", l.module, l.check))
        .collect();
    out.push(line(
        "checks",
        "0 red",
        &format!("{} red", reds.len()),
        reds.is_empty(),
        &reds.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
    ));
    match (&obs.rows, base.expected.is_empty()) {
        (None, false) => out.push(red(
            "supervisor",
            "answers",
            "no answer",
            "bold-sup status --json did not answer",
        )),
        (rows, _) => {
            for (id, old) in &base.expected {
                let row = rows.iter().flatten().find(|r| &r.id == id);
                out.push(match row {
                    None => red(
                        &format!("row.{id}"),
                        "new pid",
                        "absent",
                        "not in the supervisor",
                    ),
                    Some(r) if r.state != "running" || !r.ready => red(
                        &format!("row.{id}"),
                        "running",
                        &r.state,
                        if r.ready { "" } else { "not ready" },
                    ),
                    Some(Row { pid: Some(p), .. }) if p != old => line(
                        &format!("row.{id}"),
                        "new pid",
                        &format!("pid {p} (was {old})"),
                        true,
                        "",
                    ),
                    Some(Row { pid: Some(p), .. }) => red(
                        &format!("row.{id}"),
                        "new pid",
                        &format!("pid {p} (was {old})"),
                        "the row did not restart: the box did not reboot, or this pid is stale",
                    ),
                    Some(_) => red(&format!("row.{id}"), "new pid", "no pid", ""),
                });
            }
        }
    }
    for (id, res) in &obs.canaries {
        out.push(match res {
            Canary::Pass => line(&format!("canary.{id}"), "pass", "pass", true, "health cmd"),
            Canary::Skip(why) => line(
                &format!("canary.{id}"),
                "pass",
                "skip",
                true,
                &format!("no generation ran: {why}"),
            ),
            Canary::Fail(why) => red(&format!("canary.{id}"), "pass", "fail", why),
        });
    }
    out
}

pub fn all_green(lines: &[VerifyLine]) -> bool {
    !lines.iter().any(VerifyLine::failed)
}

/// The row ids whose canary skipped, from a report's `checks` (JSON).
pub fn skipped(checks: Option<&Value>) -> Vec<String> {
    checks
        .and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter(|c| c.str_of("got").as_deref() == Some("skip"))
                .filter_map(|c| c.str_of("check")?.strip_prefix("canary.").map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

// ── pre ─────────────────────────────────────────────────────────────────────────────────────────

/// The launchd plist of the one-shot: `<exe> --survive-post ...`, at load, never again.
pub fn render_plist(label: &str, args: &[String], log: &Path) -> String {
    let strings: String = args
        .iter()
        .map(|a| format!("    <string>{}</string>\n", bold_proto::launchagent::xml(a)))
        .collect();
    let log = bold_proto::launchagent::xml(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{}</string>
  <key>ProgramArguments</key>
  <array>
{strings}  </array>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        bold_proto::launchagent::xml(label)
    )
}

/// The argv of the job: the release's helperd with the roots `post` needs.
pub fn post_args(cfg: &Config) -> Vec<String> {
    let mut a = vec![
        cfg.boldos_root
            .join("current/bin/bold-helperd")
            .to_string_lossy()
            .into_owned(),
        POST_FLAG.to_string(),
        "--state".to_string(),
        cfg.state.to_string_lossy().into_owned(),
        "--modules".to_string(),
        cfg.modules.to_string_lossy().into_owned(),
    ];
    // The owner uid too (round-5 review #2, 2026-12-14): a module with no root grant runs as the owner, so a job
    // without it refused every owner module and no reboot could pass.
    for (flag, v) in [
        ("--owner-uid", cfg.owner_uid),
        ("--svc-uid", cfg.svc_uid),
        ("--svc-gid", cfg.svc_gid),
    ] {
        if let Some(v) = v {
            a.push(flag.to_string());
            a.push(v.to_string());
        }
    }
    a
}

/// The owner uid that helperd's own LaunchDaemon passes (`<string>--owner-uid</string><string>N</string>` in
/// `<launch_daemons>/co.boldos.helperd.plist`). A survival job armed by 0.1.52 has no `--owner-uid`; its `post`
/// reads the owner here, the same value the running helperd was started with (round-5 review #2, 2026-12-14).
pub fn owner_from_helperd_plist(cfg: &Config) -> Option<u32> {
    let path = cfg
        .launch_daemons
        .join(format!("{}.plist", crate::plists::label("helperd")));
    let text = std::fs::read_to_string(path).ok()?;
    let strings: Vec<&str> = text
        .split("<string>")
        .skip(1)
        .filter_map(|t| t.split_once("</string>").map(|(v, _)| v.trim()))
        .collect();
    let i = strings.iter().position(|v| *v == "--owner-uid")?;
    strings.get(i + 1)?.parse().ok()
}

/// `post` with no `--owner-uid` (a job armed by 0.1.52) takes the owner from helperd's plist; a given one stays.
pub fn fill_owner(cfg: &mut Config) {
    if cfg.owner_uid.is_none() {
        cfg.owner_uid = owner_from_helperd_plist(cfg);
    }
}

/// `survive.pre`: verify, save the baseline, arm the one-shot. The caller holds the single-flight lock.
pub fn pre(cfg: &Config, preset: &str) -> (ExitCode, Envelope) {
    let verify = collect_verify(cfg, preset);
    if !all_green(&verify) {
        let mut e = Envelope::new("survive.pre", false);
        e.error = Some("a red baseline proves nothing: fix the failing checks first".into());
        e.checks = verify.into_iter().filter(VerifyLine::failed).collect();
        e.next = vec!["boldos verify --json".into()];
        return (ExitCode::VerifyFailed, e);
    }
    let Some(boot) = boot_sec(cfg) else {
        return refuse(
            "survive.pre",
            ExitCode::Internal,
            "cannot read kern.boottime",
            None,
        );
    };
    let rows = registry_rows(cfg);
    let want = expected_rows(&rows);
    let mut expected = Vec::new();
    if !want.is_empty() {
        let Some(live) = sup_rows(cfg) else {
            return refuse(
                "survive.pre",
                ExitCode::VerifyFailed,
                "the supervisor does not answer, so the rows have no baseline",
                None,
            );
        };
        for r in want {
            let id = r.str_of("id").unwrap_or_default();
            match live.iter().find(|x| x.id == id) {
                Some(Row {
                    pid: Some(p),
                    state,
                    ready: true,
                    ..
                }) if state == "running" => expected.push((id, *p)),
                _ => {
                    return refuse(
                        "survive.pre",
                        ExitCode::VerifyFailed,
                        &format!(
                            "row {id} is not running and ready: a red baseline proves nothing"
                        ),
                        None,
                    )
                }
            }
        }
    }
    let base = Baseline {
        ts_ms: now_ms(),
        preset: preset.to_string(),
        boot_sec: boot,
        state_hash: current_hash(cfg),
        macos: macos_build(cfg),
        version: release_version(cfg),
        verify,
        expected,
    };
    let d = dir(cfg);
    if let Err(e) = deadman::mkdir_private(&d)
        .and_then(|()| store::write_json(&baseline_path(cfg), &base.to_json(), 0o644))
    {
        return refuse(
            "survive.pre",
            ExitCode::Internal,
            &format!("cannot save the baseline: {e}"),
            None,
        );
    }
    // A job from an earlier `pre` goes first; "not loaded" is fine.
    let _ = deadman::launchctl(cfg, &["bootout", &format!("system/{LABEL}")]);
    let plist = render_plist(LABEL, &post_args(cfg), &d.join("post.log"));
    let p = plist_path(cfg);
    let armed = std::fs::create_dir_all(&cfg.launch_daemons)
        .and_then(|()| store::write_text(&p, &plist, 0o644))
        .map_err(|e| format!("cannot write the plist: {e}"))
        .and_then(|()| {
            let o = deadman::launchctl(cfg, &["bootstrap", "system", &p.to_string_lossy()]);
            if o.success() {
                Ok(())
            } else {
                Err(format!(
                    "launchctl bootstrap {} {}",
                    o.why(),
                    o.stderr_tail()
                ))
            }
        });
    if let Err(why) = armed {
        let _ = std::fs::remove_file(&p);
        return refuse("survive.pre", ExitCode::Internal, &why, None);
    }
    let mut e = Envelope::new("survive.pre", true);
    e.changed = true;
    e.next = vec![
        "Reboot the Mac and do not log in: sudo shutdown -r now".into(),
        "After boot: boldos survive --json".into(),
    ];
    e.data = Some(obj(vec![
        ("armed", b(true)),
        ("job", s(LABEL)),
        ("state_hash", s(&base.state_hash)),
        ("boot_sec", ni(base.boot_sec)),
        ("rows", ni(base.expected.len() as i64)),
        ("checks", ni(base.verify.len() as i64)),
    ]));
    (ExitCode::Ok, e)
}

// ── post ────────────────────────────────────────────────────────────────────────────────────────

fn observe(cfg: &Config, base: &Baseline) -> Obs {
    let rows = registry_rows(cfg);
    let want = expected_rows(&rows);
    let ids: Vec<&str> = base.expected.iter().map(|(i, _)| i.as_str()).collect();
    let canaries = want
        .iter()
        .filter_map(|r| {
            let id = r.str_of("id")?;
            ids.contains(&id.as_str()).then_some(())?;
            let (argv, limit) = health_cmd(r)?;
            Some((id, run_canary(cfg, &argv, limit)))
        })
        .collect();
    Obs {
        boot_sec: boot_sec(cfg),
        verify: collect_verify(cfg, &base.preset),
        rows: if base.expected.is_empty() {
            Some(Vec::new())
        } else {
            sup_rows(cfg)
        },
        canaries,
    }
}

/// What a finished `post` writes.
pub struct Report {
    pub pass: bool,
    pub ts_ms: i64,
    pub base: Baseline,
    pub state_hash: String,
    pub macos: String,
    pub post_boot: Option<i64>,
    pub console: String,
    pub to_green_s: Option<i64>,
    pub attempts: u32,
    pub checks: Vec<VerifyLine>,
    pub verify: Vec<VerifyLine>,
}

impl Report {
    pub fn to_json(&self) -> Value {
        let lines = |v: &[VerifyLine]| arr(v.iter().map(VerifyLine::to_json).collect());
        let post_boot = self.post_boot.map_or(Value::Null, ni);
        let to_green = self.to_green_s.map_or(Value::Null, ni);
        obj(vec![
            ("v", ni(1)),
            ("verdict", s(if self.pass { "PASS" } else { "FAIL" })),
            ("ts_ms", ni(self.ts_ms)),
            ("iso", s(&fmt_ts(self.ts_ms))),
            ("preset", s(&self.base.preset)),
            ("state_hash", s(&self.state_hash)),
            ("pre_state_hash", s(&self.base.state_hash)),
            (
                "state_changed_since_pre",
                b(self.state_hash != self.base.state_hash),
            ),
            ("version", s(&self.base.version)),
            ("macos", s(&self.macos)),
            ("pre_taken", s(&fmt_ts(self.base.ts_ms))),
            ("pre_boot_sec", ni(self.base.boot_sec)),
            ("post_boot_sec", post_boot),
            ("console_user", s(&self.console)),
            ("boot_to_green_s", to_green),
            ("post_attempts", ni(i64::from(self.attempts))),
            ("checks", lines(&self.checks)),
            ("verify", lines(&self.verify)),
        ])
    }

    pub fn to_md(&self) -> String {
        let mut t = String::from("# BoldOS survival report\n\n");
        let mut kv = |k: &str, v: String| t.push_str(&format!("- {k}: {v}\n"));
        kv(
            "Verdict",
            format!("**{}**", if self.pass { "PASS" } else { "FAIL" }),
        );
        kv("Preset", self.base.preset.clone());
        kv("State hash", self.state_hash.clone());
        kv("Pre taken", fmt_ts(self.base.ts_ms));
        kv("Boot time before", self.base.boot_sec.to_string());
        kv(
            "Boot time after",
            self.post_boot
                .map_or("unreadable".into(), |b| b.to_string()),
        );
        kv(
            "Console owner when post started",
            format!(
                "{} (root or loginwindow means nobody was logged in)",
                self.console
            ),
        );
        kv(
            "Boot to all green",
            self.to_green_s
                .map_or("not reached".into(), |s| format!("{s} s")),
        );
        kv("Looks", self.attempts.to_string());
        kv("macOS build", self.macos.clone());
        t.push_str("\n| Rule | Want | Got | Ok | Detail |\n|---|---|---|---|---|\n");
        for c in &self.checks {
            t.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                c.check,
                c.want,
                c.got.replace('|', "/"),
                match (c.ok, c.got.as_str()) {
                    (true, "skip") => "skip",
                    (true, _) => "yes",
                    _ => "NO",
                },
                c.detail.replace('|', "/")
            ));
        }
        t
    }
}

fn report_names(ts_ms: i64) -> String {
    format!(
        "survival-{}-{:03}",
        fmt_stamp(ts_ms),
        ts_ms.rem_euclid(1000)
    )
}

/// Remove the one-shot: the plist first, then `bootout` (which may end this process, so it comes last).
fn remove_job(cfg: &Config) {
    let _ = std::fs::remove_file(plist_path(cfg));
    let _ = deadman::launchctl(cfg, &["bootout", &format!("system/{LABEL}")]);
}

/// The boot-time check, run by the one-shot job. Exit 0 when a report landed (PASS or FAIL), 2 when not.
/// The job is removed once it has judged a boot: it must not run again at the next boot.
///
/// `launchctl bootstrap` of a RunAtLoad plist starts the job at once, in the baseline's own boot
/// (the test Mac, 2026-12-13: `survive pre` then a reboot always failed, "Looks: 1", the job gone before the
/// reboot). So a post that sees the baseline's boot time writes nothing and keeps its job: the plist on
/// disk runs it again at the next boot.
pub fn post(cfg: &Config) -> i32 {
    if same_boot(cfg) {
        bold_proto::logeln!(
            "survive post: still the baseline's boot; waiting for a reboot (the job stays)"
        );
        return 0;
    }
    let code = match post_inner(cfg) {
        Ok(()) => 0,
        Err(e) => {
            bold_proto::logeln!("survive post: {e}");
            2
        }
    };
    remove_job(cfg);
    code
}

/// The box has not rebooted since `pre`: the boot time reads, and equals the baseline's.
fn same_boot(cfg: &Config) -> bool {
    let base = store::read_json(&baseline_path(cfg))
        .as_ref()
        .and_then(Baseline::from_json);
    matches!((base, boot_sec(cfg)), (Some(b), Some(now)) if now == b.boot_sec)
}

fn post_inner(cfg: &Config) -> Result<(), String> {
    let base = store::read_json(&baseline_path(cfg))
        .as_ref()
        .and_then(Baseline::from_json)
        .ok_or("no baseline: run survive.pre first")?;
    let console = console_owner(cfg);
    let start = Instant::now();
    let mut attempts = 0u32;
    // Look until green or out of time. A boot time that did not change cannot get better by waiting.
    let (obs, checks, to_green_s) = loop {
        attempts += 1;
        let obs = observe(cfg, &base);
        let checks = judge(&base, &obs);
        if all_green(&checks) {
            let secs = obs.boot_sec.map(|b| now_ms() / 1000 - b);
            break (obs, checks, secs);
        }
        let rebooted = obs.boot_sec.is_some_and(|b| b > base.boot_sec);
        if !rebooted || start.elapsed() >= cfg.survive_wait {
            break (obs, checks, None);
        }
        std::thread::sleep(cfg.survive_poll);
    };
    let ts_ms = now_ms();
    let report = Report {
        pass: all_green(&checks),
        ts_ms,
        state_hash: current_hash(cfg),
        macos: macos_build(cfg),
        post_boot: obs.boot_sec,
        console,
        to_green_s,
        attempts,
        checks,
        verify: obs.verify,
        base,
    };
    let name = report_names(ts_ms);
    store::write_json(
        &cfg.state.join(format!("{name}.json")),
        &report.to_json(),
        0o644,
    )
    .map_err(|e| format!("report not written: {e}"))?;
    store::write_text(
        &cfg.state.join(format!("{name}.md")),
        &report.to_md(),
        0o644,
    )
    .map_err(|e| format!("report not written: {e}"))?;
    bold_proto::logeln!(
        "survive post: {} -> {name}.json",
        if report.pass { "PASS" } else { "FAIL" }
    );
    Ok(())
}

// ── status and the badge ────────────────────────────────────────────────────────────────────────

/// The newest `survival-*.json` under the state root, by name (the name carries the time).
pub fn latest_report(cfg: &Config) -> Option<(String, Value)> {
    let name = std::fs::read_dir(&cfg.state)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("survival-") && n.ends_with(".json"))
        .max()?;
    let doc = store::read_json(&cfg.state.join(&name))?;
    Some((name, doc))
}

/// The badge: `(state, text)`. `state` is `proven`, `skipped`, `stale`, `failed` or `never`.
/// A report proves only the state it carries the hash of. A PASS with a skipped canary is `skipped`, never
/// `proven`: the box came back, but no generation ran, so the runner is not proven.
pub fn badge(report: Option<&Value>, current_hash: &str) -> (&'static str, String) {
    let Some(r) = report else {
        return ("never", "Never proven: run boldos survive pre".to_string());
    };
    let date = r
        .str_of("iso")
        .map(|t| t.chars().take(10).collect::<String>())
        .unwrap_or_default();
    if r.str_of("verdict").as_deref() != Some("PASS") {
        return (
            "failed",
            format!("Survival failed on {date}: fix and re-run"),
        );
    }
    let skips = skipped(r.field("checks"));
    if r.str_of("state_hash").as_deref() != Some(current_hash) {
        ("stale", "stale: re-run".to_string())
    } else if skips.is_empty() {
        (
            "proven",
            format!("Survival proven on {date} for this state"),
        )
    } else {
        (
            "skipped",
            format!(
                "Survival passed on {date}, but no generation ran (canary skipped: {})",
                skips.join(", ")
            ),
        )
    }
}

/// `survive` (Tier 0): the newest report and the badge, readable by an agent after the reboot.
pub fn status(cfg: &Config) -> (ExitCode, Envelope) {
    let hash = current_hash(cfg);
    let latest = latest_report(cfg);
    let (state, text) = badge(latest.as_ref().map(|(_, d)| d), &hash);
    let report = latest.as_ref().map_or(Value::Null, |(file, d)| {
        let failing: Vec<Value> = d
            .field("checks")
            .and_then(Value::as_arr)
            .map(|a| {
                a.iter()
                    .filter_map(|c| VerifyLine::from_json(c).ok())
                    .filter(VerifyLine::failed)
                    .map(|c| s(&c.check))
                    .collect()
            })
            .unwrap_or_default();
        let get = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
        obj(vec![
            ("file", s(file)),
            ("verdict", get("verdict")),
            ("iso", get("iso")),
            ("state_hash", get("state_hash")),
            ("boot_to_green_s", get("boot_to_green_s")),
            ("console_user", get("console_user")),
            ("failing", arr(failing)),
            (
                "skipped",
                arr(skipped(d.field("checks")).iter().map(|x| s(x)).collect()),
            ),
        ])
    });
    let mut e = Envelope::new("survive", true);
    e.next = match state {
        "proven" => vec![],
        _ => vec!["boldos survive pre".to_string()],
    };
    e.data = Some(obj(vec![
        ("state", s(state)),
        ("badge", s(&text)),
        ("state_hash", s(&hash)),
        ("armed", b(plist_path(cfg).is_file())),
        ("report", report),
    ]));
    (ExitCode::Ok, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(
        reg: &'a [u8],
        receipts: &'a [(String, Vec<u8>)],
        macos: &'a str,
    ) -> HashInput<'a> {
        HashInput {
            version: "0.1.0",
            registry: reg,
            receipts,
            macos,
        }
    }

    fn rc(n: &str, d: &str) -> (String, Vec<u8>) {
        (n.to_string(), d.as_bytes().to_vec())
    }

    #[test]
    fn the_hash_is_stable_and_every_part_moves_it() {
        let r = [rc("a.json", "1"), rc("b.json", "2")];
        let base = state_hash(&input(b"{}", &r, "25A1"));
        assert_eq!(base.len(), 64);
        // The order of the receipts does not matter.
        let swapped = [rc("b.json", "2"), rc("a.json", "1")];
        assert_eq!(base, state_hash(&input(b"{}", &swapped, "25A1")));
        // Each of the four parts does.
        assert_ne!(base, state_hash(&input(b"{ }", &r, "25A1")));
        assert_ne!(base, state_hash(&input(b"{}", &r, "25A2")));
        assert_ne!(
            base,
            state_hash(&input(b"{}", &[rc("a.json", "1")], "25A1"))
        );
        let changed = [rc("a.json", "1"), rc("b.json", "3")];
        assert_ne!(base, state_hash(&input(b"{}", &changed, "25A1")));
        let mut v = input(b"{}", &r, "25A1");
        v.version = "0.1.1";
        assert_ne!(base, state_hash(&v));
        // A byte moved between two fields is not the same state.
        assert_ne!(
            state_hash(&input(b"ab", &[], "c")),
            state_hash(&input(b"a", &[], "bc"))
        );
    }

    #[test]
    fn boot_time_parses() {
        assert_eq!(
            parse_boot_sec("{ sec = 1765432100, usec = 12 } Mon Dec 10 09:08:20 2026"),
            Some(1_765_432_100)
        );
        assert_eq!(parse_boot_sec("garbage"), None);
    }

    fn base() -> Baseline {
        Baseline {
            ts_ms: 1_000_000,
            preset: "server".into(),
            boot_sec: 100,
            state_hash: "h".into(),
            macos: "25A1".into(),
            version: "0.1.0".into(),
            verify: vec![],
            expected: vec![("ollama".into(), 500)],
        }
    }

    fn good() -> Obs {
        Obs {
            boot_sec: Some(200),
            verify: vec![line("x", "on", "on", true, "")],
            rows: Some(vec![Row {
                id: "ollama".into(),
                state: "running".into(),
                pid: Some(77),
                ready: true,
            }]),
            canaries: vec![("ollama".into(), Canary::Pass)],
        }
    }

    fn red_of(lines: &[VerifyLine]) -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.failed())
            .map(|l| l.check.clone())
            .collect()
    }

    #[test]
    fn the_good_case_passes() {
        assert!(all_green(&judge(&base(), &good())));
    }

    #[test]
    fn each_rule_can_fail_alone() {
        let mut o = good();
        o.boot_sec = Some(100);
        assert_eq!(red_of(&judge(&base(), &o)), ["boot_time"]);
        let mut o = good();
        o.boot_sec = None;
        assert_eq!(red_of(&judge(&base(), &o)), ["boot_time"]);
        let mut o = good();
        o.verify.push(red("k", "on", "off", ""));
        assert_eq!(red_of(&judge(&base(), &o)), ["checks"]);
        let mut o = good();
        o.rows.as_mut().unwrap()[0].pid = Some(500);
        assert_eq!(red_of(&judge(&base(), &o)), ["row.ollama"]);
        let mut o = good();
        o.rows.as_mut().unwrap()[0].state = "starting".into();
        assert_eq!(red_of(&judge(&base(), &o)), ["row.ollama"]);
        let mut o = good();
        o.rows = Some(vec![]);
        assert_eq!(red_of(&judge(&base(), &o)), ["row.ollama"]);
        let mut o = good();
        o.rows = None;
        assert_eq!(red_of(&judge(&base(), &o)), ["supervisor"]);
        let mut o = good();
        o.canaries = vec![("ollama".into(), Canary::Fail("exit 1".into()))];
        assert_eq!(red_of(&judge(&base(), &o)), ["canary.ollama"]);
    }

    /// A canary that skips (no model) keeps the verdict green but can never make the badge `proven`.
    #[test]
    fn a_skipped_canary_is_not_proven() {
        let skip = canary_of(true, "skip: no model installed\n", String::new);
        assert_eq!(skip, Canary::Skip("no model installed".into()));
        assert_eq!(canary_of(true, "pass: ok\n", String::new), Canary::Pass);
        assert_eq!(
            canary_of(false, "skip: x", || "exit 1".into()),
            Canary::Fail("exit 1".into())
        );
        let mut o = good();
        o.canaries = vec![("ollama".into(), skip)];
        let checks = judge(&base(), &o);
        assert!(all_green(&checks));
        let doc = obj(vec![
            ("verdict", s("PASS")),
            ("iso", s("2026-12-10T09:00:00.000Z")),
            ("state_hash", s("h1")),
            (
                "checks",
                arr(checks.iter().map(VerifyLine::to_json).collect()),
            ),
        ]);
        let (state, text) = badge(Some(&doc), "h1");
        assert_eq!(state, "skipped");
        assert!(
            text.contains("no generation ran (canary skipped: ollama)"),
            "{text}"
        );
    }

    #[test]
    fn the_badge_follows_the_hash() {
        let pass =
            json::parse(r#"{"verdict":"PASS","iso":"2026-12-10T09:00:00.000Z","state_hash":"h1"}"#)
                .unwrap();
        assert_eq!(
            badge(Some(&pass), "h1").1,
            "Survival proven on 2026-12-10 for this state"
        );
        assert_eq!(badge(Some(&pass), "h2"), ("stale", "stale: re-run".into()));
        let fail =
            json::parse(r#"{"verdict":"FAIL","iso":"2026-12-10T09:00:00.000Z","state_hash":"h1"}"#)
                .unwrap();
        assert_eq!(badge(Some(&fail), "h1").0, "failed");
        assert_eq!(badge(None, "h1").0, "never");
    }

    #[test]
    fn the_plist_runs_at_load_and_escapes() {
        let p = render_plist(
            LABEL,
            &["/x/a&b/bold-helperd".into(), POST_FLAG.into()],
            Path::new("/x/post.log"),
        );
        assert!(p.contains("<string>/x/a&amp;b/bold-helperd</string>"));
        assert!(p.contains("<string>--survive-post</string>"));
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(!p.contains("KeepAlive"), "a one-shot is never restarted");
    }

    #[test]
    fn only_supervised_up_rows_are_expected() {
        let doc = json::parse(
            r#"[{"id":"a","managed":"sup","expect":"up"},{"id":"b","managed":"sup","expect":"retired"},
               {"id":"c","expect":"up"},{"id":"d","managed":"sup","expect":"up","tree":"mes"}]"#,
        )
        .unwrap();
        let rows = doc.as_arr().unwrap();
        let ids: Vec<_> = expected_rows(rows)
            .iter()
            .filter_map(|r| r.str_of("id"))
            .collect();
        assert_eq!(ids, ["a"]);
        let h = json::parse(r#"{"health":{"cmd":["bin/canary","x"],"timeoutS":3}}"#).unwrap();
        let (argv, t) = health_cmd(&h).unwrap();
        assert_eq!(argv, ["bin/canary", "x"]);
        assert_eq!(t, Duration::from_secs(3));
        assert!(health_cmd(&json::parse(r#"{"health":{"port":1}}"#).unwrap()).is_none());
    }
}
