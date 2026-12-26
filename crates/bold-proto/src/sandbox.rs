//! The row sandbox (`docs/parts/sandbox.md`): a native supervisor row starts through `/usr/bin/sandbox-exec` with a
//! Seatbelt (SBPL) profile made from the app's catalogue entry. The uid is the wall; the profile is a fence inside it.
//!
//! One template (`TEMPLATE`) is the whole profile. Two kinds of value go in:
//! - **Paths** never enter the text. They are `-D KEY=VALUE` arguments of `sandbox-exec`, read by `(param "KEY")`, so
//!   a path with a quote, a space or a backslash cannot change a rule. Every path is a real path: Seatbelt matches the
//!   resolved path, so a rule that names `/var/...` or `/tmp/...` matches nothing (`real_path`).
//! - **Ports** are rendered into the text, as decimal numbers only (`render`): a list of ports cannot be a parameter.
//!   So is the idle-clock rule, which only an on-demand row gets.
//!
//! The run of a sandboxed row is `[SANDBOX_EXEC, "-f", <profile>, "-D", "DATA=...", ... one pair per PARAMS ..., <the
//! row's own run...>]` (`wrap`); `split` reads that shape back and refuses any other. A command probe of the row
//! (`ready.cmd`, `health.cmd`) is wrapped the same way, with the same profile. Pure: no file is read here.
//!
//! The catalogue key `sandbox` (`Policy`) is the only way to change a profile, and only the signed catalogue has it:
//! `connect` names other apps whose ports the rows may reach on this Mac, `any_local_port` opens every local port (with
//! its reason), `gpu` opens the user's Metal shader cache (with its reason), `off` starts a row without a profile (with its reason), and `vm_launcher` names a row that starts a VM
//! through `boldos vm run` (with the exact payload command it must run). An app's own manifest cannot ask for any.

use crate::json::{arr, obj, s, Value};
use crate::rec::{opt, Rec, Ty};

/// The program every sandboxed row starts through. It ships with macOS; CI fails when it stops working.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
/// The template's version, in its second line. A profile whose version is another is `stale`, not tampered.
pub const VERSION: u32 = 2;
/// The parameters every profile reads, in the order `wrap` passes them. The set is fixed for a template version: a
/// row's run carries them, so a new parameter needs the fragments written again (an app upgrade does).
pub const PARAMS: [&str; 6] = [
    "DATA",
    "STATE",
    "SUP_ROOT",
    "ROOT_DATA",
    "SLOTS",
    "LAST_USED",
];
/// The file name of a row's profile in the profile dir: `<row id>.sb`.
pub const EXT: &str = ".sb";
/// A row's own temp and cache dirs, under its app's data dir: `<DATA>/.boldos/tmp/<row>` (`TMPDIR`) and
/// `<DATA>/.boldos/cache/<row>` (`XDG_CACHE_HOME`). The profile opens no shared temp dir.
pub const PRIVATE_DIR: &str = ".boldos";

/// The profile. `@IDLE@` becomes the idle-clock rules, `@OUTBOUND@` and `@BIND@` port rules (`render`); every path is
/// a `(param ...)`.
///
/// Measured on macOS 27 (`docs/parts/sandbox.md`, "Measured"): the last rule that matches decides; `subpath` is by
/// path component and covers the dir itself; a symlink is checked at its target; `localhost` in a network filter is
/// every address of this Mac, not only loopback; a filtered `(deny network-bind (local ip "*:*"))` followed by a port
/// allow gave different answers for different ports, so the bind rule is the unfiltered deny and then the allows;
/// `(deny signal (target others))` does not stop a signal to another process, so the signal rule is the unfiltered
/// deny and then `self` and `children`.
pub const TEMPLATE: &str = r#"(version 1)
;; boldos-sandbox 2
;; The fence of one BoldOS supervisor row (docs/parts/sandbox.md). helperd writes this file at the app's install,
;; upgrade and sandbox refresh: do not edit it. The uid is the wall; this profile is a fence inside it.
;; Every path is a -D parameter and a real path (/private/var, never /var). The last rule that matches decides.
(allow default)

;; Reads: no owner home and none of BoldOS's state, logs or secrets. The app's own data dir stays readable, and so
;; does the supervisor's root itself (the working dir of a row that names none), but not what is in it.
(deny file-read* (subpath "/Users") (subpath (param "STATE")) (subpath (param "SUP_ROOT")) (subpath (param "ROOT_DATA")))
(allow file-read* (literal (param "SUP_ROOT")) (subpath (param "DATA")))

