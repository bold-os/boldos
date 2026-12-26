#!/bin/sh
# tests/install-from-feed.sh: scripts/release/install-from-feed.sh against a local fake feed. No root, no network,
# no installer: the script runs in its test mode (BOLD_INSTALL_TEST=1, refused as root).
#
# Real here: curl (file:// URLs), codesign --verify --detached on a real detached signature, plutil, shasum, the time
# rules, the hash and size checks, the step lines and the exit codes.
# Faked here: the signing identity (an ad-hoc signature, checked against its own cdhash requirement in place of the
# Developer ID requirement), https (file://), pkgutil --check-signature (a fake that prints a Developer ID Installer
# answer), installer, boldos (status, setup, verify), and root.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
S="$ROOT/scripts/release/install-from-feed.sh"
T=$(mktemp -d "${TMPDIR:-/tmp}/boldos-feedinst.XXXXXX")
trap 'rm -rf "$T"' EXIT
fail=0
bad() { fail=1; echo "install-from-feed: FAIL - $1"; }
TEAM=ABCDE12345

# The syntax, and no bare `$(case` (macOS /bin/sh is bash 3.2: tests/test-mac-check.sh has the full guard).
sh -n "$S" || bad "sh -n"
/bin/bash --posix -n "$S" 2>/dev/null || bad "bash --posix -n"
if awk '/\$\([[:space:]]*case[[:space:]].*[[:space:]]in[[:space:]]+[^([:space:]]/ { f = 1 } END { exit !f }' "$S"; then
  bad "a bare \$(case in the script"
fi

# The fakes. pkgutil answers like a notarized Developer ID Installer pkg of $PKGTEAM. installer leaves a mark.
# boldos: status answers once installer ran; setup reads one line of stdin and keeps its length; verify exits 0.
mkdir -p "$T/bin" "$T/tmp"
cat > "$T/bin/pkgutil" <<EOF
#!/bin/sh
[ -n "\${NO_NOTARY:-}" ] && N="" || N='   Notarization: trusted by the Apple notary service\n'
printf "Package \"x.pkg\":\n   Status: signed by a developer certificate issued by Apple for distribution\n\$N   Certificate Chain:\n    1. Developer ID Installer: Some Publisher (%s)\n    2. Developer ID Certification Authority\n    3. Apple Root CA\n" "\${PKGTEAM:-$TEAM}"
EOF
cat > "$T/bin/spctl" <<EOF
#!/bin/sh
echo "x.pkg: accepted"; echo "source=\${SPCTL_SOURCE:-Notarized Developer ID}"
EOF
cat > "$T/bin/installer" <<EOF
#!/bin/sh
echo "\$*" > "$T/installed"
[ -z "\${HANG:-}" ] || sleep "\$HANG"
cat "$T/state-dir/preset" > "$T/preset-at-install" 2>/dev/null || :
EOF
# The preflight's readers. Each answers from an environment variable, with a stock Mac's answer by default:
# FileVault off, a hypervisor, 32 GB, 500 GB free, a desktop, SIP on, the sudo user an admin.
cat > "$T/bin/fdesetup" <<EOF
#!/bin/sh
[ "\$1" = status ] || exit 64
[ -z "\${FV_EXIT:-}" ] || exit "\$FV_EXIT"
printf '%s\n' "\${FV_STATUS:-FileVault is Off.}"
EOF
cat > "$T/bin/sysctl" <<EOF
#!/bin/sh
case "\$2" in
  kern.hv_support) echo "\${HV:-1}" ;;
  hw.memsize) echo "\${MEMSIZE:-34359738368}" ;;
  kern.bootargs) echo "\${BOOTARGS:-}" ;;
  *) exit 1 ;;
