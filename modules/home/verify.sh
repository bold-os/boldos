#!/bin/sh
# home: verify. Observe only. Home Assistant (where it is installed, its version, whether it answers on
# localhost), then Homebridge and the usual helpers. Nothing is installed, started or configured.
# Red only when a recorded choice is contradicted: decisions.json may carry `home` = homeassistant | none.
# With no decision a gap is info whose detail starts "warn:" (a warning, never red).
# Reads: file existence, a directory listing of a Python site-packages (to read a version from a folder NAME),
# `docker ps`, `tart list`, ps, and GET requests to 127.0.0.1. It never opens the Home Assistant config folder,
# its database, its secrets or its token, and it sends no token.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/../lib/probe.sh"
parse_args "$@"

want=$(decision_get home)
port=${BOLD_HA_PORT:-8123}
valid_port "$port" || die "BOLD_HA_PORT must be a port number"
hbport=${BOLD_HOMEBRIDGE_PORT:-8581}
valid_port "$hbport" || die "BOLD_HOMEBRIDGE_PORT must be a port number"

# --- Home Assistant: where it is installed ---
kinds=""; versions=""
add_kind() { kinds="$kinds${kinds:+ }$1"; [ -n "$2" ] && versions="$versions${versions:+ }$1=$2"; return 0; }

app=$(first_existing "/Applications/Home Assistant.app")
[ -n "$app" ] && add_kind app "$(app_version "$(rootfs)$app")"

if have docker; then
  img=$(docker ps --format '{{.Image}}' 2>/dev/null | grep -Ei 'home-?assistant' | head -1)
  if [ -n "$img" ]; then
    case "$img" in *:*) tag=${img##*:} ;; *) tag=latest ;; esac
    add_kind container "$tag"
  fi
fi

hb=""
for c in "$(command -v hass 2>/dev/null)" "$(rootfs)/opt/homebrew/bin/hass" "$(rootfs)/usr/local/bin/hass" "$(user_dir)/.local/bin/hass"; do
  [ -n "$c" ] && [ -x "$c" ] && { hb=$c; break; }
done
if [ -n "$hb" ]; then
  # The version is the name of the homeassistant-<version>.dist-info folder next to the hass script's venv.
  v=$(ls "$(dirname "$(dirname "$hb")")"/lib/python*/site-packages 2>/dev/null | sed -n 's/^homeassistant-\([0-9][0-9A-Za-z.]*\)\.dist-info$/\1/p' | head -1)
  add_kind venv "$v"
fi

# A Home Assistant OS virtual machine, by the name of a UTM bundle or a tart image. The name is matched, never shown.
vm=""
utm=$(user_dir)/Library/Containers/com.utmapp.UTM/Data/Documents
if ls "$utm" 2>/dev/null | grep -Eiq 'haos|home.?assistant'; then vm=utm; fi
if [ -z "$vm" ] && have tart && tart list 2>/dev/null | grep -Eiq 'haos|home.?assistant'; then vm=tart; fi
[ -n "$vm" ] && add_kind "vm-$vm" ""

# --- Home Assistant: does it answer? /manifest.json needs no login; /api/ answers 401 without a token. ---
base="http://127.0.0.1:$port"
r=$(http_get "$base/manifest.json"); code=${r%% *}
reach=no
if [ "$code" = 200 ] && printf '%s' "$r" | grep -q 'Home Assistant'; then reach=yes
elif [ "$code" != 000 ]; then reach=other; fi

if [ -n "$kinds" ]; then
  emit_info home ha_install "$kinds" "Home Assistant found: $kinds"
  [ -n "$versions" ] && emit_info home ha_version "$versions" "from the app Info.plist, the image tag, or the installed package folder name"
  [ -n "$vm" ] && emit_info home ha_vm_note "$vm" "a Home Assistant OS VM usually has its own address; only 127.0.0.1:$port is probed, so a VM without a forwarded port reads as not reachable"
else
  emit_info home ha_install none "no Home Assistant app, container, venv or VM found"
fi

case "$reach" in
  yes)   emit_info home ha_reachable yes "GET $base/manifest.json answered as Home Assistant" ;;
  other) emit_info home ha_reachable other "warn: something else answers on port $port (HTTP $code)" ;;
  *)
    if [ "$want" = homeassistant ]; then
      emit home ha_reachable yes no 0 "the recorded choice is Home Assistant, but nothing answers on 127.0.0.1:$port"
    elif [ -n "$kinds" ]; then
      emit_info home ha_reachable no "warn: Home Assistant is installed but nothing answers on 127.0.0.1:$port"
    else
      emit_info home ha_reachable no "nothing answers on 127.0.0.1:$port"
    fi ;;
esac

if [ "$reach" = yes ]; then
  c=$(http_status "$base/api/")
  case "$c" in
    401) emit_info home ha_api_auth required "GET /api/ without a token answers 401, as it should" ;;
    200) emit_info home ha_api_auth open "warn: GET /api/ answered 200 with no token. Check the Home Assistant user and network settings" ;;
    *)   emit_info home ha_api_auth "http-$c" "GET /api/ without a token answered HTTP $c" ;;
  esac
fi

# --- Homebridge ---
hbbin=$(first_existing /opt/homebrew/bin/homebridge /usr/local/bin/homebridge)
if [ -n "$hbbin" ]; then
  hrun=$(proc_running homebridge hb-service)
  hc=$(http_status "http://127.0.0.1:$hbport/")
  if [ "$hc" = 000 ]; then ui=no; else ui=yes; fi
  emit_info home homebridge present "Homebridge found; running: $hrun; UI answers on 127.0.0.1:$hbport: $ui"
else
  emit_info home homebridge absent "Homebridge not found"
fi

# --- helpers a home setup often has ---
for pair in "mosquitto:/opt/homebrew/sbin/mosquitto:/usr/local/sbin/mosquitto:mosquitto" "zigbee2mqtt:/opt/homebrew/bin/zigbee2mqtt:/usr/local/bin/zigbee2mqtt:zigbee2mqtt"; do
  oIFS=$IFS; IFS=:; set -- $pair; IFS=$oIFS
  p=$(first_existing "$2" "$3")
  if [ -n "$p" ]; then emit_info home "$1" present "$1 found; running: $(proc_running "$4")"; else emit_info home "$1" absent "$1 not found"; fi
done

# --- the Apple Home hub ---
emit_info home apple_home_hub unknown "a Mac cannot be an Apple Home hub; the hub is an Apple TV or HomePod, and nothing on this Mac says which one the Home app uses"
finish
