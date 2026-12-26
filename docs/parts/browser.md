# A throwaway browser for one agent job (`boldos browser`)

Agents that test a web page need a browser. A person's own browser is the wrong one. It holds their logins, and on
macOS, starting it from a shell that has no Keychain access can silently delete the cookies of its real profile. So
`boldos browser run` starts a headless browser with an empty profile for one command, and removes it after. It runs
as the caller, never as root and never through helperd. BoldOS installs no browser.

```sh
boldos browser run -- node test.mjs   # in it: chromium.connectOverCDP(process.env.BOLD_BROWSER_URL)
```

A heavy job runs in a slot (`docs/parts/room.md`): `boldos slot run -- boldos browser run -- <command>`.

## How a run works: `boldos browser run [--timeout 30m] -- CMD...`

1. Find a browser. The run uses the first one it finds here, and says which:
   Playwright's Chromium in `~/Library/Caches/ms-playwright/chromium-<n>` (the newest `<n>`), then in
   `/Applications`: Google Chrome for Testing, Chromium, Google Chrome, Brave, Microsoft Edge. The builds made for
   automation come first, a person's daily browsers last.
2. Make an empty folder `boldos-browser-<pid>-<time>`, mode 0700, in the temp folder (`TMPDIR`), and record it.
3. Start the browser program itself (never through `open`), in its own process group, with exactly these flags:
   `--headless=new --user-data-dir=<that folder> --use-mock-keychain --password-store=basic --no-first-run
   --no-default-browser-check --remote-debugging-address=127.0.0.1 --remote-debugging-port=0
   --disable-crashpad-for-testing`
4. Read the port that the browser chose from `DevToolsActivePort` in the folder. The browser has 60 s for this, or
   `--timeout` when that is shorter.
5. Run CMD with `BOLD_BROWSER_URL=http://127.0.0.1:<port>` and `BOLD_BROWSER_WS_URL=ws://127.0.0.1:<port>/...`,
   in its own process group. `--timeout` (default 30 minutes) is the limit of CMD.
6. Stop both groups (TERM, then KILL after 10 s), delete that folder and remove the record. This also happens after a
   failure, a timeout, Ctrl-C, TERM or HUP.

Exit codes:

- The command's own code. 128 + n when signal n ended it or stopped the run.
- 124: `--timeout` stopped the command.
- 64: a usage error, or no browser found. Nothing ran.
- 4: `boldos browser` ran as root, or a management policy sets the browser's data folder. Nothing ran.
- 70: the browser did not start (its last lines are shown). Also: the command passed, but the folder was not deleted.

## The person's own profile

- The caller gives no profile and no browser flag. Any other option before `--` is refused.
- The profile is always the new folder, never a browser's folder under `~/Library/Application Support`.
- `--use-mock-keychain` and `--password-store=basic` keep the browser away from the Keychain.
- A management policy `UserDataDir` wins over `--user-data-dir`. When the managed preferences of the chosen browser
  name it, nothing starts.

## Who can reach the browser

The debugging port has no password. It listens on loopback only, but **every local process of every user on this Mac
can connect to it**. Whoever connects drives the browser, and the browser runs as you: it can open `file:` URLs, so
it can read your files. Do not use `boldos browser` on a Mac where you do not trust the other users. The port lives
only as long as the run.

## Leftovers: `boldos browser` and `boldos browser clean`

A `kill -9` of `boldos browser run` leaves the browser and its folder. The record of a run is one file, mode 0600, in
`~/Library/Application Support/BoldOS/browsers/`, locked while the run lives.

| State | Meaning |
|---|---|
| `running` | its `boldos browser run` still holds the record |
| `orphaned` | the run ended and did not clean up |
| `unknown` | the record is bad |

`boldos browser clean [--dry-run] [--json]` acts on `orphaned` entries only. It stops a process only when the pid and
the start time match the record. It deletes a folder only when the name, device and inode match. It never looks for a
process or a folder by name. When the browser is gone but processes of its group still run, it keeps the entry.

## Limits and not verified

- One real browser has run: Chrome for Testing 159 in a macOS 27.3 VM (2026-12-26). It answered on its DevTools port, and after
  the job its folder and its processes were gone. The tests use a fake browser script. The flags come from `t3os-doctor`
  (t3os, MIT) and from Chromium's source.
- The profile is in the folder, and small files are not. That Chrome run left `~/Library/Preferences/com.google.chrome.for.testing.plist`,
  a lock folder in the user's temp dir and a GPU cache in the user's cache dir. It left no crash folder in
  `~/Library/Application Support/Google` (`--disable-crashpad-for-testing`, `BREAKPAD_DUMP_LOCATION`). Brave and Edge may differ.
- The policy check reads `/Library/Managed Preferences` only. It was not tried on a managed Mac.
- Not tried from SSH, from a LaunchAgent or inside `sandbox-exec`.
- A process that leaves the browser's group or the command's group escapes the stop.
- A `kill -9` in the instant between the browser's start and its record leaves a browser that `clean` cannot prove.
  It deletes the folder and the record only.
- Only Playwright's default cache is read, not `PLAYWRIGHT_BROWSERS_PATH`.

## Where the code is

`crates/boldos-cli/src/browser.rs`. Shared with `sim run`: `job.rs` and `child.rs`. Tests:
`crates/boldos-cli/tests/browser.rs`.
