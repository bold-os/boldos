#!/bin/sh
# Fixture module name: apply. Records the argument the answers gave and its argv. Writes only under $BOLD_STATE/fake.
d="$BOLD_STATE/fake"; mkdir -p "$d"
echo "$*" >> "$d/name.argv"
while [ $# -gt 0 ]; do [ "$1" = --name ] && printf '%s' "$2" > "$d/name"; shift; done
exit 0
