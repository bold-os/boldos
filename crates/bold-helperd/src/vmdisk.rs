//! The VM images of the disk report, one by one, with what they physically hold (`docs/parts/disk.md`, "VM images"):
//! report only. Images made by a clone share blocks, so the size walk counts the shared blocks once per image, and a
//! delete of one image can free almost nothing. Here each image's data ranges (`lseek` SEEK_DATA and SEEK_HOLE) are
//! mapped to device offsets (`fcntl` F_LOG2PHYS_EXT), and the maps of all images are compared. That gives, per image,
//! `mapped` and `alone` (the blocks no other image maps), and per sharing group what the whole group frees.
//!
//! It reads the block map, never the content. Both calls are nix's safe wrappers; no root is needed.
//!
//! An image is proved by its files: `config.json` and `disk.img` in `<tart home>/vms/<name>/` or in a folder of
//! `<tart home>/cache/OCIs`. Other tart homes than `~/.tart` are found by a bounded search under the home folder.

use crate::diskbase::{human, name_of, place_id, Fence};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::fmt_ts;
use nix::fcntl::{fcntl, FcntlArg};
use nix::libc;
use nix::unistd::{lseek, Whence};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most images compared (a set of images is the bits of a `u128`); the largest are taken.
pub const IMAGE_CAP: usize = 128;
/// Two images are in one group when they share this much (a few common blocks do not make a group).
pub const SHARE_MIN: u64 = 64 << 20;
/// The most `sets` a group lists.
const SET_CAP: usize = 8;
/// The search for tart homes: how deep under the home folder, how many folders, and how long.
const HOME_DEPTH: usize = 4;
const HOME_DIRS: usize = if cfg!(test) { 200 } else { 20_000 };
const HOME_TIME: Duration = Duration::from_secs(10);
/// The most block ranges all images may have together (16 bytes each, and about as much again for the comparison).
const RANGE_CAP: usize = 4_000_000;
const THREADS: usize = 4;
/// Folders of the home folder the search does not enter: macOS asks the person before a program reads some of them,
/// and no tool keeps a tart home in the others.
const NOT_SEARCHED: &[&str] = &[
    "Applications",
    "Desktop",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
    "Public",
];

// ── the maps (pure) ────────────────────────────────────────────────────────────────────────────

/// A range of device bytes: start and end.
pub type Range = (u64, u64);

/// Sort the ranges and join those that touch or overlap, so each block of an image counts once.
pub fn merge(mut v: Vec<Range>) -> Vec<Range> {
    v.retain(|r| r.1 > r.0);
    v.sort_unstable();
    let mut out: Vec<Range> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(l) if r.0 <= l.1 => l.1 = l.1.max(r.1),
            _ => out.push(r),
        }
    }
    out
}

/// Bytes by the exact set of images that map them (bit i: image i). `maps` are merged, at most `IMAGE_CAP`.
pub fn owners(maps: &[Vec<Range>]) -> HashMap<u128, u64> {
    let mut edges: Vec<(u64, u8)> = Vec::new();
    for (i, m) in maps.iter().take(IMAGE_CAP).enumerate() {
        edges.extend(m.iter().flat_map(|r| [(r.0, i as u8), (r.1, i as u8)]));
    }
    edges.sort_unstable();
    let mut out: HashMap<u128, u64> = HashMap::new();
    let (mut set, mut prev) = (0u128, 0u64);
    for (at, i) in edges {
        if set != 0 && at > prev {
            *out.entry(set).or_default() += at - prev;
        }
        prev = at;
        // The ranges of one image never touch, so its edges alternate: in, out.
        set ^= 1 << i;
    }
    out
}

/// What a delete of exactly the images in `set` frees: the blocks that only they map.
pub fn frees(own: &HashMap<u128, u64>, set: u128) -> u64 {
    own.iter()
        .filter(|(k, _)| *k & !set == 0)
        .map(|(_, v)| v)
        .sum()
}