esac
EOF
cat > "$T/bin/df" <<EOF
#!/bin/sh
echo "Filesystem 1024-blocks Used Available Capacity Mounted on"
echo "/dev/disk3s1 990000000 1000 \${FREE_KB:-524288000} 1% /"
EOF
cat > "$T/bin/pmset" <<EOF
#!/bin/sh
[ -n "\${BATT:-}" ] || { echo "Now drawing from 'AC Power'"; exit 0; }
echo "Now drawing from '\$BATT'"; echo " -\${BATT_NAME:-InternalBattery-0} (id=1)	\${CHARGE:-80}%; discharging"
EOF
cat > "$T/bin/csrutil" <<EOF
#!/bin/sh
echo "System Integrity Protection status: \${SIP:-enabled}."
EOF
# caffeinate: the real one, after its pid and arguments are written down (the test checks that it runs and that it ends).
cat > "$T/bin/caffeinate" <<EOF
#!/bin/sh
echo "\$\$ \$*" > "$T/awake.new" && mv "$T/awake.new" "$T/awake"
exec /usr/bin/caffeinate "\$@"
EOF
cat > "$T/bin/dseditgroup" <<EOF
#!/bin/sh
[ -z "\${NOT_ADMIN:-}" ] && { echo "yes \$4 is a member of admin"; exit 0; }
echo "no \$4 is NOT a member of admin"; exit 6
EOF
cat > "$T/bin/boldos" <<EOF
#!/bin/sh
[ -e "$T/installed" ] || exit 6
case "\$1" in
  status) printf '{"ok":true,"data":{"last_change":{"state":"%s"}}}\n' "\$(cat "$T/state" 2>/dev/null || echo needs_decisions)" ;;
  setup)
    [ "\$*" = "setup --answers $T/answers.json --passphrase-stdin" ] || { echo "boldos: bad args \$*" >&2; exit 64; }
    IFS= read -r line || exit 64
    printf '%s' "\$line" | wc -c | tr -d ' ' > "$T/setup-got"
    [ -z "\${SETUP_EXIT:-}" ] || { echo "boldos: an approval passphrase is already set" >&2; exit "\$SETUP_EXIT"; }
    echo ready > "$T/state" ;;
  verify)
    if [ -n "\${VERIFY_RED_ONCE:-}" ] && [ ! -e "$T/red-once" ]; then : > "$T/red-once"; echo "  RED  lifeboat/running want=yes got=no"; exit 2; fi
    if [ -n "\${VERIFY_WAITS:-}" ] && { [ "\$VERIFY_WAITS" = on ] || [ ! -e "$T/waited" ]; }; then : > "$T/waited"; echo "  wait services/root.row.x want=running got=waiting load gate: x"; exit 0; fi
    [ -z "\${VERIFY_RED:-}" ] && exit 0; echo "  ok   power/sleep want=0 got=0"; echo "  RED  tailnet/signed_in want=yes got=no"; exit 2 ;;
  *) exit 64 ;;
esac
EOF
chmod +x "$T/bin/pkgutil" "$T/bin/installer" "$T/bin/boldos" "$T/bin/spctl" "$T/bin/fdesetup" "$T/bin/sysctl" "$T/bin/df" \
  "$T/bin/pmset" "$T/bin/csrutil" "$T/bin/dseditgroup" "$T/bin/caffeinate"
printf '%s\n' '{"format":"boldos.answers/1","preset":"server","filevault":"keep"}' > "$T/answers.json"

# The pkg and a feed with two releases; the higher one is taken.
head -c 4096 /dev/urandom > "$T/BoldOS-0.3.0.pkg"
SHA=$(shasum -a 256 "$T/BoldOS-0.3.0.pkg" | awk '{ print $1 }')
NOW=$(date -u +%s)
# feed <generated_at> <expires_at> [sha256]: write and sign the feed ad hoc.
feed() {
  cat > "$T/feed.json" <<EOF
{"format":"boldos.feed/1","channel":"stable","generated_at":$1,"expires_at":$2,"releases":[
 {"version":"0.2.9","url":"file://$T/old.pkg","sha256":"$(printf '%064d' 0)","size":10},
 {"version":"0.3.0","url":"file://$T/BoldOS-0.3.0.pkg","sha256":"${3:-$SHA}","size":4096}]}
EOF
  rm -f "$T/feed.json.sig"
  codesign -s - --detached "$T/feed.json.sig" "$T/feed.json" 2>/dev/null || bad "codesign -s - --detached"
  REQ=$(codesign -d -r- --detached "$T/feed.json.sig" "$T/feed.json" 2>&1 | sed -n 's/^# designated => //p')
}
run() {
  rm -f "$T/installed" "$T/state" "$T/setup-got" "$T/preset-at-install"
  TMPDIR="$T/tmp" BOLD_INSTALL_TEST=1 BOLD_INSTALL_TEST_REQUIREMENT="$REQ" BOLD_INSTALL_TEST_BIN="$T/bin" BOLD_INSTALL_TEST_WAIT=2 \
    BOLD_INSTALL_TEST_STATE="$T/state-dir" sh "$S" --team "$TEAM" --feed "file://$T/feed.json" "$@" 2>/dev/null
}
# expect <exit> <last line prefix> <what> -- args: run and check the exit code and the last line.
expect() {
  want=$1 line=$2 what=$3; shift 4
  out=$(printf 'pass phrase 123\n' | run "$@"); rc=$?
  [ "$rc" = "$want" ] || bad "$what: exit $rc, not $want ($out)"
  last=$(printf '%s\n' "$out" | tail -n 1)
  case "$last" in "$line"*) ;; *) bad "$what: last line '$last', not '$line...'" ;; esac
}

