#!/bin/sh
# install-guest.sh: put the lifeboat and the guest link daemon into a macOS guest VM (docs/parts/guestlink.md,
# docs/parts/lifeboat.md "Guest mode and the host hint"). Run it as root INSIDE the guest.
#
#   install-guest.sh --bin-dir DIR --uid N [--policy FILE] [--host-hint PATH] [--root DIR] [--plist-dir DIR] [--no-load]
#   install-guest.sh --uninstall [--root DIR] [--plist-dir DIR] [--no-load]
#
#   --bin-dir DIR     where `bold-lifeboat` and `bold-guestlink` are (built for the guest's CPU)
#   --uid N           the guest's login user: the only uid the lifeboat may act on (never 0)
#   --policy FILE     an owner policy file (docs/parts/lifeboat.md, "The policy file"). Copied to ROOT/policy.json and
#                     given to uid N; the app may rewrite it later. Without it the lifeboat demotes nothing.
#   --host-hint PATH  the hint file the link daemon writes and the lifeboat reads (default ROOT/hint.json)
#   --root DIR        the install folder (default /Library/BoldOS-guest)
#   --plist-dir DIR   where the two plists go (default /Library/LaunchDaemons)
#   --no-load         write the files only: no launchctl, no chown (tests, and a dry look before a real install)
#   --uninstall       set the rules to dry run, wait for the lifeboat to lift its demotions, boot out both jobs, and
#                     remove everything this script wrote
#
# What it writes:
#   ROOT/bin/bold-lifeboat, ROOT/bin/bold-guestlink
#   ROOT/rules.json   dry-run, uids [N], "ballast": null, "guest": "yes", host and hints paths; no last_resort key
#   ROOT/state/       the lifeboat's state folder; ROOT/logs/ the two jobs' output
#   PLISTDIR/co.boldos.guest.lifeboat.plist and PLISTDIR/co.boldos.guestlink.plist (root LaunchDaemons)
# The rules start in DRY RUN. The last-resort tier (any uid) is ARMED: the rules leave out `last_resort`, so a guest
# takes the host default (docs/decisions.md, "The last-resort tier is armed by default"). In a guest nothing else
# stops a swap runaway. To arm the uid tier, edit ROOT/rules.json on purpose.
#
# Plists are rendered here, in the shape of `render_lifeboat` in scripts/release/pkg/plists.sh (a guest has no
# BoldOS pkg, so there is no names.sh to source). Exit codes: 0 ok, 1 an error, 64 a bad command line.
set -eu

ROOT=/Library/BoldOS-guest
PLISTDIR=/Library/LaunchDaemons
LB_LABEL=co.boldos.guest.lifeboat
GL_LABEL=co.boldos.guestlink
BIN_DIR="" UID_N="" POLICY="" HINT="" UNINSTALL=0 NOLOAD=0

die() { echo "install-guest: $*" >&2; exit 1; }
usage() { sed -n '2,/^set -eu/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//' >&2; exit 64; }

while [ $# -gt 0 ]; do
  case "$1" in
    --bin-dir) [ $# -ge 2 ] || usage; BIN_DIR=$2; shift 2 ;;
    --uid) [ $# -ge 2 ] || usage; UID_N=$2; shift 2 ;;
    --policy) [ $# -ge 2 ] || usage; POLICY=$2; shift 2 ;;
    --host-hint) [ $# -ge 2 ] || usage; HINT=$2; shift 2 ;;
    --root) [ $# -ge 2 ] || usage; ROOT=$2; shift 2 ;;
    --plist-dir) [ $# -ge 2 ] || usage; PLISTDIR=$2; shift 2 ;;
    --no-load) NOLOAD=1; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    *) usage ;;
  esac
done
: "${HINT:=$ROOT/hint.json}"

case "$ROOT$HINT$PLISTDIR" in
  *'"'*|*'<'*|*'>'*|*'&'*|*' '*) die "a path with a quote, a space, < > or & is not supported" ;;
esac
case "$ROOT" in /?*) ;; *) die "--root must be an absolute path" ;; esac
case "$HINT" in /?*) ;; *) die "--host-hint must be an absolute path" ;; esac

if [ "$NOLOAD" -eq 0 ] && [ "$(id -u)" -ne 0 ]; then die "run as root (or use --no-load to only write the files)"; fi

LB_PLIST=$PLISTDIR/$LB_LABEL.plist
GL_PLIST=$PLISTDIR/$GL_LABEL.plist

render_lifeboat() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LB_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$ROOT/bin/bold-lifeboat</string>
    <string>daemon</string>
    <string>--rules</string><string>$ROOT/rules.json</string>
    <string>--state</string><string>$ROOT/state</string>
  </array>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
  <key>WorkingDirectory</key><string>/</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-20</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>256</integer></dict>
  <key>StandardOutPath</key><string>$ROOT/logs/lifeboat.stdout</string>
  <key>StandardErrorPath</key><string>$ROOT/logs/lifeboat.stderr</string>
</dict>
</plist>
EOF
}

render_guestlink() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$GL_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$ROOT/bin/bold-guestlink</string>
    <string>daemon</string>
    <string>--state</string><string>$ROOT/state</string>
    <string>--hint</string><string>$HINT</string>
  </array>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
  <key>WorkingDirectory</key><string>/</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>256</integer></dict>
  <key>StandardOutPath</key><string>$ROOT/logs/guestlink.stdout</string>
  <key>StandardErrorPath</key><string>$ROOT/logs/guestlink.stderr</string>
</dict>
</plist>
EOF
}

