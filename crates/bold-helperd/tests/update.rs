//! The update path over a fake release tree: fake curl, pkgutil, installer, codesign, launchctl, ps and lsof
//! (sh scripts that only touch the temp directory), and a fake `Host` for the processes. No test runs the
//! real installer, pkgutil, launchctl or sudo. The time knobs are seconds, so the soak is one second.
//!
//! The feed's signature is real: the rig signs `feed.json` ad hoc (`codesign -s - --detached`), and the fake codesign
//! hands `--verify --detached` to `/usr/bin/codesign` (macOS only, like the rest of this workspace). An ad-hoc
//! signature has no certificate, so it cannot meet the Developer ID requirement; the rig sets the test-only
//! `Config::feed_requirement` to one it meets (`identifier "<FEED_ID>"`), and one test puts the real one back.

use bold_helperd::switch::{self, End, Host, Mode, Proc, Row, RowRestart};
use bold_helperd::{host, prune, update, update_status, Config, Ctx};
use bold_proto::json::Value;
use bold_proto::{ExitCode, VerifyLine};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static N: AtomicU32 = AtomicU32::new(0);
const TEAM: &str = "ABCDE12345";
/// The identifier of the rig's ad-hoc feed signature, and the test requirement that names it.
const FEED_ID: &str = "test.boldos.feed";

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Rig {
    root: PathBuf,
    cfg: Config,
}

/// A `sysctl` that says: this Mac started `up_s` seconds ago.
fn started(up_s: i64) -> String {
    let boot = bold_proto::time::now_ms() / 1000 - up_s;
    format!("echo '{{ sec = {boot}, usec = 0 }}'\n")
}

impl Rig {
    fn new() -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bup{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state", "modules", "staging", "fake", "BoldOS/anchor"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let f = root.join("fake");
        let r = root.display();
        script(
            &f.join("launchctl"),
            // `print` shows `lc.print` when a test wrote one (a job with a pid), else nothing (no pid).
            // A booted-out job (`out.<label>`) is gone for `print` (exit 113) once its countdown, copied from
            // `slow.<label>` (default 0), has run out: each `print` or `bootstrap` of it until then is one tick, a
            // `print` still finds it and a `bootstrap` fails, like launchd while the old program is still exiting.
            // A `bootstrap` of a plist holding the text in `bootstrap.reject` fails.
            // `print.fail` holds an exit code that every `print` answers (launchctl itself in trouble).
            // A `kickstart` of a job that is gone fails with 113, like launchd: it cannot load one.
            &format!(
                "echo \"$*\" >> '{r}/launchctl.log'\n\
                 case \"$1\" in\n\
                 kickstart) for l; do :; done; l=${{l##*/}}\n\
                   [ -f '{r}/out.'$l ] && [ \"$(cat '{r}/out.'$l)\" -le 0 ] && {{ echo 'Could not find service in domain for system' >&2; exit 113; }} ;;\n\
                 bootout) l=${{2##*/}}; cp '{r}/slow.'$l '{r}/out.'$l 2>/dev/null || echo 0 > '{r}/out.'$l ;;\n\
                 print|bootstrap)\n\
                   [ \"$1\" = print ] && [ -f '{r}/print.fail' ] && exit \"$(cat '{r}/print.fail')\"\n\
                   if [ \"$1\" = print ]; then l=${{2##*/}}; else l=${{3##*/}}; l=${{l%.plist}}; fi\n\
                   if [ -f '{r}/out.'$l ]; then\n\
                     c=$(cat '{r}/out.'$l)\n\
                     if [ \"$c\" -gt 0 ]; then echo $((c - 1)) > '{r}/out.'$l; [ \"$1\" = print ] && exit 0; echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; fi\n\
                     [ \"$1\" = print ] && exit 113\n\
                   fi\n\
                   if [ \"$1\" = bootstrap ]; then\n\
                     [ -f '{r}/bootstrap.reject' ] && grep -qF \"$(cat '{r}/bootstrap.reject')\" \"$3\" && {{ echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; }}\n\
                     rm -f '{r}/out.'$l\n\
                   fi\n\
                   [ \"$1\" = print ] && [ -f '{r}/lc.print' ] && cat '{r}/lc.print' ;;\n\
                 esac\n\
                 exit 0\n"
            ),
        );
        script(&f.join("sysctl"), &started(3600));
        script(
            &f.join("codesign"),
            &format!("case \"$*\" in *--detached*) exec /usr/bin/codesign \"$@\";; esac\n\
                      [ \"$1\" = -dv ] && echo \"TeamIdentifier=$(cat '{r}/codesign.team')\" >&2\nexit 0\n"),
        );
        // `--expand <pkg> <dir>` lays out what a product pkg expands to, for the version in `pkg.version`.
        let ns = bold_proto::paths::NAMESPACE;
        script(
            &f.join("pkgutil"),
            &format!(
                "if [ \"$1\" = --expand ]; then echo \"$*\" >> '{r}/expand.log'; v=$(cat '{r}/pkg.version'); mkdir \"$3\" || exit 1\n\
                 mkdir \"$3/boldos-component.pkg\"\n\
                 echo \"<pkg-ref id=\\\"{ns}.release.$v\\\"/><pkg-ref id=\\\"{ns}.release.$v\\\" version=\\\"$v\\\">#boldos-component.pkg</pkg-ref>\" > \"$3/Distribution\"\n\
                 echo \"<pkg-info identifier=\\\"{ns}.release.$v\\\" version=\\\"$v\\\" auth=\\\"root\\\">\" > \"$3/boldos-component.pkg/PackageInfo\"\n\
                 exit 0; fi\ncat '{r}/pkgutil.out'\n"
            ),
        );
        script(
            &f.join("curl"),
            &format!(
                "[ \"$1\" = -q ] || exit 9\necho \"$*\" >> '{r}/curl.log'\nout=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=$2; last=$1; shift; done\n\
                 if [ -z \"$out\" ]; then cat '{r}/feed.json'; else case \"$last\" in *.sig) cp '{r}/feed.json.sig' \"$out\";; *) cp '{r}/pkg.bin' \"$out\";; esac; fi\n"
            ),
        );
        // The Installer's payload plus the postinstall's staging, as one fake.
        script(
            &f.join("installer"),
            &format!("echo \"$*\" >> '{r}/installer.log'\nv=$(cat '{r}/installer.version')\nmkdir -p '{r}/BoldOS/releases/'$v/bin\n\
                      echo $v > '{r}/BoldOS/releases/'$v/VERSION\nfor b in bold-helperd bold-web bold-canary; do echo \"$b $v\" > '{r}/BoldOS/releases/'$v/bin/$b; done\n\
                      echo sup > '{r}/BoldOS/releases/'$v/bin/bold-sup\n\
                      mkdir -p '{r}/BoldOS/releases/'$v/libexec/s6/bin\n\
                      for b in s6-supervise s6-log; do echo \"$b v1\" > '{r}/BoldOS/releases/'$v/libexec/s6/bin/$b; done\n"),
        );
        script(
            &f.join("ps"),
            &format!("echo /sbin/launchd; cat '{r}/ps.out' 2>/dev/null\n"),
        );
        // The supervisor client: `ollama` reads `<root>/ollama.state` (default running); stop and start set it.
        script(
            &f.join("bold-sup"),
            &format!("echo \"$*\" >> '{r}/sup.log'\ncase \"$1\" in\n  status) printf '{{\"ok\":true,\"children\":[{{\"id\":\"ollama\",\"state\":\"%s\"}}]}}\\n' \"$(cat '{r}/ollama.state' 2>/dev/null || echo running)\";;\n  stop) echo stopped > '{r}/'\"$2\".state; echo '{{\"ok\":true}}';;\n  start|restart) echo running > '{r}/'\"$2\".state; echo '{{\"ok\":true}}';;\nesac\nexit 0\n"),
        );
        script(&f.join("lsof"), "exit 1\n");
        // plutil -lint: an empty file or one with no `<plist` fails; a file naming the supervisor binary fails when
        // `plutil.fail` exists (a write that cannot lint).
        script(
            &f.join("plutil"),
            &format!("[ -s \"$2\" ] && grep -q '<plist' \"$2\" || exit 1\n[ -e '{r}/plutil.fail' ] && grep -q bold-sup \"$2\" && exit 1\nexit 0\n"),
        );
        std::fs::write(root.join("codesign.team"), TEAM).unwrap();
        let mut cfg = Config::under(&root, &root.join("modules"));
        cfg.test_mode = true;
        cfg.boldos_root = root.join("BoldOS");
        cfg.staging = root.join("staging");
        cfg.launchctl = f.join("launchctl");
        cfg.sysctl = f.join("sysctl");
        cfg.codesign = f.join("codesign");
        cfg.pkgutil = f.join("pkgutil");
        cfg.curl = f.join("curl");
        cfg.installer = f.join("installer");
        cfg.ps = f.join("ps");
        cfg.lsof = f.join("lsof");
        cfg.plutil = f.join("plutil");
        cfg.sup_exe = f.join("bold-sup");
        cfg.svc_settle = Duration::from_millis(600);
        (cfg.owner_uid, cfg.web_uid, cfg.ctl_gid) = (Some(501), Some(301), Some(302));
        (cfg.svc_uid, cfg.svc_gid) = (Some(303), Some(4294967294));
        cfg.update_soak = Duration::from_secs(1);
        cfg.update_health = Duration::from_secs(1);
        cfg.update_return = Duration::from_secs(1);
        cfg.feed_requirement = Some(format!("identifier \"{FEED_ID}\""));
        std::fs::write(root.join("BoldOS/anchor/team_id"), format!("{TEAM}\n")).unwrap();
        std::fs::write(
            root.join("BoldOS/anchor/feed_url"),
            "https://example.com/feed.json\n",
        )
        .unwrap();
        let rig = Rig { root, cfg };
        rig.release("0.1.0");
        std::os::unix::fs::symlink("releases/0.1.0", rig.boldos().join("current")).unwrap();
        rig
    }
    fn boldos(&self) -> PathBuf {
        self.root.join("BoldOS")
    }
    fn release(&self, v: &str) {
        let d = self.boldos().join("releases").join(v).join("bin");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.parent().unwrap().join("VERSION"), format!("{v}\n")).unwrap();
        for b in ["bold-helperd", "bold-web", "bold-canary"] {
            std::fs::write(d.join(b), format!("{b} {v}\n")).unwrap();
        }
        std::fs::write(d.join("bold-sup"), "sup\n").unwrap();
        let s6 = d.parent().unwrap().join("libexec/s6/bin");
        std::fs::create_dir_all(&s6).unwrap();
        for b in ["s6-supervise", "s6-log"] {
            std::fs::write(s6.join(b), format!("{b} v1\n")).unwrap();
        }
    }
    fn exe(&self, v: &str, bin: &str) -> String {
        self.boldos()
            .join("releases")
            .join(v)
            .join("bin")
            .join(bin)
            .to_string_lossy()
            .into_owned()
    }
    fn ctx(&self) -> Ctx {
        Ctx::open(self.cfg.clone()).unwrap()
    }
    fn current(&self) -> String {
        switch::target_of(&self.cfg, "current").unwrap_or_default()
    }
    fn status(&self) -> Value {
        update_status::summary(&self.cfg)
    }
    fn plist(&self) -> PathBuf {
        self.cfg
            .launch_daemons
            .join(format!("{}.plist", self.cfg.update_label))
    }
    fn journal(&self) -> String {
        let dir = switch::journal_dir(&self.cfg);
        let mut out = String::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            out.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
        out
    }
    fn feed(&self, v: &str, pkg: &[u8]) {
        std::fs::write(self.root.join("pkg.bin"), pkg).unwrap();
        let mut h = bold_helperd::crypto::Sha256::default();
        h.update(pkg);
        let sha = bold_helperd::crypto::hex(&h.finish());
        std::fs::write(
            self.root.join("feed.releases"),
            format!(
                r#"[{{"version":"{v}","url":"https://example.com/BoldOS-{v}{}","sha256":"{sha}","size":{}}}]"#,
                if cfg!(target_arch = "x86_64") {
                    "-intel.pkg"
                } else {
                    ".pkg"
                },
                pkg.len()
            ),
        )
        .unwrap();
        let now = bold_proto::time::now_ms() / 1000;
        self.sign_feed(now - 60, now + 30 * 86_400);
        std::fs::write(self.root.join("installer.version"), v).unwrap();
        std::fs::write(self.root.join("pkg.version"), v).unwrap();
        self.pkgutil(TEAM);
    }
    /// Write `feed.json` with these signed times and sign it ad hoc (`feed.json.sig`, served beside it).
    fn sign_feed(&self, generated_at: i64, expires_at: i64) {
        let releases = std::fs::read_to_string(self.root.join("feed.releases")).unwrap();
        let feed = self.root.join("feed.json");
        std::fs::write(
            &feed,
            format!(
                r#"{{"format":"boldos.feed/1","channel":"stable","generated_at":{generated_at},"expires_at":{expires_at},"releases":{releases}}}"#
            ),
        )
        .unwrap();
        let sig = self.root.join("feed.json.sig");
        let _ = std::fs::remove_file(&sig);
        let o = std::process::Command::new("/usr/bin/codesign")
            .args(["-s", "-", "-i", FEED_ID, "--detached"])
            .arg(&sig)
            .arg(&feed)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
    fn pkgutil(&self, team: &str) {
        std::fs::write(
            self.root.join("pkgutil.out"),
            format!("Package \"x.pkg\":\n   Status: signed by a developer certificate issued by Apple for distribution\n   Certificate Chain:\n    1. Developer ID Installer: Someone ({team})\n"),
        )
        .unwrap();
    }
    fn stage(&self, v: &str) {
        self.release(v);
        std::fs::write(
            self.cfg.state.join("staged.json"),
            format!(r#"{{"v":1,"version":"{v}"}}"#),
        )
        .unwrap();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // A test that made the release root read-only (a full disk refusing the links) may have panicked first.
        let _ = std::fs::set_permissions(self.boldos(), std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The processes. A restart gives a new pid and runs from wherever `current` points at that moment.
struct Fake {
    boldos: PathBuf,
    s: Mutex<St>,
}

struct St {
    me: Proc,
    web: Proc,
    supd: Proc,
    rows: Vec<Row>,
    restarts: Vec<String>,
    me_restarts: u32,
    /// `reload_daemon` calls (name) and `reload_me` calls.
    reloads: Vec<String>,
    me_reloads: u32,
    red: bool,
    /// `power.sleep` reads this value when `red` (`10` when `None`): the owner moved it again.
    red_got: Option<&'static str>,
    /// More lines of `verify`, each `(module, check, want, got)`.
    more: Vec<(&'static str, &'static str, &'static str, &'static str)>,
    /// The state of the root tree's `battery` row, when the test has one.
    root_row: Option<&'static str>,
    just_started: bool,
    /// The feed's server does not answer.
    offline: bool,
    /// `power.disksleep` is red: a line that is red only after the switch, next to an older one.
    disk_red: bool,
    /// The lifeboat's process, when the rig has one (launchd shows no pid otherwise).
    lifeboat: Option<Proc>,
    /// The root and apps supervisors, when the test runs them (launchd shows no pid otherwise).
    trees: Vec<(&'static str, Proc)>,
    /// Daemons whose `kickstart -k` fails as in launchd's throttle window ("timed out"); web is then down.
    kick_fails: Vec<String>,
    /// With a failed kick: launchd starts the daemon by itself after its throttle (KeepAlive).
    respawns: bool,
    /// `start_daemon` (a plain kickstart) starts the daemon.
    start_works: bool,
    /// `daemon("web")` shows no pid (it sits in its throttle) until it is started again.
    web_down: bool,
    /// `restart_row` fails.
    row_fails: bool,
    /// Rows the supervisor marks `userStopped`: `restart_row` skips them (`RowRestart::Skipped`) and their process is
    /// gone from then on, unless they are also in `live_stopped` (a stop that failed: the process still runs).
    user_stopped: Vec<String>,
    live_stopped: Vec<String>,
    /// How a stop that took reads afterwards: `None` is `stopped` with no pid; `Some("unknown")` is s6's unreadable
    /// status (no pid, the process may run); `Some("gone")` drops the row from the supervisor's answer.
    stop_reads: Option<&'static str>,
    /// What holds a skipped row stopped afterwards: `Some("user")` (`userStopped`), `Some("drained")` (an owner's
    /// `bold-sup drain`), `None` (neither flag set).
    stop_held: Option<&'static str>,
    /// `rows()` fails (no answer from the supervisor).
    rows_fail: bool,
    /// `rows()` fails this many more times, then answers (a supervisor whose socket comes up after a restart).
    rows_fail_n: u32,
    /// Each daemon restart sets `rows_fail_n` to this (supd's socket is not up yet right after it).
    rows_fail_after_restart: u32,
    /// `verify` calls so far, and (call number, file, text): write that file at that call (a request that lands
    /// while a health check runs).
    verifies: u32,
    write_at_verify: Option<(u32, PathBuf, String)>,
    /// A failed kick also makes this directory read-only (a full disk that then refuses the links back).
    freeze_on_kick_fail: Option<PathBuf>,
}

impl Fake {
    fn new(rig: &Rig, me_version: &str, me_pid: u32) -> Fake {
        Fake {
            boldos: rig.boldos(),
            s: Mutex::new(St {
                me: Proc {
                    pid: me_pid,
                    exe: rig.exe(me_version, "bold-helperd"),
                },
                web: Proc {
                    pid: 20,
                    exe: rig.exe("0.1.0", "bold-web"),
                },
                supd: Proc {
                    pid: 25,
                    exe: rig.exe("0.1.0", "bold-sup"),
                },
                rows: vec![
                    Row {
                        id: "canary".into(),
                        pid: Some(30),
                        exe: Some(rig.exe("0.1.0", "bold-canary")),
                        state: Some("running".into()),
                        user_stopped: false,
                        drained: false,
                    },
                    // Runs a release file whose bytes did not change: it is not restarted.
                    Row {
                        id: "same".into(),
                        pid: Some(35),
                        exe: Some(rig.exe("0.1.0", "bold-sup")),
                        state: Some("running".into()),
                        user_stopped: false,
                        drained: false,
                    },
                    Row {
                        id: "ollama".into(),
                        pid: Some(40),
                        exe: Some("/Library/BoldOS/components/ollama/1/ollama".into()),
                        state: Some("running".into()),
                        user_stopped: false,
                        drained: false,
                    },
                ],
                restarts: vec![],
                me_restarts: 0,
                reloads: vec![],
                me_reloads: 0,
                red: false,
                red_got: None,
                more: Vec::new(),
                root_row: None,
                just_started: false,
                offline: false,
                disk_red: false,
                lifeboat: None,
                trees: vec![],
                kick_fails: vec![],
                respawns: false,
                start_works: true,
                web_down: false,
                row_fails: false,
                user_stopped: vec![],
                live_stopped: vec![],
                stop_reads: None,
                stop_held: None,
                rows_fail: false,
                rows_fail_n: 0,
                rows_fail_after_restart: 0,
                verifies: 0,
                write_at_verify: None,
                freeze_on_kick_fail: None,
            }),
        }
    }
    fn running(&self, bin: &str) -> String {
        let t = std::fs::read_link(self.boldos.join("current")).unwrap();
        self.boldos
            .join(t)
            .join("bin")
            .join(bin)
            .to_string_lossy()
            .into_owned()
    }
    /// The `ollama` row's verdict, as the fake supervisor client keeps it.
    fn ollama_state(&self) -> String {
        let f = self.boldos.parent().unwrap().join("ollama.state");
        std::fs::read_to_string(f)
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|_| "running".into())
    }
    /// Carry the web and row processes over to the next helperd (they outlive it).
    fn successor(self, me_version: &str, me_pid: u32, rig: &Rig) -> Fake {
        let s = self.s.into_inner().unwrap();
        Fake {
            boldos: self.boldos,
            s: Mutex::new(St {
                me: Proc {
                    pid: me_pid,
                    exe: rig.exe(me_version, "bold-helperd"),
                },
                restarts: vec![],
                me_restarts: 0,
                reloads: vec![],
                me_reloads: 0,
                ..s
            }),
        }
    }
}

impl Host for Fake {
    fn me(&self) -> Proc {
        self.s.lock().unwrap().me.clone()
    }
    fn daemon(&self, name: &str) -> Option<Proc> {
        let s = self.s.lock().unwrap();
        match name {
            "web" if s.web_down => None,
            "web" => Some(s.web.clone()),
            "supd" => Some(s.supd.clone()),
            "lifeboat" => s.lifeboat.clone(),
            _ => s.trees.iter().find(|t| t.0 == name).map(|t| t.1.clone()),
        }
    }
    fn loaded(&self, name: &str) -> bool {
        self.daemon(name).is_some()
    }
    fn ensure_loaded(&self, _name: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn restart_daemon(&self, name: &str) -> Result<(), String> {
        let (web, lb) = (self.running("bold-web"), self.running("bold-lifeboat"));
        let sup = self.running("bold-sup");
        let mut s = self.s.lock().unwrap();
        s.restarts.push(name.to_string());
        if name == "supd" {
            s.supd = Proc {
                pid: s.supd.pid + 1000,
                exe: sup,
            };
        } else if let Some(name) = ["rootsupd", "appsupd"].into_iter().find(|n| *n == name) {
            let old = s.trees.iter().position(|t| t.0 == name);
            let pid = old.map_or(60, |i| s.trees.swap_remove(i).1.pid) + 1000;
            s.trees.push((name, Proc { pid, exe: sup }));
        }
        s.rows_fail_n = s.rows_fail_after_restart;
        if s.kick_fails.iter().any(|n| n == name) {
            if let Some(d) = &s.freeze_on_kick_fail {
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o555)).unwrap();
            }
            // launchd killed it and holds the respawn for its throttle: back by itself, or down until started.
            if s.respawns {
                s.web_down = false;
                s.web = Proc {
                    pid: s.web.pid + 1000,
                    exe: web,
                };
            } else {
                s.web_down = true;
            }
            return Err("launchctl kickstart timed out".into());
        }
        if name == "web" {
            s.web_down = false;
            s.web = Proc {
                pid: s.web.pid + 1000,
                exe: web,
            };
        }
        if name == "lifeboat" {
            let pid = s.lifeboat.as_ref().map_or(50, |p| p.pid + 1000);
            s.lifeboat = Some(Proc { pid, exe: lb });
        }
        Ok(())
    }
    fn start_daemon(&self, name: &str) -> Result<(), String> {
        let web = self.running("bold-web");
        let mut s = self.s.lock().unwrap();
        s.restarts.push(format!("start {name}"));
        if !s.start_works {
            return Err("not started".into());
        }
        if name == "web" && s.web_down {
            s.web_down = false;
            s.web = Proc {
                pid: s.web.pid + 1000,
                exe: web,
            };
        }
        Ok(())
    }
    fn reload_daemon(&self, name: &str) -> Result<(), String> {
        self.s.lock().unwrap().reloads.push(name.to_string());
        self.restart_daemon(name)?;
        let mut s = self.s.lock().unwrap();
        s.restarts.pop();
        Ok(())
    }
    fn restart_supervisor_clean(&self, reload: bool) -> Result<(), String> {
        let exe = self.running("bold-sup");
        let mut s = self.s.lock().unwrap();
        if reload {
            s.reloads.push("supd".to_string());
        }
        s.restarts.push("supd clean".to_string());
        s.rows_fail_n = s.rows_fail_after_restart;
        s.supd = Proc {
            pid: s.supd.pid + 1000,
            exe,
        };
        Ok(())
    }
    fn restart_me(&self) {
        self.s.lock().unwrap().me_restarts += 1;
    }
    fn reload_me(&self) {
        self.s.lock().unwrap().me_reloads += 1;
    }
    fn rows(&self) -> Result<Vec<Row>, String> {
        {
            let mut s = self.s.lock().unwrap();
            if s.rows_fail_n > 0 {
                s.rows_fail_n -= 1;
                return Err("bold-sup status: no answer".into());
            }
        }
        if self.s.lock().unwrap().rows_fail {
            return Err("bold-sup status: no answer".into());
        }
        let mut rows = self.s.lock().unwrap().rows.clone();
        let st = self.ollama_state();
        if let Some(r) = rows.iter_mut().find(|r| r.id == "ollama") {
            if st != "running" {
                r.pid = None;
            }
            r.state = Some(st);
        }
        Ok(rows)
    }
    fn restart_row(&self, id: &str) -> Result<RowRestart, String> {
        let exe = self.running("bold-canary");
        let mut s = self.s.lock().unwrap();
        if s.user_stopped.iter().any(|u| u == id) {
            s.restarts.push(format!("skip row {id}"));
            // The person's stop took (the process is gone), unless it is a stop that failed.
            if !s.live_stopped.iter().any(|u| u == id) {
                match s.stop_reads {
                    Some("gone") => s.rows.retain(|r| r.id != id),
                    reads => {
                        let st = reads.unwrap_or("stopped").to_string();
                        let held = s.stop_held;
                        if let Some(r) = s.rows.iter_mut().find(|r| r.id == id) {
                            (r.pid, r.exe, r.state) = (None, None, Some(st));
                            r.user_stopped = held == Some("user");
                            r.drained = held == Some("drained");
                        }
                    }
                }
            }
            return Ok(RowRestart::Skipped);
        }
        s.restarts.push(format!("row {id}"));
        if s.row_fails {
            return Err("bold-sup restart: no answer".into());
        }
        if let Some(r) = s.rows.iter_mut().find(|r| r.id == id) {
            r.pid = r.pid.map(|p| p + 1000);
            r.exe = Some(exe);
        }
        Ok(RowRestart::Restarted)
    }
    fn verify(&self) -> Vec<VerifyLine> {
        {
            let mut s = self.s.lock().unwrap();
            s.verifies += 1;
            if let Some((n, f, text)) = &s.write_at_verify {
                if *n == s.verifies {
                    std::fs::write(f, text).unwrap();
                }
            }
        }
        let mut lines = self.verify_modules();
        let st = self.ollama_state();
        let line = |module: &str, check: &str, want: &str, got: &str| VerifyLine {
            module: module.into(),
            check: check.into(),
            want: want.into(),
            got: got.into(),
            ok: want == got,
            detail: String::new(),
            ..Default::default()
        };
        let canary = if st == "running" { "pass" } else { "fail" };
        lines.push(line("apps", "row.ollama", "running", &st));
        lines.push(line("survive", "canary.ollama", "pass", canary));
        for (m, c, w, g) in &self.s.lock().unwrap().more {
            lines.push(line(m, c, w, g));
        }
        lines
    }
    fn verify_root_rows(&self) -> Vec<VerifyLine> {
        let got = self.s.lock().unwrap().root_row;
        let line = |state| {
            let (g, why) = match state {
                "load gate" => ("waiting", "load gate: load 9.0 of 8"),
                other => (other, ""),
            };
            VerifyLine::new(
                "services",
                "root.row.battery",
                "running",
                g,
                g == "running",
                why,
            )
        };
        got.map(line).into_iter().collect()
    }
    fn verify_apps(&self) -> Vec<VerifyLine> {
        let mut lines = self.verify();
        lines.retain(|l| l.module == "apps");
        self.s.lock().unwrap().verifies -= 1;
        lines
    }
    fn online(&self) -> bool {
        !self.s.lock().unwrap().offline
    }
    fn just_started(&self) -> bool {
        self.s.lock().unwrap().just_started
    }
    fn verify_modules(&self) -> Vec<VerifyLine> {
        let (red, red_got, disk_red) = {
            let s = self.s.lock().unwrap();
            (s.red, s.red_got, s.disk_red)
        };
        let line = |check: &str, want: &str, got: &str| VerifyLine {
            module: "power".into(),
            check: check.into(),
            want: want.into(),
            got: got.into(),
            ok: want == got,
            detail: String::new(),
            ..Default::default()
        };
        let sleep = if red { red_got.unwrap_or("10") } else { "0" };
        vec![
            line("sleep", "0", sleep),
            line("disksleep", "10", if disk_red { "0" } else { "10" }),
        ]
    }
}

/// Review r2, Astra #27: when the package work directory could not be made (a volume that has just filled), the `?`
/// returned before the download was removed, so the package stayed on the already full volume.
#[test]
fn a_package_dir_that_cannot_be_made_still_removes_the_download() {
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let ctx = rig.ctx();
    let pkg_dir = bold_helperd::layout::dir(&rig.cfg).join("pkg");
    std::fs::create_dir_all(pkg_dir.parent().unwrap()).unwrap();
    std::fs::write(&pkg_dir, "not a directory").unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, _) = update::apply(&ctx, &old, "t-up-27");
    assert_ne!(code, ExitCode::Ok);
    let dl = rig.cfg.staging.join("boldos-0.2.0.pkg.download");
    assert!(!dl.exists(), "the download is gone");
    // Negative control: the download did happen (curl ran) before the refusal.
    assert!(std::fs::read_to_string(rig.root.join("curl.log"))
        .unwrap_or_default()
        .contains("--output"));
}

#[test]
fn a_check_keeps_the_offered_notes_until_nothing_is_offered() {
    let rig = Rig::new();
    let offer = |v: &str| {
        rig.feed(v, b"a signed pkg");
        let list = rig.root.join("feed.releases");
        let one = std::fs::read_to_string(&list).unwrap();
        let noted = one.replace("}]", r#","notes":"keep:\n\u001b[31mred"}]"#);
        std::fs::write(&list, noted).unwrap();
        let now = bold_proto::time::now_ms() / 1000;
        rig.sign_feed(now - 30, now + 86_400);
    };
    offer("0.2.0");
    let ctx = rig.ctx();
    let (_, env) = update::check(&ctx);
    let data = env.data.unwrap();
    assert_eq!(data.str_of("offered").as_deref(), Some("0.2.0"));
    assert_eq!(data.str_of("notes").as_deref(), Some("keep:\nred"));
    // `status` leaves them out: they are long, and `update` shows them.
    let status = call(&ctx, "status", Value::Obj(vec![])).envelope.data;
    let update = status.unwrap().field("update").cloned().unwrap();
    assert_eq!(update.str_of("offered").as_deref(), Some("0.2.0"));
    assert_eq!(update.get("notes"), None);
    // The installed version offers nothing: the old notes go.
    offer("0.1.0");
    let (_, env) = update::check(&ctx);
    let data = env.data.unwrap();
    assert_eq!(data.str_of("state").as_deref(), Some("current"));
    assert_eq!(data.get("notes"), Some(&Value::Null));
}

#[test]
fn a_good_update_downloads_switches_soaks_and_commits() {
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let ctx = rig.ctx();
    let (code, env) = update::check(&ctx);
    assert_eq!(code, ExitCode::Ok);
    assert_eq!(
        env.data.unwrap().str_of("state").as_deref(),
        Some("available"),
        "an offer above the installed version is never current"
    );
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-up-1");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("outcome").as_deref(),
        Some("switching")
    );
    assert_eq!(rig.current(), "releases/0.2.0");
    assert_eq!(
        switch::target_of(&rig.cfg, "previous").as_deref(),
        Some("releases/0.1.0")
    );
    {
        let s = old.s.lock().unwrap();
        assert_eq!(
            s.restarts,
            ["web", "row canary"],
            "only the changed row; a component row stays"
        );
        assert_eq!(s.me_restarts, 1);
    }
    assert!(
        rig.plist().is_file(),
        "the dead-man is armed during the switch"
    );
    assert!(std::fs::read_to_string(rig.root.join("installer.log"))
        .unwrap()
        .contains("-target /"));
    assert_eq!(rig.status().str_of("state").as_deref(), Some("switching"));

    // launchd starts the new helperd; it finds the open journal and goes on.
    let new = old.successor("0.2.0", 11, &rig);
    let ctx2 = rig.ctx();
    assert_eq!(switch::resume(&ctx2, &new), Some(End::Committed));
    assert_eq!(rig.current(), "releases/0.2.0");
    assert!(!rig.plist().is_file(), "disarmed after the commit");
    let j = rig.journal();
    let order: Vec<&str> = [
        "\"gate\"",
        "\"staged\"",
        "\"arm\"",
        "\"switch\"",
        "\"health-1\"",
        "\"soak\"",
        "\"health-2\"",
        "\"committed\"",
        "\"disarm\"",
    ]
    .into_iter()
    .collect();
    let pos: Vec<usize> = order
        .iter()
        .map(|k| j.find(&format!("\"step\":{k}")).unwrap())
        .collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "journal order: {j}");
    assert!(switch::open_switch(&rig.cfg).is_none());
    let st = rig.status();
    assert_eq!(st.str_of("state").as_deref(), Some("current"));
    assert_eq!(
        st.field("last").and_then(|l| l.str_of("result")).as_deref(),
        Some("committed")
    );
    assert!(switch::bad_versions(&rig.cfg).is_empty());
}

#[test]
fn red_health_rolls_back_and_marks_the_version_bad() {
    let rig = Rig::new();
    rig.stage("0.2.0"); // a double-clicked pkg: postinstall staged it and calls update.apply
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-up-2");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(
        !rig.root.join("installer.log").exists(),
        "a staged release is not downloaded again"
    );

    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(
        rig.current(),
        "releases/0.1.0",
        "the links point back at once"
    );
    assert_eq!(
        new.s.lock().unwrap().me_restarts,
        1,
        "the new helperd hands over to the old one"
    );
    assert_eq!(
        switch::bad_versions(&rig.cfg),
        [bold_helperd::feed::Version(0, 2, 0)]
    );

    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(!rig.plist().is_file());
    let st = rig.status();
    assert_eq!(st.str_of("state").as_deref(), Some("rolled-back"));
    let last = st.field("last").unwrap();
    assert_eq!(last.get("marked_bad").and_then(Value::as_bool), Some(true));
    assert!(last.str_of("why").unwrap().contains("verify power.sleep"));
    // The bad version is never taken again, by either road.
    rig.stage("0.2.0");
    let (code, env) = update::apply(&ctx, &back, "t-up-3");
    assert_eq!(code, ExitCode::RefusedByPolicy, "{:?}", env.error);
    assert_eq!(rig.current(), "releases/0.1.0");
}

