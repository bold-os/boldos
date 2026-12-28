# Modules

A module is one directory, `modules/<name>/`. It applies or checks one group of OS settings and proves the result.
A module is a set of POSIX `sh` scripts plus a manifest, `module.toml`. The manifest is the contract. The scripts are
the implementation. The runner is Rust code in `bold-helperd`: it runs each change as a journaled transaction and
rolls back when the verify after the change is red.

## How it works

### The manifest: `module.toml`

```toml
name = "power"                    # equals the directory name
summary = "one sentence"
presets = ["server", "shared", "personal"]    # the presets the module supports
opt_in_presets = ["personal"]     # optional; under these presets it runs only with allow.<name> on (power, boot, name)
platforms = ["macos"]             # macos, linux, windows or ios; another word is a load error
chassis = ["desktop", "laptop"]   # optional; absent = every chassis
laptop_use = ["stationary"]       # optional; a laptop only; absent = every use (see "Presets and chassis")
registry_fragment = false         # optional; true: apply writes a supervisor row fragment, and helperd merges it
registry_tree = "bold"            # optional; "root": the fragment's rows run in the root supervisor tree (see below)
row_switch = "cpu.ledger"         # optional; the preference that turns the fragment's row off
changes = "setting"               # "none" or "setting"; absent = "setting"
lockout_risk = false
verify_only = false               # optional

[grants]
root = true                       # absent or false: the scripts run as the owner

[footprint]                       # everything the module changes or writes
pmset = ["sleep", "..."]
files = ["{state}/modules/power/prior"]

[commands]                        # plain file names in the module directory
apply = "apply.sh"
verify = "verify.sh"
repair = "repair.sh"              # optional; absent = apply, which is idempotent
remove = "remove.sh"
plan = "plan.sh"                  # optional
restore = "restore.sh"            # optional
capture = "capture.sh"            # optional
```

- **`presets`** holds preset names, `server`, `shared` or `personal`.
- **`opt_in_presets`** (optional) holds presets from `presets` under which the module runs only when the owner sets
  `allow.<name> on` (`prefs::PERSONAL_OPT_IN_MODULES`; a test compares the shipped manifests). `power`, `boot` and
  `name` name `personal`. A name that is not in `presets` is a load error. `docs/parts/profiles.md` explains "preset" and "profile".
- **`profiles`** (optional, 2026-12-19) holds install-profile names: `appliance`, `workstation` or `embedded`. A module that
  lists some is offered, planned, verified and applied only on a Mac with one of them. No key means every profile.
  An unknown name is a load error. `modules/cpu` and `modules/battery` say
  `profiles = ["appliance"]`, because their rows are in the root supervisor tree. `load_all` still returns every module (recovery
  of an open journal must find the one it names); `load_enabled` is the filter.
- **`changes`**: what applying the module changes. `none`: no OS setting (it reports, records a choice or guides);
  applying it is Tier 1. `setting`: it changes an OS setting, so applying it is Tier 2 and a plan that holds it needs
  an approval. A manifest with no `changes` counts as `setting`.
- **`lockout_risk = true`**: the change can cut off the remote owner. The runner arms the dead-man timer before the
  first side effect, or the change does not run. Such a module must have a `restore` command.
- **`verify_only = true`**: the module changes no OS setting. A red check is for the owner to fix. `setup.apply` and
  `plan` never apply such a module: `plan` shows it as `needs_human`. It takes no `lockout_risk` or
  `registry_fragment`, and its `changes` is `none`: the manifest does not load otherwise. Its `apply`, `repair` and
  `remove` commands are optional.
- **`guidance`** (optional) holds the lines that tell a person what to do. `plan` shows them as the module's steps. A
  module with no `apply` command must have them, and `module repair` answers with them: exit 3, nothing changes.
- **`[grants] root`** is enforced. See "Who runs a script".
- **`chassis`**: helperd runs a module only on a Mac whose chassis the manifest lists.
- **`registry_fragment = true`**: `apply` writes `<state>/registry/registry.d/<name>.json` (`energy`). After a
  committed change helperd merges the fragments into `registry.json` and reloads the supervisor.
- **`row_switch`**: the preference that turns that row off. A missing row is never a red check, so `plan` and setup
  count a module with `registry_fragment` and no receipt as a change (`row` is `absent`, will be `present`), unless its
  switch reads `off` under the preset. On a new install `server` and `shared` add `cpu` and `energy`, and `personal`
  adds `cpu` (`energy.measure` is off there). `tcc` is added only with `tcc.watch on`, `net` only with `net.repair dry`, `battery` only on a stationary
  MacBook, `low-battery` on every laptop. An older install shows a row that it never had in its next plan. A switch that goes off later does not take
  the row out: the row idles.
