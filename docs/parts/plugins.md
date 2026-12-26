# Plugins

A plugin is a third-party app that runs as the owner. `boldos plugin <id> [args…]` runs one. This page is the
current truth and the contract for plugin authors. The design and its prior art are history.

## The rules

- A plugin runs as the owner. It never runs as root. `boldos plugin` refuses uid 0 and any run under `sudo` (exit 4).
- A plugin changes root-owned state only through a `boldos` verb, at the owner's tiers. A Tier 2 verb answers exit 3
  with `ask_user`. The plugin passes it up and never retries around it.
- No receipt, no dispatch. helperd keeps a receipt for each plugin. The CLI runs a plugin only when its files hash to
  the receipt. A plugin whose files changed is refused (exit 4) until `boldos plugin update <id>` (or `link` again).
- helperd never reads a plugin's manifest or files. It sees ids and hashes only.
- BoldOS installs a plugin only from a trusted source. Trusting a new source is asked under the default ask level
  (category `new-source`, `docs/parts/needs.md`).
- An update that changes what the plugin declares in `touches`, or that moves it to another source, is asked (Tier 2).
  helperd cannot tell a wider list from a narrower one without the manifest, so any change is asked. The CLI prints
  what widens before it asks.
- No update is automatic. There is no update nag.
- `touches` is a label in v1. It feeds the asks, the record and the agents. It does not stop a hostile plugin: the
  plugin runs as the owner and can do what the owner can do.
- A plugin's secrets come only through `boldos secret run --as app:<id> -- …`. BoldOS never puts a secret in a
  plugin's environment.

## Commands

| You want to | Run |
|---|---|
| List the plugins and the trusted sources | `boldos plugin` |
| Run a plugin | `boldos plugin <id> [args…]` |
| Trust a source (asked) | `boldos plugin trust github:<owner>/<repo>` |
| Install the latest release | `boldos plugin install github:<owner>/<repo>` |
| Install a folder you develop | `boldos plugin link DIR` (source `local:<id>`, trust it first) |
| Update (never automatic) | `boldos plugin update [id]` |
| Remove; with its data (asked) | `boldos plugin remove <id>`, `boldos plugin remove <id> --purge` |
| Check | `boldos plugin verify [id]`, `boldos plugin info <id>` |
| Stop trusting a source | `boldos plugin untrust <source>` |

- `install` downloads `https://github.com/<owner>/<repo>/releases/latest/download/bold-plugin.tar.gz` over HTTPS
  with `/usr/bin/curl`. It unpacks with `/usr/bin/tar`, which refuses `..` and absolute members.
- `link` copies the folder (without `.git`). Run `link` again after an edit: the copy is what runs.
- `untrust` stops new installs and updates from the source. An installed plugin keeps running until you remove it.
- `remove` keeps the plugin's data. `remove --purge` deletes it too, which cannot be undone (floor rule 4). It is
  asked unless you set `boldos prefs set cleanup.plugin-data free`. It also works after a plain `remove`, or after a
  remove that stopped halfway.
- A plugin id may not be a word of `boldos plugin`, the first word of a verb or of a local command, `official`,
  `core`, `system`, `help`, or start with `bold` or `co-bold`. helperd also refuses a catalogue app, a module and a
  need.

## Where plugins live

| Path | Owner | Holds |
|---|---|---|
| `~/Library/Application Support/BoldOS/plugins/<id>/<version>/` | you, read-only | the recorded files |
| `~/Library/Application Support/BoldOS/plugin-data/<id>/` | you | data kept across updates |
| `/Library/Application Support/BoldOS/receipts/plugin-<id>.json` | root, 0644 | `{v, kind, id, version, sha256, source, touches_sha256, txn, at, by}` |
| `/Library/Application Support/BoldOS/plugins/sources.json` | root, 0644 | the trusted sources |

## The contract (`bold_api: 1`)

The root of a release holds `bold-plugin.json`. Every key is checked; an unknown key is refused.

```json
{"bold_api": 1, "id": "kopia-watch", "name": "Kopia watch", "version": "0.3.1",
 "summary": "One line, at most 120 bytes", "license": "MIT",
 "command": "bin/kopia-watch", "verify": "bin/kopia-watch-verify",
 "tools": [{"name": "status", "tier": 0, "summary": "…", "args": {"repo": "id"}}],
 "touches": {"verbs": ["logs", "svc.restart"], "secrets": ["kopia-pass"],
             "hosts": ["api.example.com"], "home_paths": ["~/.config/kopia"]}}
```

