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

## 0.4.6

This update restarts BoldOS's own services. Your apps keep running, and the Mac does not restart.

low-battery: a MacBook warns your agents before it is empty, and goes to sleep at 5% when nobody uses it
- Why: a MacBook on a weak charger went from 100% to 1% in one night while macOS said "AC Power". No agent knew. BoldOS goes by
  the current of the battery. At 20% and 10% it tells each live agent-deck session, and at 5% it puts the Mac to
  sleep, but never while you use it: a key or the pointer in the last 5 minutes, or sound that plays
- Do: `boldos plan` and apply, if you want it. This update does not turn it on by itself; a new install has it. To change it:
  `boldos prefs set battery.sleep-at off`, or a number from 1 to 15. `boldos prefs set battery.low off` stops all of it
- Only when: the Mac has a battery, and BoldOS is installed for the whole Mac
- Restarts: nothing. In the sleep at 5% your apps wait until the Mac wakes
- Check: `boldos battery low --once` shows the charge, and what a session would be told

services: turn off Siri, Handoff, AirDrop or the reports to Apple
- Why: a Mac that works for agents may not need them. Each has its own switch, and `on` puts back what was there before
- Do: nothing, or for example `boldos prefs set services.siri off`, then `boldos plan` and apply. It works at once
- Restarts: nothing by itself. A switch that you change restarts Apple's small program for it: an AirDrop transfer that runs then stops
- Check: `boldos verify services` shows each one, on or off

compute: which of your Macs fits a job
- Why: a long test was once started on a laptop that travels. You write a short sheet for each Mac: what it is for and when it is
  free. `boldos compute` shows each sheet with what the Mac measures now, and `boldos compute where` names the Macs that fit a
  job, and why each other one does not. It only reads, over your own ssh
- Do: write the sheets, if you have more than one Mac (`docs/parts/compute.md`)
- Restarts: nothing
- Check: `boldos compute facts` shows this Mac's chip, memory and disks

cleanup: a folder that is in use is seen in more cases
- Why: a program under a path with a letter such as "é" was not seen as running, and an empty answer of macOS's process list
  counted as "nothing runs". Now both keep the folder
- Restarts: nothing
- Check: `boldos disk` answers as before

## 0.4.5

This update restarts BoldOS's own services. Your apps keep running, and the Mac does not restart.

agents: Claude Code and Codex get the BoldOS tools in each session
- Why: BoldOS had an MCP server, but nothing told the agents about it. `boldos skill install` now adds it, for each Claude
  account on the Mac too, and its tools say when to use them. They only read. After that, each BoldOS update brings
  the tools, the skill and the note up to date by itself
- Restarts: nothing
- Check: run `boldos skill install`, start a new Claude Code session, and ask which program holds port 8480

ports: see which program holds a port
- Why: when another program, or an old copy of an app, held an app's port, the app failed again and again and nothing said
  why. `boldos ports` now shows each port with its program, and a red app line names the program that holds its port
- Restarts: nothing
- Check: `boldos ports 8480` shows `bold-web`

services: a stop for memory does not count as a crash
- Why: when the lifeboat stopped the Mes hub to free memory and the hub ended at once, BoldOS took that for a crash. Five in
  10 minutes paused it. Now it waits until memory is free again, 15 minutes at most, and then starts
- Restarts: nothing

services: a full disk at the start does not start an old version of a changed service
- Why: BoldOS could not write its own copy of the changed settings, and started the service with the old ones. Now such a
  service, and what depends on it, waits until there is room
- Only when: the disk is full while BoldOS starts
- Restarts: nothing

spotlight: keep any folder out of the search
- Why: `boldos spotlight exclude` took only the places of the disk report. It now takes a folder in your home. It refuses
  macOS's own folders, a whole cloud drive, and what you set as never touched
- Do: `boldos spotlight exclude ~/code/build`. `boldos spotlight include ~/code/build` undoes it
- Restarts: nothing
- Check: System Settings > Spotlight > Search Privacy shows the folder

update: a rollback is final after 2 minutes, not 10
- Why: `boldos update rollback` switches in a few seconds, but BoldOS then watched it for 10 minutes and took no update.
  The old version ran on this Mac before, so 2 minutes are enough. An update keeps its 10 minutes
- Only when: you go back to 0.4.5 or later
- Restarts: nothing

uninstall: an app that ran in your session stops too
- Why: `sudo boldos uninstall` left a package app's program running in your login session (Mes: the iMessage part), and
  could say that files of an app's account were left when none were. The account then stayed
- Restarts: nothing

cover: `boldos cover`
- Why: agents see whether they can use the screen while the app Cover hides it, and you can get a message when the Mac was
  locked and nobody asked for it
- Only when: you have the app Cover. BoldOS does not ship it
- Restarts: nothing
- Check: `boldos cover`

## 0.4.4

This update restarts BoldOS's own services. Your apps keep running, and the Mac does not restart.

