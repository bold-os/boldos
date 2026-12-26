#!/bin/sh
# tests/stress/probe.sh: is BoldOS responsive? FOR A DEDICATED TEST MAC ONLY (it is safe by itself, but it is
# meant to run next to the stress scripts). Every second, each in its own loop, it times:
#   boldos status --json, boldos verify --json, GET http://127.0.0.1:8480/ (the dashboard page), and
#   boldos svc stop <PROBE_STOP_ROW> (only when PROBE_STOP_ROW is set: the offender row of the test).
# One JSON line per probe: {"probe","ts","t0","ms","rc"} (ts: whole seconds, kept for older readers; t0: start of the
# call in epoch milliseconds, so tests/stress/summarize.mts can compute exact intervals; web: rc is the HTTP status,
# 000 for no answer). Runs STRESS_SECS (default 120). The pass rule (docs/parts/guard.md): status <= 2000 ms,
# verify <= 45000 ms, web <= 2000 ms, svc stop <= 10000 ms, every rc 0 (verify: 0 or 2), web 200.
# A call over its bound, or with a bad rc, also takes a bounded snapshot (tests/stress/snap.sh) into
# ${STRESS_OUT%.jsonl}.snaps/snap-<t0>/: at most one per 20 s and STRESS_SNAP_MAX (default 10) per run.
. "$(dirname "$0")/lib.sh"
stress_preflight

SNAPS=${STRESS_OUT%.jsonl}.snaps
SNAP_SH=$(dirname "$0")/snap.sh
rmdir "$SNAPS/.lock" 2>/dev/null || true   # a lock left by a killed run

bound_ms() { case $1 in verify) echo 45000;; svc_stop|offender_stop) echo 10000;; *) echo 2000;; esac; }
rc_ok() { case $1 in verify) [ "$2" = 0 ] || [ "$2" = 2 ];; web) [ "$2" = 200 ];; *) [ "$2" = 0 ];; esac; }

# snapshot <probe> <t0>: one at a time (a lock directory), rate-limited, capped. Runs in the background of the loop.
snapshot() {
  mkdir -p "$SNAPS" 2>/dev/null; mkdir "$SNAPS/.lock" 2>/dev/null || return 0
  _now=$(date +%s); _last=$(cat "$SNAPS/.last" 2>/dev/null || echo 0)
  _n=$(find "$SNAPS" -maxdepth 1 -name 'snap-*' 2>/dev/null | wc -l | tr -d ' ')
  if [ $((_now - _last)) -ge 20 ] && [ "$_n" -lt "${STRESS_SNAP_MAX:-10}" ]; then
    echo "$_now" >"$SNAPS/.last"
    sh "$SNAP_SH" "$SNAPS/snap-$2" "$1" >/dev/null 2>&1
  fi
  rmdir "$SNAPS/.lock"
}

# report <probe> <t0> <ms> <rc>: the JSON line, then a snapshot when the call was slow or failed.
report() {
  if [ "$1" = web ]; then _rc="\"$4\""; else _rc=$4; fi   # web: the rc is an HTTP status string, as before
  emit "{\"probe\":\"$1\",\"ts\":$(date +%s),\"t0\":$2,\"ms\":$3,\"rc\":$_rc}"
  if ! rc_ok "$1" "$4" || awk -v m="$3" -v b="$(bound_ms "$1")" 'BEGIN { exit !(m > b) }'; then
    snapshot "$1" "$2" &
  fi
}

loop() { # loop <name> <command...>
  name=$1; shift
  while stress_left; do
    t0=$(now_ms); t0=${t0%.*}
    r=$(timed "$@")
    report "$name" "$t0" "${r% *}" "${r#* }"
    sleep 1
  done
  wait
}

web() {
  while stress_left; do
    t0=$(now_ms); t0=${t0%.*}
    r=$(curl -s -o /dev/null --max-time 30 -w '%{http_code} %{time_total}' http://127.0.0.1:8480/)
    ms=$(awk -v t="${r#* }" 'BEGIN { printf "%.2f", t * 1000 }')
    report web "$t0" "$ms" "${r% *}"
    sleep 1
  done
  wait
}

loop status "$BOLDOS" status --json & stress_bg $!
loop verify "$BOLDOS" verify --json & stress_bg $!
web & stress_bg $!
if [ -n "${PROBE_STOP_ROW:-}" ]; then
  loop svc_stop "$BOLDOS" svc stop "$PROBE_STOP_ROW" & stress_bg $!
fi
wait
