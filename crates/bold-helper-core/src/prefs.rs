//! The owner's preferences and needs answers (R1.2): both live in `<state>/decisions.json`, the file `setup.apply`
//! writes. It stays root-owned (0644) and only helperd's verbs change it (`prefs.set`, `needs.set`, `setup.apply`).
//!
//! The shape (`docs/parts/needs.md`, "decisions.json"): setup's keys at the top (`v`, `at`, `preset`, `filevault`, `name`,
//! `txn`), then `prefs` (`{"<pref>":"<value>"}`, the values the owner set (`set` says which stay); every
//! value is a string, so `decision_get` in `modules/lib/common.sh` reads it), `prefs_at` (`{"<pref>":"<ts>"}`), and
//! `needs` (`{"<need>":{"answer":"ours|yours|off","tool":"<id>"|null,"at":"<ts>"}}`).
//!
//! A preference that makes BoldOS ask less, or lowers the Mac's defences, is itself asked (floor rule 3): `relaxes`.

use bold_proto::json::{obj, s, Value};
use bold_proto::VerifyLine;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// What values a preference takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// One of a closed list, ordered from the value that asks most (or opens least) to the one that asks least. A
    /// move to a later value relaxes (`relaxes`).
    Choice(&'static [&'static str]),
    /// A whole number of days in a range. Neither direction asks less: it moves when a warning shows.
    Days(i64, i64),
    /// `off` or `on` (`SWITCH`), where neither direction asks less or opens more: an opt-in module that only
    /// detects, or whose own apply is asked (`module.<name>`).
    Switch,
    /// `auto` (BoldOS works the value out from this Mac; `doc` says how) or a whole number from `lo` to `hi` (R1.8).
    /// A move toward more admission relaxes: up when `relax_up`, else down. `auto` is a number from `auto_min` to
    /// `auto_as` (the most it can be), by the Mac; `relaxes` takes the one that asks.
    Auto {
        lo: i64,
        hi: i64,
        auto_min: i64,
        auto_as: i64,
        relax_up: bool,
    },
    /// `auto` or a value of the given form (the energy price, currency and region). Neither direction asks less.
    Text(TextKind),
}

/// The forms a `Kind::Text` preference takes (`check_text`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextKind {
    /// A price per kWh: a decimal above 0 and at most 10, up to 4 decimals.
    Price,
    /// A currency code: 3 capital letters.
    Currency,
    /// A region: `US`, `US-TX`, `DE`, `EU`: 2 capital letters, then optionally `-` and 1 to 3 capitals or digits.
    Region,
    /// A charge limit: `off`, or a whole number from 50 to 100 (`battery.limit`).
    ChargeLimit,
    /// The charge at which a laptop goes to sleep: `off`, or a whole number from 1 to 15 (`battery.sleep-at`).
    SleepAt,
    /// How a MacBook is used: `stationary` or `portable` (`laptop.use`).
    LaptopUse,
    /// Paths BoldOS never walks (`disk.never-touch`): `none`, or 1 to `NEVER_MAX` paths joined by `:`, each absolute
    /// or under the owner's home (`~/…`), with no `.` or `..` part, in the bytes of `pref_value_ok` (`check_paths`).
    Paths,
}

/// The most paths `disk.never-touch` holds, and the longest one.
pub const NEVER_MAX: usize = 32;
pub const NEVER_PATH_MAX: usize = 512;
/// The preference of the daily disk report (`bold_helperd::daily`).
pub const DAILY_REPORT: &str = "disk.daily-report";
/// The preference of the paths that no disk report, cleanup, Spotlight change or in-use check walks.
pub const NEVER_TOUCH: &str = "disk.never-touch";

/// The entries of a `Paths` value (`none` or `auto`: no entry). Pure; the value is checked first.
pub fn paths_of(v: &str) -> Vec<String> {
    if v == "none" || v == AUTO || v.is_empty() {
        return vec![];
    }
    v.split(':').map(str::to_string).collect()
}

/// Is this never-touch entry so wide that it stops most of BoldOS's disk work: a whole top-level folder (`/Users`,
/// `/Library`) or a whole home folder? Pure: by name (any case, also through the data volume's own path), so a link to
/// such a folder is not seen here.
fn wide_path(p: &str) -> bool {
    let p = p.to_ascii_lowercase();
    let mut parts: Vec<&str> = p.split('/').skip(1).collect();
    if p.starts_with("~/") {
        return false;
    }
    if parts.starts_with(&["system", "volumes"]) {
        // `/System/Volumes/Data/Users` is `/Users`; the volume itself is all of it.
        parts.drain(..parts.len().min(3));
    }
    parts.len() < 2 || (parts.len() == 2 && parts[0] == "users")
}

/// Is `v` a `Paths` value?
fn check_paths(v: &str) -> bool {
    if v == "none" {
        return true;
    }
    let list: Vec<&str> = v.split(':').collect();
    bold_proto::verb::pref_value_ok(v)
        && (1..=NEVER_MAX).contains(&list.len())
        && list.iter().all(|p| {
            let rest = p.strip_prefix("~/").or_else(|| p.strip_prefix('/'));
            rest.is_some_and(|r| {
                p.len() <= NEVER_PATH_MAX
                    && r.split('/')
                        .all(|part| !part.is_empty() && part != "." && part != "..")
            })
        })
        && {
            let mut seen = list.clone();
            seen.sort_unstable();
            seen.dedup();
            seen.len() == list.len()
        }
}

/// The STOP disk line of `room`. It is the automatic cleanup's hard floor too (`cleanplan::settings` in bold-helperd): a
/// lower one admits more jobs, a higher one deletes sooner, so a move either way is asked (`relaxes`).
pub const STOP_DISK: &str = "room.stop-disk-gb";

/// The value of an `Auto` preference that means "BoldOS works it out".
pub const AUTO: &str = "auto";

