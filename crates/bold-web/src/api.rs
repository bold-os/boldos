//! One request to one answer. Order: the Host allowlist (421), then for a `POST` the Origin (403) and the JSON
//! content type (415), then the route. `/api/call` needs a session (401), a verb on the dashboard's list (403) and
//! arguments that pass the verb table (400); only then does bold-web call helperd, as the web class.
//!
//! bold-web passes verb names and the table's ids, enums and numbers. It never builds a path or a command.

use crate::assets;
use crate::guard::Hosts;
use crate::http::{Request, Response};
use crate::session::{ClaimError, Store};
use bold_proto::client::{self, ClientError};
use bold_proto::json::{self, obj, s, Value};
use bold_proto::verb::{self, Tier};
use bold_proto::{Caller, ExitCode, Secret};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// The verb the dashboard may call through `/api/call`: marked `Web::Call` in the verb table (`Surfaces`), the one
/// list helperd also enforces for the web class. `dashboard.link` is `Web::SignIn`: only `/api/login` calls it.
/// `secret.resolve` returns a value, so it is never a dashboard verb (R1.3, a test).
pub fn dash_verb(name: &str) -> Option<&'static verb::Verb> {
    verb::find(name).filter(|v| v.surfaces.web == verb::Web::Call)
}

pub struct App {
    pub hosts: Hosts,
    pub store: Store,
    pub socket: PathBuf,
    pub seq: AtomicU64,
}

fn json_answer(status: u16, v: &Value) -> Response {
    Response::new(
        status,
        "application/json; charset=utf-8",
        json::to_string(v),
    )
}

fn err(status: u16, msg: &str) -> Response {
    json_answer(status, &obj(vec![("error", s(msg))]))
}

fn text(status: u16, msg: &str) -> Response {
    Response::new(status, "text/plain; charset=utf-8", format!("{msg}\n"))
}

/// A body that is one JSON object with only `allowed` keys.
fn body_obj(req: &Request, allowed: &[&str]) -> Result<Value, Response> {
    let text = std::str::from_utf8(&req.body).map_err(|_| err(400, "body is not UTF-8"))?;
    let v = json::parse(text).map_err(|_| err(400, "body is not JSON"))?;
    let Some(kv) = v.as_obj() else {
        return Err(err(400, "body must be a JSON object"));
    };
    if let Some((k, _)) = kv.iter().find(|(k, _)| !allowed.contains(&k.as_str())) {
        return Err(err(400, &format!("unknown key '{k}'")));
    }
    Ok(v)
}

