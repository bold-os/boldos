#!/bin/sh
# ssh-keys: restore. BoldOS's file back to the snapshot (the verify lines before the change): there, or not. The dead-man
# runs it when no `boldos confirm` came.
# Usage: restore.sh --preset P --snapshot <file> [--state <file>]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/lib.sh"
OPTS="snapshot state"
parse_args "$@"
need_root
was=$(sed -n 's/.*"check":"drop_in".*"got":"\([^"]*\)".*/\1/p' "${OPT_snapshot:-}" 2>/dev/null | head -1)
[ -n "$was" ] || die "ssh-keys: the snapshot has no drop_in line"
now=$(drop_state)
case "$was $now" in
  "absent ours") rm -f "$drop" || die "cannot delete $drop"; log "ssh-keys: password login over SSH is on again" ;;
  "ours absent") put_drop || die "cannot write $drop" ;;
  *) [ "$was" = "$now" ] || die "ssh-keys: $drop is not as BoldOS left it; it is not touched" ;;
esac
exit 0
