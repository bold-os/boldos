# ssh-keys: what apply, verify, remove and restore share. Sourced after common.sh and sshd.sh, with $here set.
# sshd keeps the first value it reads, and reads sshd_config.d in name order: 000- comes before macOS's 100-macos.conf.
drop="$(rootfs)/etc/ssh/sshd_config.d/000-boldos-keys-only.conf"
ours="${here:?}/keys-only.conf"   # a release that changes this text must still know the old one in drop_state

# drop_state: absent, ours (byte for byte) or other. BoldOS deletes only `ours`.
drop_state() {
  if [ ! -e "$drop" ] && [ ! -L "$drop" ]; then echo absent
  elif [ -f "$drop" ] && [ ! -L "$drop" ] && cmp -s "$ours" "$drop"; then echo ours
  else echo other; fi
}
# put_drop: write the file whole. sshd's Include (*) does not read the dot name.
put_drop() {
  _n="$(dirname "$drop")/.boldos-keys-only.new"
  cp "$ours" "$_n" && chmod 644 "$_n" && { chown root:wheel "$_n" 2>/dev/null || true; } && mv -f "$_n" "$drop"
}

# login_state: password logins as sshd reads its files now: on, off, or unknown (`sshd -G` refuses the config).
login_state() {
  read_sshd
  case "$(sshd_get passwordauthentication) $(sshd_get kbdinteractiveauthentication)" in
    "no no") echo off ;; *yes*) echo on ;; *) echo unknown ;;
  esac
}

# sshd_setters: the owner's files that set one of the two keywords (or the old name of the second).
sshd_setters() {
  grep -Eil '^[[:space:]]*(PasswordAuthentication|KbdInteractiveAuthentication|ChallengeResponseAuthentication)' \
    "$(rootfs)/etc/ssh/sshd_config" "$(rootfs)"/etc/ssh/sshd_config.d/* 2>/dev/null | tr '\n' ' '
}

# key_ready: can the install's owner log in with a key? It counts plain key lines in $keys, else says why not in $why.
# It asks what sshd asks (StrictModes: owner and mode of the file and each folder up to the home). A line with options
# (from=, command=, cert-authority) is not counted: it may not give a shell from everywhere.
key_ready() {
  keys=0; read_sshd
  uid=$(sed -n 's/.*"owner_uid":\([0-9][0-9]*\).*/\1/p' "$BOLD_STATE/install.json" 2>/dev/null)
  home=""; [ -z "$uid" ] || home=$(dscl . -read "/Users/$(id -un "$uid" 2>/dev/null)" NFSHomeDirectory 2>/dev/null | sed -n 's/^NFSHomeDirectory: //p')
  [ -n "$home" ] || { why="BoldOS does not know the owner's home folder"; return 1; }
  [ "$(sshd_get pubkeyauthentication)" = yes ] || { why="sshd does not take keys (PubkeyAuthentication)"; return 1; }
  case " $(sshd_get authorizedkeysfile) " in
    *" .ssh/authorized_keys "*|*" %h/.ssh/authorized_keys "*|*" $home/.ssh/authorized_keys "*) ;;
    *) why="sshd does not read ~/.ssh/authorized_keys (AuthorizedKeysFile)"; return 1 ;;
  esac
  _top=$(realpath "$(rootfs)$home" 2>/dev/null); _f=$(realpath "$(rootfs)$home/.ssh/authorized_keys" 2>/dev/null)
  [ -n "$_top" ] && [ -f "$_f" ] || { why="$home/.ssh/authorized_keys is not there"; return 1; }
  _p=$_f
  while :; do
    _u=$(stat -f %u "$_p"); _m=$(stat -f %Lp "$_p")
    [ "$_u" = "$uid" ] || [ "$_u" = 0 ] || { why="sshd refuses the keys: $_p belongs to another user"; return 1; }
    case "$_m" in *[2367]|*[2367]?) why="sshd refuses the keys: other users can write to $_p (chmod go-w)"; return 1 ;; esac
    if [ "$_p" = "$_top" ] || [ "$_p" = / ]; then break; fi
    _p=$(dirname "$_p")
  done
  _algs=",$(sshd_get pubkeyacceptedalgorithms),"
  while read -r _t _b _rest || [ -n "$_t" ]; do
    case "$_t" in ''|'#'*) continue ;; esac
    case "$_algs" in   # an RSA key signs with rsa-sha2
      *",$_t,"*) ;;
      *,rsa-sha2-256,*|*,rsa-sha2-512,*) [ "$_t" = ssh-rsa ] || continue ;;
      *) continue ;;
    esac
    printf '%s %s\n' "$_t" "$_b" | ssh-keygen -l -f - >/dev/null 2>&1 && keys=$((keys + 1))
  done < "$_f"
  [ "$keys" -gt 0 ] || { why="$home/.ssh/authorized_keys has no plain key that sshd takes (a line with options is not counted)"; return 1; }
}
