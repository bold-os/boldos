#!/bin/sh
# tests/min-macos.sh: scripts/release/check-min-macos.sh, on small programs. No root, no network.
# With `--s6` it also builds the vendored s6 the way the release does (about a minute) and checks each program of it.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/release/pkg/names.sh"
T=$(mktemp -d) || exit 1
trap 'rm -rf "$T"' EXIT
FAIL=0
next=$((MIN_MACOS_MAJOR + 1))
prog() { mkdir -p "$T/$1"; printf '%s\n' "$3" > "$T/$1.c"; shift_dir=$1; min=$2; shift 3
  xcrun clang -arch arm64 "-mmacosx-version-min=$min" "$@" -o "$T/$shift_dir/p" "$T/$shift_dir.c" || { echo "min-macos: $shift_dir did not compile" >&2; exit 1; }; }
want() { # <dir> <exit> <text in the answer>
  sh "$ROOT/scripts/release/check-min-macos.sh" "$MIN_MACOS_MAJOR" "$T/$1" > "$T/out" 2>&1; rc=$?
  if [ $rc = "$2" ] && grep -q -- "$3" "$T/out"; then echo "ok   $1"; else echo "FAIL $1: exit $rc, not $2 with '$3'"; cat "$T/out"; FAIL=1; fi
}
MAIN='#include <stdio.h>
int main(void) { return puts("ok") < 0; }'
prog fits "$MIN_MACOS_MAJOR.0" "$MAIN"
prog too-new "$next.0" "$MAIN"
prog minor "$MIN_MACOS_MAJOR.1" "$MAIN"
# As the linker leaves a function that is newer than the minimum: a weak symbol. The program starts, then calls 0.
prog weak "$MIN_MACOS_MAJOR.0" 'extern int bold_from_a_newer_macos(void) __attribute__((weak_import));
int main(int n, char **v) { (void)v; return n > 1 ? bold_from_a_newer_macos() : 0; }' -Wl,-U,_bold_from_a_newer_macos
# A dylib without the x bit beside a good program: it is loaded all the same.
prog dylib "$MIN_MACOS_MAJOR.0" "$MAIN"
xcrun clang -arch arm64 "-mmacosx-version-min=$next.0" -dynamiclib -o "$T/dylib/lib with space.dylib" "$T/fits.c" || exit 1
chmod 0644 "$T/dylib/lib with space.dylib"
mkdir "$T/empty"
want fits 0 "1 programs fit macOS $MIN_MACOS_MAJOR.0"
want too-new 1 "needs macOS $next.0"
want minor 1 "needs macOS $MIN_MACOS_MAJOR.1"
want weak 1 "uses _bold_from_a_newer_macos"
want dylib 1 "lib with space.dylib needs macOS $next.0"
want empty 69 "no program"
if [ "${1:-}" = --s6 ]; then
  bash "$ROOT/vendor/s6/build.sh" "$T/s6" > "$T/s6.log" 2>&1 || { tail -30 "$T/s6.log"; echo "min-macos: s6 does not build" >&2; exit 1; }
  mv "$T/s6/bin" "$T/s6bin"
  want s6bin 0 "programs fit"
  sh "$ROOT/scripts/release/check-no-home-path.sh" "$T/s6bin" || FAIL=1
  if grep -q '^#define SKALIBS_HASPIPE2' "$T/s6/include/skalibs/sysdeps.h"; then echo "FAIL s6: skalibs uses pipe2, which is new in macOS 27"; FAIL=1; fi
fi
[ $FAIL = 0 ] && echo "min-macos: all ok"
exit $FAIL
