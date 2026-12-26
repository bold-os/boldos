#!/bin/sh
# tests/no-home-path.sh: scripts/release/check-no-home-path.sh, on small files. No root, no network.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T=$(mktemp -d) || exit 1
trap 'rm -rf "$T"' EXIT
FAIL=0
want() { # <exit> <name> [HOME]
  HOME="${3:-$HOME}" sh "$ROOT/scripts/release/check-no-home-path.sh" "$T/$2" > "$T/out" 2>&1; rc=$?
  if [ $rc = "$1" ]; then echo "ok   $2"; else echo "FAIL $2: exit $rc, not $1"; cat "$T/out"; FAIL=1; fi
}
file() { mkdir -p "$T/$1"; printf 'a\0%s\0b' "$2" > "$T/$1/a file"; }
# shellcheck disable=SC2016 # the text of a script, not to be filled in
file clean '/Library/BoldOS/current /Users/$1/Library /Users/Shared/x /var/root/x /tmp/x'
file home '/Users/test-builder/src/x.rs'
file checkout "$ROOT/vendor/x.rs"
file temp "$(getconf DARWIN_USER_TEMP_DIR)s6build.abc/x.c"
mkdir "$T/empty"
want 0 clean
want 1 home /Users/test-builder
want 0 home /Users/test-build
want 1 checkout
want 1 temp
want 69 empty
want 69 missing
[ $FAIL = 0 ] && echo "no-home-path: all ok"
exit $FAIL
