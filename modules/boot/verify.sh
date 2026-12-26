#!/bin/sh
# boot: verify. Reads the real state back: launchd, listener, autorestart, FileVault, session.
# No root needed. Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"

# Remote Login. With the owner's preference `remote-login` = unmanaged, the state is reported as their choice, never red.
if netstat -an -p tcp 2>/dev/null | awk '$6=="LISTEN" && $4 ~ /[.:]22$/ {f=1} END{exit !f}'; then l22=listening; else l22="not listening"; fi
if [ "$(pref_get remote-login)" = unmanaged ]; then
  mine="your choice: remote-login unmanaged, so BoldOS does not manage Remote Login"
  emit_info boot sshd_enabled "$(sshd_enabled_state)" "$mine"
  emit_info boot sshd_loaded "$(sshd_loaded_state)" "$mine"
  emit_info boot port22_listening "$l22" "$mine"
else
  emit_eq boot sshd_enabled enabled "$(sshd_enabled_state)" "launchctl print-disabled system"
  emit_eq boot sshd_loaded yes "$(sshd_loaded_state)" "launchctl print system/$sshd_label"
  # Port 22 listening on any address (netstat reads without root).
  if [ "$l22" = listening ]; then
    emit boot port22_listening listening listening 1 "netstat -an"
  else
    emit boot port22_listening listening "not listening" 0 "no TCP LISTEN on :22"
  fi
fi

# Restart after power failure. A real power cut is not tested here: this reads the setting only.
if [ "$PRESET" != shared ]; then
  if pmset_supported autorestart; then
    emit_eq boot autorestart 1 "$(pmset_ac_value autorestart)" "setting only; a real power cut is not tested"
  else
    emit boot autorestart 1 "n/a" 1 "skipped: not in pmset -g cap on this Mac"
  fi
else
  emit boot autorestart "unmanaged" "$(pmset_ac_value autorestart)" 1 "shared preset does not manage autorestart"
fi

# FileVault: a fact and its trade-off, never red. The filevault module checks it against the owner's choice.
fv=$(fdesetup status 2>&1 | head -1)
emit_info boot filevault "$fv" "your choice; boldos verify filevault checks it"
case "$fv" in
  *"is On"*) emit boot filevault_tradeoff info "FileVault on" 1 "after a power cut the Mac waits at pre-boot unlock; use fdesetup authrestart for planned reboots" ;;
  *) emit boot filevault_tradeoff info "FileVault off" 1 "unattended boot works; the disk is not encrypted at rest" ;;
esac

# Session and uptime: information, never a failure. After a reboot with no login the console
# owner is root (the login window), which is the state the survival report wants to see.
con=$(stat -f %Su /dev/console 2>/dev/null || echo unknown)
case "$con" in root|loginwindow) sess="no GUI session (login window)" ;; *) sess="GUI session for $con" ;; esac
emit boot console_user info "$con" 1 "$sess"
up=$(( $(date +%s) - $(boot_sec) ))
emit boot uptime_s info "$up" 1 "boot at $(boot_sec) epoch seconds"

# BoldOS's own LaunchDaemons (except the transient survival one-shot) must be loaded.
bad=""; n=0
for p in /Library/LaunchDaemons/$BOLD_NAMESPACE.*.plist; do
  [ -e "$p" ] || continue
  lbl=$(basename "$p" .plist)
  [ "$lbl" = "$BOLD_NAMESPACE.survive-post" ] && continue
  n=$((n + 1))
  launchctl print "system/$lbl" >/dev/null 2>&1 || bad="$bad $lbl"
done
if [ -z "$bad" ]; then emit boot boldos_daemons loaded "loaded" 1 "$n BoldOS LaunchDaemon(s) installed"
else emit boot boldos_daemons loaded "not loaded:$bad" 0 "launchctl print system/<label> failed"; fi
finish
