#!/bin/sh
# cpu: plan. What apply would change.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
log "cpu: would write $(row_frag root.d cpu) (one row, cpu-ledger, in the root supervisor tree: bold-cpu daemon) and make $(row_data root.d cpu)"
log "cpu: it reads the CPU time of every process, coalition and the kernel, and keeps names and numbers only (no text, no files, no network)"
log "cpu: boldos prefs set cpu.ledger off stops the recording; remove takes the row out and leaves the data folder"
log "cpu: the workstation profile has no root tree, so this module does not apply there"
exit 0