;; Writes: the app's data dir (the row's own temp and cache dirs are in it), the VM slot dir, a few devices. No
;; shared temp dir: every row of every app is the same uid, so a shared dir would be shared with them.
(deny file-write* (subpath "/"))
(allow file-write* (subpath (param "DATA")) (subpath (param "SLOTS"))
  (literal "/dev/null") (literal "/dev/zero") (literal "/dev/tty") (literal "/dev/dtracehelper") (subpath "/dev/fd"))@GPU@
@IDLE@

;; Signals and process info: the row itself and its own children only (not the supervisor, not another row).
(deny signal)
(allow signal (target self))
(allow signal (target children))
(deny process-info*)
(allow process-info* (target self))
(allow process-info* (target children))

;; Unix sockets: none in BoldOS's state (the supervisor's control socket, the fd holder); the app's own stay open.
(deny network-outbound (subpath (param "STATE")) (subpath (param "SUP_ROOT")) (subpath (param "ROOT_DATA")))
(allow network-outbound (subpath (param "DATA")))

;; This Mac's own addresses ("localhost" in a network filter is loopback and every other address of the Mac): only
;; the ports below. Other hosts stay open: a filter names only "*" or "localhost", never a host.
(deny network-outbound (remote ip "localhost:*"))
@OUTBOUND@

;; Listening: TCP only on the ports below. UDP (QUIC, iroh) and unix sockets in the app's data dir stay open.
(deny network-bind)
(allow network-bind (local udp "*:*"))
(allow network-bind (subpath (param "DATA")))
@BIND@
"#;

/// The idle clock of an on-demand row: the supervisor makes the file, and the row may read it and change its data and
/// times, never remove, rename or replace it (measured: `file-write-data` and `file-write-times` refuse an unlink, a
/// symlink in its place and a rename onto it). `utimes` works, with explicit times and with none (now); `/usr/bin/touch`
/// is denied, also `touch -m` (`docs/parts/sandbox.md`, "Measured"). The supervisor sets the clock itself, out of the
/// profile.
const IDLE: &str = r#";; The idle clock (an on-demand row): its data and times only, never an unlink, a link or a rename.
(allow file-read* (literal (param "LAST_USED")))
(allow file-write-data file-write-times (literal (param "LAST_USED")))"#;

