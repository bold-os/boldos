//! Third-party components (`docs/history/architecture-v0.1.md` section 9): a pinned download becomes
//! `<boldos_root>/components/<name>/<version>/` (root:wheel, nothing writable by group or others) with a
//! receipt `receipts/component-<name>.json`.
//!
//! The order is the security story. 1) `curl` runs as `_boldsvc` (never root) into the `_boldsvc` staging
//! dir. 2) As root, the download is opened once without following a link, relative to the checked staging dir
//! (`feedfetch::Staging`: removed the same way, never by path), its size is checked, and it is
//! copied into a root-only work dir while our own SHA-256 (`crypto.rs`) hashes the same bytes, so the file
//! that is checked is the file that is unpacked. 3) It is unpacked there (`tar` or `ditto`) after the names
//! are listed and checked, then the tree is walked: only files, dirs and relative links that stay inside;
//! no hard link, no device, no setuid or setgid bit. 4) `codesign --verify --strict` on `exe` and the Team ID
//! from `codesign -dv` must equal the pin. 5) Owner root:wheel, group/other write cleared, then one rename.
//! Any failure removes the work dir and names the check that failed; nothing half-installed stays.
//!
//! **A pkg** (`archive: "pkg"`, a package app's component, `bold_proto::package`) keeps the same order: the same
//! download, size and hash on the same bytes, the same root-only work dir. Then: a) `pkgutil --check-signature` must
//! pass and name the pinned Team ID in its "Developer ID Installer: ... (TEAMID)" line; b) `pkgutil --expand-full`
//! unpacks it into the work dir; c) the same tree walk; d) the one `Payload` dir that holds the app's manifest is
//! found (a flat pkg: `Payload/`; a product archive: `<name>.pkg/Payload/`), and the `identifier` of the
//! `PackageInfo` beside it must equal the catalogue's `pkg_id`; e) the same codesign and Team ID check on `exe`.
//! **The vendor's scripts never run.** BoldOS never calls `installer`, and `--expand-full` only unpacks: a
//! preinstall or postinstall in the pkg is a file in the work dir, never a process. The payload is placed under
//! `components/<name>/<version>/` like any component, and nothing goes where the pkg's own install location says.

use crate::exec::{self, Outcome};
use crate::feedfetch::{curl_svc, Staging};
use crate::store::{self, ni};
use crate::Config;
use bold_proto::catalog::Component;
use bold_proto::json::{obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component as PC, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
const TOOL_TIMEOUT: Duration = Duration::from_secs(600);

/// A failed install: the check that failed (`download`, `size`, `sha256`, `unpack`, `path`, `exe`,
/// `codesign`, `team_id`, `install`, `receipt`; for a pkg also `signature`, `payload`, `pkg_id`, and for a channel
/// component's pkg `version`) and why.
#[derive(Debug, PartialEq, Eq)]
pub struct Failed {
    pub check: &'static str,
    pub why: String,
}

fn failed<T>(check: &'static str, why: impl Into<String>) -> Result<T, Failed> {
    Err(Failed {
        check,
        why: why.into(),
    })
}

pub fn root(cfg: &Config) -> PathBuf {
    cfg.boldos_root.join("components")
}

pub fn dir_of(cfg: &Config, c: &Component) -> PathBuf {
    root(cfg).join(&c.name).join(&c.version)
}

pub fn receipt_path(cfg: &Config, name: &str) -> PathBuf {
    cfg.state
        .join("receipts")
        .join(format!("component-{name}.json"))
}

pub fn receipt(cfg: &Config, name: &str) -> Option<Value> {
    store::read_json(&receipt_path(cfg, name))
}

/// Is this exact pin installed (a receipt for the version and hash, and its dir)?
pub fn installed(cfg: &Config, c: &Component) -> bool {
    receipt(cfg, &c.name).is_some_and(|r| holds(cfg, c, &r))
}

/// Does `r` name this version and hash, with its version dir there (a real dir, not a link)?
fn holds(cfg: &Config, c: &Component, r: &Value) -> bool {
    r.str_of("version").as_deref() == Some(c.version.as_str())
        && r.str_of("sha256").as_deref() == Some(c.sha256.as_str())
        && fs::symlink_metadata(dir_of(cfg, c)).is_ok_and(|m| m.is_dir())
}

/// The most that the list of an archive's names may be.
const TAR_LIST_CAP: u64 = 64 << 20;

/// Run a tool with a fixed argv, a clean environment and a fixed `PATH` (as root).
pub fn tool(prog: &Path, args: &[&str]) -> Outcome {
    tool_with(prog, args, exec::Opts::default())
}

fn tool_with(prog: &Path, args: &[&str], opts: exec::Opts) -> Outcome {
    let mut cmd = Command::new(prog);
    cmd.args(args).env_clear().env("PATH", exec::PATH);
    exec::run_with(cmd, TOOL_TIMEOUT, opts)
}

/// `codesign -dv <exe>`: the `TeamIdentifier=` value (codesign prints it on stderr).
pub fn team_of(cfg: &Config, exe: &Path) -> Option<String> {
    let o = tool(&cfg.codesign, &["-dv", &exe.to_string_lossy()]);
    format!("{}\n{}", o.stderr, o.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("TeamIdentifier="))
        .map(|t| t.trim().to_string())
        .filter(|t| t != "not set")
}

/// The two signature checks on an unpacked or installed `exe`.
pub fn check_signature(cfg: &Config, exe: &Path, team: &str) -> Result<(), Failed> {
    let o = tool(
        &cfg.codesign,
        &["--verify", "--strict", &exe.to_string_lossy()],
    );
    if !o.success() {
        return failed(
            "codesign",
            format!(
                "codesign --verify --strict: {} {}",
                o.why(),
                o.stderr_tail()
            ),
        );
    }
    match team_of(cfg, exe) {
        Some(t) if t == team => Ok(()),
        Some(t) => failed(
            "team_id",
            format!("signed by Team ID {t}, the pin is {team}"),
        ),
        None => failed(
            "team_id",
            format!("no Team ID in the signature (the pin is {team})"),
        ),
    }
}

/// What a component's vault secret holds: `{"base":"https://host","token":"...","box":"..."}` (`box` is optional).
struct AuthSecret {
    base: String,
    token: String,
    /// As it stands: only the channel reads it (`auth_binding`), so it never changes a pin's download.
    box_id: Option<Value>,
}

/// The vault secret `secret`, read and checked (`box` is not checked here). The token is never in an error text.
fn auth_secret(cfg: &Config, secret: &str) -> Result<AuthSecret, Failed> {
    let next = format!("boldos secret add {secret}");
    let Some(raw) = crate::vault::value_of(&cfg.state, secret) else {
        return failed("auth", format!("the vault has no {secret}: {next}"));
    };
    let bad = |why: &str| {
        failed(
            "auth",
            format!("the vault's {secret} is not usable ({why}): boldos secret rotate {secret}"),
        )
    };
    let Ok(v) = bold_proto::json::parse(raw.trim()) else {
        return bad("not JSON");
    };
    let base = v.str_of("base").unwrap_or_default();
    let token = v.str_of("token").unwrap_or_default();
    let host = base
        .strip_prefix("https://")
        .map(|h| h.trim_end_matches('/'));
    let host_ok = host.is_some_and(|h| {
        !h.is_empty()
            && h.len() <= 253
            && h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    });
    if !host_ok || base.len() > 300 {
        return bad("base must be https://host with no path");
    }
    let token_ok = (16..=512).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b));
    if !token_ok {
        return bad("token has a bad form");
    }
    Ok(AuthSecret {
        base,
        token,
        box_id: v.get("box").cloned(),
    })
}

