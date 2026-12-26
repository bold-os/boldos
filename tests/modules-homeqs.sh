#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the home, qs and tokens modules. Every command is a fake on PATH (curl, docker, tart, defaults, ps, sqlite3) and
# every path is under a temp directory: nothing real runs, nothing needs root, nothing leaves the machine.
# The centre of qs is a negative control for "never read user data": fixtures that stand for a Screen Time or
# knowledgeC database, a chat database, a Health export and an ActivityWatch event store hold a canary string.
# The canary must never reach the output, and an execution trace (sh -x) must never name those files.
# Run: sh tests/modules-homeqs.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

fake=$tmp/fake; bin=$tmp/bin; fr=$tmp/root; state=$tmp/state; mkdir -p "$fake" "$bin" "$fr" "$state"
H=/home/example
# curl: the only verb is a plain GET. Any option that sends data, changes the method or adds a header is logged as BAD.
# The reply comes from $fake/http/<port>_<path> (body) and its .code; a missing file is "connection refused".
mk curl 'url=""
for a in "$@"; do case "$a" in
  -X|-d|-F|-T|-H|--data*|--form*|--upload-file|--request|--header|-u|--user|-b|--cookie) echo "BAD $a" >> '"$fake"'/curl.log ;;
  http://*) url=$a ;;
esac; done
echo "GET $url" >> '"$fake"'/curl.log
key=$(printf "%s" "$url" | sed "s|^http://[^:]*:||; s|[/:]|_|g")
f='"$fake"'/http/$key
if [ -f "$f" ]; then cat "$f"; printf "\n%s" "$(cat "$f.code" 2>/dev/null || echo 200)"; else printf "\n000"; exit 7; fi'
mk docker 'echo "docker $*" >> '"$fake"'/docker.log
[ "$1" = ps ] || { echo "fake docker: unexpected: $*" >&2; exit 9; }
cat '"$fake"'/docker_ps 2>/dev/null'
# defaults: reads only. The answer file is named after the path and key with / and space turned into _.
mk defaults 'echo "defaults $*" >> '"$fake"'/defaults.log
[ "$1" = read ] || { echo "fake defaults: unexpected: $*" >&2; exit 9; }
k=$(printf "%s_%s" "$2" "$3" | tr "/ " "__"); f='"$fake"'/def/$k; [ -s "$f" ] || exit 1; cat "$f"'
mk ps 'cat '"$fake"'/ps 2>/dev/null'
# osascript: the one CoreLocation question. No answer file: it fails. boot and wake times are canned.
mk osascript 'echo "osascript $*" >> '"$fake"'/osascript.log
cat '"$fake"'/location 2>/dev/null || exit 1'
mk sysctl 'case "$*" in "-n kern.boottime") echo "{ sec = $(cat '"$fake"'/boot 2>/dev/null || echo 0), usec = 0 } x" ;; "-n kern.waketime") echo "{ sec = 0, usec = 0 } x" ;; *) exit 9 ;; esac'
# sqlite3 must never run in either module.
mk sqlite3 'echo "sqlite3 $*" >> '"$fake"'/sqlite3.log; exit 9'
PATH="$bin:$PATH"; export PATH

run() { m=$1; c=$2; shift 2; HOME=$H BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/$m/$c.sh" "$@" 2>"$tmp/err"; }
is_ok() { case "$1" in *'"ok":true'*) return 0 ;; *) return 1 ;; esac; }
reset() { rm -rf "$fake" "$fr" "$state"; mkdir -p "$fake/http" "$fake/def" "$fr$H" "$state"; }
decide() { printf '{"v":1,"preset":"server","%s":"%s"}\n' "$1" "$2" > "$state/decisions.json"; }
http() { printf '%s' "$2" > "$fake/http/$1"; [ -n "${3:-}" ] && printf '%s' "$3" > "$fake/http/$1.code"; return 0; }
setdef() { printf '%s\n' "$3" > "$fake/def/$(printf '%s_%s' "$1" "$2" | tr '/ ' '__')"; }

