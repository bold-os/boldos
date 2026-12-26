# vendor/boldos-crates: the crates.io sources the workspace builds from

The workspace has three third-party dependencies. `boldos` uses `rustix`, and `nix` for `getpeereid` alone (the control
socket's peer check). `bold-helperd` uses `nix`, for `getpeereid`, `O_NOFOLLOW` and SIGCONT (see "nix" below), and `dua-core`,
to read folders fast for the disk report (see "dua-core" below). They are the
only exceptions to the rule "no crates"; see `boldos/Cargo.toml`. This directory holds a copy of them and of the crates they
pull, so a Mac builds offline and a build never fetches from the network, as with `vendor/s6`.

`.cargo/config.toml` (workspace root) replaces crates.io with `vendor/boldos-crates/crates`, so `cargo build` reads only these
sources. The build uses `--offline --locked`.

| Crate | Version | License | sha256 of the .crate (the same as `Cargo.lock`) |
|---|---|---|---|
| rustix | 1.1.6 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `e5e76742e5294153d4dde1207dbec5bdd81eef6fabdc0d2118babadabfd858aa` |
| bitflags | 2.13.2 | MIT OR Apache-2.0 | `3ded4057c258ba199e2d26386d3af3780957ecaee6c4ef4041c6b4b8b97c0b06` |
| errno | 0.3.15 | MIT OR Apache-2.0 | `e35d6e78f4cebb90e51d543db8fe41528851d6deeef6ef21ebd4bfdc1e784776` |
| libc | 0.2.191 | MIT OR Apache-2.0 | `65cd87c9a6d60536580b316ad985726104730a5151c99845f2490428ef91240a` |
| linux-raw-sys | 0.12.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `32a66949e030da00e8c7d4434b251670a91556f4144941d37452769c25d58a53` |
| windows-sys | 0.61.2 | MIT OR Apache-2.0 | `ae137229bcbd6cdf0f7b80a31df61766145077ddf49416a728b02cb3921ff3fc` |
| windows-link | 0.2.1 | MIT OR Apache-2.0 | `f0805222e57f7521d6a62e36fa9163bc891acd422f971defe97d64e70d0a4fe5` |
| nix | 0.32.0 (released 2026-11-14) | MIT | `77730ed34f01f4990cb2ea67fec715ecebc6fab9a6396cf83c5529b13f581bdc` |
| cfg-if | 1.0.5 (2026-09-16) | MIT OR Apache-2.0 | `4e7648175b45a9a48536d676f68d918270699102aa8dab5496df06904c914600` |
| cfg_aliases | 0.2.2 (2026-07-16) | MIT | `f079e83a288787bcd14a6aea84cee5c87a67c5a3e660c30f557a3d24761b3527` |
| memoffset | 0.9.1 (2024-03-26) | MIT | `488016bfae457b036d996092f6cb448677611ce4449e970ceaf42695203f218a` |
| autocfg | 1.5.1 (2026-05-22) | Apache-2.0 OR MIT | `f2032f911046de80f0a198e0901378627c33f59ea0ac00e363d481118bd70a53` |
| dua-core | 7.1.0 (2026-12-13) | MIT | `1227a310f81624718853bf280d8ae8971bf0907e1114da61a6981914e07aba32` |
| crossbeam | 0.8.5 (2026-09-05) | MIT OR Apache-2.0 | `e71406cd8807725f7ac2f999a4cdd32e98f829fdf65f528343cebf945e41df1e` |
| crossbeam-channel | 0.5.17 (2026-09-05) | MIT OR Apache-2.0 | `98b0cc327b5bc766e7fda9c9260cc0fa81b43a8e240440422dff70788e3f9ef1` |
| crossbeam-deque | 0.8.8 (2026-09-05) | MIT OR Apache-2.0 | `622f3fc73690be383c7214310406f28a90e6edeadc3cea882f9d71e495b9711a` |
| crossbeam-epoch | 0.9.21 (2026-09-05) | MIT OR Apache-2.0 | `dc74980687109a3b14c72fd458107bf0baa1da1a1a805e178d15501ba9b86d9d` |
| crossbeam-queue | 0.3.14 (2026-09-05) | MIT OR Apache-2.0 | `03e8bd762f7479489c70ed6c768ddca99d7296857de437a68dcb2a94365b3fae` |
| crossbeam-utils | 0.8.23 (2026-09-05) | MIT OR Apache-2.0 | `a31eee39dddec8330830986fcd7625edb5a24ec90ea038215273bbc3adb08ac6` |

## dua-core (2026-12-26)

Only `bold-helperd` depends on it, pinned (`=7.1.0`), and only `src/fastwalk.rs` calls it: `dua_core::read_dir`, a safe
function that reads a folder with macOS's `getattrlistbulk`. Std, rustix and nix have no safe wrapper of that call. The
folders are the owner's, and the worker that reads them runs as the owner, not as root. Its own threads and its walker are not
used, but they need the six crossbeam crates to compile. The three calls with `unsafe` on macOS are in
`src/macos/mod.rs`. It links no framework. `docs/decisions.md` (2026-12-26) says why not dfdu.

## nix (2026-12-09)

`bold-helperd`, `boldos`, `bold-guestlink` and `bold-sys` depend on it, with `default-features = false`; `bold-sys` uses `process` (posix_spawn with SETEXEC) and `signal` (2026-12-20, so the lifeboat and `bold-cpu` build it too, and the tests of `bold-lifeboat-contract`); `boldos` uses `socket` and `user` only, helperd also `fs`, `signal` and `dir` (`Dir::from_fd`, the app user pool's walk, 2026-12-20; it needs no other crate). It supplies
`nix::unistd::getpeereid`, the peer uid of a Unix socket connection on macOS. Stable std has none, rustix 1.1's
`socket_peercred` is Linux-only, and our crates forbid unsafe code. The nix feature gate needs `user` and `socket`.
`socket` pulls `memoffset` (and its build dependency `autocfg`). `cfg-if` and `cfg_aliases` are nix's own
dependencies. nix 0.32.0 is 25 days old at vendoring (the 7-day cool-down is decision 27). Its internal `unsafe`
is third-party, vendored and pinned (`=0.32.0`), like rustix's. `nix` and `libc` share one `libc`, and `bitflags` is
the one already vendored, so no second copy of either exists.

On macOS only rustix, bitflags, errno, libc, and nix (most binaries since 2026-12-20, through bold-sys), cfg-if, cfg_aliases, memoffset and autocfg are compiled, and for `bold-helperd` dua-core and crossbeam. `linux-raw-sys`, `windows-sys` and `windows-link`
are in `Cargo.lock` as platform dependencies, and cargo needs every locked crate present in a vendored source
even when it never builds it. They are most of the size (about 35 of 44 MB).

Nothing is patched. Each crate's `.cargo-checksum.json` holds the sha256 of every file and of the `.crate`, and
cargo refuses a build if a file differs. Keep each crate's license files.

## Refresh (a version bump in `Cargo.lock`)

```sh
cargo update -p <crate> --precise <version>       # needs the network, once
rm -rf vendor/boldos-crates/crates
cargo vendor --locked vendor/boldos-crates/crates
cargo deny check                                   # boldos/deny.toml: advisories, licenses, bans, sources
cargo test --locked --offline
```

Then update the table above from each crate's `Cargo.toml` and `.cargo-checksum.json` (`package`).