/// The Metal shader cache of the row's own user, for an app whose catalogue entry has `gpu`. macOS makes the dir
/// (`<DARWIN_USER_CACHE_DIR>/com.apple.metal`) and no environment variable moves it. With no cache every start compiles
/// the shaders again: 12 s on an M5 Pro, and in a VM Ollama gave up its GPU search after 30 s and used the CPU (measured
/// 2026-12-26, `docs/parts/sandbox.md`). A fixed pattern, no value from outside: the dir above it is the user's own (0700), so the
/// uid decides whose cache it is. It adds no line to the profile of an app without the key: that text stays the same.
const GPU: &str = r#"
;; The GPU: this user's own Metal shader cache.
(allow file-write* (regex #"^/private/var/folders/[^/]+/[^/]+/C/com\.apple\.metal(/|$)"))"#;

/// The ports of one row's profile: the TCP ports it may listen on, and the ports of this Mac it may connect to (its
/// own and those of the apps its catalogue entry names). `any`: every port, for both (the catalogue's
/// `any_local_port`). `gpu`: the Metal shader cache too (the catalogue's `gpu`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Net {
    pub bind: Vec<u16>,
    pub connect: Vec<u16>,
    pub any: bool,
    pub gpu: bool,
}

fn rule(head: &str, filter: &str, ports: &[u16], all: bool) -> String {
    let mut ps: Vec<u16> = ports.to_vec();
    ps.sort_unstable();
    ps.dedup();
    let addr = |host: &str, p: &str| format!("\"{host}:{p}\"");
    let host = if filter.starts_with("remote") {
        "localhost"
    } else {
        "*"
    };
    if all {
        return format!("({head} ({filter} {}))", addr(host, "*"));
    }
    if ps.is_empty() {
        return ";; none".to_string();
    }
    let list: Vec<String> = ps.iter().map(|p| addr(host, &p.to_string())).collect();
    format!("({head} ({filter} {}))", list.join(" "))
}

/// The profile text for `net`, with the idle-clock rules when `idle_clock` (an on-demand row). The same input gives
/// the same bytes, so verify can compare a file with it.
pub fn render(net: &Net, idle_clock: bool) -> String {
    TEMPLATE
        .replace("@GPU@", if net.gpu { GPU } else { "" })
        .replace("@IDLE@", if idle_clock { IDLE } else { ";; no idle clock" })
        .replace(
            "@OUTBOUND@",
            &rule("allow network-outbound", "remote ip", &net.connect, net.any),
        )
        .replace(
            "@BIND@",
            &rule("allow network-bind", "local tcp", &net.bind, net.any),
        )
}

/// The template version a profile's text names (its second line), or None when it names none.
pub fn version_of(text: &str) -> Option<u32> {
    text.lines()
        .nth(1)?
        .strip_prefix(";; boldos-sandbox ")?
        .trim()
        .parse()
        .ok()
}

/// The real path of an absolute path, for a profile: `/var`, `/tmp` and `/etc` are links to `/private/...`, and
/// Seatbelt matches the resolved path (measured: a rule that names `/tmp/x` matches nothing). No trailing `/`.
pub fn real_path(p: &str) -> String {
    let trimmed = if p.len() > 1 {
        p.trim_end_matches('/')
    } else {
        p
    };
    for link in ["/var", "/tmp", "/etc"] {
        if trimmed == link || trimmed.starts_with(&format!("{link}/")) {
            return format!("/private{trimmed}");
        }
    }
    trimmed.to_string()
}

/// A parameter value: an absolute real path with no `.` or `..` part, no empty part, and no control character.
pub fn param_ok(v: &str) -> bool {
    v.starts_with('/')
        && v.len() > 1
        && !v.chars().any(char::is_control)
        && v[1..]
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && real_path(v) == v
}

/// The run of a sandboxed row: `sandbox-exec -f <profile>`, one `-D KEY=VALUE` per `PARAMS` (in that order), then
/// `run`. Err when a parameter is missing, out of order or not `param_ok`, or the profile path is not plain.
pub fn wrap(
    profile: &str,
    params: &[(&str, String)],
    run: &[String],
) -> Result<Vec<String>, String> {
    if !param_ok(profile) || !profile.ends_with(EXT) {
        return Err(format!(
            "the profile path '{profile}' is not a plain real path ending {EXT}"
        ));
    }
    if params.len() != PARAMS.len() || params.iter().zip(PARAMS).any(|((k, _), want)| *k != want) {
        return Err(format!(
            "the sandbox parameters must be {} in that order",
            PARAMS.join(", ")
        ));
    }
    if let Some((k, v)) = params.iter().find(|(_, v)| !param_ok(v)) {
        return Err(format!(
            "sandbox parameter {k}: '{v}' is not a plain real path"
        ));
    }
    if run.is_empty() {
        return Err("the row has no run".to_string());
    }
    program_ok(&run[0])?;
    let mut out = vec![
        SANDBOX_EXEC.to_string(),
        "-f".to_string(),
        profile.to_string(),
    ];
    for (k, v) in params {
        out.push("-D".to_string());
        out.push(format!("{k}={v}"));
    }
    out.extend(run.iter().cloned());
    Ok(out)
}

/// The program of a sandboxed run, as `sandbox-exec` reads it: an absolute path. A word that starts with `-` would be
/// read as an option of `sandbox-exec` (a second `-f`, `-p`, `-D`), not as the program.
pub fn program_ok(p: &str) -> Result<(), String> {
    if p.starts_with('-') {
        return Err(format!(
            "the program '{p}' starts with '-': sandbox-exec would read it as an option"
        ));
    }
    if !p.starts_with('/') || p.chars().any(char::is_control) {
        return Err(format!("the program '{p}' is not an absolute path"));
    }
    Ok(())
}

/// A sandboxed run, read back: the profile path, the parameters, and the row's own run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wrapped<'a> {
    pub profile: &'a str,
    pub params: Vec<(&'a str, &'a str)>,
    pub run: &'a [String],
}

