#!/bin/sh
# energy: verify. Observe only. Every line is info: a Mac with no reading is not a fault.
#   reader  bold-power is found and gives a reading (watts and source), or says why not
#   store   the sampler wrote within the last 5 minutes
#   price   which price rule is in force (the owner's, the owner's region, or the automatic guess)
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"

bin="$(rootfs)/Library/BoldOS/bin/bold-power"
reading=""
if [ -x "$bin" ]; then
  reading=$("$bin" read 2>/dev/null | head -1)
  w=$(printf '%s' "$reading" | sed -n 's/.*"watts":\([0-9][0-9.]*\).*/\1/p')
  src=$(printf '%s' "$reading" | sed -n 's/.*"source":"\([^"]*\)".*/\1/p')
  if [ -n "$w" ]; then
    emit_info energy reader present "$w W from $src (scope system; not verified against a wall meter)"
  else
    emit_info energy reader none "no reading on this Mac: bold-power found no sane watts (boldos energy then shows the model estimate)"
  fi
else
  emit_info energy reader absent "bold-power is not installed at $bin"
fi

measure=$(pref_get energy.measure)
store="$(row_data registry.d energy)/minutes.jsonl"
if [ "$measure" = off ]; then
  emit_info energy store off "measuring is off by your choice (boldos prefs set energy.measure on)"
elif [ -z "$reading" ] || [ -z "${w:-}" ]; then
  emit_info energy store none "nothing to store: this Mac gives no reading"
elif [ -f "$store" ]; then
  now=$(date +%s); mt=$(stat -f %m "$store" 2>/dev/null || echo 0)
  if [ $((now - mt)) -le 300 ]; then
    emit_info energy store fresh "the sampler wrote $((now - mt)) s ago"
  else
    emit_info energy store stale "warn: the sampler last wrote $((now - mt)) s ago; check the energy-sampler row (boldos status)"
  fi
else
  emit_info energy store absent "no store yet: the sampler has not written a minute (it starts after apply, then a minute passes)"
fi

if [ "$(pref_get energy.cost)" != on ]; then
  emit_info energy price off "the cost estimate is off (the default); boldos prefs set energy.cost on turns it on"
elif [ -n "$(pref_get energy.price)" ]; then
  emit_info energy price owner "your price, energy.price"
elif [ -n "$(pref_get energy.region)" ]; then
  emit_info energy price region "your region, energy.region, with the bundled price table"
elif [ "$(pref_get energy.locate)" = ip ]; then
  emit_info energy price lookup "the region comes from one address lookup you turned on (energy.locate), else the time zone guess"
else
  emit_info energy price guess "a guess from this Mac's time zone and locale, with the bundled price table (boldos energy shows it)"
fi
finish
