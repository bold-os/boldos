//! Package apps (`docs/plans/2026-12-18-hosted-apps.md`): a vendor's signed `.pkg` ships `boldos.json`, the
//! package manifest. It says what this version of the app asks for: supervisor rows, a priority class, VM slots,
//! host settings, privacy grants, health and the update channel. The catalogue's `package.grant` (signed with the
//! BoldOS release) is the most it may ask for. `parse_manifest` checks a manifest against its catalogue app; a
//! manifest outside the grant is refused whole. Pure: no file is read here.
//!
//! The rows reuse the catalogue's row rules (`catalog::check_row`: loopback only, row ids `<id>` or `<id>-<name>`,
//! `run[0]` in the package or `${bin}`). Two keys are checked here instead: `priority` (a package may use
//! `critical` when granted) and `schedule` (a timer row, when granted). One more placeholder, `${package}`, names
//! the placed payload; `registry_rows` turns it into `${component}/<payload>` so `catalog::resolve` fills it in.
//!
//! **The session row.** With `needs.session: "aqua"` (and `session: true` in the grant) exactly one row has
//! `managed: "session"`: it runs in the owner's login session as the app's LaunchAgent, not under bold-sup (Apple's
//! Virtualization framework starts a macOS guest only for the user at the console, `docs/parts/vm.md`). It takes a
//! subset of the row keys (`SESSION_ROW_KEYS`) and is never a registry row. `needs.session_data` names the data dirs
//! helperd makes owner-owned for it.

use crate::catalog::{self, App};
use crate::grant::{int_in, keys_in, rank, secret_name_ok, setting, texts, vault_name, Grant};
use crate::grant::{MANIFEST, MAX_VMS, PRIORITIES, TCC_SERVICES};
use crate::ident::{rel_ok, version_ok, VAULT_NAME_MAX};
use crate::json::{self, arr, b, n, obj, s, Value};
use crate::rec::{opt, req, Rec, Ty};

pub const FORMAT: i64 = 1;
/// The extra placeholder of a package row: the placed payload dir.
pub const PACKAGE_TOKEN: &str = "${package}";

pub(crate) static PACKAGE: Rec = Rec {
    name: "package",
    title: "boldos.json: a vendor package's manifest, checked against its catalogue grant (bold_proto::package)",
    open: false,
    fields: &[
        req("format", Ty::IntConst(1), "The manifest format."),
        req("id", Ty::Pattern("^[a-z][a-z0-9.-]{0,63}$"), "The catalogue id."),
        req("version", Ty::Pattern("^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$"), "This version; one word."),
        opt("channel", Ty::Enum(&CHANNELS), "The channel this build was published on. Default stable."),
        opt("priority", Ty::Enum(&PRIORITIES), "The row class of every row (a row may name a lower one). At most the grant's. Default normal."),
        req("rows", Ty::Any, "Registry rows (docs/parts/supervisor.md) with the catalogue's rules; placeholders ${package}, ${data}, ${bin}; run[0] under ${package}/ or ${bin}/. A timer row has schedule when the grant has timers. managed is sup, or session for the one row of needs.session aqua (keys id, kind server, tier, managed, expect up, run, env, cwd, stopGraceS 1-300)."),
        opt("needs", Ty::Object(&PKG_NEEDS), "VM slots, memory, disk, network, privacy grants, session."),
        opt("settings", Ty::ArrayOf(&PKG_SETTING), "Host settings it asks for."),
        opt("update", Ty::Object(&PKG_UPDATE), "Who updates the payload, and the channel."),
    ],
};
pub(crate) static PKG_NEEDS: Rec = Rec {
    name: "package-needs",
    title: "What the package needs from the Mac",
    open: false,
    fields: &[
        opt("vms", Ty::Object(&PKG_VMS), "macOS VM slots."),
        opt("memory_gb", Ty::Int, "Memory it needs, GB."),
        opt("disk_gb", Ty::Int, "Disk it needs, GB."),
        opt("network", Ty::Object(&PKG_NETWORK), "Ports and outbound traffic."),
        opt("tcc", Ty::ArrayOf(&PKG_TCC), "Privacy grants a person gives in System Settings."),
        opt("session", Ty::Enum(&SESSIONS), "none: every row runs under bold-sup. aqua: exactly one row has managed session and runs in the owner's login session as a LaunchAgent; needs session in the grant."),
        opt("session_data", Ty::StrArray, "With session aqua (and only then, at least one): data dirs (each one of the catalogue app's data) helperd makes owned by the owner, 0700, with an inherited ACL entry for _boldsvc."),
        opt("backup_exclude", Ty::StrArray, "Data dirs (each one of the catalogue app's data) BoldOS keeps out of Time Machine and Spotlight. Needs backup_exclude in the grant."),
        opt("secrets", Ty::ArrayOf(&PKG_SECRET), "Vault secrets BoldOS delivers at install and start. A missing one is exit 3 with the step for a person."),
    ],
};
pub(crate) static PKG_VMS: Rec = Rec {
    name: "package-vms",
    title: "VM slots",
    open: false,
    fields: &[
        opt("macos", Ty::Int, "macOS guests it runs at once (0-2, at most the grant)."),
        opt("reserve", Ty::Int, "Slots held for it alone (at most macos and the grant)."),
        opt("net", Ty::Object(&PKG_VM_NET), "An isolated guest network on vmnet's shared network. Needs vm_net in the grant and macos 1 or more."),
    ],
};
pub(crate) static PKG_VM_NET: Rec = Rec {
    name: "package-vm-net",
    title: "The guest network: the internet and the gateway's DHCP and DNS; of the host only host_ports",
    open: false,
    fields: &[
        req("isolate", Ty::Bool, "Must be true: isolation is the only mode."),
        opt("host_ports", Ty::IntArray, "Host ports the guests may open on the gateway address; each in the catalogue app's ports."),
    ],
};
pub(crate) static PKG_SECRET: Rec = Rec {
    name: "package-secret",
    title:
        "One vault secret BoldOS delivers to ${data}/secrets/<name> (owner the service user, 0600)",
    open: false,
    fields: &[
        req(
            "name",
            Ty::Pattern("^[a-z0-9][a-z0-9-]*$"),
            "The short name; in the grant. The vault secret is <id>-<name>, at most 40 bytes.",
        ),
        req("why", Ty::Str, "One line for the owner."),
    ],
};
pub(crate) static PKG_NETWORK: Rec = Rec {
    name: "package-network",
    title: "Network",
    open: false,
    fields: &[
        opt("listen", Ty::IntArray, "Loopback ports it listens on; each in the catalogue app's ports. Every row port is here."),
        opt("outbound", Ty::StrArray, "Kinds of outbound traffic (package::OUTBOUND)."),
    ],
};
pub(crate) static PKG_TCC: Rec = Rec {
    name: "package-tcc",
    title: "One privacy grant a person must give",
    open: false,
    fields: &[
        req(
            "service",
            Ty::Enum(&TCC_SERVICES),
            "The privacy service; in the grant.",
        ),
        req("row", Ty::Str, "The row that needs it."),
        req("why", Ty::Str, "One line for the person."),
    ],
};
pub(crate) static PKG_SETTING: Rec = Rec {
    name: "package-setting",
    title: "One host setting the package asks for; BoldOS applies it as a planned change",
    open: false,
    fields: &[
        req("key", Ty::Str, "A key of grant::SETTINGS, in the grant."),
        req("want", Ty::Str, "One of the key's values."),
        req("why", Ty::Str, "One line for the owner."),
    ],
};
pub(crate) static PKG_UPDATE: Rec = Rec {
    name: "package-update",
    title: "Who updates the payload",
    open: false,
    fields: &[
        opt(
            "by",
            Ty::Enum(&UPDATE_BY),
            "boldos: BoldOS updates the payload; the vendor's updater does not run.",
        ),
        opt(
            "channel",
            Ty::Enum(&CHANNELS),
            "The channel the Mac follows.",
        ),
    ],
};