/// `Some(Ok(..))`: `run` is the exact shape `wrap` makes. `Some(Err(why))`: it starts with `sandbox-exec` but is
/// another shape (refused: the merge and verify treat it as a bad row). None: it does not start with `sandbox-exec`.
pub fn split(run: &[String]) -> Option<Result<Wrapped<'_>, String>> {
    if run.first().map(String::as_str) != Some(SANDBOX_EXEC) {
        return None;
    }
    let fixed = 3 + 2 * PARAMS.len();
    let shape = || -> Result<Wrapped<'_>, String> {
        if run.len() <= fixed || run[1] != "-f" {
            return Err(format!(
                "a sandboxed run is {SANDBOX_EXEC} -f <profile> {} <program> ...",
                PARAMS.map(|k| format!("-D {k}=<path>")).join(" ")
            ));
        }
        let profile = run[2].as_str();
        if !param_ok(profile) || !profile.ends_with(EXT) {
            return Err(format!(
                "the profile path '{profile}' is not a plain real path ending {EXT}"
            ));
        }
        let mut params = Vec::new();
        for (i, want) in PARAMS.iter().enumerate() {
            let flag = &run[3 + 2 * i];
            let kv = &run[4 + 2 * i];
            let (k, v) = kv.split_once('=').unwrap_or(("", ""));
            if flag != "-D" || k != *want || !param_ok(v) {
                return Err(format!(
                    "sandbox parameter {} must be -D {want}=<a plain real path>",
                    i + 1
                ));
            }
            params.push((k, v));
        }
        program_ok(&run[fixed])?;
        Ok(Wrapped {
            profile,
            params,
            run: &run[fixed..],
        })
    };
    Some(shape())
}

/// The row's own run: the part after the wrapper when `run` is sandboxed, else `run` itself. A malformed wrapper
/// gives an empty slice, so no caller mistakes `sandbox-exec` for the program.
pub fn program(run: &[String]) -> &[String] {
    match split(run) {
        None => run,
        Some(Ok(w)) => w.run,
        Some(Err(_)) => &[],
    }
}

/// A digest of a run (its words, in order): `bold-sup` records it with the pid of each start, and verify compares it
/// with the run in the registry, so a process started from an older run (before its profile) is seen.
pub fn run_digest(run: &[String]) -> String {
    let mut h = crate::sha256::Sha256::default();
    for w in run {
        h.update(w.as_bytes());
        h.update(&[0]);
    }
    crate::sha256::hex(&h.finish()[..12])
}

/// A digest of a profile's bytes, in the form of `run_digest`: `bold-sup` records it at each start, and verify compares
/// it with the profile on disk, so a process that runs an older profile (a refresh that changed only the text) is seen.
pub fn file_digest(bytes: &[u8]) -> String {
    let mut h = crate::sha256::Sha256::default();
    h.update(bytes);
    crate::sha256::hex(&h.finish()[..12])
}

/// The catalogue's `sandbox` key of an app (`docs/schemas/app.json`). The default is a profile for every native row,
/// with only the app's own ports open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Other catalogue apps whose ports the rows may connect to on this Mac (a local model server).
    pub connect: Vec<String>,
    /// Every port of this Mac, to listen on and to connect to, with the reason (Ollama runs each model in a runner
    /// process on a free loopback port and talks to it over HTTP).
    pub any_local_port: Option<String>,
    /// The rows use the GPU, with the reason: they may write their own user's Metal shader cache.
    pub gpu: Option<String>,
    /// Rows that start with no profile, each with its reason (a binary that sandboxes itself: a second profile cannot
    /// be applied inside a first one).
    pub off: Vec<(String, String)>,
    /// Rows that start a macOS VM through `boldos vm run`, each with the exact command it must run after `--`: the
    /// payload tool (a plain path relative to the package's payload), then its arguments, word for word. Such a row
    /// starts with no profile, because the VM framework does not run in one. The launcher and the tool are host
    /// processes with only the uid as their wall, and the tool's arguments decide what it does on the host (a shared
    /// host dir, a command run on the host), so the catalogue pins every word. helperd checks the rest at install
    /// (`<bin>/boldos`, a VM grant, the options of `vm run`).
    pub vm_launcher: Vec<(String, Vec<String>)>,
}

fn reason_ok(t: &str) -> bool {
    !t.trim().is_empty() && t.len() <= 200 && !t.chars().any(char::is_control)
}

impl Policy {
    /// The reason a row starts without a profile, or None: it starts with one.
    pub fn off_reason(&self, row: &str) -> Option<&str> {
        self.off
            .iter()
            .find(|(r, _)| r == row)
            .map(|(_, why)| why.as_str())
    }

    /// The command of a VM launcher row (the payload tool, then its arguments), or None: the row is not one.
    pub fn vm_command(&self, row: &str) -> Option<&[String]> {
        self.vm_launcher
            .iter()
            .find(|(r, _)| r == row)
            .map(|(_, c)| c.as_slice())
    }

    pub fn is_default(&self) -> bool {
        self == &Policy::default()
    }

