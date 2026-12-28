//! The update feed (`docs/history/architecture-v0.1.md` section 5, `docs/contract.md` "Update"): pure parts only. A feed is
//! a public, token-free JSON file (a GitHub Releases asset is a valid feed):
//!
//! ```json
//! {"format":"boldos.feed/1","channel":"stable","generated_at":1797000000,"expires_at":1799592000,
//!  "releases":[{"version":"0.2.0","url":"https://.../BoldOS-0.2.0.pkg","sha256":"<64 hex>","size":2300000}]}
//! ```
//!
//! The feed is signed (since 2026-12-17, `docs/parts/update.md` "The feed is signed"): `<feed_url>.sig` is a detached
//! `codesign` signature by the publisher's Developer ID Application certificate. helperd checks it with
//! `codesign --verify --detached` against `requirement(<pinned Team ID>)` before this parser reads the bytes. The signed
//! times (`generated_at`, `expires_at`, unix seconds) are in the JSON, so the signature covers them; `check_times`
//! holds the freeze and rollback rules. The pkg is still checked on its own: nothing the feed names is trusted until
//! the downloaded bytes match its `sha256` and `size`, `pkgutil --check-signature` names the pinned Team ID, and the
//! version inside the pkg is the feed's and above the installed one. A release's `notes` are signed text, but they are
//! still cleaned here before anything shows them (`plain_notes`).

use bold_proto::ident::{sha256_ok, unsafe_for_a_terminal};
use bold_proto::json::{self, Value};
use bold_proto::rec::Rec;
use bold_proto::schema::{COMPONENT_FEED, COMPONENT_FEED_RELEASE, FEED, FEED_RELEASE};
use std::cmp::Ordering;
use std::iter::Peekable;
use std::str::Chars;

pub use bold_proto::schema::{FEED_CHANNELS as CHANNELS, FEED_FORMAT as FORMAT};
/// The largest pkg a feed may name. Our pkg is about 3 MB; this leaves room and caps a hostile feed.
pub const MAX_PKG: u64 = 512 * 1024 * 1024;
/// The largest feed document helperd reads.
pub const MAX_FEED: usize = 1024 * 1024;
/// The feed's signature is at the feed's URL with this added.
pub const SIG_SUFFIX: &str = ".sig";
/// The largest signature file helperd reads. A Developer ID signature with its chain and timestamp is about 9 KB.
pub const MAX_SIG: u64 = 64 * 1024;
/// The notes of a release that are kept; the release tool refuses more (`scripts/release/notes.mts`). A helperd from
/// before the notes were kept (0.1.95, 0.4.0) takes any string up to `MAX_FEED`.
const MAX_NOTES: usize = 16 * 1024;
/// The longest a signed feed may be valid. A freeze lasts at most this long.
pub const MAX_LIFETIME_S: i64 = 90 * 86_400;
/// How far in the future `generated_at` may be: the signer's clock and this Mac's clock may differ a little.
pub const CLOCK_SKEW_S: i64 = 86_400;

/// The code requirement a feed signature must meet: an Apple-issued Developer ID Application certificate (the
/// Developer ID intermediate, 1.2.840.113635.100.6.2.6, and the Developer ID Application leaf, 1.2.840.113635.100.6.1.13,
/// as in Apple's own designated requirement for Developer ID code) whose subject OU is the pinned Team ID.
/// `team` comes from `anchor/team_id` (`switch::team_pin`, the same pin the pkg check uses): 10 upper-case letters or
/// digits, so it needs no escaping inside the quotes. helperd passes this as one argv entry with a leading `=` (no shell).
pub fn requirement(team: &str) -> String {
    format!(
        "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
         and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
         and certificate leaf[subject.OU] = \"{team}\""
    )
}

/// The signed times of a feed, in unix seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    pub generated_at: i64,
    pub expires_at: i64,
}

/// Why a feed was refused. `check` is the update status reason (`blocked(<check>)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub check: &'static str,
    pub why: String,
}

fn refuse(check: &'static str, why: String) -> Result<(), Refusal> {
    Err(Refusal { check, why })
}

/// The freeze and rollback rules on a signed feed's times. `now` is this Mac's clock; `last` is the `generated_at` of
/// the last feed accepted. `feed_time`: a lifetime that is not 1 s to 90 days, or a feed generated more than a day
/// ahead of the clock. `feed_expired`: `expires_at` has passed. `feed_rollback`: older than the last feed accepted
/// (the same feed again passes).
pub fn check_times(t: Times, now: i64, last: Option<i64>) -> Result<(), Refusal> {
    if t.expires_at <= t.generated_at || t.expires_at - t.generated_at > MAX_LIFETIME_S {
        return refuse(
            "feed_time",
            format!(
                "the feed is valid from {} to {}: it must expire after it is generated and within {} days",
                t.generated_at,
                t.expires_at,
                MAX_LIFETIME_S / 86_400
            ),
        );
    }
    if t.generated_at > now + CLOCK_SKEW_S {
        return refuse(
            "feed_time",
            format!(
                "the feed was generated at {}, more than a day after this Mac's clock ({now}): check the clock",
                t.generated_at
            ),
        );
    }
    if now >= t.expires_at {
        return refuse(
            "feed_expired",
            format!(
                "the feed expired at {} (now {now}): the publisher has not signed a fresh feed",
                t.expires_at
            ),
        );
    }
    if let Some(l) = last.filter(|l| t.generated_at < *l) {
        return refuse(
            "feed_rollback",
            format!(
                "the feed was generated at {}, before the last feed this Mac accepted ({l})",
                t.generated_at
            ),
        );
    }
    Ok(())
}

/// `MAJOR.MINOR.PATCH`, digits only. It is also a path segment (`releases/<version>`), so nothing else is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub fn parse(t: &str) -> Option<Version> {
        let mut it = t.split('.');
        let mut part = || -> Option<u32> {
            let p = it.next()?;
            let ok = !p.is_empty() && p.len() <= 9 && p.bytes().all(|c| c.is_ascii_digit());
            // No leading zero: "01" and "1" would be two names for one version.
            (ok && (p == "0" || !p.starts_with('0'))).then(|| p.parse().ok())?
        };
        let v = Version(part()?, part()?, part()?);
        it.next().is_none().then_some(v)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    /// What the release changes, as plain text, when the feed says.
    pub notes: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feed {
    pub channel: String,
    pub times: Times,
    pub releases: Vec<Release>,
}

