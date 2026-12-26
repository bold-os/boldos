#!/bin/sh
# tests/rust-safety-selftest.sh: proves scripts/rust-safety.sh catches each known bypass.
# It builds a tiny fixture crate in a temp dir (RUST_SAFETY_CRATE), checks the clean fixture passes,
# then breaks it one way at a time and requires a non-zero exit. Needs no cargo and no network.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
GATE="$ROOT/scripts/rust-safety.sh"
W="$(mktemp -d "${TMPDIR:-/tmp}/rust-safety-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$W"' EXIT
pass=0; fail=0

fixture() {
  rm -rf "$W/c"; mkdir -p "$W/c/src/sub"
  printf '[package]\nname = "x"\n\n[lints.rust]\nunsafe_code = "deny"\n' > "$W/c/Cargo.toml"
  printf '#![allow(unsafe_code)]\nfn a() { unsafe { f() } }\n' > "$W/c/src/sys.rs"
  printf 'fn main() {}\n' > "$W/c/src/main.rs"
  printf 'src/sys.rs unsafe-block 1\n' > "$W/c/unsafe-sites.txt"
}
gate() { RUST_SAFETY_CRATE="$W/c" sh "$GATE" >"$W/out" 2>&1; }
want_ok() {
  if gate; then pass=$((pass + 1)); echo "  PASS $1"; else fail=$((fail + 1)); echo "  FAIL $1 (the gate refused)"; cat "$W/out"; fi
}
want_refused() {
  if gate; then fail=$((fail + 1)); echo "  FAIL $1 (the gate let it through)"; else pass=$((pass + 1)); echo "  PASS $1"; fi
}

fixture; want_ok "clean fixture passes"

fixture; printf '#![allow(unsafe_code)]\nfn b() { unsafe { g() } }\n' > "$W/c/src/sub/m.rs"
want_refused "allow(unsafe_code) in a subdirectory module"
fixture; printf '#![expect(unsafe_code)]\n' > "$W/c/src/sub/m.rs"
want_refused "expect(unsafe_code) in a subdirectory module"
fixture; printf '#![warn(unsafe_code)]\n' > "$W/c/src/main.rs"
want_refused "warn(unsafe_code) outside sys.rs"
fixture; printf '#![allow(\n    unsafe_code\n)]\n' > "$W/c/src/main.rs"
want_refused "an allow split over lines"
fixture; printf '#![cfg_attr(test, allow(unsafe_code))]\n' > "$W/c/src/main.rs"
want_refused "allow inside cfg_attr"
fixture; printf '#![allow(unsafe_code)]\n#![expect(unsafe_code)]\nfn a() { unsafe { f() } }\n' > "$W/c/src/sys.rs"
want_refused "a second allow in sys.rs"
fixture; printf 'fn b() { unsafe { g() } }\n' > "$W/c/src/sub/m.rs"
want_refused "a new unsafe block in a subdirectory module (not listed)"
fixture; printf '#![allow(unsafe_code)]\nfn a() { unsafe { f() }; unsafe { g() } }\n' > "$W/c/src/sys.rs"
want_refused "a second unsafe on a line that already has one"
fixture; printf '#![allow(unsafe_code)]\nfn a() {\n    unsafe\n    {\n        f()\n    }\n    unsafe\n    { g() }\n}\n' > "$W/c/src/sys.rs"
want_refused "unsafe with the brace on the next line"
fixture; printf '#![allow(unsafe_code)]\nunsafe fn a() {}\nfn b() { unsafe { f() } }\n' > "$W/c/src/sys.rs"
want_refused "an unsafe fn added to sys.rs"
fixture; printf 'extern "C" {\n    fn one();\n    fn two();\n}\nextern "C" fn handler(s: i32) {}\n' > "$W/c/src/sub/m.rs"
want_refused "extern declarations in a subdirectory module"
fixture; printf '[package]\nname = "x"\n\n[lints.rust]\nunsafe_code = "warn"\n' > "$W/c/Cargo.toml"
want_refused "Cargo.toml lowers unsafe_code to warn"
fixture; printf '[package]\nname = "x"\n\n[lints.clippy]\nunsafe_code = "deny"\n' > "$W/c/Cargo.toml"
want_refused "unsafe_code = deny under the wrong table"
fixture; printf '[package]\nname = "x"\n# unsafe_code = "deny"\n' > "$W/c/Cargo.toml"
want_refused "unsafe_code = deny only in a comment"
fixture; printf '// unsafe { not code }\nfn c() {}\n' > "$W/c/src/sub/m.rs"
want_ok "a commented-out unsafe is not counted"
fixture; printf '' > "$W/c/unsafe-sites.txt"
want_refused "a site missing from the list"

