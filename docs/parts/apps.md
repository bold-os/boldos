# Apps

The app layer installs a service from a fixed catalogue and keeps it running. An app is a list in the release:
the owner picks an id, and BoldOS does the download, the checks, the data directories, the supervisor rows and
the verify. An app listens on loopback only until a person opens a door for it. Each app verb is a helperd verb,
so the tiers, the lock, the job and the audit log are those of `docs/parts/helperd.md`.

## How it works

### The catalogue

The catalogue is a part of the signed release. No command adds an app, and no command takes a URL or a path.

- `catalog/native/<id>/app.json` is one app, written by hand. Its shape is `boldos schema app`.
- `catalog/components.json` pins each third-party binary. Its shape is `boldos schema component`.
- The release build joins the apps into `catalog.json` and copies `components.json` beside it
  (`scripts/release/catalog-json.sh`). Then `bold-helperd --check-catalog <dir>` checks the two files, and the
  package build fails on a problem.
- helperd reads the two files again on each app verb, with the same checks. A bad catalogue is an internal
  error, and `boldos verify` shows one red line for it.

The checks are strict (`crates/bold-proto/src/catalog.rs`):

- An unknown key is refused, in an app, a row, a session agent or a component.
- An id is lowercase letters, digits, `.` and `-`, with a letter first. A row id is the app id, or the app id and
  a suffix. A port belongs to one app only.
- The text may use three placeholders: `${component}` (the directory of the app's binary), `${data}` (the app's
  data directory) and `${bin}` (the BoldOS `bin` directory). helperd fills them in at install.
- The program of a row must be under `${component}/` or `${bin}/`. So a row can run only a checked component or
  a BoldOS binary.
- Loopback only. A row cannot bind an address that leaves the Mac, and a probe can name only the loopback host.
- An app may hold a `lan` block. It says how the app binds the LAN address after a person approves `expose lan`.
  It is the one place where a LAN address is applied.
- An app may hold a `sandbox` block: what the catalogue opens in its rows' Seatbelt profiles, or the rows it starts
  with none, each with a reason (`docs/parts/sandbox.md`, "The catalogue key").

Each app has a catalogue tier: `verified` (tested on macOS) or `community`. This tier is a label for the owner.
It is not the verb tier of helperd.

The catalogue has two apps today:

- **`ollama`**: a local LLM server on `127.0.0.1:11434`. Its binary is a pinned component. Its models are in its
  data directory.
- **`preowned`**: transcription, speech, chat and embeddings from the models built into macOS. Its binary is
  bundled in the release, not downloaded. It has one supervisor row (speech and transcription, port 8027) and
  one session agent in the owner's login session (chat and embeddings, port 8028). A client must use the right
  port.

### Package apps (`boldos.json`)

A package app is a vendor's own product, such as Mes, that BoldOS hosts. Its `app.json` has a `package` block
and no `rows`: the rows come from the manifest that the vendor's pkg ships, `boldos.json` (schema
`boldos schema package`, parser `crates/bold-proto/src/package.rs`, design
`docs/plans/2026-12-18-hosted-apps.md`).

- **The catalogue grants, the vendor asks.** `package.grant` (signed with the release) is the most the app may ask
  for: the highest row priority, VM slots and reserved slots, the host setting keys, the privacy services,
  timers, backup exclusions, secret names, a guest network, and one row in the owner's session. A manifest
  outside the grant is refused whole.
- **Rows** follow the catalogue's row rules. One more placeholder, `${package}`, names the placed payload, and
  `run[0]` must be under `${package}/` or `${bin}/`. Every row is `managed: sup`, but the one session row
  (`managed: session`, below, "The session row"). A timer row (`kind: timer`, `schedule`) needs `timers` in the
  grant.
- **Priority:** `background`, `normal` or `critical`, at most the grant's. Each row takes the package's priority
  unless it names a lower one. `critical` rows are never shed first (`docs/parts/guard.md`).
- **Needs:** `vms` (`macos` guests, `reserve` slots held for this app alone; at most 2), `memory_gb`, `disk_gb`,
  `network` (`listen` ports, each in the app's `ports` and covering every row port; `outbound` kinds), `tcc` (privacy
  grants a person must give, each naming its row), `session` (`none`, or `aqua` for a session row, with
  `session: true` in the grant) and `session_data` (with `aqua` only).
- **Install needs.** Three jobs that a vendor's install scripts ran as root. The scripts never run under BoldOS,
  so the manifest asks and helperd does the job (`crates/bold-helperd/src/pkgneeds.rs`). Each needs its own grant
  key:

  | Manifest | Grant | What helperd does |
  |---|---|---|
  | `needs.backup_exclude: ["cell"]` | `backup_exclude: true` | Keeps each `${data}/<dir>` out of Time Machine and Spotlight. Each dir must be one of the app's `data`. |
  | `needs.secrets: [{"name": "licence", "why": "..."}]` | `secrets: ["licence"]` | Copies the vault secret `<id>-<name>` (`mes-licence`) to `${data}/secrets/<name>`. |
  | `needs.vms.net: {"isolate": true, "host_ports": [8495]}` | `vm_net: true` | Isolates the app's VMs on vmnet's shared network with a pf anchor (`docs/parts/vm.md`, "Guest network"). |

  `host_ports` must be ports of the app, and `vms.net` needs `macos` 1 or more. `isolate` must be `true`.
- **Settings:** `{key, want, why}` from a closed list (`grant::SETTINGS`), each in the grant. BoldOS applies a
  setting through the module that owns it; the app never writes it. `filevault.*` is refused for every app.
- **Update:** `by: boldos` only: BoldOS updates the payload and the vendor's own updater does not run.

`boldos package check <boldos.json> --app <app.json>` runs the same check for a vendor's build (exit 0 accepted, 2
refused, one line per problem).

#### The session row

A package's rows run under bold-sup as `_boldsvc`. One kind of work cannot: Apple's Virtualization framework
creates and starts a macOS guest only for the user logged in at the console (`docs/parts/vm.md`, "A VM row runs in
the owner's session"). So a package may run **one** row in the owner's login session, as the app's LaunchAgent, the
same mechanism as a catalogue app's session agent (below).

```json
"rows": [ ...,
  {"id":"demo-vm","kind":"server","managed":"session","expect":"up","stopGraceS":30,
   "run":["${bin}/boldos","vm","run","--app","demo","--","${package}/bin/start-vm"],
   "env":{"VM_HOME":"${data}/vm"}}],
"needs": {..., "session":"aqua", "session_data":["vm"]}
```

- **The grant** must say `"session": true`. Without it `needs.session: "aqua"` is refused.
- **Its own permission.** The row runs the vendor's code as the owner, with the owner's files, so the grant alone
  does not decide it. An install of an app whose grant says `session: true` is tier 2 (`apps::install_rises`): an
  agent's call stops before any download, with an approval whose words and canonical args name it
  (`pkgsession::ASK`), the pin's version and its SHA-256. The approval binds that artifact as an upgrade's does
  ("Upgrade"): a new pin seen when the call is routed makes a new approval; one the job's channel check finds spends
  the approval and asks again. A person at a root terminal
  (`sudo boldos app install <id>`, `sudo boldos setup`) goes through at once. A `needs.set` never installs such an
  app (no person is behind it): its answer names `sudo boldos app install <id>`. An upgrade that asks for a session
  row newly asks the same words. A delegate approves it only with scope `all`.
- **The record.** The receipt's `session_row.authorized` is `{by, version, sha256, ts}`: who authorized it (`person`,
  or `delegate <name>`), for which artifact, and when. A tier-1 upgrade keeps it; an upgrade that asks for the row
  newly writes a new one. `boldos verify` shows it as the info line `<id>.session.owner` (below, "Verify").
- With `session: "aqua"` exactly one row has `managed: "session"`. With `none` (the default) no row may.
- **Its keys** are a subset of a row's: `id`, `kind` (`server`), `tier`, `managed`, `expect` (`up`), `run`, `env`,
  `cwd` and `stopGraceS` (1 to 300 s). No `port`, `ready`, `health`, `restart`, `priority` or `schedule`: launchd
  restarts it after a failure (`KeepAlive` with `SuccessfulExit: false`, at most every 10 s), and nothing probes a
  port. The placeholders are those of a row (`${package}`, `${data}`, `${bin}`). `run[0]` is under `${package}/` or
  `${bin}/` (for a VM: `${bin}/boldos vm run`).
- **It is not a registry row.** helperd writes it as the plist `/Library/LaunchAgents/co.boldos.app.<id>.plist`
  (label `co.boldos.app.<id>`): the owner-uid guard and the stopped marker of the session agent, Aqua only, `cwd` as
  `WorkingDirectory`, and `stopGraceS` as launchd's `ExitTimeOut` (the time between launchd's SIGTERM and its
  SIGKILL; absent: launchd's default, 20 s). The supervisor never sees it, so the resource guard does not either:
  the package's `priority` (also `critical`) and the memory shed do not apply to it. The lifeboat's last resort
  picks from processes of any uid, the role accounts' first, so it may still kill the session row's process
  (`docs/parts/lifeboat.md`).
