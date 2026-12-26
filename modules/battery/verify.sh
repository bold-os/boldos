#!/bin/sh
# battery: verify. Observe only. Every line is info: a limit that is not held is not a fault.
#   method        the key family the controller uses, or why it uses none
#   holding       is the charge within the window (the limit and the sailing band)
#   conflict      another charge controller (AlDente, batt, battery) whose daemon is loaded
#   native_limit  Apple's own Charge Limit (macOS 26.4+), read with pmset -g battlimit; BoldOS sets it only on the native family
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"

bin="$(rootfs)/Library/BoldOS/bin/bold-power"
js=""
[ -x "$bin" ] && js=$("$bin" charge status 2>/dev/null | head -1)
fld() { printf '%s' "$js" | sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\).*/\1/p"; }
family=$(fld family); percent=$(fld percent); on_ac=$(fld on_ac); native=$(fld native_limit)
limit=$(pref_get battery.limit); case "$limit" in ''|auto) limit=80 ;; esac
sail=$(pref_get battery.sail); [ -n "$sail" ] || sail=5

# method
if [ -z "$js" ]; then
  emit_info battery method absent "bold-power is not installed at $bin, or gave no status"
elif [ -z "$percent" ] || [ "$percent" = null ]; then
  emit_info battery method none "this Mac has no battery"
else
  case "$family" in
    bf)        emit_info battery method window "the firmware window (bfF0, bfD0, bfE0): the firmware holds the charge, even asleep" ;;
    CHTE)      emit_info battery method switch "charging switch CHTE: the controller turns charging on and off; during sleep this Mac may charge past the limit" ;;
    CH0B+CH0C) emit_info battery method switch "charging switch CH0B and CH0C: the controller turns charging on and off; during sleep this Mac may charge past the limit" ;;
    native)    emit_info battery method native "macOS native charge limit (PowerUI, private): macOS holds the charge; it may drain toward the limit on AC and charges to 100% now and then" ;;
    *)         emit_info battery method none "no SMC charge key is visible here (as a normal user a Mac may show fewer keys than root sees), or this macOS refuses charge control: use the native limit" ;;
  esac
fi

# holding. On the native family macOS holds the limit it was given: the exact limit, else the step at or above it
# (80, 85, 90, 95), with no sailing band.
if [ "$family" = native ] && [ "$limit" != off ]; then
  sail=0
  case "$js" in *'"exact":true'*) ;; *) for s in 80 85 90 95 100; do [ "$s" -ge "$limit" ] && { limit=$s; break; }; done ;; esac
fi
pct=${percent%.*}
if [ "$limit" = off ]; then
  emit_info battery holding off "no limit: battery.limit is off by your choice"
elif [ -z "$pct" ] || [ "$percent" = null ]; then
  emit_info battery holding none "no battery reading"
elif [ "$on_ac" != true ]; then
  emit_info battery holding battery "on battery power: nothing is held (charge $pct%)"
elif [ "$pct" -le "$limit" ] && [ "$pct" -ge $((limit - sail - 5)) ]; then
  emit_info battery holding yes "charge $pct% is within the window ($((limit - sail))% to $limit%)"
elif [ "$pct" -gt "$limit" ]; then
  emit_info battery holding above "charge $pct% is above the limit $limit%: it falls when the Mac runs on the battery; BoldOS never discharges it while plugged in, except that on the native family macOS may drain toward its limit"
else
  emit_info battery holding below "charge $pct% is below the window: it charges up to $limit%"
fi

# conflict
conflict=""
for t in "AlDente|com.apphousekitchen.aldente-pro.helper|/Library/LaunchDaemons/com.apphousekitchen.aldente-pro.helper.plist" \
         "batt|cc.chlc.batt|/Library/LaunchDaemons/cc.chlc.batt.plist"; do
  name=${t%%|*}; rest=${t#*|}; lab=${rest%%|*}; pl=${rest#*|}
  if [ -e "$(rootfs)$pl" ] && launchctl print "system/$lab" >/dev/null 2>&1; then conflict=$name; break; fi
done
if [ -n "$conflict" ]; then
  emit_info battery conflict "$conflict" "another tool controls charging: $conflict. The controller does nothing while its daemon is loaded."
else
  emit_info battery conflict none "no other charge controller is loaded"
fi

# native limit
step=80
for s in 80 85 90 95 100; do step=$s; [ "$s" -ge "${limit:-80}" ] 2>/dev/null && break; done
if [ -z "$native" ] || [ "$native" = null ]; then
  emit_info battery native_limit none "no Apple Charge Limit found (macOS 26.4 or later on Apple silicon has one)"
elif [ "$limit" != off ] && [ "$native" != "$step" ] && { [ "$family" = none ] || [ "$family" = "" ]; }; then
  emit_info battery native_limit "$native" "Apple's own limit is $native%. Set System Settings > Battery > Charge Limit to $step% (BoldOS does not set it)"
else
  emit_info battery native_limit "$native" "Apple's own limit is $native% (report only)"
fi
finish
