#!/bin/sh
# scripts/rust-safety.sh: the unsafe-code gate. One crate may hold unsafe code, `crates/bold-sys` (allow in src/lib.rs:
# the audited calls, moved out of boldos/src/sys.rs on 2026-12-12 and 2026-12-20). Every other workspace member,
# `boldos` included since 2026-12-20, forbids it. Needs no cargo and no network.
#
#   scripts/rust-safety.sh            check (exit 0 = ok, 1 = a rule is broken)
#   scripts/rust-safety.sh --count    print the current counts in the list's format
#
# The rules:
#   1. The crate's Cargo.toml sets `unsafe_code = "deny"` under [lints.rust].
#   2. Exactly one allow/expect/warn of unsafe_code exists in the crate (an attribute may span lines), in its allow
#      file. Every .rs file under the crate's src is scanned, subdirectories too.
#   3. The sites counted below (TOKENS, not lines: two on one line count twice) match the crate's unsafe-sites.txt. A count may only go DOWN: a higher
#      count, or a new file, fails. A lower count also fails until the list is lowered to match, so
#      the list always states what is in the tree. Never raise a number to make this pass: a call
#      with no safe wrapper is a decision for the maintainer (docs/rust-quality.md).
#
# What is counted, per source file (// comments are dropped, whitespace and newlines are folded, so a
# token split over lines counts):
#   unsafe-block   the keyword `unsafe` before a block, fn, impl, trait, extern or attribute paren
#   extern-decl    a foreign function declared inside an `extern "C" { }` block
#   extern-fn      a Rust function with the C ABI (`extern "C" fn name`): a signal handler
#
#   4. Every other workspace member (the root Cargo.toml `members`) sets `unsafe_code = "forbid"`, so the compiler rejects
#      any unsafe token and any unsafe_code allow in it. Run only in the default mode, not under RUST_SAFETY_CRATE.
#   5. The list's total is at most WORKSPACE_MAX: a second key, so raising a line in the list alone does not pass.
#      Run only in the default mode.
#
# RUST_SAFETY_CRATE points the script at one other crate dir, with its allow file RUST_SAFETY_ALLOW (default
# src/sys.rs, the self-test fixture's layout; no real crate uses it); tests/rust-safety-selftest.sh does.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# 36 on 2026-12-12 (boldos 15 blocks + 19 decls + 2 extern fns before the bold-sys move; the same 36 after it).
# 37 on 2026-12-12: one new block, the mlock call in crates/bold-sys `lock_range` (the owner approved exactly this site,
# for the lifeboat's memory lock; docs/rust-quality.md). No new extern declaration.
# 43 on 2026-12-13: the lifeboat's thermal sensor, 3 blocks + 3 extern declarations in crates/bold-sys (notify_register_check,
# notify_check, notify_get_state; the owner: "ffi approved", for this sensor and the zone map sensor).
# 45 on 2026-12-13: the zone map sensor, 1 block + 1 declaration (memorystatus_control; the same approval).
# 47 on 2026-12-13: the lifeboat's demotions, 1 block + 1 declaration (setpriority with PRIO_DARWIN_PROCESS, in
# crates/bold-sys `set_background`). The owner approved this one call ("45 -> 46"); the gate counts the call's block and
# its declaration as two sites, as it did for memorystatus_control (one approved call, 43 -> 45).
# 55 on 2026-12-18: the CPU ledger, 4 blocks + 4 declarations in crates/bold-sys (proc_listcoalitions,
# coalition_info_resource_usage, mach_host_self, host_statistics). The owner: "ffi approved, start the BoldOS lane"; the
# request named the two coalition calls, and the host-ticks pair is counted under it (flagged in docs/decisions.md).
# 43 on 2026-12-20: boldos 30 -> 18 (the ready helper is spawned, not forked; fds move through rustix and nix).
# 35 on 2026-12-20: boldos 18 -> 0 (its calls moved to crates/bold-sys; posix_spawn and signal(3) through nix, one
# handler for three signals). bold-sys 25 -> 35 is the only list.
# 36 on 2026-12-21: one block, setgroups(2) with one group in crates/bold-sys `set_groups_only`, for the drop of an apps
# row to its pool user (the owner: "Yes fine in bold-sys"). The declaration is libc's, through nix: no new declaration.
WORKSPACE_MAX=36
# The self-test lowers it (never raises it) to prove rule 5 fires.
if [ -n "${RUST_SAFETY_LOWER_MAX:-}" ] && [ "$RUST_SAFETY_LOWER_MAX" -lt "$WORKSPACE_MAX" ]; then WORKSPACE_MAX=$RUST_SAFETY_LOWER_MAX; fi
TMP="$(mktemp "${TMPDIR:-/tmp}/rust-safety.XXXXXX")" || exit 1
trap 'rm -f "$TMP"' EXIT

