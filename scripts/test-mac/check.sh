#!/bin/sh
# scripts/test-mac/check.sh: the owner's one-sitting checklist on the test Mac, after BoldOS is installed from a pkg.
# It checks what the build lanes could test only with fakes (docs/pkg-vm-test.md, "The test-Mac checklist").
#
#   sh scripts/test-mac/check.sh [--pkg PATH] [--json] [--no-sudo] [--dry-run]
#
#   --pkg PATH   a notarized BoldOS pkg: its version is read (pkgutil --expand into a temp folder). Never installed.
#   --json       one JSON object at the end instead of the text lines.
#   --no-sudo    do not ask for sudo: the root-only reads are SKIP.
#   --dry-run    print the plan and run nothing.
#
# It reads and reports. The only changes it makes are its own fixtures, and the exit trap removes each one:
#   - a temp folder (mktemp);
#   - a throwaway project folder under a code root (~/git and the others in crates/bold-helperd/src/disk.rs), which
#     `boldos spotlight exclude` then `include` act on;
#   - the plugin `test-mac-check`, linked from the temp folder, with its trusted source `local:test-mac-check` and
#     its plugin data.
# Trusting a new plugin source and `plugin remove --purge` can be asked (an approval). The script then shows the
# approval command and waits: you run it in another terminal. It never runs an approval itself.
# It runs as you, not root. It asks for sudo once, at the start, for the root-only reads only, and says why.
# It never prints a secret, a profile name or file contents: counts and states only.
# Output: one line per check, PASS / FAIL / SKIP / INFO with a short reason, then a summary. Exit 0 when no FAIL,
# 1 when a check failed, 64 on a usage error.
set -u

# The names: scripts/release/pkg/names.sh (tests/test-mac-check.sh fails when these differ from it).
NAMESPACE=co.boldos
OLD_NAMESPACE=com.boldos
LABELS="helperd web supd rootsupd appsupd lifeboat"
RLIB=/Library/BoldOS
RAS="/Library/Application Support/BoldOS"
RDATA=/var/boldos
RRUN=/var/run/boldos
SOCKET=/var/run/boldos/helper.sock
RCLI=/usr/local/bin/boldos

BOLDOS=${BOLDOS:-$RCLI}
JQ=${JQ:-/usr/bin/jq}
FIX_ID=test-mac-check
CODE_ROOTS="git src code dev Developer Projects repos work"
SLOT_DIR="$RRUN/slots"

JSON=0; DRY=0; SUDO_OK=1; PKG=""
while [ $# -gt 0 ]; do
  case "$1" in
    --json) JSON=1 ;;
    --dry-run) DRY=1 ;;
    --no-sudo) SUDO_OK=0 ;;
    --pkg) [ $# -ge 2 ] || { echo "check.sh: --pkg needs a path" >&2; exit 64; }; PKG=$2; shift ;;
    -h|--help) sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "check.sh: unknown option $1 (see --help)" >&2; exit 64 ;;
  esac
  shift
done

if [ "$DRY" = 1 ]; then
  cat <<EOF
check.sh --dry-run: the plan. Nothing runs.
sudo: $([ "$SUDO_OK" = 1 ] && echo "asked once at the start, for the root-only reads in 2 and 4" || echo "not asked (--no-sudo): the root-only reads are SKIP")
0 helper      $BOLDOS status --json: the helper answers (most checks need it)
1 namespace   launchctl print system/$NAMESPACE.{$(echo "$LABELS" | tr ' ' ',')}; the plists in /Library/LaunchDaemons;
              no $OLD_NAMESPACE job in the system or gui domain and no $OLD_NAMESPACE plist; pkgutil --pkgs has only
              $NAMESPACE.release.* receipts; $RLIB/current, $RCLI, $RAS, $RDATA, $SOCKET
2 security    boldos verify security --json (helperd runs it as root): network_time, managed_by_profile, sharing;
              sudo reads to compare: the timed key, the profile count, the Remote Management file; pgrep mediasharingd
3 downgrade   $([ -n "$PKG" ] && echo "pkg $PKG:" || echo "SKIP without --pkg PATH; with it:") pkgutil --check-signature, spctl -t install,
              pkgutil --expand into the temp folder, the ids and versions in Distribution and PackageInfo, against
              the installed release. Never installs.
4 spotlight   make ~/<code root>/boldos-test-mac-check-<pid>/{Cargo.toml,target/}; boldos disk --json finds its place;
              boldos spotlight exclude <place> --dry-run, exclude, receipt, $RLIB/bin/bold-mdexclude list (as you,
              the list System Settings shows); mdutil -s /, then a
              file with a unique token in the excluded place and a control beside it: mdfind -onlyin finds the
              control and not the excluded one (up to 30 s; SKIP when indexing is off); include, receipt gone, the
              list no longer has it; the folder is removed
5 sim         only with simslim on PATH: boldos sim --json (the list). Never boots, shuts down or deletes a simulator.
6 overload    $RAS/lifeboat/overload.jsonl readable; boldos status --json has data.lifeboat.last_overload
7 room        boldos room --json and its data.memory.swap_can_grow; $SLOT_DIR mode, owner, group, its files;
              you are in _boldctl; boldos slot --json; boldos slot run -- true
8 plugin      write a fixture plugin '$FIX_ID' in the temp folder; boldos plugin trust local:$FIX_ID (may be asked);
              boldos plugin link; boldos plugin $FIX_ID; boldos verify plugins --json shows its red line as warn:;
              boldos plugin remove $FIX_ID --purge (may be asked); untrust; boldos plugin shows it gone
9 verify      boldos verify --json: exit 0 (before setup a module never applied reads "not applied yet", not red);
              the counts, and the red checks by module/check; with FileVault on (fdesetup
              status), the lines boot/filevault-owner, filevault/unlock_reach and filevault/unlock_auth
10 macos      reads only: pmset -g cap (autorestartatconnect) and its value; defaults read com.apple.CrashReporter
              DialogType; sw_vers -productVersionExtra; sysctl iogpu.wired_limit_mb
11 backup     with a Time Machine destination (tmutil destinationinfo): boldos disk --json gives places backed_up
cleanup       the trap removes each fixture that still exists, the Spotlight exclusion first
EOF
  exit 0
fi

if [ "$(id -u)" = 0 ] || [ -n "${SUDO_USER:-}" ]; then
  echo "check.sh: run it as yourself, not with sudo. It asks for sudo itself, once, for the root-only reads." >&2
  exit 64
fi

T=$(mktemp -d "${TMPDIR:-/tmp}/boldos-check.XXXXXX") || { echo "check.sh: mktemp failed" >&2; exit 70; }
RESULTS="$T/results.tsv"
: > "$RESULTS"
TTY=0
if [ -t 0 ] && [ -r /dev/tty ]; then TTY=1; fi

