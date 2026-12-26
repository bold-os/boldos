# VMs: two macOS slots per Mac, and the Linux VM engines

macOS runs at most two macOS guest VMs at once on one host. This is Apple's licence and kernel limit. Hosted apps
compete for them: Mes runs one in `tart`, and a build or test tool may run others with `tart run`.
BoldOS counts the two and gives them out. Design: `docs/plans/2026-12-18-hosted-apps.md`, "VM slots".

## `boldos vm run [--app ID] [--timeout 10m] [--link SOCKET] [--mem-mb N] -- CMD...`

`vm run` waits for a VM slot, then runs `CMD` in it. `CMD` starts the VM, for example `tart run --no-graphics <vm>`.
It works as `boldos slot run` does (`docs/parts/room.md`):

- **The lock.** A slot is a `flock(2)` on `vm-1` or `vm-2` in the slot directory. `CMD` inherits the locked
  descriptor and gets `BOLD_VM_SLOT=<slot>:<fd>`. `vm run` then becomes `CMD` (`exec`). The kernel frees the slot
  when the VM process exits, also after a crash or `kill -9`.
- **The holder.** After it takes the lock, `vm run` writes the pid, the uid, the command name (never a path or an
  argument), the start time and the app into the slot file.
- **Exit code.** The command's own code. 75 ("no VM slot") when no slot came before `--timeout` (default 10 m):
  nothing ran. A command that cannot start is 127 or 126. A wrong option is 64. A missing slot directory is 70.
- **The app.** `--app` names the app the VM is for. Without it, a supervisor row's app is used: the row id in
  `BOLD_SUP_ID` up to its first `-` (`mes-cell` is `mes`). An app id that has a `-` itself must use `--app`.
  With neither, the run is for no app and takes only open slots.
- **The link.** `--link <socket>` records the path of the runner's vsock socket in the holder file, as `link`. Tart
  makes `vsock-7484.sock` in the VM's folder with `--vsock-socket 7484`. The path must be absolute and plain: no `.`,
  `..` or empty part, no control character, at most 103 bytes (a macOS socket path holds 104). `vm run` only records
  it. It never opens it. A wrong path is a usage error (64). helperd uses it to talk to the guest
  (see "The guest link" below). No argument of the command is ever recorded.