    pub fn to_json(&self) -> Value {
        let mut o = obj(vec![]);
        if !self.connect.is_empty() {
            o.set("connect", arr(self.connect.iter().map(|x| s(x)).collect()));
        }
        if let Some(w) = &self.any_local_port {
            o.set("any_local_port", s(w));
        }
        if let Some(w) = &self.gpu {
            o.set("gpu", s(w));
        }
        if !self.off.is_empty() {
            o.set(
                "off",
                Value::Obj(self.off.iter().map(|(r, w)| (r.clone(), s(w))).collect()),
            );
        }
        if !self.vm_launcher.is_empty() {
            // One word: the tool's path alone; more: the tool and its arguments.
            let cmd = |c: &[String]| match c {
                [one] => s(one),
                many => arr(many.iter().map(|w| s(w)).collect()),
            };
            o.set(
                "vm_launcher",
                Value::Obj(
                    self.vm_launcher
                        .iter()
                        .map(|(r, c)| (r.clone(), cmd(c)))
                        .collect(),
                ),
            );
        }
        o
    }
}

/// A `vm_launcher` value: the payload tool (a plain relative path), alone or as the first word of a list whose other
/// words are its arguments (each one line of 1 to 200 bytes, no placeholder: the catalogue pins the literal words).
fn vm_command_of(v: &Value) -> Result<Vec<String>, String> {
    let words: Vec<String> = match v {
        Value::Str(t) => vec![t.clone()],
        Value::Arr(a) if !a.is_empty() => a
            .iter()
            .map(|w| w.as_str().map(String::from))
            .collect::<Option<_>>()
            .ok_or("every word of the command must be a string")?,
        _ => return Err("the value must be the payload tool, or [tool, arguments...]".into()),
    };
    if !crate::ident::rel_ok(&words[0]) {
        return Err("the payload tool must be a plain relative path".into());
    }
    if let Some(w) = words[1..]
        .iter()
        .find(|w| !reason_ok(w) || w.contains("${"))
    {
        return Err(format!(
            "the argument '{w}' must be one line of 1 to 200 bytes, with no placeholder"
        ));
    }
    Ok(words)
}

/// Is `row` a row id of `app`: `<app>` or `<app>-<name>`?
fn row_of_app(app: &str, row: &str) -> bool {
    crate::ident::id_ok(row)
        && (row == app || row.strip_prefix(app).is_some_and(|r| r.starts_with('-')))
}

pub(crate) static SANDBOX: Rec = Rec {
    name: "app-sandbox",
    title: "What the catalogue opens in an app's row profiles (only the signed catalogue can)",
    open: false,
    fields: &[
        opt("connect", Ty::StrArray, "Other catalogue apps whose ports the rows may connect to on this Mac (a local model server)."),
        opt("any_local_port", Ty::Str, "Its reason, one line: the rows may listen on and connect to every port of this Mac (a server that starts helpers on free loopback ports)."),
        opt("gpu", Ty::Str, "Its reason, one line: the rows use the GPU, so they may write their own user's Metal shader cache (com.apple.metal)."),
        opt("off", Ty::Map, "Row id -> its reason, one line: the row starts with no profile (a binary that sandboxes itself; a second profile cannot be applied inside one)."),
        opt("vm_launcher", Ty::Map, "Row id -> the exact command it runs after boldos vm run ... --: the payload tool (a path relative to the package payload), or [tool, arguments...] with every argument literal. The row starts a macOS VM with no profile; the launcher and the tool are host processes, so the catalogue pins every word. Only a package app with VM slots in its grant; helperd checks the row's run at install."),
    ],
};

