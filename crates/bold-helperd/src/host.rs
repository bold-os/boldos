//! The production host of the switch engine (`switch::Host`): launchctl, lsof and the supervisor client as root, and the
//! full verify that the update's health reads.

use crate::applines;
use crate::probe::launchd_pid;
use crate::switch::{self, Host, Proc, Row, RowRestart};
use crate::tree::{Budget, Tree};
use crate::{component, exec, expose, modrun, txn, Ctx};
use bold_proto::json::{self, Value};
use bold_proto::VerifyLine;
use std::sync::OnceLock;
use std::time::Duration;

/// The full verify (as `boldos verify` without the `update` line itself): modules, apps, exposure. The module lines
/// are judged as the verb judges them (`modrun::judged_all`): before setup, a module never applied is not red here
/// either, so an upgrade before setup is not rolled back for it.
pub fn verify_all(ctx: &Ctx) -> Vec<VerifyLine> {
    let cfg = &ctx.cfg;
    let preset = txn::read_preset(ctx);
    let mut lines: Vec<VerifyLine> = modrun::judged_all(cfg, &preset);
    // The update's health reads the rows with the long budget, as `RealHost::rows` does (round-8 review, 2026-12-14).
    lines.extend(applines::verify_lines_with(cfg, Budget::Long));
    lines.extend(expose::verify_lines(cfg));
    lines.extend(crate::launchers::verify_lines(cfg));
    lines.extend(crate::plists::verify_lines(cfg));
    lines
}

/// `bold-sup status --json` says row `id` was stopped by a person (`userStopped: true`).
fn user_stopped(status: &str, id: &str) -> bool {
    json::parse(status.trim())
        .ok()
        .and_then(|d| d.field("children").and_then(Value::as_arr).cloned())
        .into_iter()
        .flatten()
        .any(|c| {
            c.str_of("id").as_deref() == Some(id)
                && c.get("userStopped").and_then(Value::as_bool) == Some(true)
        })
}

/// The production host: launchctl, lsof, the supervisor client as root.
pub struct RealHost<'a> {
    pub ctx: &'a Ctx,
}

static ME_EXE: OnceLock<String> = OnceLock::new();

