#!/bin/bash
# intel-measure.sh: is this tree good as Intel code with macOS 12 as the floor? Tests run under Rosetta on an Apple
# silicon Mac, so this proves the Intel half only: no Intel kernel and no macOS 12 (docs/parts/intel.md). It installs
# rustup's x86_64 target and changes nothing else. Run it off the dev Mac: bin/worker -- bash scripts/spikes/intel-measure.sh
set -u
export PATH=$HOME/.cargo/bin:$PATH MACOSX_DEPLOYMENT_TARGET=12.0
T=x86_64-apple-darwin
W=$(mktemp -d) && trap 'rm -rf "$W"' EXIT
rustup target add $T > "$W/target" 2>&1 || { cat "$W/target"; exit 69; }
swift_one() { swift build -c release --arch x86_64 --package-path "$1" --scratch-path "$W/sw-$(basename "$1")" > "$W/sw.$(basename "$1")" 2>&1; echo "swift $1: rc $?"; grep -E "error:" "$W/sw.$(basename "$1")" | head -5
  find "$W/sw-$(basename "$1")" -path '*release*' -type f -perm +111 -name 'bold-*' ! -name '*.o' -exec file -b {} \; | sort -u | head -2; }
( swift_one vendor/mdexclude; swift_one tools/bold-power; swift_one tools/bold-prompt ) > "$W/swift" 2>&1 & a=$!
cargo test --offline --locked --target $T --workspace --exclude bold-fuzz --no-fail-fast > "$W/t" 2>&1; rc=$?
wait $a; cat "$W/swift"
echo "== cargo test: rc $rc"
grep -oE "^test result: [a-zA-Z]+\. [0-9]+ passed; [0-9]+ failed" "$W/t" | awk '{p+=$4; f+=$6} END{print p " passed, " f " failed"}'
grep -E "^test .*FAILED|^error(\[|:)" "$W/t" | sort -u | head -80
grep -A5 "panicked at" "$W/t" | cut -c1-240 | head -160
exit $rc
