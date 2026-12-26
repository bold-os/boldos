#!/bin/sh
# Fixture lockout module remote: capture. Usage: capture.sh --preset P --out FILE
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_capture remote "$@"
