# Token tracking (`boldos tokens`)

Token tracking counts the tokens that the owner's coding agents use, and what they cost at list prices, across
models and across the owner's Macs. It reads the files that the agents already write. It needs no API, no
credential, no network and no daemon, and it reads back over the whole history that is on disk.

It is opt-in. Turn it on with `boldos prefs set module.tokens on`. Until then `boldos tokens scan`, `export` and
`import` refuse (exit 4), and the `tokens` module does not run.

It runs as the owner, never as root and never through helperd: the transcripts are the owner's files. helperd reads
none of it. `boldos tokens` refuses to run as root.

## The commands

```sh
boldos tokens                       # today, the last 7 days, by model and by machine, the cost, the unpriced line
boldos tokens --since 30d --by day  # --by model|machine|source|project|day; --json for one envelope
boldos tokens scan                  # read what is new in the transcripts (a budget of 20 s and 1024 MB a run)
boldos tokens export FILE           # this Mac's counts, for another Mac
boldos tokens import FILE           # merge another Mac's export
```

- `boldos tokens` only shows. It never scans. It is a CLI-local verb (`Surfaces::local`), so `boldos mcp` has it as
  the read tool `tokens` at Tier 0. Agents may run it to see the spend.
- `scan`, `export` and `import` act on the owner's own store. They are CLI-local commands, not verbs (`import`
  takes a file path, and no path crosses the verb table). They are not MCP tools.
- `scan` stops at its budget (`--budget 20s`, `--max-mb 1024`) and says so. The next run goes on from where it
  stopped. A run holds a lock; a second run at the same time exits 5.
- A transcript or folder that `scan` cannot read (for example a root-owned one from `sudo claude`) is skipped and
  counted (`unread`), and tried again at the next run. It never ends the scan.

## What is read

Each source is one small reader in `crates/boldos-cli/src/tokens.rs` (`SOURCES`). An absent source is skipped.

| Source | Files | A call is |
|---|---|---|
| `claude-code` | `*.jsonl` under `projects/` of every Claude Code config folder: `$CLAUDE_CONFIG_DIR`, `~/.claude`, `~/.claude-*` (a second account is a second folder). Recursive: subagent transcripts are in subfolders. | An `assistant` line with `usage`. |
| `codex` | `*.jsonl` under `$CODEX_HOME` (else `~/.codex`) `sessions/` and `archived_sessions/` | The growth of the running total in a `token_count` event, and a compaction's `token_usage_record`. |

The rules that keep the count right:

- Claude Code writes one line per content block, and each line repeats the usage so far. A call is counted once, by
  message id and request id, with the largest value of each counter. It is never a sum. `sessionId` is never a key
  (Claude Code rewrites it on resume). The session is the file name, or the parent folder for a subagent.
- A cache write is kept as two counters: the 5-minute part and the 1-hour part. They have different prices. With no
  split in the line, the whole write is on the 5-minute part (the default and the cheaper one).
- Claude Code's `cost-state` lines repeat the same calls as running totals. They are never counted. API-error lines
  (`<synthetic>`) are not counted.
- Codex's input includes its cached input, and its output includes reasoning. The store keeps input without the
  cached part, and the cached part as cache-read. The running total is the id, so a repeated event, or a file moved
  to `archived_sessions`, counts once.
- The running total leaves out the call that compacts a long session (under 1% of the recorded tokens on a busy
  Mac). That call has only its `token_usage_record`: a record that no `token_count` claims before the
  `compacted` line is a call, with its response id as its id. Compactions that an earlier scan passed stay uncounted.
- A headless `claude -p` run is counted only when it writes a transcript. A run with `--no-session-persistence`
  writes none: its result event goes to its caller's stdout. On the owner's Mac no transcript held a `result` event.

Not read yet: Gemini CLI, Cursor, Aider, other agents, and Codex's older `.json` session files.

## What is stored, and what is never stored

The store is `~/Library/Application Support/BoldOS/tokens/` (folder 0700, files 0600; `BOLD_TOKENS_DIR` for a test).

- `rows.jsonl`: one line per call: `id`, `t` (UTC seconds), `machine`, `source`, `model`, `session`, `project`,
  `in`, `out`, `cw5`, `cw1`, `cr`. A later line for the same machine and id wins counter by counter (the largest).
  The scan rewrites the file to one line per call when it has grown by a quarter. A line that is not a row is in no
  total. The rewrite keeps it as it is, and `boldos tokens` says how many there are (`unread_lines`).
- `files.json`: the machine label, the time of the last scan, and per transcript how far it was read and the
  reader's small state. A transcript is named by a hash of its path, never by the path.

**Never stored:** prompt text, response text, thinking, tool input or output, file paths, `cwd`, the git branch.
The project is the base name of the `cwd` folder only (`proj`, not `/Users/<name>/git/proj`). A text field is
printable ASCII, at most 80 bytes. The test `no_text_from_a_transcript_reaches_the_store` puts a canary string in a
prompt, a reply, thinking, a tool output and a path, and checks that the store does not hold it.

The machine label is `BOLD_TOKENS_MACHINE`, else the short host name, fixed at the first scan.

## Prices fail closed

