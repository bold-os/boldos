# Logging and the flight recorder

BoldOS keeps a record of what it did, so that an outage can be explained after the fact. Each daemon writes its own
files. No log daemon exists, and no socket or database sits between a writer and its file. A reader merges the files
when someone asks. The goal of the design is one command, `boldos timeline`, that tells what happened and in what
order. Today the record covers BoldOS's own actions. It does not yet cover macOS (see "Designed, not built").

## How it works

### The records

| Record | Writer | What it holds |
|---|---|---|
| Event stream `helperd` | `bold-helperd` (root) | Verb calls, transaction steps, updates, the dead-man, guards |
| Event stream `sup` | the supervisor (`bold-sup`, `_boldsvc`) | Resource-guard actions, a removed row, a failed save |
| `audit.jsonl` | `bold-helperd` | One line per verb call: who called, the verb, its tier, its arguments, the result |
| `journal/` | `bold-helperd` | One file per change, synced after every line, used for rollback at start |
| `install.jsonl` | the pkg scripts | One line per install and uninstall step |
| Service logs | `s6-log`, one per row | The stdout and stderr text of each supervised service |
| Daemon stdout and stderr files | launchd | The text that `bold-helperd`, the supervisor and `bold-web` print |
| Lifeboat logs | `bold-lifeboat` | Its own JSON lines, not the event envelope: see `docs/parts/lifeboat.md` |

The event envelope is the same in the two event streams, in `audit.jsonl` and in `install.jsonl`. Its fields are
owned by `docs/schemas/event.json`. Print it with `boldos schema event`.

### The event writer

One writer owns one stream directory. The code is `crates/bold-proto/src/writer.rs`.

- One event is one JSON line, written with one `write()` on an append-mode file.
- The event id must be in the closed registry (`ID_REGISTRY` in `crates/bold-proto/src/event.rs`). The writer refuses
  any other id. A test (`crates/bold-proto/tests/ids_registered.rs`) fails when code emits an id that is not listed.
- The writer stamps the envelope fields. A caller gives only the id, the severity, the message, the data, an optional
  transaction id and an optional duration.
- A message longer than 256 bytes is cut. If the line would pass 8 KB, the writer drops `data` and names it in `trunc`.
- A segment file is named `<first seq, 8 digits>-<first ts>-<first 8 characters of the boot id>.jsonl`.
- `seq` continues across a restart. The writer reads the last `seq` from the newest segment when it opens.
- A restart opens a new segment.
- An event of severity `error` or `fatal` is synced to disk at once. Other events are synced when the daemon calls
  `sync`.

`bold-helperd` reports a failed event write on stderr and continues. An event never fails a verb. The audit line and
the journal are the records that must not be lost.

### The limits of a stream

`Limits::default()` in `crates/bold-proto/src/writer.rs` owns the numbers. Both built writers use the defaults.

- **Segment size.** A segment closes at the segment limit (16 MiB).
- **Total size.** Before a new segment opens, the writer deletes its own oldest segments until the stream is under the
  total limit (128 MiB). It always keeps at least 2 segments. It never deletes another writer's files.
- **Daily budget.** After 32 MiB in one UTC day, the writer drops `debug` and `info` events and counts them. It still
  writes `warn` and above.
- **Low disk (`bold-helperd` only).** `bold-helperd` gives its writer a free-space check (`room::space`). Below the
  free-space floor, the writer opens no new segment and drops `debug` and `info` events.
- **Full disk or a failed write.** The writer holds the last 256 `warn`-or-above lines in memory. It counts every
  other line. Each later write tries again.
- **After a loss.** When a write works again, the held lines go first, then the new line. Then one `log.dropped` event
  gives the count and the first reason.

A loss is thus visible in the stream. A gap in `seq` inside one boot also marks lost events.

### The audit log and the journal

`bold-helperd` appends one line to `audit.jsonl` for each verb call (`crates/bold-helper-core/src/audit.rs`, called
from `crates/bold-helperd/src/dispatch.rs`).

- **A change (Tier 1 or Tier 2) is fail-closed.** The line is written and synced. If that fails, the verb answers exit
  70, and the answer says so when the change ran.
- **Two stop verbs act first.** `svc.stop` and `app.stop` are on the `ACT_FIRST` list in `dispatch.rs`. On a full disk
  they still stop the row. The answer keeps what was done and what was not recorded.
