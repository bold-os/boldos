//! The checked read of a file the lifeboat wrote itself (the demotion ledger, the maintenance ledger, the kill record).

use std::path::Path;

/// The text of a file that must be the lifeboat's own, because root acts on what it says: opened with `O_NOFOLLOW` (a link
/// is refused), `fstat` on the open descriptor: a regular file with one link, owned by `euid`, no group or world write
/// bit, at most 1 MiB. `what` names the file and `then` says what is not done, both for the refusal. Ok(None): no file.
pub(crate) fn read_own(
    p: &Path,
    euid: u32,
    what: &str,
    then: &str,
) -> Result<Option<String>, String> {
    use bold_lifeboat_contract::checked::{checked_open, Refusal, Want};
    use std::io::Read;
    let want = Want {
        owner: Some(euid),
        one_link: true,
        no_other_write: true,
        max_len: None,
    };
    let f = match checked_open(p, want) {
        Ok((f, _)) => f,
        Err(Refusal::Absent) => return Ok(None),
        Err(Refusal::Link) => {
            return Err(format!(
                "{what} {} cannot be opened (errno {}): {then}",
                p.display(),
                bold_lifeboat_contract::checked::ELOOP
            ))
        }
        Err(Refusal::Open(e)) => {
            return Err(format!(
                "{what} {} cannot be opened (errno {}): {then}",
                p.display(),
                e.raw_os_error().unwrap_or(0)
            ))
        }
        Err(Refusal::Stat(_)) => {
            return Err(format!("{what} {} cannot be read: {then}", p.display()))
        }
        Err(Refusal::Check(_, m)) => {
            return Err(format!(
                concat!(
                    "{} {} is not the lifeboat's own (a regular file with one link, owner uid {}, ",
                    "no group or world write; it has owner {}, mode {:o}, {} links): {}"
                ),
                what,
                p.display(),
                euid,
                m.uid,
                m.mode,
                m.nlink,
                then
            ))
        }
    };
    let mut s = String::new();
    f.take(1 << 20)
        .read_to_string(&mut s)
        .map_err(|_| format!("{what} {} is not text: {then}", p.display()))?;
    Ok(Some(s))
}
