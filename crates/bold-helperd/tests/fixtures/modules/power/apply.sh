#!/bin/sh
# Fixture module power: apply. Writes only under $BOLD_STATE/fake.
. "$(dirname "$0")/../lib/fake.sh"
fake_apply power 10 0 "$@"