# ======================= probe library
. "$root/modules/lib/common.sh"; . "$root/modules/lib/probe.sh"
for u in http://127.0.0.1:8123/manifest.json http://localhost:5600/api/0/info; do local_url "$u"; expect "probe: $u is a local URL" $?; done
for u in http://example.com:80/x http://10.0.0.5:8123/ http://127.0.0.1.example.com:80/x https://127.0.0.1:8123/x 'http://127.0.0.1:80/x;id' http://127.0.0.1@example.com:80/x; do
  ! local_url "$u"; expect "probe: $u is refused (negative control)" $?
done
reset; r=$(http_get http://example.com:80/x); [ "$r" = "000 " ] && [ ! -s "$fake/curl.log" ]; expect "probe: a non-local URL sends no request" $?
valid_port 8123 && ! valid_port 0 && ! valid_port 70000 && ! valid_port 8a; expect "probe: valid_port bounds" $?

# ======================= home
reset; o=$(run home verify); rc=$?
[ "$rc" = 0 ]; expect "home: an empty box is green" $?
has "$(line "$o" ha_install)" '"got":"none"'; expect "home: no install reads none" $?
l=$(line "$o" ha_reachable); is_ok "$l" && has "$l" '"got":"no"' && ! has "$l" 'warn:'; expect "home: no install and no answer is plain info" $?
has "$(line "$o" apple_home_hub)" '"got":"unknown"'; expect "home: the Apple Home hub is reported as not detectable" $?
decide home homeassistant; o=$(run home verify); rc=$?
is_ok "$(line "$o" ha_reachable)"; r1=$?; [ "$rc" != 0 ] && [ "$r1" != 0 ]; expect "home: the choice is Home Assistant and nothing answers is red" $?
decide home none; o=$(run home verify); is_ok "$(line "$o" ha_reachable)"; expect "home: the choice 'none' is not red (negative control)" $?

reset; mkdir -p "$fr/Applications/Home Assistant.app"; setdef "$fr/Applications/Home Assistant.app/Contents/Info" CFBundleShortVersionString 2026.12.1
o=$(run home verify); l=$(line "$o" ha_install); has "$l" '"got":"app"'; expect "home: the companion app is detected" $?
has "$(line "$o" ha_version)" 'app=2026.12.1'; expect "home: the app version comes from Info.plist" $?
l=$(line "$o" ha_reachable); is_ok "$l" && has "$l" 'warn: Home Assistant is installed but nothing answers'; expect "home: installed but silent is a warning, not red" $?

reset; printf 'ghcr.io/home-assistant/home-assistant:2026.12.1\nnginx:latest\n' > "$fake/docker_ps"
o=$(run home verify); has "$(line "$o" ha_install)" 'container' && has "$(line "$o" ha_version)" 'container=2026.12.1'; expect "home: a running container and its tag are detected" $?
printf 'nginx:latest\npostgres:16\n' > "$fake/docker_ps"; o=$(run home verify); has "$(line "$o" ha_install)" '"got":"none"'; expect "home: other containers are not Home Assistant (negative control)" $?
grep -q '^docker ps' "$fake/docker.log" && ! grep -v '^docker ps' "$fake/docker.log" | grep -q .; expect "home: only docker ps ran" $?

reset; mkdir -p "$fr/opt/homebrew/bin" "$fr/opt/homebrew/lib/python3.13/site-packages/homeassistant-2026.11.3.dist-info"
printf '#!/bin/sh\n' > "$fr/opt/homebrew/bin/hass"; chmod +x "$fr/opt/homebrew/bin/hass"
o=$(run home verify); has "$(line "$o" ha_install)" 'venv' && has "$(line "$o" ha_version)" 'venv=2026.11.3'; expect "home: a hass venv and its version (from a folder name) are detected" $?
reset; mkdir -p "$fr/opt/homebrew/bin"; printf '#!/bin/sh\n' > "$fr/opt/homebrew/bin/hass"; chmod +x "$fr/opt/homebrew/bin/hass"
o=$(run home verify); has "$(line "$o" ha_install)" 'venv' && [ -z "$(line "$o" ha_version)" ]; expect "home: a venv with no readable version reports no version, not a guess" $?

reset; mkdir -p "$fr$H/Library/Containers/com.utmapp.UTM/Data/Documents/haos-PRIVATENAME.utm"
o=$(run home verify); has "$(line "$o" ha_install)" 'vm-utm' && ! has "$o" PRIVATENAME; expect "home: a UTM bundle named haos is detected and its name is not printed" $?
has "$(line "$o" ha_vm_note)" 'only 127.0.0.1'; expect "home: the VM note says only localhost is probed" $?
reset; mkdir -p "$fr$H/Library/Containers/com.utmapp.UTM/Data/Documents/ubuntu.utm"; o=$(run home verify); has "$(line "$o" ha_install)" '"got":"none"'; expect "home: an unrelated UTM VM is not Home Assistant (negative control)" $?

reset; http 8123_manifest.json '{"name":"Home Assistant","short_name":"Home Assistant"}'; http 8123_api_ '{"message":"401: Unauthorized"}' 401
o=$(run home verify); has "$(line "$o" ha_reachable)" '"got":"yes"' && has "$(line "$o" ha_api_auth)" '"got":"required"'; expect "home: manifest answers as Home Assistant and /api/ 401 reads required" $?
is_ok "$(line "$o" ha_api_auth)" && ! has "$(line "$o" ha_api_auth)" 'warn:'; expect "home: a 401 is not a warning" $?
http 8123_api_ '{"message":"API running."}' 200; o=$(run home verify); l=$(line "$o" ha_api_auth); is_ok "$l" && has "$l" 'warn: GET /api/ answered 200 with no token'; expect "home: an open /api/ is a warning (negative control for the 401 case)" $?
http 8123_manifest.json '<html>nginx</html>'; o=$(run home verify); has "$(line "$o" ha_reachable)" '"got":"other"' && has "$(line "$o" ha_reachable)" 'warn:'; expect "home: another service on the port is 'other' with a warning" $?
[ -z "$(line "$o" ha_api_auth)" ]; expect "home: no /api/ probe when the port is not Home Assistant" $?
reset; http 9000_manifest.json '{"name":"Home Assistant"}'; o=$(BOLD_HA_PORT=9000 run home verify); has "$(line "$o" ha_reachable)" '"got":"yes"'; expect "home: BOLD_HA_PORT moves the probe" $?
BOLD_HA_PORT='8123/x' HOME=$H BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/home/verify.sh" >/dev/null 2>&1; [ $? = 2 ]; expect "home: a bad port is refused (exit 2)" $?

reset; mkdir -p "$fr/opt/homebrew/bin"; : > "$fr/opt/homebrew/bin/homebridge"; printf '/opt/homebrew/bin/homebridge\n' > "$fake/ps"; http 8581_ '<html>homebridge</html>'
o=$(run home verify); l=$(line "$o" homebridge); has "$l" '"got":"present"' && has "$l" 'running: yes' && has "$l" 'answers on 127.0.0.1:8581: yes'; expect "home: Homebridge present, running and answering" $?
reset; o=$(run home verify); has "$(line "$o" homebridge)" '"got":"absent"'; expect "home: Homebridge absent on an empty box" $?
reset; mkdir -p "$fr/opt/homebrew/sbin"; : > "$fr/opt/homebrew/sbin/mosquitto"; o=$(run home verify); has "$(line "$o" mosquitto)" '"got":"present"' && has "$(line "$o" zigbee2mqtt)" '"got":"absent"'; expect "home: Mosquitto present, Zigbee2MQTT absent" $?

# Every request in every home run was a plain local GET.
reset; http 8123_manifest.json '{"name":"Home Assistant"}'; http 8581_ 'x'; mkdir -p "$fr/opt/homebrew/bin"; : > "$fr/opt/homebrew/bin/homebridge"; run home verify >/dev/null
grep -q '^GET http://127.0.0.1:' "$fake/curl.log" && ! grep -v '^GET http://127.0.0.1:' "$fake/curl.log" | grep -q .; expect "home: every request is a GET to 127.0.0.1" $?
! grep -q '^BAD' "$fake/curl.log"; expect "home: no request carries data, a method override, a header or a token" $?
[ ! -s "$fake/sqlite3.log" ]; expect "home: sqlite3 never ran" $?
# Static: the module never names the Home Assistant config, database or secrets.
code=$(cat "$root/modules/home/verify.sh" | sed 's/^[[:space:]]*#.*//')
! printf '%s\n' "$code" | grep -Eq 'secrets\.yaml|home-assistant_v2|\.storage|configuration\.yaml|Authorization|Bearer|sqlite'; expect "static: home names no HA config, database, secret or token" $?
printf 'cat "$cfg/secrets.yaml"\n' | grep -Eq 'secrets\.yaml|home-assistant_v2|\.storage'; expect "control: the static pattern catches a read of secrets.yaml" $?

# ======================= qs
reset; o=$(run qs verify); rc=$?
[ "$rc" = 0 ]; expect "qs: an empty box is green" $?
for c in activitywatch health_app rescuetime timing toggl owntracks; do has "$(line "$o" $c)" '"got":"absent"' || bad "qs: $c should be absent on an empty box"; done; ok "qs: every collector is absent on an empty box"
has "$(line "$o" aw_server)" '"got":"down"' && ! has "$(line "$o" aw_server)" 'warn:'; expect "qs: no ActivityWatch and no answer is plain info" $?
has "$(line "$o" screentime)" '"got":"unknown"' && has "$(line "$o" location_services)" '"got":"unknown"'; expect "qs: no answer reads unknown, not off" $?
reset; o=$(run qs verify)
decide qs activitywatch; o=$(run qs verify); rc=$?; is_ok "$(line "$o" aw_server)"; r1=$?; [ "$rc" != 0 ] && [ "$r1" != 0 ]; expect "qs: the choice is ActivityWatch and nothing answers is red" $?
decide qs none; o=$(run qs verify); is_ok "$(line "$o" aw_server)"; expect "qs: the choice 'none' is not red (negative control)" $?
reset; mkdir -p "$fr/Applications/ActivityWatch.app"; o=$(run qs verify); l=$(line "$o" aw_server); is_ok "$l" && has "$l" 'warn: ActivityWatch is installed but nothing answers'; expect "qs: installed but silent is a warning" $?

# ActivityWatch up. The info and the bucket list carry the computer name (a canary here); the events store holds more.
reset; mkdir -p "$fr/Applications/ActivityWatch.app"; printf '/Applications/ActivityWatch.app/Contents/MacOS/aw-qt\n' > "$fake/ps"
http 5600_api_0_info '{"hostname":"CANARY-HOST-7c1e","version":"v0.13.1","testing":false,"device_id":"CANARY-DEVICE-55aa"}'
http 5600_api_0_buckets_ '{"aw-watcher-window_CANARY-HOST-7c1e":{"id":"aw-watcher-window_CANARY-HOST-7c1e","type":"currentwindow","hostname":"CANARY-HOST-7c1e","data":{}},"aw-watcher-afk_CANARY-HOST-7c1e":{"id":"aw-watcher-afk_CANARY-HOST-7c1e","type":"afkstatus","hostname":"CANARY-HOST-7c1e","data":{}}}'
http 5600_api_0_buckets_aw-watcher-window_CANARY-HOST-7c1e_events '[{"data":{"app":"CANARY-EVENT-APP","title":"CANARY-EVENT-TITLE"}}]'
o=$(run qs verify); l=$(line "$o" aw_server)
is_ok "$l" && has "$l" 'version v0.13.1'; expect "qs: aw-server up, version read from /api/0/info" $?
l=$(line "$o" aw_buckets); has "$l" '"got":"2"' && has "$l" 'aw-watcher-afk aw-watcher-window'; expect "qs: two buckets, watcher kinds listed without the computer name" $?
case "$o" in *CANARY*) bad "qs: a canary (computer name or event data) reached the output" ;; *) ok "qs: no computer name and no event data reach the output" ;; esac
grep -q 'api/0/info' "$fake/curl.log" && grep -q 'api/0/buckets/$' "$fake/curl.log"; expect "qs: it asked for /api/0/info and the bucket list" $?
! grep -Eq 'events|export|query|/0/export|/0/query' "$fake/curl.log"; expect "qs: no request names events, export or query" $?
! grep -q '^BAD' "$fake/curl.log" && ! grep -v '^GET http://127.0.0.1:5600/api/0/\(info\|buckets/\)$' "$fake/curl.log" | grep -q .; expect "qs: exactly two GETs, both to the allowed ActivityWatch paths" $?
has "$(line "$o" activitywatch)" 'running: yes'; expect "qs: ActivityWatch running is read from ps" $?
# negative control for the events check: a script that fetched events would be caught.
printf 'GET http://127.0.0.1:5600/api/0/buckets/x/events\n' | grep -Eq 'events|export|query'; expect "control: the request-log check catches an events request" $?
# A dead watcher: the newest window bucket is two days old; the afk one wrote a minute ago. An old computer name's
# bucket does not count against either.
http 5600_api_0_buckets_ '{"a":{"id":"aw-watcher-window_h","last_updated":"2026-12-09T12:00:00.000000+00:00"},"b":{"id":"aw-watcher-afk_old","last_updated":"2026-01-01T00:00:00+00:00"},"c":{"id":"aw-watcher-afk_h","last_updated":"2026-12-11T11:59:00+00:00"}}'
o=$(BOLD_TEST_NOW=1796990400 run qs verify); l=$(line "$o" aw_fresh); has "$l" '"got":"stale"' && has "$l" 'by: aw-watcher-window"'; expect "qs: a window watcher silent for two days is stale, the live afk watcher is not" $?
echo 1796990100 > "$fake/boot"; o=$(BOLD_TEST_NOW=1796990400 run qs verify); has "$(line "$o" aw_fresh)" '"got":"fresh"'; expect "qs: the clock restarts at boot" $?
http 5600_api_0_buckets_ '{}' 500; o=$(run qs verify); has "$(line "$o" aw_buckets)" 'warn: the bucket list gave HTTP 500'; expect "qs: a failing bucket list is a warning" $?

