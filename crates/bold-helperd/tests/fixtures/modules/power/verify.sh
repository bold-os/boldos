#!/bin/sh
# Fixture module power: verify.
. "$(dirname "$0")/../lib/fake.sh"
fake_verify power state 0 10
