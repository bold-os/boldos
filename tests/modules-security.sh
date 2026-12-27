#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the report-only `security` module and the severity/why fields of `emit` (modules/lib/common.sh).
# Every command the script calls is a fake on PATH (spctl, csrutil, launchctl, defaults, pgrep, profiles, id, stat,
# dscl) and
# every system file is under a fake root: no real probe runs against this Mac and nothing needs root.
# Run: sh tests/modules-security.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

fake=$tmp/fake; bin=$tmp/bin; rfs=$tmp/root; mkdir -p "$fake" "$bin"
mk() { printf '#!/bin/sh\necho "%s $*" >> %s/calls.log\n%s\n' "$1" "$fake" "$2" > "$bin/$1"; chmod +x "$bin/$1"; }
# out <name>: the fake's canned answer, or exit 1 when there is none.
mk spctl    'cat '"$fake"'/spctl 2>/dev/null || exit 1'
mk csrutil  'cat '"$fake"'/csrutil 2>/dev/null || exit 1'
mk id       'cat '"$fake"'/uid 2>/dev/null || echo 501'
mk pgrep    'grep -qx "$2" '"$fake"'/procs 2>/dev/null'
mk profiles 'case "$1" in status) cat '"$fake"'/enrollment 2>/dev/null || exit 1 ;; list) cat '"$fake"'/plist 2>/dev/null || exit 1 ;; esac'
mk launchctl 'case "$1" in
  print-disabled) cat '"$fake"'/disabled 2>/dev/null ;;
  print) grep -qx "$2" '"$fake"'/loaded 2>/dev/null ;;
  *) exit 1 ;;
esac'
mk defaults 'case "$*" in
  *TMAutomaticTimeOnlyEnabled*) cat '"$fake"'/ntp_auto 2>/dev/null || exit 1 ;;
  *GuestEnabled*) cat '"$fake"'/guest 2>/dev/null || exit 1 ;;
  *com.apple.nat*) cat '"$fake"'/nat 2>/dev/null || exit 1 ;;
  *DiscoverableMode*) cat '"$fake"'/airdrop 2>/dev/null || exit 1 ;;
  *"Managed Preferences/com.apple.SoftwareUpdate"*) cat '"$fake"'/msu_"$3" 2>/dev/null || exit 1 ;;
  *com.apple.SoftwareUpdate*) cat '"$fake"'/su_"$3" 2>/dev/null || exit 1 ;;
  *) exit 1 ;;
esac'
mk nvram 'cat '"$fake"'/oclp 2>/dev/null || exit 1'
mk stat 'cat '"$fake"'/console 2>/dev/null || echo root'
mk dscl 'echo "NFSHomeDirectory: /Users/owner"'
PATH="$bin:$PATH"; export PATH

# The fake sshd: `-G` runs <body>.
sshd_says() { mkdir -p "$rfs/usr/sbin"; printf '#!/bin/sh\n[ "$1" = -G ] || exit 1\n%s\n' "$1" > "$rfs/usr/sbin/sshd"; chmod +x "$rfs/usr/sbin/sshd"; }
# sshd_set <PasswordAuthentication> <KbdInteractiveAuthentication> <PermitRootLogin>, with UsePAM yes
sshd_set() { sshd_says "printf 'usepam yes\nPasswordAuthentication $1\nkbdinteractiveauthentication $2\npermitrootlogin $3\n'"; }

