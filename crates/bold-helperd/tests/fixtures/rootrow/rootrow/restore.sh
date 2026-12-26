#!/bin/sh
# Fixture root-tree module rootrow: restore to the snapshot (no fragment, as before the change).
. "$(dirname "$0")/../../modules/lib/fake.sh"
rm -f "$BOLD_STATE/registry/root.d/rootrow.json"
fake_restore rootrow off "$@"