/// The sharing groups among `n` images: images joined, also through others, by `min` shared bytes or more. An image
/// that shares with no other is in none.
pub fn groups(own: &HashMap<u128, u64>, n: usize, min: u64) -> Vec<u128> {
    let mut left: Vec<u128> = (0..n).map(|i| 1 << i).collect();
    for i in 0..n {
        for j in i + 1..n {
            let both = (1u128 << i) | (1 << j);
            let shared: u64 = own
                .iter()
                .filter(|(k, _)| *k & both == both)
                .map(|(_, v)| v)
                .sum();
            if shared < min.max(1) {
                continue;
            }
            let (joined, rest): (Vec<u128>, Vec<u128>) = left.iter().partition(|g| *g & both != 0);
            left = rest;
            left.push(joined.into_iter().fold(0, |a, g| a | g));
        }
    }
    left.retain(|g| g.count_ones() > 1);
    left
}

// ── the images ─────────────────────────────────────────────────────────────────────────────────

/// One image found: a VM, or an image tart pulled (`cache`).
#[derive(Clone, Debug)]
pub struct Image {
    pub id: String,
    pub name: String,
    /// `vm`, `cache` (an image tart pulled) or `temp` (in a temp folder).
    pub kind: &'static str,
    /// The folder with `config.json` and `disk.img`.
    pub path: PathBuf,
    pub home: PathBuf,
    /// The device and the inode of `disk.img`: one file is one image, by whatever path it was found.
    pub file: (u64, u64),
    /// The allocated size of `disk.img` (its blocks, shared or not).
    pub allocated: u64,
    pub last_used: u64,
}

fn dirs_in(p: &Path, fence: &Fence) -> Vec<PathBuf> {
    fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        // `file_type` does not follow a symbolic link: tart's tags are links to an image listed on its own.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|p| fence.allows(p))
        .collect()
}

/// The image in `dir`, when its files prove one. `base`: the folder the name of a pulled image starts at.
fn image(dir: &Path, base: &Path, home: &Path, kind: &'static str) -> Option<Image> {
    let file = |n: &str| {
        fs::symlink_metadata(dir.join(n))
            .ok()
            .filter(|m| m.is_file())
    };
    file("config.json")?;
    let m = file("disk.img")?;
    let name = match (kind, dir.strip_prefix(base)) {
        ("cache", Ok(rel)) => rel.to_string_lossy().into_owned(),
        _ => name_of(dir),
    };
    Some(Image {
        id: place_id("vm", &name_of(dir), dir),
        name,
        kind,
        path: dir.to_path_buf(),
        home: home.to_path_buf(),
        file: (m.dev(), m.ino()),
        allocated: m.blocks() * 512,
        last_used: m.mtime().max(0) as u64,
    })
}

/// The images of one tart home (`home`), under the owner's home folder (`owner`). A link on the way (`~/.tart` itself, or
/// its `vms`) is taken by its target, which must be under the owner's home and pass the fence.
fn images_in(home: &Path, owner: &Path, fence: &Fence) -> Vec<Image> {
    let real = |p: PathBuf| {
        fs::canonicalize(p)
            .ok()
            .filter(|p| p.starts_with(owner) && fence.allows(p))
    };
    let Some(home) = real(home.to_path_buf()) else {
        return Vec::new();
    };
    let mut out: Vec<Image> = real(home.join("vms"))
        .iter()
        .flat_map(|v| dirs_in(v, fence))
        .filter_map(|d| image(&d, &home, &home, "vm"))
        .collect();
    // cache/OCIs/<host>/<owner>/<name>/sha256:...
    let Some(base) = real(home.join("cache/OCIs")) else {
        return out;
    };
    let mut level = vec![base.clone()];
    for _ in 0..6 {
        let mut next = Vec::new();
        for d in level.iter().flat_map(|d| dirs_in(d, fence)) {
            match image(&d, &base, &home, "cache") {
                Some(i) => out.push(i),
                None => next.push(d),
            }
        }
        level = next;
    }
    out
}

