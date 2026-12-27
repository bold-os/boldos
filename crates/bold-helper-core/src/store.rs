//! Small files under the state root: plans, approvals, jobs. JSON, written by a temp file and a rename,
//! so a reader never sees half a file. Ids come from `/dev/urandom` and carry a prefix.

use bold_proto::json::{self, Value};
use bold_proto::verb::{self, ArgKind, IdKind};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `<prefix>_<8 hex digits>`, for example `p_3f9a01bc`.
pub fn new_id(prefix: &str) -> io::Result<String> {
    let mut b = [0u8; 4];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(format!(
        "{prefix}_{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3]
    ))
}

/// Four hex digits for a txn id.
pub fn short_hex() -> io::Result<String> {
    let mut b = [0u8; 2];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(format!("{:02x}{:02x}", b[0], b[1]))
}

/// Write `v` to `path` atomically with the given file mode.
pub fn write_json(path: &Path, v: &Value, mode: u32) -> io::Result<()> {
    write_text(path, &format!("{}\n", json::to_string(v)), mode)
}

/// A critical write (`room::critical`): on ENOSPC the reserve gives back a chunk and the write is tried once
/// more. A failed try removes its temp file, so a full disk does not fill up with `.tmp-*` files.
pub fn write_text(path: &Path, text: &str, mode: u32) -> io::Result<()> {
    crate::room::critical(text.len() as u64, || {
        bold_proto::fsx::write_atomic(path, text.as_bytes(), mode, true)
    })
}

/// A write that may fail on a full disk without a reserve (a cache such as `verify/last.jsonl`).
pub fn write_text_plain(path: &Path, text: &str, mode: u32) -> io::Result<()> {
    crate::room::plain(text.len() as u64, || {
        bold_proto::fsx::write_atomic(path, text.as_bytes(), mode, true)
    })
}

/// A file the root helper installs in a root-owned folder (the lifeboat's rules, a launchd plist, a launcher):
/// written to `.<name>.new` beside `dst` (`bold_proto::fsx::replace_via`), synced, chowned root:wheel when
/// `root_owned`, then `check(tmp)` (a lint), then renamed. `sync_dir`: fsync the folder too, so the rename itself
/// survives a power loss. A symlink at `dst` is the caller's check: the rename replaces it and follows nothing.
pub fn write_owned(
    dst: &Path,
    bytes: &[u8],
    mode: u32,
    root_owned: bool,
    sync_dir: bool,
    check: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let dir = dst.parent().ok_or("no directory")?;
    let tmp = dir.join(format!(
        ".{}.new",
        dst.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut why = None;
    bold_proto::fsx::replace_via(&tmp, dst, bytes, mode, true, |t| {
        if root_owned {
            std::os::unix::fs::chown(t, Some(0), Some(0))?;
        }
        check(t).map_err(|e| {
            why = Some(e);
            io::Error::other("check")
        })
    })
    .map_err(|e| why.take().unwrap_or_else(|| e.to_string()))?;
    if sync_dir {
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("fsync of the directory: {e}"))?;
    }
    Ok(())
}

pub fn read_json(path: &Path) -> Option<Value> {
    json::parse(&std::fs::read_to_string(path).ok()?).ok()
}

/// A JSON file that tells absent from bad: `Ok(None)` when there is no file, `Err` when it cannot be read or is not
/// JSON (`read_json` makes both None, which is wrong where a missing record means "free").
pub fn load_json(path: &Path) -> Result<Option<Value>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: unreadable: {e}", path.display())),
    };
    json::parse(&text)
        .map(Some)
        .map_err(|e| format!("{}: not JSON: {e}", path.display()))
}

