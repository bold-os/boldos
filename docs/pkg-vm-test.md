# Pkg VM test (the part that needs a real macOS)

`tests/pkg-scripts.sh` proves the script logic against a fake root. It cannot prove real `dscl`, real `chown`, launchd, or the Installer's own environment. This test does. Run it once per pkg build, in a throwaway VM, never on a Mac that holds anything you keep.

What the pkg does and why is in `docs/parts/pkg.md`. The steps below are the procedure.

**Run the TTY steps with `ssh -tt <vm>`.** A plain `ssh` has no TTY, and `sudo boldos approval ok` is refused without one (approve takes only root with `tty:true`).

## Setup

1. Make a fresh, vanilla macOS 26 VM on Apple silicon (for example a new `tart` clone of the stock macOS 26 image). Name it for this test only. Do not reuse a VM that belongs to another project.
2. Boot it. Log in as the VM's admin user. Note that the first login is the install owner.
3. Build the pkg on the host: `scripts/release/build-pkg`. It writes `dist/BoldOS-<version>-unsigned.pkg`.
4. Copy the pkg into the VM (`tart ip <vm>` then `scp`, or a shared folder).
5. Snapshot the VM (or note that you can delete and re-clone it). This is your rollback.

## Before the install

Run these in the VM and keep the output:

```sh
sw_vers -productVersion
sysctl -n hw.optional.arm64                 # expect 1
dscl . -list /Users UniqueID | sort -k2 -n | tail -5
dscl . -list /Groups PrimaryGroupID | sort -k2 -n | tail -5
launchctl list | grep -c co.boldos         # expect 0
ls -la /usr/local/bin/boldos /Library/BoldOS "/Library/Application Support/BoldOS" /var/boldos 2>&1
```

## Refusal checks (change nothing)

1. `sudo touch /usr/local/bin/boldos` (a foreign file; create `/usr/local/bin` first if needed).
2. `sudo installer -pkg BoldOS-<version>-unsigned.pkg -target /` over SSH. Expect: it fails, `/var/log/install.log` has `refused: /usr/local/bin/boldos exists`, and `/Library/BoldOS` does not exist.
3. `sudo rm /usr/local/bin/boldos`.

## The install

1. `sudo installer -pkg BoldOS-<version>-unsigned.pkg -target /` (a second run through the GUI is a different test: do it later). On a headless Mac (over ssh, nobody at the console) name the install owner first, or preinstall refuses with "no install owner found": `sudo sh -c 'mkdir -p "/Library/Application Support/BoldOS" && echo <user> > "/Library/Application Support/BoldOS/install-owner"'`. Postinstall deletes the file once `install.json` names the owner.
2. Expect exit 0. Then check:

```sh
sudo cat "/Library/Application Support/BoldOS/status.json"          # state needs_decisions
sudo cat "/Library/Application Support/BoldOS/pre-install.json"
sudo cat "/Library/Application Support/BoldOS/install.json"
sudo cat "/Library/Application Support/BoldOS/install.jsonl"        # one JSON line per step, src "install"
sudo ls "/Library/Application Support/BoldOS/receipts"              # user-, group-, dir-, plist-, launchd-, link-, payload-
dscl . -read /Users/_boldsvc UniqueID UserShell IsHidden NFSHomeDirectory
dscl . -read /Users/_boldweb UniqueID UserShell IsHidden
dscl . -read /Users/_boldlog                                        # fails: no _boldlog is made
dscl . -read /Groups/_boldctl PrimaryGroupID GroupMembership        # _boldweb and the install owner
ls -l /Library/BoldOS /Library/BoldOS/current/
ls -ld "/Library/Application Support/BoldOS"/{events/helperd,secrets,data} /var/boldos /var/boldos-web
plutil -lint /Library/LaunchDaemons/co.boldos.*.plist
sudo launchctl print system/co.boldos.helperd | head -20
sudo launchctl print system/co.boldos.web | head -20
sudo launchctl print system/co.boldos.supd | head -20
sudo launchctl print system/co.boldos.lifeboat | head -20
ls -l /var/run/boldos/                                              # the helper socket
sudo -u _boldsvc /Library/BoldOS/bin/bold-sup status --json --namespace co.boldos --tree bold --state /var/boldos/sup --root /var/boldos   # supervisor answers with an empty registry
boldos status --json
```

The `bold-sup` launcher passes no flags, and the client finds the supervisor only through `--state` and `--root` (or `BOLD_SUP_STATE` and `BOLD_ROOT`). The flags above are the ones in the `co.boldos.supd` plist `ProgramArguments`. Without them: "cannot find the BoldOS root ... pass --root or set BOLD_ROOT". Run it from `/`.

3. Check that the role users are hidden (not on the login window), uids are 200 to 400, and `id _boldweb` shows `_boldctl`.
4. Check that all five jobs run: `launchctl print` shows `state = running` for helperd, web, supd, rootsupd (the root supervisor tree) and the lifeboat.
5. Record which of these differ from `tests/pkg-scripts.sh`'s assumptions. Likely candidates: the Installer's environment variable `INSTALL_PKG_SESSION_ID` (the scripts set `BOLD_REAL_INSTALL` only when it exists), the ancestor walk that finds the install owner under `sudo installer`, `mv -fh` on `current`, `dscl` accepting `PrimaryGroupID 4294967294`, and whether launchd opens `StandardErrorPath` for a `UserName` job.

