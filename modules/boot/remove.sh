#!/bin/sh
# boot: remove. Restores autorestart. Turns Remote Login off ONLY if it was off before apply and BoldOS manages it.
# Before it acts it logs one plain line of what it turns off (an Opsek audit lesson, docs/history/prior-art/opsek.md).
# Usage: remove.sh [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
need_root
state=$(mod_state boot)
prior="$state/prior"
[ -r "$prior" ] || { log "boot: nothing saved under $state, nothing to restore"; exit 0; }
get() { awk -v k="$1" '$1==k {print $2; exit}' "$prior"; }
rc=0
ar=$(get autorestart); scope=$(get scope)
# With the preference `remote-login` = unmanaged, Remote Login is the owner's: whatever was saved, it stays as it is.
if [ "$(pref_get remote-login)" = unmanaged ]; then ssh_was=""; ssh_loaded=""
else ssh_was=$(get sshd_enabled); ssh_loaded=$(get sshd_loaded); fi

# One line, the owner's choices from before BoldOS: "boot: this turns off: SSH to this Mac, ..."
off=""
[ "$ssh_was" = disabled ] && [ "$(sshd_enabled_state)" = enabled ] && off="SSH to this Mac (open sessions can end)"
[ -n "$ar" ] && [ -n "$scope" ] && [ "$ar" = 0 ] && off="${off:+$off, }restart after power loss"
[ -n "$off" ] && log "boot: this turns off: $off, as before BoldOS"

if [ "$ssh_was" = disabled ] && [ "$(sshd_enabled_state)" = enabled ]; then
  if [ "$DRY_RUN" = 1 ]; then log "boot: would run launchctl disable system/$sshd_label"
  else launchctl disable "system/$sshd_label" || rc=1; log "boot: sshd disabled again (it was off before apply)"; fi
else log "boot: Remote Login left as it is"; fi
if [ "$ssh_loaded" = no ] && [ "$(sshd_loaded_state)" = yes ]; then
  if [ "$DRY_RUN" = 1 ]; then log "boot: would run launchctl bootout system/$sshd_label"
  else launchctl bootout "system/$sshd_label" || rc=1; fi
fi

if [ -n "$ar" ] && [ -n "$scope" ]; then
  if [ "$DRY_RUN" = 1 ]; then log "boot: would run pmset $scope autorestart $ar"
  else
    pmset "$scope" autorestart "$ar" || rc=1
    if [ "$(pmset_ac_value autorestart)" = "$ar" ]; then log "boot: autorestart restored to $ar"; else log "boot: autorestart does not read back $ar"; rc=1; fi
  fi
fi
# "$state/filevault": a record that older releases made.
if [ "$DRY_RUN" = 0 ] && [ "$rc" = 0 ]; then rm -f "$prior" "$state/filevault"; rmdir "$state" 2>/dev/null; fi
exit $rc
