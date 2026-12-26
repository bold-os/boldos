# tests/stress/lib.sh: shared parts of the resource-guard stress scripts (docs/history/resource-guard-full.md, "The real-Mac test").
#
# FOR A DEDICATED TEST MAC ONLY. These scripts choke the CPU, the memory, the disk, the SSD, the file and process
# tables on purpose. Never run them on a Mac that a person or a shared service uses. Each one refuses to start
# unless BOLD_STRESS_DEDICATED=yes, has a hard stop (STRESS_SECS, default 120 s, at most 1800 s) and a cleanup
# trap, and keeps everything it writes in one directory (STRESS_DIR) that the trap deletes.
#
# Sourced, not run. POSIX sh.

STRESS_DIR=${STRESS_DIR:-/var/tmp/boldos-stress}
STRESS_SECS=${STRESS_SECS:-120}
STRESS_OUT=${STRESS_OUT:-$HOME/boldos-stress-$(date +%Y%m%d-%H%M%S).jsonl}
BOLDOS=${BOLDOS:-/usr/local/bin/boldos}
RAS="/Library/Application Support/BoldOS"
STRESS_BIN=/Library/BoldOS/stress
SUP_RELOAD="/Library/BoldOS/bin/bold-sup reload --namespace co.boldos --tree bold --state /var/boldos/sup --root /var/boldos"
STRESS_PIDS=""

die() { echo "stress: $*" >&2; exit 2; }

stress_preflight() {
  [ "${BOLD_STRESS_DEDICATED:-}" = yes ] || die "for a dedicated test Mac only: set BOLD_STRESS_DEDICATED=yes to confirm"
  [ "$(uname -s)" = Darwin ] || die "macOS only"
  case $STRESS_SECS in *[!0-9]*|'') die "STRESS_SECS must be a number";; esac
  [ "$STRESS_SECS" -le 1800 ] || die "STRESS_SECS is at most 1800"
  case $STRESS_DIR in /var/tmp/boldos-stress*) ;; *) die "STRESS_DIR must be under /var/tmp/boldos-stress (the trap deletes it)";; esac
  mkdir -p "$STRESS_DIR" || die "cannot make $STRESS_DIR"
  chmod 1777 "$STRESS_DIR" 2>/dev/null || true
  STRESS_END=$(( $(date +%s) + STRESS_SECS ))
  trap stress_cleanup EXIT
  trap 'exit 130' INT TERM HUP
}

# Remember a background pid for the trap.
stress_bg() { STRESS_PIDS="$STRESS_PIDS $1"; }

# STRESS_FILL_FLOOR_GB (default 0: fill to the end, as before): fill_room is false once the data volume has this
# many GB or fewer free, so a round on a Mac that hosts an app keeps room for it. Used by disk-fill.sh and choke.sh.
fill_room() { [ "${STRESS_FILL_FLOOR_GB:-0}" -le 0 ] || [ "$(df -k "$STRESS_DIR" | awk 'NR==2 {print $4}')" -gt $((STRESS_FILL_FLOOR_GB * 1048576)) ]; }

stress_left() { [ "$(date +%s)" -lt "$STRESS_END" ]; }

stress_cleanup() {
  set +e
  for p in $STRESS_PIDS; do kill -TERM "$p" 2>/dev/null; done
  sleep 1
  for p in $STRESS_PIDS; do kill -KILL "$p" 2>/dev/null; done
  # Children of the spinners and fills, by the marker in their argv or cwd.
  pkill -f boldos-stress-marker 2>/dev/null
  [ -n "${STRESS_ROWS:-}" ] && stress_rows_remove
  rm -rf "$STRESS_DIR"
  [ -e "$STRESS_DIR" ] && echo "stress: WARNING: $STRESS_DIR is still there" >&2
  echo "stress: cleaned up; results in $STRESS_OUT" >&2
}

# One JSON line to the results file and stdout.
emit() { printf '%s\n' "$1" | tee -a "$STRESS_OUT"; }

# ms of wall time of a command (0.1 ms steps, from perl's clock). Prints "<ms> <exit>". No temp file: the probe's
# loops are subshells that share $, and a shared .time.$ file let the status and verify loops overwrite each
# other's readings (the test Mac, 2026-12-11: verify read 0 ms under load while it took 1.4 s).
now_ms() { perl -MTime::HiRes=time -e 'printf "%.1f", time * 1000'; }
timed() {
  _t0=$(now_ms)
  "$@" >/dev/null 2>&1
  _rc=$?
  _t1=$(now_ms)
  echo "$(awk -v a="$_t0" -v b="$_t1" 'BEGIN { printf "%.1f", b - a }') $_rc"
}

# ── stress rows: workloads run by the BoldOS supervisor, so the guard's spawn policy, memory shed and write
# budget apply to them. Needs sudo on the test Mac. The rows go away again in the trap.

# stress_rows_install <rows.json fragment text>
stress_rows_install() {
  sudo mkdir -p "$STRESS_BIN" || die "sudo mkdir $STRESS_BIN"
  sudo cp "$(dirname "$0")/worker.sh" "$STRESS_BIN/worker.sh" && sudo chmod 0755 "$STRESS_BIN/worker.sh" || die "cannot install worker.sh"
  _reg="$RAS/registry/registry.json"
  # A run that died before its cleanup (a panic, a power cut) leaves its rows in the registry. Drop every stress- row
  # first, or the backup keeps them and each later run adds another copy (the test Mac, 2026-12-12: three of each).
  _i=$(( $(sudo plutil -extract rows raw "$_reg") - 1 ))
  while [ "$_i" -ge 0 ]; do
    case $(sudo plutil -extract "rows.$_i.id" raw "$_reg" 2>/dev/null) in
      stress-*) sudo plutil -remove "rows.$_i" "$_reg" || die "cannot drop a stale stress row" ;;
    esac
    _i=$((_i - 1))
  done
  sudo cp "$_reg" "$STRESS_DIR/registry.json.before" || die "cannot back up $_reg"
  printf '%s\n' "$1" | sudo tee "$RAS/registry/registry.d/zz-stress.json" >/dev/null
  # Add each row to the live registry (plutil edits JSON in place), then ask the supervisor to reload.
  _n=$(sudo plutil -extract rows raw "$_reg")
  _i=0
  printf '%s\n' "$1" | sudo tee "$STRESS_DIR/frag.json" >/dev/null
  while row=$(plutil -extract "rows.$_i" json -o - "$STRESS_DIR/frag.json" 2>/dev/null); do
    sudo plutil -insert "rows.$((_n + _i))" -json "$row" "$_reg" || die "cannot add row $_i"
    _i=$((_i + 1))
  done
  STRESS_ROWS=yes
  sudo $SUP_RELOAD >/dev/null || die "the supervisor did not reload"
}

stress_rows_remove() {
  sudo cp "$STRESS_DIR/registry.json.before" "$RAS/registry/registry.json"
  sudo rm -f "$RAS/registry/registry.d/zz-stress.json"
  sudo $SUP_RELOAD >/dev/null
  sudo rm -rf "$STRESS_BIN"
  STRESS_ROWS=""
}

# A stress row: id, priority, the worker's mode and its arguments, and extra row fields.
stress_row() {
  printf '{ "id": "%s", "priority": "%s", "kind": "server", "managed": "sup", "expect": "up", "tier": "useful", "cwd": "%s", "run": ["%s/worker.sh", "%s"%s]%s }' \
    "$1" "$2" "$STRESS_DIR" "$STRESS_BIN" "$3" "${4:+, $4}" "${5:+, $5}"
}
