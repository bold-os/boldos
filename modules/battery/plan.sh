#!/bin/sh
# battery: plan. What apply would change.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
log "battery: would write $(row_frag root.d battery) (one row, battery, in the root supervisor tree: boldos battery run) and make $(row_data root.d battery)"
log "battery: it turns charging on and off through bold-power; it never changes sleep, assertions or pmset"
log "battery: boldos prefs set battery.limit off stops it; remove turns charging back on"
exit 0
