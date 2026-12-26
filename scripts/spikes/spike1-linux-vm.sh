#!/bin/sh
# scripts/spikes/spike1-linux-vm.sh: the SPIKE-1 harness (docs/plans/2026-12-19-spike1-linux-vm.md). Can Colima start
# a Linux VM as _boldsvc from a LaunchDaemon, at boot, with nobody logged in? FOR THE TEST MAC ONLY. Run it with sudo.
#
#   sudo sh scripts/spikes/spike1-linux-vm.sh run vz|qemu [--delay SECS]
#   sudo sh scripts/spikes/spike1-linux-vm.sh arm-reboot vz|qemu
#   sudo sh scripts/spikes/spike1-linux-vm.sh report
#   sudo sh scripts/spikes/spike1-linux-vm.sh clean
#
#   run          install the spike LaunchDaemon, load it now, wait for its result line, print it, then unload the
#                daemon and remove its plist. --delay SECS: the daemon waits SECS before it starts, so you can log
#                out to the login window first; then run returns at once and the plist stays (clean removes it).
#   arm-reboot   write the plist and leave it: launchd runs it at the next boot, with no login, and at each boot
#                after that until clean.
#   report       print every result line (read as _boldsvc), the daemon's state, and the spike processes still
#                running as _boldsvc.
#   clean        launchctl bootout (and check the daemon is gone), colima delete (both spike profiles, as _boldsvc),
#                remove the plist, _boldsvc's files (as _boldsvc), then the spike dir. A link in place of a spike dir or
#                a failed bootout stops it before anything is removed; a failed colima delete keeps _boldsvc's files.
#                Each step is checked: any failure or anything left is named, and clean exits 1. Safe to run again.
#
# The daemon (label co.boldos.spike1-linuxvm, UserName _boldsvc) runs this script's copy in the spike dir:
#   colima start --profile spike-<vm> --vm-type <vm>, then docker run --rm hello-world, then colima stop,
# and appends one JSON line to /var/boldos-spike1/data/results.jsonl: the macOS version, the tool versions, the vm type,
# the user, the console user (stat -f %Su /dev/console) at the start and at the end, the exit codes, the error text,
# the seconds to ready and the seconds since boot.
# HOME, COLIMA_HOME, LIMA_HOME, TMPDIR and PATH are set explicitly in the plist (colima #1637, lima #5489), and the
# SPIKE1_*_TIMEOUT values of the run, so the daemon stops a hung step when the controller would.
# logged_in_start and logged_in_end are true (a person at the console, or another login session), false (the console
# is root's, the login window, and no other user has a loginwindow), or "unknown" (the console or the process list
# could not be read): only false at both is evidence that nobody was logged in.
#
# root runs only system tools (PATH /usr/bin:/bin:/usr/sbin:/sbin): colima, limactl, docker, qemu and jq run as
# _boldsvc with a clean environment, the versions too. root reads _boldsvc's results as _boldsvc (a link there reaches
# only what _boldsvc may read), and launchd's own log of the daemon is in the root-owned spike dir.
#
# It never creates or deletes an account: it refuses to run without _boldsvc. It installs nothing: without colima,
# limactl or docker (qemu-system-aarch64 for qemu) it prints the install step and exits 69.
# Exit: 0 ok, 1 the run failed or timed out, 64 usage, 69 a tool or _boldsvc is missing, 77 not root.
set -u

