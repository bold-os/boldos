//! The deep sweep of the disk report (`docs/parts/disk.md`, "The deep sweep"): it looks for build output in the whole home
//! folder, not only under the code folders (`disk::CODE_ROOTS`).
//!
//! **Slow once, then cheap.** The first report sweeps. It keeps the folders that directly held build output
//! (`<state>/disk/sweep.json`), and every later call lists only those, so a new target dir beside an old one is found
//! with no walk. The next sweep comes after `EVERY_H`, or after `AGAIN_H` when the last one was cut.
//!
//! **What it never enters**: the fence, another volume, `~/Library`, hidden folders, `node_modules`, build output itself,
//! a folder whose content is only in the cloud, and, without Full Disk Access, the folders macOS asks the person about.
//!
//! The worker walks as the owner. helperd only keeps the list and hands it back: it opens none of the folders, and the
//! worker checks each one again (`listed`).

use crate::diskbase::{real_dir, Fence};
use crate::fastwalk::{self, Meta};
use crate::Ctx;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

/// How long a whole sweep holds, in hours.
const EVERY_H: i64 = 7 * 24;
/// How long to wait after a sweep that was cut.
const AGAIN_H: i64 = 24;
const HOUR_MS: i64 = 3_600_000;
/// The most folders one sweep enters, and how deep.
const DIR_CAP: usize = 3_000_000;
const DEPTH: usize = 16;
/// The most folders kept, and the most bytes of their paths: they travel in the worker's argv.
const KEEP_CAP: usize = 2_000;
const KEEP_BYTES: usize = 200_000;
/// `SF_DATALESS` (`sys/stat.h`): the content is only in the cloud, and a read would fetch it.
const DATALESS: u32 = 0x4000_0000;

/// What a worker is told: the folders to list, and whether to sweep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    pub deep: bool,
    pub dirs: Vec<PathBuf>,
}

impl Ask {
    pub fn to_json(&self) -> Value {
        let dirs = self.dirs.iter().map(|d| s(&d.to_string_lossy()));
        obj(vec![("deep", b(self.deep)), ("dirs", arr(dirs.collect()))])
    }

    pub fn from_json(v: &Value) -> Option<Ask> {
        Some(Ask {
            deep: v.field("deep")?.as_bool()?,
            dirs: v
                .field("dirs")?
                .as_arr()?
                .iter()
                .map(|d| d.as_str().map(PathBuf::from))
                .collect::<Option<_>>()?,
        })
    }
}

/// What a folder (its path and its name) is as build output, or None.
pub type Is<'a, T> = &'a (dyn Fn(&Path, &str) -> Option<T> + Sync);

/// What a sweep did.
#[derive(Debug)]
pub struct Swept<T> {
    /// The build output, in the order of its paths.
    pub found: Vec<(PathBuf, T)>,
    /// The folders that directly hold build output.
    pub dirs: BTreeSet<PathBuf>,
    pub entered: usize,
    /// Why it stopped early.
    pub cut: Option<String>,
}

/// The folders in `dir` that a search may look at: real ones on the home's volume, not fenced, not `.git`.
fn folders(dir: &Path, fence: &Fence) -> Vec<(PathBuf, String, Meta)> {
    fastwalk::list(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|(n, m)| m.dir && n != ".git" && fence.on_volume(m.dev))
        .map(|(n, m)| (dir.join(&n), n.to_string_lossy().into_owned(), m))
        .filter(|(p, ..)| !fence.fenced_name(p))
        .collect()
}

