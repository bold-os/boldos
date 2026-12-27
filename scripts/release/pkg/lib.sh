#!/bin/sh
# Shared by preinstall, postinstall and uninstall (docs/history/architecture-v0.1.md sections 3 and 12).
# Sourced, never run. POSIX sh: the installer runs scripts with /bin/sh.
#
# FAKE ROOT. BOLD_TEST_DESTROOT=<dir> prefixes every path the scripts touch, so a test can run them as a
# normal user. In that mode chown is skipped (the intended owner is written to $DESTROOT/.meta.log) and
# the external tools (dscl, launchctl, pkgutil, sysctl, sw_vers, df, ps) are whatever comes first on PATH,
# so a test puts fakes there. Without BOLD_TEST_DESTROOT the scripts need uid 0 and BOLD_REAL_INSTALL=1,
# which only the Installer context sets (preinstall and postinstall) or the root caller of an uninstall.
# An accidental run on a real machine fails closed.

# The names and fixed paths (NAMESPACE, OLD_NAMESPACE, LABELS, RLIB, RAS, ...) come from names.sh, beside this file.
# Every caller sets `here` to this directory before it sources lib.sh.
# shellcheck source=names.sh
. "${here:?lib.sh needs here}/names.sh"
PKG_ID="$NAMESPACE.pkg"         # the "by" in receipts
# Every pkg identifier BoldOS ever used: com.boldos.pkg (first release), then com.boldos.release.<version>, then
# co.boldos.release.<version> since the namespace change; one per version so that installing a newer pkg never counts
# as an upgrade that deletes the running release.
PKG_ID_RE="^(co|com)\\.boldos\\.(pkg|release\\..+)\$"
OLD_PKG_ID_RE="^com\\.boldos\\.(pkg|release\\..+)\$"
MIN_FREE_KB=$((MIN_FREE_GIB * 1048576))   # names.sh: the Welcome pane states the same number
NOGROUP=4294967294              # primary group of the role users: owns nothing, so no group rights

DR="${BOLD_TEST_DESTROOT:-}"
DR="${DR%/}"
LIB="$DR$RLIB"
AS="$DR$RAS"
VARB="$DR$RDATA"
VARW="$DR$RWEB"
VARR="$DR$RROOT"
VARA="$DR$RAPPS"
LD="$DR/Library/LaunchDaemons"
USRLINK="$DR$RCLI"
APPDIR="$DR$RAPP"
APP_ID="$NAMESPACE.BoldOS"           # its CFBundleIdentifier (scripts/release/app/Info.plist.in)
OLD_APP_ID="$OLD_NAMESPACE.BoldOS"   # the app's identifier before the namespace change: still ours

# rev_labels: LABELS last started first (the order to stop them in).
rev_labels() {
  _rl=""
  for _l in $LABELS; do _rl="$_l $_rl"; done
  printf '%s\n' "$_rl"
}

if [ -z "$DR" ]; then
  PATH=/usr/bin:/bin:/usr/sbin:/sbin
  export PATH
fi

# is_our_app <dir>: a real directory whose bundle identifier is BoldOS.app's, new or old (never a symlink).
is_our_app() {
  [ -d "$1" ] && [ ! -L "$1" ] || return 1
  _id=$(plutil -extract CFBundleIdentifier raw "$1/Contents/Info.plist" 2>/dev/null)
  [ "$_id" = "$APP_ID" ] || [ "$_id" = "$OLD_APP_ID" ]
}

die() { echo "boldos-pkg: $2" >&2; exit "$1"; }

# guard_write: refuse to change a real machine unless the Installer (or helperd's root caller) set the flag.
guard_write() {
  if [ -n "$DR" ]; then
    [ -d "$DR" ] || die 64 "BOLD_TEST_DESTROOT '$DR' is not a directory"
    return 0
  fi
  [ "$(id -u)" = 0 ] || die 77 "not root and no BOLD_TEST_DESTROOT: refusing to touch the real system"
  [ "${BOLD_REAL_INSTALL:-}" = 1 ] || die 77 "BOLD_REAL_INSTALL is not set: refusing to touch the real system"
}

