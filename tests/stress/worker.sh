#!/bin/sh
# tests/stress/worker.sh: the program of a stress row (lib.sh installs it to /Library/BoldOS/stress and the
# supervisor runs it as _boldsvc). FOR A DEDICATED TEST MAC ONLY. It runs until the supervisor stops it; the
# stress script's trap removes the row. Everything it writes is under its cwd, the stress directory.
#
#   worker.sh spin <n>          n busy loops
#   worker.sh balloon <mb>      hold about mb MB of memory (grep keeps one huge line in memory)
#   worker.sh fork <n>          a bounded fork bomb: n sleeping children at a time, replaced as they end
#   worker.sh logspam           write to stdout as fast as it can (the row's s6-log takes it)
#   worker.sh writes <mb>       write and fsync mb MB again and again (an SSD write storm)
#   worker.sh swarm <n>         batches of n short-lived pipelines, forever (an agent-style test loop)
mode=$1
n=${2:-1}
case $mode in
  spin)
    i=0
    while [ "$i" -lt "$n" ]; do (while :; do :; done) & i=$((i + 1)); done
    wait ;;
  balloon)
    # Hold n MB of random bytes in one perl string until killed. The old form (/dev/zero | tr | grep -c y) never
    # held anything: grep exits after counting, and one repeated byte compresses to almost nothing anyway. On
    # the test Mac the memory test never left pressure level 1.
    exec perl -e 'open(my $r, "<", "/dev/urandom") or die; my $x = ""; my $n = shift; while (length($x) < $n) { read($r, $x, 1 << 24, length($x)) or die } sleep 100000' "$((n * 1048576))" ;;
  fork)
    # A fork bomb that KEEPS TRYING: the old sh loop died at the first EAGAIN, so on the test Mac the "bomb" was a failed
    # row and never held the process table. This forks until refused, waits 50 ms, and tries again; each child sleeps
    # 5 s and exits, so the row sits at its process cap for as long as it runs. n is unused (the cap is the limit).
    exec perl -e '$SIG{CHLD} = "IGNORE"; my $fails = 0; while (1) { my $p = fork(); if (!defined $p) { $fails++; select(undef, undef, undef, 0.05); next } if ($p == 0) { sleep 5; exit 0 } }' ;;
  logspam)
    while :; do echo "stress logspam $(date +%s) xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"; done ;;
  writes)
    while :; do
      dd if=/dev/zero of="./writes.$$" bs=1m count="$n" 2>/dev/null
      sync
      rm -f "./writes.$$"
    done ;;
  swarm)
    # An agent-style test loop: batches of n short-lived pipelines (sh, date, awk, grep, sed), forever. Each process
    # lives milliseconds, so no per-pid rule sees it (the owner's Mac, 2026-11-06: such a swarm held load 100-125 for hours).
    while :; do
      i=0
      while [ "$i" -lt "$n" ]; do
        sh -c 'x=$(date +%s); echo "$x" | awk "{print \$1 * 2}" | grep -c . | sed s/1/2/ >/dev/null' &
        i=$((i + 1))
      done
      wait
    done ;;
  *) echo "worker.sh: unknown mode $mode" >&2; exit 64 ;;
esac
