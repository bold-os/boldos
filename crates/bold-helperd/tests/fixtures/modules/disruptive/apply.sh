#!/bin/sh
# Fixture module disruptive: apply. Writes only under $BOLD_STATE/fake.
. "$(dirname "$0")/../lib/fake.sh"
fake_apply disruptive on on "$@"