- **`needs.session_data`**: each a one-name data dir of the app (one of its `data`, no repeats), at least one with
  `aqua`, none with `none`. helperd makes `${data}/<dir>` owned by the owner, mode 0700, instead of `_boldsvc`, and
  adds one inherited ACL entry for `_boldsvc`: `list, add_file, search, add_subdirectory, read, write, append,
  readattr, writeattr, readextattr, writeextattr, readsecurity, file_inherit, directory_inherit`. No `delete`, no
  `chown`, no `writesecurity`. **Why:** the session row (as the owner) and the app's other rows (as `_boldsvc`)
  share the dir, for example a VM's log and the ssh key of its guest. ssh refuses a key that is
  group- or other-readable only when the caller owns it, so the mode bits stay owner-only (0700 dirs, 0600 key) and
  `_boldsvc` reaches the files through the ACL. Every file and dir made in it later inherits the entry (checked on a
  development Mac, 2026-12-18). `_boldsvc` cannot delete there.
- **How helperd makes it, without following a link.** `_boldsvc` owns `${data}`, so root never resolves the path:
  it opens `${data}` from `<state>` down without following a link, makes the dir with `mkdirat`, opens it
  `O_NOFOLLOW`, sets owner and mode on the open dir, and puts the entry on it through the descriptor (`chmod` on
  `/dev/fd`). A link in place of the dir is refused. `needs.backup_exclude` may name a session dir: the
  exclusion works on it as on any data dir.
- `${data}` stays `_boldsvc`'s, mode 0750 with the group `_boldctl` (inherited from `data/apps`, 0755). The install
  owner is in `_boldctl` (the pkg's postinstall adds them), so the owner's session can reach `${data}/<dir>`.
- **VM slots.** `boldos vm run --app <id>` from the owner's session takes a slot: the owner is in `_boldctl`, and the
  slot files are `_boldsvc:_boldctl` 0660 in a `root:_boldctl` 0751 dir. A session row has no `BOLD_SUP_ID`, so
  it must name `--app`.

#### The pkg

A package app's component is a pinned `.pkg` (`archive: "pkg"`). Only a package app may use a pkg, and a package
app's component must be one. The download, the size and the hash are those of every component. Then, in the
root-only work directory:

1. **Signature.** `pkgutil --check-signature` must pass. Its certificate chain must start with
   "Developer ID Installer: ... (TEAMID)", and the Team ID must equal the pin. This runs before anything reads the
   pkg's contents.
2. **Expand.** `pkgutil --expand-full` unpacks the pkg. BoldOS never calls `installer`.
3. **Walk the tree**, as for every component.
4. **Payload.** The one `Payload` directory that holds the manifest (`package.manifest`, default `boldos.json`):
   `Payload/` in a flat pkg, `<name>.pkg/Payload/` in a product archive. None, or more than one, is refused.
5. **Pkg id.** The `identifier` in the `PackageInfo` beside that payload must equal the catalogue's `pkg_id`.
6. **Manifest and needs** (below, "An install").
7. **Signature of `exe`**, a path in the expanded tree, as for every component.

**The vendor's scripts never run.** A preinstall or postinstall in the pkg stays a file in the work directory.
The payload is placed under `/Library/BoldOS/components/<name>/<version>/`, never where the pkg's own install
location points. A failed check is exit 4 and names it: `signature`, `team_id`, `payload`, `pkg_id`.

### Components

A component is a third-party binary. It is not in the package. `components.json` pins its URL (https only), its
SHA-256, its size, its version and the Team ID of its signature. An install downloads it and checks it in this
order (`crates/bold-helperd/src/component.rs`):

1. **Download as the service user.** `curl` runs as `_boldsvc`, never as root, into the staging directory. It
   accepts only https and stops at the pinned size.
2. **Open safely as root.** `_boldsvc` owns the staging directory, so a service could put a link there. Root
   opens the directory and the file without following a link, and refuses a file with more than one hard link.
3. **Size and hash.** The size must equal the pin. Root copies the file into a root-only work directory and
   hashes the same bytes on the way. So the file that is checked is the file that is unpacked.
4. **Unpack.** The member names are listed first: no absolute name and no `..`. Then the archive is unpacked.
5. **Walk the tree.** Only directories, regular files with one link, and relative symlinks that stay inside. No
   device, no setuid or setgid bit. Group and other write bits are cleared.
6. **Signature.** `codesign --verify --strict` must pass, and the Team ID of the binary must equal the pin.
7. **Place.** Each entry becomes `root:wheel`. One rename puts the tree at
   `/Library/BoldOS/components/<name>/<version>/`. A receipt records it.

A failed check removes the work directory and names the check. Nothing half-installed stays, also after a crash: the
install keeps its undo list in the app's open-change journal (see "Upgrade"), and the next start, or the same install
again, runs it. A pin that is
already installed is used again, and its signature is checked again. BoldOS does not use Homebrew.

#### A private download (`auth`)

A component may have no public URL. Then its pin has `"auth": "<component>-<name>"` (for example `mes-feed`) and its
`url` is a path that starts with `/v1/blob/`. The pin (version, SHA-256, size, Team ID) stays in the signed
catalogue. The host and the credential are in the vault, never in the catalogue.

- The vault secret is one line of JSON: `{"base":"https://<host>","token":"<token>"}`. `base` is `https://` and a
  host, with no path. `token` is 16 to 512 of `A-Z a-z 0-9 . _ ~ + / = -`. An optional `"box"` (1 to 64 of
  `a-z 0-9 -`) names the vendor's id of this box; a channel feed must then name the same box (see "A channel").
  A `box` that is there but malformed blocks the channel (`blocked(auth)`); the download of the pin ignores it.
- helperd joins `base` and the path. `curl` still allows only https, also after a redirect.
- The token goes to `curl` in a `--config` file, never in an argument. helperd makes the file in the staging
  directory (new, not through a link, mode 0600, owner `_boldsvc`) and removes it on every exit path.
- A missing or malformed secret fails the check `auth` and places nothing. The next step names
  `boldos secret add <name>`. The error never holds the token.
- The name must start with the component's name, so one pin cannot ask for another app's secret.
- The size and hash checks are the same as for any component: a wrong byte from the host is refused.

The two owner steps for the hosted app `mes`: `boldos secret add mes-licence` (its licence, see "Package apps") and
`boldos secret add mes-feed` (the JSON above, given to the owner by the vendor).

#### A channel (`channel`)

Reversal in part of decision 16, 2026-12-19: a component with `auth` may also name a signed channel. Then a newer
release of the app reaches the box with no BoldOS release (`crates/bold-helperd/src/channel.rs`). A release whose
catalogue has no `channel` block behaves exactly as before.

```json
"channel": {"path": "/v1/component/mes/feed.json", "min_version": "1.0-436", "max_days": 14}
```

- The pin stays. It is the target before the first good check, and the floor of what the channel may offer.
- `path` is `/v1/component/<name>/...json` on the host of the `auth` secret. The signature is at `path` + `.sig`.
- The feed (`docs/schemas/component-feed.json`) is signed by the component's own `team_id` with a Developer ID
  Application certificate: the same `codesign --verify --detached` check and requirement as the BoldOS feed
  (`docs/parts/update.md`, "The feed is signed"). There is no new key.
- The check runs on the update thread after the BoldOS feed check, when no switch is open, for each installed app
  whose component has a channel. A person's `boldos app upgrade <id>` and `boldos app install <id>` run a fresh
  check first. An install stops when that check fails (exit 4, `data.failed: channel`): the pin can be old, and it is
  never taken in silence.
- `curl` fetches the feed as `_boldsvc` with the token in a `--config` file, as a private download. Bytes equal to
  the last verified copy skip the `.sig` and `codesign`; their times are still checked, so a frozen feed expires.
- The feed is for one box. It names the vendor's `box` id and lists `token_sha256`: the SHA-256 of each live feed
  token of that box (1 to 8). The box refuses the feed unless the SHA-256 of its own token (the `auth` secret's
  `token`, hashed in memory, never logged) is in that list. When the secret also has a `"box"` key, the feed's
  `box` must equal it. A feed with no `box` or an empty `token_sha256` is refused. So a feed server that is broken
  into cannot give this box a genuine, newer feed signed for another box: the state is `blocked(feed_box)` and
  nothing downloads.
- The parse is strict. The times follow the BoldOS feed's rules, with a lifetime of at most `max_days`, and
  `generated_at` never goes back (`<state>/apps/<id>.feed-accepted.json`).
- The offer is the highest release above the installed version and the pin, at or above `min_version`, not in the
  feed's `withdrawn` list, not in `<id>.bad-versions` and not in back-off. `applookup::load` lays it over the pin:
  version, url, SHA-256 and size only. Team ID, archive, `exe`, `auth`, `pkg_id` and the grant always come from the
  release, so the tier-1 rule of an upgrade holds.
- A channel component's pkg must carry the pin's version in its `PackageInfo` (`1.0.436` is `1.0-436`), so a feed
  cannot relabel an older signed pkg. A component with no channel is not checked for this.
- A channel component never moves down: an upgrade to a lower pin answers `unchanged` with state
  `newer_installed`. To go back, publish the good build under a new version and withdraw the bad one, or ship a
  BoldOS release whose catalogue has no `channel` and pins the old SHA-256.
- An automatic upgrade of an offer whose bytes did not arrive whole (check `download`, `size`, `sha256` or `auth`)
  goes into back-off (`<state>/apps/<id>.backoff.json`: 1 h, then 6 h) instead of `<id>.bad-versions`. So does an
  offer that needs a secret that the vault lacks, or a need that this Mac does not meet now (its free disk, for
  example): it is downloaded again at the first check after each wait, and taken without a person once the lack is gone.
  Every other failure holds the version as before, also too little RAM (check `memory`), which does not pass by itself.
  Each version has its own back-off. An offer in back-off or held is not laid over the pin. When the release's pin lies
  between such an offer and what runs, the offer waits at least the check interval and 1 h (25 h at the default, one
  check a day), and no other offer goes before the pin: so the next check takes the pin, and a later one the offer. An
  offer that asks for more is held only when the pin lies between. A person's upgrade clears both.
- Every problem fails closed: a failed check stores no offer, the app keeps the version it runs, and it is never
  stopped for a feed problem. The state is the info line `<id>.channel`: `current <version>`, `available <version>`,
  `available <version> (needs BoldOS <x>)` (below), or `blocked(auth|feed_unreachable|feed_signature|feed_invalid|feed_box|feed_time|feed_expired|feed_rollback)`, and
  `backoff <version>[, <version>]` when some wait. A change of state is an `update.step` event with `step: channel`.

##### The oldest BoldOS a release runs on (`min_boldos`)

A vendor build can need a newer BoldOS than a box runs: a manifest key the box does not know is refused at staging
(`bold_proto::package`), so before this field such a release was downloaded, refused and held. A release in the feed
may say so instead:

```json
{"version": "1.0-500", "url": "/v1/blob/<sha256>", "sha256": "<sha256>", "size": 123, "min_boldos": "0.1.95"}
```

- `min_boldos` is a BoldOS version (`MAJOR.MINOR.PATCH`). At or below the BoldOS that runs, the release is read
  strictly and offered as any other. Above it, the release is skipped: never downloaded, never held, never stopped
  for. Only its `version` and `min_boldos` are read, so a key this BoldOS does not know in that release refuses
  nothing. A vendor that adds a key to the feed later sets `min_boldos` on the releases that use it, and older boxes
  skip those releases instead of refusing the feed. A `min_boldos` that is not a version refuses the feed.
- The highest skipped release above the offer (or above what runs) is the one the box waits for. With nothing else
  to take, the state is `waiting` and the info line reads `available 1.0-500 (needs BoldOS 0.1.95)`. With an older
  release to take, `available 1.0-499; 1.0-500 needs BoldOS 0.1.95`. The status keeps `waiting: {version,
  min_boldos}`, the label change is the usual `update.step` event (with `waiting` and `needs_boldos`), and a
  person's `boldos app upgrade <id>` answers with what it waits for and `boldos update apply`.
- After a BoldOS update commits, the channel is checked again before the automatic upgrades (`auto::after_switch`):
  the release that waited is offered then. A stored offer whose `min_boldos` is above the BoldOS that runs (a
  rollback to an older one) is not laid over the pin.
- The held list is unchanged (decision of the app-compat lane, 2026-12-21): a version held under a release is tried
  once after each new BoldOS release, and its line stays with the release it failed under. Clearing every hold when
  a BoldOS update commits (proposed in review) retries the same versions at the same moment, but deletes the record
  of what failed and why, and a rollback to the release would retry them again. With `min_boldos` the common cause of
  a hold that a newer BoldOS fixes (a manifest the box cannot read) no longer makes a hold at all.

Every BoldOS from 0.1.91 on reads `min_boldos`, and requires `box` and `token_sha256`. When a box's feed token is replaced or
revoked, the vendor signs its feed again at once. Until then a box with the new token reads `blocked(feed_box)`.

### The app's own user

Each installed app is given a hidden user of its own, from a pool that BoldOS reuses (`crates/bold-helperd/src/pool.rs`).
A pool is needed because macOS 27 refuses a user delete from a LaunchDaemon (`docs/parts/pkg.md`, "Account deletes on
macOS 27"): helperd can make a user, but can never delete one.

- **The users** are `_boldapp1`, `_boldapp2`, and so on. Each is hidden (`IsHidden 1`), cannot log in (`UserShell
  /usr/bin/false`, password `*`), has the primary group `nogroup` and the home `/var/empty`, and has a uid from 900 to
  999 (`docs/parts/pkg.md`, "The account ids") that no account holds and that owns no file in the swept dirs (below).
- **Take.** `app install` takes a free pool user after the component checks pass, so a refused download makes no
  user. **A user stays with its app** (2026-12-21): a user that served another app (its record's `app`, or the app
  of a remove that began) is never handed out. The app's own user comes first, then one no app has held, then a new
  one. So whatever a uid can leave that the sweep cannot prove gone (below, "Not handled") reaches only the app
  that made it. The cost is at least one uid per app ever installed, from a block of 100 (a failed install or an own
  user that is not ready also binds a uid to the app). A user that another app's remove left `taken` (its sweep
  failed) is swept again at a later install, one per install (the one tried longest ago), with the disposition its record holds, and stays that
  app's. A user with no record (from before the records) is not bound to an app: no row ever ran as one. When none is free, root makes one with `dscl`: first its receipt `receipts/user-<name>.json` (`"pool": true`,
  with the uid) and its pool record `receipts/pool-<name>.json` in state `creating`; then every attribute, the
  `UniqueID` last; then a read-back of the uid (alone on it), the group, the home, the shell, `IsHidden` and the
  password `*`, and the account's GeneratedUID goes into the receipt (an account with no GeneratedUID, or a receipt
  that cannot take it, fails the make). The new name and uid are ones that no user receipt, app receipt or pool
  record holds. The app receipt's `user` names the user, and its record says `taken`,
  with the app and the txn. A failed install frees it again.
  - An install that stopped while it made a user leaves it `creating`: it is never handed out half made, `verify`
    shows it as "being made" (only while its account has no uid yet; any other red line stays red), and the next
    install sets what is still missing, with the same name and uid. It never sets a right uid or home again: macOS 27.3 lets
    a daemon set a new account's uid and home once, and refuses a change, also to the same value (`eDSPermissionError`). If that fails again, the install's take fails with
    that error: no second user is made for the same failure. A user whose receipt recorded a GeneratedUID is never
    made again: one whose account is gone or has another GeneratedUID is left out. When dscl refused the first step
    (the account was never made), the receipt and the record go: no id is used up.
  - No row runs as a pool user yet, so a take that fails (dscl refused, a bad receipt, no uid left) does not fail the
    install: the answer has a `user_note`, the receipt names no user, and the rows run as `_boldsvc` as before.
