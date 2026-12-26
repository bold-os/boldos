//! The app user pool (`docs/parts/apps.md`, "The app's own user"): each installed app is given a hidden user of its
//! own, taken from a pool that BoldOS reuses, because macOS 27 refuses a user delete from a LaunchDaemon
//! (`docs/parts/pkg.md`, "Account deletes on macOS 27"): helperd can make a user, but never delete one.
//!
//! - **The users.** `_boldapp<n>`, hidden, no login (`UserShell /usr/bin/false`, password `*`), primary group
//!   `nogroup`, home `/var/empty`, a uid from the BoldOS block (`bold_proto::paths::ID_MIN..=ID_MAX`) that no account
//!   holds and no file in the swept dirs is owned by. Root makes one with `dscl` only when no free one is left: first
//!   its receipt (`receipts/user-<name>.json`, `"pool": true`, the uid) and its record in state `creating`, then each
//!   attribute with the `UniqueID` last, then a read-back of every attribute. An install that stops part way leaves
//!   `creating`, and the next `take` sets what is missing before it hands the user out; a user whose account was
//!   never made loses its receipt. Only the uninstall at the Mac's screen deletes them.
//! - **Taken or free.** An app receipt's `user` names the app's user. The pool record `receipts/pool-<name>.json`
//!   says `creating`, `taken` (with the app and the txn, and once a remove began, `freeing` with the app and what the
//!   remove keeps: `data`, `purge` or `apps`) or `free` (with what the sweep found). A user with no record and no app
//!   receipt is swept before it is handed out.
//! - **Fail closed.** A record or receipt that cannot be read or is not JSON is never "no record", and a pool record
//!   or an app receipt's user with no pool user's receipt (or another uid) is refused, not ignored: while one is bad,
//!   `take` takes and makes nothing, and `verify` has a red line for it. Every name and uid any user receipt, app
//!   receipt or pool record holds is kept from a new user.
//! - **Free means swept.** `free` checks the account first (its name and uid as the receipt says, in the block, alone
//!   on its uid, the recorded GeneratedUID): a mismatch leaves the record `taken` with a note, and nothing is signalled
//!   or deleted. It records the app and the disposition (the kept dir is derived from them every time, always under
//!   `<state>/data/apps`, never read from the record), stops the uid's processes, then sweeps what the uid owns in
//!   BoldOS's trees and the temp dirs (`Config::pool_sweep`): as the user itself, `find -x <dirs> -user <uid>
//!   -delete`, so a link reaches only what the user may delete anyway; then root walks each dir from an open
//!   descriptor, listing the descriptor (`fdopendir`), never a path or a link, and gives each file or dir still the
//!   user's (in a dir it cannot write, or in the kept data dir) to root with no ACL, checked on the open object before
//!   each change and read back after (`Walk::restrict`). A link, a fifo, a socket, a device or a file with more than
//!   one link that the uid owns fails the sweep. A dir root may not list fails the sweep when the uid owns it, and is
//!   skipped and counted when it does not (macOS keeps root out of some dirs in `/private/var/folders`). A walk that
//!   takes more than 300 s fails. Then the record says free. A failed sweep keeps the record `taken`, and the next
//!   `take` sweeps it again with the recorded disposition (with none recorded, everything under `<state>/data/apps` is
//!   kept) before it hands it out.
//! - **Never handed out:** a user an app receipt names, one whose sweep failed, and one whose account is missing, has
//!   another uid or GeneratedUID, shares its uid, or lacks an attribute (`accounts.rs` reports those).

use crate::accounts::{self, bad_receipt_line, line, read, recorded, Directory, Kind, WHY};
use crate::store::{self, ni};
use crate::{exec, Config};
use bold_proto::json::{obj, s, Value};
use bold_proto::paths::{ID_MAX, ID_MIN, POOL_PREFIX};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::VerifyLine;
use std::collections::BTreeSet;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The primary group of a pool user (as of the role users): gid -2, which owns nothing (`bold_proto::paths::POOL_GID`).
pub const NOGROUP: u32 = bold_proto::paths::POOL_GID;
/// A pool user's home: it has no files of its own there.
pub const HOME: &str = "/var/empty";
pub const SHELL: &str = "/usr/bin/false";
const FIND: &str = "/usr/bin/find";
const PKILL: &str = "/usr/bin/pkill";
const PGREP: &str = "/usr/bin/pgrep";
const SWEEP_TIMEOUT: Duration = Duration::from_secs(300);
/// The deepest the root walk goes; a deeper tree fails the sweep (it is not seen whole).
const WALK_DEPTH: usize = 256;

/// One pool user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub uid: u32,
}

impl User {
    /// The app receipt's `user` field.
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("name", s(&self.name)),
            ("uid", ni(i64::from(self.uid))),
        ])
    }
}

fn in_block(uid: u32) -> bool {
    (ID_MIN..=ID_MAX).contains(&uid)
}

/// The user an app receipt names: `Ok(None)` when it names none (an app installed before the pool, or one whose take
/// failed), Err when its `user` is there but is not a pool user's name and uid in the block.
pub fn user_of(receipt: &Value) -> Result<Option<User>, String> {
    let Some(u) = receipt.field("user") else {
        return Ok(None);
    };
    let name = u
        .str_of("name")
        .filter(|n| is_pool_name(n))
        .ok_or("its user is not a pool user's name")?;
    let uid = u
        .get("uid")
        .and_then(Value::as_i64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| in_block(*n))
        .ok_or("its user's uid is not in the BoldOS block")?;
    Ok(Some(User { name, uid }))
}

/// The user an app receipt names, if any (a bad `user` is none here; `Census` reports it).
pub fn of_app(receipt: &Value) -> Option<User> {
    user_of(receipt).ok().flatten()
}

/// `_boldapp<digits>`.
pub fn is_pool_name(n: &str) -> bool {
    n.strip_prefix(POOL_PREFIX)
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

fn receipts(cfg: &Config) -> PathBuf {
    cfg.state.join("receipts")
}
fn user_receipt(cfg: &Config, name: &str) -> PathBuf {
    receipts(cfg).join(format!("user-{name}.json"))
}
/// The pool record of one user: `receipts/pool-<name>.json`.
pub fn record_path(cfg: &Config, name: &str) -> PathBuf {
    receipts(cfg).join(format!("pool-{name}.json"))
}

/// One pool record: where its user is between an install's take and a remove's sweep.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Record {
    /// An install began to make the user.
    Creating,
    /// `taken`: `app` runs as it (None: the app was not known).
    Taken { app: Option<String> },
    /// `taken` with `freeing`: a remove began. The app it removed (None: a retry of an install that stopped) and what
    /// it keeps.
    Freeing { app: Option<String>, keep: Keep },
    /// Swept: the app it `served`.
    Free { served: Option<String> },
}

impl Record {
    /// The app the user serves or served: None for a user no app has held.
    fn served(&self) -> Option<&str> {
        match self {
            Record::Creating => None,
            Record::Taken { app } | Record::Freeing { app, .. } => app.as_deref(),
            Record::Free { served } => served.as_deref(),
        }
    }
    /// The record's `state`, `app` and `freeing`, as on disk.
    fn fields(&self) -> Vec<(&'static str, Value)> {
        let app = || ("app", s(self.served().unwrap_or_default()));
        match self {
            Record::Creating => vec![("state", s("creating"))],
            Record::Taken { .. } => vec![("state", s("taken")), app()],
            Record::Freeing { app: from, keep } => {
                let mut freeing = obj(vec![]);
                if let Some(a) = from {
                    freeing.set("app", s(a));
                }
                freeing.set("keep", s(keep.word()));
                vec![("state", s("taken")), app(), ("freeing", freeing)]
            }
            Record::Free { .. } => vec![("state", s("free")), app()],
        }
    }
}

/// A pool record of `name` and its uid, checked on its own (the census checks it against the user's receipt).
fn parse_record(r: &Value, name: &str) -> Result<(u32, Record), String> {
    let state = r.str_of("state");
    if !matches!(state.as_deref(), Some("creating" | "taken" | "free")) {
        return Err(format!(
            "its state is {state:?}, not creating, taken or free"
        ));
    }
    if r.str_of("kind").as_deref() != Some("pool") || r.str_of("id").as_deref() != Some(name) {
        return Err(format!("not the pool record of {name}"));
    }
    let uid = r
        .get("uid")
        .and_then(Value::as_i64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| in_block(*n))
        .ok_or("its uid is not in the BoldOS block")?;
    let app = r.str_of("app").filter(|a| !a.is_empty());
    let record = match (state.as_deref(), r.field("freeing")) {
        (Some("creating"), None) => Record::Creating,
        (Some("taken"), None) => Record::Taken { app },
        (Some("free"), None) => Record::Free { served: app },
        (Some("taken"), Some(f)) => {
            let keep = f
                .str_of("keep")
                .as_deref()
                .and_then(Keep::parse)
                .ok_or("its freeing keep is not data, purge or apps")?;
            // The app names the kept dir (`keep_dir`): `data` needs one, and any app named must be an app id.
            let from = f.str_of("app").filter(|a| !a.is_empty());
            let named_ok = match &from {
                None => keep != Keep::Data,
                Some(a) => bold_proto::ident::id_ok(a),
            };
            if !named_ok {
                return Err("its freeing names no app id".to_string());
            }
            if app.is_some() && app != from {
                return Err("its app and its freeing's app differ".to_string());
            }
            Record::Freeing { app: from, keep }
        }
        _ => return Err("it has freeing, and its state is not taken".to_string()),
    };
    Ok((uid, record))
}

/// Everything the pool decides from: the account receipts, the pool users among them, which app names which user,
/// each user's record, every name and uid any of the three receipt families holds (`names`, `uids`: never given to a
/// new user), and every file that could not be used. `bad_accounts` is reported by `accounts.rs`, `bad` here.
struct Census {
    accounts: Vec<accounts::Account>,
    bad_accounts: Vec<(String, String)>,
    members: Vec<User>,
    named: Vec<(String, String)>,
    records: Vec<(String, Record)>,
    names: BTreeSet<String>,
    uids: BTreeSet<u32>,
    bad: Vec<(String, String)>,
}

/// The `<prefix><stem>.json` files in the receipts dir: their stems, or Err when it cannot be listed (never "none").
fn receipt_stems(cfg: &Config, prefix: &str) -> Result<Vec<String>, String> {
    let rd = match std::fs::read_dir(receipts(cfg)) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot be listed: {e}")),
    };
    let mut out = Vec::new();
    for e in rd {
        let e = e.map_err(|e| format!("cannot be listed: {e}"))?;
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(stem) = n.strip_prefix(prefix).and_then(|x| x.strip_suffix(".json")) {
            out.push(stem.to_string());
        }
    }
    out.sort();
    Ok(out)
}

