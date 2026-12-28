# The pkg installer and uninstall

BoldOS installs from one signed, notarized `.pkg`. The pkg puts the code on the Mac, makes two hidden role users,
loads six background jobs and stops there: it changes no macOS setting. Settings change later, after the owner
approves a plan. `sudo boldos uninstall` removes BoldOS from the receipts that the install wrote.

How the pkg is built and signed, and how an update works, is in `docs/parts/update.md`. The test procedure on a real
macOS is `docs/pkg-vm-test.md`.

## What the pkg installs

The payload is two places only:

- `/Library/BoldOS/releases/<version>/`: all first-party code, root-owned.
- `/Library/BoldOS/bin/`: the stable launchers. launchd plists and `/usr/local/bin/boldos` point at them.

A versioned path means an install never overwrites running code. Third-party components are not in the pkg; an app
install downloads and checks them later (`docs/parts/apps.md`).

`postinstall` adds the rest:

| What | Where |
|---|---|
| The role users `_boldsvc` and `_boldweb`, the group `_boldctl` | The local directory |
| Six LaunchDaemons: `co.boldos.{helperd,web,supd,rootsupd,appsupd,lifeboat}` | `/Library/LaunchDaemons/` |
| The link `current` | `/Library/BoldOS/current` |
| The command | `/usr/local/bin/boldos` (a link to the launcher) |
| The app `BoldOS.app` (a copy, not a link) | `/Applications/` |
| The update anchor | `/Library/BoldOS/anchor/` |
| The state root | `/Library/Application Support/BoldOS/` |
| The data root | `/var/boldos/`, `/var/boldos-web/` for the dashboard, and `/var/boldos-root/` for the root supervisor tree |

The Welcome pane tells the owner the same list (`scripts/release/pkg/welcome.html`). The Conclusion pane tells the
owner to open `BoldOS.app` to reach the dashboard.

## The role users

- `_boldsvc` runs the supervisor and every app and workload row. Its home is `/var/boldos`.
- `_boldweb` runs the dashboard. Its home is `/var/boldos-web`.
- `_boldctl` is the control group. Its members are `_boldweb` and the install owner. The helper socket is
  `root:_boldctl`.
- Both users are hidden, cannot log in (`UserShell /usr/bin/false`, password `*`) and have the primary group
  `nogroup`. So a role user has no group rights except `_boldctl` where listed.
- The ids are the lowest free ids from 900 to 999 (next section). Each account's receipt records its id.
- helperd, the lifeboat and the root supervisor run as root (their plists name no user).
- The app user pool's users (`_boldapp<n>`) are hidden accounts too. helperd makes them at `app install`, not the
  pkg, and only the uninstall deletes them (`docs/parts/apps.md`, "The app's own user").

## The account ids

A new BoldOS user or group (the role users, the group, the app user pool in `docs/parts/apps.md`) takes the lowest
free id from 900 to 999 (`ID_MIN`, `ID_MAX` in `scripts/release/pkg/names.sh`). Each is hidden (`IsHidden 1`).

Why this block:

- **Not 200-400.** Apple adds hidden system accounts there in a macOS update. macOS 15 took 301-304 and overwrote
  the build users that another installer had made there.
- **Above 500, away from people.** macOS gives the first person account 501 and counts up, so a home Mac rarely
  passes the low 500s. Directory services and managed Macs often use 1000 and up. The 900s sit between the two.
- **100 ids** hold the two role users, the group and the pool.

An install made before keeps its ids from 200-400. The scripts accept a role account in either block
(`is_boldos_id` in `lib.sh`), and never treat an id outside both as BoldOS's: root (0) and a person stay out.

**Making an account.** `postinstall` sets every attribute of a user first and its `UniqueID` last, so an account cut
short has no uid, and the next run finishes it. A user that exists already is checked first (`lib.sh account_uid`:
its receipt is its user receipt, its uid is in a BoldOS block, it has the uid and GeneratedUID its receipt recorded,
and no other user holds the uid). Only then does it keep its uid and get every other attribute set again (each
`dscl . -create` sets one value). An existing account that is not the one BoldOS recorded (an uninstall with
`--leave-accounts` keeps such an account and its receipt) gets no write at all: no Password, home, shell or group.
Its receipt stays, the install warns and goes on, and `boldos verify` has the red line. The group `_boldctl` is
checked the same way (`lib.sh group_ok`) before it is hidden (`IsHidden 1`, also on both update paths) or given
members. Then a read-back: the name holds its id, and no other account does. A directory listing that fails
or has no `root` (`lib.sh id_list`) is a failure, never "no id is used".

