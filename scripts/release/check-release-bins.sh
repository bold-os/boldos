#!/bin/sh
# check-release-bins.sh <release dir> <name>...: every name must be an executable file in <release dir>/bin.
# build-pkg runs it on the built release with the names that get a launcher copy in /Library/BoldOS/bin, so a
# launcher can never point at a program the release does not carry (0.1.18: bold-lifeboat was launched, not copied).
# tests/pkg-scripts.sh runs it on a fake release. POSIX sh.
set -u
[ $# -ge 2 ] || { echo "usage: check-release-bins.sh <release dir> <name>..." >&2; exit 64; }
rel=$1; shift
missing=""
for n in "$@"; do
  if [ ! -f "$rel/bin/$n" ] || [ ! -x "$rel/bin/$n" ]; then missing="$missing $n"; fi
done
if [ -n "$missing" ]; then
  echo "check-release-bins: launched but not in $rel/bin:$missing" >&2
  exit 1
fi
echo "check-release-bins: all $# launched programs are in the release"
