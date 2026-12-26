//! The host hint as an input (`docs/parts/lifeboat.md`, "Guest mode and the host hint"). The rules key
//! `"host": {"path": "<file>"}` names a file that the guest link daemon (`bold-guestlink`) writes. It holds one
//! `bold_proto::guestlink::HostHint`: how busy the host is, the host's memory level, and a request.
//!
//! The file is read like the rules file (`strict::read_checked`: a regular file, one link, owned by the
//! lifeboat's uid, no group or world write, at most 4 KiB), and parsed strictly (`HostHint::parse`). A hint that is
//! older than 60 s, by its own `ts` against the guest clock or by the file's mtime, is stale and is read as no hint.
//! A file that is absent, refused or stale is no hint, and the lifeboat acts as it did before: a hint that is gone
//! never holds anything.
//!
//! What a hint may do (`effects`, pure):
//! - `host_level` busy or overloaded shortens the CPU ladder like heavy thermal pressure (`demote::StepIn`).
//!   Overloaded also lets the ladder kill a `kill`-class policy tier member once its demotion has run one window.
//! - `host_mem` warn or critical, or `request: shed`, makes every policy tier with level act a target as if the
//!   guest were at act (`decide::Engine::evaluate`).
//!
//! What a hint never does: arm a dry-run lifeboat, widen `uids`, remove a protect entry, or touch `last_resort`.
//! `priority` and `request: shutdown` are not the lifeboat's: they are in the log line and the guest link daemon
//! acts on them.

use crate::rules::HostRef;
use bold_lifeboat_contract::strict::{self, Refused, Stamp};
use bold_proto::guestlink::{stale, HostHint, HostLevel, HostMem, Request, HINT_MAX};
use std::path::Path;

/// What a fresh hint changes in the lifeboat's decisions. All false is "no hint".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Effects {
    /// The host is busy or overloaded: the CPU ladder is shortened like thermal heavy.
    pub busy: bool,
    /// The host is overloaded: a `kill`-class tier member is killed after its demotion has run one window.
    pub overloaded: bool,
    /// Memory warn or critical on the host, or a shed request: policy tiers with level act are targets.
    pub shed: bool,
}

/// The effects of a fresh hint. Pure.
pub fn effects(h: &HostHint) -> Effects {
    Effects {
        busy: h.host_level != HostLevel::Calm,
        overloaded: h.host_level == HostLevel::Overloaded,
        shed: h.host_mem != HostMem::Normal || h.request == Request::Shed,
    }
}

/// Is the hint usable at `now_s` (Unix seconds, the guest clock)? Its own `ts` and the file's mtime must both be
/// within `STALE_SECS` of now, either way. Pure.
pub fn fresh(h: &HostHint, mtime_s: u64, now_s: u64) -> bool {
    !h.stale(now_s) && !stale(mtime_s, now_s)
}

/// What a poll of the hint file did, for the log.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Nothing to say.
    Quiet,
    /// A new hint was read: the summary.
    Read(String),
    /// The hint in force went stale: the summary. It is read as no hint from now.
    Stale(String),
    /// The file is absent or no `host` key is set, and a hint was in force before.
    Gone(String),
    /// The file was refused: the reason. Any hint in force is dropped.
    Refused(String),
}

/// What the daemon keeps about the hint between polls.
#[derive(Debug, Default)]
pub struct State {
    cfg: Option<HostRef>,
    stamp: Option<Stamp>,
    read_once: bool,
    hint: Option<HostHint>,
    mtime_s: u64,
    /// For status.json `host`: "off", "absent", "ok: ...", "stale: ..." or "refused: ...".
    pub text: String,
}

fn summary(h: &HostHint) -> String {
    format!(
        "seq {}, host {}, memory {}, priority {}, request {}",
        h.seq,
        h.host_level.as_str(),
        h.host_mem.as_str(),
        h.priority.as_str(),
        h.request.as_str()
    )
}

