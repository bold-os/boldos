# tailnet: detection helpers. Sourced by verify.sh. POSIX sh. System paths go through `rootfs` so a test can
# point them at a fake tree (BOLD_TEST_ROOTFS). Reads only.

# ts_variants: the installed variants, one word each, space separated, in a fixed order:
#   app-store   /Applications/Tailscale.app from the Mac App Store (bundle id io.tailscale.ipn.macos)
#   standalone  /Applications/Tailscale.app from tailscale.com (bundle id io.tailscale.ipn.macsys)
#   opensource  tailscaled (Homebrew or a source build), or its LaunchDaemon
ts_variants() {
  _r=$(rootfs); _out=""
  _app="$_r/Applications/Tailscale.app"
  if [ -d "$_app" ]; then
    case "$(defaults read "$_app/Contents/Info" CFBundleIdentifier 2>/dev/null)" in
      io.tailscale.ipn.macsys) _out="standalone" ;;
      io.tailscale.ipn.macos) _out="app-store" ;;
      *) if [ -d "$_app/Contents/_MASReceipt" ]; then _out="app-store"; else _out="standalone"; fi ;;
    esac
  fi
  for _f in /usr/local/bin/tailscaled /opt/homebrew/bin/tailscaled /Library/LaunchDaemons/com.tailscale.tailscaled.plist; do
    if [ -e "$_r$_f" ]; then _out="$_out${_out:+ }opensource"; break; fi
  done
  printf '%s' "$_out"
}

# ts_cli <variant>: the CLI to run for a variant. BOLD_TEST_TAILSCALE overrides it (tests).
ts_cli() {
  if [ -n "${BOLD_TEST_TAILSCALE:-}" ]; then printf '%s' "$BOLD_TEST_TAILSCALE"; return; fi
  _r=$(rootfs)
  case "$1" in
    opensource)
      for _f in /usr/local/bin/tailscale /opt/homebrew/bin/tailscale; do
        [ -x "$_r$_f" ] && { printf '%s' "$_r$_f"; return; }
      done ;;
    *) printf '%s' "$_r/Applications/Tailscale.app/Contents/MacOS/Tailscale" ;;
  esac
}

# ts_backend_state: BackendState from `status --json` on stdin (Running, NeedsLogin, Stopped, ...).
ts_backend_state() { sed -n 's/.*"BackendState": *"\([^"]*\)".*/\1/p' | head -1; }

# ts_key_expiry: Self.KeyExpiry from `status --json` on stdin. Empty when key expiry is off.
ts_key_expiry() {
  awk -F'"' '/^  "Self": *\{/ {s=1; next} s && /^  \}/ {exit} s && /^    "KeyExpiry":/ {print $4; exit}'
}

# ts_peer_ip: the first online peer's IPv4 from `status --json` on stdin. Go prints it indented by two
# spaces: "Peer" at 2, each peer's key at 4, its fields at 6. A phone or a TV is skipped: it answers on no port.
ts_peer_ip() {
  awk '
    /^  "Peer": *\{/ {inpeer=1; next}
    inpeer && /^  \}/ {inpeer=0}
    inpeer && /^    "[^"]*": *\{/ {ip=""; online=0; phone=0; next}
    inpeer && /^      "OS": *"(iOS|android|tvOS)"/ {phone=1}
    inpeer && /"TailscaleIPs"/ {grab=1; next}
    inpeer && grab && /^ *"[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+"/ {gsub(/[ ",]/, ""); ip=$0; grab=0; next}
    inpeer && grab && /\]/ {grab=0}
    inpeer && /"Online": *true/ {online=1}
    inpeer && /^    \}/ {if (online && !phone && ip != "") {print ip; exit}}
  '
}

# ts_probe <ip> <port>: a real TCP connection. "Connection refused" counts: the peer answered over the tunnel.
# A timeout or no route does not. Prints reachable or unreachable.
ts_probe() {
  _o=$(nc -vz -G 3 -w 3 "$1" "$2" 2>&1)
  case "$_o" in
    *succeeded*|*[Rr]efused*) printf reachable ;;
    *) printf unreachable ;;
  esac
}
