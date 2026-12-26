# Door B: install BoldOS with an agent

Door B is the agent path. You send one plan. The person agrees and types one sudo line. You do the rest.
You may run on the target Mac, or on another computer with the Mac reached by SSH. The steps are the same.

## Steps

1. Get the pkg and check it before anything else.
   - `pkgutil --check-signature BoldOS-<version>.pkg` must show a Developer ID Installer signature.
   - `spctl -a -t install -vv BoldOS-<version>.pkg` must say `accepted` and `source=Notarized Developer ID`.
   - Never use `-allowUntrusted`. If a check fails, stop and tell the person.
   - `rejected` together with `source=Notarized Developer ID` means that this Mac opens only App Store apps. The person decides: System Settings > Privacy & Security > "Allow applications from" > "App Store & Known Developers". Then check again.
2. Read the Mac. These commands change nothing:
   - `uname -m` must say `arm64`, `sw_vers -productVersion` 26 or later, `df -g /` 15 GB free. When `/Library/BoldOS` exists, BoldOS is there already: stop.
   - `pmset -g custom` shows the sleep settings; a `Battery Power` part means a MacBook. `fdesetup status` shows FileVault. `stat -f %Su /dev/console` says `root` when nobody is logged in at the screen.
   - `defaults read /Library/Preferences/com.apple.SoftwareUpdate AutomaticallyInstallMacOSUpdates`: with `1`, macOS installs its updates and restarts the Mac by itself; with `0` it does not; an error means not set: then the person looks in System Settings > General > Software Update.
   - `scutil --get LocalHostName` shows the name now. `ls -d ~/.claude ~/.codex` shows which agents have a folder here.
3. Send the person ONE message: this plan, with your proposal for each choice. They say yes, or change it.
   - **What the package adds:** two hidden accounts, six background services, the BoldOS app and the `boldos` command. It changes no macOS setting. One service, the lifeboat, stops the largest process when the memory and the swap are full, also a process of the person.
   - **What the setup changes:** with `server` the Mac never sleeps (a MacBook: only on mains power and with the lid open; a closed lid is not supported), starts again after a power cut (a desktop Mac; not a virtual one), and has the name `<name>.local`. With `shared` (a Mac that a person also uses) it does not sleep on mains power, and the other two stay as they are. On both, the display sleeps after 10 minutes and Remote Login goes on: people can sign in over the network with an account of this Mac.
   - **Updates:** does this Mac install new BoldOS releases by itself (`update_auto`: `apply` or `off`)? Say also if macOS may restart this Mac for its own updates (step 2). BoldOS does not change that.
   - **MacBook only:** does it stay plugged in (`laptop_use`: `stationary`; BoldOS then tries to hold the charge near 80%, but no run on a real MacBook has shown that it works), or travel with the person (`portable`)?
   - **FileVault:** `keep`, `on` or `off`. BoldOS only records the choice. With FileVault on, the Mac waits for an unlock after a restart.
   - **Agents:** a short note tells Claude Code and Codex on this Mac about BoldOS (`agent_note`). An agent with no folder here gets no note until it is installed and `boldos skill install` runs again.
   - **What stays for the person:** the sudo line, a new approval passphrase, and later the steps on the screen: FileVault, auto-login, the Tailscale sign-in, macOS permission prompts.
   - **The way back:** `sudo boldos uninstall` removes BoldOS and puts the settings back. App data and logs stay.
4. Write `~/boldos-answers.json` with what they agreed to:
   `{"format":"boldos.answers/1","preset":"server","filevault":"keep","update_auto":"off","agent_note":true,"name":"lab"}`
   Add `laptop_use` on a MacBook. Leave out `name` when there is none. Put no secret in it. The setup checks the file before it changes a setting: an unknown key or a bad value ends with exit 64.
5. Print the one hand-off line and stop. Tell the person to run it in their own Terminal window (over SSH: their own `ssh -t`):

   `sudo /bin/sh -c 'installer -pkg ~/Downloads/BoldOS-<version>.pkg -target / && /usr/local/bin/boldos setup --answers ~/boldos-answers.json'`

   The Mac password goes to sudo, not to you. `boldos setup` shows the exact changes and asks `Apply? [y/N]`. It then asks the person for a new approval passphrase, two times, by hidden prompt. You never see it.
   When nobody is logged in at the screen (step 2), the installer must know the owner. Then this line comes first, with their user name:

   `sudo sh -c 'mkdir -p "/Library/Application Support/BoldOS" && echo USERNAME > "/Library/Application Support/BoldOS/install-owner"'`
6. Wait for the person to say it is done. Then poll with the full path: `/usr/local/bin/boldos status --json`, until
   `data.last_change.state` is `ready`. When it is not after 5 minutes, ask the person what the setup said last, and see "If
   the installer ran and the setup did not end". Then `/usr/local/bin/boldos verify --json`: one JSON object on each line. A line
   with `"ok":false` is red, and with a red line the exit code is 2.
   In the first 10 minutes after the Mac starts, a service can say `waiting`: the Mac is busy, and the service starts by itself. That line is not red. Check again until no service says it. No sudo is needed after step 5.
7. Steps that need a screen return exit 3 with `ask_user`. Hand each `run` line to the person. Do not try them yourself.
8. The install is done when `boldos verify --json` has no red line and no service says `waiting`. When a red line stays, give the person its `want`, `got` and `detail`,
   and say that BoldOS is installed and this point is open. Do not try to repair it with other tools. One line,
   `power-autorestart`, can stay red with `shared`: this Mac does not start by itself after a power cut.
9. Hand over:
   - If they agreed to the note, run `boldos skill install` on the Mac as the person, without sudo. It changes nothing when the setup did it already. Give the person any lines that it prints to paste.
   - Give the person the link from `boldos dashboard link`. It opens in a browser on that Mac only, one time; the output says until when.
   - Offer ONE first task that fits what they told you, and do it when they say yes. For an agent or a script that must stay up: `boldos keep add <name> -- <command>`, then `boldos keep`. For local models: `boldos app install ollama`.

## If the installer ran and the setup did not end

The person ran `sudo installer` alone, or the setup stopped half way. Do steps 3 to 5 with only `sudo /usr/local/bin/boldos setup --answers ~/boldos-answers.json`, or tell the person to finish in the dashboard.

## What you must not do

- Do not run `sudo` yourself. Do not ask for the Mac password.
- Do not run the installer for the person, and do not wrap the sudo line in a script that hides it.
- Do not change anything with `launchctl`, `pmset`, `defaults` or `dscl` to "help". `boldos` does it, with a snapshot and a check.