# Screen Time and Location Services: one flag each
reset
setdef com.apple.ScreenTimeAgent ScreenTimeEnabled 1; echo false > "$fake/location"
o=$(run qs verify); has "$(line "$o" screentime)" '"got":"on"' && has "$(line "$o" location_services)" '"got":"off"'; expect "qs: Screen Time on and Location Services off are read from their flags" $?
setdef com.apple.ScreenTimeAgent ScreenTimeEnabled 0; echo true > "$fake/location"
o=$(run qs verify); has "$(line "$o" screentime)" '"got":"off"' && has "$(line "$o" location_services)" '"got":"on"'; expect "qs: Screen Time off and Location Services on (negative control for the line above)" $?
! grep -v '^defaults read' "$fake/defaults.log" | grep -q .; expect "qs: only defaults read ran" $?
# Only whole flags are read: never a bare `defaults read <domain>` (which would print every key, places included).
! grep -E '^defaults read [^ ]+$' "$fake/defaults.log" | grep -q .; expect "qs: no defaults read of a whole domain" $?

# Apple Health
reset; o=$(run qs verify)
has "$(line "$o" health_app)" 'Most Macs have no Health store' && has "$(line "$o" health_export)" '"got":"none"' && has "$(line "$o" health_sync_tool)" '"got":"none"'; expect "qs: Health on a Mac reads absent, no export, no sync tool, with the plain reason" $?
mkdir -p "$fr$H/Downloads/apple_health_export"; printf 'CANARY-HEALTH-9d2b\n' > "$fr$H/Downloads/apple_health_export/export.xml"; chmod 000 "$fr$H/Downloads/apple_health_export/export.xml"
printf '#!/bin/sh\n' > "$bin/healthkit-to-sqlite"; chmod +x "$bin/healthkit-to-sqlite"
o=$(run qs verify); has "$(line "$o" health_export)" '"got":"yes"' && has "$(line "$o" health_sync_tool)" '"got":"healthkit-to-sqlite"'; expect "qs: an export folder and a sync tool are detected" $?
case "$o" in *CANARY*) bad "qs: Health export content reached the output" ;; *) ok "qs: Health export content never reaches the output (file mode 000, canary inside)" ;; esac
rm -f "$bin/healthkit-to-sqlite"
mkdir -p "$fr/System/Applications/Health.app"; o=$(run qs verify); has "$(line "$o" health_app)" '"got":"present"'; expect "qs: Health.app present is reported" $?

