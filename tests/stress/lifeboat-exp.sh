#!/bin/sh
# shellcheck disable=SC2024  # outputs go to the caller's own result files on purpose; sudo is only for reading root files
# tests/stress/lifeboat-exp.sh <L1|L2|L3|L4|L5|L7|L8|L9|L10|L11> [secs]: the lifeboat experiments (docs/parts/lifeboat.md, protocol).
# FOR A DEDICATED TEST MAC ONLY (BOLD_STRESS_DEDICATED=yes, passwordless sudo, LBLOAD=<lbload binary>). Each run installs
# a TEST rules file (the scope adds the caller's uid), runs the load with a 0.5 s sampler and the probe, then restores
# the shipped rules and checks the restore. Every load process exits by itself after its life even if this script is
# lost. Results: $OUT_DIR (verdict.txt holds the machine-checked preconditions and outcomes).
set -u
. "$(dirname "$0")/lib.sh"
stress_preflight
sudo -n true 2>/dev/null || die "needs passwordless sudo"
EXP=${1:-}; SECS=${2:-600}; LIFE=$((SECS + 120))   # loads outlive the run (finish kills them) so midcheck sees them
LB=/Library/BoldOS/current/bin/bold-lifeboat   # the real binary (bin/ holds the bold-launch copy for launchd)
LBD="/Library/Application Support/BoldOS/lifeboat"
RULES="$LBD/rules.json"
OUT_DIR=${OUT_DIR:-$HOME/resL/$EXP-$(date +%H%M%S)}; mkdir -p "$OUT_DIR"
ME=$(id -u)
LOADDIR=/var/tmp/boldos-lb
[ -x "${LBLOAD:-}" ] || die "set LBLOAD to the lbload binary"
mkdir -p "$LOADDIR"; chmod 755 "$LOADDIR"

restore_rules() {
  [ -s "$OUT_DIR/rules.shipped" ] || return 0
  sudo -n install -o root -g wheel -m 0644 "$OUT_DIR/rules.shipped" "$RULES.new" && sudo -n mv -f "$RULES.new" "$RULES"
  sudo -n "$LB" check-rules "$RULES" > "$OUT_DIR/rules.restored.check" 2>&1
}
kill_load() {
  sudo -n pkill -KILL -f "$LOADDIR/" 2>/dev/null
  [ -s "$OUT_DIR/protected.pid" ] && kill -KILL "$(cat "$OUT_DIR/protected.pid")" 2>/dev/null
  sudo -n rm -f /var/tmp/boldos-lb-fill-* 2>/dev/null
  for p in helperd sup; do [ -s "$OUT_DIR/stopped.$p" ] && sudo -n kill -CONT "$(cat "$OUT_DIR/stopped.$p")" 2>/dev/null; done
}
finish() { kill_load; restore_rules; stress_cleanup; sudo -n rm -f "$MARK"; }
trap finish EXIT