/// Is `v` a value of the text form `k`? (`auto` is checked by the caller.)
pub fn check_text(k: TextKind, v: &str) -> bool {
    let caps = |t: &str| t.bytes().all(|c| c.is_ascii_uppercase());
    match k {
        TextKind::Price => {
            let (whole, frac) = v.split_once('.').unwrap_or((v, ""));
            let digits = |t: &str| t.bytes().all(|c| c.is_ascii_digit());
            !whole.is_empty()
                && whole.len() <= 2
                && digits(whole)
                && digits(frac)
                && frac.len() <= 4
                && (whole == "0" || !whole.starts_with('0'))
                && v.parse::<f64>().is_ok_and(|x| x > 0.0 && x <= 10.0)
        }
        TextKind::Currency => v.len() == 3 && caps(v),
        TextKind::LaptopUse => v == "stationary" || v == "portable",
        TextKind::Paths => check_paths(v),
        TextKind::ChargeLimit | TextKind::SleepAt => {
            let range = if k == TextKind::SleepAt {
                1..=15
            } else {
                50..=100
            };
            v == "off"
                || (!v.starts_with('0')
                    && v.bytes().all(|c| c.is_ascii_digit())
                    && v.parse::<u8>().is_ok_and(|n| range.contains(&n)))
        }
        TextKind::Region => {
            let (a, b) = v.split_once('-').unwrap_or((v, ""));
            a.len() == 2
                && caps(a)
                && (b.is_empty() && !v.contains('-')
                    || (1..=3).contains(&b.len())
                        && b.bytes()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
        }
    }
}

/// The values of a `Switch` preference.
pub const SWITCH: [&str; 2] = ["off", "on"];

/// The opt-in modules (`opt_in = true` in their `module.toml`; a test in `bold-helperd` compares): each has a
/// preference `module.<name>`, `off` by default. Three came from the author's own hub (ActivityWatch and Screen Time,
/// Home Assistant, token tracking), so BoldOS runs them only for an owner who turns them on. `module.tokens` also
/// gates the owner's own `boldos tokens scan|export|import` (docs/parts/tokens.md). `ssh-keys` can lock the owner out
/// (docs/parts/ssh-keys.md): until it is on, no Mac gets a red line for it.
pub const OPT_IN_MODULES: [&str; 4] = ["home", "qs", "ssh-keys", "tokens"];
/// The preference prefix of an opt-in module.
pub const MODULE_PREFIX: &str = "module.";

/// The modules that change a setting of the owner's daily use (sleep, Remote Login and restart after a power cut, the
/// network name). Under the `personal` preset each runs only when the owner sets `allow.<name> on` (their
/// `module.toml` says `opt_in_presets = ["personal"]`; a test in `bold-helperd` compares). An app's request for one of
/// their settings is shown as declined by the preset until then.
pub const PERSONAL_OPT_IN_MODULES: [&str; 3] = ["boot", "name", "power"];
/// The preference prefix of a module the owner lets run under a preset that leaves it out by default.
pub const ALLOW_PREFIX: &str = "allow.";
/// The values of `allow.<module>`: `off` (the preset leaves it out) or `on`. A move to `on` lets BoldOS change a
/// setting of the owner's daily use, so it is asked (`relaxes`).
pub const ALLOW: [&str; 2] = ["off", "on"];

pub use bold_proto::verb::{personal_default, PERSONAL, PERSONAL_DEFAULTS};

/// Does the owner let the module `name` run under a preset that leaves it out (`allow.<name>` is `on`)?
pub fn allowed(decisions: &Value, name: &str) -> bool {
    spec(&format!("{ALLOW_PREFIX}{name}")).is_some_and(|p| value(decisions, &p) == "on")
}

/// Has the owner turned the opt-in module `name` on?
pub fn module_on(decisions: &Value, name: &str) -> bool {
    spec(&format!("{MODULE_PREFIX}{name}")).is_some_and(|p| value(decisions, &p) == "on")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    pub id: String,
    pub kind: Kind,
    pub default: &'static str,
    pub doc: &'static str,
}

/// `remote-login`: `on` (BoldOS keeps Remote Login on and checks it, the default since v0.1) or `unmanaged` (BoldOS
/// does not turn it on and does not check it; it never turns it off either).
pub const REMOTE_LOGIN: [&str; 2] = ["unmanaged", "on"];

/// The values of `update.auto`: `off` (an update waits for `boldos update apply`) or `apply` (helperd applies it).
pub const UPDATE_AUTO: [&str; 2] = ["off", "apply"];

/// The values of `apps.auto-upgrade`: `off`, or `tier1` (helperd runs each upgrade that asks for nothing new).
pub const APPS_AUTO: [&str; 2] = ["off", "tier1"];

/// The values of `energy.locate`.
pub const ENERGY_LOCATE: [&str; 2] = ["off", "ip"];

/// The values of `net.repair`: `off`, or `dry` (look, and write down what a repair would do).
pub const NET_REPAIR: [&str; 2] = ["off", "dry"];

/// The values of `autoclean.mode`, from the one that deletes least: `off` (nothing on its own, no proposals), `propose`
/// (only proposals), `clear-wins` (the clear wins and the free-space band's rules go unasked), `idle` (also whole dirs
/// idle `autoclean.idle-hours` at moderate free space). A move to a later value is asked.
pub const AUTOCLEAN_MODES: [&str; 4] = ["off", "propose", "clear-wins", "idle"];
/// The values of `autoclean.urgent`: under low and critical free space, `propose` past the clear wins, or `rank`
/// (whole dirs past the idle rule go unasked, best rank first).
pub const AUTOCLEAN_URGENT: [&str; 2] = ["propose", "rank"];
/// `auto` for `autoclean.low-gb`: this percent of the data volume, at least `AUTOCLEAN_LOW_MIN_GB`, at most
/// `AUTOCLEAN_LOW_CAP_GB`; `autoclean.plenty-gb` the same with the `PLENTY` numbers (`docs/parts/disk.md`).
pub const AUTOCLEAN_LOW_PCT: u64 = 5;
pub const AUTOCLEAN_LOW_MIN_GB: u64 = 25;
pub const AUTOCLEAN_LOW_CAP_GB: u64 = 100;
pub const AUTOCLEAN_PLENTY_PCT: u64 = 8;
pub const AUTOCLEAN_PLENTY_MIN_GB: u64 = 50;
pub const AUTOCLEAN_PLENTY_CAP_GB: u64 = 160;

/// A cleanup class preference (`cleanup.<class>`): `ask` (each delete is asked) or `free`.
pub const CLEANUP_PREFIX: &str = "cleanup.";
pub const CLEANUP: [&str; 2] = ["ask", "free"];

/// The cleanup classes that are free by default: their files can be made again (floor rule 4). The disk lane
/// (R1.4) owns the class names (`bold_helperd::disk::CLASSES`, whose test checks this list); every other class is
/// `ask` by default.
pub const CLEANUP_FREE: [&str; 3] = ["build-output", "caches", "simulators"];

/// The most a slot `auto` can be (`relaxes` compares against it): the largest of the RAM table's floors or ceilings.
fn max_slots_auto(pick: fn((u64, u32, u32)) -> u32) -> i64 {
    let (sf, sc) = bold_proto::room::SLOTS_SMALL;
    let small = pick((0, sf, sc));
    let most = bold_proto::room::SLOTS_BY_RAM_GB
        .into_iter()
        .map(pick)
        .fold(small, u32::max);
    i64::from(most)
}

/// The fixed preferences, in the order `prefs` lists them. `cleanup.<class>` preferences come after these.
pub fn fixed() -> Vec<Spec> {
    let mut list = vec![
        Spec {
            id: "ask".into(),
            kind: Kind::Choice(&crate::policy::ASK_LEVELS),
            default: "default",
            doc: "The ask level: what a call by an agent must ask the owner about (policy::ASK_DEFAULT)",
        },
        Spec {
            id: "remote-login".into(),
            kind: Kind::Choice(&REMOTE_LOGIN),
            default: "on",
            doc: "on: BoldOS keeps Remote Login on and checks it; unmanaged: BoldOS leaves it to the owner and never turns it off",
        },
        Spec {
            id: "backup-stale-days".into(),
            kind: Kind::Days(1, 365),
            default: "7",
            doc: "A Time Machine backup older than this many days is a warning (red when the backup choice is Time Machine)",
        },
        // R1.8 admission (docs/parts/room.md). The disk lines of `room`, and the slot floor and ceiling of `boldos slot`.
        Spec {
            id: "room.low-disk-gb".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 4096,
                auto_min: 0,
                auto_as: bold_proto::room::LOW_DISK_CAP_GB as i64,
                relax_up: false,
            },
            default: AUTO,
            doc: "room says LOW-DISK below this many GB free on the data volume; auto: 15% of the volume, at most 50 GB",
        },
        Spec {
            id: STOP_DISK.into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 4096,
                auto_min: 0,
                auto_as: bold_proto::room::STOP_DISK_CAP_GB as i64,
                relax_up: false,
            },
            default: AUTO,
            doc: "room says STOP, and no heavy job starts, below this many GB free; auto: 5% of the volume, at most 15 GB",
        },
        Spec {
            id: "slot.floor".into(),
            kind: Kind::Auto {
                lo: 0,
                hi: i64::from(bold_proto::room::MAX_SLOTS),
                auto_min: 1,
                auto_as: max_slots_auto(|(_, f, _)| f),
                relax_up: true,
            },
            default: AUTO,
            doc: "boldos slot: this many heavy jobs start whatever room says (not below the STOP disk line); auto: 1 below 32 GB of RAM, else 2",
        },
        Spec {
            id: "slot.ceiling".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: i64::from(bold_proto::room::MAX_SLOTS),
                auto_min: 1,
                auto_as: max_slots_auto(|(_, _, c)| c),
                relax_up: true,
            },
            default: AUTO,
            doc: "boldos slot: at most this many heavy jobs at once; auto: 2 below 32 GB of RAM, 3 below 64 GB, else 4",
        },
        // docs/parts/disk.md, "Time Machine": `boldos disk tm exclude` is asked unless this is `free`.
        Spec {
            id: "backup.exclude-regenerable".into(),
            kind: Kind::Choice(&CLEANUP),
            default: "ask",
            doc: "ask: each boldos disk tm exclude (a regenerable place out of Time Machine) is asked; free: it is not",
        },
        // docs/parts/services.md: parts of macOS that the owner can turn off. `on` leaves each as macOS has it.
        Spec {
            id: "services.siri".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "off: Siri is off for the owner, and does not answer to its key or its name; on: as macOS has it",
        },
        Spec {
            id: "services.handoff".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "off: no Handoff and no shared clipboard with the owner's other devices; on: as macOS has it",
        },
        Spec {
            id: "services.airdrop".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "off: no device can send this Mac a file with AirDrop; on: as macOS has it",
        },
        Spec {
            id: "services.reports".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "off: macOS sends no crash and usage reports to Apple or to app makers; on: as macOS has it",
        },
        // docs/parts/energy.md: the energy sampler and `boldos energy` read these.
        Spec {
            id: "energy.measure".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "on: the energy sampler measures the watts this Mac draws and keeps a per-minute store (counts only); off: it measures nothing",
        },
        Spec {
            id: "energy.cost".into(),
            kind: Kind::Switch,
            default: "off",
            doc: "on: boldos energy estimates the money cost from energy.price, energy.region or a time zone guess; off: it shows kWh only and looks up no price",
        },
        Spec {
            id: "energy.price".into(),
            kind: Kind::Text(TextKind::Price),
            default: AUTO,
            doc: "the price of one kWh, for example 0.15 (with energy.currency); auto: from energy.region, then a guess from this Mac's time zone",
        },
        Spec {
            id: "energy.currency".into(),
            kind: Kind::Text(TextKind::Currency),
            default: AUTO,
            doc: "the currency of energy.price, for example USD or EUR; auto: that of the price table that is used",
        },
        Spec {
            id: "energy.region".into(),
            kind: Kind::Text(TextKind::Region),
            default: AUTO,
            doc: "where this Mac is, for the price table: US-TX, US, DE, EU; auto: a guess from this Mac's time zone and locale",
        },
        Spec {
            id: "energy.locate".into(),
            kind: Kind::Choice(&ENERGY_LOCATE),
            default: "off",
            doc: "ip: one HTTPS lookup of this Mac's public address finds the country and region for the price (the address goes to a third party; the answer is kept 30 days); off: no lookup",
        },
        // docs/parts/cpu.md: the CPU ledger (`bold-cpu`, a row of the root supervisor tree) reads this one.
        Spec {
            id: "cpu.ledger".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "on: the CPU ledger records which process, coalition or the kernel used every busy CPU-second (names and numbers, no text); off: it idles and records nothing",
        },
        // docs/parts/cpu.md, "Power hogs": `bold-cpu` reads this one too. It notes; nothing is alerted or acted on.
        Spec {
            id: "energy.hogs".into(),
            kind: Kind::Switch,
            default: "off",
            doc: "on: the CPU ledger notes a power hog, an app that draws far over its usual watts for an hour (boldos energy apps lists them; nothing is alerted, restarted or quit); off (the default): it notes none",
        },
        // docs/parts/tcc.md: the consent-prompt watcher (`boldos tcc run`, a row of the root supervisor tree) reads this one.
        Spec {
            id: "tcc.watch".into(),
            kind: Kind::Switch,
            default: "off",
            doc: "on: the watcher reads tccd's log and records each consent prompt (TCC), the program it is for, how long it waited and how it was answered; off (the default): it idles and records nothing",
        },
        // docs/parts/net.md: the network row (`boldos net run`, in the root supervisor tree) reads this one.
        Spec {
            id: "net.repair".into(),
            kind: Kind::Choice(&NET_REPAIR),
            default: "off",
            doc: "dry: every two minutes a row asks whether this Mac is online (one page of Apple's, then Cloudflare or Quad9), and writes down a lost network and the repair it would do; off (the default): it asks nothing. No repair is built yet",
        },
        // docs/parts/battery.md: `boldos battery run` (a root LaunchDaemon on a laptop) and `boldos battery` read these.
        Spec {
            id: "battery.limit".into(),
            kind: Kind::Text(TextKind::ChargeLimit),
            default: "80",
            doc: "the charge a plugged-in MacBook is held at, 50 to 100 (default 80); off: BoldOS never limits charging. A desktop ignores it. auto means 80",
        },
        Spec {
            id: "battery.sail".into(),
            kind: Kind::Days(1, 20),
            default: "5",
            doc: "how many points the charge may fall below battery.limit before charging resumes (the sailing band, a whole number from 1 to 20)",
        },
        Spec {
            id: "battery.max-temp".into(),
            kind: Kind::Days(30, 50),
            default: "40",
            doc: "charging pauses above this battery temperature in degrees C and resumes 3 degrees below it (a whole number from 30 to 50)",
        },
        // docs/parts/low-battery.md: `boldos battery low` (a row of the root supervisor tree on each laptop) reads these.
        Spec {
            id: "battery.low".into(),
            kind: Kind::Switch,
            default: "on",
            doc: "on: a laptop whose battery falls past 20% and 10%, also behind a charger that is too weak, tells every live agent-deck session, with the time that is left, and sleeps at battery.sleep-at; off: neither. A desktop ignores it",
        },
        Spec {
            id: "battery.sleep-at".into(),
            kind: Kind::Text(TextKind::SleepAt),
            default: "5",
            doc: "the charge at which a laptop whose battery falls goes to sleep when nobody is using it, 1 to 15 (default 5); off: BoldOS never puts it to sleep. auto means 5",
        },
        // docs/parts/modules.md ("Presets and chassis", `laptop_use`) and docs/hardware.md: modules read it.
        Spec {
            id: "laptop.use".into(),
            kind: Kind::Text(TextKind::LaptopUse),
            default: AUTO,
            doc: "how this MacBook is used: stationary (it stays plugged in and runs as a server) or portable (it travels with you); auto: portable. A desktop ignores it. A module that lists laptop_use runs only for a match",
        },
        // docs/parts/disk.md, "Never touch": the disk worker reads it at every report, plan, delete and auto list.
        Spec {
            id: NEVER_TOUCH.into(),
            kind: Kind::Text(TextKind::Paths),
            default: "none",
            doc: "paths BoldOS never walks, sizes, cleans, excludes from Spotlight or checks for open files, joined by : (for example ~/git:~/archive); none: only the built-in rule (never another volume, never /Volumes). Taking a path out is asked, and so is adding a whole top-level or home folder",
        },
        // docs/parts/disk.md, "The daily report": it only reads, so neither value asks less.
        Spec {
            id: DAILY_REPORT.into(),
            kind: Kind::Switch,
            default: "on",
            doc: "on: once a day helperd makes the disk report by itself (on AC power, at low priority, best when the Mac is quiet), so boldos disk can say what grew; it deletes nothing and sends nothing; off: only a boldos disk run leaves a point to compare with",
        },
        // docs/parts/sim.md: the CLI reads it (read-only) for `boldos sim clean`.
        Spec {
            id: "sim.clean-days".into(),
            kind: Kind::Days(1, 365),
            default: "2",
            doc: "boldos sim clean deletes a simulator that boldos sim run left behind (its run ended) after this many days",
        },
        // docs/parts/update.md, "Automatic updates" (the owner's decision, 2026-12-19): helperd reads these at each
        // tick of its feed check (`bold_helperd::auto`). Turning either mode on makes BoldOS ask less: it is asked.
        Spec {
            id: "update.auto".into(),
            kind: Kind::Choice(&UPDATE_AUTO),
            default: "off",
            doc: "apply: when the periodic signed-feed check finds a newer release, helperd runs update.apply itself (the same checks, soak and rollback); off: a newer release waits for boldos update apply",
        },
        Spec {
            id: "update.check-minutes".into(),
            kind: Kind::Days(1, 10080),
            default: "1440",
            doc: "how often helperd checks the signed feed and each app channel, in minutes (a whole number from 1 to 10080; 1440 is once a day). A change takes effect at the next tick, with no restart",
        },
        // docs/parts/disk.md, "Proposals": what the automatic cleanup may delete without asking. `boldos disk proposals`
        // shows each candidate's verdict under these. The owner asked for automatic cleanup (2026-12-20); the open
        // questions to the owner each have a preference here, so an answer is a one-line change.
        Spec {
            id: "autoclean.mode".into(),
            kind: Kind::Choice(&AUTOCLEAN_MODES),
            default: "off",
            doc: "clear-wins: build output that builds itself again goes without asking when it is a clear win (a leftover, its worktree or branch gone, its worktree clean and pushed, or long idle) or when free space is low; propose: only list them (boldos disk proposals); idle: also whole dirs idle autoclean.idle-hours; off: nothing. No mode runs a tool's own prune (brew, go, uv, pnpm, tart): boldos only proposes it",
        },
        Spec {
            id: "autoclean.idle-hours".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 8760,
                auto_min: 72,
                auto_as: 72,
                relax_up: false,
            },
            default: "72",
            doc: "a whole cargo target dir or Xcode build output idle this many hours may go when free space is low (or always with autoclean.mode idle)",
        },
        Spec {
            id: "autoclean.dead-days".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 365,
                auto_min: 14,
                auto_as: 14,
                relax_up: false,
            },
            default: "14",
            doc: "build output idle this many days is a clear win (rule CW4)",
        },
        Spec {
            id: "autoclean.lane-done".into(),
            kind: Kind::Choice(&SWITCH),
            default: "on",
            doc: "on: the build output of a linked git worktree that is clean and pushed, idle autoclean.lane-done-hours, is a clear win (rule CW3); off: it is not",
        },
        Spec {
            id: "autoclean.lane-done-hours".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 8760,
                auto_min: 72,
                auto_as: 72,
                relax_up: false,
            },
            default: "72",
            doc: "how long the worktree's build output must be idle for rule CW3",
        },
        Spec {
            id: "autoclean.agent-expendable".into(),
            kind: Kind::Choice(&SWITCH),
            default: "on",
            doc: "on: a call with no approval (the owner's agent) may mark expendable a place whose class disk clean frees without asking; a mark made with an approval still outranks it; off: every expendable mark is asked",
        },
        Spec {
            id: "autoclean.run-gb".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 4096,
                auto_min: 100,
                auto_as: 100,
                relax_up: true,
            },
            default: "100",
            doc: "one automatic pass deletes at most this many GB (about a week of growth on a busy Mac); auto: 100",
        },
        Spec {
            id: "autoclean.day-gb".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 16384,
                auto_min: 300,
                auto_as: 300,
                relax_up: true,
            },
            default: "300",
            doc: "the automatic cleanup deletes at most this many GB in 24 hours; auto: 300",
        },
        Spec {
            id: "autoclean.max-wait-hours".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 8760,
                auto_min: 24,
                auto_as: 24,
                relax_up: false,
            },
            default: "24",
            doc: "quiet-only cleanup that waited this many hours for a quiet Mac runs anyway, on AC power, throttled; auto: 24",
        },
        Spec {
            id: "autoclean.urgent".into(),
            kind: Kind::Choice(&AUTOCLEAN_URGENT),
            default: "rank",
            doc: "rank: when free space is below autoclean.low-gb, whole dirs idle autoclean.idle-hours go without asking, best rank first (below room.stop-disk-gb, idle 1 hour); propose: they are only proposed",
        },
        Spec {
            id: "autoclean.low-gb".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 4096,
                auto_min: AUTOCLEAN_LOW_MIN_GB as i64,
                auto_as: AUTOCLEAN_LOW_CAP_GB as i64,
                relax_up: true,
            },
            default: AUTO,
            doc: "free space below this many GB is low for the automatic cleanup; auto: 5% of the volume, at least 25, at most 100",
        },
        Spec {
            id: "autoclean.plenty-gb".into(),
            kind: Kind::Auto {
                lo: 1,
                hi: 8192,
                auto_min: AUTOCLEAN_PLENTY_MIN_GB as i64,
                auto_as: AUTOCLEAN_PLENTY_CAP_GB as i64,
                relax_up: true,
            },
            default: AUTO,
            doc: "free space at or above this many GB is plenty (only clear wins go); a pass that started low stops here; auto: 8% of the volume, at least 50, at most 160",
        },
        Spec {
            id: "apps.auto-upgrade".into(),
            kind: Kind::Choice(&APPS_AUTO),
            default: "off",
            doc: "default: tier1 when update.auto is apply, else off; an owner's choice is kept. tier1: after a BoldOS update commits, and at each feed check, helperd runs app.upgrade for each installed app whose catalogue pin moved, when the upgrade asks for nothing more than the install has; off: boldos app upgrade <id> is a person's step",
        },
    ];
    list.extend(PERSONAL_OPT_IN_MODULES.map(|m| Spec {
        id: format!("{ALLOW_PREFIX}{m}"),
        kind: Kind::Choice(&ALLOW),
        default: "off",
        doc: match m {
            "boot" => "personal preset only. on: the boot module runs: Remote Login on (unless remote-login is unmanaged) and restart after a power failure; off: BoldOS changes neither",
            "name" => "personal preset only. on: the name module sets LocalHostName to setup's name answer; off: BoldOS never renames this Mac",
            "power" => "personal preset only. on: the power module stops system and disk sleep on AC power (a laptop on battery still sleeps); off: BoldOS never changes sleep",
            _ => "personal preset only. on: BoldOS runs this module; off: it never runs",
        },
    }));
    list.extend(OPT_IN_MODULES.map(|m| Spec {
        id: format!("{MODULE_PREFIX}{m}"),
        kind: Kind::Switch,
        default: "off",
        doc: match m {
            "home" => "on: BoldOS runs the home module, which detects Home Assistant, Homebridge, Mosquitto and Zigbee2MQTT (it changes nothing); off: it never runs",
            "qs" => "on: BoldOS runs the qs module, which detects ActivityWatch, Screen Time and other quantified-self tools (it reads no recorded data); off: it never runs",
            "ssh-keys" => "on: BoldOS checks that Remote Login takes keys only; boldos module repair ssh-keys sets it, and boldos confirm keeps it; off: BoldOS does not check it, and a setting it made stays",
            "tokens" => "on: the owner's boldos tokens scan counts agent tokens from Claude Code and Codex transcripts (counts only, never text), and the tokens module checks they exist; off: neither runs",
            _ => "on: BoldOS runs this module; off: it never runs",
        },
    }));
    list
}

