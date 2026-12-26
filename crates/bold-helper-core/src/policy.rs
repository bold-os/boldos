//! Who may call what. Pure: the same inputs always give the same answer. The class comes from the peer uid
//! of the connection (`getpeereid`; `docs/history/architecture-v0.1.md` section 2, "The helper verb API"), never from a
//! field of the request.

use bold_proto::Tier;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Peer uid 0.
    Root,
    /// Peer uid of the install owner.
    Owner,
    /// Peer uid of `_boldweb`.
    Web,
}

impl Class {
    pub const ALL: [Class; 3] = [Class::Root, Class::Owner, Class::Web];
    pub fn name(self) -> &'static str {
        ["root", "owner", "web"][self as usize]
    }
}

/// A connection's caller: the peer uid and the class it maps to.
#[derive(Clone, Copy, Debug)]
pub struct Peer {
    pub uid: u32,
    pub class: Class,
    /// When the connection was accepted: the `verb.call` event reports `accept_ms` from here.
    pub accepted: Instant,
}

/// The class of a peer uid, or `None` when the uid has no class (the connection is refused before the request
/// is read). Root wins if an owner or web uid is also 0.
pub fn classify(uid: u32, owner: Option<u32>, web: Option<u32>) -> Option<Class> {
    if uid == 0 {
        Some(Class::Root)
    } else if owner == Some(uid) {
        Some(Class::Owner)
    } else if web == Some(uid) {
        Some(Class::Web)
    } else {
        None
    }
}

/// What kind of human factor came with the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    None,
    /// Root on a terminal.
    Tty,
    /// A single-use approval that a person gave on a terminal.
    Approval,
    /// The approval passphrase, checked by helperd against `approval.hash`.
    Passphrase,
    /// A delegate's token on `approval.ok`, within the delegate's scope: the person chose to let that agent decide.
    Delegate,
    /// Root sets the first approval passphrase without a terminal (`approval.passphrase.set` with `first_setup`,
    /// `boldos setup --passphrase-stdin`). Only while no passphrase is set: on a fresh Mac, root is the owner.
    FirstSetup,
}

impl Proof {
    pub fn name(self) -> &'static str {
        [
            "none",
            "tty",
            "approval",
            "passphrase",
            "delegate",
            "first_setup",
        ][self as usize]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Allow(Proof),
    /// Tier 2 without a terminal: a passphrase in the request, a spent approval, or a new approval and exit 3.
    NeedsApproval,
    /// A by-hand verb on the dashboard: the approval passphrase in this very request, or a refusal. Never an approval.
    NeedsPassphrase,
    Refuse(&'static str),
}

/// A verb that only a person on a terminal may call (`Surfaces::person` in the verb table). Neither an approval nor
/// the passphrase unlocks it.
fn person_only(verb: &str) -> bool {
    bold_proto::verb::find(verb).is_some_and(|v| v.surfaces.person)
}

/// The owner's own act each time (`Surfaces::by_hand`).
fn by_hand(verb: &str) -> bool {
    bold_proto::verb::find(verb).is_some_and(|v| v.surfaces.by_hand)
}

pub fn decide(class: Class, verb: &str, tier: Tier, tty: bool) -> Decision {
    match tier {
        Tier::Observe | Tier::Reversible => Decision::Allow(Proof::None),
        Tier::Disruptive if class == Class::Root && tty => Decision::Allow(Proof::Tty),
        Tier::Disruptive if person_only(verb) => {
            Decision::Refuse("this verb needs a person: run it with sudo on a terminal")
        }
        Tier::Disruptive if by_hand(verb) => match class {
            Class::Web => Decision::NeedsPassphrase,
            _ => Decision::Refuse(
                "only the owner may do this: with sudo on a terminal, or on the dashboard with the approval passphrase",
            ),
        },
        Tier::Disruptive => Decision::NeedsApproval,
    }
}

/// The ask levels (R1.2): what a call by an agent must ask the owner about, chosen with `prefs.set ask <level>`.
/// Ordered from the level that asks most to the one that asks least, so a move to a later one makes BoldOS ask
/// less, and that change is itself asked (floor rule 3, `prefs::relaxes`). Only `default` exists in R1. ("Preset"
/// names the server|shared starting sets only; before 2026-12-16 this was the "ask preset".)
pub const ASK_LEVELS: [&str; 1] = ["default"];

/// What the `default` level asks about. Everything else is free. Ids: `exposure` (a public or LAN door),
/// `secret-reach` (a secret reaches a new app or host), `defences` (the Mac's defences go down), `restart` (a restart
/// that may not come back alone), `money` (spend above the owner's line): the wave-1 owner decision, 2026-12-16.
/// `new-source` (BoldOS trusts a new place to install plugins from, `docs/parts/plugins.md`): added 2026-12-16.
pub const ASK_DEFAULT: [&str; 6] = [
    "exposure",
    "secret-reach",
    "defences",
    "restart",
    "money",
    "new-source",
];

/// Does the level ask about this kind of change? An unknown level reads as `default`, so a bad value never asks
/// less. The verb tiers stay the floor: a level only adds asks above them.
pub fn asks(level: &str, category: &str) -> bool {
    let _ = level; // one level in R1: every name reads as `default`
    ASK_DEFAULT.contains(&category)
}

/// The scope that covers every Tier 2 decision a delegate may make, the floor's included (the owner,
/// 2026-12-17).
pub const SCOPE_ALL: &str = "all";

/// The ask category of an approval's call, or None when the call asks for another reason (a floor rule, a Tier 2
/// verb, a module's own tier). A delegate scoped to categories approves only a call with one of them; only `all`
/// covers a call with none. Pure: the verb and its canonical args.
pub fn category(verb: &str, args: &bold_proto::Value) -> Option<&'static str> {
    match verb {
        "expose.lan" => Some("exposure"),
        "secret.grant" => Some("secret-reach"),
        "plugin.trust" => Some("new-source"),
        "needs.set" if args.str_of("answer").as_deref() == Some("off") => Some("defences"),
        _ => None,
    }
}

