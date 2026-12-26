#!/bin/bash
# boldos/tests/integration.sh — the Rust Bold against the vendored s6, end to end, in a temp dir.
# docs/parts/supervisor.md (the test is listed there). Never touches launchd, the real .state or any live
# port: a temp state dir under /tmp (short, for the 104-byte unix-socket limit), dummy services on
# 18701-18706, and BOLD_TEST_LAUNCHD_LOADED instead of `launchctl list`.
#
#   boldos/tests/integration.sh [path/to/bold]     (default: target/debug/bold-sup)
# Needs: vendor/s6/build.sh run once (vendor/s6/out/bin), cc, plutil, lsof, nc. No Node, no Python:
# the services and the load client are vendor/s6/qualify/qhelper.c (compiled into the temp dir), the
# registry is JSON (--registry-json), and the control socket is spoken with nc -U (replies read with
# plutil -extract); `bold-sup status` and `bold-sup responsible` are Bold's own commands.
#
# Scenarios (the brief's letters; s6-svscan is gone, so c+d are "kill -9 Bold"):
#   a  boot: services come up in waves (core at once, useful behind the load gate) and get ready
#   b  kill -9 a service: restarted; the backoff grows; a pause after 5 failures
#   c  kill -9 Bold: services keep their pids; a new Bold adopts every supervisor, spawns none
#   e  kill -9 a service's s6-supervise: the orphan guard leaves exactly one listener
#   g  a timer fires on its grid slot, not at boot
#   h  the control verbs status/start/stop/restart against the Rust Bold (`bold-sup status`, then nc -U)
#   u  upgrade Bold (swap the binary, restart it) under load: 0 ECONNREFUSED
#   +  health probe restarts a hung service; RSS cap restarts a leaker; ONE RULE rows untouched;
#      orphan-guard negative control (guard disabled → a second copy appears)
#   t  TCC disclaim (step 4, opt-in since 2026-12-13): a `disclaim: true` row is its own responsible
#      process (`bold-sup responsible`); a row with no `disclaim` (default false) keeps ours
#   d4 step 4 supervisor features (docs/history/architecture-v0.1.md section 7): `exe` in status (the qhelper path,
#      null when stopped); a cmd `ready` probe gates an `after` dependent; a cmd `health` probe that
#      fails 3 times restarts the row; `bold-sup drain --json` stops rows in reverse `after` order, all
#      `stopped`, Bold stays up, rows stay down; `bold-sup reload` picks up a row added to the registry
#      JSON. Own Bold and state dir (ports 18709-18711). BOLD_IT_ONLY=d4 runs it alone.
#   k  the control socket's peer check (docs/history/architecture-v0.1.md section 15): with BOLD_TEST_ROOT_ONLY=1 (the
#      `_boldsvc` role) a non-root peer may ask `status` but is refused every changing verb; the same Bold
#      without the hook (a personal tree) lets its owner change state. Own Bold and state dir, no ports.
#      BOLD_IT_ONLY=k runs it alone.
#   g  the resource guard (docs/parts/guard.md): nice and rlimits per `priority` and `limits` at spawn;
#      a row over its daily write budget is throttled, then stopped, with events; under a faked critical
#      memory pressure the background row is shed first, then the normal one, never the control row; pressure
#      back to normal brings them back, last shed first. Own Bold and state dir (ports 18712-18714),
#      BOLD_GUARD_SCALE=0.05 for short guard times. BOLD_IT_ONLY=g runs it alone.
#   w  the causal write stop and pcontrol (docs/parts/guard.md): a row whose writes show only in the volume counter is
#      stopped only if freezing it (SIGSTOP, twice) stops the counter (a fake counter file, BOLD_TEST_GUARD_VOLUME_FILE);
#      negative control: the writer is outside the row, so the row is not stopped; a supervisor killed in the middle
#      of a freeze thaws the row at its next start; a manual start lifts the stop; `background` and `pcontrolKill` rows
#      carry the `taskpolicy -P kill` mark (status pcontrolMarked); a SIGKILL of a marked row under low swap
#      (<state>/box-resources/swap) is a shed, not a failure. Two own Bolds. BOLD_IT_ONLY=w runs it alone.
#   pb the pcontrol ballast (docs/parts/guard.md): an 8 MB `bold-sup safety-ballast` child of Bold under taskpolicy -P kill,
#      marked, untouched by a faked critical pressure; a SIGKILL (sent by the test, standing in for the kernel) is
#      `spent` with a guard.pc_ballast event and is not refilled while free disk is low (negative control), then
#      comes back with room; a ballast left by a killed Bold is ended by the next one; shutdown ends it. Own Bold,
#      own state, no ports. BOLD_IT_ONLY=pb runs it alone.
#   lb a lifeboat kill (docs/history/resource-guard-full.md, "Lifeboat kills"): a SIGKILL of a row whose pid and start time are on an armed
#      `kill` line of the lifeboat log (<state>/box-resources/lifeboat/lifeboat.jsonl, written by the test) is held,
#      counts no failure, and stays held while the memory guard reads critical (BOLD_TEST_GUARD_AVAIL_FILE), then starts
#      again; negative controls: a line with the pid and another start time, and no line, count a failure and
#      restart. Own Bold, own state, no ports. BOLD_IT_ONLY=lb runs it alone.
#   p  slow guard spawns (docs/history/architecture-v0.1.md section 15): a fake ioreg and taskpolicy that sleep 5 s run on the
#      worker thread; `status` answers in < 1 s and `svc stop` in < 2 s meanwhile. BOLD_IT_ONLY=p runs it alone.
#   us a stop by request (2026-12-14, round-2 review #13 and #11): state.json cannot be written (its temp name is taken
#      by a directory), the stop still acts, its reply says `persisted: false`, `status` shows `daemon.persistError`, the
#      next tick saves it once the write works, and after kill -9 of Bold the row stays stopped. `restart --keep-stopped`
#      leaves a stopped row stopped and restarts a running one; a plain restart still starts it (control). Own Bold, own
#      state, no ports. BOLD_IT_ONLY=us runs it alone.
#   sd shutdown with a row whose supervisor outlives the wait (about 2 min): ok:false, notStopped, Bold stays up and keeps the
#      tree (2026-12-14, round-3 review #28). Own Bold, own state, no ports. BOLD_IT_ONLY=sd runs it alone.
#   tf a taskpolicy that fails: no successful throttle event, a guard.write.throttle event with result failed, nothing recorded as lowered
#      (2026-12-14, round-3 review #29). Own Bold, own state, no ports. BOLD_IT_ONLY=tf runs it alone.
#   rr a reload removes a row whose supervisor outlives the reload's wait (2026-12-14, round-4 review, Astra #24): the
#      reload answers within its one bounded wait, the row is kept retiring (service dir in place, a pending row.remove),
#      and once its supervisor exits the removal completes. Own Bold, own state, no ports. BOLD_IT_ONLY=rr runs it alone.
#   ux a row with `user` and `group` runs as them (the test's own uid: the tests are not root), keeps its pid, and its cmd
#      ready probe runs as them; a row naming another uid is refused (failed, never run). Own Bold, own state, no ports.
#      BOLD_IT_ONLY=ux runs it alone.
#   db two reasons to stay down, and timers: a row that is shed and write-stopped comes back only when both are over; a row
#      stopped by request that is over its cap while it ends stays stopped; a timer that was held, shed, write-stopped or
#      killed over its cap runs on its slots only, never in a loop, and not while it is held down (2026-12-22). Own Bold,
#      own state (a seeded guard.json), no ports. BOLD_IT_ONLY=db runs it alone.
#   hp two rows whose http health accepts and never answers (2026-12-22): `status` answers in < 1 s all the time, and each
#      row is restarted after three failures. Own Bold, own state (ports 18712-18713). BOLD_IT_ONLY=hp runs it alone.
#   fd a full disk (2026-12-24): the state is on a small disk image with no free block. A Bold that starts there after a
#      "reboot" (every process killed) deletes its ballast and starts its rows; a reload that removes a row works; a row
#      whose service dir cannot be written is taken in by a later tick. Own Bold, own state, no ports. BOLD_IT_ONLY=fd
#      runs it alone.
#   rs restarts (2026-12-24): a hung server that ignores SIGTERM is killed at its stop grace, after three failed health
#      probes and after a restart by request; one that needs time to stop gets it; a stop of a hung server holds, also while s6 cannot write its status file. A row in
#      its cool-off (with no `ready` probe) reads backoff and holds the row `after` it, and a start ends the wait. Own
#      Bold, own state, no ports. BOLD_IT_ONLY=rs runs it alone.
#   fh the socket holder of a release before 2026-12-24 (`scan/_fdholder`, live): the first start of this Bold ends it and
#      moves its service dir away. Own Bold, own state, no ports. BOLD_IT_ONLY=fh runs it alone.
set -u
REPO="$(cd "$(dirname "$0")/../.." && pwd)"
BOLD_SRC="${1:-$REPO/target/debug/bold-sup}"
S6="${BOLD_TEST_S6_BIN:-$REPO/vendor/s6/out/bin}"   # vendor/s6/qualify.sh points this at its candidate build
T="$(cd "$(mktemp -d /tmp/bold.XXXXXX)" && pwd -P)"   # physical: lsof reports /private/tmp
STATE="$T/s"
SOCK="$STATE/sup/sock"
BOLD="$T/bold"            # a copy, so the upgrade scenario can swap it
cp "$BOLD_SRC" "$BOLD"
QH="$T/qhelper"   # the services, and the load client
cc -Wall -Wextra "$REPO/vendor/s6/qualify/qhelper.c" -o "$QH" || { echo "qhelper.c did not compile" >&2; exit 2; }
PASS=0; FAIL=0; RESULTS="$T/results.txt"; : > "$RESULTS"
BOLD_PID=""
REG_ARGS=(--registry-json "$T/reg.json")
PORTS="18701 18702 18703 18704 18705 18706 18709 18710 18711 18712 18713 18714"

say() { printf '%s\n' "$*" | tee -a "$RESULTS"; }
ok() { PASS=$((PASS + 1)); say "  PASS $*"; }
bad() { FAIL=$((FAIL + 1)); say "  FAIL $*"; }
check() { local what="$1"; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
# req <json>: one request on the control socket, the reply line on stdout.
req() { printf '%s\n' "$1" | nc -U -w 130 "$SOCK" 2>/dev/null; }
# jf <keypath>: a value out of JSON on stdin (plutil raw: a string bare, an array as its length); null when absent.
jf() { local v; if v=$(plutil -extract "$1" raw -o - - 2>/dev/null); then printf '%s\n' "$v"; else echo null; fi; }
q() { req "$1" | jf "$2"; }
child() { # child <id> <field>: a field of one child in the status reply
  local doc n i; doc=$(req '{"verb":"status"}'); n=$(printf '%s' "$doc" | jf children)
  case "$n" in null|"") echo null; return ;; esac
  for ((i = 0; i < n; i++)); do
    if [ "$(printf '%s' "$doc" | jf "children.$i.id")" = "$1" ]; then printf '%s' "$doc" | jf "children.$i.$2"; return; fi
  done
  echo null
}
ctl() { q "{\"verb\":\"$1\",\"id\":\"$2\",\"timeoutS\":30}" ok; }
now() { "$QH" now; }
stopped_and_closed() { [ "$(child svc-c state)" = stopped ] && ! nc -z 127.0.0.1 18703; }
restarted_from() { local p; p=$(pid_of "$1"); [ "$p" != null ] && [ "$p" != "$2" ] && is_state "$1" running; }
bs() { "$BOLD" status "$@" --tree bold --state "$STATE" --root "$REPO" --s6-bin "$S6"; }
until_t() { # until_t <timeout s> <cmd...>: poll every 0.2 s
  local end=$(( $(date +%s) + $1 )); shift
  while ! "$@" >/dev/null 2>&1; do [ "$(date +%s)" -ge "$end" ] && return 1; sleep 0.2; done
}
is_state() { [ "$(child "$1" state)" = "$2" ]; }
pid_of() { child "$1" pid; }
listeners() { lsof -nP -iTCP:"$1" -sTCP:LISTEN -t 2>/dev/null | sort -u; }
# Every process whose cwd is under $T (supervisors, loggers, services): ours alone.
our_pids() { lsof -nP -d cwd -Fpn 2>/dev/null | awk -v t="$T/" '/^p/{p=substr($0,2)} /^n/{ if (index(substr($0,2), t)==1) print p }' | sort -u; }
sup_count() { lsof -nP -a -c s6-superv -d cwd -Fn 2>/dev/null | grep -c "^n$STATE/sup/scan/"; }
sup_pid_for() { lsof -nP -a -c s6-superv -d cwd -Fpn 2>/dev/null | awk -v d="$STATE/sup/scan/$1" '/^p/{p=substr($0,2)} /^n/{ if (substr($0,2)==d) print p }'; }

daemon_is_up() { [ "$(q '{"verb":"status"}' daemon.pid)" = "$BOLD_PID" ]; }
start_bold() { # start_bold [extra env assignments...]
  # BOLD_PC_BALLAST_MB=0: no 1.5 GB pcontrol ballast per test Bold on a dev box; scenario pb turns on an 8 MB one.
  env BOLD_TEST_LAUNCHD_LOADED=com.example.test-loaded BOLD_TICK_MS=500 BOLD_HEALTH_MS=1000 BOLD_GRACE_MS=2000 BOLD_PC_BALLAST_MB=0 "$@" \
    "$BOLD" --tree bold --state "$STATE" --root "$REPO" --s6-bin "$S6" "${REG_ARGS[@]}" >> "$T/bold.log" 2>&1 &
  BOLD_PID=$!
  until_t 30 daemon_is_up
}

cleanup() {
  q '{"verb":"shutdown"}' >/dev/null 2>&1
  sleep 1
  [ -n "$BOLD_PID" ] && kill "$BOLD_PID" 2>/dev/null
  local left; left="$(our_pids)"
  [ -n "$left" ] && kill -9 $left 2>/dev/null
  for p in $PORTS; do
    for x in $(listeners $p); do # only ever our own dummies: their cwd is $T
      lsof -nP -a -p "$x" -d cwd -Fn 2>/dev/null | grep -q "^n$T" && kill -9 "$x" 2>/dev/null
    done
  done
  mount | grep -q " on $T/vol " && hdiutil detach -quiet -force "$T/vol"
  say "temp dir kept for inspection: $T"
}
trap cleanup EXIT

for p in $PORTS; do
  case "${BOLD_IT_ONLY:-}" in k|pb|lb|us|sd|tf|rr|ux|db|fd|rs|fh) break;; esac   # these scenarios bind no port
  if nc -z 127.0.0.1 $p 2>/dev/null; then echo "port $p is in use; refusing to run" >&2; exit 2; fi
done
[ -x "$S6/s6-supervise" ] || { echo "no $S6/s6-supervise: run vendor/s6/build.sh" >&2; exit 2; }