/// The preference with this id, or None. `cleanup.<class>` takes any plain class id.
pub fn spec(id: &str) -> Option<Spec> {
    if let Some(class) = id.strip_prefix(CLEANUP_PREFIX) {
        let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
        if class.is_empty() || class.len() > 40 || !class.bytes().all(ok) {
            return None;
        }
        return Some(Spec {
            id: id.to_string(),
            kind: Kind::Choice(&CLEANUP),
            default: if CLEANUP_FREE.contains(&class) {
                "free"
            } else {
                "ask"
            },
            doc: "ask: each delete of this class is asked; free: BoldOS deletes it when the owner runs a cleanup",
        });
    }
    fixed().into_iter().find(|p| p.id == id)
}

/// Is the value one the preference takes?
pub fn check_value(p: &Spec, v: &str) -> Result<(), String> {
    match p.kind {
        Kind::Switch if SWITCH.contains(&v) => Ok(()),
        Kind::Switch => Err(format!("{} takes off or on", p.id)),
        Kind::Choice(list) if list.contains(&v) => Ok(()),
        Kind::Choice(list) => Err(format!("{} takes one of: {}", p.id, list.join(", "))),
        Kind::Days(lo, hi) => match v.parse::<i64>() {
            Ok(n) if (lo..=hi).contains(&n) && !v.starts_with('0') => Ok(()),
            _ => Err(format!("{} takes a whole number from {lo} to {hi}", p.id)),
        },
        Kind::Text(_) if v == AUTO => Ok(()),
        Kind::Text(k) if check_text(k, v) => Ok(()),
        Kind::Text(k) => Err(format!(
            "{} takes {AUTO} or {}",
            p.id,
            match k {
                TextKind::Price => "a price such as 0.15 (above 0, at most 10, up to 4 decimals)",
                TextKind::Currency => "a currency code such as USD",
                TextKind::Region => "a region such as US-TX, DE or EU",
                TextKind::ChargeLimit => "off or a whole number from 50 to 100",
                TextKind::SleepAt => "off or a whole number from 1 to 15",
                TextKind::LaptopUse => "stationary or portable",
                TextKind::Paths =>
                    "none, or paths joined by : (each /… or ~/…, no . or .. part, no \" \\ { }, at most 32 and 4096 bytes)",
            }
        )),
        Kind::Auto { lo, hi, .. } => match auto_number(v) {
            Some(None) => Ok(()),
            Some(Some(n)) if (lo..=hi).contains(&n) => Ok(()),
            _ => Err(format!(
                "{} takes {AUTO} or a whole number from {lo} to {hi}",
                p.id
            )),
        },
    }
}

