#!/bin/sh
# scripts/release/install-from-feed.sh: install BoldOS on a Mac from the public, signed feed, and optionally run the
# first setup. It is standalone: a third party (for example RigValet) copies it and runs it on a fresh Mac before
# BoldOS exists. It needs only tools that every Mac has (curl, codesign, plutil, shasum, pkgutil, installer).
# docs/parts/update.md, "First install from the feed".
#
#   sudo sh install-from-feed.sh --team <TEAMID> [--feed URL | --from DIR] [--preset P] [--hosts APP]
#                                [--answers FILE --passphrase-stdin] [--dry-run]
#
#   --team TEAMID       the publisher's Team ID (10 upper-case letters or digits). It pins the feed's signature and
#                       the pkg's signature, as /Library/BoldOS/anchor/team_id does for helperd.
#   --feed URL          the feed (default https://boldos.co/releases/feed.json). The signature is at URL.sig.
#   --from DIR          no network: read the feed, its signature and the pkg from DIR, an absolute path to a directory
#                       holding feed.json, feed.json.sig and the pkg under the last part of the feed's url for the
#                       highest version (for example BoldOS-0.1.67.pkg). Someone else fetched them (RigValet, over its
#                       USB-C cable, for a new Mac that has no network yet); the trust is the same: every check below
#                       runs on the files as it does on a download. Only plain files, no symlinks. Not with --feed.
#   --answers FILE      after the install, run the first setup with this answers file (boldos schema answers).
#   --passphrase-stdin  with --answers: the first line of stdin is the new approval passphrase. The script passes its
#                       stdin to `boldos setup --answers FILE --passphrase-stdin` and gives it to nothing else. The
#                       passphrase is never in argv, the environment or a file that this script writes. --answers
#                       needs it (the script asks no question), and it needs --answers.
#   --preset P          server, shared or personal (the owner's own Mac; docs/parts/profiles.md). It is written to
#                       /Library/Application Support/BoldOS/preset just before the pkg runs, so the pkg's lifeboat rules
#                       and BoldOS's defaults follow it from the first boot. --answers seeds its own preset; with both,
#                       they must agree. A Mac whose finished setup has another preset is refused: boldos setup changes it.
#   --hosts APP         this install is for hosting APP (today only mes), whose requirements the preflight checks.
#                       An APP in the answers' apps list counts the same. Without either, it is a BoldOS-only install.
#   --dry-run           every check up to the install; nothing is installed.
#
# The preflight runs first and only reads (fdesetup, sysctl, pmset, csrutil, df, dseditgroup). It tells a hosted-Mes
# install from a BoldOS-only one by --hosts mes or "mes" in the answers' apps, and nothing else:
#   - Hosting mes: FileVault on (or turning on at the next login, or still decrypting, or unreadable) is refused in one
#     sentence that says Mes does not work with FileVault yet and that nothing was changed. It never advises turning
#     FileVault off. Also refused: no hypervisor (kern.hv_support), under 62 GB free (Mes's measured need). A note
#     under 16 GB of memory.
#   - BoldOS-only: FileVault on is allowed; a note says BoldOS's jobs are LaunchDaemons and start once the disk is
#     unlocked, with no login.
#   - The personal preset: the installer must be run with sudo from a logged-in admin account (uid 501 or above):
#     that account is the install owner.
#   - Every install: a MacBook on battery is a note only, with a warning below 20 percent. SIP or AMFI off is a note only.