# The rules text. `hints` only with a policy. No `last_resort` key: a guest takes the host default, which is armed
# (owner decision 2026-12-12). It was "dry-run" here until 2026-12-19.
render_rules() {
  hints=""
  if [ -n "$POLICY" ]; then hints=",\"hints\":{\"path\":\"$ROOT/policy.json\",\"uid\":$UID_N}"; fi
  printf '{"v":1,"mode":"dry-run","uids":[%s],"ballast":null,"guest":"yes","host":{"path":"%s"}%s}\n' \
    "$UID_N" "$HINT" "$hints"
}

# put FILE MODE: the file from stdin, written to a temp file beside it, then renamed.
put() {
  _f=$1 _m=$2
  _t="$_f.tmp.$$"
  cat > "$_t"
  chmod "$_m" "$_t"
  mv -f "$_t" "$_f"
}

load() { # load PLIST LABEL: bootstrap into the system domain; boot out an older copy first
  [ "$NOLOAD" -eq 1 ] && return 0
  launchctl bootout "system/$2" >/dev/null 2>&1 || true
  launchctl bootstrap system "$1" || die "launchctl bootstrap $1 failed"
}

unload() { # unload LABEL
  [ "$NOLOAD" -eq 1 ] && return 0
  launchctl bootout "system/$1" >/dev/null 2>&1 || true
}

if [ "$UNINSTALL" -eq 1 ]; then
  # A stopped lifeboat leaves its demotions in place: set dry run so it lifts them first, and wait for it.
  if [ -f "$ROOT/rules.json" ]; then
    sed 's/"mode" *: *"armed"/"mode":"dry-run"/' "$ROOT/rules.json" | put "$ROOT/rules.json" 644
    if [ "$NOLOAD" -eq 0 ] && [ -f "$ROOT/state/status.json" ]; then
      n=0
      while [ "$n" -lt 60 ] && ! grep -q '"demoted":0' "$ROOT/state/status.json" 2>/dev/null; do
        sleep 1; n=$((n + 1))
      done
      [ "$n" -lt 60 ] || echo "install-guest: the lifeboat still holds demotions after 60 s; going on" >&2
    fi
  fi
  unload "$GL_LABEL"
  unload "$LB_LABEL"
  rm -f "$GL_PLIST" "$LB_PLIST"
  # Only what this script wrote: the folder goes when it holds nothing else.
  rm -f "$ROOT/bin/bold-lifeboat" "$ROOT/bin/bold-guestlink" "$ROOT/rules.json" "$ROOT/policy.json" "$HINT" \
    "$ROOT"/logs/lifeboat.stdout "$ROOT"/logs/lifeboat.stderr "$ROOT"/logs/guestlink.stdout "$ROOT"/logs/guestlink.stderr
  rm -rf "$ROOT/state"
  rmdir "$ROOT/bin" "$ROOT/logs" "$ROOT" 2>/dev/null || true
  echo "install-guest: removed"
  exit 0
fi

# ---- install ----
[ -n "$BIN_DIR" ] && [ -n "$UID_N" ] || usage
case "$UID_N" in ''|*[!0-9]*) die "--uid must be a number" ;; esac
[ "$UID_N" -ne 0 ] || die "--uid 0 is never in scope"
for b in bold-lifeboat bold-guestlink; do
  [ -f "$BIN_DIR/$b" ] && [ -x "$BIN_DIR/$b" ] || die "$BIN_DIR/$b is not an executable file"
done
if [ -n "$POLICY" ]; then [ -f "$POLICY" ] || die "--policy $POLICY is not a file"; fi

mkdir -p "$ROOT/bin" "$ROOT/state" "$ROOT/logs" "$PLISTDIR"
chmod 755 "$ROOT" "$ROOT/bin" "$ROOT/state" "$ROOT/logs"
for b in bold-lifeboat bold-guestlink; do
  put "$ROOT/bin/$b" 755 < "$BIN_DIR/$b"
done
if [ -n "$POLICY" ]; then
  put "$ROOT/policy.json" 644 < "$POLICY"
  # The rules name uid N as the policy's owner: the lifeboat refuses a policy file that another uid owns.
  if [ "$(id -u)" -eq 0 ]; then chown "$UID_N" "$ROOT/policy.json"; else echo "install-guest: not root: policy.json not given to uid $UID_N" >&2; fi
fi
render_rules | put "$ROOT/rules.json" 644
if [ "$(id -u)" -eq 0 ]; then
  chown -R root:wheel "$ROOT/bin" "$ROOT/rules.json"
  chown root:wheel "$ROOT" "$ROOT/state" "$ROOT/logs"
fi
render_lifeboat | put "$LB_PLIST" 644
render_guestlink | put "$GL_PLIST" 644
if [ "$(id -u)" -eq 0 ]; then chown root:wheel "$LB_PLIST" "$GL_PLIST"; fi
if command -v plutil >/dev/null 2>&1; then
  plutil -lint "$LB_PLIST" "$GL_PLIST" >/dev/null || die "a plist did not lint"
fi
# The rules must pass the daemon's own check before anything starts.
"$ROOT/bin/bold-lifeboat" check-rules "$ROOT/rules.json" || die "the rules file was refused by bold-lifeboat check-rules"
load "$LB_PLIST" "$LB_LABEL"
load "$GL_PLIST" "$GL_LABEL"
echo "install-guest: installed in $ROOT (dry run). Check: $ROOT/bin/bold-lifeboat check-rules $ROOT/rules.json; status in $ROOT/state/status.json"