rs_files() { (cd "$CRATE" && find src -name '*.rs' | sort); }
# Every function below reads CRATE (the crate dir) and ALLOW (its allow file, relative to the crate).

# fold <file>: the file as one line: // comments dropped, runs of whitespace folded to one space.
FOLD='{ sub(/\/\/.*/, ""); buf = buf $0 " " } END { gsub(/[ \t]+/, " ", buf) }'

count() {
  rs_files | while read -r f; do
    awk -v name="$f" "$FOLD"'
      function tally(re, s,   n) { n = 0; while (match(s, re)) { n++; s = substr(s, RSTART + RLENGTH) } return n }
      END {
        blocks = tally("(^|[^[:alnum:]_])unsafe ?(\\{|fn|impl|trait|extern|\\()", buf)
        fns = tally("extern \"C\" fn [[:alnum:]_]+", buf)
        decls = 0; s = buf
        while (match(s, /extern "C" ?\{[^}]*\}/)) { st = RSTART; ln = RLENGTH; decls += tally("fn [[:alnum:]_]+", substr(s, st, ln)); s = substr(s, st + ln) }
        if (blocks) print name, "unsafe-block", blocks
        if (decls) print name, "extern-decl", decls
        if (fns) print name, "extern-fn", fns
      }' "$CRATE/$f"
  done
}

# lint_allows: "<file> <n>" for each file with an allow/expect/warn of unsafe_code (also inside cfg_attr).
lint_allows() {
  rs_files | while read -r f; do
    awk -v name="$f" "$FOLD"'
      END { n = 0; s = buf; while (match(s, /(allow|expect|warn) ?\([^)]*unsafe_code/)) { n++; s = substr(s, RSTART + RLENGTH) } if (n) print name, n }' "$CRATE/$f"
  done
}

fail=0
say() { echo "rust-safety: $*" >&2; fail=1; }

# check_crate <dir> <allow file>: rules 1-3 for one crate.
check_crate() {
  CRATE="$1"; ALLOW="$2"; LIST="$CRATE/unsafe-sites.txt"; rel="${CRATE#"$ROOT"/}"
  awk '/^\[/ { in_l = ($0 ~ /^\[lints\.rust\][[:space:]]*$/) } in_l && /^unsafe_code[[:space:]]*=[[:space:]]*"deny"[[:space:]]*(#.*)?$/ { found = 1 } END { exit !found }' "$CRATE/Cargo.toml" \
    || say "$rel/Cargo.toml does not set unsafe_code = \"deny\" under [lints.rust]"

  allows="$(lint_allows)"
  if [ "$allows" != "$ALLOW 1" ]; then
    say "$rel: want exactly one allow/expect/warn of unsafe_code, in $ALLOW (file, count); found:"
    printf '%s\n' "$allows" >&2
  fi

  [ -f "$LIST" ] || { say "no $LIST"; return; }
  want="$(grep -Ev '^[[:space:]]*(#|$)' "$LIST" | sort)"
  have="$(count | sort)"
  if [ "$want" != "$have" ]; then
    say "the unsafe sites differ from $rel/unsafe-sites.txt (left = the list, right = the tree):"
    # Not a pipe: a `while` at the end of a pipe runs in a subshell and its `fail=1` would be lost.
    printf '%s\n' "$have" > "$TMP"
    while read -r file kind n; do
      [ -n "$file" ] || continue
      w="$(printf '%s\n' "$want" | awk -v f="$file" -v k="$kind" '$1 == f && $2 == k { print $3 }')"
      if [ -z "$w" ]; then
        echo "  NEW     $file $kind $n (not allowed: ask the maintainer)" >&2
      elif [ "$n" -gt "$w" ]; then
        echo "  GREW    $file $kind $w -> $n (not allowed: ask the maintainer)" >&2
      elif [ "$n" -lt "$w" ]; then
        echo "  SHRANK  $file $kind $w -> $n (good: lower the number in the list)" >&2
      fi
    done < "$TMP"
    fail=1
    printf '%s\n' "$want" | while read -r file kind n; do
      [ -n "$file" ] || continue
      printf '%s\n' "$have" | awk -v f="$file" -v k="$kind" '$1 == f && $2 == k { found = 1 } END { exit !found }' \
        || echo "  GONE    $file $kind (good: delete the line from the list)" >&2
    done
  fi
}

