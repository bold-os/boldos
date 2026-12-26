#!/bin/sh
# Fixture root-tree module rootrow: apply. Writes the module's root fragment and a marker under $BOLD_STATE only.
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_apply rootrow off on "$@"
case " $* " in *" --dry-run "*) exit 0 ;; esac
mkdir -p "$BOLD_STATE/registry/root.d"
printf '{"format":1,"rows":[{"id":"rootrow","run":["/Library/BoldOS/bin/rootrow"]}]}\n' > "$BOLD_STATE/registry/root.d/rootrow.json"
