//! JSON Schema documents (draft 2020-12) for each record, generated from field tables (`rec`) in Rust.
//! `boldos schema` prints them; `docs/schemas/*.json` holds the committed copies; CI compares.
//!
//! A field table is the single description of its record's shape: it sits beside the record's parser, or here when
//! no parser in this crate reads the record. The enums come from
//! the same Rust types the code uses (`Src`, `Sev`, `ExitCode`, the verb table). A test checks that
//! the keys each record's `to_json` prints match its field table.

use crate::answers::ANSWERS;
use crate::catalog::{APP, COMPONENT, ORDER_PATTERN};
use crate::cursor;
use crate::envelope::AskWhere;
use crate::envelope::REQUEST;
use crate::event::{Sev, Src};
use crate::exit::ExitCode;
use crate::json::{self, arr, b, n, obj, s, Value};
use crate::package::PACKAGE;
use crate::rec::{opt, req, Field, Rec, Ty};
use crate::verb::{ArgKind, PRESETS, VERBS};
use crate::verify::Severity;

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

static VERIFY_LINE: Rec = Rec {
    name: "verify-line",
    title: "A verify line: one check, with what was wanted and what was found",
    open: false,
    fields: &[
        req(
            "module",
            Ty::Str,
            "Module or area, for example power or services.",
        ),
        req("check", Ty::Str, "Check name inside the module."),
        req(
            "want",
            Ty::Str,
            "The wanted value. The text info marks a fact that is never a failure.",
        ),
        req("got", Ty::Str, "The observed value."),
        req(
            "ok",
            Ty::Bool,
            "True when got matches want. A line whose want is info is a fact and reads true.",
        ),
        opt("detail", Ty::Str, "Short evidence for a person."),
        opt(
            "severity",
            Ty::Enum(&Severity::NAMES),
            "How much the line matters, set by the module. Absent means info. It never changes ok.",
        ),
        opt(
            "why",
            Ty::Str,
            "One line from the module: why the check matters.",
        ),
    ],
};

static ASK_USER: Rec = Rec {
    name: "ask-user",
    title: "A step only a human can do, in exact words (exit 3)",
    open: true,
    fields: &[
        req("why", Ty::Str, "Why a human is needed."),
        req("run", Ty::Str, "The exact command or action."),
        req(
            "where",
            Ty::Enum(&AskWhere::NAMES),
            "Where the human does it.",
        ),
        req(
            "expires",
            Ty::Str,
            "When the step stops working (UTC, trailing Z), else null.",
        )
        .nullable(),
    ],
};

static ENVELOPE: Rec = Rec {
    name: "envelope",
    title: "What every --json command prints",
    open: true,
    fields: &[
        req("ok", Ty::Bool, "True when the command reached its goal."),
        req("action", Ty::Str, "The verb that ran."),
        req("changed", Ty::Bool, "False on an idempotent repeat."),
        req("job", Ty::Str, "Job id of long work, else null.").nullable(),
        req("plan", Ty::Str, "Plan id, else null.").nullable(),
        req(
            "checks",
            Ty::ArrayOf(&VERIFY_LINE),
            "Verify lines for this action.",
        ),
        req("next", Ty::StrArray, "Commands to run next."),
        req("ask_user", Ty::Object(&ASK_USER), "Set with exit 3.").nullable(),
        req("error", Ty::Str, "One-line error, else null.").nullable(),
        req("suggestion", Ty::Str, "One-line fix, else null.").nullable(),
        opt("data", Ty::Any, "Verb-specific payload."),
    ],
};

static RESPONSE: Rec = Rec {
    name: "response",
    title: "A helper response, one JSON line on the socket",
    open: true,
    fields: &[
        req("v", Ty::IntConst(1), "Wire version."),
        req("id", Ty::Str, "The request id."),
        req("exit", Ty::ExitEnum, "The exit code the CLI uses."),
        req("envelope", Ty::Object(&ENVELOPE), "The envelope."),
    ],
};

static ERR: Rec = Rec {
    name: "event-err",
    title: "Event error",
    open: true,
    fields: &[
        req("code", Ty::Str, "Error code."),
        req("msg", Ty::Str, "Error text."),
    ],
};

