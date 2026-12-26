# The harness of the module shell tests. Sourced (never run), after `set -u`, as `. "$(dirname "$0")/lib.sh"`.
# Sets root (the repo), tmp (removed at exit) and the failure count; a test ends with `summary`.
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d); trap 'chmod -R u+rwx "$tmp" 2>/dev/null; rm -rf "$tmp"' EXIT
fails=0
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
# expect <name> <condition-result: 0 = true>
expect() { if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi; }
# mk <name> <body>: a fake command in $bin.
mk() { printf '#!/bin/sh\n%s\n' "$2" > "${bin:?}/$1"; chmod +x "$bin/$1"; }
has() { case "$1" in *"$2"*) return 0 ;; *) return 1 ;; esac; }
# line <verify output> <check>: that check's line.
line() { printf '%s\n' "$1" | grep "\"check\":\"$2\"" | head -1; }
summary() { [ "$fails" = 0 ] || { echo "$fails failure(s)"; exit 1; }; echo "all passed"; }
