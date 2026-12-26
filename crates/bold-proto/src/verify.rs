//! The verify line: one JSON object per line, `{"module","check","want","got","ok","detail"}`, then the optional
//! `"severity"` and `"why"`. `want:"info"` is a fact and never a failure. Emitters keep this key order.
//!
//! `severity` and `why` come from the module, never from the text of `detail`. They do not change `ok`: a `high`
//! line can be green, and an info line stays a fact. A line without them is `info` with no why, so a line from
//! before 2026-12-16 parses and prints as it did.

use crate::json::{self, b, obj, s, Value};

/// How much a line matters to the owner of an always-on Mac. `Info` is the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    #[default]
    Info,
    Low,
    Medium,
    High,
}

impl Severity {
    pub const NAMES: [&'static str; 4] = ["info", "low", "medium", "high"];
    pub fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }
    pub fn parse(t: &str) -> Option<Severity> {
        let i = Self::NAMES.iter().position(|n| *n == t)?;
        [
            Severity::Info,
            Severity::Low,
            Severity::Medium,
            Severity::High,
        ]
        .get(i)
        .copied()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyLine {
    pub module: String,
    pub check: String,
    pub want: String,
    pub got: String,
    pub ok: bool,
    pub detail: String,
    /// Printed only when not `info`.
    pub severity: Severity,
    /// One line: why the check matters. Printed only when not empty.
    pub why: String,
}

impl VerifyLine {
    /// A line of severity info with no `why`.
    pub fn new(
        module: &str,
        check: impl Into<String>,
        want: impl Into<String>,
        got: impl Into<String>,
        ok: bool,
        detail: impl Into<String>,
    ) -> VerifyLine {
        VerifyLine {
            module: module.into(),
            check: check.into(),
            want: want.into(),
            got: got.into(),
            ok,
            detail: detail.into(),
            ..Default::default()
        }
    }

    /// Keep at most this many characters of `got` and of `detail`: they can hold what a program said.
    pub fn cut(mut self, got: usize, detail: usize) -> VerifyLine {
        self.got = self.got.chars().take(got).collect();
        self.detail = self.detail.chars().take(detail).collect();
        self
    }

    pub fn to_json(&self) -> Value {
        let mut kv = vec![
            ("module", s(&self.module)),
            ("check", s(&self.check)),
            ("want", s(&self.want)),
            ("got", s(&self.got)),
            ("ok", b(self.ok)),
            ("detail", s(&self.detail)),
        ];
        if self.severity != Severity::Info {
            kv.push(("severity", s(self.severity.name())));
        }
        if !self.why.is_empty() {
            kv.push(("why", s(&self.why)));
        }
        obj(kv)
    }

    pub fn emit(&self) -> String {
        json::to_string(&self.to_json())
    }

    /// A malformed line is an error here. The caller turns it into a failed check.
    pub fn parse(line: &str) -> Result<VerifyLine, String> {
        Self::from_json(&json::parse(line)?)
    }

    pub fn from_json(v: &Value) -> Result<VerifyLine, String> {
        let text = |k: &str| {
            v.str_of(k)
                .ok_or_else(|| format!("verify line: missing string '{k}'"))
        };
        Ok(VerifyLine {
            module: text("module")?,
            check: text("check")?,
            want: text("want")?,
            got: text("got")?,
            ok: v
                .get("ok")
                .and_then(Value::as_bool)
                .ok_or("verify line: missing bool 'ok'")?,
            detail: v.str_of("detail").unwrap_or_default(),
            severity: match v.str_of("severity") {
                None => Severity::Info,
                Some(t) => Severity::parse(&t)
                    .ok_or_else(|| format!("verify line: unknown severity '{t}'"))?,
            },
            why: v.str_of("why").unwrap_or_default(),
        })
    }

    /// A red line. An info line (`want == "info"`) is never red.
    pub fn failed(&self) -> bool {
        !self.ok && self.want != "info"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_emit_and_failure_rule() {
        let line =
            r#"{"module":"power","check":"sleep","want":"0","got":"0","ok":true,"detail":"pmset"}"#;
        let v = VerifyLine::parse(line).unwrap();
        assert_eq!(v.emit(), line, "the key order is fixed");
        assert!(!v.failed());
        let red = VerifyLine {
            ok: false,
            ..v.clone()
        };
        assert!(red.failed());
        let info = VerifyLine {
            want: "info".into(),
            ok: false,
            ..v
        };
        assert!(!info.failed());
        assert!(VerifyLine::parse(r#"{"module":"x"}"#).is_err());
    }

    #[test]
    fn severity_and_why_are_optional_and_keep_the_key_order() {
        let old = r#"{"module":"m","check":"c","want":"info","got":"off","ok":true,"detail":"d"}"#;
        let v = VerifyLine::parse(old).unwrap();
        assert_eq!(v.severity, Severity::Info);
        assert_eq!(v.why, "");
        assert_eq!(v.emit(), old, "a line without them prints as before");
        let new = r#"{"module":"m","check":"c","want":"info","got":"off","ok":true,"detail":"d","severity":"high","why":"w"}"#;
        let v = VerifyLine::parse(new).unwrap();
        assert_eq!(v.severity, Severity::High);
        assert_eq!(v.why, "w");
        assert_eq!(v.emit(), new);
        assert!(!v.failed(), "severity never makes a line red");
        let bad = new.replace("high", "critical");
        assert!(
            VerifyLine::parse(&bad).is_err(),
            "an unknown severity is an error"
        );
        for n in Severity::NAMES {
            assert_eq!(Severity::parse(n).map(Severity::name), Some(n));
        }
    }
}