/// Sweep `home`. `closed`: the folders not to open (`homedirs::closed`). It stops at `until`.
pub fn walk<T: Send>(
    home: &Path,
    fence: &Fence,
    closed: &[PathBuf],
    until: Option<Instant>,
    is: Is<T>,
) -> Swept<T> {
    let library = home.join("Library");
    let entered = AtomicUsize::new(0);
    let (late, full) = (AtomicBool::new(false), AtomicBool::new(false));
    let start = vec![(home.to_path_buf(), 0usize)];
    let parts = fastwalk::each(start, |found: &mut Vec<_>, (dir, depth), more| {
        if until.is_some_and(|t| Instant::now() > t) {
            late.store(true, Relaxed);
            return;
        }
        if entered.fetch_add(1, Relaxed) >= DIR_CAP {
            entered.fetch_sub(1, Relaxed);
            full.store(true, Relaxed);
            return;
        }
        for (path, name, m) in folders(&dir, fence) {
            if path == library || closed.contains(&path) || m.flags & DATALESS != 0 {
                continue;
            }
            if let Some(x) = is(&path, &name) {
                found.push((path, x));
            } else if !name.starts_with('.') && name != "node_modules" && depth < DEPTH {
                more.push((path, depth + 1));
            }
        }
    });
    let mut found: Vec<(PathBuf, T)> = parts.into_iter().flatten().collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let dir_of = |(p, _): &(PathBuf, T)| p.parent().map(Path::to_path_buf);
    Swept {
        dirs: found.iter().filter_map(dir_of).collect(),
        found,
        entered: entered.into_inner(),
        cut: if late.into_inner() {
            Some("the deep sweep ran out of time".into())
        } else if full.into_inner() {
            Some(format!("the deep sweep stopped after {DIR_CAP} folders"))
        } else {
            None
        },
    }
}

/// Look again in the kept folders, without going deeper. A folder that is gone, is fenced, or is reached through a link
/// now is left out.
pub fn listed<T>(home: &Path, fence: &Fence, dirs: &[PathBuf], is: Is<T>) -> Vec<(PathBuf, T)> {
    dirs.iter()
        .filter(|d| {
            let same = d.starts_with(home) && fs::canonicalize(d).is_ok_and(|real| real == **d);
            same && real_dir(d).is_some() && fence.allows(d)
        })
        .flat_map(|d| folders(d, fence))
        .filter_map(|(path, name, _)| is(&path, &name).map(|x| (path, x)))
        .collect()
}

// ── helperd's side: the kept list ──────────────────────────────────────────────────────────────

/// The last sweep (`<state>/disk/sweep.json`, mode 0600: it holds names from the home folder).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kept {
    pub at_ms: i64,
    /// The never-touch list it was made under, as a key.
    pub never: String,
    pub whole: bool,
    pub dirs: Vec<PathBuf>,
}

fn path(ctx: &Ctx) -> PathBuf {
    ctx.dir("disk").join("sweep.json")
}

/// The kept sweep. One that cannot be read is none: the next report sweeps again.
pub fn kept(ctx: &Ctx) -> Option<Kept> {
    let v = crate::store::read_json(&path(ctx))?;
    Some(Kept {
        at_ms: v.num_of("at_ms")? as i64,
        never: v.str_of("never_touch")?,
        whole: v.field("whole")?.as_bool()?,
        dirs: Ask::from_json(&obj(vec![
            ("deep", b(false)),
            ("dirs", v.field("dirs")?.clone()),
        ]))?
        .dirs,
    })
}

/// Must the next report sweep: never done, too long ago, a clock that went back, or another never-touch list.
pub fn due(k: Option<&Kept>, never: &str, now: i64) -> bool {
    let Some(k) = k else { return true };
    let hold = if k.whole { EVERY_H } else { AGAIN_H };
    k.never != never || !(0..hold * HOUR_MS).contains(&(now - k.at_ms))
}

