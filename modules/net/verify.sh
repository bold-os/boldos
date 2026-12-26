#!/bin/sh
# net: verify. Observe only. Every line is info: a network that is down is not a fault that BoldOS can call its own.
#   mode     net.repair: off or dry
#   link     what the last look found, at most 10 minutes old, or unknown
#   repairs  how many it would have done in the last day (the program does none)
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
mode=$(pref_get net.repair); [ -n "$mode" ] || mode=off
emit_info net mode "$mode" "boldos prefs set net.repair off|dry"
if [ "$mode" != off ]; then
  st="$(row_data root.d net)/status.json"
  js=$(head -1 "$st" 2>/dev/null)
  fld() { printf '%s' "$js" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
  age=$(( $(date +%s) - $(stat -f %m "$st" 2>/dev/null || echo 0) ))
  if [ -z "$js" ] || [ "$age" -gt 600 ]; then
    emit_info net link unknown "warn: no look in the last 10 minutes; check the row net (boldos status), or boldos plan and apply"
  else
    emit_info net link "$(fld state)" "$(fld why)"
    n=$(printf '%s' "$js" | sed -n 's/.*"repairs":\[\([^]]*\)\].*/\1/p' | tr ',' '\n' | grep -c '[0-9]')
    emit_info net repairs "$n" "repairs it would have done in the last day; boldos events lists them (net.repair)"
  fi
fi
finish
