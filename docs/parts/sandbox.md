# The row sandbox

A native supervisor row of an app (an app that runs on macOS itself, such as a model server) starts through
`/usr/bin/sandbox-exec` with a Seatbelt profile made from the app's catalogue entry (the owner's decision in
`docs/decisions.md`). The uid is the wall; the profile is a fence inside it. The profile blocks what a uid cannot:
reads of files that the owner left world-readable, and connections to other local ports. A uid still holds when a
profile is wrong.

## How it works

### Which rows get a profile

helperd wraps every supervisor row of an installed app, from the catalogue or from a package's manifest, except:

- a row that the app's catalogue entry turns off (`sandbox.off`, below), with its reason;
- the run of a VM launcher row that the catalogue names (`sandbox.vm_launcher`, below), because the VM framework does
  not run in a profile. The launcher and the tool it starts are host processes, with only the uid as their wall, so
  the catalogue pins the tool and every argument. A row that only looks like one is wrapped. A command probe on a
  launcher row is refused at install;
- the session agent and a package's session row: they are the owner's LaunchAgents, not supervisor rows;
- every row in the workstation profile (not shipped): its rows run as the owner, from the owner's home;
- every new row, while the reader gate is closed (below, "The reader gate"). A row that has a profile keeps it.

BoldOS's own rows (the core fragments and the root tree) are not app rows and have no profile.

### What a profile allows

The profile starts from `(allow default)` and denies, then opens again what the row needs. The last rule that
matches decides, so each allow comes after its deny. The template is `TEMPLATE` in `crates/bold-proto/src/sandbox.rs`
(version 2, the first line of each profile: `;; boldos-sandbox 2`).

- **Reads.** Denied: `/Users` (every owner's home), BoldOS's state root (`STATE`: receipts, vault, logs, other apps'
  data), the supervisor's root (`SUP_ROOT`: its state, sockets and the row logs; for an app whose rows run in the
  apps tree, that tree's root `/var/boldos-apps`, and the main tree's `/var/boldos` stays closed to its pool user by
  mode) and the root tree's data
  (`ROOT_DATA`). Open again: the app's own data dir (`DATA`) and the supervisor's root dir itself (the working dir of
  a row that names none; its contents stay closed). The rest of the Mac reads as the uid allows: the system, the
  component dirs, `/Library/BoldOS`.
- **Writes.** Denied everywhere, then open again: `DATA`, the VM slot dir (`SLOTS`, for `boldos vm run` and `boldos
  slot run`), `/dev/null`, `/dev/zero`, `/dev/tty`, `/dev/dtracehelper` and `/dev/fd`. `/private/tmp`,
  `/private/var/tmp` and `/private/var/folders` are not open. Every app row runs as the same uid, so the uid's own
  temp dir in `/private/var/folders` would be shared by every row of every app.
- **The row's temp and cache dirs.** helperd gives each wrapped row `TMPDIR=<DATA>/.boldos/tmp/<row>` and
  `XDG_CACHE_HOME=<DATA>/.boldos/cache/<row>`, made as the service user at install and upgrade, unless the row's own
  `env` sets them. A program that writes to `DARWIN_USER_TEMP_DIR` or `DARWIN_USER_CACHE_DIR` and ignores
  `TMPDIR` fails in the profile.
- **The idle clock.** An on-demand row (one with `onDemand`) may read its idle clock (`LAST_USED`) and change its
  data and times only (`file-write-data`, `file-write-times`): it cannot remove the file, rename onto it or put a
  link in its place. `utimes` works in the profile; `/usr/bin/touch` does not (below, "Measured"), so a row that
  marks itself used (`BOLD_SUP_LAST_USED`) must call `utimes` or write to the file. Other rows have no clock rule. At `ensure`, `start` or `restart` of an on-demand row (only then) the supervisor sets the file's mtime to now, or makes the
  file: it opens it with no truncation, `O_NOFOLLOW` and `O_NONBLOCK`, and changes it only when the open descriptor
  is a regular file with one link. A link (symbolic or hard) or a FIFO in its place is left alone.
- **Signals and process info.** A row may signal itself and its own children, and read process info of itself and
  its own children. It may not signal or inspect the supervisor, another row or another process of the uid. A
  grandchild is not a child: a row cannot signal its children's children.
- **Unix sockets.** A connect to a socket under `STATE`, `SUP_ROOT` or `ROOT_DATA` is denied (the supervisor's
  control socket). Sockets in `DATA` are open. helperd's socket dir (`/var/run/boldos`) is not
  closed: the `boldos` command needs it, and helperd checks the peer itself.
