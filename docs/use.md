# Use BoldOS: the owner guide

This page is for the person who owns the Mac. It tells you how to install BoldOS, read its state, change it and
remove it. An AI agent reads the skill instead: `boldos skill`.

BoldOS is an alpha for a spare Mac. Read "Status" in `README.md` first.

## The idea in five lines

- You talk to BoldOS through one command, `boldos`, or through the dashboard. Both use the same engine.
- BoldOS never says "ok" from memory. `boldos verify` checks the real state each time.
- A change is a plan first. You read the plan, then you apply it. A failed check puts the old state back.
- A change that can hurt asks a person first. An agent cannot approve its own change, unless you name it a delegate.
- Your choice wins. BoldOS records a preference and shows it as "your choice", never as a failure.

## Install

You need an Apple silicon Mac. The floor is macOS 26, and nearly every real run so far was on macOS 27
(`docs/hardware.md`).

**Door A: the installer.**
1. Open the signed `BoldOS-<version>.pkg`. The installer changes no macOS setting.
2. Open BoldOS from Applications. The dashboard opens in your browser, signed in.
3. Choose the preset (`server`, `shared` or `personal`: the owner's own Mac), the FileVault choice (`on`, `off` or `keep`), a name, and if new
   BoldOS releases install by themselves. On a MacBook, also answer: does it stay plugged in (a server), or travel with you?
   Keep its lid open: BoldOS does not support a closed lid, and a closed MacBook normally goes to sleep.
4. Read the plan, then apply it. Apply needs the approval passphrase. Set it once in Terminal:
   `sudo boldos approval passphrase set`. The dashboard cannot set it.

**Door B: your agent.** Ask your coding agent to install BoldOS. It checks the pkg, asks you the same
questions, and gives you one `sudo` line to run in your own Terminal. The agent never sees your password.
The steps are in `boldos skill door-b` (`share/skill/boldos/references/door-b.md`).

BoldOS records the FileVault choice. It never turns FileVault on or off.
Which preset ran where is in `README.md`, "Status".

### Install with RigValet

RigValet sets up a new Mac and can install BoldOS from the public feed. It runs
`scripts/release/install-from-feed.sh` as root. You type the approval passphrase in RigValet's form. RigValet gives
it to `sudo boldos setup --answers <file> --passphrase-stdin` on stdin, never on the command line. On a fresh
Mac this sets the passphrase. A repeat after a failed step needs the same one. Later, change the passphrase with `sudo boldos approval passphrase set` in
Terminal.

The smallest answers file (`boldos schema answers` has every key):

```json
{"format":"boldos.answers/1","preset":"server","filevault":"keep"}
```

- `preset`: `server`, `shared` or `personal` (the owner's own Mac, or a Mac that already does a job: BoldOS changes no sleep, boot, name or login
  setting there, the lifeboat is in dry run and the memory ballast is 100 MB; `docs/parts/profiles.md`). For that from
  the first boot, write the preset before the pkg runs (`install-from-feed.sh --preset personal`).
- `filevault`: `on`, `off` or `keep`. BoldOS records the choice and never turns FileVault on or off.
- Optional: `update_auto` (`apply`: the Mac installs a new BoldOS release by itself; `off`: it waits for `boldos update
  apply`; without it, setup asks on a terminal, and with `--passphrase-stdin` a new Mac stays `off`), `agent_note`
  (`true`: tell Claude Code and Codex on this Mac about BoldOS, as `boldos skill install` does; `false`: do not; without
  it, setup asks on a terminal, and with `--passphrase-stdin` it writes nothing), `name` (the
  `<name>.local` label), `apps` (catalogue ids to install after setup) and, on a MacBook only,
  `laptop_use` (`stationary` if it stays plugged in as a server, `portable` if it travels with you; the same as
  `boldos prefs set laptop.use`).

The script prints one line per step. The steps and exit codes are in `docs/parts/update.md`, "First install from the
feed". It was not run on a real Mac.

## The commands you use

| You want to | Run |
|---|---|
| See the state | `boldos status` |
| Check that every claim is true now | `boldos verify` |
| See what BoldOS would change | `boldos plan` |
| Make the change | `boldos apply --plan <id>` |
| Open the dashboard | `boldos dashboard link` |
| See what happened | `boldos events --summary`, then `boldos events` |
| List and install apps | `boldos app`, `boldos app install <id>` |
| See and set what this Mac is for | `boldos needs`, `boldos prefs` |
| Check for a new release and read what it changes, then take it | `boldos update`, `boldos update apply` |
| Tell Claude Code and Codex about BoldOS and give them its MCP tools, or undo it | `boldos skill install`, `boldos skill remove` |
| Approve what waits for you | `boldos approval`, `sudo boldos approval ok <id>` |
| Let an agent approve for you | `sudo boldos approval delegate add <name>`, `sudo boldos approval delegate remove <name>` |
| Keep a command of yours running, also after a restart | `boldos keep add <name> -- <command>`, `boldos keep` |
| Let SSH take keys only, no passwords (off until you turn it on) | `boldos prefs set module.ssh-keys on`, then `boldos module repair ssh-keys` (`docs/parts/ssh-keys.md`) |
| Turn off Siri, Handoff, AirDrop or the reports to Apple | `boldos prefs set services.siri off` (or `handoff`, `airdrop`, `reports`), then `boldos plan` and apply (`docs/parts/services.md`) |
| See whether this Mac is online, and if not, whether its own link is broken | `boldos net run --once`; `boldos prefs set net.repair dry`, then `boldos plan` and apply, looks every two minutes and writes it down; a MacBook also needs `boldos prefs set laptop.use stationary` (`docs/parts/net.md`) |
| List and run plugins | `boldos plugin`, `boldos plugin <id>` |
| See the tokens and cost of your agents (opt-in: `boldos prefs set module.tokens on`) | `boldos tokens scan`, then `boldos tokens` |
| See how many watts and kWh this Mac uses, and what that costs (on by default) | `boldos energy` |
| See which app drew the energy, and any app that draws far over its usual (noted only, nothing is done about it) | `boldos energy apps`, `boldos energy apps --hours 168`; `boldos prefs set energy.hogs on` starts the noting |
| See the battery charge and why it charges or not (laptop only). BoldOS also tries to hold a plugged-in MacBook at 80%, but no run on a real MacBook has shown that it works (`docs/parts/battery.md`) | `boldos battery`, `boldos prefs set battery.limit 85` |
| Choose the charge at which a laptop goes to sleep (5%), or stop the warnings that agents get at 20% and 10% (on by default) | `boldos prefs set battery.sleep-at 8`, `boldos prefs set battery.low off` (`docs/parts/low-battery.md`) |
| See the consent prompts (TCC) that wait on the screen, who asked, how each was answered, and the programs TCC refuses (off by default) | `boldos tcc`, `boldos tcc --hours 72`, `boldos verify tcc`; `boldos prefs set tcc.watch on`, then `boldos plan` and apply, starts the watcher |
| Read a prompt on the screen (its text and buttons) and press one of its buttons from a shell | `boldos tcc screen`, then the `boldos tcc press ...` line it prints (a button that can give something away needs `--grant`); `bold-prompt` needs the Accessibility grant once |
| See Apple's pop-up "Your Apple Account is being used to sign in" on this Mac's screen, and answer it | `boldos apple signin`, then the `sudo boldos apple signin allow` or `deny` line it prints; or "Apple sign-in" on the dashboard (`docs/parts/signin.md`) |
| See which process, app or the kernel used the CPU, in the last day or the last days (on by default) | `boldos cpu`, `boldos cpu --days 7`, `boldos cpu since-boot`; `boldos prefs set cpu.ledger off` stops the recording |

Add `--json` to any command for JSON (`verify` and `events` print one object a line). `boldos --help` lists the local commands.

The naming rule: `boldos <noun>` shows, and `boldos <noun> <action>` acts. For example, `boldos app` lists the apps,
`boldos app ollama` shows one, and `boldos app install ollama` installs it. The loop words `plan`, `apply`, `verify`,
`confirm` and the commands `setup` and `uninstall` are the only words that act without a noun.
`boldos schema verbs` lists every verb with its tier.

## Read the state

- `boldos status` gives the preset, the state, the lock and the last change. It also says why the Mac last restarted, and
  which services are not running.
- `boldos verify` prints one line per check: what it wants and what it got. A red line is a real fault.
  A line marked `info` is a fact, never a fault. The `security` lines report what you turned off (SIP, the
  firewall, password SSH and others) as facts and your choice. Some show `[low]`: a state that is rarely a choice.
  None of them makes `verify` fail.
- `boldos events` shows what happened. `boldos events --summary` groups the events. `boldos timeline` shows boots
  and gaps in the `helperd` and `sup` streams; most of its design is not built (`docs/parts/logging.md`).
- `boldos logs <service>` reads the log of one service.

## Change the Mac

1. `boldos plan` shows each change: the value now and the value after. A plan goes stale when the facts change.
   Then run `boldos plan` again.
2. `boldos apply --plan <id>` runs it. A long change returns a job: `boldos job wait <job>`.
3. BoldOS takes a snapshot, applies, and runs the checks. A red check puts the old values back.
4. A step that only you can do (for example FileVault in System Settings) stays in the plan as `needs_human`.
   `verify` stays red until you do it.

## Approvals

Every action has a tier. The tier is the one risk scale of BoldOS. The MCP class and a module's `changes` are other
names for the same scale:

| Tier | What it does | Who may run it | MCP class | Module `changes` |
|---|---|---|---|---|
| 0 | Reads. Changes nothing. | Anyone who may use `boldos` | `read` | (verify and plan only) |
| 1 | Changes with a snapshot, a check and an automatic rollback | An agent may do it | `write` | `none` |
| 2 | Can disrupt or expose the Mac | It needs you | `destructive` | `setting` |

A Tier 2 action stops with exit 3 and tells you what to run. You have two ways to approve:

- In Terminal: `sudo boldos approval ok <id>`. macOS checks your password or Touch ID. Then you see what will be done, and
  you answer `y` or `n`. This is the stronger way.
- In the dashboard: type the approval passphrase. It is not your macOS password.

An approval is for one action and expires after 10 minutes. Then run the first command again.
Set the passphrase with `sudo boldos approval passphrase set`. Reset it with `sudo boldos approval reset`.

### Let an agent decide

You can let one agent approve in your place. You choose the agent, what it may approve, and until when.

1. Name the delegate: `sudo boldos approval delegate add ci --scope exposure,defences --until 8h`.
   - `--scope` is required. `--scope all` covers every Tier 2 decision, also a delete under the floor rules and every
     change that the ask level always asks about.
   - A category list covers only those kinds of change. The categories are the ask level's: `exposure`,
     `secret-reach`, `defences`, `restart`, `money` and `new-source`. A call that asks for another reason (for
     example `app remove`, `setup apply`, a Tier 2 module) needs `all`. No verb asks for `restart` or `money` yet,
     so these two cover nothing today.
   - Without `--until`, the delegate stays until you remove it.
2. BoldOS makes a random token and puts it in the vault as `delegate-ci`, granted to `agent:ci`. It keeps only a
   hash of the token. You never see it, and it is never in a command line.
3. Start the agent with the token in its environment:
   `BOLD_DELEGATE_TOKEN=bold://delegate-ci boldos secret run --as agent:ci -- <the agent's command>`.
4. The agent approves with `boldos approval ok <id>` (no `sudo`) or the MCP tool `approval_ok`. It may approve its
   own action. The audit log and the answer say `approved by delegate ci`, never you.
5. `boldos approval` and `boldos status` list the delegates: name, scope, until and last use. Never the token.
6. Remove one: `sudo boldos approval delegate remove ci`. `sudo boldos approval reset` removes every delegate too.
   A removed or expired token answers exit 3 with the normal `sudo` line.

A delegate can never add or remove a delegate, set or reset the passphrase, or uninstall BoldOS. These need you on
a terminal, so you always keep control of the delegation itself.

Be careful: the token is in the agent's environment, and it is in the vault, which any process that runs as you
can read through `boldos secret run`. So any program that runs as you can approve within the scope. A delegate is
as strong as the separation between the programs that run as you (`docs/parts/helperd.md`, "Delegates").

The ask level and a delegate are two different things. The ask level (`boldos prefs set ask <level>`) says which
changes need a decision. A delegate says who may make the decision. Neither one changes the other.

## Apps and models

- `boldos app` shows the catalogue. From the public package, only Ollama installs today. The
  catalogue also names Mes (it needs its own licence) and the models built into macOS.
- `boldos app install <id>` downloads a pinned, signed build and checks it. `boldos app start|stop <id>`.
- `boldos app upgrade <id>` moves an installed app to the version the catalogue pins now, keeps its data, and puts
  the old version back if the new one is not healthy. It asks you first when the new version wants more (a secret,
  a setting, a privacy grant, your login session, VM slots, a port).
- `boldos app remove <id>` keeps the app's data unless you add `--purge`. It asks you first.
- `boldos model pull <name>` pulls a model for Ollama.
- `boldos expose tailnet <app>` serves an app to your tailnet. `boldos expose lan <app>` opens it on your local
  network and asks you first. `boldos expose off <app>` closes it.

Detail: `docs/parts/apps.md`, `docs/parts/web.md`.

## Your own agent or script

`boldos keep add <name> -- <command>` starts a command and keeps it up: it starts again when it ends, and at each login.
Run it in the folder where the command works. `boldos keep` shows the state, and is red when the command ends again and
again. It needs you logged in at the screen, so set automatic login on a Mac that nobody visits.
Detail and limits: `docs/parts/keep.md`.

## Needs and preferences

A need is something you want from this Mac: a backup, remote access, local models, agents. Each need has one
answer: `ours` (BoldOS installs and runs the tool), `yours` (your own tool, which BoldOS only watches) or `off`.

- `boldos needs` shows each need, its answer and what BoldOS detected.
- `boldos needs set <need> <answer> [tool]` swaps the answer. A failed check puts the old answer back.
- `boldos prefs` shows your preferences with their defaults. `boldos prefs set <pref> <value>` changes one.
- A change that makes BoldOS ask less or open more is Tier 2.

Detail: `docs/parts/needs.md`.

## Keys for your agents

The vault holds API keys outside your user. An agent uses a key by its name and does not see the value.

- `boldos secret add <name>` asks for the value with a hidden prompt.
- `boldos secret` shows names and grants, never a value.
- `boldos secret run -- <command>` gives the command the keys it names as `bold://<name>`. The output is masked.
- `boldos secret scan` finds keys in `.env` files and shell files and offers to move them.

The vault keeps keys out of transcripts by accident. It does not stop an agent that sets out to read one.
Detail and limits: `docs/parts/secrets.md`.

## Plugins

A plugin is an app from another source that runs as you, never as root.

- `boldos plugin trust github:<owner>/<repo>` trusts a source. A new source is asked.
- `boldos plugin install github:<owner>/<repo>` installs its latest release. `boldos plugin <id>` runs it.
- `boldos plugin update [id]` updates. It is never automatic. An update that changes what the plugin declares is
  asked.
- A plugin whose files changed does not run until you update it.
- What a plugin declares is a label. It does not stop a plugin that sets out to do harm. Trust the source first.

Detail and the contract for plugin authors: `docs/parts/plugins.md`.

## Disk

- `boldos disk` shows what uses the disk, what is safe to delete, and why not when it is not.
- It also shows what grew since about a day and a week ago, the temp folders, what each virtual machine image frees,
  the size of each folder in your home folder, and how much of the used space it cannot explain. These parts are only
  shown: BoldOS never deletes them from there. A folder marked `denied` is one that macOS did not let BoldOS read.
- Once a day BoldOS makes this report by itself, so it can say what grew. It deletes nothing and sends nothing.
  `boldos prefs set disk.daily-report off` stops it.
- Virtual machines that are clones share space. Judge them as a group: one alone can free almost nothing.
- `boldos disk clean <class> --dry-run` shows what would go. Without `--dry-run` it deletes.
  Things that can be made again are free to clean. Things that cannot are asked first.
- `boldos spotlight exclude <place>` keeps Spotlight out of a place, or out of a folder in your home (`~/code/build`). It refuses
  macOS's own folders (`~/Documents`), a whole cloud drive, and what you set as never touched.
  `boldos spotlight include <place>` undoes it.
- `boldos disk tm exclude <place>` keeps Time Machine out of a place that can be made again. It is asked first,
  unless you set `boldos prefs set backup.exclude-regenerable free`. `boldos disk tm include <place>` undoes it.

Detail: `docs/parts/disk.md`.

## Heavy work

- `boldos room` says if a heavy job may start now.
- `boldos slot run -- <command>` waits for a free slot, then runs the command. Use it for builds, tests and model loads.
- `boldos sim run -- <command>` gives an iOS test its own simulator and deletes it after.
- `boldos browser run -- <command>` gives a web test a headless browser with an empty profile and deletes it after.

- `boldos ports` shows which program holds which port. `boldos ports 3000` shows one port.
- `boldos compute where --kind soak` says which of your Macs fits a job, and what excludes each other one. You write a short
  sheet for each Mac first.

Detail: `docs/parts/room.md`, `docs/parts/sim.md`, `docs/parts/browser.md`, `docs/parts/ports.md`,
`docs/parts/compute.md`.

## When the Mac is under pressure

- The resource guard limits and holds services before the Mac runs out of memory or disk (`docs/parts/guard.md`).
- The lifeboat is the last resort. Its last-resort tier is on after the install (not with `personal`): when swap is nearly
  full, it stops the largest process, also one of yours. BoldOS's own services go first when they hold much memory. It is the
  only part of BoldOS that kills (`docs/parts/lifeboat.md`).
- `boldos status` shows the lifeboat's mode and its recent kills.
- `boldos lifeboat arm` also turns on its milder tier, which acts earlier and only on BoldOS's own services. Arm asks you first.
- `boldos lifeboat disarm` makes both tiers log only. `arm` does not turn the last-resort tier on again.

## Updates

- `boldos update` reads the release feed. `boldos update apply` installs the new release.
- An update soaks: BoldOS watches the checks after the switch. A red check rolls the release back by itself.
- `boldos update rollback` goes back to the previous release.

Detail and limits: `docs/parts/update.md`.

## The survival test

`boldos survive pre` records the state before a restart. After the boot, BoldOS checks again with nobody logged in.
`boldos survive` shows the result. Detail: `docs/parts/modules.md`.

## Uninstall

Run `sudo boldos uninstall` in Terminal on the Mac itself. macOS asks you once to allow it.

- It restores the macOS settings that BoldOS changed. `--keep-settings` skips that.
- It keeps your data (models, app data, logs) and prints where the data is. `--purge` deletes the data too.
- `--dry-run` shows what it would do.

Detail and limits: `docs/parts/pkg.md`.

## A secret named like an action

A secret named like a secret action (`add`, `check`, `scan` and the others) is shown with `boldos secret --secret
<name>`, because `boldos secret <action>` runs the action.

## Where to read next

- How the parts fit: `docs/architecture.md`.
- One page per part: `docs/parts/`.
- The JSON shapes, for a script: `docs/contract.md`.
- Which hardware fits: `docs/hardware.md`.
