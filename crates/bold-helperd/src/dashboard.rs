//! `dashboard.link` (build step 8, `docs/contract.md` "Dashboard"): one-time links into the dashboard.
//!
//! helperd mints a link: 32 random bytes as hex (the token). It stores only the token's SHA-256, as
//! `<state>/dashboard/links/<sha256>.json` (`{"v":1,"kind","expires_ms"}`, root 0644, so `_boldweb` can read it and
//! a reader learns nothing it can use). bold-web hashes a presented token, reads that file, and spends the token
//! once in its own directory. The token itself is only in the verb's answer.
//!
//! Who may mint: root and the owner class freely (they can run the CLI); the web class only with the approval
//! passphrase in the request, which is how a person signs in to the dashboard after the first claim. helperd
//! checks it here, under the same rate limit as a Tier 2 call.
//!
//! The first claim: at its first production start (no link was ever minted), helperd mints a 24-hour claim
//! and writes its URL to `<state>/dashboard/first-claim.url`, root:_boldctl 0640, so the install owner can open it.

use crate::approver;
use crate::policy::Class;
use crate::store;
use bold_proto::json::{obj, s, Value};
use bold_proto::sha256::{hex, sha256};
use bold_proto::time::fmt_ts;
use bold_proto::{Envelope, ExitCode, Secret};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// A link from `dashboard.link` lives 15 minutes; the first claim lives 24 hours.
pub const LINK_TTL_MS: i64 = 15 * 60 * 1000;
pub const CLAIM_TTL_MS: i64 = 24 * 3600 * 1000;
/// Every printed URL uses a name, never an IP (`docs/history/architecture-v0.1.md` section 8). The token is in the fragment,
/// so a browser never sends it in a request line or a log.
pub const URL_BASE: &str = bold_proto::paths::DASHBOARD_URL;

pub fn links_dir(state: &Path) -> PathBuf {
    state.join("dashboard").join("links")
}

/// The URL that carries a token.
pub fn url_of(token: &str) -> String {
    format!("{URL_BASE}#claim={token}")
}

/// Mint a single-use token of `kind` (`claim` or `link`) that expires `ttl_ms` after `now_ms`. Returns the token.
/// Expired link files are pruned on the way.
pub fn mint(state: &Path, kind: &str, ttl_ms: i64, now_ms: i64) -> io::Result<String> {
    let token = new_token()?;
    make_dirs(state)?;
    record(state, &token, kind, ttl_ms, now_ms)?;
    Ok(token)
}

fn new_token() -> io::Result<String> {
    let mut raw = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(hex(&raw))
}

