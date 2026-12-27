//! A package app's session row (`bold_proto::package`, `needs.session: "aqua"`; `docs/parts/apps.md`, "The session
//! row"). Apple's Virtualization framework starts a macOS guest only for the user logged in at the console (measured on
//! m6, macOS 27.3, 2026-12-18: it refuses as `_boldsvc` and as root), so a package's VM row cannot run under bold-sup.
//! The one row with `managed: "session"` becomes the app's owner-session LaunchAgent instead, in the plist shape of the
//! catalogue's session agent (`appagent::render_plist`: the owner-uid guard, the root-owned stopped marker, Aqua only,
//! restarted only after a failure), with the row's `cwd` and its `stopGraceS` as launchd's `ExitTimeOut` (the time
//! between launchd's SIGTERM and its SIGKILL at a bootout). It is never a registry row, so the resource guard's
//! priority and memory shed do not reach it.
//!
//! **The session data.** Each dir of `needs.session_data`, `${data}/<dir>`, belongs to the owner (mode 0700) and not to
//! `_boldsvc`, because the session row runs as the owner. The app's other rows (bold-sup, `_boldsvc`) share it: helperd
//! adds one inherited ACL entry for `_boldsvc` (`ACE`: read, write, append, make files and dirs, no delete, no chown,
//! no writesecurity), so the mode bits stay owner-only and `ssh` (as the owner) still accepts a 0600 key the owner owns
//! there. root never resolves the path: it opens `${data}` from `<state>` down without following a link
//! (`appdirs::open_data`), makes the dir with `mkdirat`, opens it `O_NOFOLLOW | O_DIRECTORY`, sets the owner and mode
//! on the open dir (`fchown`, `fchmod`), and runs `chmod +a` on `/dev/fd/0` with that open dir as its stdin. Made at
//! install, made again at each `app start` (the owner, mode and ACL entry come back), and checked by verify
//! (`<id>.session_data.<dir>`: owner, mode, and the entry in `ls -led`).
//!
//! `${data}` itself stays `_boldsvc`'s (0750, group `_boldctl`, inherited from `data/apps`): the owner is in `_boldctl`,
//! so the owner's session can reach `${data}/<dir>`.

use crate::appagent::{self, AgentRun};
use crate::appdirs::{self, chmod_fd, open_data, open_dir_in, real_dirs, SVC_USER, TOOL_TIMEOUT};
use crate::pkgneeds::line;
use crate::{appfiles, store, Config, Ctx};
use bold_proto::envelope::Envelope;
use bold_proto::json::{arr, b, obj, s, Value};
use bold_proto::verify::{Severity, VerifyLine};
use bold_proto::{ident, ExitCode};
use nix::sys::stat::Mode;
use std::fs::File;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The rights `_boldsvc` gets on a session data dir, inherited by every file and dir made in it later.
pub const ACE_PERMS: [&str; 14] = [
    "list",
    "add_file",
    "search",
    "add_subdirectory",
    "read",
    "write",
    "append",
    "readattr",
    "writeattr",
    "readextattr",
    "writeextattr",
    "readsecurity",
    "file_inherit",
    "directory_inherit",
];
/// How `ls -led` prints the entry on a directory (`read`, `write` and `append` are the file names of `list`,
/// `add_file` and `add_subdirectory`, and a directory shows only these).
const ACE_SHOWN: [&str; 11] = [
    "list",
    "add_file",
    "search",
    "add_subdirectory",
    "readattr",
    "writeattr",
    "readextattr",
    "writeextattr",
    "readsecurity",
    "file_inherit",
    "directory_inherit",
];
/// Rights the entry must never hold.
const ACE_NEVER: [&str; 5] = [
    "delete",
    "delete_child",
    "writesecurity",
    "chown",
    "change_owner",
];

/// The entry for `user` as `chmod +a` takes it.
pub fn ace(user: &str) -> String {
    format!("user:{user} allow {}", ACE_PERMS.join(","))
}

// ── the session data ───────────────────────────────────────────────────────────────────────────

/// The entry an existing file in a dir that becomes session data gets at an upgrade (`adopt`): the file rights of
/// `ACE_PERMS`, the same a file made there later inherits.
pub fn file_ace(user: &str) -> String {
    format!(
        "user:{user} allow read,write,append,readattr,writeattr,readextattr,writeextattr,readsecurity"
    )
}

/// The ACL entries of `path`, in order, each as `ls -ledq` prints it without its number (`-q`: a name cannot fake a
/// line). An ACL cannot be read from an open descriptor (`chmod` and `ls` see none through `/dev/fd`), so it is read by
/// path, and the path must be the open `f` before and after: a file put in its place meanwhile is an error.
fn acl_of(cfg: &Config, f: &File, path: &std::path::Path) -> Result<Vec<String>, String> {
    if cfg.ls.as_os_str().is_empty() {
        return Err("no ls is configured".to_string());
    }
    let m = f.metadata().map_err(|e| e.to_string())?;
    let same =
        || std::fs::symlink_metadata(path).is_ok_and(|p| (p.dev(), p.ino()) == (m.dev(), m.ino()));
    let before = same();
    let mut cmd = Command::new(&cfg.ls);
    cmd.args(["-ledq", "--"]).arg(path);
    let o = crate::exec::run_as(cmd, None, Vec::<(&str, &str)>::new(), TOOL_TIMEOUT);
    // The list is written back with a change: an entry that did not come would be lost.
    if !o.whole() {
        return Err(format!("ls -led: {} {}", o.why(), o.stderr_tail()));
    }
    if !before || !same() {
        return Err("another file took its place while its ACL was read".to_string());
    }
    Ok(o.stdout
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(": "))
        .filter(|(n, _)| n.trim().bytes().all(|b| b.is_ascii_digit()))
        .map(|(_, e)| e.to_string())
        .collect())
}

/// Is `entry` (a line of `acl_of`) one that lets `user` in? A `deny` is never one BoldOS made.
fn allows(entry: &str, user: &str) -> bool {
    entry
        .strip_prefix("user:")
        .and_then(|e| e.strip_prefix(user))
        .is_some_and(|e| e.starts_with(" allow ") || e.starts_with(" inherited allow "))
}

/// Change the ACL of the open `f` (at `path`) in one step: the entries that let a user of `out` in go, and `new` gets
/// the entry of a dir or a file. **Every other entry stays**, in its order. `chmod +a` and `-N` on a descriptor cannot do
/// that: `chmod` reads no ACL there, so `+a` makes its entry the whole ACL (measured on macOS 27, 2026-12-21). So the
/// others are read (`acl_of`) and the whole list is written with `chmod -E`; an inherited one is written as the file's
/// own, because `-E` takes no other. An entry that `chmod` cannot write (its account is gone) is an error and changes
/// nothing; an undo goes on without the others then and returns them, because the app must reach its data again.
fn edit_acl(
    cfg: &Config,
    (f, path): (&File, &std::path::Path),
    is_dir: bool,
    (out, new): (&[&str], Option<&str>),
    undo: bool,
) -> Result<Vec<String>, String> {
    let others: Vec<String> = acl_of(cfg, f, path)?
        .into_iter()
        .filter(|e| !out.iter().copied().chain(new).any(|u| allows(e, u)))
        .collect();
    let ours = new.map(|u| if is_dir { ace(u) } else { file_ace(u) });
    let alone = || {
        let f = f.try_clone().map_err(|e| e.to_string())?;
        match &ours {
            Some(e) => chmod_fd(cfg, f, &["+a", e]),
            None => chmod_fd(cfg, f, &["-N"]),
        }
    };
    if others.is_empty() {
        return alone().map(|()| Vec::new());
    }
    // Where `chmod +a` puts an entry: after the file's own ones, before the inherited ones.
    let at = others
        .iter()
        .position(|e| e.contains(" inherited "))
        .unwrap_or(others.len());
    let mut list: Vec<String> = others
        .iter()
        .map(|e| e.replacen(" inherited ", " ", 1))
        .collect();
    if let Some(e) = ours.clone() {
        list.insert(at, e);
    }
    match write_acl(cfg, f, &list.join("\n")) {
        Ok(()) => Ok(Vec::new()),
        Err(_) if undo => alone().map(|()| others),
        Err(e) => Err(format!(
            "its ACL ({}) cannot be kept: {e}",
            others.join("; ")
        )),
    }
}

