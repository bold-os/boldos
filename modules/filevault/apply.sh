#!/bin/sh
# filevault: apply. Records the person's choice (on, off, keep) so verify can compare the disk with it.
# It never changes FileVault: turning it on or off is a human step in System Settings.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run] [--filevault on|off|keep]     (root)
# --filevault is the answers' value (setup.apply passes it). Without it, apply records nothing and exits 0:
# the verify that follows is what matters.
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
OPTS="filevault"
parse_args "$@"
need_root
state=$(mod_state filevault)

choice=${OPT_filevault:-}
if [ -z "$choice" ]; then log "filevault: no choice given; BoldOS only verifies FileVault and never changes it"; exit 0; fi
case "$choice" in on|off|keep) ;; *) die "filevault: choice must be on, off or keep, got: $choice" ;; esac
if [ "$DRY_RUN" = 1 ]; then log "filevault: would record the choice '$choice' (BoldOS does not change FileVault)"; exit 0; fi
mkdir -p "$state" || die "cannot create $state"
printf '%s\n' "$choice" > "$state/choice" || die "cannot save the choice"
[ "$(cat "$state/choice")" = "$choice" ] || die "the choice does not read back"
log "filevault: choice '$choice' recorded; $(fdesetup status 2>&1 | head -1)"
case "$choice" in
  on) log "filevault: if it is off, turn it on in System Settings > Privacy & Security > FileVault, then verify again" ;;
  off) log "filevault: if it is on, turn it off in System Settings > Privacy & Security > FileVault, then verify again" ;;
esac
