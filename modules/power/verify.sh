#!/bin/sh
# power: verify. Reads `pmset -g custom` back and compares every key. No root needed.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/plan.sh"
parse_args "$@"

plan=$(power_plan "$PRESET")
while read -r key want; do
  [ -n "$key" ] || continue
  if ! pmset_supported "$key"; then
    emit power "$key" "$want" "n/a" 1 "skipped: not in pmset -g cap on this Mac"; continue
  fi
  got=$(pmset_ac_value "$key")
  [ -n "$got" ] || { emit power "$key" "$want" "unreadable" 0 "supported but not in pmset -g custom"; continue; }
  emit_eq power "$key" "$want" "$got" "pmset -g custom, AC Power block"
done <<PLAN
$plan
PLAN

# The charge limit (macOS 26.4+) is reported by the battery module (`native_limit`), read with pmset -g battlimit.
finish
