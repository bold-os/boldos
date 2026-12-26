//! The sockets and the deadlines. Over vsock (the real path) the daemon serves only a peer with CID 2, the host.
//! A Unix socket stands in for tests (`--test-unix`), and for the host side too: tart makes a plain Unix socket per
//! vsock port (`vsock-7484.sock`), so `send` talks to the guest through one.
//!
//! One exchange per connection: the peer sends one line, the daemon answers one line and closes. Every wait has one
//! deadline for the whole exchange: `DEADLINE` for the read, then `DEADLINE` for the write. No `unsafe`: `nix`'s safe
//! socket API gives the vsock socket as an `OwnedFd`.

use bold_proto::guestlink::{HOST_CID, PORT};
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::socket::{
    accept, bind, getpeername, listen, socket, AddressFamily, Backlog, SockFlag, SockType,
    VsockAddr,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

/// The read deadline and the write deadline of one exchange.
pub const DEADLINE: Duration = Duration::from_secs(2);
/// `VMADDR_CID_ANY` (`<sys/vsock.h>`): listen on every CID this guest has.
const CID_ANY: u32 = u32::MAX;

/// Where connections come from.
pub enum Listener {
    Vsock(OwnedFd),
    Unix(UnixListener),
}

/// What `accept` gave.
pub enum Accepted {
    /// A peer to serve.
    Serve(File),
    /// A peer that is not allowed: the reason. The connection is already closed.
    Refused(String),
}

/// Listen on vsock port `PORT`, one connection at a time.
pub fn listen_vsock() -> Result<Listener, String> {
    let fd = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .map_err(|e| format!("vsock socket: {e}"))?;
    bind(fd.as_raw_fd(), &VsockAddr::new(CID_ANY, PORT))
        .map_err(|e| format!("vsock bind port {PORT}: {e}"))?;
    let backlog = Backlog::new(1).map_err(|e| format!("backlog: {e}"))?;
    listen(&fd, backlog).map_err(|e| format!("vsock listen: {e}"))?;
    Ok(Listener::Vsock(fd))
}

/// Listen on a Unix socket (tests). A stale socket file is replaced. The file is private to the caller (0600).
pub fn listen_unix(path: &Path) -> Result<Listener, String> {
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(Listener::Unix(l))
}

impl Listener {
    /// Wait for one connection. Over vsock, a peer whose CID is not the host's is refused and closed.
    pub fn accept(&self) -> Result<Accepted, String> {
        match self {
            Listener::Vsock(fd) => {
                let conn = loop {
                    match accept(fd) {
                        Ok(c) => break c,
                        Err(Errno::EINTR) => continue,
                        Err(e) => return Err(format!("accept: {e}")),
                    }
                };
                match getpeername::<VsockAddr>(conn.as_raw_fd()) {
                    Ok(a) if a.cid() == HOST_CID => Ok(Accepted::Serve(File::from(conn))),
                    Ok(a) => Ok(Accepted::Refused(format!(
                        "peer CID {} is not the host ({HOST_CID})",
                        a.cid()
                    ))),
                    Err(e) => Ok(Accepted::Refused(format!("peer address: {e}"))),
                }
            }
            Listener::Unix(l) => {
                let (s, _) = l.accept().map_err(|e| format!("accept: {e}"))?;
                Ok(Accepted::Serve(File::from(OwnedFd::from(s))))
            }
        }
    }
}

/// Wait until `f` can do `what` or `until` passes.
fn wait(f: &File, what: PollFlags, until: Instant) -> Result<(), String> {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let ms = u16::try_from(left.as_millis()).unwrap_or(u16::MAX);
        if ms == 0 {
            return Err("deadline".into());
        }
        let mut fds = [PollFd::new(f.as_fd(), what)];
        match poll(&mut fds, PollTimeout::from(ms)) {
            Ok(0) => return Err("deadline".into()),
            Ok(_) => return Ok(()),
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("poll: {e}")),
        }
    }
}

/// Read one line (without its newline), at most `max` bytes, within `DEADLINE`. EOF ends a line too. An empty
/// connection is an error.
pub fn read_line(f: &mut File, max: usize) -> Result<Vec<u8>, String> {
    let until = Instant::now() + DEADLINE;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        wait(f, PollFlags::POLLIN, until)?;
        let n = f.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
        let got = chunk.get(..n).unwrap_or_default();
        if let Some(i) = got.iter().position(|b| *b == b'\n') {
            buf.extend_from_slice(got.get(..i).unwrap_or_default());
            return if buf.len() > max {
                Err(format!("line longer than {max} bytes"))
            } else {
                Ok(buf)
            };
        }
        buf.extend_from_slice(got);
        if buf.len() > max {
            return Err(format!("line longer than {max} bytes"));
        }
        if n == 0 {
            return if buf.is_empty() {
                Err("closed with no data".into())
            } else {
                Ok(buf)
            };
        }
    }
}

/// Write `data` and a newline within `DEADLINE`.
pub fn write_line(f: &mut File, data: &str) -> Result<(), String> {
    let until = Instant::now() + DEADLINE;
    let mut rest: Vec<u8> = data.as_bytes().to_vec();
    rest.push(b'\n');
    let mut at = 0usize;
    while let Some(part) = rest.get(at..).filter(|p| !p.is_empty()) {
        wait(f, PollFlags::POLLOUT, until)?;
        let n = f.write(part).map_err(|e| format!("write: {e}"))?;
        if n == 0 {
            return Err("write: peer closed".into());
        }
        at = at.saturating_add(n);
    }
    Ok(())
}

/// The host side, for `bold-guestlink send` and the tests: connect to a Unix socket (tart's `vsock-7484.sock`), send
/// one line, read one line. The same 2 s deadlines. `Ok(None)`: the guest closed without an answer.
pub fn exchange(socket: &Path, line: &str, max_answer: usize) -> Result<Option<String>, String> {
    let s = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let mut f = File::from(OwnedFd::from(s));
    write_line(&mut f, line)?;
    match read_line(&mut f, max_answer) {
        Ok(b) => String::from_utf8(b)
            .map(Some)
            .map_err(|_| "the answer is not UTF-8".to_string()),
        Err(e) if e == "closed with no data" => Ok(None),
        Err(e) => Err(e),
    }
}