/// A file of the owner's own choices (the preferences, the marks, the rubric): `Ok(None)` when there is none, `Err` when
/// it cannot be read or is no JSON object. Its writers and every delete stop on the `Err`, so a damaged file is never
/// taken for an empty one.
pub fn load_choices(path: &Path) -> Result<Option<Value>, String> {
    match load_json(path) {
        Ok(Some(v)) if v.as_obj().is_none() => Err(damaged(path, "not a JSON object")),
        Err(e) => Err(format!("{e}{REPAIR}")),
        ok => ok,
    }
}

/// `load_choices`' words for a file whose content is wrong.
pub fn damaged(path: &Path, why: &str) -> String {
    format!("{}: {why}{REPAIR}", path.display())
}

const REPAIR: &str =
    " (nothing is written over it: repair the file, or move it away to start with none)";

pub fn file_of(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

pub fn ni(x: i64) -> Value {
    json::n(x as f64)
}

// ── approvals ───────────────────────────────────────────────────────────────────────────────────

/// An approval is bound to the verb, its exact arguments, the plan and the class that asked.
/// It is single use and lives 10 minutes (`docs/history/architecture-v0.1.md`, "The human factor").
pub const APPROVAL_TTL_MS: i64 = 10 * 60 * 1000;

/// The longest argument word in an approval id.
const APPROVAL_WORD_MAX: usize = 32;

/// An approval id that a person can read: the verb, what it acts on, and four hex digits, for example
/// `disk-clean-caches_0d72`. The words are a label. What the approval binds is in the record, and
/// `boldos approval ok` shows that. An id that has a record in `dir` is not taken again.
pub fn new_approval_id(dir: &Path, verb: &str, args: &str) -> io::Result<String> {
    let label = approval_label(verb, args);
    for _ in 0..16 {
        let id = format!("{label}_{}", short_hex()?);
        if !file_of(dir, &id).exists() {
            return Ok(id);
        }
    }
    Err(io::Error::other("no free approval id"))
}

/// `disk.clean` with `{"class":"caches"}` is `disk-clean-caches`: the verb and its first argument that is a name or a
/// choice, not a digest or a machine-made id. Only `a-z`, `0-9` and single `-`, so it is safe in a file name and a command.
fn approval_label(verb: &str, args: &str) -> String {
    let args = json::parse(args).ok();
    let what = verb::find(verb)
        .into_iter()
        .flat_map(|v| v.args)
        .filter(|a| match a.kind {
            ArgKind::Enum(_) => true,
            ArgKind::Id(k) => !matches!(
                k,
                IdKind::Sha256 | IdKind::Plan | IdKind::Txn | IdKind::Job | IdKind::Approval
            ),
            _ => false,
        })
        .find_map(|a| args.as_ref()?.str_of(a.name))
        .unwrap_or_default();
    let mut out = String::new();
    let what: String = what.chars().take(APPROVAL_WORD_MAX).collect();
    for c in format!("{verb}-{what}").chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Where an approval is: asked, then approved by someone, then spent. Only this module moves it, under `SPEND`.
/// `by`: who approved it, `person` or `delegate <name>` (a delegate the person named).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalState {
    Pending,
    Approved { by: String },
    Used { by: String },
}

impl ApprovalState {
    /// The word in the file and in the `approval` list.
    pub fn name(&self) -> &'static str {
        match self {
            ApprovalState::Pending => "pending",
            ApprovalState::Approved { .. } => "approved",
            ApprovalState::Used { .. } => "used",
        }
    }
    pub fn by(&self) -> Option<&str> {
        match self {
            ApprovalState::Pending => None,
            ApprovalState::Approved { by } | ApprovalState::Used { by } => Some(by),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
    pub id: String,
    pub verb: String,
    /// The arguments as canonical JSON text, for the person who approves.
    pub args: String,
    /// The SHA-256 (hex) of `args`. The binding: a call whose canonical args hash differently cannot spend it.
    pub args_sha256: String,
    pub plan: Option<String>,
    pub class: String,
    state: ApprovalState,
    pub expires_ms: i64,
}

impl Approval {
    /// Write a new pending approval of this call.
    pub fn request(
        dir: &Path,
        id: String,
        (verb, args, plan, class): (&str, &str, Option<&str>, &str),
        now_ms: i64,
    ) -> io::Result<Approval> {
        let a = Approval {
            id,
            verb: verb.to_string(),
            args: args.to_string(),
            args_sha256: args_sha256(args),
            plan: plan.map(String::from),
            class: class.to_string(),
            state: ApprovalState::Pending,
            expires_ms: now_ms + APPROVAL_TTL_MS,
        };
        a.save(dir)?;
        Ok(a)
    }
    pub fn state(&self) -> &ApprovalState {
        &self.state
    }
    pub fn to_json(&self) -> Value {
        let mut o = json::obj(vec![
            ("id", json::s(&self.id)),
            ("verb", json::s(&self.verb)),
            ("args", json::s(&self.args)),
            ("args_sha256", json::s(&self.args_sha256)),
            ("plan", json::opt_s(&self.plan)),
            ("class", json::s(&self.class)),
            ("state", json::s(self.state.name())),
            ("expires_ms", ni(self.expires_ms)),
        ]);
        if let Some(by) = self.state.by() {
            o.set("by", json::s(by));
        }
        o
    }
    /// None for a word that is no state, and for an approved or spent record that does not say who approved it.
    pub fn from_json(v: &Value) -> Option<Approval> {
        let by = || v.str_of("by");
        let state = match v.str_of("state")?.as_str() {
            "pending" => ApprovalState::Pending,
            "approved" => ApprovalState::Approved { by: by()? },
            "used" => ApprovalState::Used { by: by()? },
            _ => return None,
        };
        Some(Approval {
            id: v.str_of("id")?,
            verb: v.str_of("verb")?,
            args: v.str_of("args")?,
            args_sha256: v.str_of("args_sha256")?,
            plan: v.str_of("plan"),
            class: v.str_of("class")?,
            state,
            expires_ms: v.get("expires_ms")?.as_i64()?,
        })
    }
    pub fn load(dir: &Path, id: &str) -> Option<Approval> {
        Approval::from_json(&read_json(&file_of(dir, id))?)
    }
    fn save(&self, dir: &Path) -> io::Result<()> {
        write_json(&file_of(dir, &self.id), &self.to_json(), 0o600)
    }
    pub fn expired(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_ms
    }
    /// Is this approval for exactly this call? The args match by their SHA-256, never by the stored text.
    pub fn binds(&self, verb: &str, args: &str, plan: Option<&str>, class: &str) -> bool {
        self.verb == verb
            && self.args_sha256 == args_sha256(args)
            && self.plan.as_deref() == plan
            && self.class == class
    }
}

/// The SHA-256 (hex) of an approval's canonical args text.
pub fn args_sha256(args: &str) -> String {
    crate::crypto::hex(&crate::crypto::sha256(args.as_bytes()))
}

/// Every approval record that reads.
fn approvals(dir: &Path) -> impl Iterator<Item = Approval> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Approval::from_json(&read_json(&e.path())?))
}

