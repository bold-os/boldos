# Room and slots: admission before a heavy job

The lifeboat (`docs/parts/lifeboat.md`) acts after an overload: it demotes, then kills. `boldos room` and
`boldos slot` act before one. They decide when a heavy job (a build, a test run, a model load) may start. They never
stop or slow a running job. The lifeboat stays the safety net.

## `boldos room`: one verdict

`room` answers one question: does this Mac have room for a heavy job now? It gives one verdict, the reasons and the
readings. The verdict is in the output (`data.verdict` with `--json`). The exit code says only "start" or "not now".

| Verdict | Exit | What it means |
|---|---|---|
| `OK` | 0 | Start the work. |
| `WAIT` | 5 | The Mac is busy. Wait, or queue the work with `boldos slot run`. |
| `STOP` | 5 | Overloaded, or the disk is below its STOP line. Do not start. Fix that first. |
| `UNKNOWN` | 5 | A reading failed. Treat it like `STOP`. |
| `LOW-DISK` | 0 | Start, but free disk space soon (`boldos disk`). Waiting does not free disk. |

The owner of these names and codes is `crates/bold-proto/src/room.rs`. The codes come from the contract's exit table
(`boldos schema exit-codes`): 0 is `ok`, 5 is `state_conflict` ("not now"). **A caller starts on 0 only**, so
`boldos room && make` works. Every other code means "do not start". Exit 6 (helper unreachable) acts like `UNKNOWN`.
Before 2026-12-16 the verdicts had their own codes, 10 to 13. A script that branches on them must read
`data.verdict` instead.

### How the verdict is made

helperd reads the same sources as the lifeboat, through `bold-sys`. There is no second sensor stack. The rule is
`judge()` in `crates/bold-helperd/src/admit.rs`. It reads three groups:

- **Memory** is the main limit. The verdict uses the kernel's pressure level, the percent of memory available and
  the compressed memory against RAM. The two percent lines are the lifeboat's own thresholds: `STOP` where the
  lifeboat would act, `WAIT` below the line where it stands down. They come from the lifeboat's rules file when it
  reads, else from `Thresholds::default()` (`crates/bold-lifeboat-contract/src/rules.rs`). `data.memory` shows the
  lines in force and which source gave them.
  Swap that cannot grow is also `STOP`: swap is in use and one more swap file does not fit (no room on its volume,
  at the file limit, or less than 1 GB free there). The rule is the lifeboat's own, shared in one function
  (`stuck()` in `crates/bold-lifeboat-contract/src/swap.rs`). `data.memory` shows `swap_used_bytes` and
  `swap_can_grow`. When swap cannot be read, this test is skipped: the verdict is not `UNKNOWN` for it. `room` does
  not see the lifeboat's compressor sensors, which can also mark swap as unable to grow.
- **Load** is secondary: the 1-minute load against the number of cores.
- **Disk**: free space on the data volume (the volume of the state root) against two lines, LOW-DISK and STOP.

How the groups combine:

- A `STOP` in any group is `STOP`.
- Else a failed reading is `UNKNOWN`. So `UNKNOWN` wins over `WAIT` and `LOW-DISK`, and never hides a `STOP`.
- Else a `WAIT` in any group is `WAIT`.
- Else free disk below the LOW-DISK line is `LOW-DISK`.

`room` reads compressed memory and the page count, not the pressure level alone. The pressure level can say "normal"
while compressed memory already fills a large part of RAM.

`data.memory.headroom_bytes` says about how much a new job may take before memory says `WAIT`. It is an estimate,
not a reservation.

### The disk lines

The two lines are owner preferences: `room.low-disk-gb` and `room.stop-disk-gb`. With `auto`, each line is a percent
of the data volume with a cap (`disk_lines()` in `admit.rs`; `boldos prefs` prints the rule). A GB here is 10^9 bytes, as in Finder and `boldos disk` (`room::GB`). So a Mac with 16 GB of RAM (16 x 2^30 bytes) shows 17.2 GB.
The LOW-DISK line is never below the STOP line. A lower line admits more, so a move down is asked
(`docs/parts/needs.md`, "When a change is asked").

## `boldos slot run -- CMD...`: the queue

`boldos slot run [--mem GB] [--timeout 6h] -- CMD...` waits for a heavy-job slot, then runs `CMD` in it. It runs as the
caller. It never needs root and never changes anything through helperd: it only asks `room`.

- **Floor.** Slots 1 to the floor always open, whatever `room` says. One exception: the disk is below its STOP line.
  A build on a full disk fails halfway, so then not even the floor opens.
- **Ceiling.** At most this many slots are held at once.
- **Between.** A slot above the floor opens only when `room` says `OK` or `LOW-DISK`, and the memory of recent starts
  plus this job fits in `room`'s headroom. One start above the floor happens at a time.
- **Recent starts.** A new job needs minutes to show in the readings. So each start is written to the `starts` file
  with its size: `--mem <GB>`, or a default size when it declares none. A start counts against the headroom for some
  minutes. Both numbers are constants in `crates/boldos-cli/src/admit.rs`.
