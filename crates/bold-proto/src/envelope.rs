//! The helper wire format and the CLI envelope. Newline-delimited JSON on the helper socket.
//!
//! Request:  `{"v":1,"id":"..","verb":"app.install","args":{"id":..},"plan":null,"caller":"cli"}`
//! Response: `{"v":1,"id":"..","exit":0,"envelope":{...}}`

use crate::exit::ExitCode;
use crate::json::{self, arr, b, obj, s, Null, Value};
use crate::rec::{opt, req, Rec, Ty};
use crate::text_enum::text_enum;
use crate::verify::VerifyLine;
use crate::WIRE_VERSION;

text_enum!(Caller, name {
    Cli = "cli",
    Mcp = "mcp",
    Dashboard = "dashboard",
});

/// A secret on the wire: the approval passphrase or a delegate's token. `Debug` never prints it, and nothing writes it to a file,
/// an event, an audit line or an error (`docs/history/architecture-v0.1.md` section 2, "The human factor").
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: String) -> Secret {
        Secret(text)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub id: String,
    pub verb: String,
    pub args: Value,
    pub plan: Option<String>,
    pub caller: Caller,
    /// The client's stdin and stderr are a terminal. Only the root socket reads it: root on a TTY is a
    /// human factor (`docs/history/architecture-v0.1.md` section 2). Any other socket ignores it.
    pub tty: bool,
    /// The approval passphrase. On `approval.passphrase.set` it is the new passphrase; on any other Tier 2
    /// verb it is the human factor, which helperd checks against `approval.hash` (bold-web forwards it).
    pub passphrase: Option<Secret>,
    /// A delegate's token (`docs/parts/helperd.md`, "Delegates"): the CLI and the MCP server send it from
    /// `BOLD_DELEGATE_TOKEN`, and only on a verb that a delegate may call (`Surfaces::delegate`). helperd keeps its
    /// SHA-256 only, and writes the token to no file, event, audit line or error.
    pub delegate: Option<Secret>,
}

/// The keys a request may hold. Anything else is refused: a request has no unknown keys.
pub(crate) static REQUEST: Rec = Rec {
    name: "request",
    title: "A helper request, one JSON line on the socket",
    open: false,
    fields: &[
        req("v", Ty::IntConst(1), "Wire version."),
        req("id", Ty::Str, "Caller-chosen request id, echoed in the response."),
        req("verb", Ty::VerbEnum, "A name from the verb table."),
        req("args", Ty::Map, "Arguments, checked per verb against the verb table."),
        opt("plan", Ty::Str, "Plan id to apply, or null.").nullable(),
        req("caller", Ty::Enum(&Caller::NAMES), "Audit label only. Authority comes from the socket the request arrived on."),
        opt("tty", Ty::Bool, "The client's stdin and stderr are a terminal. Only the root socket reads it."),
        opt("passphrase", Ty::Str, "The approval passphrase: the new one for approval.passphrase.set, else the human factor of a Tier 2 call. Never logged."),
        opt("delegate", Ty::Str, "A delegate's token (BOLD_DELEGATE_TOKEN), sent only on a verb a delegate may call (approval.ok). helperd keeps its SHA-256 only. Never logged."),
    ],
};