static EVENT: Rec = Rec {
    name: "event",
    title: "bold.event/1: one event, one JSON line",
    open: true,
    fields: &[
        req(
            "v",
            Ty::IntConst(1),
            "Schema major. A minor change only adds fields.",
        ),
        req(
            "ts",
            Ty::Pattern("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\\.[0-9]{3}Z$"),
            "When it happened. UTC, ms, trailing Z.",
        ),
        opt("obs", Ty::Str, "When BoldOS read it, if over 1 s after ts."),
        req(
            "mono",
            Ty::Int,
            "Milliseconds on the boot's monotonic clock.",
        ),
        opt("mono_est", Ty::Bool, "True when mono was derived."),
        req("boot", Ty::Str, "kern.bootsessionuuid."),
        req("src", Ty::Enum(&Src::NAMES), "The writer stream."),
        req("seq", Ty::Int, "Per-stream counter. A gap means loss."),
        req("pid", Ty::Int, "The writer's pid."),
        req(
            "id",
            Ty::Pattern("^[a-z][a-z0-9_]*(\\.[a-z][a-z0-9_]*){1,2}$"),
            "Closed registry id, shape domain.object[.verb].",
        ),
        req("sev", Ty::Enum(&Sev::NAMES), "Severity."),
        req("msg", Ty::Str, "One line, at most 256 bytes."),
        opt("row", Ty::Str, "Supervisor row id."),
        opt(
            "txn",
            Ty::Str,
            "Transaction id, t-<UTC compact>-<verb>-<4 hex>.",
        ),
        opt(
            "data",
            Ty::Map,
            "Only the keys the id declares, at most 4 KB.",
        ),
        opt("err", Ty::Object(&ERR), "Error code and text."),
        opt("ref", Ty::Map, "Pointer to raw evidence."),
        opt("dur_ms", Ty::Int, "Duration of a long operation."),
        opt(
            "corrects",
            Ty::Str,
            "Cursor of an earlier event this one corrects.",
        ),
        opt(
            "untrusted",
            Ty::Bool,
            "True when msg or data hold text from outside BoldOS code.",
        ),
        opt("trunc", Ty::StrArray, "Fields that were cut."),
    ],
};

static EVENTS_META: Rec = Rec {
    name: "events-meta",
    title: "The last line of events --json",
    open: true,
    fields: &[
        req("meta", Ty::IntConst(1), "Marks the meta line."),
        req("v", Ty::IntConst(1), "Wire version."),
        req("count", Ty::Int, "Events printed."),
        req("truncated", Ty::Bool, "True when the limit cut the list."),
        req("more", Ty::Int, "Matching events the limit cut off."),
        req(
            "next_cursor",
            Ty::Str,
            "Pass to --after to resume, else null.",
        )
        .nullable(),
        req("bad_lines", Ty::Int, "Lines that did not parse."),
        req(
            "streams",
            Ty::Map,
            "Per stream: ok, or missing when it has no directory.",
        ),
    ],
};

fn enum_values(names: impl Iterator<Item = &'static str>) -> Value {
    arr(names.map(s).collect())
}

fn ty_value(t: Ty, nullable: bool) -> Vec<(&'static str, Value)> {
    let base = |name: &str| -> Value {
        if nullable {
            arr(vec![s(name), s("null")])
        } else {
            s(name)
        }
    };
    let with_enum = |vals: Value| vec![("type", base("string")), ("enum", vals)];
    match t {
        Ty::Str => vec![("type", base("string"))],
        Ty::Int => vec![("type", base("integer"))],
        Ty::Bool => vec![("type", base("boolean"))],
        Ty::Any => vec![],
        Ty::Map => vec![("type", base("object"))],
        Ty::IntConst(c) => vec![("type", base("integer")), ("const", n(c as f64))],
        Ty::Enum(list) => with_enum(enum_values(list.iter().copied())),
        Ty::VerbEnum => with_enum(enum_values(VERBS.iter().map(|v| v.name))),
        Ty::ExitEnum => vec![
            ("type", base("integer")),
            (
                "enum",
                arr(ExitCode::ALL
                    .iter()
                    .map(|e| n(f64::from(e.code())))
                    .collect()),
            ),
        ],
        Ty::StrArray => vec![
            ("type", base("array")),
            ("items", obj(vec![("type", s("string"))])),
        ],
        Ty::IntArray => vec![
            ("type", base("array")),
            ("items", obj(vec![("type", s("integer"))])),
        ],
        Ty::Pattern(p) => vec![("type", base("string")), ("pattern", s(p))],
        Ty::Object(rec) => {
            let mut o = rec_value(rec, false);
            if nullable {
                o = obj(vec![(
                    "oneOf",
                    arr(vec![obj(vec![("type", s("null"))]), o]),
                )]);
            }
            vec![("__inline", o)]
        }
        Ty::ArrayOf(rec) => vec![("type", base("array")), ("items", rec_value(rec, false))],
    }
}

