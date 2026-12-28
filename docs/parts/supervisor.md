# Supervisor

The supervisor (`bold-sup`) starts, probes, restarts and stops the services of a BoldOS box. It is the Rust crate in
`boldos/`. It runs on the vendored s6 stack in `vendor/s6/`. It reads one JSON document, the registry, and makes one
s6 service for each row it may act on. The resource guard is a part of the same process: `docs/parts/guard.md`.

## How it works

### The process tree

```
launchd -> bold-sup daemon -> s6-supervise (one per service, one per logger) -> service / s6-log
```

- launchd starts one long-lived process: `bold-sup daemon`.
- The daemon starts one `s6-supervise` for each service and one for each logger. `s6-supervise` is the parent of the
  service. It holds the exit status and restarts the service.
- The daemon does not run `s6-svscan`. It does the scan work itself: it spawns, reaps and respawns the supervisors,
  and it holds the pipe between a service and its logger.
- The daemon owns no service process. A SIGTERM makes it exit 143 and leaves every service running.
- A new daemon adopts each live `s6-supervise` it finds. It spawns a supervisor only where none is alive. So a
  restart or an upgrade of the daemon starts nothing twice.
- Only the `shutdown` verb takes the tree down: every service stops, every supervisor exits, then the daemon exits 0.
  It waits once for all rows: the longest `stopGraceS` plus 15 s, and 100 s at most. When a row still runs then, the
  reply is not ok and the daemon stays up and keeps the tree.

The s6 parts in use are `s6-supervise`, `s6-log`, and the `supervise/control` and `supervise/status` files. `vendor/s6/README.md` has the versions, the hashes, the macOS patch and the upgrade gate
(`vendor/s6/qualify.sh`).

### Where it runs, and as whom

- **Appliance.** A LaunchDaemon with the label `co.boldos.supd`, `UserName` `_boldsvc`, `KeepAlive` true. Every app
  and workload row runs as `_boldsvc` too. The plist is `render_supd` in `scripts/release/pkg/plists.sh`.
- **Appliance, the root tree.** A second LaunchDaemon, `co.boldos.rootsupd`, with no `UserName`, so it and its rows
  run as root (`render_rootsupd`). It runs `bold-sup daemon --tree root`. See "The root tree".
- **Appliance, the apps tree.** A third LaunchDaemon, `co.boldos.appsupd`, with no `UserName` (`render_appsupd`). It
  runs `bold-sup daemon --tree apps` as root, and each of its rows as that row's `user`. The release installs it with
  an empty registry; no app's rows move there yet.
  See "The apps tree".
- **Workstation.** A LaunchAgent in the owner's GUI session (`render_supd_owner`). It is built and not installable:
  `docs/parts/profiles.md`.
- **Development.** A person runs the installed binary under their own login. This is a personal tree.

A row with no `user` runs as the uid of the daemon. A row with `user` and `group` runs as them: `bold-sup run` drops
to them at the exec, and only a root daemon can switch (a daemon that is not root runs a row as its own uid only, and
refuses any other with exit 78). Today an app's rows run in the main tree as `_boldsvc`, though each installed app has
a user of its own from the pool (`docs/parts/apps.md`, "The app's own user"); that user runs nothing yet.

### The root tree

BoldOS's own jobs that need root run in a second tree. Before the root tree, a module that needed a root job had to
write its own LaunchDaemon. These rows are there today:

| Row | Module | Why it needs root |
|---|---|---|
| `battery` | `battery` (a stationary laptop only) | The SMC charge keys. |
| `cpu-ledger` | `cpu` (every Mac, on by default) | The rusage of every process: `bold-cpu daemon --state /var/boldos-root/cpu` (`docs/parts/cpu.md`). It runs at `control` priority, so the supervisor never sheds it; it bounds itself with a watchdog. |
| `tcc-watch` | `tcc` (off by default) | `log stream` of tccd's lines (`docs/parts/tcc.md`). |
| `low-battery` | `low-battery` (every laptop, on by default) | `pmset sleepnow` when nobody is logged in at the screen (`docs/parts/low-battery.md`). |
| `net` | `net` (off by default) | A repair of the network link will need root (`docs/parts/net.md`). |