/// `auto` is Some(None); a whole number (no sign, no leading zero) is Some(Some(n)); anything else is None.
fn auto_number(v: &str) -> Option<Option<i64>> {
    if v == AUTO {
        return Some(None);
    }
    let digits = !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit());
    (digits && (v == "0" || !v.starts_with('0')))
        .then(|| v.parse::<i64>().ok().map(Some))
        .flatten()
}

/// A preference's value as text: the owner's, else the default ("" for an unknown id).
pub fn text(state: &Path, id: &str) -> String {
    spec(id)
        .map(|p| value(&read(state), &p))
        .unwrap_or_default()
}

/// A number preference: the owner's number, else `auto_as` (for an `Auto` kind) or the default's number; 0 for an
/// unknown id.
pub fn number(state: &Path, id: &str) -> u64 {
    let Some(p) = spec(id) else { return 0 };
    let d = read(state);
    let n = match p.kind {
        Kind::Auto { auto_as, .. } => amount(&d, &p).unwrap_or(auto_as),
        _ => value(&d, &p).parse::<i64>().unwrap_or(0),
    };
    u64::try_from(n).unwrap_or(0)
}

/// An `Auto` preference's number, or None for `auto` (and for a value it does not take).
pub fn amount(decisions: &Value, p: &Spec) -> Option<i64> {
    match p.kind {
        Kind::Auto { lo, hi, .. } => auto_number(&value(decisions, p))
            .flatten()
            .filter(|n| (lo..=hi).contains(n)),
        _ => None,
    }
}

