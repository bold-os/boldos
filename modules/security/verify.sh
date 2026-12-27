#!/bin/sh
# security: verify. Report-only lines on the Mac's own protections: Gatekeeper, SIP, the application firewall,
# Remote Apple Events, network time, the Guest account, the sharing services that are on, an MDM enrollment or
# configuration profile, automatic security updates, AirDrop, sudo rules with no password and the SSH server's login
# settings. Every line has `want` info: it is never red. On an agent Mac the owner turns many of these off on purpose,
# so each line states the fact and its effect in plain words, never an alarm. A normal agent-Mac choice is `info`; a
# state that is rarely a choice is `low`; nothing is `medium` or `high` (docs/parts/modules.md, "security"). A state
# this script cannot read is `unknown`, severity info.
# Read-only and fast: no systemsetup (it needs Full Disk Access), no database, no log, no network. Root reads more
# facts (the network-time switch, the configuration profiles, the sudoers files); without root they read `unknown`.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"; . "$here/../lib/sshd.sh"
parse_args "$@"
M=security

# launchd_override <label>: enabled | disabled | none, from the system domain's override list.
disabled_list=$(launchctl print-disabled system 2>/dev/null || true)
launchd_override() {
  _l=$(printf '%s\n' "$disabled_list" | grep "\"$1\"" | head -1)
  case "$_l" in
    *'=> disabled'*|*'=> true'*) printf disabled ;;
    *'=> enabled'*|*'=> false'*) printf enabled ;;
    *) printf none ;;
  esac
}
# launchd_on <label>: on | off. An override wins; with none, a loaded job is on.
launchd_on() {
  case "$(launchd_override "$1")" in
    enabled) printf on ;;
    disabled) printf off ;;
    *) if launchctl print "system/$1" >/dev/null 2>&1; then printf on; else printf off; fi ;;
  esac
}

# --- Gatekeeper -------------------------------------------------------------------------------------------------
gk_why="Gatekeeper opens only apps that are signed and notarized. off: apps from anywhere can open."
case "$(spctl --status 2>/dev/null)" in
  *disabled*) emit_fact $M gatekeeper off low "$gk_why" "spctl --status: assessments disabled. To change: sudo spctl --global-enable" ;;
  *enabled*) emit_fact $M gatekeeper on info "$gk_why" "spctl --status" ;;
  *) emit_fact $M gatekeeper unknown info "$gk_why" "spctl --status gave no answer" ;;
esac

# --- System Integrity Protection --------------------------------------------------------------------------------
sip_why="SIP keeps system files and processes closed to root. off: root can change them."
s=$(csrutil status 2>/dev/null)
case "$s" in
  *"Custom Configuration"*) emit_fact $M sip partial info "$sip_why" "csrutil status: a custom configuration (some protections off)" ;;
  *"status: disabled"*) emit_fact $M sip off info "$sip_why" "csrutil status. It changes only from Recovery" ;;
  *"status: enabled"*) emit_fact $M sip on info "$sip_why" "csrutil status" ;;
  *) emit_fact $M sip unknown info "$sip_why" "csrutil status gave no answer" ;;
esac

# --- the application firewall -----------------------------------------------------------------------------------
fw=$(rootfs)/usr/libexec/ApplicationFirewall/socketfilterfw
fw_why="The application firewall decides which apps take incoming connections. off: any app that listens can be reached."
g=$("$fw" --getglobalstate 2>/dev/null || true)
case "$g" in
  *"State = 0"*|*"is disabled"*) emit_fact $M firewall off info "$fw_why" "socketfilterfw --getglobalstate" ;;
  *"State = 2"*|*"block all"*) emit_fact $M firewall block-all info "$fw_why" "socketfilterfw --getglobalstate: block-all also refuses Remote Login and the supervised services" ;;
  *"State = 1"*|*"is enabled"*) emit_fact $M firewall on info "$fw_why" "socketfilterfw --getglobalstate" ;;
  *) emit_fact $M firewall unknown info "$fw_why" "socketfilterfw gave no answer" ;;
esac
st=$("$fw" --getstealthmode 2>/dev/null || true)
st_why="Stealth mode hides the Mac from ping and closed-port probes."
case "$st" in
  *" off"*|*disabled*) emit_fact $M firewall_stealth off info "$st_why" "socketfilterfw --getstealthmode" ;;
  *" on"*|*enabled*) emit_fact $M firewall_stealth on info "$st_why" "socketfilterfw --getstealthmode" ;;
  *) emit_fact $M firewall_stealth unknown info "$st_why" "socketfilterfw gave no answer" ;;
