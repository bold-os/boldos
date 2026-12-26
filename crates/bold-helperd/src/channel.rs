//! A hosted app's channel (`docs/parts/apps.md`, "A channel"): the signed release pins, for one component, a feed
//! path, a version floor and a feed lifetime (`catalog::Channel`). The vendor signs one component feed per box with
//! the component's own pinned Team ID (Developer ID Application, the same `codesign --detached` check as the BoldOS
//! feed) and serves it beside the blobs, only with the box's token. A newer release of the app then needs no BoldOS
//! release. A release whose catalogue has no `channel` block reads exactly as before: nothing here runs.
//!
//! The check (`check`), on the update thread after the BoldOS feed check when no switch is open, and before a
//! person's `app.upgrade` or `app.install` of a channel component:
//! 1. The vault secret named by `auth` gives the host and the token (`component::auth_url`). Missing or bad:
//!    `blocked(auth)`, nothing is fetched.
//! 2. curl as `_boldsvc` fetches `<base><path>` into the staging dir (at most `feed::MAX_FEED`, 60 s); the token is in
//!    a 0600 `--config` file, never in argv. Root reads it without following a link.
//! 3. Bytes equal to the last verified copy (`<state>/apps/<id>.channel/feed.json`, root-only), verified for the same
//!    Team ID and path (they head the copy): the `.sig` fetch and `codesign` are skipped. The times are still checked
//!    against the clock, so a feed the server freezes still expires.
//! 4. Other bytes: `<path>.sig` (at most `feed::MAX_SIG`) is fetched the same way, both files go into a root-only
//!    work dir, and `feedfetch::verify_signed` runs with `feed::requirement(<the component's team_id>)`.
//! 5. `feed::parse_component` (strict), then `feed::check_component_box`: the feed must list the SHA-256 of this
//!    box's own token (the vault secret's `token`) and, when the secret has a `box`, name that box. Else
//!    `blocked(feed_box)`: a genuine feed signed for another box is never taken. Then `feed::check_component_times`
//!    with this app's last accepted `generated_at` (`<state>/apps/<id>.feed-accepted.json`) and the channel's
//!    `max_days`.
//! 6. The offer (`feed::offer_component`): the highest release above the installed version (the pin's, before an
//!    install), at or above `min_version`, not withdrawn, not in `<state>/apps/<id>.bad-versions` (`appfiles::held`) and
//!    not in back-off (`backoff_path`), whose `min_boldos` (if any) is at most this BoldOS. It counts only when it is
//!    above the release's own pin. A higher release that needs a newer BoldOS is the one the box waits for
//!    (`feed::waiting_component`): never downloaded, never held, state `waiting` (label `available <v> (needs BoldOS
//!    <x>)`) when nothing else is offered. After a BoldOS update commits, the check runs again (`auto::after_switch`).
//! 7. The status `<state>/apps/<id>.channel.json` (root, 0644). A failed check stores no offer: an upgrade follows
//!    only a check that passed. `applookup::load` lays a stored, unexpired offer over the pin (`overlay`).
//!
//! Every problem fails closed: the box keeps the version it runs, and the app is never stopped for a feed problem.

use crate::appcatalog;
use crate::appfiles;
use crate::component;
use crate::feed::{self, ComponentFeed, ComponentRelease, LaterRelease, Order, Times, Version};
use crate::feedfetch::{self, Staging};
use crate::update_status::check_every;
use crate::{store, Config, Ctx};
use bold_proto::catalog::{Channel, Component};
use bold_proto::event::Sev;
use bold_proto::json::{arr, obj, s, Value};
use bold_proto::time::now_ms;
use bold_proto::VerifyLine;
use std::path::PathBuf;

/// The first back-off after a failed automatic upgrade (`backoff_path`).
const BACKOFF_FIRST_MS: i64 = 3600 * 1000;
/// Every later back-off of the same version.
const BACKOFF_NEXT_MS: i64 = 6 * 3600 * 1000;
/// How long an entry stays after its time, so that the version's next failure is not its first (by default the feed is
/// checked once a day). Then it goes, so the file does not grow with each version.
const BACKOFF_KEEP_MS: i64 = 2 * 24 * 3600 * 1000;
/// The failed checks of an `app.upgrade` that go into back-off instead of the held list: the bytes did not arrive
/// whole. So does a missing secret or an unmet need, of any pin (`auto::lacks`). Every other failure (a signature, a
/// version, too little RAM, a red health check) holds the version (`appfiles::held`).
pub const BACKOFF_CHECKS: [&str; 4] = ["download", "size", "sha256", "auth"];