fn url_ok(u: &str) -> bool {
    u.starts_with("https://")
        && u.len() > "https://".len()
        && u.len() <= 2048
        && u.bytes().all(|c| c.is_ascii_graphic())
}

/// Is the package at `url` for this kind of Mac, by its name? A release for Intel Macs is `BoldOS-<v>-intel.pkg`
/// (docs/parts/intel.md). An Apple silicon Mac refuses an Intel package, and an Intel
/// Mac takes nothing else. preinstall refuses the wrong one too: this check comes before the download.
/// No package fits another system: a system gets its own feed and its own ending before it gets an update.
fn fits(url: &str, os: &str, arch: &str) -> bool {
    os == "macos" && url.ends_with("-intel.pkg") == (arch == "x86_64")
}

fn keys_ok(v: &Value, rec: &Rec, what: &str) -> Result<(), String> {
    v.as_obj()
        .ok_or_else(|| format!("{what} is not an object"))?;
    match rec.unknown_keys(v).next() {
        Some(k) => Err(format!("{what}: unknown key '{k}'")),
        None => Ok(()),
    }
}

/// Drop the rest of the escape sequence that `ESC kind` began (ECMA-48): `[` a control sequence, `]` `P` `X` `^` `_`
/// a string up to its end, else intermediates and one final byte. A line break ends each of them, so a sequence that
/// was cut short takes no later line with it.
fn drop_sequence(kind: char, rest: &mut Peekable<Chars<'_>>) {
    match kind {
        '[' => {
            while rest.next_if(|c| (' '..='?').contains(c)).is_some() {}
            rest.next_if(|c| ('@'..='~').contains(c));
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            while let Some(c) = rest.next_if(|c| *c != '\n') {
                match c {
                    '\u{7}' | '\u{9c}' => break,
                    '\u{1b}' => {
                        rest.next_if_eq(&'\\');
                        break;
                    }
                    _ => {}
                }
            }
        }
        ' '..='/' => {
            while rest.next_if(|c| (' '..='/').contains(c)).is_some() {}
            rest.next_if(|c| ('0'..='~').contains(c));
        }
        _ => {}
    }
}

/// Release notes as plain text. A terminal obeys an escape sequence in them, so each sequence goes as a whole (no
/// `[31m` is left behind), and so does every other character that drives a terminal, but the line break. A tab becomes
/// a space. Past `MAX_NOTES` the rest is cut. None: nothing is left.
fn plain_notes(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        match c {
            '\u{1b}' => {
                if let Some(kind) = rest.next_if(|c| (' '..='~').contains(c)) {
                    drop_sequence(kind, &mut rest);
                }
            }
            // The one-character forms of `ESC [` and of the strings.
            '\u{9b}' => drop_sequence('[', &mut rest),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => drop_sequence(']', &mut rest),
            '\n' => out.push('\n'),
            '\t' => out.push(' '),
            c if unsafe_for_a_terminal(c) => {}
            c => out.push(c),
        }
    }
    if out.len() > MAX_NOTES {
        out.truncate(out.floor_char_boundary(MAX_NOTES));
        out.push_str("\n(the rest of the notes is cut)");
    }
    let out = out.trim();
    (!out.is_empty()).then(|| out.to_string())
}

/// The fields that a BoldOS release and a component release share: sha256, size, and the two optional texts.
fn blob_fields(v: &Value, what: &str) -> Result<(String, u64), String> {
    let sha256 = v.str_of("sha256").filter(|h| sha256_ok(h));
    let sha256 = sha256.ok_or_else(|| format!("{what}: sha256 must be 64 lowercase hex digits"))?;
    let size = v
        .get("size")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0 && (*n as u64) <= MAX_PKG)
        .ok_or_else(|| format!("{what}: size must be 1 to {MAX_PKG} bytes"))?;
    for k in ["published", "notes"] {
        if v.get(k).is_some_and(|x| x.as_str().is_none()) {
            return Err(format!("{what}: {k} must be a string"));
        }
    }
    Ok((sha256, size as u64))
}

fn times(v: &Value, what: &str) -> Result<Times, String> {
    let secs = |k: &str| {
        v.get(k)
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{what} has no {k} (unix seconds)"))
    };
    Ok(Times {
        generated_at: secs("generated_at")?,
        expires_at: secs("expires_at")?,
    })
}

fn release(v: &Value, i: usize) -> Result<Release, String> {
    let what = format!("releases[{i}]");
    keys_ok(v, &FEED_RELEASE, &what)?;
    let version = v
        .str_of("version")
        .as_deref()
        .and_then(Version::parse)
        .ok_or_else(|| format!("{what}: version is not MAJOR.MINOR.PATCH"))?;
    let url = v.str_of("url").filter(|u| url_ok(u));
    let url = url.ok_or_else(|| format!("{what}: url must be one https:// URL"))?;
    if !fits(&url, std::env::consts::OS, std::env::consts::ARCH) {
        return Err(format!(
            "{what}: the package is for another kind of machine (Intel or Apple silicon Mac)"
        ));
    }
    let (sha256, size) = blob_fields(v, &what)?;
    Ok(Release {
        version,
        url,
        sha256,
        size,
        notes: v.str_of("notes").and_then(|t| plain_notes(&t)),
    })
}