impl State {
    /// Look at the file again when the rules' `host` changed or the file's stamp changed (one `lstat` per poll
    /// otherwise), and notice a hint going stale. Allocates only when it reads or logs. `owner`: the uid the file
    /// must have (the lifeboat's own).
    pub fn poll(&mut self, cfg: Option<&HostRef>, owner: u32, now_s: u64) -> Event {
        if self.cfg.as_ref() != cfg {
            *self = State {
                cfg: cfg.cloned(),
                ..State::default()
            };
        }
        let Some(c) = cfg else {
            if !self.read_once {
                self.read_once = true;
                self.text = "off".into();
            }
            return Event::Quiet;
        };
        let path = Path::new(&c.path);
        let stamp = strict::stamp_of(path);
        if !self.read_once || stamp != self.stamp {
            self.read_once = true;
            self.stamp = stamp;
            let had = self.hint.take().is_some();
            return match strict::read_checked(path, owner, HINT_MAX as u64) {
                Ok((text, st)) => match HostHint::parse(&text) {
                    Ok(h) => {
                        let sum = summary(&h);
                        self.mtime_s = u64::try_from(st.mtime_s()).unwrap_or(0);
                        if fresh(&h, self.mtime_s, now_s) {
                            self.text = format!("ok: {sum}");
                            self.hint = Some(h);
                            Event::Read(sum)
                        } else {
                            // Already stale when read: logged once as stale, never in force.
                            self.text = format!("stale: {sum}");
                            Event::Stale(sum)
                        }
                    }
                    Err(e) => {
                        self.text = format!("refused: {e}; no hint");
                        Event::Refused(format!("host hint {}: {e}; no hint", c.path))
                    }
                },
                Err(Refused::Absent) => {
                    self.text = "absent".into();
                    if had {
                        Event::Gone(format!("{}: no hint file; no hint", c.path))
                    } else {
                        Event::Quiet
                    }
                }
                Err(e) => {
                    let why = e.text_as("host hint file");
                    self.text = format!("refused: {why}; no hint");
                    Event::Refused(format!("host hint {}: {why}; no hint", c.path))
                }
            };
        }
        if let Some(h) = &self.hint {
            if !fresh(h, self.mtime_s, now_s) {
                let sum = summary(h);
                self.text = format!("stale: {sum}");
                self.hint = None;
                return Event::Stale(sum);
            }
        }
        Event::Quiet
    }

    /// The effects of the hint in force (none: no hint, or a stale one).
    pub fn effects(&self, now_s: u64) -> Effects {
        self.hint
            .as_ref()
            .filter(|h| fresh(h, self.mtime_s, now_s))
            .map(effects)
            .unwrap_or_default()
    }

