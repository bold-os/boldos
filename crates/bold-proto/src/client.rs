//! The helper client: connect to a socket, send one request, read one response. The CLI uses it for
//! the real helper. The tests of helperd use it too.

use crate::envelope::{Request, Response};
use crate::json;
use crate::wire::{
    read_frame, write_frame, DeadlineReader, DeadlineWriter, REQUEST_MAX, RESPONSE_MAX,
};
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// A refused connect is retried for this long. On macOS a Unix socket whose listen backlog is full refuses the
/// connect (ECONNREFUSED), the same error as a socket with no listener. Under a flood of connections (the guard's
/// eviction catches up within a poll) one refusal must not fail the call or move the CLI to the next socket; a
/// helper that is really down costs this much before the caller moves on. (Found 2026-12-14: `guard`'s
/// idle-connections test refused a call under load.)
pub const REFUSED_RETRY: Duration = Duration::from_secs(1);
const REFUSED_STEP: Duration = Duration::from_millis(25);

/// `UnixStream::connect`, retrying a refusal until `budget` has passed. Any other error returns at once.
pub fn connect_patient(path: &Path, budget: Duration) -> std::io::Result<UnixStream> {
    let t = Instant::now();
    loop {
        match UnixStream::connect(path) {
            Err(e)
                if e.kind() == ErrorKind::ConnectionRefused
                    && t.elapsed() + REFUSED_STEP <= budget =>
            {
                std::thread::sleep(REFUSED_STEP);
            }
            r => return r,
        }
    }
}

/// How far past its refusal budget a connect may run before the caller gives up on it (`connect_bounded`).
pub const CONNECT_SLACK: Duration = Duration::from_millis(500);

/// `connect_patient(path, refused)`, but the caller waits at most `limit` for it (review round 3, Astra #11 / R11,
/// 2026-12-14). Before, the connect itself had no deadline: the retries were bounded, each `connect(2)` was not. On
/// macOS a Unix-socket connect refuses rather than waits when the backlog is full, so a blocking connect is rare
/// there; this bounds it anyway, with safe Rust only: the connect runs on its own thread and the caller stops
/// waiting at `limit` (`TimedOut`). A connect that completes later is dropped (the peer sees a closed connection).
pub fn connect_bounded(
    path: &Path,
    refused: Duration,
    limit: Duration,
) -> std::io::Result<UnixStream> {
    let p = path.to_path_buf();
    within(limit, move || connect_patient(&p, refused))
}

/// Run `f` on its own thread and wait at most `limit` for its answer.
fn within(
    limit: Duration,
    f: impl FnOnce() -> std::io::Result<UnixStream> + Send + 'static,
) -> std::io::Result<UnixStream> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("bold-connect".into())
        .spawn(move || {
            let _ = tx.send(f());
        })?;
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            ErrorKind::TimedOut,
            format!("connect did not finish within {} ms", limit.as_millis()),
        )),
    }
}

/// How long a caller waits for the answer to `req` (`docs/parts/guard.md`). Past it helperd is wedged, and the caller
/// says so (exit 6) instead of hanging. Every read verb has a limit, above what helperd itself allows the work: most
/// answer within seconds even on a choked box. A change can run for minutes: no limit.
pub fn timeout_for(req: &Request) -> Option<Duration> {
    let verb = crate::verb::find(&req.verb).filter(|v| v.tier == crate::Tier::Observe)?;
    Some(Duration::from_secs(match verb.name {
        // Its own budget in helperd is 30 s for the module scripts.
        "verify" => 60,
        // Module scripts one after the other, with no budget for all of them; `update` reads the feed.
        "plan" | "needs" | "update" => 5 * 60,
        // A worker walks the home folder, for at most 15 minutes; `disk.proposals` can start more than one.
        "disk" | "disk.proposals" => 30 * 60,
        // Its own wait (30 s when the caller names none), then the time to answer.
        "job.wait" => {
            let own = req.args.get("timeout").and_then(json::Value::as_i64);
            own.map_or(30, |t| t.clamp(1, 3600) as u64) + 20
        }
        _ => 20,
    }))
}

