#!/bin/sh
# tests/stress/snapshot-thin.sh: snapshot thinning on the test Mac (docs/history/resource-guard-full.md, "Local snapshots"). Run as the owner, sudo -n for root.
# 1. tmutil localsnapshot: a fresh snapshot pins the lifeboat's swap reserve and helperd's reserve.
# 2. Fill the data volume to about 1 GB free (under the lifeboat's 2048 MB release line and helperd's 5 GB floor).
# 3. Watch: the lifeboat releases its reserve (pinned: no gain), helperd thins (disk.snapshots_thinned), free rises.
# Cleanup: delete the fill; delete our snapshot if it is still there.
B="/Library/Application Support/BoldOS"
D=/var/tmp/boldos-snapthin
OUT=$HOME/stress/snap-thin.out
: > "$OUT"
log() { echo "$(date +%s) $*" >> "$OUT"; }
free_mb() { df -m /System/Volumes/Data | awk 'NR==2 {print $4}'; }
nsnap() { tmutil listlocalsnapshots / 2>/dev/null | grep -c '^com\.apple'; }
# Below the floor helperd holds its event lines in memory (no new segment opens): this count stays flat until
# space comes back, so judge by free space and the snapshot count, then read the event after the cleanup.
thins() { sudo -n grep -rh 'snapshots_thinned' "$B/events/helperd" 2>/dev/null | wc -l | tr -d ' '; }
reserve() { plutil -extract reserve raw -o - "$B/lifeboat/status.json" 2>/dev/null; }
OURS=
cleanup() {
  rm -rf "$D"
  if [ -n "$OURS" ] && tmutil listlocalsnapshots / | grep -q "$OURS"; then
    d=${OURS#com.apple.TimeMachine.}; d=${d%.local}
    o=$(sudo -n tmutil deletelocalsnapshots "$d" 2>&1); echo "$o" >> "$OUT"
    log "cleanup: deleted our snapshot $d"
  fi
  log "cleanup: free $(free_mb) MB, snapshots $(nsnap), reserve $(reserve)"
}
trap cleanup EXIT
T0=$(thins)
log "start: free $(free_mb) MB, snapshots $(nsnap), thins $T0, reserve $(reserve)"
o=$(sudo -n tmutil localsnapshot 2>&1) || { log "localsnapshot failed: $o"; exit 1; }
echo "$o" >> "$OUT"
OURS=$(tmutil listlocalsnapshots / | grep TimeMachine | tail -1)
log "snapshot: '$OURS', count $(nsnap)"
[ -n "$OURS" ] || { log "no TimeMachine snapshot listed"; exit 1; }
mkdir -p "$D"
i=0
while :; do
  f=$(free_mb)
  [ "$f" -le 1200 ] && break
  if [ "$f" -gt 3300 ]; then c=1024; else c=128; fi
  dd if=/dev/zero of="$D/f$i" bs=1m count=$c 2>/dev/null || break
  i=$((i + 1))
done
log "filled: $i files, free $(free_mb) MB"
END=$(( $(date +%s) + 420 )); SEEN=
while [ "$(date +%s)" -lt "$END" ]; do
  t=$(thins)
  log "tick free $(free_mb) MB snapshots $(nsnap) reserve $(reserve) thins $t"
  if [ "$t" -gt "$T0" ] && [ -z "$SEEN" ]; then SEEN=1; END=$(( $(date +%s) + 60 )); log "thin event seen"; fi
  command sleep 5
done
sudo -n grep -rh 'snapshots_thinned' "$B/events/helperd" 2>/dev/null | tail -2 >> "$OUT"
grep -E '"ev":"(reserve|release|resource)"' "$B/lifeboat/lifeboat.jsonl" | tail -3 | cut -c1-600 >> "$OUT"
log finished
