//! What every walk of the disk report shares: the fence no walk enters, a folder's size, a place's id, and the words for
//! sizes and ages. The report itself is `disk.rs`; its parts (`tempfam.rs`, `vmdisk.rs`, `growth.rs`, `unaccounted.rs`)
//! use only this file and the marks (`markfile.rs`).

use crate::exec;
use crate::fastwalk;
use crate::markfile::{self, Mark};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// The lock of everything that walks or deletes for the disk report and the cleanup.
pub const LOCK: &str = "disk";
/// A place (or a cache entry) is deleted only when nothing inside changed for this long.
pub const IDLE_HOURS: u64 = 72;

/// The most entries one size walk reads.
pub const ENTRY_CAP: u64 = 3_000_000;

/// What no walk of the disk worker enters (`docs/parts/disk.md`, "Never touch"): a path on another volume than the
/// owner's home (the boot data volume), anything under `/Volumes`, and the owner's never-touch paths
/// (`disk.never-touch`). It is applied to every place before it is sized, planned, deleted or listed, and to every
/// folder the build-output search would enter. A place it refuses is left out of the report, with one `skipped` line.
/// `statfs` of the data volume (the free space) is not a walk and is not fenced.
///
/// Every place is under the owner's home. The one exception is the fixed list of temp roots (`tempfam::roots`): the
/// per-user temp and cache folders and `/private/tmp`, for the report only. This fence applies to them too.
///
/// It also holds what a delete leaves inside a place that goes (`spares`): the never-touch paths, and the places marked
/// `keep`. A mark stops no walk.
pub struct Fence {
    home_dev: Option<u64>,
    never: Vec<PathBuf>,
    marks: Vec<Mark>,
}

/// The firmlinked form Spotlight stores: `/System/Volumes/Data/Users/<name>/...` is `/Users/<name>/...`.
pub fn firmlink_form(path: &Path) -> PathBuf {
    match path.strip_prefix("/System/Volumes/Data") {
        Ok(rest) if rest.starts_with("Users") => Path::new("/").join(rest),
        _ => path.to_path_buf(),
    }
}

/// The mount root of external volumes: never walked, whatever the preferences say.
pub const VOLUMES: &str = "/Volumes";

impl Fence {
    /// The fence for `home` (its real path) and the owner's entries (`~/…` is under `home`). An entry that exists is
    /// also taken in its real form, so a place found through the real home matches it.
    pub fn new(home: &Path, entries: &[String]) -> Fence {
        let mut never = Vec::new();
        for e in entries {
            let p = match e.strip_prefix("~/") {
                Some(r) => home.join(r),
                None => PathBuf::from(e),
            };
            let real = fs::canonicalize(&p).ok();
            for x in real.into_iter().chain([p]) {
                // `realpath` keeps the data volume's own name of a home folder.
                for x in [firmlink_form(&x), x] {
                    if !never.contains(&x) {
                        never.push(x);
                    }
                }
            }
        }
        Fence {
            home_dev: fs::symlink_metadata(home).ok().map(|m| m.dev()),
            never,
            marks: Vec::new(),
        }
    }

    /// The fence with the marks a delete keeps to.
    pub fn marked(self, marks: &[Mark]) -> Fence {
        Fence {
            marks: marks.to_vec(),
            ..self
        }
    }

    /// Is `p` under `/Volumes` or one of the owner's never-touch paths (component by component)? No file is read.
    pub fn fenced_name(&self, p: &Path) -> bool {
        p.starts_with(VOLUMES) || self.never.iter().any(|n| p.starts_with(n))
    }

    /// Is what `m` describes on the home's volume?
    pub fn same_volume(&self, m: &fs::Metadata) -> bool {
        self.on_volume(m.dev())
    }

    /// Is the device `dev` the home's volume?
    pub fn on_volume(&self, dev: u64) -> bool {
        self.home_dev.is_none_or(|home| dev == home)
    }

    /// Why a delete must leave `p`, or None: `p` is, is in or holds a never-touch path or a place marked `keep`. Every
    /// delete asks this about each path it takes in one piece.
    pub fn spares(&self, p: &Path) -> Option<String> {
        if self.fenced_name(p) {
            return Some("never touched (disk.never-touch)".into());
        }
        if self.never.iter().any(|n| n.starts_with(p)) {
            return Some("a folder in it is never touched (disk.never-touch)".into());
        }
        markfile::kept(&self.marks, &p.to_string_lossy())
            .map(|m| format!("marked keep on {}", m.place))
    }

    /// May a walk start at `p`: not fenced by name, and (when it exists) on the home's volume. A place that does not
    /// exist is allowed: it is not walked.
    pub fn allows(&self, p: &Path) -> bool {
        if self.fenced_name(p) {
            return false;
        }
        fs::symlink_metadata(p).map_or(true, |m| self.same_volume(&m))
    }
}

/// Is `p` a regular file (no link followed)?
pub(crate) fn regular(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// The metadata of `p` when it is a dir and no link to one.
pub(crate) fn real_dir(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p).ok().filter(|m| m.is_dir())
}