/// Parse an app's `sandbox` key. `app` is the app id: each `off` and `vm_launcher` row is `<app>` or `<app>-<name>`,
/// no row is both, and no app names itself in `connect`. A repeated key, at the top or among the rows, is refused:
/// the JSON reader keeps both, and a signed policy must say one thing. Each problem goes to `p`, with the app id.
/// Whether a `connect` app is in the catalogue is checked with the whole catalogue (`catalog::parse_catalog`).
pub fn parse_policy(app: &str, v: &Value, p: &mut Vec<String>) -> Policy {
    let at = format!("{app}: sandbox");
    let mut out = Policy::default();
    let Some(kv) = v.as_obj() else {
        p.push(format!("{at}: not an object"));
        return out;
    };
    let mut seen: Vec<&str> = Vec::new();
    for (k, x) in kv {
        if seen.contains(&k.as_str()) {
            p.push(format!("{at}: the key '{k}' is given twice"));
            continue;
        }
        seen.push(k.as_str());
        match k.as_str() {
            "connect" => match x.as_arr() {
                Some(a)
                    if a.iter()
                        .all(|i| i.as_str().is_some_and(crate::ident::id_ok)) =>
                {
                    for i in a.iter().filter_map(Value::as_str) {
                        if i == app {
                            p.push(format!("{at}: connect names the app itself"));
                        } else if out.connect.iter().any(|c| c == i) {
                            p.push(format!("{at}: connect names '{i}' twice"));
                        } else {
                            out.connect.push(i.to_string());
                        }
                    }
                }
                _ => p.push(format!("{at}: connect must be a list of app ids")),
            },
            "any_local_port" => match x.as_str() {
                Some(t) if reason_ok(t) => out.any_local_port = Some(t.to_string()),
                _ => p.push(format!(
                    "{at}: any_local_port must be its reason, one line of 1 to 200 bytes"
                )),
            },
            "gpu" => match x.as_str() {
                Some(t) if reason_ok(t) => out.gpu = Some(t.to_string()),
                _ => p.push(format!(
                    "{at}: gpu must be its reason, one line of 1 to 200 bytes"
                )),
            },
            "off" | "vm_launcher" => {
                let vm = k == "vm_launcher";
                let what = if vm {
                    "row id -> payload tool, or [tool, arguments...]"
                } else {
                    "row id -> reason"
                };
                match x.as_obj() {
                    Some(rows) if !rows.is_empty() => {
                        let mut got: Vec<(String, Vec<String>)> = Vec::new();
                        for (row, val) in rows {
                            let val = if vm {
                                vm_command_of(val)
                            } else {
                                val.as_str()
                                    .filter(|t| reason_ok(t))
                                    .map(|t| vec![t.to_string()])
                                    .ok_or_else(|| {
                                        "the reason must be one line of 1 to 200 bytes".to_string()
                                    })
                            };
                            if !row_of_app(app, row) {
                                p.push(format!(
                                    "{at}: {k}: '{row}' is not a row id of the app ('{app}' or '{app}-<name>')"
                                ));
                            } else if got.iter().any(|(r, _)| r == row) {
                                p.push(format!("{at}: {k}: the row '{row}' is given twice"));
                            } else {
                                match val {
                                    Ok(v) => got.push((row.clone(), v)),
                                    Err(why) => p.push(format!("{at}: {k}: {row}: {why}")),
                                }
                            }
                        }
                        if vm {
                            out.vm_launcher = got;
                        } else {
                            out.off = got
                                .into_iter()
                                .map(|(r, mut v)| (r, v.pop().unwrap_or_default()))
                                .collect();
                        }
                    }
                    _ => p.push(format!("{at}: {k} must be an object of {what}")),
                }
            }
            other => p.push(format!("{at}: unknown key '{other}'")),
        }
    }
    for (row, _) in &out.vm_launcher {
        if out.off_reason(row).is_some() {
            p.push(format!(
                "{at}: the row '{row}' is in both off and vm_launcher"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn params() -> Vec<(&'static str, String)> {
        vec![
            (
                "DATA",
                "/Library/Application Support/BoldOS/data/apps/ollama".into(),
            ),
            ("STATE", "/Library/Application Support/BoldOS".into()),
            ("SUP_ROOT", "/private/var/boldos".into()),
            ("ROOT_DATA", "/private/var/boldos-root".into()),
            ("SLOTS", "/private/var/run/boldos/slots".into()),
            (
                "LAST_USED",
                "/private/var/boldos/sup/sup/svc/ollama.last-used".into(),
            ),
        ]
    }

    #[test]
    fn the_profile_names_ports_as_numbers_and_paths_only_as_params() {
        let t = render(
            &Net {
                bind: vec![11434],
                connect: vec![11434, 8027, 11434],
                any: false,
                gpu: false,
            },
            false,
        );
        assert!(t.starts_with("(version 1)\n"), "{t}");
        assert_eq!(t.lines().nth(1), Some(";; boldos-sandbox 2"));
        assert_eq!(version_of(&t), Some(VERSION));
        assert!(
            t.contains(
                r#"(allow network-outbound (remote ip "localhost:8027" "localhost:11434"))"#
            ),
            "{t}"
        );
        assert!(
            t.contains(r#"(allow network-bind (local tcp "*:11434"))"#),
            "{t}"
        );
        assert!(!t.contains('@'), "every marker is replaced");
        // Paths: only the fixed system ones are literal; each BoldOS path is a parameter the template reads. The idle
        // clock is read only by an on-demand row's profile, and only its data and times may change.
        for k in PARAMS.iter().filter(|k| **k != "LAST_USED") {
            assert!(t.contains(&format!("(param \"{k}\")")), "{k} is read");
        }
        assert!(
            !t.contains("LAST_USED") && !t.contains("/private/var/folders"),
            "{t}"
        );
        let idle = render(&Net::default(), true);
        assert!(idle
            .contains(r#"(allow file-write-data file-write-times (literal (param "LAST_USED")))"#));
        assert!(!idle.contains(r#"(allow file-write* (literal (param "LAST_USED")))"#));
        assert!(t.contains(
            "(deny signal)\n(allow signal (target self))\n(allow signal (target children))"
        ));
        let any = render(
            &Net {
                bind: vec![],
                connect: vec![],
                any: true,
                gpu: false,
            },
            false,
        );
        // The GPU rule is one app's: it comes after the write deny, and the other apps' text does not change.
        let gpu = render(
            &Net {
                gpu: true,
                ..Net::default()
            },
            false,
        );
        assert_eq!(gpu.replace(GPU, ""), render(&Net::default(), false));
        assert!(gpu.find(GPU).unwrap() > gpu.find("(deny file-write* (subpath \"/\"))").unwrap());
        assert!(any.contains(r#"(allow network-outbound (remote ip "localhost:*"))"#));
        assert!(any.contains(r#"(allow network-bind (local tcp "*:*"))"#));
        let none = render(&Net::default(), false);
        assert!(!none.contains("localhost:1") && none.contains(";; none"));
        assert_eq!(
            render(&Net::default(), false),
            none,
            "the same input gives the same bytes"
        );
    }

    #[test]
    fn a_run_is_wrapped_and_read_back_exactly() {
        let run = vec![
            "/Library/BoldOS/components/ollama/1/ollama".to_string(),
            "serve".into(),
        ];
        let prof = "/Library/Application Support/BoldOS/sandbox/ollama.sb";
        let w = wrap(prof, &params(), &run).unwrap();
        assert_eq!(w[0], SANDBOX_EXEC);
        assert_eq!(&w[1..3], ["-f", prof]);
        assert_eq!(
            w[3..5],
            ["-D".to_string(), format!("DATA={}", params()[0].1)]
        );
        let back = split(&w).unwrap().unwrap();
        assert_eq!(back.profile, prof);
        assert_eq!(back.run, run.as_slice());
        assert_eq!(back.params.len(), PARAMS.len());
        assert_eq!(program(&w), run.as_slice());
        assert_eq!(
            program(&run),
            run.as_slice(),
            "an unwrapped run is its own program"
        );
        assert!(split(&run).is_none());
    }

    #[test]
    fn a_bad_wrapper_is_refused_and_has_no_program() {
        let run = vec!["/Library/BoldOS/bin/x".to_string()];
        let prof = "/Library/Application Support/BoldOS/sandbox/x.sb";
        let good = wrap(prof, &params(), &run).unwrap();
        let mut bads: Vec<Vec<String>> = Vec::new();
        bads.push(good[..good.len() - 1].to_vec()); // no program
        let mut b = good.clone();
        b[1] = "-p".into(); // an inline profile
        bads.push(b);
        let mut b = good.clone();
        b[4] = "DATA=/var/x".into(); // a link name, not a real path
        bads.push(b);
        let mut b = good.clone();
        b.swap(4, 6); // out of order
        bads.push(b);
        let mut b = good.clone();
        b[2] = "/Library/x/../y.sb".into();
        bads.push(b);
        for bad in bads {
            assert!(matches!(split(&bad), Some(Err(_))), "{bad:?}");
            assert!(program(&bad).is_empty(), "{bad:?}");
        }
        assert!(
            wrap(prof, &params()[1..], &run).is_err(),
            "a missing parameter"
        );
        let mut p = params();
        p[0].1 = "relative/dir".into();
        assert!(wrap(prof, &p, &run).is_err());
        assert!(wrap("/x/y.txt", &params(), &run).is_err());
        // A program that starts with '-' would be an option of sandbox-exec; a relative one is not a path.
        for prog in ["-p", "--", "bin/x"] {
            assert!(
                wrap(prof, &params(), &[prog.to_string()]).is_err(),
                "{prog}"
            );
            let mut b = good.clone();
            *b.last_mut().unwrap() = prog.to_string();
            assert!(matches!(split(&b), Some(Err(_))), "{prog}");
        }
    }

    #[test]
    fn a_run_digest_names_the_words_in_order() {
        let a = vec!["/x".to_string(), "a b".into()];
        let b = vec!["/x".to_string(), "a".into(), "b".into()];
        assert_eq!(run_digest(&a), run_digest(&a.clone()));
        assert_ne!(
            run_digest(&a),
            run_digest(&b),
            "a word boundary is part of the run"
        );
        assert_eq!(run_digest(&a).len(), 24);
    }

    #[test]
    fn real_paths_follow_the_system_links() {
        assert_eq!(real_path("/var/boldos"), "/private/var/boldos");
        assert_eq!(real_path("/tmp/x/"), "/private/tmp/x");
        assert_eq!(real_path("/etc"), "/private/etc");
        assert_eq!(real_path("/variable/x"), "/variable/x");
        assert_eq!(
            real_path("/Library/Application Support/BoldOS"),
            "/Library/Application Support/BoldOS"
        );
        assert!(param_ok(
            "/Library/Application Support/BoldOS/data/apps/q'uote"
        ));
        assert!(
            !param_ok("/var/boldos")
                && !param_ok("/a//b")
                && !param_ok("/a/./b")
                && !param_ok("/a\nb")
        );
    }

    #[test]
    fn the_policy_is_strict() {
        let mut p = Vec::new();
        let v = json::parse(r#"{"connect":["ollama"],"any_local_port":"a runner on a free port","gpu":"a model","off":{"x-tool":"it sandboxes itself"},"vm_launcher":{"x-vm":"bin/x-vm-row"}}"#).unwrap();
        let pol = parse_policy("x", &v, &mut p);
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(pol.gpu.as_deref(), Some("a model"));
        assert_eq!(pol.off_reason("x-tool"), Some("it sandboxes itself"));
        assert_eq!(pol.off_reason("x"), None);
        assert_eq!(
            pol.vm_command("x-vm"),
            Some(&["bin/x-vm-row".to_string()][..])
        );
        assert_eq!(pol.vm_command("x-tool"), None);
        let mut back = Vec::new();
        assert_eq!(parse_policy("x", &pol.to_json(), &mut back), pol);
        // The tool with its arguments, word for word; and back.
        let v =
            json::parse(r#"{"vm_launcher":{"x-vm":["bin/tart","run","--no-graphics","cell"]}}"#)
                .unwrap();
        let pol = parse_policy("x", &v, &mut p);
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(pol.vm_command("x-vm").map(<[String]>::len), Some(4));
        assert_eq!(parse_policy("x", &pol.to_json(), &mut back), pol);
        for bad in [
            r#"{"connect":["x"]}"#,
            r#"{"connect":"ollama"}"#,
            r#"{"any_local_port":""}"#,
            r#"{"gpu":""}"#,
            r#"{"gpu":true}"#,
            r#"{"off":{"y-tool":"why"}}"#,
            r#"{"off":{"x":""}}"#,
            r#"{"off":{}}"#,
            r#"{"profile":"(allow default)"}"#,
            // A repeated key or row: the JSON reader keeps both, so the policy would say two things.
            r#"{"any_local_port":"a","any_local_port":"b"}"#,
            r#"{"connect":["ollama"],"connect":["other"]}"#,
            r#"{"off":{"x-a":"one","x-a":"two"}}"#,
            r#"{"off":{"x-a":"one"},"off":{"x-b":"two"}}"#,
            r#"{"vm_launcher":{"x-vm":"/abs/tool"}}"#,
            r#"{"vm_launcher":{"x-vm":"../tool"}}"#,
            r#"{"vm_launcher":{"y-vm":"bin/t"}}"#,
            r#"{"vm_launcher":{"x-vm":"bin/t","x-vm":"bin/u"}}"#,
            r#"{"vm_launcher":{"x-vm":"bin/t"},"off":{"x-vm":"why"}}"#,
            r#"{"vm_launcher":{"x-vm":[]}}"#,
            r#"{"vm_launcher":{"x-vm":["bin/t",1]}}"#,
            r#"{"vm_launcher":{"x-vm":["bin/t","--dir=${data}"]}}"#,
            r#"{"vm_launcher":{"x-vm":["/abs/t","run"]}}"#,
        ] {
            let mut p = Vec::new();
            parse_policy("x", &json::parse(bad).unwrap(), &mut p);
            assert!(!p.is_empty(), "{bad}");
        }
    }
}
