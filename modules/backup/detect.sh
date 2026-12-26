# backup: detection helpers. Sourced by verify.sh. POSIX sh. Reads only.
# Fixed system paths go through `rootfs` so a test can point them at a fake tree (BOLD_TEST_ROOTFS).
# Privacy rule (architecture decision 7): nothing here opens a vendor's config, key or account file. The only
# vendor path read is a directory listing of Backblaze's per-day report logs, and only its newest entry's
# modification time. A file name or a mtime is never a credential. Plists are matched by NAME, never opened.

now_epoch() { printf '%s' "${BOLD_TEST_NOW:-$(date +%s)}"; }

# days_from_civil <y> <m> <d>: days since 1970-01-01 (pure arithmetic, no date(1) flags that differ by OS).
days_from_civil() {
  _y=$1
  _m=$(printf '%s' "$2" | sed 's/^0*//'); _d=$(printf '%s' "$3" | sed 's/^0*//')
  [ "$_m" -le 2 ] && _y=$((_y - 1))
  _era=$((_y / 400)); _yoe=$((_y - _era * 400))
  if [ "$_m" -gt 2 ]; then _mp=$((_m - 3)); else _mp=$((_m + 9)); fi
  _doy=$(((153 * _mp + 2) / 5 + _d - 1))
  _doe=$((_yoe * 365 + _yoe / 4 - _yoe / 100 + _doy))
  printf '%s' $((_era * 146097 + _doe - 719468))
}

# tm_stamp_age_days <text>: whole days between the YYYY-MM-DD-HHMMSS stamp in <text> and now. Empty when none.
# Day granularity, so a timezone offset cannot move it by more than one day.
tm_stamp_age_days() {
  _s=$(printf '%s' "$1" | grep -Eo '[0-9]{4}-[0-9]{2}-[0-9]{2}-[0-9]{6}' | tail -1)
  [ -n "$_s" ] || return 0
  _y=${_s%%-*}; _r=${_s#*-}; _mo=${_r%%-*}; _r=${_r#*-}; _da=${_r%%-*}
  printf '%s' $(($(now_epoch) / 86400 - $(days_from_civil "$_y" "$_mo" "$_da")))
}

# tm_plist_stamp <plist>: the newest date in any destination's SnapshotDates, as a YYYY-MM-DD-HHMMSS stamp. Empty when
# the plist has none or is absent; status 1 when it is there and cannot be read.
tm_plist_stamp() {
  [ -e "$1" ] || return 0
  _x=$(plutil -convert xml1 -o - "$1" 2>/dev/null) || return 1
  printf '%s\n' "$_x" | awk '/<key>SnapshotDates<\/key>/ {f=1; next} f && /<\/array>|<array\/>/ {f=0} f && /<date>/' |
    sed -n 's/.*<date>\([0-9-]*\)T\([0-9]*\):\([0-9]*\):\([0-9]*\).*/\1-\2\3\4/p' | sort | tail -1
}

# mtime_age_days <path>: whole days since the path was modified. Empty when it is absent.
mtime_age_days() {
  [ -e "$1" ] || return 0
  _m=$(stat -f %m "$1" 2>/dev/null) || return 0
  printf '%s' $((($(now_epoch) - _m) / 86400))
}

# plist_named <dir> <pattern>: the first file NAME in <dir> that matches the pattern (case blind). Never opened.
plist_named() { _r=$(rootfs); ls "$_r$1" 2>/dev/null | grep -i "$2" | head -1; }
