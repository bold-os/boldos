# The resource guard

The resource guard keeps BoldOS responsive while the rest of the Mac is choked. "Responsive" means four things.
`boldos status` and `boldos verify` answer in a bounded time. The dashboard and its API answer. The supervisor
(`bold-sup`) keeps supervising. A stop of the row that causes the trouble works. The guard limits each workload row
before the box is in danger, and it protects the control plane's own writes, memory and connections.

The guard does not kill processes outside the rows. The lifeboat is the only killer: `docs/parts/lifeboat.md`.
Admission before a heavy job (`boldos room`, `boldos slot`) is `docs/parts/room.md`.

## How it is split

| Half | Process | What it does |
|---|---|---|
| The supervisor's half | the supervisor (`bold-sup`) | Spawn priority and limits per row, the footprint cap, the memory shed, the write budget, the kill mark, its disk ballast, the safety ballast, the disk wear monitor. |
| helperd's half | helperd (root) | The disk bands, helperd's reserve, the download gate, the connection limits, the supervisor watchdog, local snapshot thinning, the `guard` part of `status` and `verify`. |

The supervisor's guard tick runs every 2 s (`GUARD_MS` in `boldos/src/daemon.rs`). helperd's guard thread runs every
5 s (`GUARD_TICK` in `crates/bold-helper-core/src/defaults.rs`). The supervisor's decisions are pure functions in
`boldos/src/guard.rs`. Each number in this file has one owner: the constant that is named beside it.

## Priority classes

The **control plane** is helperd, the supervisor (with its s6 children) and bold-web. **Workloads** are the registry
rows: apps, models, anything a person installs.

- **The control plane** gets its priority from launchd: `ProcessType` `Interactive`, a negative `Nice`, a file limit,
  and no `LowPriorityIO`. helperd and bold-web have the highest nice value, because they answer the owner. The
  supervisor has a milder value: its per-row log writers inherit it, and a log flood must not run at top priority.
- **One source.** The launchd keys are in `scripts/release/pkg/plists.sh`. A first install writes the plists from it.
  An update renders the new copy, rewrites each plist that differs and reloads that job. `boldos verify` shows a
  plist that is behind its release.
- **A row** gets its policy at its exec, from `guard::spawn_policy`. The row field `priority` selects it.
  - `normal` (the default): a nice value below the control plane, and disk I/O policy `utility`.
  - `background`: a lower nice value, disk I/O policy `throttle`, the kill mark, and first place in the memory shed.
  - `critical`: the supervisor's nice value and disk I/O policy, never the kill mark, and last place in the memory
    shed. It is for a package app the owner must keep up, such as Mes. Only a package app whose grant says
    `critical` may use it. A catalogue app cannot.
  - `control`: the supervisor's own priority, never shed. It is for BoldOS's own rows. A catalogue app cannot use it.
- **Workloads are not put in the macOS background band by default.** On Apple silicon that band keeps a process on
  the efficiency cores all the time. A model server would then be slow on an idle box too. The nice values matter
  only when the CPU is contended. The background band is used only as a penalty (see "SSD writes").
- The disk I/O policy and the kill mark are applied by `/usr/sbin/taskpolicy`, the last exec before the program. When
  `taskpolicy` is missing, the row starts without them and the supervisor logs it.
- Jetsam priority is not set.

## Memory

**Per row: the footprint cap.** The supervisor adds the physical footprint of the row's whole process tree at each
guard tick. The row field `rssCapMb` is the cap. The default is 75 % of the Mac's memory (`DEFAULT_RSS_CAP_SHARE`),
so it catches only a runaway. Over the cap, the row restarts and the restart counts as a failure. If the same process
is still over the cap at a later tick, the supervisor stops the row with the s6 kill timer and starts it again
(`guard::cap_act`). Event `guard.cap`.

The tree is the main pid, every descendant, and every other member of the row's process group (`guard::tree`). It
comes from the in-process process table, not from a `ps` child. A walk stops at `TREE_MAX` processes. When s6 has no
usable status for a row that must run (a full disk), the guard finds the row in the process table instead.

