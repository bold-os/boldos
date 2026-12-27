//! The verb table: one static list, the only place a verb exists. helperd (step 2) checks the tier of
//! every call against it. The MCP class and the CLI help come from it too. A verb's tier is the floor: a
//! plan can raise it (`apply`).
//!
//! Every argument is an id checked against a list, a declared enum, an int, a bool or a cursor.
//! The secret verbs (R1.3) also take `secret_bytes`: a value or a text that is never recorded (`redact_args`).
//! There is no path or URL argument. A test enforces that.

use crate::cursor::Cursor;
use crate::event::{Sev, Src};
use crate::ident::{
    model_ok, plugin_id_ok, plugin_source_ok, plugin_version_ok, sha256_ok, vault_name_ok,
};
use crate::json::Value;

/// The one risk scale. Its other names are labels of it, never a second scale (`docs/use.md`, "Approvals"):
///
/// | Tier | Name | MCP class | Module `changes` | Who may run it |
/// |---|---|---|---|---|
/// | 0 | observe | `read` | (verify and plan) | anyone who may use the socket |
/// | 1 | reversible | `write` | `none` | an agent: snapshot, verify, roll back |
/// | 2 | disruptive | `destructive` | `setting` | a person approves |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Observe = 0,
    Reversible = 1,
    Disruptive = 2,
}

impl Tier {
    pub fn number(self) -> u8 {
        self as u8
    }
    pub fn name(self) -> &'static str {
        match self {
            Tier::Observe => "observe",
            Tier::Reversible => "reversible",
            Tier::Disruptive => "disruptive",
        }
    }
    /// The MCP class of the tier: `read`, `write` or `destructive`. The tier is the authority; the class is a label.
    pub fn mcp_name(self) -> &'static str {
        ["read", "write", "destructive"][self as usize]
    }
}

/// What a name in an argument is checked against. The lists live root-owned on the box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdKind {
    Module,
    Row,
    Catalogue,
    Job,
    Txn,
    Plan,
    Approval,
    /// The id `apple.signin` gave the pop-up it showed: random, so a record of it says nothing of the pop-up's text.
    Popup,
    /// An event id, or a prefix glob such as `os.*`.
    EventId,
    /// An Ollama model name, `name[:tag]` (`ident::model_ok`): no `/`, so never a path.
    Model,
    /// A host name label for `<name>.local`: `a-z`, `0-9` and `-`, 1 to 63 bytes, no `-` at either end.
    Host,
    /// A need id from the needs list (R1.2, `catalog/needs.json`), for example `backup`.
    Need,
    /// A tool id that can answer a need (R1.2), for example `time-machine`.
    Tool,
    /// A preference key in the owner's preferences (R1.2, `decisions.json`).
    Pref,
    /// A preference value (`relaxed`, `85`, `US-TX`, `~/git:/opt/x`): `pref_value_ok`. The preference's own type then
    /// checks it. `disk.never-touch` holds paths: helperd leaves them out of its walks and never opens them by request.
    PrefValue,
    /// A secret name (R1.3): `a-z`, `0-9` and `-`, 1 to 40 bytes, not starting with `-`.
    Secret,
    /// Who a secret is granted to (R1.3): `any`, or `agent:`, `app:` or `row:` and an id (`agent:claude`).
    Subject,
    /// A place id from the disk report (R1.4), for example one stale worktree or one cache. Never a path.
    Place,
    /// A place id, or a folder in the owner's home (`folder_ok`: `/…` or `~/…`), for `spotlight.*`. The root helper never
    /// reads what is in the folder: a worker checks it as the owner, and the path goes as text into Spotlight's list and a
    /// receipt.
    Folder,
    /// A cleanup class from the disk report (R1.4), for example `build-output` or `caches`.
    DiskClass,
    /// A plugin id (`ident::plugin_id_ok`): `a-z`, `0-9` and `-`, a letter first, at most 40 bytes.
    Plugin,
    /// Where a plugin comes from (`ident::plugin_source_ok`): `github:<owner>/<repo>` or `local:<plugin id>`. The one id
    /// kind with a `/`: it is a key in the trusted list, never a path or a URL that helperd opens.
    Source,
    /// A SHA-256 as 64 lowercase hex digits.
    Sha256,
    /// A short reason as one word (`a-z`, `0-9`, `.`, `_`, `-`, at most 96 bytes), for example `parked-for-release`:
    /// no space and no control character, so it is safe in every record and on a terminal.
    Note,
    /// A release version, one word (`0.3.1`, `1.0.0-rc.1`).
    Version,
    /// A delegate's name (`approval.delegate.add`): `a-z`, `0-9` and `-`, 1 to 31 bytes, not starting with `-`, so
    /// that its vault secret `delegate-<name>` is a secret name.
    Delegate,
    /// What a delegate may approve: `all`, or ask categories joined by `.` (`exposure.secret-reach`). The command line
    /// also takes `,`. helperd checks each part against the ask categories (`policy::ASK_DEFAULT`).
    Scope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgKind {
    Id(IdKind),
    Enum(&'static [&'static str]),
    Int {
        min: i64,
        max: i64,
    },
    /// Whole seconds. The CLI also takes `30s`, `10m`, `6h`, `2d`; the wire carries the integer.
    Secs {
        min: i64,
        max: i64,
    },
    Bool,
    Cursor,
    /// A secret value, or a text that may hold one (R1.3): 1 to `max` bytes. Allowed only on `secret.add`,
    /// `secret.rotate`, `secret.check` and `secret.redact` (a test enforces it). It never reaches an audit line,
    /// an approval, a job record, an event, an error or a log: every such writer takes `redact_args`. The CLI
    /// never takes it from argv (a flag for it is refused).
    SecretBytes {
        max: usize,
    },
    /// A JSON object of at most `max` bytes as JSON (the owner's rubric file, `disk.rubric.set`). The CLI reads it
    /// from a file as the caller (`-` is stdin); helperd never opens the path.
    Json {
        max: usize,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct ArgSpec {
    pub name: &'static str,
    pub kind: ArgKind,
    pub required: bool,
}

fn is_secret(a: &ArgSpec) -> bool {
    matches!(a.kind, ArgKind::SecretBytes { .. })
}

/// May the web class (the dashboard, `bold-web` as `_boldweb`) call a verb? helperd refuses it every verb marked `No`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Web {
    No,
    /// The dashboard calls it through `/api/call`.
    Call,
    /// Only `bold-web`'s sign-in calls it (`/api/login`); `/api/call` refuses it.
    SignIn,
}

