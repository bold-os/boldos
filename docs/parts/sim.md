# Throwaway simulators for agent jobs (`boldos sim`)

Agents that test an iOS app need a simulator. A shared simulator breaks: one agent erases the simulator that another
agent tests on, or the simulator that the owner uses by hand. Old simulators also fill the disk. So `boldos sim run`
gives each job a new simulator and deletes it when the job ends. `boldos sim` runs as the owner, never as root and
never through helperd, because `simctl` must run as the owner.

## How a run works: `boldos sim run [options] -- CMD...`

1. Pick the runtime and the device type: `--runtime` and `--device`, else the newest available iOS runtime and the
   first iPhone that it supports (`xcrun simctl list -j runtimes`, read only).
2. Write a pending record. Then run `xcrun simctl create boldos-sim-<pid>-<time> <device> <runtime>`.
3. Write the record `<UDID>.json` and hold a kernel lock (`flock`) on it for the life of the run.
4. With `--slim`: run `simslim on <UDID>`. `--except <groups>` and `--keep <labels>` pass through.
5. Run CMD with `BOLD_SIM_UDID=<UDID>`, in its own process group.
6. Stop what is left in that group (TERM, then KILL after a short wait). Then shut down and delete exactly that UDID,
   and remove the record. This also happens after a failure, `--timeout` (default 6 hours), Ctrl-C, TERM or HUP.

Exit codes:

- The command's own code. 128 + n when signal n ended it or stopped the run.
- 124: `--timeout` stopped it.
- 64: a usage error, no `xcrun` on PATH, or `--slim` without simslim installed. Nothing ran.
- 4: `boldos sim` ran as root.
- 70: the simulator was not made. Also: the command passed, but the simulator was not deleted. It stays recorded.

The command runs in its own process group, so it does not get the terminal's Ctrl-C directly: `boldos sim run`
passes the signal on. A command that reads the terminal stops (SIGTTIN). Agent test commands do not read it.

**Admission control is composed, not built in.** Run a heavy job in a slot (`docs/parts/room.md`):

```sh
boldos slot run --mem 6 -- boldos sim run --slim -- \
  sh -c 'xcodebuild test -scheme App -destination "platform=iOS Simulator,id=$BOLD_SIM_UDID"'
```

The single quotes matter: `$BOLD_SIM_UDID` must reach the inner shell unexpanded. `--mem 6` is a guess for a build
plus a slim simulator. A stock simulator in a large test run can need 10 GB or more.

## The guard

BoldOS slims, shuts down or deletes only a simulator that it created and recorded.

- A record is one file, mode 0600, in the owner's folder `~/Library/Application Support/BoldOS/sims/`. It is written
  right after `simctl create`.
- The only way to name a simulator to act on is `Owned::check` (`crates/bold-proto/src/sim.rs`): a full upper-case
  UDID, a record for exactly that UDID, and a recorded name that starts with `boldos-sim-`.
- Before a delete, `simctl list` must name that UDID with the recorded name. If not, the delete is refused.
- Never a name, never `all`, never `booted`, never `xcrun simctl delete unavailable`. That last command also deletes
  the owner's own simulators when their runtime goes away after an Xcode update.
- The owner's own simulators are never touched.

## Leftovers: `boldos sim` and `boldos sim clean`

A crash or `kill -9` of `boldos sim run` can leave its simulator. The kernel frees the record's lock when the run
ends, so `list` can tell the states apart:

| State | Meaning |
|---|---|
| `running` | its `boldos sim run` still holds the record |
| `orphaned` | the run ended, and simctl still has the simulator |
| `gone` | simctl has no such simulator: only the record is left |
| `pending` | the run ended between `simctl create` and the record: a simulator with that name may exist |
| `unknown` | simctl could not be read, or the record is bad |

`boldos sim clean [--older 2d] [--dry-run] [--json]` acts on the `orphaned`, `gone` and `pending` entries older than
the limit. It deletes an orphaned simulator and removes a `gone` or `pending` record. The default limit is the
owner's preference `sim.clean-days` (`boldos prefs`). When simctl cannot be read, nothing is deleted.

A pending record only names a simulator, and BoldOS never deletes by name. Check `xcrun simctl list devices` for
that name and delete it by its UDID yourself.

