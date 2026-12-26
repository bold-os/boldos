#!/bin/sh
# tests/stress/boot-clean.sh: run as root at boot by the LaunchDaemon test.boldos-stress.bootclean (test Macs only).
# A stress run that ends in a panic or a power cut never runs its own cleanup: its armed test rules, its disk-fill
# pads and its stress- registry rows come back with the reboot (the test Mac, 2026-12-12). lifeboat-exp.sh writes MARK (a
# copy of the shipped rules) at its start and removes it at its end, so MARK at boot means a run did not finish.
set -u
MARK=/var/tmp/boldos-stress-active.json
RAS="/Library/Application Support/BoldOS"
LOG=/var/tmp/boldos-stress-bootclean.log
[ -s "$MARK" ] || exit 0
{
  echo "$(date -u +%FT%TZ) boot after an unfinished stress run: cleaning"
  rm -f /var/tmp/boldos-lb-fill-* /var/tmp/boldos-lb-fill-pad
  rm -rf /var/tmp/boldos-lb
  install -o root -g wheel -m 0644 "$MARK" "$RAS/lifeboat/rules.json.new" && mv -f "$RAS/lifeboat/rules.json.new" "$RAS/lifeboat/rules.json" \
    && echo "rules restored"
  reg="$RAS/registry/registry.json"
  if [ -s "$reg" ]; then
    n=$(plutil -extract rows raw "$reg" 2>/dev/null || echo 0); i=$((n - 1))
    while [ "$i" -ge 0 ]; do
      id=$(plutil -extract "rows.$i.id" raw "$reg" 2>/dev/null)
      case $id in stress-*) plutil -remove "rows.$i" "$reg" && echo "row $id removed" ;; esac
      i=$((i - 1))
    done
  fi
  rm -f "$RAS/registry/registry.d/zz-stress.json"
  rm -f "$MARK"
  echo "done"
} >> "$LOG" 2>&1