impl Census {
    fn read(cfg: &Config) -> Census {
        let (accounts, bad_accounts) = accounts::recorded(&cfg.state);
        let mut bad = Vec::new();
        let mut members = Vec::new();
        let mut names = BTreeSet::new();
        let mut uids = BTreeSet::new();
        for a in &accounts {
            names.insert(a.name.clone());
            if let (Kind::User, Some(i)) = (a.kind, a.id) {
                uids.insert(i);
            }
        }
        for a in accounts.iter().filter(|a| a.kind == Kind::User && a.pool) {
            match a.id.filter(|i| in_block(*i)) {
                Some(uid) if is_pool_name(&a.name) => members.push(User {
                    name: a.name.clone(),
                    uid,
                }),
                _ => bad.push((
                    format!("user-{}.json", a.name),
                    "a pool user's receipt without a pool name and a uid in the block".to_string(),
                )),
            }
        }
        members.sort_by_key(|u| u.uid);
        let member = |name: &str| members.iter().find(|u| u.name == name).map(|u| u.uid);
        // The app receipts: each one's user is reserved, and must be a pool user with that uid.
        let mut named = Vec::new();
        match receipt_stems(cfg, "app-") {
            Err(e) => bad.push(("receipts".to_string(), e)),
            Ok(ids) => {
                for id in ids {
                    let f = format!("app-{id}.json");
                    if !bold_proto::ident::id_ok(&id) {
                        bad.push((f, "its name is not an app id".to_string()));
                        continue;
                    }
                    match store::load_json(&crate::appfiles::receipt_path(cfg, &id)) {
                        Ok(None) => {}
                        Ok(Some(r)) => match user_of(&r) {
                            Ok(Some(u)) => {
                                names.insert(u.name.clone());
                                uids.insert(u.uid);
                                match member(&u.name) {
                                    Some(uid) if uid == u.uid => {}
                                    Some(uid) => bad.push((
                                        f,
                                        format!(
                                            "its user {} has uid {}, but the user's receipt says {uid}",
                                            u.name, u.uid
                                        ),
                                    )),
                                    None => bad.push((
                                        f,
                                        format!("its user {} has no pool user's receipt", u.name),
                                    )),
                                }
                                named.push((u.name, id));
                            }
                            Ok(None) => {}
                            Err(e) => bad.push((f, e)),
                        },
                        Err(e) => bad.push((f, e)),
                    }
                }
            }
        }
        // The pool records, every one on disk: one with no pool user's receipt (an orphan) is refused, not ignored.
        let mut records = Vec::new();
        match receipt_stems(cfg, "pool-") {
            Err(e) => bad.push(("receipts".to_string(), e)),
            Ok(stems) => {
                for name in stems {
                    let f = format!("pool-{name}.json");
                    if !is_pool_name(&name) {
                        bad.push((f, "its name is not a pool user's name".to_string()));
                        continue;
                    }
                    let rec = match store::load_json(&record_path(cfg, &name)) {
                        Ok(None) => continue,
                        Ok(Some(r)) => parse_record(&r, &name),
                        Err(e) => Err(e),
                    };
                    match rec {
                        Err(e) => bad.push((f, e)),
                        Ok((held, rec)) => {
                            names.insert(name.clone());
                            uids.insert(held);
                            match member(&name) {
                                Some(uid) if uid == held => records.push((name, rec)),
                                Some(uid) => bad.push((
                                    f,
                                    format!(
                                        "its uid is {held}, not {uid}, the uid of the user's receipt"
                                    ),
                                )),
                                None => bad.push((
                                    f,
                                    "a pool record with no pool user's receipt (an orphan)"
                                        .to_string(),
                                )),
                            }
                        }
                    }
                }
            }
        }
        bad.sort();
        bad.dedup();
        Census {
            accounts,
            bad_accounts,
            members,
            named,
            records,
            names,
            uids,
            bad,
        }
    }
    fn record(&self, name: &str) -> Option<&Record> {
        self.records.iter().find(|(n, _)| n == name).map(|(_, r)| r)
    }
    fn receipt_uid(&self, name: &str) -> Option<u32> {
        self.members.iter().find(|u| u.name == name).map(|u| u.uid)
    }
    fn guid(&self, name: &str) -> Option<&str> {
        self.accounts
            .iter()
            .find(|a| a.kind == Kind::User && a.name == name)
            .and_then(|a| a.guid.as_deref())
    }
    fn problems(&self) -> Vec<String> {
        self.bad_accounts
            .iter()
            .chain(&self.bad)
            .map(|(f, w)| format!("receipts/{f}: {w}"))
            .collect()
    }
}

/// Is the account as its receipt says (name, uid, GeneratedUID when recorded), in the block, and alone on its uid?
fn sound(dir: &Directory, u: &User, guid: Option<&str>) -> bool {
    in_block(u.uid)
        && dir.id_of(Kind::User, &u.name) == Some(u.uid)
        && dir.names_of(Kind::User, u.uid).len() == 1
        && guid.is_none_or(|g| {
            dir.guid_of(Kind::User, &u.name)
                .is_some_and(|l| l.eq_ignore_ascii_case(g))
        })
}

/// No other account holds the uid, and the name has no other uid: a user an install stopped making may be finished.
fn alone(dir: &Directory, u: &User) -> bool {
    in_block(u.uid)
        && dir.id_of(Kind::User, &u.name).is_none_or(|i| i == u.uid)
        && dir.names_of(Kind::User, u.uid).iter().all(|n| *n == u.name)
}

/// Write `u`'s record. `extra`: what its state adds for the reader of the file (`txn`, `note`, `swept`).
fn write_record(
    cfg: &Config,
    u: &User,
    record: &Record,
    extra: Option<(&str, Value)>,
) -> Result<(), String> {
    let mut r = obj(vec![
        ("v", ni(1)),
        ("kind", s("pool")),
        ("id", s(&u.name)),
        ("uid", ni(i64::from(u.uid))),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
    ]);
    for (k, v) in record.fields().into_iter().chain(extra) {
        r.set(k, v);
    }
    std::fs::create_dir_all(receipts(cfg)).map_err(|e| format!("receipts: {e}"))?;
    store::write_json(&record_path(cfg, &u.name), &r, 0o644)
        .map_err(|e| format!("{}: {e}", record_path(cfg, &u.name).display()))
}

// ---- the account's attributes ---------------------------------------------------------------------------------------

/// The attributes `make` sets, the `UniqueID` last: an account cut short before it has every other attribute has no
/// uid, so nothing can take it for a whole one.
fn steps(uid: u32) -> Vec<(&'static str, String)> {
    vec![
        ("UserShell", SHELL.to_string()),
        ("RealName", "BoldOS app user".to_string()),
        ("PrimaryGroupID", NOGROUP.to_string()),
        ("NFSHomeDirectory", HOME.to_string()),
        ("IsHidden", "1".to_string()),
        ("Password", "*".to_string()),
        ("UniqueID", uid.to_string()),
    ]
}

/// `dscl . -create /Users/<name> [key value]`. Test mode: the files of `accounts.rs`, plus `test-dscl-attrs` (`name
/// key value` lines) and `test-dscl-fail` (a key, or `create`: that step fails, as a refused dscl does). As macOS
/// does, it refuses to set a `UniqueID` or a home again.
fn dscl_create(cfg: &Config, name: &str, kv: Option<(&str, &str)>) -> Result<(), String> {
    let path = format!("/Users/{name}");
    let shown = kv.map_or_else(String::new, |(k, v)| format!(" {k} {v}"));
    if cfg.dscl.as_os_str().is_empty() {
        if !cfg.test_mode {
            return Err("no dscl is configured: an app user cannot be made".to_string());
        }
        let fail = std::fs::read_to_string(cfg.state.join("test-dscl-fail")).unwrap_or_default();
        if fail.trim() == kv.map_or("create", |(k, _)| k) {
            return Err(format!(
                "dscl . -create {path}{shown}: exit 40 (test-dscl-fail)"
            ));
        }
        let (k, v) = kv.unwrap_or(("RecordName", name));
        let set = attrs(cfg, name)?.is_some_and(|a| a.iter().any(|(key, _)| key == k));
        if set && ["UniqueID", "NFSHomeDirectory"].contains(&k) {
            return Err(format!(
                "dscl . -create {path}{shown}: eDSPermissionError, it is set already"
            ));
        }
        append_line(
            &cfg.state.join("test-dscl-attrs"),
            &format!("{name} {k} {v}"),
        )?;
        if k == "UniqueID" {
            append_line(&cfg.state.join("test-dscl-users"), &format!("{name} {v}"))?;
            append_line(
                &cfg.state.join("test-dscl-user-guids"),
                &format!("{name} TEST-GUID-{v}"),
            )?;
        }
        return Ok(());
    }
    let mut cmd = Command::new(&cfg.dscl);
    cmd.args([".", "-create", &path]);
    if let Some((k, v)) = kv {
        cmd.args([k, v]);
    }
    let o = exec::run_command(cmd, Duration::from_secs(30));
    if o.success() {
        Ok(())
    } else {
        Err(format!(
            "dscl . -create {path}{shown}: {} {}",
            o.why(),
            o.stderr_tail()
        ))
    }
}

/// A test file's line, once.
fn append_line(f: &Path, line: &str) -> Result<(), String> {
    let mut t = std::fs::read_to_string(f).unwrap_or_default();
    if t.lines().any(|l| l == line) {
        return Ok(());
    }
    t.push_str(line);
    t.push('\n');
    std::fs::write(f, t).map_err(|e| format!("{}: {e}", f.display()))
}

/// The account's attributes (`dscl . -read /Users/<name>`): None when there is no such record.
fn attrs(cfg: &Config, name: &str) -> Result<Option<Vec<(String, String)>>, String> {
    if cfg.dscl.as_os_str().is_empty() {
        if !cfg.test_mode {
            return Err("no dscl is configured".to_string());
        }
        let t = std::fs::read_to_string(cfg.state.join("test-dscl-attrs")).unwrap_or_default();
        let a: Vec<(String, String)> = t
            .lines()
            .filter_map(|l| {
                let mut w = l.splitn(3, ' ');
                (w.next()? == name).then_some(())?;
                Some((w.next()?.to_string(), w.next().unwrap_or("").to_string()))
            })
            .collect();
        return Ok((!a.is_empty()).then_some(a));
    }
    let mut cmd = Command::new(&cfg.dscl);
    cmd.args([".", "-read", &format!("/Users/{name}")]);
    let o = exec::run_command(cmd, Duration::from_secs(30));
    if o.spawn_error.is_some() || o.timed_out || o.cut() {
        return Err(format!("dscl . -read /Users/{name}: {}", o.why()));
    }
    if !o.success() {
        if o.stderr.contains("eDSRecordNotFound") || o.stderr.contains("-14136") {
            return Ok(None);
        }
        return Err(format!(
            "dscl . -read /Users/{name}: {} {}",
            o.why(),
            o.stderr_tail()
        ));
    }
    Ok(Some(dscl_attrs(&o.stdout)))
}