jesc() { printf '%s' "$1" | tr -d '\n\r' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'; }

now_ms() {
  perl -MTime::HiRes=time -e 'printf "%d", time()*1000' 2>/dev/null || echo "$(date +%s)000"
}
ts_of_ms() {
  s=$(($1 / 1000)); ms=$(($1 % 1000))
  printf '%s.%03dZ' "$(date -u -r "$s" +%Y-%m-%dT%H:%M:%S)" "$ms"
}
boot_uuid() { sysctl -n kern.bootsessionuuid 2>/dev/null || echo "00000000-0000-0000-0000-000000000000"; }
# boot_sec: epoch seconds of the last boot. The same line is in modules/lib/common.sh (a test compares them). Before
# 2026-12-16 this sed's `.*sec = ` matched the last `usec = `, so install.jsonl's mono was the clock, not the uptime.
boot_sec() { sysctl -n kern.boottime 2>/dev/null | sed -n 's/^{ sec = \([0-9]*\),.*/\1/p'; }

# ev <sev> <msg> [data-json]: one line of install.jsonl in the event envelope (docs/parts/logging.md 3.1), src "install".
# The id is one registered id, "install.step"; the step name and its state go in data. mono is derived from
# kern.boottime, so the line says mono_est:true.
# Its variables are _ev-prefixed: sh has no locals, and a caller's `f` (uninstall: `act ...; drop_receipt "$f"`)
# used to be overwritten with install.jsonl's path, so the receipt stayed and install.jsonl was deleted.
ev() {
  mkdir -p "$AS"
  _evf="$AS/install.jsonl"
  _evn=0
  [ -f "$_evf" ] && _evn=$(wc -l < "$_evf")
  _evseq=$((_evn + 1))
  _evms=$(now_ms)
  _evbs=$(boot_sec); _evbs=${_evbs:-0}
  _evmono=$((_evms - _evbs * 1000)); [ "$_evmono" -ge 0 ] || _evmono=0
  _evdata=${3:-"{}"}
  printf '{"v":1,"ts":"%s","mono":%s,"mono_est":true,"boot":"%s","src":"install","seq":%s,"pid":%s,"id":"install.step","sev":"%s","msg":"%s","data":%s}\n' \
    "$(ts_of_ms "$_evms")" "$_evmono" "$(boot_uuid)" "$_evseq" "$$" "$1" "$(jesc "$2")" "$_evdata" >> "$_evf"
}

# step <name> <function> [args]: run one step in a subshell with -e, log it, stop on failure.
step() {
  _name=$1; shift
  ( set -e; "$@" )
  _rc=$?
  if [ "$_rc" -eq 0 ]; then
    ev info "$_name: ok" "{\"step\":\"$(jesc "$_name")\",\"state\":\"ok\"}"
  else
    ev error "$_name: failed ($_rc)" "{\"step\":\"$(jesc "$_name")\",\"state\":\"failed\",\"code\":$_rc}"
    echo "boldos-pkg: step '$_name' failed ($_rc)" >&2
    exit 1
  fi
}

slug() { printf '%s' "$1" | sed -e 's#^/##' -e 's#[^A-Za-z0-9._@-]#_#g'; }

# write_file <dest> <mode>: stdin to dest through a temp file and mv.
# Each step must work, or the old file stays and the call fails: a failed write must never replace a good file with a
# short one (review round 7, 2026-12-14).
write_file() {
  _tmp="$1.tmp.$$"
  if cat > "$_tmp" && chmod "$2" "$_tmp" && mv -f "$_tmp" "$1"; then return 0; fi
  rm -f "$_tmp"; return 1
}

# setmeta <path> <owner> <group> <mode>
# A role user owns some of these paths' parents, so it can put a symlink where a dir is expected: root would then
# chmod and chown the link's target (for example /private/etc). Refuse a symlink; -h never follows one (review round 4,
# 2026-12-14).
setmeta() {
  [ -L "$1" ] && { echo "boldos-pkg: refusing to change a symlink: ${1#"$DR"}" >&2; return 1; }
  chmod -h "$4" "$1"
  if [ -n "$DR" ]; then
    printf '%s %s:%s %s\n' "$4" "$2" "$3" "${1#"$DR"}" >> "$DR/.meta.log"
  else
    chown -h "$2:$3" "$1"
  fi
}

# tree_paths <dir>: every path under <dir> that root may chown or chmod. find -P follows no symlink, and a
# non-directory with a second hard link is left out: a role user can hard-link a root file (say /etc/sudoers) into
# a tree it writes, and a recursive chown would hand that file to it (review round 4, 2026-12-14). Each one left
# out is named on stderr. tree_paths <dir> <command...> runs the command on them with find -exec, never through a
# read loop: a role user can put a newline in a file name, and a loop would act on the made-up path after it.
tree_paths() {
  _t=$1; shift
  find "$_t" ! -type d -links +1 -exec sh -c 'for p; do echo "boldos-pkg: leaving a hard-linked file as it is: $p" >&2; done' _ {} +
  find "$_t" \( -type d -o -links 1 \) -exec "$@" {} +
}

# receipt <kind> <id> <extra-json-fields-without-braces>: written BEFORE the thing it describes, one JSON line.
# Uninstall works from these files only (docs/history/architecture-v0.1.md section 12).
receipt() {
  mkdir -p "$AS/receipts"
  _f="$AS/receipts/$1-$(slug "$2").json"
  [ -f "$_f" ] && return 0
  ms=$(now_ms)
  printf '{"v":1,"kind":"%s","id":"%s","ts":"%s","by":"%s"%s}\n' \
    "$1" "$(jesc "$2")" "$(ts_of_ms "$ms")" "$PKG_ID" "${3:+,$3}" | write_file "$_f" 0644
}

# rget <file> <key>: the string value of a key in a one-line receipt.
rget() { sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p" "$1" | head -n 1; }
# rnum <file> <key>: an unsigned integer field ("seq":12), or 0 when it is absent
rnum() { _n=$(sed -n "s/.*\"$2\":\([0-9][0-9]*\).*/\1/p" "$1" | head -n 1); echo "${_n:-0}"; }
# rpaths <file>: every quoted absolute path in the file, one per line.
rpaths() { grep -o '"/[^"]*"' "$1" | tr -d '"'; }

# safe_path <real path>: one of BoldOS's own paths. Uninstall deletes only these, and mkd adopts only these.
safe_path() {
  case "$1" in
    "$RAS"|"$RAS"/*|"$RLIB"|"$RLIB"/*|"$RDATA"|"$RDATA"/*|"$RRUN"|"$RWEB"|"$RWEB"/*|"$RROOT"|"$RROOT"/*|"$RAPPS"|"$RAPPS"/*) return 0 ;;
    /Library/LaunchDaemons/"$NAMESPACE".*.plist|"$RCLI"|"$RAPP") return 0 ;;
    /Library/LaunchDaemons/"$OLD_NAMESPACE".*.plist) return 0 ;;   # a Mac installed before the namespace change
    # an app's session agent: exactly /Library/LaunchAgents/<namespace>.app.<id>.plist (either), no further slash
    /Library/LaunchAgents/"$NAMESPACE".app.*.plist|/Library/LaunchAgents/"$OLD_NAMESPACE".app.*.plist)
      case "${1#/Library/LaunchAgents/}" in */*) return 1 ;; esac; return 0 ;;
  esac
  return 1
}

# adopt_tree <path> <owner> <group>: the whole tree under a kept dir goes back to its receipt's owner and group.
# A plain uninstall gives kept trees to root:wheel (uninstall, reown_tree), and a later install's mkd set only the
# top dir back: on the test Mac (2026-12-13, 0.1.43) 1,625 paths under /var/boldos stayed root's and supd exited 78.
# Only a BoldOS path, never a symlink at the top, and chown -P -h never follows a link inside. Modes stay as they
# are: the files' own modes are not the dir's, and reown_tree only took group write and other access away.
adopt_tree() {
  _real=${1#"$DR"}
  safe_path "$_real" || { echo "boldos-pkg: refusing to adopt a path outside BoldOS: $_real" >&2; return 1; }
  [ -L "$1" ] && { echo "boldos-pkg: refusing to adopt a symlink: $_real" >&2; return 1; }
  if [ -n "$DR" ]; then
    # one line per path chown -R -P would change: find does not follow a link either
    tree_paths "$1" env DR="$DR" sh -c 'for p; do printf "adopt %s %s\n" "$0" "${p#"$DR"}"; done' "$2:$3" >> "$DR/.meta.log"
    find "$1" ! -type d -links +1 -exec env DR="$DR" sh -c "$ORPHAN_SH" _ log "$2:$3" {} + >> "$DR/.meta.log"
  else
    tree_paths "$1" chown -h "$2:$3"
    find "$1" ! -type d -links +1 -exec sh -c "$ORPHAN_SH" _ chown "$2:$3" {} +
  fi
}

# ORPHAN_SH: adopt the hard-linked files whose owner uid has no account any more. They are a role user's own (uv,
# pnpm and git hard-link inside a data tree): an uninstall leaves them with the deleted account's uid, and a
# reinstall gives them to the new account. A file of root or of a live account is never adopted (review round 5,
# 2026-12-14). No role process runs between the old account's deletion and the new one's daemons, so none can swap
# a path in between. Arguments: chown|log <owner:group> <path...>.
# "No account" is read positively from one list of every account's uid: an empty or failed list adopts nothing, so
# a directory-services failure never makes a live account's file look orphaned (id -un exits 1 for both; round 6).
ORPHAN_SH='m=$1; o=$2; shift 2
live=$(dscl . -list /Users UniqueID 2>/dev/null | awk "{print \$NF}")
[ -n "$live" ] || exit 0
for p; do
  u=$(stat -f %u "$p") || continue
  [ "$u" != 0 ] || continue
  printf "%s\n" "$live" | grep -qx "$u" && continue
  if [ "$m" = chown ]; then chown -h "$o" "$p"; else printf "adopt %s %s\n" "$o" "${p#"$DR"}"; fi
done'

# mkd <path> <owner> <group> <mode> [keep-class]: receipt first, then the directory. A kept dir that already
# exists (data an earlier uninstall left) is adopted whole: adopt_tree.
mkd() {
  _real=${1#"$DR"}
  _had=0; [ -d "$1" ] && _had=1
  receipt dir "$_real" "\"path\":\"$(jesc "$_real")\"${5:+,\"keep\":\"$5\"}"
  [ -L "$1" ] && { echo "boldos-pkg: refusing a symlink where a directory goes: $_real" >&2; return 1; }
  mkdir -p "$1"
  setmeta "$1" "$2" "$3" "$4" || return 1
  if [ "$_had" = 1 ] && [ -n "${5:-}" ]; then adopt_tree "$1" "$2" "$3"; fi
}

# ---- directory service (dscl) ----
uid_of() { dscl . -read "/Users/$1" UniqueID 2>/dev/null | awk '{print $2}'; }
home_of() { dscl . -read "/Users/$1" NFSHomeDirectory 2>/dev/null | awk '{print $2}'; }
gid_of() { dscl . -read "/Groups/$1" PrimaryGroupID 2>/dev/null | awk '{print $2}'; }
user_exists() { [ -n "$(uid_of "$1")" ]; }
group_exists() { [ -n "$(gid_of "$1")" ]; }

guid_of() { dscl . -read "/$1/$2" GeneratedUID 2>/dev/null | awk '$1 == "GeneratedUID:" {print $2}'; }
# guid_ok <text>: a GeneratedUID (8-4-4-4-12 hex digits)
guid_ok() { printf '%s\n' "$1" | grep -Eqx '[0-9A-Fa-f]{8}(-[0-9A-Fa-f]{4}){3}-[0-9A-Fa-f]{12}'; }

# rec_state <Users|Groups> <name>: present (the record exists, with or without an id), absent (dscl says there is no
# such record: eDSRecordNotFound), or error (dscl failed another way). A failed read is never "absent": uninstall
# drops an account's receipt only when the account is proven gone.
rec_state() {
  if _rs=$(dscl . -read "/$1/$2" RecordName 2>&1 >/dev/null); then echo present; return 0; fi
  case "$_rs" in *eDSRecordNotFound*|*-14136*) echo absent ;; *) echo error ;; esac
}

# id_list <Users|Groups> <UniqueID|PrimaryGroupID>: every "name id" line, or exit 1 when dscl failed or answered
# without root (a real directory always has root and wheel: a failed or short answer is not "no ids are used").
id_list() {
  _out=$(dscl . -list "/$1" "$2" 2>/dev/null) || return 1
  printf '%s\n' "$_out" | awk '$NF == "0"' | grep -q . || return 1
  printf '%s\n' "$_out"
}

# holders <Users|Groups> <UniqueID|PrimaryGroupID> <id>: how many accounts hold the id (exit 1: dscl failed)
holders() {
  _l=$(id_list "$1" "$2") || return 1
  printf '%s\n' "$_l" | awk -v i="$3" '$NF == i' | grep -c . || true
}

# free_id <Users|Groups> <UniqueID|PrimaryGroupID>: the lowest unused id in ID_MIN-ID_MAX (names.sh). Never 200-400:
# Apple adds system accounts there in a macOS update (macOS 15 took 301-304, where another installer's users were).
# A failed listing is a failure, never an empty directory.
free_id() {
  _used=$(id_list "$1" "$2" | awk '{print $NF}') || return 1
  [ -n "$_used" ] || return 1
  _i=$ID_MIN
  while [ "$_i" -le "$ID_MAX" ]; do
    printf '%s\n' "$_used" | grep -qx "$_i" || { echo "$_i"; return 0; }
    _i=$((_i + 1))
  done
  return 1
}

console_user() { stat -f %Su /dev/console 2>/dev/null || true; }

# owner_ok <name>: a real person: exists, uid >= 500, not a role account.
owner_ok() {
  case "$1" in ""|root|_*) return 1 ;; esac
  _u=$(uid_of "$1")
  [ -n "$_u" ] && [ "$_u" -ge 500 ]
}