fn field_value(fd: &Field) -> Value {
    let parts = ty_value(fd.ty, fd.nullable);
    let mut o = if let Some((_, inline)) = parts.iter().find(|(k, _)| *k == "__inline") {
        inline.clone()
    } else {
        obj(parts)
    };
    if let Value::Obj(kv) = &mut o {
        kv.push(("description".to_string(), s(fd.doc)));
    }
    o
}

fn rec_value(rec: &Rec, top: bool) -> Value {
    let mut o = obj(vec![]);
    if top {
        o.set("$schema", s(DIALECT));
        o.set("$id", s(&format!("urn:boldos:schema:{}", rec.name)));
        o.set("title", s(rec.title));
    }
    o.set("type", s("object"));
    o.set(
        "properties",
        Value::Obj(
            rec.fields
                .iter()
                .map(|fd| (fd.name.to_string(), field_value(fd)))
                .collect(),
        ),
    );
    o.set(
        "required",
        arr(rec
            .fields
            .iter()
            .filter(|fd| fd.required)
            .map(|fd| s(fd.name))
            .collect()),
    );
    o.set("additionalProperties", b(rec.open));
    o
}

fn exit_codes() -> Value {
    obj(vec![
        ("$schema", s(DIALECT)),
        ("$id", s("urn:boldos:schema:exit-codes")),
        ("title", s("Exit codes. There is no exit 1. x-command-codes: the codes only room, slot, vm run, sim run and browser run give.")),
        ("type", s("integer")),
        (
            "enum",
            arr(ExitCode::ALL
                .iter()
                .map(|e| n(f64::from(e.code())))
                .collect()),
        ),
        (
            "x-codes",
            arr(ExitCode::ALL
                .iter()
                .map(|e| {
                    obj(vec![
                        ("code", n(f64::from(e.code()))),
                        ("name", s(e.name())),
                        ("meaning", s(e.meaning())),
                    ])
                })
                .collect()),
        ),
        (
            "x-command-codes",
            arr(crate::exit::command_codes()
                .iter()
                .map(|c| {
                    obj(vec![
                        ("command", s(c.command)),
                        ("code", s(&c.code)),
                        ("name", s(c.name)),
                        ("meaning", s(c.meaning)),
                    ])
                })
                .collect()),
        ),
    ])
}

fn arg_kind_value(k: ArgKind) -> Value {
    match k {
        ArgKind::Id(kind) => obj(vec![
            ("kind", s("id")),
            ("of", s(&format!("{kind:?}").to_lowercase())),
        ]),
        ArgKind::Enum(list) => obj(vec![
            ("kind", s("enum")),
            ("values", enum_values(list.iter().copied())),
        ]),
        ArgKind::Int { min, max } => obj(vec![
            ("kind", s("int")),
            ("min", n(min as f64)),
            ("max", n(max as f64)),
        ]),
        ArgKind::Secs { min, max } => obj(vec![
            ("kind", s("seconds")),
            ("min", n(min as f64)),
            ("max", n(max as f64)),
        ]),
        ArgKind::Bool => obj(vec![("kind", s("bool"))]),
        ArgKind::Cursor => obj(vec![("kind", s("cursor"))]),
        ArgKind::SecretBytes { max } => {
            obj(vec![("kind", s("secret_bytes")), ("max", n(max as f64))])
        }
        ArgKind::Json { max } => obj(vec![("kind", s("json_object")), ("max", n(max as f64))]),
    }
}

