//! `boldos net run [--once]` (`docs/parts/net.md`): the row `net` of the root supervisor tree (`modules/net`). Every two
//! minutes it asks whether this Mac is online. It writes down a lost network, and, when the Mac's own link is broken, the
//! repair it would do: a new DHCP lease first, then Wi-Fi off and on. It does no repair: no command here changes anything.
//! `look` reads the Mac, `step` decides (pure).

use crate::{child, dirs};
use bold_proto::json::{self, arr, n, obj, s, Value};
use bold_proto::{exec, fsx, paths};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

const TICK_S: u64 = 120;
/// Looks in a row that find the same fault before it is written down or a repair is due.
const FAILS: u32 = 3;
/// The wait after the first repair of an outage. It doubles with each one more, up to 64 minutes.
const WAIT_S: i64 = 240;
const HOUR: i64 = 3600;
const PER_HOUR: usize = 3;
const PER_DAY: usize = 8;
/// The entries that `status.json` keeps; helperd says each one in the timeline (`net_events.rs`).
const KEEP: usize = 20;
/// macOS asks this page itself, for its own check of a Wi-Fi network.
const PAGE: &str = "http://captive.apple.com/hotspot-detect.html";
/// Asked only when the page does not answer: Cloudflare's and Quad9's DNS servers, by number, so they need no DNS.
const TARGETS: [&str; 2] = ["1.1.1.1:443", "9.9.9.9:443"];
const NETSETUP: &str = "/usr/sbin/networksetup";

/// What one look found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    Online,
    /// The internet answers by number, and names or web pages do not.
    NoDns,
    /// A sign-in page answers in place of the internet.
    Portal,
    /// The router answers and the internet does not.
    NoInternet,
    /// Nothing for BoldOS to judge: no cable and Wi-Fi off, a VPN's route, a portable MacBook.
    Excused,
    /// No address, no router, or a router that does not answer.
    Link {
        wifi: bool,
        dhcp: bool,
    },
}

impl Seen {
    fn word(self) -> &'static str {
        match self {
            Seen::Online => "online",
            Seen::NoDns => "no-dns",
            Seen::Portal => "portal",
            Seen::NoInternet => "no-internet",
            Seen::Excused => "not-judged",
            Seen::Link { .. } => "link-down",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
    Renew,
    WifiCycle,
}

// ── the decision (pure) ───────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
struct Memory {
    last: i64,
    word: &'static str,
    count: u32,
    /// The state last written down. Empty is `online`.
    said: &'static str,
    /// Repairs of this outage.
    tries: u32,
    /// When a repair ran, the last day.
    repairs: Vec<i64>,
}

/// One look at `now`: the new memory, whether to write the state down, and the repair to do.
fn step(seen: Seen, m: &Memory, now: i64) -> (Memory, bool, Option<Repair>) {
    let mut m = m.clone();
    let word = seen.word();
    // A long gap: the Mac slept, or the clock was set. A network needs some time after a wake, so it counts from one.
    let gap = !(0..=2 * TICK_S as i64).contains(&(now - m.last));
    m.count = if gap || word != m.word {
        1
    } else {
        m.count.saturating_add(1)
    };
    (m.last, m.word) = (now, word);
    m.repairs
        .retain(|t| (now - 24 * HOUR + 1..=now).contains(t));
    let said = if m.said.is_empty() { "online" } else { m.said };
    let say = word != said && (seen == Seen::Online || (seen != Seen::Excused && m.count >= FAILS));
    if say {
        m.said = word;
    }
    let Seen::Link { wifi, dhcp } = seen else {
        if seen != Seen::Excused {
            m.tries = 0;
        }
        return (m, say, None);
    };
    let wait = WAIT_S << m.tries.saturating_sub(1).min(4);
    let early = m.tries > 0 && m.repairs.last().is_some_and(|t| now - t < wait);
    let this_hour = m.repairs.iter().filter(|t| **t > now - HOUR).count();
    if m.count < FAILS || early || this_hour >= PER_HOUR || m.repairs.len() >= PER_DAY {
        return (m, say, None);
    }
    let repair = match (m.tries, dhcp, wifi) {
        (0, true, _) | (_, true, false) => Repair::Renew,
        (_, _, true) => Repair::WifiCycle,
        _ => return (m, say, None),
    };
    m.tries += 1;
    m.repairs.push(now);
    (m, say, Some(repair))
}

// ── the look ──────────────────────────────────────────────────────────────────────────────────────

trait Io {
    /// The output of a command that exited 0.
    fn cmd(&mut self, argv: &[&str]) -> Option<String>;
    /// Does one of `TARGETS` take a connection?
    fn tcp(&mut self) -> bool;
}

struct Look {
    seen: Seen,
    dev: String,
    why: String,
}

/// The value of a `name: value` line.
fn field<'a>(text: &'a str, name: &str) -> &'a str {
    text.lines()
        .filter_map(|l| l.trim().split_once(": "))
        .find(|(k, _)| *k == name)
        .map_or("", |(_, v)| v.trim())
}