/// What `dscl . -read` prints: `Key: value` on one line, or `Key:` and the value on the next lines, indented. A key that
/// is not one of Apple's standard ones has its type before it: `dsAttrTypeNative:IsHidden: 1`.
fn dscl_attrs(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for l in text.lines() {
        if l.starts_with(' ') {
            if let Some(last) = out.last_mut() {
                if last.1.is_empty() {
                    last.1 = l.trim().to_string();
                }
            }
        } else if let Some((k, v)) = l
            .strip_prefix("dsAttrTypeNative:")
            .unwrap_or(l)
            .split_once(':')
        {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

/// The attributes that are not as `make` sets them (none: the account is whole).
fn wrong_attrs(a: &[(String, String)], uid: u32) -> Vec<String> {
    // The last value wins (a test file appends; dscl prints each key once).
    let get = |k: &str| {
        a.iter()
            .rev()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    };
    // dscl may print nogroup as -2.
    let gid_ok = get("PrimaryGroupID")
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|g| g.rem_euclid(1 << 32) == i64::from(NOGROUP));
    let mut wrong = Vec::new();
    if get("UniqueID") != Some(uid.to_string().as_str()) {
        wrong.push("UniqueID".to_string());
    }
    if !gid_ok {
        wrong.push("PrimaryGroupID".to_string());
    }
    for (k, want) in [
        ("NFSHomeDirectory", HOME),
        ("UserShell", SHELL),
        ("IsHidden", "1"),
        ("Password", "*"),
    ] {
        if get(k) != Some(want) {
            wrong.push(k.to_string());
        }
    }
    wrong
}

/// Every attribute that `u` does not have yet is set, the `UniqueID` last. One that is right is left alone: macOS lets a
/// daemon set a new account's `UniqueID` and home once, and refuses to set them again, also to the same value
/// (`eDSPermissionError`, macOS 27.3). Then every one is read back and the directory checked: the name holds the uid, alone, with the
/// recorded GeneratedUID when the receipt has one. An account that exists with another GeneratedUID than the recorded
/// one is never touched. The GeneratedUID goes into the user's receipt when it has none; a receipt that cannot take
/// it fails the finish.
fn finish(cfg: &Config, before: &Directory, u: &User, guid: Option<&str>) -> Result<(), String> {
    if let Some(g) = guid {
        match before.guid_of(Kind::User, &u.name) {
            Some(live) if live.eq_ignore_ascii_case(g) => {}
            live => {
                return Err(format!(
                    "{} has GeneratedUID {}, not {g}, the one its receipt recorded: it is not made again",
                    u.name,
                    live.unwrap_or("none")
                ))
            }
        }
    }
    let have = attrs(cfg, &u.name)?;
    if have.is_none() {
        dscl_create(cfg, &u.name, None)?;
    }
    let wrong = wrong_attrs(&have.unwrap_or_default(), u.uid);
    for (k, v) in steps(u.uid) {
        // `wrong_attrs` does not judge the full name.
        if k == "RealName" || wrong.iter().any(|w| w == k) {
            dscl_create(cfg, &u.name, Some((k, &v)))?;
        }
    }
    let a = attrs(cfg, &u.name)?
        .ok_or_else(|| format!("{} does not read back after dscl made it", u.name))?;
    let wrong = wrong_attrs(&a, u.uid);
    if !wrong.is_empty() {
        return Err(format!(
            "{} reads back without {} as BoldOS set it",
            u.name,
            wrong.join(", ")
        ));
    }
    let back = accounts::read(cfg)?;
    if !sound(&back, u, guid) {
        return Err(format!(
            "{} does not read back with uid {} alone (and its recorded GeneratedUID) after dscl made it",
            u.name, u.uid
        ));
    }
    let g = back
        .guid_of(Kind::User, &u.name)
        .filter(|g| !g.trim().is_empty())
        .ok_or_else(|| format!("{} reads back with no GeneratedUID", u.name))?;
    let f = user_receipt(cfg, &u.name);
    let mut r = match store::load_json(&f) {
        Ok(Some(r)) => r,
        Ok(None) => return Err(format!("{}: the user's receipt is gone", f.display())),
        Err(e) => return Err(format!("{}: {e}", f.display())),
    };
    if r.field("guid").is_none() {
        r.set("guid", s(g));
        store::write_json(&f, &r, 0o644).map_err(|e| format!("{}: {e}", f.display()))?;
    }
    Ok(())
}

/// Ready to hand out: the account is sound and has every attribute.
fn ready(cfg: &Config, dir: &Directory, u: &User, guid: Option<&str>) -> bool {
    sound(dir, u, guid)
        && matches!(attrs(cfg, &u.name), Ok(Some(a)) if wrong_attrs(&a, u.uid).is_empty())
}

/// May `app` run as `u`, the user its receipt names? The user has its pool receipt, serves no other app, and its account
/// is there as BoldOS made it: its name, its uid alone, the recorded GeneratedUID, each attribute. A uid with no account
/// still runs a process and takes a chown, so nothing after this would stop a move to it. Changes nothing. Err: why not.
pub fn usable(cfg: &Config, app: &str, u: &User) -> Result<(), String> {
    let c = Census::read(cfg);
    if c.receipt_uid(&u.name) != Some(u.uid) {
        return Err(format!(
            "its user {} ({}) has no pool user's receipt with that uid",
            u.name, u.uid
        ));
    }
    let other = c
        .named
        .iter()
        .find(|(n, a)| *n == u.name && a != app)
        .map(|(_, a)| a.as_str())
        .or_else(|| {
            c.record(&u.name)
                .and_then(Record::served)
                .filter(|a| *a != app)
        });
    if let Some(a) = other {
        return Err(format!("its user {} is the user of {a}", u.name));
    }
    let dir = accounts::read(cfg)?;
    let Some(uid) = dir.id_of(Kind::User, &u.name) else {
        return Err(format!(
            "its user {} ({}) has no account on this Mac",
            u.name, u.uid
        ));
    };
    if uid != u.uid {
        return Err(format!(
            "the account {} has uid {uid}, not {}",
            u.name, u.uid
        ));
    }
    if !sound(&dir, u, c.guid(&u.name)) {
        return Err(format!(
            "the account {} ({}) is not the one BoldOS made (another GeneratedUID), or another account has its uid",
            u.name, u.uid
        ));
    }
    let wrong = attrs(cfg, &u.name)?.map(|a| wrong_attrs(&a, u.uid));
    match wrong {
        Some(w) if w.is_empty() => Ok(()),
        Some(w) => Err(format!(
            "the account {} is without {} as BoldOS set it",
            u.name,
            w.join(", ")
        )),
        None => Err(format!("the account {} does not read back", u.name)),
    }
}

// ---- take and make --------------------------------------------------------------------------------------------------

/// The next free name and uid for a new pool user: the lowest `_boldapp<n>` that neither the directory nor any
/// receipt or record holds (`names`), and the lowest uid in the BoldOS block that no account, no receipt and no record
/// holds (`uids`) and that owns no file in the swept dirs (`owned`, from `owners`). Pure.
pub fn next_free(
    dir: &Directory,
    names: &BTreeSet<String>,
    uids: &BTreeSet<u32>,
    owned: &BTreeSet<u32>,
) -> Option<User> {
    let name = (1..=u32::from(u16::MAX))
        .map(|n| format!("{POOL_PREFIX}{n}"))
        .find(|n| dir.id_of(Kind::User, n).is_none() && !names.contains(n))?;
    let uid = (ID_MIN..=ID_MAX).find(|i| {
        dir.names_of(Kind::User, *i).is_empty() && !owned.contains(i) && !uids.contains(i)
    })?;
    Some(User { name, uid })
}

/// Make one pool user: its receipt and its `creating` record first, then the account (`finish`). A failure keeps both
/// when the account exists in part (the next `take` finishes it), and drops both when it was never made.
fn make(cfg: &Config, dir: &Directory, c: &Census) -> Result<User, String> {
    let owned = owners(cfg)?;
    let u = next_free(dir, &c.names, &c.uids, &owned)
        .ok_or_else(|| {
            format!(
                "no free uid from {ID_MIN} to {ID_MAX} for a new app user (a pool user stays with the app it served: \
                 {} users are held by apps)",
                c.records.len()
            )
        })?;
    let r = obj(vec![
        ("v", ni(1)),
        ("kind", s("user")),
        ("id", s(&u.name)),
        ("ts", s(&fmt_ts(now_ms()))),
        ("by", s("bold-helperd")),
        ("home", s(HOME)),
        ("pool", bold_proto::json::b(true)),
        ("uid", ni(i64::from(u.uid))),
        ("id_baseline", s("created")),
    ]);
    std::fs::create_dir_all(receipts(cfg)).map_err(|e| format!("receipts: {e}"))?;
    store::write_json(&user_receipt(cfg, &u.name), &r, 0o644)
        .map_err(|e| format!("the receipt of {}: {e}", u.name))?;
    write_record(cfg, &u, &Record::Creating, None)?;
    if let Err(e) = finish(cfg, dir, &u, None) {
        if matches!(attrs(cfg, &u.name), Ok(None)) {
            // Never made: the name and uid go back (no receipt, no record).
            let _ = std::fs::remove_file(record_path(cfg, &u.name));
            let _ = std::fs::remove_file(user_receipt(cfg, &u.name));
            return Err(format!(
                "{e}; {} was not made, and its receipt is dropped",
                u.name
            ));
        }
        return Err(format!(
            "{e}; {} stays `creating`, and the next app install finishes it",
            u.name
        ));
    }
    Ok(u)
}

/// Take a free pool user for `app` (making one when none is free) and record it taken. `Ok((user, made))`. **A user
/// stays with its app:** one that served another app is never handed out here, so what a uid can leave behind that
/// the sweep cannot prove gone (a crontab or `at` job, its launchd user domain, System V or POSIX IPC, files on another
/// volume or outside the swept dirs, a descriptor passed on) can reach only the app that made it. A user that served
/// `app` comes first, then one no app has held, then a new one. A user
/// that an install stopped making is finished first, and a finish that fails is the answer (no other user is made
/// for it: the same failure would leave one more half-made user each time). One with no record, or left taken by an
/// app no longer installed, is swept first (`free`) with the disposition its record holds. Err, and nothing taken,
/// while a receipt or record is bad.
pub fn take(cfg: &Config, app: &str, txn: &str) -> Result<(User, bool), String> {
    let c = Census::read(cfg);
    let problems = c.problems();
    if !problems.is_empty() {
        return Err(format!(
            "no app user is taken while a receipt cannot be used: {}",
            problems.join("; ")
        ));
    }
    let dir = accounts::read(cfg)?;
    let mut owned: Option<Result<BTreeSet<u32>, String>> = None;
    let mut pick: Option<User> = None;
    let served = |u: &User| c.record(&u.name).and_then(Record::served);
    // This app's own users first; another app's are left out. One a remove of another app left taken (its sweep
    // failed) is swept again here with the disposition its record holds, and stays that app's: one per take, so an
    // install never waits on many. The one tried longest ago comes first (each try writes the record's `ts` again), so
    // one that always fails does not keep the others waiting.
    let mut waiting: Vec<&User> = c.members.iter().collect();
    waiting.sort_by_cached_key(|u| {
        store::read_json(&record_path(cfg, &u.name)).and_then(|r| r.str_of("ts"))
    });
    for u in waiting {
        let Some(Record::Freeing {
            app: Some(from),
            keep,
        }) = c.record(&u.name)
        else {
            continue;
        };
        if from != app
            && !c.named.iter().any(|(n, _)| n == &u.name)
            && ready(cfg, &dir, u, c.guid(&u.name))
        {
            let _ = free(cfg, u, from, *keep);
            break;
        }
    }
    let mut members: Vec<&User> = c
        .members
        .iter()
        .filter(|u| served(u).is_none_or(|a| a == app))
        .collect();
    members.sort_by_key(|u| served(u).is_none());
    for u in members {
        if c.named.iter().any(|(n, _)| n == &u.name) {
            continue;
        }
        let rec = c.record(&u.name);
        let present = dir.id_of(Kind::User, &u.name).is_some();
        let guid = c.guid(&u.name);
        // Sweep a user left taken, keeping what `keep` says, then hand it out.
        let again = |from: &Option<String>, keep: Keep| {
            let from = from.as_deref().unwrap_or_default();
            ready(cfg, &dir, u, guid) && free(cfg, u, from, keep).is_ok()
        };
        let usable = match (rec, present) {
            // An install stopped while it made this user (no record: a receipt from before the creating state). A
            // recorded GeneratedUID means the account was made whole once: gone now, it is not made again.
            (Some(Record::Creating), _) | (None, false) => {
                let free_uid = present || {
                    let o = owned.get_or_insert_with(|| owners(cfg));
                    matches!(o, Ok(set) if !set.contains(&u.uid))
                };
                let guid_ok = guid.is_none_or(|g| {
                    dir.guid_of(Kind::User, &u.name)
                        .is_some_and(|l| l.eq_ignore_ascii_case(g))
                });
                if alone(&dir, u) && free_uid && guid_ok {
                    finish(cfg, &dir, u, guid).map_err(|e| {
                        format!(
                            "{e}; {} stays `creating`, and no other app user is made until it is finished",
                            u.name
                        )
                    })?;
                    true
                } else {
                    false
                }
            }
            // Left taken by a remove whose sweep failed or an install that stopped, or never recorded: sweep it now,
            // keeping what the remove kept (with no remove recorded, everything under `<state>/data/apps`).
            (Some(Record::Freeing { app: from, keep }), true) => again(from, *keep),
            (Some(Record::Taken { app: from }), true) => again(from, Keep::AllApps),
            (None, true) => again(&None, Keep::AllApps),
            (Some(Record::Free { .. }), true) => ready(cfg, &dir, u, guid),
            // Made, and gone now: verify says so; it is never made again under the same name.
            (Some(Record::Taken { .. } | Record::Freeing { .. } | Record::Free { .. }), false) => {
                false
            }
        };
        if usable {
            pick = Some(u.clone());
            break;
        }
    }
    let (u, made) = match pick {
        Some(u) => (u, false),
        None => (make(cfg, &dir, &c)?, true),
    };
    let taken = Record::Taken {
        app: Some(app.to_string()),
    };
    write_record(cfg, &u, &taken, Some(("txn", s(txn))))?;
    Ok((u, made))
}

// ---- stop, walk, sweep ----------------------------------------------------------------------------------------------

/// Stop every process of `uid` (real or effective): SIGTERM, up to 10 s, then SIGKILL, up to 5 s. Err when one is
/// left. Never in test mode (a test's uid is the runner's), and never a uid outside the block.
fn stop_uid(cfg: &Config, uid: u32) -> Result<(), String> {
    if cfg.test_mode {
        return Ok(());
    }
    if !in_block(uid) {
        return Err(format!(
            "uid {uid} is not in the BoldOS block: not signalled"
        ));
    }
    let any = || -> Result<bool, String> {
        for flag in ["-u", "-U"] {
            let mut cmd = Command::new(PGREP);
            cmd.args([flag, &uid.to_string()]);
            let o = exec::run_command(cmd, Duration::from_secs(10));
            match o.code {
                Some(0) => return Ok(true),
                Some(1) => {}
                _ => return Err(format!("pgrep {flag} {uid}: {}", o.why())),
            }
        }
        Ok(false)
    };
    for (sig, wait) in [("-TERM", 10), ("-KILL", 5)] {
        if !any()? {
            return Ok(());
        }
        for flag in ["-u", "-U"] {
            let mut cmd = Command::new(PKILL);
            cmd.args([sig, flag, &uid.to_string()]);
            let _ = exec::run_command(cmd, Duration::from_secs(10));
        }
        for _ in 0..wait * 4 {
            if !any()? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    if any()? {
        return Err(format!(
            "a process of uid {uid} is still running after SIGKILL"
        ));
    }
    Ok(())
}

/// What one root walk does with what it finds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Count what `uid` owns.
    Count,
    /// Give what `uid` owns to root (`restrict`).
    Reown,
    /// Note every uid in the block that owns something (`uid` is not used).
    Owners,
}

struct Walk<'a> {
    cfg: &'a Config,
    uid: u32,
    pass: Pass,
    found: usize,
    owners: BTreeSet<u32>,
    /// Dirs root may not list (macOS refuses root some dirs in `/private/var/folders`) that the uid does not own.
    skipped: usize,
    deadline: Instant,
}

fn same(a: &std::fs::Metadata, dev: u64, ino: u64) -> bool {
    a.dev() == dev && a.ino() == ino
}

/// Root was refused: the OS denies root this dir (a data vault), not a fault of the walk.
fn refused(e: nix::errno::Errno) -> bool {
    matches!(e, nix::errno::Errno::EACCES | nix::errno::Errno::EPERM)
}

impl Walk<'_> {
    /// One root dir: missing is nothing to do; a link, not a dir, or one root cannot open fails the walk.
    fn root(&mut self, root: &Path) -> Result<(), String> {
        use nix::fcntl::OFlag;
        use std::os::unix::fs::OpenOptionsExt;
        let f = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY).bits())
            .open(root)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                let why = match std::fs::symlink_metadata(root) {
                    Ok(m) if m.file_type().is_symlink() => "a link, not a dir".to_string(),
                    Ok(m) if !m.is_dir() => "not a dir".to_string(),
                    _ => format!("inaccessible: {e}"),
                };
                return Err(format!("{}: {why}", root.display()));
            }
        };
        let m = f
            .metadata()
            .map_err(|e| format!("{}: {e}", root.display()))?;
        self.note(m.uid());
        let mine = m.uid() == self.uid && self.pass != Pass::Owners;
        if mine {
            self.found += 1;
        }
        let shared = self.dir(&f, root, m.dev(), mine, 0)?;
        if mine && self.pass == Pass::Reown {
            self.restrict(&f, true, shared, root)?;
        }
        Ok(())
    }

    fn note(&mut self, uid: u32) {
        if self.pass == Pass::Owners && in_block(uid) {
            self.owners.insert(uid);
        }
    }

    fn in_time(&self, at: &Path) -> Result<(), String> {
        if Instant::now() > self.deadline {
            return Err(format!(
                "{}: the walk took more than {} s, so it did not see every dir",
                at.display(),
                SWEEP_TIMEOUT.as_secs()
            ));
        }
        Ok(())
    }

    /// A dir root cannot open or list: one the uid owns fails the walk (what it holds is not seen); another is
    /// skipped and counted (`docs/parts/apps.md`, "Free").
    fn unlistable(&mut self, mine: bool, at: &Path, e: nix::errno::Errno) -> Result<(), String> {
        if mine || !refused(e) {
            return Err(format!("{}: cannot be listed: {e}", at.display()));
        }
        self.skipped += 1;
        Ok(())
    }

    /// The entries of the open dir `d` (at `path`, shown only), depth first, on its device only (`find -x`). The
    /// names come from the open descriptor (`fdopendir` on a dup), and every look and change is made relative to
    /// `d`, never through a path or a link. `mine`: the uid owns `d`. Ok(true): `d` holds an entry the uid does not
    /// own (`restrict` then keeps the dir's group and other bits).
    fn dir(
        &mut self,
        d: &File,
        path: &Path,
        dev: u64,
        mine: bool,
        depth: usize,
    ) -> Result<bool, String> {
        use nix::fcntl::{AtFlags, OFlag};
        use nix::sys::stat::{Mode, SFlag};
        use std::os::unix::ffi::OsStringExt;
        if depth >= WALK_DEPTH {
            return Err(format!(
                "{}: deeper than {WALK_DEPTH} levels",
                path.display()
            ));
        }
        self.in_time(path)?;
        let dup: std::os::fd::OwnedFd = d
            .try_clone()
            .map_err(|e| format!("{}: dup: {e}", path.display()))?
            .into();
        let mut names: Vec<std::ffi::OsString> = Vec::new();
        {
            let mut listing = match nix::dir::Dir::from_fd(dup) {
                Ok(l) => l,
                Err(e) => {
                    self.unlistable(mine, path, e)?;
                    return Ok(true);
                }
            };
            for e in listing.iter() {
                let e = match e {
                    Ok(e) => e,
                    Err(e) => {
                        self.unlistable(mine, path, e)?;
                        return Ok(true);
                    }
                };
                let n = e.file_name().to_bytes();
                if n != b"." && n != b".." {
                    names.push(std::ffi::OsString::from_vec(n.to_vec()));
                }
            }
        }
        let mut shared = false;
        for name in names {
            self.in_time(path)?;
            let here = path.join(&name);
            let st =
                match nix::sys::stat::fstatat(d, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                    Ok(st) => st,
                    Err(nix::errno::Errno::ENOENT) => continue,
                    // macOS keeps root from even a look at some data vaults, so the owner is not known. In a dir where
                    // only its own owner can make entries (by its mode: an ACL is not looked at), and that is not the
                    // uid, the vault is not the uid's. But a
                    // user's own dir, `/private/var/folders/<xx>/<user's dir>`, is made for it in a dir of root.
                    Err(e) => {
                        let open = Mode::S_IWGRP | Mode::S_IWOTH;
                        let could_be_mine = mine
                            || is_user_temp(&here)
                            || d.metadata()
                                .map_or(true, |m| m.mode() & u32::from(open.bits()) != 0);
                        self.unlistable(could_be_mine, &here, e)?;
                        shared = true;
                        continue;
                    }
                };
            if st.st_uid != self.uid {
                shared = true;
            }
            if st.st_dev as u64 != dev {
                continue; // another volume (docs/parts/apps.md: other volumes are not swept)
            }
            let kind = SFlag::from_bits_truncate(st.st_mode & SFlag::S_IFMT.bits());
            let is_dir = kind == SFlag::S_IFDIR;
            self.note(st.st_uid);
            let entry_mine = st.st_uid == self.uid && self.pass != Pass::Owners;
            if entry_mine {
                self.found += 1;
            }
            let reown = entry_mine && self.pass == Pass::Reown;
            if !reown && !is_dir {
                continue;
            }
            if reown && !is_dir && kind != SFlag::S_IFREG {
                return Err(format!(
                    "{}: a link, fifo, socket or device of uid {}: left as it is",
                    here.display(),
                    self.uid
                ));
            }
            let flags = OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | if is_dir {
                    OFlag::O_DIRECTORY
                } else {
                    OFlag::O_NONBLOCK
                };
            let f = match nix::fcntl::openat(d, name.as_os_str(), flags, Mode::empty()) {
                Ok(fd) => File::from(fd),
                Err(nix::errno::Errno::ENOENT) => continue,
                Err(e) if is_dir => {
                    self.unlistable(entry_mine, &here, e)?;
                    continue;
                }
                Err(e) => return Err(format!("{}: open: {e}", here.display())),
            };
            let m = f
                .metadata()
                .map_err(|e| format!("{}: {e}", here.display()))?;
            if !same(&m, st.st_dev as u64, st.st_ino) {
                return Err(format!("{}: changed while it was read", here.display()));
            }
            // A dir's entries first, then the dir itself: `restrict` must know whether it holds others' entries.
            let holds_others = if is_dir {
                self.dir(&f, &here, dev, entry_mine, depth + 1)?
            } else {
                false
            };
            if reown {
                self.restrict(&f, is_dir, holds_others, &here)?;
            }
        }
        Ok(shared)
    }

    /// The open object goes to root with no ACL, checked on the open descriptor before each change, then read back.
    /// Most objects get `root:wheel` and mode `& 0700`. A dir that holds entries the uid does not own (a shared dir
    /// in `/private/tmp`) keeps its group and its group, other and sticky bits, and loses only setuid and setgid:
    /// mode `0700` there would lock the other users out of their own files. Its other bits are every user's, so the
    /// next holder of the uid gets nothing the others do not. Test mode (not root): only the mode.
    fn restrict(&mut self, f: &File, is_dir: bool, shared: bool, at: &Path) -> Result<(), String> {
        use nix::sys::stat::Mode;
        let shown = at.display();
        let mask = if shared && is_dir { 0o1777 } else { 0o700 };
        // The open object, now: the uid's (`owner`), of the kind the walk saw, and a file with one link.
        let check = |owner: u32| -> Result<std::fs::Metadata, String> {
            let m = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
            let kind_ok = if is_dir {
                m.is_dir()
            } else {
                m.is_file() && m.nlink() == 1
            };
            if m.uid() != owner || !kind_ok {
                return Err(format!(
                    "{shown}: changed before it was given to root (uid {}, {} links): left as it is",
                    m.uid(),
                    m.nlink()
                ));
            }
            Ok(m)
        };
        let m = check(self.uid)?;
        let plain = Mode::from_bits_truncate((m.mode() & mask) as _);
        nix::sys::stat::fchmod(f, plain).map_err(|e| format!("{shown}: chmod: {e}"))?;
        if !self.cfg.test_mode {
            check(self.uid)?;
            let dup = f.try_clone().map_err(|e| format!("{shown}: dup: {e}"))?;
            crate::appdirs::chmod_fd(self.cfg, dup, &["-N"])
                .map_err(|e| format!("{shown}: {e}"))?;
            check(self.uid)?;
            let group = (!(shared && is_dir)).then(|| nix::unistd::Gid::from_raw(0));
            nix::unistd::fchown(f, Some(nix::unistd::Uid::from_raw(0)), group)
                .map_err(|e| format!("{shown}: chown: {e}"))?;
            check(0)?;
            nix::sys::stat::fchmod(f, plain).map_err(|e| format!("{shown}: chmod: {e}"))?;
            no_acl(self.cfg, f, at)?;
        }
        let after = check(if self.cfg.test_mode { self.uid } else { 0 })?;
        let group_ok = self.cfg.test_mode || (shared && is_dir) || after.gid() == 0;
        if after.mode() & 0o7777 & !mask != 0 || !group_ok {
            return Err(format!(
                "{shown}: reads back as uid {} gid {} mode {:o}, not root's with mode {mask:o} or less",
                after.uid(),
                after.gid(),
                after.mode() & 0o7777
            ));
        }
        Ok(())
    }
}

