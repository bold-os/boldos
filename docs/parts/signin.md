# Apple's sign-in pop-up (`boldos apple signin`)

When someone signs in with the owner's Apple Account, a trusted Mac shows the pop-up "Your Apple Account is being used to
sign in to a new device", with a place and the buttons Don't Allow and Allow. After Allow a second window shows a
6-digit code. BoldOS shows the owner that pop-up, presses the button the owner chooses, and shows the code once.

```sh
boldos apple signin                      # the pop-up on this Mac's screen: Apple's own words, and an id
sudo boldos apple signin allow <id>      # press Allow; the code shows on this terminal for a minute, then it is wiped
sudo boldos apple signin deny <id>       # press Don't Allow
```

On the dashboard: "Apple sign-in". Allow and Don't Allow each ask for the approval passphrase.

Status: built and tested on made-up screens. **Not yet run against a real Apple pop-up** (see "Not verified"). **This Mac
only: a pop-up inside a VM is not seen** (see "A pop-up in a VM").

## Who may answer

The answer opens an Apple Account, so it is the owner's own act each time (`Surfaces::by_hand` in the verb table).

- **The terminal:** root on a terminal, and the login that `sudo` came from is the install owner. helperd reads that from
  the kernel: the peer's pid, then up its parents to the first process that is not root. Another admin of the Mac is
  refused, and so is a root login over ssh with no person's shell above it.
- **The dashboard:** the approval passphrase in that same request.
- **Nobody else.** An agent in the owner's shell gets exit 4. No approval is made, so a delegate has nothing to approve,
  also with the scope `all`. The verbs are not MCP tools. There is no setting, rule or timer that answers.

The limit is the one of every person check: an agent that has root on a terminal, or knows the passphrase, counts as
the owner (`docs/parts/helperd.md`). An agent whose own program has the Accessibility grant can press the button without BoldOS.

An answer names the pop-up by the id that `apple.signin` gave it. The id is random, works once and lives 10 minutes, in
helperd's memory only.

## How it works

1. helperd opens a socket, `/var/run/boldos/apple-signin.sock` (0600, the owner's), and starts `bold-prompt signin` as a
   launchd job in the owner's session (`gui/<owner uid>`). The Accessibility grant is bold-prompt's own
   (`docs/parts/tcc.md`, "The grant is bold-prompt's own").
2. The two check each other. bold-prompt takes its order only when the listener is root: any process of the owner can
   start bold-prompt, so without this an agent could use its grant. helperd talks only to a process whose program is
   the release's `bold-prompt`, so another process cannot show the owner a made-up pop-up.
3. bold-prompt reads the windows of one program: a process that passes `anchor apple` and has the signing identifier
   `com.apple.FollowUpUI`. The title of a window proves nothing. That identifier is not in the list of
   `boldos tcc screen` and `boldos tcc press`, and a test keeps it out: `--grant` there proves no person (`SECURITY.md`).
4. The pop-up must be the only window of that program, with exactly the buttons Allow and Don't Allow, both enabled, and
   Apple's sentence. Anything else is a layout BoldOS does not know: it presses nothing and says so. The words are
   English; on a Mac in another language every pop-up is an unknown layout.
5. The answer is bound to the window's number in the window server, its process, its text and its buttons. They are read
   again right before the press. A change, or a second window, stops it.
6. After Allow it waits up to 25 s for the code window, sends the code, then presses Done.

## What the answers mean

| Answer | Exit |
|---|---|
| Allowed, the code was shown | 0 |
| Denied, the pop-up closed | 0 |
| Allowed, but no code was shown. The other device cannot go on: ask for a new code there | 2 |
| Allowed, but the code could not be read: it is still in Apple's window on the screen | 2 |
| The button was tried and the pop-up did not close: look at the screen | 2 |
| No pop-up, more than one, another one than you saw, an open code window, an unknown layout: nothing was pressed | 5 |
| Not the owner | 4 |
| bold-prompt has no Accessibility grant | 3 |
| bold-prompt did not run, or gave no answer (then the button may have been pressed) | 70 |

**No code after Allow.** Measured on one macOS 26.6 VM, 2026-12-24 and 25: twice for a web sign-in the code came, twice for
a device sign-in it did not. In the two bad cases Apple's `akd` made the code and gave it to FollowUpUI, then its
"piggybacking" step (which joins the new device to the account's keychain trust) failed with
`com.apple.security.keychaincircle` 20, "lack of trust system support", because the VM has no identity of its own in that
trust. `akd` then took its login windows down, 2 to 23 ms after the code window came. BoldOS cannot read a window that
short. Use another trusted device for that sign-in.

## The code and the text

The code goes from Apple's window over the socket to helperd and into the one answer. It is in no job record, event, audit
line, log line, argument or file. The command line writes it to `/dev/tty`, never to stdout, refuses `--json` and a
stdout that is no terminal before anything is pressed, and wipes it after a minute or at Return. The dashboard takes it
off the page after a minute. The pop-up's text (it names a place) goes only into the answer of `apple.signin`.

The audit log gets two lines for each answer: what was asked, and what happened (`allowed, code shown`), with the time,
the random id and `this Mac`. When the first line cannot be written, nothing is pressed.

## A pop-up in a VM

Not built. A guest needs its own program in its logged-in session with its own Accessibility grant. The guest link cannot
carry this: it is a root daemon with two fixed lines, a hint and a report, and no way into the session. The parts that
would be needed: `bold-prompt` and a session agent installed in the guest, a second message on the link that never
reaches the hint file or a log, and the same person checks on the host. The host never reads a VM window as a picture:
a picture proves nothing about which program drew it.

## Before the first use

1. Install a release that has this. The verbs need its `bold-prompt` and its helperd.
2. System Settings > Privacy & Security > Accessibility: add the `bold-prompt` that `boldos apple signin` names. It is the
   same grant as for `boldos tcc screen`.
3. For the dashboard: `sudo boldos approval passphrase set`, if none is set.

## Not verified

- A real pop-up: whether Accessibility shows the text, the buttons and the code of FollowUpUI's windows the way the
  tests assume, and whether AXPress works on them. The button words, the three kinds of window and the signing identifier
  are read from Apple's own program (macOS 27.0; the identifier also on 26.6.2). Extra elements would give "unknown layout".
- The start through launchd as root, with the real grant. The tests play bold-prompt's side of the socket.
- A locked screen, and an owner whose session is behind another user's (fast user switching).

## Where the code is

- `tools/bold-prompt`: `PromptCore/Signin.swift` (which window counts, the flow), `PromptCore/RootLink.swift` (the root
  check), `bold-prompt/Signin.swift` (the real screen).
- `crates/bold-helperd/src/signin.rs`: the job, the socket, the answers, the audit. `tests/signin.rs` runs it end to end.
- `crates/boldos-cli/src/signin.rs`: the terminal. `crates/bold-web/ui/src/app.ts` (`appleScreen`): the dashboard.
