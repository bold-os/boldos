//! The local accounts, from `dscl`.

use crate::{ask, AccountKind};
use bold_proto::exec::Outcome;
use std::path::Path;
use std::time::Duration;

fn dscl(tool: &Path, args: &[&str]) -> Outcome {
    let all: Vec<&str> = ["."].iter().chain(args).copied().collect();
    ask(tool, &all, Duration::from_secs(30))
}

/// `<path of the records> <the key with the number>`.
fn record(kind: AccountKind) -> (&'static str, &'static str) {
    match kind {
        AccountKind::User => ("/Users", "UniqueID"),
        AccountKind::Group => ("/Groups", "PrimaryGroupID"),
    }
}

/// Every account with its number. Err: the list failed, is not whole, or is empty.
pub fn ids(tool: &Path, kind: AccountKind) -> Result<Vec<(String, u32)>, String> {
    let (path, key) = record(kind);
    Ok(parse_ids(&list(tool, path, key)?))
}

/// Every account with its lasting identity (`GeneratedUID`): a new account with an old name has another one.
pub fn guids(tool: &Path, kind: AccountKind) -> Result<Vec<(String, String)>, String> {
    Ok(parse_pairs(&list(tool, record(kind).0, "GeneratedUID")?))
}

fn list(tool: &Path, path: &str, key: &str) -> Result<String, String> {
    let o = dscl(tool, &["-list", path, key]);
    let failed = |why: String| Err(format!("dscl . -list {path} {key}{why}"));
    if !o.success() {
        return failed(format!(": {} {}", o.why(), o.stderr_tail()));
    }
    // A cut listing is a part of the directory, not all of it.
    if o.cut() {
        return failed(format!(": the answer was cut: {}", o.why()));
    }
    // A real directory always has root and wheel: an empty answer proves nothing.
    if parse_pairs(&o.stdout).is_empty() {
        return failed(" answered nothing".to_string());
    }
    Ok(o.stdout)
}

/// `name id` lines. A line whose last word is not an id that fits u32 (`nobody` is -2) is skipped.
pub fn parse_ids(text: &str) -> Vec<(String, u32)> {
    parse_pairs(text)
        .into_iter()
        .filter_map(|(n, v)| Some((n, v.parse::<u32>().ok()?)))
        .collect()
}

/// `name value` lines: the first and the last word. A line of one word (an account without the key) is skipped.
pub fn parse_pairs(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.len() < 2 {
                return None;
            }
            Some((w[0].to_string(), w[w.len() - 1].to_string()))
        })
        .collect()
}

/// Make the user `name`, or set one of its attributes. macOS lets a daemon set `UniqueID` and the home once.
pub fn set(tool: &Path, name: &str, kv: Option<(&str, &str)>) -> Result<(), String> {
    let path = format!("/Users/{name}");
    let mut args = vec!["-create", &path];
    args.extend(kv.iter().flat_map(|(k, v)| [*k, *v]));
    let o = dscl(tool, &args);
    if o.success() {
        return Ok(());
    }
    let shown = args.join(" ");
    Err(format!("dscl . {shown}: {} {}", o.why(), o.stderr_tail()))
}

/// The attributes of the user `name`. None: there is no such user.
pub fn attributes(tool: &Path, name: &str) -> Result<Option<Vec<(String, String)>>, String> {
    let path = format!("/Users/{name}");
    let o = dscl(tool, &["-read", &path]);
    if o.spawn_error.is_some() || o.timed_out || o.cut() {
        return Err(format!("dscl . -read {path}: {}", o.why()));
    }
    if o.success() {
        return Ok(Some(parse_attributes(&o.stdout)));
    }
    if o.stderr.contains("eDSRecordNotFound") || o.stderr.contains("-14136") {
        return Ok(None);
    }
    Err(format!(
        "dscl . -read {path}: {} {}",
        o.why(),
        o.stderr_tail()
    ))
}

/// What `dscl . -read` prints: `Key: value` on one line, or `Key:` and the value on the next lines, indented. A key that
/// is not one of Apple's standard ones has its type before it: `dsAttrTypeNative:IsHidden: 1`.
pub fn parse_attributes(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for l in text.lines() {
        if l.starts_with(' ') {
            if let Some(last) = out.last_mut() {
                if last.1.is_empty() {
                    last.1 = l.trim().to_string();
                }
            }
        } else if let Some((k, v)) = l
            .strip_prefix("dsAttrTypeNative:")
            .unwrap_or(l)
            .split_once(':')
        {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_list_parses_and_skips_negative_ids() {
        let l = parse_ids(
            "_boldsvc                 900\nnobody                   -2\nroot 0\nnokey\n\n",
        );
        assert_eq!(l, vec![("_boldsvc".into(), 900), ("root".into(), 0)]);
    }

    /// The real directory, read only.
    #[test]
    fn the_real_directory_has_root_and_no_made_up_user() {
        let tool = Path::new("/usr/bin/dscl");
        assert!(ids(tool, AccountKind::User)
            .unwrap()
            .contains(&("root".into(), 0)));
        assert!(ids(tool, AccountKind::Group)
            .unwrap()
            .contains(&("wheel".into(), 0)));
        assert!(guids(tool, AccountKind::User)
            .unwrap()
            .iter()
            .any(|(n, _)| n == "root"));
        let root = attributes(tool, "root").unwrap().unwrap();
        assert!(root.contains(&("UniqueID".into(), "0".into())), "{root:?}");
        assert_eq!(attributes(tool, "_bold_no_such_user"), Ok(None));
        assert!(ids(Path::new("/usr/bin/true"), AccountKind::User).is_err());
    }
}