/// Parse and check a feed strictly: unknown keys, a bad version, a non-https URL or a bad hash refuse it whole.
pub fn parse(text: &str) -> Result<Feed, String> {
    if text.len() > MAX_FEED {
        return Err(format!("the feed is larger than {MAX_FEED} bytes"));
    }
    let v = json::parse(text).map_err(|e| format!("the feed is not JSON: {e}"))?;
    keys_ok(&v, &FEED, "the feed")?;
    if v.str_of("format").as_deref() != Some(FORMAT) {
        return Err(format!("the feed format is not {FORMAT}"));
    }
    let channel = v
        .str_of("channel")
        .filter(|c| CHANNELS.contains(&c.as_str()))
        .ok_or("the feed channel must be stable or beta")?;
    let times = times(&v, "the feed")?;
    let list = v
        .field("releases")
        .and_then(Value::as_arr)
        .ok_or("the feed has no releases list")?;
    let releases = list
        .iter()
        .enumerate()
        .map(|(i, r)| release(r, i))
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen: Vec<Version> = releases.iter().map(|r| r.version).collect();
    seen.sort();
    if seen.windows(2).any(|w| w[0] == w[1]) {
        return Err("the feed lists one version twice".to_string());
    }
    Ok(Feed {
        channel,
        times,
        releases,
    })
}

/// What the feed offers this box: the highest version above `installed` that is not marked bad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    /// Nothing above the installed version.
    None,
    /// The release to take. `newer_bad` is the highest bad version above it, if any (shown, never taken).
    Take {
        release: Release,
        newer_bad: Option<Version>,
    },
    /// Every version above the installed one is marked bad; the highest of them.
    OnlyBad(Version),
}

pub fn offer(feed: &Feed, installed: Version, bad: &[Version]) -> Offer {
    let mut above: Vec<&Release> = feed
        .releases
        .iter()
        .filter(|r| r.version > installed)
        .collect();
    above.sort_by_key(|r| std::cmp::Reverse(r.version));
    let Some(top) = above.first() else {
        return Offer::None;
    };
    match above.iter().find(|r| !bad.contains(&r.version)) {
        Some(good) => Offer::Take {
            release: (*good).clone(),
            newer_bad: above
                .iter()
                .map(|r| r.version)
                .filter(|v| *v > good.version)
                .max(),
        },
        None => Offer::OnlyBad(top.version),
    }
}

/// Compare two version texts; an unparsable one sorts first.
pub fn cmp_text(a: &str, b: &str) -> Ordering {
    Version::parse(a).cmp(&Version::parse(b))
}

/// The bad list file (`anchor/bad-versions`): one version per line. Unparsable lines are skipped.
pub fn parse_bad(text: &str) -> Vec<Version> {
    text.lines()
        .filter_map(|l| Version::parse(l.trim()))
        .collect()
}

// ── a component's channel feed ─────────────────────────────────────────────────────────────────────

pub use bold_proto::catalog::Order;
pub use bold_proto::schema::{
    COMPONENT_FEED_FORMAT, COMPONENT_FEED_MAX_TOKENS as MAX_TOKENS,
    COMPONENT_FEED_MAX_WITHDRAWN as MAX_WITHDRAWN,
};

/// One release a component feed offers. `version` is the text as signed (also the component dir name); `order` is
/// its orderable form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentRelease {
    pub version: String,
    pub order: Order,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    /// The oldest BoldOS that runs this release (`min_boldos`), when the feed names one. At or below the running
    /// BoldOS: this list. Above it: `ComponentFeed::later`.
    pub min_boldos: Option<Version>,
}

/// A release that needs a newer BoldOS than the one that read the feed (`min_boldos` above it). Only its version
/// and `min_boldos` are read: it is never fetched, so its other keys are not checked, and a key this BoldOS does not
/// know refuses nothing (a vendor that adds one sets `min_boldos` to the release that reads it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaterRelease {
    pub version: String,
    pub order: Order,
    pub min_boldos: Version,
}

/// A component feed (`docs/schemas/component-feed.json`), read only after its signature checks with
/// `requirement(<the component's team_id>)`, the same check as the BoldOS feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentFeed {
    pub component: String,
    /// The vendor's id of the one box this feed is for (`[a-z0-9-]{1,64}`).
    pub box_id: String,
    /// The SHA-256 (lowercase hex) of each live token of that box: 1 to `MAX_TOKENS`.
    pub token_sha256: Vec<String>,
    pub times: Times,
    pub releases: Vec<ComponentRelease>,
    /// The releases that need a newer BoldOS (`LaterRelease`).
    pub later: Vec<LaterRelease>,
    pub withdrawn: Vec<Order>,
}

/// A component version: orderable (`Order`) and a plain path segment (it names the component dir).
fn component_version(t: &str) -> Option<Order> {
    (t.len() <= 64).then(|| Order::parse(t)).flatten()
}

/// One release as the feed lists it: one this BoldOS may run, or one that needs a newer BoldOS.
enum Listed {
    Now(ComponentRelease),
    Later(LaterRelease),
}

/// Read `releases[i]`. Its `version` and `min_boldos` first: a `min_boldos` above `running` (or any `min_boldos` when
/// the running version is not known) makes it a `Later` release, and nothing else of it is read. Otherwise every key
/// is checked strictly.
fn component_release(
    v: &Value,
    i: usize,
    auth: bool,
    running: Option<Version>,
) -> Result<Listed, String> {
    let what = format!("releases[{i}]");
    if v.as_obj().is_none() {
        return Err(format!("{what} is not an object"));
    }
    let version = v.str_of("version").unwrap_or_default();
    let order = component_version(&version).ok_or_else(|| {
        format!("{what}: version is not orderable (digit groups split by . or -)")
    })?;
    let min_boldos = match v.get("min_boldos") {
        None => None,
        Some(m) => Some(m.as_str().and_then(Version::parse).ok_or_else(|| {
            format!("{what}: min_boldos must be a BoldOS version (MAJOR.MINOR.PATCH)")
        })?),
    };
    if let Some(m) = min_boldos.filter(|m| running.is_none_or(|r| *m > r)) {
        return Ok(Listed::Later(LaterRelease {
            version,
            order,
            min_boldos: m,
        }));
    }
    keys_ok(v, &COMPONENT_FEED_RELEASE, &what)?;
    let (sha256, size) = blob_fields(v, &what)?;
    let url = v.str_of("url").unwrap_or_default();
    let url_good = if auth {
        url == format!("{}{sha256}", bold_proto::catalog::AUTH_PATH)
    } else {
        url_ok(&url)
    };
    if !url_good {
        return Err(if auth {
            format!("{what}: url must be exactly /v1/blob/<its sha256>")
        } else {
            format!("{what}: url must be one https:// URL")
        });
    }
    Ok(Listed::Now(ComponentRelease {
        version,
        order,
        url,
        sha256,
        size,
        min_boldos,
    }))
}

