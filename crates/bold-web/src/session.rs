//! Sessions and one-time links. No cookies: a session token lives in the page's memory and comes back in an
//! `Authorization: Bearer <token>` header (a cookie ignores the port, so an app UI on another loopback port
//! would receive it; `docs/history/architecture-v0.1.md` section 8).
//!
//! A one-time link: helperd mints a token and stores only its SHA-256 in `<links>/<sha256>.json`
//! (`{"v":1,"kind","expires_ms"}`, `crates/bold-helperd/src/dashboard.rs`). To spend one, bold-web hashes the
//! presented token, reads that file, checks the time, and creates `<dir>/spent/<sha256>` with `create_new`: the
//! create is atomic, so two requests with one token cannot both win.
//!
//! A session: 32 random bytes as hex. `<dir>/sessions/<sha256>` holds its expiry (0600, in `_boldweb`'s 0700
//! home). Only hashes are on disk.

use bold_proto::json::{self, obj, Value};
use bold_proto::sha256::{hex, sha256};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// A session lasts 12 hours from sign-in.
pub const SESSION_TTL_MS: i64 = 12 * 3600 * 1000;
/// A spent-link record is kept a little longer than the longest link (24 h), then pruned.
const SPENT_KEEP_MS: i64 = 25 * 3600 * 1000;

#[derive(Debug, PartialEq, Eq)]
pub enum ClaimError {
    Malformed,
    Unknown,
    Expired,
    Spent,
    Io(String),
}

impl ClaimError {
    pub fn text(&self) -> String {
        match self {
            ClaimError::Malformed => "that is not a dashboard link token".into(),
            ClaimError::Unknown => "unknown link: run `boldos dashboard link` for a new one".into(),
            ClaimError::Expired => {
                "the link expired: run `boldos dashboard link` for a new one".into()
            }
            ClaimError::Spent => "the link was already used: run `boldos dashboard link`".into(),
            ClaimError::Io(e) => format!("cannot record the link: {e}"),
        }
    }
}

pub struct Store {
    pub dir: PathBuf,
    pub links: PathBuf,
}

/// 64 lowercase hex digits.
pub fn token_shape_ok(t: &str) -> bool {
    t.len() == 64
        && t.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn hash_of(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
}

fn random_token() -> io::Result<String> {
    let mut raw = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(hex(&raw))
}

fn read_json(p: &Path) -> Option<Value> {
    json::parse(&std::fs::read_to_string(p).ok()?).ok()
}

fn mkdir(p: &Path) -> io::Result<()> {
    std::fs::create_dir_all(p)?;
    std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o700))
}