LABEL=co.boldos.spike1-linuxvm           # spike only: clean removes it; no BoldOS release uses this label
PLIST=/Library/LaunchDaemons/$LABEL.plist
SPIKE=/var/boldos-spike1                 # root:wheel 0755: bin/ (the script's copy) and data/
DATA=$SPIKE/data                         # _boldsvc's, 0755: HOME of the daemon
LOGS=$SPIKE/logs                         # root:wheel 0755: launchd's daemon.log (the file _boldsvc's, the dir not)
SVC=_boldsvc
RESULTS=$DATA/results.jsonl
START_TIMEOUT=${SPIKE1_START_TIMEOUT:-900} # the first start downloads the guest image
HELLO_TIMEOUT=${SPIKE1_HELLO_TIMEOUT:-300}
STOP_TIMEOUT=${SPIKE1_STOP_TIMEOUT:-180}
GRACE=${SPIKE1_KILL_GRACE:-20}           # seconds between TERM and KILL at a timeout
TOOL_DIRS="/opt/homebrew/bin /usr/local/bin /opt/local/bin"
SYSPATH=/usr/bin:/bin:/usr/sbin:/sbin
# root runs system tools only, from its first command on: never a tool from the inherited PATH. The daemon keeps the
# PATH its plist gives (the tool dirs, then these), and calls id by its full path.
[ "${1:-}" = _daemon ] || { PATH=$SYSPATH; export PATH; }

me=spike1-linux-vm.sh
usage() { sed -n '2,39p' "$0" | sed 's/^# \{0,1\}//'; }
die() { _c=$1; shift; echo "$me: $*" >&2; exit "$_c"; }

# --- shared helpers ----------------------------------------------------------------------------------------------
# jstr TEXT [MAX]: TEXT as the inside of a JSON string (one line, printable ASCII only, at most MAX characters, cut
# BEFORE the escapes, so a cut never splits one; \ and " escaped). Each byte outside printable ASCII (a control
# character, or a byte of a UTF-8 character) becomes "?": the cut counts bytes, so it never splits a character, and
# the line is valid JSON whatever the input's encoding.
jstr() {
  printf '%s' "$1" | LC_ALL=C tr '\t\r\n' '   ' | LC_ALL=C tr -c '\040-\176' '?' | LC_ALL=C cut -c "1-${2:-100000}" |
    LC_ALL=C sed 's/\\/\\\\/g; s/"/\\"/g'
}
console_user() { stat -f %Su /dev/console 2>/dev/null || echo unknown; }
# others_logged_in: "yes" when a user other than root has a loginwindow (fast user switching keeps a session behind
# the login window), "no" when none has, "unknown" when ps or awk fails (awk: 0 found, 1 none, else no answer).
others_logged_in() {
  _ps=$(ps -axo uid=,comm= 2>/dev/null) || { echo unknown; return; }
  [ -n "$_ps" ] || { echo unknown; return; }
  printf '%s\n' "$_ps" | awk '$2 ~ /\/loginwindow$/ && $1 != 0 {f=1} END {exit !f}'
  case $? in 0) echo yes ;; 1) echo no ;; *) echo unknown ;; esac
}
# logged_in CONSOLE OTHERS: true, false, or "unknown" (a JSON value). false needs positive evidence: the console is
# root's (the login window) and no other user has a login session.
logged_in() {
  case $1 in
    unknown|'') echo '"unknown"' ;;
    root|loginwindow) case $2 in no) echo false ;; yes) echo true ;; *) echo '"unknown"' ;; esac ;;
    *) echo true ;;
  esac
}
uptime_s() {
  _b=$(sysctl -n kern.boottime 2>/dev/null | sed -n 's/^{ sec = \([0-9]*\),.*/\1/p')
  if [ -n "$_b" ]; then echo $(( $(date +%s) - _b )); else echo null; fi
}
firstline() { "$@" 2>&1 | sed -n '1p'; }
# find_tool NAME: the tool's path in the usual Homebrew/MacPorts dirs only (never the inherited PATH).
find_tool() {
  for _d in $TOOL_DIRS; do [ -x "$_d/$1" ] && { echo "$_d/$1"; return 0; }; done
  return 1
}
# tree PID: PID and every descendant (pgrep -P, depth first), one per line.
tree() {
  echo "$1"
  for _c in $(pgrep -P "$1" 2>/dev/null); do tree "$_c"; done
}
# with_timeout SECS CMD...: run CMD; after SECS, TERM it and its descendants, then KILL what is left after GRACE s.
# Returns CMD's exit code, or 124 when the deadline passed, whatever CMD returned (a command that handles TERM and
# exits 0 still timed out). The watchdog is never killed once it fired: when CMD exits it gets USR1, which ends it
# only while it still sleeps; once it fired it ignores USR1 and keeps going (TERM, then KILL) until every process of
# the tree taken at the deadline is gone, so a descendant that outlives CMD still gets its KILL. Its exit: 3 fired.
with_timeout() {
  _s=$1; shift
  "$@" &
  _p=$!
  (
    trap 'kill "$_sl" 2>/dev/null; exit 0' USR1
    sleep "$_s" & _sl=$!
    wait "$_sl"
    trap '' USR1
    kill -0 "$_p" 2>/dev/null || exit 0
    _all=$(tree "$_p")
    # shellcheck disable=SC2086
    kill -TERM $_all 2>/dev/null
    _g=0
    while [ "$_g" -lt "$GRACE" ]; do
      _alive=""; for _q in $_all; do kill -0 "$_q" 2>/dev/null && _alive="$_alive $_q"; done
      [ -n "$_alive" ] || exit 3
      sleep 1; _g=$((_g + 1))
    done
    # shellcheck disable=SC2086
    kill -KILL $_all 2>/dev/null
    exit 3
  ) &
  _w=$!
  wait "$_p"; _rc=$?
  kill -USR1 "$_w" 2>/dev/null
  wait "$_w"; _wr=$?
  [ "$_wr" = 3 ] && return 124
  return "$_rc"
}
# timeouts_ok: each SPIKE1_*_TIMEOUT and the grace are whole seconds (they go into the plist).
timeouts_ok() {
  for _v in "$START_TIMEOUT" "$HELLO_TIMEOUT" "$STOP_TIMEOUT" "$GRACE"; do
    case $_v in ''|*[!0-9]*) die 64 "a SPIKE1_*_TIMEOUT or SPIKE1_KILL_GRACE is not whole seconds: $_v" ;; esac
  done
}

