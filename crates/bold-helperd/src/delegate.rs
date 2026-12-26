//! Delegates (2026-12-17, the owner: "we want to allow the user to delegate an agent to make any decision"). A
//! person names an agent that may approve Tier 2 calls in their place: `sudo boldos approval delegate add <name>
//! --scope all|<category>,... [--until <duration>]`. helperd makes a random token, keeps only its SHA-256 here
//! (`<state>/delegates.json`, root 0600), and puts the token in the vault as `delegate-<name>`, granted to
//! `agent:<name>`. The agent presents it on `approval.ok` (`Request::delegate`); `dispatch::delegated_ok` checks
//! it and the scope. The token never reaches a file outside the vault, an event, an audit line or an error.
//!
//! The person keeps the delegation itself: adding, removing and the passphrase are person-only verbs, which no
//! token opens (`docs/parts/helperd.md`, "Delegates").

use crate::answer::refuse;
use crate::crypto::{ct_eq, hex, sha256};
use crate::policy::{ASK_DEFAULT, DELEGATE_SECRET_PREFIX, SCOPE_ALL};
use crate::{store, vault, Ctx};
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::{Envelope, ExitCode};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The file under the state root: the delegates, each with the SHA-256 of its token. Never the token.
pub const FILE: &str = "delegates.json";
/// A token is this prefix and 64 hex digits (256 random bits). `secrets::RULES` finds the shape in a text.
pub const TOKEN_PREFIX: &str = "bdt_";

/// One read-modify-write at a time.
static WRITE: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegate {
    pub name: String,
    /// `all`, or ask categories (`policy::ASK_DEFAULT`).
    pub scope: Vec<String>,
    /// None: until the person removes it.
    pub until_ms: Option<i64>,
    token_sha256: String,
    pub made_ms: i64,
    pub last_use_ms: Option<i64>,
}

impl Delegate {
    fn to_json(&self) -> Value {
        obj(vec![
            ("name", s(&self.name)),
            ("scope", arr(self.scope.iter().map(|x| s(x)).collect())),
            ("until_ms", self.until_ms.map_or(Value::Null, store::ni)),
            ("token_sha256", s(&self.token_sha256)),
            ("made_ms", store::ni(self.made_ms)),
            (
                "last_use_ms",
                self.last_use_ms.map_or(Value::Null, store::ni),
            ),
        ])
    }

    fn from_json(v: &Value) -> Option<Delegate> {
        Some(Delegate {
            name: v.str_of("name")?,
            scope: v
                .field("scope")
                .and_then(Value::as_arr)?
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
            until_ms: v.get("until_ms").and_then(Value::as_i64),
            token_sha256: v.str_of("token_sha256")?,
            made_ms: v.get("made_ms")?.as_i64()?,
            last_use_ms: v.get("last_use_ms").and_then(Value::as_i64),
        })
    }

    pub fn live(&self, now: i64) -> bool {
        self.until_ms.is_none_or(|u| now < u)
    }

    /// How the audit log, the approval and the answer name it: `delegate <name>`, never the person.
    pub fn label(&self) -> String {
        format!("delegate {}", self.name)
    }

    /// What `approval` and `status` show: never the token or its hash.
    fn view(&self, now: i64) -> Value {
        let ts = |x: Option<i64>| x.map_or(Value::Null, |t| s(&fmt_ts(t)));
        obj(vec![
            ("name", s(&self.name)),
            ("scope", arr(self.scope.iter().map(|x| s(x)).collect())),
            ("until", ts(self.until_ms)),
            ("last_use", ts(self.last_use_ms)),
            (
                "state",
                s(if self.live(now) { "active" } else { "expired" }),
            ),
        ])
    }
}

fn path(state: &Path) -> PathBuf {
    state.join(FILE)
}

fn read_all(state: &Path) -> Vec<Delegate> {
    store::read_json(&path(state))
        .and_then(|v| v.field("delegates").and_then(Value::as_arr).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Delegate::from_json)
        .collect()
}

fn write_all(state: &Path, list: &[Delegate]) -> io::Result<()> {
    let v = obj(vec![
        ("v", json::n(1.0)),
        (
            "delegates",
            arr(list.iter().map(Delegate::to_json).collect()),
        ),
    ]);
    store::write_json(&path(state), &v, 0o600)
}

fn token_hash(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
}

fn secret_name(name: &str) -> String {
    format!("{DELEGATE_SECRET_PREFIX}{name}")
}

/// The scope argument (`.`-joined on the wire) as a list. Required: a broad grant is typed on purpose
/// (owner, 2026-12-17). `all` stands alone.
pub fn parse_scope(arg: Option<&str>) -> Result<Vec<String>, String> {
    let Some(arg) = arg else {
        return Err(format!(
            "give --scope: all, or one or more of {}",
            ASK_DEFAULT.join(", ")
        ));
    };
    let mut out: Vec<String> = Vec::new();
    for part in arg.split(['.', ',']) {
        if part != SCOPE_ALL && !ASK_DEFAULT.contains(&part) {
            return Err(format!(
                "unknown scope '{part}': use all, or one or more of {}",
                ASK_DEFAULT.join(", ")
            ));
        }
        if !out.iter().any(|p| p == part) {
            out.push(part.to_string());
        }
    }
    if out.len() > 1 && out.iter().any(|p| p == SCOPE_ALL) {
        return Err("all already covers every category: give all alone".to_string());
    }
    Ok(out)
}