# find_owner: on an existing install, the owner it recorded (root-owned install.json); else the first non-root
# ancestor of this process, then SUDO_USER, USER, the console user. The recorded owner comes first because helperd
# (root) runs the Installer for an update: on a headless box after a reboot nobody is above it and nobody is at the
# console, and every update failed in preinstall (the test Mac, 2026-12-12, 0.1.16 -> 0.1.17).
#
# A first install over ssh on a headless Mac has none of these: installd runs the scripts (every ancestor is root),
# sudo's SUDO_USER does not reach them, and nobody is at the console (the test Mac, 2026-12-13, 0.1.43). For that case an
# administrator names the owner in install-owner (OWNER_FILE), read after install.json and before the ancestor walk.
OWNER_FILE="$AS/install-owner"
find_owner() {
  if [ -f "$AS/install.json" ]; then
    _name=$(rget "$AS/install.json" installer_user)
    if owner_ok "$_name"; then echo "$_name"; return 0; fi
  fi
  if owner_file_ok "$OWNER_FILE"; then
    _name=$(head -n 1 "$OWNER_FILE" | tr -d ' \t\r')
    if owner_ok "$_name"; then echo "$_name"; return 0; fi
  fi
  _pid=$$; _n=0
  while [ "$_n" -lt 16 ] && [ "$_pid" -gt 1 ]; do
    _line=$(ps -o ppid=,uid= -p "$_pid" 2>/dev/null) || break
    # shellcheck disable=SC2086
    set -- $_line
    [ $# -ge 2 ] || break
    _ppid=$1; _puid=$2
    if [ "$_puid" != 0 ]; then
      _name=$(id -un "$_puid" 2>/dev/null || true)
      if owner_ok "$_name"; then echo "$_name"; return 0; fi
    fi
    _pid=$_ppid; _n=$((_n + 1))
  done
  for _name in "${SUDO_USER:-}" "${USER:-}" "$(console_user)"; do
    if owner_ok "$_name"; then echo "$_name"; return 0; fi
  done
  return 1
}

# owner_file_ok <file>: a regular file (not a symlink), owned by root (with a fake root: by this user, since chown
# is skipped there), with no group or other write.
owner_file_ok() {
  [ -f "$1" ] && [ ! -L "$1" ] || return 1
  _st=$(stat -f '%u %Lp' "$1" 2>/dev/null) || return 1
  # shellcheck disable=SC2086
  set -- $_st
  _want=0; [ -n "$DR" ] && _want=$(id -u)
  [ "$1" = "$_want" ] || return 1
  case "$2" in ''|*[!0-7]*) return 1 ;; esac
  [ $((0$2 & 022)) -eq 0 ]
}

