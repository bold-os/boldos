#!/bin/sh
# net: remove. Takes the fragment out; the supervisor stops the row after the commit. It changes no network setting.
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d net); data=$(row_data root.d net)
if [ "$DRY_RUN" = 1 ]; then log "net: dry run: would remove $frag"; exit 0; fi
rm -f "$frag" || die "cannot remove $frag"
rm -f "$data/status.json" "$data/run.log"; rmdir "$data" 2>/dev/null
log "net: removed $frag; the row stops when the root supervisor reloads"
exit 0