/// Who may call a verb (`verb::Surfaces`): `cli` always, `mcp` for an MCP tool, `dashboard` for a verb the dashboard
/// calls, `dashboard_sign_in` for the verb only its sign-in calls, `delegate` for a verb a delegate may call,
/// `by_hand` for the owner's own act, which no approval opens.
fn surfaces_value(su: crate::verb::Surfaces) -> Value {
    let mut out = vec![s("cli")];
    if su.mcp {
        out.push(s("mcp"));
    }
    match su.web {
        crate::verb::Web::No => {}
        crate::verb::Web::Call => out.push(s("dashboard")),
        crate::verb::Web::SignIn => out.push(s("dashboard_sign_in")),
    }
    if su.delegate {
        out.push(s("delegate"));
    }
    if su.by_hand {
        out.push(s("by_hand"));
    }
    arr(out)
}

fn verbs() -> Value {
    obj(vec![
        ("$schema", s(DIALECT)),
        ("$id", s("urn:boldos:schema:verbs")),
        ("title", s("The verb table: the names a request may use, with tier, MCP class, who may call each and argument kinds")),
        ("type", s("string")),
        ("enum", enum_values(VERBS.iter().map(|v| v.name))),
        (
            "x-verbs",
            arr(VERBS
                .iter()
                .map(|v| {
                    obj(vec![
                        ("name", s(v.name)),
                        ("tier", n(f64::from(v.tier.number()))),
                        ("mcp", s(v.tier.mcp_name())),
                        ("surfaces", surfaces_value(v.surfaces)),
                        ("person_only", b(v.surfaces.person)),
                        ("cli_local", b(v.surfaces.local)),
                        ("args", arr(v.args.iter().map(|a| obj(vec![("name", s(a.name)), ("required", b(a.required)), ("type", arg_kind_value(a.kind))])).collect())),
                    ])
                })
                .collect()),
        ),
    ])
}

fn cursor_schema() -> Value {
    obj(vec![
        ("$schema", s(DIALECT)),
        ("$id", s("urn:boldos:schema:cursor")),
        (
            "title",
            s("Event cursor: one position per stream, segment.offset"),
        ),
        ("type", s("string")),
        ("pattern", s(cursor::PATTERN)),
        ("examples", arr(vec![s("c1:helperd=41.88123,sup=12.4410")])),
    ])
}

/// A component's feed (`bold-helperd`'s `feed::parse_component`): private, per box, signed like the BoldOS feed.
pub const COMPONENT_FEED_FORMAT: &str = "boldos.component-feed/1";
/// The most versions a component feed may withdraw.
pub const COMPONENT_FEED_MAX_WITHDRAWN: usize = 64;
/// The most token hashes a component feed may list (a box's live feed tokens, during a rotation more than one).
pub const COMPONENT_FEED_MAX_TOKENS: usize = 8;

pub static COMPONENT_FEED_RELEASE: Rec = Rec {
    name: "component-feed-release",
    title: "One release in a component feed",
    open: false,
    fields: &[
        req("version", Ty::Pattern(ORDER_PATTERN), "An orderable version; also the component dir name."),
        req("url", Ty::Pattern("^/v1/blob/[0-9a-f]{64}$"), "With auth: exactly /v1/blob/<sha256>."),
        req("sha256", Ty::Pattern("^[0-9a-f]{64}$"), "SHA-256 of the download."),
        req("size", Ty::Int, "Bytes of the download, 1 to 536870912."),
        opt("published", Ty::Str, "When it was published (shown only)."),
        opt("notes", Ty::Str, "Release notes or a link to them (shown only)."),
        opt("min_boldos", Ty::Pattern("^(0|[1-9][0-9]{0,8})\\.(0|[1-9][0-9]{0,8})\\.(0|[1-9][0-9]{0,8})$"), "The oldest BoldOS (MAJOR.MINOR.PATCH) that runs this release. A box on an older BoldOS skips it (never \
             downloads or holds it) and reads only its version and min_boldos, so a key it does not know refuses \
             nothing; it checks again after its next BoldOS update. A BoldOS before the first that reads this key \
             refuses the whole feed (docs/parts/apps.md, \"min_boldos\")."),
    ],
};

