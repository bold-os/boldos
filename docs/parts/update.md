# Updates and releases

BoldOS has one artifact for install, update and repair: the signed, notarized `.pkg`. An update puts a new release
beside the old one, moves the box to it, watches it, and goes back if it is not healthy. helperd does all of this.
The owner starts an update, or turns on the automatic apply (`update.auto apply`, off by default; below,
"Automatic updates"). Before 2026-12-19 nothing applied one automatically.

The install side of the pkg is in `docs/parts/pkg.md`. The wire details are in `docs/contract.md`.

## The model

- **Releases live side by side.** Each release is `/Library/BoldOS/releases/<version>/`. The links
  `/Library/BoldOS/current` and `previous` name the running release and the one before it. An install never
  overwrites running code.
- **Stable launchers.** launchd plists and `/usr/local/bin/boldos` point at `/Library/BoldOS/bin/<name>`. Each
  launcher is a copy of the `bold-launch` program, signed with its own name as the identifier, and runs the same
  name in `current/`.
- **One switch engine.** `boldos update apply`, `boldos update rollback` and a pkg that a person opens all use the same
  engine (`crates/bold-helperd/src/switch.rs`).
- **Fail closed.** No pinned Team ID, no feed signature, no dead-man, or a tool that does not answer: the update
  refuses.

## Trust

The trust in an update is four things: the feed's signature by the publisher's Developer ID, the pkg's Apple
signature, one pinned Team ID for both, and a version higher than the installed one. The version is read from inside
the signed pkg, not only from the feed.

The checks run in this order. Each refusal is exit 4 from `update.apply` and `blocked(<check>)` in the status.

1. **The feed is signed** (`feed_signature`). `<feed_url>.sig` is there, and
   `codesign --verify --detached` passes with the requirement: an Apple-issued Developer ID Application certificate
   whose Team ID is the pinned one. A changed feed, another team's signature, an ad-hoc signature and a
   certificate that is not Developer ID are refused.
2. **The feed parses** (`feed_invalid`, exit 70). Up to here nothing is downloaded.
3. **The feed's times** (`feed_time`, `feed_expired`, `feed_rollback`). The feed has not expired, and it is not older
   than the last feed that this Mac accepted. See "The feed is signed".
4. **The feed offers a version** above the installed one that is not marked bad.
5. **The pkg's size and SHA-256** (`size`, `sha256`) match the feed while root copies it.
6. **The pkg's Developer ID Installer signature names the pinned Team ID** (`signature`, `team_id`).
7. **The version inside the pkg** (`version`) is the feed's version and is above the installed one.
8. **The switch's gate** checks the version again, on the installed release, and `codesign` with the Team ID.

- **The anchor** is `/Library/BoldOS/anchor/` (root, 0644 files). `team_id` holds the 10-character Team ID: the one
  pin for the feed's signature and the pkg's. `feed_url` holds one https URL. `bad-versions` holds one version per
  line; the switch writes it.
- `scripts/release/build-pkg` puts `team_id` and `feed_url` in the release (`share/anchor/`) from `BOLD_TEAM_ID`
  and `BOLD_FEED_URL`. `postinstall` copies each one that the Mac does not have. A later pkg never replaces a pin.
- A release built without `BOLD_TEAM_ID` cannot update itself: `update.apply` refuses with `no_anchor`.
- **The pkg's own version is checked before `installer`** (since 2026-12-16). After the signature check, helperd
  runs `pkgutil --expand` on the checked copy and reads the version from the pkg's `Distribution` and its component
  `PackageInfo`. It refuses the pkg (exit 4, check `version`, nothing installed) when that version is not the
  feed's version or is not above the installed one. So a feed cannot make an older signed pkg's install scripts
  run as root through `update.apply`.

## The feed

The feed is a public JSON file with no token. Its schema is `docs/schemas/feed.json` (`boldos schema feed` prints
it); an example is `docs/schemas/feed.example.json`. A GitHub Releases asset is a valid feed.

- The feed has `generated_at` and `expires_at` (unix seconds). `sign-feed` writes them. The signature covers them.
- Each release has `version` (`MAJOR.MINOR.PATCH`, also the name of its directory), an https `url`, the `sha256` of
  the pkg and its `size`.
- The signature is a second file at the feed's URL with `.sig` added: a detached `codesign` signature (CMS, with the
  certificate chain and a secure timestamp).
- helperd reads the feed with curl as the service user, https only, with a size cap (1 MiB). curl writes the
  signature (at most 64 KiB) into the staging directory, and root reads it from there without following a link.
  Root writes both into a root-only directory under `<state>/update/`, runs `codesign --verify`, and removes them.
  Then the parser reads the same bytes. The parser is strict: an unknown key, a missing time, a duplicate version, a
  URL that is not https, a bad hash or a size out of range refuses the whole feed
  (`crates/bold-helper-core/src/feed.rs`).
- helperd takes the highest version above the installed one that is not in `bad-versions`.
- helperd checks the feed from its own thread, once a day unless the owner sets `update.check-minutes` (below). After
  a check that did not get the feed with a good signature, the next one comes after 15 minutes at most. There is no `StartInterval` job.

## Release notes

The owner or their agent reads what a release changes before it is applied. `CHANGELOG.md` has one section for each
version, newest first. Each item says what changes and why, what to do (only when there is something), what restarts and
how to check it.

- The version's section travels in the feed, in the release's `notes`. `release.mts prepare` refuses a version with no
  section, or with one of more than 16 KiB (`scripts/release/notes.mts`). `publish-layout` writes it into the feed. A
  version without a section is laid out without notes, so `release.mts stop` never waits for a text.
- The signature covers the notes, and they are still not trusted on a screen. As helperd reads the feed it drops each
  terminal escape sequence and every control character but the line break, and keeps 16 KiB at most
  (`feed.rs`, `plain_notes`). Nothing reads them as Markdown or HTML.
- A check keeps them with the offer, in `update/status.json`. `boldos update` prints them under
  `what <version> changes:`, and `--json` has them as `data.notes`. The dashboard shows them as text on the home page
  and on the update screen. `boldos status` leaves them out.
- A Mac on 0.4.0 or older takes a feed with `notes` and shows nothing: its helperd checks only that they are a string.
  It shows notes from its first update after it runs a release with this.
- Never add a key to the feed for notes: an older Mac refuses the whole feed.

## What you can do

The verbs are `update`, `update.apply` and `update.rollback`. `boldos schema verbs` prints their tiers and
arguments.

- `boldos update` reads the feed and prints the update status, with what the offered release changes. It exits 0
  whatever the state.
