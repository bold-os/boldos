#!/bin/sh
# cpu: apply. Writes the registry fragment that holds the one row (the ledger, in the root supervisor tree) and makes the
# ledger's data folder (root-owned, readable by everyone: `boldos cpu` reads it as the caller). helperd merges the fragment into
# the root tree's registry after the commit (manifest: registry_fragment, registry_tree = "root"). Idempotent: the same
# fragment is written again.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag root.d cpu); data=$(row_data root.d cpu)
if [ "$DRY_RUN" = 1 ]; then log "cpu: dry run: would write $frag and make $data"; exit 0; fi
row_apply root.d cpu root:wheel 755
if [ "$(pref_get cpu.ledger)" = off ]; then _state="cpu.ledger is off by your choice: the row runs and idles"; else _state="the row starts when helperd reloads the root supervisor"; fi
log "cpu: wrote $frag; $_state"
exit 0
