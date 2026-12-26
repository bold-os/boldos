#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the backup module. Every command is a fake on PATH (tmutil, defaults, ps, stat is real but runs on a
# fake tree) and every path is under a temp directory: nothing real runs, nothing needs root.
# Run: sh tests/modules-backup.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

fake=$tmp/fake; bin=$tmp/bin; fr=$tmp/root; state=$tmp/state; mkdir -p "$fake" "$bin" "$fr" "$state"
# tmutil: destinationinfo, status, latestbackup and isexcluded read canned files. Anything else is an error (and logged),
# so a call to a changing verb (startbackup, setdestination, addexclusion...) fails the test.
mk tmutil 'echo "tmutil $*" >> '"$fake"'/tmutil.log
case "$1" in
  destinationinfo) cat '"$fake"'/dest 2>/dev/null ;;
  status) cat '"$fake"'/status 2>/dev/null ;;
  latestbackup) cat '"$fake"'/latest 2>/dev/null || exit 1 ;;
  isexcluded) if grep -q "^$2\$" '"$fake"'/excluded 2>/dev/null; then echo "[Excluded]    $2"; else echo "[Included]    $2"; fi ;;
  *) echo "fake tmutil: unexpected: $*" >&2; exit 9 ;;
esac'
# defaults: reads only, and only the system TimeMachine domain.
mk defaults 'echo "defaults $*" >> '"$fake"'/defaults.log
[ "$1" = read ] && [ "$2" = /Library/Preferences/com.apple.TimeMachine ] || { echo "fake defaults: unexpected: $*" >&2; exit 9; }
f='"$fake"'/pref_$3; [ -s "$f" ] || exit 1; cat "$f"'
mk ps 'cat '"$fake"'/ps 2>/dev/null'
PATH="$bin:$PATH"; export PATH

# 2026-12-11 12:00 UTC
now=$(( 20798 * 86400 + 43200 ))
run() { m=$1; c=$2; shift 2; BOLD_TEST_NOW=$now BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/$m/$c.sh" "$@" 2>"$tmp/err"; }
is_ok() { case "$1" in *'"ok":true'*) return 0 ;; *) return 1 ;; esac; }
reset() { rm -rf "$fake" "$fr" "$state"; mkdir -p "$fake" "$fr" "$state"; }
decide() { printf '{"v":1,"preset":"server","backup":"%s"}\n' "$1" > "$state/decisions.json"; }
dest() { printf '====\nName : Backup\nKind : Local\nID : 1\n====\n' > "$fake/dest"; }

# 20798 = 2026-12-11. Check the date arithmetic first.
got=$(sh -c ". '$root/modules/backup/detect.sh'; days_from_civil 2026 12 11"); [ "$got" = 20798 ]; expect "days_from_civil: 2026-12-11 is day 20798 (got $got)" $?
got=$(sh -c ". '$root/modules/backup/detect.sh'; days_from_civil 1970 01 01"); [ "$got" = 0 ]; expect "days_from_civil: the epoch is day 0" $?

# ---- Time Machine
reset; o=$(run backup verify)
l=$(line "$o" tm_destination); is_ok "$l" && has "$l" 'warn: no Time Machine destination'; expect "tm: no destination and no decision is a warning, not red" $?
[ -z "$(line "$o" tm_latest)" ]; expect "tm: no destination means no latestbackup query" $?
reset; decide none; o=$(run backup verify); l=$(line "$o" tm_destination); is_ok "$l" && ! has "$l" 'warn:'; expect "tm: no destination by recorded choice 'none' is plain info" $?
reset; decide timemachine; o=$(run backup verify); is_ok "$(line "$o" tm_destination)"; expect "tm: no destination when the choice is Time Machine is red" $((! $?))
reset; dest; printf '1\n' > "$fake/pref_AutoBackup"; printf '{ Running = 0; }\n' > "$fake/status"
printf '/Volumes/B/Backups.backupdb/mac/2026-12-10-101500\n' > "$fake/latest"; decide timemachine
o=$(run backup verify); is_ok "$(line "$o" tm_destination)" && is_ok "$(line "$o" tm_latest)" && has "$(line "$o" tm_latest)" '"got":"1 days"'; expect "tm: configured, a backup yesterday is green (1 day)" $?
has "$(line "$o" tm_auto)" '"got":"on"'; expect "tm: AutoBackup 1 reads as on" $?
has "$(line "$o" tm_running)" '"got":"no"'; expect "tm: tmutil status Running = 0 reads as no" $?
printf '/Volumes/B/2026-11-20-010101.backup/2026-11-20-010101.backup\n' > "$fake/latest"
o=$(run backup verify); is_ok "$(line "$o" tm_latest)"; expect "tm: a 21-day-old backup is red when Time Machine is the choice" $((! $?))
decide none; o=$(run backup verify); l=$(line "$o" tm_latest); is_ok "$l" && has "$l" 'warn: the last completed backup is older'; expect "tm: the same stale backup with no such choice is a warning, not red" $?
BOLD_BACKUP_STALE_DAYS=30 BOLD_TEST_NOW=$now BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/backup/verify.sh" 2>/dev/null | grep '"check":"tm_latest"' | grep -q '"ok":true'; expect "tm: the threshold is BOLD_BACKUP_STALE_DAYS" $?
rm -f "$fake/pref_AutoBackup"; o=$(run backup verify); l=$(line "$o" tm_auto); is_ok "$l" && has "$l" 'warn: a destination exists but automatic backup is not on'; expect "tm: a destination with auto backup unset warns" $?
rm -f "$fake/latest"; o=$(run backup verify); l=$(line "$o" tm_latest); is_ok "$l" && has "$l" '"got":"unavailable"'; expect "tm: latestbackup failing says unavailable, it is not guessed" $?
# tmutil gives no date (disk not mounted): the newest SnapshotDates of the Time Machine plist, of any destination.
mkdir -p "$fr/Library/Preferences"; tmp_plist=$fr/Library/Preferences/com.apple.TimeMachine.plist
printf '%s\n' '<plist version="1.0"><dict><key>Destinations</key><array>' \
  '<dict><key>SnapshotDates</key><array><date>2026-11-01T10:00:00Z</date><date>2026-12-10T09:30:00Z</date></array><key>ConsistencyScanDate</key><date>2026-12-11T00:00:00Z</date></dict>' \
  '<dict><key>SnapshotDates</key><array><date>2026-10-01T10:00:00Z</date></array></dict></array></dict></plist>' > "$tmp_plist"
