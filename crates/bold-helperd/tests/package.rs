//! Package apps end to end in test mode (`docs/plans/2026-12-18-hosted-apps.md`): a real helperd in a temp dir, a
//! catalogue with one package app, and fakes for everything that touches the box. The fake `pkgutil` answers
//! `--check-signature` from a file and "expands" the pkg by copying a prepared tree (`<root>/pkgtree`, the layout of
//! `pkgutil --expand-full`: `PackageInfo`, `Payload/`, `Scripts/`). The pkg's postinstall would leave a marker if it
//! ever ran. curl, codesign and the supervisor client are fakes as in `tests/apps.rs`.

use bold_helperd::{Class, Config, Server};
use bold_proto::client;
use bold_proto::json::{self, b, obj, s, Value};
use bold_proto::{ExitCode, Request, Response};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static N: AtomicU32 = AtomicU32::new(0);
const TEAM: &str = "ABCDE12345";
const GIB: u64 = 1 << 30;
/// The identifier of a channel test's ad-hoc feed signature.
const FEED_ID: &str = "test.boldos.feed";

fn script(path: &Path, body: &str) {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn sha256_hex(path: &Path) -> String {
    let o = std::process::Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

const APP: &str = r#"{"format":1,"id":"mes","name":"Mes","summary":"Your messages on your own Mac",
  "tier":"verified","component":"mes","bundled":null,"data":["state"],"ports":[8495],
  "package":{"pkg_id":"com.startmes.box","grant":{"priority":"critical","vm_slots":2,"vm_reserve":1,
    "settings":["power.sleep","updates.auto-install-macos"],"tcc":["full-disk-access"],"timers":false}}}"#;

const MANIFEST: &str = r#"{"format":1,"id":"mes","version":"1734","channel":"stable","priority":"critical",
  "rows":[
    {"id":"mes-hub","kind":"server","managed":"sup","expect":"up","port":8495,
     "run":["${package}/bin/hub","--port","8495"],
     "env":{"MESSAGES_BIND":"127.0.0.1","MES_STATE_DIR":"${data}/state"},"ready":{"port":8495}},
    {"id":"mes-cell","kind":"server","managed":"sup","expect":"up","priority":"background",
     "run":["${package}/bin/hub","--cell"]}],
  "needs":{"vms":{"macos":1,"reserve":1},"memory_gb":12,"disk_gb":80,
    "network":{"listen":[8495],"outbound":["https"]},
    "tcc":[{"service":"full-disk-access","row":"mes-hub","why":"reads the Messages database"}],"session":"none"},
  "settings":[{"key":"power.sleep","want":"never","why":"the hub answers messages at night"}],
  "update":{"by":"boldos","channel":"stable"}}"#;

const PKGINFO: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<pkg-info overwrite-permissions="true" relocatable="false" identifier="com.startmes.box" postinstall-action="none" version="1734" format-version="2" install-location="/" auth="root">
    <payload numberOfFiles="3" installKBytes="12"/>
    <scripts><postinstall file="./postinstall"/></scripts>
</pkg-info>
"#;

fn sig(team: &str) -> String {
    format!(
        "Package \"mes.pkg\":\n   Status: signed by a developer certificate issued by Apple for distribution\n   Notarization: trusted by the Apple notary service\n   Certificate Chain:\n    1. Developer ID Installer: Start Mes Inc ({team})\n       Expires: 2031-01-01 00:00:00 +0000\n    2. Developer ID Certification Authority\n    3. Apple Root CA\n"
    )
}

struct Rig {
    root: PathBuf,
    server: Option<Server>,
    /// The session rig (`Rig::session`): this process is the owner, with fakes for launchctl, chmod and ls.
    session: bool,
    /// `Config::test_app_wait` (`Rig::patient`).
    app_wait: Option<Duration>,
}

impl Rig {
    fn new() -> Rig {
        Rig::build(false)
    }

    fn build(session: bool) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bhpkg{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state", "staging", "catalog", "BoldOS/bin"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let r = root.display().to_string();
        // The pkg's bytes are opaque to helperd (only pkgutil reads them); the pin is their size and hash.
        std::fs::write(root.join("payload.pkg"), b"xar! a signed installer package").unwrap();
        std::fs::write(
            root.join("catalog/catalog.json"),
            format!(r#"{{"format":1,"apps":[{APP}]}}"#),
        )
        .unwrap();
        let rig = Rig {
            root,
            server: None,
            session,
            app_wait: None,
        };
        rig.pin("Payload/bin/hub");
        rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
        std::fs::write(rig.root.join("pkgsig"), sig(TEAM)).unwrap();
        rig.room(64, 500);
        script(
            &rig.root.join("fake-curl"),
            &format!("out=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\ncp '{r}/payload.pkg' \"$out\"\n"),
        );
        script(
            &rig.root.join("fake-codesign"),
            // A detached signature (a channel feed's) is checked by the real codesign, as in tests/update.rs.
            &format!("case \"$*\" in *--detached*) exec /usr/bin/codesign \"$@\";; esac\ncase \"$1\" in --verify) exit 0;; -dv) echo \"TeamIdentifier={TEAM}\" >&2;; esac\n"),
        );
        // pkgutil: --check-signature prints <root>/pkgsig and exits <root>/pkgsig.exit; --expand-full copies the
        // prepared tree to its new dest dir (as the real one, it wants a dest that does not exist yet).
        script(
            &rig.root.join("fake-pkgutil"),
            &format!("echo \"$1\" >> '{r}/pkgutil.log'\ncase \"$1\" in\n  --check-signature) cat '{r}/pkgsig'; exit \"$(cat '{r}/pkgsig.exit' 2>/dev/null || echo 0)\";;\n  --expand-full) [ -e \"$3\" ] && exit 1; cp -R '{r}/pkgtree' \"$3\";;\n  *) exit 2;;\nesac\n"),
        );
        // The supervisor: the ids in <root>/kids are its children, each in state <root>/rowstate. A reload copies the merged
        // registry as the supervisor's own (the row sandbox's verify reads it). With <root>/no-reload it refuses every
        // reload; with <root>/sup-down it answers nothing. A `stop` holds the row (<root>/held-<row>: `stopped`,
        // `userStopped`) until a `start`, as bold-sup does.
        script(
            &rig.root.join("fake-sup"),
            &format!(
                "[ -e '{r}/sup-down' ] && exit 1\necho \"$1 $2\" >> '{r}/sup.log'\n[ \"$1\" = reload ] && [ -e '{r}/no-reload' ] && {{ echo 'reload refused' >&2; exit 1; }}\n[ \"$1\" = reload ] && mkdir -p '{r}/sup-root/sup/sup' && cp '{r}/state/registry/registry.json' '{r}/sup-root/sup/sup/registry.json'\nkids=\"$(cat '{r}/kids' 2>/dev/null || echo mes-hub mes-cell)\"\nst=\"$(cat '{r}/rowstate' 2>/dev/null || echo running)\"\ncase \"$1\" in\n  status) [ -e '{r}/on-status' ] && . '{r}/on-status'; out=''; for k in $kids; do s=\"$(cat '{r}/rowstate-'$k 2>/dev/null || echo $st)\"; u=false; [ -e '{r}/held-'$k ] && s=stopped && u=true; out=\"$out${{out:+,}}{{\\\"id\\\":\\\"$k\\\",\\\"state\\\":\\\"$s\\\",\\\"userStopped\\\":$u}}\"; done; echo \"{{\\\"ok\\\":true,\\\"children\\\":[$out]}}\";;\n  start|stop) for k in $kids; do [ \"$k\" = \"$2\" ] && {{ if [ \"$1\" = stop ]; then touch '{r}/held-'$k; else rm -f '{r}/held-'$k; fi; echo '{{\"ok\":true}}'; exit 0; }}; done; echo '{{\"ok\":false,\"error\":\"no such registry id\"}}'; exit 1;;\nesac\nexit 0\n"
            ),
        );
        script(&rig.root.join("fake-ps"), "echo /sbin/launchd\n");
        // tmutil: the excluded paths are the lines of <root>/tm-excluded; <root>/tm.fail makes addexclusion fail.
        script(
            &rig.root.join("fake-tmutil"),
            &format!("f='{r}/tm-excluded'; touch \"$f\"; echo \"$*\" >> '{r}/tmutil.log'\ncase \"$1\" in\n  addexclusion) [ -e '{r}/tm.fail' ] && exit 1; grep -qxF \"$2\" \"$f\" || echo \"$2\" >> \"$f\";;\n  removeexclusion) grep -vxF \"$2\" \"$f\" > \"$f.t\"; mv \"$f.t\" \"$f\";;\n  isexcluded) shift; for p; do if grep -qxF \"$p\" \"$f\"; then echo \"[Excluded]    $p\"; else echo \"[Included]    $p\"; fi; done;;\n  *) exit 2;;\nesac\n"),
        );
        // bold-mdexclude: Spotlight's list is the lines of <root>/spot.list.
        script(
            &rig.root.join("fake-mdexclude"),
            &format!("f='{r}/spot.list'; touch \"$f\"\ncase \"$1\" in\n  add) grep -qxF \"$2\" \"$f\" || echo \"$2\" >> \"$f\";;\n  remove) grep -vxF \"$2\" \"$f\" > \"$f.t\"; mv \"$f.t\" \"$f\";;\nesac\nprintf '{{\"ok\":true,\"paths\":[%s]}}\\n' \"$(sed 's/.*/\"&\"/' \"$f\" | paste -sd, -)\"\n"),
        );
        // pfctl: <root>/pf-on is pf's state, <root>/pf-loaded the anchor's rules; <root>/pf.fail makes a load fail.
        script(
            &rig.root.join("fake-pfctl"),
            &format!("echo \"$*\" >> '{r}/pfctl.log'\ncase \"$*\" in\n  '-s info') if [ -e '{r}/pf-on' ]; then echo 'Status: Enabled for 0 days 00:00:01'; else echo 'Status: Disabled'; fi;;\n  -E) touch '{r}/pf-on'; echo 'pf enabled' >&2; echo 'Token : 4242' >&2;;\n  '-X '*) rm -f '{r}/pf-on';;\n  *' -sr') cat '{r}/pf-loaded' 2>/dev/null || true;;\n  *' -F all') rm -f '{r}/pf-loaded';;\n  *' -f '*) [ -e '{r}/pf.fail' ] && {{ echo 'syntax error' >&2; exit 1; }}; cp \"$4\" '{r}/pf-loaded';;\n  *) exit 2;;\nesac\n"),
        );
        let mut rig = rig;
        rig.server = Some(Server::start(rig.cfg()).unwrap().reconciled());
        rig
    }

    fn cfg(&self) -> Config {
        let root = &self.root;
        let mut cfg = Config::under(root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.test_app_wait = self.app_wait;
        cfg.catalog = root.join("catalog");
        cfg.boldos_root = root.join("BoldOS");
        cfg.staging = root.join("staging");
        cfg.curl = root.join("fake-curl");
        cfg.codesign = root.join("fake-codesign");
        cfg.pkgutil = root.join("fake-pkgutil");
        cfg.sup_exe = root.join("fake-sup");
        cfg.svc_root = root.join("sup-root");
        cfg.ps = root.join("fake-ps");
        cfg.tmutil = root.join("fake-tmutil");
        cfg.mdexclude = root.join("fake-mdexclude");
        cfg.pfctl = root.join("fake-pfctl");
        cfg.owner_uid = Some(4242);
        cfg.console = root.join("console");
        std::fs::write(&cfg.console, "").unwrap();
        cfg.script_timeout = Duration::from_secs(20);
        // The channel tests sign their feed ad hoc: the requirement it meets (as tests/update.rs).
        cfg.feed_requirement = Some(format!("identifier \"{FEED_ID}\""));
        if self.session {
            // The owner is this process, logged in unless a test says not (`Rig::logged_out`).
            cfg.owner_uid = Some(std::fs::metadata(root).unwrap().uid());
            cfg.launchctl = root.join("fake-launchctl");
            cfg.chmod = root.join("fake-chmod");
            cfg.ls = root.join("fake-ls");
            cfg.loginwindow_prefs = root.join("loginwindow.plist");
            cfg.kcpassword = root.join("kcpassword");
        }
        cfg
    }

    /// An app change on this rig waits minutes for what comes (a bootstrap that takes, a row that gets green), so how fast
    /// this Mac runs the fakes does not decide the test. For a test whose wait ends well: a wait for what never comes
    /// uses the short waits of the plain rig.
    fn patient(mut self) -> Rig {
        self.server = None;
        self.app_wait = Some(Duration::from_secs(300));
        self.server = Some(Server::start(self.cfg()).unwrap().reconciled());
        self
    }

    /// Run `act` (sh) once in the soak of the next upgrade: when the check that ends the soak asks the supervisor, before
    /// it answers. No clock: a thread that watches the journal can come after the short soak on a busy Mac.
    fn in_soak(&self, act: &str) {
        let hook = self.root.join("on-status");
        std::fs::write(
            &hook,
            format!(
                "if grep -q '\"phase\":\"soak\"' '{}' 2>/dev/null; then\nrm '{}'\n{act}\nfi\n",
                self.journal().display(),
                hook.display()
            ),
        )
        .unwrap();
    }

    /// Did what `in_soak` was given run?
    fn soaked(&self) -> bool {
        !self.root.join("on-status").exists()
    }

    /// `components.json` with the pkg pinned and `exe` inside the expanded tree.
    fn pin(&self, exe: &str) {
        self.pin_version("1734", exe);
    }

    /// `components.json` with the pkg pinned at `version` (the bytes of `<root>/payload.pkg`).
    fn pin_version(&self, version: &str, exe: &str) {
        let pkg = self.root.join("payload.pkg");
        let (size, sha) = (std::fs::metadata(&pkg).unwrap().len(), sha256_hex(&pkg));
        std::fs::write(
            self.root.join("catalog/components.json"),
            format!(
                r#"{{"format":1,"components":{{"mes":{{"version":"{version}","url":"https://example.invalid/mes.pkg",
                "sha256":"{sha}","size":{size},"team_id":"{TEAM}","archive":"pkg","exe":"{exe}","license":"Proprietary"}}}}}}"#
            ),
        )
        .unwrap();
    }

    /// One component pkg at `<pkgtree>/<at>/..`: its `PackageInfo`, `Payload/` with the manifest and `bin/hub`,
    /// and `Scripts/postinstall`, which leaves `<root>/postinstall-ran` if it is ever run.
    fn component_pkg(&self, at: &str, pkg_id: &str, manifest: &str) {
        let tree = self.root.join("pkgtree");
        let dir = Path::new(at)
            .parent()
            .map_or(tree.clone(), |p| tree.join(p));
        let payload = tree.join(at);
        std::fs::create_dir_all(payload.join("bin")).unwrap();
        std::fs::write(
            dir.join("PackageInfo"),
            PKGINFO.replace("com.startmes.box", pkg_id),
        )
        .unwrap();
        std::fs::write(payload.join("boldos.json"), manifest).unwrap();
        script(&payload.join("bin/hub"), "exit 0\n");
        script(
            &dir.join("Scripts/postinstall"),
            &format!("touch '{}/postinstall-ran'\n", self.root.display()),
        );
    }

    fn flat_tree(&self, at: &str, pkg_id: &str, manifest: &str) {
        let _ = std::fs::remove_dir_all(self.root.join("pkgtree"));
        self.component_pkg(at, pkg_id, manifest);
    }

    /// The catalogue with this one app.
    fn catalog(&self, app: &str) {
        std::fs::write(
            self.root.join("catalog/catalog.json"),
            format!(r#"{{"format":1,"apps":[{app}]}}"#),
        )
        .unwrap();
    }

    /// `test-room.json`: RAM and free disk in GiB.
    fn room(&self, ram_gb: u64, free_gb: u64) {
        std::fs::write(
            self.root.join("state/test-room.json"),
            format!(
                r#"{{"ram":{},"disk_free":{},"disk_total":{}}}"#,
                ram_gb * GIB,
                free_gb * GIB,
                2000 * GIB
            ),
        )
        .unwrap();
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn call(&self, class: Class, tty: bool, verb: &str, args: Value) -> Response {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {}\n", class.name()),
        )
        .unwrap();
        let req = Request {
            id: format!("p{}", N.fetch_add(1, Ordering::SeqCst)),
            verb: verb.to_string(),
            args,
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty,
            passphrase: None,
            delegate: None,
        };
        client::call(&self.server.as_ref().unwrap().socket(), &req).unwrap()
    }

    fn owner(&self, verb: &str) -> Response {
        self.call(Class::Owner, false, verb, obj(vec![("app", s("mes"))]))
    }

    /// An agent's install. An app whose grant lets it run a row in the owner's session asks for that first: the
    /// person approves it here, and the agent's call goes on (`an_install_with_a_session_grant_asks_its_own_permission`
    /// checks the ask itself).
    fn install(&self) -> Response {
        let r = self.owner("app.install");
        let asks_session = r.exit == ExitCode::NeedsHuman
            && r.envelope.data.as_ref().is_some_and(|d| {
                d.str_of("approval").is_some()
                    && json::to_string(d.field("asks_more").unwrap_or(&Value::Null))
                        .contains("login session")
            });
        if !asks_session {
            return r;
        }
        self.approve(&r);
        self.owner("app.install")
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.state().join(rel)).unwrap_or_default()
    }

    fn verify_apps(&self) -> Vec<(String, String, String, bool)> {
        let r = self.call(
            Class::Owner,
            false,
            "verify",
            obj(vec![("module", s("apps"))]),
        );
        r.envelope
            .checks
            .iter()
            .map(|l| (l.check.clone(), l.want.clone(), l.got.clone(), l.ok))
            .collect()
    }

    /// Nothing an install makes is left, and the vendor's scripts never ran.
    fn assert_nothing_left(&self) {
        let comps = self.root.join("BoldOS/components");
        let left: Vec<String> = std::fs::read_dir(&comps)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.is_empty(), "left in components: {left:?}");
        assert_eq!(
            std::fs::read_dir(self.root.join("staging"))
                .unwrap()
                .count(),
            0
        );
        for p in [
            "receipts/component-mes.json",
            "receipts/app-mes.json",
            "registry/registry.d/app-mes.json",
            "data/apps/mes",
        ] {
            assert!(!self.state().join(p).exists(), "{p} is left");
        }
        assert!(!self.read("config/desired.json").contains("mes"));
        assert!(!self.root.join("postinstall-ran").exists());
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(srv) = self.server.take() {
            srv.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn failed_check(r: &Response) -> String {
    r.envelope
        .data
        .as_ref()
        .and_then(|d| d.str_of("failed"))
        .unwrap_or_default()
}

#[test]
fn a_good_package_installs_with_its_manifest_rows_and_requests() {
    let rig = Rig::new();
    let r = rig.install();
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    // The pkg was checked and expanded, never installed: no `installer`, and its postinstall did not run.
    let log = std::fs::read_to_string(rig.root.join("pkgutil.log")).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        ["--check-signature", "--expand-full"]
    );
    assert!(!rig.root.join("postinstall-ran").exists());
    // The fragment: `${package}` is the placed payload, every row has a priority, the package's or a lower one.
    let comp = rig.root.join("BoldOS/components/mes/1734");
    let frag = json::parse(&rig.read("registry/registry.d/app-mes.json")).unwrap();
    let rows = frag.field("rows").and_then(Value::as_arr).unwrap().clone();
    let hub = &rows[0];
    let run: Vec<String> = hub
        .field("run")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    // A package's native row starts in its profile too (this test catalogue turns none off).
    assert_eq!(run[0], bold_proto::sandbox::SANDBOX_EXEC);
    let run0 = bold_proto::sandbox::program(&run)[0].clone();
    assert_eq!(run0, format!("{}/Payload/bin/hub", comp.display()));
    assert!(Path::new(&run0).is_file(), "the placed payload holds it");
    assert_eq!(hub.str_of("priority").as_deref(), Some("critical"));
    assert_eq!(rows[1].str_of("priority").as_deref(), Some("background"));
    let env = hub.field("env").unwrap();
    assert_eq!(
        env.str_of("MES_STATE_DIR"),
        Some(format!(
            "{}/state",
            rig.state().join("data/apps/mes").display()
        ))
    );
    assert!(!rig.read("registry/registry.d/app-mes.json").contains("${"));
    assert!(rig
        .read("registry/registry.json")
        .contains("\"priority\":\"critical\""));
    assert!(rig.state().join("data/apps/mes/state").is_dir());
    // The receipt.
    let rc = json::parse(&rig.read("receipts/app-mes.json")).unwrap();
    let pk = rc.field("package").unwrap();
    assert_eq!(
        (
            pk.str_of("version").as_deref(),
            pk.str_of("priority").as_deref(),
            pk.str_of("payload").as_deref()
        ),
        (Some("1734"), Some("critical"), Some("Payload"))
    );
    assert_eq!(
        json::to_string(rc.field("rows").unwrap()),
        r#"["mes-hub","mes-cell"]"#
    );
    assert_eq!(rc.field("vm_reserve").and_then(Value::as_i64), Some(1));
    assert_eq!(
        json::to_string(rc.field("settings").unwrap()),
        r#"[{"key":"power.sleep","want":"never","why":"the hub answers messages at night","module":"power"}]"#
    );
    assert_eq!(
        json::to_string(rc.field("tcc").unwrap()),
        r#"[{"service":"full-disk-access","row":"mes-hub","why":"reads the Messages database"}]"#
    );
    let cr = json::parse(&rig.read("receipts/component-mes.json")).unwrap();
    assert_eq!(cr.str_of("pkg_id").as_deref(), Some("com.startmes.box"));
    // The answer names the next steps for the requests.
    let next = r.envelope.next.join("\n");
    assert!(
        next.contains("boldos setup") && next.contains("allow full-disk-access for mes-hub"),
        "{next}"
    );
    let sup = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    assert!(
        sup.contains("start mes-hub") && sup.contains("start mes-cell"),
        "{sup}"
    );
    // Verify: the rows come from the receipt (the catalogue has none for a package app), then the requests.
    let v = rig.verify_apps();
    let want: Vec<(String, String, String, bool)> = [
        ("component.mes", "1734", "1734", true),
        ("team_id.mes", TEAM, TEAM, true),
        ("row.mes-hub", "running", "running", true),
        ("row.mes-cell", "running", "running", true),
        ("sandbox.mes-hub", "profile", "profile", true),
        ("sandbox.mes-cell", "profile", "profile", true),
        ("mes.setting.power.sleep", "never", "asked", true),
        ("mes.tcc.full-disk-access", "info", "ask_user", true),
    ]
    .iter()
    .map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), *d))
    .collect();
    assert_eq!(v, want);
    // A second install changes nothing and reads the installed pin again.
    let again = rig.install();
    assert_eq!(again.exit, ExitCode::Ok);
    assert!(!again.envelope.changed);

    // Stop and remove act on the receipt's rows.
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.owner("app.stop");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let sup = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    assert!(
        sup.contains("stop mes-hub") && sup.contains("stop mes-cell"),
        "{sup}"
    );
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("mes")), ("purge", b(false))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let sup = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    assert!(
        sup.contains("stop mes-hub") && sup.contains("stop mes-cell"),
        "{sup}"
    );
    assert!(!rig.root.join("BoldOS/components/mes").exists());
    assert!(!rig.state().join("receipts/app-mes.json").exists());
    assert!(!rig.read("registry/registry.json").contains("mes-hub"));
}

/// m6, 2026-12-18: an update whose catalogue pinned a newer component for an installed app rolled back ("verify
/// apps.component.mes: want 1.0-410-session got 1.0-410; apps.team_id.mes: got missing"). The component lines read
/// the installed version; the newer pin is an info line that never fails the update's health.
#[test]
fn a_newer_pin_keeps_the_installed_lines_green_and_update_health_passes() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    // The release now pins 1735; 1734 is what is installed.
    rig.pin_version("1735", "Payload/bin/hub");
    let v = rig.verify_apps();
    for want in [
        ("component.mes", "1734", "1734", true),
        ("team_id.mes", TEAM, TEAM, true),
        ("mes.upgrade", "info", "1735", false),
    ] {
        let want = (
            want.0.to_string(),
            want.1.to_string(),
            want.2.to_string(),
            want.3,
        );
        assert!(v.contains(&want), "{want:?} not in {v:?}");
    }
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    let health = bold_helperd::host::verify_all(&ctx);
    let red: Vec<_> = health
        .iter()
        .filter(|l| l.module == "apps" && l.failed())
        .collect();
    assert!(red.is_empty(), "update health would roll back: {red:?}");
    let up = health.iter().find(|l| l.check == "mes.upgrade").unwrap();
    assert!(
        up.detail.contains("boldos app upgrade mes"),
        "{}",
        up.detail
    );
    // Negative control: the same pin with the installed component broken is red, in verify and in health.
    let dir = rig.root.join("BoldOS/components/mes/1734");
    std::fs::rename(&dir, rig.root.join("saved-1734")).unwrap();
    let health = bold_helperd::host::verify_all(&ctx);
    for check in ["component.mes", "team_id.mes"] {
        assert!(
            health.iter().any(|l| l.check == check && l.failed()),
            "{check} must be red: {health:?}"
        );
    }
    std::fs::rename(rig.root.join("saved-1734"), &dir).unwrap();
    // With the pin back at the installed version there is no upgrade line.
    rig.pin_version("1734", "Payload/bin/hub");
    assert!(!rig.verify_apps().iter().any(|l| l.0 == "mes.upgrade"));
}