pub static COMPONENT_FEED: Rec = Rec {
    name: "component-feed",
    title: "A component's channel feed, signed with the component team's Developer ID in <path>.sig (docs/parts/apps.md)",
    open: false,
    fields: &[
        req("format", Ty::Enum(&[COMPONENT_FEED_FORMAT]), "The component feed format."),
        req("component", Ty::Pattern("^[a-z][a-z0-9.-]{0,63}$"), "The catalogue component name; it must be the channel's."),
        req("box", Ty::Pattern("^[a-z0-9-]{1,64}$"), "The vendor's id of the one box this feed is for. When the box's vault secret names a box, it must be that one."),
        req("token_sha256", Ty::StrArray, "1 to 8 SHA-256 values (64 lowercase hex digits), one per live feed token of that box. The box refuses the feed (blocked(feed_box)) unless the SHA-256 of its own token is listed."),
        req("generated_at", Ty::Int, "When the feed was signed, unix seconds. A feed older than the last one accepted for this component is refused."),
        req("expires_at", Ty::Int, "When the feed expires, unix seconds; at most the channel's max_days after generated_at."),
        req("releases", Ty::ArrayOf(&COMPONENT_FEED_RELEASE), "Each offered release, each version once."),
        opt("withdrawn", Ty::StrArray, "Orderable versions that never install, at most 64."),
    ],
};

/// The update feed (`docs/history/contract-v1-full.md`, "Update"; checked by `bold-helperd`'s `feed.rs`).
pub const FEED_FORMAT: &str = "boldos.feed/1";
pub const FEED_CHANNELS: [&str; 2] = ["stable", "beta"];

pub static FEED_RELEASE: Rec = Rec {
    name: "feed-release",
    title: "One release in the update feed",
    open: false,
    fields: &[
        req(
            "version",
            Ty::Pattern("^(0|[1-9][0-9]{0,8})\\.(0|[1-9][0-9]{0,8})\\.(0|[1-9][0-9]{0,8})$"),
            "MAJOR.MINOR.PATCH; also the release dir name.",
        ),
        req(
            "url",
            Ty::Pattern("^https://"),
            "The signed pkg (https only; a GitHub Releases asset is fine).",
        ),
        req(
            "sha256",
            Ty::Pattern("^[0-9a-f]{64}$"),
            "SHA-256 of the pkg.",
        ),
        req("size", Ty::Int, "Bytes of the pkg, 1 to 536870912."),
        opt("published", Ty::Str, "When it was published (shown only)."),
        opt(
            "notes",
            Ty::Str,
            "What the release changes, as plain text: `boldos update` and the dashboard show it before the release is \
             applied. A Mac drops control characters and escape sequences and keeps 16 KiB.",
        ),
    ],
};

pub static FEED: Rec = Rec {
    name: "feed",
    title: "The public update feed.json, signed with Developer ID in feed.json.sig (docs/parts/update.md); each pkg is also checked",
    open: false,
    fields: &[
        req("format", Ty::Enum(&[FEED_FORMAT]), "The feed format."),
        req("channel", Ty::Enum(&FEED_CHANNELS), "The channel this feed serves."),
        req("generated_at", Ty::Int, "When the feed was signed, unix seconds. A feed older than the last one accepted is refused."),
        req("expires_at", Ty::Int, "When the feed expires, unix seconds; at most 90 days after generated_at. An expired feed is refused."),
        req("releases", Ty::ArrayOf(&FEED_RELEASE), "Each offered release. helperd takes the highest above the installed one that is not marked bad."),
    ],
};

// R1.2 needs: the needs list (`catalog/needs.json`) and the owner's decisions file (`<state>/decisions.json`).
const PLAIN_ID: &str = "^[a-z0-9][a-z0-9_-]{0,39}$";

