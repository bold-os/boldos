#!/bin/sh
# Fixture lockout module norestore: remove. The dead-man must never call it: it leaves a marker.
. "$(dirname "$0")/../../modules/lib/fake.sh"
: > "$BOLD_STATE/fake/norestore.removed"
fake_remove norestore
