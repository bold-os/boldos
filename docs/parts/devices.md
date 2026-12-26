# Test phones for agent jobs (`boldos device`)

Agents that test an app on a real iPhone need a phone that is ready. Getting it ready is slow and it costs the owner a
tap. On a phone with a passcode, every new test runner (WebDriverAgent, WDA) asks for the passcode on the phone. So
BoldOS keeps one runner alive on each USB test phone, and lends the phone to one job at a time by **lease**. A job
asks for a phone, drives it, and gives it back. `boldos device` runs as the owner, never as root and never through
helperd, because the phone tools talk to the owner's USB.

It is a port of an older test rig, for any number of phones. Its rules were
learned on a real phone and they are unchanged.

## The floor: an enrolled phone only

BoldOS acts only on a phone that the owner **enrolled** by its UDID. A phone on USB that nobody enrolled is listed by
its UDID and nothing else: BoldOS does not read, pair or start anything on it. BoldOS signals only a process that it
started (or adopted by its exact argv) and that still has the same pid, start time, user and argv. Enrolling,
forgetting, lending and stopping a phone are the owner's commands: `enroll`, `forget`, `lend` and `reclaim` exit 4 for
an agent (`BOLD_CALLER=mcp`).

BoldOS does not build or sign the runner. That needs the owner's Apple team. The owner gives the bundle id of the
signed runner (`--runner`), and optionally the `.ipa` (`--ipa`), which the daemon installs when the phone lacks it.

## The daemon: `boldos device serve [--state DIR] [--notify CMD...]`

One long-lived program. It listens on `<state>/ctl.sock` (mode 0600, in a folder of mode 0700) and keeps each
phone ready. Run it as a row of the owner's supervisor tree. A second `serve` on the same folder exits 5 (a kernel
lock, `serve.lock`, that goes with the process).

The state folder is `--state`, else `BOLD_DEVICE_STATE`, else `~/Library/Application Support/BoldOS/devices`. The
socket path must be shorter than 100 bytes (macOS allows 103).

Tools are detected, not shipped: `pymobiledevice3` (`pipx install pymobiledevice3`), and `idevice_id`, `ideviceinfo`,
`idevicedevmodectl` and `iproxy` (`brew install libimobiledevice libusbmuxd`). `--pmd`, `--iproxy` and
`--idevice-id` name a tool by path (a named path that is not an executable file means "missing"). Otherwise: `PATH`,
then `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`. A missing tool shows in `boldos device` with its install
hint. It never stops the daemon. A tool that is installed while the daemon runs is found without a restart.

### The rules (from the Mes rig)

- **Keep one runner alive. Almost never start a new one.** The runner runs in its own process group and outlives the
  daemon. The next daemon adopts it. No lease stops it.
- **Replace a runner only when its process is gone, or WDA has been silent for 10 min and 5 probes after a restart of the
  port forward.** The probe is `GET /status` every 30 s. After 2 misses the daemon restarts the forward.
- **Never probe WDA before the runner's `testCaseDidStart` log line.** A request sent during the start hung every later
  request until the runner restarted (2026-11-07). An adopted runner is probed at once, and is never killed for a log
  line that was written before the adoption.
- **A runner that ends is started again after a backoff** (5 s, doubling to 300 s), after its log is read for a refusal.
  A start that shows no `testCaseDidStart` in 180 s is killed and retried. One that shows it, but whose WDA does not answer
  in 180 s, goes to `ready` with one failed probe, as a silent adopted runner does: the wedge rule then decides.
- **A refused start is not retried in a loop.** The refusal (`initializationForUITestingDidFailWithError`, about 60 s
  after the start) means the passcode prompt timed out, or Settings, Developer, Enable UI Automation is off. Only a
  person can fix either, and each retry raises the prompt again. So the rung is `refused`, the daemon tries again once
  an hour, and `boldos device up NAME` tries now.
- **Each loss of a ready runner is one line in the log** (`lost the runner: ...`): the lease holder; whether the phone
  is locked (a `developer dvt proclist` that iOS refuses as above); whether it rebooted (lockdown `BootSessionID`); and
  the new `SpringBoard` and `JetsamEvent` crash reports (`crash ls`) since the runner became ready.
- **A `bench` or `capture` lease stops the health probes** for that phone. A USB screen capture can drop the tunnel and
  end the runner. The wedge clock restarts after such a lease.
- **The phone must not lock** (Auto-Lock: Never). A passcode lock ends the runner's approval. Nothing here locks it.
- The developer disk image is mounted before each start (`pymobiledevice3 mounter auto-mount`).
- The log of a start is read only from the byte where that start began.

