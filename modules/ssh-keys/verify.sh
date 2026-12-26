#!/bin/sh
# ssh-keys: verify. What sshd reads from its files now, so a macOS upgrade that drops or overrides the file shows.
#   password_login  off: PasswordAuthentication and KbdInteractiveAuthentication are both no
#   key_login       ready: at least one key of the owner can log in
#   drop_in         BoldOS's file: ours, absent or other (restore reads it from the snapshot)
#   match_rules     a Match rule of the owner that still takes a password for some logins
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/../lib/sshd.sh"; . "$here/lib.sh"
parse_args "$@"
emit_eq ssh-keys password_login off "$(login_state)" "sshd -G: PasswordAuthentication and KbdInteractiveAuthentication"
if key_ready; then emit ssh-keys key_login ready ready 1 "$keys key(s) of the owner"
else emit ssh-keys key_login ready no 0 "$why"; fi
emit_info ssh-keys drop_in "$(drop_state)" "$drop"
case "$(sshd_match_rules)" in
  *" pw "*|*" kbd "*) emit_info ssh-keys match_rules some "warn: a Match rule in your sshd settings still takes a password for some logins; BoldOS does not change it" ;;
  *) emit_info ssh-keys match_rules none "no Match rule takes a password" ;;
esac
finish
