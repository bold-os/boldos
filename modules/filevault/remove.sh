#!/bin/sh
# filevault: remove. Forgets the recorded choice. FileVault itself was never changed.
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
state=$(mod_state filevault)
if [ "$DRY_RUN" = 1 ]; then log "filevault: would forget the recorded choice"; exit 0; fi
rm -f "$state/choice"; rmdir "$state" 2>/dev/null
log "filevault: recorded choice removed; FileVault was never changed"
exit 0