- **`registry_tree = "root"`**: the fragment is `<state>/registry/root.d/<name>.json`, and its rows run in the root
  supervisor tree, as root (`battery`, `cpu`). It is the only way to add a root row: the manifest does not load without
  `registry_fragment = true` and `[grants] root = true`, helperd merges only fragments of modules that say so, and
  every row's `run[0]` must be inside the installed release (`docs/parts/supervisor.md`, "The root tree").

The scripts do not parse the TOML, and no TOML parser runs as root. The release build compiles each `module.toml` to
`module.json` with `scripts/modules-json.sh <modules> <out>`. helperd reads only that JSON
(`crates/bold-helperd/src/manifest.rs`). It accepts a command only as a plain file name inside the module's own
directory, and the file must be executable. `bold-helperd --check-modules <dir>` parses a module tree and runs no
script.

### The script contract

| Rule | Detail |
|---|---|
| Arguments | `--preset server\|shared\|personal`. Without it: the preset saved by the last apply, else `server`. `--dry-run` for apply and remove: print what would run, change nothing. |
| Environment | A fixed argv, an empty environment plus `BOLD_STATE` and `PATH=/usr/bin:/bin:/usr/sbin:/sbin`, closed stdin, and a timeout. An owner-run script also gets `HOME`. |
| Root | `apply` and `remove` of a module that changes a setting need root and refuse without it. `verify` needs no root. |
| Idempotent | A second `apply` changes nothing. |
| Prior values | Before its first change, `apply` saves each original value under `$BOLD_STATE/modules/<name>/`. A re-apply never overwrites it. `remove` restores exactly those values and reads each back. |
| Read back | `apply` reads every value back after it sets it and exits non-zero on a mismatch. |
| Dry run | `--dry-run` sets nothing and writes nothing, not even the saved values or the state directory. |
| Say what changes | Before a step turns something off or changes an address, `apply`, `remove` and `plan` say so in one plain line in their normal output, for example `boot: this turns off: SSH to this Mac, restart after power loss, as before BoldOS`. It is a fact, not a warning. |
| Skip with a reason | A setting this Mac does not support is skipped with a logged reason, never forced. |
| Output | `apply` and `remove` log to stderr. `verify` prints JSON lines to stdout and exits non-zero if a check failed. `remove` exits 75 when it cannot read a setting of the owner now: the uninstall then keeps the module's receipt and saved values, and goes on. |

The commands:

- **`plan`** prints what `apply` would change. It is optional: with no `plan` command the runner uses
  `apply --dry-run`.
- **`apply`** makes the change. **`repair`** puts a drifted module back. It may be the same script.
- **`verify`** reads the real state and prints one line for each check.
- **`remove`** restores the values from before BoldOS. The runner calls it for uninstall and for
  a failed first `apply` that has no `restore`.
- **`capture`** (optional, `--preset P --out <file>`) saves the module's own state before a change.
- **`restore`** (optional, `--profile P --snapshot <file> [--state <file>]`) puts the module back to the snapshot.
  The snapshot file holds the module's verify lines from before the change. `--state` is the `capture` file.

### Verify output

`verify` prints one JSON object on each line. Use `emit` from `modules/lib/common.sh`; do not print by hand.

```json
{"module":"power","check":"sleep","want":"0","got":"0","ok":true,"detail":"pmset -g custom, AC Power block"}
```

- The runner parses each line with a JSON parser. A line that does not parse is a failed check.
- A script that prints nothing, times out, or exits non-zero with no red line of its own gets a red line.
- So does one whose output did not come whole: more than 1 MiB, or a process it left behind still held the output 2 s after
  the script ended.
- `ok` is true only when the state read back equals `want`.
- A check with `want` `info` reports a fact and is never a failure.
- A supported but skipped setting prints `got` `n/a`, `ok` true, and a `detail` that starts `skipped:`.
- A warning is an `ok: true` line with `want` `info` and a `detail` that starts `warn:`. It is never red.
- A line can end with two optional keys, `severity` and `why`. `severity` is `info`, `low`, `medium` or `high`.
  `why` is short and plain: what the check covers and the effect of the other state, with no alarm words. The
  module sets both. BoldOS never derives them from the text of `detail`. Pass them as the seventh and eighth
  arguments of `emit`, or use `emit_fact`.
