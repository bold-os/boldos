#!/bin/sh
# tests/stress/threadbomb.sh: thread exhaustion, for the lifeboat's `threads` sensor (docs/history/lifeboat-design-and-experiments.md, "Kernel tables
# and other resources"). THREAD_PROCS processes each create threads (16 KB stacks, parked in pause()) up to the
# per-task limit, until the system total reaches THREAD_TARGET_PCT (default 95) % of kern.num_threads (thread_max).
# The lifeboat (last_resort armed, the shipped default) should SIGKILL the top thread holder at 90 %, one per 10 s,
# and log one "resource" line on entry and one on exit.
# FOR A DEDICATED TEST MAC ONLY. Needs BOLD_STRESS_DEDICATED=yes and a C compiler (cc, the Command Line Tools). Each
# holder exits by itself after its life (alarm(2), STRESS_SECS + 30 s) even if this script is lost; the trap kills
# what it started and deletes STRESS_DIR. Memory: about 40 KB per thread (user stack, guard, kernel stack), so
# 80,000 threads is about 3 GB.
. "$(dirname "$0")/lib.sh"
stress_preflight
# A headless test Mac often has no developer tools: THREADBOMB_BIN=<a prebuilt lb-threadbomb> (built from the C below on
# another Mac of the same architecture) skips the compile.
[ -n "${THREADBOMB_BIN:-}" ] || { xcode-select -p >/dev/null 2>&1 && command -v cc >/dev/null 2>&1; } || die "needs cc (xcode-select --install) or THREADBOMB_BIN"
LBD="/Library/Application Support/BoldOS/lifeboat"
MAX=$(sysctl -n kern.num_threads) || die "no kern.num_threads"
PER=$(sysctl -n kern.num_taskthreads) || die "no kern.num_taskthreads"
PCT=${THREAD_TARGET_PCT:-95}
case $PCT in *[!0-9]*|'') die "THREAD_TARGET_PCT must be a number";; esac
[ "$PCT" -le 99 ] || die "THREAD_TARGET_PCT is at most 99"
WANT=$((MAX * PCT / 100))
EACH=$((PER - 64))
NPROC=${THREAD_PROCS:-$(( (WANT + EACH - 1) / EACH ))}
LIFE=$((STRESS_SECS + 30))
cat > "$STRESS_DIR/threadbomb.c" <<'EOC'
/* boldos-stress-marker: argv: threads, life (s), result file. Parks threads until refused or the count is reached. */
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
static void *park(void *a) { (void)a; for (;;) pause(); return 0; }
int main(int argc, char **argv) {
  if (argc != 4) return 64;
  long want = atol(argv[1]), n = 0;
  alarm((unsigned)atoi(argv[2]));
  pthread_attr_t at;
  pthread_t t;
  pthread_attr_init(&at);
  pthread_attr_setstacksize(&at, PTHREAD_STACK_MIN);
  pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
  while (n < want && pthread_create(&t, &at, park, 0) == 0) n++;
  FILE *f = fopen(argv[3], "w");
  if (f) { fprintf(f, "%ld\n", n); fclose(f); }
  for (;;) pause();
}
EOC
if [ -n "${THREADBOMB_BIN:-}" ]; then cp "$THREADBOMB_BIN" "$STRESS_DIR/lb-threadbomb" && chmod 755 "$STRESS_DIR/lb-threadbomb" || die "THREADBOMB_BIN"
else cc -O1 -o "$STRESS_DIR/lb-threadbomb" "$STRESS_DIR/threadbomb.c" || die "cc failed"; fi
emit "{\"stress\":\"threads\",\"ts\":$(date +%s),\"thread_max\":$MAX,\"per_task\":$PER,\"target\":$WANT,\"procs\":$NPROC,\"each\":$EACH}"
i=0
while [ "$i" -lt "$NPROC" ]; do
  "$STRESS_DIR/lb-threadbomb" "$EACH" "$LIFE" "$STRESS_DIR/threads.$i" &
  stress_bg $!
  echo "$!" > "$STRESS_DIR/pid.$i"
  i=$((i + 1))
done
# The lifeboat's own reading (status.json `resources.threads`): no system call gives the total from the shell.
lb_threads() { plutil -extract resources.threads.value raw -o - "$LBD/status.json" 2>/dev/null || echo null; }
while stress_left; do
  alive=0
  i=0
  while [ "$i" -lt "$NPROC" ]; do
    kill -0 "$(cat "$STRESS_DIR/pid.$i")" 2>/dev/null && alive=$((alive + 1))
    i=$((i + 1))
  done
  emit "{\"stress\":\"threads\",\"ts\":$(date +%s),\"lifeboat_threads\":$(lb_threads),\"holders_alive\":$alive,\"created\":\"$(cat "$STRESS_DIR"/threads.* 2>/dev/null | tr '\n' ' ')\"}"
  sleep 5
done