static NEED_DETECT: Rec = Rec {
    name: "need-detect",
    title: "The detector line that says the owner's tool is there",
    open: false,
    fields: &[
        req("module", Ty::Pattern(PLAIN_ID), "A verify_only module that runs as the owner."),
        req("check", Ty::Pattern(PLAIN_ID), "The check of that module; a got of absent, none, n/a, no, unset, unknown or missing means not there."),
    ],
};

static NEED_TOOL: Rec = Rec {
    name: "need-tool",
    title: "A tool that can answer a need",
    open: false,
    fields: &[
        req("id", Ty::Pattern(PLAIN_ID), "The tool id (needs.set's tool)."),
        req("name", Ty::Str, "The display name."),
        opt("detect", Ty::Object(&NEED_DETECT), "How BoldOS sees the owner's copy; null: the tool cannot be yours.").nullable(),
        opt("checks", Ty::StrArray, "More checks of the detector module that must not be red after a swap to yours."),
        opt("app", Ty::Pattern(PLAIN_ID), "The catalogue app that makes the tool ours; null: BoldOS cannot install it, so ours is refused.").nullable(),
    ],
};

static NEED: Rec = Rec {
    name: "need",
    title: "One need",
    open: false,
    fields: &[
        req(
            "id",
            Ty::Pattern(PLAIN_ID),
            "The need id (needs.set's need).",
        ),
        req("name", Ty::Str, "The display name."),
        req("summary", Ty::Str, "One line."),
        req(
            "defends",
            Ty::Bool,
            "Turning it off lowers the Mac's defences: needs.set <need> off is asked (Tier 2).",
        ),
        req(
            "tools",
            Ty::ArrayOf(&NEED_TOOL),
            "The tools that can answer it, in the order a default answer picks them.",
        ),
    ],
};

static NEEDS: Rec = Rec {
    name: "needs",
    title: "The needs list, catalog/needs.json, built into bold-helperd (docs/parts/needs.md)",
    open: false,
    fields: &[
        req("format", Ty::IntConst(1), "The format."),
        req(
            "needs",
            Ty::ArrayOf(&NEED),
            "Each need, in the order boldos needs lists them.",
        ),
    ],
};

static DECISIONS: Rec = Rec {
    name: "decisions",
    title: "The owner's decisions, <state>/decisions.json: root-owned 0644, changed only by helperd's verbs (docs/parts/needs.md)",
    open: false,
    fields: &[
        opt("v", Ty::IntConst(1), "The format; written by setup.apply."),
        opt("at", Ty::Str, "When setup.apply wrote it."),
        opt("preset", Ty::Enum(&PRESETS), "The preset setup applied (before 2026-12-16 the key was profile)."),
        opt("filevault", Ty::Str, "The FileVault choice (setup), empty when none."),
        opt("name", Ty::Str, "The host label (setup), or null.").nullable(),
        opt("txn", Ty::Str, "The setup transaction, or null.").nullable(),
        opt("prefs", Ty::Map, "{\"<pref>\":\"<value>\"}: only the preferences the owner set that differ from the default (prefs.set). Every value is a string."),
        opt("prefs_at", Ty::Map, "{\"<pref>\":\"<ts>\"}: when each was set."),
        opt("needs", Ty::Map, "{\"<need>\":{\"answer\":\"ours|yours|off\",\"tool\":\"<id>\"|null,\"at\":\"<ts>\"}}: the answers the owner recorded (needs.set)."),
    ],
};

/// The install `state` of `status.json`. The pkg writes `needs_decisions`; `setup.apply` moves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallState {
    NeedsDecisions,
    Ready,
}

impl InstallState {
    pub const fn as_str(self) -> &'static str {
        match self {
            InstallState::NeedsDecisions => "needs_decisions",
            InstallState::Ready => "ready",
        }
    }
}

const INSTALL_STATES: [&str; 2] = [
    InstallState::NeedsDecisions.as_str(),
    InstallState::Ready.as_str(),
];
/// The `last_result` of a last change.
const LAST_RESULTS: [&str; 4] = ["committed", "awaiting_confirm", "restored", "degraded"];