# It runs as root, asks nothing, and prints one line per step on stdout, and stops at the first FAIL:
#   install: ok <step> [detail]
#   install: FAIL <step> <reason>
# The steps, in order: preflight, fetch-feed, feed-signature, feed-times, fetch-pkg, pkg-hash, pkg-signature, install,
# wait-ready, setup (only with --answers), verify. --dry-run ends with `install: ok dry-run ...` before install.
#
# Exit codes (one per step):
#   0  ok                     14 pkg-hash        (size or SHA-256 differs from the feed)
#   10 fetch-feed             15 pkg-signature   (not Developer ID Installer of the Team ID, or not notarized)
#   11 feed-signature         16 install         (installer failed)
#   12 feed-times             17 wait-ready      (helperd did not answer in time)
#      (also a feed that      18 setup           (boldos setup failed; its own exit code is in the line)
#      does not parse)        19 verify          (boldos verify not 0, a service that does not start, or the install state is not ready)
#   13 fetch-pkg              20 preflight       (this Mac does not meet a requirement; nothing was changed)
#   64 usage                  77 root (not run as root)
#
# The checks are helperd's checks for an update (docs/parts/update.md, "Trust"), where they apply to a first
# install: the feed's detached codesign signature with the same Developer ID Application requirement
# (crates/bold-helper-core/src/feed.rs, `requirement`), the time rules of `feed::check_times` without the rollback
# rule (a new Mac has accepted no feed), the pkg's size and SHA-256, and `pkgutil --check-signature` (an Apple-issued
# Developer ID Installer certificate whose Team ID is --team, and the notary line when pkgutil shows one). It takes
# the highest version in the feed. Not checked here: the version inside the pkg (helperd checks it on an update; on a
# first install there is no older version to protect), and unknown keys in the feed (helperd's parser refuses them).
#
# Temporary files are in a root-only directory (mktemp, mode 0700), removed on exit.
#
# BOLD_INSTALL_TEST=1 is for tests/install-from-feed.sh only, and is refused as root. It allows file:// URLs and
# takes BOLD_INSTALL_TEST_REQUIREMENT (the feed requirement), BOLD_INSTALL_TEST_BIN (a directory with fake pkgutil,
# installer and boldos, and the preflight's fdesetup, sysctl, pmset, csrutil, df and dseditgroup, and caffeinate), BOLD_INSTALL_TEST_NOW
# (the clock), BOLD_INSTALL_TEST_WAIT (seconds for wait-ready) and BOLD_INSTALL_TEST_STATE (the state directory).
set -u
umask 077
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

FEED="https://boldos.co/releases/feed.json"
TEAM="" ANSWERS="" PIPED=0 DRY=0 FROM="" FEED_SET=0 PRESET="" HOSTS=""
STATE="/Library/Application Support/BoldOS"
BATT_LOW=20      # percent, a judgement, not a measurement: on battery below this the install warns and goes on
MES_FREE_GB=62   # Mes's measured need on a fresh Mac (the cell VM and its image)
MAX_FEED=1048576
MAX_SIG=65536
MAX_PKG=536870912
MAX_LIFETIME=7776000   # 90 days: feed::MAX_LIFETIME_S
CLOCK_SKEW=86400       # one day: feed::CLOCK_SKEW_S

ok() { echo "install: ok $*"; }
# fail <exit> <step> <reason>
fail() { _c=$1; shift; echo "install: FAIL $*"; exit "$_c"; }
usage() { fail 64 usage "$1 (usage: install-from-feed.sh --team TEAMID [--feed URL | --from DIR] [--preset P] [--hosts APP] [--answers FILE --passphrase-stdin] [--dry-run])"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --team) [ $# -ge 2 ] || usage "--team needs a value"; TEAM=$2; shift 2 ;;
    --feed) [ $# -ge 2 ] || usage "--feed needs a value"; FEED=$2; FEED_SET=1; shift 2 ;;
    --from) [ $# -ge 2 ] || usage "--from needs a directory"; FROM=$2; shift 2 ;;
    --answers) [ $# -ge 2 ] || usage "--answers needs a file"; ANSWERS=$2; shift 2 ;;
    --passphrase-stdin) PIPED=1; shift ;;
    --dry-run) DRY=1; shift ;;
    --preset) [ $# -ge 2 ] || usage "--preset needs a value"; PRESET=$2; shift 2 ;;
    --hosts) [ $# -ge 2 ] || usage "--hosts needs an app"; HOSTS="$HOSTS $2"; shift 2 ;;
    *) usage "unknown argument $1" ;;
  esac
done
printf '%s\n' "$TEAM" | grep -Eqx '[A-Z0-9]{10}' || usage "--team must be a Team ID: 10 upper-case letters or digits"
if [ -n "$ANSWERS" ] && [ "$PIPED" = 0 ]; then
  usage "--answers needs --passphrase-stdin: this script asks no question"