# Third-party collectors
reset; mkdir -p "$fr/Applications/RescueTime.app" "$fr/Applications/Toggl Track.app"; printf '/Applications/Toggl Track.app/Contents/MacOS/Toggl Track\n' > "$fake/ps"
o=$(run qs verify); has "$(line "$o" rescuetime)" '"got":"present"' && has "$(line "$o" rescuetime)" 'running: no' && has "$(line "$o" toggl)" 'running: yes' && has "$(line "$o" timing)" '"got":"absent"'; expect "qs: time trackers are detected by app name, with running state" $?

# ---- never read user data: dynamic and static guards
reset
d=$fr$H/Library; mkdir -p "$d/Application Support/Knowledge" "$d/Messages" "$d/Application Support/com.apple.screentime" "$fr$H/Downloads/apple_health_export" "$fr/var/db/locationd/clients"
for f in "$d/Application Support/Knowledge/knowledgeC.db" "$d/Messages/chat.db" "$d/Application Support/com.apple.screentime/RMAdminStore-Local.sqlite" "$fr$H/Downloads/apple_health_export/export.xml" "$fr/var/db/locationd/clients.plist"; do
  printf 'CANARY-USER-DATA-3f81\n' > "$f"; chmod 000 "$f"
done
http 5600_api_0_info '{"version":"v0.13.1","hostname":"CANARY-USER-DATA-3f81"}'; http 5600_api_0_buckets_ '{"aw-watcher-window_CANARY-USER-DATA-3f81":{"id":"aw-watcher-window_CANARY-USER-DATA-3f81"}}'
HOME=$H BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh -x "$root/modules/qs/verify.sh" > "$tmp/out" 2> "$tmp/xtrace"; rc=$?
[ "$rc" = 0 ] && [ "$(wc -l < "$tmp/out")" -ge 12 ]; expect "never-read: qs verify completes with every user-data fixture mode 000" $?
! grep -q CANARY "$tmp/out"; expect "never-read: no canary in the output" $?
! grep -Eq 'knowledgeC|chat\.db|RMAdminStore|export\.xml|clients\.plist|\.sqlite' "$tmp/xtrace"; expect "never-read: the execution trace never names a user-data file" $?
[ ! -s "$fake/sqlite3.log" ]; expect "never-read: sqlite3 never ran" $?
printf '[ -r "%s/Messages/chat.db" ] && cat "%s/Messages/chat.db"\n' "$d" "$d" > "$tmp/reader.sh"; sh -x "$tmp/reader.sh" 2> "$tmp/xtrace2" >/dev/null
grep -Eq 'knowledgeC|chat\.db|RMAdminStore|export\.xml|clients\.plist|\.sqlite' "$tmp/xtrace2"; expect "control: the trace check does catch a script that touches chat.db" $?
code=$(cat "$root/modules/qs/verify.sh" "$root/modules/lib/probe.sh" | sed 's/^[[:space:]]*#.*//')
! printf '%s\n' "$code" | grep -Eq 'sqlite3|\.sqlite|knowledgeC|chat\.db|export\.xml|RMAdminStore|/events|/export|/query|Knowledge|clients\.plist'; expect "static: qs and the probe library name no database, export or events path" $?
printf 'curl "$base/api/0/buckets/x/events"\n' | grep -Eq '/events|/export|/query'; expect "control: the static pattern catches an events URL" $?
! printf '%s\n' "$code" | grep -Eq '(^|[ ;(])(cat|head|tail|grep|sed|awk|source|strings|plutil)[ ]+[^|]*(Library|Downloads|Documents)'; expect "static: no reader command is applied to a path under Library, Downloads or Documents" $?