# --- the daemon side (runs as _boldsvc under launchd) --------------------------------------------------------------
daemon() {
  vm=$1; profile=spike-$vm; id=${SPIKE1_RUN_ID:-boot-$(date +%s)}; trigger=${SPIKE1_TRIGGER:-boot}
  mkdir -p "$DATA/logs" "$TMPDIR"
  log=$DATA/logs/$id
  # A run's plist (--delay) stays until clean, so launchd starts it again at each boot: the run id is claimed in
  # $DATA/claims before the run starts, and a claimed id never runs again, also when a reboot cut the run short
  # before its result line (a boot run has a new id each time). A claim that cannot be written stops the run.
  if [ "$trigger" != boot ]; then
    _claims=$DATA/claims
    if [ -f "$_claims" ] && grep -qx "$id" "$_claims"; then
      if [ -f "$RESULTS" ] && grep -q "\"run_id\":\"$id\"" "$RESULTS"; then
        echo "$id: already recorded; not run again (clean removes this plist)"
      else
        echo "$id: an earlier start claimed it and left no result (cut short by a reboot?); not run again"
      fi
      return 0
    fi
    { printf '%s\n' "$id" >> "$_claims" && grep -qx "$id" "$_claims"; } ||
      { echo "$id: cannot claim it in $_claims; not run" >&2; return 1; }
  fi
  if [ "${SPIKE1_DELAY:-0}" -gt 0 ]; then sleep "$SPIKE1_DELAY"; fi
  t0=$(date +%s); up0=$(uptime_s); con0=$(console_user); oth0=$(others_logged_in)
  macos="$(sw_vers -productVersion 2>/dev/null) ($(sw_vers -buildVersion 2>/dev/null))"
  v_colima=$(firstline colima version); v_lima=$(firstline limactl --version); v_docker=$(firstline docker --version)
  v_qemu=null
  if [ "$vm" = qemu ]; then v_qemu="\"$(jstr "$(firstline qemu-system-aarch64 --version)")\""; fi
  fv=$(fdesetup status 2>/dev/null | sed -n '1p'); [ -n "$fv" ] || fv=unknown
  if defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser >/dev/null 2>&1; then al=true; else al=false; fi

  start_rc=null; start_s=null; hello_rc=null; hello_s=null; stop_rc=null; ready_s=null; err=""; sock=""
  with_timeout "$START_TIMEOUT" colima start --profile "$profile" --vm-type "$vm" --runtime docker \
    --cpu 2 --memory 2 --disk 20 > "$log.start.log" 2>&1
  start_rc=$?; t1=$(date +%s); start_s=$((t1 - t0))
  if [ "$start_rc" = 0 ]; then
    sock=$(colima status --profile "$profile" --json 2>/dev/null | sed -n 's/.*"docker_socket" *: *"\([^"]*\)".*/\1/p')
    [ -n "$sock" ] || sock=unix://$COLIMA_HOME/$profile/docker.sock
    export DOCKER_HOST="$sock"
    with_timeout "$HELLO_TIMEOUT" docker run --rm hello-world > "$log.hello.log" 2>&1
    hello_rc=$?; t2=$(date +%s); hello_s=$((t2 - t1))
    if [ "$hello_rc" = 0 ]; then ready_s=$((t2 - t0)); else err="hello-world: $(tail -n 5 "$log.hello.log")"; fi
  else
    ha=$LIMA_HOME/colima-$profile/ha.stderr.log
    hae=""
    [ -f "$ha" ] && hae=$(grep -E '"level":"(error|fatal)"' "$ha" | tail -n 3)
    err="colima start: $(tail -n 8 "$log.start.log") | lima: $hae"
  fi
  up1=$(uptime_s); con1=$(console_user); oth1=$(others_logged_in)
  # Stop the VM: a reboot with a running VM can leave it broken (colima #1170).
  with_timeout "$STOP_TIMEOUT" colima stop --profile "$profile" > "$log.stop.log" 2>&1
  stop_rc=$?
  err=$(jstr "$err" 1500)
  printf '{"spike":"spike1","run_id":"%s","trigger":"%s","ts":"%s","vm_type":"%s","profile":"%s","macos":"%s","arch":"%s","colima":"%s","lima":"%s","docker":"%s","qemu":%s,"user":"%s","uid":%s,"console_user_start":"%s","logged_in_start":%s,"console_user_end":"%s","logged_in_end":%s,"filevault":"%s","autologin":%s,"uptime_s_start":%s,"uptime_s_end":%s,"start_exit":%s,"start_s":%s,"hello_exit":%s,"hello_s":%s,"stop_exit":%s,"ready_s":%s,"docker_host":"%s","error":"%s","logs":"%s"}\n' \
    "$(jstr "$id")" "$trigger" "$(date -u +%FT%TZ)" "$vm" "$profile" "$(jstr "$macos")" "$(uname -m)" \
    "$(jstr "$v_colima")" "$(jstr "$v_lima")" "$(jstr "$v_docker")" "$v_qemu" "$(/usr/bin/id -un)" "$(/usr/bin/id -u)" \
    "$(jstr "$con0")" "$(logged_in "$con0" "$oth0")" "$(jstr "$con1")" "$(logged_in "$con1" "$oth1")" "$(jstr "$fv")" "$al" \
    "$up0" "$up1" "$start_rc" "$start_s" "$hello_rc" "$hello_s" "$stop_rc" "$ready_s" "$(jstr "$sock")" "$err" \
    "$(jstr "$log.*.log")" >> "$RESULTS"
}