The price table is `catalog/token-prices.json`, compiled into the binary. It has a date and a rate per model for
input, output, the 5-minute and the 1-hour cache write, and the cache read. There is no network fetch.

- A price exists only for an exact model id, after a trailing `-YYYYMMDD` date and a `[..]` suffix are removed.
  There is no prefix match: `claude-opus-5-5-mini` does not borrow the price of `claude-opus-5-5`.
- A model that is not in the table costs **unknown**, never $0. `boldos tokens` then prints an `unpriced models`
  line, and in `--json` the group's `cost_usd` is `null` with `unpriced_calls` above 0.
- Cost is never stored. It is worked out at read time, so a corrected price changes all history.
- A model with a long-prompt rate (`above`) costs that rate for a call whose prompt (input, cache writes and
  cache reads) is above its limit.

The `claude-opus-5-6` and `claude-sonnet-5-6` rates are from Anthropic's pricing page (2026-12-24).

Checked on the owner's Mac (2026-12-17): for `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-fable-5-2` and
`claude-opus-4-8`, the table gives Claude Code's own `costUSD` exactly, on hundreds of sessions. Not verified: the
cache-read rate and the long-prompt rate of `claude-haiku-5-5`. For `claude-opus-5-5[1m]`, Claude Code's own figure
is about 8.9 times this table's; BoldOS prices `[1m]` at the base rate. That disagreement is not resolved.

Known gaps in cost: web search requests ($10 per 1,000 in Claude Code's figures), fast mode, batch and data
residency are not counted. Claude Code makes some calls that it writes to no transcript (for example small Haiku
calls). On the owner's Mac, for the sessions since 2026-12-01, the store came to 1.7% below Claude Code's own
total. No other provider is priced in v1: every Codex model is unpriced.

## Across machines: export and import

Each Mac's store is its own. To see the owner's other Macs in one place:

1. On Mac B: `boldos tokens export ~/b.tokens`. The file holds Mac B's own rows (counts and ids only, as above),
   not the rows it imported.
2. Copy the file to Mac A by any means the owner likes.
3. On Mac A: `boldos tokens import ~/b.tokens`.

The import refuses the whole file when any line is bad, when a row has an unknown key, when a row's machine differs
from the file's header, or when the file names Mac A itself (a mislabelled export must not write over Mac A's own
numbers). A row that is already in the store adds nothing, so an import of the same file twice adds nothing.
A scan and an import take the same lock, so an import during a scan is refused (exit 5): run it again after.

**A later sync (design note, not built).** A sync would move the same export lines, never transcripts, so the
parse stays on the Mac that owns the data. The transport would be the tailnet module (each Mac serves its export
read-only to the owner's other tailnet devices, and pulls theirs), or BoldOS Cloud as a store-and-forward box for
Macs that are not online at the same time. The receiving Mac keeps the checks of `import`: the machine label must
match the sender, and never be itself. There is no network service, ssh or sync daemon in v1.

## A schedule

`boldos tokens scan` must run as the owner. The appliance supervisor (the main tree) runs every row as `_boldsvc`, which cannot read
the owner's transcripts, so BoldOS adds no row there. `modules/tokens/scan-row.example.json` is a timer row (every
hour, `priority: background`, a 60 s budget) for a supervisor tree that runs as the owner (the workstation profile,
or a development tree: `docs/parts/supervisor.md`). The owner adds it. The first scan of a large tree takes more
than one run; each run goes on from the last.

Performance on a busy Mac (2026-12-17, 8.8 GB of Claude Code files and some hundred Codex files, release build,
`nice -n 19` and `taskpolicy -b`): the first scan read 5.4 GB in two runs (35 s, then 48 s), and wrote 75 MB of rows. A warm scan took 0.7 s. `boldos tokens` took 1 s and 240 MB of memory on that store. Peak memory of a scan
was 420 MB, in the rewrite at its end.

## The `tokens` module

`modules/tokens/` is a `verify_only` module with `opt_in = true`. It runs as the owner. Its checks are presence
only: `claude_code` (how many config folders), `codex`, and `store`. It tests that a folder or a file exists; it never
lists, opens or reads a transcript or the store (`tests/modules-homeqs.sh` proves it with canary files at mode 000).
The need `token-tracking` (`catalog/needs.json`) reads its `store` line.

## Limits and not verified

- Not run on a Mac with BoldOS installed: the real scan above used a stand-in for helperd's `prefs` answer.
- The schedule row is an example; no tree that runs as the owner is installable yet (`docs/parts/profiles.md`).
- Days are UTC days, not local days.
- `boldos tokens` reads the whole store each time. A store of years of heavy use will need an index or a rollup.
- No retention: rows stay until the owner deletes the store folder.
- A transcript that Claude Code deletes (it prunes old transcripts) is already counted; its rows stay.

## Where the code is

- `crates/boldos-cli/src/tokens.rs`: the readers, the store, the scan, prices, the report, export and import, tests.
- `crates/boldos-cli/tests/fixtures/tokens/home/`: the fixture transcripts.
- `catalog/token-prices.json`: the price table.
- `modules/tokens/`: the module and the example schedule row.
- `crates/bold-proto/src/verb.rs`: the `tokens` verb (CLI-local).
