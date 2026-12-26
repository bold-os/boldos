//! A fetch as `_boldsvc`, and the check of a signed feed: the one curl call, the staging dir that curl writes into and
//! root reads from (`Staging`), `codesign` over a feed and its detached signature, and the last feed time accepted. The
//! BoldOS feed (`update.rs`), an app's channel (`channel.rs`) and a component's download (`component.rs`) use it; it
//! imports none of them.

use crate::appdirs::plain;
use crate::feed::{self, Times};
use crate::{deadman, exec, registry, store, Config};
use bold_proto::json::{obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

pub(crate) const FEED_TIMEOUT: Duration = Duration::from_secs(90);
/// `codesign --verify` of the feed's signature. It reads two small files; the chain check is local.
const SIG_TIMEOUT: Duration = Duration::from_secs(60);

/// `anchor/feed_url`: one https URL, written by the first install from the release (`share/anchor/`).
pub(crate) fn feed_url(cfg: &Config) -> Option<String> {
    let t = std::fs::read_to_string(crate::layout::anchor(cfg).join("feed_url")).ok()?;
    let t = t.trim();
    (t.starts_with("https://") && t.bytes().all(|c| c.is_ascii_graphic())).then(|| t.to_string())
}

/// Does the feed's server answer now? No URL: nothing to ask, so no excuse. curl's 22 is an HTTP error: it answered.
pub(crate) fn online(cfg: &Config) -> bool {
    feed_url(cfg).is_none_or(|url| {
        let args = ["--max-time", "10", "--output", "/dev/null", &url];
        let o = curl_svc(cfg, &args, Duration::from_secs(15));
        o.success() || o.code == Some(22)
    })
}

pub(crate) fn curl_svc(cfg: &Config, args: &[&str], timeout: Duration) -> exec::Outcome {
    let mut cmd = Command::new(&cfg.curl);
    cmd.args([
        // -q first: curl then reads no .curlrc. The service user's HOME is writable by rows (the appliance's
        // /var/boldos) or is the owner's home (workstation), and a .curlrc there would change the URL, the proxy or
        // the TLS checks of every call (found 2026-12-14 in the profiles work).
        "-q",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--fail",
        "--location",
        "--silent",
        "--show-error",
    ])
    .args(args);
    let home = cfg.svc_home.to_string_lossy();
    registry::as_svc(cfg, cmd, &[("HOME", &home)], timeout)
}

/// The staging dir as root uses it (2026-12-14 review). `_boldsvc` owns it (the owner on a workstation), and on the
/// appliance also its parent `/var/boldos`, so a row can swap the dir, or a parent, for a link: a path-based
/// `remove_file` as root would then delete a `*.download` file anywhere, and an open would read one. So root opens
/// the dir once without following a link (`O_NOFOLLOW | O_DIRECTORY`), checks that it is a directory the service
/// user owns (a file there is one that user could delete or read itself), and then reads and removes only
/// relative to that descriptor (`openat`, `unlinkat`: neither follows the name). Every parent must be a directory
/// owned by root or the service user, or a root link in a root directory (`/var` -> `private/var`).
pub struct Staging {
    dir: fs::File,
}

impl Staging {
    pub fn open(cfg: &Config) -> Result<Staging, String> {
        let me = nix::unistd::geteuid().as_raw();
        // Test mode: the rig's directories belong to whoever runs the tests.
        let svc = |uid: u32| Some(uid) == cfg.svc_uid || (cfg.test_mode && uid == me);
        let mut up = cfg.staging.parent();
        while let Some(a) = up.filter(|a| !a.as_os_str().is_empty()) {
            let m = fs::symlink_metadata(a).map_err(|e| format!("{}: {e}", a.display()))?;
            let ok = if m.file_type().is_symlink() {
                let parent = a.parent().and_then(|p| fs::symlink_metadata(p).ok());
                m.uid() == 0 && parent.is_some_and(|p| p.uid() == 0 && p.mode() & 0o022 == 0)
            } else {
                m.is_dir() && (m.uid() == 0 || svc(m.uid()))
            };
            if !ok {
                return Err(format!(
                    "{} is not a directory of root or the service user",
                    a.display()
                ));
            }
            up = a.parent();
        }
        let flags = nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_DIRECTORY;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(flags.bits())
            .open(&cfg.staging)
            .map_err(|e| format!("{} (a link is refused): {e}", cfg.staging.display()))?;
        let m = dir.metadata().map_err(|e| e.to_string())?;
        if !m.is_dir() || !svc(m.uid()) {
            return Err(format!(
                "{} is not a directory of the service user",
                cfg.staging.display()
            ));
        }
        Ok(Staging { dir })
    }

    /// Remove `name` from the dir. A missing file is not an error.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        let flag = nix::unistd::UnlinkatFlags::NoRemoveDir;
        match nix::unistd::unlinkat(&self.dir, plain(name)?, flag) {
            Ok(()) | Err(nix::errno::Errno::ENOENT) => Ok(()),
            Err(e) => Err(io::Error::from(e)),
        }
    }

    /// Make `name` in the dir (new, `O_EXCL`, never through a link, 0600) with `body`, owned by the service user when
    /// helperd runs as root, so `curl` (as `_boldsvc`) can read it. For a curl config that holds a header.
    pub fn write_private(&self, cfg: &Config, name: &str, body: &str) -> io::Result<()> {
        let flags = nix::fcntl::OFlag::O_WRONLY
            | nix::fcntl::OFlag::O_CREAT
            | nix::fcntl::OFlag::O_EXCL
            | nix::fcntl::OFlag::O_NOFOLLOW;
        let mode = nix::sys::stat::Mode::from_bits_truncate(0o600);
        let fd = nix::fcntl::openat(&self.dir, plain(name)?, flags, mode)?;
        let mut f = fs::File::from(fd);
        if !cfg.test_mode {
            let (Some(u), Some(g)) = (cfg.svc_uid, cfg.svc_gid) else {
                return Err(io::Error::other("no --svc-uid and --svc-gid"));
            };
            nix::unistd::fchown(
                &f,
                Some(nix::unistd::Uid::from_raw(u)),
                Some(nix::unistd::Gid::from_raw(g)),
            )?;
        }
        f.write_all(body.as_bytes())?;
        f.sync_all()
    }

    /// Open `name` in the dir for reading, never through a link, and only a regular file. `O_NONBLOCK` (2026-12-14
    /// privilege review, P7): the dir belongs to `_boldsvc`, and a FIFO planted there wedged a blocking open with the
    /// single-flight lock held. The flag changes nothing for a read of a regular file.
    pub fn open_file(&self, name: &str) -> io::Result<fs::File> {
        let flags = nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_NONBLOCK;
        let mode = nix::sys::stat::Mode::empty();
        let fd = nix::fcntl::openat(&self.dir, plain(name)?, flags, mode)?;
        let f = fs::File::from(fd);
        if !f.metadata()?.file_type().is_file() {
            return Err(io::Error::other(format!("{name:?} is not a regular file")));
        }
        Ok(f)
    }
}