/// The ACL read back after `chmod -N`: `ls -led` shows none. `ls` reads a path (on `/dev/fd/<n>` it shows the
/// descriptor's own node, never the file's ACL, as checked on the test Mac), so the path must name the open object
/// before and after it runs.
fn no_acl(cfg: &Config, f: &File, at: &Path) -> Result<(), String> {
    let shown = at.display();
    if cfg.ls.as_os_str().is_empty() {
        return Err(format!(
            "{shown}: no ls is configured: the ACL cannot be read back"
        ));
    }
    let m = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
    let names_it = || std::fs::symlink_metadata(at).is_ok_and(|p| same(&p, m.dev(), m.ino()));
    if !names_it() {
        return Err(format!(
            "{shown}: its path no longer names the open object: the ACL cannot be read back"
        ));
    }
    let mut cmd = Command::new(&cfg.ls);
    cmd.args(["-led", "--"])
        .arg(at)
        .env_clear()
        .env("PATH", crate::exec::PATH)
        .current_dir("/");
    let o = exec::run_command(cmd, Duration::from_secs(30));
    if !o.success() || o.cut() {
        return Err(format!("{shown}: ls -led: {} {}", o.why(), o.stderr_tail()));
    }
    if !names_it() {
        return Err(format!("{shown}: its path changed while its ACL was read"));
    }
    if has_acl(&o.stdout) {
        return Err(format!(
            "{shown}: still has an ACL after chmod -N: left as it is"
        ));
    }
    Ok(())
}