/// Who may call a verb. The one place this fact lives: helperd's web-class check, the person-only rule
/// (`policy::decide`), the dashboard's list, the MCP tools and the CLI-local set all read it. Every verb is a CLI
/// command. `boldos schema verbs` shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surfaces {
    /// An MCP tool of `boldos mcp`.
    pub mcp: bool,
    pub web: Web,
    /// Only a person at a terminal may run it: neither an approval nor the passphrase unlocks it. Over MCP it
    /// answers exit 3 with the line for the person, and never reaches helperd.
    pub person: bool,
    /// The owner's own act, each time: root on a terminal, or the approval passphrase on the dashboard. It never makes
    /// or spends an approval, so no delegate can give one and no approval record names the call. Never an MCP tool.
    pub by_hand: bool,
    /// The CLI runs it itself (it reads the owner's own files); helperd does not build it.
    pub local: bool,
    /// A delegate may call it in place of the person: the CLI and the MCP server send the token from
    /// `BOLD_DELEGATE_TOKEN` (`env::DELEGATE_TOKEN`), and helperd accepts it within the delegate's scope. Only on a
    /// person-only verb, and only `approval.ok` (a test holds it).
    pub delegate: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Verb {
    pub name: &'static str,
    pub tier: Tier,
    pub args: &'static [ArgSpec],
    pub surfaces: Surfaces,
}

impl Verb {
    /// It has a `secret_bytes` argument.
    pub fn takes_secret(&self) -> bool {
        self.args.iter().any(is_secret)
    }
    /// The dashboard calls it (`Web::Call`).
    const fn web(mut self) -> Verb {
        self.surfaces.web = Web::Call;
        self
    }
    /// Only a person at a terminal runs it.
    const fn person(mut self) -> Verb {
        self.surfaces.person = true;
        self
    }
    /// The owner's own act each time (`Surfaces::by_hand`), on the terminal and the dashboard.
    const fn by_hand(mut self) -> Verb {
        self.surfaces.by_hand = true;
        self.surfaces.mcp = false;
        self.surfaces.web = Web::Call;
        self
    }
    /// A delegate with a valid token may call it in place of the person.
    const fn delegate(mut self) -> Verb {
        self.surfaces.delegate = true;
        self
    }
    /// The CLI runs it itself.
    const fn local(mut self) -> Verb {
        self.surfaces.local = true;
        self
    }
    /// Only `bold-web`'s sign-in calls it as the web class (`Web::SignIn`).
    const fn sign_in(mut self) -> Verb {
        self.surfaces.web = Web::SignIn;
        self
    }
    /// Not an MCP tool.
    const fn no_mcp(mut self) -> Verb {
        self.surfaces.mcp = false;
        self
    }
    /// The command line only: no MCP tool, no dashboard.
    const fn cli_only(self) -> Verb {
        self.no_mcp()
    }
}

const fn req(name: &'static str, kind: ArgKind) -> ArgSpec {
    ArgSpec {
        name,
        kind,
        required: true,
    }
}
const fn opt(name: &'static str, kind: ArgKind) -> ArgSpec {
    ArgSpec {
        name,
        kind,
        required: false,
    }
}
/// A verb on the CLI and MCP, not on the dashboard. `.web()`, `.person()`, `.local()` and `.cli_only()` change that.
const fn verb(name: &'static str, tier: Tier, args: &'static [ArgSpec]) -> Verb {
    Verb {
        name,
        tier,
        args,
        surfaces: Surfaces {
            mcp: true,
            web: Web::No,
            person: false,
            by_hand: false,
            local: false,
            delegate: false,
        },
    }
}

const SECONDS: ArgKind = ArgKind::Secs {
    min: 1,
    max: 31_536_000,
};
const BOOT: ArgKind = ArgKind::Int { min: -1000, max: 0 };
/// The dead-man window of a `lockout_risk` change (`docs/history/architecture-v0.1.md` section 6). Default 300 s in helperd.
const DEADLINE: ArgKind = ArgKind::Secs { min: 30, max: 3600 };

const O: Tier = Tier::Observe;
const R: Tier = Tier::Reversible;
const D: Tier = Tier::Disruptive;

const MODULE: ArgKind = ArgKind::Id(IdKind::Module);
const ROW: ArgKind = ArgKind::Id(IdKind::Row);
const APP: ArgKind = ArgKind::Id(IdKind::Catalogue);
/// The presets (the use-case starting sets, decision D7) and the FileVault choices
/// (`docs/history/architecture-v0.1.md` sections 3 and 4). "Profile" means the build shape only (`docs/parts/profiles.md`).
/// `personal` (2026-12-21) is the owner's own Mac, used every day: BoldOS changes no sleep, boot, name or login setting
/// there unless the owner opts in (`docs/parts/profiles.md`, "The personal preset").
pub const PRESETS: [&str; 3] = ["server", "shared", "personal"];
/// The preset of the owner's own Mac.
pub const PERSONAL: &str = "personal";
/// The preference defaults the `personal` preset changes (`docs/parts/profiles.md`, "The personal preset"), besides
/// every `cleanup.<class>`, which is `ask` there: the owner's caches are the owner's. An owner's own value always wins.
/// `bold_helper_core::prefs::default_in` reads them; so do the readers outside helperd (`personal_default` in
/// `modules/lib/common.sh`, whose test compares, and the energy sampler).
/// - `autoclean.mode propose`: the automatic cleanup only lists what it would delete.
/// - `energy.measure off`: the sampler reads no watts.
/// - `remote-login unmanaged`: BoldOS never turns Remote Login on there (it never turns it off either).
/// - `update.check-minutes 60`: the feed and each app channel are read every hour.
pub const PERSONAL_DEFAULTS: [(&str, &str); 4] = [
    ("autoclean.mode", "propose"),
    ("energy.measure", "off"),
    ("remote-login", "unmanaged"),
    ("update.check-minutes", "60"),
];

/// The default the `personal` preset gives the preference `id`, or None (the preference's own default holds).
pub fn personal_default(id: &str) -> Option<&'static str> {
    if id.starts_with("cleanup.") {
        return Some("ask");
    }
    PERSONAL_DEFAULTS
        .iter()
        .find(|(k, _)| *k == id)
        .map(|(_, v)| *v)
}
pub const FILEVAULT: [&str; 3] = ["on", "off", "keep"];
/// The setup answer `laptop_use` (the preference `laptop.use`): whether a MacBook stays plugged in as a server or
/// travels with its owner. Shown only on a laptop.
pub const LAPTOP_USE: [&str; 2] = ["stationary", "portable"];
/// The setup answer `update_auto` (the preference `update.auto`): does this Mac take a new BoldOS release by itself?
pub const UPDATE_AUTO: [&str; 2] = ["apply", "off"];
pub const VIA: [&str; 2] = ["tailnet", "local"];
/// Who answers a need (R1.2): BoldOS (`ours`), the owner's own tool (`yours`), or nobody (`off`).
pub const ANSWERS: [&str; 3] = ["ours", "yours", "off"];
const PRESET: ArgKind = ArgKind::Enum(&PRESETS);
const NEED: ArgKind = ArgKind::Id(IdKind::Need);
const SECRET: ArgKind = ArgKind::Id(IdKind::Secret);
const SUBJECT: ArgKind = ArgKind::Id(IdKind::Subject);
const PLACE: ArgKind = ArgKind::Id(IdKind::Place);
const PLUGIN: ArgKind = ArgKind::Id(IdKind::Plugin);
const SOURCE: ArgKind = ArgKind::Id(IdKind::Source);
const SHA256: ArgKind = ArgKind::Id(IdKind::Sha256);
/// A secret value (R1.3): at most 8 KiB (the design's cap; values are bytes, never parsed).
pub const SECRET_VALUE_MAX: usize = 8 * 1024;
/// The text of one `secret.redact` call: it must fit a request line (`wire::REQUEST_MAX`, 64 KiB) after JSON
/// escaping, so a caller sends a longer text in pieces cut at line ends.
pub const REDACT_TEXT_MAX: usize = 24 * 1024;
const VALUE: ArgKind = ArgKind::SecretBytes {
    max: SECRET_VALUE_MAX,
};

