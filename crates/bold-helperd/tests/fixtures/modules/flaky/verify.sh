#!/bin/sh
# Fixture module flaky: verify.
. "$(dirname "$0")/../lib/fake.sh"
fake_verify flaky state 0 10
