# The CPU ledger (`bold-cpu`)

`bold-cpu` answers one question: what uses the CPU on this Mac, all the time. Every busy CPU-second in a window is
charged to a process, to the coalition of a process that already exited, or to a named kernel remainder. The charges
close against the host's busy ticks, so the numbers add up. A tool that lists the top processes does not do this:
a process that forks and exits a thousand children a minute never shows in a list of live processes.

It is a separate small binary, not a part of the supervisor. It reads the kernel and writes JSON lines. It starts no child
process and listens on no port.

```sh
bold-cpu sample --secs 60                 # one window now: who used the CPU, and the closure line
bold-cpu since-boot --top 10              # every live coalition: lifetime CPU / time as non-empty = average cores
bold-cpu daemon --state D                 # the always-on ledger: writes D/cpu.jsonl every 5 minutes
bold-cpu report --state D --hours 24      # the consumers of the last 24 hours, with a class each
bold-cpu report --state D --days 30       # the same from the daily rollup
```

`sample`, `since-boot` and `report` take `--json` for an agent. `daemon` takes `--sweep-ms` (5000), `--pass-s` (30),
`--row-s` (300), `--rows N` (stop after N rows, for tests) and `--prefs FILE` (the owner's decisions file; default
`/Library/Application Support/BoldOS/decisions.json`; a test or a drill points it at another file). As a normal user the tool works and
reads only that user's processes; it needs no sudo and the daemon is meant to run as root.

Status: built and installed by the `cpu` module as a row of the root supervisor tree (next section), with the storm
posture below. Run as a normal user on the dev Mac (10-minute daemon runs, two `sample` runs, a disk-full drill), and as
root in a VM under five storms ("Storms", below).

## Installed: a row of the root tree

The ledger is not a LaunchDaemon of its own. The module `cpu` (`modules/cpu`, Tier 1, `changes = "none"`, on by default for
every preset) writes one fragment, `registry/root.d/cpu.json`, and the root supervisor tree (`docs/parts/supervisor.md`)
runs the row as root:

```json
{"id": "cpu-ledger", "kind": "server", "managed": "sup", "expect": "up",
 "run": ["/Library/BoldOS/bin/bold-cpu", "daemon", "--state", "/var/boldos-root/cpu"],
 "priority": "control", "stopGraceS": 5, "rssCapMb": 64, "writeBudgetGbDay": 1}
```

- **What the root tree gives with no new code:** root (every process's rusage, so `unread` should fall to about 0), the
  restart policy and its backoff, the per-row logs, the `control` priority (the supervisor's own nice value and disk I/O
  policy; never shed, never the kill mark), the footprint cap, the write budget, and the lifeboat's protection (uid 0 and
  `/Library/BoldOS/` are on its list).
- **What it costs:** it depends on `rootsupd`. That is acceptable: the ledger records a storm, it does not act in one. The
  lifeboat stays the one BoldOS process that runs on its own.
- **The folder** `/var/boldos-root/cpu` is root-owned and mode 755, files 0644: `boldos cpu` reads it as the caller. `apply`
  makes it. `remove` takes the fragment out and leaves the folder: it holds the owner's numbers.
- **The switch:** `boldos prefs set cpu.ledger off` idles the daemon (it reads `decisions.json` once a pass; it does not
  exit, so the supervisor does not restart it). `on` is the default; an unreadable file means on.
- **The launcher:** `bold-cpu` is a release binary with a launcher copy in `/Library/BoldOS/bin` (nine launchers now), so the
  row's path does not change across updates, and an update that changes the program restarts the root tree
  (`switch::root_rows_changed`).
- **The workstation profile has no root tree.** The module does not apply there: its plan says so, and its verify reads
  `cpu ledger absent`. There the tool still runs by hand as the owner.
- **The `verify` lines** are all info: `cpu ledger` is `fresh` (status.json at most 90 s old), `stale` (older: a warn),
  `off` (the pref) or `absent` (no status yet); `cpu mode` is `root` or `user`; `cpu accounted` is the last closed row's
  process, exited and kernel shares of busy time, and its unread count (`status.json` has it as `last_row`).

`boldos cpu [--hours N | --days N] [--top N] [--json]` reads the folder (the last 24 hours by default; `--days` reads the
daily rollup). It links `bold-cpu` as a library and starts no child process. It prints the report, the storm line and
one `ledger:` line from `status.json` (its mode and age, rows closed since it started, rows held, rows dropped). `boldos cpu since-boot
[--top N] [--json]` reads each live coalition once, like `bold-cpu since-boot`. `BOLD_CPU_DIR` points the verb at another
folder (a test, or a development tree that ran `bold-cpu daemon --state` there). It is a read tool for `boldos mcp`.

## How it works

### The kernel reads

macOS puts every launchd job and every app in its own **resource coalition**. A child inherits its parent's coalition.
A coalition's CPU total includes the tasks that have already exited, which a process list cannot show. Coalition 1 holds
`kernel_task` and `launchd`. Any user may read a coalition's counters.

