# BoldOS architecture: the map

This page is the map. It names each process, who it runs as, and where state lives. Each part has its own page in
`docs/parts/`.

## The rules that carry the design

1. **One engine, two doors.** The `.pkg` installs the engine and changes no OS setting. A person (Door A) or an
   agent (Door B) then runs the same `setup.apply` transaction.
2. **One root process takes input: `bold-helperd`.** It takes named verbs with ids and enums. No path, URL or
   shell string crosses the privilege boundary.
3. **No human account can write a BoldOS file.** Code is `root:wheel`. Services run as hidden role users. An agent
   in the owner's shell can call verbs and nothing else.
4. **Every change is a transaction:** plan, journal, snapshot, apply, verify, then commit or automatic rollback.
5. **Nothing is "ok" unless a check observed it.** Status comes from verify lines and supervisor verdicts. It is
   never a stored claim.
6. **Every object BoldOS creates has a receipt, written before the create.** Nothing is killed or deleted by name.
7. **Only the lifeboat kills.** Every other part may stop, hold or refuse, and never kills a process it does not own.

## Processes

| Process | Runs as | launchd label | What it does | Part |
|---|---|---|---|---|
| `bold-helperd` | root | `<ns>.helperd` | The verb API, transactions, the module runner, the registry writer, the update switch, approvals, the audit log. The only root code that parses input. | `helperd.md` |
| the supervisor (`bold-sup`) | `_boldsvc` | `<ns>.supd` | Runs every app and workload row on the vendored s6 stack. Holds the resource guard. | `supervisor.md`, `guard.md` |
| the root supervisor (`bold-sup`, tree `root`) | root | `<ns>.rootsupd` | Runs BoldOS's own root jobs only (the battery controller, the CPU ledger). No app can add a row to it. | `supervisor.md` |
| `bold-lifeboat` | root | `<ns>.lifeboat` | The last-resort memory and disk killer. Takes no input from the socket. | `lifeboat.md` |
| `bold-web` | `_boldweb` | `<ns>.web` | The dashboard, on loopback. Holds no privilege: it calls helperd. | `web.md` |
| `boldos` (CLI) | the caller | none | A thin client of the socket. Also `boldos mcp` for MCP hosts. | `docs/contract.md` |
| `BoldOS.app` | the person | none | Opens the dashboard, signed in. | `web.md` |
| `bold-canary` | `_boldsvc` | none (a health probe) | One real 1-token generation against the local model server. | `apps.md` |
| `bold-launch` | as started | none | The stable launcher in `/Library/BoldOS/bin/`. It execs the current release. | `update.md` |
| the dead-man, `survive-post` | root | loaded only when armed | Restore after a risky change when helperd is dead; verify again after a boot. | `helperd.md`, `modules.md` |

`<ns>` is the namespace, `co.boldos`. Names, labels and fixed paths have one Rust source,
`crates/bold-proto/src/paths.rs`, and one shell source, `scripts/release/pkg/names.sh`. A test compares them.

```
 person (browser)          agent or person (shell)
   | 127.0.0.1:8480           | boldos --json, boldos mcp
   v                          v
 bold-web (_boldweb)        boldos CLI (the caller)
        \                    /
         v                  v
   /var/run/boldos/helper.sock   root:_boldctl 0660; the peer uid decides the class
                 |
                 v
   bold-helperd (root): verbs, tiers, approvals, transactions, audit
        |                 |                         |
        v                 v                         v
   modules/*.sh     registry, receipts,       the supervisor (_boldsvc)
   plan/apply/      journal, decisions          -> one s6 service per row
   verify/remove    (root-owned files)          -> apps, timers, the canary

   bold-lifeboat (root): reads memory and disk, demotes, then kills. Independent of helperd.
```

## Who may do what

- The class of a caller comes from the peer uid of its connection: root, the install owner, or `_boldweb`. Any
  other uid is refused. helperd refuses the dashboard class any verb that is not on the dashboard surface.
- An agent in the owner's shell has the owner's uid. So the owner class proves nothing about a person.
- Tier 0 reads. Tier 1 changes with a snapshot, a verify and an automatic rollback. Tier 2 needs a person: root at
  a terminal, or the approval passphrase, or an approval that a person gave.
- helperd decides the tier. The skill, MCP labels and agent rules are hints only.

Detail: `docs/parts/helperd.md`.

## Role accounts

`postinstall` creates two hidden users, each with a receipt: `_boldsvc` (the supervisor and all workloads) and
`_boldweb` (the dashboard). BoldOS's own root jobs are not workloads: they run in the root supervisor tree, as root. The group `_boldctl` holds `_boldweb` and the install owner. It gates the helper socket
and gives read access to the logs. A workload (`_boldsvc`) is not in the group, so it cannot reach helperd.

## Where state lives

| Path | Owner | Holds |
|---|---|---|
| `/Library/BoldOS/releases/<version>/` | root:wheel | All first-party code, read-only |
| `/Library/BoldOS/current`, `previous`, `bin/` | root | Symlinks and the stable launchers |
| `/Library/BoldOS/components/` | root | Verified third-party binaries |
| `/Library/BoldOS/anchor/` | root | The update trust anchor |
| `/Library/Application Support/BoldOS/` | root | Settings, decisions, receipts, the registry, plans, approvals, jobs, the journal, the audit log, status, verify results, the lifeboat's rules and log |
| `/Library/Application Support/BoldOS/data/` | `_boldsvc` | Models and app data |
| `/var/boldos/` | `_boldsvc` | Supervisor state and service logs |
| `/var/boldos-web/` | `_boldweb` | Dashboard sessions |
| `/var/boldos-root/` | root:wheel | The root supervisor tree's state and logs. A sibling of `/var/boldos/`, because `_boldsvc` owns that one |
| `/var/boldos-apps/` | root:wheel | The apps supervisor tree's state and logs (`<ns>.appsupd`) |
| `/var/run/boldos/` | root:`_boldctl` | The helper socket and the slot directory |
| `/usr/local/bin/boldos` | root | A symlink to the launcher |

