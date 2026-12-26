#!/bin/sh
# Fixture module flaky: remove (restore the prior value).
. "$(dirname "$0")/../lib/fake.sh"
fake_remove flaky