feed $((NOW - 60)) $((NOW + 86400))
out=$(printf 'pass phrase 123\n' | run --answers "$T/answers.json" --passphrase-stdin); rc=$?
[ "$rc" = 0 ] || bad "the whole run: exit $rc ($out)"
steps=$(printf '%s\n' "$out" | awk '{ print $2 " " $3 }' | tr '\n' ',')
[ "$steps" = "ok preflight,ok fetch-feed,ok feed-signature,ok feed-times,ok fetch-pkg,ok pkg-hash,ok pkg-signature,ok install,ok wait-ready,ok setup,ok verify," ] \
  || bad "the step lines: $steps"
printf '%s\n' "$out" | grep -q '^install: ok feed-times .*BoldOS 0.3.0$' || bad "the highest version was not taken"
[ "$(cat "$T/setup-got" 2>/dev/null)" = 15 ] || bad "setup did not get the passphrase line from stdin"
grep -q -- "-target /" "$T/installed" 2>/dev/null || bad "installer was not run with -target /"
printf '%s\n' "$out" | grep -q 'pass phrase' && bad "the passphrase was printed"

# Without --answers: no setup step; verify still runs.
expect 0 "install: ok verify" "no answers" --
# --dry-run: every check, then nothing installed.
expect 0 "install: ok dry-run" "dry run" -- --dry-run
[ -e "$T/installed" ] && bad "--dry-run ran installer"

# Usage and pairing.
expect 64 "install: FAIL usage" "no team" -- --team bad
expect 64 "install: FAIL usage" "answers without --passphrase-stdin" -- --answers "$T/answers.json"
expect 64 "install: FAIL usage" "--passphrase-stdin without answers" -- --passphrase-stdin

# Each check refuses with its own exit code.
expect 10 "install: FAIL fetch-feed" "an http feed" -- --feed "http://127.0.0.1:9/feed.json"
expect 10 "install: FAIL fetch-feed" "a missing feed" -- --feed "file://$T/none.json"
cp "$T/feed.json" "$T/feed.keep"; printf ' ' >> "$T/feed.json"
expect 11 "install: FAIL feed-signature" "a changed feed" --
cp "$T/feed.keep" "$T/feed.json"
REAL_REQ=$REQ; REQ='anchor apple generic and certificate leaf[subject.OU] = "ABCDE12345"'
expect 11 "install: FAIL feed-signature" "an ad-hoc signature under the Developer ID requirement" --
REQ=$REAL_REQ
feed $((NOW - 200000)) $((NOW - 100))
expect 12 "install: FAIL feed-times" "an expired feed" --
feed $((NOW + 200000)) $((NOW + 300000))
expect 12 "install: FAIL feed-times" "a feed from the future" --
feed $((NOW - 60)) $((NOW + 100 * 86400))
expect 12 "install: FAIL feed-times" "a lifetime over 90 days" --
feed $((NOW - 60)) $((NOW + 86400)) "$(printf '%064d' 1)"
expect 14 "install: FAIL pkg-hash" "a wrong sha256" --
feed $((NOW - 60)) $((NOW + 86400))
out=$(PKGTEAM=ZZZZZ99999 run); rc=$?
[ "$rc" = 15 ] || bad "another Team ID on the pkg: exit $rc"
out=$(printf 'pass phrase 123\n' | SETUP_EXIT=4 run --answers "$T/answers.json" --passphrase-stdin); rc=$?
[ "$rc" = 18 ] || bad "a refused setup: exit $rc ($out)"
printf '%s\n' "$out" | tail -n 1 | grep -q '^install: FAIL setup boldos setup exit 4: an approval passphrase is already set' \
  || bad "the setup line: $(printf '%s\n' "$out" | tail -n 1)"