fn apps_dir(cfg: &Config) -> PathBuf {
    cfg.state.join("apps")
}

/// The status of app `id`'s last channel check (root, 0644).
pub fn status_path(cfg: &Config, id: &str) -> PathBuf {
    apps_dir(cfg).join(format!("{id}.channel.json"))
}

/// The root-only dir that holds the last verified feed bytes and the check's work dirs.
fn dir(cfg: &Config, id: &str) -> PathBuf {
    apps_dir(cfg).join(format!("{id}.channel"))
}

/// Make `<state>/apps` (as any writer of it does) and then the root-only `<id>.channel` in it. `mkdir_private` alone
/// would make a missing `<state>/apps` root-only too.
fn private_dir(cfg: &Config, id: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(apps_dir(cfg))?;
    crate::deadman::mkdir_private(&dir(cfg, id))
}

fn accepted_path(cfg: &Config, id: &str) -> PathBuf {
    apps_dir(cfg).join(format!("{id}.feed-accepted.json"))
}

/// The back-offs of the versions whose automatic upgrade did not get whole bytes, or lacked a secret or a need:
/// `{version, count, until_ms, versions: [{version, count, until_ms}]}`. The first three repeat the newest entry: that
/// is the whole file of a BoldOS before `versions`, so an older BoldOS reads this one, and this one reads an older file.
pub fn backoff_path(cfg: &Config, id: &str) -> PathBuf {
    apps_dir(cfg).join(format!("{id}.backoff.json"))
}

/// What one check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// `current`, `available`, `waiting` (only a release that needs a newer BoldOS is newer) or `blocked`.
    pub state: &'static str,
    pub reason: Option<&'static str>,
    pub why: String,
    pub times: Option<Times>,
    pub offered: Option<ComponentRelease>,
    /// The newest release above the offer (or what runs) that needs a newer BoldOS.
    pub waiting: Option<LaterRelease>,
}

/// The BoldOS that runs (`crate::VERSION`); None when it is not MAJOR.MINOR.PATCH (then every release with a
/// `min_boldos` waits).
fn running() -> Option<Version> {
    Version::parse(crate::VERSION)
}

fn blocked(reason: &'static str, why: impl Into<String>) -> Status {
    Status {
        state: "blocked",
        reason: Some(reason),
        why: why.into(),
        times: None,
        offered: None,
        waiting: None,
    }
}

/// The channel component of installed (or installing) app `id` in the signed release, or None.
fn channel_of(cat: &appcatalog::Catalog, id: &str) -> Option<(Component, Channel)> {
    let c = cat.app(id).and_then(|a| cat.comp(a))?;
    Some((c.clone(), c.channel.clone()?))
}

/// The version `id` runs, else (before an install) the release's pin.
fn baseline(cfg: &Config, id: &str, c: &Component) -> String {
    appfiles::installed_version(cfg, id).unwrap_or_else(|| c.version.clone())
}

