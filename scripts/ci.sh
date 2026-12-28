#!/bin/sh
# scripts/ci.sh: the checks that must pass before a commit lands. There is no hosted CI yet; run this.
#
#   scripts/ci.sh
#
# Start a full gate from a tmux session on the box, never from a plain `ssh host 'sh scripts/ci.sh'`. On 2026-12-21 two
# gates of one good tree failed only because of the ssh start: its open-file limit is 256 (bold-helperd's tests/guard.rs
# needs more; this script now raises it). The other cause, in a bold-sys test, is fixed.
#
# Steps: format check, clippy with warnings denied, the whole test suite (it runs
# `schema --check docs/schemas`), a short fuzz run (crates/bold-fuzz), the Swift tests of vendor/mdexclude and tools/bold-power
# (when a Swift toolchain is here), the manifest check, the unsafe-code gate and its self-test. Everything builds offline from vendor/boldos-crates.
#
# The fuzz run is short here (BOLD_FUZZ_ITERS=2000 cases per target). A long local run:
#   BOLD_FUZZ_ITERS=200000 BOLD_FUZZ_SECS=300 cargo test --offline --locked --release -p bold-fuzz -- --nocapture
# A failure writes its input to a file and prints BOLD_FUZZ_INPUT=<file>, which replays that one case.
#
# fmt and clippy cover the crates we write (bold-proto, boldos-cli, bold-helper-core, bold-helperd, bold-web, ...). The older
# `boldos` supervisor crate is not fmt-clean and has 11 known doc-list clippy warnings
# (docs/rust-quality.md); it is built and tested here, and cleaning it is a separate change. `bold-sys` holds code
# moved from boldos/src/sys.rs (2026-12-12 and 2026-12-20) in that crate's layout: clippy covers it, fmt joins when
# boldos is cleaned.
#
# The steps run in four lanes at once (cargo, shell, misc, host), each with its own log; the log prints in lane order when
# the lane ends. Any lane failing fails the gate. `sh scripts/ci.sh --lane cargo|shell|misc|host` runs one lane alone.
#
# The host lane holds what depends on this Mac: the Swift compiler, the SDK, the icon tools, the kernel's structures. The
# other lanes need only the pinned Rust and Node, so they may run on another Mac and count:
#   BOLD_GATE_AWAY="<command that runs its arguments on another Mac on HEAD's exact tree>" sh scripts/ci.sh
# The variable is split at spaces, and `env ... sh scripts/ci.sh --lanes cargo shell misc` is put after it: end it with -- if the
# command needs that. It is one job there, and its lanes run at once. Each lane that ran there must end with exit 0 and one "lane-pass" line that names this tree and this rustc. There a
# missing tool is a failure, not a skipped step (BOLD_GATE_STRICT=1); the host lane is strict then too. Exit 75: a lane did not
# run to its end (the other Mac left), or HEAD moved during the gate.
# It says nothing about the code: run the gate again. The lanes that passed are kept, by tree and rustc, and do not run again.
# The shell lane builds the debug bold-helperd in its own target dir (target/shell-lane), so it never waits on the
# cargo lane's build lock.
#
# A pass from a clean tree writes a gate record, <git-common-dir>/gate/<tree hash>.json (tree, commit, toolchain,
# seconds, date, via). `sh scripts/ci.sh --lookup` prints the record's path and exits 0 when HEAD's tree has one for
# this toolchain, else exits 1: scripts/release/release.mts uses it to skip a gate that already passed.
# The supervisor's end-to-end test (boldos/tests/integration.sh) needs the s6 build; run it by hand.
set -eu
unset GATE_REV # ours alone: the commit that this run is about
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
MIN_MACOS_MAJOR="$(sed -n 's/^MIN_MACOS_MAJOR=\([0-9]*\)$/\1/p' scripts/release/pkg/names.sh)"


step() { echo "ci: $*"; }

# The soft open-file limit the tests need: raised here when it is lower, never lowered. The lanes inherit it.
NOFILE=10240
need_files() {
  _n="$(ulimit -Sn)"
  if [ "$_n" = unlimited ] || [ "$_n" -ge "$NOFILE" ]; then return 0; fi
  ulimit -Sn "$NOFILE" 2>/dev/null && return 0
  echo "ci: the open-file limit is $_n (hard: $(ulimit -Hn)) and cannot be raised to $NOFILE, which the tests need. Nothing ran." >&2
  exit 69
}