fi
if [ "$PIPED" = 1 ] && [ -z "$ANSWERS" ]; then usage "--passphrase-stdin needs --answers"; fi
if [ -n "$FROM" ]; then
  [ "$FEED_SET" = 0 ] || usage "--from and --feed are one or the other"
  case "$FROM" in /*) ;; *) usage "--from needs an absolute path" ;; esac
  [ -d "$FROM" ] && [ ! -L "$FROM" ] || usage "--from $FROM is not a directory"
fi
if [ -n "$ANSWERS" ]; then
  [ -f "$ANSWERS" ] && [ -r "$ANSWERS" ] || usage "cannot read the answers file $ANSWERS"
  _f=$(plutil -extract format raw -o - "$ANSWERS" </dev/null 2>/dev/null)
  [ "$_f" = "boldos.answers/1" ] || usage "the answers file $ANSWERS is not a boldos.answers/1 JSON file"
  _p=$(plutil -extract preset raw -o - "$ANSWERS" </dev/null 2>/dev/null)
  if [ -n "$_p" ]; then
    [ -z "$PRESET" ] || [ "$PRESET" = "$_p" ] || usage "--preset $PRESET and the answers' preset $_p differ"
    PRESET=$_p
  fi
  # The answers' apps: an app setup will install is hosted (`plutil -extract apps json` prints ["a","b"]).
  for _a in $(plutil -extract apps json -o - "$ANSWERS" </dev/null 2>/dev/null | tr -d '[]"' | tr ',' ' '); do
    HOSTS="$HOSTS $_a"
  done
fi
case "$PRESET" in ""|server|shared|personal) ;; *) usage "--preset must be server, shared or personal" ;; esac
for _a in $HOSTS; do
  case "$_a" in mes) ;; *[!a-z0-9-]*|"") usage "--hosts takes an app id such as mes" ;; esac
done
hosts() { case " $HOSTS " in *" $1 "*) return 0 ;; esac; return 1; }

# Tools. A test replaces pkgutil, installer and boldos, and only as a user who is not root.
REQ_TEAM="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$TEAM\""
PKGUTIL=/usr/sbin/pkgutil INSTALLER=/usr/sbin/installer BOLDOS=/usr/local/bin/boldos SPCTL=/usr/sbin/spctl
FDESETUP=/usr/bin/fdesetup SYSCTL=/usr/sbin/sysctl PMSET=/usr/bin/pmset CSRUTIL=/usr/bin/csrutil DF=/bin/df
DSEDITGROUP=/usr/sbin/dseditgroup CAFFEINATE=/usr/bin/caffeinate
VERIFY_WAIT=90   # seconds a red verify may take to turn green (the lifeboat starts after helperd answers)
GATE_WAIT=720    # seconds a service may wait for its first start (verify itself makes it red 11 minutes after the Mac's start)
PROTO="=https" WAIT=180 TMPROOT=/private/tmp
NOW=$(date -u +%s)
if [ "${BOLD_INSTALL_TEST:-}" = 1 ]; then
  [ "$(id -u)" != 0 ] || fail 77 root "BOLD_INSTALL_TEST is for tests and is refused as root"
  echo "install-from-feed: test mode: file:// URLs and the fakes in BOLD_INSTALL_TEST_BIN are in use" >&2
  REQ_TEAM=${BOLD_INSTALL_TEST_REQUIREMENT:-$REQ_TEAM}
  T=${BOLD_INSTALL_TEST_BIN:-}
  [ -z "$T" ] || { PKGUTIL=$T/pkgutil INSTALLER=$T/installer BOLDOS=$T/boldos SPCTL=$T/spctl; }
  [ -z "$T" ] || { FDESETUP=$T/fdesetup SYSCTL=$T/sysctl PMSET=$T/pmset CSRUTIL=$T/csrutil DF=$T/df DSEDITGROUP=$T/dseditgroup CAFFEINATE=$T/caffeinate; }
  STATE=${BOLD_INSTALL_TEST_STATE:-$TMPROOT/boldos-install-test-state}   # never the real state directory in a test
  VERIFY_WAIT=${BOLD_INSTALL_TEST_VERIFY_WAIT:-0} GATE_WAIT=${BOLD_INSTALL_TEST_GATE_WAIT:-0}
  PROTO="=https,file" WAIT=${BOLD_INSTALL_TEST_WAIT:-5} TMPROOT=${TMPDIR:-/tmp}
  NOW=${BOLD_INSTALL_TEST_NOW:-$NOW}
else
  [ "$(id -u)" = 0 ] || fail 77 root "run it as root (sudo): it installs a pkg"
fi

# An allowed URL: https only (file:// too in test mode), printable, no space or quote.
url_ok() {
  case "$1" in
    https://?*) ;;
    file:///*) [ "$PROTO" = "=https,file" ] || return 1 ;;
    *) return 1 ;;
  esac
  [ "${#1}" -le 2048 ] || return 1
  printf '%s' "$1" | LC_ALL=C grep -Eq '^[[:graph:]]+$' && ! printf '%s' "$1" | grep -q "[\"'\\\\]"
}

# ── preflight ───────────────────────────────────────────────────────────────────────────────────────────────────
# Read-only: it runs before anything is written, and a refusal says that nothing was changed.
refuse() { fail 20 preflight "$1 Nothing was changed."; }
note() { echo "install: note $*"; }
tool() { "$@" </dev/null 2>/dev/null; }
# Did a first setup finish here? helperd then writes `preset` in decisions.json. The preset file alone does not say it:
# this script writes that before the pkg runs. A decisions.json that cannot be read counts as finished.
setup_finished() {
  [ -e "$STATE/decisions.json" ] || return 1
  tool plutil -convert json -o /dev/null "$STATE/decisions.json" || return 0
  tool plutil -extract preset raw -o - "$STATE/decisions.json" >/dev/null
}
# The FileVault state: on, off, enabling (deferred to the next login), decrypting, encrypting, or unknown.
filevault_state() {
  _st=$(tool "$FDESETUP" status) || { echo unknown; return; }
  case "$_st" in
    *"Deferred enablement"*) echo enabling ;;
    *"Decryption in progress"*) echo decrypting ;;
    *"Encryption in progress"*) echo encrypting ;;
    *"FileVault is On"*) echo on ;;
    *"FileVault is Off"*) echo off ;;
    *) echo unknown ;;
  esac
}
FV=$(filevault_state)
if hosts mes; then
  case "$FV" in
    off) ;;
    on|encrypting) refuse "This Mac has FileVault turned on. Mes does not work with FileVault yet." ;;
    enabling) refuse "This Mac is set to turn FileVault on at the next login. Mes does not work with FileVault yet." ;;
    decrypting) refuse "This Mac's disk is still encrypted with FileVault. Mes does not work with FileVault yet." ;;
    *) refuse "BoldOS could not read whether FileVault is on, and Mes does not work with FileVault yet." ;;
  esac
  [ "$(tool "$SYSCTL" -n kern.hv_support)" = 1 ] || refuse "This Mac cannot run virtual machines (kern.hv_support), and Mes needs one."
  _free=$(tool "$DF" -k / | awk 'NR == 2 { print int($4 / 1048576) }')
  case "$_free" in ''|*[!0-9]*) _free=0 ;; esac
  [ "$_free" -ge "$MES_FREE_GB" ] || refuse "Mes needs ${MES_FREE_GB} GB free on the startup disk, and this Mac has ${_free} GB."
  _mem=$(tool "$SYSCTL" -n hw.memsize)
  case "$_mem" in ''|*[!0-9]*) _mem=0 ;; esac
  [ $((_mem / 1073741824)) -ge 16 ] || note "this Mac has $((_mem / 1073741824)) GB of memory; Mes runs best with 16 GB or more"
else
  case "$FV" in
    on|encrypting|enabling) note "FileVault is on: BoldOS's own jobs are LaunchDaemons and start once the disk is unlocked at boot, with no login" ;;
  esac
fi
if [ "$PRESET" = personal ]; then
  # The owner's own Mac: the account that ran sudo is the install owner. It must be a logged-in admin.
  _u=${SUDO_USER:-} _uid=${SUDO_UID:-}
  case "$_uid" in ''|*[!0-9]*) _uid=0 ;; esac
  [ -n "$_u" ] && [ "$_uid" -ge 501 ] || refuse "Run this with sudo from your own admin account: the personal preset makes that account the install owner."
  tool "$DSEDITGROUP" -o checkmember -m "$_u" admin >/dev/null || refuse "The account $_u is not an admin of this Mac: the personal preset needs an admin owner."
fi
# A MacBook on battery is fine (the owner, 2026-12-21): the install is short,
# and this script keeps it awake (below). A nearly empty battery is a clear warning, never a refusal: the Mac could die in
# the middle of the installer.
_b=$(tool "$PMSET" -g batt)
case "$_b" in *"'Battery Power'"*)
  _pc=$(printf '%s\n' "$_b" | sed -n 's/.*InternalBattery.*[^0-9]\([0-9][0-9]*\)%.*/\1/p' | head -n 1)
  [ "${_pc:-100}" -ge "$BATT_LOW" ] ||
    note "WARNING: the battery is at ${_pc} percent. If it runs out during the install, BoldOS can be left half installed. Connect the power adapter now."
  note "this MacBook is on battery power (${_pc:-unknown} percent): keep the lid open until the install ends" ;;