A stop of the daemon (SIGTERM or SIGINT) saves its state and exits 0. **The runners and the forwards keep running.**

### Adoption

The daemon records each runner and forward that it starts in `<state>/<name>/rig.json`: pid, start time and argv. At
the next start it adopts a recorded process whose start time, user and argv still match. It also adopts a process of its own
user whose argv is exactly `pymobiledevice3 developer dvt xcuitest <runner> --udid <udid>`, with or without the
two `--env` words that this version starts it with (or `iproxy <port>:8100 -u <udid>`): at `enroll`, at each `up`, and before each start, so it never starts a second runner. That
is how the runner of an older rig moves to BoldOS without a passcode prompt. A script shows as
`<interpreter> <script> <args>`: the interpreter must be Python or a shell. No other process is touched. There is no
`pgrep`: a pattern also matches a shell that only quotes it, and an app row runs with process info denied.

## The ladder: what a phone needs, in order

`boldos device` gives each phone one **rung**, the first one it fails. For a rung that needs a person, there is one
plain line that says what to do.

| Rung | Test | What the person does |
|---|---|---|
| `unplugged` | the UDID is not in `idevice_id -l` | Plug the phone into this Mac by USB. |
| `unpaired` | lockdown says `Invalid HostID` | Unlock the phone and tap Trust. |
| `devmode-off` | `idevicedevmodectl list` says disabled | Settings, Privacy & Security, Developer Mode, On, then restart and confirm. |
| `no-runner` | the runner bundle is not installed and there is no `--ipa` | Install the signed runner (or enroll with `--ipa`). |
| `starting` | the runner started, and WDA does not answer yet | nothing |
| `refused` | the start was refused | With `--passcode`: unlock, run `boldos device up NAME`, type the passcode at the prompt within 60 s. Else: turn on UI Automation. |
| `locked` | the start ended with `InvalidService`, or the DTX handshake timed out: iOS keeps the developer service shut. Retried with the same backoff as `waiting`. | Unlock the phone. With `--passcode`: then run `boldos device up NAME` and type the passcode at the prompt within 60 s. |
| `waiting` | the runner ended, or the phone was just plugged in: the next start is in its backoff | nothing |
| `stopped` | `boldos device down NAME --force` | Run `boldos device up NAME`. |
| `ready` | `GET /status` says `ready: true` | nothing |

The checks are lazy and in order: a phone that is not plugged in is never asked about its pairing. A check that fails in
a way that says nothing about the phone (a tool that crashed) never blocks the next one: the start itself then tells.
A phone in `unpaired`, `devmode-off` or `no-runner` is looked at again every 60 s, `unplugged` every tick (15 s). A phone
that is plugged in again waits 5 s before its start.

**Telling a person: `--notify CMD...`.** `serve --notify CMD ARG...` takes the rest of the words as a command. The daemon
runs it without a shell, with one JSON object on stdin, `{"device","rung","human","at"}`, when a phone has held a rung
that has a line for a person for 30 s, and when the phone is `ready` again after such a notice. A phone and rung send
at most one notice a day. The hook has 30 s to end. BoldOS knows no task tracker: the owner's hook files the card. With no
hook, the line is in `boldos device` only.

## Leases

A lease is cooperative. WDA listens on a loopback port, and a process that does not lease can still reach it.

- One holder for each phone, in every mode.
- **Modes** say what the daemon stops doing for that phone:
  - `wda`: drive the phone through WDA. The phone must be `ready`. The grant has the WDA session id.
  - `bench`: a performance run. No health probes. Needs no `ready`. Served before the other modes.
  - `inspector`: Web Inspector. Needs no `ready`. The grant has the session id.
  - `capture`: a USB screen capture. No health probes. Needs no `ready`.
- **A selector** is phone names with commas (`mini,spare`), or `any`.
- **The queue is one list with the `bench` waiters first.** A waiter gets the first phone in its selector that is free and
  that it can use. A waiter that gets nothing holds back the free phones of its selector, so a later waiter cannot take
  them first. A waiter never blocks a phone that it cannot use.
- **A `wda` waiter whose phones are all in a dead rung** (`unplugged`, `unpaired`, `devmode-off`, `no-runner`,
  `refused`, `locked`, `stopped`) is answered at once with exit 5 and the words for a person. It does not wait an hour.
- **No `capture` lease on a phone with a passcode** (exit 4, and `any` never gives it one): a USB capture ends the
  runner, and a new one costs a person at the phone.