/// A switch from a box whose `power.sleep` line was already red (the owner turned display sleep off), then the new
/// helperd's resume. Gives the old and the new fake.
fn switch_with_red_before(rig: &Rig, txn: &str) -> Fake {
    let old = Fake::new(rig, "0.1.0", 10);
    old.s.lock().unwrap().red = true;
    let (code, env) = update::apply(&rig.ctx(), &old, txn);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    old.successor("0.2.0", 11, rig)
}

/// The update was blamed for the owner's own change (2026-12-17): health counted every red verify line and compared
/// nothing with the box before the switch. An owner who changed a power setting got every update rolled back and
/// marked bad. A line red before the switch is now information, not a reason.
#[test]
fn a_line_red_before_the_switch_does_not_roll_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let new = switch_with_red_before(&rig, "t-red-1");
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert_eq!(rig.current(), "releases/0.2.0");
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    // It stays red in verify, and the switch record names it as already red.
    assert!(new
        .verify()
        .iter()
        .any(|l| l.check == "sleep" && l.failed()));
    let j = rig.journal();
    let h1 = j
        .lines()
        .find(|l| l.contains("\"step\":\"health-1\""))
        .unwrap();
    assert!(h1.contains("\"state\":\"ok\""), "{h1}");
    assert!(
        h1.contains("verify power.sleep: want 0 got 10 (already red before the switch)"),
        "{h1}"
    );
}

/// A red line that the switch brought still rolls back and marks the version bad, next to one that was red before.
/// The reason names only the new line.
#[test]
fn a_new_red_line_still_rolls_back_next_to_an_older_one() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let new = switch_with_red_before(&rig, "t-red-2");
    new.s.lock().unwrap().disk_red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(
        switch::bad_versions(&rig.cfg),
        [bold_helperd::feed::Version(0, 2, 0)]
    );
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let st = rig.status();
    let why = st.field("last").and_then(|l| l.str_of("why")).unwrap();
    assert!(why.contains("verify power.disksleep"), "{why}");
    // The copy an app's health report reads: the result, never the reason. Any user may read it.
    let path = bold_helperd::update_status::report_path(&rig.cfg);
    let r = bold_helperd::store::read_json(&path).unwrap();
    let last = r.field("last").unwrap();
    assert_eq!(last.str_of("result").as_deref(), Some("rolled-back"));
    assert_eq!(last.str_of("to").as_deref(), Some("0.2.0"));
    assert!(last.field("why").is_none() && r.field("why").is_none());
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);
    assert!(
        !why.contains("power.sleep"),
        "an older red line is no reason: {why}"
    );
}

/// The owner moved the setting again during the switch (`got` 10, then 30). The line was already away from `want`,
/// and the update does not change module settings, so it is still the owner's: no rollback.
#[test]
fn a_line_red_before_with_another_got_is_still_the_owners() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let new = switch_with_red_before(&rig, "t-red-3");
    new.s.lock().unwrap().red_got = Some("30");
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert!(switch::bad_versions(&rig.cfg).is_empty());
}

type Line = (&'static str, &'static str, &'static str, &'static str);
const BEAT: Line = ("apps", "row.beat", "running", "failed");

/// A switch to 0.2.0 on a box with a timer row `beat` and a service row `srv` (down before the switch when `srv` is
/// `None`), then the new helperd's resume with these lines red. Gives its answer and the new fake.
fn resume_with(
    rig: &Rig,
    txn: &str,
    srv: (Option<u32>, &str),
    red: &[Line],
    offline: bool,
) -> (Option<End>, Fake) {
    let reg = bold_helperd::registry::dir(&rig.cfg);
    std::fs::create_dir_all(&reg).unwrap();
    std::fs::write(
        reg.join("registry.json"),
        r#"{"rows":[{"id":"beat","kind":"timer","run":["/x/beat"]},{"id":"srv","kind":"server","run":["/x/srv"]}]}"#,
    )
    .unwrap();
    let old = Fake::new(rig, "0.1.0", 10);
    // The timer is in the middle of a run at the snapshot, so `down_before` does not cover it.
    for (id, (pid, state)) in [("beat", (Some(69), "running")), ("srv", srv)] {
        old.s.lock().unwrap().rows.push(Row {
            id: id.into(),
            pid,
            exe: pid.map(|_| format!("/x/{id}")),
            state: Some(state.into()),
            user_stopped: false,
            drained: false,
        });
    }
    let (code, env) = update::apply(&rig.ctx(), &old, txn);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, rig);
    {
        let mut s = new.s.lock().unwrap();
        s.more = red.to_vec();
        s.offline = offline;
    }
    (switch::resume(&rig.ctx(), &new), new)
}

fn retry_doc(rig: &Rig) -> Value {
    bold_helperd::store::read_json(&switch::dir(&rig.cfg).join("retry.json")).unwrap_or(Value::Null)
}

/// 2026-12-23, a clean Mac: Mes's report job has no key and ends with an error each minute. The switch restarted the
/// supervisor, so the count began again and the row read `failed` in the soak: 0.1.94 went back and was marked bad.
/// The journal here is as 0.1.92 to 0.1.94 write it: `red_before` holds no app row.
#[test]
fn a_timer_job_that_gave_up_never_sends_a_release_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let (end, _new) = resume_with(&rig, "t-beat", (Some(70), "running"), &[BEAT], false);
    assert_eq!(end, Some(End::Committed), "{}", rig.journal());
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    assert!(rig
        .journal()
        .contains("row.beat: want running got failed (a timer job, not counted)"));
    // A supervisor that does not answer is no fault of the job: that still counts.
    let rig = Rig::new();
    rig.stage("0.2.0");
    // It is the release's fault, so the version is marked, with or without the network.
    let gone = ("apps", "row.beat", "running", "no_supervisor");
    let (end, _new) = resume_with(&rig, "t-beat-2", (Some(70), "running"), &[gone], true);
    assert_eq!(end, Some(End::Restarting));
    assert_eq!(switch::bad_versions(&rig.cfg).len(), 1);
    assert_eq!(switch::retry_at(&rig.cfg, "0.2.0"), None);
}

/// An app's service that ran before and fails now still sends the release back. It is not marked bad: the automatic
/// apply takes it again after a pause that grows, and stops after the fourth.
#[test]
fn an_app_service_that_fails_goes_back_and_the_release_is_tried_again_with_a_limit() {
    let rig = Rig::new();
    let mut paused = Vec::new();
    for n in 1..=5 {
        rig.stage("0.2.0");
        let red = [BEAT, ("apps", "row.srv", "running", "failed")];
        let (end, new) = resume_with(
            &rig,
            &format!("t-srv-{n}"),
            (Some(71), "running"),
            &red,
            false,
        );
        assert_eq!(end, Some(End::Restarting), "try {n}");
        let back = new.successor("0.1.0", 12, &rig);
        assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
        assert!(switch::bad_versions(&rig.cfg).is_empty());
        let why = rig
            .status()
            .field("last")
            .and_then(|l| l.str_of("why"))
            .unwrap();
        assert!(
            why.contains("row.srv") && !why.contains("row.beat"),
            "{why}"
        );
        let at = switch::retry_at(&rig.cfg, "0.2.0");
        paused.push(at.map(|t| (t - bold_proto::time::now_ms() + 60_000) / 3_600_000));
    }
    assert_eq!(paused, [Some(1), Some(6), Some(24), Some(72), None]);
}

/// The automatic apply waits out the pause, then takes the version again. A person's own rollback ends that, and a later
/// version never waits.
#[test]
fn the_automatic_apply_waits_then_takes_the_version_again() {
    use bold_helperd::auto::{self, Apply};
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    set_pref(&rig, "update.auto", "apply");
    rig.stage("0.2.0");
    let red = [("apps", "row.srv", "running", "failed")];
    let (_, new) = resume_with(&rig, "t-again", (Some(71), "running"), &red, false);
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let decide = || auto::apply_decision(&rig.cfg, &update::evaluate(&rig.cfg));
    assert!(
        matches!(decide(), Apply::Skip("retry_later", _)),
        "{:?}",
        decide()
    );
    let path = switch::dir(&rig.cfg).join("retry.json");
    let set = |next: &str| {
        let doc = format!(r#"{{"version":"0.2.0","tries":1,"reason":"app","next_ms":{next}}}"#);
        std::fs::write(&path, doc).unwrap();
    };
    set("1000");
    assert_eq!(decide(), Apply::Run("0.2.0".into()));
    set("9999999999999"); // a clock that moved back since
    assert_eq!(decide(), Apply::Run("0.2.0".into()));
    set("null"); // the last pause is used up, or a person asked for the rollback
    assert!(
        matches!(decide(), Apply::Skip("rolled_back", _)),
        "{:?}",
        decide()
    );
    rig.feed("0.3.0", b"a signed pkg");
    assert_eq!(decide(), Apply::Run("0.3.0".into()));
}

/// The automatic apply waits until the load gate of the Mac's start is open for sure, and so does the check before it: a
/// check that ran too early would be used up, and a Mac that starts each morning would never update.
#[test]
fn the_automatic_apply_and_its_check_wait_after_the_macs_start() {
    use bold_helperd::auto::{self, Apply};
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let day = std::time::Duration::from_secs(24 * 3600);
    let start = |up_s| script(&rig.root.join("fake/sysctl"), &started(up_s));
    start(60);
    assert!(
        update::check_now(&rig.cfg, day),
        "by hand: no reason to wait"
    );
    set_pref(&rig, "update.auto", "apply");
    for (up_s, runs) in [(60, false), (3600, true)] {
        start(up_s);
        assert_eq!(update::check_now(&rig.cfg, day), runs, "{up_s} s");
        let got = auto::apply_decision(&rig.cfg, &update::evaluate(&rig.cfg));
        assert_eq!(got == Apply::Run("0.2.0".into()), runs, "{up_s} s: {got:?}");
        assert_eq!(matches!(got, Apply::Skip("just_started", _)), !runs);
    }
    // The owner opens the dashboard each morning, and its home page checks: the timer's own check is still due.
    start(300);
    update::check(&rig.ctx());
    start(700);
    assert!(update::check_now(&rig.cfg, day));
    update::timer_check(&rig.ctx(), day);
    assert!(!update::check_now(&rig.cfg, day), "once a day");
}

/// A timer check that got no answer is due again soon, also when a check by hand got one meanwhile.
#[test]
fn a_timer_check_with_no_answer_is_not_the_check_of_the_day() {
    let mut rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let day = Duration::from_secs(24 * 3600);
    let online = rig.cfg.curl.clone();
    rig.cfg.curl = rig.root.join("fake/curl-offline");
    script(&rig.cfg.curl, "exit 7\n");
    update::timer_check(&rig.ctx(), day);
    assert!(!update::check_now(&rig.cfg, day), "not at every tick");
    rig.cfg.curl = online;
    update::check(&rig.ctx());
    let f = update_status::status_path(&rig.cfg);
    let mut v = bold_proto::json::parse(&std::fs::read_to_string(&f).unwrap()).unwrap();
    let at = v.get("timer_ms").and_then(Value::as_i64).unwrap() - 16 * 60_000;
    v.set("timer_ms", bold_proto::json::n(at as f64));
    std::fs::write(&f, bold_proto::json::to_string(&v)).unwrap();
    assert!(update::check_now(&rig.cfg, day));
}

/// A service that was down before the switch is not the release's fault, whichever release wrote the journal.
#[test]
fn an_app_service_that_was_down_before_does_not_count() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let red = [("apps", "row.srv", "running", "failed")];
    assert_eq!(
        resume_with(&rig, "t-down", (None, "failed"), &red, false).0,
        Some(End::Committed)
    );
}

/// A service in its pause has a process, the sleeping `bold run`, and still it was down. One that ran before and is in
/// its pause now sends the release back, unmarked.
#[test]
fn a_service_in_its_pause_counts_as_down() {
    let red = [("apps", "row.srv", "running", "backoff")];
    for (before, end) in [("backoff", End::Committed), ("running", End::Restarting)] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let srv = (Some(71), before);
        assert_eq!(
            resume_with(&rig, "t-pause", srv, &red, false).0,
            Some(end),
            "{before}"
        );
        assert!(switch::bad_versions(&rig.cfg).is_empty());
    }
}

/// A switch to 0.2.0 with these `verify` lines before it and after it, then the new helperd's resume.
fn resume_red(rig: &Rig, txn: &str, before: &[Line], after: &[Line]) -> Option<End> {
    rig.stage("0.2.0");
    let old = Fake::new(rig, "0.1.0", 10);
    old.s.lock().unwrap().more = before.to_vec();
    let (code, env) = update::apply(&rig.ctx(), &old, txn);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, rig);
    new.s.lock().unwrap().more = after.to_vec();
    switch::resume(&rig.ctx(), &new)
}

/// A session row and a session agent are not in the main supervisor's rows, so their verify line says whether they ran
/// before the switch. One that was already stopped or down does not count.
#[test]
fn a_session_service_that_was_down_before_does_not_count() {
    for (check, got) in [("row.sess", "stopped"), ("session_agent.pre", "down")] {
        let red = ("apps", check, "running", got);
        let rig = Rig::new();
        assert_eq!(
            resume_red(&rig, "t-sess", &[red], &[red]),
            Some(End::Committed),
            "{check}: {}",
            rig.journal()
        );
        let said = format!("{check}: want running got {got} (not running before the switch)");
        assert!(rig.journal().contains(&said), "{}", rig.journal());
        // It ran before, or nobody could tell: it counts. The release is not marked bad for it.
        let up = ("apps", check, "running", "running");
        let unknown = ("apps", check, "running", "unknown");
        for before in [up, unknown] {
            let rig = Rig::new();
            assert_eq!(
                resume_red(&rig, "t-sess-2", &[before], &[red]),
                Some(End::Restarting),
                "{check} {}",
                before.3
            );
            assert!(switch::bad_versions(&rig.cfg).is_empty(), "{check}");
            assert!(switch::retry_at(&rig.cfg, "0.2.0").is_some(), "{check}");
        }
    }
    // A supervisor that no longer answers for the row is still the release's fault, and a row of the main tree is
    // judged by its process before the switch, not by its line.
    let stopped = ("apps", "row.sess", "running", "stopped");
    let gone = ("apps", "row.sess", "running", "no_supervisor");
    let live = ("apps", "row.canary", "running", "failed");
    for (before, after) in [(stopped, gone), (live, live)] {
        let rig = Rig::new();
        assert_eq!(
            resume_red(&rig, "t-sess-3", &[before], &[after]),
            Some(End::Restarting),
            "{}",
            after.1
        );
    }
}

/// Module lines red with no network: back, but not marked. The same lines with the network up, or a program of the
/// release that does not run: marked bad, as before.
#[test]
fn only_a_fault_of_the_release_marks_it_bad() {
    let bad = |offline: bool, web_down: bool| {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let red = [("tailnet", "up", "yes", "no")];
        let old = Fake::new(&rig, "0.1.0", 10);
        let (code, _) = update::apply(&rig.ctx(), &old, "t-net");
        assert_eq!(code, ExitCode::Ok);
        let new = old.successor("0.2.0", 11, &rig);
        {
            let mut s = new.s.lock().unwrap();
            s.more = red.to_vec();
            (s.offline, s.web_down) = (offline, web_down);
        }
        assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
        let planned = switch::retry_at(&rig.cfg, "0.2.0").is_some();
        let marked = !switch::bad_versions(&rig.cfg).is_empty();
        assert!(
            planned != marked,
            "one or the other: {}",
            bold_proto::json::to_string(&retry_doc(&rig))
        );
        marked
    };
    assert!(!bad(true, false), "no network");
    assert!(bad(false, false), "the network is up");
    assert!(bad(true, true), "a program of the release does not run");
}

/// A power cut in the switch left `staged.json`: `apply` removes it only after `begin`. The next apply took the old
/// staged version again, before a later one that the feed offers.
#[test]
fn a_staged_file_left_by_a_cut_switch_goes_when_the_switch_ends() {
    // A pkg of another version, staged meanwhile, stays.
    for (left, stays) in [("0.2.0", false), ("0.3.0", true)] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let staged = rig.cfg.state.join("staged.json");
        let old = Fake::new(&rig, "0.1.0", 10);
        assert_eq!(update::apply(&rig.ctx(), &old, "t-cut").0, ExitCode::Ok);
        rig.stage(left); // the cut: `begin` never came back to `apply`
        let new = old.successor("0.2.0", 11, &rig);
        new.s.lock().unwrap().more = vec![("apps", "row.srv", "running", "no_supervisor")];
        assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
        let back = new.successor("0.1.0", 12, &rig);
        assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
        assert_eq!(staged.exists(), stays, "{left}");
    }
}

/// The snapshot lives in the open switch's journal (`switch begin`), so the new helperd, which shares no memory with
/// the old one, judges with it. A journal with no snapshot (an older release wrote it) keeps the old rule: every red
/// line fails health (fail safe).
#[test]
fn the_new_helperd_judges_with_the_journal_snapshot_and_none_is_the_old_rule() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let new = switch_with_red_before(&rig, "t-red-4");
    let o = switch::open_switch(&rig.cfg).unwrap();
    assert_eq!(
        o.red_before,
        Some(vec![switch::RedBefore {
            module: "power".into(),
            check: "sleep".into(),
            got: "10".into(),
        }])
    );
    // An update-owned line is never in the snapshot, and never excused by it.
    let row = VerifyLine {
        module: "apps".into(),
        check: "row.ollama".into(),
        want: "running".into(),
        got: "failed".into(),
        ..Default::default()
    };
    let mut o2 = o.clone();
    o2.red_before = Some(vec![switch::RedBefore {
        module: "apps".into(),
        check: "row.ollama".into(),
        got: "failed".into(),
    }]);
    assert!(!switch::already_red(&o2, &row));
    // Take the snapshot out, as a journal from an older release has it.
    let text = std::fs::read_to_string(&o.path).unwrap();
    let field = r#","red_before":[{"module":"power","check":"sleep","got":"10"}]"#;
    assert!(text.contains(field), "{text}");
    std::fs::write(&o.path, text.replace(field, "")).unwrap();
    assert_eq!(switch::open_switch(&rig.cfg).unwrap().red_before, None);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(
        switch::bad_versions(&rig.cfg),
        [bold_helperd::feed::Version(0, 2, 0)]
    );
}

/// After a rollback the status still read `"to":"0.2.0"` while 0.1.0 ran (2026-12-17): the end record cleared `txn`
/// but not `to`. `to` names an open switch's target only.
#[test]
fn a_closed_switch_leaves_no_to_in_the_status() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-to-1");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(rig.status().str_of("to").as_deref(), Some("0.2.0"));
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let file = update_status::status_path(&rig.cfg);
    let raw = bold_proto::json::parse(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        raw.get("to"),
        Some(&Value::Null),
        "the end record clears it"
    );
    assert_eq!(rig.status().get("to"), Some(&Value::Null));
    // A status file of an older helperd can still name the switch (it died before it wrote the end): the summary drops it.
    let mut stale = raw.clone();
    stale.set("to", bold_proto::json::s("0.2.0"));
    stale.set("state", bold_proto::json::s("switching"));
    std::fs::write(&file, bold_proto::json::to_string(&stale)).unwrap();
    assert_eq!(rig.status().get("to"), Some(&Value::Null));
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(not_checked)"),
        "no switch is open, whatever the file says"
    );
}

#[test]
fn a_dead_helperd_is_caught_by_the_dead_man() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-up-4");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    // The new helperd never comes back. launchd runs the dead-man's script at its deadline.
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(rig.current(), "releases/0.1.0");
    assert_eq!(
        std::fs::read_to_string(dm.join("script-outcome"))
            .unwrap()
            .trim(),
        "restored"
    );
    assert_eq!(
        switch::bad_versions(&rig.cfg),
        [bold_helperd::feed::Version(0, 2, 0)]
    );
    let log = std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap();
    for d in ["supd", "web", "helperd"] {
        assert!(
            log.contains(&format!("kickstart -k system/co.boldos.{d}")),
            "{log}"
        );
    }
    assert!(!rig.plist().is_file(), "the script removes its own job");
    // Negative control for the lifeboat rules below: this switch did not move the lifeboat (no plist, no binary),
    // so the fire leaves it alone: no kickstart, no bootout.
    assert!(!log.contains("system/co.boldos.lifeboat"), "{log}");
    // The old helperd that launchd starts finishes the rollback: the moved rows come back.
    let back = old.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(back
        .s
        .lock()
        .unwrap()
        .restarts
        .contains(&"row canary".to_string()));
    assert!(rig.journal().contains("\"by\":\"deadman\""));
    assert_eq!(rig.status().str_of("state").as_deref(), Some("rolled-back"));
}

/// Review r3, Astra #16: the soak checked only that the abort file existed. A request accepted while health-2 ran
/// (after the soak's last look) was never seen, the switch committed, and the file stayed: the next update found it
/// and rolled itself back. Now the file holds the txn id, a stale one is dropped, and the request is checked right
/// before the commit.
#[test]
fn a_rollback_request_is_bound_to_its_switch() {
    // A file left by another switch: this one commits and the file goes.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r16a").0, ExitCode::Ok);
    std::fs::write(switch::abort_path(&rig.cfg), "t-some-earlier-switch\n").unwrap();
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert!(
        !switch::abort_path(&rig.cfg).exists(),
        "the stale file goes"
    );
    // A request that lands during health-2 (verify call 2) rolls this switch back before it commits.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r16b").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().write_at_verify =
        Some((2, switch::abort_path(&rig.cfg), "t-r16b\n".into()));
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert!(rig.journal().contains("\"by\":\"request\""));
    assert!(!switch::abort_path(&rig.cfg).exists());
    assert!(switch::bad_versions(&rig.cfg).is_empty());
}

/// Review r4, O-R2 / Astra #6: `--accept-as-is` on a soaking switch (no rollback that did not finish) stopped the
/// healthy update like a plain rollback. Now it is refused (exit 5, nothing to accept) and the soak goes on.
#[test]
fn accept_as_is_on_a_soaking_switch_is_refused_and_stops_nothing() {
    let mut rig = Rig::new();
    rig.cfg.update_soak = Duration::from_secs(4);
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-acc").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    let ctx = rig.ctx();
    let soak = std::thread::scope(|sc| {
        let h = sc.spawn(|| switch::resume(&ctx, &new));
        let t0 = std::time::Instant::now();
        while rig.status().str_of("state").as_deref() != Some("soaking") {
            assert!(t0.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        let o = switch::open_switch(&rig.cfg).unwrap();
        let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &o, true);
        assert_eq!(code, ExitCode::StateConflict, "{env:?}");
        assert!(
            env.error.unwrap_or_default().contains("nothing to accept"),
            "refused, not a rollback"
        );
        assert!(!switch::abort_path(&rig.cfg).exists(), "no abort asked");
        // Negative control: without the flag the same switch is asked to stop.
        let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &o, false);
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        assert_eq!(
            env.data.unwrap().str_of("outcome").as_deref(),
            Some("rolling_back")
        );
        h.join().unwrap()
    });
    assert_eq!(soak, Some(End::Restarting));
    assert!(rig.journal().contains("\"by\":\"request\""));
}

#[test]
fn a_dead_man_fire_during_a_machinery_rollback_marks_nothing_bad() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-up-6");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    // update.rollback during the soak is a rollback with no fault in the release: nothing is marked.
    std::fs::write(switch::abort_path(&rig.cfg), "t-up-6\n").unwrap();
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    // The old helperd does not come back in time, so the dead-man fires in the middle of the rollback.
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(rig.current(), "releases/0.1.0");
    assert!(
        switch::bad_versions(&rig.cfg).is_empty(),
        "a fire during a rollback that blames no release must not mark the release bad"
    );
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    let last = rig.status().field("last").unwrap().clone();
    assert_eq!(last.get("marked_bad").and_then(Value::as_bool), Some(false));
}

// ── a rollback whose links cannot be pointed back (2026-12-14 review: a full disk during the soak) ──────────

/// The release root refuses a new entry, as a full disk refuses the link a flip writes (`symlink` then `rename`).
fn links_frozen(rig: &Rig, frozen: bool) {
    let mode = if frozen { 0o555 } else { 0o755 };
    std::fs::set_permissions(rig.boldos(), std::fs::Permissions::from_mode(mode)).unwrap();
}

fn assert_rollback_failed(rig: &Rig) {
    assert!(
        switch::open_switch(&rig.cfg).is_some(),
        "no end line: the switch stays open for a retry"
    );
    assert!(
        !rig.journal().contains("\"rolled_back\""),
        "{}",
        rig.journal()
    );
    assert!(rig
        .journal()
        .contains("\"step\":\"links-back\",\"state\":\"fail\""));
    let st = rig.status();
    assert_eq!(st.str_of("state").as_deref(), Some("rollback-failed"));
    assert!(st.str_of("why").unwrap().contains("current"), "{st:?}");
    let line = update_status::verify_line(&rig.cfg);
    assert!(line.failed(), "verify is red: {line:?}");
}

#[test]
fn a_rollback_whose_links_cannot_move_is_not_rolled_back_and_keeps_the_dead_man() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-up-lf1");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    links_frozen(&rig, true);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::RollbackFailed));
    assert_eq!(rig.current(), "releases/0.2.0", "the flip was refused");
    assert!(rig.plist().is_file(), "the dead-man stays armed");
    {
        let s = new.s.lock().unwrap();
        assert_eq!(
            (s.me_restarts, s.me_reloads),
            (0, 0),
            "no restart onto the release the links still name"
        );
        assert!(s.restarts.is_empty(), "{:?}", s.restarts);
    }
    assert_rollback_failed(&rig);

    // Negative control: the disk has room again, and the next start finishes the rollback.
    links_frozen(&rig, false);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(rig.current(), "releases/0.1.0");
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(!rig.plist().is_file(), "disarmed once the links are back");
    assert_eq!(rig.status().str_of("state").as_deref(), Some("rolled-back"));
    assert!(!update_status::verify_line(&rig.cfg).failed());
}

/// The full disk refuses the `rollback begin` line too, but takes `links-back fail` (2026-12-22): the status said
/// `rollback-failed`, and helperd's own retry did not see a rollback, so only its next start tried again.
#[test]
fn a_failed_rollback_with_no_begin_line_is_tried_again_and_keeps_its_mark() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-nb-1").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    fail_steps(&rig, "rollback begin\n");
    links_frozen(&rig, true);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::RollbackFailed));
    assert_rollback_failed(&rig);
    fail_steps(&rig, "");
    links_frozen(&rig, false);
    assert_eq!(update::retry_failed(&rig.ctx(), &new), Some("restarting"));
    assert_eq!(rig.current(), "releases/0.1.0");
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let last = rig.status().field("last").unwrap().clone();
    assert_eq!(last.get("marked_bad").and_then(Value::as_bool), Some(true));
}

#[test]
fn a_dead_man_fire_whose_links_failed_is_not_finished_as_rolled_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-up-lf2");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    // A saved plist, as the switch keeps one when it rewrote a daemon's plist.
    let saved = bold_helperd::plists::backup_dir(&rig.cfg, &o.txn);
    std::fs::create_dir_all(&saved).unwrap();
    std::fs::write(saved.join("co.boldos.web.plist"), "<plist>old</plist>").unwrap();
    links_frozen(&rig, true);
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        std::fs::read_to_string(dm.join("script-outcome"))
            .unwrap()
            .trim(),
        "partial",
        "the fire could not move the links either"
    );
    assert_eq!(rig.current(), "releases/0.2.0");
    let back = old.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    assert!(
        saved.join("co.boldos.web.plist").is_file(),
        "the saved plists stay"
    );
    assert!(dm.is_dir(), "the dead-man's directory stays");
    assert_rollback_failed(&rig);

    // Negative control: with room again the next start points the links back and ends the rollback.
    links_frozen(&rig, false);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert_eq!(rig.current(), "releases/0.1.0");
    assert!(!saved.exists(), "dropped once the rollback ended");
    assert_eq!(rig.status().str_of("state").as_deref(), Some("rolled-back"));
}

// ── the rollback's restarts: the lifeboat once, and launchd's throttle (the test Mac, 2026-12-12) ────────────────

/// A renderer whose lifeboat plist is the installed one (a release without `render_lifeboat` would remove it).
const LIFEBOAT_SH: &str = "render_helperd() { echo '<plist>h</plist>'; }\nrender_web() { echo '<plist>w</plist>'; }\n\
                           render_supd() { echo '<plist>s</plist>'; }\nrender_lifeboat() { echo '<plist>lifeboat</plist>'; }\n";

fn lifeboat_renderer(rel: &Path) {
    std::fs::create_dir_all(rel.join("libexec")).unwrap();
    std::fs::write(rel.join("libexec/plists.sh"), LIFEBOAT_SH).unwrap();
}

/// A box with the lifeboat installed (its plist, unchanged by the update) and a lifeboat binary in 0.1.0.
fn lifeboat_box(rig: &Rig) {
    let p = bold_helperd::plists::path(&rig.cfg, "lifeboat");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "<plist>lifeboat</plist>\n").unwrap();
    let rel = rig.boldos().join("releases/0.1.0");
    std::fs::write(rel.join("bin/bold-lifeboat"), "lifeboat 0.1.0\n").unwrap();
    lifeboat_renderer(&rel);
}

