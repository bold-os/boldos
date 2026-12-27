//! The `apps` verify lines, and the apps in `boldos status`.

use crate::appagent::{agent_label, agent_running, plist_path, AgentRun};
use crate::appcatalog::Catalog;
use crate::appfiles::{
    desired, installed_ids, installed_rows, installed_version, receipt, stopped_path,
};
use crate::applookup::load;
use crate::apptree::{children_with, held_stopped};
use crate::tree::Budget;
use crate::{component, pkgneeds, pkgsession, Config};
use bold_proto::catalog::{App, Component, SessionAgent};
use bold_proto::json::{self, arr, obj, s, Value};
use bold_proto::verify::Severity;
use bold_proto::{ident, VerifyLine};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// One http GET on `127.0.0.1:<port><path>`: the status code.
pub fn http_probe(port: i64, path: &str, timeout: Duration) -> Result<u16, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port as u16));
    let mut c = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    c.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    c.write_all(format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut head = [0u8; 64];
    let n = c.read(&mut head).map_err(|e| e.to_string())?;
    let line = String::from_utf8_lossy(&head[..n]);
    line.split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| "not an http answer".to_string())
}

/// The session agent's verify line: missing plist is red; the owner not logged in is `needs_login` (green); else a
/// real http (or tcp) probe.
pub fn agent_line(cfg: &Config, app: &App, sa: &SessionAgent) -> VerifyLine {
    let check = format!("session_agent.{}", app.id);
    let line = |want: &str, got: &str, ok: bool, detail: &str| VerifyLine {
        module: "apps".into(),
        check: check.clone(),
        want: want.into(),
        got: got.into(),
        ok,
        detail: detail.into(),
        ..Default::default()
    };
    if !plist_path(cfg, &app.id).is_file() {
        return line("present", "missing", false, &agent_label(&app.id));
    }
    let run = agent_running(cfg, &app.id);
    if desired(cfg, &app.id).as_deref() == Some("stopped") {
        // Stopped by request: green only when it does not run in the owner's domain (round-2 #22); a failed
        // `launchctl print` is red `unknown`, not green (review round 3, Astra #25, 2026-12-14).
        match run {
            Some(AgentRun::Running) => {
                return line(
                    "stopped",
                    "running",
                    false,
                    "stopped by request, but it still runs in the owner's session",
                )
            }
            Some(AgentRun::Unknown(why)) => return line("stopped", "unknown", false, &why),
            _ => {}
        }
        return line("stopped", "stopped", true, "stopped by request");
    }
    if matches!(run, None | Some(AgentRun::NoSession)) {
        return line(
            "up",
            "needs_login",
            true,
            "the owner is not logged in; it starts at their login",
        );
    }
    let t = Duration::from_secs(2);
    match &sa.health_http {
        Some(p) => match http_probe(sa.port, p, t) {
            Ok(code) if (200..400).contains(&code) => line("200", &code.to_string(), true, p),
            Ok(code) => line("200", &code.to_string(), false, p),
            Err(e) => line("200", "down", false, &e),
        },
        None => {
            let addr = SocketAddr::from(([127, 0, 0, 1], sa.port as u16));
            match TcpStream::connect_timeout(&addr, t) {
                Ok(_) => line("up", "up", true, &format!("tcp {}", sa.port)),
                Err(e) => line("up", "down", false, &e.to_string()),
            }
        }
    }
}

