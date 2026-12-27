#!/bin/sh
# check-min-macos.sh <major> <dir or program>...: every Mach-O file must start and run on macOS <major>.0.
#   1. Its minimum version is <major>.0 or lower.
#   2. Every symbol it takes from the system is in the SDK of macOS <major>. The compiler accepts a newer function as a
#      weak symbol: the program starts and then calls address 0.
# build-pkg runs it on the whole payload with the floor the Installer states (names.sh); scripts/ci.sh on the programs it
# builds. The releases up to 0.1.91 had an s6 that needs macOS 27 (_pipe2) in a pkg for macOS 26.
#
# The linker is the judge of 2: one trial link of all names against that SDK, which is in the Command Line Tools or an
# Xcode. With no such SDK this fails: a check that did not run is not a pass. An SDK of <major>.5 also has what came in
# <major>.1 to .5, so the lowest <major>.x SDK here is used. Not seen: a function looked up by name (dlsym).
# CHECK_ARCH=x86_64: the programs are Intel ones. Apple's tools of today carry no SDK of macOS 12 to 14, so for a floor
# below 15 the oldest SDK here is the judge, and the answer says so: what only an older macOS lacks shows there alone
# (docs/parts/intel.md, the macOS 12 VM).
# Exit: 0 all fit, 1 a program does not fit, 64 usage, 69 no SDK or no program.
set -u
me=check-min-macos
[ $# -ge 2 ] || { echo "usage: $me.sh <major> <dir or program>..." >&2; exit 64; }
major=$1; shift
case $major in ''|*[!0-9]*) echo "$me: '$major' is not a macOS major version" >&2; exit 64 ;; esac
for p in "$@"; do [ -e "$p" ] || { echo "$me: no $p" >&2; exit 69; }; done
W=$(mktemp -d) || exit 69
trap 'rm -rf "$W"' EXIT

# Every file, not only those with an x bit: a dylib needs none to be loaded.
find "$@" -type f -print0 | xargs -0 file | sed -n 's/^\(.*\): *Mach-O .*/\1/p' | sed 's/ (for architecture [a-z0-9_]*)$//' | sort -u > "$W/files"
[ -s "$W/files" ] || { echo "$me: no program in $*" >&2; exit 69; }
n=$(wc -l < "$W/files" | tr -d ' ')
all() { tr '\n' '\0' < "$W/files" | xargs -0 "$@"; }
bad=0

# 1. The minimum version of each program, for each architecture. A program that states none is refused too.
all otool -l | awk -v floor="$major" -v me="$me" '
  function done() { if (f != "" && !seen) { print me ": " f " states no minimum macOS"; } }
  /^[^ \t].*:$/ { done(); f = substr($0, 1, length($0) - 1); seen = 0; next }
  $1 == "cmd" { cmd = $2 }
  (cmd == "LC_BUILD_VERSION" && $1 == "minos") || (cmd == "LC_VERSION_MIN_MACOSX" && $1 == "version") {
    seen = 1; split($2, v, ".")
    if (v[1] + 0 > floor + 0 || (v[1] + 0 == floor + 0 && (v[2] + 0 > 0 || v[3] + 0 > 0)))
      print me ": " f " needs macOS " $2 ", the floor is " floor ".0" }
  END { done() }' > "$W/versions"
if [ -s "$W/versions" ]; then cat "$W/versions" >&2; bad=1; fi
# "<symbol> <file>" for each symbol from a library, and the libraries.
all nm -A -um 2>/dev/null | sed -n 's/^\(.*\): .*external \([^ ]*\) (.*/\2 \1/p' | sort -u > "$W/symbols"
all otool -L | awk '/^\t/{print $1}' > "$W/libs"
[ -s "$W/symbols" ] || { echo "$me: no symbol read from $n programs" >&2; exit 69; }

# 2. The symbols, against the SDK.
sdk=$(ls -d /Library/Developer/CommandLineTools/SDKs/MacOSX"$major"*.sdk \
  /Applications/Xcode*.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX"$major"*.sdk 2>/dev/null |
  while IFS= read -r d; do
    v=$(plutil -extract Version raw "$d/SDKSettings.plist" 2>/dev/null) && [ "${v%%.*}" = "$major" ] && printf '%s %s\n' "$v" "$d"
  done | sort -V | head -1 | cut -d' ' -f2-)
if [ -z "$sdk" ] && [ "$major" -lt 15 ]; then
  sdk=$(ls -d /Library/Developer/CommandLineTools/SDKs/MacOSX1[0-9].*.sdk /Library/Developer/CommandLineTools/SDKs/MacOSX2[0-9].*.sdk 2>/dev/null | sort -V | head -1)
  [ -z "$sdk" ] || echo "$me: no macOS $major SDK: judged by $(basename "$sdk"), so only macOS $major itself shows what it lacks" >&2
fi
[ -n "$sdk" ] || { echo "$me: no macOS $major SDK on this Mac: the symbols cannot be checked (install the Command Line Tools)" >&2; exit 69; }
sort -u "$W/libs" | while IFS= read -r l; do
  case $l in
    /usr/lib/*.dylib) t=$sdk${l%.dylib}.tbd ;;
    /System/*) t=$sdk$l.tbd ;;
    *) echo "$l" >> "$W/nolib"; continue ;;
  esac
  if [ -e "$t" ]; then printf '"%s"\n' "$t" >> "$W/args"; else echo "$l" >> "$W/nolib"; fi
done
if [ -s "$W/nolib" ]; then sed "s/^/$me: not a library of macOS $major: /" "$W/nolib" >&2; bad=1; fi
cut -d' ' -f1 "$W/symbols" | sort -u | sed 's/.*/"-Wl,-u,&"/' >> "$W/args"
printf 'int bold_check_min_macos;\n' > "$W/e.c"
if ! xcrun clang -arch "${CHECK_ARCH:-arm64}" -isysroot "$sdk" "-mmacosx-version-min=$major.0" -dynamiclib -o "$W/e.dylib" "$W/e.c" "@$W/args" > "$W/ld" 2>&1; then
  sed -n 's/^  "\([^"]*\)", referenced from:.*/\1/p' "$W/ld" | sort -u > "$W/missing"
  [ -s "$W/missing" ] || { echo "$me: the trial link failed:" >&2; head -20 "$W/ld" >&2; exit 69; }
  while IFS= read -r s; do
    awk -v s="$s" '$1==s {sub(/^[^ ]* /, ""); print}' "$W/symbols" | sed "s/\$/ uses $s, which macOS $major does not have/;s/^/$me: /" >&2
  done < "$W/missing"
  bad=1
fi
[ $bad = 0 ] || exit 1
echo "$me: $n programs fit macOS $major.0 ($(cut -d' ' -f1 "$W/symbols" | sort -u | wc -l | tr -d ' ') system symbols, checked against the macOS $(plutil -extract Version raw "$sdk/SDKSettings.plist") SDK)"
