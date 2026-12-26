#!/bin/sh
# qs: verify. Quantified self. Observe only. What collectors exist on this Mac and whether they are on.
# HARD RULE (architecture decision 7, and the person's own data): this module never reads recorded data. It does
# not open knowledgeC.db, the Screen Time store, a Health export, a chat database or a location history. It asks
# ActivityWatch for /api/0/info (a version) and the bucket LIST (names and last-write times), never /events, /export or
# a query.
# It reads no coordinates. It reports presence, version, on or off, and reachable.
# Red only when a recorded choice is contradicted: decisions.json may carry `qs` = activitywatch | none.
# With no decision a gap is info whose detail starts "warn:" (a warning, never red).
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/../lib/probe.sh"
parse_args "$@"

want=$(decision_get qs)
port=${BOLD_AW_PORT:-5600}
valid_port "$port" || die "BOLD_AW_PORT must be a port number"
base="http://127.0.0.1:$port"

# --- ActivityWatch ---
awapp=$(first_existing /Applications/ActivityWatch.app)
awbin=$(first_existing /opt/homebrew/bin/aw-server /usr/local/bin/aw-server /opt/homebrew/bin/aw-server-rust /usr/local/bin/aw-server-rust)
awrun=$(proc_running aw-server aw-server-rust aw-qt)
if [ -n "$awapp$awbin" ]; then
  emit_info qs activitywatch present "ActivityWatch found${awapp:+ (app)}${awbin:+ (command line)}; running: $awrun"
else
  emit_info qs activitywatch absent "ActivityWatch not found"
fi

r=$(http_get "$base/api/0/info"); code=${r%% *}
if [ "$code" = 200 ] && printf '%s' "$r" | grep -q '"version"'; then
  ver=$(printf '%s' "$r" | sed -n 's/.*"version" *: *"\([^"]*\)".*/\1/p' | head -1)
  # Only the version is taken from the reply. It also names this computer; that is never printed.
  emit_info qs aw_server up "aw-server answers on 127.0.0.1:$port; version ${ver:-unknown}"
  b=$(http_get "$base/api/0/buckets/")
  if [ "${b%% *}" = 200 ]; then
    ids=$(printf '%s' "$b" | grep -o '"id" *: *"[^"]*"' | sed 's/^"id" *: *"//; s/"$//')
    n=$(printf '%s\n' "$ids" | grep -c .)
    # A bucket id is <watcher>_<computer name>. Keep the watcher part only.
    kinds=$(printf '%s\n' "$ids" | sed 's/_.*//' | sort -u | tr '\n' ' ' | sed 's/ $//')
    emit_info qs aw_buckets "$n" "bucket list read (names only, no events); watchers: ${kinds:-none}"
    # The window and afk watchers write all the time the Mac is awake; other buckets may be quiet for days. The newest
    # bucket of each counts (an old computer name leaves a dead one behind), and the clock restarts at boot and wake.
    seen=$(printf '%s' "$b" | grep -oE '"(id|last_updated)" *: *"[^"]*"' | awk -F'"' '
      $2 == "id" { k = ($4 ~ /synced-from/) ? "" : $4; sub(/_.*/, "", k); next }
      (k == "aw-watcher-window" || k == "aw-watcher-afk") && $4 > last[k] { last[k] = $4 }
      END { for (k in last) print k, last[k] }' | sort)
    if [ -n "$seen" ]; then
      now=${BOLD_TEST_NOW:-$(date +%s)}
      up=0
      for key in kern.boottime kern.waketime; do
        t=$(sysctl -n "$key" 2>/dev/null | sed -n 's/^{ sec = \([0-9]*\),.*/\1/p')
        [ "${t:-0}" -gt "$up" ] && up=$t
      done
      stale=""
      while read -r kind at; do
        t=$(date -j -u -f '%Y-%m-%dT%H:%M:%S' "$(printf '%s' "$at" | cut -c1-19)" +%s 2>/dev/null) || continue
        [ "$up" -gt "$t" ] && t=$up
        [ $((now - t)) -gt 3600 ] && stale="$stale${stale:+, }$kind"
      done <<SEEN
$seen
SEEN
      if [ -n "$stale" ]; then
        emit_info qs aw_fresh stale "warn: nothing written for over an hour of awake time by: $stale"
      else
        emit_info qs aw_fresh fresh "the window and afk watchers wrote within the last hour, or the Mac woke less than an hour ago"
      fi
    fi
  else
    emit_info qs aw_buckets unavailable "warn: the bucket list gave HTTP ${b%% *}"
  fi
else
  if [ "$want" = activitywatch ]; then
    emit qs aw_server up down 0 "the recorded choice is ActivityWatch, but nothing answers on 127.0.0.1:$port"
  elif [ -n "$awapp$awbin" ]; then
    emit_info qs aw_server down "warn: ActivityWatch is installed but nothing answers on 127.0.0.1:$port"
  else
    emit_info qs aw_server down "nothing answers on 127.0.0.1:$port"
  fi
fi

# --- Screen Time: is it on? One preference flag. The Screen Time store is never opened. ---
# Domain and key are the ones this module expects. They are not verified on a real Mac: unset reads as unknown.
st=$(defaults read "${BOLD_TEST_QS_SCREENTIME_DOMAIN:-com.apple.ScreenTimeAgent}" "${BOLD_TEST_QS_SCREENTIME_KEY:-ScreenTimeEnabled}" 2>/dev/null || true)
case "$st" in 1) v=on ;; 0) v=off ;; *) v=unknown ;; esac
emit_info qs screentime "$v" "one preference flag; BoldOS never reads the Screen Time database. unknown means the flag is not set for this user, not that Screen Time is off"

