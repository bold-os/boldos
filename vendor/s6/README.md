# vendor/s6: skarnet supervision stack, pinned and patched

The supervisor keeps each service with s6 rather than with a keeper of its own. This directory vendors s6, so the build
does not trust the network.

| Package | Version | License | sha256 (also Homebrew's pin) |
|---|---|---|---|
| skalibs | 2.16.0.0 | ISC | `90a3deda…41269aa` |
| execline | 2.10.0.0 | ISC | `561be2ce…66dbab` |
| s6 | 2.15.1.1 | ISC | `62080839…90c05931` |

Full hashes in `SHA256SUMS`; the license texts are `src/*.COPYING` (ISC: keep the notice).
The tarballs were fetched from skarnet.org on 2026-11-03 and matched Homebrew's recorded
checksums for the same versions, a second independent source.

Build: `vendor/s6/build.sh [OUT]` → static skalibs, 117 binaries, ~80–95 KB each, linked
only against `libSystem`. Needs the Xcode CLT (`gcc`, `/usr/bin/make` 3.81). No network.

The programs are built for the oldest macOS the pkg takes (`MIN_MACOS_MAJOR` in `scripts/release/pkg/names.sh`), in two
halves that are both needed. `MACOSX_DEPLOYMENT_TARGET` sets the minimum. `-Werror=unguarded-availability-new` makes
skalibs' `configure` answer "no" for a function that is newer: with the first half alone it still finds `pipe2` (macOS
27), links it as a weak symbol, and the program calls address 0 on macOS 26. With both, `sysdeps.h` has no
`SKALIBS_HASPIPE2`, and skalibs uses `pipe()` and then sets the flags. `tests/min-macos.sh --s6` checks the result.

## Upgrade gate: `vendor/s6/qualify.sh`

Any version bump of skalibs, execline or s6, and any change to `patches/` (including dropping
the iopause patch), must pass `vendor/s6/qualify.sh` before it ships. It builds the candidate
with `build.sh` into a temp dir, never into `vendor/s6/out`,
and exits non-zero on any failure. Flags: `--soak MIN` (off by default), `--keep` (keep the
temp dir), `--no-integration`. Ports 18811-18814; stage 8 waits for integration.sh's 18701-18706.

