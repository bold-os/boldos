# Cover: a hidden screen while agents work (`boldos cover`)

Cover is a Mac app of the owner. It blacks out every display while agents go on using the Mac. The first touch, a theft sign, a
new monitor or a fault locks the Mac with macOS's own lock screen. **BoldOS does not ship Cover.** It reads Cover's state, passes
two orders, and tells a person about a lock that nobody asked for. The plan is `docs/plans/2026-12-26-cover.md`; its steps 1 and 2
are built, steps 3 and 4 are not decided.

```sh
boldos cover                      # the state, the reason, and whether an agent can use the screen
boldos cover up                   # cover every display now
boldos cover lock                 # lock now
boldos keep add cover-watch -- boldos cover watch --notify /path/to/send-me-a-message
```

## The rules

1. **No command uncovers or unlocks.** Only macOS's lock screen ends a cover.
2. Cover alone decides when to cover and when to lock. It works the same when BoldOS is stopped or not installed.
3. The commands run as the owner, never as root and never through helperd. They change no setting of macOS.
4. BoldOS calls the app's binary by its fixed path, `/Applications/Cover.app/Contents/MacOS/Cover`. It never uses `open`, because
   opening the app covers the screen.

## `boldos cover [--json]`

It is a read verb of the CLI and an MCP read tool (`cover`). It exits 0, also without the app, and 4 for root.

| Field | Meaning |
|---|---|
| `state` | Cover's own word (`off`, `starting`, `covered`, `locking`, `locked`, `refused`), or `not running`, `not installed`, `unknown` |
| `screen_usable` | `true`: an agent can use the screen. `false`: it cannot. `null`: BoldOS does not know |
| `macos_locked` | macOS's own lock state of this login (`ioreg`), because the owner can lock without Cover. `null`: macOS did not say |
| `reason`, `since`, `dry_run` | From Cover's status file, while the app runs |

`screen_usable` is `true` only when macOS reports no lock and Cover is `off`, `covered`, `refused`, not running or not installed.
(`refused`: a cover was asked for on a locked Mac. The word can stay in the file after the unlock, so macOS's state decides.) A state that
BoldOS does not know, or half a file, is `null`, never `true`. A status file counts only while the process that wrote it runs. A dry
run of Cover blacks out the displays, or the one that `--display` names, but it never locks. So only macOS's state counts then.

**For an agent:** ask before screen work. On `false`, do not wait in a loop: tell the owner. Send input to one app. Input for the
whole system counts as a person, and locks the Mac.

## `boldos cover up`, `boldos cover lock`

| Exit | Meaning |
|---|---|
| 0 | `up`: Cover itself reports `covered`, and macOS reports no lock. `lock`: macOS reports the lock. When macOS does not say, Cover's word counts |
| 2 | Cover did not answer, reports another state, or macOS still says the opposite after 3 seconds (Cover may hang) |
| 3 | Cover is not installed (`ask_user`) |
| 4 | You are root |
| 5 | `up`: Cover locked the Mac, or refused, in place of covering it. The reason is in the error |

They are commands, not MCP tools. An agent has the owner's user id, so it can run them. That can disturb the owner, but it shows
nothing to a stranger.

## `boldos cover watch --notify CMD...`

It looks at Cover's status file every 5 seconds. When the Mac has been `locked` for 60 seconds, it runs CMD once, with a title and a
text as its last two arguments. An unlock ends the case. BoldOS has no phone message of its own, so CMD is yours.

- **No message** for `asked`, for `touch: Touch ID button` (the owner locks that way), for a `theft sign` (Cover sends its own message
  at once), and for a dry run.
- **A lock with no reason in the file is told too.** When Cover crashes or hangs under a cover, its guard process locks the Mac, and
  the file does not say so. The watcher sees that the Mac was covered and is locked now. After a crash it looks for that lock
  for 30 seconds. A lock by the owner in that time is told too.
- `macOS locked by itself` is told in neutral words, because Cover cannot always see who did it: a press of the Touch ID button under
  a cover can read so. Then the owner gets one message about a lock of their own.
- CMD must exit 0 within 60 seconds. If not, it is tried again each minute, five times in all.
- The last lock that was told is in `~/Library/Application Support/BoldOS/cover/watch.json`, with the fact that
  the Mac is still in it, so a new start does not tell it again. When Cover's file
  then names a lock that is more than a minute later, it is another lock, and it is told. A new lock that came while no watcher
  ran, with no word from Cover, is not told.
  `BOLD_COVER_DIR` names another folder.
- It is no daemon of BoldOS. `boldos keep` holds it up, and its lines are in the log of `keep` (`docs/parts/keep.md`).

## Limits and not verified

- **It has not run with the real app.** The tests use made-up status files and a fake app. A real lock by a key, and one with the
  Touch ID button, are still to be seen on a Mac.
- The two keys of `ioreg` (`CGSSessionScreenIsLocked`, `kCGSSessionOnConsoleKey`) are not documented by Apple. The second one, and
  the line without a lock, were read on macOS 27.0. The key of a locked screen was not seen there.
- Not verified: that `boldos keep` stays up through a lock.
- A watcher that starts after the lock knows only what the file says. It sends no message when the file does not say `locked`.

## Where the code is

`crates/boldos-cli/src/cover.rs`.
