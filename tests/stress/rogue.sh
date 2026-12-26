#!/bin/sh
# tests/stress/rogue.sh: load from processes BoldOS does NOT own or supervise. Everything runs as root, outside the
# supervisor, so no BoldOS policy (spawn nice, shed, write budget) applies to it: it shows what is left of BoldOS's
# responsiveness when a foreign installer, a runaway root job or another admin chokes the Mac.
# All at once, for STRESS_SECS:
#   cpu:    ROGUE_CPU_MULT (default 16) busy loops per core, as root at nice -20
#   memory: ROGUE_MEM_PCT (default 70) percent of RAM held in two root processes
#   disk:   a root writer rewriting ROGUE_WRITE_GB (default 8) GB of files with fsync, in a loop
# FOR A DEDICATED TEST MAC ONLY, with passwordless sudo. Hard stop after STRESS_SECS (default 120); the trap kills
# the rogue process group and every process carrying the marker (as root), and deletes STRESS_DIR. Run probe.sh next to it. Needs
# BOLD_STRESS_DEDICATED=yes.
. "$(dirname "$0")/lib.sh"
stress_preflight
sudo -n true 2>/dev/null || die "needs passwordless sudo on the test Mac (the rogue load runs as root)"
# The whole rogue load runs in its own process group (perl setpgrp, then exec), so the trap kills every member,
# children included (dd, head, tr, grep carry no marker), with one signal to the group.
rogue_cleanup() {
  pg=$(cat "$STRESS_DIR/rogue.pgid" 2>/dev/null)
  case $pg in ''|*[!0-9]*) ;; *) [ "$pg" -gt 1 ] && sudo -n kill -KILL -- "-$pg" 2>/dev/null;; esac
  sudo -n pkill -KILL -f boldos-stress-marker 2>/dev/null
  sudo -n rm -rf "$STRESS_DIR/rogue" "$STRESS_DIR/rogue.pgid"   # root's files in a sticky dir
}
trap 'rogue_cleanup; stress_cleanup' EXIT
mkdir -p "$STRESS_DIR/rogue" && sudo -n chown root "$STRESS_DIR/rogue"

ncpu=$(sysctl -n hw.ncpu)
n=$(( ncpu * ${ROGUE_CPU_MULT:-16} ))
mb=$(( $(sysctl -n hw.memsize) / 1048576 * ${ROGUE_MEM_PCT:-70} / 100 / 2 ))
gb=${ROGUE_WRITE_GB:-8}
emit "{\"stress\":\"rogue\",\"phase\":\"start\",\"spinners\":$n,\"mem_mb\":$((mb * 2)),\"write_gb\":$gb,\"ts\":$(date +%s)}"

cat > "$STRESS_DIR/rogue.body" <<'BODY'
: boldos-stress-marker
echo $$ > "$1/rogue.pgid"
n=$2; mb=$3; gb=$4
# self-timeout: the whole rogue group dies after $5 seconds even if the controlling script is lost
( sleep "$5"; kill -KILL 0 ) &
i=0
while [ "$i" -lt "$n" ]; do nice -n -20 sh -c ': boldos-stress-marker; while :; do :; done' & i=$((i + 1)); done
for k in 1 2; do perl -e 'open(my $r, "<", "/dev/urandom") or die; my $x = ""; my $n = shift; while (length($x) < $n) { read($r, $x, 1 << 24, length($x)) or die } sleep shift' $((mb * 1048576)) "$5" & done
(cd "$1/rogue" || exit 1; while :; do j=0; while [ $j -lt "$gb" ]; do dd if=/dev/zero of=w$j bs=1m count=1024 2>/dev/null; sync; j=$((j + 1)); done; done) &
wait
BODY
sudo -n perl -e 'setpgrp(0, 0); exec "/bin/sh", @ARGV' "$STRESS_DIR/rogue.body" "$STRESS_DIR" "$n" "$mb" "$gb" "$((STRESS_SECS + 120))" &
sleep 2
[ -s "$STRESS_DIR/rogue.pgid" ] || die "the rogue group did not start"

while stress_left; do
  emit "{\"stress\":\"rogue\",\"ts\":$(date +%s),\"load\":\"$(sysctl -n vm.loadavg | awk '{print $2}')\",\"pressure\":$(sysctl -n kern.memorystatus_vm_pressure_level),\"procs\":$(ps -ax | wc -l | tr -d ' ')}"
  sleep 5
done
