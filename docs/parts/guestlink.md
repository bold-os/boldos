# The guest link (`bold-guestlink`)

A macOS guest VM is one process to the host. The host cannot see which process inside it runs away. The guest's own
lifeboat can see that, but it does not know how busy the host is. `bold-guestlink` joins the two. It is a small root
daemon inside the guest. The host sends it a **hint**. It answers with a **report**.

This page is the guest side. The host side (the guest as a unit, `helperd` and `guests.json`) is a separate lane
(`docs/plans/2026-12-18-guest-lifeboat.md`, sections 3 and 4).

Status: the guest side is built and tested on a dev Mac with a Unix socket. It was not run in a real guest, and its
vsock listener was not run at all (see "Limits and not verified").

## What it does

- It listens on vsock port **7484**. It serves only a peer whose CID is 2, the host. Any other peer is closed.
- It serves one connection at a time, and one exchange on each: the host sends one line, the daemon answers one line,
  and the connection closes. Each side has a 2 s deadline.
- The host's line is a `HostHint`. The daemon checks it, and writes it to the **hint file** that the guest lifeboat
  reads (`docs/parts/lifeboat.md`, "Guest mode and the host hint").
- The answer is a `GuestReport`, built from the lifeboat's own files and a process sample.
- It acts on one request: `shutdown`.

It is not the lifeboat. It kills nothing and demotes nothing. The lifeboat keeps no socket and starts no child
process, and that stays true.

## The two lines

Both are one JSON object on one line, version 1. The parser is `crates/bold-proto/src/guestlink.rs`. It refuses an
unknown key, a key that appears twice, a value outside its list and a line over its size limit.

**The hint** (host to guest, at most 4 KiB):

```json
{"v":1,"seq":17,"ts":1766080000,"host_level":"calm|busy|overloaded","host_mem":"normal|warn|critical",
 "priority":"background|normal|critical","request":"none|shed|shutdown"}
```

**The report** (guest to host, at most 16 KiB):

```json
{"v":1,"seq":17,"ts":1766080001,"guest_level":"normal|act|critical","avail_pct":41,"load1":1.9,"ncpu":2,
 "mode":"dry-run|armed","top":[{"name":"mds_stores","cpu_pct":180,"mb":420,"state":"demoted|none"}],
 "acted":[{"ts":1766079990,"ev":"demote|kill|lift","name":"mds_stores","reason":"cpu-stuck","dry":false}],
 "still_hot":true,"ack":{"seq":17,"request":"shutdown","result":"started|refused|none"}}
```

- `seq` is the hint's number, echoed. `ack` is in every report. Its `result` is `none` for a request other than
  `shutdown`.
- `guest_level`, `avail_pct` and `mode` come from the lifeboat's `status.json`. `avail_pct` is the lifeboat's
  emergency value.
- `top` holds at most 5 processes by CPU over the time between two samples (percent of one core). It has names only:
  never a path, an argument or a uid. A name is at most 64 printable ASCII bytes with no `/`. `state` is `demoted`
  when the process is in the background band. The daemon keeps its last sample, so an exchange needs no wait. The
  first one waits 300 ms.
- `acted` holds at most 5 events of the last 10 minutes from the tail of `lifeboat.jsonl`. In a dry-run guest the
  lifeboat logs `would-demote` and `would-kill`. They are reported as `demote` and `kill` with `dry` true. Nothing
  was done for them. `dry` is in every entry and the parser requires it (v1 has not shipped). `mode` is the mode now,
  so after arming, old entries with `dry` true stay in the list. `reason` is the lifeboat's rule name, cut to `[a-z0-9_-]`.