/// The URL and the curl config text of a private download (a component with `auth`, or its channel feed,
/// `crate::channel`): the URL is the secret's `base` plus the catalogue's `path`. The config holds the header, so the
/// token is never in an argv. The token is never in an error text.
pub(crate) fn auth_url(cfg: &Config, secret: &str, path: &str) -> Result<(String, String), Failed> {
    let a = auth_secret(cfg, secret)?;
    let url = format!("{}{path}", a.base.trim_end_matches('/'));
    Ok((
        url,
        format!("header = \"Authorization: Bearer {}\"\n", a.token),
    ))
}

/// What binds a channel feed to this box: the token of the vault secret `secret` (held in memory only, never in an
/// error text or a log) and the box id the secret names, if any (`feed::check_component_box`).
pub(crate) fn auth_binding(cfg: &Config, secret: &str) -> Result<(String, Option<String>), Failed> {
    let a = auth_secret(cfg, secret)?;
    // A `box` that is there but not a good id fails closed.
    let box_id = match a.box_id {
        None => None,
        Some(b) => match b.as_str().filter(|b| crate::feed::box_id_ok(b)) {
            Some(b) => Some(b.to_string()),
            None => {
                return failed(
                    "auth",
                    format!(
                        "the vault's {secret} is not usable for a channel (box must be 1 to 64 of a-z, 0-9 and -): \
                         boldos secret rotate {secret}"
                    ),
                )
            }
        },
    };
    Ok((a.token, box_id))
}

/// Step 1: `curl` as `_boldsvc` into the staging dir. Returns the name of the file it wrote there.
fn download(cfg: &Config, st: &Staging, c: &Component) -> Result<String, Failed> {
    let name = format!("{}-{}.download", c.name, c.version);
    let Some(secret) = &c.auth else {
        return download_with(cfg, st, c, &name, &c.url, None);
    };
    let (url, conf) = auth_url(cfg, secret, &c.url)?;
    let conf_name = format!("{}-{}.auth", c.name, c.version);
    let _ = st.remove(&conf_name);
    if let Err(e) = st.write_private(cfg, &conf_name, &conf) {
        let _ = st.remove(&conf_name);
        return failed("auth", format!("cannot write the curl config: {e}"));
    }
    let r = download_with(cfg, st, c, &name, &url, Some(&conf_name));
    let _ = st.remove(&conf_name);
    r
}