esac

# --- Remote Apple Events ----------------------------------------------------------------------------------------
ae_why="Remote Apple Events lets another Mac send AppleScript to this one."
if [ "$(launchd_on com.apple.AEServer)" = on ]; then
  emit_fact $M remote_apple_events on info "$ae_why" "launchd com.apple.AEServer. To change: System Settings > General > Sharing"
else
  emit_fact $M remote_apple_events off info "$ae_why" "launchd com.apple.AEServer"
fi

# --- network time -----------------------------------------------------------------------------------------------
nt_why="Network time keeps the clock right. off: the clock can drift, and TLS, sign-in tokens and log times use it."
server=$(sed -n 's/^server[[:space:]]\{1,\}\([^[:space:]]*\).*/\1/p' "$(rootfs)/etc/ntp.conf" 2>/dev/null | head -1)
[ -n "$server" ] || server=unknown
# The switch lives in timed's own preferences, readable only by root. macOS writes the key only after the owner
# changes the switch: a fresh Mac (macOS 27.2.1, seen 2026-12-17) has no key, and `systemsetup
# -getusingnetworktime` says On there. So, read as root, a missing key is the macOS default: on.
auto=$(defaults read "$(rootfs)/private/var/db/timed/Library/Preferences/com.apple.timed" TMAutomaticTimeOnlyEnabled 2>/dev/null || echo absent)
[ "$auto" = absent ] && [ "$(id -u)" != 0 ] && auto=unreadable
case "$auto" in
  1) emit_fact $M network_time on info "$nt_why" "server $server" ;;
  0) emit_fact $M network_time off low "$nt_why" "server $server. To change: Set time and date automatically, in System Settings > General > Date & Time" ;;
  absent) emit_fact $M network_time on info "$nt_why" "server $server; timed has no TMAutomaticTimeOnlyEnabled key, which is the macOS default (on)" ;;
  unreadable) emit_fact $M network_time unknown info "$nt_why" "server $server; the switch is readable only by root" ;;
  *) emit_fact $M network_time unknown info "$nt_why" "server $server; timed's TMAutomaticTimeOnlyEnabled gave no clear answer" ;;
esac

# --- the Guest account ------------------------------------------------------------------------------------------
gu_why="The Guest account logs in at the login window with no password."
case "$(defaults read "$(rootfs)/Library/Preferences/com.apple.loginwindow" GuestEnabled 2>/dev/null || echo absent)" in
  1) emit_fact $M guest on low "$gu_why" "loginwindow GuestEnabled. To change: System Settings > Users & Groups" ;;
  0|absent) emit_fact $M guest off info "$gu_why" "loginwindow GuestEnabled (absent means off)" ;;
  *) emit_fact $M guest unknown info "$gu_why" "loginwindow GuestEnabled gave no answer" ;;
esac

# --- sharing services that are on (names only) ------------------------------------------------------------------
# A sharing service is the owner's choice, so the line is info whatever is on.
on=""
add() { if [ -z "$on" ]; then on=$1; else on="$on, $1"; fi; }
[ "$(launchd_on com.apple.screensharing)" = on ] && add "Screen Sharing"
[ "$(launchd_on com.apple.smbd)" = on ] && add "File Sharing"
rm_file="$(rootfs)/Library/Application Support/Apple/Remote Desktop/RemoteManagement.launchd"
if grep -q enabled "$rm_file" 2>/dev/null || pgrep -x ARDAgent >/dev/null 2>&1; then add "Remote Management"; fi
case "$(defaults read "$(rootfs)/Library/Preferences/SystemConfiguration/com.apple.nat" NAT 2>/dev/null)" in
  *"Enabled = 1"*) add "Internet Sharing" ;;
esac
pgrep -x mediasharingd >/dev/null 2>&1 && add "Media Sharing"
# Two servers with no switch in System Settings: someone turned them on from the shell. The nfsd job is loaded on
# every Mac and serves only what /etc/exports lists, so NFS is on when that file has an export.
[ "$(launchd_on org.apache.httpd)" = on ] && add "Apache web server"
grep -q '^[[:space:]]*/' "$(rootfs)/etc/exports" 2>/dev/null && add "NFS"
emit_fact $M sharing "${on:-none}" info \
  "Each sharing service that is on takes connections from the network." \
  "launchd jobs, the Remote Management and Internet Sharing settings, running sharing daemons. To change: System Settings > General > Sharing"

