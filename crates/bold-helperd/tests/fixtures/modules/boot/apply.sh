#!/bin/sh
# Fixture module boot: apply. Writes only under $BOLD_STATE/fake.
. "$(dirname "$0")/../lib/fake.sh"
fake_apply boot off on "$@"
