#!/bin/bash
# pkg-look.sh: build one unsigned package and say what is in it. BOLD_ARCH and BOLD_LAB_MIN_MACOS choose the kind (docs/parts/intel.md).
set -u
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-6}" BOLD_VERSION="${BOLD_VERSION:-0.4.901}"
rm -f dist/BoldOS-*-unsigned.pkg
L=$(mktemp); sh scripts/release/build-pkg > "$L" 2>&1 || { tail -20 "$L"; exit 1; }
grep -E "check-min-macos|for .* macOS" "$L"
W=$(mktemp -d) && trap 'rm -rf "$W" "$L"' EXIT
P=$(ls dist/BoldOS-*-unsigned.pkg); ls -l "$P"
pkgutil --expand-full "$P" "$W/x" || exit 1
R=$(ls -d "$W"/x/*/Payload/Library/BoldOS/releases/*)
grep -E '^(PKG_ARCH|MIN_MACOS_MAJOR)=' "$R/libexec/names.sh"
grep -oE 'hostArchitectures="[^"]*"|BoldOS needs macOS[^<]*silicon.|BoldOS needs macOS[^<]*processor.' "$W/x/Distribution"
find "$R" -type f -perm +111 -exec file {} + | grep Mach-O | sed 's/.*executable //' | sort | uniq -c
find "$R" -type f -perm +111 -exec otool -l {} + 2>/dev/null | awk '/minos/{print "minos " $2}' | sort | uniq -c
"$R/bin/boldos" version 2>&1 | head -2
