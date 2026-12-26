//! `bold-canary ollama [--host 127.0.0.1:11434] [--timeout <s>]`
//!
//! A supervisor `health` cmd probe (docs/history/architecture-v0.1.md section 7, item 1). It does one real 1-token
//! generation against the local Ollama, so it sees "green port, dead runner". Exit 0 = pass or skip,
//! exit 1 = fail. One short line on stdout says which and why: `pass: ...`, `skip: ...`, `fail: ...`.
//!
//! Rules:
//! - Loopback, or this Mac's own private LAN address (what `expose.lan` makes the app bind). Any other host is
//!   refused (exit 2). "Own" is proved by binding a socket to the address: the kernel refuses an address no
//!   interface has, so the canary can never be aimed at another machine.
//! - Use the model that is already loaded (`/api/ps`). Never evict it, never change its keep_alive.
//! - Else use the smallest installed model (`/api/tags`, by `size`) with `keep_alive: 0`, so the canary
//!   leaves nothing in memory. Ollama (server/sched.go, `processCompleted`) expires a runner at once
//!   when its request finishes with a session duration of 0 or less.
//! - No model installed: `/api/version` answers, and the probe skips with "no model installed". It is a skip, not a
//!   pass: no generation ran, so the runner is not proven. A skip is exit 0, so the supervisor never restarts a row
//!   for it; survival (`bold-helperd`, `survive.rs`) reads the `skip:` line and reports it apart from a pass.
//! - The model cannot generate (an embedding model: HTTP 400 "does not support generate"): a skip too.
//!
//! In flight. Ollama has no reliable "busy" field (source read on 2026-12-10: `main`, latest release v0.40.21).
//! In server/sched.go `refCount` counts running requests, but only `/api/ps` could show it, and `/api/ps`
//! (server/routes.go, `PsHandler`) returns only `expires_at`. The scheduler stops the idle timer when a request
//! starts and does not touch `expiresAt` until the request ends, so `expires_at` is stale while busy and cannot
//! tell busy from idle. The one real signal is HTTP 503 "server busy" (`ErrMaxQueue`, mapped in routes.go),
//! sent when the pending queue is full. We skip on 503. The rule that stays safe for the user: a generation
//! that is slow but running is a timeout, and a timeout is a failure, but the supervisor needs three
//! failures in a row before it restarts a row.

use bold_proto::http_client;
use bold_proto::json::{self, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

const DEFAULT_HOST: &str = "127.0.0.1:11434";
const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_RESPONSE: usize = 4 << 20;

#[derive(Debug, PartialEq)]
enum Outcome {
    Pass(String),
    Skip(String),
    Fail(String),
}

#[derive(Debug, PartialEq)]
struct Args {
    host: String,
    timeout: Duration,
}

fn parse_args(a: &[String]) -> Result<Args, String> {
    if a.first().map(String::as_str) != Some("ollama") {
        return Err("usage: bold-canary ollama [--host 127.0.0.1:11434] [--timeout <s>]".into());
    }
    let mut host = DEFAULT_HOST.to_string();
    let mut secs = DEFAULT_TIMEOUT_S;
    let mut i = 1;
    while i < a.len() {
        let v = a
            .get(i + 1)
            .ok_or_else(|| format!("{} needs a value", a[i]))?;
        match a[i].as_str() {
            "--host" => host = v.clone(),
            "--timeout" => {
                secs = v
                    .parse::<u64>()
                    .ok()
                    .filter(|s| *s > 0)
                    .ok_or("--timeout must be a whole number of seconds above 0")?
            }
            other => return Err(format!("unknown flag {other}")),
        }
        i += 2;
    }
    Ok(Args {
        host,
        timeout: Duration::from_secs(secs),
    })
}

/// Accept a literal 127.0.0.1 or ::1 with a port, or a private IPv4 address (10/8, 172.16/12, 192.168/16)
/// that this Mac owns. A name such as "localhost" is refused.
fn loopback_addr(host: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = host.parse().map_err(|_| {
        format!("host {host:?} is not an ip:port; only 127.0.0.1, ::1 and this Mac's LAN address are allowed")
    })?;
    if addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) || addr.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST)
    {
        return Ok(addr);
    }
    if let IpAddr::V4(ip) = addr.ip() {
        if ip.is_private() && std::net::TcpListener::bind((ip, 0)).is_ok() {
            return Ok(addr);
        }
    }
    Err(format!(
        "host {host} is not loopback or this Mac's own LAN address; only those are allowed"
    ))
}

// ── the probe ───────────────────────────────────────────────────────────────────────────────────

