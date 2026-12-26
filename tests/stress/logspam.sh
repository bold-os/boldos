#!/bin/sh
# tests/stress/logspam.sh: log spam from a workload row: stdout as fast as it can. The row's s6-log caps its files;
# the row's disk writes count against its write budget.
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
stress_rows_install "{ \"rows\": [ $(stress_row stress-log normal logspam "" "\"log\": { \"capMb\": ${STRESS_LOG_CAP_MB:-4} }") ] }"
while stress_left; do
  emit "{\"stress\":\"logspam\",\"ts\":$(date +%s),\"log_kb\":$(sudo du -sk /var/boldos/sup/logs/stress-log 2>/dev/null | awk '{print $1}' || echo 0)}"
  sleep 10
done
