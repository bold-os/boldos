#!/bin/sh
# Fixture module filevault: apply. Records the argument the answers gave and its argv. Writes only under $BOLD_STATE/fake.
d="$BOLD_STATE/fake"; mkdir -p "$d"
echo "$*" >> "$d/filevault.argv"
while [ $# -gt 0 ]; do [ "$1" = --filevault ] && printf '%s' "$2" > "$d/filevault"; shift; done
exit 0
