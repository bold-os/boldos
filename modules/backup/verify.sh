#!/bin/sh
# backup: verify. Observe only. Time Machine facts, then third-party backup tools (detected, never driven).
# Red only when a recorded choice is contradicted: decisions.json may carry `backup` = timemachine | offsite | none.
# With no decision a gap is reported as info whose detail starts "warn:" (a warning, never red).
# No root needed. Reads: tmutil, defaults, the Time Machine plist, ps, file existence, one directory listing (see detect.sh).
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/../lib/probe.sh"
. "$here/detect.sh"
parse_args "$@"

want=$(decision_get backup)
# The owner's preference `backup-stale-days` (boldos prefs set backup-stale-days <n>), else the env, else 7.
stale=$(pref_get backup-stale-days)
case "$stale" in ''|*[!0-9]*) stale=${BOLD_BACKUP_STALE_DAYS:-7} ;; esac
tmdom=/Library/Preferences/com.apple.TimeMachine

# --- Time Machine ---
dest=$(tmutil destinationinfo 2>/dev/null)
ndest=$(printf '%s\n' "$dest" | grep -c '^Name *:')
if [ "$ndest" -gt 0 ]; then
  emit_info backup tm_destination "configured ($ndest)" "tmutil destinationinfo"
else
  case "$want" in
    timemachine) emit backup tm_destination configured none 0 "the recorded choice is Time Machine, but tmutil destinationinfo lists no destination. Add one in System Settings > General > Time Machine; BoldOS does not." ;;
    offsite|none) emit_info backup tm_destination none "no Time Machine destination, and the recorded choice is $want" ;;
    *) emit_info backup tm_destination none "warn: no Time Machine destination and no backup choice recorded; reported only" ;;
  esac
fi

auto=$(defaults read "$tmdom" AutoBackup 2>/dev/null || true)
case "$auto" in 1) a=on ;; 0) a=off ;; *) a=unset ;; esac
if [ "$ndest" -gt 0 ] && [ "$a" != on ]; then
  emit_info backup tm_auto "$a" "warn: a destination exists but automatic backup is not on (defaults read $tmdom AutoBackup)"
else
  emit_info backup tm_auto "$a" "defaults read $tmdom AutoBackup"
fi

if [ "$ndest" -gt 0 ]; then
  st=$(tmutil status 2>/dev/null)
  case "$st" in *"Running = 1"*) run=yes ;; *"Running = 0"*) run=no ;; *) run=unknown ;; esac
  emit_info backup tm_running "$run" "tmutil status"
  latest=$(tmutil latestbackup 2>/dev/null)
  age=$(tm_stamp_age_days "$latest")
  src="tmutil latestbackup"; denied=0
  if [ -z "$age" ]; then
    # tmutil needs the disk mounted and Full Disk Access. The system's own record of completed backups needs neither.
    latest=$(tm_plist_stamp "$(rootfs)$tmdom.plist") || denied=1
    age=$(tm_stamp_age_days "$latest")
    src="SnapshotDates in $tmdom.plist"
  fi
  if [ "$denied" = 1 ]; then
    emit_info backup tm_latest denied "warn: tmutil latestbackup gave no backup time and $tmdom.plist cannot be read (Full Disk Access)"
  elif [ -z "$age" ]; then
    # No completed backup, or none recorded: say so, do not guess.
    emit_info backup tm_latest unavailable "warn: neither tmutil latestbackup nor $tmdom.plist gave a backup time"
  elif [ "$age" -gt "$stale" ]; then
    if [ "$want" = timemachine ]; then
      emit backup tm_latest "<= $stale days" "$age days" 0 "the last completed Time Machine backup is older than $stale days"
    else
      emit_info backup tm_latest "$age days" "warn: the last completed backup is older than $stale days"
    fi
  else
    emit backup tm_latest "<= $stale days" "$age days" 1 "$src"
  fi
fi

