//! The checked open: the one way the root helper and the lifeboat open a file that another uid could have placed.
//! A path check before the open is not enough (a link can be swapped in between, or a root-owned file hard-linked
//! in), so the checks run on the OPEN descriptor, and the caller reads from that same descriptor:
//!
//! 1. open with `O_NOFOLLOW` (a link in the last component is refused) and `O_NONBLOCK` (a planted FIFO does not
//!    hang the open);
//! 2. `fstat` the descriptor, then check, in this order: a regular file, one link, the owner, no group or other
//!    write bit, the size cap. `Want` says which checks run.
//!
//! Users: `bold-helper-core` `safe_read` (the supervisor's files), `strict::read_checked` (the lifeboat's rules) and
//! the lifeboat's own small files (`bold-lifeboat` `ownfile.rs`, `world.rs`). Each caller words its own refusal.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// `ELOOP`: `O_NOFOLLOW` met a link. All three by name: the numbers differ between systems, and a wrong `O_NOFOLLOW`
/// would drop the link check without an error (scripts/platform-boundary.mts).
pub use nix::libc::{ELOOP, O_NOFOLLOW, O_NONBLOCK};

/// Which checks run after the open (a regular file is always checked).
#[derive(Clone, Copy, Debug, Default)]
pub struct Want {
    /// The uid that must own the file. None: any owner.
    pub owner: Option<u32>,
    /// Exactly one link (a hard link to another file has two).
    pub one_link: bool,
    /// No group or other write bit (mode & 0o022 == 0).
    pub no_other_write: bool,
    /// A longer file is refused. None: any length (the caller reads only what it wants).
    pub max_len: Option<u64>,
}

/// The check that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failed {
    NotFile,
    Links,
    Owner,
    Mode,
    TooLong,
}

/// Why a file was not opened.
#[derive(Debug)]
pub enum Refusal {
    /// No such file.
    Absent,
    /// The last component is a symlink.
    Link,
    /// Any other open error.
    Open(io::Error),
    /// `fstat` on the open descriptor failed.
    Stat(io::Error),
    /// A check failed; what the open file has, for the caller's message.
    Check(Failed, Seen),
}

/// What a refused file has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    pub uid: u32,
    /// The permission bits (mode & 0o7777).
    pub mode: u32,
    pub nlink: u64,
    pub len: u64,
}

/// Open `path` for reading and check the open descriptor (see the module doc).
pub fn checked_open(path: &Path, want: Want) -> Result<(File, Metadata), Refusal> {
    let f = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Refusal::Absent),
        Err(e) if e.raw_os_error() == Some(ELOOP) => return Err(Refusal::Link),
        Err(e) => return Err(Refusal::Open(e)),
    };
    let m = f.metadata().map_err(Refusal::Stat)?;
    let failed = if !m.file_type().is_file() {
        Some(Failed::NotFile)
    } else if want.one_link && m.nlink() != 1 {
        Some(Failed::Links)
    } else if want.owner.is_some_and(|o| m.uid() != o) {
        Some(Failed::Owner)
    } else if want.no_other_write && m.mode() & 0o022 != 0 {
        Some(Failed::Mode)
    } else if want.max_len.is_some_and(|max| m.len() > max) {
        Some(Failed::TooLong)
    } else {
        None
    };
    match failed {
        Some(c) => Err(Refusal::Check(
            c,
            Seen {
                uid: m.uid(),
                mode: m.mode() & 0o7777,
                nlink: m.nlink(),
                len: m.len(),
            },
        )),
        None => Ok((f, m)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn me() -> u32 {
        bold_sys::euid()
    }

    fn failed(r: Result<(File, Metadata), Refusal>) -> Failed {
        match r {
            Err(Refusal::Check(c, _)) => c,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn each_check_refuses_and_a_plain_file_opens() {
        let d = std::env::temp_dir().join(format!("bold-lbc-checked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a");
        std::fs::write(&f, "hello").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        let all = Want {
            owner: Some(me()),
            one_link: true,
            no_other_write: true,
            max_len: Some(5),
        };
        assert!(checked_open(&f, all).is_ok());
        assert!(matches!(
            checked_open(&d.join("none"), all),
            Err(Refusal::Absent)
        ));
        std::os::unix::fs::symlink(&f, d.join("l")).unwrap();
        assert!(matches!(
            checked_open(&d.join("l"), all),
            Err(Refusal::Link)
        ));
        assert_eq!(failed(checked_open(&d, all)), Failed::NotFile);
        let other = me().wrapping_add(1);
        let owner = Want {
            owner: Some(other),
            ..all
        };
        assert_eq!(failed(checked_open(&f, owner)), Failed::Owner);
        assert_eq!(
            failed(checked_open(
                &f,
                Want {
                    max_len: Some(4),
                    ..all
                }
            )),
            Failed::TooLong
        );
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(failed(checked_open(&f, all)), Failed::Mode);
        assert!(checked_open(
            &f,
            Want {
                no_other_write: false,
                ..all
            }
        )
        .is_ok());
        std::fs::hard_link(&f, d.join("h")).unwrap();
        assert_eq!(
            failed(checked_open(
                &f,
                Want {
                    no_other_write: false,
                    ..all
                }
            )),
            Failed::Links
        );
        // Negative control: with no checks asked, only "a regular file" is left.
        assert!(checked_open(&f, Want::default()).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }
}
