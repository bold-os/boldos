//! The install needs of a package app (`bold_proto::package`; `docs/parts/apps.md`, "Package apps"). A vendor's pkg
//! ran these jobs as root in its own install scripts. Under BoldOS those scripts never run: the manifest asks, the
//! catalogue's grant bounds the ask, and helperd does the job. Each has an undo, a remove, and a verify line.
//!
//! - **`backup_exclude`**: each named data dir, `${data}/<dir>`, gets a sticky Time Machine exclusion
//!   (`tmutil addexclusion`, as root) and a Spotlight exclusion (`spotlight::exclude_path`, with its receipt
//!   `spotlight-app-<id>-<dir>.json`, so the uninstall removes it too). Time Machine must take it: a failure fails
//!   the install. Spotlight is best effort: its private calls can be missing on a macOS, and the receipt says what
//!   happened. Verify: `<id>.backup_exclude.<dir>`, `tmutil isexcluded`.
//! - **`secrets`**: each vault secret `<id>-<name>` is written to `${data}/secrets/<name>`, owner the service user,
//!   mode 0600, in a 0700 dir. `_boldsvc` owns `${data}`, so root never writes there by path: it opens each dir from
//!   `<state>` down without following a link (`O_NOFOLLOW | O_DIRECTORY`), makes the file under a fresh name
//!   (`O_CREAT | O_EXCL | O_NOFOLLOW`), sets the owner on the open file, and renames it in place relative to the
//!   dir. The receipt keeps only the fingerprint. Delivered at install, at each `app start`, and after an
//!   `add` or `rotate` of the vault secret. Verify: `<id>.secret.<name>`: the file's fingerprint equals the vault's.
//! - **`vms.net`**: one pf anchor for every app that asks (`bold_proto::vmnet`), written root-owned to
//!   `<state>/pf/vm-net.conf` and loaded with `pfctl -a <anchor> -f`. It is rebuilt from the receipts after each
//!   install and remove, and at each helperd start, which is how it survives a reboot (pf forgets an anchor's rules
//!   at boot; helperd is a LaunchDaemon that starts at boot). When no app asks, the anchor is flushed and BoldOS's pf
//!   enable token released. Verify: `<id>.vm_net`, `pfctl -a <anchor> -sr`.

use crate::appdirs::{data_dir, open_data, open_dir_in, plain, real_dirs, svc_ids};
use crate::{spotlight, store, tmutil, vault, Config, Ctx};
use bold_proto::json::{arr, b, obj, s, Value};
use bold_proto::package::{Manifest, SecretReq};
use bold_proto::verify::VerifyLine;
use bold_proto::vmnet::{self, GuestNet};
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// The dir under `${data}` that holds the delivered secrets.
pub const SECRETS_DIR: &str = "secrets";
/// The vault's own cap is 8 KiB; a file larger than this is not one BoldOS wrote.
const SECRET_MAX: u64 = 64 << 10;
const PF_TIMEOUT: Duration = Duration::from_secs(30);

/// One verify line of the module `apps`.
pub(crate) fn line(check: String, want: &str, got: &str, ok: bool, detail: &str) -> VerifyLine {
    VerifyLine::new("apps", check, want, got, ok, detail)
}

// ── backup exclusions ──────────────────────────────────────────────────────────────────────────

/// The Spotlight receipt id of an app's data dir.
pub fn spotlight_id(app: &str, dir: &str) -> String {
    format!("app-{app}-{dir}")
}

