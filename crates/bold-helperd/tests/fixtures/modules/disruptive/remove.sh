#!/bin/sh
# Fixture module disruptive: remove (restore the prior value).
. "$(dirname "$0")/../lib/fake.sh"
fake_remove disruptive