`postinstall` writes the id into each account's receipt (`"uid"`, `"gid"`), the account's `GeneratedUID` (`"guid"`),
and how the id was known (`"id_baseline"`): `created` when this run made the account, `found` when the account was
there before (an update, the namespace move, or an install over accounts an earlier uninstall left). Every upgrade
path writes the ids and GUIDs that an older install did not record, the namespace move and an older install's
`_boldlog` included, but only for an account that passes the same identity check. An id recorded before the
baselines gets `found`. An empty or malformed GeneratedUID is a failure (a warning on an upgrade), never a receipt
without one. A `found` id is the one the account had at that upgrade: a change made before it cannot be seen.

**The check.** `boldos verify` has one line per account receipt (`accounts`, check `user.<name>` or `group.<name>`).
It is green when the account exists, has its recorded id and GeneratedUID, and no other account holds that id. A
`found` id is green with the detail "baseline recorded at upgrade". It is red when the account is missing, has
another id, shares its id, or has another GeneratedUID (the account was made again), and when a receipt cannot be read
or is not JSON (`receipt.<file>`). The line changes nothing. Its detail gives the step that
gives BoldOS its accounts back: `sudo boldos uninstall` in Terminal at the Mac's screen, then a new install. The data
is kept, and the new accounts take ids from 900 to 999. The survival test (`boldos survive`, `docs/parts/modules.md`)
reads the same lines, so a reboot proof after a macOS update covers the accounts.

### When an id collides

A macOS update can change the id of a BoldOS account, or give the same id to an account of its own. `verify` is then
red. The uninstall does not delete such an account by itself, because it cannot prove whose it is. A person decides:

1. In Terminal at the Mac's screen, run `sudo boldos uninstall`. It removes BoldOS, keeps the data (given to root), and
   exits 3 with a line `left: user <name>` (or `left: group <name>`). The receipt of that account stays.
2. Read the live account: `sudo dscl . -read /Users/<name> UniqueID GeneratedUID` (a group: `/Groups/<name>
   PrimaryGroupID GeneratedUID`). Compare its GeneratedUID with `"guid"` in
   `/Library/Application Support/BoldOS/receipts/user-<name>.json` (a group: `group-<name>.json`).
3. **The same:** it is the account BoldOS made, and only its id was changed or shared. Run
   `sudo dscl . -delete /Users/<name>` (a group: `/Groups/<name>`) and click Allow. This deletes the directory record
   only: no file, and not the other account that has the id.
   **Different, or no `"guid"` in the receipt:** something else may have made it. Do not delete it. There is no
   procedure for this case: BoldOS cannot use that name until someone finds out what made the account.
4. Install BoldOS again. It makes the account with a free id from 900 to 999 and takes the kept data over. `postinstall`
   drops the old id and GeneratedUID from the receipt when it makes an account that does not exist (`lib.sh
   forget_id`). Run `boldos verify`: the line is green.

Files the old id owned outside BoldOS's kept data (temp files) stay. The steps ran against the fake root in
`tests/pkg-scripts.sh` (7a6b), not on a real Mac with a real collision.

## The state layout

| Path | Owner | Holds |
|---|---|---|
| `/Library/BoldOS/releases/<version>/` | root | One release (contents below) |
| `/Library/BoldOS/current`, `previous`, `bin/` | root | Links and launchers |
| `/Library/BoldOS/components/` | root | Verified third-party programs |
| `/Library/BoldOS/anchor/` | root | The pinned Team ID, the feed URL, the bad-version list |
| `<state>/` | root | The state root (contents below) |
| `<state>/data/` (`models`, `apps`), `<state>/secrets/` | `_boldsvc` | User data |
| `/var/boldos/` | `_boldsvc` | `sup`, `logs`, `events`, `staging`: supervisor state, row logs, downloads |
| `/var/boldos-web/` | `_boldweb` | The dashboard's own state |
| `/var/boldos-root/` | root:wheel | The root supervisor tree: `logs`, `events`, and `root-sup` (made by the supervisor) |
| `/var/run/boldos/helper.sock` | root:`_boldctl` | The helper socket. helperd makes it at each start |

