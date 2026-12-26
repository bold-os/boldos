//! A daemon whose stderr cannot be written still answers. The real binary runs with stderr on a pipe whose read
//! end is closed (every write fails with EPIPE; portable, unlike /dev/full), and a request that gets a 4xx must
//! still receive its response. On 2026-12-11 `eprintln!` panicked on such a write, before the response was
//! written, and bold-web returned nothing for every status of 400 or more.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};

#[test]
fn a_4xx_is_answered_when_stderr_cannot_be_written() {
    let dir = std::env::temp_dir().join(format!("bwsg{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader); // the read end is gone: a write to `writer` fails with a broken pipe
    let mut child = Command::new(env!("CARGO_BIN_EXE_bold-web"))
        .args(["--port", "0", "--socket"])
        .arg(dir.join("none.sock"))
        .arg("--dir")
        .arg(dir.join("web"))
        .arg("--links")
        .arg(dir.join("links"))
        .stdout(Stdio::piped())
        .stderr(writer)
        .spawn()
        .unwrap();

    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let port: u16 = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no port in {line:?}"));

    // A Host that is not allowed: refused with a 4xx, which the daemon logs.
    let mut ok = true;
    let mut got = String::new();
    for _ in 0..3 {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
            .unwrap();
        got.clear();
        let _ = c.read_to_string(&mut got);
        ok &= got.starts_with("HTTP/1.1 4");
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ok, "the refusal got no response; read {got:?}");
}
