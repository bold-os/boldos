//! The word rules: what may be an id, a name, a version, a digest or a path inside a tree. A leaf: every module that
//! checks one of these calls it here.

/// The longest plugin id.
pub const PLUGIN_ID_MAX: usize = 40;
/// The longest vault secret name.
pub const VAULT_NAME_MAX: usize = 40;

/// The supervisor's id rule, the one definition (helper-core `registry::valid_id` and the supervisor's
/// `verdict::valid_id` call it): 1 to 64 bytes of `a-z`, `0-9`, `.`, `-`, a letter first. An app id must pass it
/// too, because it names rows and files.
pub fn id_ok(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}

/// A plugin id: 1 to 40 bytes of `a-z`, `0-9` and `-`, a letter first, no `-` at the end. It is also a valid app
/// id ([`id_ok`]), so the secrets subject `app:<id>` names a plugin.
pub fn plugin_id_ok(id: &str) -> bool {
    let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
    (1..=PLUGIN_ID_MAX).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id.bytes().all(ok)
        && !id.ends_with('-')
        && id_ok(id)
}

/// An Ollama model name: `name[:tag]`, lowercase `a-z0-9._-` with one optional `:`, at most 96 bytes. No
/// `/` (no namespace, no path), no `..`, no leading `.` or `-`.
pub fn model_ok(m: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with(['.', '-'])
            && !p.contains("..")
            && p.bytes().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            })
    };
    let mut it = m.splitn(2, ':');
    let name = it.next().unwrap_or("");
    m.len() <= 96 && part(name) && it.next().is_none_or(part)
}

/// A relative path with plain components only: no leading `/`, no `.` or `..`, no empty segment.
pub fn rel_ok(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && p.split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// A component or package app version: one path-safe word of at most 64 bytes.
pub fn version_ok(t: &str) -> bool {
    let bytes = t.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0] != b'.'
        && bytes
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// An Apple Team ID: 10 of `A-Z` and `0-9`.
pub fn team_ok(t: &str) -> bool {
    t.len() == 10
        && t.bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// A character that must not reach a terminal from untrusted text: a control character other than tab (C0, DEL,
/// and the C1 set, where U+009B is a one-character CSI), or a bidi control that reorders what is shown.
pub fn unsafe_for_a_terminal(c: char) -> bool {
    (c.is_control() && c != '\t')
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// 64 lowercase hex digits.
pub fn sha256_ok(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// A plugin release version, one word: 1 to 96 bytes of `a-z`, `0-9`, `.`, `_`, `-`, a letter or a digit first (`0.3.1`).
pub fn plugin_version_ok(v: &str) -> bool {
    let first = v.bytes().next();
    (1..=96).contains(&v.len())
        && first.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && v.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

/// A source: `github:<owner>/<repo>` (lowercase; the owner 1 to 39 bytes of `a-z0-9-`, the repo 1 to 100 bytes of
/// `a-z0-9._-`, never `.` first) or `local:<plugin id>` (a directory the owner linked). It is a key in the trusted
/// list, never opened as a path or fetched as a URL by helperd.
pub fn plugin_source_ok(s: &str) -> bool {
    if let Some(id) = s.strip_prefix("local:") {
        return plugin_id_ok(id);
    }
    let Some((owner, repo)) = s.strip_prefix("github:").and_then(|r| r.split_once('/')) else {
        return false;
    };
    let owner_ok = (1..=39).contains(&owner.len())
        && owner
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !owner.starts_with('-')
        && !owner.ends_with('-');
    let repo_ok = (1..=100).contains(&repo.len())
        && repo
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
        && !repo.starts_with('.');
    owner_ok && repo_ok
}

/// The vault's own name grammar: 1 to 40 of `a-z`, `0-9`, `-`, not `-` first.
pub fn vault_name_ok(t: &str) -> bool {
    (1..=VAULT_NAME_MAX).contains(&t.len())
        && !t.starts_with('-')
        && t.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_id_a_source_and_a_digest() {
        assert!(plugin_id_ok("kopia-watch") && plugin_id_ok("a") && plugin_id_ok(&"a".repeat(40)));
        for bad in ["", "-a", "a-", "9a", "a_b", "A", "a.b", &"a".repeat(41)] {
            assert!(!plugin_id_ok(bad), "{bad:?}");
        }
        for good in [
            "github:someone/bold-kopia",
            "github:a/b.c_d-e",
            "local:kopia-watch",
        ] {
            assert!(plugin_source_ok(good), "{good}");
        }
        for bad in [
            "github:someone",
            "github:/x",
            "github:a/b/c",
            "github:a/.git",
            "github:a/..",
            "github:Some/x",
            "github:-a/x",
            "https://github.com/a/b",
            "local:../x",
            "local:A",
            "gitlab:a/b",
            "",
        ] {
            assert!(!plugin_source_ok(bad), "{bad}");
        }
        assert!(sha256_ok(&"a1".repeat(32)) && !sha256_ok(&"A1".repeat(32)));
        assert!(!sha256_ok("abc"));
    }
}