- `<state>` is `/Library/Application Support/BoldOS`.
- A release holds `bin`, `libexec` (s6, `launch/<name>`: the launcher, one signed copy per name, `uninstall`,
  `lib.sh`, `plists.sh`), `modules`, `catalog`,
  `share`, `licenses`, `BoldOS.app`, `VERSION` and `DIGESTS`.
- The state root holds `install.json`, `pre-install.json`, `status.json`, `install.jsonl`, `AGENTS.md`, and the
  directories `receipts`, `registry`, `config`, `modules`, `plans`, `approvals`, `jobs`, `journal`, `lifeboat`,
  `logs`, `events` and `update`. Other parts add their own (for example `vault`, `docs/parts/secrets.md`).

The exact directories and modes are in `make_dirs` in `scripts/release/pkg/postinstall`. An agent never reads a
state path: `boldos status --json` reports the state.

**Receipts.** Before `postinstall` makes a user, a group, a directory, a plist, a launchd job, a link or the app, it
writes one JSON file in `<state>/receipts/` with the kind in the file name. Uninstall works from these files only.
A directory receipt can carry a keep class (`data` or `logs`); a plain uninstall keeps those directories.

## Preinstall: refuse first

`preinstall` checks everything, prints each reason, and changes nothing on a refusal. It refuses when:

- the Mac is not Apple silicon (Intel is refused; the Installer's `hostArchitectures` is `arm64` too);
- macOS is older than the floor, macOS 26 (`MIN_MACOS_MAJOR` in `scripts/release/pkg/names.sh`; the Installer's own
  check says the same);
- the free disk is under the floor, 15 GiB (`MIN_FREE_GIB` in `names.sh`; the Installer says so itself, before it starts);
- the target is not the startup disk;
- `/usr/local/bin/boldos` or `/Applications/BoldOS.app` exists and is not BoldOS's;
- a `co.boldos.*` launchd job is loaded and has no BoldOS receipt (the lifeboat job that an update made is the one
  exception);
- a journal is open: a change is in flight;
- a user `_boldsvc` or `_boldweb`, or a group `_boldctl`, exists without a BoldOS receipt;
- no install owner can be found.

Then it writes `<state>/pre-install.json` once: the record of the Mac before BoldOS, with the owner.

Hardware and OS floors, and what was tested, are in `docs/hardware.md`.

## The install owner

The install owner is the person who joins `_boldctl` and whose uid helperd accepts. `find_owner` in `lib.sh` looks
in this order:

1. The owner that an existing install recorded in `install.json`.
2. The file `<state>/install-owner` (one user name; a root-owned regular file with no group or other write).
3. The first ancestor process of the installer that is not root.
4. `SUDO_USER`, `USER`, then the console user.

An owner must exist, have a uid of 500 or more, and not be a role account.

**A headless first install** (over ssh, nobody at the console) finds no owner: `installd` runs the scripts, so every
ancestor is root. An administrator names the owner first:

```sh
sudo sh -c 'd="/Library/Application Support/BoldOS"; mkdir -p "$d" && echo <user> > "$d/install-owner"'
```

`postinstall` deletes the file once `install.json` names the owner.

## Postinstall

`postinstall` has three roads. Each step writes one JSON line to `<state>/install.jsonl`.

**A fresh Mac:**

1. Find the owner.
2. Write the account receipts, then make the group and the two users.
3. Make the directories and set their modes. A kept directory from an earlier uninstall is adopted whole: the tree
   goes back to its receipt's owner by name.
4. Write `install.json` and an empty registry. Copy `AGENTS.md` for agents.
5. Install the update anchor, when the release carries one.
6. Write the lifeboat's rules in dry run, scoped to `_boldsvc`. An existing rules file is kept.
7. Render the six plists (`plists.sh`), lint each, and move each into place.
8. Point `current` at the release. Link `/usr/local/bin/boldos`. Copy `BoldOS.app`.
9. Bootstrap helperd, the dashboard, the supervisor, the root supervisor and the lifeboat. Both registries are empty.
10. Write `status.json` with `state: needs_decisions`, `installed_at` and `state_at` (the same time). It names no
    release: an update switch does not rewrite this file, so a release there goes stale. The release is the one
    `current` points at (`boldos status` `version`). helperd keeps `installed_at` and moves `state_at` each time
    `state` changes. Until 2026-12-17 the pkg wrote the install time as `ts`. On a Mac with such a file, `boldos status`
    shows it as `installed_at`, and helperd's next write of the file stores it under that name. That file has no
    `state_at` until its state next changes. Schema: `docs/schemas/status-file.json`.

The box then waits for the owner's decisions: `sudo boldos setup --answers <file>` or the dashboard (`docs/use.md`).

**Install from the feed.** `scripts/release/install-from-feed.sh` fetches the pkg from the signed public feed,
checks the feed and the pkg as helperd does for an update, runs `installer`, and can run the first setup with
`boldos setup --answers <file> --passphrase-stdin` (`docs/parts/update.md`, "First install from the feed"). It takes
this road. It needs an install owner like any first install: with no person at the console, write
`<state>/install-owner` first (below).

**A Mac that already runs BoldOS:** `postinstall` only stages. It writes `staged.json`, installs a missing anchor,
replaces `BoldOS.app`, and hands the switch to helperd (`docs/parts/update.md`). It restarts no job and makes no
user. It leaves one old job alone: the battery module's own LaunchDaemon `co.boldos.battery` (a root job that the
module wrote before the root supervisor tree existed). helperd removes it, not the pkg, once the new release runs
(`rootsup::retire_old_battery`, at its start and after a switch ends), so a rolled-back update keeps the daemon its old
release needs. It first records `laptop.use stationary` (this Mac ran the charge limit), boots the job out (which turns
charging back on) and removes the plist. Run `boldos module repair battery` to start the row in the root tree.
`preinstall` accepts that job without a receipt when its program is `/Library/BoldOS/bin/boldos`. helperd makes the root supervisor's plist and
folders on its first start after such an update (`rootsup::reconcile`).