esac
if [ -n "$PRESET" ] && [ -e "$STATE/preset" ]; then
  _was=$(head -n 1 "$STATE/preset" 2>/dev/null)
  if [ "$_was" != "$PRESET" ]; then
    ! setup_finished || refuse "BoldOS on this Mac already has the preset ${_was:-unknown}; boldos setup changes it."
    note "an install that did not finish left the preset ${_was:-unknown}; this one uses $PRESET"
  fi
fi
case "$(tool "$CSRUTIL" status)" in *disabled*) note "System Integrity Protection is off" ;; esac
case "$(tool "$SYSCTL" -n kern.bootargs)" in *amfi_get_out_of_my_way=1*|*amfi=0x80*) note "AMFI is off (boot-args)" ;; esac
ok preflight "FileVault $FV; preset ${PRESET:-not seeded}; $(if [ -n "${HOSTS# }" ]; then echo "hosts${HOSTS}"; else echo "BoldOS only"; fi)"

# Keep this Mac awake until this script ends, however it ends (-w): a MacBook on battery idle-sleeps within minutes, and a
# sleep would stop the download or the installer half way. It does not stop the sleep of a closed lid. It holds none of
# this script's descriptors, so a caller that reads the output through a pipe does not wait for it.
"$CAFFEINATE" -i -w $$ </dev/null >/dev/null 2>&1 &

W=$(mktemp -d "$TMPROOT/boldos-install.XXXXXXXX") || fail 10 fetch-feed "cannot make a temporary directory"
chmod 700 "$W"
trap 'rm -rf "$W"' EXIT
trap 'exit 130' INT TERM HUP

# fetch <url> <file> <max bytes> <max seconds>: curl, the allowed protocols only, redirects kept on them.
fetch() {
  curl --proto "$PROTO" --proto-redir "$PROTO" --tlsv1.2 -fsSL --connect-timeout 20 --max-time "$4" \
    --max-filesize "$3" -o "$2" "$1" </dev/null 2>"$W/curl.err"
}
curl_why() { tail -n 1 "$W/curl.err" 2>/dev/null | tr -d '\r' | cut -c1-200; }
# take <name> <file> <max bytes>: with --from, copy DIR/<name> (a plain file, no symlink, at most <max> bytes) into
# the root-only work directory. The checks then read only that copy.
take() {
  [ -f "$FROM/$1" ] && [ ! -L "$FROM/$1" ] || { echo "$FROM/$1 is not a plain file" >"$W/curl.err"; return 1; }
  [ "$(bytes "$FROM/$1")" -le "$3" ] || { echo "$FROM/$1 is larger than $3 bytes" >"$W/curl.err"; return 1; }
  cat "$FROM/$1" >"$2" 2>"$W/curl.err"
}
bytes() { wc -c < "$1" | tr -d ' '; }
# json <key path>: one value of the checked feed (plutil reads JSON). Empty when it is missing.
json() { plutil -extract "$1" raw -o - "$W/feed.json" </dev/null 2>/dev/null; }
is_int() { printf '%s' "$1" | grep -Eqx '[1-9][0-9]{0,17}'; }

# ── fetch-feed ──────────────────────────────────────────────────────────────────────────────────────────────────
if [ -n "$FROM" ]; then
  FEED="$FROM/feed.json"
  take feed.json "$W/feed.json" "$MAX_FEED" || fail 10 fetch-feed "cannot read $FEED: $(curl_why)"
  take feed.json.sig "$W/feed.json.sig" "$MAX_SIG" || fail 10 fetch-feed "cannot read $FEED.sig: $(curl_why)"
else
  url_ok "$FEED" || fail 10 fetch-feed "the feed URL must be one https:// URL: $FEED"
  fetch "$FEED" "$W/feed.json" "$MAX_FEED" 60 || fail 10 fetch-feed "cannot read $FEED: $(curl_why)"
  fetch "$FEED.sig" "$W/feed.json.sig" "$MAX_SIG" 60 || fail 10 fetch-feed "cannot read $FEED.sig: $(curl_why)"
fi
# --max-filesize needs a known length; a stream without one is checked here.
[ "$(bytes "$W/feed.json")" -le "$MAX_FEED" ] || fail 10 fetch-feed "the feed is larger than $MAX_FEED bytes"
[ "$(bytes "$W/feed.json.sig")" -le "$MAX_SIG" ] || fail 10 fetch-feed "the signature is larger than $MAX_SIG bytes"
ok fetch-feed "$FEED ($(bytes "$W/feed.json") bytes, signature $(bytes "$W/feed.json.sig") bytes)"

# ── feed-signature ──────────────────────────────────────────────────────────────────────────────────────────────
# helperd's check (update.rs, verify_feed_signature): codesign --verify --detached <sig> -R =<requirement> <feed>.
if ! codesign --verify --detached "$W/feed.json.sig" -R "=$REQ_TEAM" "$W/feed.json" </dev/null >"$W/cs.out" 2>&1; then
  fail 11 feed-signature "the feed is not signed by a Developer ID Application certificate of Team ID $TEAM: $(tail -n 1 "$W/cs.out" | cut -c1-200)"
fi
ok feed-signature "Developer ID Application, Team ID $TEAM"

# ── feed-times (and the parse) ──────────────────────────────────────────────────────────────────────────────────
[ "$(json format)" = "boldos.feed/1" ] || fail 12 feed-times "the feed format is not boldos.feed/1"
case "$(json channel)" in stable|beta) ;; *) fail 12 feed-times "the feed channel must be stable or beta" ;; esac
GEN=$(json generated_at) EXP=$(json expires_at)
is_int "$GEN" && is_int "$EXP" || fail 12 feed-times "the feed has no generated_at or expires_at (unix seconds)"
if [ "$EXP" -le "$GEN" ] || [ $((EXP - GEN)) -gt "$MAX_LIFETIME" ]; then
  fail 12 feed-times "the feed is valid from $GEN to $EXP: it must expire after it is generated and within 90 days"
