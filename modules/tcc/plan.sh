#!/bin/sh
# tcc: plan. What apply would change.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
log "tcc: would write $(row_frag root.d tcc) (one row, tcc-watch, in the root supervisor tree: boldos tcc run) and make $(row_data root.d tcc)"
log "tcc: it reads tccd's own log and keeps, for each consent prompt, the service, the program paths and the times; it answers no prompt"
log "tcc: boldos prefs set tcc.watch off stops it; remove takes the row out and leaves the data folder"
log "tcc: the workstation profile has no root tree, so this module does not apply there"
exit 0
