//! A small, strict HTTP/1.1 reader and writer (std only; no third-party crate is approved). One request per
//! connection: every answer says `Connection: close`. The parser is strict on purpose, so two parsers cannot
//! read one byte stream two ways (request smuggling):
//!
//! - The head (request line and headers) is at most `HEAD_MAX` bytes and `MAX_HEADERS` lines. Every line ends in
//!   CRLF; a bare LF, a NUL or a folded header line is refused.
//! - The method is `GET` or `POST`. The target is an origin-form path of visible ASCII, at most `TARGET_MAX`
//!   bytes, with no query, no `%`, no `\`, no `//` and no `.` or `..` segment. Nothing maps it to a file.
//! - `Transfer-Encoding` is refused (501). A body needs one `Content-Length` of digits, at most `BODY_MAX`.
//! - `Host` must appear exactly once.

use std::io::{BufRead, Read, Write};

pub const HEAD_MAX: usize = 16 * 1024;
pub const MAX_HEADERS: usize = 64;
pub const TARGET_MAX: usize = 2048;
pub const BODY_MAX: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Lowercased names, in order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// The one value of a header, or `None` when it is absent.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn count(&self, name: &str) -> usize {
        self.headers.iter().filter(|(k, _)| k == name).count()
    }
}

/// Why a request was refused, with the status to answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub why: &'static str,
}

fn refuse<T>(status: u16, why: &'static str) -> Result<T, Refusal> {
    Err(Refusal { status, why })
}

/// Read one line of the head, ending in CRLF, counting against the head budget. `Ok(None)`: the peer closed
/// before sending anything.
fn line<R: BufRead>(r: &mut R, budget: &mut usize) -> Result<Option<String>, Refusal> {
    let mut buf = Vec::new();
    let n = r
        .by_ref()
        .take(*budget as u64 + 1)
        .read_until(b'\n', &mut buf)
        .map_err(|_| Refusal {
            status: 408,
            why: "read timeout or error",
        })?;
    if n == 0 {
        return Ok(None);
    }
    if n > *budget {
        return refuse(431, "request head too large");
    }
    *budget -= n;
    if !buf.ends_with(b"\r\n") {
        return refuse(400, "line does not end in CRLF");
    }
    buf.truncate(buf.len() - 2);
    if buf.iter().any(|&c| c == b'\r' || c == b'\n' || c == 0) {
        return refuse(400, "bad byte in the head");
    }
    String::from_utf8(buf).map(Some).map_err(|_| Refusal {
        status: 400,
        why: "head is not UTF-8",
    })
}

/// The target check, pure. Returns the path.
pub fn check_target(t: &str) -> Result<&str, Refusal> {
    if t.is_empty() || !t.starts_with('/') || t.len() > TARGET_MAX {
        return refuse(400, "target must be a path");
    }
    if !t.bytes().all(|c| (0x21..=0x7e).contains(&c)) {
        return refuse(400, "bad byte in the target");
    }
    if t.contains(['?', '#', '%', '\\']) || t.contains("//") {
        return refuse(400, "target holds ?, #, %, \\ or //");
    }
    if t.split('/').any(|seg| seg == "." || seg == "..") {
        return refuse(400, "target holds a dot segment");
    }
    Ok(t)
}

fn token_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$&'*+-.^_`|~".contains(&c))
}

/// Read and check one request.
pub fn read_request<R: BufRead>(r: &mut R) -> Result<Option<Request>, Refusal> {
    let mut budget = HEAD_MAX;
    let Some(first) = line(r, &mut budget)? else {
        return Ok(None);
    };
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return refuse(400, "bad request line");
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return refuse(505, "HTTP/1.1 only");
    }
    if method != "GET" && method != "POST" {
        return refuse(405, "GET or POST only");
    }
    let path = check_target(target)?.to_string();
    let mut headers = Vec::new();
    loop {
        let Some(l) = line(r, &mut budget)? else {
            return refuse(400, "the head ended early");
        };
        if l.is_empty() {
            break;
        }
        if l.starts_with([' ', '\t']) {
            return refuse(400, "folded header line");
        }
        if headers.len() == MAX_HEADERS {
            return refuse(431, "too many headers");
        }
        let Some((k, v)) = l.split_once(':') else {
            return refuse(400, "header without a colon");
        };
        if !token_ok(k) {
            return refuse(400, "bad header name");
        }
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    let mut req = Request {
        method: method.to_string(),
        path,
        headers,
        body: Vec::new(),
    };
    if req.count("transfer-encoding") > 0 {
        return refuse(501, "Transfer-Encoding is not supported");
    }
    if req.count("host") != 1 {
        return refuse(400, "exactly one Host header is needed");
    }
    let len = match (req.count("content-length"), req.header("content-length")) {
        (0, _) => 0,
        (1, Some(v)) if !v.is_empty() && v.len() <= 7 && v.bytes().all(|c| c.is_ascii_digit()) => {
            v.parse::<usize>().unwrap_or(usize::MAX)
        }
        _ => return refuse(400, "bad Content-Length"),
    };
    if len > BODY_MAX {
        return refuse(413, "body too large");
    }
    if len > 0 && req.method != "POST" {
        return refuse(400, "a GET has no body");
    }
    req.body = vec![0; len];
    r.read_exact(&mut req.body).map_err(|_| Refusal {
        status: 408,
        why: "body shorter than Content-Length",
    })?;
    Ok(Some(req))
}