/// Fetch `<base><path>` as `_boldsvc` into the staging dir and read it back as root (no link, one link, at most
/// `max` bytes). The token is in a 0600 config file that is removed on every path out.
/// Why a fetch or a signature check failed: `(reason, why)`.
type Refused = (&'static str, String);

fn fetch(cfg: &Config, secret: &str, path: &str, max: u64) -> Result<Vec<u8>, Refused> {
    let (url, conf) = component::auth_url(cfg, secret, path).map_err(|f| ("auth", f.why))?;
    let st = Staging::open(cfg).map_err(|e| ("feed_unreachable", format!("staging: {e}")))?;
    let n = feedfetch::check_name();
    let (name, conf_name) = (format!("channel-{n}.download"), format!("channel-{n}.auth"));
    let _ = st.remove(&name);
    let _ = st.remove(&conf_name);
    if let Err(e) = st.write_private(cfg, &conf_name, &conf) {
        let _ = st.remove(&conf_name);
        return Err((
            "feed_unreachable",
            format!("cannot write the curl config: {e}"),
        ));
    }
    let max_s = max.to_string();
    let o = feedfetch::curl_svc(
        cfg,
        &[
            "--max-filesize",
            &max_s,
            "--max-time",
            "60",
            "--config",
            &cfg.staging.join(&conf_name).to_string_lossy(),
            "--output",
            &cfg.staging.join(&name).to_string_lossy(),
            &url,
        ],
        feedfetch::FEED_TIMEOUT,
    );
    let _ = st.remove(&conf_name);
    let got = match o.success() {
        true => feedfetch::read_staged(&st, &name, max),
        false => Err(format!("curl {}: {}", o.why(), o.stderr_tail())),
    };
    let _ = st.remove(&name);
    got.map_err(|e| ("feed_unreachable", format!("{path}: {e}")))
}

/// The signature of new feed bytes: `<path>.sig` fetched, then `feedfetch::verify_signed` with the component's Team ID.
fn verify(
    cfg: &Config,
    id: &str,
    c: &Component,
    secret: &str,
    path: &str,
    text: &[u8],
) -> Result<(), Refused> {
    let sig_path = format!("{path}{}", feed::SIG_SUFFIX);
    let sig = fetch(cfg, secret, &sig_path, feed::MAX_SIG)?;
    let work = dir(cfg, id).join(format!("check-{}", feedfetch::check_name()));
    private_dir(cfg, id)
        .map_err(|e| format!("the channel's dir: {e}"))
        .and_then(|()| feedfetch::verify_signed(cfg, &work, text, &sig, &c.team_id))
        .map_err(|e| ("feed_signature", e))
}

/// The verified copy, for the unchanged-bytes check: its first two lines name the Team ID and the path it was verified
/// for, so a release that changes either never reuses it (the status file is rewritten by every check, also one that
/// failed before the signature, so it cannot carry this).
fn stored(cfg: &Config, id: &str, c: &Component, ch: &Channel) -> Option<Vec<u8>> {
    let p = dir(cfg, id).join("feed.json");
    let all = component::read_small(&p, feed::MAX_FEED as u64 + 512).ok()?;
    let head = format!("{}\n{}\n", c.team_id, ch.path);
    all.strip_prefix(&head).map(|t| t.as_bytes().to_vec())
}

/// Keep `text` (UTF-8, verified for `c`'s Team ID and `ch`'s path) as the verified copy: a new root-only file, renamed
/// over the old one.
fn keep(cfg: &Config, id: &str, c: &Component, ch: &Channel, text: &[u8]) {
    let d = dir(cfg, id);
    let tmp = d.join(format!("feed-{}.json.new", feedfetch::check_name()));
    let mut body = format!("{}\n{}\n", c.team_id, ch.path).into_bytes();
    body.extend_from_slice(text);
    let kept = private_dir(cfg, id)
        .and_then(|()| feedfetch::write_new(&tmp, &body))
        .and_then(|()| std::fs::rename(&tmp, d.join("feed.json")));
    if let Err(e) = kept {
        let _ = std::fs::remove_file(&tmp);
        bold_proto::logeln!("bold-helperd: apps/{id}.channel/feed.json not kept: {e}");
    }
}

/// One version's back-off.
struct Wait {
    version: String,
    count: i64,
    until_ms: i64,
}

impl Wait {
    fn read(v: &Value) -> Option<Wait> {
        let n = |k: &str| v.get(k).and_then(Value::as_i64);
        Some(Wait {
            version: v.str_of("version")?,
            count: n("count")?,
            until_ms: n("until_ms")?,
        })
    }

    fn json(&self) -> Value {
        obj(vec![
            ("version", s(&self.version)),
            ("count", store::ni(self.count)),
            ("until_ms", store::ni(self.until_ms)),
        ])
    }
}

/// The wait of an offer that hides a pin (`hides_pin`): longer than the time to the next check, so that check takes the
/// pin. None with no periodic check.
fn turn_ms(cfg: &Config) -> Option<i64> {
    let every = i64::try_from(check_every(cfg)?.as_millis()).ok()?;
    every.checked_add(BACKOFF_FIRST_MS)
}

/// Every entry of `backoff_path`, also one whose time is over. One that ends later than the longest wait from now was
/// written by a clock that was ahead: it does not count.
fn waits(cfg: &Config, id: &str) -> Vec<Wait> {
    let Some(v) = store::read_json(&backoff_path(cfg, id)) else {
        return Vec::new();
    };
    let mut all: Vec<Wait> = match v.get("versions").and_then(Value::as_arr) {
        Some(all) => all.iter().filter_map(Wait::read).collect(),
        None => Wait::read(&v).into_iter().collect(),
    };
    let longest = turn_ms(cfg).unwrap_or(0).max(BACKOFF_NEXT_MS);
    let end = now_ms().saturating_add(longest);
    all.retain(|w| w.until_ms <= end);
    all
}

/// Is the release's own pin of `id` between what runs and `version`? Then the pin is not taken while `version` is offered.
pub fn hides_pin(cfg: &Config, id: &str, version: &str) -> bool {
    let pin = || {
        let cat = appcatalog::load_release(cfg).ok()?;
        Order::parse(&cat.comp(cat.app(id)?)?.version)
    };
    let from = appfiles::installed_version(cfg, id).and_then(|v| Order::parse(&v));
    match (from, pin(), Order::parse(version)) {
        (Some(from), Some(pin), Some(v)) => from < pin && pin < v,
        _ => false,
    }
}

/// The versions in back-off for `id` (`backoff_path`), while their time runs.
pub fn backoff(cfg: &Config, id: &str) -> Vec<String> {
    let now = now_ms();
    waits(cfg, id)
        .into_iter()
        .filter(|w| now < w.until_ms)
        .map(|w| w.version)
        .collect()
}

/// Put `version` of `id` into back-off: 1 h the first time, 6 h after that, and past the next check when it hides a pin
/// (`turn_ms`), so the two take turns. The other versions keep theirs.
pub fn back_off(cfg: &Config, id: &str, version: &str) -> std::io::Result<()> {
    let now = now_ms();
    let mut all = waits(cfg, id);
    let old = all.iter().find(|w| w.version == version);
    let count = old.map_or(1, |w| w.count.saturating_add(1));
    let mut wait = if count == 1 {
        BACKOFF_FIRST_MS
    } else {
        BACKOFF_NEXT_MS
    };
    if hides_pin(cfg, id, version) {
        wait = wait.max(turn_ms(cfg).unwrap_or(0));
    }
    all.retain(|w| w.version != version && now < w.until_ms.saturating_add(BACKOFF_KEEP_MS));
    let new = Wait {
        version: version.to_string(),
        count,
        until_ms: now.saturating_add(wait),
    };
    let mut v = new.json();
    all.push(new);
    v.set("versions", arr(all.iter().map(Wait::json).collect()));
    std::fs::create_dir_all(apps_dir(cfg))?;
    store::write_json(&backoff_path(cfg, id), &v, 0o644)
}

/// A person's `app.upgrade` or `app.install`: the back-off goes (as `auto::clear_held`).
pub fn clear_backoff(cfg: &Config, id: &str) {
    let _ = std::fs::remove_file(backoff_path(cfg, id));
}

/// Steps 1 to 6 for one channel component.
fn run(cfg: &Config, id: &str, c: &Component, ch: &Channel) -> Status {
    let Some(secret) = c.auth.as_deref() else {
        return blocked(
            "auth",
            "a channel needs auth (the catalogue check refuses one without it)",
        );
    };
    // What binds the feed to this box: our own token (in memory only) and the box id the secret may name.
    let (token, secret_box) = match component::auth_binding(cfg, secret) {
        Ok(b) => b,
        Err(f) => return blocked("auth", f.why),
    };
    let text = match fetch(cfg, secret, &ch.path, feed::MAX_FEED as u64) {
        Ok(t) => t,
        Err((r, why)) => return blocked(r, why),
    };
    let unchanged = stored(cfg, id, c, ch).as_deref() == Some(text.as_slice());
    if !unchanged {
        // The signature first: the parser reads only signed bytes.
        if let Err((r, why)) = verify(cfg, id, c, secret, &ch.path, &text) {
            return blocked(r, why);
        }
    }
    let Ok(utf8) = std::str::from_utf8(&text) else {
        return blocked("feed_invalid", "the component feed is not UTF-8");
    };
    let f: ComponentFeed = match feed::parse_component(utf8, &c.name, true, running()) {
        Ok(f) => f,
        Err(e) => return blocked("feed_invalid", e),
    };
    // A feed signed for another box is refused before its times count or its bytes are kept.
    if let Err(r) = feed::check_component_box(&f, &token, secret_box.as_deref()) {
        return blocked(r.check, r.why);
    }
    let now = now_ms() / 1000;
    if let Err(r) = feed::check_component_times(
        f.times,
        now,
        feedfetch::last_accepted(&accepted_path(cfg, id)),
        ch.max_days,
    ) {
        return blocked(r.check, r.why);
    }
    feedfetch::note_accepted(&accepted_path(cfg, id), f.times);
    if !unchanged {
        keep(cfg, id, c, ch, &text);
    }
    let skip: Vec<Order> = appfiles::held(cfg, id)
        .iter()
        .map(String::as_str)
        .chain(backoff(cfg, id).iter().map(String::as_str))
        .filter_map(Order::parse)
        .collect();
    let base = baseline(cfg, id, c);
    let offer = match feed::offer_component(&f, &base, &ch.min_version, &skip) {
        Ok(o) => o,
        Err(e) => return blocked("feed_invalid", e),
    };
    // Only above the release's own pin: a release that pins higher than the channel offers wins.
    let pin = Order::parse(&c.version);
    let above_pin = |o: &Order| pin.as_ref().is_some_and(|p| o > p);
    let offer = offer.filter(|r| above_pin(&r.order));
    // An offer above a pin that can be taken now waits: this check is the pin's, not the next lower offer's.
    let pins_turn = pin.as_ref().is_some_and(|p| !skip.contains(p))
        && backoff(cfg, id).iter().any(|v| hides_pin(cfg, id, v));
    let offer = offer.filter(|_| !pins_turn);
    let waiting = feed::waiting_component(
        &f,
        &base,
        &ch.min_version,
        &skip,
        offer.as_ref().map(|r| &r.order),
    )
    .filter(|r| above_pin(&r.order));
    Status {
        state: match (&offer, &waiting) {
            (Some(_), _) => "available",
            (None, Some(_)) => "waiting",
            (None, None) => "current",
        },
        reason: None,
        why: waiting.as_ref().map_or_else(String::new, |w| {
            format!(
                "{} needs BoldOS {} (this Mac runs {}): it is not downloaded; the channel is checked again after the \
                 next BoldOS update",
                w.version,
                w.min_boldos,
                crate::VERSION
            )
        }),
        times: Some(f.times),
        offered: offer,
        waiting,
    }
}

fn label(st: &Status) -> String {
    let wait = st
        .waiting
        .as_ref()
        .map(|w| (w.version.as_str(), w.min_boldos));
    match (st.state, st.reason, &st.offered, wait) {
        ("blocked", Some(r), ..) => format!("blocked({r})"),
        ("available", _, Some(o), Some((w, m))) => {
            format!("available {}; {w} needs BoldOS {m}", o.version)
        }
        ("available", _, Some(o), None) => format!("available {}", o.version),
        ("waiting", _, _, Some((w, m))) => format!("available {w} (needs BoldOS {m})"),
        (state, ..) => state.to_string(),
    }
}

fn write_status(cfg: &Config, id: &str, c: &Component, ch: &Channel, st: &Status) {
    let offered = st.offered.as_ref().map_or(Value::Null, |o| {
        let mut v = obj(vec![
            ("version", s(&o.version)),
            ("url", s(&o.url)),
            ("sha256", s(&o.sha256)),
            ("size", store::ni(o.size as i64)),
        ]);
        if let Some(m) = o.min_boldos {
            v.set("min_boldos", s(&m.to_string()));
        }
        v
    });
    let waiting = st.waiting.as_ref().map_or(Value::Null, |w| {
        obj(vec![
            ("version", s(&w.version)),
            ("min_boldos", s(&w.min_boldos.to_string())),
        ])
    });
    let t = |f: fn(&Times) -> i64| st.times.as_ref().map_or(Value::Null, |x| store::ni(f(x)));
    let v = obj(vec![
        ("v", store::ni(1)),
        ("component", s(&c.name)),
        ("team_id", s(&c.team_id)),
        ("path", s(&ch.path)),
        ("state", s(st.state)),
        ("reason", st.reason.map_or(Value::Null, s)),
        (
            "why",
            if st.why.is_empty() {
                Value::Null
            } else {
                s(&st.why)
            },
        ),
        ("label", s(&label(st))),
        ("checked_ms", store::ni(now_ms())),
        ("generated_at", t(|x| x.generated_at)),
        ("expires_at", t(|x| x.expires_at)),
        ("offered", offered),
        ("waiting", waiting),
        ("boldos", s(crate::VERSION)),
        ("auto", crate::prefs::auto_modes(&cfg.state)),
    ]);
    let written = std::fs::create_dir_all(apps_dir(cfg))
        .and_then(|()| store::write_json(&status_path(cfg, id), &v, 0o644));
    if let Err(e) = written {
        bold_proto::logeln!("bold-helperd: apps/{id}.channel.json not written: {e}");
    }
}

/// Check app `id`'s channel now and store the result; an event when the label changes. None: its component in the
/// signed release has no channel (nothing ran, nothing was written).
pub fn check(ctx: &Ctx, id: &str) -> Option<Status> {
    let cfg = &ctx.cfg;
    let cat = appcatalog::load_release(cfg).ok()?;
    let (c, ch) = channel_of(&cat, id)?;
    let st = run(cfg, id, &c, &ch);
    let before = store::read_json(&status_path(cfg, id)).and_then(|v| v.str_of("label"));
    write_status(cfg, id, &c, &ch, &st);
    let now = label(&st);
    if before.as_deref() != Some(now.as_str()) {
        let mut data = vec![
            ("step", s("channel")),
            ("app", s(id)),
            ("state", s(st.state)),
            ("label", s(&now)),
        ];
        if !st.why.is_empty() {
            data.push(("why", s(&st.why)));
        }
        if let Some(w) = &st.waiting {
            data.push(("waiting", s(&w.version)));
            data.push(("needs_boldos", s(&w.min_boldos.to_string())));
        }
        let sev = if st.state == "blocked" {
            Sev::Warn
        } else {
            Sev::Info
        };
        ctx.event(
            "update.step",
            sev,
            &format!("channel of {id}: {now}"),
            None,
            obj(data),
            None,
        );
    }
    Some(st)
}

/// The update thread: each installed app whose component has a channel. A panic in a check ends here: the same thread
/// then applies BoldOS updates and upgrades apps to their pins, and an app's feed must never stop those (2026-12-21).
pub fn check_all(ctx: &Ctx) {
    for id in appfiles::installed_ids(&ctx.cfg) {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = check(ctx, &id);
        }));
        if done.is_err() {
            bold_proto::logeln!("bold-helperd: the channel check of {id} panicked; updates go on");
        }
    }
}

