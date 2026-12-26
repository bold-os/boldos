//! `localhost` gives `::1` first on macOS. So the dashboard holds its port there too: another program that took it would
//! answer in the dashboard's name, and could ask for the approval passphrase.

use bold_web::{Config, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};

fn start(name: &str, port: u16) -> Result<Server, String> {
    let root = std::env::temp_dir().join(format!("bw-{name}-{}", std::process::id()));
    std::fs::create_dir_all(root.join("links")).unwrap();
    Server::start(Config {
        port,
        socket: root.join("none.sock"),
        dir: root.join("web"),
        links: root.join("links"),
        hosts: vec![],
        max_conns: 8,
    })
}

fn page(ip: IpAddr, port: u16) -> String {
    let mut c = TcpStream::connect((ip, port)).unwrap();
    write!(c, "GET / HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n").unwrap();
    let mut text = String::new();
    let _ = c.read_to_string(&mut text);
    text
}

#[test]
fn no_other_program_can_take_the_port_on_either_loopback_address() {
    let web = start("both", 0).unwrap();
    let port = web.port();
    for ip in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        assert!(page(ip, port).contains("BoldOS"), "{ip}: the real page");
        let taken = TcpListener::bind((ip, port)).map(|_| ()).unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AddrInUse, "{ip}");
    }
    web.stop();
}

#[test]
fn a_port_that_is_taken_on_the_second_address_does_not_stop_the_dashboard() {
    let other = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = other.local_addr().unwrap().port();
    let web = start("taken", port).unwrap();
    assert!(page(IpAddr::V4(Ipv4Addr::LOCALHOST), port).contains("BoldOS"));
    drop(other);
    web.stop();
}