if [ -n "${RUST_SAFETY_CRATE:-}" ]; then
  if [ "${1:-}" = "--count" ]; then CRATE="$RUST_SAFETY_CRATE"; ALLOW="${RUST_SAFETY_ALLOW:-src/sys.rs}"; count; exit 0; fi
  check_crate "$RUST_SAFETY_CRATE" "${RUST_SAFETY_ALLOW:-src/sys.rs}"
  [ "$fail" = 0 ] && echo "rust-safety: ok ($(count | awk '{ s += $3 } END { print s + 0 }') sites, all listed)"
  exit "$fail"
fi

if [ "${1:-}" = "--count" ]; then
  CRATE="$ROOT/crates/bold-sys"; ALLOW=src/lib.rs; echo "# crates/bold-sys"; count
  exit 0
fi

check_crate "$ROOT/crates/bold-sys" src/lib.rs

# Rule 4: every other crate sets `unsafe_code = "forbid"`. The compiler then rejects any `unsafe` and
# any `allow(unsafe_code)` in them, so no token scan is needed. Checked: the root Cargo.toml `members` (single or
# double quoted; so boldos, outside crates/, is covered) and every crates/* dir (a path dependency there is a member
# without being listed).
members="$(awk '/^members[[:space:]]*=/ { in_m = 1 } in_m { sub(/#.*/, ""); while (match($0, /"[^"]+"|\x27[^\x27]+\x27/)) { print substr($0, RSTART + 1, RLENGTH - 2); $0 = substr($0, RSTART + RLENGTH) } } in_m && /\]/ { exit }' "$ROOT/Cargo.toml")"
[ -n "$members" ] || say "no workspace members found in $ROOT/Cargo.toml"
dirs="$(for d in "$ROOT"/crates/*/; do [ -f "$d/Cargo.toml" ] && printf 'crates/%s\n' "$(basename "$d")"; done)"
for name in $(printf '%s\n%s\n' "$members" "$dirs" | sort -u); do
  [ "$name" = crates/bold-sys ] && continue
  toml="$ROOT/$name/Cargo.toml"
  [ -f "$toml" ] || { say "no $name/Cargo.toml"; continue; }
  awk '/^\[/ { in_l = ($0 ~ /^\[lints\.rust\][[:space:]]*$/) } in_l && /^unsafe_code[[:space:]]*=[[:space:]]*"forbid"[[:space:]]*(#.*)?$/ { found = 1 } END { exit !found }' "$toml" \
    || say "$name/Cargo.toml does not set unsafe_code = \"forbid\" under [lints.rust]"
done

# Rule 5: the list's total.
total="$(grep -Ev '^[[:space:]]*(#|$)' "$ROOT/crates/bold-sys/unsafe-sites.txt" 2>/dev/null | awk '{ s += $3 } END { print s + 0 }')"
[ "$total" -le "$WORKSPACE_MAX" ] || say "the workspace lists $total unsafe sites, over WORKSPACE_MAX=$WORKSPACE_MAX (a new site is a decision for the maintainer)"

[ "$fail" = 0 ] && echo "rust-safety: ok ($total sites in the workspace, all listed; at most $WORKSPACE_MAX)"
exit "$fail"
