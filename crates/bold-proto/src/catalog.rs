//! The app catalogue (`docs/history/architecture-v0.1.md` section 9, `docs/contract.md` "Apps"). The release build joins
//! every hand-written `catalog/native/<id>/app.json` into `<release>/catalog/catalog.json`
//! (`{"format":1,"apps":[...]}`) and copies `catalog/components.json` next to it. helperd reads both and
//! checks them here, strictly: an unknown key anywhere is refused, ids follow the id rules, the only
//! placeholders are `${component}`, `${data}` and `${bin}` (and only in `run`, `env`, `cwd`, `ready` and
//! `health`), and every row and session agent binds loopback only. Pure: no file is read here.

use crate::grant::{texts, PACKAGE_REF};
use crate::ident::{id_ok, rel_ok, sha256_ok, team_ok, version_ok};
use crate::json::{self, arr, n, obj, s, Value};
use crate::rec::{opt, req, Rec, Ty};
use crate::sandbox::SANDBOX;

pub const FORMAT: i64 = 1;
pub(crate) static APP: Rec = Rec {
    name: "app",
    title: "One catalogue app, catalog/native/<id>/app.json (checked by bold_proto::catalog)",
    open: false,
    fields: &[
        req("format", Ty::IntConst(1), "The app format."),
        req("id", Ty::Pattern("^[a-z][a-z0-9.-]{0,63}$"), "The catalogue id; also the row id prefix."),
        req("name", Ty::Str, "The display name."),
        req("summary", Ty::Str, "One line."),
        req("tier", Ty::Enum(&TIERS), "verified: tested on macOS."),
        opt("component", Ty::Str, "A key in components.json, or null.").nullable(),
        opt("bundled", Ty::Str, "A dir under the release's libexec/ (a binary we build and sign), or null.").nullable(),
        opt("data", Ty::StrArray, "Dirs made under ${data}, owned by _boldsvc."),
        opt("ports", Ty::IntArray, "Every loopback port the app uses (1024-65535)."),
        opt("rows", Ty::Any, "Registry rows (docs/parts/supervisor.md) with placeholders ${component}, ${data}, ${bin}; ids '<id>' or '<id>-<name>'."),
        opt("session_agent", Ty::Object(&SESSION_AGENT), "An owner-session LaunchAgent, or null.").nullable(),
        opt("lan", Ty::Map, "How the app binds the LAN address after expose.lan: {env:{NAME:text}, health_args:[text]}, ${lan} is the address. Absent: the app cannot be exposed on the LAN.").nullable(),
        opt("package", Ty::Object(&PACKAGE_REF), "A package app: its pinned pkg ships boldos.json (schema package), checked against this grant. rows and session_agent are then absent.").nullable(),
        opt("sandbox", Ty::Object(&SANDBOX), "The row sandbox (docs/parts/sandbox.md): what the catalogue opens in the profile of each native row. Absent: a profile with only the app's own ports."),
        opt("pool_tested", Ty::Bool, "The app was tested with its rows running as its own pool user: only then does `boldos app isolate` move it. Absent: false."),
        opt("apple_silicon", Ty::Bool, "The app runs only on a Mac with Apple silicon: on an Intel Mac it is listed and refused. Absent: false."),
    ],
};
pub const LAN_KEYS: [&str; 2] = ["env", "health_args"];
/// The one placeholder of the `lan` block: the host address the app binds on `expose.lan`.
pub const LAN_TOKEN: &str = "${lan}";
pub const TIERS: [&str; 2] = ["verified", "community"];
pub(crate) static COMPONENT: Rec = Rec {
    name: "component",
    title: "One pinned third-party component: the value of components.json components.<name>",
    open: false,
    fields: &[
        req("version", Ty::Pattern("^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$"), "The upstream version; a path segment."),
        req("url", Ty::Pattern("^(https://|/v1/blob/)"), "The download URL: https, or with auth a path under /v1/blob/."),
        req("sha256", Ty::Pattern("^[0-9a-f]{64}$"), "SHA-256 of the download."),
        req("size", Ty::Int, "Bytes of the download."),
        req("team_id", Ty::Pattern("^[A-Z0-9]{10}$"), "The upstream Apple Team ID that must sign exe."),
        req("archive", Ty::Enum(&ARCHIVES), "How to unpack it. pkg: a package app's signed installer package, expanded with pkgutil; its scripts never run."),
        req("exe", Ty::Str, "The executable, relative to the unpacked dir."),
        req("license", Ty::Str, "The upstream license."),
        opt("note", Ty::Str, "Why a pin is as it is."),
        opt("auth", Ty::Str, "The vault secret <name>-<name> that opens a private download; url is then a path under /v1/blob/."),
        opt("channel", Ty::Object(&COMPONENT_CHANNEL), "A signed component feed that may move this pin up (needs auth and an orderable version)."),
    ],
};
pub(crate) static COMPONENT_CHANNEL: Rec = Rec {
    name: "component-channel",
    title: "A component's channel: a feed signed by the component's own team_id that may offer a newer pin",
    open: false,
    fields: &[
        req("path", Ty::Pattern("^/v1/component/[a-z][a-z0-9.-]{0,63}/[a-z0-9._/-]*\\.json$"), "The feed's path on the auth secret's host; the signature is at path + .sig. At most 256 bytes, no '..'."),
        req("min_version", Ty::Pattern(ORDER_PATTERN), "Nothing below this version ever installs; at most the pin's version."),
        req("max_days", Ty::Int, "The longest lifetime (expires_at - generated_at) a feed may have, 1 to 90 days."),
    ],
};
/// A channel's feed path starts with this, then the component's name and `/`.
pub const CHANNEL_PATH: &str = "/v1/component/";
/// The longest channel path.
pub const CHANNEL_PATH_MAX: usize = 256;
/// The longest lifetime a channel may allow its feed, in days (the BoldOS feed's own cap).
pub const CHANNEL_MAX_DAYS: i64 = 90;
/// An orderable version ([`Order`]): 1 to 8 digit groups split by `.` or `-`, no leading zero.
pub(crate) const ORDER_PATTERN: &str = "^(0|[1-9][0-9]{0,8})([.-](0|[1-9][0-9]{0,8})){0,7}$";
/// The most digit groups in an orderable version.
pub const ORDER_GROUPS: usize = 8;
/// The path prefix of a private download: the host comes from the vault secret, never from the catalogue.
pub const AUTH_PATH: &str = "/v1/blob/";
/// `pkg`: a vendor's signed installer package, only for a package app (`crate::grant`). helperd checks its
/// signature with `pkgutil --check-signature` and expands it with `pkgutil --expand-full`; its scripts never run.
pub const ARCHIVES: [&str; 4] = ["tgz", "zip", "pkg", "none"];
/// The registry row fields an app row may use (`docs/parts/supervisor.md`). `label`, `outside`, `tree` and
/// `schedule` are left out: an app is a plain loopback server in the `bold` tree.
pub const ROW_KEYS: [&str; 23] = [
    "id",
    "kind",
    "tier",
    "managed",
    "expect",
    "port",
    "bind",
    "run",
    "env",
    "cwd",
    "after",
    "ready",
    "health",
    "onDemand",
    "restart",
    "log",
    "rssCapMb",
    "disclaim",
    "stopGraceS",
    // The resource guard (`docs/parts/guard.md`). `priority` may be `normal` or `background`: `control` is for
    // BoldOS's own rows, which the memory shed never stops, so an app may not claim it. `critical` (shed last, never
    // marked) is for a package app whose grant says so, never a catalogue row.
    "priority",
    "limits",
    "writeBudgetGbDay",
    // `pcontrolKill: true` starts a `normal` row under `taskpolicy -P kill` (a `background` row always is).
    "pcontrolKill",
];
pub(crate) static SESSION_AGENT: Rec = Rec {
    name: "session-agent",
    title: "An owner-session LaunchAgent (SPIKE-9): loopback only",
    open: false,
    fields: &[
        req("run", Ty::StrArray, "The argv; placeholders allowed."),
        req(
            "port",
            Ty::Int,
            "The loopback port it serves (in the app's ports).",
        ),
        opt(
            "env",
            Ty::Map,
            "Environment, text values; placeholders allowed.",
        ),
        opt(
            "health",
            Ty::Map,
            "{\"http\":\"/<path>\"}: the probe on 127.0.0.1:<port> while the owner is logged in.",
        ),
    ],
};
pub const PLACEHOLDERS: [&str; 3] = ["component", "data", "bin"];
/// The row fields that may hold a placeholder.
const PLACEHOLDER_FIELDS: [&str; 5] = ["run", "env", "cwd", "ready", "health"];

