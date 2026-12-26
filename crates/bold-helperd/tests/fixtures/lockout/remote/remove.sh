#!/bin/sh
# Fixture lockout module remote: remove. The dead-man must never call it: it leaves a marker.
. "$(dirname "$0")/../../modules/lib/fake.sh"
: > "$BOLD_STATE/fake/remote.removed"
fake_remove remote
