//! The secrets vault (R1.3, `docs/parts/secrets.md`): a root-owned store that helperd manages through the `secret.*`
//! verbs. `<state>/vault/` is root 0700; each secret is one JSON record, 0600. Agents run as the owner, so a store
//! the owner's uid can read would protect nothing; this one is readable only through the verbs.
//!
//! The rule for every writer: a value never reaches an audit line, an approval, a job record, an event, an error
//! or a log. `safe_args` is what those writers record; a value appears there only as its fingerprint.

use crate::answer::{done, refuse};
use crate::crypto::{ct_eq, hex, hmac_sha256, unhex};
use crate::policy::{self, Class};
use crate::Ctx;
use crate::{prefs, store};
use bold_proto::envelope::Caller;
use bold_proto::json::{self, arr, b, obj, s, Value};
use bold_proto::secrets::{is_strong, peek_text, redact_with, MASK_MIN, REDACTS_PER_MIN};
use bold_proto::time::{fmt_ts, now_ms};
use bold_proto::verb;
use bold_proto::{Envelope, ExitCode};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The vault directory under the state root. The uninstall keeps it unless `--purge`.
pub fn dir(state: &Path) -> PathBuf {
    state.join("vault")
}

/// The per-box fingerprint key file. A fingerprint matches only on this box, so a leaked one is no oracle
/// elsewhere (design 3.6).
const KEY_FILE: &str = ".fpkey";

/// Make the vault directory (0700) if it is missing, and set its mode if it is not 0700.
pub fn ensure_dir(state: &Path) -> io::Result<PathBuf> {
    let d = dir(state);
    if !d.is_dir() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&d)?;
    }
    let mode = std::fs::metadata(&d)?.permissions().mode() & 0o777;
    if mode != 0o700 {
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(d)
}

/// The fingerprint key: 32 random bytes, made on first use.
pub fn key(state: &Path) -> io::Result<Vec<u8>> {
    let d = ensure_dir(state)?;
    let f = d.join(KEY_FILE);
    if let Ok(t) = std::fs::read_to_string(&f) {
        if let Some(k) = unhex(t.trim()).filter(|k| k.len() == 32) {
            return Ok(k);
        }
    }
    let mut k = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut k)?;
    crate::store::write_text(&f, &format!("{}\n", hex(&k)), 0o600)?;
    Ok(k.to_vec())
}

/// The fingerprint of a value: HMAC-SHA-256 with the box key, the first 8 hex digits.
pub fn fingerprint(key: &[u8], value: &str) -> String {
    hex(&hmac_sha256(key, value.as_bytes()))[..8].to_string()
}

/// The args of a call as they may be recorded (`verb::redact_args`): a `value` becomes `fp:<8 hex>`, a `text`
/// becomes its length. With no key (a disk error), a value is `<redacted>`.
pub fn safe_args(ctx: &Ctx, verb_name: &str, args: &Value) -> Value {
    let k = if verb::find(verb_name).is_some_and(|v| v.takes_secret()) {
        key(&ctx.cfg.state).ok()
    } else {
        None
    };
    let hide = |name: &str, text: &str| match (name, &k) {
        ("text", _) => format!("<{} bytes>", text.len()),
        (_, Some(k)) => format!("fp:{}", fingerprint(k, text)),
        (_, None) => verb::REDACTED.to_string(),
    };
    verb::redact_args(verb_name, args, &hide)
}

// ── the verbs ───────────────────────────────────────────────────────────────────────────────────

/// Does this module answer the verb? `secret` and every `secret.*` verb but the CLI-local one (`secret.scan` reads
/// the owner's own files in the CLI; `Surfaces::local`).
pub fn answers(name: &str) -> bool {
    (name == "secret" || name.starts_with("secret."))
        && verb::find(name).is_some_and(|v| !v.surfaces.local)
}

/// `rotate` keeps the old value this long as `previous` (redaction still finds it).
const PREVIOUS_MS: i64 = 24 * 3600 * 1000;
/// `check` answers at most this many times per secret per minute.
pub const CHECKS_PER_MIN: usize = 10;

/// Claude.ai login tokens. The vault refuses them: Anthropic's terms forbid storing Claude.ai credentials.
const OAUTH_PREFIX: &str = "sk-ant-oat";

/// One mutation at a time: two adds of one name must not both pass the "exists" check.
static WRITE: Mutex<()> = Mutex::new(());
/// The recent `check` times of each secret and the recent `redact` times (ms), for the rate limits.
static CHECKS: Mutex<Vec<(String, Vec<i64>)>> = Mutex::new(Vec::new());

/// One secret as stored. The value lives only here and in `resolve`'s answer.
struct Record {
    name: String,
    value: String,
    created: String,
    rotated: Option<String>,
    grants: Vec<String>,
    /// The value before the last rotate, and until when (ms) redaction finds it.
    previous: Option<(String, i64)>,
    /// The values before that one, when rotates came close together. Its own key in the file: the release before this one
    /// reads `previous` as one object.
    older: Vec<(String, i64)>,
    /// The owner stored it with `--weak`: under the strength floor (`bold_proto::secrets::STRONG_BITS`).
    weak: bool,
}

