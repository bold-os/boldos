//! The guest network of package apps (`docs/parts/vm.md`, "Guest network"): the text of the one pf anchor BoldOS
//! owns, from the apps that ask for `needs.vms.net`. Pure: helperd writes the file and loads it with `pfctl`.
//!
//! The rules are static. Guests on vmnet's shared
//! network (default 192.168.64.0/24, the host at `.1`) may reach the internet, and DHCP and DNS on the gateway. They
//! may not reach the host's other services (only the asked `host_ports`, on the gateway address), private, CGNAT,
//! link-local, loopback or multicast ranges, or IPv6 (neighbour discovery passes). The rules name no interface for
//! IPv4 and use no pf `self`, so they hold whatever bridge vmnet picks and need no daemon to follow it.

/// The anchor. The stock `/etc/pf.conf` evaluates `anchor "com.apple/*"`, so a sub-anchor there is read with no edit
/// of `pf.conf`; Mes's own cell anchor is `com.apple/050.mes.cell`.
pub const ANCHOR: &str = "com.apple/250.co.boldos.vmnet";
/// vmnet's shared network when its preferences name none.
pub const DEFAULT_NET: GuestNet = GuestNet {
    prefix: [192, 168, 64],
    gateway: 1,
};
/// The deny table: every range a guest must not reach.
pub const DENY_TABLE: &str = "boldos_vm_deny";
pub const DENY: [&str; 9] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "169.254.0.0/16",
    "127.0.0.0/8",
    "0.0.0.0/8",
    "224.0.0.0/4",
    "240.0.0.0/4",
];
/// vmnet's bridge names: tart takes the next free one at each start. The IPv6 block names them all, so it holds
/// before the bridge exists.
pub const V6_BRIDGES: std::ops::RangeInclusive<u32> = 100..=131;

/// A /24 guest network and the host's address on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestNet {
    pub prefix: [u8; 3],
    pub gateway: u8,
}

impl GuestNet {
    pub fn net(&self) -> String {
        let [a, b, c] = self.prefix;
        format!("{a}.{b}.{c}.0/24")
    }
    pub fn gw(&self) -> String {
        let [a, b, c] = self.prefix;
        format!("{a}.{b}.{c}.{}", self.gateway)
    }
}

fn quad(t: &str) -> Option<[u8; 4]> {
    let p: Vec<u8> = t
        .trim()
        .split('.')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    <[u8; 4]>::try_from(p).ok()
}

/// The guest network from vmnet's preferences (`Shared_Net_Address`, the host's address, and `Shared_Net_Mask`).
/// None for either: the default. Only a /24 with the host neither `.0` nor `.255` is taken; anything else is an error,
/// never a guess.
pub fn guest_net(address: Option<&str>, mask: Option<&str>) -> Result<GuestNet, String> {
    let (Some(a), m) = (address, mask) else {
        return Ok(DEFAULT_NET);
    };
    let q = quad(a)
        .ok_or_else(|| format!("vmnet's Shared_Net_Address '{a}' is not an IPv4 address"))?;
    let m = m.unwrap_or("255.255.255.0");
    if quad(m) != Some([255, 255, 255, 0]) {
        return Err(format!(
            "vmnet's shared network has mask {m}: the guest network rules need a /24"
        ));
    }
    if q[3] == 0 || q[3] == 255 {
        return Err(format!(
            "vmnet's Shared_Net_Address {a} is not a host address"
        ));
    }
    Ok(GuestNet {
        prefix: [q[0], q[1], q[2]],
        gateway: q[3],
    })
}