fi
[ "$GEN" -le $((NOW + CLOCK_SKEW)) ] || fail 12 feed-times "the feed was generated at $GEN, more than a day after this Mac's clock ($NOW): check the clock"
[ "$NOW" -lt "$EXP" ] || fail 12 feed-times "the feed expired at $EXP (now $NOW): the publisher has not signed a fresh feed"

# The releases: each one must be well formed (helperd refuses the whole feed otherwise); take the highest version.
N=$(json releases)
is_int "$N" || fail 12 feed-times "the feed lists no release"
i=0 SEEN=" "
: >"$W/versions"
while [ "$i" -lt "$N" ]; do
  V=$(json "releases.$i.version") U=$(json "releases.$i.url") H=$(json "releases.$i.sha256") S=$(json "releases.$i.size")
  printf '%s' "$V" | grep -Eqx '(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})' \
    || fail 12 feed-times "releases[$i]: version is not MAJOR.MINOR.PATCH"
  url_ok "$U" || fail 12 feed-times "releases[$i]: url must be one https:// URL"
  printf '%s' "$H" | grep -Eqx '[0-9a-f]{64}' || fail 12 feed-times "releases[$i]: sha256 must be 64 lowercase hex digits"
  is_int "$S" && [ "$S" -le "$MAX_PKG" ] || fail 12 feed-times "releases[$i]: size must be 1 to $MAX_PKG bytes"
  case "$SEEN" in *" $V "*) fail 12 feed-times "the feed lists one version twice" ;; esac
  SEEN="$SEEN$V "
  printf '%s\n' "$V" | awk -F. -v i="$i" '{ printf "%09d%09d%09d %d\n", $1, $2, $3, i }' >>"$W/versions"
  i=$((i + 1))
