# Secrets: API keys that agents use but do not see

The vault is a root-owned store for API keys. helperd manages it through the `secret.*` verbs. An agent gives a
command a reference (`bold://<name>`), and `boldos secret run` puts the real value into that one command only. The
goal is that a value does not land in a transcript, a log, a commit or `ps` by accident.

## The honest scope

**The vault keeps secrets out of transcripts by accident. It does not stop an agent that sets out to read one.**

Every agent on the Mac runs as the owner. `boldos secret run` gives the value to a process that runs as the owner, so
an agent that wants a value can get it. For example, `boldos secret run -- sh -c 'echo $K | base64'` defeats the mask.
The mask and the hook are filters. A filter misses a value that is changed, split or encoded. Treat the vault as a
seat belt for ordinary work.

The structural guarantee is a loopback proxy that puts the real value into the request at the network edge, so the
agent's processes hold only a placeholder. It is planned, not built (`docs/roadmap.md`).

The vault holds **API keys only**. It refuses a Claude.ai login token (`sk-ant-oat…`): Anthropic's terms forbid
storing or intermediating Claude.ai credentials. The same terms allow the owner's own API key
(https://code.claude.com/docs/en/legal-and-compliance). BoldOS never reads `~/.claude/.credentials.json` or the
Claude Code Keychain item.

## How it works

### The verbs

The verbs, their arguments and their tiers are in `crates/bold-proto/src/verb.rs`: `boldos schema verbs` prints
them. Reads are Tier 0: `list`, `peek`, `check`, `redact`, `scan`. Changes are Tier 1: `add`, `rotate`, `remove`,
`grant`, `revoke`, `resolve`. A name is a plain id. A subject is `any`, `agent:<id>`, `app:<id>` or `row:<id>`.

There is no `get` verb. To see a whole value, go to the provider's dashboard.

### When a call asks a person

The rule: **anything that makes a secret reach more places asks; anything else does not.** "Ask" is the usual Tier 2
approval (`docs/parts/helperd.md`). An approval binds the value by its fingerprint, never by the value.

- `grant` to a subject that the secret does not have yet rises to Tier 2 when the owner's ask level asks about
  `secret-reach` (`docs/parts/needs.md`, "The ask level").
- `add` and `rotate` rise to Tier 2 when the value did not come from a person at a terminal: a value from `--stdin`,
  or a call over MCP.
- `remove` rises to Tier 2, because a removed key cannot be made again (floor rule 4). The owner can free it:
  `boldos prefs set cleanup.secrets free`. That change is itself asked. Prefer `revoke`: a `grant` undoes it.
- The `add`/`rotate` rule and the `remove` rule are floors. No preset removes them.
- A call for a secret that does not exist never asks. It answers exit 64.

### Values never come from argv

`add`, `rotate` and `check` read the value from a hidden prompt on the terminal (`add` and `rotate` ask twice), or
from stdin with `--stdin`. A value on the command line is refused, and the refusal does not repeat the word. A value
is printable ASCII with no spaces, at most 8 KiB (`SECRET_VALUE_MAX` in `verb.rs`).

### The strength floor

helperd estimates the strength of each `add` and `rotate` value. It refuses a value under about 80 bits (exit 4),
unless the call says `--weak`. The floor is `STRONG_BITS` and the estimate is `strength_bits()`, both in
`crates/bold-proto/src/secrets.rs`. helperd judges the value before a call can rise to Tier 2, so a weak value never
waits for an approval only to be refused.

- **The estimate is high rather than low.** It counts the length and the mix of characters after a known public
  prefix. It does not know words: `password1password1` scores like random text. Only a generated key is really strong.
- The refusal is in fixed words. It names no value, no length and no estimate.
- `--weak` stores the value and marks it weak. `--weak` on a value above the floor marks nothing.
- `list` shows `weak` for a secret stored with `--weak`, or under the floor by the current estimate. `next` then says
  to rotate it to a generated key.
- **The accepted risk:** a weak secret is still redacted, because an owner is most likely to paste a weak value
  around. But `redact` and `check` can then be used to guess it. Rotate a weak secret to a generated key.

### Where a value never goes

`redact_args()` in `verb.rs` rewrites the arguments of a secret verb before any record is written:

- The audit line and an approval hold the value only as `fp:<8 hex>`. A `redact` text is recorded as its length.
- Events carry no arguments. These verbs write no job record. No error message quotes a value.
- An argument that is not a valid declared argument is recorded as `<redacted>`. So a value under a wrong key or of
  a wrong type is not recorded either.

Only the answer of `resolve` carries a value, and helperd gives it only to the command line. It refuses the web
class and an MCP or dashboard caller. `boldos mcp` neither lists nor calls it. `boldos secret resolve` is not a
command.

**Grants are labels.** A subject passed to `resolve` (`--as agent:claude`) must hold a grant, or the secret must be
granted to `any`. With no subject, the call is the owner's own command. An agent declares its own subject, so a grant
keeps honest agents apart and does not stop a hostile one. Hard grants need a separate uid for each agent.

**Delegate tokens.** `sudo boldos approval delegate add <name>` stores a delegate's token as `delegate-<name>`,
granted to `agent:<name>`, and `approval delegate remove` deletes it (`docs/parts/helperd.md`, "Delegates"). No
delegate may approve a call that names a `delegate-*` secret. The token is `bdt_` and 64 hex digits; the scan and the
redaction find that shape as `boldos-delegate-token`.

### peek, check and redact

- **`peek`** shows a known public prefix in clear (`PUBLIC_PREFIXES` in `secrets.rs`): it is not secret. Of the rest,
  it shows the first 5 and the last 5 characters only when at least 24 characters stay hidden. Otherwise it shows
  nothing and answers exit 4. The length and the fingerprint always show.
- **The fingerprint** is HMAC-SHA-256 with a random key of this Mac, first 8 hex digits. It matches only on this
  Mac, so a leaked fingerprint tells nothing elsewhere.
- **`check`** is the main proof: `match` (exit 0) or `differ` (exit 2). It compares the two MACs in constant time.
- **`redact`** replaces each stored value in a text with `[secret:<name>]`. A text over 16 MiB is refused. It also finds a rotated value for 24
  hours after the rotate. `boldos secret redact` sends a long text in pieces and uses at most half of the rate limit
  below, so that the hook keeps the other half: 16 MiB takes about 5 minutes. A value under 8 characters is never redacted: it would match ordinary text.

`check` and `redact` are guess oracles: a hit shows that a guess was right. Both have a rate limit: `check` for each
secret (`CHECKS_PER_MIN` in `crates/bold-helperd/src/vault.rs`), `redact` over all secrets (`REDACTS_PER_MIN` in
`crates/bold-proto/src/secrets.rs`). After the limit they answer exit 4 until a minute passes.

- The `redact` limit counts calls, not guesses. One call can hold thousands of candidates. So the limit slows a
  search but does not stop one against a short or simple value.
- A value at or above the strength floor is out of reach of any such search. For strong secrets the floor carries
  the safety, and the limit only caps the cost of a flood of calls.
- `check` still answers for a weak secret. Its limit allows about 14,000 guesses a day: enough for a short password.

## Using a key: `boldos secret run`

```sh
export OPENAI_API_KEY=bold://openai
boldos secret run -- python3 my_script.py
boldos secret run --env-file .env --only openai,github -- npm test
```

- Each `bold://<name>` value in the environment and in each `--env-file` is resolved and set in the command's
  environment only. Other env-file lines pass through as they are.
- `--only a,b` resolves only those names. `--as <subject>` resolves as a subject (it needs a grant).
- The command's stdout and stderr are masked: each value of 8 or more characters becomes `[secret:<name>]`, also
  when it arrives split across reads.
- `--no-mask` needs a terminal on stdout, so unmasked output does not land in a file or a transcript.
- The exit code is the command's own (128 + the signal when a signal ended it). When its output could not be written
  (a full disk), a success becomes exit 70 with a message. When the reader ends first (`| head`), the command gets
  the broken pipe as it would without BoldOS. A TERM or HUP to `boldos` goes to the command.
- The child holds the value, so `ps eww` (same uid) can show it. The value never appears in argv, a file or the
  parent shell.

## A package app's secrets

A package app may ask for a secret in its manifest (`needs.secrets`, `docs/parts/apps.md`, "Package apps"). The
vault name is `<app>-<name>`, for example `mes-licence`. A person adds it with `boldos secret add mes-licence`.

- An install with the secret missing answers exit 3, with `ask_user` `boldos secret add mes-licence` at the owner's
  own terminal. Nothing is placed.
- helperd copies the value to `${data}/secrets/<name>`: owner `_boldsvc`, mode 0600, in a 0700 dir, written without
  following a link. The app's own rows read it there.
- It copies the value again at each `boldos app start`, and at once after an `add` or `rotate` of that secret.
- The app receipt and the audit hold only the fingerprint. `boldos verify apps` compares the file's fingerprint with
  the vault's (`<app>.secret.<name>`) and never shows the value.
- `app remove` deletes the copy. The vault keeps the secret. A `secret remove` leaves the copy, and the verify line
  turns red.
- The copy is plain text in the app's data. It is as safe as the data dir: `_boldsvc` and root read it.

## Finding keys: `boldos secret scan`

`scan` runs in the CLI as the owner. It reads the `.env` and `.env.*` files of the current directory and the shell rc
files in the home directory (`RC_FILES` in `crates/boldos-cli/src/secret.rs`). With `--staged` it reads the staged
files of the git work tree instead (a pre-commit check; BoldOS installs no git hook).

- A finding is a token that a key pattern matches, or an assignment whose name holds `KEY`, `TOKEN`, `SECRET` or
  `PASSWORD` and whose value looks like a key. The patterns are `RULES` in `secrets.rs`: prefix rules taken from
  gitleaks (MIT).
- A finding shows the file, the line, the rule, the variable, the length and the peek form. It never shows a value.
- Exit 2 when it finds a key, 0 when it finds none.
- It follows a link to read it, and never writes through one. A file that it cannot read, or over 1 MiB, is named as
  `not read` (`skipped` in `--json`); the exit code speaks only of the files that were read.
- In a terminal (without `--json` or `--staged`) it offers to move each assignment into the vault. It offers a move
  only when the key is the whole value: a key with other text round it, a value that a shell would change (`$`, `\`)
  and a line with more after the value stay, and it says so. On yes it adds
  the value, proves it with `check`, and only then puts `bold://<name>` in the file in place of the value. When the
  vault already holds that name, the same `check` decides: the same value is moved, another value stays. A shell
  rc file then exports the reference, so a tool needs `boldos secret run` to get the value.
- Over MCP, `secret_scan` reports and never offers a move.

## The hook

The BoldOS skill declares a Claude Code **PostToolUse** hook for every tool in its front matter, so it is on whenever
the skill is in use. `boldos skill install` also writes `hooks/post-tool-use.sh` and `hooks/settings.json`. Put that
block in `~/.claude/settings.json` to run the hook in every session.

The hook runs `boldos secret hook`. It sends each string of the tool's result to `secret.redact`. Then it applies
the key patterns for keys that the vault does not hold (`[secret:unknown-<rule>]`). When something changed, it prints
`updatedToolOutput` and a line that tells the agent to use a reference. It never blocks a tool. The hook never holds
a list of values. When helperd cannot be reached, or the `redact` limit is hit, only the patterns run.

## Files and state

- `<state>/vault/` is root-owned, mode 0700. Each secret is one JSON record, mode 0600: the name, the value, the
  dates, the grants, and each replaced value for 24 hours after its rotate. `.fpkey` holds the fingerprint key.
- Only helperd (root) reads the folder. The owner reaches it only through the verbs.
- helperd asks Time Machine to skip the folder (`tmutil::add_exclusion`) on each `add` or `rotate`, best effort.
- **Uninstall keeps the vault.** A plain `sudo boldos uninstall` leaves it. Only `--purge` deletes it.

## Limits and not verified

- At rest the protection is FileVault. With FileVault off, the vault is plain text on the disk. No warning line says
  so.
- The "person at a terminal" test is the request's `tty` flag. A pty that an agent controls also sets it.
- Not verified: whether the Claude Code transcript file keeps the original tool output. Claude Code's docs say
  `updatedToolOutput` changes only what Claude sees. If the file keeps the original, the hook is a display filter.
- The hook sends text in pieces of at most 24 KiB (8 KiB of control characters), cut at line ends. A
  value inside one longer line can be cut in two and missed.
- When the `redact` limit is hit, a vault value with no known pattern can reach the agent. An agent can fill the
  budget on purpose.
- Codex has no verified output hook. BoldOS does not set Codex's `shell_environment_policy`.
- Not built: the proxy and a proxy-only mode; `boldos secret git-credential`; a helper for Claude Code's
  `apiKeyHelper`; deny rules for `.env` reads; a second ask level; a dashboard page; records encrypted with a
  keychain key.

## Where the code is

- `crates/bold-proto/src/verb.rs`: the verbs, `ArgKind::SecretBytes`, `redact_args`, the size limits.
- `crates/bold-proto/src/secrets.rs`: the peek rule, the strength estimate, exact redaction, the key patterns.
- `crates/bold-helperd/src/vault.rs`: the store, the verbs, the rate limits, `rises`, `safe_args`.
- `crates/bold-helperd/src/pkgneeds.rs`: a package app's secret delivery.
- `crates/boldos-cli/src/secret.rs`: the prompt, `run` and its mask, `scan`, `redact`, `hook`.
- `share/skill/boldos/hooks/`: the hook script and its settings block.
- `scripts/release/pkg/uninstall`: the vault is kept unless `--purge`.