/// Every image under the owner's home folder: `~/.tart` and each other tart home (a folder whose `vms/` holds a
/// proved image), each `disk.img` once. `home` is a real path. True when the search stopped at a limit, so an image may
/// be missing.
/// `temp`: the `disk.img` files the walk of the temp folders met.
pub fn find(home: &Path, temp: &[PathBuf], fence: &Fence) -> (Vec<Image>, bool) {
    let (mut out, cut) = search(home, fence);
    out.extend(temp.iter().filter_map(|f| {
        let dir = f.parent().filter(|d| fence.allows(d))?;
        // `<tart home>/vms/<name>`, or a folder of its own.
        let vms = dir.parent().filter(|p| name_of(p) == "vms");
        let tart = vms.and_then(Path::parent).unwrap_or(dir);
        image(dir, tart, tart, "temp")
    }));
    let mut seen = std::collections::HashSet::new();
    out.retain(|i| seen.insert(i.file));
    (out, cut)
}

fn search(home: &Path, fence: &Fence) -> (Vec<Image>, bool) {
    let mut out = images_in(&home.join(".tart"), home, fence);
    let (start, mut seen) = (Instant::now(), 0);
    // In a git repository only the first level is looked at: the rest is source code, and there can be a lot of it.
    let is_repo = |d: &Path| fs::symlink_metadata(d.join(".git")).is_ok();
    let mut level = vec![(home.to_path_buf(), false)];
    for depth in 0..HOME_DEPTH {
        let mut next = Vec::new();
        for (d, last) in level
            .iter()
            .flat_map(|(d, repo)| dirs_in(d, fence).into_iter().map(|c| (c, *repo)))
        {
            let name = name_of(&d);
            if name.starts_with('.')
                || name == "node_modules"
                || name == "target"
                || (depth == 0 && NOT_SEARCHED.contains(&name.as_str()))
            {
                continue;
            }
            seen += 1;
            if seen > HOME_DIRS || start.elapsed() > HOME_TIME {
                return (out, true);
            }
            let vms = d.join("vms");
            let marked = fs::symlink_metadata(&vms).is_ok_and(|m| m.is_dir())
                && dirs_in(&vms, fence)
                    .iter()
                    .any(|v| image(v, &d, &d, "vm").is_some());
            if marked {
                out.extend(images_in(&d, home, fence));
            } else if !last {
                let repo = is_repo(&d);
                next.push((d, repo));
            }
        }
        level = next;
    }
    (out, false)
}

/// The block map of one file.
#[derive(Debug, Default)]
pub struct Map {
    pub ranges: Vec<Range>,
    /// Data the volume gave no device offset for (not written out yet, in an image in use).
    pub unmapped: u64,
    /// The file could not be read, or the time ran out: the map is not whole.
    pub partial: bool,
}

/// Map the data of `path` to device offsets. Read only; no content is read.
/// `room`: how many ranges all the files together may still have.
pub fn map(path: &Path, deadline: Instant, room: &AtomicUsize) -> Map {
    const STEP: u64 = 4096;
    let mut out = Map::default();
    let open = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path);
    let Some((f, len)) = open.ok().and_then(|f| {
        let len = f.metadata().ok()?.len();
        Some((f, len))
    }) else {
        out.partial = true;
        return out;
    };
    let seek = |at: u64, how| {
        let at = libc::off_t::try_from(at).ok()?;
        u64::try_from(lseek(&f, at, how).ok()?).ok()
    };
    let (mut pos, mut calls) = (0u64, 0u64);
    'file: while pos < len {
        // An error is the end of the data: only a hole is left.
        let Some(data) = seek(pos, Whence::SeekData).filter(|d| *d >= pos) else {
            break;
        };
        let end = seek(data, Whence::SeekHole).unwrap_or(len).min(len);
        let mut at = data;
        while at < end {
            calls += 1;
            if calls.is_multiple_of(1024) && Instant::now() > deadline {
                out.partial = true;
                break 'file;
            }
            // In: the length asked and the file offset. Out: the length that is contiguous and its device offset.
            let mut q = libc::log2phys {
                l2p_flags: 0,
                l2p_contigbytes: (end - at) as libc::off_t,
                l2p_devoffset: at as libc::off_t,
            };
            let ok = fcntl(&f, FcntlArg::F_LOG2PHYS_EXT(&mut q)).is_ok();
            let (n, dev) = (q.l2p_contigbytes, q.l2p_devoffset);
            match (ok, u64::try_from(n), u64::try_from(dev)) {
                (true, Ok(n), Ok(dev)) if n > 0 => {
                    let n = n.min(end - at);
                    match out.ranges.last_mut() {
                        Some(l) if l.1 == dev => l.1 = dev + n,
                        _ => {
                            let take = |r: usize| r.checked_sub(1);
                            let (set, get) = (Ordering::Relaxed, Ordering::Relaxed);
                            if room.try_update(set, get, take).is_err() {
                                out.partial = true;
                                break 'file;
                            }
                            out.ranges.push((dev, dev + n));
                        }
                    }
                    at += n;
                }
                _ => {
                    let n = STEP.min(end - at);
                    out.unmapped += n;
                    at += n;
                }
            }
        }
        if end <= pos {
            break;
        }
        pos = end;
    }
    out.ranges = merge(out.ranges);
    out
}

