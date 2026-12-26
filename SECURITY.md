# Security

BoldOS runs as root on a Mac that can hold a person's Apple Account, messages and keys. This page says what it guards,
what it does not, and how to report a fault.

## Report a fault

Do not open a public issue for it. Use GitHub's private report ("Security", "Report a vulnerability").
Name the version (`boldos status`) and the steps. Do not send keys, logs with names in them, or another person's data.

A fault is, for example: a program that runs as the owner gets a tier 2 change with no approval, gets code to run as
root, or reads a secret with no grant; the updater takes a package that is not signed by the pinned team; a BoldOS
service listens beyond loopback with no exposure.

## Who can reach this Mac

What BoldOS itself opens. Your own programs, macOS sharing and your router are not in this table.

| Door | Opened by | Who can use it | Closed with |
|---|---|---|---|
| Dashboard, `127.0.0.1:8480` and `[::1]:8480` | the install | programs and browsers on this Mac, with a one-time sign-in link | the uninstall |
| Remote Login (SSH), port 22 | setup with the `server` or `shared` preset (`personal`: only after `boldos prefs set allow.boot on`) | anyone who can reach the Mac and has a key or a password that macOS takes | System Settings, Sharing |
| An app | nothing: it listens on loopback only | programs on this Mac | |
| A temporary browser, on loopback | `boldos browser run` | every user and program on this Mac, while the job runs | the end of the job |
| An app on your tailnet | `boldos expose tailnet <app>` | your tailnet, by its own rules | `boldos expose off <app>` |
| An app on your network | `boldos expose lan <app>`, after your approval | everyone on that network | `boldos expose off <app>` |

`boldos verify expose` is red when a BoldOS service listens beyond loopback and no exposure says so. `boldos verify security`
reports whether SSH takes passwords, and the macOS firewall. BoldOS does not change the firewall.

BoldOS sends no analytics. It asks boldos.co for the update feed about once a day.

## What an agent on this Mac can do

An agent that runs as you can do what you can do without a password: read your files, use your SSH keys and command-line
logins, reach your network, and add a program that starts at login. BoldOS does not stop that.

BoldOS puts a person in front of its own risky changes (tier 2, `docs/use.md`). These things weaken that:

- **The Accessibility right for `bold-prompt`.** It is off until you give it in System Settings. With it, any program that runs as
  you can press Allow on a macOS consent prompt through `boldos tcc press --grant`. Apple's sign-in prompt is left out.
- **Passwordless `sudo`.** Then the agent is root, and no approval means anything.
- **A terminal that the agent controls.** Run `sudo boldos approval ok` in your own window, and read what it shows.
- **A changed shell file.** A program that runs as you can put a false `sudo` in `~/.zshrc`. The dashboard, from a browser
  you trust, does not read that file.
- **A false BoldOS app or page.** A program of an admin user may be able to replace an app in `/Applications`. Type the
  passphrase only at `http://127.0.0.1:8480/`, and not while `boldos verify expose` is red. `sudo boldos approval ok` in
  your own Terminal window is the stronger way.
- **An older release.** `boldos update rollback` needs no approval, and BoldOS then waits for a person before it takes the
  newer release again. So an agent can hold this Mac on the release before.
- **The install itself.** An agent that installs BoldOS checks the package before you type the `sudo` line, and you trust it
  with that. To be sure, run `pkgutil --check-signature` yourself first.
- **A delegate.** Any program that runs as you can use its token (`docs/use.md`, "Let an agent decide").
- **The vault.** It keeps keys out of files and transcripts. It is no wall against a program that sets out to read one.

For a Mac that is only for agents: give it its own GitHub account, and do not sign in to your e-mail, bank or password
manager there.

## If the Mac is lost

From another device: remove it from your tailnet, delete its SSH keys where they are accepted, sign out its GitHub and
agent sessions, change each API key that was in the vault, and mark it as lost in Find My. With FileVault off, a person
who has the Mac can read its disk.
