//! Secret text rules shared by helperd's vault and the CLI (R1.3, `docs/parts/secrets.md`): the peek rule, exact-value
//! redaction, and the patterns that find a secret the vault does not hold. Pure functions, no I/O.
//!
//! The patterns are data taken from gitleaks (`config/gitleaks.toml`, MIT licence, copyright Zachary Rice): a
//! public prefix (gitleaks' keyword), the characters that follow it and their least count. They are written as
//! prefix rules, not regular expressions, because this crate has no regex engine.

/// A value shorter than this is never redacted or masked (it would match ordinary text); `add` warns about it.
pub const MASK_MIN: usize = 8;
/// A peek shows 5 + 5 characters only when at least this many stay hidden (design 3.6).
pub const PEEK_HIDDEN_MIN: usize = 24;

/// Public prefixes a peek may show in clear: they are not secret. Longest first.
pub const PUBLIC_PREFIXES: [&str; 17] = [
    "sk-ant-admin01-",
    "sk-ant-api03-",
    "sk-svcacct-",
    "github_pat_",
    "sk-proj-",
    "sk_live_",
    "rk_live_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "AIza",
    "hf_",
    "sk-",
];

/// The peek rule (design 3.6): a known public prefix in clear, then the first 5 and the last 5 of the rest, only
/// when at least `PEEK_HIDDEN_MIN` characters stay hidden. Otherwise `None`: nothing may be shown.
pub fn peek_text(value: &str) -> Option<String> {
    let prefix = PUBLIC_PREFIXES
        .iter()
        .find(|p| value.starts_with(*p))
        .copied()
        .unwrap_or("");
    let rest = value.get(prefix.len()..)?;
    if rest.len() < 10 + PEEK_HIDDEN_MIN || !rest.is_ascii() {
        return None;
    }
    Some(format!(
        "{prefix}{}…{}",
        &rest[..5],
        &rest[rest.len() - 5..]
    ))
}

/// Replace every `(name, value)` value of `MASK_MIN` or more bytes with `[secret:<name>]`, longest first, so a
/// value that holds another is replaced whole. Returns the text and the names found.
pub fn redact_with(values: &[(String, String)], text: &str) -> (String, Vec<String>) {
    let mut by_len: Vec<&(String, String)> =
        values.iter().filter(|(_, v)| v.len() >= MASK_MIN).collect();
    by_len.sort_by_key(|r| std::cmp::Reverse(r.1.len()));
    let mut out = text.to_string();
    let mut hits = Vec::new();
    for (name, v) in by_len {
        if out.contains(v.as_str()) {
            out = out.replace(v.as_str(), &format!("[secret:{name}]"));
            if !hits.contains(name) {
                hits.push(name.clone());
            }
        }
    }
    (out, hits)
}

/// `secret.redact` answers at most this many calls per minute, over all secrets. It is a guess oracle (a hit shows
/// that a text held a value), but the PostToolUse hook sends it every tool result, so its budget is larger than
/// that of `secret.check`.
pub const REDACTS_PER_MIN: usize = 300;

/// The least estimated strength (bits) that `secret.add` and `secret.rotate` take without `weak`. At this floor a
/// guess search through `secret.redact` (300 calls a minute) cannot finish: 2^80 guesses.
pub const STRONG_BITS: f64 = 80.0;

