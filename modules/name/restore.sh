#!/bin/sh
# name: restore. Puts LocalHostName back to the snapshot (the verify lines before a change), not to the value
# from before BoldOS: a failed repair of a module applied earlier must not move the box to a state it never held.
# Usage: restore.sh --preset P --snapshot <file> [--state <file>]     (root)
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
snap=""
bad=0
args=""
while [ $# -gt 0 ]; do
  case "$1" in
    --snapshot) [ $# -ge 2 ] || die "--snapshot needs a file"; snap=$2; shift 2 ;;
    --state) [ $# -ge 2 ] || die "--state needs a file"; shift 2 ;;
    *) args="$args $1"; shift ;;
  esac
done
# shellcheck disable=SC2086
parse_args $args
need_root
[ -r "$snap" ] || die "name: cannot read the snapshot $snap"
old=$(sed -n 's/.*"check":"local_hostname".*"got":"\([^"]*\)".*/\1/p' "$snap" | head -1)
[ -n "$old" ] || die "name: the snapshot has no local_hostname line"
[ "$old" = unset ] && old=""
# The chosen name goes back too, or a later apply sets the name that was rolled back. Shared never writes it.
want="$(mod_state name)/want"
if [ "$PRESET" != shared ] && [ -e "$want" ]; then
  was=$(sed -n 's/.*"check":"local_hostname".*"want":"\([^"]*\)".*/\1/p' "$snap" | head -1)
  case "$was" in
    ''|info) rm -f "$want" ;;   # no name was chosen
    *) printf '%s\n' "$was" > "$want" ;;
  esac || { log "name: cannot put the chosen name back"; bad=1; }
fi
cur=$(scutil --get LocalHostName 2>/dev/null || true)
if [ "$cur" != "$old" ]; then
  scutil --set LocalHostName "$old" || { log "name: scutil --set LocalHostName failed"; exit 1; }
fi
got=$(local_hostname_settles "$old")
[ "$got" = "$old" ] || { log "name: LocalHostName reads '$got', wanted '$old'"; exit 1; }
log "name: LocalHostName back to '${old:-unset}'"
exit $bad
