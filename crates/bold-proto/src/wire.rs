//! Framing on the helper socket: one JSON object per line, with a length cap. Shared by helperd and
//! the CLI client so both sides cut a line at the same place.

use crate::json::{self, Value};
use std::io::{BufRead, Read, Write};
use std::time::{Duration, Instant};

/// A socket whose reads can time out: `UnixStream` and `TcpStream`.
pub trait ReadTimeout {
    fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()>;
}
impl ReadTimeout for std::os::unix::net::UnixStream {
    fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()> {
        std::os::unix::net::UnixStream::set_read_timeout(self, t)
    }
}
impl ReadTimeout for std::net::TcpStream {
    fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()> {
        std::net::TcpStream::set_read_timeout(self, t)
    }
}

/// A reader with one deadline for everything it reads (docs/parts/guard.md, slowloris). A per-read timeout
/// alone lets a client hold a connection for hours by sending one byte just inside each timeout; here each read
/// gets only the time left, and a read after the deadline fails with `TimedOut`.
pub struct DeadlineReader<S: Read + ReadTimeout> {
    inner: S,
    deadline: Instant,
}

impl<S: Read + ReadTimeout> DeadlineReader<S> {
    pub fn new(inner: S, limit: Duration) -> DeadlineReader<S> {
        DeadlineReader {
            inner,
            deadline: Instant::now() + limit,
        }
    }
    /// Start a new deadline (the next request on a kept connection).
    pub fn reset(&mut self, limit: Duration) {
        self.deadline = Instant::now() + limit;
    }
}

impl<S: Read + ReadTimeout> Read for DeadlineReader<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "read deadline passed",
            ));
        }
        match self.inner.set_read_timeout(Some(left)) {
            // macOS says EINVAL when the peer has closed. A read does not wait then: it gives what came before the close,
            // and then the end.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {}
            r => r?,
        }
        self.inner.read(buf)
    }
}

/// A writer with one deadline for everything it writes, the twin of `DeadlineReader` (2026-12-14, round-2 #25): each
/// write gets only the time left, so a peer that accepts and never reads cannot hold `write_all` past the deadline
/// (a plain write timeout restarts with every partial write). A write after the deadline fails with `TimedOut`.
pub struct DeadlineWriter<'a> {
    inner: &'a mut std::os::unix::net::UnixStream,
    deadline: Instant,
}

impl<'a> DeadlineWriter<'a> {
    pub fn new(
        inner: &'a mut std::os::unix::net::UnixStream,
        deadline: Instant,
    ) -> DeadlineWriter<'a> {
        DeadlineWriter { inner, deadline }
    }
}

impl Write for DeadlineWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "write deadline passed",
            ));
        }
        self.inner.set_write_timeout(Some(left))?;
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A request line may not exceed this (bytes, without the newline). Every argument is an id or an int.
pub const REQUEST_MAX: usize = 64 * 1024;
/// A response line may not exceed this. Plans and verify output are the largest payloads.
pub const RESPONSE_MAX: usize = 8 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The line is longer than the cap. The stream cannot be resynchronised: close it.
    TooLong,
    /// The stream ended before the newline.
    Truncated,
    NotUtf8,
    Io(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::TooLong => write!(f, "line is longer than the cap"),
            FrameError::Truncated => write!(f, "connection closed in the middle of a line"),
            FrameError::NotUtf8 => write!(f, "line is not UTF-8"),
            FrameError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Read one line (without the newline). `Ok(None)` is a clean end of stream.
pub fn read_frame<R: BufRead>(r: &mut R, max: usize) -> Result<Option<String>, FrameError> {
    let mut buf = Vec::new();
    let n = r
        .by_ref()
        .take(max as u64 + 1)
        .read_until(b'\n', &mut buf)
        .map_err(|e| FrameError::Io(e.to_string()))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') {
        return Err(if buf.len() > max {
            FrameError::TooLong
        } else {
            FrameError::Truncated
        });
    }
    buf.pop();
    if buf.len() > max {
        return Err(FrameError::TooLong);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| FrameError::NotUtf8)
}

/// Write one object as one line.
pub fn write_frame<W: Write>(w: &mut W, v: &Value, max: usize) -> Result<(), FrameError> {
    let text = json::to_string(v);
    if text.len() > max {
        return Err(FrameError::TooLong);
    }
    w.write_all(text.as_bytes())
        .and_then(|()| w.write_all(b"\n"))
        .and_then(|()| w.flush())
        .map_err(|e| FrameError::Io(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A client that sends one byte every 100 ms never trips a 600 ms per-read timeout, but the 400 ms deadline
    /// cuts it off. (Wide margins: the box running the tests may be loaded.) Negative control: the same trickle through a plain per-read timeout is still connected.
    #[test]
    fn a_trickling_client_meets_the_deadline() {
        use std::os::unix::net::UnixStream;
        let trickle = |s: UnixStream| {
            std::thread::spawn(move || {
                let mut s = s;
                for _ in 0..14 {
                    if s.write_all(b"x").is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let (a, b) = UnixStream::pair().unwrap();
        let t = trickle(b);
        let start = Instant::now();
        let mut r = std::io::BufReader::new(DeadlineReader::new(a, Duration::from_millis(400)));
        let got = read_frame(&mut r, 1024);
        assert!(matches!(got, Err(FrameError::Io(_))), "{got:?}");
        assert!(start.elapsed() < Duration::from_millis(900));
        drop(r);
        let _ = t.join();
        let (a, b) = UnixStream::pair().unwrap();
        let t = trickle(b);
        a.set_read_timeout(Some(Duration::from_millis(600)))
            .unwrap();
        let mut plain = std::io::BufReader::new(a);
        let mut byte = [0u8; 1];
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(900) {
            assert!(
                plain.read_exact(&mut byte).is_ok(),
                "per-read timeouts never fire on a trickle"
            );
        }
        drop(plain);
        let _ = t.join();
    }

    #[test]
    fn lines_are_cut_at_the_cap_and_at_the_newline() {
        let mut c = Cursor::new(b"abc\nxy\n".to_vec());
        assert_eq!(read_frame(&mut c, 3).unwrap().as_deref(), Some("abc"));
        assert_eq!(read_frame(&mut c, 3).unwrap().as_deref(), Some("xy"));
        assert_eq!(read_frame(&mut c, 3).unwrap(), None);
        assert_eq!(
            read_frame(&mut Cursor::new(b"abcd\n".to_vec()), 3),
            Err(FrameError::TooLong)
        );
        assert_eq!(
            read_frame(&mut Cursor::new(b"abcdefgh".to_vec()), 3),
            Err(FrameError::TooLong)
        );
        assert_eq!(
            read_frame(&mut Cursor::new(b"ab".to_vec()), 3),
            Err(FrameError::Truncated)
        );
        let mut out = Vec::new();
        write_frame(&mut out, &json::obj(vec![("a", json::n(1))]), 64).unwrap();
        assert_eq!(out, b"{\"a\":1}\n");
    }
}