/// The stored offer of app `id`, when it still holds for `c` and `ch` of this release: the same component, Team ID
/// and path it was verified for, not expired, at or above `min_version`, above the pin, a `min_boldos` (if any) at
/// most this BoldOS (a rollback to an older BoldOS never runs an offer a newer one stored), and a plain version and
/// content-addressed url (the parser's rules, checked again on the file).
fn stored_offer(
    cfg: &Config,
    id: &str,
    c: &Component,
    ch: &Channel,
) -> Option<(String, String, String, u64)> {
    let v = store::read_json(&status_path(cfg, id))?;
    let same = v.str_of("component").as_deref() == Some(c.name.as_str())
        && v.str_of("team_id").as_deref() == Some(c.team_id.as_str())
        && v.str_of("path").as_deref() == Some(ch.path.as_str())
        && v.str_of("state").as_deref() == Some("available");
    let alive = v
        .get("expires_at")
        .and_then(Value::as_i64)
        .is_some_and(|e| now_ms() / 1000 < e);
    if !same || !alive {
        return None;
    }
    let o = v.field("offered")?;
    let version = o.str_of("version")?;
    let sha256 = o.str_of("sha256")?;
    let url = o.str_of("url")?;
    let size = o.get("size").and_then(Value::as_i64)?;
    let order = Order::parse(&version)?;
    let fits = match o.get("min_boldos") {
        None => true,
        Some(m) => m
            .as_str()
            .and_then(Version::parse)
            .zip(running())
            .is_some_and(|(m, r)| m <= r),
    };
    if !fits {
        return None;
    }
    let ok = bold_proto::ident::version_ok(&version)
        && bold_proto::ident::sha256_ok(&sha256)
        && url == format!("{}{sha256}", bold_proto::catalog::AUTH_PATH)
        && size > 0
        && (size as u64) <= feed::MAX_PKG
        && Order::parse(&ch.min_version).is_some_and(|m| order >= m)
        && Order::parse(&c.version).is_some_and(|p| order > p);
    ok.then_some((version, url, sha256, size as u64))
}

