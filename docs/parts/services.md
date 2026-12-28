# Parts of macOS you can turn off (`services`)

Four parts of macOS, each with its own switch. Nothing changes until you turn one off.

| Switch | What stops | What stays |
|---|---|---|
| `services.siri` | Siri: it does not answer to its key or its name | Dictation |
| `services.handoff` | Handoff and the shared clipboard with your other devices | |
| `services.airdrop` | No device can send this Mac a file with AirDrop | Sending from this Mac |
| `services.reports` | Crash and usage reports to Apple and to app makers | The reports on this Mac |

```sh
boldos prefs set services.siri off     # or on
boldos plan                            # shows what changes
boldos apply --plan <id>               # a person approves it
boldos verify services
```

- **`on` puts back what was there before BoldOS**, not what macOS has on a new Mac. `boldos uninstall` does the same.
- **While a switch is off, BoldOS keeps it off**: a change in System Settings makes `verify` red, and the next apply turns it
  off again. Set the switch to `on` first. A value that you changed is then left as it is, also at the uninstall.
- **A switch works at once.** Apple's programs read their setting only when they start. So BoldOS ends the one behind the
  switch (`assistantd`, `useractivityd` or `sharingd`), and macOS starts it again. An AirDrop transfer that runs then stops.
- A change that does not work in full is undone in full. When your settings cannot be read, nothing changes and `verify` says
  `unknown`, not red. The uninstall then goes on, and keeps the earlier values and the module's receipt. It works while you are
  logged out. To put them back later, install BoldOS again and run `sudo boldos uninstall`. If your account is gone from the Mac, its
  earlier values go too. When the Mac cannot say if it is gone, they stay. A damaged settings file
  is left as it is: macOS would replace all of it at the first write.
- When a macOS update turns one on again, `boldos verify` is red. `boldos plan` and apply turn it off again.
- It changes the settings of the owner of the install, and of no other user. `services.reports` is for the whole Mac.
- No switch touches the keyboard, the mouse, screen sharing, the network or SSH.

## Why BoldOS does not stop the programs

A switch changes Apple's own setting. **It saves no memory: with Siri off, Siri's programs ran after a restart as before**
(VM, 27.3). Stopping them was the first plan, and macOS does not allow it while System Integrity Protection (SIP) is on. Tried on 2026-12-27 in a VM with macOS 27.3
(26C62) and SIP on, with 52 of macOS's own jobs (Siri, photo analysis, Home, News, games, suggestions, reports, updates,
Bluetooth, sound, AirPlay):

| Tried, as root | Result |
|---|---|
| `launchctl disable` | Accepted for all 52. **After a restart 47 were enabled again.** Four of the other five were not loaded at all; the fifth is `ReportCrash` |
| `launchctl bootout` | Refused: "Operation not permitted while System Integrity Protection is engaged". Only `ReportCrash` could go |
| `kill` of a disabled job | It ends. Bluetooth, sound, sharing, AirPlay, analytics and others were back within 15 seconds. Siri, photo analysis, Home and games were not back in that time |

Not known: if a job of the last group also stays away when something asks for it. If it does, BoldOS could hold those groups
down by doing it again after each start.

## Not offered, and why

- **Sound.** macOS starts its sound program again at once, and no setting of Apple's turns it off. Mute is not the same.
- **Bluetooth.** Its program comes back too. With SIP off it can be stopped, but then the sound program asks for it without end, and
  `launchd` used about 75% of a core (measured in a VM with macOS 26.6.2). Turning the radio off is another way. A VM has no real
  radio, so it needs a try on a real Mac. It must refuse when a Bluetooth keyboard or mouse is the only one, also one that sleeps.
- **Photo analysis, Home, News, Weather, Tips, games, suggestions.** We know no setting of Apple's that turns their programs off.
- **macOS updates.** BoldOS never touches that switch (`tests/no-macos-update.sh`).

## Limits

- Tried on 2026-12-27 in a VM with macOS 27.3 (26C62), SIP off, from an unsigned package: off, a restart, on, uninstall. The
  settings held over the restart, and came back to the owner's own earlier values. Also tried there: an owner who never logged in (it works), and a deleted one.
- Tried on 2026-12-27 on a real Mac (M6, macOS 27.3, SIP on), by what macOS's own log says, on and off, also after a restart:
  - Siri: every program that asks, the Dock and the listener for its name too, gets `Disabled`. With Siri on they get none.
  - AirDrop: `sharingd` does not start its receiver. With `Everyone` it does.
  - Handoff: `sharingd` does not scan for other devices (`scanForHandoff: NO`). With Handoff on it asks for the scan.
  - Without the end of those programs AirDrop went on: the running `sharingd` started its receiver with the setting on `Off`.
- **Not verified:** a second device (that Mac had no Apple account, so Handoff could not connect in any case), a spoken
  "Siri", its key, the sending of a report (they were off there before), and a macOS update.
- `reports` needs a second key: macOS drops `AutoSubmit` at a restart when `AutoSubmitVersion` is not there. BoldOS sets 18, as
  macOS 26.2 to 27.3 do, and leaves a higher number. If a later macOS wants more, `verify` goes red.

## Where the code is

`modules/services/`: `lib.sh` has the table of the settings. Test: `tests/modules-services.sh`.
