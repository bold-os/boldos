#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the vm module (modules/vm). A fake boldos sits in a fake root. The checks themselves are tested in
# crates/bold-proto/src/vmengine.rs and crates/boldos-cli/tests/vm.rs.
# Run: sh tests/modules-vm.sh
set -u
. "$(dirname "$0")/lib.sh"
mkdir -p "$tmp/state"
run() { c=$1; shift; BOLD_STATE=$tmp/state BOLD_TEST_ROOTFS=$tmp/root sh "$root/modules/vm/$c.sh" "$@" 2>/dev/null; }

o=$(run verify --preset server); rc=$?
[ $rc = 0 ] && case "$o" in *'"check":"engines","want":"info","got":"unknown","ok":true'*) true ;; *) false ;; esac
expect "verify with no boldos is one info line" $?
mkdir -p "$tmp/root/Library/BoldOS/bin"
printf '#!/bin/sh\necho "ran $*"\n' > "$tmp/root/Library/BoldOS/bin/boldos"; chmod +x "$tmp/root/Library/BoldOS/bin/boldos"
[ "$(run verify --preset personal)" = "ran vm check" ]; expect "verify runs boldos vm check" $?
summary