/// `amount` by id; None for an unknown one.
pub fn amount_of(decisions: &Value, id: &str) -> Option<i64> {
    spec(id).and_then(|p| amount(decisions, &p))
}

/// Does the move from `old` to `new` make BoldOS ask less, or open more (floor rule 3)? Then it is asked.
pub fn relaxes(p: &Spec, old: &str, new: &str) -> bool {
    match p.kind {
        Kind::Choice(list) => {
            let at = |v: &str| list.iter().position(|x| *x == v);
            matches!((at(old), at(new)), (Some(a), Some(b)) if b > a)
        }
        // Taking a path out of the never-touch list lets BoldOS walk it again: asked. Adding one is not, unless it is
        // so wide that it turns the reports and the cleanup off (`wide_path`).
        Kind::Text(TextKind::Paths) => {
            let (old, new) = (paths_of(old), paths_of(new));
            old.iter().any(|p| !new.contains(p))
                || new.iter().any(|p| !old.contains(p) && wide_path(p))
        }
        Kind::Days(..) | Kind::Switch | Kind::Text(_) => false,
        Kind::Auto {
            auto_min,
            auto_as,
            relax_up,
            ..
        } => {
            // What `auto` is on this Mac is not known here: each side counts as the end of its range that asks.
            let at = |v: &str, auto: i64| auto_number(v).map(|n| n.unwrap_or(auto));
            let up = at(new, auto_as) > at(old, auto_min);
            let down = at(new, auto_min) < at(old, auto_as);
            let known = auto_number(old).is_some() && auto_number(new).is_some();
            known && old != new && (((relax_up || p.id == STOP_DISK) && up) || (!relax_up && down))
        }
    }
}

pub fn path(state: &Path) -> PathBuf {
    state.join("decisions.json")
}

/// The decisions file, or an empty object when it is absent. Err: it is damaged (`store::load_choices`).
pub fn load(state: &Path) -> Result<Value, String> {
    crate::store::load_choices(&path(state)).map(|d| seeded(state, d))
}

/// `load` for a reader that only shows or follows a value: a damaged file reads as empty, with one line in the log. No
/// write and no delete goes by it.
pub fn read(state: &Path) -> Value {
    static SAID: AtomicBool = AtomicBool::new(false);
    load(state)
        .inspect(|_| SAID.store(false, Ordering::Relaxed))
        .unwrap_or_else(|e| {
            if !SAID.swap(true, Ordering::Relaxed) {
                bold_proto::logeln!("bold-helperd: the preferences read as the defaults: {e}");
            }
            seeded(state, None)
        })
}

/// Before the first setup the file has no `preset`: the one the install seeded in `<state>/preset` stands in
/// (`status_file::preset_in`), so the preset's defaults hold from the first boot. With no seed file nothing is added.
fn seeded(state: &Path, d: Option<Value>) -> Value {
    let mut d = d.unwrap_or_else(|| obj(vec![]));
    if d.field("preset").is_none() && state.join("preset").is_file() {
        d.set("preset", s(&crate::status_file::preset_in(state)));
    }
    d
}

/// The owner's never-touch paths. Err when nobody can say what they are: then no walk and no delete starts.
pub fn never_touch(state: &Path) -> Result<Vec<String>, String> {
    let d = load(state)?;
    let Some(v) = d.get("prefs").and_then(|m| m.get(NEVER_TOUCH)) else {
        return Ok(vec![]);
    };
    let v = v.as_str().unwrap_or_default();
    let p = spec(NEVER_TOUCH).ok_or("no such preference")?;
    check_value(&p, v).map_err(|e| crate::store::damaged(&path(state), &e))?;
    Ok(paths_of(v))
}

/// How this MacBook is used, from `laptop.use`: `stationary` only when the owner said so, else `portable` (`auto` is
/// portable: the safe default, nothing held and nothing changed). Whether this Mac is a laptop is the caller's question.
pub fn laptop_use(decisions: &Value) -> &'static str {
    match spec("laptop.use").map(|p| value(decisions, &p)).as_deref() {
        Some("stationary") => "stationary",
        _ => "portable",
    }
}

/// `apps.auto-upgrade` follows `update.auto` until the owner sets it: an owner who chose `update.auto apply` takes each
/// signed release by itself, and a release carries its apps' pins, so its tier-1 upgrades come with that choice.
pub const APPS_AUTO_ID: &str = "apps.auto-upgrade";

/// The default in force for `p`: `tier1` for `apps.auto-upgrade` when the owner set `update.auto apply`; under the
/// `personal` preset its default (`personal_default`: `ask` for every `cleanup.<class>`, and `PERSONAL_DEFAULTS`); else
/// `p.default`.
pub fn default_in(decisions: &Value, p: &Spec) -> &'static str {
    let own = |id: &str| decisions.get("prefs").and_then(|m| m.str_of(id));
    if p.id == APPS_AUTO_ID && own("update.auto").as_deref() == Some("apply") {
        return "tier1";
    }
    if decisions.str_of("preset").as_deref() == Some(PERSONAL) {
        if let Some(v) = personal_default(&p.id) {
            return v;
        }
    }
    p.default
}

/// A preference's value: the owner's, else the default in force (`default_in`).
pub fn value(decisions: &Value, p: &Spec) -> String {
    decisions
        .get("prefs")
        .and_then(|m| m.str_of(&p.id))
        .unwrap_or_else(|| default_in(decisions, p).to_string())
}