installed_version() { [ -f "$AS/install.json" ] && rget "$AS/install.json" version; }
is_complete_install() { [ -f "$AS/install.json" ] && [ -f "$AS/status.json" ]; }

# old_namespace_installed: this Mac runs BoldOS under the namespace before 2026-12-16. install.json says so until
# migrate_namespace (postinstall) ends, and a daemon plist of the old namespace counts too, so a run that stopped
# half way is seen again by the next pkg.
old_namespace_installed() {
  [ -f "$AS/install.json" ] && [ "$(rget "$AS/install.json" namespace)" = "$OLD_NAMESPACE" ] && return 0
  for _n in $LABELS; do [ -f "$LD/$OLD_NAMESPACE.$_n.plist" ] && return 0; done
  return 1
}

# gui_uids: every user with a login session (a loginwindow of their own: fast user switching keeps others logged in),
# not only the console user (review round 3, 2026-12-14); root's loginwindow at the login screen is not a session.
gui_uids() {
  if [ -n "$DR" ]; then printf '%s\n' ${BOLD_TEST_GUI_UIDS:-}; else
    { stat -f %u /dev/console 2>/dev/null; ps -axo uid=,comm= 2>/dev/null | awk '$2 ~ /\/loginwindow$/ {print $1}'; } |
      awk '$1 ~ /^[0-9]+$/ && $1 != 0' | sort -u
  fi
}