/// `approval.delegate.add`: a new token for `name` (a second add gives a new token, and the old one stops working).
pub fn add(
    ctx: &Ctx,
    name: &str,
    scope: Option<&str>,
    until_s: Option<i64>,
) -> (ExitCode, Envelope) {
    let verb = "approval.delegate.add";
    let scope = match parse_scope(scope) {
        Ok(sc) => sc,
        Err(m) => return refuse(verb, ExitCode::Usage, &m, Some("boldos schema verbs")),
    };
    let mut raw = [0u8; 32];
    if let Err(e) = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut raw)) {
        return refuse(
            verb,
            ExitCode::Internal,
            &format!("no random token: {e}"),
            None,
        );
    }
    let token = format!("{TOKEN_PREFIX}{}", hex(&raw));
    let now = now_ms();
    let state = &ctx.cfg.state;
    let _w = crate::lock(&WRITE);
    let secret = secret_name(name);
    if let Err(e) = vault::put_own(ctx, &secret, &token, &format!("agent:{name}")) {
        return refuse(
            verb,
            ExitCode::Internal,
            &format!("cannot write the token to the vault: {e}"),
            None,
        );
    }
    let mut list = read_all(state);
    let replaced = list.iter().any(|d| d.name == name);
    list.retain(|d| d.name != name);
    let d = Delegate {
        name: name.to_string(),
        scope,
        until_ms: until_s.map(|u| now + u.saturating_mul(1000)),
        token_sha256: token_hash(&token),
        made_ms: now,
        last_use_ms: None,
    };
    list.push(d.clone());
    if let Err(e) = write_all(state, &list) {
        let _ = vault::remove_own(state, &secret);
        return refuse(
            verb,
            ExitCode::Internal,
            &format!("cannot write {FILE}: {e}"),
            None,
        );
    }
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.data = Some(obj(vec![
        ("delegate", d.view(now)),
        ("secret", s(&secret)),
        ("replaced", b(replaced)),
    ]));
    e.next = vec![
        format!(
            "give it to one agent: BOLD_DELEGATE_TOKEN=bold://{secret} boldos secret run --as agent:{name} -- <the agent's command>"
        ),
        format!("take it back: sudo boldos approval delegate remove {name}"),
    ];
    (ExitCode::Ok, e)
}

/// `approval.delegate.remove`: the delegate and its vault secret go. Its token stops working at once.
pub fn remove(ctx: &Ctx, name: &str) -> (ExitCode, Envelope) {
    let verb = "approval.delegate.remove";
    let state = &ctx.cfg.state;
    let _w = crate::lock(&WRITE);
    let mut list = read_all(state);
    let had = list.iter().any(|d| d.name == name);
    list.retain(|d| d.name != name);
    if had {
        if let Err(e) = write_all(state, &list) {
            return refuse(
                verb,
                ExitCode::Internal,
                &format!("cannot write {FILE}: {e}"),
                None,
            );
        }
    }
    let secret = match vault::remove_own(state, &secret_name(name)) {
        Ok(x) => x,
        Err(e) => {
            return refuse(
                verb,
                ExitCode::Internal,
                &format!("the delegate is removed, but its vault secret is not: {e}"),
                Some(&format!("sudo boldos approval delegate remove {name}")),
            )
        }
    };
    if !had && !secret {
        return refuse(
            verb,
            ExitCode::Usage,
            "no delegate by that name",
            Some("boldos approval"),
        );
    }
    let mut e = Envelope::new(verb, true);
    e.changed = true;
    e.data = Some(obj(vec![("delegate", s(name)), ("removed", b(true))]));
    (ExitCode::Ok, e)
}

/// `approval.reset` drops every delegate and its vault secret. The count removed.
pub fn reset(state: &Path) -> io::Result<usize> {
    let _w = crate::lock(&WRITE);
    let list = read_all(state);
    for d in &list {
        vault::remove_own(state, &secret_name(&d.name))?;
    }
    match std::fs::remove_file(path(state)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(list.len())
}

/// The live delegate that holds `token`, or None (unknown, removed or expired). The hashes compare in constant time.
pub fn check(state: &Path, token: &str, now: i64) -> Option<Delegate> {
    if !token.starts_with(TOKEN_PREFIX) {
        return None;
    }
    let want = token_hash(token);
    read_all(state)
        .into_iter()
        .find(|d| ct_eq(d.token_sha256.as_bytes(), want.as_bytes()) && d.live(now))
}

/// Record a use (best effort: a failed write does not undo the approval, which is in the audit log).
pub fn note_use(state: &Path, name: &str, now: i64) {
    let _w = crate::lock(&WRITE);
    let mut list = read_all(state);
    if let Some(d) = list.iter_mut().find(|d| d.name == name) {
        d.last_use_ms = Some(now);
        let _ = write_all(state, &list);
    }
}

/// Every delegate as `approval` and `status` show it: name, scope, until, last use, state. Never a token.
pub fn views(state: &Path) -> Value {
    let now = now_ms();
    arr(read_all(state).iter().map(|d| d.view(now)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_is_all_or_known_categories() {
        assert!(parse_scope(None).is_err());
        assert_eq!(parse_scope(Some("all")).unwrap(), ["all"]);
        assert_eq!(
            parse_scope(Some("exposure.secret-reach")).unwrap(),
            ["exposure", "secret-reach"]
        );
        assert_eq!(
            parse_scope(Some("exposure,exposure")).unwrap(),
            ["exposure"]
        );
        assert!(parse_scope(Some("everything")).is_err());
        assert!(parse_scope(Some("all.exposure")).is_err());
    }
}
