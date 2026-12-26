#!/bin/sh
# scripts/release/catalog-json.sh: build the release catalogue (docs/history/architecture-v0.1.md section 9).
#
#   sh scripts/release/catalog-json.sh <catalog dir> <out dir>
#
# Joins every <catalog dir>/native/<id>/app.json, in name order, into <out dir>/catalog.json as
# {"format":1,"apps":[...]} and copies <catalog dir>/components.json next to it. No JSON parser runs here:
# each app.json is a whole JSON object, written by hand, and helperd checks the result strictly
# (bold-helperd --check-catalog <out dir>; build-pkg runs it).
set -eu
[ $# -eq 2 ] || { echo "usage: catalog-json.sh <catalog dir> <out dir>" >&2; exit 64; }
src=$1 out=$2
[ -f "$src/components.json" ] || { echo "catalog-json: no $src/components.json" >&2; exit 1; }
mkdir -p "$out"
tmp="$out/.catalog.json.tmp.$$"
{
  printf '{"format":1,"apps":[\n'
  sep=''
  for f in "$src"/native/*/app.json; do
    [ -f "$f" ] || continue
    printf '%s' "$sep"
    cat "$f"
    sep=','
  done
  printf ']}\n'
} > "$tmp"
mv -f "$tmp" "$out/catalog.json"
cp "$src/components.json" "$out/components.json"
chmod 0644 "$out/catalog.json" "$out/components.json"
