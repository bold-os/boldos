#!/bin/sh
# cpu: verify. Observe only. Every line is info: a ledger that is off, or has not started yet, is not a fault.
#   ledger     fresh (status.json is at most 90 s old), stale (older: a warn), off (cpu.ledger off) or absent (no status yet)
#   mode       root (every process's CPU is read) or user (only the user's own), from the ledger's status
#   accounted  how the last closed row closed against the host's busy time: process, exited and kernel shares, and its
#              unread count (processes whose rusage could not be read; as root it should be near 0)
#   power hog  none, or noted: an app that draws far over its usual watts now (hogs.json). Info only, never a warn:
#              a hog is noted, nothing is alerted or acted on (docs/parts/cpu.md, "Power hogs")
# The workstation profile has no root tree: this module does not apply there, and the ledger reads absent.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"

dir=$(row_data root.d cpu); st="$dir/status.json"
js=""; [ -r "$st" ] && js=$(head -1 "$st" 2>/dev/null)
fld() { printf '%s' "$2" | sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\).*/\1/p"; }

# ledger
if [ "$(pref_get cpu.ledger)" = off ]; then
  emit_info cpu ledger off "recording is off by your choice (boldos prefs set cpu.ledger on)"
elif [ -z "$js" ]; then
  emit_info cpu ledger absent "no status yet: the cpu-ledger row has not started (it starts after apply, then a pass takes 30 s). The workstation profile has no root tree, so the module does not apply there"
else
  now=$(date +%s); mt=$(stat -f %m "$st" 2>/dev/null || echo 0)
  if [ $((now - mt)) -le 90 ]; then
    emit_info cpu ledger fresh "the ledger wrote its status $((now - mt)) s ago"
  else
    emit_info cpu ledger stale "warn: the ledger last wrote its status $((now - mt)) s ago; check the cpu-ledger row (boldos status)"
  fi
fi

# mode
mode=$(fld mode "$js")
case "$mode" in
  root) emit_info cpu mode root "root: the ledger reads the CPU of every process" ;;
  user) emit_info cpu mode user "user: the ledger runs as a normal user and reads only that user's processes; the root tree should run it" ;;
  *)    emit_info cpu mode none "no status to read the mode from" ;;
esac

# accounted
row=$(printf '%s' "$js" | sed -n 's/.*"last_row":{\([^{}]*\)}.*/\1/p')
if [ -z "$row" ]; then
  emit_info cpu accounted none "no row has closed yet (the first one closes after 5 minutes)"
else
  p=$(fld process_pct "$row"); e=$(fld exited_pct "$row"); k=$(fld kernel_pct "$row"); u=$(fld unread "$row")
  note=""
  if [ "$mode" = root ] && [ "${u:-0}" -ge 20 ] 2>/dev/null; then note="; as root it should be near 0"; fi
  emit_info cpu accounted ok "the last row: process $p %, exited $e %, kernel $k % of busy time, $u unread$note"
fi

# power hog: the ledger's sentence is cut out of hogs.json's one line (it holds no quote).
hogs="$dir/hogs.json"
if [ "$(pref_get cpu.ledger)" = off ] || [ "$(pref_get energy.hogs)" != on ]; then
  emit_info cpu "power hog" none "not noted: energy.hogs (off by default) or cpu.ledger is off"
elif [ ! -r "$hogs" ]; then
  emit_info cpu "power hog" none "nothing noted yet: no row has closed"
# Its age is its own `ts` (ms), as boldos reads it, not the file's time.
elif hts=$(head -1 "$hogs" 2>/dev/null | sed -n 's/^{"v":1,"ts":\([0-9]*\),.*/\1/p'); [ $(($(date +%s) - ${hts:-0} / 1000)) -gt 900 ]; then
  emit_info cpu "power hog" none "not known: the ledger has not written hogs.json for over 15 minutes"
else
  noted=$(head -1 "$hogs" 2>/dev/null | sed -n 's/.*"note":"\([^"]*\)".*/\1/p')
  if [ -n "$noted" ]; then
    emit_info cpu "power hog" noted "$noted"
  else
    emit_info cpu "power hog" none "no app draws far over its usual watts"
  fi
fi
finish