static STATUS_FILE: Rec = Rec {
    name: "status-file",
    title: "The install state and the last change, <state>/status.json: root-owned 0644. boldos status shows it as last_change (docs/parts/helperd.md)",
    open: false,
    fields: &[
        req("v", Ty::IntConst(1), "The format."),
        opt("state", Ty::Enum(&INSTALL_STATES), "The install state. The pkg writes needs_decisions; setup moves it."),
        opt("installed_at", Ty::Str, "When the pkg installed BoldOS on this Mac. Until 2026-12-17 the pkg called it ts: a reader shows ts as installed_at, and the next write stores it under this name."),
        opt("state_at", Ty::Str, "When state last got its current value. Absent in a file from before 2026-12-17 until its state next changes."),
        opt("at", Ty::Str, "When the last change (last_result) was written."),
        opt("preset", Ty::Enum(&PRESETS), "The preset of the last change."),
        opt("last_txn", Ty::Str, "The transaction of the last change."),
        opt("last_result", Ty::Enum(&LAST_RESULTS), "committed, awaiting_confirm (a dead-man is armed), restored (it fired), or degraded."),
        opt("modules", Ty::StrArray, "The modules of the last change."),
        opt("differences", Ty::StrArray, "The checks that differ from the snapshot (degraded only)."),
        opt("app", Ty::Str, "The app an expose guard could not take down (degraded only)."),
        opt("next", Ty::Str, "The next step for a person (degraded only)."),
    ],
};

const RECORDS: [&Rec; 15] = [
    &REQUEST,
    &RESPONSE,
    &ENVELOPE,
    &VERIFY_LINE,
    &EVENT,
    &EVENTS_META,
    &ANSWERS,
    &APP,
    &PACKAGE,
    &COMPONENT,
    &FEED,
    &COMPONENT_FEED,
    &NEEDS,
    &DECISIONS,
    &STATUS_FILE,
];

/// The names `boldos schema` knows, in print order.
pub fn names() -> Vec<&'static str> {
    let mut v = vec!["exit-codes", "verbs"];
    v.extend(RECORDS.iter().map(|r| r.name));
    v.push("cursor");
    v
}

/// One schema as pretty JSON text with a trailing newline. None for an unknown name.
pub fn schema(name: &str) -> Option<String> {
    let v = match name {
        "exit-codes" => exit_codes(),
        "verbs" => verbs(),
        "cursor" => cursor_schema(),
        other => rec_value(RECORDS.iter().find(|r| r.name == other)?, true),
    };
    Some(format!("{}\n", json::to_pretty(&v)))
}

