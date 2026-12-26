#!/bin/sh
# tcc: apply. Writes the registry fragment that holds the one row (the watcher, in the root supervisor tree) and makes the
# watcher's data folder: root-owned, group admin, mode 750 (it names the programs that asked for consent; `boldos tcc`
# reads it as the owner, an admin). helperd merges the fragment into the root tree's registry after the commit
# (manifest: registry_fragment, registry_tree = "root"). Idempotent: the same fragment is written again.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d tcc); data=$(row_data root.d tcc)
if [ "$DRY_RUN" = 1 ]; then log "tcc: dry run: would write $frag and make $data"; exit 0; fi
row_apply root.d tcc root:admin 750
if [ "$(pref_get tcc.watch)" != on ]; then _state="tcc.watch is off, the default: the row runs and idles"; else _state="the row starts when helperd reloads the root supervisor"; fi
log "tcc: wrote $frag; $_state"
exit 0
