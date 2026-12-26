//! bold-web against a real helperd in test mode, on loopback, end to end: the page and its headers, the Host and
//! Origin refusals, the one-time link spent once, no cookie auth, passphrase sign-in, a smuggled path, and an
//! unbuilt verb. helperd and bold-web run in this process; the test user's class comes from `test-uid-map`.

use bold_helperd::{approver, Class, Config as HConfig, Server as Helperd};
use bold_proto::client;
use bold_proto::json::{self, obj, Value};
use bold_proto::{Caller, ExitCode, Request};
use bold_web::{Config, Server};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

struct Rig {
    root: PathBuf,
    helperd: Option<Helperd>,
    web: Option<Server>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(w) = self.web.take() {
            w.stop();
        }
        if let Some(h) = self.helperd.take() {
            h.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn start() -> Rig {
        let root = std::env::temp_dir().join(format!("bwe{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../bold-helperd/tests/fixtures/modules");
        let mut hc = HConfig::under(&root.join("h"), &fixtures);
        hc.test_mode = true;
        let helperd = Helperd::start(hc).unwrap().reconciled();
        let state = root.join("h/state");
        let web = Server::start(Config {
            port: 0,
            socket: helperd.socket(),
            dir: root.join("web"),
            links: state.join("dashboard/links"),
            hosts: vec![],
            max_conns: 8,
        })
        .unwrap();
        let rig = Rig {
            root,
            helperd: Some(helperd),
            web: Some(web),
        };
        rig.as_class(Class::Web);
        rig
    }

    fn state(&self) -> PathBuf {
        self.root.join("h/state")
    }

    fn as_class(&self, c: Class) {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {}\n", c.name()),
        )
        .unwrap();
    }

    fn port(&self) -> u16 {
        self.web.as_ref().unwrap().port()
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port())
    }