# --- the person's side (root) --------------------------------------------------------------------------------------
need_root() { [ "$(/usr/bin/id -u)" = 0 ] || die 77 "run it with sudo (it installs a LaunchDaemon as root)."; }

# as_svc CMD...: CMD as _boldsvc with a clean environment (HOME, the spike's Colima and Lima homes, TPATH). Every
# third-party tool runs this way, never as root.
as_svc() {
  sudo -u "$SVC" env -i HOME="$DATA" COLIMA_HOME="$DATA/.colima" LIMA_HOME="$DATA/.colima/_lima" \
    TMPDIR="$DATA/tmp" PATH="${TPATH:-$SYSPATH}" "$@"
}
# svc_read FILE: FILE's first MiB, read as _boldsvc, only when it is a plain file (not a link, fifo or device), and at
# most 10 s (a fifo or a slow read cannot hang root).
svc_read() {
  with_timeout 10 sudo -u "$SVC" env -i PATH="$SYSPATH" /bin/sh -c \
    '[ -f "$1" ] && [ ! -L "$1" ] && exec head -c 1048576 "$1"' _ "$1"
}
# results: the spike's result lines only (one JSON object each).
results() { svc_read "$RESULTS" | grep '^{"spike":"spike1",' ; }

# tools VM: set TPATH (the daemon's PATH) and check that _boldsvc can run each tool; print the install step if missing.
tools() {
  _need="colima limactl docker"; [ "$1" = qemu ] && _need="$_need qemu-system-aarch64"
  _miss=""; TPATH=""
  for _n in $_need; do
    if _p=$(find_tool "$_n"); then
      _d=$(dirname "$_p")
      case ":$TPATH:" in *":$_d:"*) ;; *) TPATH="${TPATH:+$TPATH:}$_d" ;; esac
    else
      _miss="$_miss $_n"
    fi
  done
  if [ -n "$_miss" ]; then
    echo "$me: missing:$_miss. Install them as yourself (not with sudo), then run this again:" >&2
    echo "  brew install colima lima docker$([ "$1" = qemu ] && echo ' qemu')" >&2
    exit 69
  fi
  TPATH="$TPATH:$SYSPATH"
  _v=""
  for _n in colima limactl docker; do
    _a=--version; [ "$_n" = colima ] && _a=version
    _o=$(as_svc "$_n" "$_a" 2>&1) || die 69 "$SVC cannot run $_n from $TPATH (check the permissions of its folder)."
    _v="$_v${_v:+; }$(printf '%s\n' "$_o" | sed -n '1p')"
  done
  echo "tools (as $SVC): $_v"
}