/// The verb table: every verb here is built (a verb not built yet is in `docs/roadmap.md`, never here).
/// `boldos schema` and `skill` are local commands, not verbs.
pub static VERBS: &[Verb] = &[
    // Tier 0: observe.
    verb("status", O, &[]).web(),
    verb("verify", O, &[opt("module", MODULE)]).web(),
    verb(
        "plan",
        O,
        &[
            opt("preset", PRESET),
            opt("laptop_use", ArgKind::Enum(&LAPTOP_USE)),
        ],
    )
    .web(),
    verb(
        "logs",
        O,
        &[
            req("row", ROW),
            opt("limit", ArgKind::Int { min: 1, max: 5000 }),
            opt("since", SECONDS),
            opt("around", ArgKind::Cursor),
        ],
    )
    .web(),
    verb(
        "events",
        O,
        &[
            opt("since", SECONDS),
            opt("boot", BOOT),
            opt("min_sev", ArgKind::Enum(&Sev::NAMES)),
            opt("src", ArgKind::Enum(&Src::NAMES)),
            opt("id", ArgKind::Id(IdKind::EventId)),
            opt("row", ROW),
            opt("txn", ArgKind::Id(IdKind::Txn)),
            opt("around", ArgKind::Cursor),
            opt("after", ArgKind::Cursor),
            opt("limit", ArgKind::Int { min: 1, max: 5000 }),
            opt("summary", ArgKind::Bool),
            opt("changes", ArgKind::Bool),
        ],
    )
    .local(),
    verb(
        "timeline",
        O,
        &[
            opt("since", SECONDS),
            opt("boot", BOOT),
            opt("around", ArgKind::Cursor),
        ],
    )
    .local(),
    // The watts this Mac draws, the kWh and an estimate of the cost (docs/parts/energy.md): the sampler's store, read by
    // the CLI as the caller. The sampler (`energy run`) is a CLI-local command, not a verb.
    verb("energy", O, &[]).local(),
    // Which app drew the energy over a span, the whole Mac over the same time, and the power hogs (docs/parts/energy.md,
    // "By app"): the CPU ledger's `en.jsonl` and `hogs.json` and the sampler's store, read by the CLI as the caller.
    verb(
        "energy.apps",
        O,
        &[
            opt("hours", ArgKind::Int { min: 1, max: 8760 }),
            opt("top", ArgKind::Int { min: 1, max: 200 }),
        ],
    )
    .local(),
    // The charge of a laptop, why it charges or not, and Apple's own limit (docs/parts/battery.md): the controller's
    // report and `bold-power charge status`, read by the CLI as the caller. `battery run` is a CLI-local command.
    verb("battery", O, &[]).local(),
    // Which process, coalition or the kernel used the CPU of this Mac (docs/parts/cpu.md): the ledger's rows, read by the
    // CLI as the caller. The ledger is a row of the root supervisor tree. `cpu since-boot` is a CLI-local command, not a verb.
    verb(
        "cpu",
        O,
        &[
            opt("hours", ArgKind::Int { min: 1, max: 8760 }),
            opt("days", ArgKind::Int { min: 1, max: 365 }),
            opt("top", ArgKind::Int { min: 1, max: 200 }),
            // Which resource: `cpu` (the default, so the answer of before is unchanged), the five other files of the
            // resource ledger, or all six. The five have no daily rollup: `days` is that many times 24 hours of rows.
            opt(
                "resource",
                ArgKind::Enum(&["cpu", "io", "lw", "en", "mem", "churn", "all"]),
            ),
        ],
    )
    .local(),
    // The owner's USB test iPhones, the lease on each and what a person must do for one (docs/parts/devices.md): the
    // device daemon's status, read over its socket by the CLI as the caller. The daemon (`device serve`) and the acts
    // (`device enroll|forget|up|down|lease|renew|release|with`) are CLI-local commands, not verbs.
    verb("device", O, &[]).local(),
    // Cover, the owner's app that hides the screen while agents work (docs/parts/cover.md): its state and whether an agent can
    // use the screen, read by the CLI as the caller. `cover up|lock|watch` are CLI-local commands, not verbs.
    verb("cover", O, &[]).local(),
    // The consent prompts (TCC) this Mac shows, who each is for and how it was answered, the grants that changed and
    // the programs TCC refuses (docs/parts/tcc.md): the watcher's folder, read by the CLI as the caller. The watcher is a
    // row of the root supervisor tree; `tcc run` is a CLI-local command, not a verb.
    verb(
        "tcc",
        O,
        &[opt("hours", ArgKind::Int { min: 1, max: 8760 })],
    )
    .local(),
    // Token use of the agents (docs/parts/tokens.md): the owner's own store, read by the CLI as the caller. Its acts
    // (`tokens scan`, `export`, `import`) are CLI-local commands, not verbs: import takes a file path.
    verb(
        "tokens",
        O,
        &[
            opt("since", SECONDS),
            opt(
                "by",
                ArgKind::Enum(&["model", "machine", "source", "project", "day"]),
            ),
        ],
    )
    .local(),
    // The approvals that wait for a person (`pending`) or wait to be spent (`approved`), not yet expired.
    verb("approval", O, &[]).web(),
    verb("job", O, &[req("job", ArgKind::Id(IdKind::Job))]).web(),
    verb(
        "job.wait",
        O,
        &[
            req("job", ArgKind::Id(IdKind::Job)),
            opt("timeout", ArgKind::Secs { min: 1, max: 3600 }),
        ],
    )
    .web(),
    // The catalogue; with `app`, the one app.
    verb("app", O, &[opt("app", APP)]).web(),
    verb("update", O, &[]).web(),
    verb("survive", O, &[]).web(),
    // Tier 1: reversible (snapshot, verify after, auto-rollback).
    // `apply` is the floor: the plan names the real tier, and a disruptive plan needs a human factor.
    verb(
        "apply",
        R,
        &[
            req("plan", ArgKind::Id(IdKind::Plan)),
            opt("deadline", DEADLINE),
        ],
    )
    .web(),
    verb(
        "module.repair",
        R,
        &[req("module", MODULE), opt("deadline", DEADLINE)],
    )
    .web(),
    // Keeps a change that could lock the owner out (an armed `lockout_risk` change); without it the change is undone
    // at its deadline. helperd accepts it only from the class that started the change.
    verb("confirm", R, &[req("txn", ArgKind::Id(IdKind::Txn))]).web(),
    verb("svc.start", R, &[req("row", ROW)]).web(),
    verb("svc.stop", R, &[req("row", ROW)]).web(),
    verb("svc.restart", R, &[req("row", ROW)]).web(),
    verb("app.install", R, &[req("app", APP)]).web(),
    // A move to the catalogue's new pin. It rises to Tier 2 when the new manifest asks for more than the install has.
    verb("app.upgrade", R, &[req("app", APP)]).web(),
    verb("app.start", R, &[req("app", APP)]).web(),
    verb("app.stop", R, &[req("app", APP)]).web(),
    // Ollama only in v0.1: `ollama pull <model>` as `_boldsvc` with the row's env.
    verb("model.pull", R, &[req("model", ArgKind::Id(IdKind::Model))]).web(),
    verb("survive.pre", R, &[]).web(),
    verb("update.apply", R, &[]).web(),
    // accept_as_is: a rollback that cannot finish is closed as `rollback-accepted` (verify stays red; docs/contract.md).
    verb("update.rollback", R, &[opt("accept_as_is", ArgKind::Bool)]).web(),
    // `via: tailnet` says the call came over the tailnet: the change is guarded and waits for `confirm`.
    verb(
        "expose.tailnet",
        R,
        &[
            req("app", APP),
            opt("via", ArgKind::Enum(&VIA)),
            opt("deadline", DEADLINE),
        ],
    ),
    verb("expose.off", R, &[req("app", APP)]),
    verb("dashboard.link", R, &[]).sign_in(),
    // Apple's sign-in pop-up on this Mac's screen (docs/parts/signin.md). Shown to the owner on the terminal and the
    // dashboard; not an MCP tool, because its text names a place. The answers are below, by hand only.
    verb("apple.signin", O, &[]).no_mcp().web(),
    // Tier 2: disruptive (needs a human factor).
    // Press Allow (and show the code once) or Don't Allow on the one pop-up that `apple.signin` showed with this id.
    verb(
        "apple.signin.allow",
        D,
        &[req("popup", ArgKind::Id(IdKind::Popup))],
    )
    .by_hand(),
    verb(
        "apple.signin.deny",
        D,
        &[req("popup", ArgKind::Id(IdKind::Popup))],
    )
    .by_hand(),
    // A person on a terminal, or a delegate the person named, within its scope (`docs/parts/helperd.md`).
    verb(
        "approval.ok",
        D,
        &[req("approval", ArgKind::Id(IdKind::Approval))],
    )
    .person()
    .delegate(),
    verb(
        "setup.apply",
        D,
        &[
            req("preset", PRESET),
            req("filevault", ArgKind::Enum(&FILEVAULT)),
            opt("name", ArgKind::Id(IdKind::Host)),
            opt("laptop_use", ArgKind::Enum(&LAPTOP_USE)),
            opt("update_auto", ArgKind::Enum(&UPDATE_AUTO)),
        ],
    )
    .web(),
    verb(
        "app.remove",
        D,
        &[req("app", APP), opt("purge", ArgKind::Bool)],
    )
    .web(),
    // An app moves to its own pool user (docs/parts/apps.md): only one the catalogue marks as tested.
    verb("app.isolate", D, &[req("app", APP)]).cli_only(),
    verb("expose.lan", D, &[req("app", APP)]),
    // `first_setup`: root sets the first passphrase without a terminal (`boldos setup --passphrase-stdin`); helperd
    // accepts it only from root and only while no passphrase is set (decisions, 2026-12-17).
    verb(
        "approval.passphrase.set",
        D,
        &[opt("first_setup", ArgKind::Bool)],
    )
    .person(),
    verb("approval.reset", D, &[]).person(),
    // Let an agent decide (2026-12-17): the person names a delegate, what it may approve and until when. helperd makes
    // the token, keeps its SHA-256 and puts the token in the vault as `delegate-<name>`. Never a delegate's own act.
    verb(
        "approval.delegate.add",
        D,
        &[
            req("name", ArgKind::Id(IdKind::Delegate)),
            opt("scope", ArgKind::Id(IdKind::Scope)),
            opt("until", SECONDS),
        ],
    )
    .person()
    .cli_only(),
    verb(
        "approval.delegate.remove",
        D,
        &[req("name", ArgKind::Id(IdKind::Delegate))],
    )
    .person()
    .cli_only(),
    // The lifeboat's mode in its root-owned rules file (docs/parts/lifeboat.md): dry-run (logs would-kill) or armed (kills).
    verb("lifeboat.arm", D, &[]),
    // Disarm is Tier 1: the safe direction (stop killing) needs no person; arming needs one.
    verb("lifeboat.disarm", R, &[]),
    // A clean shutdown of the guest in a VM slot, through the guest link (docs/parts/vm.md): helperd puts `request:
    // shutdown` in that guest's next hint. Tier 2: it stops a running VM, so it needs a person or a delegate.
    verb("vm.shutdown", D, &[req("slot", ArgKind::Enum(&["1", "2"]))]),
    verb(
        "uninstall",
        D,
        &[
            opt("dry_run", ArgKind::Bool),
            opt("purge", ArgKind::Bool),
            opt("keep_settings", ArgKind::Bool),
        ],
    )
    .local()
    .cli_only(),
    // Wave 1 (R1.2 to R1.8), one block per roadmap item. A tier here is the floor; helperd's tier match
    // raises a call where the note says so.
    //
    // R1.2 needs: the needs list with each answer and the detector facts, the swap, and the owner's
    // preferences. `needs.set` and `prefs.set` rise to Tier 2 when the change makes BoldOS ask less
    // (floor rule 3) or turns off a need that defends the Mac.
    verb("needs", O, &[opt("need", NEED)]),
    verb(
        "needs.set",
        R,
        &[
            req("need", NEED),
            req("answer", ArgKind::Enum(&ANSWERS)),
            opt("tool", ArgKind::Id(IdKind::Tool)),
        ],
    ),
    verb("prefs", O, &[opt("pref", ArgKind::Id(IdKind::Pref))]),
    verb(
        "prefs.set",
        R,
        &[
            req("pref", ArgKind::Id(IdKind::Pref)),
            req("value", ArgKind::Id(IdKind::PrefValue)),
        ],
    ),
    //
    // R1.3 secrets (the secrets design, section 3.3). No verb returns a value to an agent; there is no
    // `get`. The value arguments (`value` of `add`, `rotate`, `check`; `text` of `redact`) are `secret_bytes`:
    // never in an audit line or an approval (`redact_args`). `secret.add` and `secret.rotate` rise when the value
    // did not come from a person at a terminal; `secret.grant` rises for a new subject (the ask level);
    // `secret.remove` rises unless the owner's rule allows it (floor rule 4). `secret.resolve` hands values to the
    // CLI's `secret run`; it is never an MCP tool or a dashboard verb.
    // `add` and `rotate` refuse a value under the strength floor (`secrets::STRONG_BITS`) unless `weak` is given.
    // The names and grants; with `secret`, the one secret's facts (never its value).
    verb("secret", O, &[opt("secret", SECRET)]),
    verb(
        "secret.check",
        O,
        &[req("secret", SECRET), req("value", VALUE)],
    ),
    verb(
        "secret.redact",
        O,
        &[req(
            "text",
            ArgKind::SecretBytes {
                max: REDACT_TEXT_MAX,
            },
        )],
    ),
    verb("secret.scan", O, &[opt("staged", ArgKind::Bool)]).local(),
    verb(
        "secret.add",
        R,
        &[
            req("secret", SECRET),
            req("value", VALUE),
            opt("weak", ArgKind::Bool),
        ],
    ),
    verb(
        "secret.rotate",
        R,
        &[
            req("secret", SECRET),
            req("value", VALUE),
            opt("weak", ArgKind::Bool),
        ],
    ),
    verb("secret.remove", R, &[req("secret", SECRET)]),
    verb(
        "secret.grant",
        R,
        &[req("secret", SECRET), req("subject", SUBJECT)],
    ),
    verb(
        "secret.revoke",
        R,
        &[req("secret", SECRET), req("subject", SUBJECT)],
    ),
    verb(
        "secret.resolve",
        R,
        &[req("secret", SECRET), opt("subject", SUBJECT)],
    )
    .cli_only(),
    //
    // R1.4 disk: the size report, reversible Spotlight and Time Machine exclusions with receipts, and cleanup.
    // `disk.tm.exclude` rises unless the owner's preference `backup.exclude-regenerable` is `free`.
    // `disk.clean` deletes a regenerable class freely; any other class rises to Tier 2 (floor rule 4).
    // `dry_run` answers with the plan and changes nothing.
    verb("disk", O, &[]),
    // Every candidate of the automatic cleanup with its verdict (auto, propose, never), its rule or reason and its rank
    // with the terms (docs/parts/disk.md, "Proposals"). Read only.
    verb("disk.proposals", O, &[]),
    // The owner's rubric (docs/parts/disk.md, "The rubric"): `disk.rubric` prints the one in force, built-in
    // included; `disk.rubric.set` takes a whole new one, checked strictly. Weights and new never/propose rules are
    // free; a new or changed auto rule and a dropped or overruled never/propose rule rise (floor rule 3).
    verb("disk.rubric", O, &[]),
    verb(
        "disk.rubric.set",
        R,
        &[req("rubric", ArgKind::Json { max: 32 * 1024 })],
    ),
    // What the owner or the owner's agent knows: `keep` (never cleaned on its own), `expendable` (a clear win, CW0) or
    // `clear`. `for`: a `keep` that ends. Rises when it would change a proved mark, and for `expendable` on a class
    // `disk.clean` asks for (or any `expendable` while `autoclean.agent-expendable` is off).
    verb(
        "disk.mark",
        R,
        &[
            req("place", PLACE),
            req("mark", ArgKind::Enum(&["keep", "expendable", "clear"])),
            opt(
                "for",
                ArgKind::Secs {
                    min: 3600,
                    max: 366 * 86_400,
                },
            ),
            opt("why", ArgKind::Id(IdKind::Note)),
        ],
    ),
    verb(
        "disk.clean",
        R,
        &[
            req("class", ArgKind::Id(IdKind::DiskClass)),
            opt("place", PLACE),
            opt("dry_run", ArgKind::Bool),
            // `incremental`: only the `incremental/` dirs of cargo target dirs (the cheap step; docs/parts/disk.md).
            opt("step", ArgKind::Enum(&["whole", "incremental"])),
        ],
    ),
    verb(
        "disk.tm.exclude",
        R,
        &[req("place", PLACE), opt("dry_run", ArgKind::Bool)],
    ),
    verb(
        "disk.tm.include",
        R,
        &[req("place", PLACE), opt("dry_run", ArgKind::Bool)],
    ),
    verb(
        "spotlight.exclude",
        R,
        &[
            req("place", ArgKind::Id(IdKind::Folder)),
            opt("dry_run", ArgKind::Bool),
        ],
    ),
    verb(
        "spotlight.include",
        R,
        &[
            req("place", ArgKind::Id(IdKind::Folder)),
            opt("dry_run", ArgKind::Bool),
        ],
    ),
    //
    // R1.8 admission: may a heavy job start now? One verdict and the readings (`docs/parts/room.md`). The CLI's
    // `boldos slot run -- CMD` asks it before a start above the floor.
    verb("room", O, &[]),
    //
    // Who listens on which TCP port, and which installed app's port another program holds (`docs/parts/ports.md`).
    verb(
        "ports",
        O,
        &[opt("port", ArgKind::Int { min: 1, max: 65535 })],
    ),
    //
    // Plugins (`docs/parts/plugins.md`): helperd keeps the receipts and the trusted sources; the CLI does the rest as
    // the owner. `plugin` lists the receipts and sources. `plugin.record` rises when it changes an installed
    // plugin's `touches` or source; `plugin.trust` rises for a new source when the ask level asks about
    // `new-source`; `plugin.forget` with `purge` rises unless `cleanup.plugin-data` is `free` (floor rule 4). Only
    // the command line installs or trusts a plugin: the four changes are not MCP tools.
    verb("plugin", O, &[opt("plugin", PLUGIN)]),
    verb(
        "plugin.record",
        R,
        &[
            req("plugin", PLUGIN),
            req("version", ArgKind::Id(IdKind::Version)),
            req("sha256", SHA256),
            req("source", SOURCE),
            req("touches_sha256", SHA256),
        ],
    )
    .cli_only(),
    verb(
        "plugin.forget",
        R,
        &[req("plugin", PLUGIN), opt("purge", ArgKind::Bool)],
    )
    .cli_only(),
    verb("plugin.trust", R, &[req("source", SOURCE)]).cli_only(),
    verb("plugin.untrust", R, &[req("source", SOURCE)]).cli_only(),
];

