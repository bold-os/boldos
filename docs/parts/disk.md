# Disk report, cleanup and Spotlight exclusions

`boldos disk` says what fills the owner's home folder and what is safe to delete. `boldos disk clean` deletes one
class of regenerable files, after a set of safety checks. `boldos spotlight exclude` keeps a folder out of the
Spotlight index, and `include` takes that back. `boldos disk tm exclude` does the same for Time Machine. The SSD wear monitor is in `docs/parts/guard.md`.

## How it works

### Who reads the files

helperd is root, but it does not read or delete the owner's files as root. It starts its own binary with
`--disk-worker` under the owner's uid and primary gid, with a clean environment (`PATH` and `HOME` only). The worker
refuses to run as root. Git runs as the owner too, with no `GIT_*` variables from anyone, no fsmonitor and no hooks.

### The report: `boldos disk`

The worker looks at a fixed list of places under the owner's home folder (`fixed()` in
`crates/bold-helperd/src/disk.rs`). It also searches the code roots (`CODE_ROOTS`, six levels deep, and
`~/.cargo/build`) for build output and git repositories. A cargo target dir counts by proof, whatever its name and
wherever it is (next section). A `node_modules/` counts only beside a `package.json`. A hidden folder is checked
for a proof or a cache tag but not entered, and `.git` is not looked at. A folder with a valid cache tag
(`CACHEDIR.TAG`) from another tool (pytest, mypy, ruff, Gradle, uv) is a `tagged-unknown` place. That class is
report only, because the spec calls a tag a hint.

Each item has a `place` id, a `class`, an about size, `last_used` (the newest mtime inside, left out when nothing was
read), `safe_to_delete` and
`why_not`. A place id is never a path: the worker finds the path again from the id on every call. The report also
has `complete`, the class totals, the disk wear lines and the local snapshot count by kind (`time_machine`,
`os_update`, `other`). Time Machine thins its own snapshots. Thinning does not remove an OS update snapshot.

The classes are `CLASSES` in `disk.rs`: `boldos disk` prints each one with what it holds. A class has two flags:

- **Regenerable**: a build, a download or the tool itself makes the files again (build output, caches, simulators).
- **Report only**: `disk clean` never deletes it. Every git worktree class is report only.

**`~/.cache` is not one place.** Tools keep state there as well as caches: session managers, chat apps, keys and
downloaded models. Only the folders in `DOT_CACHE_PARTS` (`pip`, `uv`, `go-build`, `yarn` and a few more) are
`caches` places, one place each (`dot-cache-<name>`). The other folders in `~/.cache` are not places, so
`disk clean` never touches them.

**Downloaded models are the `models` class**: `~/.cache/huggingface/hub`, `~/.ollama/models`, `~/.lmstudio/models`
and `~/.cache/lm-studio/models`, when they exist. A model can be read for weeks without a change, so the idle rule
does not show that it is unused, and a new download can take hours. The class is not regenerable, so each delete is
asked by default. Ollama's folder goes as a whole or not at all (its blobs are shared between models).

### How an agent decides with the report

1. Read `growth` first: a new folder or family is often the whole cause.
2. Read `accounting` and `home_folders`. When `unaccounted_kb` is large, say so. A `denied` folder has an unknown size: never
   call it small or empty.
3. For a VM, **judge clones as a group**: compare `alone_kb`, the group's `frees_kb` and its `sets`. Never add up
   `mapped_kb` or the size of a VM folder.
4. For temp files, compare `idle_kb` with `kb`, and look at `largest`. Idle is not unused.
5. `partial`, `uncertain` and `at_least` mark a figure that is not whole. Say so when you use it.
6. VM images and temp files are report only. Show the person the figures and let them decide.

### Unaccounted: `data.accounting`

The report looks at a list of places, not at the whole volume. `accounting` says how much it leaves out
(`crates/bold-helperd/src/unaccounted.rs`):

- `volume_used_kb` is measured: `df` of the home folder's volume (that volume alone, not the whole APFS container).
- `located_kb` is about: the class totals, with the blocks of the VM images counted once, the images outside the
  places added, and the home folders' `rest_kb`. Other clones still count once per copy, so it can be too high. A place that holds images and was not sized in full gives only
  its images, because nobody knows how much of its walked size is images.
- `unaccounted_kb` is the difference, so it is an **estimate** (`estimate: true`). `can_contain` says what can be in
  it: installed apps, other users, the system, the blocks that local snapshots hold, never-touch folders, and home
  folders that could not be read. `located_whole: false` says that a walk or a search was cut, or that a folder was denied.
- It is `null` with a `why` when `df` fails, or when the located sum is larger than the used space. It is never a guess.

Do not read a large figure as waste. It says where this report cannot help, and that another tool has to look.

### The deep sweep: `data.sweep`

The code roots are a fixed list, so build output in any other folder of the home was once not seen: on a developer's Mac
(2026-12-26) `~/rs-m5/target` held about 520 GiB, and the report did not name it. So the first report also sweeps the whole
home folder for build output (`crates/bold-helperd/src/sweep.rs`), by the same proofs.

- **Slow once, then cheap.** The sweep keeps the folders that directly held build output (`sweep.json`). Every later call
  only lists those, so a new target dir beside an old one is found with no walk. A new sweep is due after 7 days, after
  24 hours when the last one was cut, and when `disk.never-touch` changes.
- **What it never enters**: the fence, another volume, `~/Library`, hidden folders, `node_modules`, build output itself, a
  folder whose content is only in the cloud, and, without Full Disk Access, the folders of `ASKED` (next section).
- **Bounded**: 5 minutes (`SWEEP_BUDGET`), 3 million folders, 16 levels. A sweep that was cut says why in `cut` and in
  `skipped`, and adds to the folders of the one before.
- **More care outside the code folders.** A place that only the sweep found has `found_by: "sweep"`. The automatic pass only
  proposes it, unless the owner marked it or it is a leftover of BoldOS's own delete.
- `kb_found_by_sweep` in a class is the part that only the sweep found. The growth has it as its own row and does not call
  it new.

### How fast it is