# ======================= tokens: presence only, never a transcript
reset
c=$fr$H/.claude/projects/-p; x=$fr$H/.codex/sessions/2026; mkdir -p "$c" "$fr$H/.claude-second/projects" "$x"
for f in "$c/s.jsonl" "$x/rollout-1.jsonl"; do printf 'CANARY-USER-DATA-3f81\n' > "$f"; chmod 000 "$f"; done
HOME=$H BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh -x "$root/modules/tokens/verify.sh" > "$tmp/out" 2> "$tmp/xtrace"; rc=$?
[ "$rc" = 0 ] && has "$(line "$(cat "$tmp/out")" claude_code)" 'folders: 2' && has "$(line "$(cat "$tmp/out")" codex)" '"got":"present"'; expect "tokens: two Claude Code config folders and a Codex folder are present" $?
! grep -q CANARY "$tmp/out" && ! grep -Eq '/s\.jsonl|rollout-1' "$tmp/xtrace"; expect "never-read: tokens verify never names or reads a transcript" $?
has "$(line "$(cat "$tmp/out")" store)" '"got":"absent"'; expect "tokens: no store reads absent" $?
mkdir -p "$fr$H/Library/Application Support/BoldOS/tokens"; : > "$fr$H/Library/Application Support/BoldOS/tokens/files.json"
o=$(run tokens verify); has "$(line "$o" store)" '"got":"present"'; expect "tokens: a store reads present (control for the line above)" $?
reset; o=$(run tokens verify); has "$(line "$o" claude_code)" '"got":"absent"' && has "$(line "$o" codex)" '"got":"absent"'; expect "tokens: no folders read absent" $?

