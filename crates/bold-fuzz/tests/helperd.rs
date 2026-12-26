//! helperd end to end under fuzz and stress: a real server on a real Unix socket in a temp directory, the fixture
//! modules of `bold-helperd`, and a fake for every tool it may run (supervisor client, launchctl, curl, tar,
//! ditto, codesign, plutil, ps, sw_vers, sysctl, lsof, ipconfig, pkgutil, installer, tailscale). Nothing here
//! runs a real tool or writes outside the temp root.
//!
//! Contract checked on every case: helperd does not die; every complete request line gets exactly one answer,
//! in the contract, with a known exit code; a line that is not a request, an unknown verb or bad args is exit
//! 64; no verb panics; a planted `fuzz-escape` path is never created; Tier 0 answers on a fresh connection.

use bold_fuzz::{mutate, mutate_json, text, Fuzz, Rng};
use bold_helperd::{Config, Server};
use bold_proto::json::{self, obj, s, Value};
use bold_proto::verb::{self, Tier, VERBS};
use bold_proto::wire::REQUEST_MAX;
use bold_proto::{client, ExitCode, Request, Response};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

struct Rig {
    root: PathBuf,
    server: Option<Server>,
}

fn exe(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Rig {
    fn start(tweak: impl FnOnce(&mut Config)) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bfh{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "state/registry",
            "var/boldos/sup/logs/demo",
            "boldos",
            "staging",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("state/registry/registry.json"),
            r#"{"format":1,"rows":[{"id":"demo"},{"id":"quiet"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("var/boldos/sup/logs/demo/current"),
            "2026-12-11 10:00:00.000000000 hello\n",
        )
        .unwrap();
        std::fs::write(root.join("rowstate"), "running").unwrap();
        std::fs::write(root.join("console"), "").unwrap();
        let r = root.display();
        // Every tool: record the argv, fail.
        let tool = root.join("fake-tool");
        exe(
            &tool,
            &format!("#!/bin/sh\necho \"$0 $*\" >> '{r}/tools.log'\nexit 1\n"),
        );
        // The supervisor client: `restart` sleeps `<root>/sleep` seconds (0 unless a test sets it).
        let sup = root.join("fake-sup");
        exe(
            &sup,
            &format!(
                "#!/bin/sh\necho \"$1 $2\" >> '{r}/sup.log'\ncase \"$1\" in\n  status) printf '{{\"ok\":true,\"children\":[{{\"id\":\"demo\",\"state\":\"%s\",\"why\":\"\"}}]}}\\n' \"$(cat '{r}/rowstate')\";;\n  restart) sleep \"$(cat '{r}/sleep' 2>/dev/null || echo 0)\"; echo running > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  start) echo running > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  stop) echo stopped > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  *) echo '{{\"ok\":true}}';;\nesac\nexit 0\n"
            ),
        );
        let modules =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../bold-helperd/tests/fixtures/modules");
        let mut cfg = Config::under(&root, &modules);
        cfg.test_mode = true;
        cfg.catalog = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog");
        cfg.script_timeout = Duration::from_secs(10);
        cfg.sup_exe = sup;
        cfg.staging = root.join("staging");
        cfg.boldos_root = root.join("boldos");
        cfg.console = root.join("console");
        cfg.svc_settle = Duration::from_millis(300);
        cfg.read_deadline = Duration::from_secs(2);
        for t in [
            &mut cfg.curl,
            &mut cfg.tar,
            &mut cfg.ditto,
            &mut cfg.codesign,
            &mut cfg.plutil,
            &mut cfg.ps,
            &mut cfg.sw_vers,
            &mut cfg.sysctl,
            &mut cfg.launchctl,
            &mut cfg.lsof,
            &mut cfg.ipconfig,
            &mut cfg.pkgutil,
            &mut cfg.installer,
            &mut cfg.mdexclude,
        ] {
            *t = tool.clone();
        }
        cfg.tailscale = vec![tool.clone()];
        cfg.update_soak = Duration::from_millis(100);
        cfg.update_health = Duration::from_millis(100);
        cfg.update_return = Duration::from_millis(100);
        cfg.survive_wait = Duration::from_millis(200);
        cfg.survive_poll = Duration::from_millis(50);
        tweak(&mut cfg);
        let server = Server::start(cfg).unwrap().reconciled();
        let rig = Rig {
            root,
            server: Some(server),
        };
        rig.as_class("owner");
        rig
    }

    fn sock(&self) -> PathBuf {
        self.server.as_ref().unwrap().socket()
    }

    fn as_class(&self, class: &str) {
        let state = self.root.join("state");
        let uid = std::fs::metadata(&state).unwrap().uid();
        std::fs::write(state.join("test-uid-map"), format!("{uid} {class}\n")).unwrap();
    }

    fn call(&self, verb: &str, args: Value) -> Response {
        let req = Request {
            id: format!("f{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.sock(), &req).unwrap_or_else(|e| panic!("{verb}: {e:?}"))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Places a traversal could reach from the state root with the dictionary's `../../../../fuzz-escape`.
fn escapes(root: &Path) -> Vec<PathBuf> {
    let mut v = vec![
        PathBuf::from("/tmp/fuzz-escape"),
        PathBuf::from("/tmp/fuzz-escape.json"),
        std::env::temp_dir().join("fuzz-escape"),
        std::env::temp_dir().join("fuzz-escape.json"),
    ];
    let mut p = root.to_path_buf();
    for _ in 0..4 {
        v.push(p.join("fuzz-escape"));
        v.push(p.join("fuzz-escape.json"));
        if !p.pop() {
            break;
        }
    }
    v
}

/// A request line for `v` with good args, as JSON.
fn good_request(v: &verb::Verb) -> Value {
    let args: Vec<(&str, Value)> = v
        .args
        .iter()
        .filter(|a| a.required)
        .map(|a| {
            let val = match a.kind {
                verb::ArgKind::Id(verb::IdKind::Model) => s("llama3.2:1b"),
                verb::ArgKind::Id(verb::IdKind::Row) => s("demo"),
                verb::ArgKind::Id(verb::IdKind::Module) => s("power"),
                verb::ArgKind::Id(verb::IdKind::Host) => s("lab-1"),
                verb::ArgKind::Id(verb::IdKind::Subject) => s("agent:claude"),
                verb::ArgKind::Id(verb::IdKind::Source) => s("github:someone/bold-x"),
                verb::ArgKind::Id(verb::IdKind::Sha256) => s(&"ab".repeat(32)),
                verb::ArgKind::Id(verb::IdKind::Scope) => s("all"),
                verb::ArgKind::Id(_) => s("ollama"),
                verb::ArgKind::Enum(l) => s(l[0]),
                verb::ArgKind::Int { min, .. } | verb::ArgKind::Secs { min, .. } => {
                    json::n(min as f64)
                }
                verb::ArgKind::Bool => json::b(false),
                verb::ArgKind::Cursor => s("c1:helperd=1.2"),
                verb::ArgKind::SecretBytes { .. } => s("sk-fuzz-0123456789abcdef"),
                verb::ArgKind::Json { .. } => json::obj(vec![("v", json::n(1.0))]),
            };
            (a.name, val)
        })
        .collect();
    obj(vec![
        ("v", json::n(1)),
        ("id", s("x1")),
        ("verb", s(v.name)),
        ("args", obj(args)),
        ("plan", Value::Null),
        ("caller", s("cli")),
    ])
}

/// What an answer to one line must be, from the line alone: `Some(64)` when the line is not a request, names no
/// verb in the table, or has bad args; `None` when the verb decides.
fn expect_for(line: &[u8]) -> Option<ExitCode> {
    let Ok(t) = std::str::from_utf8(line) else {
        return Some(ExitCode::Usage);
    };
    let Ok(v) = json::parse(t) else {
        return Some(ExitCode::Usage);
    };
    let Ok(r) = Request::from_json(&v) else {
        return Some(ExitCode::Usage);
    };
    match verb::find(&r.verb) {
        None => Some(ExitCode::Usage),
        Some(spec) if verb::validate_args(spec, &r.args).is_err() => Some(ExitCode::Usage),
        _ => None,
    }
}

/// Send `bytes` on a fresh connection, close the write side, and read every answer line.
fn exchange(sock: &Path, bytes: &[u8], wait: Duration) -> Result<Vec<String>, String> {
    let mut c = UnixStream::connect(sock).map_err(|e| format!("connect: {e}"))?;
    c.set_read_timeout(Some(wait)).unwrap();
    c.set_write_timeout(Some(wait)).unwrap();
    // A write error is fine: helperd may close after an oversized line before reading the rest.
    let _ = c.write_all(bytes);
    let _ = c.shutdown(std::net::Shutdown::Write);
    let mut out = Vec::new();
    let mut r = BufReader::new(c);
    loop {
        let mut line = String::new();
        match r.read_line(&mut line) {
            Ok(0) => return Ok(out),
            Ok(_) => out.push(line),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Ok(out),
            Err(e) => return Err(format!("read: {e} after {} answers", out.len())),
        }
    }
}

/// The lines helperd will answer, and the answer each must have when the line alone decides it.
fn framed(bytes: &[u8]) -> Vec<Option<ExitCode>> {
    let mut want = Vec::new();
    let mut rest = bytes;
    loop {
        match rest.iter().position(|&c| c == b'\n') {
            Some(n) if n > REQUEST_MAX => {
                want.push(Some(ExitCode::Usage));
                return want;
            }
            Some(n) => {
                want.push(expect_for(&rest[..n]));
                rest = &rest[n + 1..];
            }
            None if rest.len() > REQUEST_MAX => {
                want.push(Some(ExitCode::Usage));
                return want;
            }
            None => return want,
        }
    }
}

fn check_answers(bytes: &[u8], got: &[String]) -> Result<String, String> {
    let want = framed(bytes);
    if got.len() != want.len() {
        return Err(format!(
            "{} answers for {} framed lines",
            got.len(),
            want.len()
        ));
    }
    let mut label = String::new();
    for (line, w) in got.iter().zip(&want) {
        let v = json::parse(line.trim_end_matches('\n'))
            .map_err(|e| format!("answer is not JSON: {e}"))?;
        let r = Response::from_json(&v).map_err(|e| format!("answer outside the contract: {e}"))?;
        if let Some(e) = &r.envelope.error {
            if e.contains("panicked") {
                return Err(format!("a verb panicked: {e}"));
            }
        }
        if let Some(w) = w {
            if r.exit != *w {
                return Err(format!(
                    "exit {} where the line alone says {}",
                    r.exit.code(),
                    w.code()
                ));
            }
        }
        label.push_str(&format!("{}:{} ", r.envelope.action, r.exit.code()));
    }
    Ok(label)
}

/// The corpus: a good request for every verb, plus framing shapes.
fn socket_seeds() -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = VERBS
        .iter()
        .map(|v| {
            let mut b = text(&good_request(v));
            b.push(b'\n');
            b
        })
        .collect();
    out.push(b"\n".to_vec());
    out.push(b"{\"v\":1}".to_vec());
    out.push(b"{\"v\":1,\"id\":\"a\",\"verb\":\"status\",\"args\":{},\"plan\":\"../../../../fuzz-escape\",\"caller\":\"cli\"}\n".to_vec());
    out
}

/// The socket fuzz target. Tier 1 and 2 verbs run too: their tools are fakes and the modules are fixtures.
#[test]
fn helperd_socket() {
    let rig = Arc::new(Rig::start(|_| {}));
    let r2 = rig.clone();
    let n = std::sync::atomic::AtomicU64::new(0);
    Fuzz::new("helperd_socket")
        .seeds(socket_seeds())
        .budget(Duration::from_secs(30))
        .fraction(8)
        .generator(|rng: &mut Rng, corpus: &[Vec<u8>]| {
            let seed = rng.pick(corpus).clone();
            let mut b = match rng.below(5) {
                0 | 1 => {
                    let t = String::from_utf8_lossy(&seed);
                    match json::parse(t.trim_end()) {
                        Ok(v) => {
                            let mut b = text(&mutate_json(rng, &v));
                            b.push(b'\n');
                            b
                        }
                        Err(_) => mutate(rng, &seed, corpus, 80_000),
                    }
                }
                2 => {
                    // Several lines on one connection, some cut short.
                    let mut b = Vec::new();
                    for _ in 0..1 + rng.below(3) {
                        let one: &Vec<u8> = rng.pick(corpus);
                        b.extend_from_slice(one);
                    }
                    b.truncate(rng.below(b.len() + 1).max(b.len() / 2));
                    b
                }
                3 if rng.one_in(8) => {
                    // An oversized line.
                    let mut b = seed.clone();
                    b.extend(std::iter::repeat_n(b'a', REQUEST_MAX + rng.below(10)));
                    if rng.one_in(2) {
                        b.push(b'\n');
                    }
                    b
                }
                _ => mutate(rng, &seed, corpus, 80_000),
            };
            if b.len() > 200_000 {
                b.truncate(200_000);
            }
            b
        })
        .run(move |b| {
            let i = n.fetch_add(1, Ordering::Relaxed);
            r2.as_class(if i % 5 == 4 { "web" } else { "owner" });
            let got = exchange(&r2.sock(), b, Duration::from_secs(25))?;
            let label = check_answers(b, &got)?;
            for p in escapes(&r2.root) {
                if p.exists() {
                    return Err(format!(
                        "{} exists: a write escaped the temp root",
                        p.display()
                    ));
                }
            }
            if i.is_multiple_of(25) {
                r2.as_class("owner");
                let t = Instant::now();
                let st = r2.call("status", obj(vec![]));
                if st.exit != ExitCode::Ok || t.elapsed() > Duration::from_secs(5) {
                    return Err(format!(
                        "status after the case: exit {} in {:?}",
                        st.exit.code(),
                        t.elapsed()
                    ));
                }
            }
            Ok(label.chars().take(60).collect())
        });
}

/// Many clients at once send random lines; helperd answers every complete line and stays up.
#[test]
fn many_concurrent_clients() {
    let rig = Arc::new(Rig::start(|_| {}));
    let seeds = Arc::new(socket_seeds());
    let per = (bold_fuzz::iters() / 100).clamp(5, 2000);
    let threads: Vec<_> = (0..32u64)
        .map(|t| {
            let (rig, seeds) = (rig.clone(), seeds.clone());
            std::thread::spawn(move || {
                let mut rng = Rng::new(bold_fuzz::case_seed(0xC0C0, t));
                for _ in 0..per {
                    let seed = rng.pick(&seeds).clone();
                    let mut b = mutate(&mut rng, &seed, &seeds, 20_000);
                    // Keep these Tier 0 or refused, so no client waits on another's lock.
                    if let Some(v) = std::str::from_utf8(&b)
                        .ok()
                        .and_then(|t| json::parse(t.trim_end()).ok())
                        .and_then(|v| Request::from_json(&v).ok())
                        .and_then(|r| verb::find(&r.verb))
                    {
                        if v.tier != Tier::Observe {
                            b = b"{\"v\":1,\"id\":\"s\",\"verb\":\"status\",\"args\":{},\"plan\":null,\"caller\":\"cli\"}\n".to_vec();
                        }
                    }
                    let got = exchange(&rig.sock(), &b, Duration::from_secs(20)).unwrap();
                    if let Err(e) = check_answers(&b, &got) {
                        panic!("client {t}: {e}\n  input: {}", String::from_utf8_lossy(&b));
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(rig.call("status", obj(vec![])).exit, ExitCode::Ok);
    eprintln!(
        "fuzz many_concurrent_clients: {} requests from 32 clients",
        32 * per
    );
}

/// Slow clients (one byte at a time, never a newline) do not block Tier 0, and each is cut at the line deadline.
#[test]
fn slowloris_does_not_block_tier_0() {
    let rig = Rig::start(|c| c.read_deadline = Duration::from_millis(1500));
    let slow: Vec<UnixStream> = (0..48)
        .map(|_| {
            let mut c = UnixStream::connect(rig.sock()).unwrap();
            c.write_all(b"{\"v\":").unwrap();
            c
        })
        .collect();
    let start = Instant::now();
    let mut worst = Duration::ZERO;
    while start.elapsed() < Duration::from_millis(1200) {
        for mut c in &slow {
            let _ = c.write_all(b" ");
        }
        let t = Instant::now();
        assert_eq!(rig.call("status", obj(vec![])).exit, ExitCode::Ok);
        worst = worst.max(t.elapsed());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        worst < Duration::from_secs(2),
        "status took {worst:?} with slow clients open"
    );
    // Past the deadline every slow client has been closed by helperd.
    std::thread::sleep(Duration::from_millis(1500));
    for mut c in slow {
        // macOS refuses a socket option (EINVAL) once the peer has closed: that is closed too.
        let mut b = [0u8; 16];
        let closed = c.set_read_timeout(Some(Duration::from_secs(2))).is_err()
            || match c.read(&mut b) {
                Ok(0) => true,
                Ok(_) => false,
                Err(e) => !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ),
            }
            || c.write_all(b" ").is_err();
        assert!(closed, "a slow client is still open past its deadline");
    }
}

/// An oversized line is answered with exit 64 and the connection closes; a 4 MiB stream does not hang helperd.
#[test]
fn oversized_and_truncated_frames() {
    let rig = Rig::start(|_| {});
    let big = vec![b'a'; 4 << 20];
    let got = exchange(&rig.sock(), &big, Duration::from_secs(20)).unwrap();
    assert_eq!(check_answers(&big, &got).map(|_| got.len()), Ok(1));
    let cut = b"{\"v\":1,\"id\":\"a\",\"verb\":\"status\"";
    assert!(exchange(&rig.sock(), cut, Duration::from_secs(5))
        .unwrap()
        .is_empty());
    let mut line = vec![b' '; REQUEST_MAX];
    line.push(b'\n');
    let got = exchange(&rig.sock(), &line, Duration::from_secs(5)).unwrap();
    assert_eq!(check_answers(&line, &got).map(|_| got.len()), Ok(1));
    assert_eq!(rig.call("status", obj(vec![])).exit, ExitCode::Ok);
}

/// While a Tier 1 job holds the single-flight lock, Tier 0 calls from many clients never wait for it, and a
/// second Tier 1 call answers exit 5 at once with the holder's txn.
#[test]
fn tier_0_never_waits_while_tier_1_holds_the_lock() {
    let rig = Arc::new(Rig::start(|_| {}));
    let rounds = (bold_fuzz::iters() / 1000).clamp(2, 50);
    for round in 0..rounds {
        std::fs::write(rig.root.join("sleep"), "3").unwrap();
        let holder = {
            let rig = rig.clone();
            std::thread::spawn(move || rig.call("svc.restart", obj(vec![("row", s("demo"))])))
        };
        // Wait until the job holds the lock: the supervisor fake has been called.
        let t = Instant::now();
        while std::fs::read_to_string(rig.root.join("sup.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("restart"))
            .nth(round as usize)
            .is_none()
        {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the job never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let barrier = Arc::new(Barrier::new(16));
        let readers: Vec<_> = (0..16)
            .map(|i| {
                let (rig, barrier) = (rig.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let calls: [(&str, Value); 6] = [
                        ("status", obj(vec![])),
                        ("app", obj(vec![])),
                        ("approval", obj(vec![])),
                        ("survive", obj(vec![])),
                        ("logs", obj(vec![("row", s("demo"))])),
                        ("job", obj(vec![("job", s("j_00000000"))])),
                    ];
                    let mut worst = Duration::ZERO;
                    for k in 0..12 {
                        let (verb, args) = &calls[(i + k) % calls.len()];
                        let t = Instant::now();
                        let r = rig.call(verb, args.clone());
                        assert_ne!(r.exit, ExitCode::StateConflict, "{verb} waited on the lock");
                        worst = worst.max(t.elapsed());
                    }
                    worst
                })
            })
            .collect();
        let second = rig.call("svc.stop", obj(vec![("row", s("demo"))]));
        assert_eq!(
            second.exit,
            ExitCode::StateConflict,
            "a second Tier 1 call while the lock is held"
        );
        for r in readers {
            let worst = r.join().unwrap();
            assert!(
                worst < Duration::from_millis(2500),
                "a Tier 0 call took {worst:?} under the lock"
            );
        }
        std::fs::write(rig.root.join("sleep"), "0").unwrap();
        let first = holder.join().unwrap();
        assert_ne!(first.exit, ExitCode::StateConflict, "the holder itself");
    }
    eprintln!("fuzz tier0_under_lock: {rounds} rounds, 16 readers x 12 calls each");
}