/// `chmod -E /dev/fd/3`: `list` (one entry a line) becomes the whole ACL of the open `f`, or nothing changes. `chmod`
/// reads the list from stdin, so a shell moves the file from its stdin to 3.
fn write_acl(cfg: &Config, f: &File, list: &str) -> Result<(), String> {
    const SH: &str = r#"exec 3<&0; printf '%s\n' "$2" | "$1" -E /dev/fd/3"#;
    if cfg.chmod.as_os_str().is_empty() {
        return Err("no chmod is configured".to_string());
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", SH, "sh"]).arg(&cfg.chmod).arg(list);
    cmd.env_clear()
        .env("PATH", crate::exec::PATH)
        .current_dir("/");
    let f = f.try_clone().map_err(|e| e.to_string())?;
    let o = bold_proto::exec::run_with_stdin(
        cmd,
        Stdio::from(f),
        TOOL_TIMEOUT,
        bold_proto::exec::Opts::default(),
    );
    if o.success() {
        Ok(())
    } else {
        Err(format!("chmod -E: {} {}", o.why(), o.stderr_tail()))
    }
}

fn at(app: &str, dir: &str, what: &str, e: &dyn std::fmt::Display) -> String {
    format!("{app} session data {dir}: {what}: {e}")
}

/// Make `${data}/<dir>` (0700) when it is not there, with `mkdirat` on the open `${data}`. Ok(true): made now (the
/// caller's undo removes it while it is empty, `unprepare`).
pub fn make(cfg: &Config, app: &str, dir: &str) -> Result<bool, String> {
    let data =
        open_data(cfg, app).map_err(|e| at(app, dir, "the data dir (a link is refused)", &e))?;
    match nix::sys::stat::mkdirat(&data, dir, Mode::from_bits_truncate(0o700)) {
        Ok(()) => Ok(true),
        Err(nix::errno::Errno::EEXIST) => Ok(false),
        Err(e) => Err(at(app, dir, "mkdir", &e)),
    }
}

/// Make `${data}/<dir>` the owner's (0700) with the entry for the user the app's rows run as, on the open dir (see the
/// module comment).
pub fn own(cfg: &Config, app: &str, dir: &str) -> Result<(), String> {
    let owner = cfg
        .owner_uid
        .ok_or("no --owner-uid: the session data cannot be given to the owner")?;
    let user = crate::pkgneeds::row_user(cfg, app)?.name;
    let at = |what: &str, e: &dyn std::fmt::Display| at(app, dir, what, e);
    let data = open_data(cfg, app).map_err(|e| at("the data dir (a link is refused)", &e))?;
    let d = open_dir_in(&data, dir).map_err(|e| at("open (a link is refused)", &e))?;
    nix::unistd::fchown(&d, Some(nix::unistd::Uid::from_raw(owner)), None)
        .map_err(|e| at("chown to the owner", &e))?;
    nix::sys::stat::fchmod(&d, Mode::from_bits_truncate(0o700))
        .map_err(|e| at("chmod 0700", &e))?;
    let path = appdirs::data_dir(cfg, app).join(dir);
    // A moved app's session data is closed to `_boldsvc`, the other apps' user.
    edit_acl(cfg, (&d, &path), true, (&[SVC_USER], Some(&user)), false)
        .map(|_| ())
        .map_err(|e| at(&format!("the ACL entry for {user}"), &e))
}

/// Undo of a `make` that made the dir: remove it, only while it is empty (`unlinkat` with `AT_REMOVEDIR` on the open
/// `${data}`). Gone already is fine.
pub fn unprepare(cfg: &Config, app: &str, dir: &str) -> Result<(), String> {
    let data = match open_data(cfg, app) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{app} session data {dir}: {e} (a link is refused)")),
    };
    match nix::unistd::unlinkat(&data, dir, nix::unistd::UnlinkatFlags::RemoveDir) {
        Ok(()) | Err(nix::errno::Errno::ENOENT) => Ok(()),
        Err(e) => Err(format!("{app} session data {dir}: rmdir: {e}")),
    }
}

// ── an upgrade moves a dir in or out of the session data ───────────────────────────────────────

/// The most entries one re-own changes (a guard against a dir no app needs this big; each entry with an ACL entry is
/// one `chmod` process). An undo has no such limit: what was made since must go back too.
pub(crate) const REOWN_MAX: usize = 200_000;
/// The deepest a re-own walks, and an undo (each level is an open dir).
pub(crate) const REOWN_DEPTH: usize = 64;
const UNDO_DEPTH: usize = 128;

/// What a walk (`reown`) does with the ACL of each entry it changes.
#[derive(Clone, Copy)]
pub(crate) enum Acl<'a> {
    Leave,
    /// The entry for this user goes on each entry whose owner changes, before the owner does.
    Add(&'a str),
    /// Each entry that names `old` names `new` instead, whoever of the walk's users owns it.
    Swap {
        old: &'a str,
        new: &'a str,
    },
}

/// One re-own: the entries of uid `from` become `to`'s. A run again over a half-done one finishes it: an entry's ACL is
/// changed before its owner, and a dir that is `to`'s already is entered, not taken for done.
#[derive(Clone, Copy)]
pub(crate) struct Walk<'a> {
    pub from: u32,
    pub to: u32,
    /// The owner of session data: its entries keep their owner, get the ACL change, and are entered.
    pub keep: Option<u32>,
    pub acl: Acl<'a>,
    /// An undo: no limit on the entries, and an entry that fails is named (`Reowned::failed`) while the rest go on.
    pub undo: bool,
}

/// What a re-own of a dir's contents did: the entries it re-owned, and each one it left as it is, with why.
#[derive(Debug, Default)]
pub struct Reowned {
    pub entries: usize,
    pub skipped: Vec<String>,
    /// An undo's entries that did not go back, with why.
    pub failed: Vec<String>,
}

impl Reowned {
    fn lost(&mut self, shown: &str, others: &[String]) {
        if !others.is_empty() {
            self.skipped.push(format!(
                "{shown}: its ACL entries for {} are gone",
                others.join(", ")
            ));
        }
    }

    /// Err when an entry of an undo did not go back: the undo is not complete and runs again.
    pub(crate) fn done(self) -> Result<Reowned, String> {
        if self.failed.is_empty() {
            return Ok(self);
        }
        let first: Vec<&str> = self.failed.iter().take(5).map(String::as_str).collect();
        Err(format!(
            "{} entries did not go back: {}",
            self.failed.len(),
            first.join("; ")
        ))
    }

    /// The answer's entry: `{dir, entries, skipped}` (at most 20 skipped named).
    pub fn to_json(&self, dir: &str, to: &str) -> Value {
        obj(vec![
            ("dir", s(dir)),
            ("to", s(to)),
            ("entries", store::ni(self.entries as i64)),
            (
                "skipped",
                arr(self.skipped.iter().take(20).map(|x| s(x)).collect()),
            ),
            ("skipped_count", store::ni(self.skipped.len() as i64)),
        ])
    }
}