#[derive(Clone, Debug, PartialEq)]
pub struct SessionAgent {
    pub run: Vec<String>,
    pub port: i64,
    pub env: Vec<(String, String)>,
    /// The http path the probe asks on `127.0.0.1:<port>` (`/v1/models`); None: a tcp probe.
    pub health_http: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct App {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub tier: String,
    pub component: Option<String>,
    pub bundled: Option<String>,
    pub data: Vec<String>,
    pub ports: Vec<i64>,
    /// Registry rows with placeholders (`resolve` fills them in).
    pub rows: Vec<Value>,
    pub session_agent: Option<SessionAgent>,
    /// How the app binds the LAN address after `expose.lan`: `{"env":{NAME:text},"health_args":[text]}`, where
    /// `${lan}` is the address. None: the app cannot be exposed on the LAN. `env` is added to every row and
    /// `health_args` to the end of every `health.cmd` (a loopback-only probe needs the address too).
    pub lan: Option<Value>,
    /// A package app: the pkg, its manifest and the grant (`crate::grant`). Its rows come from the manifest.
    pub package: Option<crate::grant::PackageRef>,
    /// The row sandbox (`docs/parts/sandbox.md`): what the catalogue opens in the rows' profiles, and the rows it starts
    /// with none. The default: every native row has a profile with only the app's own ports.
    pub sandbox: crate::sandbox::Policy,
    /// Tested with its rows running as its own pool user (`app.isolate` refuses any other app). Absent: false.
    pub pool_tested: bool,
    /// Runs only on Apple silicon (`app.install` refuses it on an Intel Mac). Absent: false.
    pub apple_silicon: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Component {
    pub name: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub team_id: String,
    pub archive: String,
    /// The executable, relative to the unpacked component dir.
    pub exe: String,
    pub license: String,
    pub note: Option<String>,
    /// The vault secret (`<component>-<name>`) that holds `{"base":"https://host","token":"..."}`. When set, `url` is a
    /// path that starts with `/v1/blob/` and helperd joins it to `base`; the token goes in an `Authorization` header.
    pub auth: Option<String>,
    /// A signed channel that may offer a newer pin (`docs/parts/apps.md`). None: the pin moves only with a release.
    pub channel: Option<Channel>,
}

/// A component's channel: a feed at `path` (on the host of the `auth` secret), signed by the component's own
/// `team_id` (Developer ID Application, as the BoldOS feed), that may offer a version above the installed one. Nothing
/// below `min_version` ever installs; a feed that is valid for more than `max_days` days is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    pub path: String,
    pub min_version: String,
    pub max_days: i64,
}

/// An orderable version: 1 to 8 groups of digits split by `.` or `-`, no leading zero, each at most 9 digits.
/// `1.0-435` and `1.0.435` are both (1, 0, 435): the catalogue spelling and the PackageInfo spelling of one version.
/// Groups compare in order; a version that is a prefix of another is the lower one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Order(pub Vec<u32>);

impl Order {
    pub fn parse(t: &str) -> Option<Order> {
        let groups: Vec<&str> = t.split(['.', '-']).collect();
        if groups.len() > ORDER_GROUPS {
            return None;
        }
        groups
            .iter()
            .map(|g| {
                let ok = !g.is_empty()
                    && g.len() <= 9
                    && g.bytes().all(|c| c.is_ascii_digit())
                    && (*g == "0" || !g.starts_with('0'));
                ok.then(|| g.parse().ok()).flatten()
            })
            .collect::<Option<Vec<u32>>>()
            .map(Order)
    }
}

/// A channel path: `/v1/component/<component>/`, then plain segments of `a-z 0-9 . _ -`, ending in `.json`; no
/// `..`, no empty segment, at most 256 bytes. The signature is at the path with `.sig` added.
pub fn channel_path_ok(component: &str, path: &str) -> bool {
    let prefix = format!("{CHANNEL_PATH}{component}/");
    path.len() <= CHANNEL_PATH_MAX
        && path.ends_with(".json")
        && path.strip_prefix(&prefix).is_some_and(|rest| {
            rel_ok(rest)
                && rest.bytes().all(|c| {
                    c.is_ascii_lowercase()
                        || c.is_ascii_digit()
                        || matches!(c, b'.' | b'_' | b'-' | b'/')
                })
                && !rest.contains("..")
        })
}

/// Parse and check a component's `channel` block against its pin. Every problem goes to `p`.
fn parse_channel(at: &str, comp: &Component, v: &Value, p: &mut Vec<String>) -> Option<Channel> {
    let at = format!("{at}: channel");
    let n0 = p.len();
    if v.as_obj().is_none() {
        p.push(format!("{at}: not an object"));
        return None;
    }
    for k in COMPONENT_CHANNEL.unknown_keys(v) {
        p.push(format!("{at}: unknown key '{k}'"));
    }
    let path = v.str_of("path").unwrap_or_default();
    if !channel_path_ok(&comp.name, &path) {
        p.push(format!(
            "{at}: path must be {CHANNEL_PATH}{}/<name>.json (a-z 0-9 . _ -, at most {CHANNEL_PATH_MAX} bytes)",
            comp.name
        ));
    }
    if comp.auth.is_none() {
        p.push(format!(
            "{at}: a channel needs auth (a public channel is not supported)"
        ));
    }
    let min_version = v.str_of("min_version").unwrap_or_default();
    match (Order::parse(&min_version), Order::parse(&comp.version)) {
        (Some(min), Some(pin)) if min <= pin => {}
        (Some(_), Some(_)) => p.push(format!(
            "{at}: min_version {min_version} is above the pin's version {}",
            comp.version
        )),
        (None, _) => p.push(format!(
            "{at}: min_version must be an orderable version (digit groups split by . or -)"
        )),
        (_, None) => p.push(format!(
            "{at}: the pin's version {} is not orderable (digit groups split by . or -), so it cannot have a channel",
            comp.version
        )),
    }
    let max_days = v
        .get("max_days")
        .and_then(Value::as_i64)
        .filter(|d| (1..=CHANNEL_MAX_DAYS).contains(d));
    if max_days.is_none() {
        p.push(format!(
            "{at}: max_days must be an integer from 1 to {CHANNEL_MAX_DAYS}"
        ));
    }
    (p.len() == n0).then(|| Channel {
        path,
        min_version,
        max_days: max_days.unwrap_or(0),
    })
}

/// An `auth` secret name: `<component name>-` then 1 to 32 of `a-z 0-9 -`, so a pin never names another app's secret.
pub fn auth_ok(component: &str, auth: &str) -> bool {
    auth.strip_prefix(component)
        .and_then(|r| r.strip_prefix('-'))
        .is_some_and(|r| {
            (1..=32).contains(&r.len())
                && r.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Every `${...}` in `text` names one of the three placeholders.
fn placeholders_ok(text: &str) -> Result<(), String> {
    let mut rest = text;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        let Some(end) = after.find('}') else {
            return Err(format!("unclosed placeholder in '{text}'"));
        };
        if !PLACEHOLDERS.contains(&&after[..end]) {
            return Err(format!(
                "unknown placeholder '${{{}}}' (only ${{component}}, ${{data}}, ${{bin}})",
                &after[..end]
            ));
        }
        rest = &after[end + 1..];
    }
    Ok(())
}

fn each_string<'a>(v: &'a Value, f: &mut dyn FnMut(&'a str)) {
    match v {
        Value::Str(t) => f(t),
        Value::Arr(a) => a.iter().for_each(|x| each_string(x, f)),
        Value::Obj(kv) => kv.iter().for_each(|(k, x)| {
            f(k);
            each_string(x, f)
        }),
        _ => {}
    }
}

/// One text holds no address that leaves the box: every IPv4 literal is `127.x.x.x`, and every IPv6 literal (and every
/// other word with a `::`) is `::1`, short or in full. `0.0.0.0` and `[::]` are refused this way. A full address that
/// touches a port or a word (9 or 10 groups) is refused too: write it in brackets.
fn loopback_text(t: &str) -> Result<(), String> {
    for tok in t.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let parts: Vec<&str> = tok.split('.').collect();
        let ipv4 = parts.len() == 4
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok());
        if ipv4 && parts[0] != "127" {
            return Err(format!("'{t}' names a non-loopback address ({tok})"));
        }
    }
    for tok in t.split(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.')) {
        let v6 = tok.parse::<std::net::Ipv6Addr>();
        let groups: Vec<&str> = tok.split(':').filter(|g| !g.is_empty()).collect();
        // After a full address the last group can be a port of 5 digits.
        let (last, others) = groups.split_last().unwrap_or((&"", &[]));
        let port = others.len() >= 8 && last.len() == 5 && last.parse::<u16>().is_ok();
        let short = others.iter().all(|g| g.len() <= 4) && (last.len() <= 4 || port);
        let touched = (8..=10).contains(&groups.len()) && short;
        if v6.map_or(tok.contains("::") || touched, |a| !a.is_loopback()) {
            return Err(format!("'{t}' names a non-loopback IPv6 address"));
        }
    }
    Ok(())
}

/// `run[0]` sits in the component (or bundled) dir or in `/Library/BoldOS/bin`: it starts with
/// `${component}/` or `${bin}/` and has no `..`.
fn run0_ok(r0: Option<&str>) -> bool {
    r0.is_some_and(|r| {
        let rest = r
            .strip_prefix("${component}/")
            .or_else(|| r.strip_prefix("${bin}/"));
        rest.is_some_and(rel_ok)
    })
}

/// A probe (`ready`/`health`) may only name the loopback host.
fn probe_loopback(p: &Value, at: &str) -> Result<(), String> {
    match p.str_of("host").as_deref() {
        None | Some("127.0.0.1") | Some("localhost") => Ok(()),
        Some(h) => Err(format!("{at}: probe host '{h}' is not loopback")),
    }
}

/// Check one row: allowed keys, a row id of the app, placeholders only where allowed, loopback only.
pub fn check_row(app: &str, row: &Value, i: usize) -> Vec<String> {
    let mut p = Vec::new();
    let id = row.str_of("id").unwrap_or_default();
    let at = format!("{app}: row {i} ({id})");
    let Some(kv) = row.as_obj() else {
        return vec![format!("{at}: not an object")];
    };
    for (k, v) in kv {
        if !ROW_KEYS.contains(&k.as_str()) {
            p.push(format!("{at}: unknown key '{k}'"));
            continue;
        }
        let mut bad = Vec::new();
        each_string(v, &mut |t| {
            if t.contains("${") {
                if !PLACEHOLDER_FIELDS.contains(&k.as_str()) {
                    bad.push(format!("{at}: {k}: a placeholder is not allowed here"));
                } else if let Err(e) = placeholders_ok(t) {
                    bad.push(format!("{at}: {k}: {e}"));
                }
            }
            if matches!(k.as_str(), "run" | "env") {
                if let Err(e) = loopback_text(t) {
                    bad.push(format!("{at}: {k}: {e}"));
                }
            }
        });
        p.extend(bad);
    }
    if row
        .field("pcontrolKill")
        .is_some_and(|x| x.as_bool().is_none())
    {
        p.push(format!("{at}: pcontrolKill must be true or false"));
    }
    if let Some(pr) = row.field("priority") {
        if !matches!(pr.as_str(), Some("normal" | "background")) {
            p.push(format!("{at}: priority must be normal or background"));
        }
    }
    if !(id == app || id.strip_prefix(app).is_some_and(|r| r.starts_with('-'))) || !id_ok(&id) {
        p.push(format!(
            "{at}: the row id must be '{app}' or '{app}-<name>'"
        ));
    }
    let run_ok = row
        .field("run")
        .and_then(Value::as_arr)
        .is_some_and(|a| !a.is_empty() && a.iter().all(|x| x.as_str().is_some()));
    if !run_ok {
        p.push(format!("{at}: run must be a non-empty array of strings"));
    } else if !run0_ok(
        row.field("run")
            .and_then(Value::as_arr)
            .and_then(|a| a[0].as_str()),
    ) {
        p.push(format!(
            "{at}: run[0] must start with ${{component}}/ or ${{bin}}/"
        ));
    }
    match row.str_of("bind").as_deref() {
        None | Some("none") | Some("loopback") => {}
        Some(b) => p.push(format!("{at}: bind '{b}' is not loopback")),
    }
    for probe in ["ready", "health"] {
        if let Some(pv) = row.field(probe) {
            if let Err(e) = probe_loopback(pv, &format!("{at}: {probe}")) {
                p.push(e);
            }
        }
    }
    p
}

fn port_ok(x: &Value) -> Option<i64> {
    x.as_i64().filter(|n| (1024..=65535).contains(n))
}

fn parse_session(app: &str, v: &Value, p: &mut Vec<String>) -> Option<SessionAgent> {
    let at = format!("{app}: session_agent");
    if v.as_obj().is_none() {
        p.push(format!("{at}: not an object"));
        return None;
    }
    for k in SESSION_AGENT.unknown_keys(v) {
        p.push(format!("{at}: unknown key '{k}'"));
    }
    let run = texts(v.field("run"), &format!("{at}: run"), p);
    if run.is_empty() {
        p.push(format!("{at}: run must be a non-empty array of strings"));
    }
    if !run.is_empty() && !run0_ok(run.first().map(String::as_str)) {
        p.push(format!(
            "{at}: run[0] must start with ${{component}}/ or ${{bin}}/"
        ));
    }
    let port = v.field("port").and_then(port_ok);
    if port.is_none() {
        p.push(format!("{at}: port must be an integer from 1024 to 65535"));
    }
    let mut env = Vec::new();
    match v.field("env") {
        None => {}
        Some(Value::Obj(e)) => {
            for (k, x) in e {
                match x.as_str() {
                    Some(t) => env.push((k.clone(), t.to_string())),
                    None => p.push(format!("{at}: env {k} must be text")),
                }
            }
        }
        Some(_) => p.push(format!("{at}: env must be an object")),
    }
    let health_http = match v.field("health") {
        None => None,
        Some(h) => {
            let ok_keys = h
                .as_obj()
                .is_some_and(|kv| kv.iter().all(|(k, _)| k == "http"));
            match h.str_of("http") {
                Some(path) if ok_keys && path.starts_with('/') && !path.contains("..") => {
                    Some(path)
                }
                _ => {
                    p.push(format!("{at}: health must be {{\"http\":\"/<path>\"}}"));
                    None
                }
            }
        }
    };
    let mut texts: Vec<&str> = run.iter().map(String::as_str).collect();
    texts.extend(env.iter().map(|(_, t)| t.as_str()));
    for t in texts {
        if let Err(e) = placeholders_ok(t).and_then(|()| loopback_text(t)) {
            p.push(format!("{at}: {e}"));
        }
    }
    Some(SessionAgent {
        run,
        port: port.unwrap_or(0),
        env,
        health_http,
    })
}

/// The `lan` block: only `env` (name -> text) and `health_args` (texts), `${lan}` is the only placeholder,
/// and no address literal other than it. The app needs a row to rebind.
fn parse_lan(at: &str, v: &Value, has_rows: bool, p: &mut Vec<String>) -> Option<Value> {
    let at = format!("{at}: lan");
    let Some(kv) = v.as_obj() else {
        p.push(format!("{at}: not an object"));
        return None;
    };
    let n0 = p.len();
    for (k, _) in kv {
        if !LAN_KEYS.contains(&k.as_str()) {
            p.push(format!("{at}: unknown key '{k}'"));
        }
    }
    if !has_rows {
        p.push(format!("{at}: needs a registry row to rebind"));
    }
    let mut texts: Vec<&str> = Vec::new();
    match v.field("env") {
        Some(Value::Obj(e)) if !e.is_empty() => {
            for (k, x) in e {
                match x.as_str() {
                    Some(t) if !k.is_empty() => texts.push(t),
                    _ => p.push(format!("{at}: env {k} must be text")),
                }
            }
        }
        _ => p.push(format!("{at}: env must be a non-empty object")),
    }
    match v.field("health_args") {
        None => {}
        Some(Value::Arr(a)) if a.iter().all(|x| x.as_str().is_some()) => {
            texts.extend(a.iter().filter_map(Value::as_str));
        }
        Some(_) => p.push(format!("{at}: health_args must be a list of text")),
    }
    for t in texts {
        let rest = t.replace(LAN_TOKEN, "");
        if rest.contains("${") {
            p.push(format!("{at}: only {LAN_TOKEN} is a placeholder here"));
        } else if let Err(e) = loopback_text(&rest) {
            p.push(format!("{at}: {e}"));
        }
    }
    (p.len() == n0).then(|| v.clone())
}

/// Parse and check one app definition. Every problem is reported, each with the app id.
pub fn parse_app(v: &Value) -> Result<App, Vec<String>> {
    let mut p = Vec::new();
    let id = v.str_of("id").unwrap_or_default();
    let at = if id.is_empty() { "app" } else { id.as_str() }.to_string();
    if v.as_obj().is_none() {
        return Err(vec!["app: not an object".to_string()]);
    }
    for k in APP.unknown_keys(v) {
        p.push(format!("{at}: unknown key '{k}'"));
    }
    if v.get("format").and_then(Value::as_i64) != Some(FORMAT) {
        p.push(format!("{at}: format must be {FORMAT}"));
    }
    if !id_ok(&id) {
        p.push(format!(
            "{at}: id must be 1 to 64 bytes of a-z, 0-9, '.', '-', a letter first"
        ));
    }
    let text = |k: &str, p: &mut Vec<String>| match v.str_of(k) {
        Some(t) if !t.is_empty() && t.len() <= 200 && !t.chars().any(char::is_control) => t,
        _ => {
            p.push(format!("{at}: {k} must be one line of 1 to 200 bytes"));
            String::new()
        }
    };
    let name = text("name", &mut p);
    let summary = text("summary", &mut p);
    let tier = v.str_of("tier").unwrap_or_default();
    if !TIERS.contains(&tier.as_str()) {
        p.push(format!("{at}: tier must be verified or community"));
    }
    let opt_id = |k: &str, p: &mut Vec<String>| match v.get(k) {
        None | Some(Value::Null) => None,
        Some(Value::Str(t)) if id_ok(t) => Some(t.clone()),
        Some(_) => {
            p.push(format!("{at}: {k} must be null or a valid id"));
            None
        }
    };
    let component = opt_id("component", &mut p);
    let bundled = opt_id("bundled", &mut p);
    if component.is_some() && bundled.is_some() {
        p.push(format!("{at}: component and bundled are exclusive"));
    }
    let data = texts(v.field("data"), &format!("{at}: data"), &mut p);
    for d in &data {
        if !rel_ok(d) {
            p.push(format!(
                "{at}: data dir '{d}' must be a plain relative path"
            ));
        }
    }
    let mut ports = Vec::new();
    match v.field("ports") {
        None => {}
        Some(Value::Arr(a)) => {
            for x in a {
                match port_ok(x) {
                    Some(n) => ports.push(n),
                    None => p.push(format!("{at}: ports must be integers from 1024 to 65535")),
                }
            }
        }
        Some(_) => p.push(format!("{at}: ports must be a list")),
    }
    let rows = match v.field("rows") {
        Some(Value::Arr(a)) => a.clone(),
        None => Vec::new(),
        Some(_) => {
            p.push(format!("{at}: rows must be a list"));
            Vec::new()
        }
    };
    let mut seen = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        p.extend(check_row(&id, r, i));
        let rid = r.str_of("id").unwrap_or_default();
        if seen.contains(&rid) {
            p.push(format!("{at}: duplicate row id '{rid}'"));
        }
        seen.push(rid);
        if let Some(port) = r.field("port").and_then(Value::as_i64) {
            if !ports.contains(&port) {
                p.push(format!("{at}: row port {port} is not in ports"));
            }
        }
    }
    let session_agent = match v.get("session_agent") {
        None | Some(Value::Null) => None,
        Some(sa) => parse_session(&at, sa, &mut p),
    };
    if let Some(sa) = &session_agent {
        if !ports.contains(&sa.port) {
            p.push(format!(
                "{at}: session_agent port {} is not in ports",
                sa.port
            ));
        }
    }
    let package = match v.get("package") {
        None | Some(Value::Null) => None,
        Some(pk) => crate::grant::parse_ref(&at, pk, &mut p),
    };
    if v.get("package").is_some_and(|x| !matches!(x, Value::Null)) {
        if !rows.is_empty() || session_agent.is_some() {
            p.push(format!(
                "{at}: a package app has no rows or session_agent: its rows come from its manifest"
            ));
        }
        if component.is_none() {
            p.push(format!(
                "{at}: a package app needs a component (its pinned pkg)"
            ));
        }
        if v.get("lan").is_some_and(|x| !matches!(x, Value::Null)) {
            p.push(format!("{at}: a package app cannot have a lan block yet"));
        }
    } else if rows.is_empty() && session_agent.is_none() {
        p.push(format!("{at}: an app needs rows or a session_agent"));
    }
    let lan = match v.get("lan") {
        None | Some(Value::Null) => None,
        Some(l) => parse_lan(&at, l, !rows.is_empty(), &mut p),
    };
    // `get` finds the first of a repeated key: a signed policy given twice is refused, not read as its first copy.
    if v.as_obj()
        .is_some_and(|kv| kv.iter().filter(|(k, _)| k == "sandbox").count() > 1)
    {
        p.push(format!("{at}: the key 'sandbox' is given twice"));
    }
    let sandbox = match v.get("sandbox") {
        None | Some(Value::Null) => crate::sandbox::Policy::default(),
        Some(sb) => crate::sandbox::parse_policy(&at, sb, &mut p),
    };
    let pool_tested = match v.get("pool_tested") {
        None => false,
        Some(x) => x.as_bool().unwrap_or_else(|| {
            p.push(format!("{at}: pool_tested must be true or false"));
            false
        }),
    };
    let apple_silicon = match v.get("apple_silicon") {
        None => false,
        Some(x) => x.as_bool().unwrap_or_else(|| {
            p.push(format!("{at}: apple_silicon must be true or false"));
            false
        }),
    };
    // A VM launcher row needs the VM slots of a package grant: a catalogue app's own rows never start a VM.
    let vm_slots = package.as_ref().map_or(0, |pk| pk.grant.vm_slots);
    if !sandbox.vm_launcher.is_empty() && vm_slots < 1 {
        p.push(format!(
            "{at}: sandbox: vm_launcher needs a package grant with vm_slots"
        ));
    }
    // A catalogue app's `off` rows are its own rows. A package app's rows come from its manifest: helperd matches them
    // at install, and an `off` row the manifest does not have turns nothing off.
    if v.get("package").is_none_or(|x| matches!(x, Value::Null)) {
        for (row, _) in &sandbox.off {
            if !seen.contains(row) {
                p.push(format!(
                    "{at}: sandbox: off: '{row}' is not a row of the app"
                ));
            }
        }
    }
    if !p.is_empty() {
        return Err(p);
    }
    Ok(App {
        id,
        name,
        summary,
        tier,
        component,
        bundled,
        data,
        ports,
        rows,
        session_agent,
        lan,
        package,
        sandbox,
        pool_tested,
        apple_silicon,
    })
}

