#!/bin/sh
# name: plan. Says what apply would do. Prints; changes nothing; needs no root.
# Usage: plan.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
cur=$(scutil --get LocalHostName 2>/dev/null || true)
if [ "$PRESET" = shared ]; then
  echo "name: the shared preset only reports LocalHostName (${cur:-unset})"
else
  echo "name: setup sets LocalHostName from the answers' name (now ${cur:-unset}) and the address becomes <name>.local"
  if [ -n "$cur" ]; then echo "name: this changes the address: $cur.local becomes <name>.local for other devices"; fi
  echo "name: ComputerName and HostName are left alone"
fi
