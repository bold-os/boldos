#!/bin/sh
# tests/no-macos-update.sh: BoldOS never downloads or installs macOS. A Mac kept alive by OpenCore Legacy Patcher can stop
# starting after a macOS update, so no shipped code may call the tools that do it, or turn macOS's own switch on.
set -u
cd "$(dirname "$0")/.." || exit 1
BAN='softwareupdate["'"'"' ]+(-[a-z]*[diaR]|--(download|install|all|fetch|restart|schedule))|startosinstall|InstallAssistant|install macos.*\.app|defaults write.*com\.apple\.SoftwareUpdate|/usr/sbin/softwareupdate'
look() { grep -rnEi "$BAN" "$@"; }
T=$(mktemp -d) || exit 1; trap 'rm -rf "$T"' EXIT
# The rule must see each way, or its silence says nothing.
n=0
for l in 'softwareupdate -i -a' 'softwareupdate --fetch-full-installer' 'Command::new("/usr/sbin/softwareupdate")' \
  'x/startosinstall --agreetolicense' 'defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticallyInstallMacOSUpdates 1'; do
  n=$((n + 1)); printf '%s\n' "$l" > "$T/$n"
  look "$T/$n" > /dev/null || { echo "FAIL the rule does not see: $l"; exit 1; }
done
if look modules crates/*/src boldos/src tools/*/Sources vendor/mdexclude/Sources scripts/release/pkg catalog share; then
  echo "FAIL shipped code touches macOS updates (above)"; exit 1
fi
echo "no-macos-update: $n ways are seen, none is in the shipped code"
