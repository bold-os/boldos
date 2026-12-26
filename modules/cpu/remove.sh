#!/bin/sh
# cpu: remove. Takes the fragment out. The data folder stays: it holds the owner's numbers (the owner deletes it). helperd
# reloads the root supervisor after the commit; the supervisor stops the row (SIGTERM, then its stop grace).
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d cpu)
if [ "$DRY_RUN" = 1 ]; then log "cpu: dry run: would remove $frag"; exit 0; fi
rm -f "$frag" || die "cannot remove $frag"
log "cpu: removed $frag; $(row_data root.d cpu) is left for you to delete; the row stops when the root supervisor reloads"
exit 0