/// The `rollback-restarts` line of the journal.
fn back_restarts(rig: &Rig) -> Value {
    rig.journal()
        .lines()
        .filter_map(|l| bold_proto::json::parse(l).ok())
        .rfind(|v| v.str_of("step").as_deref() == Some("rollback-restarts"))
        .expect("a rollback-restarts line")
}

fn strs_of(v: &Value, k: &str) -> Vec<String> {
    v.field("detail")
        .and_then(|d| d.field(k))
        .and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Test B on the test Mac: helperd frozen in the soak, the dead-man fires. The fire script kickstarted the lifeboat, then
/// the old helperd kickstarted it again a few seconds later, inside launchd's throttle: two restarts and about 30 s
/// with no lifeboat. Now the script restarts it once and helperd sees it already on the old release.
fn dead_man_with_lifeboat(script_took: bool) -> (Rig, Vec<String>, String) {
    let rig = Rig::new();
    lifeboat_box(&rig);
    rig.stage("0.2.0");
    std::fs::write(
        rig.boldos().join("releases/0.2.0/bin/bold-lifeboat"),
        "lifeboat 0.2.0\n",
    )
    .unwrap();
    lifeboat_renderer(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    old.s.lock().unwrap().lifeboat = Some(Proc {
        pid: 50,
        exe: rig.exe("0.1.0", "bold-lifeboat"),
    });
    let (code, env) = update::apply(&rig.ctx(), &old, "t-lb-dm");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let moved = old.s.lock().unwrap().restarts.clone();
    assert!(
        moved.contains(&"lifeboat".to_string()),
        "the switch moved the lifeboat (other program): {moved:?}"
    );
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    assert!(std::fs::read_to_string(dm.join(switch::MOVED))
        .unwrap()
        .lines()
        .any(|l| l == "lifeboat"));
    // The new helperd is frozen. launchd shows the lifeboat with a pid after the kick, so the script does not wait.
    std::fs::write(rig.root.join("lc.print"), "\tstate = running\n\tpid = 77\n").unwrap();
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    let log = std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap();
    // What launchd did with the script's kickstarts: web and (when it took) the lifeboat run from the old release.
    let back = old.successor("0.1.0", 12, &rig);
    {
        let mut s = back.s.lock().unwrap();
        s.web = Proc {
            pid: 90,
            exe: rig.exe("0.1.0", "bold-web"),
        };
        if script_took {
            s.lifeboat = Some(Proc {
                pid: 77,
                exe: rig.exe("0.1.0", "bold-lifeboat"),
            });
        }
    }
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let restarts = back.s.lock().unwrap().restarts.clone();
    (rig, restarts, log)
}

#[test]
fn a_dead_man_fire_restarts_the_lifeboat_once_and_helperd_leaves_it_running() {
    let (rig, restarts, log) = dead_man_with_lifeboat(true);
    assert_eq!(
        log.matches("kickstart -k system/co.boldos.lifeboat")
            .count(),
        1,
        "{log}"
    );
    assert!(
        !log.contains("kickstart system/co.boldos.lifeboat"),
        "it runs: no second, plain kickstart: {log}"
    );
    assert!(
        !restarts
            .iter()
            .any(|r| r.contains("lifeboat") || r.contains("web")),
        "the old helperd restarts nothing the script already put back: {restarts:?}"
    );
    assert!(restarts.contains(&"row canary".to_string()), "{restarts:?}");
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("ok"));
    let already = strs_of(&line, "already_back");
    assert!(
        already.contains(&"lifeboat".to_string()) && already.contains(&"web".to_string()),
        "{already:?}"
    );
}

/// Negative control: the script's kick did not take (the lifeboat still runs the new release), so helperd restarts
/// it, once.
#[test]
fn a_lifeboat_still_on_the_new_release_after_the_fire_is_restarted_once_by_helperd() {
    let (_rig, restarts, _log) = dead_man_with_lifeboat(false);
    assert_eq!(
        restarts.iter().filter(|r| *r == "lifeboat").count(),
        1,
        "{restarts:?}"
    );
    assert!(!restarts.contains(&"web".to_string()), "{restarts:?}");
}

/// The switch rewrote the lifeboat's plist and the dead-man fires: the script puts the saved plist back and loads it
/// (one restart: bootout, bootstrap; no kickstart), and the old helperd does not load it again. `marker`: false
/// removes the script's `reloaded-lifeboat` before helperd runs (the negative control: helperd must reload).
fn dead_man_with_rewritten_lifeboat_plist(marker: bool) -> (Vec<String>, String, String) {
    let rig = Rig::new();
    lifeboat_box(&rig);
    rig.stage("0.2.0");
    let rel = rig.boldos().join("releases/0.2.0");
    std::fs::write(rel.join("bin/bold-lifeboat"), "lifeboat 0.2.0\n").unwrap();
    std::fs::create_dir_all(rel.join("libexec")).unwrap();
    std::fs::write(
        rel.join("libexec/plists.sh"),
        LIFEBOAT_SH.replace(
            "<plist>lifeboat</plist>",
            "<plist>lifeboat Nice -20</plist>",
        ),
    )
    .unwrap();
    let lb = bold_helperd::plists::path(&rig.cfg, "lifeboat");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-lb-pl");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(std::fs::read_to_string(&lb).unwrap().contains("Nice -20"));
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    std::fs::write(rig.root.join("lc.print"), "\tpid = 78\n").unwrap();
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    let log = std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap();
    let plist = std::fs::read_to_string(&lb).unwrap();
    assert!(switch::script_reloaded(&rig.cfg, &o.txn, "lifeboat").is_file());
    if !marker {
        std::fs::remove_file(switch::script_reloaded(&rig.cfg, &o.txn, "lifeboat")).unwrap();
    }
    let back = old.successor("0.1.0", 12, &rig);
    back.s.lock().unwrap().lifeboat = Some(Proc {
        pid: 78,
        exe: rig.exe("0.1.0", "bold-lifeboat"),
    });
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let reloads = back.s.lock().unwrap().reloads.clone();
    (reloads, log, plist)
}

#[test]
fn a_dead_man_fire_puts_a_rewritten_lifeboat_plist_back_and_loads_it_once() {
    let (reloads, log, plist) = dead_man_with_rewritten_lifeboat_plist(true);
    assert_eq!(
        plist, "<plist>lifeboat</plist>\n",
        "the saved plist is back"
    );
    assert_eq!(
        log.matches("bootout system/co.boldos.lifeboat").count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.lines()
            .filter(
                |l| l.starts_with("bootstrap system ") && l.ends_with("co.boldos.lifeboat.plist")
            )
            .count(),
        1,
        "{log}"
    );
    assert!(
        !log.contains("kickstart -k system/co.boldos.lifeboat"),
        "{log}"
    );
    assert!(!reloads.contains(&"lifeboat".to_string()), "{reloads:?}");
}

#[test]
fn without_the_scripts_reload_marker_helperd_reloads_the_lifeboat() {
    let (reloads, _, _) = dead_man_with_rewritten_lifeboat_plist(false);
    assert_eq!(
        reloads.iter().filter(|r| *r == "lifeboat").count(),
        1,
        "{reloads:?}"
    );
}

/// The same program in both releases (matching unsigned digests, other signed bytes): the switch does not move the
/// lifeboat, so neither the switch nor a rollback touches it.
#[test]
fn a_lifeboat_with_the_same_unsigned_digest_is_not_restarted() {
    let rig = Rig::new();
    lifeboat_box(&rig);
    write_digests(
        &rig.boldos().join("releases/0.1.0"),
        &[("bin/bold-lifeboat", "lifeboat src")],
    );
    let restarts = switched(&rig, "t-lb-same", |rel| {
        std::fs::write(
            rel.join("bin/bold-lifeboat"),
            "lifeboat 0.1.0 + another signature\n",
        )
        .unwrap();
        lifeboat_renderer(rel);
        write_digests(rel, &[("bin/bold-lifeboat", "lifeboat src")]);
    });
    assert!(!restarts.contains(&"lifeboat".to_string()), "{restarts:?}");
}

/// Every daemon that the switch restarted must run from the new release, the lifeboat too. One whose plist the release
/// does not have is gone on purpose.
#[test]
fn a_release_whose_lifeboat_does_not_run_is_not_committed() {
    for (runs, end) in [(true, End::Committed), (false, End::Restarting)] {
        let rig = Rig::new();
        lifeboat_box(&rig);
        rig.stage("0.2.0");
        let rel = rig.boldos().join("releases/0.2.0");
        std::fs::write(rel.join("bin/bold-lifeboat"), "lifeboat 0.2.0\n").unwrap();
        lifeboat_renderer(&rel);
        let old = Fake::new(&rig, "0.1.0", 10);
        let (code, env) = update::apply(&rig.ctx(), &old, "t-lb-dead");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        let new = old.successor("0.2.0", 11, &rig);
        if !runs {
            new.s.lock().unwrap().lifeboat = None;
        }
        assert_eq!(switch::resume(&rig.ctx(), &new), Some(end), "{runs}");
        assert_eq!(switch::bad_versions(&rig.cfg).is_empty(), runs);
        if !runs {
            assert!(rig.journal().contains("lifeboat is not running"));
        }
    }
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    let libexec = rig.boldos().join("releases/0.2.0/libexec");
    let sh = old_plists_sh();
    let without = sh.split("\nrender_lifeboat()").next().unwrap();
    std::fs::write(libexec.join("plists.sh"), without).unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-lb-none");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(!bold_helperd::plists::path(&rig.cfg, "lifeboat").exists());
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().lifeboat = None;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
}

/// A root row that ran before the switch and does not run after its supervisor moved sends the release back. One that was
/// down before, or whose supervisor the switch left alone, does not count.
#[test]
fn a_release_whose_root_row_stops_running_is_not_committed() {
    let up = Some("running");
    let down = Some("failed");
    for (moved, before, after, end) in [
        (true, up, up, End::Committed),
        (true, up, down, End::Restarting),
        (true, down, down, End::Committed),
        (false, up, down, End::Committed),
    ] {
        let rig = Rig::new();
        plists_box(&rig);
        rig.stage("0.2.0");
        let rel = rig.boldos().join("releases/0.2.0");
        std::fs::create_dir_all(rel.join("libexec")).unwrap();
        std::fs::write(rel.join("libexec/plists.sh"), old_plists_sh()).unwrap();
        if moved {
            std::fs::write(rel.join("bin/bold-sup"), "sup v2\n").unwrap();
        }
        let old = Fake::new(&rig, "0.1.0", 10);
        old.s.lock().unwrap().root_row = before;
        let (code, env) = update::apply(&rig.ctx(), &old, "t-root-row");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        let new = old.successor("0.2.0", 11, &rig);
        new.s.lock().unwrap().root_row = after;
        let how = switch::resume(&rig.ctx(), &new);
        assert_eq!(how, Some(end), "{moved} {before:?} {after:?}");
        if end == End::Restarting {
            assert!(rig.journal().contains("services.root.row.battery"));
        }
    }
}

/// A busy Mac that just started: the load gate can hold a root row for longer than the health check waits. The release goes
/// back, but it is not marked bad: it is tried again. One whose root row fails is marked, and so is one whose row waits
/// long after the start: the gate does not hold it.
#[test]
fn a_root_row_that_the_load_gate_holds_does_not_mark_the_release_bad() {
    for (after, just_started, bad) in [
        ("load gate", true, 0),
        ("load gate", false, 1),
        ("waiting", true, 1),
        ("failed", true, 1),
    ] {
        let rig = Rig::new();
        plists_box(&rig);
        rig.stage("0.2.0");
        let rel = rig.boldos().join("releases/0.2.0");
        std::fs::create_dir_all(rel.join("libexec")).unwrap();
        std::fs::write(rel.join("libexec/plists.sh"), old_plists_sh()).unwrap();
        std::fs::write(rel.join("bin/bold-sup"), "sup v2\n").unwrap();
        let old = Fake::new(&rig, "0.1.0", 10);
        old.s.lock().unwrap().root_row = Some("running");
        let (code, env) = update::apply(&rig.ctx(), &old, "t-gate");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        let new = old.successor("0.2.0", 11, &rig);
        new.s.lock().unwrap().root_row = Some(after);
        new.s.lock().unwrap().just_started = just_started;
        assert_eq!(
            switch::resume(&rig.ctx(), &new),
            Some(End::Restarting),
            "{after}"
        );
        assert_eq!(switch::bad_versions(&rig.cfg).len(), bad, "{after}");
        assert_eq!(
            switch::retry_at(&rig.cfg, "0.2.0").is_some(),
            bad == 0,
            "{after}"
        );
    }
}

/// Test A on the test Mac (the 0.1.28 drill): the rollback's `kickstart -k` of web timed out in launchd's throttle and web
/// came back by itself, but the journal said `rollback-restarts: fail`. `setup` sets the fake's launchd before the
/// red health of the new helperd rolls back.
fn red_rollback(setup: impl Fn(&mut St)) -> (Rig, Vec<String>) {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-thr");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        s.red = true;
        setup(&mut s);
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let restarts = new.s.lock().unwrap().restarts.clone();
    (rig, restarts)
}

#[test]
fn a_kickstart_that_times_out_in_the_throttle_waits_for_launchd_and_is_not_a_failure() {
    let (rig, restarts) = red_rollback(|s| {
        s.kick_fails = vec!["web".into()];
        s.respawns = true;
    });
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("ok"), "{line:?}");
    assert_eq!(strs_of(&line, "settled"), ["web: respawned"]);
    assert!(
        !restarts.contains(&"start web".to_string()),
        "back by itself: no second command: {restarts:?}"
    );
}

#[test]
fn a_job_that_stays_down_gets_one_plain_kickstart_after_the_throttle() {
    let (rig, restarts) = red_rollback(|s| s.kick_fails = vec!["web".into()]);
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("ok"), "{line:?}");
    assert_eq!(strs_of(&line, "settled"), ["web: started"]);
    assert_eq!(
        restarts.iter().filter(|r| *r == "start web").count(),
        1,
        "{restarts:?}"
    );
}

/// Negative control: nothing brings web back, so the rollback reports the failure, with the first error.
#[test]
fn a_job_still_down_after_the_throttle_and_a_plain_kickstart_fails_the_restarts() {
    let (rig, _) = red_rollback(|s| {
        s.kick_fails = vec!["web".into()];
        s.start_works = false;
    });
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("fail"));
    let failed = strs_of(&line, "failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(
        failed[0].starts_with("web: launchctl kickstart timed out; still no new process"),
        "{failed:?}"
    );
}

/// A job launchd shows with no pid (it waits out its throttle, or crashes in a loop as the drill's broken web did)
/// is not sent `kickstart -k`: the rollback waits for KeepAlive, then sends a plain kickstart.
#[test]
fn a_job_with_no_pid_is_not_killed_again_only_started() {
    let (rig, restarts) = red_rollback(|s| s.web_down = true);
    assert!(!restarts.contains(&"web".to_string()), "{restarts:?}");
    assert!(restarts.contains(&"start web".to_string()), "{restarts:?}");
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("ok"), "{line:?}");
}

/// Review r2, Astra #7 (critical): a journal line refused after the flip (`switch ok`, here) took the pre-flip error
/// path: `end refused`, the dead-man disarmed, no rollback, a new `current` with an old helperd. Now it rolls back.
#[test]
fn a_journal_line_refused_after_the_flip_rolls_back() {
    for line in ["switch ok", "restart begin"] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        std::fs::create_dir_all(switch::journal_dir(&rig.cfg).parent().unwrap()).unwrap();
        std::fs::write(
            bold_helperd::layout::dir(&rig.cfg).join("test-fail-steps"),
            format!("{line}\n"),
        )
        .unwrap();
        let old = Fake::new(&rig, "0.1.0", 10);
        let (code, env) = update::apply(&rig.ctx(), &old, "t-j7");
        assert_ne!(code, ExitCode::Ok, "{line}");
        let why = env.error.clone().unwrap_or_default();
        assert!(why.contains("rolled back"), "{line}: {why}");
        assert_eq!(
            rig.current(),
            "releases/0.1.0",
            "{line}: the links are back"
        );
        assert!(
            rig.journal().contains("\"rolled_back\""),
            "{line}: {}",
            rig.journal()
        );
        let s = old.s.lock().unwrap();
        assert!(
            s.web.exe.contains("/0.1.0/"),
            "{line}: web back on the old release: {:?}",
            s.web
        );
        assert_eq!(
            (s.me_restarts, s.me_reloads),
            (0, 0),
            "{line}: helperd did not restart"
        );
    }
    // Negative control: with no refused line the same switch goes on to restart helperd.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-j7b").0, ExitCode::Ok);
    assert_eq!(rig.current(), "releases/0.2.0");
    assert_eq!(old.s.lock().unwrap().me_restarts, 1);
}

/// Review r2, Astra #8: a switch that failed after it restarted web (a row restart failed) journaled the moved daemons
/// only in `switch fail`'s `partial`, which `parse_open` did not read, so the rollback left web on the new release.
#[test]
fn a_switch_that_fails_after_moving_web_puts_web_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    old.s.lock().unwrap().row_fails = true;
    let (code, _) = update::apply(&rig.ctx(), &old, "t-j8");
    assert_ne!(code, ExitCode::Ok);
    assert_eq!(rig.current(), "releases/0.1.0");
    let s = old.s.lock().unwrap();
    assert!(
        s.web.exe.contains("/0.1.0/"),
        "web is back: {:?} {:?}",
        s.web,
        s.restarts
    );
    assert_eq!(
        s.restarts.iter().filter(|r| *r == "web").count(),
        2,
        "{:?}",
        s.restarts
    );
}

/// Review r2, Astra #6: a switch failure whose rollback could not point the links back said "rolled back", and
/// `begin` wrote `end refused`, which closed the open rollback for good.
#[test]
fn a_switch_failure_whose_rollback_fails_stays_open_and_says_so() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    {
        let mut s = old.s.lock().unwrap();
        s.kick_fails = vec!["web".into()];
        s.freeze_on_kick_fail = Some(rig.boldos());
    }
    let (code, env) = update::apply(&rig.ctx(), &old, "t-j6");
    assert_ne!(code, ExitCode::Ok);
    let why = env.error.clone().unwrap_or_default();
    assert!(!why.ends_with("; rolled back"), "{why}");
    assert!(why.contains("the rollback did not finish"), "{why}");
    assert_rollback_failed(&rig);
    // Negative control: room again, and the old helperd's next start finishes it.
    links_frozen(&rig, false);
    let back = old.successor("0.1.0", 12, &rig);
    back.s.lock().unwrap().kick_fails.clear();
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert_eq!(rig.current(), "releases/0.1.0");
}

/// Review r2, Astra #9: a rollback whose moved daemon stays down after every try (the new helperd's pass and the old
/// helperd's) ended `rolled_back`, disarmed the dead-man and published `rolled-back`. Now it is `rollback_failed`:
/// the switch stays open, the dead-man stays, the status is `rollback-failed` and verify is red.
#[test]
fn a_rollback_whose_daemon_stays_down_is_not_rolled_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-inc-r");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        s.red = true;
        s.kick_fails = vec!["web".into()];
        s.start_works = false;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    assert!(switch::open_switch(&rig.cfg).is_some(), "no end line");
    assert!(
        !rig.journal().contains("\"rolled_back\""),
        "{}",
        rig.journal()
    );
    assert!(rig
        .journal()
        .contains("\"step\":\"rollback-incomplete\",\"state\":\"fail\""));
    assert!(rig.plist().is_file(), "the dead-man stays armed");
    let st = rig.status();
    assert_eq!(st.str_of("state").as_deref(), Some("rollback-failed"));
    assert!(st.str_of("why").unwrap().contains("web:"), "{st:?}");
    assert!(update_status::verify_line(&rig.cfg).failed());
    // Negative control: web can be started again, and the next start ends the rollback.
    back.s.lock().unwrap().start_works = true;
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(!rig.plist().is_file());
    assert_eq!(rig.status().str_of("state").as_deref(), Some("rolled-back"));
}

/// Review r3, Astra #14: a helperd that died between the row restarts and `switch ok` left a journal with no inventory
/// (only `switch ok` and `switch fail` carried it), so the rollback put nothing back and web and the row stayed on the
/// new release. Now the plan is journaled (`restarts begin`) before the first restart.
#[test]
fn a_crash_between_the_restarts_and_switch_ok_still_puts_them_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r14").0, ExitCode::Ok);
    {
        let s = old.s.lock().unwrap();
        assert_eq!(s.restarts, ["web", "row canary"]);
    }
    // The crash: the lines from `switch ok` on never reached the disk.
    let o = switch::open_switch(&rig.cfg).unwrap();
    let text = std::fs::read_to_string(&o.path).unwrap();
    let cut = text.find("\"step\":\"switch\",\"state\":\"ok\"").unwrap();
    let keep = &text[..text[..cut].rfind('\n').map_or(0, |i| i + 1)];
    std::fs::write(&o.path, keep).unwrap();
    // launchd starts helperd from `current` (the new release); it rolls back as machinery.
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let s = back.s.lock().unwrap();
    assert!(s.web.exe.contains("/0.1.0/"), "web is back: {:?}", s.web);
    let c = s.rows.iter().find(|r| r.id == "canary").unwrap();
    assert!(
        c.exe.as_deref().unwrap().contains("/0.1.0/"),
        "canary is back: {c:?}"
    );
    // Negative control: `same` (an unchanged program) was never planned and is not touched.
    assert!(
        !s.restarts.iter().any(|r| r == "row same"),
        "{:?}",
        s.restarts
    );
}

fn fail_steps(rig: &Rig, lines: &str) {
    let f = bold_helperd::layout::dir(&rig.cfg).join("test-fail-steps");
    if lines.is_empty() {
        let _ = std::fs::remove_file(f);
    } else {
        std::fs::write(f, lines).unwrap();
    }
}

/// Review r3, Astra #15: `committed ok` and the `end` lines went through `jot`, which only logs a refused write: the
/// switch disarmed the dead-man, deleted the saved plists and pruned while the journal still read open. Now a refused
/// terminal line leaves the switch open and armed with its saved plists, and the next start finishes it.
#[test]
fn a_refused_terminal_line_leaves_the_switch_open_with_its_recovery_material() {
    for line in ["committed ok", "end committed"] {
        let rig = Rig::new();
        plists_box(&rig);
        rig.stage("0.2.0");
        with_plists(&rig.boldos().join("releases/0.2.0"));
        let old = Fake::new(&rig, "0.1.0", 10);
        assert_eq!(update::apply(&rig.ctx(), &old, "t-r15").0, ExitCode::Ok);
        let backup = bold_helperd::plists::backup_dir(&rig.cfg, "t-r15");
        fail_steps(&rig, &format!("{line}\n"));
        let new = old.successor("0.2.0", 11, &rig);
        assert_eq!(
            switch::resume(&rig.ctx(), &new),
            Some(End::CommitPending),
            "{line}"
        );
        assert!(
            switch::open_switch(&rig.cfg).is_some(),
            "{line}: still open"
        );
        assert!(rig.plist().is_file(), "{line}: the dead-man stays armed");
        assert!(backup.is_dir(), "{line}: the saved plists stay");
        // Negative control: the line is written at the next start, and the switch ends.
        fail_steps(&rig, "");
        let again = new.successor("0.2.0", 12, &rig);
        assert_eq!(
            switch::resume(&rig.ctx(), &again),
            Some(End::Committed),
            "{line}"
        );
        assert!(!rig.plist().is_file() && !backup.exists(), "{line}");
    }
    // The rollback's end line the same way.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r15b").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    fail_steps(&rig, "end rolled_back\n");
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    assert!(switch::open_switch(&rig.cfg).is_some());
    assert!(rig.plist().is_file(), "the dead-man stays armed");
    fail_steps(&rig, "");
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(!rig.plist().is_file());
}

/// Review r4, O-R4: a row the switch skipped (a person had stopped it) and that the person started again during the
/// soak came up from `current`, the new release; the rollback restarted only the rows the switch had restarted, so it
/// kept running the new release. Now the rollback also restarts any running row whose program lies in the new release.
#[test]
fn a_row_started_during_the_soak_is_put_back_on_the_old_release_too() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    old.s.lock().unwrap().user_stopped = vec!["canary".into()];
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-late").0, ExitCode::Ok);
    assert!(old
        .s
        .lock()
        .unwrap()
        .restarts
        .contains(&"skip row canary".to_string()));
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        // The person starts it during the soak: it runs from the new release.
        s.user_stopped.clear();
        let r = s.rows.iter_mut().find(|r| r.id == "canary").unwrap();
        (r.pid, r.exe) = (Some(99), Some(rig.exe("0.2.0", "bold-canary")));
        s.red = true;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let s = new.s.lock().unwrap();
    assert!(
        s.restarts.contains(&"row canary".to_string()),
        "{:?}",
        s.restarts
    );
    let canary = s.rows.iter().find(|r| r.id == "canary").unwrap();
    assert_eq!(
        canary.exe.as_deref(),
        Some(rig.exe("0.1.0", "bold-canary").as_str())
    );
    assert!(rig.journal().contains("\"late\":[\"canary\"]"));
    // Negative control: a component row (outside the release tree) is not touched.
    assert!(!s.restarts.iter().any(|r| r == "row ollama"));
}

/// Review r4, Astra #23: a request that landed after the switch's last abort check and before its claim was answered
/// `rolling_back`, and then the commit dropped it. The check and the claim are one step now (the commit gate): such a
/// request waits for the claim and is refused. `test-commit-pause` widens the window.
#[test]
fn a_rollback_request_at_the_commit_is_refused_not_dropped() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-23").0, ExitCode::Ok);
    std::fs::write(
        bold_helperd::layout::dir(&rig.cfg).join("test-commit-pause"),
        "600",
    )
    .unwrap();
    let new = old.successor("0.2.0", 11, &rig);
    let ctx = rig.ctx();
    let (how, code, env) = std::thread::scope(|sc| {
        let h = sc.spawn(|| switch::resume(&ctx, &new));
        let t0 = std::time::Instant::now();
        while !rig
            .journal()
            .contains("\"step\":\"health-2\",\"state\":\"ok\"")
        {
            assert!(t0.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let o = switch::open_switch(&rig.cfg).unwrap();
        let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &o, false);
        (h.join().unwrap(), code, env)
    });
    assert_eq!(how, Some(End::Committed));
    assert_eq!(code, ExitCode::StateConflict, "{env:?}");
    // Refused either way: the claim is helperd's, or (round-5 #14: the journal is read again under the gate) the commit
    // has already ended by the time the handler holds the gate.
    let err = env.error.unwrap_or_default();
    assert!(
        err.contains("is committing") || err.contains("has ended"),
        "{err}"
    );
}

/// Review r4, O-R3 / Astra #7: after a refused `committed` or `end` line the switch stayed open with helperd's claim
/// (which stops the dead-man) and nothing tried again until helperd restarted: `update.apply` was refused, uninstall
/// exited 75, and `update.rollback` wrote an abort file nobody read. Now helperd tries the commit again while it runs
/// (`resume_retrying`, the start thread), and `update.rollback` refuses clearly while the claim is helperd's.
#[test]
fn a_refused_commit_line_is_tried_again_while_helperd_runs() {
    for line in ["committed ok", "end committed"] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-cp").0, ExitCode::Ok);
        fail_steps(&rig, &format!("{line}\n"));
        let new = old.successor("0.2.0", 11, &rig);
        let ctx = rig.ctx();
        let how = std::thread::scope(|sc| {
            let h = sc.spawn(|| switch::resume_retrying(&ctx, &new));
            // The first commit is refused: helperd holds the claim, and the switch is still open.
            let t0 = std::time::Instant::now();
            while switch::claimed_by(&rig.cfg, "t-r4-cp").as_deref() != Some("helperd") {
                assert!(t0.elapsed() < Duration::from_secs(20), "{line}");
                std::thread::sleep(Duration::from_millis(5));
            }
            let o = switch::open_switch(&rig.cfg).unwrap();
            let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &o, false);
            assert_eq!(code, ExitCode::StateConflict, "{line}: {env:?}");
            assert!(
                env.error.unwrap_or_default().contains("is committing"),
                "{line}"
            );
            assert!(
                !switch::abort_path(&rig.cfg).exists(),
                "{line}: no abort file that nobody reads"
            );
            // The disk has room again: a retry writes the commit down, with helperd still running.
            std::thread::sleep(Duration::from_millis(100));
            fail_steps(&rig, "");
            h.join().unwrap()
        });
        assert_eq!(how, Some(End::Committed), "{line}");
        assert!(switch::open_switch(&rig.cfg).is_none(), "{line}");
        assert!(!rig.plist().is_file(), "{line}: disarmed after the commit");
        assert_eq!(
            rig.journal().matches("\"step\":\"health-2\"").count(),
            1,
            "{line}: a retry does not soak or check health again"
        );
    }
    // Negative control: a switch whose commit is never refused commits on the first try.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-cp2").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(
        switch::resume_retrying(&rig.ctx(), &new),
        Some(End::Committed)
    );
}

/// Round-6 review, Opus #2, and round-7 review, Opus (2026-12-14): a stalled switch whose requested rollback failed was
/// tried by nobody, and later its loop kept the change lock, so `--accept-as-is` could not reach it. The whole thread of
/// `update::start` runs here: after one failed try it frees the lock, and the ordinary retry and `update.rollback` have
/// the switch, also when the full disk refused every line after `rollback begin`.
#[test]
fn a_stalled_rollback_that_fails_frees_the_lock_and_is_an_ordinary_failed_rollback() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let ctx = std::sync::Arc::new(rig.ctx());
    assert_eq!(update::apply(&ctx, &old, "t-r6-2").0, ExitCode::Ok);
    // The end line is never written down: the switch stalls.
    let full = "end committed\nlinks-back fail\nrollback-incomplete fail\nplists-restore ok\n";
    fail_steps(&rig, full);
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&ctx, &new), Some(End::CommitPending));
    if let Some(h) = ctx.holder() {
        ctx.release(&h.txn);
    }
    assert!(
        update::start(&ctx, bold_helperd::dispatch::handle_auto).is_none(),
        "a switch is open"
    );
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let t0 = std::time::Instant::now();
        while !done() {
            assert!(t0.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait("stalled", &|| switch::commit_stalled("t-r6-2"));
    assert!(ctx.holder().is_some(), "the loop has the change lock");
    let o = switch::open_switch(&rig.cfg).unwrap();
    // Negative control: no rollback has failed, so there is nothing to accept.
    let (code, env) = update::ask_abort_with(&ctx, &new, &o, true);
    assert_eq!(code, ExitCode::StateConflict, "{env:?}");
    links_frozen(&rig, true);
    let (code, env) = update::ask_abort_with(&ctx, &new, &o, false);
    assert_eq!(code, ExitCode::Ok, "{env:?}");
    wait("the lock is free", &|| ctx.holder().is_none());
    assert!(!switch::commit_stalled("t-r6-2"));
    let o = switch::open_switch(&rig.cfg).expect("the switch stays open");
    assert!(o.back().is_some(), "{}", rig.journal());
    assert_eq!(rig.current(), "releases/0.2.0");
    // A person's request is tried and answered at once.
    let (code, env) = update::ask_abort_with(&ctx, &new, &o, false);
    assert_eq!(code, ExitCode::Internal, "{env:?}");
    assert_eq!(
        update::retry_failed(&ctx, &new),
        Some("rollback_failed"),
        "helperd's own retry sees it"
    );
    links_frozen(&rig, false);
    fail_steps(&rig, "");
    assert_eq!(update::retry_failed(&ctx, &new), Some("restarting"));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&ctx, &back), Some(End::RolledBack));
    assert_eq!(rig.current(), "releases/0.1.0");
}