pub fn find(name: &str) -> Option<&'static Verb> {
    VERBS.iter().find(|v| v.name == name)
}

fn id_ok(kind: IdKind, s: &str) -> bool {
    if kind == IdKind::Model {
        return model_ok(s);
    }
    if kind == IdKind::Secret {
        return vault_name_ok(s);
    }
    // A delegate's name: the vault's grammar, shorter.
    if kind == IdKind::Delegate {
        return s.len() <= 31 && vault_name_ok(s);
    }
    if kind == IdKind::Scope {
        let part =
            |p: &str| !p.is_empty() && p.bytes().all(|c| c.is_ascii_lowercase() || c == b'-');
        return s.len() <= 96 && !s.starts_with('-') && s.split('.').all(part);
    }
    if kind == IdKind::Row {
        // The supervisor's own rule: a row id that passes here is one the supervisor can hold.
        return crate::ident::id_ok(s);
    }
    if kind == IdKind::Subject {
        return s == "any" || s.split_once(':').is_some_and(|(k, id)| subject_ok(k, id));
    }
    match kind {
        IdKind::Plugin => return plugin_id_ok(s),
        IdKind::Source => return plugin_source_ok(s),
        IdKind::Sha256 => return sha256_ok(s),
        IdKind::Version => return plugin_version_ok(s),
        IdKind::PrefValue => return pref_value_ok(s),
        IdKind::Folder if s.starts_with(['/', '~']) => return folder_ok(s),
        _ => {}
    }
    if kind == IdKind::Host {
        let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
        return (1..=63).contains(&s.len())
            && s.bytes().all(ok)
            && !s.starts_with('-')
            && !s.ends_with('-');
    }
    if kind == IdKind::EventId {
        let head = s.strip_suffix('*').filter(|h| !h.is_empty()).unwrap_or(s);
        return s.len() <= 96 && word_ok(head);
    }
    word_ok(s)
}