fn plan_ok(p: &str) -> bool {
    (1..=96).contains(&p.len())
        && p.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

impl App {
    pub fn handle(&self, req: &Request, now_ms: i64) -> Response {
        let host = req.header("host").unwrap_or_default();
        if !self.hosts.host_ok(host) {
            return text(421, "this dashboard answers only to its own host name");
        }
        if req.method == "POST" {
            if !self.hosts.origin_ok(host, req.header("origin")) {
                return err(403, "a change needs the dashboard's own Origin");
            }
            let ct = req.header("content-type").unwrap_or_default();
            if !ct.to_ascii_lowercase().starts_with("application/json") {
                return err(415, "send application/json");
            }
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/" | "/index.html") => {
                Response::new(200, "text/html; charset=utf-8", assets::INDEX_HTML)
            }
            ("GET", "/app.js") => {
                Response::new(200, "text/javascript; charset=utf-8", assets::APP_JS)
            }
            ("GET", "/style.css") => {
                Response::new(200, "text/css; charset=utf-8", assets::STYLE_CSS)
            }
            ("GET", "/favicon.svg") => Response::new(200, "image/svg+xml", assets::FAVICON_SVG),
            ("GET", "/apple-touch-icon.png") => {
                Response::new(200, "image/png", assets::APPLE_TOUCH_ICON_PNG)
            }
            ("GET", "/llms.txt") => {
                Response::new(200, "text/plain; charset=utf-8", assets::llms_txt())
            }
            ("GET", p) if p.starts_with("/help/") => self.help(&p["/help/".len()..]),
            ("POST", "/api/claim") => self.claim(req, now_ms),
            ("POST", "/api/login") => self.login(req, now_ms),
            ("POST", "/api/logout") => {
                if !self.store.check(req.header("authorization"), now_ms) {
                    return err(401, "no session");
                }
                self.store.end(req.header("authorization"));
                json_answer(200, &obj(vec![("ok", json::b(true))]))
            }
            ("POST", "/api/call") => self.call(req, now_ms),
            (_, p) if p.starts_with("/api/") => err(405, "use POST"),
            _ => text(404, "not found"),
        }
    }

    fn help(&self, name: &str) -> Response {
        let (base, md) = match name.strip_suffix(".md") {
            Some(b) => (b, true),
            None => (name, false),
        };
        let Some((title, body)) = assets::help(base) else {
            return text(404, "no such help page");
        };
        if md {
            Response::new(200, "text/markdown; charset=utf-8", body)
        } else {
            Response::new(
                200,
                "text/html; charset=utf-8",
                assets::render_help(title, body),
            )
        }
    }

    fn session_answer(&self, now_ms: i64) -> Response {
        match self.store.new_session(now_ms) {
            Ok(t) => json_answer(200, &obj(vec![("session", s(&t))])),
            Err(e) => err(503, &format!("cannot open a session: {e}")),
        }
    }

    fn spend(&self, token: &str, now_ms: i64) -> Response {
        match self.store.spend_link(token, now_ms) {
            Ok(()) => self.session_answer(now_ms),
            Err(e @ ClaimError::Io(_)) => err(503, &e.text()),
            Err(e) => err(403, &e.text()),
        }
    }

    fn claim(&self, req: &Request, now_ms: i64) -> Response {
        let v = match body_obj(req, &["token"]) {
            Ok(v) => v,
            Err(r) => return r,
        };
        self.spend(&v.str_of("token").unwrap_or_default(), now_ms)
    }

    fn helper(
        &self,
        verb: &str,
        args: Value,
        plan: Option<String>,
        pass: Option<String>,
    ) -> Result<bold_proto::Response, Response> {
        let id = format!("web-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let req = bold_proto::Request {
            plan,
            passphrase: pass.map(Secret::new),
            ..bold_proto::Request::new(id, verb, args, Caller::Dashboard)
        };
        client::call_timeout(&self.socket, &req, client::timeout_for(&req)).map_err(|e| {
            let msg = match e {
                ClientError::Unreachable(m, _) => format!("helperd did not answer: {m}"),
                ClientError::Bad(m) => format!("helperd answered outside the contract: {m}"),
            };
            json_answer(
                502,
                &obj(vec![
                    ("exit", json::n(ExitCode::HelperUnreachable.code())),
                    ("error", s(&msg)),
                ]),
            )
        })
    }

    /// Sign in with the approval passphrase: helperd checks it on `dashboard.link` and mints a one-time link,
    /// which bold-web spends at once.
    fn login(&self, req: &Request, now_ms: i64) -> Response {
        let v = match body_obj(req, &["passphrase"]) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let Some(pass) = v
            .str_of("passphrase")
            .filter(|p| !p.is_empty() && p.len() <= 256)
        else {
            return err(400, "a passphrase of 1 to 256 bytes is needed");
        };
        let resp = match self.helper("dashboard.link", obj(vec![]), None, Some(pass)) {
            Ok(r) => r,
            Err(r) => return r,
        };
        if resp.exit != ExitCode::Ok {
            let mut a = obj(vec![
                ("exit", json::n(resp.exit.code())),
                (
                    "error",
                    s(resp.envelope.error.as_deref().unwrap_or("sign-in refused")),
                ),
            ]);
            if let Some(h) = &resp.envelope.suggestion {
                a.set("suggestion", s(h));
            }
            return json_answer(403, &a);
        }
        let token = resp
            .envelope
            .data
            .as_ref()
            .and_then(|d| d.str_of("token"))
            .unwrap_or_default();
        self.spend(&token, now_ms)
    }

    fn call(&self, req: &Request, now_ms: i64) -> Response {
        if !self.store.check(req.header("authorization"), now_ms) {
            return err(401, "sign in first");
        }
        let v = match body_obj(req, &["verb", "args", "plan", "passphrase"]) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let name = v.str_of("verb").unwrap_or_default();
        let Some(spec) = dash_verb(&name) else {
            return err(403, "the dashboard does not call that verb");
        };
        let args = v.get("args").cloned().unwrap_or_else(|| obj(vec![]));
        if let Err(e) = verb::validate_args(spec, &args) {
            return err(400, &e);
        }
        let plan = match v.get("plan") {
            None | Some(Value::Null) => None,
            Some(p) => match p.as_str() {
                Some(p) if plan_ok(p) => Some(p.to_string()),
                _ => return err(400, "bad plan id"),
            },
        };
        // helperd can raise a reversible verb to Tier 2 for this call, and it alone knows when.
        let pass = match v.get("passphrase") {
            None | Some(Value::Null) => None,
            Some(p) => match p.as_str() {
                Some(p) if spec.tier != Tier::Observe && !p.is_empty() && p.len() <= 256 => {
                    Some(p.to_string())
                }
                _ => return err(
                    400,
                    "a passphrase of 1 to 256 bytes goes only with a verb that changes something",
                ),
            },
        };
        match self.helper(&name, args, plan, pass) {
            Ok(r) => json_answer(200, &r.to_json()),
            Err(r) => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::dash_verb;

    /// R1.3 safety rule 2: the web class never gets a value. helperd refuses `secret.resolve` to it as well.
    /// Sign-in's own verb and the person-only verbs are not on the list either.
    #[test]
    fn the_dashboard_never_calls_secret_resolve() {
        for name in [
            "secret.resolve",
            "dashboard.link",
            "approval.ok",
            "uninstall",
            "lifeboat.arm",
        ] {
            assert!(dash_verb(name).is_none(), "{name}");
        }
        assert!(dash_verb("status").is_some() && dash_verb("app.remove").is_some());
        for name in ["apple.signin", "apple.signin.allow", "apple.signin.deny"] {
            assert!(
                dash_verb(name).is_some(),
                "{name}: the Apple sign-in screen calls it"
            );
        }
    }
}