/// `applookup::load`: lay each stored, unexpired offer over its component's pin (version, url, sha256, size). `team_id`,
/// `archive`, `exe`, `auth`, `pkg_id` and the grant always come from the release. A component that more than one app
/// names is left as the release pins it.
pub fn overlay(cfg: &Config, cat: &mut appcatalog::Catalog) {
    let mut moves = Vec::new();
    for app in &cat.apps {
        let Some(c) = cat.comp(app) else { continue };
        let Some(ch) = &c.channel else { continue };
        let named = cat
            .apps
            .iter()
            .filter(|a| a.component.as_deref() == Some(c.name.as_str()))
            .count();
        if named != 1 {
            continue;
        }
        if let Some(o) = stored_offer(cfg, &app.id, c, ch) {
            moves.push((c.name.clone(), o));
        }
    }
    for (name, (version, url, sha256, size)) in moves {
        if let Some(c) = cat.comps.iter_mut().find(|c| c.name == name) {
            c.version = version;
            c.url = url;
            c.sha256 = sha256;
            c.size = size;
        }
    }
}

/// What app `id`'s last channel check waits for, in words: a newer release that needs a newer BoldOS (`min_boldos`).
/// For the answer of a person's `app.upgrade` that has nothing to take now.
pub fn waiting_why(cfg: &Config, id: &str) -> Option<String> {
    let v = store::read_json(&status_path(cfg, id))?;
    v.field("waiting").filter(|w| w.as_obj().is_some())?;
    v.str_of("why").filter(|w| !w.is_empty())
}