- **The memory.** `--mem-mb N` (1 to 1048576; MB is 2^20 bytes, as tart's `--memory`) takes the slot only when `room`
  says N MB fits. `room` must say `OK` or `LOW-DISK`. The starts of the last 5 minutes (the `starts` file that
  `boldos slot run` also uses) plus N must fit in `room`'s memory headroom. A slot may be free and still not open:
  `vm run` waits as for a busy slot, says why on stderr, and exits 75 at `--timeout`. When `room` cannot be read, the
  memory does not fit. Guest RAM is committed for the guest's life, so the start is the cheap moment to say no. The
  start is recorded (size N) only after the slot lock is taken. The holder file also records `mem_mb`.
- `vm run` is a local command. It runs as the caller, never root. Only `--mem-mb` asks helperd, and only the
  read-only `room` verb, as `slot run` does.

## A VM row runs in the owner's session

A macOS guest cannot run under bold-sup. On 2026-12-18 on m6 (Apple M6, macOS 27.3), `tart create --from-ipsw`
failed with "The virtual machine failed to start" as `_boldsvc` and as root; the same command worked as the user
logged in at the console. Apple's Virtualization framework creates and starts a macOS VM only in that user's login
session.

So a package's VM row is its **session row** (`managed: "session"`, `docs/parts/apps.md`, "The session row"): the
app's LaunchAgent in `gui/<owner uid>`, which runs `boldos vm run --app <id> -- ...` as the owner. The slot works the
same way from there:

- The owner is in `_boldctl` (the pkg's postinstall adds them). The slot dir is `root:_boldctl` 0751 and the VM slot
  files `_boldsvc:_boldctl` 0660, so the owner can open, lock and write the holder into `vm-1` and `vm-2`.
- A LaunchAgent has no `BOLD_SUP_ID`, so the row names `--app` (Mes: `--app mes`), and its reserved slot opens for it.
- The VM's files are in a `needs.session_data` dir (Mes: `${data}/cell`, with `TART_HOME=${data}/cell/tart`): the
  owner's, 0700, with an inherited ACL entry so the app's `_boldsvc` rows can read and write there too.

The cost is in `docs/plans/2026-12-18-hosted-apps.md`, "The VM runs in the owner's session": the vendor's VM code
runs as the owner, and after a reboot it starts only once the owner is logged in, so the Mac must log the owner in
automatically (FileVault off, auto-login set by the owner). `boldos verify apps` says whether it does
(`<id>.session.autologin`).

## The rules

The rules are pure functions in `crates/bold-proto/src/vm.rs`.

- **Two slots.** `vm-1` and `vm-2`. A third is never made.
- **Reservations.** An installed app may reserve slots. helperd writes them to `vm-reserve.json` in the slot
  directory, for example `{"v":1,"reserve":[{"app":"mes","slots":1}]}`. Reservations never sum above 2.
- **Which slot.** Reserved slots go from the top down: the first app in the file gets slot 2, and slot 1 too when it
  reserves 2. The next app gets the next slot down. A reserved slot opens only for its app. An open slot opens for
  anyone. An app takes its own reserved slot first, so the open slot stays free for others.
- **Outside VMs count.** A VM started without `vm run` still uses one of Apple's two. Before a slot opens, `vm run`
  counts the running guests: the processes named `com.apple.Virtualization.VirtualMachine`, one for each VM. The
  guests that hold no slot are the running guests less the busy slots. A slot opens only when the free slots the
  caller may take outnumber them. So outside VMs fill the open slots first, and a reservation keeps its slot.
- If the process list cannot be read, outside VMs are not counted, with a warning. A bad `vm-reserve.json`
  reserves nothing, with a warning. The slots still work in both cases.

## `boldos vm [--json]`

Lists both slots: free, reserved for which app, or busy (pid, command name, app, since). A busy slot also shows its
link and `mem_mb` when `vm run` recorded them. It shows the guest's last report (`guest_level`, `still_hot`, `ts`,
`age_s`) when the lifeboat's `guests.json` is fresh (60 s) and names this holder by slot and pid
(`docs/parts/lifeboat.md`, "Guests"). With no such file, the report is absent. It also shows how many running VMs hold
no slot. A missing slot file shows as `missing`. `BOLD_TEST_GUESTS_FILE` names another `guests.json` (tests).

## Linux VM engines: OrbStack and Colima

Containers on a Mac run in one Linux VM. The engine decides how many cores and how much memory that VM may use.
OrbStack 2.2.3 gives it every core when no limit is set (seen, not in its docs). On a 10-core Mac on 2026-12-21, OrbStack
with no limit used 815% CPU in a stall of the whole Mac. So BoldOS reads the limits and says when one is wide.
`boldos vm` prints them, `boldos vm --json` has them in `engines`, and the `vm` module (`modules/vm`) puts them in
`boldos verify` through `boldos vm check`.

| Fact | OrbStack | Colima 0.6.0 or later (each profile) |
|---|---|---|
| Settings the owner saved | `~/.orbstack/vmconfig.json`: `cpu`, `memory_mib`. It seems to hold only what differs from the default | `<home>/<profile>/colima.yaml`: `cpu`, `memory` (GiB), `vmType` |
| Settings in force | Not recorded | `lima.yaml` in the instance folder: `cpus`, `memory`, `vmType` |
| Running | a process `OrbStack Helper` of the user | the pid in `ha.pid` is a `limactl` of the user |
| A restart is needed | the settings file is newer than `run/vmcontrol.sock`, which each start makes | the settings file is newer than `ha.pid`, and the cores or the memory differ |

`<home>` is `COLIMA_HOME`, else `~/.colima`, else `$XDG_CONFIG_HOME/colima`, else `~/.config/colima`. The instance folder
is `<home>/_lima/colima` for the profile `default` and `<home>/_lima/colima-<profile>` for another; `LIMA_HOME` replaces
`<home>/_lima`. Two files there look right and are not used for the limits in force:

- Colima's own `colima.yaml` in the instance folder. Colima writes it only after a start that succeeds, and it says `vz`
  also for a guest of another architecture, which runs in qemu.
- A difference between the saved and the running limits alone. `colima start --save-config=false` makes one on purpose.

What BoldOS does with them:

- **It warns** when fewer than 2 cores stay outside the VM (on a Mac with more than 4), when the VM may use more than
  half of the memory, and when a saved setting waits for a restart. The core and restart warnings name the commands.
  Every line is info: the limit is the owner's choice. A warning has severity low.
- **It changes nothing.** A new limit needs the engine to restart, and that stops every container.
- **It runs no `orb` or `colima` command**, because one may start a VM.
- **A Colima guest does not use a macOS slot.** With `vz` it is one of the `com.apple.Virtualization.VirtualMachine`
  processes that `vm run` counts. Apple's licence limits copies of macOS, not Linux guests. It is taken out of the count
  only while `vz.pid` holds the pid of the running `limactl`: Lima writes that file when the framework says the VM runs.
  Never more guests are taken out than run as the caller, and one look at the processes serves both counts. In
  `boldos vm --json`, `running_vms` is every guest and `macos_vms` is the count without them. OrbStack runs its VM in its
  own process, which was never counted.

Limits:

- Only the caller's engines are seen. In `boldos verify` that is the owner. A Colima that another user runs still counts
  as an outside guest.
- `COLIMA_HOME`, `LIMA_HOME` and `XDG_CONFIG_HOME` are not in the environment of a module script, nor normally of a
  LaunchAgent. There a Colima that uses them is not seen, and its guest still takes a slot in the count of `vm run`.
- When Lima dies by a signal, `vz.pid` may stay. The pid must still be a live `limactl`, so only a reused pid could
  mislead.
- OrbStack's default memory is not in its file, so it shows as `default`. The limits of single OrbStack machines
  (`machine.<name>.cpu`) are not read. OrbStack reads as waiting for a restart after any change of its settings, and its
  JSON limits are then null. OrbStack's SSH helper has the same process name, so a stopped OrbStack may read as running
  for a moment.
- Only plain `key: value` lines are read. A line edited by hand as `cpu : 4` reads as not set.
- Colima was checked against its source and test files, not against a running Colima VM. That the framework lets two
  macOS guests start beside a Linux one was not tested. OrbStack was checked against a running 2.2.3.
- Plain Lima, Docker Desktop, Podman and Apple `container` are not read.

## The guest link

helperd talks to each running guest. The guest side is `bold-guestlink` (`docs/parts/guestlink.md`). The host side is
`crates/bold-helperd/src/guestlink.rs`. Design: `docs/plans/2026-12-18-guest-lifeboat.md`, section 4.

**The cycle.** Every 10 s, helperd looks at the two slots. A slot is busy when another process holds its lock. For
each busy slot with a verified holder, helperd:

1. connects to the holder's `link` socket (one thread, a 6 s limit for the whole exchange, so a stuck connect does not
   stop the other slot),