fn download_with(
    cfg: &Config,
    st: &Staging,
    c: &Component,
    name: &str,
    url: &str,
    conf: Option<&str>,
) -> Result<String, Failed> {
    let name = name.to_string();
    let file = cfg.staging.join(&name);
    let _ = st.remove(&name);
    let (size, out) = (c.size.to_string(), file.to_string_lossy());
    let conf = conf.map(|n| cfg.staging.join(n).to_string_lossy().into_owned());
    let mut args = vec!["--max-filesize", &size, "--output", &out];
    if let Some(conf) = &conf {
        args.extend(["--config", conf]);
    }
    args.push(url);
    let o = curl_svc(cfg, &args, DOWNLOAD_TIMEOUT);
    if !o.success() {
        let _ = st.remove(&name);
        return failed("download", format!("curl {}: {}", o.why(), o.stderr_tail()));
    }
    Ok(name)
}

/// Step 2: open the download once (no link, relative to the checked staging dir), check its size, and copy it into
/// `to` (0600) while hashing. The update pkg uses it too, so the bytes that are checked are the bytes installed.
pub fn copy_and_hash_pinned(
    st: &Staging,
    name: &str,
    to: &Path,
    size: u64,
    sha256: &str,
) -> Result<(), Failed> {
    let mut src = st
        .open_file(name)
        .or_else(|e| failed("download", format!("cannot open the download: {e}")))?;
    let meta = src
        .metadata()
        .or_else(|e| failed("download", e.to_string()))?;
    if !meta.is_file() {
        return failed("download", "the download is not a regular file");
    }
    // A second name for the file: `_boldsvc` could hard-link a root-only file into staging, and the size check below
    // would tell it that file's size (2026-12-14 review r2, finding 5). curl writes a new file with one link.
    if meta.nlink() != 1 {
        return failed(
            "download",
            format!("the download has {} links, not 1: refused", meta.nlink()),
        );
    }
    if meta.len() != size {
        return failed("size", format!("{} bytes, the pin is {}", meta.len(), size));
    }
    let mut dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .or_else(|e| failed("install", format!("cannot write the work copy: {e}")))?;
    let mut h = crate::crypto::Sha256::default();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .or_else(|e| failed("download", e.to_string()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > size {
            return failed("size", format!("more than {} bytes", size));
        }
        h.update(&buf[..n]);
        dst.write_all(&buf[..n])
            .or_else(|e| failed("install", e.to_string()))?;
    }
    if total != size {
        return failed("size", format!("{total} bytes, the pin is {}", size));
    }
    dst.sync_all()
        .or_else(|e| failed("install", e.to_string()))?;
    let got = crate::crypto::hex(&h.finish());
    if got != sha256 {
        return failed("sha256", format!("sha256 {got}, the pin is {}", sha256));
    }
    Ok(())
}

/// One archive member name: relative, no `..`. A leading `./` and a trailing `/` are fine.
fn name_ok(name: &str) -> bool {
    let n = name.strip_prefix("./").unwrap_or(name);
    let n = n.strip_suffix('/').unwrap_or(n);
    n.is_empty() || (!n.starts_with('/') && n.split('/').all(|seg| seg != ".."))
}

fn le16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn le32(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// The member names of a zip, from its central directory (std only; `tar -t` has no zip twin and a zip is
/// otherwise unpacked blind). Each name is checked against its local header too, so the name that is listed is
/// the name `ditto` meets. A zip64 archive, a multi-disk archive and anything malformed is an error.
pub fn zip_names(path: &Path) -> Result<Vec<String>, String> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let tail_len = len.min(22 + 65_535);
    f.seek(SeekFrom::Start(len - tail_len))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let e = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
        .ok_or("not a zip archive (no end-of-central-directory record)")?;
    let bad = || "malformed zip archive".to_string();
    let (disk, entries) = (
        le16(&tail, e + 4).ok_or_else(bad)?,
        le16(&tail, e + 10).ok_or_else(bad)?,
    );
    let (cd_len, cd_at) = (
        le32(&tail, e + 12).ok_or_else(bad)?,
        le32(&tail, e + 16).ok_or_else(bad)?,
    );
    if disk != 0 || entries == 0xFFFF || cd_len == 0xFFFF_FFFF || cd_at == 0xFFFF_FFFF {
        return Err("a multi-disk or zip64 archive is not supported".into());
    }
    if cd_at as u64 + cd_len as u64 > len || cd_len > 16 << 20 {
        return Err(bad());
    }
    f.seek(SeekFrom::Start(cd_at as u64))
        .map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; cd_len];
    f.read_exact(&mut cd).map_err(|e| e.to_string())?;
    let (mut names, mut at) = (Vec::new(), 0usize);
    for _ in 0..entries {
        if cd.get(at..at + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
            return Err(bad());
        }
        let (n, x, c) = (
            le16(&cd, at + 28).ok_or_else(bad)?,
            le16(&cd, at + 30).ok_or_else(bad)?,
            le16(&cd, at + 32).ok_or_else(bad)?,
        );
        let local = le32(&cd, at + 42).ok_or_else(bad)?;
        let name = cd.get(at + 46..at + 46 + n).ok_or_else(bad)?;
        // The local header says the name again: it must be the same bytes.
        f.seek(SeekFrom::Start(local as u64 + 26))
            .map_err(|e| e.to_string())?;
        let mut h = [0u8; 4];
        f.read_exact(&mut h).map_err(|_| bad())?;
        let ln = u16::from_le_bytes([h[0], h[1]]) as usize;
        let mut lname = vec![0u8; ln];
        f.read_exact(&mut lname).map_err(|_| bad())?;
        if lname != name {
            return Err(format!(
                "member name differs between the central directory and the local header: '{}'",
                String::from_utf8_lossy(name)
            ));
        }
        names.push(String::from_utf8_lossy(name).into_owned());
        at += 46 + n + x + c;
    }
    Ok(names)
}

