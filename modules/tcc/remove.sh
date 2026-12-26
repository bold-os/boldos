#!/bin/sh
# tcc: remove. Takes the fragment out. The data folder stays: it holds the owner's record (the owner deletes it). helperd
# reloads the root supervisor after the commit; the supervisor stops the row (SIGTERM, then its stop grace).
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d tcc)
if [ "$DRY_RUN" = 1 ]; then log "tcc: dry run: would remove $frag"; exit 0; fi
rm -f "$frag" || die "cannot remove $frag"
log "tcc: removed $frag; $(row_data root.d tcc) is left for you to delete; the row stops when the root supervisor reloads"
exit 0