/// `ls -led` text shows an ACL: a `+` after the mode, or an entry line after the first. Pure.
fn has_acl(ls_text: &str) -> bool {
    let mut lines = ls_text.lines().filter(|l| !l.trim().is_empty());
    let first = lines.next().unwrap_or("");
    first
        .split_whitespace()
        .next()
        .is_none_or(|m| m.ends_with('+'))
        || lines.next().is_some()
}

fn walk<'a>(cfg: &'a Config, dirs: &[PathBuf], uid: u32, pass: Pass) -> Result<Walk<'a>, String> {
    let mut w = Walk {
        cfg,
        uid,
        pass,
        found: 0,
        owners: BTreeSet::new(),
        skipped: 0,
        deadline: Instant::now() + SWEEP_TIMEOUT,
    };
    for d in dirs {
        w.root(d)?;
    }
    Ok(w)
}

/// `/private/var/folders/<xx>/<dir>`: macOS makes it for a user, in a dir that root owns.
fn is_user_temp(p: &Path) -> bool {
    p.parent()
        .and_then(Path::parent)
        .is_some_and(|d| d == Path::new("/private/var/folders"))
}

/// Every uid in the block that owns a file or dir in the swept dirs: a new user never gets one. This is a whole walk:
/// a cheaper check (the candidate uid alone, stopped at its first file) walks the same tree when the uid is free,
/// which is the case that matters. It runs only when a take must make a user.
fn owners(cfg: &Config) -> Result<BTreeSet<u32>, String> {
    Ok(walk(cfg, &cfg.pool_sweep, u32::MAX, Pass::Owners)?.owners)
}

/// What a sweep found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub found: usize,
    pub deleted: usize,
    pub reowned: usize,
    /// Dirs root could not list and the uid does not own (the walk skipped them).
    pub skipped: usize,
}

impl Swept {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("found", ni(self.found as i64)),
            ("deleted", ni(self.deleted as i64)),
            ("reowned", ni(self.reowned as i64)),
            ("skipped", ni(self.skipped as i64)),
        ])
    }
}

/// Sweep what `uid` owns under `dirs`: delete it as the user (but under `keep`, a removed app's kept data), then give
/// what is left to root (`Walk::restrict`), then walk again: anything still the uid's fails the sweep. Each root walk
/// must see every dir whole, or the sweep fails. In test mode nothing is given to root (a test is not root): only the
/// modes change, and the count says what would be given.
pub fn sweep(
    cfg: &Config,
    uid: u32,
    dirs: &[PathBuf],
    keep: Option<&Path>,
) -> Result<Swept, String> {
    let first = walk(cfg, dirs, uid, Pass::Count)?;
    let (found, mut skipped) = (first.found, first.skipped);
    if found == 0 {
        return Ok(Swept {
            skipped,
            ..Swept::default()
        });
    }
    // As the user: it deletes only what it may delete; a link is deleted, never followed. It cannot read other users'
    // dirs, so find's exit 1 is expected here: the root walks below decide.
    let as_user = if cfg.test_mode {
        None
    } else {
        Some((uid, NOGROUP))
    };
    let real: Vec<&PathBuf> = dirs
        .iter()
        .filter(|d| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()))
        .collect();
    if !real.is_empty() {
        let mut cmd = Command::new(FIND);
        cmd.arg("-x").args(&real).args(["-user", &uid.to_string()]);
        if let Some(k) = keep {
            let k = k.to_string_lossy().into_owned();
            cmd.args(["!", "-path", &k, "!", "-path", &format!("{k}/*")]);
        }
        cmd.arg("-delete");
        let o = exec::run_as(
            cmd,
            as_user,
            std::iter::empty::<(&str, &str)>(),
            SWEEP_TIMEOUT,
        );
        if o.spawn_error.is_some() || o.timed_out {
            return Err(format!("find -delete as uid {uid}: {}", o.why()));
        }
    }
    let second = walk(cfg, dirs, uid, Pass::Count)?;
    let left = second.found;
    skipped = skipped.max(second.skipped);
    let mut out = Swept {
        found,
        deleted: found.saturating_sub(left),
        reowned: 0,
        skipped,
    };
    if left == 0 {
        return Ok(out);
    }
    let reown = walk(cfg, dirs, uid, Pass::Reown)?;
    out.reowned = reown.found;
    out.skipped = out.skipped.max(reown.skipped);
    if !cfg.test_mode {
        let last = walk(cfg, dirs, uid, Pass::Count)?;
        out.skipped = out.skipped.max(last.skipped);
        let still = last.found;
        if still > 0 {
            return Err(format!(
                "{still} paths are still owned by uid {uid} after the sweep"
            ));
        }
    }
    Ok(out)
}

/// What a remove keeps of the app's data, as the record holds it (`freeing.keep`). The kept dir is never read from
/// the record: it is derived from the state root and the app id every time (`keep_dir`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// The app's data dir (`<state>/data/apps/<app>`) is kept: what the user owns there goes to root.
    Data,
    /// A purge: nothing is kept.
    Purge,
    /// Everything under `<state>/data/apps`: a retry that does not know what the remove kept.
    AllApps,
}

impl Keep {
    fn word(self) -> &'static str {
        match self {
            Keep::Data => "data",
            Keep::Purge => "purge",
            Keep::AllApps => "apps",
        }
    }
    fn parse(w: &str) -> Option<Keep> {
        [Keep::Data, Keep::Purge, Keep::AllApps]
            .into_iter()
            .find(|k| k.word() == w)
    }
}

/// The dir `keep` keeps for `app`, under `<state>/data/apps` always: an app id that is not one is refused.
fn keep_dir(cfg: &Config, app: &str, keep: Keep) -> Result<Option<PathBuf>, String> {
    let apps = cfg.state.join("data").join("apps");
    match keep {
        Keep::Purge => Ok(None),
        Keep::AllApps => Ok(Some(apps)),
        Keep::Data if bold_proto::ident::id_ok(app) => Ok(Some(apps.join(app))),
        Keep::Data => Err(format!("{app:?} is not an app id: no kept data dir")),
    }
}

