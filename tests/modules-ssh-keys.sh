#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Tests for the ssh-keys module. The settings files, the home and the keys are in a fake root; `sshd` there is a wrapper that
# gives the fake root's files to this Mac's own parser (`sshd -G -f`), which starts no server and reads nothing of this Mac.
# Run: sh tests/modules-ssh-keys.sh
set -u
. "$(dirname "$0")/lib.sh"
fr=$tmp/root; state=$tmp/state; bin=$tmp/bin; d=$fr/etc/ssh/sshd_config.d; h=$fr/Users/owner; ak=$h/.ssh/authorized_keys
f=$d/000-boldos-keys-only.conf
mkdir -p "$fr/usr/sbin" "$state" "$bin" "$d"
me=$(id -u)
mk id 'case "$1" in -un) echo owner ;; *) echo 0 ;; esac'
mk dscl 'echo "NFSHomeDirectory: /Users/owner"'
printf '#!/bin/sh\nsed "s|^Include /etc/|Include %s/etc/|" "%s/etc/ssh/sshd_config" > "%s/run.conf"\nexec /usr/sbin/sshd "$1" -f "%s/run.conf"\n' "$fr" "$fr" "$tmp" "$tmp" > "$fr/usr/sbin/sshd"
chmod +x "$fr/usr/sbin/sshd"
ssh-keygen -q -t ed25519 -N '' -C '' -f "$tmp/key"; key=$(cat "$tmp/key.pub")
run() { c=$1; shift; PATH="$bin:$PATH" BOLD_STATE=$state BOLD_TEST_ROOTFS=$fr sh "$root/modules/ssh-keys/$c.sh" "$@" 2>"$tmp/err"; }
got() { has "$(line "$(run verify)" "$1")" "\"got\":\"$2\""; }
# reset: a Mac as macOS ships it, with one good key.
reset() {
  rm -rf "$d" "$h"; mkdir -p "$d" "$h/.ssh"; chmod 755 "$h"; chmod 700 "$h/.ssh"
  printf '{"v":1,"installer_user":"owner","owner_uid":%s,"version":"1"}\n' "$me" > "$state/install.json"
  printf 'Include /etc/ssh/sshd_config.d/*\nAuthorizedKeysFile .ssh/authorized_keys\n' > "$fr/etc/ssh/sshd_config"
  printf 'UsePAM yes\n' > "$d/100-macos.conf"
  printf '# my laptop\n%s\n' "$key" > "$ak"; chmod 600 "$ak"
}
# refused <name> <words>: apply exits not 0, says <words>, and the folder and the keys are as they were.
refused() {
  before=$(cat "$d"/* "$ak" 2>/dev/null; ls -A "$d")
  run apply; rc=$?
  [ $rc != 0 ] && [ "$before" = "$(cat "$d"/* "$ak" 2>/dev/null; ls -A "$d")" ] && has "$(cat "$tmp/err")" "$2"; expect "refused, nothing changed: $1" $?
}

reset
got password_login on && got key_login ready && got drop_in absent; expect "a new Mac: password login on, a key is ready" $?
run apply --dry-run; [ $? = 0 ] && [ ! -e "$f" ] && has "$(cat "$tmp/err")" 'turns off: password login'; expect "dry run says what it turns off and writes nothing" $?
run verify > "$tmp/before"
run apply; [ $? = 0 ] && [ "$(ls -A "$d" | tr '\n' ' ')" = "000-boldos-keys-only.conf 100-macos.conf " ] && [ "$(cat "$ak")" = "# my laptop
$key" ]; expect "apply adds one file and leaves the others and authorized_keys" $?
run verify >/dev/null; rc=$?; [ $rc = 0 ] && got password_login off && got drop_in ours; expect "verify: sshd reads password login off" $?
run verify > "$tmp/after"; run apply; [ $? = 0 ] && got password_login off; expect "a second apply changes nothing" $?

# The dead-man: back to the snapshot. A repair of an applied module goes back to the file being there.
run restore --preset server --snapshot "$tmp/before"; [ $? = 0 ] && [ ! -e "$f" ] && got password_login on; expect "restore puts password login back" $?
run restore --preset server --snapshot "$tmp/after"; [ $? = 0 ] && got drop_in ours; expect "restore to a snapshot that had the file keeps it" $?

# A macOS upgrade that drops the file, or a file that sorts before ours, shows.
printf 'PasswordAuthentication yes\n' > "$d/000-a.conf"; run verify >/dev/null; [ $? != 0 ] && got password_login on; expect "verify is red when another file wins" $?
rm "$d/000-a.conf" "$f"; run verify >/dev/null; [ $? != 0 ]; expect "verify is red when the file is gone" $?

# Only our own text is deleted.
run apply; run remove; [ $? = 0 ] && [ ! -e "$f" ]; expect "remove deletes our file" $?
run apply; echo 'AllowUsers owner' >> "$f"
run remove; [ $? = 0 ] && [ -e "$f" ] && got drop_in other; expect "remove leaves the file when the owner changed it" $?
run restore --preset server --snapshot "$tmp/before"; [ $? != 0 ] && [ -e "$f" ]; expect "restore leaves it too, and says so" $?

# No usable key, one cause at a time (the control is the first apply above).
reset; rm "$ak"; refused "no authorized_keys" 'is not there'
reset; printf '# %s\nssh-ed25519 AAAAjunk x\nssh-dss AAAA y\ncommand="/bin/true" %s\n' "$key" "$key" > "$ak"; refused "only a comment, junk and a line with options" 'no plain key'
reset; chmod 664 "$ak"; refused "a file that others can write" 'other users can write'
reset; chmod 775 "$h"; refused "a home that others can write" 'other users can write'
reset; printf '{"owner_uid":4242}\n' > "$state/install.json"; refused "files of another user" 'belongs to another user'
reset; sed 's|\.ssh/authorized_keys|/etc/keys/%u|' "$fr/etc/ssh/sshd_config" > "$tmp/c"; cp "$tmp/c" "$fr/etc/ssh/sshd_config"; refused "sshd reads another keys file" AuthorizedKeysFile
reset; printf 'PubkeyAcceptedAlgorithms rsa-sha2-512\n' > "$d/050-x.conf"; refused "a key type that sshd does not take" 'no plain key'

# The owner's own files win, and stay.
reset; printf 'PasswordAuthentication yes\n' > "$d/000-a.conf"; refused "an earlier file of the owner" "$d/000-a.conf"
reset; printf 'AuthenticationMethods publickey,password\n' > "$d/050-x.conf"; refused "a login that needs a password too" 'does not accept its settings'
reset; echo 'Junk yes' > "$d/050-x.conf"; refused "a config that is broken already" 'does not accept its own settings now'
reset; printf 'Match User guest\n  PasswordAuthentication yes\n' > "$d/200-x.conf"; run apply; [ $? = 0 ] && got password_login off && got match_rules some; expect "a Match rule of the owner stays, and verify names it" $?
summary
