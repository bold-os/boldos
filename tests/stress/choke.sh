#!/bin/sh
# tests/stress/choke.sh: every load at once, with probe.sh beside it. FOR A DEDICATED TEST MAC ONLY.
#   BOLD_STRESS_DEDICATED=yes STRESS_SECS=600 sh tests/stress/choke.sh
# The single-resource scripts (run-all.sh) choke one thing at a time. This one asks the question the goal asks: does
# BoldOS stay responsive while the Mac is otherwise completely choked? All of these run together, for STRESS_SECS:
#   - CPU: hw.ncpu x STRESS_CPU_MULT busy loops as the calling user (not a row, so no BoldOS policy applies to them),
#     plus the rows stress-cpu (normal) and stress-cpubg (background), each with the same count;
#   - memory: the rows stress-balloon and stress-balloon-bg (2 GB each), `memory_pressure -l critical`, and (the part
#     that reaches critical on a 16 GB Mac; the first run, 2026-12-14, stayed at level 1 without it) root holders as in
#     memory-critical.sh: one more 1 GB holder every 3 s, to at most 160% of RAM, until the kernel says critical (4).
#     With the disk full, swap cannot grow;
#   - SSD writes: the row stress-writes (256 MB per burst, a 2 GB/day budget);
#   - logs: the row stress-log (spam, a 4 MB cap);
#   - processes: the rows stress-fork (background, nproc 300) and stress-swarm (40 short-lived processes per batch);
#   - disk: from CHOKE_FILL_AT seconds (default 30), the data volume is filled until a 1-block write fails;
#   - CHOKE_TABLES=yes (the default): the file table (3 holders, each 32% of kern.maxfiles: 96% in all, over the lifeboat's 95% line with room left for the probe)
#     and the thread table (holders to 90% of kern.num_threads, as threadbomb.sh; needs cc or THREADBOMB_BIN);
#   - CHOKE_THERMAL=<0-4> (default 2): the thermal pressure level posted with notifyutil, as thermal.sh THERMAL_FAKE
#     (the spinners above are the real heat); level 0 is posted again in the trap.
# The probe's results go to a small RAM disk, so the full disk cannot drop them; the trap copies them to
# $HOME/boldos-choke-<stamp>.jsonl after it has deleted the fill. The probe's svc stop targets stress-cpu.
# Summarize: node tests/stress/summarize.mts <file>. Pass rule: docs/parts/guard.md (probe.sh's header).
. "$(dirname "$0")/lib.sh"
stress_preflight
sudo -n true 2>/dev/null || die "needs passwordless sudo"

STAMP=$(date +%Y%m%d-%H%M%S)
FINAL=$HOME/boldos-choke-$STAMP.jsonl
RAMDEV=$(hdiutil attach -nomount ram://262144 | awk '{print $1}') || die "no RAM disk"
RAMMNT=/var/tmp/boldos-choke-ram-$STAMP
newfs_hfs -v choke "$RAMDEV" >/dev/null 2>&1 && mkdir -p "$RAMMNT" && sudo -n mount -t hfs "$RAMDEV" "$RAMMNT" &&
  sudo -n chown "$(id -u)" "$RAMMNT" || { hdiutil detach "$RAMDEV" >/dev/null 2>&1; die "cannot mount the RAM disk"; }
STRESS_OUT=$RAMMNT/choke.jsonl

choke_cleanup() {
  set +e
  [ -s "$STRESS_DIR/mc.pgid" ] && sudo -n kill -KILL -- "-$(cat "$STRESS_DIR/mc.pgid")" 2>/dev/null
  sudo -n pkill -KILL -f boldos-stress-mc-holder 2>/dev/null
  [ -n "${CHOKE_THERMAL_SET:-}" ] && sudo -n notifyutil -s com.apple.system.thermalpressurelevel 0 && sudo -n notifyutil -p com.apple.system.thermalpressurelevel
  rm -rf "$STRESS_DIR/fill"            # first: the row restore below writes to the same volume
  stress_cleanup                     # kills the loads and the probe, drops the rows, deletes the fill
  cp "$RAMMNT"/choke.jsonl "$FINAL" 2>/dev/null
  [ -d "$RAMMNT"/choke.snaps ] && cp -R "$RAMMNT"/choke.snaps "${FINAL%.jsonl}.snaps" 2>/dev/null
  sudo -n umount "$RAMMNT" 2>/dev/null; hdiutil detach "$RAMDEV" >/dev/null 2>&1; rmdir "$RAMMNT" 2>/dev/null
  echo "choke: results in $FINAL" >&2
}
trap choke_cleanup EXIT

n=$(( $(sysctl -n hw.ncpu) * ${STRESS_CPU_MULT:-2} ))
emit "{\"stress\":\"choke\",\"phase\":\"start\",\"spinners\":$n,\"secs\":$STRESS_SECS,\"ts\":$(date +%s)}"
i=0
while [ "$i" -lt "$n" ]; do sh -c ': boldos-stress-marker; while :; do :; done' & stress_bg $!; i=$((i + 1)); done

stress_rows_install "{ \"rows\": [
  $(stress_row stress-cpu normal spin "\"$n\""), $(stress_row stress-cpubg background spin "\"$n\""),
  $(stress_row stress-balloon normal balloon '"2048"'), $(stress_row stress-balloon-bg background balloon '"2048"'),
  $(stress_row stress-writes normal writes '"256"' '"writeBudgetGbDay": 2'),
  $(stress_row stress-log normal logspam "" "\"log\": { \"capMb\": 4 }"),
  $(stress_row stress-fork background fork '"2000"' '"limits": { "nproc": 300 }'),
  $(stress_row stress-swarm normal swarm '"40"') ] }"