- **Never handed out:** a user that an app receipt names; a user whose sweep failed (until a sweep succeeds); and a
  user whose account is missing, has another uid or GeneratedUID, shares its uid with another account, or lacks one
  of its attributes. `boldos verify` reports each pool user as it reports the role users (`user.<name>`), with its
  own detail text: nothing needs a reinstall, the user is only left out of the pool.
- **Fail closed.** A pool record, an account receipt or an app receipt that cannot be read or is not JSON is never
  read as "no record". A pool record with no pool user's receipt (an orphan), an app receipt whose user has none or
  has another uid there, and a record whose `freeing` is not an app id and a disposition, names another app than the
  record, or is in another state than `taken` are refused too. While one
  is bad, no user is taken or made, and `verify` has a red line for the file (`receipt.<file>`). A recorded
  GeneratedUID that the directory does not show is a red line too: the account cannot be proven the same.
- **Free.** `app remove` frees the app's user. First helperd checks the account: its name and uid as its receipt and
  the app receipt say, in the block, alone on its uid, and the recorded GeneratedUID. When they disagree, nothing is
  signalled, swept or deleted: the record stays `taken` with a `note`, and the user is never handed out. Then:
  1. The record says `taken` with `freeing`: the app (`app`) and what the remove keeps (`keep`: `data`, the app's
     data dir; `purge`, nothing), before anything is deleted. The kept dir is derived from the app id every time
     (`<state>/data/apps/<app>`), never read from the record.
  2. The uid's processes are stopped (SIGTERM, then SIGKILL; never in test mode, never a uid outside the block).
  3. As the user itself, `find -x <dirs> -user <uid> -delete` in `<state>/data`, `<state>/secrets`, `/var/boldos`
     and the temp dirs (`/private/tmp`, `/private/var/tmp`, `/private/var/folders`). A link is deleted, never
     followed, and the user can delete only what it could delete anyway. The kept data dir is left out of this pass.
  4. As root, a walk of each dir from an open descriptor (`openat` with `O_NOFOLLOW`; the names come from the open
     descriptor, `fdopendir` on a dup, never from a path). Each file or dir the uid still owns (in a dir it cannot
     write, or in the kept data dir) gets mode `& 0700` (no setuid, setgid or sticky bit, nothing for group or
     other), loses its ACL (`chmod -N` on `/dev/fd/0`), goes to `root:wheel`, and is read back: the owner, the mode
     and the ACL (`ls -led` on its path, which must name the open object before and after; `ls` on `/dev/fd/0` shows
     the descriptor's own node, not the file's ACL). Before each change the open object is checked again: still the
     uid's, still the kind the walk saw, a file with one link. A dir of the uid that holds entries of other users (a
     shared dir in `/private/tmp`) goes to root but keeps its group and its group, other and sticky bits, and loses
     only setuid and setgid: mode `0700` would lock the other users out of their own files. Its other bits are
     every user's, so the next holder of the uid gets nothing from it that the other users do not. A dir is changed
     after its entries. A link, a fifo, a socket or a device that the uid owns, or a file of it with more than one
     link, fails the sweep: root changes no object it cannot be sure of. Then a last walk: anything still the uid's
     fails the sweep. The next app that gets the user cannot open any of it through the user's own rights.
  5. The record says `free`, with the counts (`found`, `deleted`, `reowned`, `skipped`), which are exact walks.

  Each root walk must see every dir it can. A dir that does not exist is skipped. A dir root may not open or list
  (`EACCES` or `EPERM`: macOS keeps root out of some data vaults in `/private/var/folders`) is skipped and counted
  (`skipped`) when the uid does not own it, and fails the sweep when the uid owns it. The owner's decision
  (2026-12-20): a skipped dir can hold files of the uid that the sweep does not see; a dir the uid owns cannot be
  skipped. When macOS refuses even a look at an entry, its owner is not known: it is skipped the same way in a dir that
  only its owner can write (by its mode; an ACL is not looked at) and that the uid does not own, and fails the sweep in any other. A direct entry of
  `/private/var/folders/<xx>` always fails it: macOS makes each user's own temp dir there, in a dir of root. Any other listing error, a link in place of a swept dir, a tree deeper than 256 levels, or a walk that
  takes more than 300 s fails the sweep. A new user's uid is checked with a whole walk too (no cheaper check is
  complete: the candidate uid alone, stopped at its first file, walks the same tree when the uid is free); it runs
  only when a take must make a user. A sweep that fails keeps the record `taken`, and the answer says so. The next
  install sweeps that user again before it would hand it out, with the app and the disposition the record holds; a
  `taken` record without one (an install that stopped) keeps everything under `<state>/data/apps`. A user with no record and no app receipt (an install from before the records, or after an
  `uninstall --leave-accounts`) is swept the same way first. A user whose record says `free` is handed out without a
  new sweep: nothing runs as it after the sweep.
  **Open fault: on macOS 27.3 the sweep of an app that ran as its user fails.** macOS makes a data vault,
  `com.apple.LaunchServices.dv`, in the user's own temp dir and keeps root out of it (`EPERM`). So a remove leaves the user
  `taken`, and the app's next install takes another one: one more uid of the 100 for each remove. The remove itself is ok
  and says so in its `notes`. Seen in a VM on 2026-12-25 with Ollama. Repair it before an app gets the `pool_tested` mark.