# --- output ----------------------------------------------------------------------------------------------------
# rec <PASS|FAIL|SKIP|INFO> <check> <reason>
rec() {
  _r=$(printf '%s' "$3" | tr '\t\n' '  ')
  printf '%s\t%s\t%s\n' "$1" "$2" "$_r" >> "$RESULTS"
  [ "$JSON" = 1 ] || printf '%-4s %-22s %s\n' "$1" "$2" "$_r"
}
say() { if [ "$JSON" = 1 ]; then printf '%s\n' "$*" >&2; else printf '%s\n' "$*"; fi; }

# --- fixtures and the trap ---------------------------------------------------------------------------------------
SPOT_PLACE=""; SPOT_DIR=""; PLUGIN_LINKED=0; TRUSTED_BY_US=0
cleanup() {
  # The exclusion goes first, while its folder still exists: helperd finds the path again from the place id.
  if [ -n "$SPOT_PLACE" ]; then
    if "$BOLDOS" spotlight include "$SPOT_PLACE" --json >/dev/null 2>&1; then
      SPOT_PLACE=""
    else
      say "cleanup: boldos spotlight include $SPOT_PLACE failed. $SPOT_DIR stays: run the include, then delete it."
    fi
  fi
  if [ -z "$SPOT_PLACE" ] && [ -n "$SPOT_DIR" ] && [ -d "$SPOT_DIR" ]; then rm -rf "$SPOT_DIR"; fi
  SPOT_DIR=""
  if [ "$PLUGIN_LINKED" = 1 ]; then
    "$BOLDOS" plugin remove "$FIX_ID" --json >/dev/null 2>&1 ||
      say "cleanup: boldos plugin remove $FIX_ID failed; run it yourself"
    PLUGIN_LINKED=0
  fi
  # The fixture's own data folder only (its id is fixed above).
  _pd="$HOME/Library/Application Support/BoldOS/plugin-data/$FIX_ID"
  if [ -d "$_pd" ]; then rm -rf "$_pd"; fi
  if [ "$TRUSTED_BY_US" = 1 ]; then
    "$BOLDOS" plugin untrust "local:$FIX_ID" --json >/dev/null 2>&1 ||
      say "cleanup: boldos plugin untrust local:$FIX_ID failed; run it yourself"
    TRUSTED_BY_US=0
  fi
  rm -rf "$T"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

# --- helpers ---------------------------------------------------------------------------------------------------
# run_bo <outfile> <args...>: run boldos, stdout to <outfile>, stderr to <outfile>.err; the exit code is returned.
run_bo() {
  _o=$1; shift
  "$BOLDOS" "$@" > "$_o" 2> "$_o.err"
}
jqf() { "$JQ" -r "$@" 2>/dev/null; }
# sudo_read <script>: one root read, only after the one sudo -v. Prints its output; fails when sudo is not ready.
SUDO_READY=0
sudo_read() {
  [ "$SUDO_READY" = 1 ] || return 1
  sudo -n /bin/sh -c "$1" 2>/dev/null
}
# wait_for_person <run>: show an approval command, wait for Return. 0: the person says it is done; 1: skipped.
wait_for_person() {
  [ "$TTY" = 1 ] || return 1
  {
    echo
    echo "BoldOS asks a person to approve this step. In ANOTHER terminal, run:"
    echo "    $1"
    printf 'Then press Return here (or type s and Return to skip this step): '
  } > /dev/tty
  read -r _ans < /dev/tty || return 1
  [ "$_ans" != s ]
}
# ver_gt <a> <b>: a > b for X.Y.Z versions.
ver_gt() {
  awk -v a="$1" -v b="$2" 'BEGIN { split(a, x, "."); split(b, y, ".");
    for (i = 1; i <= 3; i++) { if (x[i] + 0 > y[i] + 0) exit 0; if (x[i] + 0 < y[i] + 0) exit 1 } exit 1 }'
}

# --- preflight ---------------------------------------------------------------------------------------------------
if [ ! -x "$JQ" ]; then
  rec FAIL preflight.jq "no $JQ (it ships with macOS 15 and later); set JQ=<path>"
  exit 1
fi
if [ ! -x "$BOLDOS" ]; then
  rec FAIL preflight.cli "no $BOLDOS: is BoldOS installed?"
fi

if [ "$SUDO_OK" = 1 ] && [ -x "$BOLDOS" ]; then
  say "check.sh: sudo is asked once, now, for root-only reads. Root reads: the network-time switch (timed's"
  say "  preferences), the configuration-profile COUNT (profiles list) and the Remote Management launchd file."
  say "  Nothing is changed as root."
  if sudo -v; then SUDO_READY=1; else rec SKIP preflight.sudo "sudo was not given: the root-only reads are SKIP"; fi
elif [ "$SUDO_OK" = 0 ]; then
  rec SKIP preflight.sudo "--no-sudo: the root-only reads are SKIP"
fi

HELPER=0; _hrc="not run"
if [ -x "$BOLDOS" ]; then run_bo "$T/status.json" status --json; _hrc=$?; fi
if [ "$_hrc" = 0 ] && [ "$(jqf .ok "$T/status.json")" = true ]; then
  HELPER=1
  rec PASS helper "boldos status answers"
else
  rec FAIL helper "boldos status did not answer ok (exit $_hrc): the checks that need the helper are SKIP"
fi
need_helper() { [ "$HELPER" = 1 ] || { rec SKIP "$1" "the helper does not answer"; return 1; }; }

INSTALLED=""
if [ -L "$RLIB/current" ]; then INSTALLED=$(basename "$(readlink "$RLIB/current")"); fi

