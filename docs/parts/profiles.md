# Profiles

A profile is the install shape of BoldOS on one Mac: who the services run as, and which parts are present. There are
three profiles: **appliance**, **workstation** and **embedded**. Only the appliance is built and run. The workstation
is built in part and is not installable. Embedded is a contract for a host product, with no code of its own.

## Profile and preset: two different words

| Word | Values | What it is | Where the code is |
|---|---|---|---|
| **Profile** | `appliance`, `workstation` (and `embedded`) | The install shape. A start flag of helperd, `--profile`. It is never a verb argument. | `crates/bold-helper-core/src/profile.rs` |
| **Preset** | `server`, `shared`, `personal` | The use-case starting set in the setup answers: which modules apply, and with what values. | `PRESETS` in `crates/bold-proto/src/verb.rs` |

The two are independent. An appliance can use any preset.

The preset is called `preset` everywhere: the `preset` argument of `plan` and `setup.apply`, the `preset` field of
the status document and of `decisions.json`, the `presets` key of `module.toml`, the `--preset` argument of a module
script (`PRESET` in `modules/lib/common.sh`) and the file `<state>/preset`.

In `module.toml`, `profiles` is the list of install profiles that offer the module (`docs/parts/modules.md`):
`modules/cpu`, `modules/battery`, `modules/low-battery`, `modules/net` and `modules/tcc` name `appliance`.

## The personal preset

`personal` (2026-12-21) is the owner's own Mac, used every day, with BoldOS and its apps (Mes) beside the owner's
work. It runs on the appliance profile: the rows run as `_boldsvc`, and the five launchd jobs and two role users are
the same. What changes is what BoldOS may change.