| Read | Call | Used for |
|---|---|---|
| The live coalitions | `proc_listcoalitions` | which coalitions exist |
| One coalition's counters | `coalition_info_resource_usage` | its CPU, exited tasks included |
| A process's coalition | `proc_info` (flavor `PROC_PIDCOALITIONINFO`) | which coalition a process is in |
| A process's CPU and its reaped children's | `proc_pid_rusage` | `own` and `kids` for each process |
| The process table | `sysctl kern.proc.all` | pid, parent, start time, name |
| The host's busy ticks | `host_statistics(HOST_CPU_LOAD_INFO)` | the total the charges close against |

All of them are in `crates/bold-sys` (four new unsafe sites for the coalition and host calls). `bold-cpu` itself forbids
`unsafe`.

**The clock.** A coalition's `cpu_time` is the scheduler's ledger clock. The host ticks and rusage use the recount clock.
The same struct carries `cpu_time_eqos[]`, CPU by effective QoS on the recount clock. `bold-cpu` sums those. The
prototype measured five 30 s windows on the dev Mac with no coalition born or reaped: the sum of `cpu_time` was 82.6 to
97.3 % of the host's busy time, and the sum of `cpu_time_eqos` 95.9 to 99.2 %. If a kernel's struct is not the layout `bold-cpu` knows, the sum is refused and the row says
`"clock":"ledger"`.

### Sweeps and passes

- A **sweep** every 5 s: the host ticks, the list of coalitions, the counters of each, and the host ticks again. A
  coalition that lives longer than 5 s is seen, and its CPU up to its last sweep is kept. The host busy time is taken
  at the midpoint of the two reads.
- A **pass** every 30 s: a sweep, then the pid list, then the rusage of each pid, then the process table, then each
  process's coalition. **The order matters.** Rusage first, table second. In the other order a child that was reaped
  between the two reads is counted twice: once as its own row and once inside its parent's `kids`. A process born
  between the pid list and the table is `unread` for that pass.
- A **window** is the time between two passes. A **row** is ten windows (5 minutes).

### The rules of one window

- `busy` is the change in `user + system + nice` host ticks, summed over all CPUs, with wrapping subtraction (the
  counters are `u32`).
- A coalition's change, `ΔC`, is the sum of its sweeps' changes in the window. A coalition first seen with an id above
  the largest id seen is new, and all its CPU counts. An older coalition seen for the first time is only a baseline. A
  counter that goes down counts 0 and is counted in `shrink`.
- A process (key: pid and start time) is charged its change in own CPU plus its change in reaped-children CPU. A process
  born in the window counts its whole life. An older process with no baseline counts nothing: its coalition's
  remainder takes it.
- **Owed.** A process seen at the last pass and gone now was reaped by its nearest surviving ancestor on the last
  pass's parent chain (stop at pid 1). That ancestor's children counter grew by the child's whole total, so the
  ancestor owes it and pays it from its own change in children CPU. Unpaid debt carries one window and then drops. This
  charges a fork storm to the parent that forks, once.
- The **remainder** of a coalition, `ΔC` less what its processes were charged, is held for one window. A later
  overshoot claims it back first. What is not claimed is booked as `ex[<coalition name>]` one window late: the CPU of
  tasks that exited, or of processes that could not be read. Coalition 1's positive remainder is `kernel_task`'s.
- `over` is a process charge beyond its coalition's change, and a charge to a process in no tracked coalition.
- `kern = busy - (ΣΔC + over)`: busy time that no live coalition holds. It can be negative by rounding.

### The row identity

In every row, exactly in ticks and within half a millisecond per term in the file:

```
by + ex + kern + held - held_in = busy
```

`by` is every process charge (it includes `over`), `ex` is the booked exited CPU, `held` is the remainder held at the
end of the row, and `held_in` is the one held at its start. The tests check the identity over hundreds of random windows.

Two points differ from a plain reading of the plan:

- A **restart** (start, a clock change, time going back, a pass later than ten pass intervals, a sleep) drops the carry,
  so the daemon closes the row in progress at that moment, short, and starts the next from nothing. No row spans a
  restart. The first row after a restart has `held_in_ms` 0, not the previous row's `held_ms`.
- `over` also counts a process charged in no tracked coalition, so the identity stays exact.

### Names

A process is named by the innermost `X.app` bundle in its executable's path, else by its `comm`. A coalition is named by
the member whose parent is outside the coalition (the one launchd started), the oldest if several. A coalition with no
live member keeps its last name. Coalition 1 is `kernel_task + launchd`.

## The files

All in the state folder `D` (`--state`). Files are mode 0644.

**`cpu.jsonl`**: one JSON line per row, integer milliseconds. At 16 MiB it is renamed `cpu.1.jsonl`, which replaces the old
one.

```json
{"v":1,"ts":..,"dt_ms":..,"ncpu":..,"mode":"root"|"user","clock":"eqos"|"ledger","busy_ms":..,
 "by":[[name,ms],...],"by_other":[count,ms],"co":[[name,ms],...],"co_other":[count,ms],
 "ex":[[name,ms],...],"ex_other":[count,ms],"kern_ms":..,"over_ms":..,"held_ms":..,"held_in_ms":..,
 "seen":{"co_new":..,"co_gone":..,"ids_issued":..,"unread":..,"shrink":..},
 "cost":{"self_us":..,"sweep_us_max":..,"pass_us_max":..},
 "lag_ms_max":..,"load1_max":..,"pressure_max":..}
```