/// The longest preference value, in bytes.
pub const PREF_VALUE_MAX: usize = 4096;

/// A preference value: 1 to `PREF_VALUE_MAX` printable ASCII bytes, no space or `-` first, no `..` path part, and none of
/// `"`, `\`, `{`, `}`: `pref_get` in `modules/lib/common.sh` cuts values out of `decisions.json` with `sed`, and one such
/// byte would hide every preference from the shell modules.
pub fn pref_value_ok(s: &str) -> bool {
    (1..=PREF_VALUE_MAX).contains(&s.len())
        && s.bytes()
            .all(|c| (0x20..0x7f).contains(&c) && !matches!(c, b'"' | b'\\' | b'{' | b'}'))
        && !s.starts_with([' ', '-'])
        && !s.split(['/', ':']).any(|part| part == "..")
}

/// A folder as text: `/…` or `~/…`, at most 1024 bytes (macOS's longest path), no `.` or `..` part, no control character, and
/// no `"` or `\`: the uninstall script reads the path out of its receipt with `sed`.
pub fn folder_ok(s: &str) -> bool {
    let rest = s.strip_prefix("~/").or_else(|| s.strip_prefix('/'));
    s.len() <= 1024
        && !s.chars().any(|c| c.is_control() || matches!(c, '"' | '\\'))
        && rest.is_some_and(|r| !r.trim_matches('/').is_empty())
        && !s.split('/').any(|part| matches!(part, "." | ".."))
}