`boldos sim` (the list, not `clean`) also prints one line about the installed simulator runtimes: how many, and the
total of their `sizeBytes` from `xcrun simctl runtime list -j` (in `--json`: `runtimes`, with `count` and `bytes`).
It only reads. BoldOS never deletes a runtime, and never boots or shuts down a simulator to measure it. When simctl
cannot be read, there is no such line.

`boldos disk` shows each recorded simulator in the `simulators` class. `boldos disk clean simulators` deletes one
whose run ended, by its UDID, after the disk rules (`docs/parts/disk.md`). Other simulators stay report only.

## Slim simulators: simslim

`--slim` calls **simslim**, a third-party open-source tool by MobAI (MIT licence):
https://github.com/MobAI-App/simslim. All credit for it goes to its authors. BoldOS does not include, change or
install it. The owner installs it: `brew install mobai-app/tap/simslim`. The needs list shows it as the
`slim-simulators` need (`docs/parts/needs.md`). Without it, `--slim` refuses and nothing runs.

simslim turns off, in groups, the simulator's launchd services that tests seldom use. `simslim profiles` lists the
groups. Keep a group that the tests need with `--except <groups>`, and one service with `--keep <label>`.

BoldOS calls simslim and does not copy it: the list of services differs for each iOS version, and simslim keeps it.

**Slim simulators are for fast agent test loops. Run release tests on stock simulators** (without `--slim`). A slim
simulator lacks services that some app features use. A test that passes there may not show a fault that a stock
simulator shows.

## Limits and not verified

- The tests use a fake `xcrun` and a fake `simslim`. One real run passed on the owner's Mac on 2026-12-17:
  `boldos sim run --slim --runtime …iOS-26-3 --device …iPhone-17 -- sh -c '<install, launch, screenshot>'`. The Mes
  app launched and drew its first screen, exit 0, 92 s in all, and the simulator was deleted. One run is not many.
- Not verified that `disk clean simulators` can run simctl from the disk worker. helperd starts that worker under
  the owner's uid, outside the owner's login session. If simctl fails there, the delete fails and the record stays.
  `boldos sim clean` runs as the owner and does not use the worker.
- `simctl delete` does not remove `/private/var/tmp/com.apple.CoreSimulator.SimDevice.<UDID>/` (checked
  2026-12-17). That is CoreSimulator's folder, about 720 KB, and it stays for stock simulators too. simslim keeps its
  `disabled.plist` there. `boldos sim run` does not remove it yet.
- Savings measured once on the owner's Mac, 2026-12-17, iPhone 17, idle 3 min after boot, then 5 min metered. The box load
  was 50 to 250, so the CPU numbers are noisy. The process and memory numbers are steady:

  | runtime | build | processes | footprint | idle CPU (cores) | respawns in 5 min |
  |---|---|---|---|---|---|
  | iOS 27.0 beta | stock | 249 | 2.5 GB | 0.077 | 8 |
  | iOS 27.0 beta | slim | 80 | 0.64 GB | 0.075 | 10 |
  | iOS 26.3 | stock | 270 | 5.2 GB | 0.241 | 22 |
  | iOS 26.3 | slim | 74 | 1.2 GB | 0.060 | 0 |

  Footprint is the sum of each process's `top` MEM. `simslim on` took 101 s on 27.0 and 51 s on 26.3; a stock boot
  took 34 s. With the Mes app running, slim was 97 against 321 processes and 1.0 against 3.2 GB on 27.0.
  `managedappdistributiond` respawned after an app install on both builds; it is not caused by slim.
- No protected list: the guard is the record. A simulator that the owner made with a `boldos-sim-` name and no
  record is still never touched.
- No own device set (`simctl --set`): `xcodebuild -destination` uses the default set.
- A stop (Ctrl-C, TERM) that comes while `simctl create` or `simslim on` runs waits for that step to end. Each step
  has a time limit (`SIMCTL_LIMIT` in `crates/bold-proto/src/sim.rs`, `SLIM_LIMIT` in the CLI). Then the simulator
  is deleted and the command does not start.

## Where the code is

- `crates/boldos-cli/src/sim.rs`: `run`, `list`, `clean`. The signals and the command group: `child.rs`. Tests: `crates/boldos-cli/tests/sim.rs`.
- `crates/bold-proto/src/sim.rs`: the record and the guard.
- `crates/bold-helperd/src/disk.rs`: `disk.clean simulators`.
