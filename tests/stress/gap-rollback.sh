#!/bin/sh
# tests/stress/gap-rollback.sh: one update that is cut inside its gap, and the rollback that only the dead-man can do.
# FOR A DEDICATED TEST MAC ONLY. It runs a real `boldos update apply` and makes it fail: the services restart, and the
# offered release is marked bad on this Mac (the last line says how to take the mark away).
#
#   sudo BOLD_STRESS_DEDICATED=yes sh tests/stress/gap-rollback.sh [--now]
#
#   --now   do not wait for the dead-man's own deadline (about 7 minutes): set it to now, once the gap is held.
#
# The gap: `current` already names the new release, the old helperd still runs, and the new one has not started. No
# test with fakes can hold it on a real launchd. This script freezes the old helperd there (SIGSTOP) as soon as the
# journal has `restarts begin`. So helperd cannot go on, roll back or answer; the dead-man has to do it all.
# Needs: BoldOS from a pkg, an update that is staged or offered (`boldos update`), no open switch.
#
# PASS when the dead-man fired and the old release is whole again: links, helperd, daemons, every service that ran
# before, no new red verify line, the journal closed, the release marked bad, the dead-man gone.
# Exit 0 all PASS, 1 a FAIL, 2 it did not run or missed the gap (nothing is proven). The journal and the dead-man's
# files are copied to $GAP_OUT. If it is stopped half way, it lets the frozen helperd go on.
# GAP_FAKE=DIR is for tests/stress-gap-rollback.sh only: every path and tool is under DIR.
# shellcheck disable=SC2319  # `[ … ]; check "…" $?` passes the condition's own result
set -u
die() { echo "gap-rollback: $*" >&2; exit 2; }
[ "${BOLD_STRESS_DEDICATED:-}" = yes ] || die "for a dedicated test Mac only: set BOLD_STRESS_DEDICATED=yes to confirm"
NOW=0
case "${1:-}" in '') ;; --now) NOW=1 ;; *) die "unknown option $1 (only --now)" ;; esac

F=${GAP_FAKE:-}
if [ -n "$F" ]; then
  PATH="$F/bin:$PATH"; BOLDOS=boldos
else
  [ "$(id -u)" = 0 ] || die "run it with sudo: it freezes helperd and reads root's journal"
  BOLDOS=/usr/local/bin/boldos
fi
L="$F/Library/BoldOS"
U="$F/Library/Application Support/BoldOS/update"
DEADMAN=co.boldos.deadman.update
LIMIT=${GAP_LIMIT:-1500}      # seconds from the freeze to a closed journal: the deadline, a full drain, both restarts
SETTLE=${GAP_SETTLE:-180}     # seconds for the services and verify to be as before
OUT=${GAP_OUT:-$(mktemp -d "${TMPDIR:-/tmp}/boldos-gap.XXXXXX")}
mkdir -p "$OUT"

fails=0
pass() { echo "PASS  $1"; }
fail() { echo "FAIL  $1"; fails=$((fails + 1)); }
check() { if [ "$2" = 0 ]; then pass "$1"; else fail "$1${3:+: $3}"; fi; }