/// A call that no delegate may approve, whatever its scope: one that names a delegate's own vault secret
/// (`delegate-<name>`). Granting, rotating or removing it would hand out or change a delegation, and only the person
/// manages delegations. (The person-only verbs never make an approval at all: `decide` refuses them first.)
pub fn never_delegable(args: &bold_proto::Value) -> bool {
    args.str_of("secret")
        .is_some_and(|n| n.starts_with(DELEGATE_SECRET_PREFIX))
}

/// The vault name of a delegate's token: `delegate-<name>`.
pub const DELEGATE_SECRET_PREFIX: &str = "delegate-";

/// Does a delegate's scope cover a call of this category?
pub fn covers(scope: &[String], category: Option<&str>) -> bool {
    scope.iter().any(|s| s == SCOPE_ALL) || category.is_some_and(|c| scope.iter().any(|s| s == c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_covers_its_categories_and_all_covers_every_call() {
        use bold_proto::json::{obj, s};
        let off = obj(vec![("need", s("backup")), ("answer", s("off"))]);
        let yours = obj(vec![("need", s("backup")), ("answer", s("yours"))]);
        assert_eq!(category("needs.set", &off), Some("defences"));
        assert_eq!(category("needs.set", &yours), None);
        assert_eq!(category("app.remove", &obj(vec![])), None);
        let exposure = vec!["exposure".to_string()];
        assert!(covers(&exposure, category("expose.lan", &obj(vec![]))));
        assert!(!covers(&exposure, category("needs.set", &off)));
        assert!(!covers(&exposure, None), "a floor call needs all");
        assert!(covers(&[SCOPE_ALL.to_string()], None));
        assert!(!covers(&[], Some("exposure")));
        assert!(never_delegable(&obj(vec![("secret", s("delegate-ci"))])));
        assert!(!never_delegable(&obj(vec![("secret", s("openai"))])));
    }

    #[test]
    fn classes_by_peer_uid() {
        assert_eq!(classify(0, Some(501), Some(300)), Some(Class::Root));
        assert_eq!(classify(501, Some(501), Some(300)), Some(Class::Owner));
        assert_eq!(classify(300, Some(501), Some(300)), Some(Class::Web));
        assert_eq!(classify(502, Some(501), Some(300)), None);
        assert_eq!(classify(501, None, None), None);
    }

    /// An agent runs as the owner class (or as root without a terminal): refused, with no approval for a delegate to give.
    #[test]
    fn a_by_hand_verb_never_asks_for_an_approval() {
        for v in ["apple.signin.allow", "apple.signin.deny"] {
            let d = |c, tty| decide(c, v, Tier::Disruptive, tty);
            assert_eq!(d(Class::Root, true), Decision::Allow(Proof::Tty));
            assert!(matches!(d(Class::Root, false), Decision::Refuse(_)));
            assert!(matches!(d(Class::Owner, false), Decision::Refuse(_)));
            assert!(matches!(d(Class::Owner, true), Decision::Refuse(_)));
            assert_eq!(d(Class::Web, true), Decision::NeedsPassphrase);
        }
    }

    #[test]
    fn tiers_by_class() {
        use Decision::*;
        for c in Class::ALL {
            assert_eq!(
                decide(c, "status", Tier::Observe, false),
                Allow(Proof::None)
            );
            assert_eq!(
                decide(c, "apply", Tier::Reversible, false),
                Allow(Proof::None)
            );
        }
        assert_eq!(
            decide(Class::Root, "app.remove", Tier::Disruptive, true),
            Allow(Proof::Tty)
        );
        assert_eq!(
            decide(Class::Root, "app.remove", Tier::Disruptive, false),
            NeedsApproval
        );
        assert_eq!(
            decide(Class::Owner, "app.remove", Tier::Disruptive, true),
            NeedsApproval,
            "tty counts only for the root class"
        );
        assert!(matches!(
            decide(Class::Web, "approval.ok", Tier::Disruptive, true),
            Refuse(_)
        ));
        assert!(matches!(
            decide(Class::Root, "approval.ok", Tier::Disruptive, false),
            Refuse(_)
        ));
        assert_eq!(
            decide(Class::Root, "approval.ok", Tier::Disruptive, true),
            Allow(Proof::Tty)
        );
    }
}
