#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the tcc module (modules/tcc). A fake root holds a fake watcher data folder; nothing real runs and nothing needs root.
# Run: sh tests/modules-tcc.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
fr=$tmp/root; state=$tmp/state; fb=$tmp/fakebin; calls=$tmp/calls
data=$fr/var/boldos-root/tcc
mkdir -p "$fr/Library/BoldOS/bin" "$fr/Library/LaunchDaemons" "$state" "$fb"
printf '#!/bin/sh\necho 0\n' > "$fb/id"
# launchctl: every call is recorded (the module must make none: its row is in the root supervisor tree).
printf '#!/bin/sh\necho "$@" >> "%s"\nexit 0\n' "$calls" > "$fb/launchctl"
chmod +x "$fb/id" "$fb/launchctl"
run() { c=$1; shift; PATH="$fb:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/tcc/$c.sh" "$@" 2>"$tmp/err"; }
lines() { printf '%s\n' "$1" | grep "\"check\":\"$2\""; }
frag=$state/registry/root.d/tcc.json
# A status the way the watcher writes it (one line), and its waiting.tsv.
status() { printf '{"v":1,"ts":1797661852271,"mode":"root","stream":"live","since":1,"last_line":2,"waiting_n":0,"denied_other":%s,"counts":{"requests":9}}\n' "$1" > "$data/status.json"; }

# The fragment: valid JSON, one row for the ROOT supervisor tree that runs the watcher on the root tree's folder.
cp "$root/modules/tcc/row.json" "$tmp/frag.json"
plutil -convert xml1 -o /dev/null "$tmp/frag.json" 2>/dev/null; expect "fragment: valid JSON" $?
grep -q '"id": "tcc-watch"' "$tmp/frag.json" && grep -q '"managed": "sup"' "$tmp/frag.json" && grep -q '"run": \["/Library/BoldOS/bin/boldos", "tcc", "run", "--state", "/var/boldos-root/tcc"\]' "$tmp/frag.json"; expect "fragment: one sup row that runs boldos tcc run on the root tree's folder" $?
! grep -Eq '"(env|cwd|ready|health|tree)"' "$tmp/frag.json"; expect "fragment: no env, cwd, probe or tree (a root row may set none)" $?
m=$root/modules/tcc/module.toml
grep -q '^registry_tree = "root"' "$m" && grep -q '^changes = "none"' "$m" && grep -q '^profiles = \["appliance"\]' "$m"; expect "manifest: a root-tree module, Tier 1, appliance only" $?

# dry runs change nothing.
run apply --dry-run >/dev/null; [ $? = 0 ] && [ ! -e "$frag" ] && [ ! -e "$calls" ] && [ -z "$(ls -A "$state")" ]; expect "apply --dry-run writes nothing and calls no launchctl" $?
run remove --dry-run >/dev/null; [ $? = 0 ] && [ ! -e "$calls" ]; expect "remove --dry-run changes nothing" $?
run plan >/dev/null; [ $? = 0 ] && has "$(cat "$tmp/err")" "answers no prompt" && has "$(cat "$tmp/err")" "workstation profile has no root tree"; expect "plan says it answers no prompt and does not apply to the workstation profile" $?

# apply: one row, no LaunchDaemon, the same bytes twice, a folder only root and the admin group read.
run apply >/dev/null; rc=$?
[ $rc = 0 ] && [ -f "$frag" ] && cmp -s "$frag" "$tmp/frag.json"; expect "apply writes the registry fragment (root.d/tcc.json)" $?
[ ! -e "$calls" ]; expect "apply calls no launchctl (the row is in the root supervisor tree)" $?
cp "$frag" "$tmp/frag1"; run apply >/dev/null; cmp -s "$frag" "$tmp/frag1"; expect "apply twice gives the same fragment" $?
rm -rf "$data"; ( umask 022; run apply >/dev/null )
[ -d "$data" ] && [ "$(stat -f %Lp "$data")" = 750 ]; expect "apply makes the data folder mode 750 (it names the programs that asked)" $?
printf '#!/bin/sh\necho 501\n' > "$tmp/id501"; mkdir -p "$tmp/fb501"; cp "$tmp/id501" "$tmp/fb501/id"; chmod +x "$tmp/fb501/id"
PATH="$tmp/fb501:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/tcc/apply.sh" >/dev/null 2>&1; [ $? != 0 ]; expect "apply as a normal user is refused" $?