/// (service name, is Wi-Fi, device) of each enabled Wi-Fi or Ethernet service, in the owner's order, from
/// `networksetup -listnetworkserviceorder`: `(1) Wi-Fi`, then `(Hardware Port: Wi-Fi, Device: en0)`.
fn services(list: &str) -> Vec<(String, bool, String)> {
    let mut name = "";
    let mut found = Vec::new();
    for line in list.lines() {
        if let Some(hw) = line.strip_prefix("(Hardware Port: ") {
            let Some((port, dev)) = hw.trim_end_matches(')').split_once(", Device: ") else {
                continue;
            };
            if !name.is_empty() && dev.starts_with("en") {
                found.push((name.to_string(), port == "Wi-Fi", dev.to_string()));
            }
        } else if let Some((nr, rest)) = line.strip_prefix('(').and_then(|l| l.split_once(") ")) {
            name = if nr == "*" { "" } else { rest }; // (*): the owner turned the service off
        }
    }
    found
}

fn wifi_power(io: &mut dyn Io, dev: &str) -> bool {
    io.cmd(&[NETSETUP, "-getairportpower", dev])
        .is_some_and(|t| t.contains("): On"))
}

/// Does the router answer? Some routers drop pings, so an answer to ARP counts too.
fn router_answers(io: &mut dyn Io, ip: &str) -> bool {
    io.cmd(&["/sbin/ping", "-n", "-q", "-c", "3", "-t", "4", ip])
        .is_some()
        || io
            .cmd(&["/usr/sbin/arp", "-n", ip])
            .is_some_and(|t| t.contains(" at ") && !t.contains("incomplete"))
}

/// One look at the Mac. The healthy one is one web request. It changes nothing.
fn look(io: &mut dyn Io, stationary: bool) -> Look {
    let found = |seen, dev: &str, why: &str| Look {
        seen,
        dev: dev.to_string(),
        why: why.to_string(),
    };
    let page = [
        "/usr/bin/curl",
        "-q",
        "-s",
        "--noproxy",
        "*",
        "--max-time",
        "8",
        PAGE,
    ];
    match io.cmd(&page) {
        Some(t) if t.contains("Success") => return found(Seen::Online, "", "the internet answers"),
        Some(_) => return found(Seen::Portal, "", "a sign-in page of the network answers"),
        None if io.tcp() => {
            let why = "the internet answers by number; names or web pages do not";
            return found(Seen::NoDns, "", why);
        }
        None => {}
    }
    let batt = io.cmd(&["/usr/bin/pmset", "-g", "batt"]);
    if !stationary && batt.is_some_and(|t| t.contains("InternalBattery")) {
        let why = "a portable MacBook (boldos prefs set laptop.use stationary)";
        return found(Seen::Excused, "", why);
    }
    let list = io.cmd(&[NETSETUP, "-listnetworkserviceorder"]);
    let list = services(&list.unwrap_or_default());
    let route = io.cmd(&["/sbin/route", "-n", "get", "default"]);
    let route = route.unwrap_or_default();
    let (router, on) = (field(&route, "gateway"), field(&route, "interface"));
    let link_up = |io: &mut dyn Io, dev: &str| {
        io.cmd(&["/sbin/ifconfig", dev])
            .is_some_and(|t| t.contains("status: active"))
    };
    let used = if on.is_empty() {
        list.iter().find(|(_, wifi, dev)| {
            if *wifi {
                wifi_power(io, dev)
            } else {
                link_up(io, dev)
            }
        })
    } else {
        list.iter().find(|(_, _, dev)| dev == on)
    };
    let Some((name, wifi, dev)) = used else {
        let why = if on.is_empty() {
            "no cable is in, and Wi-Fi is off".to_string()
        } else {
            format!("the default route is on {on}, not on Wi-Fi or Ethernet (a VPN?)")
        };
        return found(Seen::Excused, on, &why);
    };
    if !on.is_empty() && router_answers(io, router) {
        let why = format!("{name} ({dev}): the router answers, the internet does not");
        return found(Seen::NoInternet, dev, &why);
    }
    let up = link_up(io, dev);
    if !up {
        // `Preferred networks on en0:`, then one line for each network.
        let known = io.cmd(&[NETSETUP, "-listpreferredwirelessnetworks", dev]);
        if known.is_none_or(|t| t.lines().count() < 2) {
            let why = format!("{name} ({dev}) is on, but it knows no network to join");
            return found(Seen::Excused, dev, &why);
        }
    }
    let info = io.cmd(&[NETSETUP, "-getinfo", name]);
    let dhcp = up && info.is_some_and(|t| t.starts_with("DHCP Configuration"));
    let what = match (up, on.is_empty()) {
        (false, _) => "it has joined no network",
        (true, true) => "it has no router (no address, or no answer from DHCP)",
        (true, false) => "the router does not answer",
    };
    let why = format!("{name} ({dev}): {what}");
    found(Seen::Link { wifi: *wifi, dhcp }, dev, &why)
}