/// A unique name for one feed check's files: a check and an apply may run at once.
pub(crate) fn check_name() -> String {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Read a small file curl wrote into the staging dir: a regular file with one link, at most `max` bytes.
pub(crate) fn read_staged(st: &Staging, name: &str, max: u64) -> Result<Vec<u8>, String> {
    let f = st.open_file(name).map_err(|e| e.to_string())?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if meta.nlink() != 1 || meta.len() > max {
        return Err(format!(
            "{} bytes and {} links: at most {max} bytes and one link",
            meta.len(),
            meta.nlink()
        ));
    }
    let mut out = Vec::new();
    f.take(max + 1)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    match out.len() as u64 > max {
        true => Err(format!("more than {max} bytes")),
        false => Ok(out),
    }
}

/// Write `bytes` to a new root-only file (0600); an old one of the same name goes first.
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let _ = fs::remove_file(path);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

/// Check a feed file against its detached signature file: `codesign --verify --detached <sig> -R =<req> <feed>`, with a
/// time limit. The requirement is `feed::requirement(team)` (an Apple-issued Developer ID Application certificate of
/// the pinned team; a test may set `Config::feed_requirement`). It is one argv entry in codesign's literal form (a
/// leading `=`), so no shell or quoting is involved. helperd's feed check and `bold-helperd --check-feed` (what
/// `scripts/release/sign-feed` runs on its own output) both use this. Err: why the feed is refused (`feed_signature`).
pub fn verify_feed_signature(
    cfg: &Config,
    sig: &Path,
    feed: &Path,
    team: &str,
) -> Result<(), String> {
    let req = cfg
        .feed_requirement
        .clone()
        .unwrap_or_else(|| feed::requirement(team));
    let mut cmd = Command::new(&cfg.codesign);
    cmd.args(["--verify", "--detached"])
        .arg(sig)
        .arg("-R")
        .arg(format!("={req}"))
        .arg(feed)
        .env_clear()
        .env("PATH", exec::PATH);
    let o = exec::run_command(cmd, SIG_TIMEOUT);
    if o.success() {
        return Ok(());
    }
    let what = match o.code {
        Some(3) => {
            format!("it is not signed by a Developer ID Application certificate of Team ID {team}")
        }
        _ => "it is missing, malformed, or the feed was changed".to_string(),
    };
    Err(format!(
        "the feed signature does not check: {what} (codesign --verify {}: {})",
        o.why(),
        o.stderr_tail()
    ))
}

/// Check a feed's bytes against its signature's bytes: both go into `work`, a new root-only dir, for
/// `verify_feed_signature`. The dir goes on every path out.
pub(crate) fn verify_signed(
    cfg: &Config,
    work: &Path,
    feed: &[u8],
    sig: &[u8],
    team: &str,
) -> Result<(), String> {
    // remove_dir_all removes a link, never what it names. The parents are root-only.
    let _ = fs::remove_dir_all(work);
    let (feed_file, sig_file) = (work.join("feed.json"), work.join("feed.json.sig"));
    let checked = deadman::mkdir_private(work)
        .and_then(|()| write_new(&feed_file, feed))
        .and_then(|()| write_new(&sig_file, sig))
        .map_err(|e| format!("the feed check's work dir: {e}"))
        .and_then(|()| verify_feed_signature(cfg, &sig_file, &feed_file, team));
    let _ = fs::remove_dir_all(work);
    checked
}

/// The `generated_at` of the last feed accepted, from the file `path` that `note_accepted` keeps. A later feed must not
/// be older.
pub(crate) fn last_accepted(path: &Path) -> Option<i64> {
    store::read_json(path)?
        .get("generated_at")
        .and_then(Value::as_i64)
}

/// Keep the newest `generated_at` accepted. A write that fails is logged: the next check then compares with the
/// older time, which is weaker but never refuses a good feed.
pub(crate) fn note_accepted(path: &Path, t: Times) {
    if last_accepted(path).is_some_and(|l| l >= t.generated_at) {
        return;
    }
    let v = obj(vec![
        ("generated_at", store::ni(t.generated_at)),
        ("expires_at", store::ni(t.expires_at)),
        ("accepted", s(&fmt_ts(now_ms()))),
    ]);
    let written = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| store::write_json(path, &v, 0o644));
    if let Err(e) = written {
        bold_proto::logeln!("bold-helperd: {} not written: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Privilege review P7 (2026-12-14): `_boldsvc` owns the staging dir, and a FIFO it plants there wedged root's
    /// blocking `open` (with the single-flight lock held). The open returns at once now, refused as not a file.
    #[test]
    fn a_fifo_in_staging_is_refused_without_blocking() {
        let root = std::env::temp_dir().join(format!("bhfifo{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut cfg = Config::under(&root, &root.join("modules"));
        cfg.test_mode = true;
        cfg.staging = root.join("staging");
        fs::create_dir_all(&cfg.staging).unwrap();
        nix::unistd::mkfifo(
            &cfg.staging.join("x.download"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        fs::write(cfg.staging.join("y.download"), "bytes").unwrap();
        let st = Staging::open(&cfg).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let fifo = st.open_file("x.download").map(|_| ());
            let file = st.open_file("y.download").map(|_| ());
            let _ = tx.send((fifo, file));
        });
        let (fifo, file) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("open_file blocked on a FIFO");
        assert!(fifo.is_err(), "a FIFO is not a file");
        // Negative control: a regular file opens.
        assert!(file.is_ok(), "{file:?}");
        let _ = fs::remove_dir_all(&root);
    }
}