**For the box: the memory level.** Each tick, `guard::mem_decide` takes the higher of two signals:

1. The kernel pressure level (`kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical).
2. The percent of memory available (`guard::guard_avail`). At or below a warn line for some ticks in a row, the level
   is warn. At or below a critical line, the level is critical at once (`AVAIL_*` in `boldos/src/guard.rs`).

The percent is built from three readings, because none is good alone. `kern.memorystatus_level` is a cliff: it reads
high while memory fills, then drops at exhaustion. The page-count percent falls smoothly, but it overstates pressure
on a Mac with much idle memory. So the guard uses the lower of the two only while the kernel pressure level is 2 or
more. Otherwise it uses the level alone. A reading that is missing never reads as 100. The lifeboat uses the same
function.

A level that the percent raised has hysteresis. It ends only when the percent is back above a restore line **and**
the kernel level is normal.

**The shed.** At warn, the guard stops `background` rows, largest footprint first, one per shed gap. At critical it
stops `background` rows, then `normal` rows, then `critical` rows, with a shorter gap. It never sheds a `critical` row
at warn, and never a `control` row. It never sheds a row
below a minimum footprint (`guard::shed_min`): a stop of a small row frees nothing. The order is `guard::shed_order`.
The gaps are `SHED_GAP_*`.

A shed row is stopped with an intent marker, so its exit is not a failure. It is held down: the boot plan and the
restart rule skip it. After a calm time at normal level the rows come back, last shed first, one per restore gap
(`RESTORE_*`). A manual start takes a row off the shed list. The shed state is in `<sup>/guard.json` and survives a supervisor restart. Events `guard.pressure`,
`guard.shed`, `guard.restore`.

The memory decision runs first in the tick and starts no process. While memory is at warn or worse, the tick skips
the volume read of the write budget.

**A row stops as a whole process group.** s6 signals only the main pid. After every exit of the main pid, the row's
`finish` step (`boldos/src/finish.rs`, `reap_group`) sends SIGTERM to the rest of the group. It sends SIGKILL after
the row's stop grace, and it returns when the group is empty. It never signals pgid 0 or 1 or the supervisor's own
group, and it skips a group whose leader pid was reused. This covers a stop, a restart, a drain, a shed, the cap, a
write-budget stop and a removal on reload. Removal on reload writes the event `row.remove`. A removed row whose s6
supervisor does not exit in time is kept as "retiring" and tried again at each tick.

**The control plane's own memory is bounded.** Request sizes, answer sizes, connection counts, the audit coalescing
map and the event writer's held lines all have fixed caps in the code.

## The kill mark (pcontrol)

A `background` row starts under `taskpolicy -P kill`. A `normal` row does so only with the row field `pcontrolKill`.
A `critical` or `control` row never does: `pcontrolKill: true` on a `critical` row is an error for that row. The
kernel may SIGKILL a marked process when swap runs low. The mark is `kill`, not `suspend`: a suspended process keeps
its memory, so a suspend frees nothing at swap exhaustion.

- **A marked row's SIGKILL under strain is a shed, not a failure** (`backoff::pcontrol_shed`). "Under strain" means
  that swap is nearly used up, or the lifeboat reads memory at act or worse, or the lifeboat is acting. The row is
  held, like any memory hold. A SIGKILL of a marked row on a calm box counts as a failure.
- **The mark is on one process.** A second exec drops it. `bin/<name>` under the root is a launcher that
  execs, so the supervisor starts a marked row from `current/bin/<name>`. A row whose `run` is a shell that execs the program is not
  marked: start the program directly. A child that the program forks is not marked.
- `status` shows for each row whether it must carry the mark (`pcontrolKill`) and whether its main process does
  (`pcontrolMarked`). `boldos verify` shows a red `guard/pcontrol.<row>` line when a row must be marked and is not.
- A launchd plist cannot set the mark. `taskpolicy -P kill` is the only way.

### The safety ballast

Until 2026-12-21 it was "the pcontrol ballast". `guard.pc_ballast`, `guard.pcBallast` and `BOLD_PC_BALLAST_MB` keep that
name, because other releases read them.

At swap exhaustion the kernel kills the largest unmarked process only when it holds more than half of all compressed
pages. Otherwise it acts on the marked process with the most compressed pages. With many medium holders and no marked
process, the kernel finds no victim and the box can deadlock. The safety ballast is a victim that is always there.

- The supervisor starts one child under `taskpolicy -P kill`: `bold-safety-ballast`, a copy of its own binary. It
  fills one buffer with random bytes, then sleeps. It exits when the supervisor is gone (`boldos/src/pcballast.rs`).
- Its size is a share of the Mac's memory up to a fixed maximum (`pcballast::size_mb`), and 100 MB on the `personal` preset
  (`pcballast::PERSONAL_MB`), where it buys far less time. It is off when swap is off.
- The old verb `pc-ballast` still works, for a 0.1.91 supervisor that runs on for a moment after an update. In a rollback
  to 0.1.91 it is the other way round: a ballast that is running stays. If it dies before the supervisor restarts, the
  newer supervisor finds no `bold-safety-ballast` in the old release and tries again each 60 s. The switch restarts the
  supervisor (its binary changed), and the old one starts its own ballast.
- It starts only with enough free disk and after the memory level was normal for a calm time
  (`pcballast::should_start`). The same rule applies after a kill, so it is never refilled into a box under pressure.
- A death by SIGKILL is `spent`. Another exit, or a failed start, is `down` and is tried again later. Event
  `guard.pc_ballast`. Verify line `guard/safety-ballast`: red when it runs without the mark, or when it is `down`.
- It is not a registry row. The cap, the shed and the write budget never see it. The lifeboat skips it.
- It buys time, not a fix: its size over the growth rate of swap. It also takes that memory from the box all the time.

## The hold after a lifeboat kill

When the lifeboat kills a row's process for memory, the supervisor must not start the row again at once. The lifeboat
would kill the new process too.

**How the supervisor knows.** The row's `finish` step reads the end of the lifeboat's log and the lifeboat's kill
record (both in the lifeboat's folder; formats in `docs/parts/lifeboat.md`). A log line matches the exit when its pid
and its process start time are the row's main process, and the line is recent. A reused pid has another start time
and does not match. The kill record matches the same way: the record is there before the signal, the log line only after
it. A kill record also matches a child of the row, by process group.

**Which kills hold** (`backoff::lifeboat_exit`, `backoff::record_exit`, `backoff::holds_for`):

- A kill for memory holds: the last-resort tier, or a normal-tier kill of the kinds `disposable`, `grower` or
  `policy`. A `runaway` kill holds only when the kernel was under pressure or the lifeboat was acting.
- A kill for CPU or disk counts as a failure, so a leaker still reaches `failed`.
- A record or a log line that names the process decides alone. The kill-mark rule is asked only when none names it.
- With no log, no start time or no match, the other rules decide.

**The hold.** The row gets a `down` marker and reads `held` in `status`. No failure is counted. The hold applies to a
row of any priority. One exception: a row of `tier` `core` is held only when the log or the record names its exact process,
by pid and start time. A kill of its child, a record with no start time, a `runaway` that only the record still names
half a second later, and an end by another signal (a crash) count for it. The supervisor starts the row
again when both are true (`backoff::hold_clears`):

1. The lifeboat's kill record is calm: level `normal`, not acting. A missing, stale or dry-run record is calm.
2. The supervisor's own memory level is normal, with its hysteresis. Only a lifeboat hold has this second gate.

Every hold ends after 15 minutes at the latest (`HOLD_MAX_MS` in `boldos/src/backoff.rs`). Then the row starts again,
and a new kill is a new hold.

**A row comes back only when nothing keeps it down.** The reasons are a stop by request, a drain, a write-budget stop, a
shed, `failed` and a memory hold (`daemon::DownBy`). The end of one reason does not start a row that has another one. The
end of the last one brings it back (`Daemon::resume`): a server starts, and a timer goes back on its schedule. A timer
skips its slots while it is kept down; a `catchUp` timer then runs once for a calendar slot that it missed.

The lifeboat writes its log line just after a SIGKILL, and its record just before. So `finish` looks one more time
after a short wait when a signal has no match yet. This adds at most 750 ms to `finish` on a box with a lifeboat log.

## Disk space

**Bands.** helperd reads the free bytes of the state volume at each guard tick. The floor is 5 GB and the critical
line is 1 GB (`DISK_FLOOR` and `DISK_CRITICAL` in `crates/bold-proto/src/room.rs`). The supervisor's ballast uses the
same two lines (`boldos/src/ballast.rs`).

| Band | What happens |
|---|---|
| ok | Normal. The reserves are built and kept whole. |
| low (below the floor) | helperd's event writer opens no new segment and drops `info` lines (counted). The download verbs answer exit 4 at once, with the reason and a suggestion, before any approval (`dispatch::DOWNLOAD_VERBS`). helperd walks BoldOS's own directories, bounded, and shows the largest in `status`. |
| critical | The same, `verify` is red, and the supervisor deletes its main ballast file (also at its start, before its first save). |

**Writes that must land** (the journal, approvals, jobs, receipts, a Tier 1 or 2 audit line) go through
`room::critical`. On "no space", helperd gives back one piece of its reserve and tries the write once more.
**Writes that may fail** (a Tier 0 audit line, events, the last verify result) are dropped, counted and reported.
They never fail a verb. helperd never exits on "no space".

**The stops act first.** `svc.stop` and `app.stop` stop the row even when their records cannot be written
(`dispatch::ACT_FIRST`). A stop only takes load away, and it is the way out of a disk that a row fills. What was not
written is in the answer (`data.unrecorded`). In the supervisor, a stop acts before it saves its state.

**Three reserves, three owners.** Each is a file of written zeros, so the blocks are real. None reads another.

- **helperd's reserve**, `<state>/reserve/helperd.reserve`. helperd spends it one piece at a time, only when one of
  its own critical writes fails. After each piece helperd measures the free space again. If little came back, the
  reserve is "pinned" by a snapshot: event `guard.reserve` and a red `guard/reserve` line.
- **The supervisor's ballast**, two files under `<sup>/ballast/`. `supervisor.ballast` is deleted whole at the
  critical band, for the writers that cannot call our code (s6, the row loggers, swap). `keep.ballast` is for the
  supervisor's own saves: when the save of `state.json` or of the registry copy fails with "no space", one piece is cut
  off and the save is tried again at once (`ballast::Ballast::critical`). Each cut is bounded in time and writes the event `guard.ballast`.
- **The lifeboat's swap reserve**: see `docs/parts/lifeboat.md`.

All three are rebuilt only above the floor. Between the two lines they are kept and not rebuilt: that is the
hysteresis. A reserve is a race won, not a guarantee. On a shared volume another writer can take a freed piece first.

**Local snapshots.** A local snapshot can hold a reserve's blocks, and then a release frees nothing. Below the floor,
helperd lists the local snapshots (`tmutil`, on a worker thread). When a release freed nothing and there are
Time Machine snapshots, helperd thins them, rate-limited (`crates/bold-helperd/src/snapshots.rs`). Event
`disk.snapshots_thinned`. Verify line `disk/local-snapshots` counts each kind: Time Machine (`com.apple.TimeMachine.*`)
and OS update (`com.apple.os.update-*`). OS update snapshots cannot be thinned this way, so they do not start a thin.

**The supervisor watchdog.** helperd decides whether the supervisor is alive from kernel facts: the pid that launchd
reports, the process state and the CPU time. It does not trust the age of the supervisor's status file, because a row
can touch that file. The `guard/sup` verify line is red for no pid, a stopped process, a zombie, or no CPU time for
the wedge time. There is no amber, and unknown is red. On a full disk a stale status file with a live supervisor is
ok: the detail says to free space first and not to restart the supervisor.

The watchdog acts only when the process is stuck **and** the status file is stale. It sends SIGCONT, waits, and looks
again. If the supervisor did not recover, it restarts the launchd job. It acts at most once per cool-down
(`sup_wedge`, `sup_cont_wait`, `sup_cooldown` in `crates/bold-helper-core/src/lib.rs`). It runs only where launchd
runs the supervisor as a system daemon (`sup_judge`). On the workstation profile it does not run.

## SSD writes

**The budget.** Each row has a write budget per UTC day: the row field `writeBudgetGbDay`, default 64 GB
(`DEFAULT_WRITE_BUDGET_GB_DAY`). The supervisor adds the disk-write counter of every process of the row's tree, once
per process (keyed by pid and start time).

| The row's measured bytes | What happens |
|---|---|
| at the budget | The row's processes move to the macOS background band (`taskpolicy -b`). Event `guard.write.throttle`, a red `guard/writes.<row>` line. A large download slows down, it does not fail. |
| at twice the budget | The row stops until the next UTC day. Event `guard.write.stop`. |
| the next UTC day | The throttle is lifted and the row starts again. Event `guard.write.lift`. |

A manual `svc start` of a stopped row lifts the stop for the rest of the day and starts the count again.

**The throttle is by identity and confirmed.** Each `taskpolicy` call names a pid and its start time, and it runs on
a worker thread. A process counts as lowered only when the worker reads the background flag back. A process that was
in the background before BoldOS acted is never touched and never lifted. A child forked from a lowered parent
inherits the flag and is recorded, so the lift reaches it. An owed lift is kept while its process lives, across a
supervisor restart, and retried. After repeated failures the guard writes an error event.

**Measured and inferred bytes.** macOS keeps no disk counter for a dead child. A row that writes only through
short-lived children shows almost nothing in its own counters. So the guard also reads the internal disk's write
counter (`ioreg`, on the worker thread). The bytes that no live counter explains are split among the rows that reaped
children in that interval. They are shown apart, as `inferredBytes`. Only the internal disk counts.

**Inferred bytes never throttle or stop a row by themselves.** They are a guess: an outside writer can be billed to a
row. Past twice the budget in inferred bytes, with most of the split, the guard runs a **pause test**:

1. The supervisor records the test in `<sup>/guard-paused.json`; with no record there is no freeze. It reads the volume's write rate, freezes the row's
   process group (SIGSTOP) and reads the rate again.
2. The test passes when the rate fell by most of the row's share (`guard::pause_test`).
3. The test runs twice. The row stays frozen between the two tests. One failed test ends the run.
4. Both pass: the row stops for the rest of the UTC day (`proof` "pause test"). A test that ends after UTC midnight
   stops nothing: the new day's budget is fresh.
5. Otherwise the inferred bytes come off the row's count. Event `guard.write.outside`. Nothing throttles the row.

One test runs at a time on the box. Health checks of the row are skipped during a test. If the supervisor dies in a
freeze, the next one sends SIGCONT at its start (event `guard.write.thaw`). After an "outside" verdict the row has a
cool-down that grows with each verdict, up to a cap (`OUTSIDE_COOL_S`). No pause test starts for that row in the
cool-down. Measured bytes still stop a row in a cool-down. The timing constants are `PAUSE_*` and `*COOL*` in
`boldos/src/guard.rs`.

**BoldOS's own writes are capped.** The event writer has a segment size, a total size and a daily budget for `info`
lines (`crates/bold-proto/src/writer.rs`). The Tier 0 audit is coalesced. bold-web logs only failed requests.

### The disk wear monitor

The write budget is per row. The wear monitor keeps the record per physical disk, internal and external. It reports.
It never throttles or stops anything.

- **It reads device counters only.** Bytes written and read per disk come from one `ioreg` call a minute. The NVMe
  health log comes from `diskutil info` on the whole disk, at most once an hour per disk. It walks no filesystem and
  touches no volume: a walk of a busy external volume can hang every writer.
- It runs on its own worker thread. A tool that runs past its limit is killed, and that disk's next health read
  waits longer. Limits and cadences: `boldos/src/wear.rs` and `boldos/src/slow.rs`.
- **The ledger**, `<sup>/disks.json`: bytes per UTC day for a bounded number of days and disks. A disk's id is a hash
  of its serial; the serial is never written. A counter that restarted (a new boot, a re-attached disk) counts from 0.
  Below 1 GiB free the ledger is not written; nothing is lost while the supervisor runs, because the counters are
  cumulative.
- **The projection** is an estimate: lifetime bytes written over percentage used gives bytes per percent, and the
  measured write rate gives the years left, with a range. It assumes that the future rate equals the measured rate.
- **smartctl is optional and never shipped.** When `diskutil` has no health log and the owner installed `smartctl`,
  BoldOS runs it as a separate program and reads its output. BoldOS does not ship, link or install it (its licence).
- **Where:** `status` field `data.disks`, the dashboard's Disks screen, and one verify line per attached disk,
  `disk/wear.<bsd>`. The line is red only on the SMART critical warning. A disk that needs watching (high percentage
  used, low spare, rising media errors) is ok with a warning. No health log is an info line.

## File descriptors, processes and threads

- **Rows.** At the exec each row gets an open-file limit and a process limit (`guard::spawn_policy`; the row field
  `limits`). The process limit counts every process of the role user, and all rows share that user. So the default is
  the supervisor's own limit minus a reserve (`NPROC_RESERVE`). A fork bomb in one row stops at its limit and leaves
  room for the supervisor.
- **helperd** has a connection cap (`conn_max`). At the cap it closes the oldest idle connection. When every
  connection runs a verb, the new one gets exit 5 "busy" at once. A request line has a deadline, and an idle
  connection is closed. When no thread can be made, the connection gets the "busy" answer and helperd does not panic.
  The accept loop backs off after an error.
- **Tier 0 never waits behind slow work.** `status` and `verify` take no lock. `svc.stop` takes only the row's lock
  and `app.stop` only the app's lock, so they work while a change holds the single-flight lock.
- **No `launchctl` on the request path.** Background threads ask launchd, and `status` and `verify` read the kept
  answer. An answer that is too old is "unknown", and unknown is red.
- **Child commands** on the `status` and `verify` paths run with closed stdin, a hard timeout and capped output.
  `verify` has one budget for all module scripts; a script that does not start in time is a red `skipped` line.
- **Clients.** The CLI and bold-web wait a bounded time for every read verb, then answer exit 6: 20 s, and longer for
  the verbs whose work is longer (`client::timeout_for`: `verify`, `plan`, `needs`, `update`, `disk`, `job.wait`). The
  limit covers the whole call: connect, send and answer. A change has no limit, but its connect is bounded.
- **bold-web** and the **supervisor's control socket** have their own connection caps and request deadlines. The
  control socket of a system install accepts a state change only from root.

## Runaway system daemons

Planned, not built. The design is a `health` module that watches a short allow-list of Apple daemons that leak
(first: `fseventsd`), captures evidence, and restarts one through helperd. No module, verb or probe for it is in the
code. The design is `docs/history/runaway-daemons.md` (decision 28 in `docs/decisions.md`).

## Where to see it

- `boldos status --json`: `data.guard` (disk, reserve, connections, audit, events, and `sup`: the supervisor's memory
  and write state per row) and `data.disks`. `view` in `crates/bold-helperd/src/guard.rs` owns the field list.
- `boldos verify --module guard`: the `guard/*` lines. `boldos verify --module disk`: `disk/local-snapshots` and
  `disk/wear.<bsd>`. An unmeasured value is red, never healthy.
- `boldos events`: the `guard.*` events, `row.remove`, `disk.snapshots_thinned` and `log.dropped`.
- State files: `<sup>/guard.json` (shed, write book, lowered processes, cool-downs), `<sup>/guard-paused.json`,
  `<sup>/ballast/`, `<sup>/disks.json`, `<state>/reserve/`.
- Test seams: the guard's times and thresholds have test-only environment overrides. They are read in one place, the
  supervisor's start-up in `boldos/src/daemon.rs`.

## The stress tests

`tests/stress/` holds shell scripts **for a dedicated test Mac only**. They choke the Mac on purpose. Each script
refuses to start without `BOLD_STRESS_DEDICATED=yes`. Each has a hard stop (`STRESS_SECS`) and a cleanup trap, and
keeps its files in one directory that the trap deletes (`tests/stress/lib.sh`). The scripts that add rows need `sudo`.

- **One resource at a time:** `run-all.sh` runs `cpu`, `memory`, `disk-fill`, `ssd-writes`, `fd`, `forkbomb` and
  `logspam` in turn, each with the probe beside it. More single loads: `memory-critical.sh` (real critical pressure),
  `swarm.sh`, `rogue.sh` (root load outside every row), `write-outside.sh` (the pause test's negative control) and
  `snapshot-thin.sh`. `threadbomb.sh`, `thermal.sh`, `zonemap.sh` and `lifeboat-exp.sh` test the lifeboat.
- **Everything at once:** `choke.sh` runs every load together and asks the guard's own question.
- **The probe:** `probe.sh` times `status`, `verify`, the dashboard page and a stop of the offender row, once a
  second, and writes one JSON line per call.
- **The verdict:** `node tests/stress/summarize.mts <results>` prints percentiles, calls over their bound, bad exit
  codes and the longest unresponsive interval. The bounds are in `BOUNDS` in that file. It exits 1 on any failure.
- **The cause:** when a probe call is slow, `snap.sh` takes a bounded snapshot of the box and names a likely cause
  in `cause.json`. `probe-overhead.sh` measures what the probe itself costs.
- `boot-clean.sh` cleans up after a run that ended in a panic or a power cut.
- `gap-rollback.sh` is not a load: it cuts an update inside its gap (`docs/parts/update.md`, "Automatic rollback").
- After `disk-fill.sh`, check with `df -h /` that the space came back.

The other tests are unit tests beside the code, `crates/bold-helperd/tests/guard.rs` and `tests/supwatch.rs`, and
`boldos/tests/integration.sh` (the pause test, the kill mark, the lifeboat hold, the shed, the group reap).

## Limits and not verified

**Platform**

- The real-Mac runs are on one Apple silicon test Mac (16 GB) on macOS 27. Not run on Intel. Not run on macOS 26.
- `choke.sh` passed on the test Mac with every load at once. One run shows a race narrowed, not won for certain.

**Priority**

- The launchd throttle of a daemon with no `ProcessType` is quoted from the man page. It is not measured.
- The higher nice value on helperd made no measurable difference under a root CPU load on the test Mac.
- The effect of the disk I/O policies is not measured.
- Whether jetsam spares the control plane before a workload under critical pressure is not verified.

**Memory**

- The warn and critical percent lines are a first choice from two runs. They are not tuned.
- A child that calls `setsid` or `setpgid` leaves the row's group. The group reap does not reach it.
- When an s6 supervisor is killed with SIGKILL, no `finish` runs and the row's children become orphans. Not fixed.
- Of the group-reap paths, only `stop` and removal on reload were observed on the test Mac. The others are read from
  the code.
- Removal on reload blocks the supervisor's one request loop for a bounded time. A stop sent meanwhile waits.
- When the supervisor itself exits, rows keep running on purpose. The next supervisor adopts them.

**The kill mark**

- A runner that a program starts itself (a model server's runner child) is not marked. Not verified on a real one.
- The kernel killed a marked process once on the test Mac. The integration test sends the SIGKILL itself.
- The safety ballast is not run on the test Mac as its own test. Only the integration test covers it, with a small
  ballast.
- The test Mac once reached a deadlock and a panic while the ballast was marked and present. The kernel may not reach
  the ballast in time on a Mac with a GUI session. The cause is an inference.
- A larger marked process goes before the ballast. GUI apps carry a suspend mark, and a suspend frees nothing.
- Whether the kernel counts the ballast's incompressible pages in full is not checked.

**The lifeboat hold**

- The hold is not verified on the test Mac under a real lifeboat kill. The modes of the lifeboat's folder and log on
  an installed box are not verified.
- A real kill read through the kill record on a box is not verified. The second look's log re-read has no test.

**Disk space**

- helperd's retry of a critical write from its reserve is tested with a fake disk. It is not seen on the test Mac.
- The supervisor's keep was spent in pieces on the test Mac, and every save landed. That is one run.
- A snapshot that pins the supervisor's ballast is not tested with a real snapshot. Snapshot thinning passed once on
  the test Mac with one Time Machine snapshot. A thin with many snapshots, or at 0 bytes free, is not measured.
- APFS volumes share their container's space. Another volume can take what a reserve frees.
- A volume that hangs a write, and does not fail it, still blocks a stop. Not measured on a hung volume.
- Only a separate APFS volume with its own reservation guarantees a write at 0 bytes free. Not built.
- The supervisor's event stream has the size caps and the daily budget, but no free-space check.
- A `verify` timeout kills the direct child only. A stuck grandchild of a module script stays.
- The `verify` timeouts can add up past the CLI's wait: the budget covers module scripts only.

**SSD writes**

- The volume rate includes every writer. A noisy box, or a row with bursty writes, can fail a true pause test. That
  fails safe: no stop.
- The split weight is the elapsed time of reaped children. A row that reaps idle children draws a share. The weight
  decides only who is tested.
- A row is frozen twice in a pause test. A health probe from outside can fail in that time.
- A fast writer overshoots its budget by what it writes in the two measuring windows.
- The cool-down is a hole: a runaway that writes only through short-lived children, next to an outside writer, is not
  tested until the cool-down ends. The cool-down is not run on the test Mac as its own test.
- The volume signal does not exist when `ioreg` fails. A Mac with two internal disks is summed. An external disk in
  the `ioreg` parser is tested only with a synthetic block.
- A child that was in the background before its parent was lowered reads as inherited. Its lift changes its policy.
- After an upgrade from a release without the recorded line, a worker forked in the upgrade gap can stay in the
  background band. Recovery: `boldos svc restart <row>`. The recovery is read in the code, not run.

**The disk wear monitor**

- An external disk of any kind is not tested: only a synthetic `ioreg` block.
- `smartctl`'s real output is not read. Whether the role user may open the device is not known.
- `diskutil`'s health log on an external NVMe, an Intel Mac or a macOS before 27 is not checked.
- The monitor is run in unit tests and in a live probe as a normal user. It is not checked in a deployed release as
  the role user under launchd.
- Driver ids across an unplug and replug, and counters across sleep and wake, are not observed.
- The Disks screen is compiled. It is not opened in a browser.

**helperd under failure**

- The thread-failure path and the accept back-off are built. They are not run on the test Mac.
- A connect that hangs is tested with a stub, not with a real hang.

## Where the code is

| Path | What |
|---|---|
| `boldos/src/guard.rs` | The supervisor's pure decisions: spawn policy, cap, memory level, shed, write book, pause test, throttle plan. |
| `boldos/src/daemon.rs` | `guard_tick`, the events, the test overrides, row removal. |
| `boldos/src/backoff.rs`, `boldos/src/state.rs`, `boldos/src/finish.rs` | The hold rules, the readers of the lifeboat's log and kill record, the group reap. |
| `boldos/src/ballast.rs`, `boldos/src/pcballast.rs` | The disk ballast and the safety ballast. |
| `boldos/src/slow.rs`, `boldos/src/wear.rs` | The worker threads (`ioreg`, `taskpolicy`, disk health) and the wear ledger. |
| `crates/bold-helper-core/src/room.rs` | The disk bands, helperd's reserve, critical writes. |
| `crates/bold-helperd/src/guard.rs` | helperd's guard thread, `status.guard`, the `guard/*` verify lines. |
| `crates/bold-helperd/src/supwatch.rs`, `snapshots.rs`, `wear.rs` | The supervisor watchdog, snapshot thinning, the wear lines. |
| `crates/bold-helperd/src/dispatch.rs`, `server.rs` | The download gate, the act-first stops, the connection limits. |
| `crates/bold-proto/src/writer.rs` | The event writer's caps. |
| `scripts/release/pkg/plists.sh` | The launchd keys of the control plane. |
| `tests/stress/` | The real-Mac stress tests. |

History: `docs/history/resource-guard-full.md`, `docs/history/disk-wear.md`, `docs/history/runaway-daemons.md`.
