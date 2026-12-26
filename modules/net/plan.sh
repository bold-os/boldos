#!/bin/sh
# net: plan. What apply would change.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
log "net: would write $(row_frag root.d net) (one row, net, in the root supervisor tree: boldos net run) and make $(row_data root.d net)"
log "net: every two minutes it looks whether this Mac is online, and writes down a lost network and the repair it would do; it changes no network setting"
exit 0