- **TTL:** 20 min by default, 30 s at least, 6 h at most. `renew` extends it, and without `--ttl` it never makes a
  lease shorter. The wait is at most 1 h. The TTL starts when the phone is prepared (its WDA session, Auto-Lock).
- A holder whose pid died, or whose TTL passed, is reaped before every grant and every renew. A pid is the same process
  only when its start time matches.
- **A waiter whose connection closes leaves the queue.** A grant that comes after its client left is given back at once.
- The holders are saved in `<state>/leases.json`, so a restart of the daemon keeps them. The queue is not saved: a
  waiter asks again.
- **One WDA session for each phone.** The daemon keeps one (`shouldWaitForQuiescence: false`, then the settings
  `waitForIdleTimeout: 0` and `animationCoolOffTimeout: 0`). A `wda` or `inspector` grant gives its id, checked live first.
  A daemon that starts during a lease makes no new one: the live session may be the job's own.

## A personal phone: `lend` and `reclaim`

A test phone is the lab's. A **personal phone** is the owner's own iPhone, enrolled with `--personal --home BUNDLE`. The
owner lends it with `boldos device lend NAME`, usually from a button in the home app, and types the passcode once. It is
lent until the owner takes it back or it leaves. Why it works this way, with the measurements:
`docs/plans/2026-12-21-personal-phone.md`.

- **Not lent means untouched.** The daemon looks for its UDID in `idevice_id -l`, and nothing else. A lease is refused at
  once (exit 5) with the line for a person. `up` and `down` exit 64 and name the two commands.
- **`any` never picks it.** A job names it. The grant has `personal: true` and `apps`.
- **One runner start for each `lend`**, so one passcode entry. A refusal or a dead runner ends the session. The wedge
  rule restarts the forward, never the runner. A daemon restart keeps the session and adopts the runner.
- **`lend` and `reclaim` answer at once.** They change the session; a second thread of the daemon does the work.
  `reclaim` ends the lease, then Auto-Lock is put back, and the runner and the forward are stopped. A `lend` while the
  last session is still `ending` exits 5.
- **Auto-Lock is Never only while jobs need it.** The first lease drives the Settings app: the checked value is saved on
  disk, then Never is chosen, the list is left by its Back button and the value is read back. iOS saves the choice only
  when the list is left: closing Settings on the list keeps the old value, whatever the checkmark showed. 10 min after the last lease, and at the end of the session, the value is put
  back and read back. If the Settings app cannot be driven, nothing is changed and the lease is refused with the reason. A
  value that the owner changed meanwhile stays.
- **The session checks run every 5 s**, through WDA: off power, unplugged or locked ends the session. With no lease, another
  app in front for 2 checks ends it (`owner-using`). With a lease, an app outside `--apps` in front for 2 checks ends the
  lease, and the home app comes back. The home app and SpringBoard are always allowed. The fence is checked after the fact. It
  is not a wall. A reading that fails ends nothing. A `bench` lease stops these checks except the USB one.
- **WDA is not open to the network.** It has no password, and by default the whole Wi-Fi network reaches two ports of it:
  the control port (8100) and the live screen (MJPEG, 9100). BoldOS starts each runner with `USE_IP=127.0.0.1`, which
  keeps the control port on the phone's loopback, where the USB forward reaches it. `USE_IP` does not cover the live
  screen, so that one gets the number of the control port (`MJPEG_SERVER_PORT=8100`): the port is taken, and WDA goes on
  without it. A runner from an older version is open. A personal phone never keeps one: it is ended. A test phone with no
  passcode gets a new runner as soon as it is free. One with a passcode keeps it, and the status says `network_open: true`
  until its next start.
- **At the end of a session WDA is asked to end** (`/wda/shutdown`), then the runner is stopped. If the phone is already
  unplugged, WDA goes on for up to a minute.
- **A `capture` lease is refused** (exit 4), as on any phone with a passcode.
- **If WDA is gone and Auto-Lock is still Never**, the home app is opened with `pymobiledevice3 developer dvt launch`,
  `autolock_pending` is true, and the next session puts the value back at its start.

`boldos device --json` has `personal` for each phone: null for a test phone, else

```json
{"state": "off|starting|lent|ending|ended", "since": "RFC 3339 or null", "why": "text or null",
 "autolock_pending": false, "ends_at": "RFC 3339 or null"}
```

