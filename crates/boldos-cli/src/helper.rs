//! How the CLI reaches the helper. Two clients: the real socket client and a fake that reads canned
//! responses from a directory.

use bold_proto::client::{self, ClientError};
use bold_proto::envelope::Caller;
use bold_proto::json::{self, obj};
use bold_proto::{ExitCode, Request, Response};
use std::io::IsTerminal;
use std::path::PathBuf;

pub enum HelperError {
    /// The helper did not answer. Exit 6.
    Unreachable(String),
    /// The helper answered with something that is not in the contract. Exit 70.
    Bad(String),
}

impl HelperError {
    /// The exit code and the words for it.
    pub fn parts(self) -> (ExitCode, String) {
        match self {
            HelperError::Unreachable(m) => (
                ExitCode::HelperUnreachable,
                format!("helper unreachable: {m}"),
            ),
            HelperError::Bad(m) => (ExitCode::Internal, m),
        }
    }
}

/// The exit code of an answer: exit 0 with a red verify line is exit 2.
pub fn effective_exit(r: &Response) -> ExitCode {
    if r.exit == ExitCode::Ok && r.envelope.has_red_check() {
        ExitCode::VerifyFailed
    } else {
        r.exit
    }
}

/// The end of every answer, on the command line and over MCP. A helper that says exit 3 without `ask_user` broke the
/// contract: the caller would have nothing to hand to the person, so it becomes exit 70 and says why. `ok` follows the
/// final exit code, never the helper's own word for it.
pub fn settle(r: &mut Response) -> ExitCode {
    if r.exit == ExitCode::NeedsHuman && r.envelope.ask_user.is_none() {
        r.exit = ExitCode::Internal;
        r.envelope.error = Some("the helper asked for a person but sent no ask_user".to_string());
        r.envelope.suggestion = Some("report this".to_string());
    }
    let code = effective_exit(r);
    r.envelope.ok = code == ExitCode::Ok;
    code
}

pub trait Helper {
    fn call(&self, req: &Request) -> Result<Response, HelperError>;
}

/// One call as the command line: the request id carries this process's pid. `tty` is false; a call that a person at
/// a terminal may unlock sets it with struct update.
pub fn request(verb: &str, args: json::Value) -> Request {
    let id = format!("cli-{}", std::process::id());
    Request::new(id, verb, args, Caller::Cli)
}

/// The preferences as the `prefs` verb answers them: the value of one id. `None` when the helper does not answer or
/// its answer holds no preferences.
pub fn prefs(helper: &dyn Helper) -> Option<impl Fn(&str) -> Option<String>> {
    let data = helper
        .call(&request("prefs", obj(vec![])))
        .ok()?
        .envelope
        .data?;
    let list = data.field("prefs")?.clone();
    Some(move |id: &str| {
        list.as_arr()?
            .iter()
            .find(|p| p.str_of("id").as_deref() == Some(id))?
            .str_of("value")
    })
}

/// The real client. helperd listens on one socket, `/var/run/boldos/helper.sock` (root:_boldctl 0660), and
/// decides the caller's class from the peer uid of the connection (`docs/history/architecture-v0.1.md` section 2). The CLI
/// only connects. `BOLD_SOCKET=<path>` names another socket (tests).
pub struct SocketHelper {
    pub socket: PathBuf,
}

pub const SOCKET: &str = bold_proto::paths::HELPER_SOCKET;

impl SocketHelper {
    pub fn from_env() -> SocketHelper {
        let socket = match std::env::var_os("BOLD_SOCKET") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => PathBuf::from(SOCKET),
        };
        SocketHelper { socket }
    }
}

impl Helper for SocketHelper {
    fn call(&self, req: &Request) -> Result<Response, HelperError> {
        match client::call_traced(
            &self.socket,
            req,
            client::timeout_for(req),
            &mut crate::timing::mark,
        ) {
            Ok(r) => Ok(r),
            Err(ClientError::Bad(m)) => Err(HelperError::Bad(m)),
            Err(ClientError::Unreachable(m, _)) => Err(HelperError::Unreachable(m)),
        }
    }
}

/// stdin and stderr are both a terminal: the request's `tty` flag (a stated limit: a pty an agent
/// controls also counts, `docs/history/architecture-v0.1.md` section 2).
pub fn on_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// A fake helper: `<dir>/<verb>.json` holds the whole `Response` for that verb.
pub struct FakeHelper {
    pub dir: PathBuf,
}

impl Helper for FakeHelper {
    fn call(&self, req: &Request) -> Result<Response, HelperError> {
        let file = self.dir.join(format!("{}.json", req.verb));
        let text = std::fs::read_to_string(&file).map_err(|e| {
            HelperError::Bad(format!(
                "fake helper: no canned response for '{}': {e}",
                req.verb
            ))
        })?;
        let v = json::parse(&text)
            .map_err(|e| HelperError::Bad(format!("fake helper: {}.json: {e}", req.verb)))?;
        Response::from_json(&v)
            .map_err(|e| HelperError::Bad(format!("fake helper: {}.json: {e}", req.verb)))
    }
}

/// `BOLD_TEST_FAKE_HELPER=<dir>` selects the fake. Otherwise the real client.
pub fn select() -> Box<dyn Helper> {
    match std::env::var_os("BOLD_TEST_FAKE_HELPER") {
        Some(dir) if !dir.is_empty() => Box::new(FakeHelper {
            dir: PathBuf::from(dir),
        }),
        _ => Box::new(SocketHelper::from_env()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::Envelope;

    #[test]
    fn a_red_line_beats_an_ok_exit() {
        let mut e = Envelope::new("verify", true);
        e.checks.push(bold_proto::VerifyLine {
            module: "m".into(),
            check: "c".into(),
            want: "1".into(),
            got: "2".into(),
            ok: false,
            detail: String::new(),
            ..Default::default()
        });
        let r = Response {
            id: String::new(),
            exit: ExitCode::Ok,
            envelope: e,
        };
        assert_eq!(effective_exit(&r), ExitCode::VerifyFailed);
    }
}
