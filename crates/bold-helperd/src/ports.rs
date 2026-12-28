//! Who holds which TCP port (`docs/parts/ports.md`): the verb `ports`, the info lines of `verify expose` for an app port
//! that another program holds, and the words a red app line gets when its port is taken. It only reads: nothing here
//! stops a process or reserves a port.
//!
//! **Whose is a listener?** An app's, when the process is one of the app's rows or a descendant of one (the supervisor's
//! pid for the row, then the parent links of the process table). A port number or a program's name proves nothing. A
//! process that runs the app's own binary outside its rows is a leftover: an old copy that a stop did not reach.
//! When the supervisor does not answer, nothing is said about whose it is.

use crate::appfiles::{installed_ids, installed_rows};
use crate::listeners::{is_loopback, listeners, Listener};
use crate::pkgsession::has_agent;
use crate::store::ni;
use crate::{applookup, apptree, component, Config, Ctx};
use bold_proto::catalog::App;
use bold_proto::json::{arr, b, obj, s, Value};
use bold_proto::time::fmt_ts;
use bold_proto::{Envelope, ExitCode, VerifyLine};
use bold_sys::ProcRow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How many parent links to follow: more than any real tree, and an end for a loop in a table read while it changes.
const DEPTH: usize = 64;

/// One installed app, as far as its ports go.
struct Claim {
    id: String,
    ports: Vec<u16>,
    rows: Vec<String>,
    /// It has a LaunchAgent in the owner's session: launchd runs that, so no supervisor row is its parent.
    agent: bool,
    /// Where its binaries are.
    dir: Option<PathBuf>,
}

/// What a listener is to BoldOS.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    /// Part of this app.
    App(String),
    /// The app's binary, outside the app's rows.
    Leftover(String),
    /// BoldOS's own daemon.
    Boldos,
    Other,
}

struct Table {
    /// BoldOS's own install folder.
    root: PathBuf,
    claims: Vec<Claim>,
    /// The process table by pid.
    procs: HashMap<i32, ProcRow>,
    /// The supervisor's pid of a row, and the row's app. None: the supervisor did not answer.
    rows: Option<HashMap<i32, String>>,
}

fn claim(cfg: &Config, app: &App) -> Claim {
    Claim {
        id: app.id.clone(),
        ports: app
            .ports
            .iter()
            .filter_map(|p| u16::try_from(*p).ok())
            .collect(),
        rows: installed_rows(cfg, app),
        agent: has_agent(cfg, app),
        dir: app.component.as_ref().map(|c| component::root(cfg).join(c)),
    }
}

/// The pid of each row that runs, with its app.
fn row_pids(claims: &[Claim], children: &[Value]) -> HashMap<i32, String> {
    children
        .iter()
        .filter_map(|c| {
            let pid = c.num_of("pid").filter(|p| *p > 1.0)? as i32;
            let row = c.str_of("id")?;
            let app = claims.iter().find(|a| a.rows.contains(&row))?;
            Some((pid, app.id.clone()))
        })
        .collect()
}

impl Table {
    /// Read after the listeners, so a row that started in between is known by its new pid.
    fn read(cfg: &Config, claims: Vec<Claim>, children: Option<&[Value]>) -> Table {
        Table {
            root: cfg.boldos_root.clone(),
            rows: children.map(|c| row_pids(&claims, c)),
            procs: bold_sys::proc_table()
                .unwrap_or_default()
                .into_iter()
                .map(|p| (p.pid, p))
                .collect(),
            claims: if cfg.lsof.as_os_str().is_empty() {
                Vec::new()
            } else {
                claims
            },
        }
    }

    /// None: not known (the process has ended, or the supervisor did not answer).
    fn owner(&self, l: &Listener, exe: &dyn Fn(i32) -> Option<String>) -> Option<Owner> {
        if l.user == "_boldweb" {
            return Some(Owner::Boldos);
        }
        let rows = self.rows.as_ref()?;
        self.procs.get(&l.pid)?;
        let mut pid = l.pid;
        for _ in 0..DEPTH {
            if let Some(app) = rows.get(&pid) {
                return Some(Owner::App(app.clone()));
            }
            match self.procs.get(&pid) {
                Some(p) if p.ppid > 1 && p.ppid != pid => pid = p.ppid,
                _ => break,
            }
        }
        let path = exe(l.pid);
        let own = self.claims.iter().find(|c| {
            c.dir
                .as_ref()
                .zip(path.as_ref())
                .is_some_and(|(d, p)| Path::new(p).starts_with(d))
        });
        Some(match own {
            Some(c) if c.agent => Owner::App(c.id.clone()),
            Some(c) => Owner::Leftover(c.id.clone()),
            // By its place, never by its name: the sidecars of the Mes app are called `bold-...` too.
            None if path.is_some_and(|p| Path::new(&p).starts_with(&self.root)) => Owner::Boldos,
            None => Owner::Other,
        })
    }