# setup: the spike dir and its logs dir (root's), the script's copy (root's, so the plist runs a file _boldsvc cannot
# change), the data dir (_boldsvc's). Every step is checked.
setup() {
  for _p in "$SPIKE" "$SPIKE/bin" "$LOGS" "$DATA"; do [ -L "$_p" ] && die 1 "$_p is a symlink; run clean, then look at it."; done
  _g=$(id -gn "$SVC") || die 1 "no primary group for $SVC"
  install -d -o root -g wheel -m 0755 "$SPIKE" "$SPIKE/bin" "$LOGS" || die 1 "cannot make $SPIKE"
  install -o root -g wheel -m 0755 "$SELF" "$SPIKE/bin/$me" || die 1 "cannot copy the script to $SPIKE/bin"
  # launchd opens the daemon's log; the file is _boldsvc's so it can write, the dir root's so it cannot swap it
  [ -L "$LOGS/daemon.log" ] && die 1 "$LOGS/daemon.log is a symlink"
  [ -e "$LOGS/daemon.log" ] || install -o "$SVC" -g "$_g" -m 0644 /dev/null "$LOGS/daemon.log" || die 1 "cannot make $LOGS/daemon.log"
  install -d -o "$SVC" -g "$_g" -m 0755 "$DATA" || die 1 "cannot make $DATA"
  sudo -u "$SVC" mkdir -p "$DATA/.colima/_lima" "$DATA/tmp" "$DATA/logs" || die 1 "$SVC cannot make its dirs in $DATA"
  sudo -u "$SVC" sh -c '[ -e "$1" ] || : > "$1"' _ "$RESULTS" || die 1 "$SVC cannot make $RESULTS"
}