/// The mtime of `p` itself, in seconds since the epoch; 0 when it cannot be read.
pub(crate) fn mtime(p: &Path) -> u64 {
    fs::symlink_metadata(p).map_or(0, |m| m.mtime().max(0) as u64)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Size {
    pub kb: u64,
    /// The newest mtime inside (seconds since the epoch).
    pub last_used: u64,
    /// A folder could not be read, the walk reached `ENTRY_CAP`, or the time budget ran out.
    pub partial: bool,
    /// An entry named `.git` inside.
    pub git: bool,
    /// Another volume is mounted inside.
    pub other_volume: bool,
}

/// The allocated size of `path`, about: blocks, not lengths (a sparse file counts what it holds), hard links once,
/// the same volume only, no symbolic link followed. It also notes what vetoes a delete.
pub fn size_of(path: &Path, deadline: Option<Instant>) -> Size {
    size_seen(path, deadline, &mut Seen::default())
}

/// What the size walks of one report met that another part of it can count again.
#[derive(Debug, Default)]
pub struct Seen {
    /// The files with more than one hard link, by device and inode.
    pub links: HashSet<(u64, u64)>,
    /// The files named `disk.img` (a VM image, when its folder proves it: `vmdisk`).
    pub images: Vec<PathBuf>,
    /// The entries named `.git`.
    pub gits: Vec<PathBuf>,
}

/// `size_of`, and what it met goes to `met`. Folders are read several at a time (`fastwalk`), so the parts are put in
/// order at the end: two walks of the same tree give the same answer.
pub fn size_seen(path: &Path, deadline: Option<Instant>, met: &mut Seen) -> Size {
    let Ok(top) = fs::symlink_metadata(path) else {
        return Size::default();
    };
    let dev = top.dev();
    if !top.is_dir() && top.nlink() > 1 {
        met.links.insert((dev, top.ino()));
    }
    /// What one thread met.
    #[derive(Default)]
    struct Part {
        z: Size,
        bytes: u64,
        /// The files with more than one hard link, and their bytes.
        links: HashMap<(u64, u64), u64>,
        images: Vec<PathBuf>,
        gits: Vec<PathBuf>,
    }
    let entries = AtomicU64::new(0);
    let start = top.is_dir().then(|| path.to_path_buf());
    let parts = fastwalk::each(start.into_iter().collect(), |p: &mut Part, d, more| {
        let over = |n| n > ENTRY_CAP || deadline.is_some_and(|t| Instant::now() > t);
        if over(entries.load(Relaxed)) {
            p.z.partial = true;
            return;
        }
        let Ok(rd) = fastwalk::list(&d) else {
            p.z.partial = true;
            return;
        };
        for e in rd {
            let n = entries.fetch_add(1, Relaxed) + 1;
            if n > ENTRY_CAP || (n.is_multiple_of(4096) && over(n)) {
                p.z.partial = true;
                return;
            }
            let Ok((name, m)) = e else {
                p.z.partial = true;
                continue;
            };
            if name == ".git" {
                p.z.git = true;
                p.gits.push(d.join(&name));
            }
            if m.dev != dev {
                p.z.other_volume = true;
                continue;
            }
            p.z.last_used = p.z.last_used.max(m.mtime);
            if m.file && name == "disk.img" {
                p.images.push(d.join(&name));
            }
            if !m.dir && m.nlink > 1 {
                p.links.insert(m.id(), m.bytes);
            } else {
                p.bytes += m.bytes;
            }
            if m.dir {
                more.push(d.join(&name));
            }
        }
    });
    let mut z = Size {
        last_used: top.mtime().max(0) as u64,
        ..Size::default()
    };
    let mut bytes = top.blocks() * 512;
    let mut links = HashMap::new();
    let (mut images, mut gits) = (Vec::new(), Vec::new());
    for p in parts {
        bytes += p.bytes;
        z.last_used = z.last_used.max(p.z.last_used);
        z.partial |= p.z.partial;
        z.git |= p.z.git;
        z.other_volume |= p.z.other_volume;
        links.extend(p.links);
        images.extend(p.images);
        gits.extend(p.gits);
    }
    bytes += links.values().sum::<u64>();
    met.links.extend(links.into_keys());
    images.sort();
    gits.sort();
    met.images.extend(images);
    met.gits.extend(gits);
    z.kb = bytes / 1024;
    z
}

pub(crate) fn idle_for(last_used: u64, now: u64, secs: u64) -> bool {
    now.saturating_sub(last_used) >= secs
}

/// "12.3 GB", "456 MB", "78 KB": decimal units, for people.
pub fn human(kb: u64) -> String {
    bold_proto::units::about_kb(kb as f64)
}

/// A place id from a kind, a readable name and the path: `<kind>-<name>-<8 hex of the path's sha256>`. It fits
/// the plain id grammar (`bold_proto::verb`), and the same path gives the same id on every scan.
pub fn place_id(kind: &str, name: &str, path: &Path) -> String {
    let h = bold_proto::sha256::hex(&bold_proto::sha256::sha256(path.as_os_str().as_bytes()));
    let mut slug = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("{kind}-{}", &h[..8])
    } else {
        format!("{kind}-{slug}-{}", &h[..8])
    }
}

/// The last part of `p` as text, empty when it has none.
pub(crate) fn name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The time limits of the checks the disk report runs. A check that fails or runs out of time keeps the place.
pub(crate) const TOOL_LIMIT: Duration = Duration::from_secs(10);

/// Output options for a check: stdout only, at most `cap` bytes.
pub(crate) fn quiet(cap: u64) -> exec::Opts {
    exec::Opts {
        cap,
        stderr: false,
        ..Default::default()
    }
}
