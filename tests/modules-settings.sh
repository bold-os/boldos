#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the modules that change a setting (power, boot, name), on the lessons of the Opsek audit
# (docs/history/prior-art/opsek.md): a dry run writes nothing, the first saved value is never overwritten, remove
# puts it back, and a step that turns something off first says so in one plain line.
# Every command is a fake on PATH (pmset, launchctl, fdesetup, scutil, id) and the state is a temp directory:
# nothing runs against this Mac and nothing needs root.
# Run: sh tests/modules-settings.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

fake=$tmp/fake; bin=$tmp/bin; state=$tmp/state; mkdir -p "$fake/pm" "$bin"
mk id 'echo 0'
# pmset: each AC value is a file under fake/pm. A set is logged and stored.
mk pmset 'case "$1 $2" in
  "-g custom") echo "AC Power:"; for f in '"$fake"'/pm/*; do [ -e "$f" ] && echo " $(basename "$f") $(cat "$f")"; done ;;
  "-g cap") echo "Capabilities for AC Power:"; for f in '"$fake"'/pm/*; do [ -e "$f" ] && echo " $(basename "$f")"; done ;;
  "-g batt") ;;
  -a*|-c*) echo "pmset $*" >> '"$fake"'/set.log; printf "%s" "$3" > '"$fake"'/pm/"$2" ;;
esac'
mk launchctl 'case "$1" in
  print-disabled) printf "\t\t\"com.openssh.sshd\" => %s\n" "$(cat '"$fake"'/sshd)" ;;
  print) [ "$(cat '"$fake"'/sshd)" = enabled ] ;;
  enable|disable) echo "launchctl $*" >> '"$fake"'/set.log; echo "$1d" > '"$fake"'/sshd ;;
  *) echo "launchctl $*" >> '"$fake"'/set.log ;;
esac'
mk fdesetup 'echo "FileVault is Off."'
mk scutil 'case "$1" in --get) cat '"$fake"'/lhn ;; --set) echo "scutil $*" >> '"$fake"'/set.log ;; esac'
PATH="$bin:$PATH"; export PATH BOLD_TEST_CHASSIS=desktop

run() { m=$1; c=$2; shift 2; BOLD_STATE=$state sh "$root/modules/$m/$c.sh" "$@" 2>"$tmp/err"; }
reset() {
  rm -rf "$state" "$fake/pm" "$fake/set.log"; mkdir -p "$state" "$fake/pm"
  for k in sleep disksleep displaysleep womp autorestart; do echo 1 > "$fake/pm/$k"; done
  echo disabled > "$fake/sshd"; echo Old-Mac > "$fake/lhn"
}
# nothing_written: no set call, and nothing under the state root (an empty dir stays empty)
nothing_written() { [ ! -e "$fake/set.log" ] && [ -z "$(ls -A "$state")" ]; }

# ---------------------------------------------------------------- a dry run writes nothing
reset
for m in power boot; do
  run $m apply --preset server --dry-run; nothing_written; expect "$m: apply --dry-run sets nothing and saves nothing" $?
done
run name apply --preset server --name lab --dry-run; nothing_written; expect "name: apply --dry-run sets nothing and saves nothing" $?
grep -q 'this changes the address: Old-Mac.local becomes' "$tmp/err"; expect "name: the dry run names the address change" $?
# Negative control: a real apply does write, so the probe above can see a write.
run power apply --preset server; [ -s "$fake/set.log" ] && [ -s "$state/modules/power/prior" ]; expect "power: a real apply writes (control)" $?

# ---------------------------------------------------------------- the first saved value is kept
reset
run power apply --preset server
first=$(cat "$state/modules/power/prior")
echo 5 > "$fake/pm/sleep"                       # someone changes it after BoldOS
run power apply --preset server
[ "$(cat "$state/modules/power/prior")" = "$first" ]; expect "power: a second apply never overwrites the saved values" $?
grep -q '^sleep 1$' "$state/modules/power/prior"; expect "power: the saved value is the one from before the first change" $?
run power remove
grep -q 'this turns on: sleep' "$tmp/err"; expect "power: remove says the Mac can sleep again" $?
[ "$(cat "$fake/pm/sleep")" = 1 ] && [ "$(cat "$fake/pm/womp")" = 1 ] && [ ! -e "$state/modules/power" ]; expect "power: remove restores the saved values and forgets them" $?

reset
run boot apply --preset server
[ "$(cat "$fake/sshd")" = enabled ]; expect "boot: apply turned Remote Login on (control)" $?
run boot apply --preset server                  # a second apply, now with Remote Login on
grep -q '^sshd_enabled disabled$' "$state/modules/boot/prior"; expect "boot: the saved Remote Login state is the first one (off)" $?
mk fdesetup 'echo "FileVault is On."'            # the owner turns FileVault on after the apply
run boot verify --preset server | grep -q '"check":"filevault","want":"info","got":"FileVault is On.","ok":true'; expect "boot: FileVault changed after the apply is a fact, not red" $?
mk fdesetup 'echo "FileVault is Off."'

# ---------------------------------------------------------------- remove names what it turns off, in one line
reset
echo enabled > "$fake/sshd"; echo 1 > "$fake/pm/autorestart"
mkdir -p "$state/modules/boot"; printf 'sshd_enabled disabled\nsshd_loaded no\nautorestart 0\nscope -a\n' > "$state/modules/boot/prior"
run boot remove --dry-run
[ "$(grep -c 'this turns off: SSH to this Mac (open sessions can end), restart after power loss, as before BoldOS' "$tmp/err")" = 1 ]; expect "boot: remove --dry-run names what it turns off, in one line" $?
[ ! -s "$fake/set.log" ] && [ -e "$state/modules/boot/prior" ]; expect "boot: remove --dry-run changes nothing and keeps the saved values" $?

# With remote-login unmanaged, an SSH that the owner turned on after the apply stays on; autorestart still goes back.
printf '{"v":1,"preset":"server","prefs":{"remote-login":"unmanaged"}}\n' > "$state/decisions.json"
run boot remove
[ "$(cat "$fake/sshd")" = enabled ] && [ "$(cat "$fake/pm/autorestart")" = 0 ] && ! grep -q launchctl "$fake/set.log"; expect "boot: remove leaves Remote Login alone when it is unmanaged" $?

# ---------------------------------------------------------------- the personal preset (the owner's own Mac)
# helperd runs power, boot and name there only when the owner sets allow.<name> on; a script still reads the preset's
# defaults (personal_default in modules/lib/common.sh).
reset
. "$root/modules/power/plan.sh"
[ "$(power_plan personal)" = "$(power_plan shared)" ]; expect "power: the personal plan is the shared one (AC only)" $?
run power apply --preset personal --dry-run; nothing_written; expect "power: personal --dry-run writes nothing" $?
run power apply --preset desktop --dry-run; [ $? = 2 ]; expect "power: an unknown preset is refused" $?
# boot under personal: the preset's remote-login default is unmanaged, so Remote Login is left alone; autorestart is set.
echo 0 > "$fake/pm/autorestart"
run boot apply --preset personal
[ "$(cat "$fake/sshd")" = disabled ]; expect "boot: personal leaves Remote Login alone (remote-login unmanaged by default)" $?
[ "$(cat "$fake/pm/autorestart")" = 1 ]; expect "boot: personal with the module allowed sets autorestart" $?
# The owner's own value wins over the preset's default.
reset
printf '{"v":1,"preset":"personal","prefs":{"remote-login":"on"}}\n' > "$state/decisions.json"
run boot apply --preset personal
[ "$(cat "$fake/sshd")" = enabled ]; expect "boot: personal with remote-login on (the owner's value) turns it on" $?
# The same script under server is unchanged (control).
reset
run boot apply --preset server
[ "$(cat "$fake/sshd")" = enabled ]; expect "boot: server still turns Remote Login on (control)" $?
# autologin: personal says once that auto-login is not asked.
reset
mk defaults 'exit 1'
out=$(BOLD_STATE=$state BOLD_TEST_CONSOLE=/dev/null sh "$root/modules/autologin/verify.sh" --preset personal 2>/dev/null)
printf '%s\n' "$out" | grep -q '"check":"personal_note","want":"info","got":"not asked","ok":true'; expect "autologin: personal says auto-login is not asked" $?
out=$(BOLD_STATE=$state BOLD_TEST_CONSOLE=/dev/null sh "$root/modules/autologin/verify.sh" --preset server 2>/dev/null)
! printf '%s\n' "$out" | grep -q personal_note; expect "autologin: server has no personal line (control)" $?

summary
