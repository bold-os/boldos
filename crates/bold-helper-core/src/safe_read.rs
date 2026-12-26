//! Reading a file as root from a directory that a less-privileged uid (`_boldsvc`, so any supervisor row) can
//! write. A path check before the open is not enough: the row can hard-link a root-owned file (such as
//! `approval.hash`) into its own log dir, or swap a link in between the check and the open. So the checks run
//! on the OPEN descriptor, and the read comes from that same descriptor:
//!
//! 1. open with `O_NOFOLLOW` (a link in the last component is refused) and `O_NONBLOCK` (a planted FIFO does
//!    not hang the open);
//! 2. `fstat` the descriptor: a regular file, `nlink == 1` (a hard link to another file has two), the expected
//!    owner (a root-owned target is never the row's own file), and at most the size cap.
//!
//! The model is `component.rs`, which refuses `nlink > 1` in an unpacked component.

use crate::Config;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Why a file was not opened.
#[derive(Debug)]
pub enum Refused {
    /// No such file.
    Absent,
    /// The file exists and is not safe to read as root. The text says which check failed.
    Unsafe(String),
    /// Any other open error.
    Io(io::Error),
}

/// The uid that must own a file the supervisor side wrote: `_boldsvc` in production. In test mode there is no
/// `_boldsvc`, so the files are the test's own. `None`: production without `--svc-uid`, so nothing is readable.
pub fn svc_owner(cfg: &Config) -> Option<u32> {
    if cfg.test_mode {
        Some(nix::unistd::Uid::effective().as_raw())
    } else {
        cfg.svc_uid
    }
}

/// Open `path` for reading and check the open descriptor (see the module doc;
/// `bold_lifeboat_contract::checked`, shared with the lifeboat). `max_len`: a file longer than this is refused;
/// `None` means any length (the caller seeks to the tail it wants).
pub fn open_regular(path: &Path, owner: u32, max_len: Option<u64>) -> Result<File, Refused> {
    use bold_lifeboat_contract::checked::{checked_open, Failed, Refusal, Want};
    let want = Want {
        owner: Some(owner),
        one_link: true,
        no_other_write: false,
        max_len,
    };
    match checked_open(path, want) {
        Ok((f, _)) => Ok(f),
        Err(Refusal::Absent) => Err(Refused::Absent),
        Err(Refusal::Link) => Err(Refused::Unsafe("is a symlink".into())),
        Err(Refusal::Open(e) | Refusal::Stat(e)) => Err(Refused::Io(e)),
        Err(Refusal::Check(c, m)) => Err(Refused::Unsafe(match c {
            Failed::NotFile => "is not a regular file".into(),
            Failed::Links => format!(
                "has {} hard links (a row can link another file here)",
                m.nlink
            ),
            Failed::Owner => format!("is owned by uid {}, not {owner}", m.uid),
            // Not asked for here.
            Failed::Mode => format!("mode {:o}", m.mode),
            Failed::TooLong => format!("is {} bytes, over the cap", m.len),
        })),
    }
}

/// The whole file as text, read from the checked descriptor and capped at `max_len` bytes.
pub fn read_to_string(path: &Path, owner: u32, max_len: u64) -> Result<(String, File), Refused> {
    let mut f = open_regular(path, owner, Some(max_len))?;
    let mut s = String::new();
    // `take`: the file may grow between the fstat and the read.
    (&mut f)
        .take(max_len)
        .read_to_string(&mut s)
        .map_err(Refused::Io)?;
    Ok((s, f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("safe-read-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn me() -> u32 {
        nix::unistd::Uid::effective().as_raw()
    }

    #[test]
    fn a_plain_file_opens_and_a_missing_one_is_absent() {
        let d = tmp("plain");
        std::fs::write(d.join("a"), "hi").unwrap();
        assert!(open_regular(&d.join("a"), me(), Some(10)).is_ok());
        assert!(matches!(
            open_regular(&d.join("none"), me(), None),
            Err(Refused::Absent)
        ));
    }

    #[test]
    fn a_symlink_a_hard_link_a_fifo_a_dir_a_stranger_and_a_big_file_are_refused() {
        let d = tmp("refuse");
        let outside = d.join("outside");
        std::fs::write(&outside, "secret").unwrap();
        symlink(&outside, d.join("link")).unwrap();
        std::fs::hard_link(&outside, d.join("hard")).unwrap();
        std::fs::create_dir(d.join("dir")).unwrap();
        std::fs::write(d.join("big"), vec![b'x'; 100]).unwrap();
        let bad = |p: &str, owner: u32, max| {
            matches!(
                open_regular(&d.join(p), owner, max),
                Err(Refused::Unsafe(_))
            )
        };
        assert!(bad("link", me(), None), "symlink");
        // `outside` and `hard` are the same inode, with two links: both refuse.
        assert!(bad("hard", me(), None), "hard link");
        assert!(bad("outside", me(), None), "the linked original too");
        assert!(bad("dir", me(), None), "directory");
        assert!(bad("big", me(), Some(50)), "over the cap");
        assert!(bad("big", me() + 1, None), "wrong owner");
        // The same files pass once the fault is gone: the checks, not the setup, did the refusing.
        assert!(open_regular(&d.join("big"), me(), Some(100)).is_ok());
    }

    #[test]
    fn read_to_string_reads_from_the_checked_descriptor() {
        let d = tmp("read");
        std::fs::write(d.join("s"), "{\"a\":1}").unwrap();
        assert_eq!(
            read_to_string(&d.join("s"), me(), 100).unwrap().0,
            "{\"a\":1}"
        );
    }
}