/// An estimate of a value's strength in bits, high rather than low: the length after a known public prefix (it is
/// not secret) times log2 of the character pool. The pool is the sum of the classes the value uses (lower 26,
/// upper 26, digits 10, other printable 33), and at most the square of the distinct characters, so a run or a
/// short repeated pattern (`aaaa…`, `abab…`) counts as little. It does not know words: `password1password1` is
/// scored like random text of that mix. Only a generated key is really strong.
pub fn strength_bits(value: &str) -> f64 {
    let prefix = PUBLIC_PREFIXES
        .iter()
        .find(|p| value.starts_with(*p))
        .map_or(0, |p| p.len());
    let rest = value.get(prefix..).unwrap_or(value);
    let mut pool = 0u32;
    let classes: [fn(&char) -> bool; 3] = [
        char::is_ascii_lowercase,
        char::is_ascii_uppercase,
        char::is_ascii_digit,
    ];
    for (has, size) in classes.iter().zip([26u32, 26, 10]) {
        if rest.chars().any(|c| has(&c)) {
            pool += size;
        }
    }
    if rest.chars().any(|c| !c.is_ascii_alphanumeric()) {
        pool += 33;
    }
    let mut seen: Vec<char> = rest.chars().collect();
    seen.sort_unstable();
    seen.dedup();
    let distinct = u32::try_from(seen.len()).unwrap_or(u32::MAX);
    let pool = pool.min(distinct.saturating_mul(distinct));
    if pool < 2 {
        return 0.0;
    }
    rest.chars().count() as f64 * f64::from(pool).log2()
}

/// Is the value at or above `STRONG_BITS`?
pub fn is_strong(value: &str) -> bool {
    strength_bits(value) >= STRONG_BITS
}

/// Which characters may follow a rule's prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tail {
    /// `A-Z a-z 0-9`.
    Alnum,
    /// `A-Z a-z 0-9 _ -`.
    Word,
    /// `A-Z 0-9`.
    Upper,
}

impl Tail {
    fn ok(self, c: u8) -> bool {
        match self {
            Tail::Alnum => c.is_ascii_alphanumeric(),
            Tail::Word => c.is_ascii_alphanumeric() || c == b'_' || c == b'-',
            Tail::Upper => c.is_ascii_uppercase() || c.is_ascii_digit(),
        }
    }
}

/// One pattern: an id, the public prefix, the tail's characters and its least length.
#[derive(Clone, Copy, Debug)]
pub struct Rule {
    pub id: &'static str,
    pub prefix: &'static str,
    pub tail: Tail,
    pub min: usize,
}

const fn rule(id: &'static str, prefix: &'static str, tail: Tail, min: usize) -> Rule {
    Rule {
        id,
        prefix,
        tail,
        min,
    }
}

/// The patterns, longest prefix first where two share a start. From gitleaks' rules of the same ids.
pub const RULES: [Rule; 19] = [
    // BoldOS's own: a delegate's token (`docs/parts/helperd.md`, "Delegates"), `bdt_` and 64 hex digits.
    rule("boldos-delegate-token", "bdt_", Tail::Alnum, 64),
    rule("claude-login-token", "sk-ant-oat", Tail::Word, 40),
    rule("anthropic-admin-key", "sk-ant-admin01-", Tail::Word, 80),
    rule("anthropic-api-key", "sk-ant-api03-", Tail::Word, 80),
    rule("openai-svcacct-key", "sk-svcacct-", Tail::Word, 40),
    rule("openai-project-key", "sk-proj-", Tail::Word, 40),
    rule("openai-api-key", "sk-", Tail::Alnum, 40),
    rule("github-fine-grained-pat", "github_pat_", Tail::Word, 70),
    rule("github-pat", "ghp_", Tail::Alnum, 36),
    rule("github-oauth", "gho_", Tail::Alnum, 36),
    rule("github-app-token", "ghs_", Tail::Alnum, 36),
    rule("github-user-token", "ghu_", Tail::Alnum, 36),
    rule("gitlab-pat", "glpat-", Tail::Word, 20),
    rule("slack-bot-token", "xoxb-", Tail::Word, 20),
    rule("slack-user-token", "xoxp-", Tail::Word, 20),
    rule("stripe-live-key", "sk_live_", Tail::Alnum, 24),
    rule("stripe-restricted-key", "rk_live_", Tail::Alnum, 24),
    rule("google-api-key", "AIza", Tail::Word, 35),
    rule("huggingface-token", "hf_", Tail::Alnum, 34),
];

