#!/bin/sh
# Fixture module boot: verify.
. "$(dirname "$0")/../lib/fake.sh"
fake_verify boot state on off