#[test]
fn a_product_archive_installs_from_its_one_payload_and_two_payloads_are_refused() {
    let rig = Rig::new();
    // Two component pkgs, each with a manifest: which one is the app is not clear, so it is refused.
    rig.flat_tree("mes.pkg/Payload", "com.startmes.box", MANIFEST);
    rig.component_pkg("other.pkg/Payload", "com.startmes.box", MANIFEST);
    rig.pin("mes.pkg/Payload/bin/hub");
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "payload");
    assert!(
        r.envelope.error.clone().unwrap().contains("2 Payload dirs"),
        "{:?}",
        r.envelope.error
    );
    rig.assert_nothing_left();
    // A flat Payload next to a component pkg's: two as well.
    rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
    rig.component_pkg("mes.pkg/Payload", "com.startmes.box", MANIFEST);
    assert_eq!(failed_check(&rig.install()), "payload");
    rig.assert_nothing_left();
    // No manifest anywhere: refused.
    rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
    std::fs::remove_file(rig.root.join("pkgtree/Payload/boldos.json")).unwrap();
    rig.pin("Payload/bin/hub");
    assert_eq!(failed_check(&rig.install()), "payload");
    rig.assert_nothing_left();
    // Negative control: one product-archive payload installs, and `${package}` is that dir.
    rig.flat_tree("mes.pkg/Payload", "com.startmes.box", MANIFEST);
    rig.pin("mes.pkg/Payload/bin/hub");
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig
        .read("registry/registry.d/app-mes.json")
        .contains("/mes/1734/mes.pkg/Payload/bin/hub"));
}

/// The supervisor's answer counts when a child of the client still holds its output: the start took place.
#[test]
fn an_install_reads_the_answer_of_a_client_whose_child_holds_the_pipe() {
    let rig = Rig::new();
    let sup = rig.root.join("fake-sup");
    let text = std::fs::read_to_string(&sup).unwrap();
    let held = text.replace("  start|stop) for", "  start|stop) sleep 4 & for");
    assert_ne!(held, text);
    std::fs::write(&sup, held).unwrap();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

#[test]
fn a_manifest_outside_the_grant_is_refused_with_every_problem_and_nothing_stays() {
    let rig = Rig::new();
    let bad = MANIFEST
        .replace(
            r#""key":"power.sleep","want":"never""#,
            r#""key":"firewall.on","want":"off","x":1"#,
        )
        .replace(r#""macos":1,"reserve":1"#, r#""macos":2,"reserve":2"#);
    rig.flat_tree("Payload", "com.startmes.box", &bad);
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "manifest");
    let problems = json::to_string(
        r.envelope
            .data
            .as_ref()
            .and_then(|d| d.field("problems"))
            .unwrap(),
    );
    assert!(
        problems.contains("reserve 2 is above the grant")
            && problems.contains("unknown key 'x'")
            && problems.contains("firewall.on is not in the grant"),
        "{problems}"
    );
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .str_of("outcome")
            .as_deref(),
        Some("restored")
    );
    rig.assert_nothing_left();
    // A row priority the grant does not give (control) is refused the same way.
    rig.flat_tree(
        "Payload",
        "com.startmes.box",
        &MANIFEST.replace(r#""priority":"critical""#, r#""priority":"control""#),
    );
    assert_eq!(failed_check(&rig.install()), "manifest");
    rig.assert_nothing_left();
    // Negative control: the good manifest installs.
    rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
    assert_eq!(rig.install().exit, ExitCode::Ok);
}

#[test]
fn a_wrong_pkg_id_a_wrong_team_and_a_bad_signature_are_refused() {
    let rig = Rig::new();
    rig.flat_tree("Payload", "com.evil.box", MANIFEST);
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "pkg_id");
    assert!(r.envelope.error.unwrap().contains("com.evil.box"));
    rig.assert_nothing_left();

    rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
    std::fs::write(rig.root.join("pkgsig"), sig("ZZZZZ99999")).unwrap();
    std::fs::write(rig.root.join("pkgutil.log"), "").unwrap();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::RefusedByPolicy);
    assert_eq!(failed_check(&r), "team_id");
    assert!(r.envelope.error.unwrap().contains("ZZZZZ99999"));
    // The signature is checked before the pkg is expanded.
    let log = std::fs::read_to_string(rig.root.join("pkgutil.log")).unwrap();
    assert!(!log.contains("--expand-full"), "{log}");
    rig.assert_nothing_left();

    std::fs::write(rig.root.join("pkgsig"), sig(TEAM)).unwrap();
    std::fs::write(rig.root.join("pkgsig.exit"), "1").unwrap();
    assert_eq!(failed_check(&rig.install()), "signature");
    rig.assert_nothing_left();
    // An installer certificate that is not a Developer ID one.
    std::fs::write(rig.root.join("pkgsig.exit"), "0").unwrap();
    std::fs::write(
        rig.root.join("pkgsig"),
        sig(TEAM).replace("Developer ID Installer", "Apple Development"),
    )
    .unwrap();
    assert_eq!(failed_check(&rig.install()), "signature");
    rig.assert_nothing_left();
    // Negative control: the pinned team and the catalogue's pkg_id install.
    std::fs::write(rig.root.join("pkgsig"), sig(TEAM)).unwrap();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

#[test]
fn needs_above_the_mac_are_a_state_conflict_and_place_nothing() {
    let rig = Rig::new();
    rig.room(8, 500);
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "memory");
    assert!(r.envelope.error.unwrap().contains("memory_gb 12"));
    rig.assert_nothing_left();
    rig.room(64, 20);
    let r = rig.install();
    assert_eq!(failed_check(&r), "needs");
    assert!(r.envelope.error.unwrap().contains("disk_gb 80"));
    rig.assert_nothing_left();
    // A reading that fails cannot show the need fits.
    std::fs::write(rig.state().join("test-room.json"), "{}").unwrap();
    assert_eq!(failed_check(&rig.install()), "needs");
    rig.assert_nothing_left();
    // Negative control: exactly enough is enough.
    rig.room(12, 80);
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

// ── the install needs: backup_exclude, secrets, vms.net ──────────────────────────────────────────

const NEEDS_APP: &str = r#"{"format":1,"id":"mes","name":"Mes","summary":"Your messages on your own Mac",
  "tier":"verified","component":"mes","bundled":null,"data":["state","cell"],"ports":[8495],
  "package":{"pkg_id":"com.startmes.box","grant":{"priority":"critical","vm_slots":2,"vm_reserve":1,
    "settings":["power.sleep","updates.auto-install-macos"],"tcc":["full-disk-access"],"timers":false,
    "backup_exclude":true,"secrets":["licence"],"vm_net":true}}}"#;

/// MANIFEST with the three needs.
fn needs_manifest() -> String {
    let m = MANIFEST
        .replace(
            r#""vms":{"macos":1,"reserve":1}"#,
            r#""vms":{"macos":1,"reserve":1,"net":{"isolate":true,"host_ports":[8495]}}"#,
        )
        .replace(
            r#""session":"none"}"#,
            r#""session":"none","backup_exclude":["cell"],"secrets":[{"name":"licence","why":"the Mes licence key"}]}"#,
        );
    assert!(m.contains("host_ports") && m.contains("backup_exclude"));
    m
}

const LICENCE: &str = "mes-lic-Q7vK2mXp9LrT4wZs8NcY3hBf6JdG1uEa5RkW";
const LICENCE2: &str = "mes-lic-Zr8Hq2Lw5Nx9Pc3Vt7Kb1Md6Fj4Gs0Ye2UoTa";

impl Rig {
    fn with_needs() -> Rig {
        let rig = Rig::new();
        rig.catalog(NEEDS_APP);
        rig.flat_tree("Payload", "com.startmes.box", &needs_manifest());
        rig
    }

    fn secret(&self, verb: &str, value: &str) -> Response {
        self.call(
            Class::Owner,
            true,
            verb,
            obj(vec![("secret", s("mes-licence")), ("value", s(value))]),
        )
    }

    fn data(&self) -> PathBuf {
        self.state().join("data/apps/mes")
    }

    fn lines_of(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.join(name))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The files under `<state>` that hold `needle`, outside the vault's records and the delivered secret.
    fn leaks(&self, needle: &str) -> Vec<PathBuf> {
        let skip = [self.state().join("vault"), self.data().join("secrets")];
        let mut hits = Vec::new();
        let mut todo = vec![self.state()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if skip.iter().any(|x| p.starts_with(x)) {
                    continue;
                }
                if p.is_dir() {
                    todo.push(p);
                } else if std::fs::read(&p)
                    .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
                {
                    hits.push(p);
                }
            }
        }
        hits
    }

    fn line(&self, check: &str) -> (String, String, bool) {
        self.verify_apps()
            .into_iter()
            .find(|l| l.0 == check)
            .map(|l| (l.1, l.2, l.3))
            .unwrap_or_else(|| panic!("no line {check}"))
    }
}

#[test]
fn the_three_needs_are_done_verified_redelivered_and_taken_back() {
    let rig = Rig::with_needs();
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    let r = rig.install();
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let cell = rig.data().join("cell");
    let cell_s = cell.display().to_string();
    // Time Machine and Spotlight exclude the data dir, and Spotlight's entry has a receipt the uninstall finds.
    assert!(rig.lines_of("tm-excluded").contains(&cell_s));
    assert!(!rig
        .lines_of("tm-excluded")
        .contains(&rig.data().join("state").display().to_string()));
    assert_eq!(rig.lines_of("spot.list"), vec![cell_s.clone()]);
    let spot = json::parse(&rig.read("receipts/spotlight-app-mes-cell.json")).unwrap();
    assert_eq!(spot.str_of("path"), Some(cell_s.clone()));
    // The secret: the value, 0600, the service user's (test mode: ours), in a 0700 dir.
    let file = rig.data().join("secrets/licence");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), LICENCE);
    let me = std::fs::metadata(rig.state()).unwrap().uid();
    let fm = std::fs::symlink_metadata(&file).unwrap();
    assert_eq!((fm.mode() & 0o7777, fm.uid()), (0o600, me));
    let dm = std::fs::metadata(rig.data().join("secrets")).unwrap();
    assert_eq!(dm.mode() & 0o7777, 0o700);
    // The receipt: the fingerprint, never the value; the guest network.
    let rc = json::parse(&rig.read("receipts/app-mes.json")).unwrap();
    let sec = &rc.field("secrets").and_then(Value::as_arr).unwrap()[0];
    assert_eq!(sec.str_of("vault").as_deref(), Some("mes-licence"));
    let fp = sec.str_of("fingerprint").unwrap();
    assert!(
        fp.len() == 8 && fp.bytes().all(|c| c.is_ascii_hexdigit()),
        "{fp}"
    );
    assert_eq!(
        json::to_string(rc.field("vm_net").unwrap()),
        r#"{"isolate":true,"host_ports":[8495],"anchor":"com.apple/250.co.boldos.vmnet"}"#
    );
    // The anchor: the rendered text, loaded into BoldOS's anchor, pf enabled with a token BoldOS keeps.
    let want = bold_proto::vmnet::render(
        &bold_proto::vmnet::DEFAULT_NET,
        &[("mes".to_string(), vec![8495])],
    );
    assert_eq!(rig.read("pf/vm-net.conf"), want);
    assert_eq!(
        std::fs::read_to_string(rig.root.join("pf-loaded")).unwrap(),
        want
    );
    let pflog = rig.lines_of("pfctl.log");
    assert!(pflog.contains(&"-E".to_string()), "{pflog:?}");
    assert!(
        pflog
            .iter()
            .any(|l| l.starts_with("-a com.apple/250.co.boldos.vmnet -f ")),
        "{pflog:?}"
    );
    assert_eq!(rig.read("pf/enable-token").trim(), "4242");
    // Verify: one line each, green.
    let lines = rig.verify_apps();
    for (check, want) in [
        ("mes.backup_exclude.cell", "excluded"),
        ("mes.secret.licence", "match"),
        ("mes.vm_net", "loaded"),
    ] {
        assert!(
            lines.contains(&(check.to_string(), want.to_string(), want.to_string(), true)),
            "{check}: {lines:?}"
        );
    }
    // The value is in no record, no answer and no audit line.
    assert_eq!(rig.leaks(LICENCE), Vec::<PathBuf>::new());
    assert!(!json::to_string(&r.to_json()).contains(LICENCE));

    // Each line can go red (negative controls).
    std::fs::write(rig.root.join("tm-excluded"), "").unwrap();
    assert_eq!(rig.line("mes.backup_exclude.cell").1, "included");
    std::fs::write(rig.root.join("tm-excluded"), format!("{cell_s}\n")).unwrap();
    std::fs::write(&file, "something-else").unwrap();
    let (_, got, ok) = rig.line("mes.secret.licence");
    assert_eq!((got.as_str(), ok), ("differ", false));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(rig.line("mes.secret.licence").1, "unsafe");
    std::fs::rename(rig.root.join("pf-loaded"), rig.root.join("pf-saved")).unwrap();
    assert_eq!(rig.line("mes.vm_net").1, "missing");
    std::fs::rename(rig.root.join("pf-saved"), rig.root.join("pf-loaded")).unwrap();
    std::fs::remove_file(rig.root.join("pf-on")).unwrap();
    assert_eq!(rig.line("mes.vm_net").1, "pf_disabled");
    std::fs::write(rig.root.join("pf-on"), "").unwrap();
    assert!(rig.line("mes.vm_net").2);

    // app start delivers the vault's value again (and fixes the mode: a new file replaces the old one).
    let r = rig.owner("app.start");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), LICENCE);
    assert_eq!(
        rig.line("mes.secret.licence"),
        ("match".into(), "match".into(), true)
    );
    // A rotate of the vault secret reaches the app's file at once.
    assert_eq!(rig.secret("secret.rotate", LICENCE2).exit, ExitCode::Ok);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), LICENCE2);
    assert!(rig.line("mes.secret.licence").2);
    // A delivery that fails (a dir is where its temp file goes) leaves the app's old file whole. The vault keeps the new
    // value, verify says so, and the next start delivers it.
    let block = file.with_file_name(format!(".licence.tmp-{}", std::process::id()));
    std::fs::create_dir(&block).unwrap();
    assert_eq!(rig.secret("secret.rotate", LICENCE).exit, ExitCode::Ok);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), LICENCE2);
    let (_, got, ok) = rig.line("mes.secret.licence");
    assert_eq!((got.as_str(), ok), ("differ", false));
    std::fs::remove_dir(&block).unwrap();
    assert_eq!(rig.owner("app.start").exit, ExitCode::Ok);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), LICENCE);
    assert_eq!(rig.secret("secret.rotate", LICENCE2).exit, ExitCode::Ok);
    assert_eq!(rig.leaks(LICENCE2), Vec::<PathBuf>::new());

    // Remove takes everything back: the exclusions, the receipt, the secret file, the anchor and pf's token.
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("mes")), ("purge", b(false))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.lines_of("tm-excluded").contains(&cell_s));
    assert!(rig.lines_of("spot.list").is_empty());
    assert!(!rig
        .state()
        .join("receipts/spotlight-app-mes-cell.json")
        .exists());
    assert!(!file.exists());
    assert!(cell.is_dir(), "the data stays without --purge");
    assert!(!rig.root.join("pf-loaded").exists());
    assert!(!rig.state().join("pf/vm-net.conf").exists());
    assert!(rig.lines_of("pfctl.log").contains(&"-X 4242".to_string()));
    // The vault keeps its secret.
    assert!(rig.state().join("vault/mes-licence.json").exists());
}

#[test]
fn a_secret_the_vault_lacks_is_exit_3_and_nothing_is_placed() {
    let rig = Rig::with_needs();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "secrets");
    let ask = r.envelope.ask_user.clone().expect("ask_user");
    assert_eq!(ask.run, "boldos secret add mes-licence");
    assert_eq!(ask.at.name(), "own_terminal");
    assert_eq!(
        ask.why,
        "mes needs the secret mes-licence in the BoldOS vault before it installs; add it, then run boldos app install mes again"
    );
    assert_eq!(r.envelope.next, ["boldos app install mes"]);
    assert!(
        json::to_string(r.envelope.data.as_ref().unwrap()).contains(r#""missing":["mes-licence"]"#)
    );
    rig.assert_nothing_left();
    // Nothing was excluded, delivered or loaded.
    for log in ["tmutil.log", "pfctl.log", "spot.list"] {
        assert!(
            rig.lines_of(log).is_empty(),
            "{log}: {:?}",
            rig.lines_of(log)
        );
    }
    // Negative control: with the secret in the vault the same install goes through.
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

#[test]
fn a_failed_need_rolls_the_others_back() {
    let rig = Rig::with_needs();
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    // pf refuses the anchor: the exclusions and the secret are taken back.
    std::fs::write(rig.root.join("pf.fail"), "").unwrap();
    let r = rig.install();
    assert_eq!(failed_check(&r), "vm_net", "{:?}", r.envelope.error);
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .str_of("outcome")
            .as_deref(),
        Some("restored")
    );
    rig.assert_nothing_left();
    let cell = rig.data().join("cell").display().to_string();
    assert!(!rig.lines_of("tm-excluded").contains(&cell));
    assert!(rig.lines_of("spot.list").is_empty());
    assert!(!rig
        .state()
        .join("receipts/spotlight-app-mes-cell.json")
        .exists());
    assert!(!rig.state().join("pf/vm-net.conf").exists());
    std::fs::remove_file(rig.root.join("pf.fail")).unwrap();
    // Time Machine refuses: nothing goes on to the secret.
    std::fs::write(rig.root.join("tm.fail"), "").unwrap();
    let r = rig.install();
    assert_eq!(failed_check(&r), "backup_exclude", "{:?}", r.envelope.error);
    rig.assert_nothing_left();
    std::fs::remove_file(rig.root.join("tm.fail")).unwrap();
    // Negative control: with both working it installs.
    assert_eq!(rig.install().exit, ExitCode::Ok);
}