/// Is `to` below what `id` runs, for a channel component? A channel component never moves down
/// (`newer_installed`); without a channel the release's pin is followed as before.
pub fn newer_installed(c: &Component, from: &str) -> bool {
    c.channel.is_some()
        && matches!((Order::parse(from), Order::parse(&c.version)), (Some(f), Some(t)) if f > t)
}

/// The label of the stored check, for an app that runs `runs`: an offer that was installed since is not available.
fn stored_label(v: &Value, runs: Option<&str>) -> String {
    let offered = v.field("offered").and_then(|o| o.str_of("version"));
    if v.str_of("state").as_deref() != Some("available") || offered.as_deref() != runs {
        return v.str_of("label").unwrap_or_default();
    }
    let wait = |k: &str| v.field("waiting").and_then(|w| w.str_of(k));
    match (wait("version"), wait("min_boldos")) {
        (Some(w), Some(m)) => format!("available {w} (needs BoldOS {m})"),
        _ => "current".to_string(),
    }
}

/// `verify` (and `verify apps`): an info line `<id>.channel` for each installed app with a channel (never red).
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    let Ok(cat) = appcatalog::load_release(cfg) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for id in appfiles::installed_ids(cfg) {
        let Some((c, ch)) = channel_of(&cat, &id) else {
            continue;
        };
        let v = store::read_json(&status_path(cfg, &id));
        let expired = v
            .as_ref()
            .and_then(|v| v.get("expires_at").and_then(Value::as_i64))
            .is_some_and(|e| now_ms() / 1000 >= e);
        let mut got = match &v {
            None => "not_checked".to_string(),
            Some(_) if expired => "blocked(feed_expired)".to_string(),
            Some(v) => stored_label(v, appfiles::installed_version(cfg, &id).as_deref()),
        };
        if got == "current" {
            got = format!("current {}", baseline(cfg, &id, &c));
        }
        let waiting = backoff(cfg, &id);
        if !waiting.is_empty() {
            got = format!("{got}; backoff {}", waiting.join(", "));
        }
        let why = v.as_ref().and_then(|v| v.str_of("why")).unwrap_or_default();
        out.push(VerifyLine {
            module: "apps".into(),
            check: format!("{id}.channel"),
            want: "info".into(),
            got,
            ok: true,
            detail: format!(
                "the signed channel {} (Team ID {}, at least {}){}{why}",
                ch.path,
                c.team_id,
                ch.min_version,
                if why.is_empty() { "" } else { ": " }
            ),
            ..Default::default()
        });
    }
    out
}