impl Request {
    /// A call with no plan, no secret and no terminal. A caller that has one of them sets it with struct update.
    pub fn new(id: String, verb: &str, args: Value, caller: Caller) -> Request {
        Request {
            id,
            verb: verb.to_string(),
            args,
            plan: None,
            caller,
            tty: false,
            passphrase: None,
            delegate: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("v", json::n(WIRE_VERSION as f64)),
            ("id", s(&self.id)),
            ("verb", s(&self.verb)),
            ("args", self.args.clone()),
            ("plan", json::opt_s(&self.plan)),
            ("caller", s(self.caller.name())),
        ]);
        if self.tty {
            o.set("tty", b(true));
        }
        if let Some(p) = &self.passphrase {
            o.set("passphrase", s(p.expose()));
        }
        if let Some(d) = &self.delegate {
            o.set("delegate", s(d.expose()));
        }
        o
    }

    pub fn from_json(v: &Value) -> Result<Request, String> {
        crate::check_wire(v, "request")?;
        if let Some(k) = REQUEST.unknown_keys(v).next() {
            return Err(format!("request: unknown key '{k}'"));
        }
        let keys: Vec<&str> = v
            .as_obj()
            .into_iter()
            .flatten()
            .map(|(k, _)| k.as_str())
            .collect();
        if let Some(k) = keys
            .iter()
            .enumerate()
            .find_map(|(i, k)| keys[..i].contains(k).then_some(k))
        {
            return Err(format!("request: key '{k}' is given twice"));
        }
        let caller = v
            .str_of("caller")
            .and_then(|c| Caller::parse(&c))
            .ok_or("bad caller")?;
        // The plan names a file under the state root in helperd: it is an id like every argument, or null.
        let plan = match v.get("plan") {
            None | Some(Value::Null) => None,
            Some(Value::Str(p)) if crate::verb::plan_id_ok(p) => Some(p.clone()),
            Some(_) => return Err("request: plan must be a plan id or null".to_string()),
        };
        let verb = v.str_of("verb").ok_or("missing verb")?;
        let args = v.get("args").cloned().unwrap_or(obj(vec![]));
        Ok(Request {
            id: v.str_of("id").ok_or("missing id")?,
            verb,
            args,
            plan,
            caller,
            tty: v.field("tty").and_then(Value::as_bool).unwrap_or(false),
            passphrase: v.str_of("passphrase").map(Secret::new),
            delegate: v.str_of("delegate").map(Secret::new),
        })
    }
}

text_enum!(AskWhere, name {
    OwnTerminal = "own_terminal",
    Dashboard = "dashboard",
    SystemSettings = "system_settings",
});

/// A step only a human can do, in exact words (`docs/contract.md`). The call returns exit 3 with this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskUser {
    pub why: String,
    pub run: String,
    pub at: AskWhere,
    /// When the step stops working (an approval lives 10 minutes), UTC with a trailing `Z`; `None` when it does not expire.
    pub expires: Option<String>,
}

impl AskUser {
    /// A step that does not expire: the same words work whenever the person gets to them.
    pub fn new(why: &str, run: &str, at: AskWhere) -> AskUser {
        AskUser {
            why: why.to_string(),
            run: run.to_string(),
            at,
            expires: None,
        }
    }
    /// The same step with an expiry.
    pub fn until(mut self, expires: &str) -> AskUser {
        self.expires = Some(expires.to_string());
        self
    }
    /// The four keys are always there: `expires` is a string or null.
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("why", s(&self.why)),
            ("run", s(&self.run)),
            ("where", s(self.at.name())),
            ("expires", crate::json::opt_s(&self.expires)),
        ])
    }
    pub fn from_json(v: &Value) -> Result<AskUser, String> {
        Ok(AskUser {
            why: v.str_of("why").ok_or("ask_user: missing why")?,
            run: v.str_of("run").ok_or("ask_user: missing run")?,
            at: v
                .str_of("where")
                .and_then(|w| AskWhere::parse(&w))
                .ok_or("ask_user: bad where")?,
            expires: v.str_of("expires"),
        })
    }
}

/// What every `--json` command prints (one object). `data` holds the verb-specific payload.
#[derive(Clone, Debug, PartialEq)]
pub struct Envelope {
    pub ok: bool,
    pub action: String,
    pub changed: bool,
    pub job: Option<String>,
    pub plan: Option<String>,
    pub checks: Vec<VerifyLine>,
    pub next: Vec<String>,
    pub ask_user: Option<AskUser>,
    pub error: Option<String>,
    pub suggestion: Option<String>,
    pub data: Option<Value>,
}

impl Envelope {
    pub fn new(action: &str, ok: bool) -> Envelope {
        Envelope {
            ok,
            action: action.to_string(),
            changed: false,
            job: None,
            plan: None,
            checks: vec![],
            next: vec![],
            ask_user: None,
            error: None,
            suggestion: None,
            data: None,
        }
    }

