# shellcheck shell=sh disable=SC2034 # the scripts that source this use the names
# The groups, and how one setting is read, written and put back. Sourced after common.sh.

GROUPS_ALL="siri handoff airdrop reports"
# <group>|<whose>|<file>|<key>|<type>|<the value that means off, as `defaults read` prints it>
# int: at least that number. macOS drops AutoSubmit at a restart when AutoSubmitVersion is not there (tried on 27.3; macOS
# itself writes 18 on 26.2, 27.0 and 27.3).
# whose: user = the owner's Preferences, host = its ByHost folder, system = a file of root.
settings() {
  cat <<'T'
siri|user|com.apple.assistant.support|Assistant Enabled|bool|0
handoff|host|com.apple.coreservices.useractivityd|ActivityAdvertisingAllowed|bool|0
handoff|host|com.apple.coreservices.useractivityd|ActivityReceivingAllowed|bool|0
airdrop|user|com.apple.sharingd|DiscoverableMode|string|Off
reports|system|/Library/Application Support/CrashReporter/DiagnosticMessagesHistory|AutoSubmitVersion|int|18
reports|system|/Library/Application Support/CrashReporter/DiagnosticMessagesHistory|AutoSubmit|bool|0
reports|system|/Library/Application Support/CrashReporter/DiagnosticMessagesHistory|ThirdPartyDataSubmit|bool|0
T
}
# is_off <type> <now> <off>
is_off() {
  [ "$2" != "$3" ] || return 0
  [ "$1" = int ] || return 1
  case "$2" in ''|*[!0-9]*) return 1 ;; esac
  [ "$2" -ge "$3" ]
}
# What stops working, in plain words.
stops() {
  case "$1" in
    siri) echo "Siri, by its key and by its name (Dictation stays)" ;;
    handoff) echo "Handoff and the shared clipboard between this Mac and your other devices" ;;
    airdrop) echo "AirDrop to this Mac from other devices (sending from this Mac stays)" ;;
    reports) echo "crash and usage reports to Apple and to app makers (this Mac keeps its own copy)" ;;
  esac
}
# wanted <group>: off or on
wanted() { if [ "$(pref_get "services.$1")" = off ]; then echo off; else echo on; fi; }

prior="$(mod_state services)/prior"
# owner_load: ouid, the uid of the install's owner. Empty when there is none: then only `system` settings can be read.
# gone: 1 when the install names an owner and that account is proven gone from this Mac. A directory that does not answer
# proves nothing: then there is no owner now, and the owner's settings read `unknown`.
ouid=""; gone=0
owner_load() {
  ouid=$(sed -n 's/.*"owner_uid":\([0-9][0-9]*\).*/\1/p' "$BOLD_STATE/install.json" 2>/dev/null | head -1)
  [ "$ouid" != 0 ] || ouid=""
  [ -z "$ouid" ] || id -un "$ouid" >/dev/null 2>&1 || { ! no_account "$ouid" || gone=1; ouid=""; }
  [ -n "$ouid" ]
}
# no_account <uid>: true only when the directory gave its list, with root in it, and the uid is not there (as id_list in
# scripts/release/pkg/lib.sh). The owner of an install is always an account of this Mac itself (owner_ok there).
no_account() {
  _l=$(dscl . -list /Users UniqueID 2>/dev/null) || return 1
  printf '%s\n' "$_l" | awk -v u="$1" '$NF == "0" {r = 1} $NF == u {f = 1} END {exit !(r && !f)}'
}
# dflt <whose> <verb> <file> <words>: `defaults` on that file. The owner's settings go by name and as the owner: root would
# read its own, and `defaults` drops a write to a path in another user's Preferences without an error (2026-12-27).
dflt() {
  _w=$1; _verb=$2; _f=$3; shift 3
  case "$_w" in
    system) defaults "$_verb" "$(rootfs)$_f" "$@" ;;
    host) as_owner defaults -currentHost "$_verb" "$_f" "$@" ;;
    *) as_owner defaults "$_verb" "$_f" "$@" ;;
  esac
}
as_owner() { if [ "$(id -u)" = 0 ]; then launchctl asuser "$ouid" sudo -u "#$ouid" "$@"; else "$@"; fi; }
# value <whose> <file> <key> <type>: what it reads; absent only when `defaults` itself says that the key is not there; else
# unknown (no owner, `defaults` did not run, a file of root that is damaged, or a value that does not fit the type). An unknown value is never saved and never
# written over. A bool is 0 or 1, also when it was stored as text. Only stdout is the value: a warning on stderr is not.
value() {
  # Another user without root would read their own settings.
  if [ "$1" != system ]; then case "$ouid:$(id -u)" in :*) echo unknown; return ;; *:0|"$ouid:$ouid") ;; *) echo unknown; return ;; esac; fi
  # `defaults` calls a damaged file "does not exist", and a write to it then replaces all of it (26.2 and 27.3).
  if [ "$1" = system ] && [ -e "$(rootfs)$2.plist" ] && ! plutil -lint -s "$(rootfs)$2.plist" >/dev/null 2>&1; then echo unknown; return; fi
  if _o=$(dflt "$1" read "$2" "$3" 2>/dev/null); then
    case "$4:$_o" in
      bool:1|bool:true|bool:TRUE|bool:YES|bool:yes) echo 1 ;;
      bool:0|bool:false|bool:FALSE|bool:NO|bool:no) echo 0 ;;
      bool:*|int:|int:*[!0-9]*) echo unknown ;;
      *"