#[derive(Debug)]
pub enum ClientError {
    /// The socket did not accept the connection. The kind lets a caller try the next socket.
    Unreachable(String, ErrorKind),
    /// The helper answered with something that is not in the contract.
    Bad(String),
}

/// Send `req` on the socket at `path` and return the response.
pub fn call(path: &Path, req: &Request) -> Result<Response, ClientError> {
    call_timeout(path, req, None)
}

/// A point in one call, for the CLI's opt-in `BOLD_TIMING` diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// `connect` returned.
    Connected,
    /// The request frame was written.
    RequestWritten,
    /// The first byte of the response was read.
    FirstByte,
    /// The whole response line was read (it is not yet parsed).
    ResponseComplete,
}

/// `call`, giving up when the whole answer has not come within `limit` (Unreachable).
pub fn call_timeout(
    path: &Path,
    req: &Request,
    limit: Option<Duration>,
) -> Result<Response, ClientError> {
    call_traced(path, req, limit, &mut |_| {})
}

/// `call_timeout`, telling `mark` when each phase is reached. `limit` is the whole call: the connect retries
/// (`connect_patient`) spend from it, and the answer gets what is left (2026-12-14: the answer's deadline started
/// after the connect, so a call could take its limit plus `REFUSED_RETRY`). The send spends from it too (round-2
/// #25, 2026-12-14): with no time left after the connect nothing is sent (the helper must not run a request whose
/// answer nobody waits for), and a peer that never reads cannot hold the send past the limit (`DeadlineWriter`).
pub fn call_traced(
    path: &Path,
    req: &Request,
    limit: Option<Duration>,
    mark: &mut dyn FnMut(Phase),
) -> Result<Response, ClientError> {
    let t0 = Instant::now();
    let budget = limit.map_or(REFUSED_RETRY, |l| l.min(REFUSED_RETRY));
    let stream = connect_bounded(path, budget, budget + CONNECT_SLACK)
        .map_err(|e| ClientError::Unreachable(format!("{}: {e}", path.display()), e.kind()))?;
    mark(Phase::Connected);
    let io =
        |what: &str, e: String| ClientError::Unreachable(format!("{what}: {e}"), ErrorKind::Other);
    // No limit: a deadline far past any change (a dead-man waits at most hours).
    let deadline = t0 + limit.unwrap_or(Duration::from_secs(30 * 24 * 3600));
    let spent = |what: &str| {
        let l = limit.unwrap_or_default();
        io(
            what,
            format!(
                "no answer within {} ms (the connect took it all)",
                l.as_millis()
            ),
        )
    };
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(spent("send"));
    }
    let mut w = stream.try_clone().map_err(|e| io("clone", e.to_string()))?;
    let sent = if limit.is_some() {
        write_frame(
            &mut DeadlineWriter::new(&mut w, deadline),
            &req.to_json(),
            REQUEST_MAX,
        )
    } else {
        write_frame(&mut w, &req.to_json(), REQUEST_MAX)
    };
    if let Err(e) = sent {
        // A helper that refuses the peer or is busy answers and closes before it reads: the send fails, and the answer
        // is here already.
        return delivered(&stream)
            .and_then(|line| answer(&line, req).ok())
            .ok_or_else(|| io("send", e.to_string()));
    }
    mark(Phase::RequestWritten);
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(spent("read"));
    }
    let mut r = BufReader::new(DeadlineReader::new(stream, left));
    // A closed connection or an error shows here as an empty buffer or an Err; `read_frame` reports it.
    if r.fill_buf().is_ok_and(|b| !b.is_empty()) {
        mark(Phase::FirstByte);
    }
    let line = read_frame(&mut r, RESPONSE_MAX)
        .map_err(|e| io("read", e.to_string()))?
        .ok_or_else(|| io("read", "the helper closed the connection".to_string()))?;
    mark(Phase::ResponseComplete);
    answer(&line, req)
}