## Re-install (stage only)

1. Build a second pkg with `BOLD_VERSION=<version>.1 scripts/release/build-pkg`, copy it in, `sudo installer` it.
2. Expect: **both** `/Library/BoldOS/releases/<version>` and `releases/<version>.1` exist (the pkgs have different identifiers, `co.boldos.release.<version>`, so the Installer never removes the running release), `current` still points at the first release, `staged.json` names the new one, no launchd job restarted, no new user.

## The namespace move (once, on a Mac with the old `com.boldos` names)

Not run yet. On a Mac with a `com.boldos` install (for example the test Mac):
1. `sudo boldos update apply` with the new release offered: expect a refusal that says to open the pkg, and nothing changed (`ls /Library/LaunchDaemons/com.boldos.*`).
2. `sudo installer -pkg <the new pkg> -target /`. Expect: `launchctl list | grep -c com.boldos` is 0; the six `co.boldos.*` jobs run; `install.json` says `"namespace":"co.boldos"`; `previous` is gone; `pkgutil --pkgs | grep com.boldos` is empty; `boldos verify` has no red line; the rows came back; an app's session agent is `co.boldos.app.<id>`.
3. Check what the owner sees: a new "Background Items Added" notice is likely, and Login Items lists the new jobs. Record both.

## Uninstall

```sh
sudo boldos uninstall --dry-run   # prints "would ..." lines
# verify nothing changed: users still exist, plists still there, receipts still there
sudo boldos uninstall
```

`boldos uninstall` runs `/Library/BoldOS/current/libexec/uninstall` as root, in place.

**macOS 27:** over ssh, macOS refuses the user deletes. Expect exit 3, nothing removed, and BoldOS running again. To
finish, run `sudo boldos uninstall` in Terminal at the VM's screen and click Allow, or add `--leave-accounts`
(`docs/parts/pkg.md`, "Account deletes on macOS 27").

Expect after the plain uninstall:
- `launchctl list | grep co.boldos` prints nothing; the six plists, `/usr/local/bin/boldos`, `/Applications/BoldOS.app` and `/Library/BoldOS` are gone.
- `dscl . -read /Users/_boldsvc` fails; so do `_boldweb` and `/Groups/_boldctl` (and `_boldlog` on an old install that has its receipt). With `--leave-accounts`, the users stay only when macOS refuses their delete (over ssh on macOS 27): the run then ends with exit 3. Where macOS allows the delete, the users go with the flag too, and the group goes in every case.
- `ps -axo user,pid,command | grep -E '^_bold'` prints nothing: uninstall stops what the role users still run.
- `pkgutil --pkgs | grep boldos` prints nothing (every `co.boldos.pkg` and `co.boldos.release.*` id is forgotten).
- `/var/run/boldos` is gone.
- After `boldos spotlight exclude <place>`: the output has `remove <path> from Spotlight's exclusions`, and System
  Settings > Spotlight > Search Privacy no longer shows that path. An entry you added by hand is still there. The test-Mac checklist (`scripts/test-mac/check.sh`) does
  not run the uninstall, so it has no check for this.
- After a real apply: the OS settings are back as before (`pmset -g | grep -E 'powernap|displaysleep'`), because uninstall ran the `remove` of every module with a `receipts/module-<name>.json`.
- `/var/boldos`, `/Library/Application Support/BoldOS/{data,events,install.jsonl}` remain, owned by `root:wheel`. The last line printed names `/var/boldos` and its size.

Then re-install the pkg, add a file under `/var/boldos`, and run `uninstall --purge --yes`. Expect: `/var/boldos`, `/var/boldos-web` and `/Library/Application Support/BoldOS` are gone.

## Verify nothing is left

```sh
ls -d /Library/BoldOS "/Library/Application Support/BoldOS" /var/boldos /var/boldos-web /var/run/boldos /usr/local/bin/boldos 2>&1
ls /Library/LaunchDaemons | grep boldos
dscl . -list /Users | grep _bold; dscl . -list /Groups | grep _bold
pkgutil --pkgs | grep boldos
```

Every command must print nothing (or "No such file"). Delete the VM when done.

## After it passes

`scripts/release/build-pkg` with signing identities and notary credentials gives a signed, notarized, stapled
`dist/BoldOS-<version>.pkg` (`docs/parts/update.md`). Still to do: repeat the install on the signed pkg with
Gatekeeper on, double-click the pkg once in the GUI, and check the Welcome and Conclusion panes.

## The test-Mac checklist

`scripts/test-mac/check.sh` checks, in one sitting, what the build lanes tested only with fakes. Run it on the test
Mac after BoldOS is installed from a pkg, as yourself (not with sudo), in Terminal at the Mac or over `ssh -tt`:

```sh
sh scripts/test-mac/check.sh --pkg ~/Downloads/BoldOS-<version>.pkg
```

