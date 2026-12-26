#!/bin/sh
# scripts/release/check-no-home-path.sh <dir>...: no file under <dir> may name a folder of the Mac that built it: the
# home folder, this checkout or the temporary folder. Such a path shows the builder's user name on every Mac, and it
# makes each program differ between two build folders, so an update restarts what did not change (docs/parts/update.md).
# It reads bytes as they are: it does not look inside a compressed file.
# Exit 0: none. 1: a path was found. 64: usage. 69: a folder is missing or cannot be read.
set -u
[ $# -gt 0 ] || { echo "usage: check-no-home-path.sh <dir>..." >&2; exit 64; }
for d in "$@"; do
  [ -d "$d" ] && [ -n "$(find "$d" -type f | head -n 1)" ] || { echo "check-no-home-path: no file in $d" >&2; exit 69; }
done
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PATHS=$({ printf '%s\n' "$ROOT"; (cd "$ROOT" && pwd -P)
  # The account's home folder, also when HOME is another one. /var/root is a real path of BoldOS's own text.
  for h in "${HOME:-}" "$(id -P | cut -d: -f9)"; do case "$h" in (/Users/?*) printf '%s\n' "$h" ;; esac; done
  t=$(getconf DARWIN_USER_TEMP_DIR) && printf '%s\n' "${t%/}"
} | sort -u | sed 's#$#/#')
found=$(LC_ALL=C grep -r -l -a -F -e "$PATHS" -- "$@"); rc=$?
case $rc in
  1) echo "check-no-home-path: no path of the build Mac in $(find "$@" -type f | wc -l | tr -d ' ') files"; exit 0 ;;
  0) printf '%s\n' "$found" | while IFS= read -r f; do
       echo "check-no-home-path: $f has $(LC_ALL=C grep -a -o -F -e "$PATHS" -- "$f" | head -n 1)" >&2; done
     exit 1 ;;
  *) echo "check-no-home-path: grep failed ($rc)" >&2; exit 69 ;;
esac