/// Step 3: unpack `file` into `dest` (created here; for a pkg, by `pkgutil`, which wants a new dir).
fn unpack(cfg: &Config, c: &Component, file: &Path, dest: &Path) -> Result<(), Failed> {
    if c.archive == "pkg" {
        // `--expand-full` unpacks the pkg's archives and runs none of its scripts (never `installer`).
        let o = tool(
            &cfg.pkgutil,
            &[
                "--expand-full",
                &file.to_string_lossy(),
                &dest.to_string_lossy(),
            ],
        );
        if !o.success() {
            return failed(
                "unpack",
                format!("pkgutil --expand-full {} {}", o.why(), o.stderr_tail()),
            );
        }
        return Ok(());
    }
    DirBuilder::new()
        .mode(0o755)
        .create(dest)
        .or_else(|e| failed("unpack", e.to_string()))?;
    let (f, d) = (file.to_string_lossy(), dest.to_string_lossy());
    let o = match c.archive.as_str() {
        "tgz" => {
            // Every name is checked, so the list must be whole.
            let opts = exec::Opts {
                cap: TAR_LIST_CAP,
                ..exec::Opts::default()
            };
            let list = tool_with(&cfg.tar, &["-tzf", &f], opts);
            if !list.whole() {
                return failed(
                    "unpack",
                    format!("tar -t {}: {}", list.why(), list.stderr_tail()),
                );
            }
            if let Some(bad) = list.stdout.lines().find(|l| !name_ok(l)) {
                return failed("path", format!("archive member '{bad}' leaves the dir"));
            }
            tool(&cfg.tar, &["-xzf", &f, "-C", &d, "--no-same-owner"])
        }
        "zip" => {
            // The names are read and checked before `ditto` writes anything, as for a tgz. A backslash is a
            // separator to some unpackers, so a name with one is refused as well.
            let names = zip_names(file).or_else(|e| failed("unpack", e))?;
            if let Some(bad) = names
                .iter()
                .find(|n| !name_ok(n) || n.contains('\\') || n.contains('\0'))
            {
                return failed("path", format!("archive member '{bad}' leaves the dir"));
            }
            tool(&cfg.ditto, &["-x", "-k", &f, &d])
        }
        _ => {
            let exe = dest.join(&c.exe);
            if let Some(parent) = exe.parent() {
                fs::create_dir_all(parent).or_else(|e| failed("unpack", e.to_string()))?;
            }
            fs::copy(file, &exe).or_else(|e| failed("unpack", e.to_string()))?;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))
                .or_else(|e| failed("unpack", e.to_string()))?;
            return Ok(());
        }
    };
    if !o.success() {
        return failed("unpack", format!("{} {}", o.why(), o.stderr_tail()));
    }
    Ok(())
}

/// Step 3b: every entry under `top` is a dir, a regular file with one link, or a symlink whose target is
/// relative, has no `..`, and so stays inside. No device, fifo or socket; no setuid or setgid bit. Clears
/// group and other write on the way.
pub fn check_tree(top: &Path) -> Result<(), Failed> {
    fn walk(top: &Path, dir: &Path) -> Result<(), Failed> {
        let entries = fs::read_dir(dir).or_else(|e| failed("path", e.to_string()))?;
        for e in entries {
            let e = e.or_else(|e| failed("path", e.to_string()))?;
            let p = e.path();
            let rel = p.strip_prefix(top).unwrap_or(&p).display().to_string();
            let m = fs::symlink_metadata(&p).or_else(|e| failed("path", e.to_string()))?;
            let ft = m.file_type();
            if ft.is_symlink() {
                let t = fs::read_link(&p).or_else(|e| failed("path", e.to_string()))?;
                let inside = t.is_relative()
                    && t.components()
                        .all(|c| matches!(c, PC::Normal(_) | PC::CurDir));
                if !inside {
                    return failed(
                        "path",
                        format!("link {rel} -> {} leaves the dir", t.display()),
                    );
                }
                continue;
            }
            if m.mode() & 0o6000 != 0 {
                return failed("path", format!("{rel} has a setuid or setgid bit"));
            }
            if ft.is_dir() {
                walk(top, &p)?;
            } else if !ft.is_file() {
                return failed("path", format!("{rel} is not a file, dir or link"));
            } else if m.nlink() > 1 {
                return failed("path", format!("{rel} is a hard link"));
            }
            let mode = m.mode() & 0o7777;
            if mode & 0o022 != 0 {
                fs::set_permissions(&p, fs::Permissions::from_mode(mode & !0o022))
                    .or_else(|e| failed("path", e.to_string()))?;
            }
        }
        Ok(())
    }
    walk(top, top)
}

