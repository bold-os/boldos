# Battery (`boldos battery`)

A MacBook that is always plugged in and runs as a server should rest near 80%, not at 100%. BoldOS tries to hold the charge
at a limit. No run on a real MacBook has shown that it works yet (see "Limits and not verified"). It does this on a laptop only, and only when the owner says the MacBook stays plugged in:
`boldos prefs set laptop.use stationary` (or the setup question, "Does this MacBook stay plugged in (a server), or travel
with you?"). A MacBook with `laptop.use` `auto` (the default) is portable, so nothing holds its charge and the
battery module does not apply. A desktop ignores it. The default limit is 80%.

```sh
boldos battery            # the charge, why it charges or not, the method, any other controller, Apple's own limit
boldos battery --json     # the same, as one envelope
boldos battery run --once # one pass; as a normal user it only prints what it would do, and writes nothing
boldos prefs set battery.limit 85     # off, or 50 to 100 (default 80)
boldos prefs set battery.sail 5       # the sailing band: charging resumes this many points below the limit (1 to 20)
boldos prefs set battery.max-temp 40  # charging pauses above this battery temperature in C (30 to 50)
```

`boldos battery` is a CLI-local verb that only reads (`Surfaces::local`). `boldos mcp` has it as the read tool `battery`
at Tier 0. `boldos battery run` is a CLI-local command and not a tool.

## The one rule: charging on or off, nothing else

BoldOS's battery feature **never changes sleep, power assertions, pmset or discharge**. It only turns charging on or off.
Why: a tool that also manages sleep and discharge can put an always-on Mac to sleep although `SleepDisabled 1` is set (seen
once, for 56 minutes). The adapter and discharge keys (`CH0I`, `CH0J`, `CHIE`) are never read
or written. The battery never discharges because of BoldOS while the Mac is plugged in. (On the native family macOS holds
the limit and may drain toward it itself: see "The native family".)

## The parts

- `bold-power charge ...` (`tools/bold-power`, Swift, no dependency): `status` (JSON, reads only, no root), `set on|off`,
  `set-window <lower> <upper>`, `set-limit <n>` and `release` (root). Exit codes: 64 usage, 65 not root, 66 keys absent
  or no native limit, 67 write refused (not privileged, or the read-back differs), 68 wrong family for the command.
- `boldos battery run` (`crates/boldos-cli/src/battery.rs`): the controller. A **row of the root supervisor tree**
  (`co.boldos.rootsupd`, `docs/parts/supervisor.md`, "The root tree"), id `battery`, written by the `battery` module's
  `apply` as a registry fragment. The SMC charge keys need root, and the main tree runs as `_boldsvc`. Before 2026-12-18
  the module wrote its own LaunchDaemon, `co.boldos.battery`, because no root tree existed. helperd removes that
  leftover once the new release runs (`rootsup::retire_old_battery`): it first records `laptop.use stationary` (that Mac
  ran the limit), boots the daemon out (charging goes on), and says to run `boldos module repair battery`. The pkg update
  itself leaves the daemon alone, so a rolled-back update keeps what its old release needs.
- `modules/battery` (laptop only): see "The module".

## The key families

The family is chosen by capability, never by the macOS version alone. Order: `bf*`, `CHTE`, `CH0B`+`CH0C` (the SMC
families, by which keys exist), then `native` when no SMC family is usable and PowerUI says it supports the manual limit.
The key facts are from batt's `docs/compatibility.md` (GPL-2.0, read for facts, no code copied). The native family is
BoldOS's own code: see "The native family".

| Family | Keys | How the controller uses it |
|---|---|---|
| firmware window (macOS 27 beta 1 to 3 firmware) | `bfF0` activate, `bfD0` upper, `bfE0` lower | Writes the window (limit minus sail, limit) once. Re-checks it on each pass. The firmware enforces it, even asleep. |
| `CHTE` (macOS 26 firmware) | one 4-byte key, 0 is charging on | A loop. Off at the limit, on again `sail` points below it. |
| `CH0B` + `CH0C` (macOS 11 to 15 firmware) | two 1-byte keys, 0 is charging on | The same loop. |
| native | no SMC family is usable (the keys are absent, or gated: macOS 27 beta 4 and later hides them even from root, they need the private entitlement `com.apple.private.iokit.soc-limit`, batt issue 152) and `PowerUISmartChargeClient.isMCLSupported` | macOS holds the limit itself. The controller asserts it once and re-checks it. See "The native family". |
| none | no SMC family and no native limit | Nothing is written. See "The native limit". |

The loop runs every 60 s. Every pass while charging is held it writes the key again, because a hibernation resets the SMC
keys unless `hibernatemode` is 0 or 3 (batt issue 101). The same pass is the re-apply after a wake and after a start.
The heat pause (above `battery.max-temp`, resume 3 C below) works with the two switch families. The firmware window has no
switch, so the heat pause does not apply to it.

## The fail-safe

Charging goes back ON (a normal Mac) when: the daemon gets a stop signal (INT, TERM, HUP); the pass panics; any pass meets
an error (no status, a write that fails; one exception: "The owner wins", a native limit that cannot be read); `battery.limit` is `off`; the Mac is on battery; the module is removed
(`remove` takes the row out and runs `bold-power charge set on`; the root supervisor then stops the row, and the
controller turns charging on as it stops).
A stop whose release does not take tries once more. Then it says so in its log and exits 70.
A SIGKILL cannot run code: the key then stays as it was until the next start, which sets charging on first. The root
supervisor restarts the row.

Three more paths stop the row, and each ends with charging on even when the root tree does not answer:
- **Uninstall:** `root_tree_stop` runs `bold-sup shutdown`, then `bold-power charge set on`, always.
- **A helperd reload of the root supervisor** (an update or a rollback): `rootsup::stop_before_bootout` asks the tree to
  shut down first. If the tree times out, has no socket or errors, and `root.json` has the `battery` row, helperd runs
  `bold-power charge set on` itself, audits it and sends a `rootsup.shutdown` event. The reload goes on whatever the
  answer.
- **The update dead-man fire:** when the switch moved `rootsupd`, the fire script runs `bold-sup shutdown` (cut off
  after 90 s), then `bold-power charge set on` when `root.json` has the `battery` row. A failure of the power tool makes
  the outcome `partial` and writes a `fire:` note.

Not covered: a bare `kickstart -k` of `co.boldos.rootsupd` (the rollback's restart when the plist did not change) does
not stop the rows first. The rows stay, adopted by the new daemon.

There is **no pre-sleep hook**. BoldOS's `power` module keeps a server awake on AC. With the two switch families, a Mac
that sleeps anyway may charge past the limit during the sleep. The firmware window does not have this limit.

## Other controllers

AlDente (`com.apphousekitchen.aldente-pro.helper`), batt (`cc.chlc.batt`) and actuallymentor/battery fight with this
controller. The controller does nothing while the daemon of another one is loaded (its plist is present AND `launchctl
print` finds it; for `battery`, its `/usr/local/bin/battery` exists AND a `battery maintain` process runs). It reports
the name in `boldos battery` and in the module's `conflict` line. If it had held charging off itself, it turns charging on
once. A tool that is installed but not loaded is not a conflict.

## The native family

On a Mac whose SMC charge keys are absent or gated, BoldOS drives Apple's own Manual Charge Limit (MCL) through the
private PowerUI framework, the way batt does on macOS 27 beta 4 and later.

**Licence.** `tools/bold-power/Sources/bold-power/Native.swift` is BoldOS's own code (AGPL-3.0-only). batt is GPL-2.0 (plain,
no "or later" grant), which cannot go into AGPL-3.0-only code, so nothing was copied or ported. It uses interoperability
facts learned from batt (charlie0129/batt and its contributors) and az-code-lab/ampere: the private selector names and
type encodings, the preference domain and keys, the notification names, the order of the calls and the checks. batt's
no-drain mode (it signals and restarts `powerd`: BoldOS never signals a system process) and adapter mode (wall power
toggling) are not used.

How it works:

- **The steps API.** `dlopen` of `/System/Library/PrivateFrameworks/PowerUI.framework`, class `PowerUISmartChargeClient`:
  `isMCLSupported`, `availableChargeLimitsWithError:` (the steps, 80, 85, 90, 95, 100 on the test Mac),
  `getMCLLimitWithError:`, `isMCLCurrentlyEnabled:`, `setMCLLimit:error:`, `enableMCL:`, `disableMCL:`. Every selector is
  checked with `responds(to:)` first. A missing one means "not supported", never a crash. Each call runs in an autorelease
  pool with a real `NSError` out-parameter. The client is made once per process and never released (a deliberate leak).
  The reads need no root.
- **The exact path** (macOS 27 only, root, `enableMCL:` present). The steps API clamps below 80. For 10 to 99 `bold-power`
  sends `enableMCL:` if the agent says MCL is off, writes the root user's CFPreferences of
  `com.apple.smartcharging.topoffprotection` (`MCLFeatureState` 1, `mclLimitValue` n), reads them back, posts
  `com.apple.smartcharging.defaultschanged`, and polls the client until it reads enabled with n. Without the exact path,
  `charge set-limit n` takes the smallest step at or above n. A limit with no such step (96 to 99) is not met: exit 68,
  and the controller releases it. The lowest limit is 10.
- **Confirmation.** `set-limit` exits 0 when the client (and on the exact path the preferences) read back the target.
  powerd's registration (`pmset -g battlimit`, a `manualChargeLimit` row with `Terminated = 0`) may lag while the battery
  charges: that is "pending" and is noted on stderr, not an error. `release` is stricter: it exits 0 only when the client
  says off, `MCLFeatureState` is not 1, and no manual row is registered. If the agent says off while a preference or a row
  remains, it sends `enableMCL:` first, then `disableMCL:`.
- **The owner's own setting.** Before the first write, `bold-power` saves the owner's MCL (enabled, limit) to
  `owner-mcl.json` (0600, created exclusively, read back, removed if the read-back fails). It takes the preferences first
  (`MCLFeatureState` and `mclLimitValue`), the client otherwise. It refuses (67) while macOS charges to 100% once, when the
  client says 100 and that is not the owner's setting, and when an existing copy does not parse. `charge release` puts
  the saved setting back (a limit the macOS cannot set, a non-step value without the exact path, becomes "off", with a
  message), confirms it, and deletes the file. With no copy and no BoldOS target, nothing is held: `release` writes
  nothing and says so (a batt-style "disable to 100" would clobber a limit the owner set in System Settings).
- **One folder, one lock.** The files are in the controller's state folder: `owner-mcl.json`, `native-target` (the last
  limit BoldOS wrote: a restarted controller knows it holds), `stepped-back` and `native.lock` (an exclusive `flock`
  around `set-limit`, `release` and `forget`, so a fail-safe caller cannot race a live pass). The folder is
  `--state-dir <dir>` (the controller passes it) else `/var/boldos-root/battery`. The environment is not read, because
  `sudo` strips it. `charge set on` runs the native release whenever the folder holds an owner copy or a target,
  whatever the SMC says and even when AppleSMC cannot be opened, so every fail-safe path (controller stop, module remove,
  uninstall, the helperd reload, the dead-man fire) restores the owner's setting. `set-limit` and `release` exit 68 when
  an SMC family is usable.