fn get_json(addr: SocketAddr, path: &str, deadline: Instant) -> Result<Value, String> {
    let (code, body) = http_client::request(addr, "GET", path, None, deadline, MAX_RESPONSE)
        .map_err(|e| format!("GET {path}: {e}"))?;
    if code != 200 {
        return Err(format!("GET {path}: http {code}"));
    }
    json::parse(&body).map_err(|e| format!("GET {path}: bad json: {e}"))
}

fn model_name(m: &Value) -> Option<String> {
    m.str_of("model").or_else(|| m.str_of("name"))
}

fn models_of(v: &Value) -> Vec<&Value> {
    v.get("models")
        .and_then(Value::as_arr)
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

/// The first loaded model, else the smallest installed one (by `size`; ties by name). The bool is "was loaded".
fn pick_model(ps: &Value, tags: &Value) -> Option<(String, bool)> {
    if let Some(n) = models_of(ps).into_iter().find_map(model_name) {
        return Some((n, true));
    }
    models_of(tags)
        .into_iter()
        .filter_map(|m| model_name(m).map(|n| (m.num_of("size").unwrap_or(f64::MAX), n)))
        .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, n)| (n, false))
}

/// `keep_alive` is sent only for a model that was not loaded: 0 unloads it when the request ends.
/// For a loaded model it is left out, so the user's own keep_alive stays as it is.
fn generate_body(model: &str, was_loaded: bool) -> String {
    let mut kv = vec![
        ("model", json::s(model)),
        ("prompt", json::s("hi")),
        ("stream", json::b(false)),
        ("options", json::obj(vec![("num_predict", json::n(1))])),
    ];
    if !was_loaded {
        kv.push(("keep_alive", json::n(0)));
    }
    json::to_string(&json::obj(kv))
}