out=$(VERIFY_RED=1 run); rc=$?
[ "$rc" = 19 ] || bad "a red verify: exit $rc ($out)"
printf '%s\n' "$out" | tail -n 1 | grep -q '^install: FAIL verify boldos verify exit 2: RED  tailnet/signed_in' \
  || bad "the verify line: $(printf '%s\n' "$out" | tail -n 1)"
# A red verify that turns green (the lifeboat starting) passes within the verify wait; with no wait it fails.
rm -f "$T/red-once"
out=$(VERIFY_RED_ONCE=1 BOLD_INSTALL_TEST_VERIFY_WAIT=10 run); rc=$?
[ "$rc" = 0 ] || bad "a verify red once then green: exit $rc ($out)"
rm -f "$T/red-once"
out=$(VERIFY_RED_ONCE=1 run); rc=$?
[ "$rc" = 19 ] || bad "negative control: red once with no verify wait: exit $rc"
# A service that waits for its first start: verify is read again, so one that then fails is seen; one that never starts fails.
out=$(VERIFY_WAITS=once VERIFY_RED=1 BOLD_INSTALL_TEST_GATE_WAIT=5 run); rc=$?
[ "$rc" = 19 ] || bad "a service that waits once and then fails: exit $rc ($out)"
rm -f "$T/waited"
out=$(VERIFY_WAITS=once BOLD_INSTALL_TEST_GATE_WAIT=5 run); rc=$?
[ "$rc" = 0 ] || bad "a service that waits and then runs: exit $rc ($out)"
out=$(VERIFY_WAITS=on run); rc=$?
[ "$rc" = 19 ] || bad "a service that never starts: exit $rc ($out)"
printf '%s\n' "$out" | tail -n 1 | grep -q '^install: FAIL verify not started: services/root.row.x$' \
  || bad "the line of a service that waits: $(printf '%s\n' "$out" | tail -n 1)"
# A stapled pkg with no Notarization line in pkgutil's answer: spctl names the source.
out=$(NO_NOTARY=1 run); rc=$?
[ "$rc" = 0 ] || bad "a stapled pkg: exit $rc ($out)"
printf '%s\n' "$out" | grep -q 'pkg-signature .*notarized (stapled ticket, spctl)' || bad "the stapled note: $out"
out=$(NO_NOTARY=1 SPCTL_SOURCE="Developer ID" run)
printf '%s\n' "$out" | grep -q 'spctl source: Developer ID' || bad "negative control: a non-notarized spctl source: $out"
# --from DIR: the same checks on files someone else fetched (RigValet over its cable); no curl.
from() {
  rm -f "$T/installed" "$T/state" "$T/setup-got"
  TMPDIR="$T/tmp" BOLD_INSTALL_TEST=1 BOLD_INSTALL_TEST_REQUIREMENT="$REQ" BOLD_INSTALL_TEST_BIN="$T/bin" BOLD_INSTALL_TEST_WAIT=2 \
    BOLD_INSTALL_TEST_STATE="$T/state-dir" sh "$S" --team "$TEAM" "$@" 2>/dev/null
}
mkdir -p "$T/carried"
cp "$T/feed.json" "$T/feed.json.sig" "$T/BoldOS-0.3.0.pkg" "$T/carried/"
out=$(printf 'pass phrase 123\n' | from --from "$T/carried" --answers "$T/answers.json" --passphrase-stdin); rc=$?
[ "$rc" = 0 ] || bad "--from: exit $rc ($out)"
steps=$(printf '%s\n' "$out" | awk '{ print $2 " " $3 }' | tr '\n' ',')
[ "$steps" = "ok preflight,ok fetch-feed,ok feed-signature,ok feed-times,ok fetch-pkg,ok pkg-hash,ok pkg-signature,ok install,ok wait-ready,ok setup,ok verify," ] \
  || bad "--from: the step lines: $steps"