# The gate record key: the tree hash of HEAD, and the toolchain, so a record never covers a different compiler.
gate_tree() { git rev-parse "${GATE_REV:-HEAD}^{tree}"; }
gate_toolchain() { printf '%s; %s' "$(rustc --version 2>/dev/null || echo no-rustc)" "$(swift --version 2>/dev/null | head -n 1 | tr -d '"' || echo no-swift)" | tr -d '"\\'; }
gate_file() { printf '%s/gate/%s.json' "$(cd "$(git rev-parse --git-common-dir)" && pwd -P)" "$(gate_tree)"; }
gate_lookup() { # exit 0 and print the path when this tree has a record for this toolchain
  _gf="$(gate_file)"
  [ -f "$_gf" ] && grep -qF "\"toolchain\":\"$(gate_toolchain)\"" "$_gf" && { echo "$_gf"; return 0; }
  return 1
}
gate_rustc() { rustc --version 2>/dev/null || echo no-rustc; }
# What a lane that ran on another Mac says at its end. The gate compares the whole line, so a lane of another tree or of
# another rustc never counts.
pass_line() { printf 'ci: lane-pass %s tree=%s rustc=%s' "$1" "$(gate_tree)" "$(gate_rustc)"; }
# In strict mode a step that would be skipped here fails.
skipping() {
  echo "ci: $*"
  if [ "${BOLD_GATE_STRICT:-0}" = 1 ]; then echo "ci: strict: this step may not be skipped" >&2; return 1; fi
}
# No lock on the index: a commit in this checkout at the same moment would fail ("index.lock: File exists").
is_clean() { [ -z "$(git --no-optional-locks status --porcelain 2>/dev/null)" ]; }
gate_record() { # <seconds> [via]: only from a clean tree, so the record names exactly the files that passed
  if ! is_clean; then echo "ci: tree is not clean: no gate record written"; return 0; fi
  _gf="$(gate_file)"; mkdir -p "$(dirname "$_gf")"
  printf '{"tree":"%s","commit":"%s","toolchain":"%s","seconds":%s,"via":"%s","date":"%s"}\n' \
    "$(gate_tree)" "$(git rev-parse "${GATE_REV:-HEAD}")" "$(gate_toolchain)" "$1" "${2:-full}" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$_gf.tmp"
  mv "$_gf.tmp" "$_gf"; echo "ci: gate record written for tree $(gate_tree)"
}

lane_cargo() {
step "fmt (new crates)"
cargo fmt --check -p bold-proto -p boldos-cli -p bold-helper-core -p bold-helperd -p bold-web -p bold-canary -p boldos-app -p bold-fuzz -p bold-lifeboat -p bold-lifeboat-contract -p bold-cpu -p bold-guestlink -p bold-host

step "clippy -D warnings (new crates)"
cargo clippy --offline --locked -p bold-proto -p boldos-cli -p bold-helper-core -p bold-helperd -p bold-web -p bold-canary -p boldos-app -p bold-launch -p bold-fuzz -p bold-sys -p bold-lifeboat -p bold-lifeboat-contract -p bold-cpu -p bold-guestlink -p bold-host --all-targets -- -D warnings

step "tests (whole workspace), with a short fuzz run"
# Every test file and the fuzz run go on after a failure, so one gate shows all of them. The lane still fails.
_t=0
# cargo runs its test programs one after the other, and most of the time each one waits. So: one build, then the slow
# programs of bold-helperd in two groups beside all the others. The others' list comes from the folder, so a new test file is in it.
cargo test --offline --locked --workspace --no-run
if grep -q '^\[\[test\]\]' crates/bold-helperd/Cargo.toml || ls crates/bold-helperd/tests/*/main.rs >/dev/null 2>&1; then
  echo "ci: bold-helperd has a test program that is no tests/<name>.rs: name it in the groups below, or it does not run" >&2; exit 1
fi
_g1="package golden"; _g2="update apps expose"; _g3=""
for _f in crates/bold-helperd/tests/*.rs; do
  _n="$(basename "$_f" .rs)"; case " $_g1 $_g2 " in *" $_n "*) ;; *) _g3="$_g3 $_n" ;; esac
done
_gd="$(mktemp -d)"
# shellcheck disable=SC2046,SC2086 # split on purpose: names of test files, with no space in them
hd_tests() { cargo test --offline --locked -p bold-helperd --no-fail-fast $(printf -- '--test %s ' $1); }
group() { _gn=$1; shift; _gr=0; "$@" > "$_gd/$_gn" 2>&1 || _gr=$?; echo "$_gr" > "$_gd/$_gn.rc"; }
rest() {
  _r=0
  cargo test --offline --locked -p bold-helperd --no-fail-fast --lib --bins || _r=$?
  cargo test --offline --locked -p bold-helperd --doc || _r=$?
  hd_tests "$_g3" || _r=$?
  cargo test --offline --locked --workspace --exclude bold-fuzz --exclude bold-helperd --no-fail-fast || _r=$?
  echo "ci: fuzz, short run (crates/bold-fuzz: std-only harness, fakes only)"
  BOLD_FUZZ_ITERS="${BOLD_FUZZ_ITERS:-2000}" cargo test --offline --locked -p bold-fuzz --no-fail-fast || _r=$?
  return "$_r"
}
group 1 hd_tests "$_g1" & group 2 hd_tests "$_g2" & group 3 rest & wait
for _i in 1 2 3; do cat "$_gd/$_i"; [ "$(cat "$_gd/$_i.rc" 2>/dev/null)" = 0 ] || _t=1; done
rm -rf "$_gd"

step "the Rust programs the tests built fit the oldest macOS the pkg takes (names.sh)"
if xcode-select -p >/dev/null 2>&1; then
  _d="${CARGO_TARGET_DIR:-target}/debug"
  sh scripts/release/check-min-macos.sh "$MIN_MACOS_MAJOR" "$_d/bold-sup" "$_d/bold-helperd" "$_d/bold-web" "$_d/boldos" "$_d/bold-lifeboat" || _t=$?
else skipping "no developer tools here; the macOS floor is not checked" || _t=1
fi
return "$_t"
}

lane_shell() {
command -v shellcheck >/dev/null 2>&1 || skipping "no shellcheck here; the scripts are not linted"
step "v0.1 modules (name, filevault, autologin, tailnet) against fake commands"
sh tests/modules-v010.sh
sh tests/modules-backup.sh
sh tests/modules-homeqs.sh
sh tests/modules-energy.sh
sh tests/modules-battery.sh
sh tests/modules-cpu.sh
sh tests/modules-tcc.sh
sh tests/modules-vm.sh
sh tests/modules-security.sh
sh tests/no-macos-update.sh
sh tests/modules-ssh-keys.sh
sh tests/modules-services.sh
sh tests/modules-net.sh
sh tests/modules-low-battery.sh
sh tests/modules-settings.sh

step "pkg scripts against a fake root (no root, no installer)"
sh tests/pkg-scripts.sh
sh tests/preowned-build.sh
bash -n scripts/release/prove/prove-vm.sh
for f in scripts/release/prove/on.sh scripts/release/prove/state.sh scripts/web-ui.sh tests/gate-away.sh scripts/release/pkg/lib.sh scripts/release/pkg/names.sh scripts/release/pkg/plists.sh scripts/release/pkg/preinstall scripts/release/pkg/postinstall scripts/release/pkg/uninstall scripts/release/build-pkg scripts/release/check-release-bins.sh scripts/release/build-preowned scripts/release/signing.sh scripts/release/sign-feed scripts/release/sign-one scripts/release/install-from-feed.sh scripts/release/publish-layout scripts/release/beta-proof.sh tests/install-from-feed.sh tests/pkg-scripts.sh tests/preowned-build.sh tests/stress/*.sh; do sh -n "$f"; done
# The stress scripts are for a dedicated test Mac: here only check that one refuses without BOLD_STRESS_DEDICATED.
if BOLD_STRESS_DEDICATED= sh tests/stress/cpu.sh 2>/dev/null; then echo "ci: tests/stress/cpu.sh ran without BOLD_STRESS_DEDICATED" >&2; exit 1; fi
if BOLD_STRESS_DEDICATED= sh tests/stress/probe-overhead.sh 2>/dev/null; then echo "ci: tests/stress/probe-overhead.sh ran without BOLD_STRESS_DEDICATED" >&2; exit 1; fi
if command -v shellcheck >/dev/null 2>&1; then shellcheck -s sh -S warning -e SC1091,SC2034 tests/stress/*.sh; fi
# The first install from the feed (install-from-feed.sh) and the release layout (publish-layout), against a local
# fake feed: no root, no network, no installer (the test's header lists what is real and what is faked).
sh tests/install-from-feed.sh
# The owner's test-Mac checklist: here only its dry run (it runs nothing) and its names (docs/pkg-vm-test.md).
sh -n scripts/test-mac/check.sh
sh tests/test-mac-check.sh
# The forced rollback for a test Mac (tests/stress/gap-rollback.sh), here against a fake BoldOS.
sh tests/stress-gap-rollback.sh
# The SPIKE-1 harness installs a LaunchDaemon on the test Mac with sudo: here only that it parses and refuses as you,
# with the exact codes: 77 (not root) before anything else, also with no _boldsvc here (69 would mean it got past the
# root check), and 64 for a bad argument.
sh -n scripts/spikes/spike1-linux-vm.sh
for _s1 in "run vz:77" "arm-reboot qemu:77" "report:77" "clean:77" "run kvm:64" "report extra:64"; do
  _s1rc=0; sh scripts/spikes/spike1-linux-vm.sh ${_s1%:*} >/dev/null 2>&1 || _s1rc=$?
  [ "$_s1rc" = "${_s1#*:}" ] || { echo "ci: spike1-linux-vm.sh ${_s1%:*} as you exited $_s1rc, not ${_s1#*:}" >&2; exit 1; }
done
# The VM round of `boldos app isolate` (docs/app-move-vm-test.md): the same, it parses and refuses as you.
sh -n scripts/spikes/app-move-vm.sh
for _mv in "before ollama:77" "move labpool:77" "report:77" "before:64" "boot-check ollama:64"; do
  _mvrc=0; sh scripts/spikes/app-move-vm.sh ${_mv%:*} >/dev/null 2>&1 || _mvrc=$?
  [ "$_mvrc" = "${_mv#*:}" ] || { echo "ci: app-move-vm.sh ${_mv%:*} as you exited $_mvrc, not ${_mv#*:}" >&2; exit 1; }
done
if command -v shellcheck >/dev/null 2>&1; then
  shellcheck -s sh -S warning -e SC1091,SC2034 scripts/test-mac/check.sh tests/test-mac-check.sh tests/stress-gap-rollback.sh scripts/spikes/spike1-linux-vm.sh scripts/spikes/app-move-vm.sh
  shellcheck -s sh -S warning -e SC1091,SC2034 scripts/release/pkg/lib.sh scripts/release/pkg/names.sh scripts/release/pkg/plists.sh scripts/release/pkg/preinstall scripts/release/pkg/postinstall scripts/release/pkg/uninstall scripts/release/build-pkg \
    scripts/release/signing.sh scripts/release/sign-feed scripts/release/sign-one scripts/release/install-from-feed.sh scripts/release/publish-layout scripts/release/beta-proof.sh tests/install-from-feed.sh
  shellcheck -s sh -S warning -e SC1091 scripts/release/check-min-macos.sh tests/min-macos.sh scripts/release/check-no-home-path.sh tests/no-home-path.sh
fi
sh tests/no-home-path.sh

# These need the debug bold-helperd: built in this lane's own target dir (see the header).
export CARGO_TARGET_DIR="${CI_SHELL_TARGET:-target/shell-lane}"
step "real module manifests parse (read-only, runs no module script)"
cargo build --offline --locked -p bold-helperd
BOLD_HELPERD="$ROOT/$CARGO_TARGET_DIR/debug/bold-helperd" sh tests/helperd-manifests.sh
# The feed signer: an ad-hoc signature is not a Developer ID of the Team ID, so its own check (bold-helperd --check-feed,
# the debug build above) must refuse it and leave no .sig. It needs no certificate and no network.
SF="$(mktemp -d)"; cp docs/schemas/feed.example.json "$SF/feed.json"
if BOLD_SIGN_APP=- BOLD_TEAM_ID=ABCDE12345 sh scripts/release/sign-feed "$SF/feed.json" >/dev/null 2>&1 || [ -e "$SF/feed.json.sig" ] \
  || ! grep -q '"generated_at"' "$SF/feed.json"; then echo "ci: sign-feed accepted an ad-hoc signature or left one" >&2; exit 1; fi
# The same for a component's channel feed (--component: bold-helperd --check-component-feed).
cp docs/schemas/component-feed.example.json "$SF/feed.json"
if BOLD_SIGN_APP=- BOLD_TEAM_ID=2QBT4HF69Q sh scripts/release/sign-feed --component mes --days 14 "$SF/feed.json" >/dev/null 2>&1 || [ -e "$SF/feed.json.sig" ] \
  || ! grep -q '"generated_at"' "$SF/feed.json"; then echo "ci: sign-feed --component accepted an ad-hoc signature or left one" >&2; exit 1; fi
rm -rf "$SF"
}

lane_host() {
step "no private data in a tracked file (scripts/private-check.mts; the private words are only on this Mac)"
if command -v node >/dev/null 2>&1; then node scripts/private-check.mts; else skipping "no node here; private data is not checked"; fi
if [ -n "${BOLD_GATE_AWAY:-}" ]; then
  step "bold-sys against this Mac's kernel (it reads the kernel's structures by layout, and the cargo lane runs on another macOS)"
  cargo test --offline --locked -p bold-sys
fi

step "bold-mdexclude: the Swift tests of vendor/mdexclude (skipped without a Swift toolchain)"
# The tests use a fake store and temp folders; they never read or change the live Spotlight list.
if xcode-select -p >/dev/null 2>&1 && command -v swift >/dev/null 2>&1; then
  _sw="$(mktemp)"
  if swift test --package-path vendor/mdexclude --scratch-path "${CARGO_TARGET_DIR:-target}/swift/mdexclude" > "$_sw" 2>&1; then
    tail -n 1 "$_sw"; rm -f "$_sw"
  else
    cat "$_sw"; rm -f "$_sw"; echo "ci: swift test failed in vendor/mdexclude" >&2; exit 1
  fi
else
  skipping "no Swift toolchain here; vendor/mdexclude's tests are skipped"
fi

step "bold-power: the Swift tests of tools/bold-power (skipped without a Swift toolchain)"
# The tests need no hardware: they check the decode, the sanity rule, the choice of a source and the JSON line.
if xcode-select -p >/dev/null 2>&1 && command -v swift >/dev/null 2>&1; then
  _sw="$(mktemp)"
  if swift test --package-path tools/bold-power --scratch-path "${CARGO_TARGET_DIR:-target}/swift/bold-power" > "$_sw" 2>&1; then
    tail -n 1 "$_sw"; rm -f "$_sw"
  else
    cat "$_sw"; rm -f "$_sw"; echo "ci: swift test failed in tools/bold-power" >&2; exit 1
  fi
else
  skipping "no Swift toolchain here; tools/bold-power's tests are skipped"
fi

step "bold-power and mdexclude: every unchecked construct says why"
# Both run as root and need the C layer: an Unsafe* API, unsafeBitCast, try!, as! or `unsafe` ends its line with `// sound:`.
if grep -n -E 'Unsafe|unsafeBitCast|try!|as!|(^|[^A-Za-z_])unsafe ' tools/bold-power/Sources/*/*.swift vendor/mdexclude/Sources/*/*.swift | grep -v '// sound: '; then
  echo "ci: an unchecked construct with no // sound: reason on its line (above)" >&2; exit 1
fi

step "bold-prompt: strict memory safety, no unchecked cast, and the Swift tests of tools/bold-prompt (skipped without a Swift toolchain)"
# The helper holds the Accessibility grant and reads text another program wrote. No Unsafe* type, unsafeBitCast or
# try!; an as! only after a CFGetTypeID check; every `unsafe` (a C out-parameter) on a line that ends with `// sound:`.
# With a toolchain, the package must build with -strict-memory-safety and warnings as errors: the compiler, not this
# grep, finds an unsafe construct with no `unsafe`.
if grep -n -E 'Unsafe|unsafeBitCast|try!|as!' tools/bold-prompt/Sources/*/*.swift | grep -v '// type id checked$'; then
  echo "ci: tools/bold-prompt has an unchecked cast or an Unsafe API (above)" >&2; exit 1
fi
if grep -n -E '(^|[^A-Za-z_])unsafe ' tools/bold-prompt/Sources/*/*.swift | grep -v '// sound: '; then
  echo "ci: tools/bold-prompt has an unsafe with no // sound: reason on its line (above)" >&2; exit 1
fi
if xcode-select -p >/dev/null 2>&1 && command -v swift >/dev/null 2>&1; then
  _sw="$(mktemp)"
  if ! swift build --package-path tools/bold-prompt --scratch-path "${CARGO_TARGET_DIR:-target}/swift/bold-prompt-strict" \
      -Xswiftc -strict-memory-safety -Xswiftc -warnings-as-errors > "$_sw" 2>&1; then
    cat "$_sw"; rm -f "$_sw"; echo "ci: tools/bold-prompt does not build with strict memory safety" >&2; exit 1
  fi
  if swift test --package-path tools/bold-prompt --scratch-path "${CARGO_TARGET_DIR:-target}/swift/bold-prompt" > "$_sw" 2>&1; then
    grep -m 1 'Executed' "$_sw" || tail -n 1 "$_sw"; rm -f "$_sw"
  else
    cat "$_sw"; rm -f "$_sw"; echo "ci: swift test failed in tools/bold-prompt" >&2; exit 1
  fi
else
  skipping "no Swift toolchain here; tools/bold-prompt's tests are skipped"
fi

step "every program fits the oldest macOS the pkg takes (names.sh): the check's own test, s6 as the release builds it, the Swift tools"
if xcode-select -p >/dev/null 2>&1; then
  sh tests/min-macos.sh --s6
  # The Swift tools as the steps above built them. The Rust programs: at the end of the cargo lane.
  _sw="${CARGO_TARGET_DIR:-target}/swift"
  sh scripts/release/check-min-macos.sh "$MIN_MACOS_MAJOR" "$_sw/mdexclude/debug/bold-mdexclude" "$_sw/bold-power/debug/bold-power" "$_sw/bold-prompt/debug/bold-prompt"
else
  skipping "no developer tools here; the macOS floor is not checked"
fi

step "app icon: every icon file matches assets/icon/appicon.svg (skipped without node, librsvg, ImageMagick or Xcode)"
if [ "${BOLD_GATE_STRICT:-0}" = 1 ]; then BOLD_REQUIRE_ICON_TOOLS=1; export BOLD_REQUIRE_ICON_TOOLS; fi
if command -v node >/dev/null 2>&1; then node scripts/icon.mts --check; else skipping "no node here; the icon files are not re-checked"; fi
}

lane_misc() {
step "dashboard page script: committed ui/dist/app.js matches a fresh tsc build (skipped without node)"
if [ "${BOLD_GATE_STRICT:-0}" = 1 ]; then BOLD_REQUIRE_NODE=1; export BOLD_REQUIRE_NODE; fi
sh scripts/web-ui.sh check
if command -v node >/dev/null 2>&1; then node --test tests/dashboard.test.mts; else skipping "no node here; tests/dashboard.test.mts is skipped"; fi

# The probe statistics tool and the cause rules (snap.sh in replay mode: nothing is captured, no root).
if command -v node >/dev/null 2>&1; then node --test tests/stress/summarize.test.mts tests/release.test.mts tests/release-rings.test.mts tests/release-prove.test.mts; else skipping "no node here; tests/stress/summarize.test.mts and tests/release*.test.mts are skipped"; fi
step "module cycles and dead pub items (scripts/structure.mts; skipped without node)"
if command -v node >/dev/null 2>&1; then
  node scripts/structure.mts
  node --test tests/structure.test.mts tests/platform-boundary.test.mts tests/private-check.test.mts tests/publish-source.test.mts tests/installer-distribution.test.mts
else skipping "no node here; the module structure is not checked"; fi

step "macOS stays behind one boundary (scripts/platform-boundary.mts; skipped without node)"
if command -v node >/dev/null 2>&1; then node scripts/platform-boundary.mts
else skipping "no node here; the platform boundary is not checked"; fi

step "unsafe-code gate"
sh scripts/rust-safety.sh
sh tests/rust-safety-selftest.sh
step "the gate's own rules for a lane on another Mac"
sh tests/gate-away.sh
}

# ---- drive: one lane alone, the record lookup, or all four lanes at once.
case "${1:-}" in
  --lookup) GATE_REV="${2:-HEAD}"; gate_lookup; exit $? ;;
  --record) # release.mts: a pin-only pass. The caller names the commit it tested; another commit made since gets no record.
    : "${2:?ci: --record needs the via text}" "${4:?ci: --record needs the commit}"
    GATE_REV="$(git rev-parse "$4^{commit}")"
    if [ "$(git rev-parse HEAD)" != "$GATE_REV" ]; then echo "ci: HEAD is not $4 any more: no gate record written" >&2; exit 75; fi
    gate_record "$3" "$2"; exit 0 ;;
  --lane)
    case "${2:-}" in cargo|shell|misc|host) ;; *) echo "ci: --lane cargo|shell|misc|host" >&2; exit 64 ;; esac
    need_files
    GATE_REV="$(git rev-parse HEAD)"; _was=no; if is_clean; then _was=yes; fi
    "lane_$2"
    # The files that were tested must be HEAD's, before and after: else the line would name a tree that did not run.
    if [ "$_was" = yes ] && is_clean && [ "$(git rev-parse HEAD)" = "$GATE_REV" ]; then pass_line "$2"; echo; fi
    exit 0 ;;
  --lanes) # several lanes at once, for another Mac: each log prints whole when its lane ends, between its two marks
    shift; T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
    for _l; do
      ( _rc=0; sh "$ROOT/scripts/ci.sh" --lane "$_l" > "$T/$_l" 2>&1 || _rc=$?
        _w=0; until mkdir "$T/print" 2>/dev/null || [ "$_w" -ge 300 ]; do sleep 0.1; _w=$((_w + 1)); done
        echo "ci: ---- lane $_l begin"; cat "$T/$_l"; echo "ci: ---- lane $_l (exit $_rc)"
        [ "$_rc" = 0 ] || touch "$T/bad"; rmdir "$T/print" 2>/dev/null || true ) &
    done
    wait; [ ! -e "$T/bad" ]; exit $? ;;
  "") ;;
  *) echo "usage: scripts/ci.sh [--lookup [rev] | --record <via> <seconds> <commit> | --lane cargo|shell|misc|host | --lanes <lane>...]" >&2; exit 64 ;;
esac

need_files
# The commit this gate is about, read once: another session may commit here while the lanes run.
GATE_REV="$(git rev-parse HEAD)"
CLEAN=no; if is_clean; then CLEAN=yes; fi
AWAY="${BOLD_GATE_AWAY:-}"
if [ -n "$AWAY" ] && [ "$CLEAN" = no ]; then
  echo "ci: the tree is not clean, and another Mac gets HEAD: commit first. Nothing ran." >&2; exit 64
fi
START=$(date +%s)
LOGS="$(mktemp -d)"
trap 'rm -rf "$LOGS"' EXIT
KEPT="$(cd "$(git rev-parse --git-common-dir)" && pwd -P)/gate/lanes"
kept() { printf '%s/%s.%s' "$KEPT" "$(gate_tree)" "$1"; }
# The lanes that may leave this Mac, as one job there: a Mac that takes one job at a time would run three jobs in a row.
# A lane passed when the other Mac says that it ended with 0 and prints its line; a lane that says nothing did not. Each
# lane's exit code goes to $LOGS/<lane>.rc: 75 when the other Mac left before that lane's end.
away() {
  _todo=""
  for _l in cargo shell misc; do
    if [ "$(cat "$(kept "$_l")" 2>/dev/null)" = "$(pass_line "$_l")" ]; then
      echo "ci: lane $_l already passed on another Mac for this tree and rustc" > "$LOGS/$_l.log"; echo 0 > "$LOGS/$_l.rc"
    else _todo="$_todo $_l"; fi
  done
  [ -n "$_todo" ] || return 0
  _arc=0
  # Split on purpose: the variable holds a command and its options, and _todo the lanes.
  $AWAY env BOLD_GATE_STRICT=1 sh scripts/ci.sh --lanes $_todo > "$LOGS/away" 2>&1 || _arc=$?
  # A lane's part: from its first mark to its last one, because the misc lane tests this script and prints marks too.
  _green=yes
  for _l in $_todo; do
    awk -v b="ci: ---- lane $_l begin" -v e="ci: ---- lane $_l (exit " '
      $0 == b && !from { from = NR } index($0, e) == 1 { to = NR } { l[NR] = $0 }
      END { if (from) for (n = from; n <= (to ? to : NR); n++) print l[n] }' "$LOGS/away" > "$LOGS/$_l.log"
    [ "$(tail -n 1 "$LOGS/$_l.log")" = "ci: ---- lane $_l (exit 0)" ] && grep -qxF "$(pass_line "$_l")" "$LOGS/$_l.log" || _green=no
  done
  # Every lane is green and the command still failed: nobody knows why, so none counts. 75 is a cut after the last lane.
  _trust=yes; if [ "$_green" = yes ] && [ "$_arc" != 0 ] && [ "$_arc" != 75 ]; then _trust=no; fi
  for _l in $_todo; do
    if [ "$_trust" = yes ] && [ "$(tail -n 1 "$LOGS/$_l.log")" = "ci: ---- lane $_l (exit 0)" ] && grep -qxF "$(pass_line "$_l")" "$LOGS/$_l.log"; then
      mkdir -p "$KEPT"; pass_line "$_l" > "$(kept "$_l")"; echo 0 > "$LOGS/$_l.rc"; continue
    fi
    _r=1; if [ "$_arc" = 75 ] && ! tail -n 1 "$LOGS/$_l.log" | grep -q "^ci: ---- lane $_l (exit "; then _r=75; fi
    echo "$_r" > "$LOGS/$_l.rc"
    [ -s "$LOGS/$_l.log" ] || cat "$LOGS/away" > "$LOGS/$_l.log"
    echo "ci: lane $_l did not end with 0 and '$(pass_line "$_l")' (the command's exit: $_arc): it does not count" >> "$LOGS/$_l.log"
  done
}
VIA=full
here() { _hrc=0; sh "$ROOT/scripts/ci.sh" --lane "$1" > "$LOGS/$1.log" 2>&1 || _hrc=$?; echo "$_hrc" > "$LOGS/$1.rc"; }
if [ -n "$AWAY" ]; then
  BOLD_GATE_STRICT=1; export BOLD_GATE_STRICT; VIA="cargo, shell and misc on another Mac; host here"
  here host & away & wait
else for _l in cargo shell misc host; do here "$_l" & done; wait; fi
FAIL=""; LEFT=""
for _l in cargo shell misc host; do
  _rc="$(cat "$LOGS/$_l.rc" 2>/dev/null || echo 1)"
  if [ "$_rc" = 75 ] && [ -n "$AWAY" ] && [ "$_l" != host ]; then LEFT="$LEFT $_l"; elif [ "$_rc" != 0 ]; then FAIL="$FAIL $_l"; fi
  echo "ci: ---- lane $_l: exit $_rc ----"; cat "$LOGS/$_l.log"
done
if [ -n "$FAIL" ]; then echo "ci: FAILED lane(s):$FAIL" >&2; exit 1; fi
if [ -n "$LEFT" ]; then echo "ci: NOT RUN TO THE END:$LEFT. No result; run the gate again" >&2; exit 75; fi

if [ "$(git rev-parse HEAD)" != "$GATE_REV" ]; then echo "ci: HEAD moved during the gate. No result; run the gate again" >&2; exit 75; fi
if [ "$CLEAN" = no ]; then echo "ci: the tree was not clean at the start: no gate record written"
else gate_record "$(( $(date +%s) - START ))" "$VIA"; fi
echo "ci: all steps passed"