/// Step 5 (production): root:wheel on every entry, links included (`lchown` never follows).
fn chown_root(top: &Path) -> io::Result<()> {
    std::os::unix::fs::lchown(top, Some(0), Some(0))?;
    for e in fs::read_dir(top)? {
        let p = e?.path();
        if fs::symlink_metadata(&p)?.is_dir() {
            chown_root(&p)?;
        } else {
            std::os::unix::fs::lchown(&p, Some(0), Some(0))?;
        }
    }
    Ok(())
}

/// A pin in its version dir: the dir, whether this call made it, the payload and the component receipt.
#[derive(Debug)]
pub struct Placed {
    pub dir: PathBuf,
    pub fresh: bool,
    /// A pkg: the payload dir that holds the manifest, relative to `dir` (`Payload` or `<name>.pkg/Payload`).
    pub payload: Option<String>,
    /// The component receipt for this pin: `install` writes it, an upgrade writes it when it commits.
    pub receipt: Value,
}

/// A package app's check of the payload before it is placed: `(tree, payload)`, the dir that holds the expanded pkg
/// and the payload dir relative to it. It reads the manifest; an Err refuses the install.
pub type PayloadCheck<'a> = &'a mut dyn FnMut(&Path, &str) -> Result<(), Failed>;

/// What a package app asks of its pkg component: the pkg identifier, the manifest's path in the payload, and the
/// check of the payload that runs in the work dir, before anything is placed (and again on an installed pin).
pub struct PkgWant<'a> {
    pub pkg_id: &'a str,
    pub manifest: &'a str,
    pub check: PayloadCheck<'a>,
}

/// `fetch` against the component receipt, and write the receipt of a version placed now. A receipt that cannot be
/// written takes that version away again.
pub fn install(
    cfg: &Config,
    c: &Component,
    txn: &str,
    want: Option<PkgWant>,
) -> Result<Placed, Failed> {
    let got = fetch(cfg, c, txn, want, receipt(cfg, &c.name).as_ref())?;
    if got.fresh {
        let written = fs::create_dir_all(cfg.state.join("receipts"))
            .and_then(|()| store::write_json(&receipt_path(cfg, &c.name), &got.receipt, 0o644));
        if let Err(e) = written {
            let _ = fs::remove_dir_all(&got.dir);
            return failed("receipt", e.to_string());
        }
    }
    Ok(got)
}

/// Fetch and check the pin (download as `_boldsvc`, size, sha256, for a pkg the signature and Team ID before the
/// expand, the tree walk, the one payload, its pkg id and `want.check`, then codesign on `exe`), and place it at
/// `components/<name>/<version>/`. Any other version's dir is never touched (`apprecover::drop_unused` does that), and
/// no receipt is written. `have`: the
/// receipt an install, or an earlier staging of this pin (`app.upgrade` waiting for a person's approval), made. When
/// it names this pin and the dir is there, the dir is checked again (codesign, the payload's manifest) instead of
/// downloaded again. `want` is for a pkg component, which is fetched only for its package app.
pub fn fetch(
    cfg: &Config,
    c: &Component,
    txn: &str,
    want: Option<PkgWant>,
    have: Option<&Value>,
) -> Result<Placed, Failed> {
    let target = dir_of(cfg, c);
    let mut want = match (c.archive == "pkg", want) {
        (true, None) => {
            return failed(
                "pkg_id",
                "a pkg component is installed only for its package app",
            )
        }
        (false, Some(_)) => return failed("unpack", "the component is not a pkg"),
        (_, w) => w,
    };
    if let Some(r) = have.filter(|r| holds(cfg, c, r)) {
        check_signature(cfg, &target.join(&c.exe), &c.team_id)?;
        let payload = match want.as_mut() {
            None => None,
            Some(w) => {
                let got = r.str_of("pkg_id");
                if got.as_deref() != Some(w.pkg_id) {
                    return failed(
                        "pkg_id",
                        format!(
                            "the pkg in place is {}, the catalogue wants {}",
                            got.as_deref().unwrap_or("unknown"),
                            w.pkg_id
                        ),
                    );
                }
                let p = r.str_of("payload").filter(|p| {
                    bold_proto::ident::rel_ok(p) && target.join(p).join(w.manifest).is_file()
                });
                let Some(p) = p else {
                    return failed(
                        "payload",
                        format!("the pkg in place has no payload with {}", w.manifest),
                    );
                };
                (w.check)(&target, &p)?;
                Some(p)
            }
        };
        return Ok(Placed {
            dir: target,
            fresh: false,
            payload,
            receipt: r.clone(),
        });
    }
    clear_work_dirs(cfg);
    let st = Staging::open(cfg).or_else(|e| failed("download", format!("staging: {e}")))?;
    let file = download(cfg, &st, c)?;
    let work = root(cfg).join(format!(".staging-{}-{txn}", c.name));
    let made = DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(root(cfg))
        .and_then(|()| {
            let _ = fs::remove_dir_all(&work);
            DirBuilder::new().mode(0o700).create(&work)
        });
    let result = made
        .or_else(|e| failed("install", format!("cannot make the work dir: {e}")))
        .and_then(|()| place(cfg, c, (&st, &file), (&work, &target), txn, want.as_mut()));
    let _ = st.remove(&file);
    let _ = fs::remove_dir_all(&work);
    result.map(|(payload, receipt)| Placed {
        dir: target,
        fresh: true,
        payload,
        receipt,
    })
}

