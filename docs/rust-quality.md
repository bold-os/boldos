# Rust rules and the gate

These are the rules for Rust code in this repository, and the one command that checks them.

## The gate

Run `sh scripts/ci.sh` before a change lands. There is no hosted CI. The last line must be `ci: all steps passed`.
`scripts/ci.sh` owns the step list. In short: a format check, clippy with warnings denied, the whole test suite, a
short fuzz run, the dashboard script check, the manifest check, and the unsafe-code gate with its self-test.

Start it from a tmux session on the box. Do not start it from a plain ssh command: a new ssh login is a new, small
coalition, and a `bold-sys` test then fails on a good tree. The header of `scripts/ci.sh` has the details. The script
raises its own soft open-file limit to 10240, and stops with exit 69 if it cannot.

The steps run in four lanes at once (cargo, shell, misc, host). Only the host lane depends on this Mac's Swift, SDK, icon
tools and kernel. The other three may run on another Mac and count: set `BOLD_GATE_AWAY` to a command that runs its arguments
there on HEAD's exact tree. The header of `scripts/ci.sh` has the rules, `tests/gate-away.sh` tests them. A pass from a clean tree writes a gate record,
`<git-common-dir>/gate/<tree hash>.json`; `sh scripts/ci.sh --lookup` says whether HEAD's tree has one for this toolchain.
`scripts/release/release.mts prepare` uses the record to skip a gate that already passed, and runs only the catalogue test
when the one change since the nearest gated commit is `catalog/components.json` (a Mes pin). See `docs/parts/pkg.md`
("Fast release").

- The build is offline. Third-party crates are vendored in `vendor/boldos-crates`.
- Never run `cargo fmt` on the whole tree: the supervisor crate (`boldos/`) is not format-clean. Run
  `cargo fmt --check` for the crates that `scripts/ci.sh` lists.
- `scripts/structure.mts` refuses a ring of modules that import each other, and a `pub` item that only a test names.
- `scripts/platform-boundary.mts` counts the macOS words in product code outside `crates/bold-sys`, `crates/bold-host` and `macos/`
  or `darwin/` folders. A count may only fall; after a fall run it with `--lower`. A signal, open flag or errno written as a
  number is refused everywhere. A green count does not prove that code is portable: it finds only the words that it knows.
  What stays is in its `ALLOWED` list with the reason; an entry that is no longer needed fails too. When you break or
  shrink one of the rings there, change its entry in the same commit.
- The toolchain is pinned in `rust-toolchain.toml` (rustup reads it for every cargo run here). A fresh box needs
  `rustup toolchain install` once, with network. To bump it: one planned commit that raises `channel` and fixes the
  new lints in the same lane, with the gate passing.
- A generated file is made by its script, never by hand: `docs/schemas/*` (`boldos schema --write docs/schemas`),
  the dashboard bundle (`scripts/web-ui.sh`), the golden transcript of helperd (its test says how).

## Unsafe code

- All new code is safe Rust. No new `unsafe`, `extern "C"` or `static mut`.
- `unsafe` may live in one crate only, `crates/bold-sys`: `posix.rs` has the calls of each Unix, `darwin.rs` those of macOS and iOS.
  `src/lib.rs` holds the one `allow(unsafe_code)` of the crate. Every other workspace member forbids unsafe code, `boldos` too since 2026-12-20 (its calls moved to
  bold-sys; `posix_spawn` and signal(3) go through nix). bold-sys depends on rustix and nix and declares only what
  they lack. It is not a fork of either.
- bold-sys has a site list, `crates/bold-sys/unsafe-sites.txt`. `scripts/rust-safety.sh` counts the sites as tokens
  and compares them with the list. A count may only go down.
- The workspace total has a ceiling, `WORKSPACE_MAX` in `scripts/rust-safety.sh`. Only the owner raises it, one
  named site at a time. Each raise is in `docs/decisions.md`.
- `tests/rust-safety-selftest.sh` proves that the gate catches each known bypass.
- A call with no safe wrapper in std, rustix or nix goes to the owner. It never gets an `allow`.

## Style

- Prefer small pure functions. Keep effects (files, processes, the clock) at the edges. `bold-helper-core` and
  `bold-lifeboat-contract` are the pure cores of their daemons.
- No path, URL or shell string crosses the helper socket (`docs/contract.md`).
- A test must be able to fail: add a negative control when a fixture could make wrong code pass.

## Known debt

- The supervisor crate has clippy warnings of the kind "doc list item without indentation". They are comment
  layout, not code. `scripts/ci.sh` does not run clippy with warnings denied on that crate.
- The supervisor's end-to-end test (`boldos/tests/integration.sh`) needs the s6 build. Run it by hand.
- The supervisor's TCC "responsibility disclaim" path uses a private macOS call. It is a per-row option and is off
  by default (`docs/parts/supervisor.md`).

History, with the measurements and each approved site: `docs/history/rust-quality-2026-12.md`.