/// An unexpired approval that is bound to this call and waits for a person.
pub fn pending_approval(
    dir: &Path,
    (verb, args, plan, class): (&str, &str, Option<&str>, &str),
    now_ms: i64,
) -> Option<Approval> {
    approvals(dir).find(|a| {
        a.state == ApprovalState::Pending && !a.expired(now_ms) && a.binds(verb, args, plan, class)
    })
}

/// One change of an approval at a time. Only helperd writes approvals, so a lock in its process is enough.
static SPEND: Mutex<()> = Mutex::new(());

/// Why `approve_approval` refused.
#[derive(Debug)]
pub enum Refused {
    Unknown,
    Expired,
    /// Approved or spent before.
    Used,
    Io(io::Error),
}

/// Mark the pending, unexpired approval `id` approved by `by`. Read and write are one step, so of two approvers at once
/// only one gets it, and none writes over a record that is already spent.
pub fn approve_approval(dir: &Path, id: &str, by: &str, now_ms: i64) -> Result<Approval, Refused> {
    let _one = crate::lock(&SPEND);
    let mut a = Approval::load(dir, id).ok_or(Refused::Unknown)?;
    if a.state != ApprovalState::Pending {
        return Err(Refused::Used);
    }
    if a.expired(now_ms) {
        return Err(Refused::Expired);
    }
    a.state = ApprovalState::Approved { by: by.to_string() };
    a.save(dir).map_err(Refused::Io)?;
    Ok(a)
}

