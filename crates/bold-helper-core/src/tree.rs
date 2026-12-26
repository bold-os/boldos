//! The three supervisor trees (`docs/parts/supervisor.md`): each is one `bold-sup daemon` with its own names, places,
//! registry and client. `Tree` is the one source of all of them. `Config` holds only the three roots (`svc_root`,
//! `root_data`, `apps_data`); every other path, and the flags of the client, come from here.

use crate::exec::{self, Outcome};
use crate::registry::{self, root_owned};
use crate::{store, Config, Profile};
use bold_proto::json::{self, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tree {
    /// `co.boldos.supd`: the core rows and the apps with no user of their own, as `_boldsvc` (the owner on the
    /// workstation).
    Main,
    /// `co.boldos.rootsupd`: BoldOS's own root jobs.
    Root,
    /// `co.boldos.appsupd`: a root supervisor that runs app rows, each as its app's pool user.
    Apps,
}

/// The receipt key that says where an app's rows run: `pool` once they run in the apps tree (`co.boldos.appsupd`) as
/// the app's pool user; absent, the main tree as `_boldsvc` (step 3b of `docs/plans/2026-12-21-app-trust.md`).
pub const RUNS_AS: &str = "runs_as";

impl Tree {
    pub const ALL: [Tree; 3] = [Tree::Main, Tree::Root, Tree::Apps];

    /// The `--tree` name.
    pub fn name(self) -> &'static str {
        match self {
            Tree::Main => "bold",
            Tree::Root => bold_proto::paths::ROOT_TREE,
            Tree::Apps => bold_proto::paths::APPS_TREE,
        }
    }

    /// The short name of its LaunchDaemon (`bold_proto::paths::DAEMONS`).
    pub fn daemon(self) -> &'static str {
        match self {
            Tree::Main => "supd",
            Tree::Root => "rootsupd",
            Tree::Apps => "appsupd",
        }
    }

    /// The tree a LaunchDaemon runs, or None for a daemon that is no supervisor.
    pub fn of_daemon(name: &str) -> Option<Tree> {
        Tree::ALL.into_iter().find(|t| t.daemon() == name)
    }

    /// Does this install have the tree? The workstation has only the main one: BoldOS runs no root job of its own there,
    /// and the apps tree is a root daemon too.
    pub fn exists(self, cfg: &Config) -> bool {
        self == Tree::Main || cfg.profile == Profile::Appliance
    }

    /// The tree of app `app`'s rows: the apps tree when its receipt says `runs_as: pool` and this install has one. No
    /// receipt (not installed, or removed): the main tree.
    pub fn of_app(cfg: &Config, app: &str) -> Tree {
        let pool = Tree::Apps.exists(cfg)
            && store::read_json(&cfg.state.join("receipts").join(format!("app-{app}.json")))
                .and_then(|rc| rc.str_of(RUNS_AS))
                .as_deref()
                == Some("pool");
        if pool {
            Tree::Apps
        } else {
            Tree::Main
        }
    }

    /// The daemon's `--root`: every row's working dir when it names none.
    pub fn root(self, cfg: &Config) -> &Path {
        match self {
            Tree::Main => &cfg.svc_root,
            Tree::Root => &cfg.root_data,
            Tree::Apps => &cfg.apps_data,
        }
    }

    /// The daemon's `--state`.
    pub fn state(self, cfg: &Config) -> PathBuf {
        match self {
            Tree::Main => cfg.svc_root.join("sup"),
            Tree::Root | Tree::Apps => self.root(cfg).to_path_buf(),
        }
    }

    /// The supervisor's own files under its state (`status.json`, `registry.json`, `svc/<row>.<ext>`, `scan/`): `sup`,
    /// and `<tree>-sup` for a tree that is not the main one, as `Ctx::sup` names it (boldos/src/ctx.rs).
    pub fn sup_dir(self, cfg: &Config) -> PathBuf {
        self.state(cfg).join(match self {
            Tree::Main => "sup".to_string(),
            Tree::Root | Tree::Apps => format!("{}-sup", self.name()),
        })
    }

    /// The row logs, `<logs>/<row>/{current,@*.s}`.
    pub fn logs(self, cfg: &Config) -> PathBuf {
        self.state(cfg).join("logs")
    }

    /// The registry helperd writes (the daemon's `--registry-json`).
    pub fn registry_path(self, cfg: &Config) -> PathBuf {
        registry::dir(cfg).join(match self {
            Tree::Main => "registry.json",
            Tree::Root => "root.json",
            Tree::Apps => "apps.json",
        })
    }

    /// The folder of the fragments that registry is built from.
    pub fn fragments_dir(self, cfg: &Config) -> PathBuf {
        registry::dir(cfg).join(match self {
            Tree::Main => "registry.d",
            Tree::Root => "root.d",
            Tree::Apps => "apps.d",
        })
    }

    /// The uid that must own a file this tree's supervisor side wrote (`safe_read`): the main tree's is
    /// `safe_read::svc_owner`, the others run as root (the test's own uid in test mode).
    pub fn writer(self, cfg: &Config) -> Option<u32> {
        match self {
            Tree::Main => crate::safe_read::svc_owner(cfg),
            Tree::Root | Tree::Apps if cfg.test_mode => crate::safe_read::svc_owner(cfg),
            Tree::Root | Tree::Apps => Some(0),
        }
    }

    /// The flags of the tree's supervisor client, after its subcommand: the same tree and roots as the daemon's plist
    /// (`scripts/release/pkg/plists.sh`). None for a tree this install does not have.
    pub fn client_args(self, cfg: &Config) -> Vec<String> {
        if !self.exists(cfg) {
            return Vec::new();
        }
        let p = |x: &Path| x.to_string_lossy().into_owned();
        vec![
            "--namespace".into(),
            bold_proto::paths::NAMESPACE.into(),
            "--tree".into(),
            self.name().into(),
            "--state".into(),
            p(&self.state(cfg)),
            "--root".into(),
            p(self.root(cfg)),
        ]
    }

    /// What an answer says for a tree this install does not have.
    pub fn absent(self) -> String {
        format!("this install has no {} supervisor tree", self.name())
    }

    /// Run `bold-sup <words> <client_args>` as ROOT (helperd's own uid). The supervisor's control socket accepts a state
    /// change only from uid 0: a row runs as `_boldsvc` and shares that uid, so a `_boldsvc` client could not be told
    /// from a row. Root reaches the 0600 socket whoever owns it. The client only connects and prints; it never runs a
    /// row's code. A clean environment (`PATH`, `HOME`), as for every command helperd runs. Test mode runs the fake
    /// the same way.
    ///
    /// Privilege finding P5 (2026-12-14): the socket lives in `/var/boldos/sup`, which `_boldsvc` owns, so a row can
    /// unlink it and bind its own listener, and root would act on the forged reply (a `status` that marks a good release
    /// bad, a `stop` that did not happen). Where launchd runs the supervisor (`sup_judge`: the appliance), this asks
    /// launchd for the job's pid first and passes it in `BOLD_SUP_PEER_PID`; the client checks the listener's pid on the
    /// connection that carries the request and refuses another process (exit `bold_proto::exit::SUP_WRONG_PEER`). No pid (the job is
    /// not running) or no answer from launchd: the client is not run at all (fail closed), because root acts on every
    /// verb's answer. Without `sup_judge` (the workstation profile, test rigs) nothing changes.
    ///
    /// `budget`: how long launchd may take to give the pid (`Budget`). A tree this install does not have: an error outcome,
    /// never a call.
    pub fn call(self, cfg: &Config, words: &[&str], timeout: Duration, budget: Budget) -> Outcome {
        let refused = |why| Outcome {
            spawn_error: Some(why),
            ..Outcome::default()
        };
        if !self.exists(cfg) {
            return refused(self.absent());
        }
        let mut cmd = Command::new(&cfg.sup_exe);
        cmd.args(words)
            .args(self.client_args(cfg))
            .env_clear()
            .env("PATH", exec::PATH)
            .env("HOME", &cfg.svc_home);
        if cfg.sup_judge && !cfg.launchctl.as_os_str().is_empty() {
            match supd_pid_for(cfg, self.daemon(), budget, timeout) {
                Ok(pid) => {
                    cmd.env(bold_proto::env::SUP_PEER_PID, pid.to_string());
                }
                Err(why) => return refused(why),
            }
        }
        exec::run_command(cmd, timeout)
    }

    /// `bold-sup status --json`: the tree's children, or None when it does not answer.
    pub fn children(self, cfg: &Config, budget: Budget) -> Option<Vec<Value>> {
        let o = self.call(cfg, &["status", "--json"], budget.status_timeout(), budget);
        if !o.success() {
            return None;
        }
        let doc = json::parse(o.stdout.trim()).ok()?;
        doc.field("children").and_then(Value::as_arr).cloned()
    }

    /// Make a root-owned tree's folders (its state root, logs, events), its fragments folder and an empty registry, when
    /// they are missing: root:wheel 0755, and real folders: a link here would let a swapped path steer a root job's
    /// files. Idempotent. The pkg makes the same on a first install; this covers a box whose update an older helperd
    /// switched. The main tree's folders are the pkg's and `_boldsvc`'s: nothing to do.
    pub fn ensure_layout(self, cfg: &Config) -> Result<(), String> {
        let state = match self {
            Tree::Main => return Ok(()),
            Tree::Root | Tree::Apps => self.state(cfg),
        };
        for d in [
            state.clone(),
            state.join("logs"),
            state.join("logs/_launchd"),
            state.join("events"),
            state.join("events/sup"),
            self.fragments_dir(cfg),
        ] {
            std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
            let m = std::fs::symlink_metadata(&d).map_err(|e| format!("{}: {e}", d.display()))?;
            if !m.is_dir() {
                return Err(format!("{}: not a folder (a link?)", d.display()));
            }
            if !cfg.test_mode {
                use std::os::unix::fs::{chown, PermissionsExt};
                chown(&d, Some(0), Some(0)).map_err(|e| format!("{}: chown: {e}", d.display()))?;
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("{}: {e}", d.display()))?;
                root_owned(&d)?;
            }
        }
        let reg = self.registry_path(cfg);
        if std::fs::symlink_metadata(&reg).is_err() {
            store::write_text(&reg, "{\"format\":1,\"rows\":[]}\n", 0o644)
                .map_err(|e| format!("{}: {e}", reg.display()))?;
        }
        Ok(())
    }

    /// Take a root-owned tree down cleanly: `bold-sup shutdown` as root, which stops every row (each gets SIGTERM and
    /// its stop grace, so the battery controller turns charging back on) and then every s6-supervise. A `bootout` of
    /// the daemon alone does not: the supervisor exits 143 on SIGTERM and leaves its rows running
    /// (`boldos/src/daemon.rs`). Call this before EVERY bootout of the daemon, and before any binary it runs is deleted.
    /// No such tree (the workstation): nothing to do. The plist is not looked at: a rollback (`restore_plists`) or a
    /// switch to an older renderer removes it BEFORE the bootout, and the rows must still be stopped then (the review
    /// of the apps tree, 2026-12-21). A daemon that is not running makes the client fail fast. An error says the tree
    /// did not confirm; the caller goes on and logs it.
    pub fn shutdown(self, cfg: &Config) -> Result<(), String> {
        if !self.exists(cfg) {
            return Ok(());
        }
        let limit = Duration::from_secs(300);
        let o = self.call(cfg, &["shutdown", "--json"], limit, Budget::Long);
        if o.success() {
            Ok(())
        } else {
            Err(format!(
                "bold-sup shutdown ({} tree) {} {}",
                self.name(),
                o.why(),
                o.stderr_tail()
            ))
        }
    }
}