/// Round-7 review, Astra N1 (2026-12-14): a requested rollback of a stalled switch was taken from STALLED (reset to
/// nothing asked) before its outcome was on disk. When the same full disk refused the rollback's own `rollback begin` line
/// (and the flip's link), the journal had no rollback, and once the disk had room the next turn committed the
/// candidate. Now the request stays until `rollback begin` is written, so the next turn rolls back. The negative
/// control (`begin_fails` false) is the ordinary stalled rollback, whose begin line is written at once.
#[test]
fn a_requested_rollback_survives_a_refused_rollback_begin_line() {
    for begin_fails in [true, false] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        assert_eq!(update::apply(&rig.ctx(), &old, "t-r7-n1").0, ExitCode::Ok);
        fail_steps(&rig, "committed ok\n");
        let new = old.successor("0.2.0", 11, &rig);
        let ctx = rig.ctx();
        let how = std::thread::scope(|sc| {
            let h = sc.spawn(|| switch::resume_retrying(&ctx, &new));
            let t0 = std::time::Instant::now();
            while !switch::commit_stalled("t-r7-n1") {
                assert!(t0.elapsed() < Duration::from_secs(30), "{begin_fails}");
                std::thread::sleep(Duration::from_millis(5));
            }
            if begin_fails {
                // The disk is full: the rollback's journal line and its new link are both refused.
                fail_steps(&rig, "committed ok\nrollback begin\n");
                links_frozen(&rig, true);
            }
            let o = switch::open_switch(&rig.cfg).unwrap();
            let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &o, false);
            assert_eq!(code, ExitCode::Ok, "{begin_fails}: {env:?}");
            if begin_fails {
                // Several slow turns (100 ms each in test mode) on the full disk.
                std::thread::sleep(Duration::from_millis(800));
                assert!(!h.is_finished(), "the loop ended on a full disk");
                assert!(
                    switch::open_switch(&rig.cfg).is_some_and(|o| o.back().is_none()),
                    "no rollback on disk yet: {}",
                    rig.journal()
                );
                // The disk has room again, for the commit line too.
                fail_steps(&rig, "");
                links_frozen(&rig, false);
            }
            h.join().unwrap()
        });
        assert_eq!(
            how,
            Some(End::Restarting),
            "{begin_fails}: {}",
            rig.journal()
        );
        assert_eq!(rig.current(), "releases/0.1.0", "{begin_fails}");
        assert!(
            !rig.journal().contains("\"step\":\"committed\""),
            "{begin_fails}: the candidate was committed: {}",
            rig.journal()
        );
        assert!(!switch::commit_stalled("t-r7-n1"));
        fail_steps(&rig, "");
    }
}

/// Review r3, Astra #12: the new helperd's rollback could not put web's saved plist back (transiently), reloaded web
/// anyway under the release's plist and recorded `rollback-restarts ok`; the old helperd then put the plist back on
/// disk, saw that line and never reloaded web, so launchd kept the candidate's arguments. A missing saved copy was also
/// skipped without a word.
#[test]
fn a_restart_after_a_failed_plist_restore_is_not_ok_and_the_repair_reloads() {
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-r12");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let backup = bold_helperd::plists::backup_dir(&rig.cfg, "t-r12");
    let saved = backup.join("co.boldos.web.plist");
    let good = std::fs::read(&saved).unwrap();
    std::fs::write(&saved, "").unwrap();
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    {
        let s = new.s.lock().unwrap();
        assert!(
            !s.reloads.contains(&"web".to_string()),
            "web is not reloaded under the release's plist: {:?}",
            s.reloads
        );
    }
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("fail"), "{line:?}");
    // The copy is good again: the old helperd puts it back and reloads web under it.
    std::fs::write(&saved, &good).unwrap();
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(
        back.s.lock().unwrap().reloads.contains(&"web".to_string()),
        "{:?}",
        back.s.lock().unwrap().reloads
    );
    assert_eq!(plist_text(&rig, "web").as_bytes(), &good[..]);

    // A saved copy that is missing altogether is a failure, not a silent skip.
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r12b").0, ExitCode::Ok);
    let backup = bold_helperd::plists::backup_dir(&rig.cfg, "t-r12b");
    std::fs::remove_file(backup.join("co.boldos.web.plist")).unwrap();
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    assert!(
        rig.journal().contains("web: the saved copy is missing"),
        "{}",
        rig.journal()
    );
}

/// Review r3, O-R1 (a): a rollback that did not finish reran `restart_moved` at every helperd start, and each pass
/// restarted every moved row again, also one the first pass had already put on the old release.
#[test]
fn a_rollback_retry_does_not_restart_a_row_already_on_the_old_release() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-r1a");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        s.red = true;
        s.kick_fails = vec!["web".into()];
        s.start_works = false;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert!(
        new.s
            .lock()
            .unwrap()
            .restarts
            .contains(&"row canary".to_string()),
        "the first pass puts canary back"
    );
    for pass in 0..2 {
        let back = new_successor(&rig, &new, 12 + pass);
        assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
        let r = back.s.lock().unwrap().restarts.clone();
        assert!(!r.contains(&"row canary".to_string()), "{pass}: {r:?}");
        let line = back_restarts(&rig);
        assert!(
            strs_of(&line, "already_back").contains(&"row canary".to_string()),
            "{line:?}"
        );
    }
    // Negative control: a row still on the new release is restarted by the retry.
    let back = new_successor(&rig, &new, 20);
    {
        let mut s = back.s.lock().unwrap();
        let c = s.rows.iter_mut().find(|r| r.id == "canary").unwrap();
        c.exe = Some(rig.exe("0.2.0", "bold-canary"));
    }
    switch::resume(&rig.ctx(), &back);
    assert!(back
        .s
        .lock()
        .unwrap()
        .restarts
        .contains(&"row canary".to_string()));
}

/// A copy of `f`'s processes under a new helperd on the old release (`successor` consumes its input).
fn new_successor(rig: &Rig, f: &Fake, pid: u32) -> Fake {
    let s = f.s.lock().unwrap();
    let next = Fake::new(rig, "0.1.0", pid);
    {
        let mut n = next.s.lock().unwrap();
        n.web = s.web.clone();
        n.supd = s.supd.clone();
        n.trees = s.trees.clone();
        n.rows = s.rows.clone();
        n.kick_fails = s.kick_fails.clone();
        n.start_works = s.start_works;
        n.web_down = s.web_down;
    }
    next
}

/// Review r3, O-R1 (c): a rollback that cannot finish stayed open for ever, and `update.rollback` answered "not soaking,
/// try again in a minute" each time. Now it tries once more under the lock; with `accept_as_is` a rollback that still
/// does not finish is closed as `rollback-accepted`, the dead-man is disarmed, and verify stays red until the next good
/// update.
#[test]
fn update_rollback_retries_a_stuck_rollback_and_can_accept_it_as_is() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r1c").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        s.red = true;
        s.kick_fails = vec!["web".into()];
        s.start_works = false;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    let ctx = rig.ctx();
    // Without the flag: one more try (web is started again), then exit 70 that names the way out.
    let o = switch::open_switch(&rig.cfg).unwrap();
    let before = back.s.lock().unwrap().restarts.len();
    let (code, env) = update::ask_abort_with(&ctx, &back, &o, false);
    assert_eq!(code, ExitCode::Internal, "{:?}", env.error);
    assert!(
        back.s.lock().unwrap().restarts.len() > before,
        "it tried again"
    );
    assert!(
        env.suggestion
            .unwrap_or_default()
            .contains("boldos update rollback --accept-as-is"),
        "{:?}",
        env.error
    );
    assert!(switch::open_switch(&rig.cfg).is_some());
    assert_eq!(ctx.holder(), None, "the lock is free again");
    // With it: closed as rollback-accepted, the dead-man disarmed, verify red.
    let o = switch::open_switch(&rig.cfg).unwrap();
    let (code, env) = update::ask_abort_with(&ctx, &back, &o, true);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("outcome").as_deref(),
        Some("rollback-accepted")
    );
    assert!(switch::open_switch(&rig.cfg).is_none());
    assert!(!rig.plist().is_file(), "the dead-man is disarmed");
    assert!(rig
        .journal()
        .contains("\"step\":\"end\",\"state\":\"rollback-accepted\""));
    let v = update_status::verify_line(&rig.cfg);
    assert!(v.failed(), "{v:?}");
    assert_eq!(v.got, "rollback-accepted");
    assert!(
        v.detail.contains("the next good update clears this"),
        "{v:?}"
    );
    // The next good update clears it.
    rig.stage("0.3.0");
    let next = back.successor("0.1.0", 13, &rig);
    {
        let mut s = next.s.lock().unwrap();
        (s.red, s.start_works) = (false, true);
        s.kick_fails.clear();
    }
    assert_eq!(update::apply(&ctx, &next, "t-r1c-next").0, ExitCode::Ok);
    let newer = next.successor("0.3.0", 14, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &newer), Some(End::Committed));
    assert!(!update_status::verify_line(&rig.cfg).failed());

    // Negative control: a retry that works ends the rollback with no flag.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r1c2").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        s.red = true;
        s.kick_fails = vec!["web".into()];
        s.start_works = false;
    }
    switch::resume(&rig.ctx(), &new);
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    back.s.lock().unwrap().start_works = true;
    let o = switch::open_switch(&rig.cfg).unwrap();
    let (code, env) = update::ask_abort_with(&rig.ctx(), &back, &o, false);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("outcome").as_deref(),
        Some("rolled_back")
    );
    assert!(!update_status::verify_line(&rig.cfg).failed());
}

/// Review r4, Astra #10: the rollback recorded `rolled_back` (and disarmed, and dropped the saved plists) without a
/// final check that the moved daemons run from the old release. Now a daemon still on the new release keeps it open.
#[test]
fn a_rollback_is_not_finished_while_a_moved_daemon_runs_the_new_release() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-10").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    // web came back on the new release (a restart that reported success, an old launchd plist): not back.
    back.s.lock().unwrap().web.exe = rig.exe("0.2.0", "bold-web");
    let o = switch::open_switch(&rig.cfg).unwrap();
    // The restarts already ran (`rollback-restarts ok`), so only the final check can see it.
    assert!(
        o.back().is_some_and(|b| b.restarts_done),
        "{}",
        rig.journal()
    );
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    assert!(rig.journal().contains("web: runs "), "{}", rig.journal());
    assert!(rig.plist().is_file(), "the dead-man stays armed");
    // Negative control: web on the old release, and the rollback ends.
    back.s.lock().unwrap().web.exe = rig.exe("0.1.0", "bold-web");
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
}

/// Review r4, Astra #15: `update.rollback` on a rollback that did not finish read `resume`'s None (here: the journal
/// cannot be reopened for append) as `rolled_back` and answered success, though nothing was done. Now it fails.
#[test]
fn a_rollback_retry_whose_journal_cannot_be_reopened_is_not_rolled_back() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r4-15").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        s.red = true;
        s.kick_fails = vec!["web".into()];
        s.start_works = false;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    back.s.lock().unwrap().start_works = true;
    let o = switch::open_switch(&rig.cfg).unwrap();
    let ro =
        |mode| std::fs::set_permissions(&o.path, std::fs::Permissions::from_mode(mode)).unwrap();
    ro(0o444);
    let (code, env) = update::ask_abort_with(&rig.ctx(), &back, &o, false);
    ro(0o644);
    assert_eq!(code, ExitCode::Internal, "{env:?}");
    assert!(
        env.error.unwrap_or_default().contains("cannot be reopened"),
        "not a success"
    );
    assert!(switch::open_switch(&rig.cfg).is_some());
    // Negative control: the journal opens again, and the same retry finishes the rollback.
    let (code, env) = update::ask_abort_with(&rig.ctx(), &back, &o, false);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("outcome").as_deref(),
        Some("rolled_back")
    );
}

/// Review r2, Astra #9: a saved plist that cannot be put back (here an empty copy) no longer ends `rolled_back` with
/// the copies deleted. Review r4, Astra #10: when it is helperd's own plist, the new helperd no longer reloads itself
/// (that loaded the release's plist against the old program); the rollback stays open and a later pass reloads.
#[test]
fn a_rollback_whose_plist_cannot_be_put_back_keeps_the_copies_and_is_not_rolled_back() {
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-inc-p");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let backup = bold_helperd::plists::backup_dir(&rig.cfg, "t-inc-p");
    let good = std::fs::read(backup.join("co.boldos.helperd.plist")).unwrap();
    std::fs::write(backup.join("co.boldos.helperd.plist"), "").unwrap();
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::RollbackFailed));
    {
        let s = new.s.lock().unwrap();
        assert_eq!(
            (s.me_reloads, s.me_restarts),
            (0, 0),
            "helperd does not reload itself over a plist it did not put back"
        );
    }
    assert!(rig
        .journal()
        .contains("helperd: its saved plist was not put back"));
    assert!(backup.is_dir(), "the saved plists stay");
    assert_eq!(
        rig.status().str_of("state").as_deref(),
        Some("rollback-failed")
    );
    // Negative control: a good copy again; the next pass puts it back, reloads helperd, and the old one finishes.
    std::fs::write(backup.join("co.boldos.helperd.plist"), &good).unwrap();
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(new.s.lock().unwrap().me_reloads, 1);
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert_eq!(plist_text(&rig, "helperd").as_bytes(), &good[..]);
    assert!(!backup.exists());
}

/// Apply 0.2.0 over 0.1.0 with `edit` run on the 0.2.0 release first, then the new helperd's resume. Returns
/// what the old helperd restarted during the switch.
fn switched(rig: &Rig, txn: &str, edit: impl Fn(&Path)) -> Vec<String> {
    rig.stage("0.2.0");
    edit(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, txn);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let restarts = old.s.lock().unwrap().restarts.clone();
    let new = old.successor("0.2.0", 11, rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    restarts
}

#[test]
fn a_changed_s6_binary_restarts_the_supervisor_the_clean_way_and_an_unchanged_one_does_not() {
    // Changed: the adopted s6-supervise processes would keep the old binary through a plain restart.
    let rig = Rig::new();
    let restarts = switched(&rig, "t-s6-1", |rel| {
        std::fs::write(rel.join("libexec/s6/bin/s6-supervise"), "s6-supervise v2\n").unwrap();
    });
    assert!(restarts.contains(&"supd clean".to_string()), "{restarts:?}");
    assert!(!restarts.contains(&"supd".to_string()));

    // Unchanged s6 bytes (and an unchanged bold-sup): supd is left alone.
    let rig = Rig::new();
    let restarts = switched(&rig, "t-s6-2", |_| {});
    assert!(
        !restarts.iter().any(|r| r.starts_with("supd")),
        "{restarts:?}"
    );
}

/// Write a release's `DIGESTS` the way build-pkg does: one line per program, from the given (unsigned) content.
fn write_digests(rel: &Path, lines: &[(&str, &str)]) {
    let text: String = lines
        .iter()
        .map(|(p, c)| format!("{}  {p}\n", hex(&sha(c))))
        .collect();
    std::fs::write(rel.join("DIGESTS"), text).unwrap();
}
fn sha(s: &str) -> [u8; 32] {
    bold_helperd::crypto::sha256(s.as_bytes())
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn signed_bytes_differ_but_unsigned_digests_match_so_nothing_restarts() {
    // The test Mac, 2026-12-11: every Developer ID signature carries a timestamp, so two builds of the same s6 differ
    // byte for byte. With matching DIGESTS the supervisor and its workloads are left alone.
    let same = [
        ("libexec/s6/bin/s6-supervise", "s6 src v1"),
        ("libexec/s6/bin/s6-log", "s6 log v1"),
    ];
    let rig = Rig::new();
    write_digests(&rig.boldos().join("releases/0.1.0"), &same);
    let restarts = switched(&rig, "t-dig-1", |rel| {
        std::fs::write(
            rel.join("libexec/s6/bin/s6-supervise"),
            "s6-supervise v1 + another signature\n",
        )
        .unwrap();
        write_digests(rel, &same);
    });
    assert!(
        !restarts.iter().any(|r| r.starts_with("supd")),
        "{restarts:?}"
    );

    // Negative control: a real change in the unsigned digests still restarts the supervisor clean.
    let rig = Rig::new();
    write_digests(&rig.boldos().join("releases/0.1.0"), &same);
    let restarts = switched(&rig, "t-dig-2", |rel| {
        write_digests(
            rel,
            &[
                ("libexec/s6/bin/s6-supervise", "s6 src v2"),
                ("libexec/s6/bin/s6-log", "s6 log v1"),
            ],
        );
    });
    assert!(restarts.contains(&"supd clean".to_string()), "{restarts:?}");
}

/// The supervisor program is compared by its unsigned digest too: a new signature alone restarts no supervisor.
#[test]
fn a_supervisor_with_only_a_new_signature_is_not_restarted() {
    let sh = LIFEBOAT_SH.replace("render_lifeboat()", "render_rootsupd()")
        + "render_appsupd() { render_rootsupd; }\n";
    for (src, restarted) in [("sup src v1", false), ("sup src v2", true)] {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.cfg.launch_daemons).unwrap();
        for d in ["rootsupd", "appsupd"] {
            let plist = bold_helperd::plists::path(&rig.cfg, d);
            std::fs::write(plist, "<plist>lifeboat</plist>\n").unwrap();
        }
        let s6 = [
            ("libexec/s6/bin/s6-supervise", "s6 src v1"),
            ("libexec/s6/bin/s6-log", "s6 log v1"),
        ];
        let with = |sup| [s6[0], s6[1], ("bin/bold-sup", sup)];
        write_digests(&rig.boldos().join("releases/0.1.0"), &with("sup src v1"));
        let restarts = switched(&rig, "t-dig-sup", |rel| {
            std::fs::write(rel.join("bin/bold-sup"), "sup + another signature\n").unwrap();
            std::fs::create_dir_all(rel.join("libexec")).unwrap();
            std::fs::write(rel.join("libexec/plists.sh"), &sh).unwrap();
            write_digests(rel, &with(src));
        });
        for d in ["supd", "rootsupd", "appsupd"] {
            assert_eq!(
                restarts.iter().any(|r| r == d),
                restarted,
                "{d}: {restarts:?}"
            );
        }
    }
}

/// Review r2, Astra #11 (the host side): `RealHost::restart_row` sent a bare `restart`, which the supervisor reads as a
/// manual start, so a row a person stopped came back. Now a `userStopped` row is skipped, the restart carries
/// `--keep-stopped`, and an old bold-sup CLI that refuses the flag (exit 64) gets the restart again without it.
#[test]
fn the_real_host_never_restarts_a_row_a_person_stopped() {
    let rig = Rig::new();
    let f = rig.root.join("fake");
    let r = rig.root.display();
    // `status` lists canary (userStopped) and web2 (running); `old-cli` makes the flag exit 64 like an old client.
    script(
        &f.join("bold-sup"),
        &format!(
            "a=\"$*\"; echo \"${{a%% --namespace*}}\" >> '{r}/sup-argv.log'\n\
             case \"$1\" in\n\
             status) echo '{{\"ok\":true,\"children\":[{{\"id\":\"canary\",\"state\":\"stopped\",\"userStopped\":true}},{{\"id\":\"web2\",\"state\":\"running\",\"userStopped\":false}}]}}' ;;\n\
             restart) for a in \"$@\"; do [ \"$a\" = --keep-stopped ] && [ -e '{r}/old-cli' ] && exit 64; done; echo '{{\"ok\":true}}' ;;\n\
             esac\n"
        ),
    );
    let mut cfg = rig.cfg.clone();
    cfg.sup_exe = f.join("bold-sup");
    let ctx = Ctx::open(cfg).unwrap();
    let host = host::RealHost { ctx: &ctx };
    let argv = || {
        std::fs::read_to_string(rig.root.join("sup-argv.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(host.restart_row("canary").unwrap(), RowRestart::Skipped);
    assert!(
        !argv().iter().any(|l| l.starts_with("restart")),
        "a stopped row is not restarted: {:?}",
        argv()
    );
    // Negative control: a running row is restarted, with the flag.
    assert_eq!(host.restart_row("web2").unwrap(), RowRestart::Restarted);
    assert!(
        argv().contains(&"restart web2 --keep-stopped --json".to_string()),
        "{:?}",
        argv()
    );
    // An old CLI refuses the flag: the same restart again without it.
    std::fs::write(rig.root.join("old-cli"), "").unwrap();
    let _ = std::fs::remove_file(rig.root.join("sup-argv.log"));
    host.restart_row("web2").unwrap();
    assert_eq!(
        argv(),
        [
            "status --json",
            "restart web2 --keep-stopped --json",
            "restart web2 --json"
        ]
    );
}

#[test]
fn the_clean_supervisor_restart_drains_shuts_down_starts_and_undrains_in_that_order() {
    let rig = Rig::new();
    let f = rig.root.join("fake");
    let r = rig.root.display();
    script(
        &f.join("bold-sup"),
        &format!("echo \"sup $1\" >> '{r}/launchctl.log'\necho '{{\"ok\":true}}'\n"),
    );
    let mut cfg = rig.cfg.clone();
    cfg.sup_exe = f.join("bold-sup");
    let ctx = Ctx::open(cfg).unwrap();
    let host = host::RealHost { ctx: &ctx };
    host.restart_supervisor_clean(false).unwrap();
    let log = std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap();
    let at = |w: &str| {
        log.find(w)
            .unwrap_or_else(|| panic!("{w} is missing from {log}"))
    };
    assert!(at("sup drain") < at("sup shutdown"));
    assert!(at("sup shutdown") < at("kickstart -k system/co.boldos.supd"));
    assert!(at("kickstart -k system/co.boldos.supd") < at("sup undrain"));
    // A supervisor that will not drain stops the restart before anything is shut down.
    script(
        &f.join("bold-sup"),
        &format!("echo \"sup $1\" >> '{r}/launchctl.log'\necho '{{\"ok\":false}}'\nexit 1\n"),
    );
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    assert!(host.restart_supervisor_clean(false).is_err());
    let log = std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap();
    assert!(
        !log.contains("shutdown") && !log.contains("kickstart"),
        "{log}"
    );
    assert!(
        log.contains("sup undrain"),
        "the rows that did stop start again: {log}"
    );
}

/// The invariant "the battery row stops, charging ends ON": a reload of the root supervisor whose tree does not
/// confirm its shutdown still turns charging on, from helperd, before the bootout. A tree that confirms needs no help.
#[test]
fn a_root_tree_that_does_not_answer_gets_charging_turned_on_before_its_bootout() {
    let rig = Rig::new();
    let r = rig.root.display();
    let f = rig.root.join("fake");
    std::fs::create_dir_all(rig.boldos().join("bin")).unwrap();
    script(
        &rig.boldos().join("bin/bold-power"),
        &format!("echo \"power $*\" >> '{r}/launchctl.log'\n"),
    );
    script(
        &f.join("bold-sup"),
        &format!("echo \"sup $1\" >> '{r}/launchctl.log'\nexit 1\n"),
    );
    let cfg = rig.cfg.clone();
    let ctx = Ctx::open(cfg).unwrap();
    std::fs::create_dir_all(&ctx.cfg.launch_daemons).unwrap();
    std::fs::write(bold_helperd::plists::path(&ctx.cfg, "rootsupd"), "<plist/>").unwrap();
    let host = host::RealHost { ctx: &ctx };
    let log = || std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap_or_default();
    let at = |l: &str, w: &str| {
        l.find(w)
            .unwrap_or_else(|| panic!("{w} is missing from {l}"))
    };
    // No battery row in the root registry: nothing holds charging off, so helperd leaves the power tool alone.
    host.reload_daemon("rootsupd").unwrap();
    assert!(!log().contains("power"), "{}", log());
    // A battery row, and a tree that fails its shutdown: charging on, and before the bootout.
    std::fs::create_dir_all(bold_helperd::registry::dir(&ctx.cfg)).unwrap();
    std::fs::write(
        bold_helperd::tree::Tree::Root.registry_path(&ctx.cfg),
        r#"{"format":1,"rows":[{"id":"battery","run":["/x"]}]}"#,
    )
    .unwrap();
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    host.reload_daemon("rootsupd").unwrap();
    let l = log();
    assert!(
        at(&l, "sup shutdown") < at(&l, "power charge set on"),
        "{l}"
    );
    assert!(
        at(&l, "power charge set on") < at(&l, "bootout system/co.boldos.rootsupd"),
        "{l}"
    );
    // A tree that confirms its shutdown stops its own rows: helperd does not run the power tool.
    script(
        &f.join("bold-sup"),
        &format!("echo \"sup $1\" >> '{r}/launchctl.log'\necho '{{\"ok\":true}}'\n"),
    );
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    host.reload_daemon("rootsupd").unwrap();
    assert!(!log().contains("power"), "{}", log());
}

/// The signed feed (2026-12-17): a feed with no signature, a changed feed, a good signature that is not the pinned
/// team's Developer ID, an expired feed and one older than the last accepted are refused with exit 4 before any pkg
/// is downloaded. A good one is accepted, and its time is kept.
#[test]
fn an_unsigned_changed_foreign_expired_or_older_feed_is_refused_before_any_download() {
    let mut rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let host = Fake::new(&rig, "0.1.0", 10);
    let root = rig.root.clone();
    let refused = |ctx: &Ctx, txn: &str| {
        let (code, env) = update::apply(ctx, &host, txn);
        assert_eq!(code, ExitCode::RefusedByPolicy, "{:?}", env.error);
        let log = std::fs::read_to_string(root.join("curl.log")).unwrap_or_default();
        assert!(
            !log.contains("BoldOS-0.2.0.pkg"),
            "no pkg was downloaded: {log}"
        );
        assert!(!root.join("installer.log").exists());
        let data = env.data.unwrap();
        (
            data.str_of("check").unwrap_or_default(),
            env.error.unwrap_or_default(),
        )
    };
    let ctx = rig.ctx();
    let sig = rig.root.join("feed.json.sig");
    let good = std::fs::read(&sig).unwrap();
    std::fs::remove_file(&sig).unwrap();
    assert_eq!(refused(&ctx, "t-sig-1").0, "feed_signature");
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(feed_signature)")
    );
    std::fs::write(&sig, &good).unwrap();
    let feed = rig.root.join("feed.json");
    let text = std::fs::read_to_string(&feed).unwrap();
    std::fs::write(&feed, text.replace("0.2.0", "0.3.0")).unwrap();
    assert_eq!(refused(&ctx, "t-sig-2").0, "feed_signature");
    std::fs::write(&feed, &text).unwrap();
    // The real requirement: a good ad-hoc signature is not a Developer ID of the pinned team.
    rig.cfg.feed_requirement = None;
    let (check, why) = refused(&rig.ctx(), "t-sig-3");
    assert_eq!(check, "feed_signature");
    assert!(why.contains(&format!("Team ID {TEAM}")), "{why}");
    rig.cfg.feed_requirement = Some(format!("identifier \"{FEED_ID}\""));
    let now = bold_proto::time::now_ms() / 1000;
    rig.sign_feed(now - 2 * 86_400, now - 60);
    assert_eq!(refused(&ctx, "t-sig-4").0, "feed_expired");
    // A good feed is accepted and its time kept; then an older one is refused.
    rig.sign_feed(now - 60, now + 86_400);
    assert_eq!(update::check(&ctx).0, ExitCode::Ok);
    assert_eq!(rig.status().str_of("label").as_deref(), Some("available"));
    let kept = std::fs::read_to_string(update::feed_accepted_path(&rig.cfg)).unwrap();
    assert!(kept.contains(&(now - 60).to_string()), "{kept}");
    rig.sign_feed(now - 3600, now + 86_400);
    assert_eq!(refused(&ctx, "t-sig-5").0, "feed_rollback");
}

#[test]
fn a_wrong_team_a_lower_version_and_a_missing_dead_man_are_refused() {
    let rig = Rig::new();
    rig.feed("0.2.0", b"pkg");
    rig.pkgutil("ZZZZZ99999");
    let ctx = rig.ctx();
    let host = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &host, "t-up-5");
    assert_eq!(code, ExitCode::RefusedByPolicy);
    assert!(env.error.unwrap().contains("ZZZZZ99999"));
    assert!(
        !rig.root.join("installer.log").exists(),
        "the installer never ran"
    );
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(team_id)")
    );
    // a hash mismatch is refused the same way
    rig.pkgutil(TEAM);
    std::fs::write(rig.root.join("pkg.bin"), b"PKG").unwrap();
    let (code, env) = update::apply(&ctx, &host, "t-up-6");
    assert_eq!(code, ExitCode::RefusedByPolicy);
    assert_eq!(env.data.unwrap().str_of("check").as_deref(), Some("sha256"));

    rig.release("0.0.9");
    let r = switch::begin(
        &ctx,
        &host,
        Mode::Update,
        bold_helperd::feed::Version(0, 0, 9),
        "t-up-7",
    )
    .unwrap_err();
    assert_eq!((r.exit, r.check), (ExitCode::RefusedByPolicy, "version"));

    rig.release("0.3.0");
    let mut cfg = rig.cfg.clone();
    cfg.launchctl = PathBuf::new();
    let r = switch::begin(
        &Ctx::open(cfg).unwrap(),
        &host,
        Mode::Update,
        bold_helperd::feed::Version(0, 3, 0),
        "t-up-8",
    )
    .unwrap_err();
    assert_eq!(r.check, "no_deadman");
    assert_eq!(rig.current(), "releases/0.1.0", "no refusal moved a link");
    assert!(!rig.plist().is_file());
    assert!(
        switch::open_switch(&rig.cfg).is_none(),
        "every refused journal is closed"
    );
}

/// The downgrade gap (docs/parts/update.md, "Trust"): the feed is not signed, so it can name 0.2.0 and point at the
/// real signed pkg of 0.1.0. The version inside the signed pkg is read before the Installer, which would run that
/// old pkg's scripts as root, and the pkg is refused.
#[test]
fn a_feed_that_names_a_newer_version_but_serves_an_older_signed_pkg_is_refused_before_the_installer(
) {
    let rig = Rig::new();
    rig.feed("0.2.0", b"the signed pkg of 0.1.0");
    let ctx = rig.ctx();
    let host = Fake::new(&rig, "0.1.0", 10);
    for (inside, txn) in [("0.1.0", "t-dg-1"), ("0.3.0", "t-dg-2")] {
        std::fs::write(rig.root.join("pkg.version"), inside).unwrap();
        let (code, env) = update::apply(&ctx, &host, txn);
        assert_eq!(code, ExitCode::RefusedByPolicy, "{inside}: {:?}", env.error);
        assert_eq!(
            env.data.unwrap().str_of("check").as_deref(),
            Some("version")
        );
        assert!(env.error.unwrap().contains(&format!("is {inside}")));
        assert!(
            !rig.root.join("installer.log").exists(),
            "{inside}: the installer never ran"
        );
    }
    // Negative control: the refusal came from reading the pkg, not from an earlier check.
    assert!(std::fs::read_to_string(rig.root.join("expand.log"))
        .unwrap()
        .contains("--expand"));
    let pkg_dir = bold_helperd::layout::dir(&rig.cfg).join("pkg");
    assert_eq!(
        std::fs::read_dir(&pkg_dir).unwrap().count(),
        0,
        "nothing is left"
    );
    assert_eq!(rig.current(), "releases/0.1.0");
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(version)")
    );
    // The same feed with the matching pkg goes on to the Installer and the switch.
    std::fs::write(rig.root.join("pkg.version"), "0.2.0").unwrap();
    let (code, env) = update::apply(&ctx, &host, "t-dg-3");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(rig.root.join("installer.log").exists());
    assert_eq!(rig.current(), "releases/0.2.0");
}