    /// Send raw bytes; return (status, head, body).
    fn raw(&self, req: &[u8]) -> (u16, String, String) {
        let mut c = TcpStream::connect(("127.0.0.1", self.port())).unwrap();
        c.write_all(req).unwrap();
        let mut out = Vec::new();
        c.read_to_end(&mut out).unwrap();
        let text = String::from_utf8_lossy(&out).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, head.to_string(), body.to_string())
    }

    fn get(&self, path: &str, host: &str) -> (u16, String, String) {
        self.raw(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
    }

    /// A POST from the page: our Host and Origin, JSON, and the extra header lines given.
    fn post(&self, path: &str, body: &str, extra: &str) -> (u16, Value) {
        let h = self.host();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {h}\r\nOrigin: http://{h}\r\nContent-Type: application/json\r\n\
             {extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (st, _, b) = self.raw(req.as_bytes());
        (st, json::parse(&b).unwrap_or(Value::Null))
    }

    fn helper(&self, verb: &str, pass: Option<&str>) -> bold_proto::Response {
        let req = Request {
            id: "t1".into(),
            verb: verb.into(),
            args: obj(vec![]),
            plan: None,
            caller: Caller::Cli,
            tty: false,
            passphrase: pass.map(|p| bold_proto::Secret::new(p.into())),
            delegate: None,
        };
        client::call(&self.helperd.as_ref().unwrap().socket(), &req).unwrap()
    }
}

fn bearer(t: &str) -> String {
    format!("Authorization: Bearer {t}\r\n")
}

#[test]
fn the_dashboard_end_to_end() {
    let rig = Rig::start();
    let h = rig.host();

    // The page and its headers. No cookie, no CORS header, no framing.
    let (st, head, body) = rig.get("/", &h);
    assert_eq!(st, 200);
    assert!(body.contains("/app.js"));
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("content-security-policy: default-src 'self'"));
    assert!(lower.contains("x-frame-options: deny"));
    assert!(!lower.contains("set-cookie") && !lower.contains("access-control"));
    assert_eq!(rig.get("/llms.txt", &h).0, 200);
    // The app icon: the page links it, and both files answer with their own type.
    assert!(body.contains("/favicon.svg") && body.contains("/apple-touch-icon.png"));
    for (path, ctype, magic) in [
        ("/favicon.svg", "content-type: image/svg+xml", "<svg"),
        ("/apple-touch-icon.png", "content-type: image/png", "PNG"),
    ] {
        let (st, head, file) = rig.get(path, &h);
        assert_eq!(st, 200, "{path}");
        assert!(head.to_ascii_lowercase().contains(ctype), "{path}: {head}");
        assert!(file.contains(magic), "{path}");
    }
    assert!(rig.get("/help/start.md", &h).2.starts_with("# "));

    // Host allowlist (DNS rebinding).
    assert_eq!(rig.get("/", &format!("evil.example:{}", rig.port())).0, 421);

    // No session: refused.
    assert_eq!(rig.post("/api/call", r#"{"verb":"status"}"#, "").0, 401);

    // The owner mints a link with the CLI's verb; the web class without a passphrase may not.
    assert_eq!(
        rig.helper("dashboard.link", None).exit,
        ExitCode::RefusedByPolicy
    );
    rig.as_class(Class::Owner);
    let link = rig.helper("dashboard.link", None);
    rig.as_class(Class::Web);
    assert_eq!(link.exit, ExitCode::Ok);
    let data = link.envelope.data.unwrap();
    let token = data.str_of("token").unwrap();
    assert!(data
        .str_of("url")
        .unwrap()
        .ends_with(&format!("#claim={token}")));

    // The claim token works once.
    let claim = format!(r#"{{"token":"{token}"}}"#);
    let (st, v) = rig.post("/api/claim", &claim, "");
    assert_eq!(st, 200, "{v:?}");
    let session = v.str_of("session").unwrap();
    let (st, v) = rig.post("/api/claim", &claim, "");
    assert_eq!(st, 403);
    assert!(v.str_of("error").unwrap().contains("already used"));

    // The session goes in Authorization; the same token in a cookie counts for nothing.
    let (st, v) = rig.post(
        "/api/call",
        r#"{"verb":"status"}"#,
        &format!("Cookie: session={session}\r\n"),
    );
    assert_eq!(st, 401, "{v:?}");
    let (st, v) = rig.post("/api/call", r#"{"verb":"status"}"#, &bearer(&session));
    assert_eq!(st, 200);
    assert_eq!(v.get("exit").and_then(Value::as_i64), Some(0), "{v:?}");

    // The same call with a valid session: no Origin, a foreign Origin, or a rebound Host is refused.
    let call = |host: &str, origin: Option<&str>| {
        let o = origin.map_or(String::new(), |o| format!("Origin: {o}\r\n"));
        let req = format!(
            "POST /api/call HTTP/1.1\r\nHost: {host}\r\n{o}Content-Type: application/json\r\n\
             Authorization: Bearer {session}\r\nContent-Length: 17\r\n\r\n{{\"verb\":\"status\"}}"
        );
        rig.raw(req.as_bytes()).0
    };
    assert_eq!(call(&h, Some(&format!("http://{h}"))), 200);
    assert_eq!(call(&h, None), 403);
    assert_eq!(call(&h, Some("http://evil.example")), 403);
    let evil = format!("evil.example:{}", rig.port());
    assert_eq!(call(&evil, Some(&format!("http://{evil}"))), 421);

    // A smuggled path: in an argument, in a verb, in the URL.
    let (st, v) = rig.post(
        "/api/call",
        r#"{"verb":"logs","args":{"row":"../../etc/passwd"}}"#,
        &bearer(&session),
    );
    assert_eq!(st, 400, "{v:?}");
    for verb in [
        "approve",
        "dashboard.link",
        "approval.passphrase.set",
        "../status",
    ] {
        let (st, _) = rig.post(
            "/api/call",
            &format!(r#"{{"verb":"{verb}","args":{{}}}}"#),
            &bearer(&session),
        );
        assert_eq!(st, 403, "{verb}");
    }
    assert_eq!(rig.get("/help/../../etc/passwd", &h).0, 400);
    assert_eq!(rig.get("/help/%2e%2e/x", &h).0, 400);
    // A passphrase never rides with a verb that only reads.
    let (st, _) = rig.post(
        "/api/call",
        r#"{"verb":"status","passphrase":"x"}"#,
        &bearer(&session),
    );
    assert_eq!(st, 400);

    // `logs` and `svc.*` are built: an unknown row is a usage error from helperd, not "not built yet".
    for verb in ["logs", "svc.restart"] {
        let (st, v) = rig.post(
            "/api/call",
            &format!(r#"{{"verb":"{verb}","args":{{"row":"demo"}}}}"#),
            &bearer(&session),
        );
        assert_eq!(st, 200);
        let e = v
            .get("envelope")
            .and_then(|e| e.str_of("error"))
            .unwrap_or_default();
        assert!(!e.contains("does not implement"), "{verb}: {e}");
    }

    // Sign-in with the approval passphrase: unset, wrong, right.
    let (st, v) = rig.post("/api/login", r#"{"passphrase":"correct horse"}"#, "");
    assert_eq!(st, 403);
    assert!(v
        .str_of("error")
        .unwrap()
        .contains("no approval passphrase"));
    approver::set(&rig.state(), true, "correct horse").unwrap();
    assert_eq!(
        rig.post("/api/login", r#"{"passphrase":"wrong horse"}"#, "")
            .0,
        403
    );
    let (st, v) = rig.post("/api/login", r#"{"passphrase":"correct horse"}"#, "");
    assert_eq!(st, 200, "{v:?}");
    let s2 = v.str_of("session").unwrap();
    assert_ne!(s2, session);

    // A call that helperd raises to Tier 2 waits for a person; the same call with the passphrase runs.
    let raised = r#"{"verb":"module.repair","args":{"module":"disruptive"}"#;
    let (st, v) = rig.post("/api/call", &format!("{raised}}}"), &bearer(&s2));
    assert_eq!((st, v.get("exit").and_then(Value::as_i64)), (200, Some(3)));
    let (st, v) = rig.post(
        "/api/call",
        &format!(r#"{raised},"passphrase":"correct horse"}}"#),
        &bearer(&s2),
    );
    assert_eq!(st, 200, "{v:?}");
    assert_eq!(v.get("exit").and_then(Value::as_i64), Some(0), "{v:?}");

    // Sign-out ends the session.
    assert_eq!(rig.post("/api/logout", "{}", &bearer(&s2)).0, 200);
    assert_eq!(
        rig.post("/api/call", r#"{"verb":"status"}"#, &bearer(&s2))
            .0,
        401
    );
}
