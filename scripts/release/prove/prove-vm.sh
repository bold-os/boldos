#!/bin/bash
# scripts/release/prove/prove-vm.sh STEP: one proof of a BoldOS release in one VM. prove.mts starts it, and it gives the environment:
#   LAB       the lab folder: tart.app/ and tart-home/
#   RUN       this run's folder; this step writes only in $RUN/$STEP/ and to stdout      FEEDS   <version>/ (package, signed feed)
#   PUBLIC    the release that customers run now     V   the release to prove     LATER1, LATER2   two later lab versions
#   OLD       the VM image with a BoldOS older than PUBLIC, and Mes      CLEAN   the VM image with no BoldOS (step new only)
#   MES_OLD, MES_NEW   the Mes that OLD gets first, and the one that its feed offers
# Exit 0: proved. Exit 1: not. The last line says why. Every wait ends by itself, and nothing is left running.
# Steps (from which image):
#   base        OLD takes PUBLIC and MES_NEW by itself; kept as pv-base
#   base-mes    OLD takes V with app upgrades off, Mes stays MES_OLD; kept as pv-base-mes
#   update      pv-base takes V by itself, LATER1 is made bad and rolls back, LATER2 comes by itself, reboot
#   rollback    pv-base takes V, V is made bad and rolls back to PUBLIC, LATER1 comes by itself
#   cut-switch  pv-base loses power while V is switched in; it is whole again, and takes LATER1 by itself
#   cut-soak    pv-base loses power while V soaks; it commits V
#   cut-mes-stop, cut-mes-start   pv-base-mes loses power while the old Mes rows stop / the new ones start; Mes is whole again
#   new         CLEAN: V as a new install, setup, reboot, LATER1 by itself, reboot
set -u
STEP=${1:?step}; D=$RUN/$STEP; mkdir -p "$D"; HERE=$(cd "$(dirname "$0")" && pwd)
export TART_HOME="$LAB/tart-home"; T="$LAB/tart.app/Contents/MacOS/tart"; VM="pv-$STEP"
P='export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin SUDO_ASKPASS=/Users/admin/ap.sh; '
TICK=${PROVE_TICK:-1} LIMIT=${PROVE_LIMIT:-1}   # a test makes every pause and every limit shorter by these factors
MESUP='procs=1[1-9] hub=up'

nap() { perl -e 'select undef,undef,undef,$ARGV[0]*$ARGV[1]' "$1" "$TICK"; }
now() { perl -MTime::HiRes=time -e 'printf "%d", time / $ARGV[0]' "$LIMIT"; }
al() { perl -e 'alarm shift; exec @ARGV' "$@"; }
vm() { al "${W:-40}" "$T" exec -i "$VM" sh -c "$P$1"; }
# The approval of a preference needs a terminal.
vmt() { al 60 "$T" exec -t "$VM" sh -c "$P$1" < /dev/null; }
say() { echo "$(date +%T) $*"; }
fail() { say "FAIL: $*"; exit 1; }
VMPID=   # in memory: the folder can be gone when this script ends
alive() { [ -n "$VMPID" ] && ps -p "$VMPID" -o command= 2>/dev/null | grep -q "run.*$VM"; }
kill_vm() { if alive; then kill -9 "$VMPID"; fi; nap 3; }
# However this script ends, its VM ends with it: also when nobody reads its output any more (PIPE). After a kill -9 of this script,
# prove.mts ends the VM.
trap 'kill_vm 2>/dev/null' EXIT
trap 'exit 1' INT TERM HUP PIPE

