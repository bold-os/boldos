# In the VM: the automatic modes as on a customer's Mac, but with a check every 2 minutes. $1: apps.auto-upgrade (tier1 or off).
# The lab is the person: it answers the question with y. A release that does not ask ignores it.
# The answer goes after the question: `boldos` drops what was typed before it.
ap() { O=$(mktemp); { i=0; until grep -q 'y/N' "$O" || [ $i -ge 60 ]; do i=$((i+1)); sleep 0.5; done; echo y; sleep 2; } |
  script -q /dev/null sudo -A boldos approval ok "$1" > "$O" 2>&1; tail -1 "$O"; rm -f "$O"; }
for kv in "update.check-minutes 2" "apps.auto-upgrade ${1:-tier1}" "update.auto apply"; do
  # shellcheck disable=SC2086 # two words on purpose
  A=$(sudo -A boldos prefs set $kv 2>&1 | grep -oE '[a-z][a-z0-9-]*_[0-9a-f]{4,8}' | head -1); [ -z "$A" ] || ap "$A" >/dev/null
  # shellcheck disable=SC2086
  sudo -A boldos prefs set $kv 2>&1 | head -1
done