/// Parse and check a component feed strictly, as `parse` does the BoldOS feed: an unknown key, another component's
/// name, a version that is not orderable, a url that is not `/v1/blob/<sha256>` (with `auth`), a size out of range or a
/// version listed twice refuses it whole. `name` is the catalogue component; `auth` is whether its pin has `auth`;
/// `running` is the BoldOS that reads it (a release whose `min_boldos` is above it goes to `later`, see
/// `component_release`).
pub fn parse_component(
    text: &str,
    name: &str,
    auth: bool,
    running: Option<Version>,
) -> Result<ComponentFeed, String> {
    if text.len() > MAX_FEED {
        return Err(format!(
            "the component feed is larger than {MAX_FEED} bytes"
        ));
    }
    let v = json::parse(text).map_err(|e| format!("the component feed is not JSON: {e}"))?;
    keys_ok(&v, &COMPONENT_FEED, "the component feed")?;
    if v.str_of("format").as_deref() != Some(COMPONENT_FEED_FORMAT) {
        return Err(format!(
            "the component feed format is not {COMPONENT_FEED_FORMAT}"
        ));
    }
    let component = v.str_of("component").unwrap_or_default();
    if component != name {
        return Err(format!(
            "the component feed is for '{component}', not '{name}'"
        ));
    }
    // The box binding is read as it stands and judged by `component_box_ok` (refusal `feed_box`, not `feed_invalid`):
    // a missing or bad `box` or `token_sha256` becomes an empty value here, which that check refuses.
    let box_id = v.str_of("box").unwrap_or_default();
    let token_sha256 = match v.get("token_sha256") {
        Some(Value::Arr(a)) => a
            .iter()
            .map(|x| x.as_str().unwrap_or_default().to_string())
            .collect(),
        _ => Vec::new(),
    };
    let times = times(&v, "the component feed")?;
    let list = v
        .field("releases")
        .and_then(Value::as_arr)
        .ok_or("the component feed has no releases list")?;
    let (mut releases, mut later) = (Vec::new(), Vec::new());
    for (i, r) in list.iter().enumerate() {
        match component_release(r, i, auth, running)? {
            Listed::Now(r) => releases.push(r),
            Listed::Later(r) => later.push(r),
        }
    }
    let mut seen: Vec<&Order> = releases
        .iter()
        .map(|r| &r.order)
        .chain(later.iter().map(|r| &r.order))
        .collect();
    seen.sort();
    if seen.windows(2).any(|w| w[0] == w[1]) {
        return Err("the component feed lists one version twice".to_string());
    }
    let withdrawn = match v.get("withdrawn") {
        None => Vec::new(),
        Some(Value::Arr(a)) if a.len() <= MAX_WITHDRAWN => a
            .iter()
            .map(|x| x.as_str().and_then(component_version))
            .collect::<Option<Vec<_>>>()
            .ok_or("the component feed's withdrawn list holds a version that is not orderable")?,
        Some(_) => {
            return Err(format!(
                "the component feed's withdrawn must be a list of at most {MAX_WITHDRAWN} versions"
            ))
        }
    };
    Ok(ComponentFeed {
        component,
        box_id,
        token_sha256,
        times,
        releases,
        later,
        withdrawn,
    })
}

