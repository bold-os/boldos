#!/bin/sh
# Fixture root-tree module rootrow: verify. Red while $BOLD_STATE/fake/rootrow.red exists.
. "$(dirname "$0")/../../modules/lib/fake.sh"
if [ -e "$BOLD_STATE/fake/rootrow.red" ]; then
  printf '{"module":"rootrow","check":"state","want":"on","got":"red","ok":false,"detail":"fixture file"}\n'; exit 1
fi
fake_verify rootrow state on off