pub struct Response {
    pub status: u16,
    pub ctype: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, ctype: &'static str, body: impl Into<Vec<u8>>) -> Response {
        Response {
            status,
            ctype,
            body: body.into(),
        }
    }
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        421 => "Misdirected Request",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    }
}

/// The headers on every answer: no framing, no sniffing, no referrer, no cache, no CORS header, no cookie.
pub const SECURITY_HEADERS: &str = "Content-Security-Policy: default-src 'self'; base-uri 'none'; \
form-action 'none'; frame-ancestors 'none'; object-src 'none'\r\n\
X-Frame-Options: DENY\r\n\
X-Content-Type-Options: nosniff\r\n\
Referrer-Policy: no-referrer\r\n\
Cross-Origin-Opener-Policy: same-origin\r\n\
Cross-Origin-Resource-Policy: same-origin\r\n\
Cache-Control: no-store\r\n";

pub fn write_response<W: Write>(w: &mut W, r: &Response) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{SECURITY_HEADERS}Connection: close\r\n\r\n",
        r.status,
        reason(r.status),
        r.ctype,
        r.body.len()
    );
    w.write_all(head.as_bytes())?;
    w.write_all(&r.body)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(raw: &[u8]) -> Result<Option<Request>, Refusal> {
        read_request(&mut Cursor::new(raw.to_vec()))
    }
    fn status(raw: &[u8]) -> u16 {
        match parse(raw) {
            Ok(_) => 200,
            Err(r) => r.status,
        }
    }

    #[test]
    fn a_plain_request_parses() {
        let r = parse(
            b"POST /api/call HTTP/1.1\r\nHost: localhost:8480\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap()
        .unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/api/call"));
        assert_eq!(r.header("host"), Some("localhost:8480"));
        assert_eq!(r.body, b"{}");
        assert_eq!(parse(b"").unwrap(), None);
    }

    #[test]
    fn the_limits_hold() {
        let big = format!(
            "GET / HTTP/1.1\r\nHost: a\r\nX: {}\r\n\r\n",
            "a".repeat(HEAD_MAX)
        );
        assert_eq!(status(big.as_bytes()), 431);
        let many: String = (0..=MAX_HEADERS).map(|i| format!("X{i}: 1\r\n")).collect();
        assert_eq!(
            status(format!("GET / HTTP/1.1\r\nHost: a\r\n{many}\r\n").as_bytes()),
            431
        );
        let long = format!(
            "GET /{} HTTP/1.1\r\nHost: a\r\n\r\n",
            "a".repeat(TARGET_MAX)
        );
        assert_eq!(status(long.as_bytes()), 400);
        let body = format!(
            "POST /api/call HTTP/1.1\r\nHost: a\r\nContent-Length: {}\r\n\r\n",
            BODY_MAX + 1
        );
        assert_eq!(status(body.as_bytes()), 413);
        // A body shorter than its Content-Length is not waited for past the end of the stream.
        assert_eq!(
            status(b"POST /x HTTP/1.1\r\nHost: a\r\nContent-Length: 9\r\n\r\nab"),
            408
        );
    }

    #[test]
    fn smuggling_shapes_are_refused() {
        // Two lengths, a chunked body, a folded line, a bare LF, a NUL, two hosts, no host.
        for raw in [
            &b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab"[..],
            b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: +1\r\n\r\na",
            b"GET / HTTP/1.1\r\nHost: a\r\n x: folded\r\n\r\n",
            b"GET / HTTP/1.1\nHost: a\n\n",
            b"GET / HTTP/1.1\r\nHost: a\0b\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n",
            b"GET / HTTP/1.1\r\n\r\n",
            b"GET  / HTTP/1.1\r\nHost: a\r\n\r\n",
            b"PUT / HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            assert_ne!(status(raw), 200, "{}", String::from_utf8_lossy(raw));
        }
    }

    #[test]
    fn a_path_cannot_be_smuggled() {
        for t in [
            "/../etc/passwd",
            "/help/../../etc/passwd",
            "/help/%2e%2e/x",
            "/help//x",
            "/help\\x",
            "/help/./x",
            "/api/call?verb=x",
            "http://evil/",
            "*",
        ] {
            assert!(check_target(t).is_err(), "{t}");
        }
        assert!(check_target("/help/start.md").is_ok());
    }
}