#[test]
fn prune_keeps_three_and_any_release_in_use() {
    let rig = Rig::new();
    for v in ["0.2.0", "0.3.0", "0.4.0", "0.5.0"] {
        rig.release(v);
    }
    let b = rig.boldos();
    std::fs::remove_file(b.join("current")).unwrap();
    std::os::unix::fs::symlink("releases/0.5.0", b.join("current")).unwrap();
    std::os::unix::fs::symlink("releases/0.4.0", b.join("previous")).unwrap();
    std::fs::write(
        rig.root.join("ps.out"),
        format!("/sbin/launchd\n{}\n", rig.exe("0.1.0", "bold-canary")),
    )
    .unwrap();
    let removed = prune::run(&rig.ctx());
    assert_eq!(removed, ["0.2.0"]);
    for v in ["0.1.0", "0.3.0", "0.4.0", "0.5.0"] {
        assert!(b.join("releases").join(v).is_dir(), "{v} kept");
    }
}

// ── the stable launchers (launchers.rs) ─────────────────────────────────────────────────────────

const OLD_SCRIPT: &str = "#!/bin/sh\nexec /Library/BoldOS/current/bin/x \"$@\"\n";
const LAUNCH_BIN: &[u8] = b"\xcf\xfa\xed\xfe signed launcher bytes";

fn bin_dir(rig: &Rig) -> PathBuf {
    rig.boldos().join("bin")
}

/// An older box: `bin/<name>` are the unsigned scripts.
fn old_launchers(rig: &Rig) {
    std::fs::create_dir_all(bin_dir(rig)).unwrap();
    for n in bold_helperd::launchers::NAMES {
        script(&bin_dir(rig).join(n), &OLD_SCRIPT["#!/bin/sh\n".len()..]);
    }
}

fn with_launcher(rel: &Path) {
    std::fs::write(rel.join("libexec/bold-launch"), LAUNCH_BIN).unwrap();
}

#[test]
fn the_switch_replaces_script_launchers_and_leaves_identical_ones_alone() {
    let rig = Rig::new();
    old_launchers(&rig);
    switched(&rig, "t-l-1", with_launcher);
    for n in bold_helperd::launchers::NAMES {
        let p = bin_dir(&rig).join(n);
        assert_eq!(std::fs::read(&p).unwrap(), LAUNCH_BIN, "{n}");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    assert!(rig.journal().contains("\"launchers\""), "{}", rig.journal());
    assert!(!bin_dir(&rig).join(".bold-sup.new").exists());

    // Identical already: not rewritten (the mtime is the proof; a rewrite would move it).
    let rig = Rig::new();
    old_launchers(&rig);
    for n in bold_helperd::launchers::NAMES {
        std::fs::write(bin_dir(&rig).join(n), LAUNCH_BIN).unwrap();
    }
    let before = std::fs::metadata(bin_dir(&rig).join("boldos"))
        .unwrap()
        .modified()
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    switched(&rig, "t-l-2", with_launcher);
    let after = std::fs::metadata(bin_dir(&rig).join("boldos"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after);
}

#[test]
fn a_release_without_a_launcher_leaves_bin_alone() {
    let rig = Rig::new();
    old_launchers(&rig);
    switched(&rig, "t-l-3", |_| {});
    for n in bold_helperd::launchers::NAMES {
        assert_eq!(
            std::fs::read_to_string(bin_dir(&rig).join(n)).unwrap(),
            OLD_SCRIPT,
            "{n}"
        );
    }
    assert!(!rig.journal().contains("\"launchers\""));
}

#[test]
fn a_symlink_at_the_destination_is_refused_and_not_followed() {
    let rig = Rig::new();
    old_launchers(&rig);
    let victim = rig.root.join("victim");
    std::fs::write(&victim, "keep me\n").unwrap();
    let dst = bin_dir(&rig).join("bold-web");
    std::fs::remove_file(&dst).unwrap();
    std::os::unix::fs::symlink(&victim, &dst).unwrap();
    // The update itself still commits: a refresh failure is not a failed update.
    switched(&rig, "t-l-4", with_launcher);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    assert!(std::fs::symlink_metadata(&dst)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(bin_dir(&rig).join("bold-sup")).unwrap(),
        LAUNCH_BIN
    );
    assert!(rig.journal().contains("a symlink"), "{}", rig.journal());
}

#[test]
fn a_rollback_keeps_the_new_launcher() {
    let rig = Rig::new();
    old_launchers(&rig);
    rig.stage("0.2.0");
    with_launcher(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-l-5");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(rig.current(), "releases/0.1.0");
    for n in bold_helperd::launchers::NAMES {
        assert_eq!(
            std::fs::read(bin_dir(&rig).join(n)).unwrap(),
            LAUNCH_BIN,
            "{n}"
        );
    }
}

/// A release with one launcher per name (`libexec/launch/<name>`, each signed with its own identifier): each name gets
/// its own copy. A name with no copy and no shared `libexec/bold-launch` is refused; the others are still replaced.
#[test]
fn each_name_gets_its_own_launcher_copy() {
    let own = |n: &str| format!("\u{cf}\u{fa} launcher signed as {n}").into_bytes();
    let rig = Rig::new();
    old_launchers(&rig);
    switched(&rig, "t-l-6", |rel| {
        std::fs::create_dir_all(rel.join("libexec/launch")).unwrap();
        for n in bold_helperd::launchers::NAMES {
            if n != "bold-web" {
                std::fs::write(rel.join("libexec/launch").join(n), own(n)).unwrap();
            }
        }
    });
    for n in bold_helperd::launchers::NAMES {
        let got = std::fs::read(bin_dir(&rig).join(n)).unwrap();
        if n == "bold-web" {
            // Negative control: no copy for it, so the old script stays and the journal says why.
            assert_eq!(String::from_utf8(got).unwrap(), OLD_SCRIPT);
        } else {
            assert_eq!(got, own(n), "{n}");
        }
    }
    assert!(
        rig.journal()
            .contains("bold-web: the release has no launcher for it"),
        "{}",
        rig.journal()
    );
}

#[test]
fn verify_names_a_script_launcher_and_a_binary_one_and_is_never_red() {
    let rig = Rig::new();
    old_launchers(&rig);
    std::fs::write(bin_dir(&rig).join("boldos"), LAUNCH_BIN).unwrap();
    let lines = bold_helperd::launchers::verify_lines(&rig.cfg);
    let got = |n: &str| {
        lines
            .iter()
            .find(|l| l.check == format!("launcher {n}"))
            .unwrap()
            .got
            .clone()
    };
    assert_eq!(got("boldos"), "binary");
    assert_eq!(got("bold-sup"), "script");
    assert!(lines.iter().all(|l| !l.failed()));
}

// ── the LaunchDaemon plists (plists.rs) ─────────────────────────────────────────────────────────

/// The current renderer as one file: `plists.sh` with `names.sh` (which a release ships beside it) inlined, so a test
/// release needs only `libexec/plists.sh`, and the derived "old" renderers stay self-contained like a real old one.
fn plists_sh() -> String {
    const SOURCE: &str = ". \"$(dirname \"$0\")/names.sh\"\n";
    let text = include_str!("../../../scripts/release/pkg/plists.sh");
    assert!(
        text.contains(SOURCE),
        "plists.sh no longer sources names.sh this way"
    );
    text.replacen(
        SOURCE,
        include_str!("../../../scripts/release/pkg/names.sh"),
        1,
    )
}
const NICE20: &str = "<key>Nice</key><integer>-20</integer>";

/// An installed box from before the guard change: helperd's plist (the first `Nice`) says -5, web's has none.
fn old_plists_sh() -> String {
    plists_sh()
        .replacen(NICE20, "<key>Nice</key><integer>-5</integer>", 1)
        .replacen(NICE20, "", 1)
}

/// 0.1.0 ships the old renderer and its plists are on disk; 0.2.0 ships the real, current one.
fn plists_box(rig: &Rig) {
    std::fs::create_dir_all(rig.boldos().join("releases/0.1.0/libexec")).unwrap();
    std::fs::write(
        rig.boldos().join("releases/0.1.0/libexec/plists.sh"),
        old_plists_sh(),
    )
    .unwrap();
    std::fs::create_dir_all(&rig.cfg.launch_daemons).unwrap();
    for n in bold_helperd::plists::NAMES {
        let text = bold_helperd::plists::render(&rig.cfg, "releases/0.1.0", n).unwrap();
        std::fs::write(bold_helperd::plists::path(&rig.cfg, n), text).unwrap();
    }
}

fn with_plists(rel: &Path) {
    std::fs::create_dir_all(rel.join("libexec")).unwrap();
    std::fs::write(rel.join("libexec/plists.sh"), plists_sh()).unwrap();
}

fn plist_text(rig: &Rig, n: &str) -> String {
    std::fs::read_to_string(bold_helperd::plists::path(&rig.cfg, n)).unwrap()
}

fn launchctl_log(rig: &Rig) -> Vec<String> {
    std::fs::read_to_string(rig.root.join("launchctl.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn the_renderer_uses_the_ids_helperd_was_started_with() {
    let rig = Rig::new();
    plists_box(&rig);
    let h = plist_text(&rig, "helperd");
    for (flag, v) in [
        ("--owner-uid", "501"),
        ("--web-uid", "301"),
        ("--ctl-gid", "302"),
        ("--svc-uid", "303"),
        ("--svc-gid", "4294967294"),
    ] {
        assert!(
            h.contains(&format!("<string>{flag}</string><string>{v}</string>")),
            "{flag}: {h}"
        );
    }
    assert!(h.contains(&format!(
        "<string>{}/bin/bold-helperd</string>",
        rig.boldos().display()
    )));
    assert!(h.contains(&format!("{}/logs/helperd.stderr", rig.cfg.state.display())));
    // Negative control: another owner uid gives another plist.
    let mut other = rig.cfg.clone();
    other.owner_uid = Some(502);
    assert_ne!(
        bold_helperd::plists::render(&other, "releases/0.1.0", "helperd").unwrap(),
        h
    );
}

#[test]
fn a_changed_nice_is_rewritten_and_the_daemons_are_reloaded_not_kickstarted() {
    let rig = Rig::new();
    plists_box(&rig);
    assert!(plist_text(&rig, "helperd").contains("<integer>-5</integer>"));
    assert!(!plist_text(&rig, "web").contains("Nice"));
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-p-1");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    for n in ["helperd", "web"] {
        assert!(plist_text(&rig, n).contains(NICE20), "{n}");
    }
    let mode = |n: &str| {
        std::fs::metadata(bold_helperd::plists::path(&rig.cfg, n))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!((mode("helperd"), mode("web")), (0o644, 0o644));
    {
        let s = old.s.lock().unwrap();
        assert_eq!(
            s.reloads,
            ["web"],
            "web is reloaded; supd's plist is unchanged"
        );
        assert_eq!(
            (s.me_reloads, s.me_restarts),
            (1, 0),
            "helperd reloads itself in the same phase, no plain exit"
        );
        assert_eq!(s.restarts, ["row canary"]);
    }
    let j = rig.journal();
    assert!(
        j.contains("\"step\":\"plists\"") && j.contains("\"changed\":[\"helperd\",\"web\"]"),
        "{j}"
    );
    assert!(j.contains("\"reload\":true"), "{j}");
    assert!(
        j.find("\"step\":\"plists\"").unwrap()
            < j.find("\"step\":\"switch\",\"state\":\"ok\"")
                .unwrap_or(usize::MAX),
        "the plists step comes before the restarts: {j}"
    );
    // The new helperd goes on and commits; the saved copies go.
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert!(!bold_helperd::plists::backup_dir(&rig.cfg, "t-p-1").exists());
    assert!(plist_text(&rig, "helperd").contains(NICE20));
}

/// The renderer as it was before launchd's stdout got a file: no `StandardOutPath`, no cap list.
/// 2026-12-14 review: a dead-man fire after the switch rewrote plists used to `kickstart -k` the daemons, which runs
/// the old program with the new plist's arguments (an older bold-sup exits on an unknown flag). The fire now puts each
/// saved plist back and loads it.
#[test]
fn a_dead_man_fire_puts_rewritten_daemon_plists_back_and_reloads_them() {
    let rig = Rig::new();
    plists_box(&rig);
    let before: Vec<String> = ["helperd", "web", "supd"]
        .iter()
        .map(|n| plist_text(&rig, n))
        .collect();
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-fire-pl");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(plist_text(&rig, "helperd").contains(NICE20));
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        std::fs::read_to_string(dm.join("script-outcome"))
            .unwrap()
            .trim(),
        "restored"
    );
    let log = launchctl_log(&rig);
    for (i, n) in ["helperd", "web"].iter().enumerate() {
        assert_eq!(plist_text(&rig, n), before[i], "{n}: the old plist is back");
        let p = bold_helperd::plists::path(&rig.cfg, n);
        assert!(
            log.iter()
                .any(|l| l == &format!("bootstrap system {}", p.display())),
            "{n}: {log:?}"
        );
        assert!(
            log.contains(&format!("bootout system/co.boldos.{n}")),
            "{n}"
        );
        assert!(
            !log.contains(&format!("kickstart -k system/co.boldos.{n}")),
            "{n}"
        );
        assert!(
            switch::script_reloaded(&rig.cfg, &o.txn, n).is_file(),
            "{n}"
        );
    }
    // Negative control: supd's plist did not change, so it has no saved copy and gets the kickstart only.
    assert_eq!(plist_text(&rig, "supd"), before[2]);
    assert!(
        log.contains(&"kickstart -k system/co.boldos.supd".to_string()),
        "{log:?}"
    );
    assert!(!log
        .iter()
        .any(|l| l.contains("bootout system/co.boldos.supd")));
    assert!(!switch::script_reloaded(&rig.cfg, &o.txn, "supd").exists());
    // The old helperd finishes the rollback with the plists already in place.
    let back = old.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert_eq!(plist_text(&rig, "helperd"), before[0]);
}

/// Apply 0.2.0 (helperd's and web's plists change), let `prep` set the scene, then start the dead-man's fire script.
fn spawn_fire_after_plist_switch(
    rig: &Rig,
    txn: &str,
    prep: impl Fn(&Path),
) -> (switch::Open, std::process::Child) {
    plists_box(rig);
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, txn);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    prep(&bold_helperd::plists::backup_dir(&rig.cfg, txn));
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    let child = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .spawn()
        .unwrap();
    (o, child)
}

/// `spawn_fire_after_plist_switch`, run to its end. Returns the open switch, the launchctl log and the script outcome.
fn fire_after_plist_switch(
    rig: &Rig,
    txn: &str,
    prep: impl Fn(&Path),
) -> (switch::Open, Vec<String>, String) {
    let (o, mut child) = spawn_fire_after_plist_switch(rig, txn, prep);
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    assert!(child.wait().unwrap().success());
    let outcome = std::fs::read_to_string(dm.join("script-outcome"))
        .unwrap()
        .trim()
        .to_string();
    (o, launchctl_log(rig), outcome)
}

fn fire_log(rig: &Rig, o: &switch::Open) -> String {
    std::fs::read_to_string(switch::deadman_dir(&rig.cfg, &o.txn).join("fire.log"))
        .unwrap_or_default()
}

/// Review r2 finding 1 (fire part): the fire script copied any saved plist over the live one with no lint, so a 0-byte
/// copy from a full disk became helperd's plist. Now an empty copy is refused and the live plist stays. Review r3,
/// O-R4 / Astra #13: the daemon then got `kickstart -k`, which starts the old program under the release's plist; now
/// the job is left as it is.
#[test]
fn the_fire_keeps_the_live_plist_when_the_saved_copy_is_empty_and_leaves_the_job() {
    let rig = Rig::new();
    let (o, log, outcome) = fire_after_plist_switch(&rig, "t-f-empty", |b| {
        std::fs::write(b.join("co.boldos.helperd.plist"), "").unwrap();
    });
    let h = plist_text(&rig, "helperd");
    assert!(h.contains(NICE20), "the live plist is kept: {h:?}");
    assert!(
        !log.iter().any(|l| l.ends_with("system/co.boldos.helperd")
            && (l.starts_with("kickstart") || l.starts_with("bootout"))),
        "not restarted under the release's plist: {log:?}"
    );
    assert!(!switch::script_reloaded(&rig.cfg, &o.txn, "helperd").exists());
    assert_eq!(outcome, "partial");
    assert!(
        fire_log(&rig, &o).contains(
            "fire: co.boldos.helperd: the saved plist is empty or does not lint: left the job as it is"
        ),
        "{}",
        fire_log(&rig, &o)
    );
    // Negative control: web's copy is good, so it is put back and loaded.
    assert!(!plist_text(&rig, "web").contains(NICE20));
    assert!(switch::script_reloaded(&rig.cfg, &o.txn, "web").is_file());
    // The old helperd copies the note into the journal.
    let back = Fake::new(&rig, "0.1.0", 12);
    switch::resume(&rig.ctx(), &back);
    assert!(
        rig.journal().contains("\"step\":\"fire-notes\""),
        "{}",
        rig.journal()
    );
}

/// Review r2 finding 2: after `bootout` the script bootstrapped 5 times a second apart; an old program slow to exit
/// made every try fail and left the job unloaded. Now it waits until `launchctl print` no longer finds the job.
#[test]
fn the_fire_waits_for_a_slow_job_to_leave_before_it_bootstraps() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("slow.co.boldos.web"), "7").unwrap();
    let (o, log, outcome) = fire_after_plist_switch(&rig, "t-f-slow", |_| {});
    let p = bold_helperd::plists::path(&rig.cfg, "web");
    let boots = log
        .iter()
        .filter(|l| **l == format!("bootstrap system {}", p.display()))
        .count();
    assert_eq!(boots, 1, "one bootstrap, after the job left: {log:?}");
    assert!(switch::script_reloaded(&rig.cfg, &o.txn, "web").is_file());
    assert!(
        !rig.root.join("out.co.boldos.web").exists(),
        "web is loaded"
    );
    assert_eq!(outcome, "restored", "{}", fire_log(&rig, &o));
    // Negative control: helperd was not slow, so its wait is a single `print`.
    let prints = log
        .iter()
        .filter(|l| *l == "print system/co.boldos.helperd")
        .count();
    assert_eq!(prints, 1, "{log:?}");
}

/// Review r2 finding 2 put the release's plist (`.plist.cur`) back and loaded it when the saved plist would not
/// bootstrap. Review r3, O-R4 / Astra #13: that loads the new release's arguments against the old program, so the
/// release's plist is never loaded. Review r4, Astra #2: the script then removed its own job and left helperd
/// unloaded for good, with nothing left to finish the rollback. Now it keeps its job loaded and retries the bootstrap
/// of the saved (old) plist until launchd has helperd, and only then removes its job.
#[test]
fn a_saved_helperd_plist_that_will_not_load_is_retried_until_it_loads_never_the_release_plist() {
    let rig = Rig::new();
    std::fs::write(rig.root.join("bootstrap.reject"), "<integer>-5</integer>").unwrap();
    let (o, mut child) = spawn_fire_after_plist_switch(&rig, "t-f-rej", |_| {});
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let t0 = std::time::Instant::now();
    while !fire_log(&rig, &o).contains("retrying the bootstrap") {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}",
            fire_log(&rig, &o)
        );
        if let Some(st) = child.try_wait().unwrap() {
            panic!(
                "the fire ended ({st}) with helperd unloaded: {}",
                fire_log(&rig, &o)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Still retrying: the outcome is written (partial), the job and its plist stay, helperd is not loaded yet.
    assert_eq!(
        std::fs::read_to_string(dm.join("script-outcome"))
            .unwrap()
            .trim(),
        "partial"
    );
    assert!(rig.plist().is_file(), "the dead-man job stays loaded");
    assert!(rig.root.join("out.co.boldos.helperd").exists());
    assert!(fire_log(&rig, &o)
        .contains("fire: co.boldos.helperd: NOT LOADED: the saved plist did not load"));
    let h = plist_text(&rig, "helperd");
    assert!(
        !h.contains(NICE20) && h.contains("<integer>-5</integer>"),
        "the old plist stays on disk, never the release's: {h:?}"
    );
    assert!(!bold_helperd::plists::path(&rig.cfg, "helperd")
        .with_extension("plist.cur")
        .exists());
    // launchd takes the plist again: the next retry loads helperd and the job removes itself.
    std::fs::remove_file(rig.root.join("bootstrap.reject")).unwrap();
    let st = child.wait().unwrap();
    assert!(st.success());
    assert!(
        !rig.root.join("out.co.boldos.helperd").exists(),
        "helperd is loaded: {:?}",
        launchctl_log(&rig)
    );
    assert!(!rig.plist().is_file(), "the job removed itself after");
    assert!(switch::script_reloaded(&rig.cfg, &o.txn, "helperd").is_file());
    assert!(fire_log(&rig, &o).contains("fire: co.boldos.helperd: loaded again on a retry"));
    // A loaded helperd is never booted out by a retry: one bootout of it in all.
    let outs = launchctl_log(&rig)
        .iter()
        .filter(|l| *l == "bootout system/co.boldos.helperd")
        .count();
    assert_eq!(outs, 1);
    // Negative control: web's saved plist loads as before.
    assert!(switch::script_reloaded(&rig.cfg, &o.txn, "web").is_file());
}

/// Review r2 finding 10: a saved plist that could not be put back (`ok=0`) still went on to bootout/bootstrap the
/// live plist and wrote `reloaded-<name>`, which the rollback trusts. Then it got `kickstart -k` and no marker; since
/// review r3 (O-R4 / Astra #13) the job is left as it is (a kickstart runs the old program under the release's plist).
#[test]
fn a_plist_the_fire_cannot_put_back_is_not_marked_reloaded() {
    let rig = Rig::new();
    let (o, log, outcome) = fire_after_plist_switch(&rig, "t-f-cp", |_| {
        let p = bold_helperd::plists::path(&rig.cfg, "web");
        std::fs::create_dir_all(p.with_extension("plist.dm")).unwrap();
    });
    assert!(!switch::script_reloaded(&rig.cfg, &o.txn, "web").exists());
    assert!(
        !log.iter().any(|l| l.ends_with("system/co.boldos.web")),
        "{log:?}"
    );
    assert_eq!(outcome, "partial");
    assert!(fire_log(&rig, &o).contains(
        "fire: co.boldos.web: the saved plist could not be put back: left the job as it is"
    ));
    // Negative control: helperd's went back and is marked.
    assert!(switch::script_reloaded(&rig.cfg, &o.txn, "helperd").is_file());
}

/// Review r3, O-R1 (b): at its deadline the fire sent `kickstart -k` to supd and web even when the rollback had already
/// put them back on the old release (a rollback that did not finish leaves the dead-man armed), so they bounced. Now a
/// daemon whose program (launchd's pid, `lsof -d txt`) lies in the old release is left alone; helperd is still
/// kickstarted (its start finishes the rollback).
#[test]
fn the_fire_does_not_kickstart_a_daemon_already_on_the_old_release() {
    for on_old in [true, false] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        let (code, env) = update::apply(&rig.ctx(), &old, "t-f-old");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        let o = switch::open_switch(&rig.cfg).unwrap();
        let dm = switch::deadman_dir(&rig.cfg, &o.txn);
        std::fs::write(
            rig.root.join("lc.print"),
            "\tstate = running\n\tpid = 412\n",
        )
        .unwrap();
        let v = if on_old { "0.1.0" } else { "0.2.0" };
        script(
            &rig.root.join("fake/lsof"),
            &format!("echo p412\necho fcwd\necho n{}\n", rig.exe(v, "bold-web")),
        );
        let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
        let st = std::process::Command::new("/bin/sh")
            .arg(dm.join("fire.sh"))
            .status()
            .unwrap();
        assert!(st.success());
        let log = launchctl_log(&rig);
        for d in ["supd", "web"] {
            assert_eq!(
                log.contains(&format!("kickstart -k system/co.boldos.{d}")),
                !on_old,
                "{on_old} {d}: {log:?}"
            );
        }
        assert!(
            log.contains(&"kickstart -k system/co.boldos.helperd".to_string()),
            "{log:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dm.join("script-outcome"))
                .unwrap()
                .trim(),
            "restored"
        );
    }
}

/// 2026-12-14 review (r2, a full disk): the old plist is saved with a plain write, one plist at a time between the
/// rewrites, so a refused copy came after a live plist had already changed. Now every copy is saved first: a refused
/// copy (here web's, the second: a directory sits in its place) fails the switch with no live plist changed.
#[test]
fn a_backup_that_cannot_be_saved_fails_the_switch_before_any_live_plist_changes() {
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let backup = bold_helperd::plists::backup_dir(&rig.cfg, "t-p-bk");
    std::fs::create_dir_all(backup.join("co.boldos.web.plist/x")).unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, _) = update::apply(&rig.ctx(), &old, "t-p-bk");
    assert_ne!(code, ExitCode::Ok);
    let j = rig.journal();
    let line = j
        .lines()
        .find(|l| l.contains("\"step\":\"plists\""))
        .unwrap_or_else(|| panic!("{j}"));
    assert!(line.contains("\"changed\":[]"), "{line}");
    assert!(line.contains("web: cannot save the old plist"), "{line}");
    assert!(
        !j.lines()
            .any(|l| l.contains("\"step\":\"plists-restore\"") && !l.contains("\"restored\":[]")),
        "nothing to put back: {j}"
    );
    assert!(plist_text(&rig, "helperd").contains("<integer>-5</integer>"));
    // Negative control: with the way clear the same switch saves both copies and rewrites both plists.
    let rig2 = Rig::new();
    plists_box(&rig2);
    rig2.stage("0.2.0");
    with_plists(&rig2.boldos().join("releases/0.2.0"));
    let old2 = Fake::new(&rig2, "0.1.0", 10);
    assert_eq!(update::apply(&rig2.ctx(), &old2, "t-p-bk2").0, ExitCode::Ok);
    let b2 = bold_helperd::plists::backup_dir(&rig2.cfg, "t-p-bk2");
    for n in ["helperd", "web"] {
        assert!(
            !std::fs::read(b2.join(format!("co.boldos.{n}.plist")))
                .unwrap()
                .is_empty(),
            "{n}"
        );
    }
}

/// The rollback's `restore` refuses a saved copy that is empty, unreadable or does not lint, and keeps the live
/// plist (it used to write any copy back unlinted: a 0-byte copy became the plist).
#[test]
fn restore_refuses_an_empty_unreadable_or_unlintable_saved_copy_and_keeps_the_live_plist() {
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-p-rs").0, ExitCode::Ok);
    let backup = bold_helperd::plists::backup_dir(&rig.cfg, "t-p-rs");
    let live_h = plist_text(&rig, "helperd");
    let old_web = std::fs::read_to_string(backup.join("co.boldos.web.plist")).unwrap();
    std::fs::write(backup.join("co.boldos.helperd.plist"), "").unwrap();
    let (done, failed) = bold_helperd::plists::restore(&rig.cfg, &backup, &[]);
    assert_eq!(
        plist_text(&rig, "helperd"),
        live_h,
        "the live plist is kept"
    );
    assert!(
        failed.iter().any(|(n, w)| n == "helperd"
            && w.contains("empty")
            && w.contains("kept the live plist")),
        "{failed:?}"
    );
    // Negative control: web's copy is good and goes back.
    assert_eq!(done, ["web"]);
    assert_eq!(plist_text(&rig, "web"), old_web);
    // A copy that does not lint, and one that cannot be read (a directory in its place), are refused too.
    std::fs::write(backup.join("co.boldos.helperd.plist"), "garbage").unwrap();
    std::fs::remove_file(backup.join("co.boldos.web.plist")).unwrap();
    std::fs::create_dir(backup.join("co.boldos.web.plist")).unwrap();
    let web_now = plist_text(&rig, "web");
    let (done, failed) = bold_helperd::plists::restore(&rig.cfg, &backup, &[]);
    assert!(done.is_empty(), "{done:?}");
    assert_eq!(plist_text(&rig, "helperd"), live_h);
    assert_eq!(plist_text(&rig, "web"), web_now);
    let names: Vec<&str> = failed.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["helperd", "web"], "{failed:?}");
}

