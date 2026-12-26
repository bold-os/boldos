#!/bin/sh
# tests/stress/probe-overhead.sh: what does probe.sh itself cost? FOR A DEDICATED TEST MAC ONLY; run it on an IDLE box
# (no stress script, no other load), as the user that runs the probe.
#   BOLD_STRESS_DEDICATED=yes OVERHEAD_SECS=30 sh tests/stress/probe-overhead.sh
# It measures (1) the CPU seconds that probe.sh and all its children used over OVERHEAD_SECS (default 30; /usr/bin/time
# on the whole probe: the user and sys time of the shell and of every child it waited for), and (2) the latency of a
# sparse `boldos status --json` (OVERHEAD_CALLS calls, default 8, 2 s apart) alone and while the full probe runs.
# Output: ONE JSON line. Snapshots are off for the measured probe (STRESS_SNAP_MAX=0), so they do not add cost.
. "$(dirname "$0")/lib.sh"
[ "${BOLD_STRESS_DEDICATED:-}" = yes ] || die "for a dedicated test Mac only: set BOLD_STRESS_DEDICATED=yes to confirm"
[ "$(uname -s)" = Darwin ] || die "macOS only"
secs=${OVERHEAD_SECS:-30}; calls=${OVERHEAD_CALLS:-8}
case $secs$calls in *[!0-9]*|'') die "OVERHEAD_SECS and OVERHEAD_CALLS must be numbers";; esac
[ "$secs" -le 600 ] || die "OVERHEAD_SECS is at most 600"
tmp=$(mktemp -d /tmp/boldos-overhead.XXXXXX) || die "no temp dir"
trap 'rm -rf "$tmp"; rm -f "$tmp.jsonl"; rm -rf "$tmp.snaps"; pkill -f boldos-overhead-marker 2>/dev/null' EXIT
trap 'exit 130' INT TERM HUP

# sparse <outfile>: calls status that many times, 2 s apart; one ms reading per line.
sparse() {
  i=0
  while [ "$i" -lt "$calls" ]; do
    r=$(timed "$BOLDOS" status --json)
    echo "${r% *}" >>"$1"
    i=$((i + 1)); sleep 2
  done
}
# stats <file>: n, p50, max of the readings (nearest rank), as JSON.
stats() {
  sort -n "$1" | awk '{ a[NR] = $1 } END { if (!NR) { print "{\"n\":0}"; exit } i = int((NR + 1) / 2); printf "{\"n\":%d,\"p50\":%.1f,\"max\":%.1f}", NR, a[i], a[NR] }'
}

load1=$(sysctl -n vm.loadavg | awk '{ print $2 }')
sparse "$tmp/alone"
# The full probe, timed as a whole. /usr/bin/time -p prints "user", "sys" to its stderr; 2>"$tmp/time" keeps them apart.
BOLD_STRESS_DEDICATED=yes STRESS_DIR=/var/tmp/boldos-stress-overhead STRESS_OUT="$tmp.jsonl" STRESS_SECS="$secs" STRESS_SNAP_MAX=0 \
  /usr/bin/time -p sh "$(dirname "$0")/probe.sh" >/dev/null 2>"$tmp/time" &
pp=$!
sleep 3   # let the four loops start
sparse "$tmp/with"
wait "$pp"
user=$(awk '$1 == "user" { print $2 }' "$tmp/time"); sys=$(awk '$1 == "sys" { print $2 }' "$tmp/time")
[ -n "$user" ] && [ -n "$sys" ] || die "no CPU time from /usr/bin/time: $(cat "$tmp/time")"
printf '{"probe_overhead":{"secs":%s,"load1_at_start":%s,"cpu_user_s":%s,"cpu_sys_s":%s,"cpu_total_s":%s,"cpu_pct_of_one_core":%s,"status_alone_ms":%s,"status_with_probe_ms":%s,"probe_lines":%s}}\n' \
  "$secs" "${load1:-0}" "$user" "$sys" "$(awk -v a="$user" -v b="$sys" 'BEGIN { printf "%.2f", a + b }')" \
  "$(awk -v a="$user" -v b="$sys" -v s="$secs" 'BEGIN { printf "%.1f", (a + b) / s * 100 }')" \
  "$(stats "$tmp/alone")" "$(stats "$tmp/with")" "$(wc -l <"$tmp.jsonl" | tr -d ' ')"
