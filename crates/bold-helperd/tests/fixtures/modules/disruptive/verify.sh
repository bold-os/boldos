#!/bin/sh
# Fixture module disruptive: verify.
. "$(dirname "$0")/../lib/fake.sh"
fake_verify disruptive state on on