# ======================= the contract, all three modules
for m in home qs tokens; do
  t=$root/modules/$m/module.toml
  grep -q "^name *= *\"$m\"" "$t" && grep -q '^verify_only *= *true' "$t" && grep -q '^lockout_risk *= *false' "$t" && grep -q '^changes *= *"none"' "$t" && grep -q '^root *= *false' "$t"; expect "contract: $m manifest is observe only, changes none, no root, no lockout risk" $?
  reset; o=$(run $m verify); bad=0
  while IFS= read -r l; do for k in module check want got ok detail; do case "$l" in *"\"$k\":"*) ;; *) bad=1 ;; esac; done; done <<LINES
$o
LINES
  [ "$bad" = 0 ]; expect "contract: every $m verify line has the six keys" $?
done
# The example row uses only fields the registry documents, and no private path or host.
ex=$root/modules/home/ha-row.example.json
miss=""; for k in $(grep -o '^      "[A-Za-z]*"' "$ex" | tr -d ' "'); do grep -q "^| \`$k\` |" "$root/docs/parts/supervisor.md" || miss="$miss $k"; done
[ -z "$miss" ] && [ -n "$(grep -o '^      "[A-Za-z]*"' "$ex")" ]; expect "contract: every row field in ha-row.example.json is in docs/parts/supervisor.md (missing:${miss:- none})" $?
k=bogusField; ! grep -q "^| \`$k\` |" "$root/docs/parts/supervisor.md"; expect "control: an invented row field is not in docs/parts/supervisor.md" $?
! grep -Eq '/Users/|\.local|[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+:[0-9]' "$ex" || grep -Eq '127\.0\.0\.1:8123' "$ex"; expect "contract: the example row names no private path or address" $?
ex=$root/modules/tokens/scan-row.example.json
miss=""; for k in $(grep -o '^      "[A-Za-z]*"' "$ex" | tr -d ' "'); do grep -q "^| \`$k\` |" "$root/docs/parts/supervisor.md" || miss="$miss $k"; done
[ -z "$miss" ] && grep -q '"priority": "background"' "$ex" && ! grep -q '/Users/' "$ex"; expect "contract: the tokens scan row uses documented fields, background priority, no private path (missing:${miss:- none})" $?

summary
