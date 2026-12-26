# Needs and preferences

A need is a job the owner wants this Mac to do, for example backup or remote access. A preference is one setting of
BoldOS that the owner can change. Both live in one owner file, `<state>/decisions.json`, together with the answers of
setup. This part says what an answer means, what a change does, and when a change is asked.

## How needs work

The list of needs and their tools is `catalog/needs.json` (schema: `docs/schemas/needs.json`). It is built into
`bold-helperd`. `boldos needs` prints it with the facts of this Mac. Each need has one answer and at most one tool:

- `ours`: BoldOS installs and runs the tool. The tool must be a catalogue app (`docs/parts/apps.md`).
- `yours`: the tool is the owner's own. BoldOS watches it and never changes it.
- `off`: nobody answers the need.

A tool can be `ours` only when its row names an `app`, and `yours` only when its row names a detector.

**Coding agents are never `ours`.** Claude Code, Codex and agent-deck update themselves. A pinned copy would fight
their own updates. So BoldOS detects them, and the answer is `yours`.

A detector is a `verify_only` module that runs as the owner (`docs/parts/modules.md`). The list names, for each tool,
the module and the check line that says the tool is there. A tool is detected when that line exists and its `got` is
not an "absent" word (`ABSENT` in `crates/bold-helperd/src/needs.rs`). A detector module that is not in the release,
or does not apply to the preset, gives one `detector` line with `got: "missing"`.

With no recorded answer, `boldos needs` shows a default (`source: "default"`): the first detected tool is `yours`;
else a tool whose catalogue app BoldOS installed is `ours`; else `off`.

### A swap: `boldos needs set <need> <answer> [tool]`

A swap runs as one job. It holds the single-flight lock, and the app's lock when the answer is `ours`.

1. Resolve the tool. `off` takes no tool. `yours` with no tool takes the first detected one. `ours` with no tool
   takes the first tool that has a catalogue app. A tool that cannot take the answer is refused (exit 64).
2. For `ours`: install the app when it is not installed.
3. Record the new answer in `decisions.json`.
4. Run the tool's check. For `yours`: the detector runs again, the tool must be detected, and none of its lines is
   red. For `ours`: the app has at least one verify line and none is red. `off` has no check.
5. A failed check puts the old answer back and removes an app that step 2 installed.

`data.outcome` says what happened: `same` (the need has this answer already, and the app of `ours` is installed),
`moved`, `rolled_back`, `partial` (the undo itself failed; see `undo_problems`) or `failed` (nothing changed). The last
three are exit 2.

A swap never stops or uninstalls the owner's own tool. A move away from `ours` does not remove the app: `next` names
`boldos app remove <app>`.

## How preferences work

The fixed preferences are the rows of `fixed()` in `crates/bold-helper-core/src/prefs.rs`. `boldos prefs` prints
each one with its value, its default, its allowed values or range, and one line of help. A preference has one of
three kinds:

- **A choice** from a closed list. The list is in order, from the value that asks most (or opens least) to the value
  that asks least.
- **A number of days.** It moves when a warning shows. It never changes what BoldOS asks.
- **`auto` or a number.** With `auto`, BoldOS works the value out from this Mac. The help line says how.

`cleanup.<class>` is a family of choice preferences: `ask` or `free` for each cleanup class. The class is a plain id.
The classes that are `free` by default are `CLEANUP_FREE` in `prefs.rs`. `docs/parts/disk.md` and
`docs/parts/secrets.md` use this family.

`backup.exclude-regenerable` is a choice too (`ask` or `free`, default `ask`): it decides whether
`boldos disk tm exclude` is asked (`docs/parts/disk.md`, "Time Machine").

`boldos prefs set <pref> <value>` takes one id-shaped word. A value equal to the default removes the key from the
file, so the file holds only the owner's choices. A preference whose default moves keeps its key: one that the
`personal` preset changes, and `apps.auto-upgrade`. So the owner's answer also holds under another preset.

### The ask level

The preference `ask` names an ask level: the kinds of change that a call by an agent must ask the owner about. The
levels and their categories are `ASK_LEVELS` and `ASK_DEFAULT` in `crates/bold-helper-core/src/policy.rs`. `boldos
prefs` prints them as `data.ask` (`{"level","asks"}`). A verb's tier stays the floor: a level only adds asks above it.

