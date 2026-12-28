# The facts of one Mac (or Linux box), as `key=value` lines. `boldos compute` runs it here, or gives it to `sh -s` over ssh.
# It only reads. It prints no user name, host name, address or path outside a volume's mount point.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
LC_ALL=C; export LC_ALL
# rustc can be rustup's: from / no project file picks its version, and it must not download one.
cd / || exit 1
RUSTUP_AUTO_INSTALL=0; export RUSTUP_AUTO_INSTALL
f() { [ -z "$2" ] || printf '%s=%s\n' "$1" "$2"; }
# tool <key> <name>: the version, from the places a login shell would have it
tool() {
  for d in "$HOME/.cargo/bin" /opt/homebrew/bin /usr/local/bin /usr/bin "$HOME/.local/bin"; do
    [ -x "$d/$2" ] || continue
    f "$1" "$("$d/$2" --version 2>/dev/null </dev/null | sed -n '1s/^[^0-9]*\([0-9][0-9.]*\).*/\1/p')"; return
  done
}
f time "$(date +%H:%M)"
# Under Rosetta uname says x86_64 on Apple silicon.
a=$(uname -m); [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" != 1 ] || a=arm64
f arch "$a"
tool rust rustc
tool node node
if [ "$(uname -s)" != Darwin ]; then
  f os linux
  f chip "$(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1)"
  f cores "$(getconf _NPROCESSORS_ONLN)"
  f ram_bytes "$(awk '/^MemTotal/ {printf "%.0f", $2*1024}' /proc/meminfo)"
  f load1 "$(cut -d' ' -f1 /proc/loadavg)"
  df -Pk / | awk 'NR==2 {printf "volume=%.0f|?|?|?|/\n", $4*1024}'
  echo end=1
  exit 0
fi
f os macos
f macos "$(sw_vers -productVersion)"
f build "$(sw_vers -buildVersion)"
f chip "$(sysctl -n machdep.cpu.brand_string)"
f cores "$(sysctl -n hw.logicalcpu)"
f ram_bytes "$(sysctl -n hw.memsize)"
f load1 "$(sysctl -n vm.loadavg | awk '{print $2}')"
case "$(csrutil status 2>/dev/null)" in *'status: enabled.'*) f sip on ;; *'status: disabled.'*) f sip off ;; *) f sip unknown ;; esac
[ ! -d /Applications/Xcode.app ] || f xcode "$(defaults read /Applications/Xcode.app/Contents/version CFBundleShortVersionString 2>/dev/null)"
b=$(pmset -g batt 2>/dev/null)
case "$b" in *"'AC Power'"*) f power ac ;; *"'Battery Power'"*) f power battery ;; esac
f battery "$(printf '%s\n' "$b" | sed -n 's/.*InternalBattery.*[^0-9]\([0-9]*\)%.*/\1/p')"
f low_power "$(pmset -g 2>/dev/null | awk '$1=="lowpowermode" || $1=="powermode" {print $2; exit}')"
# No list is not "none": a sandbox can refuse ps.
p=$(ps -axo comm= 2>/dev/null) && f macos_vms "$(printf '%s\n' "$p" | grep -c '/com.apple.Virtualization.VirtualMachine$')"
# Every local volume a job could use: the data volume, and what is mounted in /Volumes. The list comes from the mount table:
# one look at a network folder whose server is gone can hang, and then every fact would be lost.
{ echo /System/Volumes/Data; mount | sed -n 's/^[^ ]* on \(\/Volumes\/.*\) ([^()]*, local[,)].*$/\1/p'; } | while IFS= read -r v; do
  i=$(diskutil info "$v" 2>/dev/null) || continue
  g() { printf '%s\n' "$i" | sed -n "s/^ *$1: *//p" | head -1; }
  [ "$(g 'Mount Point')" = "$v" ] && [ "$(g 'Volume Read-Only')" = No ] || continue
  free=$(df -Pk "$v" | awk 'NR==2 {printf "%.0f", $4*1024}')
  case "$(g FileVault)" in Yes*) e=yes ;; No*) e=no ;; *) e='?' ;; esac
  case "$(g Owners)" in Enabled*) o=on ;; Disabled*) o=off ;; *) o='?' ;; esac
  case "$(g 'Solid State')" in Yes*) s=ssd ;; No*) s=disk ;; *) s='?' ;; esac
  printf 'volume=%s|%s|%s|%s|%s\n' "$free" "$e" "$o" "$s" "$v"
done
echo end=1