pub const SCHEDULE_KEYS: [&str; 4] = ["every", "at", "jitterS", "catchUp"];
pub const CHANNELS: [&str; 2] = ["stable", "beta"];
/// v1: BoldOS owns the payload's updates; the vendor's own updater does not run.
pub const UPDATE_BY: [&str; 1] = ["boldos"];
/// `none`: every row runs under bold-sup. `aqua`: one row runs in the owner's login session (needs `session` in the
/// grant).
pub const SESSIONS: [&str; 2] = ["none", "aqua"];
/// Who runs a row: `sup` (bold-sup, as `_boldsvc`) or `session` (the owner's LaunchAgent, at most one row).
pub const MANAGED: [&str; 2] = ["sup", "session"];
/// The keys a `managed: "session"` row may have: no port, probes, restart policy, priority or schedule. launchd
/// restarts it after a failure (`KeepAlive` `SuccessfulExit: false`); `stopGraceS` is launchd's `ExitTimeOut`.
pub const SESSION_ROW_KEYS: [&str; 9] = [
    "id",
    "kind",
    "tier",
    "managed",
    "expect",
    "run",
    "env",
    "cwd",
    "stopGraceS",
];
/// The longest `stopGraceS` of a session row, seconds.
pub const SESSION_GRACE_MAX: i64 = 300;
pub const OUTBOUND: [&str; 5] = ["https", "iroh", "dns", "ntp", "apns"];