o=$(run backup verify); l=$(line "$o" tm_latest); has "$l" '"got":"1 days"' && has "$l" 'SnapshotDates'; expect "tm: no date from tmutil falls back to the plist's SnapshotDates" $?
chmod 000 "$tmp_plist"; o=$(run backup verify); l=$(line "$o" tm_latest); is_ok "$l" && has "$l" '"got":"denied"'; expect "tm: an unreadable plist says denied" $?
rm -f "$tmp_plist"
printf '%s/data/models\n' "$state" > "$fake/excluded"; o=$(run backup verify)
has "$(line "$o" tm_models)" '"got":"Excluded"' && has "$(line "$o" tm_data)" '"got":"Included"'; expect "tm: data included and models excluded are reported as chosen" $?
is_ok "$(line "$o" tm_models)"; expect "tm: an excluded model path is info, never red" $?
printf '1\n' > "$fake/pref_DoNotOfferNewDisksForBackup"; o=$(run backup verify); has "$(line "$o" tm_no_disk_prompt)" '"got":"on"'; expect "tm: DoNotOfferNewDisksForBackup 1 reads as on" $?
rm -f "$fake/pref_DoNotOfferNewDisksForBackup"; o=$(run backup verify); has "$(line "$o" tm_no_disk_prompt)" '"got":"unset"'; expect "tm: DoNotOfferNewDisksForBackup absent reads as unset" $?
grep -Eq '^tmutil (destinationinfo|status|latestbackup|isexcluded)' "$fake/tmutil.log" && ! grep -Evq '^tmutil (destinationinfo|status|latestbackup|isexcluded)' "$fake/tmutil.log"; expect "tm: only the read-only tmutil verbs ran" $?
! grep -q 'write' "$fake/defaults.log"; expect "tm: no defaults write" $?

# ---- third-party tools
reset; o=$(run backup verify)
for t in backblaze arq crashplan ccc restic; do has "$(line "$o" $t)" '"got":"absent"' || bad "tools: $t not absent on an empty box"; done; ok "tools: all absent on an empty box"
has "$(line "$o" offsite_tool)" '"got":"none"' && is_ok "$(line "$o" offsite_tool)"; expect "tools: none detected is info when no choice is recorded" $?
decide offsite; o=$(run backup verify); is_ok "$(line "$o" offsite_tool)"; expect "tools: offsite recorded and no tool is red (negative control for the line above)" $((! $?))

