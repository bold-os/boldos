#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the net module's scripts in a fake root. The program itself (boldos net run) has its
# tests in crates/boldos-cli/src/net.rs. Run: sh tests/modules-net.sh
set -u
. "$(dirname "$0")/lib.sh"
fr=$tmp/root; state=$tmp/state; bin=$tmp/bin; data=$fr/var/boldos-root/net; frag=$state/registry/root.d/net.json
mkdir -p "$fr" "$state" "$bin"
mk id 'echo 0'
run() { c=$1; shift; PATH="$bin:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/net/$c.sh" "$@" 2>"$tmp/err"; }
pref() { printf '{"prefs":{"net.repair":"%s"}}\n' "$1" > "$state/decisions.json"; }

run apply --dry-run; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$data" ]; rc=$?; expect "apply --dry-run writes nothing" $rc
run apply; [ $? = 0 ] && cmp -s "$frag" "$root/modules/net/row.json" && [ -d "$data" ]; expect "apply writes the row and the data folder" $?
plutil -convert xml1 -o /dev/null "$frag" && has "$(cat "$frag")" '"run": ["/Library/BoldOS/bin/boldos", "net", "run"]'; expect "the row is valid JSON and runs boldos net run" $?

o=$(run verify); [ $? = 0 ] && has "$(line "$o" mode)" '"got":"off"' && [ -z "$(line "$o" link)" ]; expect "verify: off by default, and nothing else is said" $?
pref dry; o=$(run verify); [ $? = 0 ] && has "$(line "$o" link)" '"got":"unknown"' && has "$(line "$o" link)" warn:; expect "verify: no look yet is unknown" $?
printf '{"v":1,"ts":1,"state":"link-down","why":"Wi-Fi (en1): the router does not answer","repairs":[1800000000,1800000240],"entries":[{"ts":1,"kind":"state","text":"x"}]}' > "$data/status.json"
o=$(run verify); [ $? = 0 ] && has "$(line "$o" link)" '"got":"link-down"' && has "$(line "$o" link)" 'router does not answer' && has "$(line "$o" repairs)" '"got":"2"'; expect "verify: the last look and the repairs, never red" $?
touch -t 202001010000 "$data/status.json"; has "$(line "$(run verify)" link)" '"got":"unknown"'; expect "verify: an old look is not believed" $?

run remove; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$data" ]; expect "remove takes all of it out" $?
summary
