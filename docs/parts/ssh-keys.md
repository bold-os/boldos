# SSH keys only (`ssh-keys`)

macOS lets a person log in over SSH with a password. With this module, Remote Login takes keys only. It is off until you
turn it on, and no Mac gets a red line for it before that.

```sh
boldos prefs set module.ssh-keys on            # BoldOS checks it from now on (red until the next line has run)
boldos module repair ssh-keys --deadline 10m   # turn password logins off; a person approves it
boldos confirm <txn>                           # the first command prints this line
boldos verify ssh-keys
```

**Run the confirm line in a new SSH login that you make with your key.** That login is the proof that a key works. With no
confirm before the deadline (5 minutes without `--deadline`), BoldOS turns password logins on again by itself.

`boldos setup` never makes this change. A setup is refused while the module is on and red: do the repair and the confirm
first.

## What it does

It writes one file, `/etc/ssh/sshd_config.d/000-boldos-keys-only.conf`, with `PasswordAuthentication no` and
`KbdInteractiveAuthentication no`. sshd keeps the first value it reads, in the order of the file names, so this file comes
before macOS's `100-macos.conf`. BoldOS changes no other file, and never `authorized_keys`.

- **`UsePAM` stays as macOS has it.** PAM still checks the account and opens the session of a key login. Its password
  prompt is the keyboard-interactive login, and that is off.
- **Nothing is restarted.** launchd starts one sshd for each connection, so the next login reads the file. Open sessions stay.
- **Tailscale SSH** is not sshd, so nothing changes there.
- **The unlock over SSH before macOS starts** (FileVault) takes a password only. This file has no effect there.

## When it refuses

It changes nothing, and says why, when:

- the owner of the install has no key that sshd takes in `~/.ssh/authorized_keys`: no file, only comments, a broken key, or
  a key type that sshd refuses. A line with options (`from=`, `command=`) does not count, because it may not give you a shell;
- sshd would refuse the file: it, `.ssh` or the home belongs to another user, or other users can write to it;
- sshd reads another keys file, or does not accept its own settings;
- one of your own files sets the value first. BoldOS names the files and leaves them.

A `Match` rule of yours that takes a password for some logins stays. `verify` names it (`match_rules`).

BoldOS does not search the log for an earlier key login. That search is slow, and the log is kept for a few days only. The
confirm in a new login proves more.

## Undo

First `boldos prefs set module.ssh-keys off`: it stops the check, and the file stays. Then
`sudo sh /Library/BoldOS/current/modules/ssh-keys/remove.sh` deletes the file. `boldos uninstall` deletes it too. Both leave it
when its text is not BoldOS's any more.

## Limits and not verified

- **It has not run on a real Mac.** The tests give files in a temp folder to macOS's own sshd parser (`sshd -G`). No real login,
  and no real dead-man of this module, was tried.
- BoldOS reads the settings with `sshd -G`, not with `-t` and `-T`. Those two fail when the host keys are not made yet.
- Not verified: whether a macOS upgrade keeps the file. When it does not, `verify` is red.
- `sshd -G` gives no answer when the settings have a `Match LocalPort` rule. BoldOS then refuses.

## Where the code is

`modules/ssh-keys/`, `modules/lib/sshd.sh` (shared with `security`), `tests/modules-ssh-keys.sh`.
