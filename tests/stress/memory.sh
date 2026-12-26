#!/bin/sh
# tests/stress/memory.sh: memory pressure. memory_pressure -l critical (real allocation; -S only simulates the notification and the kernel level never moved on the test Mac) holds the box at critical, and two balloon rows
# (background 2 GB, normal 2 GB) give the guard something to shed: background first, then normal, never control.
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
stress_rows_install "{ \"rows\": [ $(stress_row stress-balloon-bg background balloon '"2048"'), $(stress_row stress-balloon normal balloon '"2048"') ] }"
sleep 10
emit "{\"stress\":\"memory\",\"phase\":\"critical\",\"ts\":$(date +%s)}"
memory_pressure -l critical >"$STRESS_DIR/mp.log" 2>&1 & stress_bg $!
while stress_left; do
  emit "{\"stress\":\"memory\",\"ts\":$(date +%s),\"level\":$(sysctl -n kern.memorystatus_vm_pressure_level)}"
  sleep 5
done
