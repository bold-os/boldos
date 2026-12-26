#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the v0.1 modules name, filevault, autologin and tailnet. Every command the scripts call is a fake on
# PATH (scutil, fdesetup, defaults, stat, nc, id, launchctl, route, networksetup, sw_vers) and every path is
# under a temp directory: no real module runs against this Mac and nothing needs root.
# Run: sh tests/modules-v010.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

fake=$tmp/fake; bin=$tmp/bin; mkdir -p "$fake" "$bin"
mk id    'echo 0'
mk launchctl 'exit 1'
mk sw_vers 'echo 26.0'
mk route 'printf "   interface: %s\n" "$(cat '"$fake"'/iface 2>/dev/null || echo en0)"'
mk networksetup 'cat '"$fake"'/ports 2>/dev/null'
mk scutil 'f='"$fake"'/scutil_$2
case "$1" in
  --get) [ -s "$f" ] || exit 1; cat "$f" ;;
  --set) echo "scutil $*" >> '"$fake"'/scutil.log; [ -e '"$fake"'/scutil.noop ] || printf "%s" "$3" > "$f" ;;
esac'
mk fdesetup 'echo "fdesetup $*" >> '"$fake"'/fdesetup.log; cat '"$fake"'/fdesetup.out'
mk defaults 'case "$*" in
  *autoLoginUser*) cat '"$fake"'/autologin 2>/dev/null || exit 1 ;;
  *CFBundleIdentifier*) cat '"$fake"'/bundle 2>/dev/null || exit 1 ;;
esac'
mk stat 'cat '"$fake"'/console'
mk nc 'echo "nc $*" >> '"$fake"'/nc.log; for a; do [ ! -f '"$fake"'/nc.$a ] || { cat '"$fake"'/nc.$a; exit; }; done; cat '"$fake"'/nc.out'
PATH="$bin:$PATH"; export PATH