/// The work dirs of fetches that a crash cut off go before the next download. The caller holds the change lock, so no
/// other fetch runs.
fn clear_work_dirs(cfg: &Config) {
    for e in fs::read_dir(root(cfg)).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(".staging-") {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// Remove one version dir of a component, `components/<name>/<version>/`, and nothing else (`app.upgrade`: the
/// staged version on a rollback, the old version once the new one is green). Gone already is fine.
pub fn remove_version(cfg: &Config, name: &str, version: &str) -> io::Result<()> {
    if !bold_proto::ident::version_ok(version) || name.contains('/') || name.is_empty() {
        return Err(io::Error::other(format!(
            "{name}/{version} is not a component version"
        )));
    }
    let d = root(cfg).join(name).join(version);
    match fs::symlink_metadata(&d) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => fs::remove_dir_all(&d),
        Ok(_) => fs::remove_file(&d),
    }
}

/// `pkgutil --check-signature <pkg>`: it must pass and name the pinned Team ID (`pkg_team`).
pub fn check_pkg_signature(cfg: &Config, pkg: &Path, team: &str) -> Result<(), Failed> {
    if cfg.pkgutil.as_os_str().is_empty() {
        return failed("signature", "no pkgutil is configured");
    }
    let o = tool(&cfg.pkgutil, &["--check-signature", &pkg.to_string_lossy()]);
    if !o.success() {
        return failed(
            "signature",
            format!("pkgutil --check-signature {} {}", o.why(), o.stderr_tail()),
        );
    }
    match pkg_team(&format!("{}\n{}", o.stdout, o.stderr)) {
        Ok(t) if t == team => Ok(()),
        Ok(t) => failed(
            "team_id",
            format!("the pkg is signed by Team ID {t}, the pin is {team}"),
        ),
        Err(e) => failed("signature", e),
    }
}

/// `pkgutil --check-signature` text: Ok(the Team ID of the signing certificate), or why it is not acceptable.
pub fn pkg_team(text: &str) -> Result<String, String> {
    let status = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Status:"))
        .map(str::trim)
        .unwrap_or("");
    if !status.starts_with("signed by a developer certificate issued by Apple") {
        return Err(format!(
            "not signed with an Apple-issued Developer ID ({status:?})"
        ));
    }
    let cert = text
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("1. Developer ID Installer:"))
        .ok_or("no Developer ID Installer certificate")?;
    let team = cert
        .rsplit_once('(')
        .and_then(|(_, t)| t.strip_suffix(')'))
        .filter(|t| bold_proto::ident::team_ok(t))
        .ok_or("no Team ID in the certificate name")?;
    Ok(team.to_string())
}

/// The most a manifest or a `PackageInfo` read as root may hold.
pub const SMALL_MAX: u64 = 256 << 10;

/// Read a small text file as root: never through a link (`O_NOFOLLOW`), never blocking on a FIFO (`O_NONBLOCK`),
/// only a regular file, and at most `max` bytes (a larger file is refused, not cut).
pub fn read_small(p: &Path, max: u64) -> Result<String, String> {
    let flags = nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(p)
        .map_err(|e| format!("cannot open {} (a link is refused): {e}", p.display()))?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err(format!("{} is not a regular file", p.display()));
    }
    if m.len() > max {
        return Err(format!(
            "{} is {} bytes, more than {max}",
            p.display(),
            m.len()
        ));
    }
    let mut text = String::new();
    f.take(max + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read {}: {e}", p.display()))?;
    if text.len() as u64 > max {
        return Err(format!("{} is more than {max} bytes", p.display()));
    }
    Ok(text)
}