# remove: takes the fragment out and keeps the record.
printf 'x\n' > "$data/events.jsonl"
run remove >/dev/null; [ $? = 0 ] && [ ! -e "$frag" ] && [ -f "$data/events.jsonl" ]; expect "remove takes the fragment out and leaves the data folder" $?

# verify: off until the owner turns it on; then no status is absent and the prompt state unknown, all info.
rm -f "$data/status.json" "$data/waiting.tsv"
o=$(run verify); has "$(line "$o" watcher)" '"got":"off"'; expect "verify: tcc.watch not set reads off" $?
printf '{"prefs":{"tcc.watch":"on"}}\n' > "$state/decisions.json"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" watcher)" '"got":"absent"' && has "$(line "$o" prompt)" '"got":"unknown"' && ! has "$o" '"ok":false'; expect "verify: no status reads absent, and whether a prompt waits is unknown" $?
# fresh, nothing waits, nothing refused.
status 0; : > "$data/waiting.tsv"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" watcher)" '"got":"fresh"' && has "$(line "$o" watcher)" 'root, stream live' && has "$(line "$o" prompt)" '"got":"none"' && has "$(line "$o" denied)" '"got":"0"'; expect "verify: fresh, no prompt waits, nothing refused" $?
# the log stream ended and starts again: the empty list says nothing.
sed 's/"stream":"live"/"stream":"restarting"/' "$data/status.json" > "$tmp/st" && cp "$tmp/st" "$data/status.json"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" watcher)" 'stream restarting' && has "$(line "$o" prompt)" '"got":"unknown"' && ! has "$o" '"ok":false'; expect "verify: with no live stream, whether a prompt waits is unknown" $?
# two prompts wait: one high-severity warning each, never red, with the age, the program and the service.
now_ms=$(( $(date +%s) * 1000 ))
tab=$(printf '\t')
printf '%s%sAutomation%s/bin/sh\n%s%sScreen & System Audio Recording%s/opt/app/agent\n' $((now_ms - 7500000)) "$tab" "$tab" $((now_ms - 30000)) "$tab" "$tab" > "$data/waiting.tsv"
status 2
o=$(run verify); rc=$?
w=$(lines "$o" prompt)
[ $rc = 0 ] && [ "$(printf '%s\n' "$w" | wc -l | tr -d ' ')" = 2 ] && ! has "$o" '"ok":false'; expect "verify: one prompt line per waiting prompt, and none is red" $?
has "$w" 'waits for a person for 2 h 5 min: /bin/sh asks for Automation' && has "$w" '"severity":"high"' && has "$w" '/opt/app/agent asks for Screen & System Audio Recording'; expect "verify: a prompt line names its age, the program and the service, severity high" $?
has "$(line "$o" denied)" '"got":"2"' && has "$(line "$o" denied)" '"severity":"low"'; expect "verify: refused programs outside macOS are a low-severity fact" $?
# a stale status names no prompt (the list may be old): unknown.
touch -t 202001010000 "$data/status.json"
o=$(run verify); rc=$?
[ $rc = 0 ] && has "$(line "$o" watcher)" '"got":"stale"' && has "$(line "$o" watcher)" 'warn:' && has "$(line "$o" prompt)" '"got":"unknown"' && ! has "$o" '"ok":false'; expect "verify: an old status warns, and its prompt list is not trusted" $?
# off by the owner's choice.
printf '{"prefs":{"tcc.watch":"off"}}\n' > "$state/decisions.json"
o=$(run verify); has "$(line "$o" watcher)" '"got":"off"'; expect "verify: tcc.watch off reads off" $?
rm -f "$state/decisions.json"

summary