/// A vendor's box id: 1 to 64 of `a-z`, `0-9` and `-`.
pub fn box_id_ok(b: &str) -> bool {
    (1..=64).contains(&b.len())
        && b.bytes()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// The shape of a feed's box binding: a good `box` id and 1 to `MAX_TOKENS` SHA-256 values in `token_sha256`. A feed
/// without it is never for any box (`feed_box`). `sign-feed --component` runs this too, so no unbound feed is signed.
pub fn component_box_ok(feed: &ComponentFeed) -> Result<(), Refusal> {
    if !box_id_ok(&feed.box_id) {
        return refuse(
            "feed_box",
            "the component feed has no box (its box id: 1 to 64 of a-z, 0-9 and -)".to_string(),
        );
    }
    let n = feed.token_sha256.len();
    if !(1..=MAX_TOKENS).contains(&n) || !feed.token_sha256.iter().all(|h| sha256_ok(h)) {
        return refuse(
            "feed_box",
            format!(
                "the component feed's token_sha256 must be a list of 1 to {MAX_TOKENS} SHA-256 values (64 lowercase hex digits)"
            ),
        );
    }
    Ok(())
}

/// Is this feed for this box? `token` is this box's own feed token (from the vault, never logged) and `secret_box`
/// the box id the vault secret names, if it names one. The feed must list the SHA-256 of the token's bytes (the hash
/// the vendor's token ledger keys by) and, when the secret names a box, name that same box. Anything else is
/// `feed_box`: a feed signed for another box is never read further. The token and its hash are in no error text.
pub fn check_component_box(
    feed: &ComponentFeed,
    token: &str,
    secret_box: Option<&str>,
) -> Result<(), Refusal> {
    component_box_ok(feed)?;
    let ours = crate::crypto::hex(&crate::crypto::sha256(token.as_bytes()));
    let listed = feed.token_sha256.iter().fold(false, |hit, h| {
        crate::crypto::ct_eq(h.as_bytes(), ours.as_bytes()) | hit
    });
    if token.is_empty() || !listed {
        return refuse(
            "feed_box",
            format!(
                "the component feed is for box '{}' and does not list this box's token",
                feed.box_id
            ),
        );
    }
    if let Some(want) = secret_box {
        if feed.box_id != want {
            return refuse(
                "feed_box",
                format!(
                    "the component feed is for box '{}', not this box '{want}'",
                    feed.box_id
                ),
            );
        }
    }
    Ok(())
}

/// `check_times` with the channel's own lifetime cap: a feed valid for more than `max_days` days is `feed_time`. A
/// `max_days` outside 1 to 90 refuses every feed (the catalogue check never lets one through).
pub fn check_component_times(
    t: Times,
    now: i64,
    last: Option<i64>,
    max_days: i64,
) -> Result<(), Refusal> {
    if !(1..=MAX_LIFETIME_S / 86_400).contains(&max_days) {
        return refuse(
            "feed_time",
            format!("the channel's max_days {max_days} is not 1 to 90"),
        );
    }
    if t.expires_at.saturating_sub(t.generated_at) > max_days * 86_400 {
        return refuse(
            "feed_time",
            format!(
                "the component feed is valid from {} to {}: longer than the channel's {max_days} days",
                t.generated_at, t.expires_at
            ),
        );
    }
    check_times(t, now, last)
}

/// What a component feed offers this box: the highest release above `installed` and at or above `min_version`
/// that is not withdrawn and not in `skip` (the box's own bad versions and back-off). None: nothing to take. An
/// `installed` or `min_version` that is not orderable is an error, so nothing is offered.
pub fn offer_component(
    feed: &ComponentFeed,
    installed: &str,
    min_version: &str,
    skip: &[Order],
) -> Result<Option<ComponentRelease>, String> {
    let have = Order::parse(installed)
        .ok_or_else(|| format!("the installed version {installed} is not orderable"))?;
    let min = Order::parse(min_version)
        .ok_or_else(|| format!("the channel's min_version {min_version} is not orderable"))?;
    Ok(feed
        .releases
        .iter()
        .filter(|r| r.order > have && r.order >= min)
        .filter(|r| !feed.withdrawn.contains(&r.order) && !skip.contains(&r.order))
        .max_by(|a, b| a.order.cmp(&b.order))
        .cloned())
}

/// The release this box waits for: the highest `later` release (one that needs a newer BoldOS) above `installed` and
/// above `offered` (what `offer_component` gives now), at or above `min_version`, not withdrawn and not in `skip`.
/// None: no newer release needs a newer BoldOS. Never fetched; after a BoldOS update the check reads it again.
pub fn waiting_component(
    feed: &ComponentFeed,
    installed: &str,
    min_version: &str,
    skip: &[Order],
    offered: Option<&Order>,
) -> Option<LaterRelease> {
    let have = Order::parse(installed)?;
    let min = Order::parse(min_version)?;
    feed.later
        .iter()
        .filter(|r| r.order > have && r.order >= min && offered.is_none_or(|o| r.order > *o))
        .filter(|r| !feed.withdrawn.contains(&r.order) && !skip.contains(&r.order))
        .max_by(|a, b| a.order.cmp(&b.order))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How the name of this kind of Mac's package ends.
    const PKG_END: &str = if cfg!(target_arch = "x86_64") {
        "-intel.pkg"
    } else {
        ".pkg"
    };

    const HEX: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn feed(versions: &[&str]) -> String {
        let rel: Vec<String> = versions
            .iter()
            .map(|v| {
                format!(r#"{{"version":"{v}","url":"https://example.com/BoldOS-{v}{PKG_END}","sha256":"{HEX}","size":10}}"#)
            })
            .collect();
        format!(
            r#"{{"format":"boldos.feed/1","channel":"stable","generated_at":1,"expires_at":2,"releases":[{}]}}"#,
            rel.join(",")
        )
    }

    #[test]
    fn a_package_fits_one_kind_of_machine() {
        let (arm, intel) = (
            "https://x.y/BoldOS-1.0.0.pkg",
            "https://x.y/BoldOS-1.0.0-intel.pkg",
        );
        assert!(fits(arm, "macos", "aarch64") && !fits(intel, "macos", "aarch64"));
        assert!(fits(intel, "macos", "x86_64") && !fits(arm, "macos", "x86_64"));
        for os in ["linux", "windows", "ios"] {
            for arch in ["aarch64", "x86_64"] {
                assert!(
                    !fits(arm, os, arch) && !fits(intel, os, arch),
                    "{os} {arch}"
                );
            }
        }
    }

    #[test]
    fn versions_are_strict_and_order_numerically() {
        let v = |t| Version::parse(t).unwrap();
        assert!(v("0.10.0") > v("0.9.9"));
        assert!(v("1.0.0") > v("0.99.99"));
        for bad in [
            "0.1",
            "0.1.0.0",
            "v0.1.0",
            "0.1.0-rc1",
            "01.0.0",
            "",
            "0..1",
            "../0.1",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert_eq!(v("0.2.10").to_string(), "0.2.10");
    }

    #[test]
    fn the_feed_is_checked_strictly() {
        assert!(parse(&feed(&["0.2.0", "0.1.1"])).is_ok());
        let bad = [
            feed(&["0.2.0", "0.2.0"]),
            feed(&["0.2"]),
            feed(&["0.2.0"]).replace("https://", "http://"),
            feed(&["0.2.0"]).replace(HEX, "ABC"),
            // The package of the other kind of Mac.
            feed(&["0.2.0"]).replace(
                PKG_END,
                if PKG_END == ".pkg" {
                    "-intel.pkg"
                } else {
                    ".pkg"
                },
            ),
            feed(&["0.2.0"]).replace("\"size\":10", "\"size\":0"),
            feed(&["0.2.0"]).replace("\"channel\"", "\"extra\":1,\"channel\""),
            feed(&["0.2.0"]).replace("boldos.feed/1", "boldos.feed/2"),
            feed(&["0.2.0"]).replace("stable", "nightly"),
            feed(&["0.2.0"]).replace("\"generated_at\":1,", ""),
            feed(&["0.2.0"]).replace("\"expires_at\":2", "\"expires_at\":\"2\""),
        ];
        for b in bad {
            assert!(parse(&b).is_err(), "{b}");
        }
    }

    /// Both feeds refuse the same fields with the same words.
    #[test]
    fn a_bad_field_is_named_the_same_way_in_both_feeds() {
        let one = comp_feed(&["1.0-436"], &[]);
        for (from, to, why) in [
            (
                "\"sha256\":\"",
                "\"sha256\":\"X",
                "releases[0]: sha256 must be 64 lowercase hex digits",
            ),
            (
                "\"size\":10",
                "\"size\":0",
                "releases[0]: size must be 1 to 536870912 bytes",
            ),
            (
                "\"size\":10",
                "\"size\":10,\"notes\":1",
                "releases[0]: notes must be a string",
            ),
        ] {
            assert_eq!(parse(&feed(&["0.2.0"]).replace(from, to)).unwrap_err(), why);
            let e = parse_component(&one.replace(from, to), "mes", true, R).unwrap_err();
            assert_eq!(e, why);
        }
        let (from, to) = ("\"generated_at\":1,", "");
        assert_eq!(
            parse(&feed(&["0.2.0"]).replace(from, to)).unwrap_err(),
            "the feed has no generated_at (unix seconds)"
        );
        assert_eq!(
            parse_component(&one.replace(from, to), "mes", true, R).unwrap_err(),
            "the component feed has no generated_at (unix seconds)"
        );
    }

    /// The notes of the one release of a feed whose `notes` is `text`.
    fn notes_of(text: &str) -> Option<String> {
        let quoted = json::to_string(&json::s(text));
        let f = feed(&["0.2.0"]).replace("\"size\":10", &format!("\"size\":10,\"notes\":{quoted}"));
        parse(&f).unwrap().releases.remove(0).notes
    }

    #[test]
    fn notes_lose_what_would_drive_a_terminal_and_keep_their_lines() {
        let plain = "keep: a command stays up\n- Why: é ✓ `boldos keep` [1]";
        assert_eq!(notes_of(plain).as_deref(), Some(plain));
        for (dirty, clean) in [
            ("a\u{1b}[31;1mred\u{1b}[0m z", "ared z"),
            ("a\u{9b}2Jz", "az"),
            ("a\u{1b}]0;title\u{7}b\u{1b}]8;;http://x\u{1b}\\c", "abc"),
            ("a\u{1b}(B\u{1b}cz", "az"),
            // A sequence that was cut short takes no later line with it.
            ("a\u{1b}]0;title\nb\u{1b}[\nc", "a\nb\nc"),
            ("one\r\ntwo\rthree\tx\u{8}\u{202e}y", "one\ntwothree xy"),
        ] {
            assert_eq!(notes_of(dirty).as_deref(), Some(clean), "{dirty:?}");
        }
        assert_eq!(notes_of(" \u{1b}[2J\n"), None);
        assert_eq!(parse(&feed(&["0.2.0"])).unwrap().releases[0].notes, None);
        let long = notes_of(&"é".repeat(MAX_NOTES)).unwrap();
        let (kept, note) = long.split_once('\n').unwrap();
        assert_eq!(
            (kept.len(), note),
            (MAX_NOTES, "(the rest of the notes is cut)")
        );
    }

    #[test]
    fn the_offer_skips_bad_versions_and_never_goes_down() {
        let f = parse(&feed(&["0.1.0", "0.2.0", "0.3.0"])).unwrap();
        let v = |t| Version::parse(t).unwrap();
        let take = |o: Offer| match o {
            Offer::Take { release, newer_bad } => (release.version, newer_bad),
            other => panic!("{other:?}"),
        };
        assert_eq!(take(offer(&f, v("0.1.0"), &[])), (v("0.3.0"), None));
        assert_eq!(
            take(offer(&f, v("0.1.0"), &[v("0.3.0")])),
            (v("0.2.0"), Some(v("0.3.0")))
        );
        assert_eq!(
            offer(&f, v("0.2.0"), &[v("0.3.0")]),
            Offer::OnlyBad(v("0.3.0"))
        );
        // A version marked bad below a newer good one does not hold the good one back (the test Mac, 2026-12-17:
        // 0.1.62 was marked bad on 0.1.61; 0.1.63 must still be offered).
        assert_eq!(
            take(offer(&f, v("0.1.0"), &[v("0.2.0")])),
            (v("0.3.0"), None)
        );
        assert_eq!(offer(&f, v("0.3.0"), &[]), Offer::None);
        assert_eq!(
            offer(&f, v("0.4.0"), &[]),
            Offer::None,
            "a lower feed is never an offer"
        );
    }

    #[test]
    fn the_time_rules_refuse_expired_future_long_and_older_feeds() {
        const NOW: i64 = 1_800_000_000;
        const DAY: i64 = 86_400;
        let check = |g: i64, e: i64, last| {
            check_times(
                Times {
                    generated_at: g,
                    expires_at: e,
                },
                NOW,
                last,
            )
            .map_err(|r| r.check)
        };
        assert_eq!(check(NOW - DAY, NOW + 30 * DAY, Some(NOW - DAY)), Ok(()));
        assert_eq!(check(NOW - 2 * DAY, NOW - 1, None), Err("feed_expired"));
        assert_eq!(check(NOW, NOW + 91 * DAY, None), Err("feed_time"));
        assert_eq!(check(NOW, NOW, None), Err("feed_time"));
        assert_eq!(check(NOW + 2 * DAY, NOW + 9 * DAY, None), Err("feed_time"));
        assert_eq!(check(NOW - 60, NOW + DAY, Some(NOW)), Err("feed_rollback"));
    }

    #[test]
    fn the_requirement_names_developer_id_and_the_team() {
        let r = requirement("ABCDE12345");
        assert!(r.starts_with("anchor apple generic and "), "{r}");
        assert!(
            r.contains("certificate leaf[subject.OU] = \"ABCDE12345\""),
            "{r}"
        );
        assert!(r.contains("1.2.840.113635.100.6.1.13") && r.contains("1.2.840.113635.100.6.2.6"));
    }

    /// The BoldOS that reads the component feeds of these tests.
    const R: Option<Version> = Some(Version(0, 1, 91));

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn comp_feed(versions: &[&str], withdrawn: &[&str]) -> String {
        let rel: Vec<String> = versions
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let h = format!("{:0>64}", i);
                format!(r#"{{"version":"{v}","url":"/v1/blob/{h}","sha256":"{h}","size":10}}"#)
            })
            .collect();
        let w: Vec<String> = withdrawn.iter().map(|v| format!("\"{v}\"")).collect();
        format!(
            r#"{{"format":"boldos.component-feed/1","component":"mes","box":"box-1","token_sha256":["{SHA_A}"],"generated_at":1,"expires_at":2,"releases":[{}],"withdrawn":[{}]}}"#,
            rel.join(","),
            w.join(",")
        )
    }

    #[test]
    fn the_component_feed_is_checked_strictly() {
        let good = comp_feed(&["1.0-436", "1.0-435"], &["1.0-433"]);
        let f = parse_component(&good, "mes", true, R).unwrap();
        assert_eq!(f.releases[0].version, "1.0-436");
        assert_eq!(f.withdrawn, vec![Order::parse("1.0.433").unwrap()]);
        assert!(parse_component(
            &good.replace(r#","withdrawn":["1.0-433"]"#, ""),
            "mes",
            true,
            R
        )
        .is_ok());
        let many: Vec<String> = (0..65).map(|i| format!("1.0-{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let one = comp_feed(&["1.0-436"], &[]);
        let bad = [
            comp_feed(&["1.0-436", "1.0.436"], &[]),
            comp_feed(&["1.0-436-session"], &[]),
            comp_feed(&["1.0-436"], &["latest"]),
            comp_feed(&["1.0-436"], &many),
            one.replace("/v1/blob/0", &format!("/v1/blob/{SHA_A}")),
            one.replace(
                "\"url\":\"/v1/blob/",
                "\"url\":\"https://x.example/v1/blob/",
            ),
            one.replace("\"size\":10", "\"size\":0"),
            one.replace("\"size\":10", "\"size\":536870913"),
            one.replace("\"component\":\"mes\"", "\"component\":\"ollama\""),
            one.replace("\"releases\"", "\"extra\":1,\"releases\""),
            one.replace("\"size\":10", "\"size\":10,\"team_id\":\"ABCDE12345\""),
            one.replace("component-feed/1", "feed/1"),
            one.replace("\"generated_at\":1,", ""),
            one.replace("\"withdrawn\":[]", "\"withdrawn\":\"1.0-1\""),
        ];
        for b in bad {
            assert!(parse_component(&b, "mes", true, R).is_err(), "{b}");
        }
        // Without auth the url is a full https URL, never a path.
        assert!(parse_component(&one, "mes", false, R).is_err());
    }

    #[test]
    fn the_component_feed_binds_to_this_box_by_its_token_hash_and_named_box() {
        let token = "mft_0123456789abcdefABCDEF";
        let ours = crate::crypto::hex(&crate::crypto::sha256(token.as_bytes()));
        let ours_feed = comp_feed(&["1.0-436"], &[]).replace(SHA_A, &ours);
        let f = parse_component(&ours_feed, "mes", true, None).unwrap();
        assert_eq!(component_box_ok(&f).map_err(|r| r.check), Ok(()));
        let one = comp_feed(&["1.0-436"], &[]);
        let unbound = [
            one.replace("\"box\":\"box-1\",", ""),
            one.replace("\"box-1\"", "\"\""),
            one.replace("\"box-1\"", "\"Box-1\""),
            one.replace(&format!("[\"{SHA_A}\"]"), "[]"),
            one.replace(&format!("\"token_sha256\":[\"{SHA_A}\"],"), ""),
            one.replace(SHA_A, &SHA_A.to_uppercase()),
            one.replace(
                &format!("[\"{SHA_A}\"]"),
                &format!("[{}]", vec![format!("\"{SHA_A}\""); 9].join(",")),
            ),
            one.replace(&format!("[\"{SHA_A}\"]"), "[1]"),
            one.replace(&format!("[\"{SHA_A}\"]"), "\"x\""),
        ];
        for u in unbound {
            // Still a feed (the parse does not judge the binding), but bound to no box: refused, also with our token
            // listed.
            let g = parse_component(&u.replace(SHA_A, &ours), "mes", true, None).unwrap();
            assert_eq!(
                component_box_ok(&g).map_err(|r| r.check),
                Err("feed_box"),
                "{u}"
            );
            assert_eq!(
                check_component_box(&g, token, None).map_err(|r| r.check),
                Err("feed_box"),
                "{u}"
            );
        }
        assert_eq!(
            check_component_box(&f, token, None).map_err(|r| r.check),
            Ok(())
        );
        assert_eq!(
            check_component_box(&f, token, Some("box-1")).map_err(|r| r.check),
            Ok(())
        );
        let other = parse_component(&comp_feed(&["1.0-436"], &[]), "mes", true, None).unwrap();
        for (feed, secret_box) in [(&other, None), (&f, Some("box-2"))] {
            let r = check_component_box(feed, token, secret_box).unwrap_err();
            assert_eq!(r.check, "feed_box");
            assert!(
                !r.why.contains(token) && !r.why.contains(&ours),
                "{}",
                r.why
            );
        }
    }

    #[test]
    fn the_component_times_cap_the_lifetime_at_max_days_and_keep_the_feed_rules() {
        const NOW: i64 = 1_800_000_000;
        const DAY: i64 = 86_400;
        let check = |g: i64, e: i64, last, max| {
            check_component_times(
                Times {
                    generated_at: g,
                    expires_at: e,
                },
                NOW,
                last,
                max,
            )
            .map_err(|r| r.check)
        };
        assert_eq!(
            check(NOW - DAY, NOW + 13 * DAY, Some(NOW - DAY), 14),
            Ok(())
        );
        assert_eq!(check(NOW - DAY, NOW + 14 * DAY, None, 14), Err("feed_time"));
        assert_eq!(check(NOW - DAY, NOW + 13 * DAY, None, 0), Err("feed_time"));
        assert_eq!(check(NOW - DAY, NOW + 13 * DAY, None, 91), Err("feed_time"));
        assert_eq!(
            check(NOW - 15 * DAY, NOW - DAY, None, 14),
            Err("feed_expired")
        );
        assert_eq!(
            check(NOW - DAY, NOW + DAY, Some(NOW), 14),
            Err("feed_rollback")
        );
    }

    #[test]
    fn the_component_offer_is_the_highest_allowed_version_and_never_goes_down() {
        let f = parse_component(
            &comp_feed(&["1.0-434", "1.0-436", "1.0-437", "1.0-438"], &["1.0-438"]),
            "mes",
            true,
            R,
        )
        .unwrap();
        let o = |t| Order::parse(t).unwrap();
        let take = |installed, min, skip: &[Order]| {
            offer_component(&f, installed, min, skip)
                .unwrap()
                .map(|r| r.version)
        };
        // 1.0-438 is withdrawn: 1.0-437 is the offer.
        assert_eq!(take("1.0-435", "1.0-435", &[]).as_deref(), Some("1.0-437"));
        // The PackageInfo spelling of the installed version orders the same.
        assert_eq!(take("1.0.435", "1.0-435", &[]).as_deref(), Some("1.0-437"));
        assert_eq!(
            take("1.0-435", "1.0-435", &[o("1.0-437")]).as_deref(),
            Some("1.0-436")
        );
        assert_eq!(
            take("1.0-437", "1.0-435", &[]),
            None,
            "the top allowed one is installed"
        );
        assert_eq!(
            take("1.0-440", "1.0-435", &[]),
            None,
            "a lower feed is never an offer"
        );
        assert_eq!(take("1.0-430", "1.0-437", &[]).as_deref(), Some("1.0-437"));
        assert_eq!(
            take("1.0-430", "1.0-439", &[]),
            None,
            "nothing below min_version"
        );
        assert!(offer_component(&f, "1.0-410-session", "1.0-435", &[]).is_err());
        assert!(offer_component(&f, "1.0-435", "latest", &[]).is_err());
    }

    /// `min_boldos`: a release at or below the running BoldOS is read strictly and offered; one above it is read only
    /// for its version and `min_boldos` (an unknown key in it refuses nothing) and is the release the box waits for.
    /// A `min_boldos` that is not a BoldOS version refuses the feed, and so does an unknown key in a release this
    /// BoldOS runs. With no running version known, every release with a `min_boldos` waits.
    #[test]
    fn a_release_that_needs_a_newer_boldos_waits_and_refuses_nothing() {
        let with = |min_436: &str, min_437: &str, extra_437: &str| {
            comp_feed(&["1.0-435", "1.0-436", "1.0-437"], &[])
                .replace(
                    &format!("\"sha256\":\"{:0>64}\",\"size\":10", 1),
                    &format!("\"sha256\":\"{:0>64}\",\"size\":10{min_436}", 1),
                )
                .replace(
                    &format!("\"sha256\":\"{:0>64}\",\"size\":10", 2),
                    &format!("\"sha256\":\"{:0>64}\",\"size\":10{min_437}{extra_437}", 2),
                )
        };
        let text = with(
            r#","min_boldos":"0.1.91""#,
            r#","min_boldos":"0.1.95""#,
            r#","needs_gpu":true"#,
        );
        let f = parse_component(&text, "mes", true, R).unwrap();
        assert_eq!(
            f.releases
                .iter()
                .map(|r| r.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0-435", "1.0-436"]
        );
        assert_eq!(f.releases[1].min_boldos, Some(Version(0, 1, 91)));
        assert_eq!(f.later.len(), 1);
        assert_eq!(
            (f.later[0].version.as_str(), f.later[0].min_boldos),
            ("1.0-437", Version(0, 1, 95))
        );
        let take = offer_component(&f, "1.0-435", "1.0-435", &[]).unwrap();
        assert_eq!(take.as_ref().map(|r| r.version.as_str()), Some("1.0-436"));
        let o = take.map(|r| r.order);
        let wait = waiting_component(&f, "1.0-435", "1.0-435", &[], o.as_ref());
        assert_eq!(wait.map(|r| r.version).as_deref(), Some("1.0-437"));
        // The same feed read by the BoldOS it needs: everything is offered, nothing waits. The unknown key in the
        // release it now runs refuses the feed (strict as before).
        let newer = Some(Version(0, 1, 95));
        assert!(parse_component(&text, "mes", true, newer).is_err());
        let clean = with(r#","min_boldos":"0.1.91""#, r#","min_boldos":"0.1.95""#, "");
        let f2 = parse_component(&clean, "mes", true, newer).unwrap();
        assert!(f2.later.is_empty());
        assert_eq!(
            offer_component(&f2, "1.0-435", "1.0-435", &[])
                .unwrap()
                .map(|r| r.version)
                .as_deref(),
            Some("1.0-437")
        );
        // Withdrawn, held or at most the installed version: nothing waits.
        let f = parse_component(&clean, "mes", true, R).unwrap();
        let w = |installed, skip: &[Order]| {
            waiting_component(&f, installed, "1.0-435", skip, None).map(|r| r.version)
        };
        assert_eq!(w("1.0-437", &[]), None);
        assert_eq!(w("1.0-435", &[Order::parse("1.0-437").unwrap()]), None);
        let withdrawn = clean.replace("\"withdrawn\":[]", "\"withdrawn\":[\"1.0-437\"]");
        let fw = parse_component(&withdrawn, "mes", true, R).unwrap();
        assert_eq!(
            waiting_component(&fw, "1.0-435", "1.0-435", &[], None),
            None
        );
        // A min_boldos that is not a BoldOS version, and one version listed twice across both lists.
        for bad in ["\"0.1\"", "\"latest\"", "91", "\"0.1.091\""] {
            let b = with(&format!(",\"min_boldos\":{bad}"), "", "");
            assert!(parse_component(&b, "mes", true, R).is_err(), "{b}");
        }
        let twice = with("", r#","min_boldos":"0.1.95""#, "").replace("1.0-437", "1.0-436");
        assert!(parse_component(&twice, "mes", true, R).is_err());
        // The running version unknown: every min_boldos waits; a release with none is offered.
        let f = parse_component(&clean, "mes", true, None).unwrap();
        assert_eq!(f.releases.len(), 1);
        assert_eq!(f.later.len(), 2);
    }

    #[test]
    fn the_committed_component_example_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/schemas/component-feed.example.json"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let f = parse_component(&text, "mes", true, R).unwrap();
        assert_eq!(f.releases.len(), 1);
        assert_eq!(f.times.expires_at - f.times.generated_at, 14 * 86_400);
    }

    #[test]
    fn the_committed_example_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/schemas/feed.example.json"
        );
        let text = std::fs::read_to_string(path).unwrap();
        // The example is the Apple silicon feed; an Intel build reads its own names.
        let f = parse(&text.replace(".pkg", PKG_END)).unwrap();
        assert_eq!(f.channel, "stable");
        assert!(!f.releases.is_empty());
    }
}