`by` and `co` list the top 32 names, `ex` the top 16. The rest is in the `_other` pair (how many names, how many ms), so a
list plus its other is exact. `seen.unread` is the largest number of processes whose rusage could not be read at one
pass. `cost.self_us` is the daemon's own CPU in the row.

The last three fields are the storm fields (`v` stays 1: they are added at the end of the line).
`lag_ms_max` is the most a sweep or a pass started after its due time in the row, in ms. `load1_max` is the largest 1-minute
load average read at a pass (`bold_sys::loadavg1`). `pressure_max` is the largest memory pressure level read at a pass
(`kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical). A field is left out when it was not read. **A reader
treats a missing field as unknown, never as 0:** a row from before the change has none, and `boldos cpu` prints a
`storm:` line only from the rows that do. The daily rollup does not keep them.

**`cpu-daily.jsonl`**: one line per UTC day, written after the day ends (a quarter of an hour of grace) and at daemon
start for any finished day that is missing, from that day's rows, so a restart loses nothing. Per coalition name (the
64 with the most CPU that day): `sum_ms`, `active` (rows with at least 3,000 ms, which is 1 % of a core) and `max_ms`.
For the 24 largest also `codes`: 288 one-byte log codes of its cores, one per 5-minute slot of the day, as hex. A code
is 0 below 0.0005 cores, else `1 + floor(ln(cores / 0.0005) / ln(1.042))`, capped at 255. That is steps of 4.2 %, up
to about 17 cores. Any percentile over any span comes from the codes. This is the log-bucket idea of DDSketch, with no
crate. A `have` field (a bitmap) says which slots hold a window, so the hours a daemon was down are not read as an idle
Mac.

**`status.json`**: the daemon's counters (sweeps, passes, rows, failures, the last window), replaced atomically at each
pass. It also has `last_row` (the last closed row: `ts`, `dt_ms`, and the closure `busy_ms`, `process_ms`, `exited_ms`,
`kernel_ms`, the same four as percent, `unread`; no nested object, so `modules/cpu/verify.sh` cuts it out with `sed`),
the storm fields of the row in progress, `unwritten` (rows of any rows file held in memory because a write failed) and `dropped` (rows
lost because the hold was full), and `mlock` (what the stack lock did: `text_kb`, `stack_kb`, `error`).

## The resource ledger: five more files (2026-12-19)

The same daemon, the same 5 s sweep and 30 s pass, and the same engine (`crates/bold-cpu/src/cumul.rs`) book five more
quantities. The plan is `docs/plans/2026-12-19-resource-ledger.md`; the research is
`docs/history/resource-ledger-research-2026-12.md`. **No new kernel read is made in the sweep:** the coalition call already
returns the counters (slots 6, 7, 8, 11 to 19, 39, 40, 41, 44), and `bold_sys::CoalUsage` now keeps all 48 words in `raw`. The
pass reads rusage at flavor 6 (V6) instead of V2: the same call, the same unsafe block, a larger buffer
(`docs/decisions.md`, 2026-12-19). The row of every file closes at the same moment as the CPU row, and each file has the
16 MiB rotation, the held backlog and the log-once edge lines of `cpu.jsonl`. Every line is
`{"v":1,"ts","dt_ms","windows","mode","<block>":{...}}`.

| File | Block | What it books | Cannot know |
|---|---|---|---|
| `io.jsonl` | `io` | Disk bytes written (V6 `ri_diskio_byteswritten`, coalition slot 7) by process, by coalition and by exited tasks, closed against the host's disk total. Bytes read by coalition (slot 6). | Which process on a shared coalition wrote after it exited (see below). Reads have no per-process side. Bytes that never reach a disk (cache hits). |
| `lw.jsonl` | `lw` | Logical writes: what a process asked the file system to write (V6 `ri_logical_writes`, slots 12 to 15 and 16 to 19 by class), by process and coalition. | Whether `ri_logical_writes` is imm+def+inv+meta (the slots 12 to 15 sum): that definition is read from the header and not proven by a probe. `fs_metadata_writes` (slot 33) is not booked. |
| `en.jsonl` | `en` | Energy in mJ: CPU by process (V6 `ri_energy_nj`) and coalition (slot 11), GPU (slot 41) and ANE (slot 39) by coalition; GPU time in ms (slot 8). | Whole-Mac watts. The rest of the draw is a subtraction against the energy part's meter and the ledger does not join them yet. |
| `mem.jsonl` | `mem` | Footprint (slot 40, a level, live tasks only) by coalition: the largest at any pass and the value at the last pass. The host's page books from sysctls: free, file cache, anonymous, compressor (physical and uncompressed), swap used. Bytes swapped in by coalition (slot 44). As root, the biggest processes from the jetsam snapshot. | `rest_mb` is RAM minus the other four, by subtraction (wired, the kernel, the unnamed). The sum of footprints is not a host total. A normal user gets `fp_p: null` and `fp_p_why: "needs root: ..."`. |
| `churn.jsonl` | `churn` | Tasks started (slot 0), interrupt wakeups (slot 4) by coalition, idle wakeups (slot 5) in sum. | Wakeups by process. |

**The `io` identity.** `by + ex + kern + held - held_in = dev` for writes, to the byte, for the same reason the CPU row
closes: the same engine, with `dev` the delta of the host's disk total. `kern` is the part the engine cannot name: it
absorbs a stale `dev`, a write by a coalition that came and went inside 5 s, and the kernel's own writes. A window with no host
total makes `dev_w` and `dev_r` `null` in the row (never 0), and `boldos cpu --resource io` then says "attribution only". The host
total is the guard's `<ROOT_SUP>/disks-status.json`, `/var/boldos-root/root-sup/disks-status.json` (`--disks FILE`; `sinceBootWrittenBytes` and, new, `sinceBootReadBytes`, from the
same `ioreg` statistics). That file is up to 60 s old, so the row carries `dev_at_ms` (when the guard sampled) and
`dev_from_ms`: a reader can see the skew. A sample older than 180 s is dropped and the next one is a baseline, so a gap is
never booked as one window. A disk that is new is a baseline; a counter that went down counts whole.

**The shared-coalition limit.** The supervisor's rows all run in one coalition. A child that exits takes its bytes and
energy into that coalition's exited-task total, so they cannot be charged to the row. Only CPU has the reaped-child
counters (V6 words 12, 13 and 17) that name them. `boldos cpu --resource io|lw|en` prints this note.

**The layout guard.** The coalition layout is trusted only when the kernel wrote at least 45 words (`has_resource_slots`). A
kernel that wrote fewer keeps the CPU row and writes no resource row (`status.json`, `res`, says so). The layout was pinned
on xnu-12377 and one Mac that wrote 50 words.

**Top N.** The lists are bounded: writes by process 16, by coalition 16, exited 8, reads 8, logical writes 16 (exited 8), CPU
energy 16 (exited 8), GPU 8, ANE 4, task births 8, wakeups 8, footprint by coalition 16, by process 16 (the root list keeps 32
and writes 16), swap-ins 8. Each list has its `_other` pair, `[how many names, their sum]`.

**Memory by process needs root.** `mem` as a normal user has `fp_p: null`. As root the pass reads the jetsam snapshot
(`bold_sys::jetsam_entries`) once per pass. The `pages` offset (88) is pinned by a probe; the compressed (120) and IOKit (160)
offsets are from the header. As root on a test Mac (2026-12-19) all three agreed with `footprint` to within 1 MB.

**Thermal.** Every CPU row has `thermal_max` after `pressure_max`: the highest thermal pressure level read at a pass
(0 nominal to 4 sleeping), through the lifeboat's libnotify reader in `bold-sys`. A missing field is unknown, never nominal.

**The rollup guard.** `roll_complete_days` reads the whole rows file. It now runs at start and then only when the key
`now - 15 min, in UTC days` moves, once a day, and a failed roll is tried again at the next row. That removes the 72 ms every
5 minutes noted under Cost. (The plan said "the UTC day of the row differs"; the key has the grace in it so the roll is not
spent before yesterday is complete.)

## What you can ask

`bold-cpu sample --secs 60` runs the same sweeps and two passes for one window and prints the **accounted line**:

```
accounted: process 68.9 %, exited 25.1 %, kernel 6.0 %, over 0.0 % (inside process), unread 303
```

`process` is `by / busy`. `exited` is `(ex + held - held_in) / busy`. `kernel` is `kern / busy`. The three add to 100 %.
Below it come the top processes, the top coalitions, the top exited, the cost, and what the kernel reported.

`bold-cpu report` prints the same line over a span, then the consumers: CPU, average cores, share of busy time, the
median (`p50`) and the 90th percentile (`p90`) of its cores over the windows, how often it was active, and a class.

| Class | Rule (thresholds are ours; no vendor publishes any, so tune them by replay) |
|---|---|
| perpetual | active in at least 90 % of the windows, and `p50` at least 1 % of a core |
| bursty | mean at least 1 % of a core, and (active in under 20 % of the windows, or mean at least 3 times `p50`, or `p50` under 1 % of a core) |
| intermittent | the rest |

`--hours N` reads `cpu.jsonl` (and `cpu.1.jsonl`). A name that a row does not list was quiet in that row. A row cut short
by a restart (under half of 5 minutes) counts in the sums and is not a window, so a daemon run with `--row-s 20` has no
windows to classify. `--days N` reads `cpu-daily.jsonl`; a name has codes only on the days it was in that day's top 24,
and on the other days its windows count as quiet for the percentiles, but its sums still count.

`boldos cpu --resource io|lw|en|mem|churn|all` (and the same `resource` argument of the MCP read tool) reads the other five
files the same way and prints the top names of each over the span, the share of the host's disk writes that `io`
accounts for, and the notes above. The default is `cpu`, and its answer is unchanged. `--days N` is N times 24 hours of rows:
the five files have no daily rollup. Counters add over the span, levels (`mem`) take the largest or the last row. The energy
part's `minutes.jsonl` is not joined, so there is no "rest of watts" line.

`bold-cpu since-boot` needs no history. Most launchd jobs were created at boot, so a coalition's lifetime CPU over the
time it has had a member (`time_nonempty`) is its average in cores since boot, exited tasks included. It prints the host's
busy total, how much of it the live coalitions hold (the rest is coalitions that were reaped, and the kernel's
uncharged time), and each coalition's top live members. Uptime comes from `kern.boottime`.

## Power hogs

An app (a coalition: an app and its helpers) that draws far over its usual power for an hour is **noted**. Nothing is
alerted, and nothing is restarted, quit, demoted or killed. The rule is pure (`crates/bold-cpu/src/hog.rs`); its files
are written by `hog_store.rs`. The daemon calls it as each row closes, with the energy of every coalition, before the
row's top-N cut. No new kernel read.

### The rule

- An app's **watts** in a row: its CPU, GPU and ANE energy divided by the row's time.
- Its **usual**: the 90th percentile of its watts over the rows in which it was active (0.1 W or more) in the last 14
  days, without the rows of its hog episodes that were held to a usual and without the newest 12 rows (the hour being
  judged). With under 24 active rows it has no usual. The rows of an episode that had no usual count only when the app
  has 288 active rows (a day) in all: so a steady new app gets a usual, and a quiet app's runaway of some hours does not
  become its usual. An `opened` line with no
  `closed` line counts too: it ends where the app's next episode starts, else at its last known end. The usuals are built from `en.jsonl` at start and once a day. A small app that a row's
  list cut is not seen in that row; it does not count as 0 W.
- Its **line**: `max(0.5 W, 2 x usual)`, With no usual it is 3 W while the ledger is
  new, and 0.5 W once the ledger holds 288 full rows (a day) in the 14 days: the Mac has a history, and the app has drawn
  little in it. The line stays as it is while the hog is open.
- **Opens** when 10 of the last 12 full rows are at or over the line. **Closes** after 3 rows in a row under it.
- A short row (under half the nominal length: a restart or a sleep cut it) counts neither way. Time held is the sum of
  the rows' times, so a gap is not time held. An open hog whose last row at the line is over 90 minutes old (a sleep, a
  daemon that was down) closes, and what comes after is another episode.
- An open hog of an app with no usual closes as `learned` once the app has one. The usuals are also read again every 12
  rows (an hour) while the ledger holds under 288 rows and while such a hog is open. So the 0.5 W line starts, and a
  steady new app is learned (after about a day of rows), within an hour.
- `kernel_task + launchd` is never a hog. WindowServer can be one: it draws for every app, so its sentence says that
  something on the screen keeps redrawing and macOS does not say which app.
- At most 512 apps keep a usual (the most active), 64 are watched for their first hour and 32 can be open.
- Off by default since 0.1.94: `boldos prefs set energy.hogs on` starts the noting, `off` stops it and closes what is open. The check does not depend on
  `energy.measure`.

### Where it shows

- `boldos energy apps` and `boldos energy`: the open hogs and the past ones, as facts, for example "Spotify has used
  2.4 W for 3 h, 6 times its usual 0.4 W."
- `boldos verify cpu`: one info line, `power hog`: `none` or `noted`. It is never a warn and never a failure.
- The event `energy.hog` (severity info), once at open and once at close. helperd writes it from `hogs.json`, because
  the ledger starts no child and opens no socket. A hog that opens and closes while helperd is down has no event.
- `boldos status`: nothing.

### The files

- `hogs.json`, replaced at each row close: `ts`, `on`, `note` (the sentence about the open ones, or null) and `open`,
  with the sums a restart needs to go on. A file older than 15 minutes says nothing about now.
- `hogs.jsonl` (at 16 MiB renamed `hogs.1.jsonl`): one line when an episode opens and one when it closes (`reason`:
  `under`, `gap`, `off` or `learned`). Each line holds `app`, `start`, `end`, `w_mean`, `w_max`, `usual_w`, `line_w`, `held_ms`,
  `wh`, `cpu_wh`, `gpu_wh`, `ane_wh`, `procs` (the 5 processes with the most CPU energy: macOS gives GPU and ANE energy
  per app only) and `text`.

A restart reads the open episodes back, so it does not lose one or record it twice. A crash between the two writes of one
row close could record an open or a close twice.

### Not built: acting on a hog

The default stays "note only", because BoldOS cannot tell whether the app is doing important work (an export, a build, a
call). An action (restart, quit, demote) would be opt-in per app and would depend on how the app is being used. There is
no such action and no preference for one. The episode records hold what such a choice would be made from.

### Why these numbers

- Measured: one core stuck in a loop draws 0.97 W on an M5 Pro (0.22 W at background priority) and about 1.1 W on an M1
  Max. A line of several watts would miss a stuck renderer, so the floor is 0.5 W: a loop at 80 % of one core on the
  M5 Pro is about 0.78 W.
- Measured in a live run: a quiet app drew 0.015 W, then 0.45 to 0.93 W. It never had a usual (a row under 0.1 W is not
  active), so a fixed 3 W line for it missed the runaway. Hence the 0.5 W line once the ledger has a history.
- Measured (M1 Max): a 21 s Metal job was booked 17.1 W to its own coalition, 18.2 W of GPU energy in all. The whole Mac
  went from 32.9 W to 55.1 W (rough: the Mac was busy and the power telemetry lags).
- Sourced: Activity Monitor's Energy Impact is a relative score, not watts
  (<https://support.apple.com/guide/activity-monitor/view-energy-consumption-actmntr43697/mac>), and its formula gives
  GPU time no weight on the two Macs measured (`/usr/share/pmenergy/default.plist`, `kgpu_time` 0).
- Sourced: the kernel's own CPU monitor acts at 50 % over 3 minutes and is off by default while a task plays audio
  (xnu `osfmk/kern/task_policy.c` and `task.c`; not checked on the running kernel).
- Reported by users, not confirmed by the vendor: a paused music app's helper that loops at 80 to 125 % of a core, often
  after sleep, until the app is quit.

The thresholds are BoldOS's own. They are not tuned on real history.

### Limits

- The energy is the kernel's estimate for CPU, GPU and ANE only. The display, memory, radios and SSD are not in it.
- GPU work that WindowServer does for an app is booked to WindowServer.
- A shared coalition (a terminal multiplexer, a supervisor's rows) is one consumer, and its name is all that is known.
- A game or a long export is a true reading and is noted.
- An armed lifeboat demotes a process that spins on one core (`docs/parts/lifeboat.md`, "Demote"). A demoted process
  draws less, so it may never be noted.
- A runaway that was already running when the ledger first saw the app can set its usual high, and is then not noted.
- In the first day of rows, an app with no usual is noted only from 3 W.
- A quiet app's runaway that lasts over a day of active rows is learned as its usual and closes as `learned`.
- Once the ledger has a history, a new or rarely used app that works at 0.5 W or more for an hour is noted.
- A restart of the daemon starts the hour again for an app that had not opened yet.
- For an app with a usual, a lasting and legitimate rise stays noted until it falls.
- Coalitions with the same name are added together.
- A loop at background priority (about 0.22 W) is under the floor and is missed.
- A paused app whose usual is above about 0.39 W has a line above 0.78 W, so a loop at 80 % of a core is missed.

## Storms

The ledger reads counters that the kernel keeps adding to whether or not anyone reads them. So **a late read loses no
CPU time**: the next read gets the whole total. That fact makes most storms harmless to the numbers. What a storm can do is
stop the ledger, kill it, make it lose its own rows, or make it the problem. The root row is protected (it runs at
`control` priority and nothing sheds it), so it must bound itself.

| # | Storm | What it does to the ledger | The answer | Where |
|---|---|---|---|---|
| S1 | CPU (load far over the cores; thermal throttling is the same case) | Sweeps start late. A coalition that lives inside a longer gap is booked to `kern`. | `control` priority. The loop never bursts to catch up (`schedule::step`). `lag_ms_max` and `load1_max` show the storm in the row. | `schedule.rs`, `daemon.rs` |
| S2 | Fork, exec or thread storm | More processes and coalitions: a pass costs more. Exited tasks stay in the coalition counters (the owed rule). | The kernel bounds the count (`kern.maxproc`). The S8 watchdog bounds a pass that grows without end. | exists |
| S3 | Memory (pressure, compressor, swap, zone map) | Its own pages are compressed or paged out, so each sweep faults and stalls. A stall loses nothing. | The stack is locked at start, the lifeboat's way (`bold_sys::memlock`, no new FFI). `rssCapMb: 64`. The lifeboat and the memory shed never touch a `control` root row. `pressure_max` shows it. | `daemon.rs` |
| S4 | Disk full | Every write fails: the rows are lost, and a log line comes every 30 s. | A row that cannot be written is held in memory (at most 1 MiB, the oldest dropped first and counted) and written, oldest first, at the next row close. Each kind of write failure (each rows file, `status.json`, `hogs.json`, `cpu-daily.jsonl`) logs once when it starts and once when it ends. | `backlog.rs` |
| S5 | Disk I/O (the SSD saturated) | A write blocks the loop, so the next sweep is late. Nothing is lost. | No `LowPriorityIO`: `control` keeps the default I/O policy. The writes are small (under 2 MB a day). `writeBudgetGbDay: 1`. `lag_ms_max` shows it. | the row |
| S6 | File descriptors used up | An append cannot open its file. The reads need no descriptor. | The same backlog as S4. | `backlog.rs` |
| S7 | A log flood from another process | Only the disk I/O of S5. | Its own log is rate-limited: read failures already were; write failures are, by S4. | `backlog.rs` |
| S8 | The ledger itself goes wrong (a bug that spins, grows or hangs) | It is protected, so nothing else stops it. | A watchdog thread exits it with code 70 when its own CPU over the last 60 s is above 25 % of one core (about 100 times its normal cost), or when no tick has finished for 15 min on the monotonic clock (a system sleep does not count). A daemon younger than 60 s is not judged on CPU. The supervisor restarts it with its backoff; repeated failures stop the row (`failed`). `rssCapMb` covers a leak. | `watchdog.rs` |
| S9 | Clock (a wall-clock step, a system sleep) | A window could span the step. | A step back (`TimeBack`) and a gap over ten passes (`Late`) restart the baseline and close the row short. The loop runs on the monotonic clock. A test: an 8 h sleep gap closes the row short and no window spans it. | `ledger.rs`, `daemon/tests.rs` |
| S10 | Restart storm (the ledger crash-loops) | Each start runs the daily rollup over the rows file. | The supervisor's backoff bounds the rate. A start on a full 16 MiB `cpu.jsonl` costs 72 to 75 ms of CPU (under the 100 ms line), so the start is not bounded (see "Cost"). | measured |
| S11 | The kernel's rate limit on `host_statistics` | A cached (stale) answer. | One call each 5 s is far under the limit. | exists |

The decisions are pure functions with tests: `schedule::step` (the next due time and the wait; a tick hours late gives one
tick, not a burst), `watchdog::decide` (`Fine`, `Spinning`, `Hung`), `backlog::Backlog` and `Edges`. The thread and the
loop only read the clock and the own CPU and call them. The stack lock locks the main thread's stack; the watchdog's own
stack is not locked. The text lock is refused (EPERM) on Apple silicon, as in the lifeboat; the log line says so once.

**Not built, and why:**

- **An adaptive cadence** (a governor that stretches the sweep under load). A late sweep already loses nothing, and the
  ledger costs about 0.2 % of one core. The S8 cap stops a real runaway.
- **A real-time thread.** No miss is measured. The owner's rule: build priority only after a measured control-plane
  miss.
- **Locking the code pages.** Apple silicon refuses it, root or not. The stack lock is the part that works.
- **A health probe.** A root row may not have a `cmd` probe (it would run a program as root). The watchdog and the verify
  line do that job.

**Run as root under real storms:** macOS 27.3 VM, 4 cores, 6 GB, 2026-12-25, 4 minutes each of the stress scripts `cpu`, `swarm`,
`forkbomb`, `memory` and `ssd-writes`. Every 5-minute row closed. The ledger was never killed or started again.

| The worst of six rows | Value |
|---|---|
| `load1_max` | 38.4 |
| `pressure_max` | 4 (critical) |
| `lag_ms_max` | 43 ms |
| `seen.unread` | 51 (in the swarm and fork storms); 18, 1, 1, 0 and 0 in the others |
| `cost.self_us` | 488,012 in 300 s: 0.16 % of one core |

**Not run:** `thermal`, `choke`, `threadbomb`, `memory-critical`, `zonemap`, `disk-fill`, `fd` and `logspam`, and no storm on a
physical Mac but `cpu` (a test Mac, 2026-12-19; that round was stopped after it).

## Cost

The target is under 0.2 % of one core. Measured on the dev Mac (10 cores, about 1,700 processes, about 240 coalitions, load
average 9 to 12) as a normal user, 2026-12-18:

| What | Cost |
|---|---|
| One sweep (about 240 coalitions) | about 6.4 ms of CPU. Wall time 4 to 35 ms, more under load. |
| One process pass (rusage of each readable pid, the table, a coalition lookup per process), less its own sweep | about 12 ms of CPU. Wall time 9 to 45 ms. |
| `sample --secs 60` (13 sweeps, 2 passes) | 101 to 161 ms of CPU: 0.17 to 0.27 % of one core |
| `sample --secs 60 --sweep-ms 55000` (2 sweeps, 2 passes) | 24 ms: 0.04 % |
| The daemon, two 5-minute rows | `self_us` 570,217 and 749,133: 0.19 % and 0.25 % of one core |

So the 5 s sweep is about three quarters of the cost, and the daemon sits at the target on a quiet Mac and above it under
load. `--sweep-ms 10000` would roughly halve it, and a coalition that lives under 10 s would then be missed (it lands in
`kern`). The cadence in the plan is 5 s, so 5 s is the default. Each row carries `cost.self_us`, `sweep_us_max` and
`pass_us_max`, so the cost of any Mac is in its own file. As root the pass reads every process's rusage, not only the
user's own, so it costs more: that run is part of the packaging lane.

A row is about 2.2 KB, so `cpu.jsonl` grows about 630 KB a day and the 16 MiB limit is reached after about 26 days.

**A start on a full rows file (S10),** a release build, 6,370 rows (16 MiB) spread over 26 days
(`cargo test --release -p bold-cpu --lib start_cost -- --ignored --nocapture`): the first rollup of every missing day
costs 93 to 115 ms of CPU (three runs: 115, 93, 98). A start after it, when the daily file is complete, costs 72 to 75 ms,
under the 100 ms line, so the start reads the whole file and is not bounded. The first rollup happens once, on the first
start after the daemon is installed over a full file. The same read, `roll_complete_days`, also runs at every row close:
about 72 ms every 5 minutes, about 0.024 % of one core and about 12 % of the daemon's own cost. A read of only the tail
of the file, or a once-a-day guard, would remove it. The once-a-day guard is built (2026-12-19): the read now runs once a day.

**The memory of that read** (2026-12-24, a release build, `cpu.1.jsonl` and `cpu.jsonl` full, 12,740 rows): the peak footprint
was 60 MB at each start and each day, beside a `rssCapMb` of 64. It kept every row. Now it keeps only the rows of the days it
writes: a start has a peak of 6 MB. Only a start with no `cpu-daily.jsonl` still needs all of them, once.

### Cost of the resource ledger (2026-12-19)

The budget was that the daemon's own CPU per row (`cost.self_us`) rises at most 25 %. Method: a build of the tree before the
resource ledger and a build of the new tree ran at the same time as a normal user on the dev Mac (`--rows 2`), so both saw
the same load. The new one had a host disk total fed from the system's own disk counters every 20 s.

| Row | Before | After | Change |
|---|---|---|---|
| 1 | `self_us` 441,787 | 437,278 | -1.0 % |
| 2 | 387,419 | 393,585 | +1.6 % |

The 1-minute load was about 10 to 14 at the start and 45 at the end (`load1_max` 16.7 and 59.0 in the two rows, the same for both
builds). The difference is inside the noise between two runs. An earlier solo run of the old build gave 383,348 and 417,672 at
load 15 to 41, so the run-to-run spread is about 10 %. The sweep has no new kernel read. The pass reads V6 instead of V2 for
the same pids, and as a normal user reads no jetsam snapshot. As root the pass also reads
the jetsam snapshot and every process: 250,641 to 488,012 us a row ("Storms").

Row sizes (one 5-minute row, 10 windows, as a normal user): `cpu.jsonl` 2.2 KB, `io.jsonl` about 1.6 KB, `lw.jsonl` 1.2 KB,
`en.jsonl` 1.4 KB, `mem.jsonl` 1.1 KB, `churn.jsonl` 0.5 KB. As root `mem.jsonl` also holds 16 named processes, which is not measured. Together about 8 KB a row, about 2.3 MB a day; each file
rotates at 16 MiB. The measured two-row files were 4,439, 3,232, 2,483, 2,799, 2,288 and 1,087 bytes for the rows files in the
order cpu, io, lw, en, mem and churn, for two rows each.

The first live `io` run with a host total closed to the byte in both rows (gap 0 of 4.6 GB and 3.5 GB). The second row's
`kern` was negative (-31.9 MB): the host total was 20 s to 60 s older than the window, so some bytes the processes wrote
were not yet in `dev`, and the engine held 67.6 MB for the next row. `w_held_in` shows it. Reads do not close (no per-process
side): the coalitions held 111 % of the disks' reads in the second row (14.4 GB against 12.9 GB), the same skew.

### Cost of the power hogs (2026-12-21)

Method: a build of the tree before the hog rule and a build with it ran at the same time as a normal user (`--rows 2`).

| Row | Before | After | Change |
|---|---|---|---|
| 1 | `self_us` 370,521 | 378,545 | +2.2 % |
| 2 | 418,151 | 437,380 | +4.6 % |

The 1-minute load was high (`load1_max` 263 and 241 on 10 cores). One run of two rows: the difference is inside the
run-to-run spread of about 10 % measured above. The read of the usuals on two full rows files (`en.jsonl` and
`en.1.jsonl`, 16 MiB each, 14,200 rows) took 143 to 157 ms of CPU (three runs, release build, with no past episodes in the list,
`cargo test --release -p bold-cpu --lib usual_cost -- --ignored --nocapture`). It runs at start, once a day, and every hour while the ledger is under 288 rows or a hog with no usual is open. Not
measured: the root cost.

## Limits and not verified

- **Root reads every uid's processes.** In the VM's quiet rows `unread` was 0 or 1. As a normal user it is large (hundreds of
  processes), and their CPU lands in their coalition's `ex`, so the closure still holds.
- **The layouts are pinned to one source and one Mac.** `proc_info.h` and `coalition.h` from xnu-12377.121.6 (the newest
  published source), and a C probe on a Mac running xnu-13432. On that Mac the kernel wrote 50 slots of
  `coalition_resource_usage`, not the 45 of the published source; the slots `bold-cpu` reads are unchanged. If a kernel
  writes fewer than 31 slots, or an `eqos_len` outside 1 to 7, the row falls back to the ledger clock and says so.
- **`proc_listcoalitions` does not fail on a short buffer.** It cuts the list and returns the cut length. So a full
  buffer is read as too small and the buffer grows, up to 16 MiB. An empty buffer is refused.
- **A coalition that is born and reaped between two sweeps (under 5 s) is not seen.** Its CPU is in no coalition's
  change, so it shows in `kern`.
- **A process born between the pid list and the table is `unread` for that pass.** Its CPU is booked as `ex` one window
  late.
- **The host counters are `u32` of 1/100 s, summed over all CPUs.** `busy` uses wrapping differences. The idle counter of a
  10-CPU Mac that is idle wraps after 49.7 days. `bold-cpu` does not use it. A busy state wraps after 497 CPU-days and
  `since-boot` then reads low.
- **The host ticks can be up to one second old.** For a caller that is not an Apple platform binary, `host_statistics`
  answers from a cache once more than 2 to 10 calls (all such callers together) have been made in the same second
  (`rate_limit_host_statistics`, xnu `osfmk/kern/host.c`). On the dev Mac a call every 50 ms was stale in a quarter of
  the reads and a call every 400 ms in none. The ledger reads twice every 5 s, so another program that polls the host
  (a menu-bar monitor) is what uses the quota. The effect is at most a second of busy time at the start and at the end
  of a window; it shows in `kern` and the carry, and it cancels across windows (one window's end read is the next window's start read). The row identity still holds exactly.
  The coalition counters and rusage are not cached.
- **Interrupt time is charged to the interrupted thread** (xnu-12377), so a driver's work shows under the process that was
  running.
- **The classes are tuned by guess, not by replay.** The thresholds are the plan's.
- Not built: a dashboard card, and a path constant for the folder in `bold-proto` (`boldos cpu` builds it from
  `paths::ROOT_DATA`). Not planned: `acct(2)`, libsysmon, Endpoint Security, kdebug (`docs/plans/2026-12-18-cpu-ledger.md`).
