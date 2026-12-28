#!/bin/sh
# services: apply. For each group: `off` turns Apple's own setting off and keeps the earlier value; `on` puts back what
# BoldOS turned off, and touches nothing else. Idempotent.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/lib.sh"
parse_args "$@"
need_root
owner_load || true
[ "$DRY_RUN" = 1 ] || start_run
rc=0
for g in $GROUPS_ALL; do
  if [ "$(wanted "$g")" = on ]; then
    ! grep -q "^$g|" "$prior" 2>/dev/null || log "services: this turns on again: $(stops "$g")"
    give_back "$g" || rc=1
    continue
  fi
  said=0
  while IFS='|' read -r x who file key type off; do
    [ "$x" = "$g" ] || continue
    now=$(value "$who" "$file" "$key" "$type")
    [ "$now" != unknown ] || { log "services: $g: $key cannot be read (no owner of this install, or no login session)"; rc=1; continue; }
    ! is_off "$type" "$now" "$off" || continue
    [ "$said" = 1 ] || { log "services: this turns off: $(stops "$g")"; said=1; }
    [ "$DRY_RUN" = 0 ] || continue
    if ! saved "$g" "$key" > /dev/null; then
      { mkdir -p "$(dirname "$prior")" && printf '%s|%s|%s\n' "$g" "$key" "$now" >> "$prior"; } 2>/dev/null ||
        { log "services: cannot save the earlier value of $key, so it is left"; rc=1; continue; }
    fi
    change "$who" "$file" "$key" "$type" "$now" "$off" || rc=1
  done <<T
$(settings)
T
done
if [ "$DRY_RUN" = 0 ]; then if [ "$rc" = 0 ]; then take_effect; else undo_run; fi; rm -f "$prior.run"; [ -s "$prior" ] || { rm -f "$prior"; rmdir "$(dirname "$prior")" 2>/dev/null; }; fi
exit $rc
