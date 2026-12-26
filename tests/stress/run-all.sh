#!/bin/sh
# tests/stress/run-all.sh: each stress script in turn, with probe.sh next to it. FOR A DEDICATED TEST MAC ONLY.
#   BOLD_STRESS_DEDICATED=yes STRESS_SECS=300 sh tests/stress/run-all.sh [cpu memory disk-fill ssd-writes fd forkbomb logspam]
# The probe's svc stop targets each script's offender row. Results: one .jsonl per script in $HOME.
[ "${BOLD_STRESS_DEDICATED:-}" = yes ] || { echo "stress: for a dedicated test Mac only: set BOLD_STRESS_DEDICATED=yes" >&2; exit 2; }
d=$(dirname "$0")
[ $# -gt 0 ] || set -- cpu memory disk-fill ssd-writes fd forkbomb logspam
for s in "$@"; do
  case $s in
    cpu) row=stress-cpu;; memory) row=stress-balloon;; ssd-writes) row=stress-writes;;
    forkbomb) row=stress-fork;; logspam) row=stress-log;; *) row="";;
  esac
  out=$HOME/boldos-stress-$s-$(date +%Y%m%d-%H%M%S).jsonl
  STRESS_DIR=/var/tmp/boldos-stress-$s STRESS_OUT=$out sh "$d/$s.sh" &
  sp=$!
  STRESS_DIR=/var/tmp/boldos-stress-probe-$s STRESS_OUT=$out PROBE_STOP_ROW=$row sh "$d/probe.sh"
  wait "$sp"
  echo "stress: $s done: $out" >&2
done