target() { readlink "$L/$1" 2>/dev/null; }
pid_of() { launchctl print "system/co.boldos.$1" 2>/dev/null | sed -n 's/^[[:space:]]*pid = \([0-9][0-9]*\).*/\1/p' | head -n 1; }
exe_of() { lsof -w -a -p "$1" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | head -n 1; }
stopped() { case "$(ps -o state= -p "$1" 2>/dev/null)" in T*) return 0 ;; *) return 1 ;; esac; }
# <name> <release>: the daemon runs a program of that release.
runs_from() { _p=$(pid_of "$1"); [ -n "$_p" ] || return 1; case "$(exe_of "$_p")" in "$L/$2"/*) return 0 ;; *) return 1 ;; esac; }
journals() { ls "$U/journal" 2>/dev/null | sort; }
has_step() { grep -q "\"step\":\"$1\",\"state\":\"$2\"" "$J" 2>/dev/null; }
# The services that are up in the three trees, one `<tree>/<id>` per line.
services() {
  for t in bold:/var/boldos/sup:/var/boldos root:/var/boldos-root:/var/boldos-root apps:/var/boldos-apps:/var/boldos-apps; do
    n=${t%%:*}; r=${t##*:}; st=${t#*:}; st=${st%:*}
    [ -d "$F$st" ] || continue
    "$L/bin/bold-sup" status --json --namespace co.boldos --tree "$n" --state "$F$st" --root "$F$r" 2>/dev/null \
      | jq -r --arg t "$n" '.children[]? | select(.state == "running" or .state == "scheduled") | "\($t)/\(.id)"'
  done | sort
}
# The red verify lines, one `<module>/<check>` per line. Exit 1 when verify gave no line: then nothing is known.
reds() {
  $BOLDOS verify --json > "$OUT/verify.tmp" 2>/dev/null
  grep -q '"check"' "$OUT/verify.tmp" || return 1
  jq -r 'select(.ok == false) | "\(.module)/\(.check)"' "$OUT/verify.tmp" | sort
}
daemons() { for d in helperd supd web lifeboat rootsupd appsupd; do [ -n "$(pid_of $d)" ] && echo "$d"; done; }

FROZEN=""; APPLY=""
let_go() {
  [ -n "$APPLY" ] && kill "$APPLY" 2>/dev/null
  # Only the process this script froze: the same pid, still stopped, still the old release's program.
  if [ -n "$FROZEN" ] && stopped "$FROZEN" && [ "$(exe_of "$FROZEN")" = "$OLD_EXE" ]; then
    kill -CONT "$FROZEN" 2>/dev/null; echo "gap-rollback: helperd (pid $FROZEN) goes on" >&2
  fi
}
trap let_go EXIT
trap 'exit 130' INT TERM HUP

# ── before ─────────────────────────────────────────────────────────────────────────────────────
OLD=$(target current); PREV=$(target previous)
[ -n "$OLD" ] || die "no $L/current"
$BOLDOS update --json > "$OUT/update-before.json" 2>/dev/null
jq -e '.data.v and .data.txn == null' "$OUT/update-before.json" >/dev/null \
  || die "a switch is open, or helperd does not answer (boldos update: $(jq -r '.data.label // "no answer"' "$OUT/update-before.json" 2>/dev/null))"
PID=$(pid_of helperd); [ -n "$PID" ] || die "helperd does not run"
OLD_EXE=$(exe_of "$PID")
runs_from helperd "$OLD" || die "helperd runs $OLD_EXE, not $OLD"
reds > "$OUT/reds-before" || die "boldos verify gave no lines"
services > "$OUT/services-before"; daemons > "$OUT/daemons-before"
[ -s "$OUT/services-before" ] || die "no service is up before the test: it could not show that one is missing"
journals > "$OUT/journals-before"
echo "before: $OLD, helperd pid $PID, $(wc -l < "$OUT/services-before" | tr -d ' ') services up, $(wc -l < "$OUT/reds-before" | tr -d ' ') red lines. Files: $OUT"

# ── into the gap ───────────────────────────────────────────────────────────────────────────────
$BOLDOS update apply > "$OUT/apply.log" 2>&1 &
APPLY=$!
J=""; end=$(( $(date +%s) + ${GAP_START:-900} ))   # a download and an Installer run come first
while [ -z "$J" ]; do
  n=$(journals | comm -13 "$OUT/journals-before" - | tail -n 1)
  if [ -n "$n" ]; then J="$U/journal/$n"; break; fi
  kill -0 "$APPLY" 2>/dev/null || die "update apply ended with no switch: $(tail -n 3 "$OUT/apply.log")"
  [ "$(date +%s)" -lt "$end" ] || die "no switch began in time"
  sleep 0.2
done
# No pause longer than this: after `restarts begin` the old helperd has some seconds at most.
while ! has_step restarts begin; do
  has_step end refused && die "the update was refused: $(tail -n 1 "$J")"
  [ "$(date +%s)" -lt "$end" ] || die "the switch did not reach the restarts in time"
  sleep 0.05
done
kill -STOP "$PID" 2>/dev/null; FROZEN=$PID
sleep 3
NEW=$(target current)
if ! stopped "$PID" || [ "$(pid_of helperd)" != "$PID" ] || [ "$NEW" = "$OLD" ] || has_step health-1 ok || has_step rollback begin; then
  die "missed the gap (helperd $(pid_of helperd), current $NEW): run it again when the switch has ended"
fi
TXN=$(tail -n 1 "$J" | jq -r .txn); D="$U/deadman/$TXN"; T0=$(date +%s)
[ -f "$D/deadline" ] || die "the switch has no dead-man in $D"
pass "in the gap: current is $NEW, the old helperd is frozen (pid $PID), the new one has not started"
[ "$NOW" = 1 ] && date +%s > "$D/deadline"
echo "wait: the dead-man fires in $(( $(cat "$D/deadline") - T0 )) s"

# ── the dead-man alone ─────────────────────────────────────────────────────────────────────────
while ! has_step end '[a-z_]*'; do
  # helperd removes the dead-man's folder when the rollback ends: keep the last copy of it.
  [ -d "$D" ] && cp -R "$D" "$OUT/deadman.new" 2>/dev/null && rm -rf "$OUT/deadman" && mv "$OUT/deadman.new" "$OUT/deadman"
  [ $(( $(date +%s) - T0 )) -lt "$LIMIT" ] || break
  sleep 1
done
cp "$J" "$OUT/journal.jsonl"
echo "rollback: $(( $(date +%s) - T0 )) s after the freeze"
has_step end rolled_back; check "the journal ends as rolled_back" $? "$(tail -n 1 "$J" | cut -c1-300)"
jq -es 'any(.step == "rollback" and .state == "begin" and .detail.by == "deadman")' "$J" >/dev/null; check "the dead-man did it, not helperd" $?
V=${NEW#releases/}
[ "$(target current)" = "$OLD" ]; check "current is $OLD again" $? "$(target current)"
[ "$(target previous)" = "$PREV" ]; check "previous is as before (${PREV:-none})" $? "$(target previous)"
grep -qx "$V" "$L/anchor/bad-versions" 2>/dev/null; check "$V is marked bad" $?

# ── is the Mac whole again? ────────────────────────────────────────────────────────────────────
t=$(date +%s)
while :; do
  bad_d=""
  while read -r d; do runs_from "$d" "$OLD" || bad_d="$bad_d $d"; done < "$OUT/daemons-before"
  services > "$OUT/services-after"
  lost=$(comm -23 "$OUT/services-before" "$OUT/services-after" | tr '\n' ' ')
  if reds > "$OUT/reds-after"; then new_red=$(comm -13 "$OUT/reds-before" "$OUT/reds-after" | tr '\n' ' '); else new_red="(verify gave no lines)"; fi
  [ -z "$bad_d$lost$new_red" ] && break
  [ $(( $(date +%s) - t )) -lt "$SETTLE" ] || break
  sleep 2
done
NOW_PID=$(pid_of helperd)
[ -n "$NOW_PID" ] && [ "$NOW_PID" != "$PID" ]; check "helperd is a new process" $? "pid ${NOW_PID:-none}"
[ -z "$bad_d" ]; check "every daemon that ran before runs from $OLD" $? "$bad_d"
[ -z "$lost" ]; check "every service that ran before is up" $? "$lost"
[ -z "$new_red" ]; check "verify has no new red line" $? "$new_red"
$BOLDOS update --json 2>/dev/null | jq -e '.data.txn == null and .data.last.to == $v' --arg v "$V" >/dev/null; check "no switch is open, and the last one was to $V" $?
! launchctl print "system/$DEADMAN" >/dev/null 2>&1; check "the dead-man's job is gone" $?

if [ "$fails" = 0 ]; then echo "gap-rollback: all passed. Files: $OUT"; else echo "gap-rollback: $fails FAILED. Files: $OUT"; fi
echo "To take $V again: sudo sed -i '' '/^$(printf %s "$V" | sed 's/\./\\./g')\$/d' $L/anchor/bad-versions"
[ "$fails" = 0 ]
