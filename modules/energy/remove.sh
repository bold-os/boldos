#!/bin/sh
# energy: remove. Takes the fragment out. The data folder stays: it holds the owner's numbers (the owner deletes it).
# Usage: remove.sh [--dry-run]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
frag=$(row_frag registry.d energy)
if [ "$DRY_RUN" = 1 ]; then log "energy: dry run: would remove $frag"; exit 0; fi
rm -f "$frag" || die "cannot remove $frag"
log "energy: removed $frag; $(row_data registry.d energy) is left for you to delete"
exit 0