- **The controller** (a pass): a wanted limit (stationary, no conflict, `battery.limit` 10 to 99 with a step or the exact
  path) is asserted when the status differs (`native-holding`). Limit `off`, 100, portable, or no step: release
  (`released`), tried on every pass (and on the conflict and no-keys paths), because a release without a saved copy is a
  cheap no-op and a refused one must be retried. A refused `set-limit` is not tried again for an hour. A stop always
  releases on this family, a restarted controller included.
- **The owner wins.** If the limit read is no longer the one BoldOS wrote, and macOS is not charging to 100% once, the
  owner changed it in System Settings. BoldOS runs `charge forget <battery.limit>` (drops its copy and target, writes
  nothing to macOS, leaves a marker), reports `owner-set`, and holds again only when `battery.limit` changes or
  `boldos module repair battery` runs again (it clears the marker). A limit that could not be read is not a change: the
  controller writes nothing, keeps its hold and the owner's copy, reports `error` with the reason, and reads again on the
  next pass.
- **The macOS full charge.** About every few days macOS charges to 100% once (calibration; notify key
  `com.apple.system.powersources.chargingtofulloverride`, `MCLFeatureState` 2). `override` is true while root reads
  state 2; without root the notify flag counts only while the battery charges (the flag stays set afterwards). The
  controller reports `native-override` and writes nothing, then asserts the target again.

