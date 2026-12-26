# Consent prompts (`boldos tcc`)

`boldos tcc` answers four questions about this Mac's consent prompts (TCC, "Transparency, Consent and Control"):

- Does a prompt wait for a person now, and since when?
- Which program is it for: the one TCC judges, and the one that really runs?
- How was each prompt answered, and which grants changed?
- Which programs does TCC refuse, quietly, again and again?

A prompt on a Mac that nobody watches holds the screen's front. Typed keys and clicks of other programs miss, and the
asking program waits. On a test VM an Automation prompt ("“sh” wants access to control “Mail”") waited two days before
anyone saw it. The program TCC asked about was not the one that ran: a launchd job started `/bin/sh`, which ran
`node`, and TCC judges the program launchd started.

```sh
boldos tcc                  # what waits now, the last 24 hours, and the refused programs
boldos tcc --hours 72       # a longer window
boldos tcc --json           # the same for an agent (also the MCP read tool `tcc`)
boldos verify tcc           # the module's lines: watcher, prompt (one per waiting prompt), denied
boldos tcc screen           # what each prompt on the screen says, its buttons, and a press line for each (below)
```

Status: built. Run on the dev Mac (macOS 27) as a normal admin user: 148 requests paired in 100 s, no false prompt,
one real refusal found (a Homebrew `node` asking for Input Monitoring). **Not yet run as a row of the root tree on a
Mac, and not yet seen catch a live prompt from the stream.** The prompt shape is from tccd's log on a macOS 26.6 VM
(below) and from the unit tests built on it.

## How it works: tccd's own log

The watcher, `boldos tcc run`, reads one thing: tccd's log, through `/usr/bin/log stream --info --style ndjson` with
the predicate `subsystem == "com.apple.TCC" AND (category == "access" OR category == "events")`. It needs no
Accessibility, Screen Recording or Full Disk Access grant, and it answers nothing. Reading the log needs root or an
admin; the row runs as root.

For each request tccd logs, within a few milliseconds and all with the same `msgID` (measured on macOS 26.6 and 27):

