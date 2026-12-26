#!/bin/sh
# tests/stress/disk-fill.sh: fill the data volume to 0 bytes free. Files go only into STRESS_DIR/fill, and the trap deletes
# STRESS_DIR on any exit (also on Ctrl-C). Check with df after a run. helperd must keep answering, keep its
# journal and audit (the reserve), and refuse a download with exit 4.
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
mkdir -p "$STRESS_DIR/fill"
i=0
# 1 GB files until the disk refuses, then 1 MB files until it refuses again, then hold. Real blocks (dd), not
# sparse files: a sparse file takes no space.
for count in 1024 1; do
  while stress_left && fill_room && dd if=/dev/zero of="$STRESS_DIR/fill/f$i" bs=1m count="$count" 2>/dev/null; do
    i=$((i + 1))
  done
done
emit "{\"stress\":\"disk\",\"phase\":\"full\",\"files\":$i,\"free_kb\":$(df -k "$STRESS_DIR" | awk 'NR==2 {print $4}'),\"ts\":$(date +%s)}"
r=$(timed "$BOLDOS" model pull --model "${STRESS_MODEL:-qwen3:1.7b}")
emit "{\"stress\":\"disk\",\"probe\":\"model_pull\",\"ms\":${r% *},\"rc\":${r#* },\"want_rc\":4}"
while stress_left; do sleep 5; done
