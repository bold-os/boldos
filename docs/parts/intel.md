# BoldOS on an Intel Mac

**State: built, not published.** No release for Intel Macs exists, and no Intel Mac has run it yet. The test Mac is a Mac mini (Late 2014).

## What it is

- A second package, `BoldOS-<version>-intel.pkg`, for macOS 12 or later. The main target is macOS 15 on a Mac that OpenCore Legacy Patcher (OCLP)
  keeps on it. The Apple silicon package, its floor (macOS 26) and its feed do not change.
- Two packages and not one for both: a universal package gives every Apple silicon Mac twice the size and new programs for nothing, and one feed for both
  lets one mistake reach every Mac.

## Never the wrong package

1. Each package names its own feed (`share/anchor/feed_url`). `build-pkg` takes only `feed-intel.json` for the Intel package, and never for the other.
2. helperd refuses a feed whose package is for the other kind of Mac, by the end of its name (`feed.rs`, `for_this_mac`), before any download.
3. `preinstall` compares the Mac with `PKG_ARCH` in the package's own `names.sh`, and changes nothing when it refuses.

`publish-layout` takes no name with `-intel`, so the Intel package cannot be published by the usual way. That is on purpose until a real Mac has run it.

## What is different there

| Part | On an Intel Mac or an older macOS |
|---|---|
| Kill mark (`taskpolicy -P kill`) | From macOS 26 only. Before that a row runs without the mark, and the safety ballast is off. |
| Jetsam snapshot | The entry is 256 bytes on macOS 12, 280 on 15 and 288 on 26. The size comes from the data; an unknown size reads as nothing. |
| Swap limit | macOS 12 names no limit: 100 files, and the count comes from the swap in use. |
| Swap thrash | No counter on macOS 12, so the lifeboat acts on its other signals. |
| Apps with `apple_silicon` in the catalogue (Mes, preowned) | Listed, and refused with the reason. |
| FileVault unlock over ssh | "not on this Mac". |
| Watts, disk wear | "no reading" with the reason, until read on the real Mac. |

## A Mac with OpenCore Legacy Patcher

- The `security` module knows it by `OCLP-Version` in NVRAM, and says when the root patches are not in the running macOS: each macOS update removes them.
- BoldOS never downloads or installs macOS, on any Mac (`tests/no-macos-update.sh`). It says when macOS's own switch would do it.
- No module needs a lowered System Integrity Protection. BoldOS changes nothing in NVRAM, on the EFI partition or on the system volume.

## Build and test

- `BOLD_ARCH=x86_64 scripts/release/build-pkg` builds it. `BOLD_LAB_MIN_MACOS=12` gives an Apple silicon package for old macOS in a VM; it is never signed.
- `scripts/spikes/intel-measure.sh` runs the tests as Intel code under Rosetta. That proves nothing about an Intel kernel or an old macOS.
- Apple's tools of today have no SDK of macOS 12, so `check-min-macos.sh` judges the symbols by the oldest SDK it finds, and says so.
