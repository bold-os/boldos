#!/bin/sh
# tailnet: verify. Exactly one Tailscale variant, its state, and a real TCP probe to a peer. Reads only; no root.
# No Tailscale: skipped (BoldOS never installs one). More than one variant: red.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/detect.sh"
parse_args "$@"

vars=$(ts_variants)
n=0; for _v in $vars; do n=$((n + 1)); done
if [ "$n" = 0 ]; then
  emit tailnet variant one n/a 1 "skipped: no Tailscale installed. BoldOS does not install one: install Tailscale and sign in to use the tailnet"
  finish; exit
fi
if [ "$n" -gt 1 ]; then
  emit tailnet variant one "$vars" 0 "more than one Tailscale variant is installed; remove all but one (two network stacks fight over the tunnel)"
  emit tailnet state Running n/a 1 "skipped: more than one variant"
  finish; exit
fi
emit tailnet variant one "$vars" 1 "exactly one variant"
case "$vars" in
  opensource) emit_info tailnet after_boot "before login" "tailscaled is a system daemon: it runs before anyone logs in" ;;
  *) emit_info tailnet after_boot "after login" "the app variant works only after the owner logs in: a Mac that reboots to the login window is off the tailnet until then" ;;
esac

cli=$(ts_cli "$vars")
if [ ! -x "$cli" ]; then
  emit tailnet state Running "no cli" 0 "the $vars Tailscale CLI was not found at its usual path"
  finish; exit
fi
json=$("$cli" status --json 2>/dev/null || true)
bs=$(printf '%s\n' "$json" | ts_backend_state)
case "$bs" in
  Running) emit tailnet state Running Running 1 "tailscale status --json" ;;
  NeedsLogin|NeedsMachineAuth) emit tailnet state Running "$bs" 0 "sign in to Tailscale (a human step: BoldOS returns the link as ask_user)" ;;
  '') emit tailnet state Running unreadable 0 "tailscale status --json gave no BackendState" ;;
  *) emit tailnet state Running "$bs" 0 "tailscale status --json" ;;
esac
if [ "$bs" != Running ]; then
  emit tailnet peer_tcp reachable n/a 1 "skipped: the tailnet is not running"
  finish; exit
fi

# When the node key expires, this Mac leaves the tailnet until someone signs in again.
exp=$(printf '%s\n' "$json" | ts_key_expiry)
at=$(date -j -u -f '%Y-%m-%dT%H:%M:%S' "$(printf '%s' "$exp" | cut -c1-19)" +%s 2>/dev/null || true)
if [ -z "$exp" ]; then
  emit_info tailnet key_expiry none "tailscale status --json gives no Self.KeyExpiry: key expiry is off for this Mac"
elif [ -z "$at" ]; then
  emit_info tailnet key_expiry unknown "Self.KeyExpiry is not a date"
else
  left=$(((at - ${BOLD_TEST_NOW:-$(date +%s)}) / 86400))
  if [ "$left" -lt 14 ]; then
    emit_info tailnet key_expiry "$left days" "warn: the node key expires on ${exp%%T*}; then this Mac leaves the tailnet. Sign in again, or turn key expiry off for it in the admin console"
  else
    emit_info tailnet key_expiry "$left days" "the node key expires on ${exp%%T*}"
  fi
fi

ip=$(printf '%s\n' "$json" | ts_peer_ip)
if [ -z "$ip" ]; then
  emit tailnet peer_tcp reachable n/a 1 "skipped: no online peer to probe"
  finish; exit
fi
port=${BOLD_TAILNET_PROBE_PORT:-22}
# A peer can drop the port (its firewall, a phone, an ACL), so up to three online peers are tried.
for _try in 1 2 3; do
  got=$(ts_probe "$ip" "$port")
  [ "$got" = reachable ] && break
  json=$(printf '%s\n' "$json" | sed "/\"$ip\"/d")   # the next online peer is then the first one with an IPv4
  ip=$(printf '%s\n' "$json" | ts_peer_ip)
  [ -n "$ip" ] || break
done
emit_eq tailnet peer_tcp reachable "$got" "TCP connect to an online peer on port $port (a refused connection counts: the peer answered)"
finish