fn judge_generate(code: u16, body: &str, model: &str, was_loaded: bool) -> Outcome {
    let how = if was_loaded {
        "loaded"
    } else {
        "unloaded after"
    };
    match code {
        503 => Outcome::Skip(format!("ollama is busy (http 503: {})", first_line(body))),
        // An embedding model, often the smallest one: Ollama answered, and there was nothing to generate with.
        400 if body.contains("does not support generate") => Outcome::Skip(format!(
            "{model} is not a generating model, no generation ran"
        )),
        200 => match json::parse(body) {
            Err(e) => Outcome::Fail(format!("generate answer is not json: {e}")),
            Ok(v) => {
                if let Some(e) = v.str_of("error") {
                    Outcome::Fail(format!("generate error: {e}"))
                } else if v.get("done").and_then(Value::as_bool) == Some(true)
                    && v.get("response").and_then(Value::as_str).is_some()
                {
                    Outcome::Pass(format!("1-token generation ok on {model} ({how})"))
                } else {
                    Outcome::Fail("generate answer has no done:true and response".into())
                }
            }
        },
        c => Outcome::Fail(format!("generate http {c}: {}", first_line(body))),
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(120).collect()
}

fn probe(addr: SocketAddr, timeout: Duration) -> Outcome {
    let deadline = Instant::now() + timeout;
    let ps = match get_json(addr, "/api/ps", deadline) {
        Ok(v) => v,
        Err(e) => return Outcome::Fail(e),
    };
    let tags = if models_of(&ps).iter().any(|m| model_name(m).is_some()) {
        Value::Null
    } else {
        match get_json(addr, "/api/tags", deadline) {
            Ok(v) => v,
            Err(e) => return Outcome::Fail(e),
        }
    };
    let Some((model, was_loaded)) = pick_model(&ps, &tags) else {
        return match get_json(addr, "/api/version", deadline) {
            Ok(v) => Outcome::Skip(format!(
                "no model installed, no generation ran (ollama {})",
                v.str_of("version").unwrap_or_default()
            )),
            Err(e) => Outcome::Fail(e),
        };
    };
    match http_client::request(
        addr,
        "POST",
        "/api/generate",
        Some(&generate_body(&model, was_loaded)),
        deadline,
        MAX_RESPONSE,
    ) {
        Ok((code, body)) => judge_generate(code, &body, &model, was_loaded),
        Err(e) => Outcome::Fail(format!("generate on {model}: {e}")),
    }
}

fn run(a: &[String]) -> (i32, String) {
    let args = match parse_args(a) {
        Ok(x) => x,
        Err(e) => return (2, format!("fail: {e}")),
    };
    let addr = match loopback_addr(&args.host) {
        Ok(x) => x,
        Err(e) => return (2, format!("fail: {e}")),
    };
    match probe(addr, args.timeout) {
        Outcome::Pass(m) => (0, format!("pass: {m}")),
        Outcome::Skip(m) => (0, format!("skip: {m}")),
        Outcome::Fail(m) => (1, format!("fail: {m}")),
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (code, line) = run(&a);
    bold_proto::outln!("{line}");
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// How the fake answers one path.
    #[derive(Clone)]
    enum Reply {
        Json(u16, &'static str),
        Chunked(&'static str),
        Hang,
    }

    /// A fake Ollama. It serves `routes` forever on a loopback port and records `METHOD path body` of each request.
    fn fake(routes: Vec<(&'static str, Reply)>) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let mut c = c.unwrap();
                let routes = routes.clone();
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let (path, line, body) = loop {
                        let n = c.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        let text = String::from_utf8_lossy(&buf);
                        if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                            let want: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("Content-Length: "))
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(0);
                            if rest.len() >= want {
                                let l1 = head.lines().next().unwrap().to_string();
                                let path = l1.split_whitespace().nth(1).unwrap().to_string();
                                break (path, l1, rest[..want].to_string());
                            }
                        }
                    };
                    let method = line.split_whitespace().next().unwrap();
                    log.lock().unwrap().push(format!("{method} {path} {body}"));
                    match routes
                        .iter()
                        .find(|(p, _)| *p == path)
                        .map(|(_, r)| r.clone())
                    {
                        Some(Reply::Json(code, b)) => {
                            let _ = write!(c, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                        }
                        Some(Reply::Chunked(b)) => {
                            let (a, z) = b.split_at(b.len() / 2);
                            let _ = write!(c, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{z}\r\n0\r\n\r\n", a.len(), z.len());
                        }
                        Some(Reply::Hang) => std::thread::sleep(Duration::from_secs(30)),
                        None => {
                            let _ = write!(
                                c,
                                "HTTP/1.1 404 NF\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                    }
                });
            }
        });
        (addr, seen)
    }

    const OK_GEN: &str = r#"{"model":"m","response":"a","done":true}"#;
    const NO_PS: &str = r#"{"models":[]}"#;

    fn gen_requests(seen: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST /api/generate"))
            .cloned()
            .collect()
    }

    #[test]
    fn loaded_model_is_used_and_its_keep_alive_is_left_alone() {
        let (addr, seen) = fake(vec![
            (
                "/api/ps",
                Reply::Json(
                    200,
                    r#"{"models":[{"name":"big:70b","model":"big:70b","size":9}]}"#,
                ),
            ),
            (
                "/api/tags",
                Reply::Json(200, r#"{"models":[{"name":"tiny","size":1}]}"#),
            ),
            ("/api/generate", Reply::Json(200, OK_GEN)),
        ]);
        let o = probe(addr, Duration::from_secs(5));
        assert_eq!(
            o,
            Outcome::Pass("1-token generation ok on big:70b (loaded)".into())
        );
        let g = gen_requests(&seen);
        assert_eq!(g.len(), 1);
        assert!(
            g[0].contains(r#""model":"big:70b""#)
                && g[0].contains(r#""num_predict":1"#)
                && g[0].contains(r#""stream":false"#)
        );
        assert!(
            !g[0].contains("keep_alive"),
            "must not touch the user's keep_alive: {}",
            g[0]
        );
    }

    #[test]
    fn smallest_installed_model_is_picked_and_unloaded_after() {
        let (addr, seen) = fake(vec![
            ("/api/ps", Reply::Json(200, NO_PS)),
            (
                "/api/tags",
                Reply::Json(
                    200,
                    r#"{"models":[{"name":"b","size":500},{"name":"a","size":100},{"name":"c","size":300}]}"#,
                ),
            ),
            ("/api/generate", Reply::Json(200, OK_GEN)),
        ]);
        let o = probe(addr, Duration::from_secs(5));
        assert!(
            matches!(&o, Outcome::Pass(m) if m.contains(" on a ")),
            "{o:?}"
        );
        let g = gen_requests(&seen);
        assert!(
            g[0].contains(r#""model":"a""#) && g[0].contains(r#""keep_alive":0"#),
            "{}",
            g[0]
        );
    }

    #[test]
    fn no_model_skips_via_version_and_sends_no_generation() {
        let (addr, seen) = fake(vec![
            ("/api/ps", Reply::Json(200, NO_PS)),
            ("/api/tags", Reply::Json(200, NO_PS)),
            ("/api/version", Reply::Json(200, r#"{"version":"0.31.1"}"#)),
        ]);
        assert_eq!(
            probe(addr, Duration::from_secs(5)),
            Outcome::Skip("no model installed, no generation ran (ollama 0.31.1)".into())
        );
        assert!(gen_requests(&seen).is_empty());
        let (code, line) = run(&["ollama".into(), "--host".into(), addr.to_string()]);
        assert_eq!(
            (code, line.starts_with("skip: no model")),
            (0, true),
            "{line}"
        );
    }

    #[test]
    fn an_embedding_model_skips_and_another_400_fails() {
        let answer = |body: &str| judge_generate(400, body, "nomic-embed-text", false);
        let o = answer(r#"{"error":"\"nomic-embed-text\" does not support generate"}"#);
        assert!(
            matches!(&o, Outcome::Skip(m) if m.contains("nomic-embed-text")),
            "{o:?}"
        );
        assert!(matches!(
            answer(r#"{"error":"invalid model name"}"#),
            Outcome::Fail(_)
        ));
    }

    #[test]
    fn busy_503_skips_with_exit_zero() {
        let (addr, _) = fake(vec![
            ("/api/ps", Reply::Json(200, r#"{"models":[{"name":"m"}]}"#)),
            (
                "/api/generate",
                Reply::Json(
                    503,
                    r#"{"error":"server busy, please try again.  maximum pending requests exceeded"}"#,
                ),
            ),
        ]);
        let o = probe(addr, Duration::from_secs(5));
        assert!(
            matches!(&o, Outcome::Skip(m) if m.contains("busy")),
            "{o:?}"
        );
        let (code, line) = run(&["ollama".into(), "--host".into(), addr.to_string()]);
        assert_eq!((code, line.starts_with("skip: ")), (0, true));
    }

    #[test]
    fn a_500_fails_and_a_json_error_fails() {
        let (addr, _) = fake(vec![
            ("/api/ps", Reply::Json(200, r#"{"models":[{"name":"m"}]}"#)),
            (
                "/api/generate",
                Reply::Json(500, r#"{"error":"llama runner process has terminated"}"#),
            ),
        ]);
        let (code, line) = run(&["ollama".into(), "--host".into(), addr.to_string()]);
        assert_eq!(code, 1);
        assert!(line.starts_with("fail: generate http 500"), "{line}");
        assert!(matches!(
            judge_generate(200, r#"{"error":"boom"}"#, "m", true),
            Outcome::Fail(_)
        ));
        assert!(matches!(
            judge_generate(200, r#"{"response":"a"}"#, "m", true),
            Outcome::Fail(_)
        ));
    }

    #[test]
    fn a_hang_fails_within_the_timeout() {
        let (addr, _) = fake(vec![
            ("/api/ps", Reply::Json(200, r#"{"models":[{"name":"m"}]}"#)),
            ("/api/generate", Reply::Hang),
        ]);
        let t = Instant::now();
        let o = probe(addr, Duration::from_millis(700));
        assert!(
            matches!(&o, Outcome::Fail(m) if m.contains("timeout")),
            "{o:?}"
        );
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn a_chunked_answer_is_read() {
        let (addr, _) = fake(vec![
            ("/api/ps", Reply::Json(200, r#"{"models":[{"name":"m"}]}"#)),
            ("/api/generate", Reply::Chunked(OK_GEN)),
        ]);
        assert!(matches!(
            probe(addr, Duration::from_secs(5)),
            Outcome::Pass(_)
        ));
    }

    #[test]
    fn a_dead_port_fails() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        assert!(
            matches!(probe(addr, Duration::from_secs(2)), Outcome::Fail(m) if m.starts_with("GET /api/ps"))
        );
    }

    #[test]
    fn non_loopback_hosts_are_refused_before_any_connection() {
        for h in [
            "203.0.113.9:11434",
            "0.0.0.0:11434",
            "192.0.2.1:1",
            "10.254.254.254:1",
            "localhost:11434",
            "[::2]:11434",
            "example.com:80",
            "127.0.0.2:1",
        ] {
            let (code, line) = run(&["ollama".into(), "--host".into(), h.into()]);
            assert_eq!(code, 2, "{h}");
            assert!(line.starts_with("fail: "), "{line}");
        }
        assert!(loopback_addr("127.0.0.1:11434").is_ok() && loopback_addr("[::1]:11434").is_ok());
    }

    #[test]
    fn args_parse() {
        let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            a(&["ollama"]).unwrap(),
            Args {
                host: DEFAULT_HOST.into(),
                timeout: Duration::from_secs(120)
            }
        );
        assert_eq!(
            a(&["ollama", "--timeout", "9"]).unwrap().timeout,
            Duration::from_secs(9)
        );
        assert!(
            a(&["ollama", "--timeout", "0"]).is_err()
                && a(&["other"]).is_err()
                && a(&["ollama", "--host"]).is_err()
        );
    }
}