2. sends one `HostHint` line,
3. reads one `GuestReport` line (at most 16 KiB),
4. writes `guests.json` (root, 0644, atomic) in the lifeboat's state folder, for all busy slots at once.

A holder with no `link` is still in the file, with `report: null`: the lifeboat needs its app and priority. A guest that
does not answer, answers late, answers with a bad line or with another `seq` gets `report: null`. With no busy slot,
helperd removes `guests.json`. An absent file is the lifeboat's "no information", the same as before the link, and an
idle Mac keeps no file that could age. A holder with no app is listed with `"app": null`. A file with the old name `-` still reads as no app.

**What helperd checks before it connects.** The holder file belongs to `_boldsvc`, so a row can write any text in it.
The path is a claim, not a fact. helperd refuses the link, logs it once, and does not connect, unless all of these hold:

- the slot is locked, and the holder pid is alive, runs as the uid in the file, is not root, and did not start after
  the slot was taken (a reused pid starts later);
- the path is absolute, and its real path (links in the folders resolved once) is at most 103 bytes;
- no folder above the socket is group or world writable, unless it has the sticky bit (as `/tmp`);
- the socket's own folder belongs to root or to the holder;
- the last part, by `lstat` with no follow, is a socket, and the holder owns it.

**What the hint says** (the mapping is `host_view` in `guestlink.rs`, from the host lifeboat's `status.json`):

| Host lifeboat | `host_level` | `host_mem` |
|---|---|---|
| swarm trigger `hot` | `overloaded` | from the level |
| swarm trigger `busy` | `busy` | from the level |
| swarm trigger `calm`, `null` (no window yet, or the swarm rule is off) | `calm` | from the level |
| level `normal` / `act` / `critical` | (the row above) | `normal` / `warn` / `critical` |
| no `status.json`, or one older than 90 s | `calm` | `normal` |

The swarm trigger is `status.json` `swarm_trigger`, the word the lifeboat keeps at each window from
`ladder::HostLoad`: `hot` is a load of `load_per_core` per core or more with the host busy at `busy_pct` or more,
and `busy` is a load of half that or more.

The last row is the neutral hint: the guest then acts as it always did. The hint still goes, so the report and a
shutdown request still work. `priority` is the app's grant: `package.priority` in its receipt (`background`, `normal`,
`critical`), `normal` when there is none. `request` is `shutdown` only when one was asked for (below), else `none`.
`ts` is the host's clock.

**The seq.** One counter for each slot, saved in `<state>/guestlink.json` (root, 0600) before the hint goes out. It
never goes down, also across holders and restarts of helperd. A report whose `seq` is not the hint's is refused. The
report's time in `guests.json` is the host's receive time, not the guest's clock: a wrong guest clock must not make a
good report read as stale.

