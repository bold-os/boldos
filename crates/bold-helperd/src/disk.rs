//! R1.4 disk (`docs/parts/disk.md`): the size report (`disk`) and the cleanup (`disk.clean`).
//!
//! The owner's files are read and deleted as the owner, never as root: helperd runs its own binary with
//! `--disk-worker` under the owner's uid and primary gid (`run_worker`), with a clean environment. The worker scans
//! a fixed set of places under the owner's home folder (build output, caches, simulators, git worktrees, VM disks),
//! gives each a `place` id and a `class`, and sizes it. A place id is never a path: the worker finds the path again
//! from the id on every call. Test mode runs the same code in-process (test mode never switches uid), on a home
//! folder under the state directory, never the real one.
//!
//! Floor rule 4: `disk.clean` deletes a regenerable class freely. Any other class rises to Tier 2 (asked), unless
//! the owner's preference `cleanup.<class>` is `free`. Worktree classes are report only. Every
//! delete is recorded in `<state>/disk/deletes.jsonl` before it starts (`intent`) and after (`deleted`, `kept` or
//! `failed`), with the place, the path, the size, the class and the rule.
//!
//! What keeps a delete safe (prior art: a study of a cleanup toolkit, ideas only; `docs/parts/disk.md`):
//! - The fence: what the owner never lets BoldOS touch, and what a mark keeps, stays also inside a place that goes
//!   (`Fence::spares`), and the plan says so.
//! - Named parts only: `target/`, `node_modules/`, `Build` and `Index.noindex` inside a DerivedData project (never
//!   `SourcePackages`), the entries inside a cache folder. Never a project folder.
//! - A veto, checked in the plan and again right before the delete: git data inside (a `.git` entry), git data
//!   above a fixed place (below home), another volume mounted inside, or a folder that could not be read: keep.
//! - Idle: the newest mtime inside must be 72 hours old or more (`IDLE_HOURS`); cache entries are judged one by one.
//! - In use: a process argument (`ps`) or an open file (`lsof`) names the path: keep. A `ps` or `lsof` that fails
//!   keeps everything.
//! - No symbolic link is followed (`DirEntry::metadata`, `remove_dir_all`), and no walk crosses to another volume.
//!
//! Sizes are about. They count allocated blocks once per file (hard links once), and APFS clones count once per
//! copy. The space a cleanup freed is also measured on the volume (`statvfs` before and after): a local snapshot can
//! hold deleted blocks for a while, so that number can be lower.

use crate::diskbase::{
    human, idle_for, mtime, name_of, place_id, quiet, real_dir, regular, size_of, size_seen, Fence,
    Seen, Size, IDLE_HOURS, TOOL_LIMIT,
};
use crate::exec;
use crate::fastwalk;
use crate::markfile::Mark;
use crate::policy::Proof;
use crate::sweep;
use crate::Ctx;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms, now_s};
use bold_proto::{Envelope, ExitCode};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// One cleanup class. `regenerable`: a build, a download or the tool itself makes it again. `report_only`:
/// `disk.clean` never deletes it.
pub struct ClassDef {
    pub id: &'static str,
    pub regenerable: bool,
    pub report_only: bool,
    pub what: &'static str,
}

const fn class_def(
    id: &'static str,
    regenerable: bool,
    report_only: bool,
    what: &'static str,
) -> ClassDef {
    ClassDef {
        id,
        regenerable,
        report_only,
        what,
    }
}

/// The cleanup classes, in report order.
pub const CLASSES: &[ClassDef] = &[
    class_def(
        "build-output",
        true,
        false,
        "build output: cargo target dirs (found by proof: cargo's cache tag and markers, any name), node_modules/ \
         beside a package.json, Build and Index.noindex in Xcode DerivedData (never SourcePackages)",
    ),
    class_def(
        "caches",
        true,
        false,
        "caches: ~/Library/Caches (not com.apple.*), the known cache folders in ~/.cache, the npm and pnpm stores, \
         Xcode device support",
    ),
    class_def(
        "models",
        false,
        false,
        "downloaded AI models (Hugging Face, Ollama, LM Studio): a new download can take hours, so each delete is \
         asked",
    ),
    class_def(
        "simulators",
        true,
        false,
        "the simulator caches, and the simulators that boldos sim run left behind (deleted by UDID); other \
         simulators are report only",
    ),
    class_def(
        "worktree-stale",
        true,
        true,
        "git worktrees idle 14 days or more, pushed and clean: report only",
    ),
    class_def(
        "worktree-active",
        false,
        true,
        "git worktrees used in the last 14 days, or locked: report only",
    ),
    class_def(
        "worktree-unpushed",
        false,
        true,
        "git worktrees with commits on no remote or uncommitted changes, or git could not tell: report only",
    ),
    class_def(
        "tagged-unknown",
        false,
        true,
        "folders with a cache directory tag (CACHEDIR.TAG) from a tool BoldOS does not know: report only, the spec \
         calls a tag a hint",
    ),
    class_def(
        "vm-disk",
        false,
        false,
        "virtual machine disks (tart, Parallels, VirtualBox, Lima, Colima)",
    ),
    class_def(
        crate::tempfam::CLASS,
        false,
        true,
        "the owner's entries in the per-user temp and cache folders and in /private/tmp, by name family (`temp`): \
         report only",
    ),
];

pub fn class(id: &str) -> Option<&'static ClassDef> {
    CLASSES.iter().find(|c| c.id == id)
}

/// The lock a cleanup holds: one cleanup at a time, and no other change waits for it.
/// A worktree idle this long, clean and pushed, is stale.
pub const STALE_DAYS: u64 = 14;
/// The worker's own floor: whatever idle rule a caller sends, nothing used in the last hour is deleted (a dir that a
/// delete renamed aside, `cargo_target::REAP_MARK`, has none: it is BoldOS's own leftover).
pub const MIN_IDLE_HOURS: u64 = 1;
/// The most places a report lists (the largest first); the class totals count all.
pub const LIST_CAP: usize = 300;
/// The time a report may spend sizing; after it, the rest is not sized and the report says `complete: false`.
pub const BUDGET: Duration = Duration::from_secs(14 * 60);
/// The part of `BUDGET` the temp folders may take.
const TEMP_BUDGET: Duration = Duration::from_secs(4 * 60);
/// The part of `BUDGET` the block maps of the VM images may take.
const VM_BUDGET: Duration = Duration::from_secs(90);
/// The part of `BUDGET` the search for places and the git checks of the worktrees may take, so the sizes get the rest.
const SCAN_BUDGET: Duration = Duration::from_secs(4 * 60);
/// The part of `BUDGET` the deep sweep may take, and the time of a whole report that has one (the client waits 30 minutes).
const SWEEP_BUDGET: Duration = Duration::from_secs(5 * 60);
const DEEP_REPORT: Duration = Duration::from_secs(22 * 60);
/// The folders under home that are searched for build output and git repositories, and how deep.
pub const CODE_ROOTS: &[&str] = &[
    "git",
    "src",
    "code",
    "dev",
    "Developer",
    "Projects",
    "repos",
    "work",
    // `build.build-dir = "{cargo-cache-home}/build/{workspace-path-hash}"` puts cargo build dirs here (cargo 1.91+).
    ".cargo/build",
];
const CODE_DEPTH: usize = 6;
const DIR_CAP: usize = 50_000;
const WORKER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// When a worker is killed: a report's own time, and then at least a minute (a twelfth of a longer time, because that
/// worker is throttled) to end its last check and write what it has.
fn worker_limit(budget: Duration) -> Duration {
    WORKER_TIMEOUT.max(budget + (WORKER_TIMEOUT - BUDGET).max(budget / 12))
}

/// What a cleanup of a place does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// The place is itself a named regenerable part (`target/`, `node_modules/`, a cache store, a VM folder).
    RemoveDir,
    /// Remove each idle entry inside, keep the folder. `skip_apple`: keep `com.apple.*` entries.
    RemoveContents { skip_apple: bool },
    /// In each folder inside, remove only these named parts (DerivedData: `Build`, `Index.noindex`).
    RemoveNamed { parts: &'static [&'static str] },
    /// A simulator that `boldos sim run` created, recorded and left behind (`bold_proto::sim`, `docs/parts/sim.md`): only
    /// `xcrun simctl delete <UDID>` through the record's guard, never a file delete.
    SimDelete { udid: String },
    /// A cargo target or build dir, proved (`cargo_target::proof`): deleted with its locks held, renamed aside first,
    /// or only its `incremental/` dirs (the `incremental` step).
    Cargo,
    /// A cache that its own tool prunes (`NATIVE`): the tool's prune command runs, as the owner.
    Native { tool: &'static str },
    /// One Xcode DerivedData project (a folder with Xcode's `info.plist`): only its `Build` and `Index.noindex` go,
    /// never `SourcePackages`. Listed only for the automatic cleanup and for a `derived-` place asked by id
    /// (`derived_projects`), so the report and a whole-class clean count DerivedData once.
    Derived,
    /// Never deleted by `disk.clean`.
    ReportOnly,
}

#[derive(Clone, Debug)]
pub struct Place {
    pub id: String,
    pub class: &'static str,
    pub path: PathBuf,
    pub act: Act,
    pub note: String,
    /// A fixed place (not found under a code root): git data above it, below home, vetoes a delete.
    pub fixed: bool,
    /// More facts for the report (a worktree's `unpushed` and `uncommitted`: yes, no or unknown).
    pub extra: Vec<(&'static str, String)>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub places: Vec<Place>,
    pub skipped: Vec<String>,
    /// The search of the code roots stopped at `DIR_CAP`: a place may be missing.
    pub cut: bool,
}

impl Scan {
    /// Drop the places the fence refuses, with one `skipped` line each.
    fn keep_inside(&mut self, fence: &Fence) {
        let mut out = Vec::new();
        for p in std::mem::take(&mut self.places) {
            if fence.allows(&p.path) {
                out.push(p);
            } else if fence.fenced_name(&p.path) {
                self.skipped.push(format!(
                    "{}: left out, never touched (disk.never-touch or /Volumes)",
                    p.path.display()
                ));
            } else {
                self.skipped.push(format!(
                    "{}: left out, on another volume than the home folder",
                    p.path.display()
                ));
            }
        }
        self.places = out;
    }
}

// ── sizes and the veto walk ────────────────────────────────────────────────────────────────────

/// Why a walked folder must be kept, or None. Unreadable means keep.
fn veto(z: &Size) -> Option<&'static str> {
    if z.git {
        Some("it holds git data")
    } else if z.other_volume {
        Some("another volume is mounted inside")
    } else if z.partial {
        Some("it could not be read in full, so it is kept")
    } else {
        None
    }
}

/// Git data above a fixed place, below home (a cache folder inside someone's repository).
fn git_above(path: &Path, home: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|a| *a != home && a.starts_with(home))
        .any(|a| fs::symlink_metadata(a.join(".git")).is_ok())
}

fn idle_ok(last_used: u64, now: u64) -> bool {
    idle_for(last_used, now, IDLE_HOURS * 3600)
}

/// The free space of the volume that holds `path`, in KiB (`statvfs`).
pub fn free_kb(path: &Path) -> Option<u64> {
    let v = nix::sys::statvfs::statvfs(path).ok()?;
    Some((v.blocks_available() as u64).saturating_mul(v.fragment_size() as u64) / 1024)
}

// ── the scan ───────────────────────────────────────────────────────────────────────────────────

fn place(id: String, class: &'static str, path: PathBuf, act: Act, note: &str) -> Place {
    Place {
        id,
        class,
        path,
        act,
        note: note.to_string(),
        fixed: false,
        extra: Vec::new(),
    }
}

const DERIVED_PARTS: &[&str] = &["Build", "Index.noindex"];
const DERIVED_ROOT: &str = "Library/Developer/Xcode/DerivedData";

/// The DerivedData projects under home: each folder of `DerivedData` with Xcode's `info.plist` (so not
/// `ModuleCache.noindex` or `SymbolCache.noindex`), as a `derived-` place.
pub fn derived_projects(home: &Path, places: &mut Vec<Place>) {
    let root = home.join(DERIVED_ROOT);
    if real_dir(&root).is_none() {
        return;
    }
    for e in fs::read_dir(&root).into_iter().flatten().flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if real_dir(&path).is_none() || !regular(&path.join("info.plist")) {
            continue;
        }
        let mut p = place(
            place_id("derived", &name, &path),
            "build-output",
            path,
            Act::Derived,
            "an Xcode DerivedData project: cleanup removes its Build and Index.noindex",
        );
        p.fixed = true;
        places.push(p);
    }
}

/// When Xcode last used a DerivedData project: the newest mtime of the folder, its `info.plist`, its parts and their
/// first level, and `Logs/Build`. Never atime.
pub fn derived_last_used(dir: &Path) -> u64 {
    let mut t = mtime(dir).max(mtime(&dir.join("info.plist")));
    t = t.max(mtime(&dir.join("Logs/Build")));
    for part in DERIVED_PARTS {
        let x = dir.join(part);
        t = t.max(mtime(&x));
        for e in fs::read_dir(&x).into_iter().flatten().flatten() {
            t = t.max(mtime(&e.path()));
        }
    }
    t
}

/// The text of an XML element without its escapes (`&amp;` last: what it gives is not an escape).
fn xml_text(t: &str) -> String {
    t.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Why a DerivedData project's workspace is gone: its `info.plist` (XML) names a `WorkspacePath` under home that no
/// longer exists. None when it exists, is outside home (another volume may be away), or cannot be read.
pub fn derived_orphan(dir: &Path, home: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join("info.plist")).ok()?;
    let at = text.find("<key>WorkspacePath</key>")?;
    let rest = &text[at..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")?;
    let ws = PathBuf::from(xml_text(&rest[start..start + end]));
    (ws.starts_with(home) && fs::symlink_metadata(&ws).is_err())
        .then(|| format!("its workspace {} is gone", ws.display()))
}

/// The folders in `~/.cache` that are caches: each is its own `caches` place (`dot-cache-<name>`). The rest of
/// `~/.cache` is left alone: tools keep state there too (session managers, chat apps, keys), and model folders
/// (`huggingface`, `lm-studio`, `torch`) are the `models` class or nothing.
pub const DOT_CACHE_PARTS: &[&str] = &[
    "pip",
    "uv",
    "pypoetry",
    "pre-commit",
    "go-build",
    "golangci-lint",
    "node-gyp",
    "yarn",
    "deno",
    "sccache",
    "ccache",
    "electron",
    "electron-builder",
    "puppeteer",
    "typescript",
];

/// A cache whose own tool prunes it. Only a person starts such a prune: no automatic pass does (`cleanplan::accepts`), a
/// clean of the whole class leaves it, and `disk.clean --place` asks (`person_only`). With `runs` false BoldOS only
/// shows the command.
pub struct Native {
    pub tool: &'static str,
    /// The place id: a fixed place with the same folder keeps its own.
    pub id: &'static str,
    /// The cache folder, under home (sized for the report, measured before and after).
    pub rel: &'static str,
    /// Where the tool may be: absolute, or `~/` for under the owner's home. The first regular file (or link) wins.
    pub exes: &'static [&'static str],
    /// The command as a person types it.
    pub command: &'static str,
    /// What it removes, in words, with what is known of a dry run.
    pub what: &'static str,
    /// BoldOS can run it. False: it is only shown.
    pub runs: bool,
    /// The arguments with which the tool says where its cache is (its config can move it). Empty: only the
    /// environment can, and the worker gives it a clean one.
    pub dir: &'static [&'static str],
    /// The programs that use the cache: it does not run beside one of them.
    pub busy: &'static [&'static str],
}

/// The native prunes. Not here on purpose: `go clean -modcache`, `docker system prune` (volumes), `tart prune
/// --entries vms`, `simctl delete` (app state), `hf cache rm` (models): report only or asked, never a tool's prune.
pub const NATIVE: &[Native] = &[
    // Shown only: it works on all of Homebrew, not on this folder, and Homebrew has no command for the downloads alone.
    Native {
        tool: "brew",
        id: "native-brew",
        rel: "Library/Caches/Homebrew",
        exes: &["/opt/homebrew/bin/brew", "/usr/local/bin/brew"],
        command: "HOMEBREW_NO_AUTOREMOVE=1 brew cleanup --prune=30",
        what: "downloads older than 30 days, and the old versions of installed formulae: those go for good, because \
               Homebrew normally cannot install an old version again. Add --dry-run to see the list",
        runs: false,
        dir: &[],
        busy: &[],
    },
    Native {
        tool: "uv",
        id: "dot-cache-uv",
        rel: ".cache/uv",
        exes: &["~/.local/bin/uv", "~/.cargo/bin/uv", "/opt/homebrew/bin/uv", "/usr/local/bin/uv"],
        command: "uv cache prune",
        what: "cached environments, and cache entries that nothing points to. uv has no dry run",
        runs: true,
        dir: &["cache", "dir"],
        busy: &["uv", "uvx"],
    },
    // Shown only: it runs under the owner's own node, which the worker does not know, and it can empty the store.
    Native {
        tool: "pnpm",
        id: "pnpm-store",
        rel: "Library/pnpm/store",
        exes: &["~/Library/pnpm/pnpm", "/opt/homebrew/bin/pnpm", "/usr/local/bin/pnpm"],
        command: "pnpm store prune",
        what: "packages that no project has a hard link to. Projects made with APFS clones have none, so it can empty \
               the whole store; the next install downloads the packages again. pnpm has no dry run",
        runs: false,
        dir: &[],
        busy: &[],
    },
    Native {
        tool: "go",
        id: "native-go",
        rel: "Library/Caches/go-build",
        exes: &["/opt/homebrew/bin/go", "/usr/local/go/bin/go", "/usr/local/bin/go"],
        command: "go clean -cache",
        what: "the whole build cache, used or not (go builds it again; the module cache stays). Its dry run (-n) only \
               lists the whole cache",
        runs: true,
        dir: &["env", "GOCACHE"],
        busy: &["go", "gopls"],
    },
    Native {
        tool: "tart",
        id: "native-tart",
        rel: ".tart/cache",
        exes: &["/opt/homebrew/bin/tart", "/usr/local/bin/tart"],
        command: "tart prune --entries caches --older-than 7",
        what: "pulled images and .ipsw files not opened for 7 days, also a base image you still clone (never a VM). A \
               removed image comes back only by a new download, if its registry still has it. tart has no dry run",
        runs: true,
        dir: &[],
        busy: &["tart"],
    },
];