# load_field <file> <keypath>: a value out of a `qhelper load` result (an absent errs.* key is 0; anything else missing, or a result with ok not > 0, is "invalid").
# Only an absent errs.* key means "none" (0). A missing or unparseable result, or one whose `ok` is not a
# number > 0, prints "invalid" so no "= 0" check can pass on a load run that never ran.
load_field() {
  local v ok; ok=$(jf ok < "$1")
  case "$ok" in ''|*[!0-9]*) echo invalid; return;; esac
  [ "$ok" -gt 0 ] || { echo invalid; return; }
  v=$(jf "$2" < "$1")
  case "$2" in errs.*) [ "$v" = null ] && v=0;; esac
  [ "$v" = null ] && v=invalid
  printf '%s\n' "$v"
}
# The responsible process of this shell. Headless (ssh, an agent shell) it is $$ itself, and then every
# "is its own responsible process" check reads self=yes whether or not the disclaim worked: check_self
# prints a NOTE there instead of counting a pass.
OURS=$("$BOLD" responsible $$ | sed -n 's/.* responsible=\([0-9]*\) .*/\1/p')
check_self() {
  if [ "$OURS" != "$$" ]; then check "$@"; else say "  NOTE not counted (headless: every pid is its own responsible process): $1"; fi
}
# d4: step 4 supervisor features: exe in status, a cmd ready probe gating `after`, a cmd health probe
# (three failures restart), drain (reverse `after` order, rows stay down, Bold stays up), reload.
# Own Bold, own state dir, ports 18709-18711. Flag files under $T/w4 drive the probes.
bsd() { "$BOLD" "$@" --tree bold --state "$STATE" --root "$REPO" --s6-bin "$S6"; }
pid_not() { local p; p=$(pid_of d4-dep); [ "$p" != null ] && [ "$p" != "$1" ]; }
has_row() { [ "$(child "$1" id)" = "$1" ]; }
scenario_d4() {
  say "== d4: exe, cmd ready gates after, cmd health restarts, drain order, reload (own Bold, own state)"
  STATE="$T/s4"; SOCK="$STATE/sup/sock"; mkdir -p "$T/w4"
  local W="$T/w4" ROW_BASE ROW_DEP
  ROW_BASE="{ \"id\": \"d4-base\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"bind\": \"loopback\", \"cwd\": \"$W\", \"tier\": \"core\",
    \"port\": 18709, \"ready\": { \"cmd\": [\"test\", \"-f\", \"$W/go\"], \"timeoutS\": 5, \"everyS\": 1 }, \"run\": [\"$QH\", \"svc\"], \"env\": { \"PORT\": \"18709\" } }"
  ROW_DEP="{ \"id\": \"d4-dep\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"bind\": \"loopback\", \"cwd\": \"$W\", \"tier\": \"core\", \"after\": [\"d4-base\"],
    \"port\": 18710, \"ready\": { \"port\": 18710, \"http\": \"/\" }, \"health\": { \"cmd\": [\"test\", \"-f\", \"$W/hok\"], \"timeoutS\": 5, \"everyS\": 1 },
    \"run\": [\"$QH\", \"svc\"], \"env\": { \"PORT\": \"18710\" } }"
  printf '{ "format": 1, "rows": [ %s, %s ] }\n' "$ROW_BASE" "$ROW_DEP" > "$T/reg4.json"
  : > "$W/hok"; rm -f "$W/go"
  REG_ARGS=(--registry-json "$T/reg4.json")
  start_bold
  sleep 6
  say "  before the flag: d4-base $(child d4-base state) — $(child d4-base why); d4-dep $(child d4-dep state)"
  check "d4: cmd ready fails (no flag): d4-dep does not start" bash -c "[ '$(child d4-dep state)' != running ] && [ '$(child d4-dep pid)' = null ]"
  check "d4: d4-base is not reported ready while the cmd fails" bash -c "[ '$(child d4-base state)' != running ]"
  : > "$W/go"
  check "d4: flag created: d4-base becomes running" until_t 60 is_state d4-base running
  check "d4: and then the after-dependent d4-dep starts" until_t 60 is_state d4-dep running
  local PB PD
  PB=$(pid_of d4-base); PD=$(pid_of d4-dep)
  say "  exe d4-base=$(child d4-base exe) (want $QH)"
  check "d4: status exe of a running row is the real path of the qhelper binary" test "$(child d4-base exe)" = "$QH"
  check "d4: exe is the same for the second running row" test "$(child d4-dep exe)" = "$QH"

  # health: remove the flag; three failures (everyS 1) restart d4-dep
  rm -f "$W/hok"
  check "d4: cmd health failing 3 times restarts d4-dep (pid $PD changes)" until_t 40 pid_not "$PD"
  : > "$W/hok"
  until_t 30 is_state d4-dep running
  check "d4: d4-dep is running again after the restart" is_state d4-dep running
  check "d4: the base row (health-free) kept its pid ($PB)" test "$(pid_of d4-base)" = "$PB"

  # drain
  local DR
  DR=$(bsd drain --json); local RC=$?
  printf '%s\n' "$DR" > "$T/drain4.json"
  say "  drain reply: $(printf '%s' "$DR" | tr -d '\n ' | cut -c1-300)"
  check "d4: bold-sup drain --json exits 0" test "$RC" = 0
  check "d4: drain order: the dependent d4-dep is first in the reply" test "$(printf '%s' "$DR" | jf rows.0.id)" = d4-dep
  check "d4: drain order: d4-base is second" test "$(printf '%s' "$DR" | jf rows.1.id)" = d4-base
  check "d4: every row reports stopped" bash -c "[ '$(printf '%s' "$DR" | jf rows.0.result)' = stopped ] && [ '$(printf '%s' "$DR" | jf rows.1.result)' = stopped ]"
  check "d4: both listeners are gone" bash -c "! nc -z 127.0.0.1 18709 && ! nc -z 127.0.0.1 18710"
  local ST; ST=$(bsd status)
  check "d4: Bold still answers bold-sup status after the drain" bash -c "printf '%s' '$ST' | grep -q d4-base"
  check "d4: the supervisor daemon is still the same process" daemon_is_up
  sleep 4
  check "d4: rows stay stopped (4 s later: d4-base $(child d4-base state), d4-dep $(child d4-dep state))" bash -c "[ '$(child d4-base state)' = stopped ] && [ '$(child d4-dep state)' = stopped ]"
  check "d4: exe of a stopped row is null" test "$(child d4-base exe)" = null
  check "d4: still no listener on 18710 (not restarted by the tick)" bash -c "! nc -z 127.0.0.1 18710"

  # reload: add a row to the registry JSON
  local ROW_NEW
  ROW_NEW="{ \"id\": \"d4-new\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"bind\": \"loopback\", \"cwd\": \"$W\", \"tier\": \"core\",
    \"port\": 18711, \"ready\": { \"port\": 18711, \"http\": \"/\" }, \"run\": [\"$QH\", \"svc\"], \"env\": { \"PORT\": \"18711\" } }"
  check "d4: before reload the registry has no d4-new" test "$(child d4-new state)" = null
  printf '{ "format": 1, "rows": [ %s, %s, %s ] }\n' "$ROW_BASE" "$ROW_DEP" "$ROW_NEW" > "$T/reg4.json"
  local RL RRC
  RL=$(bsd reload --json); RRC=$?
  say "  reload reply: $(printf '%s' "$RL" | tr -d '\n ' | cut -c1-300)"
  check "d4: bold-sup reload --json exits 0 and says ok" bash -c "[ $RRC = 0 ] && [ '$(printf '%s' "$RL" | jf ok)' = true ]"
  check "d4: the reload reply lists d4-new" bash -c "printf '%s' '$RL' | tr -d '\n ' | grep -q d4-new"
  check "d4: status shows the new row after reload" until_t 10 has_row d4-new
  say "  d4-new after reload: $(child d4-new state)"
  # the drain stays in force: the row the reload added is held stopped too, status says so, and undrain ends it
  sleep 4
  check "d4: a row added by a reload while drained stays stopped (state $(child d4-new state))" test "$(child d4-new state)" = stopped
  check "d4: status shows drained: true and a drain time" bash -c "[ '$(req '{"verb":"status"}' | jf daemon.drained)' = true ] && [ '$(req '{"verb":"status"}' | jf daemon.drainedAt)' != null ]"
  check "d4: the new row and an old row report drained: true" bash -c "[ '$(child d4-new drained)' = true ] && [ '$(child d4-base drained)' = true ]"
  check "d4: bold-sup undrain exits 0" bsd undrain
  check "d4: after undrain d4-new starts" until_t 60 is_state d4-new running
  check "d4: after undrain drained is false and d4-base starts" bash -c "[ '$(req '{"verb":"status"}' | jf daemon.drained)' = false ]" 
  check "d4: d4-base is running again after undrain" until_t 60 is_state d4-base running

  local SH CODE
  SH=$(bsd shutdown --json | jf ok)   # the CLI an update's clean supervisor restart uses
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"
  wait "$BOLD_PID" 2>/dev/null; CODE=$?
  sleep 1
  check "d4: shutdown answered ok and Bold exited 0 (code $CODE)" test "$SH" = true -a "$CODE" = 0
  check "d4: nothing of the tree is left running ($(our_pids | wc -l | tr -d ' ') processes)" test -z "$(our_pids)"
  BOLD_PID=""
}