/// Spend the approved, unexpired approval that is bound to this call: find it and write `used` in one step, so two calls
/// at once never both get it. It is spent on disk before the call does anything: a crash after this leaves it spent.
/// `Ok(None)`: there is none.
pub fn spend_approval(
    dir: &Path,
    (verb, args, plan, class): (&str, &str, Option<&str>, &str),
    now_ms: i64,
) -> io::Result<Option<Approval>> {
    let _one = crate::lock(&SPEND);
    let found = approvals(dir).find_map(|a| {
        let ApprovalState::Approved { by } = &a.state else {
            return None;
        };
        let by = by.clone();
        (!a.expired(now_ms) && a.binds(verb, args, plan, class)).then_some((a, by))
    });
    let Some((mut a, by)) = found else {
        return Ok(None);
    };
    a.state = ApprovalState::Used { by };
    a.save(dir)?;
    Ok(Some(a))
}

/// Give back an approval that `spend_approval` returned. ONLY for a call that was refused before it changed anything. The
/// expiry stays, so it never lives longer than the person agreed to. `Ok(false)`: the record on disk is not the one that
/// was spent, and it is left alone.
pub fn give_back_approval(dir: &Path, spent: &Approval) -> io::Result<bool> {
    let _one = crate::lock(&SPEND);
    let ApprovalState::Used { by } = &spent.state else {
        return Ok(false);
    };
    if Approval::load(dir, &spent.id).as_ref() != Some(spent) {
        return Ok(false);
    }
    let mut a = spent.clone();
    a.state = ApprovalState::Approved { by: by.clone() };
    a.save(dir)?;
    Ok(true)
}

