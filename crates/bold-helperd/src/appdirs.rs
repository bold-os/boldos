//! An app's data dirs, opened without following a link, and the one way to `chmod` an open file.

use crate::Config;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub fn data_dir(cfg: &Config, id: &str) -> PathBuf {
    cfg.state.join("data").join("apps").join(id)
}

/// Every component of `path` from `<state>/data` down is a real directory, never a link. `_boldsvc` owns
/// `data`, so this is checked before root hands the path to a tool. Ok(false): not there.
pub(crate) fn real_dirs(cfg: &Config, path: &Path) -> Result<bool, String> {
    let base = cfg.state.join("data");
    let rel = path
        .strip_prefix(&base)
        .map_err(|_| format!("{} is not under {}", path.display(), base.display()))?;
    let mut at = base.clone();
    for c in std::iter::once(None).chain(rel.components().map(Some)) {
        if let Some(c) = c {
            at.push(c);
        }
        match std::fs::symlink_metadata(&at) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("{}: {e}", at.display())),
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                return Err(format!(
                    "{} is not a directory (a link is refused)",
                    at.display()
                ))
            }
            Ok(_) => {}
        }
    }
    Ok(true)
}

/// The uid and gid a delivered secret belongs to: `_boldsvc`, or in test mode this process's own.
pub(crate) fn svc_ids(cfg: &Config) -> Result<(u32, u32), String> {
    if cfg.test_mode {
        return Ok((
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
        ));
    }
    match (cfg.svc_uid, cfg.svc_gid) {
        (Some(u), Some(g)) => Ok((u, g)),
        _ => Err("no --svc-uid and --svc-gid: a secret goes only to _boldsvc".to_string()),
    }
}

pub(crate) fn plain(name: &str) -> io::Result<&str> {
    match !name.is_empty() && !name.contains('/') && name != "." && name != ".." {
        true => Ok(name),
        false => Err(io::Error::other(format!("{name:?} is not a file name"))),
    }
}

/// Open the dir `name` inside `parent`, never through a link.
pub(crate) fn open_dir_in(parent: &File, name: &str) -> io::Result<File> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
    let fd = nix::fcntl::openat(parent, plain(name)?, flags, Mode::empty())?;
    Ok(File::from(fd))
}

/// `${data}` of `app`, opened from `<state>` down one dir at a time, never through a link (`data` and `data/apps`
/// belong to `_boldsvc`).
pub(crate) fn open_data(cfg: &Config, app: &str) -> io::Result<File> {
    let flags = OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
    let mut d = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(&cfg.state)?;
    for c in ["data", "apps", app] {
        d = open_dir_in(&d, c)?;
    }
    Ok(d)
}

/// The service user: the ACL entry names it, or the app's pool user once the app's rows run as that
/// (`pkgneeds::row_user`).
pub const SVC_USER: &str = "_boldsvc";

pub(crate) const TOOL_TIMEOUT: Duration = Duration::from_secs(30);

/// `chmod <args> /dev/fd/0` with the open file or dir as stdin (`+a <entry>`, or `-N` to drop the ACL).
pub(crate) fn chmod_fd(cfg: &Config, f: File, args: &[&str]) -> Result<(), String> {
    if cfg.chmod.as_os_str().is_empty() {
        return Err("no chmod is configured".to_string());
    }
    let mut cmd = Command::new(&cfg.chmod);
    cmd.args(args)
        .arg("/dev/fd/0")
        .env_clear()
        .env("PATH", crate::exec::PATH)
        .current_dir("/");
    let o = bold_proto::exec::run_with_stdin(
        cmd,
        Stdio::from(f),
        TOOL_TIMEOUT,
        bold_proto::exec::Opts::default(),
    );
    if o.success() {
        Ok(())
    } else {
        Err(format!(
            "chmod {}: {} {}",
            args[0],
            o.why(),
            o.stderr_tail()
        ))
    }
}
