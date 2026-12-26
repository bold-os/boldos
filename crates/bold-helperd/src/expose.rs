//! Tailnet exposure (`docs/history/architecture-v0.1.md` section 8, "Exposure"): the verbs `expose.tailnet <app>` and
//! `expose.off <app>`, and the `expose` verify lines (one per receipt, and the listener audit).
//!
//! Every app row binds `127.0.0.1`. The tailnet door is `tailscale serve` for the app's first loopback port:
//! `serve --bg --https=<port> http://127.0.0.1:<port>`. Each serve entry has a receipt,
//! `receipts/expose-<app>.json`, written before the entry and removed after it. `expose.off` runs `serve --https=<port> off` and drops the receipt.
//!
//! `expose.lan <app>` (Tier 2) is the other door: the app itself listens on the Mac's LAN address. See `lan`.
//!
//! **The guard.** A change that arrives over the tailnet could cut the remote human off from the thing that
//! carries the change. Such a call (the request names `via: tailnet`) arms the dead-man of `deadman.rs`
//! before the first side effect: `deadman/<txn>/` with `arm.json` (`kind: "expose"`), the deadline, a fire
//! script and the one-shot LaunchDaemon. The change keeps the single-flight lock and answers
//! `awaiting_confirm`. `confirm <txn>` keeps it. No confirm: helperd's watcher, or the sh script when helperd
//! is dead, runs `serve --https=<port> off` and drops the receipt. One claim (`mkdir claimed`) decides
//! between them, as for a module change. The journal of `txn.rs` is not used: there is no module.
//!
//! **The listener audit** (`docs/history/architecture-v0.1.md` section 10): a BoldOS listener on a non-loopback address
//! with no expose receipt for its port is red. A listener is BoldOS's when its user is a role account, its
//! command starts with `bold`, or its port belongs to an installed app (so a hand-made `tailscale serve`
//! for an app port, which `tailscaled` owns, is caught).

use crate::answer::refuse;
use crate::appcatalog;
use crate::appfiles;
use crate::applookup;
use crate::apptree;
use crate::appundo;
use crate::deadman::{self, Claim};
use crate::exec::{self, Outcome};
use crate::store::{self, ni};
use crate::tree::Budget;
use crate::{Config, Ctx};
use bold_proto::catalog::{App, LAN_TOKEN};
use bold_proto::event::Sev;
use bold_proto::json::{obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode, VerifyLine};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `arm.json` `kind` of an expose guard.
pub const KIND: &str = "expose";
const TS_TIMEOUT: Duration = Duration::from_secs(30);
const LSOF_TIMEOUT: Duration = Duration::from_secs(20);
const IPCONFIG_TIMEOUT: Duration = Duration::from_secs(10);
/// The interfaces `expose.lan` asks for an address, in order: the built-in port first.
const LAN_IFACES: [&str; 2] = ["en0", "en1"];
/// Users that own BoldOS's own daemons.
const ROLE_USERS: [&str; 2] = ["_boldsvc", "_boldweb"];

pub fn receipt_path(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("receipts").join(format!("expose-{id}.json"))
}