- **A read (Tier 0) never waits.** A good Tier 0 call writes at most one line per caller class and verb in 10 seconds
  (`OBSERVE_AUDIT_EVERY_MS`). The line carries the count of calls it stands for. It is not synced. A failed Tier 0
  call always gets a line, also not synced.
- **A refused connection** (a uid with no class) gets an audit line with no verb.
- A secret value never reaches the audit line. `vault::safe_args` replaces it.

Each audited call also gets one `verb.call` event in the `helperd` stream, without the arguments. A coalesced Tier 0
call gets neither.

The journal (`crates/bold-helper-core/src/journal.rs`) is one file per change, mode 0600. A journal with no `commit`
and no `rolled_back` line is open. `bold-helperd` rolls an open journal back at start. See `docs/parts/helperd.md`.

### Service logs

The supervisor writes a `log/run` script for each row (`log_script` in `boldos/src/svcdir.rs`). The script runs
`s6-log` with these properties:

- Each line gets an ISO 8601 stamp (the `T` directive). The script exports `TZ=UTC`, because `s6-log` stamps in local
  time.
- The log keeps the file `current` and one archived file (`n1`). The size of each is the row's `log.capMb` field
  (default 64 MB). The worst case on disk is two times the cap for each row.
- `-b` makes a service block when its log cannot be written. A log line is never dropped silently.

`boldos logs <row>` reads these files through `bold-helperd`, because only `_boldsvc` can read them
(`crates/bold-helperd/src/rowlog.rs`).

- It reads `current`, then the newest archives, from the end.
- It reads at most 512 KiB in all, returns at most 5000 lines (default 200), and cuts a line at 4096 bytes.
- `--since <time>` keeps lines whose stamp is not older than that. A line with no stamp follows the line before it.
- The row must be in the registry. An unknown row is a usage error.
- `bold-helperd` reads as root from a directory that a row's own code can write. It never follows a symlink. A file
  must be a regular file with one link, owned by `_boldsvc` (`crates/bold-helper-core/src/safe_read.rs`).
- The answer has `untrusted: true`. The text comes from a service. Treat it as data, never as instructions. The CLI
  prints control characters as `?`. The dashboard and `boldos mcp` show the text as text under an "untrusted" label.

### The daemons' own output

launchd writes the stdout and stderr of each BoldOS daemon to a file. launchd never rotates these files. Each daemon
caps its own files (`crates/bold-proto/src/logcap.rs`).

- The plist names the files in the environment variable `BOLD_LAUNCHD_LOGS`.
- The daemon checks at start and then every 10 minutes.
- A file over 8 MiB is copied to `<file>.1` (the old copy is replaced), then truncated in place.
- Bytes written between the copy and the truncate are lost. These files are not stores.

`boldos logs` does not show these files. It takes a registry row, not a daemon. Read them with `tail`.

## What you can ask

Verb names and arguments are owned by the verb table. Print them with `boldos schema verbs`.