All the large walks (a place's size, the search, the sweep, the home folders) read folders through
`crates/bold-helperd/src/fastwalk.rs`: macOS gives the names, sizes and times of many files in one call
(`getattrlistbulk`, through the vendored crate `dua-core`), and up to 8 threads read folders at the same time. A small folder
stays on one thread. The git checks of the worktrees run up to 8 at a time too. The same full report with the deep sweep, on a
developer's Mac with 12.5 million entries and about 320 worktrees (2026-12-26), took 566 s before this and 183 s after, with
the same places. Both ran by hand as the user, on a Mac in use.

There is no cache of the scan. macOS keeps a log of changed folders (FSEvents), and some tools read only what it names. Measured
on a developer's Mac that builds all day (2026-12-26), the log needed 30 s to go back 8 million events, about half an hour of
its work, and then said that events were lost, so a full scan was needed anyway. A full read of its home folder, 12.5
million entries, took 76 s. A smaller home is read in seconds.

### Home folders: `data.home_folders`

Each top-level folder of the owner's home, the largest first, so the owner's own files are not one unknown
(`crates/bold-helperd/src/homedirs.rs`). `Library` and `git` are shown one level down, and so is every other folder of 10 GB
or more (`BIG_KB`).

- **Report only.** A row has a `folder` name and no `place` id, so no verb (`disk clean`, `disk mark`, an exclusion) takes it.
- **`kb` and `rest_kb`.** `kb` is the whole folder. `rest_kb` is the part in no place and no VM image of this report. Only
  `rest_kb` goes in `located_kb`, so no byte counts twice. The walk does not enter a folder that the report sized as a
  place: it takes that size. A file with more than one hard link counts once: in the place or temp folder that has it,
  else in the first folder that has it.
- **Denied is never small or empty.** A folder that macOS or its permissions refuse has `denied: true`, `kb: null` and a
  `why`. Refused folders come first. A folder with a refused one deeper inside has `denied_inside` and `partial`: its
  size is at least that. `denied` lists the paths of folders (20 at most), `denied_folders` counts all, also single files.
  `unread_inside` counts what failed for another reason.
- **It asks no privacy question.** Without Full Disk Access, macOS can ask the person when a program opens `Documents`,
  `Library/Containers` and a few others (`ASKED`), and the open waits for the answer. So the worker first lists
  `~/Library/Application Support/com.apple.TCC`, which macOS refuses without a question. The worker opens the folders of
  `ASKED` only when that list works. After any error, also "not found", they show as denied, and `no_full_disk_access` is true. BoldOS does not ask for Full Disk
  Access.
- **The fence holds** at every level: a never-touch path and another volume are counted (`never_touch`,
  `other_volumes_inside`), not named and not entered. A folder whose content is only in the cloud is not listed, because that
  would fetch it (`cloud_only_inside`).
- **Time.** It runs last, in what is left of `BUDGET`, `Library` and `git` first. `cut` marks a folder it did
  not finish. At most 60 folders and 30 inside one are listed; the rest are `more_folders` and `more_kb`.
- `places_cut` is true when the search for places or images was cut: their bytes can then be in `rest_kb`.

### Growth: `data.growth`

Each report leaves its totals in `<state>/disk/history.json` (`crates/bold-helperd/src/growth.rs`) and compares itself
with the report from about 24 hours ago (18 to 48) and from about 7 days ago (5 to 9). Each window has `since`, the real
`hours`, `volume_used_change_kb` (measured) and `grew`, the largest growth first.

- A row's `kind` is `class` (without the VM images in it), `temp` (a family, the same), `home` or `vm-images`: the blocks of all tart images,
  each counted once. What one image or one tart home frees is **not** compared: that figure rises when a clone is
  deleted, and the disk did not grow then. `new_vm_images` names the images the older report did not have. Look them
  up in `vm_images`: `alone_kb` says what each added at most.
- A `home` row is a home folder's `rest_kb`, also for the folders in `Library` and `git`. A folder and a folder in it are both rows:
  do not add them up. A folder inside another large one has no row, because it is shown only while that one is large.
- `new: true`: the older scan was whole and did not have it. `at_least: true`: the older list may have left it out, so it
  grew by this much or more. `uncertain: true`: one of the two sizes was cut, or another number of folders inside could not be read, so the growth
  can be the scan and not the disk.
- `not_comparable`: the older scan did not reach it, or did not size it. Nobody can say if it grew.
  `new_vm_images` is `null` when the older search for tart homes was cut.
- A change of `disk.never-touch` starts the history again: totals of another scope do not compare.
- Growth under 64 MiB is not listed. What shrank is not listed.
- A `boldos disk` run and the daily report (next part) each leave a point. With none in a window, `since` is `null`
  and `why` says so.
- The file is small: one point an hour for a day, one per 6 hours for 9 days, 64 points at most. Only root
  reads the file (mode 0600), because it holds names from the report.

### The daily report (`daily.rs`)

A timer in helperd (every 5 minutes on a Mac; none in tests) runs the same report once a day, so `growth` always has an
earlier point. `boldos prefs set disk.daily-report off` stops it; the default is `on`, also with the personal preset. It deletes
nothing and sends nothing off the Mac. It writes only `history.json`, `facts.json` and its own state.

- **When.** 24 hours after the newest report of the same never-touch list, also one a person asked for. Its gate is the
  pass's gate for quiet work: AC power, not hot, Low Power Mode off, and a quiet Mac. After 6 hours of waiting for
  quiet it needs only the power (`starved`). A run that gave way or was stopped waits an hour from its
  end. After failed runs the wait doubles each time, a day at most.
- **Alone.** It holds the `disk` lock and does not start while a cleanup or a report runs. The automatic pass waits for
  it, except at critical free space.
- **Never in the way.** `boldos disk`, `boldos disk clean` and a pass at critical free space stop its worker and go on.
- **Stops by itself.** Every 30 seconds a run looks at the power part of the gate and at `disk.daily-report`. When the power
  part says no twice in a row, or the preference is off, its worker is killed (`stopped`).
- **Bounded.** The worker is throttled (`taskpolicy -b`), has 60 minutes from its start, the search for places
  included, and is killed 5 minutes later. A worker that a kill does not end (stuck in the kernel on a dead volume) is left
  behind, so the lock is free all the same.
- **Records.** Events `disk.daily` (`done`, `failed`, `gave-way`, `stopped`), with no name from the report. `verify` shows one info line
  (`disk daily`): the last run and why the next one waits.

### Temp folders: `data.temp`

Build tools and tests leave files in the temp folders, and no cleanup of BoldOS looks there. The report shows them
(`crates/bold-helperd/src/tempfam.rs`), and only shows them:

- **Three roots, fixed in the code**: the per-user temp folder (`T`), the per-user cache folder (`C`), both from
  `getconf`, and `/private/tmp` (`tmp`). Only the entries that the owner's uid owns are sized. Another user's entries are
  counted (`other_users_entries`), not sized. A volume mounted there (a disk image, a share) is counted
  (`other_volumes`) and never walked. macOS still answers one `lstat` for its mount point, and a dead share can make that
  slow.
- **By name family.** A family is the name with its random suffix and digits taken out: `instruments*.ktrace`,
  `bold.*`, `claude-*`. It is a guess from the name alone. Each family has `kb`, `entries`, `newest` and `oldest` (an
  entry's time is the newest mtime inside it), `idle_kb` and `idle_entries` (no change for `IDLE_HOURS`), and
  `largest`, the path of its largest entry. At most `LIST_CAP` families are listed; the rest are one sum (`more_kb`).
- **Nothing can delete them.** The class `temp` is report only, and a family has no `place` id, so no verb takes one.
- The names and paths go only where the rest of the report goes. No file content is read.
- `partial` is true when the time ran out or a folder could not be read. Then a size is at least that.

Idle is not unused: a program can read an old file, or hold it open. The report does not run `lsof` for temp entries.

### VM images: `data.vm_images`

A clone of a VM shares its blocks with the first one until one of them writes. So the size of a VM folder says little:
23 images on one Mac read as 673 GiB and held 224 GiB, and ten of them shared one 23 GiB base. The report lists each
image with what it physically holds (`crates/bold-helperd/src/vmdisk.rs`):

- **Found by proof**: a folder with the regular files `config.json` and `disk.img`, in `vms/<name>/` or in
  `cache/OCIs` of a tart home. An image in a temp folder is found by the walk of the temp folders (`kind: temp`). `~/.tart` is always read. Other tart homes are searched for under the home folder: four
  levels (one in a git repository), 20,000 folders and 10 s at most, no hidden folder, no `node_modules` or `target`, and not the folders in
  `NOT_SEARCHED` (`Documents`, `Library` and so on: macOS asks the person before a program reads some of them). A link (`~/.tart` or its `vms`)
  is taken by its target, which must be under the home folder and not fenced, and one `disk.img` counts once. Only
  tart's layout is known. Parallels, VirtualBox, Lima and Colima stay one place each, sized by blocks.
- **Per image**: `mapped_kb` (the blocks it maps), `alone_kb` (the blocks no other listed image maps: what a delete
  of only this image frees), `last_used` (the mtime of `disk.img`) and `group`.
- **Groups** (images that share 64 MiB or more, also through a third one): the `members`, `shared_kb`, `frees_kb`
  (what a delete of the whole group frees) and `sets`, the largest shared parts with exactly the images that map each.
- **`homes`**: what each tart home frees as a whole. `physical_kb` counts each block once; `sum_of_sizes_kb` once per image.
- **The rule: judge clones as a group.** `alone_kb` near zero does not say that an image is worthless to delete: its
  blocks come back when the last image that maps them goes. A large `mapped_kb` does not say that a delete frees
  it. Every figure is an upper limit, because a copy outside the list or a local snapshot can hold the blocks too.
- **How.** The data ranges of each file (`lseek` with `SEEK_DATA` and `SEEK_HOLE`) are mapped to device offsets
  (`fcntl` with `F_LOG2PHYS_EXT`), then the maps are compared. No content is read, no root is needed, and both calls
  are nix's safe wrappers (no new unsafe site). `unmapped_kb` is data with no device offset yet (a VM that runs).
- `search_cut` is true when the search for tart homes stopped at a limit: an image may be missing from the list, so
  `complete` is false.
- All images together may have 4 million block ranges (`RANGE_CAP`, about 200 MB at the peak).
- `partial` is true when a map stopped at a limit, on the part and on every image, because one cut map makes the
  others unsure. Then `mapped_kb` is at least that, and an `alone_kb`
  can be too high, because a block that is shared can look unshared.

**Report only.** An image has an `image` id, not a `place` id, and no verb takes it. `disk clean vm-disk` acts on the
places it had before (`~/.tart/vms` as a whole, and the other tools' folders). A place that holds listed images also has
`vm_images_free_kb`: what a delete of all of them frees, beside the size walk's `kb`.

### Never touch: what no walk enters

The disk worker walks only the boot data volume, under the owner's home folder (2026-12-21, own-Mac step B4,
`diskbase::Fence`). The one exception is the three temp roots above, for the report only (2026-12-22): the list is fixed
in `tempfam::roots`, a per-user folder counts only under `/private/var/folders`, and the fence below applies to the roots
and to each entry. Before any place is sized, planned, deleted, listed for the automatic pass, or excluded from Spotlight or
Time Machine, the fence drops it when it is:

- on another volume than the home folder (another device number), or anywhere under `/Volumes`, whatever the
  preferences say;
- under one of the owner's never-touch paths, `boldos prefs set disk.never-touch ~/git:~/archive:/Users/me/analytics`.
  Each entry is `/…` or `~/…` (the owner's home), with no `.` or `..` part and no `"`, `\`, `{` or `}`, at most 32 entries and
  4096 bytes in all, joined by `:`. Put a value with a space in quotes. An entry matches
  by component (`~/git` does not fence `~/github`), and also in its real form, so a link to a fenced folder is fenced.

**Inside a place that goes, a never-touch folder stays too** (`Fence::spares`; the places marked `keep` hold in the same
check). A place that is deleted as a whole and holds such a folder is kept. A place that is emptied entry by entry
(`~/Library/Caches`) keeps the entry that is, or holds, the folder. The plan and the result say so in `kept` or `why_not`. The
size of a place still counts what is kept in it.

When `decisions.json` is damaged, nobody knows the list. Then no disk work starts: the report, a clean, a mark and the
automatic pass answer with the reason (`prefs::never_touch`).

A dropped place is left out of the report with a `skipped` line. A clean, a mark or an exclusion of it finds no such
place and changes nothing. The build-output search does not enter a fenced code root or a fenced folder in one.
Adding a path is not asked, unless it is a whole top-level folder (`/Users`, `/Library`) or a whole home folder: that
stops most reports and cleanups, so it rises to Tier 2 (asked). The check goes by the name: a link to such a folder is not
seen. Taking one out lets BoldOS walk it again, so it rises to Tier 2 (asked). BoldOS 0.1.91 and
older do not know this preference: after a rollback to one of them the list stays in `decisions.json` but fences
nothing. The free-space reading (`statfs` of the data volume) is not a walk and is not fenced.

The in-use check (`ps` and `lsof`, before a delete) lists the whole Mac's processes and open files, as before; it
does not walk folders. `lsof` runs with `-b`: it reads names from the kernel's file tables and never calls `stat`,
`lstat` or `readlink` on an open file, so a slow or wedged external volume does not block it. The other `lsof` runs
in helperd ask the kernel about one process (`update`, `-p`), TCP listeners (`expose`), or BoldOS's own release
folder (`prune`, `+D`), never another volume. `lsof` refuses `-b` with `+D`, so prune's run does read the mount
table, and a wedged external volume can hold it to its 60 s timeout; prune then counts the release as in use and keeps
it.

Tests: `disk::tests::the_fence_keeps_walks_on_the_home_volume_and_out_of_never_touch_paths`, and in `tests/disk.rs`
`never_touch_paths_are_not_walked_cleaned_or_excluded` and
`a_clean_leaves_a_never_touch_folder_and_a_marked_project_inside_a_place`. Not tried on a Mac with a real external
volume.

### Cargo target dirs

Per-agent git worktrees each build their own target dir. Measured on a developer's Mac (2026-12-20), they grew
about 95 GB a week; one cleanup freed 142 GiB from 28 target dirs. The cleaner before this one missed the largest
(46 GB), because it was a custom `CARGO_TARGET_DIR` with no `Cargo.toml` beside it. So a target dir is now found by
proof (`crates/bold-helperd/src/cargo_target.rs`):

- **Proof.** `CACHEDIR.TAG` is a regular file (not a link), starts with the 43-byte signature of the spec and says
  "created by cargo". It needs `.rustc_info.json` or a profile dir that holds a cargo lock file beside it. Cargo
  tags only a dir it creates itself, so an untagged dir also counts when it has `.rustc_info.json` and a profile dir
  with a fingerprint dir. Two layouts count: the one before cargo 1.100 (`<profile>/.fingerprint`) and the one from
  1.100 on (`<profile>/build/<pkg>/<hash>/fingerprint`). A tag alone, or `.rustc_info.json` alone, is no proof.
- **Busy.** Cargo holds a `flock` on `.cargo-lock`, `.cargo-build-lock` and `.cargo-artifact-lock` while it
  builds. It never deletes these files, so only the lock state counts. Cargo 1.96 and later take `.cargo-lock`
  shared, so the probe tries an exclusive, non-blocking lock on every lock file down to depth 3 (std
  `File::try_lock`). Any lock it cannot take means "in use" and the dir is kept. rust-analyzer's `cargo check`
  holds the same locks. The `ps` and `lsof` check stays as a second veto: one listing of the whole Mac per delete,
  which also catches a binary from the dir that is still running, or a shell whose cwd is inside it.
- **Idle.** For a cargo dir, `last_used` is the newest mtime of what cargo writes when it builds: the dir,
  `.rustc_info.json`, each profile dir's lock files and `deps`, and `.fingerprint`, `incremental` and `build` one
  level in. A profile dir's own mtime does not count: removing its `incremental/` changes it, and BoldOS's own step
  must not count as use. The `index` and `HEAD` of the git worktree that holds the dir count too, read from the files (a
  `.git` dir, or a `.git` file's `gitdir:`). atime is never used: on APFS it is not updated on read.
- **Delete.** The worker takes the locks first and keeps them through the delete, so a cargo that starts meanwhile
  waits. Then it renames the dir aside in the same parent (`<name>.bold-reap-<pid>-<n>`) and removes it. A new
  build makes a fresh dir. A leftover with that name is a `build-output` place of its own, so the next cleanup
  finishes it, with no idle rule: it is BoldOS's own. `--step incremental` takes only the `incremental/` dirs (the
  cheap step; cargo dirs only, the class's other places are left out).
- **The worker's floor.** Whatever idle rule a caller sends (`Work::idle_hours`), the worker deletes nothing that
  was used in the last hour (`MIN_IDLE_HOURS`).
- **Orphan** (a fact for the cleanup to come): the dir's git worktree is gone (its `.git` file names a git dir that
  was removed from under home; one on a drive that is away, or that cannot be read, is not gone), or `HEAD` names a branch that no longer exists (no ref, none in `packed-refs`) while the
  repository has another one. A repository with no commit yet, or with its refs in the reftable format, is not judged
  gone. It is read from files, with no git run.

`boldos disk clean build-output` uses all of this with `IDLE_HOURS`.

### Native prunes

Some caches have a prune command of their own (`NATIVE` in `disk.rs`). **Only a person starts one.** No automatic pass
does, in any mode, preset or band, with any mark or rubric rule: `cleanplan::accepts` takes a native prune by no rule.
`disk proposals` always shows it as `propose`, with the command and what it removes (`prune`). `boldos disk clean caches`
runs no prune. `boldos disk clean caches --place <place>` runs it and is asked (Tier 2), although the class is free. A prune
that a check kept, or that BoldOS only shows, is exit 5 with the reason, and a kept one is `kept` in the record.

**The folders of go and brew can still go in a clean of the class.** `~/Library/Caches/go-build` and
`~/Library/Caches/Homebrew` are also entries of the place `library-caches`. `boldos disk clean caches` (and `--place
library-caches`) deletes such a folder whole, without asking, when nothing in it changed for 72 hours, no program uses it, and
it holds no git data. That takes the build cache or the downloads, never an installed formula or an old version of one. No
automatic pass does it. The uv, pnpm and tart folders are not in `~/Library/Caches`. When BoldOS does not
find uv or pnpm at its known paths (`exes`), `~/.cache/uv` and `~/Library/pnpm/store` are plain cache folders, and the same
clean deletes what is idle: each entry of uv's, pnpm's store as a whole.

| tool | place | command | BoldOS |
|---|---|---|---|
| brew | `native-brew` | `HOMEBREW_NO_AUTOREMOVE=1 brew cleanup --prune=30` | only shows it |
| pnpm | `pnpm-store` | `pnpm store prune` | only shows it |
| uv | `dot-cache-uv` | `uv cache prune` | runs it when asked |
| go | `native-go` | `go clean -cache` | runs it when asked |
| tart | `native-tart` | `tart prune --entries caches --older-than 7` | runs it when asked |

What each can remove, read from the tools' own source and help (2026-12-22; no prune was run):

- **brew** works on all of Homebrew, not only on the cache folder: downloads older than 30 days, old logs, and **the old
  versions of installed formulae** (not pinned ones). Those go for good: Homebrew normally cannot install an old version
  again. Homebrew has no command for the downloads alone, so BoldOS does not run it. `HOMEBREW_NO_AUTOREMOVE=1` stops the
  uninstall of formulae nothing needs now; a `brew.env` file with an empty or false value undoes that. In your own shell your
  `HOMEBREW_NO_CLEANUP_FORMULAE` holds; the worker's clean environment would drop it. `--dry-run` lists what goes.
- **pnpm**: packages that no project has a hard link to. Projects made with APFS clones have none, so it can empty the whole
  store. It has no dry run. It runs under the owner's own node, which the worker does not know, so BoldOS does not run it.
- **uv**: old cache buckets, all cached environments (`uvx` makes them again) and archives nothing points to. Project
  environments stay. It has no dry run.
- **go**: the whole build cache, used or not. `go clean -cache -n` only lists the whole cache. The module cache stays.
- **tart**: every pulled image and every `.ipsw` in `~/.tart/cache` that tart did not open for 7 days, **also a base image that
  someone still clones from**. It comes back only by a new download, and never when the registry no longer has it. A VM in
  `~/.tart/vms` stays, and so does a clone of a removed image, because a clone has its own files. It has no dry run.

Before a prune that BoldOS runs (`native_prune`), in the owner's home folder and with a clean environment:

- The tool says where its cache is (`go env GOCACHE`, `uv cache dir`; tart has only an environment variable, which it does not
  get). It must be the folder that BoldOS sized and fenced, by its real path. Else it is kept.
- As the last step, `ps` and `lsof` again: a running `go` or `gopls`, `uv` or `uvx`, `tart`, or an open file in the cache keeps
  it, and the answer names the program. A check that fails keeps it too. A program that starts after the check is not seen.
- A failure has the last line of the tool's output, 160 characters at most; a word with a path in it is `<path>`.

These are never a tool's prune: Xcode Archives, simulator devices (only the ones `boldos sim run` recorded),
`~/.tart/vms`, Docker volumes, `.venv`, downloaded models and git worktrees. They are report only or asked.

A worker runs a tool only from a tool root it is given: `/` on a real install, `<state>/test-tool-root` in test
mode. With no root it runs none, so a test on a developer's Mac never runs the real `brew`.

### Contention readings

`crates/bold-helperd/src/contention.rs` reads how busy the Mac is, read only. It reuses `admit::readings` (the
1-minute load, the cores, memory pressure and the data volume's free and total bytes, as `boldos room` reads them)
and the thermal pressure level the lifeboat reads (`bold_sys::thermal_register`, a notify(3) key: 0 nominal to 4
sleeping; no new unsafe site), then adds:

- `pmset -g batt`: AC power or battery.
- `pmset -g`: Low Power Mode (`lowpowermode 1`, or `powermode 1` on a Mac that also has High Power Mode).
- `ioreg -c IOHIDSystem`: `HIDIdleTime`, the seconds since the owner's last keyboard or mouse input.
- `iostat -d -c 2 -w 1`: MB/s over one second. It takes a second, so it is a separate call (`read_io`).
- `ps -axo comm=`: a build tool running (`BUILDERS`: cargo, rustc, xcodebuild, swift-build, clang, gradle, bazel).

A reading that fails is None, never a guess. Test mode reads them from `<state>/test-room.json`. These are facts
only: nothing acts on them yet.

### Proposals: `boldos disk proposals`

The owner asked for cleanup that runs by itself, and smarter: clean when contention is low, even when free space is
only moderate. The owner also said the ranking is an evolving, per-owner thing; BoldOS may not know all the context,
but there are clear wins. So **rules decide, and the ranking only orders**: what may go without asking comes from a
small set of rules the owner can change one preference at a time, and the score never makes a candidate go.

`disk proposals` lists every candidate with its verdict: `auto` (it may go without asking, with the rule and the
step), `propose` (a person or the owner's agent decides, with `disk clean --place`), or `never` (left alone), and
the reason. It deletes nothing; the pass below acts on the `auto` ones. Each call (and each pass) rewrites
`<state>/disk/proposals.json` (schema `v` 1), so the owner's agent reads the same list.

The answer also has `disk_facts`: the `accounting`, `growth`, `vm_images`, `temp` and `home_folders` parts of the last `boldos disk`
report, with its time (`at`), or `null` when none ran. They are not candidates: they show an agent where the space is when
the candidates do not explain it. They are kept in `<state>/disk/facts.json` (mode 0600) and are not in `proposals.json`,
which every user can read. When `disk.never-touch` changed since that report, `disk_facts` has only a `why`: the kept
names and sums can hold a folder that is on the list now. A call of `disk proposals` does not run a new report.

- **Candidates.** The worker's `auto` list (as the owner): cargo target dirs, Xcode DerivedData, leftovers of an
  earlier delete, and the native prunes (always proposals). Each comes with its facts: last use, birth time, orphan state, whether it
  has `incremental/`, and for its git worktree, whether it is linked or main, the commits on no remote, and the
  changes not committed (one git run per worktree; unknown counts as not clean).
- **`node_modules`** (beside its `package.json`) is a candidate of kind `node`. It needs an install, and a network,
  to come back, so it goes only by CW0 (an `expendable` mark), CW2 (its worktree or branch is gone) or CW3 (a
  finished lane): never by long idle (CW4) and never by the free-space band's rules, even when space is critical.
  Its last use is the newest mtime of the dir, the package managers' records in it (`.package-lock.json`,
  `.modules.yaml`, `.yarn-state.yml`, `.yarn-integrity`), `package.json` and the lock files beside it, and the
  worktree's `index` and `HEAD`. The worker still keeps any that changed in the last 72 hours.
- **DerivedData per project.** Each folder of `~/Library/Developer/Xcode/DerivedData` with Xcode's `info.plist`
  is one candidate (`derived-<name>-<hash>`); `ModuleCache.noindex` and `SymbolCache.noindex` are not. Only its
  `Build` and `Index.noindex` go; `SourcePackages`, `Logs` and `info.plist` stay. Its last use is the newest mtime of
  the folder, `info.plist`, `Logs/Build`, the two parts and their first level. It is an orphan (rule CW2) when
  `info.plist` names a `WorkspacePath` under home that is gone; a workspace outside home (another volume) is never
  judged gone. Its size is the two parts only. The projects are listed only for the automatic cleanup and for a
  `derived-` place asked by id (`disk mark`, `disk clean --place`), so the report and a whole-class clean keep the
  one `xcode-derived-data` place and count it once.
- **Sizes** are cached in `<state>/disk/sizes.json` by place and last use. A place whose last use did not move is
  not walked again; the walks of one call stop after 60 s, and an unsized place is proposed, never left alone.
- **The band**, from free space on the data volume: `critical` under the hard floor (`room.stop-disk-gb`), `low`
  under `autoclean.low-gb`, `moderate` under `autoclean.plenty-gb`, else `plenty`. `auto` for the marks is 5% of
  the volume (25 to 100 GB) and 8% (50 to 160 GB): the research's numbers, capped so a large disk is not cleaned
  early. An unknown free space shows as `unknown` and judges like `plenty`.
- **The clear wins** (any band): CW1, a leftover of an earlier delete; CW2, its worktree's git dir or branch is
  gone, idle 24 h; CW3, its worktree is linked (never the main one), clean, with nothing on no remote, idle
  `autoclean.lane-done-hours` (72); CW4, idle `autoclean.dead-days` (14).
- **The band's rules.** `moderate` adds a cargo dir's `incremental/` (idle 24 h; the cheap step). When `autoclean.urgent` is `rank`, `low` adds whole dirs idle `autoclean.idle-hours` (72) and `critical`
  whole dirs idle 1 h; when it is `propose`, both only propose them. With `autoclean.mode idle`, whole dirs idle `idle-hours` go from `moderate` on.
- **Marks** come first: `keep` makes a candidate `never` in every band, `expendable` makes it a clear win (CW0).
- **Anything else** of 1 GB or more (the rubric's `propose_min_gb`) is `propose`; smaller is `never`.
- **`autoclean.mode`**: `off` (the default), `clear-wins`, `propose` (every `auto` becomes a proposal), `idle`.
- **The rank** (`rubric.rs`, `builtin#1`): dead 40, lane done 30, 2 a day idle up to 30 days, 0.5 a GB up to 64.
  Each candidate shows its terms (input, weight, points, source), and the record names the rubric in force
  (`builtin#1` or `rubric#<rev>`, "The rubric" below), so two rubrics can be compared. Bytes freed and rebuild cost both grow with size, so size counts
  little.
- **The worker checks again** before any delete: proof, vetoes, the lock probe, `ps` and `lsof`, and its own idle
  floor. A verdict is never the last word.

### The pass (`autoclean.rs`)

A timer in helperd (every 5 minutes on a Mac; none in tests) deletes what `disk proposals` calls `auto`, one place
per worker call. `autoclean.mode off` stops it; `propose` keeps it to rebuilding the proposals.

- **When.** A pass is due every 10 minutes when free space is low or critical, every hour when moderate, every 6
  hours when plenty. Its gate: `plenty` and `moderate` need AC power and a quiet Mac; `low` needs AC power;
  `critical` needs nothing. Power: on AC, thermal pressure level under 2, Low Power Mode off. Quiet: load under 50%
  of the cores, memory pressure normal, no build tool running, no keyboard or mouse for 10 minutes, disk IO under
  50 MB/s (read only when the rest is quiet: it takes a second). A reading that fails is not quiet.
  A pass that could not start (another cleanup runs, the worker failed, the gate shut or the free space unknown before the first delete) keeps
  its turn and its wait: the next tick tries again.
- **Starvation.** On a Mac that is never quiet, quiet-only work that waited `autoclean.max-wait-hours` (24) runs on
  its power rule alone, throttled like every pass, and every record says `starved`.
- **One delete at a time.** The `disk` lock, then for each `auto` candidate (best rank first): the readings again
  (a pass that needed quiet stops when contention rises, a starved one when its power rule does not hold), the verdict
  again for the band of this moment, the caps, an intent line in `deletes.jsonl` (unwritable: the pass stops, nothing deleted), the worker's delete (every check
  again, cargo's locks held, rename aside, `taskpolicy -b`), a 10 s cooldown, then the volume read again.
- **To the mark.** A pass that started low keeps its urgent rules until the plenty mark; one that started critical
  until the low mark.
- **Caps.** `autoclean.run-gb` (100) for one pass, `autoclean.day-gb` (300) for 24 hours. A place larger than what
  is left is not deleted: the record says `proposed`. When nothing is left the pass stops.
- **The gain rule.** If the volume gained under half of what the worker freed (a delete of 1 GiB or more), a local
  snapshot or an APFS clone holds the blocks. In `low` and `critical` the pass stops and urgent passes wait 24 h; in
  `plenty` and `moderate` it goes on and the record says `held` (with Time Machine on, a snapshot holds freed blocks
  for up to 24 h).
- **Records.** Each line in `deletes.jsonl` has `by: autoclean`, the rule, the reason, the step, the band, the
  score, the rubric and its terms, the idle rule sent, `held`, `starved`, the delete's start (`started_ms`) and the
  volume's gain. Events `disk.auto`:
  `skip` (only when the reason changes), `run` (once for a pass that uses its turn), `delete`, `done`. The state is `<state>/disk/auto.json`.
- **verify** shows one info line (`disk auto`): the last 24 hours, the last pass and why it stopped, and why it
  waits now.
- **The number preferences** (`idle-hours`, `dead-days`, `lane-done-hours`, `max-wait-hours`, `run-gb`, `day-gb`)
  take `auto` or a number; a move that deletes more without asking (a lower idle rule or wait, a higher cap) is
  asked.

### Outcomes: `<state>/disk/outcomes.jsonl`

What happened after an automatic delete. The first use only tightens:

- **Regret.** A place the pass deleted (whole) that exists again, made (its birth time) within 72 h of the delete,
  is a regret. Each proposals build (each pass, each `disk proposals`) looks, and writes one line per delete (`kind:
  regret`, the place, the rule that deleted it, when it was deleted and made again, the gap, the size, the rubric and
  its terms), with an event `disk.auto` (`regret`, a warning).
- For 30 days a place with a regret is a proposal, whatever rule would let it go, and its rank gets the `regret`
  term (-25).
- `verify` adds the last 30 days: automatic deletes and regrets.
- Not built: `approved`, `denied` and `held` outcome lines, and learning from them (a rubric change is a proposal,
  never applied alone).

### Marks: `boldos disk mark <place> keep|expendable|clear [--for 30d] [--why one-word-reason]`

A mark is what the owner or the owner's agent knows and BoldOS does not ("this lane is parked", "that project is
done"). An answer to a proposal is a mark: approve is `expendable`, deny is `keep`. Marks are stored in
`<state>/disk/marks.json` (root's dir; only this verb writes it), each with the place, its path, `by` (`person` on
a terminal, else `agent`; information only), `proof` (how the call was allowed), `at`, and `why`.

- A mark on a folder covers every candidate inside it: a `keep` on a worktree place keeps its target dirs. The
  nearest mark wins, but an `expendable` with no proof does not win over a `keep` made with one, whichever came first.
- `keep --for` ends; with no `--for` it holds until cleared.
- A whole-class `disk clean <class>` and the automatic pass leave what a `keep` covers, also a marked place inside another
  one (a DerivedData project), and say so. `disk clean --place` is the person's own call and takes the place.
- **Who may change a mark.** `disk mark` is Tier 1. A call rises to Tier 2 (it waits for a person, exit 3)
  when it would change or clear a mark made with a proof (an approval, the passphrase, a delegate's token, root on a
  terminal); when it marks `expendable` a place inside a folder that such a mark keeps; when it marks `expendable` a place whose class `disk clean` asks for (a worktree, a cache the owner did
  not free); and for every `expendable` while `autoclean.agent-expendable` is `off` (default `on`).
- **A damaged `marks.json`** (not JSON, or one row that nobody can read) could hold a `keep`. `disk mark`, `disk
  proposals`, a whole-class clean and the automatic pass refuse until the file is repaired or moved away.
- `--why` is one word (`a-z`, `0-9`, `.`, `_`, `-`): no space, so it is safe on every terminal and record.
- The architecture's `--until DATE` is `--for` with a duration: the verb layer reads durations already, and a date
  would need a new argument kind.

Defaults that wait on the owner's answers, each one preference: an agent's `expendable` on a free class needs no
approval (`autoclean.agent-expendable on`); whole dirs by rank under low space
(`autoclean.urgent rank`); CW3 on at 72 h (`autoclean.lane-done`, `autoclean.lane-done-hours`); CW4 at 14 days
(`autoclean.dead-days`).

### The rubric: `boldos disk rubric` and `boldos disk rubric set <file>`

The rank and the owner's own rules are one file per owner, `<state>/disk/rubric.json`. Only `disk.rubric.set` writes
it; there is no such file until the first `set`, and the built-in rubric is in force.

- `boldos disk rubric` prints the rubric in force, built-in included, in the file's form: copy it, edit it, set it.
  It also lists the kept revisions.
- `boldos disk rubric set <file>` (`-` is stdin): the CLI reads the file as the caller, and helperd never opens the
  path. The check is strict: an unknown key at any level, a number out of range, a rule with an empty `when`, or a
  `then` other than `never|propose|auto` is refused (exit 64), and the rubric in force stays. On success `rev` goes up
  by one, the one in force is kept as `<state>/disk/rubrics/rev-<n>.json`, and the answer names the new id.
- The file: `v` 1; `weights` (`dead`, `lane_done`, `idle_days`, `size_gb`, `regret`, each -100 to 100); `caps`
  (`idle_days`, `size_gb`); `propose_min_gb`; `rules`, at most 64, each with `when`, `then` and `why`. `when` holds
  any of `kind`, `class`, `place`, `under` (a folder in your home folder, such as `git/app`, or `~` for all of it; a path outside it is refused), `worktree` (`linked|main`) and
  `idle_days_min` (whole days), and every fact given must hold. The first rule that matches wins.
- **Free and asked.** Weights, caps and new `never` or `propose` rules only change the rank or tighten, so they are free.
  What widens the automatic delete is asked (exit 3, floor rule 3): a new or changed `auto` rule, a `never` or `propose`
  rule that is gone or has another `when`, and an `auto` rule that now comes before one of them. Removing an `auto`
  rule is free, and so is `propose` in place of `never`: neither lets anything go by itself.
- **What a rule can do.** A `keep` mark and a regret come first, and no rule undoes them. `never` beats every clear
  win; `propose` turns an `auto` or a `never` into a proposal. `auto` lets go what no other rule does, only in modes
  `clear-wins` and `idle`, and never a kind whose adapter refuses it (`node_modules` takes only CW0 to CW3). It still
  meets the class's own rule (F1), and the worker's checks with an idle floor of `idle_days_min`, at least 1 hour.
- **A damaged file** (a hand edit) is not the built-in rubric: its `never` rules are not known. `disk proposals`,
  `disk rubric` and `disk rubric set` answer with the reason, and the automatic pass deletes nothing until the file is
  repaired or moved away.

### Prior art

- The cache directory tag spec, and that a tag is only a hint: https://bford.info/cachedir/
- Cargo writes the tag (since 1.46): https://github.com/rust-lang/cargo/pull/8378 and
  https://raw.githubusercontent.com/rust-lang/cargo/master/crates/cargo-util/src/paths.rs
- Cargo's locks, and shared `.cargo-lock` since 1.96: https://github.com/rust-lang/cargo/pull/16887
- The build-dir layout v2 (no `.fingerprint/` from 1.100):
  https://blog.rust-lang.org/2026/03/13/call-for-testing-build-dir-layout-v2
- Target-dir GC is not in cargo (its GC trims only `CARGO_HOME`): https://github.com/rust-lang/cargo/issues/13136
- Scanner tools: kondo (marker beside the dir), npkill, Mole `mo purge` (skips recent activity, never removes a
  worktree), cargo-sweep (unmaintained, old layout only): https://github.com/tbillington/kondo,
  https://github.com/tw93/Mole, https://github.com/holmgr/cargo-sweep
- Tools' own prunes: https://docs.brew.sh/Manpage, https://docs.astral.sh/uv/concepts/cache/,
  https://pnpm.io/cli/store, https://pkg.go.dev/cmd/go, https://tart.run/faq/
- APFS atime and timestamps: https://eclecticlight.co/2025/10/24/be-careful-when-interpreting-apfs-timestamps/
- What a delete frees with clones and snapshots (`ATTR_CMNEXT_PRIVATESIZE`):
  https://keith.github.io/xcode-man-pages/getattrlist.2.html

A worktree is stale when it is pushed, clean and idle for `STALE_DAYS`. Unknown counts as unpushed. One that was not
sized in full counts as active, because its age is not known. The main worktree is never a place. BoldOS never runs `git worktree remove`, because that command deletes ignored files such as `.env`.

**Sizes are about.** The walk counts allocated blocks (a sparse file counts what it holds), each hard link once. It
stays on one volume and never follows a symbolic link. APFS clones share blocks, so two clones count twice. A place
can hold another place (a worktree's `target/`): a class total counts it once, and the item says
`inside_another_place`. The sizing has a time budget (`BUDGET`). After it, the rest is not sized and `complete` is
false. APFS does not say how much space a local snapshot holds. BoldOS never deletes local snapshots.

### Cleanup: `boldos disk clean <class> [--place p] [--step whole|incremental] [--dry-run]`

The owner's preference `cleanup.<class>` (`ask` or `free`; `docs/parts/needs.md`) decides whether a delete is asked.
The default is `free` for the regenerable classes and `ask` for the rest (`CLEANUP_FREE` in
`crates/bold-helper-core/src/prefs.rs`).

- A free class is Tier 1. An asked class rises to Tier 2: a person must approve it (floor rule 4).
- A move of a class from `ask` to `free` is itself asked.
- A dry run is never raised and changes nothing.
- A report-only class is refused (exit 64), whatever its preference says.

What keeps a delete safe:

- **Named parts only**, never a project folder. In Xcode DerivedData only `Build` and `Index.noindex` go, never
  `SourcePackages`. In `~/.cache` only the known cache folders go.
- **A veto**, in the plan and again right before the delete: an entry named `.git` inside, git data above a fixed
  place (below home), another volume mounted inside, or a folder that could not be read in full. Unreadable means
  keep. One `.git` is no veto: an empty repository that a build script made in a cargo dir's own `out/` (some crates run
  `git init` there). It counts only at that path, with no object, ref, index or log in it (`made_by_a_build`).
- **Idle**: nothing inside changed for `IDLE_HOURS` (72 hours). Cache entries are judged one by one.
- **Not in use**: no process argument (`ps`) and no open file of the owner's processes (`lsof`) names the path.
  A cargo target dir must also give up every cargo lock (the lock probe above). If
  `ps` or `lsof` fails, runs out of time or prints too much, nothing is deleted. A failed `git` check means
  "unknown", and the item is kept. The limits are constants in `crates/bold-helperd/src/disk.rs`.
- No symbolic link is followed and no walk crosses to another volume.
- **A simulator** is deleted only when `boldos sim run` recorded it and its run ended, by its UDID
  (`docs/parts/sim.md`). Other simulators are report only.

Every delete is recorded. helperd writes one `intent` line for each place before the worker starts. If that line
cannot be written, nothing is deleted. Then it writes one `deleted`, `kept` (nothing of it went) or `failed` line with what was kept and why, and
the rule that allowed the delete. When the worker ends with no answer, each place gets a `failed` line, and the error
says that some places may already be gone. The answer also gives the free space that the volume gained. A local snapshot can
hold deleted blocks for a while, so that number can be lower than the sizes.

### Spotlight: `boldos spotlight exclude|include <place|folder> [--dry-run]`

The list is the one System Settings shows under Spotlight, "Search Privacy". It is one list for the whole Mac.
helperd changes it only through `/Library/BoldOS/bin/bold-mdexclude`, as root, with a fixed argv, no shell and a
timeout. That program calls the private CoreServices functions that System Settings calls (`_MDCopyExclusionList`,
`_MDSetExclusion`). It is built from `vendor/mdexclude` (MIT, from mattt/mdexclude; `VENDOR.md` there). It needs no
Full Disk Access. It takes a place id of the disk report, or a folder: `~/...` or `/...`. It must be inside the home
folder. It is stored in the firmlinked form (`/Users/...`), the form Spotlight stores.

A folder is checked by the worker, as the owner (`disk::own_folder`). It is refused, with nothing changed, when it:

- is not a folder, or is not its own real path (a link on the way, another case of the letters);
- is the home folder, or is not inside it, or is on another volume;
- is a standard folder of macOS (`~/Documents`, `~/Library` and the others in `disk::STANDARD`), all of iCloud Drive, or a
  whole drive in `~/Library/CloudStorage`. A folder inside one of them is allowed;
- is under `disk.never-touch`, or holds such a path.

- `exclude` writes a receipt first, then adds the path. `bold-mdexclude` reads the list back after 0, 0.5, 1 and 2
  s, sends the change once more, and reads again. Then helperd reads the list once more. If the path is not in it,
  the receipt is removed. If the path is in it, the receipt stays, also when the program reported a later failure.
  The receipt stays too when helperd cannot read the list, whatever the program reported; the verb then fails.
  A path that was in the list before gets no receipt.
- `include` removes only a path that has a BoldOS receipt, reads the list back, then removes the receipt. So it
  never removes the owner's own exclusion. The folder may be gone; then name it by its path, because a place id of a
  folder that is gone is not in the report. A place id and a path of the same folder undo each other: there is one receipt
  for a path. An app's own exclusion is not removed here; the app's remove does it.
- A dry run says whether the list would change.
- **Uninstall removes them.** `sudo boldos uninstall` (plain and `--purge`) removes each path that a receipt names,
  before it deletes `bold-mdexclude`, and reads the list back. An entry with no receipt stays. `--keep-settings`
  keeps them. A removal that fails is reported, the uninstall goes on, and the owner removes the entry in System
  Settings > Spotlight > Search Privacy (`docs/parts/pkg.md`, "Spotlight exclusions").
- Spotlight keeps the bytes of a path: a name with an accent came back in the form that was sent, composed or decomposed
  (macOS 27.3 in a VM, 2026-12-26). So helperd compares paths byte by byte.
- `_MDSetExclusion` gives no useful answer: it answered false on every call, also on success. Only the read-back
  counts.
- **Refusals.** Both verbs answer exit 4 (`refused_by_policy`) and change nothing when `bold-mdexclude` is not
  installed, or when this macOS does not have the two functions (`bold-mdexclude` exits 69).
- `bold-mdexclude list | add <path> | remove <path>` prints one JSON line. Its exit codes are in the header of
  `vendor/mdexclude/Sources/bold-mdexclude/main.swift`. It runs as any user; a user changes the same list that
  System Settings lets that user change.

### Time Machine: `boldos disk tm exclude|include <place> [--dry-run]`

**The fact in the report.** When Time Machine has a destination (`tmutil destinationinfo` lists one), each listed place
has `backed_up`: `yes` or `no`, from `tmutil isexcluded`, run as the owner. It only reads. With no destination there
is no such fact, and `boldos disk` shows no BACKED UP column.

**The verbs** (`crates/bold-helperd/src/tm.rs`) run `tmutil` as the owner. The sticky form sets an
attribute on the folder and needs no root. `tmutil addexclusion` waits up to 11 s for Spotlight on each call where it does
not index the folder (measured 2026-12-26), so BoldOS sets the attribute with `xattr` and asks `tmutil isexcluded`. Only
when that does not show it, `tmutil addexclusion` runs. `tmutil removeexclusion` has the same wait and still runs.

- `exclude` takes a place of a regenerable class only (`build-output`, `caches`, `simulators`). Any other place is
  refused (exit 4).
- `exclude` is asked by default. The owner's preference `backup.exclude-regenerable` (`ask` or `free`) decides. A
  move to `free` is itself asked.
- `exclude` writes a receipt first (`<state>/receipts/tm-<place>.json`), then adds the exclusion and reads it back.
  The read-back decides, whatever `tmutil addexclusion` said. If it does not show the exclusion, the receipt is
  removed; if it could not be done, the receipt stays and the verb fails. A place that was excluded before gets no receipt.
- `include` (`tmutil removeexclusion`) removes only an exclusion that has a BoldOS receipt. It is never asked.
- A dry run says whether anything would change.
- **A sticky exclusion goes with its folder.** When a cleanup or a build deletes the folder (a `target/`), the
  exclusion goes too. The receipt then points at a path that is included again; `include` drops it.
- The vault's own best-effort exclusion uses the same code (`tmutil::add_exclusion`), as root.

## Files and state

- `<state>/disk/deletes.jsonl`: the record of deletes, append only.
- `<state>/disk/proposals.json`: the last `disk proposals` answer (`v` 1), for the owner's agent to read.
- `<state>/disk/sizes.json`: sizes by place and last use, so a place that was not used is not walked again.
- `<state>/disk/history.json`: the totals of earlier reports (`v` 1, mode 0600), for the growth.
- `<state>/disk/daily.json`: the daily report's state (the last try, the wait, the last run); no name from the report.
- `<state>/disk/sweep.json`: the last deep sweep and the folders that held build output (`v` 1, mode 0600).
- `<state>/disk/facts.json`: the decision facts of the last report (mode 0600), for `disk proposals`.
- `<state>/disk/marks.json`: the marks (`v` 1), written only by `disk.mark`.
- `<state>/disk/rubric.json`: the owner's rubric (`v` 1), written only by `disk.rubric.set`; older revisions in
  `<state>/disk/rubrics/rev-<n>.json`.
- `<state>/disk/outcomes.jsonl`: the regrets, append only.
- `<state>/disk/auto.json`: the pass's state (when each band last ran, the wait, the last 24 hours, the last pass).
- `<state>/receipts/spotlight-<place>.json`, or `spotlight-folder-<16 hex>.json` for a folder named by its path (the start of
  the path's SHA-256): one receipt for each exclusion that BoldOS added. A package app's data dir
  that its manifest asks to keep out (`needs.backup_exclude`, `docs/parts/apps.md`) has the receipt
  `spotlight-app-<id>-<dir>.json`, so the uninstall removes it too. Its Time Machine exclusion is made as root,
  with no `tm-` receipt: `app remove` takes it back.
- `<state>/receipts/tm-<place>.json`: one receipt for each Time Machine exclusion that BoldOS added.
- Test mode works on `<state>/test-owner-home`, never the real home folder. The tests use a fake `bold-mdexclude`;
  `Config::mdexclude` is empty unless production sets it, so a test never changes the real list.
- Arguments and tiers of the eight verbs: `boldos schema verbs`.

## Limits and not verified

- **The Spotlight calls are private.** Apple does not document them, and a macOS update can change or remove them.
  Then the verbs refuse (exit 4) and change nothing. Measured on the test Mac (macOS 27.2.1) by hand, with the
  program: it works as the user, as root and in the GUI session, with no Full Disk Access. A change takes effect in
  under 5 s, a removal in 5 to 8 s. Both survive an `mds` restart. System Settings shows the same list.
- Not verified: the verbs through helperd on a real Mac (only the program by hand, and the verbs against a fake). The
  test-Mac checklist checks them (`spotlight.*` in `docs/pkg-vm-test.md`).
- Not seen: `mds` dropping a request while busy, or a null list at startup. Reports from others say both happen; the
  program waits and sends once more.
- Editing `VolumeConfiguration.plist` directly is not used. It needs Full Disk Access and an `mds` restart, and a
  removal did not hold.
- Not verified: that simctl works from the worker, which root starts under the owner's uid outside the owner's login
  session.
- `uninstall` does not read the Time Machine receipts. A Time Machine exclusion stays after an uninstall.
- The uninstall's Spotlight step is tested only in the fake root (`tests/pkg-scripts.sh`), not on a Mac.
- Time Machine exclusions are not verified on a real Mac: only against a fake `tmutil`. Not checked: the output of
  `tmutil isexcluded` with many paths on macOS 26, and that the owner may set the attribute from the disk worker's
  context (outside the login session).
- The report does not scan `/`, only the places above and the home folder. The code roots are fixed: the owner cannot add one.
  Git worktrees and folders with another tool's cache tag are searched only there: the deep sweep looks for build output alone.
- A new folder of build output, in a folder that held none, is seen by the next sweep: up to 7 days later.
- Not built: a Time Machine exclusion for a place that is not regenerable (models, VM disks). The rename-aside step
  is for cargo target dirs only.
- Cargo target dirs, tested with a real cargo 1.100.1 in test mode (`tests/cargo_target.rs`). A build whose build
  script waits holds `.cargo-build-lock`, the probe calls the dir in use, and the worker keeps it with the real `ps`
  and `lsof`. Not verified on the test Mac or through helperd as root. Not checked: older cargo layouts other than
  the fixtures, and a cargo that starts while the locks are held and then finds its dir renamed (it should build a
  fresh dir).
- Idle from cargo's markers: a no-op `cargo build` writes none of them, so a dir used only by no-op builds looks
  idle. The worktree's `index` and `HEAD` usually move with the work.
- What a delete really frees (VM images apart, which are compared block by block): the size walk counts APFS clones once per copy, and a snapshot can hold blocks.
  `ATTR_CMNEXT_PRIVATESIZE` would say it, but it needs a new FFI call (not added: the gate counts the unsafe
  sites). The answer gives the volume's free space before and after.
- The native prunes, tested only against fake tools. Not verified with the real tools or on the test Mac: the
  tools' output and exit codes, and `tart prune` flags across versions. `xcrun simctl runtime delete
  --notUsedSinceDays` is not one: the runtimes live outside the home folder.
- The contention readings, tested only against fixed outputs (`pmset`, `ioreg`, `iostat` from a developer's Mac on
  macOS 27). Not verified: the thermal level read from helperd (root), `HIDIdleTime` read from a root
  daemon with no one logged in, and `taskpolicy -b` for the worker (`run_worker_as`).
- The pass, tested in test mode with scripted readings (`tests/autoclean.rs`). Not verified on a real Mac: the
  timer under launchd, a pass while the owner works, the gain rule with Time Machine's local snapshots, and how
  often "quiet" holds on a Mac that builds all day.
- The temp folders, the VM images and the accounting were run by hand on one developer's Mac, as the user, with the
  worker. Not verified: the same through helperd as root (that `getconf` gives the owner's folders after the uid drop, and
  that macOS lets the worker read them), a VM image while its VM writes, and how long the walk takes on a slow disk.
- The home folders and the daily report. Not verified: the list of folders macOS asks about (`ASKED`) on a Mac without Full
  Disk Access, that the probe is refused with no question there, the worker as root's child, the timer under launchd, and
  growth on real history. **Release check, not done:** run the report on a Mac without Full Disk Access, through helperd, and
  see no privacy question and `no_full_disk_access: true` (`docs/pkg-vm-test.md`). APFS clones count once per copy in `kb`,
  `rest_kb` and the growth of a home folder. A worker stuck in the kernel is not tested. An image or a hard
  link in a place that was cut can count a second time in a home folder.
- Regret from the birth time (`Metadata::created`), tested with a real cargo rebuild in test mode
  (`tests/outcomes.rs`); not verified on APFS on the test Mac. Setting a dir's mtime earlier than its birth time
  moves the birth time on macOS, so a tool that restores old mtimes into a new dir hides a regret.
- Not built: the rubric file, an in-pass scorer
  (the pull form, an agent that reads the proposals and writes marks, is the one way in now).

## Where the code is

- `crates/bold-helperd/src/disk.rs`: the worker, the report, the classes, the checks, the cleanup, the native prunes.
- `crates/bold-helperd/src/diskbase.rs`: what every walk shares: the fence, a folder's size, a place's id.
- `crates/bold-helperd/src/fastwalk.rs`: how a walk reads folders: the bulk call and the threads.
- `crates/bold-helperd/src/sweep.rs`: the deep sweep and the folders it keeps.
- `crates/bold-helperd/src/vmdisk.rs`: the VM images, their block maps and the sharing groups.
- `crates/bold-helperd/src/unaccounted.rs`: the used space that the report does not explain.
- `crates/bold-helperd/src/homedirs.rs`: the home folders, the denied ones and the privacy probe.
- `crates/bold-helperd/src/daily.rs`: the daily report, its gate and its timer.
- `crates/bold-helperd/src/growth.rs`: the history of totals and what grew.
- `crates/bold-helperd/src/tempfam.rs`: the temp folders by name family.
- `crates/bold-helperd/src/cargo_target.rs`: cargo target dirs (proof, lock probe, idle, orphan, rename aside).
- `crates/bold-helperd/src/contention.rs`: the contention readings.
- `crates/bold-helperd/src/cleanplan.rs`: the bands, the clear wins and the verdicts (pure).
- `crates/bold-helperd/src/rubric.rs`: the rank and its terms, the owner's rubric file, its rules and its rise.
- `crates/bold-helperd/src/proposals.rs`: `disk.proposals`, the size cache.
- `crates/bold-helperd/src/marks.rs`: `disk.mark`, the rise rule, which mark covers a place.
- `crates/bold-helperd/src/autoclean.rs`: the pass, its gate, the timer, the verify line.
- `crates/bold-helperd/src/outcomes.rs`: regrets and the cool-off.
- `crates/bold-helperd/src/spotlight.rs`: the exclusions and their receipts.
- `crates/bold-helperd/src/tm.rs`: the Time Machine fact, the exclusions and their receipts.
- `crates/bold-helperd/tests/disk.rs`, `crates/bold-helperd/tests/cargo_target.rs` (a real cargo build),
  `crates/bold-helperd/tests/proposals.rs` (each clear-win rule on real git), `crates/bold-helperd/tests/marks.rs`
  (marks over the rules, a proved mark holds, the rises), `crates/bold-helperd/tests/autoclean.rs` (the pass),
  `crates/bold-helperd/tests/outcomes.rs` (a regret with a real cargo rebuild), `crates/bold-helperd/tests/rubric.rs`
  (the strict check, revisions, a never rule, an asked auto rule): the tests.