# The probe gets a shorter life than the loads, so its trap runs before ours.
STRESS_DIR=/var/tmp/boldos-stress-choke-probe STRESS_SECS=$((STRESS_SECS - 5)) STRESS_OUT=$STRESS_OUT \
  PROBE_STOP_ROW=stress-cpu sh "$(dirname "$0")/probe.sh" >/dev/null & stress_bg $!

sleep 10
memory_pressure -l critical > /dev/null 2>&1 & stress_bg $!
emit "{\"stress\":\"choke\",\"phase\":\"memory-critical\",\"ts\":$(date +%s)}"
# The root holders (memory-critical.sh's body): each holds 1 GB and exits by itself after its life, even if we are lost.
cat > "$STRESS_DIR/mc.body" <<'BODY'
: boldos-stress-mc-holder
echo $$ > "$1/mc.pgid"
( sleep "$3"; kill -KILL 0 ) &
while read -r _; do
  perl -e 'open(my $r, "<", "/dev/urandom") or die; my $x = ""; my $n = shift; while (length($x) < $n) { read($r, $x, 1 << 24, length($x)) or die } sleep shift' "$(($2 * 1048576))" "$3" boldos-stress-mc-holder &
done
wait
BODY
mkfifo "$STRESS_DIR/mc.fifo" || die "no fifo"
sudo -n perl -e 'setpgrp(0, 0); exec "/bin/sh", @ARGV' "$STRESS_DIR/mc.body" "$STRESS_DIR" 1024 "$((STRESS_SECS + 60))" < "$STRESS_DIR/mc.fifo" &
exec 4> "$STRESS_DIR/mc.fifo"
MAXH=$(( $(sysctl -n hw.memsize) / 1048576 * 160 / 100 / 1024 )); ADDED=0
# add_holder: called between the other steps; one more holder unless the kernel already says critical.
add_holder() {
  [ "$(sysctl -n kern.memorystatus_vm_pressure_level)" -ge 4 ] && return 0
  [ "$ADDED" -lt "$MAXH" ] || return 0
  echo add >&4; ADDED=$((ADDED + 1))
}