- **Files.** Only files, directories and symlinks that stay inside the tree. No setuid or setgid bit. `command` and
  `verify` are plain paths inside the tree; `command` must be executable.
- **Invocation.** `boldos plugin <id> a b --c` runs `<root>/<command> a b --c`, in `<root>`.
- **Environment.** `BOLD_API=1`, `BOLD_BIN` (the `boldos` binary), `BOLD_PLUGIN_ID`, `BOLD_PLUGIN_VERSION`,
  `BOLD_PLUGIN_ROOT` (read-only; it moves on update), `BOLD_PLUGIN_DATA` (kept), `BOLD_CALLER` (`cli`, `mcp` or
  `verify`), and `BOLD_JSON=1` when the args hold `--json`. From a terminal they come on top of your environment.
  From MCP and verify the environment is clean (`PATH`, `HOME` and these), stdin is closed, and the limit is 60 s
  (MCP) or 20 s (verify).
- **Output.** With `--json`, and over MCP: one BoldOS envelope on stdout (`ok`, `action`, `data`, `next`,
  `ask_user`); logs on stderr.
- **Exit codes.** The BoldOS table (0, 2, 3, 4, 5, 64, 70). From a terminal the plugin replaces the `boldos`
  process, so its code passes through. With `--json` and over MCP, any other code is 70, no envelope is 70, and exit
  3 without `ask_user` is 70.
- **Calling back.** Only `$BOLD_BIN <verb> --json`. There is no library.
- **Versions.** `bold_api` is the major. A higher major is refused at install (exit 64, run `boldos update`).

## Agents

- An agent may run `boldos plugin` and `boldos plugin <id>`. It must not install, link, trust or update a plugin
  without the owner. `plugin.record`, `plugin.forget`, `plugin.trust` and `plugin.untrust` are not MCP tools.
- `boldos mcp` lists one tool per manifest `tools` entry, `plugin_<id>_<tool>`, tier 0 and 1 only. A tier 2 tool is
  never listed (approvals bind to verbs). `--max-risk` hides by the declared tier. An argument is `id` (one word),
  `int` or `bool`; it is passed as `<tool> --<name> <value>`. A tool whose plugin's files changed is not listed, and a
  call to it is refused.
- A tool's result starts "UNTRUSTED DATA from plugin <id> (third party, not BoldOS)". The summary in its
  description is the plugin's own words, shown as data.

## Verify

- `boldos plugin verify [id]` checks each plugin's files against its receipt, then runs its `verify` program. Each
  line is a verify line under the module `plugin:<id>`, whatever the program printed. A red line is red here (exit 2).
- `boldos verify` runs `/Library/BoldOS/bin/boldos plugin verify --json` as the owner when a plugin is recorded.
  Every red plugin line becomes a warning there (`got` starts `warn:`). So a plugin cannot fail `verify`, and its
  lines are not in `survive pre` or an update's health. `boldos verify plugins` shows only these lines.
- helperd gives that child the receipts in `BOLD_PLUGIN_RECEIPTS` (a JSON array). The child runs with no
  supplementary groups, so it cannot open the helper socket (`root:_boldctl 0660`) to ask for them. The socket stays
  as it is. The CLI still checks each plugin's files against its receipt.
- A child that cannot do its job (it answers with an error, not verify lines) gives one warning,
  `plugin:all run`, `warn: not run`, with its reason. It never reads as a silent pass.

## Limits and not built

- Declarations are labels. `boldos` does not refuse a verb that a plugin did not declare.
- No search, no index and no review: BoldOS hosts no plugin store.
- No release-age cool-down, no Team ID pinning, no signature check. The download is pinned by its hash at install.
- No root plugins, modules, rows, LaunchAgents or daemons. No in-process plugins. No plugin answers a need.
- No dashboard page, no status count, no skill text from a plugin.
- The GitHub download is not covered by a test (tests have no network). `link` is.

## Where the code is

- `crates/bold-proto/src/plugin.rs`: the reserved words, the environment names. `ident.rs`: the id, source and version rules.
- `crates/boldos-cli/src/plugin.rs`: the command, the manifest, the tree hash, the MCP tools.
- `crates/bold-helperd/src/plugins.rs`: the receipts, the trusted sources, when a call rises, the verify lines.