sudo -n cat "$RULES" > "$OUT_DIR/rules.shipped" || die "no shipped rules"
# Crash safety: a panic or power cut skips finish(). The boot cleaner (tests/stress/boot-clean.sh, run by the
# LaunchDaemon test.boldos-stress.bootclean) restores MARK as the rules and drops pads and stress- rows at the next boot.
MARK=/var/tmp/boldos-stress-active.json
HERE=$(cd "$(dirname "$0")" && pwd)
sudo -n install -d -o root -g wheel -m 0755 /usr/local/libexec || die "libexec"
sudo -n install -o root -g wheel -m 0755 "$HERE/boot-clean.sh" /usr/local/libexec/boldos-stress-boot-clean.sh || die "boot cleaner"
sudo -n install -o root -g wheel -m 0644 "$HERE/test.boldos-stress.bootclean.plist" /Library/LaunchDaemons/test.boldos-stress.bootclean.plist || die "boot cleaner plist"
sudo -n install -o root -g wheel -m 0644 "$OUT_DIR/rules.shipped" "$MARK" || die "marker"
# set_rules mode extra_uid(or "") [bool key=value ...] [-- threshold name value ...]
set_rules() {
  mode=$1; extra=$2; shift 2
  cp "$OUT_DIR/rules.shipped" "$OUT_DIR/rules.test"
  plutil -replace mode -string "$mode" "$OUT_DIR/rules.test" || die "plutil mode"
  if [ -n "$extra" ]; then plutil -insert uids -integer "$extra" -append "$OUT_DIR/rules.test" || die "plutil uids"; fi
  while [ $# -gt 0 ] && [ "$1" != -- ]; do   # key=bool, or s:key=string
    case $1 in s:*) kv=${1#s:}; plutil -replace "${kv%%=*}" -string "${kv#*=}" "$OUT_DIR/rules.test" || die "plutil $1" ;;
    *) plutil -replace "${1%%=*}" -bool "${1#*=}" "$OUT_DIR/rules.test" || die "plutil $1" ;; esac; shift; done
  [ "${1:-}" = -- ] && shift
  if [ $# -ge 2 ]; then plutil -extract thresholds raw "$OUT_DIR/rules.test" > /dev/null 2>&1 || plutil -insert thresholds -dictionary "$OUT_DIR/rules.test"; fi
  while [ $# -ge 2 ]; do plutil -replace "thresholds.$1" -integer "$2" "$OUT_DIR/rules.test" || die "plutil $1"; shift 2; done
  sudo -n install -o root -g wheel -m 0644 "$OUT_DIR/rules.test" "$RULES.new" && sudo -n mv -f "$RULES.new" "$RULES"
  sudo -n "$LB" check-rules "$RULES" > "$OUT_DIR/rules.test.check" 2>&1 || die "test rules refused: $(cat "$OUT_DIR/rules.test.check")"
  # the daemon must report the new mode itself (its effective mode), within two polls
  i=0; while [ $i -lt 30 ]; do
    [ "$(sudo -n plutil -extract mode raw -o - "$LBD/status.json" 2>/dev/null)" = "$mode" ] && return 0
    sleep 1; i=$((i + 1)); done
  die "the daemon did not report mode $mode"
}

load() { # name user(or "") args...: a copy of lbload under its own name, outside the protected trees
  n=$1; u=$2; shift 2
  cp "$LBLOAD" "$LOADDIR/$n" && chmod 755 "$LOADDIR/$n"
  if [ -n "$u" ]; then sudo -n -u "$u" "$LOADDIR/$n" "$@" > /dev/null 2>&1 & else "$LOADDIR/$n" "$@" > /dev/null 2>&1 & fi
  echo $! > "$OUT_DIR/$n.pid"
  if [ -n "$u" ]; then sleep 1; pgrep -f "$LOADDIR/$n" | head -1 > "$OUT_DIR/$n.pid"; fi   # sudo's child is the real one
}
alive() { kill -0 "$(cat "$OUT_DIR/$1.pid" 2>/dev/null)" 2>/dev/null && echo yes || echo no; }
pid_of() { cat "$OUT_DIR/$1.pid" 2>/dev/null; }
# midcheck: sleep until 30 s before the loads end, then record which load processes are still alive (every load
# exits by itself at its life, so the alive check in collect says nothing)
midcheck() { sleep $((SECS - 30)); for f in "$OUT_DIR"/*.pid; do n=$(basename "$f" .pid); echo "mid.$n=$(alive "$n")"; done >> "$OUT_DIR/verdict.txt"; sleep 30; }
# root holders (out of scope) push avail down; MAX_PCT bounds them. They are the Run C holders.
# helpers must live through their run: a helper that dies at start (a refused STRESS_DIR did, silently, until 2026-12-12)
# makes the experiment measure something else, so it stops the run
started() { sleep 3; kill -0 "$1" 2>/dev/null || die "$2 died at start: $(tail -2 "$3" 2>/dev/null)"; }
pressure() { STRESS_SECS=$SECS STRESS_DIR=/var/tmp/boldos-stress/lb-mc STRESS_OUT="$OUT_DIR/mc.jsonl" MAX_PCT=${MAX_PCT:-60} PC_MARK=no sh "$(dirname "$0")/memory-critical.sh" > "$OUT_DIR/mc.log" 2>&1 & stress_bg $!; started $! pressure "$OUT_DIR/mc.log"; }

# 0.5 s sampler: memory, disk, the lifeboat's own poll counter and mode, and page-ins of the control plane and of the
# positive control (an lbload "touch" process; once pressure pushed it out, its page-ins must rise or the metric is blind)
sampler() {
  ( end=$(( $(date +%s) + SECS + 60 )); while [ "$(date +%s)" -lt "$end" ]; do
      lp=$(pgrep -x bold-lifeboat | head -1); hp=$(pgrep -x bold-helperd | head -1); sp=$(pgrep -x bold-sup | head -1)
      cp_=$(cat "$OUT_DIR/pagectl.pid" 2>/dev/null)
      st=$(sudo -n cat "$LBD/status.json" 2>/dev/null)
      printf '{"ts":%s,"avail":%s,"level":%s,"swap":"%s","free_mb":%s,"lb_pid":"%s","lb_polls":"%s","lb_last_poll":"%s","lb_mode":"%s","lb_level":"%s","pagein":{"lb":"%s","helperd":"%s","sup":"%s","ctl":"%s"},"state":{"helperd":"%s","sup":"%s"},"free_pages":"%s","pages_wanted":"%s","ballast":"%s"}\n' \
        "$(now_ms)" "$(sysctl -n kern.memorystatus_level)" "$(sysctl -n kern.memorystatus_vm_pressure_level)" \
        "$(sysctl -n vm.swapusage | awk '{print $6}')" "$(df -m / | awk 'NR==2{print $4}')" "$lp" \
        "$(printf '%s' "$st" | plutil -extract polls raw -o - - 2>/dev/null)" "$(printf '%s' "$st" | plutil -extract last_poll_ms raw -o - - 2>/dev/null)" \
        "$(printf '%s' "$st" | plutil -extract mode raw -o - - 2>/dev/null)" "$(printf '%s' "$st" | plutil -extract level raw -o - - 2>/dev/null)" \
        "$(ps -o pagein= -p "${lp:-0}" 2>/dev/null | tr -d ' ')" "$(ps -o pagein= -p "${hp:-0}" 2>/dev/null | tr -d ' ')" \
        "$(ps -o pagein= -p "${sp:-0}" 2>/dev/null | tr -d ' ')" "$(ps -o pagein= -p "${cp_:-0}" 2>/dev/null | tr -d ' ')" \
        "$(ps -o state= -p "${hp:-0}" 2>/dev/null | tr -d ' ')" "$(ps -o state= -p "${sp:-0}" 2>/dev/null | tr -d ' ')" \
        "$(sysctl -n vm.page_free_count)" "$(sysctl -n vm.page_free_wanted 2>/dev/null)" \
        "$(pgrep -f '(safety|pc)-ballast [0-9]' | head -1)"
      sleep 0.5; done ) > "$OUT_DIR/sampler.jsonl" 2>/dev/null &
  stress_bg $!
}
probe() { STRESS_SECS=$SECS STRESS_DIR=/var/tmp/boldos-stress/lb-probe STRESS_OUT="$OUT_DIR/probe.jsonl" sh "$(dirname "$0")/probe.sh" > "$OUT_DIR/probe.log" 2>&1 & stress_bg $!; started $! probe "$OUT_DIR/probe.log"; }
collect() {
  sudo -n cat "$LBD/lifeboat.jsonl" | awk -v s="$T0" -F'"ts":' '{ split($2,x,","); if (x[1] >= s) print }' > "$OUT_DIR/lifeboat.jsonl"
  sudo -n cat "$LBD/status.json" > "$OUT_DIR/status.json" 2>/dev/null
  ps -axo pid,ppid,pgid,user,state,rss,command | grep "$LOADDIR/" | grep -v grep > "$OUT_DIR/ps-after.txt"
  sudo -n log show --style compact --start "$START_ISO" --predicate 'sender == "kernel" AND (eventMessage CONTAINS[c] "pcontrol" OR eventMessage CONTAINS[c] "swap exhaustion" OR eventMessage CONTAINS[c] "eligible" OR eventMessage CONTAINS[c] "swap_low")' 2>/dev/null | cat > "$OUT_DIR/kernel.log"
  find /Library/Logs/DiagnosticReports -name 'JetsamEvent-*' -newer "$OUT_DIR/.start" 2>/dev/null > "$OUT_DIR/jetsam.txt"
  # preconditions from the sampler: min avail, max kernel level, min free
  awk -F'"avail":|,"level":|,"swap"|"free_mb":|,"lb_pid"' 'NR==1{a=$2;l=$3;f=$5} {if($2<a)a=$2; if($3>l)l=$3; if($5<f)f=$5} END{printf "min_avail=%s max_level=%s min_free_mb=%s\n",a,l,f}' "$OUT_DIR/sampler.jsonl" >> "$OUT_DIR/verdict.txt"
  # the lifeboat's events, and which load processes it signalled
  for e in would-kill stop term kill gone skip refuse critical act runaway; do printf '%s=%s ' "$e" "$(grep -c "\"ev\":\"$e\"" "$OUT_DIR/lifeboat.jsonl")"; done >> "$OUT_DIR/verdict.txt"; echo >> "$OUT_DIR/verdict.txt"
  signalled() { grep -E "\"ev\":\"(stop|term|kill)\"" "$OUT_DIR/lifeboat.jsonl" | grep -q "\"pid\":$1," && echo yes || echo no; }
  for f in "$OUT_DIR"/*.pid; do n=$(basename "$f" .pid); echo "signalled.$n=$(signalled "$(cat "$f")") alive.$n=$(alive "$n")"; done >> "$OUT_DIR/verdict.txt"
}

T0=$(perl -MTime::HiRes=time -e 'printf "%d", time*1000'); START_ISO=$(date "+%Y-%m-%d %H:%M:%S"); touch "$OUT_DIR/.start"
case $EXP in
  L1)      # shipped state, the verify line, and a launchd restart after a kill; no load
    { echo "rules: $(sudo -n "$LB" check-rules "$RULES")"
      echo "status_mode=$(sudo -n plutil -extract mode raw -o - "$LBD/status.json")"
      echo "job: $(sudo -n launchctl print system/co.boldos.lifeboat 2>/dev/null | grep -m2 'state =\|pid =' | tr -s ' \t' ' ')"
      echo "verify: $(PATH=/usr/local/bin:$PATH boldos verify --json | grep -o '{[^{}]*lifeboat[^{}]*}' | head -1)"
      p=$(pgrep -x bold-lifeboat); sudo -n kill -KILL "$p"; sleep 3
      echo "verify_after_kill: $(PATH=/usr/local/bin:$PATH boldos verify --json | grep -o '{[^{}]*lifeboat[^{}]*}' | head -1)"
      sleep 15; echo "restarted_pid=$(pgrep -x bold-lifeboat) old=$p"
      echo "verify_after_restart: $(PATH=/usr/local/bin:$PATH boldos verify --json | grep -o '{[^{}]*lifeboat[^{}]*}' | head -1)"
    } > "$OUT_DIR/verdict.txt" 2>&1
    cat "$OUT_DIR/verdict.txt"; exit 0 ;;
  L2|L3)   # dry run (L2) vs armed (L3). Runaway tree at 2x the growth threshold (512 MB per 10 s = 3 GB/min) with an
           # orphaned setsid grandchild; a jump-then-flat (6 GB at once) and an idle 2 GB holder must survive. Root
           # holders push avail under the gate.
    [ "$EXP" = L2 ] && set_rules dry-run "$ME" || set_rules armed "$ME"
    sampler; probe; load pagectl "" touch 1024 120 "$LIFE"
    pressure; sleep 60
    load jump "" grow 6144 0 30 6144 "$LIFE"
    load idle "" grow 2048 0 30 2048 "$LIFE"
    load tree "" tree 512 10 "$LIFE"
    sleep 3; ps -axo pid,ppid,pgid,command | grep "$LOADDIR/tree" | grep -v grep > "$OUT_DIR/tree-members.txt"
    awk -v l="$(pid_of tree)" '$2 == l {print $1}' "$OUT_DIR/tree-members.txt" | head -1 > "$OUT_DIR/tree_child.pid"
    awk '$2 == 1 {print $1}' "$OUT_DIR/tree-members.txt" | head -1 > "$OUT_DIR/tree_orphan.pid"
    midcheck ;;
  L4)      # one 8 GB jump, then flat; a runaway sibling in the same run must be killed. Precondition: avail stays > 8 %
           # and the kernel level < 4 the whole run (verdict.txt), else the run is inconclusive.
    set_rules armed "$ME"; sampler; probe
    MAX_PCT=${MAX_PCT:-40} pressure; sleep 60
    load jump "" grow 8192 0 30 8192 "$LIFE"; sleep 60
    load runaway "" grow 1024 512 10 9000 "$LIFE"
    midcheck ;;
  L5)      # scope and protect: an out-of-scope (nobody) grower and a protected (/usr/bin/perl, scoped uid) grower both
           # grow FASTER than the scoped victim; only the victim may be signalled.
    set_rules armed "$ME"; sampler; probe
    load nobody nobody grow 1024 1024 10 7000 "$LIFE"
    perl -e 'my $end=time+shift; my $x=""; open(my $r,"<","/dev/urandom") or die; my $want=1024*1048576;
      while (time<$end) { read($r,$x,1<<24,length $x) while length($x) < $want; sleep 10; $want += 1024*1048576 if $want < 7000*1048576 }' "$SECS" > /dev/null 2>&1 &
    echo $! > "$OUT_DIR/protected.pid"
    load victim "" grow 1024 512 10 7000 "$LIFE"
    MAX_PCT=${MAX_PCT:-40} pressure
    midcheck ;;
  L7)      # disk rule (off by default; enabled here): a scoped writer at 200 MB/s starts with ~3 GB free above the floor
    set_rules armed "$ME" disk_rule=true; sampler; probe
    free=$(df -m / | awk 'NR==2{print $4}'); fill=$((free - 4096))
    [ "$fill" -gt 0 ] && dd if=/dev/zero of=/var/tmp/boldos-lb-fill-pad bs=1m count="$fill" 2>/dev/null
    echo "ballast_present_before=$(sudo -n test -s /var/boldos/sup/sup/ballast/supervisor.ballast && echo yes || echo no)" >> "$OUT_DIR/verdict.txt"
    load writer "" write /var/tmp/boldos-lb-fill-w 200 "$LIFE"
    i=0; while [ $i -lt "$SECS" ] && kill -0 "$(pid_of writer)" 2>/dev/null; do sleep 1; i=$((i + 1)); done
    echo "writer_secs=$i free_mb_at_end=$(df -m / | awk 'NR==2{print $4}')" >> "$OUT_DIR/verdict.txt"
    rm -f /var/tmp/boldos-lb-fill-w /var/tmp/boldos-lb-fill-pad ;;
  L8)      # independence: helperd AND the supervisor are SIGSTOPped (so no watchdog can wake them); the lifeboat must
           # still kill a scoped runaway. The sampler records their state (T) during the run.
    set_rules armed "$ME"; sampler
    # L8_PRESSURE=no: no root holders, so only the runaway's own growth must open the gate (on 0.1.19 a lone 9 GB
    # runaway never did: the level stayed 91 until exhaustion)
    [ "${L8_PRESSURE:-yes}" = no ] || pressure; sleep 45
    hp=$(pgrep -x bold-helperd); sp=$(pgrep -x bold-sup)
    echo "$hp" > "$OUT_DIR/stopped.helperd"; echo "$sp" > "$OUT_DIR/stopped.sup"
    sudo -n kill -STOP "$hp" "$sp"
    # the safety thaw must die with this run: one left from an earlier run thawed run 3 of L8 on 2026-12-12 mid-test
    ( sleep "$SECS"; sudo -n kill -CONT "$hp" "$sp" ) > /dev/null 2>&1 & stress_bg $!
    load runaway "" grow 1024 512 10 9000 "$LIFE"
    i=0; while [ $i -lt "$SECS" ] && kill -0 "$(pid_of runaway)" 2>/dev/null; do sleep 1; i=$((i + 1)); done
    echo "runaway_secs=$i helperd_state_before_cont=$(ps -o state= -p "$hp") sup_state_before_cont=$(ps -o state= -p "$sp")" >> "$OUT_DIR/verdict.txt"
    sudo -n kill -CONT "$hp" "$sp"; rm -f "$OUT_DIR/stopped.helperd" "$OUT_DIR/stopped.sup" ;;
  L9)      # swap exhaustion (Run C: root holders + the disk held at ~6 GB free) with the lifeboat armed and a scoped
           # runaway: the lifeboat keeps polling (poll gap from the sampler), page-ins near 0 (with the positive control)
           # The root holders are out of scope, and their swap can fill the disk: run 2 on 2026-12-12 ended in a kernel
           # watchdog panic. Fill first (it takes minutes), so the sampler, probe and control cover the pressure itself.
    free=$(df -m / | awk 'NR==2{print $4}'); fill=$((free - 6144))
    [ "$fill" -gt 0 ] && dd if=/dev/zero of=/var/tmp/boldos-lb-fill-pad bs=1m count="$fill" 2>/dev/null
    ( sleep $((SECS + 120)); rm -f /var/tmp/boldos-lb-fill-pad ) > /dev/null 2>&1 &
    # L9_LR=armed|dry-run sets the last-resort tier in the test rules (absent: the shipped value).
    if [ -n "${L9_LR:-}" ]; then set_rules armed "$ME" "s:last_resort=$L9_LR"; else set_rules armed "$ME"; fi
    sampler; probe; load pagectl "" touch 1024 90 "$LIFE"
    MAX_PCT=160 pressure; sleep 90
    load runaway "" grow 1024 512 10 9000 "$LIFE"
    midcheck; rm -f /var/tmp/boldos-lb-fill-pad ;;
  L10)     # tamper: each bad file must be refused, and the daemon's EFFECTIVE mode (status.json) must be dry-run after
           # it (a refusal forces dry-run). Start from an armed, good file so a refusal is visible as a mode change.
    set_rules armed ""
    sed 's/"dry-run"/"armed"/' "$OUT_DIR/rules.shipped" > /var/tmp/lb-armed.json
    try() { # label, then the commands that put the bad file in place
      l=$1; shift; n0=$(sudo -n grep -c '"ev":"refuse"' "$LBD/lifeboat.jsonl")
      sudo -n sh -c "$*"; sleep 25
      m=$(sudo -n plutil -extract mode raw -o - "$LBD/status.json" 2>/dev/null)
      n1=$(sudo -n grep -c '"ev":"refuse"' "$LBD/lifeboat.jsonl")
      echo "$l effective_mode=$m new_refuse_lines=$((n1 - n0))" >> "$OUT_DIR/verdict.txt"
      sudo -n rm -f "$RULES"; sudo -n install -o root -g wheel -m 0644 /var/tmp/lb-armed.json "$RULES"; sleep 25; }
    try symlink "rm -f '$RULES'; ln -s /var/tmp/lb-armed.json '$RULES'"
    try owner501 "cp /var/tmp/lb-armed.json '$RULES'; chown $ME '$RULES'"
    try mode0664 "cp /var/tmp/lb-armed.json '$RULES'; chown root:wheel '$RULES'; chmod 0664 '$RULES'"
    try twolinks "cp /var/tmp/lb-armed.json '$RULES'; chown root:wheel '$RULES'; chmod 0644 '$RULES'; ln -f '$RULES' /var/tmp/lb-link"
    try badjson "printf '{not json' > '$RULES'; chown root:wheel '$RULES'"
    try unknownkey "sed 's/\"v\":1/\"v\":1,\"modee\":1/' /var/tmp/lb-armed.json > '$RULES'; chown root:wheel '$RULES'"
    try toobig "{ cat /var/tmp/lb-armed.json; head -c 70000 /dev/zero | tr '\\\\0' ' '; } > '$RULES'; chown root:wheel '$RULES'"
    try missing "rm -f '$RULES'"
    try good "install -o root -g wheel -m 0644 /var/tmp/lb-armed.json '$RULES'"
    sudo -n rm -f /var/tmp/lb-armed.json /var/tmp/lb-link ;;
  L11)     # live soak at the watch cadence under churn, with a rules re-read every 60 s: footprint sampled over time
    set_rules dry-run "$ME" -- watch_poll_ms 2000 poll_ms 2000
    ( end=$(( $(date +%s) + SECS )); while [ "$(date +%s)" -lt "$end" ]; do
        p=$(pgrep -x bold-lifeboat | head -1)
        echo "$(date +%s) $(sudo -n footprint -p "$p" 2>/dev/null | awk '/phys_footprint:/{print $2,$3; exit}')"
        sudo -n touch "$RULES"; sleep 60; done ) > "$OUT_DIR/footprint.txt" 2>&1 &
    stress_bg $!
    ( end=$(( $(date +%s) + SECS )); while [ "$(date +%s)" -lt "$end" ]; do for _ in 1 2 3 4 5 6 7 8; do /usr/bin/true & done; wait; done ) & stress_bg $!
    sleep "$SECS" ;;
  *) die "usage: lifeboat-exp.sh L1|L2|L3|L4|L5|L7|L8|L9|L10|L11 [secs]" ;;
esac
collect
echo "done $EXP ($OUT_DIR):"; cat "$OUT_DIR/verdict.txt"