- `still_hot` is true when the guest really demoted something (`dry` false) in the last 60 s (two windows of 30 s, the lifeboat's default)
  and its load is still at or above `ncpu`.

## The shutdown

A VZ `requestStop()` is ignored by a guest (0 of 8 on a 25G83 guest). So the host asks the
guest to stop itself.

- A hint with `request: shutdown` and a `seq` that no earlier shutdown used: the answer says `started`, and after the
  answer is written the daemon runs `/sbin/shutdown -h +0`.
- The same `seq` again: `refused`. Another `seq`: `started` again.
- A hint older than 60 s by its `ts` is not written and never starts a shutdown, so a replayed old request does
  nothing. Its answer says `refused`.
- The `seq` that a shutdown used is kept in memory. A restart of the daemon forgets it, and a guest that restarts is
  a guest that was shut down.

## No report

When the lifeboat's files cannot be read, there is no answer: the connection closes. The reasons are no
`status.json`, a `status.json` that is not polled for 2 minutes, a file that is not safe (not a regular file, more
than one link, another owner, group or world write), a `level` or `mode` that is not in the list, or no `avail_pct`.
The host reads that as "no information". It is never read as "the guest is calm". The hint file is still written and
a shutdown request still runs. A hint file that cannot be written (a full disk) stops neither the answer nor a
shutdown.

## Commands

```sh
bold-guestlink daemon --state D --hint F          # what launchd runs, in the guest
bold-guestlink daemon --state D --hint F --test-unix SOCK --shutdown-cmd P   # tests: a Unix socket, a stand-in for shutdown
bold-guestlink send SOCKET HINT-FILE              # the host side: send a hint, print the report
```

`D` is the lifeboat's state folder. `F` is the hint file, the path in the lifeboat rules' `host` key. `send` talks
to a Unix socket. tart makes one for each vsock port (`vsock-7484.sock` in the VM's folder, `--vsock-socket 7484`).
It checks the hint file before it sends, and checks the report before it prints it. Exit 0: a report came back. Exit
3: the guest closed with no report. Exit 1: an error.

The hint file is written to a temp file in the same folder and renamed over the old one. Its mode is 0644. Its owner
is the daemon's uid, which is root in a guest, and that is the owner the lifeboat expects.

## Install in a guest

`scripts/guest/install-guest.sh` runs as root inside the guest:

```sh
sh install-guest.sh --bin-dir DIR --uid N [--policy FILE] [--host-hint PATH]
sh install-guest.sh --uninstall
```

- It puts `bold-lifeboat` and `bold-guestlink` in `/Library/BoldOS-guest/bin`.
- It writes two LaunchDaemons: `co.boldos.guest.lifeboat` and `co.boldos.guestlink`.
- It writes `/Library/BoldOS-guest/rules.json`: `mode` `dry-run`, `uids` `[N]` (the guest's login user, never 0),
  `"ballast": null`, `"guest": "yes"`, and the `host` path. It leaves out `last_resort`, so the guest takes the host
  default: armed. With `--policy` it adds
  `hints`, and gives the copied policy file to uid N.
- The uid tier starts in dry run. To arm it, edit `rules.json` on purpose. The last-resort tier (any uid) is armed.
- `--uninstall` sets dry run first, waits up to 60 s for the lifeboat to lift its demotions, boots out both jobs and
  removes only what the script wrote.
- `--no-load` writes the files and loads nothing, and it needs no root. `--root` and `--plist-dir` move the folders.

The embedded contract (`docs/parts/profiles.md`) covers the lifeboat part. Updates are the host's job: it replaces the
two binaries and restarts the two jobs.

## Where the code is

- `crates/bold-proto/src/guestlink.rs`: the two lines, their limits, and the staleness rule. Pure.
- `crates/bold-guestlink/src/`: `serve.rs` (one exchange, the atomic write, the shutdown), `report.rs` (the report from
  the lifeboat's files), `sample.rs` (`top`), `link.rs` (the sockets and the deadlines), `main.rs`.
- `crates/bold-guestlink/tests/exchange.rs`: the daemon against real files and a Unix socket.
- `crates/bold-lifeboat/src/host.rs`: the lifeboat's side of the hint file.
- `scripts/guest/install-guest.sh`.

## Limits and not verified

Limits:

- One exchange at a time. A slow peer holds the daemon for at most 2 s for the read, and 2 s for the write.
- The report has no memory of its own beyond the lifeboat's `avail_pct`. It does not say what the guest's swap does.
- A hint is the host's view at one moment. `host_level` is the host lifeboat's word, and a host that does not write it
  gives the guest no hint (the guest then acts as it always did).
- `still_hot` assumes the lifeboat's default window of 30 s. A guest rules file with another `runaway_window_s` is not
  read for it.
- The shutdown's `seq` is kept in memory only.
- Over vsock, the only check on the peer is its CID. The host decides which of its processes may reach the VM's
  vsock socket. On the host the socket is a file, and its mode is the access control.

Run in a real guest (two runs, 2026-12-18 and 2026-12-19, one macOS 26.6.2 guest, build 25G83, in tart on the
owner's Mac; one run each):

- `kern.hv_vmm_present` is 1 in the guest. `install-guest.sh` ran as root and both jobs loaded.
- The vsock listener works: `bold-guestlink send` through tart's `vsock-7484.sock` got a report in 0.35 s. The CID 2
  check, `bind` and tart's pass-through all worked.
- Under an `overloaded` hint the CPU ladder reached its kill early. Armed, it demoted a spinner, then killed it 30 s
  later.
- `request: shutdown` was acknowledged in 18 ms, and the guest powered off in about 8 s.
- The armed last-resort tier killed a memory filler (python3, 64 MB blocks) 102 s after it started, at swap used
  4525 MB, on the "VM volume fills" trigger. The guest stayed responsive: `tart exec` answered every 4 s or so. The
  level was normal 2 s after the kill.
- A test spinner must be outside the OS paths: `/usr/bin/yes` is on the wall.

Not verified:

- A shutdown request replayed with the same `seq` (expected `refused`).
- A hint older than 60 s by its `ts`, and `still_hot` true.
- `install-guest.sh --uninstall` as root in a guest.
- The default `cpu_spin` timings in a guest (the run used short test timings).
- Whether the last-resort tier spares a protected interpreter at `/usr/bin/python3` (the filler's real binary was
  the Command Line Tools Python, outside the OS paths).
- The kernel-table kills and the swap reserve in a guest.
- The `top` sample on a loaded host, and the report's size with 5 long names, are tested only as far as the size
  limit (`crates/bold-proto/src/guestlink.rs`): the longest legal report is far under 16 KiB.
