#!/bin/sh
# power: apply. Idempotent. Saves each key's prior value once, then sets and reads back.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/plan.sh"
parse_args "$@"
need_root

state=$(mod_state power)
scope=$(pmset_scope)
[ "$DRY_RUN" = 1 ] || { mkdir -p "$state" || die "cannot create $state"; }
[ "$DRY_RUN" = 1 ] || printf '%s\n' "$PRESET" > "$BOLD_STATE/preset"
log "power: preset=$PRESET chassis=$(chassis) scope=$scope"

# Save the scope used, once, so remove restores with the same flag.
[ "$DRY_RUN" = 1 ] || [ -e "$state/scope" ] || printf '%s\n' "$scope" > "$state/scope"

rc=0
plan=$(power_plan "$PRESET")
while read -r key want; do
  [ -n "$key" ] || continue
  if ! pmset_supported "$key"; then
    log "power: skip $key (not in pmset -g cap on this Mac)"; continue
  fi
  cur=$(pmset_ac_value "$key")
  if [ -z "$cur" ]; then log "power: skip $key (supported but not readable in pmset -g custom)"; continue; fi
  # Save the original once. A re-apply never overwrites it.
  if [ "$DRY_RUN" = 0 ] && ! grep -q "^$key " "$state/prior" 2>/dev/null; then
    printf '%s %s\n' "$key" "$cur" >> "$state/prior" || die "cannot save prior value of $key"
  fi
  if [ "$cur" = "$want" ]; then log "power: $key already $want"; continue; fi
  if [ "$DRY_RUN" = 1 ]; then log "power: would run pmset $scope $key $want (now $cur)"; continue; fi
  pmset "$scope" "$key" "$want" || { log "power: pmset $scope $key $want FAILED"; rc=1; continue; }
  got=$(pmset_ac_value "$key")
  if [ "$got" = "$want" ]; then log "power: $key $cur -> $want"; else log "power: $key wanted $want, reads $got"; rc=1; fi
done <<PLAN
$plan
PLAN
exit $rc