/// Exclude `${data}/<dir>` from Time Machine (required) and Spotlight (best effort). The receipt entry.
pub fn exclude(ctx: &Ctx, app: &str, dir: &str, txn: &str) -> Result<Value, String> {
    let cfg = &ctx.cfg;
    if cfg.tmutil.as_os_str().is_empty() {
        return Err("no tmutil is configured".to_string());
    }
    let path = data_dir(cfg, app).join(dir);
    if !real_dirs(cfg, &path)? {
        return Err(format!("{} does not exist", path.display()));
    }
    let o = tmutil::add_exclusion(cfg, None, &path);
    if !o.success() {
        // The attribute can be there all the same, and the caller undoes only what succeeded.
        let _ = tmutil::remove_exclusion(cfg, None, &path);
        return Err(format!(
            "tmutil addexclusion: {} {}",
            o.why(),
            o.stderr_tail()
        ));
    }
    match tmutil::is_excluded(cfg, None, &path) {
        Ok(true) => {}
        other => {
            let _ = tmutil::remove_exclusion(cfg, None, &path);
            return Err(match other {
                Err(e) => e,
                _ => "tmutil isexcluded does not show the exclusion".to_string(),
            });
        }
    }
    let spot = match spotlight::exclude_path(ctx, &spotlight_id(app, dir), &path, txn) {
        Ok(true) => "excluded".to_string(),
        Ok(false) => "excluded already, not by BoldOS".to_string(),
        Err(e) => format!("not excluded: {e}"),
    };
    Ok(obj(vec![
        ("dir", s(dir)),
        ("path", s(&path.to_string_lossy())),
        ("spotlight", s(&spot)),
    ]))
}

/// Take back what `exclude` did: the Time Machine exclusion (when the dir is still there) and the Spotlight entry
/// that has a BoldOS receipt.
pub fn include(ctx: &Ctx, app: &str, dir: &str) -> Result<(), String> {
    let cfg = &ctx.cfg;
    let path = data_dir(cfg, app).join(dir);
    let mut p = Vec::new();
    if !cfg.tmutil.as_os_str().is_empty() {
        match real_dirs(cfg, &path) {
            Ok(false) => {}
            Ok(true) => {
                let o = tmutil::remove_exclusion(cfg, None, &path);
                if !o.success() {
                    p.push(format!(
                        "tmutil removeexclusion {}: {} {}",
                        path.display(),
                        o.why(),
                        o.stderr_tail()
                    ));
                }
            }
            Err(e) => p.push(e),
        }
    }
    if let Err(e) = spotlight::include_path(ctx, &spotlight_id(app, dir)) {
        p.push(format!("spotlight {}: {e}", path.display()));
    }
    if p.is_empty() {
        Ok(())
    } else {
        Err(p.join("; "))
    }
}

fn backup_line(cfg: &Config, app: &str, entry: &Value) -> VerifyLine {
    let dir = entry.str_of("dir").unwrap_or_default();
    let check = format!("{app}.backup_exclude.{dir}");
    let spot = entry.str_of("spotlight").unwrap_or_default();
    let detail = format!("Time Machine; Spotlight: {spot}");
    if cfg.tmutil.as_os_str().is_empty() {
        return line(
            check,
            "excluded",
            "unknown",
            false,
            "no tmutil is configured",
        );
    }
    let path = data_dir(cfg, app).join(&dir);
    match real_dirs(cfg, &path) {
        Ok(true) => {}
        Ok(false) => return line(check, "excluded", "missing", false, &path.to_string_lossy()),
        Err(e) => return line(check, "excluded", "unsafe", false, &e),
    }
    match tmutil::is_excluded(cfg, None, &path) {
        Ok(true) => line(check, "excluded", "excluded", true, &detail),
        Ok(false) => line(check, "excluded", "included", false, &detail),
        Err(e) => line(check, "excluded", "unknown", false, &e),
    }
}

// ── secrets ────────────────────────────────────────────────────────────────────────────────────

/// The user an app's rows run as: whom its secrets, its data dirs and its session data's ACL entry are for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

/// `_boldsvc` for an app in the main tree, the receipt's pool user for one in the apps tree. Err when a moved app's
/// receipt names no pool user: never `_boldsvc` in its place, which would take the data from the app. In test mode the
/// uid and gid are this process's own.
pub fn row_user(cfg: &Config, app: &str) -> Result<RowUser, String> {
    let (uid, gid) = svc_ids(cfg)?;
    if crate::tree::Tree::of_app(cfg, app) != crate::tree::Tree::Apps {
        return Ok(RowUser {
            name: crate::appdirs::SVC_USER.to_string(),
            uid,
            gid,
        });
    }
    let u = crate::appfiles::receipt(cfg, app)
        .ok_or_else(|| format!("{app}: no receipt"))
        .and_then(|r| crate::pool::user_of(&r).map_err(|e| format!("{app}: {e}")))?
        .ok_or_else(|| format!("{app} runs as its pool user, but its receipt names none"))?;
    Ok(RowUser {
        name: u.name,
        uid: if cfg.test_mode { uid } else { u.uid },
        gid,
    })
}

