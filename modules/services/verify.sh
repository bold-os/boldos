#!/bin/sh
# services: verify. One line for each group. A group the owner did not turn off is an info line, never red. So is one that
# cannot be read: a Mac whose owner cannot be asked is not a broken Mac, and an update must not go back for it.
# Red: the owner wants it off and macOS has it on (an update can do that), or it is wanted on and BoldOS still keeps an
# earlier value of it. That value must go with the switch: later it would overwrite a choice of the owner.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/lib.sh"
parse_args "$@"
owner_load || true
for g in $GROUPS_ALL; do
  got=off
  while IFS='|' read -r x who file key type off; do
    [ "$x" = "$g" ] || continue
    now=$(value "$who" "$file" "$key" "$type")
    if [ "$now" = unknown ]; then [ "$got" = on ] || got=unknown
    else is_off "$type" "$now" "$off" || got=on; fi
  done <<T
$(settings)
T
  if [ "$got" = unknown ]; then emit_info services "$g" unknown "cannot be read now, so nobody knows if it is as you want it ($(wanted "$g"))"
  elif [ "$(wanted "$g")" = off ]; then emit_eq services "$g" off "$got" "off by your choice: $(stops "$g")"
  elif grep -q "^$g|" "$prior" 2>/dev/null; then emit services "$g" "as before" "$got" 0 "you want it on again; an apply puts back what was there before BoldOS"
  else emit_info services "$g" "$got" "as macOS or you set it; boldos prefs set services.$g off turns it off"; fi
done
finish