# Stop every process of a role user by uid (never by name): SIGTERM, up to $stop_wait s, then SIGKILL. After a boot-out
# of the supervisor its s6-supervise, s6-log and the rows have pid 1 as parent and keep running (the test Mac,
# macOS 27, 0.1.42). With a fake root nothing is signalled: the signal goes to $DR/.meta.log, and pgrep is whatever is first on
# PATH. Callers set stop_wait.
uid_pids() { { pgrep -u "$1"; pgrep -U "$1"; } 2>/dev/null | sort -u; }  # effective or real uid
signal_uid() {  # <TERM|KILL> <uid> <name>
  if [ -n "$DR" ]; then printf 'signal %s uid %s %s\n' "$1" "$2" "$3" >> "$DR/.meta.log"; return 0; fi
  pkill "-$1" -u "$2" 2>/dev/null; pkill "-$1" -U "$2" 2>/dev/null
  return 0
}
stop_uid() {  # <name> <uid>: 0 when none is left
  signal_uid TERM "$2" "$1"
  _i=0
  while [ "$_i" -lt "${stop_wait:-10}" ] && [ -n "$(uid_pids "$2")" ]; do sleep 1; _i=$((_i + 1)); done
  [ -z "$(uid_pids "$2")" ] && return 0
  signal_uid KILL "$2" "$1"
  _i=0
  while [ "$_i" -lt 5 ] && [ -n "$(uid_pids "$2")" ]; do sleep 1; _i=$((_i + 1)); done
  [ -z "$(uid_pids "$2")" ]
}
# is_boldos_id <n>: an id in one of BoldOS's two blocks: ID_MIN-ID_MAX, or OLD_ID_MIN-OLD_ID_MAX, where an install
# made before the move kept its accounts. Never root (0), never a person's first ids (501 and up, below ID_MIN).
is_boldos_id() {
  case "$1" in ''|*[!0-9]*) return 1 ;; esac
  { [ "$1" -ge "$ID_MIN" ] && [ "$1" -le "$ID_MAX" ]; } || { [ "$1" -ge "$OLD_ID_MIN" ] && [ "$1" -le "$OLD_ID_MAX" ]; }
}

