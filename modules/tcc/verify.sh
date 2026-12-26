#!/bin/sh
# tcc: verify. Observe only. Every line is info: a prompt is the owner's to answer, so it is a warning with a severity,
# never a red line (a red line would roll back an update while a prompt waits).
#   watcher  fresh (status.json at most 90 s old), stale (older: a warn), off (tcc.watch off) or absent (no status yet)
#   prompt   one line per consent prompt that waits for a person (warn, severity high), or none, or unknown (no fresh status
#            from a live log stream)
#   denied   how many programs that are not part of macOS TCC refused since the watcher started (boldos tcc lists them)
# The workstation profile has no root tree: this module does not apply there, and the watcher reads absent.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"

dir=$(row_data root.d tcc); st="$dir/status.json"; wt="$dir/waiting.tsv"
js=""; [ -r "$st" ] && js=$(head -1 "$st" 2>/dev/null)
fld() { printf '%s' "$2" | sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\).*/\1/p" | head -1; }
age() { # seconds as "5 s", "3 min", "2 h 5 min", "2 d 7 h"
  a=$1
  if [ "$a" -lt 60 ]; then printf '%s s' "$a"
  elif [ "$a" -lt 3600 ]; then printf '%s min' $((a / 60))
  elif [ "$a" -lt 86400 ]; then printf '%s h %s min' $((a / 3600)) $((a % 3600 / 60))
  else printf '%s d %s h' $((a / 86400)) $((a % 86400 / 3600)); fi
}
fresh=0
if [ "$(pref_get tcc.watch)" != on ]; then
  emit_info tcc watcher off "the watcher is off, the default (boldos prefs set tcc.watch on starts it)"
elif [ -z "$js" ]; then
  emit_info tcc watcher absent "no status yet: the tcc-watch row has not started (it starts after apply). The workstation profile has no root tree, so the module does not apply there"
else
  now=$(date +%s); mt=$(stat -f %m "$st" 2>/dev/null || echo 0)
  if [ $((now - mt)) -le 90 ]; then
    fresh=1
    emit_info tcc watcher fresh "the watcher wrote its status $((now - mt)) s ago ($(fld mode "$js"), stream $(fld stream "$js"))"
  else
    emit_info tcc watcher stale "warn: the watcher last wrote its status $((now - mt)) s ago; check the tcc-watch row (boldos status)"
  fi
fi

# prompt: from waiting.tsv (<asked ms> TAB <service name> TAB <program>), which the watcher rewrites with each status.
n=0
if [ "$fresh" = 1 ] && [ -s "$wt" ]; then
  now=$(date +%s); tab=$(printf '\t')
  while IFS="$tab" read -r asked name prog; do
    [ -n "$asked" ] || continue
    n=$((n + 1))
    a=$(( now - asked / 1000 )); [ "$a" -ge 0 ] || a=0
    emit_fact tcc prompt waiting high "a prompt holds the screen's front: typed keys and clicks of other programs miss until it is answered, and the asking program waits" "warn: a consent prompt waits for a person for $(age "$a"): ${prog:-a program} asks for $name. Answer it at the Mac or over a screen share, or read it and press a button with boldos tcc screen; boldos tcc shows who asked"
  done < "$wt"
fi
if [ "$n" = 0 ]; then
  # Only a live stream with a fresh status can say no (as in boldos tcc).
  if [ "$fresh" = 1 ] && [ "$(fld stream "$js")" = live ]; then emit_info tcc prompt none "no consent prompt waits"
  else emit_info tcc prompt unknown "no fresh status from a live log stream, so it is not known whether a prompt waits"; fi
fi

# denied
d=$(fld denied_other "$js")
if [ -n "$d" ] && [ "$d" != 0 ]; then
  emit_fact tcc denied "$d" low "a refused program fails quietly: it gets no access and often no prompt" "TCC refused $d program(s) that are not part of macOS since the watcher started; boldos tcc lists them"
else
  emit_info tcc denied 0 "TCC refused no program outside macOS since the watcher started"
fi
finish
