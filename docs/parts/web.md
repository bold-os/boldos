# Dashboard and network exposure

`bold-web` is the BoldOS dashboard: a small web server and one page. It shows the verified state of the Mac and lets
the owner run a fixed list of helper verbs from a browser on the Mac. It holds no privilege. It is a client of
`bold-helperd`, like the CLI. This part also covers exposure: how an app that listens on loopback becomes reachable
from the tailnet or the LAN. The two topics are separate. Exposure opens a door to an app, never to the dashboard.

## How the dashboard works

### The server

- `bold-web` runs as the role user `_boldweb`, from the LaunchDaemon `co.boldos.web`.
- It binds `127.0.0.1:8480` and `[::1]:8480`, and no other address (`Server::start` in `crates/bold-web/src/lib.rs`). The
  second one is there because `localhost` means `::1` first: a false page there could ask for the approval passphrase.
  `boldos verify expose` is red (`dashboard_port`) when any other program listens at that port.
- It is std-only Rust with its own strict HTTP/1.1 reader (`crates/bold-web/src/http.rs`). No web framework.
- One request per connection. One thread per connection, with a cap of 32. Over the cap, the answer is 503.
- Every byte it serves is embedded in the binary. No request path maps to a file on disk.
- Every answer carries the security headers in `SECURITY_HEADERS` (`http.rs`): a `default-src 'self'` content
  policy, no framing, no cache. It never sets a cookie and never sends a CORS header.
- A served request writes no log line. A refused or failed request writes one line: method, path, status. It never
  logs a header or a body.

### The checks on each request

The order is in `App::handle` (`crates/bold-web/src/api.rs`).

1. **Host.** The `Host` header must be `127.0.0.1:8480` or `localhost:8480`. Any other name gets 421. This stops DNS
   rebinding.
2. **Origin.** A `POST` must carry an `Origin` equal to `http://` plus that host. Else 403.
3. **Content type.** A `POST` must be `application/json`. Else 415.
4. **Session.** `/api/call` and `/api/logout` need a live session. Else 401.
5. **Verb list.** The verb must be on the dashboard's list. Else 403.
6. **Arguments.** The arguments must pass the verb table (`verb::validate_args`). Else 400.

Only then does `bold-web` call `bold-helperd`. It passes verb names, ids, enums and numbers. It never builds a path
or a command. The HTTP routes and bodies are in the help page `crates/bold-web/help/api.md`.

### Sign-in

The dashboard has two ways in. Both end in a one-time link that `bold-web` spends.

- **A link from the terminal.** `boldos dashboard link` prints a URL that works once and lives 15 minutes. Root and
  the owner may ask for one freely. The token is in the URL fragment (after `#`), so the browser never sends it in a
  request line.
- **The approval passphrase.** The sign-in screen takes the approval passphrase. `bold-web` sends it to
  `bold-helperd` with the verb `dashboard.link`. `bold-helperd` checks it under the same rate limit as a Tier 2
  call, then mints a link, which `bold-web` spends at once. `bold-web` keeps no copy of the passphrase.
- **The first claim.** At its first production start, `bold-helperd` mints one link that lives 24 hours. It writes
  the URL to `<state>/dashboard/first-claim.url`, readable by the group `_boldctl`. If that fails part way, the next
  start makes it.

How a link works (`crates/bold-helperd/src/dashboard.rs`, `crates/bold-web/src/session.rs`):

- The token is 32 random bytes as hex. `bold-helperd` stores only its SHA-256, in `<state>/dashboard/links/`.
- To spend a token, `bold-web` hashes it, reads the link file, and checks the expiry.
- Then it creates `spent/<sha256>` in its own home with an exclusive create. Two requests with one token cannot
  both win.

### Sessions

- No cookies. A cookie ignores the port, so an app UI on another loopback port would receive it.
- The session token is 32 random bytes as hex. The page keeps it in memory and sends it as
  `Authorization: Bearer <token>`.
- A reload or a closed tab ends the session in the browser. The owner signs in again.
- "Sign out" ends the session on the server. Without its yes the page says "Not signed out" and keeps the session for another try.
- On the server a session lasts 12 hours (`SESSION_TTL_MS`). `bold-web` keeps only the hash of the token, in
  `/var/boldos-web/sessions/`, mode 0600.

### What the dashboard may call

A verb is a dashboard verb when the verb table marks it so (`surfaces.web` in `crates/bold-proto/src/verb.rs`;
`boldos schema verbs` shows it). That is the only source. `bold-web` reads it (`dash_verb`), and helperd enforces
it: the web class gets exit 4 for any other verb. In short:

- The verbs that need a person on a terminal (`approval.ok` and the passphrase verbs) are never on it.
- `events` and `timeline` are not on it. The CLI reads those files.
- No `secret.*` verb is on it. A test keeps `secret.resolve` off, and `bold-helperd` refuses it to the web class.
- The `expose.*` verbs are not on it. Exposure is a CLI action.
- The lifeboat arm and disarm verbs are not on it.

`bold-helperd` sees the dashboard as the caller class `web`: a connection from the uid of `_boldweb`. A profile with
no dashboard has no web uid, and then no connection gets that class. The tiers apply to the web class as to any
caller (`crates/bold-helper-core/src/policy.rs`). A compromised `bold-web` can thus run reversible verbs on
catalogue ids. It gets no path and no shell.

### Approvals on the dashboard

A Tier 2 action needs a person. The dashboard has two paths.

- **The passphrase.** The page asks for the approval passphrase each time, in a hidden input. It sends it with the
  call. `bold-web` refuses a `passphrase` with a verb that only reads (Tier 0). `bold-helperd` can raise a
  reversible verb to Tier 2, and it checks the passphrase.
- **The terminal.** A Tier 2 call with no passphrase makes an approval. The page shows the command to run, for
  example `sudo boldos approval ok <id>`. The owner runs it in Terminal on the Mac, then retries the action on the page.

The Approvals screen lists the approvals that wait (`approval`) and the actions this page asked for, each with
both retry buttons. The passphrase never unlocks `approval.ok`, `approval.passphrase.set` or `approval.reset`. The owner
text is `crates/bold-web/help/approvals.md`. The approval model is in `docs/parts/helperd.md`.

### The page and the help pages