# write_plist VM TRIGGER RUN_ID DELAY: written, linted, root:wheel 0644, then checked where it lies.
write_plist() {
  _g=$(id -gn "$SVC") || die 1 "no primary group for $SVC"
  rm -f "$PLIST.tmp"
  cat > "$PLIST.tmp" <<PLIST || die 1 "cannot write $PLIST.tmp"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>UserName</key><string>$SVC</string>
  <key>GroupName</key><string>$_g</string>
  <key>ProgramArguments</key>
  <array><string>/bin/sh</string><string>$SPIKE/bin/$me</string><string>_daemon</string><string>$1</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>$DATA</string>
    <key>USER</key><string>$SVC</string>
    <key>LOGNAME</key><string>$SVC</string>
    <key>COLIMA_HOME</key><string>$DATA/.colima</string>
    <key>LIMA_HOME</key><string>$DATA/.colima/_lima</string>
    <key>TMPDIR</key><string>$DATA/tmp</string>
    <key>PATH</key><string>$TPATH</string>
    <key>SPIKE1_TRIGGER</key><string>$2</string>
    <key>SPIKE1_RUN_ID</key><string>$3</string>
    <key>SPIKE1_DELAY</key><string>$4</string>
    <key>SPIKE1_START_TIMEOUT</key><string>$START_TIMEOUT</string>
    <key>SPIKE1_HELLO_TIMEOUT</key><string>$HELLO_TIMEOUT</string>
    <key>SPIKE1_STOP_TIMEOUT</key><string>$STOP_TIMEOUT</string>
    <key>SPIKE1_KILL_GRACE</key><string>$GRACE</string>
  </dict>
  <key>WorkingDirectory</key><string>$DATA</string>
  <key>StandardOutPath</key><string>$LOGS/daemon.log</string>
  <key>StandardErrorPath</key><string>$LOGS/daemon.log</string>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
PLIST
  plutil -lint "$PLIST.tmp" >/dev/null || { rm -f "$PLIST.tmp"; die 1 "the plist does not lint"; }
  chown root:wheel "$PLIST.tmp" && chmod 0644 "$PLIST.tmp" && mv -f "$PLIST.tmp" "$PLIST" ||
    { rm -f "$PLIST.tmp"; die 1 "cannot install $PLIST"; }
  [ ! -L "$PLIST" ] && [ "$(stat -f '%u %Lp' "$PLIST")" = "0 644" ] && plutil -lint "$PLIST" >/dev/null &&
    [ "$(plutil -extract Label raw "$PLIST" 2>/dev/null)" = "$LABEL" ] || die 1 "$PLIST is not the plist just written"
}
# loaded: 0 when launchd has the job, 1 when it has none (launchctl's 113), 2 when launchctl answers otherwise.
loaded() {
  launchctl print "system/$LABEL" >/dev/null 2>&1; _lr=$?
  case $_lr in 0) return 0 ;; 113) return 1 ;; *) return 2 ;; esac
}
# unload: bootout, then wait up to 30 s until launchd has no such job. 1 when it is still loaded.
unload() {
  loaded; [ $? = 1 ] && return 0
  launchctl bootout "system/$LABEL" >/dev/null 2>&1
  _i=0
  while [ "$_i" -lt 30 ]; do loaded; [ $? = 1 ] && return 0; sleep 1; _i=$((_i + 1)); done
  echo "$me: $LABEL is still loaded after bootout" >&2
  return 1
}