mkdir -p "$fr/Applications/Backblaze.app" "$fr/Library/Backblaze.bzpkg/bzdata/bzlogs/bzreports_lastfilestransmitted" "$fr/Library/Backblaze.bzpkg/bzdata/bzinfo"
vend=$fr/Library/Backblaze.bzpkg/bzdata
printf 'CANARY-SECRET-ACCOUNT-9f3a\n' > "$vend/bzinfo/bzinfo.xml"; printf 'CANARY-SECRET-ACCOUNT-9f3a\n' > "$vend/bzlogs/token.key"
printf 'x\n' > "$vend/bzlogs/bzreports_lastfilestransmitted/20261209_lastfiles.log"
touch -t 202612090800 "$vend/bzlogs/bzreports_lastfilestransmitted/20261209_lastfiles.log"
chmod 000 "$vend/bzinfo/bzinfo.xml" "$vend/bzlogs/token.key"
printf '/Library/Backblaze.bzpkg/bin/bzserv\n/Library/Backblaze.bzpkg/bztransmit\n' > "$fake/ps"
reset_keep=1
o=$(run backup verify); l=$(line "$o" backblaze)
has "$l" '"got":"present"' && has "$l" 'running: yes' && is_ok "$l"; expect "backblaze: present and running is detected" $?
has "$l" 'last activity: 2 days ago' || has "$l" 'last activity: 1 days ago'; expect "backblaze: last activity age comes from the newest report-log mtime" $?
case "$o" in *CANARY-SECRET*) bad "backblaze: a credential-looking file's content reached the output" ;; *) ok "backblaze: credential-looking files (unreadable and canary) never reach the output" ;; esac
# The module still runs with the credential files unreadable: it never needs to open them.
[ "$(printf '%s\n' "$o" | wc -l)" -gt 5 ]; expect "backblaze: verify completes with every credential-looking file mode 000" $?
# Static guard on the code lines (comments dropped): no reader command and no redirect-in sits on a line that names a vendor.
code=$(cat "$root/modules/backup/verify.sh" "$root/modules/backup/detect.sh" | sed 's/^[[:space:]]*#.*//')
! printf '%s\n' "$code" | grep -E 'bz|Backblaze|Arq|CrashPlan|bombich|restic' | grep -E '(^|[ ;(])(cat|head|tail|grep|sed|awk|source|\.)[ ]+[^|]*(bzinfo|\.xml|\.key|\.plist)|< *"?\$'; expect "static: no reader command is applied to a vendor file" $?
printf '%s\n' "$code" | grep -E 'bzinfo|\.key|token|password' | grep -vq 'repository password'; expect "static: no script names a credential-bearing file" $((! $?))
printf 'cat "$d/bzinfo/bzinfo.xml"\n' | grep -E '(^|[ ;(])(cat|head|tail|grep|sed|awk|source|\.)[ ]+[^|]*(bzinfo|\.xml|\.key|\.plist)' >/dev/null; expect "control: the static pattern does catch a cat of bzinfo.xml" $?
# negative control: a stand-in verify that cats the canary would fail the output check
chmod 644 "$vend/bzinfo/bzinfo.xml"; bad_o=$(cat "$vend/bzinfo/bzinfo.xml"); case "$bad_o" in *CANARY-SECRET*) ok "control: the output check does detect the canary when it is read" ;; *) bad "control: canary not detectable" ;; esac
chmod 000 "$vend/bzinfo/bzinfo.xml"
: > "$fake/ps"; o=$(run backup verify); has "$(line "$o" backblaze)" 'running: no'; expect "backblaze: installed but stopped reports running: no" $?
rm -rf "$fr/Applications/Backblaze.app"; chmod -R u+rwx "$fr/Library"; rm -rf "$fr/Library/Backblaze.bzpkg"; o=$(run backup verify); has "$(line "$o" backblaze)" '"got":"absent"'; expect "backblaze: removed reads absent" $?

mkdir -p "$fr/Applications/Arq.app" "$fr/Library/LaunchDaemons" "$fr/opt/homebrew/bin"
: > "$fr/opt/homebrew/bin/restic"; : > "$fr/Library/LaunchDaemons/com.example.restic-nightly.plist"
printf '/usr/local/bin/restic\n' > "$fake/ps"
o=$(run backup verify)
has "$(line "$o" arq)" '"got":"present"'; expect "arq: the app bundle is detected" $?
l=$(line "$o" restic); has "$l" '"got":"present"' && has "$l" 'running: yes' && has "$l" 'launchd job: yes'; expect "restic: binary, a launchd job named restic, and running are detected" $?
has "$l" 'password'; expect "restic: the line says it does not read the repository password" $?
has "$(line "$o" offsite_tool)" 'arq'; expect "tools: offsite_tool lists what was detected" $?
for t in crashplan ccc backblaze; do has "$(line "$o" $t)" '"got":"absent"' || bad "tools: $t should be absent"; done; ok "tools: the others stay absent (negative control)"
mkdir -p "$fr/Applications/Carbon Copy Cloner.app"; o=$(run backup verify); has "$(line "$o" ccc)" '"got":"present"'; expect "ccc: an app name with spaces is detected" $?

# ---- the contract
t=$root/modules/backup/module.toml
grep -q '^verify_only *= *true' "$t" && grep -q '^lockout_risk *= *false' "$t" && grep -q '^changes *= *"none"' "$t"; expect "contract: verify_only, changes none, no lockout risk" $?
grep -q '^root *= *false' "$t"; expect "contract: no root grant" $?
reset; o=$(run backup verify); bad=0
while IFS= read -r l; do for k in module check want got ok detail; do case "$l" in *"\"$k\":"*) ;; *) bad=1 ;; esac; done; done <<LINES
$o
LINES
[ "$bad" = 0 ]; expect "contract: every verify line has the six keys" $?

summary