#[test]
fn a_link_in_the_data_dir_is_never_followed() {
    let rig = Rig::with_needs();
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    // A service put a link where the secrets dir goes: root must not write through it.
    let outside = rig.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(rig.data()).unwrap();
    std::os::unix::fs::symlink(&outside, rig.data().join("secrets")).unwrap();
    let r = rig.install();
    assert_eq!(failed_check(&r), "secrets", "{:?}", r.envelope.error);
    assert!(r
        .envelope
        .error
        .clone()
        .unwrap()
        .contains("a link is refused"));
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert!(!rig.state().join("receipts/app-mes.json").exists());
    // A link in place of an excluded data dir is refused before tmutil sees it.
    std::fs::remove_file(rig.data().join("secrets")).unwrap();
    std::os::unix::fs::symlink(&outside, rig.data().join("cell")).unwrap();
    let r = rig.install();
    assert_eq!(failed_check(&r), "backup_exclude", "{:?}", r.envelope.error);
    let log = rig.lines_of("tmutil.log");
    assert!(!rig
        .lines_of("tm-excluded")
        .iter()
        .any(|l| l.ends_with("/cell")));
    assert_eq!(
        log.iter()
            .filter(|l| l.starts_with("addexclusion") && l.ends_with("/cell"))
            .count(),
        1,
        "only the first install's, taken back by its undo: {log:?}"
    );
    // Negative control: the real dirs install.
    std::fs::remove_file(rig.data().join("cell")).unwrap();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

/// The rendered anchor parses with this Mac's own pfctl (`-n`: parse only, nothing is loaded; no root needed), and
/// pfctl's own print of it passes the verify check. Skipped where there is no `/sbin/pfctl`.
#[test]
fn the_anchor_parses_with_the_real_pfctl() {
    use bold_proto::vmnet;
    let pfctl = Path::new("/sbin/pfctl");
    if !pfctl.exists() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("bhpf{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("anchor.conf");
    let check = |text: &str| {
        std::fs::write(&f, text).unwrap();
        std::process::Command::new(pfctl)
            .args(["-a", vmnet::ANCHOR, "-nvf"])
            .arg(&f)
            .output()
            .unwrap()
    };
    let o = check(&vmnet::render(
        &vmnet::DEFAULT_NET,
        &[("mes".into(), vec![8495])],
    ));
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(vmnet::loaded_ok(&out, &vmnet::DEFAULT_NET, &[8495]), Ok(()));
    // Negative control: a broken rule is refused by the same pfctl.
    let o = check("pass in quick inet proto tcp from 192.168.64.0/24 to port = nope\n");
    assert!(!o.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

// ── the session row: needs.session aqua ────────────────────────────────────────────────────────

const SESSION_APP: &str = r#"{"format":1,"id":"mes","name":"Mes","summary":"Your messages on your own Mac",
  "tier":"verified","component":"mes","bundled":null,"data":["state","cell"],"ports":[8495],
  "package":{"pkg_id":"com.startmes.box","grant":{"priority":"critical","vm_slots":2,"vm_reserve":1,
    "settings":["power.sleep","updates.auto-install-macos"],"tcc":["full-disk-access"],"timers":false,
    "backup_exclude":true,"session":true}}}"#;

/// MANIFEST with `mes-cell` as the session row (the Mes shape: `${bin}/boldos vm run --app mes -- ...`), `cell` as
/// its session data and kept out of Time Machine.
fn session_manifest() -> String {
    let m = MANIFEST
        .replace(
            r#"{"id":"mes-cell","kind":"server","managed":"sup","expect":"up","priority":"background",
     "run":["${package}/bin/hub","--cell"]}"#,
            r#"{"id":"mes-cell","kind":"server","managed":"session","expect":"up","stopGraceS":30,"cwd":"${data}/cell",
     "run":["${bin}/boldos","vm","run","--app","mes","--","${package}/bin/hub","--cell"],
     "env":{"TART_HOME":"${data}/cell/tart"}}"#,
        )
        .replace(
            r#""session":"none"}"#,
            r#""session":"aqua","session_data":["cell"],"backup_exclude":["cell"]}"#,
        );
    assert!(m.contains(r#""managed":"session""#) && m.contains("session_data"));
    m
}

const ACE_SHOWN: &str = "list,add_file,search,add_subdirectory,readattr,writeattr,readextattr,writeextattr,readsecurity,file_inherit,directory_inherit";

fn whoami() -> String {
    let o = std::process::Command::new("/usr/bin/id")
        .arg("-un")
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn loginwindow(user: Option<&str>) -> String {
    let key = user.map_or(String::new(), |u| {
        format!("<key>autoLoginUser</key><string>{u}</string>")
    });
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>{key}<key>lastUserName</key><string>x</string></dict></plist>
"#
    )
}

impl Rig {
    fn session() -> Rig {
        let rig = Rig::build(true);
        rig.catalog(SESSION_APP);
        rig.flat_tree("Payload", "com.startmes.box", &session_manifest());
        std::fs::write(rig.root.join("kids"), "mes-hub").unwrap();
        let r = rig.root.display().to_string();
        // launchctl: the agent's state is <root>/agent (none: not loaded, exit 113). bootstrap and kickstart run it,
        // bootout takes it out. With <root>/no-session the owner has no gui domain (exit 112).
        script(
            &rig.root.join("fake-launchctl"),
            &format!("echo \"$*\" >> '{r}/launchctl.log'\nf='{r}/agent'\nst=\"$(cat \"$f\" 2>/dev/null || echo none)\"\ncase \"$1\" in\n  bootstrap|kickstart) [ -e '{r}/agent.fails' ] || echo running > \"$f\";;\n  bootout) echo none > \"$f\";;\n  print) [ -e '{r}/no-session' ] && exit 112; [ \"$st\" = none ] && exit 113; echo \"state = $st\";;\nesac\nexit 0\n"),
        );
        // chmod +a <entry> /dev/fd/0: fd 0 is the open dir or file; its inode goes to <root>/acl-set (what holds the
        // entry). chmod -N /dev/fd/0 takes it out.
        script(
            &rig.root.join("fake-chmod"),
            &format!("echo \"$*\" >> '{r}/chmod.log'\n[ -e '{r}/chmod.fail' ] && exit 1\nf='{r}/acl-set'; touch \"$f\"\ncase \"$1\" in\n  +a) [ \"$3\" = /dev/fd/0 ] && [ -e /dev/fd/0 ] || exit 2; stat -f %i /dev/fd/0 >> \"$f\";;\n  -N) [ \"$2\" = /dev/fd/0 ] || exit 2; i=\"$(stat -f %i /dev/fd/0)\"; grep -vx \"$i\" \"$f\" > \"$f.t\"; mv \"$f.t\" \"$f\";;\n  *) exit 2;;\nesac\n"),
        );
        // ls -led -- <path>: the entry when the path's inode is in <root>/acl-set.
        script(
            &rig.root.join("fake-ls"),
            &format!("p=\"$3\"\necho \"drwx------+ 2 me staff 64 Dec 18 11:34 $p\"\ngrep -qx \"$(stat -f %i \"$p\")\" '{r}/acl-set' 2>/dev/null && echo ' 0: user:_boldsvc allow {ACE_SHOWN}'\nexit 0\n"),
        );
        std::fs::write(
            rig.root.join("loginwindow.plist"),
            loginwindow(Some(&whoami())),
        )
        .unwrap();
        std::fs::write(rig.root.join("kcpassword"), "x").unwrap();
        rig
    }

    fn plist(&self) -> PathBuf {
        self.root.join("LaunchAgents/co.boldos.app.mes.plist")
    }

    fn svc(&self, verb: &str) -> Response {
        self.call(Class::Owner, false, verb, obj(vec![("row", s("mes-cell"))]))
    }

    fn logged_out(&self) {
        std::fs::write(self.root.join("no-session"), "").unwrap();
    }

    fn logged_in(&self) {
        std::fs::remove_file(self.root.join("no-session")).unwrap();
    }

    /// Fast user switching: another user (here root) has the console, and the owner's session goes on behind it.
    fn console_of_another(&self) {
        let c = self.root.join("console");
        std::fs::remove_file(&c).unwrap();
        std::os::unix::fs::symlink("/dev/null", &c).unwrap();
    }
}

#[test]
fn a_session_row_installs_as_the_owners_launch_agent_with_owner_owned_data() {
    let rig = Rig::session();
    let me = std::fs::metadata(&rig.root).unwrap().uid();
    let r = rig.install();
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    // The plist: the owner guard, the stopped marker, Aqua, the grace and the cwd, the row's resolved run and env.
    let plist = std::fs::read_to_string(rig.plist()).unwrap();
    let data = rig.state().join("data/apps/mes");
    for want in [
        format!("&quot;$(/usr/bin/id -u)&quot; = &quot;{me}&quot; ] || exit 0"),
        "mes.stopped".to_string(),
        "<key>LimitLoadToSessionType</key><string>Aqua</string>".to_string(),
        "<key>SuccessfulExit</key><false/>".to_string(),
        "<key>ExitTimeOut</key><integer>30</integer>".to_string(),
        format!(
            "<key>WorkingDirectory</key><string>{}/cell</string>",
            data.display()
        ),
        format!(
            "exec '{}/BoldOS/bin/boldos' 'vm' 'run' '--app' 'mes' '--' '{}/BoldOS/components/mes/1734/Payload/bin/hub' '--cell'",
            rig.root.display(),
            rig.root.display()
        ),
        format!(
            "<key>TART_HOME</key><string>{}/cell/tart</string>",
            data.display()
        ),
    ] {
        assert!(plist.contains(&want), "{want} not in {plist}");
    }
    // Bootstrapped into the owner's gui domain now (the owner is at the console).
    let lc = rig.lines_of("launchctl.log");
    assert!(
        lc.contains(&format!("bootstrap gui/{me} {}", rig.plist().display())),
        "{lc:?}"
    );
    // Not a supervisor row: not in the registry, never started through bold-sup.
    assert!(!rig
        .read("registry/registry.d/app-mes.json")
        .contains("mes-cell"));
    let sup = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    assert!(
        sup.contains("start mes-hub") && !sup.contains("mes-cell"),
        "{sup}"
    );
    // The session data: the owner's, 0700, with the entry for _boldsvc set on that very dir; Time Machine excludes it.
    let cell = data.join("cell");
    let m = std::fs::symlink_metadata(&cell).unwrap();
    assert!(m.is_dir());
    assert_eq!((m.uid(), m.mode() & 0o7777), (me, 0o700));
    assert_eq!(rig.lines_of("acl-set"), vec![m.ino().to_string()]);
    let chmod = rig.lines_of("chmod.log");
    assert_eq!(
        chmod,
        vec!["+a user:_boldsvc allow list,add_file,search,add_subdirectory,read,write,append,readattr,writeattr,readextattr,writeextattr,readsecurity,file_inherit,directory_inherit /dev/fd/0".to_string()]
    );
    assert!(rig
        .lines_of("tm-excluded")
        .contains(&cell.display().to_string()));
    // The other data dir stays _boldsvc's (test mode: ours) with the usual mode.
    assert_eq!(
        std::fs::metadata(data.join("state")).unwrap().mode() & 0o7777,
        0o750
    );
    // The receipt: rows are the supervisor's; the session row and its data apart.
    let rc = json::parse(&rig.read("receipts/app-mes.json")).unwrap();
    assert_eq!(json::to_string(rc.field("rows").unwrap()), r#"["mes-hub"]"#);
    let sr = rc.field("session_row").unwrap();
    assert_eq!(
        (
            sr.str_of("id").as_deref(),
            sr.str_of("label").as_deref(),
            sr.field("stop_grace_s").and_then(Value::as_i64)
        ),
        (Some("mes-cell"), Some("co.boldos.app.mes"), Some(30))
    );
    let sd = &rc.field("session_data").and_then(Value::as_arr).unwrap()[0];
    assert_eq!(sd.str_of("dir").as_deref(), Some("cell"));
    assert_eq!(
        sd.field("owner_uid").and_then(Value::as_i64),
        Some(me as i64)
    );
    // Verify: the row runs in the owner's session, the owner logs in automatically, the data is the owner's.
    let v = rig.verify_apps();
    for (check, want, got, ok) in [
        ("row.mes-hub", "running", "running", true),
        ("row.mes-cell", "running", "running", true),
        ("mes.session.autologin", "info", "owner", true),
        ("mes.session_data.cell", "owner", "owner", true),
        ("mes.backup_exclude.cell", "excluded", "excluded", true),
    ] {
        assert!(
            v.contains(&(check.into(), want.into(), got.into(), ok)),
            "{check}: {v:?}"
        );
    }
    let status = rig.call(Class::Owner, false, "app", obj(vec![("app", s("mes"))]));
    assert_eq!(
        status
            .envelope
            .data
            .unwrap()
            .str_of("session_row")
            .as_deref(),
        Some("running")
    );
}

#[test]
fn the_session_data_lines_go_red_and_app_start_sets_them_again() {
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let cell = rig.data().join("cell");
    // The entry is gone: red, and app start puts it back.
    std::fs::write(rig.root.join("acl-set"), "").unwrap();
    assert_eq!(rig.line("mes.session_data.cell").1, "no_acl");
    // A mode the owner widened: red.
    std::fs::set_permissions(&cell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, got, ok) = rig.line("mes.session_data.cell");
    assert_eq!((got.as_str(), ok), ("wrong", false));
    let r = rig.owner("app.start");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(
        rig.line("mes.session_data.cell"),
        ("owner".into(), "owner".into(), true)
    );
    assert_eq!(std::fs::metadata(&cell).unwrap().mode() & 0o7777, 0o700);
    // A link in its place is never followed, and is red.
    let outside = rig.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::rename(&cell, rig.root.join("cell-saved")).unwrap();
    std::os::unix::fs::symlink(&outside, &cell).unwrap();
    assert_eq!(rig.line("mes.session_data.cell").1, "unsafe");
    let r = rig.owner("app.start");
    assert_ne!(r.exit, ExitCode::Ok);
    assert!(
        r.envelope
            .error
            .clone()
            .unwrap_or_default()
            .contains("a link is refused"),
        "{:?}",
        r.envelope.error
    );
    assert_eq!(
        std::fs::metadata(&outside).unwrap().mode() & 0o7777,
        0o755,
        "the link's target is not touched"
    );
    let ino = std::fs::metadata(&outside).unwrap().ino().to_string();
    assert!(!rig.lines_of("acl-set").contains(&ino));
}

/// Running a package's row in the owner's session is its own permission: an agent's install of an app whose grant
/// allows it stops before any download with an approval that names it and the artifact. The person's approval (or
/// the person at a root terminal) is recorded in the receipt and shown by verify; a tier-1 upgrade keeps the record.
#[test]
fn an_install_with_a_session_grant_asks_its_own_permission() {
    let rig = Rig::session();
    let sha = sha256_hex(&rig.root.join("payload.pkg"));
    let r = rig.owner("app.install");
    assert_eq!(
        r.exit,
        ExitCode::NeedsHuman,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let why = r.envelope.ask_user.clone().unwrap().why;
    assert!(
        why.contains("login session") && why.contains("as the owner") && why.contains(&sha[..12]),
        "{why}"
    );
    assert_eq!(data_str(&r, "sha256"), sha);
    // Nothing was downloaded or placed.
    assert!(!rig.state().join("receipts/app-mes.json").exists());
    assert!(!rig.root.join("BoldOS/components/mes").exists());
    assert!(!rig.plist().exists());

    // Another artifact pinned before the approval is spent asks again.
    rig.approve(&r);
    std::fs::write(rig.root.join("payload.pkg"), "another build").unwrap();
    rig.pin_version("1734", "Payload/bin/hub");
    let sha2 = sha256_hex(&rig.root.join("payload.pkg"));
    let again = rig.owner("app.install");
    assert_eq!(
        again.exit,
        ExitCode::NeedsHuman,
        "{:?}",
        again.envelope.error
    );
    assert_ne!(data_str(&again, "approval"), data_str(&r, "approval"));
    assert_eq!(data_str(&again, "sha256"), sha2);
    assert!(!rig.state().join("receipts/app-mes.json").exists());

    // The approval of these bytes installs it, and the receipt and verify say who authorized the session row.
    rig.approve(&again);
    let ok = rig.owner("app.install");
    assert_eq!(
        ok.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        ok.envelope.error,
        ok.envelope.data
    );
    let auth = rig
        .receipt()
        .field("session_row")
        .and_then(|r| r.field("authorized"))
        .cloned()
        .unwrap();
    assert_eq!(auth.str_of("by").as_deref(), Some("person"), "{auth:?}");
    assert_eq!(auth.str_of("sha256").as_deref(), Some(sha2.as_str()));
    assert_eq!(auth.str_of("version").as_deref(), Some("1734"));
    let (_, got, ok_line) = rig.line("mes.session.owner");
    assert_eq!((got.as_str(), ok_line), ("authorized", true));

    // A tier-1 upgrade (the same asks) keeps the record.
    rig.next("1735", &session_manifest());
    let up = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        up.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        up.envelope.error,
        up.envelope.data
    );
    let kept = rig
        .receipt()
        .field("session_row")
        .and_then(|r| r.field("authorized"))
        .cloned();
    assert_eq!(kept, Some(auth));
}

#[test]
fn a_person_at_a_root_terminal_installs_a_session_app_at_once() {
    let rig = Rig::session();
    let r = rig.call(
        Class::Root,
        true,
        "app.install",
        obj(vec![("app", s("mes"))]),
    );
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let auth = rig
        .receipt()
        .field("session_row")
        .and_then(|r| r.field("authorized"))
        .cloned()
        .unwrap();
    assert_eq!(auth.str_of("by").as_deref(), Some("person"), "{auth:?}");
    // Negative control: an app whose grant has no session installs as tier 1 with no ask.
    let plain = Rig::new();
    assert_eq!(plain.install().exit, ExitCode::Ok);
    let r = plain.owner("app.remove");
    assert_eq!(r.exit, ExitCode::NeedsHuman);
    plain.approve(&r);
    assert_eq!(plain.owner("app.remove").exit, ExitCode::Ok);
    let r = plain.owner("app.install");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
}

#[test]
fn a_failed_session_data_step_rolls_back_and_a_grant_without_session_is_refused() {
    let rig = Rig::session();
    std::fs::write(rig.root.join("chmod.fail"), "").unwrap();
    let r = rig.install();
    assert_eq!(failed_check(&r), "session_data", "{:?}", r.envelope.error);
    rig.assert_nothing_left();
    assert!(!rig.plist().exists());
    std::fs::remove_file(rig.root.join("chmod.fail")).unwrap();
    // The grant without session: the manifest is refused before anything is placed.
    rig.catalog(&SESSION_APP.replace(r#","session":true"#, ""));
    let r = rig.install();
    assert_eq!(failed_check(&r), "manifest", "{:?}", r.envelope.error);
    assert!(json::to_string(r.envelope.data.as_ref().unwrap()).contains("the grant has no session"));
    rig.assert_nothing_left();
    // Negative control: with the grant it installs.
    rig.catalog(SESSION_APP);
    assert_eq!(rig.install().exit, ExitCode::Ok);
}

#[test]
fn svc_and_app_verbs_act_on_the_launch_agent_not_the_supervisor() {
    let rig = Rig::session();
    let me = std::fs::metadata(&rig.root).unwrap().uid();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let marker = rig.state().join("apps/mes.stopped");
    let target = format!("gui/{me}/co.boldos.app.mes");
    // svc stop: bootout (launchd gives it ExitTimeOut before the kill), then the marker.
    std::fs::write(rig.root.join("launchctl.log"), "").unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.svc("svc.stop");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig
        .lines_of("launchctl.log")
        .contains(&format!("bootout {target}")));
    assert!(marker.exists());
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .str_of("managed")
            .as_deref(),
        Some("session")
    );
    assert!(!std::fs::read_to_string(rig.root.join("sup.log"))
        .unwrap()
        .contains("mes-cell"));
    // Red in verify while the app wants it up (as a supervisor row stopped by svc stop).
    let (want, got, ok) = rig.line("row.mes-cell");
    assert_eq!(
        (want.as_str(), got.as_str(), ok),
        ("running", "stopped", false)
    );
    // svc start: the marker goes, bootstrap and kickstart.
    std::fs::write(rig.root.join("launchctl.log"), "").unwrap();
    let r = rig.svc("svc.start");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!marker.exists());
    let lc = rig.lines_of("launchctl.log");
    assert!(lc.contains(&format!("kickstart {target}")), "{lc:?}");
    assert!(rig.line("row.mes-cell").2);
    // svc restart: a bootout (with its grace), then a bootstrap; never `kickstart -k`.
    std::fs::write(rig.root.join("launchctl.log"), "").unwrap();
    let r = rig.svc("svc.restart");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let lc = rig.lines_of("launchctl.log");
    let bo = lc.iter().position(|l| l == &format!("bootout {target}"));
    let bs = lc
        .iter()
        .position(|l| l.starts_with(&format!("bootstrap gui/{me} ")));
    assert!(bo.is_some() && bs.is_some() && bo < bs, "{lc:?}");
    assert!(!lc.iter().any(|l| l.contains("-k")), "{lc:?}");
    // A start that launchd does not run is red (negative control for the green above).
    let _ = rig.svc("svc.stop");
    std::fs::write(rig.root.join("agent.fails"), "").unwrap();
    let r = rig.svc("svc.start");
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert_eq!(rig.line("row.mes-cell").1, "not_running");
    std::fs::remove_file(rig.root.join("agent.fails")).unwrap();

    // app stop: the supervisor's rows and the agent; green stopped. app start: both again.
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    std::fs::write(rig.root.join("launchctl.log"), "").unwrap();
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    let r = rig.owner("app.stop");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig
        .lines_of("launchctl.log")
        .contains(&format!("bootout {target}")));
    assert!(marker.exists());
    assert!(std::fs::read_to_string(rig.root.join("sup.log"))
        .unwrap()
        .contains("stop mes-hub"));
    assert_eq!(
        rig.line("row.mes-cell"),
        ("stopped".into(), "stopped".into(), true)
    );
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    let r = rig.owner("app.start");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!marker.exists());
    assert!(rig
        .lines_of("launchctl.log")
        .contains(&format!("kickstart {target}")));
    assert!(rig.line("row.mes-cell").2);
}

/// Waits up to 20 s for a file that a fake makes.
fn wait_for(p: &Path) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !p.exists() {
        assert!(std::time::Instant::now() < end, "no {}", p.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A rotate while an install runs, after the secret was delivered and before the receipt names it: the installed app has
/// the new value.
#[test]
fn a_rotate_during_an_install_reaches_the_app() {
    let rig = Rig::with_needs();
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    let r = rig.root.display();
    let (sup, inner) = (rig.root.join("fake-sup"), rig.root.join("fake-sup-inner"));
    std::fs::rename(&sup, &inner).unwrap();
    script(
        &sup,
        &format!("if [ \"$1\" = start ] && mkdir '{r}/starting' 2>/dev/null; then\n  i=0; while [ ! -e '{r}/go' ] && [ $i -lt 1000 ]; do sleep 0.01; i=$((i+1)); done\nfi\nexec '{}' \"$@\"\n", inner.display()),
    );
    std::thread::scope(|t| {
        let install = t.spawn(|| rig.owner("app.install"));
        wait_for(&rig.root.join("starting"));
        assert_eq!(rig.secret("secret.rotate", LICENCE2).exit, ExitCode::Ok);
        std::fs::write(rig.root.join("go"), "").unwrap();
        let r = install.join().unwrap();
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    });
    let file = rig.data().join("secrets/licence");
    assert_eq!(std::fs::read_to_string(file).unwrap(), LICENCE2);
    assert!(rig.line("mes.secret.licence").2);
}

/// After `app stop`, a start of the session row alone is judged by the row: it runs, so the answer is ok.
#[test]
fn a_session_row_starts_after_an_app_stop_and_the_answer_says_so() {
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    assert_eq!(rig.owner("app.stop").exit, ExitCode::Ok);
    for verb in ["svc.start", "svc.restart"] {
        let r = rig.svc(verb);
        assert_eq!(r.exit, ExitCode::Ok, "{verb}: {:?}", r.envelope.error);
        let l = &r.envelope.checks[0];
        assert_eq!(
            (l.want.as_str(), l.got.as_str(), l.ok),
            ("running", "running", true)
        );
    }
    // Negative control: launchd does not run it.
    assert_eq!(rig.owner("app.stop").exit, ExitCode::Ok);
    std::fs::write(rig.root.join("agent.fails"), "").unwrap();
    assert_eq!(rig.svc("svc.start").exit, ExitCode::VerifyFailed);
}

/// The session rig's launchctl, where the n-th call of `verb` makes <root>/<verb><n> and then waits for
/// <root>/go-<verb><n> before it acts.
fn hold_launchctl(rig: &Rig, verb: &str) {
    let r = rig.root.display();
    let real = rig.root.join("fake-launchctl");
    let inner = rig.root.join("fake-launchctl-inner");
    std::fs::rename(&real, &inner).unwrap();
    script(
        &real,
        &format!("if [ \"$1\" = {verb} ]; then\n  n=1; while ! mkdir '{r}/{verb}'$n 2>/dev/null; do n=$((n+1)); done\n  i=0; while [ ! -e '{r}/go-{verb}'$n ] && [ $i -lt 1000 ]; do sleep 0.01; i=$((i+1)); done\nfi\nexec '{}' \"$@\"\n", inner.display()),
    );
}

/// `app stop` during a restart of the session row wins: the restart does not load the agent again, whether the stop is
/// over when the old process is gone or still at work.
#[test]
fn an_app_stop_during_a_session_row_restart_keeps_the_row_down() {
    for stop_ends_first in [true, false] {
        let rig = Rig::session();
        assert_eq!(rig.install().exit, ExitCode::Ok);
        hold_launchctl(&rig, "bootout");
        let go = |n: u32| std::fs::write(rig.root.join(format!("go-bootout{n}")), "").unwrap();
        std::thread::scope(|t| {
            let restart = t.spawn(|| rig.svc("svc.restart"));
            wait_for(&rig.root.join("bootout1"));
            let stop = t.spawn(|| rig.owner("app.stop"));
            wait_for(&rig.root.join("bootout2"));
            let (restart, stop) = if stop_ends_first {
                go(2);
                let stop = stop.join().unwrap();
                go(1);
                (restart.join().unwrap(), stop)
            } else {
                go(1);
                let restart = restart.join().unwrap();
                go(2);
                (restart, stop.join().unwrap())
            };
            assert_eq!(stop.exit, ExitCode::Ok, "{:?}", stop.envelope.error);
            assert_eq!(restart.exit, ExitCode::StateConflict, "{restart:?}");
        });
        assert_eq!(
            rig.line("row.mes-cell"),
            ("stopped".into(), "stopped".into(), true)
        );
        assert!(rig.state().join("apps/mes.stopped").exists());
        // A restart after the stop is a person's new wish: it runs.
        go(3);
        let r = rig.svc("svc.restart");
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    }
}

/// A restart of the session row while `app stop` reads its verify lines, after it wrote its marker: the restart is
/// refused and the marker stays, so the row does not start at the next login.
#[test]
fn a_session_row_restart_during_an_app_stops_verify_keeps_the_stopped_marker() {
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let marker = rig.state().join("apps/mes.stopped");
    let r = rig.root.display();
    let (sup, inner) = (rig.root.join("fake-sup"), rig.root.join("fake-sup-inner"));
    std::fs::rename(&sup, &inner).unwrap();
    script(
        &sup,
        &format!("if [ \"$1\" = status ] && [ -e '{}' ] && mkdir '{r}/verifying' 2>/dev/null; then\n  i=0; while [ ! -e '{r}/go' ] && [ $i -lt 1000 ]; do sleep 0.01; i=$((i+1)); done\nfi\nexec '{}' \"$@\"\n", marker.display(), inner.display()),
    );
    std::thread::scope(|t| {
        let stop = t.spawn(|| rig.owner("app.stop"));
        wait_for(&rig.root.join("verifying"));
        let restart = rig.svc("svc.restart");
        std::fs::write(rig.root.join("go"), "").unwrap();
        let stop = stop.join().unwrap();
        assert_eq!(stop.exit, ExitCode::Ok, "{:?}", stop.envelope.error);
        assert_eq!(restart.exit, ExitCode::StateConflict, "{restart:?}");
    });
    assert!(marker.exists());
    assert_eq!(
        rig.line("row.mes-cell"),
        ("stopped".into(), "stopped".into(), true)
    );
    // A restart after the stop is over clears the marker and runs the row.
    let r = rig.svc("svc.restart");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!marker.exists());
}

/// `app stop` while a start of the session row loads the agent: the stop comes after it, and the row ends down.
#[test]
fn an_app_stop_during_a_session_row_start_comes_after_it() {
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    assert_eq!(rig.svc("svc.stop").exit, ExitCode::Ok);
    hold_launchctl(&rig, "kickstart");
    std::thread::scope(|t| {
        let start = t.spawn(|| rig.svc("svc.start"));
        wait_for(&rig.root.join("kickstart1"));
        let stop = t.spawn(|| rig.owner("app.stop"));
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(rig.root.join("go-kickstart1"), "").unwrap();
        start.join().unwrap();
        let stop = stop.join().unwrap();
        assert_eq!(stop.exit, ExitCode::Ok, "{:?}", stop.envelope.error);
    });
    assert_eq!(
        rig.line("row.mes-cell"),
        ("stopped".into(), "stopped".into(), true)
    );
}

#[test]
fn without_the_owner_logged_in_the_row_waits_green_and_autologin_says_why() {
    let rig = Rig::session();
    rig.logged_out();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    // No bootstrap: the agent loads at the owner's login.
    assert!(!rig
        .lines_of("launchctl.log")
        .iter()
        .any(|l| l.starts_with("bootstrap")));
    assert!(rig.plist().is_file());
    assert_eq!(
        rig.line("row.mes-cell"),
        ("running".into(), "needs_login".into(), true)
    );
    // Auto-login: the owner with /etc/kcpassword is green info; no kcpassword, or another user, is a warning (not red).
    assert_eq!(
        rig.line("mes.session.autologin"),
        ("info".into(), "owner".into(), true)
    );
    std::fs::remove_file(rig.root.join("kcpassword")).unwrap();
    assert_eq!(
        rig.line("mes.session.autologin"),
        ("info".into(), "no_kcpassword".into(), false)
    );
    std::fs::write(
        rig.root.join("loginwindow.plist"),
        loginwindow(Some("guest")),
    )
    .unwrap();
    assert_eq!(rig.line("mes.session.autologin").1, "other:guest");
    std::fs::write(rig.root.join("loginwindow.plist"), loginwindow(None)).unwrap();
    let r = rig.call(
        Class::Owner,
        false,
        "verify",
        obj(vec![("module", s("apps"))]),
    );
    let l = r
        .envelope
        .checks
        .iter()
        .find(|l| l.check == "mes.session.autologin")
        .unwrap()
        .clone();
    assert_eq!(l.got, "none");
    assert!(!l.failed(), "a warning, never red");
    assert!(l.detail.contains("Automatically log in as"), "{}", l.detail);
    // The owner logs in, launchd starts it: running.
    rig.logged_in();
    std::fs::write(rig.root.join("agent"), "running").unwrap();
    assert!(rig.line("row.mes-cell").2);
    // Logged in but launchd does not run it: red (negative control for needs_login).
    std::fs::write(rig.root.join("agent"), "none").unwrap();
    assert_eq!(rig.line("row.mes-cell").1, "not_running");
    // Another user has the console: the owner's session is still there, so a start starts it. Before 2026-12-24 this
    // answered `needs_login`, green, and nothing ran until the owner's next login.
    rig.console_of_another();
    assert_eq!(rig.line("row.mes-cell").1, "not_running");
    assert_eq!(rig.svc("svc.restart").exit, ExitCode::Ok);
    assert_eq!(rig.line("row.mes-cell").1, "running");
}

#[test]
fn remove_boots_the_agent_out_first_and_a_new_install_keeps_the_session_data() {
    let rig = Rig::session();
    let me = std::fs::metadata(&rig.root).unwrap().uid();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let cell = rig.data().join("cell");
    std::fs::write(cell.join("link.json"), "{}").unwrap();
    // An install over the installed app at its pin changes nothing.
    let again = rig.install();
    assert_eq!(
        again
            .envelope
            .data
            .as_ref()
            .unwrap()
            .str_of("state")
            .as_deref(),
        Some("already_installed")
    );
    assert!(!again.envelope.changed);
    // The agent still runs and cannot be booted out: the remove stops before anything is deleted.
    std::fs::write(rig.root.join("launchctl.log"), "").unwrap();
    script(
        &rig.root.join("fake-launchctl"),
        &format!(
            "echo \"$*\" >> '{}/launchctl.log'\ncase \"$1\" in bootout) exit 5;; print) echo 'state = running';; esac\nexit 0\n",
            rig.root.display()
        ),
    );
    let rm = |purge: bool| {
        rig.call(
            Class::Root,
            true,
            "app.remove",
            obj(vec![("app", s("mes")), ("purge", b(purge))]),
        )
    };
    let r = rm(false);
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    assert!(rig.plist().exists() && rig.state().join("receipts/app-mes.json").exists());
    // With launchd taking the bootout, the remove goes through: plist, marker and receipt go, the data stays.
    let r2 = rig.root.display().to_string();
    script(
        &rig.root.join("fake-launchctl"),
        &format!(
            "echo \"$*\" >> '{r2}/launchctl.log'\ncase \"$1\" in print) exit 113;; esac\nexit 0\n"
        ),
    );
    let r = rm(false);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig
        .lines_of("launchctl.log")
        .contains(&format!("bootout gui/{me}/co.boldos.app.mes")));
    assert!(!rig.plist().exists());
    assert!(!rig.state().join("apps/mes.stopped").exists());
    assert!(!rig.state().join("receipts/app-mes.json").exists());
    assert!(
        cell.join("link.json").is_file(),
        "the session data stays without --purge"
    );
    // Install again (remove, then install, is today's way to a new version): the kept dir is adopted again. The
    // agent runs once it is bootstrapped and is gone once it is booted out.
    script(
        &rig.root.join("fake-launchctl"),
        &format!("echo \"$*\" >> '{r2}/launchctl.log'\nf='{r2}/agent'\ncase \"$1\" in\n  bootstrap) echo running > \"$f\";;\n  bootout) rm -f \"$f\";;\n  print) [ -e \"$f\" ] || exit 113; echo 'state = running';;\nesac\nexit 0\n"),
    );
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(cell.join("link.json").is_file());
    assert!(rig.line("mes.session_data.cell").2);
    // A purge deletes the data (test mode runs as one uid; on a Mac the owner's dir stays and the answer says so).
    let r = rm(true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.data().exists());
}

// ── app.upgrade ──────────────────────────────────────────────────────────────────────────────────

/// A manifest at another package version.
fn at_version(m: &str, v: &str) -> String {
    let out = m.replace(r#""version":"1734""#, &format!(r#""version":"{v}""#));
    assert_ne!(out, m);
    out
}

impl Rig {
    /// The pkg the catalogue pins next: `manifest` at `version`, pinned at `version`.
    fn next(&self, version: &str, manifest: &str) {
        self.flat_tree(
            "Payload",
            "com.startmes.box",
            &at_version(manifest, version),
        );
        self.pin_version(version, "Payload/bin/hub");
    }

    fn upgrade_as(&self, class: Class, tty: bool) -> Response {
        self.call(class, tty, "app.upgrade", obj(vec![("app", s("mes"))]))
    }

    fn receipt(&self) -> Value {
        json::parse(&self.read("receipts/app-mes.json")).unwrap()
    }

    fn installed_at(&self) -> (String, String) {
        let rc = self.receipt();
        let cr = json::parse(&self.read("receipts/component-mes.json")).unwrap();
        (
            rc.field("package")
                .and_then(|p| p.str_of("version"))
                .unwrap_or_default(),
            cr.str_of("version").unwrap_or_default(),
        )
    }

    fn comp(&self, v: &str) -> PathBuf {
        self.root.join("BoldOS/components/mes").join(v)
    }

    fn approve(&self, r: &Response) {
        let id = r
            .envelope
            .data
            .as_ref()
            .and_then(|d| d.str_of("approval"))
            .unwrap_or_else(|| panic!("no approval: {:?} {:?}", r.envelope.error, r.envelope.data));
        let ok = self.call(
            Class::Root,
            true,
            "approval.ok",
            obj(vec![("approval", s(&id))]),
        );
        assert_eq!(ok.exit, ExitCode::Ok, "{:?}", ok.envelope.error);
    }
}

fn data_str(r: &Response, k: &str) -> String {
    r.envelope
        .data
        .as_ref()
        .and_then(|d| d.str_of(k))
        .unwrap_or_default()
}

#[test]
fn an_install_over_a_newer_pin_suggests_the_upgrade_and_the_upgrade_keeps_data() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    std::fs::write(rig.data().join("state/db"), "the hub's state").unwrap();
    // Install again with the same pin: nothing to do (negative control for the suggestion).
    let again = rig.install();
    assert_eq!(data_str(&again, "state"), "already_installed");
    assert!(again.envelope.suggestion.is_none());
    // The release pins 1735: an install says so and names the upgrade, and changes nothing.
    rig.next("1735", MANIFEST);
    let again = rig.install();
    assert_eq!(again.exit, ExitCode::Ok);
    assert!(!again.envelope.changed);
    assert_eq!(data_str(&again, "state"), "upgrade_available");
    assert!(
        again
            .envelope
            .suggestion
            .clone()
            .unwrap()
            .contains("boldos app upgrade mes"),
        "{:?}",
        again.envelope.suggestion
    );
    assert!(!rig.comp("1735").exists());
    // The upgrade: the new manifest asks for nothing more, so it is tier 1 and an agent's call goes through.
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    std::fs::write(rig.root.join("pkgutil.log"), "").unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert!(r.envelope.changed);
    // Fetched and checked as an install: the signature before the expand, no vendor script.
    assert_eq!(
        rig.lines_of("pkgutil.log"),
        vec!["--check-signature".to_string(), "--expand-full".to_string()]
    );
    assert!(!rig.root.join("postinstall-ran").exists());
    // Stopped, then started on the new version.
    let sup = rig.lines_of("sup.log");
    let at = |l: &str| {
        sup.iter()
            .position(|x| x == l)
            .unwrap_or_else(|| panic!("{l}: {sup:?}"))
    };
    assert!(at("stop mes-hub") < at("start mes-hub") && at("stop mes-cell") < at("start mes-cell"));
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    let up = rig.receipt();
    let from = up.field("upgraded_from").unwrap();
    assert_eq!(from.str_of("version").as_deref(), Some("1734"));
    assert!(up.str_of("upgraded_ts").is_some());
    assert!(rig
        .read("registry/registry.d/app-mes.json")
        .contains("/mes/1735/Payload/bin/hub"));
    // The data is kept; the old component dir goes once the new one is green.
    assert_eq!(rig.read("data/apps/mes/state/db"), "the hub's state");
    assert!(rig.comp("1735").is_dir() && !rig.comp("1734").exists());
    assert_eq!(data_str(&r, "old_component"), "removed");
    let v = rig.verify_apps();
    assert!(
        v.contains(&("component.mes".into(), "1735".into(), "1735".into(), true)),
        "{v:?}"
    );
    assert!(!v.iter().any(|l| l.0 == "mes.upgrade"));
    // Again: nothing to do.
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        (r.exit, data_str(&r, "state")),
        (ExitCode::Ok, "up_to_date".to_string())
    );
    assert!(!r.envelope.changed);
}