done
BEST=$(sort -r "$W/versions" | head -n 1 | awk '{ print $2 }')
VERSION=$(json "releases.$BEST.version") PKG_URL=$(json "releases.$BEST.url")
SHA=$(json "releases.$BEST.sha256") SIZE=$(json "releases.$BEST.size")
ok feed-times "valid until $EXP; BoldOS $VERSION"

# ── fetch-pkg ───────────────────────────────────────────────────────────────────────────────────────────────────
PKG="$W/BoldOS-$VERSION.pkg"
if [ -n "$FROM" ]; then
  NAME=${PKG_URL##*/}
  printf '%s' "$NAME" | grep -Eqx '[A-Za-z0-9][A-Za-z0-9._-]{0,200}' || fail 13 fetch-pkg "the feed's url does not end in a file name: $PKG_URL"
  take "$NAME" "$PKG" "$SIZE" || fail 13 fetch-pkg "cannot read $FROM/$NAME: $(curl_why)"
  ok fetch-pkg "$FROM/$NAME (the feed's $PKG_URL)"
else
  fetch "$PKG_URL" "$PKG" "$SIZE" 1800 || fail 13 fetch-pkg "cannot read $PKG_URL: $(curl_why)"
  ok fetch-pkg "$PKG_URL"
fi

# ── pkg-hash ────────────────────────────────────────────────────────────────────────────────────────────────────
GOT_SIZE=$(bytes "$PKG")
[ "$GOT_SIZE" = "$SIZE" ] || fail 14 pkg-hash "the pkg is $GOT_SIZE bytes; the feed says $SIZE"
GOT_SHA=$(shasum -a 256 "$PKG" </dev/null | awk '{ print $1 }')
[ "$GOT_SHA" = "$SHA" ] || fail 14 pkg-hash "the pkg's SHA-256 is $GOT_SHA; the feed says $SHA"
ok pkg-hash "$SIZE bytes, sha256 $SHA"

# ── pkg-signature ───────────────────────────────────────────────────────────────────────────────────────────────
# The rules of helperd's update::pkg_team: an Apple-issued developer certificate, the first certificate a Developer
# ID Installer, its Team ID the pin. Then the notary line, when pkgutil shows one.
"$PKGUTIL" --check-signature "$PKG" </dev/null >"$W/sig.txt" 2>&1 || fail 15 pkg-signature "pkgutil --check-signature refused the pkg: $(grep -m1 'Status:' "$W/sig.txt" | sed 's/^ *//' | cut -c1-200)"
STATUS=$(sed -n 's/^[[:space:]]*Status:[[:space:]]*//p' "$W/sig.txt" | head -n 1)
case "$STATUS" in
  "signed by a developer certificate issued by Apple"*) ;;
  *) fail 15 pkg-signature "not signed with an Apple-issued Developer ID ($STATUS)" ;;
