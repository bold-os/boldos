# Ports

`boldos ports` shows which program listens on which TCP port of this Mac. `boldos ports 3000` shows one port. It is tier 0:
it reads, it needs no approval, and an agent can call it (the MCP tool `ports`). It stops nothing and reserves nothing.

The code is `crates/bold-helperd/src/ports.rs` (whose a port is) and `crates/boldos-cli/src/ports.rs` (the table).

## What it shows

One entry for a program on a port:

- the port, the addresses, and if another Mac can reach it (`network`)
- the program, its pid, its user, its start time and its parent
- whose it is (`owner`): `app`, `leftover`, `boldos`, `other`, or `unknown`
- the folder it runs in and its git project, for the caller's own programs only

helperd reads the listeners as root, so other users' programs are in the list. Their folders are not: the command line reads
the folders itself, as the caller. The arguments of a program are never shown, because they can hold a secret.

`apps` in the JSON has each port of an installed app, with a `state`: `in_use` (the app has it), `free`, `taken` (another
program has it, named in `holder`), or `unknown` (the supervisor did not answer).

## Whose is a port?

A port is an app's when the process is one of the app's services, or was started by one: helperd follows the parent links up
to the pid that the supervisor has for the row. A port number or a program's name proves nothing.

A **leftover** runs the app's own binary but belongs to none of its services: an old copy that a stop did not reach. The
app's session agent in the owner's login is started by launchd, so there the binary's place is the proof.

## Where else it shows

- An app service that does not run is red in `verify`. If another program holds the app's port, the red line starts with
  `port 11434 is held by node (pid 4711, ...)`. A failed install, start or upgrade shows the same words.
- `boldos verify expose` has an info line `port_<app>_<port>` for a taken port, also when the app seems to run. It is
  never red: a red line could make a good update go back.

## Limits

- It is one look. A port can change hands just after it.
- TCP listeners only: no UDP and no Unix sockets.
- `tailscaled` on the tailnet address of an app's port is not a taken port. The exposure check looks at that.
- The app's port can be published by a VM engine. Its program is then not under the app's service, and shows as `taken`.
- A leftover is found only by its binary. A script that a shared `node` runs shows as `other`.
- Nothing hands out ports to dev servers and tests yet (`docs/roadmap.md`).