**A Mac on the old launchd namespace (`com.boldos`):** `postinstall` moves it to `co.boldos` itself, with no switch.
It stops the old daemons and the role users' processes, renames each app's session agent, removes the old plists
and pkg receipts, writes and loads the new plists, and removes `previous`. There is no soak and no rollback: the old
release cannot run under the new labels. `preinstall` refuses this move when helperd runs the Installer
(`boldos update apply`), and when a dead-man or a survival job of the old namespace is armed.

**Guards in the scripts:**

- A script changes a real Mac only as root with `BOLD_REAL_INSTALL=1`. The pkg scripts set it only when the
  Installer's `INSTALL_PKG_SESSION_ID` exists. `BOLD_TEST_DESTROOT=<dir>` is the fake root for tests.
- Root never changes the mode or owner of a symlink, and never chowns a file with a second hard link.
- A script deletes and adopts only BoldOS's own paths (`safe_path` in `lib.sh`).
- Long work (a model pull, an app download) is never in a pkg script. It runs later as a job.

## Uninstall

```
sudo boldos uninstall [--dry-run] [--purge] [--keep-settings] [--yes] [--leave-accounts]
```

The CLI runs `/Library/BoldOS/current/libexec/uninstall` in place, as root. It does not go through helperd: the
account deletes need the caller's terminal (see "Account deletes on macOS 27"). The script is idempotent: a receipt
goes when its step is done, so a second run resumes.

The order:

1. **Refuse while a change is in flight.** A loaded dead-man job means an update or a settings change is running.
   The run exits 75 and removes nothing.
2. **Lift the lifeboat's demotions.** The script sets the lifeboat's rules to dry run and waits up to 45 s for the
   lifeboat to report no demotions. It keeps a copy of the owner's rules.