printf '%s\n' "$out" | grep -q "^install: ok fetch-pkg $T/carried/BoldOS-0.3.0.pkg " || bad "--from: the fetch-pkg line: $out"
out=$(from --from "$T/carried" --feed "file://$T/feed.json"); rc=$?
[ "$rc" = 64 ] || bad "--from with --feed: exit $rc"
out=$(from --from "carried"); rc=$?
[ "$rc" = 64 ] || bad "--from a relative path: exit $rc"
out=$(from --from "$T/none"); rc=$?
[ "$rc" = 64 ] || bad "--from a missing directory: exit $rc"
printf ' ' >> "$T/carried/feed.json"
out=$(from --from "$T/carried"); rc=$?
[ "$rc" = 11 ] || bad "--from a changed feed: exit $rc ($out)"
cp "$T/feed.json" "$T/carried/feed.json"
printf 'x' >> "$T/carried/BoldOS-0.3.0.pkg"
out=$(from --from "$T/carried"); rc=$?
[ "$rc" = 13 ] || bad "--from a pkg larger than the feed's size: exit $rc ($out)"
head -c 4096 /dev/urandom > "$T/carried/BoldOS-0.3.0.pkg"
out=$(from --from "$T/carried"); rc=$?
[ "$rc" = 14 ] || bad "--from another pkg of the same size: exit $rc ($out)"
rm -f "$T/carried/BoldOS-0.3.0.pkg"; ln -s "$T/BoldOS-0.3.0.pkg" "$T/carried/BoldOS-0.3.0.pkg"
out=$(from --from "$T/carried"); rc=$?
[ "$rc" = 13 ] || bad "--from a symlinked pkg: exit $rc ($out)"
rm -f "$T/carried/BoldOS-0.3.0.pkg"
out=$(from --from "$T/carried"); rc=$?
[ "$rc" = 13 ] || bad "--from a missing pkg: exit $rc ($out)"
rm -f "$T/carried/feed.json.sig"
out=$(from --from "$T/carried"); rc=$?
[ "$rc" = 10 ] || bad "--from a missing signature: exit $rc ($out)"

# ── the preflight (read-only) and the preset seed ───────────────────────────────────────────────────────────────
feed $((NOW - 60)) $((NOW + 86400))
FV_ON="FileVault is On."
SENT_ON="install: FAIL preflight This Mac has FileVault turned on. Mes does not work with FileVault yet. Nothing was changed."
# pf <what> <want exit> <want last line> -- <run args>: a refusal must leave no install and no state behind.
pf() {
  what=$1 want=$2 line=$3; shift 4
  rm -rf "$T/state-dir"
  out=$(printf 'pass phrase 123\n' | run "$@"); rc=$?
  [ "$rc" = "$want" ] || bad "preflight, $what: exit $rc, not $want ($out)"
  last=$(printf '%s\n' "$out" | tail -n 1)
  case "$last" in "$line"*) ;; *) bad "preflight, $what: last line '$last', not '$line...'" ;; esac
  if [ "$want" = 20 ]; then
    [ ! -e "$T/installed" ] && [ ! -e "$T/state-dir" ] || bad "preflight, $what: a refusal changed something"
    # The refusal never tells the owner to turn FileVault off (or how).
    printf '%s\n' "$out" | grep -Eiq 'turn (it|filevault) off|disable|System Settings' && bad "preflight, $what: advice to turn FileVault off: $last"
  fi
  # macOS /bin/sh keeps a `VAR=x pf` assignment after the call: clear the knobs so one case never leaks into the next.
  unset FV_STATUS FV_EXIT HV MEMSIZE FREE_KB BATT SIP BOOTARGS NOT_ADMIN SUDO_USER SUDO_UID CHARGE BATT_NAME
  return 0
}
# Hosting Mes, by --hosts or by the answers' apps: FileVault on is refused, in the one sentence.
printf '%s\n' '{"format":"boldos.answers/1","preset":"personal","filevault":"keep","apps":["mes"]}' > "$T/answers-mes.json"
FV_STATUS=$FV_ON pf "hosting mes, FileVault on" 20 "$SENT_ON" -- --hosts mes
[ "$last" = "$SENT_ON" ] || bad "the FileVault sentence: '$last'"
SUDO_USER=owner SUDO_UID=501 FV_STATUS=$FV_ON pf "mes in the answers' apps, FileVault on" 20 "$SENT_ON" -- --answers "$T/answers-mes.json" --passphrase-stdin
FV_STATUS="Deferred enablement appears to be active for user 'owner'." pf "hosting mes, FileVault at the next login" 20 \
  "install: FAIL preflight This Mac is set to turn FileVault on at the next login. Mes does not work with FileVault yet. Nothing was changed." -- --hosts mes
FV_STATUS="FileVault is On.
Encryption in progress: Percent completed = 40" pf "hosting mes, encrypting" 20 "$SENT_ON" -- --hosts mes
FV_STATUS="FileVault is On.
Decryption in progress: Percent completed = 40" pf "hosting mes, still decrypting" 20 \
  "install: FAIL preflight This Mac's disk is still encrypted with FileVault. Mes does not work with FileVault yet. Nothing was changed." -- --hosts mes