| | Main tree | Root tree |
|---|---|---|
| Label | `co.boldos.supd` | `co.boldos.rootsupd` |
| Runs as | `_boldsvc` | root |
| `--tree` | `bold` | `root` |
| State and root | `/var/boldos` (files in `/var/boldos/sup/`) | `/var/boldos-root` (files in `/var/boldos-root/root-sup/`) |
| Registry | `<state>/registry/registry.json` | `<state>/registry/root.json` |
| Fragments | `registry/registry.d/` | `registry/root.d/` |
| `--svc-uid` | `_boldsvc`'s uid | 0 |
| Rows | apps, models, BoldOS's own workloads | BoldOS's own root jobs |

`/var/boldos-root` is a sibling of `/var/boldos` on purpose. `_boldsvc` owns `/var/boldos`, so it could replace a
root-owned folder inside it. The root tree has the same layout inside its state as the main tree.

The rules. Code enforces each one (`crates/bold-helperd/src/rootsup.rs`, `registry.rs`):

- Only helperd writes `root.json`, and only from the fragments in `root.d/`. A fragment counts only when its file name
  is a module whose `module.toml` has `registry_tree = "root"`. That key needs `registry_fragment = true` and
  `[grants] root = true`, or the manifest does not load.
- An app can never put a row there. The main registry's merge refuses any row that names `"tree": "root"`. An app's
  fragments go to the main registry only.
- A root row's `run[0]` is a file inside the installed BoldOS release (`/Library/BoldOS/...`, never `components/`,
  never `~/` or an owner path, no `.` or `..`). So a root row runs only signed BoldOS code. The merge also sets the
  row's `tree` to `root` and its `managed` to `sup`, and refuses any other value. A root row sets no `env`, no `cwd`
  and no `ready` or `health` `cmd`: each would run or steer a program as root (a port probe is allowed).
- The root supervisor refuses every state-changing verb unless the peer is root (`--svc-uid 0`). helperd's `svc.*`
  verbs read the main tree only, so no verb of helperd can start, stop or restart a root row. `boldos status` shows the
  tree (`root_tree`), and `boldos verify` and the dashboard show one `root.row.<id>` line for each row, read-only.
- A row that the load gate holds says `waiting`. For the first 11 minutes after the Mac's start that is not red in
  `boldos verify` and on the dashboard; after them it is (`allow_first_start`, `restart.rs`). The rows of apps
  (`apps/row.<id>`) follow the same rule. A row that starts and fails is red. When its supervisor starts new in that time, the
  gate holds the row again, so its fault shows after the gate opens. A row that waits for another row (`after`) is red.
- The lifeboat needs no new rule. A root row's process is uid 0 and runs from `/Library/BoldOS/`, and both are
  protected (`docs/parts/lifeboat.md`).

helperd installs the daemon on a first install (the pkg), and on an update from a release that had none
(`rootsup::reconcile`; `plists::reconcile` holds the steps, which the apps tree and the lifeboat share). An update that
changes the plist rewrites it and reloads the job
(`plists.rs`). The workstation profile has no root tree.

Stopping and restarting. `launchctl bootout co.boldos.rootsupd` alone leaves the rows running: `bold-sup` exits 143 on
SIGTERM and keeps its services (`boldos/src/daemon.rs`). So every bootout is preceded by `bold-sup shutdown` with the
root tree's flags, which stops each row (SIGTERM, then its stop grace) and waits: `Tree::shutdown` before
`reload_daemon("rootsupd")` (an update, a rollback), and `root_tree_stop` in `scripts/release/pkg/uninstall`, which then
runs `bold-power charge set on` while the binary still exists. When `bold-sup shutdown` fails in `reload_daemon`,
`rootsup::stop_before_bootout` runs `bold-power charge set on` itself (only when `root.json` has the battery row) and the
bootout goes on. The update dead-man's fire script does the same for a `rootsupd` the switch moved
(`switch::render_fire_tree`). `docs/parts/battery.md`, "The fail-safe", lists what is not covered. An update restarts the root supervisor when its plist, its
program, the s6 binaries or a root row's program changed (`switch::root_rows_changed`), so a root row never keeps an old
binary. The daemon makes no ballast of its own (`BOLD_BALLAST_MB=0`, `BOLD_PC_BALLAST_MB=0` in its plist): `supd` keeps
the one disk ballast and the one memory ballast.

### The apps tree

App rows will run in a third tree, so that each app runs as its own uid (step 3b of
`docs/plans/2026-12-21-app-trust.md`). The tree, its rules and the drop are built. The release installs the daemon
with an empty `apps.json` (on a Mac whose update to it was switched by an older helperd, `appsup::reconcile` does, as
for the root tree), and the update switch and the uninstall take its rows down before a bootout. No app's rows
move there yet: that is the per-app move, a later step.