/// Other bytes under the installed version, or a component receipt that is gone: the version dir is the only copy, so
/// the upgrade changes nothing. With no version dir there is nothing to keep, and the upgrade brings it back.
#[test]
fn an_upgrade_never_replaces_the_dir_of_the_installed_version() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let mark = rig.comp("1734").join("mark");
    std::fs::write(&mark, "the installed copy").unwrap();
    let receipt = rig.state().join("receipts/component-mes.json");
    let installed = std::fs::read(&receipt).unwrap();
    let refused = |what: &str| {
        std::fs::write(rig.root.join("sup.log"), "").unwrap();
        std::fs::write(rig.root.join("pkgutil.log"), "").unwrap();
        let r = rig.upgrade_as(Class::Root, true);
        assert_eq!(
            r.exit,
            ExitCode::StateConflict,
            "{what}: {:?}",
            r.envelope.error
        );
        assert!(mark.is_file(), "{what}");
        assert!(!rig.journal().exists(), "{what}");
        assert!(rig.lines_of("pkgutil.log").is_empty(), "{what}");
        let sup = rig.lines_of("sup.log");
        assert!(!sup.iter().any(|l| l.starts_with("stop")), "{what}");
    };
    let pkg = std::fs::read(rig.root.join("payload.pkg")).unwrap();
    std::fs::write(rig.root.join("payload.pkg"), "another build of 1734").unwrap();
    rig.pin("Payload/bin/hub");
    refused("other bytes");
    assert_eq!(std::fs::read(&receipt).unwrap(), installed);
    std::fs::write(rig.root.join("payload.pkg"), pkg).unwrap();
    rig.pin("Payload/bin/hub");
    std::fs::remove_file(&receipt).unwrap();
    refused("no component receipt");
    std::fs::remove_dir_all(rig.comp("1734")).unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.comp("1734").join("Payload/bin/hub").is_file());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
}

/// The timer twin of the next test: Mes's health report with no internet (2026-12-23). It gave up, and that says nothing
/// about the new version: the app stays on it, and the row stays red in `verify`.
#[test]
fn an_app_upgrade_does_not_go_back_for_a_timer_job_that_gave_up() {
    let rig = Rig::new();
    rig.catalog(&APP.replace(r#""timers":false"#, r#""timers":true"#));
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell mes-beat").unwrap();
    let m = MANIFEST.replace(
        r#""run":["${package}/bin/hub","--cell"]}"#,
        r#""run":["${package}/bin/hub","--cell"]},
    {"id":"mes-beat","kind":"timer","managed":"sup","schedule":{"every":60},"run":["${package}/bin/hub","--beat"]}"#,
    );
    rig.next("1735", &m);
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    std::fs::write(rig.root.join("rowstate-mes-beat"), "failed").unwrap();
    rig.next("1736", &m);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
    assert!(!rig.line("row.mes-beat").2);
}

#[test]
fn a_red_upgrade_rolls_back_to_the_old_component_and_rows() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    // 1735 adds a row that never runs: health is red after the switch.
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell mes-extra").unwrap();
    std::fs::write(rig.root.join("rowstate-mes-extra"), "failed").unwrap();
    let extra = MANIFEST.replace(
        r#""run":["${package}/bin/hub","--cell"]}"#,
        r#""run":["${package}/bin/hub","--cell"]},
    {"id":"mes-extra","kind":"server","managed":"sup","expect":"up","run":["${package}/bin/hub","--extra"]}"#,
    );
    rig.next("1735", &extra);
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::VerifyFailed,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_eq!(failed_check(&r), "health");
    assert_eq!(data_str(&r, "outcome"), "restored", "{:?}", r.envelope.data);
    assert!(
        r.envelope.error.clone().unwrap().contains("row.mes-extra"),
        "{:?}",
        r.envelope.error
    );
    // The old component, receipts, fragment and rows are back; the new dir is gone, the old one was never touched.
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(rig.receipt().field("upgraded_from").is_none());
    let frag = rig.read("registry/registry.d/app-mes.json");
    assert!(
        frag.contains("/mes/1734/") && !frag.contains("mes-extra"),
        "{frag}"
    );
    assert!(rig.comp("1734").join("Payload/bin/hub").is_file());
    assert!(!rig.comp("1735").exists());
    assert!(!rig.state().join("apps/mes.upgrade.json").exists());
    let sup = rig.lines_of("sup.log");
    let last = |l: &str| {
        sup.iter()
            .rposition(|x| x == l)
            .unwrap_or_else(|| panic!("{l}: {sup:?}"))
    };
    assert!(last("start mes-extra") < last("stop mes-extra"), "{sup:?}");
    assert!(
        last("stop mes-extra") < last("start mes-hub"),
        "the old rows start last: {sup:?}"
    );
    let v = rig.verify_apps();
    assert!(
        v.contains(&("component.mes".into(), "1734".into(), "1734".into(), true)),
        "{v:?}"
    );
    assert!(v.contains(&(
        "row.mes-hub".into(),
        "running".into(),
        "running".into(),
        true
    )));
    // Negative control: the same upgrade with the row running goes through.
    std::fs::remove_file(rig.root.join("rowstate-mes-extra")).unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

/// An upgrade checks the package as an install does, and its answer is the upgrade's own.
#[test]
fn an_upgrade_the_mac_cannot_take_says_why_and_what_to_run() {
    let rig = Rig::new();
    rig.catalog(NEEDS_APP);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", &needs_manifest());
    rig.room(8, 500);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "memory");
    assert_eq!(data_str(&r, "outcome"), "restored");
    assert_eq!(
        r.envelope.next,
        ["boldos logs <row of mes>", "boldos verify apps"]
    );
    rig.room(64, 500);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert_eq!(
        r.envelope.ask_user.unwrap().why,
        "mes 1735 needs the secret mes-licence in the BoldOS vault; nothing was stopped. Add it, then run boldos app upgrade mes again"
    );
    assert_eq!(r.envelope.next, ["boldos app upgrade mes"]);
    assert!(!rig.comp("1735").exists());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
}

#[test]
fn a_missing_secret_is_exit_3_with_nothing_stopped_and_more_asks_need_a_person() {
    let rig = Rig::new();
    rig.catalog(NEEDS_APP);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    // 1735 asks for the licence, the guest network and Time Machine's exclusion.
    rig.next("1735", &needs_manifest());
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "secrets");
    assert_eq!(
        r.envelope.ask_user.clone().unwrap().run,
        "boldos secret add mes-licence"
    );
    assert!(
        json::to_string(r.envelope.data.as_ref().unwrap()).contains(r#""missing":["mes-licence"]"#)
    );
    // Nothing was stopped or placed.
    assert!(
        !rig.lines_of("sup.log")
            .iter()
            .any(|l| l.starts_with("stop")),
        "{:?}",
        rig.lines_of("sup.log")
    );
    assert!(!rig.comp("1735").exists());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    // With the secret, the new manifest still asks for more than the install has: an agent's call stops for a person,
    // before anything is stopped, and keeps the checked pkg staged.
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    let more = json::to_string(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .field("asks_more")
            .unwrap(),
    );
    assert!(
        more.contains("the secret licence") && more.contains("guest network"),
        "{more}"
    );
    let ask = r.envelope.ask_user.clone().unwrap();
    assert!(
        ask.run.starts_with("sudo boldos approval ok "),
        "{}",
        ask.run
    );
    assert!(ask.why.contains("the secret licence"), "{}", ask.why);
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    assert!(rig.comp("1735").is_dir(), "staged beside the old one");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    // The same call again is tier 2 now: it waits for the person without running.
    std::fs::write(rig.root.join("pkgutil.log"), "").unwrap();
    let again = rig.upgrade_as(Class::Owner, false);
    assert_eq!(again.exit, ExitCode::NeedsHuman);
    assert_eq!(data_str(&again, "approval"), data_str(&r, "approval"));
    // After the approval the agent's call goes on from the staged pkg (checked again, not downloaded again).
    rig.approve(&r);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert!(!rig
        .lines_of("pkgutil.log")
        .contains(&"--expand-full".to_string()));
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert_eq!(
        std::fs::read_to_string(rig.data().join("secrets/licence")).unwrap(),
        LICENCE
    );
    for check in [
        "mes.secret.licence",
        "mes.vm_net",
        "mes.backup_exclude.cell",
    ] {
        assert!(rig.line(check).2, "{check}");
    }
    assert!(!rig.state().join("apps/mes.upgrade.json").exists());
}

/// The approval of an upgrade that asks for more names the exact artifact (the pin's SHA-256) and the asks. When the
/// catalogue pins other bytes while it waits, the approval cannot be spent on them: the call asks again, with new words.
#[test]
fn an_upgrade_approval_binds_the_artifact_and_another_artifact_asks_again() {
    let rig = Rig::new();
    rig.catalog(NEEDS_APP);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    rig.next("1735", &needs_manifest());
    let sha1 = sha256_hex(&rig.root.join("payload.pkg"));
    let first = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        first.exit,
        ExitCode::NeedsHuman,
        "{:?}",
        first.envelope.error
    );
    // The person sees the version, the artifact and the asks in the approval and in the words.
    let list = rig.call(Class::Owner, false, "approval", obj(vec![]));
    let shown = json::to_string(list.envelope.data.as_ref().unwrap());
    assert!(
        shown.contains(&sha1) && shown.contains("1735") && shown.contains("the secret licence"),
        "{shown}"
    );
    let why = first.envelope.ask_user.clone().unwrap().why;
    assert!(why.contains(&sha1[..12]), "{why}");
    rig.approve(&first);

    // Before it is spent, the catalogue pins other bytes under the same version (a rebuilt pkg).
    std::fs::write(rig.root.join("payload.pkg"), "another build of 1735").unwrap();
    rig.pin_version("1735", "Payload/bin/hub");
    let sha2 = sha256_hex(&rig.root.join("payload.pkg"));
    assert_ne!(sha1, sha2);
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::NeedsHuman,
        "the old approval is not spent on new bytes: {:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_ne!(data_str(&r, "approval"), data_str(&first, "approval"));
    assert!(
        r.envelope
            .ask_user
            .clone()
            .unwrap()
            .why
            .contains(&sha2[..12]),
        "{:?}",
        r.envelope.ask_user
    );
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    // The first approval stays unspent; it names the old bytes only.
    let list = rig.call(Class::Owner, false, "approval", obj(vec![]));
    let shown = json::to_string(list.envelope.data.as_ref().unwrap());
    assert!(shown.contains(&sha1) && shown.contains(&sha2), "{shown}");

    // Negative control: the approval of these bytes goes through.
    rig.approve(&r);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    let cr = json::parse(&rig.read("receipts/component-mes.json")).unwrap();
    assert_eq!(
        cr.str_of("sha256").as_deref(),
        Some(sha2.as_str()),
        "{cr:?}"
    );
}

/// The asks an upgrade compares cover every grant key: a new backup exclusion and a new host port of the guest
/// network ask a person, as a new secret does.
#[test]
fn a_new_backup_exclusion_or_guest_host_port_asks_a_person() {
    // Installed with `cell` excluded and the guest network open to no port of the Mac.
    let base = needs_manifest().replace(r#""host_ports":[8495]"#, r#""host_ports":[]"#);
    assert!(base.contains(r#""host_ports":[]"#));
    let rig = Rig::new();
    rig.catalog(NEEDS_APP);
    rig.flat_tree("Payload", "com.startmes.box", &base);
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    let r = rig.install();
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let asks = |r: &Response| {
        assert_eq!(
            r.exit,
            ExitCode::NeedsHuman,
            "{:?} {:?}",
            r.envelope.error,
            r.envelope.data
        );
        json::to_string(
            r.envelope
                .data
                .as_ref()
                .unwrap()
                .field("asks_more")
                .unwrap(),
        )
    };
    // 1735 also excludes `state`.
    rig.next(
        "1735",
        &base.replace(
            r#""backup_exclude":["cell"]"#,
            r#""backup_exclude":["cell","state"]"#,
        ),
    );
    let more = asks(&rig.upgrade_as(Class::Owner, false));
    assert!(
        more.contains("the data dir state kept out of Time Machine") && !more.contains("cell"),
        "{more}"
    );
    // 1736 opens the Mac's port 8495 to the guests. The staged 1735 goes, and so does the work dir of a fetch that a
    // crash cut off; the installed version and the one that waits now stay. Before 2026-12-24 both stayed for ever.
    let work = rig.root.join("BoldOS/components/.staging-mes-t-old");
    std::fs::create_dir(&work).unwrap();
    assert!(rig.comp("1735").is_dir());
    rig.next("1736", &needs_manifest());
    let more = asks(&rig.upgrade_as(Class::Owner, false));
    assert!(!rig.comp("1735").exists() && !work.exists());
    assert!(rig.comp("1734").is_dir() && rig.comp("1736").is_dir());
    assert!(
        more.contains("port 8495 open to the app's guests") && !more.contains("Time Machine"),
        "{more}"
    );
    // Negative control: the same asks are tier 1.
    rig.next("1737", &base);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
}

#[test]
fn a_person_at_a_root_terminal_upgrades_what_asks_more_at_once() {
    let rig = Rig::new();
    rig.catalog(NEEDS_APP);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    rig.next("1735", &needs_manifest());
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert!(
        json::to_string(r.envelope.data.as_ref().unwrap().field("asked").unwrap())
            .contains("licence")
    );
}

/// The Mes case: 1.0-410 runs mes-cell under bold-sup with `cell` a plain data dir (`_boldsvc`'s, holding the IPSW);
/// 1.0-410-session moves mes-cell to the session row and makes `cell` session data.
#[test]
fn the_mes_session_upgrade_reowns_cell_without_following_links_and_back() {
    let rig = Rig::session();
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell").unwrap();
    rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    assert!(!rig.plist().exists());
    let cell = rig.data().join("cell");
    let ipsw: Vec<u8> = (0..(1u32 << 20)).map(|i| (i % 251) as u8).collect();
    std::fs::write(cell.join("restore.ipsw"), &ipsw).unwrap();
    std::fs::create_dir_all(cell.join("tart/vms")).unwrap();
    std::fs::write(cell.join("tart/vms/disk.img"), "disk").unwrap();
    // A row planted a link to a dir outside, and a hard link to a file outside.
    let outside = rig.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("private"), "x").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&outside, cell.join("escape")).unwrap();
    std::fs::hard_link(outside.join("private"), cell.join("hard")).unwrap();
    let ino = |p: &Path| std::fs::symlink_metadata(p).unwrap().ino().to_string();

    rig.next("1735", &session_manifest());
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    // An agent's call: the session row and the session data are more than the install has: a person approves.
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::NeedsHuman,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let more = json::to_string(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .field("asks_more")
            .unwrap(),
    );
    assert!(
        more.contains("login session") && more.contains("cell as the owner's session data"),
        "{more}"
    );
    assert!(
        rig.lines_of("sup.log").is_empty(),
        "nothing stopped: {:?}",
        rig.lines_of("sup.log")
    );
    assert!(!rig
        .lines_of("acl-set")
        .contains(&ino(&cell.join("restore.ipsw"))));
    rig.approve(&r);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );

    // The receipt: the session row, the session data, where it came from.
    let rc = rig.receipt();
    // The session row is new here: the person who approved the upgrade authorized it, for this artifact.
    let auth = rc
        .field("session_row")
        .and_then(|r| r.field("authorized"))
        .cloned()
        .unwrap_or_else(|| panic!("no authorized: {rc:?}"));
    assert_eq!(auth.str_of("by").as_deref(), Some("person"));
    assert_eq!(auth.str_of("version").as_deref(), Some("1735"));
    assert_eq!(json::to_string(rc.field("rows").unwrap()), r#"["mes-hub"]"#);
    assert_eq!(
        rc.field("session_row")
            .and_then(|x| x.str_of("id"))
            .as_deref(),
        Some("mes-cell")
    );
    assert_eq!(pkg_dirs(&rc), vec!["cell".to_string()]);
    assert_eq!(
        rc.field("upgraded_from")
            .and_then(|x| x.str_of("version"))
            .as_deref(),
        Some("1734")
    );
    // The rows stopped (mes-cell under bold-sup), the session row is the LaunchAgent now, on the new payload.
    let sup = rig.lines_of("sup.log");
    assert!(
        sup.contains(&"stop mes-cell".into()) && sup.contains(&"stop mes-hub".into()),
        "{sup:?}"
    );
    assert!(!sup.contains(&"start mes-cell".into()), "{sup:?}");
    let plist = std::fs::read_to_string(rig.plist()).unwrap();
    assert!(
        plist.contains("/BoldOS/components/mes/1735/Payload/bin/hub"),
        "{plist}"
    );
    assert!(rig
        .lines_of("launchctl.log")
        .iter()
        .any(|l| l.starts_with("bootstrap")));
    // cell: the owner's, 0700, with the entry; everything inside that was _boldsvc's got the entry too, the IPSW
    // byte for byte as it was.
    let m = std::fs::metadata(&cell).unwrap();
    assert_eq!(m.mode() & 0o7777, 0o700);
    let acl = rig.lines_of("acl-set");
    for p in ["", "restore.ipsw", "tart", "tart/vms", "tart/vms/disk.img"] {
        let at = if p.is_empty() {
            cell.clone()
        } else {
            cell.join(p)
        };
        assert!(acl.contains(&ino(&at)), "{p} has no entry: {acl:?}");
    }
    assert_eq!(std::fs::read(cell.join("restore.ipsw")).unwrap(), ipsw);
    let chmod = rig.lines_of("chmod.log");
    assert!(
        chmod.iter().any(
            |l| l.starts_with("+a user:_boldsvc allow read,write,append,readattr")
                && l.ends_with("/dev/fd/0")
        ),
        "a file gets the file entry: {chmod:?}"
    );
    // The links: never followed, never re-owned, named in the answer.
    assert!(std::fs::symlink_metadata(cell.join("escape"))
        .unwrap()
        .file_type()
        .is_symlink());
    for p in [outside.clone(), outside.join("private"), cell.join("hard")] {
        assert!(
            !acl.contains(&ino(&p)),
            "{} was reached: {acl:?}",
            p.display()
        );
    }
    assert_eq!(std::fs::metadata(&outside).unwrap().mode() & 0o7777, 0o755);
    let reowned = json::to_string(r.envelope.data.as_ref().unwrap().field("reowned").unwrap());
    assert!(
        reowned.contains("cell/escape: a link") && reowned.contains("cell/hard: 2 links"),
        "{reowned}"
    );
    // Verify: all green on the new version.
    let v = rig.verify_apps();
    for (check, want, got) in [
        ("component.mes", "1735", "1735"),
        ("row.mes-cell", "running", "running"),
        ("mes.session_data.cell", "owner", "owner"),
    ] {
        assert!(
            v.contains(&(check.into(), want.into(), got.into(), true)),
            "{check}: {v:?}"
        );
    }
    assert!(!rig.comp("1734").exists());

    // Back to a manifest without the session row: tier 1 (it asks for nothing more), cell goes back to _boldsvc,
    // the ACL off the dir, the agent gone, the data kept.
    rig.next("1736", MANIFEST);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert!(!rig.plist().exists());
    assert_eq!(std::fs::metadata(&cell).unwrap().mode() & 0o7777, 0o750);
    assert!(!rig.lines_of("acl-set").contains(&ino(&cell)));
    assert!(rig
        .lines_of("chmod.log")
        .iter()
        .any(|l| l == "-N /dev/fd/0"));
    assert_eq!(std::fs::read(cell.join("restore.ipsw")).unwrap(), ipsw);
    assert!(pkg_dirs(&rig.receipt()).is_empty());
    assert!(std::fs::symlink_metadata(cell.join("escape"))
        .unwrap()
        .file_type()
        .is_symlink());
}

fn pkg_dirs(rc: &Value) -> Vec<String> {
    rc.field("session_data")
        .and_then(Value::as_arr)
        .into_iter()
        .flatten()
        .filter_map(|e| e.str_of("dir"))
        .collect()
}

#[test]
fn a_link_in_place_of_the_new_session_dir_is_refused_and_rolled_back() {
    let rig = Rig::session();
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell").unwrap();
    rig.flat_tree("Payload", "com.startmes.box", MANIFEST);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let cell = rig.data().join("cell");
    let outside = rig.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&cell, rig.root.join("cell-saved")).unwrap();
    std::os::unix::fs::symlink(&outside, &cell).unwrap();
    rig.next("1735", &session_manifest());
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(failed_check(&r), "session_data", "{:?}", r.envelope.error);
    assert!(
        r.envelope
            .error
            .clone()
            .unwrap()
            .contains("a link is refused"),
        "{:?}",
        r.envelope.error
    );
    assert_eq!(data_str(&r, "outcome"), "restored", "{:?}", r.envelope.data);
    assert_eq!(std::fs::metadata(&outside).unwrap().mode() & 0o7777, 0o755);
    assert!(!rig
        .lines_of("acl-set")
        .contains(&std::fs::metadata(&outside).unwrap().ino().to_string()));
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(!rig.plist().exists() && !rig.comp("1735").exists());
    // The old rows were started again.
    assert!(rig
        .lines_of("sup.log")
        .iter()
        .rev()
        .take(2)
        .any(|l| l == "start mes-hub" || l == "start mes-cell"));
    // Negative control: the real dir upgrades.
    std::fs::remove_file(&cell).unwrap();
    std::fs::rename(rig.root.join("cell-saved"), &cell).unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
}