boot() {
  nohup taskpolicy -c utility "$T" run --no-graphics "$VM" > "$D/run.log" 2>&1 &
  VMPID=$!; disown
  local i=0
  until W=5 vm true < /dev/null 2>/dev/null; do i=$((i + 1)); [ $i -le 60 ] || fail "the VM does not answer"; nap 2; done
  say "$VM answers"
}
shut() {
  W=20 vm 'sudo -A /sbin/shutdown -h now' < /dev/null > /dev/null 2>&1
  local i=0
  while alive; do i=$((i + 1)); [ $i -le 60 ] || fail "the VM does not shut down"; nap 1; done
}
start() { # <image>
  "$T" delete "$VM" > /dev/null 2>&1
  "$T" clone "$1" "$VM" || fail "cannot clone $1"
  boot
  vm 'mkdir -p lab/www' < /dev/null || fail "no lab folder"
  for f in on.sh state.sh closed.sh outage.py freeze.pl; do vm "cat > lab/$f" < "$HERE/$f" || fail "cannot copy $f"; done
}
st() { vm 'sh lab/state.sh' < /dev/null 2>/dev/null; }
wait_st() { # <pattern> <seconds>: waits until the state line matches; prints each change
  local e=$(($(now) + $2)) n l=
  while [ "$(now)" -lt "$e" ]; do
    n=$(st); [ "$n" = "$l" ] || say "$n"; l=$n
    [[ $n =~ $1 ]] && return 0
    nap 4
  done
  say "waited $2 s for: $1"; return 1
}
# The red lines of verify, and each service that still waits for its first start (it proves nothing yet). An answer without
# its first line or without checks (helperd is down) is not "no red line".
red() {
  vm 'boldos verify 2>&1; true' < /dev/null > "$D/verify.txt"
  grep -qE '^(ok|NOT OK) verify' "$D/verify.txt" && grep -qE '^ +(ok|info|RED) +' "$D/verify.txt" || return 1
  grep -E 'RED|^ +wait +(services|apps)/' "$D/verify.txt" | cut -c1-110 | sed 's/got=.*//; s/^ *wait /  RED  /' | sort > "$1"; return 0
}
gated() { grep -q 'got=waiting' "$D/verify.txt"; }   # the load gate of a busy Mac opens 10 minutes after its start at the latest
# A row that still waits or starts would be in the list from before, and nobody would see that it never runs. One that runs has
# 3 minutes for its start after the gate.
base_red() { local i=0 g=0; nap 45
  while :; do
    red "$D/red.before" || fail "verify does not answer"
    if gated; then g=$((g + 1)); [ $g -le 120 ] || fail "a service never started: $(tr -s ' ' < "$D/red.before" | tr '\n' ';')"
    elif [ $g -gt 0 ] && [ $i -lt 30 ] && grep -qE '(services|apps)/.* got=starting' "$D/verify.txt"; then i=$((i + 1))
    else break; fi
    nap 6
  done
  say "red before: $(tr -s ' ' < "$D/red.before" | tr '\n' ';')"; }
