#!/bin/sh
# Fixture module flaky: apply. Writes only under $BOLD_STATE/fake.
. "$(dirname "$0")/../lib/fake.sh"
fake_apply flaky 10 7 "$@"
