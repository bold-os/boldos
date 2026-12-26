# BoldOS module library. Sourced (never run) by modules/<name>/{apply,verify,remove}.sh.
# POSIX sh. Pure helpers first, effects (pmset, launchctl, files) in the functions that name them.

BOLD_STATE=${BOLD_STATE:-/Library/Application Support/BoldOS}
BOLD_NAMESPACE=${BOLD_NAMESPACE:-co.boldos}
PRESET=""
DRY_RUN=0
FAILED=0

die() { printf 'error: %s\n' "$*" >&2; exit 2; }
log() { printf '%s\n' "$*" >&2; }

# parse_args "$@": sets PRESET (server|shared|personal) and DRY_RUN. Unknown arguments are an error.
# A module may take more options: it sets OPTS="name filevault" before the call, and `--name v` then sets
# OPT_name=v. Only the listed names are taken, so the eval below never sees a name the module did not list.
OPTS=""
parse_args() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --preset) [ $# -ge 2 ] || die "$1 needs a value"; PRESET=$2; shift 2 ;;
      --preset=*) PRESET=${1#--preset=}; shift ;;
      --dry-run) DRY_RUN=1; shift ;;
      --*)
        _k=${1#--}
        case " $OPTS " in
          *" $_k "*) [ $# -ge 2 ] || die "--$_k needs a value"; eval "OPT_$_k=\$2"; shift 2 ;;
          *) die "unknown argument: $1" ;;
        esac ;;
      *) die "unknown argument: $1" ;;
    esac
  done
  if [ -z "$PRESET" ]; then
    if [ -r "$BOLD_STATE/preset" ]; then PRESET=$(cat "$BOLD_STATE/preset")
    else PRESET=server; fi
  fi
  case "$PRESET" in server|shared|personal) ;; *) die "preset must be server, shared or personal, got: $PRESET" ;; esac
}

need_root() { [ "$DRY_RUN" = 1 ] && return 0; [ "$(id -u)" = 0 ] || die "this needs root (run with sudo)"; }

# --- JSON output: one object per line, fixed key order (survive parses it with sed) ---
json_escape() {
  printf '%s' "$1" | tr '\t\n' '  ' | tr -d '\000-\010\013-\037' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}
# emit <module> <check> <want> <got> <ok:0|1> <detail> [<severity> [<why>]]
# severity is info, low, medium or high (docs/parts/modules.md, "Verify output"). It goes after detail, and only when
# it is not info; why goes last, and only when not empty. A line without them is the same as before 2026-12-16.
emit() {
  if [ "$5" = 1 ]; then _ok=true; else _ok=false; FAILED=1; fi
  _extra=""
  case "${7:-info}" in
    info) ;;
    low|medium|high) _extra=",\"severity\":\"$7\"" ;;
    *) die "emit: unknown severity: $7" ;;
  esac
  [ -n "${8:-}" ] && _extra="$_extra,\"why\":\"$(json_escape "$8")\""
  printf '{"module":"%s","check":"%s","want":"%s","got":"%s","ok":%s,"detail":"%s"%s}\n' \
    "$1" "$2" "$(json_escape "$3")" "$(json_escape "$4")" "$_ok" "$(json_escape "$6")" "$_extra"
}
# emit_eq <module> <check> <want> <got> <detail>: ok when want equals got
emit_eq() { if [ "$3" = "$4" ]; then emit "$1" "$2" "$3" "$4" 1 "$5"; else emit "$1" "$2" "$3" "$4" 0 "$5"; fi; }
# emit_info <module> <check> <got> <detail>: a fact, never a failure
emit_info() { emit "$1" "$2" info "$3" 1 "$4"; }
# emit_fact <module> <check> <got> <severity> <why> <detail>: a fact with a severity and a why, never a failure.
emit_fact() { emit "$1" "$2" info "$3" 1 "$6" "$4" "$5"; }
finish() { [ "$FAILED" = 0 ]; }

# --- the person's choices: <state>/decisions.json (one compact line written by helperd) ---
# The keys are ids (a-z, 0-9, '-', '.'); _rx escapes the '.' for sed.
_rx() { printf '%s' "$1" | sed 's/[.]/\\./g'; }
# decision_get <key>: the string value of a top-level key, empty when absent. The nested objects (prefs, prefs_at,
# needs) are cut first: before 2026-12-16 a pref id matched here too, and as the last match won, `remote-login` read
# its prefs_at time, not its value.
decision_get() {
  [ -r "$BOLD_STATE/decisions.json" ] || return 0
  sed -e ':a' -e 's/:{[^{}]*}/:0/' -e 'ta' "$BOLD_STATE/decisions.json" \
    | sed -n "s/.*[{,]\"$(_rx "$1")\":\"\([^\"]*\)\".*/\1/p" | head -1
}
# pref_get <id>: the owner's preference <id> (`boldos prefs set <id> <value>`, the "prefs" object), empty when unset.
# Under the personal preset a preference the owner did not set reads as that preset's default (personal_default).
pref_get() {
  _v=""
  [ -r "$BOLD_STATE/decisions.json" ] && _v=$(sed -n 's/.*"prefs":{\([^{}]*\)}.*/,\1/p' "$BOLD_STATE/decisions.json" \
    | sed -n "s/.*,\"$(_rx "$1")\":\"\([^\"]*\)\".*/\1/p" | head -1)
  if [ -z "$_v" ] && [ "$PRESET" = personal ]; then _v=$(personal_default "$1"); fi
  [ -z "$_v" ] || printf '%s\n' "$_v"
}

