#!/bin/sh
# tests/stress/snap.sh <dir> [slow-probe-name]: a BOUNDED snapshot of the box, to name the likely cause of a slow
# probe call (docs/history/resource-guard-full.md, "Slow-probe attribution"). Called by probe.sh when a call exceeds its bound
# or fails; it is read-only, and also runs by hand on any Mac. Every capture has a hard timeout (perl alarm), so a
# choked box cannot wedge it; the whole run is at most about 80 s (the sum of the timeouts).
# Writes into <dir>: vm_stat.1/.2, sysctl.txt, df.txt, iostat.txt, top.txt, top-cpu.txt, top-mem.txt, top-pagein.txt
# (each process tagged root / apple / user), procs.txt (probe children), helperd-sample.txt (or a NOTE), cause.json.
# SNAP_REPLAY=1 skips the captures and only computes cause.json from the files in <dir> (tests/stress/test-summarize.mts). POSIX sh.
out=${1:?usage: snap.sh <dir> [probe]}
probe=${2:-}
mkdir -p "$out" || exit 1

# tmo <secs> <command...>: run with a hard timeout (macOS has no timeout(1)).
tmo() { _s=$1; shift; perl -e 'alarm shift; exec @ARGV' "$_s" "$@"; }

ncpu=${SNAP_NCPU:-$(sysctl -n hw.ncpu)}
if [ -z "${SNAP_REPLAY:-}" ]; then   # SNAP_REPLAY=1: skip the captures and rank the files already in <dir> (the tests do this)
tmo 5 vm_stat >"$out/vm_stat.1" 2>&1
tmo 5 sysctl vm.loadavg kern.memorystatus_vm_pressure_level vm.swapusage kern.num_files kern.maxfiles kern.maxproc >"$out/sysctl.txt" 2>&1
tmo 5 df -k /System/Volumes/Data >"$out/df.txt" 2>&1 || tmo 5 df -k / >"$out/df.txt" 2>&1
tmo 5 ps -axo pid=,uid=,command= >"$out/ps.txt" 2>&1
tmo 5 ps -axo pid= | wc -l | tr -d ' ' >"$out/nproc.txt"
# Disk throughput: iostat's first row is since boot, the last row is the 1 s interval.
tmo 8 iostat -d -w 1 -c 2 >"$out/iostat.txt" 2>&1
# Two top samples 1 s apart (the first one is since-boot, the second one is the interval). Command is last: it holds spaces.
tmo 20 top -l 2 -s 1 -o cpu -stats pid,cpu,mem,pageins,user,command >"$out/top.txt" 2>&1
tmo 5 vm_stat >"$out/vm_stat.2" 2>&1

