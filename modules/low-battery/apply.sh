#!/bin/sh
# low-battery: apply. Writes the registry fragment that holds the one row (boldos battery low, in the root supervisor tree) and
# makes its data folder. It changes no setting of macOS. Idempotent.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d low-battery); data=$(row_data root.d low-battery)
if [ "$DRY_RUN" = 1 ]; then log "low-battery: dry run: would write $frag and make $data"; exit 0; fi
if [ "$(chassis)" != laptop ]; then log "low-battery: this Mac has no battery; nothing to do"; exit 0; fi
row_apply root.d low-battery root:wheel 755
log "low-battery: wrote $frag; the row starts when helperd reloads the root supervisor; it sleeps at $(pref_get battery.sleep-at | sed 's/^$/5 (the default)/')"
exit 0
