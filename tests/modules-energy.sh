#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the energy module (modules/energy). A fake bold-power sits in a fake root; nothing real runs and nothing needs root.
# Run: sh tests/modules-energy.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
fr=$tmp/root; state=$tmp/state; mkdir -p "$fr/Library/BoldOS/bin" "$fr/var/boldos/energy" "$state"
run() { c=$1; shift; BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/energy/$c.sh" "$@" 2>"$tmp/err"; }
power() { printf '#!/bin/sh\necho %s\n' "'$1'" > "$fr/Library/BoldOS/bin/bold-power"; chmod +x "$fr/Library/BoldOS/bin/bold-power"; }

# The fragment is JSON with one supervised row that runs as the supervisor's user, under /Library/BoldOS.
cp "$root/modules/energy/row.json" "$tmp/frag.json"
plutil -convert xml1 -o /dev/null "$tmp/frag.json" 2>/dev/null; expect "fragment: valid JSON" $?
grep -q '"managed": "sup"' "$tmp/frag.json" && grep -q '"run": \["/Library/BoldOS/bin/boldos", "energy", "run"\]' "$tmp/frag.json"; expect "fragment: one sup row that runs boldos energy run" $?

# apply and remove under --dry-run change nothing.
run apply --dry-run >/dev/null; [ $? = 0 ] && [ -z "$(ls -A "$state")" ]; expect "apply --dry-run writes nothing" $?
run remove --dry-run >/dev/null; [ $? = 0 ] && [ -z "$(ls -A "$state")" ]; expect "remove --dry-run writes nothing" $?

# apply (as a fake root) writes the fragment and the data folder; remove takes the fragment out and keeps the data.
mkdir -p "$tmp/fakebin"; printf '#!/bin/sh\necho 0\n' > "$tmp/fakebin/id"; chmod +x "$tmp/fakebin/id"
PATH="$tmp/fakebin:$PATH" run apply >/dev/null; rc=$?
[ $rc = 0 ] && [ -f "$state/registry/registry.d/energy.json" ] && cmp -s "$state/registry/registry.d/energy.json" "$tmp/frag.json"; expect "apply writes the registry fragment" $?
PATH="$tmp/fakebin:$PATH" run apply >/dev/null; expect "apply twice is the same" $?
# _boldsvc owns /var/boldos: a link that it puts in place of the data folder never gets its target's mode changed by root.
mkdir -m 700 "$tmp/target"; mv "$fr/var/boldos/energy" "$tmp/energy.kept"; ln -s "$tmp/target" "$fr/var/boldos/energy"
PATH="$tmp/fakebin:$PATH" run apply >/dev/null; [ $? != 0 ] && [ "$(stat -f %Lp "$tmp/target")" = 700 ]; expect "apply refuses a link in place of the data folder" $?
rm "$fr/var/boldos/energy"; mv "$tmp/energy.kept" "$fr/var/boldos/energy"
run remove >/dev/null; [ $? = 0 ] && [ ! -e "$state/registry/registry.d/energy.json" ] && [ -d "$fr/var/boldos/energy" ]; expect "remove takes the fragment out and leaves the data" $?

# verify: a good reading, a fresh store, the cost estimate off (the default).
power '{"keys":{},"scope":"system","source":"smc:PSTR","t":1.0,"watts":12.4}'
: > "$fr/var/boldos/energy/minutes.jsonl"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" reader)" '12.4 W from smc:PSTR' && has "$(line "$o" store)" '"got":"fresh"' && has "$(line "$o" price)" '"got":"off"'; expect "verify: reader, fresh store and the cost estimate off" $?
# A stale store is a warning line, never a failure.
touch -t 202001010000 "$fr/var/boldos/energy/minutes.jsonl"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" store)" 'warn:' && ! has "$o" '"ok":false'; expect "verify: a stale store warns and does not fail" $?
# A Mac with no reading is an info line.
power '{"keys":{},"reason":"no sane power value","t":1.0,"watts":null}'
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" reader)" 'no reading on this Mac' && has "$(line "$o" store)" 'nothing to store'; expect "verify: no reading is info, not a fault" $?
# The owner's price and measuring off read back.
printf '{"v":1,"prefs":{"energy.cost":"on","energy.price":"0.15","energy.measure":"off"}}\n' > "$state/decisions.json"
power '{"keys":{},"scope":"system","source":"smc:PSTR","t":1.0,"watts":12.4}'
o=$(run verify)
has "$(line "$o" price)" '"got":"owner"' && has "$(line "$o" store)" '"got":"off"'; expect "verify: your price and measuring off are read from the preferences" $?
rm -f "$fr/Library/BoldOS/bin/bold-power"; o=$(run verify)
has "$(line "$o" reader)" '"got":"absent"'; expect "verify: no bold-power reads absent" $?
summary