/// The two automatic modes in force, as each channel status carries them (`channel::write_status` in bold-helperd): an
/// app can report them.
pub fn auto_modes(state: &Path) -> Value {
    let d = read(state);
    let mode = |id: &str| s(&value(&d, &spec(id).expect("a fixed preference")));
    obj(vec![
        ("update", mode("update.auto")),
        ("apps", mode(APPS_AUTO_ID)),
    ])
}

/// The ask level in force (`policy::asks` takes it).
pub fn ask_level(state: &Path) -> String {
    let p = spec("ask").expect("ask is a fixed preference");
    value(&read(state), &p)
}

/// Set or delete a key of an object member of `v` (`prefs`, `needs`), making the member when absent and dropping it
/// when it becomes empty.
pub fn set_in(v: &mut Value, member: &str, key: &str, val: Option<Value>) {
    let mut m = v.get(member).cloned().unwrap_or_else(|| obj(vec![]));
    if let Value::Obj(kv) = &mut m {
        kv.retain(|(k, _)| k != key);
        if let Some(x) = val {
            kv.push((key.to_string(), x));
        }
        if kv.is_empty() {
            // No empty member: a rollback leaves the file as it was.
            if let Value::Obj(top) = v {
                top.retain(|(k, _)| k != member);
            }
            return;
        }
    }
    v.set(member, m);
}

/// Read, change and write the decisions file (0644, atomic): the only function that writes it, one caller at a time. A
/// damaged file is refused.
pub fn update(state: &Path, f: impl FnOnce(&mut Value)) -> std::io::Result<()> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _w = crate::lock(&WRITE);
    let mut d = load(state).map_err(std::io::Error::other)?;
    f(&mut d);
    crate::store::write_json(&path(state), &d, 0o644)
}

/// Record a preference. A value equal to the default in force (`default_in`: the preset's) removes the key, so the
/// file holds only the owner's choices. One whose default moves is always kept, so an owner's answer holds:
/// `apps.auto-upgrade` (it follows `update.auto`), and each that the `personal` preset changes. Returns the value before.
pub fn set(state: &Path, p: &Spec, v: &str, at: &str) -> std::io::Result<String> {
    let mut old = String::new();
    update(state, |d| {
        old = value(d, p);
        let moves = p.id == APPS_AUTO_ID || personal_default(&p.id).is_some_and(|x| x != p.default);
        let keep = v != default_in(d, p) || moves;
        set_in(d, "prefs", &p.id, keep.then(|| s(v)));
        set_in(d, "prefs_at", &p.id, keep.then(|| s(at)));
    })?;
    Ok(old)
}

/// Write the decisions of a `setup.apply`. The owner's preferences and needs answers of this moment stay: they are put
/// in `decisions` too.
pub fn carry(state: &Path, decisions: &mut Value) -> std::io::Result<()> {
    update(state, |d| {
        for k in ["prefs", "prefs_at", "needs"] {
            if let Some(v) = d.get(k) {
                decisions.set(k, v.clone());
            }
        }
        *d = decisions.clone();
    })
}

/// Every preference the owner set, then the default ones, as `prefs` lists them.
pub fn all(decisions: &Value) -> Vec<Spec> {
    let mut list = fixed();
    let mut classes: Vec<String> = CLEANUP_FREE.iter().map(|c| c.to_string()).collect();
    if let Some(kv) = decisions.get("prefs").and_then(Value::as_obj) {
        for (k, _) in kv {
            if let Some(c) = k.strip_prefix(CLEANUP_PREFIX) {
                if !classes.iter().any(|x| x == c) {
                    classes.push(c.to_string());
                }
            }
        }
    }
    list.extend(
        classes
            .iter()
            .filter_map(|c| spec(&format!("{CLEANUP_PREFIX}{c}"))),
    );
    list
}

