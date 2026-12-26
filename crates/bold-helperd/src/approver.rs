//! The approval passphrase (`docs/history/architecture-v0.1.md` section 2, "The human factor"). A person sets it with
//! `sudo boldos approval passphrase set` or at the first `sudo boldos setup`; a Tier 2 call from another class
//! may then carry it as its human factor (bold-web forwards it). Only helperd verifies it.
//!
//! The hash is PBKDF2-HMAC-SHA256, 600000 iterations, a 16-byte salt from `/dev/urandom`, in root-owned
//! `<state>/approval.hash` (0600): `{"format":"pbkdf2-sha256","iter":600000,"salt":hex,"hash":hex}`. The format
//! tag lets a later Argon2id be a re-hash at the next set. Five wrong tries lock it for 15 minutes; the count
//! lives in `<state>/approval.tries` (0600), so a restart does not reset it. `sudo boldos approval reset` clears
//! both. The passphrase is never written to a file, an event, an audit line, a job or an error.
//!
//! The rules are pure functions (`Hash`, `gate`, `record`, `check_new`); the file reads and writes are at the end.

use crate::crypto::{ct_eq, hex, pbkdf2_sha256, unhex};
use crate::store;
use bold_proto::json::{obj, s, Value};
use bold_proto::time::fmt_ts;
use bold_proto::{Envelope, ExitCode};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const FORMAT: &str = "pbkdf2-sha256";
/// Production iterations. A hash file with fewer is refused outside test mode.
pub const ITER: u32 = 600_000;
/// Test mode only, so the suite stays fast.
pub const TEST_ITER: u32 = 1_000;
pub const MAX_FAILS: u32 = 5;
pub const LOCK_MS: i64 = 15 * 60 * 1000;
pub const MIN_LEN: usize = 8;
pub const MAX_LEN: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hash {
    pub iter: u32,
    pub salt: Vec<u8>,
    pub hash: Vec<u8>,
}

impl Hash {
    pub fn make(pass: &str, salt: &[u8], iter: u32) -> Hash {
        let mut out = [0u8; 32];
        pbkdf2_sha256(pass.as_bytes(), salt, iter, &mut out);
        Hash {
            iter,
            salt: salt.to_vec(),
            hash: out.to_vec(),
        }
    }
    pub fn check(&self, pass: &str) -> bool {
        ct_eq(&Hash::make(pass, &self.salt, self.iter).hash, &self.hash)
    }
    pub fn to_json(&self) -> Value {
        obj(vec![
            ("format", s(FORMAT)),
            ("iter", store::ni(i64::from(self.iter))),
            ("salt", s(&hex(&self.salt))),
            ("hash", s(&hex(&self.hash))),
        ])
    }
    /// `None` for another format, a short salt, a hash that is not 32 bytes, or fewer than `min_iter` rounds.
    pub fn from_json(v: &Value, min_iter: u32) -> Option<Hash> {
        if v.str_of("format").as_deref() != Some(FORMAT) {
            return None;
        }
        let iter = u32::try_from(v.get("iter")?.as_i64()?).ok()?;
        let h = Hash {
            iter,
            salt: unhex(&v.str_of("salt")?)?,
            hash: unhex(&v.str_of("hash")?)?,
        };
        (iter >= min_iter && h.salt.len() >= 16 && h.hash.len() == 32).then_some(h)
    }
}

/// The failed-try count and the lock, as stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tries {
    pub failed: u32,
    pub locked_until_ms: i64,
}

/// `Some(until)` while the lock holds: no check runs and no try is counted.
pub fn gate(t: Tries, now_ms: i64) -> Option<i64> {
    (t.locked_until_ms > now_ms).then_some(t.locked_until_ms)
}

/// The count after one check. A right passphrase clears it; the fifth wrong one locks for 15 minutes.
pub fn record(t: Tries, ok: bool, now_ms: i64) -> Tries {
    if ok {
        return Tries::default();
    }
    let failed = t.failed + 1;
    if failed >= MAX_FAILS {
        Tries {
            failed: 0,
            locked_until_ms: now_ms + LOCK_MS,
        }
    } else {
        Tries {
            failed,
            locked_until_ms: 0,
        }
    }
}

/// The rules for a new passphrase. The message never quotes it.
pub fn check_new(pass: &str) -> Result<(), &'static str> {
    if pass.chars().count() < MIN_LEN {
        Err("the passphrase needs at least 8 characters")
    } else if pass.len() > MAX_LEN {
        Err("the passphrase is longer than 256 bytes")
    } else if pass.chars().any(char::is_control) {
        Err("the passphrase may not hold a control character")
    } else if pass.trim().is_empty() {
        Err("the passphrase may not be only spaces")
    } else {
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Wrong {
        left: u32,
    },
    Locked {
        until_ms: i64,
    },
    NotSet,
    /// The hash file does not parse, or it is weaker than production allows.
    Damaged,
}

impl Verdict {
    /// The answer that refuses a call of `verb`; None when the passphrase passed. Fixed text: none quotes the
    /// passphrase. `locked` and `damaged` are what the caller suggests in those two states.
    pub fn refusal(
        &self,
        verb: &str,
        locked: &str,
        damaged: Option<&str>,
    ) -> Option<(ExitCode, Envelope)> {
        let refused = ExitCode::RefusedByPolicy;
        let (exit, msg, hint) = match *self {
            Verdict::Ok => return None,
            Verdict::Wrong { left } => (
                refused,
                format!(
                    "wrong approval passphrase ({left} more wrong tries lock it for 15 minutes)"
                ),
                None,
            ),
            Verdict::Locked { until_ms } => (
                refused,
                format!(
                    "too many wrong approval passphrases; try again after {}",
                    fmt_ts(until_ms)
                ),
                Some(locked),
            ),
            Verdict::NotSet => (
                refused,
                "no approval passphrase is set".to_string(),
                Some("sudo boldos approval passphrase set"),
            ),
            Verdict::Damaged => (
                ExitCode::Internal,
                "approval.hash cannot be read or is weaker than allowed".to_string(),
                damaged,
            ),
        };
        Some((exit, Envelope::fail(verb, &msg, hint)))
    }
}