### `boldos vm shutdown <slot>`

Asks the guest in slot 1 or 2 to stop itself. The verb is `vm.shutdown`, **Tier 2**: it stops a running VM, so it needs
a person or a delegate (`docs/parts/helperd.md`). The VM's own stop request is ignored by a macOS guest
(`docs/parts/guestlink.md`, "The shutdown"), so this is the clean way.

- helperd needs a verified holder with a `link`. Otherwise the verb fails with exit 5 and the reason.
- The ask is saved for that holder pid. The next hint to that guest has `request: shutdown`.
- The guest answers `started` or `refused`. `guests.json` then has `"shutdown": "started"` or `"refused"` (optional key;
  the lifeboat ignores it), and `boldos vm` prints `clean shutdown asked: started`. Until then it says `pending`.
- Only one hint carries the request. Later hints say `none`, and the answer stays in the file while the same holder
  runs. An ask that no guest answers in 60 s is dropped, and so is an ask for a holder that has gone.
- The guest runs `/sbin/shutdown -h +0`. When the VM process ends, the kernel frees the slot.

## Files

helperd makes the files at each start, beside the heavy-job slots (`prepare_slots` in
`crates/bold-helperd/src/admit.rs`).

- `vm-1` and `vm-2`: owner `_boldsvc`, group `_boldctl`, mode 0660. Supervisor rows run as `_boldsvc`, which is not in
  `_boldctl`. So both the rows and the owner can lock them. An existing file is never truncated.
- The slot directory is root:`_boldctl` 0751. The search bit for others lets `_boldsvc` reach the VM files by name.
  It lists nothing, and the heavy-job slot files stay closed to it.
- `<state>/guestlink.json`: root, 0600. The seq of each slot and the clean shutdown that was asked for (the guest link).
- `vm-reserve.json`: root, 0644, replaced whole. It comes from the `vm_reserve` number in each app receipt
  (`<state>/receipts/app-<id>.json`). An ask that would reserve more than two slots is left out and logged.
- `BOLD_TEST_SLOT_DIR` names another directory, and `BOLD_TEST_VM_GUESTS=<n>` replaces the count of running guests
  (tests).

## Guest network: `needs.vms.net`

