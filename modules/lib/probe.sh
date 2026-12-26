# BoldOS module library: read-only probes shared by the detect-only modules (home, qs). Sourced after common.sh.
# POSIX sh. Privacy rule (architecture decision 7): a probe reports presence, version, enabled or reachable. It
# never opens a database, an export, a log or a config file of another program, and it asks a local HTTP service
# only for a document that needs no login or for a list of names, never for stored data.

# proc_running <command-name>...: yes when any process has that exact command basename; unknown when ps fails.
proc_running() {
  _ps=$(ps -axo comm= 2>/dev/null) || { printf unknown; return; }
  for _n in "$@"; do
    if printf '%s\n' "$_ps" | awk -v n="$_n" '{k=split($0, a, "/"); if (a[k] == n) f=1} END {exit !f}'; then printf yes; return; fi
  done
  printf no
}

# first_existing <path>...: the first path that exists under rootfs, printed without the rootfs prefix.
first_existing() { _r=$(rootfs); for _p in "$@"; do [ -e "$_r$_p" ] && { printf '%s' "$_p"; return; }; done; }

# user_dir: the person's home under rootfs.
user_dir() { printf '%s%s' "$(rootfs)" "${HOME:-/nonexistent}"; }

# have <command>: true when the command is on PATH.
have() { command -v "$1" >/dev/null 2>&1; }

# app_version <bundle path>: CFBundleShortVersionString of an app, read from its Info.plist key by `defaults read`.
# Only the version key is asked for. Empty when unreadable.
app_version() { defaults read "$1/Contents/Info" CFBundleShortVersionString 2>/dev/null | head -1; }

# valid_port <n>: 1 to 65535.
valid_port() { case "$1" in ''|*[!0-9]*) return 1 ;; esac; [ "$1" -ge 1 ] && [ "$1" -le 65535 ]; }

# local_url <url>: true only for http://127.0.0.1:<port>/... or http://localhost:<port>/... A module never sends
# a request to another host.
local_url() { printf '%s' "$1" | grep -Eq '^http://(127\.0\.0\.1|localhost):[0-9]{1,5}/[A-Za-z0-9_./-]*$'; }

# http_get <url>: a plain GET of a local URL. Prints the HTTP status, a space, then the body (empty body when none).
# Status 000 when nothing answers. Refuses a URL that is not local, and a method other than GET is impossible here.
http_get() {
  local_url "$1" || { printf '000 '; return 0; }
  _b=$(curl -s -m 3 --noproxy '*' -w '\n%{http_code}' -- "$1" 2>/dev/null) || true
  _c=$(printf '%s' "$_b" | tail -1)
  case "$_c" in [0-9][0-9][0-9]) ;; *) _c=000 ;; esac
  printf '%s %s' "$_c" "$(printf '%s\n' "$_b" | sed '$d' | tr '\n' ' ')"
}
http_status() { _r=$(http_get "$1"); printf '%s' "${_r%% *}"; }