/// Every expose receipt, `(app id, document)`, sorted by id.
pub fn receipts(cfg: &Config) -> Vec<(String, Value)> {
    let mut v: Vec<(String, Value)> = std::fs::read_dir(cfg.state.join("receipts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let id = n
                .strip_prefix("expose-")?
                .strip_suffix(".json")?
                .to_string();
            Some((id, store::read_json(&e.path())?))
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// The first configured tailscale CLI that exists.
pub fn tailscale_bin(cfg: &Config) -> Option<PathBuf> {
    cfg.tailscale.iter().find(|p| p.is_file()).cloned()
}

/// Every directory from `/` down to `path`'s own, and `path` itself, owned by root and writable by nobody else (no
/// group or other write bit). `path` must be canonical (no link left to swap).
pub fn root_chain(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    path.is_absolute()
        && path.ancestors().all(|p| {
            std::fs::symlink_metadata(p)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.uid() == 0 && m.mode() & 0o022 == 0)
        })
}

/// Who runs the Tailscale CLI (2026-12-14 privilege review P1). The configured paths include owner-writable ones
/// (`/opt/homebrew/bin`, an app the owner dragged into `/Applications`, which is group `admin` writable), and helperd ran
/// whatever it found there as root, so the owner (or any agent in the owner's shell) could get root through a Tier 0
/// `verify`. Now: root only for a binary whose canonical path is a root-only chain (`root_chain`); else the owner's uid
/// (the CLI then has the owner's rights, no more); with no owner uid, it does not run. The canonical path is what runs.
pub fn ts_run_as(cfg: &Config, bin: &Path) -> (PathBuf, crate::modrun::RunAs) {
    use crate::modrun::RunAs;
    let Ok(real) = std::fs::canonicalize(bin) else {
        return (
            bin.to_path_buf(),
            RunAs::Refused(format!("{}: cannot resolve it", bin.display())),
        );
    };
    if root_chain(&real) {
        return (real, RunAs::Root);
    }
    let who = match crate::modrun::owner_ids(cfg) {
        Some((u, g)) => RunAs::Owner(u, g),
        None => RunAs::Refused(format!(
            "{} is not root-only and there is no owner uid to run it as: it is not run as root",
            real.display()
        )),
    };
    (real, who)
}

/// The sh prefix that runs the CLI as `who` from a root fire script: `sudo -n` as root asks for no password. Test mode
/// is not root and never switches uid. A refused CLI never gets here: `tailnet` refuses before it arms.
pub fn fire_prefix(cfg: &Config, who: &crate::modrun::RunAs) -> String {
    match who {
        crate::modrun::RunAs::Owner(u, g) if !cfg.test_mode => {
            format!("/usr/bin/sudo -n -u '#{u}' -g '#{g}' -- ")
        }
        _ => String::new(),
    }
}

fn run_ts(cfg: &Config, bin: &Path, args: &[String]) -> Outcome {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let (real, who) = ts_run_as(cfg, bin);
    crate::modrun::run_as_who(cfg, &who, &real, &a, TS_TIMEOUT)
}

/// The argv of the serve entry for a loopback port.
pub fn serve_args(port: i64) -> Vec<String> {
    vec![
        "serve".into(),
        "--bg".into(),
        format!("--https={port}"),
        format!("http://127.0.0.1:{port}"),
    ]
}

pub fn off_args(port: i64) -> Vec<String> {
    vec!["serve".into(), format!("--https={port}"), "off".into()]
}

/// Does `tailscale serve status` show a proxy to the loopback port? Err: the status could not be read.
fn serving(cfg: &Config, bin: &Path, port: i64) -> Result<bool, String> {
    let o = run_ts(cfg, bin, &["serve".into(), "status".into()]);
    if !o.whole() {
        return Err(format!("tailscale serve status: {}", o.why()));
    }
    Ok(o.stdout.contains(&format!("127.0.0.1:{port}")))
}

fn no_tailscale(action: &str) -> (ExitCode, Envelope) {
    refuse(
        action,
        ExitCode::StateConflict,
        "no Tailscale was found on this Mac (BoldOS does not install it)",
        Some("install Tailscale, sign in, then run the command again"),
    )
}

/// The app and its loopback port, or the answer to give.
fn app_port(ctx: &Ctx, verb: &str, id: &str) -> Result<i64, Box<(ExitCode, Envelope)>> {
    let cat = applookup::catalogue_or_fail(&ctx.cfg, verb)?;
    let app = applookup::installed_app(&ctx.cfg, &cat, verb, id)?;
    app.ports.first().copied().ok_or_else(|| {
        Box::new(refuse(
            verb,
            ExitCode::Usage,
            "the app has no loopback port to expose",
            Some("boldos app <id>"),
        ))
    })
}

fn receipt_doc(id: &str, port: i64, txn: &str) -> Value {
    obj(vec![
        ("v", ni(1)),
        ("kind", s("expose")),
        ("id", s(id)),
        ("mode", s("tailnet")),
        ("port", ni(port)),
        ("https", ni(port)),
        ("target", s(&format!("http://127.0.0.1:{port}"))),
        ("txn", s(txn)),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
    ])
}

// ── the LAN door ────────────────────────────────────────────────────────────────────────────────

/// A private IPv4 address: 10/8, 172.16/12, 192.168/16. CGNAT (100.64/10, the tailnet), link-local and
/// public addresses are not a LAN.
pub fn private_lan(ip: Ipv4Addr) -> bool {
    ip.is_private()
}

/// The Mac's LAN address: the first of `en0`, `en1` whose `ipconfig getifaddr` is a private IPv4 address.
/// This is the DECISION of `expose.lan`: the app binds this one address, never `0.0.0.0`. A wildcard bind would
/// also listen on the tailnet, a VPN and a hotspot, none of which the person chose. The price: a DHCP change
/// moves the address, the listener is then missing and `verify` says so (`lan_<app>`); the same command again
/// binds the new address.
pub fn lan_address(cfg: &Config) -> Result<Ipv4Addr, String> {
    if cfg.ipconfig.as_os_str().is_empty() {
        return Err("this Mac has no ipconfig to ask for its LAN address".to_string());
    }
    for ifc in LAN_IFACES {
        let o = exec::run(
            &cfg.ipconfig,
            &["getifaddr", ifc],
            &cfg.state,
            IPCONFIG_TIMEOUT,
        );
        if let Some(ip) = o
            .success()
            .then(|| o.stdout.trim().parse::<Ipv4Addr>().ok())
            .flatten()
            .filter(|ip| private_lan(*ip))
        {
            return Ok(ip);
        }
    }
    Err("no private LAN address (10/8, 172.16/12 or 192.168/16) on en0 or en1".to_string())
}

/// The fragment of an app with the LAN bind applied: the `lan` block's `env` joins every row's env, its
/// `health_args` end every `health.cmd`, and a port or http probe asks the LAN address (the app no longer
/// listens on loopback). Pure.
pub fn lan_fragment(fragment: &Value, lan: &Value, host: &str) -> Value {
    let fill = |t: &str| t.replace(LAN_TOKEN, host);
    let rows: Vec<Value> = fragment
        .get("rows")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .map(|row| {
            let mut r = row.clone();
            let mut env = match r.get("env") {
                Some(Value::Obj(kv)) => kv.clone(),
                _ => Vec::new(),
            };
            if let Some(Value::Obj(add)) = lan.get("env") {
                for (k, v) in add {
                    env.retain(|(a, _)| a != k);
                    env.push((k.clone(), s(&fill(v.as_str().unwrap_or("")))));
                }
            }
            r.set("env", Value::Obj(env));
            if let Some(mut ready) = r.get("ready").cloned() {
                ready.set("host", s(host));
                r.set("ready", ready);
            }
            if let Some(mut h) = r.get("health").cloned() {
                if let Some(Value::Arr(cmd)) = h.get("cmd").cloned() {
                    let mut cmd = cmd;
                    if let Some(Value::Arr(extra)) = lan.get("health_args") {
                        cmd.extend(extra.iter().map(|a| s(&fill(a.as_str().unwrap_or("")))));
                    }
                    h.set("cmd", Value::Arr(cmd));
                } else {
                    h.set("host", s(host));
                }
                r.set("health", h);
            }
            r
        })
        .collect();
    obj(vec![("format", ni(1)), ("rows", Value::Arr(rows))])
}

/// Write the fragment, rebuild the registry, then stop and start each row so it rebinds. Err: why not. Ok: why each row
/// that did not come up is not up; it no longer runs with the old bind, because every stop must work.
///
/// Every supervisor call here has the long budget (round-8 review, H1, 2026-12-14): the reload, the stop and the
/// start. The stop is a stop by request, which the supervisor persists. Before, the start had the 5 s, one-try budget,
/// so on a swapping Mac (a 6 to 30 s `launchctl print`) the stop went through, the start was refused, and the undo
/// (this function again) was refused the same way: the app stayed held stopped, also across reboots.
///
/// `rows` has only the rows that no person stopped: a stopped one stays down, and its next start uses the new bind. A
/// person's stop while a row starts is no failure, and `undo` knows the rows that started, so that its way back leaves
/// one that a person stopped since.
fn rebind(
    ctx: &Ctx,
    id: &str,
    fragment: &Value,
    rows: &[String],
    txn: &str,
    undo: &mut appundo::Undos,
) -> Result<Vec<String>, String> {
    let cfg = &ctx.cfg;
    let long = Budget::Long;
    store::write_json(&apptree::fragment_path(cfg, id), fragment, 0o644)
        .map_err(|e| format!("cannot write the registry fragment: {e}"))?;
    let regen = crate::apptree::regen_for(ctx, Some(txn), id, long)
        .map_err(|p| format!("registry: {}", p.join("; ")))?;
    regen.reload.map_err(|e| format!("registry: {e}"))?;
    let mut down = Vec::new();
    for row in rows {
        // A row that is down already answers its stop with ok.
        apptree::sup_row_sent(cfg, "stop", row, long).map_err(|(why, _)| why)?;
        down.extend(undo.start(cfg, row, long).err());
    }
    Ok(down)
}

/// The rows of a fragment.
fn row_ids(fragment: &Value) -> Vec<String> {
    fragment
        .items("rows")
        .filter_map(|r| r.str_of("id"))
        .collect()
}

/// One LAN change (`expose.lan`, or `expose.off` of one) as one transaction. `copy`, the rows as they were for
/// loopback, is planned again with this release's row profiles (`sandbox::rewrap_fragment`): a copy kept from before
/// the row sandbox, or from before an upgrade, never comes back as it was. `rec`, the receipt, gets that copy, its rows
/// and no `host`, and is written before the first row restarts: a receipt with no host is a change that is not over, so
/// after a crash `expose.off` still has the copy to put back, and `held`, the rows that a person had stopped. Then the rows restart on the LAN address of `to` (the
/// `lan` block and the host), or on the copy. The app receipt says what this release planned for its rows (`sandbox`, as
/// an install or upgrade does), and with `to` the receipt gets its host. A row that does not come up on the LAN is a
/// failure. One that does not come up on loopback is not: the door is closed, and the Ok says which rows are down.
/// A failure puts every file back, rebuilds the registry and restarts the rows (`appundo::undo_all`: the rows start only
/// when the rebuild and its reload worked); the old receipt comes back only when all of that worked.
fn switch_bind(
    ctx: &Ctx,
    (verb, txn): (&str, &str),
    (cat, app): (&appcatalog::Catalog, &App),
    (copy, mut rec): (&Value, Value),
    to: Option<(&Value, &str)>,
) -> Result<Vec<String>, Box<(ExitCode, Envelope)>> {
    let cfg = &ctx.cfg;
    let id = app.id.as_str();
    let mut profiles = appundo::Undos::new();
    // Only the profiles changed so far: the rows are not restarted.
    let early = |profiles, code, why: &str| {
        let _ = appundo::undo_all(ctx, txn, profiles);
        Box::new(refuse(verb, code, why, Some("boldos verify apps")))
    };
    let (copy, sum) = match crate::sandbox::rewrap_fragment(cfg, cat, app, copy, &mut profiles) {
        Ok(f) => f,
        Err((code, _, why)) => return Err(early(profiles, code, &why)),
    };
    let rows = row_ids(&copy);
    let lan_path = receipt_path(cfg, id);
    let lan_text = std::fs::read_to_string(&lan_path).ok();
    let write_lan = |rec: &Value| {
        std::fs::create_dir_all(cfg.state.join("receipts"))
            .and_then(|()| store::write_json(&lan_path, rec, 0o644))
            .map_err(|e| format!("cannot write the receipt: {e}"))
    };
    rec.set("rows", Value::Arr(rows.iter().map(|r| s(r)).collect()));
    rec.set("fragment", copy.clone());
    // The rows that a person stopped stay down. After a change that did not end, its own stops read the same, so its
    // receipt says which rows were held before it.
    let open = lan_text
        .as_deref()
        .and_then(|t| bold_proto::json::parse(t).ok())
        .filter(|r| r.str_of("host").is_none());
    let kept = open.as_ref().and_then(|r| r.field("held")).cloned();
    let held = kept.or_else(|| {
        let kids = apptree::children_with(cfg, Budget::Long)?;
        let rows = apptree::held_stopped(&kids);
        Some(Value::Arr(rows.iter().map(|r| s(r)).collect()))
    });
    let mut open = rec.clone();
    open.set("host", Value::Null);
    if let Some(held) = &held {
        open.set("held", held.clone());
    }
    if let Err(why) = write_lan(&open) {
        return Err(early(profiles, ExitCode::VerifyFailed, &why));
    }
    let frag = apptree::fragment_path(cfg, id);
    let receipt = appfiles::receipt_path(cfg, id);
    let receipt_text = std::fs::read_to_string(&receipt).ok();
    // Newest first: the rows stop, the files come back, the profiles come back, the registry is rebuilt and reloaded,
    // and then the rows start.
    let stopped = appfiles::desired(cfg, id).as_deref() == Some("stopped");
    let is_held = |r: &String| {
        let list = held.as_ref().and_then(Value::as_arr);
        list.is_some_and(|l| l.iter().any(|h| h.as_str() == Some(r)))
    };
    let rows: Vec<String> = rows
        .into_iter()
        .filter(|r| !stopped && !is_held(r))
        .collect();
    let mut undo = appundo::Undos::new();
    undo.push(appundo::Undo::StartOld {
        id: id.to_string(),
        rows: rows.clone(),
        agent: false,
        started: true,
    });
    undo.push(appundo::Undo::Regen);
    for u in profiles.into_list() {
        undo.push(u);
    }
    undo.push(appundo::Undo::Restore(
        receipt.clone(),
        receipt_text.clone(),
    ));
    undo.push(appundo::Undo::Restore(
        frag.clone(),
        std::fs::read_to_string(&frag).ok(),
    ));
    undo.push(appundo::Undo::StopRows(rows.clone()));
    let bind = match to {
        Some((block, host)) => lan_fragment(&copy, block, host),
        None => copy,
    };
    let done = rebind(ctx, id, &bind, &rows, txn, &mut undo)
        .and_then(|down| match to {
            Some((_, host)) if !down.is_empty() => Err(format!(
                "the app did not come up on {host}: {}",
                down.join("; ")
            )),
            _ => Ok(down),
        })
        .and_then(|down| {
            // None: the copy was kept as it was.
            let (Some(sum), Some(text)) = (&sum, &receipt_text) else {
                return Ok(down);
            };
            bold_proto::json::parse(text)
                .map_err(|e| e.to_string())
                .and_then(|mut r| {
                    r.set("sandbox", sum.to_json());
                    store::write_json(&receipt, &r, 0o644).map_err(|e| e.to_string())
                })
                .map_err(|e| format!("cannot write the app receipt: {e}"))
                .map(|()| down)
        })
        .and_then(|down| {
            if let Some((_, host)) = to {
                rec.set("host", s(host));
                write_lan(&rec)?;
            }
            Ok(down)
        });
    done.map_err(|why| {
        let mut problems = appundo::undo_all(ctx, txn, undo);
        if problems.is_empty() {
            let old = appundo::Undo::Restore(lan_path.clone(), lan_text);
            problems = appundo::undo_all(ctx, txn, vec![old]);
        }
        let tail = if problems.is_empty() {
            String::new()
        } else {
            format!(" (and putting it back failed: {})", problems.join("; "))
        };
        Box::new(refuse(
            verb,
            ExitCode::VerifyFailed,
            &format!("{why}{tail}"),
            Some("boldos verify expose"),
        ))
    })
}

/// `expose.lan <app>`: the app listens on the Mac's LAN address. Tier 2, per app, one receipt
/// (`mode: "lan"`, `host`, `port`, the loopback `fragment` that `expose.off` puts back). Only an app whose
/// catalogue entry has a `lan` block can do it. The call holds the single-flight lock (the caller's `job`).
/// The same call again after the address moved rebinds the new address; with the same address it changes nothing. After
/// a change that a crash cut off (a receipt with no host) it does the change again.
pub fn lan(ctx: &Ctx, id: &str, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = "expose.lan";
    if let Some(f) = crate::appjournal::refuse_open(cfg, verb, id) {
        return f;
    }
    let cat = match applookup::catalogue_or_fail(cfg, verb) {
        Ok(c) => c,
        Err(f) => return *f,
    };
    let app = match applookup::installed_app(cfg, &cat, verb, id) {
        Ok(a) => a,
        Err(f) => return *f,
    };
    let Some(lan_block) = app.lan.as_ref() else {
        return refuse(
            verb,
            ExitCode::RefusedByPolicy,
            "this app has no LAN bind in its catalogue entry, so it cannot listen on the LAN",
            Some("boldos app <id>"),
        );
    };
    let Some(port) = app.ports.first().copied() else {
        return refuse(verb, ExitCode::Usage, "the app has no port to expose", None);
    };
    let old = store::read_json(&receipt_path(cfg, id));
    if old
        .as_ref()
        .is_some_and(|r| r.str_of("mode").as_deref() != Some("lan"))
    {
        return refuse(
            verb,
            ExitCode::StateConflict,
            "the app is exposed on the tailnet, and one app has one exposure",
            Some(&format!(
                "boldos expose off {id}, then expose it on the LAN"
            )),
        );
    }
    let host = match lan_address(cfg) {
        Ok(h) => h.to_string(),
        Err(why) => {
            return refuse(
                verb,
                ExitCode::StateConflict,
                &why,
                Some("connect the Mac to a network, then run the command again"),
            )
        }
    };
    if old.as_ref().and_then(|r| r.str_of("host")).as_deref() == Some(host.as_str()) {
        let mut e = Envelope::new(verb, true);
        e.data = Some(obj(vec![
            ("app", s(id)),
            ("mode", s("lan")),
            ("host", s(&host)),
            ("port", ni(port)),
            ("outcome", s("already_exposed")),
        ]));
        e.next = vec!["boldos verify expose".to_string()];
        return (ExitCode::Ok, e);
    }
    // The loopback fragment: the receipt of an earlier LAN call holds it (the file on disk is already LAN).
    let loopback = match old.as_ref().and_then(|r| r.get("fragment").cloned()) {
        Some(f) => f,
        None => match store::read_json(&apptree::fragment_path(cfg, id)) {
            Some(f) => f,
            None => {
                return refuse(
                    verb,
                    ExitCode::Internal,
                    "the app has no registry fragment",
                    Some("boldos app <id>"),
                )
            }
        },
    };
    // `switch_bind` adds the rows, the fragment and the host.
    let rec = obj(vec![
        ("v", ni(1)),
        ("kind", s("expose")),
        ("id", s(id)),
        ("mode", s("lan")),
        ("port", ni(port)),
        ("txn", s(txn)),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
    ]);
    if let Err(f) = switch_bind(
        ctx,
        (verb, txn),
        (&cat, app),
        (&loopback, rec),
        Some((lan_block, &host)),
    ) {
        return *f;
    }
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.next = vec!["boldos verify expose".to_string()];
    e.data = Some(obj(vec![
        ("app", s(id)),
        ("mode", s("lan")),
        ("host", s(&host)),
        ("port", ni(port)),
        ("txn", s(txn)),
        ("outcome", s("committed")),
    ]));
    (ExitCode::Ok, e)
}

/// `expose.off` for a LAN receipt: the loopback fragment goes back, the rows restart, then the receipt goes. Rows that do
/// not come up on loopback make the answer exit 2, but the door is closed.
fn lan_off(ctx: &Ctx, id: &str, rec: &Value, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = "expose.off";
    let (Some(fragment), Some(port)) = (
        rec.get("fragment").cloned(),
        rec.get("port").and_then(Value::as_i64),
    ) else {
        return refuse(
            verb,
            ExitCode::Internal,
            "the LAN receipt has no loopback fragment",
            None,
        );
    };
    // With no catalogue entry for the app there is no policy to plan the loopback copy with (`switch_bind`), so nothing
    // changes: the LAN bind and the receipt stay.
    let cat = match applookup::load(cfg) {
        Ok(c) => c,
        Err(e) => {
            return refuse(
                verb,
                ExitCode::StateConflict,
                &format!("the catalogue does not load, so the loopback copy cannot be planned; the app stays on the LAN: {}", e.join("; ")),
                Some("boldos verify apps"),
            )
        }
    };
    let Some(app) = cat.app(id) else {
        return refuse(
            verb,
            ExitCode::StateConflict,
            "the app is not in this release's catalogue, so the loopback copy cannot be planned; the app stays on the LAN",
            Some("boldos verify apps"),
        );
    };
    let down = match switch_bind(
        ctx,
        (verb, txn),
        (&cat, app),
        (&fragment, rec.clone()),
        None,
    ) {
        Ok(d) => d,
        Err(f) => return *f,
    };
    if let Err(e) = std::fs::remove_file(receipt_path(cfg, id)) {
        return refuse(
            verb,
            ExitCode::Internal,
            &format!("the app is back on loopback but the receipt stays: {e}"),
            None,
        );
    }
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.next = vec!["boldos verify expose".to_string()];
    e.data = Some(obj(vec![
        ("app", s(id)),
        ("port", ni(port)),
        ("mode", s("lan")),
        ("outcome", s("off")),
    ]));
    if !down.is_empty() {
        e.ok = false;
        e.error = Some(format!(
            "the app is off the LAN, but it did not come up on loopback: {}",
            down.join("; ")
        ));
        e.suggestion = Some("boldos verify apps".to_string());
        return (ExitCode::VerifyFailed, e);
    }
    (ExitCode::Ok, e)
}

// ── the guard ───────────────────────────────────────────────────────────────────────────────────

/// The fire script: the shared head, the revert of the one serve entry, the shared tail.
pub fn render_script(
    cfg: &Config,
    bin: &Path,
    txn: &str,
    dir: &Path,
    id: &str,
    port: i64,
) -> String {
    let mut t = deadman::script_head(txn, dir, &cfg.state);
    let off: Vec<String> = off_args(port)
        .iter()
        .map(|a| deadman::sh_quote(a))
        .collect();
    // The fire script runs as root (launchd, system domain): the CLI runs as `ts_run_as` says, the same as in helperd.
    let (real, who) = ts_run_as(cfg, bin);
    t.push_str(&format!(
        "{}{} {} </dev/null >>\"$D/fire.log\" 2>&1\n",
        fire_prefix(cfg, &who),
        deadman::q(&real),
        off.join(" ")
    ));
    t.push_str("rc=$?\n");
    t.push_str(&format!(
        "echo {} \"$rc\" >> \"$D/script-result\"\n",
        deadman::sh_quote(&format!("expose-{id}"))
    ));
    t.push_str("if [ \"$rc\" -eq 0 ]; then\n");
    t.push_str(&format!("  rm -f {}\n", deadman::q(&receipt_path(cfg, id))));
    t.push_str("else ok=0; fi\n");
    t.push_str(&deadman::script_tail(
        &deadman::plist_path(cfg),
        &cfg.launchctl,
        &cfg.deadman_label,
    ));
    t
}

/// Write `arm.json`, the deadline, the script and the plist, then bootstrap the job. Returns the deadline.
fn arm(
    ctx: &Ctx,
    class: &str,
    txn: &str,
    id: &str,
    port: i64,
    bin: &Path,
    secs: i64,
) -> Result<i64, String> {
    let cfg = &ctx.cfg;
    let dir = deadman::dir(cfg, txn);
    let deadline_ms = now_ms() + secs * 1000;
    deadman::mkdir_private(&dir)
        .map_err(|e| format!("cannot create the dead-man directory: {e}"))?;
    let record = obj(vec![
        ("v", ni(1)),
        ("kind", s(KIND)),
        ("txn", s(txn)),
        ("class", s(class)),
        ("app", s(id)),
        ("port", ni(port)),
        ("deadline_ms", ni(deadline_ms)),
    ]);
    store::write_json(&dir.join("arm.json"), &record, 0o600)
        .map_err(|e| format!("cannot write arm.json: {e}"))?;
    store::write_text(
        &dir.join("deadline"),
        &format!("{}\n", deadline_ms / 1000 + deadman::GRACE_SECS),
        0o600,
    )
    .map_err(|e| format!("cannot write the deadline: {e}"))?;
    let script = render_script(cfg, bin, txn, &dir, id, port);
    let plist = deadman::render_plist(
        &cfg.deadman_label,
        &cfg.sh,
        &dir.join("fire.sh"),
        &dir.join("launchd.log"),
    );
    deadman::install(cfg, &dir, &script, &plist)?;
    Ok(deadline_ms)
}

fn disarm(ctx: &Ctx, txn: &str) {
    let _ = deadman::remove_job(&ctx.cfg);
    let _ = std::fs::remove_dir_all(deadman::dir(&ctx.cfg, txn));
}

/// `expose.tailnet`. `guard`: the call came over the tailnet, so it is armed and waits for `confirm`.
/// The caller holds the single-flight lock and keeps it when the answer's `data.outcome` is `awaiting_confirm`.
pub fn tailnet(
    ctx: &Ctx,
    class: &str,
    id: &str,
    guard: bool,
    secs: i64,
    txn: &str,
) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = "expose.tailnet";
    if let Some(f) = crate::appjournal::refuse_open(cfg, verb, id) {
        return f;
    }
    let port = match app_port(ctx, verb, id) {
        Ok(p) => p,
        Err(f) => return *f,
    };
    let Some(bin) = tailscale_bin(cfg) else {
        return no_tailscale(verb);
    };
    if let crate::modrun::RunAs::Refused(why) = ts_run_as(cfg, &bin).1 {
        return refuse(verb, ExitCode::StateConflict, &why, None);
    }
    if on_lan(cfg, id) {
        return refuse(
            verb,
            ExitCode::StateConflict,
            "the app is exposed on the LAN, and one app has one exposure",
            Some(&format!(
                "boldos expose off {id}, then expose it on the tailnet"
            )),
        );
    }
    let path = receipt_path(cfg, id);
    let old_text = std::fs::read_to_string(&path).ok();
    let had = store::read_json(&path)
        .is_some_and(|r| r.get("port").and_then(Value::as_i64) == Some(port));
    // Asked before the first change: with no answer, neither the entry nor its undo could be confirmed.
    let open = match serving(cfg, &bin, port) {
        Ok(open) => open,
        Err(e) => {
            return refuse(
                verb,
                ExitCode::VerifyFailed,
                &format!("nothing changed: {e}"),
                Some("boldos verify expose"),
            )
        }
    };
    // The door is open already: nothing changes, so no guard may close it.
    if had && open {
        let mut e = Envelope::new(verb, true);
        e.data = Some(obj(vec![
            ("app", s(id)),
            ("port", ni(port)),
            ("mode", s("tailnet")),
            ("outcome", s("already_exposed")),
        ]));
        e.next = vec!["boldos verify expose".to_string()];
        return (ExitCode::Ok, e);
    }
    // Armed before the first side effect: a call that cannot be guarded does not run.
    let deadline = if guard {
        match arm(ctx, class, txn, id, port, &bin, secs) {
            Ok(d) => Some(d),
            Err(why) => {
                disarm(ctx, txn);
                return refuse(
                    verb,
                    ExitCode::Internal,
                    &format!("the dead-man could not be armed, so nothing changed: {why}"),
                    None,
                );
            }
        }
    } else {
        None
    };
    // The receipt is there before the entry, and goes only when the entry is confirmed gone: after a crash or a failed
    // undo, `expose.off` and `app.remove` still know what to close.
    let undo = |ctx: &Ctx, why: String| {
        let mut gone = had;
        if !had {
            let _ = run_ts(cfg, &bin, &off_args(port));
            gone = serving(cfg, &bin, port) == Ok(false)
                && match &old_text {
                    Some(t) => store::write_text(&path, t, 0o644),
                    None => std::fs::remove_file(&path),
                }
                .is_ok();
        }
        disarm(ctx, txn);
        let (why, next) = if gone {
            (why, "boldos verify expose".to_string())
        } else {
            (
                format!("{why}; the exposure is not confirmed closed, so its receipt stays"),
                format!("boldos expose off {id}"),
            )
        };
        refuse(verb, ExitCode::VerifyFailed, &why, Some(&next))
    };
    let written = std::fs::create_dir_all(cfg.state.join("receipts"))
        .and_then(|()| store::write_json(&path, &receipt_doc(id, port, txn), 0o644));
    if let Err(e) = written {
        disarm(ctx, txn);
        return refuse(
            verb,
            ExitCode::VerifyFailed,
            &format!("cannot write the receipt, so nothing changed: {e}"),
            Some("boldos verify expose"),
        );
    }
    let o = run_ts(cfg, &bin, &serve_args(port));
    if !o.success() {
        return undo(
            ctx,
            format!("tailscale serve failed: {} {}", o.why(), o.stderr_tail()),
        );
    }
    match serving(cfg, &bin, port) {
        Ok(true) => {}
        Ok(false) => return undo(ctx, "the serve entry does not read back".to_string()),
        Err(e) => return undo(ctx, e),
    }
    let mut data = obj(vec![
        ("app", s(id)),
        ("port", ni(port)),
        ("mode", s("tailnet")),
        ("txn", s(txn)),
    ]);
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    if let Some(deadline_ms) = deadline {
        // `confirm` reads this marker: before it, the change is still running and cannot be confirmed.
        if let Err(err) = std::fs::write(deadman::dir(cfg, txn).join("committed"), "") {
            return undo(ctx, format!("dead-man commit marker: {err}"));
        }
        let confirm = format!("boldos confirm {txn}");
        data.set("outcome", s("awaiting_confirm"));
        data.set(
            "deadman",
            obj(vec![
                ("deadline", s(&fmt_ts(deadline_ms))),
                ("seconds", ni(secs)),
                ("confirm", s(&confirm)),
            ]),
        );
        ctx.event(
            "txn.deadman.arm",
            Sev::Info,
            &format!("expose guard armed for {secs}s"),
            Some(txn),
            data.clone(),
            None,
        );
        e.next = vec![confirm];
    } else {
        data.set("outcome", s("committed"));
        e.next = vec!["boldos verify expose".to_string()];
    }
    e.data = Some(data);
    (ExitCode::Ok, e)
}

/// Is this app's exposure a LAN one?
pub fn on_lan(cfg: &Config, id: &str) -> bool {
    store::read_json(&receipt_path(cfg, id))
        .is_some_and(|r| r.str_of("mode").as_deref() == Some("lan"))
}

/// `expose.off`: the serve entry goes, then its receipt. No receipt: nothing to do. `txn`: the job that asks for it.
pub fn off(ctx: &Ctx, id: &str, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let verb = "expose.off";
    let Some(rec) = store::read_json(&receipt_path(cfg, id)) else {
        // Unknown ids are refused; a known app that is not exposed is fine.
        if let Ok(cat) = applookup::catalogue_or_fail(cfg, verb) {
            if cat.app(id).is_none() {
                return applookup::unknown(verb);
            }
        }
        let mut e = Envelope::new(verb, true);
        e.data = Some(obj(vec![("app", s(id)), ("outcome", s("not_exposed"))]));
        return (ExitCode::Ok, e);
    };
    if rec.str_of("mode").as_deref() == Some("lan") {
        return lan_off(ctx, id, &rec, txn);
    }
    let Some(port) = rec.get("port").and_then(Value::as_i64) else {
        return refuse(verb, ExitCode::Internal, "the receipt has no port", None);
    };
    let bin = tailscale_bin(cfg);
    // With no Tailscale on the Mac nothing serves the port: only the receipt is left.
    if let Some(bin) = &bin {
        let o = run_ts(cfg, bin, &off_args(port));
        // `off` may fail when the entry is already gone: the status decides.
        match serving(cfg, bin, port) {
            Ok(false) => {}
            Ok(true) => {
                return refuse(
                    verb,
                    ExitCode::VerifyFailed,
                    &format!("the serve entry is still there: {}", o.stderr_tail()),
                    Some(&off_recovery(cfg, bin, id, port)),
                )
            }
            Err(e) => {
                let hint = off_recovery(cfg, bin, id, port);
                return refuse(verb, ExitCode::VerifyFailed, &e, Some(&hint));
            }
        }
    }
    if let Err(e) = std::fs::remove_file(receipt_path(cfg, id)) {
        return refuse(
            verb,
            ExitCode::Internal,
            &format!("the serve entry is off but the receipt stays: {e}"),
            None,
        );
    }
    crate::status_file::clear_expose_degraded(ctx, id);
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.next = vec!["boldos verify expose".to_string()];
    let mut data = obj(vec![
        ("app", s(id)),
        ("port", ni(port)),
        ("outcome", s("off")),
    ]);
    if bin.is_none() {
        data.set(
            "note",
            s("no Tailscale was found on this Mac, so only the receipt was removed; if you install Tailscale again, check `tailscale serve status`"),
        );
    }
    e.data = Some(data);
    (ExitCode::Ok, e)
}

/// The next step after an `off` that left the entry. An entry made as root (0.1.52 ran every CLI as root) may refuse
/// the owner (round-5 review, Astra #9, 2026-12-14), and BoldOS does not run an owner-writable CLI as root (P1), so for
/// an owner-run CLI the answer gives the owner's own recovery.
fn off_recovery(cfg: &Config, bin: &Path, id: &str, port: i64) -> String {
    match ts_run_as(cfg, bin) {
        (real, crate::modrun::RunAs::Owner(..)) => format!(
            "the Tailscale CLI ran as the owner, and an entry an earlier BoldOS made as root may refuse the \
             owner: run sudo {} serve --https={port} off, then boldos expose off {id}",
            real.display()
        ),
        _ => "boldos verify expose".to_string(),
    }
}

/// The confirm holds the claim: remove the job, drop the directory, free the lock.
pub fn finish_confirm(ctx: &Ctx, dir: &Path, record: &Value) -> Result<(), String> {
    let txn = record.str_of("txn").ok_or("arm.json has no txn")?;
    let job = deadman::remove_job(&ctx.cfg);
    ctx.event(
        "txn.deadman.confirm",
        Sev::Info,
        "expose guard disarmed by confirm",
        Some(&txn),
        obj(vec![
            ("class", s(&record.str_of("class").unwrap_or_default())),
            ("job", s(&job)),
        ]),
        None,
    );
    let _ = std::fs::remove_dir_all(dir);
    ctx.release(&txn);
    Ok(())
}

/// Revert the serve entry and drop its receipt: at the deadline, or at start. A claim by `confirm` is
/// honoured; a claim by the sh script is waited for, and helperd's own revert then runs over it (`off` is
/// idempotent).
fn fire(ctx: &Ctx, dir: &Path, record: &Value, reason: &str) {
    let cfg = &ctx.cfg;
    let txn = record.str_of("txn").unwrap_or_default();
    let by = match deadman::claim(dir, "helperd") {
        Ok(Claim::Taken(by)) if !by.is_empty() => by,
        _ => "helperd".to_string(),
    };
    if by == "confirm" {
        if let Err(e) = finish_confirm(ctx, dir, record) {
            bold_proto::logeln!("bold-helperd: confirm of {txn} not finished: {e}");
        }
        return;
    }
    if by == "deadman" {
        let until = std::time::Instant::now() + deadman::SCRIPT_WAIT_PER_MODULE;
        while !dir.join("script-outcome").is_file() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let job = deadman::remove_job(cfg);
    let id = record.str_of("app").unwrap_or_default();
    let port = record.get("port").and_then(Value::as_i64).unwrap_or(0);
    let reverted = match tailscale_bin(cfg) {
        Some(bin) => {
            let _ = run_ts(cfg, &bin, &off_args(port));
            matches!(serving(cfg, &bin, port), Ok(false))
        }
        None => false,
    };
    if reverted {
        let _ = std::fs::remove_file(receipt_path(cfg, &id));
    } else {
        // The entry is still served and the receipt stays: `status` must say degraded, with the next step.
        crate::status_file::write_expose_degraded(ctx, &txn, &id);
    }
    let outcome = if reverted { "restored" } else { "partial" };
    ctx.event(
        "txn.deadman.fire",
        if reverted { Sev::Warn } else { Sev::Error },
        &format!("expose guard fired ({reason}): {outcome}"),
        Some(&txn),
        obj(vec![
            ("reason", s(reason)),
            ("by", s(&by)),
            ("outcome", s(outcome)),
            ("app", s(&id)),
            ("job", s(&job)),
        ]),
        None,
    );
    let _ = std::fs::remove_dir_all(dir);
    ctx.release(&txn);
}

/// One watcher tick for an expose guard (`txn::watch` calls it for `kind: "expose"`).
pub fn tick(ctx: &Ctx, dir: &Path, record: &Value) {
    if !dir.join("committed").is_file() {
        return;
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
    if go {
        fire(ctx, dir, record, "deadline");
    }
}

/// At start: every expose guard that survived a restart or a reboot fires now (nothing else runs yet).
pub fn recover(ctx: &Ctx) {
    let entries = std::fs::read_dir(ctx.dir("deadman"));
    for dir in entries.into_iter().flatten().flatten().map(|e| e.path()) {
        if let Some(record) = store::read_json(&dir.join("arm.json")) {
            if record.str_of("kind").as_deref() == Some(KIND) {
                fire(ctx, &dir, &record, "start");
            }
        }
    }
}

// ── verify lines ────────────────────────────────────────────────────────────────────────────────

/// One process's listener, from `lsof -F pcLn`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub cmd: String,
    pub user: String,
    pub host: String,
    pub port: u16,
}

/// Parse `lsof -b -w -nP -iTCP -sTCP:LISTEN -F pcLn`: a `p` line starts a process, `c` and `L` name it, each `n`
/// line is one listener (`127.0.0.1:8480`, `*:80`, `[::1]:80`).
pub fn parse_lsof(text: &str) -> Vec<Listener> {
    let (mut cmd, mut user) = (String::new(), String::new());
    let mut v = Vec::new();
    for line in text.lines() {
        let (tag, rest) = line.split_at(line.chars().next().map_or(0, char::len_utf8));
        match tag {
            "p" => {
                cmd.clear();
                user.clear();
            }
            "c" => cmd = rest.to_string(),
            "L" => user = rest.to_string(),
            "n" => {
                if let Some((host, port)) = rest.rsplit_once(':') {
                    if let Ok(port) = port.parse::<u16>() {
                        v.push(Listener {
                            cmd: cmd.clone(),
                            user: user.clone(),
                            host: host.to_string(),
                            port,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    v
}

pub fn is_loopback(host: &str) -> bool {
    host.starts_with("127.") || host == "[::1]" || host == "localhost"
}

/// A listener that is BoldOS's: a role user, a `bold*` command, or a port of an installed app.
pub fn is_boldos(l: &Listener, app_ports: &[u16]) -> bool {
    ROLE_USERS.contains(&l.user.as_str())
        || l.cmd.starts_with("bold")
        || app_ports.contains(&l.port)
}

/// The red listeners: BoldOS's, not on loopback, and with no receipt for their port. A tailnet receipt
/// (`receipted`) clears the port on any address; a LAN receipt (`lan`: port and host) clears it only on the
/// receipt's own address, so a wildcard bind of a LAN-exposed port is still red.
pub fn unexpected<'a>(
    ls: &'a [Listener],
    app_ports: &[u16],
    receipted: &[u16],
    lan: &[(u16, String)],
) -> Vec<&'a Listener> {
    ls.iter()
        .filter(|l| {
            !is_loopback(&l.host)
                && is_boldos(l, app_ports)
                && !receipted.contains(&l.port)
                && !lan.iter().any(|(p, h)| *p == l.port && *h == l.host)
        })
        .collect()
}

/// Listeners at the dashboard's port that are not the dashboard, on any address. A page there can look like the dashboard and
/// ask for the approval passphrase (found by the review before the source was published, 2026-12-26).
pub fn dashboard_strangers(ls: &[Listener]) -> Vec<&Listener> {
    ls.iter()
        .filter(|l| l.port == bold_proto::paths::DASHBOARD_PORT && l.user != ROLE_USERS[1])
        .collect()
}

fn names(ls: &[&Listener]) -> String {
    let v: Vec<String> = ls
        .iter()
        .map(|l| format!("{}@{}:{}", l.cmd, l.host, l.port))
        .collect();
    v.join(", ")
}

fn line(check: &str, want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine::new("expose", check, want, got, ok, detail).cut(80, 160)
}

/// The `expose` verify lines: each tailnet receipt's serve entry, each LAN receipt's listener, and the listener
/// audit. Nothing when no `lsof` is configured and there is no receipt (a test rig).
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    let mut out = Vec::new();
    let recs = receipts(cfg);
    let bin = tailscale_bin(cfg);
    let probe = (!cfg.lsof.as_os_str().is_empty()).then(|| {
        // `-b`: no stat/lstat/readlink, so a hung network mount cannot hang verify (survival scenario 10); `-w`:
        // no warning for what `-b` skips. `-n -P`: no DNS or port-name lookups.
        exec::run(
            &cfg.lsof,
            &["-b", "-w", "-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcLn"],
            &cfg.state,
            LSOF_TIMEOUT,
        )
    });
    // lsof exits 1 when it finds nothing; only a failure to run, or a part of the list, is a problem.
    let ran = probe
        .as_ref()
        .filter(|o| o.spawn_error.is_none() && !o.timed_out && !o.cut());
    let ls = ran.map(|o| parse_lsof(&o.stdout));
    for (id, rec) in &recs {
        let port = rec.get("port").and_then(Value::as_i64).unwrap_or(0);
        if rec.str_of("mode").as_deref() == Some("lan") {
            let check = format!("lan_{id}");
            let Some(host) = rec.str_of("host") else {
                let how = format!(
                    "a LAN change was cut off: boldos expose off {id}, or boldos expose lan {id}"
                );
                out.push(line(&check, "finished", "unfinished", false, &how));
                continue;
            };
            let want = format!("listening on {host}");
            let (got, ok, detail) = match &ls {
                None => (
                    "unreadable".to_string(),
                    false,
                    "the listener table could not be read".to_string(),
                ),
                Some(ls) => match lan_state(ls, &host, port) {
                    (got, false, _)
                        if got == "missing"
                            && appfiles::desired(cfg, id).as_deref() == Some("stopped") =>
                    {
                        (
                            "stopped".to_string(),
                            true,
                            "stopped by request".to_string(),
                        )
                    }
                    l => l,
                },
            };
            out.push(line(&check, &want, &got, ok, &detail));
            continue;
        }
        let check = format!("serve_{id}");
        let (got, ok, detail) = match bin.as_deref().map(|b| serving(cfg, b, port)) {
            Some(Ok(true)) => (
                "serving".to_string(),
                true,
                "tailscale serve status".to_string(),
            ),
            Some(Ok(false)) => (
                "missing".to_string(),
                false,
                "a receipt exists but tailscale does not serve the port".to_string(),
            ),
            Some(Err(e)) => ("unreadable".to_string(), false, e),
            None => (
                "no tailscale".to_string(),
                false,
                "no Tailscale CLI found".to_string(),
            ),
        };
        out.push(line(&check, "serving", &got, ok, &detail));
    }
    let Some(o) = probe else {
        return out;
    };
    let Some(ls) = ls else {
        out.push(line("listeners", "audited", "not run", false, &o.why()));
        return out;
    };
    let installed = appfiles::installed_ids(cfg);
    let app_ports: Vec<u16> = applookup::load(cfg)
        .map(|c| {
            c.apps
                .iter()
                .filter(|a| installed.contains(&a.id))
                .flat_map(|a| a.ports.iter().filter_map(|p| u16::try_from(*p).ok()))
                .collect()
        })
        .unwrap_or_default();
    let port_of = |r: &Value, k: &str| {
        r.get(k)
            .and_then(Value::as_i64)
            .and_then(|p| u16::try_from(p).ok())
    };
    let receipted: Vec<u16> = recs
        .iter()
        .filter(|(_, r)| r.str_of("mode").as_deref() != Some("lan"))
        .filter_map(|(_, r)| port_of(r, "https"))
        .collect();
    let lan: Vec<(u16, String)> = recs
        .iter()
        .filter(|(_, r)| r.str_of("mode").as_deref() == Some("lan"))
        .filter_map(|(_, r)| Some((port_of(r, "port")?, r.str_of("host")?)))
        .collect();
    let bad = unexpected(&ls, &app_ports, &receipted, &lan);
    if bad.is_empty() {
        out.push(line(
            "listeners",
            "none",
            "none",
            true,
            &format!("{} listener(s), none unexpected", ls.len()),
        ));
    } else {
        out.push(line(
            "listeners",
            "none",
            &names(&bad),
            false,
            "a BoldOS listener is on a non-loopback address with no expose receipt",
        ));
    }
    let strangers = dashboard_strangers(&ls);
    if !strangers.is_empty() {
        out.push(line(
            "dashboard_port",
            "only bold-web",
            &names(&strangers),
            false,
            "another program listens at the dashboard's port: type no passphrase there, find it with lsof -nP -iTCP:8480",
        ));
    }
    out
}

/// What the listeners say about a LAN receipt: `(got, ok, detail)`.
fn lan_state(ls: &[Listener], host: &str, port: i64) -> (String, bool, String) {
    let on_port: Vec<&Listener> = ls.iter().filter(|l| i64::from(l.port) == port).collect();
    if on_port.iter().any(|l| l.host == host) {
        ("listening".into(), true, "lsof".into())
    } else if on_port.iter().any(|l| !is_loopback(&l.host)) {
        (
            "wrong address".into(),
            false,
            format!("the app listens on another address than {host}: the Mac's address moved, or the bind is wider"),
        )
    } else {
        (
            "missing".into(),
            false,
            format!("nothing listens on {host}:{port}; run the expose command again, or boldos expose off"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Privilege review P1 (2026-12-14): helperd ran the first Tailscale CLI it found as root, from paths the owner can
    /// write (`/opt/homebrew/bin`, `/Applications`). Root only for a root-only chain; else the owner; else not at all.
    #[test]
    fn the_tailscale_cli_runs_as_root_only_from_a_root_only_chain() {
        use crate::modrun::RunAs;
        let me = nix::unistd::getuid().as_raw();
        let mut cfg = Config::under(Path::new("/tmp/x"), Path::new("/nonexistent"));
        cfg.owner_uid = Some(me);
        let mine = std::env::temp_dir().join(format!("bh-ts-{}", std::process::id()));
        std::fs::write(&mine, "#!/bin/sh\n").unwrap();
        let (real, who) = ts_run_as(&cfg, &mine);
        assert_eq!(real, std::fs::canonicalize(&mine).unwrap());
        assert!(matches!(who, RunAs::Owner(u, _) if u == me), "{who:?}");
        // Negative control: a root-owned binary in a root-owned chain (`/bin/sh`) still runs as root.
        assert!(root_chain(Path::new("/bin/sh")));
        assert_eq!(ts_run_as(&cfg, Path::new("/bin/sh")).1, RunAs::Root);
        // `/Applications` is group-writable (admin): not root-only, whoever owns the app.
        assert!(!root_chain(Path::new("/Applications")));
        // No owner uid: refused, never root; the fire script gets no CLI line from a refusal (tailnet refuses first).
        cfg.owner_uid = None;
        assert!(matches!(ts_run_as(&cfg, &mine).1, RunAs::Refused(_)));
        cfg.owner_uid = Some(me);
        assert!(fire_prefix(&cfg, &RunAs::Owner(me, 20)).starts_with("/usr/bin/sudo -n -u '#"));
        assert_eq!(fire_prefix(&cfg, &RunAs::Root), "");
        let _ = std::fs::remove_file(&mine);
    }
    use bold_proto::json;

    const LSOF: &str = "p101\ncollama\nL_boldsvc\nn127.0.0.1:11434\np102\ncbold-web\nL_boldweb\nn127.0.0.1:8480\np103\ncControlCenter\nLme\nn*:7000\np104\ncollama\nL_boldsvc\nn*:11434\nn[::1]:11434\n";

    #[test]
    fn lsof_output_parses_per_process() {
        let ls = parse_lsof(LSOF);
        assert_eq!(ls.len(), 5);
        assert_eq!(ls[0].cmd, "ollama");
        assert_eq!(ls[0].user, "_boldsvc");
        assert_eq!(ls[3].host, "*");
        assert_eq!(ls[4].host, "[::1]");
        assert!(parse_lsof("garbage\nn:x\nnnonsense").is_empty());
    }

    #[test]
    fn only_a_boldos_listener_off_loopback_without_a_receipt_is_red() {
        let ls = parse_lsof(LSOF);
        assert!(dashboard_strangers(&ls).is_empty(), "bold-web itself");
        let fake = parse_lsof("p7\ncnode\nLme\nn[::1]:8480\np8\ncbold-web\nLme\nn*:8480\n");
        assert_eq!(
            names(&dashboard_strangers(&fake)),
            "node@[::1]:8480, bold-web@*:8480",
            "by the user, not by the program's name"
        );
        let bad = unexpected(&ls, &[11434], &[], &[]);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!((bad[0].host.as_str(), bad[0].port), ("*", 11434));
        // The macOS service on :7000 is not BoldOS's, and a receipt for the port clears the listener.
        assert!(unexpected(&ls, &[11434], &[11434], &[]).is_empty());
        // A port that no installed app owns and no role user holds is not BoldOS's either.
        let other = [Listener {
            cmd: "tailscaled".into(),
            user: "root".into(),
            host: "100.64.0.1".into(),
            port: 9999,
        }];
        assert!(unexpected(&other, &[11434], &[], &[]).is_empty());
        assert_eq!(unexpected(&other, &[9999], &[], &[]).len(), 1);
    }

    #[test]
    fn a_lan_receipt_clears_only_its_own_address() {
        let ls = parse_lsof(
            "p1\nbold-x\nL_boldsvc\nn192.168.1.5:11434\np2\ncollama\nL_boldsvc\nn*:11434\n",
        );
        let lan = [(11434u16, "192.168.1.5".to_string())];
        let bad = unexpected(&ls, &[11434], &[], &lan);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(bad[0].host, "*", "the wildcard stays red");
        assert_eq!(unexpected(&ls, &[11434], &[], &[]).len(), 2);
    }

    #[test]
    fn the_lan_bind_goes_to_every_row_and_the_probes_follow() {
        let frag = json::parse(r#"{"format":1,"rows":[{"id":"a","env":{"OLLAMA_HOST":"127.0.0.1:11434","K":"v"},"ready":{"port":11434},"health":{"cmd":["c","ollama"],"everyS":300}},{"id":"a-b","health":{"port":9,"http":"/x"}}]}"#).unwrap();
        let lan = json::parse(
            r#"{"env":{"OLLAMA_HOST":"${lan}:11434"},"health_args":["--host","${lan}:11434"]}"#,
        )
        .unwrap();
        let out = lan_fragment(&frag, &lan, "192.168.1.5");
        let rows = out.get("rows").and_then(Value::as_arr).unwrap();
        let env = rows[0].get("env").unwrap();
        assert_eq!(
            env.str_of("OLLAMA_HOST").as_deref(),
            Some("192.168.1.5:11434")
        );
        assert_eq!(env.str_of("K").as_deref(), Some("v"));
        assert_eq!(
            rows[0].get("ready").unwrap().str_of("host").as_deref(),
            Some("192.168.1.5")
        );
        assert_eq!(
            json::to_string(rows[0].get("health").unwrap().get("cmd").unwrap()),
            r#"["c","ollama","--host","192.168.1.5:11434"]"#
        );
        assert_eq!(
            rows[1].get("health").unwrap().str_of("host").as_deref(),
            Some("192.168.1.5")
        );
        assert!(!json::to_string(&out).contains("${lan}"));
    }

    #[test]
    fn only_a_private_address_is_a_lan() {
        for ok in ["10.1.2.3", "172.16.0.9", "192.168.1.5"] {
            assert!(private_lan(ok.parse().unwrap()), "{ok}");
        }
        for no in [
            "100.64.0.1",
            "169.254.1.1",
            "8.8.8.8",
            "127.0.0.1",
            "0.0.0.0",
        ] {
            assert!(!private_lan(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn serve_argv_names_only_the_loopback_target() {
        assert_eq!(
            serve_args(11434),
            ["serve", "--bg", "--https=11434", "http://127.0.0.1:11434"]
        );
        assert_eq!(off_args(11434), ["serve", "--https=11434", "off"]);
    }
}