- `boldos update apply` takes the staged or offered release and starts the switch.
- `boldos update rollback` stops a soaking switch, or switches back to `previous` when no switch is open.
- `boldos update rollback --accept-as-is` closes a rollback that cannot finish (see "When a rollback does not
  finish").
- `boldos status` shows the same status as `data.update`, without the notes. `boldos verify` shows it as the line
  `update.state`.

## Automatic updates

Reversal, 2026-12-19 (the owner's decision): until then an update and an app upgrade ran only on a person's command,
so a customer Mac that nobody reaches over ssh never took a release. Three owner preferences now let helperd do it
itself. All are off or unchanged by default (`crates/bold-helperd/src/auto.rs`).

| Preference | Values (default first) | What it does |
| --- | --- | --- |
| `update.auto` | `off`, `apply` | `apply`: after each feed check that finds a newer release (`available` or `staged`), helperd runs `update.apply` itself |
| `update.check-minutes` | `1440` (1 to 10080) | how often helperd checks the feed, in minutes; read at each tick, so a change needs no restart. The floor was 15 until 2026-12-19; a check is about 0.2 s and 10 KB, so 1 is allowed for a channel app (`docs/parts/apps.md`, "A channel") |
| `apps.auto-upgrade` | `off`, `tier1` | `tier1`: after an update commits, and at each check, helperd runs `app.upgrade` for each installed app whose catalogue pin differs from what it runs |

- `apps.auto-upgrade` follows `update.auto` until the owner sets it: with `update.auto apply` and no recorded value
  it is `tier1`. A release carries its apps' pins, so an owner who chose to take each signed release by itself takes
  those pins' tier-1 upgrades with it. An app whose new manifest asks for more still waits for a person. From 0.1.90
  the file keeps an owner's `apps.auto-upgrade` choice, `off` included, and that choice holds. A release before
  0.1.90 deleted an `off` from the file because it was the default, so such a Mac follows `update.auto`.

- Set them with `boldos prefs set <pref> <value>`. Turning `update.auto` or `apps.auto-upgrade` on makes BoldOS ask
  less, so that call is tier 2, as every relaxing preference is (`prefs::relaxes`): an agent's call waits for a
  person's approval, and `sudo boldos prefs set ...` at a terminal goes through. Turning one off, and the interval,
  are tier 1.
- helperd calls the verbs through dispatch (`dispatch::handle_auto`: root, no terminal), so the call takes the same
  lock, job, audit line (with `auto: true`) and checks as `boldos update apply` or `boldos app upgrade <id>`: the
  signed feed, the pkg's signature and version, the switch, the soak, health, the rollback and `bad-versions`. Nothing
  is done twice or in another way.
- An automatic call never makes or spends an approval. A call that would need one answers exit 3 at once and stays a
  person's step.
- The automatic apply is skipped, and tried again at the next check, when: a switch or a rollback is open; the
  offered version is in `bad-versions`; the last switch rolled back from that version (a person's rollback, an abort
  during the soak, or a failed switch that did not mark it bad: a person decides to try it again); that rollback had a
  fault outside the release and its pause is not over; the profile is not the appliance.
- The automatic upgrade runs only when no switch is open (never during the soak) and the last switch was not a
  rollback (the older release's pins could take an app back). It skips an app whose new manifest asks for more than
  the install has (`appupgrade::rises`): the first call stages the new component, finds the asks and stops before
  anything is stopped, with no approval; each later check skips it before any call. A person runs
  `sudo boldos app upgrade <id>`. `app.upgrade`'s own health check and rollback are unchanged.
- An automatic upgrade to version V whose bytes arrived and that does not commit (a check of the bytes failed, a step
  failed, a red health check rolled it back) holds V in `<state>/apps/<id>.bad-versions` (root, 0644, one line per
  version, `<V> <BoldOS release>`). Later checks under that release skip `<id>` at V with a `held` skip event, so a
  failing upgrade is not downloaded and the app is not stopped again at each check. A new pin is tried as usual, and a
  new BoldOS release tries a held V once (`retry_after_release: true` in its `run` event; a line with no release, from
  0.1.88 or before, counts as an older release); a second failure holds V under the new release, and a success takes V out of the file. A failure before
  the bytes arrived holds nothing (since 0.1.89): the call never reached its steps (the catalogue, the receipt, the
  disk floor), the staging dir or the vault's credential was not usable (`failed: download` or `auth`), or curl failed
  (no network yet, a DNS name, the server's answer). Nothing was stopped, and the next check tries again; a channel
  offer whose bytes did not arrive whole goes into back-off instead (`backoff`, below). So does any V that lacks a
  secret in the vault or a need of this Mac (its free disk, for example): nothing was stopped, and V is tried again
  with no person at the first check after 1 h, then 6 h (by default the feed is checked once a day). Too little RAM
  does not pass by itself: it holds V. Each version has its own back-off. A channel offer with a release's lower pin
  under it waits past the next check, so that check takes the pin (`docs/parts/apps.md`, "A channel"). A lock
  conflict (exit 5) ran nothing and holds nothing. Any `boldos app upgrade <id>` that is not helperd's own removes the
  file first and runs as before. `boldos verify` shows a held version as the info line `<id>.auto_held`, and, while
  `apps.auto-upgrade` is `tier1`, each app that does not run its pin as the info line `<id>.auto_upgrade`: `run`, or
  `skip:<reason>` with the reason in its detail.
- A release catalogue that does not load leaves no pin to upgrade to: each check says so with a `skip` event,
  `reason: catalogue` (sev warn), beside `verify apps`' red `catalog` line.
- After the feed check, when no switch is open, helperd checks each installed app's channel, if its component has
  one (`docs/parts/apps.md`, "A channel"). A channel offer is a pin like any other for the automatic upgrade, with
  two more skips: `newer_installed` (a channel component never moves down) and `backoff` (its download
  failed, or it lacked a secret or a need; the latter for a plain pin too).
  The same check runs once after a committed update, before the automatic upgrades. A panic in a channel check ends
  there: BoldOS updates and the pins' upgrades go on.
- A `current` state reads `blocked(stale_check)` after twice the interval, and never before 30 minutes: at a 1-minute
  interval a long app upgrade holds the check thread.
- An app can ask to wait while a restart would cut its work (2026-12-23: an automatic update cut an Apple sign-in at
  its code). It writes `update-hold.json` in its data dir, `{"until": <epoch seconds>, "reason": "<word>"}`, and writes
  it again while the work goes on. While that lease is live, the automatic apply (any installed app's lease) and that
  app's automatic upgrade are skipped with `reason: app_busy`; the next check tries again. An `until` more than 15
  minutes ahead is no lease. Leases at every check for 6 hours (`<state>/apps/update-hold-since`) hold nothing back any
  more: the update can be the repair. When that file cannot be written or read, or its time lies in the future (the
  clock moved back), the wait counts as too long and holds nothing back. A person's command never waits. The file
  must be `_boldsvc`'s: an app in the pool cannot ask yet.
- Each decision is an `update.step` event with `step: auto-apply` or `auto-upgrade` and `decision: run`, `skip` (with
  `reason` and `why`), `done` or `failed` (with `exit` and `why`).
- `boldos verify` shows the modes as two info lines, `update.auto` and `apps.auto_upgrade`, with the check interval.

### Battery never delays an update

Battery and Low Power Mode never delay an update. The feed and channel checks, the downloads, the automatic apply and the
automatic app upgrades run the same on battery and in Low Power Mode as on AC. There is no minimum charge and no wait, and
nothing in the update path reads the power source. A power loss in the middle is the switch engine's work: the journal,
the dead-man and the rollback (below). BoldOS from before this rule left a record `<state>/update/power-wait.json`:
nothing reads it.

Not built (design step B3): `power.awake-on-charger` (an idle-sleep assertion on AC), and soak and health deadlines in
awake time. Today the soak's end (`soak_until`, wall time) and the dead-man's deadline (the fire script compares
`date +%s` with an epoch second) are wall-clock times. A Mac that sleeps during a soak can wake past the dead-man's
deadline, and the dead-man then rolls back a release that may be healthy. Not tried on a Mac.

## The update status

`boldos update` shows the status. Its `label` is the state, or `blocked(<reason>)`. `<state>/update/status.json` keeps the
last check and how the last switch ended. `switching`, `soaking` and `rollback-failed` are not in the file: they come
from the journal of the open switch.

| State | Meaning |
|---|---|
| `current` | helperd read the feed, and it offers nothing above the installed version |
| `available` | The feed offers a newer version (`offered`) |
| `staged` | The offered release is on disk and not switched to |
| `downloading` | `update.apply` downloads the pkg |
| `switching` | A switch is open before the first health check, or a rollback runs |
| `soaking` | The first health check passed; the switch waits for the second |
| `blocked` | A check refused; `reason` and `why` say which |
| `host_managed` | The host brings releases (see "Host-managed updates") |
| `rolled-back` | The last switch rolled back (`last.why`, `last.marked_bad`) |
| `rollback-failed` | A rollback did not finish. The switch stays open and `verify` is red |
| `rollback-accepted` | The owner closed a rollback that did not finish. `verify` is red until a switch commits |
| `bad-release` | Every version above the installed one is marked bad on this Mac |

The status never reads `current` without a fresh read of the feed. A `current` that is older than two check
intervals reads `blocked(stale_check)`. The reasons for `blocked` are in `crates/bold-helperd/src/update.rs`
(`evaluate`, `trust_check`) and `update_status.rs` (`summary`).

`verify` shows `update.state` as an info line. It is red only for `rollback-failed` and `rollback-accepted`.

`txn` and `to` name the open switch and its target. They are `null` when no switch is open. After a rollback, the
release that runs is `installed`, and `last.to` is the target that did not stay.

## How `update apply` works

1. **Refusals first.** A switch that is already open refuses (exit 5). A box with no `anchor/team_id` refuses
   (exit 4). A profile other than appliance refuses.
2. **Pick the release.** A release that a pkg staged (`<state>/staged.json`) and that is above the installed version
   is taken first. Otherwise helperd reads the feed and checks its signature and its times (exit 4 on a refusal,
   nothing downloaded). Nothing newer: exit 0, no change. Only bad versions: exit 4.
3. **Download and check**, when the release is not on disk:
   - curl downloads the pkg as the service user into the staging directory.
   - Root opens the file without following a link. It checks the size and the SHA-256 while it copies the file into
     `<state>/update/pkg/`.
   - `pkgutil --check-signature` must name an Apple-issued `Developer ID Installer` certificate with the pinned
     Team ID. Nothing else reads the file before that.
   - `pkgutil --expand` (it runs no script) unpacks the checked copy into a root-only directory beside it. Each
     `pkg-ref` in `Distribution` and the `pkg-info` of each component must name the one identifier
     `co.boldos.release.<v>` and the one version `<v>`. `<v>` must be the feed's version and above the installed
     one. Otherwise the update refuses with exit 4. The expanded copy is removed on every path out.
   - helperd writes `<state>/update/installing` and runs `/usr/sbin/installer -pkg <copy> -target /`.
   - A failed trust check is exit 4. A failed download or Installer run is exit 70. The download is removed on
     every path out.
4. **Switch** (the next section). The answer is exit 0 with `data.outcome: switching`. helperd restarts a moment
   later. Follow the switch with `boldos update` or `boldos status`.

**A pkg that a person opens takes the same road.** On a Mac that already runs BoldOS, `postinstall` writes
`staged.json` and runs the new release's `boldos update apply` as root. It never fails the install: on any error the
release stays staged, and a later `boldos update apply` takes it.

## The switch

The switch writes one synced journal line before each side effect, in `<state>/update/journal/`. The steps:

`gate -> staged -> arm -> switch -> restart -> health-1 -> soak -> health-2 -> committed -> end -> disarm`

- **gate.** The target is above the installed version (for an update) and is not marked bad. Its `VERSION` file
  matches. `codesign --verify --strict` passes on its `bin/bold-helperd`, and the Team ID matches the pin. A refusal
  changes nothing.
- **arm.** helperd arms the update dead-man: a one-shot LaunchDaemon with a deadline and a fire script, under
  `<state>/update/deadman/<txn>/`. It runs at load, so a reboot fires it too. A dead-man that cannot be armed
  refuses the switch.
- **switch.** helperd records the pids and programs of the daemons and of each supervisor row. It points `previous`
  at the old release and `current` at the new one.
- **launchers.** Each launcher in `/Library/BoldOS/bin` that differs from the release's copy for its name
  (`libexec/launch/<name>`, signed with the identifier `<name>`) is replaced atomically. A release from before the
  per-name copies has one `libexec/bold-launch` for every name. A release with neither leaves `bin/` alone. A failure
  here is a warning; it does not fail the update.
- **plists.** helperd renders the LaunchDaemon plists from the release's `libexec/plists.sh`, the same file
  `postinstall` uses. It saves each plist that differs, then writes the new one. A refusal or a write failure rolls
  the update back.
- **restart.** helperd restarts only what changed:
  - the supervisor (`bold-sup`), when its program or the s6 programs changed;
  - the dashboard, always;
  - the lifeboat, when its program or its plist changed;
  - each row whose program lies in the old release and has other bytes in the new one;
  - then helperd itself.
  A daemon whose plist changed is reloaded (`bootout`, then `bootstrap`), not kickstarted. The comparison uses the
  release's `DIGESTS` file (the hashes before signing), so a new signature alone restarts nothing.
  Until the release after 0.1.92, 14 of the s6 programs carried the path of their build folder. So each release built
  in a new folder counted as "s6 changed", and its update restarted the supervisor and with it every service. The s6
  build now has a fixed path inside (`vendor/s6/build.sh`), so its bytes change only when s6 or its build changes. The
  update to the first release with the fixed path still restarts every service.
- **health-1.** The new helperd runs it at start, before it accepts a call. helperd, the dashboard, a restarted
  supervisor and each restarted row must run with a new pid from the new release (`lsof -d txt`, never `argv[0]`).
  The lifeboat and the root and apps supervisors, when the switch restarted them, must run from the new release. When it
  restarted the root supervisor, each root row that ran before (`root_rows` in the journal) must run again. A row that says
  `waiting` does not run: here it is red, also when `boldos verify` accepts it just after the Mac's start.
  The full verify must have no new red line. It retries for `update_health` (120 s). Health judges the module lines
  as `boldos verify` does: before setup, a module that was never applied is not red (`docs/parts/modules.md`).
  A module line that was already red before the switch does not count (see "Red before the switch").
- **soak.** 600 s (`update_soak`), and 120 s for `boldos update rollback` with no switch open: that release ran on this
  Mac before (one in `bad-versions` gets the 600 s). The release it goes back to runs the soak, so this counts from a rollback to 0.4.5 on. Then **health-2** runs the same checks without the new-pid rule.
- **committed.** helperd claims the dead-man, writes `committed` and `end`, removes the dead-man and prunes old
  releases.

The knobs (`update_soak`, `update_health`, `update_return`) are in `Config` in `crates/bold-helper-core/src/lib.rs`.

### Stops and restarts of rows

- A row that the owner stops during the switch (`svc.stop`, `app.stop`) is recorded with the switch. Health excuses
  that row when its supervisor (the main one, or the apps tree's) reads it exactly `stopped`.
- A stop by the lifeboat or the resource guard writes no record. Health counts that row.
- A switch or a rollback never restarts a row that the owner stopped. It reads the supervisor's `userStopped` flag
  first and sends `restart --keep-stopped`.
- A component row is never restarted.

## Automatic rollback

- **Red health** rolls back. It adds the version to `bad-versions`, unless the fault is outside the release (see "A fault
  outside the release"). helperd points `current` and `previous` back,
  puts the saved plists back, restarts what the switch restarted, and restarts into the old helperd. The old helperd
  ends the journal as `rolled_back`.
- **A machinery failure** (a link that does not move, a restart command that fails, a crash in the middle) rolls
  back the same way and marks nothing bad.
- **The dead-man** fires at its deadline when helperd never comes back. It is a root shell script that uses only
  `launchctl`. It points the links back, marks the version bad, puts back the saved plists and restarts the
  daemons. When the switch moved the root supervisor, it first stops that tree's rows and turns charging on
  (`switch::render_fire_tree`; `docs/parts/battery.md`). Then the old helperd restarts the moved rows and ends the journal.
- **One claim decides.** helperd's commit and the dead-man both try to make the same `claimed` directory. Only one
  wins.
- **An open journal resumes.** A helperd that starts with an open switch goes on where the journal stopped. A
  journal that never reached `switch` ends as `refused`.
- The rollback restarts a daemon only when it does not already run from the old release. So a second pass, or a
  dead-man fire followed by helperd, restarts nothing twice.

The gap between the new `current` and the new helperd is tested on a test Mac only: `tests/stress/gap-rollback.sh` runs
a real update, freezes the old helperd there, and checks that the dead-man alone makes the old release whole again. It
marks the offered release bad on that Mac.

### A fault outside the release

On 2026-12-23 a clean Mac took 0.1.94, went back and marked it bad. The cause was an app's report job, which
ended with an error each minute. Five minutes with no internet in the soak would do the same on any Mac.

- **A timer job that gave up never counts.** A row of kind `timer` that reads `failed`, `held` or `backoff` is listed in the
  journal as information. `no_supervisor` and `absent` still count: then the supervisor is at fault. The health check of
  an app upgrade has the same rule.
- **An app's service counts only if it ran before the switch.** The journal's `rows` say so for the main supervisor's rows.
  Every release writes them, so the rule also holds for a journal from 0.1.94 or older. A session row, a session agent and
  a row of the apps tree are not in `rows`: for them a red app line in `red_before` says it. An older journal has no app
  line there, and then such a service counts. A line that could not tell the state (`unknown`, `no_supervisor`,
  `absent`) is no evidence.
- **The switch goes back, but the version is not marked bad,** when only app rows, session agents or canaries are red, or when only
  verify lines are red and the feed's server does not answer. A program of the release that does not run, or a supervisor
  that does not answer, is always the release's fault.
- **The same holds for a root row that the load gate holds** (`waiting`, detail `load gate: ...`), alone or beside red app rows. On a busy Mac that just started, the load gate
  can hold a row whose supervisor the switch restarted for up to 10 minutes, and health waits 120 s. A row that `failed`, or that waits later than that, still marks the version.
- The automatic apply does not start in the first 11 minutes after the Mac's start (`reason: just_started`), so it does not meet the gate. The periodic
  check waits with it: a check that ran earlier would be used up, and a Mac that starts each morning would never update.
  The timer keeps its own time (`timer_ms`): a check by the dashboard's home page or by `boldos update` does not put it off.
  `boldos update apply` by hand can.
- The automatic apply takes such a version again after 1, 6, 24 and 72 hours, at the first feed check after the pause. After the fifth rollback it stops: a person
  runs `boldos update apply`, or a newer version comes. A newer version never waits.
- The new release decides this, and the old one reads `retry.json` after the rollback. A release before 0.1.95 does not
  know the file: it takes that version only by hand, and a newer version as usual.

### Red before the switch

The owner can change a setting that a module checks, for example display sleep. That module line is then red
before any update. The update did not cause it, so it must not roll the update back.

- Before the dead-man is armed, the switch reads the module lines (judged as `boldos verify` judges them) and the app
  lines. It keeps the red ones (module, check and `got`) in the journal's `switch begin` line, as `red_before`. A helperd that
  restarts during the switch reads them from there.
- Health does not count a red module line whose module and check are in `red_before`. The line stays red in
  `boldos verify`. The health line of the journal lists it under `already_red`, as information, not as a reason.
- The `got` value can differ from the snapshot. The line still does not count: the owner moved the setting away
  from `want` before the switch, and a switch does not change module settings.
- A line that turns red only after the switch still counts, and rolls the update back and marks it bad.
- Health always counts the lines that the update owns: the rows (`apps`), the canaries, the exposure audit, the
  `update` and `survive` lines, the pids and the daemons. A red line before the switch does not excuse these. The two
  exceptions for app rows are in the next part.
- A release may pin a newer component for an installed app. The app's `component.<id>` and `team_id.<id>` lines read
  the installed version (from its receipt) and its own dir, so they stay green; the newer pin is the info line
  `<id>.upgrade` (never red), and `boldos app upgrade <id>` moves to it (`docs/parts/apps.md`, "Upgrade"). Before
  this (found on m6, 0.1.68 -> 0.1.69, 2026-12-18) the two lines compared the install with the new pin, health-1 was
  red, and the release rolled back and was marked bad: no release could bump an installed app's pin.
- A journal with no `red_before` (an older release opened the switch) keeps the old rule: every red line counts.
  This fails safe: a red line can roll back a good release, but never lets a bad one commit.
- A module line can turn red during the switch for a reason outside
  the update (the owner changes a setting in that window). Health then still blames the update.

`boldos update rollback` during the soak stops the switch and rolls back without marking the version. In another
phase of an open switch it answers exit 5. When helperd has already claimed the commit, it answers exit 5 with
`check: committing`. With no open switch, it switches to `previous` through the same engine, with no version gate.

### When a rollback does not finish

A rollback can stop part way: a full disk refuses a link, a saved plist cannot be put back, or a moved daemon does
not come back. Then:

- No `end` line is written. The switch stays open and the dead-man stays armed.
- The status is `rollback-failed` and `verify` is red.
- helperd tries again while it runs: first after 10 minutes, then every hour, under the change lock. Each try is an
  `update.step` event (`step: rollback-retry`) with the count of tries. The next helperd start, the dead-man, or
  `boldos update rollback` also tries again. When the rollback ends, the next check can take a newer release.
- The same retry ends a switch that was refused before anything moved and whose `end` line a full disk refused. Until
  then `update apply` answers that a switch is still running.
- A try leaves alone all that an earlier try put back. A clean supervisor restart takes every row down, so it is
  repeated only until one has worked to its end (`rollback-put-back` in the journal).
- `boldos update rollback --accept-as-is` closes the switch as `rollback-accepted` when one more try still fails.
  The box may then run parts of two releases. `verify` stays red until the next switch commits.
- `--accept-as-is` acts only on a rollback that did not finish. In any other case it answers exit 5 and changes
  nothing.

### A daemon that is not loaded in launchd

`launchctl kickstart` cannot start a job that launchd does not have. Before 2026-12-22 such a job failed the switch
and then its rollback, and the open rollback shut out every later update.

- Before anything moves, the switch looks at each job it will restart. It loads a missing one from its installed plist
  and journals it (`load-jobs`). It then waits for the job's launchd throttle.
- A job that cannot be loaded (for example after `launchctl disable`) refuses the update. The status is
  `blocked(job_not_loaded)`, no switch is open, nothing moved, and the release is not marked bad.
  `boldos update rollback` is refused in the same way. Enable the job, then try again.
- A job that was loaded but does not run after the wait refuses the update too (`blocked(job_not_running)`).
- Only launchd's exit code 113 ("not found") means a missing job. After another error the job is restarted as before.
- The rollback and the dead-man script load a missing job in the same way.
- When the switch created a daemon's plist, the rollback removes the plist and the job. The rollback then does not wait
  for that job.

### When a commit cannot be written

A full disk can refuse the `committed` or `end` line after health-2 passed. helperd keeps the switch open and tries
the commit again: 20 fast tries, then one try every 10 minutes. During the fast tries `update.rollback` answers
`committing`. After them the switch is stalled, and `update.rollback` is accepted and runs at the loop's next turn.
A full disk can refuse that rollback's first journal line too. Then nothing moves, and each later turn tries the rollback
again, never the commit. When the rollback began but did not finish, "When a rollback does not finish" applies.

### A version marked bad

A mark is per Mac and per version. It holds back only that version.

- A newer release is still offered. The feed takes the highest version above the installed one that is not marked
  bad, so a Mac that marked 0.1.62 bad takes 0.1.63 when the feed offers it. A double-clicked 0.1.63 pkg is accepted
  too. Only the marked version is refused: `update apply` answers exit 4, check `bad_release`.
- There is no verb that clears a mark. A mark can be wrong: before 2026-12-17, an upgrade before `boldos setup`
  read the modules that were never applied as red, rolled back and marked the new release bad (the test Mac, 0.1.61
  to 0.1.62). Usually the next release is the fix, and nothing more is needed.
- To take the marked version again, remove its line from `/Library/BoldOS/anchor/bad-versions` as root, then run
  `boldos update`. In Terminal on the Mac: `sudo sed -i '' '/^0\.1\.62$/d' /Library/BoldOS/anchor/bad-versions`
  (put the version in place of 0.1.62). helperd reads the file at each check; it needs no restart. Remove a mark
  only when you know why health failed: health was red on that version once. A release from before the fix (0.1.62
  and older) still has the old health rule, which runs in the new release: on a Mac before setup it rolls back
  again. Take such a release only after `boldos setup`.

## Prune

After every end, helperd keeps 3 releases: `current`, `previous`, the two of an open switch, then the newest. It
never removes a release that `ps` or `lsof` shows in use. A tool that cannot answer counts as in use. A directory
whose name is not a version is never touched. The Installer's receipt of a pruned version stays; uninstall forgets
them all.

## Host-managed updates

A root-written file `/Library/BoldOS/anchor/updates` that says `host` means the host brings releases.

- The state is `host_managed` whenever no switch is open. After a rollback it stays `rolled-back` until the next
  switch ends.
- `update` reads no feed, and does not count as a check: after it, one is due as soon as the file is removed. The
  daily check does not run.
- The host stages a release with `installer -pkg` of a pkg signed by the pinned Team ID. `update.apply` then
  switches to it through the usual engine, with health, soak and rollback.
- With nothing staged, `update.apply` answers exit 4 with `check: host_managed`.
- A file with any other value is read as `host` (fail closed), and `why` says so.

More in `docs/parts/profiles.md`.

## How a release is built and signed

`scripts/release/build-pkg` builds the pkg. Its header lists every environment variable. In short:

1. It builds the Rust programs offline and locked, and the vendored s6.
2. It stages the payload: `releases/<version>/` with `bin/`, `libexec/`, `modules/` (compiled to JSON),
   `catalog/`, `share/`, `licenses/`, `BoldOS.app`, `VERSION` and `DIGESTS`; and the launchers in
   `/Library/BoldOS/bin/`.
3. `check-release-bins.sh` fails the build when a launcher names a program that the release does not carry.
4. `bold-helperd --check-catalog` checks the app catalogue.
5. It writes `DIGESTS`: the SHA-256 of every Mach-O before signing.
6. With a Developer ID Application identity it signs every Mach-O (hardened runtime, secure timestamp) and
   `BoldOS.app`.
7. `check-min-macos.sh` fails the build when a program in the payload needs a newer macOS than `MIN_MACOS_MAJOR`
   (`scripts/release/pkg/names.sh`), or takes a symbol from the system that the SDK of that macOS does not have. It
   needs that SDK, which the Command Line Tools carry. `scripts/ci.sh` runs it on s6 and on the programs it builds.
8. `check-no-home-path.sh` fails the build when a file of the pkg names a folder of the Mac that built it (the home
   folder, the checkout, the temporary folder). `tests/no-home-path.sh` tests it, and `scripts/ci.sh` runs it on s6.
9. `pkgbuild` makes the component with the pkg scripts. `productbuild` adds the Welcome and Conclusion panes.
10. With a Developer ID Installer identity it signs the pkg. With notary credentials it notarizes and staples it,
   and checks it with `spctl`.

- **One pkg identifier per version:** `co.boldos.release.<version>`. With a shared identifier the Installer treats a
  newer pkg as an upgrade and deletes the files of the running release.
- Without signing identities the script builds `dist/BoldOS-<version>-unsigned.pkg` and says so. A signed pkg
  without notary credentials is `-signed.pkg`. The notarized pkg is `dist/BoldOS-<version>.pkg`.
- The `.p12` files go into a throwaway keychain that the script deletes on exit. No login keychain is unlocked.
- Two drill switches build a release that must roll back (`BOLD_DRILL_BROKEN_WEB`) or that changes s6
  (`BOLD_DRILL_S6`). Never publish a drill release.
- `scripts/release/build-preowned` builds the `preowned` app from a pinned source. It is off by default.

`strip -x` takes the function names out of the shipped programs. The build keeps a copy of each program from before
that step in `dist/BoldOS-<version>-unstripped/` (s6 in `s6/`), on the build Mac only. Keep this folder as long as the
pkg. To name an address of a crash report: compare the report's build ID with `dwarfdump --uuid <copy>`, then
`lldb <copy>` and `image lookup -a <address>` (or `dsymutil <copy>` and `atos -o <copy>.dSYM`).

The script does not write the feed file. The publisher writes `feed.json` with the pkg's URL, size and SHA-256.
Then the publisher signs it, with the same Developer ID Application identity that signs the binaries:

```sh
BOLD_TEAM_ID=<team> BOLD_SIGN_P12=<Developer ID Application .p12> scripts/release/sign-feed feed.json [--days 30]
```

- The identity comes the same way as in `build-pkg` (`scripts/release/signing.sh`): `BOLD_SIGN_P12` (its password in
  `BOLD_SIGN_P12_PASS` or `<name>.pass`) goes into a throwaway keychain, or `BOLD_SIGN_APP` names an identity that
  is already in a keychain. There is no other key and no other password.
- `sign-feed` writes `generated_at` (now) and `expires_at` (now + days) into `feed.json`. Then it runs
  `codesign -s <identity> --timestamp --detached feed.json.sig feed.json`. The secure timestamp needs the network.
- Then it checks its own output with `bold-helperd --check-feed feed.json feed.json.sig <team>`: the same
  signature, parse and time checks that helperd runs. It needs a built `bold-helperd` (`build-pkg` builds it). On a
  refusal it removes `feed.json.sig`.
- It refuses to run without `BOLD_TEAM_ID`, without an identity, or with `--days` outside 1 to 90.
- Publish `feed.json` and `feed.json.sig` side by side, at the URL in `BOLD_FEED_URL`.
- `scripts/release/publish-layout` does these steps for one notarized pkg and writes the files to copy to the site
  (see "Publish a release to the feed").
- **Sign a fresh feed before the old one expires**, also when no release changed. An expired feed blocks every
  box's updates (`blocked(feed_expired)`). That is the freeze protection.

## First install from the feed

A Mac with no BoldOS can install it from the same signed feed. `scripts/release/install-from-feed.sh` does it. It is
a standalone POSIX `sh` script: a third party (for example RigValet) copies it and runs it as root on a fresh Mac. It
needs only tools that every Mac has: `curl`, `codesign`, `plutil`, `shasum`, `pkgutil` and `installer`.

```sh
sudo sh install-from-feed.sh --team <TEAMID> [--feed URL | --from DIR] [--preset P] [--hosts APP]
                             [--answers FILE --passphrase-stdin] [--dry-run]
```

- `--team` is the publisher's Team ID. It pins the feed's signature and the pkg's signature.
- `--feed` defaults to `https://boldos.co/releases/feed.json`. The signature is at the feed's URL with `.sig` added.
- `--from DIR` (2026-12-18) reads `feed.json`, `feed.json.sig` and the pkg (named as the last part of the feed's
  url) from a local directory instead of the network, for a new Mac with no network yet: RigValet fetches them on
  the MacBook and copies them over its USB-C cable. Every check is the same; only plain files, no symlinks.
- `--answers FILE --passphrase-stdin` runs the first setup after the install. The two go together: the script asks
  no question. The first line of the script's stdin is the new approval passphrase. Only
  `boldos setup --answers FILE --passphrase-stdin` gets that stdin (`docs/parts/helperd.md`, "The first setup with
  no terminal"). The passphrase is never in argv, the environment or a file that the script writes.
- `--preset server|shared|personal` (2026-12-21) seeds `<state>/preset` just before the pkg runs, so the pkg's
  lifeboat rules and BoldOS's defaults follow the preset from the first boot (`docs/parts/profiles.md`, "The personal
  preset"). The answers' `preset` seeds too; with both, they must agree. A Mac where a finished
  setup recorded another preset (`preset` in `decisions.json`) is refused in the preflight: `boldos setup` changes it.
  A seed that an unfinished install left is replaced. The lifeboat rules
  that install wrote are kept; setup with `personal` pins them (`docs/parts/profiles.md`).
- `--hosts APP` (today only `mes`) says the install is for hosting that app, so the preflight checks its requirements.
  An app in the answers' `apps` list counts the same.
- `--dry-run` runs every check and stops before `install`. Its last line is `install: ok dry-run ...`.

### The preflight

The preflight runs first. It only reads (`fdesetup status`, `sysctl`, `pmset -g batt`, `csrutil status`, `df`,
`dseditgroup -o checkmember`), and a refusal ends with "Nothing was changed."

It tells a **hosted-Mes install** from a **BoldOS-only install** by one signal: `--hosts mes`, or `mes` in the answers'
`apps`. Nothing else is guessed.

| Check | Hosting Mes | BoldOS only |
|---|---|---|
| FileVault on, encrypting | Refused: "This Mac has FileVault turned on. Mes does not work with FileVault yet." | A note: BoldOS's own jobs are LaunchDaemons and start once the disk is unlocked at boot, with no login |
| FileVault on at the next login (deferred enablement) | Refused: "This Mac is set to turn FileVault on at the next login. Mes does not work with FileVault yet." | The same note |
| Decryption in progress | Refused: "This Mac's disk is still encrypted with FileVault. Mes does not work with FileVault yet." | Nothing |
| FileVault state unreadable | Refused: "BoldOS could not read whether FileVault is on, and Mes does not work with FileVault yet." | Nothing |
| `kern.hv_support` not 1 | Refused | Nothing |
| Free space on `/` under 62 GB | Refused (Mes's measured need) | Nothing (the pkg's own floor applies) |
| Memory under 16 GB | A note | Nothing |

No refusal tells the owner to turn FileVault off, or how; a test checks every refusal's text.

With `--preset personal` (the owner's own Mac), the script must run with `sudo` from a logged-in admin account with
uid 501 or above (`SUDO_USER`, `SUDO_UID`): that account is the install owner.
On every install, a MacBook on battery is a note, with a clear warning below 20 percent (2026-12-22). It is never a refusal.
After the preflight the script keeps the Mac awake until it ends (`caffeinate -i`); a closed lid still sleeps. On every
install, SIP off or AMFI off (in `kern.bootargs`) is a note only.

Not checked here: another hub or another user's
hub record, another DHCP server. The Mes migration checks them.

It prints one line per step on stdout, `install: ok <step> [detail]` or `install: FAIL <step> <reason>`, and stops
at the first FAIL. The steps and their exit codes:

| Step | Exit on FAIL | What it checks |
|---|---|---|
| `preflight` | 20 | This Mac meets the requirements above (read-only) |
| `fetch-feed` | 10 | `curl` reads the feed (at most 1 MiB) and its signature (at most 64 KiB), https only, with time limits |
| `feed-signature` | 11 | `codesign --verify --detached` with helperd's Developer ID Application requirement and `--team` |
| `feed-times` | 12 | The feed parses (format, channel, each release's version, https URL, SHA-256, size; no version twice). The time rules of `feed::check_times`: a lifetime of 1 s to 90 days, generated at most a day ahead of the clock, not expired. The highest version is taken |
| `fetch-pkg` | 13 | `curl` reads the pkg, https only, at most the feed's size |
| `pkg-hash` | 14 | The size and the SHA-256 are the feed's |
| `pkg-signature` | 15 | `pkgutil --check-signature`: an Apple-issued Developer ID Installer certificate whose Team ID is `--team`, the rules of helperd's `pkg_team`. When `pkgutil` shows a `Notarization:` line, it must say `trusted by the Apple notary service` |
| `install` | 16 | The preset seed is written (`<state>/preset`, 0644, not through a symlink), then `installer -pkg <pkg> -target /` |
| `wait-ready` | 17 | `boldos status` answers within 180 s |
| `setup` | 18 | Only with `--answers`: `boldos setup --answers FILE --passphrase-stdin` exits 0. The line shows its exit code and its last error |
| `verify` | 19 | `boldos verify` exits 0. With `--answers`, the install state is also `ready` |

Exit 0 is success. Exit 64 is a usage error (`install: FAIL usage ...`). Exit 77 means the script did not run as
root (`install: FAIL root ...`). The temporary files are in a root-only `mktemp` directory (mode 0700), removed on
exit. Every command but `boldos setup` reads `/dev/null` as stdin.

Differences from helperd's checks for an update:

- No rollback rule for the feed's times: a new Mac has accepted no feed.
- The script does not read the version inside the pkg. On a first install there is no older version to protect.
- The script does not refuse a feed with an unknown key. helperd's parser does. A feed that `sign-feed` checked
  passes both.

### Publish a release to the feed

`scripts/release/publish-layout` lays out one release for the site. It uploads nothing.

```sh
BOLD_TEAM_ID=<team> BOLD_SIGN_APP=<Developer ID Application> scripts/release/publish-layout dist/BoldOS-<v>.pkg \
  [--out DIR] [--base-url URL] [--days N]
```

1. It checks the pkg first: the name is `BoldOS-<v>.pkg` (build-pkg's name for a notarized pkg), and
   `pkgutil --check-signature` shows a Developer ID Installer certificate of `BOLD_TEAM_ID` and the notary line.
2. It writes `feed.json` with one release: the version, the URL `<base-url>/BoldOS-<v>.pkg`, the SHA-256, the size,
   the time, and the notes when `CHANGELOG.md` has the version's section ("Release notes").
3. It signs it with `sign-feed` (`--days`, default 30), which checks its own output with helperd's check.
4. Only then it writes `DIR/releases/` (default `dist/publish/releases/`): `BoldOS-<v>.pkg`, `feed.json` and
   `feed.json.sig`. An existing `DIR/releases` is refused.

The base URL defaults to `https://boldos.co/releases`, so the stable feed is `https://boldos.co/releases/feed.json`. Build the
release with that `BOLD_FEED_URL`, so that the installed Mac reads the same feed for its updates. `release.mts` puts the files on
the site (next section).

### The beta feed, promote, holds and stop

For the release owner, in short:

1. `prepare` from the release's checkout: it must say GO. `deploy` and `promote` without `--yes` show the plan and every refusal.
2. `deploy --ring beta --yes` is a publish and needs the owner's yes. Our test Mac takes it by itself, in about 40 minutes.
3. Run `beta-proof.sh` on that Mac, then `stop` without `--yes` as a check of the way back, then `promote --yes` within 6 hours. It needs its own yes.
4. Bad release: `stop --version <the one before> --yes`, at once. No hold blocks it. Macs that took the bad one need a higher version.
5. To hold a release, commit a record with an end time to `scripts/release/holds.json` on main. A hold that has ended does not block.

There are two feeds. Both are signed in the same way, and their files have the same format.

| Feed | URL | Who reads it |
|---|---|---|
| stable | `https://boldos.co/releases/feed.json` | every Mac |
| beta | `https://boldos.co/releases/beta/feed.json` | our own test Macs |

Every package is in `https://boldos.co/releases/`, also while only the beta feed offers it. The signed feed names the package's URL,
and `promote` must not change a byte of the feed. No Mac takes a package that its own feed does not offer.

```sh
export BOLD_TEAM_ID=<team> BOLD_FEED_URL=https://boldos.co/releases/feed.json     # always the stable feed's URL
node scripts/release/release.mts prepare --version X.Y.Z
node scripts/release/release.mts deploy  --ring beta --version X.Y.Z --site ../boldos-site           # the plan; --yes publishes
ssh <beta Mac> sudo sh -s < scripts/release/beta-proof.sh > proof.json                               # after the last check
node scripts/release/release.mts promote --version X.Y.Z --proof proof.json --site ../boldos-site    # the plan; --yes publishes
```

**Put a Mac on the beta feed.** As root on that Mac, write the beta URL into `/Library/BoldOS/anchor/feed_url`. helperd reads the
file at each check. The Mac must also take releases by itself, and check often (the default is no automatic apply, and one check a day):
`sudo boldos prefs set update.auto apply` and `sudo boldos prefs set update.check-minutes 15`. A release then needs about 40 minutes: a
check, 10 minutes of soak, two more checks. Write the stable URL to go back. The Mac can go back at once after a promote, because the two feeds are then the
same bytes. Before that, the stable feed is older than the one the Mac accepted, so the Mac answers `blocked(feed_rollback)` until
the stable feed is newer. An owner's preference that chooses the feed is not built. Never add a key to the feed for this: a Mac refuses
a whole feed that has a key it does not know.

**`promote`** signs nothing: the bytes of the beta feed become the stable feed. It refuses unless all of these hold:

- the beta feed, in the site and live, is this build. The same version built again is another build;
- the proof is at most 6 hours old. It shows that the Mac reads the beta feed, accepted this feed, then committed this version, and
  that its last two feed checks after the commit read `current` and are at least 45 s apart;
- a hash over every file of the release on that Mac is the hash over the files in this package. The version alone proves nothing: a
  package that a person staged is installed without a feed;
- no hold is in force for stable;
- the feed is valid for 7 more days, neither feed was signed after it, and the stable feed offers no higher version. If one of these
  fails after the beta deploy, prepare a new version: the same version built again is refused.

The proof is one JSON object that `beta-proof.sh` reads on the Mac. It cannot tell helperd's own check from a person's
`boldos update`, so do not run that by hand for the proof. It says nothing about Mes or its VM.
`deploy` has no other ring than beta. So only `promote` and `stop` change the stable feed.

**Holds.** A hold is a record in `scripts/release/holds.json` on origin's `main`. `deploy` and `promote` read it there, never from the
checkout. To set or lift one, commit that file and push.

```json
{"format": "boldos.holds/1", "holds": [
  {"fault": "the update stops an app", "owner": "release lead", "ends": "2026-12-24T18:00-05:00", "lifts": "a green run of the step that shows it", "rings": ["stable"]}
]}
```

All five keys are needed. `ends` has a time zone and is at most 7 days ahead. After it, the hold does not block, and the plan
still names it. A file that is missing or does not read right blocks both feeds. Do not name a customer in it.

**`stop`** is the emergency way back: `release.mts stop --version <older release> --site ../boldos-site --yes`. It signs a new feed for
a release that the stable feed offered before, and puts it on both feeds, so no more Macs take the bad release. It never moves a Mac down:
a Mac that took the bad release needs a higher version. It refuses a version above the one that the stable feed offers. It reads no hold, and
goes on when the site has uncommitted changes (they go live too) or its commit fails. Then commit `public/releases` in the site by hand:
`deploy` and `promote` refuse until that is done. Do not restore the site first: that brings the bad feed back. It needs the signing identity and the `bold-helperd`
that `prepare` built, so run it from the checkout of a release. Without `--yes` it signs and checks but publishes nothing: do that once
before each promote.

To renew a stable feed before it expires, run `stop` with the version that it offers now. That also puts that version on the beta
feed, so do it between two betas.

### Prove a release in VMs

`scripts/release/prove.mts` runs the proofs of a release in lab VMs, two at a time, and writes one result file for the package
(`<git-common-dir>/proof/<sha256>.json`). It signs four lab feeds in the right order. It publishes nothing. Its header has the options, and
`scripts/release/prove/prove-vm.sh` says what each step does. A step fails on a new red line in `boldos verify`, on Mes that does not
answer, and on any state it does not know. A failure stops only the steps that need it, and a later run does only what has not passed.

| Steps | Needed for |
|---|---|
| `update` (with `base`) | every release: a healthy release that can never update again is the one fault that no later release repairs |
| `rollback`, `cut-switch`, `cut-soak` | a change in the updater, the supervisor, s6 or the plists |
| `cut-mes-stop`, `cut-mes-start` (with `base-mes`) | a change in the app upgrade |
| `new` | a change in the pkg scripts or the setup |

- First real run: 0.1.95 on 2026-12-24, one VM at a time, 2 hours 37 minutes. All steps passed but `new`, which had no clean image.
- A power cut here is the end of the VM's process. It does not lose disk writes, as a real one can.
- No VM holds a built iMessage VM, a real screen or the Installer window. The beta feed on a real Mac covers those.
- `new` needs an image with no BoldOS (`--clean-image`). Make it once by hand: `boldos uninstall --purge` asks a question on the VM's
  screen. Without it the result stays NOT PROVED.
- A release that brings another Mes than the public one is refused at the start: the steps wait for one Mes version.
- `promote` does not read the result file.
- A step also fails when Mes's hub is away for more than 60 s.
- `base` and `base-mes` wait until the Mes upgrade is closed (its own soak, 2 minutes). A Mac that restarts before that goes back to the old Mes,
  by design, and tries again an hour later. The steps from `base` need `--mes-new` at every wait.

### Limits of the first install

- **Not run on a Mac.** The script ran only against a local fake (`tests/install-from-feed.sh`). Real there:
  `curl` with `file://` URLs, `codesign --verify --detached` on a real ad-hoc signature, `plutil`, `shasum`, the
  time rules, the step lines and the exit codes. Faked there: the Developer ID requirement (the test uses the
  ad-hoc signature's own requirement), https, `pkgutil`, `installer`, `boldos` and root. The test mode
  (`BOLD_INSTALL_TEST=1`) is refused as root.
- `publish-layout` was run only to its refusals (an unsigned pkg, and an ad-hoc feed signature that `sign-feed`
  refuses). It was not run with a real Developer ID identity or a notarized pkg.
- **The install owner.** `postinstall` must find the owner (`docs/parts/pkg.md`, "The install owner"). When a root
  process with no person at the console runs the script, it finds none and the install fails. Write
  `<state>/install-owner` first in that case.
- A Mac that already runs BoldOS takes the pkg as an update (`postinstall` stages it). With `--answers`, setup then
  refuses when a passphrase is set.
- `wait-ready` waits 180 s. It was not measured on a fresh Mac.
- **`verify` can be red for a step that only a person does.** After setup, a verify-only module (for example
  `tailnet`: Tailscale installed and signed in) stays red until the person acts, so `boldos verify` exits 2 and the
  script exits 19 with the first red line. The install and the setup are done then. Not checked on a fresh Mac:
  which lines are red there.
- Setup refuses a module with `lockout_risk` (exit 4): such a change waits for `confirm`. No shipped module has it.

## Files and state

| Path | Holds |
|---|---|
| `/Library/BoldOS/releases/<version>/` | One release, root-owned |
| `/Library/BoldOS/current`, `previous` | Links to the running release and the one before |
| `/Library/BoldOS/bin/` | The stable launchers |
| `/Library/BoldOS/anchor/` | `team_id`, `feed_url`, `bad-versions`, optional `updates` |
| `<state>/staged.json` | The release a pkg staged. The end of the switch to it removes the file |
| `<state>/update/status.json` | The last check, and how the last switch ended (see "The update status") |
| `<state>/update/retry.json` | The version that went back for a fault outside it: `tries`, `reason`, `next_ms` |
| `<state>/update-report.json` | For an app's health report (0644): the last check and its answer, the last switch and its result, no reason |
| `<state>/update/feed-accepted.json` | The signed times of the newest feed accepted (`generated_at` only goes up) |
| `<state>/update/feed-check-<n>/` | The feed and its signature during one `codesign --verify` (root only, removed after) |
| `<state>/update/journal/` | One journal per switch (root only) |
| `<state>/update/deadman/<txn>/` | The dead-man's deadline, fire script, claim and the owner's stop records |
| `<state>/update/plists/<txn>/` | The saved plists of a switch |
| `<state>/update/pkg/` | The checked copy of a downloaded pkg, removed after the install |

`<state>` is `/Library/Application Support/BoldOS`.

## The feed is signed

Built on 2026-12-17. Before then the feed was not signed. A design note of 2026-12-16 named three options: (a) sign
the feed, (b) read the version inside the signed pkg, (c) both. (b) was built on 2026-12-16. (a) is built now, so
both are in place. (a) was first built with minisign and a separate key on 2026-12-17. The same day the owner chose
the existing Developer ID Application certificate instead, so there is no second key or password to keep, and the
minisign version was removed before any release carried it.

**Why.** The pkg is signed and its Team ID is pinned, but the feed chooses which signed pkg a box takes. Two threats
came from that. A downgrade: a feed names an older signed pkg (closed by (b), the version inside the pkg). A freeze: a
feed that hides a newer release, so a box stays on an old one and reads `current`. The signed feed closes the freeze
within the limits below, and makes a changed feed fail before anything is downloaded.

**How it works.**

- The publisher signs `feed.json` with `codesign --detached` and the Developer ID Application identity:
  `feed.json.sig` (`scripts/release/sign-feed`).
- helperd checks it with `/usr/bin/codesign --verify --detached <sig> -R =<requirement> <feed>`, with a 60 s limit
  and no shell (`crates/bold-helperd/src/feedfetch.rs`, `verify_feed_signature`). The requirement is Apple's form for
  Developer ID code (`crates/bold-helper-core/src/feed.rs`, `requirement`):
  `anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and
  certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "<team_id>"`.
  The first field marks the Developer ID intermediate, the second a Developer ID Application leaf. The Team ID is
  the anchor's `team_id`, the same pin as the pkg check.
- The times are in the JSON (`generated_at`, `expires_at`), because codesign signs the whole file.
- **Freeze protection.** helperd refuses a feed whose `expires_at` has passed (`feed_expired`). A lifetime longer
  than 90 days, an `expires_at` not after `generated_at`, or a `generated_at` more than one day ahead of the Mac's
  clock is refused too (`feed_time`).
- **Rollback protection for the feed.** helperd keeps the newest `generated_at` it accepted in
  `<state>/update/feed-accepted.json`. A feed generated before it is refused (`feed_rollback`). The same feed again
  is accepted.

**Key rotation is Apple's certificate renewal.** A new Developer ID Application certificate under the same Team ID
meets the same requirement, so a renewal needs no change on any Mac. A certificate that expires after it signed a
feed still checks, because `--timestamp` adds Apple's secure timestamp. A change of Team ID is a new pin: the boxes
must install a pkg by hand, as for the pkg's own Team ID.

**Moving existing boxes.** No release has been published to outside owners (no tag, no changelog; the first is R1 in
`docs/roadmap.md`). A release from before this change refuses the new keys in the feed (`blocked(feed_invalid)`), so a
test Mac on such a release moves on once by a pkg opened by hand. From then on the box refuses an unsigned feed.

**Limits.**

- The freeze protection is only as short as the feed's lifetime. A feed that hides a newer release still passes until
  it expires (at most 90 days; `sign-feed` signs for 30 by default). An attacker can serve the last good feed until
  then.
- An expired feed shows as `blocked(feed_expired)` in `boldos update` and `boldos status`. `verify` shows the update
  state as an info line, not red.
- The times are checked against the Mac's clock. A clock set far ahead makes a good feed look expired. A clock set
  back makes an expired feed look valid.
- A lost `<state>/update/feed-accepted.json` (a new install, a deleted file) forgets the last time accepted.
- Anyone who holds the Developer ID Application identity can sign a feed. That identity already signs every binary in
  a release, so this adds no new secret to guard. The pkg checks still apply to every pkg a feed names.
- **Offline.** The check reads local files and the system's trust store; the chain ends at Apple's root, which is on
  every Mac. A codesign process with network denied (`sandbox-exec`) still passed the requirement on a Developer
  ID-signed app (2026-12-17). That does not prove that the system's trust service made no network call for it.
  A revocation check, when the trust service makes one, is best effort: offline, a revoked certificate is not caught.
  Not verified with a real feed signature on a Mac with no network.
- **Not verified with the real certificate.** The tests sign ad hoc (`codesign -s -`). They prove the plumbing: a
  missing, changed or ad-hoc signature is refused under the real requirement, and with a test-only requirement
  (`Config::feed_requirement`) a good signature reaches the time rules and the pkg checks. The requirement string was
  checked against a Developer ID-signed app on this Mac (it passes with that app's Team ID and fails with another).
  `sign-feed` with the real identity, and helperd's check of its output, were not run. Run `sign-feed` once on the
  owner's Mac before the first signed release.
- Not verified on a Mac: an update from a release that does not check signatures to one that does.

Not verified: that `pkgutil --expand` of a signed pkg is safe to run as root against a hostile archive. The pkg is
expanded only after its SHA-256 and its Developer ID signature with the pinned Team ID pass, so only a pkg that the
release key signed reaches it. The read was checked on a pkg made by pkgbuild and productbuild on macOS 27; it was
not run on a notarized release pkg or on macOS 26.

## Limits and not verified

Run and scope:

- Update, rollback and update again ran on one Apple silicon Mac on macOS 27. Not run on macOS 26. Not run on Intel.
- The update switch is built for the appliance profile only. Another profile refuses `update.apply`.
- `updates: host` is built and tested with fake tools. It is not run on a Mac.
- The feed is signed, and an expired feed is refused, so a freeze lasts at most the feed's lifetime (see "The feed
  is signed", Limits). A downgrade through `update.apply` is refused by the version inside the pkg. A person who
  opens an older pkg by hand still runs its scripts.
- A Mac on the old launchd namespace (`com.boldos`) cannot move with `boldos update apply`. A person or a host must
  open the pkg (`docs/parts/pkg.md`).
- Apply was on command only until 2026-12-19. The automatic apply (`update.auto`, "Automatic updates") is built and
  tested with fake tools. It has not run on a Mac.
- With `update.check-minutes` set low, a release that fails before the switch (a download or a pkg check) is
  downloaded and checked again at each check.
- Release notes are built and tested with fake tools. No release with notes has been published, and no Mac has shown
  them.

Known limits of the switch:

- A stop can be lost when helperd and the supervisor are on different releases. An older `bold-sup` refuses or
  ignores `--keep-stopped`, and a stop that lands between helperd's read and its restart is undone.
- An update from a release older than the rollback fixes is rolled back by that old release's helperd. The old code
  ignores restore errors and reports `rolled_back`.
- The dead-man's fire script and helperd can recover at the same time. helperd waits 60 s for the script's outcome;
  a fire that boots out several daemons can take longer.
- The dead-man's first deadline (`update_return` + `update_health`, 420 s) is shorter than a clean supervisor drain
  can take.
- A rollback to a helperd that writes no `seq` in module receipts leaves the receipts in the wrong order until a
  current helperd writes them again. Their contents are right.
- The stalled-commit state lives in memory. A helperd restart forgets it, runs the 20 fast tries again and refuses
  `update.rollback` with `committing` until they run out.
- A queued rollback request on a stalled switch also lives only in memory.
- A helperd crash between a rollback's `end` line and the disarm leaves a closed journal and an armed dead-man. The next
  start of helperd removes its job, but only when it could read every journal. When the deadline passes before that start, the dead-man fires over the closed
  state. Not reproduced on launchd.
- A rollback request can lose a race with the commit. The answer says `rolling_back`, but the release commits. The
  recovery: run `boldos update`; when no switch is open, run `boldos update rollback` again. Not reproduced
  outside a reading of the code.
- A service row has the supervisor's uid, so it can kill the supervisor or hold its socket. An update reads that as
  failed health: it rolls back and can mark a good release bad.
- A slow `launchctl print` under load can refuse a supervisor call. Stop-class calls and the update's own calls use
  the long budget (`Budget` in `crates/bold-helper-core/src/tree.rs`); `status` and `verify` use the short one.
- The dead-man's fire script runs a module's `restore` as root, whatever the module's grant. No shipped module
  has `lockout_risk` today, so the script runs none.
- A module's earlier receipt lives only in memory during a reapply. A crash before the commit leaves the new
  receipt naming a failed transaction.
- An emergency `app.stop` writes its job record and stop record before it sends the stop. A hung disk delays the
  stop. Not measured.
- An exposure that an old release made as root can refuse `expose.off` from the owner when the Tailscale CLI is not
  on a root-only path. The recovery is in the reply's `suggestion`. Not reproduced on a real `tailscaled`.

## Where the code is

- `crates/bold-helperd/src/update.rs`: the verbs, the download and the checks.
- `crates/bold-helperd/src/update_status.rs`: the status and the check interval.
- `crates/bold-helperd/src/host.rs`: what the switch does to processes (launchctl, lsof, the supervisor client).
- `crates/bold-helperd/src/feedfetch.rs`: curl as `_boldsvc`, the staging dir, and the check of a feed's signature.
- `crates/bold-helperd/src/auto.rs`: the automatic apply and upgrade.
- `crates/bold-helperd/src/switch.rs`: the switch engine, health, the commit, the rollback.
- `crates/bold-helperd/src/launchers.rs`, `plists.rs`, `prune.rs`: the launcher, plist and prune steps.
- `crates/bold-helper-core/src/feed.rs`, `deadman.rs`, `layout.rs`, `journal.rs`: the feed parser, its signature
  requirement and time rules, the dead-man, the release layout, the journal.
- `scripts/release/build-pkg`, `build-preowned`, `catalog-json.sh`, `check-release-bins.sh`: the release build.
- `scripts/release/sign-feed`, `signing.sh`: the feed's signature, and the Developer ID identities that `build-pkg`
  and `sign-feed` share.
- `scripts/release/install-from-feed.sh`, `publish-layout`: the first install from the feed, and the release layout
  for the site (`tests/install-from-feed.sh` tests both).
- `scripts/release/pkg/plists.sh`: the one source of the LaunchDaemon plists.
- Tests: `crates/bold-helperd/tests/update.rs` (fake tools, a fake process host, second-long knobs, a feed signed ad
  hoc and checked by the real `codesign`), the tests in `feed.rs` (the time rules, the requirement), and `ci.sh`
  (`sign-feed` refuses its own ad-hoc signature).

History: `docs/history/contract-v1-full.md` ("Update"), `docs/history/architecture-v0.1.md` (section 5).
