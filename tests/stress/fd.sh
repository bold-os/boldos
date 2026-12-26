#!/bin/sh
# tests/stress/fd.sh: file descriptor exhaustion. Opens files until the per-process limit (raised to the hard limit),
# in 8 processes, to press the system file table. helperd keeps its own budget (NumberOfFiles 4096).
# FOR A DEDICATED TEST MAC ONLY. Hard stop after STRESS_SECS (default 120); the trap kills what it started and
# deletes STRESS_DIR. Run probe.sh next to it (run-all.sh does both). Needs BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
# FD_SYSTEM=yes: fill the SYSTEM file table instead, for the lifeboat's `files` sensor (docs/history/lifeboat-design-and-experiments.md, "Kernel
# tables and other resources"; it kills the top holder at 95 % of kern.maxfiles). The sh holders below stalled at
# about 31,700 system-wide on the test Mac (2026-12-12: a slow eval loop), far under the 95 % line. Perl opens fast: 3
# holders of 40 % of kern.maxfiles each aim at about 98 % (each capped by kern.maxfilesperproc). Each exits after its
# life (alarm, STRESS_SECS + 30 s).
if [ "${FD_SYSTEM:-}" = yes ]; then
  MAXF=$(sysctl -n kern.maxfiles); PERP=$(sysctl -n kern.maxfilesperproc)
  EACH=$((MAXF * 40 / 100)); [ "$EACH" -le "$((PERP - 16))" ] || EACH=$((PERP - 16))
  i=0
  while [ "$i" -lt 3 ]; do
    ( ulimit -n "$PERP" 2>/dev/null; exec perl -e '$0 = "boldos-stress-marker fd"; alarm(shift); my $want = shift; my @h;
      for (1 .. $want) { open(my $fh, "<", "/dev/null") or last; push @h, $fh } sleep 100000' "$((STRESS_SECS + 30))" "$EACH" ) &
    stress_bg $!
    i=$((i + 1))
  done
  while stress_left; do
    emit "{\"stress\":\"fd-system\",\"ts\":$(date +%s),\"num_files\":$(sysctl -n kern.num_files),\"maxfiles\":$MAXF,\"each\":$EACH}"
    sleep 2
  done
  exit 0
fi
cat > "$STRESS_DIR/hold.sh" <<'EOS'
#!/bin/sh
: boldos-stress-marker
# Open the result file first: once the system file table is full (macOS "Too many open files in system", seen on
# the test Mac) no new file can be opened, and the count was lost.
exec 3> "$1"
ulimit -n "$(ulimit -Hn)" 2>/dev/null || ulimit -n 10240
n=10
while [ "$n" -lt 100000 ]; do
  eval "exec $n< /dev/null" 2>/dev/null || break
  n=$((n + 1))
done
echo "$n" >&3
sleep 100000
EOS
i=0
while [ "$i" -lt 8 ]; do sh "$STRESS_DIR/hold.sh" "$STRESS_DIR/fds.$i" & stress_bg $!; i=$((i + 1)); done
sleep 5
emit "{\"stress\":\"fd\",\"held\":\"$(cat "$STRESS_DIR"/fds.* 2>/dev/null | tr '\n' ' ')\",\"ts\":$(date +%s)}"
while stress_left; do
  emit "{\"stress\":\"fd\",\"ts\":$(date +%s),\"num_files\":$(sysctl -n kern.num_files),\"maxfiles\":$(sysctl -n kern.maxfiles)}"
  sleep 5
done