- `severity` never changes `ok`. A `high` line can be a green fact. A line without the keys is `info` with no why,
  so the lines from before 2026-12-16 parse and print as they did. `emit` prints `severity` only when it is not
  `info`, and `why` only when it is not empty. An unknown severity is an error.
- `boldos verify` text shows the severity in brackets (`[low]`) only when it is not `info`. The JSON carries both
  keys.
- Before the owner's first apply (`status.json` state `needs_decisions`), a module with no receipt (see
  Receipts) was never applied. `boldos verify` turns its red lines into `want` `info` lines, `ok` true, whose
  `detail` starts `not applied yet`. Like every info line, such a line is a fact, not a failure: a reader that
  counts red lines counts `ok` false with `want` not `info` (`VerifyLine::failed`). The wanted value stays in
  `detail`. A fresh Mac reads as macOS ships it, and that is not drift. A verify script that did not run, or printed no
  verify line, read nothing: the line about that stays red. A `verify_only` module is not changed this
  way. A module with a receipt that drifted stays red, and so does any module once the state is `ready`.
  One function owns this rule (`modrun::judged` in `crates/bold-helperd/src/modrun.rs`). Every reader that judges the
  box uses it: the `verify` verb (and so the dashboard), update health (`host::verify_all`) and survive
  (`survive::collect_verify`). Plan, apply and rollback read the lines as the module prints them, because they decide
  what to change and compare snapshots. Before 2026-12-17 only the verb used the rule. An upgrade before setup then
  read the never-applied lines as red in health, rolled back, and marked the new release bad (the test Mac, 0.1.61 to
  0.1.62).

```json
{"module":"security","check":"gatekeeper","want":"info","got":"off","ok":true,"detail":"spctl --status","severity":"low","why":"..."}
```

### Rollback

A failed change rolls back to the **snapshot**: the verify lines read before the change. `remove` does not do that,
because `remove` goes back to the values from before BoldOS. For each touched module, newest first, the runner uses:

1. `restore`, if the module has it.
2. Else, for a failed first apply (the module has no receipt): `remove`.
3. Else, for a failed repair or a failed apply of a module that has a receipt: nothing. It never calls `remove`.

A module's `apply` may save the change's preset (`<state>/preset`). The rollback puts the earlier one back, unless a
later change committed.

Then the runner reads every touched module again and compares `got` with the snapshot. When all are the same, the
outcome is `restored`. When some differ, the outcome is `partial`: the answer lists the checks that differ, the
journal stays, and the status is `degraded` until the next commit. The answer is never "rolled back" on the strength
of an exit code. `docs/parts/helperd.md` has the transaction and the dead-man.

### Receipts

A receipt says that a module is applied. Uninstall reads the receipts to know what to restore.

- The file is `<state>/receipts/module-<name>.json`. helperd writes it on a committed `apply` or `repair`, never on a
  rollback. The write is atomic.
- A receipt carries the module id, the release version, the transaction id, a time and `seq`.
- `seq` is the apply sequence number: one more than the highest `seq` in the directory. A retry by the same
  transaction keeps its `seq`.
- Uninstall runs the `remove` command of every module that has a receipt, highest `seq` first, then deletes the
  receipt. `--keep-settings` skips this. A module that was never applied has no receipt, and uninstall never runs its
  `remove`.
- A receipt that cannot be written fails a plain commit, and the change rolls back.
- A `confirm` cannot roll back. Before it closes the journal it writes a marker,
  `<state>/receipts-owed/<txn>.json`, that names the modules and reserves each `seq`. helperd writes the owed
  receipts at its next start and after its next good commit. `boldos verify` shows a red `receipts-owed` line while a
  marker is left.

The code is `crates/bold-helperd/src/txn.rs`.

### Who runs a script

