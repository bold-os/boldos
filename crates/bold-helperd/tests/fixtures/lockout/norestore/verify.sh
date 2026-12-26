#!/bin/sh
# Fixture lockout module norestore: verify.
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_verify norestore state key on