fn plists_sh_without_stdout_files() -> String {
    plists_sh()
        .lines()
        .filter(|l| !l.contains("StandardOutPath") && !l.contains("BOLD_LAUNCHD_LOGS"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every daemon's stdout lands in a file beside its stderr file, and the plist lists both for the size cap.
fn logs_ok(text: &str) -> bool {
    let key = |k: &str| {
        let open = format!("<key>{k}</key><string>");
        let rest = &text[text.find(&open)? + open.len()..];
        Some(rest[..rest.find("</string>")?].to_string())
    };
    let (Some(out), Some(err)) = (key("StandardOutPath"), key("StandardErrorPath")) else {
        return false;
    };
    out != err
        && std::path::Path::new(&out).parent() == std::path::Path::new(&err).parent()
        && key("BOLD_LAUNCHD_LOGS").is_some_and(|v| v == format!("{out}:{err}"))
}

#[test]
fn an_installed_box_without_stdout_files_gets_them_from_the_update_switch() {
    let rig = Rig::new();
    plists_box(&rig);
    std::fs::write(
        rig.boldos().join("releases/0.1.0/libexec/plists.sh"),
        plists_sh_without_stdout_files(),
    )
    .unwrap();
    for n in bold_helperd::plists::NAMES {
        let text = bold_helperd::plists::render(&rig.cfg, "releases/0.1.0", n).unwrap();
        std::fs::write(bold_helperd::plists::path(&rig.cfg, n), text).unwrap();
        // Negative control: the checker does fail the old plist.
        assert!(!logs_ok(&plist_text(&rig, n)), "{n}: old plist passed");
    }
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-p-so");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    // The lifeboat is not under the size cap: it writes nothing to stdout or stderr (its log is lifeboat.jsonl).
    for n in ["helperd", "web", "supd"] {
        assert!(
            logs_ok(&plist_text(&rig, n)),
            "{n}: {}",
            plist_text(&rig, n)
        );
    }
}

#[test]
fn the_real_host_boots_out_then_bootstraps_and_hands_helperd_to_a_job_outside_itself() {
    let rig = Rig::new();
    plists_box(&rig);
    let ctx = rig.ctx();
    let host = host::RealHost { ctx: &ctx };
    host.reload_daemon("web").unwrap();
    let log = launchctl_log(&rig);
    let p = bold_helperd::plists::path(&rig.cfg, "web");
    assert_eq!(
        log,
        [
            "bootout system/co.boldos.web".to_string(),
            format!("bootstrap system {}", p.display())
        ]
    );
    // helperd cannot boot itself out: it submits a job that does, and does not exit.
    host.reload_me();
    let log = launchctl_log(&rig);
    let submit = log
        .iter()
        .find(|l| l.starts_with("submit -l co.boldos.helperd-reload"))
        .expect("a submit");
    assert!(
        submit.contains("bootout system/co.boldos.helperd") && submit.contains("bootstrap system"),
        "{submit}"
    );
    assert!(submit.find("bootout").unwrap() < submit.find("bootstrap").unwrap());
    // A submitted job is KeepAlive: it must remove itself after the bootstrap, or it boots helperd out again and again.
    assert!(
        submit.contains("remove co.boldos.helperd-reload"),
        "the reload job does not remove itself: {submit}"
    );
    assert!(
        submit.find("bootstrap").unwrap()
            < submit.rfind("remove co.boldos.helperd-reload").unwrap()
    );
}

#[test]
fn identical_plists_are_not_touched_and_nothing_reloads() {
    let rig = Rig::new();
    plists_box(&rig);
    // 0.2.0 renders what is already there: ship the same renderer.
    rig.stage("0.2.0");
    std::fs::create_dir_all(rig.boldos().join("releases/0.2.0/libexec")).unwrap();
    std::fs::write(
        rig.boldos().join("releases/0.2.0/libexec/plists.sh"),
        old_plists_sh(),
    )
    .unwrap();
    let mt = |n: &str| {
        std::fs::metadata(bold_helperd::plists::path(&rig.cfg, n))
            .unwrap()
            .modified()
            .unwrap()
    };
    let before: Vec<_> = bold_helperd::plists::NAMES.iter().map(|n| mt(n)).collect();
    std::thread::sleep(Duration::from_millis(30));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-p-2");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let after: Vec<_> = bold_helperd::plists::NAMES.iter().map(|n| mt(n)).collect();
    assert_eq!(before, after);
    let s = old.s.lock().unwrap();
    assert!(s.reloads.is_empty() && s.me_reloads == 0, "{:?}", s.reloads);
    assert_eq!(s.me_restarts, 1);
    assert!(rig.journal().contains("\"changed\":[]"));
    assert!(
        !bold_helperd::plists::backup_dir(&rig.cfg, "t-p-2").exists(),
        "nothing to save"
    );
}

#[test]
fn a_release_without_a_renderer_leaves_the_plists_alone() {
    let rig = Rig::new();
    plists_box(&rig);
    let before = plist_text(&rig, "helperd");
    switched(&rig, "t-p-3", |_| {});
    assert_eq!(plist_text(&rig, "helperd"), before);
    assert!(!rig.journal().contains("\"step\":\"plists\""));
}

#[test]
fn a_rollback_puts_the_old_plists_back_and_reloads_into_them() {
    let rig = Rig::new();
    plists_box(&rig);
    let old_text = (plist_text(&rig, "helperd"), plist_text(&rig, "web"));
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-p-4");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(plist_text(&rig, "helperd").contains(NICE20));
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert_eq!(
        (plist_text(&rig, "helperd"), plist_text(&rig, "web")),
        old_text
    );
    {
        let s = new.s.lock().unwrap();
        assert_eq!(s.reloads, ["web"], "web reloads from the restored plist");
        assert_eq!(
            (s.me_reloads, s.me_restarts),
            (1, 0),
            "helperd goes back through a reload too"
        );
    }
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(rig.journal().contains("\"plists-restore\""));
    assert!(!bold_helperd::plists::backup_dir(&rig.cfg, "t-p-4").exists());
}

/// A box installed before the lifeboat (0.1.0's renderer has no `render_lifeboat`, no lifeboat plist): the switch
/// creates the plist, writes dry-run rules for `_boldsvc`, and loads the job; a rollback takes the plist away again.
#[test]
fn a_box_from_before_the_lifeboat_gets_its_plist_and_dry_run_rules_and_a_rollback_removes_the_plist(
) {
    let rig = Rig::new();
    plists_box(&rig);
    let lb = bold_helperd::plists::path(&rig.cfg, "lifeboat");
    let no_lifeboat = |text: &str| {
        text.split("\nrender_lifeboat()")
            .next()
            .unwrap()
            .to_string()
    };
    std::fs::write(
        rig.boldos().join("releases/0.1.0/libexec/plists.sh"),
        no_lifeboat(&old_plists_sh()),
    )
    .unwrap();
    std::fs::remove_file(&lb).unwrap();
    // Negative control: a new release that has no lifeboat either creates nothing.
    rig.stage("0.1.5");
    std::fs::create_dir_all(rig.boldos().join("releases/0.1.5/libexec")).unwrap();
    std::fs::write(
        rig.boldos().join("releases/0.1.5/libexec/plists.sh"),
        no_lifeboat(&plists_sh()),
    )
    .unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-p-lb0");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(
        !lb.exists(),
        "a release without render_lifeboat must not create it"
    );
    assert!(!old
        .s
        .lock()
        .unwrap()
        .reloads
        .iter()
        .any(|r| r == "lifeboat"));
    let mid = old.successor("0.1.5", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &mid), Some(End::Committed));

    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let (code, env) = update::apply(&rig.ctx(), &mid, "t-p-lb");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(plist_text(&rig, "lifeboat").contains("<string>co.boldos.lifeboat</string>"));
    let rules = std::fs::read_to_string(bold_helperd::lifeboat::rules_path(&rig.cfg)).unwrap();
    assert_eq!(rules, "{\"v\":1,\"mode\":\"dry-run\",\"uids\":[303]}\n");
    assert!(
        mid.s
            .lock()
            .unwrap()
            .reloads
            .iter()
            .any(|r| r == "lifeboat"),
        "the new job is loaded"
    );
    let new = mid.successor("0.2.0", 12, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    assert!(
        !lb.exists(),
        "the rollback removes the plist the switch created"
    );
    assert!(
        new.s
            .lock()
            .unwrap()
            .reloads
            .iter()
            .any(|r| r == "lifeboat"),
        "and boots the job out"
    );
}

/// The dead-man road for the same case: a box from before the lifeboat updates, the switch creates the lifeboat
/// plist, and the new helperd never comes back. The fire script must boot the lifeboat out and remove its plist
/// (the old release has no binary: KeepAlive would respawn a missing program forever).
#[test]
fn a_dead_man_fire_boots_out_a_lifeboat_the_switch_created() {
    let rig = Rig::new();
    plists_box(&rig);
    let lb = bold_helperd::plists::path(&rig.cfg, "lifeboat");
    std::fs::write(
        rig.boldos().join("releases/0.1.0/libexec/plists.sh"),
        old_plists_sh().split("\nrender_lifeboat()").next().unwrap(),
    )
    .unwrap();
    std::fs::remove_file(&lb).unwrap();
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-p-lbdm");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(lb.is_file(), "the switch created it");
    assert!(
        rig.cfg
            .state
            .join("receipts/launchd-co.boldos.lifeboat.json")
            .is_file(),
        "the switch wrote the pkg receipt, or the next pkg's preinstall refuses the job"
    );
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(rig.current(), "releases/0.1.0");
    let log = std::fs::read_to_string(rig.root.join("launchctl.log")).unwrap();
    assert!(log.contains("bootout system/co.boldos.lifeboat"), "{log}");
    assert!(
        !log.contains("kickstart -k system/co.boldos.lifeboat"),
        "{log}"
    );
    assert!(
        !lb.exists(),
        "the fire script removed the plist the switch created"
    );
    // The old helperd finishes the rollback; nothing comes back.
    let back = old.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(!lb.exists());
}

/// Apply 0.2.0 with the real renderer and expect the update to be refused and rolled back.
fn refused_switch(rig: &Rig, txn: &str) -> ExitCode {
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    let old = Fake::new(rig, "0.1.0", 10);
    let (code, _) = update::apply(&rig.ctx(), &old, txn);
    let s = old.s.lock().unwrap();
    assert_eq!(
        s.me_restarts + s.me_reloads,
        0,
        "a refused switch never hands over"
    );
    code
}

#[test]
fn a_symlinked_plist_is_refused_never_followed_and_the_update_rolls_back() {
    let rig = Rig::new();
    plists_box(&rig);
    let victim = rig.root.join("victim");
    std::fs::write(&victim, "keep me\n").unwrap();
    let dst = bold_helperd::plists::path(&rig.cfg, "helperd");
    std::fs::remove_file(&dst).unwrap();
    std::os::unix::fs::symlink(&victim, &dst).unwrap();
    let web_before = plist_text(&rig, "web");
    assert_ne!(refused_switch(&rig, "t-p-5"), ExitCode::Ok);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    assert!(std::fs::symlink_metadata(&dst)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        plist_text(&rig, "web"),
        web_before,
        "all three are checked before the first write"
    );
    assert_eq!(rig.current(), "releases/0.1.0");
    assert!(rig.journal().contains("a symlink"), "{}", rig.journal());
}

#[test]
fn a_plist_that_fails_to_lint_rolls_the_update_back_and_restores_the_ones_already_written() {
    let rig = Rig::new();
    plists_box(&rig);
    std::fs::write(rig.root.join("plutil.fail"), "").unwrap(); // supd's text fails, helperd's and web's pass
    let before: Vec<_> = bold_helperd::plists::NAMES
        .iter()
        .map(|n| plist_text(&rig, n))
        .collect();
    // supd is unchanged between 0.1.0 and 0.2.0, so make it differ: the new renderer sets another Nice for it.
    rig.stage("0.2.0");
    let rel = rig.boldos().join("releases/0.2.0");
    std::fs::create_dir_all(rel.join("libexec")).unwrap();
    std::fs::write(
        rel.join("libexec/plists.sh"),
        plists_sh().replace("<integer>-5</integer>", "<integer>-6</integer>"),
    )
    .unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, _) = update::apply(&rig.ctx(), &old, "t-p-6");
    assert_ne!(code, ExitCode::Ok);
    let after: Vec<_> = bold_helperd::plists::NAMES
        .iter()
        .map(|n| plist_text(&rig, n))
        .collect();
    assert_eq!(
        before, after,
        "helperd and web were rewritten first, then put back"
    );
    assert_eq!(rig.current(), "releases/0.1.0");
    let j = rig.journal();
    assert!(
        j.contains("\"plists\"") && j.contains("\"plists-restore\""),
        "{j}"
    );
    assert!(j.contains("\"changed\":[\"helperd\",\"web\"]"), "{j}");
}

#[test]
fn verify_reports_drift_between_an_installed_plist_and_the_current_release() {
    let rig = Rig::new();
    plists_box(&rig);
    with_plists(&rig.boldos().join("releases/0.1.0")); // `current` is 0.1.0: its renderer is the new one now
    let lines = bold_helperd::plists::verify_lines(&rig.cfg);
    let got = |n: &str| {
        lines
            .iter()
            .find(|l| l.check == format!("plist co.boldos.{n}"))
            .unwrap()
            .got
            .clone()
    };
    assert_eq!(
        (got("helperd"), got("web"), got("supd")),
        ("differs".into(), "differs".into(), "current".into())
    );
    assert!(lines.iter().all(|l| !l.failed()), "info, never red");
    // After the plists are rewritten the drift is gone (negative control for the lines above).
    for n in bold_helperd::plists::NAMES {
        let t = bold_helperd::plists::render(&rig.cfg, "releases/0.1.0", n).unwrap();
        std::fs::write(bold_helperd::plists::path(&rig.cfg, n), t).unwrap();
    }
    assert!(bold_helperd::plists::verify_lines(&rig.cfg)
        .iter()
        .all(|l| l.got == "current"));
}

// ── the lifeboat reconcile (lifeboat.rs): the first update from a pre-lifeboat release ──────────────────────────

/// `current` is a release that ships the lifeboat (its binary and a renderer with `render_lifeboat`), but the box has
/// no plist and no rules: the switch that brought it was run by an old helperd (the test Mac, 0.1.16 -> 0.1.18).
fn lifeboat_release_without_plist(rig: &Rig) -> PathBuf {
    let rel = rig.boldos().join("releases/0.1.0");
    with_plists(&rel);
    std::fs::write(rel.join("bin/bold-lifeboat"), "lifeboat\n").unwrap();
    std::fs::create_dir_all(&rig.cfg.launch_daemons).unwrap();
    bold_helperd::plists::path(&rig.cfg, "lifeboat")
}

fn bootstraps(rig: &Rig) -> usize {
    launchctl_log(rig)
        .iter()
        .filter(|l| l.starts_with("bootstrap system ") && l.ends_with("co.boldos.lifeboat.plist"))
        .count()
}

#[test]
fn helperd_installs_a_shipped_lifeboat_once_and_never_touches_existing_rules() {
    use bold_helperd::lifeboat::reconcile;
    use bold_helperd::plists::Reconciled;
    let rig = Rig::new();
    let lb = lifeboat_release_without_plist(&rig);
    let ctx = rig.ctx();
    let line = |rig: &Rig| {
        bold_helperd::lifeboat::verify_now(&rig.cfg, None, bold_helperd::room::Band::Ok).unwrap()
    };
    let before = line(&rig);
    assert!(
        !before.ok && before.got.starts_with("not installed"),
        "{}",
        before.got
    );

    assert_eq!(reconcile(&ctx), Reconciled::Created);
    assert!(plist_text(&rig, "lifeboat").contains("<string>co.boldos.lifeboat</string>"));
    let rules_path = bold_helperd::lifeboat::rules_path(&rig.cfg);
    assert_eq!(
        std::fs::read_to_string(&rules_path).unwrap(),
        "{\"v\":1,\"mode\":\"dry-run\",\"uids\":[303]}\n"
    );
    assert_eq!(bootstraps(&rig), 1, "{:?}", launchctl_log(&rig));
    let receipt = |rig: &Rig| {
        let path = bold_helperd::lifeboat::dir(&rig.cfg).join("receipt.json");
        bold_proto::json::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let wrote_rules = |rig: &Rig| receipt(rig).get("rules_written").and_then(Value::as_bool);
    assert_eq!(receipt(&rig).str_of("how").as_deref(), Some("reconcile"));
    let pkg_receipt = bold_proto::json::parse(
        &std::fs::read_to_string(
            rig.cfg
                .state
                .join("receipts/launchd-co.boldos.lifeboat.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(pkg_receipt.str_of("kind").as_deref(), Some("launchd"));
    assert_eq!(
        pkg_receipt.str_of("label").as_deref(),
        Some("co.boldos.lifeboat")
    );
    assert_eq!(
        receipt(&rig).str_of("release").as_deref(),
        Some("releases/0.1.0")
    );
    assert_eq!(wrote_rules(&rig), Some(true));
    assert!(
        !line(&rig).got.starts_with("not installed"),
        "installed now"
    );

    // Second run: a no-op.
    assert_eq!(reconcile(&ctx), Reconciled::Present);
    assert_eq!(bootstraps(&rig), 1);

    // Rules that exist (they may be armed) are kept; only the plist is created.
    std::fs::remove_file(&lb).unwrap();
    let armed = "{\"v\":1,\"mode\":\"armed\",\"uids\":[303]}\n";
    std::fs::write(&rules_path, armed).unwrap();
    assert_eq!(reconcile(&ctx), Reconciled::Created);
    assert_eq!(wrote_rules(&rig), Some(false));
    assert_eq!(std::fs::read_to_string(&rules_path).unwrap(), armed);
    assert_eq!(bootstraps(&rig), 2);

    // A failed bootstrap leaves no plist, so the next start tries again.
    std::fs::remove_file(&lb).unwrap();
    script(
        &rig.cfg.launchctl,
        "[ \"$1\" = print ] && exit 113\nexit 5\n",
    );
    assert!(matches!(reconcile(&ctx), Reconciled::Failed(_)));
    assert!(!lb.exists());
    let told = |text: &str| !events_with(&rig, text).is_empty();
    assert!(told("lifeboat not installed: launchctl bootstrap"));

    // With the plist there, the event says that the job is installed.
    std::fs::write(&lb, "x").unwrap();
    assert!(matches!(reconcile(&ctx), Reconciled::Failed(_)));
    assert!(lb.exists());
    assert!(told(
        "lifeboat installed but not loaded: launchctl bootstrap"
    ));
}

/// A plist is not a loaded job: helperd can end between the two. Its next start asks launchd and loads the job.
#[test]
fn helperd_loads_a_job_whose_plist_is_there_and_launchd_does_not_have() {
    use bold_helperd::lifeboat::reconcile;
    use bold_helperd::plists::Reconciled;
    let rig = Rig::new();
    let lb = lifeboat_release_without_plist(&rig);
    let ctx = rig.ctx();
    assert_eq!(reconcile(&ctx), Reconciled::Created);
    let text = std::fs::read_to_string(&lb).unwrap();

    // Not loaded, but launchctl gives no answer: nothing is known, so nothing is done.
    std::fs::write(rig.root.join("out.co.boldos.lifeboat"), "0").unwrap();
    std::fs::write(rig.root.join("print.fail"), "5").unwrap();
    assert_eq!(reconcile(&ctx), Reconciled::Present);
    assert_eq!(bootstraps(&rig), 1);
    std::fs::remove_file(rig.root.join("print.fail")).unwrap();
    // launchd answers that it does not have the job.
    assert_eq!(reconcile(&ctx), Reconciled::Loaded);
    assert_eq!(bootstraps(&rig), 2, "{:?}", launchctl_log(&rig));
    assert_eq!(std::fs::read_to_string(&lb).unwrap(), text);
    assert_eq!(reconcile(&ctx), Reconciled::Present);
    assert_eq!(bootstraps(&rig), 2);

    // The other way: the bootstrap reports a failure, but launchd took the job. The plist stays.
    std::fs::remove_file(&lb).unwrap();
    script(
        &rig.cfg.launchctl,
        "[ \"$1\" = bootstrap ] && exit 5\nexit 0\n",
    );
    assert_eq!(reconcile(&ctx), Reconciled::Created);
    assert!(lb.exists());
    // And with no answer after it, nobody knows: a failure, and the plist stays for the next start.
    std::fs::remove_file(&lb).unwrap();
    script(&rig.cfg.launchctl, "exit 5\n");
    assert!(matches!(reconcile(&ctx), Reconciled::Failed(_)));
    assert!(lb.exists());
}

/// Negative controls: a release without `bin/bold-lifeboat` creates nothing and has no verify line; neither does an
/// open switch (the switch owns the plists until it ends).
#[test]
fn a_release_without_the_lifeboat_or_an_open_switch_creates_nothing() {
    use bold_helperd::lifeboat::reconcile;
    use bold_helperd::plists::Reconciled;
    let rig = Rig::new();
    let lb = lifeboat_release_without_plist(&rig);
    std::fs::remove_file(rig.boldos().join("releases/0.1.0/bin/bold-lifeboat")).unwrap();
    let ctx = rig.ctx();
    assert_eq!(reconcile(&ctx), Reconciled::NotShipped);
    assert!(!lb.exists());
    assert!(!bold_helperd::lifeboat::rules_path(&rig.cfg).exists());
    assert_eq!(bootstraps(&rig), 0);
    assert!(
        bold_helperd::lifeboat::verify_now(&rig.cfg, None, bold_helperd::room::Band::Ok).is_none(),
        "no lifeboat shipped, none installed: no line"
    );

    // The binary is back, but a switch is open (begun by an old helperd): wait for it to end.
    std::fs::write(
        rig.boldos().join("releases/0.1.0/bin/bold-lifeboat"),
        "lifeboat\n",
    )
    .unwrap();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-lb-open");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    std::fs::write(
        rig.boldos().join("releases/0.2.0/bin/bold-lifeboat"),
        "lifeboat\n",
    )
    .unwrap();
    with_plists(&rig.boldos().join("releases/0.2.0"));
    assert!(switch::open_switch(&rig.cfg).is_some());
    assert_eq!(reconcile(&ctx), Reconciled::Later);
    assert_eq!(
        bold_helperd::appsup::reconcile(&ctx),
        Reconciled::Later,
        "the apps supervisor waits too"
    );
    assert!(!lb.exists());
    // It ends: now the lifeboat goes in.
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert_eq!(reconcile(&ctx), Reconciled::Created);
}

/// The two other trees' supervisors, the same: a start of helperd installs each one that the release ships and the box
/// lacks, once. Negative control: the workstation runs neither.
#[test]
fn helperd_installs_a_shipped_root_and_apps_supervisor_at_its_start() {
    let rig = Rig::new();
    lifeboat_release_without_plist(&rig);
    let start = |cfg: Config| {
        let ctx = std::sync::Arc::new(Ctx::open(cfg).unwrap());
        update::start(&ctx, bold_helperd::dispatch::handle_auto)
            .unwrap()
            .join()
            .unwrap();
    };
    let boots = |label: &str| {
        let end = format!("{label}.plist");
        launchctl_log(&rig)
            .iter()
            .filter(|l| l.starts_with("bootstrap system ") && l.ends_with(&end))
            .count()
    };
    let mut workstation = rig.cfg.clone();
    workstation.profile = bold_helperd::Profile::Workstation;
    for (cfg, want) in [(&workstation, 0), (&rig.cfg, 1), (&rig.cfg, 1)] {
        start(cfg.clone());
        for name in ["rootsupd", "appsupd"] {
            let plist = bold_helperd::plists::path(&rig.cfg, name);
            assert_eq!(plist.exists(), want == 1, "{name}");
            assert_eq!(boots(&format!("co.boldos.{name}")), want, "{name}");
        }
    }
}

/// A later rollback to a release without the lifeboat removes the plist (the job would respawn a missing program),
/// and a rollback of that rollback puts it back.
#[test]
fn a_switch_to_a_release_without_the_lifeboat_removes_its_plist_and_its_rollback_restores_it() {
    let rig = Rig::new();
    plists_box(&rig);
    let lb = bold_helperd::plists::path(&rig.cfg, "lifeboat");
    std::fs::write(
        rig.boldos().join("releases/0.1.0/libexec/plists.sh"),
        old_plists_sh().split("\nrender_lifeboat()").next().unwrap(),
    )
    .unwrap();
    std::fs::remove_file(&lb).unwrap();
    rig.stage("0.2.0");
    with_plists(&rig.boldos().join("releases/0.2.0"));
    std::fs::write(
        rig.boldos().join("releases/0.2.0/bin/bold-lifeboat"),
        "lifeboat\n",
    )
    .unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-lb-up");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert!(lb.is_file());
    let installed = std::fs::read(&lb).unwrap();

    // Roll back to 0.1.0, whose renderer has no lifeboat: the plist goes, the job is booted out.
    let (code, env) = update::rollback(&rig.ctx(), &new, "t-lb-rb");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(!lb.exists(), "the switch removed the lifeboat plist");
    assert!(new
        .s
        .lock()
        .unwrap()
        .reloads
        .iter()
        .any(|r| r == "lifeboat"));
    // That rollback fails its health check: its own rollback puts the plist back, byte for byte.
    let back = new.successor("0.1.0", 12, &rig);
    back.s.lock().unwrap().red = true;
    let r = switch::resume(&rig.ctx(), &back);
    assert!(
        matches!(r, Some(End::Restarting) | Some(End::RolledBack)),
        "{r:?}"
    );
    assert_eq!(std::fs::read(&lb).unwrap(), installed, "restored");
}

// ── a requested stop during the soak (the test Mac 2026-12-13, docs/history/architecture-v0.1.md step 11 (F)) ──────────

fn call(ctx: &Ctx, verb: &str, args: Value) -> bold_proto::Response {
    let req = bold_proto::Request {
        id: format!("r{}", N.fetch_add(1, Ordering::SeqCst)),
        verb: verb.to_string(),
        args,
        plan: None,
        caller: bold_proto::Caller::Cli,
        tty: false,
        passphrase: None,
        delegate: None,
    };
    let peer = bold_helperd::Peer {
        uid: 501,
        class: bold_helperd::Class::Owner,
        accepted: std::time::Instant::now(),
    };
    bold_helperd::dispatch::handle(ctx, peer, &req)
}

fn row_arg(row: &str) -> Value {
    bold_proto::json::obj(vec![("row", bold_proto::json::s(row))])
}

/// An update switched to 0.2.0 and waiting for the new helperd: `(old, new)` processes.
fn switching(rig: &Rig, txn: &str) -> Fake {
    rig.stage("0.2.0");
    let old = Fake::new(rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, txn);
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    old.successor("0.2.0", 11, rig)
}

fn soak_of(r: &bold_proto::Response) -> Value {
    r.envelope
        .data
        .as_ref()
        .and_then(|d| d.field("soak"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn line_of(j: &str, step: &str, state: &str) -> String {
    j.lines()
        .find(|l| {
            l.contains(&format!("\"step\":\"{step}\""))
                && l.contains(&format!("\"state\":\"{state}\""))
        })
        .unwrap_or_default()
        .to_string()
}

fn last_why(rig: &Rig) -> String {
    rig.status()
        .field("last")
        .and_then(|l| l.str_of("why"))
        .unwrap_or_default()
}

fn state_mentions(dir: &Path, needle: &str) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let p = e.path();
            if p.is_dir() {
                state_mentions(&p, needle)
            } else {
                std::fs::read_to_string(&p).is_ok_and(|t| t.contains(needle))
            }
        })
}

#[test]
fn a_stop_during_the_soak_is_excused_and_the_update_commits() {
    let mut rig = Rig::new();
    rig.cfg.update_soak = Duration::from_secs(3);
    let new = switching(&rig, "t-soak-1");
    let ctx = rig.ctx();
    let o = switch::open_switch(&rig.cfg).unwrap();
    ctx.try_lock(&o.txn, "update.switch").unwrap().keep();
    let (end, r) = std::thread::scope(|sc| {
        let h = sc.spawn(|| switch::resume(&ctx, &new));
        let t0 = std::time::Instant::now();
        while !rig.journal().contains("\"step\":\"soak\"") {
            assert!(t0.elapsed() < Duration::from_secs(30), "no soak");
            std::thread::sleep(Duration::from_millis(20));
        }
        let r = call(&ctx, "svc.stop", row_arg("ollama"));
        // Read the record while the switch is open: the commit's prune removes the switch's directory.
        let rec = std::fs::read_to_string(switch::operator_path(&rig.cfg, &o.txn)).unwrap();
        (h.join().unwrap(), (r, rec))
    });
    let (r, rec) = r;
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let soak = soak_of(&r);
    assert_eq!(soak.get("excused").and_then(Value::as_bool), Some(true));
    assert_eq!(soak.str_of("to").as_deref(), Some("0.2.0"));
    assert_eq!(soak.str_of("txn"), Some(o.txn.clone()));
    assert!(soak.get("until_ms").and_then(Value::as_i64).is_some());
    assert_eq!(end, Some(End::Committed));
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    let j = rig.journal();
    assert!(
        line_of(&j, "health-2", "ok").contains("\"excused\":[\"ollama\"]"),
        "{j}"
    );
    let v = bold_proto::json::parse(rec.lines().next().unwrap()).unwrap();
    assert_eq!(v.str_of("row").as_deref(), Some("ollama"));
    assert_eq!(v.str_of("verb").as_deref(), Some("svc.stop"));
    assert_eq!(v.get("uid").and_then(Value::as_i64), Some(501));
    assert!(v.get("at_ms").and_then(Value::as_i64).is_some());
    assert!(state_mentions(&rig.cfg.state, "update.soak_excuse"));
}

#[test]
fn a_recorded_stop_whose_row_reads_failed_still_rolls_back() {
    let rig = Rig::new();
    let new = switching(&rig, "t-soak-2");
    let ctx = rig.ctx();
    let r = call(&ctx, "svc.stop", row_arg("ollama"));
    assert_eq!(
        soak_of(&r).get("excused").and_then(Value::as_bool),
        Some(true)
    );
    std::fs::write(rig.root.join("ollama.state"), "failed").unwrap();
    assert_eq!(switch::resume(&ctx, &new), Some(End::Restarting));
    // Only an app's row is red: back, not marked, tried again later (`fault_outside`).
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    assert!(switch::retry_at(&rig.cfg, "0.2.0").is_some());
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    assert!(last_why(&rig).contains("apps.row.ollama: want running got failed"));
}

#[test]
fn a_row_stopped_with_no_record_rolls_back() {
    let rig = Rig::new();
    let new = switching(&rig, "t-soak-3");
    // The guard or the lifeboat stopped it: no verb, so no record.
    std::fs::write(rig.root.join("ollama.state"), "stopped").unwrap();
    let ctx = rig.ctx();
    assert_eq!(switch::resume(&ctx, &new), Some(End::Restarting));
    // Only an app's row is red: back, not marked, tried again later (`fault_outside`).
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    assert!(switch::retry_at(&rig.cfg, "0.2.0").is_some());
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let why = last_why(&rig);
    assert!(
        why.contains("apps.row.ollama: want running got stopped"),
        "{why}"
    );
    assert!(why.contains("survive.canary.ollama"), "{why}");
}

#[test]
fn another_red_line_marks_bad_even_with_the_stop_excused() {
    let rig = Rig::new();
    let new = switching(&rig, "t-soak-4");
    let ctx = rig.ctx();
    call(&ctx, "svc.stop", row_arg("ollama"));
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&ctx, &new), Some(End::Restarting));
    assert_eq!(
        switch::bad_versions(&rig.cfg),
        [bold_helperd::feed::Version(0, 2, 0)]
    );
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let why = last_why(&rig);
    assert!(why.contains("verify power.sleep"), "{why}");
    assert!(
        !why.contains("ollama"),
        "the excused row is not a reason: {why}"
    );
}

#[test]
fn the_excuse_survives_a_restart_of_helperd_and_the_resume() {
    let rig = Rig::new();
    let new = switching(&rig, "t-soak-5");
    {
        // The stop goes to one helperd, which then dies.
        let ctx = rig.ctx();
        let r = call(&ctx, "svc.stop", row_arg("ollama"));
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    }
    // launchd starts another: a fresh Ctx reads only what is on disk.
    let again = new.successor("0.2.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &again), Some(End::Committed));
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    let j = rig.journal();
    assert!(
        line_of(&j, "health-1", "ok").contains("\"excused\":[\"ollama\"]"),
        "{j}"
    );
    assert!(
        line_of(&j, "health-2", "ok").contains("\"excused\":[\"ollama\"]"),
        "{j}"
    );
}

/// Review r2, Astra #11: the rollback sent `restart` to every row the switch restarted, and the supervisor reads that as
/// a manual start, clearing `user_stopped`: an emergency `svc.stop` made during the soak was undone by the rollback.
/// Review r3, Astra #9: the record alone skipped the row, also when the stop itself failed and the candidate's process
/// still ran. Now the row is kept stopped only when the supervisor reads it `stopped`.
#[test]
fn a_rollback_leaves_a_row_the_owner_stopped_in_the_soak_stopped() {
    // (recorded, the stop took)
    for (recorded, took) in [(true, true), (true, false), (false, false)] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        let (code, env) = update::apply(&rig.ctx(), &old, "t-soak-11");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        assert_eq!(old.s.lock().unwrap().restarts, ["web", "row canary"]);
        let new = old.successor("0.2.0", 11, &rig);
        if recorded {
            let rows = ["canary".to_string()];
            assert!(switch::record_stop(&rig.ctx(), "svc.stop", &rows, 501).is_some());
        }
        if took {
            let mut s = new.s.lock().unwrap();
            let r = s.rows.iter_mut().find(|r| r.id == "canary").unwrap();
            (r.pid, r.exe, r.state) = (None, None, Some("stopped".into()));
        }
        new.s.lock().unwrap().red = true;
        assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
        let mut all = new.s.lock().unwrap().restarts.clone();
        let back = new.successor("0.1.0", 12, &rig);
        assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
        all.extend(back.s.lock().unwrap().restarts.clone());
        // Only a stop that took keeps the row stopped; a failed stop (the candidate still runs) and no stop at all
        // restart it onto the old release.
        assert_eq!(
            all.contains(&"row canary".to_string()),
            !took,
            "{recorded} {took}: {all:?}"
        );
        let line = back_restarts(&rig);
        let kept: &[&str] = if took { &["canary"] } else { &[] };
        assert_eq!(strs_of(&line, "kept_stopped"), kept, "{line:?}");
        if !took {
            let s = back.s.lock().unwrap();
            let c = s.rows.iter().find(|r| r.id == "canary").unwrap();
            assert!(c.exe.as_deref().unwrap().contains("/0.1.0/"), "{c:?}");
        }
    }
}

/// Review r3, O-R5: a row a person stopped while the switch ran was skipped by `restart_row`, but the switch still
/// listed it as restarted, so health-1 read it "not running", rolled a good release back and marked it bad.
#[test]
fn a_row_the_supervisor_skips_in_the_switch_is_not_a_health_failure() {
    for stopped in [true, false] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        if stopped {
            old.s.lock().unwrap().user_stopped = vec!["canary".into()];
        }
        let (code, env) = update::apply(&rig.ctx(), &old, "t-r5");
        assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        let new = old.successor("0.2.0", 11, &rig);
        if stopped {
            // The person's stop: the row is down.
            let mut s = new.s.lock().unwrap();
            let r = s.rows.iter_mut().find(|r| r.id == "canary").unwrap();
            (r.pid, r.exe, r.state) = (None, None, Some("stopped".into()));
        }
        assert_eq!(
            switch::resume(&rig.ctx(), &new),
            Some(End::Committed),
            "{stopped}: {}",
            rig.journal()
        );
        assert!(switch::bad_versions(&rig.cfg).is_empty());
        let j = rig.journal();
        let ok = line_of(&j, "switch", "ok");
        // Negative control (not stopped): the row is restarted and listed.
        assert_eq!(ok.contains("\"restarted\":[\"canary\"]"), !stopped, "{ok}");
        assert_eq!(
            ok.contains("\"kept_stopped\":[\"canary\"]"),
            stopped,
            "{ok}"
        );
    }
}

/// Review r4, Astra #5: a row the supervisor marks stopped by a person but whose process still runs (the stop failed)
/// left `restarted` all the same, so the release check skipped it and a mixed release could commit; in the rollback such
/// a row was "kept stopped" and the rollback recorded success. Only a row verified stopped (no process) leaves now.
#[test]
fn a_skipped_row_whose_process_still_runs_is_not_excused() {
    // The switch: a machinery failure, rolled back, nothing marked bad.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    {
        let mut s = old.s.lock().unwrap();
        s.user_stopped = vec!["canary".into()];
        s.live_stopped = vec!["canary".into()];
    }
    let (code, env) = update::apply(&rig.ctx(), &old, "t-r4-live");
    assert_ne!(code, ExitCode::Ok);
    assert!(
        env.error.unwrap_or_default().contains("still runs"),
        "{}",
        rig.journal()
    );
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    assert_eq!(rig.current(), "releases/0.1.0");
    // Negative control: the stop took (no process), so the switch goes on with the row kept stopped.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    old.s.lock().unwrap().user_stopped = vec!["canary".into()];
    assert_eq!(
        update::apply(&rig.ctx(), &old, "t-r4-live2").0,
        ExitCode::Ok
    );

    // The rollback: a stop in the soak that failed is not a kept-stopped row, and the rollback does not finish.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(
        update::apply(&rig.ctx(), &old, "t-r4-live3").0,
        ExitCode::Ok
    );
    let new = old.successor("0.2.0", 11, &rig);
    assert!(switch::record_stop(&rig.ctx(), "svc.stop", &["canary".to_string()], 501).is_some());
    {
        let mut s = new.s.lock().unwrap();
        s.user_stopped = vec!["canary".into()];
        s.live_stopped = vec!["canary".into()];
        s.red = true;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    assert!(rig.journal().contains("its process still runs"));
    // Negative control: the stop takes, and the rollback finishes with the row kept stopped.
    back.s.lock().unwrap().live_stopped.clear();
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
}

