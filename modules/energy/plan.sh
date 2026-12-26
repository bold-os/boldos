#!/bin/sh
# energy: plan. What apply would change.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
log "energy: would write $(row_frag registry.d energy) (one supervisor row, energy-sampler, as _boldsvc) and make $(row_data registry.d energy)"
log "energy: it reads the watts with bold-power (no root) and keeps numbers only; boldos prefs set energy.measure off stops it"
exit 0
