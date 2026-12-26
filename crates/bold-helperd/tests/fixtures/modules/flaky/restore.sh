#!/bin/sh
# Fixture module flaky: restore (to the snapshot, not to the pre-BoldOS value).
# Usage: restore.sh --preset P --snapshot FILE [--state FILE]
. "$(dirname "$0")/../lib/fake.sh"
fake_restore flaky 10 "$@"