/// `{"format":1,"apps":[...]}`: every app checked, ids and ports unique across the catalogue.
pub fn parse_catalog(text: &str) -> Result<Vec<App>, Vec<String>> {
    let v = json::parse(text).map_err(|e| vec![format!("catalog.json: not JSON: {e}")])?;
    let keys_ok = v
        .as_obj()
        .is_some_and(|kv| kv.iter().all(|(k, _)| k == "format" || k == "apps"));
    if !keys_ok || v.get("format").and_then(Value::as_i64) != Some(FORMAT) {
        return Err(vec![
            "catalog.json: must be {\"format\":1,\"apps\":[...]}".to_string()
        ]);
    }
    let mut p = Vec::new();
    let mut apps: Vec<App> = Vec::new();
    for a in v
        .field("apps")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
    {
        match parse_app(a) {
            Ok(app) => {
                if apps.iter().any(|x| x.id == app.id) {
                    p.push(format!("duplicate app id '{}'", app.id));
                }
                for port in &app.ports {
                    if let Some(other) = apps.iter().find(|x| x.ports.contains(port)) {
                        p.push(format!("port {port} is in {} and {}", other.id, app.id));
                    }
                }
                apps.push(app);
            }
            Err(e) => p.extend(e),
        }
    }
    for a in &apps {
        for c in &a.sandbox.connect {
            if !apps.iter().any(|x| &x.id == c) {
                p.push(format!(
                    "{}: sandbox: connect names '{c}', which is not in the catalogue",
                    a.id
                ));
            }
        }
    }
    if p.is_empty() {
        Ok(apps)
    } else {
        Err(p)
    }
}