    /// A failed answer: `ok` false, the error text and, when there is one, the suggestion.
    pub fn fail(action: &str, msg: &str, hint: Option<&str>) -> Envelope {
        let mut e = Envelope::new(action, false);
        e.error = Some(msg.to_string());
        e.suggestion = hint.map(String::from);
        e
    }

    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("ok", b(self.ok)),
            ("action", s(&self.action)),
            ("changed", b(self.changed)),
            ("job", json::opt_s(&self.job)),
            ("plan", json::opt_s(&self.plan)),
            (
                "checks",
                arr(self.checks.iter().map(VerifyLine::to_json).collect()),
            ),
            ("next", arr(self.next.iter().map(|x| s(x)).collect())),
            (
                "ask_user",
                self.ask_user.as_ref().map_or(Null, AskUser::to_json),
            ),
            ("error", json::opt_s(&self.error)),
            ("suggestion", json::opt_s(&self.suggestion)),
        ]);
        if let Some(d) = &self.data {
            o.set("data", d.clone());
        }
        o
    }

    pub fn from_json(v: &Value) -> Result<Envelope, String> {
        let list = |k: &str| {
            v.field(k)
                .and_then(Value::as_arr)
                .cloned()
                .unwrap_or_default()
        };
        Ok(Envelope {
            ok: v
                .get("ok")
                .and_then(Value::as_bool)
                .ok_or("envelope: missing ok")?,
            action: v.str_of("action").ok_or("envelope: missing action")?,
            changed: v.get("changed").and_then(Value::as_bool).unwrap_or(false),
            job: v.str_of("job"),
            plan: v.str_of("plan"),
            checks: list("checks")
                .iter()
                .map(VerifyLine::from_json)
                .collect::<Result<_, _>>()?,
            next: list("next")
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
            ask_user: v.field("ask_user").map(AskUser::from_json).transpose()?,
            error: v.str_of("error"),
            suggestion: v.str_of("suggestion"),
            data: v.field("data").cloned(),
        })
    }

    /// True when a verify line is red.
    pub fn has_red_check(&self) -> bool {
        self.checks.iter().any(VerifyLine::failed)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub id: String,
    pub exit: ExitCode,
    pub envelope: Envelope,
}

impl Response {
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("v", json::n(WIRE_VERSION as f64)),
            ("id", s(&self.id)),
            ("exit", json::n(self.exit.code() as f64)),
            ("envelope", self.envelope.to_json()),
        ])
    }

    pub fn from_json(v: &Value) -> Result<Response, String> {
        crate::check_wire(v, "response")?;
        let code = v
            .get("exit")
            .and_then(Value::as_i64)
            .ok_or("response: missing exit")?;
        Ok(Response {
            id: v.str_of("id").unwrap_or_default(),
            exit: ExitCode::from_code(code)
                .ok_or_else(|| format!("response: exit {code} is not in the table"))?,
            envelope: Envelope::from_json(v.get("envelope").ok_or("response: missing envelope")?)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_and_response_round_trip() {
        let mut e = Envelope::new("verify", false);
        e.checks.push(VerifyLine {
            module: "power".into(),
            check: "sleep".into(),
            want: "0".into(),
            got: "10".into(),
            ok: false,
            detail: String::new(),
            ..Default::default()
        });
        e.ask_user = Some(
            AskUser::new("w", "sudo boldos approval ok a_1", AskWhere::OwnTerminal)
                .until("2026-12-10T10:10:00.000Z"),
        );
        e.data = Some(obj(vec![("k", s("v"))]));
        assert!(e.has_red_check());
        let r = Response {
            id: "r1".into(),
            exit: ExitCode::VerifyFailed,
            envelope: e,
        };
        assert_eq!(
            Response::from_json(&json::parse(&json::to_string(&r.to_json())).unwrap()).unwrap(),
            r
        );
        let req = Request {
            id: "r1".into(),
            verb: "status".into(),
            args: obj(vec![]),
            plan: None,
            caller: Caller::Cli,
            tty: true,
            passphrase: Some(Secret::new("correct horse".into())),
            delegate: Some(Secret::new("bdt_battery".into())),
        };
        assert!(!format!("{req:?}").contains("horse"), "Debug hides it");
        assert!(!format!("{req:?}").contains("battery"), "Debug hides it");
        assert_eq!(Request::from_json(&req.to_json()).unwrap(), req);
        let extra =
            json::parse(r#"{"v":1,"id":"x","verb":"status","args":{},"caller":"cli","sudo":1}"#)
                .unwrap();
        assert!(
            Request::from_json(&extra).is_err(),
            "unknown request keys are refused"
        );
        let bad = json::parse(r#"{"v":1,"id":"x","exit":1,"envelope":{"ok":true,"action":"a"}}"#)
            .unwrap();
        assert!(Response::from_json(&bad).is_err(), "exit 1 is never valid");
    }
}
