#!/bin/sh
# name: apply. Sets LocalHostName to the person's name and reads it back. Saves the prior value once.
# Server preset only: Shared reports and never sets it. ComputerName and HostName are left alone.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run] [--name <label>]     (root)
# --name is the answers' name (setup.apply passes it). Without it, apply uses the name saved by an earlier
# apply, else decisions.json, else there is nothing to do.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
OPTS="name"
parse_args "$@"
need_root
state=$(mod_state name)

if [ "$PRESET" = shared ]; then log "name: shared preset reports only, nothing to set"; exit 0; fi
want=${OPT_name:-}
[ -n "$want" ] || want=$(cat "$state/want" 2>/dev/null || true)
[ -n "$want" ] || want=$(decision_get name)
if [ -z "$want" ]; then log "name: no name chosen, nothing to set"; exit 0; fi
valid_host "$want" || die "name: '$want' is not a host label (a-z, 0-9, -; 1 to 63 bytes; no - at either end)"

cur=$(scutil --get LocalHostName 2>/dev/null || true)
if [ "$DRY_RUN" = 1 ]; then
  if [ "$cur" = "$want" ]; then log "name: LocalHostName already $want"
  else
    log "name: would run scutil --set LocalHostName $want (now ${cur:-unset}); the address becomes $want.local"
    if [ -n "$cur" ]; then log "name: this changes the address: $cur.local becomes $want.local for other devices"; fi
  fi
  exit 0
fi
mkdir -p "$state" || die "cannot create $state"
# Save the original once. "-" stands for "unset": it is not a valid label.
[ -e "$state/prior" ] || printf 'local_hostname %s\n' "${cur:--}" > "$state/prior" || die "cannot save the prior name"
printf '%s\n' "$want" > "$state/want" || die "cannot save the chosen name"
if [ "$cur" = "$want" ]; then log "name: LocalHostName already $want"; exit 0; fi
scutil --set LocalHostName "$want" || { log "name: scutil --set LocalHostName failed"; exit 1; }
got=$(local_hostname_settles "$want")
[ "$got" = "$want" ] || { log "name: LocalHostName reads '$got', wanted '$want'"; exit 1; }
log "name: LocalHostName ${cur:-unset} -> $want"