/// `{"format":1,"components":{"<name>":{...}}}`.
pub fn parse_components(text: &str) -> Result<Vec<Component>, Vec<String>> {
    let v = json::parse(text).map_err(|e| vec![format!("components.json: not JSON: {e}")])?;
    let keys_ok = v
        .as_obj()
        .is_some_and(|kv| kv.iter().all(|(k, _)| k == "format" || k == "components"));
    let Some(map) = v.field("components").and_then(Value::as_obj) else {
        return Err(vec!["components.json: no components object".to_string()]);
    };
    if !keys_ok || v.get("format").and_then(Value::as_i64) != Some(FORMAT) {
        return Err(vec![
            "components.json: must be {\"format\":1,\"components\":{...}}".to_string(),
        ]);
    }
    let mut p = Vec::new();
    let mut out = Vec::new();
    for (name, c) in map {
        let at = format!("component {name}");
        if !id_ok(name) {
            p.push(format!("{at}: the name is not a valid id"));
        }
        for k in COMPONENT.unknown_keys(c) {
            p.push(format!("{at}: unknown key '{k}'"));
        }
        let get = |k: &str| c.str_of(k).unwrap_or_default();
        let comp = Component {
            name: name.clone(),
            version: get("version"),
            url: get("url"),
            sha256: get("sha256"),
            size: c.get("size").and_then(Value::as_i64).unwrap_or(0).max(0) as u64,
            team_id: get("team_id"),
            archive: get("archive"),
            exe: get("exe"),
            license: get("license"),
            note: c.str_of("note"),
            auth: c.str_of("auth"),
            channel: None,
        };
        if let Some(a) = c.get("auth") {
            if a.as_str().is_none_or(|a| !auth_ok(name, a)) {
                p.push(format!(
                    "{at}: auth must be a vault secret name '{name}-<name>' (a-z 0-9 -, at most 32 after the prefix)"
                ));
            }
        }
        if !version_ok(&comp.version) {
            p.push(format!(
                "{at}: version must be 1 to 64 bytes of A-Z a-z 0-9 . _ -"
            ));
        }
        let url_start = if c.get("auth").is_some() {
            AUTH_PATH
        } else {
            "https://"
        };
        let url_ok = comp.url.starts_with(url_start)
            && !comp.url.contains("..")
            && comp.url.len() <= 512
            && !comp
                .url
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control());
        if !url_ok {
            p.push(if c.get("auth").is_some() {
                format!("{at}: with auth the url must be a path that starts with {AUTH_PATH}")
            } else {
                format!("{at}: url must be https://")
            });
        }
        if !sha256_ok(&comp.sha256) {
            p.push(format!("{at}: sha256 must be 64 lowercase hex digits"));
        }
        if comp.size == 0 {
            p.push(format!("{at}: size must be a positive integer"));
        }
        if !team_ok(&comp.team_id) {
            p.push(format!("{at}: team_id must be 10 of A-Z 0-9"));
        }
        if !ARCHIVES.contains(&comp.archive.as_str()) {
            p.push(format!("{at}: archive must be tgz, zip, pkg or none"));
        }
        if !rel_ok(&comp.exe) {
            p.push(format!("{at}: exe must be a plain relative path"));
        }
        if comp.license.is_empty() {
            p.push(format!("{at}: license is required"));
        }
        let mut comp = comp;
        if let Some(ch) = c.get("channel") {
            comp.channel = parse_channel(&at, &comp, ch, &mut p);
        }
        out.push(comp);
    }
    if p.is_empty() {
        Ok(out)
    } else {
        Err(p)
    }
}

