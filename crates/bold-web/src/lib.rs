//! bold-web: the BoldOS dashboard (`docs/history/architecture-v0.1.md` section 8, `docs/contract.md` "Dashboard"). It runs as
//! `_boldweb`, listens on `127.0.0.1:8480` and `[::1]:8480` only, and holds no privilege: it is a client of helperd's socket (the
//! web class). Std only. One thread per connection, at most `max_conns` at once; one request per connection.
//!
//! `http` (the strict parser), `guard` (Host and Origin), `session` (one-time links and sessions, no cookies),
//! `assets` (the embedded page and help), `api` (the routes and the verb list).

pub mod api;
pub mod assets;
pub mod guard;
pub mod http;
pub mod session;

use std::io::{BufReader, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

pub const PORT: u16 = bold_proto::paths::DASHBOARD_PORT;
pub const SOCKET: &str = bold_proto::paths::HELPER_SOCKET;
pub const DIR: &str = bold_proto::paths::WEB_DIR;
pub const LINKS: &str = bold_proto::paths::DASHBOARD_LINKS;

/// The time a client has to send its whole request, and to take the answer.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct Config {
    /// 8480 in production; 0 picks a free port (tests).
    pub port: u16,
    pub socket: PathBuf,
    /// `_boldweb`'s home: `sessions/` and `spent/`.
    pub dir: PathBuf,
    /// helperd's link records (`<state>/dashboard/links`).
    pub links: PathBuf,
    /// More allowed Host names (later the MagicDNS name).
    pub hosts: Vec<String>,
    pub max_conns: usize,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            port: PORT,
            socket: PathBuf::from(SOCKET),
            dir: PathBuf::from(DIR),
            links: PathBuf::from(LINKS),
            hosts: Vec::new(),
            max_conns: 32,
        }
    }
}

pub struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Bind `127.0.0.1:<port>` and `[::1]:<port>` (never another address) and serve each on a thread. The second one is
    /// there because `localhost` means `::1` first: a program that listens there would answer in the dashboard's name.
    /// When another program holds it already, the dashboard still runs at its printed address, and `boldos verify expose`
    /// is red.
    pub fn start(cfg: Config) -> Result<Server, String> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, cfg.port))
            .map_err(|e| format!("cannot listen on 127.0.0.1:{}: {e}", cfg.port))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let six = TcpListener::bind((Ipv6Addr::LOCALHOST, port))
            .map_err(|e| bold_proto::logeln!("bold-web: cannot listen on [::1]:{port}: {e}"))
            .ok();
        let store = session::Store::open(&cfg.dir, &cfg.links)
            .map_err(|e| format!("cannot use {}: {e}", cfg.dir.display()))?;
        let app = Arc::new(api::App {
            hosts: guard::Hosts::new(port, &cfg.hosts),
            store,
            socket: cfg.socket.clone(),
            seq: AtomicU64::new(1),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let max = cfg.max_conns.max(1);
        let active = Arc::new(AtomicUsize::new(0));
        let threads = std::iter::once(l)
            .chain(six)
            .map(|l| {
                let (app, st, active) = (app.clone(), st.clone(), active.clone());
                std::thread::spawn(move || accept_loop(&l, &app, &st, &active, max))
            })
            .collect();
        Ok(Server {
            port,
            stop,
            threads,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn wait(self) {
        for t in self.threads {
            let _ = t.join();
        }
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        let _ = TcpStream::connect((Ipv6Addr::LOCALHOST, self.port));
        self.wait();
    }
}

/// One connection's place under the cap. Dropping it frees the place, also when the request thread panics
/// or was never made.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `active` counts the connections of both addresses against one cap.
fn accept_loop(
    l: &TcpListener,
    app: &Arc<api::App>,
    stop: &AtomicBool,
    active: &Arc<AtomicUsize>,
    max: usize,
) {
    for conn in l.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut conn) = conn else { continue };
        if active.fetch_add(1, Ordering::SeqCst) >= max {
            active.fetch_sub(1, Ordering::SeqCst);
            let _ = conn.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = http::write_response(
                &mut conn,
                &http::Response::new(503, "text/plain; charset=utf-8", "busy\n"),
            );
            continue;
        }
        let (app, slot) = (app.clone(), Slot(active.clone()));
        // A thread that cannot be made drops the closure, and with it the slot and the connection: no panic.
        let spawned = std::thread::Builder::new().spawn(move || {
            let _slot = slot;
            serve(&app, conn);
        });
        if let Err(e) = spawned {
            bold_proto::logeln!("bold-web: no thread for a connection: {e}");
        }
    }
}

fn serve(app: &api::App, conn: TcpStream) {
    let _ = conn.set_write_timeout(Some(WRITE_TIMEOUT));
    let Ok(mut w) = conn.try_clone() else { return };
    // The whole request within READ_TIMEOUT, not each read (a client that sends a byte a second).
    let mut r = BufReader::new(bold_proto::wire::DeadlineReader::new(conn, READ_TIMEOUT));
    let (line, resp) = match http::read_request(&mut r) {
        Ok(None) => return,
        Ok(Some(req)) => {
            let resp = app.handle(&req, bold_proto::time::now_ms());
            (format!("{} {}", req.method, req.path), resp)
        }
        Err(refusal) => (
            "-".to_string(),
            http::Response::new(
                refusal.status,
                "text/plain; charset=utf-8",
                format!("{}\n", refusal.why),
            ),
        ),
    };
    // The response first: a log line that cannot be written (the launchd stderr file on a full disk, a closed
    // pipe) must never cost the client its answer. `logeln!` drops a failed write; the old `eprintln!` panicked
    // here and every 4xx and 5xx got no response (the test Mac, 2026-12-11).
    let _ = http::write_response(&mut w, &resp);
    let _ = w.flush();
    let _ = w.shutdown(Shutdown::Both);
    // One line per refused or failed request: method, path, status. Never a header or a body (a token or a
    // passphrase). A served request writes nothing: a page polled every second would be 86,400 lines a day.
    if resp.status >= 400 {
        bold_proto::logeln!("bold-web: {line} {}", resp.status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request thread that panics still frees its place under the cap.
    #[test]
    fn a_panicking_request_thread_frees_its_slot() {
        let active = Arc::new(AtomicUsize::new(2));
        let slot = Slot(active.clone());
        let t = std::thread::spawn(move || {
            let _slot = slot;
            panic!("a verb panicked");
        });
        assert!(t.join().is_err());
        assert_eq!(active.load(Ordering::SeqCst), 1);
    }
}
