#!/bin/sh
# Fixture module flaky: capture (its own state, before a change). Usage: capture.sh --preset P --out FILE
. "$(dirname "$0")/../lib/fake.sh"
fake_capture flaky "$@"
