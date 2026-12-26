#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the cpu module (modules/cpu). A fake root holds a fake bold-cpu data folder; nothing real runs and nothing needs root.
# Run: sh tests/modules-cpu.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
fr=$tmp/root; state=$tmp/state; fb=$tmp/fakebin; calls=$tmp/calls
data=$fr/var/boldos-root/cpu
mkdir -p "$fr/Library/BoldOS/bin" "$fr/Library/LaunchDaemons" "$state" "$fb"
printf '#!/bin/sh\necho 0\n' > "$fb/id"
# launchctl: every call is recorded (the module must make none: its row is in the root supervisor tree).
printf '#!/bin/sh\necho "$@" >> "%s"\nexit 0\n' "$calls" > "$fb/launchctl"
chmod +x "$fb/id" "$fb/launchctl"
run() { c=$1; shift; PATH="$fb:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/cpu/$c.sh" "$@" 2>"$tmp/err"; }
frag=$state/registry/root.d/cpu.json
# A status the way the daemon writes it (one line), with a last row.
status() {
  printf '{"v":1,"ts":1797661852271,"pid":4242,"mode":"%s","clock":"eqos","ncpu":10,"rows":3,"last_window":{"ts":1,"busy_ms":10000,"unread":%s},"last_row":{"ts":1797661800000,"dt_ms":300000,"busy_ms":120000,"process_ms":84000,"exited_ms":30000,"kernel_ms":6000,"over_ms":0,"process_pct":70,"exited_pct":25,"kernel_pct":5,"over_pct":0,"unread":%s},"unwritten":0,"dropped":0}\n' "$1" "$2" "$3" > "$data/status.json"
}

# The fragment: valid JSON, one row for the ROOT supervisor tree, exactly the row of the plan.
cp "$root/modules/cpu/row.json" "$tmp/frag.json"
plutil -convert xml1 -o /dev/null "$tmp/frag.json" 2>/dev/null; expect "fragment: valid JSON" $?
grep -q '"id": "cpu-ledger"' "$tmp/frag.json" && grep -q '"managed": "sup"' "$tmp/frag.json" && grep -q '"run": \["/Library/BoldOS/bin/bold-cpu", "daemon", "--state", "/var/boldos-root/cpu"\]' "$tmp/frag.json"; expect "fragment: one sup row that runs bold-cpu daemon on the root tree's folder" $?
grep -q '"priority": "control"' "$tmp/frag.json" && grep -q '"stopGraceS": 5' "$tmp/frag.json" && grep -q '"rssCapMb": 64' "$tmp/frag.json" && grep -q '"writeBudgetGbDay": 1' "$tmp/frag.json"; expect "fragment: control priority, 5 s stop grace, 64 MB cap, 1 GB a day" $?
! grep -Eq '"(env|cwd|ready|health|tree)"' "$tmp/frag.json"; expect "fragment: no env, cwd, probe or tree (a root row may set none)" $?
grep -q '^registry_tree = "root"' "$root/modules/cpu/module.toml" && grep -q '^changes = "none"' "$root/modules/cpu/module.toml" && grep -q '^presets = \["server", "shared", "personal"\]' "$root/modules/cpu/module.toml"; expect "manifest: a root-tree module, Tier 1, on for every preset" $?

# dry runs change nothing.
run apply --dry-run >/dev/null; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$calls" ] && [ -z "$(ls -A "$state")" ]; expect "apply --dry-run writes nothing and calls no launchctl" $?
run remove --dry-run >/dev/null; [ $? = 0 ] && [ ! -e "$calls" ]; expect "remove --dry-run changes nothing" $?
run plan >/dev/null; [ $? = 0 ] && has "$(cat "$tmp/err")" "workstation profile has no root tree"; expect "plan says the workstation profile has no root tree" $?

# apply writes one row for the ROOT supervisor tree and no LaunchDaemon: no plist, no launchctl call. A second apply gives the same bytes.
run apply >/dev/null; rc=$?
[ $rc = 0 ] && [ -f "$frag" ] && cmp -s "$frag" "$tmp/frag.json"; expect "apply writes the registry fragment (root.d/cpu.json)" $?
[ ! -e "$fr/Library/LaunchDaemons/co.boldos.cpu.plist" ] && [ ! -e "$calls" ]; expect "apply writes no LaunchDaemon and calls no launchctl (the row is in the root supervisor tree)" $?
cp "$frag" "$tmp/frag1"; run apply >/dev/null; cmp -s "$frag" "$tmp/frag1"; expect "apply twice gives the same fragment" $?
rm -rf "$data"; ( umask 077; run apply >/dev/null )
[ -d "$data" ] && [ "$(stat -f %Lp "$data")" = 755 ]; expect "apply makes the ledger's data folder, readable by everyone (even under umask 077)" $?
[ -z "$(ls "$state/registry/root.d" | grep -v '^cpu.json$')" ]; expect "apply leaves no temp file beside the fragment" $?
# Without root, apply refuses (the fake id says 0 above; a real one says the owner's uid).
printf '#!/bin/sh\necho 501\n' > "$tmp/id501"; mkdir -p "$tmp/fb501"; cp "$tmp/id501" "$tmp/fb501/id"; chmod +x "$tmp/fb501/id"
PATH="$tmp/fb501:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/cpu/apply.sh" >/dev/null 2>&1; [ $? != 0 ]; expect "apply as a normal user is refused" $?

