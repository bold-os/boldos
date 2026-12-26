//! `boldos package check <boldos.json> --app <app.json> [--json]`: check a vendor's package manifest against a
//! catalogue app, with the same parser helperd uses (`bold_proto::package`). A local command for vendors and their
//! builds: it reads two files as the caller and changes nothing. Exit 0 when the manifest is accepted, 2 when it is
//! refused (each problem on one line), 64 on a usage error.

use bold_proto::json::{self, arr, b, n, obj, s};
use bold_proto::{catalog, package, ExitCode};
use std::io::Write;

const USAGE: &str = "usage: boldos package check <boldos.json> --app <app.json> [--json]";

fn read(path: &str, what: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read the {what} {path}: {e}"))
}

pub fn cmd(words: &[String], json_mode: bool, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let usage = |err: &mut dyn Write, m: &str| {
        let _ = writeln!(err, "boldos: {m}\n{USAGE}");
        ExitCode::Usage.code()
    };
    if words.first().map(String::as_str) != Some("check") {
        return usage(err, "package takes check");
    }
    let (mut manifest, mut app) = (None, None);
    let mut it = words[1..].iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--app" => match it.next() {
                Some(p) => app = Some(p.clone()),
                None => return usage(err, "--app needs the catalogue app.json"),
            },
            x if x.starts_with('-') => return usage(err, &format!("unknown option '{x}'")),
            x if manifest.is_none() => manifest = Some(x.to_string()),
            _ => return usage(err, "too many arguments"),
        }
    }
    let (Some(manifest), Some(app)) = (manifest, app) else {
        return usage(err, "give the manifest and --app");
    };
    let problems = match check(&manifest, &app) {
        Ok(m) => {
            if json_mode {
                let doc = obj(vec![("ok", b(true)), ("manifest", m.to_json())]);
                let _ = writeln!(out, "{}", json::to_string(&doc));
            } else {
                // The session row (needs.session aqua) is the owner's LaunchAgent, not a bold-sup row: named apart.
                let session = m
                    .rows
                    .iter()
                    .find(|r| bold_proto::package::is_session(r))
                    .and_then(|r| r.str_of("id"))
                    .map_or(String::new(), |id| {
                        format!(
                            ", session row {id} in the owner's session with data {}",
                            m.needs.session_data.join(",")
                        )
                    });
                let _ = writeln!(
                    out,
                    "ok: {} {} ({} rows, priority {}, {} VM slot(s), {} reserved, {} setting(s){session})",
                    m.id,
                    m.version,
                    m.rows.len(),
                    m.priority,
                    m.needs.vms,
                    m.needs.vm_reserve,
                    m.settings.len()
                );
            }
            return 0;
        }
        Err(p) => p,
    };
    if json_mode {
        let doc = obj(vec![
            ("ok", b(false)),
            ("problems", arr(problems.iter().map(|p| s(p)).collect())),
            ("count", n(problems.len() as f64)),
        ]);
        let _ = writeln!(out, "{}", json::to_string(&doc));
    } else {
        for p in &problems {
            let _ = writeln!(out, "refused: {p}");
        }
    }
    ExitCode::VerifyFailed.code()
}

fn check(manifest: &str, app: &str) -> Result<package::Manifest, Vec<String>> {
    let app_text = read(app, "app").map_err(|e| vec![e])?;
    let app_v = json::parse(&app_text).map_err(|e| vec![format!("{app}: not JSON: {e}")])?;
    let app = catalog::parse_app(&app_v)?;
    let text = read(manifest, "manifest").map_err(|e| vec![e])?;
    package::parse_manifest(&text, &app)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(words: &[&str]) -> (i32, String) {
        let w: Vec<String> = words.iter().map(|x| x.to_string()).collect();
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let code = cmd(&w, false, &mut o, &mut e);
        (
            code,
            format!(
                "{}{}",
                String::from_utf8_lossy(&o),
                String::from_utf8_lossy(&e)
            ),
        )
    }

    #[test]
    fn check_accepts_a_good_manifest_and_refuses_a_bad_one() {
        let dir = std::env::temp_dir().join(format!("boldos-pkg-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = dir.join("app.json");
        std::fs::write(&app, APP).unwrap();
        let good = dir.join("good.json");
        std::fs::write(&good, MANIFEST).unwrap();
        let bad = dir.join("bad.json");
        std::fs::write(&bad, MANIFEST.replace("\"critical\"", "\"control\"")).unwrap();
        let a = app.to_string_lossy().to_string();
        let (code, text) = run(&["check", &good.to_string_lossy(), "--app", &a]);
        assert_eq!(code, 0, "{text}");
        assert!(
            text.starts_with("ok: mes 7 (1 rows, priority critical"),
            "{text}"
        );
        let (code, text) = run(&["check", &bad.to_string_lossy(), "--app", &a]);
        assert_eq!(code, 2, "{text}");
        assert!(
            text.contains("refused: mes: boldos.json: priority must be"),
            "{text}"
        );
        assert_eq!(run(&["check", &good.to_string_lossy()]).0, 64);
        assert_eq!(run(&["lint"]).0, 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const APP: &str = r#"{"format":1,"id":"mes","name":"Mes","summary":"s","tier":"verified","component":"mes",
      "bundled":null,"ports":[8495],"package":{"pkg_id":"com.startmes.box","grant":{"priority":"critical"}}}"#;
    const MANIFEST: &str = r#"{"format":1,"id":"mes","version":"7","priority":"critical",
      "rows":[{"id":"mes-hub","kind":"server","managed":"sup","expect":"up","port":8495,"run":["${package}/bin/hub"]}],
      "needs":{"network":{"listen":[8495]}}}"#;
}