/// One secret-looking token in a text: its byte range and the rule that found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub rule: &'static str,
    pub start: usize,
    pub end: usize,
}

/// Every token in `text` that a rule finds. A token starts where the byte before it is not a letter or digit.
pub fn find(text: &str) -> Vec<Hit> {
    let b = text.as_bytes();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let at_start = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let found = at_start
            .then(|| {
                RULES.iter().find_map(|r| {
                    let rest = b.get(i..)?;
                    if !rest.starts_with(r.prefix.as_bytes()) {
                        return None;
                    }
                    let tail = rest[r.prefix.len()..]
                        .iter()
                        .take_while(|c| r.tail.ok(**c))
                        .count();
                    (tail >= r.min).then(|| Hit {
                        rule: r.id,
                        start: i,
                        end: i + r.prefix.len() + tail,
                    })
                })
            })
            .flatten();
        match found {
            Some(h) => {
                i = h.end;
                hits.push(h);
            }
            None => i += 1,
        }
    }
    hits
}

/// `text` with each pattern hit replaced by `[secret:unknown-<rule>]`.
pub fn redact_patterns(text: &str) -> (String, Vec<&'static str>) {
    let hits = find(text);
    if hits.is_empty() {
        return (text.to_string(), Vec::new());
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut rules = Vec::new();
    for h in &hits {
        out.push_str(&text[last..h.start]);
        out.push_str(&format!("[secret:unknown-{}]", h.rule));
        last = h.end;
        if !rules.contains(&h.rule) {
            rules.push(h.rule);
        }
    }
    out.push_str(&text[last..]);
    (out, rules)
}

/// One assignment that looks like a secret ([`assignment`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub name: String,
    /// The value's byte range in the line, without its quotes.
    pub start: usize,
    pub end: usize,
    /// The bytes of the range are the value itself: a shell changes nothing in them and nothing follows them on the
    /// line. Only then may a reference take their place.
    pub whole: bool,
}

/// A shell or `.env` assignment whose name says it holds a secret (`*KEY*`, `*TOKEN*`, `*SECRET*`, `*PASSWORD*`)
/// and whose value looks like one: 16 or more characters with a letter and a digit, not a `$` expansion and not
/// a `bold://` reference. A quoted value ends at its closing quote, a plain one at the first white space.
pub fn assignment(line: &str) -> Option<Assignment> {
    let t = line.trim_start();
    let lead = line.len() - t.len();
    let t2 = t.strip_prefix("export ").map_or(t, str::trim_start);
    let lead = lead + (t.len() - t2.len());
    let eq = t2.find('=')?;
    let name = &t2[..eq];
    if name.is_empty()
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        return None;
    }
    let upper = name.to_ascii_uppercase();
    if !["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD"]
        .iter()
        .any(|w| upper.contains(w))
    {
        return None;
    }
    let after = &t2[eq + 1..];
    let quote = after.chars().next().filter(|c| *c == '"' || *c == '\'');
    let body = quote.map_or(after, |q| &after[q.len_utf8()..]);
    let (value, rest) = match quote {
        Some(q) => body.split_once(q).unwrap_or((body, "no closing quote")),
        None => body.split_at(body.find(char::is_whitespace).unwrap_or(body.len())),
    };
    // What a shell reads as more than the character itself.
    let active = match quote {
        Some('\'') => "",
        Some(_) => "\\$`",
        None => "\\$`\"';&|<>()*?[]{}~",
    };
    let start = lead + eq + 1 + quote.map_or(0, char::len_utf8);
    let looks = value.len() >= 16
        && value.bytes().any(|c| c.is_ascii_alphabetic())
        && value.bytes().any(|c| c.is_ascii_digit())
        && !value.starts_with('$')
        && !value.starts_with("bold://");
    looks.then(|| Assignment {
        name: name.to_string(),
        start,
        end: start + value.len(),
        whole: rest.trim().is_empty() && !value.contains(|c| active.contains(c)),
    })
}