/// Cross-check the two files: each app's component exists, and a `pkg` component belongs to a package app (and a
/// package app's component is a `pkg`).
pub fn cross_check(apps: &[App], comps: &[Component]) -> Vec<String> {
    apps.iter()
        .filter_map(|a| {
            let c = a.component.as_ref()?;
            let Some(comp) = comps.iter().find(|x| &x.name == c) else {
                return Some(format!(
                    "{}: component '{c}' is not in components.json",
                    a.id
                ));
            };
            match (a.package.is_some(), comp.archive == "pkg") {
                (true, false) => Some(format!(
                    "{}: a package app's component '{c}' must be archive pkg",
                    a.id
                )),
                (false, true) => Some(format!(
                    "{}: component '{c}' is a pkg, which only a package app may use",
                    a.id
                )),
                _ => None,
            }
        })
        .collect()
}

/// The values the placeholders take on this box.
pub struct Vars {
    pub component: Option<String>,
    pub data: String,
    pub bin: String,
}

fn fill(t: &str, vars: &Vars) -> Result<String, String> {
    let mut out = t
        .replace("${data}", &vars.data)
        .replace("${bin}", &vars.bin);
    if out.contains("${component}") {
        let c = vars
            .component
            .as_ref()
            .ok_or("${component} is used but the app has no component")?;
        out = out.replace("${component}", c);
    }
    Ok(out)
}

