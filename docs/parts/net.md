# Watch for a lost network (`net`)

A Mac that nobody visits can lose its network and stay lost: Wi-Fi is on but dead, or the DHCP lease is gone. This row looks
every two minutes, writes down what it finds, and writes down the repair it would do. **It does no repair yet**: there are
two modes, `off` (the default) and `dry`.

```sh
boldos net run --once                 # one look now, printed; it changes nothing
boldos prefs set net.repair dry       # then boldos plan, and apply: the row starts
boldos verify net                     # the last look, and the repairs it would have done in the last day
boldos events                         # net.state and net.repair
boldos prefs set net.repair off       # the row idles and asks nothing
```

## What it looks at

It stops at the first answer, so a healthy look is one web request.

1. **Is the internet there?** It asks `http://captive.apple.com/hotspot-detect.html`, the page that macOS itself asks. When
   that fails, it opens a connection to `1.1.1.1:443` (Cloudflare) or `9.9.9.9:443` (Quad9) and sends nothing. No BoldOS
   server is asked.
2. **Does the router answer?** A ping, or else a known answer to ARP, because some routers drop pings.
3. **Which link is it?** The one with the default route, else the first enabled service in your order that has a cable in or
   has Wi-Fi on.

| State | What it means | The repair it would do |
|---|---|---|
| `online` | The page answers. | none |
| `no-dns` | The internet answers by number; names or web pages do not. | none |
| `portal` | A sign-in page of the network answers. | none |
| `no-internet` | The router answers, the internet does not. The fault is not in this Mac. | none |
| `not-judged` | No cable and Wi-Fi off, the default route on a VPN, a portable MacBook, or Wi-Fi that knows no network. | none |
| `link-down` | No address, no router, or a router that does not answer. | yes |

## The rules for a repair

- Three looks in a row must find `link-down`. After a sleep the count starts again.
- The first step is a new DHCP lease, only on a service that is set to DHCP. The next steps are Wi-Fi off and on, only when
  Wi-Fi is the link. A cable gets the DHCP step only. A manual address on a cable gets nothing.
- The wait after a step is 4 minutes, and it doubles up to 64 minutes. At most 3 steps in an hour and 8 in a day.
- It never restarts the Mac. It never touches Tailscale, a VPN, DNS or the order of the network services.

## Where it writes

The row `net` runs in the root supervisor tree and keeps its last look and its last 20 entries in
`/var/boldos-root/net/status.json`. helperd reads that file and says each entry once in the timeline: `net.state` (a state that
held for three looks, and its end) and `net.repair` (`dry: would do ...`, with what was found). `boldos verify net` is never
red. The change of `net.repair` to `dry` is asked, because the row then asks other companies' servers.

## Limits and not verified

- **It has not run on a real Mac.** The tests use made-up output of `networksetup`, `route`, `ifconfig` and `arp`. It ran in a macOS
  27.3 VM (2026-12-26): with the cable in and no address, the timeline had `link-down` and `dry: would ask for a new DHCP lease`
  after three looks, and `online` two minutes after the address came back. Wi-Fi has not run.
- A pulled cable, or Wi-Fi that is off, is `not-judged`: it is in `boldos verify net`, not in the timeline.
- Not verified: the look inside a short wake of a sleeping Mac.
- It knows IPv4 routers only. On a network with IPv6 only, an outage reads as `link-down`.
- A dead router stays in the ARP table for some minutes, so `link-down` can come later than six minutes.
- The workstation profile has no root tree, so the module is not offered there.

## Where the code is

`modules/net/`, `crates/boldos-cli/src/net.rs`, `crates/bold-helperd/src/net_events.rs`, `tests/modules-net.sh`.
