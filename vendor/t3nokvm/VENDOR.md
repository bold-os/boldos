# vendor/t3nokvm: finding a consent prompt on the screen, and pressing it through Screen Sharing

Source: https://github.com/omaribrahim6/t3nokvm, commit `589bda305fa48e3fe81a71e6f1c055e6d1db10cd` (2026-12-20,
v0.3.0). License: MIT, `LICENSE` here, unchanged. Fetched on 2026-12-20 with a clone into a scratch folder. None of
its scripts, tests, npm packages or builds were run. The files here are byte-for-byte upstream.

**Nothing here is built or run by BoldOS.** It is the reference for the part of `docs/parts/tcc.md` that is not built
yet: show the owner what a prompt says and which buttons it has, and let the owner press one from another device.
The watcher (`boldos tcc run`) already says that a prompt waits, for which service and which program; it reads
tccd's log and cannot see the screen.

## What it is

A "software KVM" for an AI agent on a remote Mac (TypeScript MCP server, a Swift helper, about 6,000 lines). Its
claim, from one MacBook Air on macOS 15.7.4 with SIP and FileVault on (`docs/PROMPT_MATRIX.md`): `CGEventPost` clicks
on TCC, keychain and admin-password prompts are ignored, and the same clicks through Apple Screen Sharing
(`screensharingd`, RFB security type 30, over an ssh tunnel) are accepted. Its docs measure macOS 15.7.4; what they say
about macOS 26 and 27 was not tested there.

## What was taken

- `native/macos-helper/Sources/T3NoKVMMacOS/AccessibilityInspector.swift` (394 lines): the prompt finder. It reads
  `CGWindowListCopyWindowInfo` (owner, title, layer, pid, bounds), keeps the windows whose process passes an
  Apple-anchored `SecCode` check with one of nine signing identifiers (`com.apple.SecurityAgent`, `CoreAuthUI`,
  `LocalAuthenticationUIAgent`, `AuthenticationServicesAgent`, `CoreServicesUIAgent`, `UserNotificationCenter`,
  `universalAccessAuthWarn`, `loginwindow`, `systempreferences`), and walks each one's Accessibility tree for its
  buttons (title and frame). It also holds the focus check (`inspectFocus`): is the focused field a secure text field
  of an Apple-signed process.
- `src/macos/prompts.ts` (318 lines): the same list by owner name, and the window-list fallback.
- `src/rfb/auth-apple-dh.ts`, `src/rfb/client.ts`, `src/rfb/keysyms.ts`: the RFB client. Type 30 is Apple's
  Diffie-Hellman login (the macOS account name and password, at most 63 bytes each, AES-128-ECB); a click is a
  `PointerEvent` in framebuffer pixels (twice the points on a Retina screen).
- `docs/PROMPT_MATRIX.md`, `docs/RESEARCH.md`: its measurements and notes.

## What was not taken, and why

The MCP server, the web console, the policy and lease engine, the password broker, power and Wake-on-LAN, the clipboard
watchdog, the Karabiner virtual-HID client, `CGEventDriver.swift`, the install scripts and the npm packages: BoldOS has its
own parts for these, or does not need them. BoldOS takes no credential without a reviewed path.

## What a BoldOS part should take from it (not built)

1. **Built (2026-12-20): `tools/bold-prompt`, `boldos tcc screen` and `boldos tcc press` (`docs/parts/tcc.md`, "The
   screen").** BoldOS's own code, with the owner list and the `anchor apple` check taken as ideas; it reads the
   texts, presses one named button by AXPress, and drops `loginwindow` and `systempreferences`. The plan was: the
   prompt finder, in Swift, beside `bold-power`. Rewrite it from `AccessibilityInspector.swift`, and add
   what it lacks: the alert's text (`AXStaticText` values, so the owner reads "“sh” wants access to control
   “Mail”"), and an AXPress of one named button. Keep the `SecCode` check: a window is a prompt only when its process
   is Apple-signed, so a look-alike window is not. It needs the Accessibility grant for its own binary; the window
   titles need Screen Recording (without it they are blank, and the prompt is still found).
2. **The RFB path, in Rust, only if AXPress is not enough.** On a macOS 26.6 VM with SIP off, an AXPress on
   "Don't Allow" of an Automation prompt worked (2026-12-20). Upstream says AX shows no buttons on `SecurityAgent`
   sheets on macOS 15.7.4; RFB is the fallback for those. It needs Screen Sharing on and the account password.
3. **The focus check**, only if BoldOS ever types a password into a sheet.

## Known problems, for whoever builds it

- Apple patched Screen Sharing in 26.6 and 26.6.1 (CVE-2026-43760, CVE-2026-65400). Whether type 30 is still offered,
  and whether RFB clicks still reach a TCC or `SecurityAgent` prompt on 26 or 27, is not known. The first test: log
  the security types a 26.6.1 or 27 VM offers.
- The `com.apple.systempreferences` entry probably never matches: the check wants an executable under
  `/System/Library/`, and System Settings is under `/System/Applications/` (not run).
- The TypeScript fallback runs `/usr/bin/python3` with Quartz. On a Mac without the developer tools that stub opens
  the "Install Command Line Developer Tools" alert: a new prompt. Do not use it there.
- macOS 27 changed which window-list keys a process without Screen Recording gets (Apple forum thread 839069).