    /// The listeners on `claim`'s ports that are not the app's, each with what it is. A listener on another address of
    /// the port than the loopback one does not stop the app, but it takes part of its connections: it counts too.
    fn foreign<'a>(
        &self,
        claim: &Claim,
        ls: &'a [Listener],
        exe: &dyn Fn(i32) -> Option<String>,
    ) -> Vec<(&'a Listener, Owner)> {
        ls.iter()
            .filter(|l| claim.ports.contains(&l.port))
            // `tailscaled` serves an exposed app's port on the tailnet address: `verify expose` audits that.
            .filter(|l| is_loopback(&l.host) || l.host == "*")
            .filter_map(|l| Some((l, self.owner(l, exe)?)))
            .filter(|(_, o)| *o != Owner::App(claim.id.clone()))
            .collect()
    }

    /// `node (pid 4711, user andrew, since 2026-12-27T09:00:00.000Z)`, and what it is when that is known.
    fn words(&self, l: &Listener, o: &Owner) -> String {
        let since = self
            .procs
            .get(&l.pid)
            .map(|p| format!(", since {}", fmt_ts((p.start_us / 1000) as i64)))
            .unwrap_or_default();
        let what = match o {
            Owner::Leftover(id) => format!(", an old copy of {id} that is not one of its services"),
            Owner::App(id) => format!(", part of {id}"),
            _ => String::new(),
        };
        format!("{} (pid {}, user {}{since}){what}", l.cmd, l.pid, l.user)
    }

    fn json(&self, l: &Listener, hosts: &[&str], o: Option<&Owner>) -> Value {
        let p = self.procs.get(&l.pid);
        let parent = p.and_then(|p| self.procs.get(&p.ppid));
        let app = match o {
            Some(Owner::App(id) | Owner::Leftover(id)) => s(id),
            _ => Value::Null,
        };
        obj(vec![
            ("port", ni(i64::from(l.port))),
            ("hosts", arr(hosts.iter().map(|h| s(h)).collect())),
            // Can another Mac reach it, as far as the address says?
            ("network", b(hosts.iter().any(|h| !is_loopback(h)))),
            ("command", s(&l.cmd)),
            ("pid", ni(i64::from(l.pid))),
            ("user", s(&l.user)),
            (
                "started",
                p.map_or(Value::Null, |p| s(&fmt_ts((p.start_us / 1000) as i64))),
            ),
            ("parent", parent.map_or(Value::Null, |p| s(&p.comm))),
            (
                "owner",
                s(match o {
                    Some(Owner::App(_)) => "app",
                    Some(Owner::Leftover(_)) => "leftover",
                    Some(Owner::Boldos) => "boldos",
                    Some(Owner::Other) => "other",
                    None => "unknown",
                }),
            ),
            ("app", app),
        ])
    }
}

fn installed_claims(cfg: &Config) -> Vec<Claim> {
    let ids = installed_ids(cfg);
    applookup::load(cfg)
        .map(|c| {
            c.apps
                .iter()
                .filter(|a| ids.contains(&a.id))
                .map(|a| claim(cfg, a))
                .collect()
        })
        .unwrap_or_default()
}

/// The verb `ports`: every TCP listener, or those on one port, and the ports of the installed apps.
pub fn show(ctx: &Ctx, port: Option<i64>) -> (ExitCode, Envelope) {
    let cfg = &ctx.cfg;
    let ls = match listeners(cfg) {
        Some(Ok(ls)) => ls,
        Some(Err(why)) => {
            let mut e = Envelope::new("ports", false);
            e.error = Some(format!("the listeners could not be read: {why}"));
            return (ExitCode::Internal, e);
        }
        None => Vec::new(),
    };
    let t = Table::read(
        cfg,
        installed_claims(cfg),
        apptree::sup_children(cfg).as_deref(),
    );
    let mut e = Envelope::new("ports", true);
    e.data = Some(report(&t, &ls, port, &bold_sys::exe_path));
    (ExitCode::Ok, e)
}