/// At an upgrade whose manifest makes an existing `${data}/<dir>` session data (Mes 1.0-410 -> 1.0-410-session:
/// `cell`, `_boldsvc`'s, with a 20 GB IPSW in it): the dir itself as `own` makes it (the owner's, 0700, the inherited
/// entry), then each entry inside that `_boldsvc` owns becomes the owner's, with the entry for `_boldsvc` (`ace` on a
/// dir, `file_ace` on a file), so the session row (the owner) and the other rows (`_boldsvc`) both still reach what
/// was there. An entry made later inherits the entry, so only what is there now needs it. See `reown` for what is
/// left as it is. The rows' user is `_boldsvc`, or the app's pool user once it is moved. `undo`: this puts back what a
/// `give_back` did.
pub fn adopt(cfg: &Config, app: &str, dir: &str, undo: bool) -> Result<Reowned, String> {
    let owner = cfg
        .owner_uid
        .ok_or("no --owner-uid: the session data cannot be given to the owner")?;
    let user = crate::pkgneeds::row_user(cfg, app)?;
    own(cfg, app, dir)?;
    let at = |what: &str, e: &dyn std::fmt::Display| at(app, dir, what, e);
    let data = open_data(cfg, app).map_err(|e| at("the data dir (a link is refused)", &e))?;
    let d = open_dir_in(&data, dir).map_err(|e| at("open (a link is refused)", &e))?;
    let mut out = Reowned::default();
    let path = appdirs::data_dir(cfg, app).join(dir);
    let walk = Walk {
        from: user.uid,
        to: owner,
        keep: None,
        acl: Acl::Add(&user.name),
        undo,
    };
    reown(cfg, (&d, &path), dir, walk, 0, &mut out).map_err(|e| at("re-own", &e))?;
    out.done().map_err(|e| at("re-own", &e))
}

/// The other way, at an upgrade whose manifest no longer names `${data}/<dir>` as session data (and the undo of
/// `adopt`): the dir becomes `_boldsvc`'s again, 0750, without its ACL entry, and each entry inside that the owner owns
/// becomes `_boldsvc`'s. The entries' own ACL entries stay: they name only `_boldsvc`, which now owns them.
pub fn give_back(cfg: &Config, app: &str, dir: &str) -> Result<Reowned, String> {
    let owner = cfg
        .owner_uid
        .ok_or("no --owner-uid: the session data's owner is not known")?;
    let user = crate::pkgneeds::row_user(cfg, app)?;
    let at = |what: &str, e: &dyn std::fmt::Display| at(app, dir, what, e);
    let data = open_data(cfg, app).map_err(|e| at("the data dir (a link is refused)", &e))?;
    let d = match open_dir_in(&data, dir) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Reowned::default()),
        Err(e) => return Err(at("open (a link is refused)", &e)),
    };
    nix::unistd::fchown(&d, Some(nix::unistd::Uid::from_raw(user.uid)), None)
        .map_err(|e| at("chown to the service user", &e))?;
    nix::sys::stat::fchmod(&d, Mode::from_bits_truncate(0o750))
        .map_err(|e| at("chmod 0750", &e))?;
    let path = appdirs::data_dir(cfg, app).join(dir);
    let lost = edit_acl(cfg, (&d, &path), true, (&[&user.name], None), true)
        .map_err(|e| at("take the ACL entry off", &e))?;
    let mut out = Reowned::default();
    out.lost(dir, &lost);
    let walk = Walk {
        from: owner,
        to: user.uid,
        keep: None,
        acl: Acl::Leave,
        undo: true,
    };
    reown(cfg, (&d, &path), dir, walk, 0, &mut out).map_err(|e| at("re-own", &e))?;
    out.done().map_err(|e| at("re-own", &e))
}

/// The session data `${data}/<dir>` of an app whose rows change their user (the move to its pool user, and back): the
/// dir and the owner's entries stay the owner's, each entry the old user made becomes the new one's, and every ACL
/// entry that names the old user names the new one. An entry without one (the owner's own private file) gets none.
/// A dir that is not there is fine.
pub(crate) fn change_user(
    cfg: &Config,
    app: &str,
    dir: &str,
    (from, old): (u32, &str),
    (to, new): (u32, &str),
    undo: bool,
) -> Result<Reowned, String> {
    let owner = cfg
        .owner_uid
        .ok_or("no --owner-uid: the session data's owner is not known")?;
    let at = |what: &str, e: &dyn std::fmt::Display| at(app, dir, what, e);
    let data = open_data(cfg, app).map_err(|e| at("the data dir (a link is refused)", &e))?;
    let d = match open_dir_in(&data, dir) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Reowned::default()),
        Err(e) => return Err(at("open (a link is refused)", &e)),
    };
    let m = d.metadata().map_err(|e| at("stat", &e))?;
    if m.uid() != owner {
        return Err(at(
            "the dir",
            &format!(
                "its uid is {}, not the owner's ({owner}): left as it is",
                m.uid()
            ),
        ));
    }
    let path = appdirs::data_dir(cfg, app).join(dir);
    let lost = edit_acl(cfg, (&d, &path), true, (&[old], Some(new)), undo)
        .map_err(|e| at(&format!("the ACL entry for {new}"), &e))?;
    let mut out = Reowned::default();
    out.lost(dir, &lost);
    let walk = Walk {
        from,
        to,
        keep: Some(owner),
        acl: Acl::Swap { old, new },
        undo,
    };
    reown(cfg, (&d, &path), dir, walk, 0, &mut out).map_err(|e| at("re-own", &e))?;
    out.done().map_err(|e| at("re-own", &e))
}

/// Re-own the entries inside the open dir `d` as `walk` says, depth first. **Nothing is followed and
/// nothing is copied**: a chown changes the inode only, so a 20 GB file costs what a small one does; the time is per
/// entry. Each entry is read with `fstatat(AT_SYMLINK_NOFOLLOW)` and then opened relative to `d` with `O_NOFOLLOW`
/// (a file also `O_NONBLOCK`), checked on the open descriptor, and changed on it (`fchown`, `fchmod`, `chmod` on
/// `/dev/fd/0`), so a name swapped after the look reaches nothing else. Left as it is, and named in `skipped`:
/// - a symlink: never followed and never re-owned (its owner gives no access to its target);
/// - an entry whose uid is not one of the walk's (`from`, `to`, `keep`): root gives away only what was the old owner's (a hard link a row made to a
///   root file is root's, so it stays root's); a dir like that is not entered;
/// - a file with more than one link: its other name may be outside the app's data (an owner file linked in by the
///   session row must not become `_boldsvc`'s);
/// - a fifo, socket or device.
///
/// A setuid or setgid bit is cleared before and after the chown, so no file becomes a setuid file of the new owner.
pub(crate) fn reown(
    cfg: &Config,
    (d, path): (&File, &std::path::Path),
    rel: &str,
    walk: Walk,
    depth: usize,
    out: &mut Reowned,
) -> Result<(), String> {
    let deepest = if walk.undo { UNDO_DEPTH } else { REOWN_DEPTH };
    if depth >= deepest {
        return Err(format!("{rel}: deeper than {deepest} levels"));
    }
    // The names come from the dir's path (std has no listing of an open descriptor, and macOS cannot list
    // `/dev/fd/<n>`), and only the names: the path must still be the open dir (same device and inode, not a link), and
    // every change below is made relative to the open descriptor. A name swapped in after the listing is looked at
    // and opened there, never through a link.
    let same =
        |a: &std::fs::Metadata, b: &std::fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
    let open_m = d.metadata().map_err(|e| format!("{rel}: {e}"))?;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() && same(&m, &open_m) => {}
        _ => {
            return Err(format!(
                "{rel}: its path no longer names the open dir (a link is refused)"
            ))
        }
    }
    let names: Vec<std::ffi::OsString> = std::fs::read_dir(path)
        .map_err(|e| format!("{rel}: list: {e}"))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{rel}: list: {e}"))?;
    for name in names {
        let shown = format!("{rel}/{}", name.to_string_lossy());
        let r = reown_entry(cfg, (d, path), &name, &shown, walk, depth, out);
        match r {
            Err(e) if walk.undo => out.failed.push(e),
            r => r?,
        }
    }
    Ok(())
}

