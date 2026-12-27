//! `boldos ports`: the table, and the project of each listener. helperd reads the listeners as root and gives no folder:
//! the folder a program runs in is read here, as the caller, so nobody sees the folders of another user's programs.

use crate::table::table;
use bold_proto::json::{s, Value};
use bold_proto::{Request, Response};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const LSOF: &str = "/usr/sbin/lsof";

/// `cwd` and `project` on each listener whose folder the caller can read. A failure adds nothing.
pub fn add_projects(req: &Request, r: &mut Response) {
    if req.verb != "ports" {
        return;
    }
    let Some(data) = r.envelope.data.as_mut() else {
        return;
    };
    let pids: Vec<String> = data
        .items("listeners")
        .filter_map(|l| l.num_of("pid"))
        .filter(|p| *p > 0.0)
        .map(|p| format!("{p}"))
        .collect();
    if pids.is_empty() {
        return;
    }
    let o = Command::new(LSOF)
        .args(["-b", "-w", "-a", "-p", &pids.join(","), "-d", "cwd", "-Fn"])
        .output();
    if let Ok(o) = o {
        let dirs = parse_cwd(&String::from_utf8_lossy(&o.stdout));
        put(data, &dirs, &|p| p.join(".git").exists());
    }
}

/// `lsof -d cwd -Fn`: a `p` line starts a process, its `n` line is the folder.
fn parse_cwd(text: &str) -> HashMap<i64, PathBuf> {
    let mut pid = None;
    let mut out = HashMap::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let (Some(p), Some(dir)) = (pid, line.strip_prefix("n/")) {
            out.insert(p, Path::new("/").join(dir));
        }
    }
    out
}

fn put(data: &mut Value, dirs: &HashMap<i64, PathBuf>, repo: &dyn Fn(&Path) -> bool) {
    let Value::Obj(kv) = data else { return };
    let Some((_, Value::Arr(list))) = kv.iter_mut().find(|(k, _)| k == "listeners") else {
        return;
    };
    for l in list {
        let pid = l.get("pid").and_then(Value::as_i64).unwrap_or(0);
        // `/` is where a service starts: it says nothing.
        let Some(dir) = dirs.get(&pid).filter(|d| d.parent().is_some()) else {
            continue;
        };
        l.set("cwd", s(&dir.to_string_lossy()));
        if let Some(p) = dir.ancestors().find(|p| repo(p)) {
            l.set("project", s(&p.to_string_lossy()));
        }
    }
}

/// The table: one line for a program on a port, then each app's port that another program holds.
pub fn view(d: &Value) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let short = |p: String| match p.strip_prefix(&home) {
        Some(r) if !home.is_empty() && (r.is_empty() || r.starts_with('/')) => format!("~{r}"),
        _ => p,
    };
    let f = |l: &Value, k: &str| l.str_of(k).unwrap_or_else(|| "?".into());
    let n = |l: &Value, k: &str| l.num_of(k).map_or("?".into(), |x| format!("{x}"));
    let head = [
        "PORT",
        "PROGRAM",
        "PID",
        "USER",
        "SINCE (UTC)",
        "REACH",
        "WHOSE",
    ];
    let mut rows = vec![head.map(String::from).to_vec()];
    for l in d.items("listeners") {
        let whose = match f(l, "owner").as_str() {
            "app" => f(l, "app"),
            "leftover" => format!("old copy of {}", f(l, "app")),
            "boldos" => "BoldOS".into(),
            _ => l
                .str_of("project")
                .or_else(|| l.str_of("cwd"))
                .map_or("-".into(), short),
        };
        rows.push(vec![
            n(l, "port"),
            f(l, "command"),
            n(l, "pid"),
            f(l, "user"),
            f(l, "started").get(..16).unwrap_or("?").replace('T', " "),
            if l.is("network") {
                "network"
            } else {
                "this Mac"
            }
            .into(),
            whose,
        ]);
    }
    let mut out = if rows.len() > 1 {
        table(&rows)
    } else {
        "nothing listens there\n".to_string()
    };
    for a in d.items("apps") {
        let (app, port) = (f(a, "app"), n(a, "port"));
        match f(a, "state").as_str() {
            "taken" => out.push_str(&format!(
                "{app} needs port {port}, but it is held by {}\n",
                f(a, "holder")
            )),
            "unknown" => out.push_str(&format!(
                "{app} needs port {port}: the supervisor did not answer, so BoldOS cannot say if {app} holds it\n"
            )),
            "free" => out.push_str(&format!("{app} has port {port}: nothing listens there now\n")),
            _ => {}
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json;

    #[test]
    fn the_table_names_the_project_the_app_and_a_taken_port() {
        let mut d = json::parse(
            r#"{"listeners":[
              {"port":3000,"hosts":["*"],"network":true,"command":"node","pid":41,"user":"me","started":"2026-12-27T09:01:02.000Z","parent":"zsh","owner":"other","app":null},
              {"port":7000,"hosts":["*"],"network":true,"command":"x","pid":42,"user":"root","started":null,"parent":null,"owner":"other","app":null},
              {"port":11434,"hosts":["127.0.0.1"],"network":false,"command":"ollama","pid":43,"user":"me","started":null,"parent":null,"owner":"leftover","app":"ollama"}],
             "apps":[{"app":"ollama","port":11434,"state":"taken","holder":"ollama (pid 43, user me)"},{"app":"mes","port":47495,"state":"in_use","holder":null}]}"#,
        )
        .unwrap();
        let dirs = parse_cwd("p41\nfcwd\nn/w/shop/web\np42\nfcwd\nn/\ngarbage\n");
        assert_eq!(dirs.len(), 2);
        put(&mut d, &dirs, &|p| p == Path::new("/w/shop"));
        let t = view(&d);
        let line = |p: &str| t.lines().find(|l| l.starts_with(p)).unwrap().to_string();
        assert!(
            line("3000").ends_with("2026-12-27 09:01  network   /w/shop"),
            "{t}"
        );
        assert!(line("7000").ends_with("network   -"), "a service in /: {t}");
        assert!(
            line("11434").ends_with("this Mac  old copy of ollama"),
            "{t}"
        );
        assert!(
            t.ends_with("ollama needs port 11434, but it is held by ollama (pid 43, user me)"),
            "{t}"
        );
        let none = json::parse(r#"{"listeners":[],"apps":[]}"#).unwrap();
        assert_eq!(view(&none), "nothing listens there");
    }
}
