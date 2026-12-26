#!/bin/sh
# Offline checks for the preowned app definition and build script. No build, no network.
set -u
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fails=0
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
A="$root/catalog/native/preowned/app.json"; B="$root/scripts/release/build-preowned"

/usr/bin/python3 -I -m json.tool "$A" >/dev/null 2>&1 && ok "app.json is valid JSON" || bad "app.json is not valid JSON"
for k in '"bundled": "preowned"' '"id": "preowned-speech"' '"session_agent": {' '"managed": "sup"'; do
  grep -q "$k" "$A" || bad "app.json lacks $k"
done
# Every port is loopback: no row or agent binds another host.
[ "$(grep -c -- '"--host", "127.0.0.1"' "$A")" = 2 ] && ok "both instances bind 127.0.0.1" || bad "an instance does not bind 127.0.0.1"
# The two instances use different ports.
[ "$(grep -o -- '"--port", "[0-9]*"' "$A" | sort -u | wc -l | tr -d ' ')" = 2 ] && ok "two distinct ports" || bad "the ports collide"

# The tarball pin: the right digest passes, a wrong one fails (negative control).
printf 'x' > "$tmp/f"; good=$(shasum -a 256 "$tmp/f" | cut -d' ' -f1)
sh "$B" --check-sha "$tmp/f" "$good" 2>/dev/null && ok "pin check accepts the right digest" || bad "pin check refused the right digest"
if sh "$B" --check-sha "$tmp/f" 0000 2>/dev/null; then bad "pin check accepted a wrong digest"; else ok "pin check refuses a wrong digest"; fi

[ "$fails" = 0 ] && echo "preowned-build: all passed" || { echo "preowned-build: $fails failed"; exit 1; }