/// The anchor's text for the apps that ask (`(app, host_ports)`, any order). The host ports are the union, sorted.
pub fn render(net: &GuestNet, apps: &[(String, Vec<i64>)]) -> String {
    let (n, gw) = (net.net(), net.gw());
    let mut ids: Vec<&str> = apps.iter().map(|(a, _)| a.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut ports: Vec<i64> = apps.iter().flat_map(|(_, p)| p.iter().copied()).collect();
    ports.sort_unstable();
    ports.dedup();
    let shown = if ports.is_empty() {
        "none".to_string()
    } else {
        ports
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let v6: Vec<String> = V6_BRIDGES.map(|i| format!("bridge{i}")).collect();
    let v6 = v6.join(" ");
    let mut t = String::new();
    t.push_str(&format!(
        "# {ANCHOR}: written by bold-helperd from the app receipts. Do not edit by hand.\n\
         # guest net {n}, gateway {gw}, host ports {shown}, apps {}\n\
         table <{DENY_TABLE}> const {{ {} }}\n",
        ids.join(" "),
        DENY.join(" ")
    ));
    t.push_str(&format!(
        "# The host may open connections to the guests; their replies match this state.\n\
         pass out quick inet proto tcp from any to {n} keep state\n\
         # DHCP and DNS on the gateway only.\n\
         pass in quick inet proto udp from any port 68 to {{ 255.255.255.255 {gw} }} port 67 keep state\n\
         pass in quick inet proto {{ tcp udp }} from {n} to {gw} port 53 keep state\n"
    ));
    if !ports.is_empty() {
        t.push_str("# The host ports the apps ask for, on the gateway address.\n");
        for p in &ports {
            t.push_str(&format!(
                "pass in quick inet proto tcp from {n} to {gw} port = {p} keep state\n"
            ));
        }
    }
    t.push_str(&format!(
        "# Nothing else on the host, the LAN, link-local, multicast or the tailnet; the internet passes.\n\
         block return in quick inet from {n} to <{DENY_TABLE}>\n\
         pass in quick inet from {n} to any keep state\n\
         # No guest IPv6 on vmnet's bridges, but neighbour discovery.\n\
         pass in quick on {{ {v6} }} inet6 proto icmp6 all icmp6-type {{ routersol neighbrsol neighbradv }}\n\
         block return in quick on {{ {v6} }} inet6 all\n"
    ));
    t
}

/// What `pfctl -a <anchor> -sr` must show for the rules to be in force: the deny block, and one pass per host port.
/// pfctl prints its own form of each rule, so this looks for the parts it keeps. Err: what is missing.
pub fn loaded_ok(sr: &str, net: &GuestNet, host_ports: &[i64]) -> Result<(), String> {
    let lines: Vec<&str> = sr.lines().map(str::trim).collect();
    let (n, gw) = (net.net(), net.gw());
    let mut missing = Vec::new();
    let deny = format!("block return in quick inet from {n} to <{DENY_TABLE}>");
    if !lines.iter().any(|l| l.starts_with(&deny)) {
        missing.push("the deny block".to_string());
    }
    for p in host_ports {
        let want = format!("from {n} to {gw} port = {p} ");
        if !lines
            .iter()
            .any(|l| l.starts_with("pass in quick inet proto tcp") && l.contains(&want))
        {
            missing.push(format!("host port {p}"));
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("not loaded: {}", missing.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mes() -> Vec<(String, Vec<i64>)> {
        vec![("mes".to_string(), vec![8495])]
    }

    #[test]
    fn the_mes_anchor_is_this_text() {
        let t = render(&DEFAULT_NET, &mes());
        let v6: Vec<String> = (100..=131).map(|i| format!("bridge{i}")).collect();
        let v6 = v6.join(" ");
        let want = format!(
            "# com.apple/250.co.boldos.vmnet: written by bold-helperd from the app receipts. Do not edit by hand.
# guest net 192.168.64.0/24, gateway 192.168.64.1, host ports 8495, apps mes
table <boldos_vm_deny> const {{ 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 100.64.0.0/10 169.254.0.0/16 127.0.0.0/8 0.0.0.0/8 224.0.0.0/4 240.0.0.0/4 }}
# The host may open connections to the guests; their replies match this state.
pass out quick inet proto tcp from any to 192.168.64.0/24 keep state
# DHCP and DNS on the gateway only.
pass in quick inet proto udp from any port 68 to {{ 255.255.255.255 192.168.64.1 }} port 67 keep state
pass in quick inet proto {{ tcp udp }} from 192.168.64.0/24 to 192.168.64.1 port 53 keep state
# The host ports the apps ask for, on the gateway address.
pass in quick inet proto tcp from 192.168.64.0/24 to 192.168.64.1 port = 8495 keep state
# Nothing else on the host, the LAN, link-local, multicast or the tailnet; the internet passes.
block return in quick inet from 192.168.64.0/24 to <boldos_vm_deny>
pass in quick inet from 192.168.64.0/24 to any keep state
# No guest IPv6 on vmnet's bridges, but neighbour discovery.
pass in quick on {{ {v6} }} inet6 proto icmp6 all icmp6-type {{ routersol neighbrsol neighbradv }}
block return in quick on {{ {v6} }} inet6 all
"
        );
        assert_eq!(t, want);
    }

    #[test]
    fn the_order_holds_the_isolation() {
        let t = render(&DEFAULT_NET, &mes());
        let at = |needle: &str| {
            t.find(needle)
                .unwrap_or_else(|| panic!("{needle} not in {t}"))
        };
        // Every pass to the gateway comes before the deny block (pf takes the first quick match), and the internet
        // pass comes after it: a guest reaches the host only where a rule above the block says so.
        let deny = at("block return in quick inet from 192.168.64.0/24 to <boldos_vm_deny>");
        assert!(at("port 53 keep state") < deny);
        assert!(at("port = 8495 keep state") < deny);
        assert!(deny < at("pass in quick inet from 192.168.64.0/24 to any keep state"));
        // The deny table covers the LAN, the tailnet, link-local and the gateway itself.
        for r in [
            "192.168.0.0/16",
            "10.0.0.0/8",
            "172.16.0.0/12",
            "100.64.0.0/10",
            "169.254.0.0/16",
        ] {
            assert!(t.contains(r), "{r}");
        }
        // No pf `self`: it would freeze the addresses that exist at load time.
        assert!(!t.contains(" self"), "{t}");
    }

    #[test]
    fn host_ports_are_the_union_and_only_what_was_asked() {
        let none = render(&DEFAULT_NET, &[("mes".into(), vec![])]);
        assert!(!none.contains("port = "), "negative control: {none}");
        assert!(none.contains("host ports none"));
        let two = render(
            &DEFAULT_NET,
            &[("zed".into(), vec![9000, 8495]), ("mes".into(), vec![8495])],
        );
        assert_eq!(two.matches("port = 8495 ").count(), 1, "{two}");
        assert!(two.find("port = 8495 ").unwrap() < two.find("port = 9000 ").unwrap());
        assert!(two.contains("apps mes zed"));
        assert!(
            !two.contains("port = 22 "),
            "sshd is never opened unless asked"
        );
    }

    #[test]
    fn the_guest_net_comes_from_vmnet_or_the_default() {
        assert_eq!(guest_net(None, None), Ok(DEFAULT_NET));
        let n = guest_net(Some("10.77.5.1"), Some("255.255.255.0")).unwrap();
        assert_eq!(
            (n.net(), n.gw()),
            ("10.77.5.0/24".into(), "10.77.5.1".into())
        );
        let t = render(&n, &mes());
        assert!(t.contains("from 10.77.5.0/24 to 10.77.5.1 port = 8495 "));
        assert!(!t.contains("192.168.64."), "negative control: {t}");
        for (a, m) in [
            ("192.168.64.1", "255.255.0.0"),
            ("192.168.64.0", "255.255.255.0"),
            ("192.168.64", "255.255.255.0"),
            ("x", "255.255.255.0"),
        ] {
            assert!(guest_net(Some(a), Some(m)).is_err(), "{a} {m}");
        }
    }

    #[test]
    fn loaded_rules_are_read_from_pfctl_s_rules() {
        // pfctl's own form: `port = N`, the flags it adds, no comments, no table body.
        let sr = "pass in quick inet proto tcp from 192.168.64.0/24 to 192.168.64.1 port = 8495 flags S/SA keep state\n\
                  block return in quick inet from 192.168.64.0/24 to <boldos_vm_deny>\n";
        assert_eq!(loaded_ok(sr, &DEFAULT_NET, &[8495]), Ok(()));
        // The text we write reads the same way (the fake pfctl prints it back).
        assert_eq!(
            loaded_ok(&render(&DEFAULT_NET, &mes()), &DEFAULT_NET, &[8495]),
            Ok(())
        );
        let e = loaded_ok(sr, &DEFAULT_NET, &[8495, 9000]).unwrap_err();
        assert!(e.contains("host port 9000") && !e.contains("8495"), "{e}");
        assert!(loaded_ok("", &DEFAULT_NET, &[])
            .unwrap_err()
            .contains("the deny block"));
    }
}
