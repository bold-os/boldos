#!/bin/sh
# tests/stress/thermal.sh: thermal load, for the lifeboat's thermal sensor (docs/history/lifeboat-design-and-experiments.md, "Thermal pressure").
# THERMAL_BURNERS busy loops (default: one per logical CPU) run until STRESS_SECS, as the calling user. Every 5 s it
# records the lifeboat's reading (status.json `resources.thermal`) and the notify state as `notifyutil -g` sees it.
# Pass: a `thermal` line in lifeboat.jsonl for each level change, and `resources.thermal.level` following the notify
# state (a rise within one poll, a fall after 3 polls). A Mac that never leaves nominal makes the run INCONCLUSIVE.
#
# THERMAL_FAKE=<0-4> (needs `sudo -n`): post that level on com.apple.system.thermalpressurelevel with notifyutil at
# the start, instead of waiting for heat, and post 0 at the end. Every client on the Mac sees it until thermalmonitord
# posts again. On the test Mac (2026-12-13) the post from root was accepted and held for about 85 s (docs/parts/lifeboat.md).
# FOR A DEDICATED TEST MAC ONLY. Needs BOLD_STRESS_DEDICATED=yes. Each burner exits by itself after its life
# (alarm, STRESS_SECS + 30 s); the trap kills what it started and deletes STRESS_DIR.
. "$(dirname "$0")/lib.sh"
stress_preflight
LBD="/Library/Application Support/BoldOS/lifeboat"
KEY=com.apple.system.thermalpressurelevel
N=${THERMAL_BURNERS:-$(sysctl -n hw.logicalcpu)}
case $N in *[!0-9]*|'') die "THERMAL_BURNERS must be a number";; esac
FAKE=${THERMAL_FAKE:-}
case $FAKE in ''|[0-4]) ;; *) die "THERMAL_FAKE is 0-4";; esac
fake_end() { [ -n "$FAKE" ] && sudo -n notifyutil -s "$KEY" 0 && sudo -n notifyutil -p "$KEY"; stress_cleanup; }
trap fake_end EXIT
emit "{\"stress\":\"thermal\",\"ts\":$(date +%s),\"burners\":$N,\"fake\":\"$FAKE\",\"start_state\":\"$(notifyutil -g "$KEY" | awk '{print $2}')\"}"
if [ -n "$FAKE" ]; then
  sudo -n notifyutil -s "$KEY" "$FAKE" && sudo -n notifyutil -p "$KEY" || die "notifyutil post failed (sudo -n)"
fi
i=0
while [ "$i" -lt "$N" ]; do
  perl -e '$0 = "boldos-stress-marker thermal"; alarm(shift); my $x = 0; while (1) { $x++ }' "$((STRESS_SECS + 30))" &
  stress_bg $!
  i=$((i + 1))
done
lb_thermal() { plutil -extract resources.thermal.level raw -o - "$LBD/status.json" 2>/dev/null || echo null; }
lb_lines() { grep -c '"ev":"thermal"' "$LBD/lifeboat.jsonl" 2>/dev/null || echo 0; }
while stress_left; do
  emit "{\"stress\":\"thermal\",\"ts\":$(date +%s),\"notify\":\"$(notifyutil -g "$KEY" | awk '{print $2}')\",\"lifeboat_level\":\"$(lb_thermal)\",\"thermal_lines\":$(lb_lines)}"
  sleep 5
done