/// The vault names of `reqs` that the vault does not hold.
pub fn missing(cfg: &Config, app: &str, reqs: &[SecretReq]) -> Vec<String> {
    reqs.iter()
        .map(|r| r.vault(app))
        .filter(|v| vault::value_of(&cfg.state, v).is_none())
        .collect()
}

fn fingerprint(cfg: &Config, value: &str) -> Result<String, String> {
    let k = vault::key(&cfg.state).map_err(|e| format!("the vault key: {e}"))?;
    Ok(vault::fingerprint(&k, value))
}

/// Write `value` to `${data}/secrets/<name>` (see the module comment). Returns its fingerprint. No error text holds the
/// value.
pub fn deliver(cfg: &Config, app: &str, name: &str, value: &str) -> Result<String, String> {
    let RowUser { uid, gid, .. } = row_user(cfg, app)?;
    let (u, g) = (
        Some(nix::unistd::Uid::from_raw(uid)),
        Some(nix::unistd::Gid::from_raw(gid)),
    );
    let at = |what: &str, e: &dyn std::fmt::Display| format!("{app} secret {name}: {what}: {e}");
    let data = open_data(cfg, app).map_err(|e| at("the data dir (a link is refused)", &e))?;
    match nix::sys::stat::mkdirat(&data, SECRETS_DIR, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(e) => return Err(at("mkdir secrets", &e)),
    }
    let dir = open_dir_in(&data, SECRETS_DIR)
        .map_err(|e| at("the secrets dir (a link is refused)", &e))?;
    nix::unistd::fchown(&dir, u, g).map_err(|e| at("chown the secrets dir", &e))?;
    nix::sys::stat::fchmod(&dir, Mode::from_bits_truncate(0o700))
        .map_err(|e| at("chmod the secrets dir", &e))?;
    let tmp = format!(".{name}.tmp-{}", std::process::id());
    let _ = nix::unistd::unlinkat(&dir, tmp.as_str(), nix::unistd::UnlinkatFlags::NoRemoveDir);
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW;
    let fd = nix::fcntl::openat(&dir, tmp.as_str(), flags, Mode::from_bits_truncate(0o600))
        .map_err(|e| at("create", &e))?;
    let mut f = File::from(fd);
    let written = (|| -> Result<(), String> {
        nix::unistd::fchown(&f, u, g).map_err(|e| at("chown", &e))?;
        nix::sys::stat::fchmod(&f, Mode::from_bits_truncate(0o600)).map_err(|e| at("chmod", &e))?;
        f.write_all(value.as_bytes()).map_err(|e| at("write", &e))?;
        f.sync_all().map_err(|e| at("sync", &e))?;
        nix::fcntl::renameat(
            &dir,
            tmp.as_str(),
            &dir,
            plain(name).map_err(|e| at("name", &e))?,
        )
        .map_err(|e| at("rename", &e))
    })();
    if let Err(e) = written {
        let _ = nix::unistd::unlinkat(&dir, tmp.as_str(), nix::unistd::UnlinkatFlags::NoRemoveDir);
        return Err(e);
    }
    // Best effort, as the vault's own: a backup copy would hold the value in plain text.
    // `real_dirs` first: root hands `tmutil` a path below dirs `_boldsvc` owns.
    let secrets = data_dir(cfg, app).join(SECRETS_DIR);
    if !cfg.tmutil.as_os_str().is_empty() && real_dirs(cfg, &secrets) == Ok(true) {
        let _ = tmutil::add_exclusion(cfg, None, &secrets);
    }
    fingerprint(cfg, value)
}

