//! A package app's `package` block in the catalogue: which pkg, where its manifest is, and the grant, the most the
//! manifest (`package`) may ask for. It also holds the words the two share and the helpers both parse with. Pure.

use crate::ident::{rel_ok, vault_name_ok, VAULT_NAME_MAX};
use crate::json::{arr, b, n, obj, s, Value};
use crate::rec::{opt, req, Rec, Ty};

/// The manifest's file name at the payload root.
pub const MANIFEST: &str = "boldos.json";

/// The row classes a package may name, lowest first. `control` stays BoldOS's own.
pub const PRIORITIES: [&str; 3] = ["background", "normal", "critical"];

/// The privacy (TCC) services a package may say it needs. BoldOS cannot grant one: each becomes a step for a
/// person in System Settings.
pub const TCC_SERVICES: [&str; 6] = [
    "full-disk-access",
    "accessibility",
    "automation",
    "local-network",
    "screen-recording",
    "post-event",
];

/// The most macOS guests that run at once on one Mac (Apple's limit).
pub const MAX_VMS: i64 = 2;

/// One host setting an app may ask for: its key, the values it may want, and the module that owns it. `module`
/// None: BoldOS reports the setting and a person changes it. This is the start of the ~50-setting watch list
/// (`docs/decisions.md`, 2026-12-18).
pub struct Setting {
    pub key: &'static str,
    pub wants: &'static [&'static str],
    pub module: Option<&'static str>,
}

const ON_OFF: &[&str] = &["on", "off"];
pub const SETTINGS: [Setting; 14] = [
    Setting {
        key: "power.sleep",
        wants: &["never", "default"],
        module: Some("power"),
    },
    Setting {
        key: "power.displaysleep",
        wants: &["never", "default"],
        module: Some("power"),
    },
    Setting {
        key: "power.disksleep",
        wants: &["never", "default"],
        module: Some("power"),
    },
    Setting {
        key: "power.wake-on-lan",
        wants: ON_OFF,
        module: Some("power"),
    },
    Setting {
        key: "power.autorestart",
        wants: ON_OFF,
        module: Some("boot"),
    },
    Setting {
        key: "sharing.remote-login",
        wants: ON_OFF,
        module: Some("boot"),
    },
    Setting {
        key: "updates.auto-install-macos",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "updates.critical",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "firewall.on",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "firewall.stealth",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "sharing.screen",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "login.autologin",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "screen.lock",
        wants: ON_OFF,
        module: None,
    },
    Setting {
        key: "timemachine.exclude-data",
        wants: &["on"],
        module: None,
    },
];

pub fn setting(key: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|x| x.key == key)
}

/// The catalogue's `package` block: which pkg, where its manifest is, and the grant.
#[derive(Clone, Debug, PartialEq)]
pub struct PackageRef {
    /// The pkg's identifier (`pkgutil`), checked at install.
    pub pkg_id: String,
    /// The manifest's path in the payload (default `boldos.json`).
    pub manifest: String,
    pub grant: Grant,
}

/// The most a package may ask for. Absent keys grant nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Grant {
    /// The highest row class (`PRIORITIES`); default `normal`.
    pub priority: String,
    pub vm_slots: i64,
    pub vm_reserve: i64,
    pub settings: Vec<String>,
    pub tcc: Vec<String>,
    pub timers: bool,
    /// It may ask BoldOS to keep some of its data dirs out of Time Machine and Spotlight.
    pub backup_exclude: bool,
    /// The secret names it may ask BoldOS to deliver from the vault (vault name `<id>-<name>`).
    pub secrets: Vec<String>,
    /// It may ask for an isolated guest network (a pf anchor BoldOS owns).
    pub vm_net: bool,
    /// It may run one row in the owner's login session (`needs.session: "aqua"`) with owner-owned data dirs.
    pub session: bool,
}

