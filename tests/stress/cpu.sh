#!/bin/sh
# tests/stress/cpu.sh: CPU starvation. Phase 1: 2 x ncpu busy loops as this (unprivileged) user. Phase 2 (with sudo):
# the same load as a normal workload row and a background row, so the spawn policy (nice 5 / 10) applies.
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
n=$(( $(sysctl -n hw.ncpu) * ${STRESS_CPU_MULT:-2} ))   # busy loops per core; STRESS_CPU_MULT=16 gives load 200+ on 12 cores
emit "{\"stress\":\"cpu\",\"phase\":\"user\",\"spinners\":$n,\"ts\":$(date +%s)}"
i=0
while [ "$i" -lt "$n" ]; do sh -c ': boldos-stress-marker; while :; do :; done' & stress_bg $!; i=$((i + 1)); done
half=$(( STRESS_SECS / 2 ))
sleep "$half"
for p in $STRESS_PIDS; do kill "$p" 2>/dev/null; done
STRESS_PIDS=""
emit "{\"stress\":\"cpu\",\"phase\":\"rows\",\"ts\":$(date +%s)}"
stress_rows_install "{ \"rows\": [ $(stress_row stress-cpu normal spin "\"$n\""), $(stress_row stress-cpubg background spin "\"$n\"") ] }"
while stress_left; do sleep 5; done
