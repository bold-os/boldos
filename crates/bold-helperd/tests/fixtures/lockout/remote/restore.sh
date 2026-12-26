#!/bin/sh
# Fixture lockout module remote: restore to the snapshot. Usage: restore.sh --preset P --snapshot FILE [--state FILE]
. "$(dirname "$0")/../../modules/lib/fake.sh"
# A test can wedge the restore (the dead-man script must not wait on it for ever).
[ -e "$BOLD_STATE/fake/restore-hang" ] && exec sleep 60
fake_restore remote on "$@"
