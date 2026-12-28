#!/bin/sh
# services: remove. Every setting that BoldOS turned off, back to its earlier value. One that the owner changed since stays.
# Usage: remove.sh [--dry-run]     (root)
# Exit 75: what could be put back is back, and a value of the owner could not be read now. The uninstall then keeps the saved
# values and goes on.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/lib.sh"
parse_args "$@"
need_root
[ -s "$prior" ] || { log "services: nothing to put back"; exit 0; }
owner_load || true
rc=0
for g in $GROUPS_ALL; do
  ! grep -q "^$g|" "$prior" || log "services: this turns on again: $(stops "$g")"
  give_back "$g"; r=$?
  [ "$r" = 0 ] || [ "$rc" = 1 ] || rc=$r
done
[ "$DRY_RUN" = 1 ] || take_effect
[ "$DRY_RUN" = 1 ] || [ "$rc" != 0 ] || { rm -f "$prior"; rmdir "$(dirname "$prior")" 2>/dev/null; }
exit $rc
