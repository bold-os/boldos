#!/bin/sh
# tests/gate-away.sh: which lanes of scripts/ci.sh count when they ran on another Mac. The real ci.sh drives stand-in lanes
# in a throwaway repository; the "other Mac" is a script here. No build, no network.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
R="$T/repo"; mkdir -p "$R/scripts/release/pkg" "$T/bin"
cp "$ROOT/scripts/release/pkg/names.sh" "$R/scripts/release/pkg/"
# The stand-in lanes come after the real ones, so they replace them. Each writes where it ran.
cat > "$T/lanes" <<'S'
lane_cargo() { echo "cargo ${BOLD_GATE_STRICT:-here}" >> "$RAN"; eval "${CARGO_DO:-}"; }
lane_shell() { echo "shell ${BOLD_GATE_STRICT:-here}" >> "$RAN"; }
lane_misc() { echo "misc ${BOLD_GATE_STRICT:-here}" >> "$RAN"; [ -z "${NEED_TOOL:-}" ] || skipping "no tool here"; }
lane_host() { echo "host ${BOLD_GATE_STRICT:-here}" >> "$RAN"; eval "${HOST_DO:-}"; return "${HOST_RC:-0}"; }
S
sed "/^# ---- drive/r $T/lanes" "$ROOT/scripts/ci.sh" > "$R/scripts/ci.sh"
cat > "$T/bin/away" <<'S'
#!/bin/sh
# without <lane> <command...>: the command, with that lane left out
without() { _x=$1; shift; _n=$#; while [ "$_n" -gt 0 ]; do _a=$1; shift; [ "$_a" = "$_x" ] || set -- "$@" "$_a"; _n=$((_n - 1)); done; "$@"; }
case "$*" in *${MODE#*:}*) ;; *) exec "$@" ;; esac
case "$MODE" in
  leaves:cargo) without cargo "$@"; echo "cut off"; exit 75 ;;
  fails:shell) without shell "$@"; exit 3 ;;
  silent:misc) without misc "$@"; exit 0 ;;
  rustc:cargo) "$@" | sed 's/^\(ci: lane-pass cargo .*\) rustc=.*/\1 rustc=rustc 0.0.1/' ;;
  tree:cargo) "$@" | sed 's/^\(ci: lane-pass cargo\) tree=[0-9a-f]*/\1 tree=0000/' ;;
  noisy:cargo) "$@" | sed 's/^ci: lane-pass cargo/x &/' ;;
  after:cargo) "$@" | sed 's/^\(ci: ---- lane cargo\) (exit 0)/\1 (exit 3)/'; exit 3 ;;
  odd:--lanes) "$@"; exit 3 ;;
  *) "$@" ;;
