# Changelog

What each BoldOS release changes on a Mac that already runs it. Newest first, one section for each version.

The release puts its version's section into the signed update feed, so `boldos update` and the dashboard show it before
the update is applied. They show it as plain text: write plain words for the owner. `release.mts prepare` refuses a
version with no section, and a section of more than 16 KiB.

Each item:

```text
name: what changes, in a few words
- Why: what goes wrong without it, or what it gives the owner
- Do: the steps. Leave this out if there is nothing to do
- Only when: what must be true on the Mac. Leave this out if it is for every Mac
- Restarts: what closes or restarts, or "nothing"
- Check: a command and what it must show
```

<!-- The next version: add its section just below this line, as "## X.Y.Z". -->

## 0.4.2

This update restarts BoldOS's own services: the helper, the dashboard, the supervisors and the lifeboat. Your apps keep
running, and the Mac does not restart. "Restarts" below says what an item restarts besides that.

dashboard: no other program can answer in its name
- Why: BoldOS opened `http://localhost:8480/`. That name also means a second address, which the dashboard did not hold. A
  program on this Mac, also an agent, could show a false page there and take your approval passphrase. No case is known
- Do: with 0.4.1 or older, install this version. If a program on the Mac may have done it, run
  `sudo boldos approval passphrase set` for a new passphrase. The page is now at `http://127.0.0.1:8480/`
- Restarts: the dashboard. Open pages must sign in again
- Check: `boldos verify expose`

approval: you see the action before you approve it
- Why: `sudo boldos approval ok <id>` approved at once, so an agent could ask for one thing and describe another
- Do: read what it shows, then answer y. A script that approves with no terminal needs a delegate
- Restarts: nothing
- Check: the next `sudo boldos approval ok <id>` ends with a question

agents: Claude Code and Codex know that this Mac runs BoldOS
- Why: an agent that starts here was told nothing about it
- Do: `boldos skill install`, without sudo. It puts a short marked note in `~/.claude/CLAUDE.md` and
  `~/.codex/AGENTS.md`. `boldos skill remove` takes it out
- Restarts: nothing. A session that is open does not see the note
- Check: `~/.claude/CLAUDE.md` starts with `<!-- boldos:begin -->`

notes: an update says what it changes
- Why: the feed had the text, and BoldOS dropped it
- Restarts: nothing
- Check: when a release is offered, `boldos update` and the dashboard show its text

keep: a kept command may have 10240 open files
- Why: the macOS default is 256, which is little for an agent
- Do: for a command that you kept before, `boldos keep remove <name>`, then add it again
- Only when: you use `boldos keep`
- Restarts: that command
- Check: `boldos keep` shows it as `running`

ollama: it starts fast again
- Why: its sandbox closed the cache for GPU code, so each start prepared that code again: about 12 seconds on a fast Mac.
  When it takes more than 30 seconds, Ollama gives up and uses the CPU
- Do: `boldos app upgrade ollama`. A new install needs nothing
- Only when: Ollama is installed as a BoldOS app
- Restarts: Ollama
- Check: `boldos verify apps` has `sandbox.ollama` as `profile`

installer: it says when the disk is too full
- Why: with less than 15 GB free, it said only that an error occurred
- Restarts: nothing

browser: a temporary browser for one job
- Why: an agent that tests a page must not use your own browser profile
- Do: `boldos browser run -- <command>`
- Only when: a Chromium-type browser is installed. While the job runs, every user of this Mac can reach that browser
- Restarts: nothing
- Check: `boldos browser` lists nothing after the job

ssh-keys: Remote Login with keys only
- Why: with passwords on, anyone who reaches the Mac can guess
- Do: `boldos prefs set module.ssh-keys on`, `boldos module repair ssh-keys`, then, in a new SSH login with your
  key, the `boldos confirm` line that it printed. With no confirm, passwords work again
- Only when: you want it. It is off until you turn it on
- Restarts: nothing. Open sessions stay
- Check: `boldos verify ssh-keys` has `password_login` as `off`

net: BoldOS writes down when the network was lost
- Why: a Mac that nobody visits was away, and nothing said when
- Do: `boldos prefs set net.repair dry`, then a plan and apply. It writes down the repair it would do, and repairs nothing
- Only when: you want it. A MacBook also needs `boldos prefs set laptop.use stationary`. It then asks a page of Apple's every
  two minutes
- Restarts: the root supervisor reloads its list
- Check: `boldos net run --once`, and `boldos events --id 'net.*'`

uninstall: it closes the doors that BoldOS opened in other programs
- Why: an app opened with `boldos expose tailnet` left its Tailscale entry behind, and a Time Machine exclusion stayed too
- Restarts: nothing