// ── the loop ──────────────────────────────────────────────────────────────────────────────────────

/// What a pass keeps. The limits start again with the program: a repair that is only written down does no harm.
#[derive(Default)]
struct State {
    mem: Memory,
    entries: Vec<Value>,
}

impl State {
    /// `ts` (ms) names the entry for helperd, so no two are the same.
    fn note(&mut self, now: i64, kind: &str, text: &str) {
        let last = self.entries.last().and_then(|e| e.num_of("ts"));
        let ts = (now as f64 * 1000.0).max(last.unwrap_or(0.0) + 1.0);
        let e = obj(vec![("ts", n(ts)), ("kind", s(kind)), ("text", s(text))]);
        self.entries.push(e);
        let extra = self.entries.len().saturating_sub(KEEP);
        self.entries.drain(..extra);
    }

    fn write(&self, dir: &Path, now: i64, state: &str, why: &str) {
        let repairs = self.mem.repairs.iter().map(|t| n(*t as f64)).collect();
        let v = obj(vec![
            ("v", n(1)),
            ("ts", n(now as f64)),
            ("state", s(state)),
            ("why", s(why)),
            ("repairs", arr(repairs)),
            ("entries", arr(self.entries.clone())),
        ]);
        let text = json::to_string(&v);
        let _ = fsx::write_atomic(&dir.join("status.json"), text.as_bytes(), 0o644, false);
    }
}

/// One pass with `net.repair dry`.
fn pass(io: &mut dyn Io, st: &mut State, dir: &Path, stationary: bool, now: i64) {
    let seen = look(io, stationary);
    let (mem, say, repair) = step(seen.seen, &st.mem, now);
    st.mem = mem;
    let word = seen.seen.word();
    if say {
        st.note(now, "state", &format!("{word}: {}", seen.why));
    }
    if let Some(what) = repair {
        let act = match what {
            Repair::Renew => format!("ask for a new DHCP lease on {}", seen.dev),
            Repair::WifiCycle => format!("turn Wi-Fi off and on ({})", seen.dev),
        };
        st.note(now, "repair", &format!("dry: would {act}. {}", seen.why));
    }
    st.write(dir, now, word, &seen.why);
}

struct RealIo;

impl Io for RealIo {
    fn cmd(&mut self, argv: &[&str]) -> Option<String> {
        let (program, rest) = argv.split_first()?;
        let mut c = Command::new(program);
        c.args(rest);
        let o = exec::run(c, Duration::from_secs(15), exec::Opts::default());
        o.whole().then_some(o.stdout)
    }
    fn tcp(&mut self) -> bool {
        let limit = Duration::from_secs(3);
        TARGETS
            .iter()
            .filter_map(|t| t.parse().ok())
            .any(|t| std::net::TcpStream::connect_timeout(&t, limit).is_ok())
    }
}

/// Is `net.repair` `dry`, and `laptop.use` `stationary`? Read at each pass. Not set or not readable is no.
fn settings() -> (bool, bool) {
    let text = std::fs::read_to_string(Path::new(paths::STATE).join("decisions.json"));
    let v = json::parse(&text.unwrap_or_default()).unwrap_or(Value::Null);
    let is = |id: &str, want: &str| {
        let own = v.get("prefs").and_then(|p| p.str_of(id));
        own.as_deref() == Some(want)
    };
    (is("net.repair", "dry"), is("laptop.use", "stationary"))
}