/// Keep what a report's sweep found, and leave in the report only what a reader needs. A sweep that was cut adds to the
/// folders of the one before.
pub fn keep(ctx: &Ctx, report: &mut Value, never: &str, before: Option<Kept>) {
    let Some(mut v) = report.field("sweep").cloned() else {
        return;
    };
    let ask = Ask::from_json(&v).unwrap_or_default();
    let mut at = before.as_ref().map(|k| k.at_ms);
    let mut whole = before.as_ref().is_some_and(|k| k.whole);
    if ask.deep {
        whole = v.get("cut").is_none();
        at = Some(now_ms());
        let mut dirs: BTreeSet<PathBuf> = ask.dirs.into_iter().collect();
        if !whole {
            dirs.extend(before.into_iter().flat_map(|k| k.dirs));
        }
        let mut bytes = 0;
        let dirs: Vec<Value> = dirs
            .iter()
            .map(|d| d.to_string_lossy())
            .take(KEEP_CAP)
            .take_while(|d| {
                bytes += d.len();
                bytes <= KEEP_BYTES
            })
            .map(|d| s(&d))
            .collect();
        let doc = obj(vec![
            ("v", json::n(1.0)),
            ("at_ms", json::n(at.unwrap_or(0) as f64)),
            ("never_touch", s(never)),
            ("whole", b(whole)),
            ("dirs", arr(dirs)),
        ]);
        if let Err(e) = fs::create_dir_all(ctx.dir("disk"))
            .and_then(|()| crate::store::write_json(&path(ctx), &doc, 0o600))
        {
            bold_proto::logeln!("bold-helperd: the deep sweep was not kept: {e}");
        }
    }
    if let Value::Obj(kv) = &mut v {
        kv.retain(|(k, _)| k != "dirs");
    }
    v.set("at", at.map_or(Value::Null, |t| s(&fmt_ts(t))));
    v.set("whole", b(whole));
    report.set("sweep", v);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bhsweep{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::canonicalize(&d).unwrap()
    }

    fn sweep(h: &Path, never: &[String], closed: &[PathBuf]) -> (Vec<String>, Swept<()>) {
        let target = |_: &Path, n: &str| (n == "target").then_some(());
        let r = walk(h, &Fence::new(h, never), closed, None, &target);
        let short = |p: &Path| p.strip_prefix(h).unwrap().to_string_lossy().into_owned();
        (r.found.iter().map(|(p, ())| short(p)).collect(), r)
    }

    #[test]
    fn a_sweep_finds_build_output_anywhere_but_where_it_must_not_look() {
        let h = home("walk");
        for d in [
            "rs-m5/wt/a/target/target",
            "target",
            "lab/one/two/three/four/five/six/seven/target",
            "Library/x/target",
            ".hidden/target",
            "lab/node_modules/x/target",
            "Documents/x/target",
            "secret/target",
        ] {
            fs::create_dir_all(h.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(h.join("rs-m5"), h.join("link")).unwrap();
        let (got, r) = sweep(&h, &["~/secret".into()], &[h.join("Documents")]);
        // Build output is not entered, so the target in a target is not one more.
        let want = [
            "lab/one/two/three/four/five/six/seven/target",
            "rs-m5/wt/a/target",
            "target",
        ];
        assert_eq!(got, want);
        assert!(r.cut.is_none());
        assert!(r.dirs.contains(&h) && r.dirs.contains(&h.join("rs-m5/wt/a")));
        assert_eq!(r.dirs.len(), 3);
    }

    #[test]
    fn a_sweep_with_no_time_says_it_was_cut() {
        let h = home("cut");
        let past = Instant::now() - std::time::Duration::from_secs(1);
        let r = walk(
            &h,
            &Fence::new(&h, &[]),
            &[],
            Some(past),
            &|_, _| None::<()>,
        );
        assert!(r.cut.is_some() && r.entered == 0);
    }

    #[test]
    fn a_kept_folder_shows_a_new_neighbour_and_never_through_a_link() {
        let h = home("listed");
        fs::create_dir_all(h.join("rs/t/new")).unwrap();
        fs::create_dir_all(h.join("other/deep")).unwrap();
        std::os::unix::fs::symlink(h.join("other"), h.join("swapped")).unwrap();
        let dirs = [
            h.join("rs/t"),
            h.join("swapped"),
            h.join("gone"),
            PathBuf::from("/private/tmp"),
        ];
        let got = listed(&h, &Fence::new(&h, &[]), &dirs, &|_, _| Some(()));
        assert_eq!(got, [(h.join("rs/t/new"), ())]);
    }

    #[test]
    fn a_sweep_is_due_at_first_then_weekly_and_sooner_after_a_cut_one() {
        let k = |whole: bool| Kept {
            at_ms: 1_000 * HOUR_MS,
            never: "n".into(),
            whole,
            dirs: vec![],
        };
        let at = |h: i64| (1_000 + h) * HOUR_MS;
        assert!(due(None, "n", at(0)));
        assert!(!due(Some(&k(true)), "n", at(EVERY_H - 1)));
        assert!(due(Some(&k(true)), "n", at(EVERY_H)));
        assert!(!due(Some(&k(false)), "n", at(AGAIN_H - 1)));
        assert!(due(Some(&k(false)), "n", at(AGAIN_H)));
        assert!(due(Some(&k(true)), "other", at(1)), "the fence changed");
        assert!(due(Some(&k(true)), "n", at(-1)), "the clock went back");
    }
}
