#!/bin/sh
# Fixture module power: remove (restore the prior value).
. "$(dirname "$0")/../lib/fake.sh"
fake_remove power