/// How long `Tree::call` waits for `launchctl print` before it asks the supervisor, and how many times it tries.
///
/// Round-7 review, Astra N2 (2026-12-14): the budget belongs to the OPERATION, not to the verb. An owner's emergency
/// `svc.stop` first reads `status` (to find the row), then sends `stop`, then reads `status` until the row reads
/// stopped. Only the middle call had the long budget, so on a Mac where the print takes 6 s the stop was never sent:
/// the first status read failed at 5 s. Every call made for a stop-class operation (`svc.stop`, `app.stop`, the stops
/// of `app.remove`, the update's drain, shutdown and undrain) and the update's own row observations (health, the
/// rollback's inventory) pass `Budget::Long`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
    /// `SUPD_PRINT_MAX`, one try: a status read that only reports (`boldos status`, `verify`).
    Short,
    /// `SUPD_PRINT_MAX_STOP`, two tries: a stop-class operation, or an update observation whose failure would roll a
    /// healthy candidate back.
    Long,
}

impl Budget {
    /// The budget of a caller that sends one verb on its own: `Long` for `stop`, `drain`, `undrain` and
    /// `shutdown`, `Short` for the rest.
    pub fn for_verb(verb: Option<&str>) -> Budget {
        match verb {
            Some("stop" | "drain" | "undrain" | "shutdown") => Budget::Long,
            _ => Budget::Short,
        }
    }

