#!/bin/sh
# Fixture root-tree module rootrow: remove. Takes the fragment out.
. "$(dirname "$0")/../../modules/lib/fake.sh"
rm -f "$BOLD_STATE/registry/root.d/rootrow.json"
fake_remove rootrow