# --- MDM enrollment and configuration profiles ------------------------------------------------------------------
md_why="BoldOS does not change a setting that a profile manages. The owner of the profile decides it."
enr=$(profiles status -type enrollment 2>/dev/null || true)
case "$enr" in
  *"MDM enrollment: Yes"*) mdm=enrolled ;;
  *"MDM enrollment: No"*) mdm=no ;;
  *) mdm=unknown ;;
esac
# Only the count is kept: a profile's name can name an organisation.
np=unknown
if [ "$(id -u)" = 0 ] && pl=$(profiles list 2>/dev/null); then
  case "$pl" in
    *"no configuration profiles"*) np=0 ;;
    *profileIdentifier*) np=$(printf '%s\n' "$pl" | grep -c 'profileIdentifier') ;;
  esac
fi
if [ "$mdm" = enrolled ]; then
  emit_fact $M managed_by_profile mdm info "$md_why" "managed by MDM, not changed by BoldOS ($np configuration profiles)"
elif [ "$np" != unknown ] && [ "$np" -gt 0 ]; then
  emit_fact $M managed_by_profile profile info "$md_why" "managed by $np configuration profile(s), not changed by BoldOS"
elif [ "$mdm" = no ] && [ "$np" = 0 ]; then
  emit_fact $M managed_by_profile none info "$md_why" "profiles status and profiles list"
else
  emit_fact $M managed_by_profile unknown info "$md_why" "MDM: $mdm; configuration profiles: $np (profiles list needs root)"
fi

# --- a Mac kept on a newer macOS by OpenCore Legacy Patcher -----------------------------------------------------
# OCLP names its version in NVRAM (OCLP-Version), and leaves a file on the system volume when it has put its root patches
# there (graphics, Wi-Fi). A macOS update writes a new system volume, so the file and the patches are gone then. No line on
# any other Mac. BoldOS never downloads or installs macOS, on any Mac (tests/no-macos-update.sh).
oclp=$(nvram 4D1FDA02-38C7-4A6A-9CC6-4BCCA8B30102:OCLP-Version 2>/dev/null | cut -f2 | tr -cd '0-9A-Za-z.-' | cut -c1-20)
if [ -n "$oclp" ]; then
  oc_why="This Mac runs a newer macOS than Apple allows on it, with OpenCore Legacy Patcher. Each macOS update removes the patches."
  if [ -f "$(rootfs)/System/Library/CoreServices/OpenCore-Legacy-Patcher.plist" ]; then
    emit_fact $M macos_patches "in place" info "$oc_why" "OpenCore Legacy Patcher $oclp"
  else
    emit_fact $M macos_patches missing low "$oc_why" "The patches for graphics and Wi-Fi are not in this macOS: a macOS update removed them, or they were never installed. Open OpenCore Legacy Patcher, choose Post-Install Root Patch, then restart. BoldOS itself runs without them"
  fi
fi

# --- automatic security data and responses ----------------------------------------------------------------------
# A configuration profile's value wins over the local one, so the managed file is read first. An absent key is
# Apple's default, which is on.
su_get() {
  _v=$(defaults read "$(rootfs)/Library/Managed Preferences/com.apple.SoftwareUpdate" "$1" 2>/dev/null) ||
    _v=$(defaults read "$(rootfs)/Library/Preferences/com.apple.SoftwareUpdate" "$1" 2>/dev/null) || _v=absent
  printf '%s' "$_v"
}
su_why="With these on, XProtect data and security responses install by themselves."
off_keys=""
for k in AutomaticCheckEnabled CriticalUpdateInstall ConfigDataInstall; do
  [ "$(su_get $k)" = 0 ] && off_keys="${off_keys:+$off_keys, }$k"
done
os_auto=$(su_get AutomaticallyInstallMacOSUpdates)
case "$os_auto" in 1) os_auto=on ;; 0) os_auto=off ;; *) os_auto="not set" ;; esac
os_note="macOS updates install by themselves: $os_auto (your choice; an install restarts the Mac)"
if [ -n "$off_keys" ]; then
  emit_fact $M security_updates off info "$su_why" "off in com.apple.SoftwareUpdate: $off_keys. To change: Install Security Responses and system files, in System Settings > General > Software Update > Automatic Updates. $os_note"