- **Delete.** Only the full uninstall at the Mac's screen (`sudo boldos uninstall`) deletes the pool users, with
  the role users (`docs/parts/pkg.md`). It stops their processes, deletes their files in the temp dirs, and deletes
  only an account that is the one its receipt recorded.
- **An upgrade** keeps the app's user.
- **What the user does not do yet.** The rows still run as `_boldsvc` (the supervisor runs every row as its own
  uid), so the app's data dirs and the `session_data` ACL entry stay `_boldsvc`'s. A data dir owned by the app's user
  would lock the app's own rows out of it. Both move to the app's user when its rows run as it (`docs/roadmap.md`,
  "Isolation", step 3).
- **After the move** (`boldos app isolate`, below; no app has moved outside a test). For an app whose receipt says
  `runs_as: "pool"`, the row user in this file's `_boldsvc` places is its pool user: delivered secrets, the session data's
  ACL entry, the data dirs and the sandbox's dirs. If its receipt names no valid pool user, these fail; they never fall
  back to `_boldsvc`. `app.remove` of such an app first gives the data back to `_boldsvc`. If that fails, the remove
  stops with the receipt, the data and the user in place, because freeing the user would give what is left to root.
- **Not handled: what a freed user may leave.** A uid's retirement is its processes and its files in the swept dirs.
  Not covered, and so not proven gone when a user is freed: its `crontab` and `at` jobs (`/private/var/at`); its
  `user/<uid>` launchd domain (a job a row submitted); System V and POSIX IPC (shared memory, semaphores, message
  queues) it holds; its files in `/Users/Shared` and in any dir outside the swept ones; its files on other volumes
  (`find -x` and the walk stay on one device); a keychain it made; open descriptors passed to other processes. Since
  a user stays with its app ("Take"), none of these can reach another app: the uid is quarantined to the app that
  made them. They can still reach the same app's next install after a `--purge`.

### An install

`boldos app install <id>` is a tier 1 job. Each step that makes something records its undo. A failure runs the
undos, newest first, so a failed install leaves what was there before.

1. The component, as above (or, for a bundled app, a check that the release holds the binary). Then the app's
   user from the pool (above, "The app's own user"; check `user`).
   For a package app, two more checks run in the work directory, before the payload is placed:
   - **The manifest.** helperd reads `<payload>/boldos.json` (no link followed, at most 256 KiB) and checks it
     against the grant. A refusal is exit 4 with the check `manifest`, and `data.problems` lists every problem.
   - **The needs.** `needs.memory_gb` must fit in the Mac's RAM, and `needs.disk_gb` in the free space of the data
     volume (the readings of `boldos room`). More than the Mac has, or a reading that fails, is exit 5 with the
     check `needs`, or `memory` when the RAM is too small.
   - **The secrets.** Each secret in `needs.secrets` must be in the vault. If one is missing, the answer is exit 3
     with the check `secrets`, `data.missing`, and `ask_user` `run: "boldos secret add mes-licence"` (`where:
     own_terminal`). Nothing is placed. A person adds the secret, then runs the install again.
2. The data directories. `_boldsvc` makes them, so root never writes below a directory that a service controls.
   A package's `session_data` dirs are the owner's instead, made through open directories (above, "The session
   row"; check `session_data`; the undo removes a dir it made while it is empty). For a package app, then its
   install needs, in this order (each with its undo):
   - **Backup exclusions.** `tmutil::add_exclusion` (sticky, as root; docs/parts/disk.md), read back with `tmutil isexcluded`. A
     failure fails the install (check `backup_exclude`). Then the Spotlight entry, through `bold-mdexclude`, with a
     receipt (`receipts/spotlight-app-<id>-<dir>.json`). Spotlight is best effort: its result is in the app receipt.
     Each part of the path must be a real directory: a link is refused before `tmutil` sees it.
   - **Secrets.** helperd writes the value to `${data}/secrets/<name>`: owner `_boldsvc`, mode 0600, in a 0700
     dir. It never writes by path: it opens each dir from `<state>` down without following a link, makes a new file
     there, sets its owner, and renames it into place. The receipt keeps only the fingerprint (check `secrets`).
   - **The guest network.** The pf anchor, rebuilt from the receipts with this app in it, and loaded (check
     `vm_net`).
3. The row profiles (`<state>/sandbox/<row>.sb`, `docs/parts/sandbox.md`) and the registry fragment
   `registry.d/app-<id>.json`, with the placeholders filled in and each native row's run behind `sandbox-exec`
   (check `sandbox`). helperd then builds the registry again and asks the supervisor to reload. A package app's rows are the manifest's: `${package}` is the
   placed payload, and each row has the package's priority unless it names a lower one.
4. A start of each row through the supervisor. The start waits for the row's ready probe.
5. For an app with a session agent, or a package with a session row: its LaunchAgent plist, loaded
   (`launchctl bootstrap gui/<owner uid>`) when the owner is logged in (launchd has the domain `gui/<owner uid>`),
   also while another user has the console. Else it loads at their next login.
6. The app receipt, and the desired state `started`.
7. The app's verify lines. They must be green.

For a package app, the answer's `next` names `boldos setup` when the manifest asks for host settings, and one
System Settings step for each privacy grant. From then on every verb that acts on the app's rows (verify, start,
stop, remove) reads the rows from the receipt, not from the catalogue.

**Secrets after the install.** `boldos app start <id>` copies each secret from the vault again before the rows
start. `boldos secret add` or `rotate` of a secret that an installed app gets copies the new value at once. When that
copy fails, the vault keeps the new value, the answer stays ok and its `next` names each app that did not get it. A
`secret remove` leaves the last copy, and the verify line turns red (`no_vault_secret`).

The answer names the failed check in `data.failed` and says if the Mac was `restored` or `partial`. A failed
security check (size, hash, tree, signature, Team ID) is exit 4. A row that does not start or a red verify line
is exit 2. An app that is already installed answers exit 0 with `changed: false` (`state: already_installed`). When
the catalogue pins another version than the installed one, the answer is `state: upgrade_available` with the
installed version and the pin, and its `suggestion` and `next` name `boldos app upgrade <id>` (below): an install
never moves an installed app.

helperd refuses an install, an upgrade or a model pull when free disk space is below the floor
(`docs/parts/helperd.md`).

### Upgrade

`boldos app upgrade <id>` (`app.upgrade`, `crates/bold-helperd/src/appupgrade.rs`) moves an installed app to the
component its catalogue pin names now. A release that bumps a pin does not do it by itself: `verify apps` shows the
info line `<id>.upgrade` (never red), and the owner or an agent runs the upgrade. Reversal, 2026-12-19: with the
owner's preference `apps.auto-upgrade tier1` (by default `tier1` when `update.auto` is `apply`, else off), helperd runs it itself after an update commits and at
each feed check, unless the new manifest asks for more than the install has; that stays a person's step
(`docs/parts/update.md`, "Automatic updates"). It is a job in the style of an
install: each step records its undo, and a failure runs them newest first.

1. **The new component, checked as an install checks it.** The download as `_boldsvc`, size and SHA-256; for a pkg
   the signature (Developer ID Installer, the pinned Team ID) before the expand, one `Payload` with the manifest, the
   `PackageInfo` identifier equal to `pkg_id`, no vendor script run; the tree walk; codesign on `exe`. It is placed at
   `components/<name>/<new version>/`, beside the installed version, which is never overwritten.
   When the catalogue pins other bytes under the installed version, or the component receipt does not name the pin, the
   upgrade answers exit 5 and changes nothing. Only when that version's dir is gone is it fetched again.
2. **The new manifest**, checked against the grant, its `needs` against the Mac and its secrets against the vault, as
   at install. A secret the vault lacks is exit 3 (check `secrets`, `data.missing`, `ask_user` `boldos secret add
   <app>-<name>`) before anything is stopped, and the new dir goes.