#[test]
fn a_start_during_the_soak_is_still_refused_and_a_stop_outside_a_switch_records_nothing() {
    let rig = Rig::new();
    let ctx = rig.ctx();
    let r = call(&ctx, "svc.stop", row_arg("ollama"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(soak_of(&r), Value::Null, "no switch: no soak field");
    std::fs::write(rig.root.join("ollama.state"), "running").unwrap();

    let _new = switching(&rig, "t-soak-6");
    let o = switch::open_switch(&rig.cfg).unwrap();
    assert!(!switch::operator_path(&rig.cfg, &o.txn).exists());
    // The soaking switch holds the single-flight lock (`update::start`).
    ctx.try_lock(&o.txn, "update.switch").unwrap().keep();
    for verb in ["svc.start", "svc.restart"] {
        let r = call(&ctx, verb, row_arg("ollama"));
        assert_eq!(r.exit, ExitCode::StateConflict, "{verb}");
    }
    assert!(switch::requested_stops(&rig.cfg, &o.txn).is_empty());
    let r = call(&ctx, "svc.stop", row_arg("ollama"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(switch::requested_stops(&rig.cfg, &o.txn), ["ollama"]);
}

// ── updates: host (docs/parts/profiles.md, profile step 1) ────────────────────────────────────────────

fn host_updates(rig: &Rig, text: &str) {
    std::fs::write(rig.boldos().join("anchor/updates"), text).unwrap();
}

#[test]
fn with_updates_host_check_reads_no_feed_and_without_it_a_check_is_due() {
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    host_updates(&rig, "host\n");
    assert_eq!(
        update_status::updates(&rig.cfg),
        update_status::Updates::Host
    );
    // Before any check: host_managed, not blocked(not_checked).
    assert_eq!(
        rig.status().str_of("state").as_deref(),
        Some("host_managed")
    );
    let ctx = rig.ctx();
    let (code, env) = update::check(&ctx);
    assert_eq!(code, ExitCode::Ok);
    let d = env.data.unwrap();
    assert_eq!(d.str_of("state").as_deref(), Some("host_managed"));
    assert_eq!(d.str_of("label").as_deref(), Some("host_managed"));
    assert!(
        d.str_of("offered").is_none(),
        "the feed's 0.2.0 is not offered"
    );
    assert!(env.next.is_empty());
    assert!(
        !rig.root.join("curl.log").exists(),
        "no feed read in host mode"
    );
    let l = update_status::verify_line(&rig.cfg);
    assert!(l.ok && l.want == "info" && l.got == "host_managed", "{l:?}");
    // An unknown value fails closed: host-managed, and the why says so.
    host_updates(&rig, "Host-ish\n");
    assert_eq!(
        update_status::updates(&rig.cfg),
        update_status::Updates::Unknown
    );
    let (_, env) = update::check(&ctx);
    let d = env.data.unwrap();
    assert_eq!(d.str_of("state").as_deref(), Some("host_managed"));
    assert!(d.str_of("why").unwrap().contains("unknown value"));
    assert!(!rig.root.join("curl.log").exists());

    // Negative control: without the file the same box has not been checked, a check is due, and it reads the feed and
    // sees 0.2.0.
    std::fs::remove_file(rig.boldos().join("anchor/updates")).unwrap();
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(not_checked)")
    );
    assert!(update_status::check_due(
        &rig.cfg,
        Duration::from_secs(24 * 3600)
    ));
    let (_, env) = update::check(&ctx);
    assert_eq!(
        env.data.unwrap().str_of("state").as_deref(),
        Some("available")
    );
    assert!(rig.root.join("curl.log").exists(), "the feed was read");
    assert_eq!(update_status::verify_line(&rig.cfg).got, "available 0.2.0");
}

#[test]
fn with_updates_host_apply_takes_only_a_staged_release_and_switches_it_as_usual() {
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    host_updates(&rig, "host\n");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    // Nothing staged: refused (exit 4), no feed read, no download, no installer, no switch.
    let (code, env) = update::apply(&ctx, &old, "t-host-1");
    assert_eq!(code, ExitCode::RefusedByPolicy, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("check").as_deref(),
        Some("host_managed")
    );
    assert!(env.error.unwrap().contains("installer -pkg"));
    assert_eq!(rig.current(), "releases/0.1.0");
    assert!(!rig.root.join("curl.log").exists());
    assert!(!rig.root.join("installer.log").exists());
    assert_eq!(
        rig.status().str_of("state").as_deref(),
        Some("host_managed")
    );

    // The host stages 0.2.0 (its installer -pkg ran postinstall): the usual switch, soak and commit.
    rig.stage("0.2.0");
    let (code, env) = update::apply(&ctx, &old, "t-host-2");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("outcome").as_deref(),
        Some("switching")
    );
    assert_eq!(rig.current(), "releases/0.2.0");
    assert!(rig.plist().is_file(), "the dead-man is armed");
    assert_eq!(rig.status().str_of("state").as_deref(), Some("switching"));
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert!(!rig.root.join("curl.log").exists(), "still no feed read");
    // After the commit: host_managed, not current (no feed was read to claim it), and the last switch is kept.
    let st = rig.status();
    assert_eq!(st.str_of("state").as_deref(), Some("host_managed"));
    assert_eq!(
        st.field("last").and_then(|l| l.str_of("result")).as_deref(),
        Some("committed")
    );

    // Negative control: without the file, apply with nothing staged goes to the feed and downloads.
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-feed-1");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert!(rig.root.join("curl.log").exists());
    assert!(rig.root.join("installer.log").exists());
}

#[test]
fn with_updates_host_a_rollback_stays_visible_in_status_check_and_verify() {
    let rig = Rig::new();
    host_updates(&rig, "host\n");
    rig.stage("0.2.0");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-host-rb");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
    let st = rig.status();
    assert_eq!(st.str_of("state").as_deref(), Some("rolled-back"), "{st:?}");
    assert!(
        st.str_of("why").unwrap().contains("verify power.sleep"),
        "{st:?}"
    );
    assert_eq!(update_status::verify_line(&rig.cfg).got, "rolled-back");
    // A check under `updates: host` reads no feed and does not wipe it either.
    let (_, env) = update::check(&ctx);
    assert_eq!(
        env.data.unwrap().str_of("state").as_deref(),
        Some("rolled-back")
    );
    assert_eq!(update_status::verify_line(&rig.cfg).got, "rolled-back");

    // Negative control: the next host-staged switch that commits ends it, and the state is host_managed again.
    back.s.lock().unwrap().red = false;
    rig.stage("0.3.0");
    let (code, env) = update::apply(&ctx, &back, "t-host-rb2");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let next = back.successor("0.3.0", 13, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &next), Some(End::Committed));
    assert_eq!(
        rig.status().str_of("state").as_deref(),
        Some("host_managed")
    );
}

// ── the workstation profile (docs/parts/profiles.md, profile step 2) ──────────────────────────────────

/// The rig's config as a workstation: the owner (501) runs the rows, no dashboard.
fn workstation(rig: &Rig) -> Config {
    let mut c = rig.cfg.clone();
    c.web_uid = None;
    (c.svc_uid, c.svc_gid) = (Some(501), Some(20));
    c.set_workstation("/Users/someone").unwrap();
    c
}

#[test]
fn the_workstation_renders_no_dashboard_and_its_supervisor_as_an_owner_agent() {
    let rig = Rig::new();
    with_plists(&rig.boldos().join("releases/0.1.0"));
    let ws = workstation(&rig);
    let rel = "releases/0.1.0";
    assert_eq!(
        bold_helperd::plists::names(&ws),
        ["helperd", "supd", "lifeboat"]
    );
    let h = bold_helperd::plists::render(&ws, rel, "helperd").unwrap();
    assert!(h.contains("<string>--profile</string><string>workstation</string>"));
    assert!(h.contains("<string>--svc-home</string><string>/Users/someone</string>"));
    assert!(h.contains("<string>--svc-uid</string><string>501</string>"));
    assert!(!h.contains("--web-uid"), "no dashboard, no web uid: {h}");
    let s = bold_helperd::plists::render(&ws, rel, "supd").unwrap();
    assert!(bold_helperd::plists::path(&ws, "supd").starts_with(&ws.launch_agents));
    for want in [
        "<key>LimitLoadToSessionType</key><string>Aqua</string>",
        "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>",
        r#"<string>[ "$(/usr/bin/id -u)" = "501" ] || exit 0; exec "$0" "$@"</string>"#,
        "<string>--svc-uid</string><string>501</string>",
        "<string>--state</string><string>/Users/someone/Library/Application Support/BoldOS/sup</string>",
        "<key>HOME</key><string>/Users/someone</string>",
    ] {
        assert!(s.contains(want), "{want}: {s}");
    }
    assert!(
        !s.contains("UserName"),
        "an agent runs as the session's user"
    );
    // The web plist cannot render without a web uid; with one, the workstation lists it again.
    assert!(bold_helperd::plists::render(&ws, rel, "web").is_err());
    let mut with_web = ws.clone();
    with_web.web_uid = Some(301);
    assert_eq!(bold_helperd::plists::names(&with_web).len(), 4);
    assert!(bold_helperd::plists::render(&with_web, rel, "helperd")
        .unwrap()
        .contains("<string>--web-uid</string><string>301</string>"));

    // Negative control: the appliance renders all four daemons as before, and its supd is a LaunchDaemon.
    let a = &rig.cfg;
    assert_eq!(
        bold_helperd::plists::names(a),
        bold_helperd::plists::NAMES.to_vec()
    );
    let h = bold_helperd::plists::render(a, rel, "helperd").unwrap();
    assert!(
        h.contains("<string>--web-uid</string><string>301</string>") && !h.contains("--profile")
    );
    let s = bold_helperd::plists::render(a, rel, "supd").unwrap();
    assert!(bold_helperd::plists::path(a, "supd").starts_with(&a.launch_daemons));
    assert!(s.contains("<key>UserName</key><string>_boldsvc</string>") && !s.contains("Aqua"));
    assert!(s.contains("<string>--svc-uid</string><string>303</string>"));
    let mut no_web = a.clone();
    no_web.web_uid = None;
    assert!(
        bold_helperd::plists::render(&no_web, rel, "helperd").is_err(),
        "the appliance still needs every id"
    );
}

#[test]
fn the_workstation_refuses_the_update_switch_before_anything_moves() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let ctx = Ctx::open(workstation(&rig)).unwrap();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &old, "t-ws-1");
    assert_eq!(code, ExitCode::Internal, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("check").as_deref(),
        Some("profile")
    );
    assert_eq!(rig.current(), "releases/0.1.0");
    assert!(!rig.plist().is_file(), "no dead-man armed");
    assert!(old.s.lock().unwrap().restarts.is_empty());
    // Negative control: the same staged release on the appliance config switches.
    let (code, env) = update::apply(&rig.ctx(), &old, "t-ws-3");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(rig.current(), "releases/0.2.0");
    // Now there is a previous release: a workstation rollback is refused by the switch itself.
    let (code, env) = update::rollback(&ctx, &old, "t-ws-2");
    assert_eq!(code, ExitCode::Internal, "{:?}", env.error);
    assert_eq!(
        env.data.unwrap().str_of("check").as_deref(),
        Some("profile")
    );
    assert_eq!(rig.current(), "releases/0.2.0");
}

/// Round-5 review (Astra #7, Opus rec 1, 2026-12-14): a skipped row counted as stopped when the supervisor showed it
/// with no pid, or not at all, or as s6's `unknown` (an unreadable status: the process may still run). Only an
/// affirmative `stopped` with no pid counts now; anything else is a machinery failure and the switch rolls back.
#[test]
fn a_skipped_row_is_stopped_only_when_the_supervisor_says_stopped() {
    for reads in [Some("unknown"), Some("gone"), None] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        {
            let mut s = old.s.lock().unwrap();
            s.user_stopped = vec!["canary".into()];
            s.stop_reads = reads;
        }
        let (code, env) = update::apply(&rig.ctx(), &old, "t-r5-reads");
        if reads.is_some() {
            assert_ne!(code, ExitCode::Ok, "{reads:?}: {}", rig.journal());
            assert!(
                env.error.unwrap_or_default().contains("still runs"),
                "{reads:?}: {}",
                rig.journal()
            );
            assert_eq!(rig.current(), "releases/0.1.0");
        } else {
            // Negative control: `stopped`, no pid.
            assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
        }
    }
}

/// Round-6 review, Opus #5 (2026-12-14): a skipped row held stopped by an owner's `bold-sup drain` (or `userStopped`) can
/// read `failed`, `held`, `scheduled` or `waiting` with no pid; only `stopped` counted, so the switch failed on it with
/// "its process still runs". Now no pid plus `userStopped` or `drained` counts, when s6's status was read (not
/// `unknown`).
#[test]
fn a_drained_row_with_no_pid_is_stopped_whatever_its_verdict() {
    for (held, reads, ok) in [
        (Some("drained"), "failed", true),
        (Some("drained"), "waiting", true),
        (Some("user"), "held", true),
        (Some("drained"), "scheduled", true),
        // Negative controls: an unreadable status, and a row nothing holds stopped.
        (Some("drained"), "unknown", false),
        (None, "failed", false),
    ] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        {
            let mut s = old.s.lock().unwrap();
            s.user_stopped = vec!["canary".into()];
            s.stop_reads = Some(reads);
            s.stop_held = held;
        }
        let (code, env) = update::apply(&rig.ctx(), &old, "t-r6-5");
        if ok {
            assert_eq!(code, ExitCode::Ok, "{held:?} {reads}: {:?}", env.error);
            assert!(rig.journal().contains("\"kept_stopped\":[\"canary\"]"));
        } else {
            assert_ne!(code, ExitCode::Ok, "{held:?} {reads}");
            assert!(
                env.error.unwrap_or_default().contains("still runs"),
                "{held:?} {reads}: {}",
                rig.journal()
            );
        }
    }
}

/// Round-5 review (Astra #7, 2026-12-14): the late-row pass ran only when `host.rows()` answered; with no answer it
/// skipped without a failure, so `rollback-restarts` read `ok` and a row started from the new release during the soak
/// could keep running it. Now no answer is a failure and the rollback stays open, and a later pass that gets one ends it.
#[test]
fn a_rollback_with_no_row_inventory_stays_open() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r5-late").0, ExitCode::Ok);
    let new = old.successor("0.2.0", 11, &rig);
    {
        // Health goes red, and the supervisor's control socket does not answer while the rollback restarts.
        let mut s = new.s.lock().unwrap();
        s.red = true;
        s.rows_fail = true;
    }
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RollbackFailed));
    let line = back_restarts(&rig);
    assert_eq!(line.str_of("state").as_deref(), Some("fail"), "{line:?}");
    assert!(
        strs_of(&line, "failed")
            .iter()
            .any(|f| f == "rows: no answer, late rows not checked"),
        "{line:?}"
    );
    // Negative control: the supervisor answers again, and the next pass finishes.
    back.s.lock().unwrap().rows_fail = false;
    assert_eq!(switch::resume(&rig.ctx(), &back), Some(End::RolledBack));
}

/// Round-6 review, Opus #3 (2026-12-14): the late-row pass asked `rows()` once. Right after the rollback restarted supd
/// the control socket is not up yet, so a rollback that had worked failed on "rows: no answer". Now `rows()` is tried
/// again for up to `ROWS_WAIT` (30 s, short pauses) before the failure is recorded.
#[test]
fn a_rollback_waits_for_the_supervisor_to_answer_after_its_restart() {
    for (n, forever) in [(5, false), (0, true)] {
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        assert_eq!(update::apply(&rig.ctx(), &old, "t-r6-3").0, ExitCode::Ok);
        let new = old.successor("0.2.0", 11, &rig);
        {
            // Health goes red; after each daemon the rollback restarts, the supervisor does not answer `n` times.
            let mut s = new.s.lock().unwrap();
            s.red = true;
            s.rows_fail_after_restart = n;
            s.rows_fail = forever;
        }
        assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Restarting));
        let back = new.successor("0.1.0", 12, &rig);
        let how = switch::resume(&rig.ctx(), &back);
        if forever {
            // Negative control: a supervisor that never answers still fails the rollback, after the wait.
            assert_eq!(how, Some(End::RollbackFailed));
            let line = back_restarts(&rig);
            assert!(
                strs_of(&line, "failed")
                    .iter()
                    .any(|f| f == "rows: no answer, late rows not checked"),
                "{line:?}"
            );
        } else {
            assert_eq!(how, Some(End::RolledBack), "{}", rig.journal());
            assert_eq!(
                back_restarts(&rig).str_of("state").as_deref(),
                Some("ok"),
                "{}",
                rig.journal()
            );
        }
    }
}

/// Round-5 review, Astra #8 (2026-12-14): after `COMMIT_RETRIES` refused commits the retry loop gave up. The claim
/// (helperd's) still stopped the dead-man, `update.rollback` answered `committing` for good, and a disk freed later
/// restarted nothing until helperd did. Now the loop keeps trying slowly, and a rollback is accepted once it stalls.
#[test]
fn a_stalled_commit_keeps_trying_and_accepts_a_rollback() {
    for (line, roll) in [
        ("committed ok", true),
        ("end committed", true),
        ("end committed", false),
    ] {
        let txn = if roll { "t-r5-stall" } else { "t-r5-stall2" };
        let rig = Rig::new();
        rig.stage("0.2.0");
        let old = Fake::new(&rig, "0.1.0", 10);
        assert_eq!(update::apply(&rig.ctx(), &old, txn).0, ExitCode::Ok);
        fail_steps(&rig, &format!("{line}\n"));
        let new = old.successor("0.2.0", 11, &rig);
        let ctx = rig.ctx();
        let how = std::thread::scope(|sc| {
            let h = sc.spawn(|| switch::resume_retrying(&ctx, &new));
            // The fast retries (20 x 100 ms in test mode) run out: the switch is stalled, and the loop goes on.
            let t0 = std::time::Instant::now();
            while !switch::commit_stalled(txn) {
                assert!(t0.elapsed() < Duration::from_secs(30), "{line}");
                assert!(!h.is_finished(), "{line}: the retry loop gave up");
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(300));
            assert!(!h.is_finished(), "{line}: still trying");
            if roll {
                let o = switch::open_switch(&rig.cfg).unwrap();
                let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &o, false);
                assert_eq!(code, ExitCode::Ok, "{line}: {env:?}");
                assert_eq!(
                    env.data.unwrap().str_of("outcome").as_deref(),
                    Some("rolling_back")
                );
            } else {
                // Negative control: the disk has room again and the slow retry commits.
                fail_steps(&rig, "");
            }
            h.join().unwrap()
        });
        if roll {
            assert_ne!(how, Some(End::Committed), "{line}");
            assert_ne!(how, Some(End::CommitPending), "{line}");
            assert!(rig
                .journal()
                .contains("while the commit could not be written down"));
            fail_steps(&rig, "");
            let back = new.successor("0.1.0", 12, &rig);
            if how == Some(End::Restarting) {
                assert_eq!(
                    switch::resume(&rig.ctx(), &back),
                    Some(End::RolledBack),
                    "{line}"
                );
            } else {
                assert_eq!(how, Some(End::RolledBack), "{line}: {}", rig.journal());
            }
            assert_eq!(rig.current(), "releases/0.1.0");
        } else {
            assert_eq!(how, Some(End::Committed), "{line}");
        }
        assert!(switch::open_switch(&rig.cfg).is_none(), "{line}");
        assert!(!switch::commit_stalled(txn));
    }
}

/// Round-5 review, Astra #14 (2026-12-14): `update.rollback` read the open switch before it took the commit gate. A
/// handler delayed past the commit (end line written, claim gone) still used its soaking observation, wrote an abort
/// file for a switch that had ended and answered `rolling_back`, with no worker left to read it. The handler reads the
/// journal again under the gate now.
#[test]
fn a_rollback_request_with_a_stale_observation_of_an_ended_switch_is_refused() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r5-14").0, ExitCode::Ok);
    let path = switch::open_switch(&rig.cfg).unwrap().path;
    let new = old.successor("0.2.0", 11, &rig);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    // What the handler saw before the commit: the journal up to health-2, a soaking switch.
    let text = std::fs::read_to_string(&path).unwrap();
    let cut = text.find("\"step\":\"committed\"").unwrap();
    let before = &text[..text[..cut].rfind('\n').map_or(0, |i| i + 1)];
    let mut stale = bold_helperd::layout::parse_open(before).expect("open before the commit");
    stale.path = path;
    assert!(matches!(stale.phase, switch::Phase::Soaking { .. }));
    let (code, env) = update::ask_abort_with(&rig.ctx(), &new, &stale, false);
    assert_eq!(code, ExitCode::StateConflict, "{env:?}");
    assert!(env.error.unwrap_or_default().contains("has ended"));
    assert!(
        !switch::abort_path(&rig.cfg).exists(),
        "no abort file nobody reads"
    );

    // Negative control: a switch that is really soaking accepts the request.
    let rig = Rig::new();
    rig.stage("0.2.0");
    let old = Fake::new(&rig, "0.1.0", 10);
    assert_eq!(update::apply(&rig.ctx(), &old, "t-r5-14b").0, ExitCode::Ok);
    let mut soaking = switch::open_switch(&rig.cfg).unwrap();
    let path = soaking.path.clone();
    // Health-1 passed in the journal: append its line as the new helperd would.
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(r#"{"txn":"t-r5-14b","step":"health-1","state":"ok","detail":{}}"#);
    text.push('\n');
    std::fs::write(&path, &text).unwrap();
    soaking.phase = switch::Phase::Healthy;
    let (code, env) = update::ask_abort_with(&rig.ctx(), &old, &soaking, false);
    assert_eq!(code, ExitCode::Ok, "{env:?}");
    assert!(switch::abort_path(&rig.cfg).exists());
}

// ── automatic apply (`auto.rs`, the owner's `update.auto`, 2026-12-19) ───────────────────────────────

fn set_pref(rig: &Rig, id: &str, v: &str) {
    let p = bold_helperd::prefs::spec(id).unwrap();
    bold_helperd::prefs::set(&rig.cfg.state, &p, v, "t").unwrap();
}

fn auto_events(rig: &Rig) -> String {
    events_with(rig, "auto-apply")
}