# --- 1. the co.boldos namespace ---------------------------------------------------------------------------------
check_namespace() {
  if [ ! -d "$RLIB" ]; then rec SKIP namespace "no $RLIB: BoldOS is not installed"; return; fi
  _miss=""
  for l in $LABELS; do
    launchctl print "system/$NAMESPACE.$l" >/dev/null 2>&1 || _miss="$_miss $NAMESPACE.$l"
  done
  if [ -z "$_miss" ]; then rec PASS namespace.jobs "loaded: $NAMESPACE.{$(echo "$LABELS" | tr ' ' ',')}"
  else rec FAIL namespace.jobs "not loaded:$_miss"; fi
  _miss=""
  for l in $LABELS; do [ -f "/Library/LaunchDaemons/$NAMESPACE.$l.plist" ] || _miss="$_miss $NAMESPACE.$l.plist"; done
  if [ -z "$_miss" ]; then rec PASS namespace.plists "$LABELS: all in /Library/LaunchDaemons"
  else rec FAIL namespace.plists "missing:$_miss"; fi
  _sys=$(launchctl print system 2>/dev/null); _gui=$(launchctl print "gui/$(id -u)" 2>/dev/null)
  [ -n "$_sys" ] || rec FAIL namespace.system "launchctl print system gave nothing"
  [ -n "$_gui" ] || rec INFO namespace.gui "no gui/$(id -u) domain (nobody logged in at the screen?): its agents are not checked"
  _old=$(printf '%s\n' "$_sys" | grep -c "$OLD_NAMESPACE\." || true)
  _oldg=$(printf '%s\n' "$_gui" | grep -c "$OLD_NAMESPACE\." || true)
  _oldp=$(ls /Library/LaunchDaemons/"$OLD_NAMESPACE".* /Library/LaunchAgents/"$OLD_NAMESPACE".* \
    "$HOME/Library/LaunchAgents/$OLD_NAMESPACE".* 2>/dev/null | wc -l | tr -d ' ')
  if [ "$_old" = 0 ] && [ "$_oldg" = 0 ] && [ "$_oldp" = 0 ]; then
    rec PASS namespace.old "no $OLD_NAMESPACE job loaded (system, gui) and no $OLD_NAMESPACE plist"
  else
    rec FAIL namespace.old "$OLD_NAMESPACE: $_old system-domain lines, $_oldg gui-domain lines, $_oldp plists"
  fi
  _ref=$(grep -l "$OLD_NAMESPACE\." /Library/LaunchDaemons/"$NAMESPACE".*.plist 2>/dev/null | wc -l | tr -d ' ')
  if [ "$_ref" = 0 ]; then rec PASS namespace.plist-text "no $NAMESPACE plist names $OLD_NAMESPACE"
  else rec FAIL namespace.plist-text "$_ref $NAMESPACE plists name $OLD_NAMESPACE"; fi
  _pk=$(pkgutil --pkgs 2>/dev/null | grep -i boldos || true)
  _new=$(printf '%s\n' "$_pk" | grep -c "^$NAMESPACE\.release\." || true)
  _bad=$(printf '%s\n' "$_pk" | grep -v "^$NAMESPACE\.release\." | grep -c . || true)
  if [ "$_new" -gt 0 ] && [ "$_bad" = 0 ]; then
    rec PASS namespace.receipts "$_new pkg receipts, all $NAMESPACE.release.*"
  else
    rec FAIL namespace.receipts "$_new $NAMESPACE.release.* receipts, $_bad other BoldOS receipts (pkgutil --pkgs | grep -i boldos)"
  fi
  if [ -n "$INSTALLED" ]; then
    if pkgutil --pkg-info "$NAMESPACE.release.$INSTALLED" >/dev/null 2>&1; then
      rec PASS namespace.receipt-current "the receipt $NAMESPACE.release.$INSTALLED exists"
    else
      rec FAIL namespace.receipt-current "no receipt $NAMESPACE.release.$INSTALLED for the current release"
    fi
  fi
  _miss=""
  [ -L "$RLIB/current" ] && [ -d "$RLIB/current/" ] || _miss="$_miss $RLIB/current"
  [ -L "$RCLI" ] || _miss="$_miss $RCLI"
  [ -d "$RAS" ] || _miss="$_miss $RAS"
  [ -d "$RDATA" ] || _miss="$_miss $RDATA"
  [ -S "$SOCKET" ] || _miss="$_miss $SOCKET"
  if [ -z "$_miss" ]; then rec PASS namespace.paths "current -> $INSTALLED; the CLI link, state, data and socket exist"
  else rec FAIL namespace.paths "missing or wrong type:$_miss"; fi
}

# --- 2. the security module's report-only lines, as root -----------------------------------------------------------
check_security() {
  need_helper security || return
  run_bo "$T/sec.jsonl" verify security --json
  _rc=$?
  if [ "$_rc" != 0 ] && [ "$_rc" != 2 ]; then
    rec FAIL security "boldos verify security exit $_rc: $(head -c 200 "$T/sec.jsonl.err")"
    return
  fi
  _g() { jqf "select(.check == \"$1\") | .$2" "$T/sec.jsonl" | head -1; }
  _nt=$(_g network_time got); _ntd=$(_g network_time detail); _mp=$(_g managed_by_profile got); _mpd=$(_g managed_by_profile detail)
  _sh=$(_g sharing got)
  rec INFO security.read "network_time=$_nt managed_by_profile=$_mp sharing=${_sh:-?}"
  case "$_nt" in
    on|off) case "$_ntd" in
              (*"macOS default"*) rec PASS security.network-time "helperd read timed as root: no key, the macOS default ($_nt)" ;;
              (*) rec PASS security.network-time "helperd read the switch as root: $_nt" ;;
            esac ;;
    *) rec FAIL security.network-time "got '$_nt': the module did not read timed's key as root" ;;
  esac
  case "$_mpd" in
    *"profiles: unknown"*) rec FAIL security.profiles "the profile count is unknown: profiles list did not run as root" ;;
    "") rec FAIL security.profiles "no managed_by_profile line" ;;
    *) rec PASS security.profiles "got '$_mp' (detail: $(printf '%s' "$_mpd" | sed 's/, not changed by BoldOS//'))" ;;
  esac
  # Root reads to compare. Counts and states only: a profile's name is never printed.
  _rt=$(sudo_read 'defaults read /private/var/db/timed/Library/Preferences/com.apple.timed TMAutomaticTimeOnlyEnabled 2>/dev/null || echo none
pl=$(profiles list 2>/dev/null); case "$pl" in *"no configuration profiles"*) echo 0 ;; *profileIdentifier*) printf "%s\n" "$pl" | grep -c profileIdentifier ;; *) echo unknown ;; esac
f="/Library/Application Support/Apple/Remote Desktop/RemoteManagement.launchd"
if [ -f "$f" ]; then if grep -q enabled "$f"; then echo enabled; else echo present; fi; else echo absent; fi')
  if [ -z "$_rt" ]; then
    rec SKIP security.root-compare "no sudo: the direct root reads did not run"
  else
    _t=$(printf '%s\n' "$_rt" | sed -n 1p); _n=$(printf '%s\n' "$_rt" | sed -n 2p); _rm=$(printf '%s\n' "$_rt" | sed -n 3p)
    rec INFO security.root-read "timed TMAutomaticTimeOnlyEnabled=$_t; configuration profiles=$_n; RemoteManagement.launchd=$_rm"
    # No key (a fresh Mac) is the macOS default, on: the module must say so in its detail.
    case "$_t:$_nt:$_ntd" in
      1:on:*|0:off:*) rec PASS security.time-match "the module and the root read agree" ;;
      none:on:*"macOS default"*) rec PASS security.time-match "no key in timed's preferences; the module reads the macOS default, on" ;;
      *) rec FAIL security.time-match "root read $_t, the module said $_nt" ;;
    esac
    case "$_n" in
      unknown) rec SKIP security.profile-match "profiles list gave no answer as root" ;;
      *) case "$_mpd" in
           *"$_n configuration profile"*|*"configuration profiles: $_n"*|*"($_n configuration"*) rec PASS security.profile-match "count $_n in both" ;;
           *) if [ "$_n" = 0 ] && [ "$_mp" = none ]; then rec PASS security.profile-match "count 0 in both"
              else rec FAIL security.profile-match "root count $_n; the module said '$_mp'"; fi ;;
         esac ;;
    esac
    case "$_rm:$_sh" in
      enabled:*"Remote Management"*) rec PASS security.remote-management "on, and the module lists it" ;;
      enabled:*) rec FAIL security.remote-management "the file says enabled; the module does not list it" ;;
      *) rec INFO security.remote-management "file $_rm; the module $(case "$_sh" in (*"Remote Management"*) echo lists ;; (*) echo "does not list" ;; esac) it (ARDAgent also counts)" ;;
    esac
  fi
  if pgrep -x mediasharingd >/dev/null 2>&1; then _ms=running; else _ms="not running"; fi
  case "$_ms:$_sh" in
    running:*"Media Sharing"*|"not running:"*) rec PASS security.media-sharing "mediasharingd $_ms; the module agrees" ;;
    *) rec FAIL security.media-sharing "mediasharingd $_ms; the module said '$_sh'" ;;
  esac
}