no_new_red() { # after a minute, so that a program that ends again shows; then a row can need a moment: up to 3 minutes, after the load gate
  local i=0 g=0 n; nap 60
  while :; do
    if red "$D/red.now"; then n=$(comm -13 "$D/red.before" "$D/red.now" | tr -s ' ' | tr '\n' ';'); n=${n:+new red line: $n}; else n="verify does not answer"; fi
    [ -n "$n" ] || { say "no new red line"; return 0; }
    if gated && [ $g -lt 120 ]; then g=$((g + 1)) i=0; else i=$((i + 1)); fi
    [ $i -le 30 ] || fail "$n"; nap 6
  done
}
modes() { vmt "sh lab/on.sh $1" > "$D/modes.log" 2>&1; vm 'boldos prefs --json' < /dev/null | grep -q '"id":"update.auto","value":"apply"' || fail "the automatic modes are not on (modes.log)"; }
offer() {
  for f in "BoldOS-$1.pkg" feed.json.sig feed.json; do W=120 vm "cat > lab/www/$f.tmp && mv lab/www/$f.tmp lab/www/$f" < "$FEEDS/$1/$f" || fail "cannot copy $f"; done
  say "the feed offers $1"
}
watch_mes() { W=4700 vm 'python3 lab/outage.py 4600' < /dev/null > "$D/outage.$1" 2>&1 & }
watched() { # the hub may be away for a switch (2 to 4 s) and for a Mes upgrade (16 s), not for a minute
  vm 'pkill -f lab/outage.py' < /dev/null; sed 's/^/   /' "$D/outage.$1"
  [ -s "$D/outage.$1" ] || fail "nobody watched Mes"
  awk '/HUB WAS AWAY/ && $(NF-1) > 60 { bad = 1 } / hub=up/ { up = 1 } { last = $0 } END { exit bad || (up && last ~ /hub=DOWN/) }' "$D/outage.$1" || fail "Mes's hub was away for more than 60 s, or did not come back"
}
# From 0.4.3 a release takes no update by itself in the first 11 minutes after the start: the limits below have room for that.
takes() { # <version> [seconds]: by itself, committed, nothing new red, and the hub answers
  say "== $1 by itself"; watch_mes "$1"; offer "$1"
  wait_st "^current $1 committed releases/$1 .*$MES" "${2:-2200}" || fail "$1 did not commit"
  no_new_red; watched "$1"
}
goes_bad() { # <version> <version it returns to>
  say "== $1 is made bad"; watch_mes "$1"; offer "$1"
  wait_st "^soaking .* releases/$1 " 1300 || fail "$1 did not soak"
  nap 20
  vm "sudo -A sh -c 'f=/Library/BoldOS/releases/$1/bin/bold-web; printf \"#!/bin/sh\\nexit 1\\n\" > \$f.x; chmod 755 \$f.x; mv \$f.x \$f; pkill -x bold-web'; true" < /dev/null
  say "FAULT: the new dashboard program ends at each start"
  wait_st "^rolled-back $2 rolled-back releases/$2 .*$MES" 1500 || fail "$1 did not roll back to $2"
  no_new_red; watched "$1"
}
boot_id() { W=${W:-5} vm 'sysctl -n kern.bootsessionuuid' < /dev/null 2>/dev/null; }
reboot() {
  local i=0 was now; was=$(W=40 boot_id); [ -n "$was" ] || fail "no boot id"
  say REBOOT; W=10 vm 'sudo -A /sbin/shutdown -r now' < /dev/null > /dev/null 2>&1; nap 25
  until now=$(boot_id); [ -n "$now" ] && [ "$now" != "$was" ]; do i=$((i + 1)); [ $i -le 60 ] || fail "it did not restart"; nap 2; done
  wait_st "$MES" 400 || fail "not whole after the reboot"; no_new_red
}
power_cut() { say "POWER CUT"; kill_vm; boot; say "hands off"; }
flipped() { # the moment `current` names V
  W=1400 vm "i=0; until [ \"\$(readlink /Library/BoldOS/current)\" = releases/$V ]; do i=\$((i+1)); [ \$i -gt 26000 ] && exit 1; sleep 0.05; done; sleep 0.5; echo flipped" < /dev/null | grep -q flipped
}
# A Mes upgrade is open for its own soak of 2 minutes. A Mac that stops before the end goes back to the old Mes at its next start.
mes_closed() {
  W=400 vm 'sh lab/closed.sh' < /dev/null | grep -qx closed || fail "the Mes upgrade stays open"
  say "the Mes upgrade is closed"
}
cut_mes() { # <window of freeze.pl>
  start pv-base-mes; base_red
  W=1000 vm "sudo -A perl lab/freeze.pl $1 $MES_OLD $MES_NEW" < /dev/null > "$D/freeze.log" 2>&1 & local F=$!
  nap 4; modes tier1; wait $F; say "$(tail -1 "$D/freeze.log")"
  grep -q FROZEN "$D/freeze.log" || fail "the moment was missed"
  nap 4; power_cut
  # Whole, on either Mes. The next try of the upgrade comes an hour later and is not part of this proof.
  wait_st "mes=($MES_OLD|$MES_NEW) $MESUP" 600 || fail "Mes did not come back"
  mes_closed   # the upgrade that was cut is finished or taken back, not only running
  nap 60; wait_st "mes=($MES_OLD|$MES_NEW) $MESUP" 60 || fail "Mes did not stay up"
  no_new_red
}