// ── files ───────────────────────────────────────────────────────────────────────────────────────

/// One check at a time, so two connections cannot both spend the fifth try.
static CHECK: Mutex<()> = Mutex::new(());

fn hash_file(state: &Path) -> PathBuf {
    state.join("approval.hash")
}

fn tries_file(state: &Path) -> PathBuf {
    state.join("approval.tries")
}

pub fn iterations(test_mode: bool) -> u32 {
    if test_mode {
        TEST_ITER
    } else {
        ITER
    }
}

pub fn is_set(state: &Path) -> bool {
    hash_file(state).is_file()
}

fn read_tries(state: &Path) -> Tries {
    store::read_json(&tries_file(state))
        .map(|v| Tries {
            failed: v.get("failed").and_then(Value::as_i64).unwrap_or(0) as u32,
            locked_until_ms: v
                .get("locked_until_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        })
        .unwrap_or_default()
}

fn write_tries(state: &Path, t: Tries) -> io::Result<()> {
    let v = obj(vec![
        ("failed", store::ni(i64::from(t.failed))),
        ("locked_until_ms", store::ni(t.locked_until_ms)),
    ]);
    store::write_json(&tries_file(state), &v, 0o600)
}

/// Check a passphrase against `approval.hash`, under the rate limit.
pub fn verify(state: &Path, test_mode: bool, pass: &str, now_ms: i64) -> Verdict {
    let _one = crate::lock(&CHECK);
    let Some(v) = store::read_json(&hash_file(state)) else {
        return if is_set(state) {
            Verdict::Damaged
        } else {
            Verdict::NotSet
        };
    };
    let tries = read_tries(state);
    if let Some(until_ms) = gate(tries, now_ms) {
        return Verdict::Locked { until_ms };
    }
    let Some(h) = Hash::from_json(&v, iterations(test_mode)) else {
        return Verdict::Damaged;
    };
    let ok = h.check(pass);
    let next = record(tries, ok, now_ms);
    if next != tries {
        if let Err(e) = write_tries(state, next) {
            // Fail closed: a try that cannot be counted does not pass.
            bold_proto::logeln!("bold-helperd: approval.tries not written: {e}");
            return Verdict::Damaged;
        }
    }
    match (ok, gate(next, now_ms)) {
        (true, _) => Verdict::Ok,
        (false, Some(until_ms)) => Verdict::Locked { until_ms },
        (false, None) => Verdict::Wrong {
            left: MAX_FAILS - next.failed,
        },
    }
}

/// Hash and store a new passphrase. The caller has checked it with `check_new`. Clears the try count.
pub fn set(state: &Path, test_mode: bool, pass: &str) -> io::Result<()> {
    let mut salt = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut salt)?;
    let h = Hash::make(pass, &salt, iterations(test_mode));
    let _one = crate::lock(&CHECK);
    store::write_json(&hash_file(state), &h.to_json(), 0o600)?;
    remove(&tries_file(state)).map(|_| ())
}

/// Clear the passphrase and the try count. True when a passphrase was set.
pub fn reset(state: &Path) -> io::Result<bool> {
    let _one = crate::lock(&CHECK);
    let had = remove(&hash_file(state))?;
    remove(&tries_file(state))?;
    Ok(had)
}

fn remove(p: &Path) -> io::Result<bool> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_checks_and_round_trips() {
        let h = Hash::make("correct horse", &[7u8; 16], 2);
        assert!(h.check("correct horse"));
        assert!(!h.check("correct horsf"));
        assert_eq!(Hash::from_json(&h.to_json(), 2), Some(h.clone()));
        assert_eq!(
            Hash::from_json(&h.to_json(), ITER),
            None,
            "production refuses a weak hash"
        );
        let mut other = h.to_json();
        other.set("format", s("argon2id"));
        assert_eq!(Hash::from_json(&other, 2), None);
        // RFC 7914's 1-iteration vector, through the stored form.
        let v = Hash::make("passwd", b"salt", 1);
        assert_eq!(&hex(&v.hash)[..16], "55ac046e56e3089f");
    }

    #[test]
    fn five_wrong_tries_lock_for_15_minutes() {
        let mut t = Tries::default();
        for n in 1..MAX_FAILS {
            t = record(t, false, 1000);
            assert_eq!((t.failed, gate(t, 1000)), (n, None));
        }
        t = record(t, false, 1000);
        assert_eq!(gate(t, 1000), Some(1000 + LOCK_MS));
        assert_eq!(gate(t, 1000 + LOCK_MS - 1), Some(1000 + LOCK_MS));
        assert_eq!(gate(t, 1000 + LOCK_MS), None);
        assert_eq!(record(t, true, 5), Tries::default());
        assert_eq!(
            record(
                Tries {
                    failed: 3,
                    locked_until_ms: 0
                },
                true,
                5
            ),
            Tries::default()
        );
    }

    #[test]
    fn new_passphrase_rules() {
        assert!(check_new("short").is_err());
        assert!(check_new("long enough").is_ok());
        assert!(check_new("tab\there!").is_err());
        assert!(check_new(&"x".repeat(257)).is_err());
    }
}
