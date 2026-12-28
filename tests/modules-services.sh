#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the services module. macOS's own `defaults` writes the files, and the wrapper below sends each name to a file in the
# temp folder. So no setting of this Mac is read or changed.
# Run: sh tests/modules-services.sh
set -u
. "$(dirname "$0")/lib.sh"
fr=$tmp/root; state=$tmp/state; bin=$tmp/bin; h=$fr/owner
r="$fr/Library/Application Support/CrashReporter/DiagnosticMessagesHistory"
mkdir -p "$state" "$bin"; me=$(id -u)
# The scripts need root once (need_root). After that `id -u` is not 0, so that they do not call launchctl and sudo.
mk id 'case "$1" in -un) [ ! -e "'"$tmp"'/gone" ] && echo owner ;; *) if rm "'"$tmp"'/root-once" 2>/dev/null; then echo 0; else cat "'"$tmp"'/uid"; fi ;; esac'
echo "$me" > "$tmp/uid"
mk dscl '[ "$*" = ". -list /Users UniqueID" ] || exit 99; [ ! -e "'"$tmp"'/dscl-rc" ] || { cat "'"$tmp"'/dscl-out"; exit "$(cat "'"$tmp"'/dscl-rc")"; }
echo "root   0"; [ -e "'"$tmp"'/gone" ] || echo "owner   '"$me"'"'
mk launchctl 'exit 99'; mk sudo 'exit 99'
mk pkill 'echo "$*" >> "'"$tmp"'/ended"; exit 1'
mk defaults 'p="'"$h"'/"; [ "$1" != -currentHost ] || { shift; p="${p}host-"; }
[ ! -e "'"$tmp"'/noisy" ] || echo "2026-12-27 defaults[1:2] a warning" >&2
[ ! -e "'"$tmp"'/broken" ] || { echo "Could not switch to audit session" >&2; exit 1; }
v=$1; f=$2; shift 2; [ "$v" != write ] || [ "$1" != "$(cat "'"$tmp"'/stuck" 2>/dev/null)" ] || exit 0; case "$f" in "'"$fr"'"/*) ;; /*) echo "outside: $f" >> "'"$tmp"'/outside"; exit 99 ;; *) f=$p$f ;; esac
exec /usr/bin/defaults "$v" "$f" "$@"'
# A full disk: grep writes nothing and says 2.
mk grep 'if [ "$1" = -v ] && [ -e "'"$tmp"'/full" ]; then exit 2; fi; exec /usr/bin/grep "$@"'
owner() { printf '{"v":1,"owner_uid":%s}\n' "$me" > "$state/install.json"; }
owner
run() { c=$1; shift; case "$c $*" in verify*|*dry-run*) ;; *) touch "$tmp/root-once" ;; esac; PATH="$bin:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/services/$c.sh" "$@" 2>"$tmp/err"; }
want() { printf '{"v":1,"prefs":{%s},"prefs_at":{}}' "$1" > "$state/decisions.json"; }
got() { has "$(line "$(run verify)" "$1")" "\"got\":\"$2\""; }
rd() { defaults read "$1" "$2" 2>/dev/null || echo absent; }
host=$h/host-com.apple.coreservices.useractivityd
reset() {
  rm -rf "$fr" "$state/modules"; mkdir -p "$h" "$(dirname "$r")"; want ''
  defaults write "$h/com.apple.assistant.support" "Assistant Enabled" -bool true
  defaults write "$h/com.apple.assistant.support" "Other" -string stays
  defaults write "$h/com.apple.sharingd" DiscoverableMode -string "Contacts Only"
  defaults write "$r" AutoSubmit -bool true
}
all() { rd "$h/com.apple.assistant.support" "Assistant Enabled"; rd "$h/com.apple.assistant.support" Other; rd "$h/com.apple.sharingd" DiscoverableMode
  rd "$host" ActivityAdvertisingAllowed; rd "$host" ActivityReceivingAllowed; rd "$r" AutoSubmit; rd "$r" ThirdPartyDataSubmit; }

reset; a=$(all)
run verify > /dev/null; [ $? = 0 ] && got siri on && got handoff on; expect "with no preference set nothing is red" $?
run apply; [ $? = 0 ] && [ "$(all)" = "$a" ] && [ ! -e "$state/modules/services/prior" ]; expect "and apply changes nothing" $?

want '"services.siri":"off","services.handoff":"off","services.airdrop":"off","services.reports":"off"'
run verify > /dev/null; [ $? != 0 ]; expect "verify is red before the apply" $?
run apply --dry-run; [ $? = 0 ] && [ "$(all)" = "$a" ] && has "$(cat "$tmp/err")" 'turns off: Siri' && [ ! -e "$state/modules/services" ]; expect "the dry run says what stops and writes nothing" $?
run apply; [ $? = 0 ] && [ "$(all | tr '\n' ' ')" = "0 stays Off 0 0 0 0 " ]; expect "apply turns the four off, and leaves other keys" $?
[ "$(cat "$tmp/ended")" = "-x -U $me assistantd
-x -U $me sharingd
-x -U $me useractivityd" ]; expect "each of Apple's programs with a changed setting is ended once, so that it reads it" $?
rm "$tmp/ended"
run verify > /dev/null; [ $? = 0 ] && got siri off && got reports off; expect "verify is green" $?
cp "$state/modules/services/prior" "$tmp/p"; run apply; [ $? = 0 ] && cmp -s "$tmp/p" "$state/modules/services/prior"; expect "a second apply changes nothing, and keeps the first values" $?
[ ! -e "$tmp/ended" ]; expect "and ends no program" $?

# A macOS update that turns one on again shows, and the repair does not take the new value for the earlier one.
defaults write "$r" AutoSubmit -bool true; run verify > /dev/null; [ $? != 0 ]; expect "verify is red when macOS turns one on" $?
run apply; [ $? = 0 ] && [ "$(rd "$r" AutoSubmit)" = 0 ] && cmp -s "$tmp/p" "$state/modules/services/prior"; expect "apply repairs it" $?

want '"services.siri":"on","services.handoff":"off","services.airdrop":"off","services.reports":"off"'
run verify > /dev/null; [ $? != 0 ]; expect "one wanted on again is red until the apply" $?
run apply; [ $? = 0 ] && got siri on && got handoff off; expect "apply puts back that one only" $?

# The owner changed a value since: it is theirs.
defaults write "$h/com.apple.sharingd" DiscoverableMode -string Everyone
run remove; [ $? = 0 ] && [ "$(rd "$h/com.apple.sharingd" DiscoverableMode)" = Everyone ] && has "$(cat "$tmp/err")" 'you changed'; expect "remove leaves what the owner changed" $?
[ "$(rd "$host" ActivityAdvertisingAllowed)" = absent ] && [ "$(rd "$r" AutoSubmit)" = 1 ] && [ "$(rd "$r" ThirdPartyDataSubmit)" = absent ] && [ ! -e "$state/modules/services" ]; expect "remove puts back the rest, absent keys too" $?
reset; a=$(all); want '"services.siri":"off","services.handoff":"off","services.airdrop":"off","services.reports":"off"'; run apply; run remove
[ "$(all)" = "$a" ]; expect "apply and remove leave the settings as they were" $?

four='"services.siri":"off","services.handoff":"off","services.airdrop":"off","services.reports":"off"'
p=$state/modules/services/prior
# A read that fails is not "absent": nothing is saved, nothing is lost, nothing is called the owner's change.
reset; want "$four"; touch "$tmp/broken"; run apply; rc=$?; rm "$tmp/broken"
[ $rc != 0 ] && [ "$(all)" = "$a" ] && [ ! -e "$p" ]; expect "apply that cannot read saves and changes nothing" $?
run apply; cp "$p" "$tmp/p"; touch "$tmp/broken"; run remove; rc=$?; got siri unknown; k=$?; rm "$tmp/broken"
[ $rc != 0 ] && [ $k = 0 ] && cmp -s "$p" "$tmp/p"; expect "remove that cannot read fails and keeps the earlier values" $?
run remove; [ $? = 0 ] && [ "$(all)" = "$a" ]; expect "and the next remove puts them back" $?

# One setting that does not take: the whole run is undone, on a first apply and on a later one, in both directions.
reset; want "$four"; echo DiscoverableMode > "$tmp/stuck"; run apply; rc=$?
[ $rc != 0 ] && [ "$(all)" = "$a" ] && [ ! -e "$state/modules/services" ]; expect "a failed first apply leaves nothing behind" $?
rm "$tmp/stuck"; want '"services.siri":"off"'; run apply; cp "$p" "$tmp/p"; b=$(all)
want "$four"; echo DiscoverableMode > "$tmp/stuck"; run apply; rc=$?
[ $rc != 0 ] && [ "$(all)" = "$b" ] && cmp -s "$p" "$tmp/p" && [ ! -e "$p.run" ]; expect "a failed later apply goes back to the one before" $?
rm "$tmp/stuck"; run apply; b=$(all); cp "$p" "$tmp/p"; want ''; echo DiscoverableMode > "$tmp/stuck"; run apply; rc=$?; rm "$tmp/stuck"
[ $rc != 0 ] && [ "$(all)" = "$b" ] && cmp -s "$p" "$tmp/p"; expect "a failed turning on goes back too" $?

# An earlier value does not outlive its switch: the owner turned Siri on by hand, then the preference on.
reset; want '"services.siri":"off"'; run apply; /usr/bin/defaults write "$h/com.apple.assistant.support" "Assistant Enabled" -bool true; want ''
run verify > /dev/null; [ $? != 0 ]; expect "verify is red while an earlier value is kept for a switch that is on" $?
run apply; [ $? = 0 ] && [ ! -e "$p" ]; expect "apply lets go of it" $?
/usr/bin/defaults write "$h/com.apple.assistant.support" "Assistant Enabled" -bool false
run verify > /dev/null; [ $? = 0 ] && run remove && [ "$(rd "$h/com.apple.assistant.support" "Assistant Enabled")" = 0 ]; expect "so a later choice of the owner stays, also at the uninstall" $?
# Half of a group turned on by something else is still not "on".
reset; want '"services.handoff":"off"'; run apply; /usr/bin/defaults write "$host" ActivityAdvertisingAllowed -bool true; want ''
run verify > /dev/null; [ $? != 0 ] && run apply && [ "$(rd "$host" ActivityReceivingAllowed)" = absent ]; expect "a half-restored group is red, and the apply finishes it" $?
reset; chmod 664 "$r.plist"; want '"services.reports":"off"'; run apply; [ "$(stat -f %Lp "$r.plist")" = 664 ]; expect "the file of root keeps its mode" $?

reset; rm -f "$r.plist"; want '"services.reports":"off"'; run apply; [ "$(stat -f %Lp "$r.plist")" = 644 ]; expect "a new one can be read by everybody" $?

# macOS keeps AutoSubmit only with its version: an older one goes up and comes back, a newer one stays.
for v in 4 21; do
  reset; /usr/bin/defaults write "$r" AutoSubmitVersion -int $v; want '"services.reports":"off"'; run apply
  w=$v; [ $v -gt 18 ] || w=18; [ "$(rd "$r" AutoSubmitVersion)" = $w ] && run verify > /dev/null && run remove && [ "$(rd "$r" AutoSubmitVersion)" = $v ]; expect "AutoSubmitVersion $v is $w while reports are off, and $v after" $?
done

# The disk is full at the uninstall: the earlier values must outlive it.
reset; want "$four"; a=$(all); run apply; cp "$p" "$tmp/p"; touch "$tmp/full"; run remove; rc=$?; rm "$tmp/full"
[ $rc != 0 ] && [ $rc != 75 ] && cmp -s "$p" "$tmp/p"; expect "remove on a full disk fails and loses no earlier value" $?
run remove; [ $? = 0 ] && [ "$(rd "$host" ActivityAdvertisingAllowed)" = absent ] && [ "$(rd "$h/com.apple.sharingd" DiscoverableMode)" = "Contacts Only" ] && [ ! -e "$p" ]; expect "and the next remove finishes" $?
reset; want '"services.siri":"off"'; run apply; b=$(all); want "$four"; chmod 555 "$state/modules/services"; run apply; rc=$?; chmod 755 "$state/modules/services"
[ $rc != 0 ] && [ "$(all)" = "$b" ]; expect "an apply that cannot save an earlier value changes nothing" $?

# A warning on stderr is not a part of the value.
reset; a=$(all); touch "$tmp/noisy"; want "$four"; run apply && got siri off && run remove; rc=$?; rm "$tmp/noisy"
[ $rc = 0 ] && [ "$(all)" = "$a" ]; expect "a warning of defaults changes no answer: remove puts all back" $?

# A bool that was stored as text comes back as the same answer, and the first remove is enough.
reset; /usr/bin/defaults write "$h/com.apple.assistant.support" "Assistant Enabled" -string true; want '"services.siri":"off"'; run apply && got siri off && run remove
[ $? = 0 ] && [ "$(rd "$h/com.apple.assistant.support" "Assistant Enabled")" = 1 ] && [ ! -e "$p" ]; expect "a bool stored as text is put back" $?
reset; /usr/bin/defaults write "$h/com.apple.assistant.support" "Assistant Enabled" -array x; b=$(all); want '"services.siri":"off"'; run apply; [ $? != 0 ] && [ "$(all)" = "$b" ]; expect "a value of another kind is left alone" $?

# What cannot be read is not red, and remove says 75 for it: the uninstall goes on. The setting of root is back all the same.
reset; want "$four"; run apply; echo '{}' > "$state/install.json"; run verify > "$tmp/v"; rc=$?
[ $rc = 0 ] && has "$(line "$(cat "$tmp/v")" siri)" '"got":"unknown"' && has "$(line "$(cat "$tmp/v")" reports)" '"got":"off"'; expect "verify is not red for what it cannot read" $?
/usr/bin/defaults write "$r" AutoSubmit -bool true; run verify > /dev/null; [ $? != 0 ]; expect "but it is red for what it read and is on" $?
/usr/bin/defaults write "$r" AutoSubmit -bool false; run remove; rc=$?
[ $rc = 75 ] && [ "$(rd "$r" AutoSubmit)" = 1 ] && grep -q '^siri|' "$p" && ! grep -q '^reports|' "$p"; expect "remove exits 75, puts back root's setting and keeps the owner's values" $?
owner; run remove; [ $? = 0 ] && [ ! -e "$p" ]; expect "with the owner there again, remove finishes" $?
reset; want "$four"; run apply; touch "$tmp/gone"; run remove; rc=$?; rm "$tmp/gone"
[ $rc = 0 ] && [ ! -e "$p" ] && [ "$(rd "$r" AutoSubmit)" = 1 ] && has "$(cat "$tmp/err")" "account is gone"; expect "the owner's account is gone: remove says so and succeeds" $?
# An account that cannot be looked up is not an account that is gone: a failure, no answer at all, and one that has the owner.
for d in "56|" "0|" "0|root 0
owner $me"; do
  reset; want "$four"; run apply; b=$(grep -v '^reports|' "$p"); touch "$tmp/gone"; echo "${d%%|*}" > "$tmp/dscl-rc"; printf '%s\n' "${d#*|}" > "$tmp/dscl-out"
  run remove; rc=$?; rm "$tmp/gone" "$tmp/dscl-rc"
  [ $rc = 75 ] && [ "$(cat "$p")" = "$b" ] && [ "$(rd "$r" AutoSubmit)" = 1 ] && ! has "$(cat "$tmp/err")" "account is gone"; expect "the directory does not answer (dscl exit ${d%%|*}): exit 75, and the owner's values are kept" $?
  run remove; [ $? = 0 ] && [ ! -e "$p" ] && [ "$(rd "$h/com.apple.sharingd" DiscoverableMode)" = "Contacts Only" ]; expect "and the next remove puts them back" $?
done

# Another user, no root: their own settings are not the owner's.
reset; want "$four"; run apply; echo 4242 > "$tmp/uid"; run verify > "$tmp/v"; rc=$?; echo "$me" > "$tmp/uid"
[ $rc = 0 ] && has "$(line "$(cat "$tmp/v")" siri)" '"got":"unknown"' && has "$(line "$(cat "$tmp/v")" reports)" '"got":"off"'; expect "verify by another user says unknown, not on" $?

# No file was there: none is left.
reset; rm -f "$r.plist"; want '"services.reports":"off"'; run apply; [ -e "$r.plist" ] && run remove && [ ! -e "$r.plist" ]; expect "a file that BoldOS made goes again" $?
# One with another key in it is not empty.
reset; /usr/bin/defaults delete "$r" AutoSubmit; /usr/bin/defaults write "$r" Other -string stays; want '"services.reports":"off"'; run apply && got reports off && run remove; [ $? = 0 ] && [ "$(rd "$r" Other)" = stays ] && [ "$(rd "$r" AutoSubmit)" = absent ]; expect "a file with another key in it stays" $?
# One that is damaged is never written over or deleted, before an apply and after one.
reset; echo "not a property list" > "$r.plist"; cp "$r.plist" "$tmp/bad"; want '"services.reports":"off"'; run apply; rc=$?
[ $rc != 0 ] && got reports unknown && cmp -s "$r.plist" "$tmp/bad" && [ ! -e "$p" ]; expect "a damaged file is left alone by apply" $?
reset; want '"services.reports":"off"'; run apply; cp "$p" "$tmp/p"; cp "$tmp/bad" "$r.plist"; run remove; rc=$?
[ $rc = 75 ] && cmp -s "$r.plist" "$tmp/bad" && cmp -s "$p" "$tmp/p"; expect "and by remove: exit 75, and the earlier values stay" $?

# No owner: the owner's groups cannot change, and say so.
reset; want '"services.siri":"off"'; echo '{}' > "$state/install.json"
run apply; [ $? != 0 ] && got siri unknown; expect "with no owner, siri off fails and reads unknown" $?
[ ! -e "$tmp/outside" ]; expect "no setting outside the temp folder was touched" $?
summary