pub(crate) static PACKAGE_REF: Rec = Rec {
    name: "package-ref",
    title: "The catalogue's package block",
    open: false,
    fields: &[
        req("pkg_id", Ty::Str, "The pkg identifier (reverse DNS)."),
        opt(
            "manifest",
            Ty::Str,
            "The manifest's path in the payload. Default boldos.json.",
        ),
        opt(
            "grant",
            Ty::Object(&GRANT),
            "The grant. Absent: normal priority and nothing else.",
        ),
    ],
};
pub(crate) static GRANT: Rec = Rec {
    name: "package-grant",
    title: "The most a package may ask for",
    open: false,
    fields: &[
        opt("priority", Ty::Enum(&PRIORITIES), "The highest row class. Default normal."),
        opt("vm_slots", Ty::Int, "The most macOS VM slots (0-2)."),
        opt("vm_reserve", Ty::Int, "The most slots it may reserve (at most vm_slots)."),
        opt("settings", Ty::StrArray, "The host setting keys it may ask for (grant::SETTINGS). Never filevault.*."),
        opt("tcc", Ty::StrArray, "The privacy services it may say it needs (grant::TCC_SERVICES)."),
        opt("timers", Ty::Bool, "It may have timer rows."),
        opt("backup_exclude", Ty::Bool, "It may ask that some of its data dirs stay out of Time Machine and Spotlight."),
        opt("secrets", Ty::StrArray, "The secret names it may ask BoldOS to deliver from the vault (vault name <id>-<name>)."),
        opt("vm_net", Ty::Bool, "It may ask for an isolated guest network (a pf anchor BoldOS owns)."),
        opt("session", Ty::Bool, "It may run one row in the owner's login session (needs.session aqua) with owner-owned data dirs (needs.session_data)."),
    ],
};

/// Parse the catalogue's `package` block of app `app`.
pub fn parse_ref(app: &str, v: &Value, p: &mut Vec<String>) -> Option<PackageRef> {
    let at = format!("{app}: package");
    let n0 = p.len();
    if !keys_in(v, &PACKAGE_REF, &at, p) {
        return None;
    }
    let pkg_id = v.str_of("pkg_id").unwrap_or_default();
    if !pkg_id_ok(&pkg_id) {
        p.push(format!("{at}: pkg_id must be a reverse-DNS pkg identifier"));
    }
    let manifest = match v.get("manifest") {
        None => MANIFEST.to_string(),
        Some(Value::Str(t)) if rel_ok(t) && t.ends_with(".json") => t.clone(),
        Some(_) => {
            p.push(format!(
                "{at}: manifest must be a plain relative path to a .json file"
            ));
            String::new()
        }
    };
    let mut grant = Grant {
        priority: "normal".into(),
        ..Grant::default()
    };
    match v.field("grant") {
        None => {}
        Some(g) => {
            let ga = format!("{at}: grant");
            if keys_in(g, &GRANT, &ga, p) {
                if let Some(pr) = g.field("priority") {
                    match pr.as_str() {
                        Some(t) if rank(t).is_some() => grant.priority = t.to_string(),
                        _ => p.push(format!(
                            "{ga}: priority must be background, normal or critical"
                        )),
                    }
                }
                grant.vm_slots = int_in(
                    g.field("vm_slots"),
                    0,
                    MAX_VMS,
                    &format!("{ga}: vm_slots"),
                    p,
                );
                grant.vm_reserve = int_in(
                    g.field("vm_reserve"),
                    0,
                    grant.vm_slots,
                    &format!("{ga}: vm_reserve"),
                    p,
                );
                grant.settings = texts(g.field("settings"), &format!("{ga}: settings"), p);
                for k in &grant.settings {
                    if k.starts_with("filevault") {
                        p.push(format!("{ga}: {k}: FileVault is never granted to an app"));
                    } else if setting(k).is_none() {
                        p.push(format!("{ga}: unknown setting '{k}'"));
                    }
                }
                grant.tcc = texts(g.field("tcc"), &format!("{ga}: tcc"), p);
                for t in &grant.tcc {
                    if !TCC_SERVICES.contains(&t.as_str()) {
                        p.push(format!("{ga}: unknown tcc service '{t}'"));
                    }
                }
                grant.timers = bool_in(g.field("timers"), &format!("{ga}: timers"), p);
                grant.backup_exclude = bool_in(
                    g.field("backup_exclude"),
                    &format!("{ga}: backup_exclude"),
                    p,
                );
                grant.secrets = texts(g.field("secrets"), &format!("{ga}: secrets"), p);
                for x in &grant.secrets {
                    if !secret_name_ok(app, x) {
                        p.push(format!(
                            "{ga}: secret '{x}' must be a-z, 0-9 and '-', and {app}-{x} at most {VAULT_NAME_MAX} bytes"
                        ));
                    }
                }
                grant.vm_net = bool_in(g.field("vm_net"), &format!("{ga}: vm_net"), p);
                grant.session = bool_in(g.field("session"), &format!("{ga}: session"), p);
            }
        }
    }
    (p.len() == n0).then_some(PackageRef {
        pkg_id,
        manifest,
        grant,
    })
}