/// Every schema as `(name, text)`. The committed file for a name is `docs/schemas/<name>.json`.
pub fn schemas() -> Vec<(&'static str, String)> {
    names()
        .into_iter()
        .filter_map(|nm| schema(nm).map(|t| (nm, t)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::{AskUser, Caller, Envelope, Request, Response};
    use crate::event::{self, EventsMeta};
    use crate::verify::VerifyLine;

    /// The keys a record prints must be the keys its field table declares, and every required key
    /// must be there. This is what ties `to_json` to the schema.
    fn same_keys(rec: &Rec, v: &Value) {
        let kv = v
            .as_obj()
            .unwrap_or_else(|| panic!("{}: not an object", rec.name));
        for (k, val) in kv {
            let fd = rec
                .fields
                .iter()
                .find(|fd| fd.name == k)
                .unwrap_or_else(|| panic!("{}: prints '{k}', which the schema lacks", rec.name));
            match (fd.ty, val) {
                (Ty::Object(r), Value::Obj(_)) => same_keys(r, val),
                (Ty::ArrayOf(r), Value::Arr(list)) => list.iter().for_each(|x| same_keys(r, x)),
                _ => {}
            }
        }
        for fd in rec.fields.iter().filter(|fd| fd.required) {
            assert!(
                v.get(fd.name).is_some(),
                "{}: '{}' is not printed",
                rec.name,
                fd.name
            );
        }
    }

    #[test]
    fn schemas_parse_and_match_what_the_code_prints() {
        let all = schemas();
        assert_eq!(all.len(), names().len());
        for (name, text) in &all {
            let v = json::parse(text).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(v.str_of("$schema").as_deref(), Some(DIALECT), "{name}");
        }
        let mut env = Envelope::new("verify", false);
        env.checks.push(VerifyLine {
            module: "power".into(),
            check: "sleep".into(),
            want: "0".into(),
            got: "10".into(),
            ok: false,
            detail: "d".into(),
            ..Default::default()
        });
        env.ask_user = Some(AskUser::new("w", "r", AskWhere::Dashboard));
        env.data = Some(obj(vec![("x", n(1.0))]));
        let resp = Response {
            id: "r".into(),
            exit: ExitCode::VerifyFailed,
            envelope: env.clone(),
        };
        let req = Request {
            id: "r".into(),
            verb: "events".into(),
            args: obj(vec![]),
            plan: None,
            caller: Caller::Mcp,
            tty: true,
            passphrase: Some(crate::envelope::Secret::new("p".into())),
            delegate: Some(crate::envelope::Secret::new("d".into())),
        };
        let meta = EventsMeta {
            count: 1,
            truncated: false,
            more: 0,
            next_cursor: None,
            bad_lines: 0,
            streams: vec![("helperd".into(), "ok".into())],
        };
        same_keys(&REQUEST, &req.to_json());
        same_keys(&RESPONSE, &resp.to_json());
        same_keys(&ENVELOPE, &env.to_json());
        same_keys(&VERIFY_LINE, &env.checks[0].to_json());
        same_keys(&EVENT, &event::sample().to_json());
        same_keys(&EVENTS_META, &meta.to_json());
        let app = crate::catalog::parse_app(&json::parse(crate::catalog::tests::OLLAMA).unwrap())
            .unwrap();
        same_keys(&APP, &app.to_json());
        let mut sa_app = app.clone();
        sa_app.session_agent = Some(crate::catalog::SessionAgent {
            run: vec!["x".into()],
            port: 1,
            env: vec![("A".into(), "b".into())],
            health_http: Some("/v1/models".into()),
        });
        same_keys(&APP, &sa_app.to_json());
        let mut sb_app = app.clone();
        sb_app.sandbox = crate::sandbox::Policy {
            connect: vec!["preowned".into()],
            any_local_port: Some("a runner on a free port".into()),
            gpu: Some("a model".into()),
            off: vec![("ollama".into(), "it sandboxes itself".into())],
            vm_launcher: vec![(
                "ollama-vm".into(),
                vec!["bin/vm-row".into(), "--cell".into()],
            )],
        };
        same_keys(&APP, &sb_app.to_json());
        let mes = crate::package::tests::mes_app();
        same_keys(&APP, &mes.to_json());
        let m = crate::package::parse_manifest(crate::package::tests::MES_MANIFEST, &mes).unwrap();
        same_keys(&PACKAGE, &m.to_json());
        let sapp = crate::package::tests::session_app();
        same_keys(&APP, &sapp.to_json());
        let sm = crate::package::parse_manifest(&crate::package::tests::session_manifest(), &sapp)
            .unwrap();
        same_keys(&PACKAGE, &sm.to_json());
        let needs = json::parse(include_str!("../../../catalog/needs.json")).unwrap();
        same_keys(&NEEDS, &needs);
    }

    #[test]
    fn the_component_schema_takes_every_shipped_pin() {
        let pins = json::parse(include_str!("../../../catalog/components.json")).unwrap();
        for (name, pin) in pins.get("components").and_then(Value::as_obj).unwrap() {
            for (key, val) in pin.as_obj().unwrap() {
                let field = COMPONENT.fields.iter().find(|f| f.name == key);
                let field = field.unwrap_or_else(|| panic!("{name}: the schema has no '{key}'"));
                if key == "url" {
                    let Ty::Pattern(p) = field.ty else {
                        panic!("url has no pattern")
                    };
                    let mut starts = p
                        .trim_start_matches(['^', '('])
                        .trim_end_matches(')')
                        .split('|');
                    let url = val.as_str().unwrap();
                    assert!(
                        starts.any(|s| url.starts_with(s)),
                        "{name}: {p} refuses {url}"
                    );
                }
            }
        }
    }
}