# The allowed crate keeps its allow in src/lib.rs (crates/bold-sys), not the fixture's src/sys.rs.
fixture; mv "$W/c/src/sys.rs" "$W/c/src/lib.rs"; printf 'src/lib.rs unsafe-block 1\n' > "$W/c/unsafe-sites.txt"
if RUST_SAFETY_CRATE="$W/c" RUST_SAFETY_ALLOW=src/lib.rs sh "$GATE" >"$W/out" 2>&1; then pass=$((pass + 1)); echo "  PASS allow file src/lib.rs"; else fail=$((fail + 1)); echo "  FAIL allow file src/lib.rs"; cat "$W/out"; fi
want_refused "the same crate checked against src/sys.rs"

# Rule 5 on the real tree: the workspace total passes at its maximum and fails one below it.
if sh "$GATE" >"$W/out" 2>&1; then pass=$((pass + 1)); echo "  PASS the real workspace passes"; else fail=$((fail + 1)); echo "  FAIL the real workspace"; cat "$W/out"; fi
MAX=$(sed -n "s/^WORKSPACE_MAX=//p" "$GATE")
if RUST_SAFETY_LOWER_MAX=$((MAX - 1)) sh "$GATE" >"$W/out" 2>&1; then fail=$((fail + 1)); echo "  FAIL a total over the maximum was let through"; else pass=$((pass + 1)); echo "  PASS a total over the maximum is refused"; fi

# Rule 4 on a copy of the real tree (its Cargo.toml files, and bold-sys whole): a crate that does not forbid unsafe
# code is refused, whether it is a listed member outside crates/ (boldos), single-quoted, or an unlisted crates/ dir.
R="$W/root"
rule4_tree() {
  rm -rf "$R"; mkdir -p "$R/scripts"; cp "$GATE" "$R/scripts/"; cp "$ROOT/Cargo.toml" "$R/"
  for t in "$ROOT"/boldos/Cargo.toml "$ROOT"/crates/*/Cargo.toml; do
    d="${t%/Cargo.toml}"; d="${d#"$ROOT"/}"; mkdir -p "$R/$d"; cp "$t" "$R/$d/"
  done
  cp -R "$ROOT/crates/bold-sys/src" "$ROOT/crates/bold-sys/unsafe-sites.txt" "$R/crates/bold-sys/"
}
rule4() { sh "$R/scripts/rust-safety.sh" >"$W/out" 2>&1; }
deny() { sed -i.bak 's/^unsafe_code = "forbid"/unsafe_code = "deny"/' "$1" && rm -f "$1.bak"; }
rule4_tree
if rule4; then pass=$((pass + 1)); echo "  PASS rule 4: the copied tree passes"; else fail=$((fail + 1)); echo "  FAIL rule 4: the copied tree"; cat "$W/out"; fi
rule4_tree; deny "$R/boldos/Cargo.toml"
if rule4; then fail=$((fail + 1)); echo "  FAIL rule 4: boldos with deny was let through"; else pass=$((pass + 1)); echo "  PASS rule 4: boldos with deny is refused"; fi
rule4_tree; deny "$R/boldos/Cargo.toml"; sed -i.bak "s/\"boldos\",/'boldos',/" "$R/Cargo.toml" && rm -f "$R/Cargo.toml.bak"
if rule4; then fail=$((fail + 1)); echo "  FAIL rule 4: a single-quoted member was skipped"; else pass=$((pass + 1)); echo "  PASS rule 4: a single-quoted member is checked"; fi
rule4_tree; mkdir -p "$R/crates/bold-new"; printf '[package]\nname = "bold-new"\n' > "$R/crates/bold-new/Cargo.toml"
if rule4; then fail=$((fail + 1)); echo "  FAIL rule 4: an unlisted crates/ dir was skipped"; else pass=$((pass + 1)); echo "  PASS rule 4: an unlisted crates/ dir is checked"; fi

echo "rust-safety-selftest: $pass passed, $fail failed"
[ "$fail" = 0 ]