memory: a runaway process goes before a healthy BoldOS service
- Why: when memory and swap were about to run out, the lifeboat stopped a BoldOS service that held a lot of memory (Ollama
  with a loaded model), also when it did nothing and another program was the one that grew. The program that grew then took
  the freed memory too. Now a program, or a group of processes that belong together, goes first when it holds at least 1 GB
  and 10 % of the memory and grew fast for about 20 seconds. Its unsaved work is lost, as with each stop of the lifeboat
- Only when: swap is about to run out, and the BoldOS services hold a lot of memory but do not grow. This last resort is on
  from the install, also when the rest of the lifeboat only logs. It is off with the preset `personal` and after
  `boldos lifeboat disarm`
- Restarts: nothing
- Check: `boldos lifeboat` shows each stop with its reason

secrets and apps: no wait of 11 seconds for Spotlight
- Why: BoldOS keeps the vault and some app folders out of Time Machine. Each time, macOS made it wait for Spotlight: 1 to 2
  seconds, and 11 seconds where Spotlight is off. To add a secret and to install an app is now that much faster
- Restarts: nothing
- Check: `boldos verify` shows the `backup_exclude` lines of your apps in green

approvals: the id says what it is for
- Why: `sudo boldos approval ok a_0d723062` did not say what you approve. The line is now
  `sudo boldos approval ok disk-clean-caches_0d72`. It still shows the whole action and asks before it approves
- Restarts: nothing

checks: `boldos verify` many times in a row does not turn the watchdog red
- Why: a check every few seconds for a minute kept the watchdog from its own look, and `guard/sup` showed red on a healthy Mac
- Restarts: nothing
- Check: `boldos verify` has no red `guard/sup` line

disk report: no more "about -0 KB"
- Why: the line about build output said "-0 KB" when there was none
- Restarts: nothing

## 0.4.3

This update restarts BoldOS's own services. Your apps keep running, and the Mac does not restart. "Restarts" below says
what an item restarts besides that.

verify: a service that waits for its first start is not red
- Why: just after the Mac starts, BoldOS holds some services back while the Mac is busy, for 10 minutes at most. A healthy
  new install showed a red line for that time. The line now says `waiting`. A service that starts and fails is red, and so
  is one that still waits 11 minutes after the start of the Mac. An update is judged as before
- Restarts: nothing
- Check: `boldos verify` in the first minutes after a restart of a busy Mac shows `wait`, not `RED`

updates: no automatic update just after the Mac starts
- Why: on a busy Mac that just started, a healthy service can wait longer than the update's health check does. The update
  then went back, and the good release was marked bad on that Mac. An automatic update now waits until 11 minutes after the start.
  An update by hand can still go back in that time, but a release
  that went back only because a service still waited for its first start is no longer marked bad
- Restarts: nothing

disk rules: a folder that has nothing to do with your home folder is refused
- Why: a rule such as `"under":"/git/app"` was saved and protected nothing. Write `git/app`, `~/git/app` or the full path
- Do: run `boldos disk rubric`. If a saved rule has such a path, it still does nothing: set the rules again with the right
  path. BoldOS can ask for your approval, because a rule goes away
- Only when: you wrote your own disk rules
- Restarts: nothing
- Check: `boldos disk rubric` shows your folders

dashboard: "Signed out" only when it is true
- Why: when the dashboard did not answer, the page said "Signed out", but the session could stay open for up to 12 hours.
  Also, after two quick actions a table could show the older state, or hide the error of one of them
- Do: reload an open dashboard page, then sign in again. Until then it runs the old page
- Restarts: the dashboard
- Check: "Sign out" shows the sign-in page

dashboard: the first setup is easier
- Why: a new Mac opened on a long list of checks, and the installer did not say that setup needs an approval passphrase. The
  page asked for the passphrase also when none was set, and Safari offered to make one. It offered apps that this package
  cannot install. A red check stood somewhere in the long list
- Restarts: the dashboard
- Check: a new Mac opens on Setup. The home page names each red check under "Needs attention"

questions in Terminal: a key pressed too early is not the answer
- Why: an Enter during the install answered `Apply? [y/N]` with "no", and an early "y" approved before you read the question.
  A script that answers must now wait until the question shows
- Restarts: nothing

verify: a virtual Mac has no red line for the restart after a power cut
- Why: a virtual Mac does not have that setting, so `verify` could never be green there
- Only when: this Mac is a virtual machine
- Restarts: nothing
- Check: `boldos verify boot` shows `power-autorestart` as `not applicable`

MacBook: two texts say what is true
- Why: the texts did not say that a closed lid is not supported: a closed MacBook normally goes to sleep. They also promised
  to hold the charge at 80%, and no run on a real MacBook has shown that
- Only when: this Mac is a MacBook
- Restarts: nothing

disk report: it finds build output anywhere in your home folder, and it is faster
- Why: `boldos disk` looked for build output only in the usual code folders (`git`, `src`, `code` and a few more). On one Mac a
  target folder outside them held about 520 GiB, and the report did not name it. It also read one file at a time. Now it reads
  many files with one call and several folders at once
- Do: run `boldos disk`. The first report looks through the whole home folder, so it takes longest. It looks again every 7 days
- Restarts: nothing
- Check: `boldos disk` has a line about the sweep, and shows how much build output only the sweep found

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