The ask level says which changes need a decision. A delegate (`docs/parts/helperd.md`, "Delegates") says who may make
the decision in the person's place. They are separate: a delegate's scope uses the same category names, but it does
not change what is asked, and the ask level does not change who may answer.

The word was "ask preset" before 2026-12-16. "Preset" now means only the server|shared starting sets. The values did
not change.

## When a change is asked ("relaxes")

`needs set` and `prefs set` are Tier 1 verbs. One call can rise to Tier 2, which needs a person
(`docs/parts/helperd.md`: exit 3, then an approval). The rule is floor rule 3: **a change that makes BoldOS ask less, or
open more, is itself asked.** Without this rule, an agent could first lower the bar and then walk over it.

- `needs set <need> off` rises when the need defends the Mac (`defends` in the list), unless it is already `off`.
- `prefs set` rises when the move relaxes (`relaxes()` in `prefs.rs`):
  - a choice: a move to a later value in its list (for example `cleanup.<class>` from `ask` to `free`);
  - `auto` or a number: a move toward more admission. `auto` differs from Mac to Mac, so it counts as the end of
    its range that asks (`auto_min` or `auto_as` in `prefs.rs`);
    `room.stop-disk-gb` rises both ways: a higher line is also a higher hard floor for the automatic cleanup, which
    then deletes sooner (`docs/parts/disk.md`);
  - days: never;
  - `disk.never-touch`: a path that goes out, or a new one that is a whole top-level or home folder.
- A change that narrows is free.

## What you can do

`boldos needs [need]`, `boldos needs set`, `boldos prefs [pref]`, `boldos prefs set`: see `boldos schema verbs`.
`boldos verify` adds one info line for each preference that differs from its default (module
`prefs`) and one for each recorded needs answer (module `needs`). The detail starts "your choice". Such a line is
never a failure.

## Files and state: `decisions.json`

`<state>/decisions.json` is root-owned (0644), one compact JSON line. Schema: `docs/schemas/decisions.json`. Only
helperd's verbs change it: `setup.apply`, `prefs.set`, `needs.set`.

```json
{"v":1,"at":"<ts>","preset":"server","filevault":"keep","name":null,"txn":"<txn>",
 "prefs":{"remote-login":"unmanaged","cleanup.vm-disk":"free"},
 "prefs_at":{"remote-login":"<ts>","cleanup.vm-disk":"<ts>"},
 "needs":{"backup":{"answer":"yours","tool":"time-machine","at":"<ts>"}}}
```

- The top-level keys are setup's. `setup.apply` keeps `prefs`, `prefs_at` and `needs` when it writes the file again
  (`prefs::carry`).
- `prefs` holds only values that differ from the default, and those whose default moves (above). Every value is a string.
- An empty `prefs` or `needs` member is dropped, so a rolled-back swap leaves the file as it was.
- **A damaged file** (not JSON) is never taken for an empty one. `prefs set`, `needs set`, `setup` and all disk work refuse
  and name the file; repair it, or move it away to start with none (`prefs::load`). A reader that only shows or follows a
  value takes the defaults, and helperd's log says so once (`prefs::read`).
- A module reads a setup answer with `decision_get <key>` and a preference with `pref_get <id>`
  (`modules/lib/common.sh`). Rust reads one with
  `prefs::value(&prefs::read(state), &spec)`.

## Limits and not verified

- `ours` exists for one tool only (the local-models tool). BoldOS does not install a backup tool, a remote-access
  tool or an agent.
- One ask level exists. Two verbs read it: `secret.grant` (`secret-reach`, `docs/parts/secrets.md`) and `plugin.trust`
  (`new-source`, `docs/parts/plugins.md`). No other category is wired into a verb's tier.
- Old top-level keys that modules read (`backup`, `home`, `qs`) stay. The needs answers do not replace them.

## Where the code is

- `catalog/needs.json`: the needs and tools.
- `crates/bold-helperd/src/needs.rs`: the list, the detectors, the swap, `rises`, the `prefs` verbs.
- `crates/bold-helper-core/src/prefs.rs`: the preferences, `relaxes`, the file.
- `crates/bold-helper-core/src/policy.rs`: the ask level.
- `modules/agents/`, `modules/backup/`, `modules/tailnet/`, `modules/tokens/`: the detector modules. The need
  `token-tracking` is detected by the owner's token store (`docs/parts/tokens.md`); it needs `module.tokens on`.