# --- 3. the downgrade guard: the version inside a real pkg ----------------------------------------------------------
check_downgrade() {
  if [ -z "$PKG" ]; then rec SKIP downgrade "no --pkg PATH given"; return; fi
  if [ ! -f "$PKG" ]; then rec FAIL downgrade "no file at $PKG"; return; fi
  _sig=$(pkgutil --check-signature "$PKG" 2>&1)
  case "$_sig" in
    *"Developer ID Installer"*) rec PASS downgrade.signature "signed with a Developer ID Installer certificate" ;;
    *) rec FAIL downgrade.signature "no Developer ID Installer signature (pkgutil --check-signature)" ;;
  esac
  _team=$(printf '%s\n' "$_sig" | sed -n 's/.*Developer ID Installer: .*(\([A-Z0-9]\{10\}\)).*/\1/p' | head -1)
  if [ -r "$RLIB/anchor/team_id" ] && [ -n "$_team" ]; then
    if [ "$(tr -d ' \n' < "$RLIB/anchor/team_id")" = "$_team" ]; then rec PASS downgrade.team "the Team ID matches the anchor"
    else rec FAIL downgrade.team "the Team ID does not match $RLIB/anchor/team_id"; fi
  else
    rec SKIP downgrade.team "no anchor team_id, or no Team ID in the signature"
  fi
  if spctl -a -vv -t install "$PKG" 2>&1 | grep -q "Notarized Developer ID"; then
    rec PASS downgrade.notarized "spctl: accepted, Notarized Developer ID"
  else
    rec FAIL downgrade.notarized "spctl -t install does not say Notarized Developer ID"
  fi
  _x="$T/pkg-expanded"
  if ! pkgutil --expand "$PKG" "$_x" >/dev/null 2>&1; then rec FAIL downgrade.expand "pkgutil --expand failed"; return; fi
  # helperd's rule (pkg_version in crates/bold-helperd/src/update.rs): every pkg-ref id and pkg-info identifier is
  # <namespace>.release.<v>, and every version given is <v>.
  _ids=$( { grep -o '<pkg-ref [^>]*' "$_x/Distribution" | sed -n 's/.* id="\([^"]*\)".*/\1/p'
            cat "$_x"/*/PackageInfo 2>/dev/null | grep -o '<pkg-info [^>]*' | sed -n 's/.* identifier="\([^"]*\)".*/\1/p'; } | sort -u)
  _vers=$( { grep -o '<pkg-ref [^>]*' "$_x/Distribution" | sed -n 's/.* version="\([^"]*\)".*/\1/p'
             cat "$_x"/*/PackageInfo 2>/dev/null | grep -o '<pkg-info [^>]*' | sed -n 's/.* version="\([^"]*\)".*/\1/p'; } | sort -u)
  _ninfo=$(ls "$_x"/*/PackageInfo 2>/dev/null | wc -l | tr -d ' ')
  _nv=$(printf '%s\n' "$_vers" | grep -c .); _ni=$(printf '%s\n' "$_ids" | grep -c .)
  if [ "$_ninfo" -lt 1 ] || [ "$_nv" != 1 ] || [ "$_ni" != 1 ]; then
    rec FAIL downgrade.version "not one id and one version: $_ninfo PackageInfo, ids [$(echo $_ids)], versions [$(echo $_vers)]"
    return
  fi
  if [ "$_ids" != "$NAMESPACE.release.$_vers" ]; then
    rec FAIL downgrade.version "the id $_ids is not $NAMESPACE.release.$_vers: helperd would refuse it"
    return
  fi
  rec PASS downgrade.version "the pkg carries $_vers in Distribution and $_ninfo PackageInfo ($NAMESPACE.release.$_vers)"
  if [ -z "$INSTALLED" ]; then rec INFO downgrade.compare "no installed release to compare with"
  elif ver_gt "$_vers" "$INSTALLED"; then rec INFO downgrade.compare "$_vers is above the installed $INSTALLED: update.apply would accept it by version"
  else rec INFO downgrade.compare "$_vers is not above the installed $INSTALLED: update.apply would refuse it (exit 4, check version)"; fi
}

# --- 4. Spotlight exclude/include on a throwaway folder ----------------------------------------------------------
check_spotlight() {
  need_helper spotlight || return
  _root=""
  for r in $CODE_ROOTS; do
    if [ -d "$HOME/$r" ] && [ ! -L "$HOME/$r" ] && [ -w "$HOME/$r" ]; then _root="$HOME/$r"; break; fi
  done
  if [ -z "$_root" ]; then rec SKIP spotlight "no code root (~/git, ~/src, ...) to make the throwaway folder in"; return; fi
  SPOT_DIR="$_root/boldos-test-mac-check-$$"
  mkdir -p "$SPOT_DIR/target" || { rec FAIL spotlight "cannot make $SPOT_DIR"; SPOT_DIR=""; return; }
  printf '[package]\nname = "boldos-test-mac-check"\nversion = "0.0.0"\n' > "$SPOT_DIR/Cargo.toml"
  _tp="$SPOT_DIR/target"
  if ! run_bo "$T/disk.json" disk --json; then rec FAIL spotlight.place "boldos disk failed: $(head -c 200 "$T/disk.json.err")"; return; fi
  # By the end of the path: the worker's home may be spelled differently from $HOME.
  _place=$("$JQ" -r --arg p "/$(basename "$SPOT_DIR")/target" \
    '[.. | objects | select((.path? | type) == "string" and (.path | endswith($p))) | .place] | first // empty' \
    "$T/disk.json" 2>/dev/null)
  if [ -z "$_place" ]; then
    rec SKIP spotlight.place "boldos disk did not list $_tp (the search stops after 50000 folders)"
    return
  fi
  rec PASS spotlight.place "boldos disk lists the fixture as $_place"
  run_bo "$T/sx-dry.json" spotlight exclude "$_place" --dry-run --json
  # helperd reads the list through bold-mdexclude, the call System Settings makes: no Full Disk Access is needed.
  if [ "$(jqf .data.adds "$T/sx-dry.json")" = true ]; then rec PASS spotlight.dry-run "would add it; nothing changed"
  else rec FAIL spotlight.dry-run "the dry run did not say it would add: $(jqf '.error // .data.note' "$T/sx-dry.json")"; return; fi
  if ! run_bo "$T/sx.json" spotlight exclude "$_place" --json || [ "$(jqf .ok "$T/sx.json")" != true ]; then
    rec FAIL spotlight.exclude "$(jqf '.error // .data.note' "$T/sx.json")"
    return
  fi
  SPOT_PLACE=$_place
  _rcpt=$(jqf .data.receipt "$T/sx.json")
  rec PASS spotlight.exclude "helperd added it and read the list back"
  _rdir_ok=0; [ -n "$_rcpt" ] && [ -x "$(dirname "$_rcpt")" ] && _rdir_ok=1
  if [ "$_rdir_ok" = 0 ]; then rec SKIP spotlight.receipt "cannot look in the receipts folder as you"
  elif [ -f "$_rcpt" ]; then rec PASS spotlight.receipt "the receipt exists"
  else rec FAIL spotlight.receipt "no receipt at $_rcpt"; fi
  case "$(spot_listed "$(jqf .data.path "$T/sx.json")")" in
    yes) rec PASS spotlight.list-read "bold-mdexclude list, run as you, has the path" ;;
    no) rec FAIL spotlight.list-read "bold-mdexclude list, run as you, does not have the path" ;;
    *) rec SKIP spotlight.list-read "$RLIB/bin/bold-mdexclude list gave no list" ;;
  esac
  spot_mdfind "$_tp"
  if run_bo "$T/si.json" spotlight include "$_place" --json && [ "$(jqf .ok "$T/si.json")" = true ]; then
    SPOT_PLACE=""
    rec PASS spotlight.include "helperd removed it"
  else
    rec FAIL spotlight.include "$(jqf '.error // .data.note' "$T/si.json")"
    return
  fi
  if [ "$_rdir_ok" = 0 ]; then rec SKIP spotlight.receipt-gone "cannot look in the receipts folder as you"
  elif [ -f "$_rcpt" ]; then rec FAIL spotlight.receipt-gone "the receipt is still there"
  else rec PASS spotlight.receipt-gone "the receipt is gone"; fi
  case "$(spot_listed "$(jqf .data.path "$T/si.json")")" in
    no) rec PASS spotlight.list-read-gone "bold-mdexclude list no longer has the path" ;;
    yes) rec FAIL spotlight.list-read-gone "bold-mdexclude list still has the path" ;;
    *) rec SKIP spotlight.list-read-gone "$RLIB/bin/bold-mdexclude list gave no list" ;;
  esac
  rm -rf "$SPOT_DIR"; SPOT_DIR=""
}

# spot_listed <path>: yes or no, from Spotlight's exclusion list as System Settings shows it, read as you (the list is
# one for the whole Mac, and reading it needs no root); unknown when the program gives no list.
spot_listed() {
  if [ -z "$1" ] || ! "$RLIB/bin/bold-mdexclude" list > "$T/spot-list.json" 2>/dev/null; then echo unknown; return; fi
  "$JQ" -r --arg p "$1" 'if (.paths | type) != "array" then "unknown" elif (.paths | index($p)) then "yes" else "no" end' \
    "$T/spot-list.json" 2>/dev/null || echo unknown
}

# Spotlight's own answer, one line. The token files are made after the exclusion: one inside the excluded place, a
# control beside it. When mdfind finds the control, Spotlight has indexed that folder, so "not found" inside the
# place means something. They go with the fixture folder.
spot_mdfind() {
  _md=$(mdutil -s / 2>/dev/null | sed -n 2p | sed 's/^[[:space:]]*//; s/[[:space:]]*$//; s/\.$//')
  case "$_md" in
    ""|*disabled*) rec SKIP spotlight.mdfind "mdutil -s /: ${_md:-no answer}; Spotlight does not index, so mdfind proves nothing"; return ;;
  esac
  _tok="boldoscheck$$x$(date +%s)"
  printf '%s\n' "$_tok" > "$1/excluded-$_tok.txt" && printf '%s\n' "$_tok" > "$SPOT_DIR/control-$_tok.txt" ||
    { rec FAIL spotlight.mdfind "cannot write the token files"; return; }
  _i=0; _all=""
  while [ "$_i" -lt 30 ]; do
    _all=$(mdfind -onlyin "$SPOT_DIR" "$_tok" 2>/dev/null)
    case "$_all" in *"control-$_tok.txt"*) break ;; esac
    sleep 1; _i=$((_i + 1))
  done
  _in=$(mdfind -onlyin "$1" "$_tok" 2>/dev/null)
  case "$_all:$_in" in
    *"excluded-$_tok.txt"*) rec FAIL spotlight.mdfind "mdutil -s /: $_md; mdfind finds the file inside the excluded place" ;;
    *"control-$_tok.txt"*:) rec PASS spotlight.mdfind "mdutil -s /: $_md; mdfind finds the control (${_i} s) and nothing in the excluded place" ;;
    *:?*) rec FAIL spotlight.mdfind "mdutil -s /: $_md; mdfind -onlyin the excluded place finds $(printf '%s\n' "$_in" | grep -c .) files" ;;
    *) rec SKIP spotlight.mdfind "mdutil -s /: $_md; mdfind did not find the control file in 30 s, so its answer proves nothing" ;;
  esac
}