## 0.4.1

This update restarts BoldOS's own services: the helper, the dashboard, the supervisors and the lifeboat. Your apps keep
running, and the Mac does not restart. "Restarts" below says what an item restarts besides that.

keep: a command of your own stays running
- Why: an agent, a bot or a script that ends stays down until somebody starts it again
- Do: `boldos keep add <name> -- <command>`. It runs as you and needs you logged in at the screen, so on a Mac that
  nobody visits, set automatic login
- Only when: you want it. Nothing is kept until you add it
- Restarts: a kept command, about 10 seconds after it ends and at each login
- Check: `boldos keep` shows it as `running`

restart-cause: status says why the Mac last restarted
- Why: after a restart at night you could not tell a power cut from a crash or a macOS update
- Restarts: nothing
- Check: `boldos status` has a line that starts with `last restart:` and says which services are not running

auto-update: setup asks about it, and an update waits for a busy app
- Why: an automatic update could cut an app's work in the middle
- Do: to have new BoldOS releases installed by themselves, `sudo boldos prefs set update.auto apply`. An automatic
  update waits while an app says that it is busy, 6 hours at most. Your own `boldos update apply` does not wait
- Restarts: nothing
- Check: `boldos verify` has the info lines `update/auto` and `apps/auto_upgrade`

monitors: the CPU ledger, the energy meter and the charge hold are in the plan
- Why: setup did not add them, so they did not run on a new install
- Do: `boldos plan`, then `boldos apply --plan <id>`
- Only when: an older release set up this Mac. The charge hold is only for a MacBook that stays plugged in
- Restarts: the supervisors reload their lists
- Check: a new `boldos plan` no longer shows a `row` that is `absent`

apple-signin: answer Apple's sign-in pop-up from another place
- Why: the pop-up waits on the Mac's screen, and on a Mac that nobody visits there is nobody to press Allow
- Do: `boldos apple signin` shows the pop-up, then `sudo boldos apple signin allow <id>` or `deny <id>`. Before the
  first use, give `bold-prompt` the Accessibility right that the command names. The dashboard can answer too, with the
  approval passphrase
- Only when: you sign in with your Apple account. macOS in English, not for a pop-up inside a VM. Not yet tried against
  a real Apple pop-up
- Restarts: nothing
- Check: `boldos apple signin` shows the pop-up that waits, or says that there is none

disk-growth: the disk report says what grew
- Why: a full disk gave no hint of what had filled it since last week
- Do: nothing. A report now runs once a day. It deletes nothing and sends nothing. To stop it,
  `boldos prefs set disk.daily-report off`
- Restarts: nothing
- Check: a day after the update, `boldos disk` shows what grew, the size of each home folder and the space it cannot
  explain

cleanup: no automatic pass runs a package manager's prune
- Why: a `brew`, `go`, `uv`, `pnpm` or `tart` prune that ran by itself could remove things you still wanted
- Do: `go`, `uv` and `tart` run when you name one and approve: `boldos disk clean caches --place <place>`. BoldOS only
  shows `brew` and `pnpm`. Some preference changes that let BoldOS delete more now ask you first
- Restarts: nothing
- Check: `boldos disk proposals` shows these prunes as `propose`

stays-stopped: what you stopped stays stopped
- Why: an app upgrade, a rollback, a move, a network change or a supervisor check could start an app again
- Restarts: nothing
- Check: after `boldos app stop <id>`, `boldos app` shows `desired` as `stopped`, also after the next upgrade

dashboard: says when an action got no answer
- Why: a cut connection, an apps table that did not change and a sign-in link that did nothing looked like a dead button
- Restarts: the dashboard, as in each update
- Check: open BoldOS from Applications

tailscale-key: warns before this Mac's Tailscale key expires
- Why: after the key expires the Mac leaves your tailnet, and you cannot reach it
- Do: when it warns, sign in to Tailscale again, or turn key expiry off for this Mac in the admin console
- Only when: this Mac uses Tailscale
- Restarts: nothing
- Check: `boldos verify tailnet` has the line `tailnet/key_expiry`

secrets: no output is lost without a word, and more keys are hidden
- Why: `secret run` and `secret redact` could drop output with no error, and some kinds of key passed through
- Restarts: nothing
- Check: `boldos secret scan <folder>` names each file that it did not read

setup: fails early, and does not take a ready Mac back
- Why: setup could end as done while no service could start, a refused setup on a ready Mac asked for all decisions
  again, and an install after a cut uninstall did not make everything again
- Restarts: nothing
- Check: `boldos status` shows the state `ready`