What it cannot do:

- **An upper limit only.** No lower band, no sailing, no switch to stop charging, and **no heat pause**: releasing would
  raise the charge toward the owner's limit, so `battery.max-temp` and `battery.sail` apply to the SMC families only.
  `boldos battery` says so.
- **macOS may drain the battery toward the limit while plugged in.** batt documents this. The rule "BoldOS never
  discharges the battery" holds for BoldOS's own writes: on this family macOS decides.
- **Private interfaces.** PowerUI and the preferences domain are private and can change with any macOS update. The
  family is then "not supported" (or a write fails the read-back, 67) and the controller reports `refused`.
- **A downgrade leaves the limit held.** A rollback to a release before the native family cannot release it. Undo with
  `sudo bold-power charge release` from a newer release (helperd's fallback also tries each release's own binary), or in
  System Settings > Battery.
- **The exact path was checked only against batt's description of macOS 27.0.** It is not run on a real Mac here.

`charge status` shows `native`: `{enabled, exact, limit, override, stepped_back, steps, supported, target}` (keys sorted).
`target` is the last limit BoldOS wrote, null when it holds none. The existing `native_limit` field is separate: it is
the lowest active `manualChargeLimit` row of `pmset -g battlimit`, null when there is none (a row of Optimized
Charging is not a limit of the owner's).

## The native limit (Apple's own setting)

macOS 26.4 and later on Apple silicon has Apple's own Charge Limit (System Settings > Battery: 80, 85, 90, 95, 100%;
https://support.apple.com/102338). It still tops up to 100% now and then. `pmset -g battlimit` reads it with no root.
**Apple documents no command-line setter**, and the `pmset` of macOS 27 has only the `battlimit` reader (checked here:
`man pmset` and the strings of `/usr/bin/pmset`). Before 2026-12-19 BoldOS would not use batt's private way (PowerUIAgent),
because macOS may drain the battery toward that limit even while plugged in, and only said what to set by hand. The owner
reversed that on 2026-12-19: see "The native family". The hand-set sentence stays for a Mac where the native family is
not supported or refuses: `boldos battery` and the module's `native_limit` line say "set System Settings > Battery >
Charge Limit to 80%". The number is rounded up to Apple's steps (80 at the least). A Shortcuts action "Set Charge Limit"
is reported, and was not verified here.

## The module

`modules/battery` is for the laptop chassis only (both presets), and for `laptop_use = ["stationary"]` only.
If the owner later sets `laptop.use portable`, the module stops applying, but a row it already added stays until the
uninstall (the module's remove turns charging back on). Meanwhile the controller reads
`laptop.use` on every pass: anything but `stationary` releases the hold (charging on, state `released`, the detail says
why), so `boldos prefs set laptop.use portable` stops a running controller within one tick. It is Tier 2 (`changes = "setting"`): it adds a row to
the root supervisor tree and the battery controller writes the charge keys, so a person approves it. Its manifest says
`registry_fragment = true` and `registry_tree = "root"` (with `[grants] root = true`), the only way a module may add a
root row. `apply` writes `registry/root.d/battery.json` and the controller's data folder
`/var/boldos-root/battery`; helperd merges the fragment into `root.json` and reloads the root supervisor after the
commit. `remove` takes the fragment out and turns charging on. `verify` has four info lines (never an alarm):

- `method`: the key family in use, or why none.
- `holding`: is the charge within the window (limit minus sail, up to the limit); on battery or above the limit are info.
- `conflict`: the other controller whose daemon is loaded, or none.
- `native_limit`: Apple's own limit, and what to set when no key works.

The old report-only `charge_limit` line of `modules/power/verify.sh` moved here (it grepped `system_profiler`; this reads
`pmset -g battlimit`).

## The status file

The controller writes `/var/boldos-root/battery/status.json` (0644: state, method, detail, conflict, the settings, charge, charging,
temperature) after each pass. `boldos battery` reads it when it is under 5 minutes old; the live charge always comes from
`bold-power charge status`. Without a fresh file it says the controller has not reported.

## The real status of the test Mac

A MacBook Pro (M1 Max) on macOS 27 (build 26A5416b), AlDente Pro installed, no sudo. As a normal user:

```
$ bold-power charge status      (before the native family; it now says "family":"native" and has a "native" object)
{"charging":true,"family":"none","keys":[],"native_limit":100,"on_ac":true,"percent":80.0,"t":...,"temp_c":34.0,"window":null}
$ boldos battery run --once
?% ? limit 80%: conflict (another tool controls charging: AlDente)
```

`keys:[]` means no charge key answered a key-info call as a normal user. That does not tell "absent" from "hidden from a
normal user". Root may see more keys (the owner test below tells).

## Owner test (needs sudo; not run by the builder)

Run once on the MacBook, with AlDente's helper stopped by you (the controller yields to it), the Mac on AC:

```sh
bold-power charge status                 # prints a "family" (bf, CHTE, CH0B+CH0C or none), the keys that exist, and "gated" (hidden)
sudo bold-power charge set off; echo $?  # 0 on a switch family: charging stops. 65 not root, 66 no keys, 67 refused, 68 wrong family (bf)
pmset -g batt                            # "not charging" or "AC attached; not charging" within a minute
sudo bold-power charge set on; echo $?   # 0: charging resumes
sudo bold-power charge set-window 75 80  # 0 on the bf family only; 68 elsewhere; 67 when refused
sudo boldos battery run --once           # one real pass; prints the decision and writes the key
sudo boldos module repair battery        # writes the row fragment; helperd starts the row in the root tree; then: boldos battery
boldos status --json                     # data.root_tree lists the row; boldos verify has the line root.row.battery
```

Expected on macOS 27 beta 4 or later, before the native family: `set` and `set-window` exit 67 and `boldos battery` said
"this macOS refuses charge control: use the native limit".

**Run once, 2026-12-19, as root, on a MacBook Pro (M1 Max) on macOS 27.0 beta, on AC, the other tool's helper stopped.**
`CHTE`, `CH0B`, `CH0C` and `BCLM` are absent (the SMC answers "key not found", result 132). `bfF0`, `bfD0` and `bfE0`
are in the SMC's key list, but key info answers `kIOReturnNotPrivileged`, to root too. So the keys are hidden, not
absent: `charge status` lists them in `gated`, `set` and `set-window` exit 67, and the controller reports `refused`.
(The first run, before `gated` existed, exited 66.) Charging stayed on through the run. On this macOS the only limit is
Apple's own (System Settings, Battery, Charging): `pmset -g battlimit` showed `chargeSocLimitSoc = 100`,
`chargeSocLimitReason = manualChargeLimit`.

**Owner test for the native family (needs sudo; the builder ran only the reads).** On the same Mac, on AC, AlDente's helper
stopped. Run these in order and keep the output. Step 2 changes the Mac's charge limit; step 5 puts it back.

```sh
bold-power charge status                 # 1: "family":"native", native.supported true, native.steps [80,...,100], native.exact true on macOS 27
sudo bold-power charge set-limit 80; echo $?    # 2: 0; then `pmset -g battlimit` and System Settings > Battery show 80
ls /var/boldos-root/battery/owner-mcl.json      # 3: the owner's own setting, saved before the write (0600); `charge status` shows native.target 80; `pmset -g battlimit` a manual row
sudo bold-power charge set-limit 70; echo $?    # 4: 0 on the exact path (10 to 99); without it, 70 rounds up to the step 80
sudo bold-power charge release; echo $?         # 5: 0; the saved setting is back; the owner-mcl.json file is gone
sudo bold-power charge set on; echo $?          # 6: 0 and no write (nothing saved): the owner's own limit stays
sudo boldos battery run --once           # 7: "native-holding" after a set-limit, "released" after a release; with `battery.limit 80` and `laptop.use stationary`
```

Check in step 2 that the limit holds: charge stays at or below the limit on AC, and note whether the percent drifts down
(macOS drain toward the limit). Check `override` in `charge status` when macOS charges to 100% once.

## Limits and not verified

- **Native family: only the reads ran on a real Mac** (2026-12-19, as a normal user, macOS 27.0 beta, MacBook Pro M1 Max):
  `charge status` showed `"family":"native"`, `supported` true, `exact` true, steps 80 to 100, and `override` true (macOS
  was charging to 100% once). No write ran: `set-limit`, `release`, the preferences write and the notification are
  untested on hardware. The exact path follows batt's source. The restore of the saved owner setting is tested only as a
  pure function.

- **No write was accepted on a real Mac.** The one root run (above) found the keys hidden; no Mac where a write works was
  tried. The build had no sudo: no SMC write, no native-limit write, no root daemon, no root
  supervisor, no pkg install, no module apply. Only the reads ran on a real Mac, the pure logic ran in tests, and the module scripts ran against a fake
  root with a fake `launchctl` and `bold-power`.
- The write sizes and values are from batt's facts and were not tried: `CHTE` 1 in the first byte for off; `CH0B` and
  `CH0C` 2 for off; the window is `bfD0` upper, `bfE0` lower, `bfF0` 1 to activate and 0 to release. The type and size
  of each key are read from the SMC at write time, and each write is read back; a read-back that differs is "refused".
- The temperature is `AppleSmartBattery` `Temperature` where the registry has it (not on the test Mac's macOS 27), else the
  SMC keys `TB0T`, `TB1T`, `TB2T` (a flt in C). If neither is there, there is no heat pause.
- The detection of actuallymentor/battery (`/usr/local/bin/battery` and a `battery maintain` process) was written from its
  description and not tested. The batt plist path `/Library/LaunchDaemons/cc.chlc.batt.plist` is the label batt is documented to use; not checked against a batt install.
- The firmware window needs macOS 27 firmware before beta 4. Not run. macOS 12 to 25: not run (`bold-power` builds for
  macOS 12 and uses no newer API; the pkg floor is macOS 26).
- A SIGKILL leaves charging as the controller had it, until the next start.
- Hibernation can reset the keys between two passes (up to 60 s of normal charging).

## Where the code is

- `tools/bold-power/Sources/PowerReading/Charge.swift` (pure: families, bytes, the native target, the saved owner limit,
  JSON), `Sources/bold-power/Charge.swift`, `SMC.swift` (the SMC and registry calls) and `Native.swift` (PowerUI, adapted
  from batt), and `Tests/PowerReadingTests/ChargeTests.swift`.
- `crates/boldos-cli/src/battery.rs`: the decision, the pass, the fail-safe, the verb, the view, tests.
- `modules/battery/` and `tests/modules-battery.sh`.
- `crates/bold-helper-core/src/prefs.rs`: `battery.limit`, `battery.sail`, `battery.max-temp`.
