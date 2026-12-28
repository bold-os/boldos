#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the low-battery module's scripts in a fake root. The program itself (boldos battery low) has its
# tests in crates/boldos-cli/src/low_battery.rs. Run: sh tests/modules-low-battery.sh
set -u
. "$(dirname "$0")/lib.sh"
fr=$tmp/root; state=$tmp/state; bin=$tmp/bin; data=$fr/var/boldos-root/low-battery; frag=$state/registry/root.d/low-battery.json
mkdir -p "$fr" "$state" "$bin"
mk id 'echo 0'
mk pmset 'echo " SleepDisabled 0"'
run() { c=$1; shift; PATH="$bin:$PATH" BOLD_TEST_CHASSIS="${CH:-laptop}" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/low-battery/$c.sh" "$@" 2>"$tmp/err"; }
pref() { printf '{"prefs":{"%s":"%s"}}\n' "$1" "$2" > "$state/decisions.json"; }
look() { printf '{"ts":1,"percent":%s,"plugged":%s,"drains":%s,"ma":-900,"told":null,"slept_at":null}' "$1" "$2" "$3" > "$data/status.json"; }

run apply --dry-run; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$data" ]; rc=$?; expect "apply --dry-run writes nothing" $rc
(CH=desktop; run apply); [ $? = 0 ] && [ ! -e "$frag" ]; expect "a desktop gets no row" $?
run apply; [ $? = 0 ] && cmp -s "$frag" "$root/modules/low-battery/row.json" && [ -d "$data" ]; expect "apply writes the row and the data folder" $?
plutil -convert xml1 -o /dev/null "$frag" && has "$(cat "$frag")" '"run": ["/Library/BoldOS/bin/boldos", "battery", "low"]'; expect "the row is valid JSON and runs boldos battery low" $?

o=$(run verify); [ $? = 0 ] && has "$(line "$o" mode)" '"got":"on"' && has "$(line "$o" sleep)" '"got":"5"' && has "$(line "$o" battery)" '"got":"unknown"'; expect "verify: on by default, sleep at 5, no look yet" $?
look 18 true true; has "$(line "$(run verify)" battery)" '"got":"weak-charger"'; expect "verify: a weak charger" $?
look 18 false true; has "$(line "$(run verify)" battery)" '"got":"falls"'; expect "verify: not plugged in" $?
look 48 true false; has "$(line "$(run verify)" battery)" '"got":"ok"'; expect "verify: it charges" $?
mk pmset 'echo " SleepDisabled		1"'; has "$(line "$(run verify)" sleep)" warn:; expect "verify: sleep that is turned off is a warning" $?
pref battery.sleep-at off; o=$(line "$(run verify)" sleep); has "$o" '"got":"off"' && ! has "$o" warn:; expect "verify: no sleep by choice" $?
pref battery.low off; o=$(run verify); has "$(line "$o" mode)" '"got":"off"' && [ -z "$(line "$o" battery)" ]; expect "verify: off, and nothing else is said" $?

run remove; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$data" ]; expect "remove takes all of it out" $?
summary