MES=$MESUP
# The steps from pv-base are about a Mac with the new Mes, at every wait.
case $STEP in update|rollback|cut-switch|cut-soak) MES="mes=$MES_NEW $MESUP" ;; esac
case $STEP in
  base) start "$OLD"; modes tier1; wait_st "mes=$MES_OLD $MESUP" 900 || fail "Mes $MES_OLD did not come"
    base_red; takes "$PUBLIC"; wait_st "mes=$MES_NEW $MESUP" 1200 || fail "Mes $MES_NEW did not come"; mes_closed; no_new_red
    wait_st "mes=$MES_NEW $MESUP" 60 || fail "Mes did not stay $MES_NEW"; shut ;;
  base-mes) start "$OLD"; modes tier1; wait_st "mes=$MES_OLD $MESUP" 900 || fail "Mes $MES_OLD did not come"
    mes_closed; modes off; base_red; takes "$V"; wait_st "mes=$MES_OLD $MESUP" 60 || fail "Mes did not stay $MES_OLD"; shut ;;
  update) start pv-base; base_red; takes "$V"; goes_bad "$LATER1" "$V"; takes "$LATER2"; reboot; shut ;;
  rollback) start pv-base; base_red; goes_bad "$V" "$PUBLIC"; takes "$LATER1"; shut ;;
  cut-switch) start pv-base; base_red; offer "$V"; flipped || fail "the moment was missed"; power_cut
    wait_st "^(current $V committed releases/$V|(rolled-back|staged|available) $PUBLIC rolled-back releases/$PUBLIC) .*$MES" 1800 || fail "not whole after the cut"
    # V is not marked bad here, and its package can still be staged: the Mac may take V first and then LATER1, so two soaks.
    no_new_red; takes "$LATER1" 3700; shut ;;
  cut-soak) start pv-base; base_red; offer "$V"; wait_st "^soaking .* releases/$V " 1300 || fail "$V did not soak"; nap 40; power_cut
    wait_st "^current $V committed releases/$V .*$MES" 1800 || fail "$V did not commit after the cut"; no_new_red; shut ;;
  cut-mes-stop) cut_mes stopping; shut ;;
  cut-mes-start) cut_mes starting; shut ;;
  new) MES='jobs=5'; start "$CLEAN"
    vm '[ ! -e /Library/BoldOS ]' < /dev/null || fail "$CLEAN has a BoldOS: it is no clean Mac"
    W=120 vm 'cat > lab/new.pkg' < "$FEEDS/$V/BoldOS-$V.pkg" || fail "cannot copy the package"
    W=300 vm 'sudo -A installer -pkg lab/new.pkg -target /' < /dev/null || fail "the installer failed"
    nap 6; W=120 vm 'cd lab && sudo -A boldos setup --answers answers.json --passphrase-stdin < pass' < /dev/null > "$D/setup.log" 2>&1 || fail "setup failed (setup.log)"
    vm 'sudo -A plutil -extract state raw -o - "/Library/Application Support/BoldOS/status.json"' < /dev/null | grep -qx ready || fail "BoldOS is not ready after setup"
    wait_st "releases/$V .*jobs=5" 180 || fail "the five jobs do not run"
    vm 'grep -qx https://boldos.co/releases/feed.json /Library/BoldOS/anchor/feed_url' < /dev/null || fail "a new Mac does not read the stable feed"
    # A job behind the load gate (a Mac that just started is busy) is red until the gate opens, 10 minutes at the latest.
    e=$(( $(date +%s) + 720 )); base_red; while grep -qv 'boot/power-autorestart' "$D/red.before" && [ "$(date +%s)" -lt $e ]; do base_red; done
    ! grep -v 'boot/power-autorestart' "$D/red.before" || fail "the new install has a red line"   # a VM has no such setting
    reboot
    vm 'echo https://localhost:8443/feed.json | sudo -A tee /Library/BoldOS/anchor/feed_url' < /dev/null > /dev/null
    modes tier1; takes "$LATER1"; reboot; shut ;;
  *) fail "no step $STEP" ;;
esac
say "PROVED $STEP"