- **No room reading.** When `room` cannot be read (helper down, a bad answer), only the floor opens, and the floor
  is 1.
- **Order.** Waiters look again every few seconds. They are not served in the order they came.
- **Timeout.** After `--timeout` (default 6 hours) nothing ran: exit 75. It never hangs.
- **Exit code.** `slot` becomes the command (`exec`), so the command's own exit code is the exit code. A command
  that cannot start is 127 (not found) or 126. A wrong option is 64. A missing slot directory is 70.
- **Nested.** The command gets `BOLD_SLOT=<slot>:<fd>`. A `boldos slot` inside a held slot runs at once in the same
  slot. It checks that the descriptor really is that slot's file, so a stale variable alone does not count.
- **Messages.** While it waits, it says so on stderr, once and then every 5 minutes: "This is normal: do not retry
  or bypass it."
- **Job caps.** The command gets a cap for each common tool, so the jobs in the slots share the cores. N is
  max(2, cores / ceiling); the cores come from `room` (`hw.logicalcpu`). A variable the caller has set is never
  changed: the owner's choice wins.
  - `CARGO_BUILD_JOBS=N`
  - `NEXTEST_TEST_THREADS=N`
  - `GOMAXPROCS=N`
  - `MAKEFLAGS=-jN`, only when the caller has no `MAKEFLAGS` at all.
  A tool that reads none of these (for example `xcodebuild`) is not capped.

The floor and the ceiling are owner preferences: `slot.floor` and `slot.ceiling`. With `auto`, both come from the
Mac's RAM (`slots()` in `crates/bold-helperd/src/admit.rs`; `boldos prefs` prints the rule). The floor is never above
the ceiling. A higher number admits more, so a move up is asked. One more slot cuts waiting more than a lower line:
raise the ceiling before you lower a line.

### How a slot works

A slot is a kernel lock (`flock(2)`) on one file. The command and its children inherit the locked descriptor. So the
kernel frees the slot when the last of them exits, also after a crash or `kill -9`. A child that outlives the command
(a server that it started) keeps the slot until it exits.

After it takes the lock, `slot` writes who holds it into the slot file: the pid, the uid, the command name, the start
time and the declared size. The command name is the last part of `argv[0]`, never a path or an argument.

`boldos slot [--json]` lists each slot: free or busy, and for a busy one the pid, the command name and since
when. It reads the lock state, not the file alone. A holder that died leaves its text, but its slot shows free.

## For agents

Wrap every heavy command in `boldos slot run --`: builds, test runs, simulator boots, model loads. For example
`boldos slot run --mem 8 -- cargo test --workspace`. Light work (reading, planning, editing text) never needs a slot. On
exit 75, nothing ran: try again later, and do not bypass the queue.

## Files and state

The slot directory is `SLOT_DIR` in `crates/bold-proto/src/room.rs`, under helperd's runtime directory. It holds one
file for each possible slot and the `starts` file. helperd makes them at each start.

- The directory is root-owned, group `_boldctl`, not group-writable. Each file is group-writable. `_boldctl` is the
  group that may connect to helperd.
- The directory is mode 0751: others may pass through it but not list it. That lets `_boldsvc` reach the two VM
  slot files, `vm-1` and `vm-2`, which it owns (`docs/parts/vm.md`).
- A member can open and lock a slot. A member cannot add, remove or replace a file. So no member can swap a slot for
  a link. helperd also refuses a link or a file with more than one name.
- One shared place, not one folder for each user: agents can run under more than one uid, and the limit must hold
  across all of them.
- A lock never survives a reboot, so the runtime directory is the right place. helperd never truncates an existing
  file, so a job keeps its slot across a helperd restart.
- `BOLD_TEST_SLOT_DIR` names another directory (tests). Test mode reads fake readings from `<state>/test-room.json`.

## Limits and not verified

- Not run on a real BoldOS install. The unit and CLI tests pass on a development Mac.
- Not verified: helperd as root, the `_boldctl` slot directory, and a real `room` answer under load.
- Not verified that macOS empties the runtime directory at boot. It does not matter for the locks.
- The limit is cooperative. A process that does not use `boldos slot` is not queued, and a group member can hold
  every slot. The lifeboat covers both.
- An agent under its own uid needs that uid in `_boldctl` to call `room` or take a slot. Nothing adds one.
- Not built: a dashboard view of `room` and the slots, and a JSON Schema for `room`'s `data`.
- The record of what slowed the Mac is not here. It is the lifeboat's overload log (`docs/parts/lifeboat.md`).

## Where the code is

- `crates/bold-proto/src/room.rs`: the verdicts, their codes, the slot directory.
- `crates/bold-helperd/src/admit.rs`: the readings, `judge()`, the `auto` rules, `prepare_slots()`.
- `crates/boldos-cli/src/admit.rs`: `boldos room` and `boldos slot`.
- `crates/bold-helper-core/src/prefs.rs`: the four preferences.
