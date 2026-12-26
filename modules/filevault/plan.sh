#!/bin/sh
# filevault: plan. Says what apply would do. Prints; changes nothing; needs no root.
# Usage: plan.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
echo "filevault: BoldOS does not change FileVault. It records your choice and checks that the disk matches it."
echo "filevault: now: $(fdesetup status 2>&1 | head -1)"
echo "filevault: to change it, use System Settings > Privacy & Security > FileVault"