# What is in the backup: report the choice, never change it. tmutil isexcluded prints "[Included] <path>" or "[Excluded] <path>".
for pair in "data:$BOLD_STATE/data" "models:$BOLD_STATE/data/models"; do
  label=${pair%%:*}; p=${pair#*:}
  r=$(tmutil isexcluded "$p" 2>/dev/null | sed -n 's/^\[\([A-Za-z]*\)\].*/\1/p' | head -1)
  [ -n "$r" ] || r=unknown
  emit_info backup "tm_$label" "$r" "tmutil isexcluded; BoldOS reports the choice and never changes it"
done

nd=$(defaults read "$tmdom" DoNotOfferNewDisksForBackup 2>/dev/null || true)
case "$nd" in 1) v=on ;; 0) v=off ;; *) v=unset ;; esac
emit_info backup tm_no_disk_prompt "$v" "defaults read $tmdom DoNotOfferNewDisksForBackup. Set it by hand if a server should not offer new disks: sudo defaults write $tmdom DoNotOfferNewDisksForBackup -bool true"

# --- third-party tools: present or absent, running, last-run age where cheap. Never installed, never configured. ---
found=""
report() { # <check> <label> <present-path-or-empty> <running yes|no|unknown> <age-or-empty> <extra>
  if [ -n "$3" ]; then
    found="$found${found:+ }$1"
    if [ -n "$5" ]; then _act="$5 days ago"; else _act=unknown; fi
    emit_info backup "$1" present "$2 found; running: $4; last activity: $_act${6:+; $6}"
  else
    emit_info backup "$1" absent "$2 not found"
  fi
}

bb=$(first_existing /Applications/Backblaze.app /Library/Backblaze.bzpkg)
bbage=""
if [ -n "$bb" ]; then
  # Not documented by Backblaze: the per-day log folder named in a 2026 community write-up, newest entry's mtime only.
  d=$(rootfs)/Library/Backblaze.bzpkg/bzdata/bzlogs/bzreports_lastfilestransmitted
  newest=$(ls -t "$d" 2>/dev/null | head -1)
  [ -n "$newest" ] && bbage=$(mtime_age_days "$d/$newest")
fi
report backblaze Backblaze "$bb" "$(proc_running bzserv bztransmit)" "$bbage" "age is the newest report-log time, not verified against Backblaze's own console"

report arq Arq "$(first_existing /Applications/Arq.app)$(plist_named /Library/LaunchDaemons arq)" "$(proc_running ArqAgent Arq)" "" ""
report crashplan CrashPlan "$(first_existing /Applications/CrashPlan.app)$(plist_named /Library/LaunchDaemons crashplan)" "$(proc_running CrashPlanService CrashPlan)" "" ""
report ccc "Carbon Copy Cloner" "$(first_existing '/Applications/Carbon Copy Cloner.app' /Library/PrivilegedHelperTools/com.bombich.ccchelper)" "$(proc_running 'Carbon Copy Cloner' com.bombich.ccchelper)" "" ""

rb=$(first_existing /opt/homebrew/bin/restic /usr/local/bin/restic)
sch=$(plist_named /Library/LaunchDaemons restic)$(plist_named /Library/LaunchAgents restic)
if [ -n "$sch" ]; then sched=yes; else sched="no (none named restic)"; fi
if [ -n "$rb" ]; then
  report restic restic "$rb" "$(proc_running restic)" "" "scheduled by a launchd job: $sched; snapshot age needs the repository password, so BoldOS does not read it"
else
  report restic restic "" no "" ""
fi

if [ "$want" = offsite ] && [ -z "$found" ]; then
  emit backup offsite_tool "one detected" none 0 "the recorded choice is offsite backup, but no backup tool was detected"
elif [ -n "$found" ]; then
  emit_info backup offsite_tool "$found" "detected tools; BoldOS does not check that they work"
else
  emit_info backup offsite_tool none "no third-party backup tool detected"
fi
finish