/// `verify`: one info line per preference that differs from BoldOS's default: "your choice", never a failure.
pub fn verify_lines(state: &Path) -> Vec<VerifyLine> {
    let d = read(state);
    all(&d)
        .iter()
        .filter_map(|p| {
            let v = value(&d, p);
            let def = default_in(&d, p);
            (v != def).then(|| VerifyLine {
                module: "prefs".into(),
                check: p.id.clone(),
                want: "info".into(),
                got: v,
                ok: true,
                detail: format!(
                    "your choice; the BoldOS default is {def} (boldos prefs set {} {def})",
                    p.id
                ),
                ..Default::default()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `disk.never-touch` (own-Mac B4): absolute or `~/` paths joined by `:`, no `.`/`..`, no repeats, at most 32.
    /// Adding a path is not asked, unless it is very wide; taking one out lets BoldOS walk it again, so it is.
    #[test]
    fn never_touch_takes_checked_paths_and_taking_one_out_is_asked() {
        let p = spec(NEVER_TOUCH).unwrap();
        for ok in [
            "none",
            "~/git",
            "~/git:~/di-archive:/Users/me/analytics",
            "/opt/x",
        ] {
            assert!(check_value(&p, ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "git", "~", "~/", "~/git:", "/a/../b", "/a/./b", "~/a:~/a", "/a//b", "/a\tb",
        ] {
            assert!(check_value(&p, bad).is_err(), "{bad}");
        }
        let many: Vec<String> = (0..=NEVER_MAX).map(|i| format!("/a{i}")).collect();
        assert!(check_value(&p, &many.join(":")).is_err());
        assert_eq!(paths_of("none"), Vec::<String>::new());
        assert_eq!(paths_of("~/git:/opt/x"), ["~/git", "/opt/x"]);
        assert!(!relaxes(&p, "none", "~/git"), "adding is not asked");
        assert!(!relaxes(&p, "~/git", "~/git:~/b"));
        assert!(relaxes(&p, "~/git:~/b", "~/git"), "taking one out is asked");
        assert!(relaxes(&p, "~/git", "none"));
        for wide in [
            "/Users",
            "/users/me",
            "/Library",
            "/System/Volumes/Data",
            "/System/Volumes/Data/Users/me",
        ] {
            assert!(check_value(&p, wide).is_ok(), "{wide}");
            assert!(relaxes(&p, "~/git", &format!("~/git:{wide}")), "{wide}");
            assert!(
                !relaxes(&p, wide, &format!("{wide}:~/git")),
                "{wide} is there already"
            );
        }
        for narrow in [
            "/Users/me/git",
            "/opt/x",
            "/System/Volumes/Data/Users/me/git",
        ] {
            assert!(!relaxes(&p, "none", narrow), "{narrow}");
        }
    }

    /// A value that a preference takes also passes the verb table, which sees it first (`US-TX` and `~/git` did not,
    /// until 2026-12-22). What would break the shell reader of `decisions.json` (`pref_get`) passes neither.
    #[test]
    fn a_value_a_preference_takes_passes_the_verb_table() {
        let v = bold_proto::verb::find("prefs.set").unwrap();
        let sent = |id: &str, val: &str| {
            let args = obj(vec![("pref", s(id)), ("value", s(val))]);
            bold_proto::verb::validate_args(v, &args).is_ok()
        };
        let taken = |id: &str, val: &str| check_value(&spec(id).unwrap(), val).is_ok();
        for (id, val) in [
            ("energy.region", "US-TX"),
            ("energy.currency", "USD"),
            ("energy.price", "0.15"),
            ("battery.limit", "85"),
            (NEVER_TOUCH, "~/git:/Users/me/My Files, old (2)"),
            (NEVER_TOUCH, "none"),
        ] {
            assert!(taken(id, val) && sent(id, val), "{id} {val}");
        }
        for val in [
            "/a\"b", "/a\\b", "/a{b", "/a}b", "/a\nb", "/a/../b", "/a\u{e9}",
        ] {
            assert!(!taken(NEVER_TOUCH, val) && !sent(NEVER_TOUCH, val), "{val}");
        }
        // 4,096 bytes in all: 20 paths of 200 bytes pass, 21 do not.
        let list = |n: usize| {
            let one = |i: usize| format!("/{i:0199}");
            (0..n).map(one).collect::<Vec<_>>().join(":")
        };
        assert!(taken(NEVER_TOUCH, &list(20)) && sent(NEVER_TOUCH, &list(20)));
        assert!(!taken(NEVER_TOUCH, &list(21)) && !sent(NEVER_TOUCH, &list(21)));
    }

    /// The `auto` numbers come from `bold_proto::room`, which `room` itself uses: `auto_as` is the most `auto` can be,
    /// and each `doc` states the same numbers.
    #[test]
    fn the_auto_prefs_follow_the_admission_constants() {
        use bold_proto::room as r;
        let auto_as = |id: &str| match spec(id).unwrap().kind {
            Kind::Auto { auto_as, .. } => auto_as,
            _ => panic!("{id} is not an auto preference"),
        };
        let doc = |id: &str| spec(id).unwrap().doc;
        assert_eq!(auto_as("room.low-disk-gb"), 50);
        assert_eq!(auto_as("room.stop-disk-gb"), 15);
        assert_eq!((auto_as("slot.floor"), auto_as("slot.ceiling")), (2, 4));
        for (id, pct, cap) in [
            ("room.low-disk-gb", r::LOW_DISK_PCT, r::LOW_DISK_CAP_GB),
            ("room.stop-disk-gb", r::STOP_DISK_PCT, r::STOP_DISK_CAP_GB),
        ] {
            assert_eq!(auto_as(id), cap as i64, "{id}");
            assert!(
                doc(id).contains(&format!("auto: {pct}% of the volume, at most {cap} GB")),
                "{id}"
            );
        }
        let (sf, sc) = r::SLOTS_SMALL;
        assert!(doc("slot.floor").contains(&format!("auto: {sf} below 32 GB")));
        assert!(doc("slot.ceiling").contains(&format!("auto: {sc} below 32 GB")));
        for (gb, f, c) in r::SLOTS_BY_RAM_GB {
            assert!(
                i64::from(f) <= auto_as("slot.floor") && i64::from(c) <= auto_as("slot.ceiling")
            );
            assert!(doc("slot.ceiling").contains(&format!("{gb} GB")), "{gb}");
        }
    }

    #[test]
    fn a_change_that_asks_less_or_opens_more_relaxes() {
        let rl = spec("remote-login").unwrap();
        assert!(
            relaxes(&rl, "unmanaged", "on"),
            "turning a door on is asked"
        );
        assert!(!relaxes(&rl, "on", "unmanaged"));
        let c = spec("cleanup.vm-disk").unwrap();
        assert_eq!(c.default, "ask");
        assert!(relaxes(&c, "ask", "free"), "a wider delete rule is asked");
        assert!(!relaxes(&c, "free", "ask"));
        assert_eq!(spec("cleanup.caches").unwrap().default, "free");
        let d = spec("backup-stale-days").unwrap();
        assert!(!relaxes(&d, "7", "30") && check_value(&d, "30").is_ok());
        assert!(check_value(&d, "0").is_err() && check_value(&d, "07").is_err());
        assert!(spec("cleanup.").is_none() && spec("nope").is_none());
        // R1.8: a lower disk STOP line, or a higher slot floor, admits more and is asked.
        let stop = spec("room.stop-disk-gb").unwrap();
        assert!(relaxes(&stop, "auto", "5") && relaxes(&stop, "20", "auto"));
        // A higher STOP line is also the automatic cleanup's hard floor: it deletes sooner, so it is asked too.
        assert!(relaxes(&stop, "auto", "4096") && relaxes(&stop, "20", "30"));
        assert!(!relaxes(&stop, "20", "20") && !relaxes(&stop, "auto", "auto"));
        let floor = spec("slot.floor").unwrap();
        assert!(relaxes(&floor, "auto", "3") && !relaxes(&floor, "2", "0"));
        assert!(check_value(&floor, "0").is_ok() && check_value(&floor, "auto").is_ok());
        assert!(check_value(&floor, "9").is_err() && check_value(&stop, "0").is_err());
        assert!(check_value(&stop, "015").is_err() && check_value(&stop, "-1").is_err());
    }

    /// What `auto` is depends on the Mac. A move from `auto` counts from the value that asks most, and a move to `auto`
    /// from the one that asks least, so no Mac relaxes without being asked.
    #[test]
    fn a_move_from_or_to_auto_is_asked_when_it_relaxes_on_some_mac() {
        let r = |id: &str, old: &str, new: &str| relaxes(&spec(id).unwrap(), old, new);
        // `auto` is 25 GB on a volume of 500 GB, and 100 GB on one of 2 TB.
        assert!(r("autoclean.low-gb", "auto", "100") && r("autoclean.low-gb", "auto", "26"));
        assert!(r("autoclean.low-gb", "50", "auto") && !r("autoclean.low-gb", "100", "auto"));
        assert!(!r("autoclean.low-gb", "auto", "25"));
        assert!(r("autoclean.plenty-gb", "auto", "160") && !r("autoclean.plenty-gb", "auto", "50"));
        // 1 and 2 below 32 GB of RAM; the ceiling is 1 when the RAM is not known.
        assert!(r("slot.floor", "auto", "2") && !r("slot.floor", "auto", "1"));
        assert!(r("slot.ceiling", "auto", "4") && !r("slot.ceiling", "4", "auto"));
        // A lower line admits more: `auto` can be lower than any number.
        assert!(r("room.low-disk-gb", "5", "auto") && r("room.low-disk-gb", "auto", "49"));
        assert!(!r("room.low-disk-gb", "auto", "50"));
        // The same on every Mac: nothing changed.
        assert!(!r("autoclean.dead-days", "14", "auto") && !r("autoclean.run-gb", "auto", "100"));
        assert!(!r("autoclean.low-gb", "auto", "auto") && !r("room.low-disk-gb", "auto", "auto"));
    }

    #[test]
    fn the_energy_prefs_take_a_price_a_currency_a_region_or_auto() {
        let ok = |id: &str, v: &str| check_value(&spec(id).unwrap(), v).is_ok();
        for v in ["auto", "0.15", "0.1591", "1", "10", "0.0001"] {
            assert!(ok("energy.price", v), "{v}");
        }
        for v in [
            "0", "0.0", "-1", "11", "0.12345", "01", "1e2", ".5", "", "abc",
        ] {
            assert!(!ok("energy.price", v), "{v}");
        }
        assert!(
            ok("energy.currency", "EUR")
                && !ok("energy.currency", "eur")
                && !ok("energy.currency", "EURO")
        );
        for v in ["US", "US-TX", "DE", "EU", "auto"] {
            assert!(ok("energy.region", v), "{v}");
        }
        for v in ["us", "US-", "USA", "US-texas", "D", "US-TX-1"] {
            assert!(!ok("energy.region", v), "{v}");
        }
        assert!(ok("energy.locate", "ip") && !ok("energy.locate", "on"));
        for v in ["auto", "stationary", "portable"] {
            assert!(ok("laptop.use", v), "{v}");
        }
        for v in ["", "both", "Stationary", "on"] {
            assert!(!ok("laptop.use", v), "{v}");
        }
        let d = |v: &str| obj(vec![("prefs", obj(vec![("laptop.use", s(v))]))]);
        assert_eq!(laptop_use(&obj(vec![])), "portable", "auto is portable");
        assert_eq!(laptop_use(&d("stationary")), "stationary");
        assert_eq!(laptop_use(&d("portable")), "portable");
        for v in ["off", "50", "80", "100", "auto"] {
            assert!(ok("battery.limit", v), "{v}");
        }
        for v in ["49", "101", "080", "", "on", "-80", "80.5", "1000"] {
            assert!(!ok("battery.limit", v), "{v}");
        }
        assert_eq!(spec("battery.sail").unwrap().default, "5");
        assert!(ok("battery.sleep-at", "off") && ok("battery.sleep-at", "15"));
        assert!(!ok("battery.sleep-at", "16") && !ok("battery.sleep-at", "0"));
        assert!(ok("battery.max-temp", "45") && !ok("battery.max-temp", "29"));
        // Measuring is on until the owner turns it off; nothing here asks for approval.
        let m = spec("energy.measure").unwrap();
        assert_eq!(m.default, "on");
        assert!(!relaxes(&m, "on", "off") && !relaxes(&m, "off", "on"));
        // The CPU ledger is the same: on by default, one switch, no approval either way.
        let c = spec("cpu.ledger").unwrap();
        assert_eq!(c.default, "on");
        assert!(ok("cpu.ledger", "off") && ok("cpu.ledger", "on"));
        assert!(!ok("cpu.ledger", "auto") && !ok("cpu.ledger", ""));
        assert!(!relaxes(&c, "on", "off") && !relaxes(&c, "off", "on"));
        // Noting power hogs: a switch too, but off until the owner turns it on (2026-12-23), under every preset.
        let h = spec("energy.hogs").unwrap();
        assert_eq!(h.default, "off");
        assert!(ok("energy.hogs", "off") && !ok("energy.hogs", "auto"));
        assert!(!relaxes(&h, "on", "off") && !relaxes(&h, "off", "on"));
        // The TCC watcher too.
        let t = spec("tcc.watch").unwrap();
        assert_eq!(t.default, "off");
        assert!(ok("tcc.watch", "off") && !ok("tcc.watch", "auto"));
        assert!(!relaxes(&t, "on", "off") && !relaxes(&t, "off", "on"));
    }

    /// The personal preset's defaults: each is a value its preference takes, every cleanup class asks, an owner's value
    /// wins, another preset keeps the plain defaults, and `set` keeps only what differs from the preset's default.
    #[test]
    fn the_personal_preset_changes_its_defaults_and_the_owner_still_wins() {
        for (id, v) in PERSONAL_DEFAULTS {
            let p = spec(id).unwrap_or_else(|| panic!("{id} is a preference"));
            assert!(check_value(&p, v).is_ok(), "{id} {v}");
            assert_ne!(p.default, v, "{id}: the personal default differs");
        }
        let personal = obj(vec![("preset", s(PERSONAL))]);
        let server = obj(vec![("preset", s("server"))]);
        let val = |d: &Value, id: &str| value(d, &spec(id).unwrap());
        assert_eq!(val(&personal, "cleanup.caches"), "ask", "a free class asks");
        assert_eq!(val(&personal, "cleanup.vm-disk"), "ask");
        assert_eq!(val(&personal, "energy.measure"), "off");
        assert_eq!(val(&personal, "autoclean.mode"), "propose");
        assert_eq!(val(&personal, "remote-login"), "unmanaged");
        assert_eq!(val(&personal, "update.check-minutes"), "60");
        assert_eq!(
            val(&personal, "cpu.ledger"),
            "on",
            "not in the table: its own default"
        );
        assert_eq!(val(&server, "cleanup.caches"), "free");
        assert_eq!(val(&server, "energy.measure"), "on");
        assert_eq!(val(&obj(vec![]), "autoclean.mode"), "off");
        assert_eq!(val(&server, "autoclean.mode"), "off");
        let own = obj(vec![
            ("preset", s(PERSONAL)),
            ("prefs", obj(vec![("cleanup.caches", s("free"))])),
        ]);
        assert_eq!(
            val(&own, "cleanup.caches"),
            "free",
            "the owner's value wins"
        );

        let dir = std::env::temp_dir().join(format!("prefs-personal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The install's seed stands in for setup's `preset` before the first setup.
        assert_eq!(read(&dir).str_of("preset"), None, "no seed: nothing added");
        std::fs::write(dir.join("preset"), "personal\n").unwrap();
        assert_eq!(read(&dir).str_of("preset").as_deref(), Some(PERSONAL));
        assert_eq!(text(&dir, "energy.measure"), "off");
        // The class's default differs between the presets, so the owner's answer is kept also when it equals the default.
        let caches = spec("cleanup.caches").unwrap();
        set(&dir, &caches, "free", "t").unwrap();
        assert_eq!(text(&dir, "cleanup.caches"), "free");
        set(&dir, &caches, "ask", "t").unwrap();
        assert_eq!(text(&dir, "cleanup.caches"), "ask");
        assert!(verify_lines(&dir).is_empty(), "the default in force");
        // A setup with another preset does not turn it round.
        carry(&dir, &mut obj(vec![("preset", s("server"))])).unwrap();
        assert_eq!(text(&dir, "cleanup.caches"), "ask");
        // Turning a cleanup class free is asked, under any preset.
        assert!(relaxes(&caches, "ask", "free"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `allow.<module>`: off by default; on lets BoldOS change a daily-use setting, so it is asked.
    #[test]
    fn allow_lets_a_declined_module_run_and_is_asked() {
        for m in PERSONAL_OPT_IN_MODULES {
            let p = spec(&format!("{ALLOW_PREFIX}{m}")).unwrap();
            assert_eq!(p.default, "off");
            assert!(relaxes(&p, "off", "on") && !relaxes(&p, "on", "off"), "{m}");
            assert!(!allowed(&obj(vec![]), m));
            let on = obj(vec![("prefs", obj(vec![(p.id.as_str(), s("on"))]))]);
            assert!(allowed(&on, m));
        }
        assert!(spec("allow.energy").is_none(), "only the listed modules");
    }

    #[test]
    fn verify_says_your_choice_and_setup_keeps_the_choices() {
        let dir = std::env::temp_dir().join(format!("bprefs{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(verify_lines(&dir).is_empty(), "defaults say nothing");
        let rl = spec("remote-login").unwrap();
        assert_eq!(set(&dir, &rl, "unmanaged", "t").unwrap(), "on");
        let lines = verify_lines(&dir);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ok && !lines[0].failed());
        assert!(lines[0].detail.starts_with("your choice"));
        let mut after = obj(vec![("preset", s("server"))]);
        carry(&dir, &mut after).unwrap();
        assert_eq!(value(&after, &rl), "unmanaged");
        assert_eq!(read(&dir), after, "the file holds the same");
        set(&dir, &rl, "on", "t").unwrap();
        assert!(verify_lines(&dir).is_empty(), "back to the default");
        // The same default under every preset: the key goes.
        let days = spec("backup-stale-days").unwrap();
        set(&dir, &days, "30", "t").unwrap();
        set(&dir, &days, days.default, "t").unwrap();
        let d = read(&dir);
        assert_eq!(d.get("prefs").and_then(|m| m.str_of(&days.id)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Mac set to `update.auto apply` with no recorded `apps.auto-upgrade` (a release before this one deleted an
    /// `off`, the default, from the file) takes tier-1 upgrades; an owner's `off` set from now on is kept and holds.
    #[test]
    fn app_upgrades_follow_auto_apply_until_the_owner_says_off() {
        let dir = std::env::temp_dir().join(format!("bprefs-auto{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let apps = spec(APPS_AUTO_ID).unwrap();
        let upd = spec("update.auto").unwrap();
        assert_eq!(value(&read(&dir), &apps), "off", "update.auto off: off");
        set(&dir, &upd, "apply", "t").unwrap();
        assert_eq!(
            value(&read(&dir), &apps),
            "tier1",
            "follows update.auto apply"
        );
        assert!(
            verify_lines(&dir).iter().all(|l| l.check != APPS_AUTO_ID),
            "the default in force is not a choice"
        );
        assert!(
            !relaxes(&apps, &value(&read(&dir), &apps), "tier1"),
            "already in force: not asked"
        );
        assert_eq!(set(&dir, &apps, "off", "t").unwrap(), "tier1");
        assert_eq!(value(&read(&dir), &apps), "off", "the owner's off is kept");
        let l = verify_lines(&dir);
        assert!(l.iter().any(|l| l.check == APPS_AUTO_ID
            && l.got == "off"
            && l.detail.contains("default is tier1")));
        assert!(relaxes(&apps, "off", "tier1"), "on again is asked");
        set(&dir, &upd, "off", "t").unwrap();
        set(&dir, &apps, "off", "t").unwrap();
        set(&dir, &upd, "apply", "t").unwrap();
        assert_eq!(
            value(&read(&dir), &apps),
            "off",
            "an off set while update.auto was off still holds"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