/// The general id rule: 1 to 96 bytes of `a-z`, `0-9`, `.`, `_`, `-`, a letter or a digit first.
fn word_ok(s: &str) -> bool {
    let body_ok =
        |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-');
    let mut chars = s.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    // The rest after the first character, never a byte slice: a first character of two bytes or more must
    // be refused, not cut in half.
    first_ok && s.len() <= 96 && chars.as_str().chars().all(body_ok)
}

/// The id part of a secret subject. An app or a row id follows the supervisor's rule (`ident::id_ok`). An agent
/// id is a name the owner picks for an agent tool (`claude`, `codex_cli`, `4o`): it names no row and no file, so it
/// keeps the general id rule, which also takes `_` and a digit first.
fn subject_ok(kind: &str, id: &str) -> bool {
    match kind {
        "app" | "row" => crate::ident::id_ok(id),
        "agent" => word_ok(id),
        _ => false,
    }
}

/// A plan id (the request's `plan` field), checked like an `IdKind::Plan` argument. helperd opens
/// `plans/<id>.json` with it, so it is never a path.
pub fn plan_id_ok(s: &str) -> bool {
    id_ok(IdKind::Plan, s)
}

/// The arguments with their keys sorted, as compact JSON: what an approval binds (`args_sha256`), so it binds
/// to the call and not to the key order. helperd hashes this text.
pub fn canonical_args(args: &Value) -> String {
    let mut kv = args.as_obj().cloned().unwrap_or_default();
    kv.sort_by(|a, b| a.0.cmp(&b.0));
    crate::json::to_string(&Value::Obj(kv))
}

/// What stands in for a `secret_bytes` value in a record.
pub const REDACTED: &str = "<redacted>";

/// `args` as it may be recorded: in an audit line, an approval (its canonical args), a job record, an event or an
/// error. For a verb with a `secret_bytes` argument, each such value becomes `hide(name, text)` (helperd gives a
/// fingerprint for a value, a length for a text), and every key that is not a declared id, enum, int, bool or
/// cursor argument with a valid value becomes `REDACTED`, so a value under a wrong key or of a wrong type is not
/// recorded either. For an unknown verb, a `value` or `text` key becomes `REDACTED`. Any other verb's args are
/// returned as they are.
pub fn redact_args(verb: &str, args: &Value, hide: &dyn Fn(&str, &str) -> String) -> Value {
    let Some(kv) = args.as_obj() else {
        return args.clone();
    };
    let spec = find(verb);
    let Some(v) = spec.filter(|v| v.takes_secret()) else {
        if spec.is_some() {
            return args.clone();
        }
        let out = kv
            .iter()
            .map(|(k, val)| match k.as_str() {
                "value" | "text" => (k.clone(), Value::Str(REDACTED.to_string())),
                _ => (k.clone(), val.clone()),
            })
            .collect();
        return Value::Obj(out);
    };
    let out = kv
        .iter()
        .map(|(k, val)| {
            let kept = match v.args.iter().find(|a| a.name == k) {
                Some(a) if is_secret(a) => match val.as_str() {
                    Some(t) => Value::Str(hide(k, t)),
                    None => Value::Str(REDACTED.to_string()),
                },
                Some(a) if check_arg(v.name, a, val).is_ok() => val.clone(),
                _ => Value::Str(REDACTED.to_string()),
            };
            (k.clone(), kept)
        })
        .collect();
    Value::Obj(out)
}

/// Check `args` (a JSON object) against the verb's table. This is the same check helperd runs in step 2.
pub fn validate_args(v: &Verb, args: &Value) -> Result<(), String> {
    let Some(kv) = args.as_obj() else {
        return Err("args must be an object".to_string());
    };
    for (i, (k, _)) in kv.iter().enumerate() {
        if !v.args.iter().any(|a| a.name == k) {
            return Err(format!("{}: unknown argument '{k}'", v.name));
        }
        if kv[..i].iter().any(|(seen, _)| seen == k) {
            return Err(format!("{}: argument '{k}' is given twice", v.name));
        }
    }
    for a in v.args {
        match args.field(a.name) {
            None if a.required => return Err(format!("{}: missing argument '{}'", v.name, a.name)),
            None => {}
            Some(val) => check_arg(v.name, a, val)?,
        }
    }
    Ok(())
}

