#!/bin/sh
# tests/stress/memory-critical.sh: REAL critical memory pressure. memory.sh's `memory_pressure -l critical` reached only
# warn on the test Mac (16 GB, swap 1.1 GB): the compressor and swap absorbed it. Here root holders of incompressible memory
# (/dev/urandom, CHUNK_MB each) are added every RAMP_S seconds until kern.memorystatus_vm_pressure_level reaches 4
# (critical), up to MAX_PCT percent of RAM; while it stays critical no holder is added, and if it falls back (the guard
# shed a balloon, or jetsam killed something) the ramp resumes. Two balloon rows (background 2 GB, normal 2 GB) give the
# guard something to shed: background first, then normal, never control. The holders are NOT rows: they are the
# outside load the guard cannot stop, as in real life.
# Each tick emits the level, swap, the holders' total, and the page-ins of helperd and the supervisor (do the control
# plane's probe times rise from page-ins?). At the start it records each BoldOS daemon's jetsam band.
# FOR A DEDICATED TEST MAC ONLY. Needs BOLD_STRESS_DEDICATED=yes and passwordless sudo. Hard stop after STRESS_SECS
# (default 120); the trap kills the holders' process group and deletes STRESS_DIR.
. "$(dirname "$0")/lib.sh"
stress_preflight
command -v sudo >/dev/null && sudo -n true 2>/dev/null || die "needs passwordless sudo (the holders run as root)"
holders_cleanup() {
  if [ -s "$STRESS_DIR/mc.pgid" ]; then sudo -n kill -KILL -- "-$(cat "$STRESS_DIR/mc.pgid")" 2>/dev/null; fi
  sudo -n pkill -KILL -f boldos-stress-mc-holder 2>/dev/null
  sudo -n rm -f "$STRESS_DIR/mc.pgid"
}
trap 'holders_cleanup; stress_cleanup' EXIT

chunk=${CHUNK_MB:-1024}; ramp=${RAMP_S:-3}; maxpct=${MAX_PCT:-160}
case $chunk$ramp$maxpct in *[!0-9]*|'') die "CHUNK_MB, RAMP_S and MAX_PCT must be numbers";; esac
ram_mb=$(( $(sysctl -n hw.memsize) / 1048576 ))
max_holders=$(( ram_mb * maxpct / 100 / chunk ))

# the kernel build (the jetsam reading in docs/parts/guard.md is from xnu main, which may not match this macOS)
emit "{\"stress\":\"memory-critical\",\"phase\":\"kernel\",\"version\":\"$(uname -v | tr -d '"\\')\",\"ts\":$(date +%s)}"
start_iso=$(date "+%Y-%m-%d %H:%M:%S")
touch "$STRESS_DIR/.start"
# each daemon's jetsam band (launchctl procinfo needs root)
for d in bold-helperd bold-sup bold-web; do
  p=$(pgrep -x "$d" | head -1)
  [ -n "$p" ] || continue
  band=$(sudo -n launchctl procinfo "$p" 2>/dev/null | awk -F'= ' '/jetsam priority/ { printf "%s%s", sep, $2; sep = "," }')
  lim=$(sudo -n launchctl procinfo "$p" 2>/dev/null | awk -F'= ' '/jetsam memory limit/ { print $2; exit }')
  emit "{\"stress\":\"memory-critical\",\"phase\":\"band\",\"daemon\":\"$d\",\"pid\":$p,\"jetsam_priority\":\"$band\",\"jetsam_limit\":\"$lim\",\"ts\":$(date +%s)}"
done

stress_rows_install "{ \"rows\": [ $(stress_row stress-balloon-bg background balloon '"2048"'), $(stress_row stress-balloon normal balloon '"2048"') ] }"
sleep 10

# the holders' parent: a root shell in its own process group; it adds a holder each time it reads a line on the fifo.
mkfifo "$STRESS_DIR/mc.fifo" || die "no fifo"
cat > "$STRESS_DIR/mc.body" <<'BODY'
: boldos-stress-mc-holder
echo $$ > "$1/mc.pgid"
mb=$2; life=$3   # each holder exits by itself after life seconds, even if this script is lost
( sleep "$life"; kill -KILL 0 ) &
first=1
while read -r _; do
  # PC_MARK=yes: the first holder is started under `taskpolicy -P <PC_MODE>` (pcontrol; kill by default, or suspend
  # or throttle), so the run shows whether the kernel picks a marked process at low swap (kern_proc.c
  # no_paging_space_action: the largest marked process, after the >50 %-of-compressed rule). taskpolicy execs perl in place.
  pre=""; [ "$first" = 1 ] && [ "$PC_MARK" = yes ] && pre="/usr/sbin/taskpolicy -P $PC_MODE"
  $pre perl -e 'open(my $r, "<", "/dev/urandom") or die; my $x = ""; my $n = shift; while (length($x) < $n) { read($r, $x, 1 << 24, length($x)) or die } sleep shift' "$((mb * 1048576))" "$life" boldos-stress-mc-holder &
  [ "$first" = 1 ] && echo $! > "$1/pc.pid"; first=0