impl PackageRef {
    pub fn to_json(&self) -> Value {
        let g = &self.grant;
        obj(vec![
            ("pkg_id", s(&self.pkg_id)),
            ("manifest", s(&self.manifest)),
            (
                "grant",
                obj(vec![
                    ("priority", s(&g.priority)),
                    ("vm_slots", n(g.vm_slots as f64)),
                    ("vm_reserve", n(g.vm_reserve as f64)),
                    ("settings", arr(g.settings.iter().map(|x| s(x)).collect())),
                    ("tcc", arr(g.tcc.iter().map(|x| s(x)).collect())),
                    ("timers", b(g.timers)),
                    ("backup_exclude", b(g.backup_exclude)),
                    ("secrets", arr(g.secrets.iter().map(|x| s(x)).collect())),
                    ("vm_net", b(g.vm_net)),
                    ("session", b(g.session)),
                ]),
            ),
        ])
    }
}

pub(crate) fn rank(p: &str) -> Option<usize> {
    PRIORITIES.iter().position(|x| *x == p)
}

/// A secret's short name in a package: `a-z`, `0-9`, `-`, not first. The vault name is `<id>-<name>`.
pub fn secret_name_ok(app: &str, name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && vault_name_ok(&vault_name(app, name))
}

/// The vault secret that holds a package's secret `name`: `<id>-<name>` (`mes-licence`).
pub fn vault_name(app: &str, name: &str) -> String {
    format!("{app}-{name}")
}

/// A pkg identifier: reverse-DNS words, `a-zA-Z0-9`, `.`, `-`, at most 128 bytes, a dot inside.
pub fn pkg_id_ok(t: &str) -> bool {
    t.len() <= 128
        && t.contains('.')
        && t.split('.')
            .all(|w| !w.is_empty() && w.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
}

fn bool_in(v: Option<&Value>, at: &str, p: &mut Vec<String>) -> bool {
    match v {
        None => false,
        Some(x) => x.as_bool().unwrap_or_else(|| {
            p.push(format!("{at} must be true or false"));
            false
        }),
    }
}

pub(crate) fn keys_in(v: &Value, rec: &Rec, at: &str, p: &mut Vec<String>) -> bool {
    if v.as_obj().is_none() {
        p.push(format!("{at}: not an object"));
        return false;
    }
    for k in rec.unknown_keys(v) {
        p.push(format!("{at}: unknown key '{k}'"));
    }
    true
}

pub(crate) fn texts(v: Option<&Value>, at: &str, p: &mut Vec<String>) -> Vec<String> {
    match v {
        None => Vec::new(),
        Some(Value::Arr(a)) if a.iter().all(|x| x.as_str().is_some()) => a
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        Some(_) => {
            p.push(format!("{at} must be a list of strings"));
            Vec::new()
        }
    }
}

pub(crate) fn int_in(v: Option<&Value>, lo: i64, hi: i64, at: &str, p: &mut Vec<String>) -> i64 {
    match v {
        None => 0,
        Some(x) => match x.as_f64() {
            Some(f) if f.fract() == 0.0 && (lo as f64..=hi as f64).contains(&f) => f as i64,
            _ => {
                p.push(format!("{at} must be an integer from {lo} to {hi}"));
                0
            }
        },
    }
}