#[test]
fn an_app_stopped_by_request_stays_stopped_through_its_upgrade() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    assert_eq!(rig.owner("app.stop").exit, ExitCode::Ok);
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell mes-extra").unwrap();
    let extra = MANIFEST.replace(
        r#""run":["${package}/bin/hub","--cell"]}"#,
        r#""run":["${package}/bin/hub","--cell"]},
    {"id":"mes-extra","kind":"server","managed":"sup","expect":"up","run":["${package}/bin/hub","--extra"]}"#,
    );
    rig.next("1735", &extra);
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let sup = rig.lines_of("sup.log");
    assert!(
        sup.contains(&"stop mes-extra".to_string()),
        "the new row is stopped by request too: {sup:?}"
    );
    assert!(!sup.iter().any(|l| l.starts_with("start")), "{sup:?}");
    assert!(rig
        .read("config/desired.json")
        .contains(r#""mes":{"state":"stopped"}"#));
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

/// What a person stops with `svc.stop` stays stopped through an upgrade (2026-12-24): a stop from before it (the
/// session row's marker, a supervisor row's `userStopped`), a stop in its soak (which is no fault of the new version),
/// and both through a rollback. Before, every start of an upgrade and of its rollback ran the rows again.
#[test]
fn a_row_that_a_person_stopped_stays_stopped_through_an_upgrade_and_a_rollback() {
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let hub = |verb: &str| rig.call(Class::Owner, false, verb, obj(vec![("row", s("mes-hub"))]));
    // Down, and never started since `launchctl.log` and `sup.log` were cleared.
    let clear = || {
        for l in ["launchctl.log", "sup.log"] {
            std::fs::write(rig.root.join(l), "").unwrap();
        }
    };
    let down = |hub: bool, cell: bool| {
        let sup = rig.lines_of("sup.log");
        assert_eq!(sup.contains(&"start mes-hub".to_string()), !hub, "{sup:?}");
        assert_eq!(rig.bootstraps() == 0, cell);
        assert_eq!(rig.line("row.mes-hub").1 == "stopped", hub);
        assert_eq!(rig.line("row.mes-cell").1 == "stopped", cell);
    };
    let in_soak = |act: &str| {
        rig.in_soak(act);
        let r = rig.upgrade_as(Class::Owner, false);
        assert!(rig.soaked(), "no soak: {:?}", r.envelope.error);
        r
    };
    // The stops as the supervisor and `svc.stop` of the session row leave them.
    let root = rig.root.display();
    let stop_hub = format!("touch '{root}/held-mes-hub'");
    let stop_cell = format!("touch '{root}/state/apps/mes.stopped'; echo none > '{root}/agent'");

    // Before the upgrade: the session row, then the supervisor's row.
    assert_eq!(rig.svc("svc.stop").exit, ExitCode::Ok);
    rig.next("1735", &session_manifest());
    clear();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    down(false, true);
    assert_eq!(rig.svc("svc.start").exit, ExitCode::Ok);
    assert_eq!(hub("svc.stop").exit, ExitCode::Ok);
    rig.next("1736", &session_manifest());
    clear();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    down(true, false);
    assert_eq!(hub("svc.start").exit, ExitCode::Ok);

    // In the soak: the new version is not at fault.
    rig.next("1737", &session_manifest());
    let r = in_soak(&format!("{stop_hub}\n{stop_cell}"));
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.installed_at().1, "1737");
    assert_eq!(rig.line("row.mes-hub").1, "stopped");
    assert_eq!(rig.line("row.mes-cell").1, "stopped");
    assert_eq!(hub("svc.start").exit, ExitCode::Ok);

    // A rollback after a stop in the soak: the session row was down before, a new row falls over.
    std::fs::write(rig.root.join("kids"), "mes-hub mes-extra").unwrap();
    let extra = session_manifest().replace(
        r#"{"id":"mes-cell","#,
        r#"{"id":"mes-extra","kind":"server","managed":"sup","expect":"up","run":["${package}/bin/hub","--extra"]},
    {"id":"mes-cell","#,
    );
    rig.next("1738", &extra);
    let r = in_soak(&format!(
        ": > '{root}/launchctl.log'; : > '{root}/sup.log'\n{stop_hub}\necho failed > '{root}/rowstate-mes-extra'"
    ));
    assert_eq!(Rig::failed_of(&r), "soak", "{:?}", r.envelope.error);
    assert_eq!(data_str(&r, "outcome"), "restored");
    assert_eq!(rig.installed_at().1, "1737");
    down(true, true);
}

// ── a bootout that launchd finishes later (m6, 2026-12-18) ─────────────────────────────────────────────────────────

impl Rig {
    /// launchctl as launchd behaves with a job that ignores SIGTERM: `bootout` leaves the service loaded and exiting
    /// (it exits with `<root>/bootout.exit`, 0 when absent), and `print` shows it loaded, `state = not running`, for
    /// `<root>/linger` more prints, then it is gone (exit 113). `bootstrap` fails with exit 5 while the service is
    /// loaded, and `<root>/bootstrap.fails` more times when it is not; else it loads and runs it. `kickstart` of a
    /// service that does not run is exit 113.
    fn lingering_launchctl(&self, linger: u32) {
        let r = self.root.display().to_string();
        std::fs::write(self.root.join("linger"), linger.to_string()).unwrap();
        std::fs::write(self.root.join("launchctl.log"), "").unwrap();
        script(
            &self.root.join("fake-launchctl"),
            &format!(
                "echo \"$*\" >> '{r}/launchctl.log'
f='{r}/agent'; st=\"$(cat \"$f\" 2>/dev/null || echo none)\"
case \"$1\" in
  bootout) [ \"$st\" = none ] && exit 113; echo exiting > \"$f\"; exit \"$(cat '{r}/bootout.exit' 2>/dev/null || echo 0)\";;
  print)
    if [ \"$st\" = exiting ]; then
      n=\"$(cat '{r}/linger')\"
      if [ \"$n\" -le 0 ]; then echo none > \"$f\"; exit 113; fi
      echo $((n - 1)) > '{r}/linger'; echo 'state = not running'; exit 0
    fi
    [ \"$st\" = none ] && exit 113; echo \"state = $st\";;
  bootstrap)
    [ \"$st\" = none ] || {{ echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; }}
    n=\"$(cat '{r}/bootstrap.fails' 2>/dev/null || echo 0)\"
    if [ \"$n\" -gt 0 ]; then echo $((n - 1)) > '{r}/bootstrap.fails'; echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; fi
    echo running > \"$f\";;
  kickstart) [ \"$st\" = running ] || exit 113;;
esac
exit 0
"
            ),
        );
    }

    fn bootstraps(&self) -> usize {
        self.lines_of("launchctl.log")
            .iter()
            .filter(|l| l.starts_with("bootstrap "))
            .count()
    }
}

/// m6, 2026-12-18: `app upgrade mes` rolled back. `launchctl bootout` gave up at 30 s while launchd still waited out
/// the old job's ExitTimeOut; the bootout took "loaded, not running" for out, the bootstrap of the new plist failed
/// against the old service (ignored), and when it went nothing was loaded. Now the upgrade waits until the service is
/// gone, then bootstraps once. Before: exit 2, rolled back.
#[test]
fn an_upgrade_waits_for_the_old_session_row_to_leave_launchd_then_bootstraps_once() {
    let rig = Rig::session().patient();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", &session_manifest());
    std::fs::write(rig.root.join("bootout.exit"), "5").unwrap();
    rig.lingering_launchctl(3);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_eq!(rig.bootstraps(), 1, "{:?}", rig.lines_of("launchctl.log"));
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert_eq!(
        rig.line("row.mes-cell"),
        ("running".into(), "running".into(), true)
    );
    // The same for app.stop then app.start: the stop waits, the start loads it once.
    rig.lingering_launchctl(3);
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    let r = rig.owner("app.stop");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(
        std::fs::read_to_string(rig.root.join("agent"))
            .unwrap()
            .trim(),
        "none"
    );
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    let r = rig.owner("app.start");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.bootstraps(), 1, "{:?}", rig.lines_of("launchctl.log"));
}

/// A bootstrap that fails with the service absent ("5: Input/output error", launchd still busy) is tried again, and
/// the upgrade goes on when it takes. Before, the failure was ignored: nothing loaded, health red, rolled back.
#[test]
fn a_bootstrap_that_fails_twice_then_loads_is_a_started_upgrade() {
    let rig = Rig::session().patient();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", &session_manifest());
    rig.lingering_launchctl(0);
    std::fs::write(rig.root.join("bootstrap.fails"), "2").unwrap();
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_eq!(rig.bootstraps(), 3, "{:?}", rig.lines_of("launchctl.log"));
    assert_eq!(
        rig.line("row.mes-cell"),
        ("running".into(), "running".into(), true)
    );
    // Negative control: a bootstrap that never takes is an error the caller sees (svc.start), not a quiet start.
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.lingering_launchctl(0);
    assert_eq!(rig.svc("svc.stop").exit, ExitCode::Ok);
    std::fs::write(rig.root.join("bootstrap.fails"), "1000").unwrap();
    let r = rig.svc("svc.start");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    let err = r.envelope.error.unwrap_or_default();
    assert!(err.contains("is not loaded after"), "{err}");
}

/// A service that never leaves the domain: app.stop fails (it is still loaded), and the upgrade stops at its stop step
/// and rolls back; nothing reads as fine. Before, "loaded, not running" was a good stop.
#[test]
fn a_session_row_that_never_leaves_launchd_fails_the_stop_and_the_upgrade() {
    let rig = Rig::session();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.lingering_launchctl(1_000_000);
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    let r = rig.owner("app.stop");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    let err = r.envelope.error.unwrap_or_default();
    assert!(err.contains("still loaded"), "{err}");
    // The upgrade, from a started app with the old job that never exits.
    std::fs::write(rig.root.join("agent"), "running").unwrap();
    std::fs::write(rig.root.join("rowstate"), "running").unwrap();
    let r = rig.owner("app.start");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    rig.next("1735", &session_manifest());
    rig.lingering_launchctl(1_000_000);
    let r = rig.upgrade_as(Class::Owner, false);
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    let err = r.envelope.error.unwrap_or_default();
    assert!(err.contains("still loaded"), "{err}");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
}

// ── automatic upgrade (`auto.rs`, the owner's `apps.auto-upgrade`, 2026-12-19) ─────────────────────────

impl Rig {
    fn auto_upgrades(&self) {
        let ctx = bold_helperd::Ctx::open(self.cfg()).unwrap();
        let call = |verb: &str, args: Value| bold_helperd::dispatch::handle_auto(&ctx, verb, args);
        bold_helperd::auto::upgrades(&ctx, &call);
    }

    fn set_auto(&self, v: &str) {
        let p = bold_helperd::prefs::spec("apps.auto-upgrade").unwrap();
        bold_helperd::prefs::set(&self.state(), &p, v, "t").unwrap();
    }

    fn approvals(&self) -> usize {
        std::fs::read_dir(self.state().join("approvals"))
            .map(|d| d.count())
            .unwrap_or(0)
    }
}

/// `apps.auto-upgrade tier1`: a moved pin whose manifest asks for nothing more goes through the same `app.upgrade`.
/// Off (the default) it waits for a person.
#[test]
fn auto_upgrade_runs_a_tier1_pin_change_and_only_when_on() {
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    // Negative control: off, nothing moves.
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    rig.set_auto("tier1");
    let plan = upgrade_plan(&rig.cfg());
    assert_eq!(
        plan,
        [(
            "mes".to_string(),
            Upgrade::Run {
                from: "1734".into(),
                to: "1735".into()
            }
        )]
    );
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert!(
        upgrade_plan(&rig.cfg()).is_empty(),
        "at the pin: nothing to do"
    );
}

/// An app that asks to wait (`update-hold.json` in its data dir: an Apple sign-in, a VM build) is not restarted by an
/// automatic update or upgrade (2026-12-23: one cut a sign-in at its code). A lease that ran out, one far ahead, and
/// leases without a pause for more than 6 hours hold nothing back.
#[test]
fn an_automatic_update_waits_while_an_app_is_busy_but_not_for_ever() {
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    rig.set_auto("tier1");
    let now = bold_proto::time::now_ms();
    let data = bold_helperd::appdirs::data_dir(&rig.cfg(), "mes");
    let lease = |secs: i64| {
        let t = format!(
            r#"{{"v":1,"until":{},"reason":"signin"}}"#,
            now / 1000 + secs
        );
        std::fs::write(data.join("update-hold.json"), t).unwrap();
    };
    let runs = || {
        matches!(
            upgrade_plan(&rig.cfg()).as_slice(),
            [(_, Upgrade::Run { .. })]
        )
    };
    lease(-1);
    assert!(runs(), "a lease that ran out");
    lease(86_400);
    assert!(runs(), "a day ahead is no lease");
    lease(360);
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    let since = rig.state().join("apps/update-hold-since");
    let first = std::fs::read_to_string(&since).unwrap();
    rig.auto_upgrades();
    assert_eq!(std::fs::read_to_string(&since).unwrap(), first);
    assert!(!runs(), "it waits");
    // The clock moved back, so the wait began in the future: no wait without an end.
    std::fs::write(&since, (now + 3_600_000).to_string()).unwrap();
    assert!(runs(), "a start in the future");
    // Busy at each check for 7 hours: the upgrade runs.
    std::fs::write(&since, (now - 7 * 3_600_000).to_string()).unwrap();
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    // Not busy at one check: the next wait starts at zero.
    lease(-1);
    rig.auto_upgrades();
    assert!(!since.exists());
}

/// Battery never delays an app upgrade: with the Mac on battery or in Low Power Mode the moved pin is taken at once.
#[test]
fn auto_upgrade_runs_on_battery_and_in_low_power_mode() {
    for p in ["battery", "low-power"] {
        let rig = Rig::new();
        assert_eq!(rig.install().exit, ExitCode::Ok);
        rig.next("1735", MANIFEST);
        rig.set_auto("tier1");
        std::fs::create_dir_all(rig.state().join("update")).unwrap();
        std::fs::write(rig.state().join("update/test-power"), p).unwrap();
        rig.auto_upgrades();
        assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()), "{p}");
    }
}

/// A Mac set to `update.auto apply` whose `apps.auto-upgrade` was never recorded (or whose `off` an older release
/// deleted from the file as the default) upgrades its app to the moved pin by itself. An owner's `off`, kept on record
/// from this release on, holds it back.
#[test]
fn auto_apply_brings_tier1_upgrades_until_the_owner_says_off() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    let upd = bold_helperd::prefs::spec("update.auto").unwrap();
    bold_helperd::prefs::set(&rig.state(), &upd, "apply", "t").unwrap();
    rig.set_auto("off");
    rig.auto_upgrades();
    assert_eq!(
        rig.installed_at(),
        ("1734".into(), "1734".into()),
        "the owner's off holds"
    );
    // The state an older release left: `off` deleted from the file, `update.auto apply` kept.
    bold_helperd::prefs::update(&rig.state(), |d| {
        bold_helperd::prefs::set_in(d, "prefs", "apps.auto-upgrade", None);
        bold_helperd::prefs::set_in(d, "prefs_at", "apps.auto-upgrade", None);
    })
    .unwrap();
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

/// A pin whose manifest asks for more than the install has is not upgraded by helperd: the call stops before anything
/// is stopped, makes no approval, and the next plan skips it. A person at a root terminal still upgrades it.
#[test]
fn auto_upgrade_skips_a_grant_widening_and_leaves_it_to_a_person() {
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    rig.catalog(NEEDS_APP);
    assert_eq!(rig.install().exit, ExitCode::Ok);
    assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
    rig.next("1735", &needs_manifest());
    rig.set_auto("tier1");
    let before = rig.approvals();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    assert_eq!(rig.approvals(), before, "no approval made");
    assert!(matches!(
        upgrade_plan(&rig.cfg()).as_slice(),
        [(_, Upgrade::Skip("asks_more", _))]
    ));
    // Again: skipped before any call (no download, no audit line of an app.upgrade).
    std::fs::write(rig.root.join("pkgutil.log"), "").unwrap();
    rig.auto_upgrades();
    assert!(rig.lines_of("pkgutil.log").is_empty());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    // Positive control: the person's step.
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

/// An automatic upgrade to V that fails (here a red health check, rolled back) holds V: the next check skips it, with
/// no download and no stop. A new pin V2 is tried as usual; a person's upgrade clears the hold.
#[test]
fn a_failed_auto_upgrade_holds_its_version_and_a_new_pin_runs() {
    use bold_helperd::appfiles::held;
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell mes-extra").unwrap();
    std::fs::write(rig.root.join("rowstate-mes-extra"), "failed").unwrap();
    let extra = MANIFEST.replace(
        r#""run":["${package}/bin/hub","--cell"]}"#,
        r#""run":["${package}/bin/hub","--cell"]},
    {"id":"mes-extra","kind":"server","managed":"sup","expect":"up","run":["${package}/bin/hub","--extra"]}"#,
    );
    rig.next("1735", &extra);
    rig.set_auto("tier1");
    rig.auto_upgrades();
    assert_eq!(
        rig.installed_at(),
        ("1734".into(), "1734".into()),
        "rolled back"
    );
    assert_eq!(held(&rig.cfg(), "mes"), ["1735"]);
    assert!(rig.verify_apps().iter().any(|l| l.0 == "mes.auto_held"));
    // The next check: skipped before any call (no download, nothing stopped).
    std::fs::write(rig.root.join("pkgutil.log"), "").unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    assert!(matches!(
        upgrade_plan(&rig.cfg()).as_slice(),
        [(_, Upgrade::Skip("held", _))]
    ));
    rig.auto_upgrades();
    assert!(rig.lines_of("pkgutil.log").is_empty());
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    // Negative control: a new pin (1736, healthy) runs.
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell").unwrap();
    rig.next("1736", MANIFEST);
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
    // A person's upgrade clears the hold.
    rig.next("1737", MANIFEST);
    assert_eq!(rig.upgrade_as(Class::Root, true).exit, ExitCode::Ok);
    assert!(held(&rig.cfg(), "mes").is_empty());
}

// ── upgrade robustness (app-compat step 2) ───────────────────────────────────────────────────────

impl Rig {
    /// A simulated crash (`crash`) or panic of helperd at `point` of the next upgrade (`appjournal::test_die`).
    fn die_at(&self, point: &str, how: &str) {
        std::fs::create_dir_all(self.state().join("apps")).unwrap();
        std::fs::write(
            self.state().join("apps/mes.test-die-at"),
            format!("{point} {how}"),
        )
        .unwrap();
    }

    fn live(&self) {
        let _ = std::fs::remove_file(self.state().join("apps/mes.test-die-at"));
    }

    fn journal(&self) -> PathBuf {
        bold_helperd::appjournal::journal_path(&self.cfg(), "mes")
    }

    /// What the next start does (`update::start` calls it under the change lock).
    fn restart_recovery(&self) {
        let ctx = bold_helperd::Ctx::open(self.cfg()).unwrap();
        bold_helperd::apprecover::recover(&ctx);
    }

    /// Every event file under `<state>/events`, one text.
    fn events_text(&self) -> String {
        fn walk(d: &Path, out: &mut String) {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if let Ok(t) = std::fs::read_to_string(&p) {
                    out.push_str(&t);
                }
            }
        }
        let mut out = String::new();
        walk(&self.state().join("events"), &mut out);
        out
    }

    fn failed_of(r: &Response) -> String {
        r.envelope
            .data
            .as_ref()
            .and_then(|d| d.str_of("failed"))
            .unwrap_or_default()
    }
}

/// Crash recovery: helperd dies part way through an upgrade (after the old rows stopped, the receipts and the
/// registry moved to the new version). The journal is left; while it is open another upgrade is refused and verify
/// says so; the next start replays it: the old version runs again, the new dir is gone, the version waits (back-off),
/// and an `update.step` event (`step: app-recover`) says what happened. A crash at the soak is rolled back too; one after the commit only
/// finishes the clean-up. A panic (helperd lives on) is rolled back at once. Negative control: no crash, no journal.
#[test]
fn an_upgrade_cut_off_by_a_crash_is_rolled_back_at_the_next_start() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    for point in ["registry", "soak"] {
        rig.die_at(point, "crash");
        let r = rig.upgrade_as(Class::Root, true);
        assert_eq!(
            r.exit,
            ExitCode::Internal,
            "{point}: {:?}",
            r.envelope.error
        );
        assert!(rig.journal().exists(), "{point}");
        assert_eq!(rig.installed_at().1, "1735", "{point}: cut off half way");
        rig.live();
        // While the journal is open, no new upgrade begins; verify shows it.
        let r = rig.upgrade_as(Class::Root, true);
        assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope.error);
        assert!(rig
            .verify_apps()
            .iter()
            .any(|l| l.0 == "mes.upgrade_open" && l.2.ends_with("1734 -> 1735") && l.3));
        std::fs::write(rig.root.join("sup.log"), "").unwrap();
        rig.restart_recovery();
        assert!(!rig.journal().exists(), "{point}");
        assert_eq!(
            rig.installed_at(),
            ("1734".into(), "1734".into()),
            "{point}"
        );
        assert!(
            rig.comp("1734").is_dir() && !rig.comp("1735").exists(),
            "{point}"
        );
        let sup = rig.lines_of("sup.log");
        assert!(
            sup.contains(&"start mes-hub".to_string()),
            "{point}: {sup:?}"
        );
        assert_eq!(
            bold_helperd::channel::backoff(&rig.cfg(), "mes"),
            ["1735"],
            "{point}: a crash does not loop"
        );
        let ev = rig.events_text();
        assert!(
            ev.lines().any(|l| l.contains("\"id\":\"update.step\"")
                && l.contains("\"step\":\"app-recover\"")
                && l.contains("\"outcome\":\"restored\"")),
            "{point}"
        );
        bold_helperd::channel::clear_backoff(&rig.cfg(), "mes");
    }
    // Past the commit: the restart only removes the old dir.
    rig.die_at("commit", "crash");
    assert_eq!(rig.upgrade_as(Class::Root, true).exit, ExitCode::Internal);
    // The staged record that a person approved, as the crash leaves it.
    let staged = bold_helperd::appjournal::staged_path(&rig.cfg(), "mes");
    std::fs::write(&staged, "{}").unwrap();
    rig.live();
    assert!(rig.comp("1734").is_dir());
    rig.restart_recovery();
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert!(!rig.comp("1734").exists() && rig.comp("1735").is_dir());
    assert!(!staged.exists(), "the next call would ask a person again");
    // A panic: helperd lives on, and the journal is replayed at once.
    rig.next("1736", MANIFEST);
    rig.die_at("registry", "panic");
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope.error);
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    rig.live();
    // Negative control: no crash, no journal left, the new version runs.
    bold_helperd::channel::clear_backoff(&rig.cfg(), "mes");
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
    // A journal that is not the state root owner's 0600 file is not replayed, and stays for a person.
    std::fs::write(rig.journal(), r#"{"app":"mes","undo":[]}"#).unwrap();
    std::fs::set_permissions(rig.journal(), std::fs::Permissions::from_mode(0o644)).unwrap();
    rig.restart_recovery();
    assert!(rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
}

/// helperd dies in an install, before the receipt (the rows already run) and after it. The next start takes everything
/// out again. Before 2026-12-24 the rows ran on with no receipt, and `app.remove` answered "not installed". The same
/// install again, before any restart, does it too and then installs.
#[test]
fn an_install_cut_off_by_a_crash_is_taken_out_at_the_next_start() {
    let rig = Rig::new();
    let frag = rig.state().join("registry/registry.d/app-mes.json");
    let journal = rig.state().join("apps/mes.install-open.json");
    let receipt = rig.state().join("receipts/app-mes.json");
    for point in ["started", "receipt"] {
        rig.die_at(point, "crash");
        assert_eq!(rig.install().exit, ExitCode::Internal, "{point}");
        rig.live();
        assert!(frag.exists() && journal.exists(), "{point}");
        assert_eq!(receipt.exists(), point == "receipt");
        rig.restart_recovery();
        assert!(!journal.exists(), "{point}");
        assert!(!frag.exists() && !receipt.exists(), "{point}");
        assert!(!rig.comp("1734").exists(), "{point}");
        assert!(
            !rig.read("registry/registry.json").contains("mes-hub"),
            "{point}"
        );
    }
    assert_eq!(recover_events(&rig, "restored"), 2);
    rig.die_at("receipt", "crash");
    assert_eq!(rig.install().exit, ExitCode::Internal);
    rig.live();
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(r.envelope.changed, "a whole install, not already_installed");
    assert!(!journal.exists() && receipt.exists());
    // An old journal that a later install outlived (a release that does not read it): the app stays.
    std::fs::write(
        &journal,
        r#"{"v":1,"kind":"install","app":"mes","txn":"t-old","phase":"steps","undo":[]}"#,
    )
    .unwrap();
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o600)).unwrap();
    rig.restart_recovery();
    assert!(!journal.exists() && receipt.exists() && rig.comp("1734").exists());
    assert_eq!(recover_events(&rig, "superseded"), 1);
}

