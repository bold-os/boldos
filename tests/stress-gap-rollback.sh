#!/bin/sh
# tests/stress-gap-rollback.sh: tests/stress/gap-rollback.sh against a fake BoldOS (its real run needs a test Mac).
# The fakes model the parts it reads: a helperd that goes on with the switch unless it is frozen, and a dead-man that
# fires at its deadline. One good rollback passes; a lost service, a dead-man that never fires and a switch that ends
# before the freeze must not. In the third, the frozen helperd must be let go.
# shellcheck disable=SC2154,SC2319  # root and tmp are lib.sh's; `$?` is the condition's own result
set -u
. "$(dirname "$0")/lib.sh"
script="$root/tests/stress/gap-rollback.sh"

BOLD_STRESS_DEDICATED='' sh "$script" >/dev/null 2>&1; [ $? = 2 ]; expect "it refuses without BOLD_STRESS_DEDICATED" $?

# new_box <mode>: a fresh fake Mac in $box. Modes: good, lost (a service stays down), nofire, fast (no gap to hold).
new_box() {
  box="$tmp/$1"; bin="$box/bin"; mode=$1
  l="$box/Library/BoldOS"; u="$box/Library/Application Support/BoldOS/update"
  mkdir -p "$bin" "$l/releases/0.1.1" "$l/releases/0.1.2" "$l/anchor" "$l/bin" "$u/journal" "$u/deadman/t1" "$box/var/boldos/sup"
  ln -s releases/0.1.1 "$l/current"; ln -s releases/0.1.0 "$l/previous"
  echo "$mode" > "$box/mode"; echo "web hub" > "$box/up"
  (sleep 300 & echo $! > "$box/pid"); echo 0.1.1 > "$box/runs"
  # Every fake finds its box from its own path.
  mk launchctl 'B=$(cd "$(dirname "$0")/.." && pwd)
case "$2" in
  system/co.boldos.helperd) printf "\tpid = %s\n" "$(cat "$B/pid")" ;;
  system/co.boldos.deadman.update) [ -e "$B/armed" ] ;;
  *) exit 113 ;;
esac'
  mk lsof 'B=$(cd "$(dirname "$0")/.." && pwd); echo "n$B/Library/BoldOS/releases/$(cat "$B/runs")/bin/bold-helperd"'
  mk boldos 'B=$(cd "$(dirname "$0")/.." && pwd); L="$B/Library/BoldOS"; U="$B/Library/Application Support/BoldOS/update"; J="$U/journal/1-t1.jsonl"
step() { echo "{\"v\":1,\"txn\":\"t1\",\"step\":\"$1\",\"state\":\"$2\",\"module\":null,\"detail\":${3:-null}}" >> "$J"; }
case "$1 $2" in
  "verify --json") echo "{\"module\":\"a\",\"check\":\"c\",\"ok\":false}" ;;
  "update --json") if [ -e "$J" ]; then echo "{\"data\":{\"v\":1,\"txn\":null,\"last\":{\"to\":\"0.1.2\"}}}"; else echo "{\"data\":{\"v\":1,\"txn\":null}}"; fi ;;
  "update apply")
    m=$(cat "$B/mode"); p=$(cat "$B/pid")
    echo $(( $(date +%s) + 600 )) > "$U/deadman/t1/deadline"; : > "$B/armed"
    step switch begin; ln -sfn releases/0.1.2 "$L/current"; ln -sfn releases/0.1.1 "$L/previous"
    if [ "$m" = fast ]; then step restarts begin; sleep 300 & echo $! > "$B/pid"; kill "$p"; step health-1 ok; exit 0; fi
    echo "" > "$B/up"; step restarts begin
    while [ "$(date +%s)" -lt "$(cat "$U/deadman/t1/deadline")" ] || [ "$m" = nofire ]; do
      [ -d "$U" ] || exit 0; sleep 0.2; done
    case "$(ps -o state= -p "$p")" in T*) ;; *) exit 1 ;; esac
    ln -sfn releases/0.1.1 "$L/current"; ln -sfn releases/0.1.0 "$L/previous"; echo 0.1.2 >> "$L/anchor/bad-versions"
    kill -KILL "$p"; sleep 300 & echo $! > "$B/pid"
    step rollback begin "{\"by\":\"deadman\"}"; [ "$m" = lost ] && echo web > "$B/up" || echo "web hub" > "$B/up"
    step end rolled_back; rm -rf "$U/deadman/t1" "$B/armed" ;;
esac'
  printf '#!/bin/sh\nB=$(cd "$(dirname "$0")/../../.." && pwd); set -- $(cat "$B/up")\nprintf "{\\"children\\":["; c=""; for i; do printf "%%s{\\"id\\":\\"%%s\\",\\"state\\":\\"running\\"}" "$c" "$i"; c=,; done; echo "]}"\n' > "$l/bin/bold-sup"
  chmod +x "$l/bin/bold-sup"
}
# run <mode>: its output in $box/said, its exit code in $box/rc. The four run side by side.
run() {
  new_box "$1"
  BOLD_STRESS_DEDICATED=yes GAP_FAKE="$box" GAP_OUT="$box/out" GAP_LIMIT=8 GAP_SETTLE=2 GAP_START=30 sh "$script" --now > "$box/said" 2>&1
  echo $? > "$box/rc"
  ps -o state= -p "$(cat "$box/pid")" > "$box/ps"
  kill -KILL "$(cat "$box/pid")" 2>/dev/null; rm -rf "$box/Library"
}
for m in good lost nofire fast; do run "$m" & done
wait
# is <mode> <exit code> <text>
is() { [ "$(cat "$tmp/$1/rc")" = "$2" ] && grep -qF "$3" "$tmp/$1/said"; }
is good 0 "all passed"; expect "a whole rollback passes" $?
is lost 1 "FAIL  every service that ran before is up: bold/hub"; expect "a service that stays down fails" $?
is nofire 1 "FAIL  the journal ends"; expect "a dead-man that never fires fails" $?
is nofire 1 "goes on" && ! grep -q T "$tmp/nofire/ps" && [ -s "$tmp/nofire/ps" ]; expect "then the frozen helperd runs again" $?
is fast 2 "missed the gap"; expect "a missed gap proves nothing (exit 2)" $?
[ "$fails" = 0 ] || for m in good lost nofire fast; do echo "== $m"; cat "$tmp/$m/said"; done
summary
