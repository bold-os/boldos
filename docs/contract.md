# The BoldOS wire contract (v1)

This page describes the shapes that cross a boundary: the command line, the helper socket and the event files.
The code is in `crates/bold-proto`. The JSON Schema of each record is in `docs/schemas/`, generated from that code.
If this page and the code disagree, the code and the schema test win.

This page does not list the verbs, the tiers, the preferences or the meaning of each part's `data`.
The code owns those, and a command prints each one:

| To see | Run |
|---|---|
| Every verb, its tier, its MCP class and its arguments | `boldos schema verbs` |
| The exit codes | `boldos schema exit-codes` |
| Every record shape | `boldos schema`, then `boldos schema <name>` |
| The preferences, their defaults and their meaning | `boldos prefs` |
| The needs and their answers | `boldos needs` |
| The commands that are not verbs | `boldos --help` |

What a verb does is in the part that owns it (`docs/parts/`). Who may call a verb is in `docs/parts/helperd.md`.

## Exit codes

The one list is `crates/bold-proto/src/exit.rs`. `boldos schema exit-codes` and `boldos --help` print it. There are
eight codes: 0 `ok`, 2 `verify_failed`, 3 `needs_human`,
4 `refused_by_policy`, 5 `state_conflict`, 6 `helper_unreachable`, 64 `usage`, 70 `internal`.

- There is no exit 1. An unexpected failure is 70, so "some failure" never looks like a known state.
- Exit 0 for a change means that every verify line for it is green. A running process, an open port or HTTP 200
  is not acceptance.
- The CLI enforces that rule. If the helper says 0 and the envelope has a red verify line, the CLI exits 2.
- The envelope's `ok` is true only when the final exit code is 0.
- Every exit 3 carries `ask_user` (see "Envelope"). A helper answer of exit 3 without it becomes exit 70 in the CLI.

`boldos room` uses this table: 0 when a heavy job may start, 5 when it may not. The verdict is in its output
(`docs/parts/room.md`).

Four local commands add their own codes. `boldos schema exit-codes` lists them under `x-command-codes`.

- `boldos slot run -- CMD` exits with the command's own code, or 75 when no slot came before its timeout.
- `boldos vm run -- CMD` exits with the command's own code, or 75 when no VM slot came before its timeout
  (`docs/parts/vm.md`).
- `boldos sim run -- CMD` exits with the command's own code, 124 when `--timeout` stopped it, or 128 + n when
  signal n ended the command (`docs/parts/sim.md`).
- `boldos browser run -- CMD` exits the same way (`docs/parts/browser.md`).

## Verbs on the command line

The verb table is one static list in `crates/bold-proto/src/verb.rs`. The CLI, the MCP server, the schema and the
help text all derive from it.

- The CLI names a verb by its words: the words before the first option, joined by `.`. `job wait J` is `job.wait`.
  The longest match wins.
- A flag is the argument name with `-` for `_` (`--min-sev`).
- The leading arguments that are ids, notes or enums may be bare words, in table order (`verify power`).
  Bare words stop at the first argument of another kind.
- A number of seconds takes `30s`, `10m`, `6h` or `2d` on the command line. It travels as an integer.
- Every argument is an id checked against a root-owned list, a declared enum, an int, a number of seconds, a bool
  or a cursor. No argument is a path or a URL that helperd opens. A test fails if an argument name looks like one.
- One id kind may be a folder: `folder`, the `place` of `spotlight.exclude` and `spotlight.include`. It is a place id, or `/…`
  or `~/…` of at most 1024 bytes, with no `.` or `..` part, no control character, no `"` and no `\`. helperd does not read what is in it: a
  worker checks it as the owner. The path is then text in Spotlight's list and in a receipt.
- The plugin verbs add four id kinds: `plugin` (`a-z0-9-`, a letter first, at most 40 bytes), `sha256` (64 lowercase
  hex digits), `version` (one word) and `source` (`github:<owner>/<repo>` or `local:<plugin id>`). A source is a
  key in the trusted list. helperd never opens it as a path or fetches it as a URL.
- Two more id kinds may hold a `/`: `source`, and the value of `prefs.set`. A preference value is 1 to 4096 bytes of printable
  ASCII, with no space or `-` first, no `..` path part, and no `"`, `\`, `{` or `}` (the shell modules read
  `decisions.json` with `sed`). The preference's own type then checks it. `disk.never-touch` takes folders that BoldOS
  leaves out of its walks.