FV_EXIT=1 pf "hosting mes, FileVault unreadable" 20 "install: FAIL preflight BoldOS could not read whether FileVault is on" -- --hosts mes
FV_STATUS="something new" pf "hosting mes, an unknown answer" 20 "install: FAIL preflight BoldOS could not read whether FileVault is on" -- --hosts mes
pf "hosting mes, FileVault off (control)" 0 "install: ok verify" -- --hosts mes
HV=0 pf "hosting mes, no hypervisor" 20 "install: FAIL preflight This Mac cannot run virtual machines" -- --hosts mes
FREE_KB=$((61 * 1048576)) pf "hosting mes, 61 GB free" 20 "install: FAIL preflight Mes needs 62 GB free on the startup disk, and this Mac has 61 GB." -- --hosts mes
out=$(MEMSIZE=8589934592 run --hosts mes)
printf '%s\n' "$out" | grep -q '^install: note this Mac has 8 GB of memory' || bad "the memory note: $out"
# BoldOS only (no Mes, the stock-Mac case): FileVault on is allowed, with a note; the personal preset is seeded first.
SUDO_USER=owner SUDO_UID=501 FV_STATUS=$FV_ON pf "BoldOS only, personal, FileVault on" 0 "install: ok verify" -- --preset personal
printf '%s\n' "$out" | grep -q "^install: note FileVault is on: BoldOS's own jobs are LaunchDaemons" || bad "the FileVault note: $out"
printf '%s\n' "$out" | grep -q '^install: ok preflight FileVault on; preset personal; BoldOS only$' || bad "the preflight line: $out"
[ "$(cat "$T/preset-at-install" 2>/dev/null)" = personal ] || bad "the preset was not seeded before the installer ran"
[ "$(stat -f %Lp "$T/state-dir/preset" 2>/dev/null)" = 644 ] || bad "the seed is not 0644"
FV_STATUS=$FV_ON pf "BoldOS only, no preset, FileVault on" 0 "install: ok verify" --
[ -e "$T/state-dir/preset" ] && bad "no --preset: no seed"
# The personal preset's owner and power checks.
pf "personal without sudo" 20 "install: FAIL preflight Run this with sudo from your own admin account" -- --preset personal
SUDO_USER=root SUDO_UID=0 pf "personal from root" 20 "install: FAIL preflight Run this with sudo from your own admin account" -- --preset personal
SUDO_USER=guest SUDO_UID=502 NOT_ADMIN=1 pf "personal, not an admin" 20 "install: FAIL preflight The account guest is not an admin" -- --preset personal
SUDO_USER=owner SUDO_UID=501 BATT="Battery Power" pf "personal, a MacBook on battery" 0 "install: ok verify" -- --preset personal
printf '%s\n' "$out" | grep -q '^install: note this MacBook is on battery power (80 percent): keep the lid open' || bad "the battery note: $out"
BATT="Battery Power" CHARGE=20 pf "on battery at the limit" 0 "install: ok verify" -- --preset server
printf '%s\n' "$out" | grep -q 'WARNING' && bad "a battery warning at 20 percent: $out"
# Below it: a clear warning on every preset, and the install goes on (the owner: it must not require the adapter).
BATT="Battery Power" CHARGE=19 pf "on battery below the limit" 0 "install: ok verify" -- --preset server
printf '%s\n' "$out" | grep -q '^install: note WARNING: the battery is at 19 percent\..* Connect the power adapter now\.$' || bad "the low battery warning: $out"
SUDO_USER=owner SUDO_UID=501 BATT="Battery Power" CHARGE=3 pf "personal, on battery below the limit" 0 "install: ok verify" -- --preset personal
printf '%s\n' "$out" | grep -q '^install: note WARNING: the battery is at 3 percent' || bad "the low battery warning, personal: $out"
BATT="AC Power" CHARGE=3 pf "nearly empty, on the adapter" 0 "install: ok verify" -- --preset server
BATT="Battery Power" BATT_NAME="Back-UPS ES 700" CHARGE=5 pf "a desktop on a UPS at 5 percent" 0 "install: ok verify" -- --preset server
printf '%s\n' "$out" | grep -q 'WARNING' && bad "a UPS is not this Mac's battery: $out"
BATT="Battery Power" CHARGE=x pf "on battery, the charge not readable" 0 "install: ok verify" -- --preset server

