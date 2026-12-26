#!/bin/sh
# tests/stress/write-outside.sh: the write-budget negative control (docs/history/resource-guard-full.md, "Inferred bytes never throttle or stop a row"): a root writer
# outside every row (about 200 MB/s) while a swarm row (short-lived children, 1 GB/day budget) reaps children, so the
# guard bills it inferred bytes. Pass: the pause test fails (freezing the row does not drop the volume rate),
# guard.write.outside, and the row is never stopped. Copy into ~/stress next to lib.sh and worker.sh.
. "$(dirname "$0")/lib.sh"
stress_preflight
stress_rows_install "{ \"rows\": [ $(stress_row stress-swarm normal swarm '"8"' '"writeBudgetGbDay": 1') ] }"
mkdir -p "$STRESS_DIR/rootw"
sudo -n sh -c 'end=$(( $(date +%s) + '"$STRESS_SECS"' )); while [ $(date +%s) -lt $end ]; do dd if=/dev/zero of="$1/w" bs=1m count=200 2>/dev/null; sync; rm -f "$1/w"; sleep 1; done' rootw "$STRESS_DIR/rootw" &
ROOTW=$!
stress_bg $ROOTW
emit "{\"stress\":\"write-outside\",\"ts\":$(date +%s),\"rootw\":$ROOTW}"
while stress_left; do
  emit "{\"stress\":\"write-outside\",\"ts\":$(date +%s),\"row\":$("$BOLDOS" status --json 2>/dev/null | plutil -extract data.guard.sup json -o - - 2>/dev/null | tr -d '\n' | head -c 3000 || echo null)}"
  sleep 10
done