| Line | What the watcher takes |
|---|---|
| `REQUEST: tccd_uid=0, sender_pid=…, function=TCCAccessRequest, msgID=16030.1` | a request opens; which tccd (system or the user's) |
| `AUTHREQ_CTX: msgID=…, service=kTCCServiceListenEvent, preflight=yes, …` | the service, and whether it is a preflight |
| `AUTHREQ_ATTRIBUTION: msgID=…, attribution={responsible={TCCDProcess: identifier=com.apple.sh, pid=…, responsible_path=/bin/sh, binary_path=/…/node}, requesting={…}, accessing={…}}` | who asks: the responsible program (the one TCC charges) and the binary that runs |
| `AUTHREQ_SUBJECT: msgID=…, subject=/bin/sh,` | what TCC judges |
| `AUTHREQ_RESULT: msgID=…, authValue=0, authReason=4, …` | the answer |
| `REPLY: (0) function=TCCAccessRequest, msgID=…` | the request closes |
| `[events] Publishing <TCCDEvent: type=Create, service=…, identifier_type=Path, identifier=/bin/sh>` | a stored answer: a grant or a deny row |

**The prompt signal.** A request that needs a person gets its `REPLY` only when the person answers. On the macOS 26.6
VM the Automation request above (`msgID=9450.3386`, from the user's tccd) had no REPLY for two days; it came in the
second "Don't Allow" was pressed, and the `Publishing <TCCDEvent: type=Create, service=kTCCServiceAppleEvents,
identifier=/bin/sh>` line followed in the same millisecond. So:

- A request that can ask a person and has no REPLY after 5 s (`PROMPT_MS`) is a prompt that waits. It is in
  `boldos tcc` and in `verify` until its REPLY comes.
- Two kinds cannot ask, and their REPLY often never comes: a preflight, and a `TCCAccessRequest` with no `AUTHREQ_` line
  at all (tccd passed it on to the other tccd). They are forgotten after 10 minutes. In up to 24 h of logs on four Macs (macOS 26.2 to 27.3,
  2026-12-22), the 5 s rule alone gave 59 to 150 false prompts for each Mac; with this check, 0 or 1.
- tccd also logs `AUTHREQ_PROMPTING: msgID=…, service=…, subject=Sub:{…}` when it shows a prompt (third-party
  reports, macOS 26 and 27). It is an info line: only a stream with `--info` has it, and the disk store does not keep
  info lines. When it comes, the prompt counts at once, with no 5 s wait.
- A REPLY at least 1 s late was a person's answer (`answered`, with how long it waited). The answer itself is the
  request's own result when that was logged after the prompt opened, else the next result for the same service and
  program within 10 minutes (`decided`).
- macOS 27 logs `CFUserNotification response: 0x1; service S and subject P` (an info line) when a prompt is answered.
  The watcher keeps the code (`response`) and does not name it: the codes are not documented.

**Who asked.** `subject` is what TCC judges. When the responsible program's binary is another program, the view says
so: `/bin/sh (it runs /opt/app/bin/node) asks for Automation`. That is the usual reason a grant "does not work": the
grant names the program that runs, and TCC asks about its launcher.

**The refused table.** Every result with `authValue=0` counts against its service and program (at most 128 rows, the
least recent goes). Programs that are part of macOS (an `com.apple.` bundle id, or a path under `/System/`,
`/usr/libexec/`, `/usr/sbin/`, `/sbin/`) are kept and marked; the view and `verify` count only the others. `/bin/sh`
and the other `/bin` and `/usr/bin` tools count: a refusal of one is a wrapper charged for the program it runs. tccd
denies a platform binary many services without a prompt ("Platform binary prompting is 'Deny'").

### Reasons

`authValue`: 0 denied, 1 unknown, 2 allowed, 3 limited. `authReason` as the view names it: 1 error, 2 the person
answered a prompt, 3 the person set it, 4 set by the system, 5 service policy, 6 MDM policy. The values 7 to 12
(override policy, no usage text, prompt timed out, preflight unknown, entitled, app type policy) come from public
write-ups of tccd, not from Apple: **not verified**. Apple DTS confirms 0, 2, 4 and 5.

## The files

`/var/boldos-root/tcc/`, root-owned, group admin, mode 750 (it names the programs that asked; `boldos tcc` reads it as
the owner):

- `events.jsonl`: one line per event (`prompt`, `answered`, `decided`, `response`, `change`, `abandoned`), each with a
  `key`, so a backfill after a restart writes no event twice. When a write fails, the watcher keeps the events and
  tries again each second. Kept 30 days and at most 4 MiB (cut once a day).
- `status.json`: written at least every 30 s: the stream state, the counts, the prompts that wait, the refused table.
- `waiting.tsv`: one line per waiting prompt (`<asked ms>`, the service name, the program), for the sh `verify`.

## The stream's life

- At the first start the watcher reads the log back 6 hours (`log show --last 6h`), so a prompt that opened before the
  start is found. The stream starts first; a stream line the backfill also had is skipped.
- A stream that ends is started again with a backfill over the gap, after 5 s, then 10 s, up to 60 s. What waits and
  the refused table stay known over it. When the gap cannot be read, the watcher starts again from nothing.
- `boldos tcc` says "No consent prompt waits now" only while the stream is live and the status is fresh. Else it says
  that this is not known.
- `tcc.watch off` and then `on` starts again from nothing too, with the 6 hours.
- A line from before this boot is not read: its tccd is gone, although another process may have its pid now.
- A tccd that exits takes its open requests with it: its waiting prompts become `abandoned`.
- A request answered at once whose REPLY line was lost is forgotten after 10 minutes, never shown as a prompt.
- INT, TERM and HUP are read on one thread; a stop kills the `log` children, then the watcher exits. Without this a
  `log stream` outlived its TERMed watcher (measured 2026-12-20).
- Off by default since 0.1.94. The first time, `boldos prefs set tcc.watch on`, then `boldos plan` and apply, adds the row
  and starts the watcher. After that the preference alone starts it (`on`) or idles it (`off`: no stream, a status that
  says `off`).

## The module (`modules/tcc`)

Tier 1 (`changes = "none"`), root, every preset, appliance profile only (the row is in the root supervisor tree, which
the workstation profile does not have). `plan` and setup hold it only with `tcc.watch on`. `apply` writes `registry/root.d/tcc.json` (one row,
`tcc-watch`, priority `background`, 64 MB, 1 GB a day) and makes the folder; `remove` takes the row out and keeps the
record. `verify` prints only info lines:

- `tcc watcher`: `fresh` (status at most 90 s old), `stale` (a warn), `off`, `absent`.
- `tcc prompt`: one line per waiting prompt, `got` `waiting`, a `warn:` detail with its age, program and service,
  severity `high`. Or `none`, or `unknown` when the status is not fresh or the stream is not live. A waiting prompt is never a red line: a red
  line would roll an update back while the owner has not answered yet.
- `tcc denied`: the count of refused programs outside macOS, severity `low` when it is not 0.

## Not seen

- Only what tccd logs. Local Network (not TCC: `com.apple.networkextension`) and Location (`locationd`) are not read.
- A prompt that opened before the backfill window and is still open when the watcher starts.
- A prompt whose REQUEST line the log dropped (`log` can drop lines under load).
- The alert's own text and buttons: the log names the service and the program, not the words on the screen.
  `boldos tcc screen` reads them (below).
- Consent alerts that are not TCC: keychain and admin password sheets (`SecurityAgent`), Gatekeeper. The watcher does
  not see them; `boldos tcc screen` does, when their process is in its list. "Install Command Line Developer Tools" is
  in neither (its process is not in the list: not verified which identifier it has).

## The screen: `boldos tcc screen` and `boldos tcc press`

```sh
boldos tcc screen           # each prompt on the screen: its process, its text, its buttons, a press line per button
boldos tcc screen --json    # the same for an agent
boldos tcc press --pid 438 --digest 3f0c… --button 'Don’t Allow'
boldos tcc press --pid 438 --digest 3f0c… --button Allow --grant    # only for the owner
```

The screen work is `bold-prompt` (`tools/bold-prompt`, Swift, in the release's `bin/`). The Accessibility and
code-signing calls are C APIs; in Rust each one would be a new unsafe site, and a mistake there is undefined behaviour,
not a clean stop. `bold-prompt` uses no `Unsafe` API, and `ci.sh` refuses one, a `try!`, or an `as!` that does not
follow a `CFGetTypeID` check.

**What it reads.**

1. The window list (`CGWindowListCopyWindowInfo`, on-screen windows over 80 x 40 points): each window's process and
   frame. It needs no grant. The window title needs Screen Recording; without it the title is empty.
2. A window is a prompt only when its process passes `anchor apple` (`SecCodeCheckValidity`) and its signing
   identifier is one of: `com.apple.UserNotificationCenter`, `CoreServicesUIAgent`, `universalAccessAuthWarn`
   (kind `consent`); `com.apple.SecurityAgent`, `CoreAuthUI`, `LocalAuthenticationUIAgent`,
   `AuthenticationServicesAgent` (kind `password`). A look-alike window of another program is not a prompt. The idea
   and the list follow t3nokvm (`vendor/t3nokvm/VENDOR.md`); the code is BoldOS's own.
3. With the Accessibility grant, each such process's windows are walked (depth 10, 2,000 nodes, a 1 s timeout per AX
   call): the static texts (at most 24, each at most 600 characters, control characters removed), the buttons and
   check boxes (title, AX identifier, enabled), and whether a password field is there. A text field's value is never
   read. Without the grant the prompt is still listed, with no texts and no buttons, and the view says how to grant it.
4. Each window gets a digest: SHA-256 of the owner, the title, the texts and the buttons, in order (not the pid or the
   frame). A press names it.

Apple's sign-in pop-up (`com.apple.FollowUpUI`) is left out on purpose: `press --grant` proves no person, and that
answer opens an Apple Account. `boldos apple signin` answers it (`docs/parts/signin.md`), with this same grant.

**The grant is bold-prompt's own.** TCC judges the program launchd started (above: `/bin/sh` in a launchd job was
judged for the node it ran). So `boldos tcc screen` never runs `bold-prompt` as its child: it submits it as a
launchd job of its own (`launchctl submit`, label `co.boldos.prompt.<pid>.<n>`, output in a 0700 folder of the
owner's temp dir), waits at most 20 s, reads the line and removes the job. Measured on the dev Mac (macOS 27): tccd
logged the job's own checks with `requesting=bold-prompt` and no other responsible program; run as a child of a
shell, the same checks named the shell's program. `bold-prompt` has no launcher in `/Library/BoldOS/bin` for the same
reason (TCC would judge the launcher), and the release signs it with the identifier `bold-prompt`, so the grant
holds across updates. The owner grants it once: System Settings > Privacy & Security > Accessibility, the `+`, the
path the view prints. A scan of the dev Mac took 0.3 s. A scan asks TCC nothing that opens a prompt (one Input
Monitoring preflight, by WindowServer).

**The press.**

1. `boldos tcc press` scans first, finds the prompt by its pid and digest, and the one button by its exact title (or
   `--button-id`). A changed or closed prompt, a missing button, or two buttons with the name stop it (exit 65).
2. The rule (in Rust, `tcc_screen.rs`): a button whose title only refuses, closes or puts off ("Don’t Allow", "Deny",
   "Cancel", "Not Now", "Close", "Later", ...) is pressed when it is named. Any other button ("Allow", "OK", "Open
   System Settings", or a word in another language) needs `--grant` too, else exit 77. `--grant` is for the owner,
   never an agent's own choice.
3. `bold-prompt press` checks again: the process still passes `anchor apple` with a listed identifier (a pid can be
   reused), a window still has the digest, exactly one enabled button (never a check box) has the name. Then one
   `AXPress`, and after 0.4 s it reports whether the window is gone.
4. A press is a log line (`tcc: pressed "Don’t Allow" on pid 438 (digest)`). It never types: a password sheet is
   listed with `password field`, and only its buttons can be pressed.

**Not verified.** The scan and the press of a real prompt with the grant: the dev Mac had no prompt on its screen
and `bold-prompt` has no grant there. An AXPress of "Don’t Allow" on an Automation prompt worked on a macOS 26.6 VM
with SIP off (2026-12-20, another helper with the grant). Whether AX shows a `SecurityAgent` sheet's buttons on
macOS 26 or 27 is not known (t3nokvm reports none on 15.7.4). Uninstalling BoldOS leaves the grant's TCC row.

What else is known about pressing a prompt:

- `CGEventPost` clicks on TCC and `SecurityAgent` prompts are ignored on macOS 15.7.4; clicks that come through Apple
  Screen Sharing (`screensharingd`, RFB security type 30) are accepted (t3nokvm, `vendor/t3nokvm/`, macOS 15 only).
  Not built: it needs the account password, and its 26.6 and 27 behaviour is not known.
- A prompt's text can be spoofed (CVE-2025-31250): the owner check of step 2 is why a window counts.
- A Don't Allow is remembered as a deny row: the program gets no prompt again until `tccutil reset`.