- A module with `[grants] root = true` runs as root.
- Any other module runs as the owner (helperd's `--owner-uid`), with the owner's uid and primary gid. With no owner
  uid it does not run.
- An owner-run script gets `HOME` set to the owner's home directory from the user database.
- An owner-run script does not get the owner's supplementary groups. A check that needs such a group can be red or
  `unknown` in BoldOS and green in the owner's Terminal.
- It is not a login session: no `USER`, no shell profile, the fixed `PATH`. `command -v` does not find a tool that is
  only in a Homebrew directory.
- The dead-man's fire script runs `restore` as root.

The code is `crates/bold-helperd/src/modrun.rs`.

### The shared library: `modules/lib/common.sh`

Each script sources `modules/lib/common.sh`. It is not a module: it has no manifest. It gives:

- `parse_args`: sets `PROFILE` and `DRY_RUN`. An unknown argument is an error.
- Options: a module lists the options it takes in `OPTS` before `parse_args` (`OPTS="name"`). Then `--name v` sets
  `OPT_name=v`. `setup.apply` passes `--name <label>` to `name` and `--filevault on|off|keep` to `filevault`.
- `emit`, `emit_eq`, `emit_info`, `emit_fact` and `finish`: the verify lines and the exit code. `emit_fact` is an
  info line with a severity and a why.
- `decision_get <key>`: one top-level value from `$BOLD_STATE/decisions.json` (a setup answer). helperd writes that
  file.
- `pref_get <id>`: one of the owner's preferences from the same file (`boldos prefs`).
- `mod_state <name>`: the module's state directory, `$BOLD_STATE/modules/<name>`.
- `chassis` and `pmset_scope`, the `pmset` and launchd readers, and `need_root`.
- `rootfs`: a prefix for the fixed system paths a module reads. It is empty in production. A test sets
  `BOLD_TEST_ROOTFS` to a fake tree.

`modules/lib/probe.sh` holds the read-only probes of the detect-only modules (`home`, `qs`). Its privacy rule: a
probe reports presence, version, enabled or reachable. It never opens a database, an export, a log or a config file
of another program.

### Presets and chassis

A module script takes the preset as `--preset server|shared|personal`.

- **`server`** is a dedicated box. `power` turns off system sleep, disk sleep and the deep-sleep states, and turns on
  wake on LAN and TCP keepalive. `boot` turns on Remote Login and restart after power failure.
- **`shared`** is someone's daily Mac. `power` prevents system and disk sleep on AC only. `boot` turns on Remote
  Login and leaves `autorestart` alone. `name` only reports.
- **`personal`** is the owner's own Mac (`docs/parts/profiles.md`, "The personal preset"). `power`, `boot` and
  `name` do not run unless the owner allows each (`allow.<name> on`). Allowed, `power` runs the `shared` plan, `boot`
  sets `autorestart` and Remote Login (the preset's `remote-login` default is `unmanaged`, so only when the owner sets it
  `on`), and `name` sets the name. `pref_get` in `modules/lib/common.sh` reads the preset's defaults
  (`personal_default`) for a preference the owner did not set.
- The exact keys and values are in `modules/power/plan.sh` and `modules/boot/apply.sh`.

Chassis:

- A **desktop** has only AC power, so the scripts use `pmset -a`.
- A **laptop** (`pmset -g batt` shows an internal battery) uses `pmset -c` only. Sleep is never disabled on battery.
- **`laptop_use`** (manifest key, `["stationary"]`, `["portable"]` or both) filters a module on a laptop only. The value
  is the preference `laptop.use` (`stationary | portable`, default `auto`). `auto` on a laptop is portable. A desktop
  passes the filter: the use of a MacBook is not a question there (the `chassis` list is what keeps a module off a
  desktop). One setup question sets it, shown only on a laptop: "Does this MacBook stay plugged in (a server), or travel
  with you?" (the answers key `laptop_use`, and the dashboard setup page). `boldos verify` has one info line on a
  laptop: "this MacBook: portable (default); if it stays plugged in, `boldos prefs set laptop.use stationary`".
  `battery` is the only module that lists it. `power` does not read it: a stationary laptop gets the `pmset -c`
  behaviour it always had.
- `BOLD_TEST_CHASSIS=laptop|desktop` overrides the detection in the scripts, for tests and dry runs. helperd's manifest
  filter does not read it: it runs `pmset -g batt` itself, and only for a manifest that lists one chassis.

## The modules

Every module lists every preset and both chassis; `power`, `boot` and `name` are held under `personal`. `tests/modules-smoke.sh` checks each manifest.

| Module | Kind | What it does |
|---|---|---|
| `power` | changes a setting, root | Stops the Mac sleeping, so it stays reachable. Saves and restores the prior `pmset` values. |
| `boot` | changes a setting, root | Remote Login on, restart after power failure (`server` only). Reports FileVault as a fact. |
| `name` | changes a setting, root | Sets `LocalHostName` to the owner's answer on `server`; reports only on `shared`. Has `restore`. |
| `filevault` | changes none, root, verify only | Records the owner's choice (`on`, `off`, `keep`) and checks the disk state against it. |
| `autologin` | changes none, verify only | Reports auto-login and whether a real owner session exists after boot. |
| `tailnet` | changes none, verify only | Checks that one Tailscale variant is installed and signed in, and that a TCP connection to a peer (not a phone or a TV) works. Warns when this Mac's node key expires within 14 days. |
| `backup` | changes none, verify only | Reports Time Machine and detects common backup tools. |
| `home` | changes none, verify only, opt-in | Detects Home Assistant and related hubs, and whether they answer on localhost. |
| `qs` | changes none, verify only, opt-in | Detects quantified-self collectors (ActivityWatch, Screen Time and others): present, and on or off. |
| `energy` | changes none, root, default on | Writes one supervisor row (the energy sampler) and its data folder; verify says whether `bold-power` reads this Mac, whether the store is fresh, and which price rule is in force (`docs/parts/energy.md`). |
| `cpu` | changes none, root, default on | Writes one row for the root supervisor tree (`bold-cpu daemon`, the CPU ledger) and its data folder `/var/boldos-root/cpu`; remove takes the row out and keeps the numbers. `boldos prefs set cpu.ledger off` stops the recording. Verify has `ledger` (`fresh`, `stale`, `off`, `absent`), `mode` (`root` or `user`) and `accounted` (the last row's shares of busy time and its unread count), all info. It does not apply to the workstation profile, which has no root tree (`docs/parts/cpu.md`). |
| `tcc` | changes none, root, default off | Writes one row for the root supervisor tree (`boldos tcc run`, the consent-prompt watcher) and its data folder `/var/boldos-root/tcc` (mode 750, group admin); remove takes the row out and keeps the record. `boldos prefs set tcc.watch on`, then `boldos plan` and apply, starts it; `off` stops it. Verify has `watcher` (`fresh`, `stale`, `off`, `absent`), one `prompt` line per prompt that waits for a person (a warn, severity high, never red) or `none`/`unknown`, and `denied`, all info. It answers no prompt. Not on the workstation profile (no root tree) (`docs/parts/tcc.md`). |
| `battery` | changes setting, root, stationary laptop only | Writes one row for the root supervisor tree (`boldos battery run`) that tries to hold a plugged-in MacBook at `battery.limit` (80% by default; not shown on a real MacBook yet); remove turns charging back on. Verify has `method`, `holding`, `conflict` and `native_limit`, all info (`docs/parts/battery.md`). |
| `low-battery` | changes none, root, laptop only, default on | Writes one row for the root supervisor tree (`boldos battery low`): when the battery falls, also behind a weak charger, it tells every live agent-deck session at 20% and 10%, and puts the Mac to sleep at `battery.sleep-at` (5%). `boldos prefs set battery.low off` stops it. Verify has `mode`, `sleep` and `battery`, all info (`docs/parts/low-battery.md`). |
| `net` | changes none, root, default off | Writes one row for the root supervisor tree (`boldos net run`): it looks every two minutes whether this Mac is online, and writes down a lost network and the repair it would do. It does no repair yet. `boldos prefs set net.repair dry`, then `boldos plan` and apply, starts it. Verify has `mode`, `link` and `repairs`, all info (`docs/parts/net.md`). |
| `agents` | changes none, verify only | Detects the owner's agent tools for the needs list (`docs/parts/needs.md`). |
| `vm` | changes none, verify only | Reports the cores and memory that OrbStack and each Colima profile may use, and a saved setting that waits for a restart (`docs/parts/vm.md`, "Linux VM engines"). Every line is info. |
| `ssh-keys` | changes a setting, root, lockout risk, opt-in | Password logins over SSH off, with one sshd drop-in file. It needs a key that works, and `boldos confirm`; without the confirm BoldOS undoes it (`docs/parts/ssh-keys.md`). |
| `services` | changes a setting, root | Siri, Handoff, AirDrop and the reports to Apple, each off only when the owner sets `services.<group> off`. Saves and restores the earlier values. Every line is info until then (`docs/parts/services.md`). |
| `security` | changes none, root, verify only | Reports Gatekeeper, SIP, the firewall, Remote Apple Events, network time, Guest, the sharing services that are on, MDM or profiles, automatic security updates, AirDrop, sudo rules with no password, and the SSH server's login settings. Every line is info, with a severity and a why. |

Rules that hold for these modules:

- **A verify-only module never changes the setting it reports.** It has `guidance` and no `apply`. `filevault` alone
  has scripts: its `apply` records the owner's choice. BoldOS never changes FileVault, auto-login or Tailscale, and installs none of the tools.
- **`boot` owns `autorestart`.** `power` does not touch it. One owner means `remove` has one value to restore.
- **Remote Login** is the owner's preference `remote-login` (`boldos prefs`). With `unmanaged`, `boot` does not turn
  it on and never turns it off, and the checks read as the owner's choice. `boot` uses `launchctl`, not
  `systemsetup`, which needs Full Disk Access. `remove` turns it off only if it was off before apply and the
  preference is not `unmanaged`.
- **`filevault`, FileVault on: the SSH unlock at the pre-boot screen.** These are info lines, shown only when
  FileVault is on. Each one is a fact, never a failure:
  - `unlock_reach`: the unlocking device must be on the same local network. The tailnet starts only after the unlock.
  - `unlock_auth`: the pre-boot SSH accepts a password login only. Key-only SSH settings do not apply before the
    unlock.
  - `remote_login`: Remote Login must be on before the restart.
  - `network_link`: Ethernet is safest. WPA2-PSK or open Wi-Fi that this Mac has joined may work (macOS 26.5 or
    later; one report, not verified by BoldOS). 802.1X Wi-Fi does not work.
  - helperd adds `boot/filevault-owner`: is the owner's account in `fdesetup list` (yes, no or unknown)? That needs
    root, so the module script does not check it.
  - helperd's `boot/filevault-unlock` with FileVault on and no `fdesetup authrestart` is ok, severity low: FileVault
    on is the owner's choice. An answer that cannot be read stays red.
  - A pre-boot unlock is not a login: it does not start the owner's GUI session or auto-login (from a report; not
    verified by BoldOS).
- **`name`** never touches `ComputerName` or `HostName`.
- **`backup`** never opens a vendor's config, key or account file and never runs a vendor tool. A stale backup is red
  only when the owner chose Time Machine. The threshold is the preference `backup-stale-days`.
- **`home`** sends only a plain GET to loopback. `modules/home/ha-row.example.json` is an example supervisor row for
  Home Assistant in a container. BoldOS downloads nothing. The owner adds the row.
- **`qs` never reads recorded data.** No events, no database, no export, no coordinate. Its only requests are two
  ActivityWatch GETs on loopback. `tests/modules-homeqs.sh` proves the rule with canary files and a request log.
- **`agents`** never runs the tools it detects and never opens their settings, keys or transcripts.
- **`security`** is report only: no line is red and nothing is changed. A state it cannot read is `unknown`, severity
  info. It does not call `systemsetup`, which needs Full Disk Access. It keeps only the count of configuration
  profiles, never a name. A profile or MDM enrollment reads "managed by a profile, not changed by BoldOS".
  On an agent Mac the owner turns many of these off on purpose. So a line states the fact and its effect in a few plain words, for example "off: apps from anywhere
  can open". It has no alarm words, and a change hint reads "To change: ...". A normal agent-Mac choice is `info`. A
  state that is rarely a choice is at most `low`. No check is `medium` or `high`: none of these states is a sure sign
  of trouble, because BoldOS cannot tell the owner's change from someone else's. `tests/modules-security.sh` holds
  the rule.

  | Check | Severity when | Why it is not higher |
  |---|---|---|
  | `gatekeeper` | `off`: low | The owner can turn it off for tools that are not notarized. It is not a usual agent-Mac choice, so it is not info. |
  | `sip` | `off` or `partial`: info | Test and agent Macs turn SIP off on purpose. |
  | `firewall` | `off`: info; `block-all`: info, and the detail says it also refuses Remote Login | A home router or a tailnet is in front of most agent Macs. |
  | `firewall_stealth` | always info | It only hides the Mac from ping. |
  | `remote_apple_events` | `on`: info | A sharing service: the owner's choice. |
  | `network_time` | `off`: low | Rarely a choice; a wrong clock breaks TLS and sign-in tokens. |
  | `guest` | `on`: low | Rarely a choice on an agent Mac. |
  | `sharing` | always info, whatever is on | Each sharing service is the owner's choice. |
  | `managed_by_profile` | always info | A fact: BoldOS does not fight a profile. |
  | `security_updates` | `off` (a check, security responses or XProtect data turned off): info | Updates set to manual are an owner's choice. The detail names each key that is off. Automatic macOS installs are named as the owner's choice, never rated. |
  | `macos_patches` | `missing`: low | Only on a Mac with OpenCore Legacy Patcher (its version is in NVRAM). A macOS update removes the root patches, and only a person can put them back. |
  | `patched_mac_updates` | `on` (or not set): low | Only on such a Mac: a macOS update that installs by itself can stop it from starting. BoldOS never downloads or installs macOS, on any Mac (`tests/no-macos-update.sh`). |
  | `update_check` | more than 30 days since the last successful check: low | Not a setting; it can mean the Mac cannot reach Apple. The date is cached; nothing goes to the network. |
  | `updates_pending` | always info | The cached count can hold betas and app updates. |
  | `airdrop` | `everyone`: info | Only devices close by can offer files, and an offer must be accepted. |
  | `sudo_nopasswd` | a rule with no password for all commands: low | Often the owner's choice on an agent Mac, and BoldOS cannot tell who wrote the rule. Counts only, never a rule's text. Root only. |
  | `ssh_password_auth` | `on`, `some` (a `Match` rule): info (only when Remote Login is on) | It is macOS's default and a usual owner choice. |
  | `ssh_root_login` | `yes`, `some` (a `Match` rule): low (only when Remote Login is on) | Rarely a choice; macOS keeps root without a password unless someone set one. |

  FileVault and auto-login stay in their own modules, as the owner's choice.
- **`home`, `qs`, `ssh-keys` and `tokens` are opt-in.** Each has `opt_in = true` in its `module.toml` and a preference,
  `module.<name>`, that is off by default. `boldos prefs set module.qs on` turns one on.
  `tokens` only checks that transcript folders and the owner's token store exist; the counting is the owner's own
  `boldos tokens scan` (`docs/parts/tokens.md`). Until then the module is not
  part of `plan`, `apply` or `verify`.

The checks of each module are in its `verify.sh`. `boldos verify <module>` prints them.

Exposure (`expose.tailnet`, `expose.off`) is not a module command. It is a set of helperd verbs
(`crates/bold-helperd/src/expose.rs`). The `tailnet` module checks only the Tailscale side.

## The survival test: `boldos survive`

The survival test proves that the box comes back from a reboot with nobody logged in.

```sh
boldos survive pre             # verify everything, save the baseline, arm the one-shot job
sudo shutdown -r now           # the owner reboots; nobody logs in
boldos survive --json   # after boot: the report and the badge
```

- **`pre`** refuses to arm when a check is red: a red baseline proves nothing. It saves
  `<state>/survive/baseline.json`: the verify lines, the boot time, every supervised `expect: up` row with its pid,
  and the state hash. It installs the one-shot LaunchDaemon `co.boldos.survive-post`.
- **`post`** runs from that job at boot, as root, with no login. It does not need helperd. It waits up to 300 seconds
  for the box to come green.
- `post` passes only with a changed boot time, zero red checks, every baseline row on a new pid, and every `health`
  command of those rows passing.
- `post` writes `survival-<timestamp>.json` and `.md` under the state root, then removes its job.
- **The state hash** is a SHA-256 over the release version, the registry, the receipts and the macOS build. A
  report carries the hash of the state it proved.
- **The badge** is `proven`, `skipped`, `stale`, `failed` or `never`. It reads `proven` only while the state hash is
  the report's hash. A committed transaction, a registry change, an update or a macOS update makes it `stale`.
- A health command that exits 0 with a first line `skip: ...` is a skip, not a pass. The badge then reads `skipped`:
  no generation ran.

The code is `crates/bold-helperd/src/survive.rs`.

## What you can do

Use `boldos`: `plan`, `verify [module]`, `setup`, `module repair`, `confirm`,
`survive pre` and `survive`. `boldos schema verbs` prints the verbs, their arguments and their tiers.

## Files and state

`$BOLD_STATE` is helperd's state root. Its default is `/Library/Application Support/BoldOS`. A module writes only
there. The supervisor's state root is a different directory (`docs/parts/supervisor.md`).

| Path | Holds |
|---|---|
| `/Library/BoldOS/current/modules/<name>/` | The installed module: `module.json` and the scripts. Root-owned. |
| `$BOLD_STATE/profile` | The preset of the last apply. |
| `$BOLD_STATE/decisions.json` | The setup answers and the owner's preferences. One compact line, mode 0644. |
| `$BOLD_STATE/modules/<name>/` | Prior values and records of one module. |
| `$BOLD_STATE/receipts/module-<name>.json` | The receipt of an applied module. |
| `$BOLD_STATE/receipts-owed/<txn>.json` | Receipts that a confirmed change still owes. |
| `$BOLD_STATE/survive/` | The survival baseline and the one-shot job's log. |
| `$BOLD_STATE/survival-<timestamp>.{json,md}` | The survival reports. |

## Limits and not verified

- The survival test does not cover a real power cut: `autorestart` is verified as a setting only.
- It does not cover the pre-boot unlock with FileVault on.
- It is not run on a laptop.
- It is not run with the `shared` preset on a daily-use Mac.
- `power` and `boot` have no `restore` command. A failed repair, or a failed second apply, of them can end `partial`.
- With FileVault on, a power cut leaves the Mac at the pre-boot unlock screen until someone unlocks it, at the
  keyboard or by SSH from the same local network. BoldOS reports FileVault and never changes it.
- Not verified by BoldOS: the pre-boot SSH unlock itself, its Wi-Fi limits, and that the tailnet is down before the
  unlock (an inference: `tailscaled` starts after the Data volume unlocks).
- `qs` asks CoreLocation, through `osascript`, whether Location Services are on: the flag's file is readable by root
  only. Not verified: the `off` answer on a real Mac.
- `qs` reads each bucket's `last_updated` from the list. `aw_fresh` warns when the newest window or afk bucket is over
  an hour old, counted from the last boot or wake. Other watchers may be quiet for days and are not judged.
- `backup`: the Backblaze report folder comes from a public community write-up, not from the vendor's documentation.
  It is not verified on a real Mac.
- `backup`: `tmutil latestbackup` needs the disk mounted and can need Full Disk Access. Then the date is the newest
  `SnapshotDates` entry of `/Library/Preferences/com.apple.TimeMachine.plist`. The line reads `denied` when that file
  cannot be read, and `unavailable` when neither source has a date, both as a warning.
- `backup`: restic's snapshot age needs the repository password, so it is not reported.
- `home`: the module probes loopback only. A Home Assistant OS VM with its own address reads as not reachable.
- `agents` has no shell test. `crates/bold-helperd/src/needs.rs` checks that each detect check is named in
  `verify.sh`.
- The fixed key order of a verify line stays, because scripts outside the runner may read the lines with `sed`.
- The modules `services`, `updates` and `cloud` are planned, not built.
- `security`: no line says "this macOS no longer gets security updates". Apple publishes no end date for a macOS
  version, so it cannot be read offline. It is not reported. Opsek (`docs/history/prior-art/opsek.md`) has no offline
  method either. `update_check` shows whether updates still arrive.
- `security`: `airdrop` reads the console user's preferences. With nobody logged in it reads `unknown`.
- `security`: `sudo_nopasswd` does not join a rule continued with `\`, and reads only global `Defaults !authenticate`.
  `ssh_*` read `sshd -G`, which applies no `Match` rule except `Match all`. The files are read only to find `Match`
  rules: one that sets password or root login to `yes` gives `some`, and any other is named in the detail and not
  judged. When `sshd -G` gives no answer (an unreadable drop-in, `Match LocalPort`), both read `unknown`.
- `security`: the network-time switch is `TMAutomaticTimeOnlyEnabled` in timed's preferences. Without root it reads
  `unknown`. A fresh Mac has no key, and `systemsetup -getusingnetworktime` says On there (macOS 27.2.1, seen
  2026-12-17). So, as root, a missing key reads `on`, and the detail says it is the macOS default.
- `security`: the probes are tested with fake commands only. These are not verified on a real Mac as root: the
  network-time switch when the owner set it (the key present), the `profiles list` count, the Remote Management file, the sudoers count and the managed `SoftwareUpdate` file. Media Sharing reads `on` only while `mediasharingd` runs,
  which is a guess.

## Where the code is

| Path | Owns |
|---|---|
| `modules/<name>/` | One module: `module.toml` and its scripts. |
| `modules/lib/common.sh`, `modules/lib/probe.sh`, `modules/lib/sshd.sh` | The shared shell helpers. |
| `scripts/modules-json.sh` | The compile step from `module.toml` to `module.json`. |
| `crates/bold-helperd/src/manifest.rs` | The manifest parser and the chassis filter. |
| `crates/bold-helperd/src/modrun.rs` | Run a command, read verify lines, compare states. |
| `crates/bold-helperd/src/txn.rs` | The transaction, the rollback and the receipts. |
| `crates/bold-helperd/src/survive.rs` | The survival test and the badge. |
| `tests/modules-smoke.sh`, `tests/modules-v010.sh`, `tests/modules-backup.sh`, `tests/modules-homeqs.sh`, `tests/modules-security.sh`, `tests/modules-ssh-keys.sh`, `tests/modules-net.sh`, `tests/modules-low-battery.sh`, `tests/modules-settings.sh`, `tests/modules-services.sh` | The module tests, with fake tools and a fake root tree. No real module runs there. `modules-settings.sh` holds the dry-run, saved-value and "say what changes" rules for `power`, `boot` and `name`. |
| `tests/helperd-manifests.sh` | The manifests compile and helperd parses them. |

History: `docs/history/architecture-v0.1.md` (sections 6 and 10), `docs/history/contract-v1-full.md` ("Survival").
