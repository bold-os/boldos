# Low battery (`boldos battery low`)

A laptop that runs agents can go flat while macOS says "AC Power": the charger gives less than the Mac uses. On 2026-12-27 a
MacBook Pro fell from 100% to 1% in one night that way, and no agent knew. BoldOS goes by the current of the battery, so a weak charger counts
the same as no charger.

| Charge, while the battery falls | What BoldOS does |
|---|---|
| 20% | Tells every live agent-deck session: the charge, why it falls, and the time that is left |
| 10% | Tells them again: save now |
| 5% | Puts the Mac to sleep, when nobody is using it. In sleep even a weak charger fills the battery |

```sh
boldos battery                          # says so when the charger is too weak, and the minutes until it is empty
boldos battery low --once               # one look, and what a session would be told; it does nothing
boldos prefs set battery.sleep-at 8     # off, or 1 to 15 (default 5)
boldos prefs set battery.low off        # no warnings and no sleep
```

## The rules

- **It never puts the Mac to sleep while somebody is using it** (the owner, 2026-12-27): a key or the pointer in the last 5 minutes,
  or sound that plays, such as a film or a call. It looks every 20 seconds, and three looks in a row must find both
  quiet. If
  BoldOS cannot tell, it does not sleep. Then the battery can run empty, and macOS does what it always does at that point.
  Work over SSH or Screen Sharing is not proven to count.
- It is on for each laptop with the appliance profile. `modules/low-battery` puts one row in the root supervisor tree. A new
  install gets it; an older one shows it in its next `boldos plan`.
- It looks each minute, and every 20 seconds at 25% or less. Two looks in a row must see the battery fall: a charger can drop
  out for a few seconds.
- A line is told once. It counts again after the charge rose 3 points above it.
- The time left is the charge over the mean current of the last 6 looks. It changes with the load.
- **Who is told:** agent-deck sessions of the owner (Claude Code, Codex, Gemini, opencode, pi) that are `running`, `waiting` or
  `idle`. A plain shell is not: it would run the text. The message is queued, so a busy Claude reads it at its next step, and
  a half-typed prompt is left alone. Root runs `agent-deck` as the owner, never as root.
- **After a wake or a start** at 5% or less the Mac stays awake until one more percent is gone. That counts for each sleep, also
  one by the lid. For 35 seconds after a wake BoldOS does not look: the numbers of the battery can be old. A sleep that did not
  come is tried again.
- **A charger that was just put in** gets a second look before anything is done.
- **`pmset disablesleep`** (Cover uses it for a closed lid) stops this sleep too. BoldOS does not change that setting. It says so
  in the warning and in `boldos verify`.
- This is not the battery controller (`docs/parts/battery.md`), which never touches sleep.

## Limits and not verified

- **A program can stop the sleep.** While one holds macOS's `PreventSystemSleep` (`caffeinate -s`, on mains power, also behind a weak
  charger), macOS only turns the display off (M6, 27.3, 2026-12-27). BoldOS says so in its log and tries again every 20 seconds.
- A real sleep was seen on a Mac without a battery, with made-up charges (M6, 27.3, 2026-12-27). A real battery that falls to 5%
  was not tried.
- An agent that runs outside agent-deck is not told. Nor is a person: a message to a phone is not built.
- Only the default profile of agent-deck.

## Where the code is

`crates/boldos-cli/src/low_battery.rs`, `modules/low-battery/`, `tests/modules-low-battery.sh`.