/// One entry of `reown`: `name` in the open dir `d` (whose path is `path`).
fn reown_entry(
    cfg: &Config,
    (d, path): (&File, &std::path::Path),
    name: &std::ffi::OsStr,
    shown: &str,
    walk: Walk,
    depth: usize,
    out: &mut Reowned,
) -> Result<(), String> {
    use nix::fcntl::{AtFlags, OFlag};
    use nix::sys::stat::SFlag;
    let st = match nix::sys::stat::fstatat(d, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(nix::errno::Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(format!("{shown}: stat: {e}")),
    };
    let kind = SFlag::from_bits_truncate(st.st_mode & SFlag::S_IFMT.bits());
    let is_dir = kind == SFlag::S_IFDIR;
    if kind == SFlag::S_IFLNK {
        out.skipped
            .push(format!("{shown}: a link, not followed and left as it is"));
        return Ok(());
    }
    if !is_dir && kind != SFlag::S_IFREG {
        out.skipped
            .push(format!("{shown}: not a file or dir, left as it is"));
        return Ok(());
    }
    let flags = OFlag::O_RDONLY
        | OFlag::O_NOFOLLOW
        | if is_dir {
            OFlag::O_DIRECTORY
        } else {
            OFlag::O_NONBLOCK
        };
    let f = match nix::fcntl::openat(d, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(nix::errno::Errno::ENOENT) => return Ok(()),
        // An undo must not take an entry it could not open for one that went back.
        Err(e) if walk.undo => return Err(format!("{shown}: open: {e}")),
        Err(e) => {
            out.skipped.push(format!(
                "{shown}: open: {e} (a link is refused), left as it is"
            ));
            return Ok(());
        }
    };
    let m = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
    if m.is_dir() != is_dir || !(m.is_dir() || m.is_file()) {
        out.skipped
            .push(format!("{shown}: changed while it was read, left as it is"));
        return Ok(());
    }
    let changes = m.uid() == walk.from;
    if !changes && m.uid() != walk.to && Some(m.uid()) != walk.keep {
        out.skipped.push(format!(
            "{shown}: uid {}, not {}'s, left as it is{}",
            m.uid(),
            walk.from,
            if is_dir { " (not entered)" } else { "" }
        ));
        return Ok(());
    }
    if !is_dir && m.nlink() != 1 {
        out.skipped.push(format!(
            "{shown}: {} links, left as it is (its other name may be outside the data)",
            m.nlink()
        ));
        return Ok(());
    }
    // The ACL first: once the owner has changed, a run again after a stop here would take the entry for done.
    let acl = |e: String| format!("{shown}: {e}");
    match walk.acl {
        Acl::Add(user) if changes => {
            let at = path.join(name);
            let lost =
                edit_acl(cfg, (&f, &at), is_dir, (&[], Some(user)), walk.undo).map_err(acl)?;
            out.lost(shown, &lost);
        }
        Acl::Swap { old, new } => {
            let at = path.join(name);
            if acl_of(cfg, &f, &at)
                .map_err(acl)?
                .iter()
                .any(|e| allows(e, old))
            {
                let lost = edit_acl(cfg, (&f, &at), is_dir, (&[old], Some(new)), walk.undo)
                    .map_err(acl)?;
                out.lost(shown, &lost);
            }
        }
        _ => {}
    }
    if changes {
        let plain = |mode: u32| Mode::from_bits_truncate((mode & 0o1777) as _);
        if m.mode() & 0o6000 != 0 {
            nix::sys::stat::fchmod(&f, plain(m.mode()))
                .map_err(|e| format!("{shown}: chmod: {e}"))?;
        }
        nix::unistd::fchown(&f, Some(nix::unistd::Uid::from_raw(walk.to)), None)
            .map_err(|e| format!("{shown}: chown: {e}"))?;
        let after = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
        if after.mode() & 0o6000 != 0 {
            nix::sys::stat::fchmod(&f, plain(after.mode()))
                .map_err(|e| format!("{shown}: chmod: {e}"))?;
        }
        out.entries += 1;
        if out.entries > REOWN_MAX && !walk.undo {
            return Err(format!("more than {REOWN_MAX} entries"));
        }
    }
    if is_dir {
        reown(cfg, (&f, &path.join(name)), shown, walk, depth + 1, out)?;
    }
    Ok(())
}

/// The session dirs of a receipt.
pub fn dirs_of(receipt: &Value) -> Vec<String> {
    receipt
        .field("session_data")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|e| e.str_of("dir"))
        .filter(|d| ident::rel_ok(d) && !d.contains('/'))
        .collect()
}

/// At `app start`: the owner, mode and ACL entry of each session dir again. Each problem.
pub fn reapply(cfg: &Config, app: &str, receipt: &Value) -> Vec<String> {
    dirs_of(receipt)
        .iter()
        .filter_map(|d| make(cfg, app, d).and_then(|_| own(cfg, app, d)).err())
        .collect()
}

/// Does `ls -led` text show the entry for `user` (the one the app's rows run as) with every right of `ACE_SHOWN` and
/// none of `ACE_NEVER`? For a moved app `_boldsvc`, the other apps' user, must have none.
pub fn ace_ok(ls_text: &str, user: &str) -> Result<(), String> {
    if user != SVC_USER && ls_text.contains(&format!("user:{SVC_USER} ")) {
        return Err(format!("{SVC_USER} still has an entry"));
    }
    let want = format!("user:{user} allow ");
    let Some(rights) = ls_text
        .lines()
        .filter(|l| !l.contains(" inherited "))
        .find_map(|l| l.split_once(&want).map(|(_, r)| r.trim().to_string()))
    else {
        return Err(format!("no '{}' entry", want.trim()));
    };
    let have: Vec<&str> = rights.split(',').map(str::trim).collect();
    let missing: Vec<&str> = ACE_SHOWN
        .iter()
        .copied()
        .filter(|r| !have.contains(r))
        .collect();
    let extra: Vec<&str> = ACE_NEVER
        .iter()
        .copied()
        .filter(|r| have.contains(r))
        .collect();
    if !extra.is_empty() {
        return Err(format!("the entry also allows {}", extra.join(",")));
    }
    if !missing.is_empty() {
        return Err(format!("the entry lacks {}", missing.join(",")));
    }
    Ok(())
}