esac
CERT=$(sed -n 's/^[[:space:]]*1\. Developer ID Installer:[[:space:]]*//p' "$W/sig.txt" | head -n 1)
[ -n "$CERT" ] || fail 15 pkg-signature "no Developer ID Installer certificate"
PKG_TEAM=$(printf '%s\n' "$CERT" | sed -n 's/.*(\([A-Z0-9]\{10\}\))[[:space:]]*$/\1/p')
[ -n "$PKG_TEAM" ] || fail 15 pkg-signature "no Team ID in the certificate name"
[ "$PKG_TEAM" = "$TEAM" ] || fail 15 pkg-signature "the pkg is signed by Team ID $PKG_TEAM, not $TEAM"
NOTARY=$(sed -n 's/^[[:space:]]*Notarization:[[:space:]]*//p' "$W/sig.txt" | head -n 1)
case "$NOTARY" in
  "")
    # A stapled pkg often has no Notarization line in pkgutil's answer. Gatekeeper's own install check reads the
    # stapled ticket (offline) and names the source.
    SRC=""
    [ -x "$SPCTL" ] && SRC=$("$SPCTL" -a -vv -t install "$PKG" </dev/null 2>&1 | sed -n 's/^source=//p' | head -n 1)
    case "$SRC" in
      "Notarized Developer ID") NOTE="notarized (stapled ticket, spctl)" ;;
      *) NOTE="pkgutil shows no notary line; spctl source: ${SRC:-none}" ;;
    esac ;;
  "trusted by the Apple notary service"*) NOTE="notarized" ;;
  *) fail 15 pkg-signature "the pkg is not notarized ($NOTARY)" ;;
esac
ok pkg-signature "Developer ID Installer, Team ID $TEAM, $NOTE"

if [ "$DRY" = 1 ]; then
  ok dry-run "stopped before install; BoldOS $VERSION passed every check"
  exit 0
fi

