//! The Host-header allowlist (DNS rebinding) and the Origin check on every mutation. Pure.
//!
//! Allowed hosts: `127.0.0.1:<port>` and `localhost:<port>`, plus any name given with `--host` (later the
//! MagicDNS name that `tailscale serve` forwards; it arrives over HTTPS, so its origin is `https://<name>`).
//! A `POST` must carry an `Origin` that is the scheme plus the same allowed host the request named.

#[derive(Clone, Debug)]
pub struct Hosts {
    loopback: Vec<String>,
    extra: Vec<String>,
}

impl Hosts {
    pub fn new(port: u16, extra: &[String]) -> Hosts {
        Hosts {
            loopback: vec![format!("127.0.0.1:{port}"), format!("localhost:{port}")],
            extra: extra.iter().map(|h| h.to_ascii_lowercase()).collect(),
        }
    }

    /// The Host header names this dashboard.
    pub fn host_ok(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        self.loopback.contains(&h) || self.extra.contains(&h)
    }

    /// The Origin of a mutation: present, and exactly the origin of the allowed host the request named.
    pub fn origin_ok(&self, host: &str, origin: Option<&str>) -> bool {
        let h = host.to_ascii_lowercase();
        let want = if self.loopback.contains(&h) {
            format!("http://{h}")
        } else if self.extra.contains(&h) {
            format!("https://{h}")
        } else {
            return false;
        };
        origin.is_some_and(|o| o.eq_ignore_ascii_case(&want))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_origins() {
        let h = Hosts::new(8480, &["lab.tail1234.ts.net".to_string()]);
        assert!(h.host_ok("localhost:8480") && h.host_ok("127.0.0.1:8480"));
        assert!(h.host_ok("LAB.tail1234.ts.net"));
        // DNS rebinding: an attacker's name that resolves to 127.0.0.1, another port, a bare name.
        for bad in [
            "evil.example:8480",
            "localhost:8481",
            "localhost",
            "127.0.0.1",
            "",
        ] {
            assert!(!h.host_ok(bad), "{bad}");
        }
        assert!(h.origin_ok("localhost:8480", Some("http://localhost:8480")));
        assert!(h.origin_ok("lab.tail1234.ts.net", Some("https://lab.tail1234.ts.net")));
        for (host, origin) in [
            ("localhost:8480", None),
            ("localhost:8480", Some("null")),
            ("localhost:8480", Some("http://127.0.0.1:8480")),
            ("localhost:8480", Some("http://evil.example")),
            ("localhost:8480", Some("https://localhost:8480")),
            ("lab.tail1234.ts.net", Some("http://lab.tail1234.ts.net")),
            ("evil.example", Some("http://evil.example")),
        ] {
            assert!(!h.origin_ok(host, origin), "{host} {origin:?}");
        }
    }
}