/// Data that a cut-off install left and that its undo may not delete (here a folder with no write right; on a Mac the
/// session row's files) stays, and does not block the next install.
#[test]
fn an_install_goes_on_over_data_that_its_undo_could_not_delete() {
    let rig = Rig::session();
    rig.die_at("receipt", "crash");
    assert_eq!(rig.install().exit, ExitCode::Internal);
    rig.live();
    let sub = rig.data().join("cell/sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("disk.img"), "x").unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o500)).unwrap();
    rig.restart_recovery();
    assert!(!rig.state().join("apps/mes.install-open.json").exists());
    assert!(rig.events_text().contains("undo_problems"));
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(sub.join("disk.img").exists());
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// The `committed` line could not be written (a full disk; here the journal's folder is read-only after the soak), and
/// the Mac stops before the journal is gone. The next start reads `soak` and rolls back, so the old version's dir must
/// still be there. Before 2026-12-22 the upgrade did not look at that write and removed the dir.
#[test]
fn the_old_dir_stays_when_the_commit_could_not_be_written() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    let apps = rig.state().join("apps");
    // The second health check asks the supervisor after the soak and before `committed`: the fake one shuts the folder.
    std::fs::write(
        rig.root.join("on-status"),
        format!(
            "grep -q '\"phase\":\"soak\"' '{}' 2>/dev/null && chmod 555 '{}'\n",
            rig.journal().display(),
            apps.display()
        ),
    )
    .unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    std::fs::remove_file(rig.root.join("on-status")).unwrap();
    let shut = std::fs::metadata(&apps).unwrap().permissions().mode() & 0o777;
    std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(shut, 0o555, "the folder was never shut");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let left = std::fs::read_to_string(rig.journal()).unwrap();
    assert!(left.contains("\"phase\":\"soak\""), "{left}");
    let old = data_str(&r, "old_component");
    assert!(rig.comp("1734").is_dir(), "the old dir is gone: {old}");
    assert!(old.starts_with("kept: "), "{old}");
    // The next start: whole again on the old version.
    rig.restart_recovery();
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(rig.comp("1734").join("Payload/bin/hub").is_file());
}

/// What verify says of the open journal: (want, got, ok).
fn open_line(rig: &Rig) -> Option<(String, String, bool)> {
    rig.verify_apps()
        .into_iter()
        .find(|l| l.0 == "mes.upgrade_open")
        .map(|l| (l.1, l.2, l.3))
}

fn recover_events(rig: &Rig, outcome: &str) -> usize {
    rig.events_text()
        .lines()
        .filter(|l| {
            l.contains("\"step\":\"app-recover\"")
                && l.contains(&format!("\"outcome\":\"{outcome}\""))
        })
        .count()
}

/// A replay whose undo fails keeps its journal (before 2026-12-21 it was deleted, and the app stayed stopped with
/// nothing left to try): verify is red, the app's start and upgrade are refused, the same problem again is no new
/// event, and a later try, once the supervisor takes the reload, finishes: the old version runs and the line is gone.
#[test]
fn a_replay_that_could_not_finish_keeps_its_journal_and_a_later_try_completes_it() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    rig.die_at("registry", "crash");
    assert_eq!(rig.upgrade_as(Class::Root, true).exit, ExitCode::Internal);
    rig.live();
    assert!(open_line(&rig).unwrap().2, "not tried yet: info");
    std::fs::write(rig.root.join("no-reload"), "").unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    rig.restart_recovery();
    assert!(rig.journal().exists(), "a partial undo keeps its journal");
    let (want, _, ok) = open_line(&rig).unwrap();
    assert_eq!((want.as_str(), ok), ("closed", false));
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("start")));
    assert_eq!(recover_events(&rig, "partial"), 1);
    assert!(bold_helperd::channel::backoff(&rig.cfg(), "mes").is_empty());
    for r in [rig.owner("app.start"), rig.upgrade_as(Class::Root, true)] {
        assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope.error);
        assert!(r.envelope.error.unwrap().contains("still open"));
    }
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(rig.journal().exists());
    assert_eq!(
        recover_events(&rig, "partial"),
        1,
        "the same problem is no new event"
    );
    std::fs::remove_file(rig.root.join("no-reload")).unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(!rig.journal().exists());
    assert_eq!(open_line(&rig), None);
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(rig.comp("1734").is_dir() && !rig.comp("1735").exists());
    let sup = rig.lines_of("sup.log");
    let at = |x: &str| sup.iter().rposition(|l| l.starts_with(x));
    assert!(
        at("start mes-hub") > at("reload"),
        "the old rows start after the reload: {sup:?}"
    );
    assert_eq!(recover_events(&rig, "restored"), 1);
    assert_eq!(bold_helperd::channel::backoff(&rig.cfg(), "mes"), ["1735"]);
}

/// A supervisor that does not answer: nothing is undone and the journal keeps every entry (before, the replay ran
/// without it, the old rows stayed stopped and the journal was deleted). Once it answers, a later try finishes.
#[test]
fn nothing_is_replayed_while_the_supervisor_does_not_answer() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    rig.die_at("soak", "crash");
    assert_eq!(rig.upgrade_as(Class::Root, true).exit, ExitCode::Internal);
    rig.live();
    let undo = |rig: &Rig| {
        let doc = std::fs::read_to_string(rig.journal()).unwrap();
        let list = bold_proto::json::parse(&doc).unwrap();
        bold_proto::json::to_string(list.field("undo").unwrap())
    };
    let before = undo(&rig);
    std::fs::write(rig.root.join("sup-down"), "").unwrap();
    rig.restart_recovery();
    assert_eq!(undo(&rig), before, "every entry is still there");
    assert_eq!(rig.installed_at().1, "1735", "nothing was undone");
    assert!(!open_line(&rig).unwrap().2);
    assert_eq!(recover_events(&rig, "waiting"), 1);
    std::fs::remove_file(rig.root.join("sup-down")).unwrap();
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(rig
        .lines_of("sup.log")
        .contains(&"start mes-hub".to_string()));
}

/// A person stops a row in the soak, and the supervisor does not answer when the rollback starts: which rows are held is
/// not known, so nothing is undone yet. The try that finishes the rollback reads it, and the row stays stopped.
#[test]
fn a_row_stopped_in_the_soak_stays_stopped_when_the_rollback_waits_for_the_supervisor() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    let root = rig.root.display();
    rig.in_soak(&format!(
        "touch '{root}/held-mes-hub' '{root}/sup-down'; exit 1"
    ));
    let r = rig.upgrade_as(Class::Root, true);
    assert!(rig.soaked(), "no soak: {:?}", r.envelope.error);
    assert_eq!(Rig::failed_of(&r), "soak", "{:?}", r.envelope.error);
    assert_eq!(data_str(&r, "outcome"), "partial");
    assert!(rig.journal().exists());
    std::fs::remove_file(rig.root.join("sup-down")).unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    let sup = rig.lines_of("sup.log");
    assert!(!sup.contains(&"start mes-hub".to_string()), "{sup:?}");
    assert!(sup.contains(&"start mes-cell".to_string()), "{sup:?}");
}

/// A damaged `desired.json` ends an install before that file is touched: the install is undone whole, no journal stays
/// open, and the file is there for a person to repair.
#[test]
fn an_install_with_a_damaged_desired_file_is_undone_and_keeps_the_file() {
    let rig = Rig::new();
    let path = rig.state().join("config/desired.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bad = r#"{"v":1,"apps":{"other":{"state":"stopped"}"#;
    std::fs::write(&path, bad).unwrap();
    let r = rig.install();
    assert_eq!(Rig::failed_of(&r), "desired", "{:?}", r.envelope);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
    assert!(!rig.state().join("receipts/app-mes.json").exists());
    assert!(!bold_helperd::appjournal::install_journal_path(&rig.cfg(), "mes").exists());
}

/// While an `app.stop` of the app runs (it holds only the app's lock), a try of its open journal waits: it would start
/// the rows again, because the stop is recorded last.
#[test]
fn a_try_of_an_open_journal_waits_for_a_stop_of_the_same_app() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    rig.die_at("soak", "crash");
    assert_eq!(rig.upgrade_as(Class::Root, true).exit, ExitCode::Internal);
    rig.live();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    let stop = ctx.try_app_lock("mes", "t_stop", "app.stop").unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(rig.journal().exists());
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("start")));
    drop(stop);
    bold_helperd::apprecover::retry(&ctx);
    assert!(!rig.journal().exists());
    assert!(ctx.app_holder("mes").is_none(), "the try frees the lock");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
}

/// A step that fails while helperd lives, with a rollback that cannot finish: the journal stays there too. The
/// owner's `app.stop` meanwhile stands: the try that completes the rollback does not start the app. No crash
/// back-off: the failure was the call's answer.
#[test]
fn a_failed_upgrade_with_a_partial_rollback_keeps_its_journal_and_a_stop_stands() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    std::fs::write(rig.root.join("no-reload"), "").unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(Rig::failed_of(&r), "registry", "{:?}", r.envelope.error);
    let outcome = r.envelope.data.as_ref().and_then(|d| d.str_of("outcome"));
    assert_eq!(outcome.as_deref(), Some("partial"));
    assert!(rig.journal().exists());
    assert!(!open_line(&rig).unwrap().2);
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    let r = rig.owner("app.stop");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    std::fs::remove_file(rig.root.join("no-reload")).unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(!rig.journal().exists());
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("start")));
    assert!(bold_helperd::channel::backoff(&rig.cfg(), "mes").is_empty());
}

/// `app.remove` ends an open upgrade: the journal goes with the app, and no later try brings the app back.
#[test]
fn a_remove_ends_an_open_upgrade_and_no_later_try_brings_the_app_back() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    std::fs::write(rig.root.join("no-reload"), "").unwrap();
    rig.upgrade_as(Class::Root, true);
    assert!(rig.journal().exists());
    std::fs::remove_file(rig.root.join("no-reload")).unwrap();
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("mes")), ("purge", b(false))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.journal().exists());
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    bold_helperd::apprecover::recover(&ctx);
    assert!(!rig.state().join("receipts/app-mes.json").exists());
}

/// Removing a moved app: its data goes back to `_boldsvc` before anything is deleted and before its pool user is freed
/// (freeing gives what is left in the data to root). When it cannot go back, the remove stops with the receipt, the
/// data and the user as they are, and a later one finishes. Here the receipt names no user to take it back from.
#[test]
fn a_remove_stops_before_the_user_is_freed_when_the_data_cannot_go_back() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    let path = rig.state().join("receipts/app-mes.json");
    let good = std::fs::read_to_string(&path).unwrap();
    let mut rc = json::parse(&good).unwrap();
    rc.set("runs_as", s("pool"));
    let user = rc.field("user").cloned();
    rc.set("user", Value::Null);
    std::fs::write(&path, json::to_string(&rc)).unwrap();
    let remove = || {
        let args = obj(vec![("app", s("mes")), ("purge", b(false))]);
        rig.call(Class::Root, true, "app.remove", args)
    };
    let r = remove();
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    assert!(r.envelope.error.unwrap().contains("did not go back"));
    assert!(path.exists() && rig.state().join("data/apps/mes").is_dir());
    assert!(rig.comp("1734").is_dir(), "the component stays too");
    // With its user in the receipt the same remove finishes.
    rc.set("user", user.expect("the install took a pool user"));
    std::fs::write(&path, json::to_string(&rc)).unwrap();
    let r = remove();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!path.exists() && rig.state().join("data/apps/mes").is_dir());
}

/// The soak: an app green at first that falls over within the soak is rolled back (`failed: soak`), and the old
/// component dir is still there while it soaks. Delayed convergence: rows that come up late, within the health wait,
/// pass; rows that stay down past it fail the first check. Negative control: rows that stay up pass the soak.
#[test]
fn an_upgrade_soaks_and_a_late_fall_rolls_back_while_a_slow_start_passes() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    // Green at first, then down in the soak; the old dir is seen meanwhile.
    rig.next("1735", MANIFEST);
    let root = rig.root.display();
    rig.in_soak(&format!(
        "[ -d '{}' ] && touch '{root}/seen-old'\nst=failed; echo $st > '{root}/rowstate'",
        rig.comp("1734").display()
    ));
    let r = rig.upgrade_as(Class::Root, true);
    assert!(rig.soaked(), "no soak: {:?}", r.envelope.error);
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    assert_eq!(Rig::failed_of(&r), "soak");
    assert!(
        rig.root.join("seen-old").exists(),
        "the old dir stays while it soaks"
    );
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(rig.comp("1734").is_dir() && !rig.comp("1735").exists());
    // Too late: still down when the wait ends, the first check fails. The rows stay down for the whole upgrade.
    std::fs::write(rig.root.join("rowstate"), "starting").unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::VerifyFailed);
    assert_eq!(Rig::failed_of(&r), "health");
    // Delayed convergence: after the upgrade started the last row, three checks still read `starting`, then the rows are
    // up. The checks are counted, not timed.
    let rig = Rig::new().patient();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    std::fs::write(rig.root.join("rowstate"), "starting").unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    std::fs::write(
        rig.root.join("on-status"),
        format!(
            "if grep -q '^start mes-cell' '{0}/sup.log'; then\necho \"$st\" >> '{0}/late'\n[ \"$(grep -c starting '{0}/late')\" = 3 ] && echo running > '{0}/rowstate'\nfi\n",
            rig.root.display()
        ),
    )
    .unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let seen = rig.lines_of("late");
    assert_eq!(&seen[..4], ["starting", "starting", "starting", "running"]);
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .and_then(|d| d.str_of("old_component"))
            .as_deref(),
        Some("removed")
    );
}

/// A skipped-release jump: a box that missed releases moves from its version straight to the newest, by the release
/// pin (1734 to 1737) and by the channel (1737 to 1740, the feed offering only the newest, as the Mes publisher
/// does), with one switch each and the old dir gone after the soak.
#[test]
fn a_box_that_missed_releases_jumps_straight_to_the_newest() {
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1737", MANIFEST);
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.installed_at(), ("1737".into(), "1737".into()));
    assert!(!rig.comp("1734").exists());
    let stops = rig
        .lines_of("sup.log")
        .iter()
        .filter(|l| *l == "stop mes-hub")
        .count();
    assert_eq!(stops, 1, "one switch");
    // The channel: only 1740 is listed; 1738 and 1739 never reach the box.
    rig.pin_channel("1737");
    rig.set_auto("tier1");
    rig.channel_tree("1740", "1740");
    rig.channel_feed(&["1740"], &[], 60, 13);
    rig.tick();
    assert_eq!(rig.installed_at(), ("1740".into(), "1740".into()));
    assert!(!rig.comp("1737").exists());
    rig.tick();
    assert_eq!(rig.channel_label(), "current");
}

// ── a channel (`channel.rs`) ─────────────────────────────────────────────────────────────────────

const CHANNEL_TOKEN: &str = "mft_0123456789abcdefABCDEF";

/// The SHA-256 (lowercase hex) of a token's bytes: what a component feed lists to name the box that holds it.
fn token_hash(token: &str) -> String {
    bold_helperd::crypto::hex(&bold_helperd::crypto::sha256(token.as_bytes()))
}

impl Rig {
    /// The pin at `version` with `auth` and a channel (floor 1734, 14 days); the vault's `mes-feed`; a curl that serves
    /// `<root>/cfeed.json` and its `.sig` for the channel path, else the pkg (exit 22 when the file is missing, or
    /// for the pkg when `<root>/blob.fail` exists), and logs each URL to `<root>/curl.log`.
    fn pin_channel(&self, version: &str) {
        let pkg = self.root.join("payload.pkg");
        let (size, sha) = (std::fs::metadata(&pkg).unwrap().len(), sha256_hex(&pkg));
        std::fs::write(
            self.root.join("catalog/components.json"),
            format!(
                r#"{{"format":1,"components":{{"mes":{{"version":"{version}","url":"/v1/blob/{sha}",
                "sha256":"{sha}","size":{size},"team_id":"{TEAM}","archive":"pkg","exe":"Payload/bin/hub","license":"Proprietary",
                "auth":"mes-feed","channel":{{"path":"/v1/component/mes/feed.json","min_version":"1734","max_days":14}}}}}}}}"#
            ),
        )
        .unwrap();
        let dir = self.state().join("vault");
        std::fs::create_dir_all(&dir).unwrap();
        self.feed_secret("");
        let r = self.root.display();
        script(
            &self.root.join("fake-curl"),
            &format!("out=''\nfor a; do url=\"$a\"; done\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\necho \"$url\" >> '{r}/curl.log'\ncase \"$url\" in\n  */v1/component/mes/feed.json.sig) src='{r}/cfeed.json.sig';;\n  */v1/component/mes/feed.json) src='{r}/cfeed.json';;\n  *) [ -e '{r}/blob.fail' ] && exit 22; src='{r}/payload.pkg';;\nesac\n[ -e \"$src\" ] || exit 22\ncp \"$src\" \"$out\"\n"),
        );
    }

    /// The pkg tree at `version`, its `PackageInfo` saying `info_version` (the release pin is not moved).
    fn channel_tree(&self, version: &str, info_version: &str) {
        self.flat_tree(
            "Payload",
            "com.startmes.box",
            &at_version(MANIFEST, version),
        );
        let p = self.root.join("pkgtree/PackageInfo");
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            t.replace(r#"version="1734""#, &format!(r#"version="{info_version}""#)),
        )
        .unwrap();
    }

    /// The first install of a channel app whose signed feed offers only the pin, 1734.
    fn install_from_channel(&self) {
        self.channel_feed(&["1734"], &[], 3600, 13);
        let r = self.install();
        assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    }

    /// The vault's `mes-feed` with `extra` JSON members after the token (for example `,"box":"box-1"`).
    fn feed_secret(&self, extra: &str) {
        let rec = obj(vec![
            ("v", json::n(1.0)),
            ("name", s("mes-feed")),
            ("mode", s("inject")),
            (
                "value",
                s(&format!(
                    r#"{{"base":"https://feed.example.invalid","token":"{CHANNEL_TOKEN}"{extra}}}"#
                )),
            ),
            ("created", s("2026-12-19T00:00:00Z")),
            ("rotated", Value::Null),
            ("grants", json::arr(vec![])),
            ("previous", Value::Null),
            ("weak", b(false)),
        ]);
        std::fs::write(
            self.state().join("vault/mes-feed.json"),
            json::to_string(&rec),
        )
        .unwrap();
    }

    /// The component feed offering `versions` (all the bytes of `<root>/payload.pkg`), generated `ago` seconds before
    /// now and valid `days`, for box `box-1` and this box's token, signed ad hoc.
    fn channel_feed(&self, versions: &[&str], withdrawn: &[&str], ago: i64, days: i64) {
        let ours = format!(
            r#""box":"box-1","token_sha256":["{}"],"#,
            token_hash(CHANNEL_TOKEN)
        );
        self.channel_feed_bound(versions, withdrawn, ago, days, &ours);
    }

    /// `channel_feed` with `binding` (the `box` and `token_sha256` members, each followed by a comma) as given.
    fn channel_feed_bound(
        &self,
        versions: &[&str],
        withdrawn: &[&str],
        ago: i64,
        days: i64,
        binding: &str,
    ) {
        let pkg = self.root.join("payload.pkg");
        let (size, sha) = (std::fs::metadata(&pkg).unwrap().len(), sha256_hex(&pkg));
        let rel: Vec<String> = versions
            .iter()
            .map(|v| {
                format!(
                    r#"{{"version":"{v}","url":"/v1/blob/{sha}","sha256":"{sha}","size":{size}}}"#
                )
            })
            .collect();
        let w: Vec<String> = withdrawn.iter().map(|v| format!("\"{v}\"")).collect();
        let g = bold_proto::time::now_ms() / 1000 - ago;
        let feed = self.root.join("cfeed.json");
        std::fs::write(
            &feed,
            format!(
                r#"{{"format":"boldos.component-feed/1","component":"mes",{binding}"generated_at":{g},"expires_at":{},"releases":[{}],"withdrawn":[{}]}}"#,
                g + days * 86_400,
                rel.join(","),
                w.join(",")
            ),
        )
        .unwrap();
        let sig = self.root.join("cfeed.json.sig");
        let _ = std::fs::remove_file(&sig);
        let o = std::process::Command::new("/usr/bin/codesign")
            .args(["-s", "-", "-i", FEED_ID, "--detached"])
            .arg(&sig)
            .arg(&feed)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// One tick of the update thread after its feed check: the channel checks, then the automatic upgrades.
    fn tick(&self) {
        self.tick_as(self.cfg());
    }

    /// The config of a Mac that checks its feed once a day, the default.
    fn daily(&self) -> Config {
        let mut cfg = self.cfg();
        cfg.update_every = Some(Duration::from_secs(24 * 3600));
        cfg
    }

    fn tick_as(&self, cfg: Config) {
        let ctx = bold_helperd::Ctx::open(cfg).unwrap();
        bold_helperd::channel::check_all(&ctx);
        let call = |verb: &str, args: Value| bold_helperd::dispatch::handle_auto(&ctx, verb, args);
        bold_helperd::auto::upgrades(&ctx, &call);
    }

    /// The back-off time of these `versions` ended a moment ago.
    fn end_waits(&self, versions: &[&str]) {
        let p = bold_helperd::channel::backoff_path(&self.cfg(), "mes");
        let mut v = json::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let over = json::n((bold_proto::time::now_ms() - 1) as f64);
        let end = |mut e: Value| {
            if versions.contains(&e.str_of("version").unwrap().as_str()) {
                e.set("until_ms", over.clone());
            }
            e
        };
        let all = v.get("versions").and_then(Value::as_arr).unwrap().to_vec();
        v.set("versions", json::arr(all.into_iter().map(end).collect()));
        std::fs::write(&p, json::to_string(&end(v))).unwrap();
    }

    fn channel_label(&self) -> String {
        json::parse(&self.read("apps/mes.channel.json"))
            .unwrap()
            .str_of("label")
            .unwrap_or_default()
    }
}

/// A channel moves the pin without a release: a feed whose bytes changed after signing is refused (nothing is
/// downloaded); the signed one is taken by the automatic upgrade; an unchanged feed is not checked again; and a
/// channel component never moves down to the release's lower pin, automatically or by a person.
#[test]
fn a_signed_channel_offer_upgrades_without_a_release_and_never_moves_down() {
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    rig.pin_channel("1734");
    // The install's fresh check finds no feed: it stops, and never takes the release's pin in silence.
    let r = rig.install();
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope);
    assert_eq!(failed_check(&r), "channel");
    assert!(!rig.comp("1734").exists());
    // A feed that offers nothing above the pin: the pin is installed.
    rig.install_from_channel();
    std::fs::remove_file(rig.root.join("cfeed.json")).unwrap();
    rig.tick();
    assert_eq!(rig.channel_label(), "blocked(feed_unreachable)");
    assert!(rig
        .verify_apps()
        .iter()
        .any(|l| l.0 == "mes.channel" && l.2 == "blocked(feed_unreachable)" && l.3));
    rig.set_auto("tier1");
    rig.channel_tree("1735", "1735");
    rig.channel_feed(&["1735"], &[], 60, 13);
    // Changed after signing: refused, no offer, no download.
    let feed = rig.root.join("cfeed.json");
    let t = std::fs::read_to_string(&feed).unwrap();
    std::fs::write(&feed, t.replace("\"releases\"", " \"releases\"")).unwrap();
    std::fs::write(rig.root.join("curl.log"), "").unwrap();
    rig.tick();
    assert_eq!(rig.channel_label(), "blocked(feed_signature)");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(!rig
        .lines_of("curl.log")
        .iter()
        .any(|l| l.contains("/v1/blob/")));
    // Negative control: the signed feed is taken. The release's own pin is unchanged.
    rig.channel_feed(&["1735"], &[], 60, 13);
    rig.tick();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    let cat = bold_helperd::appcatalog::load_release(&rig.cfg()).unwrap();
    assert_eq!(cat.comps[0].version, "1734");
    // Before the next check too, verify says that the offer runs.
    assert!(rig
        .verify_apps()
        .iter()
        .any(|l| l.0 == "mes.channel" && l.2 == "current 1735"));
    // The same bytes again: one GET, no .sig, and the state is current.
    std::fs::write(rig.root.join("curl.log"), "").unwrap();
    rig.tick();
    assert_eq!(
        rig.lines_of("curl.log").len(),
        1,
        "{:?}",
        rig.lines_of("curl.log")
    );
    assert_eq!(rig.channel_label(), "current");
    // An app reads here if its Mac updates itself.
    let st = json::parse(&rig.read("apps/mes.channel.json")).unwrap();
    let auto = json::to_string(st.field("auto").unwrap());
    assert_eq!(auto, r#"{"update":"off","apps":"tier1"}"#);
    // An expired check leaves the release's pin (1734) under what runs: never down.
    std::fs::remove_file(rig.root.join("cfeed.json")).unwrap();
    rig.tick();
    assert!(matches!(
        upgrade_plan(&rig.cfg()).as_slice(),
        [(_, Upgrade::Skip("newer_installed", _))]
    ));
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .and_then(|d| d.str_of("state"))
            .as_deref(),
        Some("newer_installed")
    );
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