/// The line that is in the socket now, with no wait.
fn delivered(stream: &UnixStream) -> Option<String> {
    stream.set_nonblocking(true).ok()?;
    read_frame(&mut BufReader::new(stream), RESPONSE_MAX).ok()?
}

/// The response in `line`, when it answers `req`.
fn answer(line: &str, req: &Request) -> Result<Response, ClientError> {
    let v = json::parse(line).map_err(|e| ClientError::Bad(format!("response: {e}")))?;
    let resp = Response::from_json(&v).map_err(ClientError::Bad)?;
    // helperd refuses a peer (exit 4) or says it is busy (exit 5) before it reads the request: it has no id to echo.
    let unread = resp.id.is_empty()
        && matches!(
            resp.exit,
            crate::ExitCode::RefusedByPolicy | crate::ExitCode::StateConflict
        );
    if resp.id != req.id && !unread {
        return Err(ClientError::Bad(format!(
            "response id '{}' does not match request id '{}'",
            resp.id, req.id
        )));
    }
    Ok(resp)
}

#[cfg(test)]
mod patient_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bp-patient-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap_or_default();
        d.join("s.sock")
    }

    /// R11 (2026-12-14): a connect that does not return is given up at the limit. The stub stands in for a
    /// `connect(2)` that blocks (macOS refuses on a full backlog, so a real one cannot be made to block here).
    #[test]
    fn a_connect_that_hangs_is_given_up_at_the_limit() {
        let t = Instant::now();
        let r = within(Duration::from_millis(200), || {
            std::thread::sleep(Duration::from_secs(5));
            Err(std::io::Error::other("late"))
        });
        assert_eq!(r.err().map(|e| e.kind()), Some(ErrorKind::TimedOut));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        // Negative control: a connect that answers in time is passed through, success and error alike.
        let p = tmp("bounded");
        let l = UnixListener::bind(&p).unwrap_or_else(|e| panic!("{e}"));
        assert!(connect_bounded(&p, Duration::ZERO, Duration::from_secs(2)).is_ok());
        drop(l);
        let e = connect_bounded(
            &p.with_file_name("absent.sock"),
            Duration::ZERO,
            Duration::from_secs(2),
        );
        assert_eq!(e.err().map(|e| e.kind()), Some(ErrorKind::NotFound));
    }

    /// A socket file with no listener: bound, then dropped (the file stays). It waits until a connect is refused: a child that
    /// another test forks at that moment holds a copy of the listener until its exec, and a connect then goes through
    /// (a red gate, 2026-12-27).
    fn refusing(p: &std::path::Path) {
        drop(UnixListener::bind(p).unwrap_or_else(|e| panic!("{e}")));
        let t = Instant::now();
        while UnixStream::connect(p).is_ok() {
            assert!(t.elapsed() < Duration::from_secs(10), "still a listener");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_refused_connect_is_retried_until_a_late_listener_and_bounded_without_one() {
        // A socket file with no listener refuses: bound, then dropped (the file stays).
        let p = tmp("late");
        refusing(&p);
        let q = p.clone();
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            // Bound beside it and moved over it: between a delete and a bind the client would find no socket, and not wait.
            let n = q.with_extension("new");
            let l = UnixListener::bind(&n).unwrap_or_else(|e| panic!("{e}"));
            std::fs::rename(&n, &q).unwrap_or_else(|e| panic!("{e}"));
            // Bounded: a blocking accept hung the gate for 75 min under load (2026-12-17) when no connect came.
            l.set_nonblocking(true).unwrap_or_else(|e| panic!("{e}"));
            let t = Instant::now();
            while l.accept().is_err() && t.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        assert!(connect_patient(&p, REFUSED_RETRY).is_ok(), "late listener");
        let _ = late.join();
        // Negative controls: no budget refuses at once; with no listener at all the budget bounds the wait.
        let r = tmp("none");
        refusing(&r);
        let e = connect_patient(&r, Duration::ZERO).err().map(|e| e.kind());
        assert_eq!(e, Some(ErrorKind::ConnectionRefused));
        let t = Instant::now();
        assert!(connect_patient(&r, Duration::from_millis(300)).is_err());
        assert!(t.elapsed() < Duration::from_millis(600));
        // A missing socket is not a refusal: no wait.
        let t = Instant::now();
        assert!(connect_patient(&r.with_file_name("absent.sock"), REFUSED_RETRY).is_err());
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    fn req() -> Request {
        Request::new("c1".into(), "status", json::obj(vec![]), crate::Caller::Cli)
    }

    /// A listener that comes up after `after`, accepts one connection and never answers.
    fn mute(p: &std::path::Path, after: Duration) -> std::thread::JoinHandle<()> {
        refusing(p);
        let q = p.to_path_buf();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            let n = q.with_extension("new");
            let l = UnixListener::bind(&n).unwrap_or_else(|e| panic!("{e}"));
            std::fs::rename(&n, &q).unwrap_or_else(|e| panic!("{e}"));
            // Wait for the client with a deadline, never forever: on a busy box this thread can wake after the
            // client already gave up, and a blocking accept() then hung the test's join() (seen in CI 2026-12-15).
            let _ = l.set_nonblocking(true);
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                match l.accept() {
                    Ok((c, _)) => {
                        std::thread::sleep(Duration::from_secs(3));
                        drop(c);
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(_) => return,
                }
            }
        })
    }

    #[test]
    fn the_connect_retries_spend_from_the_calls_own_limit() {
        let limit = Duration::from_millis(1000);
        let p = tmp("slowconnect");
        let h = mute(&p, Duration::from_millis(600));
        let t = Instant::now();
        assert!(call_timeout(&p, &req(), Some(limit)).is_err(), "no answer");
        let took = t.elapsed();
        assert!(
            took < limit + Duration::from_millis(250),
            "the call took {took:?} with a {limit:?} limit"
        );
        let _ = h.join();
        // Negative control: a listener that is up at once gets the whole limit for its answer, not less.
        let q = tmp("quickconnect");
        let h = mute(&q, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        assert!(call_timeout(&q, &req(), Some(limit)).is_err());
        let took = t.elapsed();
        assert!(
            took >= limit - Duration::from_millis(50),
            "the answer's wait was cut short: {took:?}"
        );
        let _ = h.join();
    }

    /// A listener up at once that reads everything it is sent (until EOF or `hold`), then reports the byte count.
    fn reader(p: &std::path::Path, hold: Duration) -> std::thread::JoinHandle<usize> {
        let l = UnixListener::bind(p).unwrap_or_else(|e| panic!("{e}"));
        std::thread::spawn(move || {
            let Ok((mut c, _)) = l.accept() else { return 0 };
            let _ = c.set_read_timeout(Some(hold));
            let mut got = Vec::new();
            let _ = std::io::Read::read_to_end(&mut c, &mut got);
            got.len()
        })
    }

    #[test]
    fn a_call_whose_budget_is_spent_by_the_connect_sends_nothing() {
        // Round-2 #25 (2026-12-14): the connect took the whole limit. The request must not reach the helper (it
        // could run it), since the answer can no longer be waited for.
        let p = tmp("spent");
        let h = reader(&p, Duration::from_secs(2));
        let r = call_timeout(&p, &req(), Some(Duration::from_nanos(1)));
        assert!(r.is_err());
        assert_eq!(
            h.join().ok(),
            Some(0),
            "nothing was sent after the deadline"
        );
        // Negative control: with time left the request is sent (the reader sees the whole line).
        let q = tmp("unspent");
        let h = reader(&q, Duration::from_millis(300));
        assert!(call_timeout(&q, &req(), Some(Duration::from_millis(300))).is_err());
        assert!(
            h.join().ok().is_some_and(|n| n > 10),
            "the request was sent"
        );
    }

    #[test]
    fn a_peer_that_never_reads_cannot_hold_the_send_past_the_limit() {
        // Round-2 #25: a request bigger than the socket buffers, to a peer that accepts and never reads.
        let p = tmp("noread");
        let h = mute(&p, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(50));
        let mut big = req();
        big.args = json::obj(vec![("pad", json::s(&"x".repeat(60 * 1024)))]);
        let limit = Duration::from_millis(500);
        let t = Instant::now();
        let r = call_timeout(&p, &big, Some(limit));
        let took = t.elapsed();
        assert!(r.is_err());
        assert!(
            took < limit + Duration::from_millis(250),
            "the send took {took:?} with a {limit:?} limit"
        );
        let _ = h.join();
    }

    fn ask(verb: &str, args: json::Value) -> Request {
        Request::new("c1".into(), verb, args, crate::Caller::Cli)
    }

    #[test]
    fn every_read_verb_has_a_limit_and_no_change_has_one() {
        for v in crate::VERBS.iter().filter(|v| !v.surfaces.local) {
            let limit = timeout_for(&ask(v.name, json::obj(vec![])));
            let read = v.tier == crate::Tier::Observe;
            assert_eq!(limit.is_some(), read, "{}: {limit:?}", v.name);
        }
        // A wait for a job is longer than the wait the caller asked helperd for.
        for own in [1, 600, 3600] {
            let args = json::obj(vec![("timeout", json::n(own as f64))]);
            let limit = timeout_for(&ask("job.wait", args));
            assert!(limit > Some(Duration::from_secs(own)), "{own}: {limit:?}");
        }
    }

    /// One connection: read the request line, then answer it with `resp`.
    fn answers(p: &std::path::Path, resp: Response) -> std::thread::JoinHandle<()> {
        let l = UnixListener::bind(p).unwrap_or_else(|e| panic!("{e}"));
        std::thread::spawn(move || {
            let Ok((c, _)) = l.accept() else { return };
            let _ = read_frame(&mut BufReader::new(&c), REQUEST_MAX);
            let _ = write_frame(&mut &c, &resp.to_json(), RESPONSE_MAX);
        })
    }

    #[test]
    fn a_busy_helper_is_the_busy_answer_and_not_a_broken_contract() {
        // helperd answers these two before it reads the request, so it has no id to give back.
        let unread = |exit| Response {
            id: String::new(),
            exit,
            envelope: crate::Envelope::new("request", false),
        };
        for (name, exit, good) in [
            ("busy", crate::ExitCode::StateConflict, true),
            ("refused", crate::ExitCode::RefusedByPolicy, true),
            ("other", crate::ExitCode::Ok, false),
        ] {
            let p = tmp(name);
            let h = answers(&p, unread(exit));
            match call_timeout(&p, &req(), Some(Duration::from_secs(5))) {
                Ok(r) => assert!(good && r.exit == exit, "{name}: {:?}", r.exit),
                Err(e) => assert!(!good, "{name}: {e:?}"),
            }
            let _ = h.join();
        }
    }

    /// helperd says busy without reading the request, and closes. The answer counts, also when the close comes before the
    /// client's send or its read.
    #[test]
    fn a_busy_answer_from_a_peer_that_closed_at_once_is_read() {
        let p = tmp("busyclose");
        let l = UnixListener::bind(&p).unwrap_or_else(|e| panic!("{e}"));
        let rounds = 200;
        let h = std::thread::spawn(move || {
            for _ in 0..2 * rounds {
                let Ok((c, _)) = l.accept() else { return };
                let busy = Response {
                    id: String::new(),
                    exit: crate::ExitCode::StateConflict,
                    envelope: crate::Envelope::new("request", false),
                };
                let _ = write_frame(&mut &c, &busy.to_json(), RESPONSE_MAX);
            }
        });
        let mut lost = Vec::new();
        for limit in [Some(Duration::from_secs(5)), None] {
            for _ in 0..rounds {
                match call_timeout(&p, &req(), limit) {
                    Ok(r) => assert_eq!(r.exit, crate::ExitCode::StateConflict),
                    Err(e) => lost.push(format!("{e:?}")),
                }
            }
        }
        assert!(lost.is_empty(), "{} lost: {:?}", lost.len(), lost.first());
        let _ = h.join();
    }
}