# --- 5. boldos sim (the list only) ---------------------------------------------------------------------------------
check_sim() {
  if ! command -v simslim >/dev/null 2>&1; then rec SKIP sim "simslim is not installed (brew install mobai-app/tap/simslim)"; return; fi
  if ! command -v xcrun >/dev/null 2>&1; then rec SKIP sim "no xcrun on PATH"; return; fi
  if [ ! -x "$BOLDOS" ]; then rec SKIP sim "no $BOLDOS"; return; fi
  if run_bo "$T/sim.json" sim --json; then
    _n=$("$JQ" -s '[.. | objects | select(has("udid"))] | length' "$T/sim.json" 2>/dev/null)
    _st=$("$JQ" -rs '[.. | objects | select(has("udid")) | .state] | group_by(.) | map("\(.[0]) \(length)") | join(", ")' "$T/sim.json" 2>/dev/null)
    rec PASS sim "boldos sim lists ${_n:-0} recorded simulators${_st:+ ($_st)}"
  else
    rec FAIL sim "boldos sim exit $?: $(head -c 200 "$T/sim.json.err")"
  fi
}

# --- 6. the overload log and status.last_overload ----------------------------------------------------------------
check_overload() {
  _log="$RAS/lifeboat/overload.jsonl"
  _n=0
  if [ ! -d "$RAS/lifeboat" ]; then
    rec SKIP overload.log "no $RAS/lifeboat folder"
  elif [ -e "$_log" ]; then
    if [ -r "$_log" ]; then
      _n=$(grep -c '"ev":"overload"' "$_log" || true)
      rec PASS overload.log "readable as you: $_n overload lines"
    else
      rec FAIL overload.log "$_log exists and you cannot read it"
    fi
  else
    rec INFO overload.log "no overload log yet (no overload recorded)"
  fi
  need_helper overload.status || return
  if "$JQ" -e '.data.lifeboat | has("last_overload")' "$T/status.json" >/dev/null 2>&1; then
    _lo=$(jqf '.data.lifeboat.last_overload | if . == null then "null" else "edge \(.edge), open \(.open), \(.minutes) min, why \(.why)" end' "$T/status.json")
    if [ "$_lo" = null ] && [ "${_n:-0}" -gt 0 ]; then
      rec FAIL overload.status "the log has overload lines, status says null"
    else
      rec PASS overload.status "status.data.lifeboat.last_overload: $_lo"
    fi
  else
    rec FAIL overload.status "boldos status has no data.lifeboat.last_overload"
  fi
}

