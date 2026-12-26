#!/bin/sh
# Fixture lockout module remote: apply. Writes only under $BOLD_STATE/fake.
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_apply remote on key "$@"
