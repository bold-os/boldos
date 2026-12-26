//! bold-web under fuzz: the strict HTTP reader on any bytes, and a live dashboard on a real TCP port fed raw
//! request bytes (headers, cookies, paths, bodies, smuggling shapes), with a valid session so `/api/call`
//! bodies reach the verb check. helperd is absent (its socket does not exist), so a call answers 502.

use bold_fuzz::{label_of, mutate, mutate_json, text, Fuzz, Rng};
use bold_proto::json;
use bold_web::http::{self, check_target, read_request, BODY_MAX};
use bold_web::{session, Config, Server};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

/// The oracle for a target the reader accepted: a rooted path that cannot climb or be decoded into anything else.
fn target_safe(p: &str) -> bool {
    p.starts_with('/')
        && p.len() <= http::TARGET_MAX
        && p.bytes().all(|c| (0x21..=0x7e).contains(&c))
        && !p.contains(['?', '#', '%', '\\'])
        && !p.contains("//")
        && p.split('/').all(|seg| seg != ".." && seg != ".")
}

fn http_seeds(host: &str, token: &str) -> Vec<Vec<u8>> {
    let call = |body: &str| {
        format!(
            "POST /api/call HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    vec![
        format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
        format!("GET /help/start.md HTTP/1.1\r\nHost: {host}\r\nCookie: a=b; c=d\r\n\r\n").into_bytes(),
        format!("GET /help/../../etc/passwd HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
        format!("POST /api/claim HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{{\"token\":\"abc\"}}").into_bytes(),
        call(r#"{"verb":"app","args":{"app":"ollama"}}"#),
        call(r#"{"verb":"status","args":{}}"#),
        call(r#"{"verb":"logs","args":{"row":"demo","limit":5}}"#),
        call(r#"{"verb":"setup.apply","args":{"preset":"server","filevault":"keep"},"plan":"p_1","passphrase":"x"}"#),
        format!("POST /api/call HTTP/1.1\r\nHost: {host}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").into_bytes(),
    ]
}

/// Contract: no panic on any bytes; an accepted request has GET or POST, a safe target, lowercase token header
/// names, values with no CR, LF or NUL, exactly one Host, no Transfer-Encoding, and a body of exactly its
/// Content-Length (at most `BODY_MAX`).
#[test]
fn http_reader() {
    Fuzz::new("http_reader")
        .seeds(http_seeds("127.0.0.1:8480", "t"))
        .max_len(100_000)
        .run(
            |b| match read_request(&mut std::io::Cursor::new(b.to_vec())) {
                Err(r) => Ok(format!("{} {}", r.status, r.why)),
                Ok(None) => Ok("empty".into()),
                Ok(Some(req)) => {
                    if req.method != "GET" && req.method != "POST" {
                        return Err(format!("method {:?}", req.method));
                    }
                    if !target_safe(&req.path) || check_target(&req.path).is_err() {
                        return Err(format!("target {:?}", req.path));
                    }
                    for (k, v) in &req.headers {
                        if k.is_empty()
                            || k.bytes()
                                .any(|c| c.is_ascii_uppercase() || c <= b' ' || c == b':')
                        {
                            return Err(format!("header name {k:?}"));
                        }
                        if v.contains(['\r', '\n', '\0']) {
                            return Err(format!("header value {v:?}"));
                        }
                    }
                    let hosts = req.headers.iter().filter(|(k, _)| k == "host").count();
                    if hosts != 1 || req.header("transfer-encoding").is_some() {
                        return Err("host count or transfer-encoding".into());
                    }
                    let cl = req
                        .header("content-length")
                        .map_or(0, |v| v.parse::<usize>().unwrap_or(usize::MAX));
                    if req.body.len() != cl || req.body.len() > BODY_MAX {
                        return Err(format!("body {} for content-length {cl}", req.body.len()));
                    }
                    Ok(format!("{} ok", req.method))
                }
            },
        );
}

/// One request over TCP; the status code of the answer, or 0 when the server closed without one.
fn send(port: u16, b: &[u8]) -> Result<u16, String> {
    // A long run uses up the client's ephemeral ports (TIME_WAIT): that is the harness, not the server, so wait
    // for a port and try again.
    let mut tries = 0;
    let mut c = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(c) => break c,
            Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable && tries < 300 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("connect: {e}")),
        }
    };
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _ = c.write_all(b);
    let _ = c.shutdown(std::net::Shutdown::Write);
    let mut out = Vec::new();
    match c.read_to_end(&mut out) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => return Err(format!("read: {e}")),
    }
    if out.is_empty() {
        return Ok(0);
    }
    let head = String::from_utf8_lossy(&out[..out.len().min(64)]).into_owned();
    let code = head
        .strip_prefix("HTTP/1.1 ")
        .and_then(|t| t.get(..3))
        .and_then(|t| t.parse::<u16>().ok())
        .ok_or_else(|| format!("answer is not HTTP/1.1: {head:?}"))?;
    if !out.windows(4).any(|w| w == b"\r\n\r\n") {
        return Err("answer has no end of head".into());
    }
    Ok(code)
}

/// Contract: the live dashboard answers every request with an HTTP/1.1 status (or closes an empty one), never
/// 200 for a path outside its fixed routes, never leaks a connection slot (a plain GET still gets 200 after every
/// case, with only 4 slots), and never serves a file from disk.
#[test]
fn live_dashboard() {
    let root = std::env::temp_dir().join(format!("bfw{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("links")).unwrap();
    let cfg = Config {
        port: 0,
        socket: root.join("no-helperd.sock"),
        dir: root.join("web"),
        links: root.join("links"),
        hosts: vec![],
        max_conns: 4,
    };
    let server = Server::start(cfg).unwrap();
    let port = server.port();
    let store = session::Store::open(&root.join("web"), &root.join("links")).unwrap();
    let token = store.new_session(bold_proto::time::now_ms()).unwrap();
    let host = format!("127.0.0.1:{port}");
    let plain = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes();
    let n = std::sync::atomic::AtomicU64::new(0);
    let seeds = Arc::new(http_seeds(&host, &token));
    let p2 = plain.clone();
    // One TCP connection per case: past about 16000 the client runs out of ephemeral ports on loopback
    // (TIME_WAIT), which is the harness, not the server. A long run caps this target there.
    Fuzz::new("live_dashboard")
        .max_cases(12_000)
        .seeds(seeds.iter().cloned())
        .budget(Duration::from_secs(30))
        .generator(move |rng: &mut Rng, corpus: &[Vec<u8>]| {
            let seed = rng.pick(corpus).clone();
            // Half the time keep the head and mutate the JSON body (fixing Content-Length), else bytes.
            if let Some(at) = seed.windows(4).position(|w| w == b"\r\n\r\n") {
                let body = &seed[at + 4..];
                if let Some(v) = std::str::from_utf8(body)
                    .ok()
                    .and_then(|t| json::parse(t).ok())
                {
                    if rng.one_in(2) {
                        let nb = text(&mutate_json(rng, &v));
                        let head = String::from_utf8_lossy(&seed[..at]).into_owned();
                        let head: Vec<&str> = head
                            .split("\r\n")
                            .filter(|l| !l.to_ascii_lowercase().starts_with("content-length"))
                            .collect();
                        let mut out = head.join("\r\n").into_bytes();
                        out.extend_from_slice(
                            format!("\r\nContent-Length: {}\r\n\r\n", nb.len()).as_bytes(),
                        );
                        out.extend_from_slice(&nb);
                        return out;
                    }
                }
            }
            mutate(rng, &seed, corpus, 80_000)
        })
        .run(move |b| {
            let code = send(port, b)?;
            let parsed = read_request(&mut std::io::Cursor::new(b.to_vec()));
            if code == 200 {
                let Ok(Some(req)) = &parsed else {
                    return Err("200 for a request the reader refuses".into());
                };
                let fixed = [
                    "/",
                    "/index.html",
                    "/app.js",
                    "/style.css",
                    "/favicon.svg",
                    "/apple-touch-icon.png",
                    "/llms.txt",
                ];
                let api = ["/api/claim", "/api/login", "/api/logout", "/api/call"];
                if !fixed.contains(&req.path.as_str())
                    && !req.path.starts_with("/help/")
                    && !api.contains(&req.path.as_str())
                {
                    return Err(format!("200 for {:?}", req.path));
                }
                if let Some(name) = req.path.strip_prefix("/help/") {
                    let base = name.strip_suffix(".md").unwrap_or(name);
                    if bold_web::assets::help(base).is_none() {
                        return Err(format!("200 for an unknown help page {name:?}"));
                    }
                }
            }
            if n.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .is_multiple_of(10)
            {
                let c = send(port, &p2)?;
                if c != 200 {
                    return Err(format!(
                        "a plain GET / answers {c} after the case (a leaked slot or a dead server)"
                    ));
                }
            }
            Ok(format!(
                "{code} {}",
                label_of(&format!("{:?}", parsed.err().map(|r| r.why)))
            ))
        });
    assert_eq!(send(port, &plain), Ok(200));
    server.stop();
    let _ = std::fs::remove_dir_all(&root);
}