# role_uid <name>: the uid of a BoldOS role account (its receipt, in one of BoldOS's id blocks), or nothing. Never
# root, never a person.
role_uid() {
  [ -f "$AS/receipts/user-$1.json" ] || return 0
  _u=$(uid_of "$1")
  is_boldos_id "$_u" && echo "$_u"
  return 0
}

# pool_users: the app user pool's accounts that have a receipt (helperd writes receipts/user-_boldapp<n>.json before
# it makes one), one name per line.
pool_users() {
  for _pf in "$AS/receipts/user-$POOL_PREFIX"*.json; do
    [ -f "$_pf" ] || continue
    _pn=$(rget "$_pf" id)
    case "$_pn" in "$POOL_PREFIX"[0-9]*) printf '%s\n' "$_pn" ;; esac
  done
}

# record_id <receipt file> <key> <id> <guid> <created|found>: add the id an account was given to its receipt
# ("uid":903), how it was known ("id_baseline": created, the id this install made it with; found, the id an upgrade
# found and recorded, which cannot show a change made before), and its GeneratedUID ("guid"), so verify can tell when
# a macOS update changed or took it, or made the account again. A receipt that already holds a key keeps it: the id is
# the one at the account's creation (or at the first install that recorded it).
#
# A receipt with an id but no id_baseline (recorded before the baselines) gets "found": how that id was known is not
# known. A receipt without a guid gets the live one, and an empty or malformed GeneratedUID fails the call: an account
# without one cannot be told from one made again. Callers check the account's identity first (account_uid, group_ok).
record_id() {
  [ -f "$1" ] || return 1
  case "$3" in ''|*[!0-9]*) return 1 ;; esac
  if ! grep -q "\"$2\":" "$1"; then
    sed "s/}\$/,\"$2\":$3,\"id_baseline\":\"$5\"}/" "$1" | write_file "$1" 0644 || return 1
  elif ! grep -q '"id_baseline":' "$1"; then
    sed 's/}$/,"id_baseline":"found"}/' "$1" | write_file "$1" 0644 || return 1
  fi
  grep -q '"guid":' "$1" && return 0
  guid_ok "$4" || return 1
  sed "s/}\$/,\"guid\":\"$4\"}/" "$1" | write_file "$1" 0644
}