/// Remove `${data}/secrets/<name>`. Gone already is fine.
pub fn undeliver(cfg: &Config, app: &str, name: &str) -> Result<(), String> {
    let dir = match open_data(cfg, app).and_then(|d| open_dir_in(&d, SECRETS_DIR)) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{app} secret {name}: {e} (a link is refused)")),
    };
    let n = plain(name).map_err(|e| e.to_string())?;
    match nix::unistd::unlinkat(&dir, n, nix::unistd::UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(nix::errno::Errno::ENOENT) => Ok(()),
        Err(e) => Err(format!("{app} secret {name}: remove: {e}")),
    }
}

/// The delivered file, read from its checked descriptor: a regular file, one link, the service user's, mode 0600.
/// Ok(None): not there. Err: there, but not the file BoldOS wrote.
fn read_delivered(cfg: &Config, app: &str, name: &str) -> Result<Option<String>, String> {
    let uid = row_user(cfg, app)?.uid;
    let dir = match open_data(cfg, app).and_then(|d| open_dir_in(&d, SECRETS_DIR)) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("the secrets dir: {e} (a link is refused)")),
    };
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let fd = match nix::fcntl::openat(
        &dir,
        plain(name).map_err(|e| e.to_string())?,
        flags,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(e) => return Err(format!("open: {e} (a link is refused)")),
    };
    let f = File::from(fd);
    let m = f.metadata().map_err(|e| e.to_string())?;
    let mode = m.permissions().mode() & 0o7777;
    if !m.is_file() || m.nlink() != 1 || m.uid() != uid || mode != 0o600 || m.len() > SECRET_MAX {
        return Err(format!(
            "not the file BoldOS wrote: a regular file of uid {uid}, mode 600, one link (it is uid {}, mode {mode:o}, {} links)",
            m.uid(),
            m.nlink()
        ));
    }
    let mut text = String::new();
    f.take(SECRET_MAX)
        .read_to_string(&mut text)
        .map_err(|e| format!("read: {e}"))?;
    Ok(Some(text))
}

fn secret_line(cfg: &Config, app: &str, entry: &Value) -> VerifyLine {
    let name = entry.str_of("name").unwrap_or_default();
    let vault_name = entry.str_of("vault").unwrap_or_default();
    let check = format!("{app}.secret.{name}");
    let at = format!(
        "{}/{SECRETS_DIR}/{name} from the vault's {vault_name}",
        data_dir(cfg, app).display()
    );
    let Some(want) = vault::value_of(&cfg.state, &vault_name) else {
        return line(
            check,
            "match",
            "no_vault_secret",
            false,
            &format!("the vault has no {vault_name}: boldos secret add {vault_name}"),
        );
    };
    let got = match read_delivered(cfg, app, &name) {
        Ok(Some(t)) => t,
        Ok(None) => return line(check, "match", "missing", false, &at),
        Err(e) => return line(check, "match", "unsafe", false, &format!("{at}: {e}")),
    };
    match (fingerprint(cfg, &got), fingerprint(cfg, &want)) {
        (Ok(a), Ok(b)) if a == b => line(check, "match", "match", true, &format!("{at}, fp {a}")),
        (Ok(a), Ok(b)) => line(
            check,
            "match",
            "differ",
            false,
            &format!("{at}: the file is fp {a}, the vault fp {b}: boldos app start {app} delivers it again"),
        ),
        (Err(e), _) | (_, Err(e)) => line(check, "match", "unknown", false, &e),
    }
}

/// Write the vault's `vault_name` to `${data}/secrets/<name>` (`deliver`), read and written under the vault's lock.
/// None: the vault has no such secret.
pub fn deliver_vault(
    cfg: &Config,
    app: &str,
    name: &str,
    vault_name: &str,
) -> Option<Result<String, String>> {
    vault::with_value(&cfg.state, vault_name, |v| deliver(cfg, app, name, v))
}

/// Deliver every secret an installed app's receipt names, from the vault now (`app start`, and at an install or upgrade
/// once the receipt is there: a rotate before that did not know the app). Each problem, in words that hold no value.
pub fn deliver_from_receipt(cfg: &Config, app: &str, receipt: &Value) -> Vec<String> {
    let mut p = Vec::new();
    for e in list(receipt, "secrets") {
        let (Some(name), Some(v)) = (e.str_of("name"), e.str_of("vault")) else {
            continue;
        };
        match deliver_vault(cfg, app, &name, &v) {
            None => p.push(format!(
                "secret {name}: the vault has no {v}, so the last copy stays: boldos secret add {v}"
            )),
            Some(Err(e)) => p.push(e),
            Some(Ok(_)) => {}
        }
    }
    p
}