/// The reference form of a vault secret in an environment or `.env` file: `bold://<name>`.
pub const REF_PREFIX: &str = "bold://";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_find_known_tokens_and_skip_look_alikes() {
        let gh = format!("ghp_{}", "a1".repeat(18));
        let ant = format!("sk-ant-api03-{}AA", "x".repeat(90));
        let text = format!("token {gh} and key={ant} end");
        let found: Vec<&str> = find(&text).iter().map(|h| h.rule).collect();
        assert_eq!(found, ["github-pat", "anthropic-api-key"]);
        let (red, _) = redact_patterns(&text);
        assert_eq!(
            red,
            "token [secret:unknown-github-pat] and key=[secret:unknown-anthropic-api-key] end"
        );
        // Look-alikes: too short, inside a word, a reference.
        for no in [
            "ghp_short",
            "xghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "sk-ant-api03-x",
        ] {
            assert!(find(no).is_empty(), "{no}");
        }
    }

    #[test]
    fn each_known_prefix_has_a_pattern() {
        for p in PUBLIC_PREFIXES {
            let r = RULES.iter().find(|r| r.prefix.starts_with(p));
            let r = r.unwrap_or_else(|| panic!("{p} has no pattern"));
            let token = format!("{}{}", r.prefix, "A1".repeat(r.min));
            let (red, hits) = redact_patterns(&format!("key {token} end"));
            assert_eq!(red, format!("key [secret:unknown-{}] end", hits[0]));
        }
    }

    #[test]
    fn assignments_name_their_secret() {
        let of = |line: &str| {
            let a = assignment(line).unwrap();
            (a.name, line[a.start..a.end].to_string(), a.whole)
        };
        let is = |name: &str, value: &str, whole| (name.to_string(), value.to_string(), whole);
        assert_eq!(
            of("export OPENAI_API_KEY=\"sk-abc123def456ghi789\""),
            is("OPENAI_API_KEY", "sk-abc123def456ghi789", true)
        );
        // The value is all of it, and `whole` is false when a reference in its place would lose or change a part.
        for (line, value, whole) in [
            (
                "DB_PASSWORD=\"Abcdefgh12345678#x y'z\"",
                "Abcdefgh12345678#x y'z",
                true,
            ),
            (
                "DB_PASSWORD=Abcdefgh12345678#xyz",
                "Abcdefgh12345678#xyz",
                true,
            ),
            (
                "DB_PASSWORD='Abcdefgh12345678$x'",
                "Abcdefgh12345678$x",
                true,
            ),
            (
                "DB_PASSWORD=\"Abcdefgh12345678$x\"",
                "Abcdefgh12345678$x",
                false,
            ),
            (
                "DB_PASSWORD=\"Abcdefgh12345678\\\"xyz\"",
                "Abcdefgh12345678\\",
                false,
            ),
            (
                "DB_PASSWORD='Abcdefgh12345678'xyz",
                "Abcdefgh12345678",
                false,
            ),
            (
                "DB_PASSWORD=Abcdefgh12345678'x y'",
                "Abcdefgh12345678'x",
                false,
            ),
            ("DB_PASSWORD=\"Abcdefgh12345678", "Abcdefgh12345678", false),
            (
                "DB_PASSWORD=Abcdefgh12345678 npm test",
                "Abcdefgh12345678",
                false,
            ),
        ] {
            assert_eq!(of(line), is("DB_PASSWORD", value, whole), "{line}");
        }
        assert!(assignment("GITHUB_TOKEN=bold://github").is_none());
        assert!(assignment("API_KEY=$OTHER_VARIABLE_1234").is_none());
        assert!(assignment("PATH=/usr/bin:/bin:abc123456789").is_none());
        assert!(assignment("MY_KEY=short1").is_none());
    }
}