# forget_id <receipt file>: drop the id, baseline and GeneratedUID a receipt recorded. For an account about to be made:
# the receipt can be of an earlier one that a person deleted by hand (docs/parts/pkg.md, "When an id collides"), and
# receipt() keeps an existing file, so without this the new account would never match its own receipt.
forget_id() {
  [ -f "$1" ] || return 0
  grep -Eq '"(uid|gid|id_baseline|guid)":' "$1" || return 0
  sed -E 's/,"(uid|gid)":"?[0-9]*"?//g; s/,"(id_baseline|guid)":"[^"]*"//g' "$1" | write_file "$1" 0644
}

# receipt_id <receipt> <kind> <name> <key>: exit 1 unless the receipt is the <kind> receipt of <name>; prints its
# <key> (uid or gid) when it recorded one, and exits 1 when the key is there but is not a plain number (a corrupt
# receipt is not a legacy one without an id).
receipt_id() {
  [ -f "$1" ] || return 1
  [ "$(rget "$1" kind)" = "$2" ] && [ "$(rget "$1" id)" = "$3" ] || return 1
  grep -q "\"$4\":" "$1" || return 0
  _ri=$(sed -n "s/.*\"$4\":\([0-9][0-9]*\)[,}].*/\1/p" "$1" | head -n 1)
  [ -n "$_ri" ] || return 1
  echo "$_ri"
}

# same_guid <Users|Groups> <name> <receipt>: the receipt recorded no GeneratedUID, or the live one is the same
same_guid() {
  _ag=$(rget "$3" guid)
  [ -n "$_ag" ] || ! grep -q '"guid":' "$3" || return 1
  [ -n "$_ag" ] || return 0
  [ "$(guid_of "$1" "$2" | tr 'a-f' 'A-F')" = "$(echo "$_ag" | tr 'a-f' 'A-F')" ]
}

# account_uid <name> <receipt> [pool]: the uid of the account BoldOS made, or exit 1 when the live account is not it:
# the receipt is the user receipt of <name> (its kind and id) with a well-formed uid or none, the live uid is in one
# of BoldOS's blocks (a pool user: ID_MIN-ID_MAX only, and its receipt must record the uid), the receipt's uid when it
# recorded one, the receipt's GeneratedUID when it recorded one, and no other user holds the uid. Uninstall stops and
# deletes only these; postinstall changes no existing account that is not one of these.
account_uid() {
  _ar=$(receipt_id "$2" user "$1" uid) || return 1
  _au=$(uid_of "$1")
  is_boldos_id "$_au" || return 1
  if [ -n "${3:-}" ]; then { [ "$_au" -ge "$ID_MIN" ] && [ "$_au" -le "$ID_MAX" ]; } || return 1; fi
  if [ -n "${3:-}" ] || [ -n "$_ar" ]; then [ "$_ar" = "$_au" ] || return 1; fi
  same_guid Users "$1" "$2" || return 1
  [ "$(holders Users UniqueID "$_au")" = 1 ] || return 1
  echo "$_au"
}

# group_ok <name> <receipt>: the group is the one BoldOS made (as account_uid, for a group): its group receipt, its
# gid in a BoldOS block, the recorded gid and GeneratedUID when recorded, and no other group on the gid.
group_ok() {
  _gr=$(receipt_id "$2" group "$1" gid) || return 1
  _gg=$(gid_of "$1")
  is_boldos_id "$_gg" || return 1
  if [ -n "$_gr" ]; then [ "$_gr" = "$_gg" ] || return 1; fi
  same_guid Groups "$1" "$2" || return 1
  [ "$(holders Groups PrimaryGroupID "$_gg")" = 1 ]
}