    fn print(self) -> (Duration, u32) {
        match self {
            Budget::Short => (SUPD_PRINT_MAX, 1),
            Budget::Long => (SUPD_PRINT_MAX_STOP, 2),
        }
    }

    /// The whole call's limit for a `status --json` read under this budget: the print's own limit must fit in it.
    pub fn status_timeout(self) -> Duration {
        match self {
            Budget::Short => Duration::from_secs(15),
            Budget::Long => SUPD_PRINT_MAX_STOP,
        }
    }
}

/// The longest `Tree::call` waits for `launchctl print` before any verb but `stop` and `drain`. Short (round-5 review, Astra
/// #6, 2026-12-14): every supervisor call waits for it first, and under load the print can take its whole limit; it was
/// 30 s. A print that takes longer fails closed (the call is not sent) and the caller reports it.
const SUPD_PRINT_MAX: Duration = Duration::from_secs(5);
/// The print's limit before a `stop`, a `drain` or an `undrain` (an owner's emergency `svc.stop`, `app.stop`, `bold
/// drain`), tried twice (round-6 review, Opus #4, 2026-12-14). `undrain` joined on 2026-12-14 (round-7 review, Opus): it
/// undoes a drain, and the update's supervisor restart drops its answer after a failed shutdown (`update.rs`), so a
/// 5 s print refused under load left every row drained. On a Mac that swaps hard the fork and exec of `launchctl` alone can pass
/// 5 s, and the 5 s limit then refused the very stop that would free memory. A stop waits longer (30 s, the old value,
/// and a second print after a failed one) rather than fail; a status read stays short, since it only reports. Since
/// round 7 (Astra N2, 2026-12-14) the caller names the budget (`Budget`): a status read made for a stop, and the
/// update's row reads, are long too.
const SUPD_PRINT_MAX_STOP: Duration = Duration::from_secs(30);

