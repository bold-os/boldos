//! bold-proto: the BoldOS wire contract. Std only, no unsafe. `docs/contract.md` is the prose form.
//!
//! One crate owns every shape that crosses a boundary: exit codes, tiers, the verb table, the
//! request and response envelope, the verify line, the event envelope, the cursor, and the JSON
//! Schema documents that `boldos schema` prints.

pub mod answers;
pub mod catalog;
pub mod client;
pub mod cursor;
pub mod device;
pub mod env;
pub mod envelope;
pub mod event;
pub mod exec;
pub mod exit;
pub mod fsx;
pub mod grant;
pub mod guestlink;
pub mod http_client;
pub mod ident;
pub mod json;
pub mod launchagent;
pub mod logcap;
pub mod package;
pub mod paths;
pub mod plugin;
pub mod quiet;
pub mod rec;
pub mod room;
pub mod sandbox;
pub mod schema;
pub mod secrets;
pub mod sha256;
pub mod sim;
mod text_enum;
pub mod time;
pub mod units;
pub mod verb;
pub mod verify;
pub mod vm;
pub mod vmengine;
pub mod vmnet;
pub mod wire;
pub mod writer;

pub use cursor::Cursor;
pub use envelope::{AskUser, AskWhere, Caller, Envelope, Request, Response, Secret};
pub use event::{Event, EventsMeta, Sev, Src};
pub use exit::ExitCode;
pub use json::Value;
pub use verb::{Tier, Verb, VERBS};
pub use verify::{Severity, VerifyLine};

/// The wire version. A minor change only adds fields; readers ignore unknown fields.
pub const WIRE_VERSION: i64 = 1;

/// The one wire-version check: a record with another `v` is refused.
pub(crate) fn check_wire(v: &Value, what: &str) -> Result<(), String> {
    if v.get("v").and_then(Value::as_i64) == Some(WIRE_VERSION) {
        Ok(())
    } else {
        Err(format!("{what}: unsupported wire version"))
    }
}
