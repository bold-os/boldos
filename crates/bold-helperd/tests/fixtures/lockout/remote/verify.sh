#!/bin/sh
# Fixture lockout module remote: verify.
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_verify remote state key on