esac
S
chmod +x "$T/bin/away"
cd "$R"; git init -q; git add -A
git -c user.name=t -c user.email=t@t commit -qm t
export RAN="$T/ran" GATE_REC="$R/.git/gate"
unset BOLD_GATE_AWAY BOLD_GATE_STRICT
bad=0
# run <what> <mode, or - for no other Mac> <exit code> <record? yes|no> <lanes that ran, sorted>
run() {
  : > "$RAN"; rm -f "$GATE_REC"/*.json; rc=0
  if [ "$2" = - ]; then sh scripts/ci.sh > "$T/out" 2>&1 || rc=$?
  else MODE=$2 BOLD_GATE_AWAY="$T/bin/away" sh scripts/ci.sh > "$T/out" 2>&1 || rc=$?; fi
  rec=no; if sh scripts/ci.sh --lookup >/dev/null 2>&1; then rec=yes; fi
  ran="$(sort "$RAN" | tr '\n' ',')"
  if [ "$rc" = "$3" ] && [ "$rec" = "$4" ] && [ "$ran" = "$5" ]; then echo "  PASS $1"
  else bad=1; echo "  FAIL $1: exit $rc (want $3), record $rec (want $4), ran $ran (want $5)"; cat "$T/out"; fi
}
fresh() { rm -rf "$GATE_REC/lanes"; }
all='cargo 1,host 1,misc 1,shell 1,'
run "all four here" - 0 yes 'cargo here,host here,misc here,shell here,'
run "three on another Mac, host here" ok 0 yes "$all"
grep -q 'on another Mac' "$GATE_REC"/*.json || { bad=1; echo "  FAIL the record does not say where the lanes ran"; }
run "lanes that passed do not run again" ok 0 yes 'host 1,'
fresh; run "a red lane there fails the gate" fails:shell 1 no 'cargo 1,host 1,misc 1,'
fresh; run "exit 0 without its line does not count" silent:misc 1 no 'cargo 1,host 1,shell 1,'
fresh; run "another rustc does not count" rustc:cargo 1 no "$all"
fresh; run "another tree does not count" tree:cargo 1 no "$all"
fresh; export NEED_TOOL=1; run "a step skipped there is a failure" ok 1 no "$all"; unset NEED_TOOL
fresh; run "the other Mac left: no result" leaves:cargo 75 no 'host 1,misc 1,shell 1,'
run "and then only the lane that is left runs" ok 0 yes 'cargo 1,host 1,'
export HOST_RC=1; run "a red host lane fails the gate" ok 1 no 'host 1,'
HOST_RC=75; run "a host lane never counts as left" ok 1 no 'host 1,'; unset HOST_RC
echo x > new; run "a dirty tree is not sent" ok 64 no ''; rm new

# The record names the tree that ran, and no other.
say() { if [ "$1" = 0 ]; then echo "  PASS $2"; else bad=1; echo "  FAIL $2"; fi; }
cat > "$T/bin/commit" <<'S'
#!/bin/sh
date +%s%N >> moved; git add moved; git -c user.name=t -c user.email=t@t commit -qm moved
S
chmod +x "$T/bin/commit"; export T
# After the three away lanes are kept, so that only the host lane sees the new commit.
fresh; export HOST_DO='_i=0; while [ "$(ls .git/gate/lanes 2>/dev/null | wc -l)" -lt 3 ] && [ $_i -lt 100 ]; do sleep 0.1; _i=$((_i+1)); done; "$T/bin/commit"'
run "HEAD moves during the gate: no result" ok 75 no "$all"; unset HOST_DO
run "a new commit runs every lane again" ok 0 yes "$all"
export HOST_DO='"$T/bin/commit"'; run "HEAD moves, all four here: no result" - 75 no 'cargo here,host here,misc here,shell here,'; unset HOST_DO
# HEAD moves between a lane's line and its kept file: the shim commits just before the folder is made.
fresh; mkdir "$T/shim"
printf '#!/bin/sh\ncase "$*" in *gate/lanes*) if /bin/mkdir "$T/once" 2>/dev/null; then "$T/bin/commit"; fi ;; esac\nexec /bin/mkdir "$@"\n' > "$T/shim/mkdir"; chmod +x "$T/shim/mkdir"
rc=0; PATH="$T/shim:$PATH" MODE=ok BOLD_GATE_AWAY="$T/bin/away" sh scripts/ci.sh > "$T/out" 2>&1 || rc=$?
_k=0; if [ "$rc" = 0 ] || [ ! -d "$T/once" ] || ls "$GATE_REC/lanes/$(git rev-parse 'HEAD^{tree}')".* >/dev/null 2>&1; then _k=1; fi
say "$_k" "a kept lane never names a commit that came later"
fresh; run "a pass to spoil" ok 0 yes "$all"
for f in "$GATE_REC/lanes"/*; do sed 's/ rustc=.*/ rustc=rustc 0.0.1/' "$f" > "$T/k"; cp "$T/k" "$f"; done
run "a kept lane of another rustc runs again" ok 0 yes "$all"
for f in "$GATE_REC"/*.json; do sed 's/"toolchain":"[^"]*"/"toolchain":"other"/' "$f" > "$T/k"; cp "$T/k" "$f"; done
_k=0; if sh scripts/ci.sh --lookup >/dev/null 2>&1; then _k=1; fi; say "$_k" "a record of another toolchain is not found"
fresh; run "its line inside another line does not count" noisy:cargo 1 no "$all"
fresh; run "every lane green and the command fails: none counts" odd:--lanes 1 no "$all"
fresh; run "its line and then a failure does not count" after:cargo 1 no "$all"
fresh; export CARGO_DO='echo x > new'; run "a lane that changes the files does not count" ok 1 no "$all"; unset CARGO_DO; rm new
export HOST_DO='echo x > new'; run "changed files at the end: no record" - 0 no 'cargo here,host here,misc here,shell here,'; rm new
echo x > new; HOST_DO='rm new'; run "changed files at the start: no record" - 0 no 'cargo here,host here,misc here,shell here,'; unset HOST_DO

# release.mts, a pin-only pass: the record goes to the commit it names, and only while that is HEAD.
rm -f "$GATE_REC"/*.json; _c="$(git rev-parse HEAD)"
_k=0; sh scripts/ci.sh --record pin 0 "$_c" >/dev/null 2>&1 && sh scripts/ci.sh --lookup >/dev/null 2>&1 || _k=1; say "$_k" "--record writes for the commit it names"
rm -f "$GATE_REC"/*.json; "$T/bin/commit"; rc=0; sh scripts/ci.sh --record pin 0 "$_c" >/dev/null 2>&1 || rc=$?
_k=0; if [ "$rc" != 75 ] || ls "$GATE_REC"/*.json >/dev/null 2>&1; then _k=1; fi; say "$_k" "--record after another commit writes nothing"
_k=0; if sh scripts/ci.sh --record pin 0 >/dev/null 2>&1; then _k=1; fi; say "$_k" "--record without a commit is refused"

# The real lanes, by their text: the stand-ins above replace them.
C="$ROOT/scripts/ci.sh"
_k=0; if grep -n 'echo "ci: no ' "$C"; then _k=1; fi; say "$_k" "every step that a missing tool stops goes through skipping"
for w in 'skipping "no shellcheck here' 'skipping "no node here; tests/' 'BOLD_REQUIRE_NODE=1; export BOLD_REQUIRE_NODE' 'BOLD_REQUIRE_ICON_TOOLS=1; export BOLD_REQUIRE_ICON_TOOLS'; do
  _k=0; grep -qF "$w" "$C" || _k=1; say "$_k" "ci.sh has: $w"
done
_k=0; sed -n '/^lane_host()/,/^}/p' "$C" | grep -qx '  cargo test --offline --locked -p bold-sys' || _k=1; say "$_k" "the host lane tests bold-sys on this kernel"
exit "$bad"
