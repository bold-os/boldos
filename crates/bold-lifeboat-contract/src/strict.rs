//! The strict reader of the small JSON files that the lifeboat acts on: the rules, the role and pool uids beside them, the
//! owner's policy, `guests.json` and the host hint.
//!
//! `read_checked` reads from a checked descriptor (`crate::checked`, which `crates/bold-helper-core/src/safe_read.rs`
//! uses too): opened with `O_NOFOLLOW` and `O_NONBLOCK`, then `fstat` on the open descriptor: a regular file, one link,
//! the expected owner, mode 0644 or tighter (no group or other write bit), at most `max` bytes. `only_keys`, `uint` and
//! `ranged` are the checks every parser of such a file uses. A file that fails any check is refused as a whole, and the
//! caller says what runs instead.

use crate::checked::{checked_open, Failed, Refusal, Want};
use bold_proto::json::Value;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Why a file was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Absent,
    /// It could not be opened or read now (a full file table, a disk error). The file itself may be good, so a caller
    /// that reads only on a change tries again at its next poll.
    Io(String),
    Unsafe(String),
    Invalid(String),
}

impl Refused {
    /// The refusal in words; `what` names the file ("rules file").
    pub fn text_as(&self, what: &str) -> String {
        match self {
            Refused::Absent => format!("no {what}"),
            Refused::Io(w) => format!("unreadable {what}: {w}"),
            Refused::Unsafe(w) => format!("unsafe {what}: {w}"),
            Refused::Invalid(w) => format!("invalid {what}: {w}"),
        }
    }
}

/// Open and check (see the module doc), then read the file from the same descriptor. `owner` must own it, and it is at
/// most `max` bytes. Returns the text and the stamp of the checked file.
pub fn read_checked(path: &Path, owner: u32, max: u64) -> Result<(String, Stamp), Refused> {
    let want = Want {
        owner: Some(owner),
        one_link: true,
        no_other_write: true,
        max_len: Some(max),
    };
    let (f, m) = checked_open(path, want).map_err(|r| match r {
        Refusal::Absent => Refused::Absent,
        Refusal::Link => Refused::Unsafe("is a symlink".into()),
        Refusal::Open(e) => Refused::Io(format!("cannot open: {e}")),
        Refusal::Stat(e) => Refused::Io(format!("fstat: {e}")),
        Refusal::Check(c, m) => Refused::Unsafe(match c {
            Failed::NotFile => "is not a regular file".into(),
            Failed::Links => format!("has {} hard links", m.nlink),
            Failed::Owner => format!("is owned by uid {}, not {owner}", m.uid),
            Failed::Mode => format!("mode {:o} is group or world writable", m.mode),
            Failed::TooLong => format!("is {} bytes, over the cap", m.len),
        }),
    })?;
    let mut s = String::new();
    f.take(max)
        .read_to_string(&mut s)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidData => Refused::Invalid("not UTF-8".into()),
            _ => Refused::Io(format!("read: {e}")),
        })?;
    Ok((s, Stamp::of(&m)))
}

/// A file's identity for the re-read check. The inode catches a file replaced by rename inside one mtime tick (helperd
/// writes a new file and renames it over the old one). The owner and the mode are in it so a `chmod` that makes a refused
/// file acceptable (or the reverse) is seen without a rewrite. The ctime and the link count are not: any user can make a
/// hard link to a file they can read, and a reload would then refuse the file and disarm a running lifeboat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub ino: u64,
    pub mtime_ns: i64,
    pub uid: u32,
    pub mode: u32,
}

impl Stamp {
    fn of(m: &std::fs::Metadata) -> Stamp {
        let ns = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
        Stamp {
            ino: m.ino(),
            mtime_ns: ns(m.mtime(), m.mtime_nsec()),
            uid: m.uid(),
            mode: m.mode(),
        }
    }

    /// The mtime in whole seconds since the epoch.
    pub fn mtime_s(&self) -> i64 {
        self.mtime_ns.div_euclid(1_000_000_000)
    }
}

/// The stamp of `path` without following a link.
pub fn stamp_of(path: &Path) -> Option<Stamp> {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some(Stamp::of(&m))
}

/// `v` is an object, each of its keys is one of `allowed`, and none is there twice. The message has at most 64 characters
/// of the key: it goes into status.json, which has a fixed buffer.
pub fn only_keys(v: &Value, allowed: &[&str], what: &str) -> Result<(), Refused> {
    let o = v
        .as_obj()
        .ok_or_else(|| Refused::Invalid(format!("{what} is not an object")))?;
    for (i, (k, _)) in o.iter().enumerate() {
        if !allowed.contains(&k.as_str()) {
            return Err(Refused::Invalid(format!("unknown key {what}.{k:.64}")));
        }
        // The reader keeps a repeated key and `get` takes the first: `"mode":"armed","mode":"off"` would read armed.
        if o.iter().take(i).any(|(j, _)| j == k) {
            return Err(Refused::Invalid(format!("key {what}.{k:.64} twice")));
        }
    }
    Ok(())
}

/// A whole number from 0 to `max`. An absent value (None) is refused.
pub fn uint<'a>(v: impl Into<Option<&'a Value>>, what: &str, max: u64) -> Result<u64, Refused> {
    let n = v
        .into()
        .and_then(Value::as_i64)
        .ok_or_else(|| Refused::Invalid(format!("{what} is not an integer")))?;
    let n = u64::try_from(n).map_err(|_| Refused::Invalid(format!("{what} is negative")))?;
    if n > max {
        return Err(Refused::Invalid(format!("{what} {n} is over {max}")));
    }
    Ok(n)
}

/// A whole number from `lo` to `hi`.
pub fn ranged(v: &Value, what: &str, lo: u64, hi: u64) -> Result<u64, Refused> {
    let n = uint(v, what, hi)?;
    if n < lo {
        return Err(Refused::Invalid(format!("{what} {n} is under {lo}")));
    }
    Ok(n)
}