- The page is one TypeScript file, `crates/bold-web/ui/src/app.ts`, with no runtime library.
- Screens: sign-in, home, setup, services (with each row's log), apps, approvals, Apple sign-in
  (`docs/parts/signin.md`), update, disks. The `SCREENS` table
  in `app.ts` is the list.
- The home screen is the verify table: each check with the value it wants and the value it got.
- Text from `bold-helperd`, apps, logs and the catalogue is set as text, never as HTML.
- The home and update screens show what an offered release changes, the update screen above its Apply button
  (`docs/parts/update.md`, "Release notes").
- App UIs are not proxied or framed under the dashboard. The dashboard is one origin and serves only itself.
- A verb that helperd does not implement answers exit 70. The page then shows "Not built yet in this release".

The help pages are markdown files in `crates/bold-web/help/`: `start`, `approvals` and `api`. Each is served as
`/help/<name>` (HTML, from a small markdown subset in `assets.rs`) and `/help/<name>.md` (the markdown). `/llms.txt`
links to the markdown pages for an agent. To add a page, add the file and a row in `HELP`
(`crates/bold-web/src/assets.rs`).

### The UI build

- `scripts/web-ui.sh build` compiles `ui/src/app.ts` to `ui/dist/app.js` with the `typescript` version pinned in
  `crates/bold-web/ui/package.json`. It needs node and npm.
- `ui/dist/app.js` is committed. `cargo` embeds it, so a Rust build needs no node. The Mac that runs BoldOS needs
  no node.
- `scripts/web-ui.sh check` compiles to a temporary directory and compares. `scripts/ci.sh` runs it. Without node it
  prints a note and exits 0, unless `BOLD_REQUIRE_NODE=1`.
- After a change to `app.ts`: run `scripts/web-ui.sh build` and commit both files.

## How exposure works

Every app row binds `127.0.0.1`. An app has at most one exposure, with one receipt:
`<state>/receipts/expose-<app>.json`. The code is `crates/bold-helperd/src/expose.rs`.

### `boldos expose tailnet <app>` (Tier 1)

- `bold-helperd` runs `tailscale serve` for the app's first catalogue port. The tailnet then reaches the app over
  HTTPS at the Mac's tailnet name. The app still listens on loopback only.
- `bold-helperd` writes the receipt before the entry, and reads `tailscale serve status` back after it. A failed serve
  or read-back removes the entry again and answers exit 2. The receipt goes only when the status shows that the entry
  is gone; else it stays, and the answer names `boldos expose off <app>`.
- After a crash in between, the receipt is there: `boldos expose off` or `app.remove` closes the entry, and the same
  call again finishes it.
- When `tailscale serve status` does not answer before the change, nothing changes (exit 2).
- The same call again, while the receipt is there and the port is served, changes nothing and arms no guard
  (`already_exposed`).
- BoldOS never installs Tailscale. With no Tailscale CLI on the Mac, the call changes nothing and says so.
- **Who runs the Tailscale CLI.** Root runs it only when the CLI's real path, and every directory above it, is owned
  by root and writable by nobody else (`root_chain`). Otherwise the owner's uid runs it. With no owner uid, it does
  not run. An owner-writable CLI is thus never run as root.

### The guard on a tailnet session

A change that arrives over the tailnet can cut off the person who makes it. So such a call is guarded.

- The CLI reads `SSH_CONNECTION`. When the client address is a tailnet address, it adds `via: tailnet` to the call
  (`with_origin` in `crates/boldos-cli/src/main.rs`). `--via local` or `--via tailnet` overrides it.
- With `via: tailnet`, `bold-helperd` arms a dead-man before the first side effect. If it cannot arm, nothing
  changes.
- The answer says `awaiting_confirm` and gives the command: `boldos confirm <txn>`. The change keeps the
  single-flight lock until then.
- `boldos confirm <txn>` keeps the serve entry. Only the caller class that started the change may confirm it.
- With no confirm before the deadline, the serve entry is removed and the receipt is dropped. `bold-helperd` does
  this, or a root script from a one-shot LaunchDaemon when `bold-helperd` is dead.
- The deadline is 300 seconds by default (`DEFAULT_SECS` in `crates/bold-helper-core/src/deadman.rs`). `--deadline`
  sets it, from 30 to 3600 seconds.
- An armed guard that `bold-helperd` finds at its start fires at once.
- If the revert fails, the receipt stays and `boldos status` shows a degraded result with the next step.

`via` is a hint from the caller. A caller that hides it gives up the safety net for its own call only. Without
`via: tailnet` the change commits at once. The dead-man is the same one a risky module change uses: see
`docs/parts/helperd.md`.

### `boldos expose lan <app>` (Tier 2)

- The app itself listens on the Mac's LAN address. Tier 2 means a person approves it.
- Only an app whose catalogue entry has a `lan` block can do this (`docs/parts/apps.md`).
- The app binds one address: the private IPv4 address of `en0`, else `en1`. It never binds `0.0.0.0`. A wildcard
  bind would also listen on the tailnet, a VPN and a hotspot, which the owner did not approve.
- `bold-helperd` rewrites the app's registry fragment, reloads the supervisor (`bold-sup`), and restarts the app's
  rows. If a row does not come up, it puts the loopback fragment back.
- The receipt with the loopback fragment is written before the first row restarts, with `host` null until the change is
  over. After a crash in between, `verify` shows the app's LAN line red (`unfinished`), and `boldos expose off` or the
  same command again finishes it. The off of a LAN exposure writes the same null first.
  Until then its `held` names the rows that a person had stopped: they stay down, and every other row starts again.
- An app, or one row, that a person stopped stays stopped, for this and for the way back. So does a row that a person
  stops while the change waits for it to start. It uses the new address at its next start.
- There is no dead-man. A person approved the change at the keyboard.
- If DHCP moves the address, `boldos verify` shows the app's LAN line red. The same command again binds the new
  address.
- With no private address on `en0` or `en1`, nothing changes.

### `boldos expose off <app>` (Tier 1)

It removes the serve entry, or puts the loopback fragment back and restarts the rows, then removes the receipt. An
app with no receipt answers ok with `not_exposed`. With no Tailscale CLI on the Mac nothing serves the port, so the
off of a tailnet exposure removes only the receipt and says so in `note`. When a row does not come up on loopback (another program has the
port, for example), the app is off the LAN all the same and the receipt goes. The answer is exit 2 and names the row.

`app.remove` closes a tailnet exposure first. A LAN exposure goes with the app's rows, with no restart on loopback.

### Verify: the listener audit

`boldos verify expose` prints the `expose` lines (`verify_lines` in `expose.rs`).

- One line per receipt: is the serve entry there, or is the app listening on its LAN address.
- `listeners`: `bold-helperd` lists every TCP listener with `lsof`. A listener is BoldOS's when its user is a role
  user, its command starts with `bold`, or its port belongs to an installed app. A BoldOS listener on a non-loopback
  address with no receipt for its port is red.
- A tailnet receipt clears its port on any address. A LAN receipt clears its port only on its own address. A
  wildcard bind of a LAN-exposed port thus stays red.

## What you can do

Verb names and arguments: `boldos schema verbs`.

- `boldos dashboard link`: a one-time sign-in link.
- `boldos expose tailnet <app>`, `boldos expose lan <app>`, `boldos expose off <app>`. The form
  `boldos expose <app> tailnet|lan|off` is the same call.
- `boldos confirm <txn>`: keep a guarded change.
- `boldos verify expose`: the receipts and the listener audit.
- `boldos approval`, `sudo boldos approval ok <id>`: the terminal path of an approval.

## Files and state

| Path | Owner | Content |
|---|---|---|
| `/var/boldos-web/sessions/`, `spent/` | `_boldweb`, 0700 | Hashes of live sessions and of spent links |
| `/var/boldos-web/web.stdout`, `web.stderr` | `_boldweb` | The daemon's own output, capped (`docs/parts/logging.md`) |
| `<state>/dashboard/links/` | root, files 0644 | One file per unspent link: the hash, the kind, the expiry |
| `<state>/dashboard/first-claim.url` | root:`_boldctl`, 0640 | The first sign-in link |
| `<state>/receipts/expose-<app>.json` | root | One exposure of one app |
| `<state>/deadman/<txn>/` | root | An armed guard |

`<state>` is `/Library/Application Support/BoldOS`. The `bold-web` flags (`--port`, `--socket`, `--dir`, `--links`,
`--host`) are in `crates/bold-web/src/main.rs`. The plist is rendered by `scripts/release/pkg/plists.sh`.

## Limits and not verified

- The dashboard is not tested in a real browser on a real Mac. In a macOS 27.3 VM and a macOS 26.6 VM, 2026-12-26, a person's way ran in Safari
  with 0.4.2: sign-in through BoldOS.app, setup, plan, apply, home. The tests drive it over HTTP (`tests/e2e.rs`),
  and run the page script against a small fake page (`tests/dashboard.test.mts`).
- No built path serves the dashboard beyond loopback. `bold-web` always binds `127.0.0.1`. `boldos expose` takes an
  app id, and the dashboard is not an app.
- `bold-web` has a `--host` flag that adds an allowed Host name, meant for a tailnet name behind `tailscale serve`.
  The plist does not pass it, and no verb sets it. It is a hook, not a feature.
- While `bold-web` restarts (an update, for a second or two), another program can take its port. `verify` then shows it. A
  socket that launchd holds would close the gap; it is not built.
- The printed sign-in URL uses `127.0.0.1:8480`. It works only in a browser on the Mac itself, or through a port
  forward that the owner makes.
- Tailscale exposure is not run on a real Mac with Tailscale. The test Mac has none.
- Not verified: which Tailscale variants run before login, and whether `serve` works in each.
- An open-source `tailscaled` can refuse `serve` to the owner's uid until the owner sets the operator
  (`tailscale set --operator=<owner>`).
- `expose lan` was run on one Apple silicon Mac on macOS 27, with one app. The row listened on the LAN address only,
  and another LAN host reached it with no macOS prompt. Not run on macOS 26. Not run on Intel.
- The dashboard has no screen for exposure, secrets or the timeline. The survival state is a badge on the home
  screen, not a report screen.
- **Not built: a dashboard page that sets the approval passphrase.** The design says Door A needs no Terminal step
  (decision 6 in `docs/decisions.md`). Today the owner sets it in Terminal: `sudo boldos approval passphrase set`.

## Where the code is

- `crates/bold-web/src/`: `lib.rs` (the server), `http.rs` (the parser and the headers), `guard.rs` (Host and
  Origin), `session.rs` (links and sessions), `api.rs` (routes and `dash_verb`), `assets.rs` (embedded files, help).
- `crates/bold-web/ui/`: `src/app.ts`, `static/` (page, style, icons), `dist/app.js` (built, committed).
- `crates/bold-web/help/`: the help pages.
- `crates/bold-web/tests/e2e.rs`: the dashboard against a real `bold-helperd` in test mode.
- `tests/dashboard.test.mts`: the page script against a fake page and a fake server.
- `crates/bold-helperd/src/dashboard.rs`: `dashboard.link` and the first claim.
- `crates/bold-helperd/src/expose.rs`: the three expose verbs, the guard, the verify lines.
- `crates/bold-helper-core/src/deadman.rs`: the dead-man.
- `scripts/web-ui.sh`: the UI build and its check.

History: `docs/history/contract-v1-full.md` ("Dashboard", "Exposure"), `docs/history/architecture-v0.1.md`
(section 8).
