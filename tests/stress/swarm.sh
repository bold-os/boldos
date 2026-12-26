#!/bin/sh
# tests/stress/swarm.sh: a swarm of short-lived processes as a BoldOS row (worker.sh swarm), the shape that held
# the owner's Mac at load 100-125 for hours on 2026-11-06 while per-pid rules saw nothing. Measure the guard's tick gap and
# the probes while it runs. STRESS_SWARM_N processes per batch (default 40).
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap removes the row and deletes
# STRESS_DIR. Run probe.sh next to it. Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
stress_rows_install "{ \"rows\": [ $(stress_row stress-swarm normal swarm "\"${STRESS_SWARM_N:-40}\"") ] }"
while stress_left; do
  emit "{\"stress\":\"swarm\",\"ts\":$(date +%s),\"load\":\"$(sysctl -n vm.loadavg | awk '{print $2}')\",\"procs\":$(ps -ax | wc -l | tr -d ' ')}"
  sleep 5
done
