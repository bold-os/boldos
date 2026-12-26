#!/bin/sh
# tests/test-mac-check.sh: the lean check of scripts/test-mac/check.sh (the owner's test-Mac checklist).
# --dry-run prints a plan with every item and runs nothing: no boldos, no sudo (both are fakes here that leave a
# mark when called). The script's names equal scripts/release/pkg/names.sh. The real checks need an installed
# BoldOS and root: the owner runs them on the test Mac (docs/pkg-vm-test.md, "The test-Mac checklist").
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHECK="$ROOT/scripts/test-mac/check.sh"
T=$(mktemp -d "${TMPDIR:-/tmp}/boldos-checktest.XXXXXX")
trap 'rm -rf "$T"' EXIT
fail=0
bad() { fail=1; echo "test-mac-check: FAIL - $1"; }

mkdir -p "$T/bin"
for f in sudo boldos launchctl pkgutil; do
  printf '#!/bin/sh\ntouch "%s/called-%s"\nexit 1\n' "$T" "$f" > "$T/bin/$f"
  chmod +x "$T/bin/$f"
done

out=$(PATH="$T/bin:$PATH" BOLDOS="$T/bin/boldos" sh "$CHECK" --dry-run --pkg /nonexistent.pkg 2>&1)
rc=$?
[ "$rc" = 0 ] || bad "--dry-run exit $rc"
for item in "0 helper" "1 namespace" "2 security" "3 downgrade" "4 spotlight" "5 sim" "6 overload" "7 room" \
  "8 plugin" "9 verify" "10 macos" "11 backup" "cleanup"; do
  printf '%s\n' "$out" | grep -q "^$item " || bad "the plan has no '$item' line"
done
for f in "$T"/called-*; do
  [ -e "$f" ] && bad "--dry-run ran $(basename "$f" | sed 's/^called-//')"
done
sh "$CHECK" --bogus >/dev/null 2>&1
[ $? = 64 ] || bad "an unknown option is not exit 64"

# The names: each assignment in check.sh equals the one in names.sh.
# shellcheck source=/dev/null
. "$ROOT/scripts/release/pkg/names.sh"
for v in NAMESPACE OLD_NAMESPACE LABELS RLIB RAS RDATA RRUN SOCKET RCLI; do
  want=$(eval "printf '%s' \"\$$v\"")
  got=$(sed -n "s/^$v=//p" "$CHECK" | head -1 | sed 's/^"\(.*\)"$/\1/')
  [ "$got" = "$want" ] || bad "check.sh $v='$got', names.sh '$want'"
done

# A case inside $( ) must write each pattern as (pattern). macOS /bin/sh (bash 3.2) ends the command substitution at
# the first pattern's ")", at run time only: `sh -n` and `bash --posix -n` both pass the broken form.
sh -n "$CHECK" || bad "sh -n check.sh"
/bin/bash --posix -n "$CHECK" 2>/dev/null || bad "bash --posix -n check.sh"
# Prints each $(case ... in PATTERN) whose first pattern has no "(" (one line, or "$(" then "case" on the next).
bare_case() {
  for f in "$@"; do
    awk -v F="$f" '
      /\$\([[:space:]]*case[[:space:]].*[[:space:]]in[[:space:]]+[^([:space:]]/ { print F ":" NR; next }
      prev && /^[[:space:]]*case[[:space:]]/ { print F ":" NR }
      { prev = /\$\([[:space:]]*$/ }' "$f"
  done
}
printf '%s\n' 'x="$(case "$a" in *b*) echo y ;; *) echo n ;; esac)"' > "$T/bare.sh"
[ -n "$(bare_case "$T/bare.sh")" ] || bad "the bare-case guard does not see the bash 3.2 form (negative control)"
printf '%s\n' 'x="$(case "$a" in (*b*) echo y ;; (*) echo n ;; esac)"' > "$T/paren.sh"
[ -z "$(bare_case "$T/paren.sh")" ] || bad "the bare-case guard flags the (pattern) form"
hits=$(grep -rlI 'case' "$ROOT/scripts" "$ROOT/modules" | while IFS= read -r f; do bare_case "$f"; done)
[ -z "$hits" ] || bad "a \$(case without (pattern), which macOS /bin/sh cannot run: $hits"

if [ "$fail" = 0 ]; then echo "test-mac-check: ok"; else exit 1; fi