fn data_line(cfg: &Config, app: &str, dir: &str) -> VerifyLine {
    let check = format!("{app}.session_data.{dir}");
    let path = appdirs::data_dir(cfg, app).join(dir);
    let p = path.to_string_lossy().into_owned();
    let Some(owner) = cfg.owner_uid else {
        return line(check, "owner", "unknown", false, "no --owner-uid");
    };
    let user = match crate::pkgneeds::row_user(cfg, app) {
        Ok(u) => u.name,
        Err(e) => return line(check, "owner", "unknown", false, &e),
    };
    match real_dirs(cfg, &path) {
        Ok(true) => {}
        Ok(false) => return line(check, "owner", "missing", false, &p),
        Err(e) => return line(check, "owner", "unsafe", false, &e),
    }
    let m = match open_data(cfg, app)
        .and_then(|d| open_dir_in(&d, dir))
        .and_then(|d| d.metadata())
    {
        Ok(m) => m,
        Err(e) => return line(check, "owner", "unsafe", false, &format!("{p}: {e}")),
    };
    let mode = m.permissions().mode() & 0o7777;
    if m.uid() != owner || mode != 0o700 {
        return line(
            check,
            "owner",
            "wrong",
            false,
            &format!(
                "{p} is uid {} mode {mode:o}, not the owner's ({owner}) 700: boldos app start {app} sets it again",
                m.uid()
            ),
        );
    }
    if cfg.ls.as_os_str().is_empty() {
        return line(check, "owner", "unknown", false, "no ls is configured");
    }
    let mut cmd = Command::new(&cfg.ls);
    cmd.args(["-led", "--"]).arg(&path);
    let o = crate::exec::run_as(cmd, None, Vec::<(&str, &str)>::new(), TOOL_TIMEOUT);
    if !o.whole() {
        return line(
            check,
            "owner",
            "unknown",
            false,
            &format!("ls -led: {} {}", o.why(), o.stderr_tail()),
        );
    }
    match ace_ok(&o.stdout, &user) {
        Ok(()) => line(
            check,
            "owner",
            "owner",
            true,
            &format!("{p}: the owner's, 700, {user} may read and write (no delete)"),
        ),
        Err(e) => line(
            check,
            "owner",
            "no_acl",
            false,
            &format!("{p}: {e}: boldos app start {app} sets it again"),
        ),
    }
}

// ── the session row ────────────────────────────────────────────────────────────────────────────

/// Does the installed app have an owner-session LaunchAgent: the catalogue's session agent, or a package's session row
/// (from its receipt)?
pub(crate) fn has_agent(cfg: &Config, app: &bold_proto::catalog::App) -> bool {
    app.session_agent.is_some()
        || (app.package.is_some()
            && appfiles::receipt(cfg, &app.id).is_some_and(|r| row_of(&r).is_some()))
}

/// The session row's receipt entry: `{"id","label","plist","stop_grace_s"}`, or None.
pub fn row_of(receipt: &Value) -> Option<(String, Value)> {
    let r = receipt.field("session_row")?;
    let id = r.str_of("id").filter(|i| ident::id_ok(i))?;
    Some((id, r.clone()))
}

/// The installed app whose session row is `row`, and the row's entry.
pub fn app_of_row(cfg: &Config, row: &str) -> Option<String> {
    appfiles::installed_ids(cfg).into_iter().find(|id| {
        appfiles::receipt(cfg, id)
            .and_then(|r| row_of(&r))
            .is_some_and(|(r, _)| r == row)
    })
}