/// Create `path` with `text`, 0600, failing when it exists.
fn create_new(path: &Path, text: &str) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// Remove the records whose time is over. One that cannot be read may be another sign-in's, between its create and its
/// write: it goes only when the file itself is older than every record's life.
fn prune(dir: &Path, older_than_ms: i64, key: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let t = read_json(&e.path()).and_then(|v| v.get(key).and_then(Value::as_i64));
        let over = match t {
            Some(t) => t <= older_than_ms,
            None => e.metadata().and_then(|m| m.modified()).is_ok_and(|m| {
                m.elapsed()
                    .is_ok_and(|a| a.as_millis() > SPENT_KEEP_MS as u128)
            }),
        };
        if over {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl Store {
    pub fn open(dir: &Path, links: &Path) -> io::Result<Store> {
        mkdir(&dir.join("sessions"))?;
        mkdir(&dir.join("spent"))?;
        Ok(Store {
            dir: dir.to_path_buf(),
            links: links.to_path_buf(),
        })
    }

    /// Spend a one-time link token. Ok: it was valid and is now spent.
    pub fn spend_link(&self, token: &str, now_ms: i64) -> Result<(), ClaimError> {
        if !token_shape_ok(token) {
            return Err(ClaimError::Malformed);
        }
        let h = hash_of(token);
        let rec = read_json(&self.links.join(format!("{h}.json"))).ok_or(ClaimError::Unknown)?;
        let expires = rec.get("expires_ms").and_then(Value::as_i64).unwrap_or(0);
        if expires <= now_ms {
            return Err(ClaimError::Expired);
        }
        prune(&self.dir.join("spent"), now_ms - SPENT_KEEP_MS, "spent_ms");
        let text = json::to_string(&obj(vec![("spent_ms", json::n(now_ms as f64))]));
        match create_new(&self.dir.join("spent").join(&h), &text) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(ClaimError::Spent),
            Err(e) => Err(ClaimError::Io(e.to_string())),
        }
    }

    /// A new session; returns its token.
    pub fn new_session(&self, now_ms: i64) -> io::Result<String> {
        prune(&self.dir.join("sessions"), now_ms, "expires_ms");
        let token = random_token()?;
        let text = json::to_string(&obj(vec![(
            "expires_ms",
            json::n((now_ms + SESSION_TTL_MS) as f64),
        )]));
        create_new(&self.dir.join("sessions").join(hash_of(&token)), &text)?;
        Ok(token)
    }

    /// The `Authorization` header names a live session.
    pub fn check(&self, authorization: Option<&str>, now_ms: i64) -> bool {
        let Some(token) = authorization.and_then(|a| a.strip_prefix("Bearer ")) else {
            return false;
        };
        if !token_shape_ok(token) {
            return false;
        }
        read_json(&self.dir.join("sessions").join(hash_of(token)))
            .and_then(|v| v.get("expires_ms").and_then(Value::as_i64))
            .is_some_and(|exp| exp > now_ms)
    }

    pub fn end(&self, authorization: Option<&str>) {
        if let Some(t) = authorization.and_then(|a| a.strip_prefix("Bearer ")) {
            if token_shape_ok(t) {
                let _ = std::fs::remove_file(self.dir.join("sessions").join(hash_of(t)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rig(tag: &str) -> (PathBuf, Store) {
        let root = std::env::temp_dir().join(format!("bws{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("links")).unwrap();
        let st = Store::open(&root.join("web"), &root.join("links")).unwrap();
        (root, st)
    }

    fn link(root: &Path, token: &str, expires_ms: i64) {
        std::fs::write(
            root.join("links").join(format!("{}.json", hash_of(token))),
            format!("{{\"v\":1,\"kind\":\"link\",\"expires_ms\":{expires_ms}}}"),
        )
        .unwrap();
    }

    #[test]
    fn a_link_is_spent_once() {
        let (root, st) = rig("once");
        let t = "a".repeat(64);
        link(&root, &t, 10_000);
        assert_eq!(st.spend_link(&t, 1_000), Ok(()));
        assert_eq!(st.spend_link(&t, 1_001), Err(ClaimError::Spent));
        assert_eq!(
            st.spend_link(&"b".repeat(64), 1_000),
            Err(ClaimError::Unknown)
        );
        let late = "c".repeat(64);
        link(&root, &late, 500);
        assert_eq!(st.spend_link(&late, 1_000), Err(ClaimError::Expired));
        assert_eq!(st.spend_link("../../x", 0), Err(ClaimError::Malformed));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Another sign-in is between the create and the write of its file: the file is there and still empty.
    #[test]
    fn a_record_that_is_still_being_written_stays() {
        let (root, st) = rig("half");
        let t = "a".repeat(64);
        let now = SESSION_TTL_MS * 1_000;
        link(&root, &t, now + 1);
        let spent = root.join("web/spent").join(hash_of(&t));
        std::fs::write(&spent, "").unwrap();
        assert_eq!(st.spend_link(&t, now), Err(ClaimError::Spent));
        let half = root.join("web/sessions").join(hash_of(&t));
        std::fs::write(&half, "").unwrap();
        st.new_session(now).unwrap();
        assert!(half.exists());
        // One that a crash left goes when it is old.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(26 * 3600);
        let f = std::fs::File::options().write(true).open(&half).unwrap();
        f.set_modified(old).unwrap();
        st.new_session(now).unwrap();
        assert!(!half.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_session_needs_the_bearer_header() {
        let (root, st) = rig("sess");
        let t = st.new_session(1_000).unwrap();
        assert!(st.check(Some(&format!("Bearer {t}")), 2_000));
        assert!(!st.check(Some(&t), 2_000), "no scheme");
        assert!(!st.check(None, 2_000));
        assert!(!st.check(Some(&format!("Bearer {t}")), 1_000 + SESSION_TTL_MS));
        st.end(Some(&format!("Bearer {t}")));
        assert!(!st.check(Some(&format!("Bearer {t}")), 2_000));
        let _ = std::fs::remove_dir_all(root);
    }
}