| | Apps tree |
|---|---|
| Label | `co.boldos.appsupd` |
| Runs as | root; each row as its app's pool user |
| `--tree` | `apps` |
| State and root | `/var/boldos-apps` (files in `/var/boldos-apps/apps-sup/`) |
| Registry | `<state>/registry/apps.json` |
| Fragments | `registry/apps.d/app-<id>.json` |
| `--svc-uid` | 0 |
| `HOME` | `/var/empty`, the pool users' home |

`/var/boldos-apps` is a sibling of `/var/boldos` and of `/var/boldos-root`: the apps tree's files and its rows' logs are
in neither the `_boldsvc` home nor the root tree's state.

The rules. Code enforces each one (`crates/bold-helperd/src/appsup.rs`, `boldos/src/registry.rs`, `boldos/src/run.rs`):

- Only helperd writes `apps.json`, and only from the fragments in `apps.d/`. A fragment counts only when its app's
  receipt names the app's own pool user (`_boldapp<n>`, a uid from 900 to 999), and two apps never share a uid. The
  merge sets each row's `user` to that uid and its `group` to gid -2, the pool users' group. A fragment that names a
  user, a group, another tree or another `managed` is refused, not corrected. Each row also passes the main
  registry's checks (the id, `run[0]` under the release or a component, the sandbox wrap), and a wrapped row must
  name its own profile and paths.
- The main registry refuses a row that names the apps tree, `user` or `group`. So an app's fragment in `registry.d`
  cannot reach the apps tree or choose a uid.
- The supervisor refuses a row of the apps tree unless it runs as a pool user: a uid from 900 to 999 and gid -2
  (`can_act`). So a hand-written `apps.json` cannot run vendor code as root or as a role account. A `user` or `group`
  of 0 or of 4294967295 is refused in any tree: to `setuid` and `setgid` on macOS, -1 means "no change".