/// The request lines of an installed package app, from its receipt: one per host setting it asked for (the owner
/// applies it with `boldos setup`; v1 does not read the setting back, so the line is `asked`, never red) and one info
/// line per privacy grant a person must give in System Settings.
fn request_lines(cfg: &Config, id: &str) -> Vec<VerifyLine> {
    let Some(r) = receipt(cfg, id) else {
        return Vec::new();
    };
    let list = |k: &str| {
        r.field(k)
            .and_then(Value::as_arr)
            .cloned()
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    let decisions = crate::prefs::read(&cfg.state);
    for st in list("settings") {
        let key = st.str_of("key").unwrap_or_default();
        let module = st.str_of("module");
        let declined = module
            .as_deref()
            .is_some_and(|m| declined_by_preset(&decisions, m));
        out.push(VerifyLine {
            module: "apps".into(),
            check: format!("{id}.setting.{key}"),
            want: st.str_of("want").unwrap_or_default(),
            got: if declined { "declined" } else { "asked" }.into(),
            ok: true,
            detail: match module {
                Some(m) if declined => format!(
                    "asked by {id}; declined by the personal preset: BoldOS does not change it on your own Mac. To let module {m} apply it: boldos prefs set {}{m} on, then boldos setup",
                    crate::prefs::ALLOW_PREFIX
                ),
                Some(m) => format!("asked by {id}; module {m} applies it: boldos setup"),
                None => format!("asked by {id}; a person sets it"),
            },
            severity: Severity::Info,
            why: st.str_of("why").unwrap_or_default(),
        });
    }
    for tc in list("tcc") {
        let service = tc.str_of("service").unwrap_or_default();
        let row = tc.str_of("row").unwrap_or_default();
        out.push(VerifyLine {
            module: "apps".into(),
            check: format!("{id}.tcc.{service}"),
            want: "info".into(),
            got: "ask_user".into(),
            ok: true,
            detail: format!("System Settings > Privacy & Security: allow {service} for {row}"),
            severity: Severity::Info,
            why: tc.str_of("why").unwrap_or_default(),
        });
    }
    out
}

/// Is a setting owned by `module` declined by the preset: the `personal` preset, and a module it runs only when the
/// owner lets it (`allow.<module>` off)? Then an app's request for it is recorded and shown, never planned.
pub(crate) fn declined_by_preset(decisions: &Value, module: &str) -> bool {
    decisions.str_of("preset").as_deref() == Some(crate::prefs::PERSONAL)
        && crate::prefs::PERSONAL_OPT_IN_MODULES.contains(&module)
        && !crate::prefs::allowed(decisions, module)
}

/// Does the state `got` show the row as `want` asks? A started timer waits for its next slot between runs: `scheduled`
/// is its running state.
pub(crate) fn as_wanted(want: &str, got: &str, timer: bool) -> bool {
    got == want || (timer && want == "running" && got == "scheduled")
}

pub(crate) fn row_line(app: &App, row: &str, want: &str, children: Option<&[Value]>) -> VerifyLine {
    let mut timer = false;
    let (got, why) = match children {
        None => (
            "no_supervisor".to_string(),
            "bold-sup status did not answer".to_string(),
        ),
        Some(list) => match list.iter().find(|c| c.str_of("id").as_deref() == Some(row)) {
            Some(c) => {
                timer = c.str_of("kind").as_deref() == Some("timer");
                (
                    c.str_of("state").unwrap_or_else(|| "unknown".into()),
                    c.str_of("why").unwrap_or_default(),
                )
            }
            None => (
                "absent".to_string(),
                "not one of the supervisor's services".to_string(),
            ),
        },
    };
    VerifyLine {
        module: "apps".into(),
        check: format!("row.{row}"),
        want: want.into(),
        ok: as_wanted(want, &got, timer),
        got,
        detail: if why.is_empty() { app.id.clone() } else { why },
        ..Default::default()
    }
}

/// The component lines of an installed app, read from what is installed, not from the catalogue's pin (m6,
/// 2026-12-18: an update 0.1.68 -> 0.1.69 whose catalogue pinned a newer Mes rolled back, because `component.mes`
/// wanted the new pin and `team_id.mes` looked for the binary in the new version's dir, which no install had made;
/// so no release could bump an installed app's pin). `component.<id>`: the version the app receipt names, its
/// component receipt and its dir are there. `team_id.<id>`: the installed binary is signed by the Team ID of its own
/// receipt. A pin that differs from the installed version is the info line `<id>.upgrade` (never red, so never a
/// reason for an update's health to roll back): `boldos app upgrade <id>` moves to it.
fn component_lines(cfg: &Config, id: &str, c: &Component) -> Vec<VerifyLine> {
    let mk = |check: String, want: &str, got: &str, ok: bool, detail: &str| VerifyLine {
        module: "apps".into(),
        check,
        want: want.into(),
        got: got.into(),
        ok,
        detail: detail.into(),
        ..Default::default()
    };
    let cr = component::receipt(cfg, &c.name);
    let installed =
        installed_version(cfg, id).or_else(|| cr.as_ref().and_then(|r| r.str_of("version")));
    let Some(want) = installed.filter(|v| ident::version_ok(v)) else {
        return vec![mk(
            format!("component.{id}"),
            &c.version,
            "missing",
            false,
            "no receipt names the installed version",
        )];
    };
    let got = cr.as_ref().and_then(|r| r.str_of("version"));
    let dir = component::root(cfg).join(&c.name).join(&want);
    let ok = got.as_deref() == Some(want.as_str()) && dir.is_dir();
    let mut out = vec![mk(
        format!("component.{id}"),
        &want,
        got.as_deref().unwrap_or("missing"),
        ok,
        &dir.to_string_lossy(),
    )];
    let exe_rel = cr
        .as_ref()
        .and_then(|r| r.str_of("exe"))
        .filter(|e| ident::rel_ok(e))
        .unwrap_or_else(|| c.exe.clone());
    let team_want = cr
        .as_ref()
        .and_then(|r| r.str_of("team_id"))
        .unwrap_or_else(|| c.team_id.clone());
    let exe = dir.join(&exe_rel);
    let team = if exe.is_file() {
        component::team_of(cfg, &exe).unwrap_or_else(|| "unsigned".into())
    } else {
        "missing".into()
    };
    out.push(mk(
        format!("team_id.{id}"),
        &team_want,
        &team,
        team == team_want,
        &exe_rel,
    ));
    if c.version != want {
        out.push(VerifyLine {
            severity: Severity::Low,
            ..mk(
                format!("{id}.upgrade"),
                "info",
                &c.version,
                false,
                &format!(
                    "installed {want}, the catalogue pins {}: boldos app upgrade {id}",
                    c.version
                ),
            )
        });
    }
    out
}

/// The verify lines of one installed app: component receipt, Team ID, each row's verdict, the session agent.
pub(crate) fn lines_for(
    cfg: &Config,
    cat: &Catalog,
    id: &str,
    children: Option<&[Value]>,
) -> Vec<VerifyLine> {
    let mut out = Vec::new();
    let line = |check: String, want: &str, got: &str, ok: bool, detail: &str| VerifyLine {
        module: "apps".into(),
        check,
        want: want.into(),
        got: got.into(),
        ok,
        detail: detail.into(),
        ..Default::default()
    };
    let Some(app) = cat.app(id) else {
        out.push(line(
            format!("catalog.{id}"),
            "listed",
            "missing",
            false,
            "installed, but not in this release's catalogue",
        ));
        return out;
    };
    if let Some(c) = cat.comp(app) {
        out.extend(component_lines(cfg, id, c));
    }
    let want = match desired(cfg, id).as_deref() {
        Some("stopped") => "stopped",
        _ => "running",
    };
    let rows = installed_rows(cfg, app);
    let mut lines: Vec<VerifyLine> = rows
        .iter()
        .map(|row| row_line(app, row, want, children))
        .collect();
    // A row that does not come up can have lost its port: say who holds it.
    if want == "running" && lines.iter().any(VerifyLine::failed) {
        if let Some(why) = crate::ports::blocked(cfg, app, children) {
            for l in lines.iter_mut().filter(|l| l.failed()) {
                l.detail = format!("{why}; {}", l.detail);
            }
        }
    }
    out.extend(lines);
    out.extend(crate::sandbox::lines(cfg, cat, app, children));
    if let Some(sa) = &app.session_agent {
        out.push(agent_line(cfg, app, sa));
    }
    if app.package.is_some() {
        out.extend(request_lines(cfg, id));
        if let Some(r) = receipt(cfg, id) {
            out.extend(pkgsession::lines(cfg, id, &r));
            out.extend(pkgneeds::lines(cfg, id, &r));
        }
    }
    // The app's own user (step 3b), once its rows run in the apps tree: its data dir's owner, and each running row's
    // uid. Nothing before the move, so verify reads as it did.
    if let Some(r) = receipt(cfg, id).filter(crate::appdata::runs_as_pool) {
        out.push(crate::appdata::line(cfg, id, &r));
        out.extend(crate::appdata::user_lines(
            cfg,
            &r,
            &installed_rows(cfg, app),
            children,
        ));
    }
    out
}

/// The rows of app `id` that a person holds stopped: the supervisor's (`apptree::held_stopped`), and the session row
/// while its stopped marker is there.
pub(crate) fn held_rows(cfg: &Config, id: &str, children: &[Value]) -> Vec<String> {
    let mut held = held_stopped(children);
    held.extend(
        receipt(cfg, id)
            .and_then(|r| pkgsession::row_of(&r))
            .filter(|_| stopped_path(cfg, id).exists())
            .map(|(row, _)| row),
    );
    held
}

/// The app's red lines in words, for the health of a change that started its rows (an upgrade, a sandbox refresh). A
/// row that a person stopped passes: verify shows it red, but the change is not at fault.
pub(crate) fn red_for_change(
    cfg: &Config,
    cat: &Catalog,
    id: &str,
    children: Option<&[Value]>,
) -> Vec<String> {
    let held = held_rows(cfg, id, children.unwrap_or_default());
    // A timer job that gave up is no reason to go back: it fails with no internet too (`switch::timer_gave_up`).
    let timers = crate::switch::timer_rows(cfg);
    lines_for(cfg, cat, id, children)
        .iter()
        .filter(|l| l.failed() && !crate::switch::timer_gave_up(&timers, l))
        .filter(|l| !(l.got == "stopped" && held.iter().any(|r| l.check == format!("row.{r}"))))
        .map(|l| format!("{}: want {}, got {} ({})", l.check, l.want, l.got, l.detail))
        .collect()
}

/// Every `apps` verify line (`verify` and `verify apps`). A bad catalogue is one red line.
pub fn verify_lines(cfg: &Config) -> Vec<VerifyLine> {
    verify_lines_with(cfg, Budget::Short)
}

/// `verify_lines` with the caller's budget for the supervisor read. The update's health (`host::verify_all`) passes
/// `Budget::Long` (round-8 review, 2026-12-14): a red line there rolls a healthy candidate back, and health is not
/// on the owner's interactive path. `boldos verify` and `survive` keep the short read.
pub fn verify_lines_with(cfg: &Config, budget: Budget) -> Vec<VerifyLine> {
    let ids = installed_ids(cfg);
    if ids.is_empty() {
        return Vec::new();
    }
    let cat = match load(cfg) {
        Ok(c) => c,
        Err(p) => {
            return vec![VerifyLine {
                module: "apps".into(),
                check: "catalog".into(),
                want: "valid".into(),
                got: "invalid".into(),
                ok: false,
                detail: p.join("; ").chars().take(240).collect(),
                ..Default::default()
            }]
        }
    };
    let children = children_with(cfg, budget);
    let mut out: Vec<VerifyLine> = ids
        .iter()
        .flat_map(|id| lines_for(cfg, &cat, id, children.as_deref()))
        .collect();
    out.extend(crate::sandbox::denial_line(cfg, budget));
    out
}

/// The `apps` part of `status`: each installed app, its desired state and its session agent's state.
pub fn status_summary(cfg: &Config) -> Value {
    let cat = load(cfg).ok();
    arr(installed_ids(cfg)
        .iter()
        .map(|id| {
            let agent = cat
                .as_ref()
                .and_then(|c| c.app(id))
                .and_then(|a| Some((a, a.session_agent.as_ref()?)))
                .map(|(a, sa)| s(&agent_line(cfg, a, sa).got))
                .or_else(|| {
                    let (row, _) = pkgsession::row_of(&receipt(cfg, id)?)?;
                    Some(s(&pkgsession::row_line(cfg, id, &row).got))
                })
                .unwrap_or(Value::Null);
            obj(vec![
                ("id", s(id)),
                ("desired", json::opt_s(&desired(cfg, id))),
                ("session_agent", agent),
            ])
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::catalog;

    #[test]
    fn a_scheduled_timer_is_running_and_a_scheduled_server_is_not() {
        let app = catalog::parse_app(
            &json::parse(
                r#"{"format":1,"id":"r","name":"R","summary":"s","tier":"verified",
            "component":null,"bundled":null,"rows":[{"id":"r","run":["${bin}/x"]}]}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let kids = |kind: &str| {
            vec![json::parse(&format!(
                r#"{{"id":"r","kind":"{kind}","state":"scheduled"}}"#
            ))
            .unwrap()]
        };
        assert!(row_line(&app, "r", "running", Some(&kids("timer"))).ok);
        assert!(
            !row_line(&app, "r", "running", Some(&kids("server"))).ok,
            "negative control"
        );
        assert!(!row_line(&app, "r", "stopped", Some(&kids("timer"))).ok);
    }
}
