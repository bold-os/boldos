#!/bin/sh
# ssh-keys: apply. Password logins over SSH off, with one drop-in file. It refuses, and changes nothing, when the owner has no
# key that sshd takes or when the owner's own file wins. It touches no other file, and never authorized_keys.
# launchd starts one sshd for each connection (ssh.plist, inetdCompatibility), so the next login reads the file: nothing
# to restart, and open sessions stay.
# Usage: apply.sh [--preset server|shared|personal] [--dry-run]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/../lib/sshd.sh"; . "$here/lib.sh"
parse_args "$@"
need_root
refuse() { log "ssh-keys: not changed. $*"; [ "$DRY_RUN" = 1 ] && exit 0; exit 1; }

was=$(login_state)
[ "$was" != unknown ] || refuse "sshd does not accept its own settings now; sudo sshd -G says why."
key_ready || refuse "No key can log in: $why. Put your public key there and log in with it once, then run this again."
[ "$was" != off ] || { log "ssh-keys: password login over SSH is off already"; exit 0; }
[ "$(drop_state)" != other ] || refuse "$drop is there and BoldOS did not write it."
if [ "$DRY_RUN" = 1 ]; then
  log "ssh-keys: would write $drop; this turns off: password login over SSH"
  log "ssh-keys: $keys key(s) of the owner can log in. Then log in again with a key, and run the boldos confirm line in that new session. Without it, password login comes back"
  exit 0
fi
put_drop || { rm -f "$drop"; refuse "BoldOS cannot write $drop."; }
now=$(login_state)
if [ "$now" = off ] && key_ready; then log "ssh-keys: this turned off: password login over SSH. $keys key(s) can log in"; exit 0; fi
rm -f "$drop"
[ "$now" != unknown ] || refuse "sshd does not accept its settings with password login off (AuthenticationMethods may ask for a password)."
who=$(sshd_setters)
refuse "sshd reads another value first, from a file that is not BoldOS's: ${who:-/etc/ssh/sshd_config has no Include of sshd_config.d }(BoldOS does not change it)."