3. **What it asks beyond the install.** helperd compares the new manifest with the installed one (read from the
   installed component dir; when that cannot be read, from the receipt, with the VM slots and the ports as none):
   a new secret, host setting or privacy grant; more VM slots or reserved slots; `session: aqua` newly; a new
   session data dir; a guest network newly; a new port of the Mac open to the guests (`needs.vms.net.host_ports`); a
   new port; a new backup exclusion; a higher priority; a timer row newly; a new outbound kind. A receipt records no
   VM slots, ports, timers or outbound kinds, so those read as none (a new version with any asks). Less of any of
   them is never asked. **The tier rule:** when the new manifest asks for nothing
   more, the upgrade is tier 1: the catalogue that pins it is signed inside the release, and the app gets no new
   power. When it asks for more, a person decides (tier 2). An agent's call then stops here with nothing stopped,
   keeps the checked new dir and a record (`<state>/apps/<id>.upgrade.json`), and answers exit 3 with an approval
   whose words list what is asked (`data.asks_more`) and the version and SHA-256 of the artifact. **The approval binds
   the artifact.** Its canonical args (what `boldos approval` shows, and what its `args_sha256` binds) are the call's
   `app` plus the staged record's `to`, `sha256` and `asks_more`. So an approval cannot be spent on other bytes, also
   under the same version, or on other asks: a new pin seen before the call is routed makes a new approval with the
   new words, and the first one stays unspent until it expires. Dispatch reads the binding once, for the key and for
   the job. The job checks it again: a spent approval goes on only when the pin's version and SHA-256 and the asks
   computed in the job are the ones it named, else the call stops as an agent's would and a new approval is made (the
   first one is then spent). A spent approval whose binding could not be read covers nothing. The same
   call after the person's `approval ok` is tier 2 and spends the approval; it checks the kept dir again (codesign, the manifest) instead of downloading again. A person
   at a root terminal (`sudo boldos app upgrade <id>`) goes through at once. A staged dir nobody approves stays
   until the next upgrade (which uses it, or removes it first when the pin moved on) or `app remove`, which removes
   the component's dirs and the record.
4. **The switch.** The app's rows stop through the supervisor, then its session agent or session row (a `bootout`
   with its grace), the order and grace of `app stop`. Then: the component receipt names the new version; new data
   dirs are made (an existing one is kept as it is: never emptied, never deleted); the session data moves (below);
   the backup exclusions follow the new manifest (a new one added, one it no longer names taken back); every secret
   is delivered again from the vault (one it no longer names is removed from `${data}/secrets`); the row profiles,
   the fragment, the registry and a supervisor reload; the LaunchAgent written from the new session row (or removed when there is
   none); the receipt, with `upgraded_from: {version, txn}` and `upgraded_ts`; the guest network anchor and
   `vm-reserve.json` rebuilt from the receipts. Then the rows start, and the session row (`bootstrap`, `kickstart`)
   while the owner is logged in. An app stopped by request stays stopped, and so does one row
   that a person stopped (`svc stop`): the supervisor's `userStopped`, or the session row's stopped marker.
   When the supervisor does not say which rows those are, the upgrade stops here, with nothing stopped.
5. **Health.** Every verify line of the app must be green within 90 s (2 s in test mode), read with the long
   supervisor budget. A red line, or any failed step, rolls back: the new rows stop, the new agent is booted out, the
   old receipt, fragment, LaunchAgent and component receipt are written back, the registry is built again and
   reloaded, the session data moves back, exclusions and secrets are as before, the old rows and the old session row
   start, and the new component dir is removed. The answer is exit 2 (exit 4 for a failed security check), with
   `data.failed` (`health` names the red lines), `data.outcome` (`restored`, or `partial` with `undo_problems`) and
   `from`/`to`.
6. **Soak.** After the first green the app runs for 120 s (600 ms in test mode), and every line is checked again
   (30 s to be green). A guest that came up once and fell over is rolled back the same way, with `data.failed: soak`.
   Rows that come up late are fine as long as they are green within the first 90 s. A row that a person stops
   while the upgrade runs passes the checks: it is no fault of the new version, and a rollback for another reason
   leaves it stopped. The change lock is held for the soak, so an update or another upgrade waits (an OS switch
   soaks 600 s).
7. **The old component dir** stays until the soak passed, so the rollback runs the old binary from where it
   was. Then it is removed: there is no downgrade verb, so a kept previous version would have no user and holds disk.
   It is kept when a process still runs from it (`ps`), another installed app names it, or the journal's `committed`
   could not be written (a rollback at the next start would need it). The answer (`old_component`) says so.
   One rule (`drop_unused`) removes every version dir that no receipt, staged record or open journal names and no
   process runs from. It runs at the start of each upgrade, after a failed one and after the soak, so the next
   upgrade removes a dir that was kept. When one of those files cannot be read, nothing is removed. The work dir of a
   download that a crash cut off (`components/.staging-*`) goes before the next download.

The job's audit lines and `verb.call` event are those of every job, as for an install.

**A helperd that dies part way** (app-compat lane, 2026-12-21). Every undo entry is written to
`<state>/apps/<id>.upgrade-open.json` (root, 0600) before the step it undoes runs, with the phase (`steps`, `soak`,
`committed`). The undo list was only in memory before, so a crash after the old rows stopped left the app stopped on
half of the new version. Now:
- The next start replays the journal under the change lock, once the supervisor answers (at most 120 s): the same
  undos a failed step runs, newest first. Once all of them worked, the version goes into back-off (1 h, then 6 h), so
  a crash does not loop. An `update.step` event with `step: app-recover` says what happened (`outcome:
  restored|partial|waiting|committed`).
- **The journal goes only when every undo worked** (2026-12-21; before, a partial rollback deleted it too, at a failed
  step and in a replay, and the app could stay stopped with nothing left to try again). What is left stays in it, from
  the first undo that failed on, also the ones after it that worked: a registry rebuilt before a file came back must be
  rebuilt again, and the old rows start last. `waits` says why.
- When the supervisor does not answer, nothing is undone and the whole journal stays.
- helperd tries an open journal again while it runs (after 30 s, then up to 5 min apart), when no other change holds the
  lock and no `app.stop` of that app runs. While a try runs, an `app.stop` of that app answers exit 5, as it does during
  an upgrade. The same problem again is no new event.
- `verify` is red meanwhile (`<id>.upgrade_open`, want `closed`, with the reason). The update's own health check does
  not read this line, so an app's open rollback never rolls a BoldOS update back.
- `app.start`, `app.upgrade`, `expose.tailnet`, `expose.lan` and the off of a LAN exposure answer exit 5 while it is
  open: what is left would undo them. `app.stop` works, and the try that finishes does not start the app then.
  `app.remove` ends the journal once the rows are stopped, so no later try brings the app back.
- A step that failed was the call's own answer: its version gets no crash back-off when a later try finishes.
- A journal in phase `committed` (the soak passed) only finishes the clean-up: the old dir and the staged record go.
- A panic in the steps (helperd lives on) replays the journal at once and answers exit 70.
- While a journal is open, `app.upgrade` of that app answers exit 5 and does nothing, not even "up to date" (its
  receipts may already name the new version). While an upgrade runs, `verify apps` shows `<id>.upgrade_open` as info.
- A journal that is not a 0600 file of the state root's owner, or holds an entry this release does not read, is not
  replayed. It stays, and the line is red (`not_replayable`), for a person.
- Each journal write also syncs the journal's folder, so that a power cut keeps the last entry.
- A journal that cannot be written stops the upgrade before the old rows stop.

**The session data on an upgrade.** A dir that becomes session data (Mes 1.0-410 -> 1.0-410-session: `cell`,
`_boldsvc`'s, with a 20 GB IPSW) is made the owner's as at install (the dir: the owner, 0700, the inherited ACL entry
for `_boldsvc`), and then each entry inside that `_boldsvc` owns becomes the owner's and gets the entry too (a dir:
the inherited entry; a file: `read,write,append,readattr,writeattr,readextattr,writeextattr,readsecurity`). Without
that the session row (the owner) could not write `_boldsvc`'s files, and `_boldsvc` would lose the files it owned,
because an inherited entry reaches only files made later. A dir that stops being session data goes back: the dir is
`_boldsvc`'s, 0750, without BoldOS's ACL entry, and each entry inside that the owner owns becomes `_boldsvc`'s
(their own entries stay: they name only `_boldsvc`). How the walk is safe (`pkgsession::reown`):

- **Nothing is copied.** A chown changes the inode, not the data, so the 20 GB IPSW costs what a small file costs;
  the time is per entry (one `chmod` process per entry for the ACL entry). The walk stops at 200,000 entries or 64
  levels, and the upgrade then rolls back.
- **No link is followed.** Root opens the dir from `<state>` down without following a link; a link in place of the
  dir is refused before anything changes. Inside, each name is looked at with `fstatat(AT_SYMLINK_NOFOLLOW)`, opened
  relative to its open parent with `O_NOFOLLOW` (a file also `O_NONBLOCK`), checked on the open descriptor, and
  changed on it (`fchown`, `fchmod`, `chmod` on `/dev/fd/0`). The names are listed from the dir's path, and only
  after checking that the path is still the open dir (same device and inode).
- **Left as it is, and named in the answer** (`data.reowned[].skipped`): a symlink (never followed, never
  re-owned); an entry not owned by the old owner (a hard link a row made to a root file is root's, so root never
  gives it away; such a dir is not entered); a file with more than one link (its other name may be outside the data:
  an owner's file linked in by the session row must not become `_boldsvc`'s); a fifo, socket or device.
