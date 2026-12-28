#!/bin/sh
# low-battery: verify. Observe only. Every line is info: a low battery is not a fault of BoldOS.
#   mode     battery.low: on or off
#   sleep    battery.sleep-at, and whether something turned sleep off
#   battery  what the last look found, at most 5 minutes old, or unknown
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
mode=$(pref_get battery.low); [ -n "$mode" ] || mode=on
emit_info low-battery mode "$mode" "boldos prefs set battery.low on|off"
if [ "$mode" != off ]; then
  at=$(pref_get battery.sleep-at); case "$at" in ''|auto) at=5 ;; esac
  if [ "$at" != off ] && pmset -g 2>/dev/null | grep -q 'SleepDisabled[[:space:]]*1'; then
    emit_info low-battery sleep "$at" "warn: sleep is turned off on this Mac (pmset disablesleep), so it does not sleep at $at% while that lasts"
  else
    emit_info low-battery sleep "$at" "the charge at which a Mac on a falling battery goes to sleep (battery.sleep-at)"
  fi
  st="$(row_data root.d low-battery)/status.json"
  js=$(head -1 "$st" 2>/dev/null)
  fld() { printf '%s' "$js" | sed -n "s/.*\"$1\":\([^,}]*\).*/\1/p"; }
  age=$(( $(date +%s) - $(stat -f %m "$st" 2>/dev/null || echo 0) ))
  if [ -z "$js" ] || [ "$age" -gt 300 ]; then
    emit_info low-battery battery unknown "warn: no look in the last 5 minutes; check the row low-battery (boldos status), or boldos plan and apply"
  elif [ "$(fld drains)" = true ] && [ "$(fld plugged)" = true ]; then
    emit_info low-battery battery weak-charger "warn: $(fld percent)%, and it falls although a charger is plugged in: the charger gives less than the Mac uses"
  elif [ "$(fld drains)" = true ]; then
    emit_info low-battery battery falls "$(fld percent)%, not plugged in"
  else
    emit_info low-battery battery ok "$(fld percent)%, and it does not fall"
  fi
fi
finish
