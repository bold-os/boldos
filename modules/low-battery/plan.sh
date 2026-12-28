#!/bin/sh
# low-battery: plan. What apply would change.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
log "low-battery: would write $(row_frag root.d low-battery) (one row, low-battery, in the root supervisor tree: boldos battery low) and make $(row_data root.d low-battery)"
log "low-battery: when the battery falls it tells every live agent-deck session at 20% and 10%, and puts the Mac to sleep at battery.sleep-at (5%), when nobody is using it"
exit 0