/// The approvals still in play at `now_ms`: `pending` (a person has not approved) or `approved` (not yet spent),
/// not expired, soonest to expire first. A spent or expired one is not listed.
pub fn live_approvals(dir: &Path, now_ms: i64) -> Vec<Approval> {
    let mut list: Vec<Approval> = approvals(dir)
        .filter(|a| !matches!(a.state, ApprovalState::Used { .. }) && !a.expired(now_ms))
        .collect();
    list.sort_by(|a, b| a.expires_ms.cmp(&b.expires_ms).then(a.id.cmp(&b.id)));
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_id_says_what_it_is_for() {
        for (verb, args, want) in [
            ("disk.clean", r#"{"class":"caches"}"#, "disk-clean-caches"),
            (
                "app.remove",
                r#"{"app":"mes","purge":true}"#,
                "app-remove-mes",
            ),
            (
                "prefs.set",
                r#"{"pref":"update.auto","value":"apply"}"#,
                "prefs-set-update-auto",
            ),
            ("apply", "{}", "apply"),
            // Text that is not a plain word never reaches the id as it is.
            (
                "disk.clean",
                r#"{"class":"../; rm \u001b[2K_"}"#,
                "disk-clean-rm-2",
            ),
            ("disk.clean", "not json", "disk-clean"),
        ] {
            assert_eq!(approval_label(verb, args), want, "{verb} {args}");
        }
        // The longest label of every verb still passes the id rule that `approval.ok` checks.
        let ok = verb::find("approval.ok").unwrap();
        for v in verb::VERBS {
            let args = Value::Obj(
                v.args
                    .iter()
                    .map(|a| (a.name.to_string(), json::s(&"x".repeat(4096))))
                    .collect(),
            );
            let dir = std::env::temp_dir();
            let id = new_approval_id(&dir, v.name, &json::to_string(&args)).unwrap();
            let call = json::obj(vec![("approval", json::s(&id))]);
            assert!(verb::validate_args(ok, &call).is_ok(), "{id}");
        }
    }

    #[test]
    fn an_approval_binds_the_sha256_of_its_args() {
        let args = r#"{"filevault":"keep","preset":"server"}"#;
        let a = Approval {
            id: "a_00000001".into(),
            verb: "setup.apply".into(),
            args: args.into(),
            args_sha256: args_sha256(args),
            plan: None,
            class: "owner".into(),
            state: ApprovalState::Approved {
                by: "delegate ci".into(),
            },
            expires_ms: 1,
        };
        assert!(a.binds("setup.apply", args, None, "owner"));
        assert!(!a.binds(
            "setup.apply",
            r#"{"filevault":"on","preset":"server"}"#,
            None,
            "owner"
        ));
        // Editing the stored text does not move the binding: the hash decides.
        let mut edited = a.clone();
        edited.args = r#"{"filevault":"on","preset":"server"}"#.into();
        assert!(!edited.binds("setup.apply", &edited.args.clone(), None, "owner"));
        assert_eq!(Approval::from_json(&a.to_json()), Some(a));
    }

    const CALL: (&str, &str, Option<&str>, &str) = ("expose.lan", "{}", None, "owner");

    fn approved(dir: &Path, id: &str) -> Approval {
        let a = Approval {
            id: id.into(),
            verb: "expose.lan".into(),
            args: "{}".into(),
            args_sha256: args_sha256("{}"),
            plan: None,
            class: "owner".into(),
            state: ApprovalState::Approved {
                by: "person".into(),
            },
            expires_ms: 1000,
        };
        a.save(dir).unwrap();
        a
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bhc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn one_approval_is_spent_by_one_of_many_calls_at_once() {
        let d = dir("spend");
        for round in 0..50 {
            approved(&d, "a_00000001");
            let go = std::sync::Barrier::new(8);
            let spend = || {
                go.wait();
                usize::from(spend_approval(&d, CALL, 1).unwrap().is_some())
            };
            let got: usize = std::thread::scope(|sc| {
                let calls: Vec<_> = (0..8).map(|_| sc.spawn(spend)).collect();
                calls.into_iter().map(|c| c.join().unwrap()).sum()
            });
            assert_eq!(got, 1, "round {round}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_given_back_approval_keeps_its_expiry_and_a_crash_leaves_it_spent() {
        let d = dir("giveback");
        let a = approved(&d, "a_00000002");
        let spent = spend_approval(&d, CALL, 1).unwrap().unwrap();
        // A crash here: `used` is on disk, and nothing brings it back.
        assert_eq!(Approval::load(&d, &a.id).unwrap().state.name(), "used");
        assert_eq!(spend_approval(&d, CALL, 1).unwrap(), None);
        // Given back: the same record as before, for one more spend, and only until the same moment.
        assert!(give_back_approval(&d, &spent).unwrap());
        assert_eq!(Approval::load(&d, &a.id), Some(a));
        assert_eq!(spend_approval(&d, CALL, 1000).unwrap(), None, "expired");
        assert!(spend_approval(&d, CALL, 999).unwrap().is_some());
        // A record that is gone, or that is not the spent one, is left alone.
        std::fs::remove_file(file_of(&d, &spent.id)).unwrap();
        assert!(!give_back_approval(&d, &spent).unwrap());
        assert!(!file_of(&d, &spent.id).exists());
        let other = approved(&d, "a_00000002");
        assert!(!give_back_approval(&d, &spent).unwrap());
        assert!(!give_back_approval(&d, &other).unwrap(), "never spent");
        let _ = std::fs::remove_dir_all(&d);
    }
}