- A secret value or a text to redact is the `secret_bytes` kind. The CLI never takes it from the command line. The
  audit log holds a fingerprint or a length, never the value.
- A whole JSON object (the owner's rubric, `disk.rubric.set`) is the `json_object` kind, with a size limit. The CLI
  reads it from a file as the caller (`-` is stdin). helperd never opens the path.
- `validate_args` checks a request against the table. The CLI runs it before it sends. helperd runs it again.
- Each verb has `surfaces` in the table: an MCP tool or not, a dashboard call or not, person-only or not, local
  to the CLI or not. Every other list derives from it. `boldos schema verbs` shows them.
- `schema`, `skill`, `setup`, `mcp`, `events`, `timeline`, `slot`, `vm`, `sim`, `device`, `uninstall`, `plugin` (except its
  helperd verbs) and part of `secret` are local commands. `boldos --help` lists them.

## Request and response

The helper socket carries newline-delimited JSON. Schemas: `request`, `response`.

```json
{"v":1,"id":"cli-4012","verb":"svc.restart","args":{"row":"ollama"},"plan":null,"caller":"cli","tty":false}
{"v":1,"id":"cli-4012","exit":0,"envelope":{"ok":true,"action":"svc.restart", "...":"..."}}
```

- One request line gets one response line. A connection may carry many requests.
- A request line is at most 64 KiB. A response line is at most 8 MiB (`crates/bold-proto/src/wire.rs`).
- A longer request gets exit 64 and the connection closes. A line that is not UTF-8 gets exit 64 and the
  connection goes on.
- helperd closes a connection when a request line takes too long, or when the next request does not come
  (`crates/bold-helperd/src/server.rs` owns the times).
- `caller` is `cli`, `mcp` or `dashboard`. It gives no authority: helperd records it, and uses it only to refuse
  more (for example a secret call from MCP). Authority comes from the peer uid of the connection
  (`docs/parts/helperd.md`).
- `tty` is optional (default false). The CLI sets it when stdin and stderr are terminals. Only the root class
  reads it.
- `passphrase` is optional. It is never in `args`. helperd writes it to no file, event, audit line, job or error.
  The CLI sends it only after a hidden prompt.
- `delegate` is optional: a delegate's token. The CLI and the MCP server send it from
  `BOLD_DELEGATE_TOKEN`, and only with a verb that a delegate may call (`approval.ok`; `surfaces` has `delegate` in
  `boldos schema verbs`). helperd keeps only its SHA-256 and writes it to no file, event, audit line, job or error
  (`docs/parts/helperd.md`, "Delegates"). An older helperd refuses a request with this key (exit 64).
- A request has no unknown key and no key twice. helperd refuses either with exit 64.
- `plan` is null or a plan id. Anything else is exit 64 before any file is read.
- When a refused line is JSON with a string `id`, the answer echoes it.
- A response may add keys in a minor version. Readers ignore unknown keys.

The socket is `/var/run/boldos/helper.sock` (`crates/bold-proto/src/paths.rs`). `BOLD_SOCKET=<path>` names another
socket (tests).

## Envelope

Every `--json` command prints one JSON object. Schema: `envelope`.

```json
{"ok":true,"action":"status","changed":false,"job":null,"plan":null,"checks":[],"next":[],
 "ask_user":null,"error":null,"suggestion":null,"data":{}}
```

- `data` holds the payload of the verb. It is the only optional key. Its shape belongs to the verb's part.
- `ask_user` is `{"why","run","where","expires"}`, always all four keys. It comes with exit 3.
  - `run` holds the exact words for the person.
  - `where` is `own_terminal`, `dashboard` or `system_settings`.
  - `expires` is a UTC time, or `null` when the step does not expire.
- In text mode an exit 3 prints `needs a human (<where>): <why>`, then `run:` and `expires:` lines.
- Two commands print lines and not one object. `verify --json` prints one verify line per check.
  `events --json` prints one event per line and then one `meta` line (schema `events-meta`).
  When the exit is not 0 or 2, both print the envelope, so the error is structured.
- stdout holds only the JSON. Logs go to stderr. There is no prompt when stdin is not a terminal.
- If the helper is unreachable, the CLI exits 6. With `--json` it prints an envelope with `ok:false` and `error`.

## Verify line

One JSON object per line. Schema: `verify-line`. The key order is fixed.

```json
{"module":"power","check":"sleep","want":"0","got":"0","ok":true,"detail":"pmset -g custom"}
```

- `want:"info"` marks a fact. It is never a failure.
- A line is red when `ok` is false and `want` is not `info`.
- A line that does not parse is a failed check.

## Event (`bold.event/1`)

One JSON object per line, at most 8 KB. Schema: `event`. The schema owns the field list.

- `id` has the shape `<domain>.<object>[.<verb>]`. It never holds a pid, a path or a name.
  The ids come from a closed registry in `crates/bold-proto/src/event.rs`. A reader still shows an id it does not
  know.
- `msg` is one line of at most 256 bytes.
- Text from outside BoldOS is data. An event marks it `untrusted`. A reader never follows it as an instruction.
- Readers ignore unknown fields.

How events are stored and read: `docs/parts/logging.md`.

## Cursor

Plain text, one position per stream: `c1:helperd=41.88123,sup=12.4410`. Schema: `cursor`.

- Each position is `<segment>.<byte offset>`. A stream name appears once.
- A cursor that does not parse is a usage error (exit 64).

## `boldos schema`

```
boldos schema                    list the schema names
boldos schema <name>             print one schema (JSON Schema draft 2020-12)
boldos schema --check <dir>      compare every schema with <dir>/<name>.json; exit 2 on drift
boldos schema --write <dir>      write every schema to <dir>/<name>.json
```

The committed copies are in `docs/schemas/`. After a contract change, run `boldos schema --write docs/schemas` and
commit the result. `scripts/ci.sh` and the test suite run `--check`, so a code change without the files fails.

## MCP

`boldos mcp` serves the same verbs as MCP tools on stdio. The tiers are the same. The MCP class of a tool (read,
write, destructive) is a label of the tier (the one mapping: `docs/use.md`, "Approvals"). It enforces nothing:
helperd decides. A verb is an MCP tool only when
its `surfaces` say so. A person-only verb over MCP answers exit 3 with the line for the person, and does not reach
helperd.

`boldos skill install` adds the server, read tools only, to Claude Code and Codex (`docs/parts/helperd.md`, "Agents").
Each tool's description says what it answers and when to use it (`about()` in `mcp.rs`; a test finds a tool without one).

`boldos mcp` also lists the tools of the recorded plugins whose files match their receipts: `plugin_<id>_<tool>`,
tier 0 and 1 only. The result's text starts "UNTRUSTED DATA from plugin <id> (third party, not BoldOS)", and
`structuredContent` carries `third_party: "<id>"`. The plugin contract is `docs/parts/plugins.md`.

## Testing without a helper

- `BOLD_TEST_FAKE_HELPER=<dir>` makes the CLI read `<dir>/<verb>.json` (a whole `response`) instead of the socket.
  The fixtures are in `crates/boldos-cli/tests/fixtures`.
- `events` and `timeline` read event files, not the helper. `BOLD_EVENTS_DIR=<dir>` reads one directory.
- `bold-helperd --test-mode --root <dir> --modules <dir>` runs a real helperd without root. Everything lives under
  `<dir>`. The daemon refuses to run as uid 0 in this mode. Point the CLI at `<dir>/run/helper.sock` with
  `BOLD_SOCKET`. The class of the test user comes from `<dir>/state/test-uid-map`, which only test mode reads.
- Environment variables follow one rule (`crates/bold-proto/src/env.rs`): every name starts with `BOLD_`, and a
  test hook starts with `BOLD_TEST_`. The old `BOLDOS_*` names are not read.
- `BOLD_TIMING=1 boldos <args>` prints one extra JSON line of client timings to stderr. It is a diagnostic, not
  part of the contract: its fields may change. `scripts/dev/client-timing.sh` uses it.