else
  emit_fact $M security_updates on info "$su_why" "com.apple.SoftwareUpdate (absent keys mean on). $os_note"
fi

if [ -n "$oclp" ]; then
  # An absent key: macOS decides, so it is said too. BoldOS does not turn the switch itself.
  if [ "$os_auto" = off ]; then
    emit_fact $M patched_mac_updates off info "$oc_why" "macOS does not install its updates by itself"
  else
    emit_fact $M patched_mac_updates on low "$oc_why" "macOS may install an update by itself, and this Mac can then stop starting. Turn off Install macOS updates, in System Settings > General > Software Update > Automatic Updates"
  fi
fi

# The last successful check for updates, from the cached date (offline, no network call).
uc_why="A Mac gets new security data when it checks for updates."
last=$(su_get LastSuccessfulDate)
last_s=""
case "$last" in
  [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]*) last_s=$(date -j -u -f '%Y-%m-%d %H:%M:%S' "$(printf '%s' "$last" | cut -c1-19)" +%s 2>/dev/null || true) ;;
esac
if [ -n "$last_s" ]; then
  days=$(( ($(date -u +%s) - last_s) / 86400 ))
  [ "$days" -ge 0 ] || days=0
  if [ "$days" -gt 30 ]; then sev=low; else sev=info; fi
  emit_fact $M update_check "$days days ago" "$sev" "$uc_why" "LastSuccessfulDate in com.apple.SoftwareUpdate"
else
  emit_fact $M update_check unknown info "$uc_why" "no cached LastSuccessfulDate"
fi
# The count is cached by the last check. It is a fact, not a fault: the list can hold betas and app updates.
pend=$(su_get LastRecommendedUpdatesAvailable)
case "$pend" in
  ''|*[!0-9]*) emit_fact $M updates_pending unknown info "Updates that wait are not installed." "no cached count" ;;
  *) emit_fact $M updates_pending "$pend" info "Updates that wait are not installed." "LastRecommendedUpdatesAvailable, cached by the last check. Install from System Settings > General > Software Update" ;;
esac

# --- AirDrop, in the console user's own preferences -------------------------------------------------------------
ad_why="AirDrop set to Everyone takes file offers from any device close by."
cu=$(stat -f %Su /dev/console 2>/dev/null || true)
case "$cu" in
  ''|root|loginwindow|_*) emit_fact $M airdrop unknown info "$ad_why" "no user is logged in at the console" ;;
  *)
    home=$(dscl . -read "/Users/$cu" NFSHomeDirectory 2>/dev/null | sed -n 's/^NFSHomeDirectory: //p' | head -1)
    mode=absent
    [ -n "$home" ] && mode=$(defaults read "$(rootfs)$home/Library/Preferences/com.apple.sharingd" DiscoverableMode 2>/dev/null || echo absent)
    case "$mode" in
      Everyone*) emit_fact $M airdrop everyone info "$ad_why" "sharingd DiscoverableMode. To change: AirDrop in Control Center" ;;
      "Contacts Only") emit_fact $M airdrop contacts info "$ad_why" "sharingd DiscoverableMode" ;;
      Off) emit_fact $M airdrop off info "$ad_why" "sharingd DiscoverableMode" ;;
      absent) emit_fact $M airdrop contacts info "$ad_why" "sharingd DiscoverableMode is not set (the default is Contacts Only)" ;;
      *) emit_fact $M airdrop unknown info "$ad_why" "sharingd DiscoverableMode gave an unknown value" ;;
    esac ;;
esac

