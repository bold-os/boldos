#!/bin/sh
# tests/stress/zonemap.sh: kernel zone map filling, for the lifeboat's zone map sensor (docs/history/lifeboat-design-and-experiments.md, "The zone
# map"). One filler process grows one kernel zone at ZONE_RATE elements per second until the lifeboat reports
# ZONE_TARGET_PCT % of the zone map (status.json `resources.zone_map.pct`, written by a root lifeboat every poll), then
# holds until STRESS_SECS. Safety: at ZONE_STOP_PCT % (default 94; the kernel's own zone-map jetsam starts at 95 %) the
# script SIGKILLs the filler, which frees what it held.
#
#   ZONE_FILL=maps    (default) VM map entries in the filler's own map: mprotect every other page of a PROT_NONE
#                     reservation: each step adds two entries (the page and the gap after it; 64 bytes each in
#                     `VM.map.entries` on macOS 27; seen with vmmap on a dev Mac: 3,500 steps, 7,002 entries). The
#                     largest zone becomes VM.map.entries: the lifeboat (last_resort armed) should SIGKILL the filler
#                     at 90 % and log one `resource` line at 80 % and one at 90 %. Default target 93 %.
#   ZONE_FILL=knotes  EVFILT_USER knotes, one kqueue per filler process (128 bytes each in `knote.zone`). No
#                     per-process count covers that zone: the lifeboat must log at 80 % and 90 % and kill NOTHING.
#                     Default target 92 %. One process made only about 1,000 a second on the test Mac (0.1.36: the
#                     per-process knote hash chains grow with the count), so knotes uses ZONE_PROCS processes
#                     (default 256), each at ZONE_RATE / ZONE_PROCS; a child exits within 1 s of its parent.
#                     The knote zone does NOT shrink when the fillers exit (the test Mac, 0.1.41: 92 % rose to 98 % at
#                     cleanup, above the kernel's 95 % jetsam line). Reboot the Mac right after a knotes run.
#
# ZONE_RATE (default 50,000 steps a second, about 6.4 MB/s of zone) keeps the overshoot past the target near 1 % of a
# 6 GB zone map (the test Mac: 3/8 of 16 GB) per 10 s lifeboat poll; filling to 93 % takes about 15 min, so set
# STRESS_SECS=1500 or so. Run it as a test user (the lifeboat reads the zone map as root; the filler needs no privilege). The lifeboat must
# run as root with a release that has the sensor, or the script stops: it has no other reading of the zone map.
# FOR A DEDICATED TEST MAC ONLY. Needs BOLD_STRESS_DEDICATED=yes and cc (or ZONEFILL_BIN, built from the C below on
# a Mac of the same architecture). The filler exits by itself after its life (alarm, STRESS_SECS + 30 s); the trap
# kills it and deletes STRESS_DIR.
. "$(dirname "$0")/lib.sh"
stress_preflight
[ -n "${ZONEFILL_BIN:-}" ] || { command -v cc >/dev/null 2>&1 && cc --version >/dev/null 2>&1; } || die "needs cc (xcode-select --install) or ZONEFILL_BIN"
LBD="/Library/Application Support/BoldOS/lifeboat"
MODE=${ZONE_FILL:-maps}
case $MODE in maps) DEF=93 ;; knotes) DEF=92 ;; *) die "ZONE_FILL is maps or knotes" ;; esac
TARGET=${ZONE_TARGET_PCT:-$DEF}
STOP=${ZONE_STOP_PCT:-94}
RATE=${ZONE_RATE:-50000}
case $MODE in maps) PDEF=1 ;; knotes) PDEF=256 ;; esac
PROCS=${ZONE_PROCS:-$PDEF}
for v in "$TARGET" "$STOP" "$RATE" "$PROCS"; do case $v in *[!0-9]*|'') die "ZONE_TARGET_PCT, ZONE_STOP_PCT, ZONE_RATE and ZONE_PROCS are numbers";; esac; done
[ "$PROCS" -ge 1 ] && [ "$PROCS" -le 1000 ] || die "ZONE_PROCS is 1-1000"
[ "$TARGET" -lt "$STOP" ] && [ "$STOP" -le 94 ] || die "need ZONE_TARGET_PCT < ZONE_STOP_PCT <= 94"
lb_zone() { plutil -extract "resources.zone_map.$1" raw -o - "$LBD/status.json" 2>/dev/null || echo null; }
case $(lb_zone pct) in null|'') die "the lifeboat reports no zone map (not root, or a release without the sensor)";; esac
LIFE=$((STRESS_SECS + 30))
cat > "$STRESS_DIR/zonefill.c" <<'EOC'
/* boldos-stress-marker: argv: maps|knotes, elements per second, life (s), stop file, processes. Grows one kernel zone
   until the stop file exists, then holds. The first process prints the elements made by all, estimated as its own
   count times the processes, to stdout ten times a second. A child exits when its parent is gone. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
int main(int argc, char **argv) {
  if (argc != 6) return 64;
  int maps = strcmp(argv[1], "maps") == 0;
  long np = atol(argv[5]) > 0 ? atol(argv[5]) : 1;
  long rate = atol(argv[2]) / np;
  int child = 0;
  for (long i = 1; i < np && !child; i++) {
    pid_t p = fork();
    if (p == 0) child = 1;
    else if (p < 0) { fprintf(stderr, "fork refused at %ld\n", i); np = i; break; }
  }
  alarm((unsigned)atoi(argv[3]));
  const char *stop = argv[4];
  long page = sysconf(_SC_PAGESIZE), made = 0, batch = rate / 10 > 0 ? rate / 10 : 1;
  size_t chunk = (size_t)1 << 36; /* 64 GiB of address space per reservation: 2 M entries of 16 KiB pages */
  char *base = 0; size_t off = chunk;
  int kq = maps ? -1 : kqueue();
  struct stat st;
  for (;;) {
    if (stat(stop, &st) == 0) break;
    if (child && getppid() == 1) _exit(0);
    for (long n = 0; n < batch; n++) {
      if (maps) {
        if (off + 2 * (size_t)page > chunk) {
          base = mmap(0, chunk, PROT_NONE, MAP_ANON | MAP_PRIVATE, -1, 0);
          if (base == MAP_FAILED) { fprintf(stderr, "mmap: reservation refused at %ld\n", made); goto hold; }
          off = 0;
        }
        if (mprotect(base + off, (size_t)page, PROT_READ) != 0) { fprintf(stderr, "mprotect refused at %ld\n", made); goto hold; }
        off += 2 * (size_t)page;
      } else {
        struct kevent ev;
        EV_SET(&ev, (uintptr_t)made + 1, EVFILT_USER, EV_ADD | EV_DISABLE, 0, 0, 0);
        if (kevent(kq, &ev, 1, 0, 0, 0) != 0) { fprintf(stderr, "kevent refused at %ld\n", made); goto hold; }
      }
      made++;
    }
    if (!child) { printf("%ld\n", made * np); fflush(stdout); }
    struct timespec ts = {0, 100000000}; nanosleep(&ts, 0);
  }
