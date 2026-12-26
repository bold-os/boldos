# Fixture library for the helperd tests. Sourced by the fixture modules. It writes only under
# $BOLD_STATE/fake: it never touches the machine (no pmset, no launchctl, no nvram).
#
# fake_apply  NAME DEFAULT SET_TO [args]   save the prior value once, then write SET_TO
# fake_remove NAME                          restore the prior value
# fake_verify NAME CHECK WANT DEFAULT       print one verify line, exit 0 when got equals want
# If $BOLD_STATE/fake/delay holds a number, apply sleeps that many seconds first (the lock test).

fake_apply() {
  _name=$1; _set=$3; shift 3
  for _a in "$@"; do
    if [ "$_a" = --dry-run ]; then echo "would set fixture $_name to $_set" >&2; return 0; fi
  done
  _d="$BOLD_STATE/fake"; mkdir -p "$_d"
  if [ -e "$_d/delay" ]; then sleep "$(cat "$_d/delay")"; fi
  if [ ! -e "$_d/$_name.prior" ]; then
    if [ -e "$_d/$_name" ]; then cp "$_d/$_name" "$_d/$_name.prior"; else printf unset > "$_d/$_name.prior"; fi
  fi
  printf '%s' "$_set" > "$_d/$_name"
}

fake_remove() {
  _d="$BOLD_STATE/fake"
  [ -e "$_d/$1.prior" ] || return 0
  if [ "$(cat "$_d/$1.prior")" = unset ]; then rm -f "$_d/$1"; else cp "$_d/$1.prior" "$_d/$1"; fi
  rm -f "$_d/$1.prior"
}

fake_verify() {
  _got=$(cat "$BOLD_STATE/fake/$1" 2>/dev/null || printf '%s' "$4")
  if [ "$_got" = "$3" ]; then _ok=true; else _ok=false; fi
  printf '{"module":"%s","check":"%s","want":"%s","got":"%s","ok":%s,"detail":"fixture file"}\n' "$1" "$2" "$3" "$_got" "$_ok"
  [ "$_ok" = true ]
}

# fake_capture NAME [--preset P] --out FILE   write the module's current value to FILE
fake_capture() {
  _name=$1; shift
  while [ $# -gt 0 ]; do
    if [ "$1" = --out ]; then _out=$2; fi
    shift
  done
  cat "$BOLD_STATE/fake/$_name" > "$_out" 2>/dev/null || printf unset > "$_out"
}

# fake_restore NAME DEFAULT [--preset P] --snapshot FILE [--state FILE]
# Put the value back to what the snapshot saw: the captured state if given, else the "got" of the snapshot's
# verify line. If $BOLD_STATE/fake/restore-broken exists, do nothing (a restore that fails to restore).
fake_restore() {
  _name=$1; _default=$2; shift 2
  while [ $# -gt 0 ]; do
    case "$1" in --snapshot) _snap=$2 ;; --state) _state=$2 ;; esac
    shift
  done
  [ -e "$BOLD_STATE/fake/restore-broken" ] && return 0
  if [ -n "$_state" ]; then
    _v=$(cat "$_state")
  else
    _v=$(sed -n 's/.*"got":"\([^"]*\)".*/\1/p' "$_snap" | head -n 1)
  fi
  [ "$_v" = unset ] && _v=$_default
  printf '%s' "$_v" > "$BOLD_STATE/fake/$_name"
}