| # | Stage | What must hold |
|---|---|---|
| 1 | hashes + backend | `SHA256SUMS` verifies; the built skalibs' iopause backend is reported (`select` on macOS) |
| 2 | iopause harness (`qualify/iopause_harness.c`) | a readable pipe has no `IOPAUSE_EXCEPT` bit (#10); a hangup is still readable, then EOF |
| 3 | crash/kill storms | 24 `kill -9`s of 2 services, one `kill -9` of s6-svscan, a new svscan over the orphans: every kill restarts, never 2 copies, 1 s6-supervise each |
| 4 | fdholder | 4 `s6-svc -r` under `qualify/qhelper.c load` through s6-fdholder: 0 `ECONNREFUSED` |
| 5 | s6-log | 20 MB through `n3 s100000` stays <= 450 KB; on a full 4 MB `hdiutil` image s6-log keeps its pid, the service serves, logging resumes after space returns |
| 6 | soak (`--soak MIN`) | restart every 2 s + crash every 6 s; RSS per minute; fails on >25 % and >1 MB growth after warm-up |
| 7 | negative control | the harness fails on a simulated #10 backend; the UNPATCHED build (`S6_SKIP_PATCHES=1 build.sh`) fails stage 2 and its s6-svscan dies. If a control passes, the gate is blind and fails. With the patch dropped, the stock build must pass instead |
| 8 | boldos integration | `boldos/tests/integration.sh` with the release `bold-sup` on the candidate s6 (`BOLD_TEST_S6_BIN`) |

First full run, 2026-11-03 (an Apple silicon Mac, Darwin 27, skalibs 2.16.0.0 + patch, s6 2.15.1.1): **PASS in 261 s**.

| # | Result | Time | Notes |
|---|---|---|---|
| 1 | PASS | 25 s | backend=select, sysdeps `ppoll: no` |
| 2 | PASS | 1 s | revents=0x1 (POLLIN) on every case |
| 3 | PASS | 37 s | 24/24 restarts, 0 duplicate sightings |
| 4 | PASS | 14 s | 45,360 ok, 0 refused, 1 `ECONNRESET` |
| 5 | PASS | 18 s | 332 KB, 3 archives; full disk: s6-log pid unchanged |
| 6 | SKIP | — | off by default |
| 7 | PASS | 10 s | unpatched harness exit 1 (revents=0x11, POLLIN\|POLLHUP); unpatched svscan died ("executing into .s6-svscan/crash"); patched svscan alive |
| 8 | PASS | 156 s | 48 passed, 0 failed |

Rerun after rebasing onto boldos step 4 (TCC disclaim; integration.sh now has 53 cases):
**PASS in 208 s** with no port wait. Stage 8 took 109 s, 53 passed, 0 failed. Stage 4: 43,896 ok, 0 failed.

Second run, same day, `--soak 3 --no-integration`: **PASS in 281 s**. Stage 7 now also includes
the simulated-#10 self-test (exit 1, as required). Soak: 89 restarts and 29 crashes in 3 min. RSS in KB
(svscan / supervise sum / s6-log sum / fdholderd): minute 0 `1808 / 8576 / 3440 / 1904`, end
`1792 / 8624 / 3456 / 2112`. No growth after warm-up. A 3-minute soak is a smoke test of the
stage. Run `--soak 60` for a real leak check (the 60-minute soak below was done by hand before
this gate existed).

**What step 3 uses (2026-11-03).** The Rust Bold (`boldos/`) does NOT run `s6-svscan`: Bold spawns,
reaps and adopts the supervisors itself. It uses `s6-supervise`, `s6-log`, the supervise
control/status files and `s6-fdholder-*` only.

## Local patch: `patches/skalibs-iopause-select-pollin.patch` (required on macOS)

**Without it, `s6-svscan` dies on macOS the first time any child exits or any control
command arrives.** Reproduced 2026-11-03 on Darwin 27 / s6 2.15.1.1 / skalibs 2.16.0.0, and
upstream HEAD still had both lines that day.

- On `__APPLE__`, skalibs picks the `select()` backend for `iopause` (`iopause.c`).
- That backend reports a readable fd as `revents |= IOPAUSE_READ`, and
  `IOPAUSE_READ = POLLIN|POLLHUP`.
- `s6-svscan.c:791` panics when `revents & IOPAUSE_EXCEPT`, and
  `IOPAUSE_EXCEPT = POLLERR|POLLHUP|POLLNVAL`. `POLLHUP` is in both, so every readable fd
  (the self-pipe after `SIGCHLD`, the control FIFO) looks like an exception.
- svscan then logs `unable to check internal pipes: Input/output error`, tries to exec
  `.s6-svscan/crash`, and exits. The supervisors it started keep running.
- Linux uses `ppoll` and reports the kernel's real `revents`, so the bug never shows there.

The patch reports `POLLIN` only from the select backend. `select()` cannot see a hangup
anyway (EOF shows up as a 0-byte read), so no information is lost.

**It is a regression, and it is reported.** skalibs commit `9c25f19f` (2026-03-13,
"Unconditionally use select() on MacOS because its poll() is broken") first shipped in
skalibs 2.15.0.0. Before it, macOS used `poll()`, which never sets `POLLHUP` on a plain
readable fd. The overlapping masks date from 2014 and were harmless until then. The same
pattern also breaks `s6-ipcserverd` ("trouble with socket" on its first connection), so
`s6-ipcserver`-based servers fail too. `s6-supervise`, `s6-log`, `s6-fdholderd` and execline
are not affected. Filed 2026-11-03 as https://github.com/skarnet/skalibs/issues/10. Drop the
patch when a skalibs release contains the fix, after `vendor/s6/qualify.sh` passes without it.

## Spike results, 2026-11-03 (patched build, dummy Node HTTP service)

| Test | Result |
|---|---|
| Control command to svscan (`s6-svscanctl -a`) | svscan stays up |
| `kill -9` the service | s6-supervise restarts it; serving again in 0.15 s |
| `kill -9` s6-svscan | supervisors, service and logger keep running; log lines keep arriving |
| New s6-svscan over the live orphans | no duplicate service (supervise lock); svscan stays up but retries spawning a supervisor ~1/s per service and logs `another instance of s6-supervise is already running` each time (log noise, not harm) |
| `s6-svc -r` after the scanner swap | works; control goes through the supervise dir, not the scanner |
| `kill -9` the service's s6-supervise | **the hazard**: the service is orphaned and keeps the port; svscan starts a new supervise, which starts a second copy that exits 1 on `EADDRINUSE`, in a loop. Bold must kill the orphan (pid from the old status) before or when this happens |
| Readiness (`notification-fd`) | works; `s6-svstat` shows `ready` |
| RSS | s6-svscan 1.8 MB, s6-supervise 1.7 MB each, s6-log 1.9 MB |

### Zero-downtime restarts through s6-fdholder

The listening socket is bound once (`qhelper bind-store`), stored in
`s6-fdholder-daemon`, and each service start runs `s6-fdholder-retrieve … qhelper server`,
which listens on the inherited fd 0 (`LISTEN_FD=0`). Load: one sequential client, `qhelper load`.
`qualify/qhelper.c` is the one C file behind the dummy service, the server, the load client and the
bind step (and `svc`, `exec-drop` and `now` for `boldos/tests/integration.sh`), so the gate needs no
Node or Python.

| Run | Requests ok | Failed |
|---|---|---|
| 3 × `s6-svc -r` with the fd holder | 64,019 | **0** (max latency 81 ms) |
| `kill -9` of the server with the fd holder | 32,414 | 1 `ECONNRESET` (the in-flight request on the killed process) |
| 2 × `s6-svc -r` **without** a holder (process binds itself) | 17,990 | **1,432 `ECONNREFUSED`** |

Gotchas found:
- A unix socket path is limited to 104 bytes on macOS. Use a short or relative path for
  `fdh.sock`.
- `s6-svscan` finds `s6-supervise` through `PATH`; put the vendored `bin/` first.
- `s6-fdholder-list` needs `S6_FDHOLDER_LIST` in the rules env (not set in the spike).

### Leak soak, 2026-11-03 (60 min, patched build)

1,701 `s6-svc -r` restarts of one service (every 2 s) and 567 `kill -9` crashes of another
(every 6 s), with RSS sampled every minute:

| Process | Minute 0 | Minute 60 |
|---|---|---|
| s6-svscan | 3,648 KB | 3,648 KB |
| s6-supervise (5, summed) | 8,896 KB | 8,912 KB |
| s6-log (summed) | 3,776 KB | 3,808 KB |
| s6-fdholderd | 1,952 KB | 2,192 KB (flat from minute 10 on) |

No growth after warm-up. The minute-40 sample counted the separate boldos integration test's
processes (the sampler matches every `s6-supervise`), not a leak.