- **Local connects.** A TCP or UDP connect to any address of this Mac (`localhost`, which is every local address,
  the LAN address too) is denied, except to the app's own ports and the ports of the apps its `sandbox.connect`
  names. Connects to other hosts are not limited: Seatbelt can name only `*` or `localhost` as a host.
- **Listening.** A TCP bind is denied except on the app's own ports, on any local address (the catalogue's
  loopback rule and `expose lan` decide which address). UDP binds stay open (QUIC, iroh), and so do unix sockets
  in `DATA`.

Every path is a `-D` parameter (`(param "DATA")`), never pasted into the text, and a real path: Seatbelt matches the
resolved path, and `/var`, `/tmp` and `/etc` are links into `/private`. The text of a profile depends only on the
app's ports, its `sandbox` key and whether the row is on-demand, so verify can compare a file with what this release
writes.

### The probes

A row's ready command (`ready.cmd`) and health command (`health.cmd`) run in the row's own profile, with the same
parameters: helperd wraps them as it wraps the run. A declarative probe (`ready.port`, `health.http`) is the
supervisor's own check and is not wrapped. So a probe command cannot do what its row cannot, and a package probe that
needs the row's files still reads them.

- The supervisor gives a command probe the row's `TMPDIR` and `XDG_CACHE_HOME` (`PROBE_ENV` in
  `boldos/src/registry.rs`), so a probe in the profile writes its temp files where the row may.
- Every word of a probe command must be a string; one that is not is refused, never dropped.
- The program in the profile, of a probe as of a run, must be an absolute path under the roots of a `run[0]`, and
  may not start with `-` (`sandbox-exec` would read it as an option).
- When a row's run is wrapped, every command probe of the row must be wrapped too: the regen and verify refuse a
  wrapped row with an unwrapped command probe.
- A VM launcher row's run has no profile, so the row may have no command probe (only a port or http probe).

### The catalogue key

`sandbox` in `catalog/native/<id>/app.json` (`boldos schema app`). Only the signed catalogue can loosen a profile:
the vendor manifest of a package and the app at runtime cannot.

- `connect`: other catalogue apps whose ports the rows may reach on this Mac (a client of a local model server).
  Each must be an app of the same catalogue.
- `any_local_port`: one line, the reason. The rows may listen on and connect to every port of this Mac. Ollama has
  it: it loads each model in a `llama-server` process on a free loopback port and talks to it over HTTP.
- `gpu`: one line, the reason. The rows may write their own user's Metal shader cache
  (`<DARWIN_USER_CACHE_DIR>/com.apple.metal`), and nothing beside it. No environment variable moves that dir. Ollama has
  it. Two apps that run as the same uid share that cache.
- `off`: row id to reason, one line each. The row starts with no profile. A catalogue app's `off` rows must be its
  own rows. A package app's rows come from its manifest, so its `off` rows are not checked at parse: an entry the
  manifest does not have turns nothing off. Mes turns off every supervisor row: the hub runs its media tools in
  `sandbox-exec` profiles of its own, and macOS cannot apply a second profile inside a first; its other rows have
  not been run in a profile on a test Mac, and their reason says so.
- `vm_launcher`: row id to the exact command the launcher runs after `--`: the payload tool, a path in the package
  payload (`"bin/hub"`), or a list of the tool and its arguments (`["bin/hub", "--cell"]`). Each argument is literal:
  one line of 1 to 200 bytes, no placeholder. The row's run starts with no profile only when the app has a package
  grant with `vm_slots` of 1 or more and the run is exactly `${bin}/boldos` (BoldOS's own
  `/Library/BoldOS/bin/boldos`, not one from the payload), `vm run`, options, `--`, `<payload>/<tool>` and the
  catalogue's arguments, word for word. The options may be `--app <the app's own id>`, `--timeout` and `--mem-mb`;
  `--link` (a host socket path) is not one. Any other run of that row is wrapped, and verify says why. The tool's
  arguments decide what it does on the host (a dir shared with the guest, a command run on the host), so a manifest
  can add none.

An unknown key, a repeated key (also a repeated top-level `sandbox` in the app), a repeated row, an empty or
multi-line reason, a reason longer than 200 bytes, an app that names itself, and a row both in `off` and in
`vm_launcher` are refused.

### Install, upgrade, refresh and remove

- **Install** (step 3, before the fragment): helperd writes each wrapped row's profile, `<state>/sandbox/<row>.sb`,
  root's and 0644, in the root-owned 0755 dir `<state>/sandbox` (an install refuses a dir that another uid owns or
  can write). The row's run in the fragment becomes
  `/usr/bin/sandbox-exec -f <profile> -D DATA=<path> -D STATE=<path> -D SUP_ROOT=<path> -D ROOT_DATA=<path>
  -D SLOTS=<path> -D LAST_USED=<path> <the row's own run>`, and so do its probe commands. A failed install removes
  the profiles it wrote. The receipt's `sandbox` field records the template version, the profiles, the unwrapped
  rows with their reasons and why no row was wrapped (`deferred`).
