#!/bin/sh
# boot: apply. Remote Login on through launchd (not systemsetup; skipped when the owner's preference is unmanaged), autorestart on (server only),
# FileVault state named, never recorded and never changed.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root

state=$(mod_state boot)
plist=/System/Library/LaunchDaemons/ssh.plist
[ "$DRY_RUN" = 1 ] || { mkdir -p "$state" || die "cannot create $state"; printf '%s\n' "$PRESET" > "$BOLD_STATE/preset"; }
log "boot: preset=$PRESET chassis=$(chassis)"
rc=0

# --- prior state, saved once ---
prior="$state/prior"
if [ "$DRY_RUN" = 0 ] && [ ! -e "$prior" ]; then
  {
    printf 'sshd_enabled %s\n' "$(sshd_enabled_state)"
    printf 'sshd_loaded %s\n' "$(sshd_loaded_state)"
    printf 'autorestart %s\n' "$(pmset_ac_value autorestart)"
    printf 'scope %s\n' "$(pmset_scope)"
  } > "$prior" || die "cannot save prior state"
fi

# --- Remote Login: launchctl enable + bootstrap, then read back ---
# The owner's preference `remote-login` = unmanaged (boldos prefs set remote-login unmanaged): leave it alone. BoldOS
# then never turns Remote Login on, and it never turns it off either.
if [ "$(pref_get remote-login)" = unmanaged ]; then
  log "boot: Remote Login is the owner's choice (remote-login unmanaged); not changed"
else
if [ "$(sshd_enabled_state)" != enabled ]; then
  if [ "$DRY_RUN" = 1 ]; then log "boot: would run launchctl enable system/$sshd_label"
  else launchctl enable "system/$sshd_label" || { log "boot: launchctl enable failed"; rc=1; }; fi
else log "boot: sshd already enabled"; fi
if [ "$(sshd_loaded_state)" != yes ]; then
  if [ "$DRY_RUN" = 1 ]; then log "boot: would run launchctl bootstrap system $plist"
  else launchctl bootstrap system "$plist" || { log "boot: launchctl bootstrap failed"; rc=1; }; fi
else log "boot: sshd already loaded"; fi
if [ "$DRY_RUN" = 0 ]; then
  [ "$(sshd_enabled_state)" = enabled ] && [ "$(sshd_loaded_state)" = yes ] || { log "boot: sshd does not read back enabled+loaded"; rc=1; }
fi
fi

# --- restart after power failure: the boot module owns it. Not on shared. On personal the module runs only when the
# owner opted in (allow.boot on), so it sets autorestart as on server. ---
if [ "$PRESET" != shared ]; then
  if pmset_supported autorestart; then
    cur=$(pmset_ac_value autorestart)
    if [ "$cur" = 1 ]; then log "boot: autorestart already 1"
    elif [ "$DRY_RUN" = 1 ]; then log "boot: would run pmset $(pmset_scope) autorestart 1 (now $cur)"
    else
      pmset "$(pmset_scope)" autorestart 1 || { log "boot: pmset autorestart failed"; rc=1; }
      [ "$(pmset_ac_value autorestart)" = 1 ] && log "boot: autorestart $cur -> 1" || { log "boot: autorestart does not read back 1"; rc=1; }
    fi
  else log "boot: skip autorestart (not in pmset -g cap)"; fi
else
  log "boot: shared preset leaves autorestart alone"
fi

# --- FileVault: name it, never change it. The choice is the filevault module's. ---
fv=$(fdesetup status 2>&1 | head -1)
log "boot: $fv"
case "$fv" in
  *"is On"*|*"Encryption in progress"*|*"Decryption in progress"*)
    log "boot: NOTE FileVault is on. After a power cut this Mac stops at the pre-boot unlock screen and no service runs until someone unlocks it (SSH works there only on Apple silicon, macOS 26+). Planned reboots: sudo fdesetup authrestart." ;;
  *"is Off"*)
    log "boot: NOTE FileVault is off. Unattended boot works, but the disk is readable by anyone holding it. BoldOS does not change this." ;;
esac
exit $rc
