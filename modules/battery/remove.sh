#!/bin/sh
# battery: remove. Takes the fragment out and turns charging on through bold-power. helperd reloads the root supervisor after
# the commit; the supervisor stops the row, and the controller turns charging on again as it stops.
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d battery); data=$(row_data root.d battery)
if [ "$DRY_RUN" = 1 ]; then log "battery: dry run: would remove $frag and turn charging on"; exit 0; fi
rm -f "$frag" || die "cannot remove $frag"
# When bold-power cannot put the owner's native limit back, its copy (owner-mcl.json) stays in the folder: rmdir leaves it.
# The charging switch back on, whatever the controller did. bold-power is the one that writes the key.
bin="$(rootfs)/Library/BoldOS/bin/bold-power"
if [ ! -x "$bin" ] || "$bin" charge set on >/dev/null 2>&1; then rm -f "$data/native.lock" "$data/stepped-back"
else log "battery: bold-power could not turn charging on (is this a Mac with the charge keys?)"; fi
rm -f "$data/status.json" "$data/status.json.new" "$data/run.log"; rmdir "$data" 2>/dev/null
log "battery: removed $frag; charging is on; the row stops when the root supervisor reloads"
exit 0