/// `supd_pid` with the limit and the tries of `budget`. Only a print that gave no answer is tried again; a launchd
/// that answers "not running" is the answer.
fn supd_pid_for(
    cfg: &Config,
    daemon: &str,
    budget: Budget,
    timeout: Duration,
) -> Result<u32, String> {
    let (limit, tries) = budget.print();
    let mut last = supd_pid(cfg, daemon, timeout.min(limit));
    for _ in 1..tries {
        if !matches!(last, Err(PidErr::NoAnswer(_))) {
            break;
        }
        last = supd_pid(cfg, daemon, timeout.min(limit));
    }
    last.map_err(|e| match e {
        PidErr::NoAnswer(w) | PidErr::NotRunning(w) => w,
    })
}

/// Why `supd_pid` has no pid: launchd gave no usable answer (worth a second try), or it says the job does not run.
enum PidErr {
    NoAnswer(String),
    NotRunning(String),
}

/// The pid launchd reports for `system/co.boldos.supd`, read now (never a cached answer: a stale pid could have
/// been reused). Err when the job has no process or launchd gives no answer.
fn supd_pid(cfg: &Config, daemon: &str, limit: Duration) -> Result<u32, PidErr> {
    let label = format!("system/{}.{daemon}", crate::layout::NAMESPACE);
    let o = exec::run(&cfg.launchctl, &["print", &label], &cfg.state, limit);
    match crate::probe::classify(&o) {
        Ok(Some(pid)) if pid > 1 => Ok(pid),
        Ok(_) => Err(PidErr::NotRunning(format!(
            "launchd reports no running process for {label}: the supervisor's answer cannot be checked, so it is not asked"
        ))),
        Err(e) => Err(PidErr::NoAnswer(format!(
            "no pid for {label} ({e}): the supervisor's answer cannot be checked, so it is not asked"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each tree's client flags and places, on the appliance and on the workstation (which has only the main tree).
    #[test]
    fn each_tree_has_its_own_flags_and_places() {
        let args = |tree: &str, state: &str, root: &str| -> Vec<String> {
            [
                "--namespace",
                "co.boldos",
                "--tree",
                tree,
                "--state",
                state,
                "--root",
                root,
            ]
            .map(String::from)
            .to_vec()
        };
        let mut c = Config::under(Path::new("/"), Path::new(bold_proto::paths::MODULES));
        for (tree, name, state, root, sup) in [
            (
                Tree::Main,
                "bold",
                "/var/boldos/sup",
                "/var/boldos",
                "/var/boldos/sup/sup",
            ),
            (
                Tree::Root,
                "root",
                "/var/boldos-root",
                "/var/boldos-root",
                bold_proto::paths::ROOT_SUP,
            ),
            (
                Tree::Apps,
                "apps",
                "/var/boldos-apps",
                "/var/boldos-apps",
                bold_proto::paths::APPS_SUP,
            ),
        ] {
            assert_eq!(tree.client_args(&c), args(name, state, root));
            assert_eq!(tree.sup_dir(&c), Path::new(sup));
            assert_eq!(tree.logs(&c), Path::new(state).join("logs"));
            assert_eq!(Tree::of_daemon(tree.daemon()), Some(tree));
        }
        assert_eq!(Tree::of_daemon("helperd"), None);
        (c.owner_uid, c.ctl_gid, c.svc_uid, c.svc_gid) =
            (Some(501), Some(302), Some(501), Some(20));
        c.set_workstation("/Users/someone").unwrap();
        let root = "/Users/someone/Library/Application Support/BoldOS";
        assert_eq!(
            Tree::Main.client_args(&c),
            args("bold", &format!("{root}/sup"), root)
        );
        for tree in [Tree::Root, Tree::Apps] {
            assert!(!tree.exists(&c) && tree.client_args(&c).is_empty());
            let o = tree.call(&c, &["status"], Duration::from_secs(1), Budget::Short);
            assert_eq!(o.spawn_error, Some(tree.absent()));
        }
    }

    #[test]
    fn the_supervisor_client_runs_as_helperds_own_uid_not_as_the_service_user() {
        // Production mode with a service uid that this process cannot become (unless it is root). `call` must
        // not switch uid, so it works; `as_svc`, which does, is the control and fails.
        let mut cfg = Config::under(
            Path::new("/nonexistent-root"),
            Path::new("/nonexistent-modules"),
        );
        let me = nix::unistd::Uid::effective().as_raw();
        cfg.test_mode = false;
        cfg.svc_uid = Some(me + 1);
        cfg.svc_gid = Some(nix::unistd::Gid::effective().as_raw());
        cfg.sup_exe = PathBuf::from("/bin/echo");
        let o = Tree::Main.call(&cfg, &["status"], Duration::from_secs(10), Budget::Short);
        assert!(
            o.success() && o.stdout.contains("status --namespace"),
            "{o:?}"
        );
        if me != 0 {
            let mut c = Command::new("/bin/echo");
            c.arg("x");
            assert!(!registry::as_svc(&cfg, c, &[], Duration::from_secs(10)).success());
        }
    }

    /// A fake `launchctl` that prints `out` and exits `code`, in its own directory.
    fn fake_launchctl(name: &str, out: &str, code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("bhc-p5-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("launchctl");
        std::fs::write(&p, format!("#!/bin/sh\nprintf '{out}'\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn judged(launchctl: PathBuf) -> Config {
        use std::os::unix::fs::PermissionsExt;
        let mut cfg = Config::under(
            Path::new("/nonexistent-root"),
            Path::new("/nonexistent-modules"),
        );
        // The client prints its environment, whatever its words and flags.
        cfg.sup_exe = launchctl.with_file_name("client");
        std::fs::write(&cfg.sup_exe, "#!/bin/sh\nexec /usr/bin/env\n").unwrap();
        std::fs::set_permissions(&cfg.sup_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        cfg.launchctl = launchctl;
        cfg.sup_judge = true;
        cfg
    }

    #[test]
    fn the_supervisor_client_gets_the_pid_launchd_reports_and_none_without_a_judged_supervisor() {
        // P5 (2026-12-14): the client must know which pid the real supervisor has.
        let lc = fake_launchctl(
            "up",
            "system/co.boldos.supd = {\\n\\tstate = running\\n\\tpid = 4321\\n}\\n",
            0,
        );
        let mut cfg = judged(lc);
        let o = sup(&cfg, &[], Duration::from_secs(10));
        assert!(o.success(), "{o:?}");
        assert!(
            o.stdout.lines().any(|l| l == "BOLD_SUP_PEER_PID=4321"),
            "{}",
            o.stdout
        );
        // Negative control: no judged supervisor (the workstation profile, a test rig): no variable, as before.
        cfg.sup_judge = false;
        let o = sup(&cfg, &[], Duration::from_secs(10));
        assert!(
            o.success() && !o.stdout.contains("BOLD_SUP_PEER_PID"),
            "{o:?}"
        );
    }

    #[test]
    fn no_launchd_pid_for_the_supervisor_fails_closed_without_running_the_client() {
        for (name, out, code, why) in [
            (
                "down",
                "system/co.boldos.supd = {\\n\\tstate = not running\\n}\\n",
                0,
                "no running process",
            ),
            ("unknown", "", 113, "no running process"),
            ("broken", "", 5, "exit 5"),
        ] {
            let o = sup(
                &judged(fake_launchctl(name, out, code)),
                &[],
                Duration::from_secs(10),
            );
            assert!(!o.success() && o.stdout.is_empty(), "{name}: {o:?}");
            assert!(
                o.spawn_error
                    .as_deref()
                    .is_some_and(|e| e.contains(why) && e.contains("not asked")),
                "{name}: {o:?}"
            );
        }
    }

    #[test]
    fn a_stalled_launchctl_print_fails_closed_in_a_short_time() {
        // Round-5 review, Astra #6 (2026-12-14): every supervisor call waits for the print first, up to 30 s before. It
        // is bounded by SUPD_PRINT_MAX now, whatever the call's own limit, for every verb but `stop` and `drain`
        // (round-6 review, Opus #4: those wait SUPD_PRINT_MAX_STOP, see the next test).
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("bhc-p5-stall-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let lc = d.join("launchctl");
        std::fs::write(&lc, "#!/bin/sh\nexec /bin/sleep 20\n").unwrap();
        std::fs::set_permissions(&lc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::Instant::now();
        let o = sup(&judged(lc), &["status", "--json"], Duration::from_secs(120));
        let took = t.elapsed();
        assert!(!o.success() && o.stdout.is_empty(), "{o:?}");
        assert!(
            o.spawn_error
                .as_deref()
                .is_some_and(|e| e.contains("not asked")),
            "{o:?}"
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        // Negative control: a print that answers at once is not cut short.
        let lc = fake_launchctl(
            "fast",
            "system/co.boldos.supd = {\\n\\tstate = running\\n\\tpid = 4321\\n}\\n",
            0,
        );
        assert!(sup(&judged(lc), &[], Duration::from_secs(120)).success());
    }

    /// A fake `launchctl print` that answers with a pid after `delay_s`, or fails (exit 5) while `<dir>/fails` counts
    /// down from `fails`.
    fn slow_launchctl(name: &str, delay_s: u32, fails: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("bhc-r6-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("fails"), fails.to_string()).unwrap();
        let p = d.join("launchctl");
        let dd = d.display();
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nn=$(cat '{dd}/fails')\nif [ \"$n\" -gt 0 ]; then echo $((n-1)) > '{dd}/fails'; exit 5; fi\n/bin/sleep {delay_s}\nprintf 'system/co.boldos.supd = {{\\n\\tstate = running\\n\\tpid = 4321\\n}}\\n'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// A call that names the verb's own budget.
    fn sup(cfg: &Config, words: &[&str], timeout: Duration) -> Outcome {
        Tree::Main.call(
            cfg,
            words,
            timeout,
            Budget::for_verb(words.first().copied()),
        )
    }

    #[test]
    fn a_stop_waits_longer_for_the_print_and_tries_it_twice() {
        // Round-6 review, Opus #4 (2026-12-14): on a Mac that swaps hard the print alone can pass 5 s, and the 5 s limit
        // refused an owner's emergency stop. A `stop` or a `drain` waits SUPD_PRINT_MAX_STOP and tries the print twice.
        // The client (`judged`) runs only when the print gave a pid: `spawn_error` is None then.
        let asked = |o: &Outcome| o.spawn_error.is_none();
        // A print that takes 6 s.
        let slow = slow_launchctl("slow", 6, 0);
        // `undrain` since round 7 (Opus, 2026-12-14): it undoes a drain after a failed shutdown.
        // `shutdown` since round 7 (Astra N2, 2026-12-14): it is part of the update's drain.
        // Each call only waits, so they wait side by side: 6 s together, not 36 s.
        let cfg = &judged(slow);
        std::thread::scope(|t| {
            for verb in ["stop", "drain", "undrain", "shutdown"] {
                t.spawn(move || {
                    let o = sup(cfg, &[verb], Duration::from_secs(120));
                    assert!(asked(&o), "{verb}: {o:?}");
                });
            }
            // Negative control: a status read keeps the short limit.
            t.spawn(|| {
                let o = sup(cfg, &["status"], Duration::from_secs(120));
                assert!(!asked(&o), "{o:?}");
            });
            // A status read made for a stop names the long budget (round-7 review, Astra N2, 2026-12-14).
            t.spawn(|| {
                let o = Tree::Main.call(
                    cfg,
                    &["status"],
                    Budget::Long.status_timeout(),
                    Budget::Long,
                );
                assert!(asked(&o), "{o:?}");
            });
        });
        // A print that fails once, then answers.
        let flaky = slow_launchctl("flaky", 0, 1);
        for verb in ["stop", "undrain"] {
            std::fs::write(flaky.parent().unwrap().join("fails"), "1").unwrap();
            let o = sup(&judged(flaky.clone()), &[verb], Duration::from_secs(120));
            assert!(asked(&o), "{verb}: {o:?}");
        }
        // Negative control: a status read does not try it again.
        std::fs::write(flaky.parent().unwrap().join("fails"), "1").unwrap();
        let o = sup(&judged(flaky), &["status"], Duration::from_secs(120));
        assert!(!asked(&o), "{o:?}");
    }
}