impl Native {
    /// What a proposal, the report and a record say: how a person starts it, and what goes.
    pub fn text(&self) -> String {
        let how = if self.runs {
            format!("boldos disk clean caches --place {}", self.id)
        } else {
            "BoldOS only shows it, run it yourself".to_string()
        };
        format!(
            "only a person starts {} ({how}): {}",
            self.command, self.what
        )
    }
}

/// The tool's executable for the owner, or None. An absolute path is looked for under `root` (`Work::tool_root`: `/`
/// on a Mac, a folder of fakes in test mode); an empty root finds none, so a worker that was not given one never
/// runs a tool (a test on a developer's Mac never runs its real `brew`).
pub fn native_exe(n: &Native, home: &Path, root: &Path) -> Option<PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    n.exes
        .iter()
        .map(|e| match e.strip_prefix("~/") {
            Some(r) => home.join(r),
            None => root.join(e.trim_start_matches('/')),
        })
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
}

fn native(tool: &str) -> Option<&'static Native> {
    NATIVE.iter().find(|n| n.tool == tool)
}

/// Is `id` the place of a native prune that BoldOS can run? `disk.clean` then asks, also in a class that goes free (and
/// also when the tool is gone and the place is a plain folder: helperd does not look in the owner's home).
pub fn person_only(id: &str) -> bool {
    NATIVE.iter().any(|n| n.runs && n.id == id)
}

/// The end of a tool's output, for a record every user can read: the last line, without a word that has a path in it,
/// 160 characters at most.
fn tool_says(text: &str) -> String {
    let last = text.lines().rev().find(|l| !l.trim().is_empty());
    let words = last.unwrap_or_default().split_whitespace();
    let words = words.map(|w| if w.contains('/') { "<path>" } else { w });
    let line = words.collect::<Vec<_>>().join(" ");
    line.chars().filter(|c| !c.is_control()).take(160).collect()
}

/// Run `n`'s prune of the place `p`, which `judge` let go, as the caller (the owner). Err((true, why)): it must not run
/// now; Err((false, why)): it failed. Ok: the end of its output.
fn native_prune(
    n: &Native,
    p: &Place,
    home: &Path,
    w: &Work,
    in_use_now: InUse,
) -> Result<String, (bool, String)> {
    let kept = |why: String| (true, why);
    let exe = native_exe(n, home, &w.tool_root)
        .ok_or_else(|| kept(format!("{} is not installed any more", n.tool)))?;
    let run = |args: &[&str], limit| {
        let mut c = Command::new(&exe);
        // In the owner's home folder: helperd's own is `/`, where a tool cannot write.
        c.args(args)
            .current_dir(home)
            .env_clear()
            .env("PATH", NATIVE_PATH)
            .env("HOME", home);
        let opts = exec::Opts {
            cap: 64 << 10,
            ..exec::Opts::default()
        };
        // Not `exec::run_with`: it goes to `/`.
        bold_proto::exec::run(c, limit, opts)
    };
    // The folder the tool would work on: the one BoldOS sized and fenced, by its real path, or it does not run.
    let target = if n.dir.is_empty() {
        p.path.clone()
    } else {
        let o = run(n.dir, TOOL_LIMIT);
        if !o.success() {
            return Err(kept(format!("{} does not say where its cache is", n.tool)));
        }
        PathBuf::from(o.stdout.trim())
    };
    if fs::canonicalize(&target).ok().as_deref() != Some(p.path.as_path()) {
        return Err(kept(format!("{} has its cache in another folder", n.tool)));
    }
    // The last thing before the run.
    let list = in_use_now().map_err(|e| kept(format!("{e}: cannot tell what is in use")))?;
    let runs = |b: &&&str| {
        list.iter()
            .filter_map(|l| l.strip_prefix(RUNS))
            .any(|exe| name_of(Path::new(exe)) == **b)
    };
    if let Some(b) = n.busy.iter().find(runs) {
        return Err(kept(format!("{b} is running")));
    }
    if in_use(&list, &p.path) {
        return Err(kept("a program has a file in it open".into()));
    }
    let args: Vec<&str> = n.command.split(' ').skip(1).collect();
    let o = run(&args, NATIVE_LIMIT);
    let said = tool_says(if o.success() && !o.stdout.trim().is_empty() {
        &o.stdout
    } else {
        &o.stderr
    });
    if o.success() {
        Ok(said)
    } else {
        Err((false, format!("{} failed ({}): {said}", n.command, o.why())))
    }
}

/// The native prunes: a fixed place with the same folder takes the tool's prune as its act; a folder that is no place
/// yet becomes `native-<tool>` (class `caches`). Only when the tool and its folder exist.
fn natives(home: &Path, root: &Path, places: &mut Vec<Place>) {
    for n in NATIVE {
        let path = home.join(n.rel);
        if real_dir(&path).is_none() || native_exe(n, home, root).is_none() {
            continue;
        }
        let act = Act::Native { tool: n.tool };
        if let Some(p) = places.iter_mut().find(|p| p.path == path) {
            p.act = act;
            p.note = n.text();
        } else {
            places.push(Place {
                fixed: true,
                ..place(n.id.to_string(), "caches", path, act, &n.text())
            });
        }
    }
}