fn report(
    t: &Table,
    ls: &[Listener],
    port: Option<i64>,
    exe: &dyn Fn(i32) -> Option<String>,
) -> Value {
    let wanted = |p: u16| port.is_none_or(|x| x == i64::from(p));
    let mut keys: Vec<(u16, i32)> = ls
        .iter()
        .filter(|l| wanted(l.port))
        .map(|l| (l.port, l.pid))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let rows = keys
        .iter()
        .filter_map(|&(port, pid)| {
            let mine = || ls.iter().filter(move |l| l.port == port && l.pid == pid);
            let first = mine().next()?;
            let mut hosts: Vec<&str> = mine().map(|l| l.host.as_str()).collect();
            hosts.sort_unstable();
            hosts.dedup();
            Some(t.json(first, &hosts, t.owner(first, exe).as_ref()))
        })
        .collect();
    let mut apps = Vec::new();
    for c in &t.claims {
        for &p in c.ports.iter().filter(|p| wanted(**p)) {
            let on = ls.iter().any(|l| l.port == p);
            let one = Claim {
                ports: vec![p],
                id: c.id.clone(),
                rows: Vec::new(),
                agent: c.agent,
                dir: None,
            };
            let foreign = t.foreign(&one, ls, exe);
            let state = match (foreign.first(), on, t.rows.is_some()) {
                (Some(_), ..) => "taken",
                (None, true, true) => "in_use",
                (None, true, false) => "unknown",
                (None, false, _) => "free",
            };
            apps.push(obj(vec![
                ("app", s(&c.id)),
                ("port", ni(i64::from(p))),
                ("state", s(state)),
                (
                    "holder",
                    foreign
                        .first()
                        .map_or(Value::Null, |(l, o)| s(&t.words(l, o))),
                ),
            ]));
        }
    }
    obj(vec![("listeners", arr(rows)), ("apps", arr(apps))])
}

/// `verify expose`: one info line for each installed app's port that another program holds. Never red: the app's own row
/// line is red when it does not run, and a red line here could make a good update go back.
pub(crate) fn verify_lines(cfg: &Config, ls: &[Listener]) -> Vec<VerifyLine> {
    let claims = installed_claims(cfg);
    // The supervisor is asked only when something listens on an app's port.
    if !claims
        .iter()
        .any(|c| ls.iter().any(|l| c.ports.contains(&l.port)))
    {
        return Vec::new();
    }
    let t = Table::read(cfg, claims, apptree::sup_children(cfg).as_deref());
    let mut out = Vec::new();
    for c in &t.claims {
        for (l, o) in t.foreign(c, ls, &bold_sys::exe_path) {
            let check = format!("port_{}_{}", c.id, l.port);
            let detail = format!("held by {}", t.words(l, &o));
            let v = VerifyLine::new("expose", &check, "info", "taken", false, &detail);
            out.push(v.cut(80, 240));
        }
    }
    out
}

