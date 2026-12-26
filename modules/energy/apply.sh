#!/bin/sh
# energy: apply. Makes the sampler's data folder (owned by _boldsvc, readable by everyone) and writes the registry
# fragment that holds the one row. helperd rebuilds the registry after the commit (manifest: registry_fragment).
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
frag=$(row_frag registry.d energy); data=$(row_data registry.d energy)
if [ "$DRY_RUN" = 1 ]; then log "energy: dry run: would write $frag and make $data"; exit 0; fi
# _boldsvc owns the folder, so the sampler can write it; where the role user does not exist (a test), root keeps it.
row_apply registry.d energy _boldsvc:wheel 755
log "energy: wrote $frag; the sampler row starts when helperd reloads the registry"
exit 0