if [ "${CHOKE_TABLES:-yes}" = yes ]; then
  LIFE=$((STRESS_SECS + 30))
  MAXF=$(sysctl -n kern.maxfiles); PERP=$(sysctl -n kern.maxfilesperproc)
  EACH=$((MAXF * 32 / 100)); [ "$EACH" -le "$((PERP - 16))" ] || EACH=$((PERP - 16))
  i=0; while [ "$i" -lt 3 ]; do
    ( ulimit -n "$PERP" 2>/dev/null; exec perl -e '$0 = "boldos-stress-marker fd"; alarm(shift); my $want = shift; my @h;
      for (1 .. $want) { open(my $fh, "<", "/dev/null") or last; push @h, $fh } sleep 100000' "$LIFE" "$EACH" ) & stress_bg $!
    i=$((i + 1))
  done
  printf '%s\n' '#include <pthread.h>' '#include <stdio.h>' '#include <stdlib.h>' '#include <unistd.h>' '#include <limits.h>' \
    'static void *park(void *a) { (void)a; for (;;) pause(); return 0; }' \
    'int main(int c, char **v) { if (c != 3) return 64; long w = atol(v[1]), n = 0; alarm((unsigned)atoi(v[2]));' \
    '  pthread_attr_t at; pthread_t t; pthread_attr_init(&at); pthread_attr_setstacksize(&at, PTHREAD_STACK_MIN);' \
    '  pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED); while (n < w && pthread_create(&t, &at, park, 0) == 0) n++;' \
    '  for (;;) pause(); }' > "$STRESS_DIR/tb.c"
  # /usr/bin/cc with no developer tools is a shim that opens the "Install Command Line Developer Tools" dialog on the
  # Mac's screen: ask xcode-select first, never the shim.
  if [ -n "${THREADBOMB_BIN:-}" ]; then cp "$THREADBOMB_BIN" "$STRESS_DIR/lb-threadbomb"
  elif xcode-select -p >/dev/null 2>&1; then cc -O1 -o "$STRESS_DIR/lb-threadbomb" "$STRESS_DIR/tb.c"; else false; fi ||
    die "no thread holder (cc or THREADBOMB_BIN)"
  TMAX=$(sysctl -n kern.num_threads); TPER=$(sysctl -n kern.num_taskthreads); TEACH=$((TPER - 64))
  TN=$(( (TMAX * 90 / 100 + TEACH - 1) / TEACH ))
  i=0; while [ "$i" -lt "$TN" ]; do "$STRESS_DIR/lb-threadbomb" "$TEACH" "$LIFE" & stress_bg $!; i=$((i + 1)); done
  emit "{\"stress\":\"choke\",\"phase\":\"tables\",\"fd_each\":$EACH,\"maxfiles\":$MAXF,\"thread_holders\":$TN,\"thread_each\":$TEACH,\"thread_max\":$TMAX,\"ts\":$(date +%s)}"
fi
TL=${CHOKE_THERMAL:-2}
case $TL in [1-4]) sudo -n notifyutil -s com.apple.system.thermalpressurelevel "$TL" && sudo -n notifyutil -p com.apple.system.thermalpressurelevel &&
  CHOKE_THERMAL_SET=yes && emit "{\"stress\":\"choke\",\"phase\":\"thermal\",\"level\":$TL,\"ts\":$(date +%s)}";; esac
w=$(( ${CHOKE_FILL_AT:-30} - 10 )); while [ "$w" -gt 0 ]; do add_holder; sleep 3; w=$((w - 3)); done
emit "{\"stress\":\"choke\",\"phase\":\"fill\",\"ts\":$(date +%s)}"
mkdir -p "$STRESS_DIR/fill"
i=0
for count in 1024 1; do
  while stress_left && fill_room && dd if=/dev/zero of="$STRESS_DIR/fill/f$i" bs=1m count="$count" 2>/dev/null; do i=$((i + 1)); add_holder; done
done
emit "{\"stress\":\"choke\",\"phase\":\"full\",\"files\":$i,\"free_kb\":$(df -k "$STRESS_DIR" | awk 'NR==2 {print $4}'),\"ts\":$(date +%s)}"

while stress_left; do
  emit "{\"stress\":\"choke\",\"ts\":$(date +%s),\"load\":\"$(sysctl -n vm.loadavg | awk '{print $2}')\",\"procs\":$(ps -ax | wc -l | tr -d ' '),\"holders\":$ADDED,\"avail_pct\":$(sysctl -n kern.memorystatus_level),\"swap\":\"$(sysctl -n vm.swapusage | awk '{print $6}')\",\"level\":$(sysctl -n kern.memorystatus_vm_pressure_level),\"num_files\":$(sysctl -n kern.num_files),\"thermal\":\"$(notifyutil -g com.apple.system.thermalpressurelevel | awk '{print $2}')\",\"free_kb\":$(df -k "$STRESS_DIR" | awk 'NR==2 {print $4}')}"
  i=0; while [ "$i" -lt 3 ]; do add_holder; sleep 3; i=$((i + 1)); done
done
exec 4>&-
