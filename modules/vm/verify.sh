#!/bin/sh
# vm: verify. Every line is info. `boldos vm check` reads the engines' settings files (crates/boldos-cli/src/vm_engines.rs);
# it runs no orb or colima command, so it never starts a VM.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
bin="$(rootfs)/Library/BoldOS/bin/boldos"
if [ -x "$bin" ]; then exec "$bin" vm check; fi
emit_info vm engines unknown "boldos is not installed at $bin"
finish