# --- Location Services: on or off. No place, no coordinates. ---
# The preference file is readable by root only, so CoreLocation is asked, through osascript. This makes no location
# request and so no permission prompt.
ls_=$(osascript -l JavaScript -e 'ObjC.import("CoreLocation"); $.CLLocationManager.alloc.init.locationServicesEnabled' 2>/dev/null || true)
case "$ls_" in true) v=on ;; false) v=off ;; *) v=unknown ;; esac
emit_info qs location_services "$v" "CoreLocation's on or off answer only; BoldOS never reads a location or a history"

# --- Apple Health ---
# macOS has no Health data store on most Macs: Health lives on the iPhone. Only an export folder and sync tools
# are looked for, and only by existence. No file inside an export is opened.
happ=$(first_existing /System/Applications/Health.app /Applications/Health.app)
exp=""
for d in "$(user_dir)/Downloads/apple_health_export" "$(user_dir)/Documents/apple_health_export"; do [ -e "$d" ] && { exp=yes; break; }; done
tool=""
for t in healthkit-to-sqlite; do have "$t" && tool="$tool${tool:+ }$t"; done
if [ -n "$happ" ]; then hv=present; else hv=absent; fi
emit_info qs health_app "$hv" "Apple Health on this Mac. Most Macs have no Health store; the data is on the iPhone, so absent is normal"
emit_info qs health_export "${exp:-none}" "an apple_health_export folder exists (existence only, nothing inside is read)"
emit_info qs health_sync_tool "${tool:-none}" "a command-line Health sync tool on PATH"

# --- other collectors, by app bundle, present or absent, running where cheap ---
for pair in "rescuetime:RescueTime:RescueTime" "timing:Timing:TimingHelper" "toggl:Toggl Track:Toggl Track" "owntracks:OwnTracks:OwnTracks"; do
  oIFS=$IFS; IFS=:; set -- $pair; IFS=$oIFS
  p=$(first_existing "/Applications/$2.app")
  if [ -n "$p" ]; then emit_info qs "$1" present "$2 found; running: $(proc_running "$3")"; else emit_info qs "$1" absent "$2 not found"; fi
done
finish