`why` is `reclaimed`, `unplugged`, `off-power`, `owner-using`, `locked`, `refused`, `runner-died`, `time-up` (12 h) or
`failed` (`last_error` has the detail). The hook runs at each end except `reclaimed`, and each time Auto-Lock could not be put
back, also after `reclaimed`. Its JSON has the usual keys and `personal`, `why` and `autolock_pending`. `why` is null when
the session goes on. The ladder's notices are not sent for a personal phone.

## Commands

| Command | What it does |
|---|---|
| `boldos device [--json]` | Each enrolled phone (rung, the line for a person, WDA URL, runner pid, holder), the queue, the UDIDs on USB that nobody enrolled, and the missing tools. A lease token is never shown. |
| `boldos device enroll UDID --name N [--port P] [--runner ID] [--ipa FILE] [--passcode] [--tag T]...` | Owner only. The name is `[a-z0-9-]`, 1 to 24, unique. The default runner is `com.facebook.WebDriverAgentRunner.xctrunner`. The default port is the first free port from 18110. An explicit port is kept as given, so a live forward keeps its clients. |
| `boldos device enroll UDID --name N --personal --home BUNDLE [--apps B1,B2,...] ...` | Owner only. A personal phone (above). `--personal` implies `--passcode`. `--apps` is the fence. |
| `boldos device lend NAME [--json]` and `reclaim NAME [--json]` | Owner only, for a personal phone (64 for a test phone). Exit 0 with `changed: false` when there is nothing to do. |
| `boldos device forget NAME` | Owner only. Ends its lease, stops the runner and the forward that BoldOS verifies, removes the record. The logs stay. A personal phone with a session exits 5: `reclaim` it first. One whose Auto-Lock value still waits to be put back exits 5 too: `lend` and `reclaim` it. For a phone that is gone, delete its `personal.json` and start the daemon again. |
| `boldos device up NAME` | Leave `stopped`, `refused` or a ladder rung and start now. On a phone with a passcode this raises the prompt. |
| `boldos device down NAME --force` | Stop the runner. The forward stays. Without `--force` it exits 4: the next start costs a passcode. |
| `boldos device lease SEL --mode M [--wait 10m] [--ttl 20m] [--owner TEXT] [--pid N] [--json]` | Wait for a grant. Prints the grant and the token. |
| `boldos device renew TOKEN [--ttl 20m]` and `release TOKEN` | |
| `boldos device with SEL --mode M [--wait] [--ttl] [--owner] -- CMD...` | Lease bound to its own pid, renewed every third of the TTL, CMD in its own process group with the variables below, release after. |
| `boldos device serve ...` | The daemon. |

`with` is modelled on `sim run`. The exit code is the command's, or 128 + n when signal n stopped it or the command. The
lease is released after a failure, Ctrl-C, TERM or HUP. If the daemon says the lease is gone (its TTL passed, or the phone
was forgotten), `with` stops the command's group and exits 5.

**The grant** (`data` of the envelope, and the variables of `with`):

| JSON | Variable | Example |
|---|---|---|
| `token` | `BOLD_DEVICE_LEASE` | random, URL-safe |
| `device` | `BOLD_DEVICE` | `mini` |
| `udid` | `BOLD_DEVICE_UDID` | the USB UDID |
| `mode` | `BOLD_DEVICE_MODE` | `wda` |
| `wda` | `BOLD_DEVICE_WDA` | `http://127.0.0.1:18101` |
| `session_id` | `BOLD_DEVICE_SESSION` | the WDA session, or empty |
| `expires_at` | | RFC 3339, UTC |
| `owner` | | the `--owner` text, at most 80 bytes |
| `personal`, `apps` | | only on a personal phone: `true`, and the fence |

**Exit codes** (the BoldOS table): 0 granted or done. 5 not now: not granted within `--wait`, or every phone in the
selector is in a dead rung for a `wda` lease (`data` has the status), or `with` lost its lease. 4 an owner-only
command from MCP, `down` without `--force`, or a `capture` lease on a phone with a passcode. 6 the daemon does not run (the socket does not answer). 64 usage. 70
internal. `with` adds the command's own code and 128 + n.

**MCP:** one tier 0 read tool, `device` (the status). Leases are CLI only: an MCP call cannot hold a lease across
calls in a way that a crash frees.

The CLI talks to the daemon over the socket: one JSON request line and one JSON reply line. An `acquire` reply may take
as long as `--wait`. Apps and agents use the CLI and never the socket.

## Files

- `<state>/devices.json`: the enrolled phones, written only by the daemon. When the daemon cannot read it at its start, it
  says so, and it does not write it: `enroll` and `forget` are refused until the file is fixed or removed.
