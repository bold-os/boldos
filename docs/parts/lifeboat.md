# The lifeboat

The lifeboat (`bold-lifeboat`) is the last-resort memory and disk killer. It is a small root daemon with its own
LaunchDaemon, `co.boldos.lifeboat`. It is the only BoldOS process that kills a process it does not own. It exists
for memory that is not in a supervisor row, and for a supervisor that is stuck. It ships in dry run: it logs what
it would kill, and a person must arm it.

## What the kernel does, and why that is not enough

macOS has no general out-of-memory killer for ordinary processes. Under memory pressure the kernel kills only idle
daemons that allow it. At swap exhaustion it kills one process that holds more than half of the compressed pages.
If there is none, it acts on the largest process that carries a process-control mark. If there is none, it only
logs. A headless Mac with a runaway then stalls or panics.

The supervisor keeps one marked process on purpose (the pcontrol ballast, `docs/parts/guard.md`). That buys time.
The lifeboat is the part that finds and stops the real holder. The kernel facts and their sources are in
`docs/history/macos-memory-kill-paths.md` and `docs/history/survival-scenarios.md`.

## How it works

### The shape

- One process, one decision thread, one writer thread, one maintenance thread. It has no socket. The decision
  thread starts no child process. The maintenance thread starts only the compiled-in evidence tools (`footprint`,
  `vmmap`, `heap`), each bounded in time (see "Maintenance restarts").
- Its only inputs are files that root owns, plus one optional policy file that one named user owns.
- It allocates every buffer at start. A poll allocates nothing, except when a rules or policy file changed. (The
  maintenance thread allocates on its own: its process table once, and some text and files around a restart.)
- The decision thread writes no file. It copies each log line into a fixed ring, and the writer thread writes it.
  A stalled disk cannot hold a kill.
- At start it locks its stack in RAM. A lock that fails is logged and is not fatal.
- The crate forbids `unsafe`. The kill path denies `unwrap`, `expect`, `panic`, indexing and unchecked arithmetic.
  The few system calls it needs are in `crates/bold-sys`.

### What it watches

The lifeboat polls on the monotonic clock: every `poll_ms` at rest, every `watch_poll_ms` while a level is not
normal or the runaway gate is open. Each poll reads:

- **Memory.** `kern.memorystatus_level` (percent available), the page counts, and the kernel pressure level
  (`kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical).
- **Swap.** Swap used, whether one more swap file fits, swap-ins and the kernel's thrash counter.
- **Disk.** Free space on the data volume and on the VM volume (the volume that holds swap).
- **Processes.** For each process in scope: footprint, growth, CPU, disk reads and writes, parent and group. For every
  process of any uid, while the runaway gate is open: its footprint, every 6 s ("The grower" below).
- **Kernel tables.** Processes, threads, open files, vnodes, compressor segments and pages, wired memory, mbufs
  and the zone map.
- **Heat and load.** The thermal pressure level and the 1-minute load.

"Available" is two values, because no single reading is a good gauge:

- The **emergency value** drives the levels. It is the level alone. At kernel pressure 2 or more it is the lower
  of the level and the page-count percent.
- The **gate value** drives only the runaway gate. It is the level, and the page-count percent with it only when
  the page count is very low (the two constants are beside `gate_pct` in `decide.rs`).

A memory reading that is missing never moves a decision toward a kill.

### The levels

The lifeboat keeps one memory level: normal, act or critical.

- **Act:** the emergency value is at or below the act line for several samples in a row, or thrash holds for
  several polls inside the runaway gate.
- **Critical:** the emergency value is at or below the critical line, or the kernel level is 4, or swap is in use
  and cannot grow while memory also says so. A full disk alone is never critical.
- **Normal again:** the emergency value is at or above the clear line and the kernel level is normal.

Every line and count is a field of `Thresholds` in `crates/bold-lifeboat-contract/src/rules.rs`.
`Thresholds::default()` holds the shipped numbers. The rules file can replace each one.

### The tiers of action

The lifeboat has three ways to act, from the mildest to the last resort.

**1. Demote (CPU and disk I/O only).** A demotion moves a process to the background band: lowest CPU priority,
efficiency cores, throttled disk I/O. A lift undoes it. Demotion frees no memory, so the memory rules never use it.
The demotion rules need a loaded policy file and act only on that file's uid. A box without one gets no demotion.

- **CPU ladder (`cpu_spin`).** A process that spins on one core with no real I/O is demoted. Later, only a member
  of a policy tier that allows a kill is killed. In `mode: uid` an unclassified spinner is also killed, much later,
  and only on a loaded host.
- **Swarm (`cpu_swarm`).** When the whole host is overloaded, the busiest process-tree unit is demoted. A swarm is
  never killed.
- **I/O hog (`io_hog`).** A process with a high sustained disk rate is demoted. Its kill is off by default.
- **Disk fill (`disk_fill`).** Below a free-space line, a heavy writer is demoted. Below a lower line the biggest
  writer is killed, but only with `disk_rule: true`.

A demotion rule lets go after 2 calm windows. A kill from the CPU ladder or the I/O rule always comes in a later
window than the demotion, and only when the demotion really took effect. Heavy thermal pressure shortens the CPU
ladder. The lifeboat records each demotion in a ledger before it makes the call, so a restart can lift it.

**2. Scoped kill (the normal tier).** These rules choose only among the uids that the rules file names. The mode
key is `mode`. See "How it picks a victim".

**3. Last resort (any uid, root included).** This tier acts when swap is about to run out: the kernel level is 2 or
more, swap is in use, and either swap has no room left, or the VM volume fills within about 2 minutes at the
present growth. It has its own mode key, `last_resort`.

- **Victim:** the one process with the largest own footprint, of any uid, that holds at least max(1 GB, 10 % of
  RAM). The constants are `LR_MIN_BYTES` and `LR_MIN_PCT_RAM` in `decide.rs`.
- **Role uids first:** while the BoldOS role accounts together hold that floor or more, the victim is the largest
  of their processes, whatever its size.
- **The grower:** the one exception to "role uids first". The role uids hold the floor but do not grow,
  and a process of another uid over the floor grows fast. Then the grower goes first, not a healthy, idle
  service. See "The grower" below.
- **Group victim:** when no single process reaches the floor, the largest process group whose members together
  reach it. One protected member rules out the whole group.
- **The kill:** SIGKILL at once. No SIGSTOP and no SIGTERM grace, because there is no time. Never a descendant.
- **Pace:** 10 s between kills when the last kill helped. 2 s when the trigger still holds and no poll showed
  relief. At most 6 memory kills in any 60 s. A process chosen in the last 10 s is not chosen again. A process whose
  SIGKILL failed is passed over for 60 s, so the next one gets its turn. A try that a check refused before any signal
  is a `skip` line and counts for none of these.

**The grower.** `decide::last_resort_grower` is the rule. `growth.rs` holds the readings and the numbers.

- **The readings.** While the runaway gate is open, the lifeboat reads the footprint of every process every 6 s, with
  the call it already used. With the gate closed it reads none. The last 4 steps stay with the process (pid and start
  time), and the total of a process group stays with its leader. A reused pid starts with none. A reading older than
  30 s is not compared with: the row starts again.
- **Growing fast:** 1536 MB per minute or more in 3 of the last 4 steps, and over all of them together. So a jump
  shorter than 6 s never counts. A process that stopped is out after two flat steps (12 s).
- **The role uids do not grow:** the sum of their processes rose by less than 32 MB in each of the last 3 steps, and
  since the last reading. Many small processes that grow together are one sum. A process with no reading yet counts with
  its whole footprint. So no grower is known in the first 18 s of readings.
- **The wait.** When the trigger is only the forecast ("disk full within 120 s"), a role process does not go before the
  fourth reading. The wait ends at the first poll after 20 s. A `skip` line says so. The next wait can begin 5 minutes later. There is no wait with
  60 s or less to a full disk, under 2 GB free, when a reading shows that the role uids grow, or for a process that is
  not of a role uid. The readings are counted from the time the gate opened. So a runaway that starts minutes later, with
  the gate still open, gets no wait, and the idle service can still go first.
- **Who:** the largest single grower over the floor. If there is none, the largest process group over the floor whose
  total grows fast. A build whose compilers come and go has a flat total, so it is not a grower. A guest VM is never
  one: it grows while it boots. An idle app is never one.
- **At the next kill** the same readings hold, because a kill changes none. The next grower goes, and then the usual
  order. Growth of the role uids counts for 18 s, so the order does not turn at each kill.
- **The line** says `before the role uids` with the numbers.
- **The cost.** The supervisor starts a killed role row again, but the owner's unsaved work in a grower is gone. And an app
  of the owner that loads a big model for more than 6 s looks the same as a runaway. The tier acts only when swap is about
  to run out, and a grower that stays takes the memory of each service that goes before it.

**Kernel tables.** The same tier, under the same `last_resort` mode, also acts when a kernel table is nearly full.
Each key logs one `resource` line when it crosses its line and one when it goes back under it.

- Process table: SIGKILL the largest process group by process count (a fork bomb).
- Threads, open files: SIGKILL the top holder.
- Zone map: SIGKILL the top holder of VM map entries, only when that zone is the largest.
- The other keys are log only. A nearly full compressor also counts as "swap has no room".

Each key has its own 10 s gap. The lines are constants at the top of `crates/bold-lifeboat/src/sensors.rs`.

**The swap reserve.** A 500 MiB file of zeros beside the rules. The lifeboat deletes it when free space falls
below 2048 MB, in dry run too, so swap can grow one more file. helperd makes it again when free space is above
4096 MB. `crates/bold-lifeboat-contract/src/reserve.rs` owns both numbers. It is a margin of seconds, not a fix.

## How it picks a victim

The normal tier makes at most one decision per poll, then waits 5 s. The order (`Engine::evaluate` in
`decide.rs`):

1. **The owner's policy targets.** At act: every tier with `"level": "act"`, with no growth needed. At critical:
   every tier. The lowest rank first, then the largest tree.
2. **Disposable.** A process that matches the rules' `disposable` list and holds at least `disposable_min_mb`.
   At act it also needs a runaway or held thrash. At critical it needs nothing more.
3. **The runaway.** A tree that holds a set share of RAM and grew fast in several windows in a row, while the
   runaway gate is open. One jump (a model load) never counts. Swap size alone never opens the gate.
4. **The grower.** At critical or held thrash: the largest tree over `grower_min_mb` that still grows.
5. **The disk floor** (only with `disk_rule: true`). Free space is under the floor and still falls, the
   supervisor's ballast is spent, and a process wrote steadily on 2 polls. The victim is the top writer.
6. **Whole-machine CPU** (`cpu_runaway`, off by default).
7. **The demotion rules' kills:** disk fill, then I/O hog, then the CPU ladder.

The victim is the smallest tree that explains the growth: a tree with a qualifying descendant gives way to it.

A normal-tier memory kill is a sequence, not one signal:

1. SIGSTOP (growth stops), SIGTERM, then SIGCONT (a stopped process cannot act on SIGTERM).
2. A deadline 5 s later. It is not a sleep: the decision loop keeps running.
3. SIGKILL to every member that is still there.

A kill from the CPU ladder, the I/O rule or disk fill is one SIGKILL to the process alone.

**A victim that does not die.** A victim of this sequence that is still there 250 ms after its SIGKILL, and any single
process whose SIGKILL failed, is passed over for 60 s by both tiers. The next candidate gets its turn. A parent of that
victim does not take its place in the runaway and grower rules.

Before every signal to every pid, the lifeboat reads the start time and the uid again. It signals only when both
match the plan. A reused pid is never signalled. SIGCONT goes to everything that the SIGSTOP reached: to the whole group
when the group got it, and to a process whose uid changed since. So nothing stays stopped. Before SIGKILL it also reads the executable path again, and
spares a pid that now runs a protected binary. A process group gets a group signal only when every live member
is in the kill set.

## What it never touches

**Scope.** The normal tier and the demotions act only on the uids in the rules file's `uids` (1 to 16, never 0).

**The compiled-in list** (`crates/bold-lifeboat/src/protect.rs`). No rules file can remove an entry:

- pid 0 and 1, uid 0, the lifeboat itself, and a process whose executable path cannot be read.
- The OS paths: `/System/`, `/bin/`, `/sbin/`, `/usr/bin/`, `/usr/sbin/`, `/usr/libexec/`. So a shell is a wall. One
  door: the guest rule may demote the exact guest VM path (see "Guests"). It never kills there.
- The BoldOS control plane: everything under `/Library/BoldOS/` except `components/`. Installed components are
  workloads and can be chosen. The rows of the root supervisor tree (`docs/parts/supervisor.md`) are control plane and
  uid 0, so both rules protect them. The root tree gives the lifeboat no new target.

**Role uids get no OS-path exemption.** `roles.json`, beside the rules file, names the BoldOS role accounts.
`postinstall` writes the `_boldsvc` uid there. A role account runs third-party code and can start
`/usr/bin/perl` with its own script. `_boldweb` is not in the file, and it need not be: it runs only the dashboard,
which is under the control plane, and the lifeboat drops a role uid that is not in the rules' `uids` (the default
`uids` is `_boldsvc` alone). For a role uid only the control plane and the protect lists protect. The
file is checked like the rules. A bad or missing `roles.json` means "no role uids"; it never refuses the rules.

**Apps that run as their own user.** `pool-uids.json`, beside the rules file, lists the pool users that run rows in the
apps tree (`{"v":1,"uids":[902]}`). helperd writes it at each rebuild of that tree's registry, before the reload; no
file means no app has moved. The lifeboat adds these uids to its scope and to the role uids, because the same rows ran
as `_boldsvc`, which is both, before their app moved. It does so only while the rules' `uids` hold a role uid: an owner
who took `_boldsvc` out of the scope took the apps out, whichever user they run as. Only the uids listed count, never
the whole block, and one outside 900-999 makes the file ignored. The rules file did not change, so an install keeps its
own, and an older lifeboat ignores the new file.

**The protect lists.** The rules' `protect` list and the policy file's `protect` list add to the compiled-in list.
`disposable` never outranks it.

**Walls.** Every tree walk stops at a protected process. Its footprint is not summed into its parents, and a kill
never reaches through it to its children.

**The last-resort tier has its own, narrower list** (`protect::last_resort`). It does not protect uid 0 or the OS
paths, because it exists for root holders. It never chooses:

- pid 0 and 1, the lifeboat, a process with no readable path, and the control plane;
- by name, in a root-owned system place only: launchd, the window server, the login window, sshd, the daemons
  whose crash panics the Mac;
- any process, of any uid, that the rules' `protect` list matches.

The policy file's `protect` list does not apply to this tier. One uid must not steer a root kill onto other uids.

**A second door through the OS-path wall: maintenance restarts.** A maintenance target (see "Maintenance
restarts") may be a daemon under `/System/`. The door is an exact path only, a restart only (launchd starts it again),
and never a process that `protect::last_resort` or the rules' `protect` list names.

**A name protects only in a system place.** A program named `sshd` under a user-writable folder is not protected.

**Matching.** Exact path, path prefix or basename. No regex. The lifeboat never reads a process's arguments or
environment.

## Dry run and armed

There are two modes, one for each tier.

- `mode` (the normal tier and the demotions): `dry-run` or `armed`. The pkg installs `dry-run`.
- `last_resort`: `off`, `dry-run` or `armed`. A good rules file without the key means `armed`. That is what ships.

So a fresh install can already kill at swap exhaustion, and at a full kernel table, while the normal tier only
logs. Write `"last_resort": "dry-run"` for a box that must not kill at all.

The `personal` preset (the owner's own Mac, `docs/parts/profiles.md`) ships `"last_resort": "dry-run"` and
`"maintenance": null`: the pkg writes them when the install seeded `personal`, and setup with `personal` adds them to a
rules file that lacks them. A value already in the file is kept, so only the owner arms the last resort there.

In dry run the lifeboat logs `would-kill` and `would-demote` lines with the full reason, and sends no signal. A
switch to dry run lifts every demotion in the poll that reads the new rules. A switch to armed drops what dry run
only simulated: a kill needs a real demotion first. A kill that still waits for its SIGKILL ends at the poll that
reads the switch to dry run, with a `skip` line.

`boldos lifeboat arm` and `boldos lifeboat disarm` change the mode through helperd:

- **Arm** needs a person's approval. The file must pass the lifeboat's own parser. Only `mode` changes. The result
  is parsed again before it is written. Arm never changes `last_resort`.
- **Disarm** needs no person: it is the safe direction. It sets `mode` to `dry-run`, and an armed `last_resort` to
  `dry-run`. It always lands: a missing, unsafe or unparsable file is replaced by default dry-run rules.

Maintenance restarts have a third mode, per target. The effective mode is the strictest of the target's `mode`,
`mode` and `last_resort`: armed only when all three are armed, and off when `last_resort` is `off`. `disarm` or a
refused file always stops one, also in the middle of a capture. `arm` alone never arms the shipped default target,
which is dry run. A target that a root edit set to `armed` is armed by `arm` when `last_resort` is armed or left
out (its default is armed): read the targets before arming.

The lifeboat reads the new file at its next poll. No verb arms the last-resort tier: the default does, or a root
edit of the rules file. The owner sees both modes in `boldos status`, in the `guard/lifeboat` line of
`boldos verify`, and on the dashboard.

## The rules file

`/Library/Application Support/BoldOS/lifeboat/rules.json` is the lifeboat's main input. The pkg's `postinstall`
writes the default: version 1, `mode` `dry-run`, and `uids` with the `_boldsvc` uid. It keeps a file that exists,
because that file may be armed. It writes `roles.json` on every install.

Only `v`, `mode` and `uids` are required. The optional keys are the thresholds, the `protect` and `disposable`
lists, `last_resort`, `disk_rule`, the four demotion rules, `cpu_runaway`, `hints` (the policy file), `guest`,
`host` (the host hint file), `maintenance` (see "Maintenance restarts"), `ballast`, `old_reaper_state` and `test`. The parser in `crates/bold-lifeboat-contract/src/rules.rs` is the schema, with
every default and limit. The standalone contract, with a minimal file, is in `docs/parts/profiles.md`.

**How the file is read.** The lifeboat opens it without following a link and checks the open descriptor: a regular
file, one link, owned by root, no group or world write, at most 64 KiB. It reads the file again when its inode,
mtime or ctime changes, so a `chmod` that makes a refused file good is seen at the next poll.

**A bad file disarms.** A file that fails a check, does not parse, or holds an unknown key at any level is refused
as a whole. The lifeboat then:

- runs both tiers in dry run;
- keeps the other values of the last good rules (scope, protect lists, thresholds), or nothing in scope when
  there was never a good file;
- writes one `refuse` line and sets `rules_ok: false` with the reason in `status.json`;
- makes the `guard/lifeboat` verify line red.

So a broken file can never leave the lifeboat armed. When the file could not be opened or read (a full file table, a
disk error), the lifeboat tries again at each poll. This also holds for `roles.json`, `pool-uids.json` and the policy
file. Check a file before you install it:
`bold-lifeboat check-rules <file>` prints `ok: ...` or `refused: <why>`, as the daemon would decide.

## The owner's policy file

One user can tell the lifeboat which of that user's own processes are cheap to stop. Root's rules file names the
file and the uid (`hints`). The lifeboat never looks for a policy file by itself.

- The file is checked as strictly as the rules, with that uid as the owner. A refused file is ignored, and the
  last good policy stays.
- Every entry applies only to processes of that uid. The uid can already signal its own processes, so the file
  grants no new power.
- It can name **tiers** (by path, prefix or basename), **pid lines** (pid and start time), **protect** entries,
  and `cpu_ok` and `io_ok` exemptions for the demotion rules.
- A tier's `cpu` class says what the demotion rules may do: `kill`, `demote-only` or `exempt`.
- One exception to the compiled-in list: a pid line with `"unit": "group"` that names a `/bin/` shell which leads
  its process group makes that session a target. No matcher can do this.

`bold-lifeboat check-hints <file>` checks a policy file. The format is in `crates/bold-lifeboat/src/hints.rs`.

## Guests

A macOS guest VM is one process to the host: Virtualization.framework's XPC service. The host cannot see inside it.
Its footprint is the whole guest RAM, and its path is under `/System/`. Design: `docs/plans/2026-12-18-guest-lifeboat.md`,
section 3. Code: `crates/bold-lifeboat/src/guests.rs`. The part in the guest is the design's sections 1 and 2.

**What a guest is.** A process whose executable path is exactly
`/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine`.
The lifeboat reads a path only for a process whose short name starts with `com.apple.Virtua`. A near path (another
service of the framework, a longer path) is not a guest.

**`guests.json`.** helperd writes it in the state folder every 10 s while a VM runs (`docs/parts/vm.md`, "The guest link"), and removes it when no slot is busy. It may carry an optional `shutdown` key that the lifeboat ignores. The lifeboat reads
it with the same file checks as the rules (regular, one link, root-owned, no group or world write) and at most
16 KiB. It reads it only while a guest process exists, and again only when the file changed. The schema is
`crates/bold-lifeboat-contract/src/guests.rs`: a refused key, a wrong type or a bad name refuses the whole file. A
report older than 60 s, or in a file older than 60 s, counts as no information. The holders and their priority do not
age: the lifeboat takes them from the last good file for as long as the holder is alive, so a `critical` guest keeps
its place while helperd is silent. An unusable file writes one `guests` line, and the last good one stays.

**Which slot a guest is.** `guests.json` names each busy slot with the holder's pid and start time. A holder that is
not alive with that start time is ignored. No new system call is used:

- One guest process and one live holder match.
- Otherwise each guest process, oldest first, takes the unused holder that started closest before it.
- A guest process with no holder is an outside VM: no app, priority `normal`, no report.

**What it changes.**

- **The last-resort order.** Among the processes over the floor, a process that grew by 32 MB or more in the window,
  or a guest that grew, goes before a guest whose footprint did not grow over the last 3 windows. A guest whose slot has priority
  `critical` goes after every other candidate. Without two windows of history, a guest counts as not grown. A guest is
  still chosen when it is the only candidate. A group with a critical guest is chosen only when no other group
  qualifies. A guest's `would-kill` and `kill` lines carry `"guest":{"slot":..,"app":..}` (`null` for an outside VM).
- **Whole-guest demotion.** The guest rule follows the swarm rule's host trigger (`cpu_swarm`: the load per core and
  the host busy share, for `after_s`). When it holds, the lifeboat demotes the guest process with `set_background`
  if the guest's report says `still_hot`, or the guest has no fresh report, or it is the busiest unit at the swarm
  line. A guest under a quarter of that line is left alone. A fresh report that says calm keeps the guest out, unless
  it is the busiest unit. A process of a uid out of scope counts here alone, not with its running children: a root
  build with many small workers is not one busy unit. The demotion lifts after 2 calm windows: the host's, or the
  guest's own. It uses the demotion ledger (kind `guest-overload`), so a restart lifts it.
- **The wall.** The OS-path wall has one door, for this one rule: `guests::demotable` allows the exact guest path for
  a demotion. It never allows a kill in the normal tier, uid 0, or a process that the rules' `protect` list names.
  The rule acts only in armed mode. In dry run it logs `would-demote`.

A report never moves a host action onto another process or another guest. It can only delay or soften what the host
does to its own guest. No report is no information, never "do not act".

## Maintenance restarts

Some macOS daemons leak memory without bound. `fseventsd` is the known one: Apple says "there are definitely bugs
here" (https://developer.apple.com/forums/thread/849819), and on the owner's Mac it grew to 16 GB, about 171 MB an
hour. No setting prevents it. A restart does: launchd starts the daemon again, and the new one used 9 MB. So the
lifeboat restarts such a daemon when its footprint stays over a line. This is maintenance, not an emergency.

**The target.** The root-owned rules name each one under `maintenance.targets`: an `id`, the exact executable
`path`, the `uid`, and launchd as its parent. Only one instance may match; two or more, or one whose path cannot be
read, means no action. Two targets may not name the same path and uid. The policy
file can neither add a target nor protect one, because a target is usually a root daemon. A rules file without the
key gets one target, `fseventsd`, in dry run. `"maintenance": null` means no targets.

**Going back to an older release.** A lifeboat from before maintenance restarts refuses a rules file that has the
`maintenance` key, even `null`, as an unknown key. It then runs both tiers in dry run. Remove the key before
installing an older lifeboat.

```json
"maintenance": {"check_s": 60, "targets": [{"id": "fseventsd",
  "path": "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/FSEvents.framework/Versions/A/Support/fseventsd",
  "uid": 0, "mode": "armed", "footprint_mb": 4096, "sustain_checks": 3, "max_per_day": 3, "min_gap_s": 3600,
  "evidence": ["footprint", "vmmap"], "term_wait_s": 10, "respawn_s": 30}]}
```

**The line.** The maintenance thread checks every `check_s` (60 s). A restart needs the same instance at or over
`footprint_mb` (4096) for `sustain_checks` (3) checks in a row. More than one instance, a protected target, off, or
a change to the target's rules starts the count again. An off target, and any target during a memory emergency,
reads no process table.

**The holds.** A restart waits while the memory emergency path is busy: the lifeboat's level is act or critical,
the kernel level is 4, the last-resort trigger holds, a kill is in flight, or the decision thread has not published
for three of its slowest polls (at least 60 s). The decision thread publishes right after its decision, before any
signal of that poll, and again after the last-resort tier. Kernel warn does not hold it, because a restart frees memory. There is no load gate: the leaking daemon
used 0.2 to 0.5 of a core and the new one 0.003, so the restart's own cost (about 14 s of CPU on the owner's Mac)
pays back in about a minute. It also waits when there is no writer thread, so every restart is logged.

**The gap and the cap.** At least `min_gap_s` (3600) between restarts, and at most `max_per_day` (3) in 24 hours.
When the cap is reached, the lifeboat logs it once: a reboot is the next remedy. Each restart is stamped after
its capture. Within one run the gap and the cap are also kept on the monotonic clock, so a wall clock that jumps
forward does not end them early.

**Evidence first.** Before the signal, the thread writes `evidence/<stamp>-<id>-<pid>/`: `meta.json` (the lifeboat's
own numbers), then one file per step. The steps are a closed list, with the argv and the time limit compiled in:
`footprint -p` (30 s), `vmmap -summary -forkCorpse` (60 s), and `heap -s --forkCorpse` (120 s, opt-in; `-s`
sorts by size; only at a footprint of at most 8 GB, kernel level 1 and 25 % available, read fresh before the step).
Each runs under `taskpolicy -b`, in its own process group, with no environment but a fixed PATH. Its output is
watched and cut at 4 MiB; a step past that is stopped. A stop kills the whole group. The corpse forks keep the
daemon running while the tools read it. A step that fails or times out is recorded and does not block the
restart, but `meta.json` must be on disk before any signal. Below 2 GB of free disk only `meta.json` is written.
If the gate leaves calm, the rules change or the process leaves during a capture, the step is killed and nothing is
signalled; the next try waits `min_gap_s` (a rules change re-decides at once). The evidence root must be the
lifeboat's own, with no group or world bits. The newest 8 directories are kept, pruned before and after every try;
nothing but the generated names is ever removed.

**The signal.** A `pending` entry is written to `restarts.json` and synced. Then, with no file written between,
everything is checked again and SIGTERM is sent: the rules are still the newest, no memory emergency, exactly one
instance with the same pid, start time, uid, parent and exact path, and not protected. A failed check sends nothing
and turns the entry into `gone`, which does not count. If the same process is still there after `term_wait_s`, the
same check runs again before one SIGKILL. The thread then waits up to `respawn_s` (at least `term_wait_s` + 5, and
5 s after a SIGKILL) for launchd's new instance: same path, uid and parent, and started after the TERM. No new
instance means `no-respawn`: the target is held until its rules change, because a person must look. The hold is
kept in `restarts.json`, so a lifeboat restart, a `roles.json` reload or a refused rules file does not end it. Five
minutes after a respawn, one `maint` line gives the new instance's footprint and CPU since its start (its rescans).
The lifeboat never uses `launchctl kickstart -k`, which SIP refuses for a system daemon.

**Dry run.** A dry-run target writes `would-restart` lines only: no tool runs, no file is written, no signal is
sent. The gap and the cap are simulated in memory, so the lines come at most at the armed cadence. A dry run does
not see the footprint drop that a real restart brings, so its lines repeat up to `max_per_day` where an armed
target would restart once.

**The lines.** `would-restart`, `restart` and `maint` (`"tier":"maintenance"`, `"rule":"maintenance:<id>"`), with
`target`, `threshold_mb`, `restarts_24h` and `max_per_day`; a `restart` line adds `outcome`, `new_pid`,
`new_footprint_mb`, `evidence` and `ms`. A `maint` line is written on a change only (a hold starts, the cap is
reached, a capture starts or stops, the settle line). `status.json` `maintenance` has one short state per target,
cut to fit. Restarts are not kills: they are not in `kills.json` or in the recent kills that helperd reads.

## Guest mode and the host hint

The lifeboat can run inside a macOS guest VM. In a guest it still decides which process inside the guest matters.
It may also read a **hint** from the host: how busy the host is. The hint only changes how soon the lifeboat acts on
its own policy. It never starts a kill that the policy does not allow.

**Guest mode.**

- At start the lifeboat reads `kern.hv_vmm_present` (`bold_sys::sysctl_int`). The value 1 means a guest. That
  value was not read in a real guest (see "Limits and not verified").
- The rules key `"guest": "auto" | "yes" | "no"` may force it. The default is `auto`. The lifeboat reads the key at
  each poll, and writes a `guest` log line when the answer changes.
- `status.json` has `"guest": true | false`.
- In guest mode the thermal level is not read. It is the host's heat, and the guest cannot see it. The level stays
  calm, and a level read before is forgotten.
- The `mlock` log line says that the lock pins guest pages, not host pages. The memory, the swap, the kernel tables
  and the processes are the guest kernel's own, and are right for the guest. Nothing else changes.

**The host hint.** The rules key `"host": {"path": "<file>"}` names the hint file. Without the key, the lifeboat
reads no hint. The guest link daemon writes the file (`docs/parts/guestlink.md`). The host never writes it.

- The file is checked as the rules file is: a regular file, one link, owned by the lifeboat's uid, no group or world
  write, at most 4 KiB (`strict::read_checked`).
- It holds one `HostHint` (`bold_proto::guestlink`): `v`, `seq`, `ts`, `host_level` (`calm`, `busy`, `overloaded`),
  `host_mem` (`normal`, `warn`, `critical`), `priority` and `request` (`none`, `shed`, `shutdown`). An unknown or
  repeated key, or a value outside its list, refuses the file.
- A hint is **stale** when its `ts` is more than 60 s from the guest clock, or when the file's mtime is. Stale,
  absent and refused all mean no hint. A refused file drops a hint that was in force. The lifeboat never keeps the
  last hint. With no hint, the lifeboat acts as it did before.

What a fresh hint does (`crates/bold-lifeboat/src/host.rs`, pure; the ladder and the policy read its answer):

| Hint | Effect |
|---|---|
| `host_level` `busy` or `overloaded` | The CPU ladder is shortened like heavy thermal pressure: a process is demoted after one hot window, not two. |
| `host_level` `overloaded` | Also, a member of a policy tier with `"cpu": "kill"` is killed in the window after its demotion took effect, not after `kill_tier_after_s`. A demoted spinner still burns a vCPU, so a host core. |
| `host_mem` `warn` or `critical`, or `request` `shed` | The policy is read at level act while the guest is at normal: every tier with `"level": "act"` is a target, as at act. |

What a hint never does:

- It never arms a dry-run lifeboat, and it never changes `mode`.
- It never changes `uids`, and it never removes a protect entry.
- It never touches `last_resort`.
- `priority` and `request: shutdown` are not the lifeboat's. They are in the log line. The link daemon acts on
  `shutdown`.
- A busy host alone never chooses a policy target. It only shortens the demotion.

**The log and the status.** A `host` line says that a hint was read, went stale, is gone or was refused. A kill that a
hint caused says so in its `reason` (`host hint: shed ...`, `host hint: host overloaded`). `status.json` has `host`
(`off`, `absent`, `ok: seq N, ...`, `stale: ...` or `refused: ...`) and `host_age_s`. It also has `swarm_trigger`: `hot`, `busy` or `calm` at the last window, and null before the first window or with the swarm rule off. helperd reads it for the hint's `host_level`.

## What happens after a kill

**The lifeboat** writes a kill record to `kills.json` before the first signal (it waits at most 200 ms for the
write), and the log line after the signal. It then waits the tier's gap before the next decision. When a last-resort
SIGKILL, or the one SIGKILL of the CPU, I/O or disk-fill rule, fails, the line is `kill-failed`, not `kill`. The record
is then taken back and nothing is counted as a kill.

**The supervisor (`bold-sup`)** reads both files when a row exits, and matches on pid and start time
(`boldos/src/backoff.rs`, `boldos/src/state.rs`):

- **A memory kill is a hold, not a failure.** This covers a last-resort kill, a policy, disposable or grower kill,
  and a runaway kill under kernel pressure. The row stays down until the supervisor's memory guard reads normal,
  or 15 minutes pass. It does not count toward the row's failure limit. Without the hold, the row would start
  again in about 1 s and be killed again.
- **A CPU or disk kill counts as a failure.** The row restarts with backoff and can reach `failed`. A service that
  misbehaves on its own must not loop.
- A kill of a row's child is matched through the child's process group.

A dry-run `would-kill` line is not a kill, and the supervisor ignores it.

## Files and state

All of these are in the lifeboat's state folder, `/Library/Application Support/BoldOS/lifeboat` (root, 0755).

| File | What it is | Who reads it |
|---|---|---|
| `rules.json`, `roles.json` | The inputs. Root writes them. | The lifeboat; helperd (arm, disarm, status) |
| `lifeboat.jsonl` | The log, one JSON object per line. 16 MB, then one rotation. | The supervisor; helperd; the owner |
| `status.json` | The state now, rewritten each poll. | helperd (`boldos status`, `boldos verify`) |
| `kills.json` | The armed kills of the last 10 minutes, written before each signal. | The supervisor |
| `overload.jsonl` | What ran while the Mac was overloaded: readings, top processes by name. | helperd; the owner |
| `demotions.json` | The demotion ledger (0600). | The lifeboat at start, to lift old demotions |
| `guests.json` | The macOS guests: slot, app, priority, holder, report. helperd writes it. | The lifeboat; `boldos vm` |
| `swap.reserve` | The swap reserve (0600). | The lifeboat deletes it; helperd makes it |
| `restarts.json` | The maintenance restarts of the last 7 days (at most 64, but every one of the last 24 h), each written before its signal, and the `no-respawn` holds. A damaged file holds armed restarts 24 h. | The lifeboat at start, for the cap; the owner |
| `evidence/` | One folder per armed maintenance restart try (0700, the newest 8). | The owner |

- **The log.** The supervisor reads it for the hold, and helperd reads the last 5 armed kills from it. Every line
  has every field; a field that does not apply is `null`. A reader parses by key. Other
  programs read `ts`, `ev`, `mode`, `tier`, `pid`, `start`, `kernel_level` and the first word of `reason`: these
  stay as they are. `crates/bold-lifeboat/src/log.rs` owns the format and the event names.
- **`status.json`** carries the effective mode of both tiers, the level, `rules_ok`, the counts, the resources
  and the lock state. `mode` is what the daemon acts on, which is `dry-run` after a refused rules file.
- **Swap-ins and swap-outs.** `status.json` and each `overload.jsonl` line carry `swapin_delta` and
  `swapout_delta`: the change of `vm.compressor.swapper.swapins_total` and `swapouts_total` since the last poll.
  The value is `null` when the counter cannot be read, and on the first poll. No rule reads `swapout_delta`. It is
  data for a later rule: its lead time before an overload is not measured.
- **The run-up.** The open line of an overload window also carries the readings before it: `runup_cols` names the
  columns, and `runup` holds up to 12 rows, oldest first (`ago_s`, `kernel_level`, `avail_pct`, `compressed_mb`,
  `swap_used_mb`, `swapin_delta`, `swapout_delta`, `load1`). The lifeboat keeps one row per 10 s or longer in a fixed
  ring, so the rows cover about 2 minutes at the default `poll_ms` (10 s) and while it polls every 2 s. The swap
  counts of a row are summed over the polls since the row before. The sample and close lines do not carry it.
- **Health.** `boldos verify` has three lines: `guard/lifeboat` (red when it does not run, when `status.json` is
  stale on a disk with room, or when the rules were refused), `guard/lifeboat-mlock` (never red) and
  `guard/swap-reserve`. A stale `status.json` on a full disk reads as "level unknown", not red.
- **Install.** `postinstall` makes the folder and the default rules and starts the job last. helperd installs the
  lifeboat at its start when the release ships it and its plist is missing. Uninstall first sets dry run, so the
  lifeboat lifts its demotions, then removes the job and the folder.

`view` in `crates/bold-helperd/src/lifeboat.rs` owns the field list of `status.data.lifeboat`.

## What you can do

- `boldos lifeboat arm` and `boldos lifeboat disarm`: change the normal tier's mode (`boldos schema verbs`).
- `boldos status` and `boldos verify`: see both modes, the level, the last kills and the last overload.
- `bold-lifeboat check-rules <file>` and `bold-lifeboat check-hints <file>`: check a file before you install it.
- `bold-lifeboat plan --json`: print one evaluation as JSON. It never signals. It has one sample, so it sees no
  growth, and it does not run the kernel-table sensors. It reads the policy file and the host hint like the daemon.
- Edit `rules.json` as root to change the scope, the lists, the thresholds or `last_resort`. Check it first.

## Limits and not verified


Limits of the design:

- It cannot avoid the kernel's own page waits. In one panic on the test Mac, every thread waited on a page,
  the lifeboat's too. The early trigger exists so that the tier acts before that state.
- Only the stack is locked. The text lock is refused on Apple silicon. The heap, the system libraries and the
  writer thread's stack are not locked.
- The swap reserve buys seconds at a fast swap ramp.
- A fork bomb spread over many process groups is not chosen: no group reaches the floor.
- The poll cadence does not change while a kernel table is over its line. A full table can wait one whole poll.
- The decision thread still calls `stat` and `statvfs`. It is not known if a stalled disk blocks them.
- A stopped lifeboat leaves its demotions in place until it starts again. At start it also lifts the processes
  under a demoted one that lost their parent meanwhile, when they are still in its process group. One that left the
  group keeps the background band until it exits.
- The swarm rule's host share is an estimate. A child that is born and reaped between two polls is not seen.
- There is no way to mark a kill as wrong, and no notice per kill.
- The overload log has no count by name, no dashboard view and no JSON Schema.
- Maintenance restarts are held while the emergency path acts. A daemon that leaks fast enough to reach act first is
  left to the last-resort tier, at swap exhaustion. The low line and the 3-check sustain are the only mitigation.
- A maintenance restart makes the daemon's clients rescan (Spotlight, backup). The settle line measures only the
  daemon's own CPU. A SIGKILL loses unflushed events.
- The maintenance thread is not restarted after a panic: the decision thread logs it once, and the next lifeboat
  start runs it again.
- The lifeboat reads no arguments, so it cannot tell two interpreters apart. A policy pid line does that.
- A guest's growth is read from its footprint, which is the guest RAM. A guest whose RAM is all in use from the start
  does not grow, so it counts as "did not grow". The guest order uses only the growth of the uids in scope. A grower of
  another uid ranks with a non-growing guest, and the larger one goes first.
- On the default appliance, only a `critical` guest is protected in the last resort. A guest of priority `normal` or
  `background` can be chosen, also before a process of another uid that grows. Revisit this if a real event kills a
  non-critical guest while such a process grows. The fix is then small: the guest order reads "The grower"'s readings,
  which cover every uid.
- "The grower" does not see a leak slower than 1536 MB per minute, or a runaway that runs swap out in under 18 s of
  readings. Then the role uids go first, as before. Among the role uids' own processes the largest goes first, also when
  a smaller one grows.
- A role row that starts a process of 32 MB or more counts as growth for 18 s. On a box whose services do that all the
  time, the role uids always go first.
- The guest rule keeps its quiet-guest floor: a guest under a quarter of the swarm line is left alone. This depends on
  the Virtualization process carrying the guest's vCPU time. It does: with 2 spinners in a 4-vCPU guest, the
  `com.apple.Virtualization.VirtualMachine` process used about 200 % CPU and `tart` used 0 % (one run, 2026-12-19).
- A guest outside BoldOS (a VM started by hand) has no slot, no report and priority `normal`.
- A host hint is one number of the host's state, 10 s old at best. It shortens the demotion and the tier kill. It
  cannot tell that the guest's spinner is the cause of the host's load.
- The mlock verify line in helperd (`guard/lifeboat-mlock`) does not know about guest mode. The note is in the
  lifeboat's own log line only.

Not verified:

- Whether demoting the VZ process (`setpriority`) gives CPU back to the host. Not run with a real guest on a host
  that runs the host lifeboat as root.
- All runs were on one Apple silicon test Mac on macOS 27, and on one owner's Mac in dry run. Not run on macOS 26.
  Not run on Intel.
- The kernel claims marked as read in the XNU source are not checked against the release kernel.
- The last-resort tier passed its swap-exhaustion test armed on the test Mac. Most cases had one run each.
- "The grower" ran in a macOS 27.3 VM with 8 GB (2026-12-26), `tests/stress/kill-order.sh`. Without "The wait" the growing
  process went first in 2 of 3 runs. In the third the trigger came 16 s after the gate opened, and the idle role process
  went. With the wait it was 6 of 6. No real Mac has run it. A process group as the grower is unit-tested only.
- The process, thread, file and zone-map kills each ran on the test Mac. Two tables full in the same poll did not.
- The last-resort tier's use of the rules' `protect` list is unit-tested. It is not run on a Mac.
- How often the early trigger fires on a busy Mac with no runaway is not measured. A false trigger kills root work.
- Thermal: run on the test Mac with a posted level. Not run with real heat.
- Demotion: the CPU ladder, the I/O rule and the swarm rule ran on the test Mac with short test times. Not run with
  a real owner policy. Not run beside an owner's user-level reaper in a shadow.
- Guests: the matching, the order and the demotion are unit-tested with a fake table and a fake `setpriority`. They
  did not run against a real guest VM. The path and name of the XPC service are from a Mac on macOS 27. Whether
  `setpriority` on the guest process slows the guest enough to matter is not measured. Whether the XPC service is
  the process that burns the host CPU for a guest (not a helper process of the runner) is not verified. `guests.json`
  has a writer now (helperd's guest link), but it ran only against a fake guest on a Unix socket, so no real report has
  reached the lifeboat yet.
- The overload log is not measured on a real overloaded Mac. Its unit tests use a stand-in for the kernel.
- Guest mode: the `guest` key, the thermal skip and the `host` hint are tested with real files and a real daemon on
  the dev Mac, where `kern.hv_vmm_present` is 0. The guest value of that sysctl was not read in a real guest. Not run
  armed in a guest. The default of `auto` rests on the value 1 in a guest.
- The host hint's three effects are unit-tested and run once each in a dry-run daemon. No hint ran against a real
  spinner in a guest, and the timing on a busy host is not measured.
- A test spinner for a guest run must live outside the OS paths: `/usr/bin/yes` is on the wall. Copy it elsewhere and
  sign it again. Found in the first real guest run.
- The text lock's refusal is seen as a user on a dev Mac. For root it is read in the source.
- Whether the stack lock changes the poll gaps near exhaustion is not known.
- Maintenance restarts ran armed in a macOS 27.3 VM with SIP on: two test daemons of 321 MB over a line of 256 MB. Each
  got its evidence (`footprint`, `vmmap`, `heap`), a restart line, a new instance and a settle line. The one that ignores
  SIGTERM was killed. A restart of `fseventsd` by the lifeboat has not run; by hand as root, `heap -s --forkCorpse` reads
  it with SIP on, and launchd starts it again after a SIGTERM. The cost of a corpse fork on a 4 GB daemon is not
  measured.
- The signal of a maintenance restart is still by pid: the check runs right before it with no write between, but there
  is no identity-bound signal call (that would be new FFI). An absent `restarts.json` reads as a fresh install: a deleted
  file resets the cap.
- Whether an APFS snapshot that holds the swap reserve's blocks makes its delete free nothing is not verified.
- The smaller swap-file sizes that the reserve relies on are read in the source, not seen on a Mac.

## Where the code is

- `crates/bold-lifeboat/src/`: `daemon.rs` (the loop, `plan`), `world.rs` (what a poll reads, the test overrides),
  `load.rs` (the rules, the role and pool uids), `say.rs` (the words of the log lines), `decide.rs` (levels, victim order,
  last resort; pure), `growth.rs` (the footprint readings of "The grower"; pure),
  `kill.rs` and `escalate.rs` (the signals, the deadline), `protect.rs`, `table.rs`, `demote.rs`, `sensors.rs`
  (kernel tables, thermal), `hints.rs` (the policy file), `kills.rs`, `log.rs`, `writer.rs`, `stall.rs`,
  `overload.rs`, `maint.rs` (maintenance restarts, on their own thread), `mlock.rs` (the lifeboat's JSON and log line for the stack lock; the lock itself is
  `bold_sys::memlock`, shared with `bold-cpu`, `docs/parts/cpu.md`), `host.rs` (the host hint file, `guest` mode's input).
- `crates/bold-lifeboat/src/guests.rs`: the guests (finding, matching to slots, the demotion rule). Its file format is
  `crates/bold-lifeboat-contract/src/guests.rs`.
- `crates/bold-lifeboat-contract/`: `rules.rs` (the rules parser and every default) and `reserve.rs`. helperd and
  the lifeboat share it, so helperd never writes a file that the lifeboat refuses.
- `crates/bold-helperd/src/lifeboat.rs`: arm and disarm, the install at start, the swap reserve, the status view
  and the verify lines.
- `crates/bold-sys/`: the system calls (process info, signals, `mlock`, `setpriority`, the sensors) and `memlock.rs`, the
  stack and text lock as safe code (the lifeboat and `bold-cpu` both call it).
- `boldos/src/backoff.rs`, `boldos/src/finish.rs`, `boldos/src/state.rs`: the supervisor's hold.
- `scripts/release/pkg/postinstall` (the default rules, `roles.json`) and `scripts/release/pkg/plists.sh`
  (`render_lifeboat`).
- Tests: `crates/bold-lifeboat/tests/lifeboat.rs` and `tests/stress/` (`lifeboat-exp.sh`; `kill-order.sh` for "The
  grower").

History: `docs/history/lifeboat-design-and-experiments.md` (the design, the build notes and the experiments) and
`docs/history/reaper-cutover.md` (the plan for a Mac whose owner ran a user-level reaper).