An agent never reads these paths. `boldos status --json` reports the state as one document.
Machine-written files are JSON. `module.toml` and the app manifests are TOML and are compiled to JSON at release.

## The parts

| Part | Page |
|---|---|
| helperd: classes, tiers, approvals, transactions, setup | `docs/parts/helperd.md` |
| The supervisor and the registry | `docs/parts/supervisor.md` |
| The resource guard | `docs/parts/guard.md` |
| The lifeboat | `docs/parts/lifeboat.md` |
| Admission before heavy work (`room`, `slot`) | `docs/parts/room.md` |
| Who holds which port (`ports`) | `docs/parts/ports.md` |
| What each Mac is for, and which one fits a job (`compute`) | `docs/parts/compute.md` |
| A command of the owner that stays up (`keep`) | `docs/parts/keep.md` |
| VM slots: the two macOS guests; the limits of OrbStack and Colima (`vm`) | `docs/parts/vm.md` |
| Modules and the survival test | `docs/parts/modules.md` |
| SSH logins with keys only (opt-in) | `docs/parts/ssh-keys.md` |
| Warn the agents at a low charge, and sleep at 5% (laptops; a row of the root supervisor tree) | `docs/parts/low-battery.md` |
| Parts of macOS that the owner turns off (`services`) | `docs/parts/services.md` |
| Watch for a lost network (off by default; a row of the root supervisor tree) | `docs/parts/net.md` |
| Needs and preferences | `docs/parts/needs.md` |
| Apps and models | `docs/parts/apps.md` |
| The row sandbox: a Seatbelt profile for each native app row | `docs/parts/sandbox.md` |
| Apple's sign-in pop-up: show it, answer it by hand, show the code once (`boldos apple signin`) | `docs/parts/signin.md` |
| The dashboard and exposure | `docs/parts/web.md` |
| Secrets (the vault) | `docs/parts/secrets.md` |
| Disk report, cleanup, Spotlight | `docs/parts/disk.md` |
| Throwaway simulators | `docs/parts/sim.md` |
| Test phones: USB iPhones kept ready and leased to jobs (`boldos device`) | `docs/parts/devices.md` |
| Cover: hide the screen while agents work (`boldos cover`; the app is the owner's) | `docs/parts/cover.md` |
| Token tracking (opt-in, as the owner) | `docs/parts/tokens.md` |
| Energy use and its cost (on by default; a sampler row, `bold-power`) | `docs/parts/energy.md` |
| Hold a plugged-in MacBook at a charge limit (a row of the root supervisor tree, `bold-power charge`) | `docs/parts/battery.md` |
| CPU ledger: what uses the CPU, every busy second charged (on by default; a row of the root supervisor tree, `bold-cpu`) | `docs/parts/cpu.md` |
| The lifeboat in a guest VM, with the host's hint (`bold-guestlink`) | `docs/parts/guestlink.md` |
| Logging and events | `docs/parts/logging.md` |
| Updates and releases | `docs/parts/update.md` |
| The installer and uninstall | `docs/parts/pkg.md` |
| Profiles (appliance, workstation) | `docs/parts/profiles.md` |

## Crates

| Crate | Holds |
|---|---|
| `boldos/` | The supervisor. No unsafe code (2026-12-20): `crates/bold-sys` is the only place `unsafe` may live (`docs/rust-quality.md`). |
| `crates/bold-proto` | The contract: verbs, exit codes, envelope, events, schemas. |
| `crates/bold-helperd`, `crates/bold-helper-core` | helperd and its pure core. |
| `crates/bold-lifeboat`, `crates/bold-lifeboat-contract` | The lifeboat and the rules it shares with its readers. |
| `crates/boldos-cli` | The `boldos` command and the MCP server. |
| `crates/bold-web`, `crates/boldos-app` | The dashboard and the app that opens it. |
| `crates/bold-cpu` | The CPU ledger: the `bold-cpu` daemon, with its storm posture, and its sample, report and since-boot commands; `boldos cpu` links it (`docs/parts/cpu.md`). |
| `crates/bold-guestlink` | The guest link daemon: the host's hint into a guest VM, the guest lifeboat's report back (`docs/parts/guestlink.md`). |
| `crates/bold-canary`, `crates/bold-launch`, `crates/bold-sys`, `crates/bold-fuzz` | The model probe, the launcher, the audited system calls, the fuzz targets. |
| `crates/bold-host` | What BoldOS asks macOS through its tools: the programs that run, the files and ports they hold. Another system gets a folder beside `macos/` (`docs/plans/2026-12-27-any-hardware.md`). |
| `vendor/s6`, `vendor/boldos-crates` | Pinned third-party code, so a build needs no network. |

## Limits

- BoldOS's own services need no login. `boldos keep` and an app's session part run only while the owner is logged in.
- If a person gives an agent root, BoldOS cannot defend the box.
- BoldOS Cloud is planned and not built.
