#!/bin/sh
# autologin: verify. autoLoginUser, and after a boot a real owner (Aqua) session: the owner of the console.
# Facts only, red only when they contradict the decision: decisions.json may carry `autologin` (on or off).
# Nothing in BoldOS v0.1 needs a login. No root needed.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"

user=$(defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser 2>/dev/null || true)
if [ -n "$user" ]; then set=set; else set=none; fi
want=$(decision_get autologin)
case "$want" in
  on)  emit_eq autologin auto_login_user set "$set" "defaults read com.apple.loginwindow autoLoginUser. Set it in System Settings > Users & Groups; BoldOS does not." ;;
  off) emit_eq autologin auto_login_user none "$set" "defaults read com.apple.loginwindow autoLoginUser. Clear it in System Settings > Users & Groups; BoldOS does not." ;;
  *)   emit_info autologin auto_login_user "$set" "no decision recorded; reported only" ;;
esac

# The console file belongs to the logged-in user; at the login window it belongs to root.
con=$(stat -f %Su "${BOLD_TEST_CONSOLE:-/dev/console}" 2>/dev/null || echo unknown)
case "$con" in root|loginwindow|unknown) sess="login window" ;; *) sess=session ;; esac
if [ "$want" = on ] && [ "$set" = set ]; then
  # Right after a boot the login window shows for a short time: the survival re-check waits for it.
  if [ "$sess" = session ] && [ "$con" = "$user" ]; then
    emit autologin owner_session session session 1 "the console belongs to the auto-login user"
  else
    emit autologin owner_session session "$sess" 0 "auto-login is on but the console is not the auto-login user's session (yet)"
  fi
else
  emit_info autologin owner_session "$sess" "the console owner after boot; nothing in v0.1 needs a login"
fi

# The owner's own Mac: auto-login is never asked there (docs/parts/profiles.md, "The personal preset").
if [ "$PRESET" = personal ]; then
  emit_info autologin personal_note "not asked" "the personal preset never asks for auto-login: BoldOS's own jobs start at boot as LaunchDaemons; an app's login-session row starts when you log in"
fi

case "$(fdesetup status 2>&1 | head -1)" in
  *"is On"*|*"in progress"*) emit_info autologin filevault_note "FileVault on" "macOS does not auto-login with FileVault on: the pre-boot unlock comes first" ;;
esac
finish
