#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the battery module (modules/battery). A fake bold-power, launchctl and id sit in a fake root; nothing real runs.
# Run: sh tests/modules-battery.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
fr=$tmp/root; state=$tmp/state; fb=$tmp/fakebin; calls=$tmp/calls
mkdir -p "$fr/Library/BoldOS/bin" "$fr/Library/LaunchDaemons" "$state" "$fb"
printf '#!/bin/sh\necho 0\n' > "$fb/id"
# launchctl: print succeeds only for a label listed in $tmp/loaded; every call is recorded.
printf '#!/bin/sh\necho "$@" >> "%s"\nif [ "$1" = print ]; then grep -qx "${2#system/}" "%s" 2>/dev/null; exit $?; fi\nexit 0\n' "$calls" "$tmp/loaded" > "$fb/launchctl"
chmod +x "$fb/id" "$fb/launchctl"
run() { c=$1; shift; PATH="$fb:$PATH" BOLD_TEST_CHASSIS=laptop BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/battery/$c.sh" "$@" 2>"$tmp/err"; }
power() { printf '#!/bin/sh\nif [ "$1 $2" = "charge status" ]; then echo %s; else echo "$@" >> "%s"; fi\n' "'$1'" "$tmp/power-calls" > "$fr/Library/BoldOS/bin/bold-power"; chmod +x "$fr/Library/BoldOS/bin/bold-power"; }
frag=$state/registry/root.d/battery.json

# dry runs change nothing.
run apply --dry-run >/dev/null; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$calls" ]; expect "apply --dry-run writes nothing and calls no launchctl" $?
run remove --dry-run >/dev/null; [ $? = 0 ] && [ ! -e "$calls" ]; expect "remove --dry-run changes nothing" $?

# apply writes one row for the ROOT supervisor tree and no LaunchDaemon: no plist, no launchctl call. A second apply gives the same bytes.
run apply >/dev/null; rc=$?
[ $rc = 0 ] && [ -f "$frag" ] && grep -q '"id": "battery"' "$frag" && grep -q '"managed": "sup"' "$frag" && grep -q '/Library/BoldOS/bin/boldos' "$frag" && grep -q '"battery", "run"' "$frag"; expect "apply writes the battery row fragment" $?
plutil -convert xml1 -o /dev/null "$frag" 2>/dev/null; expect "the fragment is valid JSON" $?
[ ! -e "$fr/Library/LaunchDaemons/co.boldos.battery.plist" ] && [ ! -e "$calls" ]; expect "apply writes no LaunchDaemon and calls no launchctl (the row is in the root supervisor tree)" $?
cp "$frag" "$tmp/frag1"; run apply >/dev/null; cmp -s "$frag" "$tmp/frag1"; expect "apply twice gives the same fragment" $?
[ -d "$fr/var/boldos-root/battery" ]; expect "apply makes the controller's data folder under /var/boldos-root" $?

# remove: takes the fragment out, turns charging on through bold-power.
power '{"charging":false,"family":"CHTE","keys":["CHTE"],"native_limit":100,"on_ac":true,"percent":80.0,"t":1.0,"temp_c":null,"window":null}'
run remove >/dev/null; rc=$?
[ $rc = 0 ] && [ ! -e "$frag" ] && grep -qx 'charge set on' "$tmp/power-calls"; expect "remove takes the fragment out and turns charging on" $?
[ ! -d "$fr/var/boldos-root/battery" ]; expect "remove takes the data folder out" $?

# verify: a held charge, a switch family, no conflict, Apple's limit read.
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" method)" '"got":"switch"' && has "$(line "$o" holding)" '"got":"yes"' && has "$(line "$o" conflict)" '"got":"none"' && has "$(line "$o" native_limit)" 'report only'; expect "verify: method, holding, conflict and native_limit" $?
# With no usable key and Apple's limit at 100, verify says what to set.
power '{"charging":true,"family":"none","keys":[],"native_limit":100,"on_ac":true,"percent":80.0,"t":1.0,"temp_c":null,"window":null}'
o=$(run verify); has "$(line "$o" native_limit)" 'Charge Limit to 80%' && has "$(line "$o" method)" 'use the native limit'; expect "verify: no key says to set the native limit" $?
# The native family: the method line says macOS holds it, and the holding window is the step, not the raw limit.
power '{"charging":false,"family":"native","gated":["bfF0"],"keys":[],"native":{"enabled":true,"exact":false,"limit":80,"override":false,"stepped_back":null,"steps":[80,85,90,95,100],"supported":true,"target":80},"native_limit":80,"on_ac":true,"percent":80.0,"t":1.0,"temp_c":31.0,"window":null}'
o=$(run verify); [ $? = 0 ] && has "$(line "$o" method)" '"got":"native"' && has "$(line "$o" holding)" '"got":"yes"'; expect "verify: the native family is named and its step is the window" $?
# Over the limit and below the window are info lines, never a failure.
power '{"charging":false,"family":"bf","keys":["bfF0"],"native_limit":80,"on_ac":true,"percent":93.0,"t":1.0,"temp_c":31.0,"window":[75,80]}'
o=$(run verify); [ $? = 0 ] && has "$(line "$o" holding)" '"got":"above"' && has "$(line "$o" method)" 'firmware holds'; expect "verify: above the limit is info, not a fault" $?
# Another controller with its daemon loaded is named; the plist alone is not enough.
: > "$fr/Library/LaunchDaemons/com.apphousekitchen.aldente-pro.helper.plist"
o=$(run verify); has "$(line "$o" conflict)" '"got":"none"'; expect "verify: an installed but unloaded AlDente is no conflict" $?
echo com.apphousekitchen.aldente-pro.helper > "$tmp/loaded"
o=$(run verify); has "$(line "$o" conflict)" '"got":"AlDente"'; expect "verify: a loaded AlDente is named" $?
# A desktop: no battery.
power '{"charging":null,"family":"none","keys":[],"native_limit":null,"on_ac":null,"percent":null,"t":1.0,"temp_c":null,"window":null}'
o=$(run verify); has "$(line "$o" method)" 'no battery'; expect "verify: no battery reads none" $?
rm -f "$fr/Library/BoldOS/bin/bold-power"; o=$(run verify); has "$(line "$o" method)" '"got":"absent"'; expect "verify: no bold-power reads absent" $?
summary