# One tagged table: pid cpu% memMB pageins-delta class user command (tab separated). Class: root (uid 0), apple
# (uid < 500, or a path under /System, /usr/libexec, /usr/sbin), user (everything else).
awk '
  FNR == NR { pid = $1; uid[pid] = $2; $1 = $2 = ""; sub(/^ +/, ""); path[pid] = $0; next }
  /^PID/ { blk++; next }
  blk >= 1 && $1 ~ /^[0-9]+$/ && NF >= 6 {
    p = $1; pi = $4; gsub(/[+-]/, "", pi)
    if (blk == 1) { pi1[p] = pi; next }
    c = $2; m = $3; gsub(/[+-]/, "", m)
    u = substr(m, length(m)); n = m + 0
    if (u == "K") n = n / 1024; else if (u == "G") n = n * 1024; else if (u == "B") n = n / 1048576
    cmd = $6; for (i = 7; i <= NF; i++) cmd = cmd " " $i
    cls = "user"; pa = path[p]
    if (!(p in uid)) cls = "user"
    else if (uid[p] == "0") cls = "root"
    else if (uid[p] < 500) cls = "apple"
    else if (pa ~ /^\/(System|usr\/libexec|usr\/sbin)\//) cls = "apple"
    d = pi - pi1[p]; if (d < 0) d = 0
    printf "%s\t%.1f\t%.0f\t%d\t%s\t%s\t%s\n", p, c, n, d, cls, $5, cmd
  }' "$out/ps.txt" "$out/top.txt" >"$out/all.tsv"
sort -t "$(printf '\t')" -k2,2 -nr "$out/all.tsv" | head -15 >"$out/top-cpu.txt"
sort -t "$(printf '\t')" -k3,3 -nr "$out/all.tsv" | head -15 >"$out/top-mem.txt"
sort -t "$(printf '\t')" -k4,4 -nr "$out/all.tsv" | head -10 >"$out/top-pagein.txt"
rm -f "$out/all.tsv" "$out/ps.txt"

# Probe children at this moment (the client itself is short-lived: it has usually exited by now, and a sample of it
# is not possible from here).
{
  echo "# the slow client is short-lived; a sample of it is not possible. Probe children at this moment:"
  ps -axo pid,ppid,stat,pri,nice,time,command | awk 'NR == 1 || /boldos (status|verify|svc|model)|probe\.sh|curl .*8480/' | grep -v 'snap.sh\|awk'
} >"$out/procs.txt" 2>&1

# helperd: sample needs root. Use sudo -n only when it works without a password; else say so.
hp=$(pgrep -f 'bold-helperd' | head -1)
if [ -z "$hp" ]; then
  echo "NOTE: no bold-helperd process found" >"$out/helperd-sample.txt"
elif sudo -n true 2>/dev/null; then
  tmo 15 sudo -n sample "$hp" 1 -mayDie -file "$out/helperd-sample.txt" >/dev/null 2>&1
  [ -s "$out/helperd-sample.txt" ] || echo "NOTE: sample of pid $hp gave nothing" >"$out/helperd-sample.txt"
else
  echo "NOTE: sudo -n is not available here, so helperd (pid $hp) was not sampled" >"$out/helperd-sample.txt"
fi

fi

# Likely cause, from simple rules (docs/parts/guard.md). Each rule scores 0..1; the highest wins if >= 0.5,
# a tie goes to the earlier rule in this order: fd, proc-table, disk-full, memory, disk-io, cpu. Else "unknown".
load1=$(awk '/vm.loadavg/ { print $3 }' "$out/sysctl.txt")
press=$(awk '/memorystatus_vm_pressure_level/ { print $NF }' "$out/sysctl.txt")
nfiles=$(awk '/kern.num_files/ { print $NF }' "$out/sysctl.txt")
maxfiles=$(awk '/kern.maxfiles/ { print $NF }' "$out/sysctl.txt")
maxproc=$(awk '/kern.maxproc/ { print $NF }' "$out/sysctl.txt")
swp1=$(awk '/^Swapins/ { gsub(/\./, "", $2); print $2 }' "$out/vm_stat.1")
swp2=$(awk '/^Swapins/ { gsub(/\./, "", $2); print $2 }' "$out/vm_stat.2")
freekb=$(awk 'NR == 2 { print $4 }' "$out/df.txt")
nproc=$(cat "$out/nproc.txt")
iomb=$(awk 'NF >= 3 && $1 ~ /^[0-9.]+$/ { l = $0 } END { n = split(l, a, " "); s = 0; for (i = 3; i <= n; i += 3) s += a[i]; print s + 0 }' "$out/iostat.txt")
cpuused=$(awk -F '\t' '{ s += $2 } END { print s + 0 }' "$out/top-cpu.txt")
bycls=$(awk -F '\t' '{ s[$5] += $2 } END { printf "{\"root\":%.1f,\"apple\":%.1f,\"user\":%.1f}", s["root"], s["apple"], s["user"] }' "$out/top-cpu.txt")
clean() { head -1 "$1" | awk -F '\t' '{ gsub(/["\\]/, "", $7); n = split($7, a, "/"); printf "{\"command\":\"%s\",\"class\":\"%s\",\"cpu\":%s,\"mem_mb\":%s,\"pageins\":%s}", substr(a[n], 1, 60), $5, $2 + 0, $3 + 0, $4 + 0 }'; }
topcpu=$(clean "$out/top-cpu.txt"); topmem=$(clean "$out/top-mem.txt"); toppg=$(clean "$out/top-pagein.txt")
[ -n "$topcpu" ] || topcpu=null; [ -n "$topmem" ] || topmem=null; [ -n "$toppg" ] || toppg=null

awk -v probe="$probe" -v ncpu="$ncpu" -v load1="${load1:-0}" -v press="${press:-0}" -v nfiles="${nfiles:-0}" \
  -v maxfiles="${maxfiles:-1}" -v maxproc="${maxproc:-1}" -v swp1="${swp1:-0}" -v swp2="${swp2:-0}" \
  -v freekb="${freekb:-999999999}" -v nproc="${nproc:-0}" -v iomb="${iomb:-0}" -v cpuused="${cpuused:-0}" \
  -v bycls="$bycls" -v topcpu="$topcpu" -v topmem="$topmem" -v toppg="$toppg" 'BEGIN {
  s["fd"] = (nfiles > 0.9 * maxfiles) ? 0.95 : 0
  s["proc-table"] = (nproc > 0.9 * maxproc) ? 0.95 : 0
  s["disk-full"] = (freekb < 1048576) ? 0.95 : 0
  m = 0
  if (press >= 2) m = 0.8
  if (swp2 > swp1) m = (m > 0) ? 0.95 : 0.6
  s["memory"] = m
  s["disk-io"] = (iomb >= 200) ? 0.8 : (iomb >= 100 ? 0.5 : 0)
  c = 0
  if (load1 > 4 * ncpu && cpuused > 0.8 * ncpu * 100) c = (load1 > 8 * ncpu) ? 0.9 : 0.8
  else if (load1 > 4 * ncpu) c = 0.4
  s["cpu"] = c
  n = split("fd proc-table disk-full memory disk-io cpu", order, " ")
  best = "unknown"; bs = 0
  for (i = 1; i <= n; i++) if (s[order[i]] > bs) { bs = s[order[i]]; best = order[i] }
  if (bs < 0.5) { best = "unknown"; bs = 0.3 }
  printf "{\"probe\":\"%s\",\"cause\":\"%s\",\"confidence\":%.2f,\"evidence\":{\"ncpu\":%d,\"load1\":%s,\"top15_cpu_pct\":%s,\"top15_cpu_by_class\":%s,", probe, best, bs, ncpu, load1, cpuused, bycls
  printf "\"pressure_level\":%s,\"swapins_before\":%s,\"swapins_after\":%s,\"disk_mb_s\":%s,\"free_kb\":%s,", press, swp1, swp2, iomb, freekb
  printf "\"num_files\":%s,\"maxfiles\":%s,\"nproc\":%s,\"maxproc\":%s,\"top_cpu\":%s,\"top_mem\":%s,\"top_pagein\":%s},", nfiles, maxfiles, nproc, maxproc, topcpu, topmem, toppg
  printf "\"scores\":{\"cpu\":%.2f,\"memory\":%.2f,\"disk-io\":%.2f,\"disk-full\":%.2f,\"fd\":%.2f,\"proc-table\":%.2f}}\n", s["cpu"], s["memory"], s["disk-io"], s["disk-full"], s["fd"], s["proc-table"]
}' >"$out/cause.json"
cat "$out/cause.json"
