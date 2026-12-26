#!/bin/sh
# Fixture lockout module norestore: apply. Writes only under $BOLD_STATE/fake.
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_apply norestore on key "$@"