"*) echo unknown ;;
      *) printf '%s\n' "$_o" ;;
    esac
    return
  fi
  if dflt "$1" read "$2" "$3" 2>&1 >/dev/null | grep -qE "^Error: (Could not find key '.*' in domain|Domain '.*' not found)|^The domain/default pair of .* does not exist"
  then echo absent; else echo unknown; fi
}
# put <whose> <file> <key> <type> <value|absent>
put() {
  # `defaults` can leave a file of root that others cannot read any more: the owner and the mode stay as they were.
  # A new one is made as macOS makes it: everybody may read it.
  _p=""; [ "$1" != system ] || { _p="$(rootfs)$2.plist"; _m=$(stat -f '%u:%g %Lp' "$_p" 2>/dev/null) || _m="0:0 644"; }
  if [ "$5" = absent ]; then
    dflt "$1" delete "$2" "$3" 2>/dev/null
    # A file of root with nothing left in it is the same as no file. `defaults read` cannot say it: macOS 26 calls such a file
    # "does not exist", 27 prints {}.
    if [ -n "$_p" ] && _x=$(plutil -convert xml1 -o - "$_p" 2>/dev/null); then
      case "$_x" in *'<key>'*) ;; *'<dict/>'*) rm -f "$_p" ;; esac
    fi
  else
    _v=$5; [ "$4" != bool ] || { [ "$_v" = 0 ] && _v=false || _v=true; }
    dflt "$1" write "$2" "$3" "-$4" "$_v"
  fi
  [ -z "$_p" ] || [ ! -e "$_p" ] || { chown -h "${_m% *}" "$_p" 2>/dev/null; chmod -h "${_m#* }" "$_p"; }
}
# change <whose> <file> <key> <type> <now> <new>: write, read back, and note it for undo_run. False when it did not take.
did=""; reread=""
change() {
  did="$1|$2|$3|$4|$5
$did"
  put "$1" "$2" "$3" "$4" "$6"
  _g=$(value "$1" "$2" "$3" "$4")
  [ "$_g" = "$6" ] || { log "services: $3 reads $_g, wanted $6"; return 1; }
  case "$2" in
    com.apple.assistant.support) reread="$reread assistantd" ;;
    com.apple.coreservices.useractivityd) reread="$reread useractivityd" ;;
    com.apple.sharingd) reread="$reread sharingd" ;;
  esac
}
# take_effect: Apple's programs read their setting only when they start: with AirDrop set to Off, the running sharingd still
# started its receiver (M6, 27.3, SIP on, 2026-12-27). So each one that has a changed setting is ended once, and launchd starts
# it again. No such program (the owner is logged out) is fine: the next login reads the setting.
take_effect() {
  for _p in $(printf '%s' "$reread" | tr ' ' '\n' | sort -u); do pkill -x -U "$ouid" "$_p" 2>/dev/null || true; done
}
# start_run, undo_run: a run that fails leaves every setting and the saved values as they were before it (helperd does not
# undo a failed repair by itself: docs/parts/modules.md, "Rollback").
start_run() { had=0; if [ -e "$prior" ]; then had=1; cp -p "$prior" "$prior.run" || die "cannot copy $prior"; fi; }
undo_run() {
  log "services: not everything changed, so this run is undone"
  while IFS='|' read -r who file key type was; do
    [ -n "$who" ] || continue
    put "$who" "$file" "$key" "$type" "$was"
    [ "$(value "$who" "$file" "$key" "$type")" = "$was" ] || log "services: $key could not be put back to $was"
  done <<T
$did
T
  if [ "$had" = 1 ]; then mv -f "$prior.run" "$prior"; else rm -f "$prior"; rmdir "$(dirname "$prior")" 2>/dev/null; fi
}
# saved <group> <key>: the value from before BoldOS. False when none is saved.
saved() { [ -r "$prior" ] && _l=$(grep "^$1|$2|" "$prior" | head -1) && [ -n "$_l" ] && printf '%s' "${_l#"$1|$2|"}"; }
# forget <group> <key>: false, and nothing is lost, when the rest cannot be written (a full disk).
forget() {
  _t="$prior.new.$$"
  grep -v "^$1|$2|" "$prior" > "$_t"; _g=$?   # 1: no line is left
  if [ "$_g" -le 1 ] && [ "$(grep -c "" "$_t")" = "$(grep -vc "^$1|$2|" "$prior")" ] && mv -f "$_t" "$prior"; then return 0; fi
  rm -f "$_t"; log "services: cannot write $prior; the earlier values stay in it"; return 1
}

# give_back <group>: each setting that BoldOS turned off, back to its earlier value. A value that is not BoldOS's any more
# was changed by the owner: it stays. Returns 75 when only a value that cannot be read now stopped it.
give_back() {
  _rc=0
  while IFS='|' read -r g who file key type off; do
    [ "$g" = "$1" ] || continue
    was=$(saved "$g" "$key") || continue
    if [ "$who" != system ] && [ "$gone" = 1 ]; then
      log "services: $g: the owner's account is gone from this Mac, and $key with it"
      [ "$DRY_RUN" = 1 ] || forget "$g" "$key" || _rc=1
      continue
    fi
    now=$(value "$who" "$file" "$key" "$type")
    [ "$now" != unknown ] || { log "services: $g: $key cannot be read now; it is left, and its earlier value stays saved"; [ "$_rc" != 0 ] || _rc=75; continue; }
    if [ "$DRY_RUN" = 1 ]; then log "services: would put back $g: $key ($now to $was)"; continue; fi
    if [ "$now" = "$off" ]; then
      change "$who" "$file" "$key" "$type" "$now" "$was" || { _rc=1; continue; }
    else log "services: $g: you changed $key yourself; it stays $now"; fi
    forget "$g" "$key" || _rc=1
  done <<T
$(settings)
T
  return $_rc
}