/// `net run`: the loop, as root. `--once`: one look, printed; it writes nothing.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.iter().any(|a| a == "--once") {
        let l = look(&mut RealIo, settings().1);
        let _ = writeln!(out, "{}: {}", l.seen.word(), l.why);
        return 0;
    }
    let mut fail = |code, m: &str| {
        let _ = writeln!(err, "boldos: {m}");
        code
    };
    if !nix::unistd::getuid().is_root() {
        let m = "net run needs root (the root supervisor tree runs it); try --once";
        return fail(77, m);
    }
    let Some(dir) = dirs::module("BOLD_NET_DIR", Some(paths::ROOT_DATA), "net") else {
        return fail(70, "HOME is not set");
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return fail(70, &format!("cannot make {}: {e}", dir.display()));
    }
    let Some(stops) = child::catch_stops() else {
        return fail(70, "cannot catch the stop signals; not starting");
    };
    let mut st = State::default();
    loop {
        let (dry, stationary) = settings();
        if dry {
            let now = bold_proto::time::now_s() as i64;
            pass(&mut RealIo, &mut st, &dir, stationary, now);
        }
        match stops.recv_timeout(Duration::from_secs(TICK_S)) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const T: i64 = 1_800_000_000;
    const TICK: i64 = TICK_S as i64;
    const WIFI: Seen = Seen::Link {
        wifi: true,
        dhcp: true,
    };

    /// Looks one tick apart: the minute and the kind of each repair, and how often the state was written down.
    fn play(looks: &[Seen]) -> (Vec<(i64, Repair)>, usize) {
        let (mut m, mut done, mut said) = (Memory::default(), Vec::new(), 0);
        for (i, seen) in looks.iter().enumerate() {
            let at = i as i64 * TICK;
            let (next, say, fix) = step(*seen, &m, T + at);
            m = next;
            said += usize::from(say);
            done.extend(fix.map(|r| (at / 60, r)));
        }
        (done, said)
    }

    #[test]
    fn a_broken_link_is_repaired_one_step_at_a_time_and_within_the_limits() {
        use Repair::{Renew, WifiCycle};
        let link = |wifi, dhcp| Seen::Link { wifi, dhcp };
        let first = |seen, looks| play(&vec![seen; looks]).0;
        assert_eq!(first(WIFI, 2), [], "two failures are not enough");
        // Minute 4, then 4 and 8 minutes later; the third fills the hour.
        let hour = [(4, Renew), (8, WifiCycle), (16, WifiCycle)];
        assert_eq!(first(WIFI, 31), hour);
        // A whole day of the same outage.
        let (day, said) = play(&vec![WIFI; 700]);
        assert_eq!((day.len(), said), (PER_DAY, 1));
        // What the link has decides: a manual address is never renewed, and a cable is never cycled.
        assert_eq!(first(link(true, false), 3), [(4, WifiCycle)]);
        assert_eq!(first(link(false, true), 5), [(4, Renew), (8, Renew)]);
        assert_eq!(first(link(false, false), 60), []);
        // Only a broken link is repaired; the others are written down once.
        for (seen, said) in [
            (Seen::NoInternet, 1),
            (Seen::NoDns, 1),
            (Seen::Portal, 1),
            (Seen::Excused, 0),
            (Seen::Online, 0),
        ] {
            assert_eq!(play(&[seen; 60]), (vec![], said), "{seen:?}");
        }
        // One good look starts the count again, and an outage that was written down has its end written down.
        let blips = [WIFI, WIFI, Seen::Online, WIFI, WIFI, Seen::Online];
        assert_eq!(play(&blips), (vec![], 0));
        assert_eq!(play(&[WIFI, WIFI, WIFI, Seen::Online]).1, 2);
    }

    #[test]
    fn a_mac_that_slept_counts_from_one() {
        let two = (0..2).fold(Memory::default(), |m, i| step(WIFI, &m, T + i * TICK).0);
        assert!(step(WIFI, &two, T + 2 * TICK).2.is_some());
        assert_eq!(step(WIFI, &two, T + HOUR).2, None);
        assert_eq!(step(WIFI, &two, T - HOUR).2, None, "the clock went back");
    }

    /// A fake Mac: the output of each command by its words (the program's last path part first).
    #[derive(Default)]
    struct Fake {
        says: HashMap<&'static str, &'static str>,
        tcp: bool,
    }

    impl Io for Fake {
        fn cmd(&mut self, argv: &[&str]) -> Option<String> {
            let line = argv.join(" ");
            let line = line.rsplit_once("bin/").map_or("", |(_, l)| l);
            let hit = self.says.iter().find(|(k, _)| line.starts_with(**k));
            hit.map(|(_, v)| v.to_string())
        }
        fn tcp(&mut self) -> bool {
            self.tcp
        }
    }

    /// A Mac on Wi-Fi (en1) with an address and a router that does not answer; Ethernet has no cable; a service is off.
    fn mac(changes: &[(&'static str, &'static str)]) -> Fake {
        let mut f = Fake::default();
        f.says.extend([
            ("networksetup -listnetworkserviceorder", "An asterisk (*) denotes that a network service is disabled.\n(*) Old\n(Hardware Port: Ethernet Adapter, Device: en9)\n\n(1) Ethernet\n(Hardware Port: Ethernet, Device: en0)\n\n(2) Home Wi-Fi\n(Hardware Port: Wi-Fi, Device: en1)\n"),
            ("networksetup -getairportpower en1", "Wi-Fi Power (en1): On\n"),
            ("networksetup -listpreferred", "Preferred networks on en1:\n\tHome\n"),
            ("networksetup -getinfo Home Wi-Fi", "DHCP Configuration\nIP address: 10.0.0.2\n"),
            ("route -n get default", "   route to: default\n    gateway: 10.0.0.1\n  interface: en1\n"),
            ("ifconfig en0", "\tstatus: inactive\n"),
            ("ifconfig en1", "\tstatus: active\n"),
            ("arp -n 10.0.0.1", "? (10.0.0.1) at (incomplete) on en1 ifscope [ethernet]\n"),
        ]);
        for (k, v) in changes {
            f.says.remove(k);
            if *v != "FAILS" {
                f.says.insert(k, v);
            }
        }
        f
    }

    #[test]
    fn a_look_tells_a_broken_link_from_the_rest() {
        const PAGE_OK: (&str, &str) = ("curl", "<BODY>Success</BODY>");
        const NO_ROUTE: (&str, &str) = ("route -n get default", "FAILS");
        const OFF: (&str, &str) = (
            "networksetup -getairportpower en1",
            "Wi-Fi Power (en1): Off\n",
        );
        const NOT_JOINED: (&str, &str) = ("ifconfig en1", "\tstatus: inactive\n");
        let wifi = |dhcp| Seen::Link { wifi: true, dhcp };
        for (changes, seen) in [
            (&[][..], wifi(true)),
            (&[NO_ROUTE], wifi(true)),
            (
                &[("networksetup -getinfo Home Wi-Fi", "Manual Configuration\n")],
                wifi(false),
            ),
            (&[NO_ROUTE, NOT_JOINED], wifi(false)),
            (
                &[
                    NO_ROUTE,
                    NOT_JOINED,
                    (
                        "networksetup -listpreferred",
                        "Preferred networks on en1:\n",
                    ),
                ],
                Seen::Excused,
            ),
            (&[NO_ROUTE, OFF], Seen::Excused),
            (
                &[(
                    "route -n get default",
                    "    gateway: 100.64.0.1\n  interface: utun4\n",
                )],
                Seen::Excused,
            ),
            (&[("pmset", "-InternalBattery-0 80%")], Seen::Excused),
            (&[("ping", "")], Seen::NoInternet),
            (
                &[("arp -n 10.0.0.1", "? (10.0.0.1) at 1:2:3:4:5:6 on en1\n")],
                Seen::NoInternet,
            ),
            (&[PAGE_OK], Seen::Online),
            (&[("curl", "<a href=/login>")], Seen::Portal),
        ] {
            let l = look(&mut mac(changes), false);
            assert_eq!(l.seen, seen, "{changes:?}: {}", l.why);
        }
        let mut no_names = mac(&[]);
        no_names.tcp = true;
        assert_eq!(look(&mut no_names, false).seen, Seen::NoDns);
        let laptop = &mut mac(&[("pmset", "-InternalBattery-0 80%")]);
        assert_eq!(look(laptop, true).seen, wifi(true), "a MacBook that stays");
    }

    #[test]
    fn a_pass_writes_down_the_outage_and_the_repair_it_would_do() {
        let tmp = std::env::temp_dir().join(format!("bold-net-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut st = State::default();
        for i in 0..5 {
            pass(&mut mac(&[]), &mut st, &tmp, false, T + i * TICK);
        }
        let v = json::parse(&std::fs::read_to_string(tmp.join("status.json")).unwrap()).unwrap();
        assert_eq!(v.str_of("state").as_deref(), Some("link-down"));
        assert_eq!(v.items("repairs").count(), 2);
        let why = "Home Wi-Fi (en1): the router does not answer";
        let said: Vec<_> = v
            .items("entries")
            .filter_map(|e| e.str_of("text"))
            .collect();
        let want = [
            format!("link-down: {why}"),
            format!("dry: would ask for a new DHCP lease on en1. {why}"),
            format!("dry: would turn Wi-Fi off and on (en1). {why}"),
        ];
        assert_eq!(said, want);
        // Each entry has a time of its own: helperd says what is newer than the last one it said.
        let ts: Vec<_> = v.items("entries").filter_map(|e| e.num_of("ts")).collect();
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "{ts:?}");
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
