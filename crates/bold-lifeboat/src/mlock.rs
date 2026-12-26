//! Lock the lifeboat's own code and stack in RAM, once at start (docs/history/lifeboat-design-and-experiments.md, section 10, "Memory locking").
//!
//! The lock itself is `bold_sys::memlock` (safe code, moved there on 2026-12-19 so the CPU ledger locks the same way):
//! the text region that holds the daemon's code, and the stack. What stays here is the lifeboat's own part: which code
//! address is the daemon's, the JSON writer for status.json (`Locked::write_json`), the `mlock` log line and the guest
//! note. Not fatal: a failure is logged and the daemon runs unlocked.
//!
//! **The text lock is refused on Apple silicon (EPERM), root or not** (the reason is in `bold_sys::memlock`). The stack
//! lock is the part that works.

use crate::buf::Buf;
use std::fmt::Write as _;

use bold_sys::memlock::why;
pub use bold_sys::memlock::Locked;

/// The JSON writer of status.json's `mlock` (the lifeboat's, allocation free).
pub trait LockedJson {
    /// `{"text_kb":N,"stack_kb":N,"error":null|"<range>: <why>"}`.
    fn write_json<const N: usize>(&self, b: &mut Buf<N>);
}

impl LockedJson for Locked {
    fn write_json<const N: usize>(&self, b: &mut Buf<N>) {
        let _ = write!(
            b,
            "{{\"text_kb\":{},\"stack_kb\":{},\"error\":",
            self.text_kb, self.stack_kb
        );
        match self.error {
            None => {
                b.push(b"null");
            }
            Some((what, e)) => {
                let _ = write!(b, "\"{what}: {}\"", why(e));
            }
        }
        b.push(b"}");
    }
}

/// status.json's `error` for the refusal XNU gives for wiring executable pages (text, EPERM): expected on Apple
/// silicon (see the module comment). helperd's verify line matches it, so it lives in `bold-lifeboat-contract`.
pub use bold_lifeboat_contract::mlock::TEXT_REFUSED;

/// The `reason` of the `mlock` log line.
pub fn reason_of(l: &Locked, guest: bool) -> Buf<256> {
    let mut reason: Buf<256> = Buf::default();
    match l.error {
        None => {
            let _ = write!(
                reason,
                "locked in RAM: text {} KiB, stack {} KiB",
                l.text_kb, l.stack_kb
            );
        }
        Some((what, e)) => {
            let _ = write!(
                reason,
                "not all locked ({what}: {}); runs with text {} KiB, stack {} KiB locked",
                why(e),
                l.text_kb,
                l.stack_kb
            );
        }
    }
    if guest {
        let _ = write!(
            reason,
            "; this is a guest: the lock pins guest pages, not host pages"
        );
    }
    reason
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    #[test]
    fn the_json_names_the_failed_range_and_errno() {
        let mut b: Buf<256> = Buf::default();
        Locked {
            text_kb: 1024,
            stack_kb: 320,
            error: None,
        }
        .write_json(&mut b);
        assert_eq!(
            b.as_str(),
            r#"{"text_kb":1024,"stack_kb":320,"error":null}"#,
            "status.json mlock, byte for byte"
        );
        let v = bold_proto::json::parse(b.as_str()).unwrap();
        assert_eq!(v.num_of("text_kb"), Some(1024.0));
        assert_eq!(v.num_of("stack_kb"), Some(320.0));
        assert!(
            matches!(v.get("error"), Some(bold_proto::json::Value::Null)),
            "error is null"
        );
        b.clear();
        Locked {
            text_kb: 0,
            stack_kb: 0,
            error: Some(("text", 1)),
        }
        .write_json(&mut b);
        assert_eq!(
            b.as_str(),
            r#"{"text_kb":0,"stack_kb":0,"error":"text: errno 1 (EPERM)"}"#,
            "status.json mlock with an error, byte for byte"
        );
        let v = bold_proto::json::parse(b.as_str()).unwrap();
        assert_eq!(v.str_of("error").as_deref(), Some(TEXT_REFUSED));
        assert!(
            !Locked {
                text_kb: 1,
                stack_kb: 0,
                error: None
            }
            .ok(),
            "nothing locked on the stack is not ok"
        );
    }

    /// The `mlock` log line, byte for byte (the lifeboat's own text; the lock itself is shared with bold-cpu).
    #[test]
    fn the_log_line_is_the_same_bytes() {
        let ok = Locked {
            text_kb: 1024,
            stack_kb: 320,
            error: None,
        };
        assert_eq!(
            reason_of(&ok, false).as_str(),
            "locked in RAM: text 1024 KiB, stack 320 KiB"
        );
        assert_eq!(
            reason_of(&ok, true).as_str(),
            "locked in RAM: text 1024 KiB, stack 320 KiB; this is a guest: the lock pins guest pages, not host pages"
        );
        let refused = Locked {
            text_kb: 0,
            stack_kb: 320,
            error: Some(("text", 1)),
        };
        assert_eq!(
            reason_of(&refused, false).as_str(),
            "not all locked (text: errno 1 (EPERM)); runs with text 0 KiB, stack 320 KiB locked"
        );
        let none = Locked {
            text_kb: 0,
            stack_kb: 0,
            error: Some(("stack", 0)),
        };
        assert_eq!(
            reason_of(&none, false).as_str(),
            "not all locked (stack: no region); runs with text 0 KiB, stack 0 KiB locked"
        );
    }
}