/// The event files that hold `text`.
fn events_with(rig: &Rig, text: &str) -> String {
    std::fs::read_dir(rig.root.join("state/events/helperd"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .filter(|t| t.contains(text))
        .collect()
}

/// Battery never delays an update: with the Mac on battery or in Low Power Mode, an offered release is applied at the
/// first check. A wait record that BoldOS 0.1.93 left (`update/power-wait.json`) changes nothing.
#[test]
fn auto_apply_runs_at_the_first_check_on_battery_and_in_low_power_mode() {
    use bold_helperd::auto::{self, Apply};
    for p in ["battery", "low-power"] {
        let mut rig = Rig::new();
        rig.cfg.pmset = fake_pmset(&rig.root, p);
        rig.feed("0.2.0", b"a signed pkg");
        let ctx = rig.ctx();
        let old = Fake::new(&rig, "0.1.0", 10);
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let call = |verb: &str, _args: Value| {
            calls.borrow_mut().push(verb.to_string());
            let (exit, envelope) = update::apply(&ctx, &old, "t-auto-power");
            bold_proto::Response {
                id: "auto".into(),
                exit,
                envelope,
            }
        };
        set_pref(&rig, "update.auto", "apply");
        let dir = rig.cfg.state.join("update");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test-power"), p).unwrap();
        std::fs::write(
            dir.join("power-wait.json"),
            r#"{"since_ms":1,"reason":"low_power"}"#,
        )
        .unwrap();
        assert!(
            !auto::verify_lines(&rig.cfg)
                .iter()
                .any(|l| l.check == "power-gate"),
            "{p}"
        );
        let ev = update::evaluate(&rig.cfg);
        assert_eq!(
            auto::apply_decision(&rig.cfg, &ev),
            Apply::Run("0.2.0".into()),
            "{p}"
        );
        auto::after_check(&ctx, &ev, &call);
        assert_eq!(*calls.borrow(), ["update.apply"], "{p}");
        assert_eq!(rig.current(), "releases/0.2.0", "{p}");
    }
}

/// A `pmset` that says battery at 5 percent, or Low Power Mode, whatever it is asked.
fn fake_pmset(root: &Path, power: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let text = match power {
        "battery" => {
            "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t5%; discharging\n"
        }
        _ => "Now drawing from 'AC Power'\n lowpowermode         1\n",
    };
    let f = root.join("pmset");
    std::fs::write(&f, format!("#!/bin/sh\ncat <<'EOF'\n{text}EOF\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    f
}

/// `update.auto apply`: after a check that finds a newer release, the same `update.apply` runs (here with the fake
/// host); a bad version and an open switch are skipped, each with an event, and nothing is called.
#[test]
fn auto_apply_runs_on_available_and_skips_a_bad_version_and_an_open_switch() {
    use bold_helperd::auto::{self, Apply};
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let calls = std::cell::RefCell::new(Vec::<String>::new());
    let call = |verb: &str, _args: Value| {
        calls.borrow_mut().push(verb.to_string());
        let (exit, envelope) = update::apply(&ctx, &old, "t-auto-1");
        bold_proto::Response {
            id: "auto".into(),
            exit,
            envelope,
        }
    };
    // Negative control: off by default, the newer release waits for a person.
    let ev = update::evaluate(&rig.cfg);
    assert_eq!(ev.state, update_status::UpdateState::Available);
    assert_eq!(auto::apply_decision(&rig.cfg, &ev), Apply::Nothing);
    auto::after_check(&ctx, &ev, &call);
    assert!(calls.borrow().is_empty());
    assert_eq!(rig.current(), "releases/0.1.0");

    set_pref(&rig, "update.auto", "apply");
    // A version marked bad on this Mac is never applied.
    std::fs::write(rig.boldos().join("anchor/bad-versions"), "0.2.0\n").unwrap();
    let ev = update::evaluate(&rig.cfg);
    assert!(
        matches!(
            auto::apply_decision(&rig.cfg, &ev),
            Apply::Skip("bad_release", _)
        ),
        "{:?}",
        ev.state
    );
    auto::after_check(&ctx, &ev, &call);
    assert!(calls.borrow().is_empty());
    assert!(auto_events(&rig).contains(r#""reason":"bad_release""#));
    std::fs::remove_file(rig.boldos().join("anchor/bad-versions")).unwrap();

    // An installed app asks to wait (an Apple sign-in runs): the switch would restart it.
    let receipt = rig.cfg.state.join("receipts/app-mes.json");
    std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
    std::fs::write(&receipt, r#"{"id":"mes"}"#).unwrap();
    let data = bold_helperd::appdirs::data_dir(&rig.cfg, "mes");
    std::fs::create_dir_all(&data).unwrap();
    let until = bold_proto::time::now_ms() / 1000 + 360;
    let lease = format!(r#"{{"v":1,"until":{until},"reason":"signin"}}"#);
    std::fs::write(data.join("update-hold.json"), lease).unwrap();
    let ev = update::evaluate(&rig.cfg);
    auto::after_check(&ctx, &ev, &call);
    assert!(calls.borrow().is_empty());
    assert!(auto_events(&rig).contains(r#""reason":"app_busy""#));
    // The start of the wait cannot be written: a wait with no known end holds nothing back.
    let apps = rig.cfg.state.join("apps");
    std::fs::remove_dir_all(&apps).unwrap();
    std::fs::write(&apps, "").unwrap();
    let blocked = std::cell::Cell::new(0);
    auto::after_check(&ctx, &ev, &|verb, _| {
        assert_eq!(verb, "update.apply");
        blocked.set(blocked.get() + 1);
        bold_proto::Response {
            id: "auto".into(),
            exit: ExitCode::StateConflict,
            envelope: bold_proto::Envelope::new("update.apply", false),
        }
    });
    assert_eq!(blocked.get(), 1);
    std::fs::remove_file(&apps).unwrap();
    std::fs::remove_file(data.join("update-hold.json")).unwrap();
    std::fs::remove_file(receipt).unwrap();

    // Available: update.apply runs once and the switch begins.
    let ev = update::evaluate(&rig.cfg);
    assert_eq!(
        auto::apply_decision(&rig.cfg, &ev),
        Apply::Run("0.2.0".into())
    );
    auto::after_check(&ctx, &ev, &call);
    assert_eq!(*calls.borrow(), ["update.apply"]);
    assert_eq!(rig.current(), "releases/0.2.0");
    assert!(switch::open_switch(&rig.cfg).is_some());
    let ev_text = auto_events(&rig);
    assert!(
        ev_text.contains(r#""decision":"run""#) && ev_text.contains(r#""decision":"done""#),
        "{ev_text}"
    );

    // A newer release while that switch is open (soaking): skipped, nothing called.
    rig.feed("0.3.0", b"another signed pkg");
    let ev = update::evaluate(&rig.cfg);
    assert!(ev.release.is_some(), "{:?}", ev.state);
    assert!(matches!(
        auto::apply_decision(&rig.cfg, &ev),
        Apply::Skip("switch_open", _)
    ));
    auto::after_check(&ctx, &ev, &call);
    assert_eq!(calls.borrow().len(), 1);
    assert!(auto_events(&rig).contains(r#""reason":"switch_open""#));
}

/// The reader gate at the switch (review round 2, finding 4): while a fragment holds a sandboxed run, a release with no
/// `share/features/sandboxed-runs` is refused (its helper could not rebuild the registry); with the mark it goes on to
/// the next check.
#[test]
fn a_release_that_cannot_read_a_sandboxed_row_is_refused_while_one_exists() {
    let rig = Rig::new();
    let host = Fake::new(&rig, "0.1.0", 10);
    let d = bold_helperd::registry::dir(&rig.cfg).join("registry.d");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("app-a.json"),
        r#"{"format":1,"rows":[{"id":"a","run":["/usr/bin/sandbox-exec","-f","/x/a.sb","/Library/BoldOS/bin/a"]}]}"#,
    )
    .unwrap();
    rig.release("0.3.0");
    let mut cfg = rig.cfg.clone();
    cfg.launchctl = PathBuf::new();
    let ctx = Ctx::open(cfg).unwrap();
    let v = bold_helperd::feed::Version(0, 3, 0);
    let r = switch::begin(&ctx, &host, Mode::Update, v, "t-sb-1").unwrap_err();
    assert_eq!(
        (r.exit, r.check),
        (ExitCode::RefusedByPolicy, "sandbox"),
        "{}",
        r.why
    );
    let mark = rig
        .boldos()
        .join("releases/0.3.0")
        .join(bold_helperd::rowsandbox::READER_MARK);
    std::fs::create_dir_all(mark.parent().unwrap()).unwrap();
    std::fs::write(&mark, "x\n").unwrap();
    let r = switch::begin(&ctx, &host, Mode::Update, v, "t-sb-2").unwrap_err();
    assert_eq!(r.check, "no_deadman", "the gate passes: {}", r.why);
    assert_eq!(rig.current(), "releases/0.1.0");
}

/// The apps-tree gate at the switch (step 3b): while an app's receipt says its rows run as its pool user, a release
/// with no `share/features/apps-tree` is refused (its helper would run them as _boldsvc, on data it cannot read);
/// with the mark it goes on to the next check. With no moved app the mark is not needed.
#[test]
fn a_release_that_cannot_run_a_moved_app_is_refused_while_one_exists() {
    let rig = Rig::new();
    let host = Fake::new(&rig, "0.1.0", 10);
    rig.release("0.3.0");
    let mut cfg = rig.cfg.clone();
    cfg.launchctl = PathBuf::new();
    let ctx = Ctx::open(cfg).unwrap();
    let v = bold_helperd::feed::Version(0, 3, 0);
    let receipts = rig.cfg.state.join("receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    // An app still in the main tree: no mark needed.
    std::fs::write(receipts.join("app-a.json"), r#"{"id":"a"}"#).unwrap();
    let r = switch::begin(&ctx, &host, Mode::Update, v, "t-at-1").unwrap_err();
    assert_eq!(r.check, "no_deadman", "{}", r.why);
    std::fs::write(
        receipts.join("app-a.json"),
        r#"{"id":"a","runs_as":"pool","user":{"name":"_boldapp2","uid":902}}"#,
    )
    .unwrap();
    let r = switch::begin(&ctx, &host, Mode::Update, v, "t-at-2").unwrap_err();
    assert_eq!(
        (r.exit, r.check),
        (ExitCode::RefusedByPolicy, "apps_tree"),
        "{}",
        r.why
    );
    assert!(r.why.contains("a as its own user"), "{}", r.why);
    // The rollback verb (tier 1, also on the web) meets the same gate: `previous` without the mark is refused.
    let link = rig.boldos().join("previous");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("releases/0.3.0", &link).unwrap();
    let (exit, e) = bold_helperd::update::rollback(&ctx, &host, "t-at-back");
    assert_eq!(exit, ExitCode::RefusedByPolicy, "{:?}", e.error);
    assert!(
        e.error
            .as_ref()
            .unwrap()
            .contains("share/features/apps-tree"),
        "{:?}",
        e.error
    );
    assert_eq!(rig.current(), "releases/0.1.0");
    let mark = rig
        .boldos()
        .join("releases/0.3.0")
        .join(bold_helperd::apptree::APPS_MARK);
    std::fs::create_dir_all(mark.parent().unwrap()).unwrap();
    std::fs::write(&mark, "x\n").unwrap();
    let r = switch::begin(&ctx, &host, Mode::Update, v, "t-at-3").unwrap_err();
    assert_eq!(r.check, "no_deadman", "the gate passes: {}", r.why);
    assert_eq!(rig.current(), "releases/0.1.0");
}

// ── a daemon that is not loaded in launchd (the locked rollback, 2026-12-22) ────────────────────

/// `Fake`, with launchd's own answer for the daemons: the start commands are `RealHost`'s, against the fake launchctl,
/// and a job that is not loaded (`unload`) shows no process until one of them loads it. `Fake` alone starts any job.
struct Launchd<'a> {
    fake: &'a Fake,
    real: host::RealHost<'a>,
}

fn job_file(root: &Path, name: &str) -> PathBuf {
    root.join(format!("out.{}", bold_helperd::plists::label(name)))
}

/// The job is gone from launchd, its plist stays on disk (`launchctl bootout` by somebody else).
fn unload(rig: &Rig, name: &str) {
    std::fs::write(job_file(&rig.root, name), "0\n").unwrap();
}

impl<'a> Launchd<'a> {
    fn new(fake: &'a Fake, ctx: &'a Ctx) -> Launchd<'a> {
        Launchd {
            fake,
            real: host::RealHost { ctx },
        }
    }
    fn has_job(&self, name: &str) -> bool {
        !job_file(self.fake.boldos.parent().unwrap(), name).exists()
    }
}

impl Host for Launchd<'_> {
    fn me(&self) -> Proc {
        self.fake.me()
    }
    fn daemon(&self, name: &str) -> Option<Proc> {
        self.has_job(name).then(|| self.fake.daemon(name)).flatten()
    }
    fn loaded(&self, name: &str) -> bool {
        self.real.loaded(name)
    }
    fn ensure_loaded(&self, name: &str) -> Result<bool, String> {
        self.real.ensure_loaded(name)
    }
    fn restart_daemon(&self, name: &str) -> Result<(), String> {
        self.real.restart_daemon(name)?;
        self.fake.restart_daemon(name)
    }
    fn start_daemon(&self, name: &str) -> Result<(), String> {
        if name == "web" && !self.has_job(name) {
            self.fake.s.lock().unwrap().web_down = true;
        }
        self.real.start_daemon(name)?;
        self.fake.start_daemon(name)
    }
    fn reload_daemon(&self, name: &str) -> Result<(), String> {
        self.real.reload_daemon(name)?;
        self.fake.reload_daemon(name)
    }
    fn restart_supervisor_clean(&self, reload: bool) -> Result<(), String> {
        self.fake.restart_supervisor_clean(reload)
    }
    fn restart_me(&self) {
        self.fake.restart_me()
    }
    fn reload_me(&self) {
        self.fake.reload_me()
    }
    fn rows(&self) -> Result<Vec<Row>, String> {
        self.fake.rows()
    }
    fn restart_row(&self, id: &str) -> Result<RowRestart, String> {
        self.fake.restart_row(id)
    }
    fn verify(&self) -> Vec<VerifyLine> {
        self.fake.verify()
    }
    fn verify_modules(&self) -> Vec<VerifyLine> {
        self.fake.verify_modules()
    }
    fn verify_apps(&self) -> Vec<VerifyLine> {
        self.fake.verify_apps()
    }
    fn just_started(&self) -> bool {
        self.fake.just_started()
    }
    fn verify_root_rows(&self) -> Vec<VerifyLine> {
        self.fake.verify_root_rows()
    }
}

/// Every plist is installed and 0.2.0 renders the same ones: the switch restarts web and rewrites no plist.
fn same_plists_box(rig: &Rig) {
    plists_box(rig);
    rig.stage("0.2.0");
    let libexec = rig.boldos().join("releases/0.2.0/libexec");
    std::fs::write(libexec.join("plists.sh"), old_plists_sh()).unwrap();
}

fn bootstrap_of(rig: &Rig, name: &str) -> String {
    let p = bold_helperd::plists::path(&rig.cfg, name);
    format!("bootstrap system {}", p.display())
}

/// `kickstart` cannot start a job launchd does not know. The rollback's start loads it from its installed plist, with
/// no bootout, and so does the end of the clean supervisor restart.
#[test]
fn a_job_that_is_not_loaded_is_loaded_from_its_installed_plist() {
    let rig = Rig::new();
    plists_box(&rig);
    let ctx = rig.ctx();
    let host = host::RealHost { ctx: &ctx };
    unload(&rig, "web");
    host.start_daemon("web").unwrap();
    let log = launchctl_log(&rig);
    assert!(log.contains(&bootstrap_of(&rig, "web")), "{log:?}");
    assert!(!log.iter().any(|l| l.starts_with("bootout")), "{log:?}");
    // supd goes away while the clean restart shuts its tree down.
    let gone = job_file(&rig.root, "supd");
    script(
        &rig.cfg.sup_exe,
        &format!(
            "[ \"$1\" = shutdown ] && echo 0 > '{}'\necho '{{\"ok\":true}}'\n",
            gone.display()
        ),
    );
    host.restart_supervisor_clean(false).unwrap();
    let log = launchctl_log(&rig);
    assert!(log.contains(&bootstrap_of(&rig, "supd")), "{log:?}");
    // Negative control: a loaded job gets the kickstart, never a second bootstrap.
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    host.start_daemon("web").unwrap();
    let log = launchctl_log(&rig);
    assert!(
        log.contains(&"kickstart system/co.boldos.web".to_string()),
        "{log:?}"
    );
    assert!(!log.iter().any(|l| l.starts_with("bootstrap")), "{log:?}");
}

/// A Mac whose dashboard job was already gone locked itself at its first update: the switch could not restart web, and
/// neither could the rollback. Now the job is loaded before anything moves, and the update goes through.
#[test]
fn a_job_missing_before_the_update_is_loaded_and_the_update_goes_through() {
    let rig = Rig::new();
    same_plists_box(&rig);
    unload(&rig, "web");
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &Launchd::new(&old, &ctx), "t-lk-before");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    assert_eq!(rig.current(), "releases/0.2.0");
    let new = old.successor("0.2.0", 11, &rig);
    let how = switch::resume(&ctx, &Launchd::new(&new, &ctx));
    assert_eq!(how, Some(End::Committed), "{}", rig.journal());
}

/// Only launchd's "not found" (113) means a missing job. Another error says nothing: the loaded job is restarted as
/// before, and no second bootstrap fails a good update. The dead-man script reads it the same way.
#[test]
fn a_launchctl_error_is_not_read_as_not_loaded() {
    let rig = Rig::new();
    same_plists_box(&rig);
    std::fs::write(rig.root.join("print.fail"), "64\n").unwrap();
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &Launchd::new(&old, &ctx), "t-lk-64");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let o = switch::open_switch(&rig.cfg).unwrap();
    let fire = switch::deadman_dir(&rig.cfg, &o.txn).join("fire.sh");
    let st = std::process::Command::new("/bin/sh")
        .arg(fire)
        .status()
        .unwrap();
    assert!(st.success());
    let log = launchctl_log(&rig);
    for d in ["web", "helperd"] {
        assert!(!log.contains(&bootstrap_of(&rig, d)), "{d}: {log:?}");
        let kick = format!("kickstart -k system/co.boldos.{d}");
        assert!(log.contains(&kick), "{d}: {log:?}");
    }
}

/// The lab's fault (0.1.91 to 0.1.92, SIP on): web leaves launchd during the soak. The rollback must finish.
#[test]
fn a_job_lost_during_the_soak_is_loaded_by_the_rollback_which_finishes() {
    let rig = Rig::new();
    same_plists_box(&rig);
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &Launchd::new(&old, &ctx), "t-lk-watch");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    new.s.lock().unwrap().red = true;
    unload(&rig, "web");
    let how = switch::resume(&ctx, &Launchd::new(&new, &ctx));
    assert_eq!(how, Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    let how = switch::resume(&ctx, &Launchd::new(&back, &ctx));
    assert_eq!(how, Some(End::RolledBack), "{}", rig.journal());
    assert!(switch::open_switch(&rig.cfg).is_none());
}

/// A job that is missing and cannot be loaded (`launchctl disable`): refused before the links move, with the reason,
/// and the next update is not locked out.
#[test]
fn a_job_that_cannot_be_loaded_refuses_the_update_before_anything_moves() {
    let rig = Rig::new();
    same_plists_box(&rig);
    unload(&rig, "web");
    let reject = rig.root.join("bootstrap.reject");
    std::fs::write(&reject, "<string>co.boldos.web</string>").unwrap();
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let host = Launchd::new(&old, &ctx);
    let (code, env) = update::apply(&ctx, &host, "t-lk-disabled");
    assert_ne!(code, ExitCode::Ok);
    assert!(
        switch::open_switch(&rig.cfg).is_none(),
        "the switch is closed: {}",
        rig.journal()
    );
    assert!(
        !rig.journal().contains(r#""step":"switch""#),
        "nothing moved: {}",
        rig.journal()
    );
    assert_eq!(rig.current(), "releases/0.1.0");
    assert!(switch::bad_versions(&rig.cfg).is_empty());
    assert!(!rig.plist().is_file(), "no dead-man is left");
    assert!(env.error.unwrap_or_default().contains("co.boldos.web"));
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(job_not_loaded)")
    );
    // The job can be loaded again: the same update goes through.
    std::fs::remove_file(&reject).unwrap();
    let (code, env) = update::apply(&ctx, &host, "t-lk-enabled");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
}

/// The dead-man script has the same rule for a job whose plist did not change, helperd included.
#[test]
fn the_fire_loads_a_job_that_is_not_loaded() {
    let rig = Rig::new();
    same_plists_box(&rig);
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&rig.ctx(), &old, "t-lk-fire");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    for d in ["web", "helperd"] {
        unload(&rig, d);
    }
    let o = switch::open_switch(&rig.cfg).unwrap();
    let dm = switch::deadman_dir(&rig.cfg, &o.txn);
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    let st = std::process::Command::new("/bin/sh")
        .arg(dm.join("fire.sh"))
        .status()
        .unwrap();
    assert!(st.success());
    let log = launchctl_log(&rig);
    for d in ["web", "helperd"] {
        assert!(log.contains(&bootstrap_of(&rig, d)), "{d}: {log:?}");
    }
    assert_eq!(
        std::fs::read_to_string(dm.join("script-outcome"))
            .unwrap()
            .trim(),
        "restored"
    );
    // Negative control: a loaded job is kickstarted, not loaded a second time.
    assert!(log.contains(&"kickstart -k system/co.boldos.supd".to_string()));
    assert!(!log.contains(&bootstrap_of(&rig, "supd")), "{log:?}");
}

/// Every try of an open rollback repeated the clean supervisor restart (all rows go down: Mes's hub was away 2 to 2.6 s
/// each time) and each plist reload. A try now leaves alone all that an earlier try put back.
#[test]
fn a_rollback_retry_repeats_no_clean_supervisor_restart_and_no_reload() {
    let rig = Rig::new();
    plists_box(&rig);
    rig.stage("0.2.0");
    let rel = rig.boldos().join("releases/0.2.0");
    with_plists(&rel);
    std::fs::write(rel.join("libexec/s6/bin/s6-supervise"), "s6-supervise v2\n").unwrap();
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    old.s.lock().unwrap().trees = ["rootsupd", "appsupd"]
        .map(|n| {
            let exe = rig.exe("0.1.0", "bold-sup");
            (n, Proc { pid: 60, exe })
        })
        .to_vec();
    let (code, env) = update::apply(&ctx, &old, "t-lk-retry");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    {
        let mut s = new.s.lock().unwrap();
        (s.red, s.row_fails) = (true, true);
    }
    assert_eq!(switch::resume(&ctx, &new), Some(End::Restarting));
    {
        let s = new.s.lock().unwrap();
        assert!(s.restarts.contains(&"supd clean".to_string()));
        assert!(s.reloads.contains(&"web".to_string()));
    }
    // canary cannot be put back yet, so the rollback stays open. The rest already runs from the old release.
    let back = new_successor(&rig, &new, 12);
    back.s.lock().unwrap().row_fails = true;
    assert_eq!(switch::resume(&ctx, &back), Some(End::RollbackFailed));
    {
        let s = back.s.lock().unwrap();
        assert_eq!(s.restarts, ["row canary"], "only what is not back");
        assert!(s.reloads.is_empty(), "{:?}", s.reloads);
    }
    back.s.lock().unwrap().row_fails = false;
    assert_eq!(switch::resume(&ctx, &back), Some(End::RolledBack));
}

/// The rollback removes a plist the switch created, and boots its job out. That job is gone on purpose: the final check
/// waited for it to run and kept the switch open for good. The apps tree meets this on every Mac updated to 0.1.94: only
/// the next switch creates its plist.
#[test]
fn a_rollback_does_not_wait_for_an_apps_tree_or_lifeboat_whose_plist_it_removed() {
    for job in ["appsupd", "lifeboat"] {
        let rig = Rig::new();
        plists_box(&rig);
        let plist = bold_helperd::plists::path(&rig.cfg, job);
        std::fs::remove_file(&plist).unwrap();
        rig.stage("0.2.0");
        with_plists(&rig.boldos().join("releases/0.2.0"));
        let ctx = rig.ctx();
        let old = Fake::new(&rig, "0.1.0", 10);
        let (code, env) = update::apply(&ctx, &Launchd::new(&old, &ctx), "t-lk-created");
        assert_eq!(code, ExitCode::Ok, "{job}: {:?}", env.error);
        assert!(plist.is_file(), "{job}: the switch created it");
        let new = old.successor("0.2.0", 11, &rig);
        new.s.lock().unwrap().red = true;
        let how = switch::resume(&ctx, &Launchd::new(&new, &ctx));
        assert_eq!(how, Some(End::Restarting), "{job}");
        assert!(!plist.exists(), "{job}");
        let back = new.successor("0.1.0", 12, &rig);
        let how = switch::resume(&ctx, &Launchd::new(&back, &ctx));
        assert_eq!(how, Some(End::RolledBack), "{job}: {}", rig.journal());
    }
}

/// An open rollback shut every later update out until helperd started again. Now helperd tries it again by itself, also
/// when a job left launchd after `rollback-restarts ok`, and the next check takes the newer release.
#[test]
fn helperd_retries_a_failed_rollback_and_the_next_check_takes_the_newer_release() {
    use bold_helperd::auto::{self, Apply};
    let rig = Rig::new();
    same_plists_box(&rig);
    let ctx = rig.ctx();
    let old = Fake::new(&rig, "0.1.0", 10);
    let (code, env) = update::apply(&ctx, &Launchd::new(&old, &ctx), "t-lk-auto");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
    let new = old.successor("0.2.0", 11, &rig);
    // Negative control: a switch that is not a failed rollback is left alone.
    assert_eq!(update::retry_failed(&ctx, &Launchd::new(&new, &ctx)), None);
    assert_eq!(rig.current(), "releases/0.2.0");
    new.s.lock().unwrap().red = true;
    let how = switch::resume(&ctx, &Launchd::new(&new, &ctx));
    assert_eq!(how, Some(End::Restarting));
    let back = new.successor("0.1.0", 12, &rig);
    unload(&rig, "web");
    let host = Launchd::new(&back, &ctx);
    assert_eq!(switch::resume(&ctx, &host), Some(End::RollbackFailed));
    assert_eq!(
        rig.status().str_of("state").as_deref(),
        Some("rollback-failed")
    );
    set_pref(&rig, "update.auto", "apply");
    rig.feed("0.3.0", b"a newer signed pkg");
    let ev = update::evaluate(&rig.cfg);
    assert!(matches!(
        auto::apply_decision(&rig.cfg, &ev),
        Apply::Skip("switch_open", _)
    ));
    // Somebody else holds the change lock: not now.
    let held = ctx.try_lock("t-other", "app.upgrade").ok().unwrap();
    assert_eq!(update::retry_failed(&ctx, &host), None);
    drop(held);
    assert_eq!(update::retry_failed(&ctx, &host), Some("rolled_back"));
    assert_eq!(ctx.holder(), None, "the lock is free again");
    let ev = update::evaluate(&rig.cfg);
    assert_eq!(
        auto::apply_decision(&rig.cfg, &ev),
        Apply::Run("0.3.0".into())
    );
}

/// A cut after the switch's `end` line and before the disarm left the dead-man's job in launchd: uninstall and the next
/// update were refused. The next start of helperd removes it.
#[test]
fn a_start_of_helperd_removes_the_dead_man_of_a_switch_that_ended() {
    let rig = Rig::new();
    let start = || {
        let ctx = std::sync::Arc::new(rig.ctx());
        if let Some(t) = update::start(&ctx, bold_helperd::dispatch::handle_auto) {
            t.join().unwrap();
        }
    };
    let bootout = format!("bootout system/{}", rig.cfg.update_label);
    let new = switching(&rig, "t-cut-end");
    let armed = std::fs::read(rig.plist()).unwrap();
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    std::fs::write(rig.plist(), &armed).unwrap(); // the cut: `end` is written, the disarm did not run
    let _ = std::fs::remove_file(rig.root.join("launchctl.log"));
    start();
    assert!(!rig.plist().exists());
    assert!(launchctl_log(&rig).contains(&bootout));
}

/// A full disk refused a step before the links moved, and the `end` line too: the switch stayed open, and every update
/// was refused until helperd started again. helperd's retry closes it.
#[test]
fn helperd_closes_a_refused_switch_whose_end_line_was_refused() {
    let rig = Rig::new();
    rig.stage("0.2.0");
    let ctx = rig.ctx();
    let host = Fake::new(&rig, "0.1.0", 10);
    std::fs::create_dir_all(bold_helperd::layout::dir(&rig.cfg)).unwrap();
    fail_steps(&rig, "staged ok\nend refused\n");
    assert_ne!(update::apply(&ctx, &host, "t-plan").0, ExitCode::Ok);
    let open = switch::open_switch(&rig.cfg).unwrap();
    assert_eq!(open.phase, switch::Phase::Planned);
    // The disk is still full: the switch stays open.
    assert_eq!(update::retry_failed(&ctx, &host), Some("refused"));
    assert!(switch::open_switch(&rig.cfg).is_some());
    fail_steps(&rig, "");
    assert_eq!(
        update::apply(&ctx, &host, "t-plan-2").0,
        ExitCode::StateConflict
    );
    // A switch at work holds the lock: left alone.
    let held = ctx.try_lock("t-plan", "update.apply").ok().unwrap();
    assert_eq!(update::retry_failed(&ctx, &host), None);
    drop(held);
    assert_eq!(update::retry_failed(&ctx, &host), Some("refused"));
    assert!(switch::open_switch(&rig.cfg).is_none());
    assert_eq!(rig.current(), "releases/0.1.0");
    let (code, env) = update::apply(&ctx, &host, "t-plan-3");
    assert_eq!(code, ExitCode::Ok, "{:?}", env.error);
}

/// A start that cannot read a journal does not know whether its switch ended: the dead-man stays.
#[test]
fn a_start_of_helperd_keeps_the_dead_man_when_a_journal_cannot_be_read() {
    let rig = Rig::new();
    let _new = switching(&rig, "t-unread");
    let journal = switch::open_switch(&rig.cfg).unwrap().path;
    let kept = journal.with_extension("kept");
    std::fs::rename(&journal, &kept).unwrap();
    std::fs::create_dir(&journal).unwrap(); // a read of it fails, for root too
    let ctx = std::sync::Arc::new(rig.ctx());
    if let Some(t) = update::start(&ctx, bold_helperd::dispatch::handle_auto) {
        t.join().unwrap();
    }
    assert!(rig.plist().exists());
    std::fs::remove_dir(&journal).unwrap();
    std::fs::rename(&kept, &journal).unwrap();
    assert!(switch::open_switch(&rig.cfg).is_some());
}

/// Set the time of the last check in the status file to `minutes` ago.
fn checked_ago(rig: &Rig, minutes: i64) {
    let f = update_status::status_path(&rig.cfg);
    let mut v = bold_proto::json::parse(&std::fs::read_to_string(&f).unwrap()).unwrap();
    let at = bold_proto::time::now_ms() - minutes * 60_000;
    v.set("checked_ms", bold_proto::json::n(at as f64));
    std::fs::write(&f, bold_proto::json::to_string(&v)).unwrap();
}

#[test]
fn a_check_that_did_not_reach_the_feed_is_due_again_soon() {
    let mut rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let day = Duration::from_secs(24 * 3600);
    let due = |rig: &Rig, minutes: i64, every: Duration| {
        checked_ago(rig, minutes);
        update_status::check_due(&rig.cfg, every)
    };
    let online = rig.cfg.curl.clone();
    rig.cfg.curl = rig.root.join("fake/curl-offline");
    script(&rig.cfg.curl, "exit 7\n");
    update::check(&rig.ctx());
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(feed_unreachable)")
    );
    assert!(!due(&rig, 5, day), "not at every tick");
    assert!(due(&rig, 16, day));
    assert!(
        due(&rig, 2, Duration::from_secs(60)),
        "a shorter interval stays"
    );
    // Negative control: a check that read the feed holds for the whole interval.
    rig.cfg.curl = online;
    update::check(&rig.ctx());
    assert_eq!(rig.status().str_of("state").as_deref(), Some("available"));
    assert!(!due(&rig, 16, day));
}

/// The feed came and its signature did not, or a check failed while a switch was open: due again as soon.
#[test]
fn a_check_with_no_whole_answer_is_due_again_soon() {
    let mut rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let day = Duration::from_secs(24 * 3600);
    let due = |rig: &Rig, minutes: i64| {
        checked_ago(rig, minutes);
        update_status::check_due(&rig.cfg, day)
    };
    let online = rig.cfg.curl.clone();
    let cut = rig.root.join("fake/curl-cut");
    script(
        &cut,
        &format!(
            "for a in \"$@\"; do case \"$a\" in *.sig) exit 7;; esac; done\nexec '{}' \"$@\"\n",
            online.display()
        ),
    );
    rig.cfg.curl = cut;
    update::check(&rig.ctx());
    assert_eq!(
        rig.status().str_of("label").as_deref(),
        Some("blocked(feed_signature)")
    );
    assert!(!due(&rig, 5), "not at every tick");
    assert!(due(&rig, 16));

    rig.cfg.curl = online.clone();
    update::check(&rig.ctx());
    assert!(!due(&rig, 16), "a whole answer holds");
    let new = switching(&rig, "t-cut");
    rig.cfg.curl = rig.root.join("fake/curl-offline");
    script(&rig.cfg.curl, "exit 7\n");
    update::check(&rig.ctx());
    assert_eq!(
        rig.status().str_of("state").as_deref(),
        Some("switching"),
        "the journal says the state"
    );
    assert!(!due(&rig, 5));
    assert!(due(&rig, 16), "during the switch");
    checked_ago(&rig, 1);
    assert_eq!(switch::resume(&rig.ctx(), &new), Some(End::Committed));
    assert!(
        update_status::check_due(&rig.cfg, day),
        "after the end, which drops the reason"
    );
    // Negative control: after an answer that came, the end of a switch asks for no check.
    rig.cfg.curl = online;
    update::check(&rig.ctx());
    assert!(!due(&rig, 16));
}

/// A check under `updates: host` reads no feed, so it does not count, whatever state the file keeps.
#[test]
fn a_check_is_due_once_the_host_no_longer_brings_releases() {
    let rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let ctx = rig.ctx();
    let due = || update_status::check_due(&rig.cfg, Duration::from_secs(24 * 3600));
    update::check(&ctx);
    assert!(!due(), "negative control: the feed was read");
    let f = update_status::status_path(&rig.cfg);
    let mut v = bold_proto::json::parse(&std::fs::read_to_string(&f).unwrap()).unwrap();
    v.set("state", bold_proto::json::s("rolled-back"));
    std::fs::write(&f, bold_proto::json::to_string(&v)).unwrap();
    host_updates(&rig, "host\n");
    update::check(&ctx);
    assert_eq!(rig.status().str_of("state").as_deref(), Some("rolled-back"));
    std::fs::remove_file(rig.boldos().join("anchor/updates")).unwrap();
    assert!(due(), "after a rollback");
    // A switch to a release that the host staged ends with `current`.
    host_updates(&rig, "host\n");
    let new = switching(&rig, "t-host");
    update::check(&ctx);
    assert_eq!(switch::resume(&ctx, &new), Some(End::Committed));
    std::fs::remove_file(rig.boldos().join("anchor/updates")).unwrap();
    assert!(due(), "after a switch");
}

#[test]
fn a_check_that_began_before_the_end_of_a_switch_does_not_replace_its_result() {
    let mut rig = Rig::new();
    rig.feed("0.2.0", b"a signed pkg");
    let status = update_status::status_path(&rig.cfg);
    std::fs::create_dir_all(status.parent().unwrap()).unwrap();
    // A switch rolls back while curl reads the feed.
    let ended = rig.root.join("ended.json");
    std::fs::write(
        &ended,
        r#"{"v":1,"state":"rolled-back","last":{"txn":"t-1","to":"0.2.0","result":"rolled-back"}}"#,
    )
    .unwrap();
    let online = rig.cfg.curl.clone();
    rig.cfg.curl = rig.root.join("fake/curl-slow");
    script(
        &rig.cfg.curl,
        &format!(
            "cp '{}' '{}'\nexec '{}' \"$@\"\n",
            ended.display(),
            status.display(),
            online.display()
        ),
    );
    let ctx = rig.ctx();
    let day = Duration::from_secs(24 * 3600);
    let had = std::fs::read_to_string(&ended).unwrap();
    std::fs::write(
        &ended,
        had.replacen(
            '{',
            &format!(r#"{{"checked_ms":{},"#, bold_proto::time::now_ms()),
            1,
        ),
    )
    .unwrap();
    update::timer_check(&ctx, day);
    assert!(
        update::check_now(&rig.cfg, day),
        "a dropped check of the timer is not its check of the day"
    );
    std::fs::write(&ended, had).unwrap();
    std::fs::write(&status, r#"{"v":1}"#).unwrap();
    let (_, env) = update::check(&ctx);
    let said = |v: &Value| v.str_of("state");
    assert_eq!(said(&env.data.unwrap()).as_deref(), Some("rolled-back"));
    assert!(
        update_status::check_due(&rig.cfg, Duration::from_secs(24 * 3600)),
        "the dropped check runs again"
    );
    // Negative control: a check that began after the end is written.
    let (_, env) = update::check(&ctx);
    assert_eq!(said(&env.data.unwrap()).as_deref(), Some("available"));
}

#[test]
fn a_download_that_a_restart_cut_reads_available_again() {
    let rig = Rig::new();
    let start = |state: &str| {
        let f = update_status::status_path(&rig.cfg);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(
            &f,
            format!(r#"{{"v":1,"state":"{state}","installed":"0.1.0","offered":"0.2.0"}}"#),
        )
        .unwrap();
        let ctx = std::sync::Arc::new(rig.ctx());
        update::start(&ctx, bold_helperd::dispatch::handle_auto)
            .unwrap()
            .join()
            .unwrap();
        rig.status().str_of("state")
    };
    assert_eq!(start("downloading").as_deref(), Some("available"));
    // Negative control: a start leaves every other state.
    assert_eq!(start("bad-release").as_deref(), Some("bad-release"));
}