hold:
  if (!child) { printf("%ld\n", made * np); fflush(stdout); }
  for (;;) { if (child && getppid() == 1) _exit(0); sleep(1); }
}
EOC
if [ -n "${ZONEFILL_BIN:-}" ]; then cp "$ZONEFILL_BIN" "$STRESS_DIR/lb-zonefill" && chmod 755 "$STRESS_DIR/lb-zonefill" || die "ZONEFILL_BIN"
else cc -O1 -o "$STRESS_DIR/lb-zonefill" "$STRESS_DIR/zonefill.c" || die "cc failed"; fi
emit "{\"stress\":\"zonemap\",\"ts\":$(date +%s),\"mode\":\"$MODE\",\"target_pct\":$TARGET,\"stop_pct\":$STOP,\"rate\":$RATE,\"procs\":$PROCS,\"start_pct\":$(lb_zone pct),\"limit\":$(lb_zone limit)}"
"$STRESS_DIR/lb-zonefill" "$MODE" "$RATE" "$LIFE" "$STRESS_DIR/stop" "$PROCS" > "$STRESS_DIR/made" &
FILLER=$!
stress_bg $FILLER
while stress_left; do
  pct=$(lb_zone pct)
  case $pct in *[!0-9]*|'') pct=0 ;; esac
  [ "$pct" -ge "$TARGET" ] && : > "$STRESS_DIR/stop"
  if [ "$pct" -ge "$STOP" ] && kill -0 "$FILLER" 2>/dev/null; then kill -KILL "$FILLER"; emit "{\"stress\":\"zonemap\",\"ts\":$(date +%s),\"safety_kill\":$pct}"; fi
  alive=false; kill -0 "$FILLER" 2>/dev/null && alive=true
  made=$(tail -n 1 "$STRESS_DIR/made" 2>/dev/null)
  case $made in *[!0-9]*) made=0 ;; esac
  emit "{\"stress\":\"zonemap\",\"ts\":$(date +%s),\"pct\":$(lb_zone pct),\"largest\":\"$(lb_zone largest)\",\"made\":${made:-0},\"filler_alive\":$alive,\"zone_lines\":$(grep -c '"key":"zone_map' "$LBD/lifeboat.jsonl" 2>/dev/null || echo 0)}"
  sleep 2
done