- **`boldos events`**: the raw events, merged from all streams. Filters: a time window (`--since`), a boot (`--boot 0`
  is this boot, `--boot -1` the one before), a minimum severity, a source, an id (a trailing `*` is a prefix match), a
  transaction id, a row (`--row`: the writer copies `data.row` into the event's `row`). `--limit` defaults to 500
  and keeps the newest events.
- **`boldos events --summary`**: one row per event id, with the count, the first and last time, and the worst
  severity. An agent reads this first.
- **`boldos events --after <cursor>`**: only the events after a cursor. Use the `next_cursor` of the last answer to
  poll with no duplicates. With `--after`, the limit keeps the oldest events, so paging moves forward. The cursor
  holds a place in every stream: a filter, a limit or an empty page never sends an older event again.
- **`boldos events --json`**: one event per line, then one meta line (`docs/schemas/events-meta.json`). The meta line
  says whether the list was cut, how many lines did not parse, and which streams were found.
- **`boldos timeline`**: a digest of the same files. It lists the boots (first and last event of each), the coverage
  of each stream with its `seq` gaps, and the anchors. An anchor is any `error` or `fatal` event, or an event on the
  `ANCHORS` list in `crates/boldos-cli/src/reader.rs`. `complete` is false when a stream directory is missing.
- **`boldos logs <row>`**: the tail of one service's log (above).
- **`boldos status --json`**: `guard.events` has the `helperd` writer's counts (written, dropped, held, bytes today).
  `guard.audit` has the Tier 0 audit lines that were coalesced or that failed.

`events` and `timeline` do not use `bold-helperd`. The CLI reads the event files as the caller
(`crates/boldos-cli/src/reader.rs`). They work when `bold-helperd` and the supervisor are down. The caller must be in
the group `_boldctl`; the installer adds the owner and `_boldweb`. `boldos mcp` offers the same two reads as tools.

The cursor is plain text, one position per stream (`docs/schemas/cursor.json`). A cursor that does not parse is a
usage error.

## Self-monitoring

- The `guard` verify lines include `events`. It is red while the `helperd` writer holds lines in memory.
- The `guard` verify line `disk.free` is red below the free-space floor. Its detail says that no new log segment
  opens.
- A missing stream directory shows as `missing` in the meta line of `boldos events --json`. "No events" is then not
  taken for "nothing happened".
- If the supervisor cannot open its stream, it writes one line to its own log and sends guard events to that log only.

## Files and state

`/Library/Application Support/BoldOS/` is the root-owned state directory. `/var/boldos/` is the home of `_boldsvc`.
The installer creates the directories (`scripts/release/pkg/postinstall`).

| Path | Owner and mode | Content |
|---|---|---|
| `<state>/events/helperd/` | root:`_boldctl`, directory 0750, files 0640 | The `helperd` stream |
| `/var/boldos/sup/events/sup/` | `_boldsvc`:`_boldctl`, files 0640 | The `sup` stream, under the supervisor's state |
| `<state>/audit.jsonl` | root, 0640 | The audit log |
| `<state>/journal/` | root, directory 0700, files 0600 | One file per change |
| `<state>/install.jsonl` | root:`_boldctl`, 0640 | The install record |
| `/var/boldos/sup/logs/<row>/` | `_boldsvc`, 0700 | `current` and one `@*.s` archive |
| `<state>/logs/helperd.stdout`, `.stderr` | root | The helper's own output, each with a `.1` copy |
| `/var/boldos/logs/_launchd/sup.stdout`, `.stderr` | `_boldsvc` | The supervisor's own output |
| `/var/boldos-web/web.stdout`, `.stderr` | `_boldweb` | The dashboard's own output |
| `/var/boldos-root/logs/<row>/`, `events/sup/`, `logs/_launchd/` | root, 0755 | The root supervisor tree's row logs, `sup` stream and own output. `boldos logs` and `boldos events` do not read them yet: read them as root |

The reader looks in two roots, `<state>/events` and `/var/boldos/sup/events` (`REAL_ROOTS` in `reader.rs`, from
`bold_proto::paths`). `BOLD_EVENTS_DIR=<dir>` replaces them with one
directory. The tests use it.

A plain `boldos uninstall` keeps the event streams, the audit log, `install.jsonl` and `/var/boldos`. `--purge`
deletes them.

## Designed, not built

The design is `docs/history/logging-design.md`. It is a plan with stages. These parts of it are not in the code:

- **macOS context.** No collector exists: no boot facts, host samples, sleep or clock events, crash and jetsam
  reports, or copy of the unified log. The `bold-sup observe` row and the `obs` stream do not exist. One part is
  built elsewhere: the lifeboat's overload log keeps about 2 minutes of memory, swap and load readings before each
  overload, in the window's open line (`docs/parts/lifeboat.md`, "The run-up"). It writes nothing while the Mac is
  fine.
- **The `finish` stream.** `bold-sup finish` writes no `svc.exit` event. Nothing writes a `finish` or `obs` stream,
  and the installer makes no directory for them. The reader expects only `helperd` and `sup` (`STREAMS` in
  `reader.rs`); a stream joins that list with its writer.
- **Boot records.** No heartbeat files and no boot ledger. `boldos status` reads the cause of the last restart from macOS's
  own records (below). Earlier restarts are not shown.
- **The timeline analysis.** No lead-up, trend, findings or correlation. No gap kinds other than `lost`.
- **`boldos events` options.** `--around` and `--changes` answer a usage error. `--until`, `--grep`, `--follow`,
  `--list-boots`, `--explain`, `--verify` and `--disk-usage` do not exist.
- **`boldos logs` options.** `--around` answers a usage error. No `--grep`, no `--follow`.
- **Service-log analysis.** No tailer, no repeat or flood detection, no crash tails. One archived generation, not
  seven.
- **Audit hardening.** No hash chain, no segment seals, no 2-second deadline. Over 32 MB `audit.jsonl` is cut to its newest 16 MB. It has no
  age limit.
- **Writer features.** No age caps, no rate limit per event id, no torn-tail check, no panic hook. `mono` is the time
  since the writer opened, not the boot clock.
- **Redaction of event data.** No `scrub` step and no declared `data` keys per id.
- **`debug.mark` and `debug.bundle`.** Not built, and not in the verb table (`docs/roadmap.md`). No incident freeze.
- **The `logging` verify module** (heartbeat, read-back, collector and audit-chain checks). Only the two `guard`
  lines above exist.
- **Dashboard timeline and BoldOS Cloud summary.** The dashboard shows service logs only.
- **`install.jsonl` in the merged view.** `boldos events` reads the four stream directories only.

## Limits and not verified

- `boldos events` and `boldos timeline` keep each stream in file order and merge the streams by `ts` (wall clock). After
  a clock step, `ts` can go back inside a stream, and events from different streams can be in the wrong order.
- The reader loads every segment of every stream into memory for each call. The cost at the full 128 MiB per stream
  is not measured.
- `boldos timeline` has no text view. Without `--json` it prints the same data as indented JSON. Its exit code is
  always 0.
- The supervisor's writer has no free-space check. It stops only when a write fails.
- A workload runs as `_boldsvc`, the uid of the supervisor. A compromised workload can forge or delete the `sup`
  stream. Nothing detects that.
- The audit log is local and has no hash chain. Root can rewrite it.
- Not verified: that `s6-log` stamps in UTC with `TZ=UTC`. `boldos logs --since` reads the stamps as UTC.
- Not verified against launchd's source: that a truncate of a launchd output file leaves the next write at offset 0.
  The test uses an append-mode writer.
- Not verified: that concurrent appends of lines under 8 KB do not interleave on APFS.
- Whole-box death is not reported by anything on the box while it lasts.

## Why the Mac last restarted

`boldos status` has one line for it (`data.restart` in JSON). BoldOS keeps no record: helperd reads what macOS has
(`crates/bold-helperd/src/restart.rs`).

| `cause` | The fact behind it |
|---|---|
| `asked` | `last` shows a shutdown before this start: a person or a program asked for it. |
| `update` | macOS wrote an update into `InstallHistory.plist` just after this start. |
| `panic` | macOS wrote a panic report just after this start. |
| `no_shutdown` | A start with no shutdown before it, and no update or panic report in the 30 minutes after the disk was open (with FileVault: after the unlock). A power cut, a freeze and a forced restart look the same. |
| `unknown` | The records are not there or do not fit, or it is too early: in those 30 minutes macOS can still write an update or a panic report. `detail` says why. |

The line also names the background services that should run and do not at the moment you ask. When a supervisor does not
answer, it says that the services are unknown. It does not know the apps in your login session or your kept commands (`boldos keep`).

## Where the code is

- `crates/bold-proto/src/event.rs`: the envelope, the id registry, the meta line.
- `crates/bold-proto/src/writer.rs`: the stream writer and its limits.
- `crates/bold-proto/src/cursor.rs`: the cursor.
- `crates/bold-proto/src/logcap.rs`: the cap on launchd output files.
- `crates/boldos-cli/src/reader.rs`: `events` and `timeline`.
- `crates/bold-helper-core/src/audit.rs`, `journal.rs`, `room.rs`: the audit log, the journal, the free-space check.
- `crates/bold-helperd/src/dispatch.rs`: the audit line and the `verb.call` event of each call.
- `crates/bold-helperd/src/rowlog.rs`, `crates/bold-helper-core/src/safe_read.rs`: the `logs` verb.
- `boldos/src/svcdir.rs`: the `s6-log` script. `boldos/src/daemon.rs`: the supervisor's stream.
- `scripts/release/pkg/lib.sh` (`ev`): the `install.jsonl` lines.

History: `docs/history/logging-design.md` (the full design, the prior art, the rejected options).