/// `min_boldos` (step 1 of the app-compat lane): a release that needs a newer BoldOS than this one is skipped, never
/// held and never downloaded; the box says what it waits for (the status, the verify line, a person's upgrade). A key
/// this BoldOS does not know, in such a release, refuses nothing. A release at or below this BoldOS installs. After a
/// committed BoldOS update the channel is checked again before the automatic upgrades (`auto::after_switch`), so the
/// skipped offer is read fresh. A stored offer whose `min_boldos` is above this BoldOS (a rollback to an older one)
/// is not laid over the pin.
#[test]
fn a_release_that_needs_a_newer_boldos_is_skipped_never_held_and_checked_again_after_an_update() {
    use bold_helperd::appfiles::held;
    use bold_helperd::auto::upgrade_plan;
    let running = bold_helperd::VERSION;
    let rig = Rig::new();
    rig.pin_channel("1734");
    rig.install_from_channel();
    rig.set_auto("tier1");
    rig.channel_tree("1735", "1735");
    let needs = |ver: &str, min: &str, extra: &str| {
        let feed = rig.root.join("cfeed.json");
        let t = std::fs::read_to_string(&feed).unwrap();
        let t = t.replace(
            &format!(r#""version":"{ver}","url""#),
            &format!(r#""version":"{ver}","min_boldos":"{min}"{extra},"url""#),
        );
        std::fs::write(&feed, t).unwrap();
        let sig = rig.root.join("cfeed.json.sig");
        let _ = std::fs::remove_file(&sig);
        let o = std::process::Command::new("/usr/bin/codesign")
            .args(["-s", "-", "-i", FEED_ID, "--detached"])
            .arg(&sig)
            .arg(&feed)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    // 1735 needs a BoldOS far ahead, and carries a key this BoldOS does not know.
    rig.channel_feed(&["1735"], &[], 60, 13);
    needs("1735", "99.0.0", r#","needs_gpu":true"#);
    std::fs::write(rig.root.join("curl.log"), "").unwrap();
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    rig.tick();
    assert_eq!(rig.channel_label(), "available 1735 (needs BoldOS 99.0.0)");
    let st = json::parse(&rig.read("apps/mes.channel.json")).unwrap();
    assert_eq!(st.str_of("state").as_deref(), Some("waiting"));
    assert!(st.field("offered").is_none());
    assert_eq!(
        st.field("waiting")
            .and_then(|w| w.str_of("min_boldos"))
            .as_deref(),
        Some("99.0.0")
    );
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(held(&rig.cfg(), "mes").is_empty(), "skipped, never held");
    assert!(!rig
        .lines_of("curl.log")
        .iter()
        .any(|l| l.contains("/v1/blob/")));
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    assert!(upgrade_plan(&rig.cfg()).is_empty());
    assert!(rig
        .verify_apps()
        .iter()
        .any(|l| l.0 == "mes.channel" && l.2 == "available 1735 (needs BoldOS 99.0.0)" && l.3));
    // A person's upgrade says what it waits for and changes nothing.
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let why = r
        .envelope
        .data
        .as_ref()
        .and_then(|d| d.str_of("why"))
        .unwrap_or_default();
    assert!(why.contains("1735 needs BoldOS 99.0.0"), "{why}");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    // Negative control: min_boldos at this BoldOS installs. A newer release above it waits and is said beside it.
    rig.channel_tree("1735", "1735");
    rig.channel_feed(&["1735", "1736"], &[], 30, 13);
    needs("1735", running, "");
    needs("1736", "99.0.0", "");
    rig.tick();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert!(rig
        .verify_apps()
        .iter()
        .any(|l| l.0 == "mes.channel" && l.2 == "available 1736 (needs BoldOS 99.0.0)"));
    rig.tick();
    assert_eq!(rig.channel_label(), "available 1736 (needs BoldOS 99.0.0)");
    // After a committed BoldOS update the channel is read fresh before the upgrades: the vendor's 1736 now fits.
    rig.channel_tree("1736", "1736");
    rig.channel_feed(&["1736"], &[], 0, 13);
    needs("1736", running, "");
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    let status = bold_helperd::update_status::status_path(&rig.cfg());
    std::fs::create_dir_all(status.parent().unwrap()).unwrap();
    std::fs::write(
        &status,
        r#"{"v":1,"last":{"mode":"update","from":"0.1.90","to":"0.1.91","result":"committed"}}"#,
    )
    .unwrap();
    let call = |verb: &str, args: Value| bold_helperd::dispatch::handle_auto(&ctx, verb, args);
    bold_helperd::auto::after_switch(&ctx, &call);
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
    // A stored offer above this BoldOS (written by a newer one before a rollback) is not laid over the pin.
    let p = rig.state().join("apps/mes.channel.json");
    let mut v = json::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
    v.set("state", s("available"));
    v.set(
        "offered",
        obj(vec![
            ("version", s("1737")),
            ("url", s(&format!("/v1/blob/{}", "a".repeat(64)))),
            ("sha256", s(&"a".repeat(64))),
            ("size", json::n(10.0)),
            ("min_boldos", s("99.0.0")),
        ]),
    );
    std::fs::write(&p, json::to_string(&v)).unwrap();
    let cat = bold_helperd::applookup::load(&rig.cfg()).unwrap();
    assert_eq!(cat.comps[0].version, "1734", "the pin, not the stored 1737");
    v.set(
        "offered",
        obj(vec![
            ("version", s("1737")),
            ("url", s(&format!("/v1/blob/{}", "a".repeat(64)))),
            ("sha256", s(&"a".repeat(64))),
            ("size", json::n(10.0)),
            ("min_boldos", s(running)),
        ]),
    );
    std::fs::write(&p, json::to_string(&v)).unwrap();
    let cat = bold_helperd::applookup::load(&rig.cfg()).unwrap();
    assert_eq!(
        cat.comps[0].version, "1737",
        "negative control: a fitting stored offer is laid over"
    );
}

/// What a channel refuses or skips: a withdrawn version, a feed older than the last accepted, an expired feed, and a
/// pkg whose signed PackageInfo names another version (held: not downloaded and not stopped again). A download that
/// fails goes into back-off, not the held list; a person's upgrade clears both and checks fresh.
#[test]
fn a_channel_skips_withdrawn_old_and_expired_feeds_and_holds_a_relabelled_pkg() {
    use bold_helperd::appfiles::held;
    use bold_helperd::auto::upgrade_plan;
    let rig = Rig::new();
    rig.pin_channel("1734");
    rig.install_from_channel();
    rig.set_auto("tier1");
    rig.channel_tree("1735", "1735");
    rig.channel_feed(&["1735"], &["1735"], 60, 13);
    rig.tick();
    assert_eq!(rig.channel_label(), "current", "withdrawn");
    rig.channel_feed(&["1735"], &[], 3600, 13);
    rig.tick();
    assert_eq!(rig.channel_label(), "blocked(feed_rollback)");
    rig.channel_feed(&["1735"], &[], 15 * 86_400, 13);
    rig.tick();
    assert_eq!(rig.channel_label(), "blocked(feed_expired)");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    // An older signed pkg posing as 1735: refused before anything stops, and held.
    rig.channel_tree("1735", "1734");
    rig.channel_feed(&["1735"], &[], 0, 13);
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    rig.tick();
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert_eq!(held(&rig.cfg(), "mes"), ["1735"]);
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    rig.tick();
    assert_eq!(
        rig.channel_label(),
        "current",
        "the held version is not offered"
    );
    assert!(upgrade_plan(&rig.cfg()).is_empty());
    // A download that fails: back-off, not held.
    rig.channel_tree("1736", "1736");
    rig.channel_feed(&["1735", "1736"], &[], 0, 13);
    std::fs::write(rig.root.join("blob.fail"), "").unwrap();
    rig.tick();
    assert_eq!(bold_helperd::channel::backoff(&rig.cfg(), "mes"), ["1736"]);
    assert_eq!(held(&rig.cfg(), "mes"), ["1735"]);
    rig.tick();
    assert_eq!(rig.channel_label(), "current", "1736 waits");
    // A person's upgrade clears both and checks fresh: the top offer runs.
    std::fs::remove_file(rig.root.join("blob.fail")).unwrap();
    let r = rig.upgrade_as(Class::Root, true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
    assert!(held(&rig.cfg(), "mes").is_empty());
    assert!(bold_helperd::channel::backoff(&rig.cfg(), "mes").is_empty());
}

/// A channel offer that this Mac cannot take without a person (its memory is too small, the vault lacks its secret, or
/// its manifest asks for more) downloads once, and never keeps the app from a release's own lower pin.
#[test]
fn a_channel_offer_that_waits_for_a_person_downloads_once_and_leaves_the_pin() {
    for case in ["memory", "secrets", "asks_more"] {
        let rig = Rig::new();
        rig.room(16, 500);
        rig.catalog(NEEDS_APP);
        rig.pin_channel("1734");
        rig.install_from_channel();
        rig.set_auto("tier1");
        let offer = match case {
            "memory" => MANIFEST.replace(r#""memory_gb":12"#, r#""memory_gb":64"#),
            _ => needs_manifest(),
        };
        if case == "asks_more" {
            assert_eq!(rig.secret("secret.add", LICENCE).exit, ExitCode::Ok);
        }
        rig.flat_tree("Payload", "com.startmes.box", &at_version(&offer, "1740"));
        let info = rig.root.join("pkgtree/PackageInfo");
        let text = std::fs::read_to_string(&info).unwrap();
        std::fs::write(&info, text.replace("\"1734\"", "\"1740\"")).unwrap();
        rig.channel_feed(&["1740"], &[], 60, 13);
        std::fs::write(rig.root.join("curl.log"), "").unwrap();
        for _ in 0..3 {
            rig.tick();
        }
        assert_eq!(rig.installed_at().0, "1734", "{case}");
        let log = rig.lines_of("curl.log");
        let blobs = log.iter().filter(|l| l.contains("/v1/blob/")).count();
        assert_eq!(blobs, 1, "{case}: downloaded once");
        // Too little RAM does not pass by itself: held, not tried again after a wait.
        let held = bold_helperd::appfiles::held(&rig.cfg(), "mes");
        assert_eq!(held.contains(&"1740".to_string()), case == "memory");
        // A release whose own pin is between the two, and asks for nothing new.
        rig.channel_tree("1737", "1737");
        rig.pin_channel("1737");
        rig.tick();
        rig.tick();
        assert_eq!(rig.installed_at().0, "1737", "{case}: the lower pin");
    }
}

/// A low disk is a state of the moment: a version that needs more free space waits (1 h, then 6 h) and downloads once a
/// wait; when the disk is free again the same version is taken without a person, as a channel offer and as a plain pin.
#[test]
fn a_low_disk_puts_a_version_off_and_a_free_disk_takes_it_without_a_person() {
    use bold_helperd::appfiles::held;
    for plain in [false, true] {
        let rig = Rig::new();
        rig.room(16, 500);
        if plain {
            assert_eq!(rig.install().exit, ExitCode::Ok);
            rig.next("1740", MANIFEST);
        } else {
            rig.pin_channel("1734");
            rig.install_from_channel();
            rig.channel_tree("1740", "1740");
            rig.channel_feed(&["1740"], &[], 60, 13);
        }
        rig.set_auto("tier1");
        let until = || {
            let v = json::parse(&rig.read("apps/mes.backoff.json")).unwrap();
            v.get("until_ms").and_then(Value::as_i64).unwrap()
        };
        // MANIFEST needs 80 GB.
        rig.room(16, 50);
        for hours in [1, 6] {
            let before = bold_proto::time::now_ms();
            rig.tick();
            let wait = until() - before;
            assert!((0..60_000).contains(&(wait - hours * 3_600_000)), "{wait}");
            assert!(held(&rig.cfg(), "mes").is_empty(), "plain {plain}");
            assert_eq!(rig.installed_at().0, "1734");
            // While it waits nothing is tried, also with a free disk.
            rig.room(16, 500);
            rig.tick();
            assert_eq!(rig.installed_at().0, "1734", "plain {plain}: it waits");
            rig.room(16, 50);
            rig.end_waits(&["1740"]);
        }
        rig.room(16, 500);
        rig.tick();
        assert_eq!(rig.installed_at().0, "1740", "plain {plain}");
    }
}

/// The release pins 1737 between the 1740 of the channel and the 1734 that runs, and the disk is low for both. Both wait
/// side by side: each is downloaded once a wait and none is held. When the disk is free again the offer is taken with
/// no person: straight away when its wait ends first, or after the pin when the pin's wait ends first.
#[test]
fn a_low_disk_puts_an_offer_and_the_lower_pin_off_together_and_a_free_disk_takes_the_offer() {
    use bold_helperd::{appfiles::held, channel};
    for pin_first in [false, true] {
        let rig = Rig::new();
        rig.room(16, 500);
        rig.pin_channel("1734");
        rig.install_from_channel();
        rig.set_auto("tier1");
        rig.room(16, 50);
        let offer = |age| {
            rig.channel_tree("1740", "1740");
            rig.channel_feed(&["1740"], &[], age, 13);
        };
        let pin = || {
            rig.channel_tree("1737", "1737");
            rig.pin_channel("1737");
        };
        let blobs = || {
            let log = rig.lines_of("curl.log");
            log.iter().filter(|l| l.contains("/v1/blob/")).count()
        };
        std::fs::write(rig.root.join("curl.log"), "").unwrap();
        // The first wait (1 h) and the second (6 h): two downloads each, however many checks run.
        for (round, age) in [(1, 60), (2, 50)] {
            pin();
            offer(age);
            rig.tick();
            assert_eq!(channel::backoff(&rig.cfg(), "mes").last().unwrap(), "1740");
            pin();
            for _ in 0..4 {
                rig.tick();
            }
            assert_eq!(channel::backoff(&rig.cfg(), "mes"), ["1740", "1737"]);
            assert_eq!(blobs(), 2 * round, "one download a wait for each version");
            assert!(held(&rig.cfg(), "mes").is_empty());
            assert_eq!(rig.installed_at().0, "1734");
            let lines = rig.verify_apps();
            let line = lines.iter().find(|l| l.0 == "mes.channel").unwrap();
            assert!(line.2.ends_with("; backoff 1740, 1737"), "{}", line.2);
            if round == 1 {
                rig.end_waits(&["1740", "1737"]);
            }
        }
        rig.room(16, 500);
        if pin_first {
            rig.end_waits(&["1737"]);
            rig.tick();
            assert_eq!(rig.installed_at().0, "1737", "the pin, while 1740 waits");
        }
        offer(40);
        rig.tick();
        let now = if pin_first { "1737" } else { "1734" };
        assert_eq!(rig.installed_at().0, now, "1740 still waits");
        rig.end_waits(&["1740"]);
        rig.tick();
        assert_eq!(rig.installed_at().0, "1740", "pin first: {pin_first}");
    }
}

/// At the default interval (one check a day) every plain wait is over at the next check. So offers that hide a lower pin
/// wait past it: the next check takes the pin (here one that fits the low disk), also when the feed lists two offers, and
/// a later one takes the offer when the disk is free. An offer that hides no pin is tried at each daily check.
#[test]
fn at_one_check_a_day_an_offer_that_cannot_be_taken_does_not_keep_the_pin_away() {
    use bold_helperd::channel::{backoff, backoff_path};
    let rig = Rig::new();
    rig.room(16, 500);
    rig.pin_channel("1734");
    rig.install_from_channel();
    rig.set_auto("tier1");
    rig.room(16, 50);
    let hours = || {
        let v = json::parse(&rig.read("apps/mes.backoff.json")).unwrap();
        let until = v.get("until_ms").and_then(Value::as_i64).unwrap();
        (until - bold_proto::time::now_ms()) as f64 / 3_600_000.0
    };
    // A day passes: every wait ends 24 h sooner.
    let a_day = || {
        let p = backoff_path(&rig.cfg(), "mes");
        let mut v = json::parse(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let sooner = |mut e: Value| {
            let t = e.get("until_ms").and_then(Value::as_i64).unwrap();
            e.set("until_ms", json::n((t - 24 * 3_600_000) as f64));
            e
        };
        let all = v.get("versions").and_then(Value::as_arr).unwrap().to_vec();
        v.set("versions", json::arr(all.into_iter().map(sooner).collect()));
        std::fs::write(&p, json::to_string(&sooner(v))).unwrap();
    };
    let small = MANIFEST.replace(r#""disk_gb":80"#, r#""disk_gb":10"#);
    assert_ne!(small, MANIFEST);
    let pin = || {
        rig.channel_tree("1737", "1737");
        let text = at_version(&small, "1737");
        std::fs::write(rig.root.join("pkgtree/Payload/boldos.json"), text).unwrap();
        rig.pin_channel("1737");
    };
    pin();
    rig.channel_tree("1740", "1740");
    rig.channel_feed(&["1739", "1740"], &[], 60, 13);
    rig.tick_as(rig.daily());
    assert_eq!(backoff(&rig.daily(), "mes"), ["1740"]);
    assert!((24.5..=25.0).contains(&hours()), "{}", hours());
    a_day();
    pin();
    rig.tick_as(rig.daily());
    assert_eq!(rig.installed_at().0, "1737", "the pin, not 1739 or 1740");
    // No pin is hidden now: the plain wait, so each daily check tries the offer.
    a_day();
    rig.channel_tree("1740", "1740");
    rig.channel_feed(&["1740"], &[], 50, 13);
    rig.tick_as(rig.daily());
    assert_eq!(rig.installed_at().0, "1737");
    assert!((5.5..=6.0).contains(&hours()), "{}", hours());
    a_day();
    rig.room(16, 500);
    rig.tick_as(rig.daily());
    assert_eq!(rig.installed_at().0, "1740", "the disk is free");
}

/// The back-off file across BoldOS versions. A file of one version, from an older BoldOS, is that version's entry, and its
/// count goes on. The new file keeps the old fields for the newest entry, so an older BoldOS reads that one after a
/// downgrade; what it then writes (one version) is read again here. A broken file is no back-off.
#[test]
fn the_back_off_file_is_read_across_a_boldos_upgrade_and_downgrade() {
    use bold_helperd::channel::{back_off, backoff, backoff_path};
    let rig = Rig::new();
    let cfg = rig.cfg();
    let now = bold_proto::time::now_ms();
    let write = |text: &str| {
        std::fs::create_dir_all(rig.state().join("apps")).unwrap();
        std::fs::write(backoff_path(&cfg, "mes"), text).unwrap();
    };
    let old = |v: &str, until: i64| format!(r#"{{"version":"{v}","count":1,"until_ms":{until}}}"#);
    write(&old("1740", now + 60_000));
    assert_eq!(backoff(&cfg, "mes"), ["1740"]);
    write(&old("1740", now - 1));
    assert!(backoff(&cfg, "mes").is_empty(), "its time is over");
    // The second failure of 1740 waits 6 h, the first of 1737 waits 1 h.
    back_off(&cfg, "mes", "1740").unwrap();
    back_off(&cfg, "mes", "1737").unwrap();
    assert_eq!(backoff(&cfg, "mes"), ["1740", "1737"]);
    let v = json::parse(&rig.read("apps/mes.backoff.json")).unwrap();
    let hours = |v: &Value| (v.get("until_ms").and_then(Value::as_i64).unwrap() - now) / 3_600_000;
    let all = v.get("versions").and_then(Value::as_arr).unwrap();
    assert_eq!(all.iter().map(hours).collect::<Vec<_>>(), [6, 1]);
    // What an older BoldOS reads: these three fields.
    assert_eq!(v.str_of("version").as_deref(), Some("1737"));
    assert_eq!(v.get("count").and_then(Value::as_i64), Some(1));
    assert_eq!(hours(&v), 1);
    // An entry long past its time goes at the next write.
    let gone = old("1700", now - 3 * 24 * 3_600_000);
    let kept = old("1739", now - 3_600_000);
    write(&format!(r#"{{"versions":[{gone},{kept}]}}"#));
    back_off(&cfg, "mes", "1741").unwrap();
    let text = rig.read("apps/mes.backoff.json");
    assert!(!text.contains("1700") && text.contains("1739"), "{text}");
    // A clock that was far ahead: that wait would not end, so it does not count and goes at the next write. No number in
    // the file ends the update thread (a sum that overflows is a panic).
    for until in [now + 30 * 24 * 3_600_000, 9_007_199_254_740_991] {
        write(&old("1740", until));
        assert!(backoff(&cfg, "mes").is_empty(), "{until}");
        back_off(&cfg, "mes", "1741").unwrap();
        assert_eq!(backoff(&cfg, "mes"), ["1741"]);
        assert!(!rig.read("apps/mes.backoff.json").contains("1740"));
    }
    write(r#"{"version":"1740","count":9223372036854775807,"until_ms":-9223372036854775808}"#);
    back_off(&cfg, "mes", "1740").unwrap();
    assert_eq!(backoff(&cfg, "mes"), ["1740"]);
    for broken in ["", "[]", r#"{"versions":[{"version":"1740"}, 3]}"#] {
        write(broken);
        assert!(backoff(&cfg, "mes").is_empty(), "{broken}");
    }
}

/// The VM launcher exemption (review rounds 2 and 3): a row starts with no profile only when the signed catalogue names
/// it (`sandbox.vm_launcher`) and its run is exactly this release's `<bin>/boldos vm run [options] --` with the
/// catalogue's payload tool AND its arguments, word for word. A manifest row that only looks like one (another tool,
/// other arguments, a `--link`, a `boldos` from the payload, or no catalogue key) is wrapped. Only its run is exempt: a
/// command probe on a launcher row is refused. Verify reports the exempt row.
#[test]
fn only_the_catalogues_vm_launcher_row_starts_with_no_profile() {
    let vm_row = |run: &str| {
        MANIFEST.replace(
            r#""run":["${package}/bin/hub","--cell"]"#,
            &format!(r#""run":{run}"#),
        )
    };
    let launcher =
        r#"["${bin}/boldos","vm","run","--app","mes","--","${package}/bin/hub","--cell"]"#;
    let with_key = |cmd: &str| {
        APP.replace(
            r#""ports":[8495],"#,
            &format!(r#""ports":[8495],"sandbox":{{"vm_launcher":{{"mes-cell":{cmd}}}}},"#),
        )
    };
    let pinned = with_key(r#"["bin/hub","--cell"]"#);
    let cell_run = |rig: &Rig| -> Vec<String> {
        let frag = json::parse(&rig.read("registry/registry.d/app-mes.json")).unwrap();
        frag.field("rows")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .find(|r| r.str_of("id").as_deref() == Some("mes-cell"))
            .and_then(|r| r.field("run"))
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()
    };
    let cell_line = |rig: &Rig| {
        rig.verify_apps()
            .into_iter()
            .find(|l| l.0 == "sandbox.mes-cell")
            .map(|l| (l.2, l.3))
    };
    // (catalogue app, manifest run of mes-cell, what the install does)
    #[derive(PartialEq, Debug)]
    enum Want {
        Launcher,
        Wrapped,
        Refused,
    }
    let cases = [
        (pinned.clone(), launcher.to_string(), Want::Launcher),
        (APP.to_string(), launcher.to_string(), Want::Wrapped),
        (with_key(r#""bin/other""#), launcher.to_string(), Want::Wrapped),
        // The key pins the tool alone: the manifest's argument is not the catalogue's.
        (with_key(r#""bin/hub""#), launcher.to_string(), Want::Wrapped),
        // Another argument for the tool (it runs on the host), and an option of vm run that names a host path.
        (
            pinned.clone(),
            r#"["${bin}/boldos","vm","run","--","${package}/bin/hub","--cell","--dir=/Users"]"#.to_string(),
            Want::Wrapped,
        ),
        (
            pinned.clone(),
            r#"["${bin}/boldos","vm","run","--link","/tmp/x.sock","--","${package}/bin/hub","--cell"]"#.to_string(),
            Want::Wrapped,
        ),
        // A counterfeit launcher really named `boldos`, from the payload.
        (
            pinned.clone(),
            r#"["${package}/bin/boldos","vm","run","--","${package}/bin/hub","--cell"]"#.to_string(),
            Want::Wrapped,
        ),
        // The real launcher with a vendor command probe: the probe would run with no profile, so it is refused.
        (
            pinned.clone(),
            format!(r#"{launcher},"health":{{"cmd":["${{package}}/bin/hub","--probe"]}}"#),
            Want::Refused,
        ),
    ];
    for (app, run, want) in cases {
        let rig = Rig::new();
        rig.catalog(&app);
        rig.flat_tree("Payload", "com.startmes.box", &vm_row(&run));
        let r = rig.install();
        if want == Want::Refused {
            assert_ne!(r.exit, ExitCode::Ok, "{run}");
            assert!(
                r.envelope
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("port or http probe"),
                "{run}: {:?}",
                r.envelope.error
            );
            assert!(!rig
                .state()
                .join("registry/registry.d/app-mes.json")
                .exists());
            continue;
        }
        let wrapped = want == Want::Wrapped;
        assert_eq!(
            r.exit,
            ExitCode::Ok,
            "{run}: {:?} {:?}",
            r.envelope.error,
            r.envelope.data
        );
        let got = cell_run(&rig);
        assert_eq!(
            got[0] == bold_proto::sandbox::SANDBOX_EXEC,
            wrapped,
            "{app}\n{run}: {got:?}"
        );
        if wrapped {
            assert_eq!(cell_line(&rig), Some(("profile".into(), true)), "{run}");
        } else {
            assert_eq!(got[0], format!("{}/BoldOS/bin/boldos", rig.root.display()));
            assert_eq!(
                cell_line(&rig),
                Some(("vm_launcher".into(), false)),
                "{run}"
            );
            let rc = json::parse(&rig.read("receipts/app-mes.json")).unwrap();
            assert!(json::to_string(rc.field("sandbox").unwrap()).contains("mes-cell"));
        }
    }
}

/// A failure before the new pin's bytes arrive holds nothing (here curl cannot reach the host, as on a Mac whose network
/// is not up yet): nothing is stopped, `verify apps` says the next check upgrades it, and the next check does.
#[test]
fn a_failed_download_holds_nothing_and_the_next_check_upgrades() {
    use bold_helperd::appfiles::held;
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.next("1735", MANIFEST);
    rig.set_auto("tier1");
    let curl = rig.root.join("fake-curl");
    let good = std::fs::read_to_string(&curl).unwrap();
    script(
        &curl,
        "echo 'curl: (6) Could not resolve host: feed.example' >&2\nexit 6\n",
    );
    std::fs::write(rig.root.join("sup.log"), "").unwrap();
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(
        held(&rig.cfg(), "mes").is_empty(),
        "a failed download holds nothing"
    );
    assert!(!rig.state().join("apps/mes.bad-versions").exists());
    assert!(!rig
        .lines_of("sup.log")
        .iter()
        .any(|l| l.starts_with("stop")));
    assert!(matches!(
        upgrade_plan(&rig.cfg()).as_slice(),
        [(_, Upgrade::Run { .. })]
    ));
    assert!(rig
        .verify_apps()
        .iter()
        .any(|l| l.0 == "mes.auto_upgrade" && l.2 == "run"));
    // The network is back: the next check upgrades.
    std::fs::write(&curl, good).unwrap();
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert!(!rig.verify_apps().iter().any(|l| l.0 == "mes.auto_upgrade"));
}

/// A version held under an older BoldOS release (or by a release before the hold named one) is tried once by this
/// release; a version held under this release is skipped. A second failure holds it under this release.
#[test]
fn a_new_release_tries_a_held_version_once() {
    use bold_helperd::appfiles::held;
    use bold_helperd::auto::{upgrade_plan, Upgrade};
    let rig = Rig::new();
    assert_eq!(rig.install().exit, ExitCode::Ok);
    rig.set_auto("tier1");
    let file = rig.state().join("apps/mes.bad-versions");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    // Held under this release: skipped (control).
    rig.next("1735", MANIFEST);
    std::fs::write(&file, format!("1735 {}\n", bold_helperd::VERSION)).unwrap();
    assert!(matches!(
        upgrade_plan(&rig.cfg()).as_slice(),
        [(_, Upgrade::Skip("held", _))]
    ));
    // Held with no release (a line from before the release was recorded), and a red health check again: tried once,
    // then held under this release.
    std::fs::write(&file, "1735\n").unwrap();
    assert!(held(&rig.cfg(), "mes").is_empty());
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell mes-extra").unwrap();
    std::fs::write(rig.root.join("rowstate-mes-extra"), "failed").unwrap();
    let extra = MANIFEST.replace(
        r#""run":["${package}/bin/hub","--cell"]}"#,
        r#""run":["${package}/bin/hub","--cell"]},
    {"id":"mes-extra","kind":"server","managed":"sup","expect":"up","run":["${package}/bin/hub","--extra"]}"#,
    );
    rig.next("1735", &extra);
    assert!(matches!(
        upgrade_plan(&rig.cfg()).as_slice(),
        [(_, Upgrade::Run { .. })]
    ));
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert_eq!(held(&rig.cfg(), "mes"), ["1735"]);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("1735 {}\n", bold_helperd::VERSION)
    );
    // Held under an older release, now healthy: this release upgrades it.
    std::fs::write(rig.root.join("kids"), "mes-hub mes-cell").unwrap();
    rig.next("1735", MANIFEST);
    // Another version stays held.
    std::fs::write(&file, "1735 0.0.1\n1736 0.0.1\n").unwrap();
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1736 0.0.1\n");
    // The last held version runs: verify names none.
    std::fs::write(&file, "1736 0.0.1\n").unwrap();
    rig.next("1736", MANIFEST);
    rig.auto_upgrades();
    assert_eq!(rig.installed_at(), ("1736".into(), "1736".into()));
    assert!(!rig.verify_apps().iter().any(|l| l.0 == "mes.auto_held"));
}

/// A channel feed is for one box. A genuine, signed feed made for another box (its token hash, its box id) is refused
/// and nothing downloads; the same feed re-made for this box's token hash is taken. A feed with no `box`, or with an
/// empty `token_sha256`, is refused even when it lists this box's token.
#[test]
fn a_channel_feed_for_another_box_is_refused_and_one_for_this_box_upgrades() {
    let rig = Rig::new();
    rig.pin_channel("1734");
    rig.install_from_channel();
    rig.set_auto("tier1");
    rig.channel_tree("1735", "1735");
    let ours = token_hash(CHANNEL_TOKEN);
    let other = token_hash("mft_another-box-token-0123456789");
    let refused = |binding: &str, what: &str| {
        rig.channel_feed_bound(&["1735"], &[], 60, 13, binding);
        std::fs::write(rig.root.join("curl.log"), "").unwrap();
        rig.tick();
        assert_eq!(rig.channel_label(), "blocked(feed_box)", "{what}");
        assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()), "{what}");
        assert!(
            !rig.lines_of("curl.log")
                .iter()
                .any(|l| l.contains("/v1/blob/")),
            "{what}: nothing downloads"
        );
        assert!(
            bold_helperd::applookup::load(&rig.cfg()).unwrap().comps[0].version == "1734",
            "{what}: no offer is laid over the pin"
        );
    };
    // (a) Another box's feed: its box id and its token's hash.
    refused(
        &format!(r#""box":"box-2","token_sha256":["{other}"],"#),
        "another box",
    );
    // (c) No box, though our token is listed.
    refused(&format!(r#""token_sha256":["{ours}"],"#), "no box");
    // (d) An empty token_sha256.
    refused(r#""box":"box-1","token_sha256":[],"#, "empty token_sha256");
    // (b) The sibling: the same feed re-made for our token's hash is taken.
    rig.channel_feed_bound(
        &["1735"],
        &[],
        60,
        13,
        &format!(r#""box":"box-2","token_sha256":["{other}","{ours}"],"#),
    );
    rig.tick();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

/// When the vault secret names its box, the feed must name the same box: a feed that lists this box's token hash but
/// names box Y is refused on a box whose secret says X, and the same feed naming X is taken.
#[test]
fn a_secret_that_names_its_box_refuses_a_feed_for_another_box_id() {
    let rig = Rig::new();
    rig.pin_channel("1734");
    rig.install_from_channel();
    rig.set_auto("tier1");
    rig.channel_tree("1735", "1735");
    rig.feed_secret(r#","box":"box-x""#);
    let ours = token_hash(CHANNEL_TOKEN);
    // (e) The secret says box-x, the feed says box-y.
    rig.channel_feed_bound(
        &["1735"],
        &[],
        60,
        13,
        &format!(r#""box":"box-y","token_sha256":["{ours}"],"#),
    );
    std::fs::write(rig.root.join("curl.log"), "").unwrap();
    rig.tick();
    assert_eq!(rig.channel_label(), "blocked(feed_box)");
    assert_eq!(rig.installed_at(), ("1734".into(), "1734".into()));
    assert!(!rig
        .lines_of("curl.log")
        .iter()
        .any(|l| l.contains("/v1/blob/")));
    // A malformed box in the secret blocks the channel, and so a first install.
    rig.feed_secret(r#","box":"Box_X""#);
    rig.tick();
    assert_eq!(rig.channel_label(), "blocked(auth)");
    let other = Rig::new();
    other.pin_channel("1734");
    other.feed_secret(r#","box":"Box_X""#);
    assert_eq!(other.install().exit, ExitCode::RefusedByPolicy);
    rig.feed_secret(r#","box":"box-x""#);
    // The sibling: the feed names box-x.
    rig.channel_feed_bound(
        &["1735"],
        &[],
        60,
        13,
        &format!(r#""box":"box-x","token_sha256":["{ours}"],"#),
    );
    rig.tick();
    assert_eq!(rig.installed_at(), ("1735".into(), "1735".into()));
}

// ── app.isolate: the move of an app to its own pool user ─────────────────────────────────────────

/// The supervisor client of a move's tests, one model for both trees: a reload copies that tree's registry as its own, a
/// start records the digests of the run and the profile (as `FAKE_SUP` in tests/apps.rs), and a status lists the rows
/// the tree's registry has, each with the next pid of `<root>/pids`. As in bold-sup, a stop holds the row until a start
/// (`<root>/held-<row>`), a row that leaves the registry forgets it, and a row that a reload adds starts. `<root>/no-reload-<tree>` refuses its reload.
const MOVE_SUP: &str = r#"R='@R@'
t=main; D="$R/sup-root/sup/sup"; F=registry
case "$*" in *'--tree apps'*) t=apps; D='@APPS@/apps-sup'; F=apps;; esac
REG="$D/registry.json"
echo "$t $1 $2" >> "$R/sup.log"
kids=''
for k in mes-hub mes-cell; do grep -q "\"id\":\"$k\"" "$REG" 2>/dev/null && kids="$kids $k"; done
case "$1" in
  reload)
    [ -e "$R/no-reload-$t" ] && { echo 'reload refused' >&2; exit 1; }
    for k in mes-hub mes-cell; do
      n=''; grep -q "\"id\":\"$k\"" "$R/state/registry/$F.json" && n=1
      case " $kids " in *" $k "*) [ -n "$n" ] || rm -f "$R/held-$k" "$R/proc-$k";;
        *) [ -z "$n" ] || { rm -f "$R/held-$k"; echo 'x x' > "$R/proc-$k"; };; esac
    done
    mkdir -p "$D" && cp "$R/state/registry/$F.json" "$REG";;
  start)
    i=0
    while id=$(plutil -extract "rows.$i.id" raw -o - "$REG" 2>/dev/null); do [ "$id" = "$2" ] && break; i=$((i+1)); done
    [ "$id" = "$2" ] || { echo '{"ok":false,"error":"no such registry id"}'; exit 1; }
    rd=$( (j=0; while w=$(plutil -extract "rows.$i.run.$j" raw -o - "$REG" 2>/dev/null); do printf '%s\0' "$w"; j=$((j+1)); done) | shasum -a 256 | cut -c1-24)
    pd=$(shasum -a 256 < "$(plutil -extract "rows.$i.run.2" raw -o - "$REG")" | cut -c1-24)
    rm -f "$R/held-$2"; echo "$rd $pd" > "$R/proc-$2"; echo '{"ok":true}';;
  stop) rm -f "$R/proc-$2"; touch "$R/held-$2"; echo '{"ok":true}';;
  status)
    [ -e "$R/on-status" ] && . "$R/on-status"
    p=0
    if [ -n "$kids" ]; then
      p="$(head -1 "$R/pids")"
      [ "$(wc -l < "$R/pids")" -gt 1 ] && { tail -n +2 "$R/pids" > "$R/pids.t"; mv "$R/pids.t" "$R/pids"; }
    fi
    out=''
    for k in $kids; do
      st=stopped; f=''; [ -e "$R/held-$k" ] && f=',"userStopped":true'
      if [ -e "$R/proc-$k" ]; then
        st=running; read -r rd pd < "$R/proc-$k"
        [ "$p" = 0 ] || f=",\"pid\":$p,\"runDigest\":\"$rd\",\"profileDigest\":\"$pd\""
      fi
      out="$out${out:+,}{\"id\":\"$k\",\"state\":\"$st\"$f}"
    done
    echo "{\"ok\":true,\"children\":[$out]}";;
esac
exit 0
"#;

/// Two processes that live as long as the test: the fake supervisor names them as the rows' pids.
struct Procs(Vec<std::process::Child>);

impl Drop for Procs {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Rig {
    /// Mes installed and marked as tested, with a supervisor for both trees. `<root>/pids` holds a list of pids: the
    /// n-th status answers with the n-th one (the last one stays). `test-sweep-uid`: this test's uid stands in for
    /// the pool user's.
    fn to_move() -> (Rig, Procs) {
        let rig = Rig::new();
        assert_eq!(rig.install().exit, ExitCode::Ok);
        rig.mark();
        let r = rig.root.display().to_string();
        let apps = rig.cfg().apps_data.display().to_string();
        script(
            &rig.root.join("fake-sup"),
            &MOVE_SUP.replace("@R@", &r).replace("@APPS@", &apps),
        );
        let uid = std::fs::metadata(&rig.root).unwrap().uid();
        std::fs::write(rig.state().join("test-sweep-uid"), uid.to_string()).unwrap();
        let sleep = || {
            std::process::Command::new("/bin/sleep")
                .arg("600")
                .spawn()
                .unwrap()
        };
        let procs = Procs(vec![sleep(), sleep()]);
        rig.pids(&[procs.0[0].id()]);
        // The rows run in the main tree before the move, each with its start record.
        for row in ["mes-hub", "mes-cell"] {
            let r = rig.call(Class::Root, true, "svc.start", obj(vec![("row", s(row))]));
            assert_eq!(r.exit, ExitCode::Ok, "{row}: {:?}", r.envelope.error);
        }
        let _ = std::fs::remove_file(rig.root.join("sup.log"));
        (rig, procs)
    }

    fn mark(&self) {
        self.catalog(&APP.replacen(r#""id":"mes""#, r#""id":"mes","pool_tested":true"#, 1));
    }

    fn pids(&self, p: &[u32]) {
        let t: String = p.iter().map(|x| format!("{x}\n")).collect();
        std::fs::write(self.root.join("pids"), t).unwrap();
    }

    fn isolate(&self) -> Response {
        self.call(
            Class::Root,
            true,
            "app.isolate",
            obj(vec![("app", s("mes"))]),
        )
    }

    /// What a move changes, to compare before and after: the receipt, the fragment of each tree, the data dir's mode.
    fn placed(&self) -> (String, String, bool, u32) {
        let apps_frag = bold_helperd::tree::Tree::Apps
            .fragments_dir(&self.cfg())
            .join("app-mes.json");
        let data = std::fs::metadata(self.state().join("data/apps/mes")).unwrap();
        (
            self.read("receipts/app-mes.json"),
            self.read("registry/registry.d/app-mes.json"),
            apps_frag.exists(),
            data.mode() & 0o777,
        )
    }

    fn move_open(&self) -> bool {
        self.journal().exists()
    }
}

#[test]
fn only_an_app_the_catalogue_marks_as_tested_is_moved() {
    let (rig, _p) = Rig::to_move();
    rig.catalog(APP);
    let before = rig.placed();
    let r = rig.isolate();
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert!(r.envelope.error.unwrap().contains("does not mark mes"));
    assert_eq!(rig.placed(), before);
    assert!(
        !rig.lines_of("sup.log").join("\n").contains("stop"),
        "nothing was stopped"
    );
    // Tier 2: an agent's call waits for a person.
    rig.mark();
    let r = rig.owner("app.isolate");
    assert_eq!(r.exit, ExitCode::NeedsHuman, "{:?}", r.envelope.error);
    assert_eq!(rig.placed(), before);
}

#[test]
fn a_move_puts_the_app_in_the_apps_tree_as_its_own_user() {
    let (rig, _p) = Rig::to_move();
    let r = rig.isolate();
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_eq!(data_str(&r, "state"), "isolated");
    let rc = rig.receipt();
    assert_eq!(rc.str_of("runs_as").as_deref(), Some("pool"));
    let (_, main, apps, mode) = rig.placed();
    assert!(
        main.is_empty() && apps && mode == 0o700,
        "{main} {apps} {mode:o}"
    );
    assert!(!rig.read("registry/registry.json").contains("mes-hub"));
    assert!(rig.read("registry/apps.json").contains("mes-hub"));
    assert!(!rig.move_open());
    // Stopped, then gone from the main tree, then the apps tree has it, then started there.
    let log = rig.lines_of("sup.log").join("\n");
    let at = |x: &str| log.find(x).unwrap_or_else(|| panic!("no '{x}' in {log}"));
    assert!(at("main stop mes-hub") < at("main reload"), "{log}");
    assert!(at("main reload") < at("apps reload"), "{log}");
    assert!(at("apps reload") < at("apps start mes-hub"), "{log}");
    let r = rig.isolate();
    assert_eq!(
        (r.exit, data_str(&r, "state").as_str()),
        (ExitCode::Ok, "already_isolated")
    );
}

/// Every failure after the stop puts the app back as it was, and no journal and no back-off stay.
#[test]
fn a_move_that_does_not_run_as_it_should_is_undone() {
    let (rig, p) = Rig::to_move();
    let (a, b) = (p.0[0].id(), p.0[1].id());
    let before = rig.placed();
    let back = |what: &str| {
        let r = rig.isolate();
        assert_eq!(
            r.exit,
            ExitCode::VerifyFailed,
            "{what}: {:?}",
            r.envelope.error
        );
        assert_eq!(
            data_str(&r, "outcome"),
            "restored",
            "{what}: {:?}",
            r.envelope.data
        );
        assert_eq!(rig.placed(), before, "{what}");
        assert!(!rig.move_open(), "{what}");
        let log = rig.lines_of("sup.log").join("\n");
        let last = log
            .lines()
            .rfind(|l| l.contains(" start "))
            .unwrap_or_default();
        assert!(last.starts_with("main start"), "{what}: {log}");
        r.envelope.error.unwrap_or_default()
    };
    // No process: green for the supervisor, but nobody saw the app run.
    rig.pids(&[a, 0]);
    let e = back("no pid");
    assert!(e.contains("no running process"), "{e}");
    // Another process in the soak: it restarted.
    // (One status before the move, one for health; the soak always looks once, and that look has another pid.)
    rig.pids(&[a, a, b]);
    let e = back("restart");
    assert!(e.contains("soak") && e.contains("it restarted"), "{e}");
}

/// A person stops one row in the soak of a move: the move is undone, and that row stays stopped in the main tree, which
/// starts every row that its reload adds.
#[test]
fn a_row_that_a_person_stops_during_a_move_stays_stopped() {
    let (rig, _p) = Rig::to_move();
    let before = rig.placed();
    let root = rig.root.display();
    rig.in_soak(&format!(
        "touch '{root}/held-mes-hub'; rm '{root}/proc-mes-hub'"
    ));
    let r = rig.isolate();
    assert!(rig.soaked(), "no soak: {:?}", r.envelope.error);
    assert_eq!(Rig::failed_of(&r), "soak", "{:?}", r.envelope.error);
    assert_eq!(data_str(&r, "outcome"), "restored", "{:?}", r.envelope.data);
    assert_eq!(rig.placed(), before);
    assert!(!rig.move_open());
    let there = |n: &str| rig.root.join(n).exists();
    let log = rig.lines_of("sup.log");
    assert!(there("held-mes-hub") && !there("proc-mes-hub"), "{log:?}");
    assert!(there("proc-mes-cell") && !there("held-mes-cell"), "{log:?}");
}

/// The rebuild of both trees tells of a reload that the apps supervisor refused, so a rollback does not start rows there
/// on the configuration that failed.
#[test]
fn a_rebuild_of_both_trees_reports_a_reload_the_apps_supervisor_refused() {
    let (rig, _p) = Rig::to_move();
    assert_eq!(rig.isolate().exit, ExitCode::Ok);
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    let rebuild = || {
        let long = bold_helperd::tree::Budget::Long;
        bold_helperd::apptree::regen_all(&ctx, None, long).map(|r| r.reload)
    };
    assert_eq!(rebuild(), Ok(Ok(())));
    std::fs::write(rig.root.join("no-reload-apps"), "").unwrap();
    let why = rebuild().unwrap().unwrap_err();
    assert!(why.contains("reload refused"), "{why}");
    std::fs::write(rig.root.join("no-reload-main"), "").unwrap();
    let why = rebuild().unwrap().unwrap_err();
    assert_eq!(why.matches("reload refused").count(), 2, "{why}");
}

/// A helperd that dies at any point of a move: the next start puts the app back, or finishes past the soak.
#[test]
fn a_crash_in_a_move_is_undone_at_the_next_start() {
    let (rig, _p) = Rig::to_move();
    let before = rig.placed();
    for point in ["stopped", "data", "registry", "soak"] {
        rig.die_at(point, "crash");
        let r = rig.isolate();
        assert_eq!(
            r.exit,
            ExitCode::Internal,
            "{point}: {:?}",
            r.envelope.error
        );
        assert!(rig.move_open(), "{point}");
        rig.live();
        rig.restart_recovery();
        assert_eq!(rig.placed(), before, "{point}");
        assert!(!rig.move_open(), "{point}");
    }
    assert!(rig
        .events_text()
        .contains("the move to its own user of mes did not finish"));
    rig.die_at("commit", "crash");
    let r = rig.isolate();
    assert_eq!(r.exit, ExitCode::Internal, "{:?}", r.envelope.error);
    rig.live();
    rig.restart_recovery();
    assert!(!rig.move_open());
    assert_eq!(rig.receipt().str_of("runs_as").as_deref(), Some("pool"));
}

/// The `committed` record could not be written (the journal's folder is read-only after the soak): the move has passed,
/// so nothing is undone by the call. The journal stays in phase `soak`, and the next start puts the whole app back.
#[test]
fn a_move_whose_commit_record_is_not_written_stands_until_a_whole_rollback() {
    let (rig, _p) = Rig::to_move();
    let before = rig.placed();
    let apps = rig.state().join("apps");
    std::fs::write(
        rig.root.join("on-status"),
        format!(
            "grep -q '\"phase\":\"soak\"' '{}' 2>/dev/null && chmod 555 '{}'\n",
            rig.journal().display(),
            apps.display()
        ),
    )
    .unwrap();
    let r = rig.isolate();
    std::fs::remove_file(rig.root.join("on-status")).unwrap();
    let shut = std::fs::metadata(&apps).unwrap().permissions().mode() & 0o777;
    std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(shut, 0o555, "the folder was never shut");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(data_str(&r, "state"), "isolated");
    assert_eq!(rig.receipt().str_of("runs_as").as_deref(), Some("pool"));
    let left = std::fs::read_to_string(rig.journal()).unwrap();
    assert!(left.contains("\"phase\":\"soak\""), "{left}");
    rig.restart_recovery();
    assert!(!rig.move_open());
    assert_eq!(rig.placed(), before);
}

/// A rollback that cannot finish: the old rows are not registered or started over data that is not back, other
/// changes to the app are refused (a remove too: it would free the user and give the data to root), verify is red,
/// and a later try ends it.
#[test]
fn a_move_whose_rollback_is_not_finished_blocks_the_app_until_it_is() {
    let (rig, _p) = Rig::to_move();
    let before = rig.placed();
    std::fs::write(rig.root.join("no-reload-apps"), "").unwrap();
    let r = rig.isolate();
    assert_eq!(data_str(&r, "outcome"), "partial", "{:?}", r.envelope.data);
    assert!(rig.move_open());
    let log = rig.lines_of("sup.log").join("\n");
    assert!(
        !log.contains("main start"),
        "the old rows stay stopped: {log}"
    );
    assert!(
        rig.read("registry/registry.d/app-mes.json").is_empty(),
        "and out of the registry"
    );
    for verb in ["app.start", "app.upgrade", "app.remove", "app.isolate"] {
        let r = rig.call(Class::Root, true, verb, obj(vec![("app", s("mes"))]));
        assert_eq!(
            r.exit,
            ExitCode::StateConflict,
            "{verb}: {:?}",
            r.envelope.error
        );
        let e = r.envelope.error.unwrap();
        assert!(
            e.contains("the move to its own user of mes is still open"),
            "{verb}: {e}"
        );
    }
    let r = rig.call(
        Class::Root,
        true,
        "svc.start",
        obj(vec![("row", s("mes-hub"))]),
    );
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope.error);
    let l = rig.line("mes.upgrade_open");
    assert!(!l.2, "{l:?}");
    std::fs::remove_file(rig.root.join("no-reload-apps")).unwrap();
    let ctx = bold_helperd::Ctx::open(rig.cfg()).unwrap();
    bold_helperd::apprecover::retry(&ctx);
    assert!(!rig.move_open());
    assert_eq!(rig.placed(), before);
    assert!(rig
        .lines_of("sup.log")
        .join("\n")
        .contains("main start mes-hub"));
}

/// The receipt names a user whose account is gone, has another uid, was made again by someone else, or shares its uid:
/// refused, and nothing stops. With the account back, the same move passes.
#[test]
fn a_move_to_a_user_without_its_account_is_refused_before_anything_stops() {
    let (rig, _p) = Rig::to_move();
    let user = rig.receipt().field("user").cloned().unwrap();
    let name = user.str_of("name").unwrap();
    let uid = user.num_of("uid").unwrap() as u32;
    let (users, guids) = (
        rig.state().join("test-dscl-users"),
        rig.state().join("test-dscl-user-guids"),
    );
    let (all, all_guids) = (
        std::fs::read_to_string(&users).unwrap(),
        std::fs::read_to_string(&guids).unwrap(),
    );
    let line = format!("{name} {uid}");
    assert!(all.lines().any(|l| l == line), "{all}");
    let without = |t: &str| -> String {
        t.lines()
            .filter(|l| !l.starts_with(&format!("{name} ")))
            .map(|l| format!("{l}\n"))
            .collect()
    };
    let before = rig.placed();
    let cases = [
        (without(&all), all_guids.clone(), "has no account"),
        (
            format!("{}{name} 989\n", without(&all)),
            all_guids.clone(),
            "has uid 989",
        ),
        (
            all.clone(),
            format!(
                "{}{name} 00000000-0000-0000-0000-00000000DEAD\n",
                without(&all_guids)
            ),
            "not the one BoldOS made",
        ),
        (
            format!("{}\nintruder {uid}\n", all.trim_end()),
            all_guids.clone(),
            "another account has its uid",
        ),
    ];
    for (u, g, want) in cases {
        std::fs::write(&users, u).unwrap();
        std::fs::write(&guids, g).unwrap();
        let r = rig.isolate();
        let e = r.envelope.error.clone().unwrap_or_default();
        assert_eq!(r.exit, ExitCode::StateConflict, "{want}: {e}");
        assert!(e.contains(want) && e.contains("nothing was stopped"), "{e}");
        assert_eq!(rig.placed(), before, "{want}");
        assert!(!rig.move_open(), "{want}");
        assert!(
            !rig.lines_of("sup.log").iter().any(|l| l.contains(" stop ")),
            "{want}: a row was stopped"
        );
    }
    std::fs::write(&users, all).unwrap();
    std::fs::write(&guids, all_guids).unwrap();
    assert_eq!(rig.isolate().exit, ExitCode::Ok);
}

/// An app with no pool user gets one before anything stops, and keeps it when the move fails: nothing frees a user
/// that may own data.
#[test]
fn a_move_gives_the_app_a_user_and_a_failure_keeps_it() {
    let (rig, p) = Rig::to_move();
    let path = rig.state().join("receipts/app-mes.json");
    let mut rc = rig.receipt();
    rc.set("user", Value::Null);
    std::fs::write(&path, json::to_string(&rc)).unwrap();
    rig.pids(&[p.0[0].id(), 0]);
    let r = rig.isolate();
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    let rc = rig.receipt();
    assert!(rc.field("user").is_some_and(|u| u.str_of("name").is_some()));
    assert!(rc.str_of("runs_as").is_none());
}
