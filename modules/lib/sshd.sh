# BoldOS module library: what sshd takes from its settings files, for the `security` and `ssh-keys` modules. Sourced after
# common.sh. Read-only.

# read_sshd: $conf is `sshd -G`, the settings that sshd itself takes from its files. It needs no root and no host keys (macOS
# 26.2 to 27.3); `sshd -t` and `-T` fail on a Mac whose host keys are not made yet (the first login makes them). It applies
# no Match rule except `Match all`, and takes no -C. When it gives no answer (a file it refuses, or a good config with
# `Match LocalPort`), $conf is empty and the settings are unknown: no guess.
read_sshd() { conf=$("$(rootfs)/usr/sbin/sshd" -G 2>/dev/null) || conf=""; }
# sshd_get <keyword in small letters>: its value in $conf, empty when absent.
sshd_get() { printf '%s\n' "$conf" | awk -v k="$1" 'NF>1 && tolower($1)==k {sub(/^[^ ]+ +/, ""); print; exit}'; }

sshd_flat() {  # sshd_flat <file> <depth>: `keyword value` lines, each Include in place between #in and #out
  _f=$1; _dep=$2
  [ -r "$_f" ] || return 0
  sed -e 's/^[[:space:]]*//' -e 's/^\([A-Za-z]*\)[[:space:]]*=[[:space:]]*/\1 /' -e 's/"//g' "$_f" |
  while IFS= read -r _ln || [ -n "$_ln" ]; do
    case "$_ln" in
      [Ii][Nn][Cc][Ll][Uu][Dd][Ee][[:space:]]*)
        [ "$_dep" -lt 16 ] || continue
        set -f; set -- $_ln; set +f; shift
        for _pat in "$@"; do
          case "$_pat" in /*) ;; *) _pat="/etc/ssh/$_pat" ;; esac
          for _g in $(rootfs)$_pat; do echo '#in'; ( sshd_flat "$_g" $((_dep + 1)) ); echo '#out'; done
        done ;;
      '#'*) ;;
      *) printf '%s\n' "$_ln" ;;
    esac
  done
}
# sshd_match_rules: " rule pw kbd root " with the words that hold: there is a Match rule, and what one of them turns on. The
# files are read only for this. A Match ends with the file that has it.
sshd_match_rules() {
  printf ' %s' "$(sshd_flat "$(rootfs)/etc/ssh/sshd_config" 0 | awk '
    $1=="#in" {st[++n]=m; next}
    $1=="#out" {m=st[n--]; next}
    { k=tolower($1); on=(tolower($2)=="yes") }
    k=="match" {m=1; print "rule"; next}
    m && on && k=="passwordauthentication" {print "pw"}
    m && on && (k=="kbdinteractiveauthentication" || k=="challengeresponseauthentication") {print "kbd"}
    m && on && k=="permitrootlogin" {print "root"}' | sort -u | tr '\n' ' ')"
}