- **Upgrade** (step 3e): the same, for the new rows. A profile of an old row that the new fragment does not wrap is
  removed. A LAN exposure's receipt gets the new loopback fragment, its rows and its port, so `expose off` puts back
  the new rows and restarts the rows that exist. A rollback restores the profiles first, then the fragment and the
  receipts, then builds the registry again and reloads the supervisor; a refused reload is a problem of the rollback,
  not lost. The old rows start again only when every file came back and the rebuild and its reload worked. Else they
  are not started (the supervisor may still hold the failed configuration), and the answer is `partial`.
- **Refresh.** `boldos app upgrade <id>` with no new version still compares the installed fragment with what this
  release writes (the template version, the wrap of each row, the probe wraps, the profile text). When they differ it
  rewrites the profiles and the fragment, keeps a LAN exposure's address, reloads the supervisor, restarts the app's
  rows that run now and waits until verify is green and each of them is a new process (another pid, or another start
  time; for a timer, a run that is over already is enough). A stop that is refused fails the refresh: the old process keeps its old profile. A row that does not run now
  (stopped, an idle on-demand row, a timer between runs) is not woken; its next start is in the new profile. If a
  row does not come up, it puts back the old profiles, fragment and receipts and starts the rows that ran (as an
  upgrade's rollback does). A LAN receipt's loopback copy is planned with no write of its own: every profile it
  names must be one the refresh writes. A state the refresh cannot read (no fragment, a row of the app missing from
  it, a malformed wrapper, a reader gate that cannot be read) is an error, never `up_to_date`. This is how an app
  installed before this template, or a bundled app with no new version, gets its profile.
- **Remove**: before the fragment is deleted, helperd collects the app's profiles from the fragment, the receipt and
  the row ids. After the supervisor has reloaded, it removes them. A failed reload keeps them for the retry.
- **`expose lan` and `expose off`** rewrap the loopback fragment they keep or put back, so a receipt kept from before
  the row sandbox does not bring back an unwrapped row. The profile writes, the fragment and the app receipt are one
  transaction: a failure puts each file back, rebuilds the registry and restarts the rows. The app receipt's
  `sandbox` records what the rewrap planned. `expose off` of a LAN exposure refuses when the catalogue does not load
  or has no entry for the app (there is no policy to plan the copy with): the LAN bind and the receipt stay. The rows
  it restarts are the copy's own.
- **The registry merge** accepts a run or probe that starts with `sandbox-exec` only in the exact shape above, holds
  the program after the wrapper to the same roots as any `run[0]`, and, for an app fragment, checks that the profile
  path and every parameter are the ones helperd derives for that app and row, and that a wrapped run's command
  probes are wrapped too. Another fragment may not wrap. The parameters are derived from this release's paths: a
  release that changes a derived path (the state dir, the supervisor's root, a parameter of the template) must write
  every fragment again in its own first regen (unwrap each row and wrap it again, as `app upgrade` does), or the
  regen refuses every app.
- **`model pull`** runs `ollama pull` in the row's profile, after the same check of the profile path and parameters.
- The supervisor's `taskpolicy` wrap (`docs/parts/guard.md`) comes before `sandbox-exec`, and `sandbox-exec`
  execs the row's program: the pid, the process-control mark and the TCC disclaim stay the row's.

helperd never rewrites a fragment or a profile on its own (at its start or after an update), because a changed
profile takes effect at the row's next start. An install, an upgrade and a refresh have a health check and a
rollback; a quiet rewrite would have neither.

### The reader gate

A helper from before the row sandbox refuses a fragment whose `run[0]` is `sandbox-exec`. After a rollback to that
release, no registry could be built again (no app install, upgrade, remove or LAN change) and `model pull` would
refuse. So:

- a release whose helper reads a sandboxed run ships `share/features/sandboxed-runs`;
- helperd wraps rows only when the release a rollback goes back to (`previous`) has that file, or when there is no
  `previous` (a fresh install). Otherwise the install or upgrade wraps nothing new and records why (`deferred`);
- the gate has three answers: open, closed (the rollback release has no mark) and unknown (the `previous` link or
  the mark cannot be read). Unknown refuses the install, upgrade, refresh or LAN change. Closed never strips a
  profile: a refresh changes nothing, and `expose lan` and `expose off` keep the copy as it is (a wrapper in it must
  still be the row's own);
- a switch (update or rollback) to a release without that file is refused (check `sandbox`) while any app fragment
  holds a sandboxed run. A fragment that cannot be listed, read or parsed, or a mark that cannot be read, refuses the
  switch too.

On a Mac that updates to the first release with the row sandbox, `previous` is the release before it, so rows start
with no profile until the next BoldOS update. Then `boldos app upgrade <id>` wraps them.

### Verify

`boldos verify apps` prints a `sandbox.<row>` line for each row of an installed app:

- `profile` (green): the row starts through `sandbox-exec`, its profile is a plain file that root owns and only root
  can write, its path and parameters are the ones for this app and row, every command probe is wrapped the same way,
  the merged registry and the supervisor's own copy of it (`<sup state>/sup/registry.json`, read as root reads every
  file of `_boldsvc`: no link followed, no FIFO waited on, one link, `_boldsvc`'s, at most 4 MiB) have the same run,
  a running process started from that run and that profile text (the supervisor's `runDigest` and `profileDigest`,
  below), and the profile text is what this release writes. A row with no process (stopped, an idle on-demand row, a
  timer between runs) needs no start record;
- red: a wrapped row whose profile is `missing` (the row cannot start), `not_root`, `writable` or `not_a_file`; a
  run that starts with `sandbox-exec` in another shape, or a command that is not a list of strings (`malformed`); a
  run or probe with other paths, an unwrapped probe or a program outside the roots (`wrong_paths`); a merged registry
  that is missing (`registry_unread`) or has another run (`registry_stale`); a supervisor registry that is missing or
  unsafe to read (`supervisor_unread`) or that did not take the last reload (`supervisor_stale`); a supervisor that
  did not answer, or that does not list the row, or a running process with no start record of its own
  (`unverified`); a running process that started from another run (`started_stale`) or another profile text
  (`profile_stale`; `boldos svc restart <row>` for both); a row with no profile that this template should wrap
  (`unwrapped`); a VM launcher row whose run is not the one the catalogue names, or that has a command probe
  (`unwrapped`); a row of the app missing from its fragment (`missing`); an app with no fragment;
- `differs` (info): another template version, other ports after a catalogue change, or a row the catalogue now turns
  off. `boldos app upgrade <id>` rewrites it;
- `off` (info): the catalogue starts the row with no profile, and its reason;
- `vm_launcher` (info): the row is the catalogue's VM launcher, and the payload tool it runs;
- `deferred` (info): the reader gate is closed or cannot be read, and why. When the install recorded a closed gate
  and the gate is open now, the line says `gate open: boldos app upgrade <id>`;
- `none` (info): the app's receipt has no profile record of this template (installed before the row sandbox), so
  this release's update health does not go red. `boldos app upgrade <id>` installs its profile.

`bold run` writes `svc/<row>.started` (`<pid> <start time in us> <run digest> <profile digest or ->`) at each start,
before the exec (the pid and its start time stay across it). The run digest is the first 12 bytes of the SHA-256 of
the run's words, each followed by a NUL byte, in hex; the profile digest is the first 12 bytes of the SHA-256 of the
profile file's bytes, as read at the start. `bold-sup status` gives them as `runDigest` and `profileDigest` for a
running row, only when the record's pid and start time are those of the running process. The supervisor reads the
record with no link followed, no FIFO waited on, one link, its own uid and at most 4 KiB. A failed write leaves no
record, and verify is then `unverified`, never green. A release that changes the record's form must still read this
one, or every running wrapped row is `unverified` after the update.

`sandbox.denials` (info, never red), once per `boldos verify` when some row is wrapped: helperd runs `log show
--last 10m --style compact` with a Sandbox predicate (at most 8 s), as root, and counts the denials whose process
name is a wrapped row's program name, with the first three. It is best effort: it matches by process name, the
unified log keeps few Sandbox lines (below, "Measured"), and a read that hit its time or size limit says so. So
`none` does not prove that nothing was denied. The update's health does not read it.

## Files and state

- `<state>/sandbox/<row>.sb`: one row's profile. Root's, 0644. Written only at an install, an upgrade or a refresh.
- `registry.d/app-<id>.json`: the wrapped run and probes of each row.
- `receipts/app-<id>.json`, field `sandbox`: `template`, `profiles`, `unwrapped` (row to reason), `deferred`.
- `<DATA>/.boldos/tmp/<row>`, `<DATA>/.boldos/cache/<row>`: the row's `TMPDIR` and `XDG_CACHE_HOME`, the service
  user's.
- `<sup state>/sup/svc/<row>.started`: the pid, start time, run digest and profile digest of the row's last start.
- `<release>/share/features/sandboxed-runs`: the reader mark.

## Limits and not verified

- Nothing here ran as `_boldsvc`, as an app's pool user, or under the supervisor on a real install. helperd as
  root, the root-owned profile dir and the real install path are not tested. The tests run helperd in test mode and
  apply the template as a normal user.
- Every app row runs as `_boldsvc` today. The profile keeps one app's rows out of another app's data dir, but the
  uid does not: a process of that uid with no profile (an unwrapped row, a VM launcher and the tool it starts) can
  read and write every app's data. The VM slot dir is writable by every wrapped row.
- The start record (`.started`) is in the supervisor's state, which the uid can write. A row in its profile cannot
  write it; a process of the uid with no profile can, so the record is no proof against such a process. It binds
  what `bold run` started to the pid and its start time, nothing more.
- Ollama ran in the template 2 profile as a normal user (the Homebrew build, below), and the pinned component as its pool
  user in a VM. `preowned` did not run in a profile: it may write under its `HOME`, which is `_boldsvc`'s home
  (`/var/boldos`, the supervisor's root), and that is denied.
- Mes runs with no profile (`sandbox.off`). Turning a Mes row on needs a run on a test Mac first.
- A setuid program (`/bin/ps`) cannot start in any `sandbox-exec` profile (exit 71). A row that runs one fails.
- A hard link made outside the sandbox, in an allowed dir, to a file the profile denies, is readable through the
  allowed name. A row cannot make one to a file it cannot read, and the uid still decides who may read the file.
- `/Volumes` and other mounted volumes are not closed for reads. Only `/Users`, BoldOS's trees and the supervisor's
  are.
- A connect to the local DNS proxy or to any other service on a local port is denied unless the catalogue names
  it. A row that needs one needs `connect` or `any_local_port`.
- Outbound connects to other hosts are not limited. Seatbelt can name no host but `*` and `localhost`.
- UDP binds are not limited.
- A row cannot signal its grandchildren. A program that kills a worker its worker started fails in the profile.
- The reader gate delays the profile by one BoldOS release on a Mac that updates. A fresh install wraps at once.

## Where the code is

- `crates/bold-proto/src/sandbox.rs`: the template, `render`, `wrap`, `split`, `program`, `run_digest`, the
  catalogue key's parser.
- `crates/bold-helper-core/src/rowsandbox.rs`: the paths and parameters, the fragment check at regen, the reader
  gate.
- `crates/bold-helperd/src/sandbox.rs`: the plan and the profile writes, the VM launcher check, the refresh, the
  verify lines, the denial read.
- `crates/bold-helperd/src/apps.rs`, `appupgrade.rs`, `expose.rs`, `switch.rs`: the install, upgrade, remove, LAN
  and switch steps that call it.
- `boldos/src/state.rs`, `run.rs`, `daemon.rs`: the start record, `runDigest`, `profileDigest` and the idle clock
  write; `registry.rs` and `probe.rs`: a command probe's env.
- `crates/bold-proto/tests/sandbox_exec.rs`: the CI test on this Mac's `sandbox-exec`.

## Measured

The profile relies on the Seatbelt rules below. Each was measured on a development Mac (macOS 27.0, Apple silicon) as
a normal user, with harmless commands on scratch files and scratch ports. `sandbox-exec` needs no root. `P` is
`(version 1)(allow default)`, `D` a scratch dir, and every command is `sandbox-exec -p '<profile>' <command>`.

### Files

| Profile (after `P`) | Command | Result |
|---|---|---|
| `(deny file-read* (subpath "D/a"))(allow file-read* (subpath "D/a/sub"))` | `cat D/a/sub/f` | read |
| the same | `cat D/a/f` | `Operation not permitted` |
| `(allow file-read* (subpath "D/a/sub"))(deny file-read* (subpath "D/a"))` | `cat D/a/sub/f` | `Operation not permitted` |
| `(deny file-read* (subpath "D/a"))` | `cat D/ab/f` | read |
| the same | `ls D/a` | `Operation not permitted` |
| `(deny file-read* (literal "D/a"))` | `ls D/a`; `cat D/a/f` | denied; read |
| `(deny file-read* (subpath "D/a"))(allow file-read* (literal "D/a"))` | `ls D/a`; `cat D/a/f` | listed; denied |
| `(deny file-read* (subpath "/tmp/<D>/a"))` (the link name) | `cat /tmp/<D>/a/f`; `cat /private/tmp/<D>/a/f` | read; read |
| `(deny file-read* (subpath "/private/tmp/<D>/a"))` (the real path) | `cat /tmp/<D>/a/f` | `Operation not permitted` |
| `(deny file-read* (subpath (param "X")))` with `-D X=/tmp/<D>/a` | `cat /private/tmp/<D>/a/f` | read |
| `(deny file-read* (subpath "D/a"))`, with `D/w/link` a symlink to `D/a/f` | `cat D/w/link` | `Operation not permitted` |
| the same, with `D/w/hard` a hard link to `D/a/f` made before | `cat D/w/hard` | read |
| the same | `ln D/a/f D/w/hard2` (inside) | `Operation not permitted` |
| the same | `ln -s D/a/f D/w/link2`, then `cat D/w/link2` | made; `Operation not permitted` |
| `(deny file-read* (subpath (param "X")))` with `-D "X=D/sp ace"` and `-D "X=D/q'uote"` | `cat` a file in it | `Operation not permitted` |
| `(deny file-read* (subpath (param "NOPE")))`, no `-D NOPE` | `true` | exit 65: `invalid data type of path filter; expected pattern, got boolean`; nothing runs |
| `(deny file-read* (subpath "rel/x"))` | `true` | runs: a relative path is accepted and matches nothing |
| `(deny file-write* (subpath "/"))(allow file-write* (subpath "D/w"))` | write `D/w/x` | written |
| the same | write, `rm`, `mv` out of `D/w`, `touch`, `chmod`, `mkdir` outside `D/w` | each `Operation not permitted` |
| the same | `echo x > /dev/null` | `Operation not permitted`, until `(allow file-write* (literal "/dev/null"))` |
| the same with `(subpath "/dev/fd")` allowed | `echo x > /dev/stdout`; `> /dev/stderr` | written |
| the same with `(subpath "/private/var/folders")` allowed | `mktemp` in `getconf DARWIN_USER_TEMP_DIR`; a file in `DARWIN_USER_CACHE_DIR`; `mktemp /private/tmp/x.XXXXXX` | made; made; `Operation not permitted` |
| `(deny file-read* (subpath "D/a"))`, the working dir `D/a` | `pwd -P`; perl `getcwd` | both `Operation not permitted` |
| the same and `(allow file-read* (literal "D/a"))` | `pwd -P`; `getcwd`; `ls .` | each works |
| a profile file in a dir that the profile denies, with `-f` | `true` | runs: `sandbox-exec` reads the file before it applies it |
| `(deny file-write* (subpath "/"))(allow file-write* (literal "D/w/F"))` | `rm D/w/F`; `ln -sf D/a/f D/w/F` | removed; replaced by a link |
| `(deny file-write* (subpath "/"))(allow file-write-data file-write-times (literal "D/w/F"))` | write and truncate `F`; perl `utime` on `F` with explicit times, and with `undef` (now) | written; time set; time set |
| the same | `rm F`; `ln -sf D/a/f F`; `mv D/w/x F`; `touch F`; `touch -m F` | each `Operation not permitted` |

The facts the profile uses:

- **The last rule that matches decides.** So each deny comes before the allows that open a part of it.
- **`subpath` is by path component** (`D/a` does not cover `D/ab`) and covers the dir itself. `literal` is one path.
- **Rules match the real path.** A rule that names `/tmp/...` or `/var/...` matches nothing; a rule that names
  `/private/tmp/...` also covers access through `/tmp/...`. Every path in a profile is a real path.
- **A symlink is checked at its target**, so a link in an allowed dir does not open a denied file.
- **A hard link is checked at the name used.** A hard link made outside the sandbox to a denied file is readable
  through an allowed name. A sandboxed process cannot make one to a file it cannot read.
- **`-D` values are exact**, spaces and quotes included. A missing parameter fails closed: nothing runs.
- **`file-write*` on a literal path includes unlink and link.** A row with it could put a link in place of the
  file. `file-write-data` and `file-write-times` allow only the file's bytes and times. `utimes` works there, with
  explicit times or none; `/usr/bin/touch` is denied (which call it is refused was not measured). No row needs
  `touch`: the supervisor sets the idle clock itself, out of the profile.

### Network

`CONN` and `BIND` are small perl connect and bind calls (`IO::Socket::IP` and `Socket`); `P1` has a listener.

| Profile (after `P`) | Command | Result |
|---|---|---|
| `(deny network-outbound (remote ip "localhost:*"))(allow network-outbound (remote ip "localhost:P1"))` | `CONN 127.0.0.1 P1`; `CONN ::1 P1` | connected; connected |
| the same | `CONN 127.0.0.1 P2`; `CONN localhost P2`; a UDP send to `127.0.0.1:P2` | each `Operation not permitted` |
| the same | `CONN <the Mac's own LAN address> P3` (a listener on `*:P3`) | `Operation not permitted` |
| the same | `CONN <the LAN's gateway> 80` | connected |
| the same, `remote ip` or `remote tcp`, for ports 8027, 8028, 8480, 8495, 11434, 20000, 47814, 47824, 60123 | connect the port with no listener; the next port | `Connection refused` (allowed); `Operation not permitted` |
| `(deny network-outbound (remote ip "127.0.0.1:P"))` or `"example.com:443"` | `true` | exit 65: `host must be * or localhost in network address` |
| `(deny network-outbound (remote ip "localhost:1-2"))`, or `(allow network-bind (local ip "localhost:0"))` | `true` | exit 65: `invalid port in network address` |
| `(deny network-bind (local ip "*:*"))(allow network-bind (local ip "*:P"))` or `(local tcp "*:P")` | `BIND 127.0.0.1 P` | differs by port: 11434 denied with both; 47814 bound with `tcp`, denied with `ip`; 8495 bound with `ip`, denied with `tcp` |
| `(deny network-bind)(allow network-bind (local tcp "*:P"))`, 16 ports from 1026 to 65001 (10 of them also on `0.0.0.0` and `[::1]`) | `BIND` on `127.0.0.1:P`, `0.0.0.0:P`, `[::1]:P`; another port; port 0 | bound, bound, bound; denied; denied |
| the same and `(allow network-bind (local udp "*:*"))` | a UDP bind on port 0 and on another port; a TCP bind on another port | bound; bound; denied |
| `(deny network-bind)` | an outbound connect; a UDP send | both work: neither is a bind check |
| `(deny network-bind)(allow network-bind (local tcp "localhost:*"))` | `BIND` on `0.0.0.0`, `[::]` and the Mac's LAN address | each bound |
| `(deny network-outbound (literal "<sock>"))`, or `(remote unix-socket (path-literal "<sock>"))`, or `(subpath "<dir>")` | connect the unix socket `<sock>` | `Operation not permitted` |
| `(deny file-read* (subpath "<dir>"))` | connect the unix socket in `<dir>` | connected |
| `(deny network-bind)(allow network-bind (subpath "D/w"))` | a unix socket bound in `D/w`; in `D/a` | bound; `Operation not permitted` |

The facts the profile uses:

- **`localhost` in a network filter is every address of this Mac**, not only loopback: an outbound deny of
  `localhost:*` also denies the Mac's own LAN address, and a bind allow of `localhost:*` allows `0.0.0.0`. A host on
  the LAN is not `localhost`.
- **A filter names only `*` or `localhost` as the host, and one port or `*`.** No other host, no range, no port 0. So a
  profile cannot limit the outbound hosts (only "this Mac" or "anywhere"), and it cannot allow "a free port" alone.
- **A filtered bind deny is not reliable.** A filtered `(deny network-bind (local ip "*:*"))` followed by a port allow
  gave different answers for different port numbers. The unfiltered `(deny network-bind)` followed by
  `(allow network-bind (local tcp "*:<port>"))` allowed the port, and only it, on every port tried. The profile uses
  that form, and CI tests it with the app ports of the catalogue.
- **A unix socket is a path** for `network-outbound` and `network-bind`. A `file-read*` deny does not stop a connect.

### Signals and process info

`OTHER` is a process of the same user started outside the profile.

| Profile (after `P`) | Command | Result |
|---|---|---|
| `(deny signal)(allow signal (target self))` | `kill -0 OTHER`; `kill -TERM` its own child | `Operation not permitted`; `Operation not permitted` |
| the same and `(allow signal (target children))` | signal its own child; its child's child | sent; `Operation not permitted` |
| the same and `(allow signal (target pgrp))` | signal `OTHER` in the same process group | sent |
| `(deny signal (target others))` | `kill -0 OTHER` | sent: the filter blocks nothing |
| `(deny process-info* (target others))` | `lsof -p OTHER` | read: the filter blocks nothing |
| `(deny process-info*)(allow process-info* (target self))(allow process-info* (target children))` | `lsof -p OTHER`; `pgrep` | `can't get PID byte count: Operation not permitted`; works |
| any profile | `/bin/ps` (setuid) | exit 71: a setuid program does not start |

The facts the profile uses:

- **`(target children)` is direct children only**, and `(target pgrp)` would let a row signal a process of another
  row that shares its group. The profile allows self and children.
- **A target filter on a deny matched nothing here.** The profile denies all, then allows self and children.

### Nesting and logging

| What | Result |
|---|---|
| `sandbox-exec -p P sandbox-exec -p P true` | runs |
| `sandbox-exec -p P sandbox-exec -p 'P(deny file-read* ...)' cat ...` | exit 71: `sandbox_apply: Operation not permitted` |
| `sandbox-exec -p 'P(deny file-read* ...)' sandbox-exec -p P cat ...`, or an outer write deny | exit 71, the same |
| a denial, then `log show --last 1m --predicate 'sender == "Sandbox"'` | no line for it (a file read, a file write, a bind; also with `(debug deny)`, `(with message "...")`, `(with telemetry)`) |
| `log stream --predicate 'sender == "Sandbox"'` while a denial happens | `Sandbox: <process>(<pid>) deny(1) file-read-data /private/etc/hosts`; afterwards `log show` does not have it |
| `(deny file-read* ... (with report))` | exit 65: `report modifier does not apply to deny action` |
| `log show --last 1m` or `--last 10m` with a Sandbox predicate | 1 to 4 s |
| `sandbox-exec -n no-write touch ...` (a built-in named profile) | killed with SIGKILL (exit 137) |
| a `(deny default)` profile with a few allows, running `cat` | crashed (SIGABRT, with a crash report) |

The facts the profile uses:

- **A process in a profile cannot apply a second one.** A binary that sandboxes itself (it calls `sandbox_init` or
  runs `sandbox-exec`) fails under a BoldOS profile. Its catalogue entry turns the profile off for its row.
- **The unified log keeps no `sandbox-exec` denial here.** A live `log stream` shows each one; `log show` later has
  none. The other Sandbox lines that `log show` printed were from the seconds the `log` command itself ran.
- **A default-deny profile breaks ordinary binaries.** The profile starts from `(allow default)`.

### A real model server

The Homebrew `ollama` 0.31.1 binary ran under the template's profile as the developer's user, with a scratch `HOME`,
models dir and port:

- With only its own port open: `ollama serve` listened and answered `/api/version`; `/api/pull` of a small embedding
  model worked (outbound https). Loading the model failed: Ollama starts `llama-server --port <a free port> --host
  127.0.0.1` for each model, and its log said `couldn't bind HTTP server socket, hostname: 127.0.0.1, port: 65125`.
- With every local port open (`any_local_port`): the same load answered `/api/embed`.
- With template 2 (signals, process info, no `/private/var/folders`), `any_local_port`, `TMPDIR` and
  `XDG_CACHE_HOME` in its data dir: `ollama serve` listened, `/api/embed` of a small embedding model answered (on
  the GPU), `/api/ps` listed it, an unload (`keep_alive: 0`) ended its runner, and its log had no `not permitted`.

The pinned Ollama 0.40.21, as an app's pool user in a clean macOS 27.3 VM (2026-12-26), from the start to the first answer:

| Profile | First start | Next start | Ollama runs on |
|---|---|---|---|
| without `gpu` | 30.1 s | 30.1 s | the CPU |
| with `gpu` | 21.1 s | 0.3 s | the GPU |
| no profile | 15.5 s | not run | the GPU |

Without `gpu` the profile denied `file-write-create` on `com.apple.metal`, so each start compiled the shaders again and
Ollama's own GPU search ended after 30 s.

The same binary on a real Mac (M5 Pro, macOS 27.3, busy with tests, as the developer's user, with only the write, signal and
process rules of the profile): 13.0 s and then 12.3 s without the cache, 5.7 s and then 0.2 s with it, on the GPU each time.
So a fast Mac lost only time. Not measured: an M1 or M2, which may pass the 30 s.

Not measured: anything as `_boldsvc` or root; Mes or `preowned` under the profile; a probe command in a row's profile under the supervisor; `model pull`
after the reader gate; a VM launcher row with a pinned tool under the real supervisor; the start record and the
refresh's new-process check under the real supervisor.
