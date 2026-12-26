//! A small HTTP/1.1 client for a service on this Mac: one request on its own connection, `Connection: close`, the
//! answer read whole under one deadline.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

fn remaining(deadline: Instant) -> Result<Duration, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err("timeout".into())
    } else {
        Ok(left)
    }
}

/// The HTTP status and the body. The deadline covers connect, write and every read. An answer over `max` bytes, or one
/// that is cut short, is an error.
pub fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    deadline: Instant,
    max: usize,
) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect_timeout(&addr, remaining(deadline)?)
        .map_err(|e| format!("connect: {e}"))?;
    let b = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n");
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(b);
    s.set_write_timeout(Some(remaining(deadline)?))
        .map_err(|e| e.to_string())?;
    s.write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        s.set_read_timeout(Some(remaining(deadline)?))
            .map_err(|e| e.to_string())?;
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > max {
                    return Err("answer too large".into());
                }
                if response_complete(&buf) {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err("timeout".into())
            }
            Err(e) => return Err(format!("read: {e}")),
        }
    }
    parse_response(&buf)
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn header_end(buf: &[u8]) -> Option<usize> {
    find(buf, b"\r\n\r\n")
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

fn chunked(head: &str) -> bool {
    header_value(head, "transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
}

fn content_length(head: &str) -> Option<usize> {
    header_value(head, "content-length").and_then(|v| v.parse().ok())
}

/// True once the body is whole, so a server that keeps the socket open does not make us wait for the deadline.
fn response_complete(buf: &[u8]) -> bool {
    let Some(he) = header_end(buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..he]);
    let body = &buf[he + 4..];
    if chunked(&head) {
        return decode_chunked(body).is_ok();
    }
    content_length(&head).is_some_and(|n| body.len() >= n)
}

fn parse_response(buf: &[u8]) -> Result<(u16, String), String> {
    let he = header_end(buf).ok_or("answer has no header end")?;
    let head = String::from_utf8_lossy(&buf[..he]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or("bad status line")?;
    let raw = &buf[he + 4..];
    let body = if chunked(&head) {
        decode_chunked(raw)?
    } else {
        let n = content_length(&head).unwrap_or(raw.len());
        raw.get(..n).ok_or("answer cut short")?.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// Decode a chunked body. Err when it is not yet complete or malformed.
fn decode_chunked(mut raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let le = find(raw, b"\r\n").ok_or("chunk header incomplete")?;
        let size_s = String::from_utf8_lossy(&raw[..le]);
        let size_s = size_s.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_s, 16).map_err(|_| "bad chunk size")?;
        raw = &raw[le + 2..];
        if size == 0 {
            return Ok(out);
        }
        out.extend_from_slice(raw.get(..size).ok_or("chunk incomplete")?);
        raw = raw
            .get(size.saturating_add(2)..)
            .ok_or("chunk incomplete")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_whole_by_length_or_by_chunks() {
        let a = b"HTTP/1.1 200 OK\r\nContent-Length: 21\r\n\r\n{\"value\":{\"ready\":1}}";
        assert!(!response_complete(&a[..a.len() - 1]) && response_complete(a));
        let (c, body) = parse_response(a).unwrap();
        assert_eq!((c, body.as_str()), (200, "{\"value\":{\"ready\":1}}"));
        let ch = b"HTTP/1.1 404 NF\r\nTransfer-Encoding: chunked\r\n\r\n6\r\n{\"valu\r\n5\r\ne\":1}\r\n0\r\n\r\n";
        assert!(response_complete(ch) && !response_complete(&ch[..ch.len() - 5]));
        let (c, body) = parse_response(ch).unwrap();
        assert_eq!((c, body.as_str()), (404, "{\"value\":1}"));
        assert!(parse_response(b"garbage").is_err());
        // A cut answer is not an empty success.
        assert!(parse_response(&a[..a.len() - 1]).is_err());
        assert!(parse_response(&ch[..ch.len() - 5]).is_err());
    }
}
