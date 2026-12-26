//! The answers file of `sudo boldos setup --answers <file>` (`docs/history/architecture-v0.1.md` section 4, Door B, and
//! `docs/history/contract-v1-full.md`, "Setup"). The CLI reads it; only the `setup.apply` args it yields cross the socket, never
//! the path. Enums and one host label only, and unknown keys are refused, so no secret fits in it.
//!
//! `{"format":"boldos.answers/1","preset":"server","filevault":"keep","name":"lab","apps":[]}`
//!
//! `preset` is the use-case starting set (decision D7, 2026-12-16), as in the `setup.apply` and `plan` arguments.

use crate::json::{self, obj, s, Value};
use crate::rec::{opt, req, Rec, Ty};
use crate::verb;
use crate::verb::{FILEVAULT, PRESETS};

pub const FORMAT: &str = "boldos.answers/1";
pub(crate) static ANSWERS: Rec = Rec {
    name: "answers",
    title: "The answers file of sudo boldos setup --answers <file>: enums only, no secret",
    open: false,
    fields: &[
        req("format", Ty::Enum(&[FORMAT]), "The answers format."),
        req("preset", Ty::Enum(&PRESETS), "The preset (a starting set of answers), Server or Shared: which modules apply."),
        req("filevault", Ty::Enum(&FILEVAULT), "The FileVault choice. BoldOS never turns FileVault on or off; it records the choice."),
        opt("name", Ty::Pattern("^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$"), "The host label for <name>.local."),
        opt("laptop_use", Ty::Enum(&verb::LAPTOP_USE), "A MacBook only: stationary (it stays plugged in, a server) or portable (it travels with you). It sets the preference laptop.use."),
        opt("update_auto", Ty::Enum(&verb::UPDATE_AUTO), "Does this Mac take a new BoldOS release by itself? apply (yes) or off (it waits for boldos update apply). It sets the preference update.auto. Absent: setup asks on a terminal, else the preference stays as it is (off on a new Mac)."),
        opt("agent_note", Ty::Bool, "Tell Claude Code and Codex on this Mac about BoldOS: after a finished setup, boldos skill install runs as the install owner. Absent: setup asks on a terminal, else it writes nothing."),
        opt("apps", Ty::StrArray, "Catalogue ids. sudo boldos setup installs each with app.install after setup.apply commits."),
    ],
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answers {
    /// The use-case starting set: `server` or `shared` (which modules apply).
    pub preset: String,
    pub filevault: String,
    pub name: Option<String>,
    /// `stationary` or `portable`: the answer to "does this MacBook stay plugged in, or travel with you?" Asked only
    /// on a laptop; absent means no answer (the preference stays `auto`, which is portable).
    pub laptop_use: Option<String>,
    /// `apply` or `off`: the preference `update.auto`. Absent: `boldos setup` asks it on a terminal.
    pub update_auto: Option<String>,
    /// Run `boldos skill install` as the owner after the setup. Absent: `boldos setup` asks it on a terminal. It stays in
    /// the CLI: `setup.apply` does not get it.
    pub agent_note: Option<bool>,
    /// Catalogue ids: `sudo boldos setup` runs `app.install` for each, in order, after `setup.apply` commits.
    pub apps: Vec<String>,
}

impl Answers {
    /// The `setup.apply` arguments.
    pub fn args(&self) -> Value {
        let mut a = obj(vec![
            ("preset", s(&self.preset)),
            ("filevault", s(&self.filevault)),
        ]);
        if let Some(n) = &self.name {
            a.set("name", s(n));
        }
        if let Some(u) = &self.laptop_use {
            a.set("laptop_use", s(u));
        }
        if let Some(u) = &self.update_auto {
            a.set("update_auto", s(u));
        }
        a
    }
}

/// Parse and check an answers file. The error is one line for a person (the CLI exits 64 with it).
pub fn parse(text: &str) -> Result<Answers, String> {
    let v = json::parse(text).map_err(|e| format!("answers: not JSON: {e}"))?;
    v.as_obj().ok_or("answers: not a JSON object")?;
    if let Some(k) = ANSWERS.unknown_keys(&v).next() {
        return Err(format!("answers: unknown key '{k}'"));
    }
    if v.str_of("format").as_deref() != Some(FORMAT) {
        return Err(format!("answers: format must be \"{FORMAT}\""));
    }
    let apps = match v.field("apps") {
        None => Vec::new(),
        Some(Value::Arr(list)) => {
            let mut ids: Vec<String> = Vec::new();
            for x in list {
                match x.as_str() {
                    Some(id) if crate::ident::id_ok(id) && !ids.iter().any(|i| i == id) => {
                        ids.push(id.to_string())
                    }
                    _ => {
                        return Err(
                            "answers: apps must be distinct catalogue ids (a-z, 0-9, '.', '-')"
                                .to_string(),
                        )
                    }
                }
            }
            if ids.len() > 16 {
                return Err("answers: at most 16 apps".to_string());
            }
            ids
        }
        Some(_) => return Err("answers: apps must be a list".to_string()),
    };
    let agent_note = match v.field("agent_note") {
        None => None,
        Some(x) => Some(
            x.as_bool()
                .ok_or("answers: agent_note must be true or false")?,
        ),
    };
    let text = |key: &str| match v.field(key) {
        None => Ok(None),
        Some(x) => match x.as_str() {
            Some(t) => Ok(Some(t.to_string())),
            None => Err(format!("answers: {key} must be text")),
        },
    };
    let answers = Answers {
        preset: v
            .field("preset")
            .ok_or("answers: preset is required")?
            .as_str()
            .ok_or("answers: preset must be text")?
            .to_string(),
        filevault: v
            .str_of("filevault")
            .ok_or("answers: filevault is required")?,
        name: text("name")?,
        laptop_use: text("laptop_use")?,
        update_auto: text("update_auto")?,
        agent_note,
        apps,
    };
    let setup = verb::find("setup.apply").ok_or("no setup.apply verb")?;
    verb::validate_args(setup, &answers.args()).map_err(|e| format!("answers: {e}"))?;
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_enums_and_refuse_unknown_keys() {
        let a = parse(r#"{"format":"boldos.answers/1","preset":"shared","filevault":"keep","name":"lab","apps":[]}"#)
            .unwrap();
        assert_eq!(a.preset, "shared");
        assert_eq!(a.name.as_deref(), Some("lab"));
        let with_apps = parse(r#"{"format":"boldos.answers/1","preset":"server","filevault":"keep","apps":["ollama"]}"#)
            .unwrap();
        assert_eq!(with_apps.apps, ["ollama"]);
        let lap = |u: &str| {
            parse(&format!(
                r#"{{"format":"boldos.answers/1","preset":"server","filevault":"keep","laptop_use":"{u}"}}"#
            ))
        };
        assert_eq!(
            lap("stationary").unwrap().laptop_use.as_deref(),
            Some("stationary")
        );
        assert!(json::to_string(&lap("portable").unwrap().args())
            .contains(r#""laptop_use":"portable""#));
        assert!(lap("auto").is_err() && lap("").is_err());
        assert_eq!(
            json::to_string(&a.args()),
            r#"{"preset":"shared","filevault":"keep","name":"lab"}"#
        );
        for bad in [
            r#"{"format":"boldos.answers/1","profile":"server","filevault":"keep"}"#,
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"keep","password":"x"}"#,
            r#"{"format":"boldos.answers/2","preset":"server","filevault":"keep"}"#,
            r#"{"format":"boldos.answers/1","preset":"desktop","filevault":"keep"}"#,
            r#"{"format":"boldos.answers/1","preset":"server"}"#,
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"on","name":"../x"}"#,
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"on","apps":["../x"]}"#,
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"on","agent_note":"yes"}"#,
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"on","apps":["a","a"]}"#,
            r#"{"format":"boldos.answers/1","preset":"server","filevault":"on","apps":"ollama"}"#,
            "[]",
            "nope",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
