//! The two shapes of a verb's answer. `dispatch` adds what it knows of the call (tier, proof, who approved).

use bold_proto::json::Value;
use bold_proto::{Envelope, ExitCode};

/// A failed answer: the error text and, when there is one, the suggestion.
pub(crate) fn refuse(
    action: &str,
    exit: ExitCode,
    msg: &str,
    hint: Option<&str>,
) -> (ExitCode, Envelope) {
    (exit, Envelope::fail(action, msg, hint))
}

pub(crate) fn done(action: &str, changed: bool, data: Value) -> (ExitCode, Envelope) {
    let mut e = Envelope::new(action, true);
    e.changed = changed;
    e.data = Some(data);
    (ExitCode::Ok, e)
}