- **No setuid file comes out of it.** A setuid or setgid bit is cleared before and after the chown.
- **It can stop and run again.** The ACL entry changes before the owner, and a dir that already has the new owner is
  still entered, so a second run finishes a half-done tree. An undo has no entry limit and goes on past an entry that
  fails; the failures are in its answer, and the undo then counts as not done.
- **Other ACL entries stay**, the owner's own ones too, in their order. `chmod +a` and `-N` on `/dev/fd/0` drop them,
  because `chmod` cannot read an ACL through a descriptor (measured on macOS 27, 2026-12-21; an upgrade lost them
  before). So helperd reads the entries with `ls -led`, checks that the path is still the open file, and writes the
  whole list with `chmod -E` on the descriptor. An inherited entry comes back as the file's own. An entry that `chmod`
  cannot write (its account is gone) stops the install or upgrade; a give-back or an undo goes on without the other
  entries and names them in its answer.

The rows are stopped while this runs, so no row writes in the dir.

### The move to its own user (`boldos app isolate <id>`)

The verb moves one installed app from the main tree (`_boldsvc`) to the apps tree, as its own pool user
(`crates/bold-helperd/src/appmove.rs`; the owner's six decisions of 2026-12-21, `docs/decisions.md`). It is Tier 2 and
CLI only. It refuses an app that the signed catalogue does not mark with `"pool_tested": true`; **no app has the mark
yet**, so it refuses every app outside a test.

1. **Checks, with nothing changed.** The app is started and green, and not exposed on the network. A session row that
   waits for a login does not count as green. The data holds nothing the re-own would leave out: an entry of another
   uid, a file with a second name, more than 200,000 entries or 64 levels.
2. **The user.** When the receipt names one, its account must be there as BoldOS made it; if not, the move is refused.
   An app with none gets one now. The receipt keeps it, also when the move fails: freeing a user gives root
   what it still owns in the data.
3. **Stop.** The rows and the session agent stop, the app leaves the main tree, and the move waits until that tree has
   retired the rows.
4. **The data** and the session data change owner.
5. **The switch.** The receipt says `runs_as: "pool"`, the fragment goes to `apps.d`, and the apps tree reloads.
6. **The watch.** The app has 90 s to be green, then it is watched for 120 s, every 0.5 s. Every row must have a process
   that runs as the pool uid, and the same process throughout. A timer passes when a run of it was seen as the pool uid;
   one that ends within 0.5 s can be missed, and the move then fails and is undone.

A failure undoes the steps, newest first, and stops at the first undo that fails: the old rows never start over data that
did not go back. A row that a person stopped during the watch stays stopped. The app's open-change journal
(`<id>.upgrade-open.json`, `kind: "move"`) holds what is left. helperd tries it again at its next start and while it runs; until then `<id>.upgrade_open` is red, and an upgrade, a start, an
exposure, another move and a remove of the app are refused. After a clean undo nothing stays open, and nothing moves the
app again by itself. There is no way back once the move has passed. When the journal can be neither marked `committed`
nor deleted (a full disk), the move stands in its answer, and helperd's next try puts the whole app back.

### How an app becomes supervisor rows

An app's `rows` are registry rows. At install helperd writes them, with real paths, to one fragment for the app.
The registry is the sum of the fragments. The supervisor (`bold-sup`) reads the registry and runs each row as
`_boldsvc`: it starts the row, probes it, restarts it and keeps its log (`docs/parts/supervisor.md`).

A native row's run starts with `/usr/bin/sandbox-exec -f <profile> -D ...`: the row runs in the Seatbelt profile
helperd wrote for it (`docs/parts/sandbox.md`), and so do its `ready.cmd` and `health.cmd`. The run of the
catalogue's VM launcher row (`sandbox.vm_launcher`, with the tool and its arguments pinned; such a row may have no
command probe), a row the catalogue turns off and the session agent have none.
`boldos app upgrade <id>` with no new version rewrites the profiles and the fragment when they differ from what this
release writes, with a health check and a rollback (`docs/parts/sandbox.md`, "Install, upgrade, refresh and
remove").

helperd is the only writer of the registry, and it talks to the supervisor as root. An app cannot edit its own
row. `boldos app start` and `boldos app stop` are a start or a stop of each row of the app, plus the session
agent. A row id is also valid for `boldos svc start|stop|restart <row>` and `boldos logs <row>`.

The desired state of each app (`started` or `stopped`) is in `<state>/config/desired.json`. Verify compares each
row to it: a stopped app with stopped rows is green. A file that cannot be read is never written over, because it holds
the choice for every app: an install or a start fails and names the file, and a stop works and says that it is not
recorded.

### The session agent

Some work needs the owner's login session (for `preowned`: the models that macOS gives only to a logged-in
user). Such an app has a `session_agent`. helperd writes one LaunchAgent plist for it, with the label
`co.boldos.app.<id>`, limited to the Aqua session.

A LaunchAgent in `/Library/LaunchAgents` loads in each user's session. So the agent's program starts with a
guard: it exits at once in a session that is not the owner's, and launchd does not start it again. It also exits
when the app is stopped on purpose (a root-owned marker file), so a stop survives the next login.

While the owner is not logged in, the agent's verify line is green with `needs_login`. The supervisor rows do
not need a login. A package's session row is the same LaunchAgent (above, "The session row").

### Start, stop and remove

`boldos app start <id>` and `boldos app stop <id>` are tier 1 jobs. They set the desired state and act on each
row and on the session agent or session row: a stop is `launchctl bootout gui/<owner uid>/<label>` (launchd gives
the process its `stopGraceS` before the kill) and the stopped marker; a start removes the marker, then
`bootstrap` and `kickstart` while the owner is logged in. A stop is done only when launchd has removed the
service (`launchctl print` exit 113, or 112 or 125 when the owner is not logged in at the screen), whatever `bootout` answered: it waits for that up to the plist's `ExitTimeOut`
and 30 s, and a service still loaded then (running, or not running but still exiting) is exit 2. A `bootstrap` that
fails while the service is loaded is fine (the `kickstart` follows); one that fails with it absent is tried again for
10 s, then is the start's error (m6, 2026-12-18: an upgrade took an exiting job for gone, its `bootstrap` failed and
nothing was loaded). A start also sets each session data dir's owner,
mode and ACL entry again. They have no rollback: a row that does not reach the wanted state is exit 2 with
the reason. A stop takes priority over a start of the same app, and a stop still acts on a full disk.

`boldos app remove <id> [--purge]` is tier 2: an agent gets exit 3 first, and a person approves. The order
protects a running service:

1. Turn off the app's tailnet exposure. A removed app must not leave a published port.
2. Stop the session agent (or the package's session row). If helperd cannot confirm that it is gone, the remove
   stops and deletes nothing.
3. Stop the rows, delete the fragment, build the registry again and reload. If the supervisor does not take a
   stop or the reload, the remove stops with exit 2 and keeps the receipt, the component and the data. Then delete
   the rows' profiles (a failure is a note).
4. With `--purge`: wait for proof that each row's processes have exited. Without the proof, nothing is purged.
5. Delete the agent plist. Remove the component when no other installed app uses it and no process runs from it.
6. For a package app, take back its install needs: the Time Machine exclusion (when the dir is still there), the
   Spotlight entry with a BoldOS receipt, and each delivered secret file. The vault keeps the secret. A problem
   is a note in the answer.
7. Sweep the app's user and give it back to the pool (above, "The app's own user"). The answer's `user` says
   `free` with the sweep's counts, or `taken` with a note.
8. Delete the receipt and the desired state. Then rebuild the guest network anchor without the app; it is flushed
   when no other app asks.

A remove that stops part way is safe to run again: the second `boldos app remove` finishes it.

**Data is kept on remove.** The app's data directory stays unless the call has `--purge`. With `--purge` the
delete runs as `_boldsvc`, and helperd refuses it when a link stands in the path. The answer says `kept`,
`purged` or `not purged` with the reason, and gives the data path. `_boldsvc` may not delete in a package's
session data dirs (its ACL entry has no delete): when only those are left, the answer says so and gives the owner's
`rm -rf <path>`.

### Models

`boldos model pull <name>` is a tier 1 job for Ollama only. The name is `name[:tag]`: lowercase letters, digits,
`.`, `_`, `-` and at most one `:`. It has no `/`, so it is never a path. helperd runs the installed Ollama binary
with `pull <name>` as `_boldsvc`, with the environment of the `ollama` row. The models go to the app's data
directory.

A pull can run for hours (the limit is 4 hours). It holds only the lock of the `ollama` app, so other changes
still run. Use `boldos job wait <job>`. A pull while Ollama is not installed is a usage error.

### Services and logs

- `boldos svc start|stop|restart <row>` of a package's session row acts on its LaunchAgent, never on bold-sup:
  stop is the stopped marker and a `bootout` (with the grace), so the next login does not start it; start removes
  the marker, then `bootstrap` and `kickstart`; restart is a stop then a start (not `kickstart -k`, which would not
  give the grace). Its verdict is the session row's verify line; a start or restart after `app stop` is
  judged as a row that is wanted up. An `app stop` during a restart wins: the row stays down, and the restart is exit 5.
  A restart while `app stop` still works is exit 5 too, and the stopped marker stays.
- `boldos svc start|stop|restart <row>` (tier 1) acts on one row through the supervisor. Verify waits up to
  30 s for the row's verdict: `running` for a start or a restart (`scheduled` too for a timer, whose run may be over
  already), `stopped` for a stop. There is no rollback. A red verdict is exit 2 with the row's reason, and the next step is `boldos logs <row>`.
