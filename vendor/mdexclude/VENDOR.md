# vendor/mdexclude: Spotlight's exclusion list through the call System Settings makes

Source: https://github.com/mattt/mdexclude, commit `5da3bd3ba19fd82adf944accf40e0bdb0add96b1` (2026-12-10).
License: MIT, `LICENSE.md` here, unchanged. Fetched on 2026-12-17 with a shallow clone into a scratch folder. None
of its scripts or workflows were run.

## What was taken

- `Sources/SpotlightPrivacy/` (5 files): the library. It loads CoreServices with `dlopen` and finds the private
  functions `_MDCopyExclusionList` and `_MDSetExclusion` with `dlsym`. These are the calls System Settings makes for
  Spotlight, "Search Privacy".
- `Tests/SpotlightPrivacyTests/` (4 files): its unit tests. They use a fake store and temp folders. They never read
  or change the live list.
- `LICENSE.md`.

## What was not taken

- `Sources/mdexclude/MDExclude.swift`, its command line. It needs `swift-argument-parser` from the network. BoldOS
  has its own small command line instead (see "What we changed").
- `Package.swift`, `Package.resolved`, `README.md`, `.github/`, `.swift-format`, `.gitignore`.

## What we changed

Each change in a vendored file has a comment that starts with `BoldOS:`.

- `Sources/SpotlightPrivacy/CoreServicesExclusionStore.swift`: `_MDSetExclusion` is declared to return a one-byte
  Boolean, not an `Int32`, and its value is ignored. Upstream read it as an `Int32` and treated nonzero as a failure.
  The upper bits of that register are undefined for a Boolean, and the value says nothing: it was false on every
  call on the test Mac (macOS 27.2.1), also when the change was made. A change is verified only by reading back.
- `Sources/SpotlightPrivacy/SearchPrivacy.swift`: a bounded read-back. `init` takes `readBackDelays` (the waits
  before each read-back), `resends` (how many more sends when no read-back shows the change) and `sleep` (for
  tests). The defaults (`[0]`, `0`) keep upstream's single read, so upstream's tests run unchanged. Third-party
  reports say mds can drop a request while it is busy.
- Added `Package.swift` (BoldOS's, no dependency, so the build needs no network).
- Added `Sources/bold-mdexclude/main.swift`: BoldOS's command line, in place of upstream's. `list`, `add <path>`,
  `remove <path>`; one JSON line on stdout; the exit codes are in the file's header. `add` takes only an absolute,
  canonical path of an existing folder (it must resolve to itself, so no symbolic link on the way). `remove` takes
  an exact list entry; the folder may be gone. Waits 0, 0.5, 1 and 2 s for the read-back, then sends once more.
- Added `Tests/SpotlightPrivacyTests/ReadBackRetryTests.swift`: tests of the bounded read-back.

The files BoldOS added are AGPL-3.0-only, as the rest of BoldOS. The vendored files stay MIT.

## Review notes (2026-12-17)

- The library resolves the two functions at run time (`dlopen`, `dlsym`), so a macOS without them gives a clear
  "unsupported" error (exit 69 of `bold-mdexclude`), not a crash at load.
- `_MDCopyExclusionList` is read with up to 3 tries (0.1 s, then 0.2 s apart): the read can be null at startup.
- `PathResolver` expands `~` with the home of the process (root's for bold-helperd). `bold-mdexclude` takes only
  absolute paths, so this does not apply. It refuses a path whose last part is a symbolic link, and it resolves
  links in the parent folders with `realpath`. `bold-mdexclude add` then refuses a path that does not resolve to
  itself, so the list never gets a path other than the one asked for.
- Spotlight stores the firmlinked form (`/Users/...`), not `/System/Volumes/Data/Users/...`. `realpath` keeps the
  firmlinked form. bold-helperd sends that form.
- `add` and `remove` check that no other entry left the list. Another program can change the list at the same
  time; then this check fails, but the change itself was made. bold-helperd reads the list again in that case.

## Update

Fetch the new commit into a scratch folder, compare the files above, carry the `BoldOS:` changes over, run
`swift test` here, and update the commit and date at the top.