# --- 7. room and slots ---------------------------------------------------------------------------------------------
check_room() {
  need_helper room || return
  run_bo "$T/room.json" room --json
  _rc=$?
  _v=$(jqf .data.verdict "$T/room.json")
  case "$_rc:$_v" in
    0:OK|0:LOW-DISK|5:WAIT|5:STOP|5:UNKNOWN) rec PASS room "verdict $_v, exit $_rc" ;;
    *) rec FAIL room "exit $_rc, verdict '$_v': $(head -c 200 "$T/room.json.err")" ;;
  esac
  if "$JQ" -e '.data.memory | has("swap_can_grow")' "$T/room.json" >/dev/null 2>&1; then
    rec PASS room.swap-can-grow "data.memory.swap_can_grow: $(jqf .data.memory.swap_can_grow "$T/room.json")"
  else
    rec FAIL room.swap-can-grow "boldos room --json has no data.memory.swap_can_grow"
  fi
  _files="slot1 slot2 slot3 slot4 slot5 slot6 slot7 slot8 starts"
  if [ ! -d "$SLOT_DIR" ]; then rec FAIL room.slot-dir "no $SLOT_DIR"; _files=""
  else
    _d=$(stat -f '%Lp %Su %Sg' "$SLOT_DIR")
    if [ "$_d" = "751 root _boldctl" ]; then rec PASS room.slot-dir "$SLOT_DIR is $_d"
    else rec FAIL room.slot-dir "$SLOT_DIR is '$_d', want '751 root _boldctl'"; fi
  fi
  _bad=""
  for f in $_files; do
    _p="$SLOT_DIR/$f"
    if [ -L "$_p" ] || [ ! -f "$_p" ]; then _bad="$_bad $f(missing-or-not-a-file)"; continue; fi
    _m=$(stat -f '%Lp %Su %Sg %l' "$_p")
    [ "$_m" = "660 root _boldctl 1" ] || _bad="$_bad $f($_m)"
  done
  if [ -z "$_files" ]; then :
  elif [ -z "$_bad" ]; then rec PASS room.slot-files "slot1..slot8 and starts are 660 root _boldctl, one link each"
  else rec FAIL room.slot-files "want '660 root _boldctl 1':$_bad"; fi
  # VM slots (docs/parts/vm.md): _boldsvc owns vm-1 and vm-2 so the supervisor's rows can lock them.
  if [ -n "$_files" ]; then
    _bad=""
    for f in vm-1 vm-2; do
      _p="$SLOT_DIR/$f"
      if [ -L "$_p" ] || [ ! -f "$_p" ]; then _bad="$_bad $f(missing-or-not-a-file)"; continue; fi
      _m=$(stat -f '%Lp %Su %Sg %l' "$_p")
      [ "$_m" = "660 _boldsvc _boldctl 1" ] || _bad="$_bad $f($_m)"
    done
    [ -e "$SLOT_DIR/vm-3" ] && _bad="$_bad vm-3(must-not-exist)"
    _r=$(stat -f '%Lp %Su' "$SLOT_DIR/vm-reserve.json" 2>/dev/null)
    [ "$_r" = "644 root" ] || _bad="$_bad vm-reserve.json($_r)"
    if [ -z "$_bad" ]; then rec PASS room.vm-files "vm-1, vm-2 are 660 _boldsvc _boldctl; vm-reserve.json is 644 root"
    else rec FAIL room.vm-files "want vm-1, vm-2 '660 _boldsvc _boldctl 1', vm-reserve.json '644 root':$_bad"; fi
  fi
  if id -Gn | tr ' ' '\n' | grep -qx _boldctl; then rec PASS room.group "you are in _boldctl"
  else rec FAIL room.group "you are not in _boldctl (log out and in after the install?)"; fi
  if run_bo "$T/slots.json" slot --json; then rec PASS room.slot-list "boldos slot answers"
  else rec FAIL room.slot-list "boldos slot exit $?: $(head -c 200 "$T/slots.json.err")"; fi
  "$BOLDOS" slot run --timeout 2m -- true > "$T/slotrun.out" 2>&1
  _rc=$?
  case "$_rc" in
    0) rec PASS room.slot-run "boldos slot run -- true: exit 0" ;;
    75) rec FAIL room.slot-run "no slot in 2 minutes (exit 75)" ;;
    *) rec FAIL room.slot-run "exit $_rc: $(head -c 200 "$T/slotrun.out")" ;;
  esac
}