/// The one payload dir of an expanded pkg that holds `manifest`: `Payload` (a flat component pkg) or
/// `<name>.pkg/Payload` (a product archive). Each candidate must be a real dir (no link), and the manifest a regular
/// file. None or several is refused.
pub fn find_payload(tree: &Path, manifest: &str) -> Result<String, Failed> {
    let real_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let mut cands = vec!["Payload".to_string()];
    let mut subs: Vec<String> = fs::read_dir(tree)
        .or_else(|e| failed("payload", e.to_string()))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pkg") && real_dir(&tree.join(n)))
        .map(|n| format!("{n}/Payload"))
        .collect();
    subs.sort();
    cands.extend(subs);
    let found: Vec<String> = cands
        .into_iter()
        .filter(|c| {
            let d = tree.join(c);
            real_dir(&d) && fs::symlink_metadata(d.join(manifest)).is_ok_and(|m| m.is_file())
        })
        .collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => failed(
            "payload",
            format!("no Payload dir in the pkg holds {manifest}"),
        ),
        many => failed(
            "payload",
            format!(
                "{} Payload dirs hold {manifest} ({}): the pkg must have one",
                many.len(),
                many.join(", ")
            ),
        ),
    }
}

/// The `identifier` of the one `pkg-info` in the `PackageInfo` beside `payload` (relative to `tree`).
pub fn pkg_id_of(tree: &Path, payload: &str) -> Result<String, String> {
    pkg_info_attr(tree, payload, "identifier")
}

/// The value of attribute `name` in one XML start tag (`tag` is the text from `<` to `>`), or None.
pub(crate) fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    loop {
        let at = rest.find(name)?;
        let before = rest[..at].chars().next_back();
        let after = &rest[at + name.len()..];
        rest = after;
        if !before.is_some_and(char::is_whitespace) {
            continue;
        }
        let Some(after) = after.trim_start().strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        let q = after.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let v = &after[1..];
        return v.find(q).map(|end| &v[..end]);
    }
}

/// Every start tag `<{name} ...>` in `xml`, as the text inside the brackets.
pub(crate) fn tags<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name}");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        let tail = &rest[at + open.len()..];
        let end = tail.find('>').unwrap_or(tail.len());
        if tail.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
            out.push(&tail[..end]);
        }
        rest = &tail[end..];
    }
    out
}

/// One attribute of the one `pkg-info` in the `PackageInfo` beside `payload`.
fn pkg_info_attr(tree: &Path, payload: &str, name: &str) -> Result<String, String> {
    let dir = Path::new(payload).parent().unwrap_or(Path::new(""));
    let info = read_small(&tree.join(dir).join("PackageInfo"), SMALL_MAX)?;
    let t = tags(&info, "pkg-info");
    let [t] = t.as_slice() else {
        return Err("the PackageInfo does not hold exactly one pkg-info".into());
    };
    attr(t, name)
        .map(String::from)
        .ok_or_else(|| format!("the pkg-info has no {name}"))
}

/// A channel component's pkg must carry the pin's version in its `PackageInfo` (signed with the pkg by the Developer
/// ID Installer identity): the orderable forms must be equal, so `1.0.436` is `1.0-436`. A channel's pin comes from a
/// signed feed, and this keeps a feed from relabelling an older signed pkg as a newer version. A component with no
/// channel is not checked (its pin is in the signed release, as before).
fn check_pkg_version(c: &Component, tree: &Path, payload: &str) -> Result<(), Failed> {
    if c.channel.is_none() {
        return Ok(());
    }
    let got = pkg_info_attr(tree, payload, "version").or_else(|e| failed("version", e))?;
    let want = bold_proto::catalog::Order::parse(&c.version);
    match bold_proto::catalog::Order::parse(&got) {
        Some(g) if Some(&g) == want.as_ref() => Ok(()),
        _ => failed(
            "version",
            format!(
                "the pkg's PackageInfo says version {got}, the pin is {}",
                c.version
            ),
        ),
    }
}