impl RealHost<'_> {
    /// Resolve helperd's own executable once, at start: later `current` may point elsewhere.
    pub fn init() {
        ME_EXE.get_or_init(|| {
            std::env::current_exe()
                .and_then(|p| p.canonicalize())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    }

    fn exe_of(&self, pid: u32) -> Option<String> {
        let cfg = &self.ctx.cfg;
        if cfg.lsof.as_os_str().is_empty() {
            return None;
        }
        let p = pid.to_string();
        let o = component::tool(&cfg.lsof, &["-w", "-a", "-p", &p, "-d", "txt", "-Fn"]);
        o.stdout
            .lines()
            .find_map(|l| l.strip_prefix('n'))
            .filter(|p| p.starts_with('/'))
            .map(String::from)
    }

    /// `launchctl kickstart` (`-k` when `kill`). It cannot start a job launchd does not have (exit 113), so that one is
    /// loaded from its installed plist, which starts it. No bootout: there is nothing to boot out.
    fn kick(&self, name: &str, kill: bool) -> Result<(), String> {
        if self.ensure_loaded(name)? {
            bold_proto::logeln!(
                "bold-helperd: {name} was not loaded in launchd: loaded from its plist"
            );
            return Ok(());
        }
        let job = format!("system/{}.{name}", switch::NAMESPACE);
        let args: &[&str] = if kill {
            &["kickstart", "-k", &job]
        } else {
            &["kickstart", &job]
        };
        let o = crate::deadman::launchctl(&self.ctx.cfg, args);
        if o.success() {
            return Ok(());
        }
        Err(format!(
            "launchctl kickstart {}: {}",
            o.why(),
            o.stderr_tail()
        ))
    }

    /// Load a job from its plist on disk.
    fn bootstrap(&self, name: &str) -> Result<(), String> {
        let l = crate::plists::label(name);
        let plist = crate::plists::path(&self.ctx.cfg, name);
        let plist = plist.to_string_lossy();
        let mut last = String::new();
        // bootout can still be finishing: bootstrap says "Input/output error" until it has.
        for i in 0..5 {
            let o = crate::deadman::launchctl(&self.ctx.cfg, &["bootstrap", "system", &plist]);
            if o.success() {
                return Ok(());
            }
            last = format!("{} {}", o.why(), o.stderr_tail());
            if i < 4 && !self.ctx.cfg.test_mode {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        Err(format!("launchctl bootstrap {l}: {last}"))
    }
}

impl Host for RealHost<'_> {
    fn online(&self) -> bool {
        crate::feedfetch::online(&self.ctx.cfg)
    }

    fn me(&self) -> Proc {
        RealHost::init();
        Proc {
            pid: std::process::id(),
            exe: ME_EXE.get().cloned().unwrap_or_default(),
        }
    }

    fn daemon(&self, name: &str) -> Option<Proc> {
        let o = crate::deadman::launchctl(
            &self.ctx.cfg,
            &["print", &format!("system/{}.{name}", switch::NAMESPACE)],
        );
        let pid = launchd_pid(o.full_lines())?;
        Some(Proc {
            pid,
            exe: self.exe_of(pid).unwrap_or_default(),
        })
    }

    fn loaded(&self, name: &str) -> bool {
        let o = crate::deadman::launchctl(
            &self.ctx.cfg,
            &["print", &format!("system/{}.{name}", switch::NAMESPACE)],
        );
        // Only launchd's "not found". Another error, or no answer, says nothing about the job.
        o.code != Some(crate::probe::NOT_FOUND)
    }

    fn ensure_loaded(&self, name: &str) -> Result<bool, String> {
        if self.loaded(name) {
            return Ok(false);
        }
        self.bootstrap(name).map(|()| true)
    }

    fn restart_daemon(&self, name: &str) -> Result<(), String> {
        self.kick(name, true)
    }

    fn start_daemon(&self, name: &str) -> Result<(), String> {
        self.kick(name, false)
    }

    fn reload_daemon(&self, name: &str) -> Result<(), String> {
        let l = crate::plists::label(name);
        let plist = crate::plists::path(&self.ctx.cfg, name);
        let gone = !plist.exists();
        // The root supervisor exits 143 on a bootout and leaves its rows running (the battery controller among them), so
        // the rows are stopped first. A tree that does not answer: helperd turns charging on itself, and the bootout goes on.
        // The apps tree leaves its rows running the same way: they are stopped first (no charging to put back).
        match Tree::of_daemon(name) {
            Some(Tree::Root) => crate::rootsup::stop_before_bootout(self.ctx),
            Some(Tree::Apps) => {
                if let Err(why) = Tree::Apps.shutdown(&self.ctx.cfg) {
                    bold_proto::logeln!("bold-helperd: apps tree shutdown before bootout: {why}");
                }
            }
            Some(Tree::Main) | None => {}
        }
        // A job that is not loaded makes bootout fail: that is fine, the bootstrap below decides.
        let _ = crate::deadman::launchctl(&self.ctx.cfg, &["bootout", &format!("system/{l}")]);
        // A rollback removed a plist the switch had created (the lifeboat on a box from before 0.1.17): booted
        // out, nothing to load.
        if gone {
            // Its process can take a while to exit, and the rollback's last check wants the job out of launchd.
            for _ in 0..30 {
                if !self.loaded(name) {
                    return Ok(());
                }
                if !self.ctx.cfg.test_mode {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            return Err(format!("launchctl bootout {l}: the job is still loaded"));
        }
        self.bootstrap(name)
    }

    fn restart_supervisor_clean(&self, reload: bool) -> Result<(), String> {
        let cfg = &self.ctx.cfg;
        let said_ok = |o: &exec::Outcome| {
            o.success()
                && json::parse(o.stdout.trim())
                    .ok()
                    .and_then(|d| d.get("ok").and_then(Value::as_bool))
                    != Some(false)
        };
        let sup = |verb: &str, limit_s: u64| {
            let limit = Duration::from_secs(limit_s);
            Tree::Main.call(cfg, &[verb, "--json"], limit, Budget::Long)
        };
        // Rows stop in reverse `after` order and within their grace; then every s6-supervise is taken down
        // (`bold-sup shutdown`), so the new supd spawns fresh ones from the new s6 binaries.
        // supd gone from launchd: load it first, and give it time to answer (the rows still run, it adopts them).
        let fresh = self.ensure_loaded("supd")?;
        let t0 = std::time::Instant::now();
        let mut drain = sup("drain", 900);
        while fresh && !said_ok(&drain) && t0.elapsed() < cfg.update_health {
            std::thread::sleep(Duration::from_millis(500));
            drain = sup("drain", 900);
        }
        if !said_ok(&drain) {
            // One row that did not stop fails the drain, and the drain of the others stays in force: end it.
            let _ = sup("undrain", 60);
            return Err(format!(
                "bold-sup drain {} {}",
                drain.why(),
                drain.stderr_tail()
            ));
        }
        let down = sup("shutdown", 300);
        if !said_ok(&down) {
            // The drain stays in force: end it so the rows run again from the old supervisor.
            let _ = sup("undrain", 60);
            return Err(format!(
                "bold-sup shutdown {} {}",
                down.why(),
                down.stderr_tail()
            ));
        }
        // `kickstart -k` also covers a supd that has not finished exiting.
        if reload {
            self.reload_daemon("supd")?;
        } else {
            self.restart_daemon("supd")?;
        }
        // The drain outlives the restart (it is persisted): release the rows once the new supd answers.
        let t0 = std::time::Instant::now();
        loop {
            let o = sup("undrain", 60);
            if said_ok(&o) {
                return Ok(());
            }
            if t0.elapsed() >= cfg.update_health {
                return Err(format!(
                    "the new supd did not take undrain: {} {}",
                    o.why(),
                    o.stderr_tail()
                ));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn restart_me(&self) {
        if self.ctx.cfg.test_mode {
            return;
        }
        // launchd's KeepAlive starts helperd again through the stable launcher, so from `current`. The pause lets
        // this call's answer reach the client first.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            bold_proto::logeln!("bold-helperd: exiting so launchd starts the switched release");
            std::process::exit(0);
        });
    }

    fn reload_me(&self) {
        let cfg = &self.ctx.cfg;
        let l = crate::plists::label("helperd");
        let plist = crate::plists::path(cfg, "helperd");
        let (q, lc) = (crate::deadman::q(&plist), crate::deadman::q(&cfg.launchctl));
        // Wait for this call's answer to leave, boot helperd out, bootstrap it from the new plist. A bootstrap that
        // fails is tried again: helperd's launcher reads `current`, so a second try is the same plist.
        // The job then REMOVES ITSELF: a `launchctl submit` job is KeepAlive, so on the test Mac (macOS 27) it ran again
        // and again, booting the new helperd out every few seconds, until it was removed by hand.
        let job = &crate::plists::label("helperd-reload");
        let script = format!(
            "sleep 2; {lc} bootout system/{l}; ok=1; n=0; while [ $n -lt 10 ]; do if {lc} bootstrap system {q}; then ok=0; break; fi; n=$((n+1)); sleep 2; done; {lc} remove {job}; exit $ok\n"
        );
        let _ = crate::deadman::launchctl(cfg, &["remove", job]);
        let o = crate::deadman::launchctl(
            cfg,
            &[
                "submit",
                "-l",
                job,
                "--",
                &cfg.sh.to_string_lossy(),
                "-c",
                &script,
            ],
        );
        if !o.success() {
            bold_proto::logeln!(
                "bold-helperd: cannot submit the reload job ({}); exiting so launchd restarts the old definition",
                o.why()
            );
            self.restart_me();
        }
    }

    fn rows(&self) -> Result<Vec<Row>, String> {
        // The long budget (round-7 review, Astra N2, 2026-12-14): health reads the rows, and one `launchctl print`
        // over 5 s must not roll a healthy candidate back. The print gets 30 s and a second try.
        let o = Tree::Main.call(
            &self.ctx.cfg,
            &["status", "--json"],
            Budget::Long.status_timeout(),
            Budget::Long,
        );
        if !o.success() {
            return Err(format!("bold-sup status {}", o.why()));
        }
        let doc = json::parse(o.stdout.trim()).map_err(|e| e.to_string())?;
        if doc.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err("the supervisor does not answer".to_string());
        }
        Ok(doc
            .field("children")
            .and_then(Value::as_arr)
            .into_iter()
            .flatten()
            .map(|c| Row {
                id: c.str_of("id").unwrap_or_default(),
                pid: c.get("pid").and_then(Value::as_i64).map(|p| p as u32),
                exe: c.str_of("exe"),
                state: c.str_of("state"),
                user_stopped: c.get("userStopped").and_then(Value::as_bool) == Some(true),
                drained: c.get("drained").and_then(Value::as_bool) == Some(true),
            })
            .collect())
    }

    /// Restart one row onto the release `current` names, never a row a person stopped (2026-12-14 review r2, Astra
    /// #11: the supervisor reads `restart` as a manual start and clears `user_stopped`, so a rollback undid an
    /// emergency stop). Both sides of a version skew are covered: the row is skipped when `status --json` says
    /// `userStopped` (every bold-sup reports it), and `restart` carries `--keep-stopped` (a new supervisor keeps a row
    /// stopped by request or held by a drain, and answers `{ok:true, skipped:...}`). An old bold-sup CLI refuses the
    /// flag with exit 64: the restart is sent again without it (an old daemon ignores the socket field).
    /// A skipped row answers `RowRestart::Skipped` (review r3, O-R5: it answered Ok, and the switch counted it restarted).
    fn restart_row(&self, id: &str) -> Result<RowRestart, String> {
        let cfg = &self.ctx.cfg;
        // The long budget, as for `rows` (round-7 review, Astra N2): a refused restart fails the switch.
        let long = Budget::Long;
        let st = Tree::Main.call(cfg, &["status", "--json"], long.status_timeout(), long);
        if st.success() && user_stopped(&st.stdout, id) {
            return Ok(RowRestart::Skipped);
        }
        let mut o = Tree::Main.call(
            cfg,
            &["restart", id, "--keep-stopped", "--json"],
            Duration::from_secs(150),
            long,
        );
        if o.code == Some(64) {
            o = Tree::Main.call(
                cfg,
                &["restart", id, "--json"],
                Duration::from_secs(150),
                long,
            );
        }
        let doc = json::parse(o.stdout.trim()).ok();
        let ok = doc
            .as_ref()
            .and_then(|d| d.get("ok").and_then(Value::as_bool))
            == Some(true);
        // A new supervisor that kept the row stopped says so: `{ok:true, skipped:...}`.
        let skipped = doc
            .as_ref()
            .and_then(|d| d.get("skipped"))
            .is_some_and(|v| !matches!(v, Value::Null) && v.as_bool() != Some(false));
        if o.success() && ok && skipped {
            Ok(RowRestart::Skipped)
        } else if o.success() && ok {
            Ok(RowRestart::Restarted)
        } else {
            Err(format!(
                "bold-sup restart {id}: {} {}",
                o.why(),
                o.stderr_tail()
            ))
        }
    }

    fn verify(&self) -> Vec<VerifyLine> {
        verify_all(self.ctx)
    }
    fn verify_modules(&self) -> Vec<VerifyLine> {
        modrun::judged_all(&self.ctx.cfg, &txn::read_preset(self.ctx))
    }
    fn verify_apps(&self) -> Vec<VerifyLine> {
        applines::verify_lines_with(&self.ctx.cfg, Budget::Long)
    }
    fn just_started(&self) -> bool {
        crate::restart::just_started(&self.ctx.cfg)
    }
    fn verify_root_rows(&self) -> Vec<VerifyLine> {
        crate::rootsup::verify_lines_with(&self.ctx.cfg, Budget::Long)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    /// Round-7 review, Astra N2, second point (2026-12-14): health and the rollback read the rows through
    /// `RealHost::rows`. With a 6 s `launchctl print` (a loaded Mac, a healthy supervisor) the 5 s one-try budget
    /// failed every read, and health rolled a healthy candidate back ("the supervisor does not answer"). The update's
    /// reads have the long budget now.
    #[test]
    fn update_row_reads_survive_a_six_second_print() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bhd-n2-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let exe = |name: &str, body: &str| {
            let p = root.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.sup_exe = exe(
            "fake-sup",
            "#!/bin/sh\necho '{\"ok\":true,\"children\":[{\"id\":\"demo\",\"state\":\"running\",\"pid\":77}]}'\n",
        );
        cfg.launchctl = exe(
            "slow-launchctl",
            "#!/bin/sh\n/bin/sleep 6\nprintf 'system/co.boldos.supd = {\\n\\tstate = running\\n\\tpid = 4321\\n}\\n'\n",
        );
        cfg.sup_judge = true;
        let ctx = Ctx::open(cfg).unwrap();
        let host = RealHost { ctx: &ctx };
        let rows = host
            .rows()
            .expect("a 6 s print must not fail the update's read");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, Some(77));
        // Negative control: a read that only reports keeps the short budget and fails on the same print, so the read
        // above passed because of its budget.
        assert!(crate::apptree::sup_children(&ctx.cfg).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round-8 review (2026-12-14): health also reads the rows through `RealHost::verify` (`verify_all`, then
    /// `applines::verify_lines`). That read had the 5 s, one-try budget, so a 6 s print made every installed app's row line
    /// `no_supervisor` and health could roll a healthy candidate back. It has the long budget now.
    #[test]
    fn health_verify_reads_the_rows_on_a_six_second_print() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bhd-r8-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/receipts")).unwrap();
        std::fs::create_dir_all(root.join("catalog")).unwrap();
        std::fs::write(
            root.join("catalog/catalog.json"),
            r#"{"format":1,"apps":[
 {"format":1,"id":"demo","name":"Demo","summary":"A row app","tier":"verified","component":null,"bundled":null,
  "data":[],"ports":[12000],
  "rows":[{"id":"demo","kind":"server","managed":"sup","expect":"up","port":12000,"run":["${bin}/bold-x"],"ready":{"port":12000}}],
  "session_agent":null}
]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("state/receipts/app-demo.json"),
            "{\"v\":1,\"kind\":\"app\",\"id\":\"demo\"}\n",
        )
        .unwrap();
        let exe = |name: &str, body: &str| {
            let p = root.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.catalog = root.join("catalog");
        cfg.sup_exe = exe(
            "fake-sup",
            "#!/bin/sh\necho '{\"ok\":true,\"children\":[{\"id\":\"demo\",\"state\":\"running\",\"pid\":77}]}'\n",
        );
        cfg.launchctl = exe(
            "slow-launchctl",
            "#!/bin/sh\n/bin/sleep 6\nprintf 'system/co.boldos.supd = {\\n\\tstate = running\\n\\tpid = 4321\\n}\\n'\n",
        );
        cfg.sup_judge = true;
        let ctx = Ctx::open(cfg).unwrap();
        let host = RealHost { ctx: &ctx };
        let got = |lines: Vec<VerifyLine>| {
            lines
                .into_iter()
                .find(|l| l.module == "apps" && l.check == "row.demo")
                .map(|l| l.got)
        };
        assert_eq!(got(host.verify()).as_deref(), Some("running"));
        // Negative control: `boldos verify` keeps the short read, and on the same print the row reads no_supervisor.
        assert_eq!(
            got(applines::verify_lines(&ctx.cfg)).as_deref(),
            Some("no_supervisor")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An app that runs as its own user has its row in the apps tree, which `Host::rows` does not read. A stop a person
    /// asked for during the switch is excused there too: it rolled a good release back and marked it bad.
    #[test]
    fn a_requested_stop_of_an_apps_tree_row_is_not_a_health_failure() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("bhd-apps-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/receipts")).unwrap();
        std::fs::create_dir_all(root.join("catalog")).unwrap();
        std::fs::write(
            root.join("catalog/catalog.json"),
            r#"{"format":1,"apps":[
 {"format":1,"id":"demo","name":"Demo","summary":"A row app","tier":"verified","component":null,"bundled":null,
  "data":[],"ports":[12000],
  "rows":[{"id":"demo","kind":"server","managed":"sup","expect":"up","port":12000,"run":["${bin}/bold-x"],"ready":{"port":12000}}],
  "session_agent":null}
]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("state/receipts/app-demo.json"),
            r#"{"v":1,"kind":"app","id":"demo","runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#,
        )
        .unwrap();
        let mut cfg = Config::under(&root, std::path::Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.catalog = root.join("catalog");
        cfg.sup_exe = root.join("fake-sup");
        let ctx = Ctx::open(cfg).unwrap();
        let host = RealHost { ctx: &ctx };
        // Is the row red in health, with the apps tree's row in `state` and these requested stops?
        let red = |state: &str, requested: &[&str]| {
            std::fs::write(
                &ctx.cfg.sup_exe,
                format!(
                    "#!/bin/sh\ncase \"$*\" in *'--tree apps'*) k='{{\"id\":\"demo\",\"state\":\"{state}\"}}' ;; esac\n\
                     echo \"{{\\\"ok\\\":true,\\\"children\\\":[$k]}}\"\n"
                ),
            )
            .unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&ctx.cfg.sup_exe, mode).unwrap();
            let seen = switch::Seen {
                me: Proc::default(),
                web: None,
                moved: Vec::new(),
                rows: host.rows(),
                verify: host.verify(),
                requested: requested.iter().map(|r| r.to_string()).collect(),
            };
            assert!(
                seen.rows.as_ref().unwrap().is_empty(),
                "the main tree has no row"
            );
            switch::problems(&ctx.cfg, &switch::Open::default(), &seen, false)
                .into_iter()
                .find(|p| p.contains("apps.row.demo"))
        };
        assert_eq!(red("stopped", &["demo"]), None);
        // Negative controls: no person asked for it, or it is not stopped.
        let why = |got: &str| Some(format!("verify apps.row.demo: want running got {got}"));
        assert_eq!(red("stopped", &[]), why("stopped"));
        assert_eq!(red("failed", &["demo"]), why("failed"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
