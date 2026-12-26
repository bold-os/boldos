#!/bin/sh
# net: apply. Writes the registry fragment that holds the one row (boldos net run, in the root supervisor tree) and makes its
# data folder. It touches no network setting. Idempotent.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d net); data=$(row_data root.d net)
if [ "$DRY_RUN" = 1 ]; then log "net: dry run: would write $frag and make $data"; exit 0; fi
row_apply root.d net root:wheel 755
log "net: wrote $frag; the row starts when helperd reloads the root supervisor; net.repair is $(pref_get net.repair | sed 's/^$/off (the default)/')"
exit 0
