#!/bin/sh
# tests/stress/forkbomb.sh: a bounded fork bomb in a workload row: 2000 children at a time against the row's nproc
# limit of 300. The row hits its own limit; the supervisor keeps 256 processes of room and keeps supervising.
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
#
# FORK_UIDS="nobody daemon" (needs passwordless sudo): instead of the row, one fork loop per named user, each in its
# own process group, to fill the WHOLE process table (kern.maxproc) past any one uid's kern.maxprocperuid. This is
# the lifeboat's `procs` sensor test (docs/history/lifeboat-design-and-experiments.md, "Kernel tables and other resources"): at 90 % of maxproc it
# should SIGSTOP and SIGKILL the largest group (last_resort armed, the shipped default), log one "resource" line on
# entry and one on exit, and a new SSH login should work again within about 20 s. Each loop's parent exits after its
# life (alarm, STRESS_SECS + 30 s) and every child sleeps 5 s and exits, so the load ends by itself if this script is
# lost. While the table is full this script's own commands may fail to fork: its lines then stop until it drains.
. "$(dirname "$0")/lib.sh"
stress_preflight
LBD="/Library/Application Support/BoldOS/lifeboat"
if [ -z "${FORK_UIDS:-}" ]; then
  stress_rows_install "{ \"rows\": [ $(stress_row stress-fork background fork '"2000"' '"limits": { "nproc": 300 }') ] }"
  while stress_left; do
    emit "{\"stress\":\"fork\",\"ts\":$(date +%s),\"procs_boldsvc\":$(ps -U _boldsvc -o pid= | wc -l | tr -d ' ')}"
    sleep 5
  done
  exit 0
fi
sudo -n true 2>/dev/null || die "FORK_UIDS needs passwordless sudo"
LIFE=$((STRESS_SECS + 30))
emit "{\"stress\":\"fork-uids\",\"ts\":$(date +%s),\"uids\":\"$FORK_UIDS\",\"maxproc\":$(sysctl -n kern.maxproc),\"maxprocperuid\":$(sysctl -n kern.maxprocperuid)}"
for u in $FORK_UIDS; do
  # setpgrp: its own group (not this script's), so the lifeboat's group kill cannot take the harness with it.
  sudo -n -u "$u" perl -e '$0 = "boldos-stress-marker fork"; setpgrp(0, 0); alarm(shift); $SIG{CHLD} = "IGNORE"; while (1) { my $p = fork(); if (!defined $p) { select(undef, undef, undef, 0.05); next } if ($p == 0) { alarm(0); sleep 5; exit 0 } }' "$LIFE" &
  stress_bg $!
done
lb_procs() { plutil -extract resources.procs.value raw -o - "$LBD/status.json" 2>/dev/null || echo null; }
while stress_left; do
  emit "{\"stress\":\"fork-uids\",\"ts\":$(date +%s),\"lifeboat_procs\":$(lb_procs),\"procs\":$(ps -A -o pid= 2>/dev/null | wc -l | tr -d ' ')}"
  sleep 5
done