cmd_run() {
  vm=$1; delay=$2
  setup; tools "$vm"
  id=run-$vm-$(date +%Y%m%dT%H%M%S)
  unload || die 1 "cannot unload the earlier $LABEL; run clean"
  write_plist "$vm" run "$id" "$delay"
  launchctl bootstrap system "$PLIST" || die 1 "launchctl bootstrap system $PLIST failed"
  echo "loaded $LABEL as $SVC: colima start --vm-type $vm (run id $id)"
  if [ "$delay" -gt 0 ]; then
    echo "The daemon starts in $delay s. Log out now (Apple menu > Log Out) and stay at the login window."
    echo "Log in again after $((delay / 60 + 15)) min, then: sudo sh $0 report"
    echo "The plist stays in /Library/LaunchDaemons until: sudo sh $0 clean (at a boot it sees its run id and stops)"
    return 0
  fi
  _limit=$((START_TIMEOUT + HELLO_TIMEOUT + STOP_TIMEOUT + 3 * GRACE + 120)); _t=0
  while ! results | grep -q "\"run_id\":\"$id\""; do
    [ "$_t" -ge "$_limit" ] && { echo "$me: no result after $_limit s. The daemon stays loaded: see $DATA/logs and $LOGS, then run clean." >&2; exit 1; }
    sleep 10; _t=$((_t + 10)); [ $((_t % 60)) = 0 ] && echo "waiting ($_t s)"
  done
  _line=$(results | grep "\"run_id\":\"$id\"")
  printf '%s\n' "$_line"
  unload || die 1 "the result is above, but $LABEL did not unload: run clean"
  rm -f "$PLIST" || die 1 "cannot remove $PLIST"
  echo "unloaded $LABEL and removed its plist. The VM is stopped, not deleted (clean deletes it)."
  printf '%s\n' "$_line" | grep -q '"hello_exit":0,' || exit 1
}

cmd_arm() {
  vm=$1
  setup; tools "$vm"
  unload || die 1 "cannot unload the earlier $LABEL; run clean"
  write_plist "$vm" boot "" 0
  echo "armed: $PLIST runs at the next boot as $SVC (colima start --vm-type $vm), with no login needed."
  echo "It is not loaded now. It runs at each boot until: sudo sh $0 clean"
  echo "Reboot, stay at the login window at least 5 min, log in, then: sudo sh $0 report"
}

cmd_report() {
  _r=$(results)
  if [ -n "$_r" ]; then
    printf '%s\n' "$_r"
    if _jq=$(find_tool jq); then
      echo "--- summary"
      printf '%s\n' "$_r" | as_svc "$_jq" -r '[.run_id, .vm_type, .user, "console=" + .console_user_start,
              "logged_in=" + (.logged_in_start|tostring) + "/" + (.logged_in_end|tostring),
              "start=" + (.start_exit|tostring), "hello=" + (.hello_exit|tostring), "ready_s=" + (.ready_s|tostring),
              "uptime_s_end=" + (.uptime_s_end|tostring)] | join("  ")'
    fi
  else
    echo "no results in $RESULTS"
  fi
  echo "--- daemon"
  if [ -f "$PLIST" ]; then echo "plist: $PLIST (runs at each boot until clean)"; else echo "plist: none"; fi
  loaded; _l=$?
  case $_l in
    0) launchctl print "system/$LABEL" | grep -E '^[[:space:]]*(state|last exit code|runs) ' | sed 's/^[[:space:]]*/loaded: /' ;;
    1) echo "loaded: no" ;;
    *) echo "loaded: unknown (launchctl print failed)" ;;
  esac
  echo "--- spike processes as $SVC"
  pgrep -u "$SVC" -fl 'colima|limactl|qemu-system|spike1-linux-vm' || echo "none"
}