    /// Seconds since the file's mtime (status.json `host_age_s`); None: no hint in force.
    pub fn age_s(&self, now_s: u64) -> Option<u64> {
        self.hint.as_ref()?;
        Some(now_s.saturating_sub(self.mtime_s))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;
    use bold_proto::guestlink::Priority;
    use std::os::unix::fs::PermissionsExt;

    fn hint(level: HostLevel, mem: HostMem, req: Request) -> HostHint {
        HostHint {
            seq: 1,
            ts: 1000,
            host_level: level,
            host_mem: mem,
            priority: Priority::Normal,
            request: req,
        }
    }

    #[test]
    fn each_input_has_its_own_effect_and_no_more() {
        let none = Effects::default();
        assert_eq!(
            effects(&hint(HostLevel::Calm, HostMem::Normal, Request::None)),
            none
        );
        let busy = effects(&hint(HostLevel::Busy, HostMem::Normal, Request::None));
        assert_eq!(busy, Effects { busy: true, ..none });
        let over = effects(&hint(HostLevel::Overloaded, HostMem::Normal, Request::None));
        assert_eq!(
            over,
            Effects {
                busy: true,
                overloaded: true,
                shed: false
            }
        );
        for m in [HostMem::Warn, HostMem::Critical] {
            assert_eq!(
                effects(&hint(HostLevel::Calm, m, Request::None)),
                Effects { shed: true, ..none }
            );
        }
        assert_eq!(
            effects(&hint(HostLevel::Calm, HostMem::Normal, Request::Shed)),
            Effects { shed: true, ..none }
        );
        // A shutdown request and a priority are the link daemon's: no effect here.
        let mut h = hint(HostLevel::Calm, HostMem::Normal, Request::Shutdown);
        h.priority = Priority::Background;
        assert_eq!(effects(&h), none);
    }

    #[test]
    fn a_hint_is_fresh_for_60_s_by_ts_and_by_mtime() {
        let h = hint(HostLevel::Busy, HostMem::Normal, Request::None);
        assert!(fresh(&h, 1000, 1000));
        assert!(fresh(&h, 1000, 1060));
        assert!(!fresh(&h, 1000, 1061), "ts too old");
        assert!(!fresh(&h, 900, 1000), "mtime too old (ts was forged fresh)");
        assert!(!fresh(&h, 1000 + 61, 1000), "mtime in the future");
        assert!(!fresh(&h, 1000, 1000 - 61), "ts in the future");
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lb-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str, mode: u32) {
        let _ = std::fs::remove_file(path);
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_state_reads_goes_stale_and_refuses() {
        let d = scratch("state");
        let f = d.join("hint.json");
        let me = bold_sys::euid();
        let cfg = HostRef {
            path: f.to_str().unwrap().into(),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut h = hint(HostLevel::Overloaded, HostMem::Warn, Request::None);
        h.ts = now;
        let mut s = State::default();
        // No key: off.
        assert_eq!(s.poll(None, me, now), Event::Quiet);
        assert_eq!(s.text, "off");
        // Absent file: quiet, no effect.
        assert_eq!(s.poll(Some(&cfg), me, now), Event::Quiet);
        assert_eq!(s.text, "absent");
        assert_eq!(s.effects(now), Effects::default());
        // A good file: read, in force.
        put(&f, &h.render(), 0o644);
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Read(_)));
        assert!(s.text.starts_with("ok: seq 1"));
        assert_eq!(
            s.effects(now),
            Effects {
                busy: true,
                overloaded: true,
                shed: true
            }
        );
        assert_eq!(s.poll(Some(&cfg), me, now), Event::Quiet, "same file");
        // Time passes: stale once, then no effect, then quiet.
        assert!(matches!(s.poll(Some(&cfg), me, now + 61), Event::Stale(_)));
        assert_eq!(s.effects(now + 61), Effects::default());
        assert_eq!(s.poll(Some(&cfg), me, now + 62), Event::Quiet);
        assert!(s.text.starts_with("stale:"));
        assert_eq!(s.age_s(now + 62), None);
        // A new write brings it back.
        put(&f, &h.render(), 0o644);
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Read(_)));
        assert!(s.effects(now).overloaded);
        // A bad file drops the hint in force (fail to no hint, never keep the last).
        put(&f, "{\"v\":1}", 0o644);
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Refused(_)));
        assert_eq!(s.effects(now), Effects::default());
        assert!(s.text.starts_with("refused:"));
        // An unknown key, group-writable, another owner: refused each.
        put(&f, &h.render().replace('}', ",\"x\":1}"), 0o644);
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Refused(_)));
        put(&f, &h.render(), 0o664);
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Refused(_)));
        assert_eq!(s.effects(now), Effects::default());
        put(&f, &h.render(), 0o644);
        assert!(matches!(
            s.poll(Some(&cfg), me.wrapping_add(1), now),
            Event::Refused(_)
        ));
        // Over 4 KiB: refused.
        put(
            &f,
            &format!("{}{}", h.render(), " ".repeat(HINT_MAX)),
            0o644,
        );
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Refused(_)));
        // Negative control: the same file, good, is read again.
        put(&f, &h.render(), 0o644);
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Read(_)));
        // A link is refused.
        let l = d.join("link.json");
        std::os::unix::fs::symlink(&f, &l).unwrap();
        let lcfg = HostRef {
            path: l.to_str().unwrap().into(),
        };
        assert!(matches!(s.poll(Some(&lcfg), me, now), Event::Refused(_)));
        // The file going away after a hint was in force is logged once.
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Read(_)));
        std::fs::remove_file(&f).unwrap();
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Gone(_)));
        assert_eq!(s.effects(now), Effects::default());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_with_an_old_mtime_is_stale_even_with_a_fresh_ts() {
        let d = scratch("mtime");
        let f = d.join("hint.json");
        let me = bold_sys::euid();
        let cfg = HostRef {
            path: f.to_str().unwrap().into(),
        };
        let now = 5_000_000_000u64;
        let mut h = hint(HostLevel::Busy, HostMem::Normal, Request::None);
        h.ts = now;
        put(&f, &h.render(), 0o644);
        // The file was written just now (the real mtime), so against a clock `now` far later it is stale at once.
        let mut s = State::default();
        assert!(matches!(s.poll(Some(&cfg), me, now), Event::Stale(_)));
        assert_eq!(s.effects(now), Effects::default());
        let _ = std::fs::remove_dir_all(&d);
    }
}