- `<state>/leases.json`: the holders.
- `<state>/<name>/rig.json`: the rung (kept only for `stopped` and `refused`), the retry time, the backoff, the start count,
  the runner and forward records.
- `<state>/<name>/personal.json`: the session of a personal phone, and the Auto-Lock value to put back. Written before the
  change.
- `<state>/<name>/wda.log` and `iproxy.log`: the output of the runner and the forward. Over 8 MB a file is copied to
  `<file>.1` and emptied, but not during a start.
- `<state>/ctl.sock`, `<state>/serve.lock`.

## Limits and not verified

- **No real phone was used to build this.** The tests use fake `idevice_id`, `ideviceinfo`, `idevicedevmodectl`, `iproxy`
  and `pymobiledevice3` (shell scripts) and a fake WDA on a loopback port. What they check: the control flow, the
  adoption by argv, the lease rules, the exit codes. What they cannot check: the real tools' output formats, the real
  log lines, or a real passcode prompt. The log markers and the output checks (`Invalid HostID`, `enabled` or `disabled`,
  the JSON of `apps list`) come from the Mes rig and from its notes on the real phones. Check them on the first real run.
- Not verified: that a real `pymobiledevice3` process shows its argv as `<python> <script> developer dvt xcuitest ...`
  on the owner's Mac for every install method (pipx, a venv, a framework Python). The adoption accepts an interpreter whose
  name starts with `python` (any case) or a shell. If an install shows another form, the runner is not adopted, and
  the next start raises a passcode prompt.
- Not verified: `pymobiledevice3 apps install` and the install path on a real phone (the tests use a fake).
- The wedge rule (10 min and 5 probes) and the backoff are tested as pure functions with fake time (`bold-proto`), not
  end to end: a test that waits 10 min is not useful.
- The tick is 15 s. A phone whose runner was adopted shows `starting` until the daemon's first step, which runs at once.
- A step runs one phone at a time. A slow tool (a 120 s disk image mount, a 300 s install) holds the other phones' steps
  and the owner's `enroll`, `forget`, `up` and `down`. The lease calls and `status` do not wait for it, and they use what
  the last step published.
- A lease is cooperative (see above). A proxy that makes the WDA port answer only the holder is not built.
- The daemon's SIGTERM is checked every 20 ms between connections. A step in a slow tool delays the save, so the last
  save of a phone can be one step old.
- Not verified on a locked real phone: that `developer dvt proclist` is refused the way a runner start is. The two error
  words come from one real night (2026-12-22); whether something else than a lock can give them is not known.
- **A personal phone was not tried on a real iPhone yet**, only the Settings driver (iOS 27, 2026-12-22). The tests use a
  fake WDA with a fake Settings app. The driver is written against English labels. In Low Power Mode iOS fixes Auto-Lock at 30 seconds: then a lease is refused.
- Not verified: what `batteryInfo` says at the charge limit.
- Work on a personal phone also holds the other phones' steps: at most 60 s in the Settings app, and 20 s for a check.
- Not in this version: the appliance row and a module with verify lines, a native port forward in place of `iproxy`,
  Wi-Fi and Android phones, building and signing the runner, a dashboard page, leases from another Mac.

## Where the code is

- `crates/bold-proto/src/device.rs`: the records, the ladder, the log classifier, the backoff, the wedge rule, the
  lease queue, `argv_is`. Pure: the clock and the tool output come in. The tests of the Mes rig are ported here.
- `crates/boldos-cli/src/device.rs`: the commands, `with`, the text view, the `device` verb's reader.
- `crates/boldos-cli/src/device/daemon.rs`: the socket and the operations.
- `crates/boldos-cli/src/device/board.rs`: the published views, the lease queue and its pump, the sessions, the timings
  (`BOLD_TEST_DEVICE_TIMING` scales them for tests only).
- `crates/boldos-cli/src/device/engine.rs`: the keepalive of each phone.
- `crates/boldos-cli/src/device/tools.rs`: tool detection, the recorded processes, WDA over loopback HTTP.
- A personal phone: `crates/bold-proto/src/device/personal.rs` (the session, the fence, the Auto-Lock record: pure),
  `crates/boldos-cli/src/device/personal.rs` (the daemon's side) and `autolock.rs` (the Settings driver; its ignored test
  drives a real phone).
- Tests: `crates/boldos-cli/tests/device.rs`.
- Plan and decisions: `docs/plans/2026-12-21-devices.md`, `docs/plans/2026-12-21-personal-phone.md`.
