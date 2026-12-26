#!/bin/sh
# ssh-keys: remove. Deletes BoldOS's own file, and only when its text is still BoldOS's. sshd then reads as before BoldOS.
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/lib.sh"
parse_args "$@"
need_root
case "$(drop_state)" in
  absent) log "ssh-keys: nothing to remove" ;;
  other) log "ssh-keys: $drop is left: its text is not BoldOS's any more" ;;
  *) log "ssh-keys: this turns on: password login over SSH, as before BoldOS"
     [ "$DRY_RUN" = 1 ] || rm -f "$drop" || die "cannot delete $drop" ;;
esac
exit 0
