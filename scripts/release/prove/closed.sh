# In the VM: waits until no Mes upgrade is open, 6 minutes at most, then says "closed". Only root's own "gone" counts: a refused sudo or a
# missing folder is not "closed". $1: the pause in seconds. J: the journal, for the test.
J=${J:-/Library/Application Support/BoldOS/apps/mes.upgrade-open.json}; i=0
while [ $i -lt 180 ]; do
  # shellcheck disable=SC2016 # the inner shell expands it
  [ "$(sudo -A sh -c 'if [ ! -d "${1%/*}" ]; then echo unknown; elif [ -e "$1" ]; then echo open; else echo gone; fi' x "$J")" = gone ] && { echo closed; exit 0; }
  i=$((i + 1)); sleep "${1:-2}"
done
exit 1