/// The resolved session row as an agent plist: `run`, `env`, `cwd`, `stopGraceS` (`ExitTimeOut`).
pub fn render(cfg: &Config, app: &str, owner: u32, row: &Value) -> Result<String, String> {
    let run: Vec<String> = row
        .field("run")
        .and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if !run
        .first()
        .is_some_and(|r0| crate::registry::run_root_ok(r0, &crate::rowsandbox::program_roots(cfg)))
    {
        return Err("run[0] is not under /Library/BoldOS".to_string());
    }
    let env: Vec<(String, String)> = row
        .field("env")
        .and_then(Value::as_obj)
        .map(|kv| {
            kv.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let mut extra = String::new();
    if let Some(cwd) = row.str_of("cwd") {
        extra.push_str(&format!(
            "  <key>WorkingDirectory</key><string>{}</string>\n",
            bold_proto::launchagent::xml(&cwd)
        ));
    }
    if let Some(g) = row.field("stopGraceS").and_then(Value::as_i64) {
        extra.push_str(&format!("  <key>ExitTimeOut</key><integer>{g}</integer>\n"));
    }
    Ok(appagent::render_plist(
        &appagent::agent_label(app),
        owner,
        &appfiles::stopped_path(cfg, app),
        &run,
        &env,
        &extra,
    ))
}

/// After a bootstrap: wait a short time for launchd to show the row running (the install's verify reads it next).
pub fn settle(cfg: &Config, app: &str) {
    let wait = if cfg.test_mode {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(5)
    };
    let t0 = std::time::Instant::now();
    while t0.elapsed() < wait {
        if matches!(
            appagent::agent_running(cfg, app),
            None | Some(AgentRun::Running | AgentRun::NoSession)
        ) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `row.<id>` of the session row: running in the owner's gui domain is green; with the owner not logged in it is
/// green `needs_login` (it starts at their login); stopped by request (`app stop`) is green only when it does not run.
pub fn row_line(cfg: &Config, app: &str, row: &str) -> VerifyLine {
    let check = format!("row.{row}");
    let label = appagent::agent_label(app);
    if !appagent::plist_path(cfg, app).is_file() {
        return line(
            check,
            "running",
            "missing",
            false,
            &format!("{label}: no plist"),
        );
    }
    if appfiles::desired(cfg, app).as_deref() == Some("stopped") {
        let run = appagent::agent_running(cfg, app);
        return match run {
            Some(AgentRun::Running) => line(
                check,
                "stopped",
                "running",
                false,
                "stopped by request, but it still runs in the owner's session",
            ),
            Some(AgentRun::Unknown(why)) => line(check, "stopped", "unknown", false, &why),
            _ => line(check, "stopped", "stopped", true, "stopped by request"),
        };
    }
    wanted_line(cfg, app, row)
}

/// `row_line` for a row that is wanted up, whatever `desired.json` says of the app: `app stop`, then `svc start` of the
/// row alone.
fn wanted_line(cfg: &Config, app: &str, row: &str) -> VerifyLine {
    let check = format!("row.{row}");
    let label = appagent::agent_label(app);
    let run = appagent::agent_running(cfg, app);
    if run == Some(AgentRun::Running) {
        return line(
            check,
            "running",
            "running",
            true,
            &format!("{label} in the owner's session"),
        );
    }
    if appfiles::stopped_path(cfg, app).exists() {
        return line(
            check,
            "running",
            "stopped",
            false,
            &format!("stopped by svc stop: boldos svc start {row}"),
        );
    }
    match run {
        Some(AgentRun::NoSession) => line(
            check,
            "running",
            "needs_login",
            true,
            "the owner is not logged in; it starts at their login",
        ),
        None => line(
            check,
            "running",
            "unknown",
            false,
            "no launchctl is configured",
        ),
        Some(AgentRun::Unknown(why)) => line(check, "running", "unknown", false, &why),
        _ => line(
            check,
            "running",
            "not_running",
            false,
            &format!(
                "the owner is logged in, but launchd does not run {label}: boldos svc start {row}"
            ),
        ),
    }
}

/// The owner's short name.
fn owner_name(cfg: &Config) -> Option<String> {
    let uid = cfg.owner_uid?;
    nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.name)
}

/// `autoLoginUser` of the login window's preferences (`plutil -extract`), or None when it is not set.
fn auto_login_user(cfg: &Config) -> Result<Option<String>, String> {
    if !cfg.loginwindow_prefs.is_file() {
        return Ok(None);
    }
    let mut c = Command::new(&cfg.plutil);
    c.args(["-extract", "autoLoginUser", "raw", "-o", "-"])
        .arg(&cfg.loginwindow_prefs);
    let o = crate::exec::run_as(c, None, Vec::<(&str, &str)>::new(), TOOL_TIMEOUT);
    if o.whole() {
        let u = o.stdout.trim().to_string();
        return Ok((!u.is_empty()).then_some(u));
    }
    // plutil exits 1 when the key is not there.
    if o.code == Some(1) && !o.timed_out {
        return Ok(None);
    }
    Err(format!("plutil -extract autoLoginUser: {}", o.why()))
}

/// `<app>.session.autologin`: does the owner come back logged in after a reboot? Info when yes, a low warning when no;
/// under the `personal` preset an info line either way (auto-login is never asked on the owner's own Mac).
/// Never red: BoldOS does not set auto-login (it needs the owner's password) and the row is green `needs_login` until
/// the owner logs in.
pub fn autologin_line(cfg: &Config, app: &str, row: &str) -> VerifyLine {
    let check = format!("{app}.session.autologin");
    let how = "System Settings > Users & Groups > Automatically log in as: the owner (FileVault must be off; macOS asks for the owner's password; BoldOS does not set it)";
    let mut l = line(check, "info", "", false, "");
    if cfg.loginwindow_prefs.as_os_str().is_empty() {
        l.got = "unknown".into();
        l.detail = "the login window's preferences are not read here".into();
        return l;
    }
    let owner = owner_name(cfg);
    let kc = !cfg.kcpassword.as_os_str().is_empty() && cfg.kcpassword.is_file();
    match auto_login_user(cfg) {
        Err(e) => {
            l.got = "unknown".into();
            l.detail = e;
            l.severity = Severity::Low;
        }
        Ok(Some(u)) if Some(&u) == owner.as_ref() && kc => {
            l.got = "owner".into();
            l.ok = true;
            l.detail = format!("autoLoginUser is {u} and /etc/kcpassword is there: after a reboot the owner is logged in and {row} starts");
        }
        Ok(Some(u)) if Some(&u) == owner.as_ref() => {
            l.got = "no_kcpassword".into();
            l.severity = Severity::Low;
            l.detail = format!("autoLoginUser is {u}, but /etc/kcpassword is missing, so macOS stops at the login window after a reboot and {row} waits: set it again in {how}");
        }
        Ok(other) => {
            l.got = other
                .as_ref()
                .map_or("none".into(), |u| format!("other:{u}"));
            if crate::status_file::preset_in(&cfg.state) == crate::prefs::PERSONAL {
                // The owner's own Mac: auto-login is never asked there. The row starts when the owner logs in.
                l.ok = true;
                l.detail = format!(
                    "after a reboot {row} starts when the owner ({}) logs in; the personal preset does not ask for auto-login",
                    owner.as_deref().unwrap_or("unknown")
                );
            } else {
                l.severity = Severity::Low;
                l.detail = format!(
                    "after a reboot {row} waits until the owner ({}) logs in: {how}",
                    owner.as_deref().unwrap_or("unknown")
                );
            }
        }
    }
    l
}

// ── the owner-session permission ───────────────────────────────────────────────────────────────

/// The permission a package's session row is, in the words a person approves: an install of an app whose grant says
/// `session: true`, and an upgrade that asks for a session row newly.
pub const ASK: &str =
    "a row in the owner's login session (needs.session aqua): it runs the vendor's code as the owner, with the owner's files";

/// The record of who authorized the session row, kept in the receipt's `session_row.authorized`: who (`person`, or
/// `delegate <name>`), for which version and artifact, and when.
pub fn authorization(by: &str, version: &str, sha256: &str) -> Value {
    obj(vec![
        ("by", s(by)),
        ("version", s(version)),
        ("sha256", s(sha256)),
        (
            "ts",
            s(&bold_proto::time::fmt_ts(bold_proto::time::now_ms())),
        ),
    ])
}

/// The receipt's session authorization, when it records one.
pub fn authorized_of(receipt: &Value) -> Option<Value> {
    receipt
        .field("session_row")
        .and_then(|r| r.field("authorized"))
        .filter(|a| a.as_obj().is_some())
        .cloned()
}

/// `<app>.session.owner` (info, never red): the session row runs the vendor's code as the owner, and who authorized
/// it. An app installed before BoldOS recorded it says so.
pub fn owner_line(cfg: &Config, app: &str, row: &str, receipt: &Value) -> VerifyLine {
    let owner = owner_name(cfg).unwrap_or_else(|| "the owner".into());
    let mut l = line(format!("{app}.session.owner"), "info", "", true, "");
    match authorized_of(receipt) {
        Some(a) => {
            l.got = "authorized".into();
            let running = receipt
                .field("package")
                .and_then(|p| p.str_of("version"))
                .unwrap_or_default();
            l.detail = format!(
                "{row} runs the vendor's code as {owner} in the login session, now {running}; authorized by {} at {} for {} (sha256 {})",
                a.str_of("by").unwrap_or_default(),
                a.str_of("ts").unwrap_or_default(),
                a.str_of("version").unwrap_or_default(),
                crate::appjournal::short_sha(&a.str_of("sha256").unwrap_or_default()),
            );
        }
        None => {
            l.got = "not_recorded".into();
            l.detail = format!(
                "{row} runs the vendor's code as {owner} in the login session; installed before BoldOS recorded who authorized it"
            );
        }
    }
    l
}

/// The verify lines of the session row and its data, from the receipt.
pub fn lines(cfg: &Config, app: &str, receipt: &Value) -> Vec<VerifyLine> {
    let mut out = Vec::new();
    if let Some((row, _)) = row_of(receipt) {
        out.push(row_line(cfg, app, &row));
        out.push(autologin_line(cfg, app, &row));
        out.push(owner_line(cfg, app, &row, receipt));
    }
    out.extend(dirs_of(receipt).iter().map(|d| data_line(cfg, app, d)));
    out
}

/// The receipt fields: `session_row` (with `authorized`, `authorization`, when given) and `session_data`.
pub fn receipt_fields(
    cfg: &Config,
    app: &str,
    row: Option<&Value>,
    dirs: &[String],
    authorized: Option<Value>,
) -> Vec<(&'static str, Value)> {
    let sr = row.map_or(Value::Null, |r| {
        let mut o = obj(vec![
            ("id", s(&r.str_of("id").unwrap_or_default())),
            ("label", s(&appagent::agent_label(app))),
            (
                "plist",
                s(&appagent::plist_path(cfg, app).to_string_lossy()),
            ),
        ]);
        if let Some(g) = r.field("stopGraceS").and_then(Value::as_i64) {
            o.set("stop_grace_s", store::ni(g));
        }
        if let Some(a) = &authorized {
            o.set("authorized", a.clone());
        }
        o
    });
    // The steps before this one made the dirs with the same lookup, so it does not fail here.
    let user =
        crate::pkgneeds::row_user(cfg, app).map_or_else(|_| SVC_USER.to_string(), |u| u.name);
    let data = dirs
        .iter()
        .map(|d| {
            obj(vec![
                ("dir", s(d)),
                (
                    "path",
                    s(&appdirs::data_dir(cfg, app).join(d).to_string_lossy()),
                ),
                (
                    "owner_uid",
                    cfg.owner_uid
                        .map_or(Value::Null, |u| store::ni(i64::from(u))),
                ),
                ("acl", s(&ace(&user))),
            ])
        })
        .collect();
    vec![("session_row", sr), ("session_data", arr(data))]
}

/// What is left in `${data}` after a purge as `_boldsvc` when it is only the owner's session dirs: those paths. None
/// when something else is left (or it cannot be read).
pub fn only_session_left(cfg: &Config, app: &str, receipt: &Value) -> Option<Vec<PathBuf>> {
    let dirs = dirs_of(receipt);
    if dirs.is_empty() {
        return None;
    }
    let data = appdirs::data_dir(cfg, app);
    let left: Vec<String> = std::fs::read_dir(&data)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    left.iter()
        .all(|n| dirs.contains(n))
        .then(|| left.iter().map(|n| data.join(n)).collect())
}

// ── svc.* on the session row ───────────────────────────────────────────────────────────────────

/// `svc.stop`, `svc.start` or `svc.restart` of a session row: the LaunchAgent in `gui/<owner uid>`, never bold-sup.
/// stop: the stopped marker, so the next login does not start it and an upgrade that runs now reads the stop as a
/// person's, then `launchctl bootout` (launchd sends SIGTERM and waits `stopGraceS`, its `ExitTimeOut`, before
/// SIGKILL). A marker that cannot be written is reported, and the row is stopped all the same. start: the marker goes, then `bootstrap` and `kickstart`
/// (with the owner logged in; else it starts at their login). restart: a stop, then a start (not `kickstart -k`,
/// which would not give the grace).
///
/// `app stop` holds only the app's lock, so it can run during a restart's wait for the old process. The load is done
/// under the app's lock, and not at all when a stop holds it or has written the marker since: the stop wins (exit 5).
/// A restart clears the marker under that lock too, so a stop that is still at work keeps its marker.
pub fn svc(ctx: &Ctx, verb: &str, app: &str, row: &str, txn: &str) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let action = verb.trim_start_matches("svc.");
    let before = row_line(cfg, app, row).got;
    let mut e = Envelope::new(verb, true);
    let mut problems = Vec::new();
    let mut how = Vec::new();
    if action == "stop" {
        if let Err(err) = appfiles::set_stopped(cfg, app, true) {
            problems.push(format!("the stopped marker is not written: {err}"));
        }
    }
    let mut overtaken = false;
    if action == "restart" {
        // First, so that a marker that is there after the bootout is a stop that came in meanwhile. Under the app's
        // lock: the marker of a stop that is still at work is not this restart's to clear.
        match ctx.try_app_lock(app, txn, verb) {
            Err(_) => overtaken = true,
            Ok(_held) => {
                if let Err(err) = appfiles::set_stopped(cfg, app, false) {
                    problems.push(format!("stopped marker: {err}"));
                }
            }
        }
    }
    if action == "stop" || (action == "restart" && !overtaken && problems.is_empty()) {
        match appagent::agent_bootout(cfg, app) {
            Ok(h) => how.push(h),
            Err(err) => problems.push(err),
        }
    }
    if (action == "start" || action == "restart") && !overtaken && problems.is_empty() {
        let held = ctx.try_app_lock(app, txn, verb);
        overtaken =
            held.is_err() || (action == "restart" && appfiles::stopped_path(cfg, app).exists());
        if overtaken {
            // The stop has the row, and its marker stays.
        } else if let Err(err) = appfiles::set_stopped(cfg, app, false) {
            problems.push(format!("stopped marker: {err}"));
        } else {
            match appagent::agent_load(cfg, app) {
                Err(err) => problems.push(err),
                Ok(h) => {
                    how.push(h);
                    how.push(appagent::agent_launchctl(cfg, app, "kickstart"));
                    settle(cfg, app);
                }
            }
        }
    }
    if overtaken {
        how.push("not loaded: app stop".to_string());
    }
    // A start or restart is judged by the row, as `svc.rs` does: the app's own desired state stays as it is.
    let l = if action != "stop" && appagent::plist_path(cfg, app).is_file() {
        wanted_line(cfg, app, row)
    } else {
        row_line(cfg, app, row)
    };
    let want_ok = if action == "stop" {
        matches!(l.got.as_str(), "stopped")
    } else {
        l.ok
    };
    e.changed = true;
    e.data = Some(obj(vec![
        ("row", s(row)),
        ("app", s(app)),
        ("action", s(action)),
        ("managed", s("session")),
        ("label", s(&appagent::agent_label(app))),
        ("launchctl", arr(how.iter().map(|h| s(h)).collect())),
        ("before", s(&before)),
        ("after", s(&l.got)),
        ("rolled_back", b(false)),
    ]));
    let mut l = l;
    if action == "stop" {
        l.want = "stopped".into();
        l.ok = want_ok;
    }
    e.checks = vec![l];
    if overtaken {
        e.ok = false;
        e.error = Some(format!(
            "a stop of {app} came in, so {row} was not started: boldos app start {app}"
        ));
        return (ExitCode::StateConflict, e);
    }
    if !problems.is_empty() || !want_ok {
        e.ok = false;
        e.error = Some(if problems.is_empty() {
            format!("{row} reads {}", e.checks[0].got)
        } else {
            problems.join("; ")
        });
        return (ExitCode::VerifyFailed, e);
    }
    (ExitCode::Ok, e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const GOOD: &str = "drwx------+ 2 someone  _boldctl  64 Dec 18 11:34 /x/cell\n 0: user:_boldsvc allow list,add_file,search,add_subdirectory,readattr,writeattr,readextattr,writeextattr,readsecurity,file_inherit,directory_inherit\n";

    #[test]
    fn the_ace_is_read_back_from_ls() {
        assert_eq!(ace_ok(GOOD, SVC_USER), Ok(()));
        assert!(ace(SVC_USER).starts_with("user:_boldsvc allow list,add_file,"));
        assert!(!ace(SVC_USER).contains("delete") && !ace(SVC_USER).contains("chown"));
        // Negative controls: no entry, a missing right, a forbidden right, an inherited entry only, another user.
        assert!(ace_ok("drwx------  2 a b 64 x /x/cell\n", SVC_USER).is_err());
        assert!(ace_ok(&GOOD.replace("add_file,", ""), SVC_USER)
            .unwrap_err()
            .contains("lacks add_file"));
        assert!(ace_ok(&GOOD.replace("list,", "list,delete,"), SVC_USER)
            .unwrap_err()
            .contains("also allows delete"));
        assert!(ace_ok(
            &GOOD.replace("_boldsvc allow", "_boldsvc inherited allow"),
            SVC_USER
        )
        .is_err());
        assert!(ace_ok(&GOOD.replace("user:_boldsvc", "user:_boldweb"), SVC_USER).is_err());
    }

    #[test]
    fn a_moved_apps_session_data_must_not_name_the_other_apps_user() {
        let pool = GOOD.replace("_boldsvc", "_boldapp2");
        assert_eq!(ace_ok(&pool, "_boldapp2"), Ok(()));
        let both = format!("{pool} 1: user:_boldsvc allow read\n");
        assert!(ace_ok(&both, "_boldapp2").unwrap_err().contains("still"));
        assert!(ace_ok(GOOD, "_boldapp2").is_err());
    }

    /// Two real macOS users stand in for the old and the new user of the rows, with the real `chmod` and `ls`: the test
    /// is the owner of every entry, so the owners stay and the ACL entries change.
    fn acl_rig(tag: &str) -> (Config, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("bhacl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.owner_uid = Some(nix::unistd::geteuid().as_raw());
        (cfg.chmod, cfg.ls) = ("/bin/chmod".into(), "/bin/ls".into());
        let cell = appdirs::data_dir(&cfg, "demo").join("cell");
        std::fs::create_dir_all(&cell).unwrap();
        std::fs::write(cell.join("key"), "the owner's own, from before").unwrap();
        edit_acl(
            &cfg,
            (&File::open(&cell).unwrap(), &cell),
            true,
            (&[], Some(OLD)),
            false,
        )
        .unwrap();
        std::fs::create_dir(cell.join("deep")).unwrap();
        std::fs::write(cell.join("deep/f"), "x").unwrap();
        (cfg, root, cell)
    }
    const OLD: &str = "_www";
    const NEW: &str = "_mysql";

    #[test]
    fn session_data_changes_its_rows_user_at_every_depth_and_goes_back() {
        let (cfg, root, cell) = acl_rig("swap");
        // Neither user's uid is met here: every entry is the owner's.
        let (old, new) = ((u32::MAX - 9, OLD), (u32::MAX - 8, NEW));
        let acl = |p: &str| {
            let p = cell.join(p);
            acl_of(&cfg, &File::open(&p).unwrap(), &p).unwrap()
        };
        let has = |p: &str, u: &str| acl(p).iter().any(|e| allows(e, u));
        for p in ["", "deep", "deep/f"] {
            assert!(has(p, OLD) && !has(p, NEW), "{p}: the rig");
        }
        let by_path = |entry: &str, p: &str| {
            let mut c = Command::new("/bin/chmod");
            c.args(["+a", entry]).arg(cell.join(p));
            assert!(c.status().unwrap().success());
        };
        // Entries BoldOS did not make stay, in their order: the owner's on a file and on the dir (what is made in it
        // later inherits that one), and a deny of the old user itself.
        by_path("user:_uucp allow read", "deep/f");
        by_path("user:_www deny delete", "deep/f");
        by_path("user:_uucp allow list,search,file_inherit", "");
        // A second run finds nothing left to do.
        for _ in 0..2 {
            change_user(&cfg, "demo", "cell", old, new, false).unwrap();
            for p in ["", "deep", "deep/f"] {
                assert!(has(p, NEW) && !has(p, OLD), "{p}");
            }
        }
        assert!(!has("key", NEW), "a file that named no user names none");
        let f = acl("deep/f");
        assert_eq!(f.len(), 3, "{f:?}");
        assert_eq!(f[0], "user:_www deny delete");
        assert!(allows(&f[1], "_uucp") && allows(&f[2], NEW), "{f:?}");
        assert!(has("", "_uucp"));
        // What is made after it inherits the new user's entry only, and the undo takes that back too.
        std::fs::write(cell.join("deep/later"), "y").unwrap();
        assert!(has("deep/later", NEW) && !has("deep/later", OLD));
        let r = change_user(&cfg, "demo", "cell", new, old, true).unwrap();
        assert!(r.skipped.is_empty(), "{r:?}");
        assert!(has("deep/f", "_uucp") && has("", "_uucp"));
        for p in ["", "deep", "deep/f", "deep/later"] {
            assert!(has(p, OLD) && !has(p, NEW), "{p}: back");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What `own` and `give_back` do to the ACL of a session dir, with a real user for the rows' (`_boldsvc` is no account on
    /// a developer's Mac): the owner's own entry stays when BoldOS's is put on, put on again, and taken off (before, `+a`
    /// and `-N` on the open dir dropped it).
    #[test]
    fn the_owners_own_acl_entries_survive_an_install_and_an_upgrade() {
        let (cfg, root, cell) = acl_rig("keep");
        let mut c = Command::new("/bin/chmod");
        c.args(["+a", "user:_uucp allow list,search"]).arg(&cell);
        assert!(c.status().unwrap().success());
        let acl = || acl_of(&cfg, &File::open(&cell).unwrap(), &cell).unwrap();
        let f = File::open(&cell).unwrap();
        for _ in 0..2 {
            edit_acl(&cfg, (&f, &cell), true, (&[SVC_USER], Some(OLD)), false).unwrap();
            let a = acl();
            assert!(a.iter().any(|e| allows(e, "_uucp")), "{a:?}");
            assert_eq!(a.iter().filter(|e| allows(e, OLD)).count(), 1, "{a:?}");
        }
        let lost = edit_acl(&cfg, (&f, &cell), true, (&[OLD], None), true).unwrap();
        let a = acl();
        assert!(lost.is_empty() && a.len() == 1, "{lost:?} {a:?}");
        assert!(allows(&a[0], "_uucp"), "{a:?}");
        // A list `chmod` cannot write changes nothing, and going forward says so.
        assert!(write_acl(&cfg, &f, "user:no-such-user-here allow read").is_err());
        assert_eq!(acl(), a);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An undo names what it could not put back and does the rest; the forward way stops there. A dir that is the new
    /// owner's already is entered (a run that was cut off had changed the dir and not what is in it).
    #[test]
    fn an_undo_goes_on_past_a_bad_entry_and_enters_what_was_done_before() {
        let (cfg, root, cell) = acl_rig("undo");
        let me = nix::unistd::geteuid().as_raw();
        std::fs::create_dir(cell.join("a-shut")).unwrap();
        let mode = |m| std::fs::Permissions::from_mode(m);
        std::fs::set_permissions(cell.join("a-shut"), mode(0o000)).unwrap();
        let d = File::open(&cell).unwrap();
        let walk = |undo| Walk {
            from: u32::MAX - 9,
            to: me,
            keep: None,
            acl: Acl::Swap { old: OLD, new: NEW },
            undo,
        };
        let mut out = Reowned::default();
        reown(&cfg, (&d, &cell), "cell", walk(true), 0, &mut out).unwrap();
        assert_eq!(out.failed.len(), 1, "{:?}", out.failed);
        let p = cell.join("deep/f");
        let a = acl_of(&cfg, &File::open(&p).unwrap(), &p).unwrap();
        assert!(a.len() == 1 && allows(&a[0], NEW), "entered: {a:?}");
        assert!(out.done().unwrap_err().contains("a-shut"));
        std::fs::set_permissions(cell.join("a-shut"), mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_purge_that_left_only_the_owners_session_data_is_told_apart() {
        let root = std::env::temp_dir().join(format!("bhsessp{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = Config::under(&root, Path::new("/nonexistent"));
        let data = appdirs::data_dir(&cfg, "mes");
        std::fs::create_dir_all(data.join("cell")).unwrap();
        let rc = bold_proto::json::parse(r#"{"session_data":[{"dir":"cell"}]}"#).unwrap();
        assert_eq!(
            only_session_left(&cfg, "mes", &rc),
            Some(vec![data.join("cell")])
        );
        // Negative controls: something else left, or no session data in the receipt.
        std::fs::create_dir_all(data.join("state")).unwrap();
        assert_eq!(only_session_left(&cfg, "mes", &rc), None);
        let none = bold_proto::json::parse("{}").unwrap();
        assert_eq!(only_session_left(&cfg, "mes", &none), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_plist_has_the_grace_and_the_cwd() {
        let root = std::env::temp_dir().join(format!("bhsess{}", std::process::id()));
        let cfg = Config::under(&root, Path::new("/nonexistent"));
        let row = bold_proto::json::parse(
            r#"{"id":"mes-cell","run":["/Library/BoldOS/bin/boldos","vm","run","--app","mes","--","/x/tart","run"],
                "env":{"TART_HOME":"/d/cell/tart"},"cwd":"/d/cell","stopGraceS":30}"#,
        )
        .unwrap();
        let t = render(&cfg, "mes", 501, &row).unwrap();
        assert!(
            t.contains("<key>ExitTimeOut</key><integer>30</integer>"),
            "{t}"
        );
        assert!(
            t.contains("<key>WorkingDirectory</key><string>/d/cell</string>"),
            "{t}"
        );
        assert!(t.contains("<key>LimitLoadToSessionType</key><string>Aqua</string>"));
        assert!(t.contains("<key>SuccessfulExit</key><false/>"));
        assert!(t.contains("&quot;501&quot; ] || exit 0"), "{t}");
        assert!(t.contains("<key>TART_HOME</key><string>/d/cell/tart</string>"));
        // Negative control: a run[0] outside /Library/BoldOS is refused.
        let mut bad = row.clone();
        bad.set("run", bold_proto::json::arr(vec![s("/usr/bin/tart")]));
        assert!(render(&cfg, "mes", 501, &bad).is_err());
    }
}
