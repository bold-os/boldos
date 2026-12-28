#!/bin/sh
# tests/pkg-scripts.sh: run the pkg's preinstall, postinstall and uninstall against a fake root, as a normal user.
#
#   BOLD_TEST_DESTROOT=<tmp dir> prefixes every path; dscl, launchctl, pkgutil, sysctl, sw_vers, df and ps are fakes
#   on PATH. Nothing here touches the real system, runs sudo or runs installer. What this cannot show (real dscl,
#   real chown, launchd, the Installer's environment) is the VM test: docs/pkg-vm-test.md.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/scripts/release/pkg"
T=$(mktemp -d "${TMPDIR:-/tmp}/boldos-pkgtest.XXXXXX")
[ -n "${KEEP:-}" ] && echo "pkg-scripts: keeping $T" || trap 'rm -rf "$T"' EXIT
FAKE="$T/fake"; DR="$T/root"; SCRIPTS="$T/scripts"
mkdir -p "$FAKE/bin" "$DR" "$SCRIPTS"
cp "$SRC/lib.sh" "$SRC/names.sh" "$SRC/plists.sh" "$SRC/preinstall" "$SRC/postinstall" "$SRC/uninstall" "$SCRIPTS/"
chmod +x "$SCRIPTS"/*
AS="$DR/Library/Application Support/BoldOS"
ME=$(id -un)

pass=0; failn=0
ok() { pass=$((pass + 1)); echo "ok   - $1"; }
bad() { failn=$((failn + 1)); echo "FAIL - $1"; }
check() { if "$@"; then :; else return 1; fi; }
expect() { _d=$1; shift; if "$@"; then ok "$_d"; else bad "$_d"; fi; }

# ---- the fakes
w() { cat > "$FAKE/bin/$1"; chmod +x "$FAKE/bin/$1"; }
w dscl <<'EOF'
#!/bin/sh
# fake dscl: users and groups live in $FAKE/users and $FAKE/groups as "name id" lines. A record made without its id
# yet is "name -": as on macOS, `-create /Users/<name>` makes a record with no UniqueID, which has no uid until set.
shift   # the "."
op=$1; shift
tab() { [ "$1" = Users ] && echo "$FAKE/users" || echo "$FAKE/groups"; }
case "$op" in
  # DSCL_LIST_FAIL=1: the directory service does not answer a listing. A record without the key is its name alone.
  -list) [ -n "${DSCL_LIST_FAIL:-}" ] && exit 69; f=$(tab "$(basename "$1")"); awk '$2 == "-" {print $1; next} {print}' "$f" ;;
  -read) kind=$(basename "$(dirname "$1")"); n=$(basename "$1"); f=$(tab "$kind")
         # DSCL_READ_FAIL=<name>: a read of that record fails another way than "no such record"
         [ "${DSCL_READ_FAIL:-}" = "$n" ] && { echo "<main> DS Error: -14140 (eDSCannotAccessSession)" >&2; exit 70; }
         v=$(awk -v n="$n" '$1==n{print $2}' "$f")
         [ -n "$v" ] || { echo "<dscl_cmd> DS Error: -14136 (eDSRecordNotFound)" >&2; exit 56; }
         [ "${2:-}" = RecordName ] && { echo "RecordName: $n"; exit 0; }
         # a GeneratedUID made from the name: it stays when the id changes, as macOS keeps it
         [ "${2:-}" = GeneratedUID ] && { printf '%s' "$kind/$n" | cksum | awk '{printf "GeneratedUID: ABCDEF00-0000-0000-0000-%012d\n", $1}'; exit 0; }
         [ "${2:-}" = NFSHomeDirectory ] && { awk -v n="$n" '$1==n{print "NFSHomeDirectory: " $2}' "$FAKE/homes" 2>/dev/null; exit 0; }
         [ "$v" = - ] && { echo "No such key: ${2:-UniqueID}" >&2; exit 181; }
         [ "$kind" = Users ] && echo "UniqueID: $v" || echo "PrimaryGroupID: $v" ;;
  -create) kind=$(basename "$(dirname "$1")"); n=$(basename "$1"); f=$(tab "$kind")
         if [ $# -eq 1 ]; then
           r=no; [ -f "$BOLD_TEST_DESTROOT/Library/Application Support/BoldOS/receipts/$(echo "$kind" | sed 's/s$//' | tr 'A-Z' 'a-z')-$n.json" ] && r=yes
           echo "create $kind $n receipt=$r" >> "$FAKE/dscl.log"
           awk -v n="$n" '$1==n{x=1}END{exit !x}' "$f" || echo "$n -" >> "$f"
         else
           # DSCL_CREATE_FAIL="<Users|Groups> <key>": dscl refuses to set that attribute of that kind
           [ "${DSCL_CREATE_FAIL:-}" = "$kind $2" ] && { echo "refused $kind $n $2" >> "$FAKE/dscl.log"; exit 40; }
           # DSCL_KEEP=1: macOS 27 over ssh refuses a new write of a home or a UniqueID that the user has, also the same value
           if [ "$kind" = Users ]; then case "$2" in
             UniqueID) [ -n "${DSCL_KEEP:-}" ] && awk -v n="$n" '$1==n && $2!="-"{x=1}END{exit !x}' "$f" && { echo "DS Error: -14120 (eDSPermissionError)" >&2; exit 40; } ;;
             NFSHomeDirectory) [ -n "${DSCL_KEEP:-}" ] && grep -q "^$n " "$FAKE/homes" 2>/dev/null && { echo "DS Error: -14120 (eDSPermissionError)" >&2; exit 40; }
               { grep -v "^$n " "$FAKE/homes" 2>/dev/null; echo "$n $3"; } > "$FAKE/homes.t"; mv "$FAKE/homes.t" "$FAKE/homes" ;;
           esac; fi
           echo "set $kind $n $2 $3" >> "$FAKE/dscl.log"
           case "$2" in UniqueID|PrimaryGroupID) [ "$2" = PrimaryGroupID ] && [ "$kind" = Users ] && exit 0
             awk -v n="$n" -v v="$3" '$1==n{$2=v}1' "$f" > "$f.t" && mv "$f.t" "$f" ;; esac
         fi ;;
  -merge) echo "merge $1 $*" >> "$FAKE/dscl.log" ;;
  -delete) kind=$(basename "$(dirname "$1")"); n=$(basename "$1"); f=$(tab "$kind")
         echo "delete $kind $n" >> "$FAKE/dscl.log"
         # DSCL_DELETE_FAIL=1: macOS 27 as root refuses every account delete
         [ -n "${DSCL_DELETE_FAIL:-}" ] && { echo "<main> delete status: eDSPermissionError DS Error: -14120 (eDSPermissionError)" >&2; exit 40; }
         # DSCL_DELETE_FAIL_USER=<name>: only that account is refused (a partial delete)
         [ "${DSCL_DELETE_FAIL_USER:-}" = "$n" ] && { echo "<main> delete status: eDSPermissionError" >&2; exit 40; }
         [ "$kind" = Users ] && [ -f "$FAKE/homes" ] && { grep -v "^$n " "$FAKE/homes" > "$FAKE/homes.t"; mv "$FAKE/homes.t" "$FAKE/homes"; }
         awk -v n="$n" '$1!=n' "$f" > "$f.t"; mv "$f.t" "$f" ;;
esac
EOF
w launchctl <<'EOF'
#!/bin/sh
echo "$*" >> "$FAKE/launchctl-all.log"
case "$1" in
  list) printf 'PID\tStatus\tLabel\n'; while read -r l; do printf -- '-\t0\t%s\n' "$l"; done < "$FAKE/loaded" ;;
  # like the real one: 113 = no such service; $FAKE/print-fails names labels whose print fails another way
  print) grep -qx "${2#system/}" "$FAKE/print-fails" 2>/dev/null && exit 5
         if grep -qx "${2#system/}" "$FAKE/print-fails-once" 2>/dev/null; then rm -f "$FAKE/print-fails-once"; exit 5; fi
         if grep -qx "$2" "$FAKE/print-ends" 2>/dev/null; then
           [ -e "$FAKE/print-ends2" ] && { rm -f "$FAKE/print-ends2"; exit 0; }
           grep -vx "$2" "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"; rm -f "$FAKE/print-ends"; exit 0; fi
         grep -qx "${2#system/}" "$FAKE/loaded" && exit 0; exit 113 ;;
  bootstrap) echo "bootstrap $(basename "$3" .plist)" >> "$FAKE/launchctl.log"; basename "$3" .plist >> "$FAKE/loaded" ;;
  bootout) echo "bootout ${2#system/}" >> "$FAKE/launchctl.log"
           grep -qx "${2#system/}" "$FAKE/loaded" || exit 3   # like launchd: no such job to boot out
           # $FAKE/slow names a job that is still ending when launchctl gives up: it is gone after two more prints
           if grep -qx "$2" "$FAKE/slow" 2>/dev/null; then mv "$FAKE/slow" "$FAKE/print-ends"; echo again > "$FAKE/print-ends2"; exit 37; fi
           grep -vx "${2#system/}" "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded" ;;
esac
exit 0
EOF
# What an install on the owner's own Mac must never run (own-Mac B4d): each logs its argv and exits 1.
for n in crontab npm node brew nvm; do
  printf '#!/bin/sh\necho "%s $*" >> "$FAKE/forbidden.log"\nexit 1\n' "$n" > "$FAKE/bin/$n"; chmod +x "$FAKE/bin/$n"
done
w pkgutil <<'EOF'
#!/bin/sh
# --pkgs lists the receipts the Installer would hold: the first pkg's id, two release ids, and a stranger's
if [ "$1" = --pkgs ]; then printf 'com.boldos.pkg\ncom.boldos.release.9.9.9\nco.boldos.release.9.9.10\ncom.example.other\n'; exit 0; fi
echo "pkgutil $*" >> "$FAKE/pkgutil.log"
EOF
w sysctl <<'EOF'
#!/bin/sh
case "$2" in
  hw.optional.arm64) cat "$FAKE/arm64" ;;
  kern.bootsessionuuid) echo 8F3A21C0-5B7E-4C11-9D2A-0E6F1B2C3D4E ;;
  kern.boottime) echo "{ sec = $(( $(date +%s) - 3600 )), usec = 0 } fake" ;;
esac
EOF
w sw_vers <<'EOF'
#!/bin/sh
cat "$FAKE/macos"
EOF
w df <<'EOF'
#!/bin/sh
printf 'Filesystem 1024-blocks Used Available Capacity Mounted\n/dev/fake 1 1 %s 1%% /\n' "$(cat "$FAKE/free")"
EOF
w ps <<'EOF'
#!/bin/sh
# the installer's ancestry: first the root script's parent (root), then a user; ps.rootonly: root all the way up (helperd)
[ -f "$FAKE/ps.rootonly" ] && { echo "1 0"; exit 0; }
n=$(cat "$FAKE/ps.n" 2>/dev/null || echo 0); echo $((n + 1)) > "$FAKE/ps.n"
if [ "$n" -eq 0 ]; then echo "4242 0"; else echo "1 $(id -u)"; fi
EOF
w stat <<'EOF'
#!/bin/sh
# the console user: $FAKE/console when it exists (a headless box: root at the login window), else the real stat
if [ "$*" = "-f %Su /dev/console" ] && [ -f "$FAKE/console" ]; then cat "$FAKE/console"; exit 0; fi
# $FAKE/owners: "<uid> <path>" lines; -f %u <path> answers that uid (a file of an account that no longer exists)
if [ "$1 $2" = "-f %u" ] && [ -f "$FAKE/owners" ]; then
  u=$(awk -v p="$3" 'substr($0, index($0, " ") + 1) == p {print $1}' "$FAKE/owners")
  [ -n "$u" ] && { echo "$u"; exit 0; }
fi
exec /usr/bin/stat "$@"
EOF
w pgrep <<'EOF'
#!/bin/sh
# fake pgrep -u|-U <uid>: the pids in $FAKE/procs ("uid pid" lines). A signal the uninstall logged to .meta.log
# ends them, except a TERM to a uid listed in $FAKE/stubborn (only KILL ends those).
[ "$1" = -u ] || [ "$1" = -U ] || exit 2
m="$BOLD_TEST_DESTROOT/.meta.log"
grep -qx "signal KILL uid $2 .*" "$m" 2>/dev/null && exit 1
grep -qx "signal TERM uid $2 .*" "$m" 2>/dev/null && ! grep -qx "$2" "$FAKE/stubborn" 2>/dev/null && exit 1
out=$(awk -v u="$2" '$1==u{print $2}' "$FAKE/procs" 2>/dev/null)
[ -n "$out" ] || exit 1
echo "$out"
EOF
w pkill <<'EOF'
#!/bin/sh
# a tripwire: with a fake root the uninstall must never call pkill
echo "pkill $*" >> "$FAKE/pkill.log"
EOF
export FAKE BOLD_TEST_DESTROOT="$DR"
PATH="$FAKE/bin:$PATH"; export PATH

reset_fakes() {
  echo 1 > "$FAKE/arm64"; echo 26.1 > "$FAKE/macos"; echo 104857600 > "$FAKE/free"
  printf '%s 501\nroot 0\n' "$ME" > "$FAKE/users"; echo "wheel 0" > "$FAKE/groups"; : > "$FAKE/loaded"
  : > "$FAKE/dscl.log"; : > "$FAKE/launchctl.log"; : > "$FAKE/pkgutil.log"; rm -f "$FAKE/ps.n" "$FAKE/homes"
  : > "$FAKE/procs"; : > "$FAKE/stubborn"; : > "$FAKE/pkill.log"
}
make_payload() {  # <version>
  r="$DR/Library/BoldOS/releases/$1"
  mkdir -p "$r/bin" "$r/libexec" "$r/modules/demo" "$DR/Library/BoldOS/bin" "$r/share/anchor"
  echo ABCDE12345 > "$r/share/anchor/team_id"; echo https://example.com/feed.json > "$r/share/anchor/feed_url"
  echo "$1" > "$SCRIPTS/VERSION"
  mkdir -p "$r/share"; cp "$ROOT/share/AGENTS.md" "$r/share/AGENTS.md"
  printf '{"name":"demo","commands":{"remove":"remove.sh"}}\n' > "$r/modules/demo/module.json"
  printf '#!/bin/sh\necho ran > "%s/remove.marker"\n' "$T" > "$r/modules/demo/remove.sh"
  fake_app "$r/BoldOS.app" co.boldos.BoldOS "$1"
}
fake_app() {  # <dir> <bundle id> <version>: just enough of a bundle for is_our_app
  mkdir -p "$1/Contents/MacOS"
  printf '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>%s</string><key>CFBundleVersion</key><string>%s</string></dict></plist>\n' "$2" "$3" > "$1/Contents/Info.plist"
}
snap() { ( cd "$DR" && find . | sort && find . -type f -exec cksum {} + | sort ) 2>/dev/null; }
pre() { sh "$SCRIPTS/preinstall" 2>"$T/err"; }
post() { rm -f "$FAKE/ps.n"; sh "$SCRIPTS/postinstall" 2>>"$T/err"; }
fresh_install() { reset_fakes; rm -rf "$DR"; mkdir -p "$DR"; rm -f "$T/remove.marker"; make_payload 9.9.9; rm -f "$FAKE/ps.n"; pre && post; }

# ---- 1. a refusal changes nothing
reset_fakes; make_payload 9.9.9
echo 0 > "$FAKE/arm64"; echo 15.4 > "$FAKE/macos"
before=$(snap)
pre; rc=$?
expect "refusal: Intel and macOS 15 make preinstall exit non-zero" [ "$rc" -ne 0 ]
expect "refusal: both reasons are named on stderr" sh -c "grep -q 'Apple silicon' '$T/err' && grep -q 'older than the floor' '$T/err'"
expect "refusal: the fake root is byte-identical afterwards" [ "$before" = "$(snap)" ]
# The Intel package (its names.sh as build-pkg writes it): Apple silicon and macOS 11 are refused, a 2014 Mac on 12 is not.
cp "$SCRIPTS/names.sh" "$T/names.arm64"
sed -e 's/^PKG_ARCH=.*/PKG_ARCH=x86_64/' -e "s/^MIN_MACOS_MAJOR=.*/MIN_MACOS_MAJOR=$(sed -n 's/^MIN_MACOS_MAJOR_INTEL=//p' "$T/names.arm64")/" "$T/names.arm64" > "$SCRIPTS/names.sh"
echo 1 > "$FAKE/arm64"; echo 26.1 > "$FAKE/macos"; before=$(snap)
pre; rc=$?
expect "Intel package: refused on Apple silicon, and nothing changes" sh -c "[ $rc -ne 0 ] && grep -q 'with an Intel processor' '$T/err'"
expect "Intel package: the refusal changed nothing" [ "$before" = "$(snap)" ]
: > "$FAKE/arm64"; echo 11.7 > "$FAKE/macos"
pre; rc=$?
expect "Intel package: refused on macOS 11" sh -c "[ $rc -ne 0 ] && grep -q 'older than the floor, macOS 12' '$T/err'"
echo 12.7.6 > "$FAKE/macos"
pre; rc=$?
expect "Intel package: taken by an Intel Mac on macOS 12" [ "$rc" -eq 0 ]
expect "Intel package: pre-install.json says x86_64" grep -q '"arch":"x86_64"' "$DR/Library/Application Support/BoldOS/pre-install.json"
cp "$T/names.arm64" "$SCRIPTS/names.sh"; rm -rf "$DR"; mkdir -p "$DR"; reset_fakes; make_payload 9.9.9
echo 1 > "$FAKE/arm64"; echo 26.0 > "$FAKE/macos"; mkdir -p "$DR/usr/local/bin"; echo foreign > "$DR/usr/local/bin/boldos"
pre; rc=$?
expect "refusal: a foreign /usr/local/bin/boldos is refused" [ "$rc" -ne 0 ]
rm -f "$DR/usr/local/bin/boldos"
fake_app "$DR/Applications/BoldOS.app" com.example.other 1
pre; rc=$?
expect "refusal: a foreign /Applications/BoldOS.app is refused" sh -c "[ $rc -ne 0 ] && grep -q 'BoldOS.app exists and is not' '$T/err'"
rm -rf "$DR/Applications"