| Area | Under `personal` |
|---|---|
| Sleep, restart after a power cut, Remote Login, the network name | Not changed. The modules `power`, `boot` and `name` say `opt_in_presets = ["personal"]`: they run only when the owner sets `allow.power`, `allow.boot` or `allow.name` to `on` (each move to `on` is asked). Then `power` runs the `shared` plan (no sleep on AC only), `boot` sets restart after a power cut and Remote Login (unless `remote-login unmanaged`, the preset's default), and `name` sets the name. |
| An app's setting requests | A request owned by a held module (Mes asks `power.sleep never`, `power.autorestart on`) is recorded and shown as an info line, `got: declined`, with the `allow.<module>` step. It is never planned, and `boldos setup` is not offered for it. A request no module owns is reported as on any preset. |
| Auto-login | Never set, never asked. `autologin` says so in one info line, and `<app>.session.autologin` is info, not a warning: an app's login-session row starts when the owner logs in. BoldOS's own jobs are LaunchDaemons and start at boot. |
| FileVault | Never changed (as on every preset). |
| Login items | Never changed (as on every preset). BoldOS adds only its own launchd jobs. |
| The lifeboat | Dry run, `uids` = `_boldsvc`, and `last_resort` `dry-run`, `maintenance` `null`. The default rules arm the last resort, which may pick the largest process of any uid: on the owner's Mac, the owner's browser, editor or VM. The pkg writes these rules when the install seeded `personal`; setup with `personal` fills in the two keys when they are absent and keeps a value that is there. Only the owner arms either tier, by a root edit of `rules.json` (`docs/parts/lifeboat.md`). |
| Preference defaults | Every `cleanup.<class>` is `ask` (the owner's caches are the owner's); `autoclean.mode propose` (proposals only); `energy.measure off`; `remote-login unmanaged`; `update.check-minutes 60`. An owner's own value always wins. The table is `PERSONAL_DEFAULTS` in `crates/bold-proto/src/verb.rs`; `modules/lib/common.sh` has the same table for the module scripts (a test compares). |

**The seed.** The preset is known before the first setup: `install-from-feed.sh --preset personal` writes
`<state>/preset` before the pkg runs, so the pkg's lifeboat rules and every preference default hold from the first
boot. helperd reads the seed while `decisions.json` names no preset.

Where the code is: `PRESETS`, `PERSONAL_DEFAULTS` and `personal_default` in `crates/bold-proto/src/verb.rs`;
`prefs::default_in`, `PERSONAL_OPT_IN_MODULES` and `allowed` in `crates/bold-helper-core/src/prefs.rs`; the
`opt_in_presets` filter in `crates/bold-helperd/src/manifest.rs`; `personal_rules`, `personal_pins` and
`pin_for_preset` in `crates/bold-helperd/src/lifeboat.rs`; `declined_by_preset` in `crates/bold-helperd/src/applines.rs`.

Not verified on a Mac: idle CPU and resident memory under `personal`, a lid close and wake, a reboot with the owner
not logged in.

### On a Mac that already does other work (FileVault on, SIP on)

What BoldOS keeps to on such a Mac, each with its test:

| Promise | How | Test |
|---|---|---|
| No walk leaves the boot data volume | Disk reports, cleanup, the automatic pass, Spotlight and Time Machine exclusions go through the fence (`docs/parts/disk.md`, "Never touch"): never `/Volumes`, never another volume, never a `disk.never-touch` path. The in-use `lsof` runs with `-b` (no `stat` of an open file). `statfs` of the data volume is not a walk. | `tests/disk.rs::never_touch_paths_are_not_walked_cleaned_or_excluded`, `disk::tests::the_fence_…` |
| The owner can fence folders | `boldos prefs set disk.never-touch ~/git:~/archive:/path/to/analytics`; adding is free (a whole top-level or home folder is asked), taking one out is asked. | the same, and `prefs::tests::never_touch_…` |
| Cleanup proposes only | `autoclean.mode propose` is the preset's default: no automatic delete, even on a nearly full disk; `boldos disk proposals` lists them. | `tests/autoclean.rs::the_personal_preset_only_proposes_even_on_a_full_disk` |
| Battery never delays an update | Checks, downloads and updates run the same on battery and in Low Power Mode (`docs/parts/update.md`). | `tests/update.rs::auto_apply_runs_at_the_first_check_on_battery_and_in_low_power_mode` |
| Nothing else is installed or changed | The install never runs `crontab`, `npm`, `node`, `brew` or `nvm`; another vendor's LaunchDaemon and LaunchAgent stay byte-identical and `launchctl` never names them; BoldOS adds only `co.boldos.*` LaunchDaemons. The supervisor runs only BoldOS's rows and the apps the owner installs: it never adopts or wraps a process that was there, so TCC never sees BoldOS as another program's responsible process. | `tests/pkg-scripts.sh`, "seeded personal" |
| No GUI login needed | A FileVault `fdesetup authrestart` boot unlocks the disk and stops at the login window. Every BoldOS row starts from a LaunchDaemon: the pkg writes only the appliance profile, whose supervisors are LaunchDaemons (the workstation's LaunchAgent is never installed). Only an app row that asks for a login session waits for a login, and a BoldOS-only install has none. | `tests/pkg-scripts.sh` ("no LaunchAgent is added") |

**Memory.** Resident BoldOS processes on a BoldOS-only install, physical footprint. Measured 2026-12-21 on debug builds
in test mode, or on the processes of an older user-level install; a release build is smaller.

| Process | Footprint | Source |
|---|---|---|
| helperd | about 4 MB (8 MB resident) after verify, prefs and 200 status calls | `tests/memory.rs` (budget 40 MB resident) |
| bold-web (idle, no client) | about 1.3 MB | measured |
| bold-lifeboat (its stack locked) | about 6 MB | measured |
| bold-sup, three trees (`supd`, `rootsupd`, `appsupd`) | about 3.8 MB each, 11 MB | measured on the older install |
| per supervised row: `s6-supervise` and `s6-log` | about 1.2 and 1.4 MB, 2.6 MB a row | measured on the older install |
| root rows: the CPU ledger, the TCC watcher (with its `log stream`), energy, battery on a MacBook | about 6 to 7 MB each (the ledger measured, 6.8 MB peak); `log stream` not measured | partly measured |

The safety ballast (`docs/parts/guard.md`) was missing here: 1.5 GB on a MacBook (2026-12-21), 100 MB on this preset since.

Expected total: about 70 MB, at most about 90 MB, plus the 100 MB ballast: about 170 to 190 MB.
Measured on a MacBook (2026-12-21, release build, resident): about 40 MB without the ballast. The rows' `rssCapMb` caps (64 to 128 MB
each) are the limits a leak hits, not the expected size. The disk worker is not resident: it runs as the owner for one
report or pass and exits. Not measured: release builds, the supervisor and `log stream` on the release, a week of
uptime.

## Fixed in every profile

- **Signed releases only.** The update gate checks `pkgutil --check-signature` against the pinned Team ID in
  `anchor/team_id`. A pkg signed by another Team ID is refused.
- **helperd is the only root code that parses input.** Verb arguments are ids and enums, never paths, URLs or shell
  strings (`boldos schema verbs`).
- **The lifeboat is the only part that kills a process outside the supervisor's own rows**
  (`docs/parts/lifeboat.md`). The owner's policy file may add targets. It may never remove a protection.
- **The license is AGPL.**
- **A macOS credential** may pass through BoldOS only by a secure path. That path is not designed.

## The three profiles

| | appliance | workstation | embedded |
|---|---|---|---|
| Status | built and run | built in part, not installable | contract only |
| Who | a dedicated Mac, nobody logged in | the owner's own Mac, owner logged in | another product ships parts of BoldOS |
| Rows run as | `_boldsvc` (BoldOS's own root jobs: root, in the root tree) | the owner | the host's choice |
| helperd | yes | yes, `--profile workstation` | no |
| Supervisor | LaunchDaemon, `UserName` `_boldsvc`; and a second one, `rootsupd`, as root, for BoldOS's own root jobs | LaunchAgent in the owner's GUI session; no root tree | the host's choice |
| Lifeboat | yes, `uids` = the role users | yes, `uids` = the owner | yes, the host's rules file |
| Dashboard | yes | optional | no |
| Updates | BoldOS feed, switch, soak, rollback | refused | the host's updater |

## Appliance

The appliance is the default and the only profile the pkg installs.

- Five launchd jobs: helperd, the web dashboard, the supervisor, the root supervisor and the lifeboat (`NAMES` in
  `crates/bold-helperd/src/plists.rs`).
- Two hidden role users: `_boldsvc` runs the supervisor and every app and workload row; `_boldweb` runs the dashboard.
- The root supervisor (`co.boldos.rootsupd`, tree `root`) runs as root and holds only BoldOS's own root jobs (the
  battery controller). No app can add a row to it: `docs/parts/supervisor.md`, "The root tree".
- The service user's home, the supervisor's root and the download staging directory are all under `/var/boldos`.
- One generator makes the plists: `scripts/release/pkg/plists.sh`. The installer and the update path both use it.
- Five values differ for each Mac, all of them helperd flags: `--owner-uid`, `--web-uid`, `--ctl-gid`, `--svc-uid`
  and `--svc-gid`. The supervisor's plist also carries `--svc-uid`. helperd never looks a user up by name.

## Workstation

The workstation runs the rows as the owner, on the owner's own Mac, with the owner logged in.

### Built and tested, not run on a Mac

- **helperd flags** (`crates/bold-helperd/src/main.rs`). `--profile appliance|workstation`, default `appliance`, and
  `--svc-home DIR`. The workstation needs `--owner-uid`, `--ctl-gid`, `--svc-gid` and `--svc-home`. `--svc-uid` must
  equal `--owner-uid`. `--web-uid` is optional. The appliance refuses `--svc-home`. A bad combination stops helperd
  before it starts.
- **`--svc-home`** must be an absolute path of `A-Z a-z 0-9 / . _ -` and space, with no empty, `.` or `..` part.
- **Paths.** The service user's `HOME` is the owner's home. The supervisor's root is
  `<home>/Library/Application Support/BoldOS`, and its state root is `<root>/sup`. helperd's staging directory, row
  logs and supervisor client flags follow that root.
- **Plists.** The workstation has no `web` plist unless helperd has a `--web-uid`. The supervisor's plist is a
  LaunchAgent, `/Library/LaunchAgents/co.boldos.supd.plist` (`render_supd_owner`). It is root-owned, so the owner
  cannot edit it. It loads only in a GUI session (`LimitLoadToSessionType=Aqua`).
- **One agent, every GUI login.** launchd offers a system-wide agent to every user who logs in. So the agent's
  `/bin/sh -c` line checks the uid and exits 0 for anyone but the owner. For the owner it execs `bold-sup daemon`.
- **The control socket.** The agent passes `--svc-uid` = the owner's uid. The daemon runs as that uid, so only root
  (helperd) may change state through the socket (`docs/parts/supervisor.md`, "Who may change state").
- **The supervisor watchdog is off.** helperd's watchdog judges `system/co.boldos.supd`, and the owner-mode supervisor
  is in `gui/<owner>`.
- **The update switch refuses the workstation.** `update.apply` and the switch answer with `check: profile` before
  anything moves. The switch, its health checks and the dead-man restart `system/co.boldos.*` jobs only.
- **`disclaim` is `false` for every row.** In the owner's session every row then shares the supervisor's TCC
  identity, which gets the prompts and the grants.

### Not built

In the order the workstation needs it:

1. An installer: users, groups, the owner's directories, the plists, the receipts. Nothing writes the workstation
   plists to disk.
2. The update switch, the dead-man, the survive-post job and the supervisor watchdog for a `gui/<owner>` job.
3. Loading the agent only while the owner has the console.
4. The exposure audit: `crates/bold-helperd/src/expose.rs` checks the role-user names.
5. A guard that refuses `disclaim: true` in the workstation profile.
6. A LaunchDaemon with `UserName` = the owner, as another shape for the supervisor. No test measured it.

### The security cost

A row and the owner share one uid. The `--svc-uid` rule protects the control socket only. A row owns the
supervisor's state root, so it can signal the supervisor process directly. The workstation is acceptable only where
every row is the owner's own code.

## Embedded

A host product takes one part of BoldOS and runs it with its own rules and its own updater. Today that part is the
lifeboat, and it needs no code change: the binary runs alone. The host:

- Builds or ships `bold-lifeboat` (crate `crates/bold-lifeboat`). Its own code uses std and three first-party crates:
  `bold-sys`, `bold-proto` and `bold-lifeboat-contract`.
- Runs it from its own root LaunchDaemon, with `--rules` and `--state` in its own paths. The compiled-in defaults are
  BoldOS's paths, so a host always passes both.
- Writes its own rules file, with `"ballast": null` and its own `uids`.
- Is its own updater: it replaces the binary and restarts its job.

A host that also installs the BoldOS pkg sets **`updates: host`**: a file `anchor/updates` that holds the word `host`.

- The update state is then `host_managed`. `update` reads no feed and the daily check timer does not run.
- `update.apply` takes only a release the host staged. With one staged, the switch, the health checks, the soak and
  the rollback run as usual. With nothing staged it refuses.
- A file with any other content is also read as host-managed (fail closed).
- With no file and no feed, `update` answers `blocked` with `no_feed`.

Each later crate that a host may take needs its own contract. None is written.

## The lifeboat standalone contract

This is what a host gets when it runs `bold-lifeboat` without the rest of BoldOS. The full rules schema and the event
list are in `docs/parts/lifeboat.md`. A point is in the contract only when a test proves it. The tests are in
`crates/bold-lifeboat/tests/lifeboat.rs` and in the unit tests of `crates/bold-lifeboat-contract/src/rules.rs`.

### The host gives

- **The binary, run as root by a LaunchDaemon with `KeepAlive`.** The command line is
  `bold-lifeboat daemon --rules <F> --state <D>`. It needs no helperd, no supervisor and no socket. The pkg's
  template is `render_lifeboat` in `scripts/release/pkg/plists.sh`. A host writes its own, with its own label and
  log paths.
- **A rules file `F`**, version 1. The smallest useful file is
  `{"v":1,"mode":"dry-run","uids":[<uid>],"ballast":null}`.
  - It is a regular file with one link, owned by the lifeboat's effective uid, with no group or world write.
  - It is at most 64 KiB and has no unknown key at any level.
  - `uids` holds 1 to 16 uids. Uid 0 is refused.
  - `bold-lifeboat check-rules F` checks a file as the daemon would. Exit 0: the daemon would use it. Exit 1:
    refused, with the reason.
  - Set `"ballast": null` unless the host runs the BoldOS supervisor. The default names that supervisor's ballast.
  - `last_resort` (the any-uid tier) is armed when the key is absent. A host that must not kill outside its `uids`
    writes `"last_resort":"dry-run"` or `"off"`.
  - Optional keys: `hints` (one owner policy file), `old_reaper_state`, `guest` and `host` (a guest VM, and the hint
    file its link daemon writes: `docs/parts/lifeboat.md`, "Guest mode and the host hint"), the demotion keys, and
    `maintenance` (restarts of a leaking launchd daemon: one default target, `fseventsd`, in dry run;
    `"maintenance": null` turns it off; an older lifeboat refuses a file with this key, even `null`, and then runs
    both tiers in dry run, so remove it before going back to one).
- **A state directory `D`** that only root can write. The daemon creates it when it is absent. The daemon does not
  check the directory's owner or mode: that is the host's job. A reader that is not root needs it world-readable.
- **No `BOLD_TEST_LIFEBOAT_*` variable** in the daemon's environment. These are test overrides. Root honours them
  only when the binary is outside `/Library/BoldOS/`, or when the rules say `"test": true`. So a host that installs
  the binary in another place must not set them.

### The host gets

All files are in `D`. Each is replaced atomically.

- **`status.json`**, on every poll: the effective mode, whether the rules are in use and why not, the level, the
  poll count and time, and the counters. A stale file means a dead daemon.
- **`kills.json`**, written before the first signal of each armed kill: the pid, the start time, the process group,
  the signal, the reason and the level.
- **`lifeboat.jsonl`**: one JSON object on each line, with every field. Parse by key. The cap is 16 MB, with one
  rotation to `lifeboat.jsonl.1`.
- **Dry run never signals.** It writes `would-kill` lines only. Armed mode signals in the order SIGSTOP, SIGTERM,
  SIGKILL.
- **With no usable rules file** the daemon still runs: dry run, nothing in scope, one `refuse` line, and
  `rules_ok: false`. A file refused after a good one keeps the last good rules, in dry run.
- **A changed rules file** is read again when its inode or mtime changes.

### Not in the contract

- The swap reserve (`swap.reserve`). helperd makes it. Without helperd there is none.
- `lifeboat.arm` and `lifeboat.disarm`. They are helperd verbs. A host edits its own rules file.

## Files and state

| Path | Holds |
|---|---|
| `scripts/release/pkg/plists.sh` | The one generator of the launchd plists, for both profiles. |
| `/Library/LaunchDaemons/co.boldos.*.plist` | The appliance's jobs. |
| `/Library/LaunchAgents/co.boldos.supd.plist` | The workstation's owner-mode supervisor. Nothing installs it yet. |
| `anchor/team_id`, `anchor/feed_url`, `anchor/updates` | The pinned Team ID, the feed, and the `host` update policy. |
| `<state>/preset` | The preset of the last apply, or the one the install seeded before the first setup. |

## Limits and not verified

- Only the appliance is built and run. Run on one test Mac.
- No workstation code ran on a Mac. It has unit tests and plist tests only.
- A workstation uninstall would stop with an error. The uninstall boots out only `system/` labels, and its path
  check refuses `/Library/LaunchAgents/co.boldos.supd.plist`.
- On the workstation, helperd as root deletes `*.download` files in a staging directory that the owner can write.
- The TCC test in the owner's session did not run tailnet traffic or the Camera prompt.
- It is not measured whether TCC still names `bold-sup` when the agent's program is `/bin/sh` that execs it.
- In that test a `disclaim: true` row got its own identity, and macOS did not prompt for it. The row was denied.
- With no feed and no `anchor/updates` file, the `no_feed` answer reads like a fault. It is "off" in effect.
- The lifeboat tests run the daemon as the test user, so their scope is that user's processes only.

## Where the code is

| Path | Owns |
|---|---|
| `crates/bold-helper-core/src/profile.rs` | The `Profile` type and the workstation's paths and checks. |
| `crates/bold-helperd/src/main.rs` | The `--profile` and `--svc-home` flags. |
| `crates/bold-helperd/src/plists.rs`, `scripts/release/pkg/plists.sh` | The set of plists for a profile, and their text. |
| `crates/bold-helperd/src/update_status.rs`, `update.rs`, `switch.rs` | `updates: host`, and the refusal of the workstation. |
| `boldos/src/verdict.rs` (`Control`) | Who may change the supervisor's state. |
| `crates/bold-lifeboat/`, `crates/bold-lifeboat-contract/` | The lifeboat and its rules parser. |
| `crates/bold-proto/src/verb.rs` (`PRESETS`), `crates/bold-proto/src/answers.rs` | The preset values and the answers schema. |