# ── install ─────────────────────────────────────────────────────────────────────────────────────────────────────
# The preset seed first (the preflight checked that no finished setup has another one): the pkg's postinstall reads it.
if [ -n "$PRESET" ]; then
  [ ! -L "$STATE" ] && [ ! -L "$STATE/preset" ] || fail 16 install "$STATE/preset is a symbolic link"
  mkdir -p "$STATE" && chmod 755 "$STATE" && printf '%s\n' "$PRESET" >"$STATE/preset.new" && chmod 644 "$STATE/preset.new" &&
    mv -f "$STATE/preset.new" "$STATE/preset" || fail 16 install "cannot write the preset to $STATE/preset"
fi
if ! "$INSTALLER" -pkg "$PKG" -target / </dev/null >"$W/installer.log" 2>&1; then
  fail 16 install "installer failed: $(grep -v '^[[:space:]]*$' "$W/installer.log" | tail -n 1 | cut -c1-200)"
fi
ok install "BoldOS $VERSION"

# ── wait-ready ──────────────────────────────────────────────────────────────────────────────────────────────────
# helperd answers `boldos status` once the pkg's daemons run. Bounded: WAIT seconds.
waited=0 rc=1
while :; do
  if [ -x "$BOLDOS" ]; then
    "$BOLDOS" status --json </dev/null >"$W/status.json" 2>/dev/null
    rc=$?
    [ "$rc" = 0 ] && break
  fi
  [ "$waited" -lt "$WAIT" ] || fail 17 wait-ready "helperd did not answer in ${WAIT} s (boldos status exit $rc)"
  sleep 2
  waited=$((waited + 2))
done
ok wait-ready "helperd answered after ${waited} s"

# ── setup ───────────────────────────────────────────────────────────────────────────────────────────────────────
# The one command that reads this script's stdin: the first line is the approval passphrase.
if [ -n "$ANSWERS" ]; then
  "$BOLDOS" setup --answers "$ANSWERS" --passphrase-stdin >"$W/setup.out" 2>"$W/setup.err"
  rc=$?
  if [ "$rc" != 0 ]; then
    why=$(grep '^boldos: ' "$W/setup.err" | tail -n 1 | sed 's/^boldos: //' | cut -c1-200)
    [ -n "$why" ] || why=$(grep -v '^[[:space:]]*$' "$W/setup.out" | tail -n 1 | cut -c1-200)
    fail 18 setup "boldos setup exit $rc: $why"
  fi
  ok setup "applied $(basename "$ANSWERS")"
fi

# ── verify ──────────────────────────────────────────────────────────────────────────────────────────────────────
# A red line can be a part that is still starting: the lifeboat starts after helperd answers, and its line is RED for
# about a minute on a fresh install (m6, 2026-12-18). So a red verify (exit 2) is read again for up to VERIFY_WAIT s. One
# with a service that waits for its first start (`wait`, not red) proves nothing yet: it is read again for up to GATE_WAIT s, and a
# service that still waits then fails the step.
waited=0 red=0
waits() { sed -n 's/^ *wait \([a-z]*\/[^ ]*row\.[^ ]*\) .*/\1/p' "$W/verify.out" | tr '\n' ' ' | sed 's/ $//'; }
while :; do
  "$BOLDOS" verify </dev/null >"$W/verify.out" 2>&1
  rc=$?
  if [ "$rc" = 2 ]; then
    [ "$red" -lt "$VERIFY_WAIT" ] || break
    red=$((red + 5))
  elif [ "$rc" = 0 ] && [ -n "$(waits)" ]; then
    [ "$waited" -lt "$GATE_WAIT" ] || break
    waited=$((waited + 5)) red=0
  else
    break
  fi
  sleep 5
done
if [ "$rc" != 0 ]; then
  fail 19 verify "boldos verify exit $rc: $(grep -m1 '^[[:space:]]*RED' "$W/verify.out" | sed 's/^[[:space:]]*//' | cut -c1-200)"
fi
[ -z "$(waits)" ] || fail 19 verify "not started: $(waits)"
STATE=""
if "$BOLDOS" status --json </dev/null >"$W/status.json" 2>/dev/null; then
  STATE=$(plutil -extract data.last_change.state raw -o - "$W/status.json" </dev/null 2>/dev/null)
fi
if [ -n "$ANSWERS" ] && [ "$STATE" != ready ]; then
  fail 19 verify "the install state is ${STATE:-unknown}, not ready (boldos status shows why)"
fi
ok verify "boldos verify exit 0; install state ${STATE:-unknown}"
exit 0