# The Mac is kept awake from the preflight on, and only while the script runs: it ends with a pass, a failure, a Ctrl-C (the
# terminal signals the whole process group) and a kill -9 of the script alone.
within() { _i=0; while ! "$@"; do [ "$_i" -lt 80 ] || return 1; sleep 0.1; _i=$((_i + 1)); done; }
awake_seen() { [ -s "$T/awake" ]; }
awake_over() { ! kill -0 "$(cut -d' ' -f1 "$T/awake")" 2>/dev/null; }
awake_ends() {
  within awake_seen && grep -Eqx -- '[0-9]+ -i -w [0-9]+' "$T/awake" || { bad "awake, $1: caffeinate did not run"; return; }
  within awake_over || { bad "awake, $1: caffeinate outlived the script"; kill "$(cut -d' ' -f1 "$T/awake")"; }
}
rm -f "$T/awake"; pf "awake, a pass" 0 "install: ok verify" -- --preset server; awake_ends "a pass"
feed $((NOW - 60)) $((NOW + 86400)) "$(printf '%064d' 1)"
rm -f "$T/awake"; pf "awake, a failure" 14 "install: FAIL pkg-hash" -- --preset server; awake_ends "a failure"
feed $((NOW - 60)) $((NOW + 86400))
rm -f "$T/awake"; pf "awake, a refusal" 20 "install: FAIL preflight" -- --preset personal; [ -e "$T/awake" ] && bad "awake: a refusal started caffeinate"
for how in "INT -" "KILL "; do
  sig=${how%% *} group=${how#* }
  rm -f "$T/awake" "$T/installed"
  # A process group of its own and SIGINT at its default, as in a terminal: sh starts a `&` job with SIGINT ignored.
  TMPDIR="$T/tmp" BOLD_INSTALL_TEST=1 BOLD_INSTALL_TEST_REQUIREMENT="$REQ" BOLD_INSTALL_TEST_BIN="$T/bin" HANG=2 \
    BOLD_INSTALL_TEST_STATE="$T/state-dir" perl -e 'setpgrp(0, 0); $SIG{INT} = "DEFAULT"; exec @ARGV' \
    sh "$S" --team "$TEAM" --feed "file://$T/feed.json" </dev/null >/dev/null 2>&1 &
  p=$!
  within test -e "$T/installed" || bad "awake, $sig: the installer never ran"
  within awake_seen; awake_over && bad "awake, $sig: caffeinate did not run during the install"
  kill "-$sig" "$group$p"; wait "$p" 2>/dev/null; rc=$?
  [ "$sig" != INT ] || [ "$rc" = 130 ] || bad "awake, Ctrl-C: exit $rc, not 130"
  awake_ends "$sig"
  # A Ctrl-C cleans up by itself. A kill -9 runs no trap, so its directory is removed here, for the check at the end.
  if [ "$sig" = INT ]; then
    [ -z "$(find "$T/tmp" -mindepth 1 -maxdepth 1 -name 'boldos-install.*')" ] || bad "awake, Ctrl-C: a temporary directory was left"
  fi
done
sleep 2   # the fake installer that the kill -9 left behind ends before the next case
rm -rf "$T/tmp"/boldos-install.*
rm -rf "$T/state-dir"
SUDO_USER=owner SUDO_UID=501 BATT="AC Power" pf "personal, a MacBook on AC" 0 "install: ok verify" -- --preset personal
pf "server, not via sudo (RigValet)" 0 "install: ok verify" -- --preset server
# A preset that a finished setup recorded: the same one is fine, another is refused before anything moves.
mkdir -p "$T/state-dir"; echo server > "$T/state-dir/preset"
echo '{"v":1,"preset":"server","filevault":"keep"}' > "$T/state-dir/decisions.json"
out=$(SUDO_USER=owner SUDO_UID=501 run --preset personal); rc=$?
[ "$rc" = 20 ] && [ ! -e "$T/installed" ] && [ "$(cat "$T/state-dir/preset")" = server ] || bad "another seeded preset: exit $rc ($out)"
printf '%s\n' "$out" | tail -n 1 | grep -q 'already has the preset server; boldos setup changes it' || bad "the preset line: $out"
out=$(run --preset server); rc=$?
[ "$rc" = 0 ] || bad "the same preset: exit $rc ($out)"
# A decisions.json that cannot be read refuses too.
rm -f "$T/installed"; echo '{"v":1,' > "$T/state-dir/decisions.json"
out=$(SUDO_USER=owner SUDO_UID=501 run --preset personal); rc=$?
[ "$rc" = 20 ] && [ ! -e "$T/installed" ] || bad "a damaged decisions.json: exit $rc ($out)"
# An install that stopped half way leaves only the seed (and perhaps a preference): a retry may take another preset.
for d in "" '{"prefs":{"update.auto":"off"}}'; do
  rm -rf "$T/state-dir"; mkdir -p "$T/state-dir"; echo server > "$T/state-dir/preset"
  [ -z "$d" ] || echo "$d" > "$T/state-dir/decisions.json"
  out=$(SUDO_USER=owner SUDO_UID=501 run --preset personal); rc=$?
  [ "$rc" = 0 ] && [ "$(cat "$T/preset-at-install")" = personal ] || bad "another preset after a half install ($d): exit $rc ($out)"
  printf '%s\n' "$out" | grep -q '^install: note an install that did not finish left the preset server; this one uses personal$' || bad "the half install note: $out"
done
rm -rf "$T/state-dir"
# Usage: an unknown preset, an answers preset that disagrees, a --hosts that is not an app id.
expect 64 "install: FAIL usage" "an unknown preset" -- --preset desktop
expect 64 "install: FAIL usage" "--preset against the answers" -- --preset server --answers "$T/answers-mes.json" --passphrase-stdin
expect 64 "install: FAIL usage" "a bad --hosts" -- --hosts "../x"
# --dry-run runs the preflight and writes no seed.
SUDO_USER=owner SUDO_UID=501 pf "dry run, personal" 0 "install: ok dry-run" -- --preset personal --dry-run
[ -e "$T/state-dir" ] && bad "--dry-run wrote the preset seed"
# Notes only: SIP and AMFI off.
out=$(SIP=disabled BOOTARGS="amfi_get_out_of_my_way=1" run); rc=$?
[ "$rc" = 0 ] || bad "SIP off is a note only: exit $rc"
printf '%s\n' "$out" | grep -q '^install: note System Integrity Protection is off$' || bad "the SIP note: $out"
printf '%s\n' "$out" | grep -q '^install: note AMFI is off' || bad "the AMFI note: $out"

rm -f "$T/BoldOS-0.3.0.pkg"
expect 13 "install: FAIL fetch-pkg" "a missing pkg" --

# publish-layout: it checks the pkg before it writes, and writes nothing on a refusal. A real pkg is unsigned
# (exit 65). With a fake pkgutil that shows a notarized Developer ID Installer, it gets to sign-feed, which refuses
# an ad-hoc signature (exit 70). Not run here: a real Developer ID identity and a notarized pkg.
P="$ROOT/scripts/release/publish-layout"
sh -n "$P" || bad "sh -n publish-layout"
head -c 100 /dev/urandom > "$T/BoldOS-0.3.0.pkg"
BOLD_TEAM_ID=$TEAM BOLD_SIGN_APP=- sh "$P" "$T/BoldOS-0.3.0.pkg" --out "$T/pub" >/dev/null 2>&1
[ $? = 65 ] || bad "publish-layout took an unsigned pkg"
PATH="$T/bin:$PATH" BOLD_TEAM_ID=$TEAM BOLD_SIGN_APP=- sh "$P" "$T/BoldOS-0.3.0.pkg" --out "$T/pub" >/dev/null 2>&1
[ $? = 70 ] || bad "publish-layout did not stop at sign-feed's refusal of an ad-hoc signature"
cp "$T/BoldOS-0.3.0.pkg" "$T/BoldOS-0.3.0-signed.pkg"
PATH="$T/bin:$PATH" BOLD_TEAM_ID=$TEAM BOLD_SIGN_APP=- sh "$P" "$T/BoldOS-0.3.0-signed.pkg" --out "$T/pub" >/dev/null 2>&1
[ $? = 64 ] || bad "publish-layout took a pkg that is not BoldOS-<version>.pkg"
[ -e "$T/pub/releases" ] && bad "publish-layout wrote releases/ after a refusal"

# Test mode is refused as root (not run here: this test never runs as root). The temp directory is removed.
[ -z "$(find "$T/tmp" -mindepth 1 -maxdepth 1)" ] || bad "a temporary directory was left: $(find "$T/tmp" -mindepth 1 -maxdepth 1)"

if [ "$fail" = 0 ]; then echo "install-from-feed: ok"; else exit 1; fi
