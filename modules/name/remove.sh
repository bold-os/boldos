#!/bin/sh
# name: remove. Puts LocalHostName back to the value saved before BoldOS first set it, and reads it back.
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
state=$(mod_state name)
prior="$state/prior"
if [ ! -r "$prior" ]; then
  [ "$DRY_RUN" = 1 ] || rm -f "$state/want"
  log "name: nothing saved under $state, nothing to restore"; exit 0
fi
old=$(awk '$1=="local_hostname" {print $2; exit}' "$prior")
[ "$old" = - ] && old=""
cur=$(scutil --get LocalHostName 2>/dev/null || true)
if [ "$DRY_RUN" = 1 ]; then log "name: would run scutil --set LocalHostName '$old' (now ${cur:-unset})"; exit 0; fi
if [ "$cur" != "$old" ]; then
  scutil --set LocalHostName "$old" || { log "name: scutil --set LocalHostName failed"; exit 1; }
  got=$(local_hostname_settles "$old")
  [ "$got" = "$old" ] || { log "name: LocalHostName reads '$got', wanted '$old'"; exit 1; }
fi
log "name: LocalHostName restored to '${old:-unset}'"
rm -f "$prior" "$state/want"; rmdir "$state" 2>/dev/null
exit 0