# remove: takes the fragment out and leaves the owner's numbers.
printf 'x\n' > "$data/cpu.jsonl"
run remove >/dev/null; rc=$?
[ $rc = 0 ] && [ ! -e "$frag" ] && [ -f "$data/cpu.jsonl" ] && [ ! -e "$calls" ]; expect "remove takes the fragment out and leaves the data folder" $?
run apply >/dev/null; [ -f "$frag" ]; expect "apply after remove puts the row back" $?

# verify: no status yet is absent (an info line, never a failure), and it names the workstation case.
rm -f "$data/status.json"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" ledger)" '"got":"absent"' && has "$(line "$o" ledger)" 'workstation profile has no root tree' && has "$(line "$o" mode)" '"got":"none"' && has "$(line "$o" accounted)" '"got":"none"' && ! has "$o" '"ok":false'; expect "verify: no status reads absent, mode none, accounted none" $?
# a fresh status from a root ledger: fresh, mode root, the last row's shares.
status root 0 0
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" ledger)" '"got":"fresh"' && has "$(line "$o" mode)" '"got":"root"' && has "$(line "$o" accounted)" 'process 70 %, exited 25 %, kernel 5 % of busy time, 0 unread'; expect "verify: fresh, root, and the last row's closure" $?
# a user-mode ledger is named, with the way to fix it.
status user 0 1100
o=$(run verify)
has "$(line "$o" mode)" '"got":"user"' && has "$(line "$o" mode)" 'the root tree should run it' && has "$(line "$o" accounted)" '1100 unread' && ! has "$(line "$o" accounted)" 'near 0'; expect "verify: a user-mode ledger is named; its unread count is not a root fault" $?
# as root a large unread count is called out, as info.
status root 0 40
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" accounted)" '40 unread; as root it should be near 0' && ! has "$o" '"ok":false'; expect "verify: as root a large unread count is called out, still info" $?
# a status older than 90 s is a warning, never a failure; one at 80 s is fresh.
touch -t 202001010000 "$data/status.json"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" ledger)" '"got":"stale"' && has "$(line "$o" ledger)" 'warn:' && ! has "$o" '"ok":false'; expect "verify: an old status warns and does not fail" $?
status root 0 0; touch -t "$(date -v-80S +%Y%m%d%H%M.%S)" "$data/status.json"
o=$(run verify); has "$(line "$o" ledger)" '"got":"fresh"'; expect "verify: 80 s old is still fresh (the line is 90 s)" $?
status root 0 0; touch -t "$(date -v-100S +%Y%m%d%H%M.%S)" "$data/status.json"
o=$(run verify); has "$(line "$o" ledger)" '"got":"stale"'; expect "verify: 100 s old is stale (negative control for the line above)" $?
# a status with no row yet.
printf '{"v":1,"ts":1,"mode":"root","rows":0,"last_window":null,"last_row":null,"unwritten":0}\n' > "$data/status.json"
o=$(run verify); has "$(line "$o" accounted)" '"got":"none"' && has "$(line "$o" mode)" '"got":"root"'; expect "verify: no closed row yet reads accounted none" $?
# the owner's choice reads back, whatever the status says.
printf '{"v":1,"prefs":{"cpu.ledger":"off"}}\n' > "$state/decisions.json"
status root 0 0
o=$(run verify)
has "$(line "$o" ledger)" '"got":"off"' && has "$(line "$o" ledger)" 'your choice'; expect "verify: cpu.ledger off is read from the preferences" $?
printf '{"v":1,"prefs":{"cpu.ledger":"on"}}\n' > "$state/decisions.json"
o=$(run verify); has "$(line "$o" ledger)" '"got":"fresh"'; expect "verify: cpu.ledger on is the default (negative control for the line above)" $?
# power hog: a note, never a warn and never a failure.
o=$(run verify); has "$(line "$o" "power hog")" 'off by default'; expect "verify: energy.hogs not set reads off" $?
printf '{"v":1,"prefs":{"energy.hogs":"on"}}\n' > "$state/decisions.json"
o=$(run verify); has "$(line "$o" "power hog")" '"got":"none"' && has "$(line "$o" "power hog")" 'nothing noted yet'; expect "verify: no hogs.json yet reads power hog none" $?
ms=$(($(date +%s) * 1000))
printf '{"v":1,"ts":'"$ms"',"on":true,"note":"Spotify has used 2.4 W for 3 h, 6 times its usual 0.4 W.","open":[{"app":"Spotify","text":"x"}]}' > "$data/hogs.json"
o=$(run verify); rc=$?
l=$(line "$o" "power hog")
[ $rc = 0 ] && has "$l" '"got":"noted"' && has "$l" 'Spotify has used 2.4 W for 3 h, 6 times its usual 0.4 W.' && has "$l" '"ok":true' && ! has "$l" 'warn' && ! has "$l" 'severity'; expect "verify: an open hog is noted, as info: no warn, no severity, no failure" $?
printf '{"v":1,"ts":1,"on":true,"note":null,"open":[]}' > "$data/hogs.json"
o=$(run verify); has "$(line "$o" "power hog")" '"got":"none"' && has "$(line "$o" "power hog")" 'not known'; expect "verify: an old hogs.json says nothing about now" $?
printf '{"v":1,"ts":'"$ms"',"on":true,"note":null,"open":[]}' > "$data/hogs.json"
o=$(run verify); has "$(line "$o" "power hog")" 'no app draws far over'; expect "verify: a fresh hogs.json with no open hog reads none" $?
printf '{"v":1,"prefs":{"energy.hogs":"off"}}\n' > "$state/decisions.json"
o=$(run verify); has "$(line "$o" "power hog")" 'off by default'; expect "verify: energy.hogs off is read from the preferences" $?
summary