/// The maps of `images`, on `THREADS` threads.
fn maps(images: &[Image], deadline: Instant, cap: usize) -> Vec<Map> {
    let room = AtomicUsize::new(cap);
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, Map)>> = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        for _ in 0..THREADS.min(images.len()) {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(im) = images.get(i) else { break };
                let m = map(&im.path.join("disk.img"), deadline, &room);
                if let Ok(mut d) = done.lock() {
                    d.push((i, m));
                }
            });
        }
    });
    let mut d = done.into_inner().unwrap_or_default();
    d.sort_by_key(|(i, _)| *i);
    d.into_iter().map(|(_, m)| m).collect()
}

// ── the report ─────────────────────────────────────────────────────────────────────────────────

fn kb(bytes: u64) -> Value {
    json::n((bytes / 1024) as f64)
}

fn ids(images: &[Image], set: u128) -> Value {
    arr((0..images.len())
        .filter(|i| set >> i & 1 == 1)
        .map(|i| s(&images[i].id))
        .collect())
}

/// The rule an agent needs beside the numbers; it is in the answer, not only in the docs.
const NOTE: &str = "judge clones as a group: alone_kb is what a delete of only that image frees; blocks that images \
                    share come back only when every image that maps them is gone (frees_kb of the group, or of a set). \
                    A copy outside this list or a local snapshot can still hold blocks, so each figure is an upper \
                    limit";

/// The compared images, for the rest of the report.
#[derive(Default)]
pub struct Compared {
    images: Vec<Image>,
    own: HashMap<u128, u64>,
    pub partial: bool,
    /// The search for tart homes stopped at a limit.
    pub search_cut: bool,
}

impl Compared {
    fn under(&self, dir: &Path) -> u128 {
        (0..self.images.len())
            .filter(|i| self.images[*i].path.starts_with(dir))
            .fold(0, |a, i| a | 1 << i)
    }

    /// Is an image in `dir`?
    pub fn any_in(&self, dir: &Path) -> bool {
        self.under(dir) != 0
    }

    /// The images' sizes as a whole walk of `dir` counts them (once per image), in KiB.
    pub fn walked_in(&self, dir: &Path) -> u64 {
        let inside = self.images.iter().filter(|i| i.path.starts_with(dir));
        inside.map(|i| i.allocated).sum::<u64>() / 1024
    }

    /// The sizes of the compared images among these `disk.img` files, as a walk counted them, in KiB.
    pub fn walked(&self, files: &[PathBuf]) -> u64 {
        let mine = |i: &&Image| i.kind == "temp" && files.contains(&i.path.join("disk.img"));
        let sizes = self.images.iter().filter(mine).map(|i| i.allocated);
        sizes.sum::<u64>() / 1024
    }