3. **Boot out the jobs**, the lifeboat first, then the supervisor, the dashboard and helperd.
4. **Stop the role users' processes** by uid, never by name: SIGTERM, up to 10 s, then SIGKILL. A boot-out does not
   stop a process that left its job. The app user pool's users (`_boldapp<n>`, each with a receipt) are stopped too,
   and their files in the temp dirs are deleted (`find -x <dir> -user <uid> -delete` as root; a second
   `find` then decides whether a file is left, and an empty or locked folder does not count). Only an account that
   is the one BoldOS recorded is stopped, swept or deleted (`lib.sh account_uid`): its uid in a BoldOS block (a pool
   user: 900-999), the receipt's uid and GeneratedUID when it recorded them, and no other user on that uid. Any other
   account under one of these names is left as it is, with its receipt, and the run ends with exit 3 and a `left:`
   line for it. The receipt must be the account's own (its kind and name), and a uid or gid it holds must be a
   number: a corrupt receipt is not read as an old one without an id. An account whose temp files were not all
   deleted is not deleted either.
   A receipt goes only when `dscl` says there is no such record (`eDSRecordNotFound`) or the delete succeeded: a
   read that fails another way keeps the account and its receipt, with a `left:` line and exit 3.
5. **Delete the pool users, then the role users.** Only this step deletes a pool user: helperd cannot. A refusal stops
   the run here (next section).
6. **Remove the Spotlight exclusions that BoldOS made** (next section), while `bold-mdexclude` is still installed.
7. **Remove each app's session agent** (also a package's session row: the VM of Mes; the script waits until it has
   ended, its `ExitTimeOut` and 30 s at most) and the components, the owner's kept commands (`boldos keep`), and what
   `boldos skill install` wrote in the owner's home. Root does not edit a file there, because the owner controls each
   folder on the way. The script runs `boldos skill remove` as the install owner, through the supervisor's checked drop
   (`bold-sup drop-exec`), before the payload goes. When that fails, the uninstall goes on and says what to delete by
   hand. Only the install owner's home is done: another user runs `boldos skill remove` first. Not run on a real Mac.
8. **Run each module's `remove`**, last applied first. This restores the OS settings. `--keep-settings` skips it.
9. **Remove the plists, the CLI link, `BoldOS.app`** (only ours, by bundle identifier), the payload and
   `/var/run/boldos`.
10. **Remove the directories** and the rest of the state root, except the kept data.
11. **Give the kept data to root**, delete the group (only the one BoldOS recorded, `lib.sh group_ok`), and run
    `pkgutil --forget` for every BoldOS pkg identifier.

Until the account deletes pass, every exit puts the Mac back: the owner's lifeboat rules return and the booted-out
jobs load again.

### Spotlight exclusions

`boldos spotlight exclude` adds a folder to Spotlight's exclusion list (System Settings, Spotlight, Search Privacy)
and keeps a receipt, `<state>/receipts/spotlight-<place>.json` (`docs/parts/disk.md`). The uninstall removes
exactly the entries that these receipts name:

- It removes them on a plain uninstall and on `--purge`. They are changes that BoldOS made to the Mac, not data.
- `--keep-settings` keeps them, as it keeps the modules' settings. The output names each one.
- An entry with no BoldOS receipt stays. That includes an entry that was in the list before BoldOS excluded the same
  folder: `exclude` writes no receipt for it.
- A receipt whose entry is not in the list any more is dropped. No change is sent.
- Each removal goes through `/Library/BoldOS/bin/bold-mdexclude remove`. It counts only when the list read back no
  longer has the path.
- A removal that fails does not stop the uninstall, and the exit code does not change. The output names the path
  and the reason, again in the last lines, and says where to remove it: System Settings > Spotlight > Search
  Privacy, select it, then click the minus button. The same is true when `bold-mdexclude` is missing or cannot read
  the list.
- A path with a quote or a backslash in it is not read from the receipt. It is reported the same way.

### What a plain uninstall leaves

- `/var/boldos`, `<state>/data`, `<state>/events`, the audit files and `<state>/install.jsonl`.
- `<state>/vault`, the secrets vault (root only).
- All of it is owned by `root:wheel`, with no group write and no access for others. The last lines print each kept
  path and its size.
- The supervisor's disk ballast is filler, not data. It goes on every uninstall.

`--purge` deletes the kept data too, the vault included. It shows the sizes first and asks the owner to type
`purge`. Without a terminal it needs `--yes`. It is the only flag that deletes user data.

A reinstall finds the kept data and adopts it by receipt, by account name. It does not reuse uids by number.

### Exit codes of the script

The header of `scripts/release/pkg/uninstall` owns the list. The ones an owner meets:

- 0: done.
- 75: an update or a settings change is in flight. Try later.
- 3: a person must act. macOS refused the account deletes, or a module had no `remove` script.
- 1: a step failed and the run stopped. The receipts for what is left stay.

## Account deletes on macOS 27

macOS 27 refuses a user delete unless the responsible process has the privacy right to administer the computer.
Root is not enough. The gate is TCC, not the account. A group delete is not gated. Creating and changing users
still works as root.

- **From Terminal at the Mac's screen**, macOS asks once: "Terminal would like to administer your computer". After
  Allow, the delete works. The uninstall says this before the first delete, and waits for the click. On the M6 (macOS
  27.3, 2026-12-27) macOS asked again at the uninstall, 18 minutes after an Allow for the same Terminal.
- **Over ssh**, there is no screen for the prompt, and macOS refuses (`eDSPermissionError`, -14120).
- **From a LaunchDaemon** it can never be granted. So helperd has no working `uninstall` verb, and the dashboard
  cannot uninstall.
- `sysadminctl -deleteUser` logs the same error and exits 0. Never trust its exit code.

What the uninstall does about it:

- The user deletes come early, while the CLI and the release still exist. A refusal stops the run with exit 3 and
  removes nothing else. BoldOS runs again as before.
- The message gives the step that finishes it: open Terminal on the Mac itself (at the screen, or by Screen
  Sharing), run `sudo boldos uninstall`, and click Allow.
- `--leave-accounts` goes on past a refusal. Everything else is removed, the account receipts stay, and the run ends
  with exit 3 and one `left:` line per account. The accounts are hidden and own nothing. A reinstall reuses them.
- `--leave-accounts` does not keep the accounts. The uninstall still tries each user delete, and the flag acts only
  when macOS refuses one. Where macOS allows the deletes, the `_bold` users go with or without the flag, and the run
  ends with exit 0. The delete of the group `_boldctl` is tried in every case; macOS does not gate it. On the test
  Mac (2026-12-17, macOS 27), `--purge --yes --leave-accounts` removed the users and the group. macOS allowed the
  deletes, so the flag had nothing to do. Why macOS allowed them there is not checked. An earlier Allow for
  Terminal, or SIP being off on that Mac, are possible causes; a run on 2026-12-14 saw the same result
  (`docs/history/resource-guard-full.md`). No flag keeps the accounts on purpose. A reinstall creates them again.
- To remove a left account later: in Terminal on the Mac itself, run `sudo dscl . -delete /Users/<name>` and click
  Allow.

BoldOS must not borrow the privacy rights of another program to get around this gate.

## Limits and not verified

Install:

- The pkg is arm64 only. Intel support is not built and not tested.
- The floor is macOS 26. Every run on a real Mac was on macOS 27. The pkg scripts ran in one macOS 26 VM, on an
  unsigned pkg.
- The pkg does not open the dashboard after the install. The owner opens `BoldOS.app` or runs
  `boldos dashboard link`.
- A pkg over a broken install does not repair it. It is an update: it stages the release, and `update apply` fails
  when the supervisor is down. Repair is uninstall, then install.
- The namespace move from `com.boldos` is built and tested in the fake root. It is not run on a Mac.
- A double-click install in Installer.app ran on the signed 0.4.2 pkg, downloaded with Safari, with Gatekeeper on: one macOS
  27.3 VM and one macOS 26.6 VM, 2026-12-26. Not on a real Mac.
- **The account ids** are tested in the fake root only. Not verified on a real Mac: that macOS never gives out an id
  from 900 to 999 itself, and which id System Settings gives the next person account once BoldOS holds ids in the 900s.
  Also not verified on a real Mac: the text a real `dscl . -read` prints for a missing record (the scripts read
  `eDSRecordNotFound` or `-14136` as "absent", and anything else as an error), that `dscl . -list /Users UniqueID`
  prints a record with no `UniqueID` as its name alone, and that a record made by `dscl . -create /Users/<name>` has
  a GeneratedUID before its `UniqueID` is set. The fake `dscl` in `tests/pkg-scripts.sh` models these.
- An install whose account collides with an Apple account is not moved by itself: `verify` turns red and names the
  uninstall and reinstall that moves it. An automatic move would chown every file the old id owns while the services
  run.