/// The fixed places under home: (id, class, path under home, act, note).
fn fixed(home: &Path) -> Vec<Place> {
    let contents = Act::RemoveContents { skip_apple: false };
    let rows: [(&str, &'static str, &str, Act, &str); 16] = [
        (
            "xcode-derived-data",
            "build-output",
            "Library/Developer/Xcode/DerivedData",
            Act::RemoveNamed {
                parts: DERIVED_PARTS,
            },
            "cleanup removes Build and Index.noindex in each project, never SourcePackages",
        ),
        (
            "library-caches",
            "caches",
            "Library/Caches",
            Act::RemoveContents { skip_apple: true },
            "cleanup removes idle entries one by one and keeps com.apple.* entries",
        ),
        (
            "hf-models",
            "models",
            ".cache/huggingface/hub",
            contents.clone(),
            "cleanup removes idle models one by one; the token beside the hub folder stays",
        ),
        (
            "ollama-models",
            "models",
            ".ollama/models",
            Act::RemoveDir,
            "Ollama's blobs are shared between models, so the folder goes as a whole or not at all",
        ),
        (
            "lm-studio-models",
            "models",
            ".lmstudio/models",
            contents.clone(),
            "",
        ),
        (
            "lm-studio-models-old",
            "models",
            ".cache/lm-studio/models",
            contents.clone(),
            "",
        ),
        ("npm-cache", "caches", ".npm/_cacache", Act::RemoveDir, ""),
        (
            "pnpm-store",
            "caches",
            "Library/pnpm/store",
            Act::RemoveDir,
            "",
        ),
        (
            "xcode-device-support",
            "caches",
            "Library/Developer/Xcode/iOS DeviceSupport",
            contents.clone(),
            "Xcode copies it again from a device on the next connection",
        ),
        (
            "simulator-caches",
            "simulators",
            "Library/Developer/CoreSimulator/Caches",
            contents.clone(),
            "",
        ),
        (
            "simulator-devices",
            "simulators",
            "Library/Developer/CoreSimulator/Devices",
            Act::ReportOnly,
            "report only, except the ones boldos sim run left behind (boldos-sim-* places): delete another \
             simulator by its full UDID in Xcode or simctl",
        ),
        ("tart-vms", "vm-disk", ".tart/vms", Act::RemoveDir, ""),
        ("parallels-vms", "vm-disk", "Parallels", Act::RemoveDir, ""),
        (
            "virtualbox-vms",
            "vm-disk",
            "VirtualBox VMs",
            Act::RemoveDir,
            "",
        ),
        ("lima-vms", "vm-disk", ".lima", Act::RemoveDir, ""),
        ("colima-vms", "vm-disk", ".colima", Act::RemoveDir, ""),
    ];
    // ~/.cache: only the folders known to be caches. Other folders there are often a tool's state (sessions, chats,
    // keys, models), so they are not places at all.
    let dot_cache = DOT_CACHE_PARTS.iter().map(|name| {
        let id = format!("dot-cache-{name}");
        (id, "caches", format!(".cache/{name}"), contents.clone(), "")
    });
    rows.into_iter()
        .map(|(id, class, rel, act, note)| (id.to_string(), class, rel.to_string(), act, note))
        .chain(dot_cache)
        .filter_map(|(id, class, rel, act, note)| {
            let path = home.join(rel);
            real_dir(&path).map(|_| Place {
                fixed: true,
                ..place(id, class, path, act, note)
            })
        })
        .collect()
}

/// The simulators `boldos sim run` recorded (`bold_proto::sim`). One whose run still holds its record is report only;
/// one whose run ended is a `simulators` place that `disk.clean` deletes by its UDID. A record that cannot be read
/// is not a place.
fn recorded_sims(home: &Path, places: &mut Vec<Place>) {
    for e in bold_proto::sim::entries(&bold_proto::sim::records_dir(home)) {
        let Some(r) = e.record.filter(|_| !e.pending) else {
            continue;
        };
        let path = home
            .join("Library/Developer/CoreSimulator/Devices")
            .join(&r.udid);
        let id = format!("boldos-sim-{}", r.udid[..8].to_ascii_lowercase());
        let (act, note) = match e.running {
            Some(false) => (
                Act::SimDelete {
                    udid: r.udid.clone(),
                },
                "a simulator boldos sim run left behind (its run ended); deleted by its UDID",
            ),
            _ => (Act::ReportOnly, "a boldos sim run is using it"),
        };
        places.push(place(id, "simulators", path, act, note));
    }
}

fn late(until: Option<Instant>) -> bool {
    until.is_some_and(|t| Instant::now() > t)
}

/// The build output that the folder `path` (named `name`) is, as a place, or None: a leftover of a delete, a cargo target
/// dir by proof, a `node_modules/` beside a `package.json`.
fn build_place(path: &Path, name: &str) -> Option<Place> {
    let dir = path.parent()?;
    let project = name_of(dir);
    let made = |kind: &str, act: Act, note: &str| {
        let id = place_id(kind, &project, path);
        place(id, "build-output", path.to_path_buf(), act, note)
    };
    if crate::cargo_target::is_reap_leftover(name) {
        let note = "a cargo target dir BoldOS renamed aside and did not finish removing";
        return Some(made("reap", Act::RemoveDir, note));
    }
    if let Some(proof) = crate::cargo_target::proof(path) {
        let mut p = made("target", Act::Cargo, "a cargo target dir");
        p.extra.push(("proof", proof.to_string()));
        return Some(p);
    }
    (name == "node_modules" && dir.join("package.json").is_file())
        .then(|| made("node-modules", Act::RemoveDir, ""))
}

/// The extra fact of a place that only the deep sweep finds.
const FOUND_BY: (&str, &str) = ("found_by", "sweep");

fn swept(p: &Place) -> bool {
    p.extra.iter().any(|(k, v)| (*k, v.as_str()) == FOUND_BY)
}

/// Add the build output outside the code roots to `sc`: in the folders an earlier sweep kept, and when `w` asks for it, by
/// a sweep of the whole home folder. The answer is what the sweep did, for the report.
fn sweep_places(home: &Path, fence: &Fence, w: &Work, sc: &mut Scan) -> Value {
    let mut have: HashSet<PathBuf> = sc.places.iter().map(|p| p.path.clone()).collect();
    let places = &mut sc.places;
    let mut take = |found: Vec<(PathBuf, Place)>| {
        for (path, mut p) in found {
            if have.insert(path) {
                p.extra.push((FOUND_BY.0, FOUND_BY.1.to_string()));
                places.push(p);
            }
        }
    };
    let mut v = sweep::Ask::default();
    let mut cut = None;
    let mut entered = 0;
    if w.sweep.deep {
        let until = Instant::now() + w.part(SWEEP_BUDGET);
        let closed = crate::homedirs::closed(home);
        let r = sweep::walk(home, fence, &closed, Some(until), &build_place);
        take(r.found);
        v.deep = true;
        v.dirs = r.dirs.into_iter().collect();
        (cut, entered) = (r.cut, r.entered);
    }
    // After a whole sweep there is nothing left to list; after one that was cut, there can be.
    if !w.sweep.deep || cut.is_some() {
        take(sweep::listed(home, fence, &w.sweep.dirs, &build_place));
    }
    let mut v = v.to_json();
    if w.sweep.deep {
        v.set("folders_entered", json::n(entered as f64));
    }
    if let Some(why) = cut {
        v.set("cut", s(&why));
        sc.skipped
            .push(format!("{why}: some build output may be missing"));
    }
    v
}

/// Build output and git repositories under the code roots. A cargo target dir counts by proof
/// (`cargo_target::proof`), whatever its name (`target`, `.state-target`, a `CARGO_TARGET_DIR`); a `node_modules/`
/// only beside a `package.json`. Neither is entered, nor is a folder with another tool's cache tag (it is a
/// `tagged-unknown` place). A hidden folder is checked for a proof or a tag but not entered; `.git` is not looked at.
/// No symbolic link is followed and no other volume entered. True when it stopped at `DIR_CAP` or at `until`.
fn discover(
    home: &Path,
    fence: &Fence,
    places: &mut Vec<Place>,
    repos: &mut Vec<PathBuf>,
    skipped: &mut Vec<String>,
    until: Option<Instant>,
) -> bool {
    let mut seen = 0usize;
    for root in CODE_ROOTS {
        let root = home.join(root);
        let Some(m) = real_dir(&root) else {
            continue;
        };
        if !fence.allows(&root) {
            skipped.push(format!(
                "{}: not searched for build output, never touched (disk.never-touch, /Volumes or another volume)",
                root.display()
            ));
            continue;
        }
        let dev = m.dev();
        let mut stack = vec![(root, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            seen += 1;
            if seen > DIR_CAP {
                skipped.push(format!(
                    "the search stopped after {DIR_CAP} folders: some build output may be missing"
                ));
                return true;
            }
            if late(until) {
                skipped.push(
                    "the search ran out of time: some build output and worktrees may be missing"
                        .to_string(),
                );
                return true;
            }
            if dir.join(".git").is_dir() {
                repos.push(dir.clone());
            }
            let Ok(rd) = fastwalk::list(&dir) else {
                continue;
            };
            for (name, m) in rd.flatten() {
                if !m.dir || m.dev != dev {
                    continue;
                }
                let path = dir.join(&name);
                let name = name_of(&path);
                if name == ".git" || fence.fenced_name(&path) {
                    continue;
                }
                if let Some(p) = build_place(&path, &name) {
                    places.push(p);
                } else if crate::cargo_target::tag(&path) == crate::cargo_target::Tag::Other {
                    let id = place_id("tagged", &name, &path);
                    places.push(place(
                        id,
                        "tagged-unknown",
                        path,
                        Act::ReportOnly,
                        "a cache tag from a tool BoldOS does not know: delete it with that tool, or by hand",
                    ));
                } else if name.starts_with('.') {
                    continue;
                } else if depth < CODE_DEPTH && name != "node_modules" {
                    stack.push((path, depth + 1));
                }
            }
        }
    }
    false
}

/// The git to run as the owner: Homebrew's, else `/usr/bin/git` when developer tools are installed (without them,
/// `/usr/bin/git` opens an install dialog instead of running).
pub fn git_exe() -> Option<PathBuf> {
    for p in ["/opt/homebrew/bin/git", "/usr/local/bin/git"] {
        if Path::new(p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    let mut c = Command::new("/usr/bin/xcode-select");
    c.arg("-p").env_clear().env("PATH", exec::PATH);
    let tools = exec::run_with(c, TOOL_LIMIT, quiet(exec::OUTPUT_CAP)).success();
    tools.then(|| PathBuf::from("/usr/bin/git"))
}

/// Run git in `dir`, as the caller (the owner), with a clean environment (no `GIT_*` from anyone), no fsmonitor
/// and no hooks, and no optional locks: a status takes no index lock beside the owner's own work.
fn git(gitx: &Path, home: &Path, dir: &Path, args: &[&str]) -> Option<String> {
    let mut c = Command::new(gitx);
    c.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-C",
    ])
    .arg(dir)
    .args(args)
    .env_clear()
    .env("PATH", exec::PATH)
    .env("HOME", home)
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_TERMINAL_PROMPT", "0");
    // A failed, cut or timed-out git is None: the caller reads that as "unknown", and an unknown is kept.
    let o = exec::run_with(c, GIT_LIMIT, quiet(CHECK_CAP));
    (o.success() && !o.cut()).then_some(o.stdout)
}

const GIT_LIMIT: Duration = Duration::from_secs(30);
const LSOF_LIMIT: Duration = Duration::from_secs(60);
/// The output cap of a check and of the worker's answer. `ps` and `lsof` list the whole Mac: a cut list could miss a file
/// in use, so a cut output is a failure.
const CHECK_CAP: u64 = 64 << 20;

/// yes, no or unknown.
fn tri(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

/// One linked worktree's class and facts. `unpushed`: commits that no remote branch holds (`git rev-list HEAD
/// --not --remotes`; a repository with no remote has every commit unpushed). `uncommitted`: `git status
/// --porcelain` lists something. Each is yes, no or unknown (git failed). Anything but two "no" is
/// `worktree-unpushed`. Idle is the newest mtime inside (the size walk), so the report fills that in.
pub fn classify_worktree(gitx: &Path, home: &Path, wt: &Path) -> (Option<u64>, Option<usize>) {
    let ahead = git(
        gitx,
        home,
        wt,
        &["rev-list", "--count", "HEAD", "--not", "--remotes"],
    )
    .and_then(|t| t.trim().parse::<u64>().ok());
    let dirty = git(gitx, home, wt, &["status", "--porcelain"]).map(|t| t.lines().count());
    (ahead, dirty)
}

/// The linked worktrees of each repository (the main worktree is never a place). All are report only. After `until` no
/// more git runs: the rest is not listed, and the scan is `cut`.
fn worktrees(home: &Path, repos: &[PathBuf], scan: &mut Scan, until: Option<Instant>) {
    if repos.is_empty() {
        return;
    }
    let Some(gitx) = git_exe() else {
        scan.skipped
            .push("no git to run (no developer tools): worktrees not checked".to_string());
        return;
    };
    let mut done: HashSet<PathBuf> = HashSet::new();
    let mut list_cut = false;
    // The place, and whether git says it is locked.
    let mut check: Vec<(Place, bool)> = Vec::new();
    for repo in repos {
        if late(until) {
            list_cut = true;
            break;
        }
        let Some(list) = git(&gitx, home, repo, &["worktree", "list", "--porcelain"]) else {
            continue;
        };
        for block in list.split("\n\n").skip(1) {
            let mut path = None;
            let (mut locked, mut prunable) = (false, false);
            for l in block.lines() {
                if let Some(p) = l.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(p));
                } else if l == "locked" || l.starts_with("locked ") {
                    locked = true;
                } else if l == "prunable" || l.starts_with("prunable ") {
                    prunable = true;
                }
            }
            let Some(wt) = path else { continue };
            if !done.insert(wt.clone()) {
                continue;
            }
            if !wt.starts_with(home) {
                scan.skipped.push(format!(
                    "worktree {} is outside the home folder: not handled",
                    wt.display()
                ));
                continue;
            }
            let id = place_id("worktree", &name_of(&wt), &wt);
            let mut p = place(id, "worktree-unpushed", wt, Act::ReportOnly, "");
            if prunable {
                p.class = "worktree-stale";
                p.note = "its folder is gone: git worktree prune drops the record".to_string();
                scan.places.push(p);
            } else {
                check.push((p, locked));
            }
        }
    }
    // Two git runs each, and hundreds of worktrees on some Macs: several at a time.
    let all = check.len();
    let parts = fastwalk::each(check, |ok: &mut Vec<Place>, (mut p, locked), _| {
        if !late(until) {
            judge_worktree(&gitx, home, &mut p, locked);
            ok.push(p);
        }
    });
    let mut places: Vec<Place> = parts.into_iter().flatten().collect();
    if list_cut || places.len() < all {
        scan.cut = true;
        scan.skipped
            .push("the git checks ran out of time: some worktrees are not listed".to_string());
    }
    places.sort_by(|a, b| a.path.cmp(&b.path));
    scan.places.append(&mut places);
}

/// Set the class, the facts and the note of the worktree `p` from what git says about it.
fn judge_worktree(gitx: &Path, home: &Path, p: &mut Place, locked: bool) {
    let (ahead, dirty) = classify_worktree(gitx, home, &p.path);
    p.extra = vec![
        ("unpushed", tri(ahead.map(|n| n > 0)).to_string()),
        ("uncommitted", tri(dirty.map(|n| n > 0)).to_string()),
    ];
    let mut why = Vec::new();
    match ahead {
        Some(0) => {}
        Some(n) => why.push(format!("{n} commit(s) on no remote")),
        None => why.push("git could not tell what is pushed".to_string()),
    }
    match dirty {
        Some(0) => {}
        Some(n) => why.push(format!("{n} uncommitted change(s)")),
        None => why.push("git could not read its status".to_string()),
    }
    if !why.is_empty() {
        p.note = why.join(", ");
    } else if locked {
        p.class = "worktree-active";
        p.note = "locked".to_string();
    } else {
        // Stale or active is decided by the newest mtime inside, in `classify_idle`.
        p.class = "worktree-stale";
        p.note = "all pushed, clean".to_string();
    }
}

/// A pushed, clean worktree used in the last `STALE_DAYS` is active, not stale. So is one that was not sized in full and
/// shows no newer change: its age is not known.
fn classify_idle(p: &mut Place, z: &Size, now: u64) {
    if p.class == "worktree-stale" && p.act == Act::ReportOnly && !p.note.contains("gone") {
        let days = now.saturating_sub(z.last_used) / 86_400;
        if days < STALE_DAYS || z.partial {
            p.class = "worktree-active";
        }
        if z.partial && days >= STALE_DAYS {
            p.note = format!("{}; not sized in full, so its age is not known", p.note);
            return;
        }
        p.note = format!("{}; newest change inside {days} day(s) ago", p.note);
    }
}

/// Every place under `home`, without sizes.
pub fn scan(home: &Path) -> Scan {
    scan_with(home, true, Path::new(""), &Fence::new(home, &[]), None)
}

/// `scan`, with the git worktrees (one `git status` each) or without them (the `auto` list, which reads its git
/// facts from files).
/// `tool_root`: where the native prunes' tools are (`native_exe`; empty: none).
/// `fence`: what no walk enters; the places it refuses are left out (`Fence::apply`).
/// `until`: when the search and the git checks stop (`Scan::cut`); None: no limit.
pub fn scan_with(
    home: &Path,
    with_worktrees: bool,
    tool_root: &Path,
    fence: &Fence,
    until: Option<Instant>,
) -> Scan {
    let mut out = Scan {
        places: fixed(home),
        ..Scan::default()
    };
    natives(home, tool_root, &mut out.places);
    recorded_sims(home, &mut out.places);
    let mut repos = Vec::new();
    out.cut = discover(
        home,
        fence,
        &mut out.places,
        &mut repos,
        &mut out.skipped,
        until,
    );
    repos.retain(|r| fence.allows(r));
    if with_worktrees {
        worktrees(home, &repos, &mut out, until);
    }
    out.keep_inside(fence);
    out
}

/// The paths a whole delete of `p` takes, each in one piece: the entries or the named parts of a place that stays itself,
/// else the place.
fn parts(p: &Place) -> std::io::Result<Vec<PathBuf>> {
    let named = |dir: &Path, names: &[&str]| -> Vec<PathBuf> {
        let all = names.iter().map(|n| dir.join(n));
        all.filter(|x| fs::symlink_metadata(x).is_ok()).collect()
    };
    Ok(match &p.act {
        Act::RemoveContents { skip_apple } => fs::read_dir(&p.path)?
            .flatten()
            .map(|e| e.path())
            .filter(|x| !(*skip_apple && name_of(x).starts_with("com.apple.")))
            .collect(),
        Act::RemoveNamed { parts } => fs::read_dir(&p.path)?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .flat_map(|e| named(&e.path(), parts))
            .collect(),
        Act::Derived => named(&p.path, DERIVED_PARTS),
        _ => vec![p.path.clone()],
    })
}

/// The parts of `p` that the fence spares, each with why, and whether that is all of them.
fn spared(p: &Place, fence: &Fence) -> (Vec<(PathBuf, String)>, bool) {
    // A folder that cannot be read has nothing to say here: the delete reports it.
    let all = parts(p).unwrap_or_default();
    let n = all.len();
    let kept: Vec<(PathBuf, String)> = all
        .into_iter()
        .filter_map(|x| fence.spares(&x).map(|why| (x, why)))
        .collect();
    let whole = n > 0 && kept.len() == n;
    (kept, whole)
}

/// Why nothing of `p` may go, or None: the fence spares every part of it.
fn all_spared(p: &Place, fence: &Fence) -> Option<String> {
    let (kept, whole) = spared(p, fence);
    kept.into_iter().next().filter(|_| whole).map(|(_, w)| w)
}

/// Why a place must not be deleted now, or None. Entries inside a `RemoveContents` or `RemoveNamed` place are
/// judged one by one at the delete, so only the veto, git above and a fence around all of them apply to the place itself.
pub fn why_not(p: &Place, z: &Size, home: &Path, now: u64, fence: &Fence) -> Option<String> {
    why_not_idle(p, z, home, now, IDLE_HOURS, fence)
}

/// `why_not` with the idle rule of the caller: `IDLE_HOURS` for `disk.clean`, else the caller's own (`Work::idle_hours`).
/// A cargo dir's `z.last_used` is its build markers' (`cargo_target::last_used`), not the newest mtime inside.
pub fn why_not_idle(
    p: &Place,
    z: &Size,
    home: &Path,
    now: u64,
    idle_hours: u64,
    fence: &Fence,
) -> Option<String> {
    let c = class(p.class)?;
    if c.report_only || p.act == Act::ReportOnly {
        return Some("report only".to_string());
    }
    if matches!(p.act, Act::Native { tool } if !native(tool).is_some_and(|n| n.runs)) {
        return Some(p.note.clone());
    }
    if let Some(why) = all_spared(p, fence) {
        return Some(why);
    }
    if p.fixed && git_above(&p.path, home) {
        return Some("it is inside a git repository".to_string());
    }
    if matches!(p.act, Act::SimDelete { .. }) && !idle_ok(z.last_used, now) {
        return Some(format!(
            "the simulator changed in the last {IDLE_HOURS} hours"
        ));
    }
    if matches!(p.act, Act::RemoveDir | Act::Cargo | Act::Derived) {
        if let Some(v) = veto(z) {
            return Some(v.to_string());
        }
        let leftover = p.act == Act::RemoveDir && p.id.starts_with("reap-");
        if !leftover && !idle_for(z.last_used, now, idle_hours * 3600) {
            return Some(if p.act == Act::Cargo {
                format!("cargo built in it in the last {idle_hours} hours")
            } else if p.act == Act::Derived {
                format!("Xcode used it in the last {idle_hours} hours")
            } else {
                format!("something inside changed in the last {idle_hours} hours")
            });
        }
    }
    None
}

/// The size of a place, with a cargo dir's idle from its build markers.
fn size_place(p: &Place, home: &Path, deadline: Option<Instant>) -> Size {
    size_place_seen(p, home, deadline, &mut Seen::default())
}

fn size_place_seen(p: &Place, home: &Path, deadline: Option<Instant>, met: &mut Seen) -> Size {
    if p.act == Act::Derived {
        // Only the parts that go: SourcePackages and the rest stay.
        let mut z = Size::default();
        for part in DERIVED_PARTS {
            let x = p.path.join(part);
            if fs::symlink_metadata(&x).is_err() {
                continue;
            }
            let s = size_seen(&x, deadline, met);
            z.kb += s.kb;
            z.partial |= s.partial;
            z.git |= s.git;
            z.other_volume |= s.other_volume;
        }
        z.last_used = derived_last_used(&p.path);
        return z;
    }
    let gits = met.gits.len();
    let mut z = size_seen(&p.path, deadline, met);
    if p.act == Act::Cargo {
        let mine = met.gits.get(gits..).unwrap_or_default();
        z.git = !mine
            .iter()
            .all(|g| crate::cargo_target::made_by_a_build(&p.path, g));
        z.last_used = crate::cargo_target::last_used(&p.path, home);
    }
    z
}

// ── in use ─────────────────────────────────────────────────────────────────────────────────────

/// Before the program of a process in the in-use list, so a program is not taken for a file with its name.
const RUNS: &str = "runs:";
/// The source of the in-use list (`in_use_list`; a fixed list in tests).
type InUse<'a> = &'a dyn Fn() -> Result<Vec<String>, String>;

/// `ps` or `lsof` for the in-use list, with a clean environment. In the C locale both print a non-ASCII letter as an
/// escape, and no path would match it.
fn lister(exe: &str, args: &[&str]) -> Command {
    let mut c = Command::new(exe);
    c.args(args)
        .env_clear()
        .env("PATH", exec::PATH)
        .env("LC_CTYPE", "UTF-8");
    c
}

/// Every other process's program and arguments (`ps`) and every open file the caller can see (`lsof`), one string each. Err
/// when either fails: then nothing is deleted.
pub fn in_use_list() -> Result<Vec<String>, String> {
    let run = |exe: &str, args: &[&str], limit| -> Result<String, String> {
        let o = exec::run_with(lister(exe, args), limit, quiet(CHECK_CAP));
        if o.cut() {
            Err(format!("{exe}: {}", o.why()))
        } else if o.success() && !o.stdout.is_empty() {
            Ok(o.stdout)
        } else {
            Err(format!("{exe} failed ({})", o.why()))
        }
    };
    let ps = run(
        "/bin/ps",
        &["-axww", "-o", "pid=", "-o", "args="],
        TOOL_LIMIT,
    )?;
    // `-b`: no stat, lstat or readlink of an open file (a wedged external volume would block it); the names come
    // from the kernel's file tables.
    let lsof = run(
        "/usr/sbin/lsof",
        &["-b", "-nP", "-w", "-F", "n"],
        LSOF_LIMIT,
    )?;
    let exes = run("/bin/ps", &["-axww", "-o", "comm="], TOOL_LIMIT)?;
    // Not this process: a worker has the paths of the marks and of the never-touch list in its own arguments.
    let own = std::process::id().to_string();
    let mut out: Vec<String> = ps
        .lines()
        .filter(|l| l.split_whitespace().next() != Some(own.as_str()))
        .map(String::from)
        .collect();
    out.extend(exes.lines().map(|l| format!("{RUNS}{l}")));
    out.extend(
        lsof.lines()
            .filter_map(|l| l.strip_prefix('n'))
            .map(String::from),
    );
    Ok(out)
}

fn in_use(list: &[String], path: &Path) -> bool {
    let p = path.to_string_lossy();
    list.iter().any(|l| l.contains(p.as_ref()))
}

// ── the worker (as the owner) ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Report,
    Plan,
    Delete,
    Resolve,
    /// The facts an automatic cleanup reads (its design is open, `docs/parts/disk.md`): the build-output places that
    /// build themselves again and the native prunes, with their idle facts, unsized.
    Auto,
}

impl Op {
    fn name(self) -> &'static str {
        ["report", "plan", "delete", "resolve", "auto"][self as usize]
    }
}

/// What a `Delete` takes of a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The whole place (also when no step is given).
    Whole,
    /// A cargo dir's `incremental/` dirs only.
    Incremental,
}