/// Check `u`, record the removal's disposition, stop its processes, sweep it, and record it free
/// (`receipts/pool-<name>.json`, `state: free`, with the sweep's counts). `keep`: what the remove of `app` keeps (its
/// files the user owns in a kept dir go to root, not to the bin). Err: the record stays `taken` (with a note when the
/// account is not the one the receipt names).
pub fn free(cfg: &Config, u: &User, app: &str, keep: Keep) -> Result<Swept, String> {
    let c = Census::read(cfg);
    let dir = accounts::read(cfg)?;
    if c.receipt_uid(&u.name) != Some(u.uid) || !sound(&dir, u, c.guid(&u.name)) {
        let why = format!(
            "{} is not the account its receipt names (uid {} in the block, alone, the recorded GeneratedUID): nothing \
             was signalled, swept or deleted, and it is not handed out",
            u.name, u.uid
        );
        // The record keeps the receipt's uid (an app receipt naming another uid must not make the record bad).
        if let Some(uid) = c.receipt_uid(&u.name) {
            let held = User {
                name: u.name.clone(),
                uid,
            };
            let taken = Record::Taken { app: named(app) };
            write_record(cfg, &held, &taken, Some(("note", s(&why))))?;
        }
        return Err(why);
    }
    release(cfg, u, app, keep)
}

