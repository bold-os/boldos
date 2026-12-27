#!/bin/sh
# filevault: verify. The FileVault state against the person's choice (on, off, keep), and the remote-unlock
# prerequisites as facts. Reads only; never changes FileVault. No root needed.
# The choice is <state>/modules/filevault/choice (written by apply), else the `filevault` of decisions.json.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
parse_args "$@"
state=$(mod_state filevault)

raw=$(fdesetup status 2>&1 | head -1)
case "$raw" in
  *"is On"*) st=on ;;
  *"is Off"*) st=off ;;
  *"Encryption in progress"*) st=encrypting ;;
  *"Decryption in progress"*) st=decrypting ;;
  *) st=unknown ;;
esac
choice=$(cat "$state/choice" 2>/dev/null || true)
[ -n "$choice" ] || choice=$(decision_get filevault)

# A conversion under way is not a contradiction of the direction it goes. It is not settled either: the detail says so.
case "$choice" in
  on)
    case "$st" in
      on) emit filevault state on on 1 "$raw" ;;
      encrypting) emit filevault state on encrypting 1 "in progress, not finished: $raw" ;;
      *) emit filevault state on "$st" 0 "$raw. Turn it on in System Settings > Privacy & Security > FileVault. BoldOS does not." ;;
    esac ;;
  off)
    case "$st" in
      off) emit filevault state off off 1 "off (your choice). $raw" ;;
      decrypting) emit filevault state off decrypting 1 "in progress, not finished: $raw" ;;
      *) emit filevault state off "$st" 0 "$raw. Turn it off in System Settings > Privacy & Security > FileVault. BoldOS does not." ;;
    esac ;;
  keep) emit filevault state keep "$st" 1 "left as it is; BoldOS never changes it. $raw" ;;
  *) emit_info filevault state "$st" "no choice recorded yet. $raw" ;;
esac

# Remote unlock: only the FileVault-on case needs it. Each line is a fact the person can act on.
case "$st" in
  on|encrypting)
    emit_info filevault remote_login "$(sshd_enabled_state)" "Remote Login must be on before the restart for an SSH unlock"
    iface=$(route -n get default 2>/dev/null | awk '/interface:/ {print $2; exit}')
    port=$(networksetup -listallhardwareports 2>/dev/null | awk -v d="$iface" '/^Hardware Port:/ {p=substr($0, 16)} /^Device:/ && $2 == d {print p; exit}')
    case "$port" in
      '') link=unknown ;;
      Wi-Fi|AirPort) link=wifi ;;
      *) link=wired ;;
    esac
    emit_info filevault network_link "$link" "pre-boot SSH: Ethernet is safest; WPA2-PSK or open Wi-Fi this Mac has joined may work (macOS 26.5 or later, one report, not verified by BoldOS); 802.1X Wi-Fi does not"
    emit_info filevault unlock_reach "same local network" "pre-boot SSH needs a device on the same local network: the tailnet starts only after the unlock"
    emit_info filevault unlock_auth "password" "pre-boot SSH accepts a password login only: key-only SSH settings do not apply before the unlock"
    name=$(scutil --get LocalHostName 2>/dev/null || true)
    emit_info filevault stable_name "${name:+$name.local}" "use a name, not an address: the address can change at boot"
    if [ "$(uname -m)" = x86_64 ]; then
      emit_info filevault unlock_hardware "not on this Mac" "SSH at the pre-boot unlock needs Apple silicon. After a restart somebody must type the password at this Mac"
    else
      emit_info filevault unlock_hardware "$(uname -m) macOS $(sw_vers -productVersion 2>/dev/null)" "SSH at the pre-boot unlock works on Apple silicon with macOS 26 or later (not verified by BoldOS)"
    fi
    emit_info filevault unlock_tested "ask" "test one SSH unlock from a device on the same local network before you rely on it"
    ;;
  *) emit_info filevault remote_unlock "not needed" "FileVault is not on, so a reboot needs no unlock" ;;
esac
finish