fn one_line(t: &str) -> bool {
    !t.is_empty() && t.len() <= 200 && !t.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tcc {
    pub service: String,
    pub row: String,
    pub why: String,
}

/// One vault secret the package asks BoldOS to deliver to `${data}/secrets/<name>`.
#[derive(Clone, Debug, PartialEq)]
pub struct SecretReq {
    pub name: String,
    pub why: String,
}

impl SecretReq {
    /// The vault secret it comes from: `<id>-<name>`.
    pub fn vault(&self, app: &str) -> String {
        vault_name(app, &self.name)
    }
}

/// The guest network a package asks for: its VMs on vmnet's shared network may reach the internet and the
/// gateway's DHCP and DNS, and of the host only `host_ports` (each one of the app's ports). Isolation is the only
/// mode: an open guest network needs no request.
#[derive(Clone, Debug, PartialEq)]
pub struct VmNet {
    pub host_ports: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Needs {
    pub vms: i64,
    pub vm_reserve: i64,
    pub memory_gb: i64,
    pub disk_gb: i64,
    pub listen: Vec<i64>,
    pub outbound: Vec<String>,
    pub tcc: Vec<Tcc>,
    pub session: String,
    /// With `session` aqua: the data dirs (each one of the app's `data`) helperd makes owned by the owner (0700), for
    /// the session row.
    pub session_data: Vec<String>,
    /// Data dirs (each one of the app's `data`) BoldOS keeps out of Time Machine and Spotlight.
    pub backup_exclude: Vec<String>,
    pub secrets: Vec<SecretReq>,
    pub vm_net: Option<VmNet>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingReq {
    pub key: String,
    pub want: String,
    pub why: String,
}

/// A checked manifest. `rows` still hold `${package}`; `registry_rows` fills it in.
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub channel: String,
    pub priority: String,
    pub rows: Vec<Value>,
    pub needs: Needs,
    pub settings: Vec<SettingReq>,
    pub update_by: String,
    pub update_channel: String,
}

/// The `${package}` text as the catalogue's checks see it: a dir inside the component.
const PACKAGE_AS_COMPONENT: &str = "${component}/payload";

fn swap_token(v: &Value, to: &str) -> Value {
    match v {
        Value::Str(t) => Value::Str(t.replace(PACKAGE_TOKEN, to)),
        Value::Arr(a) => Value::Arr(a.iter().map(|x| swap_token(x, to)).collect()),
        Value::Obj(kv) => Value::Obj(
            kv.iter()
                .map(|(k, x)| (k.clone(), swap_token(x, to)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn without(v: &Value, drop: &[&str]) -> Value {
    match v {
        Value::Obj(kv) => Value::Obj(
            kv.iter()
                .filter(|(k, _)| !drop.contains(&k.as_str()))
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The keys of one `at` slot with their least and most value, as the supervisor reads them.
const SLOT_KEYS: [(&str, i64, i64); 5] = [
    ("Minute", 0, 59),
    ("Hour", 0, 23),
    ("Day", 1, 31),
    ("Weekday", 0, 7),
    ("Month", 1, 12),
];
const YEAR_S: i64 = 31_536_000;

/// `schedule.at`: a list of slots. The supervisor takes a missing key as "any" and drops a value that it cannot read,
/// so a slot that it would read as empty is refused here.
fn check_slots(at: &str, v: &Value, p: &mut Vec<String>) {
    let Some(slots) = v.as_arr().filter(|a| !a.is_empty()) else {
        p.push(format!("{at}: schedule.at must be a non-empty list"));
        return;
    };
    for sl in slots {
        let Some(kv) = sl.as_obj().filter(|kv| !kv.is_empty()) else {
            p.push(format!(
                "{at}: schedule.at: a slot needs Minute, Hour, Day, Weekday or Month"
            ));
            continue;
        };
        for (k, x) in kv {
            match SLOT_KEYS.iter().find(|(name, ..)| name == k) {
                Some((_, lo, hi)) => {
                    int_in(Some(x), *lo, *hi, &format!("{at}: schedule.at: {k}"), p);
                }
                None => p.push(format!("{at}: schedule.at: unknown key '{k}'")),
            }
        }
    }
}

fn check_schedule(at: &str, row: &Value, grant: &Grant, p: &mut Vec<String>) {
    let Some(sc) = row.field("schedule") else {
        if row.str_of("kind").as_deref() == Some("timer") {
            p.push(format!("{at}: a timer needs a schedule"));
        }
        return;
    };
    if !grant.timers {
        p.push(format!("{at}: schedule: the grant has no timers"));
    }
    if row.str_of("kind").as_deref() != Some("timer") {
        p.push(format!("{at}: schedule is only for kind timer"));
    }
    let Some(kv) = sc.as_obj() else {
        p.push(format!("{at}: schedule: not an object"));
        return;
    };
    for (k, _) in kv {
        if !SCHEDULE_KEYS.contains(&k.as_str()) {
            p.push(format!("{at}: schedule: unknown key '{k}'"));
        }
    }
    if let Some(e) = sc.field("every") {
        if !e
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && (10.0..=YEAR_S as f64).contains(&f))
        {
            p.push(format!(
                "{at}: schedule.every must be whole seconds, 10 or more"
            ));
        }
    } else if sc.field("at").is_none() {
        p.push(format!("{at}: schedule needs every or at"));
    }
    if let Some(a) = sc.field("at") {
        check_slots(at, a, p);
    }
    let jitter = format!("{at}: schedule.jitterS");
    int_in(sc.field("jitterS"), 0, YEAR_S, &jitter, p);
    if sc.field("catchUp").is_some_and(|c| c.as_bool().is_none()) {
        p.push(format!("{at}: schedule.catchUp must be true or false"));
    }
    if row.field("port").is_some() || row.field("ready").is_some() {
        p.push(format!("{at}: a timer has no port or ready probe"));
    }
}

fn parse_needs(
    at: &str,
    v: Option<&Value>,
    app: &App,
    grant: &Grant,
    row_ids: &[String],
    p: &mut Vec<String>,
) -> Needs {
    let mut nd = Needs {
        vms: 0,
        vm_reserve: 0,
        memory_gb: 0,
        disk_gb: 0,
        listen: Vec::new(),
        outbound: Vec::new(),
        tcc: Vec::new(),
        session: "none".into(),
        session_data: Vec::new(),
        backup_exclude: Vec::new(),
        secrets: Vec::new(),
        vm_net: None,
    };
    let Some(v) = v else { return nd };
    let at = format!("{at}: needs");
    if !keys_in(v, &PKG_NEEDS, &at, p) {
        return nd;
    }
    if let Some(vm) = v.field("vms") {
        let va = format!("{at}: vms");
        if keys_in(vm, &PKG_VMS, &va, p) {
            nd.vms = int_in(vm.field("macos"), 0, MAX_VMS, &format!("{va}: macos"), p);
            nd.vm_reserve = int_in(vm.field("reserve"), 0, nd.vms, &format!("{va}: reserve"), p);
            if nd.vms > grant.vm_slots {
                p.push(format!(
                    "{va}: macos {} is above the grant ({})",
                    nd.vms, grant.vm_slots
                ));
            }
            if nd.vm_reserve > grant.vm_reserve {
                p.push(format!(
                    "{va}: reserve {} is above the grant ({})",
                    nd.vm_reserve, grant.vm_reserve
                ));
            }
            if let Some(net) = vm.field("net") {
                nd.vm_net = parse_vm_net(&format!("{va}: net"), net, app, grant, nd.vms, p);
            }
        }
    }
    nd.memory_gb = int_in(
        v.field("memory_gb"),
        0,
        4096,
        &format!("{at}: memory_gb"),
        p,
    );
    nd.disk_gb = int_in(v.field("disk_gb"), 0, 100_000, &format!("{at}: disk_gb"), p);
    if let Some(net) = v.field("network") {
        let na = format!("{at}: network");
        if keys_in(net, &PKG_NETWORK, &na, p) {
            match net.field("listen") {
                None => {}
                Some(Value::Arr(a)) => {
                    for x in a {
                        match x.as_i64().filter(|p| app.ports.contains(p)) {
                            Some(port) => nd.listen.push(port),
                            None => p.push(format!(
                                "{na}: listen {} is not one of the app's ports",
                                json::to_string(x)
                            )),
                        }
                    }
                }
                Some(_) => p.push(format!("{na}: listen must be a list of ports")),
            }
            nd.outbound = texts(net.field("outbound"), &format!("{na}: outbound"), p);
            for o in &nd.outbound {
                if !OUTBOUND.contains(&o.as_str()) {
                    p.push(format!("{na}: unknown outbound '{o}'"));
                }
            }
        }
    }
    match v.field("tcc") {
        None => {}
        Some(Value::Arr(a)) => {
            for (i, t) in a.iter().enumerate() {
                let ta = format!("{at}: tcc {i}");
                if !keys_in(t, &PKG_TCC, &ta, p) {
                    continue;
                }
                let service = t.str_of("service").unwrap_or_default();
                let row = t.str_of("row").unwrap_or_default();
                let why = t.str_of("why").unwrap_or_default();
                if !TCC_SERVICES.contains(&service.as_str()) {
                    p.push(format!("{ta}: unknown service '{service}'"));
                } else if !grant.tcc.contains(&service) {
                    p.push(format!("{ta}: {service} is not in the grant"));
                }
                if !row_ids.contains(&row) {
                    p.push(format!("{ta}: row '{row}' is not a row of the package"));
                }
                if !one_line(&why) {
                    p.push(format!("{ta}: why must be one line of 1 to 200 bytes"));
                }
                nd.tcc.push(Tcc { service, row, why });
            }
        }
        Some(_) => p.push(format!("{at}: tcc must be a list")),
    }
    nd.backup_exclude = parse_backup_exclude(&at, v.field("backup_exclude"), app, grant, p);
    nd.secrets = parse_secrets(&at, v.field("secrets"), app, grant, p);
    if let Some(x) = v.field("session") {
        match x.as_str() {
            Some("none") => {}
            Some("aqua") => {
                nd.session = "aqua".into();
                if !grant.session {
                    p.push(format!("{at}: session aqua: the grant has no session"));
                }
            }
            _ => p.push(format!("{at}: session must be none or aqua")),
        }
    }
    let sa = format!("{at}: session_data");
    nd.session_data = texts(v.field("session_data"), &sa, p);
    for (i, d) in nd.session_data.iter().enumerate() {
        if !app.data.contains(d) {
            p.push(format!("{sa}: '{d}' is not one of the app's data dirs"));
        } else if d.contains('/') {
            p.push(format!(
                "{sa}: '{d}' must be one dir name under ${{data}}, not a path"
            ));
        }
        if nd.session_data[..i].contains(d) {
            p.push(format!("{sa}: '{d}' is named twice"));
        }
    }
    match (nd.session.as_str(), nd.session_data.is_empty()) {
        ("aqua", true) => p.push(format!(
            "{sa}: session aqua needs at least one data dir for the session row"
        )),
        ("none", false) => p.push(format!("{sa}: only with session aqua")),
        _ => {}
    }
    nd
}

/// The checks of a `managed: "session"` row beyond the catalogue's: the key subset, `kind` server, `expect` up, and
/// `stopGraceS` from 1 to `SESSION_GRACE_MAX`.
fn check_session_row(at: &str, r: &Value, p: &mut Vec<String>) {
    for (k, _) in r.as_obj().into_iter().flatten() {
        if !SESSION_ROW_KEYS.contains(&k.as_str()) {
            p.push(format!(
                "{at}: a session row has no '{k}' (it is not under bold-sup)"
            ));
        }
    }
    if r.str_of("kind").as_deref() != Some("server") {
        p.push(format!("{at}: a session row is kind server"));
    }
    if r.field("expect").is_some() && r.str_of("expect").as_deref() != Some("up") {
        p.push(format!("{at}: a session row's expect is up"));
    }
    if r.field("stopGraceS").is_some() {
        int_in(
            r.field("stopGraceS"),
            1,
            SESSION_GRACE_MAX,
            &format!("{at}: stopGraceS"),
            p,
        );
    }
}

fn parse_vm_net(
    at: &str,
    v: &Value,
    app: &App,
    grant: &Grant,
    vms: i64,
    p: &mut Vec<String>,
) -> Option<VmNet> {
    if !keys_in(v, &PKG_VM_NET, at, p) {
        return None;
    }
    let n0 = p.len();
    if !grant.vm_net {
        p.push(format!("{at}: the grant has no vm_net"));
    }
    if vms < 1 {
        p.push(format!("{at}: a guest network needs macos 1 or more"));
    }
    if v.field("isolate").and_then(Value::as_bool) != Some(true) {
        p.push(format!(
            "{at}: isolate must be true (an open guest network needs no request)"
        ));
    }
    let mut host_ports: Vec<i64> = Vec::new();
    match v.field("host_ports") {
        None => {}
        Some(Value::Arr(a)) => {
            for x in a {
                match x.as_i64().filter(|q| app.ports.contains(q)) {
                    Some(q) if host_ports.contains(&q) => {
                        p.push(format!("{at}: host_ports names {q} twice"))
                    }
                    Some(q) => host_ports.push(q),
                    None => p.push(format!(
                        "{at}: host_ports {} is not one of the app's ports",
                        json::to_string(x)
                    )),
                }
            }
        }
        Some(_) => p.push(format!("{at}: host_ports must be a list of ports")),
    }
    (p.len() == n0).then_some(VmNet { host_ports })
}

fn parse_backup_exclude(
    at: &str,
    v: Option<&Value>,
    app: &App,
    grant: &Grant,
    p: &mut Vec<String>,
) -> Vec<String> {
    let ba = format!("{at}: backup_exclude");
    let dirs = texts(v, &ba, p);
    if !dirs.is_empty() && !grant.backup_exclude {
        p.push(format!("{ba}: the grant has no backup_exclude"));
    }
    for (i, d) in dirs.iter().enumerate() {
        if !app.data.contains(d) {
            p.push(format!("{ba}: '{d}' is not one of the app's data dirs"));
        }
        if dirs[..i].contains(d) {
            p.push(format!("{ba}: '{d}' is named twice"));
        }
    }
    dirs
}

fn parse_secrets(
    at: &str,
    v: Option<&Value>,
    app: &App,
    grant: &Grant,
    p: &mut Vec<String>,
) -> Vec<SecretReq> {
    let mut out: Vec<SecretReq> = Vec::new();
    let Some(v) = v else { return out };
    let Some(a) = v.as_arr() else {
        p.push(format!("{at}: secrets must be a list"));
        return out;
    };
    for (i, x) in a.iter().enumerate() {
        let sa = format!("{at}: secrets {i}");
        if !keys_in(x, &PKG_SECRET, &sa, p) {
            continue;
        }
        let name = x.str_of("name").unwrap_or_default();
        let why = x.str_of("why").unwrap_or_default();
        if !secret_name_ok(&app.id, &name) {
            p.push(format!(
                "{sa}: name must be a-z, 0-9 and '-', and {}-<name> at most {VAULT_NAME_MAX} bytes",
                app.id
            ));
        } else if !grant.secrets.contains(&name) {
            p.push(format!("{sa}: {name} is not in the grant"));
        }
        if !one_line(&why) {
            p.push(format!("{sa}: why must be one line of 1 to 200 bytes"));
        }
        if out.iter().any(|r| r.name == name) {
            p.push(format!("{sa}: {name} is asked twice"));
        }
        out.push(SecretReq { name, why });
    }
    out
}

fn parse_settings(
    at: &str,
    v: Option<&Value>,
    grant: &Grant,
    p: &mut Vec<String>,
) -> Vec<SettingReq> {
    let mut out: Vec<SettingReq> = Vec::new();
    let Some(v) = v else { return out };
    let Some(a) = v.as_arr() else {
        p.push(format!("{at}: settings must be a list"));
        return out;
    };
    for (i, x) in a.iter().enumerate() {
        let sa = format!("{at}: settings {i}");
        if !keys_in(x, &PKG_SETTING, &sa, p) {
            continue;
        }
        let key = x.str_of("key").unwrap_or_default();
        let want = x.str_of("want").unwrap_or_default();
        let why = x.str_of("why").unwrap_or_default();
        if key.starts_with("filevault") {
            p.push(format!(
                "{sa}: {key}: an app never asks for FileVault (decision 2026-12-18)"
            ));
        } else if let Some(st) = setting(&key) {
            if !grant.settings.contains(&key) {
                p.push(format!("{sa}: {key} is not in the grant"));
            }
            if !st.wants.contains(&want.as_str()) {
                p.push(format!("{sa}: {key} takes {}", st.wants.join(" or ")));
            }
        } else {
            p.push(format!("{sa}: unknown setting '{key}'"));
        }
        if !one_line(&why) {
            p.push(format!("{sa}: why must be one line of 1 to 200 bytes"));
        }
        if out.iter().any(|r| r.key == key) {
            p.push(format!("{sa}: {key} is asked twice"));
        }
        out.push(SettingReq { key, want, why });
    }
    out
}

/// Parse and check `boldos.json` against its catalogue app. Every problem is reported.
pub fn parse_manifest(text: &str, app: &App) -> Result<Manifest, Vec<String>> {
    let v = json::parse(text).map_err(|e| vec![format!("{MANIFEST}: not JSON: {e}")])?;
    check_manifest(&v, app)
}

pub fn check_manifest(v: &Value, app: &App) -> Result<Manifest, Vec<String>> {
    let at = format!("{}: {MANIFEST}", app.id);
    let Some(pkg) = &app.package else {
        return Err(vec![format!("{}: not a package app", app.id)]);
    };
    let grant = &pkg.grant;
    let mut p = Vec::new();
    if !keys_in(v, &PACKAGE, &at, &mut p) {
        return Err(p);
    }
    if v.get("format").and_then(Value::as_i64) != Some(FORMAT) {
        p.push(format!("{at}: format must be {FORMAT}"));
    }
    let id = v.str_of("id").unwrap_or_default();
    if id != app.id {
        p.push(format!(
            "{at}: id '{id}' is not the catalogue's '{}'",
            app.id
        ));
    }
    let version = v.str_of("version").unwrap_or_default();
    if !version_ok(&version) {
        p.push(format!(
            "{at}: version must be one word of a-z, A-Z, 0-9, '.', '_', '-'"
        ));
    }
    let channel = v.str_of("channel").unwrap_or_else(|| "stable".into());
    if !CHANNELS.contains(&channel.as_str()) {
        p.push(format!("{at}: channel must be stable or beta"));
    }
    let priority = v.str_of("priority").unwrap_or_else(|| "normal".into());
    match (rank(&priority), rank(&grant.priority)) {
        (Some(want), Some(max)) if want <= max => {}
        (Some(_), _) => p.push(format!(
            "{at}: priority {priority} is above the grant ({})",
            grant.priority
        )),
        (None, _) => p.push(format!(
            "{at}: priority must be background, normal or critical"
        )),
    }
    let rows = match v.field("rows") {
        Some(Value::Arr(a)) if !a.is_empty() => a.clone(),
        _ => {
            p.push(format!("{at}: rows must be a non-empty list"));
            Vec::new()
        }
    };
    let mut row_ids: Vec<String> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let rid = r.str_of("id").unwrap_or_default();
        let ra = format!("{at}: row {i} ({rid})");
        // The catalogue's rules, with `${package}` seen as a dir of the component and the two package keys aside.
        let plain = without(
            &swap_token(r, PACKAGE_AS_COMPONENT),
            &["priority", "schedule"],
        );
        let mut rp = catalog::check_row(&app.id, &plain, i);
        if r.field("run")
            .and_then(Value::as_arr)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .is_some_and(|r0| r0.starts_with("${component}"))
        {
            rp.push(format!(
                "{ra}: run[0] names ${{component}}: a package row uses ${{package}}/ or ${{bin}}/"
            ));
        }
        p.extend(rp);
        let managed = r.str_of("managed").unwrap_or_default();
        if !MANAGED.contains(&managed.as_str()) {
            p.push(format!("{ra}: managed must be sup or session"));
        }
        if managed == "session" {
            check_session_row(&ra, r, &mut p);
            if row_ids.contains(&rid) {
                p.push(format!("{at}: duplicate row id '{rid}'"));
            }
            row_ids.push(rid);
            continue;
        }
        if let Some(pr) = r.field("priority") {
            match pr.as_str().and_then(rank) {
                Some(want) if rank(&priority).is_some_and(|pkg| want <= pkg) => {}
                Some(_) => p.push(format!(
                    "{ra}: priority is above the package's ({priority})"
                )),
                None => p.push(format!(
                    "{ra}: priority must be background, normal or critical"
                )),
            }
        }
        check_schedule(&ra, r, grant, &mut p);
        if row_ids.contains(&rid) {
            p.push(format!("{at}: duplicate row id '{rid}'"));
        }
        row_ids.push(rid);
    }
    let needs = parse_needs(&at, v.field("needs"), app, grant, &row_ids, &mut p);
    let sessions = rows.iter().filter(|r| is_session(r)).count();
    match (needs.session.as_str(), sessions) {
        ("aqua", 1) | ("none", 0) => {}
        ("aqua", k) => p.push(format!(
            "{at}: needs.session aqua needs exactly one row managed session ({k} found)"
        )),
        _ => p.push(format!(
            "{at}: a row managed session needs needs.session aqua"
        )),
    }
    for r in &rows {
        if let Some(port) = r.field("port").and_then(Value::as_i64) {
            if !needs.listen.contains(&port) {
                p.push(format!(
                    "{at}: row port {port} is not in needs.network.listen"
                ));
            }
        }
    }
    let settings = parse_settings(&at, v.field("settings"), grant, &mut p);
    let (mut update_by, mut update_channel) = ("boldos".to_string(), channel.clone());
    if let Some(u) = v.field("update") {
        let ua = format!("{at}: update");
        if keys_in(u, &PKG_UPDATE, &ua, &mut p) {
            if let Some(by) = u.str_of("by") {
                if !UPDATE_BY.contains(&by.as_str()) {
                    p.push(format!(
                        "{ua}: by must be boldos (the vendor's updater does not run under BoldOS)"
                    ));
                }
                update_by = by;
            }
            if let Some(c) = u.str_of("channel") {
                if !CHANNELS.contains(&c.as_str()) {
                    p.push(format!("{ua}: channel must be stable or beta"));
                }
                update_channel = c;
            }
        }
    }
    if !p.is_empty() {
        return Err(p);
    }
    Ok(Manifest {
        id,
        version,
        channel,
        priority,
        rows,
        needs,
        settings,
        update_by,
        update_channel,
    })
}

/// A row that runs in the owner's session (`managed: "session"`).
pub fn is_session(row: &Value) -> bool {
    row.str_of("managed").as_deref() == Some("session")
}

/// What `${package}` becomes for a payload dir: `${component}/<payload>`, or `${component}` for an empty one.
fn package_as(payload: &str) -> Result<String, String> {
    if payload.is_empty() {
        return Ok("${component}".to_string());
    }
    if !rel_ok(payload) {
        return Err(format!(
            "payload dir '{payload}' is not a plain relative path"
        ));
    }
    Ok(format!("${{component}}/{payload}"))
}

impl Manifest {
    /// The rows as catalogue rows for the registry: `${package}` becomes `${component}/<payload>`, and each row
    /// gets the package's priority unless it names a lower one. `payload` is the payload dir relative to the
    /// placed component (a plain relative path, or empty for the component dir itself). The session row is not
    /// here: it is not a registry row (`session_row`).
    pub fn registry_rows(&self, payload: &str) -> Result<Vec<Value>, String> {
        let to = package_as(payload)?;
        Ok(self
            .rows
            .iter()
            .filter(|r| !is_session(r))
            .map(|r| {
                let mut row = swap_token(r, &to);
                if row.field("priority").is_none() {
                    row.set("priority", s(&self.priority));
                }
                row
            })
            .collect())
    }

    /// The ids of the rows under bold-sup (not the session row).
    pub fn row_ids(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| !is_session(r))
            .filter_map(|r| r.str_of("id"))
            .collect()
    }

    /// The session row, with `${package}` as `${component}/<payload>` (as `registry_rows`), or None.
    pub fn session_row(&self, payload: &str) -> Result<Option<Value>, String> {
        let to = package_as(payload)?;
        Ok(self
            .rows
            .iter()
            .find(|r| is_session(r))
            .map(|r| swap_token(r, &to)))
    }

    pub fn to_json(&self) -> Value {
        let nd = &self.needs;
        obj(vec![
            ("format", n(FORMAT as f64)),
            ("id", s(&self.id)),
            ("version", s(&self.version)),
            ("channel", s(&self.channel)),
            ("priority", s(&self.priority)),
            ("rows", arr(self.rows.clone())),
            (
                "needs",
                obj(vec![
                    ("vms", {
                        let mut vm = obj(vec![
                            ("macos", n(nd.vms as f64)),
                            ("reserve", n(nd.vm_reserve as f64)),
                        ]);
                        if let Some(net) = &nd.vm_net {
                            vm.set(
                                "net",
                                obj(vec![
                                    ("isolate", b(true)),
                                    (
                                        "host_ports",
                                        arr(net.host_ports.iter().map(|x| n(*x as f64)).collect()),
                                    ),
                                ]),
                            );
                        }
                        vm
                    }),
                    ("memory_gb", n(nd.memory_gb as f64)),
                    ("disk_gb", n(nd.disk_gb as f64)),
                    (
                        "network",
                        obj(vec![
                            (
                                "listen",
                                arr(nd.listen.iter().map(|x| n(*x as f64)).collect()),
                            ),
                            ("outbound", arr(nd.outbound.iter().map(|x| s(x)).collect())),
                        ]),
                    ),
                    (
                        "tcc",
                        arr(nd
                            .tcc
                            .iter()
                            .map(|t| {
                                obj(vec![
                                    ("service", s(&t.service)),
                                    ("row", s(&t.row)),
                                    ("why", s(&t.why)),
                                ])
                            })
                            .collect()),
                    ),
                    ("session", s(&nd.session)),
                    (
                        "session_data",
                        arr(nd.session_data.iter().map(|x| s(x)).collect()),
                    ),
                    (
                        "backup_exclude",
                        arr(nd.backup_exclude.iter().map(|x| s(x)).collect()),
                    ),
                    (
                        "secrets",
                        arr(nd
                            .secrets
                            .iter()
                            .map(|r| obj(vec![("name", s(&r.name)), ("why", s(&r.why))]))
                            .collect()),
                    ),
                ]),
            ),
            (
                "settings",
                arr(self
                    .settings
                    .iter()
                    .map(|r| {
                        obj(vec![
                            ("key", s(&r.key)),
                            ("want", s(&r.want)),
                            ("why", s(&r.why)),
                        ])
                    })
                    .collect()),
            ),
            (
                "update",
                obj(vec![
                    ("by", s(&self.update_by)),
                    ("channel", s(&self.update_channel)),
                ]),
            ),
        ])
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ident::vault_name_ok;

    pub const MES_APP: &str = r#"{"format":1,"id":"mes","name":"Mes","summary":"Your messages on your own Mac",
      "tier":"verified","component":"mes","bundled":null,"data":["state","cell"],"ports":[8495,8509],
      "package":{"pkg_id":"com.startmes.box","grant":{"priority":"critical","vm_slots":2,"vm_reserve":1,
        "settings":["power.sleep","power.autorestart","updates.auto-install-macos"],"tcc":[],"timers":true,
        "backup_exclude":true,"secrets":["licence"],"vm_net":true}}}"#;

    pub const MES_MANIFEST: &str = r#"{"format":1,"id":"mes","version":"1734","channel":"stable",
      "priority":"critical",
      "rows":[
        {"id":"mes-hub","kind":"server","managed":"sup","expect":"up","port":8495,
         "run":["${package}/bin/Mes","--exec","${package}/bin/mes-hub"],
         "env":{"MESSAGES_BIND":"127.0.0.1","MES_STATE_DIR":"${data}/state"},
         "ready":{"port":8495,"timeoutS":120},"health":{"port":8495,"http":"/v1/health"}},
        {"id":"mes-cell","kind":"server","managed":"sup","expect":"up",
         "run":["${bin}/boldos","vm","run","--app","mes","--","${package}/tart/tart.app/Contents/MacOS/tart","run","mes-cell","--no-graphics"],
         "env":{"TART_HOME":"${data}/cell/tart"}},
        {"id":"mes-beat","kind":"timer","managed":"sup","priority":"background",
         "run":["${package}/bin/node","${package}/scripts/mes-beat.mjs"],"schedule":{"every":60}}],
      "needs":{"vms":{"macos":1,"reserve":1,"net":{"isolate":true,"host_ports":[8495]}},"memory_gb":12,"disk_gb":80,
        "network":{"listen":[8495],"outbound":["https","iroh"]},"tcc":[],"session":"none",
        "backup_exclude":["cell"],"secrets":[{"name":"licence","why":"the Mes licence key"}]},
      "settings":[{"key":"power.sleep","want":"never","why":"the hub answers messages at night"}],
      "update":{"by":"boldos","channel":"stable"}}"#;

    pub fn mes_app() -> App {
        catalog::parse_app(&json::parse(MES_APP).unwrap()).unwrap()
    }

    fn with(text: &str, edit: impl Fn(&mut Value)) -> Value {
        let mut v = json::parse(text).unwrap();
        edit(&mut v);
        v
    }

    fn refused(v: &Value, needle: &str) {
        let e = check_manifest(v, &mes_app()).expect_err("must be refused");
        assert!(
            e.iter().any(|x| x.contains(needle)),
            "{needle} not in {e:?}"
        );
    }

    fn row_set(v: &mut Value, i: usize, k: &str, x: Value) {
        if let Value::Obj(kv) = v {
            if let Some((_, Value::Arr(rows))) = kv.iter_mut().find(|(k, _)| k == "rows") {
                rows[i].set(k, x);
            }
        }
    }

    #[test]
    fn the_mes_manifest_is_accepted_and_becomes_registry_rows() {
        let m = parse_manifest(MES_MANIFEST, &mes_app()).unwrap();
        assert_eq!(
            (
                m.version.as_str(),
                m.priority.as_str(),
                m.needs.vms,
                m.needs.vm_reserve
            ),
            ("1734", "critical", 1, 1)
        );
        let rows = m.registry_rows("payload").unwrap();
        let hub = &rows[0];
        assert_eq!(
            hub.str_of("priority").as_deref(),
            Some("critical"),
            "the package priority is applied"
        );
        assert_eq!(
            rows[2].str_of("priority").as_deref(),
            Some("background"),
            "a lower row priority stays"
        );
        let run0 = hub.field("run").and_then(Value::as_arr).unwrap()[0]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(run0, "${component}/payload/bin/Mes");
        let vars = catalog::Vars {
            component: Some("/Library/BoldOS/components/mes/1734".into()),
            data: "/d".into(),
            bin: "/b".into(),
        };
        let r = catalog::resolve(hub, &vars).unwrap();
        assert_eq!(
            r.field("run").and_then(Value::as_arr).unwrap()[0].as_str(),
            Some("/Library/BoldOS/components/mes/1734/payload/bin/Mes")
        );
        assert!(m.registry_rows("../x").is_err());
        // The round trip prints the same manifest the parser accepts.
        assert_eq!(check_manifest(&m.to_json(), &mes_app()).unwrap(), m);
    }

    #[test]
    fn a_manifest_outside_its_grant_is_refused() {
        refused(
            &with(MES_MANIFEST, |v| v.set("priority", s("control"))),
            "priority must be",
        );
        refused(
            &with(MES_MANIFEST, |v| v.set("id", s("other"))),
            "is not the catalogue's",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                if let Some(Value::Obj(nd)) = v.field("needs").cloned().map(|mut x| {
                    x.set("vms", obj(vec![("macos", n(2.0)), ("reserve", n(2.0))]));
                    x
                }) {
                    v.set("needs", Value::Obj(nd));
                }
            }),
            "reserve 2 is above the grant",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                v.set(
                    "settings",
                    arr(vec![obj(vec![
                        ("key", s("filevault.on")),
                        ("want", s("on")),
                        ("why", s("x")),
                    ])]),
                )
            }),
            "never asks for FileVault",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                v.set(
                    "settings",
                    arr(vec![obj(vec![
                        ("key", s("firewall.on")),
                        ("want", s("off")),
                        ("why", s("x")),
                    ])]),
                )
            }),
            "not in the grant",
        );
        refused(
            &with(MES_MANIFEST, |v| v.set("extra", b(true))),
            "unknown key 'extra'",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                v.set("update", obj(vec![("by", s("vendor"))]))
            }),
            "by must be boldos",
        );
    }

    #[test]
    fn a_schedule_that_the_supervisor_cannot_read_is_refused() {
        let timer = |text: &str| {
            let sc = json::parse(text).unwrap();
            with(MES_MANIFEST, |v| row_set(v, 2, "schedule", sc.clone()))
        };
        for bad in [
            r#"{"at":"03:00"}"#,
            r#"{"at":[]}"#,
            r#"{"at":{"Hour":3}}"#,
            r#"{"at":[{}]}"#,
            r#"{"at":["03:00"]}"#,
            r#"{"at":[{"hour":3,"minute":0}]}"#,
            r#"{"at":[{"Hour":3},{"Hour":24}]}"#,
            r#"{"at":[{"Hour":"3"}]}"#,
            r#"{"at":[{"Minute":60}]}"#,
            r#"{"at":[{"Minute":1.5}]}"#,
            r#"{"at":[{"Day":0}]}"#,
            r#"{"at":[{"Month":13}]}"#,
            r#"{"at":[{"Weekday":8}]}"#,
            r#"{"every":60,"at":[]}"#,
            r#"{"every":60,"jitterS":-1}"#,
            r#"{"every":60,"jitterS":"5"}"#,
            r#"{"every":60,"catchUp":1}"#,
        ] {
            refused(&timer(bad), "schedule");
        }
        for good in [
            r#"{"at":[{"Hour":3,"Minute":0}],"jitterS":0,"catchUp":true}"#,
            r#"{"at":[{"Weekday":0,"Hour":23,"Minute":59},{"Weekday":7},{"Day":31,"Month":12}]}"#,
            r#"{"every":3600,"jitterS":300}"#,
        ] {
            assert!(check_manifest(&timer(good), &mes_app()).is_ok(), "{good}");
        }
    }

    #[test]
    fn package_rows_keep_the_catalogue_rules() {
        refused(
            &with(MES_MANIFEST, |v| {
                row_set(v, 0, "run", arr(vec![s("/usr/bin/curl")]))
            }),
            "run[0] must start with",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                row_set(v, 0, "run", arr(vec![s("${component}/x")]))
            }),
            "a package row uses",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                row_set(v, 0, "env", obj(vec![("BIND", s("0.0.0.0"))]))
            }),
            "non-loopback",
        );
        refused(
            &with(MES_MANIFEST, |v| row_set(v, 0, "id", s("hub"))),
            "the row id must be",
        );
        refused(
            &with(MES_MANIFEST, |v| row_set(v, 0, "label", s("x"))),
            "unknown key 'label'",
        );
        refused(
            &with(MES_MANIFEST, |v| row_set(v, 0, "port", n(8509.0))),
            "not in needs.network.listen",
        );
        refused(
            &with(MES_MANIFEST, |v| row_set(v, 2, "kind", s("server"))),
            "schedule is only for kind timer",
        );
        refused(
            &with(MES_MANIFEST, |v| row_set(v, 0, "managed", s("launchd"))),
            "managed must be sup",
        );
        refused(
            &with(MES_MANIFEST, |v| {
                v.set("priority", s("normal"));
                row_set(v, 0, "priority", s("critical"));
            }),
            "above the package's",
        );
    }

    #[test]
    fn grants_are_checked_in_the_catalogue() {
        let bad = MES_APP.replace("\"vm_slots\":2", "\"vm_slots\":3");
        let e = catalog::parse_app(&json::parse(&bad).unwrap()).unwrap_err();
        assert!(
            e.iter()
                .any(|x| x.contains("vm_slots must be an integer from 0 to 2")),
            "{e:?}"
        );
        let fv = MES_APP.replace("\"power.sleep\",", "\"filevault.on\",");
        let e = catalog::parse_app(&json::parse(&fv).unwrap()).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("FileVault is never granted")),
            "{e:?}"
        );
        let rows = MES_APP.replace("\"package\":", "\"rows\":[{\"id\":\"mes\"}],\"package\":");
        let e = catalog::parse_app(&json::parse(&rows).unwrap()).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("rows come from its manifest")),
            "{e:?}"
        );
        let nocomp = MES_APP.replace("\"component\":\"mes\"", "\"component\":null");
        let e = catalog::parse_app(&json::parse(&nocomp).unwrap()).unwrap_err();
        assert!(e.iter().any(|x| x.contains("needs a component")), "{e:?}");
        // Negative control: the good app parses, and an app without the block is not a package.
        assert!(mes_app().package.is_some());
        let e = check_manifest(
            &json::parse(MES_MANIFEST).unwrap(),
            &catalog::parse_app(&json::parse(catalog::tests::OLLAMA).unwrap()).unwrap(),
        )
        .unwrap_err();
        assert!(e[0].contains("not a package app"));
    }

    /// The Mes manifest with one `needs` key replaced.
    fn needs_with(k: &str, x: Value) -> Value {
        with(MES_MANIFEST, |v| {
            let mut nd = v.field("needs").cloned().unwrap();
            nd.set(k, x.clone());
            v.set("needs", nd);
        })
    }

    fn vms_net(net: Value) -> Value {
        needs_with(
            "vms",
            obj(vec![("macos", n(1.0)), ("reserve", n(1.0)), ("net", net)]),
        )
    }

    fn net(isolate: Value, ports: &[f64]) -> Value {
        obj(vec![
            ("isolate", isolate),
            ("host_ports", arr(ports.iter().map(|q| n(*q)).collect())),
        ])
    }

    fn app_without(grant_key: &str) -> App {
        let text = match grant_key {
            "backup_exclude" => {
                MES_APP.replace("\"backup_exclude\":true", "\"backup_exclude\":false")
            }
            "secrets" => MES_APP.replace("\"secrets\":[\"licence\"]", "\"secrets\":[]"),
            "vm_net" => MES_APP.replace(",\"vm_net\":true", ""),
            _ => unreachable!(),
        };
        assert_ne!(text, MES_APP, "{grant_key}: the edit must change the app");
        catalog::parse_app(&json::parse(&text).unwrap()).unwrap()
    }

    #[test]
    fn the_three_install_needs_are_read_and_round_trip() {
        let m = parse_manifest(MES_MANIFEST, &mes_app()).unwrap();
        assert_eq!(m.needs.backup_exclude, vec!["cell".to_string()]);
        assert_eq!(
            m.needs.secrets,
            vec![SecretReq {
                name: "licence".into(),
                why: "the Mes licence key".into()
            }]
        );
        assert_eq!(m.needs.secrets[0].vault("mes"), "mes-licence");
        assert_eq!(
            m.needs.vm_net,
            Some(VmNet {
                host_ports: vec![8495]
            })
        );
        let g = &mes_app().package.unwrap().grant;
        assert!(g.backup_exclude && g.vm_net && g.secrets == vec!["licence".to_string()]);
        // Absent needs ask for nothing.
        let bare = with(MES_MANIFEST, |v| {
            let mut nd = v.field("needs").cloned().unwrap();
            if let Value::Obj(kv) = &mut nd {
                kv.retain(|(k, _)| k != "backup_exclude" && k != "secrets");
            }
            nd.set("vms", obj(vec![("macos", n(1.0)), ("reserve", n(1.0))]));
            v.set("needs", nd);
        });
        let m = check_manifest(&bare, &mes_app()).unwrap();
        assert!(m.needs.backup_exclude.is_empty() && m.needs.secrets.is_empty());
        assert_eq!(m.needs.vm_net, None);
        assert_eq!(check_manifest(&m.to_json(), &mes_app()).unwrap(), m);
    }

    #[test]
    fn each_install_need_is_refused_when_the_grant_lacks_it() {
        let good = json::parse(MES_MANIFEST).unwrap();
        for (key, needle) in [
            ("backup_exclude", "the grant has no backup_exclude"),
            ("secrets", "licence is not in the grant"),
            ("vm_net", "the grant has no vm_net"),
        ] {
            let e = check_manifest(&good, &app_without(key)).unwrap_err();
            assert!(e.iter().any(|x| x.contains(needle)), "{key}: {e:?}");
            assert_eq!(e.len(), 1, "{key}: only that need is refused: {e:?}");
        }
        // Negative control: the full grant accepts the same manifest.
        assert!(check_manifest(&good, &mes_app()).is_ok());
    }

    #[test]
    fn bad_install_needs_are_refused() {
        let cases: Vec<(Value, &str)> = vec![
            (
                needs_with("backup_exclude", arr(vec![s("logs")])),
                "'logs' is not one of the app's data dirs",
            ),
            (
                needs_with("backup_exclude", arr(vec![s("cell"), s("cell")])),
                "'cell' is named twice",
            ),
            (
                needs_with("backup_exclude", s("cell")),
                "backup_exclude must be a list of strings",
            ),
            (
                needs_with("secrets", s("licence")),
                "secrets must be a list",
            ),
            (
                needs_with(
                    "secrets",
                    arr(vec![obj(vec![("name", s("Licence")), ("why", s("x"))])]),
                ),
                "name must be a-z",
            ),
            (
                needs_with(
                    "secrets",
                    arr(vec![obj(vec![
                        ("name", s(&"a".repeat(40))),
                        ("why", s("x")),
                    ])]),
                ),
                "at most 40 bytes",
            ),
            (
                needs_with(
                    "secrets",
                    arr(vec![obj(vec![("name", s("licence")), ("why", s(""))])]),
                ),
                "why must be one line",
            ),
            (
                needs_with(
                    "secrets",
                    arr(vec![obj(vec![
                        ("name", s("licence")),
                        ("why", s("x")),
                        ("value", s("v")),
                    ])]),
                ),
                "unknown key 'value'",
            ),
            (
                needs_with(
                    "secrets",
                    arr(vec![
                        obj(vec![("name", s("licence")), ("why", s("x"))]),
                        obj(vec![("name", s("licence")), ("why", s("y"))]),
                    ]),
                ),
                "licence is asked twice",
            ),
            (vms_net(net(b(false), &[8495.0])), "isolate must be true"),
            (
                vms_net(obj(vec![("host_ports", arr(vec![]))])),
                "isolate must be true",
            ),
            (
                vms_net(net(b(true), &[22.0])),
                "host_ports 22 is not one of the app's ports",
            ),
            (
                vms_net(net(b(true), &[8495.0, 8495.0])),
                "host_ports names 8495 twice",
            ),
            (vms_net(s("isolate")), "net: not an object"),
            (
                vms_net(obj(vec![("isolate", b(true)), ("lan", b(true))])),
                "unknown key 'lan'",
            ),
            (
                needs_with(
                    "vms",
                    obj(vec![("macos", n(0.0)), ("net", net(b(true), &[]))]),
                ),
                "a guest network needs macos 1 or more",
            ),
        ];
        for (v, needle) in &cases {
            refused(v, needle);
        }
        // Negative control: an isolated net with no host port is good.
        assert!(check_manifest(&vms_net(net(b(true), &[])), &mes_app()).is_ok());
    }

    #[test]
    fn bad_install_grants_are_refused_in_the_catalogue() {
        for (from, to, needle) in [
            (
                "\"backup_exclude\":true",
                "\"backup_exclude\":\"yes\"",
                "backup_exclude must be true or false",
            ),
            (
                "\"vm_net\":true",
                "\"vm_net\":1",
                "vm_net must be true or false",
            ),
            (
                "\"secrets\":[\"licence\"]",
                "\"secrets\":\"licence\"",
                "secrets must be a list of strings",
            ),
            (
                "\"secrets\":[\"licence\"]",
                "\"secrets\":[\"../x\"]",
                "secret '../x' must be a-z",
            ),
        ] {
            let bad = MES_APP.replace(from, to);
            assert_ne!(bad, MES_APP);
            let e = catalog::parse_app(&json::parse(&bad).unwrap()).unwrap_err();
            assert!(e.iter().any(|x| x.contains(needle)), "{needle}: {e:?}");
        }
        let long = MES_APP.replace("[\"licence\"]", &format!("[\"{}\"]", "a".repeat(37)));
        let e = catalog::parse_app(&json::parse(&long).unwrap()).unwrap_err();
        assert!(e.iter().any(|x| x.contains("at most 40 bytes")), "{e:?}");
        // Negative control: 36 bytes makes a 40-byte vault name.
        let fits = MES_APP.replace("[\"licence\"]", &format!("[\"{}\"]", "a".repeat(36)));
        assert!(catalog::parse_app(&json::parse(&fits).unwrap()).is_ok());
        assert!(vault_name_ok("mes-licence") && !vault_name_ok("-x") && !vault_name_ok("a_b"));
    }

    /// The Mes app with `session: true` in its grant.
    pub fn session_app() -> App {
        let text = MES_APP.replace("\"vm_net\":true}", "\"vm_net\":true,\"session\":true}");
        assert_ne!(text, MES_APP);
        catalog::parse_app(&json::parse(&text).unwrap()).unwrap()
    }

    /// The Mes manifest with the cell VM as the session row and `cell` as its session data.
    pub fn session_manifest() -> String {
        let t = MES_MANIFEST
            .replace(
                r#""id":"mes-cell","kind":"server","managed":"sup""#,
                r#""id":"mes-cell","kind":"server","managed":"session","stopGraceS":30"#,
            )
            .replace(
                r#""session":"none","#,
                r#""session":"aqua","session_data":["cell"],"#,
            );
        assert!(t.contains(r#""managed":"session""#) && t.contains("session_data"));
        t
    }

    fn session_refused(v: &Value, needle: &str) {
        let e = check_manifest(v, &session_app()).expect_err("must be refused");
        assert!(
            e.iter().any(|x| x.contains(needle)),
            "{needle} not in {e:?}"
        );
    }

    #[test]
    fn a_session_row_is_accepted_with_the_grant_and_is_not_a_registry_row() {
        let m = parse_manifest(&session_manifest(), &session_app()).unwrap();
        assert_eq!(m.needs.session, "aqua");
        assert_eq!(m.needs.session_data, vec!["cell".to_string()]);
        assert!(session_app().package.unwrap().grant.session);
        assert_eq!(m.row_ids(), vec!["mes-hub".to_string(), "mes-beat".into()]);
        let rows = m.registry_rows("payload").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(!rows.iter().any(is_session));
        let sr = m.session_row("payload").unwrap().unwrap();
        assert_eq!(sr.str_of("id").as_deref(), Some("mes-cell"));
        assert!(
            sr.field("priority").is_none(),
            "a session row gets no priority"
        );
        let run = json::to_string(sr.field("run").unwrap());
        assert!(
            run.starts_with(
                r#"["${bin}/boldos","vm","run","--app","mes","--","${component}/payload/tart/"#
            ),
            "{run}"
        );
        assert_eq!(check_manifest(&m.to_json(), &session_app()).unwrap(), m);
        // A manifest with no session row has none.
        let plain = parse_manifest(MES_MANIFEST, &mes_app()).unwrap();
        assert_eq!(plain.session_row("payload").unwrap(), None);
        assert!(plain.needs.session_data.is_empty());
    }

    #[test]
    fn each_session_refusal_has_its_negative_control() {
        let good = session_manifest();
        let v = |t: &str| json::parse(t).unwrap();
        // The grant: without `session` the same manifest is refused, and only for that.
        let e = check_manifest(&v(&good), &mes_app()).unwrap_err();
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(
            e[0].contains("session aqua: the grant has no session"),
            "{e:?}"
        );
        let cases: Vec<(String, &str)> =
            vec![
            (
                good.replace(
                    r#""managed":"session","stopGraceS":30"#,
                    r#""managed":"sup""#,
                ),
                "needs exactly one row managed session (0 found)",
            ),
            (
                good.replace(
                    r#""id":"mes-hub","kind":"server","managed":"sup","expect":"up","port":8495,"#,
                    r#""id":"mes-hub","kind":"server","managed":"session","#,
                ),
                "(2 found)",
            ),
            (
                good.replace(
                    r#""session":"aqua","session_data":["cell"],"#,
                    r#""session":"none","#,
                ),
                "a row managed session needs needs.session aqua",
            ),
            (
                good.replace(r#""session_data":["cell"]"#, r#""session_data":[]"#),
                "needs at least one data dir",
            ),
            (
                MES_MANIFEST.replace(
                    r#""session":"none","#,
                    r#""session":"none","session_data":["cell"],"#,
                ),
                "session_data: only with session aqua",
            ),
            (
                good.replace(r#""session_data":["cell"]"#, r#""session_data":["logs"]"#),
                "'logs' is not one of the app's data dirs",
            ),
            (
                good.replace(
                    r#""session_data":["cell"]"#,
                    r#""session_data":["cell","cell"]"#,
                ),
                "'cell' is named twice",
            ),
            (
                good.replace(r#""session_data":["cell"]"#, r#""session_data":["state/x"]"#),
                "'state/x' is not one of the app's data dirs",
            ),
            (
                good.replace(r#""session_data":["cell"]"#, r#""session_data":"cell""#),
                "session_data must be a list of strings",
            ),
            (
                good.replace(r#""stopGraceS":30"#, r#""stopGraceS":30,"port":8495"#),
                "a session row has no 'port'",
            ),
            (
                good.replace(
                    r#""stopGraceS":30"#,
                    r#""stopGraceS":30,"priority":"critical""#,
                ),
                "a session row has no 'priority'",
            ),
            (
                good.replace(
                    r#""stopGraceS":30"#,
                    r#""stopGraceS":30,"restart":"always""#,
                ),
                "a session row has no 'restart'",
            ),
            (
                good.replace(
                    r#""stopGraceS":30"#,
                    r#""stopGraceS":30,"ready":{"port":8495}"#,
                ),
                "a session row has no 'ready'",
            ),
            (
                good.replace(
                    r#""id":"mes-cell","kind":"server""#,
                    r#""id":"mes-cell","kind":"oneshot""#,
                ),
                "a session row is kind server",
            ),
            (
                good.replace(
                    r#""managed":"session","stopGraceS":30,"expect":"up""#,
                    r#""managed":"session","stopGraceS":30,"expect":"down""#,
                ),
                "a session row's expect is up",
            ),
            (
                good.replace(r#""stopGraceS":30"#, r#""stopGraceS":0"#),
                "stopGraceS must be an integer from 1 to 300",
            ),
            (
                good.replace(r#""stopGraceS":30"#, r#""stopGraceS":301"#),
                "stopGraceS must be an integer from 1 to 300",
            ),
            (
                good.replace(r#""managed":"session""#, r#""managed":"launchd""#),
                "managed must be sup or session",
            ),
            (
                good.replace(
                    r#""run":["${bin}/boldos","vm","run""#,
                    r#""run":["/usr/bin/tart","vm","run""#,
                ),
                "run[0] must start with",
            ),
            (
                good.replace(
                    r#""TART_HOME":"${data}/cell/tart""#,
                    r#""TART_HOME":"${home}/tart""#,
                ),
                "unknown placeholder",
            ),
        ];
        for (text, needle) in &cases {
            assert_ne!(text, &good, "{needle}: the edit must change the manifest");
            session_refused(&v(text), needle);
        }
        // A nested data dir of the app is still not a session dir: one name under ${data} only.
        let nested = catalog::parse_app(
            &json::parse(
                &MES_APP
                    .replace("\"vm_net\":true}", "\"vm_net\":true,\"session\":true}")
                    .replace(
                        r#""data":["state","cell"]"#,
                        r#""data":["state","cell","cell/vm"]"#,
                    ),
            )
            .unwrap(),
        )
        .unwrap();
        let e = check_manifest(
            &v(&good.replace(
                r#""session_data":["cell"]"#,
                r#""session_data":["cell/vm"]"#,
            )),
            &nested,
        )
        .unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("must be one dir name")),
            "{e:?}"
        );
        assert!(check_manifest(&v(&good), &nested).is_ok());
        // Negative controls: the good manifest with the grant, `expect` absent, and the grace at its bounds.
        assert!(check_manifest(&v(&good), &session_app()).is_ok());
        for ok in [
            good.replace(r#","expect":"up","#, ","),
            good.replace(r#""stopGraceS":30"#, r#""stopGraceS":1"#),
            good.replace(r#""stopGraceS":30"#, r#""stopGraceS":300"#),
            good.replace(
                r#""managed":"session","stopGraceS":30"#,
                r#""managed":"session""#,
            ),
        ] {
            assert_ne!(ok, good);
            assert!(check_manifest(&v(&ok), &session_app()).is_ok(), "{ok}");
        }
    }

    #[test]
    fn a_bad_session_grant_is_refused_in_the_catalogue() {
        let bad = MES_APP.replace("\"vm_net\":true}", "\"vm_net\":true,\"session\":\"yes\"}");
        assert_ne!(bad, MES_APP);
        let e = catalog::parse_app(&json::parse(&bad).unwrap()).unwrap_err();
        assert!(
            e.iter()
                .any(|x| x.contains("session must be true or false")),
            "{e:?}"
        );
        // Negative control: absent grants nothing, true grants it.
        assert!(!mes_app().package.unwrap().grant.session);
        assert!(session_app().package.unwrap().grant.session);
    }

    #[test]
    fn a_grant_with_no_timers_refuses_a_timer() {
        let app = catalog::parse_app(
            &json::parse(&MES_APP.replace("\"timers\":true", "\"timers\":false")).unwrap(),
        )
        .unwrap();
        let e = parse_manifest(MES_MANIFEST, &app).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("the grant has no timers")),
            "{e:?}"
        );
    }
}
