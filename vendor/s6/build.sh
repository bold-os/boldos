#!/bin/bash
# Build the vendored skarnet stack (skalibs, execline, s6) from the pinned tarballs in src/.
# No network. Verifies every tarball against SHA256SUMS, applies patches/, links skalibs
# statically, and puts the result into $OUT (default: vendor/s6/out, gitignored). The bytes do not depend on $OUT.
# Usage: vendor/s6/build.sh [OUT]
#   S6_SKIP_PATCHES=1 vendor/s6/build.sh OUT   builds the stock sources (qualify.sh's negative control)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:-$HERE/out}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/s6build.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
# The oldest macOS the pkg takes (scripts/release/pkg/names.sh). Without it the programs need the macOS of the Mac that
# built them: every release built on macOS 27 had an s6 that dies on macOS 26 (pipe2; the app-move VM, 2026-12-22).
# -Werror: configure must not find a function that the oldest macOS lacks (the linker alone takes it, as a weak symbol).
# S6_MIN_MACOS and S6_ARCH: build-pkg's, for a package with another floor or for Intel (docs/parts/intel.md).
MIN_MACOS_MAJOR="${S6_MIN_MACOS:-$(sed -n 's/^MIN_MACOS_MAJOR=\([0-9][0-9]*\)$/\1/p' "$HERE/../../scripts/release/pkg/names.sh")}"
[ -n "$MIN_MACOS_MAJOR" ] || { echo "s6 build: no MIN_MACOS_MAJOR in names.sh" >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET="$MIN_MACOS_MAJOR.0"
export CFLAGS="-Werror=unguarded-availability -Werror=unguarded-availability-new"
if [ "${S6_ARCH:-arm64}" != arm64 ]; then export CC="cc -arch $S6_ARCH"; fi
# The programs carry the path of their install folder. It is the one of an installed release, never $OUT: with $OUT, 14
# programs differed between two build folders, so every update restarted every service, and they named the builder's home.
PREFIX=/Library/BoldOS/current/libexec/s6
STAGE="$WORK/stage"
MAKE=/usr/bin/make   # GNU make 3.81 from the Xcode CLT is enough; a shell function named make is not

( cd "$HERE/src" && shasum -a 256 -c "$HERE/SHA256SUMS" )

SKALIBS=skalibs-2.16.0.0
EXECLINE=execline-2.10.0.0
S6=s6-2.15.1.1
for t in "$SKALIBS" "$EXECLINE" "$S6"; do tar xzf "$HERE/src/$t.tar.gz" -C "$WORK"; done
if [ "${S6_SKIP_PATCHES:-0}" = 1 ]; then
  echo "== S6_SKIP_PATCHES=1: building the UNPATCHED sources (negative control only, never ship)"
else
  ( cd "$WORK/$SKALIBS" && patch -p1 < "$HERE/patches/skalibs-iopause-select-pollin.patch" )
fi

rm -rf "$OUT"
build() {
  local dir="$1"; shift
  echo "== $dir"
  ( cd "$WORK/$dir" && ./configure "$@" > "$WORK/$dir.log" 2>&1 \
      && $MAKE -j8 >> "$WORK/$dir.log" 2>&1 && $MAKE install DESTDIR="$STAGE" >> "$WORK/$dir.log" 2>&1 ) \
    || { tail -30 "$WORK/$dir.log"; exit 1; }
}
build "$SKALIBS" --prefix="$PREFIX" --disable-shared
COMMON=(--prefix="$PREFIX" --disable-shared --with-sysdeps="$STAGE$PREFIX/lib/skalibs/sysdeps"
  --with-include="$STAGE$PREFIX/include" --with-lib="$STAGE$PREFIX/lib")
build "$EXECLINE" "${COMMON[@]}"
build "$S6" "${COMMON[@]}"
mkdir -p "$(dirname "$OUT")"
mv "$STAGE$PREFIX" "$OUT"
echo "built $(ls "$OUT/bin" | wc -l | tr -d ' ') binaries into $OUT"