    /// The images' files, by device and inode.
    pub fn files(&self) -> std::collections::HashSet<(u64, u64)> {
        self.images.iter().map(|i| i.file).collect()
    }

    /// The blocks of all images, each counted once, in KiB.
    pub fn physical(&self) -> u64 {
        self.own.values().sum::<u64>() / 1024
    }

    /// What a delete of every image in `dir` frees, in KiB.
    pub fn frees_in(&self, dir: &Path) -> u64 {
        frees(&self.own, self.under(dir)) / 1024
    }
}

/// The VM part of the report, and the images it compared.
pub fn report(
    home: &Path,
    temp: &[PathBuf],
    fence: &Fence,
    deadline: Instant,
) -> (Value, Compared) {
    let (mut images, cut) = find(home, temp, fence);
    images.sort_by_key(|i| std::cmp::Reverse(i.allocated));
    let more = images.len().saturating_sub(IMAGE_CAP);
    images.truncate(IMAGE_CAP);
    let mut maps = maps(&images, deadline, RANGE_CAP);
    let ranges: Vec<Vec<Range>> = maps
        .iter_mut()
        .map(|m| std::mem::take(&mut m.ranges))
        .collect();
    let own = owners(&ranges);
    let gs = groups(&own, images.len(), SHARE_MIN);
    let mapped = |i: usize| -> u64 { ranges[i].iter().map(|r| r.1 - r.0).sum() };
    let partial = more > 0 || maps.iter().any(|m| m.partial);
    let mut order: Vec<usize> = (0..images.len()).collect();
    order.sort_by_key(|i| std::cmp::Reverse((frees(&own, 1 << i), mapped(*i))));
    let rows = order
        .iter()
        .map(|&i| {
            let (im, alone) = (&images[i], frees(&own, 1 << i));
            let mut v = obj(vec![
                ("image", s(&im.id)),
                ("name", s(&im.name)),
                ("kind", s(im.kind)),
                ("path", s(&im.path.to_string_lossy())),
                ("mapped_kb", kb(mapped(i))),
                ("mapped_about", s(&human(mapped(i) / 1024))),
                ("alone_kb", kb(alone)),
                ("alone_about", s(&human(alone / 1024))),
                ("last_used", s(&fmt_ts(im.last_used as i64 * 1000))),
                (
                    "group",
                    gs.iter()
                        .position(|g| g >> i & 1 == 1)
                        .map_or(Value::Null, |g| json::n((g + 1) as f64)),
                ),
            ]);
            if maps[i].unmapped > 0 {
                v.set("unmapped_kb", kb(maps[i].unmapped));
            }
            // One map that was cut can make a shared block look unshared in any other image.
            if partial {
                v.set("partial", b(true));
            }
            v
        })
        .collect();
    let group_rows = gs
        .iter()
        .enumerate()
        .map(|(n, &g)| {
            let mut sets: Vec<(u128, u64)> = own
                .iter()
                .filter(|(k, _)| k.count_ones() > 1 && *k & !g == 0)
                .map(|(k, v)| (*k, *v))
                .collect();
            sets.sort_by_key(|(k, v)| (std::cmp::Reverse(*v), *k));
            let shared: u64 = sets.iter().map(|x| x.1).sum();
            obj(vec![
                ("group", json::n((n + 1) as f64)),
                ("members", ids(&images, g)),
                ("shared_kb", kb(shared)),
                ("shared_about", s(&human(shared / 1024))),
                ("frees_kb", kb(frees(&own, g))),
                ("frees_about", s(&human(frees(&own, g) / 1024))),
                // The largest shared parts: freed only when every image of the set is gone.
                (
                    "sets",
                    arr(sets
                        .iter()
                        .take(SET_CAP)
                        .map(|(k, v)| obj(vec![("images", ids(&images, *k)), ("kb", kb(*v))]))
                        .collect()),
                ),
            ])
        })
        .collect();
    let mut homes: Vec<&PathBuf> = images.iter().map(|i| &i.home).collect();
    homes.sort();
    homes.dedup();
    let home_rows = homes
        .iter()
        .map(|h| {
            let set = (0..images.len())
                .filter(|i| &&images[*i].home == h)
                .fold(0u128, |a, i| a | 1 << i);
            obj(vec![
                ("path", s(&h.to_string_lossy())),
                ("images", json::n(f64::from(set.count_ones()))),
                ("frees_kb", kb(frees(&own, set))),
                ("frees_about", s(&human(frees(&own, set) / 1024))),
            ])
        })
        .collect();
    let union: u64 = own.values().sum();
    let sum: u64 = images.iter().map(|i| i.allocated).sum();
    let v = obj(vec![
        ("report_only", b(true)),
        ("partial", b(partial)),
        ("search_cut", b(cut)),
        ("physical_kb", kb(union)),
        ("physical_about", s(&human(union / 1024))),
        ("sum_of_sizes_kb", kb(sum)),
        ("sum_of_sizes_about", s(&human(sum / 1024))),
        ("homes", arr(home_rows)),
        ("images", arr(rows)),
        ("groups", arr(group_rows)),
        ("more_images", json::n(more as f64)),
        ("note", s(NOTE)),
    ]);
    let compared = Compared {
        images,
        own,
        partial,
        search_cut: cut,
    };
    (v, compared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Three images: 0 and 1 are clones that diverged, 2 is apart. Alone, group and union figures, by hand.
    #[test]
    fn shared_blocks_come_back_only_with_the_whole_group() {
        let maps = [
            merge(vec![(100, 200), (0, 100), (500, 510)]),
            merge(vec![(50, 200), (600, 640)]),
            merge(vec![(1000, 1007)]),
        ];
        assert_eq!(maps[0], [(0, 200), (500, 510)], "touching ranges join");
        let own = owners(&maps);
        assert_eq!(own[&0b011], 150);
        assert_eq!(frees(&own, 0b001), 60);
        assert_eq!(frees(&own, 0b010), 40);
        assert_eq!(frees(&own, 0b100), 7);
        assert_eq!(frees(&own, 0b011), 250);
        assert_eq!(own.values().sum::<u64>(), 257);
        assert_eq!(groups(&own, 3, 100), [0b011]);
        // Negative control: under the floor, no group.
        assert!(groups(&own, 3, 151).is_empty());
    }

    #[test]
    fn images_that_share_through_another_are_one_group_and_overlaps_in_one_file_count_once() {
        // 0-1 share, 1-2 share, 0-2 do not; 3 maps one block twice.
        let maps = [
            merge(vec![(0, 10)]),
            merge(vec![(5, 25)]),
            merge(vec![(20, 30)]),
            merge(vec![(50, 60), (50, 60), (55, 58)]),
        ];
        let own = owners(&maps);
        assert_eq!(groups(&own, 4, 1), [0b0111]);
        assert_eq!(frees(&own, 0b1000), 10);
        assert_eq!(frees(&own, 0b0111), 30);
        // The highest bit works (the image cap).
        let many: Vec<Vec<Range>> = (0..IMAGE_CAP as u64).map(|i| vec![(i, i + 2)]).collect();
        let own = owners(&many);
        assert_eq!(own.values().sum::<u64>(), IMAGE_CAP as u64 + 1);
        assert_eq!(groups(&own, IMAGE_CAP, 1), [u128::MAX]);
    }

    /// Real files on the real volume: a clone (`cp -c`) that diverged, in a tart home outside `~/.tart`.
    #[test]
    fn a_diverged_clone_in_another_tart_home_is_found_and_measured() {
        let home = std::env::temp_dir().join(format!("bh-vmdisk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let vms = home.join("lab/tart-home/vms");
        for d in ["base", "clone", "not-a-vm"] {
            fs::create_dir_all(vms.join(d)).unwrap();
        }
        // Protected folders are not searched, a folder with no proof is no image.
        fs::create_dir_all(home.join("Documents/tart/vms/x")).unwrap();
        for f in ["config.json", "disk.img"] {
            fs::write(home.join("Documents/tart/vms/x").join(f), "x").unwrap();
        }
        fs::write(vms.join("not-a-vm/disk.img"), "x").unwrap();
        let home = fs::canonicalize(&home).unwrap();
        let vms = home.join("lab/tart-home/vms");
        const MB: usize = 1 << 20;
        let img = vms.join("base/disk.img");
        let noise: Vec<u8> = (0..80 * MB).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&img, &noise).unwrap();
        for d in ["base", "clone"] {
            fs::write(vms.join(d).join("config.json"), "{}").unwrap();
        }
        let st = Command::new("/bin/cp")
            .arg("-c")
            .args([&img, &vms.join("clone/disk.img")])
            .status()
            .unwrap();
        assert!(st.success());
        {
            use std::os::unix::fs::FileExt;
            let f = fs::OpenOptions::new()
                .write(true)
                .open(vms.join("clone/disk.img"))
                .unwrap();
            f.write_all_at(&vec![9u8; 4 * MB], 0).unwrap();
            f.sync_all().unwrap();
            fs::File::open(&img).unwrap().sync_all().unwrap();
        }
        let fence = Fence::new(&home, &[]);
        let (v, known) = report(&home, &[], &fence, Instant::now() + Duration::from_secs(60));
        let imgs = v.field("images").and_then(Value::as_arr).unwrap();
        let near = |x: Option<f64>, mb: f64| (x.unwrap() / 1024.0 - mb).abs() < 1.0;
        assert_eq!((imgs.len(), known.images.len()), (2, 2), "{v:?}");
        assert!(near(Some(known.frees_in(&vms) as f64), 84.0));
        assert!(near(Some(known.frees_in(&vms.join("base")) as f64), 4.0));
        assert!(!known.any_in(&home.join("Documents")));
        // A walk of `clone` alone counted 80 MB of images; the blocks of all are 84.
        let (walked, blocks) = (known.walked_in(&vms.join("clone")), known.physical());
        assert!(near(Some(walked as f64), 80.0) && near(Some(blocks as f64), 84.0));
        for i in imgs {
            assert!(near(i.num_of("mapped_kb"), 80.0), "{i:?}");
            assert!(near(i.num_of("alone_kb"), 4.0), "{i:?}");
        }
        assert!(near(v.num_of("physical_kb"), 84.0), "{v:?}");
        assert!(near(v.num_of("sum_of_sizes_kb"), 160.0), "{v:?}");
        let g = &v.field("groups").and_then(Value::as_arr).unwrap()[0];
        assert!(near(g.num_of("frees_kb"), 84.0) && near(g.num_of("shared_kb"), 76.0));
        assert_eq!(v.field("partial").and_then(Value::as_bool), Some(false));
        // One map is cut: every image is marked, because a sibling's `alone_kb` is not sure any more.
        use std::os::unix::fs::PermissionsExt;
        let mode = |m| fs::set_permissions(&img, fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        let (v, _) = report(&home, &[], &fence, Instant::now() + Duration::from_secs(60));
        mode(0o644);
        for i in v.field("images").and_then(Value::as_arr).unwrap() {
            let marked = i.field("partial").and_then(Value::as_bool);
            assert_eq!(marked, Some(true), "{i:?}");
        }
        // One limit for all images together: when it is reached, the image says so.
        let end = Instant::now() + Duration::from_secs(60);
        let two = find(&home, &[], &fence).0;
        let n: usize = maps(&two, end, RANGE_CAP)
            .iter()
            .map(|m| m.ranges.len())
            .sum();
        let cut = maps(&two, end, n - 1);
        assert!(cut.iter().any(|m| m.partial), "{n}");
        assert!(cut.iter().map(|m| m.ranges.len()).sum::<usize>() < n);
        // No time: it says so, and gives no whole map.
        let m = map(&home.join("nothing"), Instant::now(), &AtomicUsize::new(9));
        assert!(m.partial && m.ranges.is_empty());
        // The owner's never-touch path holds here too.
        let never = Fence::new(&home, &["~/lab".to_string()]);
        assert!(find(&home, &[], &never).0.is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