- `boldos logs <row> [--limit N] [--since 10m]` (tier 0) prints the end of the row's log. helperd reads the
  current log file, then the newest archives until it has enough lines. The caps are 200 lines by default, 5000
  lines at most, 512 KiB read and 4096 bytes a line (`crates/bold-helperd/src/rowlog.rs`).

Log text is untrusted: a service writes it. The answer says so (`untrusted: true`). The CLI replaces control
characters, and the MCP server and the dashboard show the text as data. helperd reads the log as root from a
directory that the service user owns, so it never follows a link there and reads only a regular file that the
service user owns.

A stop of a row or an app is allowed during the soak of an update. It is recorded as the person's intent, and
the update's health check accepts that row as stopped (`docs/parts/update.md`).

### Verify

`boldos verify apps` prints the lines of each installed app:

- the component, `component.<id>`: the version the app receipt names is installed (its component receipt and its
  dir are there). It is read from the install, not from the catalogue's pin;
- the signature, `team_id.<id>`: the installed binary is signed by the Team ID of its own receipt;
- `<id>.upgrade` (info, never red): the catalogue pins another version than the installed one; the detail names
  `boldos app upgrade <id>` (helperd runs it with `apps.auto-upgrade tier1`; `apps.auto_upgrade` is that mode's
  info line). So a release that bumps a pin does not fail its own update health
  (`docs/parts/update.md`);