done
wait
BODY
sudo -n env PC_MARK="${PC_MARK:-no}" PC_MODE="${PC_MODE:-kill}" perl -e 'setpgrp(0, 0); exec "/bin/sh", @ARGV' "$STRESS_DIR/mc.body" "$STRESS_DIR" "$chunk" "$((STRESS_SECS + 120))" < "$STRESS_DIR/mc.fifo" &
exec 4> "$STRESS_DIR/mc.fifo"
sleep 1
[ -s "$STRESS_DIR/mc.pgid" ] || die "the holder group did not start"
emit "{\"stress\":\"memory-critical\",\"phase\":\"ramp\",\"chunk_mb\":$chunk,\"max_holders\":$max_holders,\"ram_mb\":$ram_mb,\"ts\":$(date +%s)}"

added=0; first_critical=""
# the marked holder: "true" (running), "\"stopped\"" (the kernel suspended it), false (gone), null (none)
pc_alive() { p=$(cat "$STRESS_DIR/pc.pid" 2>/dev/null); [ -n "$p" ] || { echo null; return; }
  st=$(ps -o state= -p "$p" 2>/dev/null); case $st in "") echo false;; T*) echo "\"stopped\"";; *) echo true;; esac; }
pageins() { p=$(pgrep -x "$1" | head -1); [ -n "$p" ] && sudo -n ps -o pagein= -p "$p" 2>/dev/null | tr -d ' ' || echo null; }
while stress_left; do
  lvl=$(sysctl -n kern.memorystatus_vm_pressure_level)
  if [ "$lvl" -ge 4 ]; then
    [ -n "$first_critical" ] || { first_critical=$(date +%s); emit "{\"stress\":\"memory-critical\",\"phase\":\"critical\",\"holders\":$added,\"ts\":$first_critical}"; }
  elif [ "$added" -lt "$max_holders" ]; then
    echo add >&4; added=$((added + 1))
  fi
  live=$(sudo -n pgrep -f boldos-stress-mc-holder | wc -l | tr -d ' ')
  emit "{\"stress\":\"memory-critical\",\"ts\":$(date +%s),\"level\":$lvl,\"added\":$added,\"live_holders\":$live,\"swap\":\"$(sysctl -n vm.swapusage | awk '{print $6}')\",\"pageins_helperd\":$(pageins bold-helperd),\"pageins_sup\":$(pageins bold-sup),\"avail_pct\":$(sysctl -n kern.memorystatus_level),\"swapins\":$(sysctl -n vm.compressor.swapper.swapins_total),\"thrash\":$(sysctl -n vm.compressor.swapper.wakeups.thrashing_detected),\"swapfiles\":$(sysctl -n vm.compressor.swapper.swapfile_cnt),\"free_mb\":$(df -m / | awk 'NR==2 { print $4 }'),\"marked_alive\":$(pc_alive)}"
  sleep "$ramp"
done
exec 4>&-
# What the kernel did (read-only): JetsamEvent reports written during the run, and kernel log lines about low swap /
# no paging space (the no_paging_space_action path: kill the one process holding over half the compressed pages, a
# process marked with pcontrol, or only the Force Quit dialog). Both are summarised, not copied (paths only).
reports=$(find /Library/Logs/DiagnosticReports -name 'JetsamEvent-*' -newer "$STRESS_DIR/.start" 2>/dev/null | tr '\n' ' ')
emit "{\"stress\":\"memory-critical\",\"phase\":\"kernel-after\",\"jetsam_reports\":\"$reports\",\"ts\":$(date +%s)}"
# The decisive lines are few ("doing pcontrol on <name> [pid]", "killing/suspending <name> due to swap exhaustion",
# "unable to find any eligible processes"); idle-exit kills and swapfile failures repeat every second, so they are
# counted, not kept (on m6 a 40-line tail of everything missed the pcontrol kill).
sudo -n log show --style compact --start "$start_iso" --predicate 'sender == "kernel" AND (eventMessage CONTAINS[c] "pcontrol" OR eventMessage CONTAINS[c] "swap exhaustion" OR eventMessage CONTAINS[c] "eligible" OR eventMessage CONTAINS[c] "paging space" OR eventMessage CONTAINS[c] "low swap" OR eventMessage CONTAINS[c] "killing")' 2>/dev/null | cat > "$STRESS_DIR/kernel-all.log"
{ grep -v "low swap: failed\|killing_idle_process\|killing (idle)" "$STRESS_DIR/kernel-all.log" | grep -v "^Timestamp" | head -n 60
  printf "idle-exit kills: %s\nlow-swap swapfile failures: %s\n" "$(grep -c "killing (idle)" "$STRESS_DIR/kernel-all.log")" "$(grep -c "low swap: failed" "$STRESS_DIR/kernel-all.log")"
} > "$STRESS_DIR/kernel-memory.log"
emit "{\"stress\":\"memory-critical\",\"phase\":\"kernel-log\",\"lines\":$(wc -l < "$STRESS_DIR/kernel-memory.log" | tr -d ' '),\"ts\":$(date +%s)}"
cp "$STRESS_DIR/kernel-memory.log" "${STRESS_OUT%.jsonl}.kernel.log" 2>/dev/null
