# Keep: a command of yours that stays up

`boldos keep` runs one command of the owner and starts it again when it ends: an agent, a bot, a script. A catalogue app
has its own way (`docs/parts/apps.md`).

```sh
boldos keep add bot -- node bot.js --port 4000   # start it now, and at each login
boldos keep                                       # what is kept, and its state; red: exit 2
boldos keep stop bot                              # stopped, also after a restart
boldos keep start bot
boldos keep remove bot                            # the command stops, its file and its log are deleted
```

- It runs as you, in your login session. So it can use your login Keychain and it needs you to be logged in at the
  screen. On a Mac that nobody visits, set automatic login. `boldos keep` is not for root and not for `sudo`.
- `add` records the command with its full path, the folder you are in and your `PATH`. Run `add` where the command works.
- When the command ends, for any reason, it starts again after about 10 seconds.
- The command must stay in the foreground. One that puts itself in the background and exits is started again and again,
  and `stop` does not end the copies.
- The command may have 10240 files open. launchd's own default is 256. A command that was added before this limit gets it
  after `remove` and `add`.
- What the command prints is in `~/Library/Logs/BoldOS/keep-<name>.log`. Over 8 MB the log moves to `.log.1`.
- Do not put a key on the command line. Write `OPENAI_API_KEY=bold://openai` in an env file and use the vault:
  `boldos keep add bot -- boldos secret run --env-file "$PWD/.env" -- node bot.js` (`docs/parts/secrets.md`).

## The states

| State | Red | What it means |
|---|---|---|
| `running` | no | The command runs. |
| `starting` | no | It ended a moment ago, and launchd starts it again. |
| `needs login` | no | You are not logged in at the screen. It starts when you log in. |
| `stopped` | no | You stopped it. |
| `stopped, but it still runs`, `stopped, but launchd still starts it` | yes | The stop did not end it, or somebody started it with `launchctl`. Run `boldos keep stop` again. |
| `ends again and again` | yes | Three or more starts in 10 minutes, since the last `keep stop` and the last start of the Mac. The last lines of the log are shown. |
| `launchd cannot start it` | yes | Most often its folder is gone. The state names the folder. It starts when the folder is back. |
| `not loaded` | yes | launchd does not have it. Run `boldos keep start <name>`. |

`boldos verify`, run by you, has one line for each kept command (`keep/<name>`). The MCP tool `verify` has them too.

## How it works

Each command is one LaunchAgent, `~/Library/LaunchAgents/co.boldos.keep.<name>.plist` (mode 0600). That file is the only
record: it has the command, and `Disabled` when you stopped it. launchd does the work. helperd has no part in it. A small
`boldos keep cap` process beside each command holds the log under its limit. The uninstaller stops the commands and deletes
these files. It leaves the logs.

## Limits and not verified

- No schedule, no order between commands, no health check. "Running" means that the process is there. A signed-out agent
  still reads `running`.
- The memory guard and the lifeboat do not know that you keep the command. In an overload they treat it as any other
  process of yours, and they may end it. launchd starts it again.
- A verify that the dashboard or an update runs does not have the `keep` lines.
- A command that starts in `~/Desktop`, `~/Documents` or `~/Downloads` can need a permission that macOS asks on the screen.

## Where the code is

`crates/boldos-cli/src/keep.rs`; the plist shape, shared with the app agents, is `crates/bold-proto/src/launchagent.rs`.