# personal_default <id>: the default the personal preset gives a preference, empty when it keeps its own. The same
# table as PERSONAL_DEFAULTS in crates/bold-proto/src/verb.rs (a test there compares the lines below).
personal_default() {
  case "$1" in
    cleanup.*) echo ask ;;
    autoclean.mode) echo propose ;;
    energy.measure) echo off ;;
    remote-login) echo unmanaged ;;
    update.check-minutes) echo 60 ;;
  esac
}

# valid_host <name>: a host label, a-z 0-9 and -, 1 to 63 bytes, no - at either end.
valid_host() {
  [ "${#1}" -ge 1 ] && [ "${#1}" -le 63 ] && printf '%s' "$1" | grep -Eq '^[a-z0-9]([a-z0-9-]*[a-z0-9])?$'
}

# rootfs: a prefix for the fixed system paths a module reads, empty in production (tests point it at a fake tree).
rootfs() { printf '%s' "${BOLD_TEST_ROOTFS:-}"; }

# --- state: prior values live under $BOLD_STATE/modules/<name>/ ---
mod_state() { printf '%s/modules/%s' "$BOLD_STATE" "$1"; }

# --- a module's own supervisor row: modules/<name>/row.json, written as it is to <state>/registry/<tree>/<name>.json. <tree> is
# root.d (the root supervisor tree) or registry.d; the row's data folder follows the tree. helperd merges the row after the commit. ---
row_frag() { printf '%s/registry/%s/%s.json' "$BOLD_STATE" "$1" "$2"; }
row_data() { case "$1" in root.d) printf '%s/var/boldos-root/%s' "$(rootfs)" "$2" ;; *) printf '%s/var/boldos/%s' "$(rootfs)" "$2" ;; esac; }
# row_apply <tree> <name> <owner:group> <mode>: the data folder with that owner and mode, then the row (root:wheel 644),
# replaced whole. $here is the module's folder. Root never follows a link here: _boldsvc owns /var/boldos and could put one.
row_apply() {
  _f=$(row_frag "$1" "$2"); _d=$(row_data "$1" "$2")
  [ ! -L "$_d" ] || die "$_d is a link: not touched"
  mkdir -p "$_d" "$(dirname "$_f")" || die "cannot make $_d or the registry folder"
  chown -h "$3" "$_d" 2>/dev/null || true
  chmod -h "$4" "$_d"
  _t="$_f.new.$$"
  cat "${here:?}/row.json" > "$_t" || die "cannot write $_t"
  chmod 644 "$_t"; chown root:wheel "$_t" 2>/dev/null || true
  mv -f "$_t" "$_f" || die "cannot replace $_f"
}

# --- chassis: laptop or desktop (BOLD_TEST_CHASSIS=laptop|desktop overrides, for tests) ---
chassis() {
  if [ -n "${BOLD_TEST_CHASSIS:-}" ]; then printf '%s' "$BOLD_TEST_CHASSIS"; return; fi
  if pmset -g batt 2>/dev/null | grep -q InternalBattery; then printf laptop; else printf desktop; fi
}
# pmset scope flag: a desktop takes -a (it has only AC). A laptop takes -c only, never -a:
# -a would also write the battery profile.
pmset_scope() { if [ "$(chassis)" = laptop ]; then printf -- '-c'; else printf -- '-a'; fi; }

# --- pmset reads (no root needed) ---
# pmset_ac_value <key>: value of <key> in the "AC Power:" block of `pmset -g custom`; empty if absent.
pmset_ac_value() {
  pmset -g custom 2>/dev/null | awk -v k="$1" '
    /^AC Power:/ {s=1; next}
    /^[A-Za-z].*:$/ {s=0}
    s && $1==k {print $2; exit}'
}
# pmset_supported <key>: true when `pmset -g cap` lists <key> for AC Power.
pmset_supported() {
  pmset -g cap 2>/dev/null | awk -v k="$1" '
    /^Capabilities for AC Power:/ {s=1; next}
    /^Capabilities/ {s=0}
    s && $1==k {f=1}
    END {exit !f}'
}

# --- launchd reads ---
sshd_label=com.openssh.sshd
sshd_enabled_state() {  # enabled | disabled | unknown
  _l=$(launchctl print-disabled system 2>/dev/null | grep "\"$sshd_label\"" | head -1)
  case "$_l" in
    *'=> enabled'*|*'=> false'*) printf enabled ;;
    *'=> disabled'*|*'=> true'*) printf disabled ;;
    *) printf unknown ;;
  esac
}
sshd_loaded_state() { if launchctl print "system/$sshd_label" >/dev/null 2>&1; then printf yes; else printf no; fi; }

# local_hostname_settles <want>: prints LocalHostName once it reads <want>, or its last value after about 5 s.
# configd applies `scutil --set` a moment later: on the test Mac (2026-12-14) a read straight after the set gave the old
# name, so the uninstall stopped at "reads 'boldos-m6', wanted 'BoldOSs-Mac-Mini'" while the name had in fact moved.
local_hostname_settles() {
  _n=0
  while :; do
    _g=$(scutil --get LocalHostName 2>/dev/null || true)
    [ "$_g" = "$1" ] && break
    _n=$((_n + 1)); [ "$_n" -ge 10 ] && break
    sleep 0.5
  done
  printf '%s' "$_g"
}

# boot_sec: epoch seconds of the last boot. The same line is in scripts/release/pkg/lib.sh (a test compares them).
boot_sec() { sysctl -n kern.boottime 2>/dev/null | sed -n 's/^{ sec = \([0-9]*\),.*/\1/p'; }
