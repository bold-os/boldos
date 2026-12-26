#!/bin/sh
# power: remove. Restores every key apply changed to the value saved before the first change.
# It first logs one plain line of what changes (an Opsek audit lesson, docs/history/prior-art/opsek.md).
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root

state=$(mod_state power)
[ -r "$state/prior" ] || { log "power: nothing saved under $state, nothing to restore"; exit 0; }
scope=$(cat "$state/scope" 2>/dev/null || pmset_scope)
# Reverse order: apply sets sleep before disksleep, so restore disksleep first. The other order
# passes through "system sleep on, disk sleep 0", which pmset warns about.
rc=0
case "$(awk '$1=="sleep" {print $2; exit}' "$state/prior")" in
  ''|0) ;;
  *) log "power: this turns on: sleep, as before BoldOS (asleep, the Mac does not answer on the network)" ;;
esac
rev=$(sed '1!G;h;$!d' "$state/prior")
while read -r key val; do
  [ -n "$key" ] || continue
  if [ "$DRY_RUN" = 1 ]; then log "power: would run pmset $scope $key $val"; continue; fi
  pmset "$scope" "$key" "$val" || { log "power: pmset $scope $key $val FAILED"; rc=1; continue; }
  got=$(pmset_ac_value "$key")
  if [ "$got" = "$val" ]; then log "power: $key restored to $val"; else log "power: $key restore wanted $val, reads $got"; rc=1; fi
done <<PRIOR
$rev
PRIOR
if [ "$DRY_RUN" = 0 ] && [ "$rc" = 0 ]; then rm -f "$state/prior" "$state/scope"; rmdir "$state" 2>/dev/null; fi
exit $rc