Uninstall:

- The full uninstall ran in Terminal on a real M6 with macOS 27.3 (2026-12-27, `--purge --yes`), with Allow clicked by
  Screen Sharing: exit 0, no account left, also with Mes's iMessage VM running.
- Not tested: a grant of Full Disk Access to Terminal or to remote users, a pkg opened in Installer.app, and a PPPC
  profile from an MDM. It is not verified that Full Disk Access covers this right.
- **A partial account delete, then a reboot.** When macOS deletes one role user and refuses the next, the run stops
  and does not load the daemon whose user is gone. Its plist stays, so after a reboot launchd retries it every 10 s
  until `sudo boldos uninstall` runs again at the screen. Nothing is lost.
- **A demotion that the lifeboat did not lift in time.** The run says so and goes on. A process still in the
  background band stays there until it exits or the Mac restarts.
- **A power change with no receipt yet.** A power apply that has saved its prior values but written no receipt is
  invisible to the in-flight check. An uninstall in those seconds can delete the prior values.
- A module with no `remove` script keeps its receipt and its saved prior values. Its OS settings are not restored,
  and the run ends with exit 3.
- **The Spotlight step is tested only in the fake root**, with a fake `bold-mdexclude`. It is not run on a Mac. The
  shell has no time limit on `bold-mdexclude`; the program bounds its own waits (about 7 s for one change).

- The install from the feed (`install-from-feed.sh`) ran only against a local fake. It was not run on a Mac.

Tests: `tests/pkg-scripts.sh` runs the three scripts against a fake root with fake `dscl`, `launchctl` and
`pkgutil`. It cannot show real `dscl`, real `chown`, launchd or the Installer's environment. `docs/pkg-vm-test.md`
covers those.

## Fast release

`node scripts/release/release.mts prepare --version X.Y.Z [--old-helperd PATH]` first refuses a version with no section
in `CHANGELOG.md` (`docs/parts/update.md`, "Release notes"). Then it runs three things at once from a clean checkout:
the gate (a record for the tree, else the narrow pin-only check, for which a `CHANGELOG.md` change beside the pin does
not count, else the full gate in three lanes), `build-pkg`
(signs eight Mach-O files at a time with `sign-one`, notarizes, staples) in its own cargo target dir
(`target/release-build`) plus `publish-layout`, then the checks of the staged feed and pkg. It prints `release: GO` or
`release: NO-GO` and writes `dist/release-<version>/go.json`. A failed gate stops the build. It publishes nothing.

A GO release reaches Macs in two steps: `deploy --ring beta`, then `promote` (`docs/parts/update.md`, "The beta feed, promote,
holds and stop"). Without `--yes` each prints its plan and writes nothing. The commit is on origin's `main`, or on a release branch
when all of these hold: it branched from main, its exact tree has its own gate record (a pin-only record counts), and a branch on
origin holds it. The plan names every commit that is not on main. After the site's deploy, the tool polls the live feed and
signature until `bold-helperd --check-feed` accepts the pair, `generated_at` is the right one, and the pkg's sha256 and size match.
A feed with the wrong signature (a CDN can serve a mixed pair for a short time) fails the check and is polled again. The feed
format is unchanged.

## Where the code is

- `scripts/release/pkg/preinstall`, `postinstall`, `uninstall`: the three scripts.
- `scripts/release/pkg/names.sh`: the names, the fixed paths, the account id blocks and the install floors. A test compares it with
  `crates/bold-proto/src/paths.rs`. `build-pkg` fills the floors into the Installer templates.
- `scripts/release/pkg/lib.sh`: the shared functions, `find_owner`, `safe_path`.
- `scripts/release/pkg/plists.sh`: the one source of the six LaunchDaemon plists.
- `scripts/release/pkg/distribution.xml.in`, `welcome.html`, `conclusion.html`: the Installer's panes and checks.
- `crates/boldos-cli/src/main.rs` (`cmd_uninstall`): the CLI side of uninstall.
- `crates/bold-helperd/src/accounts.rs`: the verify lines of the accounts.
- `crates/boldos-app`: `BoldOS.app`.
- `tests/pkg-scripts.sh`: the fake-root test.

History: `docs/history/architecture-v0.1.md` (sections 3, 4 and 12).