/// Who holds a port of `app`, in words for its red line: `port 11434 is held by node (pid 4711, ...)`. None: nobody else,
/// or it is not known.
pub(crate) fn blocked(cfg: &Config, app: &App, children: Option<&[Value]>) -> Option<String> {
    let c = claim(cfg, app);
    if c.ports.is_empty() {
        return None;
    }
    let ls = listeners(cfg)?.ok()?;
    let t = Table::read(cfg, vec![claim(cfg, app)], children);
    let held = t.foreign(&c, &ls, &bold_sys::exe_path);
    held.first()
        .map(|(l, o)| format!("port {} is held by {}", l.port, t.words(l, o)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bold_proto::json;

    fn proc(pid: i32, ppid: i32) -> (i32, ProcRow) {
        (
            pid,
            ProcRow {
                pid,
                ppid,
                pgid: pid,
                uid: 501,
                stat: 2,
                start_us: 1_797_102_061_000_000,
                comm: format!("c{pid}"),
            },
        )
    }

    /// `ollama` is installed on 11434, its row runs as pid 10. 20 is the row's grandchild.
    fn table(rows: bool) -> Table {
        let claims = vec![Claim {
            id: "ollama".into(),
            ports: vec![11434],
            rows: vec!["ollama-main".into()],
            agent: false,
            dir: Some("/b/ollama".into()),
        }];
        let kids = json::parse(r#"[{"id":"ollama-main","pid":10},{"id":"idle","pid":null}]"#);
        let kids = kids.unwrap();
        Table {
            root: "/L/BoldOS".into(),
            rows: rows.then(|| row_pids(&claims, kids.as_arr().unwrap())),
            claims,
            procs: [
                proc(5, 1),
                proc(10, 5),
                proc(15, 10),
                proc(20, 15),
                proc(30, 1),
                proc(40, 1),
                proc(50, 1),
            ]
            .into(),
        }
    }

    fn exe(pid: i32) -> Option<String> {
        let at = match pid {
            30 => "/b/ollama/1/ollama",
            50 => "/L/BoldOS/current/bin/bold-x",
            _ => "/x/ollama",
        };
        Some(at.into())
    }

    fn on(pid: i32, user: &str, cmd: &str, host: &str) -> Listener {
        bold_host::files::parse_listeners(&format!("p{pid}\nc{cmd}\nL{user}\nn{host}:11434\n"))
            .remove(0)
    }

    #[test]
    fn an_app_owns_a_port_through_its_row_and_not_by_its_name() {
        let t = table(true);
        let who = |l: &Listener| t.owner(l, &exe);
        let lo = "127.0.0.1";
        let app = Some(Owner::App("ollama".into()));
        assert_eq!(who(&on(10, "_boldsvc", "ollama", lo)), app);
        assert_eq!(who(&on(20, "_boldsvc", "runner", lo)), app, "a grandchild");
        // The app's binary with no row above it is an old copy. The same name from another place is a stranger.
        let left = Some(Owner::Leftover("ollama".into()));
        assert_eq!(who(&on(30, "_boldsvc", "ollama", lo)), left);
        assert_eq!(who(&on(40, "me", "ollama", lo)), Some(Owner::Other));
        assert_eq!(
            who(&on(50, "_boldweb", "bold-web", lo)),
            Some(Owner::Boldos)
        );
        assert_eq!(
            who(&on(50, "root", "bold-x", lo)),
            Some(Owner::Boldos),
            "by its place"
        );
        assert_eq!(
            who(&on(40, "me", "bold-wa-sidecar", lo)),
            Some(Owner::Other),
            "not by its name"
        );
        // Not known: a process that ended, and any process while the supervisor does not answer.
        assert_eq!(who(&on(99, "me", "gone", lo)), None);
        assert_eq!(table(false).owner(&on(40, "me", "node", lo), &exe), None);
    }

    #[test]
    fn a_taken_port_names_its_holder_and_the_apps_own_listener_does_not() {
        let t = table(true);
        let own = [on(20, "_boldsvc", "ollama", "127.0.0.1")];
        assert!(t.foreign(&t.claims[0], &own, &exe).is_empty());
        // The tailnet address belongs to the exposure audit.
        let tail = [on(40, "root", "tailscaled", "100.64.0.1")];
        assert!(t.foreign(&t.claims[0], &tail, &exe).is_empty());
        // Beside the app's own listener, on IPv6 or on every address.
        for host in ["[::1]", "*"] {
            let ls = [own[0].clone(), on(40, "me", "node", host)];
            let f = t.foreign(&t.claims[0], &ls, &exe);
            assert_eq!(f.len(), 1, "{host}");
            let w = t.words(f[0].0, &f[0].1);
            assert!(w.starts_with("node (pid 40, user me, since 20"), "{w}");
        }
        let old = [on(30, "_boldsvc", "ollama", "127.0.0.1")];
        let f = t.foreign(&t.claims[0], &old, &exe);
        assert!(t.words(f[0].0, &f[0].1).contains("an old copy of ollama"));
    }

    #[test]
    fn the_report_has_one_entry_for_a_process_on_a_port() {
        let t = table(true);
        let ls = [
            on(40, "me", "node", "127.0.0.1"),
            on(40, "me", "node", "[::1]"),
            on(40, "me", "node", "[::1]"),
        ];
        let d = report(&t, &ls, None, &exe);
        let one: Vec<&Value> = d.items("listeners").collect();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].items("hosts").count(), 2);
        assert!(!one[0].is("network"));
        assert_eq!(one[0].str_of("owner").as_deref(), Some("other"));
        let state = |d: &Value| d.items("apps").next().and_then(|a| a.str_of("state"));
        assert_eq!(state(&d).as_deref(), Some("taken"));
        // One port only, and nothing on it.
        let d = report(&t, &ls, Some(3000), &exe);
        assert_eq!(d.items("listeners").count() + d.items("apps").count(), 0);
        assert_eq!(state(&report(&t, &[], None, &exe)).as_deref(), Some("free"));
        let d = report(&table(false), &ls, None, &exe);
        assert_eq!(state(&d).as_deref(), Some("unknown"));
    }
}
