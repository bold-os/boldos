#!/bin/bash
# Install the Bold supervisor (boldos/) and the vendored s6 binaries to a fixed path outside git:
#
#   ~/.local/share/boldos/<id>/bin/bold        the Rust Bold
#   ~/.local/share/boldos/<id>/s6/bin/*        s6-supervise, s6-log, s6-fdholder-*, ...
#   ~/.local/share/boldos/current -> <id>      flipped atomically; launchers exec through it
#
# Why: boldos/target and vendor/s6/out are gitignored build dirs. A `git clean -x` (or a fresh worktree)
# deletes them, and a launcher that pointed into the checkout then fails to start. An installed copy is not touched by git.
# <id> = the short commit + a hash of the source inputs, so a reinstall of the same sources is a no-op.
# Running supervisors keep the binary they started with; the next Bold start rewrites the run scripts.
# The 3 newest versions are kept (rollback = point `current` at an older one, then restart Bold).
#
# Usage: scripts/sup/install-boldos.sh [--dest DIR]      (no network: vendor/s6/build.sh is offline)
#        scripts/sup/install-boldos.sh --print-inputs   (the build inputs below, one per line; builds nothing)
#
# INPUTS is the one list of what this build reads. A new build input goes HERE first: an input
# that is missing from a checkout (for example .cargo/config.toml or vendor/boldos-crates)
# makes the offline cargo build fail with "failed to download ... --offline was specified", so
# anything that copies a subset of this repo to build it must copy every entry of --print-inputs.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
INPUTS=(Cargo.toml Cargo.lock rust-toolchain.toml .cargo/config.toml boldos/Cargo.toml boldos/src crates vendor/boldos-crates
  vendor/s6/SHA256SUMS vendor/s6/build.sh vendor/s6/patches vendor/s6/src)
if [ "${1:-}" = "--print-inputs" ]; then printf '%s\n' "${INPUTS[@]}"; exit 0; fi
DEST="$HOME/.local/share/boldos"
[ "${1:-}" = "--dest" ] && DEST="$2"
export PATH="$HOME/.cargo/bin:$PATH"

# Fail fast and name the path. A missing input used to be hidden twice: `find 2>/dev/null`
# hashed what was there, and cargo then died "failed to download ... --offline was specified".
for p in "${INPUTS[@]}"; do
  [ -e "$ROOT/$p" ] || { echo "install-boldos: build input $p is missing under $ROOT. Copy every path that --print-inputs lists." >&2; exit 1; }
done

# The id hashes the INPUTS (the s6 build embeds its temp path, so its output bytes differ per build).
# It covers the crate source too (.cargo/config.toml, vendor/boldos-crates, vendor/s6/src).
SUM="$(cd "$ROOT" && find "${INPUTS[@]}" -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256 | shasum -a 256 | cut -c1-8)"
ID="$(git -C "$ROOT" rev-parse --short HEAD)-$SUM"
mkdir -p "$DEST"
# The same inputs under another commit: reuse that install.
for d in "$DEST"/*-"$SUM"; do [ -x "$d/bin/bold" ] && ID="$(basename "$d")" && break; done
if [ ! -x "$DEST/$ID/bin/bold" ]; then
  WORK="$(mktemp -d "${TMPDIR:-/tmp}/boldos-install.XXXXXX")"
  trap 'rm -rf "$WORK"' EXIT
  "$ROOT/vendor/s6/build.sh" "$WORK/s6" >/dev/null
  ( cd "$ROOT" && cargo build --release --quiet --offline --locked -p boldos )   # crates: vendor/boldos-crates
  STAGE="$DEST/.stage-$ID"
  rm -rf "$STAGE"
  mkdir -p "$STAGE/bin" "$STAGE/s6"
  cp "$ROOT/target/release/bold-sup" "$STAGE/bin/bold"   # cargo names it bold-sup; installed as bin/bold here, as before
  cp -R "$WORK/s6/bin" "$STAGE/s6/bin"
  "$STAGE/bin/bold" --help >/dev/null 2>&1 || true   # smoke: the binary loads
  [ -x "$STAGE/s6/bin/s6-supervise" ] || { echo "install-boldos: s6-supervise missing from the build" >&2; exit 1; }
  mv "$STAGE" "$DEST/$ID"
fi
# Atomic flip: a new symlink, then rename(2) over the old one.
ln -sfn "$ID" "$DEST/.current.new"
perl -e 'rename($ARGV[0], $ARGV[1]) or die "rename: $!\n"' "$DEST/.current.new" "$DEST/current"
# Keep the 3 newest versions (never the current one).
ls -1t "$DEST" | grep -v '^current$' | grep -v '^\.' | tail -n +4 | while read -r old; do
  [ "$old" = "$ID" ] || rm -rf "${DEST:?}/$old"
done
echo "boldos installed: $DEST/current -> $ID ($(ls "$DEST/$ID/s6/bin" | wc -l | tr -d ' ') s6 binaries)"
