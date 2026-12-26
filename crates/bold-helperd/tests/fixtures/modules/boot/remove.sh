#!/bin/sh
# Fixture module boot: remove (restore the prior value).
. "$(dirname "$0")/../lib/fake.sh"
fake_remove boot
