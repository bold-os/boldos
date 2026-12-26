#!/bin/sh
# Read-only check that the real module manifests are usable by helperd. It compiles modules/*/module.toml
# to JSON in a temp copy and asks `bold-helperd --check-modules` to parse them. No module script is
# executed: nothing here calls pmset, launchctl, nvram or sudo. Usage: sh tests/helperd-manifests.sh
set -u
root=$(cd "$(dirname "$0")/.." && pwd)
bin=${BOLD_HELPERD:-$root/target/debug/bold-helperd}
[ -x "$bin" ] || { echo "build it first: cargo build -p bold-helperd (looked for $bin)" >&2; exit 2; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fails=0
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

sh "$root/scripts/modules-json.sh" "$root/modules" "$tmp/modules" || bad "modules-json.sh failed"
out=$("$bin" --check-modules "$tmp/modules" 2>&1) && ok "helperd parses the real manifests" || bad "helperd refused a real manifest: $out"
for toml in "$root"/modules/*/module.toml; do
  m=$(basename "$(dirname "$toml")")
  case "$out" in *"ok   $m "*) ok "$m manifest loads" ;; *) bad "$m manifest did not load: $out" ;; esac
done

# A command that is not a plain file name must be refused (the runner never leaves the module directory).
sed 's|"apply":"apply.sh"|"apply":"../lib/common.sh"|' "$tmp/modules/power/module.json" > "$tmp/x.json" && mv "$tmp/x.json" "$tmp/modules/power/module.json"
if "$bin" --check-modules "$tmp/modules" >/dev/null 2>&1; then bad "a command outside the module directory was accepted"; else ok "a command with a path is refused"; fi

[ "$fails" = 0 ] || { echo "$fails failure(s)"; exit 1; }
echo "all passed"