- `<id>.channel` (info, never red): a channel component's last check ("A channel");
- each row: its state from the supervisor equals the desired state;
- each row's profile, `sandbox.<row>`: green `profile`; red `missing`, `not_root`, `writable`, `not_a_file`,
  `malformed`, `wrong_paths`, `registry_unread`, `registry_stale`, `supervisor_unread`, `supervisor_stale`,
  `unverified`, `started_stale`, `profile_stale` or `unwrapped`; info `differs`,
  `off` (with the catalogue's reason), `vm_launcher`, `deferred` or `none` (installed before the row sandbox), never
  red. Once per `boldos verify`, `sandbox.denials` (info) counts the recent Sandbox denials of the wrapped rows
  (`docs/parts/sandbox.md`, "Verify");
- the session agent: its plist is there, and its health URL answers on loopback (or `needs_login`);
- a package's session row, `row.<id>`: `running` when `launchctl print gui/<owner uid>/<label>` says it runs; green
  `needs_login` when launchd has no `gui/<owner uid>` domain; red `not_running` when the owner is logged in and launchd
  does not run it, `stopped` after a `svc stop` (while the app is wanted up; an upgrade's own health check passes
  it), and `missing` without its plist;
- `<id>.session.autologin` (info, never red): `owner` when the login window's `autoLoginUser` is the owner and
  `/etc/kcpassword` is there, so the owner comes back logged in after a reboot and the session row starts. Else
  a warning (`none`, `other:<user>`, `no_kcpassword`) with the step: System Settings > Users & Groups >
  Automatically log in as the owner, with FileVault off. BoldOS does not set auto-login: it needs the owner's
  password;
- `<id>.session.owner` (info, never red): the session row runs the vendor's code as the owner; `authorized` with who,
  when and for which version and SHA-256, or `not_recorded` for an app installed before BoldOS recorded it;
- `<id>.session_data.<dir>`: the dir is a real dir, the owner's, mode 0700, and `ls -led` shows the `_boldsvc` entry
  with its rights and no delete (`owner`; red `wrong`, `no_acl`, `unsafe` or `missing`; `boldos app start` sets it
  again);
- for a package app, one line per host setting it asked for, `<id>.setting.<key>`: `want` is the asked value,
  `got` is `asked`. v1 does not read the setting back, so the line is never red;
- for a package app, one info line per privacy grant, `<id>.tcc.<service>`, with the System Settings step;
- for a package app, one line per install need: `<id>.backup_exclude.<dir>` (`tmutil isexcluded`: `excluded`),
  `<id>.secret.<name>` (the file is the service user's, 0600, one link, and its fingerprint equals the vault's:
  `match`; never the value), and `<id>.vm_net` (pf is on and `pfctl -a <anchor> -sr` shows the deny block and one
  pass per host port: `loaded`).

An installed app that is no longer in the catalogue is a red line. `boldos status` lists each installed app with
its desired state.

### Exposure

Each app listens on `127.0.0.1` only. `boldos expose tailnet|lan|off <app>` opens or closes a door for one app.
Exposure is in `docs/parts/web.md`.

## What you can do

Verbs by name only. `boldos schema verbs` prints each verb with its tier and arguments.

- Read: `boldos app`, `boldos app <id>`, `boldos logs <row>`, `boldos verify apps`.
- Change: `boldos app install <id>`, `boldos app upgrade <id>` (tier 2 when the new version asks for more),
  `boldos app start <id>`, `boldos app stop <id>`,
  `boldos model pull <name>`, `boldos svc start|stop|restart <row>`.
- With a person's approval: `boldos app remove <id> [--purge]`.

After each change:

1. `boldos job wait <job> --json` until the job ends.
2. `boldos verify apps --json`. A red line means that the change is not done.
3. If an install fails, read `data.failed` and the outcome. Do not retry in a loop.

Two other paths install an app. `sudo boldos setup` installs the apps in the answers file after setup commits
(`docs/parts/helperd.md`). `boldos needs set <need> ours` installs the catalogue app that answers a need
(`docs/parts/needs.md`).

## Files and state

`<state>` is `/Library/Application Support/BoldOS`.

| Path | What | Owner |
|---|---|---|
| `catalog/native/<id>/app.json`, `catalog/components.json` | the catalogue source, in the repo | the repo |
| `<release>/catalog/catalog.json`, `components.json` | the catalogue that helperd reads | root |
| `/Library/BoldOS/components/<name>/<version>/` | an installed component | `root:wheel` |
| `/var/boldos/staging/` | downloads, before the checks | `_boldsvc` |
| `<state>/data/apps/<id>/` | the app's data (`${data}`) | `_boldsvc` |
| `<state>/data/apps/<id>/secrets/<name>` | a package app's delivered secret (0600, dir 0700) | `_boldsvc` |
| `<state>/data/apps/<id>/<dir>` | a package's session data (0700, an inherited ACL entry for `_boldsvc`) | the owner |
| `<state>/apps/<id>.stopped` | the session agent's or session row's stopped marker | root, 0644 |
| `<state>/apps/<id>.upgrade.json` | an upgrade that waits for a person: the pin, the checked component, what it asks | root, 0644 |
| `<state>/apps/<id>.upgrade-open.json` | the journal of an upgrade, sandbox refresh or move that runs: its phase and every undo entry, replayed at start after a crash and tried again until every undo worked | root, 0600 |
| `<state>/apps/<id>.install-open.json` | the same for an install; its own name, because an older release would replay it over a later install | root, 0600 |
| `<state>/apps/<id>.bad-versions` | the versions an automatic upgrade failed to reach after their bytes arrived (`apps.auto-upgrade`), each with the BoldOS release it failed under: skipped until a new pin, a new release (tried once) or a person's upgrade | root, 0644 |
| `<state>/apps/<id>.channel.json` | the last channel check: state, times, the offer that `applookup::load` lays over the pin, and `auto` (`update.auto` and `apps.auto-upgrade` as in force, so the app can report if its Mac updates itself) | root, 0644 |
| `<state>/apps/<id>.channel/feed.json` | the last verified channel feed bytes | root, dir 0700 |
| `<state>/apps/<id>.feed-accepted.json` | the newest channel `generated_at` accepted | root, 0644 |
| `<state>/apps/<id>.backoff.json` | the versions whose automatic upgrade got no whole download (a channel offer), or lacked a secret or a need (any pin), and until when each waits (`versions`; the top fields repeat the newest one, for an older BoldOS) | root, 0644 |
| `<state>/receipts/spotlight-app-<id>-<dir>.json` | a package app's Spotlight exclusion | root |
| `<state>/pf/vm-net.conf` | the guest network anchor, as loaded | root, 0644 |
| `<state>/pf/enable-token` | BoldOS's pf enable token (`pfctl -E`), released when no app asks | root, 0600 |
| `<state>/registry/registry.d/app-<id>.json` | the app's rows | root |
| `<state>/sandbox/<row>.sb` | a native row's Seatbelt profile (`docs/parts/sandbox.md`) | root, 0644 |
| `<state>/receipts/app-<id>.json`, `component-<name>.json` | what BoldOS installed (below) | root |
| `<state>/receipts/user-_boldapp<n>.json` | a pool user: its name and uid, written before the account | root |
| `<state>/receipts/pool-_boldapp<n>.json` | a pool user's record: `creating`, `taken` (app, txn; `freeing` with the kept dir once a remove began; a `note` when the account is not its receipt's) or `free` (the sweep's counts) | root |
| `<state>/config/desired.json` | `started` or `stopped`, per app | root |
| `/Library/LaunchAgents/co.boldos.app.<id>.plist` | a session agent, or a package's session row | root |
| `/var/boldos/sup/logs/<row>/` | a row's log | `_boldsvc` |

An app receipt has `id`, `component`, `bundled`, `rows`, `data`, `session_agent`, `user` (`{name, uid}`, the app's
pool user; absent on an app installed before the pool), `txn` and `ts`. A package app's
receipt also has:

- `rows`: the manifest's row ids (the rows every later verb acts on);
- `package`: `{version, priority, payload}`, where `payload` is the payload dir inside the component dir;
- `vm_reserve`: the VM slots the app reserves (helperd builds `vm-reserve.json` from it);
- `settings`: `[{key, want, why, module}]`, `module` null when a person sets it;
- `tcc`: `[{service, row, why}]`;
- `backup_exclude`: `[{dir, path, spotlight}]`, `spotlight` saying what Spotlight did;
- `secrets`: `[{name, vault, fingerprint, why}]`, the fingerprint of the value delivered at install;
- `vm_net`: `{isolate, host_ports, anchor}`, or null;
- `session_row`: `{id, label, plist, stop_grace_s}`, or null (its id is not in `rows`);
- `session_data`: `[{dir, path, owner_uid, acl}]`.

After an upgrade an app receipt also has `upgraded_from: {version, txn}` (the version and install txn it came from)
and `upgraded_ts`; `ts` stays the first install's time.

A pkg's component receipt also has `payload` and `pkg_id`.

## Planned, not built

- An app's rows run as its own user, with its data dirs and its `session_data` ACL entry its own: the root
  supervisor tree starts each row and drops to the app's uid. See `docs/roadmap.md`, "Isolation".
- Containers: Colima as a supervisor row, and each compose app as a row after it. See `docs/roadmap.md`.
- The CasaOS catalogue: a pinned, filtered snapshot of the CasaOS app store. See `docs/roadmap.md`.
- `boldos logs --around <cursor>` is in the verb table and answers a usage error.

## Limits and not verified

- The catalogue is fixed in the release. An owner cannot add an app.
- `model.pull` serves Ollama only.
- The Ollama component is a Developer ID signed and notarized build. It ran from `/Library/BoldOS/components`, as its hidden
  user and in its profile, in a macOS 27.3 VM (2026-12-26), not on a real Mac. An app installed before the row sandbox keeps
  unwrapped rows until `boldos app upgrade <id>` (`docs/parts/sandbox.md`, "Limits and not verified").
- `preowned` is built only when the release build sets `BOLD_BUILD_PREOWNED=1`, on a machine with the macOS 27
  SDK. A package built without it ships no `preowned` binary, and an install of that app then fails.
- `preowned` cannot limit what one instance serves. The split into a speech port and a chat port is a
  convention for clients.
- The dependencies of `preowned` are pinned but fetched at build time. They are not vendored.
- A session agent runs only while the owner is logged in.
- The owner's session behind the login window, or behind another user at the screen (fast user switching), was tested in
  a macOS 26.6.2 VM (2026-12-25) with a small shell job in the plist of a session row: root stops it, starts it, and
  launchd starts it again after a crash. A domain with no login answers `launchctl print` with exit 112. Not verified:
  the same with a macOS VM as the session row (a VM cannot hold a macOS VM, so it needs a real Mac).
- Not verified: that the supervisor's log stamps are in UTC. `boldos logs --since` reads them as UTC.
- The `start`, `stop` and `svc` verbs have no rollback, by design.
- The pkg path is tested with a fake `pkgutil` that lays out the expanded tree, as `pkgutil --expand-full` does.
- A setting's verify line says `asked`: v1 does not read the setting back.
- A channel is tested with a fake `curl` and ad-hoc feed signatures (the requirement is a test one). Not verified:
  a check against the real vendor worker and a Developer ID Application signature on a real box, and the time of a
  channel upgrade there.
- The install needs are tested with fake `tmutil`, `bold-mdexclude` and `pfctl`. Not verified on a real Mac: the
  Time Machine and Spotlight exclusions of a data dir, and the pf anchor with a running guest. The anchor text does
  parse with a real `pfctl -n` (a test runs it).
- The Time Machine exclusion is set as root on a path below a dir `_boldsvc` owns. helperd checks that no part is a link
  first, but a link swapped in between the check and the call would get the exclusion. The harm is one excluded
  folder.
- A delivered secret is a plain-text copy of the vault value, for the app's own rows to read. helperd excludes the
  `secrets` dir from Time Machine, best effort.
- A timer row of a package is started and verified like a server row. How the supervisor reports a timer is not
  verified here.
- helperd confirms a session agent's state with `launchctl print`. When that call fails, the state is unknown,
  and helperd treats unknown as "not stopped".
- A package's session row and its data are tested with fake `launchctl`, `chmod` and `ls`. Not verified on a real
  Mac: the session row's LaunchAgent with a real VM, `bootout` giving `ExitTimeOut` before the kill, a `_boldsvc`
  row reading and writing through the ACL entry (the entry and its inheritance were checked by hand with the
  developer's own user in a temp dir, not with `_boldsvc`), `chmod +a` on `/dev/fd/0` as root, and the
  auto-login read on a Mac with auto-login set.
- A session row runs the vendor's code as the owner, not sandboxed in `_boldsvc`: the grant decides which package
  may ask for it, and a person decides at install ("The session row", "Its own permission"). After a reboot it runs only once the owner is logged in (auto-login needs FileVault off).
- The upgrade is tested with the fakes of the install (curl, pkgutil, codesign, the supervisor, launchctl, chmod,
  ls, tmutil, pfctl). Not verified on a real Mac: a real Mes 1.0-410 -> 1.0-410-session upgrade; `chmod +a` and
  `chmod -N` on `/dev/fd/0` for a regular file (the install uses it for a dir only); a `_boldsvc` row and the owner's
  session row both reading and writing the re-owned files through the entries; the time the walk takes on a real
  tart dir; the 90 s health wait and the 120 s soak against a real VM start; a real helperd kill (`kill -9`) in the
  middle of an upgrade and the replay at the next launchd start (the tests simulate the crash with a panic the
  upgrade passes on, and call the replay as the start does).
- The app user pool is tested with files in place of the directory (test mode: the users, their attributes, their
  GeneratedUIDs, and a refused dscl step) and a sweep of the test's own files: the walk, the delete pass, the modes,
  a hard link and a link refused, a dir of the uid it cannot read (fails) and one of another uid (skipped), a shared
  dir's modes, a retry through `take` with the recorded disposition (the test's uid stands in for the pool user's in
  the sweep, `test-sweep-uid`), a corrupt record, an orphan record, a creation that fails twice, a recorded
  GeneratedUID on a `creating` user, and an account that is not its receipt's. In a macOS 27.3 VM (2026-12-25, `docs/app-move-vm-test.md`)
  helperd made a user, read it back and moved Ollama to it; the sweep at the remove failed ("Free", the open fault). There a refused look at an entry in
  `/private/var/folders` was `EPERM`, below a user's own dir. Not verified: a sweep as root that comes to its end
  after an app ran as the user, with the `fchown` and the `ls -led` ACL read-back, and the time a whole walk takes on a full Mac. `chmod -N` on `/dev/fd/0` drops the ACL of a file and of
  a dir, and `ls -led /dev/fd/0` shows no ACL even when the file has one: both checked on the test Mac as a normal
  user, on the user's own files.
- The tests run as one uid, so the owner, `_boldsvc` and root are the same there: the uid rules of the walk (only
  the old owner's entries move) are checked by reading the code, not by a test that changes owners.
- A secret the new version no longer asks for is removed from `${data}/secrets`; the vault keeps it.
- In the workstation profile the rows and the staging directory belong to the owner, not `_boldsvc`. That
  profile is not shipped (`docs/parts/profiles.md`).

## Where the code is

- `crates/bold-proto/src/catalog.rs`: the catalogue checks and the placeholders.
- `crates/bold-helperd/src/apps.rs`: the app verbs, `model.pull`. What they share: `appfiles.rs` (the receipt, wanted or
  stopped, the held versions), `appdirs.rs` (the data dirs), `appagent.rs` (the session agent), `applookup.rs` and
  `appcatalog.rs` (the catalogue), `appundo.rs` (the undo list), `applines.rs` (the verify lines), `appjournal.rs` (the
  files of an open upgrade).
- `crates/bold-helperd/src/appupgrade.rs`: `app.upgrade`, the asks it compares, its tier rule (`rises`).
- `crates/bold-helperd/src/apprecover.rs`: the replay of an open journal, and the delete of a version nothing needs.
- `crates/bold-helperd/src/pkgsession.rs`: a package's session row and session data.
- `crates/bold-helperd/src/component.rs`: the component download and its checks.
- `crates/bold-helperd/src/pool.rs`: the app user pool (take, sweep, free).
- `crates/bold-helperd/src/sandbox.rs`, `crates/bold-proto/src/sandbox.rs`: the row profiles.
- `crates/bold-helper-core/src/tree.rs`: the three supervisor trees, their places and the supervisor client;
  `registry.rs`: the merge of the fragments; `crates/bold-helperd/src/regen.rs` writes the registry and reloads.
- `crates/bold-helperd/src/svc.rs`, `rowlog.rs`: the service verbs and `logs`.
- `crates/bold-helper-core/src/safe_read.rs`: the safe open for files that a service owns.
- `scripts/release/catalog-json.sh`, `scripts/release/build-preowned`: the release side.
- `docs/schemas/app.json`, `docs/schemas/component.json`: the schemas.
- Tests: `crates/bold-helperd/tests/apps.rs`, `component.rs`, `svc.rs`, `package.rs` (the upgrade tests at its end).
- The agent's guide: `share/skill/boldos/references/apps-and-models.md` (`boldos skill apps`).

History: `docs/history/contract-v1-full.md` ("Apps", "Services and logs"), `docs/history/architecture-v0.1.md`
(section 9).