- An apps row may not name the tailnet in `bind` or be on demand (its idle clock is a file of root's). Both the merge and the supervisor refuse each, and a row with a user may not `disclaim`.
- `bold-sup run` sets the row's limits and nice value as root, then drops: the group list becomes the row's one group
  (`setgroups`, the one audited call in `crates/bold-sys`, `set_groups_only`), then `setgid`, then `setuid`
  (`boldos/src/cred.rs`). Then it checks that the real and effective uid and gid are the row's, that no
  supplementary group but the row's remains, and that `setuid(0)` and `setgid(0)` both fail. Any other result refuses the start with exit
  78. Then it enters the row's `cwd` with the row's rights and execs in place, as every row does, so the pid stays the
  service's. std's `CommandExt::uid` is not used: on macOS it leaves the process with gid 0.
- A cmd probe (`ready` or `health`) of a row with a user runs as that user. A root supervisor starts it through
  `bold-sup drop-exec`, which drops and checks in the same way. A port or HTTP probe runs as the supervisor and runs no
  code of the row.
- The supervisor refuses every state-changing verb unless the peer is root (`--svc-uid 0`).

What runs as root in this tree: the daemon, `s6-supervise`, `s6-log` (so the row logs are root's), `bold-sup run` up to
the drop (the orphan guard, the backoff wait, the ready helper's port probes, the limits) and `bold-sup finish`. Each
one is BoldOS's own code.

### The root, the state root and the namespace

Each subcommand takes the same shared flags. `boldos/src/ctx.rs` owns them.

- **Root.** The root is the directory that holds the marker file `boldos.toml`. The supervisor takes it from `--root`,
  then from `BOLD_ROOT`, then it walks up from the binary, then from the working directory. A relative first item of a
  row's `run` resolves against the root.
- **`boldos.toml`.** The file only marks the root. Nothing reads a key from it. Each setting is a flag or an
  environment variable.
- **State root.** The rule is `--state`, then `BOLD_SUP_STATE`, then `$HOME/Library/Application Support/BoldOS`.
- **Tree.** `--tree NAME` (default `bold`) names one supervisor and its rows. The `bold` tree keeps its files in
  `<state>/sup/`. Another tree uses `<state>/<tree>-sup/`. A tree name is a lower-case letter, then up to 15 of
  `a-z`, `0-9` or `-`.
- **Namespace.** `--namespace`, then `BOLD_NAMESPACE`, then `co.boldos`. A row with no `label` gets the launchd label
  `{namespace}.{id}`.
- **`--s6-bin`** (or `BOLD_S6_BIN`) is the directory of the s6 binaries. The default is `<root>/vendor/s6/out/bin`.
- **`--svc-uid`** (daemon only) is the uid the rows run as. See "Who may change state".

The appliance passes `--state /var/boldos/sup` and `--root /var/boldos`. So the tree's files are in
`/var/boldos/sup/sup/` and the row logs are in `/var/boldos/sup/logs/`.

### The one rule: which rows the supervisor acts on

The supervisor acts on a row only when all of these are true (`can_act` in `boldos/src/registry.rs`):

- the row's `tree` is this supervisor's tree;
- `expect` is not `retired`;
- the row has no `outside` reason;
- `managed` is `sup`;
- `run` is not empty;
- no registry error names the row.

It never starts, stops or signals any other row, whatever a request asks. It also refuses to start a row while launchd
still has the row's label loaded. The state of that row reads `blocked`.

### How a row becomes an s6 service

On every start and every reload the daemon writes one service directory for each row: `<sup>/scan/<id>/`
(`boldos/src/svcdir.rs`). The files are generated. Do not edit them.

- `run` execs `bold-sup run <id>`. `finish` execs `bold-sup finish <id>`.
- `log/run` execs `s6-log` with one archived generation and the row's `log.capMb` size cap.
- `timeout-kill` holds the row's `stopGraceS`. `notification-fd` exists when a server row has a `ready` probe.
- `down` exists for a timer, and for a server on a cold start. The daemon then decides when the row starts.
- A directory with no row is released and moved to `<sup>/removed/`. At the first start after an update from a release
  before 2026-12-24 this ends that release's socket holder too (`_fdholder`).

`bold-sup run <id>` execs in place, so the pid that `s6-supervise` sees is the pid of the service. In order, it:

1. Refuses a row the supervisor may not act on (exit 78).
2. Stops an orphan. If the pid of the previous run is alive with the same start time, it stops that process group.
3. Sleeps until the backoff time that `finish` wrote (servers only).
4. Sets the nice value and the file and process limits of the row (`docs/parts/guard.md`).
5. Starts a small helper that polls the `ready` probe and tells s6 when the row is ready. After the wait of the probe it
   goes on every 10 s while the service runs, so a slow start gets ready too.
6. Execs the row's argv with its `cwd` and `env`, as the row's `user` and `group` when it names them. An app's native row starts with `/usr/bin/sandbox-exec -f <profile>
   -D ...`, written so by helperd (`docs/parts/sandbox.md`); the supervisor runs it as it is, after its own
   `taskpolicy` wrap, and `sandbox-exec` execs the program, so the pid stays the service's.

The child's environment is the daemon's own without the `BOLD_*` variables, plus the row's `env`. The supervisor
adds `BOLD_SUP_ID` (the row id) and `BOLD_SUP_LAST_USED` (a file path for the on-demand idle clock).
At each start it writes `svc/<id>.started` (`<pid> <start time> <run digest> <profile
digest or ->`), and `status` gives the digests of a running row as `runDigest` and `profileDigest` when the record's
pid and start time are the running process's, so `boldos verify` can tell that the process started from the current
run and profile (`docs/parts/sandbox.md`, "Verify"). `ensure`, `start` and `restart` of an on-demand row set the idle clock's mtime to now:
no truncation, `O_NOFOLLOW` and `O_NONBLOCK`, and only a regular file with one link. A command probe gets the row's
`TMPDIR` and `XDG_CACHE_HOME`.

### Start order

- A server with `tier` `core` starts at once, when its `after` rows are ready.
- Every other server that is not on-demand also waits for the load gate: load below 1 per core, or 10 minutes since
  boot.
- A timer never fires at boot. Its first run is its next slot plus its jitter. A `catchUp` timer that missed a slot
  is the exception: it runs at once, or as soon as its `after` rows are ready.
- An on-demand row starts when a client sends `ensure` for it. It stops after `onDemand.idleMin` idle minutes; `ensure`,
  `start` and `restart` begin that time again. `ensure`
  is refused for a row that is stopped by request, drained, shed or over its write budget.

The planner runs on every tick (`boldos/src/plan.rs`, `boldos/src/schedule.rs`).

### Probes

A probe is a TCP connect, an HTTP GET that passes on any status below 500, or a command that passes on exit 0. A
command probe runs as the row's `user` and `group` when the row names them. The
`ready` probe says when a starting row is ready. The `health` probe runs while the row is up, on its own thread, so one
that hangs does not hold the supervisor. Three health failures in a row of one process restart the row, once for that
process, and the restart counts as a failure. The row-field table has the two forms and their defaults.

### Backoff and holds

The restart policy runs in `bold-sup finish`, once for each exit. So it holds while the daemon is down
(`boldos/src/backoff.rs`, `boldos/src/finish.rs`).

- An exit that a stop or a restart asked for is not a failure.
- A failed row restarts after a delay. The delay grows from 1 second to a cap of 5 minutes.
- The failure count resets after the row runs healthy for 10 minutes.
- After `restart.max` failures inside `restart.windowMin` a server row pauses for 5 minutes, then gets one try. Each crash
  after a pause makes the next pause longer: 15, 30, then 60 minutes, and 60 again for ever. The row reads `backoff`, and
  its reason names the number of the try. Ten healthy minutes start the count again. With `restart.coolOffMin` the row
  always waits that long instead. A timer row is `failed`, and so is an on-demand row, until its next use.
- A `failed` timer row takes its slots again after one `restart.windowMin`. It reads `failed` until that run. A good run
  clears it. Exit 78 is final for both kinds. A server row that an older release left `failed` for another reason gets its
  first try 5 minutes after the supervisor starts.
- Exit 78 makes the row `failed` at once. `bold-sup run` uses exit 78 for a row it refuses.
- A **hold** is a stop that counts no failure. The row is `held` when a memory kill under pressure took its process:
  a kill by the lifeboat. The hold ends when memory reads normal again.
  The guard can also stop a row (a memory shed, a write budget). `docs/parts/guard.md` and
  `docs/parts/lifeboat.md` own these rules.
- A cold start (no live supervisor on the row) clears the backoff record. A reboot gives a failed row a new chance.
- `start` clears a failure record, lifts a hold and ends a delay or a pause. `ensure` ends no pause.
- While a row waits out its delay or its pause it reads `backoff` and is not ready, with or without a `ready` probe. A row
  `after` it waits too.

A row's state is derived, never stored (`boldos/src/verdict.rs`). The words are `running`, `starting`, `backoff`,
`failed`, `held`, `stopped`, `scheduled`, `waiting`, `blocked` and `unknown`.

### Start, stop and restart

`start`, `stop` and `restart` act on one row. A stop and a restart send SIGTERM. s6 sends SIGKILL after the row's
`stopGraceS`, also when the health probe asked for the restart, so a hung server comes back. A restart of a timer ends
the run that is there and starts a new one.
The reply of a stop is `ok` only when the supervisor saw the row down. A row whose s6 status cannot be read is
`unknown`, never "stopped".

### Stopped by request

`stop <id>` keeps the row down until `start <id>` or `restart <id>`. The stop survives a restart of the daemon and a
reboot. The list is in `<sup>/state.json` under `stopped`.

- Before a stop or a start acts, the daemon appends one line to `<sup>/stops.log`. At start the daemon replays that
  log on top of `state.json`. Each good write of `state.json` removes the log.
- The stop acts first, then the daemon saves it. A failed save is not dropped. The reply has `persisted: false` and
  `persistError`. `status --json` shows `daemon.persistError` until a save works. The daemon tries again at each tick
  and writes the events `sup.persist.failed` and `sup.persist.saved`.
- On a full disk the save first spends a piece of the supervisor's `keep.ballast` (`docs/parts/guard.md`).
- The save is synced to the disk. If `state.json` cannot be read at start, the daemon renames it to `state.json.bad`,
  says in the log and in the event `sup.persist.failed` that its stops are lost, and starts with none.
- `restart <id> --keep-stopped` restarts the row only when it is not stopped by request and not held by a drain.
  Otherwise it answers `{ok: true, skipped: "stopped by request"}`. An update's switch and rollback use it.
- A plain `start` or `restart` clears the stop. That is the manual start.

### Drain

`drain` stops every row in reverse `after` order and keeps them stopped. The daemon stays up. Each row's `result` is
`stopped`, `already_down`, `timeout` (it still runs) or `error` (the stop was not sent, or the row's s6 status cannot be
read, so it may still run). The reply is `ok` only when every row is `stopped` or `already_down`. A drain stays in force
until one of these ends it:

- `start <id>` frees that row. The drain ends when it has freed its last row.
- `undrain` frees every row the drain held. The daemon starts them in `after` order. A drain that still runs stops no
  row that is free again: that row's `result` is `error`.
- A reboot. A drain from an earlier boot is over when the daemon starts again. The boot session id tells the two boots
  apart, so a change of the clock is no reboot.

A reload does not end a drain. A row that a reload adds while the drain is in force joins it. A row that is already
stopped by request does not join the drain, and a `stop` during a drain takes the row out of the drain. So `undrain`,
a reboot and an update's clean restart free only the rows the drain itself stopped.

`status --json` shows `daemon.drained` and `daemon.drainedAt`. Each child has `drained: true` while the drain holds it.
The drain is in `<sup>/state.json` under `drained`.

### Who may change state

The control socket is `<sup>/sock`, mode 0600. `status` is the only read-only verb: any peer that can connect may send
it. For every other verb the daemon reads the peer's uid (`Control` in `boldos/src/verdict.rs`).

- Root may always change state.
- When `--svc-uid` is the daemon's own uid, only root may. A row runs as that uid, so the file mode cannot tell a row
  from the owner. The appliance passes `_boldsvc`'s uid, and helperd (root) is the only caller.
- With no flag, a daemon under a hidden account (uid 1-500) is also root only.
- With no flag, a daemon under a login account (uid 501 up) is a personal tree: its own uid may change state too.

### The `disclaim` row option

On macOS a process started by the supervisor shares the supervisor's TCC identity (its "responsible process"). A row
with `disclaim: true` starts as its own responsible process, as it would under launchd. The option is opt-in and the
default is `false`. It uses a private macOS call. Only a `disclaim` row looks the call up. If the call is missing,
that row exits 78 and is `failed` at once; every other row is not affected. Set it only for a row that needs its own
TCC grants. `bold-sup responsible <pid>` prints the responsible process of a pid.

## What you can do

An owner and an agent use `boldos` (`boldos schema verbs`); helperd calls the supervisor for them. The supervisor's own
commands are for development and for helperd: `daemon`, `status`, `reload`, `drain`, `undrain`, `shutdown`, `start`,
`stop`, `restart` and `responsible`. `run` and `finish` are internal: the generated scripts call them.
`bold-sup help` prints the usage. Most commands accept `--json`. A usage error exits 64.

## Build and install

`scripts/sup/install-boldos.sh` builds the supervisor and the vendored s6 binaries and installs them outside git:

```
~/.local/share/boldos/<id>/bin/bold    the supervisor binary (cargo builds it as bold-sup)
~/.local/share/boldos/<id>/s6/bin/     s6-supervise, s6-log, s6-fdholder-*, ...
~/.local/share/boldos/current -> <id>  flipped atomically
```

- The build is offline: `vendor/s6/build.sh`, then `cargo build --release --offline --locked -p boldos`.
- `<id>` is the short commit plus a hash of the build inputs. A reinstall of the same inputs does nothing.
- `--print-inputs` lists the build inputs. A copy of the repo that builds this must hold every path in that list.
- `--dest DIR` changes the destination. The script keeps the 3 newest versions.
- A running daemon keeps the binary it started with. To roll back, point `current` at an older version and restart
  the daemon.

The release pkg does not use this script. `scripts/release/build-pkg` copies the binary to `bin/bold-sup` of the
release, and the s6 binaries to `libexec/s6/bin`.

## The registry document

The supervisor reads the registry from `--registry-json <file>`. With no flag it reads `<sup>/registry.json`. It copies
the document it used to `<sup>/registry.json` when the two differ. If the load fails at start, it uses the previous copy,
so a broken edit does not take the tree down. If it fails at a `reload`, the reply is not ok and nothing changes. On the appliance, helperd writes the source file and then asks for `reload`.

A full disk does not stop the supervisor (`Daemon::install_rows`). At start it first gives its main ballast file back,
as at the critical band. A registry copy or a service directory that it cannot write is a log line, and it tries again
at each tick. A row that only the new document has waits for the copy. So does a row that would start in another way than
the old copy says (command, environment, folder, user, `disclaim`, kind, or a new or removed `ready`), unless it runs
already. A row that comes `after` one that waits is not started before it. `status --json` names in `daemon.notInstalled`
each thing that is not written or started, with its reason: the copy itself, and each row. A `reload` spends a piece of `keep.ballast` for
the copy (`docs/parts/guard.md`). If the copy still cannot be written, the reload is refused and nothing changes.

```json
{ "format": 1, "rows": [ { "id": "web", "...": "..." } ], "errors": ["web: a message"] }
```

- `format` must be `1`.
- `rows` is the array of rows. It is required.
- `errors` is optional: strings of the form `<id>: message`. The supervisor does not act on a row that an error names.
- The supervisor adds its own errors in the same form: a bad probe, `priority`, `limits`,
  `writeBudgetGbDay` or `pcontrolKill` is an error for that row.

A row id is a lower-case letter, then `a-z`, `0-9`, `.` or `-`, at most 64 bytes.

## Row fields

Only `id` is required. An absent field takes the default shown. The parser is `row_from` in `boldos/src/registry.rs`.
The guard fields (`rssCapMb`, `priority`, `limits`, `writeBudgetGbDay`, `pcontrolKill`) are explained in
`docs/parts/guard.md`. A test reads this table: keep one row for each field, in this form.

| Field | Type | Default | Meaning |
|---|---|---|---|
| `id` | string | none | The service id. |
| `tree` | string | `bold` | The tree the row belongs to. Each tree has its own supervisor. |
| `kind` | string | empty | `server` or `timer` (others are accepted). |
| `tier` | string | empty | A class name carried on the row. `core` servers start before the load gate. |
| `managed` | string | `launchd` | The supervisor acts only on `sup`. It leaves any other value alone. |
| `expect` | string | empty | `up`, or `retired` (a retired row is not live). |
| `outside` | string | none | A reason the service runs outside the supervisor. The supervisor does not act on it. |
| `label` | string | `{namespace}.{id}` | The launchd label. While launchd has it loaded, the supervisor does not start the row. |
| `port` | number | none | The TCP port the service listens on. |
| `bind` | string | `none` | The bind mode of that port. |
| `run` | string array | empty | The argv. A relative first item resolves against the root. A leading `~/` is the home directory. |
| `env` | object | empty | Environment. String values stay as they are; other values are written as JSON. |
| `cwd` | string | none | The working directory. |
| `after` | string array | empty | Ids that must be ready first. |
| `ready` | object | none | `{port, http?, host?, timeoutS?}`: `host` defaults to `127.0.0.1`, `timeoutS` (the wait) to 60. Or `{cmd, timeoutS?, everyS?}`: run every `everyS` (default 1) for 60 s; `timeoutS` (default 10) limits one run. After the wait either form runs every 10 s, or every `everyS` when that is longer. |
| `health` | object | none | A probe run while the row is up, in either form of `ready`. A tcp/http probe runs every 30 s, for 3 s at most; a cmd probe every `everyS` (default 30), never two at once. Absent: the `ready` probe when it is http. |
| `onDemand` | object | none | `{idleMin}`. The service starts on demand and stops after `idleMin` idle minutes. |
| `restart` | object | `{max:5, windowMin:10}` | `{max, windowMin, coolOffMin?}`. See "Backoff and holds". |
| `log` | object | `{capMb:64}` | `{capMb}`: the size cap of the s6 log. |
| `schedule` | object | none | `{every?, at?, jitterS?, catchUp?}`. `every` is in seconds. `at` is a list of `{Minute, Hour, Day, Weekday, Month}` slots. `jitterS` defaults to min(60, every/10). `catchUp` defaults to false. |
| `rssCapMb` | number | 75% of the Mac's memory | A cap in MB on the physical footprint of the row's whole process tree. Over it, the row restarts and the restart counts as a failure. |
| `priority` | string | `normal` | `control`, `critical`, `normal` or `background`. It sets the nice value, the disk I/O policy and the shed order. `control` is for BoldOS's own rows. `critical` is for a package app whose grant gives it; a catalogue row cannot use it. Any other value is an error for that row. |
| `limits` | object | `{nofile:4096, nproc:<the supervisor's limit - 256>}` | `{nofile?, nproc?}`: the child's file and process limits, each an integer from 16 to 1048576. |
| `writeBudgetGbDay` | number | 64 | The row's disk-write budget for each UTC day, in GB. |
| `pcontrolKill` | boolean | `false` | Start a `normal` row so that the kernel may kill its main process when swap runs low. `true` on a `critical` row is an error for that row. |
| `disclaim` | bool | false | Start the service as its own responsible process (macOS TCC). See "The `disclaim` row option". A row with `user` cannot set it. |
| `user` | number | none | The uid the row runs as, from 1 to 4294967294 (never root, never -1). Needs `group`. Only a root daemon can switch to it; any other runs only its own uid and gid. Every row of the apps tree has a pool user's. |
| `group` | number | none | The gid the row runs as, from 1 to 4294967294. Needs `user`. |
| `stopGraceS` | number | 30 | Seconds from the stop signal to SIGKILL. 0 means never SIGKILL. |

A cmd probe's first item resolves like `run[0]`. A malformed cmd probe is an error for that row: an empty or
non-string `cmd`, `cmd` with `port` or `http`, a `timeoutS` outside 0.1-3600, or an `everyS` outside 0.1-86400.

## Files and state

`<sup>` is `<state>/sup` for the `bold` tree, and `<state>/<tree>-sup` for another (the root tree's is
`/var/boldos-root/root-sup`). `boldos/src/ctx.rs` owns the layout.

| Path | Holds |
|---|---|
| `<sup>/sock` | The control socket, mode 0600. |
| `<sup>/registry.json` | The copy of the registry the supervisor last used. |
| `<sup>/state.json` | Rows stopped by request, the drain, the last runs of timers. |
| `<sup>/stops.log` | Stops and starts by request that `state.json` has not saved yet. |
| `<sup>/status.json` | The `status` document, refreshed on every tick. |
| `<sup>/scan/<id>/` | One generated s6 service directory for each row, with `log/` for its logger. |
| `<sup>/svc/<id>.*` | Small per-row records: pid, backoff, intent, last-used. |
| `<state>/logs/<id>/current` | The row's log from `s6-log`. One archived generation. |

## Limits and not verified

- Only the s6 backend exists. The `Keeper` trait allows another one; none is written.
- The supervisor's own messages and usage text still say `bold` where they mean `bold-sup`.
- If one supervisor of an adopted pair dies, the daemon cannot reuse the pipe. It restarts the pair: the service stops
  and starts once.
- The `stops.log` append is not synced. When that append fails too, a stop made while `state.json` cannot be saved
  is lost if the daemon restarts before a save works. This path is not verified on a full disk.
- `disclaim` uses a private macOS call. A macOS release can remove it.
- In the owner's session a `disclaim: true` row got its own identity, and macOS did not prompt for it. The row was
  denied. Measured on one Mac.
- The workstation's owner-mode supervisor did not run on a Mac.
- The vendored s6 needs the local skalibs patch on macOS. Any version change must pass `vendor/s6/qualify.sh`.
- The drop from root to a row's `user` is not verified on a Mac. The tests run as one uid that is not root, so they
  run a row and `drop-exec` as their own ids and check that other ids are refused (`boldos/tests/integration.sh`,
  scenario `ux`). The test Mac checks are in `docs/plans/2026-12-21-app-trust.md`.
- The supervisor crate forbids unsafe code (2026-12-20). Its system calls with no safe form are in `crates/bold-sys`.
  `docs/rust-quality.md` has the rule.

## Where the code is

| File | Owns |
|---|---|
| `boldos/src/main.rs` | The subcommands and the usage text. |
| `boldos/src/ctx.rs` | Flags, the root marker, the state root, the paths. |
| `boldos/src/registry.rs` | The registry parser, the row fields, the one rule. |
| `boldos/src/daemon.rs` | The long-lived daemon: ticks, the control socket, drain, stop, reload. |
| `boldos/src/client.rs` | The client commands (`status`, `start`, `stop`, `drain`, ...) and the check of the peer's pid. |
| `boldos/src/keeper.rs`, `s6.rs`, `svcdir.rs` | The s6 backend: spawn and adopt, the status and control files, the service dirs. |
| `boldos/src/run.rs`, `finish.rs`, `backoff.rs` | The run script, the finish script, the restart policy. |
| `boldos/src/plan.rs`, `schedule.rs`, `probe.rs` | Boot waves and the load gate, timers, probes. |
| `boldos/src/state.rs`, `verdict.rs` | The state files, the derived row state, the socket protocol. |
| `boldos/src/guard.rs` and the files it uses | The resource guard: `docs/parts/guard.md`. |
| `boldos/tests/integration.sh` | The integration scenarios. |
| `scripts/sup/install-boldos.sh` | The development install. |
| `vendor/s6/` | The pinned and patched s6 stack. |

History: `docs/history/architecture-v0.1.md` (section 7), `docs/history/rust-quality-2026-12.md`.