fn check_arg(verb: &str, a: &ArgSpec, val: &Value) -> Result<(), String> {
    let bad = |why: &str| Err(format!("{verb}: argument '{}': {why}", a.name));
    match a.kind {
        ArgKind::Id(kind) => match val.as_str() {
            Some(s) if id_ok(kind, s) => Ok(()),
            _ => bad("not a valid id"),
        },
        ArgKind::Enum(list) => match val.as_str() {
            Some(s) if list.contains(&s) => Ok(()),
            _ => bad(&format!("must be one of {}", list.join("|"))),
        },
        ArgKind::Int { min, max } | ArgKind::Secs { min, max } => match val.as_i64() {
            Some(n) if (min..=max).contains(&n) => Ok(()),
            _ => bad(&format!("must be an integer from {min} to {max}")),
        },
        ArgKind::Bool => match val.as_bool() {
            Some(_) => Ok(()),
            None => bad("must be true or false"),
        },
        ArgKind::Cursor => match val.as_str().map(Cursor::decode) {
            Some(Ok(_)) => Ok(()),
            _ => bad("not a valid cursor"),
        },
        // The message never quotes the value.
        ArgKind::SecretBytes { max } => match val.as_str() {
            Some(s) if !s.is_empty() && s.len() <= max => Ok(()),
            _ => bad(&format!("must be a string of 1 to {max} bytes")),
        },
        ArgKind::Json { max } => match val {
            Value::Obj(_) if crate::json::to_string(val).len() <= max => Ok(()),
            _ => bad(&format!("must be a JSON object of at most {max} bytes")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `personal_default` in `modules/lib/common.sh` (the module scripts' reader) holds the same table as
    /// `PERSONAL_DEFAULTS`, and `cleanup.*` is `ask` in both.
    #[test]
    fn the_module_library_has_the_same_personal_defaults() {
        let lib = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../modules/lib/common.sh"
        ))
        .unwrap();
        let body = &lib[lib
            .find("personal_default() {")
            .expect("personal_default in common.sh")..];
        let body = &body[..body.find("\n}").unwrap()];
        let mut sh: Vec<(String, String)> = body
            .lines()
            .filter_map(|l| {
                let (k, v) = l.trim().split_once(") echo ")?;
                Some((k.to_string(), v.trim_end_matches(" ;;").to_string()))
            })
            .collect();
        sh.sort();
        let mut want: Vec<(String, String)> = PERSONAL_DEFAULTS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        want.push(("cleanup.*".into(), "ask".into()));
        want.sort();
        assert_eq!(sh, want);
        assert_eq!(personal_default("cleanup.vm-disk"), Some("ask"));
        assert_eq!(personal_default("energy.measure"), Some("off"));
        assert_eq!(personal_default("cpu.ledger"), None);
    }
    use crate::json::{b, obj, s};

    /// The surfaces rules that the readers rely on.
    #[test]
    fn surfaces_hold_their_rules() {
        for v in VERBS {
            let s = v.surfaces;
            if s.person {
                assert_eq!(
                    v.tier,
                    Tier::Disruptive,
                    "{}: person-only is Tier 2",
                    v.name
                );
            }
            if s.person || s.local || (!s.mcp && !v.name.starts_with("apple.signin")) {
                assert_eq!(s.web, Web::No, "{}: not a dashboard verb", v.name);
            }
            if s.by_hand {
                assert!(v.tier == Tier::Disruptive && !s.mcp && !s.person && !s.delegate);
            }
            if s.web == Web::SignIn {
                assert_eq!(v.name, "dashboard.link");
            }
        }
        // R1.3 safety rule 2: the one verb that returns a secret value is the command line's only.
        let resolve = find("secret.resolve").unwrap().surfaces;
        assert!(!resolve.mcp && resolve.web == Web::No);
        let person: Vec<&str> = VERBS
            .iter()
            .filter(|v| v.surfaces.person)
            .map(|v| v.name)
            .collect();
        assert_eq!(
            person,
            [
                "approval.ok",
                "approval.passphrase.set",
                "approval.reset",
                "approval.delegate.add",
                "approval.delegate.remove"
            ]
        );
        // The pop-up's text names a place and its answer opens an Apple Account: no agent tool, and no approval.
        assert!(!find("apple.signin").unwrap().surfaces.mcp);
        let by_hand: Vec<&str> = VERBS
            .iter()
            .filter(|v| v.surfaces.by_hand)
            .map(|v| v.name)
            .collect();
        assert_eq!(by_hand, ["apple.signin.allow", "apple.signin.deny"]);
        // A delegate replaces the person on one verb only: approving. Managing delegations stays the person's.
        let delegate: Vec<&str> = VERBS
            .iter()
            .filter(|v| v.surfaces.delegate)
            .map(|v| v.name)
            .collect();
        assert_eq!(delegate, ["approval.ok"]);
        for v in VERBS
            .iter()
            .filter(|v| v.name.starts_with("approval.delegate"))
        {
            assert!(!v.surfaces.mcp && v.surfaces.person && !v.surfaces.delegate);
        }
    }

    #[test]
    fn update_rollback_takes_accept_as_is_and_nothing_else() {
        let v = find("update.rollback").unwrap();
        assert!(validate_args(v, &obj(vec![("accept_as_is", b(true))])).is_ok());
        assert!(validate_args(v, &obj(vec![])).is_ok());
        assert!(validate_args(v, &obj(vec![("accept", b(true))])).is_err());
        assert!(validate_args(v, &obj(vec![("accept_as_is", s("yes"))])).is_err());
    }

    #[test]
    fn only_the_spotlight_verbs_take_a_folder_and_only_a_plain_one() {
        let takes = |v: &Verb, x: &str| {
            let a = v.args.iter().find(|a| a.name == "place")?;
            Some(check_arg(v.name, a, &s(x)).is_ok())
        };
        for v in VERBS {
            let spot = v.name.starts_with("spotlight.");
            if let Some(ok) = takes(v, "/Users/a/build") {
                assert_eq!(ok, spot, "{}", v.name);
            }
        }
        let v = find("spotlight.exclude").unwrap();
        for ok in [
            "library-caches",
            "~/boldos-worker",
            "~/My Code/",
            "/Users/a/é",
        ] {
            assert_eq!(takes(v, ok), Some(true), "{ok}");
        }
        let long = format!("/{}", "a".repeat(1024));
        for bad in [
            "",
            "/",
            "~",
            "~/",
            "//",
            "~bob/x",
            "git/x",
            "~/../b",
            "/Users/a/./b",
            "/a\nb",
            "/a\"b",
            "/a\\b",
            &long,
        ] {
            assert_eq!(takes(v, bad), Some(false), "{bad:?}");
        }
    }

    #[test]
    fn names_are_unique_and_args_are_not_paths() {
        let mut names: Vec<&str> = VERBS.iter().map(|v| v.name).collect();
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n, "duplicate verb name");
        for v in VERBS {
            assert!(
                v.name.chars().all(|c| c.is_ascii_lowercase() || c == '.'),
                "{}",
                v.name
            );
            let mut seen = Vec::new();
            for a in v.args {
                assert!(
                    !seen.contains(&a.name),
                    "{}: duplicate arg {}",
                    v.name,
                    a.name
                );
                seen.push(a.name);
                for bad in [
                    "path", "file", "dir", "url", "uri", "href", "cmd", "command", "script",
                ] {
                    // `filevault` holds "file" but names a closed enum, not a path.
                    let name = a.name.replace("filevault", "");
                    assert!(
                        !name.contains(bad),
                        "{}: path-like argument name '{}'",
                        v.name,
                        a.name
                    );
                }
                if let ArgKind::Enum(list) = a.kind {
                    assert!(
                        list.iter().all(|e| !e.contains('/')),
                        "{}: enum value looks like a path",
                        v.name
                    );
                }
            }
        }
    }

    /// Fuzz finding: with a key given twice, only the first value was checked (every reader here is
    /// first-wins), while the second rode along unchecked into the audit line and into the canonical args
    /// that the person who approves reads, where a last-wins reader would see the other value.
    #[test]
    fn a_key_given_twice_is_refused() {
        let v = find("app").unwrap();
        let args = Value::Obj(vec![
            ("app".to_string(), s("ollama")),
            ("app".to_string(), s("../../etc")),
        ]);
        assert!(validate_args(v, &args).is_err());
        let req = crate::json::parse(
            r#"{"v":1,"id":"x","verb":"status","verb":"uninstall","args":{},"plan":null,"caller":"cli"}"#,
        )
        .unwrap();
        assert!(crate::Request::from_json(&req).is_err());
    }

    /// Fuzz finding: an id whose first character is more than one byte (`"é"`) panicked in `id_ok` (a byte
    /// slice at index 1 inside the character) instead of being refused. helperd answered exit 70, not 64;
    /// `boldos mcp` and a bold-web connection thread died on it.
    #[test]
    fn a_multibyte_first_character_is_refused_not_a_panic() {
        for verb in ["app", "logs", "events", "model.pull", "setup.apply"] {
            let v = find(verb).unwrap();
            for bad in ["é", "éa", "\u{1f600}x", "ａ"] {
                let name = v.args[0].name;
                let r = std::panic::catch_unwind(|| validate_args(v, &obj(vec![(name, s(bad))])));
                assert!(matches!(r, Ok(Err(_))), "{verb} {name}={bad:?}: {r:?}");
            }
        }
    }

    #[test]
    fn secret_names_and_subjects_have_their_own_grammar() {
        let peek = find("secret").unwrap();
        let name_ok = |n: &str| validate_args(peek, &obj(vec![("secret", s(n))])).is_ok();
        assert!(name_ok("openai") && name_ok("gh-2") && name_ok(&"a".repeat(40)));
        for bad in ["-x", "a.b", "a_b", "A", "a:b", ""] {
            assert!(!name_ok(bad), "{bad}");
        }
        assert!(!name_ok(&"a".repeat(41)));
        let grant = find("secret.grant").unwrap();
        let to = |who: &str| {
            let args = obj(vec![("secret", s("openai")), ("subject", s(who))]);
            validate_args(grant, &args).is_ok()
        };
        for good in ["any", "agent:claude", "app:ollama", "row:demo"] {
            assert!(to(good), "{good}");
        }
        for bad in ["agent", "user:x", "agent:", "app:../x", "any:x"] {
            assert!(!to(bad), "{bad}");
        }
        assert!(!to("agent:a:b"));
        // An agent id is not a row id: `_` and a digit first are valid agent ids, and they are not refused.
        for good in ["agent:codex_cli", "agent:4o", "agent:claude.code"] {
            assert!(to(good), "{good}");
        }
        // A row or an app subject follows the supervisor's rule: a letter first, no `_`.
        for bad in ["row:4x", "row:a_b", "app:a_b", "row:-x"] {
            assert!(!to(bad), "{bad}");
        }
    }

    /// A row id is the supervisor's rule (`ident::id_ok`), the one definition.
    #[test]
    fn a_row_id_is_the_supervisors_rule() {
        let logs = find("logs").unwrap();
        let ok = |r: &str| validate_args(logs, &obj(vec![("row", s(r))])).is_ok();
        let long = "a".repeat(65);
        for id in ["demo", "ollama.serve", "a-1", "x_y", "9a", &long, ""] {
            assert_eq!(ok(id), crate::ident::id_ok(id), "{id:?}");
        }
    }

    /// Safety rule 1 (R1.3): a `secret_bytes` argument exists only on the four value verbs, and `redact_args`
    /// never lets a value through: not under its own key, a wrong key, a wrong type, or an unknown verb.
    #[test]
    fn secret_bytes_only_on_the_value_verbs_and_never_recorded() {
        let value_verbs = [
            "secret.add",
            "secret.rotate",
            "secret.check",
            "secret.redact",
        ];
        for v in VERBS {
            assert_eq!(
                v.takes_secret(),
                value_verbs.contains(&v.name),
                "{}",
                v.name
            );
        }
        let hide = |_: &str, t: &str| format!("fp:{}", t.len());
        let val = "sk-proj-SuperSecretValue0123456789";
        let add = obj(vec![("secret", s("openai")), ("value", s(val))]);
        let r = crate::json::to_string(&redact_args("secret.add", &add, &hide));
        assert!(!r.contains(val) && r.contains("\"secret\":\"openai\"") && r.contains("fp:"));
        let wrong_key = obj(vec![("secret", s("openai")), ("extra", s(val))]);
        let r = crate::json::to_string(&redact_args("secret.check", &wrong_key, &hide));
        assert!(!r.contains(val), "{r}");
        let bad_name = obj(vec![("secret", s(val)), ("value", s("x"))]);
        let r = crate::json::to_string(&redact_args("secret.add", &bad_name, &hide));
        assert!(
            !r.contains(val),
            "an invalid id is not recorded either: {r}"
        );
        let typo = obj(vec![("value", s(val))]);
        let r = crate::json::to_string(&redact_args("secret.ad", &typo, &hide));
        assert!(!r.contains(val), "{r}");
        // Negative control: a verb with no value argument keeps its args.
        let logs = obj(vec![("row", s("ollama"))]);
        assert_eq!(redact_args("logs", &logs, &hide), logs);
        // The check's error never quotes the value.
        let long = obj(vec![("secret", s("a")), ("value", s(&"z".repeat(9000)))]);
        let e = validate_args(find("secret.add").unwrap(), &long).unwrap_err();
        assert!(!e.contains("zzz"), "{e}");
    }

    #[test]
    fn args_are_checked_against_the_table() {
        let logs = find("logs").unwrap();
        assert!(validate_args(logs, &obj(vec![("row", s("ollama"))])).is_ok());
        assert!(
            validate_args(logs, &obj(vec![])).is_err(),
            "row is required"
        );
        assert!(validate_args(logs, &obj(vec![("row", s("../etc/passwd"))])).is_err());
        assert!(validate_args(logs, &obj(vec![("row", s("a")), ("grep", s("x"))])).is_err());
        let ev = find("events").unwrap();
        assert!(validate_args(ev, &obj(vec![("id", s("os.*")), ("summary", b(true))])).is_ok());
        assert!(validate_args(ev, &obj(vec![("min_sev", s("loud"))])).is_err());
        assert!(validate_args(ev, &obj(vec![("after", s("not-a-cursor"))])).is_err());
        let setup = find("setup.apply").unwrap();
        let ok = |n: &str| {
            validate_args(
                setup,
                &obj(vec![
                    ("preset", s("server")),
                    ("filevault", s("keep")),
                    ("name", s(n)),
                ]),
            )
            .is_ok()
        };
        assert!(ok("lab-1") && ok("m"));
        let use_ = |v: &str| {
            validate_args(
                setup,
                &obj(vec![
                    ("preset", s("server")),
                    ("filevault", s("keep")),
                    ("laptop_use", s(v)),
                ]),
            )
            .is_ok()
        };
        assert!(use_("stationary") && use_("portable") && !use_("auto") && !use_("both"));
        assert!(!ok("Lab") && !ok("-lab") && !ok("lab.local") && !ok(&"a".repeat(64)));
    }
}