/// A vault secret was added or rotated: deliver the new value to every installed app that gets it. The vault write
/// stands: each failed delivery is logged and returned, for the answer.
pub fn vault_changed(ctx: &Ctx, vault_name: &str, value: &str) -> Vec<String> {
    let cfg = &ctx.cfg;
    let mut failed = Vec::new();
    for app in crate::appfiles::installed_ids(cfg) {
        let Some(r) = crate::appfiles::receipt(cfg, &app) else {
            continue;
        };
        for e in list(&r, "secrets") {
            if e.str_of("vault").as_deref() != Some(vault_name) {
                continue;
            }
            let name = e.str_of("name").unwrap_or_default();
            if let Err(err) = deliver(cfg, &app, &name, value) {
                bold_proto::logeln!("bold-helperd: {err}");
                failed.push(format!(
                    "stored, but not delivered: {err}. boldos app start {app} delivers it again"
                ));
            }
        }
    }
    failed
}

// ── the guest network ──────────────────────────────────────────────────────────────────────────

/// The anchor file BoldOS loads, root-owned.
pub fn anchor_path(cfg: &Config) -> PathBuf {
    cfg.state.join("pf").join("vm-net.conf")
}
fn token_path(cfg: &Config) -> PathBuf {
    cfg.state.join("pf").join("enable-token")
}

fn pfctl(cfg: &Config, args: &[&str]) -> bold_proto::exec::Outcome {
    let mut c = Command::new(&cfg.pfctl);
    c.args(args);
    crate::exec::run_as(c, None, Vec::<(&str, &str)>::new(), PF_TIMEOUT)
}

fn plist_key(cfg: &Config, key: &str) -> Option<String> {
    let mut c = Command::new(&cfg.plutil);
    c.args(["-extract", key, "raw", "-o", "-"])
        .arg(&cfg.vmnet_prefs);
    let o = crate::exec::run_as(c, None, Vec::<(&str, &str)>::new(), PF_TIMEOUT);
    o.success().then(|| o.stdout.trim().to_string())
}

/// vmnet's shared network: from its preferences when they name one, else the default.
pub fn guest_net(cfg: &Config) -> Result<GuestNet, String> {
    if cfg.vmnet_prefs.as_os_str().is_empty() || !cfg.vmnet_prefs.is_file() {
        return Ok(vmnet::DEFAULT_NET);
    }
    let a = plist_key(cfg, "Shared_Net_Address");
    let m = plist_key(cfg, "Shared_Net_Mask");
    vmnet::guest_net(a.as_deref(), m.as_deref())
}

fn list(v: &Value, k: &str) -> Vec<Value> {
    v.field(k)
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default()
}

fn host_ports(net: &Value) -> Vec<i64> {
    list(net, "host_ports")
        .iter()
        .filter_map(Value::as_i64)
        .collect()
}

/// The apps that ask for the guest network, from the receipts, plus `extra` (an install before its receipt).
fn askers(cfg: &Config, extra: Option<(&str, &[i64])>) -> Vec<(String, Vec<i64>)> {
    let mut out: Vec<(String, Vec<i64>)> = crate::appfiles::installed_ids(cfg)
        .into_iter()
        .filter_map(|id| {
            let net = crate::appfiles::receipt(cfg, &id)?.field("vm_net")?.clone();
            net.as_obj()?;
            Some((id, host_ports(&net)))
        })
        .collect();
    if let Some((id, ports)) = extra {
        out.retain(|(a, _)| a != id);
        out.push((id.to_string(), ports.to_vec()));
    }
    out
}

fn pf_enabled(cfg: &Config) -> Result<bool, String> {
    let o = pfctl(cfg, &["-s", "info"]);
    if !o.whole() {
        return Err(format!("pfctl -s info: {} {}", o.why(), o.stderr_tail()));
    }
    Ok(o.stdout
        .lines()
        .any(|l| l.trim_start().starts_with("Status: Enabled")))
}