/// Every string in `v` with its placeholders filled in.
pub fn resolve(v: &Value, vars: &Vars) -> Result<Value, String> {
    Ok(match v {
        Value::Str(t) => Value::Str(fill(t, vars)?),
        Value::Arr(a) => Value::Arr(
            a.iter()
                .map(|x| resolve(x, vars))
                .collect::<Result<_, _>>()?,
        ),
        Value::Obj(kv) => Value::Obj(
            kv.iter()
                .map(|(k, x)| Ok((k.clone(), resolve(x, vars)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

impl SessionAgent {
    pub fn resolved(&self, vars: &Vars) -> Result<SessionAgent, String> {
        Ok(SessionAgent {
            run: self
                .run
                .iter()
                .map(|t| fill(t, vars))
                .collect::<Result<_, _>>()?,
            port: self.port,
            env: self
                .env
                .iter()
                .map(|(k, t)| Ok((k.clone(), fill(t, vars)?)))
                .collect::<Result<_, String>>()?,
            health_http: self.health_http.clone(),
        })
    }
    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("run", arr(self.run.iter().map(|x| s(x)).collect())),
            ("port", n(self.port as f64)),
            (
                "env",
                Value::Obj(self.env.iter().map(|(k, v)| (k.clone(), s(v))).collect()),
            ),
        ]);
        if let Some(h) = &self.health_http {
            o.set("health", obj(vec![("http", s(h))]));
        }
        o
    }
}

impl App {
    /// The definition as JSON (the shape of `app.json`).
    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("format", n(FORMAT as f64)),
            ("id", s(&self.id)),
            ("name", s(&self.name)),
            ("summary", s(&self.summary)),
            ("tier", s(&self.tier)),
            ("component", json::opt_s(&self.component)),
            ("bundled", json::opt_s(&self.bundled)),
            ("data", arr(self.data.iter().map(|x| s(x)).collect())),
            (
                "ports",
                arr(self.ports.iter().map(|p| n(*p as f64)).collect()),
            ),
            ("rows", arr(self.rows.clone())),
            (
                "session_agent",
                self.session_agent
                    .as_ref()
                    .map_or(Value::Null, SessionAgent::to_json),
            ),
        ]);
        if let Some(l) = &self.lan {
            o.set("lan", l.clone());
        }
        if let Some(pk) = &self.package {
            o.set("package", pk.to_json());
        }
        if !self.sandbox.is_default() {
            o.set("sandbox", self.sandbox.to_json());
        }
        if self.pool_tested {
            o.set("pool_tested", json::b(true));
        }
        if self.apple_silicon {
            o.set("apple_silicon", json::b(true));
        }
        o
    }
}

impl Component {
    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![
            ("version", s(&self.version)),
            ("url", s(&self.url)),
            ("sha256", s(&self.sha256)),
            ("size", n(self.size as f64)),
            ("team_id", s(&self.team_id)),
            ("archive", s(&self.archive)),
            ("exe", s(&self.exe)),
            ("license", s(&self.license)),
        ]);
        if let Some(t) = &self.note {
            o.set("note", s(t));
        }
        if let Some(a) = &self.auth {
            o.set("auth", s(a));
        }
        if let Some(ch) = &self.channel {
            o.set(
                "channel",
                obj(vec![
                    ("path", s(&ch.path)),
                    ("min_version", s(&ch.min_version)),
                    ("max_days", n(ch.max_days as f64)),
                ]),
            );
        }
        o
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ident::model_ok;

    pub const OLLAMA: &str = r#"{"format":1,"id":"ollama","name":"Ollama","summary":"Local LLM server",
      "tier":"verified","component":"ollama","bundled":null,"data":["models"],"ports":[11434],
      "rows":[{"id":"ollama","kind":"server","managed":"sup","expect":"up","port":11434,
        "run":["${component}/ollama","serve"],
        "env":{"OLLAMA_HOST":"127.0.0.1:11434","OLLAMA_MODELS":"${data}/models","HOME":"${data}"},
        "ready":{"port":11434},
        "health":{"cmd":["${bin}/bold-canary","ollama"],"timeoutS":60,"everyS":300}}],
      "session_agent":null}"#;

    type Edit = Box<dyn Fn(&mut Value)>;

    fn app_with(edit: &dyn Fn(&mut Value)) -> Result<App, Vec<String>> {
        let mut v = json::parse(OLLAMA).unwrap();
        edit(&mut v);
        parse_app(&v)
    }

    fn row_with(edit: &dyn Fn(&mut Value)) -> Result<App, Vec<String>> {
        app_with(&|v| {
            if let Value::Obj(kv) = v {
                if let Some((_, Value::Arr(rows))) = kv.iter_mut().find(|(k, _)| k == "rows") {
                    edit(&mut rows[0]);
                }
            }
        })
    }

    /// An app row may lower its own priority and set limits and a write budget, but never claim `control`
    /// (the class the memory shed never stops) or `critical` (shed last; only a package app's grant gives it).
    #[test]
    fn an_app_row_may_not_claim_control_or_critical_priority() {
        let with = |k: &str, v: &str| row_with(&|r| r.set(k, json::parse(v).unwrap()));
        assert!(with("priority", r#""background""#).is_ok());
        assert!(with("priority", r#""normal""#).is_ok());
        assert!(with("limits", r#"{"nofile":8192}"#).is_ok());
        assert!(with("writeBudgetGbDay", "200").is_ok());
        assert!(with("pcontrolKill", "true").is_ok() && with("pcontrolKill", "false").is_ok());
        assert!(
            with("pcontrolKill", r#""yes""#).is_err(),
            "a string is not a flag"
        );
        assert!(with("priority", r#""control""#).is_err());
        // `critical` is a package app's, through its grant (`crate::grant`): a catalogue row may not claim it.
        assert!(with("priority", r#""critical""#).is_err());
        assert!(with("priority", "1").is_err());
    }

    #[test]
    fn a_pkg_component_belongs_to_a_package_app_only() {
        let comps = |archive: &str| {
            parse_components(&format!(
                r#"{{"format":1,"components":{{"{name}":{{"version":"1","url":"https://example.org/x",
                  "sha256":"f6eb3742fafa6ed9bfe337ddcb8047a4fc369bb75f4eb4097761624e19c012ac","size":10,
                  "team_id":"3MU9H2V9Y9","archive":"{archive}","exe":"x","license":"MIT"}}}}}}"#,
                name = "ollama"
            ))
            .unwrap()
        };
        let plain = app_with(&|_| {}).unwrap();
        assert!(cross_check(std::slice::from_ref(&plain), &comps("tgz")).is_empty());
        let p = cross_check(std::slice::from_ref(&plain), &comps("pkg"));
        assert!(p[0].contains("only a package app"), "{p:?}");
        let mut pk = crate::package::tests::mes_app();
        pk.component = Some("ollama".into());
        assert!(cross_check(std::slice::from_ref(&pk), &comps("pkg")).is_empty());
        let p = cross_check(&[pk], &comps("zip"));
        assert!(p[0].contains("must be archive pkg"), "{p:?}");
        assert!(parse_components(&json::to_string(&obj(vec![
            ("format", n(1.0)),
            ("components", obj(vec![("x", comps("pkg")[0].to_json())]))
        ])))
        .is_ok());
    }

    #[test]
    fn the_lan_block_is_checked() {
        let with = |lan: &str| app_with(&|v| v.set("lan", json::parse(lan).unwrap()));
        let ok =
            r#"{"env":{"OLLAMA_HOST":"${lan}:11434"},"health_args":["--host","${lan}:11434"]}"#;
        let a = with(ok).unwrap();
        assert!(a.lan.is_some());
        assert_eq!(parse_app(&a.to_json()), Ok(a.clone()));
        assert!(app_with(&|_| {}).unwrap().lan.is_none());
        for bad in [
            r#"{"env":{"H":"0.0.0.0:11434"}}"#,
            r#"{"env":{"H":"192.168.1.5:11434"}}"#,
            r#"{"env":{"H":"${data}:1"}}"#,
            r#"{"env":{}}"#,
            r#"{"env":{"H":"${lan}"},"x":1}"#,
            r#"{"env":{"H":"${lan}"},"health_args":[1]}"#,
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
        // A session-agent-only app has no row to rebind.
        assert!(app_with(&|v| {
            v.set("rows", json::parse("[]").unwrap());
            v.set("lan", json::parse(ok).unwrap());
            v.set(
                "session_agent",
                json::parse(r#"{"run":["${bin}/x"],"port":11434}"#).unwrap(),
            );
        })
        .is_err());
    }

    #[test]
    fn the_sandbox_key_is_checked_against_the_app_and_the_catalogue() {
        let with = |sb: &str| {
            app_with(&|v| {
                v.set("sandbox", json::parse(sb).unwrap());
            })
        };
        let a = with(r#"{"any_local_port":"a runner on a free port","off":{"ollama":"it sandboxes itself"}}"#)
            .unwrap();
        assert_eq!(a.sandbox.off_reason("ollama"), Some("it sandboxes itself"));
        assert_eq!(parse_app(&a.to_json()), Ok(a.clone()));
        assert!(app_with(&|_| {}).unwrap().sandbox.is_default());
        assert!(
            with(r#"{"off":{"ollama-other":"no such row"}}"#).is_err(),
            "a catalogue app turns off only its own rows"
        );
        assert!(
            with(r#"{"vm_launcher":{"ollama":"bin/x"}}"#).is_err(),
            "a VM launcher row needs a package grant with VM slots"
        );
        // A repeated top-level key: `get` would read only the first, so the app is refused.
        let twice = app_with(&|v| {
            v.set("sandbox", json::parse(r#"{"any_local_port":"a"}"#).unwrap());
            if let Value::Obj(kv) = v {
                kv.push(("sandbox".into(), json::parse("{}").unwrap()));
            }
        });
        assert!(
            twice.unwrap_err().iter().any(|e| e.contains("given twice")),
            "a repeated sandbox key"
        );
        // `connect` must name an app of the same catalogue.
        let cat = |connect: &str| {
            let mut a = json::parse(OLLAMA).unwrap();
            a.set(
                "sandbox",
                json::parse(&format!(r#"{{"connect":[{connect}]}}"#)).unwrap(),
            );
            let mut b = json::parse(OLLAMA).unwrap();
            b.set("id", s("other"));
            b.set("ports", json::parse("[11500]").unwrap());
            b.set("rows", json::parse("[]").unwrap());
            b.set("lan", Value::Null);
            b.set(
                "session_agent",
                json::parse(r#"{"run":["${bin}/x"],"port":11500}"#).unwrap(),
            );
            parse_catalog(&json::to_string(&obj(vec![
                ("format", n(1)),
                ("apps", arr(vec![a, b])),
            ])))
        };
        assert!(cat(r#""other""#).is_ok());
        let e = cat(r#""nope""#).unwrap_err();
        assert!(e.iter().any(|x| x.contains("'nope'")), "{e:?}");
    }

    #[test]
    fn the_ollama_definition_parses_and_resolves() {
        let a = app_with(&|_| {}).unwrap();
        assert_eq!(
            (a.id.as_str(), a.ports.as_slice()),
            ("ollama", &[11434][..])
        );
        assert_eq!(parse_app(&a.to_json()), Ok(a.clone()));
        let vars = Vars {
            component: Some("/Library/BoldOS/components/ollama/0.1".into()),
            data: "/D/apps/ollama".into(),
            bin: "/Library/BoldOS/bin".into(),
        };
        let row = resolve(&a.rows[0], &vars).unwrap();
        assert_eq!(
            json::to_string(row.get("run").unwrap()),
            r#"["/Library/BoldOS/components/ollama/0.1/ollama","serve"]"#
        );
        assert_eq!(
            row.get("env").unwrap().str_of("OLLAMA_MODELS").as_deref(),
            Some("/D/apps/ollama/models")
        );
        let none = Vars {
            component: None,
            ..vars
        };
        assert!(resolve(&a.rows[0], &none).is_err());
    }

    #[test]
    fn strict_checks_refuse_each_bad_definition() {
        let bad: Vec<(&str, Edit)> = vec![
            (
                "unknown key",
                Box::new(|v: &mut Value| v.set("extra", s("x"))),
            ),
            ("id", Box::new(|v: &mut Value| v.set("id", s("Ollama")))),
            ("tier", Box::new(|v: &mut Value| v.set("tier", s("gold")))),
            (
                "data",
                Box::new(|v: &mut Value| v.set("data", arr(vec![s("../x")]))),
            ),
            (
                "exclusive",
                Box::new(|v: &mut Value| v.set("bundled", s("x"))),
            ),
        ];
        for (what, edit) in bad {
            assert!(app_with(&*edit).is_err(), "{what}");
        }
        let bad_rows: Vec<(&str, Edit)> = vec![
            (
                "row key",
                Box::new(|r: &mut Value| r.set("outside", json::b(true))),
            ),
            ("row id", Box::new(|r: &mut Value| r.set("id", s("other")))),
            (
                "placeholder",
                Box::new(|r: &mut Value| {
                    r.set("run", arr(vec![s("${component}/x"), s("${home}/x")]))
                }),
            ),
            (
                "run0",
                Box::new(|r: &mut Value| r.set("run", arr(vec![s("/bin/sh")]))),
            ),
            (
                "run0 up",
                Box::new(|r: &mut Value| r.set("run", arr(vec![s("${bin}/../x")]))),
            ),
            (
                "placeholder field",
                Box::new(|r: &mut Value| r.set("kind", s("${data}"))),
            ),
            ("bind", Box::new(|r: &mut Value| r.set("bind", s("any")))),
            (
                "env addr",
                Box::new(|r: &mut Value| {
                    r.set("env", obj(vec![("OLLAMA_HOST", s("0.0.0.0:11434"))]))
                }),
            ),
            (
                "run addr",
                Box::new(|r: &mut Value| {
                    r.set("run", arr(vec![s("${component}/x"), s("--host=[::]")]))
                }),
            ),
            (
                "probe host",
                Box::new(|r: &mut Value| {
                    r.set(
                        "ready",
                        obj(vec![("port", n(1.0)), ("host", s("10.0.0.2"))]),
                    )
                }),
            ),
            ("port", Box::new(|r: &mut Value| r.set("port", n(9999.0)))),
        ];
        for (what, edit) in bad_rows {
            assert!(row_with(&*edit).is_err(), "{what}");
        }
        let env = |t: &str| row_with(&|r| r.set("env", obj(vec![("H", s(t))])));
        for bad in [
            "[::]:1",
            "[fd00::1]:8495",
            "http://[fe80::1]:80/",
            "2001:db8::1",
            "[::10]:1",
            "::1:8080",
            "[FD00::1]:1",
            "0:0:0:0:0:0:0:0",
            "[2001:db8:0:0:0:0:0:1]:1",
            "0:0:0:0:0:0:0:0:8080",
            "0:0:0:0:0:0:0:0:18080",
            "tcp:0:0:0:0:0:0:0:0",
            "tcp:0:0:0:0:0:0:0:0:18080",
            "tcp:0:0:0:0:0:0:0:0:8080",
            "fd00:1:2:3:4:5:6:7:80",
        ] {
            assert!(env(bad).is_err(), "{bad}");
        }
        for good in [
            "::1",
            "http://[::1]:80/",
            "[0:0:0:0:0:0:0:1]:1",
            "a:b:1",
            "00:1a:2b:3c:4d:5e",
            "80:443:8080:8081:8082:8083:8084:11434",
            "SHA1:00:1a:2b:3c:4d:5e:6f:70:81:92:a3:b4:c5:d6:e7:f8:09:1a:2b:3c",
        ] {
            assert!(env(good).is_ok(), "{good}");
        }
        // The loopback forms pass.
        assert!(row_with(&|r| r.set(
            "env",
            obj(vec![("H", s("127.0.0.1:11434")), ("V", s("[::1]:1"))])
        ))
        .is_ok());
    }

    #[test]
    fn orderable_versions_join_the_two_spellings_and_refuse_the_rest() {
        let o = |t| Order::parse(t).unwrap();
        assert_eq!(
            o("1.0-435"),
            o("1.0.435"),
            "the catalogue and PackageInfo spellings"
        );
        assert!(o("1.0-436") > o("1.0-435"));
        assert!(o("1.0-1000") > o("1.0-999"), "numeric, not text");
        assert!(o("1.0-435-1") > o("1.0-435"));
        for bad in [
            "1.0-410-session",
            "",
            "1..0",
            "1.0-",
            "01.0",
            "v1",
            "1.2.3.4.5.6.7.8.9",
            "1234567890",
        ] {
            assert_eq!(Order::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_channel_is_checked_against_its_pin() {
        let ok = r#"{"format":1,"components":{"mes":{"version":"1.0-435","url":"/v1/blob/f6eb3742fafa6ed9bfe337ddcb8047a4fc369bb75f4eb4097761624e19c012ac",
          "sha256":"f6eb3742fafa6ed9bfe337ddcb8047a4fc369bb75f4eb4097761624e19c012ac","size":10,
          "team_id":"2QBT4HF69Q","archive":"pkg","exe":"Payload/bin/Mes","license":"proprietary","auth":"mes-feed",
          "channel":{"path":"/v1/component/mes/feed.json","min_version":"1.0-435","max_days":14}}}}"#;
        let c = parse_components(ok).unwrap();
        let ch = c[0].channel.clone().unwrap();
        assert_eq!(
            (ch.path.as_str(), ch.max_days),
            ("/v1/component/mes/feed.json", 14)
        );
        let back = json::to_string(&obj(vec![
            ("format", n(1.0)),
            ("components", obj(vec![("mes", c[0].to_json())])),
        ]));
        assert_eq!(parse_components(&back).unwrap(), c, "to_json round-trips");
        for (from, to) in [
            (",\"auth\":\"mes-feed\"", ""),
            ("/v1/component/mes/", "/v1/component/ollama/"),
            (
                "/v1/component/mes/feed.json",
                "/v1/component/mes/../feed.json",
            ),
            ("/v1/component/mes/feed.json", "/v1/component/mes/feed.txt"),
            ("/v1/component/mes/feed.json", "/v1/component/mes/a b.json"),
            ("\"min_version\":\"1.0-435\"", "\"min_version\":\"1.0-436\""),
            ("\"min_version\":\"1.0-435\"", "\"min_version\":\"latest\""),
            ("\"version\":\"1.0-435\"", "\"version\":\"1.0-435-session\""),
            ("\"max_days\":14", "\"max_days\":0"),
            ("\"max_days\":14", "\"max_days\":91"),
            (
                "\"max_days\":14",
                "\"max_days\":14,\"team_id\":\"ABCDE12345\"",
            ),
        ] {
            assert!(parse_components(&ok.replace(from, to)).is_err(), "{to}");
        }
    }

    #[test]
    fn auth_makes_the_url_a_path_and_names_the_components_own_secret() {
        let ok = r#"{"format":1,"components":{"ollama":{"version":"1","url":"/v1/blob/f6eb3742fafa6ed9bfe337ddcb8047a4fc369bb75f4eb4097761624e19c012ac",
          "sha256":"f6eb3742fafa6ed9bfe337ddcb8047a4fc369bb75f4eb4097761624e19c012ac","size":10,
          "team_id":"3MU9H2V9Y9","archive":"tgz","exe":"ollama","license":"MIT","auth":"ollama-feed"}}}"#;
        let c = parse_components(ok).unwrap();
        assert_eq!(c[0].auth.as_deref(), Some("ollama-feed"));
        assert_eq!(
            c[0].to_json().str_of("auth").as_deref(),
            Some("ollama-feed")
        );
        for (from, to) in [
            ("\"auth\":\"ollama-feed\"", "\"auth\":\"mes-feed\""),
            ("\"auth\":\"ollama-feed\"", "\"auth\":7"),
            ("\"auth\":\"ollama-feed\"", "\"auth\":\"\""),
            ("\"auth\":\"ollama-feed\"", "\"auth\":\"ollama-\""),
            ("\"auth\":\"ollama-feed\"", "\"auth\":\"ollama-Feed\""),
            (
                "\"url\":\"/v1/blob/",
                "\"url\":\"https://example.org/v1/blob/",
            ),
            ("\"url\":\"/v1/blob/", "\"url\":\"/other/"),
            ("\"url\":\"/v1/blob/", "\"url\":\"/v1/blob/../"),
        ] {
            assert!(parse_components(&ok.replace(from, to)).is_err(), "{to}");
        }
        // a path url without auth is refused
        let no_auth = ok.replace(",\"auth\":\"ollama-feed\"", "");
        assert!(parse_components(&no_auth).is_err());
    }

    #[test]
    fn components_and_model_names() {
        let ok = r#"{"format":1,"components":{"ollama":{"version":"0.40.21","url":"https://example.org/o.tgz",
          "sha256":"f6eb3742fafa6ed9bfe337ddcb8047a4fc369bb75f4eb4097761624e19c012ac","size":10,
          "team_id":"3MU9H2V9Y9","archive":"tgz","exe":"ollama","license":"MIT"}}}"#;
        let c = parse_components(ok).unwrap();
        assert_eq!(c[0].team_id, "3MU9H2V9Y9");
        for (from, to) in [
            ("https://", "http://"),
            ("\"exe\":\"ollama\"", "\"exe\":\"../ollama\""),
            ("3MU9H2V9Y9", "3mu9"),
            ("\"size\":10", "\"size\":0"),
            (
                "\"license\":\"MIT\"",
                "\"license\":\"MIT\",\"post_install\":\"x\"",
            ),
            ("0.40.21", "../1"),
        ] {
            assert!(parse_components(&ok.replace(from, to)).is_err(), "{to}");
        }
        for m in [
            "llama3.2",
            "llama3.2:1b",
            "qwen2.5-coder:0.5b",
            "all-minilm",
        ] {
            assert!(model_ok(m), "{m}");
        }
        for m in ["", "../x", "a/b", "x:", ":x", "A", "-x", "a:b:c", "x..y"] {
            assert!(!model_ok(m), "{m}");
        }
    }
}
