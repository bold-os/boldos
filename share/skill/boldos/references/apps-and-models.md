# Apps and models

The app catalogue is a fixed list in the release. `boldos app` shows it. You cannot add an app, and you cannot pass a URL or a path.

## Read

- `boldos app --json`: each app has `id`, `name`, `summary`, `installed`, `desired` (`started`, `stopped` or null).
- `boldos app <id> --json`: the definition, the pinned component, the receipt and the live state.

## Change

| Command | Tier | Notes |
|---|---|---|
| `boldos app install <id>` | 1 or 2 | A job. Downloads the pinned component, checks size, SHA-256 and signature, starts its services, then verifies. Exit 3 with an approval, before any download, for an app that may run a row in the owner's login session (Mes): the approval names that and the artifact's SHA-256. |
| `boldos app upgrade <id>` | 1 or 2 | A job. Moves an installed app to the catalogue's new pin, with the install's checks; keeps the data. Exit 3 with an approval when the new version asks for more (a secret, setting, privacy grant, the owner's session, VM slots, a port, a backup exclusion, a guest host port, a higher priority, a timer, an outbound kind); the approval binds that artifact's SHA-256, so another pin asks again. Exit 3 with `boldos secret add` when a secret is missing: nothing was stopped. A red new version is rolled back (exit 2). |
| `boldos app start <id>` / `app stop <id>` | 1 | A job. Sets the wanted state and starts or stops its services. |
| `boldos app remove <id> [--purge]` | 2 | Exit 3 first. Keeps the data unless `--purge`. Turns off the app's tailnet entry first. |
| `boldos model pull <name>` | 1 | Ollama only. `name[:tag]`. Can run for hours: use `job wait`. |
| `boldos expose tailnet <app>` | 1 | Serves the app's loopback port on the tailnet with `tailscale serve`. |
| `boldos expose lan <app>` | 2 | Exit 3 first. The app binds this Mac's private LAN address (`en0`, then `en1`), not every address. The catalogue must allow it. |
| `boldos expose off <app>` | 1 | Stops the tailnet or LAN exposure of that app. |

Every app listens on 127.0.0.1 only until a person approves `expose lan`. `expose tailnet` is the way to reach it from another device on the tailnet. One app has one exposure: run `expose off` before you change the door. If the Mac's address changes, `verify expose` shows `lan_<app>` red: run `expose lan` again. Tailscale must already be installed and signed in: BoldOS never installs it.

## After every change

1. `boldos job wait <job> --json` until the job ends.
2. `boldos verify apps --json` (or `verify expose`). A red line means it is not done. A line with `want: info` is never red: `sandbox.<row>` `differs`, `off`, `vm_launcher`, `deferred` or `none` says how the service's sandbox profile stands, and `sandbox.denials` counts what it recently blocked.
3. If `install` fails, the envelope says which check failed (`data.failed`) and whether the box was `restored`. Tell the person. Do not retry in a loop.

## Models

- Install `ollama` first (`boldos app install ollama`). Then `boldos model pull llama3.2:3b` (for example).
- A model name has lowercase letters, digits, `.`, `_`, `-` and at most one `:`. It never holds `/`.
- The models are stored under the app's data directory. Do not read or move them.