/// Make the anchor match the apps that ask (see the module comment). The answer says what was done.
pub fn sync(cfg: &Config, extra: Option<(&str, &[i64])>) -> Result<String, String> {
    let apps = askers(cfg, extra);
    let file = anchor_path(cfg);
    if apps.is_empty() {
        if !file.exists() {
            return Ok("no app asks for a guest network".to_string());
        }
        if !cfg.pfctl.as_os_str().is_empty() {
            let o = pfctl(cfg, &["-a", vmnet::ANCHOR, "-F", "all"]);
            if !o.success() {
                return Err(format!(
                    "pfctl -a {} -F all: {} {}",
                    vmnet::ANCHOR,
                    o.why(),
                    o.stderr_tail()
                ));
            }
            if let Ok(t) = std::fs::read_to_string(token_path(cfg)) {
                let _ = pfctl(cfg, &["-X", t.trim()]);
            }
        }
        let _ = std::fs::remove_file(token_path(cfg));
        std::fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        return Ok(format!("{} flushed: no app asks", vmnet::ANCHOR));
    }
    if cfg.pfctl.as_os_str().is_empty() {
        return Err("no pfctl is configured".to_string());
    }
    let text = vmnet::render(&guest_net(cfg)?, &apps);
    let dir = file.parent().unwrap_or(&file);
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| store::write_text(&file, &text, 0o644))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    if !pf_enabled(cfg)? {
        // `pfctl -E` counts a reference and prints its token; BoldOS keeps it to release it when no app asks.
        let o = pfctl(cfg, &["-E"]);
        if !o.success() {
            return Err(format!("pfctl -E: {} {}", o.why(), o.stderr_tail()));
        }
        let token = format!("{}\n{}", o.stdout, o.stderr)
            .lines()
            .find_map(|l| l.trim().strip_prefix("Token : ").map(str::to_string));
        if let Some(t) = token.filter(|t| t.bytes().all(|c| c.is_ascii_digit())) {
            let _ = store::write_text(&token_path(cfg), &format!("{t}\n"), 0o600);
        } else if o.cut() {
            bold_proto::logeln!(
                "bold-helperd: pf is on, but the token of pfctl -E was in the part of its output that did not come: \
                 BoldOS cannot give that reference back, so pf stays on until the next restart"
            );
        }
    }
    let f = file.to_string_lossy();
    let o = pfctl(cfg, &["-a", vmnet::ANCHOR, "-f", &f]);
    if !o.success() {
        return Err(format!(
            "pfctl -a {} -f: {} {}",
            vmnet::ANCHOR,
            o.why(),
            o.stderr_tail()
        ));
    }
    Ok(format!(
        "{} loaded for {} app(s)",
        vmnet::ANCHOR,
        apps.len()
    ))
}

/// At helperd's start (so at boot): load the anchor again when an app asks. Logged, never fatal.
pub fn reapply(cfg: &Config) {
    if askers(cfg, None).is_empty() && !anchor_path(cfg).exists() {
        return;
    }
    if let Err(e) = sync(cfg, None) {
        bold_proto::logeln!("bold-helperd: the guest network anchor is not loaded: {e}");
    }
}

fn vm_net_line(cfg: &Config, app: &str, net: &Value) -> VerifyLine {
    let check = format!("{app}.vm_net");
    if cfg.pfctl.as_os_str().is_empty() {
        return line(check, "loaded", "unknown", false, "no pfctl is configured");
    }
    let gn = match guest_net(cfg) {
        Ok(n) => n,
        Err(e) => return line(check, "loaded", "unknown", false, &e),
    };
    match pf_enabled(cfg) {
        Ok(true) => {}
        Ok(false) => {
            return line(
                check,
                "loaded",
                "pf_disabled",
                false,
                "pf is off, so no rule applies",
            )
        }
        Err(e) => return line(check, "loaded", "unknown", false, &e),
    }
    let o = pfctl(cfg, &["-a", vmnet::ANCHOR, "-sr"]);
    if !o.whole() {
        return line(
            check,
            "loaded",
            "unknown",
            false,
            &format!("pfctl -sr: {} {}", o.why(), o.stderr_tail()),
        );
    }
    let detail = format!("{} on {}", vmnet::ANCHOR, gn.net());
    match vmnet::loaded_ok(&o.stdout, &gn, &host_ports(net)) {
        Ok(()) => line(check, "loaded", "loaded", true, &detail),
        Err(e) => line(check, "loaded", "missing", false, &format!("{detail}: {e}")),
    }
}