- It covers: the `co.boldos` namespace (jobs, plists, pkg receipts, paths, no `com.boldos` job), the `security`
  module's root-only lines against direct root reads, the version inside a notarized pkg (`--pkg`; read only, never
  installed), Spotlight exclude and include on a throwaway folder, `boldos sim` (the list, only with simslim), the
  overload log and `status` `last_overload`, `room` and the slot directory, a fixture plugin through `verify`, and
  the `boldos verify` summary.
- Added checks, each one line. They read and report. They change no setting:
  - `spotlight.dry-run`, `spotlight.exclude`, `spotlight.include`: PASS or FAIL, with no SKIP. helperd changes the
    list through `bold-mdexclude`, the call System Settings makes, so no Full Disk Access is needed.
  - `spotlight.list-read`, `spotlight.list-read-gone`: `/Library/BoldOS/bin/bold-mdexclude list`, run as you, has
    the path after `exclude` and does not have it after `include`. It is the list System Settings shows, read with no
    sudo. SKIP when the program gives no list.
  - `spotlight.mdfind`: `mdutil -s /` first (SKIP when indexing is off). Then a file with a unique token goes in the
    excluded fixture place, and a control file with the same token goes beside it. PASS when `mdfind -onlyin` finds
    the control and nothing in the excluded place. SKIP when the control is not found in 30 s: then "not found"
    proves nothing.
  - `room.swap-can-grow`: `boldos room --json` has `data.memory.swap_can_grow`.
  - `verify.filevault-lines`: with FileVault on (`fdesetup status`), `boldos verify` has `boot/filevault-owner`,
    `filevault/unlock_reach` and `filevault/unlock_auth`. SKIP when FileVault is off.
  - `macos.*` (INFO only): `pmset -g cap` lists `autorestartatconnect` or not, and its value (macOS 26.5 or later on a
    Mac mini 2024 or later or a Mac Studio 2025 or later); `defaults read com.apple.CrashReporter DialogType`;
    `sw_vers -productVersionExtra` (a Background Security Improvement shows as, for example, `(a)`);
    `sysctl iogpu.wired_limit_mb`.
  - `backup.backed-up`: with a Time Machine destination (`tmutil destinationinfo`, as you), the places in
    `boldos disk --json` carry `backed_up`. SKIP without a destination.
- The script needs only itself and `/usr/bin/jq` (macOS 15 and later). Copy it to the test Mac if the repo is not
  there.
- It asks for sudo once, at the start, for the root-only reads. It says why before it asks. `--no-sudo` skips them.
- Trusting the fixture's source (`local:test-mac-check`) and `plugin remove --purge` can be asked. The script then
  shows `sudo boldos approval ok <id>` and waits: run it in another terminal. Type `s` to skip that step.
- It changes only its own fixtures: a temp folder, a folder under the first code root (for example
  `~/git/boldos-test-mac-check-<pid>`), and the fixture plugin with its source and data. The exit trap removes each.
- Output: one line per check (PASS, FAIL, SKIP or INFO, and a reason), then a summary. `--json` gives one object.
  Exit 0 when no check failed. `--dry-run` prints the plan and runs nothing.
- It prints counts and states, never a secret, a profile name or file contents.

Limits: CI runs only the dry run and a names check (`tests/test-mac-check.sh`). The script ran once on a fresh test
Mac with BoldOS 0.1.61 installed (macOS 27.2.1, 2026-12-17, before `boldos setup`): 31 PASS, 5 FAIL. The five
failures are fixed in the code and the script, and the fixes are not run on that Mac again yet. Spotlight
was one of them: it now goes through `bold-mdexclude`, and that is not run through helperd on that Mac yet. The disk search stops after 50000 folders, so the Spotlight fixture can be missed on a Mac
with very large code folders (SKIP). The pkg check reads the version the way helperd does; it does not run
helperd's own code. The added checks were run only against fakes, on a Mac where Spotlight indexing is off; the
`mdfind` PASS path is not seen on a real index yet. The macOS versions and Mac models named for
`autorestartatconnect` are not verified by BoldOS.

## Release check: the disk report without Full Disk Access

Not done yet. Do it before the first release with `home_folders`, on a Mac where BoldOS has no Full Disk Access, with a person
at the screen:

1. Run `boldos disk --json`. No privacy question must show on the screen.
2. `data.home_folders.no_full_disk_access` is `true`, and `~/Documents` and `~/Pictures` have `denied: true`.
3. Do the same for the daily report. `boldos verify --module disk` shows its last run.

## Not verified

- This procedure ran in one macOS 26 VM, on unsigned pkgs. That run was before the lifeboat job, `BoldOS.app` and the
  early account deletes existed. It is not repeated on the current scripts.
- The install, the uninstall over ssh and a reinstall over kept data also ran on one real Mac on macOS 27.
- `--purge` is not run on a real Mac.
- The uninstall is not run from Terminal at the screen of a Mac on macOS 27. Only one `dscl` delete was tested there.
- The namespace move is not run.
- A pkg over a broken install does not repair it: it stages an update. Uninstall, then install.
