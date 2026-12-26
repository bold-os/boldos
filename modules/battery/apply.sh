#!/bin/sh
# battery: apply. Writes the registry fragment that holds the one row (the controller, in the root supervisor tree) and makes the
# controller's data folder. helperd merges the fragment into the root tree's registry after the commit (manifest:
# registry_fragment, registry_tree = "root"). Idempotent: the same fragment is written again.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d battery); data=$(row_data root.d battery)
if [ "$DRY_RUN" = 1 ]; then log "battery: dry run: would write $frag and make $data"; exit 0; fi
if [ "$(chassis)" != laptop ]; then log "battery: this Mac has no battery; nothing to do"; exit 0; fi
# Applying again is the owner's "hold the limit again": it clears the marker of a step-back (native family).
rm -f "$data/stepped-back"
row_apply root.d battery root:wheel 755
log "battery: wrote $frag; the controller row starts when helperd reloads the root supervisor; limit $(pref_get battery.limit | sed 's/^$/80 (the default)/')"
exit 0