# --- 8. a fixture plugin -----------------------------------------------------------------------------------------
# plugin_verb <name> <args...>: run a boldos plugin command that may be asked. Returns its exit code; on exit 3 it
# shows the approval and runs the command again once after the person says it is done.
plugin_verb() {
  _name=$1; shift
  run_bo "$T/$_name.json" plugin "$@" --json
  _rc=$?
  if [ "$_rc" = 3 ]; then
    _run=$(jqf '.ask_user.run // empty' "$T/$_name.json")
    case "$_run" in
      "sudo boldos approval ok "*) ;;
      *) return 3 ;;  # not an approval: a person must act another way (the reason is in the envelope)
    esac
    wait_for_person "$_run" || return 3
    run_bo "$T/$_name.json" plugin "$@" --json
    _rc=$?
  fi
  return "$_rc"
}

check_plugin() {
  need_helper plugin || return
  _fx="$T/fixture"
  mkdir -p "$_fx/bin"
  cat > "$_fx/bold-plugin.json" <<EOF
{"bold_api": 1, "id": "$FIX_ID", "name": "Test-Mac check fixture", "version": "0.0.1",
 "summary": "A fixture from scripts/test-mac/check.sh; removed when the script ends", "license": "MIT",
 "command": "bin/run", "verify": "bin/verify", "tools": [], "touches": {}}
EOF
  cat > "$_fx/bin/run" <<'EOF'
#!/bin/sh
mkdir -p "$BOLD_PLUGIN_DATA" && echo ran > "$BOLD_PLUGIN_DATA/ran" && echo "fixture-ok $*"
EOF
  # A red line on purpose: `boldos verify` must show it as a warning, never red.
  cat > "$_fx/bin/verify" <<'EOF'
#!/bin/sh
echo '{"module":"x","check":"fixture","want":"green","got":"red on purpose","ok":false,"detail":"check.sh fixture"}'
EOF
  chmod 755 "$_fx/bin/run" "$_fx/bin/verify"
  run_bo "$T/plist0.json" plugin --json
  if "$JQ" -e --arg s "local:$FIX_ID" '.data.sources | index($s)' "$T/plist0.json" >/dev/null 2>&1; then
    rec INFO plugin.trust "local:$FIX_ID was trusted already (a left-over run?); it stays trusted"
  else
    plugin_verb trust trust "local:$FIX_ID"
    _rc=$?
    case "$_rc" in
      0) TRUSTED_BY_US=1; rec PASS plugin.trust "trusted local:$FIX_ID" ;;
      3) rec SKIP plugin "trusting local:$FIX_ID needs an approval, and it was not given (or no terminal)"; return ;;
      *) rec FAIL plugin.trust "exit $_rc: $(jqf '.error // empty' "$T/trust.json")"; return ;;
    esac
  fi
  plugin_verb link link "$_fx"
  _rc=$?
  case "$_rc" in
    0) PLUGIN_LINKED=1; rec PASS plugin.link "linked $FIX_ID 0.0.1" ;;
    3) rec SKIP plugin.link "the link needs an approval, and it was not given"; return ;;
    *) rec FAIL plugin.link "exit $_rc: $(jqf '.error // empty' "$T/link.json")"; return ;;
  esac
  _out=$("$BOLDOS" plugin "$FIX_ID" hello 2>&1)
  _rc=$?
  if [ "$_rc" = 0 ] && [ "$_out" = "fixture-ok hello" ]; then rec PASS plugin.run "boldos plugin $FIX_ID ran it as you"
  else rec FAIL plugin.run "exit $_rc, output '$(printf '%s' "$_out" | head -c 120)'"; fi
  run_bo "$T/pv.jsonl" verify plugins --json
  _rc=$?
  _l=$("$JQ" -c --arg m "plugin:$FIX_ID" 'select(.module == $m and .check == "fixture")' "$T/pv.jsonl" 2>/dev/null | head -1)
  if [ -z "$_l" ]; then
    rec FAIL plugin.verify-warn "boldos verify plugins has no plugin:$FIX_ID fixture line (exit $_rc)"
  elif [ "$(printf '%s' "$_l" | "$JQ" -r '.ok')" = true ] && printf '%s' "$_l" | "$JQ" -e '.got | startswith("warn:")' >/dev/null; then
    rec PASS plugin.verify-warn "the red fixture line is a warning in boldos verify (ok, got 'warn: ...'); exit $_rc"
  else
    rec FAIL plugin.verify-warn "the fixture line is not a warning: $_l"
  fi
  plugin_verb remove remove "$FIX_ID" --purge
  _rc=$?
  case "$_rc" in
    0) PLUGIN_LINKED=0; rec PASS plugin.remove "removed with --purge (its fixture data too)" ;;
    3) rec INFO plugin.remove "--purge needs an approval that was not given; the trap removes it without --purge and deletes its fixture data" ;;
    *) rec FAIL plugin.remove "exit $_rc: $(jqf '.error // empty' "$T/remove.json")" ;;
  esac
  if [ "$PLUGIN_LINKED" = 0 ] && [ -d "$HOME/Library/Application Support/BoldOS/plugin-data/$FIX_ID" ]; then
    rec FAIL plugin.purge "the fixture's plugin data is still there after --purge"
  fi
  if [ "$TRUSTED_BY_US" = 1 ]; then
    if run_bo "$T/untrust.json" plugin untrust "local:$FIX_ID" --json; then TRUSTED_BY_US=0; rec PASS plugin.untrust "untrusted local:$FIX_ID"
    else rec FAIL plugin.untrust "exit $?: $(jqf '.error // empty' "$T/untrust.json")"; fi
  fi
  if [ "$PLUGIN_LINKED" = 0 ]; then
    run_bo "$T/plist1.json" plugin --json
    if "$JQ" -e --arg i "$FIX_ID" '[.data.plugins[]? | select(.id == $i)] | length == 0' "$T/plist1.json" >/dev/null 2>&1; then
      rec PASS plugin.gone "boldos plugin no longer lists $FIX_ID"
    else
      rec FAIL plugin.gone "boldos plugin still lists $FIX_ID"
    fi
  fi
}

