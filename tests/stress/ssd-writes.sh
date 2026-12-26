#!/bin/sh
# tests/stress/ssd-writes.sh: an SSD write storm from a workload row: 256 MB written and synced in a loop. With
# writeBudgetGbDay 2 the row is throttled (taskpolicy -b) at 2 GB and stopped at 4 GB.
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
stress_rows_install "{ \"rows\": [ $(stress_row stress-writes normal writes '"256"' '"writeBudgetGbDay": 2') ] }"
while stress_left; do
  emit "{\"stress\":\"ssd\",\"ts\":$(date +%s),\"guard\":$("$BOLDOS" status --json 2>/dev/null | plutil -extract data.guard.sup json -o - - 2>/dev/null || echo null)}"
  sleep 10
done