# ---- 2. fail closed without a fake root
( unset BOLD_TEST_DESTROOT; sh "$SCRIPTS/postinstall" >/dev/null 2>&1 ); rc=$?
expect "fail closed: no BOLD_TEST_DESTROOT and not root exits 77" [ "$rc" -eq 77 ]

# ---- 3. a fresh install
fresh_install; rc=$?
cp "$DR/.meta.log" "$T/fresh.meta.log"
expect "fresh install: preinstall and postinstall exit 0" [ "$rc" -eq 0 ]
expect "fresh install: pre-install.json is written" [ -f "$AS/pre-install.json" ]
expect "receipts before users: every dscl create saw its receipt" sh -c "[ \$(grep -c 'receipt=yes' '$FAKE/dscl.log') -eq 3 ] && ! grep -q 'receipt=no' '$FAKE/dscl.log'"
expect "role ids are in 900-999 (never 200-400, where Apple adds accounts), two users (no _boldlog since 2026-12-14) and a group" sh -c "awk 'NR>2{n++; if(\$2<900||\$2>999)x=1}END{exit (x||n!=2)}' '$FAKE/users' && awk 'NR>1{n++; if(\$2<900||\$2>999)x=1}END{exit (x||n!=1)}' '$FAKE/groups'"
expect "every user attribute is set, as BoldOS sets it, before its UniqueID (a cut-short account has no uid); _boldctl is whole and hidden" sh -c "
  for u in _boldsvc:'BoldOS service':/var/boldos _boldweb:'BoldOS dashboard':/var/boldos-web; do n=\${u%%:*}; rest=\${u#*:}; real=\${rest%%:*}; home=\${rest#*:}
    got=\$(grep \"^set Users \$n \" '$FAKE/dscl.log' | cut -d' ' -f4- | sed 's/ [0-9][0-9][0-9][0-9]*\$/ N/' | tr '\n' '|')
    [ \"\$got\" = \"UserShell /usr/bin/false|RealName \$real|PrimaryGroupID N|NFSHomeDirectory \$home|IsHidden 1|Password *|UniqueID N|\" ] || { echo \"\$n: \$got\" >&2; exit 1; }
    grep -qx \"set Users \$n PrimaryGroupID 4294967294\" '$FAKE/dscl.log' || exit 1; done
  [ \"\$(grep '^set Groups _boldctl ' '$FAKE/dscl.log' | cut -d' ' -f4 | tr '\n' ' ')\" = 'RealName PrimaryGroupID Password IsHidden ' ]"
expect "each account's receipt records the id it was given, as made by this install, and its GeneratedUID" sh -c "
  svc=\$(awk '\$1==\"_boldsvc\"{print \$2}' '$FAKE/users'); web=\$(awk '\$1==\"_boldweb\"{print \$2}' '$FAKE/users')
  ctl=\$(awk '\$1==\"_boldctl\"{print \$2}' '$FAKE/groups')
  grep -q \"\\\"uid\\\":\$svc,\\\"id_baseline\\\":\\\"created\\\",\\\"guid\\\":\\\"ABCDEF00-\" '$AS/receipts/user-_boldsvc.json' &&
  grep -q \"\\\"uid\\\":\$web,\\\"id_baseline\\\":\\\"created\\\"\" '$AS/receipts/user-_boldweb.json' &&
  grep -q \"\\\"gid\\\":\$ctl,\\\"id_baseline\\\":\\\"created\\\"\" '$AS/receipts/group-_boldctl.json'"
expect "install.jsonl lines carry the envelope, src install, and a rising seq" sh -c "
  n=\$(wc -l < '$AS/install.jsonl'); [ \$n -ge 8 ] &&
  [ \$(grep -c '^{\"v\":1,\"ts\":\"[0-9T:.Z-]*\",\"mono\":[0-9]*,\"mono_est\":true,\"boot\":\"[^\"]*\",\"src\":\"install\",\"seq\":[0-9]*,\"pid\":[0-9]*,\"id\":\"install.step\",\"sev\":\"[a-z]*\",\"msg\":\"[^\"]*\",\"data\":{.*}}\$' '$AS/install.jsonl') -eq \$n ] &&
  [ \"\$(sed -n 's/.*\"seq\":\([0-9]*\),.*/\1/p' '$AS/install.jsonl' | tr '\n' ' ')\" = \"\$(seq 1 \$n | tr '\n' ' ')\" ]"
expect "AGENTS.md is copied from the release, root-owned 0644, with a receipt written first" sh -c "
  cmp -s '$ROOT/share/AGENTS.md' '$AS/AGENTS.md' && grep -q '^0644 root:wheel /Library/Application Support/BoldOS/AGENTS.md\$' '$DR/.meta.log' &&
  grep -q '\"kind\":\"file\",\"id\":\"AGENTS.md\"' '$AS/receipts/file-AGENTS.md.json'"
expect "BoldOS.app is copied to /Applications (a directory, not a link), with a receipt" sh -c "
  [ -d '$DR/Applications/BoldOS.app' ] && [ ! -L '$DR/Applications/BoldOS.app' ] && [ -f '$AS/receipts/bundle-BoldOS.app.json' ] &&
  grep -q '<string>9.9.9</string>' '$DR/Applications/BoldOS.app/Contents/Info.plist'"
expect "each plist names BoldOS.app in AssociatedBundleIdentifiers (Login Items shows its name and icon)" sh -c "
  for n in helperd web supd rootsupd appsupd lifeboat; do plutil -extract AssociatedBundleIdentifiers.0 raw '$DR/Library/LaunchDaemons/co.boldos.'\$n.plist | grep -qx co.boldos.BoldOS || exit 1; done"
expect "state is needs_decisions" grep -q '"state":"needs_decisions"' "$AS/status.json"
expect "status.json names no release (an update switch never rewrites it; current is the truth)" sh -c "! grep -q '\"version\"' '$AS/status.json'"
expect "status.json: installed_at and state_at are the same time on a fresh install; no old ts" sh -c "
  i=\$(sed -n 's/.*\"installed_at\":\"\([^\"]*\)\".*/\1/p' '$AS/status.json'); a=\$(sed -n 's/.*\"state_at\":\"\([^\"]*\)\".*/\1/p' '$AS/status.json')
  [ -n \"\$i\" ] && [ \"\$i\" = \"\$a\" ] && ! grep -q '\"ts\"' '$AS/status.json'"
expect "current points at the release" [ "$(readlink "$DR/Library/BoldOS/current")" = "releases/9.9.9" ]
expect "the update anchor is installed from the release" sh -c "[ \"\$(cat '$DR/Library/BoldOS/anchor/team_id')\" = ABCDE12345 ] && grep -q '^0644 root:wheel /Library/BoldOS/anchor/feed_url\$' '$DR/.meta.log'"
expect "the six plists lint and name their users (the lifeboat and the root and apps supervisors name none: they run as root)" sh -c "
  for n in helperd web supd rootsupd appsupd lifeboat; do plutil -lint '$DR/Library/LaunchDaemons/co.boldos.'\$n.plist >/dev/null || exit 1; done
  grep -q '<string>_boldweb</string>' '$DR/Library/LaunchDaemons/co.boldos.web.plist' && grep -q '<string>_boldsvc</string>' '$DR/Library/LaunchDaemons/co.boldos.supd.plist' &&
  ! grep -q UserName '$DR/Library/LaunchDaemons/co.boldos.lifeboat.plist' && ! grep -q UserName '$DR/Library/LaunchDaemons/co.boldos.rootsupd.plist' &&
  ! grep -q UserName '$DR/Library/LaunchDaemons/co.boldos.appsupd.plist'"
expect "rootsupd: the root supervisor tree runs bold-sup as tree root on /var/boldos-root with its own registry, and only root may change state" sh -c "
  p='$DR/Library/LaunchDaemons/co.boldos.rootsupd.plist'
  [ \"\$(plutil -extract ProgramArguments.0 raw \"\$p\")\" = /Library/BoldOS/bin/bold-sup ] &&
  [ \"\$(plutil -extract ProgramArguments.4 raw \"\$p\")\" = --tree ] && [ \"\$(plutil -extract ProgramArguments.5 raw \"\$p\")\" = root ] &&
  [ \"\$(plutil -extract ProgramArguments.7 raw \"\$p\")\" = /var/boldos-root ] &&
  [ \"\$(plutil -extract ProgramArguments.13 raw \"\$p\")\" = '/Library/Application Support/BoldOS/registry/root.json' ] &&
  [ \"\$(plutil -extract ProgramArguments.14 raw \"\$p\")\" = --svc-uid ] && [ \"\$(plutil -extract ProgramArguments.15 raw \"\$p\")\" = 0 ] &&
  [ \"\$(plutil -extract EnvironmentVariables.BOLD_BALLAST_MB raw \"\$p\")\" = 0 ] && [ \"\$(plutil -extract EnvironmentVariables.BOLD_PC_BALLAST_MB raw \"\$p\")\" = 0 ]"
expect "rootsupd: its state is root:wheel and a sibling of /var/boldos; its registry starts empty" sh -c "
  grep -q '^0755 root:wheel /var/boldos-root\$' '$DR/.meta.log' && grep -q '^0755 root:wheel /var/boldos-root/events/sup\$' '$DR/.meta.log' &&
  grep -q '^0755 root:wheel /Library/Application Support/BoldOS/registry/root.d\$' '$DR/.meta.log' && grep -q '\"rows\":\[\]' '$AS/registry/root.json'"
expect "appsupd: the apps tree runs bold-sup as tree apps on /var/boldos-apps with its own registry; its state is root:wheel and its registry starts empty" sh -c "
  p='$DR/Library/LaunchDaemons/co.boldos.appsupd.plist'
  [ \"\$(plutil -extract ProgramArguments.5 raw \"\$p\")\" = apps ] && [ \"\$(plutil -extract ProgramArguments.7 raw \"\$p\")\" = /var/boldos-apps ] &&
  [ \"\$(plutil -extract ProgramArguments.13 raw \"\$p\")\" = '/Library/Application Support/BoldOS/registry/apps.json' ] &&
  [ \"\$(plutil -extract ProgramArguments.15 raw \"\$p\")\" = 0 ] &&
  grep -q '^0755 root:wheel /var/boldos-apps\$' '$DR/.meta.log' && grep -q '^0755 root:wheel /var/boldos-apps/events/sup\$' '$DR/.meta.log' &&
  grep -q '^0755 root:wheel /Library/Application Support/BoldOS/registry/apps.d\$' '$DR/.meta.log' && grep -q '\"rows\":\[\]' '$AS/registry/apps.json'"
expect "supd: the plist passes the _boldsvc uid as --svc-uid (seam A: the supervisor no longer looks the name up)" sh -c "
  svc=\$(awk '\$1==\"_boldsvc\"{print \$2}' '$FAKE/users'); p='$DR/Library/LaunchDaemons/co.boldos.supd.plist'
  [ -n \"\$svc\" ] && [ \"\$(plutil -extract ProgramArguments.14 raw \"\$p\")\" = --svc-uid ] &&
  [ \"\$(plutil -extract ProgramArguments.15 raw \"\$p\")\" = \"\$svc\" ]"
expect "lifeboat: roles.json names the _boldsvc uid, root:wheel 0644; rules.json has no role key (an older lifeboat refuses one)" sh -c "
  svc=\$(dscl . -read /Users/_boldsvc UniqueID | awk '{print \$2}')
  [ \"\$(cat '$AS/lifeboat/roles.json')\" = \"{\\\"v\\\":1,\\\"role_uids\\\":[\$svc]}\" ] &&
  grep -q '^0644 root:wheel /Library/Application Support/BoldOS/lifeboat/roles.json.new\$' '$DR/.meta.log' &&
  ! grep -q role '$AS/lifeboat/rules.json'"
expect "lifeboat: rules.json is written dry-run, scoped to the _boldsvc uid, root:wheel 0644, with a dir receipt" sh -c "
  svc=\$(awk '\$1==\"_boldsvc\"{print \$2}' '$FAKE/users')
  [ \"\$(cat '$AS/lifeboat/rules.json')\" = \"{\\\"v\\\":1,\\\"mode\\\":\\\"dry-run\\\",\\\"uids\\\":[\$svc]}\" ] &&
  grep -q '^0644 root:wheel /Library/Application Support/BoldOS/lifeboat/rules.json\$' '$DR/.meta.log' &&
  grep -q '^0755 root:wheel /Library/Application Support/BoldOS/lifeboat\$' '$DR/.meta.log' &&
  ls '$AS/receipts/' | grep -q '^dir-.*lifeboat'"
expect "lifeboat: the plist runs the daemon on that rules file and state dir" sh -c "
  p='$DR/Library/LaunchDaemons/co.boldos.lifeboat.plist'
  [ \"\$(plutil -extract ProgramArguments.0 raw \"\$p\")\" = /Library/BoldOS/bin/bold-lifeboat ] &&
  [ \"\$(plutil -extract ProgramArguments.1 raw \"\$p\")\" = daemon ] &&
  [ \"\$(plutil -extract ProgramArguments.3 raw \"\$p\")\" = '/Library/Application Support/BoldOS/lifeboat/rules.json' ] &&
  [ \"\$(plutil -extract KeepAlive raw \"\$p\")\" = true ]"
# The drift guard: the update switch renders the same file the way crates/bold-helperd/src/plists.rs does
# (`sh -c '. "$0"; "render_$1"' plists.sh <name>`, ids in the environment). Same ids, byte-identical plists.
id_of() { awk -v n="$1" '$1==n{print $2}' "$FAKE/users"; }
switch_render() {  # <name> <web uid>
  P_OWNER_UID=$(id_of "$ME") P_WEB_UID=$2 P_CTL_GID=$(awk '$1=="_boldctl"{print $2}' "$FAKE/groups") \
    P_SVC_UID=$(id_of _boldsvc) P_SVC_GID=4294967294 sh -c '. "$0"; "render_$1"' "$SCRIPTS/plists.sh" "$1"
}
for n in helperd web supd rootsupd appsupd lifeboat; do
  switch_render "$n" "$(id_of _boldweb)" > "$T/render.$n"
  expect "drift guard: $n plist from a first install equals the switch render" cmp -s "$DR/Library/LaunchDaemons/co.boldos.$n.plist" "$T/render.$n"
done
switch_render helperd 9999 > "$T/render.neg"
expect "drift guard negative control: another web uid is NOT byte-identical" sh -c "! cmp -s '$DR/Library/LaunchDaemons/co.boldos.helperd.plist' '$T/render.neg'"
# The profile (docs/parts/profiles.md): P_PROFILE=appliance is the default, byte for byte; the workstation's plists lint.
for n in helperd web supd rootsupd appsupd lifeboat; do
  P_PROFILE=appliance switch_render "$n" "$(id_of _boldweb)" > "$T/render.app.$n"
  expect "profile: P_PROFILE=appliance renders the same $n plist as no profile" cmp -s "$T/render.$n" "$T/render.app.$n"
done
ws_render() {  # <name>: the owner runs the rows, no dashboard
  P_PROFILE=workstation P_OWNER_UID=501 P_CTL_GID=302 P_SVC_UID=501 P_SVC_GID=20 P_SVC_HOME=/Users/someone \
    P_SVC_ROOT='/Users/someone/Library/Application Support/BoldOS' sh -c '. "$0"; "render_$1"' "$SCRIPTS/plists.sh" "$1"
}
ws_render helperd > "$T/ws.helperd.plist"; ws_render supd_owner > "$T/ws.supd.plist"
expect "profile: the workstation helperd and owner supervisor plists lint" sh -c "plutil -lint '$T/ws.helperd.plist' >/dev/null && plutil -lint '$T/ws.supd.plist' >/dev/null"
expect "profile: the workstation helperd has --profile and --svc-home and no --web-uid" sh -c "
  grep -q '<string>--profile</string><string>workstation</string>' '$T/ws.helperd.plist' &&
  grep -q '<string>--svc-home</string><string>/Users/someone</string>' '$T/ws.helperd.plist' && ! grep -q -- --web-uid '$T/ws.helperd.plist'"
expect "profile: the owner supervisor's uid guard runs the program for the owner only (sh -c, as launchd runs it)" sh -c "
  g=\$(plutil -extract ProgramArguments.2 raw '$T/ws.supd.plist' | sed \"s/501/\$(id -u)/\")
  [ \"\$(/bin/sh -c \"\$g\" /bin/echo ran)\" = ran ] &&
  g2=\$(plutil -extract ProgramArguments.2 raw '$T/ws.supd.plist' | sed 's/501/99999/') && [ -z \"\$(/bin/sh -c \"\$g2\" /bin/echo ran)\" ]"
expect "the control plane runs at launchd's Interactive class, helperd, web and the lifeboat at nice -20, supd at nice -5 (its s6-log and control rows inherit it), none with LowPriorityIO" sh -c "
  for n in helperd web supd lifeboat; do plutil -extract ProcessType raw '$DR/Library/LaunchDaemons/co.boldos.'\$n.plist | grep -qx Interactive || exit 1;
    ! grep -q LowPriorityIO '$DR/Library/LaunchDaemons/co.boldos.'\$n.plist || exit 1; done
  for n in helperd web lifeboat; do plutil -extract Nice raw '$DR/Library/LaunchDaemons/co.boldos.'\$n.plist | grep -qx -- -20 || exit 1; done
  plutil -extract Nice raw '$DR/Library/LaunchDaemons/co.boldos.supd.plist' | grep -qx -- -5"
# The lifeboat is left out of the size cap: it writes nothing to stdout or stderr (no print macro; its own log is
# lifeboat.jsonl with its own cap), so its two files stay empty.
expect "every daemon's stdout has a file beside its stderr file, and the plist lists both for the size cap (BOLD_LAUNCHD_LOGS)" sh -c "
  for n in helperd web supd rootsupd; do p='$DR/Library/LaunchDaemons/co.boldos.'\$n.plist
    o=\$(plutil -extract StandardOutPath raw \"\$p\") && e=\$(plutil -extract StandardErrorPath raw \"\$p\") || exit 1
    [ \"\$o\" != \"\$e\" ] && [ \"\$(dirname \"\$o\")\" = \"\$(dirname \"\$e\")\" ] || exit 1
    [ \"\$(plutil -extract EnvironmentVariables.BOLD_LAUNCHD_LOGS raw \"\$p\")\" = \"\$o:\$e\" ] || exit 1; done"
# negative control: a plist with the stdout key stripped fails the same check
sed '/StandardOutPath/d' "$DR/Library/LaunchDaemons/co.boldos.supd.plist" > "$T/supd.nostdout.plist"
expect "control: a plist without StandardOutPath is caught by that check" sh -c "! plutil -extract StandardOutPath raw '$T/supd.nostdout.plist' >/dev/null 2>&1"
expect "bootstrap order is helperd, web, supd, rootsupd, appsupd, lifeboat" [ "$(tr '\n' ' ' < "$FAKE/launchctl.log")" = "bootstrap co.boldos.helperd bootstrap co.boldos.web bootstrap co.boldos.supd bootstrap co.boldos.rootsupd bootstrap co.boldos.appsupd bootstrap co.boldos.lifeboat " ]
expect "the registry starts empty and the modes follow the file table" sh -c "
  grep -q '\"rows\":\[\]' '$AS/registry/registry.json' && grep -q '^0755 root:wheel /Library/Application Support/BoldOS/registry/registry.d\$' '$DR/.meta.log' && grep -q '^0750 root:_boldctl /Library/Application Support/BoldOS/events/helperd\$' '$DR/.meta.log' &&
  grep -q '^0700 _boldsvc:_boldctl /Library/Application Support/BoldOS/secrets\$' '$DR/.meta.log'"
expect "the sup stream's directory is where the supervisor writes, and no empty event directory is made" sh -c "
  grep -q '^0750 _boldsvc:_boldctl /var/boldos/sup/events/sup\$' '$DR/.meta.log' && [ ! -e '$DR/var/boldos/events' ]"

# ---- 4. a second pkg on a running machine only stages, then hands the switch to helperd
make_payload 9.9.10
R10="$DR/Library/BoldOS/releases/9.9.10"
printf '#!/bin/sh\necho "$*" >> "%s/cli.log"\nexit 0\n' "$T" > "$R10/bin/boldos"; chmod +x "$R10/bin/boldos"
mkdir -p "$R10/share/anchor"; echo ZZZZZ99999 > "$R10/share/anchor/team_id"
rm -rf "$AS/lifeboat"
# an install from before the ids were recorded: its receipt has no uid, and its account keeps an id from 200-400
sed -E 's/,"uid":[0-9]+,"id_baseline":"[a-z]+","guid":"[^"]*"}/}/' "$AS/receipts/user-_boldweb.json" > "$T/r" && mv "$T/r" "$AS/receipts/user-_boldweb.json"
awk '$1=="_boldweb"{$2=301}1' "$FAKE/users" > "$T/u" && mv "$T/u" "$FAKE/users"
svc_rc=$(cat "$AS/receipts/user-_boldsvc.json")
# a gid recorded before the baselines: the upgrade adds the baseline (found), and keeps the gid
sed 's/,"id_baseline":"created"//' "$AS/receipts/group-_boldctl.json" > "$T/r" && mv "$T/r" "$AS/receipts/group-_boldctl.json"
: > "$FAKE/dscl.log"
pre; post; rc=$?
expect "upgrade: _boldctl is hidden on the update path, and a gid without a baseline gets one (found), the gid kept" sh -c "
  grep -qx 'set Groups _boldctl IsHidden 1' '$FAKE/dscl.log' &&
  ctl=\$(awk '\$1==\"_boldctl\"{print \$2}' '$FAKE/groups') && grep -q \"\\\"gid\\\":\$ctl,.*\\\"id_baseline\\\":\\\"found\\\"\" '$AS/receipts/group-_boldctl.json'"
expect "upgrade: roles.json is written on the update path too, even with no lifeboat dir yet (rounds 5 and 6)" [ -s "$AS/lifeboat/roles.json" ]
expect "upgrade: an id the receipt lacks is recorded as the account has it (an old id kept, baseline found), a recorded one is kept" sh -c "
  grep -q '\"uid\":301,\"id_baseline\":\"found\",\"guid\":' '$AS/receipts/user-_boldweb.json' && [ \"\$(cat '$AS/receipts/user-_boldsvc.json')\" = \"\$1\" ] &&
  grep -qx '_boldweb 301' '$FAKE/users'" _ "$svc_rc"
expect "upgrade: stages 9.9.10 and leaves current and launchd alone" sh -c "
  [ $rc -eq 0 ] && grep -q 9.9.10 '$AS/staged.json' && [ \"\$(readlink '$DR/Library/BoldOS/current')\" = releases/9.9.9 ] &&
  [ \$(grep -c bootstrap '$FAKE/launchctl.log') -eq 6 ]"
expect "upgrade: BoldOS.app is replaced by the new release's copy" grep -q '<string>9.9.10</string>' "$DR/Applications/BoldOS.app/Contents/Info.plist"
expect "upgrade: a double-click asks helperd to switch with the new release's CLI" [ "$(cat "$T/cli.log" 2>/dev/null)" = "update apply --json" ]
expect "upgrade: a pinned Team ID is never replaced by a later pkg" [ "$(cat "$DR/Library/BoldOS/anchor/team_id")" = ABCDE12345 ]
mkdir -p "$AS/update"; echo 9.9.10 > "$AS/update/installing"; rm -f "$T/cli.log"
pre; post; rc=$?
expect "upgrade: when helperd runs the Installer, postinstall leaves the switch to it" sh -c "[ $rc -eq 0 ] && [ ! -e '$T/cli.log' ] && grep -q '\"state\":\"helperd\"' '$AS/install.jsonl'"
rm -f "$AS/update/installing"
# A lifeboat job that helperd created (no pkg receipt) is ours when its plist runs our launcher; a foreign one is not.
LBR="$AS/receipts/launchd-co.boldos.lifeboat.json"; LBP="$DR/Library/LaunchDaemons/co.boldos.lifeboat.plist"
mv "$LBR" "$LBR.aside"; mkdir -p "$AS/update"; echo 9.9.10 > "$AS/update/installing"
pre; rc=$?
expect "receiptless lifeboat: preinstall accepts the job helperd created" [ "$rc" -eq 0 ]
cp "$LBP" "$T/lb.plist"; plutil -replace ProgramArguments.0 -string /usr/local/bin/other "$LBP"
pre; rc=$?
expect "receiptless lifeboat: a plist with a foreign program is refused" sh -c "[ $rc -ne 0 ] && grep -q 'co.boldos.lifeboat is loaded' '$T/err'"
cp "$T/lb.plist" "$LBP"; mv "$LBR.aside" "$LBR"; rm -f "$AS/update/installing"
# The battery module's own root daemon (co.boldos.battery, before the root supervisor tree) has no receipt: preinstall
# accepts it when its program is our CLI. The pkg update does NOT remove it: helperd does, once the new release runs
# and the module makes a root row (crates/bold-helperd/src/rootsup.rs retire_old_battery), so a switch that rolls back
# keeps the daemon its old release needs, and laptop.use is recorded first.
BTP="$DR/Library/LaunchDaemons/co.boldos.battery.plist"
cp "$LBP" "$BTP"; plutil -replace Label -string co.boldos.battery "$BTP"; plutil -replace ProgramArguments.0 -string /Library/BoldOS/bin/boldos "$BTP"
echo co.boldos.battery >> "$FAKE/loaded"; : > "$FAKE/launchctl.log"; mkdir -p "$AS/update"; echo 9.9.10 > "$AS/update/installing"
pre; rc=$?
expect "old battery daemon: preinstall accepts the receiptless job that runs our CLI" [ "$rc" -eq 0 ]
rm -f "$AS/update/installing"
post
expect "old battery daemon: the pkg update leaves it to helperd (no bootout, plist kept)" sh -c "! grep -q 'co.boldos.battery' '$FAKE/launchctl.log' && [ -f '$BTP' ]"
rm -f "$BTP"
grep -vx co.boldos.battery "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"
: > "$FAKE/launchctl.log"
# A headless update: helperd (root) runs the Installer, nobody is above it, root holds the console, no USER/SUDO_USER.
# The owner comes from the root-owned install.json; without it (negative control) preinstall must refuse.
mkdir -p "$AS/update"; echo 9.9.10 > "$AS/update/installing"; touch "$FAKE/ps.rootonly"; echo root > "$FAKE/console"
( USER='' SUDO_USER='' sh "$SCRIPTS/preinstall" 2>"$T/err" ); rc=$?
expect "headless update: preinstall finds the owner in install.json" [ "$rc" -eq 0 ]
mv "$AS/install.json" "$AS/install.json.aside"
( USER='' SUDO_USER='' sh "$SCRIPTS/preinstall" 2>"$T/err" ); rc=$?
expect "headless update without install.json: preinstall refuses (no owner)" sh -c "[ $rc -ne 0 ] && grep -q 'no install owner' '$T/err'"
mv "$AS/install.json.aside" "$AS/install.json"; rm -f "$FAKE/ps.rootonly" "$FAKE/console" "$AS/update/installing"

# ---- 5. uninstall --dry-run changes nothing
printf '{"v":1,"kind":"module","id":"demo","ts":"2026-12-09T00:00:00.000Z","by":"test"}\n' > "$AS/receipts/module-demo.json"
UN="$DR/Library/BoldOS/releases/9.9.9/libexec"; cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$UN/"
mkdir -p "$DR/var/boldos/data" "$DR/var/run/boldos"; echo model > "$DR/var/boldos/data/model.bin"; : > "$DR/var/run/boldos/helper.sock"
# an installed app with a session agent, and a component
mkdir -p "$DR/Library/LaunchAgents" "$DR/Library/BoldOS/components/demo/1.0" "$DR/Library/Application Support/BoldOS/data/apps/demo"
: > "$DR/Library/LaunchAgents/co.boldos.app.demo.plist"; : > "$DR/Library/BoldOS/components/demo/1.0/demo"
# a package's session row: its receipt names no session_agent
: > "$DR/Library/LaunchAgents/co.boldos.app.rowapp.plist"; echo gui/501/co.boldos.app.rowapp | tee -a "$FAKE/loaded" > "$FAKE/slow"
printf '{"v":1,"kind":"app","id":"rowapp","session_agent":null}\n' > "$AS/receipts/app-rowapp.json"
echo appdata > "$DR/Library/Application Support/BoldOS/data/apps/demo/keep.bin"
printf '{"v":1,"kind":"app","id":"demo","session_agent":"co.boldos.app.demo"}\n' > "$AS/receipts/app-demo.json"
printf '{"v":1,"kind":"component","id":"demo","version":"1.0"}\n' > "$AS/receipts/component-demo.json"
echo gui/501/co.boldos.app.demo >> "$FAKE/loaded"; export BOLD_TEST_GUI_UIDS=501
mkdir -p "$DR/Users/o/Library/LaunchAgents"; kept="$DR/Users/o/Library/LaunchAgents/co.boldos.keep.bot.plist"; : > "$kept"
echo gui/501/co.boldos.keep.bot >> "$FAKE/loaded"; : > "$DR/Users/o/Library/LaunchAgents/other.plist"
# processes the boot-outs left behind (re-parented to pid 1 after a supervisor restart): two of _boldsvc that end
# on TERM, one of _boldweb that needs KILL
SVC_UID=$(id_of _boldsvc); WEB_UID=$(id_of _boldweb)
printf '%s 701\n%s 702\n%s 703\n' "$SVC_UID" "$SVC_UID" "$WEB_UID" > "$FAKE/procs"; echo "$WEB_UID" > "$FAKE/stubborn"; : > "$FAKE/pkill.log"
before=$(snap); : > "$FAKE/pkgutil.log"; : > "$FAKE/dscl.log"
out=$(sh "$UN/uninstall" --dry-run 2>&1); rc=$?
expect "dry run: exits 0 and prints 'would' lines" sh -c "[ $rc -eq 0 ] && printf '%s\n' \"\$1\" | grep -q '^would '" _ "$out"
if [ "$before" = "$(snap)" ]; then ok "dry run: the fake root is byte-identical afterwards"; else bad "dry run: the fake root is byte-identical afterwards"; fi
expect "dry run: no dscl write or pkgutil call" sh -c "[ ! -s '$FAKE/pkgutil.log' ] && [ ! -s '$FAKE/dscl.log' ]"
expect "dry run: says it would stop the processes of each role user, signals nothing" sh -c "
  for u in _boldsvc _boldweb; do printf '%s\n' \"\$1\" | grep -qx \"would stop the processes of \$u\" || exit 1; done
  [ ! -s '$FAKE/pkill.log' ] && ! grep -q '^signal ' '$DR/.meta.log'" _ "$out"

expect "dry run: lists the agent boot-out, its plist and the components" sh -c "
  printf '%s\n' \"\$1\" | grep -q '^would boot out co.boldos.app.demo for uid 501' && printf '%s\n' \"\$1\" | grep -q '^would remove /Library/LaunchAgents/co.boldos.app.demo.plist' &&
  printf '%s\n' \"\$1\" | grep -q '^would remove /Library/BoldOS/components'" _ "$out"

# the root supervisor tree: its rows stop BEFORE its boot-out (a boot-out leaves them running), and bold-power turns charging on
printf '#!/bin/sh\necho "bold-sup $*" >> "%s/launchctl.log"\n' "$FAKE" > "$DR/Library/BoldOS/bin/bold-sup"
printf '#!/bin/sh\necho "bold-power $*" >> "%s/launchctl.log"\n' "$FAKE" > "$DR/Library/BoldOS/bin/bold-power"
printf '#!/bin/sh\nexit 0\n' > "$DR/Library/BoldOS/bin/boldos"
chmod +x "$DR/Library/BoldOS/bin/bold-sup" "$DR/Library/BoldOS/bin/bold-power" "$DR/Library/BoldOS/bin/boldos"; : > "$FAKE/launchctl.log"
mkdir -p "$DR/Users/o/.claude"; echo '<!-- boldos:begin -->' > "$DR/Users/o/.claude/CLAUDE.md"
echo co.boldos.rootsupd >> "$FAKE/loaded"
echo co.boldos.appsupd >> "$FAKE/loaded"
# the root and apps trees' folders as an update makes them: no dir receipts (helperd's ensure_layout)
rm -f "$AS/receipts/"dir-*boldos-apps* "$AS/receipts/"dir-*boldos-root*

# ---- 6. a plain uninstall keeps data
mkdir -p "$AS/vault"; chmod 0700 "$AS/vault"; echo '{"name":"t"}' > "$AS/vault/t.json"   # a stored secret (R1.3)
out=$(BOLD_TEST_STOP_WAIT=1 sh "$UN/uninstall" 2>&1); rc=$?
expect "uninstall: the secrets vault stays (only --purge deletes it), and the output says so" sh -c "
  [ -f '$AS/vault/t.json' ] && printf '%s\n' \"\$1\" | grep -qx 'kept: /Library/Application Support/BoldOS/vault (the secrets vault, root only; --purge deletes it)'" _ "$out"
expect "orphans: the role users' leftover processes are stopped by uid, TERM first, KILL only for what is still there" sh -c "
  printf '%s\n' \"\$1\" | grep -qx 'stop the processes of _boldsvc (2)' && printf '%s\n' \"\$1\" | grep -qx 'stop the processes of _boldweb (1)' &&
  ! printf '%s\n' \"\$1\" | grep -q 'stop the processes of _boldlog' &&
  [ \"\$(grep '^signal ' '$DR/.meta.log' | tr '\n' '|')\" = 'signal TERM uid $SVC_UID _boldsvc|signal TERM uid $WEB_UID _boldweb|signal KILL uid $WEB_UID _boldweb|' ] &&
  grep -q 'uninstall: stop the processes of _boldsvc (2)' '$AS/install.jsonl'" _ "$out"
expect "orphans: with a fake root nothing real is signalled (pkill is never called)" [ ! -s "$FAKE/pkill.log" ]
expect "uninstall: install.jsonl keeps the install's lines (ev no longer clobbers the caller's \$f, which deleted it)" sh -c "
  grep -q '\"msg\":\"postinstall: begin 9.9.9\"' '$AS/install.jsonl' && grep -q '\"msg\":\"uninstall: boot out co.boldos.supd\"' '$AS/install.jsonl'"
expect "uninstall: the app agent is booted out for the gui uid, its plist and the components are gone, app data stays" sh -c "
  grep -qx 'bootout gui/501/co.boldos.app.demo' '$FAKE/launchctl.log' && [ ! -e '$DR/Library/LaunchAgents/co.boldos.app.demo.plist' ] &&
  [ -f '$DR/Library/Application Support/BoldOS/data/apps/demo/keep.bin' ]"
expect "uninstall: a kept command (boldos keep) is booted out and its plist is gone; another agent of the owner stays" sh -c "
  grep -qx 'bootout gui/501/co.boldos.app.rowapp' '$FAKE/launchctl.log' && [ ! -e '$DR/Library/LaunchAgents/co.boldos.app.rowapp.plist' ] &&
  grep -qx 'bootout gui/501/co.boldos.keep.bot' '$FAKE/launchctl.log' && [ ! -e '$kept' ] && [ -f '$DR/Users/o/Library/LaunchAgents/other.plist' ]"
expect "uninstall: the agents' skill and block go through the CLI as the owner (uid, gid), never by root's own edit" sh -c "
  grep -qx 'bold-sup drop-exec $(id -u) $(id -g) -- $DR/Library/BoldOS/bin/boldos skill remove' '$FAKE/launchctl.log' &&
  [ -s '$DR/Users/o/.claude/CLAUDE.md' ] && ! printf '%s\n' \"\$1\" | grep -q 'may still be in the home'" _ "$out"
expect "uninstall: exit 0, code and plists and users gone" sh -c "
  [ $rc -eq 0 ] && [ ! -e '$DR/Library/BoldOS' ] && [ ! -e '$DR/Library/LaunchDaemons/co.boldos.helperd.plist' ] && [ ! -e '$DR/Applications/BoldOS.app' ] &&
  ! grep -q _bold '$FAKE/users' && ! grep -q _boldctl '$FAKE/groups' && grep -q 'forget com.boldos.pkg\$' '$FAKE/pkgutil.log' && grep -q 'forget com.boldos.release.9.9.9\$' '$FAKE/pkgutil.log' && grep -q 'forget co.boldos.release.9.9.10\$' '$FAKE/pkgutil.log' && ! grep -q example '$FAKE/pkgutil.log'"
expect "uninstall: every kept path is given to root:wheel, including /var/boldos, after the secrets dir was removed" sh -c "
  grep -qx 'reown root:wheel /var/boldos' '$DR/.meta.log' && grep -qx 'reown root:wheel /Library/Application Support/BoldOS/data' '$DR/.meta.log' &&
  grep -qx 'reown root:wheel /Library/Application Support/BoldOS/events' '$DR/.meta.log' &&
  [ \$(stat -f %Lp '$DR/var/boldos') = 750 ]"
expect "uninstall: the runtime dir /var/run/boldos (a stale socket) is gone" [ ! -e "$DR/var/run/boldos" ]
expect "uninstall: the lifeboat is booted out first, its plist and its rules are gone" sh -c "
  [ \"\$(grep '^bootout co.boldos' '$FAKE/launchctl.log' | head -n 1)\" = 'bootout co.boldos.lifeboat' ] &&
  [ ! -e '$DR/Library/LaunchDaemons/co.boldos.lifeboat.plist' ] && [ ! -e '$AS/lifeboat' ]"
expect "uninstall: the root tree is shut down (its own flags) before its boot-out, then charging is turned on" sh -c "
  l=\$(grep -n '^bold-sup shutdown --json --namespace co.boldos --tree root --state /var/boldos-root --root /var/boldos-root\$' '$FAKE/launchctl.log' | head -n 1 | cut -d: -f1)
  b=\$(grep -n '^bootout co.boldos.rootsupd\$' '$FAKE/launchctl.log' | head -n 1 | cut -d: -f1)
  c=\$(grep -n '^bold-power charge set on\$' '$FAKE/launchctl.log' | head -n 1 | cut -d: -f1)
  [ -n \"\$l\" ] && [ -n \"\$b\" ] && [ \"\$l\" -lt \"\$b\" ] && [ -n \"\$c\" ] && [ \"\$c\" -gt \"\$l\" ]"
expect "uninstall: the apps tree is shut down (its own flags) before its boot-out, and its state is gone with no dir receipt" sh -c "
  l=\$(grep -n '^bold-sup shutdown --json --namespace co.boldos --tree apps --state /var/boldos-apps --root /var/boldos-apps\$' '$FAKE/launchctl.log' | head -n 1 | cut -d: -f1)
  b=\$(grep -n '^bootout co.boldos.appsupd\$' '$FAKE/launchctl.log' | head -n 1 | cut -d: -f1)
  [ -n \"\$l\" ] && [ -n \"\$b\" ] && [ \"\$l\" -lt \"\$b\" ] && [ ! -e '$DR/var/boldos-apps' ]"
expect "uninstall: the root tree's state is gone too, with no dir receipt" [ ! -e "$DR/var/boldos-root" ]
expect "uninstall: the module remove ran, the data stayed, the last line names it" sh -c "
  [ -f '$T/remove.marker' ] && [ -f '$DR/var/boldos/data/model.bin' ] && [ -f '$AS/install.jsonl' ] && echo '$out' | tail -n 1 | grep -q '^kept: /var/boldos'"

# ---- 6b. a reinstall over the kept data gives the WHOLE kept tree back to its owner (an uninstall made it root's;
#          on the test Mac only the top dirs went back and 1,625 paths under /var/boldos stayed root:wheel, supd exit 78)
mkdir -p "$DR/var/boldos/sup/sup/scan"; echo '{}' > "$DR/var/boldos/sup/sup/scan/deep.json"
mkdir -p "$T/outside"; echo x > "$T/outside/target"; ln -s "$T/outside" "$DR/var/boldos/sup/link"
echo x > "$T/outside/rootfile"; ln "$T/outside/rootfile" "$DR/var/boldos/sup/hl"; echo y > "$DR/var/boldos/sup/plain"
echo z > "$DR/var/boldos/sup/own1"; ln "$DR/var/boldos/sup/own1" "$DR/var/boldos/sup/own2"
printf '%s %s\n' 59999 "$DR/var/boldos/sup/own1" 59999 "$DR/var/boldos/sup/own2" > "$FAKE/owners"
cp "$FAKE/users" "$T/users.keep"; echo "tester $(id -u)" >> "$FAKE/users"   # the planted link's owner is a live account
make_payload 9.9.9; rm -f "$FAKE/ps.n"; : > "$DR/.meta.log"
: > "$T/err"; pre && post; rc=$?
expect "reinstall over kept data: pre and post exit 0" [ "$rc" -eq 0 ]
expect "reinstall over kept data: a file deep in a kept tree is the role user's again" sh -c "
  grep -qx 'adopt _boldsvc:_boldctl /var/boldos/sup/sup/scan/deep.json' '$DR/.meta.log' &&
  grep -qx 'adopt _boldsvc:_boldctl /var/boldos/data/model.bin' '$DR/.meta.log' &&
  grep -qx 'adopt _boldsvc:_boldctl /Library/Application Support/BoldOS/data/apps/demo/keep.bin' '$DR/.meta.log'"
expect "reinstall over kept data: a symlink in the tree is not followed" sh -c "
  grep -qx 'adopt _boldsvc:_boldctl /var/boldos/sup/link' '$DR/.meta.log' && ! grep -q 'outside' '$DR/.meta.log'"
expect "reinstall over kept data: a hard-linked file in a kept tree is left alone" sh -c "
  ! grep -q '/var/boldos/sup/hl' '$DR/.meta.log' && grep -q 'leaving a hard-linked file' '$T/err'"
expect "reinstall over kept data: a hard-linked file of a deleted account (uv, pnpm) is adopted" sh -c "
  grep -qx 'adopt _boldsvc:_boldctl /var/boldos/sup/own1' '$DR/.meta.log' && grep -qx 'adopt _boldsvc:_boldctl /var/boldos/sup/own2' '$DR/.meta.log'"
expect "reinstall over kept data: an ordinary file beside it is adopted (negative control)" grep -qx 'adopt _boldsvc:_boldctl /var/boldos/sup/plain' "$DR/.meta.log"
expect "control: a fresh install adopts nothing (no kept dir existed before)" sh -c "! grep -q '^adopt ' '$T/fresh.meta.log'"
rm -f "$DR/var/boldos/sup/link" "$DR/var/boldos/sup/hl" "$DR/var/boldos/sup/plain" "$DR/var/boldos/sup/own1" "$DR/var/boldos/sup/own2" "$FAKE/owners"
cp "$T/users.keep" "$FAKE/users"

# ---- 6g. a symlink where a role-owned dir goes (a row can plant one): root neither chmods nor chowns its target
fresh_install; cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >"$T/un6g" 2>&1 || { echo "6g: the uninstall failed:"; tail -3 "$T/un6g"; }
mkdir -p "$T/outside2"; chmod 0700 "$T/outside2"; rm -rf "$DR/var/boldos/logs"; ln -s "$T/outside2" "$DR/var/boldos/logs"
make_payload 9.9.9; : > "$T/err"; : > "$DR/.meta.log"; rm -f "$FAKE/ps.n"; pre && post
expect "symlink at a role dir: refused, the target keeps its mode and owner" sh -c "
  grep -q 'refusing a symlink where a directory goes: /var/boldos/logs' '$T/err' &&
  [ \"\$(stat -f %Lp '$T/outside2')\" = 700 ] && ! grep -q '^0750 _boldsvc:_boldctl /var/boldos/logs$' '$DR/.meta.log' && ! grep -q outside2 '$DR/.meta.log'"
expect "symlink at a role dir: the other dirs are still set (negative control)" grep -q ' /var/boldos/sup$' "$DR/.meta.log"
rm -f "$DR/var/boldos/logs"; mkdir -p "$DR/var/boldos/logs"

# ---- 7. --purge deletes it, --keep-settings skips the module remove
fresh_install
printf '{"v":1,"kind":"module","id":"demo","ts":"2026-12-09T00:00:00.000Z","by":"test"}\n' > "$AS/receipts/module-demo.json"
mkdir -p "$DR/var/boldos/data" "$DR/var/run/boldos"; echo model > "$DR/var/boldos/data/model.bin"; : > "$DR/var/run/boldos/helper.sock"
mkdir -p "$AS/vault"; echo '{"name":"t"}' > "$AS/vault/t.json"   # the vault goes with --purge (inside the state root)
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --purge --keep-settings --yes >/dev/null 2>&1; rc=$?
expect "purge: exit 0, /var/boldos and the state root (with the vault) are gone" sh -c "[ $rc -eq 0 ] && [ ! -e '$DR/var/boldos' ] && [ ! -e '$AS' ] && [ ! -e '$DR/var/run/boldos' ]"
expect "keep-settings: no module remove ran" [ ! -f "$T/remove.marker" ]

# ---- 6c2. an uninstall that stops after the payload is gone: the next pkg is a first install, not an update
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
printf '{"v":1,"kind":"dir","path":"/opt/%0200d"}\n' 0 > "$AS/receipts/dir-odd.json"   # step 5 refuses this path
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1; rc=$?
expect "cut uninstall: it stopped with the payload gone and install.json still there (the control)" sh -c "
  [ $rc -eq 1 ] && [ ! -e '$DR/Library/BoldOS' ] && [ -f '$AS/install.json' ]"
rm -f "$AS/receipts/dir-odd.json"; make_payload 9.9.9; rm -f "$FAKE/ps.n"; pre && post; rc=$?
expect "cut uninstall: the next pkg makes the users, the link and the daemons again" sh -c "
  [ $rc -eq 0 ] && grep -q '^_boldsvc ' '$FAKE/users' && grep -q '^_boldweb ' '$FAKE/users' && [ -L '$DR/Library/BoldOS/current' ] &&
  for l in helperd web supd rootsupd appsupd lifeboat; do
    grep -qx \"co.boldos.\$l\" '$FAKE/loaded' && [ -f \"$DR/Library/LaunchDaemons/co.boldos.\$l.plist\" ] || exit 1
  done"

# ---- 6d. the supervisor ballast is filler: a plain uninstall removes it and keeps the data beside it
fresh_install
mkdir -p "$DR/var/boldos/sup/sup/ballast" "$DR/var/boldos/data"
echo zeros > "$DR/var/boldos/sup/sup/ballast/supervisor.ballast"; echo model > "$DR/var/boldos/data/model.bin"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1
expect "ballast: gone after a plain uninstall; the kept data beside it stays (negative control)" sh -c "
  [ ! -e '$DR/var/boldos/sup/sup/ballast/supervisor.ballast' ] && [ -f '$DR/var/boldos/data/model.bin' ]"
expect "dirs: a receipt with no keep field goes on a plain uninstall (staging, the web home); a kept class stays" sh -c "
  [ ! -e '$DR/var/boldos/staging' ] && [ ! -e '$DR/var/boldos-web' ] && [ -d '$DR/var/boldos/logs' ]"

# ---- 6f. module removes run last applied first: by the receipt's seq, then its time stamp; ties in ts are common
fresh_install
for m in ma mb mc; do
  d="$DR/Library/BoldOS/current/modules/$m"; mkdir -p "$d"
  printf '{"name":"%s","commands":{"remove":"remove.sh"}}\n' "$m" > "$d/module.json"
  printf '#!/bin/sh\necho %s >> "%s/order"\n' "$m" "$T" > "$d/remove.sh"
done
rm -f "$T/order"
printf '{"v":1,"kind":"module","id":"ma","ts":"2026-12-14T00:00:00.000Z","by":"test","seq":1}\n' > "$AS/receipts/module-ma.json"
printf '{"v":1,"kind":"module","id":"mb","ts":"2026-12-14T00:00:00.000Z","by":"test","seq":3}\n' > "$AS/receipts/module-mb.json"
printf '{"v":1,"kind":"module","id":"mc","ts":"2026-12-14T00:00:00.000Z","by":"test","seq":2}\n' > "$AS/receipts/module-mc.json"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1
expect "module order: seq 3, 2, 1 with equal time stamps (file-name order would be a, b, c)" sh -c "[ \"\$(tr '\n' ' ' < '$T/order')\" = 'mb mc ma ' ]"

# ---- 6e. no uninstall while an update is in flight (its dead-man is loaded): exit 75, nothing removed.
# A stale dead-man plist that is not loaded is removed with the rest (it would fire at the next boot).
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
echo co.boldos.deadman.update >> "$FAKE/loaded"; : > "$FAKE/launchctl.log"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"; rc=$?
expect "dead-man loaded: exit 75, nothing booted out, the release stays" sh -c "
  [ $rc -eq 75 ] && [ ! -s '$FAKE/launchctl.log' ] && [ -d '$DR/Library/BoldOS/releases/9.9.9' ] && grep -q 'still in progress' '$T/err'"
grep -vx co.boldos.deadman.update "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"
echo '<plist/>' > "$DR/Library/LaunchDaemons/co.boldos.deadman.update.plist"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1; rc=$?
expect "dead-man not loaded: the uninstall runs and removes its stale plist (negative control)" sh -c "
  [ $rc -eq 0 ] && [ ! -e '$DR/Library/LaunchDaemons/co.boldos.deadman.update.plist' ]"

# ---- 6b2. a seeded personal preset (install-from-feed.sh --preset personal): both lifeboat tiers in dry run
reset_fakes; rm -rf "$DR"; mkdir -p "$DR" "$AS"; rm -f "$T/remove.marker"; make_payload 9.9.9
printf 'personal\n' > "$AS/preset"
# The owner's own jobs, there before BoldOS: a LaunchDaemon and a LaunchAgent of another vendor.
mkdir -p "$DR/Library/LaunchDaemons" "$DR/Library/LaunchAgents"
printf '<plist><dict><key>Label</key><string>com.example.worker</string></dict></plist>\n' > "$DR/Library/LaunchDaemons/com.example.worker.plist"
printf '<plist><dict><key>Label</key><string>com.example.agent</string></dict></plist>\n' > "$DR/Library/LaunchAgents/com.example.agent.plist"
theirs_before=$(cat "$DR/Library/LaunchDaemons/com.example.worker.plist" "$DR/Library/LaunchAgents/com.example.agent.plist" | shasum)
: > "$FAKE/launchctl-all.log"; rm -f "$FAKE/forbidden.log"
pre && post; rc=$?
expect "seeded personal: no crontab, npm, node, brew or nvm ran" [ ! -s "$FAKE/forbidden.log" ]
expect "seeded personal: the owner's LaunchDaemon and LaunchAgent are byte-identical, and launchctl never named them" sh -c "
  [ \"\$(cat '$DR/Library/LaunchDaemons/com.example.worker.plist' '$DR/Library/LaunchAgents/com.example.agent.plist' | shasum)\" = '$theirs_before' ] &&
  ! grep -q 'com.example' '$FAKE/launchctl-all.log'"
expect "seeded personal: BoldOS's jobs are LaunchDaemons in its namespace only, and no LaunchAgent is added" sh -c "
  for f in '$DR/Library/LaunchDaemons'/*.plist; do case \"\${f##*/}\" in co.boldos.*|com.example.worker.plist) ;; *) exit 1 ;; esac; done
  [ \"\$(ls '$DR/Library/LaunchAgents')\" = com.example.agent.plist ] &&
  ls '$DR/Library/LaunchDaemons' | grep -q '^co.boldos.helperd.plist\$' &&
  grep -q '^bootstrap system .*co.boldos.helperd' '$FAKE/launchctl-all.log' &&
  ! grep -v '^list' '$FAKE/launchctl-all.log' | grep -v 'co\.boldos' | grep -q ."
expect "seeded personal: rules.json holds the last resort in dry run and no maintenance, scoped to _boldsvc" sh -c "
  svc=\$(awk '\$1==\"_boldsvc\"{print \$2}' '$FAKE/users')
  [ $rc -eq 0 ] &&
  [ \"\$(cat '$AS/lifeboat/rules.json')\" = \"{\\\"v\\\":1,\\\"mode\\\":\\\"dry-run\\\",\\\"last_resort\\\":\\\"dry-run\\\",\\\"maintenance\\\":null,\\\"uids\\\":[\$svc]}\" ] &&
  [ \"\$(cat '$AS/preset')\" = personal ]"

# ---- 6c. the lifeboat's demotions are lifted before it is booted out: its rules go to dry run first
fresh_install
printf '{"v":1,"mode":"armed","uids":[201]}\n' > "$AS/lifeboat/rules.json"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
out=$(sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --dry-run 2>&1)
expect "lift: a dry run says it would set the rules to dry run, before any boot-out" sh -c "
  l=\$(printf '%s\n' \"\$1\" | grep -n \"would set the lifeboat rules to dry run\" | cut -d: -f1)
  b=\$(printf '%s\n' \"\$1\" | grep -n '^would boot out' | head -n 1 | cut -d: -f1)
  [ -n \"\$l\" ] && [ -n \"\$b\" ] && [ \"\$l\" -lt \"\$b\" ] && grep -q '\"mode\":\"armed\"' '$AS/lifeboat/rules.json'" _ "$out"
cp "$AS/lifeboat/rules.json" "$T/lb-before"
mkdir -p "$T/lbspy"; printf '#!/bin/sh\n[ "$1" = bootout ] && case "$2" in *lifeboat) cp "%s/lifeboat/rules.json" "%s/lb-at-bootout" ;; esac\nexec "%s/bin/launchctl" "$@"\n' "$AS" "$T" "$FAKE" > "$T/lbspy/launchctl"; chmod +x "$T/lbspy/launchctl"
rm -f "$T/lb-at-bootout"
PATH="$T/lbspy:$PATH" sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1
expect "lift: at the lifeboat's boot-out its rules already say dry run, last resort too (negative control: armed before)" sh -c "
  grep -q '\"mode\":\"armed\"' '$T/lb-before' && [ -f '$T/lb-at-bootout' ] &&
  grep -q '\"mode\":\"dry-run\"' '$T/lb-at-bootout' && grep -q '\"last_resort\":\"dry-run\"' '$T/lb-at-bootout'"

# ---- 6h. the Spotlight exclusions BoldOS made (receipts/spotlight-*.json) go, before the payload with bold-mdexclude
# in it. A fake bold-mdexclude keeps the list in $T/spot.list (one path a line; the real one changes the Mac's one
# list) and each argv in $T/spot.argv. $T/spot.stuck: a remove that changes nothing, as when Spotlight drops it.
OWN1="/Users/o/Projects/x"; OWN2="/Users/o/Library/Caches/sub"; OURS="/Users/o/Library/Caches"; GONE="/Users/o/old"
spot_setup() {
  fresh_install
  cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
  cat > "$DR/Library/BoldOS/bin/bold-mdexclude" <<EOF
#!/bin/sh
f="$T/spot.list"; echo "\$*" >> "$T/spot.argv"
case "\$1" in
  list) printf '{"ok":true,"op":"list","paths":[%s]}\n' "\$(sed 's/.*/"&"/' "\$f" | paste -sd, -)" ;;
  remove) [ -e "$T/spot.stuck" ] || { grep -vxF "\$2" "\$f" > "\$f.n"; mv "\$f.n" "\$f"; }
          echo '{"ok":true,"op":"remove","changed":true}' ;;
  *) exit 64 ;;
esac
EOF
  chmod 755 "$DR/Library/BoldOS/bin/bold-mdexclude"
  # two of the owner's own entries (no receipt; one is inside ours), and the one BoldOS added
  printf '%s\n' "$OWN1" "$OURS" "$OWN2" > "$T/spot.list"; : > "$T/spot.argv"; rm -f "$T/spot.stuck"
  printf '{"v":1,"kind":"spotlight","id":"library-caches","path":"%s","txn":"t1","ts":"2026-12-17T00:00:00.000Z","by":"bold-helperd"}\n' \
    "$OURS" > "$AS/receipts/spotlight-library-caches.json"
  # a receipt whose path the owner removed already: dropped, and no remove is sent
  printf '{"v":1,"kind":"spotlight","id":"old","path":"%s","txn":"t0","ts":"2026-12-16T00:00:00.000Z","by":"bold-helperd"}\n' \
    "$GONE" > "$AS/receipts/spotlight-old.json"
}
UNS="$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall"
spot_setup
out=$(sh "$UNS" --dry-run 2>&1)
expect "spotlight dry run: says it would remove ours, sends nothing, the list is as before" sh -c "
  printf '%s\n' \"\$1\" | grep -qx 'would remove $OURS from Spotlight'\"'\"'s exclusions' &&
  ! grep -q '^remove' '$T/spot.argv' && [ \"\$(tr '\n' ' ' < '$T/spot.list')\" = '$OWN1 $OURS $OWN2 ' ]" _ "$out"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$UNS" 2>&1); rc=$?
expect "spotlight: a plain uninstall removes the exclusion BoldOS made, read back, and exits 0" sh -c "
  [ $rc -eq 0 ] && printf '%s\n' \"\$1\" | grep -qx 'remove $OURS from Spotlight'\"'\"'s exclusions' &&
  ! grep -qxF '$OURS' '$T/spot.list' && [ \"\$(grep -c '^list' '$T/spot.argv')\" -ge 2 ]" _ "$out"
expect "spotlight: the owner's own entries stay, also one inside ours (exact match); only ours got a remove" sh -c "
  [ \"\$(tr '\n' ' ' < '$T/spot.list')\" = '$OWN1 $OWN2 ' ] && [ \"\$(grep '^remove' '$T/spot.argv')\" = 'remove $OURS' ]"
expect "spotlight: a receipt whose entry is gone already is dropped, and the rest of the uninstall ran" sh -c "
  printf '%s\n' \"\$1\" | grep -q 'exclusion $GONE is gone already' && [ ! -e '$DR/Library/BoldOS' ] && [ ! -e '$AS/receipts' ]" _ "$out"
spot_setup
sh "$UNS" --purge --yes >/dev/null 2>&1; rc=$?
expect "spotlight: --purge removes it too, the owner's entries stay" sh -c "
  [ $rc -eq 0 ] && [ \"\$(tr '\n' ' ' < '$T/spot.list')\" = '$OWN1 $OWN2 ' ]"
spot_setup
out=$(sh "$UNS" --keep-settings 2>&1); rc=$?
expect "spotlight: --keep-settings keeps it, sends no remove, and says where to remove it" sh -c "
  [ $rc -eq 0 ] && grep -qxF '$OURS' '$T/spot.list' && ! grep -q '^remove' '$T/spot.argv' &&
  printf '%s\n' \"\$1\" | grep -q 'keeping the Spotlight exclusion $OURS (--keep-settings); remove it in System Settings > Spotlight > Search Privacy'" _ "$out"
spot_setup; touch "$T/spot.stuck"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$UNS" 2>&1); rc=$?
expect "spotlight: a remove the read-back does not show is reported with the System Settings path; the uninstall goes on" sh -c "
  [ $rc -eq 0 ] && grep -qxF '$OURS' '$T/spot.list' && [ ! -e '$DR/Library/BoldOS' ] &&
  printf '%s\n' \"\$1\" | grep -q 'could not remove the exclusion $OURS (it is still in the list after the change)' &&
  printf '%s\n' \"\$1\" | grep -qx 'left in Spotlight'\"'\"'s exclusions: $OURS (it is still in the list after the change)' &&
  printf '%s\n' \"\$1\" | grep -q 'System Settings > Spotlight > Search Privacy'" _ "$out"
spot_setup; rm -f "$DR/Library/BoldOS/bin/bold-mdexclude"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$UNS" 2>&1); rc=$?
expect "spotlight: no bold-mdexclude: reported, the uninstall goes on" sh -c "
  [ $rc -eq 0 ] && printf '%s\n' \"\$1\" | grep -q 'left in Spotlight.s exclusions: $OURS (bold-mdexclude is not installed)'" _ "$out"
rm -f "$T/spot.stuck"

# ---- 6i. a tailnet door and a Time Machine exclusion that BoldOS made go too (receipts expose-*.json, tm-*.json), as the
# owner, read back. The fakes keep the doors in $T/doors and the excluded folders in $T/tm. $T/own.stuck: nothing changes.
own_setup() {
  fresh_install
  cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
  printf '#!/bin/sh\necho "bold-sup $*" >> "%s/own.log"\n[ "$1" = drop-exec ] || exit 0\nshift 4; case "$1" in */boldos) exit 0 ;; esac; exec "$@"\n' "$T" > "$DR/Library/BoldOS/bin/bold-sup"
  mkdir -p "$DR/usr/local/bin" "$DR/usr/bin" "$T/cache dir"
  cat > "$DR/usr/local/bin/tailscale" <<EOF
#!/bin/sh
case "\$*" in
  'serve status') cat "$T/doors" ;;
  'serve --https='*' off') p=\${2#--https=}; [ -e "$T/own.stuck" ] || { grep -v ":\$p\\$" "$T/doors" > "$T/doors.n"; mv "$T/doors.n" "$T/doors"; } ;;
  *) exit 1 ;;
esac
EOF
  cat > "$DR/usr/bin/tmutil" <<EOF
#!/bin/sh
case "\$1" in
  isexcluded) if grep -qxF "\$2" "$T/tm"; then echo "[Excluded]    \$2"; else echo "[Included]    \$2"; fi ;;
  removeexclusion) [ -e "$T/own.stuck" ] || { grep -vxF "\$2" "$T/tm" > "$T/tm.n"; mv "$T/tm.n" "$T/tm"; } ;;
esac
EOF
  chmod 755 "$DR/Library/BoldOS/bin/bold-sup" "$DR/usr/local/bin/tailscale" "$DR/usr/bin/tmutil"
  # the owner's own door is 114340: a port that only begins like ours must not count as ours
  printf '%s\n' '|-- / proxy http://127.0.0.1:11434' '|-- / proxy http://127.0.0.1:3000' > "$T/doors"
  printf '%s\n' "$T/cache dir" /Users/o/own > "$T/tm"; : > "$T/own.log"; rm -f "$T/own.stuck"
  printf '{"v":1,"kind":"expose","id":"ollama","mode":"tailnet","port":11434,"https":11434,"txn":"t1"}\n' > "$AS/receipts/expose-ollama.json"
  printf '{"v":1,"kind":"expose","id":"web","mode":"lan","port":4000,"txn":"t2"}\n' > "$AS/receipts/expose-web.json"
  printf '{"v":1,"kind":"tm","id":"caches","path":"%s","txn":"t3"}\n' "$T/cache dir" > "$AS/receipts/tm-caches.json"
}
own_setup
out=$(sh "$UNS" --dry-run 2>&1)
expect "outside: a dry run names the door and the exclusion and changes neither" sh -c "
  printf '%s\n' \"\$1\" | grep -qx 'would close the tailnet door on port 11434' && printf '%s\n' \"\$1\" | grep -qx 'would remove the Time Machine exclusion of $T/cache dir' &&
  grep -q ':11434\$' '$T/doors' && grep -qxF '$T/cache dir' '$T/tm'" _ "$out"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$UNS" 2>&1); rc=$?
expect "outside: a plain uninstall closes the tailnet door and removes the exclusion; the owner's own stay" sh -c "
  [ $rc -eq 0 ] && [ \"\$(cat '$T/doors')\" = '|-- / proxy http://127.0.0.1:3000' ] && [ \"\$(cat '$T/tm')\" = /Users/o/own ] && ! printf '%s\n' \"\$1\" | grep -q '^left: '" _ "$out"
expect "outside: a tailscale that the owner can change runs as the owner, never as root" sh -c "
  grep -q 'bold-sup drop-exec $(id -u) $(id -g) -- .*/usr/local/bin/tailscale serve --https=11434 off' '$T/own.log'"
own_setup; sh "$UNS" --keep-settings > /dev/null 2>&1
expect "outside: --keep-settings keeps the exclusion, and still closes the door" sh -c "
  ! grep -q ':11434\$' '$T/doors' && grep -qxF '$T/cache dir' '$T/tm'"
own_setup; touch "$T/own.stuck"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$UNS" 2>&1); rc=$?
expect "outside: what does not go is named with its command in the last lines, and the uninstall goes on" sh -c "
  [ $rc -eq 0 ] && [ ! -e '$DR/Library/BoldOS' ] && printf '%s\n' \"\$1\" | grep -qx 'left: the tailnet door on port 11434. To remove it: tailscale serve --https=11434 off' &&
  printf '%s\n' \"\$1\" | grep -q '^left: the Time Machine exclusion of $T/cache dir'" _ "$out"
rm -f "$T/own.stuck" "$DR/usr/local/bin/tailscale" "$DR/usr/bin/tmutil"

# ---- 7a. an older install's _boldlog (made until 2026-12-14) is deleted from its receipt; a new install has none
fresh_install
expect "no _boldlog: a fresh install makes neither the user nor its receipt" sh -c "! grep -q '^_boldlog ' '$FAKE/users' && [ ! -e '$AS/receipts/user-_boldlog.json' ]"
echo "_boldlog 399" >> "$FAKE/users"
printf '{"v":1,"kind":"user","id":"_boldlog","home":"/var/empty"}\n' > "$AS/receipts/user-_boldlog.json"
# two users of the app user pool (helperd makes them, a receipt first), one free and one with a running process; and a
# _boldapp9 with no receipt, which is not BoldOS's
printf '_boldapp1 903\n_boldapp2 904\n_boldapp9 950\n' >> "$FAKE/users"
for n in 1:903 2:904; do
  printf '{"v":1,"kind":"user","id":"_boldapp%s","home":"/var/empty","pool":true,"uid":%s}\n' "${n%:*}" "${n#*:}" > "$AS/receipts/user-_boldapp${n%:*}.json"
done
printf '{"v":1,"kind":"pool","id":"_boldapp2","uid":904,"state":"taken","app":"demo"}\n' > "$AS/receipts/pool-_boldapp2.json"
printf '%s 802\n' 904 > "$FAKE/procs"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"; : > "$DR/.meta.log"
BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1; rc=$?
expect "legacy _boldlog: uninstall exits 0, deletes the user and drops its receipt" sh -c "
  [ $rc -eq 0 ] && grep -qx 'delete Users _boldlog' '$FAKE/dscl.log' && ! grep -q '^_boldlog ' '$FAKE/users' && [ ! -e '$AS/receipts/user-_boldlog.json' ]"
expect "app user pool: the uninstall stops each pool user's processes by uid and deletes both users first; _boldapp9 stays" sh -c "
  grep -q 'signal TERM uid 904 _boldapp2' '$DR/.meta.log' && [ \"\$(grep '^delete Users ' '$FAKE/dscl.log' | head -n 2 | tr '\n' '|')\" = 'delete Users _boldapp1|delete Users _boldapp2|' ] &&
  ! grep -q '_boldapp[12] ' '$FAKE/users' && grep -q '^_boldapp9 950' '$FAKE/users' && ! grep -q _boldapp9 '$FAKE/dscl.log' && [ ! -e '$AS/receipts' ]"

# ---- 7a2. a _boldlog with no BoldOS receipt is someone else's: never signalled or deleted. A module whose remove
# script is missing keeps its receipt, and the run says its settings are not restored (exit 3).
fresh_install
echo "_boldlog 398" >> "$FAKE/users"
printf '%s 801\n' 398 > "$FAKE/procs"
printf '{"v":1,"kind":"module","id":"ghost","ts":"2026-12-10T00:00:00.000Z","by":"test"}\n' > "$AS/receipts/module-ghost.json"
mkdir -p "$AS/modules/ghost" "$AS/modules/gone"; echo prior > "$AS/modules/ghost/prior"; echo prior > "$AS/modules/gone/prior"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"; : > "$DR/.meta.log"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" 2>&1); rc=$?
expect "foreign _boldlog: not signalled and not deleted" sh -c "
  ! grep -q '_boldlog' '$DR/.meta.log' && ! grep -q 'Users _boldlog' '$FAKE/dscl.log' && grep -q '^_boldlog ' '$FAKE/users'"
expect "missing remove script: exit 3, the receipt stays, the last line names the module" sh -c "
  [ $rc -eq 3 ] && [ -f '$AS/receipts/module-ghost.json' ] &&
  printf '%s\n' \"\$1\" | tail -n 1 | grep -qx 'left: module ghost (settings not restored)'" _ "$out"
expect "missing remove script: its saved prior values stay with its receipt; another module's go (negative control)" sh -c "
  [ -f '$AS/modules/ghost/prior' ] && [ ! -e '$AS/modules/gone' ]"

# A remove that cannot read a setting of the owner now (exit 75) does not stop the run half-way: the receipt and the saved values
# stay, the next module's remove runs, and the end says so (exit 3). Any other failure stops it, as before.
for code in 75 1; do
  fresh_install
  for m in later first; do
    d="$DR/Library/BoldOS/current/modules/$m"; mkdir -p "$d" "$AS/modules/$m"; echo prior > "$AS/modules/$m/prior"
    printf '{"name":"%s","commands":{"remove":"remove.sh"}}\n' "$m" > "$d/module.json"; printf 'echo ran > "%s/%s.ran"\n' "$T" "$m" > "$d/remove.sh"
    printf '{"v":1,"kind":"module","id":"%s","ts":"2026-12-10T00:00:00.000Z","by":"test","seq":%s}\n' "$m" "$([ $m = first ] && echo 902 || echo 901)" > "$AS/receipts/module-$m.json"
  done
  echo "exit $code" > "$DR/Library/BoldOS/current/modules/first/remove.sh"; rm -f "$T/later.ran"
  cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
  out=$(BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" 2>&1); rc=$?
  if [ $code = 75 ]; then
    expect "a remove with exit 75: the run goes on to its end (exit 3), and keeps that module's receipt and values only" sh -c "
      [ $rc -eq 3 ] && [ -f '$T/later.ran' ] && [ ! -d '$DR/Library/BoldOS' ] && [ -f '$AS/receipts/module-first.json' ] &&
      [ -f '$AS/modules/first/prior' ] && [ ! -e '$AS/receipts/module-later.json' ] && [ ! -e '$AS/modules/later' ] &&
      printf '%s\n' \"\$1\" | tail -n 1 | grep -qx 'left: module first (some settings not put back)'" _ "$out"
    expect "and it says what to do, not that a script was missing" sh -c "
      printf '%s\n' \"\$1\" | grep -q '^To put them back: .*install BoldOS again, then run sudo boldos uninstall' && ! printf '%s\n' \"\$1\" | grep -q 'no remove script'" _ "$out"
    # What it says works: a new install, and the same module's remove runs again.
    make_payload 9.9.9; pre && post; d="$DR/Library/BoldOS/current/modules/first"; mkdir -p "$d"
    printf '{"name":"first","commands":{"remove":"remove.sh"}}\n' > "$d/module.json"; printf 'cp "$BOLD_STATE/modules/first/prior" "%s/first.prior"\n' "$T" > "$d/remove.sh"
    cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
    BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1; rc=$?
    expect "a new install and uninstall puts them back" sh -c "[ $rc -eq 0 ] && [ \"\$(cat '$T/first.prior')\" = prior ] && [ ! -e '$AS/receipts' ]"
  else
    expect "a remove with exit 1 stops the run (control)" sh -c "[ $rc -eq 1 ] && [ ! -e '$T/later.ran' ] && [ -f '$AS/receipts/module-first.json' ]"
    # The run before kept a module and then stopped: this run's own result counts.
    echo module-first > "$AS/receipts/.kept"; cp "$AS/receipts/.kept" "$AS/receipts/.kept-unread"
    echo "exit 0" > "$DR/Library/BoldOS/current/modules/first/remove.sh"
    BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1; rc=$?
    expect "the next run after a stop does not say that a module is left when it is not" sh -c "[ $rc -eq 0 ] && [ ! -e '$AS/receipts' ]"
  fi
done

# A verify_only module has no remove script and changed nothing: its receipt just goes (an earlier `module repair` left it).
fresh_install
d="$DR/Library/BoldOS/current/modules/look"; mkdir -p "$d"
printf '{"name":"look","verify_only":true,"commands":{}}\n' > "$d/module.json"
printf '{"v":1,"kind":"module","id":"look","ts":"2026-12-10T00:00:00.000Z","by":"test"}\n' > "$AS/receipts/module-look.json"
mkdir -p "$AS/receipts-owed"; printf '{"txn":"t-5","modules":["look"]}\n' > "$AS/receipts-owed/t-5.json"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" 2>&1); rc=$?
expect "verify_only module without a remove script: exit 0, no warning, its receipt goes" sh -c "
  [ $rc -eq 0 ] && ! printf '%s\n' \"\$1\" | grep -q 'NOT restored' && [ ! -e '$AS/receipts/module-look.json' ]" _ "$out"

# ---- 7a3. a pool user whose live uid is not its receipt's (a macOS update moved it, or another account took the
# name) and a role user that shares its uid: never signalled, swept or deleted; the receipts stay; exit 3. The pool
# user that matches is swept (temp dirs) and deleted.
fresh_install
printf '_boldapp1 903\n_boldapp2 905\n' >> "$FAKE/users"
for n in 1:903 2:904; do
  printf '{"v":1,"kind":"user","id":"_boldapp%s","home":"/var/empty","pool":true,"uid":%s}\n' "${n%:*}" "${n#*:}" > "$AS/receipts/user-_boldapp${n%:*}.json"
done
web=$(awk '$1=="_boldweb"{print $2}' "$FAKE/users"); echo "_other $web" >> "$FAKE/users"
printf '%s 811\n%s 812\n' 905 "$web" > "$FAKE/procs"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"; : > "$DR/.meta.log"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings 2>&1); rc=$?
expect "identity: a moved pool user and a role user on a shared uid are not signalled or deleted, and their receipts stay" sh -c "
  ! grep -q 'uid 905' '$DR/.meta.log' && ! grep -q \"uid $web \" '$DR/.meta.log' &&
  ! grep -q 'Users _boldapp2' '$FAKE/dscl.log' && ! grep -q 'Users _boldweb' '$FAKE/dscl.log' &&
  [ -f '$AS/receipts/user-_boldapp2.json' ] && [ -f '$AS/receipts/user-_boldweb.json' ]"
expect "identity: the matching pool user is swept and deleted; exit 3 names both left accounts" sh -c "
  grep -qx 'sweep uid 903' '$DR/.meta.log' && grep -qx 'delete Users _boldapp1' '$FAKE/dscl.log' && [ ! -e '$AS/receipts/user-_boldapp1.json' ] &&
  [ $rc -eq 3 ] && printf '%s\n' \"\$1\" | grep -q '^left: user _boldapp2 (not the account BoldOS recorded' &&
  printf '%s\n' \"\$1\" | grep -q '^left: user _boldweb (not the account BoldOS recorded'" _ "$out"

# ---- 7a4. the directory does not answer a listing: a fresh install fails at the accounts, and makes none
reset_fakes; rm -rf "$DR"; mkdir -p "$DR"; make_payload 9.9.9; rm -f "$FAKE/ps.n"
( DSCL_LIST_FAIL=1; export DSCL_LIST_FAIL; pre >/dev/null 2>&1; post >/dev/null 2>&1 ); rc=$?
expect "failed listing: postinstall fails and makes no account (it is never an empty directory)" sh -c "
  [ $rc -ne 0 ] && grep -q 'could not be read' '$T/err' && ! grep -q '^create ' '$FAKE/dscl.log' && ! grep -q '^set ' '$FAKE/dscl.log' &&
  ! grep -q '^merge ' '$FAKE/dscl.log' && [ \"\$(grep -c . '$FAKE/groups')\" = 1 ] && [ \"\$(grep -c . '$FAKE/users')\" = 2 ]"

# ---- 7a5. dscl refuses one step of a fresh install's account: the account has no uid yet (the fake models it), the
# install fails, and the next run finishes the same account, which counts as made by this install
for k in RealName IsHidden Password; do
  reset_fakes; rm -rf "$DR"; mkdir -p "$DR"; make_payload 9.9.9; rm -f "$FAKE/ps.n"
  ( DSCL_CREATE_FAIL="Users $k"; export DSCL_CREATE_FAIL; pre >/dev/null 2>&1; post >/dev/null 2>&1 ); rc=$?
  expect "create refused at $k: postinstall fails, and no account it left part made has a uid" sh -c "
    [ $rc -ne 0 ] && grep -q '^refused ' '$FAKE/dscl.log' && ! grep -q '^set Users [^ ]* UniqueID' '$FAKE/dscl.log' &&
    ! awk '\$1 ~ /^_bold/ && \$2 != \"-\"' '$FAKE/users' | grep -q ."
  : > "$FAKE/dscl.log"; pre >/dev/null 2>&1; post; rc=$?
  expect "create refused at $k: the next run finishes it with an id from 900-999, recorded as created" sh -c "
    [ $rc -eq 0 ] && svc=\$(awk '\$1==\"_boldsvc\"{print \$2}' '$FAKE/users') && [ \"\$svc\" -ge 900 ] && [ \"\$svc\" -le 999 ] &&
    grep -q \"\\\"uid\\\":\$svc,\\\"id_baseline\\\":\\\"created\\\"\" '$AS/receipts/user-_boldsvc.json'"
done

# ---- 7a5b. a reinstall over the accounts that --leave-accounts left, where macOS 27 refuses to write their home and id
# again (the M6 over ssh, 2026-12-27: the install failed)
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
DSCL_DELETE_FAIL=1 BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings --leave-accounts >/dev/null 2>&1
ids=$(cat "$FAKE/users"); make_payload 9.9.9
( DSCL_KEEP=1; export DSCL_KEEP; pre >/dev/null 2>&1 && post >/dev/null 2>&1 ); rc=$?
expect "reinstall over left accounts, home and id locked by macOS: exit 0, the same ids" sh -c "[ $rc -eq 0 ] && [ \"\$(cat '$FAKE/users')\" = '$ids' ]"

# ---- 7a6. a reinstall over accounts an uninstall left (--leave-accounts) whose live ids are not the recorded ones:
# postinstall writes nothing to them (no Password, home, shell or group), keeps their receipts, warns, and the install
# still succeeds; the matching account is set again as before
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
DSCL_DELETE_FAIL=1 BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings --leave-accounts >/dev/null 2>&1
awk '$1=="_boldweb"{$2=950}1' "$FAKE/users" > "$T/u" && mv "$T/u" "$FAKE/users"
awk '$1=="_boldctl"{$2=960}1' "$FAKE/groups" > "$T/g" && mv "$T/g" "$FAKE/groups"
web_rc=$(cat "$AS/receipts/user-_boldweb.json"); ctl_rc=$(cat "$AS/receipts/group-_boldctl.json")
make_payload 9.9.9; : > "$FAKE/dscl.log"; : > "$T/err"
pre && post; rc=$?
expect "reinstall over a moved account: exit 0, nothing written to _boldweb or _boldctl, their receipts unchanged" sh -c "
  [ $rc -eq 0 ] && ! grep -q 'Users _boldweb' '$FAKE/dscl.log' && ! grep -q 'Groups _boldctl' '$FAKE/dscl.log' &&
  ! grep -q '^merge /Groups/_boldctl' '$FAKE/dscl.log' &&
  [ \"\$(cat '$AS/receipts/user-_boldweb.json')\" = \"\$1\" ] && [ \"\$(cat '$AS/receipts/group-_boldctl.json')\" = \"\$2\" ]" _ "$web_rc" "$ctl_rc"
expect "reinstall over a moved account: a warning names each, and the matching _boldsvc is set again" sh -c "
  grep -q '_boldweb (uid 950) is not the account BoldOS recorded' '$T/err' && grep -q '_boldctl (gid 960) is not the group BoldOS recorded' '$T/err' &&
  grep -q 'not_ours' '$AS/install.jsonl' && grep -q '^set Users _boldsvc Password \*' '$FAKE/dscl.log'"

# ---- 7a6b. the recovery from an id collision (docs/parts/pkg.md, "When an id collides"): uninstall leaves the shared
# _boldweb and says how to compare it, a person deletes it, and a new install makes it again with another uid. Its
# receipt holds the new id and GeneratedUID, not the old ones (else verify stays red for good).
fresh_install
web=$(awk '$1=="_boldweb"{print $2}' "$FAKE/users"); echo "_other $web" >> "$FAKE/users"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings 2>&1); rc=$?
expect "collision: uninstall exits 3, keeps the receipt with its id, and says how to compare and delete the account" sh -c "
  [ $rc -eq 3 ] && grep -q '\"uid\":$web,' '$AS/receipts/user-_boldweb.json' &&
  printf '%s\n' \"\$1\" | grep -q 'sudo dscl . -delete /Users/<name>'" _ "$out"
PATH="$FAKE/bin:$PATH" FAKE="$FAKE" dscl . -delete /Users/_boldweb
sed 's/"guid":"[^"]*"/"guid":"00000000-0000-0000-0000-00000000DEAD"/' "$AS/receipts/user-_boldweb.json" > "$T/r" && mv "$T/r" "$AS/receipts/user-_boldweb.json"
make_payload 9.9.9; : > "$T/err"
pre && post; rc=$?
new=$(awk '$1=="_boldweb"{print $2}' "$FAKE/users")
expect "collision: after the hand delete a new install gives _boldweb another uid, and its receipt records only the new one" sh -c "
  [ $rc -eq 0 ] && [ -n '$new' ] && [ '$new' != '$web' ] && grep -q '\"uid\":$new,\"id_baseline\":\"created\"' '$AS/receipts/user-_boldweb.json' &&
  ! grep -q '\"uid\":$web,' '$AS/receipts/user-_boldweb.json' && ! grep -q DEAD '$AS/receipts/user-_boldweb.json' &&
  grep -q '\"guid\":' '$AS/receipts/user-_boldweb.json' && ! grep -q 'not the account BoldOS recorded' '$T/err'"

# ---- 7a7. uninstall: a directory read that fails is not "no such account", and a pool user whose temp files were
# not all removed is not deleted: both keep their receipts, and the run exits 3 with a left: line for each. A receipt
# that is not the account's (another kind, a malformed uid) and a _boldctl on another gid are never deleted either.
fresh_install
printf '_boldapp1 903\n' >> "$FAKE/users"
printf '{"v":1,"kind":"user","id":"_boldapp1","home":"/var/empty","pool":true,"uid":903}\n' > "$AS/receipts/user-_boldapp1.json"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"; : > "$DR/.meta.log"
out=$(DSCL_READ_FAIL=_boldweb BOLD_TEST_SWEEP_FAIL=903 BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings 2>&1); rc=$?
expect "unread and unswept: neither is deleted, both receipts stay, exit 3, a left: line each; _boldsvc goes" sh -c "
  [ $rc -eq 3 ] && ! grep -q 'delete Users _boldweb' '$FAKE/dscl.log' && ! grep -q 'delete Users _boldapp1' '$FAKE/dscl.log' &&
  [ -f '$AS/receipts/user-_boldweb.json' ] && [ -f '$AS/receipts/user-_boldapp1.json' ] && grep -qx 'delete Users _boldsvc' '$FAKE/dscl.log' &&
  printf '%s\n' \"\$1\" | grep -q '^left: user _boldweb (the directory could not be read' &&
  printf '%s\n' \"\$1\" | grep -q '^left: user _boldapp1 (its files in the temp dirs could not all be removed'" _ "$out"
fresh_install
sed 's/"uid":\([0-9]*\)/"uid":"\1"/' "$AS/receipts/user-_boldweb.json" > "$T/r" && mv "$T/r" "$AS/receipts/user-_boldweb.json"
sed 's/"kind":"user"/"kind":"group"/' "$AS/receipts/user-_boldsvc.json" > "$T/r" && mv "$T/r" "$AS/receipts/user-_boldsvc.json"
awk '$1=="_boldctl"{$2=960}1' "$FAKE/groups" > "$T/g" && mv "$T/g" "$FAKE/groups"
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"; : > "$DR/.meta.log"
out=$(BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings 2>&1); rc=$?
expect "receipt identity: a malformed uid, another kind and a moved _boldctl are not deleted; receipts stay; exit 3" sh -c "
  [ $rc -eq 3 ] && ! grep -q '^delete ' '$FAKE/dscl.log' &&
  [ -f '$AS/receipts/user-_boldweb.json' ] && [ -f '$AS/receipts/user-_boldsvc.json' ] && [ -f '$AS/receipts/group-_boldctl.json' ] &&
  printf '%s\n' \"\$1\" | grep -q '^left: user _boldweb (not the account' && printf '%s\n' \"\$1\" | grep -q '^left: user _boldsvc (not the account' &&
  printf '%s\n' \"\$1\" | grep -q '^left: group _boldctl (not the group'" _ "$out"
# record_id: a GeneratedUID that is empty or not one fails, and the receipt keeps no guid
printf '{"v":1,"kind":"user","id":"_x","uid":901,"id_baseline":"created"}\n' > "$T/rid.json"
( here="$SCRIPTS"; . "$SCRIPTS/lib.sh"; record_id "$T/rid.json" uid 901 "" found ); r1=$?
( here="$SCRIPTS"; . "$SCRIPTS/lib.sh"; record_id "$T/rid.json" uid 901 "not-a-guid" found ); r2=$?
( here="$SCRIPTS"; . "$SCRIPTS/lib.sh"; record_id "$T/rid.json" uid 901 "ABCDEF00-0000-0000-0000-000000000001" found ); r3=$?
expect "record_id: an empty or malformed GeneratedUID fails; a good one is recorded" sh -c "
  [ $r1 -ne 0 ] && [ $r2 -ne 0 ] && [ $r3 -eq 0 ] && grep -q '\"guid\":\"ABCDEF00-0000-0000-0000-000000000001\"' '$T/rid.json'"

# ---- 7b. macOS 27 refuses the account deletes (since 2026-12-14 they come first, step 1c): the run stops with exit 3
# before anything else is removed, so "run sudo boldos uninstall again in Terminal" is true; the CLI is still there
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"; : > "$FAKE/pkgutil.log"
printf '{"v":1,"mode":"armed","last_resort":"armed","uids":[201,501]}\n' > "$AS/lifeboat/rules.json"
cp "$AS/lifeboat/rules.json" "$T/rules-owner"; sort "$FAKE/loaded" > "$T/loaded-before"
out=$(DSCL_DELETE_FAIL=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings 2>"$T/err"); rc=$?
expect "refused delete: uninstall stops with exit 3" [ "$rc" -eq 3 ]
expect "refused delete: the Mac is put back: every booted-out label is loaded again and the owner's lifeboat rules are back" sh -c "
  grep -q '^bootout co.boldos.lifeboat' '$FAKE/launchctl.log' && grep -q '^bootstrap co.boldos.lifeboat' '$FAKE/launchctl.log' &&
  [ \"\$(sort '$FAKE/loaded' | uniq)\" = \"\$(uniq '$T/loaded-before')\" ] && [ -s '$T/loaded-before' ] &&
  cmp -s '$AS/lifeboat/rules.json' '$T/rules-owner' && [ ! -e '$AS/lifeboat/rules.json.pre-uninstall' ] &&
  [ -f '$DR/Library/LaunchDaemons/co.boldos.lifeboat.plist' ] && ls '$AS/receipts' | grep -q '^launchd-'"
expect "refused delete: nothing else is removed: the release, the CLI link, the plists and every receipt stay; no pkgutil" sh -c "
  [ -d '$DR/Library/BoldOS/releases/9.9.9' ] && [ -L '$DR/usr/local/bin/boldos' ] && ls '$AS/receipts' | grep -q '^plist-' &&
  [ -f '$AS/receipts/user-_boldsvc.json' ] && [ -f '$AS/receipts/group-_boldctl.json' ] && [ ! -s '$FAKE/pkgutil.log' ] &&
  ! grep -q 'delete Groups' '$FAKE/dscl.log' && [ \$(grep -c '^delete Users ' '$FAKE/dscl.log') -eq 2 ]"
expect "refused delete: the message gives the console step and --leave-accounts, then names the accounts" sh -c "
  [ \"\$(printf '%s\n' \"\$1\" | tail -n 2 | tr '\n' '|')\" = 'left: user _boldweb|left: user _boldsvc|' ] &&
  printf '%s\n' \"\$1\" | grep -q 'Nothing is removed: BoldOS runs again as before' && printf '%s\n' \"\$1\" | grep -q 'Run: sudo boldos uninstall$' &&
  printf '%s\n' \"\$1\" | grep -q 'click Allow' && printf '%s\n' \"\$1\" | grep -q 'sudo boldos uninstall --leave-accounts'" _ "$out"

# ---- 7c. --leave-accounts: the rest goes, the accounts and their receipts stay, the last lines name them, exit 3
: > "$FAKE/dscl.log"; : > "$FAKE/pkgutil.log"
out=$(DSCL_DELETE_FAIL=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings --leave-accounts 2>"$T/err"); rc=$?
expect "leave-accounts: uninstall exits 3" [ "$rc" -eq 3 ]
expect "leave-accounts: the group delete and every pkgutil --forget still ran" sh -c "
  grep -qx 'delete Groups _boldctl' '$FAKE/dscl.log' && [ \$(grep -c '^delete Users ' '$FAKE/dscl.log') -eq 2 ] &&
  grep -q 'forget com.boldos.pkg\$' '$FAKE/pkgutil.log' && grep -q 'forget com.boldos.release.9.9.9\$' '$FAKE/pkgutil.log' && grep -q 'forget co.boldos.release.9.9.10\$' '$FAKE/pkgutil.log'"
expect "leave-accounts: the receipts of the accounts are kept, every other receipt is gone" sh -c "
  [ \"\$(ls '$AS/receipts' | tr '\n' ' ')\" = 'group-_boldctl.json user-_boldsvc.json user-_boldweb.json ' ] && [ ! -e '$DR/Library/BoldOS' ]"
expect "leave-accounts: the last lines name the accounts, after a dscl step that works at the Mac (the CLI is gone)" sh -c "
  [ \"\$(printf '%s\n' \"\$1\" | tail -n 3 | tr '\n' '|')\" = 'left: user _boldweb|left: user _boldsvc|left: group _boldctl|' ] &&
  printf '%s\n' \"\$1\" | grep -q 'sudo dscl . -delete /Users/<name>' && ! printf '%s\n' \"\$1\" | grep -q 'Run: sudo boldos uninstall' &&
  ! printf '%s\n' \"\$1\" | grep -q 'sysadminctl'" _ "$out"
# the reinstall check (preinstall) accepts accounts that still have their receipts
pre; rc=$?
expect "refused delete: a reinstall's preinstall accepts the kept accounts" [ "$rc" -eq 0 ]
users_before=$(cat "$FAKE/users" "$FAKE/groups"); : > "$FAKE/dscl.log"; make_payload 9.9.9
post; rc=$?
expect "refused delete: postinstall reuses the kept users and group (same ids, no create, no duplicate)" sh -c "
  [ $rc -eq 0 ] && [ \"\$(cat '$FAKE/users' '$FAKE/groups')\" = \"\$1\" ] && ! grep -q '^create ' '$FAKE/dscl.log'" _ "$users_before"
: > "$FAKE/dscl.log"
# the release (and its libexec/uninstall) is gone by now: run the same script from the pkg's scripts
out=$(sh "$SCRIPTS/uninstall" --keep-settings 2>&1); rc=$?
expect "refused delete: a later run (deletes allowed) removes the accounts and the receipts, exit 0" sh -c "
  [ $rc -eq 0 ] && ! grep -q _bold '$FAKE/users' && ! grep -q _bold '$FAKE/groups' && [ ! -e '$AS/receipts' ]"

# ---- 7c2. --leave-accounts where macOS allows the deletes (the test Mac, 2026-12-17: --purge --yes --leave-accounts
# removed the _bold users and the group). The flag only goes on past a refusal; it does not keep an account.
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/dscl.log"
out=$(sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings --leave-accounts 2>&1); rc=$?
expect "leave-accounts, deletes allowed: exit 0, the users and the group are deleted, no left: line" sh -c "
  [ $rc -eq 0 ] && grep -qx 'delete Users _boldsvc' '$FAKE/dscl.log' && grep -qx 'delete Groups _boldctl' '$FAKE/dscl.log' &&
  ! grep -q _bold '$FAKE/users' && ! grep -q _bold '$FAKE/groups' && ! printf '%s\n' \"\$1\" | grep -q '^left:'" _ "$out"

# ---- 7b2. review round 3: every exit between the lift and the account gate puts the Mac back (a trap). Run 1 fails in
# 1a (a process that no signal ends): the labels come back and the owner's rules too; a second run then saves the
# OWNER's rules, not dry run, and a refusal restores those.
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
printf '{"v":1,"mode":"armed","last_resort":"armed","uids":[201]}\n' > "$AS/lifeboat/rules.json"; cp "$AS/lifeboat/rules.json" "$T/rules-owner"
sort "$FAKE/loaded" > "$T/loaded-before"
svc=$(awk '$1=="_boldsvc"{print $2}' "$FAKE/users"); printf '%s 901\n' "$svc" > "$FAKE/procs"
mkdir -p "$T/nokill"; printf '#!/bin/sh\nawk -v u="$2" %s "$FAKE/procs"\n' "'\$1==u{print \$2}'" > "$T/nokill/pgrep"; chmod +x "$T/nokill/pgrep"
PATH="$T/nokill:$PATH" BOLD_TEST_STOP_WAIT=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1; rc=$?
expect "trap: a run that fails in 1a puts every label and the owner's rules back" sh -c "
  [ $rc -eq 1 ] && [ \"\$(sort '$FAKE/loaded' | uniq)\" = \"\$(uniq '$T/loaded-before')\" ] &&
  cmp -s '$AS/lifeboat/rules.json' '$T/rules-owner' && [ ! -e '$AS/lifeboat/rules.json.pre-uninstall' ]"
: > "$FAKE/procs"
cp "$AS/lifeboat/rules.json" "$AS/lifeboat/rules.json.pre-uninstall"; printf '{"v":1,"mode":"dry-run"}\n' > "$AS/lifeboat/rules.json"
DSCL_DELETE_FAIL=1 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1
expect "a saved owner's copy left by a killed run is never overwritten: the refusal restores the owner's rules" cmp -s "$AS/lifeboat/rules.json" "$T/rules-owner"

# ---- 7b3. an update that arms during the lift wait: re-checked once helperd is gone; exit 75 and everything back
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
sort "$FAKE/loaded" > "$T/loaded-before"
mkdir -p "$T/arm"; printf '#!/bin/sh\n[ "$1" = bootout ] && [ "$2" = system/co.boldos.helperd ] && echo co.boldos.deadman.update >> "%s/loaded"\nexec "%s/bin/launchctl" "$@"\n' "$FAKE" "$FAKE" > "$T/arm/launchctl"; chmod +x "$T/arm/launchctl"
PATH="$T/arm:$PATH" sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"; rc=$?
expect "in flight after the wait: exit 75, the labels are loaded again, the release stays" sh -c "
  [ $rc -eq 75 ] && grep -q 'still in progress' '$T/err' && [ -d '$DR/Library/BoldOS/releases/9.9.9' ] &&
  grep -q '^bootstrap co.boldos.helperd' '$FAKE/launchctl.log' && grep -qx co.boldos.helperd '$FAKE/loaded'"
grep -vx co.boldos.deadman.update "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"

# ---- 7b4. a partial delete (_boldweb deleted, _boldsvc refused) does not say "runs again as before"
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
: > "$FAKE/launchctl.log"
out=$(DSCL_DELETE_FAIL_USER=_boldsvc sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings 2>/dev/null); rc=$?
expect "partial delete: exit 3, the message says partly removed and names the deleted account" sh -c "
  [ $rc -eq 3 ] && printf '%s\n' \"\$1\" | grep -q 'partly removed: the account(s) _boldweb were deleted' &&
  ! printf '%s\n' \"\$1\" | grep -q 'runs again as before'" _ "$out"
expect "partial delete: web (its account is gone) is not loaded again; helperd is" sh -c "
  ! grep -q '^bootstrap co.boldos.web' '$FAKE/launchctl.log' && grep -q '^bootstrap co.boldos.helperd' '$FAKE/launchctl.log'"

# ---- 7b5. an unconfirmed lift (status.json older than the dry-run rules, the ledger not empty) is reported
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
echo '{"demoted":0}' > "$AS/lifeboat/status.json"; touch -t 202001010000 "$AS/lifeboat/status.json"
echo '{"v":1,"demoted":[[4242,1,201,1,1,4242]]}' > "$AS/lifeboat/demotions.json"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"
expect "lift: a stale demoted:0 is not taken as a lift; the warning says it is not confirmed" grep -q 'did not confirm the lift' "$T/err"
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"
expect "lift: no ledger entries, no warning (negative control)" sh -c "! grep -q 'did not confirm' '$T/err'"
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
echo '{"demoted":0}' > "$AS/lifeboat/status.json"; touch -t 202001010000 "$AS/lifeboat/status.json"
echo '{"v":1,"demoted":[]}' > "$AS/lifeboat/demotions.json"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"
expect "lift: an empty ledger in the real format, no warning (negative control)" sh -c "! grep -q 'did not confirm' '$T/err'"

# ---- 7b5b. a status.json that names an older rules inode is stale even when its mtime is newer (rules_ino wins)
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
ino=$(stat -f %i "$AS/lifeboat/rules.json")
printf '{"demoted":0,"rules_ino":%s}\n' "$ino" > "$AS/lifeboat/status.json"; touch -t 209901010000 "$AS/lifeboat/status.json"
echo '{"v":1,"demoted":[[4242,1,201,1,1,4242]]}' > "$AS/lifeboat/demotions.json"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"
expect "lift: rules_ino of the old rules file (mtime newer): not a lift, the warning says so" grep -q 'did not confirm the lift' "$T/err"

# ---- 7b5c. a confirmed change whose receipts are owed: its module's remove runs (newest first) and the marker goes
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
mkdir -p "$AS/receipts-owed"; printf '{"txn":"t-1","modules":["demo"]}\n' > "$AS/receipts-owed/t-1.json"
rm -f "$T/remove.marker"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1; rc=$?
expect "owed receipt: the module's remove ran with no receipt, the marker is gone, exit 0" sh -c "
  [ $rc -eq 0 ] && [ -f '$T/remove.marker' ] && [ ! -e '$AS/receipts-owed' ]"
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
mkdir -p "$AS/receipts-owed"; printf '{"txn":"t-2","modules":["ghost"]}\n' > "$AS/receipts-owed/t-2.json"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1; rc=$?
expect "owed receipt with no remove script: exit 3 and the marker stays (negative control)" sh -c "
  [ $rc -eq 3 ] && [ -f '$AS/receipts-owed/t-2.json' ]"

# ---- 7b5d. a confirmed change with no receipt and no owed marker (deadman/<txn>/arm.json, claimed by confirm):
# its module's remove runs; an arm.json claimed by the dead-man's fire is not a confirmed change (negative control)
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
mkdir -p "$AS/deadman/t-3/claimed"; echo confirm > "$AS/deadman/t-3/claimed/by"
printf '{"txn":"t-3","modules":["demo"]}\n' > "$AS/deadman/t-3/arm.json"; rm -f "$T/remove.marker"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1
expect "confirmed change with no receipt: its module's remove ran" [ -f "$T/remove.marker" ]
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
mkdir -p "$AS/deadman/t-4/claimed"; echo deadman > "$AS/deadman/t-4/claimed/by"
printf '{"txn":"t-4","modules":["demo"]}\n' > "$AS/deadman/t-4/arm.json"; rm -f "$T/remove.marker"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" >/dev/null 2>&1
expect "an arm.json claimed by the fire (rolled back): no remove runs for it (negative control)" [ ! -f "$T/remove.marker" ]

# ---- 7b5e. a loaded daemon whose launchd receipt is gone (a run that failed after the gate, then a reboot) is booted out
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
rm -f "$AS"/receipts/launchd-*helperd*.json; : > "$FAKE/launchctl.log"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1
expect "receipt-less loaded helperd: booted out before the payload goes" grep -qx 'bootout co.boldos.helperd' "$FAKE/launchctl.log"

# ---- 7b5f. a launchctl print that fails other than 113 ("no such service") counts as loaded: the agent is booted
# out, not deleted under a live process (Astra r4 #21 / r5 #12); 113 means absent (negative control)
for case in fails absent; do
  fresh_install
  cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
  mkdir -p "$DR/Library/LaunchAgents"; : > "$DR/Library/LaunchAgents/co.boldos.app.demo.plist"
  printf '{"v":1,"kind":"app","id":"demo","session_agent":"co.boldos.app.demo"}\n' > "$AS/receipts/app-demo.json"
  if [ $case = fails ]; then echo gui/501/co.boldos.app.demo > "$FAKE/print-fails"; else rm -f "$FAKE/print-fails"; fi
  : > "$FAKE/launchctl.log"
  BOLD_TEST_AGENT_WAIT=1 BOLD_TEST_GUI_UIDS=501 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"
  if [ $case = fails ]; then
    expect "print fails (exit 5): the agent is booted out and the failure is named" sh -c "
      grep -q 'bootout.*co.boldos.app.demo' '$FAKE/launchctl.log' && grep -q 'treating it as loaded' '$T/err'"
  else
    expect "print says no such service (113): no boot-out for it (negative control)" sh -c "! grep -q 'bootout.*co.boldos.app.demo' '$FAKE/launchctl.log'"
  fi
done
rm -f "$FAKE/print-fails"

# ---- 7b5g. an odd print answer for a job that is in fact gone: its boot-out fails, launchd then says 113, and the
# uninstall goes on (Astra r7 N6); a boot-out that fails while the job stays (print 0) still stops it (negative control)
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
mkdir -p "$DR/Library/LaunchAgents"; : > "$DR/Library/LaunchAgents/co.boldos.app.demo.plist"
printf '{"v":1,"kind":"app","id":"demo","session_agent":"co.boldos.app.demo"}\n' > "$AS/receipts/app-demo.json"
echo gui/501/co.boldos.app.demo > "$FAKE/print-fails-once"
BOLD_TEST_GUI_UIDS=501 sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>"$T/err"; rc=$?
expect "odd print, job gone: the failed boot-out is accepted and the uninstall finishes" sh -c "[ $rc -eq 0 ] && [ ! -e '$DR/Library/LaunchAgents/co.boldos.app.demo.plist' ]"
rm -f "$FAKE/print-fails-once"

# ---- 7b6. an interrupted fire's working copies (*.plist.cur, *.plist.dm) are swept
fresh_install
cp "$SCRIPTS/uninstall" "$SCRIPTS/lib.sh" "$SCRIPTS/names.sh" "$DR/Library/BoldOS/releases/9.9.9/libexec/"
echo x > "$DR/Library/LaunchDaemons/co.boldos.web.plist.cur"; echo x > "$DR/Library/LaunchDaemons/co.boldos.web.plist.dm"
echo x > "$DR/Library/LaunchDaemons/com.example.other.plist.cur"
sh "$DR/Library/BoldOS/releases/9.9.9/libexec/uninstall" --keep-settings >/dev/null 2>&1
expect "fire leftovers: ours swept, a stranger's kept (negative control)" sh -c "
  [ ! -e '$DR/Library/LaunchDaemons/co.boldos.web.plist.cur' ] && [ ! -e '$DR/Library/LaunchDaemons/co.boldos.web.plist.dm' ] &&
  [ -f '$DR/Library/LaunchDaemons/com.example.other.plist.cur' ]"

# ---- 7c. a first install over ssh on a headless Mac: installd runs the scripts (root all the way up), no
#          SUDO_USER, root at the console, no install.json. The administrator names the owner in install-owner.
headless_pre() { ( USER='' SUDO_USER='' sh "$SCRIPTS/preinstall" 2>"$T/err" ); }
reset_fakes; rm -rf "$DR"; mkdir -p "$DR"; make_payload 9.9.9; touch "$FAKE/ps.rootonly"; echo root > "$FAKE/console"
headless_pre; rc=$?
expect "headless first install without install-owner: refused, and the refusal names the file" sh -c "
  [ $rc -ne 0 ] && grep -q 'no install owner' '$T/err' && grep -q 'install-owner' '$T/err'"
mkdir -p "$AS"; echo "$ME" > "$AS/install-owner"; chmod 0664 "$AS/install-owner"
headless_pre; rc=$?
expect "headless: a group-writable install-owner is not trusted" [ "$rc" -ne 0 ]
rm -f "$AS/install-owner"; echo "$ME" > "$T/owner.src"; ln -s "$T/owner.src" "$AS/install-owner"
headless_pre; rc=$?
expect "headless: a symlinked install-owner is not trusted" [ "$rc" -ne 0 ]
rm -f "$AS/install-owner"; echo _boldsvc > "$AS/install-owner"; chmod 0644 "$AS/install-owner"
headless_pre; rc=$?
expect "headless: install-owner naming a role account (not a person) is refused" [ "$rc" -ne 0 ]
echo "$ME" > "$AS/install-owner"; chmod 0644 "$AS/install-owner"
headless_pre; rc=$?
expect "headless: a root-owned 0644 install-owner names the owner" sh -c "[ $rc -eq 0 ] && grep -q '\"owner\":\"$ME\"' '$AS/pre-install.json'"
( USER='' SUDO_USER='' sh "$SCRIPTS/postinstall" 2>>"$T/err" ); rc=$?
expect "headless: postinstall records the owner in install.json and deletes install-owner" sh -c "
  [ $rc -eq 0 ] && grep -q '\"installer_user\":\"$ME\"' '$AS/install.json' && [ ! -e '$AS/install-owner' ]"
rm -f "$FAKE/ps.rootonly" "$FAKE/console"

# ---- 8. build-pkg: every launched program is in the release (0.1.18 shipped a bold-lifeboat launcher without
#         bold-lifeboat). The release is built from build-pkg's own lists, then checked with build-pkg's guard.
BP="$ROOT/scripts/release/build-pkg"; SO="$ROOT/scripts/release/sign-one"; CHK="$ROOT/scripts/release/check-release-bins.sh"
bins=$(sed -n 's/^RELEASE_BINS="\(.*\)"$/\1/p' "$BP"); launched=$(sed -n 's/^LAUNCHED="\(.*\)"$/\1/p' "$BP")
names=$(sed -n 's/^pub const NAMES: \[&str; [0-9]*\] = \[\(.*\)\];$/\1/p' "$ROOT/crates/bold-launch/src/main.rs" | tr -d '",')
expect "build-pkg: the launcher loop is bold-launch's NAMES" sh -c "[ -n '$launched' ] && [ '$launched' = '$names' ]"
expect "build-pkg: the launcher loop and the guard use the one list" sh -c "
  grep -q '^for n in \$LAUNCHED; do\$' '$BP' && grep -q 'check-release-bins.sh\" \"\$REL\" \$LAUNCHED\$' '$BP'"
# CARGO_TARGET_DIR: build-pkg copies every binary from cargo's real output folder, never a fixed target/release.
expect "build-pkg: the binaries come from \${CARGO_TARGET_DIR:-target}, the Intel ones from its x86_64 folder" sh -c "
  grep -q '^TGT=\"\${CARGO_TARGET_DIR:-target}/\${TARGET:+\$TARGET/}release\"\$' '$BP' && ! grep -v '^ *#' '$BP' | grep -q 'target/release'"
# The release version reaches the binaries: build-pkg gives it to cargo, and bold-helperd reads it at build time.
expect "build-pkg: cargo builds with BOLD_BUILD_VERSION, which bold-helperd's VERSION reads" sh -c "
  grep -q '^BOLD_BUILD_VERSION=\"\$VERSION\" cargo build --release ' '$BP' &&
  grep -q 'option_env!(\"BOLD_BUILD_VERSION\")' '$ROOT/crates/bold-helperd/src/lib.rs'"
FREL="$T/rel"; mkdir -p "$FREL/bin"
# bold-sup, bold-mdexclude, bold-power and bold-prompt: build-pkg copies them on their own lines, outside RELEASE_BINS.
for n in bold-sup bold-mdexclude bold-power bold-prompt $bins; do printf '#!/bin/sh\n' > "$FREL/bin/$n"; chmod 755 "$FREL/bin/$n"; done
expect "build-pkg: bold-sup, bold-mdexclude, bold-power and bold-prompt are copied into the release's bin" sh -c "
  grep -q '^cp \"\$TGT/bold-sup\" \"\$REL/bin/bold-sup\"\$' '$BP' &&
  grep -q '^cp \"\$SWIFT_OUT/release/bold-mdexclude\" \"\$REL/bin/bold-mdexclude\"\$' '$BP' &&
  grep -q '^cp \"\$POWER_OUT/release/bold-power\" \"\$REL/bin/bold-power\"\$' '$BP' &&
  grep -q '^cp \"\$PROMPT_OUT/release/bold-prompt\" \"\$REL/bin/bold-prompt\"\$' '$BP' &&
  ! printf ' %s ' \"\$(sed -n 's/^LAUNCHED=\"\(.*\)\"\$/\1/p' '$BP')\" | grep -q ' bold-prompt '"
# Each launcher is its own copy, signed with its own name as the identifier (one shared copy gave all of them the
# identifier bold-launch), and the release carries no shared libexec/bold-launch for an older switch to spread.
expect "build-pkg: one launcher copy per name, each signed with its name, none shared" sh -c "
  grep -q 'cp \"\$REL/libexec/launch/\$n\" \"\$WORK/root/Library/BoldOS/bin/\$n\"' '$BP' &&
  grep -q -- '--identifier \"\$(basename \"\$f\")\"' '$SO' &&
  grep -q 'sign-one' '$BP' &&
  ! grep -v '^ *#' '$BP' | grep -q 'libexec/bold-launch'"
# shellcheck disable=SC2086
expect "build-pkg: every launched name is in the release build-pkg copies" sh "$CHK" "$FREL" $launched
# Negative controls: one binary dropped, or not executable, fails the check.
rm "$FREL/bin/bold-lifeboat"
# shellcheck disable=SC2086
expect "build-pkg check: a dropped bold-lifeboat fails" sh -c "! sh '$CHK' '$FREL' $launched 2>/dev/null"
printf '#!/bin/sh\n' > "$FREL/bin/bold-lifeboat"; chmod 644 "$FREL/bin/bold-lifeboat"
# shellcheck disable=SC2086
expect "build-pkg check: a non-executable one fails" sh -c "! sh '$CHK' '$FREL' $launched 2>/dev/null"

# ---- 9. the namespace move (com.boldos -> co.boldos, D7, 2026-12-16). A Mac installed before it is made from a fresh
#         install: its plists, receipts, loaded labels, install.json and an app's session agent carry the old names.
fresh_install
OLD=com.boldos; LDD="$DR/Library/LaunchDaemons"
for n in helperd web supd lifeboat; do
  plutil -replace Label -string "$OLD.$n" "$LDD/co.boldos.$n.plist"; mv "$LDD/co.boldos.$n.plist" "$LDD/$OLD.$n.plist"
  for k in plist launchd; do sed "s/co\.boldos\.$n/$OLD.$n/g" "$AS/receipts/$k-co.boldos.$n.json" > "$AS/receipts/$k-$OLD.$n.json"; rm "$AS/receipts/$k-co.boldos.$n.json"; done
done
# a Mac from before the root and apps supervisor trees has four daemons: no rootsupd or appsupd plist, receipt or loaded
# job, and no folders
rm -f "$LDD/co.boldos.rootsupd.plist" "$AS/receipts/"*rootsupd*; rm -rf "$DR/var/boldos-root" "$AS/registry/root.json" "$AS/registry/root.d"
rm -f "$LDD/co.boldos.appsupd.plist" "$AS/receipts/"*appsupd*; rm -rf "$DR/var/boldos-apps" "$AS/registry/apps.json" "$AS/registry/apps.d"
grep -vx co.boldos.rootsupd "$FAKE/loaded" | grep -vx co.boldos.appsupd > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"
sed "s/co\.boldos/$OLD/" "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"
sed 's/"namespace":"co.boldos"/"namespace":"com.boldos"/' "$AS/install.json" > "$AS/install.json.t"; mv "$AS/install.json.t" "$AS/install.json"
mkdir -p "$DR/Library/LaunchAgents"
printf '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>Label</key><string>%s</string></dict></plist>\n' "$OLD.app.demo" > "$DR/Library/LaunchAgents/$OLD.app.demo.plist"
printf '{"v":1,"kind":"app","id":"demo","session_agent":"%s"}\n' "$OLD.app.demo" > "$AS/receipts/app-demo.json"
echo "gui/501/$OLD.app.demo" >> "$FAKE/loaded"; export BOLD_TEST_GUI_UIDS=501
SVC_UID=$(id_of _boldsvc); printf '%s 701\n' "$SVC_UID" > "$FAKE/procs"
fake_app "$DR/Applications/BoldOS.app" "$OLD.BoldOS" 9.9.9
make_payload 9.9.10
R10="$DR/Library/BoldOS/releases/9.9.10"
printf '#!/bin/sh\necho "$*" >> "%s/cli.log"\nexit 0\n' "$T" > "$R10/bin/boldos"; chmod +x "$R10/bin/boldos"; rm -f "$T/cli.log"
# helperd's `update apply` (update/installing) cannot make the move: preinstall refuses it and changes nothing
mkdir -p "$AS/update"; echo 9.9.10 > "$AS/update/installing"
before=$(snap)
pre; rc=$?
expect "namespace move: preinstall refuses it from update apply and says to open the pkg" sh -c "
  [ $rc -ne 0 ] && grep -q 'boldos update apply cannot make that move' '$T/err'"
expect "namespace move: that refusal changes nothing" [ "$before" = "$(snap)" ]
rm -f "$AS/update/installing"
: > "$FAKE/launchctl.log"; : > "$FAKE/pkgutil.log"; : > "$DR/.meta.log"; : > "$FAKE/dscl.log"
pre && BOLD_TEST_STOP_WAIT=1 post; rc=$?
expect "namespace move: _boldctl is hidden on this upgrade path too" grep -qx 'set Groups _boldctl IsHidden 1' "$FAKE/dscl.log"
expect "namespace move: the pkg moves the Mac: old daemons out (last started first), role processes stopped, new ones in" sh -c "
  [ $rc -eq 0 ] && [ \"\$(grep -v app.demo '$FAKE/launchctl.log' | tr '\n' ' ')\" = 'bootout $OLD.lifeboat bootout $OLD.supd bootout $OLD.web bootout $OLD.helperd bootstrap co.boldos.helperd bootstrap co.boldos.web bootstrap co.boldos.supd bootstrap co.boldos.rootsupd bootstrap co.boldos.appsupd bootstrap co.boldos.lifeboat ' ] &&
  grep -q '^signal TERM uid $SVC_UID _boldsvc\$' '$DR/.meta.log' && [ ! -e '$T/cli.log' ]"
expect "namespace move: new plists and receipts only, install.json names co.boldos, current is 9.9.10, no previous" sh -c "
  for n in helperd web supd rootsupd appsupd lifeboat; do [ -f '$LDD/co.boldos.'\$n.plist ] && [ ! -e '$LDD/$OLD.'\$n.plist ] &&
    [ -f '$AS/receipts/launchd-co.boldos.'\$n.json ] && [ ! -e '$AS/receipts/launchd-$OLD.'\$n.json ] && [ ! -e '$AS/receipts/plist-$OLD.'\$n.json ] || exit 1; done
  [ -d '$DR/var/boldos-root/events/sup' ] && grep -q '\"rows\":\[\]' '$AS/registry/root.json' &&
  grep -q '\"namespace\":\"co.boldos\"' '$AS/install.json' && [ \"\$(readlink '$DR/Library/BoldOS/current')\" = releases/9.9.10 ] &&
  [ ! -L '$DR/Library/BoldOS/previous' ] && grep -q co.boldos.BoldOS '$DR/Applications/BoldOS.app/Contents/Info.plist'"
expect "namespace move: the app's session agent gets the new label in its plist and receipt, and is loaded again" sh -c "
  [ ! -e '$DR/Library/LaunchAgents/$OLD.app.demo.plist' ] &&
  [ \"\$(plutil -extract Label raw '$DR/Library/LaunchAgents/co.boldos.app.demo.plist')\" = co.boldos.app.demo ] &&
  grep -q '\"session_agent\":\"co.boldos.app.demo\"' '$AS/receipts/app-demo.json' &&
  grep -qx 'bootout gui/501/$OLD.app.demo' '$FAKE/launchctl.log' && grep -qx 'bootstrap co.boldos.app.demo' '$FAKE/launchctl.log'"
expect "namespace move: the old pkg identifiers are forgotten, the new one is kept" sh -c "
  grep -qx 'pkgutil --forget com.boldos.pkg' '$FAKE/pkgutil.log' && grep -qx 'pkgutil --forget com.boldos.release.9.9.9' '$FAKE/pkgutil.log' &&
  ! grep -q co.boldos '$FAKE/pkgutil.log'"
# the fake's `list` shows every domain; the real one, run as root, shows the system domain only (not the gui agent)
grep -vx co.boldos.app.demo "$FAKE/loaded" > "$FAKE/loaded.t"; mv "$FAKE/loaded.t" "$FAKE/loaded"
: > "$FAKE/launchctl.log"; pre && post; rc=$?
expect "namespace move: the next pkg is a plain update again (stage, hand the switch to helperd)" sh -c "
  [ $rc -eq 0 ] && [ ! -s '$FAKE/launchctl.log' ] && [ \"\$(cat '$T/cli.log')\" = 'update apply --json' ]"
unset BOLD_TEST_GUI_UIDS

echo "pkg-scripts: $pass passed, $failn failed"
[ "$failn" -eq 0 ]