# --- sudo rules that skip the password (counts only, never a rule's text) ---------------------------------------
# sudo reads /etc/sudoers and the files in /etc/sudoers.d whose names have no '.' and do not end in '~'.
# The files are readable only by root; without root the line is unknown. A continued line ('\') is not joined.
sd_why="A sudo rule with no password lets that user's programs act as root with no prompt."
sd_files=""
sd_unread=0
for f in "$(rootfs)/etc/sudoers" "$(rootfs)"/etc/sudoers.d/*; do
  [ -f "$f" ] || continue
  case "$(basename "$f")" in *.*|*'~') continue ;; esac
  if [ -r "$f" ]; then sd_files="$sd_files
$f"; else sd_unread=1; fi
done
if [ "$sd_unread" = 1 ] || [ -z "$sd_files" ]; then
  emit_fact $M sudo_nopasswd unknown info "$sd_why" "the sudoers files are readable only by root"
else
  rules=$(printf '%s\n' "$sd_files" | while IFS= read -r f; do [ -n "$f" ] && cat "$f"; done |
    grep -v '^[[:space:]]*[#@]' | grep -Ei 'NOPASSWD:|!authenticate' || true)
  n=0; n_all=0
  if [ -n "$rules" ]; then
    n=$(printf '%s\n' "$rules" | grep -c .)
    n_all=$(printf '%s\n' "$rules" | grep -Eic 'NOPASSWD:[[:space:]]*ALL[[:space:]]*$|^[[:space:]]*Defaults[[:space:]]+!authenticate' || true)
  fi
  # A rule for all commands is often the owner's choice on an agent Mac, and BoldOS cannot tell who made it: low.
  if [ "$n_all" -gt 0 ]; then sev=low; else sev=info; fi
  emit_fact $M sudo_nopasswd "$n rules, $n_all for all commands" "$sev" "$sd_why" \
    "/etc/sudoers and /etc/sudoers.d: counts only. A rule can also name the commands it allows"
fi

# --- the SSH server's login settings, when Remote Login is on ---------------------------------------------------
# modules/lib/sshd.sh reads them. `sshd -G` applies no Match rule except `Match all`, so the files are read only to find those.
ssh_why_pw="With password login on, SSH takes a password as well as a key."
ssh_why_root="With root login on, SSH can log in as root, not only as the owner."
if [ "$(launchd_on com.openssh.sshd)" = on ]; then
  read_sshd
  pw=$(sshd_get passwordauthentication); kbd=$(sshd_get kbdinteractiveauthentication); pam=$(sshd_get usepam)
  root_l=$(sshd_get permitrootlogin)
  [ "$root_l" != without-password ] || root_l=prohibit-password  # the old name of the same setting
  rules=$(sshd_match_rules)
  note=
  case "$rules" in *" rule "*) note=". Match rules change settings for some logins; BoldOS does not judge them" ;; esac
  pw_some=0
  case "$rules" in *" pw "*) pw_some=1 ;; *" kbd "*) [ "$pam" != yes ] || pw_some=1 ;; esac
  if [ -z "$pw" ] || [ -z "$kbd" ] || [ -z "$pam" ]; then
    emit_fact $M ssh_password_auth unknown info "$ssh_why_pw" "sshd -G gave no answer"
  elif [ "$pw" = yes ] || { [ "$kbd" = yes ] && [ "$pam" = yes ]; }; then
    emit_fact $M ssh_password_auth on info "$ssh_why_pw" "sshd -G: PasswordAuthentication $pw, KbdInteractiveAuthentication $kbd, UsePAM $pam. To change: boldos prefs set module.ssh-keys on, then boldos module repair ssh-keys$note"
  elif [ "$pw_some" = 1 ]; then
    emit_fact $M ssh_password_auth some info "$ssh_why_pw" "sshd -G: off, but a Match rule in sshd_config turns it on for some logins"
  elif [ -n "$note" ]; then
    emit_fact $M ssh_password_auth off info "$ssh_why_pw" "sshd -G: off for logins that no Match rule changes$note"
  else
    emit_fact $M ssh_password_auth off info "$ssh_why_pw" "sshd -G: keys only"
  fi
  case "$root_l" in
    '') emit_fact $M ssh_root_login unknown info "$ssh_why_root" "sshd -G gave no answer" ;;
    yes) emit_fact $M ssh_root_login yes low "$ssh_why_root" "sshd -G: PermitRootLogin yes (macOS keeps root without a password unless someone set one)$note" ;;
    *) case "$rules" in
         *" root "*) emit_fact $M ssh_root_login some low "$ssh_why_root" "sshd -G: PermitRootLogin $root_l, but a Match rule in sshd_config sets yes for some logins" ;;
         *) emit_fact $M ssh_root_login "$root_l" info "$ssh_why_root" "sshd -G: PermitRootLogin$note" ;;
       esac ;;
  esac
else
  emit_fact $M ssh_password_auth n/a info "$ssh_why_pw" "skipped: Remote Login is off"
  emit_fact $M ssh_root_login n/a info "$ssh_why_root" "skipped: Remote Login is off"
fi

# Not reported: whether this macOS still gets security updates. Apple publishes no end date, so it cannot be read
# offline (docs/parts/modules.md, "Limits"). update_check above shows whether updates still arrive.
finish
