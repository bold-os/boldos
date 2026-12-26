#!/bin/sh
# Fixture root-tree module rootrow: capture. Usage: capture.sh --preset P --out FILE
. "$(dirname "$0")/../../modules/lib/fake.sh"
fake_capture rootrow "$@"