reset() {
  rm -rf "${fake:?}"/* "$rfs"; mkdir -p "$rfs/usr/libexec/ApplicationFirewall" "$rfs/etc/ssh/sshd_config.d" "$rfs/etc/sudoers.d"
  fw=$rfs/usr/libexec/ApplicationFirewall/socketfilterfw
  printf '#!/bin/sh\necho "socketfilterfw $*" >> %s/calls.log\ncase "$1" in --getglobalstate) cat %s/fw 2>/dev/null ;; --getstealthmode) cat %s/stealth 2>/dev/null ;; esac\n' \
    "$fake" "$fake" "$fake" > "$fw"; chmod +x "$fw"
}
run() { BOLD_STATE=$tmp/state BOLD_TEST_ROOTFS=$rfs sh "$root/modules/security/verify.sh" --preset server 2>"$tmp/err"; }
# has <line> <text>: the line holds the text

# ---------------------------------------------------------------- emit: severity and why
o=$(sh -c '. "$1/modules/lib/common.sh"; emit m c 1 1 1 d' sh "$root")
[ "$o" = '{"module":"m","check":"c","want":"1","got":"1","ok":true,"detail":"d"}' ]; expect "emit: no severity, the line is as before" $?
o=$(sh -c '. "$1/modules/lib/common.sh"; emit m c 1 1 1 d info ""' sh "$root")
[ "$o" = '{"module":"m","check":"c","want":"1","got":"1","ok":true,"detail":"d"}' ]; expect "emit: info and no why print nothing more" $?
o=$(sh -c '. "$1/modules/lib/common.sh"; emit_fact m c off high "a \"why\"" d' sh "$root")
[ "$o" = '{"module":"m","check":"c","want":"info","got":"off","ok":true,"detail":"d","severity":"high","why":"a \"why\""}' ]; expect "emit_fact: severity and why go last, escaped ($o)" $?
sh -c '. "$1/modules/lib/common.sh"; emit m c 1 1 1 d critical' sh "$root" >/dev/null 2>&1; [ $? = 2 ]; expect "emit: an unknown severity is refused" $?

# ---------------------------------------------------------------- a Mac with everything as macOS ships it
reset
echo "assessments enabled" > "$fake/spctl"
echo "System Integrity Protection status: enabled." > "$fake/csrutil"
echo "Firewall is enabled. (State = 1)" > "$fake/fw"
echo "Firewall stealth mode is off" > "$fake/stealth"
printf '\tdisabled services = {\n\t\t"com.openssh.sshd" => disabled\n\t\t"com.apple.AEServer" => disabled\n\t}\n' > "$fake/disabled"
echo 1 > "$fake/ntp_auto"; echo 0 > "$fake"/uid
echo "server time.apple.com" > "$rfs/etc/ntp.conf"
printf 'Enrolled via DEP: No\nMDM enrollment: No\n' > "$fake/enrollment"
echo "There are no configuration profiles installed" > "$fake/plist"
echo 1 > "$fake/su_CriticalUpdateInstall"; echo 1 > "$fake/su_ConfigDataInstall"
date -u -v-2d '+%Y-%m-%d %H:%M:%S +0000' > "$fake/su_LastSuccessfulDate"; echo 0 > "$fake/su_LastRecommendedUpdatesAvailable"
echo owner > "$fake/console"
printf '#\n# comment NOPASSWD: ALL\nroot ALL = (ALL) ALL\n%%admin ALL = (ALL) ALL\n' > "$rfs/etc/sudoers"
o=$(run); rc=$?
[ "$rc" = 0 ]; expect "default Mac: verify exits 0" $?
n=$(printf '%s\n' "$o" | grep -c '"module":"security"'); [ "$n" = 16 ]; expect "default Mac: sixteen lines ($n)" $?
printf '%s\n' "$o" | grep -v '"want":"info"' | grep -q .; [ $? = 1 ]; expect "every line is want info" $?
printf '%s\n' "$o" | grep -q '"severity"'; [ $? = 1 ]; expect "default Mac: no line carries a severity above info" $?
[ "$(printf '%s\n' "$o" | grep -c '"why":"')" = 16 ]; expect "every line carries a why" $?
has "$(line "$o" gatekeeper)" '"got":"on"'; expect "gatekeeper on" $?
has "$(line "$o" sip)" '"got":"on"'; expect "sip on" $?
has "$(line "$o" firewall)" '"got":"on"'; expect "firewall on" $?
has "$(line "$o" network_time)" 'server time.apple.com'; expect "network time names the server" $?
has "$(line "$o" guest)" '"got":"off"'; expect "guest absent reads off" $?
has "$(line "$o" sharing)" '"got":"none"'; expect "no sharing service" $?
has "$(line "$o" remote_apple_events)" '"got":"off"'; expect "remote apple events off" $?
has "$(line "$o" managed_by_profile)" '"got":"none"'; expect "no MDM, no profile" $?
has "$(line "$o" security_updates)" '"got":"on"'; expect "security updates on (an absent key is on)" $?
has "$(line "$o" update_check)" '"got":"2 days ago"'; expect "update check 2 days ago" $?
has "$(line "$o" updates_pending)" '"got":"0"'; expect "no update pending" $?
has "$(line "$o" airdrop)" '"got":"contacts"'; expect "airdrop not set reads contacts (the default)" $?
has "$(line "$o" sudo_nopasswd)" '"got":"0 rules, 0 for all commands"'; expect "sudo: no rule without a password; a comment is not a rule" $?
has "$(line "$o" ssh_password_auth)" '"got":"n/a"'; expect "ssh: Remote Login off, skipped" $?
# Read-only: no call may change a setting.
grep -Eq ' (write|delete|--global-enable|--global-disable|--master-|--setglobalstate|--setstealthmode|load|unload|bootstrap|bootout|enable|disable|kickstart|install|remove) ' "$fake/calls.log"
[ $? = 1 ]; expect "no call changes a setting" $?
grep -q systemsetup "$fake/calls.log"; [ $? = 1 ]; expect "systemsetup is never called (it needs Full Disk Access)" $?

# ---------------------------------------------------------------- a Mac with many things turned off (the owner's choices)
reset
echo "assessments disabled" > "$fake/spctl"
echo "System Integrity Protection status: disabled." > "$fake/csrutil"
echo "Firewall is disabled. (State = 0)" > "$fake/fw"
echo "Firewall stealth mode is on" > "$fake/stealth"
printf '\t\t"com.apple.AEServer" => enabled\n\t\t"com.apple.smbd" => enabled\n\t\t"org.apache.httpd" => enabled\n' > "$fake/disabled"
echo system/com.apple.screensharing > "$fake/loaded"; printf '# x\n/Users -ro\n' > "$rfs/etc/exports"
printf 'ARDAgent\nmediasharingd\n' > "$fake/procs"
printf '{\n    NAT = {\n        Enabled = 1;\n    };\n}\n' > "$fake/nat"
echo 0 > "$fake/ntp_auto"; echo 1 > "$fake/guest"; echo 0 > "$fake/uid"
printf 'Enrolled via DEP: Yes\nMDM enrollment: Yes (User Approved)\n' > "$fake/enrollment"
printf '_computerlevel[1] attribute: profileIdentifier: x.one\n_computerlevel[2] attribute: profileIdentifier: x.two\n' > "$fake/plist"
echo 1 > "$fake/su_ConfigDataInstall"; echo 0 > "$fake/msu_ConfigDataInstall"; echo 0 > "$fake/su_CriticalUpdateInstall"
echo 1 > "$fake/su_AutomaticallyInstallMacOSUpdates"
date -u -v-40d '+%Y-%m-%d %H:%M:%S +0000' > "$fake/su_LastSuccessfulDate"; echo 3 > "$fake/su_LastRecommendedUpdatesAvailable"
echo owner > "$fake/console"; echo Everyone > "$fake/airdrop"
printf '%%admin ALL = (ALL) ALL\nagent ALL = (root) NOPASSWD: /usr/bin/true\n' > "$rfs/etc/sudoers"
printf 'agent ALL=(ALL) NOPASSWD:ALL\n' > "$rfs/etc/sudoers.d/agent"
printf 'agent ALL=(ALL) NOPASSWD: ALL\n' > "$rfs/etc/sudoers.d/skipped.bak"
printf '\t\t"com.openssh.sshd" => enabled\n' >> "$fake/disabled"
sshd_set yes yes yes
printf 'Include /etc/ssh/sshd_config.d/*\nPermitRootLogin no\n' > "$rfs/etc/ssh/sshd_config"
printf 'UsePAM yes\nPermitRootLogin yes\n' > "$rfs/etc/ssh/sshd_config.d/100-macos.conf"
o=$(run); rc=$?
[ "$rc" = 0 ]; expect "owner-choice Mac: verify still exits 0 (report only)" $?
# The calm rule (2026-12-17): an owner's choice is never an alarm. No line is medium or high, and no line uses alarm words.
printf '%s\n' "$o" | grep -Eq '"severity":"(medium|high)"'; [ $? = 1 ]; expect "owner-choice Mac: no line is medium or high" $?
printf '%s\n' "$o" | grep -Eiq 'danger|exposed|at risk|critical[^U]|warn|!'; [ $? = 1 ]; expect "owner-choice Mac: no alarm words" $?
has "$(line "$o" gatekeeper)" '"got":"off","ok":true'; expect "gatekeeper off is green" $?
has "$(line "$o" gatekeeper)" '"severity":"low"' && has "$(line "$o" gatekeeper)" 'off: apps from anywhere can open'; expect "gatekeeper off is low, in plain words" $?
l=$(line "$o" sip); has "$l" '"got":"off"' && ! has "$l" severity; expect "sip off is info" $?
l=$(line "$o" firewall); has "$l" '"got":"off"' && ! has "$l" severity; expect "firewall off is info" $?
l=$(line "$o" firewall_stealth); has "$l" '"got":"on"' && ! has "$l" severity; expect "stealth is info either way" $?
l=$(line "$o" remote_apple_events); has "$l" '"got":"on"' && ! has "$l" severity; expect "remote apple events on is info" $?
has "$(line "$o" network_time)" '"got":"off"' && has "$(line "$o" network_time)" '"severity":"low"'; expect "network time off is low" $?
has "$(line "$o" guest)" '"severity":"low"'; expect "guest on is low" $?
l=$(line "$o" sharing)
has "$l" '"got":"Screen Sharing, File Sharing, Remote Management, Internet Sharing, Media Sharing, Apache web server, NFS"'; expect "sharing names every service that is on ($l)" $?
! has "$l" severity; expect "sharing is info whatever is on" $?
l=$(line "$o" managed_by_profile)
has "$l" '"got":"mdm"' && has "$l" '2 configuration profiles' && ! has "$l" x.one; expect "MDM: managed, a count, no profile name ($l)" $?
l=$(line "$o" security_updates)
has "$l" '"got":"off"' && has "$l" 'CriticalUpdateInstall, ConfigDataInstall' && ! has "$l" severity; expect "security updates off is info; the profile's value wins ($l)" $?
has "$l" 'install by themselves: on'; expect "macOS auto-install is named as the owner's choice" $?
l=$(line "$o" update_check); has "$l" '"got":"40 days ago"' && has "$l" '"severity":"low"'; expect "no update check for 40 days is low" $?
l=$(line "$o" updates_pending); has "$l" '"got":"3"' && ! has "$l" severity; expect "pending updates are a fact, info" $?
l=$(line "$o" airdrop); has "$l" '"got":"everyone"' && ! has "$l" severity; expect "airdrop everyone is info" $?
l=$(line "$o" sudo_nopasswd)
has "$l" '"got":"2 rules, 1 for all commands"' && has "$l" '"severity":"low"' && ! has "$l" /usr/bin/true; expect "sudo: counts, a file with a dot is skipped, no rule text ($l)" $?
l=$(line "$o" ssh_password_auth); has "$l" '"got":"on"' && ! has "$l" severity; expect "ssh: the default password login is info ($l)" $?
l=$(line "$o" ssh_root_login); has "$l" '"got":"yes"' && has "$l" '"severity":"low"'; expect "ssh: root login on is low ($l)" $?

# Screen Sharing alone: info. A loaded nfsd job with no export is not NFS.
reset; printf 'system/com.apple.screensharing\nsystem/com.apple.nfsd\n' > "$fake/loaded"; echo '# none' > "$rfs/etc/exports"
l=$(line "$(run)" sharing); has "$l" '"got":"Screen Sharing"' && ! has "$l" severity; expect "Screen Sharing alone is info" $?

# ---------------------------------------------------------------- nothing readable: unknown, info, never red
reset
o=$(run); rc=$?
[ "$rc" = 0 ]; expect "nothing readable: verify exits 0" $?
for c in gatekeeper sip firewall firewall_stealth network_time managed_by_profile update_check updates_pending airdrop sudo_nopasswd; do
  l=$(line "$o" $c); has "$l" '"got":"unknown","ok":true' && ! has "$l" severity; expect "$c unreadable: unknown, info" $?
done
# Without root the profile list is not read, even when the fake would answer.
reset; printf 'MDM enrollment: No\n' > "$fake/enrollment"; echo "There are no configuration profiles installed" > "$fake/plist"
l=$(line "$(run)" managed_by_profile); has "$l" '"got":"unknown"' && ! grep -q 'profiles list' "$fake/calls.log"; expect "not root: profiles list is not run, the line is unknown" $?
# Network time on a fresh Mac: timed has no key. As root that is the macOS default, on; not as root it is unknown.
reset; echo 0 > "$fake/uid"
l=$(line "$(run)" network_time); has "$l" '"got":"on"' && has "$l" 'the macOS default (on)' && ! has "$l" severity
expect "network time: root, no timed key reads on, the macOS default ($l)" $?
reset
l=$(line "$(run)" network_time); has "$l" '"got":"unknown"' && has "$l" 'readable only by root'
expect "network time: not root, no answer stays unknown ($l)" $?
# SIP with some protections off.
reset; printf 'System Integrity Protection status: unknown (Custom Configuration).\n' > "$fake/csrutil"
has "$(line "$(run)" sip)" '"got":"partial"'; expect "sip custom configuration reads partial" $?
# SSH keys only, and a Match block that is not read.
reset; printf '\t\t"com.openssh.sshd" => enabled\n' > "$fake/disabled"
conf() { printf "$1" > "$rfs/etc/ssh/sshd_config"; }
got() { has "$(line "$o" "$1")" "\"got\":\"$2\""; }
sshd_set no no without-password; conf 'PasswordAuthentication no\nKbdInteractiveAuthentication no\n'
o=$(run); got ssh_password_auth off && has "$(line "$o" ssh_password_auth)" 'keys only' && got ssh_root_login prohibit-password; expect "ssh: no Match rule: keys only; the old name without-password reads prohibit-password" $?
# sshd -G applies no Match rule: the lines must not say "keys only" beside one.
conf 'PasswordAuthentication no\nMatch User x\n  X11Forwarding no\n'
o=$(run); l=$(line "$o" ssh_password_auth); got ssh_password_auth off && ! has "$l" 'keys only' && has "$l" 'does not judge'; expect "ssh: a Match rule that turns nothing on is named" $?
conf 'PasswordAuthentication no\nMatch User *\n  PasswordAuthentication yes\n  PermitRootLogin yes\n'
o=$(run); got ssh_password_auth some && got ssh_root_login some && has "$(line "$o" ssh_root_login)" '"severity":"low"'; expect "ssh: a Match rule that turns password or root login on is not off" $?
conf '  Include = "/etc/ssh/sshd_config.d/*"\nPasswordAuthentication no\n'
printf 'match=Address 0.0.0.0/0\n\tpasswordauthentication = "yes"\n' > "$rfs/etc/ssh/sshd_config.d/050-x.conf"
o=$(run); got ssh_password_auth some; expect "ssh: the same in a drop-in, with = and quotes" $?
printf 'Match User x\n  X11Forwarding no\n' > "$rfs/etc/ssh/sshd_config.d/050-x.conf"
sshd_set yes no no; conf 'Include /etc/ssh/sshd_config.d/*\nPasswordAuthentication yes\nPermitRootLogin yes\n'
o=$(run); got ssh_password_auth on && got ssh_root_login no; expect "ssh: a Match ends with its drop-in; sshd -G gives the rest" $?
# No answer is unknown, never a guess from the files.
sshd_says 'echo "lport not in connection test specification" >&2; exit 255'
o=$(run); got ssh_password_auth unknown && got ssh_root_login unknown && has "$(line "$o" ssh_password_auth)" 'sshd -G gave no answer'; expect "ssh: sshd -G fails: unknown" $?
# A sudoers file that is not readable (not root): unknown.
reset; printf 'x\n' > "$rfs/etc/sudoers"; chmod 000 "$rfs/etc/sudoers"
if [ "$(id -u)" != 0 ] && [ ! -r "$rfs/etc/sudoers" ]; then has "$(line "$(run)" sudo_nopasswd)" '"got":"unknown"'; expect "sudo: an unreadable sudoers file reads unknown" $?; fi
chmod 600 "$rfs/etc/sudoers"
# A Mac on OpenCore Legacy Patcher. The answer is nvram's own form: the name, a tab, the value. No line on any other Mac.
reset; o=$(run); ! has "$o" macos_patches && ! has "$o" patched_mac_updates; expect "no patcher: no line about patches" $?
printf '4D1FDA02-38C7-4A6A-9CC6-4BCCA8B30102:OCLP-Version\t2.4.1\n' > "$fake/oclp"; echo 1 > "$fake/su_AutomaticallyInstallMacOSUpdates"
o=$(run); l=$(line "$o" macos_patches); has "$l" '"got":"missing"' && has "$l" '"severity":"low"' && has "$l" 'a macOS update removed them'; expect "patches gone after a macOS update: said in plain words" $?
l=$(line "$o" patched_mac_updates); has "$l" '"got":"on"' && has "$l" '"severity":"low"' && has "$l" 'can then stop starting'; expect "patched Mac: macOS's own automatic updates are named" $?
rm "$fake/su_AutomaticallyInstallMacOSUpdates"; has "$(line "$(run)" patched_mac_updates)" '"got":"on"'; expect "patched Mac: a switch nobody set is named too" $?
mkdir -p "$rfs/System/Library/CoreServices"; : > "$rfs/System/Library/CoreServices/OpenCore-Legacy-Patcher.plist"; echo 0 > "$fake/su_AutomaticallyInstallMacOSUpdates"
o=$(run); l=$(line "$o" macos_patches); has "$l" '"got":"in place"' && has "$l" '2.4.1' && ! has "$l" severity && has "$(line "$o" patched_mac_updates)" '"got":"off"'; expect "patched Mac, patches in place, updates off: info" $?
rm -rf "$rfs/System" "$fake/oclp"
# Firewall block-all: info, and the detail says what it also refuses (a plain fact, no "warn:").
reset; echo "Firewall is blocking all non-essential incoming connections. (State = 2)" > "$fake/fw"
l=$(line "$(run)" firewall); has "$l" '"got":"block-all"' && ! has "$l" 'warn:' && ! has "$l" severity && has "$l" 'also refuses Remote Login'; expect "firewall block-all is info, in plain words" $?

summary