impl Record {
    fn to_json(&self) -> Value {
        let old = |(v, until): &(String, i64)| {
            obj(vec![("value", s(v)), ("until_ms", store::ni(*until))])
        };
        let mut rec = obj(vec![
            ("v", json::n(1.0)),
            ("name", s(&self.name)),
            ("mode", s("inject")),
            ("value", s(&self.value)),
            ("created", s(&self.created)),
            ("rotated", json::opt_s(&self.rotated)),
            ("grants", arr(self.grants.iter().map(|g| s(g)).collect())),
            ("previous", self.previous.as_ref().map_or(Value::Null, old)),
            ("weak", b(self.weak)),
        ]);
        if !self.older.is_empty() {
            rec.set("older", arr(self.older.iter().map(old).collect()));
        }
        rec
    }

    fn from_json(v: &Value) -> Option<Record> {
        let old = |p: &Value| Some((p.str_of("value")?, p.get("until_ms")?.as_i64()?));
        Some(Record {
            name: v.str_of("name")?,
            value: v.str_of("value")?,
            created: v.str_of("created")?,
            rotated: v.str_of("rotated"),
            grants: v
                .field("grants")
                .and_then(Value::as_arr)
                .map(|g| {
                    g.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            previous: v.field("previous").and_then(old),
            older: v
                .field("older")
                .and_then(Value::as_arr)
                .map(|a| a.iter().filter_map(old).collect())
                .unwrap_or_default(),
            weak: v.get("weak").and_then(Value::as_bool) == Some(true),
        })
    }

    /// Weak: stored with `--weak`, or under the floor by today's estimate (a record from before the floor).
    fn is_weak(&self) -> bool {
        self.weak || !is_strong(&self.value)
    }

    /// What `list` and the mutations show: never the value.
    fn view(&self, key: &[u8]) -> Value {
        obj(vec![
            ("secret", s(&self.name)),
            ("mode", s("inject")),
            ("length", json::n(self.value.len() as f64)),
            ("fingerprint", s(&fingerprint(key, &self.value))),
            ("grants", arr(self.grants.iter().map(|g| s(g)).collect())),
            ("created", s(&self.created)),
            ("rotated", json::opt_s(&self.rotated)),
            ("weak", b(self.is_weak())),
        ])
    }
}

/// The record file of a name. The name passed the verb table's `secret` grammar, so it is never a path.
fn file(state: &Path, name: &str) -> PathBuf {
    dir(state).join(format!("{name}.json"))
}

fn load(state: &Path, name: &str) -> Option<Record> {
    store::read_json(&file(state, name)).and_then(|v| Record::from_json(&v))
}

fn save(state: &Path, r: &Record) -> io::Result<()> {
    ensure_dir(state)?;
    store::write_json(&file(state, &r.name), &r.to_json(), 0o600)
}

/// Every record, by name.
fn all(state: &Path) -> Vec<Record> {
    let mut names: Vec<String> = std::fs::read_dir(dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.strip_suffix(".json").map(String::from)
        })
        .collect();
    names.sort();
    names.iter().filter_map(|n| load(state, n)).collect()
}

/// Store `value` under `name`, granted to `subject` only, in place of any record of that name: helperd's own write
/// of a value it made (a delegate's token, `delegate.rs`). No verb calls it, so no caller's value passes here.
pub fn put_own(ctx: &Ctx, name: &str, value: &str, subject: &str) -> io::Result<()> {
    let _w = crate::lock(&WRITE);
    let r = Record {
        name: name.to_string(),
        value: value.to_string(),
        created: fmt_ts(now_ms()),
        rotated: None,
        grants: vec![subject.to_string()],
        previous: None,
        older: Vec::new(),
        weak: false,
    };
    save(&ctx.cfg.state, &r)?;
    exclude_from_backup(ctx);
    Ok(())
}

/// The value of `name`, for helperd's own delivery of a package app's secret (`pkgneeds.rs`). No verb calls it: the
/// value goes only into the app's secret file.
pub(crate) fn value_of(state: &Path, name: &str) -> Option<String> {
    load(state, name).map(|r| r.value)
}

/// `f` with the value of `name`, under the vault's lock: a rotate waits, so its own delivery (`Changed`) comes after
/// this one and an old value never replaces a new one. `f` must not call the vault's writers.
pub(crate) fn with_value<T>(state: &Path, name: &str, f: impl FnOnce(&str) -> T) -> Option<T> {
    let _w = crate::lock(&WRITE);
    load(state, name).map(|r| f(&r.value))
}

/// Remove the record of `name`. Ok(false) when there was none.
pub fn remove_own(state: &Path, name: &str) -> io::Result<bool> {
    let _w = crate::lock(&WRITE);
    match std::fs::remove_file(file(state, name)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The ask category of a grant: a secret reaches a new app or host (`policy::ASK_DEFAULT`).
pub const REACH: &str = "secret-reach";

/// The cleanup class of `secret.remove` (`prefs::spec`, `cleanup.<class>`): `ask` by default, so a remove asks.
pub const REMOVE_PREF: &str = "cleanup.secrets";

/// Does this call rise to Tier 2?
/// - `secret.grant` to a subject the secret does not have yet, when the owner's ask level asks about
///   `secret-reach` (`prefs::ask_level`, `policy::asks`; `default` does).
/// - `secret.add` and `secret.rotate` when the value did not come from a person at a terminal (`--stdin`, MCP).
///   This is a floor, not a preset category.
/// - `secret.remove`, unless the owner set `cleanup.secrets` to `free` (floor rule 4: a removed value cannot be made
///   again).
pub fn rises(ctx: &Ctx, verb_name: &str, args: &Value, person: bool) -> bool {
    let state = &ctx.cfg.state;
    let name = args.str_of("secret").unwrap_or_default();
    match verb_name {
        // A secret that does not exist never asks: the handler answers "no secret by that name".
        "secret.grant" => {
            let subject = args.str_of("subject").unwrap_or_default();
            load(state, &name).is_some_and(|r| !r.grants.contains(&subject))
                && policy::asks(&prefs::ask_level(state), REACH)
        }
        "secret.add" | "secret.rotate" => !person,
        "secret.remove" => load(state, &name).is_some() && !remove_allowed(state),
        _ => false,
    }
}

/// The owner's rule that lets `secret.remove` run without asking: `boldos prefs set cleanup.secrets free`. Only a
/// person can set it (`prefs.set` asks when it makes BoldOS ask less).
fn remove_allowed(state: &Path) -> bool {
    let p = prefs::spec(REMOVE_PREF).expect("a plain cleanup class");
    prefs::value(&prefs::read(state), &p) == "free"
}

fn unknown(action: &str) -> (ExitCode, Envelope) {
    refuse(
        action,
        ExitCode::Usage,
        "no secret by that name",
        Some("boldos secret"),
    )
}

/// An API key: printable ASCII, no spaces. Anything else is refused before it is stored.
fn value_ok(v: &str) -> bool {
    v.bytes().all(|c| c.is_ascii_graphic())
}

/// Told the name and the new value of a secret that was added or rotated, while the vault's lock is held: two
/// rotations deliver in the order they were written. It returns what was not delivered, in words that hold no value.
pub type Changed<'a> = &'a dyn Fn(&str, &str) -> Vec<String>;

/// One `secret.*` call. `class` and `caller` decide who may resolve.
pub fn handle(
    ctx: &Ctx,
    verb_name: &str,
    args: &Value,
    class: Class,
    caller: Caller,
    changed: Changed,
) -> (ExitCode, Envelope) {
    let state = &ctx.cfg.state;
    let key = match key(state) {
        Ok(k) => k,
        Err(e) => {
            return refuse(
                verb_name,
                ExitCode::Internal,
                &format!("the vault cannot be opened: {e}"),
                None,
            )
        }
    };
    let name = args.str_of("secret").unwrap_or_default();
    let value = args.str_of("value").unwrap_or_default();
    let subject = args.str_of("subject");
    let _w = crate::lock(&WRITE);
    match verb_name {
        // `secret` lists the names and grants; `secret <name>` shows the one secret.
        "secret" if args.str_of("secret").is_none() => {
            let records = all(state);
            let items: Vec<Value> = records.iter().map(|r| r.view(&key)).collect();
            let (c, mut e) = done(verb_name, false, obj(vec![("secrets", arr(items))]));
            let weak: Vec<&str> = records
                .iter()
                .filter(|r| r.is_weak())
                .map(|r| r.name.as_str())
                .collect();
            if !weak.is_empty() {
                e.next = vec![format!(
                    "weak: {}. A short or simple value can be guessed through redact and check. \
                     Rotate it to a generated key: boldos secret rotate <name>",
                    weak.join(", ")
                )];
            }
            (c, e)
        }
        "secret" => match load(state, &name) {
            Some(r) => peek(&r, &key),
            None => unknown(verb_name),
        },
        "secret.check" => match load(state, &name) {
            Some(r) => check(&r, &key, &value, now_ms()),
            None => unknown(verb_name),
        },
        "secret.redact" => {
            // A secret name is `a-z0-9-`, so this key never meets a `check` key.
            let bucket = format!("redact:{}", state.display());
            if let Err(until) = admit(&bucket, REDACTS_PER_MIN, now_ms()) {
                return refuse(
                    verb_name,
                    ExitCode::RefusedByPolicy,
                    &format!("too many redactions; try again after {}", fmt_ts(until)),
                    None,
                );
            }
            let (text, hits) = redact(&all(state), &args.str_of("text").unwrap_or_default());
            done(
                verb_name,
                false,
                obj(vec![
                    ("text", s(&text)),
                    ("hits", arr(hits.iter().map(|h| s(h)).collect())),
                ]),
            )
        }
        "secret.add" | "secret.rotate" => {
            if let Some(refused) = weak_refusal(verb_name, args) {
                return refused;
            }
            // `--weak` on a strong value records nothing weak: it would only add a false warning to `list`.
            let weak =
                args.get("weak").and_then(Value::as_bool) == Some(true) && !is_strong(&value);
            add_or_rotate(ctx, verb_name, &name, &value, weak, &key, changed)
        }
        "secret.remove" => match load(state, &name) {
            Some(r) => match std::fs::remove_file(file(state, &name)) {
                Ok(()) => {
                    let mut e = Envelope::new(verb_name, true);
                    e.changed = true;
                    e.data = Some(obj(vec![
                        ("secret", s(&name)),
                        ("fingerprint", s(&fingerprint(&key, &r.value))),
                    ]));
                    (ExitCode::Ok, e)
                }
                Err(err) => refuse(
                    verb_name,
                    ExitCode::Internal,
                    &format!("cannot remove the record: {err}"),
                    None,
                ),
            },
            None => unknown(verb_name),
        },
        "secret.grant" | "secret.revoke" => {
            let Some(mut r) = load(state, &name) else {
                return unknown(verb_name);
            };
            let who = subject.unwrap_or_default();
            let had = r.grants.contains(&who);
            let grant = verb_name == "secret.grant";
            if grant && !had {
                r.grants.push(who);
            } else if !grant {
                r.grants.retain(|g| *g != who);
            }
            if grant != had {
                if let Err(err) = save(state, &r) {
                    return refuse(
                        verb_name,
                        ExitCode::Internal,
                        &format!("cannot write the record: {err}"),
                        None,
                    );
                }
            }
            let mut e = Envelope::new(verb_name, true);
            e.changed = grant != had;
            e.data = Some(r.view(&key));
            (ExitCode::Ok, e)
        }
        "secret.resolve" => resolve(state, &name, subject.as_deref(), class, caller),
        _ => refuse(verb_name, ExitCode::Internal, "not a vault verb", None),
    }
}

fn peek(r: &Record, key: &[u8]) -> (ExitCode, Envelope) {
    let facts = |e: &mut Envelope, shown: Option<String>| {
        e.data = Some(obj(vec![
            ("secret", s(&r.name)),
            ("length", json::n(r.value.len() as f64)),
            ("fingerprint", s(&fingerprint(key, &r.value))),
            ("peek", json::opt_s(&shown)),
        ]));
    };
    match peek_text(&r.value) {
        Some(shown) => {
            let mut e = Envelope::new("secret", true);
            facts(&mut e, Some(shown));
            (ExitCode::Ok, e)
        }
        None => {
            let (c, mut e) = refuse(
                "secret",
                ExitCode::RefusedByPolicy,
                "too short to show any part safely: a peek keeps 24 or more characters hidden",
                Some(&format!(
                    "boldos secret check {} (it proves a match and shows nothing)",
                    r.name
                )),
            );
            facts(&mut e, None);
            (c, e)
        }
    }
}

/// `match` (exit 0) or `differ` (exit 2). Both sides go through the same HMAC and a constant-time compare, so the
/// time does not depend on where they differ. At most `CHECKS_PER_MIN` a minute per secret.
fn check(r: &Record, key: &[u8], candidate: &str, now: i64) -> (ExitCode, Envelope) {
    if let Err(until) = admit(&r.name, CHECKS_PER_MIN, now) {
        return refuse(
            "secret.check",
            ExitCode::RefusedByPolicy,
            &format!(
                "too many checks of this secret; try again after {}",
                fmt_ts(until)
            ),
            None,
        );
    }
    let same = ct_eq(
        &hmac_sha256(key, candidate.as_bytes()),
        &hmac_sha256(key, r.value.as_bytes()),
    );
    let result = if same { "match" } else { "differ" };
    let mut e = Envelope::new("secret.check", same);
    e.data = Some(obj(vec![("secret", s(&r.name)), ("result", s(result))]));
    if same {
        (ExitCode::Ok, e)
    } else {
        e.error = Some("the value differs from the stored one".to_string());
        (ExitCode::VerifyFailed, e)
    }
}

/// One more call in `bucket` if it had fewer than `max` in the last minute; else the time (ms) a slot frees.
fn admit(bucket: &str, max: usize, now: i64) -> Result<(), i64> {
    let mut c = crate::lock(&CHECKS);
    let pos = match c.iter().position(|(n, _)| n == bucket) {
        Some(p) => p,
        None => {
            c.push((bucket.to_string(), Vec::new()));
            c.len() - 1
        }
    };
    let times = &mut c[pos].1;
    times.retain(|t| now - t < 60_000);
    if times.len() >= max {
        return Err(times[0] + 60_000);
    }
    times.push(now);
    Ok(())
}

/// Exact-value redaction over every record: the current value, and a rotated one inside its 24 hours. A weak record
/// is redacted too: keeping values out of transcripts comes first, and its guess risk is documented (docs/parts/secrets.md).
fn redact(records: &[Record], text: &str) -> (String, Vec<String>) {
    let now = now_ms();
    let mut values: Vec<(String, String)> = Vec::new();
    for r in records {
        values.push((r.name.clone(), r.value.clone()));
        for (v, until) in r.previous.iter().chain(&r.older) {
            if *until > now {
                values.push((r.name.clone(), v.clone()));
            }
        }
    }
    redact_with(&values, text)
}

/// The strength floor of `secret.add` and `secret.rotate`: a value under `STRONG_BITS` is refused unless the call
/// says `weak`. In fixed words: the refusal names no value, no length and no estimate. dispatch calls it before the
/// tier is decided, so a weak value never waits for an approval only to be refused.
pub fn weak_refusal(verb_name: &str, args: &Value) -> Option<(ExitCode, Envelope)> {
    let value = args.str_of("value")?;
    let weak = args.get("weak").and_then(Value::as_bool) == Some(true);
    if weak || is_strong(&value) {
        return None;
    }
    let cmd = verb_name.replace('.', " ");
    let name = args.str_of("secret").unwrap_or_else(|| "<name>".into());
    Some(refuse(
        verb_name,
        ExitCode::RefusedByPolicy,
        "this value is too weak to store: under about 80 bits by its length and its character mix, so a search \
         could guess it. Use a generated API key",
        Some(&format!(
            "to store it anyway: boldos {cmd} {name} --weak (it can then be guessed: rotate it to a generated key soon)"
        )),
    ))
}

fn add_or_rotate(
    ctx: &Ctx,
    verb_name: &str,
    name: &str,
    value: &str,
    weak: bool,
    key: &[u8],
    changed: Changed,
) -> (ExitCode, Envelope) {
    let state = &ctx.cfg.state;
    if value.starts_with(OAUTH_PREFIX) {
        return refuse(
            verb_name,
            ExitCode::RefusedByPolicy,
            "this is a Claude.ai login token: the vault holds API keys only (Anthropic's terms forbid storing Claude.ai credentials)",
            Some("use an API key from the Anthropic Console instead"),
        );
    }
    if !value_ok(value) {
        return refuse(
            verb_name,
            ExitCode::Usage,
            "the value must be printable ASCII with no spaces (an API key)",
            None,
        );
    }
    let now = fmt_ts(now_ms());
    let old = load(state, name);
    let r = match (verb_name, old) {
        ("secret.add", Some(_)) => {
            return refuse(
                verb_name,
                ExitCode::StateConflict,
                "a secret by that name exists",
                Some(&format!("boldos secret rotate {name}")),
            )
        }
        ("secret.add", None) => Record {
            name: name.to_string(),
            value: value.to_string(),
            created: now,
            rotated: None,
            grants: Vec::new(),
            previous: None,
            older: Vec::new(),
            weak,
        },
        (_, None) => return unknown(verb_name),
        (_, Some(mut r)) => {
            let old_value = std::mem::replace(&mut r.value, value.to_string());
            let at = now_ms();
            r.older.extend(r.previous.take());
            r.older.retain(|(_, until)| *until > at);
            r.previous = Some((old_value, at + PREVIOUS_MS));
            r.rotated = Some(now);
            r.weak = weak;
            r
        }
    };
    if let Err(err) = save(state, &r) {
        return refuse(
            verb_name,
            ExitCode::Internal,
            &format!("cannot write the record: {err}"),
            None,
        );
    }
    exclude_from_backup(ctx);
    // A package app that gets this secret gets the new value now (`pkgneeds.rs`). A failure is in the answer's `next`:
    // the vault write stands, so the answer stays ok, and the app's verify line shows the old copy.
    let undelivered = changed(name, value);
    let mut e = Envelope::new(verb_name, true);
    e.changed = true;
    e.data = Some(r.view(key));
    e.next = undelivered;
    if value.len() < MASK_MIN {
        e.next.push(format!(
            "this value is shorter than {MASK_MIN} characters: redaction and `secret run` cannot mask it"
        ));
    }
    (ExitCode::Ok, e)
}

/// Best effort: Time Machine skips the vault (a backup copy would hold every value in plain text).
fn exclude_from_backup(ctx: &Ctx) {
    if ctx.cfg.tmutil.as_os_str().is_empty() {
        return;
    }
    let _ = crate::tmutil::add_exclusion(&ctx.cfg, None, &dir(&ctx.cfg.state));
}

/// The value, for the CLI's `secret run` only: never to the web class, never to an MCP caller. A `subject` must
/// hold a grant (or the secret is granted to `any`); with no subject the caller is the owner's own command.
/// Grants are labels the caller declares in R1: they keep honest agents apart, not a hostile one.
fn resolve(
    state: &Path,
    name: &str,
    subject: Option<&str>,
    class: Class,
    caller: Caller,
) -> (ExitCode, Envelope) {
    if class == Class::Web || caller != Caller::Cli {
        return refuse(
            "secret.resolve",
            ExitCode::RefusedByPolicy,
            "secret.resolve answers only the boldos command line (secret run), never the dashboard or MCP",
            None,
        );
    }
    let Some(r) = load(state, name) else {
        return unknown("secret.resolve");
    };
    if let Some(who) = subject {
        if !r.grants.iter().any(|g| g == who || g == "any") {
            return refuse(
                "secret.resolve",
                ExitCode::RefusedByPolicy,
                "the secret is not granted to that subject",
                Some(&format!("boldos secret grant {name} {who}")),
            );
        }
    }
    done(
        "secret.resolve",
        false,
        obj(vec![
            ("secret", s(&r.name)),
            ("value", s(&r.value)),
            ("masked", b(r.value.len() >= MASK_MIN)),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch;
    use crate::policy::Peer;
    use crate::Config;
    use bold_proto::{Request, Response};
    use std::time::Instant;

    const VAL: &str = "sk-proj-VaultTestValueMustStayInside0123456789";
    const NEW: &str = "sk-proj-RotatedValueMustStayInsideToo98765432";

    struct Rig {
        ctx: Ctx,
        root: PathBuf,
    }

    impl Rig {
        fn new(tag: &str) -> Rig {
            let root = std::env::temp_dir().join(format!("bvault{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("state/approvals")).unwrap();
            let mut cfg = Config::under(&root, Path::new("/nonexistent"));
            cfg.test_mode = true;
            Rig {
                ctx: Ctx::open(cfg).unwrap(),
                root,
            }
        }

        fn call(
            &self,
            class: Class,
            caller: Caller,
            tty: bool,
            verb: &str,
            args: Value,
        ) -> Response {
            let req = Request {
                id: "t".into(),
                verb: verb.into(),
                args,
                plan: None,
                caller,
                tty,
                passphrase: None,
                delegate: None,
            };
            let peer = Peer {
                uid: 501,
                class,
                accepted: Instant::now(),
            };
            dispatch::handle(&self.ctx, peer, &req)
        }

        fn owner(&self, verb: &str, args: Value) -> Response {
            self.call(Class::Owner, Caller::Cli, true, verb, args)
        }

        /// The files under the state root that hold `needle`, outside the vault's own records.
        fn leaks(&self, needle: &str) -> Vec<PathBuf> {
            let vault = dir(&self.ctx.cfg.state);
            let mut hits = Vec::new();
            let mut todo = vec![self.ctx.cfg.state.clone()];
            while let Some(d) = todo.pop() {
                for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        todo.push(p);
                    } else if !p.starts_with(&vault)
                        && std::fs::read(&p)
                            .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
                    {
                        hits.push(p);
                    }
                }
            }
            hits
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn name(n: &str) -> Value {
        obj(vec![("secret", s(n))])
    }
    fn with(n: &str, k: &str, v: &str) -> Value {
        obj(vec![("secret", s(n)), (k, s(v))])
    }
    fn text(r: &Response) -> String {
        json::to_string(&r.to_json())
    }

    /// The delivery runs once per stored value, after the record is written and with the vault's lock held; a refused
    /// value is not delivered.
    #[test]
    fn a_new_value_is_delivered_under_the_lock() {
        let rig = Rig::new("changed");
        let seen = std::cell::RefCell::new(Vec::new());
        let changed = |secret: &str, value: &str| {
            let stored = value_of(&rig.ctx.cfg.state, secret);
            seen.borrow_mut().push((
                value.to_string(),
                stored.as_deref() == Some(value),
                WRITE.try_lock().is_err(),
            ));
            vec!["not delivered".to_string()]
        };
        let call = |verb: &str, value: &str| {
            let args = with("k", "value", value);
            let (code, e) = handle(&rig.ctx, verb, &args, Class::Owner, Caller::Cli, &changed);
            // The vault keeps the value, and the answer says the app did not get it.
            assert_eq!(
                code != ExitCode::Ok,
                !e.next.contains(&"not delivered".into())
            );
            code
        };
        assert_eq!(call("secret.add", VAL), ExitCode::Ok);
        assert_eq!(call("secret.rotate", NEW), ExitCode::Ok);
        assert_ne!(call("secret.rotate", "weak"), ExitCode::Ok);
        let want = [VAL, NEW].map(|v| (v.to_string(), true, true));
        assert_eq!(*seen.borrow(), want);
    }

    /// Each value that a rotate replaced is found for 24 hours, also when more rotates came after it.
    #[test]
    fn two_rotates_in_a_day_keep_both_old_values_masked() {
        let rig = Rig::new("rotates");
        let third = "sk-proj-ThirdValueMustStayInsideAsWell1357924680";
        let run = |verb: &str, v: &str| {
            let r = rig.owner(verb, with("openai", "value", v));
            assert_eq!(r.exit, ExitCode::Ok, "{}", text(&r));
        };
        run("secret.add", VAL);
        run("secret.rotate", NEW);
        run("secret.rotate", third);
        let masked = || {
            let all = format!("{VAL} {NEW} {third}");
            let r = rig.owner("secret.redact", obj(vec![("text", s(&all))]));
            r.envelope.data.unwrap().str_of("text").unwrap()
        };
        assert_eq!(masked(), ["[secret:openai]"; 3].join(" "));
        // The same value again does not push an older one out.
        run("secret.rotate", third);
        assert_eq!(masked(), ["[secret:openai]"; 3].join(" "));
        // The release before this one reads `previous` as one object: the newest old value.
        let f = file(&rig.ctx.cfg.state, "openai");
        let rec = json::parse(&std::fs::read_to_string(&f).unwrap()).unwrap();
        let previous = rec.field("previous").unwrap();
        assert_eq!(previous.str_of("value").as_deref(), Some(third));
        // Past its 24 hours a value is not masked, and the next rotate drops it from the record.
        let text = std::fs::read_to_string(&f).unwrap();
        let mut rec = json::parse(&text).unwrap();
        let old = obj(vec![("value", s(VAL)), ("until_ms", json::n(1.0))]);
        rec.set("older", arr(vec![old]));
        std::fs::write(&f, json::to_string(&rec)).unwrap();
        assert!(masked().starts_with(VAL));
        run("secret.rotate", NEW);
        assert!(!std::fs::read_to_string(&f).unwrap().contains(VAL));
    }

    /// Safety rule 1 and the verbs end to end: a value reaches no audit line, approval, event or error, and no
    /// answer but `resolve`'s. Every refusal path that could quote a value runs too.
    #[test]
    fn the_verbs_work_and_a_value_reaches_no_record() {
        let rig = Rig::new("e2e");
        let add = rig.owner("secret.add", with("openai", "value", VAL));
        assert_eq!(add.exit, ExitCode::Ok, "{}", text(&add));
        assert_eq!(
            rig.owner("secret.add", with("openai", "value", VAL)).exit,
            ExitCode::StateConflict
        );
        // The vault is root's alone: 0700 dir, 0600 record.
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir(&rig.ctx.cfg.state)), 0o700);
        assert_eq!(mode(&file(&rig.ctx.cfg.state, "openai")), 0o600);
        let mut answers = vec![add];
        answers.push(rig.owner("secret", obj(vec![])));
        let peek = rig.owner("secret", name("openai"));
        assert_eq!(
            peek.envelope
                .data
                .as_ref()
                .unwrap()
                .str_of("peek")
                .as_deref(),
            Some("sk-proj-Vault…56789")
        );
        answers.push(peek);
        let differ = rig.owner(
            "secret.check",
            with("openai", "value", "sk-proj-wrong-guess-0000"),
        );
        assert_eq!(differ.exit, ExitCode::VerifyFailed);
        answers.push(differ);
        let same = rig.owner("secret.check", with("openai", "value", VAL));
        assert_eq!(same.exit, ExitCode::Ok);
        answers.push(same);
        // A rotate keeps the old value 24 hours: redaction still finds both.
        answers.push(rig.owner("secret.rotate", with("openai", "value", NEW)));
        let red = rig.owner(
            "secret.redact",
            obj(vec![("text", s(&format!("a {VAL} b {NEW}")))]),
        );
        assert_eq!(
            red.envelope
                .data
                .as_ref()
                .unwrap()
                .str_of("text")
                .as_deref(),
            Some("a [secret:openai] b [secret:openai]")
        );
        // Bad values: control characters and a Claude.ai login token are refused in fixed words.
        answers.push(rig.owner("secret.add", with("x", "value", &format!("{VAL}\n"))));
        let oat = format!("sk-ant-oat01-{VAL}");
        let r = rig.owner("secret.add", with("x", "value", &oat));
        assert_eq!(r.exit, ExitCode::RefusedByPolicy);
        assert!(!text(&r).contains(&oat));
        // Piped (no terminal): add rises to Tier 2. The approval binds the fingerprint, never the value.
        let piped = rig.call(
            Class::Owner,
            Caller::Cli,
            false,
            "secret.add",
            with("other", "value", VAL),
        );
        assert_eq!(piped.exit, ExitCode::NeedsHuman, "{}", text(&piped));
        answers.push(piped);
        // grant to a new subject rises (the `default` ask level asks about secret-reach); revoke never does.
        let grant = rig.owner("secret.grant", with("openai", "subject", "agent:claude"));
        assert_eq!(grant.exit, ExitCode::NeedsHuman);
        let revoke = rig.owner("secret.revoke", with("openai", "subject", "agent:claude"));
        assert_eq!(revoke.exit, ExitCode::Ok);
        // remove rises (floor rule 4) unless the owner's rule allows it.
        assert_eq!(
            rig.owner("secret.remove", name("openai")).exit,
            ExitCode::NeedsHuman
        );
        for a in &answers {
            let t = text(a);
            assert!(!t.contains(VAL) && !t.contains(NEW), "{t}");
        }
        assert_eq!(rig.leaks(VAL), Vec::<PathBuf>::new());
        assert_eq!(rig.leaks(NEW), Vec::<PathBuf>::new());
        let audit = std::fs::read_to_string(rig.ctx.cfg.state.join("audit.jsonl")).unwrap();
        assert!(audit.contains("\"value\":\"fp:"), "{audit}");
        // The rule (`boldos prefs set cleanup.secrets free`): with it, remove runs at Tier 1 and the record goes.
        std::fs::write(
            rig.ctx.cfg.state.join("decisions.json"),
            r#"{"v":1,"prefs":{"cleanup.secrets":"free"}}"#,
        )
        .unwrap();
        assert_eq!(
            rig.owner("secret.remove", name("openai")).exit,
            ExitCode::Ok
        );
        assert!(!file(&rig.ctx.cfg.state, "openai").exists());
    }

    /// The strength floor: a short value is refused in fixed words, before any tier rise; `weak` stores it as weak,
    /// `list` warns, and `redact` still hides it. A random 40-character key passes.
    #[test]
    fn a_weak_value_is_refused_unless_weak_is_given() {
        let rig = Rig::new("weak");
        let short = "hunter22";
        let r = rig.owner("secret.add", with("pw", "value", short));
        assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{}", text(&r));
        assert!(
            !text(&r).contains(short) && text(&r).contains("--weak"),
            "{}",
            text(&r)
        );
        assert!(!file(&rig.ctx.cfg.state, "pw").exists());
        // Piped: refused at once, not sent to an approval first.
        let piped = rig.call(
            Class::Owner,
            Caller::Cli,
            false,
            "secret.add",
            with("pw", "value", short),
        );
        assert_eq!(piped.exit, ExitCode::RefusedByPolicy);
        let mut args = with("pw", "value", short);
        args.set("weak", b(true));
        assert_eq!(rig.owner("secret.add", args).exit, ExitCode::Ok);
        let random = "Q7vK2mXp9LrT4wZs8NcY3hBf6JdG1uEa5RkW0yHn";
        assert_eq!(
            rig.owner("secret.add", with("key", "value", random)).exit,
            ExitCode::Ok
        );
        let list = rig.owner("secret", obj(vec![]));
        let weak_of = |n: &str| {
            list.envelope
                .data
                .as_ref()
                .unwrap()
                .field("secrets")
                .and_then(Value::as_arr)
                .unwrap()
                .iter()
                .find(|x| x.str_of("secret").as_deref() == Some(n))
                .and_then(|x| x.field("weak"))
                .and_then(Value::as_bool)
        };
        assert_eq!((weak_of("pw"), weak_of("key")), (Some(true), Some(false)));
        assert!(
            list.envelope
                .next
                .iter()
                .any(|l| l.starts_with("weak: pw.")),
            "{}",
            text(&list)
        );
        let red = rig.owner(
            "secret.redact",
            obj(vec![("text", s(&format!("{short} {random}")))]),
        );
        let out = red.envelope.data.as_ref().unwrap().str_of("text").unwrap();
        // A weak secret is still redacted (decision 2026-12-16: transcripts first).
        assert_eq!(out, "[secret:pw] [secret:key]");
        assert!(!text(&list).contains(short) && !text(&list).contains(random));
    }

    /// Safety rule 2 (helperd's side): only the command line gets a value. MCP and the web class are refused, and
    /// a subject needs a grant.
    #[test]
    fn resolve_answers_only_the_command_line_and_a_granted_subject() {
        let rig = Rig::new("resolve");
        rig.owner("secret.add", with("gh", "value", VAL));
        let own = rig.owner("secret.resolve", name("gh"));
        assert_eq!(
            own.envelope
                .data
                .as_ref()
                .unwrap()
                .str_of("value")
                .as_deref(),
            Some(VAL)
        );
        let mcp = rig.call(
            Class::Owner,
            Caller::Mcp,
            false,
            "secret.resolve",
            name("gh"),
        );
        let web = rig.call(Class::Web, Caller::Cli, false, "secret.resolve", name("gh"));
        let agent = rig.owner("secret.resolve", with("gh", "subject", "agent:codex"));
        for r in [&mcp, &web, &agent] {
            assert_eq!(r.exit, ExitCode::RefusedByPolicy);
            assert!(!text(r).contains(VAL));
        }
        // A grant to `any` lets every subject resolve (the negative control for the refusal above).
        std::fs::write(
            rig.ctx.cfg.state.join("vault/gh.json"),
            std::fs::read_to_string(rig.ctx.cfg.state.join("vault/gh.json"))
                .unwrap()
                .replace("\"grants\":[]", "\"grants\":[\"any\"]"),
        )
        .unwrap();
        let agent = rig.owner("secret.resolve", with("gh", "subject", "agent:codex"));
        assert_eq!(agent.exit, ExitCode::Ok);
    }

    #[test]
    fn check_is_rate_limited_per_secret() {
        let rig = Rig::new("rate");
        rig.owner("secret.add", with("rl", "value", VAL));
        for _ in 0..CHECKS_PER_MIN {
            assert_eq!(
                rig.owner("secret.check", with("rl", "value", "nope-nope"))
                    .exit,
                ExitCode::VerifyFailed
            );
        }
        let r = rig.owner("secret.check", with("rl", "value", VAL));
        assert_eq!(
            r.exit,
            ExitCode::RefusedByPolicy,
            "even the right value waits"
        );
    }

    #[test]
    fn redact_is_rate_limited() {
        let rig = Rig::new("redact-rate");
        rig.owner("secret.add", with("rr", "value", VAL));
        let arg = || obj(vec![("text", s(&format!("x {VAL} y")))]);
        for _ in 0..REDACTS_PER_MIN {
            assert_eq!(rig.owner("secret.redact", arg()).exit, ExitCode::Ok);
        }
        let r = rig.owner("secret.redact", arg());
        assert_eq!(r.exit, ExitCode::RefusedByPolicy);
        assert!(!text(&r).contains(VAL));
    }

    #[test]
    fn peek_keeps_24_characters_hidden_or_shows_nothing() {
        assert_eq!(
            peek_text(&format!("ghp_{}", "a".repeat(34))).as_deref(),
            Some("ghp_aaaaa…aaaaa")
        );
        assert_eq!(peek_text(&format!("ghp_{}", "a".repeat(33))), None);
        assert_eq!(peek_text("1234567890123456"), None, "a PIN shows nothing");
        let (t, hits) = redact_with(
            &[
                ("short".into(), "abc".into()),
                ("long".into(), "abcdefghij".into()),
            ],
            "abc abcdefghij",
        );
        assert_eq!(
            (t.as_str(), hits),
            ("abc [secret:long]", vec!["long".to_string()])
        );
    }
}