A package app may ask that its VMs be isolated on vmnet's shared network: `"vms": {"macos": 1, "net": {"isolate":
true, "host_ports": [8495]}}`, with `vm_net: true` in its grant (`docs/parts/apps.md`, "Package apps"). BoldOS then
owns one pf anchor for every app that asks.

**What a guest may reach.** The internet, and DHCP and DNS on the gateway (the host's address on the network). Of
the host, only the `host_ports` that the apps ask for, on the gateway address. Not the private ranges (10/8,
172.16/12, 192.168/16), the tailnet's CGNAT range (100.64/10), link-local, loopback, multicast, or reserved
addresses. No IPv6 on vmnet's bridges (`bridge100` to `bridge131`), but neighbour discovery. The host may still open
TCP connections to a guest (the replies pass by state).

**The network.** helperd reads `Shared_Net_Address` and `Shared_Net_Mask` from vmnet's preferences
(`/Library/Preferences/SystemConfiguration/com.apple.vmnet.plist`). With none, it uses vmnet's default,
`192.168.64.0/24` with the host at `.1`. A mask other than /24 is refused.

**How it loads.** The rules are pure text (`crates/bold-proto/src/vmnet.rs`, unit-tested, and parsed by a real
`pfctl -n` in a test). helperd writes them to `<state>/pf/vm-net.conf` (root, 0644) and loads them with `pfctl -a
com.apple/250.co.boldos.vmnet -f <file>`. The stock `/etc/pf.conf` evaluates `anchor "com.apple/*"`, so no edit of
`pf.conf` is needed. If pf is off, helperd turns it on with `pfctl -E` and keeps the token in
`<state>/pf/enable-token`.

**When it changes.** At each install of an app that asks, at each remove, and at each start of helperd. pf forgets an
anchor's rules at boot. helperd is a LaunchDaemon that starts at boot, so its start loads the anchor again: no other
daemon is needed. When no app asks any more, helperd flushes the anchor, releases its token (`pfctl -X`), and deletes
the file.

**Verify.** `<id>.vm_net` is green when pf is on and `pfctl -a <anchor> -sr` shows the deny block and one pass for
each host port.

**What it does not do.** A guest may reach every port of any public address, also a public address that the host itself has. The
host may open any TCP port of a guest. The rules name no interface, so they do not stop a LAN host that poses as a guest.

## Limits and not verified

- Nothing sends `request: shed` automatically (decided 2026-12-19). `host_mem` `warn` or `critical` has the same effect
  in the guest, so a shed request would add nothing. A clean shutdown stays the Tier 2 `vm.shutdown`.
- Not run on a real BoldOS install or with a real VM. The unit and CLI tests pass on a development Mac.
- Not verified: `--link` and `--mem-mb` with a real tart VM and a real `room` answer. The tests use a fake helper. The
  headroom is `room`'s estimate, not a reservation. helperd reads the link now (the guest link, above) and checks the
  socket's owner and folders first, because a holder could put a path of its choosing in the file.
- Not verified: `boldos vm run` from the owner's LaunchAgent with a real slot dir (the owner's group access to the
  slot files is by the modes above, not run), and tart under the session row.
- The limit is cooperative. A VM started without `vm run` is counted, but not queued.
- The count is every Virtualization.framework guest except the caller's own Colima guests ("Linux VM engines"). Another
  Linux guest, such as one from `tart`, counts too, though Apple's limit is for macOS.
- `vm-reserve.json` is written at helperd's start only. An install or remove does not rewrite it yet.
- Not built: mapping a runner's own exit code for Apple's VM limit to "no VM slot". `vm run` execs the command, so the
  command's own code is the exit code.
- A `vm run` inside a held VM slot waits for a second slot. There is no nested pass-through as `slot` has.
- The guest network is tested with a fake `pfctl`. Not verified: the anchor in force with a running guest, the
  probe from inside a guest, and the reload after a reboot.
- A guest network isolates every guest on vmnet's shared network, also the owner's own VMs on that Mac.
- The hub of an app must listen where a guest can reach it. A listener on `127.0.0.1` is not reachable from a guest
  through `host_ports`.

- The guest link ran only against `bold-guestlink --test-unix` on a Unix socket, with the test process as the holder
  (`crates/bold-helperd/tests/guestlink.rs`). It did not run with a real VM, tart's `vsock-7484.sock`, or a real
  guest's vsock listener. Whether tart's socket passes our two lines through plain is not verified.
- The holder's identity is its pid, its uid and "not started after the slot was taken". The holder file records no start
  time, so a pid that is reused by a process of the same uid that started before the slot was taken is not caught. The
  slot lock is the stronger proof: the slot is busy only while a process holds it.
- A connect has no timer of its own. helperd runs each exchange on its own thread and gives up after 6 s. A connect that
  never returns leaves one thread, and that slot is skipped until it ends. A Unix connect to a full socket is expected to
  fail at once on macOS. That is not verified.
- The checks run before the connect, not at it. The socket's folder is not group or world writable and belongs to the
  holder or root, so only they could swap the socket in that gap. A holder can swap its own socket: that is its right.
- `host_level` follows the swarm rule's trigger at the lifeboat's last window (changed 2026-12-19; it was a mapping of
  the lifeboat's level, its `demoted` count and its overload window). The table was not measured on a loaded host. With
  the swarm rule off, `host_level` is always `calm`, and only `host_mem` moves.
- `vm.shutdown` was not run with a real guest. The shutdown command in the guest is a stand-in in the test.
- The seq file is read and written once or twice in each cycle (every 10 s while a guest runs). That is a small write
  on a quiet Mac. It is not measured.

## Where the code is

- `crates/bold-proto/src/vm.rs`: the slot names, the reservation file, the rules.
- `crates/bold-proto/src/vmengine.rs`: the engines' settings, the warnings, the count without Linux guests.
  `crates/boldos-cli/src/vm_engines.rs`: finding them, and `boldos vm check`. `modules/vm`: the module.
- `crates/boldos-cli/src/vm.rs`: `boldos vm` and `boldos vm run`. `crates/boldos-cli/src/admit.rs`: `memory_gate`.
- `crates/bold-lifeboat-contract/src/guests.rs`: the `guests.json` format that `boldos vm` and the lifeboat read.
- `crates/bold-helperd/src/guestlink.rs`: the poller, the holder and socket checks, the host mapping, `vm.shutdown`.
  `crates/bold-helperd/tests/guestlink.rs`: the cycle against the real guest daemon on a Unix socket.
- `crates/bold-helperd/src/admit.rs`: `prepare_slots()` and `write_vm_reserve()`.
- `crates/bold-proto/src/vmnet.rs`: the guest network anchor's text, and the check of `pfctl -sr`.
- `crates/bold-helperd/src/pkgneeds.rs`: writing, loading and flushing the anchor, and its verify line.