# clean: each step checked; anything that failed or is left is named, and the exit is 1.
# A link in place of a spike dir, or a daemon that may still run, stops it before anything is removed. A failed
# colima delete keeps _boldsvc's files (the profile's state, so the delete can be run again).
cmd_clean() {
  _bad=""
  for _p in "$SPIKE" "$SPIKE/bin" "$LOGS" "$DATA" "$DATA/.colima" "$DATA/.colima/_lima"; do
    [ -L "$_p" ] && _bad="$_bad $_p"
  done
  [ -n "$_bad" ] && { echo "clean: NOT done: a link in place of a spike dir:$_bad. Nothing was removed; look at each." >&2; return 1; }
  unload || { echo "clean: NOT done: $LABEL may still be running (bootout failed). Nothing was removed; run clean again." >&2; return 1; }
  rm -f "$PLIST" "$PLIST.tmp" || _bad="$_bad plist"
  if [ -d "$DATA" ]; then
    TPATH=""
    if _cp=$(find_tool colima); then TPATH="$(dirname "$_cp")"; _lp=$(find_tool limactl) && TPATH="$TPATH:$(dirname "$_lp")"; TPATH="$TPATH:$SYSPATH"; fi
    for _p in vz qemu; do
      if [ -d "$DATA/.colima/spike-$_p" ] || [ -d "$DATA/.colima/_lima/colima-spike-$_p" ]; then
        if [ -n "$TPATH" ] && as_svc colima delete --profile "spike-$_p" --force; then :; else
          echo "$me: colima delete --profile spike-$_p failed" >&2; _bad="$_bad colima-spike-$_p"
        fi
      fi
    done
    # _boldsvc's files go as _boldsvc (a link in its tree reaches nothing of root's), and only once both profiles
    # are deleted: a profile whose delete failed keeps its state for the next clean.
    case $_bad in
      *colima-spike-*) echo "$me: $DATA is kept (a colima delete failed)" >&2 ;;
      *) sudo -u "$SVC" find "$DATA" -mindepth 1 -delete 2>/dev/null || _bad="$_bad data-files" ;;
    esac
  fi
  if [ -d "$SPIKE" ]; then
    rmdir "$DATA" 2>/dev/null
    rm -f "$LOGS/daemon.log" "$SPIKE/bin/$me" 2>/dev/null
    rmdir "$LOGS" "$SPIKE/bin" "$SPIKE" 2>/dev/null
    [ -e "$SPIKE" ] && { echo "$me: left in $SPIKE:" >&2; ls -la "$SPIKE" >&2; _bad="$_bad $SPIKE"; }
  fi
  [ -e "$PLIST" ] && _bad="$_bad $PLIST"
  # pgrep: 0 found, 1 none, anything else is no answer (a failed process list is not "nothing left").
  _left=$(pgrep -u "$SVC" -fl 'colima|limactl|qemu-system|spike1-linux-vm'); _pr=$?
  case $_pr in
    0) echo "still running as $SVC (not signalled):"; echo "$_left"; _bad="$_bad processes" ;;
    1) ;;
    *) echo "$me: pgrep failed (exit $_pr): the spike processes are not known" >&2; _bad="$_bad process-list" ;;
  esac
  if [ -n "$_bad" ]; then
    echo "clean: NOT done:$_bad. No account was changed. Look at each, then run clean again." >&2
    return 1
  fi
  echo "clean: $LABEL unloaded and gone, $PLIST and $SPIKE removed, no spike process left. No account was changed."
}

# --- main ---------------------------------------------------------------------------------------------------------
mode=${1:-}; [ $# -gt 0 ] && shift
case $mode in
  -h|--help) usage; exit 0 ;;
  _daemon) [ $# = 1 ] || exit 64; daemon "$1"; exit $? ;;
  run|arm-reboot)
    case ${1:-} in vz|qemu) vm=$1; shift ;; *) die 64 "$mode needs vz or qemu (see --help)" ;; esac
    delay=0
    if [ "$mode" = run ] && [ "${1:-}" = --delay ]; then
      case ${2:-} in ''|*[!0-9]*) die 64 "--delay needs seconds" ;; esac
      delay=$2; shift 2
    fi
    [ $# = 0 ] || die 64 "unexpected: $*" ;;
  report|clean) [ $# = 0 ] || die 64 "unexpected: $*" ;;
  *) usage >&2; exit 64 ;;
esac
# root first (77), then _boldsvc (69): a run as yourself never reaches anything else.
need_root
svc_uid=$(/usr/bin/id -u "$SVC" 2>/dev/null) || svc_uid=""
timeouts_ok
# _boldsvc cannot read the person's home, so the tools run from / (the script's own path is resolved first).
SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
[ -n "$svc_uid" ] || die 69 "the $SVC account does not exist (install BoldOS first). This script never makes an account."
cd / || exit 1
case $mode in
  run) cmd_run "$vm" "$delay" ;;
  arm-reboot) cmd_arm "$vm" ;;
  report) cmd_report ;;
  clean) cmd_clean ;;
esac