# --- 9. boldos verify ------------------------------------------------------------------------------------------------
check_verify() {
  need_helper verify || return
  run_bo "$T/verify.jsonl" verify --json
  _rc=$?
  if [ "$_rc" != 0 ] && [ "$_rc" != 2 ]; then rec FAIL verify "exit $_rc: $(head -c 200 "$T/verify.jsonl.err")"; return; fi
  # red is the rule of VerifyLine::failed: ok false and want not info (an info line is a fact, never red)
  _sum=$("$JQ" -rs '[.[] | select(has("check"))] as $l
    | "\($l | length) lines: \([$l[] | select(.ok == false and .want != "info")] | length) red, \([$l[] | select(.ok and .got == "waiting")] | length) waiting, \([$l[] | select(.ok and (.got | startswith("warn:")))] | length) warn, \([$l[] | select(.want == "info")] | length) info (\([$l[] | select((.detail // "") | startswith("not applied yet"))] | length) not applied yet)"' "$T/verify.jsonl" 2>/dev/null)
  _red=$("$JQ" -rs '[.[] | select(has("check") and .ok == false and .want != "info") | "\(.module)/\(.check)"] | .[:12] | join(" ")' "$T/verify.jsonl" 2>/dev/null)
  _wait=$("$JQ" -rs '[.[] | select(.ok? and .got? == "waiting") | "\(.module)/\(.check)"] | join(" ")' "$T/verify.jsonl" 2>/dev/null)
  if [ "$_rc" = 0 ] && [ -n "$_wait" ]; then rec FAIL verify "exit 0, but not started yet (run it again 11 minutes after the Mac's start): $_wait"
  elif [ "$_rc" = 0 ]; then rec PASS verify "exit 0; $_sum"
  else rec FAIL verify "exit 2; $_sum; red: $_red"; fi
  if ! fdesetup status 2>/dev/null | grep -q "FileVault is On"; then
    rec SKIP verify.filevault-lines "FileVault is not on (fdesetup status): the unlock lines are shown only when it is on"
    return
  fi
  _miss=""
  for mc in boot/filevault-owner filevault/unlock_reach filevault/unlock_auth; do
    "$JQ" -se --arg m "${mc%%/*}" --arg c "${mc#*/}" 'any(.[]; .module? == $m and .check? == $c)' \
      "$T/verify.jsonl" >/dev/null 2>&1 || _miss="$_miss $mc"
  done
  _own=$("$JQ" -rs '[.[] | select(.module? == "boot" and .check? == "filevault-owner") | .got] | first // empty' "$T/verify.jsonl" 2>/dev/null)
  if [ -z "$_miss" ]; then rec PASS verify.filevault-lines "FileVault on: boot/filevault-owner ($_own), filevault/unlock_reach, filevault/unlock_auth"
  else rec FAIL verify.filevault-lines "FileVault on, and boldos verify has no line:$_miss"; fi
}

# --- 10. macOS settings, read only ----------------------------------------------------------------------------------
# One INFO line each. Nothing here is changed and nothing is a failure: they are facts for the owner.
check_macos() {
  if pmset -g cap 2>/dev/null | grep -qw autorestartatconnect; then
    _v=$(pmset -g 2>/dev/null | awk '$1 == "autorestartatconnect" { print $2; exit }')
    rec INFO macos.autorestartatconnect "pmset -g cap lists it; its value now: ${_v:-not in pmset -g}"
  else
    rec INFO macos.autorestartatconnect "pmset -g cap does not list it (macOS 26.5 or later, Mac mini 2024 or later, Mac Studio 2025 or later)"
  fi
  _dt=$(defaults read com.apple.CrashReporter DialogType 2>/dev/null) || _dt="not set (the macOS default)"
  rec INFO macos.crash-dialog "com.apple.CrashReporter DialogType: $_dt"
  if _ex=$(sw_vers -productVersionExtra 2>/dev/null); then
    rec INFO macos.version-extra "macOS $(sw_vers -productVersion 2>/dev/null) productVersionExtra: ${_ex:-none (no Background Security Improvement applied)}"
  else
    rec INFO macos.version-extra "sw_vers has no -productVersionExtra on macOS $(sw_vers -productVersion 2>/dev/null)"
  fi
  _w=$(sysctl -n iogpu.wired_limit_mb 2>/dev/null) || _w=""
  rec INFO macos.gpu-wired-limit "iogpu.wired_limit_mb: ${_w:-no such key (not Apple silicon?)}$([ "$_w" = 0 ] && echo ' (0: the macOS default)')"
}

# --- 11. Time Machine: backed_up in boldos disk ------------------------------------------------------------------------
check_backup() {
  need_helper backup || return
  if ! tmutil destinationinfo 2>/dev/null | grep -q '^[[:space:]]*Name'; then
    rec SKIP backup.backed-up "Time Machine has no destination (tmutil destinationinfo, as you)"
    return
  fi
  if [ "$(jqf .ok "$T/disk.json")" != true ]; then
    run_bo "$T/disk.json" disk --json ||
      { rec FAIL backup.backed-up "boldos disk failed: $(head -c 200 "$T/disk.json.err")"; return; }
  fi
  _np=$("$JQ" '[.. | objects | select(has("place") and has("path"))] | length' "$T/disk.json" 2>/dev/null)
  _err=$(jqf '[.. | objects | .backed_up_error? | strings] | first // empty' "$T/disk.json")
  _yes=$("$JQ" '[.. | objects | select(.backed_up? == "yes")] | length' "$T/disk.json" 2>/dev/null)
  _no=$("$JQ" '[.. | objects | select(.backed_up? == "no")] | length' "$T/disk.json" 2>/dev/null)
  if [ -n "$_err" ]; then rec FAIL backup.backed-up "boldos disk says backed_up_error: $_err"
  elif [ "${_np:-0}" = 0 ]; then rec SKIP backup.backed-up "boldos disk lists no places"
  elif [ "$((${_yes:-0} + ${_no:-0}))" -gt 0 ]; then rec PASS backup.backed-up "$_np places: backed_up yes $_yes, no $_no"
  else rec FAIL backup.backed-up "Time Machine has a destination, and none of the $_np places has backed_up"; fi
}

check_namespace
check_security
check_downgrade
check_spotlight
check_sim
check_overload
check_room
check_plugin
check_verify
check_macos
check_backup

# --- summary -------------------------------------------------------------------------------------------------------
_c() { awk -F '\t' -v s="$1" '$1 == s' "$RESULTS" | wc -l | tr -d ' '; }
P=$(_c PASS); F=$(_c FAIL); S=$(_c SKIP); I=$(_c INFO)
if [ "$JSON" = 1 ]; then
  "$JQ" -R -s --argjson pass "$P" --argjson fail "$F" --argjson skip "$S" --argjson info "$I" \
    '{checks: [split("\n")[] | select(length > 0) | split("\t") | {status: .[0], check: .[1], reason: .[2]}],
      summary: {pass: $pass, fail: $fail, skip: $skip, info: $info, ok: ($fail == 0)}}' "$RESULTS"
else
  echo "summary: $P PASS, $F FAIL, $S SKIP, $I INFO"
fi
[ "$F" = 0 ]
