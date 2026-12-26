#!/bin/sh
# name: verify. Reads LocalHostName and compares it with the chosen name. No root needed.
# The chosen name is <state>/modules/name/want (written by apply), else the `name` of decisions.json.
# Shared preset and no chosen name: a fact, never a failure.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
state=$(mod_state name)

cur=$(scutil --get LocalHostName 2>/dev/null || true)
want=$(cat "$state/want" 2>/dev/null || true)
[ -n "$want" ] || want=$(decision_get name)

if [ "$PRESET" = shared ]; then
  emit_info name local_hostname "${cur:-unset}" "shared preset reports only; it never sets the name"
elif [ -n "$want" ]; then
  emit_eq name local_hostname "$want" "${cur:-unset}" "scutil --get LocalHostName"
else
  emit_info name local_hostname "${cur:-unset}" "no name chosen yet (the setup answers carry one)"
fi
emit_info name mdns_name "${cur:+$cur.local}" "the address other devices use on this network"
emit_info name computer_name "$(scutil --get ComputerName 2>/dev/null || echo unset)" "left alone"
finish