/// Check the download in `work` and rename the checked tree to `target`. The payload and the receipt to be written.
fn place(
    cfg: &Config,
    c: &Component,
    (st, file): (&Staging, &str),
    (work, target): (&Path, &Path),
    txn: &str,
    want: Option<&mut PkgWant>,
) -> Result<(Option<String>, Value), Failed> {
    let copy = work.join("download");
    copy_and_hash_pinned(st, file, &copy, c.size, &c.sha256)?;
    if c.archive == "pkg" {
        // The signature before anything reads the pkg's contents.
        check_pkg_signature(cfg, &copy, &c.team_id)?;
    }
    let tree = work.join("tree");
    unpack(cfg, c, &copy, &tree)?;
    check_tree(&tree)?;
    let mut payload = None;
    let mut pkg_id = None;
    if let Some(w) = want {
        let p = find_payload(&tree, w.manifest)?;
        let id = pkg_id_of(&tree, &p).or_else(|e| failed("pkg_id", e))?;
        if id != w.pkg_id {
            return failed(
                "pkg_id",
                format!("the pkg is {id}, the catalogue wants {}", w.pkg_id),
            );
        }
        check_pkg_version(c, &tree, &p)?;
        // The manifest is read and checked here, in the work dir: a refused package places nothing.
        (w.check)(&tree, &p)?;
        payload = Some(p);
        pkg_id = Some(id);
    }
    let exe = tree.join(&c.exe);
    let m = fs::symlink_metadata(&exe)
        .or_else(|_| failed("exe", format!("{} is not in the archive", c.exe)))?;
    if !m.is_file() || m.mode() & 0o111 == 0 {
        return failed("exe", format!("{} is not an executable file", c.exe));
    }
    check_signature(cfg, &exe, &c.team_id)?;
    if !cfg.test_mode {
        chown_root(&tree).or_else(|e| failed("install", format!("chown root:wheel: {e}")))?;
    }
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755))
        .or_else(|e| failed("install", e.to_string()))?;
    let parent = target.parent().unwrap_or(target);
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)
        .or_else(|e| failed("install", e.to_string()))?;
    if target.exists() {
        // A dir with no matching receipt is a leftover: it is not trusted, so it goes.
        let _ = fs::remove_dir_all(target);
    }
    fs::rename(&tree, target).or_else(|e| failed("install", format!("rename into place: {e}")))?;
    let mut r = obj(vec![
        ("v", ni(1)),
        ("kind", s("component")),
        ("id", s(&c.name)),
        ("version", s(&c.version)),
        ("sha256", s(&c.sha256)),
        ("size", ni(c.size as i64)),
        ("team_id", s(&c.team_id)),
        ("path", s(&target.to_string_lossy())),
        ("exe", s(&c.exe)),
        ("url", s(&c.url)),
        ("txn", s(txn)),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
    ]);
    if let (Some(p), Some(id)) = (&payload, &pkg_id) {
        r.set("payload", s(p));
        r.set("pkg_id", s(id));
    }
    Ok((payload, r))
}

/// Does any process run from `dir`? `ps -axww -o comm=` gives each process's executable path.
pub fn in_use(cfg: &Config, dir: &Path) -> Result<bool, String> {
    let o = tool(&cfg.ps, &["-axww", "-o", "comm="]);
    if !o.whole() {
        return Err(format!("ps {}", o.why()));
    }
    Ok(o.stdout
        .lines()
        .any(|l| Path::new(l.trim()).starts_with(dir)))
}

/// Remove an installed component and its receipt.
pub fn remove(cfg: &Config, name: &str) -> io::Result<()> {
    let d = root(cfg).join(name);
    if d.exists() {
        fs::remove_dir_all(&d)?;
    }
    match fs::remove_file(receipt_path(cfg, name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pkg_signature_names_the_team_or_is_refused() {
        let good = "Package \"BoldOS-0.2.0.pkg\":\n   Status: signed by a developer certificate issued by Apple for distribution\n   Notarization: trusted by the Apple notary service\n   Certificate Chain:\n    1. Developer ID Installer: Some Person (ABCDE12345)\n       Expires: 2031\n    2. Developer ID Certification Authority\n    3. Apple Root CA\n";
        assert_eq!(pkg_team(good).unwrap(), "ABCDE12345");
        assert!(
            pkg_team(&good.replace("issued by Apple for distribution", "self-signed")).is_err()
        );
        assert!(
            pkg_team(&good.replace("Developer ID Installer", "Developer ID Application")).is_err()
        );
        assert!(pkg_team("Status: no signature\n").is_err());
    }

    #[test]
    fn member_names_and_trees_that_leave_are_refused() {
        for ok in ["ollama", "./ollama", "lib/", "a/b/c", "./"] {
            assert!(name_ok(ok), "{ok}");
        }
        for bad in ["/etc/passwd", "../x", "a/../../x", "./.."] {
            assert!(!name_ok(bad), "{bad}");
        }
        let top = std::env::temp_dir().join(format!("bhtree{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(top.join("lib")).unwrap();
        fs::write(top.join("lib/libx.1.dylib"), "x").unwrap();
        fs::set_permissions(
            top.join("lib/libx.1.dylib"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        std::os::unix::fs::symlink("libx.1.dylib", top.join("lib/libx.dylib")).unwrap();
        assert_eq!(check_tree(&top), Ok(()));
        let mode = fs::metadata(top.join("lib/libx.1.dylib")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o644, "group and other write are cleared");
        std::os::unix::fs::symlink("../../etc", top.join("lib/up")).unwrap();
        assert_eq!(check_tree(&top).unwrap_err().check, "path");
        fs::remove_file(top.join("lib/up")).unwrap();
        std::os::unix::fs::symlink("/etc", top.join("abs")).unwrap();
        assert!(check_tree(&top).unwrap_err().why.contains("abs -> /etc"));
        fs::remove_file(top.join("abs")).unwrap();
        fs::hard_link(top.join("lib/libx.1.dylib"), top.join("hard")).unwrap();
        assert!(check_tree(&top).unwrap_err().why.contains("hard link"));
        let _ = fs::remove_dir_all(&top);
    }
}