impl Step {
    /// The one table of the names: the worker's argv, the records and the answers use it in both directions.
    pub const NAMES: [(Step, &'static str); 2] =
        [(Step::Whole, "whole"), (Step::Incremental, "incremental")];

    pub fn name(self) -> &'static str {
        Step::NAMES
            .iter()
            .find(|(s, _)| *s == self)
            .map_or("", |(_, n)| n)
    }

    /// The step of a name; empty is no step. Err: a name that is not in the table.
    pub fn parse(name: &str) -> Result<Option<Step>, String> {
        if name.is_empty() {
            return Ok(None);
        }
        match Step::NAMES.iter().find(|(_, n)| *n == name) {
            Some((s, _)) => Ok(Some(*s)),
            None => Err(format!("unknown step {name}")),
        }
    }
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// One call of the worker. `class` and `place` filter (`Plan`, `Delete`, `Resolve`); `places` are the ids a
/// `Delete` acts on, each only while it still has that class and passes every check again.
#[derive(Clone, Debug)]
pub struct Work {
    pub op: Op,
    pub home: PathBuf,
    pub class: String,
    pub place: String,
    pub places: Vec<String>,
    /// The `xcrun` that deletes a recorded simulator (`Config::xcrun`; empty: none is deleted).
    pub xcrun: PathBuf,
    /// Where the native prunes' tools are looked for (`native_exe`). Empty: no native prune (the default).
    pub tool_root: PathBuf,
    /// None: the whole place, and the answer names no step.
    pub step: Option<Step>,
    /// The idle rule of a `Delete` (0: `IDLE_HOURS`).
    pub idle_hours: u64,
    /// The most a `Delete` of one place may free, about, in KiB (0: no cap): a larger place is kept, unsized past it.
    pub max_kb: u64,
    /// The owner's never-touch paths (`disk.never-touch`, as written: `/…` or `~/…`). `run_worker_as` fills it.
    pub never: Vec<String>,
    /// The marks a `Plan` and a `Delete` keep to. `run_worker_as` fills it, except for a place that a person named.
    pub marks: Vec<Mark>,
    /// Where the temp folders of a `Report` are (`tempfam::roots`) and how it reads the volume (`unaccounted::volume`):
    /// `/` on a Mac, a folder of fakes in test mode, empty for none (the default).
    pub temp_root: PathBuf,
    /// Where build output is outside the code roots, and whether to look for it. `run_worker_as` fills the folders.
    pub sweep: sweep::Ask,
    /// The time a `Report` may take, in seconds (0: `BUDGET`). The daily report runs throttled and gets more.
    pub budget_s: u64,
}

impl Work {
    pub fn new(op: Op, home: PathBuf) -> Work {
        Work {
            op,
            home,
            class: String::new(),
            place: String::new(),
            places: Vec::new(),
            xcrun: PathBuf::new(),
            tool_root: PathBuf::new(),
            step: None,
            idle_hours: 0,
            max_kb: 0,
            never: Vec::new(),
            marks: Vec::new(),
            temp_root: PathBuf::new(),
            sweep: sweep::Ask::default(),
            budget_s: 0,
        }
    }

    /// Does the scan look for git worktrees (git runs for each one)? Not for a plan or a delete of another class.
    fn reads_worktrees(&self) -> bool {
        match self.op {
            Op::Auto => false,
            Op::Plan | Op::Delete => self.class.is_empty() || self.class.starts_with("worktree-"),
            Op::Report | Op::Resolve => true,
        }
    }

    /// Does the scan look for build output outside the code roots? Not for a plan or a delete of another class.
    fn reads_build_output(&self) -> bool {
        match self.op {
            Op::Plan | Op::Delete => self.class.is_empty() || self.class == "build-output",
            Op::Report | Op::Resolve | Op::Auto => true,
        }
    }

    fn budget(&self) -> Duration {
        match self.budget_s {
            0 => BUDGET,
            n => Duration::from_secs(n),
        }
    }

    /// A part of `BUDGET`: it grows with a longer budget.
    fn part(&self, d: Duration) -> Duration {
        d.mul_f64(self.budget().as_secs_f64() / BUDGET.as_secs_f64())
    }

    /// The idle rule in force: the caller's, never under the worker's own floor (`MIN_IDLE_HOURS`).
    fn idle(&self) -> u64 {
        if self.idle_hours == 0 {
            IDLE_HOURS
        } else {
            self.idle_hours.max(MIN_IDLE_HOURS)
        }
    }

    pub fn argv(&self) -> Vec<String> {
        vec![
            "--disk-worker".to_string(),
            self.op.name().to_string(),
            self.home.to_string_lossy().into_owned(),
            self.class.clone(),
            self.place.clone(),
            self.places.join(","),
            self.xcrun.to_string_lossy().into_owned(),
            self.tool_root.to_string_lossy().into_owned(),
            self.step.map_or("", Step::name).to_string(),
            self.idle_hours.to_string(),
            self.max_kb.to_string(),
            self.never.join(":"),
            self.temp_root.to_string_lossy().into_owned(),
            self.budget_s.to_string(),
            json::to_string(&self.sweep.to_json()),
            json::to_string(&arr(self.marks.iter().map(Mark::to_json).collect())),
        ]
    }

    /// The worker's own argv after `--disk-worker`.
    pub fn from_argv(a: &[String]) -> Result<Work, String> {
        let [op, home, class, place, places, xcrun, tool_root, step, idle_hours, max_kb, never, temp_root, budget_s, sweep, marks] =
            a
        else {
            return Err(
                "--disk-worker <op> <home> <class> <place> <places> <xcrun> <tool-root> <step> \
                        <idle-hours> <max-kb> <never> <temp-root> <budget-s> <sweep> <marks>"
                    .to_string(),
            );
        };
        // A mark that cannot be read could be a `keep`: the work stops.
        let marks = json::parse(marks)
            .ok()
            .and_then(|v| v.as_arr()?.iter().map(Mark::from_json).collect())
            .ok_or("bad marks")?;
        let sweep = json::parse(sweep)
            .ok()
            .and_then(|v| sweep::Ask::from_json(&v))
            .ok_or("bad sweep")?;
        let num = |v: &str, what: &str| v.parse::<u64>().map_err(|_| format!("bad {what}"));
        let op = match op.as_str() {
            "report" => Op::Report,
            "plan" => Op::Plan,
            "delete" => Op::Delete,
            "resolve" => Op::Resolve,
            "auto" => Op::Auto,
            o => return Err(format!("unknown op {o}")),
        };
        let home = PathBuf::from(home);
        if !home.is_absolute() || home == Path::new("/") {
            return Err("the home folder must be an absolute path other than /".to_string());
        }
        Ok(Work {
            op,
            home,
            class: class.clone(),
            place: place.clone(),
            places: places
                .split(',')
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect(),
            xcrun: PathBuf::from(xcrun),
            tool_root: PathBuf::from(tool_root),
            step: Step::parse(step)?,
            idle_hours: num(idle_hours, "idle hours")?,
            max_kb: num(max_kb, "max kb")?,
            never: crate::prefs::paths_of(never),
            marks,
            temp_root: PathBuf::from(temp_root),
            sweep,
            budget_s: num(budget_s, "budget")?,
        })
    }
}

/// One place for the report: `kb`, `last_used`, `reason`, `safe_to_delete`, `why_not`.
fn place_json(p: &Place, size: Option<(Size, Option<String>)>) -> Value {
    let mut v = obj(vec![
        ("place", s(&p.id)),
        ("class", s(p.class)),
        ("path", s(&p.path.to_string_lossy())),
        ("reason", s(&p.note)),
    ]);
    for (k, x) in &p.extra {
        v.set(k, s(x));
    }
    if matches!(p.act, Act::Native { .. }) {
        v.set("prune", s(&p.note));
    }
    if let Some((z, why)) = size {
        v.set("kb", json::n(z.kb as f64));
        v.set("about", s(&human(z.kb)));
        // 0: nothing was read (the time ran out, or the folder is gone).
        if z.last_used > 0 {
            v.set("last_used", s(&fmt_ts(z.last_used as i64 * 1000)));
        }
        if z.partial {
            v.set("partial", b(true));
        }
        v.set("safe_to_delete", b(why.is_none()));
        if let Some(w) = why {
            v.set("why_not", s(&w));
        }
    }
    v
}

fn kb_of(v: &Value) -> u64 {
    v.num_of("kb").unwrap_or(0.0) as u64
}

/// The worker's answer: a JSON object; `error` when it could not do the work.
pub fn work(w: &Work) -> Value {
    work_with(w, &in_use_list)
}

/// Does `w` name `p`, by its class and its place id (an empty one names all)?
fn picks(w: &Work, p: &Place) -> bool {
    (w.class.is_empty() || p.class == w.class) && (w.place.is_empty() || p.id == w.place)
}

/// macOS's own folders in a home. An agent does not take a whole one out of the owner's search.
const STANDARD: [&str; 9] = [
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

/// Is `p` one of macOS's own folders, or a whole cloud drive (iCloud Drive, or one drive of another provider)?
fn standard(home: &Path, p: &Path) -> bool {
    let rel = p.strip_prefix(home).unwrap_or(p);
    let drives = Path::new("Library/CloudStorage");
    let icloud = Path::new("Library/Mobile Documents");
    STANDARD.iter().any(|x| rel == Path::new(x))
        || rel == drives
        || rel.parent() == Some(drives)
        || rel == icloud
        || rel == icloud.join("com~apple~CloudDocs")
}

/// `p`, when it is a real folder inside `home` that BoldOS may exclude. It must be its own real path: Spotlight's list holds
/// the text, so a link on the way would name another folder. A folder that holds a never-touch path is refused too.
fn own_folder(home: &Path, fence: &Fence, p: &Path) -> Result<PathBuf, String> {
    let name = p.display();
    let real = fs::canonicalize(p).map_err(|e| format!("{name}: {e}"))?;
    if real != p {
        return Err(format!("{name} is really {}: name that", real.display()));
    }
    let m = fs::symlink_metadata(&real).map_err(|e| format!("{name}: {e}"))?;
    if !m.is_dir() {
        return Err(format!("{name} is not a folder"));
    }
    if real == home || !real.starts_with(home) {
        return Err(format!("{name} is not inside the owner's home folder"));
    }
    if standard(home, &real) {
        return Err(format!(
            "{name} is a standard folder that the owner searches: name a folder in it, or add it in System Settings > \
             Spotlight > Search Privacy"
        ));
    }
    if let Some(why) = fence.spares(&real) {
        return Err(format!("{name}: {why}"));
    }
    if !fence.same_volume(&m) {
        return Err(format!("{name} is on another volume"));
    }
    Ok(real)
}

/// `work` with the in-use source given: `in_use_list` in production, a fixed list in tests (the real `ps` and
/// `lsof` list the whole Mac and can fail on a loaded box).
fn work_with(w: &Work, in_use_now: InUse) -> Value {
    // The time of a report starts here: the search counts too, because helperd's limit counts it.
    let (now, start) = (now_s(), Instant::now());
    // The real path: git names worktrees by it, and a home under a symbolic link would put them "outside".
    let home = fs::canonicalize(&w.home).unwrap_or_else(|_| w.home.clone());
    let fence = Fence::new(&home, &w.never).marked(&w.marks);
    if w.op == Op::Resolve && w.place.starts_with('/') {
        return match own_folder(&home, &fence, Path::new(&w.place)) {
            Ok(p) => obj(vec![("path", s(&p.to_string_lossy()))]),
            Err(e) => obj(vec![("error", s(&e))]),
        };
    }
    let until = (w.op == Op::Report).then(|| start + w.part(SCAN_BUDGET));
    let mut sc = scan_with(&home, w.reads_worktrees(), &w.tool_root, &fence, until);
    let swept = w
        .reads_build_output()
        .then(|| sweep_places(&home, &fence, w, &mut sc));
    let derived = |id: &String| id.starts_with("derived-");
    if w.op == Op::Auto || derived(&w.place) || w.places.iter().any(derived) {
        derived_projects(&home, &mut sc.places);
        sc.keep_inside(&fence);
    }
    match w.op {
        Op::Report => {
            let mut v = report_json(sc, &home, now, &fence, w, start);
            if let Some(x) = swept {
                v.set("sweep", x);
            }
            v
        }
        Op::Plan => plan(sc.places, w, &home, now, &fence, &|p| {
            size_place(p, &home, None)
        }),
        Op::Auto => auto_list(&sc, &home, &w.places),
        Op::Resolve => match sc.places.iter().find(|p| picks(w, p)) {
            Some(p) => place_json(p, None),
            None => obj(vec![("error", s("no such place: run boldos disk"))]),
        },
        Op::Delete => {
            let list = match in_use_now() {
                Ok(l) => l,
                Err(e) => {
                    return obj(vec![(
                        "error",
                        s(&format!(
                            "{e}: cannot tell what is in use, so nothing was deleted"
                        )),
                    )])
                }
            };
            let free_before = free_kb(&home);
            let results: Vec<Value> = w
                .places
                .iter()
                .map(|id| match sc.places.iter().find(|p| &p.id == id) {
                    Some(p) if p.class == w.class => {
                        delete(&home, p, &list, now, w, in_use_now, &fence)
                    }
                    Some(p) => obj(vec![
                        ("place", s(id)),
                        ("ok", b(false)),
                        (
                            "error",
                            s(&format!(
                                "its class is {} now, not {}: left alone",
                                p.class, w.class
                            )),
                        ),
                    ]),
                    None => obj(vec![
                        ("place", s(id)),
                        ("ok", b(false)),
                        ("error", s("not found any more: left alone")),
                    ]),
                })
                .collect();
            let mut v = obj(vec![("results", arr(results))]);
            if let (Some(a), Some(z)) = (free_before, free_kb(&home)) {
                v.set("volume_freed_kb", json::n(z.saturating_sub(a) as f64));
            }
            v
        }
    }
}

/// The `plan`: the places that `w` names, sized by `size`, each with why it must stay or what stays in it.
fn plan(
    places: Vec<Place>,
    w: &Work,
    home: &Path,
    now: u64,
    fence: &Fence,
    size: &dyn Fn(&Place) -> Size,
) -> Value {
    // Before the size walk, which is slow: a stale worktree can still become an active one.
    let may = |p: &Place| {
        let turns = p.class == "worktree-stale" && w.class == "worktree-active";
        (picks(w, p) || (turns && (w.place.is_empty() || p.id == w.place))) && step_takes(w, p)
    };
    let rows: Vec<Value> = places
        .into_iter()
        .filter(may)
        .map(|mut p| {
            let z = size(&p);
            classify_idle(&mut p, &z, now);
            (p, z)
        })
        .filter(|(p, _)| picks(w, p))
        .map(|(p, z)| {
            if let (Act::Native { .. }, true) = (&p.act, w.place.is_empty()) {
                return place_json(&p, Some((z, Some(p.note.clone()))));
            }
            let (z, why) = if w.step.is_none() && w.idle_hours == 0 {
                let why = why_not(&p, &z, home, now, fence);
                (z, why)
            } else {
                judge(&p, home, now, w, fence)
            };
            let goes = why.is_none();
            let mut v = place_json(&p, Some((z, why)));
            if goes {
                let kept = spared(&p, fence).0;
                set_kept(&mut v, kept.iter().map(|(x, w)| kept_line(x, w)).collect());
            }
            v
        })
        .collect();
    obj(vec![("places", arr(rows))])
}

/// How long the `auto` list may spend sizing the places it was asked to size; the rest stay unsized.
const AUTO_SIZE_BUDGET: Duration = Duration::from_secs(60);

/// The `auto` list: each cargo dir, each DerivedData project, each renamed-aside leftover and each native prune, with
/// cheap facts: `last_used` (seconds since the epoch, from markers, no size walk), `created`, `orphan` (why its git
/// worktree is gone), `incremental` (a cargo dir has an `incremental/` dir), and for the owning git worktree
/// `worktree` (`linked` or `main`), `unpushed` and `dirty` (counts; absent when git could not tell, one git run per
/// worktree). The places named in `size` are sized too (`kb`, `kb_at`), within `AUTO_SIZE_BUDGET`. `node_modules`
/// is here too (kind `node`); it needs an install again, so `cleanplan` lets it go only by rules CW0 to CW3.
fn auto_list(sc: &Scan, home: &Path, size: &[String]) -> Value {
    let gitx = git_exe();
    let mut wts: std::collections::HashMap<PathBuf, (Option<u64>, Option<usize>)> =
        std::collections::HashMap::new();
    let deadline = Instant::now() + AUTO_SIZE_BUDGET;
    let rows: Vec<Value> = sc
        .places
        .iter()
        .filter_map(|p| {
            let (kind, last) = match (&p.act, p.class) {
                (Act::Cargo, _) => ("cargo", crate::cargo_target::last_used(&p.path, home)),
                (Act::Derived, _) => ("derived", derived_last_used(&p.path)),
                (Act::RemoveDir, "build-output") if p.id.starts_with("node-modules-") => {
                    ("node", node_last_used(&p.path, home))
                }
                (Act::RemoveDir, "build-output") if p.id.starts_with("reap-") => {
                    ("reap", mtime(&p.path))
                }
                (Act::Native { .. }, _) => ("native", 0),
                _ => return None,
            };
            let mut v = obj(vec![
                ("place", s(&p.id)),
                ("class", s(p.class)),
                ("kind", s(kind)),
                ("path", s(&p.path.to_string_lossy())),
                ("last_used", json::n(last as f64)),
            ]);
            if swept(p) {
                v.set(FOUND_BY.0, s(FOUND_BY.1));
            }
            if let Some(c) = crate::cargo_target::created(&p.path) {
                v.set("created", json::n(c as f64));
            }
            if let Act::Native { tool } = p.act {
                v.set("tool", s(tool));
                v.set("prune", s(&p.note));
            }
            if p.act == Act::Derived {
                v.set("proof", s("an Xcode DerivedData project (its info.plist)"));
                if let Some(o) = derived_orphan(&p.path, home) {
                    v.set("orphan", s(&o));
                }
            }
            if p.act == Act::Cargo {
                v.set(
                    "incremental",
                    b(!crate::cargo_target::incremental(&p.path).is_empty()),
                );
                if let Some((_, proof)) = p.extra.iter().find(|(k, _)| *k == "proof") {
                    v.set("proof", s(proof));
                }
            }
            if kind == "node" {
                v.set("proof", s("node_modules beside a package.json"));
            }
            if kind == "cargo" || kind == "node" {
                if let Some(o) = crate::cargo_target::orphan(&p.path, home) {
                    v.set("orphan", s(&o));
                }
                if let Some((wt, linked)) = crate::cargo_target::owning_worktree(&p.path, home) {
                    v.set("worktree", s(if linked { "linked" } else { "main" }));
                    if let (Some(g), true) = (&gitx, wt.exists()) {
                        let (ahead, dirty) = *wts
                            .entry(wt.clone())
                            .or_insert_with(|| classify_worktree(g, home, &wt));
                        if let Some(a) = ahead {
                            v.set("unpushed", json::n(a as f64));
                        }
                        if let Some(d) = dirty {
                            v.set("dirty", json::n(d as f64));
                        }
                    }
                }
            }
            if size.contains(&p.id) && Instant::now() < deadline {
                let z = size_place(p, home, Some(deadline));
                if !z.partial {
                    v.set("kb", json::n(z.kb as f64));
                    v.set("kb_at", s(&fmt_ts(now_ms())));
                }
            }
            Some(v)
        })
        .collect();
    obj(vec![("places", arr(rows))])
}

/// When a `node_modules` was last installed into: the newest mtime of the dir, the package managers' own records
/// inside (`.package-lock.json`, `.modules.yaml`, `.yarn-state.yml`, `.yarn-integrity`), the project's
/// `package.json` and lock files beside it, and the owning worktree's `index` and `HEAD`. Never atime.
pub fn node_last_used(dir: &Path, home: &Path) -> u64 {
    let mut t = mtime(dir);
    for f in [
        ".package-lock.json",
        ".modules.yaml",
        ".yarn-state.yml",
        ".yarn-integrity",
    ] {
        t = t.max(mtime(&dir.join(f)));
    }
    if let Some(proj) = dir.parent() {
        for f in [
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lockb",
        ] {
            t = t.max(mtime(&proj.join(f)));
        }
    }
    t.max(crate::cargo_target::worktree_mtime(dir, home))
}

/// Give each temp family that holds VM images its size without them (`kb_without_vm_images`), and answer what all the
/// images in the temp folders took there, in KiB.
fn without_images(
    temp: &mut Value,
    families: &[((String, String), Vec<PathBuf>)],
    vms: &crate::vmdisk::Compared,
) -> u64 {
    if let Some(Value::Arr(mut rows)) = temp.get("families").cloned() {
        for f in &mut rows {
            let key = (
                f.str_of("root").unwrap_or_default(),
                f.str_of("family").unwrap_or_default(),
            );
            let kb = families
                .iter()
                .filter(|(k, _)| *k == key)
                .map(|(_, images)| vms.walked(images))
                .sum::<u64>();
            if kb > 0 {
                f.set(
                    "kb_without_vm_images",
                    json::n(kb_of(f).saturating_sub(kb) as f64),
                );
            }
        }
        temp.set("families", arr(rows));
    }
    families.iter().map(|(_, i)| vms.walked(i)).sum()
}

/// The report: the classes with their totals, the largest places, what was skipped, and `complete` (false when
/// the time budget ran out or a walk was cut short). A total counts a place only once, never a place inside
/// another place. `start`: when the worker's time began, before `sc` was made.
fn report_json(sc: Scan, home: &Path, now: u64, fence: &Fence, w: &Work, start: Instant) -> Value {
    let temp_root = w.temp_root.as_path();
    let deadline = start + w.budget();
    let uid = nix::unistd::getuid().as_raw();
    // A part starts when the one before it ends, and none goes past the end.
    let part = |d: Duration| (Instant::now() + w.part(d)).min(deadline);
    let mut met = Seen::default();
    let (mut temp, family_images) =
        crate::tempfam::report(temp_root, fence, uid, now, part(TEMP_BUDGET), &mut met);
    let mut complete = true;
    let vm_deadline = part(VM_BUDGET);
    let (vm_images, vms) = crate::vmdisk::report(home, &met.images, fence, vm_deadline);
    // The images in a temp folder are in the figure of the images, so they leave the figure of the temp folders.
    let temp_images = without_images(&mut temp, &family_images, &vms);
    let mut rows: Vec<(Place, Size, Option<String>)> = sc
        .places
        .into_iter()
        .map(|mut p| {
            let z = if Instant::now() > deadline {
                complete = false;
                Size {
                    partial: true,
                    ..Size::default()
                }
            } else {
                size_place_seen(&p, home, Some(deadline), &mut met)
            };
            classify_idle(&mut p, &z, now);
            let why = match p.act {
                Act::Native { .. } => Some(p.note.clone()),
                _ => why_not(&p, &z, home, now, fence),
            };
            (p, z, why)
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1.kb));
    let inside = |p: &Place| {
        rows.iter()
            .any(|(o, _, _)| o.path != p.path && p.path.starts_with(&o.path))
    };
    // The classes whose places `discover` finds: not whole when it stopped early.
    let searched =
        |id: &str| id == "build-output" || id == "tagged-unknown" || id.starts_with("worktree-");
    // Located: the total, but each block of a VM image once, also of an image no place holds. A place sized in full gives
    // its size less its images'; a place that was cut and holds images gives nothing, because nobody knows how much of
    // its size is images. So located is never too high for an image.
    let not_images = |(p, z, _): &(Place, Size, Option<String>)| match vms.any_in(&p.path) {
        false => z.kb,
        true if z.partial => 0,
        true => z.kb.saturating_sub(vms.walked_in(&p.path)),
    };
    let (mut total, mut located) = (0u64, vms.physical());
    let classes: Vec<Value> = CLASSES
        .iter()
        .map(|c| {
            let mine: Vec<&(Place, Size, Option<String>)> =
                rows.iter().filter(|(p, _, _)| p.class == c.id).collect();
            let mut kb: u64 = mine
                .iter()
                .filter(|(p, _, _)| !inside(p))
                .map(|(_, z, _)| z.kb)
                .sum();
            let mut rest: u64 = mine
                .iter()
                .filter(|(p, _, _)| !inside(p))
                .map(|r| not_images(r))
                .sum();
            let mut cut = mine.iter().any(|(_, z, _)| z.partial) || (sc.cut && searched(c.id));
            if c.id == crate::tempfam::CLASS {
                // Families, not places: no place id resolves to a temp entry.
                kb = kb_of(&temp);
                rest = kb.saturating_sub(temp_images);
                cut = temp.field("partial").and_then(Value::as_bool) == Some(true);
            }
            total += kb;
            located += rest;
            let mut v = obj(vec![
                ("class", s(c.id)),
                ("regenerable", b(c.regenerable)),
                ("report_only", b(c.report_only)),
                ("what", s(c.what)),
                ("places", json::n(mine.len() as f64)),
                ("kb", json::n(kb as f64)),
                ("about", s(&human(kb))),
            ]);
            if cut {
                v.set("partial", b(true));
            }
            // What the search of the code folders alone would not show, so the growth does not call it new.
            let by_sweep: u64 = mine
                .iter()
                .filter(|(p, _, _)| swept(p) && !inside(p))
                .map(|(_, z, _)| z.kb)
                .sum();
            if by_sweep > 0 {
                v.set("kb_found_by_sweep", json::n(by_sweep as f64));
            }
            if rest != kb {
                v.set("kb_without_vm_images", json::n(rest as f64));
            }
            v
        })
        .collect();
    let places: Vec<Value> = rows
        .iter()
        .take(LIST_CAP)
        .map(|(p, z, why)| {
            let mut v = place_json(p, Some((*z, why.clone())));
            if inside(p) {
                v.set("inside_another_place", b(true));
            }
            if vms.any_in(&p.path) {
                // `kb` counts a block that clones share once per clone; this counts it once.
                v.set("vm_images_free_kb", json::n(vms.frees_in(&p.path) as f64));
            }
            v
        })
        .collect();
    let counted = crate::homedirs::Counted {
        places: rows
            .iter()
            .filter_map(|(p, z, _)| {
                let m = fs::symlink_metadata(&p.path).ok()?;
                Some(((m.dev(), m.ino()), (z.kb, z.partial)))
            })
            .collect(),
        images: vms.files(),
        links: met.links,
        cut: sc.cut || vms.partial || vms.search_cut,
    };
    let (home_folders, home_rest) = crate::homedirs::report(home, fence, &counted, deadline);
    located += home_rest;
    let whole = complete
        && home_folders.field("partial").and_then(Value::as_bool) != Some(true)
        && !rows.iter().any(|(_, z, _)| z.partial)
        && temp.field("partial").and_then(Value::as_bool) != Some(true)
        && !vms.partial
        && !vms.search_cut
        && !sc.cut;
    let volume = crate::unaccounted::volume(home, temp_root);
    let accounting = crate::unaccounted::report(volume, located, whole);
    obj(vec![
        ("complete", b(whole)),
        ("total_kb", json::n(total as f64)),
        ("total_about", s(&human(total))),
        ("accounting", accounting),
        ("classes", arr(classes)),
        ("places", arr(places)),
        (
            "more_places",
            json::n(rows.len().saturating_sub(LIST_CAP) as f64),
        ),
        ("temp", temp),
        ("vm_images", vm_images),
        ("home_folders", home_folders),
        ("skipped", arr(sc.skipped.iter().map(|x| s(x)).collect())),
    ])
}

/// Remove one folder after the checks of the moment: the fence, the veto walk, idle, in use. Err with why it was kept.
/// `idle_s`: how long it must not have changed (0 for a leftover a delete renamed aside: BoldOS's own).
fn remove_checked(
    path: &Path,
    fence: &Fence,
    list: &[String],
    now: u64,
    idle_s: u64,
) -> Result<Result<(), String>, String> {
    if let Some(why) = fence.spares(path) {
        return Err(why);
    }
    let m = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if m.file_type().is_symlink() || !m.is_dir() {
        // A file or a link inside a cache: removed as itself, never followed.
        if !idle_for(m.mtime().max(0) as u64, now, idle_s) {
            return Err("changed recently".to_string());
        }
        if in_use(list, path) {
            return Err("in use".to_string());
        }
        return Ok(fs::remove_file(path).map_err(|e| e.to_string()));
    }
    let z = size_of(path, None);
    if let Some(v) = veto(&z) {
        return Err(v.to_string());
    }
    if !idle_for(z.last_used, now, idle_s) {
        return Err(format!("changed in the last {} hours", idle_s / 3600));
    }
    if in_use(list, path) {
        return Err("in use (ps or lsof names it)".to_string());
    }
    Ok(fs::remove_dir_all(path).map_err(|e| e.to_string()))
}

/// How long a native prune may run.
const NATIVE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// The PATH a native prune gets: the system's, then Homebrew's (brew runs git; pnpm runs node).
const NATIVE_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin";

/// The size of a cargo dir's `incremental/` dirs, as one `Size`, with the dir's build markers as `last_used`.
fn size_incremental(p: &Place, home: &Path) -> Size {
    let mut z = Size {
        last_used: crate::cargo_target::last_used(&p.path, home),
        ..Size::default()
    };
    for d in crate::cargo_target::incremental(&p.path) {
        let x = size_of(&d, None);
        z.kb += x.kb;
        z.partial |= x.partial;
        z.git |= x.git;
        z.other_volume |= x.other_volume;
    }
    z
}

/// The `incremental` step is for cargo dirs only.
fn step_takes(w: &Work, p: &Place) -> bool {
    w.step != Some(Step::Incremental) || p.act == Act::Cargo
}

/// The size of what a delete of `p` with `w`'s step takes, and why it must be kept now (or None): the place's
/// checks, the step's idle rule, and the size cap.
fn judge(p: &Place, home: &Path, now: u64, w: &Work, fence: &Fence) -> (Size, Option<String>) {
    let incremental = w.step == Some(Step::Incremental) && p.act == Act::Cargo;
    let before = if incremental {
        size_incremental(p, home)
    } else {
        size_place(p, home, None)
    };
    let mut why = if !p.path.starts_with(home) || p.path == home {
        Some("outside the home folder: refused".to_string())
    } else if !step_takes(w, p) {
        Some("the incremental step is for cargo target dirs only".to_string())
    } else if incremental {
        // The cheap step: no incremental dir, nothing to do; else the incremental idle rule of the caller.
        if before.kb == 0 {
            Some("no incremental dir".to_string())
        } else {
            all_spared(p, fence)
                .or_else(|| veto(&before).map(String::from))
                .or_else(|| {
                    (!idle_for(before.last_used, now, w.idle() * 3600))
                        .then(|| format!("cargo built in it in the last {} hours", w.idle()))
                })
        }
    } else {
        why_not_idle(p, &before, home, now, w.idle(), fence)
    };
    if why.is_none() && w.max_kb > 0 && before.kb > w.max_kb {
        why = Some(format!(
            "about {}: more than the budget left ({})",
            human(before.kb),
            human(w.max_kb)
        ));
    }
    (before, why)
}

/// One kept path of a place that goes.
fn kept_line(path: &Path, why: &str) -> String {
    format!("{}: {why}", path.display())
}

/// Say in `v` what stays of a place that goes (`kept`): how many, and the first five.
fn set_kept(v: &mut Value, mut kept: Vec<String>) {
    if kept.is_empty() {
        return;
    }
    let n = kept.len();
    kept.truncate(5);
    v.set("kept", s(&format!("{n} kept, first: {}", kept.join("; "))));
}

/// Delete one place, as the caller (the owner), after every check again. The path must be inside `home` and not
/// `home` itself. `w` gives the step, the idle rule and the size cap.
fn delete(
    home: &Path,
    p: &Place,
    list: &[String],
    now: u64,
    w: &Work,
    in_use_now: InUse,
    fence: &Fence,
) -> Value {
    let incremental = w.step == Some(Step::Incremental) && p.act == Act::Cargo;
    let measure = || {
        if incremental {
            size_incremental(p, home)
        } else {
            size_place(p, home, None)
        }
    };
    let (before, why) = judge(p, home, now, w, fence);
    let mut kept: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut output = String::new();
    // What a delete that stopped part way left under another name.
    let mut left_kb = 0;
    if let Some(w) = &why {
        kept.push(w.clone());
    } else {
        let leftover = p.act == Act::RemoveDir && p.id.starts_with("reap-");
        let idle_s = match p.act {
            _ if leftover => 0,
            // A DerivedData project's parts: the caller's idle rule (the worker's floor holds), judged above on
            // Xcode's markers.
            Act::Derived => w.idle() * 3600,
            _ => IDLE_HOURS * 3600,
        };
        match &p.act {
            Act::RemoveDir
            | Act::RemoveContents { .. }
            | Act::RemoveNamed { .. }
            | Act::Derived => match parts(p) {
                Ok(all) => {
                    for x in &all {
                        match remove_checked(x, fence, list, now, idle_s) {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => errors.push(format!("{}: {e}", x.display())),
                            Err(k) => kept.push(kept_line(x, &k)),
                        }
                    }
                }
                Err(e) => errors.push(e.to_string()),
            },
            Act::Cargo => match crate::cargo_target::proof(&p.path) {
                None => kept.push("it is no longer a cargo target dir".to_string()),
                Some(_) => match crate::cargo_target::hold(&p.path) {
                    Err(e) => kept.push(e),
                    Ok(held) => {
                        if incremental {
                            for d in crate::cargo_target::incremental(&p.path) {
                                if in_use(list, &d) {
                                    kept.push(format!(
                                        "{}: in use (ps or lsof names it)",
                                        d.display()
                                    ));
                                } else if let Err(e) = fs::remove_dir_all(&d) {
                                    errors.push(format!("{}: {e}", d.display()));
                                }
                            }
                        } else if in_use(list, &p.path) {
                            kept.push("in use (ps or lsof names it)".to_string());
                        } else if let Err((e, aside)) = crate::cargo_target::reap(&p.path) {
                            errors.push(e);
                            left_kb = aside.map_or(0, |x| size_of(&x, None).kb);
                        }
                        drop(held);
                    }
                },
            },
            Act::Native { tool } => {
                match native(tool).map(|n| native_prune(n, p, home, w, in_use_now)) {
                    Some(Ok(said)) => output = said,
                    Some(Err((true, why))) => kept.push(why),
                    Some(Err((false, why))) => errors.push(why),
                    None => errors.push(format!("no prune for {tool}")),
                }
            }
            Act::SimDelete { udid } => {
                if in_use(list, Path::new(udid)) {
                    kept.push(format!("{udid}: in use (ps or lsof names it)"));
                } else if w.xcrun.as_os_str().is_empty() {
                    errors.push("no xcrun is configured: simulators are not deleted".to_string());
                } else {
                    let res =
                        bold_proto::sim::Owned::check(&bold_proto::sim::records_dir(home), udid)
                            .and_then(|o| {
                                let mk = || {
                                    let mut c = Command::new(&w.xcrun);
                                    c.env_clear().env("PATH", exec::PATH).env("HOME", home);
                                    c
                                };
                                bold_proto::sim::delete(&mk, &o)
                            });
                    if let Err(e) = res {
                        errors.push(e);
                    }
                }
            }
            Act::ReportOnly => kept.push("report only".to_string()),
        }
    }
    let after = measure();
    let mut v = place_json(p, Some((before, why)));
    if let Some(step) = w.step {
        v.set("step", s(step.name()));
    }
    if !output.is_empty() {
        v.set("tool_output", s(&output));
    }
    v.set(
        "kb_freed",
        json::n(before.kb.saturating_sub(after.kb + left_kb) as f64),
    );
    v.set("ok", b(errors.is_empty()));
    set_kept(&mut v, kept);
    if !errors.is_empty() {
        let n = errors.len();
        errors.truncate(3);
        v.set(
            "error",
            s(&format!(
                "{n} could not be removed, first: {}",
                errors.join("; ")
            )),
        );
    }
    v
}

// ── helperd's side (root) ──────────────────────────────────────────────────────────────────────

/// The owner's home folder for the worker. Test mode: `<state>/test-owner-home`, never the real one.
pub fn home(ctx: &Ctx) -> Result<PathBuf, String> {
    if ctx.cfg.test_mode {
        return Ok(ctx.cfg.state.join("test-owner-home"));
    }
    let uid = ctx
        .cfg
        .owner_uid
        .ok_or("there is no owner uid: the disk work runs as the owner")?;
    crate::modrun::owner_home(uid).ok_or_else(|| "the owner has no home folder".to_string())
}

/// Run the worker as the owner. Test mode runs it in-process (test mode never switches uid).
pub fn run_worker(ctx: &Ctx, w: &Work) -> Result<Value, String> {
    run_worker_as(ctx, w, false)
}

/// `run_worker`; `background`: under `taskpolicy -b` (`Config::taskpolicy`), so its CPU and disk IO are throttled
/// behind the owner's work.
pub fn run_worker_as(ctx: &Ctx, w: &Work, background: bool) -> Result<Value, String> {
    run_worker_with(ctx, w, background, None)
}

/// A report's worker that does not die on a kill (stuck in the kernel on a dead volume) is left behind: it only reads, and
/// to wait for it would hold the caller's `disk` lock, and so every cleanup, for good. A delete's worker is waited for.
/// The answer has a row for each place, so a home with thousands of them needs more than the default cap.
fn worker_opts(op: Op, stop: Option<&'static AtomicBool>) -> exec::Opts {
    exec::Opts {
        cap: CHECK_CAP,
        stop,
        reap_detached: op == Op::Report,
        ..exec::Opts::default()
    }
}

/// The answer a worker printed, or why there is none.
fn answer_of(o: &bold_proto::exec::Outcome) -> Result<Value, String> {
    match json::parse(o.stdout.trim()) {
        Ok(v) if o.success() || v.field("error").is_some() => Ok(v),
        _ if o.cut() => Err(format!(
            "the disk worker's output was cut, so its answer cannot be read: {}",
            o.why()
        )),
        _ => Err(format!(
            "the disk worker failed: {} {}",
            o.why(),
            o.stderr_tail()
        )),
    }
}

/// `run_worker_as`; `stop`: kill the worker when it is true.
fn run_worker_with(
    ctx: &Ctx,
    w: &Work,
    background: bool,
    stop: Option<&'static AtomicBool>,
) -> Result<Value, String> {
    let Some((uid, gid)) = crate::modrun::owner_ids(&ctx.cfg) else {
        return Err(
            "there is no owner uid: the disk work runs as the owner, never as root".to_string(),
        );
    };
    let mut w = w.clone();
    w.xcrun = ctx.cfg.xcrun.clone();
    w.sweep.dirs = sweep::kept(ctx).map(|k| k.dirs).unwrap_or_default();
    w.never = crate::prefs::never_touch(&ctx.cfg.state)
        .map_err(|e| format!("no disk work without the never-touch list: {e}"))?;
    // Naming a place is the person's own call: it takes the place, marked or not.
    if matches!(w.op, Op::Plan | Op::Delete) && w.place.is_empty() {
        w.marks = crate::markfile::read(ctx)?;
    }
    // The native prunes' tools: the Mac's own, or in test mode only the fakes under `<state>/test-tool-root`.
    w.tool_root = if ctx.cfg.test_mode {
        ctx.cfg.state.join("test-tool-root")
    } else {
        PathBuf::from("/")
    };
    w.temp_root = if ctx.cfg.test_mode {
        ctx.cfg.state.join("test-temp-root")
    } else {
        PathBuf::from("/")
    };
    let w = &w;
    let test_exe = &ctx.cfg.test_disk_worker;
    let v = if ctx.cfg.test_mode && test_exe.as_os_str().is_empty() {
        work(w)
    } else {
        // Test mode never switches uid.
        let (exe, ids) = if ctx.cfg.test_mode {
            (test_exe.clone(), None)
        } else {
            let own = std::env::current_exe().map_err(|e| format!("no helperd binary: {e}"))?;
            (own, Some((uid, gid)))
        };
        let bg = background && !ctx.cfg.taskpolicy.as_os_str().is_empty();
        let mut cmd = if bg {
            let mut c = Command::new(&ctx.cfg.taskpolicy);
            c.arg("-b").arg(exe);
            c
        } else {
            Command::new(exe)
        };
        cmd.args(w.argv());
        // The worker keeps its own time; this is the bound when it hangs.
        let limit = worker_limit(w.budget());
        let opts = worker_opts(w.op, stop);
        let o = exec::run_as_with(cmd, ids, [("HOME", &w.home)], limit, opts);
        answer_of(&o).map_err(|e| match w.op {
            // It may have been killed part way.
            Op::Delete if o.spawn_error.is_none() => {
                format!("{e}; some places may already be gone")
            }
            _ => e,
        })?
    };
    match v.str_of("error") {
        Some(e) => Err(e),
        None => Ok(v),
    }
}

/// Why a class may be deleted without asking (floor rule 4), or None (each delete is asked). The owner's preference
/// `cleanup.<class>` (`ask` or `free`, R1.2 `prefs`) decides; its default is `free` for the classes in
/// `prefs::CLEANUP_FREE` (the regenerable ones) and `ask` for the rest. Moving a class from `ask` to `free` is itself
/// asked (`prefs.set`, floor rules 3 and 4). A report-only class is never free.
pub fn free_rule(state: &Path, id: &str) -> Option<String> {
    let c = class(id)?;
    if c.report_only {
        return None;
    }
    let spec = crate::prefs::spec(&format!("{}{id}", crate::prefs::CLEANUP_PREFIX))?;
    let d = crate::prefs::read(state);
    let v = crate::prefs::value(&d, &spec);
    match (v == "free", v == crate::prefs::default_in(&d, &spec)) {
        (false, _) => None,
        (true, true) => Some(format!("regenerable (cleanup.{id} free by default)")),
        (true, false) => Some(format!("owner rule: cleanup.{id} free")),
    }
}

fn failed(action: &str, code: ExitCode, msg: &str, hint: Option<&str>) -> (ExitCode, Envelope) {
    (code, Envelope::fail(action, msg, hint))
}

/// Counts a report someone asked for, while it runs (`Ctx::disk_reports`).
struct Asked<'a>(&'a Ctx);

impl<'a> Asked<'a> {
    fn new(ctx: &'a Ctx) -> Asked<'a> {
        ctx.disk_reports.fetch_add(1, Ordering::SeqCst);
        Asked(ctx)
    }
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.0.disk_reports.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Run the report `w` as the owner, add its point to the history and keep its facts. The answer has `growth`.
pub(crate) fn measure(
    ctx: &Ctx,
    mut w: Work,
    background: bool,
    stop: Option<&'static AtomicBool>,
) -> Result<Value, String> {
    // The list the worker is about to use, as a key: figures from another list do not compare, and are not shown.
    let never = never_key(ctx);
    let before = sweep::kept(ctx);
    w.sweep.deep = sweep::due(before.as_ref(), &never, now_ms());
    if w.sweep.deep && w.budget_s == 0 {
        w.budget_s = DEEP_REPORT.as_secs();
    }
    let mut v = run_worker_with(ctx, &w, background, stop)?;
    sweep::keep(ctx, &mut v, &never, before);
    let growth = crate::growth::update(ctx, &v, &never);
    v.set("growth", growth);
    keep_facts(ctx, &v, &never);
    Ok(v)
}

/// `disk`: the report, as the owner, with the disk wear lines and the local snapshot count.
pub fn report(ctx: &Ctx) -> (ExitCode, Envelope) {
    let home = match home(ctx) {
        Ok(h) => h,
        Err(e) => return failed("disk", ExitCode::Internal, &e, None),
    };
    let mut v = {
        let _one = Asked::new(ctx);
        // The daily report gives way: the one a person asked for makes the same point.
        crate::dailystop::give_way(ctx);
        match measure(ctx, Work::new(Op::Report, home.clone()), false, None) {
            Ok(v) => v,
            Err(e) => return failed("disk", ExitCode::Internal, &e, None),
        }
    };
    // Each class says whether `disk.clean` asks for it.
    if let Some(Value::Arr(cs)) = v.get("classes").cloned() {
        let cs = cs
            .into_iter()
            .map(|mut c| {
                let id = c.str_of("class").unwrap_or_default();
                c.set("asks", b(free_rule(&ctx.cfg.state, &id).is_none()));
                c
            })
            .collect();
        v.set("classes", arr(cs));
    }
    crate::tmutil::annotate(ctx, &home, &mut v);
    v.set("home", s(&home.to_string_lossy()));
    v.set(
        "sizes",
        s("about: allocated blocks, hard links once, one volume, no symbolic link followed; APFS clones count \
           once per copy, so the real space freed can be less"),
    );
    if !ctx.cfg.tmutil.as_os_str().is_empty() {
        let snaps = match crate::snapshots::list(&ctx.cfg) {
            Ok(k) => obj(vec![
                ("count", json::n(k.total() as f64)),
                ("time_machine", json::n(k.time_machine as f64)),
                ("os_update", json::n(k.os_update as f64)),
                ("other", json::n(k.other as f64)),
                (
                    "note",
                    s("APFS does not say how much space a local snapshot holds; BoldOS never deletes them. Time \
                       Machine thins its own; thinning does not remove an OS update snapshot"),
                ),
            ]),
            Err(e) => obj(vec![("error", s(&e))]),
        };
        v.set("local_snapshots", snaps);
    }
    let mut e = Envelope::new("disk", true);
    e.checks = crate::wear::verify_lines(&ctx.cfg);
    e.data = Some(v);
    e.next = vec!["boldos disk clean <class> --dry-run".to_string()];
    (ExitCode::Ok, e)
}

/// The owner's never-touch list as a key (a digest: the paths are not repeated).
pub(crate) fn never_key(ctx: &Ctx) -> String {
    let list = crate::prefs::text(&ctx.cfg.state, crate::prefs::NEVER_TOUCH);
    bold_proto::sha256::hex(&bold_proto::sha256::sha256(list.as_bytes()))
}

fn facts_path(ctx: &Ctx) -> PathBuf {
    ctx.dir("disk").join("facts.json")
}

/// The most temp families the kept facts hold.
const FACT_FAMILIES: usize = 10;

/// Keep the decision facts of a report (`facts`) beside the state, mode 0600: they hold names from the report.
fn keep_facts(ctx: &Ctx, report: &Value, never: &str) {
    let mut v = obj(vec![
        ("never_touch", s(never)),
        ("at", s(&fmt_ts(now_ms()))),
        (
            "complete",
            report.get("complete").cloned().unwrap_or(Value::Null),
        ),
    ]);
    for k in ["accounting", "growth", "vm_images", "temp", "home_folders"] {
        let mut x = report.get(k).cloned().unwrap_or(Value::Null);
        if let Some(Value::Arr(mut f)) = x.get("families").cloned() {
            let left = f.len().saturating_sub(FACT_FAMILIES) as f64;
            f.truncate(FACT_FAMILIES);
            x.set("families", arr(f));
            x.set(
                "more_families",
                json::n(x.num_of("more_families").unwrap_or(0.0) + left),
            );
            // The sum of the report's own rest does not cover the families left out here.
            x.set("more_kb", Value::Null);
        }
        v.set(k, x);
    }
    let path = facts_path(ctx);
    if let Err(e) = fs::create_dir_all(ctx.dir("disk"))
        .and_then(|()| crate::store::write_json(&path, &v, 0o600))
    {
        bold_proto::logeln!("bold-helperd: {} not written: {e}", path.display());
    }
}

/// The decision facts of the last `disk` report, for `disk.proposals`: what the candidates do not show. Null when no
/// report ran yet. When the never-touch list changed since, only a `why`: the kept names and sums can hold a folder that
/// is on the list now, and helperd does not follow the owner's links to find out which.
pub fn facts(ctx: &Ctx) -> Value {
    let Some(v) = crate::store::read_json(&facts_path(ctx)) else {
        return Value::Null;
    };
    if v.str_of("never_touch").as_deref() != Some(never_key(ctx).as_str()) {
        return obj(vec![(
            "why",
            s("disk.never-touch changed since the last report: run boldos disk"),
        )]);
    }
    v
}

/// The record of deletes: one JSON line each, appended and synced as a critical write (`room::append_line`: on a
/// full disk the reserve gives back a chunk, so the record lands). Its directory is root's; the file is 0644.
pub(crate) fn record(ctx: &Ctx, lines: &[Value]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = ctx.dir("disk");
    fs::create_dir_all(&dir)?;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o644)
        .open(dir.join("deletes.jsonl"))?;
    let mut text = String::new();
    for l in lines {
        text.push_str(&json::to_string(l));
        text.push('\n');
    }
    crate::room::append_line(&mut f, &text)
}

/// `disk.clean`: plan as the owner, record the intent, delete as the owner (every check again), record each
/// result. A dry run answers with the plan and changes nothing. `proof`: how the call was allowed (a Tier 2 call
/// was asked).
pub fn clean(
    ctx: &Ctx,
    class_id: &str,
    place: Option<String>,
    step: Option<Step>,
    dry_run: bool,
    proof: Proof,
    txn: &str,
) -> (ExitCode, Envelope) {
    let act = "disk.clean";
    let home = match home(ctx) {
        Ok(h) => h,
        Err(e) => return failed(act, ExitCode::Internal, &e, None),
    };
    let asked = place.as_deref().is_some_and(person_only);
    let rule = match free_rule(&ctx.cfg.state, class_id) {
        Some(r) if !asked => r,
        _ => format!("asked (proof: {})", proof.name()),
    };
    let mut w = Work::new(Op::Plan, home);
    w.class = class_id.to_string();
    w.place = place.clone().unwrap_or_default();
    w.step = step;
    let plan = match run_worker(ctx, &w) {
        Ok(v) => v
            .field("places")
            .and_then(Value::as_arr)
            .cloned()
            .unwrap_or_default(),
        Err(e) => return failed(act, ExitCode::Internal, &e, None),
    };
    if let (Some(p), true) = (&place, plan.is_empty()) {
        return failed(
            act,
            ExitCode::Usage,
            &format!("no place {p} in class {class_id}"),
            Some("boldos disk"),
        );
    }
    let safe = |p: &&Value| p.field("safe_to_delete").and_then(Value::as_bool) == Some(true);
    let (go, kept): (Vec<Value>, Vec<Value>) = plan.into_iter().partition(|p| safe(&p));
    let total: u64 = go.iter().map(kb_of).sum();
    let mut e = Envelope::new(act, true);
    let shown = kept
        .iter()
        .find(|p| place.is_some() && p.get("prune").is_some())
        .and_then(|p| p.str_of("why_not"));
    if dry_run || go.is_empty() {
        e.data = Some(obj(vec![
            ("dry_run", b(dry_run)),
            ("class", s(class_id)),
            ("step", s(step.unwrap_or(Step::Whole).name())),
            ("rule", s(&rule)),
            ("would_delete", arr(go)),
            ("kept", arr(kept)),
            ("kb", json::n(total as f64)),
            ("about", s(&human(total))),
        ]));
        // A prune BoldOS only shows, asked for by its place: it did not run.
        if let (false, Some(why)) = (dry_run, shown) {
            return not_run(e, &why);
        }
        return (ExitCode::Ok, e);
    }
    let ts = fmt_ts(now_ms());
    let line = |p: &Value, state: &str| {
        let mut l = obj(vec![
            ("ts", s(&ts)),
            ("txn", s(txn)),
            ("state", s(state)),
            ("place", s(&p.str_of("place").unwrap_or_default())),
            ("path", s(&p.str_of("path").unwrap_or_default())),
            ("class", s(class_id)),
            ("kb", json::n(kb_of(p) as f64)),
            ("rule", s(&rule)),
        ]);
        if let Some(step) = step {
            l.set("step", s(step.name()));
        }
        for k in ["kb_freed", "kept", "error", "prune", "tool_output"] {
            if let Some(x) = p.get(k) {
                l.set(k, x.clone());
            }
        }
        l
    };
    // Fail closed: no delete starts that the record does not hold.
    let intent: Vec<Value> = go.iter().map(|p| line(p, "intent")).collect();
    if let Err(err) = record(ctx, &intent) {
        return failed(
            act,
            ExitCode::Internal,
            &format!("cannot record the deletes, so none started: {err}"),
            None,
        );
    }
    w.op = Op::Delete;
    w.places = go.iter().filter_map(|p| p.str_of("place")).collect();
    let out = match run_worker(ctx, &w) {
        Ok(v) => v,
        Err(mut err) => {
            let lost: Vec<Value> = go
                .iter()
                .map(|p| {
                    let mut l = line(p, "failed");
                    l.set("error", s(&err));
                    l
                })
                .collect();
            if let Err(e) = record(ctx, &lost) {
                err.push_str(&format!("; the results line could not be written: {e}"));
            }
            return failed(act, ExitCode::Internal, &err, Some("boldos disk"));
        }
    };
    let results = out
        .field("results")
        .and_then(Value::as_arr)
        .cloned()
        .unwrap_or_default();
    let done: Vec<Value> = results
        .iter()
        .map(|r| {
            let ok = r.field("ok").and_then(Value::as_bool) == Some(true);
            // Kept whole: a check held all of it. A place that lost some entries and kept others is deleted.
            let whole = r.get("kept").is_some() && r.num_of("kb_freed").unwrap_or(0.0) == 0.0;
            line(
                r,
                match ok {
                    false => "failed",
                    true if whole || refused(r).is_some() => "kept",
                    true => "deleted",
                },
            )
        })
        .collect();
    let unrecorded = record(ctx, &done).err();
    let freed: u64 = results
        .iter()
        .map(|r| r.num_of("kb_freed").unwrap_or(0.0) as u64)
        .sum();
    let bad = results
        .iter()
        .filter(|r| r.field("ok").and_then(Value::as_bool) != Some(true))
        .count();
    let held = results.iter().find_map(refused);
    e.changed = freed > 0;
    let mut data = obj(vec![
        ("class", s(class_id)),
        ("rule", s(&rule)),
        ("results", arr(results)),
        ("kept", arr(kept)),
        ("kb_freed", json::n(freed as f64)),
        ("freed_about", s(&human(freed))),
        (
            "record",
            s(&ctx.dir("disk").join("deletes.jsonl").to_string_lossy()),
        ),
    ]);
    if let Some(v) = out.get("volume_freed_kb") {
        data.set("volume_freed_kb", v.clone());
        data.set(
            "volume_note",
            s("free space on the volume before and after; a local snapshot can hold deleted blocks for a while"),
        );
    }
    if let Some(err) = unrecorded {
        data.set(
            "unrecorded",
            s(&format!("the results line could not be written: {err}")),
        );
    }
    e.data = Some(data);
    if bad > 0 {
        e.ok = false;
        e.error = Some(format!(
            "{bad} place(s) were not fully deleted: see results"
        ));
        return (ExitCode::VerifyFailed, e);
    }
    if let Some(why) = held {
        return not_run(e, &why);
    }
    (ExitCode::Ok, e)
}

/// Why a native prune did not run: a check of the worker kept it. Another place can keep single entries and still be done.
fn refused(r: &Value) -> Option<String> {
    r.get("prune").and_then(|_| r.str_of("kept"))
}

fn not_run(mut e: Envelope, why: &str) -> (ExitCode, Envelope) {
    e.ok = false;
    e.error = Some(format!("the prune did not run: {why}"));
    (ExitCode::StateConflict, e)
}

/// The path of one place, found again as the owner (for `spotlight.exclude`), and the home folder's real path. A `place` that
/// is an absolute path is a folder of the owner's, checked by the worker (`own_folder`).
pub fn resolve(ctx: &Ctx, place: &str) -> Result<(PathBuf, PathBuf), String> {
    let home = home(ctx)?;
    let mut w = Work::new(Op::Resolve, home);
    w.place = place.to_string();
    let v = run_worker(ctx, &w)?;
    let p = PathBuf::from(v.str_of("path").unwrap_or_default());
    Ok((p, real_home(ctx)?))
}

/// The owner's home folder, by its real path.
pub fn real_home(ctx: &Ctx) -> Result<PathBuf, String> {
    let home = home(ctx)?;
    Ok(fs::canonicalize(&home).unwrap_or(home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_on_another_volume_is_refused() {
        // The home is named as `/`, so that a folder of another volume (`/dev` is devfs) is "inside" it.
        let fence = Fence::new(Path::new("/"), &[]);
        let own = |p: &str| own_folder(Path::new("/"), &fence, Path::new(p));
        assert!(own("/dev").unwrap_err().contains("another volume"));
        assert!(own("/usr/bin").is_ok(), "negative control");
    }

    /// The fence (own-Mac B4): `/Volumes` is never walked whatever the list says; an owner's entry fences its
    /// subtree by component (`~/git` is not `~/github`), also through a link to it; another volume (`/dev` is devfs)
    /// is refused; a place that does not exist is allowed (it is not walked).
    #[test]
    fn the_fence_keeps_walks_on_the_home_volume_and_out_of_never_touch_paths() {
        let home = tmp("fence");
        fs::create_dir_all(home.join("git/app")).unwrap();
        fs::create_dir_all(home.join("github")).unwrap();
        std::os::unix::fs::symlink(home.join("git"), home.join("code")).unwrap();
        let open = Fence::new(&home, &[]);
        assert!(open.allows(&home.join("git/app")));
        assert!(!open.allows(Path::new("/Volumes/Archive/x")));
        assert!(!open.allows(Path::new("/Volumes")));
        assert!(!open.allows(Path::new("/dev")), "another volume");
        assert!(open.allows(&home.join("nothing-here")));
        let data = Fence::new(&home, &["/System/Volumes/Data/Users/a/git".to_string()]);
        assert!(
            data.fenced_name(Path::new("/Users/a/git/x")),
            "one folder, two names"
        );
        let f = Fence::new(&home, &["~/code".to_string(), "/opt/analytics".to_string()]);
        assert!(
            !f.allows(&home.join("git/app")),
            "the link's target is fenced too"
        );
        assert!(!f.allows(&home.join("code")));
        assert!(
            f.allows(&home.join("github")),
            "by component, not by prefix"
        );
        assert!(!f.allows(Path::new("/opt/analytics/2026")));
        let mut sc = Scan {
            places: vec![
                place(
                    "a".into(),
                    "caches",
                    home.join("git/app"),
                    Act::ReportOnly,
                    "",
                ),
                place(
                    "b".into(),
                    "caches",
                    home.join("github"),
                    Act::ReportOnly,
                    "",
                ),
            ],
            ..Scan::default()
        };
        sc.keep_inside(&f);
        assert_eq!(sc.places.len(), 1);
        assert_eq!(sc.places[0].id, "b");
        assert!(sc.skipped[0].contains("never touched"), "{:?}", sc.skipped);
        let _ = fs::remove_dir_all(&home);
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bh-disk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::canonicalize(&d).unwrap()
    }

    /// The in-use source for a delete in a test: nothing is in use. The real `ps` and `lsof` fail on a loaded box.
    fn none_in_use() -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn sh(dir: &Path, cmd: &str) {
        let st = Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .status()
            .unwrap();
        assert!(st.success(), "{cmd}");
    }

    /// Set every mtime under `dir` to 2020, so it reads as idle.
    pub fn age(dir: &Path) {
        sh(dir, "find . -exec touch -h -t 202001010000 {} +");
    }

    /// A simulator that `boldos sim run` left behind is a `simulators` place that `disk.clean` deletes by its UDID
    /// through a fake `xcrun`; one whose run still holds its record is report only.
    #[test]
    fn a_left_behind_boldos_simulator_is_deleted_by_udid() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("sim");
        let home = root.join("home");
        let dir = bold_proto::sim::records_dir(&home);
        fs::create_dir_all(&dir).unwrap();
        let (left, busy) = (
            "0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9",
            "1A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9",
        );
        for u in [left, busy] {
            let r = bold_proto::sim::Record {
                udid: u.to_string(),
                name: format!("boldos-sim-{}", &u[..1]),
                created: 1,
                runtime: "r".into(),
                device_type: "d".into(),
                slim: true,
                command: "xcodebuild".into(),
            };
            fs::write(dir.join(format!("{u}.json")), json::to_string(&r.to_json())).unwrap();
        }
        // The busy one's run holds its record (an exclusive flock, as `boldos sim run` does).
        let held = fs::File::open(dir.join(format!("{busy}.json"))).unwrap();
        held.try_lock().unwrap();
        let xcrun = root.join("xcrun");
        fs::write(
            &xcrun,
            format!(
                "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/log\"\ncase \"$2\" in\n  list) echo \
                 '{{\"devices\":{{\"r\":[{{\"udid\":\"{left}\",\"name\":\"boldos-sim-0\",\"state\":\"Shutdown\"}}]}}}}' ;;\n\
                 esac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&xcrun, fs::Permissions::from_mode(0o755)).unwrap();
        let w = |op: Op, id: &str| Work {
            class: "simulators".to_string(),
            places: vec![id.to_string()],
            xcrun: xcrun.clone(),
            ..Work::new(op, home.clone())
        };
        let plan = work(&w(Op::Plan, ""));
        let safe = |id: &str| {
            plan.field("places")
                .and_then(Value::as_arr)
                .unwrap()
                .iter()
                .find(|p| p.str_of("place").as_deref() == Some(id))
                .and_then(|p| p.field("safe_to_delete").and_then(Value::as_bool))
        };
        assert_eq!(safe("boldos-sim-0a1b2c3d"), Some(true), "{plan:?}");
        assert_eq!(safe("boldos-sim-1a1b2c3d"), Some(false));
        // Negative control: the busy one is kept and its record stays.
        let v = work_with(&w(Op::Delete, "boldos-sim-1a1b2c3d"), &none_in_use);
        assert!(dir.join(format!("{busy}.json")).exists(), "{v:?}");
        let v = work_with(&w(Op::Delete, "boldos-sim-0a1b2c3d"), &none_in_use);
        let r = &v.field("results").and_then(Value::as_arr).unwrap()[0];
        assert_eq!(r.field("ok").and_then(Value::as_bool), Some(true), "{r:?}");
        let log = fs::read_to_string(root.join("log")).unwrap_or_else(|_| panic!("{r:?}"));
        assert!(log.contains(&format!("simctl delete {left}")), "{log}");
        assert!(!log.contains(busy), "{log}");
        assert!(!dir.join(format!("{left}.json")).exists());
        drop(held);
        let _ = fs::remove_dir_all(&root);
    }

    /// `prefs::CLEANUP_FREE` (the free-by-default classes) is exactly the regenerable classes that are not report
    /// only.
    #[test]
    fn the_free_by_default_list_matches_the_classes() {
        let mine: Vec<&str> = CLASSES
            .iter()
            .filter(|c| c.regenerable && !c.report_only)
            .map(|c| c.id)
            .collect();
        assert_eq!(mine, crate::prefs::CLEANUP_FREE);
    }

    #[test]
    fn place_ids_fit_the_id_grammar_and_are_stable() {
        let p = Path::new("/Users/x/git/My Proj/target");
        let id = place_id("target", "My Proj", p);
        assert_eq!(id, place_id("target", "My Proj", p));
        assert!(id.starts_with("target-my-proj-"), "{id}");
        let v = bold_proto::verb::find("disk.clean").unwrap();
        let args = obj(vec![("class", s("caches")), ("place", s(&id))]);
        assert!(bold_proto::verb::validate_args(v, &args).is_ok());
        for c in CLASSES {
            let args = obj(vec![("class", s(c.id))]);
            assert!(
                bold_proto::verb::validate_args(v, &args).is_ok(),
                "{}",
                c.id
            );
        }
    }

    /// The scan finds a cargo target dir by proof, whatever its name and with no Cargo.toml beside it (a hidden
    /// `CARGO_TARGET_DIR` in a worktree); a `target/` with no proof is not one; node_modules only beside its
    /// manifest; another tool's cache tag is a report-only place. Git data inside vetoes a delete; so does a build.
    #[test]
    fn build_output_is_found_beside_its_manifest_and_git_data_vetoes_it() {
        let home = tmp("scan");
        let proj = home.join("git/app-wt/lane");
        let tdir = proj.join(".state-target");
        fs::create_dir_all(tdir.join("debug")).unwrap();
        fs::write(
            tdir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
        )
        .unwrap();
        fs::write(tdir.join(".rustc_info.json"), "{}").unwrap();
        fs::write(tdir.join("debug/.cargo-lock"), "").unwrap();
        fs::write(tdir.join("debug/big"), vec![7u8; 64 * 1024]).unwrap();
        // Negative controls: a target/ beside a Cargo.toml with no proof; another tool's tagged cache.
        fs::create_dir_all(home.join("git/plain/target/debug")).unwrap();
        fs::write(home.join("git/plain/Cargo.toml"), "[package]\n").unwrap();
        fs::create_dir_all(home.join("git/plain/.pytest_cache")).unwrap();
        fs::write(
            home.join("git/plain/.pytest_cache/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# Created by pytest.\n",
        )
        .unwrap();
        // Negative control: a node_modules with no package.json beside it is not build output.
        fs::create_dir_all(home.join("git/other/node_modules")).unwrap();
        let open = Fence::new(&home, &[]);
        let sc = scan(&home);
        let built: Vec<&Place> = sc
            .places
            .iter()
            .filter(|p| p.class == "build-output")
            .collect();
        assert_eq!(built.len(), 1, "{built:?}");
        let t = built[0];
        assert!(t.id.starts_with("target-lane-"), "{}", t.id);
        assert_eq!(t.act, Act::Cargo);
        assert!(!sc.places.iter().any(|p| p.id.starts_with("node-modules")));
        assert!(sc
            .places
            .iter()
            .any(|p| p.class == "tagged-unknown" && p.path.ends_with(".pytest_cache")));
        let now = now_s();
        let z = size_place(t, &home, None);
        assert!(z.kb >= 64, "{z:?}");
        assert!(why_not(t, &z, &home, now, &open)
            .unwrap()
            .contains("in the last"));
        age(&home);
        let z = size_place(t, &home, None);
        assert_eq!(why_not(t, &z, &home, now, &open), None);
        fs::create_dir_all(tdir.join("dep/.git")).unwrap();
        age(&home);
        let z = size_place(t, &home, None);
        assert_eq!(
            why_not(t, &z, &home, now, &open).as_deref(),
            Some("it holds git data")
        );
        let _ = fs::remove_dir_all(&home);
    }

    /// A worktree with a commit on no remote, or an uncommitted change, is `worktree-unpushed`; a pushed, clean
    /// one is stale only when nothing inside changed for 14 days. Every worktree class is report only.
    #[test]
    fn an_unpushed_worktree_is_detected() {
        let Some(gitx) = git_exe() else {
            return;
        };
        let home = tmp("wt");
        let g = gitx.display();
        sh(
            &home,
            &format!(
                "{g} init -q --bare remote.git && mkdir -p git && {g} clone -q remote.git git/repo 2>/dev/null"
            ),
        );
        let repo = home.join("git/repo");
        sh(
            &repo,
            &format!("{g} commit -q --allow-empty -m one && {g} push -q origin HEAD:main"),
        );
        sh(
            &repo,
            &format!("{g} worktree add -q ../wt-pushed -b pushed && {g} worktree add -q ../wt-ahead -b ahead"),
        );
        sh(
            &home.join("git/wt-pushed"),
            &format!("{g} push -q origin pushed"),
        );
        sh(
            &home.join("git/wt-ahead"),
            &format!("{g} commit -q --allow-empty -m local"),
        );
        let find = |sc: &Scan, dir: &str| {
            sc.places
                .iter()
                .find(|p| p.path.ends_with(dir))
                .cloned()
                .expect(dir)
        };
        let sc = scan(&home);
        let ahead = find(&sc, "wt-ahead");
        assert_eq!(ahead.class, "worktree-unpushed", "{}", ahead.note);
        assert!(ahead.extra.contains(&("unpushed", "yes".to_string())));
        assert!(ahead.extra.contains(&("uncommitted", "no".to_string())));
        // Pushed and clean, but just used: active. Aged: stale.
        let mut pushed = find(&sc, "wt-pushed");
        let now = now_s();
        let z = size_of(&pushed.path, None);
        classify_idle(&mut pushed, &z, now);
        assert_eq!(pushed.class, "worktree-active");
        age(&home.join("git/wt-pushed"));
        let mut pushed = find(&scan(&home), "wt-pushed");
        let z = size_of(&pushed.path, None);
        classify_idle(&mut pushed, &z, now);
        assert_eq!(pushed.class, "worktree-stale");
        assert_eq!(
            why_not(
                &pushed,
                &Size::default(),
                &home,
                now,
                &Fence::new(&home, &[])
            )
            .as_deref(),
            Some("report only")
        );
        // An uncommitted file makes the pushed one unpushed.
        fs::write(home.join("git/wt-pushed/new.txt"), "x").unwrap();
        let p = find(&scan(&home), "wt-pushed");
        assert_eq!(p.class, "worktree-unpushed", "{}", p.note);
        // The main worktree is never a place.
        assert!(!scan(&home).places.iter().any(|p| p.path == repo));
        let _ = fs::remove_dir_all(&home);
    }

    /// DerivedData: only the named parts go; SourcePackages stays. A delete acts only on the planned class.
    #[test]
    fn a_delete_takes_named_parts_of_the_planned_class_only() {
        let home = tmp("del");
        let dd = home.join("Library/Developer/Xcode/DerivedData/App-abc");
        for part in [
            "Build/Products",
            "Index.noindex/x",
            "SourcePackages/checkouts",
        ] {
            fs::create_dir_all(dd.join(part)).unwrap();
        }
        fs::create_dir_all(home.join(".tart/vms/one")).unwrap();
        age(&home);
        let w = |class: &str, id: &str| Work {
            places: vec![id.to_string()],
            class: class.to_string(),
            ..Work::new(Op::Delete, home.clone())
        };
        // Negative control: the VM place asked for under another class is left alone.
        let v = work_with(&w("build-output", "tart-vms"), &none_in_use);
        let r = &v.field("results").and_then(Value::as_arr).unwrap()[0];
        assert_eq!(r.field("ok").and_then(Value::as_bool), Some(false));
        assert!(home.join(".tart/vms/one").is_dir());
        // Fail safe: when the in-use list cannot be read, nothing is deleted.
        let v = work_with(&w("build-output", "xcode-derived-data"), &|| {
            Err("/bin/ps failed".to_string())
        });
        assert!(
            v.str_of("error")
                .is_some_and(|e| e.contains("nothing was deleted")),
            "{v:?}"
        );
        assert!(dd.join("Build/Products").is_dir() && dd.join("Index.noindex").is_dir());
        // In use: a process argument names the part, so it stays.
        let busy = dd.join("Build").to_string_lossy().into_owned();
        let v = work_with(&w("build-output", "xcode-derived-data"), &|| {
            Ok(vec![format!("xcodebuild -derivedDataPath {busy}")])
        });
        assert!(dd.join("Build/Products").is_dir(), "{v:?}");
        let v = work_with(&w("build-output", "xcode-derived-data"), &none_in_use);
        let r = &v.field("results").and_then(Value::as_arr).unwrap()[0];
        assert_eq!(r.field("ok").and_then(Value::as_bool), Some(true), "{r:?}");
        assert!(!dd.join("Build").exists() && !dd.join("Index.noindex").exists());
        assert!(dd.join("SourcePackages/checkouts").is_dir());
        let _ = fs::remove_dir_all(&home);
    }

    /// The search for tart homes stops at its limit: the report is not complete, and what it located is not whole.
    #[test]
    fn a_cut_search_makes_the_report_not_complete() {
        let home = tmp("cut");
        let read = |v: &Value| {
            let whole = v
                .field("accounting")
                .and_then(|a| a.field("located_whole"))
                .and_then(Value::as_bool);
            (v.field("complete").and_then(Value::as_bool), whole)
        };
        let report = || work(&Work::new(Op::Report, home.clone()));
        assert_eq!(read(&report()), (Some(true), Some(true)));
        for i in 0..201 {
            fs::create_dir(home.join(format!("d{i}"))).unwrap();
        }
        let v = report();
        let vm = v.field("vm_images").unwrap();
        assert_eq!(vm.field("search_cut").and_then(Value::as_bool), Some(true));
        assert_eq!(read(&v), (Some(false), Some(false)));
        let _ = fs::remove_dir_all(&home);
    }

    /// Every step helperd can send comes back the same from the worker's argv, and so do no step and a mark. Another name
    /// is refused, and so are marks that cannot be read.
    #[test]
    fn every_step_survives_the_argv() {
        let steps = Step::NAMES.map(|(s, _)| Some(s));
        for step in steps.into_iter().chain([None]) {
            let mut w = Work::new(Op::Delete, PathBuf::from("/Users/x"));
            w.step = step;
            w.sweep = sweep::Ask {
                deep: true,
                dirs: vec![PathBuf::from("/Users/x/rs a:b,c")],
            };
            w.marks = vec![Mark {
                place: "target-a".into(),
                path: "/Users/x/git/a b/target".into(),
                class: "build-output".into(),
                kind: crate::markfile::MarkKind::Keep,
                by: "agent".into(),
                proof: "none".into(),
                at_ms: 1,
                until_ms: Some(2),
                why: None,
            }];
            let mut argv = w.argv().split_off(1);
            let back = Work::from_argv(&argv).unwrap();
            assert_eq!((back.step, back.marks), (step, w.marks));
            assert_eq!(back.sweep, w.sweep);
            let mut cut = argv.clone();
            *cut.last_mut().unwrap() = "[{}]".to_string();
            assert_eq!(Work::from_argv(&cut).unwrap_err(), "bad marks");
            argv[7] = "prune".to_string();
            assert_eq!(Work::from_argv(&argv).unwrap_err(), "unknown step prune");
        }
        // The steps a person may name are in the table.
        let verb = bold_proto::verb::find("disk.clean").unwrap();
        let arg = verb.args.iter().find(|a| a.name == "step").unwrap();
        let bold_proto::verb::ArgKind::Enum(names) = arg.kind else {
            panic!("{:?}", arg.kind);
        };
        for n in names {
            assert!(Step::parse(n).is_ok(), "{n}");
        }
    }

    /// A prune a person chose: it runs in the home folder, only on the folder BoldOS sized, and never beside a program
    /// that uses the cache.
    #[test]
    fn a_chosen_native_prune_runs_only_when_its_cache_is_free() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp("native");
        let root = home.join("root");
        let bin = root.join("opt/homebrew/bin");
        let cache = home.join("Library/Caches/go-build");
        for d in [&bin, &cache.join("00"), &home.join("other")] {
            fs::create_dir_all(d).unwrap();
        }
        let says = |env: &str, clean: &str| {
            let text = format!(
                "#!/bin/sh\ncase $1 in env) {env};; *) echo \"$* $(/bin/pwd -P)\" >> '{}/log'; {clean};; esac\n",
                home.display()
            );
            fs::write(bin.join("go"), text).unwrap();
            fs::set_permissions(bin.join("go"), fs::Permissions::from_mode(0o755)).unwrap();
        };
        let ran = || fs::read_to_string(home.join("log")).unwrap_or_default();
        let mut w = Work::new(Op::Delete, home.clone());
        w.class = "caches".into();
        w.places = vec!["native-go".into()];
        w.tool_root = root.clone();
        let go = |w: &Work, l: InUse| {
            let v = work_with(w, l);
            v.field("results").and_then(Value::as_arr).unwrap()[0].clone()
        };
        let kept = |w: &Work, l: InUse, why: &str| {
            let v = go(w, l);
            assert!(v.str_of("kept").is_some_and(|k| k.contains(why)), "{v:?}");
            assert_eq!(ran(), "", "{why}");
        };
        let default = format!("echo '{}'", cache.display());
        says(&default, "exit 0");
        let list = |x: &str| {
            let x = x.to_string();
            move || Ok(vec![x.clone()])
        };
        kept(
            &w,
            &list("runs:/opt/homebrew/bin/gopls"),
            "gopls is running",
        );
        kept(&w, &list(&cache.join("00/x").to_string_lossy()), "open");
        // The check just before the run counts, not only the first one: a build that starts between, a check that fails.
        let calls = std::cell::Cell::new(0);
        let second = |then: Result<Vec<String>, String>| {
            calls.set(0);
            let calls = &calls;
            move || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    Ok(Vec::new())
                } else {
                    then.clone()
                }
            }
        };
        kept(&w, &second(Ok(vec!["runs:go".into()])), "go is running");
        kept(&w, &second(Err("ps failed".into())), "cannot tell");
        // Its config puts the cache in another folder, or it does not say.
        says(&format!("echo '{}/other'", home.display()), "exit 0");
        kept(&w, &none_in_use, "another folder");
        says("exit 1", "exit 0");
        kept(&w, &none_in_use, "does not say");
        says(&default, "exit 0");
        let mut never = w.clone();
        never.never = vec!["~/Library/Caches/go-build/00".into()];
        kept(&never, &none_in_use, "never touched");
        // A repository or a file with the tool's name is not the tool.
        let v = go(&w, &list("/Users/x/git/go"));
        assert!(v.field("ok") == Some(&b(true)) && v.get("kept").is_none());
        assert_eq!(ran(), format!("clean -cache {}\n", home.display()));
        // A failure says why, with no path.
        says(
            &default,
            "echo 'go: open /Users/x/secret: denied' >&2; exit 1",
        );
        let e = go(&w, &none_in_use).str_of("error").unwrap();
        assert!(e.contains("exit 1): go: open <path> denied"), "{e}");
        // brew and pnpm are only shown, also when a person names them.
        fs::create_dir_all(home.join("Library/Caches/Homebrew")).unwrap();
        fs::copy(bin.join("go"), bin.join("brew")).unwrap();
        fs::remove_file(home.join("log")).unwrap();
        w.places = vec!["native-brew".into()];
        kept(&w, &none_in_use, "BoldOS only shows it");
        let _ = fs::remove_dir_all(&home);
    }

    /// The time of a report counts from before the search. A search that took it all leaves a report that says it is cut,
    /// and the git checks stop at their part of it.
    #[test]
    fn a_slow_search_leaves_a_cut_report() {
        let home = tmp("slow");
        fs::create_dir_all(home.join("git/app/src")).unwrap();
        fs::create_dir_all(home.join("Photos/a")).unwrap();
        fs::write(home.join("Photos/a/x"), vec![1u8; 1 << 20]).unwrap();
        let fence = Fence::new(&home, &[]);
        let w = Work::new(Op::Report, home.clone());
        let read = |start: Instant, until: Option<Instant>| {
            let sc = scan_with(&home, true, Path::new(""), &fence, until);
            let cut = sc.cut;
            let v = report_json(sc, &home, now_s(), &fence, &w, start);
            let homes = v.field("home_folders").unwrap().field("cut").cloned();
            (cut, v.field("complete").cloned(), homes)
        };
        let now = Instant::now();
        assert_eq!(read(now, None), (false, Some(b(true)), Some(b(false))));
        let old = now.checked_sub(BUDGET).unwrap();
        assert_eq!(read(old, Some(old)), (true, Some(b(false)), Some(b(true))));
        // The git checks stop by themselves too, with no worktree listed as checked.
        let mut sc = Scan::default();
        worktrees(&home, &[home.join("git/app")], &mut sc, Some(old));
        assert!(sc.places.is_empty() && (sc.cut || git_exe().is_none()));
        let _ = fs::remove_dir_all(&home);
    }

    /// helperd's limit leaves the worker time after its own, and a report's worker that a kill does not end is not
    /// waited for.
    #[test]
    fn the_worker_has_time_to_write_and_a_stuck_report_is_left_behind() {
        for min in [14, 60] {
            let own = Duration::from_secs(min * 60);
            assert!(worker_limit(own) >= own + Duration::from_secs(60).max(own / 12));
        }
        assert!(worker_opts(Op::Report, None).reap_detached);
        assert!(!worker_opts(Op::Delete, None).reap_detached);
    }

    /// `info.plist` is XML: a workspace whose path has a character that XML escapes is found, and a gone one is named as
    /// it was.
    #[test]
    fn a_workspace_with_an_escaped_character_in_its_path_is_found() {
        let home = tmp("plist");
        let dir = home.join("dd/App-abc");
        fs::create_dir_all(&dir).unwrap();
        let ws = home.join("git/R&D <\"it's\"> &lt;/App.xcodeproj");
        fs::create_dir_all(&ws).unwrap();
        let xml = ws.to_string_lossy().replace('&', "&amp;");
        let xml = xml.replace('<', "&lt;").replace('>', "&gt;");
        let xml = xml.replace('"', "&quot;").replace('\'', "&apos;");
        fs::write(
            dir.join("info.plist"),
            format!("<dict>\n<key>WorkspacePath</key>\n<string>{xml}</string>\n</dict>"),
        )
        .unwrap();
        assert_eq!(derived_orphan(&dir, &home), None);
        fs::remove_dir_all(&ws).unwrap();
        let why = derived_orphan(&dir, &home).unwrap();
        assert!(why.contains(&*ws.to_string_lossy()), "{why}");
        let _ = fs::remove_dir_all(&home);
    }

    /// A program that uses a folder with a non-ASCII letter in its path is seen, by its arguments and by its open file.
    #[test]
    fn a_folder_with_a_non_ascii_name_is_seen_in_use() {
        let home = tmp("utf8");
        let dir = home.join("git/caf\u{e9}/node_modules");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), "x").unwrap();
        let mut user = Command::new("/usr/bin/tail")
            .arg("-f")
            .arg(dir.join("f"))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = user.id().to_string();
        let sees = |exe: &str, args: &[&str]| {
            // The program may need a moment to start and to open its file.
            (0..100).any(|_| {
                let o = lister(exe, args).output().unwrap();
                let lines: Vec<String> = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(String::from)
                    .collect();
                let seen = in_use(&lines, &dir);
                if !seen {
                    std::thread::sleep(Duration::from_millis(50));
                }
                seen
            })
        };
        let ps = sees("/bin/ps", &["-ww", "-o", "args=", "-p", &pid]);
        let lsof = sees(
            "/usr/sbin/lsof",
            &["-b", "-nP", "-w", "-F", "n", "-p", &pid],
        );
        let _ = user.kill();
        let _ = user.wait();
        assert_eq!((ps, lsof), (true, true), "(ps, lsof)");
        let _ = fs::remove_dir_all(&home);
    }

    /// A plan sizes only the places it was asked for, and looks for git worktrees only when their class is asked for.
    #[test]
    fn a_plan_sizes_only_what_it_was_asked_for() {
        let home = tmp("plan");
        let at = |id: &str, class: &'static str| {
            place(id.into(), class, home.join(id), Act::ReportOnly, "")
        };
        let sized = |class: &str, id: &str| {
            let mut w = Work::new(Op::Plan, home.clone());
            (w.class, w.place) = (class.into(), id.into());
            let seen = std::cell::RefCell::new(Vec::new());
            let places = vec![
                at("pip", "caches"),
                at("uv", "caches"),
                at("vms", "vm-disk"),
                at("wt", "worktree-stale"),
            ];
            let now = now_s();
            let v = plan(places, &w, &home, now, &Fence::new(&home, &[]), &|p| {
                seen.borrow_mut().push(p.id.clone());
                Size {
                    last_used: now,
                    ..Size::default()
                }
            });
            let rows = v.field("places").and_then(Value::as_arr).unwrap().len();
            (seen.into_inner().join(" "), rows, w.reads_worktrees())
        };
        assert_eq!(sized("caches", "pip"), ("pip".into(), 1, false));
        assert_eq!(sized("caches", ""), ("pip uv".into(), 2, false));
        // Only its size says that a worktree is active.
        assert_eq!(sized("worktree-active", ""), ("wt".into(), 1, true));
        assert_eq!(sized("", ""), ("pip uv vms wt".into(), 4, true));
        let _ = fs::remove_dir_all(&home);
    }

    /// A delete that stops part way counts only what went: the leftover it renamed aside still holds the rest.
    #[test]
    fn a_part_way_delete_counts_only_what_went() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp("part");
        let proj = home.join("git/app");
        let t = proj.join("target");
        let stuck = t.join("debug/build/x/out");
        fs::create_dir_all(&stuck).unwrap();
        fs::write(
            t.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
        )
        .unwrap();
        fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        fs::write(t.join("debug/.cargo-lock"), "").unwrap();
        fs::write(stuck.join("f"), vec![7u8; 1 << 20]).unwrap();
        age(&home);
        // Its file cannot be removed.
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o555)).unwrap();
        let full = size_of(&t, None).kb;
        let w = Work {
            places: vec![place_id("target", "app", &t)],
            class: "build-output".to_string(),
            ..Work::new(Op::Delete, home.clone())
        };
        let v = work_with(&w, &none_in_use);
        let r = &v.field("results").and_then(Value::as_arr).unwrap()[0];
        assert_eq!(r.field("ok").and_then(Value::as_bool), Some(false), "{r:?}");
        let left = fs::read_dir(&proj)
            .unwrap()
            .flatten()
            .next()
            .unwrap()
            .path();
        assert!(crate::cargo_target::is_reap_leftover(&name_of(&left)));
        let rest = size_of(&left, None).kb;
        assert!(rest >= 1024, "{rest}");
        assert_eq!(r.num_of("kb_freed"), Some((full - rest) as f64), "{r:?}");
        let _ = fs::set_permissions(
            left.join("debug/build/x/out"),
            fs::Permissions::from_mode(0o755),
        );
        let _ = fs::remove_dir_all(&home);
    }

    /// An answer that was cut says so: its exit code alone gives no cause.
    #[test]
    fn a_cut_answer_of_the_worker_is_named() {
        let o = bold_proto::exec::Outcome {
            code: Some(0),
            stdout: "{\"places\":[".to_string(),
            stdout_cut: true,
            ..Default::default()
        };
        let e = answer_of(&o).unwrap_err();
        assert!(e.contains("was cut"), "{e}");
    }

    /// A worktree that was not sized in full has no known age: it is not called stale, and no date is made up.
    #[test]
    fn a_worktree_without_a_full_size_is_not_stale() {
        let now = now_s();
        let judged = |last_used: u64, partial: bool| {
            let path = PathBuf::from("/Users/x/git/wt");
            let note = "all pushed, clean";
            let mut p = place("wt".into(), "worktree-stale", path, Act::ReportOnly, note);
            let z = Size {
                last_used,
                partial,
                ..Size::default()
            };
            classify_idle(&mut p, &z, now);
            let v = place_json(&p, Some((z, None)));
            (p.class, p.note, v.str_of("last_used").is_some())
        };
        let old = now - 30 * 86_400;
        for (last, dated) in [(0, false), (old, true)] {
            let (class, note, has) = judged(last, true);
            assert_eq!((class, has), ("worktree-active", dated), "{note}");
            assert!(
                note.contains("not sized in full") && !note.contains("ago"),
                "{note}"
            );
        }
        // What the cut walk did see is enough to call it active; a full walk still finds a stale one.
        let (class, note, _) = judged(now, true);
        assert!(class == "worktree-active" && note.contains("0 day(s) ago"));
        assert_eq!(judged(old, false).0, "worktree-stale");
    }
}