fn make_dirs(state: &Path) -> io::Result<()> {
    let dir = links_dir(state);
    for d in [state.join("dashboard"), dir] {
        if !d.is_dir() {
            std::fs::create_dir_all(&d)?;
            std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// Write the record of `token`: from now on the link works.
fn record(state: &Path, token: &str, kind: &str, ttl_ms: i64, now_ms: i64) -> io::Result<()> {
    let dir = links_dir(state);
    let rec = obj(vec![
        ("v", store::ni(1)),
        ("kind", s(kind)),
        ("expires_ms", store::ni(now_ms + ttl_ms)),
    ]);
    let file = dir.join(format!("{}.json", hex(&sha256(token.as_bytes()))));
    store::write_json(&file, &rec, 0o644)?;
    prune(&dir, now_ms, &file);
    Ok(())
}

/// Was a link ever minted here? Only `record` prunes, after it wrote a new one, so a record stays for good.
fn ever_minted(state: &Path) -> io::Result<bool> {
    let rd = match std::fs::read_dir(links_dir(state)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        r => r?,
    };
    for e in rd {
        // Not the temp file of a write that was cut.
        let name = e?.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".json") && !name.starts_with('.') {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Remove the expired records and those that cannot be read, but never `new`: a read can fail for a moment.
fn prune(dir: &Path, now_ms: i64, new: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p == new {
            continue;
        }
        let exp = store::read_json(&p)
            .and_then(|v| v.get("expires_ms").and_then(Value::as_i64))
            .unwrap_or(0);
        if exp <= now_ms {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn refused(msg: &str, hint: Option<&str>) -> (ExitCode, Envelope) {
    (
        ExitCode::RefusedByPolicy,
        Envelope::fail("dashboard.link", msg, hint),
    )
}

/// The verb. Every error is fixed text: none quotes the passphrase.
pub fn link(
    state: &Path,
    test_mode: bool,
    class: Class,
    pass: Option<&Secret>,
    now_ms: i64,
) -> (ExitCode, Envelope) {
    if class == Class::Web {
        let Some(p) = pass else {
            return refused(
                "the dashboard signs in with the approval passphrase",
                Some("or run: boldos dashboard link"),
            );
        };
        let verdict = approver::verify(state, test_mode, p.expose(), now_ms);
        let instead = "or run: boldos dashboard link";
        if let Some(no) = verdict.refusal("dashboard.link", instead, None) {
            return no;
        }
    }
    match mint(state, "link", LINK_TTL_MS, now_ms) {
        Ok(token) => {
            let url = url_of(&token);
            let mut e = Envelope::new("dashboard.link", true);
            e.next = vec![format!(
                "open {url} in a browser on this Mac (one use, 15 minutes)"
            )];
            e.data = Some(obj(vec![
                ("url", s(&url)),
                ("token", s(&token)),
                ("kind", s("link")),
                ("expires", s(&fmt_ts(now_ms + LINK_TTL_MS))),
            ]));
            (ExitCode::Ok, e)
        }
        Err(err) => {
            let mut e = Envelope::new("dashboard.link", false);
            e.error = Some(format!("cannot write the link: {err}"));
            (ExitCode::Internal, e)
        }
    }
}

/// The first claim at install: only when no link was ever minted. The URL file is root:<ctl_gid> 0640 (0600 when no gid
/// is given). The link's record is written last, so a claim that stopped before it is made again at the next start.
/// Returns the file written, if any.
pub fn first_claim(state: &Path, ctl_gid: Option<u32>, now_ms: i64) -> io::Result<Option<PathBuf>> {
    if ever_minted(state)? {
        return Ok(None);
    }
    let token = new_token()?;
    make_dirs(state)?;
    let file = state.join("dashboard").join("first-claim.url");
    let mode = if ctl_gid.is_some() { 0o640 } else { 0o600 };
    store::write_text(&file, &format!("{}\n", url_of(&token)), mode)?;
    if let Some(gid) = ctl_gid {
        std::os::unix::fs::chown(&file, None, Some(gid))?;
    }
    record(state, &token, "claim", CLAIM_TTL_MS, now_ms)?;
    Ok(Some(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_stores_only_the_hash_and_prunes_expired_ones() {
        let dir = std::env::temp_dir().join(format!("bdl{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old = mint(&dir, "link", 10, 1_000).unwrap();
        let t = mint(&dir, "link", LINK_TTL_MS, 2_000).unwrap();
        assert_eq!(t.len(), 64);
        let names: Vec<String> = std::fs::read_dir(links_dir(&dir))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![format!("{}.json", hex(&sha256(t.as_bytes())))]);
        let text = std::fs::read_to_string(links_dir(&dir).join(&names[0])).unwrap();
        assert!(!text.contains(&t) && !text.contains(&old));
        // First claim only once.
        let f = first_claim(&dir.join("fresh"), None, 0).unwrap().unwrap();
        assert!(std::fs::read_to_string(f).unwrap().contains("#claim="));
        assert!(first_claim(&dir.join("fresh"), None, 0).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A first claim that stopped part way is made at the next start; one that was made is never made again, also when
    /// the owner removed its URL file.
    #[test]
    fn a_first_claim_that_did_not_finish_is_made_at_the_next_start() {
        let dir = std::env::temp_dir().join(format!("bdc{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // helperd ended after it made the folders.
        std::fs::create_dir_all(links_dir(&dir)).unwrap();
        // The URL file cannot be written: a folder has its name.
        let url = dir.join("dashboard/first-claim.url");
        std::fs::create_dir_all(url.join("x")).unwrap();
        assert!(first_claim(&dir, None, 0).is_err());
        std::fs::remove_dir_all(&url).unwrap();
        assert_eq!(first_claim(&dir, None, 0).unwrap(), Some(url.clone()));
        let text = std::fs::read_to_string(&url).unwrap();
        let token = text.trim().rsplit('=').next().unwrap();
        let rec = links_dir(&dir).join(format!("{}.json", hex(&sha256(token.as_bytes()))));
        assert!(rec.is_file(), "the URL's token has its record");
        std::fs::remove_file(&url).unwrap();
        assert_eq!(first_claim(&dir, None, CLAIM_TTL_MS + 1).unwrap(), None);
        // A later link whose record cannot be written leaves the old record, so this is still no first start.
        let late = CLAIM_TTL_MS + 1;
        let token = "t";
        let taken = links_dir(&dir).join(format!("{}.json", hex(&sha256(token.as_bytes()))));
        std::fs::create_dir_all(taken.join("x")).unwrap();
        assert!(record(&dir, token, "link", 1, late).is_err());
        assert!(rec.is_file());
        std::fs::remove_dir_all(&taken).unwrap();
        assert_eq!(first_claim(&dir, None, late).unwrap(), None);
        // A links folder that cannot be read is an error, not a first start.
        std::fs::remove_dir_all(links_dir(&dir)).unwrap();
        std::fs::write(links_dir(&dir), "").unwrap();
        assert!(first_claim(&dir, None, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