/// The uid a sweep looks for: the user's, or in test mode the uid in `test-sweep-uid` (a test cannot make files of
/// another uid, so its own uid stands in for the pool user's). The move of an app (`appmove`) and its data use it too.
pub fn run_uid(cfg: &Config, u: &User) -> u32 {
    if !cfg.test_mode {
        return u.uid;
    }
    std::fs::read_to_string(cfg.state.join("test-sweep-uid"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(u.uid)
}

/// An app id as `free` is given it: "" is one that is not known.
fn named(app: &str) -> Option<String> {
    (!app.is_empty()).then(|| app.to_string())
}

/// `free` once the account is checked: the app and the disposition go into the record first (a retry reads them),
/// then the processes stop, then the sweep, then the record says free.
fn release(cfg: &Config, u: &User, app: &str, keep: Keep) -> Result<Swept, String> {
    let data = keep_dir(cfg, app, keep)?;
    let freeing = Record::Freeing {
        app: named(app),
        keep,
    };
    write_record(cfg, u, &freeing, None)?;
    stop_uid(cfg, u.uid)?;
    let mut dirs: Vec<PathBuf> = cfg.pool_sweep.clone();
    if let Some(d) = &data {
        if !dirs.iter().any(|x| d.starts_with(x)) {
            dirs.push(d.clone());
        }
    }
    let swept = sweep(cfg, run_uid(cfg, u), &dirs, data.as_deref())?;
    let free = Record::Free { served: named(app) };
    write_record(cfg, u, &free, Some(("swept", swept.to_json())))?;
    Ok(swept)
}

/// The pool users whose record says `creating`.
pub fn creating(cfg: &Config) -> Vec<String> {
    let c = Census::read(cfg);
    c.records
        .iter()
        .filter(|(_, r)| *r == Record::Creating)
        .map(|(n, _)| n.clone())
        .collect()
}

/// `boldos verify`: one red line per pool record or app receipt that cannot be used (while one is, no user is taken
/// or made). The account receipts' own red lines are `accounts.rs`'s.
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    Census::read(cfg)
        .bad
        .iter()
        .map(|(f, w)| accounts::bad_receipt_line(f, w))
        .collect()
}

/// `boldos verify`: one line per BoldOS account, one red line per account receipt that cannot be used, and the app
/// user pool's own lines (`verify_lines`). No receipts: no lines. A directory that cannot be read is one red
/// line.
pub fn account_lines(cfg: &Config) -> Vec<VerifyLine> {
    let (accounts, bad) = recorded(&cfg.state);
    let mut lines: Vec<VerifyLine> = bad.iter().map(|(f, w)| bad_receipt_line(f, w)).collect();
    if !accounts.is_empty() {
        match read(cfg) {
            Ok(dir) => {
                let creating = crate::pool::creating(cfg);
                for a in &accounts {
                    let mut l = line(a, &dir);
                    // A pool user an install stopped making (its account has no uid yet): not handed out, and the
                    // next install finishes it. Only "missing" is expected then; any other red line stays red.
                    if a.pool && l.got == "missing" && creating.iter().any(|n| n == &a.name) {
                        l.ok = true;
                        l.severity = bold_proto::verify::Severity::Low;
                        l.detail = format!(
                            "{}: an install stopped while it made this app user ({}); it is not handed out, and the \
                             next app install finishes it",
                            a.name, l.got
                        );
                    }
                    lines.push(l);
                }
            }
            Err(e) => lines.push(VerifyLine {
                module: "accounts".into(),
                check: "accounts.directory".into(),
                want: "read".into(),
                got: "unreadable".into(),
                ok: false,
                detail: format!(
                    "the local directory could not be read ({e}); BoldOS changed nothing"
                ),
                why: WHY.into(),
                ..Default::default()
            }),
        }
    }
    lines.extend(verify_lines(cfg));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn d(users: &[(&str, u32)]) -> Directory {
        Directory {
            users: users.iter().map(|(n, i)| (n.to_string(), *i)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_new_user_takes_the_lowest_name_and_uid_nobody_holds() {
        let dir = d(&[
            ("root", 0),
            ("_boldsvc", 900),
            ("_boldweb", 901),
            ("_boldapp1", 903),
        ]);
        // _boldapp1 is in the directory and _boldapp2 has a receipt (or an app receipt or a record names it); 902 is
        // free, 903 is held by the directory and 904 by a receipt.
        let names = BTreeSet::from(["_boldapp2".to_string()]);
        let uids = BTreeSet::from([904]);
        assert_eq!(
            next_free(&dir, &names, &uids, &BTreeSet::new()),
            Some(User {
                name: "_boldapp3".into(),
                uid: 902
            })
        );
        // A file in a swept dir owned by 902 (an account deleted before): 902 is not given out; 905 is.
        assert_eq!(
            next_free(&dir, &names, &uids, &BTreeSet::from([902])).map(|u| u.uid),
            Some(905)
        );
        let full: Vec<(String, u32)> = (ID_MIN..=ID_MAX).map(|i| (format!("u{i}"), i)).collect();
        let dir = Directory {
            users: full,
            ..Default::default()
        };
        assert_eq!(
            next_free(&dir, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new()),
            None,
            "no uid left in the block"
        );
    }

    #[test]
    fn only_a_pool_name_with_digits_is_a_pool_user() {
        assert!(is_pool_name("_boldapp1") && is_pool_name("_boldapp42"));
        for bad in [
            "_boldapp",
            "_boldappx",
            "_boldsvc",
            "boldapp1",
            "_boldapp1/x",
        ] {
            assert!(!is_pool_name(bad), "{bad}");
        }
        let r = bold_proto::json::parse(r#"{"user":{"name":"_boldsvc","uid":900}}"#).unwrap();
        assert_eq!(
            of_app(&r),
            None,
            "an app's user is a pool user, never a role user"
        );
        assert!(
            user_of(&r).is_err(),
            "and such a user field is bad, not none"
        );
        let r = bold_proto::json::parse(r#"{"user":{"name":"_boldapp1","uid":12}}"#).unwrap();
        assert!(user_of(&r).is_err(), "a uid outside the block");
        let r = bold_proto::json::parse(r#"{"user":null}"#).unwrap();
        assert_eq!(user_of(&r), Ok(None));
    }

    #[test]
    fn an_attribute_dscl_did_not_set_is_named() {
        let a = |kv: &[(&str, &str)]| -> Vec<(String, String)> {
            kv.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let whole = a(&[
            ("UniqueID", "903"),
            ("PrimaryGroupID", "-2"),
            ("NFSHomeDirectory", HOME),
            ("UserShell", SHELL),
            ("IsHidden", "1"),
            ("Password", "*"),
        ]);
        assert!(wrong_attrs(&whole, 903).is_empty());
        assert_eq!(wrong_attrs(&whole, 904), ["UniqueID"]);
        // A password set (or none at all): not a user nobody can log in as.
        let mut pw = whole.clone();
        pw.retain(|(k, _)| k != "Password");
        assert_eq!(wrong_attrs(&pw, 903), ["Password"]);
        pw.push(("Password".into(), "********".into()));
        assert_eq!(wrong_attrs(&pw, 903), ["Password"]);
        // Cut short after the uid (the order before 2026-12-20): no IsHidden, no home.
        let cut = a(&[
            ("UniqueID", "903"),
            ("UserShell", SHELL),
            ("PrimaryGroupID", "4294967294"),
        ]);
        assert_eq!(
            wrong_attrs(&cut, 903),
            ["NFSHomeDirectory", "IsHidden", "Password"]
        );
    }

    fn rig(name: &str) -> (PathBuf, Config, u32) {
        let root = std::env::temp_dir().join(format!("bh-pool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        let me = std::fs::metadata(&root).unwrap().uid();
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        std::fs::create_dir_all(cfg.state.join("receipts")).unwrap();
        cfg.test_mode = true;
        cfg.dscl = PathBuf::new();
        (root, cfg, me)
    }

    /// The sweep, as this test's own uid (a test is not root): what the uid owns under the dirs is deleted, a dir
    /// outside them is left alone, and what is kept loses every special bit and every group and other bit.
    #[test]
    fn a_sweep_deletes_what_the_uid_owns_under_the_dirs_only() {
        let (root, cfg, me) = rig("sweep");
        let inside = root.join("tmp");
        let outside = root.join("elsewhere");
        std::fs::create_dir_all(inside.join("a/b")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(inside.join("a/b/f"), "x").unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, inside.join("link")).unwrap();
        let got = sweep(&cfg, me, std::slice::from_ref(&inside), None).unwrap();
        // tmp itself, a, a/b, a/b/f and the link: 5 paths, all deleted.
        assert_eq!(got.found, 5, "{got:?}");
        assert_eq!(got.deleted, 5);
        assert!(!inside.exists());
        assert!(outside.join("keep").exists(), "a link is never followed");
        // A kept data dir inside: its files stay, with mode & 0700 (the sticky bit and the read bits go too).
        std::fs::create_dir_all(inside.join("data")).unwrap();
        std::fs::write(inside.join("data/kept"), "x").unwrap();
        std::fs::write(inside.join("loose"), "x").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        std::fs::set_permissions(inside.join("data"), std::fs::Permissions::from_mode(0o1777))
            .unwrap();
        std::fs::set_permissions(
            inside.join("data/kept"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let got = sweep(
            &cfg,
            me,
            std::slice::from_ref(&inside),
            Some(&inside.join("data")),
        )
        .unwrap();
        assert!(inside.join("data/kept").exists() && !inside.join("loose").exists());
        assert_eq!(
            got.reowned, 3,
            "tmp, data and data/kept are left for root: {got:?}"
        );
        assert_eq!(mode(&inside.join("data")), 0o700);
        assert_eq!(mode(&inside.join("data/kept")), 0o600);
        std::fs::remove_dir_all(&inside).unwrap();
        // Another uid owns nothing here: nothing is found.
        std::fs::create_dir_all(&inside).unwrap();
        assert_eq!(
            sweep(&cfg, me + 1, std::slice::from_ref(&inside), None).unwrap(),
            Swept::default()
        );
        // A missing dir is nothing to sweep; a link in place of a dir is refused.
        assert_eq!(
            sweep(&cfg, me, &[root.join("gone")], None).unwrap(),
            Swept::default()
        );
        std::os::unix::fs::symlink(&outside, root.join("swapped")).unwrap();
        let e = sweep(&cfg, me, &[root.join("swapped")], None).unwrap_err();
        assert!(e.contains("a link, not a dir"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The reown pass refuses what it cannot make sure of: a file with two links of the uid in a kept dir.
    #[test]
    fn a_hard_linked_file_of_the_uid_fails_the_sweep() {
        let (root, cfg, me) = rig("links");
        let tmp = root.join("tmp");
        std::fs::create_dir_all(tmp.join("data")).unwrap();
        std::fs::write(tmp.join("data/f"), "x").unwrap();
        std::fs::hard_link(tmp.join("data/f"), tmp.join("data/g")).unwrap();
        let e = sweep(
            &cfg,
            me,
            std::slice::from_ref(&tmp),
            Some(&tmp.join("data")),
        )
        .unwrap_err();
        assert!(e.contains("2 links"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Writes an account the way `make` leaves it in test mode, and its receipt.
    fn account(cfg: &Config, name: &str, uid: u32) {
        for (k, v) in steps(uid) {
            dscl_create(cfg, name, Some((k, &v))).unwrap();
        }
        std::fs::create_dir_all(receipts(cfg)).unwrap();
        std::fs::write(
            user_receipt(cfg, name),
            format!(r#"{{"v":1,"kind":"user","id":"{name}","pool":true,"uid":{uid},"id_baseline":"created"}}"#),
        )
        .unwrap();
    }

    fn state(cfg: &Config, name: &str) -> Option<String> {
        store::read_json(&record_path(cfg, name)).and_then(|r| r.str_of("state"))
    }

    /// A user stays with its app: freed by one app's remove, it goes to that app's next install, never to another
    /// app's. A user no app has held goes to any app, after the app's own.
    #[test]
    fn a_freed_user_goes_back_to_its_own_app_only() {
        let (root, mut cfg, _) = rig("affinity");
        cfg.pool_sweep = vec![];
        let (a, made) = take(&cfg, "alpha", "t1").unwrap();
        assert_eq!((a.name.as_str(), made), ("_boldapp1", true));
        free(&cfg, &a, "alpha", Keep::Purge).unwrap();
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("free"));
        // Another app: _boldapp1 served alpha, so beta gets a new user.
        let (b, made) = take(&cfg, "beta", "t2").unwrap();
        assert_eq!((b.name.as_str(), made), ("_boldapp2", true));
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("free"));
        // alpha again: its own user.
        let (a2, made) = take(&cfg, "alpha", "t3").unwrap();
        assert_eq!((a2.name.as_str(), made), ("_boldapp1", false));
        // A user no app has held (one that `make` left creating, finished now) goes to any app.
        account(&cfg, "_boldapp3", 903);
        let fresh = User {
            name: "_boldapp3".into(),
            uid: 903,
        };
        write_record(&cfg, &fresh, &Record::Free { served: None }, None).unwrap();
        let (g, made) = take(&cfg, "gamma", "t4").unwrap();
        assert_eq!((g.name.as_str(), made), ("_boldapp3", false));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The words of `dscl . -read` on macOS 27.3 for an account that `make` made.
    #[test]
    fn the_account_reads_back_as_dscl_prints_it() {
        let text = "dsAttrTypeNative:accountPolicyData:\n <?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n\
            dsAttrTypeNative:IsHidden: 1\nAppleMetaNodeLocation: /Local/Default\nNFSHomeDirectory: /var/empty\n\
            Password: *\nPrimaryGroupID: 4294967294\nRealName:\n BoldOS app user\nUniqueID: 902\nUserShell: /usr/bin/false\n";
        let a = dscl_attrs(text);
        assert_eq!(wrong_attrs(&a, 902), Vec::<String>::new());
        assert_eq!(wrong_attrs(&a, 903), ["UniqueID"]);
        assert!(a.contains(&("RealName".into(), "BoldOS app user".into())));
    }

    /// Failure injection: dscl refuses a step of the create. Refused at the first step, the account was never made:
    /// no receipt is left, and nothing leaks. Refused later, the user stays `creating`, is not handed out half made,
    /// and the next take finishes it with the same name and uid.
    #[test]
    fn a_dscl_failure_in_create_leaks_no_id_and_a_half_made_user_is_finished() {
        let (root, cfg, _) = rig("create");
        std::fs::write(cfg.state.join("test-dscl-fail"), "create").unwrap();
        let e = take(&cfg, "demo", "t1").unwrap_err();
        assert!(e.contains("was not made") && e.contains("dropped"), "{e}");
        assert!(
            !user_receipt(&cfg, "_boldapp1").exists() && !record_path(&cfg, "_boldapp1").exists()
        );
        // Refused at IsHidden: the shell and the group are set, the uid is not (it is set last).
        std::fs::write(cfg.state.join("test-dscl-fail"), "IsHidden").unwrap();
        let e = take(&cfg, "demo", "t2").unwrap_err();
        assert!(e.contains("stays `creating`"), "{e}");
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("creating"));
        assert!(
            std::fs::read_to_string(cfg.state.join("test-dscl-users"))
                .unwrap_or_default()
                .is_empty(),
            "no uid on a half-made account"
        );
        assert!(creating(&cfg).contains(&"_boldapp1".to_string()));
        // dscl still refuses: the take answers with that failure and makes no second half-made user.
        let e = take(&cfg, "demo", "t2b").unwrap_err();
        assert!(e.contains("no other app user is made"), "{e}");
        assert!(!user_receipt(&cfg, "_boldapp2").exists());
        // dscl works again: the next take finishes _boldapp1 (900), and makes no other user.
        std::fs::remove_file(cfg.state.join("test-dscl-fail")).unwrap();
        let (u, made) = take(&cfg, "demo", "t3").unwrap();
        assert_eq!((u.name.as_str(), u.uid, made), ("_boldapp1", 900, false));
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("taken"));
        let a = attrs(&cfg, "_boldapp1").unwrap().unwrap();
        assert!(wrong_attrs(&a, 900).is_empty(), "{a:?}");
        let g = store::read_json(&user_receipt(&cfg, "_boldapp1")).unwrap();
        assert_eq!(g.str_of("guid").as_deref(), Some("TEST-GUID-900"));
        // The account was whole, and only its record was not written: nothing is set a second time.
        write_record(&cfg, &u, &Record::Creating, None).unwrap();
        assert_eq!(take(&cfg, "demo", "t3b"), Ok((u, false)));
        // A `creating` user whose receipt recorded a GeneratedUID that the account no longer has (made again by
        // something else) is not finished or handed out: a new user is made.
        account(&cfg, "_boldapp3", 903);
        let f = user_receipt(&cfg, "_boldapp3");
        let r = std::fs::read_to_string(&f)
            .unwrap()
            .replace("}", r#","guid":"OTHER"}"#);
        std::fs::write(&f, r).unwrap();
        let held = User {
            name: "_boldapp3".into(),
            uid: 903,
        };
        write_record(&cfg, &held, &Record::Creating, None).unwrap();
        let (n, _) = take(&cfg, "demo2", "t4").unwrap();
        assert!(n.name != "_boldapp3", "{n:?}");
        assert_eq!(state(&cfg, "_boldapp3").as_deref(), Some("creating"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Failure injection: a sweep fails part way (a dir of the uid that the root walk cannot read); the record stays
    /// taken with the app and the disposition the remove gave (a purge); the retry, through `take`, reads them from
    /// the record and deletes the app's data too. A take that ignored the record would keep everything under
    /// `data/apps` (`Keep::AllApps`), and `db` would survive. The test's own uid stands in for the pool user's in
    /// the sweep (`test-sweep-uid`: a test cannot make files of another uid).
    #[test]
    fn a_failed_sweep_is_retried_through_take_with_the_disposition_it_recorded() {
        let (root, mut cfg, me) = rig("retry");
        account(&cfg, "_boldapp1", 900);
        std::fs::write(cfg.state.join("test-sweep-uid"), me.to_string()).unwrap();
        let data = cfg.state.join("data");
        let kept = data.join("apps/demo");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("db"), "x").unwrap();
        std::fs::write(data.join("loose"), "x").unwrap();
        let locked = data.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        cfg.pool_sweep = vec![data.clone()];
        let u = User {
            name: "_boldapp1".into(),
            uid: 900,
        };
        let e = free(&cfg, &u, "demo", Keep::Purge).unwrap_err();
        assert!(
            e.contains("locked") && e.contains("Permission denied"),
            "a dir of the uid that the walk cannot read fails the sweep: {e}"
        );
        assert!(
            kept.join("db").exists() && data.join("loose").exists(),
            "nothing was deleted"
        );
        let r = store::read_json(&record_path(&cfg, "_boldapp1")).unwrap();
        assert_eq!(r.str_of("state").as_deref(), Some("taken"));
        let rec = parse_record(&r, "_boldapp1").unwrap();
        let demo = |keep| Record::Freeing {
            app: Some("demo".into()),
            keep,
        };
        assert_eq!(rec, (900, demo(Keep::Purge)));
        // The retry, as an install of another app runs it: the sweep runs again, and the user stays demo's.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (got, made) = take(&cfg, "other", "t1").unwrap();
        assert_eq!(
            (got.name.as_str(), made),
            ("_boldapp2", true),
            "another app's user is never handed out"
        );
        assert!(
            !kept.join("db").exists(),
            "the purge the record holds deletes the app's data"
        );
        assert!(!data.join("loose").exists() && !locked.exists());
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("free"));
        // demo's next install gets its own user back.
        let (got, made) = take(&cfg, "demo", "t2").unwrap();
        assert_eq!((got.name.as_str(), made), ("_boldapp1", false));
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("taken"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two removes left their users taken, and the sweep of the first fails for good: each take tries the one that waited
    /// longest, so the second is freed too.
    #[test]
    fn a_user_whose_sweep_always_fails_does_not_block_the_retry_of_another() {
        let (root, mut cfg, me) = rig("rounds");
        account(&cfg, "_boldapp1", 900);
        account(&cfg, "_boldapp2", 901);
        std::fs::write(cfg.state.join("test-sweep-uid"), me.to_string()).unwrap();
        cfg.pool_sweep = vec![];
        // alpha's kept data holds a file with two links: its sweep is refused each time.
        let kept = cfg.state.join("data/apps/alpha");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("f"), "x").unwrap();
        std::fs::hard_link(kept.join("f"), kept.join("g")).unwrap();
        for (name, uid, app, keep) in [
            ("_boldapp1", 900, "alpha", Keep::Data),
            ("_boldapp2", 901, "beta", Keep::Purge),
        ] {
            let u = User {
                name: name.into(),
                uid,
            };
            let freeing = Record::Freeing {
                app: Some(app.into()),
                keep,
            };
            write_record(&cfg, &u, &freeing, None).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        take(&cfg, "gamma", "t1").unwrap();
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("taken"));
        assert_eq!(state(&cfg, "_boldapp2").as_deref(), Some("taken"));
        take(&cfg, "delta", "t2").unwrap();
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("taken"));
        assert_eq!(state(&cfg, "_boldapp2").as_deref(), Some("free"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A record's kept dir is never a path from the record: a bad app id or disposition makes the record bad, and a
    /// kept dir is always under `<state>/data/apps`.
    #[test]
    fn a_record_names_a_disposition_never_a_path() {
        let (root, cfg, _) = rig("keep");
        let rec = |freeing: &str| {
            bold_proto::json::parse(&format!(
                r#"{{"v":1,"kind":"pool","id":"_boldapp1","uid":900,"state":"taken","freeing":{freeing}}}"#
            ))
            .unwrap()
        };
        for bad in [
            r#"{"keep":"/"}"#,
            r#"{"keep":"/etc","app":"demo"}"#,
            r#"{"keep":"data","app":"../x"}"#,
            r#"{"keep":"data"}"#,
            r#"{"keep":null,"app":"demo"}"#,
        ] {
            assert!(parse_record(&rec(bad), "_boldapp1").is_err(), "{bad}");
        }
        let ok = parse_record(&rec(r#"{"keep":"data","app":"demo"}"#), "_boldapp1").unwrap();
        let demo = Record::Freeing {
            app: Some("demo".into()),
            keep: Keep::Data,
        };
        assert_eq!(ok, (900, demo));
        // What no writer writes is bad, not half read: `freeing` in another state, or for another app than the record's.
        for (state, app) in [("creating", "demo"), ("free", "demo"), ("taken", "other")] {
            let text = format!(
                r#"{{"v":1,"kind":"pool","id":"_boldapp1","uid":900,"state":"{state}","app":"{app}","freeing":{{"keep":"data","app":"demo"}}}}"#
            );
            let r = bold_proto::json::parse(&text).unwrap();
            assert!(parse_record(&r, "_boldapp1").is_err(), "{state} {app}");
        }
        let apps = cfg.state.join("data/apps");
        assert_eq!(
            keep_dir(&cfg, "demo", Keep::Data).unwrap(),
            Some(apps.join("demo"))
        );
        assert_eq!(keep_dir(&cfg, "", Keep::AllApps).unwrap(), Some(apps));
        assert_eq!(keep_dir(&cfg, "demo", Keep::Purge).unwrap(), None);
        assert!(keep_dir(&cfg, "../etc", Keep::Data).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dir root may not list (a data vault in `/private/var/folders`) that the uid does not own is skipped and
    /// counted; one the uid owns fails the walk.
    #[test]
    fn an_unlistable_dir_is_skipped_only_when_the_uid_does_not_own_it() {
        let (root, cfg, me) = rig("vault");
        let tmp = root.join("tmp");
        let vault = tmp.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Another uid: the vault (the test's) is not its own.
        let w = walk(&cfg, std::slice::from_ref(&tmp), me + 1, Pass::Count).unwrap();
        assert_eq!((w.found, w.skipped), (0, 1));
        let w = walk(&cfg, std::slice::from_ref(&tmp), 0, Pass::Owners).unwrap();
        assert_eq!(w.skipped, 1);
        // The uid's own: the walk fails.
        let e = walk(&cfg, std::slice::from_ref(&tmp), me, Pass::Count)
            .map(|w| w.found)
            .unwrap_err();
        assert!(e.contains("cannot be listed"), "{e}");
        std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An entry root may not even look at (`stat` is refused: seen in `/private/var/folders` on macOS 27.3) is skipped
    /// and counted only in a dir where the uid cannot have made it.
    #[test]
    fn an_entry_that_refuses_a_stat_is_skipped_only_in_a_dir_of_another_uid() {
        let (root, cfg, me) = rig("nostat");
        let tmp = root.join("tmp");
        let d = tmp.join("0");
        std::fs::create_dir_all(d.join("vault")).unwrap();
        let mode = |m| std::fs::set_permissions(&d, std::fs::Permissions::from_mode(m)).unwrap();
        // A dir that can be listed and not searched: each stat in it is EACCES.
        mode(0o444);
        let w = walk(&cfg, std::slice::from_ref(&tmp), me + 1, Pass::Count).unwrap();
        assert_eq!((w.found, w.skipped), (0, 1));
        let fails = |uid| walk(&cfg, std::slice::from_ref(&tmp), uid, Pass::Count).is_err();
        assert!(fails(me), "the uid's own dir");
        mode(0o446);
        assert!(fails(me + 1), "a dir that all may write");
        let of = |p: &str| is_user_temp(Path::new(p));
        assert!(of("/private/var/folders/zz/zyx000"));
        assert!(!of("/private/var/folders/zz") && !of("/private/var/folders/zz/zyx000/C"));
        mode(0o755);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dir of the uid that holds another uid's entries keeps its group, other and sticky bits (mode 0700 would lock
    /// the others out of their own files); one that holds only the uid's gets `& 0700`. The test cannot make another
    /// uid's file, so `restrict` is called with each answer of the walk.
    #[test]
    fn a_shared_dir_keeps_its_other_bits() {
        let (root, cfg, me) = rig("shared");
        let d = root.join("tmp/shared");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o3777)).unwrap();
        let mut w = walk(&cfg, &[], me, Pass::Reown).unwrap();
        let f = File::open(&d).unwrap();
        w.restrict(&f, true, true, &d).unwrap();
        let mode = || std::fs::metadata(&d).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(), 0o1777, "setgid goes, sticky and the rest stay");
        w.restrict(&f, true, false, &d).unwrap();
        assert_eq!(mode(), 0o700);
        // The open object is checked before the change: another uid's is refused.
        let mut other = walk(&cfg, &[], me + 1, Pass::Reown).unwrap();
        assert!(other
            .restrict(&f, true, false, &d)
            .unwrap_err()
            .contains("changed before"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_acl_in_ls_text_is_seen() {
        assert!(!has_acl(
            "drwx------  2 root  wheel  64 Dec 20 11:28 /private/tmp/x\n"
        ));
        assert!(has_acl(
            "drwx------+ 2 root  wheel  64 Dec 20 11:28 /private/tmp/x\n"
        ));
        assert!(has_acl(
            "-rw-------@ 1 root  wheel  2 Dec 20 11:28 f\n 0: group:everyone deny delete\n"
        ));
        assert!(has_acl(""), "no answer is not proof of no ACL");
    }

    /// Failure injection: a corrupt pool record is never "no record": take refuses, and verify has a red line.
    #[test]
    fn a_corrupt_pool_record_refuses_allocation_and_is_a_red_line() {
        let (root, mut cfg, _) = rig("corrupt");
        // An orphan record (no user receipt) is refused, not ignored.
        std::fs::write(
            record_path(&cfg, "_boldapp7"),
            r#"{"v":1,"kind":"pool","id":"_boldapp7","uid":907,"state":"free"}"#,
        )
        .unwrap();
        let e = take(&cfg, "demo", "t0").unwrap_err();
        assert!(
            e.contains("pool-_boldapp7.json") && e.contains("orphan"),
            "{e}"
        );
        std::fs::remove_file(record_path(&cfg, "_boldapp7")).unwrap();
        account(&cfg, "_boldapp1", 900);
        std::fs::write(
            record_path(&cfg, "_boldapp1"),
            r#"{"v":1,"kind":"pool","id":"_bold"#,
        )
        .unwrap();
        let e = take(&cfg, "demo", "t1").unwrap_err();
        assert!(
            e.contains("pool-_boldapp1.json") && e.contains("not JSON"),
            "{e}"
        );
        assert!(
            !user_receipt(&cfg, "_boldapp2").exists(),
            "and no new user is made"
        );
        let v = verify_lines(&cfg);
        assert!(
            v.iter()
                .any(|l| l.check == "receipt.pool-_boldapp1.json" && l.failed()),
            "{v:?}"
        );
        // A corrupt app receipt too: its user could be any of them.
        std::fs::remove_file(record_path(&cfg, "_boldapp1")).unwrap();
        std::fs::write(crate::appfiles::receipt_path(&cfg, "demo"), "{").unwrap();
        assert!(take(&cfg, "other", "t2")
            .unwrap_err()
            .contains("app-demo.json"));
        std::fs::remove_file(crate::appfiles::receipt_path(&cfg, "demo")).unwrap();
        // No record and no app: swept first, then handed out. A sweep that cannot run (a link in place of a swept
        // dir) keeps it: the record says a removal began, and nothing is handed out or made.
        let sweep_dirs = cfg.pool_sweep.clone();
        std::os::unix::fs::symlink("/", root.join("swapped")).unwrap();
        cfg.pool_sweep = vec![root.join("swapped")];
        assert!(take(&cfg, "demo", "t3")
            .unwrap_err()
            .contains("a link, not a dir"));
        let r = store::read_json(&record_path(&cfg, "_boldapp1")).unwrap();
        assert!(
            r.str_of("state").as_deref() == Some("taken") && r.field("freeing").is_some(),
            "{r:?}"
        );
        cfg.pool_sweep = sweep_dirs;
        let (u, made) = take(&cfg, "demo", "t3").unwrap();
        assert_eq!((u.name.as_str(), made), ("_boldapp1", false));
        assert_eq!(state(&cfg, "_boldapp1").as_deref(), Some("taken"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Failure injection: the account is not the one the receipt names (another uid, or a second account on its
    /// uid): free sweeps and signals nothing, and the record stays taken with a note.
    #[test]
    fn free_refuses_an_account_that_is_not_the_receipts() {
        let (root, cfg, _) = rig("identity");
        account(&cfg, "_boldapp1", 900);
        let u = User {
            name: "_boldapp1".into(),
            uid: 900,
        };
        // The app receipt says 901: not the receipt's uid.
        let wrong = User {
            name: u.name.clone(),
            uid: 901,
        };
        let e = free(&cfg, &wrong, "demo", Keep::Purge).unwrap_err();
        assert!(e.contains("not the account"), "{e}");
        // Another account takes 900 too (a macOS update).
        std::fs::write(
            cfg.state.join("test-dscl-users"),
            "_boldapp1 900\n_accessoryupdater 900\n",
        )
        .unwrap();
        let e = free(&cfg, &u, "demo", Keep::Purge).unwrap_err();
        assert!(e.contains("not the account"), "{e}");
        let r = store::read_json(&record_path(&cfg, "_boldapp1")).unwrap();
        assert_eq!(r.str_of("state").as_deref(), Some("taken"));
        assert!(r.str_of("note").unwrap().contains("nothing was signalled"));
        assert!(r.field("freeing").is_none(), "no removal began");
        // And take never hands it out: it makes a new user instead.
        let (n, made) = take(&cfg, "demo", "t1").unwrap();
        assert!(made && n.name == "_boldapp2" && n.uid == 901, "{n:?}");
        // The record the GeneratedUID check reads: a replaced account with the same name and uid is refused too.
        std::fs::write(
            cfg.state.join("test-dscl-users"),
            "_boldapp1 900\n_boldapp2 901\n",
        )
        .unwrap();
        let f = user_receipt(&cfg, "_boldapp1");
        let t = std::fs::read_to_string(&f)
            .unwrap()
            .replace("}", r#","guid":"OTHER"}"#);
        std::fs::write(&f, t).unwrap();
        assert!(free(&cfg, &u, "demo", Keep::Purge)
            .unwrap_err()
            .contains("GeneratedUID"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