# g: the resource guard. Pressure is faked through the percent of memory available (`avail`: 3 is critical, 80 is normal);
# kern.memorystatus_vm_pressure_level reads 1 on a calm box.
gw_flag() { [ "$(req '{"verb":"status"}' | jf "guard.rows.$1.$2")" = true ]; }
grow() { # grow <id>: the index of a row in status.guard.rows
  local doc n i; doc=$(req '{"verb":"status"}'); n=$(printf '%s' "$doc" | jf guard.rows)
  for ((i = 0; i < n; i++)); do [ "$(printf '%s' "$doc" | jf "guard.rows.$i.id")" = "$1" ] && { echo "$i"; return; }; done
  echo 99
}
avail() { echo "$1" > "$STATE/box-resources/avail"; } # the percent available, read in place of kern.memorystatus_level
free() { echo "$1" > "$STATE/box-resources/free"; } # the free bytes, read in place of statvfs (the ballast)
ballast_mb() { local f="$STATE/sup/ballast/supervisor.ballast"; [ -e "$f" ] && echo $(( $(stat -f %z "$f") / 1048576 )) || echo 0; }
nice_of() { ps -o nice= -p "$1" 2>/dev/null | tr -d ' '; }
scenario_g() {
  say "== g: resource guard: priority, limits, write budget, memory shed (own Bold, own state)"
  STATE="$T/sg"; SOCK="$STATE/sup/sock"; mkdir -p "$T/wg" "$STATE/box-resources"
  local W="$T/wg" R
  R="{ \"format\": 1, \"rows\": [
    { \"id\": \"g-ctl\", \"priority\": \"control\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"bind\": \"loopback\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"port\": 18712, \"ready\": { \"port\": 18712, \"http\": \"/\" }, \"run\": [\"$QH\", \"svc\"], \"env\": { \"PORT\": \"18712\" } },
    { \"id\": \"g-norm\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"bind\": \"loopback\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"port\": 18713, \"ready\": { \"port\": 18713, \"http\": \"/\" }, \"run\": [\"/bin/sh\", \"-c\", \"ulimit -n > $W/lim-norm; ulimit -u >> $W/lim-norm; exec $QH svc\"], \"env\": { \"PORT\": \"18713\" } },
    { \"id\": \"g-bg\", \"priority\": \"background\", \"limits\": { \"nofile\": 1024, \"nproc\": 300 }, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"bind\": \"loopback\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"port\": 18714, \"ready\": { \"port\": 18714, \"http\": \"/\" }, \"run\": [\"/bin/sh\", \"-c\", \"ulimit -n > $W/lim-bg; ulimit -u >> $W/lim-bg; exec $QH svc\"], \"env\": { \"PORT\": \"18714\" } },
    { \"id\": \"g-w\", \"priority\": \"control\", \"writeBudgetGbDay\": 0.001, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"$QH\", \"write\", \"$W/wfile\", \"64\"] },
    { \"id\": \"g-grp\", \"priority\": \"control\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"sleep 300 & echo \$! > $W/grp1; (trap '' TERM; exec sleep 301) & echo \$! > $W/grp2; wait\"] },
    { \"id\": \"g-kid\", \"priority\": \"control\", \"writeBudgetGbDay\": 0.001, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"while :; do $QH write $W/kfile 64 & p=\$!; sleep 3; kill \$p; wait \$p; done\"] },
    { \"id\": \"g-sw\", \"priority\": \"control\", \"writeBudgetGbDay\": 0.001, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"while :; do dd if=/dev/zero of=$W/swfile bs=1m count=8 2>/dev/null; sync; rm -f $W/swfile; done\"] },
    { \"id\": \"g-cap\", \"priority\": \"control\", \"rssCapMb\": 4, \"stopGraceS\": 4, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"trap '' TERM; exec awk 'BEGIN { s = sprintf(\\\"%30000000s\\\", \\\"x\\\"); while (1) system(\\\"sleep 1\\\") }'\"] },
    { \"id\": \"g-stale\", \"priority\": \"control\", \"rssCapMb\": 4, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"sleep 12; exec awk 'BEGIN { s = sprintf(\\\"%30000000s\\\", \\\"x\\\"); while (1) system(\\\"sleep 1\\\") }'\"] },
    { \"id\": \"g-fail\", \"priority\": \"control\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"exit 78\"] }"
  # g-rm: removed from the registry while running, then reload (the rmreap scenario below)
  local RBASE="$R" ROWRM
  ROWRM="{ \"id\": \"g-rm\", \"priority\": \"control\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sh\", \"-c\", \"sleep 302 & echo \$! > $W/grm1; (trap '' TERM; exec sleep 303) & echo \$! > $W/grm2; wait\"] }"
  R="$RBASE, $ROWRM ] }"
  printf '%s\n' "$R" > "$T/regg.json"
  avail 80; free 10000000000
  REG_ARGS=(--registry-json "$T/regg.json")
  # BOLD_HEALTH_MS=30000 is the production cadence: the guard must still sample often (its own cadence).
  start_bold BOLD_GUARD_SHED_MIN_MB=0 BOLD_GUARD_SCALE=0.05 BOLD_GROUP_GRACE_MS=1500 BOLD_HEALTH_MS=30000 BOLD_TEST_GUARD_AVAIL_FILE="$STATE/box-resources/avail" BOLD_BALLAST_MB=64 BOLD_TEST_GUARD_FREE_FILE="$STATE/box-resources/free"
  for r in g-ctl g-norm g-bg; do check "g: $r is running" until_t 60 is_state "$r" running; done
  local PC PN PB BN
  PC=$(pid_of g-ctl); PN=$(pid_of g-norm); PB=$(pid_of g-bg); BN=$(nice_of "$BOLD_PID")
  say "  nice: Bold $BN, g-ctl $(nice_of "$PC"), g-norm $(nice_of "$PN"), g-bg $(nice_of "$PB"); limits norm [$(tr '\n' ' ' < "$W/lim-norm")] bg [$(tr '\n' ' ' < "$W/lim-bg")]"
  check "g: a control row keeps the supervisor's nice ($BN)" test "$(nice_of "$PC")" = "$BN"
  check "g: a normal row runs at nice 5" test "$(nice_of "$PN")" = 5
  check "g: a background row runs at nice 10" test "$(nice_of "$PB")" = 10
  # pcontrol: a background row starts under `taskpolicy -P kill`; a normal row does not (negative control).
  local MK; MK() { req '{"verb":"status"}' | jf "guard.rows.$(grow "$1").$2"; }
  # g-bg's run is `sh -c '...; exec qhelper'`: the second exec drops the mark (observed 2026-12-11), so the check that a
  # background row IS marked is on a direct program in scenario w (w-mk). Here: status says it should be.
  check "g: status says the background row should be marked" test "$(MK g-bg pcontrolKill)" = true
  check "g: a normal row has no mark (negative control)" test "$(MK g-norm pcontrolMarked)" = false -a "$(MK g-norm pcontrolKill)" = false
  check "g: a control row has no mark" test "$(MK g-ctl pcontrolMarked)" = false
  # a stale status (the test Mac, 2026-12-11: a full disk kept s6-supervise from writing supervise/status, s6-svstat said "down"
  # for a 44 GB row and the guard skipped it): g-stale sleeps 12 s, then holds more than its 4 MB cap. Its status file is
  # overwritten with an all-zero "down" status while it sleeps; the guard must still find it (the children of its s6-supervise).
  check "g: g-stale is running" until_t 60 is_state g-stale running
  GST_PID=$(pid_of g-stale)
  # A read-only supervise/ directory is the full disk: s6-supervise cannot create supervise/status.new, so it cannot
  # refresh the file (without it the daemon's own `u` to a row it thinks is down makes s6 rewrite the status, and heals it).
  head -c 35 /dev/zero > "$STATE/sup/scan/g-stale/supervise/status"
  chmod 555 "$STATE/sup/scan/g-stale/supervise"
  check "g: g-stale's status file now reads down (pid 0)" bash -c "[ \"\$(od -An -tx1 -j24 -N8 '$STATE/sup/scan/g-stale/supervise/status' | tr -d ' \n')\" = 0000000000000000 ]"
  local NP; NP=$(( $(ulimit -u) - 256 ))
  check "g: default limits: nofile 4096, nproc the supervisor's minus 256 ($NP)" test "$(tr '\n' ' ' < "$W/lim-norm")" = "4096 $NP "
  check "g: row limits: nofile 1024, nproc 300" test "$(tr '\n' ' ' < "$W/lim-bg")" = "1024 300 "

  # a row that forks children: stop ends the whole process group (s6 signals only the main pid).
  check "g: g-grp is running with two background children" until_t 30 bash -c "[ -s '$W/grp2' ] && kill -0 \$(cat '$W/grp1') && kill -0 \$(cat '$W/grp2')"
  local G1 G2; G1=$(cat "$W/grp1"); G2=$(cat "$W/grp2")
  check "g: stop g-grp" test "$(ctl stop g-grp)" = true
  check "g: stop reported done: no child of g-grp is left ($G1 SIGTERM, $G2 ignores SIGTERM: SIGKILL after the group grace)" bash -c "! kill -0 $G1 2>/dev/null && ! kill -0 $G2 2>/dev/null"

  # a row REMOVED from the registry while running: reload releases it, its whole group must end (the
  # registry no longer has the row when ./finish runs: before 2026-12-11 finish returned early, children lived on).
  check "g: g-rm is running with two background children" until_t 30 bash -c "[ -s '$W/grm2' ] && kill -0 \$(cat '$W/grm1') && kill -0 \$(cat '$W/grm2')"
  local M1 M2; M1=$(cat "$W/grm1"); M2=$(cat "$W/grm2")
  check "g: g-rm has a pid record before the removal" test -s "$STATE/sup/svc/g-rm.pid"
  printf '%s\n' "$RBASE ] }" > "$T/regg.json"
  check "g: reload after removing g-rm answers ok" test "$(bsd reload --json | jf ok)" = true
  check "g: removal: no child of g-rm is left ($M1 SIGTERM, $M2 ignores SIGTERM: SIGKILL after the grace)" bash -c "! kill -0 $M1 2>/dev/null && ! kill -0 $M2 2>/dev/null"
  check "g: removal: event row.remove names g-rm" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"row.remove\"' | grep -q g-rm"
  check "g: removal: the .pid and .intent records are gone" bash -c "[ ! -e '$STATE/sup/svc/g-rm.pid' ] && [ ! -e '$STATE/sup/svc/g-rm.intent' ]"
  check "g: removal: the service dir was moved aside" bash -c "[ ! -e '$STATE/sup/scan/g-rm' ] && ls '$STATE'/sup/removed/g-rm.* >/dev/null 2>&1"

  # stopped by request, removed, added again under the same id: it must start (before 2026-12-11 state.json's
  # stopped list kept it down forever; on the test Mac every second stress run measured a row that never ran).
  local ROWRE
  ROWRE="{ \"id\": \"g-re\", \"priority\": \"control\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\", \"run\": [\"/bin/sleep\", \"304\"] }"
  printf '%s\n' "$RBASE, $ROWRE ] }" > "$T/regg.json"
  check "g: g-re added" test "$(bsd reload --json | jf ok)" = true
  check "g: g-re is running" until_t 30 is_state g-re running
  check "g: stop g-re by request" test "$(ctl stop g-re)" = true
  printf '%s\n' "$RBASE ] }" > "$T/regg.json"
  check "g: g-re removed" test "$(bsd reload --json | jf ok)" = true
  check "g: removal forgets stopped-by-request" bash -c "! grep -q '\"g-re\"' '$STATE/sup/state.json'"
  printf '%s\n' "$RBASE, $ROWRE ] }" > "$T/regg.json"
  check "g: g-re added again" test "$(bsd reload --json | jf ok)" = true
  check "g: g-re added again under the same id starts" until_t 30 is_state g-re running

  # write budget: 64 KiB fsynced 4 times a second against a 1 MB budget: throttled, then stopped at 2 MB, with events.
  local GW; GW=$(grow g-w)
  check "g: g-w over its write budget is throttled" until_t 40 gw_flag "$GW" throttled
  check "g: g-w at twice its budget is stopped" until_t 40 gw_flag "$GW" stopped
  check "g: and its state reads stopped" until_t 20 is_state g-w stopped
  sleep 3
  check "g: the tick does not start it again (state $(child g-w state))" is_state g-w stopped
  check "g: events guard.write.throttle and guard.write.stop were written" bash -c "cat '$STATE'/events/sup/*.jsonl | grep -q '\"guard.write.throttle\"' && cat '$STATE'/events/sup/*.jsonl | grep -q '\"guard.write.stop\"'"

  # write budget over CHILDREN: g-kid's main process (sh) writes nothing; each child it spawns writes ~0.75 MB in 3 s
  # and is killed. Before 2026-12-11 the guard sampled every 30 s and the dead children's bytes were never counted
  # (a real writer row showed writtenBytes 167936 after 150 s, throttled false).
  local GK; GK=$(grow g-kid)
  check "g: g-kid (short-lived writing children, its own pid writes nothing) is throttled" until_t 25 gw_flag "$GK" throttled
  check "g: g-kid is stopped at twice its budget" until_t 40 gw_flag "$GK" stopped
  local KB; KB=$(req '{"verb":"status"}' | jf "guard.rows.$GK.writtenBytes")
  check "g: g-kid counted at least 2 MB (twice its 1 MB budget) from its children ($KB bytes)" test "${KB%.*}" -ge 2000000

  # write budget over SHORT-LIVED writers (the m6 miss, 2026-12-11): g-sw runs `dd` 8 MB + sync + rm in a loop; each dd
  # exits between two samples, so no per-process counter ever shows its bytes (a row doing this wrote 256 MB per round
  # for 180 s and showed writtenBytes 1286144). The volume counter and the reaped-child time charge it (inferredBytes).
  local GS; GS=$(grow g-sw)
  check "g: g-sw's bytes come from the volume signal, labelled inferredBytes" until_t 40 bash -c "v=\$(printf %s \"\$(echo '{\"verb\":\"status\"}' | nc -U -w 5 '$SOCK')\" | plutil -extract guard.rows.$GS.inferredBytes raw -o - - 2>/dev/null); [ \"\${v%.*}\" -gt 0 ]"
  # inferred bytes alone no longer throttle or stop: past twice the budget, g-sw gets a pause test (its group is frozen and
  # the volume watched). On a loaded dev Mac the verdict may be either (the volume has other writers), so this scenario
  # checks the test ran and that a stop, if any, was proven; scenario w decides the verdict with a fake counter.
  gs_event() { cat "$STATE"/events/sup/*.jsonl | grep "\"$1\"" | grep -q g-sw; }
  check "g: g-sw (inferred bytes past twice its budget) gets a pause test" until_t 90 gs_event guard.write.pause_test
  sleep 2
  gs_rule() { # stopped only on measured bytes (written - inferred >= twice the budget) or on two passed pause tests
    local d w i st; d=$(req '{"verb":"status"}'); st=$(printf %s "$d" | jf "guard.rows.$GS.stopped")
    w=$(printf %s "$d" | jf "guard.rows.$GS.writtenBytes"); i=$(printf %s "$d" | jf "guard.rows.$GS.inferredBytes")
    [ "$st" = false ] || [ $(( ${w%.*} - ${i%.*} )) -ge 2000000 ] \
      || [ "$(cat "$STATE"/events/sup/*.jsonl | grep '"guard.write.pause_test"' | grep g-sw | grep -c '"passed":true')" -ge 2 ]; }
  check "g: g-sw is not stopped on inferred bytes alone (stopped only on measured bytes or two passed pause tests)" gs_rule

  # stop on a failed row (svc stop waited 30 s and failed: state stayed failed after the stop)
  check "g: g-fail exits 78 (config error) and ends failed" until_t 90 is_state g-fail failed
  local T0F; T0F=$(now)
  check "g: stop on the failed row answers ok" test "$(ctl stop g-fail)" = true
  check "g: and it reads stopped at once ($(( $(now) - T0F )) ms; state $(child g-fail state))" is_state g-fail stopped

  # footprint cap: a row that ignores SIGTERM and holds more than its cap is killed after its stop grace (r alone only sends TERM).
  local CP0 CT0; CP0=$(pid_of g-cap); CT0=$(now)
  check "g: g-cap (traps TERM, holds more than its 4 MB cap) runs (pid ${CP0:-none})" test -n "$CP0"
  check "g: g-cap is killed within its stop grace (4 s) plus a few seconds" until_t 30 bash -c "! kill -0 $CP0 2>/dev/null"
  check "g: guard.cap logged the escalation" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.cap\"' | grep -q '\"escalated\":true'"
  cap_new() { local p; p=$(pid_of g-cap); [ -n "$p" ] && [ "$p" != "0" ] && [ "$p" != "$CP0" ]; }
  check "g: g-cap came back as a new process" until_t 20 cap_new
  check "g: g-stale (status says down, process holds more than its cap) is restarted by the guard (pid $GST_PID)" until_t 40 bash -c "! kill -0 $GST_PID 2>/dev/null"
  chmod 755 "$STATE/sup/scan/g-stale/supervise"
  check "g: guard.cap names g-stale and says it was found in the process table" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.cap\"' | grep g-stale | grep -q 'process table'"
  # disk ballast: 64 MB of real blocks under <sup>/ballast: supervisor.ballast (32 MB), deleted in the critical band (< 1 GB
  # free), and keep.ballast (32 MB: half of a ballast under 128 MB), kept for the supervisor's own saves. Both are rebuilt
  # only above the 5 GB floor. The free bytes are faked (BOLD_TEST_GUARD_FREE_FILE). The 8 MB pieces spent on an ENOSPC state
  # save are ballast::tests (no real full disk here).
  check "g: the ballast is built, 32 MB + a 32 MB keep, at 10 GB free (now $(ballast_mb) MB)" until_t 30 bash -c "[ \"\$(stat -f %z '$STATE/sup/ballast/supervisor.ballast' 2>/dev/null)\" = 33554432 ] && [ \"\$(stat -f %z '$STATE/sup/ballast/keep.ballast' 2>/dev/null)\" = 33554432 ]"
  check "g: its blocks are real, not sparse ($(( $(stat -f %b "$STATE/sup/ballast/supervisor.ballast") * 512 / 1048576 )) MB allocated)" bash -c "[ \$(( \$(stat -f %b '$STATE/sup/ballast/supervisor.ballast') * 512 )) -ge 33554432 ]"
  free 2000000000; sleep 3
  check "g: at 2 GB free (low band) the ballast stays" test "$(ballast_mb)" = 32
  free 400000000
  check "g: at 400 MB free (critical) the ballast is deleted" until_t 20 bash -c "[ ! -e '$STATE/sup/ballast/supervisor.ballast' ]"
  check "g: the keep stays for the supervisor's own saves" test "$(stat -f %z "$STATE/sup/ballast/keep.ballast" 2>/dev/null)" = 33554432
  check "g: event guard.ballast reports the release and the freed bytes" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.ballast\"' | grep '\"action\":\"release\"' | grep -q '\"freed_bytes\":33554432'"
  free 3000000000; sleep 4
  check "g: at 3 GB free (low band, after a delete) it is not rebuilt" test "$(ballast_mb)" = 0
  free 9000000000
  check "g: back at 9 GB free it is built again" until_t 30 bash -c "[ \"\$(stat -f %z '$STATE/sup/ballast/supervisor.ballast' 2>/dev/null)\" = 33554432 ]"
  # memory: critical pressure sheds g-bg first, then g-norm; never g-ctl.
  avail 3
  check "g: critical pressure sheds the background row first" until_t 20 is_state g-bg stopped
  check "g: the normal row is still running right after (state $(child g-norm state))" is_state g-norm running
  check "g: then the normal row is shed" until_t 20 is_state g-norm stopped
  sleep 3
  check "g: the control row is never shed (state $(child g-ctl state), pid $(pid_of g-ctl) was $PC)" bash -c "[ '$(child g-ctl state)' = running ] && [ '$(pid_of g-ctl)' = '$PC' ]"
  check "g: status lists two shed rows" test "$(req '{"verb":"status"}' | jf guard.shed)" = 2
  check "g: the supervisor still answers under pressure" daemon_is_up
  avail 80
  check "g: pressure normal: the last shed (g-norm) comes back first" until_t 30 is_state g-norm running
  check "g: then g-bg comes back" until_t 30 is_state g-bg running
  check "g: events guard.shed and guard.restore were written" bash -c "cat '$STATE'/events/sup/*.jsonl | grep -q '\"guard.shed\"' && cat '$STATE'/events/sup/*.jsonl | grep -q '\"guard.restore\"'"

  # memory, the percent signal: the kernel level stays 1, only the percent available falls.
  check "g: control: at 80% available with the kernel level 1 the background row runs" is_state g-bg running
  avail 17; sleep 9
  check "g: 17% available is above the warn line: g-bg still runs" is_state g-bg running
  avail 12
  check "g: 12% available for 3 ticks (kernel level 1) sheds the background row" until_t 30 is_state g-bg stopped
  check "g: the normal row is not shed at warn (state $(child g-norm state))" is_state g-norm running
  check "g: the shed event names the signal and the percent" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.shed\"' | grep -q 'available 12%'"
  avail 20; sleep 9
  check "g: 20% is inside the hysteresis band: g-bg stays shed" is_state g-bg stopped
  avail 40
  check "g: 40% available and the kernel normal: g-bg comes back" until_t 30 is_state g-bg running

  local SH CODE
  SH=$(bsd shutdown --json | jf ok)
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"
  wait "$BOLD_PID" 2>/dev/null; CODE=$?
  sleep 1
  check "g: shutdown answered ok and Bold exited 0 (code $CODE)" test "$SH" = true -a "$CODE" = 0
  check "g: nothing of the tree is left running" test -z "$(our_pids)"
  BOLD_PID=""
}

# w: the causal write stop (a pause test) and pcontrol. The volume counter is a file (BOLD_TEST_GUARD_VOLUME_FILE) that a row, or an
# outside writer, raises 4 MB every ~0.1 s: the test decides who the writer is, deterministically.
wrow() { # wrow <id> <extra json fields> <run json array>
  printf '{ "id": "%s", "kind": "server", "managed": "sup", "expect": "up", "cwd": "%s", "tier": "core", %s "run": %s }' "$1" "$T/ww" "$2" "$3"
}
child_is() { [ "$(child "$1" "$2")" = "$3" ]; }
w_ev() { cat "$STATE"/events/sup/*.jsonl 2>/dev/null | grep "\"$1\"" | grep "$2"; }
scenario_w() {
  say "== w: the causal write stop (pause test), the outside-writer control, crash safety, pcontrol (own Bolds, own state)"
  local W="$T/ww" BUMP PM PU PK
  mkdir -p "$W"
  # ---- w1: the row IS the writer ----
  STATE="$T/sw"; SOCK="$STATE/sup/sock"; mkdir -p "$STATE/box-resources"
  echo 1000000000 > "$W/vol"
  local OWN="[\"/bin/sh\", \"-c\", \"while :; do /bin/sleep 0.1; n=\$(cat $W/vol); echo \$((n + 4000000)) > $W/vol.tmp; mv $W/vol.tmp $W/vol; done\"]"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow w-own '"priority": "control", "writeBudgetGbDay": 0.001,' "$OWN"),
    $(wrow w-mk '"priority": "background",' '["/bin/sleep", "306"]'),
    $(wrow w-um '' '["/bin/sleep", "307"]'),
    $(wrow w-pk '"pcontrolKill": true,' '["/bin/sleep", "308"]') ] }" > "$T/regw.json"
  REG_ARGS=(--registry-json "$T/regw.json")
  # BOLD_GUARD_SCALE=0.3: a freeze lasts 3 s and the two tests are 18 s apart (long enough to kill Bold inside a freeze).
  local WENV=(BOLD_GUARD_SCALE=0.3 BOLD_GUARD_MS=500 BOLD_TEST_GUARD_VOLUME_FILE="$W/vol" BOLD_GROUP_GRACE_MS=1500)
  echo 10000000000,100000000 > "$STATE/box-resources/swap"   # 1 % of swap free, read by ./finish
  start_bold "${WENV[@]}"
  for r in w-own w-mk w-um w-pk; do check "w: $r is running" until_t 60 is_state "$r" running; done
  local MKD; MKD() { req '{"verb":"status"}' | jf "guard.rows.$(grow "$1").$2"; }
  check "w: a background row carries the kill mark" test "$(MKD w-mk pcontrolMarked)" = true
  check "w: a normal row with pcontrolKill carries it" test "$(MKD w-pk pcontrolMarked)" = true
  check "w: a normal row without the flag does not (negative control)" test "$(MKD w-um pcontrolMarked)" = false
  # a SIGKILL under low swap (the hook says 1 % free): a marked row is shed, an unmarked one fails (negative control)
  PM=$(pid_of w-mk); PU=$(pid_of w-um); PK=$(pid_of w-pk)
  kill -9 "$PM" "$PU" "$PK"
  check "w: unmarked: the SIGKILL is counted as one failure (control: it is not a shed)" until_t 30 child_is w-um failures 1
  check "w: marked (background): the SIGKILL under low swap counts no failure" test "$(child w-mk failures)" = 0
  check "w: marked (pcontrolKill): no failure either" test "$(child w-pk failures)" = 0
  check "w: the marked row's last exit was the SIGKILL" test "$(child w-mk lastExit.signal)" = SIGKILL
  check "w: the marked row comes back" until_t 30 restarted_from w-mk "$PM"
  # the pause test: w-own is the writer, so freezing it stops the counter, twice
  check "w: w-own gets a pause test" until_t 60 w_ev guard.write.pause w-own
  check "w: w-own is stopped by the pause test" until_t 90 bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.stop\"' | grep w-own | grep -q 'pause test'"
  check "w: two pause tests passed, both with the volume's rate falling to 0 while frozen" bash -c "[ \$(cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.pause_test\"' | grep w-own | grep -c '\"passed\":true') -ge 2 ] && cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.pause_test\"' | grep w-own | grep -q '\"during_bytes_per_s\":0'"
  check "w: its state reads stopped" until_t 20 is_state w-own stopped
  check "w: the paused marker is gone after the thaw" test ! -e "$STATE/sup/guard-paused.json"
  local INF; INF=$(MKD w-own inferredBytes)
  check "w: status says stopped, and its bytes were inferred ($INF)" test "$(MKD w-own stopped)" = true -a "${INF%.*}" -gt 0
  # a manual start lifts the stop
  check "w: a manual start answers ok" test "$(ctl start w-own)" = true
  check "w: and lifts the stop for the day" test "$(MKD w-own stopped)" = false
  check "w: w-own runs again" until_t 30 is_state w-own running
  check "w: event guard.write.stop lift: the manual start was logged" bash -c "grep -q 'write-budget stop is lifted' '$T/bold.log'"
  # crash safety: kill -9 Bold inside a freeze; the row stays frozen (negative control), the next Bold thaws it
  marker_exists() { [ -e "$STATE/sup/guard-paused.json" ]; }
  check "w: a pause test starts again and persists its marker" until_t 90 marker_exists
  local FP; FP=$(pid_of w-own)
  kill -9 "$BOLD_PID"; wait "$BOLD_PID" 2>/dev/null; BOLD_PID=""
  sleep 0.7
  check "w: control: with no supervisor to thaw it the frozen row stays stopped (state $(ps -o stat= -p "$FP" 2>/dev/null | tr -d ' '))" bash -c "ps -o stat= -p $FP | grep -q T"
  check "w: its marker is still there" marker_exists
  start_bold "${WENV[@]}"
  check "w: the new Bold says it thawed the row" bash -c "grep -q 'frozen by a pause test when the supervisor last ran; sent SIGCONT' '$T/bold.log'"
  check "w: a thaw event was written" w_ev guard.write.thaw w-own
  check "w: and the row is no longer stopped (T) a moment after the start, or is in a new test" bash -c "! ps -o stat= -p $FP | grep -q T || [ -e '$STATE/sup/guard-paused.json' ]"
  local SH; SH=$(bsd shutdown --json | jf ok)
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  check "w: w1 shutdown answered ok" test "$SH" = true
  check "w: nothing of w1 is left running" until_t 20 bash -c "[ -z \"\$(lsof -nP -d cwd -Fpn 2>/dev/null | awk -v t='$STATE/' '/^p/{p=substr(\$0,2)} /^n/{ if (index(substr(\$0,2), t)==1) print p }')\" ]"
  BOLD_PID=""

  # ---- w2: the writer is OUTSIDE the row (negative control): the quiet row is not stopped ----
  STATE="$T/sw2"; SOCK="$STATE/sup/sock"; mkdir -p "$STATE/box-resources"
  echo 1000000000 > "$W/vol"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow w-quiet '"priority": "control", "writeBudgetGbDay": 0.001,' '["/bin/sh", "-c", "while :; do /bin/sleep 0.1; done"]') ] }" > "$T/regw.json"
  # The outside writer: a process of the test, not a row; it keeps raising the counter whatever happens to the row.
  ( cd "$W" && exec bash -c "while :; do n=\$(cat $W/vol); echo \$((n + 4000000)) > $W/vol.tmp; mv $W/vol.tmp $W/vol; sleep 0.1; done" ) &
  BUMP=$!
  start_bold BOLD_GUARD_SCALE=0.05 BOLD_GUARD_MS=500 BOLD_TEST_GUARD_VOLUME_FILE="$W/vol" BOLD_GROUP_GRACE_MS=1500
  check "w2: w-quiet is running" until_t 60 is_state w-quiet running
  check "w2: w-quiet is billed inferred bytes and gets a pause test" until_t 60 w_ev guard.write.pause_test w-quiet
  check "w2: the pause test failed: the volume kept writing while the row was frozen" until_t 30 bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.pause_test\"' | grep w-quiet | grep -q '\"passed\":false'"
  check "w2: event guard.write.outside names w-quiet" until_t 30 w_ev guard.write.outside w-quiet
  # The back-off (scale 0.05: 15 s after the first outside verdict, 30 s after the second): the outside writer refills the
  # inferred count within a second, yet no new pause test starts until the cool-down ends.
  npause() { w_ev guard.write.pause w-quiet | grep -c .; }
  local NP CU; NP=$(npause); CU=$(req '{"verb":"status"}' | jf guard.rows.0.coolUntilMs); CU=${CU%.*}
  check "w2: the outside event carries cool_until_ms" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.outside\"' | grep w-quiet | grep -q '\"cool_until_ms\":'"
  check "w2: status shows the cool-down ($CU) about 15 s ahead" bash -c "[ '$CU' != null ] && [ \$(( $CU - \$('$QH' now) )) -gt 8000 ]"
  sleep 6
  local WQS WQT; WQS=$(req '{"verb":"status"}' | jf guard.rows.0.stopped); WQT=$(req '{"verb":"status"}' | jf guard.rows.0.throttled)
  check "w2: w-quiet is still running, not stopped, not throttled (state $(child w-quiet state), stopped $WQS, throttled $WQT)" test "$(child w-quiet state)" = running -a "$WQS" = false -a "$WQT" = false
  check "w2: no guard.write.stop and no guard.write.throttle for it" bash -c "! cat '$STATE'/events/sup/*.jsonl | grep -E '\"guard.write.(stop|throttle)\"' | grep -q w-quiet"
  check "w2: no pause test passed" bash -c "! cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.pause_test\"' | grep -q '\"passed\":true'"
  not_frozen() { ! ps -o stat= -p "$(pid_of w-quiet)" | grep -q T; }   # tests repeat, each freezes the row for 0.5 s: poll
  check "w2: the row is not left frozen" until_t 10 not_frozen
  check "w2: no second pause test inside the cool-down (still $NP)" test "$(npause)" = "$NP" -a "$("$QH" now)" -lt "$CU"
  more_pauses() { [ "$(npause)" -gt "$NP" ]; }
  check "w2: a pause test starts again once the cool-down ends" until_t 30 more_pauses
  check "w2: and not before its end" test "$("$QH" now)" -ge "$CU"
  kill "$BUMP" 2>/dev/null; wait "$BUMP" 2>/dev/null
  SH=$(bsd shutdown --json | jf ok)
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  check "w2: shutdown answered ok" test "$SH" = true
  BOLD_PID=""
}

# lb: a lifeboat kill (docs/history/resource-guard-full.md, "Lifeboat kills"). The lifeboat log is a file the test writes under
# <state>/box-resources/lifeboat/ (./finish reads it there when it exists); the test sends the SIGKILL itself.
lb_line() { # lb_line <pid> <start us> <tier> <reason>: one armed `kill` line of lifeboat.jsonl
  printf '{"ts":%s,"mono":1,"ev":"kill","mode":"armed","tier":"%s","pid":%s,"start":%s,"uid":201,"path":"/bin/sleep","tree_footprint_mb":2048,"growth_mb_min":0,"avail_pct":3,"gate_avail_pct":3,"level_pct":37,"vm_avail_pct":3,"kernel_level":4,"swap_headroom":false,"free_mb":900,"reason":"%s"}\n' "$(now)" "$3" "$1" "$2" "$4"
}
scenario_lb() {
  say "== lb: a lifeboat kill of a row's own process is held until the memory guard reads normal (own Bold, own state)"
  STATE="$T/slb"; SOCK="$STATE/sup/sock"; mkdir -p "$STATE/box-resources/lifeboat" "$T/ww"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow lb-v '"priority": "control",' '["/bin/sleep", "311"]'),
    $(wrow lb-p '"priority": "control",' '["/bin/sleep", "312"]'),
    $(wrow lb-n '"priority": "control",' '["/bin/sleep", "313"]') ] }" > "$T/reglb.json"
  REG_ARGS=(--registry-json "$T/reglb.json")
  local AV="$T/lb-avail" PV PP PN SV SP
  echo 80 > "$AV"
  start_bold BOLD_GUARD_MS=500 BOLD_TEST_GUARD_AVAIL_FILE="$AV"
  for r in lb-v lb-p lb-n; do check "lb: $r is running" until_t 60 is_state "$r" running; done
  PV=$(pid_of lb-v); PP=$(pid_of lb-p); PN=$(pid_of lb-n)
  SV=$(awk '{print $2}' "$STATE/sup/svc/lb-v.pid"); SP=$(awk '{print $2}' "$STATE/sup/svc/lb-p.pid")
  check "lb: the pid records match the running pids" test "$(awk '{print $1}' "$STATE/sup/svc/lb-v.pid")" = "$PV" -a "$(awk '{print $1}' "$STATE/sup/svc/lb-p.pid")" = "$PP"
  # Critical memory (the faked percent): the guard reads 4. No kills.json, so
  # the record alone would read calm at once.
  echo 5 > "$AV"
  check "lb: the memory guard reads critical" until_t 20 bash -c "[ \"\$(printf '%s\n' '{\"verb\":\"status\"}' | nc -U -w 10 '$SOCK' | plutil -extract guard.pressure raw -o - -)\" = 4 ]"
  # lb-v: the lifeboat's last-resort kill of its exact process. lb-p: a line with lb-p's pid and another start time
  # (a reused pid, negative control). lb-n: no line (negative control).
  { lb_line "$PV" "$SV" last-resort "last-resort: any uid; kernel 4; SIGKILL sent"
    lb_line "$PP" "$((SP + 60000000))" last-resort "last-resort: any uid; kernel 4; SIGKILL sent"; } > "$STATE/box-resources/lifeboat/lifeboat.jsonl"
  kill -9 "$PV" "$PP" "$PN"
  check "lb: lb-v is held" until_t 30 is_state lb-v held
  check "lb: lb-v counts no failure" test "$(child lb-v failures)" = 0
  check "lb: lb-v's reason names the lifeboat tier ($(child lb-v why))" bash -c "printf '%s' \"\$1\" | grep -q 'the lifeboat killed it (last-resort tier'" _ "$(child lb-v why)"
  check "lb: control: lb-p (pid match, start mismatch: a reused pid) counts one failure" until_t 30 child_is lb-p failures 1
  check "lb: control: lb-n (no lifeboat line) counts one failure" until_t 30 child_is lb-n failures 1
  check "lb: control: lb-p comes back" until_t 30 restarted_from lb-p "$PP"
  check "lb: control: lb-n comes back" until_t 30 restarted_from lb-n "$PN"
  sleep 4
  check "lb: lb-v is still held while the guard reads critical (state $(child lb-v state))" is_state lb-v held
  echo 80 > "$AV"
  check "lb: the guard back to normal: lb-v starts again" until_t 30 restarted_from lb-v "$PV"
  check "lb: the supervisor logged why it started it" bash -c "grep -q 'lb-v: memory pressure is normal again (a lifeboat hold); starting it again' '$T/bold.log'"
  local SH; SH=$(bsd shutdown --json | jf ok)
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  check "lb: shutdown answered ok" test "$SH" = true
  BOLD_PID=""
}

# k: see main
scenario_k() {
  say "== k: the control socket takes a state change only from uid 0 (own Bold, own state)"
  STATE="$T/sk"; SOCK="$STATE/sup/sock"
  printf '{ "format": 1, "rows": [] }\n' > "$T/regk.json"
  REG_ARGS=(--registry-json "$T/regk.json")
  # The `_boldsvc` role: this process is not root, so every changing verb must be refused.
  start_bold BOLD_TEST_ROOT_ONLY=1
  check "k: status is answered for a non-root peer (read-only)" test "$(q '{"verb":"status"}' daemon.pid)" = "$BOLD_PID"
  local V
  for V in '{"verb":"start","id":"nosuch"}' '{"verb":"stop","id":"nosuch"}' '{"verb":"restart","id":"nosuch"}' '{"verb":"ensure","id":"nosuch"}' \
           '{"verb":"reload"}' '{"verb":"drain"}' '{"verb":"undrain"}' '{"verb":"shutdown"}'; do
    check "k: $V is refused for a non-root peer" bash -c "printf '%s' '$(req "$V")' | grep -q 'needs uid 0'"
  done
  check "k: the daemon is still up after the refused shutdown" daemon_is_up
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  kill "$BOLD_PID" 2>/dev/null; wait "$BOLD_PID" 2>/dev/null
  # Negative control: the same Bold without the hook is a personal tree. Its owner may change state, so the same
  # verbs are answered by the verb itself ("no such registry id"), not by the peer check.
  rm -rf "$STATE"
  start_bold
  check "k: control: without the hook the owner's start reaches the verb (not refused)" bash -c "r=\$(printf '%s\n' '{\"verb\":\"start\",\"id\":\"nosuch\"}' | nc -U -w 20 '$SOCK'); printf '%s' \"\$r\" | grep -q 'no such registry id' && ! printf '%s' \"\$r\" | grep -q 'needs uid 0'"
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"
  BOLD_PID=""
}

# pb: see the header.
scenario_pb() {
  say "== pb: the pcontrol ballast, 8 MB (own Bold, own state)"
  STATE="$T/spb"; SOCK="$STATE/sup/sock"; mkdir -p "$STATE/box-resources"
  printf '{ "format": 1, "rows": [] }\n' > "$T/regpb.json"
  REG_ARGS=(--registry-json "$T/regpb.json")
  local A="$STATE/box-resources/avail" F="$STATE/box-resources/free" P1 P2 P3
  echo 80 > "$A"; echo 10000000000 > "$F"
  local PBENV=(BOLD_GUARD_MS=500 BOLD_GUARD_SCALE=0.05 BOLD_BALLAST_MB=0 BOLD_PC_BALLAST_MB=8 BOLD_TEST_GUARD_AVAIL_FILE="$A" BOLD_TEST_GUARD_FREE_FILE="$F")
  # As in a release: the ballast's own copy beside the supervisor.
  local SB="$T/bold-safety-ballast"; cp "$BOLD" "$SB"
  start_bold "${PBENV[@]}"
  pbf() { q '{"verb":"status"}' "guard.pcBallast.$1"; }
  pb_is() { [ "$(pbf phase)" = "$1" ]; }
  pb_filled() { local f; f=$(pbf footprintMb); [ "$f" != null ] && [ "${f%.*}" -ge 8 ]; }
  sup_events() { cat "$STATE"/events/sup/*.jsonl 2>/dev/null | grep '"guard.pc_ballast"'; }
  check "pb: running after the (scaled) 2 min calm" until_t 30 pb_is running
  P1=$(pbf pid)
  check "pb: the main process carries the kill mark (status marked)" test "$(pbf marked)" = true
  # The fill runs from bold-safety-ballast beside the supervisor ($BOLD, a copy), so
  # the whole command line is compared: no shell, no taskpolicy left, and a rename of the binary cannot break it.
  check "pb: a direct child of Bold running exactly '$SB safety-ballast 8' (no shell, no taskpolicy left)" bash -c "[ \"\$(ps -o ppid= -p $P1 | tr -d ' ')\" = $BOLD_PID ] && [ \"\$(ps -o command= -p $P1)\" = '$SB safety-ballast 8' ]"
  check "pb: it holds its 8 MB (footprint $(pbf footprintMb) MB)" until_t 10 pb_filled
  echo 3 > "$A"
  check "pb: faked critical pressure: the guard reads level 4" until_t 10 bash -c "[ \"\$(printf '%s\n' '{\"verb\":\"status\"}' | nc -U -w 20 '$SOCK' | plutil -extract guard.pressure raw -o - -)\" = 4 ]"
  sleep 2
  check "pb: ... and the ballast is not shed or killed by the guard (same pid $P1)" bash -c "kill -0 $P1 && [ \"$(pbf pid)\" = $P1 ]"
  echo 80 > "$A"; echo 2000000000 > "$F"
  kill -9 "$P1"
  check "pb: a SIGKILL makes it spent" until_t 10 pb_is spent
  check "pb: event guard.pc_ballast killed, with free_mb and swap_used_mb" until_t 5 bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.pc_ballast\"' | grep '\"killed\"' | grep -q swap_used_mb"
  sleep 10
  check "pb: negative control: 2 GB free and calm pressure for > 6 s: still spent, not refilled" bash -c "[ \"$(pbf phase)\" = spent ] && [ \"$(pbf pid)\" = null ]"
  echo 10000000000 > "$F"
  check "pb: free disk back above 4096 MB: it comes back" until_t 30 pb_is running
  P2=$(pbf pid)
  check "pb: a new pid ($P1 -> $P2), marked, event back" bash -c "[ '$P2' != '$P1' ] && [ \"$(pbf marked)\" = true ] && cat '$STATE'/events/sup/*.jsonl | grep '\"guard.pc_ballast\"' | grep -q '\"back\"'"
  # A Bold killed with SIGKILL leaves its ballast behind; the next Bold ends it (pid file, pid + start time).
  kill -9 "$BOLD_PID"; wait "$BOLD_PID" 2>/dev/null
  start_bold "${PBENV[@]}"
  check "pb: the next Bold ended the ballast it found ($P2)" until_t 10 bash -c "! kill -0 $P2 2>/dev/null"
  check "pb: and runs its own" until_t 30 pb_is running
  P3=$(pbf pid)
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  check "pb: shutdown ends the ballast ($P3)" until_t 5 bash -c "! kill -0 $P3 2>/dev/null"
  BOLD_PID=""
}

# p: a slow guard spawn (ioreg for the volume counter, taskpolicy for a throttle) must not hold the supervisor's
# request thread. The fake tools below stand in for /usr/sbin/ioreg and /usr/sbin/taskpolicy (BOLD_TEST_IOREG and
# BOLD_TEST_TASKPOLICY) and each sleeps 5 s. On the old code the guard tick ran them inline and `svc stop` waited.
scenario_p() {
  say "== p: a slow ioreg and a slow taskpolicy do not hold svc stop (own Bold, own state)"
  STATE="$T/sp"; SOCK="$STATE/sup/sock"; mkdir -p "$T/wp" "$STATE/box-resources"
  local W="$T/wp" R
  printf '#!/bin/sh\necho "$$ $*" >> "%s/ioreg.calls"\nsleep 5\n' "$W" > "$W/fake-ioreg"
  printf '#!/bin/sh\necho "$$ $*" >> "%s/policy.calls"\nsleep 5\n' "$W" > "$W/fake-taskpolicy"
  chmod 755 "$W/fake-ioreg" "$W/fake-taskpolicy"
  R="{ \"format\": 1, \"rows\": [
    { \"id\": \"p-w\", \"priority\": \"control\", \"writeBudgetGbDay\": 0.001, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"$QH\", \"write\", \"$W/wfile\", \"64\"] },
    { \"id\": \"p-s\", \"priority\": \"control\", \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"/bin/sleep\", \"305\"] } ] }"
  printf '%s\n' "$R" > "$T/regp.json"
  echo 80 > "$STATE/box-resources/avail"
  REG_ARGS=(--registry-json "$T/regp.json")
  start_bold BOLD_GUARD_MS=500 BOLD_TEST_GUARD_AVAIL_FILE="$STATE/box-resources/avail" BOLD_BALLAST_MB=0 BOLD_TEST_IOREG="$W/fake-ioreg" BOLD_TEST_TASKPOLICY="$W/fake-taskpolicy"
  check "p: p-s is running" until_t 60 is_state p-s running
  check "p: the guard started the fake ioreg (volume counter)" until_t 30 test -s "$W/ioreg.calls"
  check "p: the guard started the fake taskpolicy (p-w is over its write budget)" until_t 60 test -s "$W/policy.calls"
  local T0 MS_ST MS_STOP
  T0=$(now); q '{"verb":"status"}' daemon.pid > /dev/null; MS_ST=$(( $(now) - T0 ))
  T0=$(now); ctl stop p-s > /dev/null; MS_STOP=$(( $(now) - T0 ))
  say "  both fake tools are mid-sleep: status answered in ${MS_ST} ms, svc stop in ${MS_STOP} ms"
  check "p: status answers within 1 s while the spawns are slow (${MS_ST} ms)" test "$MS_ST" -lt 1000
  check "p: svc stop answers within 2 s while the spawns are slow (${MS_STOP} ms)" test "$MS_STOP" -lt 2000
  check "p: p-s is stopped" is_state p-s stopped
  check "p: the worker was still busy when stop answered (a fake tool is alive)" bash -c "pgrep -f '$W/fake-' >/dev/null"
  check "p: the tick is not held: guard.json keeps being written (age < 3 s)" until_t 10 bash -c "[ \$(( \$(date +%s) - \$(stat -f %m '$STATE/sup/guard.json') )) -lt 3 ]"
  local SH CODE
  SH=$(bsd shutdown --json | jf ok)
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"
  wait "$BOLD_PID" 2>/dev/null; CODE=$?
  check "p: shutdown answered ok and Bold exited 0 (code $CODE)" test "$SH" = true -a "$CODE" = 0
  BOLD_PID=""
}

# tf: a taskpolicy that fails (review round 3, Astra #29, 2026-12-14). The fake exits 1 and changes nothing. The old guard
# counted the queued pids as done and wrote guard.write.throttle; now the worker reads the bit back, the row is not
# throttled, and after 3 tries an error event guard.write.throttle with result "failed" says so. Scenario g is the control (the real
# taskpolicy: throttled, with guard.write.throttle).
scenario_tf() {
  say "== tf: a failed taskpolicy is not a throttle (own Bold, own state)"
  STATE="$T/stf"; SOCK="$STATE/sup/sock"; mkdir -p "$T/wtf" "$STATE/box-resources"
  local W="$T/wtf"
  printf '#!/bin/sh\necho "$$ $*" >> "%s/policy.calls"\nexit 1\n' "$W" > "$W/fake-taskpolicy"
  chmod 755 "$W/fake-taskpolicy"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ { \"id\": \"tf-w\", \"priority\": \"control\", \"writeBudgetGbDay\": 0.001, \"kind\": \"server\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"tier\": \"core\",
      \"run\": [\"$QH\", \"write\", \"$W/wfile\", \"64\"] } ] }" > "$T/regtf.json"
  echo 80 > "$STATE/box-resources/avail"
  REG_ARGS=(--registry-json "$T/regtf.json")
  start_bold BOLD_GUARD_MS=500 BOLD_TEST_GUARD_AVAIL_FILE="$STATE/box-resources/avail" BOLD_BALLAST_MB=0 BOLD_TEST_TASKPOLICY="$W/fake-taskpolicy"
  check "tf: the guard ran the fake taskpolicy (tf-w is over its write budget)" until_t 60 test -s "$W/policy.calls"
  check "tf: the failure is reported: guard.write.throttle, result failed" until_t 30 bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.throttle\"' | grep -q '\"result\":\"failed\"'"
  check "tf: no successful guard.write.throttle: a failed call is not a throttle" bash -c "! cat '$STATE'/events/sup/*.jsonl | grep '\"guard.write.throttle\"' | grep -vq '\"result\":\"failed\"'"
  check "tf: guard.json records no lowered process" bash -c "! grep -q '\"lowered\":\[\[' '$STATE/sup/guard.json'"
  kill -9 "$BOLD_PID" 2>/dev/null; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}

persist_error() { q '{"verb":"status"}' daemon.persistError; }
scenario_us() {
  say "== us: a stop by request survives a failed state.json write and a Bold restart; restart --keep-stopped (own Bold, own state)"
  STATE="$T/sus"; SOCK="$STATE/sup/sock"; mkdir -p "$T/ww"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow us-a '"priority": "control",' '["/bin/sleep", "321"]'),
    $(wrow us-b '"priority": "control", "stopGraceS": 5,' '["/bin/sleep", "322"]') ] }" > "$T/regus.json"
  REG_ARGS=(--registry-json "$T/regus.json")
  start_bold
  local r R PB
  for r in us-a us-b; do check "us: $r is running" until_t 60 is_state "$r" running; done
  # state.json cannot be written: the temp file's name (`write_atomic`: state.tmp<pid>) is taken by a directory.
  mkdir "$STATE/sup/state.tmp$BOLD_PID"
  R=$(req '{"verb":"stop","id":"us-a","timeoutS":30}')
  check "us: the stop acted though state.json could not be written" until_t 30 is_state us-a stopped
  check "us: the stop's reply says it is not saved ($R)" bash -c 'printf "%s" "$1" | grep -q "\"persisted\":false"' _ "$R"
  check "us: status shows the unsaved state ($(persist_error))" test "$(persist_error)" != null
  rmdir "$STATE/sup/state.tmp$BOLD_PID"
  check "us: the next tick saves it: state.json lists us-a" until_t 30 grep -q '"us-a"' "$STATE/sup/state.json"
  check "us: status no longer shows an unsaved state" until_t 30 bash -c '[ "$(printf "%s\n" "{\"verb\":\"status\"}" | nc -U -w 10 "$1" | plutil -extract daemon.persistError raw -o - - 2>/dev/null || echo null)" = null ]' _ "$SOCK"
  # Bold dies and comes back: the stop by request holds (the boot plan does not start us-a).
  kill -9 "$BOLD_PID"; wait "$BOLD_PID" 2>/dev/null
  start_bold
  sleep 5
  check "us: after a Bold restart us-a is still stopped ($(child us-a state))" is_state us-a stopped
  # restart --keep-stopped (the update rollback's restart): a stopped row stays stopped and stays stopped by request.
  R=$(bsd restart us-a --keep-stopped --json)
  check "us: restart --keep-stopped of a stopped row answers ok, skipped ($R)" bash -c 'printf "%s" "$1" | grep -q "\"skipped\""' _ "$R"
  sleep 2
  check "us: ... and us-a is still stopped ($(child us-a state))" is_state us-a stopped
  check "us: ... and state.json still lists it" grep -q '"us-a"' "$STATE/sup/state.json"
  PB=$(pid_of us-b)
  bsd restart us-b --keep-stopped --json >/dev/null
  check "us: control: restart --keep-stopped of a running row restarts it (new pid)" until_t 30 restarted_from us-b "$PB"
  bsd restart us-a --json >/dev/null
  check "us: control: a plain restart starts the stopped row" until_t 30 is_state us-a running
  # Review round 3, Astra #8 (2026-12-14): the update's clean supervisor restart is drain, shutdown, undrain. A row
  # stopped by request before the drain, or during it, stays stopped after undrain; a row the drain stopped runs again.
  bsd stop us-a --json >/dev/null
  check "us: us-a stopped by request" until_t 30 is_state us-a stopped
  bsd drain --json >/dev/null
  check "us: drain stops us-b" until_t 30 is_state us-b stopped
  bsd undrain --json >/dev/null
  check "us: control: undrain starts us-b again (the drain stopped it)" until_t 30 is_state us-b running
  sleep 3
  check "us: undrain leaves us-a stopped (stopped by request before the drain; $(child us-a state))" is_state us-a stopped
  check "us: ... and state.json still lists us-a" grep -q '"us-a"' "$STATE/sup/state.json"
  bsd drain --json >/dev/null
  bsd stop us-b --json >/dev/null
  bsd undrain --json >/dev/null
  sleep 3
  check "us: a stop by request during a drain survives undrain ($(child us-b state))" is_state us-b stopped
  bsd start us-a --json >/dev/null; bsd start us-b --json >/dev/null
  for r in us-a us-b; do check "us: control: start runs $r again" until_t 30 is_state "$r" running; done
  # Review round 3, Astra #26 (2026-12-14): a stop is ok only when the row is seen down. Its status file is made
  # unreadable (a directory takes its name, so s6-supervise cannot rename a new one over it): the old reply was
  # ok:true at once and status read `stopped`; now the reply is ok:false with down:null and status reads `unknown`.
  local SD="$STATE/sup/scan/us-b/supervise"
  rm -f "$SD/status"; mkdir "$SD/status"
  R=$(bsd stop us-b --json)
  check "us: a stop with an unreadable status is not ok, down unknown ($R)" bash -c 'printf "%s" "$1" | grep -q "\"ok\":false" && printf "%s" "$1" | grep -q "\"down\":null"' _ "$R"
  R=$(bsd drain --json); r=$?
  check "us: a drain does not report that row stopped (exit $r; $(printf '%s' "$R" | jf rows.0.id) $(printf '%s' "$R" | jf rows.0.result), $(printf '%s' "$R" | jf rows.1.id) $(printf '%s' "$R" | jf rows.1.result))" bash -c '[ "$1" = 1 ] && printf "%s" "$2" | grep -q "\"result\": \"error\""' _ "$r" "$R"
  bsd undrain --json >/dev/null
  check "us: status reads us-b unknown, not stopped ($(child us-b state))" is_state us-b unknown
  rmdir "$SD/status"
  bsd start us-b --json >/dev/null
  check "us: control: with its status back, us-b starts" until_t 30 is_state us-b running
  R=$(bsd stop us-b --json)
  check "us: control: a stop with a readable status is ok and down ($R)" bash -c 'printf "%s" "$1" | grep -q "\"ok\":true" && printf "%s" "$1" | grep -q "\"down\":true"' _ "$R"
  # Review round 3, Astra #13 (2026-12-14): a stop whose state.json write fails, then Bold dies before the next tick can
  # save it. stops.log (appended before the stop acts) brings it back at the next start; the old Bold started us-b again.
  bsd start us-b --json >/dev/null
  check "us: us-b runs again" until_t 30 is_state us-b running
  mkdir "$STATE/sup/state.tmp$BOLD_PID"
  R=$(bsd stop us-b --json)
  check "us: the stop is not saved to state.json ($R)" bash -c 'printf "%s" "$1" | grep -q "\"persisted\":false"' _ "$R"
  kill -9 "$BOLD_PID"; wait "$BOLD_PID" 2>/dev/null
  rmdir "$STATE/sup/state.tmp"* 2>/dev/null
  start_bold
  sleep 5
  check "us: after a Bold restart the unsaved stop holds: us-b stopped ($(child us-b state))" is_state us-b stopped
  check "us: control: us-a, not stopped, runs ($(child us-a state))" is_state us-a running
  check "us: the replay is saved: state.json lists us-b, stops.log is gone" bash -c "grep -q '\"us-b\"' '$STATE/sup/state.json' && [ ! -e '$STATE/sup/stops.log' ]"
  local SH; SH=$(bsd shutdown --json | jf ok)
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  check "us: shutdown answered ok" test "$SH" = true
  BOLD_PID=""
}
# sd: shutdown reports what did not stop (review round 3, Astra #28, 2026-12-14). sd-t ignores SIGTERM and has a stop grace
# past the longest wait of a shutdown (100 s), so its s6-supervise is still there at the end. The old shutdown answered
# ok:true and Bold exited; now it answers ok:false with notStopped [sd-t], Bold stays up and keeps the tree (sd-a runs
# again). sd-g ignores SIGTERM too, and its 20 s grace ends inside the wait: it is not in notStopped.
scenario_sd() {
  say "== sd: shutdown answers what did not stop and Bold stays up (own Bold, own state)"
  STATE="$T/ssd"; SOCK="$STATE/sup/sock"; mkdir -p "$T/ww"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow sd-a '"priority": "control",' '["/bin/sleep", "331"]'),
    $(wrow sd-t '"priority": "control", "stopGraceS": 120,' "[\"/bin/sh\", \"-c\", \"trap '' TERM; while :; do /bin/sleep 1; done\"]"),
    $(wrow sd-g '"priority": "control", "stopGraceS": 20,' "[\"/bin/sh\", \"-c\", \"trap '' TERM; while :; do /bin/sleep 1; done\"]"),
    $(wrow sd-r '"priority": "control", "ready": {"port": 18797},' '["/bin/sleep", "333"]') ] }" > "$T/regsd.json"
  REG_ARGS=(--registry-json "$T/regsd.json")
  start_bold
  local r R T0 MS
  for r in sd-a sd-t sd-g; do check "sd: $r is running" until_t 60 is_state "$r" running; done
  # Opus round 3, O-R6 (2026-12-14): a stop by request ends a start's wait for the ready probe at once. sd-r's probe
  # port never listens, so `bold-sup start sd-r` would wait its whole 60 s; a stop sent 1 s in ends it.
  bsd stop sd-r --json >/dev/null
  T0=$(now); bsd start sd-r --json > "$T/sd-start.out" 2>&1 & local SP=$!
  sleep 1; bsd stop sd-r --json >/dev/null
  wait "$SP"; MS=$(( $(now) - T0 ))
  check "sd: a stop ends the start's ready wait (${MS} ms < 10000; $(cat "$T/sd-start.out"))" bash -c "[ $MS -lt 10000 ] && grep -q 'stopped by request while starting' '$T/sd-start.out'"
  check "sd: control: sd-r stays stopped" is_state sd-r stopped
  T0=$(now); R=$(bsd shutdown --json | tr -d '\n '); MS=$(( $(now) - T0 ))
  check "sd: shutdown is not ok and names sd-t ($R)" bash -c 'printf "%s" "$1" | grep -q "\"ok\":false" && printf "%s" "$1" | grep -q "\"notStopped\":\[{\"id\":\"sd-t\""' _ "$R"
  check "sd: sd-g had its whole stop grace and is down" bash -c '! printf "%s" "$1" | grep -q "\"id\":\"sd-g\",\"error\""' _ "$R"
  check "sd: shutdown answered within one shared wait (${MS} ms < 115000)" test "$MS" -lt 115000
  sleep 2
  check "sd: Bold is still up and answers status" daemon_is_up
  check "sd: control: sd-a, which did stop, is kept again and runs" until_t 30 is_state sd-a running
  kill -9 "$BOLD_PID" 2>/dev/null; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}
# rr: a reload removes a row whose supervisor does not exit in time (review round 4, Astra #24, 2026-12-14). rr-t ignores
# SIGTERM and has a 20 s stop grace. The old reload blocked its request loop 15 s (+5 s for the logger) on that row, logged
# the failed release, then forgot the row anyway: records dropped and the service dir moved aside under a live
# supervisor. Now the reload answers within its one 3 s wait, rr-t stays kept (service dir in scan, its process alive,
# a row.remove with result pending), and the removal completes once s6's kill timer ends it.
scenario_rr() {
  say "== rr: a reload keeps a removed row whose supervisor has not exited, and finishes it later (own Bold, own state)"
  STATE="$T/srr"; SOCK="$STATE/sup/sock"; mkdir -p "$T/ww"
  local KEEP TERMP
  KEEP=$(wrow rr-a '"priority": "control",' '["/bin/sleep", "341"]')
  TERMP=$(wrow rr-t '"priority": "control", "stopGraceS": 20,' "[\"/bin/sh\", \"-c\", \"echo \$\$ > $T/ww/rr-t.pid; trap '' TERM; while :; do /bin/sleep 1; done\"]")
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $KEEP, $TERMP ] }" > "$T/regrr.json"
  REG_ARGS=(--registry-json "$T/regrr.json")
  start_bold
  local r R T0 MS P
  for r in rr-a rr-t; do check "rr: $r is running" until_t 60 is_state "$r" running; done
  check "rr: rr-t wrote its pid" until_t 10 test -s "$T/ww/rr-t.pid"
  P=$(cat "$T/ww/rr-t.pid")
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $KEEP ] }" > "$T/regrr.json"
  T0=$(now); R=$(bsd reload --json | tr -d '\n '); MS=$(( $(now) - T0 ))
  check "rr: reload answers ok ($R)" bash -c 'printf "%s" "$1" | grep -q "\"ok\":true"' _ "$R"
  check "rr: reload answered within its one bounded wait (${MS} ms < 10000)" test "$MS" -lt 10000
  check "rr: rr-t is kept: its service dir is still in scan and its process lives" bash -c "[ -e '$STATE/sup/scan/rr-t' ] && kill -0 $P"
  check "rr: a row.remove with result pending names rr-t" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"row.remove\"' | grep rr-t | grep -q '\"result\":\"pending\"'"
  check "rr: Bold answers status meanwhile" daemon_is_up
  check "rr: control: rr-a still runs" is_state rr-a running
  check "rr: the removal completes once the kill timer ends rr-t: process gone, service dir moved aside" until_t 60 bash -c "! kill -0 $P 2>/dev/null && [ ! -e '$STATE/sup/scan/rr-t' ] && ls '$STATE'/sup/removed/rr-t.* >/dev/null 2>&1"
  check "rr: the completing row.remove (no result) names rr-t" bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"row.remove\"' | grep rr-t | grep -vq '\"result\":\"pending\"'"
  kill -9 "$BOLD_PID" 2>/dev/null; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}
# ux: a row with a user (docs/parts/supervisor.md, "Row fields": `user`, `group`). The test runs as one uid that is not
# root, so the row's user is the test's own: the run still goes through the drop (std's exec with uid and gid), keeps
# its pid (the exec is in place), and its cmd ready probe runs as the row's user too. A row whose user is another uid
# is refused (exit 78, failed) and never runs as the supervisor instead. The drop from root is a test Mac check.
scenario_ux() {
  say "== ux: a row runs as its user, and a supervisor that is not root runs no other (own Bold, own state)"
  STATE="$T/sux"; SOCK="$STATE/sup/sock"; mkdir -p "$T/wux"
  local W="$T/wux" U G O
  U=$(id -u); G=$(id -g); O=$((U + 1))
  printf '%s\n' "{ \"format\": 1, \"rows\": [
    { \"id\": \"ux-own\", \"kind\": \"server\", \"tier\": \"core\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"user\": $U, \"group\": $G,
      \"ready\": { \"cmd\": [\"/bin/sh\", \"-c\", \"id -u > '$W/probe.uid'\"] },
      \"run\": [\"/bin/sh\", \"-c\", \"id -u > '$W/own.uid'; id -g > '$W/own.gid'; echo \$\$ > '$W/own.pid'; exec /bin/sleep 300\"] },
    { \"id\": \"ux-other\", \"kind\": \"server\", \"tier\": \"core\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"user\": $O, \"group\": $G,
      \"run\": [\"/bin/sh\", \"-c\", \"touch '$W/other.ran'; exec /bin/sleep 300\"] },
    { \"id\": \"ux-gid\", \"kind\": \"server\", \"tier\": \"core\", \"managed\": \"sup\", \"expect\": \"up\", \"cwd\": \"$W\", \"user\": $U, \"group\": $((G + 1)),
      \"run\": [\"/bin/sh\", \"-c\", \"touch '$W/gid.ran'; exec /bin/sleep 300\"] } ] }" > "$T/regux.json"
  REG_ARGS=(--registry-json "$T/regux.json")
  start_bold
  check "ux: the row with the test's own user runs" until_t 30 is_state ux-own running
  check "ux: it runs as that uid and gid" until_t 10 bash -c "test \"\$(cat '$W/own.uid' 2>/dev/null)\" = $U && test \"\$(cat '$W/own.gid')\" = $G"
  check "ux: the exec kept the pid s6 sees (in place)" test "$(pid_of ux-own)" = "$(cat "$W/own.pid" 2>/dev/null)"
  check "ux: its cmd ready probe ran as the row's user" until_t 10 bash -c "test \"\$(cat '$W/probe.uid' 2>/dev/null)\" = $U"
  check "ux: a row whose user is another uid ends failed" until_t 30 is_state ux-other failed
  check "ux: ... with the reason in its log" until_t 10 grep -q "cannot switch to it" "$STATE/logs/ux-other/current"
  check "ux: ... and it never ran" test ! -e "$W/other.ran"
  check "ux: the right uid with another gid is refused too" until_t 30 is_state ux-gid failed
  check "ux: ... and never ran" test ! -e "$W/gid.ran"
  # drop-exec, the path a root supervisor runs a cmd probe through: the test's own ids run, another uid is refused.
  check "ux: drop-exec runs a probe as the given ids" test "$("$BOLD" drop-exec "$U" "$G" -- /usr/bin/id -u)" = "$U"
  check "ux: drop-exec refuses ids it cannot take (exit 78)" bash -c "'$BOLD' drop-exec $O $G -- /usr/bin/true 2>/dev/null; test \$? = 78"
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"
  BOLD_PID=""
}

# db: see the header.
on_slot() { [ -s "$1" ] && awk -v p="$2" '$1 % p > 3 { bad = 1 } END { exit bad }' "$1"; } # every start in <file> is at most 3 s after a slot
starts() { echo "$(wc -l < "$1" 2>/dev/null | tr -d ' ') start(s), seconds past the slot: $(awk -v p="$2" '{ printf "%s ", $1 % p }' "$1" 2>/dev/null)"; }
trow() { # trow <id> <every s> <extra json fields> <script>: a timer whose script notes each start in $T/db/<id>.out
  printf '{ "id": "%s", "kind": "timer", "managed": "sup", "expect": "on-demand", "cwd": "%s", "tier": "useful", "priority": "control", "schedule": { "every": %s, "jitterS": 0 }, %s "run": ["/bin/sh", "-c", "date +%%s >> %s; %s"] }' "$1" "$T/db" "$2" "$3" "$T/db/$1.out" "$4"
}
scenario_db() {
  say "== db: a row comes back only when nothing keeps it down, and a timer comes back as a timer (own Bold, own state)"
  STATE="$T/sdb"; SOCK="$STATE/sup/sock"; mkdir -p "$STATE/sup/svc" "$T/db" "$T/ww"
  local AV="$T/db-avail" D r
  D=$(( $(date +%s) / 86400 ))
  # fat.sh ignores SIGTERM and holds 30 MB; late.sh becomes fat.sh at its first SIGTERM (a stop finds it over its cap).
  printf '%s\n' "trap '' TERM" "exec awk 'BEGIN { s = sprintf(\"%30000000s\", \"x\"); while (1) system(\"sleep 1\") }'" > "$T/db/fat.sh"
  printf '%s\n' "trap 'exec /bin/sh $T/db/fat.sh' TERM" "while :; do sleep 0.2; done" > "$T/db/late.sh"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow db-both '"priority": "control",' '["/bin/sleep", "331"]'),
    $(wrow db-stop '"priority": "control", "rssCapMb": 12, "stopGraceS": 6,' "[\"/bin/sh\", \"$T/db/late.sh\"]"),
    $(trow db-roll 6 '' true), $(trow db-shed 6 '' true), $(trow db-held 6 '' true),
    $(trow db-cap 12 '"rssCapMb": 12, "stopGraceS": 5,' "exec /bin/sh $T/db/fat.sh") ] }" > "$T/regdb.json"
  REG_ARGS=(--registry-json "$T/regdb.json")
  # The guard's state of yesterday: db-both is shed and write-stopped, db-shed is shed, db-roll is write-stopped. The
  # percent available is critical, so the shed goes on, and the lifeboat hold of db-held too; the day roll is at once.
  printf '{"v":1,"level":4,"shed":[{"id":"db-both","at":1,"level":4,"footprint":1},{"id":"db-shed","at":1,"level":4,"footprint":1}],"lastShed":1,"calmSince":null,"lastRestore":0,"writes":{"day":%s,"rows":[{"id":"db-both","bytes":9,"inferred":0,"throttled":false,"stopped":true,"seen":[],"lowered":[]},{"id":"db-roll","bytes":9,"inferred":0,"throttled":false,"stopped":true,"seen":[],"lowered":[]}]},"tpSettled":[],"settledSince":0,"cool":[]}' "$((D - 1))" > "$STATE/sup/guard.json"
  echo 5 > "$AV"
  # Start 1 s past a slot: a run of db-held during the start would end after its .bo is written, and write over it.
  while [ $(( $(date +%s) % 6 )) != 1 ]; do sleep 0.2; done
  start_bold BOLD_GUARD_MS=500 BOLD_GUARD_SCALE=0.05 BOLD_TEST_GUARD_AVAIL_FILE="$AV"
  # A cold start removes the .bo files, so the hold of db-held is written now; a run before it does not count.
  printf '{"failures":[],"failed":false,"held":true,"heldBy":"lifeboat","why":"held by the test","notBefore":null,"lastExit":{"code":null,"signal":"SIGKILL","at":%s}}' "$(now)" > "$STATE/sup/svc/db-held.bo"
  rm -f "$T/db/db-held.out"
  check "db: the new UTC day lifted the two write stops" until_t 20 bash -c "[ \$(cat '$STATE'/events/sup/*.jsonl | grep -c '\"guard.write.lift\"') -ge 2 ]"
  check "db: a kill of the timer over its cap was escalated" until_t 40 bash -c "cat '$STATE'/events/sup/*.jsonl | grep '\"guard.cap\"' | grep db-cap | grep -q '\"escalated\":true'"
  sleep 9
  check "db: a timer killed over its cap starts on its slots only ($(starts "$T/db/db-cap.out" 12))" on_slot "$T/db/db-cap.out" 12
  check "db: a timer whose write stop ended starts on its slots only ($(starts "$T/db/db-roll.out" 6))" on_slot "$T/db/db-roll.out" 6
  check "db: a row that is still shed did not start at the day roll ($(child db-both state))" is_state db-both stopped
  check "db: a shed timer skips its slots ($(starts "$T/db/db-shed.out" 6))" test ! -e "$T/db/db-shed.out"
  check "db: a held timer skips its slots ($(starts "$T/db/db-held.out" 6))" test ! -e "$T/db/db-held.out"
  check "db: db-stop is running" is_state db-stop running
  check "db: stop db-stop, which is over its cap while it ends" test "$(ctl stop db-stop)" = true
  sleep 3
  check "db: the cap did not bring it back ($(child db-stop state))" is_state db-stop stopped
  echo 80 > "$AV"
  check "db: memory is normal: db-both is restored" until_t 40 is_state db-both running
  for r in db-shed db-held; do check "db: $r runs again" until_t 40 test -s "$T/db/$r.out"; done
  sleep 9
  for r in db-shed db-held; do check "db: $r starts on its slots only ($(starts "$T/db/$r.out" 6))" on_slot "$T/db/$r.out" 6; done
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}

# hp: an http health probe that hangs (3 s each) holds neither the control socket nor the guard.
scenario_hp() {
  say "== hp: http health probes that never answer do not hold status (own Bold, own state)"
  STATE="$T/shp"; SOCK="$STATE/sup/sock"; mkdir -p "$T/hp"
  local p P1 P2 T0 MS MAX=0 ALL=""
  hrow() { printf '{ "id": "hp-%s", "kind": "server", "managed": "sup", "expect": "up", "cwd": "%s", "tier": "core", "port": %s, "ready": { "port": %s, "http": "/" }, "health": { "port": %s, "http": "/health" }, "run": ["%s", "svc"], "env": { "PORT": "%s", "HANG_AFTER_MS": "0" } }' "$1" "$T/hp" "$1" "$1" "$1" "$QH" "$1"; }
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(hrow 18712), $(hrow 18713) ] }" > "$T/reghp.json"
  REG_ARGS=(--registry-json "$T/reghp.json")
  start_bold
  for p in 18712 18713; do check "hp: hp-$p is running" until_t 40 is_state hp-$p running; done
  P1=$(pid_of hp-18712); P2=$(pid_of hp-18713)
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    T0=$(now); q '{"verb":"status"}' daemon.pid > /dev/null; MS=$(( $(now) - T0 )); ALL="$ALL $MS"
    [ "$MS" -gt "$MAX" ] && MAX=$MS
    sleep 0.4
  done
  check "hp: status answers within 1 s each time while both probes hang (ms:$ALL)" test "$MAX" -lt 1000
  check "hp: hp-18712 is restarted (pid $P1 changes)" until_t 40 restarted_from hp-18712 "$P1"
  check "hp: hp-18713 is restarted (pid $P2 changes)" until_t 40 restarted_from hp-18713 "$P2"
  check "hp: the log says why" grep -q "hp-18712: health probe failed 3 times" "$T/bold.log"
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}
# fd: see the header.
fd_fill() { # no free block left on $V: a file of 1 MB blocks, then one of 4 KB blocks
  dd if=/dev/zero of="$V/fill1.$1" bs=1048576 2>/dev/null; dd if=/dev/zero of="$V/fill2.$1" bs=4096 2>/dev/null
  ! dd if=/dev/zero of="$V/probe" bs=4096 count=1 2>/dev/null
}
fd_row_gone() { [ "$(child "$1" id)" = null ]; }
scenario_fd() {
  say "== fd: a full disk does not stop the start or a reload (own Bold, own state on a disk image)"
  V="$T/vol"; STATE="$V/s"; SOCK="$STATE/sup/sock"; mkdir -p "$V" "$T/ww"
  hdiutil create -quiet -size 160m -fs HFS+ -volname "boldfd$$" "$T/fd.dmg" && hdiutil attach -quiet -nobrowse -noautoopen -mountpoint "$V" "$T/fd.dmg" \
    || { bad "fd: no disk image"; return; }
  local FREE="$T/fd-free" A B C r P p R
  A=$(wrow fd-a '"priority": "control",' '["/bin/sleep", "351"]'); B=$(wrow fd-b '"priority": "control",' '["/bin/sleep", "352"]')
  C=$(wrow fd-c '"priority": "control",' '["/bin/sleep", "353"]')
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $A, $B ] }" > "$T/regfd.json"
  REG_ARGS=(--registry-json "$T/regfd.json")
  local FDENV=(BOLD_GUARD_MS=500 BOLD_BALLAST_MB=64 BOLD_TEST_GUARD_FREE_FILE="$FREE")
  echo 10000000000 > "$FREE"
  start_bold "${FDENV[@]}"
  for r in fd-a fd-b; do check "fd: $r is running" until_t 60 is_state "$r" running; done
  check "fd: the ballast is built (32 MB + a 32 MB keep)" until_t 30 bash -c "[ \"\$(stat -f %z '$STATE/sup/ballast/supervisor.ballast' 2>/dev/null)\" = 33554432 ]"
  P=$(pid_of fd-a)
  # The reboot: every process ends at once, and the disk is full when Bold starts again.
  kill -9 "$BOLD_PID"; wait "$BOLD_PID" 2>/dev/null
  for p in 1 2 3; do kill -9 $(our_pids) 2>/dev/null; sleep 0.3; done
  echo 0 > "$FREE"
  check "fd: the volume is full" fd_fill 1
  check "fd: Bold starts on the full disk" start_bold "${FDENV[@]}"
  check "fd: it gave the ballast back first" test ! -e "$STATE/sup/ballast/supervisor.ballast"
  for r in fd-a fd-b; do check "fd: $r runs again" until_t 30 is_state "$r" running; done
  check "fd: as a new process (it was $P, now $(pid_of fd-a))" test "$(pid_of fd-a)" != "$P"
  # An app is removed to get room.
  check "fd: the volume is full again" fd_fill 2
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $A ] }" > "$T/regfd.json"
  R=$(bsd reload --json | tr -d '\n ')
  check "fd: a reload that removes a row answers ok ($R)" test "$(printf '%s' "$R" | jf ok)" = true
  check "fd: the row is gone" until_t 10 fd_row_gone fd-b
  check "fd: a piece of the keep made the room" bash -c "[ \"\$(stat -f %z '$STATE/sup/ballast/keep.ballast')\" -lt 33554432 ]"
  rm -f "$V"/fill*
  # A row whose service dir cannot be written now.
  chmod 555 "$STATE/sup/scan"
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $A, $C ] }" > "$T/regfd.json"
  bsd reload --json > /dev/null; sleep 2
  check "fd: control: with no service dir fd-c is not a row yet" fd_row_gone fd-c
  chmod 755 "$STATE/sup/scan"
  check "fd: a tick takes it in, with no reload" until_t 20 is_state fd-c running
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
  sleep 1; hdiutil detach -quiet -force "$V"
}
# rs: see the header.
scenario_rs() {
  say "== rs: a restart ends a hung server at its stop grace (own Bold, own state)"
  STATE="$T/srs"; SOCK="$STATE/sup/sock"; mkdir -p "$T/ww"
  local W="$T/ww" P HUNG
  HUNG="[\"/bin/sh\", \"-c\", \"trap '' TERM; while :; do /bin/sleep 1; done\"]"
  touch "$W/rs-ok" "$W/rs-full-ok"
  # The probe runs each second and the grace is 5 s: a restart sent again at each third failure would never end it.
  printf '%s\n' "{ \"format\": 1, \"rows\": [
    $(wrow rs-hung '"priority": "control", "stopGraceS": 5, "health": { "cmd": ["/bin/test", "-f", "'"$W/rs-ok"'"], "timeoutS": 5, "everyS": 1 },' "$HUNG"),
    $(wrow rs-slow '"priority": "control", "stopGraceS": 10,' "[\"/bin/sh\", \"-c\", \"trap 'sleep 3; echo clean >> $W/rs-slow.out; exit 0' TERM; while :; do /bin/sleep 0.2; done\"]"),
    $(wrow rs-cool '"priority": "control", "restart": { "max": 1, "windowMin": 10, "coolOffMin": 5 },' "[\"/bin/sh\", \"-c\", \"/bin/test -f $W/rs-go || exit 1; exec /bin/sleep 361\"]"),
    $(wrow rs-full '"priority": "control", "health": { "cmd": ["/bin/test", "-f", "'"$W/rs-full-ok"'"], "timeoutS": 5, "everyS": 1 },' "[\"/bin/sh\", \"-c\", \"echo up >> $W/rs-full.out; exec /bin/sleep 363\"]"),
    $(wrow rs-after '"priority": "control", "after": ["rs-cool"],' '["/bin/sleep", "362"]') ] }" > "$T/regrs.json"
  REG_ARGS=(--registry-json "$T/regrs.json")
  start_bold
  local r; for r in rs-hung rs-slow rs-full; do check "rs: $r is running" until_t 60 is_state "$r" running; done
  P=$(pid_of rs-hung); rm -f "$W/rs-ok"
  check "rs: three failed health probes end a server that ignores SIGTERM (pid $P)" until_t 30 bash -c "! kill -0 $P 2>/dev/null"
  touch "$W/rs-ok"
  check "rs: it runs again, and the restart counts as a failure" until_t 20 restarted_from rs-hung "$P"
  check "rs: ... one failure ($(child rs-hung failures))" child_is rs-hung failures 1
  P=$(pid_of rs-hung)
  check "rs: a restart by request answers ok" test "$(ctl restart rs-hung)" = true
  check "rs: ... with a new process (it was $P)" restarted_from rs-hung "$P"
  check "rs: control: a server that needs 3 s to stop is restarted" test "$(ctl restart rs-slow)" = true
  check "rs: ... and it had its 3 s" grep -q clean "$W/rs-slow.out"
  rm -f "$W/rs-ok"; sleep 2
  check "rs: stop the hung server while its health fails" test "$(ctl stop rs-hung)" = true
  sleep 3
  check "rs: it stays stopped ($(child rs-hung state))" is_state rs-hung stopped
  # A full disk: s6 cannot write its status file (here a folder has the name of its temp file), so the file still says
  # up and wanted after the stop.
  local D="$STATE/sup/scan/rs-full/supervise/status.new"; mkdir "$D"
  P=$(pid_of rs-full); ctl stop rs-full >/dev/null 2>&1 & local CTL=$!
  check "rs: a stop with a status file that cannot be written ends the process (pid $P)" until_t 20 bash -c "! kill -0 $P 2>/dev/null"
  rm -f "$W/rs-full-ok"; sleep 8
  check "rs: ... and its failing health does not start it again ($(grep -c up "$W/rs-full.out") start)" test "$(grep -c up "$W/rs-full.out")" = 1
  rmdir "$D"; wait "$CTL"
  # rs-cool failed at its first run, so it waits 5 min. By now a wrong reading had more than 10 s to show.
  check "rs: a row in its cool-off, with no ready probe, reads backoff ($(child rs-cool why))" is_state rs-cool backoff
  check "rs: the row after it did not start ($(child rs-after state))" test "$(child rs-after pid)" = null
  touch "$W/rs-go"
  local T0; T0=$(now)
  check "rs: a start of the repaired row answers ok" test "$(ctl start rs-cool)" = true
  check "rs: ... at once, not after the 5 min ($(( $(now) - T0 )) ms)" is_state rs-cool running
  check "rs: ... and the row after it starts" until_t 20 is_state rs-after running
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}
# fh: see the header. The service dir and the rules are what svcdir.rs of 0.1.94 wrote.
scenario_fh() {
  say "== fh: the socket holder of an older release goes at the first start (own Bold, own state)"
  STATE="$T/sfh"; SOCK="$STATE/sup/sock"; mkdir -p "$T/ww"
  local D="$STATE/sup/scan/_fdholder" RU="$STATE/sup/fdh-rules" U HOLDER; U="uid/$(id -u)"
  mkdir -p "$D" "$RU/$U/env" "$RU/gid"; chmod -R go= "$STATE/sup"
  : > "$RU/$U/allow"; echo 1 > "$RU/$U/env/S6_FDHOLDER_LIST"; echo 5 > "$D/notification-fd"
  printf '#!/bin/sh\nexec 2>&1\nexec %s -1 -i %s %s 1>&5 5>&-\n' "$S6/s6-fdholder-daemon" "$RU" "$STATE/sup/fdh.sock" > "$D/run"; chmod 700 "$D/run"
  ( cd "$STATE/sup/scan" && PATH="$S6:$PATH" exec "$S6/s6-supervise" _fdholder ) </dev/null >/dev/null 2>&1 &
  check "fh: precondition: the old holder answers" until_t 10 "$S6/s6-fdholder-list" "$STATE/sup/fdh.sock"
  HOLDER=$(lsof -t "$STATE/sup/fdh.sock" 2>/dev/null | head -1)
  printf '%s\n' "{ \"format\": 1, \"rows\": [ $(wrow fh-a '"priority": "control",' '["/bin/sleep", "371"]') ] }" > "$T/regfh.json"
  REG_ARGS=(--registry-json "$T/regfh.json")
  start_bold
  check "fh: the row runs" until_t 60 is_state fh-a running
  check "fh: the holder (pid ${HOLDER:-?}) and its s6-supervise are gone" test -n "$HOLDER" -a -z "$(sup_pid_for _fdholder)" -a "$(ps -o pid= -p "${HOLDER:-1}" | wc -l | tr -d ' ')" = 0
  check "fh: its service dir is out of scan" test ! -e "$D"
  check "fh: only the row's two supervisors are left" test "$(sup_count)" = 2
  q '{"verb":"shutdown"}' ok >/dev/null 2>&1
  until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"; wait "$BOLD_PID" 2>/dev/null
  BOLD_PID=""
}
if declare -F "scenario_${BOLD_IT_ONLY:-none}" >/dev/null; then
  say "== boldos integration (${BOLD_IT_ONLY} only) · $(date) · temp $T"
  scenario_${BOLD_IT_ONLY}
  say "== $PASS passed, $FAIL failed"
  [ "$FAIL" = 0 ]; exit $?
fi

mkdir -p "$T/w"
cat > "$T/reg.json" <<EOF2
{ "format": 1, "rows": [
  { "id": "svc-a", "tier": "core", "disclaim": true, "port": 18701, "ready": { "port": 18701, "http": "/" }, "run": ["$QH", "svc"], "env": { "PORT": "18701" }, "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" },
  { "id": "svc-b", "tier": "useful", "disclaim": true, "port": 18702, "after": ["svc-a"], "ready": { "port": 18702, "http": "/" }, "run": ["$QH", "svc"], "env": { "PORT": "18702" }, "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" },
  { "id": "svc-c", "tier": "useful", "port": 18703, "ready": { "port": 18703, "http": "/" }, "run": ["$QH", "svc"], "env": { "PORT": "18703" }, "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" },
  { "id": "svc-h", "tier": "useful", "port": 18705, "ready": { "port": 18705, "http": "/health" }, "run": ["$QH", "svc"], "env": { "PORT": "18705", "HANG_AFTER_MS": "2500" }, "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" },
  { "id": "svc-r", "tier": "useful", "port": 18706, "rssCapMb": 1, "restart": { "max": 2, "windowMin": 10 }, "ready": { "port": 18706, "http": "/" }, "run": ["$QH", "svc"], "env": { "PORT": "18706" }, "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" },
  { "id": "tick", "kind": "timer", "tier": "useful", "managed": "sup", "expect": "on-demand", "cwd": "$T/w", "schedule": { "every": 6, "jitterS": 0 }, "run": ["/bin/sh", "-c", "date +%s >> $T/tick.out"] },
  { "id": "lnch", "kind": "server", "tier": "core", "managed": "launchd", "expect": "up", "label": "com.example.lnch", "port": 18704, "run": ["$QH", "svc"], "env": { "PORT": "18704" } },
  { "id": "blk", "tier": "core", "label": "com.example.test-loaded", "run": ["/bin/sleep", "300"], "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" },
  { "id": "nodis", "tier": "core", "run": ["/bin/sleep", "301"], "kind": "server", "managed": "sup", "expect": "up", "bind": "loopback", "cwd": "$T/w" }
] }
EOF2

say "== boldos integration · $(date) · temp $T"
say "== a: boot waves + readiness (load1 forced to 99, gate opens 6 s after boot)"
T0=$(now)
start_bold BOLD_TEST_BOOT_AT=now BOLD_GATE_MS=6000 BOLD_TEST_LOAD1=99
until_t 20 is_state svc-a running; TA=$(( $(now) - T0 ))
SB_EARLY="$(child svc-b state)"; SC_EARLY="$(child svc-c state)"; WHY_C="$(child svc-c why)"
say "  svc-a (core) ready after ${TA} ms; svc-b $SB_EARLY, svc-c $SC_EARLY ($WHY_C)"
check "core svc-a ready before the gate opens (${TA} ms < 6000)" test "$TA" -lt 6000
check "useful svc-c waits on the load gate" test "$SC_EARLY" = waiting
until_t 30 is_state svc-c running; TC=$(( $(now) - T0 ))
until_t 30 is_state svc-b running; TB=$(( $(now) - T0 ))
say "  svc-c ready after ${TC} ms, svc-b (after svc-a) ready after ${TB} ms"
check "useful wave started only once the gate opened (svc-c ${TC} ms >= 6000)" test "$TC" -ge 6000
check "s6-log captured svc-c's output" grep -q "listening pid=" "$STATE/logs/svc-c/current"
check "ONE RULE: the launchd row gets no service dir" test ! -e "$STATE/sup/scan/lnch"
check "ONE RULE: nothing listens on the launchd row's port" test -z "$(listeners 18704)"
check "migration window: a sup row whose label launchd has loaded is blocked" is_state blk blocked
check "sibling: the blocked row's own process never started" test -z "$(pgrep -f 'sleep 300' | while read -r p; do lsof -nP -a -p "$p" -d cwd -Fn | grep -q "^n$T" && echo "$p"; done)"

say "== t: TCC disclaim (step 4, opt-in): each disclaim: true row is its own responsible process"
until_t 10 is_state nodis running
for id in svc-a svc-b nodis; do say "  $id: $("$BOLD" responsible "$(pid_of $id)")"; done
say "  this test shell: $("$BOLD" responsible $$)"
check_self "svc-a (disclaim: true) is its own responsible process" bash -c "'$BOLD' responsible $(pid_of svc-a) | grep -q 'self=yes'"
check_self "svc-b (disclaim: true) is its own responsible process" bash -c "'$BOLD' responsible $(pid_of svc-b) | grep -q 'self=yes'"
# The control needs a responsible process other than this shell: from a GUI terminal that is the
# terminal app. From ssh or a headless agent shell the kernel reports every pid as responsible for
# itself ($OURS = $$), a row that does not disclaim reads self=yes too, and the control cannot tell
# the two apart (the Rust test in sys.rs makes the same distinction). Then it says so and is not counted.
if [ "$OURS" != "$$" ]; then
  check "negative control: the row with no disclaim (default false) keeps our responsible process ($OURS)" bash -c "'$BOLD' responsible $(pid_of nodis) | grep -q 'self=no' && '$BOLD' responsible $(pid_of nodis) | grep -q ' responsible=$OURS '"
else
  say "  NOTE negative control not applicable: this shell is its own responsible process ($OURS), so a non-disclaiming row reads self=yes as well (headless session)"
fi
check "the in-place exec kept the pid bold-sup run recorded (svc-b)" test "$(cut -d' ' -f1 "$STATE/sup/svc/svc-b.pid")" = "$(pid_of svc-b)"

say "== g: timer on its 6 s grid, never at boot"
until_t 20 test -s "$T/tick.out"
sleep 7
FIRST=$(head -1 "$T/tick.out"); RUNS=$(wc -l < "$T/tick.out" | tr -d ' ')
BOOT_S=$(( T0 / 1000 ))
say "  boot at ${BOOT_S}s, first run at ${FIRST}s (mod 6 = $(( FIRST % 6 ))), runs so far $RUNS"
check "first run sits on a 6 s grid slot" test $(( FIRST % 6 )) -eq 0
check "first run is not at boot (a slot after the Bold start)" test "$FIRST" -ge "$BOOT_S"
check "it keeps firing (>= 2 runs)" test "$RUNS" -ge 2
check "timer status shows the next slot" test "$(child tick nextAt)" != null

say "== b: kill -9 svc-c five times: backoff grows, then give-up"
GAPS=""
for i in 1 2 3 4 5; do
  P=$(pid_of svc-c); K=$(now); kill -9 "$P"
  if [ $i -lt 5 ]; then
    until_t 40 restarted_from svc-c $P
    G=$(( $(now) - K )); GAPS="$GAPS $G"
  fi
done
sleep 3
say "  kill → ready again, incl. the test's polling (ms):$GAPS; after the 5th kill: $(child svc-c state) — $(child svc-c why)"
SLEEPS=$(grep -o 'svc-c: backoff, starting in [0-9.]*s' "$STATE/logs/svc-c/current" | grep -o '[0-9.]*s$' | tr -d s | tr '\n' ' ')
say "  bold-sup run's backoff sleeps (s): $SLEEPS (policy 1, 2, 4, 8 s from each exit, minus the time already spent)"
set -- $SLEEPS
check "backoff grows: 4 sleeps, each longer than the one before, then the 5 min pause" bash -c "echo '$SLEEPS' | awk '{ ok = (NF==5 && \$4>=6 && \$4<20 && \$5>200); for (i=2;i<=NF;i++) if (\$i<=\$(i-1)) ok=0; exit ok?0:1 }'"
paused_5min() { [ "$(child svc-c state)" = backoff ] && child svc-c why | grep -q 'try 1 after a pause of 5 min'; }
check "5 failures in 10 min: it pauses for 5 min, then one try (never a stop for good)" until_t 10 paused_5min
check "a paused service does not run" test -z "$(listeners 18703)"

say "== h: the control verbs against the Rust Bold (bold-sup status, then the socket: start/stop/restart)"
OUT=$(bs 2>&1 | head -12)
echo "$OUT" | sed 's/^/    /' >> "$RESULTS"
check "status (bold-sup status) sees Bold UP with its children" bash -c "echo \"\$0\" | grep -q 'UP pid $BOLD_PID' && echo \"\$0\" | grep -q 'svc-a: running'" "$OUT"
check "start ends the pause (svc-c)" test "$(ctl start svc-c)" = true
check "  … and it serves again" until_t 10 nc -z 127.0.0.1 18703
check "stop svc-c" test "$(ctl stop svc-c)" = true
check "  … state stopped, port closed" stopped_and_closed
check "start svc-c" test "$(ctl start svc-c)" = true
PA=$(pid_of svc-a)
check "restart svc-a" test "$(ctl restart svc-a)" = true
check "  … new pid ($PA → $(pid_of svc-a))" test "$(pid_of svc-a)" != "$PA"
check "start of a launchd row is refused" test "$(ctl start lnch)" = false

say "== c: kill -9 Bold; services keep running; a new Bold adopts"
B_a=$(pid_of svc-a); B_b=$(pid_of svc-b); B_c=$(pid_of svc-c)
SUPS_BEFORE=$(sup_count)
OLD_BOLD=$BOLD_PID
kill -9 "$BOLD_PID"; sleep 2
SAME=1; for p in $B_a $B_b $B_c; do kill -0 "$p" 2>/dev/null || SAME=0; done
check "every service pid alive while Bold is dead" test $SAME = 1
check "svc-a still serves while Bold is dead" nc -z 127.0.0.1 18701
start_bold
SAME=1; [ "$(pid_of svc-a)" = "$B_a" ] && [ "$(pid_of svc-b)" = "$B_b" ] && [ "$(pid_of svc-c)" = "$B_c" ] || SAME=0
ADOPTED=$(q '{"verb":"status"}' daemon.keepers.adopted); SPAWNED=$(q '{"verb":"status"}' daemon.keepers.spawned)
sleep 2
SUPS_AFTER=$(sup_count)
say "  Bold $OLD_BOLD → $BOLD_PID; adopted $ADOPTED, spawned $SPAWNED; s6-supervise processes $SUPS_BEFORE → $SUPS_AFTER"
check "same service pids after the new Bold" test $SAME = 1
check "every keeper adopted, none spawned (8 sup rows)" test "$ADOPTED" = 8 -a "$SPAWNED" = 0
check "no duplicate supervisors" test "$SUPS_AFTER" = "$SUPS_BEFORE"
check "children show (adopted)" test "$(child svc-b adopted)" = true
check "the new Bold resumes control (restart svc-b)" test "$(q '{"verb":"restart","id":"svc-b","timeoutS":20}' ok)" = true

say "== e: kill -9 svc-b's s6-supervise (Bold alive, so it holds the pipe)"
OLD=$(pid_of svc-b); SP=$(sup_pid_for svc-b)
kill -9 "$SP"
until_t 20 restarted_from svc-b $OLD
sleep 1
L=$(listeners 18702 | tr '\n' ' '); NL=$(listeners 18702 | wc -l | tr -d ' ')
say "  supervise $SP killed; svc-b $OLD → $(pid_of svc-b); listeners on 18702: $L"
check "exactly one listener on the port afterwards" test "$NL" = 1
check "the listener is the supervised pid" test "$(listeners 18702)" = "$(pid_of svc-b)"
check "the orphan is gone" bash -c "! kill -0 $OLD 2>/dev/null"
check "the orphan guard logged it" grep -q "orphan guard: pid $OLD" "$STATE/logs/svc-b/current"
check "the new supervise logs to the same s6-log (held pipe)" bash -c "tail -5 '$STATE/logs/svc-b/current' | grep -q 'listening pid=$(pid_of svc-b)'"

say "== u: upgrade Bold (swap the binary, SIGTERM, start the new one) under load"
"$QH" load 10 18701 > "$T/load-u.json" &
LP=$!
sleep 2
PA=$(pid_of svc-a)
cp "$BOLD_SRC" "$T/bold.new" && mv "$T/bold.new" "$BOLD"
kill -TERM "$BOLD_PID"; sleep 1
check "SIGTERM'd Bold left svc-a running" kill -0 "$PA"
start_bold
wait $LP
say "  upgrade under load: $(cat "$T/load-u.json")"
check "0 ECONNREFUSED across the upgrade" test "$(load_field "$T/load-u.json" errs.ECONNREFUSED)" = 0
check "the new Bold restarts svc-a" test "$(ctl restart svc-a)" = true
check "svc-a runs under the new Bold with a new pid" test "$(pid_of svc-a)" != "$PA" -a "$(child svc-a state)" = running

say "== +: health probe, memory (footprint) cap"
check "a hung /health is restarted by the health probe" until_t 40 grep -q "svc-h: health probe failed 3 times" "$T/bold.log"
check "a footprint over rssCapMb is restarted" until_t 20 grep -q "svc-r: footprint" "$T/bold.log"
leaker_pauses() { [ "$(child svc-r state)" = backoff ] && child svc-r why | grep -q 'try [0-9]* after a pause of'; }
check "  … and the leaker pauses (restart.max 2)" until_t 30 leaker_pauses

say "== e-: negative control: orphan guard disabled → a second copy appears"
kill -9 "$BOLD_PID"; sleep 1
start_bold BOLD_TEST_DISABLE_ORPHAN_GUARD=1
OLD=$(pid_of svc-b); SP=$(sup_pid_for svc-b)
kill -9 "$SP"
sleep 6
NB=$(lsof -nP -a -d cwd -Fpn 2>/dev/null | awk -v t="$T/w" '/^p/{p=substr($0,2)} /^n/{ if (substr($0,2)==t) print p }' | while read -r p; do ps -o command= -p "$p" | grep -q 'qhelper svc' && lsof -nP -a -p "$p" -iTCP:18702 >/dev/null 2>&1 && echo "$p"; done | wc -l | tr -d ' ')
say "  guard off: orphan $OLD alive=$(kill -0 "$OLD" 2>/dev/null && echo yes || echo no); copies on 18702 → $NB; svc-b $(child svc-b state) — $(child svc-b why)"
check "without the guard the orphan survives and the new copy cannot bind" bash -c "kill -0 $OLD 2>/dev/null && grep -q 'Address already in use' '$STATE/logs/svc-b/current'"
kill -9 "$OLD" 2>/dev/null

say "== shutdown"
SH=$(q '{"verb":"shutdown"}' ok)
until_t 30 bash -c "! kill -0 $BOLD_PID 2>/dev/null"
wait "$BOLD_PID" 2>/dev/null; CODE=$?
sleep 1
LEFT=$(our_pids | wc -l | tr -d ' ')
check "shutdown answered ok and Bold exited 0 (code $CODE)" test "$SH" = true -a "$CODE" = 0
check "nothing of the tree is left running ($LEFT processes)" test "$LEFT" = 0
BOLD_PID=""

scenario_d4
scenario_g
scenario_w
scenario_lb
scenario_k
scenario_pb
scenario_p
scenario_us
scenario_sd
scenario_tf
scenario_rr
scenario_ux
scenario_db
scenario_hp
scenario_fd
scenario_rs
scenario_fh

say "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