// ── the receipt and the lines ──────────────────────────────────────────────────────────────────

/// The receipt fields of the needs (`backup_exclude`, `secrets`, `vm_net`), from what the install did.
pub fn receipt_fields(
    app: &str,
    m: &Manifest,
    excluded: &[Value],
    fps: &[String],
) -> Vec<(&'static str, Value)> {
    let secrets = m
        .needs
        .secrets
        .iter()
        .zip(fps)
        .map(|(r, fp)| {
            obj(vec![
                ("name", s(&r.name)),
                ("vault", s(&r.vault(app))),
                ("fingerprint", s(fp)),
                ("why", s(&r.why)),
            ])
        })
        .collect();
    let vm_net = m.needs.vm_net.as_ref().map_or(Value::Null, |n| {
        obj(vec![
            ("isolate", b(true)),
            (
                "host_ports",
                arr(n.host_ports.iter().map(|p| store::ni(*p)).collect()),
            ),
            ("anchor", s(vmnet::ANCHOR)),
        ])
    });
    vec![
        ("backup_exclude", arr(excluded.to_vec())),
        ("secrets", arr(secrets)),
        ("vm_net", vm_net),
    ]
}

/// The verify lines of an installed package app's needs, from its receipt.
pub fn lines(cfg: &Config, app: &str, receipt: &Value) -> Vec<VerifyLine> {
    let mut out: Vec<VerifyLine> = list(receipt, "backup_exclude")
        .iter()
        .map(|e| backup_line(cfg, app, e))
        .collect();
    out.extend(
        list(receipt, "secrets")
            .iter()
            .map(|e| secret_line(cfg, app, e)),
    );
    if let Some(net) = receipt.field("vm_net").filter(|n| n.as_obj().is_some()) {
        out.push(vm_net_line(cfg, app, net));
    }
    out
}

/// At `app.remove`: take back the exclusions and the delivered secrets of the receipt. Each problem is a note.
pub fn take_back(ctx: &Ctx, app: &str, receipt: &Value) -> Vec<String> {
    let mut p = Vec::new();
    for e in list(receipt, "backup_exclude") {
        if let Err(err) = include(ctx, app, &e.str_of("dir").unwrap_or_default()) {
            p.push(err);
        }
    }
    for e in list(receipt, "secrets") {
        if let Err(err) = undeliver(&ctx.cfg, app, &e.str_of("name").unwrap_or_default()) {
            p.push(err);
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_apps_files_are_for_its_pool_user_and_never_fall_back() {
        let root = std::env::temp_dir().join(format!("bh-rowuser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut c = Config::under(&root, std::path::Path::new("/nonexistent"));
        c.test_mode = false;
        (c.svc_uid, c.svc_gid) = (Some(201), Some(202));
        std::fs::create_dir_all(c.state.join("receipts")).unwrap();
        let rc = |t: &str| std::fs::write(c.state.join("receipts/app-m.json"), t).unwrap();
        let who = || row_user(&c, "m").map(|u| (u.name, u.uid));
        rc(r#"{"user":{"name":"_boldapp2","uid":902}}"#);
        assert_eq!(who(), Ok(("_boldsvc".into(), 201)), "not moved yet");
        rc(r#"{"runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#);
        assert_eq!(who(), Ok(("_boldapp2".into(), 902)));
        for bad in [
            r#"{"runs_as":"pool"}"#,
            r#"{"runs_as":"pool","user":{"name":"_boldapp2","uid":0}}"#,
            r#"{"runs_as":"pool","user":{"name":"root","uid":902}}"#,
        ] {
            rc(bad);
            assert!(who().is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