# run <module> <command> [args...]: the module script with an empty state dir under $tmp/state
state=$tmp/state
run() { m=$1; c=$2; shift 2; BOLD_STATE=$state BOLD_TEST_ROOTFS=${ROOTFS:-} sh "$root/modules/$m/$c.sh" "$@" 2>"$tmp/err"; }
# line <output> <check>: the verify line of one check
is_ok()  { case "$1" in *'"ok":true'*) return 0 ;; *) return 1 ;; esac; }
reset() { rm -rf "$state" "$fake"/scutil_* "$fake"/scutil.* "$fake"/*.log; mkdir -p "$state"; }

# ---------------------------------------------------------------- decisions.json readers (modules/lib/common.sh)
# The shape helperd writes: top-level answers, then the owner's prefs and their times (golden transcript).
reset
printf '{"v":1,"at":"t","preset":"server","filevault":"keep","name":null,"txn":"x","needs":{"n":{"preset":"desktop"}},"prefs":{"remote-login":"unmanaged","backup-stale-days":"3","disk.never-touch":"~/git:/Volumes/My Disk, old (2)"},"prefs_at":{"remote-login":"2026-12-16T00:00:00Z","backup-stale-days":"2026-12-16T00:00:01Z"}}\n' > "$state/decisions.json"
got=$(BOLD_STATE=$state sh -c '. "$1/modules/lib/common.sh"; printf "%s|%s|%s|%s|%s|%s" "$(decision_get preset)" "$(decision_get remote-login)" "$(pref_get remote-login)" "$(pref_get backup-stale-days)" "$(pref_get sim.clean-days)" "$(pref_get disk.never-touch)"' sh "$root")
# Negative control: before 2026-12-16 decision_get remote-login read the prefs_at time.
[ "$got" = "server||unmanaged|3||~/git:/Volumes/My Disk, old (2)" ]; expect "decisions: a top-level answer, a pref value (not its time), an unset pref, a list of paths ($got)" $?

# ---------------------------------------------------------------- name
reset; printf 'Old-Mac' > "$fake/scutil_LocalHostName"
printf '{"v":1,"preset":"server","filevault":"keep","name":"lab"}\n' > "$state/decisions.json"
o=$(run name verify --preset server); l=$(line "$o" local_hostname)
is_ok "$l"; expect "name: verify is red while the name differs from the decision" $((! $?)) 
case "$l" in *'"want":"lab"'*'"got":"Old-Mac"'*) expect "name: want and got are the decision and the real name" 0 ;; *) bad "name: want/got: $l" ;; esac
o=$(run name verify --preset shared); l=$(line "$o" local_hostname)
is_ok "$l" && case "$l" in *'"want":"info"'*) expect "name: shared only reports" 0 ;; *) bad "name: shared line: $l" ;; esac
o=$(run name apply --preset shared --name lab); [ "$(cat "$fake/scutil_LocalHostName")" = Old-Mac ]; expect "name: shared never sets the name" $?
o=$(run name apply --preset server --name lab --dry-run); [ "$(cat "$fake/scutil_LocalHostName")" = Old-Mac ] && [ ! -e "$state/modules/name" ]; expect "name: dry-run changes and saves nothing" $?
run name apply --preset server --name 'Bad_Name' >/dev/null; rc=$?; [ "$rc" != 0 ] && [ "$(cat "$fake/scutil_LocalHostName")" = Old-Mac ]; expect "name: an invalid label is refused before any change" $?
run name apply --preset server --name lab; rc=$?
[ "$rc" = 0 ] && [ "$(cat "$fake/scutil_LocalHostName")" = lab ]; expect "name: apply sets LocalHostName" $?
[ "$(cat "$state/modules/name/prior")" = "local_hostname Old-Mac" ]; expect "name: the prior value is saved" $?
o=$(run name verify --preset server); is_ok "$(line "$o" local_hostname)"; expect "name: verify is green after apply" $?
n=$(wc -l < "$fake/scutil.log"); run name apply --preset server --name lab; [ "$(wc -l < "$fake/scutil.log")" = "$n" ]; expect "name: a second apply changes nothing" $?
run name apply --preset server --name other >/dev/null; run name apply --preset server --name lab >/dev/null
[ "$(cat "$state/modules/name/prior")" = "local_hostname Old-Mac" ]; expect "name: a later apply never overwrites the prior value" $?
run name remove; [ "$(cat "$fake/scutil_LocalHostName")" = Old-Mac ] && [ ! -e "$state/modules/name/prior" ]; expect "name: remove restores the prior name and forgets it" $?
# read-back: scutil accepts the call but nothing changes
reset; printf 'Old-Mac' > "$fake/scutil_LocalHostName"; : > "$fake/scutil.noop"
run name apply --preset server --name lab; [ $? != 0 ]; expect "name: a set that does not read back fails" $?
rm -f "$fake/scutil.noop"
# restore: back to the snapshot, not to the pre-BoldOS value
reset; printf 'lab' > "$fake/scutil_LocalHostName"
printf '{"module":"name","check":"local_hostname","want":"lab","got":"Mid-Name","ok":false,"detail":""}\n' > "$tmp/snap"
run name restore --preset server --snapshot "$tmp/snap"; [ "$(cat "$fake/scutil_LocalHostName")" = Mid-Name ]; expect "name: restore returns to the snapshot value" $?
# a rolled-back rename: the wanted name goes back with the name
for was in old none; do
  reset; printf 'old' > "$fake/scutil_LocalHostName"
  [ "$was" = none ] || run name apply --preset server --name old
  run name verify --preset server > "$tmp/snap"
  run name apply --preset server --name new
  run name restore --preset server --snapshot "$tmp/snap"
  o=$(run name verify --preset server); [ "$(line "$o" local_hostname)" = "$(line "$(cat "$tmp/snap")" local_hostname)" ]; expect "name: verify reads as before a rolled-back rename (chosen name before: $was)" $?
  run name apply --preset server; [ "$(cat "$fake/scutil_LocalHostName")" = old ]; expect "name: a later apply does not set the rolled-back name (chosen name before: $was)" $?
done
# unset original: remove clears the name again
reset; run name apply --preset server --name lab; run name remove
[ ! -s "$fake/scutil_LocalHostName" ]; expect "name: an unset original is unset again after remove" $?

# ---------------------------------------------------------------- filevault
reset; : > "$fake/fdesetup.log"
fv() { printf '%s\n' "$1" > "$fake/fdesetup.out"; }
matrix() { # <choice> <fdesetup text> <expect ok 0|1> <label>
  reset; : > "$fake/fdesetup.log"; fv "$2"
  printf '{"v":1,"preset":"server","filevault":"%s"}\n' "$1" > "$state/decisions.json"
  o=$(run filevault verify --preset server); l=$(line "$o" state)
  if is_ok "$l"; then got=0; else got=1; fi
  [ "$got" = "$3" ]; expect "filevault: $4" $?
}
matrix on   "FileVault is On."                                  0 "on and On is green"
matrix on   "FileVault is Off."                                 1 "on and Off is red"
matrix off  "FileVault is On."                                  1 "off and On is red"
matrix off  "FileVault is Off."                                 0 "off and Off is green"
case "$l" in *'off (your choice)'*) expect "filevault: off by the owner's choice says so plainly" 0 ;; *) bad "filevault off line: $l" ;; esac
matrix on   "Encryption in progress: Percent completed = 12.5" 0 "on while encrypting is green, not finished"
matrix off  "Encryption in progress: Percent completed = 12.5" 1 "off while encrypting is red"
matrix off  "Decryption in progress: Percent completed = 80"   0 "off while decrypting is green"
matrix keep "FileVault is On."                                  0 "keep accepts On"
matrix keep "FileVault is Off."                                 0 "keep accepts Off"
case "$l" in *'"want":"keep"'*) expect "filevault: keep names itself in want" 0 ;; *) bad "filevault keep line: $l" ;; esac
fv "Encryption in progress: Percent completed = 12.5"; printf '{"filevault":"on"}\n' > "$state/decisions.json"
o=$(run filevault verify --preset server); case "$(line "$o" state)" in *"not finished"*) expect "filevault: encryption in progress says so" 0 ;; *) bad "filevault: no in-progress detail" ;; esac
# prerequisites are facts, never failures
fv "FileVault is On."; printf 'en0\n' > "$fake/iface"; printf 'Hardware Port: Wi-Fi\nDevice: en0\n' > "$fake/ports"
o=$(run filevault verify --preset server)
case "$(line "$o" network_link)" in *'"got":"wifi"'*'"ok":true'*) expect "filevault: a Wi-Fi link is reported as info" 0 ;; *) bad "filevault: network_link: $(line "$o" network_link)" ;; esac
printf 'Hardware Port: Ethernet\nDevice: en0\n' > "$fake/ports"; o=$(run filevault verify --preset server)
case "$(line "$o" network_link)" in *'"got":"wired"'*) expect "filevault: a wired link is reported" 0 ;; *) bad "filevault: wired: $(line "$o" network_link)" ;; esac
printf '%s\n' "$o" | grep '"want":"info"' | grep -vq '"ok":true'; expect "filevault: no info line is ever red" $((! $?))
# apply records the choice and never calls fdesetup with anything but status
reset; : > "$fake/fdesetup.log"; fv "FileVault is Off."
run filevault apply --preset server --filevault on; rc=$?
[ "$rc" = 0 ] && [ "$(cat "$state/modules/filevault/choice")" = on ]; expect "filevault: apply records the choice" $?
[ -z "$(grep -v '^fdesetup status' "$fake/fdesetup.log")" ]; expect "filevault: apply only ever runs fdesetup status" $?
o=$(run filevault verify --preset server); is_ok "$(line "$o" state)"; expect "filevault: apply with choice on over Off leaves verify red (the human step is pending)" $((! $?))
run filevault apply --preset server --filevault maybe; [ $? != 0 ]; expect "filevault: an unknown choice is refused" $?
run filevault remove; [ ! -e "$state/modules/filevault/choice" ]; expect "filevault: remove forgets the choice" $?

# ---------------------------------------------------------------- autologin
reset; export BOLD_TEST_CONSOLE=$tmp/console
setcon() { printf '%s\n' "$1" > "$fake/console"; }
fv "FileVault is Off."
rm -f "$fake/autologin"; setcon root
o=$(run autologin verify --preset server); l=$(line "$o" auto_login_user)
case "$l" in *'"want":"info"'*'"got":"none"'*) expect "autologin: no decision is reported as info" 0 ;; *) bad "autologin: $l" ;; esac
is_ok "$(line "$o" owner_session)"; expect "autologin: the login window is fine without a decision" $?
printf '{"autologin":"on"}\n' > "$state/decisions.json"
o=$(run autologin verify --preset server); is_ok "$(line "$o" auto_login_user)"; expect "autologin: decision on with no autoLoginUser is red" $((! $?))
printf 'jdoe42\n' > "$fake/autologin"
o=$(run autologin verify --preset server); is_ok "$(line "$o" auto_login_user)"; expect "autologin: decision on with autoLoginUser set is green" $?
is_ok "$(line "$o" owner_session)"; expect "autologin: decision on but still at the login window is red" $((! $?))
setcon jdoe42; o=$(run autologin verify --preset server); is_ok "$(line "$o" owner_session)"; expect "autologin: the owner's console session is green" $?
case "$o" in *jdoe42*) bad "autologin: the user name leaked into the verify lines" ;; *) expect "autologin: no user name in the verify lines" 0 ;; esac
printf '{"autologin":"off"}\n' > "$state/decisions.json"
o=$(run autologin verify --preset server); is_ok "$(line "$o" auto_login_user)"; expect "autologin: decision off with autoLoginUser set is red" $((! $?))

# ---------------------------------------------------------------- tailnet
fakeroot=$tmp/rootfs
mkapp() { mkdir -p "$fakeroot/Applications/Tailscale.app/Contents/MacOS"; printf '%s\n' "$1" > "$fake/bundle"
  printf '#!/bin/sh\ncat %s/status.json\n' "$fake" > "$fakeroot/Applications/Tailscale.app/Contents/MacOS/Tailscale"; chmod +x "$fakeroot/Applications/Tailscale.app/Contents/MacOS/Tailscale"; }
mkoss() { mkdir -p "$fakeroot/opt/homebrew/bin"; : > "$fakeroot/opt/homebrew/bin/tailscaled"; }
tn() { reset; ROOTFS=$fakeroot run tailnet verify --preset server; }
status() { # <state> <peers: none|online|offline>
  { printf '{\n  "Version": "1.80",\n  "BackendState": "%s",\n  "Self": {\n    "Online": true,\n    "TailscaleIPs": [\n      "100.64.0.1"\n    ]\n  },\n  "Peer": {' "$1"
    case "$2" in
      none) : ;;
      offline) printf '\n    "nodekey:aa": {\n      "HostName": "a",\n      "TailscaleIPs": [\n        "100.64.0.9",\n        "fd7a:115c:a1e0::9"\n      ],\n      "Online": false\n    }\n  ' ;;
      online) printf '\n    "nodekey:aa": {\n      "HostName": "a",\n      "TailscaleIPs": [\n        "100.64.0.9"\n      ],\n      "Online": false\n    },\n    "nodekey:bb": {\n      "HostName": "b",\n      "Location": {\n        "Country": "x"\n      },\n      "TailscaleIPs": [\n        "fd7a:115c:a1e0::7",\n        "100.64.0.7"\n      ],\n      "Online": true\n    }\n  ' ;;
    esac
    printf '}\n}\n'; } > "$fake/status.json"
}
rm -rf "$fakeroot"; mkdir -p "$fakeroot"
o=$(tn); l=$(line "$o" variant)
case "$l" in *'"got":"n/a"'*'"ok":true'*'skipped:'*) expect "tailnet: no Tailscale is skipped, not red" 0 ;; *) bad "tailnet: none: $l" ;; esac
mkapp io.tailscale.ipn.macos; status Running online; : > "$fake/nc.log"; printf 'Connection to 100.64.0.7 port 22 [tcp/ssh] succeeded!\n' > "$fake/nc.out"
o=$(tn); case "$(line "$o" variant)" in *'"got":"app-store"'*'"ok":true'*) expect "tailnet: the App Store variant is detected" 0 ;; *) bad "tailnet: app-store: $(line "$o" variant)" ;; esac
is_ok "$(line "$o" state)"; expect "tailnet: Running is green" $?
case "$(line "$o" after_boot)" in *'"want":"info"'*after\ login*) expect "tailnet: a GUI variant reports 'works only after login' as info" 0 ;; *) bad "tailnet: after_boot: $(line "$o" after_boot)" ;; esac
is_ok "$(line "$o" peer_tcp)"; expect "tailnet: a reachable peer is green" $?
grep -q '100.64.0.7 22' "$fake/nc.log"; expect "tailnet: the probe goes to the first ONLINE peer's IPv4 (skips the offline one and the IPv6 address)" $?
printf 'nc: connect to 100.64.0.7 port 22 (tcp) failed: Connection refused\n' > "$fake/nc.out"
o=$(tn); is_ok "$(line "$o" peer_tcp)"; expect "tailnet: a refused connection still proves the path" $?
printf 'nc: connect to 100.64.0.7 port 22 (tcp) failed: Operation timed out\n' > "$fake/nc.out"
o=$(tn); is_ok "$(line "$o" peer_tcp)"; expect "tailnet: a timeout is red" $((! $?))
status Running none; o=$(tn); case "$(line "$o" peer_tcp)" in *'"ok":true'*'skipped:'*) expect "tailnet: no peer is skipped as info" 0 ;; *) bad "tailnet: no peer: $(line "$o" peer_tcp)" ;; esac
status Running offline; o=$(tn); case "$(line "$o" peer_tcp)" in *'skipped:'*) expect "tailnet: only offline peers is skipped" 0 ;; *) bad "tailnet: offline peers: $(line "$o" peer_tcp)" ;; esac
# A phone listens on no port: an online iOS peer ahead of a Mac is not probed. Self.KeyExpiry is reported.
printf '%s\n' '{' '  "BackendState": "Running",' '  "Self": {' '    "KeyExpiry": "2026-12-20T00:00:00Z"' '  },' '  "Peer": {' \
  '    "nodekey:aa": {' '      "OS": "iOS",' '      "TailscaleIPs": [' '        "100.64.0.8"' '      ],' '      "Online": true' '    },' \
  '    "nodekey:bb": {' '      "OS": "macOS",' '      "TailscaleIPs": [' '        "100.64.0.7"' '      ],' '      "Online": true' '    }' '  }' '}' > "$fake/status.json"
: > "$fake/nc.log"; o=$(BOLD_TEST_NOW=1796990400 tn); grep -q '100.64.0.7 22' "$fake/nc.log" && ! grep -q '100.64.0.8' "$fake/nc.log"; expect "tailnet: a phone is not probed" $?
l=$(line "$o" key_expiry); case "$l" in *'"got":"8 days"'*'warn: the node key expires on 2026-12-20'*) expect "tailnet: a key that expires in 8 days is a warning" 0 ;; *) bad "tailnet: key_expiry: $l" ;; esac
status NeedsLogin online; o=$(tn); is_ok "$(line "$o" state)"; expect "tailnet: NeedsLogin is red" $((! $?))
mkapp io.tailscale.ipn.macsys; status Running online; printf 'succeeded\n' > "$fake/nc.out"
o=$(tn); case "$(line "$o" variant)" in *'"got":"standalone"'*) expect "tailnet: the standalone variant is detected" 0 ;; *) bad "tailnet: standalone: $(line "$o" variant)" ;; esac
mkoss; o=$(tn); is_ok "$(line "$o" variant)"; expect "tailnet: two variants are red" $((! $?))
case "$(line "$o" variant)" in *'standalone opensource'*) expect "tailnet: the red line names both variants" 0 ;; *) bad "tailnet: both: $(line "$o" variant)" ;; esac
rm -rf "$fakeroot/Applications"; mkdir -p "$fakeroot/opt/homebrew/bin"
printf '#!/bin/sh\ncat %s/status.json\n' "$fake" > "$fakeroot/opt/homebrew/bin/tailscale"; chmod +x "$fakeroot/opt/homebrew/bin/tailscale"
o=$(tn); case "$(line "$o" variant)" in *'"got":"opensource"'*'"ok":true'*) expect "tailnet: the open-source tailscaled is detected" 0 ;; *) bad "tailnet: oss: $(line "$o" variant)" ;; esac
case "$(line "$o" after_boot)" in *"before login"*) expect "tailnet: tailscaled works before login" 0 ;; *) bad "tailnet: oss after_boot" ;; esac
is_ok "$(line "$o" peer_tcp)"; expect "tailnet: the open-source variant probes a peer" $?
# Online peers .11 to .15; only one with an nc.<ip> file answers.
{ printf '{\n  "BackendState": "Running",\n  "Peer": {\n'
  for i in 11 12 13 14 15; do printf '    "nodekey:%s": {\n      "TailscaleIPs": [\n        "100.64.0.%s",\n        "fd7a:115c:a1e0::%s"\n      ],\n      "Online": true\n    },\n' $i $i $i; done
  printf '  }\n}\n'; } > "$fake/status.json"
printf 'nc: Operation timed out\n' > "$fake/nc.out"; printf 'succeeded\n' > "$fake/nc.100.64.0.12"; : > "$fake/nc.log"
o=$(tn); is_ok "$(line "$o" peer_tcp)" && [ "$(wc -l < "$fake/nc.log")" -eq 2 ]; expect "tailnet: after a peer that drops the port, the next online peer proves the path" $?
rm -f "$fake/nc.100.64.0.12"; : > "$fake/nc.log"
o=$(tn); ! is_ok "$(line "$o" peer_tcp)" && [ "$(grep -c '100.64.0.1[123] 22' "$fake/nc.log")" -eq 3 ] && [ "$(wc -l < "$fake/nc.log")" -eq 3 ]; expect "tailnet: three peers that do not answer are red, and no more are probed" $?

# ---------------------------------------------------------------- manifests
for m in name filevault autologin tailnet; do
  t=$root/modules/$m/module.toml
  for k in changes lockout_risk; do grep -q "^$k *=" "$t" || bad "$m: module.toml lacks $k"; done
done
grep -q '^verify_only *= *true' "$root/modules/filevault/module.toml" && grep -q '^verify_only *= *true' "$root/modules/tailnet/module.toml" && grep -q '^verify_only *= *true' "$root/modules/autologin/module.toml"; expect "filevault, autologin and tailnet are verify_only" $?
grep -q verify_only "$root/modules/name/module.toml"; expect "name is not verify_only" $((! $?))

summary
