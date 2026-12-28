//! Catalogue apps end to end in test mode: a real helperd in a temp dir, a catalogue written by the test, a
//! component built here with the real `/usr/bin/tar`, and fakes for everything that would touch the box or the
//! network: `curl` (copies a local file), `codesign` (answers from files), the supervisor client (answers from
//! files) and `ps`. No launchctl runs (none is configured). `plutil -lint` is the real one.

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

/// The fake supervisor client: a model of what the row sandbox's verify reads (review round 3, finding 13). A reload
/// copies the merged registry as the supervisor's own (`<sup state>/sup/registry.json`) and starts each new row; each
/// process gets a pid, a start time and the digests of the run and profile it started from, as `bold run` records them.
/// `status` lists them while `<root>/rowstate` is `running`. `<root>/digest` overrides the run digest (a process from
/// an older run); `<root>/no-record` drops both digests; `<root>/refuse-<verb>` fails the verb; `<root>/stop-timeout`
/// refuses a stop; `<root>/stop-noop` answers a stop ok and keeps the process. `<root>/timer`: the rows are timers, so
/// one with no process reads `scheduled`, and the run that a `start` fires is over at once.
const FAKE_SUP: &str = r#"R='@R@'
REG="$R/sup-root/sup/sup/registry.json"
echo "$1 $2" >> "$R/sup.log"
[ "$1" = reload ] && echo "reload: $(ls "$R/state/sandbox" 2>/dev/null | tr '\n' ' ')" >> "$R/reload-profiles.log"
[ -e "$R/refuse-$1" ] && exit 77
kids="$(cat "$R/kids" 2>/dev/null || echo demo)"
# A new process of row $1: <pid> <start time> <run digest> <profile digest or ->, from the supervisor's registry, as
# `bold run` records it (bold_proto::sandbox::run_digest and file_digest).
mk() {
  n=$(( $(cat "$R/pidn" 2>/dev/null || echo 1000) + 1 )); echo "$n" > "$R/pidn"
  i=0; id=''
  while id=$(plutil -extract "rows.$i.id" raw -o - "$REG" 2>/dev/null); do [ "$id" = "$1" ] && break; i=$((i+1)); done
  [ "$id" = "$1" ] || { rm -f "$R/proc-$1"; return; }
  rd=$( (j=0; while w=$(plutil -extract "rows.$i.run.$j" raw -o - "$REG" 2>/dev/null); do printf '%s\0' "$w"; j=$((j+1)); done) | shasum -a 256 | cut -c1-24)
  pd=-
  if [ "$(plutil -extract "rows.$i.run.0" raw -o - "$REG")" = /usr/bin/sandbox-exec ]; then
    pd=$(shasum -a 256 < "$(plutil -extract "rows.$i.run.2" raw -o - "$REG")" | cut -c1-24)
  fi
  echo "$n 7$n $rd $pd" > "$R/proc-$1"
}
has() { for k in $kids; do [ "$k" = "$1" ] && return 0; done; return 1; }
no_such() { echo '{"ok":false,"error":"no such registry id"}'; exit 1; }
case "$1" in
  reload)
    mkdir -p "$(dirname "$REG")"; cp "$R/state/registry/registry.json" "$REG"
    # A reload starts a row it has not seen; a running process keeps what it started from, and a row that is not
    # running (stopped, idle) stays so.
    for k in $kids; do [ -e "$R/seen-$k" ] || { mk "$k"; touch "$R/seen-$k"; }; done;;
  status)
    st="$(cat "$R/rowstate" 2>/dev/null || echo running)"; out=''
    for k in $kids; do
      f=''
      if [ "$st" = running ] && [ -e "$R/proc-$k" ]; then
        read -r n s rd pd < "$R/proc-$k"
        [ -e "$R/digest" ] && rd="$(cat "$R/digest")"
        f=",\"pid\":$n,\"startTime\":\"$s\""
        # <root>/no-record: the process has no start record that is its own (a failed write, an older bold-sup).
        if [ ! -e "$R/no-record" ]; then
          f="$f,\"runDigest\":\"$rd\""
          [ "$pd" = - ] || f="$f,\"profileDigest\":\"$pd\""
        fi
      fi
      one="$st"
      if [ -e "$R/timer" ]; then f="$f,\"kind\":\"timer\""; [ -e "$R/proc-$k" ] || one=scheduled; fi
      out="$out${out:+,}{\"id\":\"$k\",\"state\":\"$one\"$f}"
    done
    echo "{\"ok\":true,\"children\":[$out]}";;
  stop)
    if [ -e "$R/stop-timeout" ]; then echo '{"ok":false,"down":null,"persisted":true,"error":"demo: still up after 20 s"}'; exit 1; fi
    has "$2" || no_such
    # <root>/stop-noop: the stop answers ok, and the process stays (the same pid comes back).
    [ -e "$R/stop-noop" ] || rm -f "$R/proc-$2"
    echo '{"ok":true}';;
  start)
    has "$2" || no_such
    [ -e "$R/proc-$2" ] || mk "$2"
    [ -e "$R/timer" ] && rm -f "$R/proc-$2"
    [ -e "$R/not-ready" ] && { echo '{"ok":false,"error":"not ready within 120s"}'; exit 1; }
    echo '{"ok":true}';;
esac
exit 0
"#;

fn script(path: &Path, body: &str) {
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

struct Rig {
    root: PathBuf,
    cfg: Config,
    server: Option<Server>,
}

impl Rig {
    /// `evil`: what the component archive holds besides `demo` (`""`, `"abs-link"`).
    fn new(evil: &str, agent_port: u16) -> Rig {
        let root = std::env::temp_dir().join(format!(
            "bhapps{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["state", "staging", "catalog", "src/lib", "BoldOS/bin"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // The component: an executable, a library and a relative link to it (Ollama's tgz has these).
        script(&root.join("src/demo"), "exit 0\n");
        std::fs::write(root.join("src/lib/libdemo.1.dylib"), "lib").unwrap();
        std::os::unix::fs::symlink("libdemo.1.dylib", root.join("src/lib/libdemo.dylib")).unwrap();
        if evil == "abs-link" {
            std::os::unix::fs::symlink("/etc", root.join("src/etc")).unwrap();
        }
        let tgz = root.join("payload.tgz");
        let st = std::process::Command::new("/usr/bin/tar")
            .arg("-czf")
            .arg(&tgz)
            .arg("-C")
            .arg(root.join("src"))
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        let size = std::fs::metadata(&tgz).unwrap().len();
        let sha = sha256_hex(&tgz);
        std::fs::write(
            root.join("catalog/components.json"),
            format!(
                r#"{{"format":1,"components":{{"demo":{{"version":"1.0","url":"https://example.invalid/demo.tgz",
                "sha256":"{sha}","size":{size},"team_id":"{TEAM}","archive":"tgz","exe":"demo","license":"MIT"}}}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("catalog/catalog.json"),
            format!(
                r#"{{"format":1,"apps":[
  {{"format":1,"id":"demo","name":"Demo","summary":"A test server","tier":"verified","component":"demo",
   "bundled":null,"data":["models"],"ports":[11434],
   "rows":[{{"id":"demo","kind":"server","managed":"sup","expect":"up","port":11434,
     "run":["${{component}}/demo","serve"],
     "env":{{"OLLAMA_HOST":"127.0.0.1:11434","OLLAMA_MODELS":"${{data}}/models","HOME":"${{data}}"}},
     "ready":{{"port":11434}},"health":{{"cmd":["${{bin}}/bold-canary","ollama"],"timeoutS":60,"everyS":300}}}}],
   "session_agent":null}},
  {{"format":1,"id":"sess","name":"Session","summary":"An owner-session server","tier":"verified",
   "component":null,"bundled":null,"data":[],"ports":[{agent_port}],"rows":[],
   "session_agent":{{"run":["${{bin}}/bold-sess","--port","{agent_port}"],"port":{agent_port},
     "env":{{"HOST":"127.0.0.1"}},"health":{{"http":"/v1/models"}}}}}}
]}}"#
            ),
        )
        .unwrap();
        // Fakes. curl copies the payload to its --output; codesign answers from files; the supervisor client
        // answers status from <root>/rowstate and records every call.
        let r = root.display();
        script(
            &root.join("fake-curl"),
            &format!(
                "echo \"$*\" >> '{r}/curl.log'\nout=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\ncp '{r}/payload.tgz' \"$out\"\n"
            ),
        );
        script(
            &root.join("fake-codesign"),
            &format!(
                "case \"$1\" in --verify) exit \"$(cat '{r}/codesign.exit' 2>/dev/null || echo 0)\";; -dv) echo \"TeamIdentifier=$(cat '{r}/team')\" >&2;; esac\n"
            ),
        );
        std::fs::write(root.join("team"), TEAM).unwrap();
        // The supervised rows are <root>/kids (default `demo`; empty after a reload or a reboot without the app). A stop
        // or a start of any other id answers like the real `bold-sup` (round-6 review, Opus B1): ok false, "no such
        // registry id", exit 1. A reload copies the merged registry as the supervisor's own; each process has a start
        // record (`FAKE_SUP`).
        script(
            &root.join("fake-sup"),
            &FAKE_SUP.replace("@R@", &r.to_string()),
        );
        script(&root.join("fake-ps"), "echo /sbin/launchd\n");
        let mut cfg = Config::under(&root, Path::new("/nonexistent"));
        cfg.test_mode = true;
        cfg.catalog = root.join("catalog");
        cfg.boldos_root = root.join("BoldOS");
        cfg.staging = root.join("staging");
        cfg.curl = root.join("fake-curl");
        cfg.codesign = root.join("fake-codesign");
        cfg.sup_exe = root.join("fake-sup");
        // The supervisor's state under the rig (its service dirs: `sup-root/sup/sup/scan/<row>`), never /var/boldos.
        cfg.svc_root = root.join("sup-root");
        cfg.ps = root.join("fake-ps");
        // Another uid owns the console: the owner has no session.
        cfg.owner_uid = Some(4242);
        cfg.console = root.join("console");
        std::fs::write(&cfg.console, "").unwrap();
        cfg.script_timeout = Duration::from_secs(20);
        let server = Server::start(cfg.clone()).unwrap().reconciled();
        Rig {
            root,
            cfg,
            server: Some(server),
        }
    }
    fn restart(&mut self, edit: impl FnOnce(&mut Config)) {
        self.server.take().unwrap().stop();
        edit(&mut self.cfg);
        self.server = Some(Server::start(self.cfg.clone()).unwrap().reconciled());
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
            id: format!("a{}", N.fetch_add(1, Ordering::SeqCst)),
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
    fn owner(&self, verb: &str, app: &str) -> Response {
        self.call(Class::Owner, false, verb, obj(vec![("app", s(app))]))
    }
    fn verify_apps(&self) -> Vec<(String, String, bool)> {
        let r = self.call(
            Class::Owner,
            false,
            "verify",
            obj(vec![("module", s("apps"))]),
        );
        r.envelope
            .checks
            .iter()
            .map(|l| (l.check.clone(), l.got.clone(), l.ok))
            .collect()
    }
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.state().join(rel)).unwrap_or_default()
    }
    fn comp_dir(&self) -> PathBuf {
        self.root.join("BoldOS/components/demo/1.0")
    }
    /// Nothing an install makes is left: no component dir, no work dir, no download, no receipt, no
    /// fragment, no data dir, no desired entry.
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
            "receipts/component-demo.json",
            "receipts/app-demo.json",
            "registry/registry.d/app-demo.json",
            "data/apps/demo",
            "sandbox/demo.sb",
        ] {
            assert!(!self.state().join(p).exists(), "{p} is left");
        }
        assert!(!self.read("config/desired.json").contains("demo"));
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
fn install_verify_stop_and_remove_a_component_app() {
    let rig = Rig::new("", 11500);
    let list = rig.call(Class::Web, false, "app", obj(vec![]));
    assert_eq!(list.exit, ExitCode::Ok, "{:?}", list.envelope.error);

    let r = rig.owner("app.install", "demo");
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert!(r.envelope.job.is_some());
    // The download ran through curl with no .curlrc (-q first) and https only, redirects included, into the _boldsvc
    // staging dir, which is empty again.
    let curl = std::fs::read_to_string(rig.root.join("curl.log")).unwrap();
    assert!(
        curl.starts_with("-q --proto =https --proto-redir =https --fail --location"),
        "{curl}"
    );
    assert!(curl.contains(&rig.root.join("staging").display().to_string()));
    assert_eq!(
        std::fs::read_dir(rig.root.join("staging")).unwrap().count(),
        0
    );
    // The component is in place, with its relative link, and nothing is group or other writable.
    let exe = rig.comp_dir().join("demo");
    assert!(exe.is_file());
    assert_eq!(
        std::fs::read_link(rig.comp_dir().join("lib/libdemo.dylib")).unwrap(),
        PathBuf::from("libdemo.1.dylib")
    );
    assert_eq!(std::fs::metadata(&exe).unwrap().mode() & 0o022, 0);
    let rc = json::parse(&rig.read("receipts/component-demo.json")).unwrap();
    assert_eq!(rc.str_of("team_id").as_deref(), Some(TEAM));
    // The fragment has the placeholders filled in, and the merged registry has the row.
    let frag = rig.read("registry/registry.d/app-demo.json");
    let comp = rig.comp_dir().display().to_string();
    assert!(frag.contains(&format!("\"{comp}/demo\"")), "{frag}");
    let data = rig.state().join("data/apps/demo");
    assert!(
        frag.contains(&format!("{}/models", data.display())),
        "{frag}"
    );
    assert!(data.join("models").is_dir());
    assert!(rig
        .read("registry/registry.json")
        .contains("\"id\":\"demo\""));
    assert!(rig
        .read("receipts/app-demo.json")
        .contains("\"kind\":\"app\""));
    assert!(rig
        .read("config/desired.json")
        .contains("\"demo\":{\"state\":\"started\"}"));
    let sup = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    assert!(
        sup.contains("reload") && sup.contains("start demo"),
        "{sup}"
    );
    // The row starts in its profile (docs/parts/sandbox.md): sandbox-exec, the profile in <state>/sandbox that only
    // its writer may change, the -D paths, then the row's own run.
    let run: Vec<String> = json::parse(&frag)
        .unwrap()
        .field("rows")
        .and_then(Value::as_arr)
        .and_then(|r| r[0].field("run"))
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    let w = bold_proto::sandbox::split(&run).unwrap().unwrap();
    assert_eq!(w.run, [format!("{comp}/demo"), "serve".into()]);
    let profile = std::fs::read_to_string(w.profile).unwrap();
    assert!(
        profile.contains("(allow network-bind (local tcp \"*:11434\"))"),
        "{profile}"
    );
    assert_eq!(std::fs::metadata(w.profile).unwrap().mode() & 0o777, 0o644);
    // Verify: component, Team ID, the row and its profile are green.
    let v = rig.verify_apps();
    assert_eq!(
        v,
        [
            ("component.demo".into(), "1.0".into(), true),
            ("team_id.demo".into(), TEAM.into(), true),
            ("row.demo".into(), "running".into(), true),
            ("sandbox.demo".into(), "profile".into(), true),
        ]
    );
    // A wrapped row whose profile is gone cannot start: red. Another text (an older release's) is only info.
    std::fs::remove_file(w.profile).unwrap();
    assert!(rig
        .verify_apps()
        .contains(&("sandbox.demo".into(), "missing".into(), false)));
    std::fs::write(w.profile, profile.replace("11434", "11435")).unwrap();
    // The running process started with the old text: red until it restarts (review round 3, finding 3).
    assert!(rig
        .verify_apps()
        .contains(&("sandbox.demo".into(), "profile_stale".into(), false)));
    for verb in ["stop", "start"] {
        let o = std::process::Command::new(rig.root.join("fake-sup"))
            .args([verb, "demo"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{verb}");
    }
    assert!(rig
        .verify_apps()
        .contains(&("sandbox.demo".into(), "differs".into(), false)));
    let v = rig.call(
        Class::Owner,
        false,
        "verify",
        obj(vec![("module", s("apps"))]),
    );
    assert!(
        v.envelope.checks.iter().all(|l| !l.failed()),
        "{:?}",
        v.envelope.checks
    );
    std::fs::write(w.profile, &profile).unwrap();
    // The app's own user: the pool was empty, so root made `_boldapp1` (receipt first, a uid from 900-999), and its
    // record says taken by demo. The account check is green.
    let ra = json::parse(&rig.read("receipts/app-demo.json")).unwrap();
    let user = ra.field("user").cloned().unwrap();
    assert_eq!(user.str_of("name").as_deref(), Some("_boldapp1"));
    assert_eq!(user.num_of("uid"), Some(900.0));
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .get("user_made")
            .and_then(json::Value::as_bool),
        Some(true)
    );
    let pool = |k: &str| {
        json::parse(&rig.read("receipts/pool-_boldapp1.json"))
            .unwrap()
            .str_of(k)
    };
    assert_eq!(
        (pool("state"), pool("app")),
        (Some("taken".into()), Some("demo".into()))
    );
    assert!(rig
        .read("receipts/user-_boldapp1.json")
        .contains("\"pool\":true"));
    assert_eq!(rig.read("test-dscl-users"), "_boldapp1 900\n");
    let full = rig.call(Class::Owner, false, "verify", obj(vec![]));
    assert!(
        full.envelope
            .checks
            .iter()
            .any(|l| l.check == "user._boldapp1" && l.ok),
        "{:?}",
        full.envelope.checks
    );
    // A second install changes nothing.
    let again = rig.owner("app.install", "demo");
    assert_eq!(again.exit, ExitCode::Ok);
    assert!(!again.envelope.changed);

    // Stop: the desired state follows, and the row must read stopped.
    std::fs::write(rig.root.join("rowstate"), "stopped").unwrap();
    let r = rig.owner("app.stop", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.checks);
    assert!(rig.read("config/desired.json").contains("\"stopped\""));

    // Remove is Tier 2: the owner gets an approval; root on a terminal removes it. The data stays.
    let r = rig.owner("app.remove", "demo");
    assert_eq!(r.exit, ExitCode::NeedsHuman);
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("demo"))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.root.join("BoldOS/components/demo").exists());
    assert!(!rig.state().join("receipts/app-demo.json").exists());
    assert!(!rig
        .read("registry/registry.json")
        .contains("\"id\":\"demo\""));
    assert!(
        data.join("models").is_dir(),
        "a plain remove keeps the data"
    );
    // The user went back to the pool after its sweep; it is not deleted.
    assert_eq!(pool("state").as_deref(), Some("free"));
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .field("user")
            .and_then(|u| u.str_of("state"))
            .as_deref(),
        Some("free")
    );
    std::fs::remove_file(rig.root.join("rowstate")).unwrap();
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::Ok);
    // The next install takes the free user again: no new account.
    assert_eq!(
        r.envelope
            .data
            .as_ref()
            .unwrap()
            .get("user_made")
            .and_then(json::Value::as_bool),
        Some(false)
    );
    assert_eq!(rig.read("test-dscl-users"), "_boldapp1 900\n");
    assert_eq!(pool("state").as_deref(), Some("taken"));
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("demo")), ("purge", b(true))]),
    );
    assert_eq!(r.exit, ExitCode::Ok);
    assert!(!data.exists(), "purge removes the data");
}

/// Privilege review P3 (2026-12-14): `_boldsvc` owns `<state>/data`, so a row can put a link in place of `data/apps`.
/// root's `remove_dir_all` then deleted `<target>/<id>` (for example a component dir). Now a link anywhere below
/// `data` refuses the purge, and the delete runs as `_boldsvc`.
#[test]
fn a_purge_through_a_linked_data_dir_deletes_nothing() {
    let rig = Rig::new("", 11510);
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let apps = rig.state().join("data/apps");
    let elsewhere = rig.root.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("demo")).unwrap();
    std::fs::write(elsewhere.join("demo/keep"), "x").unwrap();
    let real = rig.root.join("apps-real");
    std::fs::rename(&apps, &real).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &apps).unwrap();
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("demo")), ("purge", b(true))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let data = r.envelope.data.clone().unwrap();
    let state = data.str_of("data").unwrap_or_default();
    assert!(
        state.starts_with("not purged") && state.contains("a link is refused"),
        "{state}"
    );
    assert!(
        elsewhere.join("demo/keep").is_file(),
        "the link's target stays"
    );
    // Negative control: with the real dir back, a purge deletes the data.
    std::fs::remove_file(&apps).unwrap();
    std::fs::rename(&real, &apps).unwrap();
    let _ = std::fs::remove_file(rig.root.join("rowstate"));
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("demo")), ("purge", b(true))]),
    );
    assert_eq!(r.exit, ExitCode::Ok);
    assert_eq!(
        r.envelope.data.unwrap().str_of("data").as_deref(),
        Some("purged")
    );
    assert!(!apps.join("demo").exists());
}

/// The setup page offers only what an install can get: a bundled app needs its dir in the release, a private component
/// needs its vault secret.
#[test]
fn the_list_says_which_apps_can_be_installed() {
    let rig = Rig::new("", 11515);
    let catalog = rig.root.join("catalog/catalog.json");
    let t = std::fs::read_to_string(&catalog).unwrap();
    std::fs::write(
        &catalog,
        t.replacen(
            "\"component\":null,\"bundled\":null",
            "\"component\":null,\"bundled\":\"sess\"",
            1,
        ),
    )
    .unwrap();
    let can = || {
        let (_, e) = bold_helperd::apps::list(&rig.cfg);
        let d = e.data.unwrap();
        d.get("apps")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a.str_of("id").unwrap().to_string(),
                    a.get("installable").and_then(Value::as_bool),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        can(),
        [("demo".into(), Some(true)), ("sess".into(), Some(false))]
    );
    std::fs::create_dir_all(rig.cfg.boldos_root.join("current/libexec/sess")).unwrap();
    let comps = rig.root.join("catalog/components.json");
    let t = std::fs::read_to_string(&comps).unwrap();
    let blob = format!("/v1/blob/{}", sha256_hex(&rig.root.join("payload.tgz")));
    std::fs::write(
        &comps,
        t.replace("https://example.invalid/demo.tgz", &blob)
            .replace("\"license\"", "\"auth\":\"demo-feed\",\"license\""),
    )
    .unwrap();
    assert_eq!(
        can(),
        [("demo".into(), Some(false)), ("sess".into(), Some(true))]
    );
}

#[test]
fn a_bad_hash_is_refused_and_leaves_nothing() {
    let rig = Rig::new("", 11501);
    // The server sends other bytes of the same size.
    let p = rig.root.join("payload.tgz");
    let mut bytes = std::fs::read(&p).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&p, bytes).unwrap();
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "sha256");
    rig.assert_nothing_left();
}

#[test]
fn a_wrong_team_id_or_a_bad_signature_is_refused_and_leaves_nothing() {
    let rig = Rig::new("", 11502);
    std::fs::write(rig.root.join("team"), "ZZZZZ99999").unwrap();
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "team_id");
    assert!(r.envelope.error.unwrap().contains("ZZZZZ99999"));
    rig.assert_nothing_left();
    std::fs::write(rig.root.join("team"), TEAM).unwrap();
    std::fs::write(rig.root.join("codesign.exit"), "1").unwrap();
    let r = rig.owner("app.install", "demo");
    assert_eq!(failed_check(&r), "codesign");
    rig.assert_nothing_left();
}

#[test]
fn a_link_out_of_the_component_is_refused_and_leaves_nothing() {
    let rig = Rig::new("abs-link", 11503);
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::RefusedByPolicy, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "path");
    assert!(r.envelope.error.unwrap().contains("-> /etc"));
    rig.assert_nothing_left();
}

#[test]
fn a_row_that_does_not_start_rolls_the_install_back() {
    let rig = Rig::new("", 11504);
    std::fs::write(rig.root.join("rowstate"), "failed").unwrap();
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.error);
    assert_eq!(failed_check(&r), "verify");
    rig.assert_nothing_left();
    assert!(!rig
        .read("registry/registry.json")
        .contains("\"id\":\"demo\""));
    // The user it took goes back to the pool (helperd cannot delete a user on macOS 27).
    assert!(rig
        .read("receipts/pool-_boldapp1.json")
        .contains("\"state\":\"free\""));
}

/// Round-2 #22 (2026-12-14): `app.stop` of an app with a session agent must not answer success while the agent is
/// still running in the owner's gui domain. A fake launchctl: `bootout` exits with `<root>/bootout.exit`, `print`
/// (does it run?) prints `state = <root>/print.state` and exits with `<root>/print.exit`.
#[test]
fn a_session_agent_that_is_still_loaded_fails_the_stop() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut rig = Rig::new("", port);
    let r = rig.owner("app.install", "sess");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let root = rig.root.clone();
    let lc = root.join("fake-launchctl");
    script(
        &lc,
        &format!(
            "echo \"$*\" >> '{r}/launchctl.log'\ncase \"$1\" in\n  bootout) exit \"$(cat '{r}/bootout.exit')\";;\n  print) echo \"state = $(cat '{r}/print.state')\"; exit \"$(cat '{r}/print.exit')\";;\nesac\nexit 0\n",
            r = root.display()
        ),
    );
    let me = std::fs::metadata(rig.state()).unwrap().uid();
    let set = |bootout: &str, print: &str, state: &str| {
        std::fs::write(root.join("bootout.exit"), bootout).unwrap();
        std::fs::write(root.join("print.exit"), print).unwrap();
        std::fs::write(root.join("print.state"), state).unwrap();
    };
    rig.restart(|c| {
        c.owner_uid = Some(me);
        c.launchctl = lc.clone();
    });
    // The owner is logged in; bootout fails and the agent still runs.
    set("5", "0", "running");
    let r = rig.owner("app.stop", "sess");
    assert_ne!(r.exit, ExitCode::Ok, "{:?}", r.envelope.data);
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("bootout"), "{err}");
    // Fast user switching: another uid has the console, the owner's session runs on behind it. The stop still
    // boots the agent out of gui/<owner>, and a failure is still a failure.
    rig.restart(|c| c.console = PathBuf::from("/dev/null"));
    let r = rig.owner("app.stop", "sess");
    assert_ne!(r.exit, ExitCode::Ok, "{:?}", r.envelope.data);
    let log = std::fs::read_to_string(root.join("launchctl.log")).unwrap_or_default();
    assert!(
        log.lines()
            .last()
            .is_some_and(|l| l.starts_with(&format!("print gui/{me}/co.boldos.app.sess"))),
        "{log}"
    );
    // Loaded and not running (a job still exiting, m6 2026-12-18) is not out either: the stop waits for the service to
    // go, and at the limit it fails. Before, it was a good stop.
    set("5", "0", "not running");
    let r = rig.owner("app.stop", "sess");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("still loaded"), "{err}");
    // Negative controls: the bootout fails but the service is gone from the domain; and a bootout that works. Each is
    // a good stop.
    set("5", "113", "running");
    let r = rig.owner("app.stop", "sess");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    set("0", "113", "running");
    rig.restart(|c| c.console = root.join("console"));
    let r = rig.owner("app.stop", "sess");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    drop(listener);
}

/// Review round 3, Astra #25 and round-2 #22 partial (2026-12-14): a failed `launchctl print` (not exit 113, "no such
/// service") is unknown, never "not running". `app.stop` fails, the stopped app's verify line is red `unknown`, and
/// `app.remove` stops before it deletes anything. Before, the failure read as "not running": the stop answered exit 0
/// and the remove deleted the plist and the receipt beneath a running agent.
#[test]
fn a_failed_launchctl_print_is_unknown_not_stopped() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut rig = Rig::new("", port);
    let r = rig.owner("app.install", "sess");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let root = rig.root.clone();
    let lc = root.join("fake-launchctl");
    script(
        &lc,
        &format!(
            "case \"$1\" in\n  bootout) exit \"$(cat '{r}/bootout.exit')\";;\n  print) echo \"state = $(cat '{r}/print.state')\"; exit \"$(cat '{r}/print.exit')\";;\nesac\nexit 0\n",
            r = root.display()
        ),
    );
    let me = std::fs::metadata(rig.state()).unwrap().uid();
    let set = |bootout: &str, print: &str, state: &str| {
        std::fs::write(root.join("bootout.exit"), bootout).unwrap();
        std::fs::write(root.join("print.exit"), print).unwrap();
        std::fs::write(root.join("print.state"), state).unwrap();
    };
    rig.restart(|c| {
        c.owner_uid = Some(me);
        c.launchctl = lc.clone();
    });
    // bootout fails and print fails with exit 1 (not 113): unknown.
    set("5", "1", "not running");
    let r = rig.owner("app.stop", "sess");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("unknown"), "{err}");
    // The verify line of the stopped app with print failing: red `unknown`.
    set("0", "1", "not running");
    let line = rig
        .verify_apps()
        .into_iter()
        .find(|(c, _, _)| c == "session_agent.sess")
        .unwrap();
    assert_eq!((line.1.as_str(), line.2), ("unknown", false), "{line:?}");
    // app.remove with print failing: refused, nothing removed.
    set("5", "1", "not running");
    let plist = root.join("LaunchAgents/co.boldos.app.sess.plist");
    let receipt = rig.state().join("receipts/app-sess.json");
    assert!(plist.is_file() && receipt.is_file());
    let remove = |rig: &Rig| {
        rig.call(
            Class::Root,
            true,
            "app.remove",
            obj(vec![("app", s("sess"))]),
        )
    };
    let r = remove(&rig);
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("nothing was removed"), "{err}");
    // Negative control for round-5 #15: nothing changed, so the envelope says so.
    assert!(!r.envelope.changed);
    assert!(
        plist.is_file() && receipt.is_file(),
        "plist and receipt stay"
    );
    // And with the agent positively running: refused the same way.
    set("5", "0", "running");
    assert_eq!(remove(&rig).exit, ExitCode::VerifyFailed);
    assert!(plist.is_file() && receipt.is_file());
    // Review r4, Astra #22: the exposure goes first, so a remove refused at the agent has changed it. The answer says
    // so (`exposure_changed`), never "nothing was removed". Here a stale receipt (no tailscale on the box) is dropped.
    let exposed = rig.state().join("receipts/expose-sess.json");
    std::fs::write(
        &exposed,
        r#"{"v":1,"app":"sess","mode":"tailnet","port":8999}"#,
    )
    .unwrap();
    let r = remove(&rig);
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope.data);
    assert!(!exposed.exists(), "the exposure was changed");
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(
        err.contains("tailnet exposure was already turned off")
            && !err.contains("nothing was removed"),
        "{err}"
    );
    let data = r.envelope.data.clone().unwrap();
    assert_eq!(
        data.get("exposure_changed").and_then(Value::as_bool),
        Some(true)
    );
    // Round-5 review, Astra #15 (2026-12-14): the envelope's own `changed` agrees with `data.exposure_changed`.
    assert!(r.envelope.changed, "{:?}", r.envelope);
    assert!(plist.is_file() && receipt.is_file());
    // Loaded and not running is not gone (m6, 2026-12-18): refused the same way.
    set("5", "0", "not running");
    assert_eq!(remove(&rig).exit, ExitCode::VerifyFailed);
    assert!(plist.is_file() && receipt.is_file());
    // Negative controls: print says "no such service" (113): a good stop and a good remove.
    set("5", "113", "running");
    assert_eq!(rig.owner("app.stop", "sess").exit, ExitCode::Ok);
    let r = remove(&rig);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!plist.exists() && !receipt.exists());
    drop(listener);
}

/// Opus round 3, O-R6 (2026-12-14): an `app.stop` pre-empts an `app.start` of the same app that is waiting for its row's
/// ready probe. The fake supervisor's `start` waits (up to 30 s) until a `stop` of the row arrives, as the real one now
/// ends a start's wait when the row is stopped by request. Before, the stop answered exit 5 at once and the owner could
/// not stop the app until the start's wait ran out.
#[test]
fn a_stop_preempts_a_start_of_the_same_app() {
    let rig = Rig::new("", 11506);
    let r = rig.owner("app.install", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let root = rig.root.clone();
    script(
        &root.join("fake-sup"),
        &format!(
            "echo \"$1 $2\" >> '{r}/sup.log'\ncase \"$1\" in\n  status) printf '{{\"ok\":true,\"children\":[{{\"id\":\"demo\",\"state\":\"%s\"}}]}}\\n' \"$(cat '{r}/rowstate' 2>/dev/null || echo running)\";;\n  start) rm -f '{r}/stopped'; i=0; while [ ! -e '{r}/stopped' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; if [ -e '{r}/stopped' ]; then echo '{{\"ok\":false,\"error\":\"stopped by request while starting\"}}'; else echo '{{\"ok\":true}}'; fi;;\n  stop) touch '{r}/stopped'; echo '{{\"ok\":true}}';;\nesac\nexit 0\n",
            r = root.display()
        ),
    );
    std::fs::write(root.join("rowstate"), "stopped").unwrap();
    std::fs::write(root.join("sup.log"), "").unwrap(); // the install's own `start demo` line
    std::thread::scope(|sc| {
        let start = sc.spawn(|| rig.owner("app.start", "demo"));
        // Wait until the start is inside its row start.
        let t0 = std::time::Instant::now();
        while !std::fs::read_to_string(root.join("sup.log"))
            .unwrap_or_default()
            .contains("start demo")
        {
            assert!(t0.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        let t1 = std::time::Instant::now();
        let stop = rig.owner("app.stop", "demo");
        let took = t1.elapsed();
        assert_eq!(stop.exit, ExitCode::Ok, "{:?}", stop.envelope.error);
        assert!(took < Duration::from_secs(10), "the stop took {took:?}");
        let start = start.join().unwrap();
        assert_eq!(start.exit, ExitCode::StateConflict, "{:?}", start.envelope);
        let err = start.envelope.error.clone().unwrap_or_default();
        assert!(err.contains("cancelled by an app.stop"), "{err}");
    });
    assert!(rig.read("config/desired.json").contains("\"stopped\""));
    // Negative control: a stop with no start in flight is a plain stop.
    std::fs::write(root.join("stopped"), "").unwrap();
    assert_eq!(rig.owner("app.stop", "demo").exit, ExitCode::Ok);
}

#[test]
fn the_session_agent_is_needs_login_until_the_owner_logs_in() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut rig = Rig::new("", port);
    let r = rig.owner("app.install", "sess");
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let plist =
        std::fs::read_to_string(rig.root.join("LaunchAgents/co.boldos.app.sess.plist")).unwrap();
    assert!(plist.contains("<key>LimitLoadToSessionType</key><string>Aqua</string>"));
    assert!(
        plist.contains("= &quot;4242&quot; ] || exit 0; [ ! -e"),
        "{plist}"
    );
    let marker = rig.state().join("apps/sess.stopped");
    assert!(plist.contains(&marker.display().to_string()), "{plist}");
    // app.stop leaves a root-owned marker that the plist guard tests, so the stop outlives the next login;
    // app.start removes it. The desired state is recorded either way.
    assert!(!marker.exists());
    let r = rig.owner("app.stop", "sess");
    assert!(marker.is_file(), "{:?}", r.envelope.error);
    assert_eq!(std::fs::metadata(&marker).unwrap().mode() & 0o022, 0);
    assert!(rig.read("config/desired.json").contains("\"stopped\""));
    rig.owner("app.start", "sess");
    assert!(!marker.exists());
    assert!(rig.read("config/desired.json").contains("\"started\""));
    let bin = rig.root.join("BoldOS/bin/bold-sess").display().to_string();
    assert!(plist.contains(&bin), "{plist}");
    assert_eq!(
        rig.verify_apps(),
        [("session_agent.sess".into(), "needs_login".into(), true)]
    );

    // The owner is logged in now: the line is a real http probe. Down first, then a server answers.
    let lc = rig.root.join("fake-launchctl");
    script(&lc, "echo 'state = running'\n");
    rig.restart(|c| c.launchctl = lc.clone());
    drop(listener);
    let v = rig.verify_apps();
    assert_eq!((v[0].1.as_str(), v[0].2), ("down", false), "{v:?}");
    let l = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let t = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut c, _) = l.accept().unwrap();
        let mut buf = [0u8; 256];
        let n = c.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("GET /v1/models "));
        c.write_all(b"HTTP/1.0 200 OK\r\n\r\n{}").unwrap();
    });
    let v = rig.verify_apps();
    t.join().unwrap();
    assert_eq!(v, [("session_agent.sess".into(), "200".into(), true)]);
}

/// Round-5 review, Astra #6 (2026-12-14): a stop or a reload the supervisor did not take (no answer, P5's fail-closed
/// `launchctl print`, exit 77) was a note, and the remove deleted the receipt and purged the data beneath the live row
/// with exit 0. Now it fails first, keeps the receipt and the data, and a later remove finishes.
#[test]
fn a_remove_the_supervisor_did_not_take_keeps_the_receipt_and_the_data() {
    let rig = Rig::new("", 11512);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let data = rig.state().join("data/apps/demo");
    assert!(data.join("models").is_dir());
    let remove = || {
        rig.call(
            Class::Root,
            true,
            "app.remove",
            obj(vec![("app", s("demo")), ("purge", b(true))]),
        )
    };
    for refused in ["stop", "reload"] {
        let flag = rig.root.join(format!("refuse-{refused}"));
        std::fs::write(&flag, "").unwrap();
        let r = remove();
        assert_eq!(
            r.exit,
            ExitCode::VerifyFailed,
            "{refused}: {:?}",
            r.envelope
        );
        let err = r.envelope.error.clone().unwrap_or_default();
        assert!(
            err.contains(&format!("did not take the {refused}")),
            "{err}"
        );
        assert!(r.envelope.changed == (refused == "reload"), "{refused}");
        assert!(
            rig.state().join("receipts/app-demo.json").is_file(),
            "{refused}"
        );
        assert!(data.join("models").is_dir(), "{refused}: no purge");
        assert!(
            rig.root.join("BoldOS/components/demo").exists(),
            "{refused}"
        );
        std::fs::remove_file(&flag).unwrap();
    }
    // Negative control: the supervisor answers, and the same remove finishes.
    let r = remove();
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.state().join("receipts/app-demo.json").exists());
    assert!(!data.exists(), "purged");
}

/// Round-7 review, Astra N4 (2026-12-14): a row absent from the supervisor's children was read as stopped, and the
/// reload answers ok while a removed row's retirement is still pending (its s6-supervise has not exited: a service
/// with a long grace, Ollama). The purge then deleted the data beneath the live service. Now a purge needs the row's
/// service dir to be gone (the supervisor moves it aside only once the row has exited); otherwise it refuses and keeps
/// the receipt and the data, and a later remove finishes.
#[test]
fn a_purge_waits_for_the_supervisor_to_finish_retiring_the_row() {
    let rig = Rig::new("", 11514);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let data = rig.state().join("data/apps/demo");
    assert!(data.join("models").is_dir());
    // The service survived a supervisor restart outside its children, and its retirement is pending: the supervisor
    // still has the row's service dir.
    std::fs::write(rig.root.join("kids"), "").unwrap();
    let scan = rig.root.join("sup-root/sup/sup/scan/demo");
    std::fs::create_dir_all(&scan).unwrap();
    let remove = |purge: bool| {
        rig.call(
            Class::Root,
            true,
            "app.remove",
            obj(vec![("app", s("demo")), ("purge", b(purge))]),
        )
    };
    let r = remove(true);
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("not finished retiring demo"), "{err}");
    assert!(r.envelope.changed, "the fragment went and the reload ran");
    assert!(rig.state().join("receipts/app-demo.json").is_file());
    assert!(data.join("models").is_dir(), "no purge beneath a live row");
    assert!(rig.root.join("BoldOS/components/demo").exists());
    // The retirement finishes (the supervisor moves the dir aside): the same remove purges.
    std::fs::remove_dir_all(&scan).unwrap();
    let r = remove(true);
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(!rig.state().join("receipts/app-demo.json").exists());
    assert!(!data.exists(), "purged");
}

/// Negative control for the test above: a remove without `purge` deletes no data, so a pending retirement does not
/// stop it.
#[test]
fn a_remove_without_purge_does_not_wait_for_the_retirement() {
    let rig = Rig::new("", 11515);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    std::fs::write(rig.root.join("kids"), "").unwrap();
    std::fs::create_dir_all(rig.root.join("sup-root/sup/sup/scan/demo")).unwrap();
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("demo")), ("purge", b(false))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert!(rig.state().join("data/apps/demo/models").is_dir(), "kept");
}

/// Round-7 review, Astra N8 (2026-12-14): the supervisor recorded the owner's stop (and saved it), but the row did not
/// read down in time, so the stop answered `ok: false` with `persisted`. The refusal said `changed: false`, while the
/// row stays stopped by request across supervisor restarts. Now it says `changed: true`. Negative control: a stop the
/// supervisor never took (exit 77, no `persisted`) still says `changed: false`.
#[test]
fn a_remove_whose_stop_was_recorded_but_not_finished_reports_a_change() {
    let rig = Rig::new("", 11516);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let remove = || {
        rig.call(
            Class::Root,
            true,
            "app.remove",
            obj(vec![("app", s("demo")), ("purge", b(false))]),
        )
    };
    for (flag, recorded) in [("stop-timeout", true), ("refuse-stop", false)] {
        let f = rig.root.join(flag);
        std::fs::write(&f, "").unwrap();
        let r = remove();
        assert_eq!(r.exit, ExitCode::VerifyFailed, "{flag}: {:?}", r.envelope);
        assert!(
            r.envelope
                .error
                .clone()
                .unwrap_or_default()
                .contains("did not take the stop"),
            "{flag}: {:?}",
            r.envelope.error
        );
        assert_eq!(r.envelope.changed, recorded, "{flag}");
        assert!(
            rig.state().join("receipts/app-demo.json").is_file(),
            "{flag}"
        );
        std::fs::remove_file(&f).unwrap();
    }
}

/// Round-6 review, Opus B1 (2026-12-14): the first remove stopped the row and wrote the registry without the app, then
/// the reload failed. After the supervisor reloads or restarts without the row, its stop answers "no such registry id",
/// and the retry matched only "is not a supervised child", so every retry was refused. Now the remove reads the
/// supervisor's status first and treats a row absent from its children as stopped.
#[test]
fn a_remove_retried_after_the_supervisor_dropped_the_row_finishes() {
    let rig = Rig::new("", 11513);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let remove = || {
        rig.call(
            Class::Root,
            true,
            "app.remove",
            obj(vec![("app", s("demo")), ("purge", b(false))]),
        )
    };
    let refuse = |verb: &str| std::fs::write(rig.root.join(format!("refuse-{verb}")), "").unwrap();
    let allow = |verb: &str| std::fs::remove_file(rig.root.join(format!("refuse-{verb}"))).unwrap();
    refuse("reload");
    let r = remove();
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    assert!(!rig
        .state()
        .join("registry/registry.d/app-demo.json")
        .exists());
    // The profile stays until the supervisor has dropped the row; the retry finds it with no fragment.
    assert!(rig.state().join("sandbox/demo.sb").is_file());
    allow("reload");
    // The supervisor restarts from the registry on disk: the row is gone from it.
    std::fs::write(rig.root.join("kids"), "").unwrap();
    // Negative control: with no status to read, the stop's "no such registry id" is still a refusal (fail closed).
    refuse("status");
    let r = remove();
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    let err = r.envelope.error.clone().unwrap_or_default();
    assert!(err.contains("no such registry id"), "{err}");
    assert!(rig.state().join("receipts/app-demo.json").is_file());
    allow("status");
    // The status says the row is not a child: the retry finishes.
    let r = remove();
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert!(!rig.state().join("receipts/app-demo.json").exists());
    assert!(
        !rig.state().join("sandbox/demo.sb").exists(),
        "review round 2, finding 12: the retry removes the profile"
    );
    let notes = format!("{:?}", r.envelope.data);
    assert!(notes.contains("not a child of the supervisor"), "{notes}");
}

/// `app.upgrade` of a catalogue app with a plain component (the Ollama shape): no manifest, so it asks for nothing
/// more and is tier 1. The new version goes beside the old, the rows move to it, the data stays.
#[test]
fn a_component_app_upgrades_beside_the_old_version_and_keeps_its_data() {
    let rig = Rig::new("", 11501);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let models = rig.state().join("data/apps/demo/models/llama");
    std::fs::write(&models, "weights").unwrap();
    let pins = std::fs::read_to_string(rig.root.join("catalog/components.json")).unwrap();
    std::fs::write(
        rig.root.join("catalog/components.json"),
        pins.replace(r#""version":"1.0""#, r#""version":"1.1""#),
    )
    .unwrap();
    // A process still runs from the old dir after the switch (a fake ps): the old dir is kept and the answer says why.
    script(
        &rig.root.join("fake-ps"),
        &format!("echo '{}/demo'\n", rig.comp_dir().display()),
    );
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    let d = r.envelope.data.clone().unwrap();
    assert_eq!(d.str_of("from").as_deref(), Some("1.0"));
    assert_eq!(
        d.str_of("old_component").as_deref(),
        Some("kept: a process still runs from it")
    );
    let new = rig.root.join("BoldOS/components/demo/1.1");
    let frag = rig.read("registry/registry.d/app-demo.json");
    assert!(
        frag.contains(&format!("\"{}/demo\"", new.display())),
        "{frag}"
    );
    let cr = json::parse(&rig.read("receipts/component-demo.json")).unwrap();
    assert_eq!(cr.str_of("version").as_deref(), Some("1.1"));
    let rc = json::parse(&rig.read("receipts/app-demo.json")).unwrap();
    assert_eq!(
        rc.field("upgraded_from")
            .and_then(|f| f.str_of("version"))
            .as_deref(),
        Some("1.0")
    );
    assert_eq!(std::fs::read_to_string(&models).unwrap(), "weights");
    let v = rig.verify_apps();
    assert!(
        v.contains(&("component.demo".into(), "1.1".into(), true)),
        "{v:?}"
    );
    // Negative control: with the pin installed there is nothing to upgrade.
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.envelope.data.unwrap().str_of("state").as_deref(),
        Some("up_to_date")
    );
}

// ── the row sandbox (docs/parts/sandbox.md) ─────────────────────────────────────────────────────────

fn frag_doc(rig: &Rig) -> Value {
    json::parse(&rig.read("registry/registry.d/app-demo.json")).unwrap()
}

fn words(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_arr)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn demo_row(doc: &Value) -> Value {
    doc.field("rows").and_then(Value::as_arr).unwrap()[0].clone()
}

fn got_of(v: &[(String, String, bool)], check: &str) -> Option<(String, bool)> {
    v.iter()
        .find(|(c, _, _)| c == check)
        .map(|(_, g, ok)| (g.clone(), *ok))
}

/// The row's run, its health command and its own temp dir; then verify follows what runs: the merged registry, the
/// supervisor's own copy and the running process's start (`runDigest`) must all have the wrapped run, and a missing
/// fragment is red (review round 2, findings 2, 5 and 8).
#[test]
fn the_row_sandbox_is_checked_against_what_runs() {
    let rig = Rig::new("", 11521);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let row = demo_row(&frag_doc(&rig));
    let run = words(row.field("run"));
    let w = bold_proto::sandbox::split(&run).unwrap().unwrap();
    // The health command runs in the same profile, then its own command.
    let health = words(row.field("health").and_then(|h| h.field("cmd")));
    let hw = bold_proto::sandbox::split(&health).unwrap().unwrap();
    assert_eq!(hw.profile, w.profile);
    assert!(hw.run[0].ends_with("/bold-canary"), "{health:?}");
    // Its own temp dir in its data dir, made; the shared temp dirs are not in the profile.
    let tmp = row.field("env").and_then(|e| e.str_of("TMPDIR")).unwrap();
    assert!(tmp.ends_with("data/apps/demo/.boldos/tmp/demo"), "{tmp}");
    assert!(Path::new(&tmp).is_dir());
    assert!(!std::fs::read_to_string(w.profile)
        .unwrap()
        .contains("/private/var/folders"));
    // The receipt keeps what the install decided: the template and the profiles.
    let rc = json::parse(&rig.read("receipts/app-demo.json")).unwrap();
    let sb = rc.field("sandbox").unwrap();
    assert_eq!(sb.field("template").and_then(Value::as_i64), Some(2));
    assert!(json::to_string(sb).contains("demo.sb"), "{sb:?}");
    let green = ("profile".to_string(), true);
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(green.clone())
    );

    // No green without evidence (review round 3, findings 2 and 13): a running process with no start record of its own,
    // a supervisor that does not answer, a supervisor registry that is missing or a link, a missing merged registry.
    let unverified = Some(("unverified".to_string(), false));
    std::fs::write(rig.root.join("no-record"), "").unwrap();
    assert_eq!(got_of(&rig.verify_apps(), "sandbox.demo"), unverified);
    std::fs::remove_file(rig.root.join("no-record")).unwrap();
    std::fs::write(rig.root.join("refuse-status"), "").unwrap();
    assert_eq!(got_of(&rig.verify_apps(), "sandbox.demo"), unverified);
    std::fs::remove_file(rig.root.join("refuse-status")).unwrap();
    let sup_reg = rig.root.join("sup-root/sup/sup/registry.json");
    let sup_text = std::fs::read_to_string(&sup_reg).unwrap();
    std::fs::remove_file(&sup_reg).unwrap();
    let unread = Some(("supervisor_unread".to_string(), false));
    assert_eq!(got_of(&rig.verify_apps(), "sandbox.demo"), unread);
    let elsewhere = rig.root.join("elsewhere.json");
    std::fs::write(&elsewhere, &sup_text).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &sup_reg).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        unread,
        "a link is not followed"
    );
    std::fs::remove_file(&sup_reg).unwrap();
    std::fs::write(&sup_reg, &sup_text).unwrap();
    let merged_path = rig.state().join("registry/registry.json");
    let merged_text = std::fs::read_to_string(&merged_path).unwrap();
    std::fs::remove_file(&merged_path).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("registry_unread".into(), false))
    );
    std::fs::write(&merged_path, &merged_text).unwrap();
    // A row with no process (stopped, idle) needs no start record.
    std::fs::rename(rig.root.join("proc-demo"), rig.root.join("proc-demo.kept")).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(green.clone())
    );
    std::fs::rename(rig.root.join("proc-demo.kept"), rig.root.join("proc-demo")).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(green.clone())
    );

    // The running pid started from the wrapped run: green. From another run (one from before its profile): red.
    std::fs::write(
        rig.root.join("digest"),
        bold_proto::sandbox::run_digest(&run),
    )
    .unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(green.clone())
    );
    std::fs::write(
        rig.root.join("digest"),
        bold_proto::sandbox::run_digest(w.run),
    )
    .unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("started_stale".into(), false))
    );
    std::fs::remove_file(rig.root.join("digest")).unwrap();

    // The supervisor kept an older registry (it keeps the previous one when a new one does not parse): red.
    let sup_reg = rig.root.join("sup-root/sup/sup/registry.json");
    std::fs::create_dir_all(sup_reg.parent().unwrap()).unwrap();
    let merged = rig.read("registry/registry.json");
    let old = merged.replace(
        &json::to_string(row.field("run").unwrap()),
        &json::to_string(&json::arr(w.run.iter().map(|x| s(x)).collect())),
    );
    assert_ne!(old, merged, "the run was replaced");
    std::fs::write(&sup_reg, &old).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("supervisor_stale".into(), false))
    );
    std::fs::write(&sup_reg, &merged).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(green.clone())
    );
    // The merged registry itself is older than the fragment: red.
    std::fs::write(rig.state().join("registry/registry.json"), &old).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("registry_stale".into(), false))
    );
    std::fs::write(rig.state().join("registry/registry.json"), &merged).unwrap();
    // A missing fragment is red, not silence.
    let f = rig.state().join("registry/registry.d/app-demo.json");
    let text = std::fs::read_to_string(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("missing".into(), false))
    );
    std::fs::write(&f, text).unwrap();
    assert_eq!(got_of(&rig.verify_apps(), "sandbox.demo"), Some(green));
}

/// An unwrapped row is red when its receipt is of this template and nothing exempts it; `none` (info) only when the
/// receipt predates the template. `app upgrade` with the pin unchanged then refreshes the sandbox, with a health check;
/// a refresh whose health fails puts everything back, and a refused reload in that rollback is reported (review round
/// 2, findings 5, 9 and 10).
#[test]
fn an_unwrapped_row_is_red_and_an_upgrade_refreshes_it() {
    let rig = Rig::new("", 11522);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let f = rig.state().join("registry/registry.d/app-demo.json");
    let wrapped = std::fs::read_to_string(&f).unwrap();
    let mut doc = frag_doc(&rig);
    let mut row = demo_row(&doc);
    let run = words(row.field("run"));
    let inner = bold_proto::sandbox::program(&run).to_vec();
    row.set("run", json::arr(inner.iter().map(|x| s(x)).collect()));
    doc.set("rows", json::arr(vec![row]));
    let unwrapped = json::to_string(&doc);
    std::fs::write(&f, &unwrapped).unwrap();
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("unwrapped".into(), false))
    );
    // A receipt from before the row sandbox: info, with the command that installs the profile.
    let rp = rig.state().join("receipts/app-demo.json");
    let mut rc = json::parse(&std::fs::read_to_string(&rp).unwrap()).unwrap();
    if let Value::Obj(kv) = &mut rc {
        kv.retain(|(k, _)| k != "sandbox");
    }
    std::fs::write(&rp, json::to_string(&rc)).unwrap();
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
        .find(|l| l.check == "sandbox.demo")
        .unwrap();
    assert_eq!((l.got.as_str(), l.failed()), ("none", false));
    assert!(l.detail.contains("boldos app upgrade demo"), "{}", l.detail);

    // The refresh's health fails (the row does not come up): everything goes back.
    std::fs::write(rig.root.join("rowstate"), "failed").unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    let d = r.envelope.data.clone().unwrap();
    assert_eq!(d.str_of("state").as_deref(), Some("sandbox_refresh_failed"));
    assert_eq!(d.str_of("outcome").as_deref(), Some("restored"), "{d:?}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), unwrapped);
    assert!(json::parse(&std::fs::read_to_string(&rp).unwrap())
        .unwrap()
        .field("sandbox")
        .is_none());
    // helperd's next try of an open journal (`apprecover::retry_loop`).
    let again = |rig: &Rig| {
        bold_helperd::apprecover::retry(&bold_helperd::Ctx::open(rig.cfg.clone()).unwrap());
        assert!(!rig.state().join("apps/demo.upgrade-open.json").exists());
    };
    // A refused reload: the refresh fails, and the rollback's own reload, refused too, is reported.
    std::fs::remove_file(rig.root.join("rowstate")).unwrap();
    std::fs::write(rig.root.join("refuse-reload"), "").unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_ne!(r.exit, ExitCode::Ok);
    let d = r.envelope.data.clone().unwrap();
    assert_eq!(d.str_of("outcome").as_deref(), Some("partial"), "{d:?}");
    assert!(json::to_string(&d).contains("reload"), "{d:?}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), unwrapped);
    // The rollback's reload was refused too: the old rows are not started again on a registry that may be the failed
    // one (review round 3, finding 6).
    assert!(json::to_string(&d).contains("not started again"), "{d:?}");
    std::fs::remove_file(rig.root.join("refuse-reload")).unwrap();
    again(&rig);
    // A refused stop: the old process keeps its old profile, so the refresh fails (review round 3, finding 3).
    std::fs::write(rig.root.join("stop-timeout"), "").unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    let d = r.envelope.data.clone().unwrap();
    assert_eq!(d.str_of("failed").as_deref(), Some("stop"), "{d:?}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), unwrapped);
    std::fs::remove_file(rig.root.join("stop-timeout")).unwrap();
    again(&rig);

    // The row starts but does not get ready, before and after: the refresh fails, and no open journal blocks the app
    // (the next upgrade may be its repair).
    std::fs::write(rig.root.join("not-ready"), "").unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    assert!(!rig.state().join("apps/demo.upgrade-open.json").exists());
    assert_eq!(std::fs::read_to_string(&f).unwrap(), unwrapped);
    std::fs::remove_file(rig.root.join("not-ready")).unwrap();
    // A crash between the row's stop and its start: the next start puts the old rows back and starts them. Before the
    // refresh had a journal, the row stayed down and read as stopped by a person.
    let die = rig.state().join("apps/demo.test-die-at");
    std::fs::write(&die, "refresh crash").unwrap();
    assert_eq!(rig.owner("app.upgrade", "demo").exit, ExitCode::Internal);
    std::fs::remove_file(&die).unwrap();
    let starts = |rig: &Rig| {
        let log = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
        log.matches("start demo").count()
    };
    let n = starts(&rig);
    again(&rig);
    assert_eq!(starts(&rig), n + 1);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), unwrapped);

    // The refresh: the row is wrapped again, verify is green, and the receipt records it.
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.exit,
        ExitCode::Ok,
        "{:?} {:?}",
        r.envelope.error,
        r.envelope.data
    );
    assert_eq!(
        r.envelope.data.clone().unwrap().str_of("state").as_deref(),
        Some("sandbox_refreshed")
    );
    assert_eq!(std::fs::read_to_string(&f).unwrap(), wrapped);
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("profile".into(), true))
    );

    // A profile-only change (the run is the same): the process that runs it started with the old text, so the refresh
    // needs a new process. A stop that answers ok but leaves the same pid fails the refresh (review round 3, finding 3).
    let prof = rig.state().join("sandbox/demo.sb");
    let good = std::fs::read_to_string(&prof).unwrap();
    let restart = |rig: &Rig| {
        for verb in ["stop", "start"] {
            let o = std::process::Command::new(rig.root.join("fake-sup"))
                .args([verb, "demo"])
                .output()
                .unwrap();
            assert!(o.status.success(), "{verb}");
        }
    };
    std::fs::write(&prof, good.replace("11434", "11435")).unwrap();
    restart(&rig);
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("differs".into(), false))
    );
    std::fs::write(rig.root.join("stop-noop"), "").unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::VerifyFailed, "{:?}", r.envelope);
    assert!(
        r.envelope
            .error
            .as_deref()
            .unwrap_or("")
            .contains("same process"),
        "{:?}",
        r.envelope.error
    );
    std::fs::remove_file(rig.root.join("stop-noop")).unwrap();
    // The rollback put the old text back; its process still runs from it.
    assert_eq!(
        std::fs::read_to_string(&prof).unwrap(),
        good.replace("11434", "11435")
    );
    let pid_before = std::fs::read_to_string(rig.root.join("proc-demo")).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    assert_eq!(std::fs::read_to_string(&prof).unwrap(), good);
    assert_ne!(
        std::fs::read_to_string(rig.root.join("proc-demo")).unwrap(),
        pid_before
    );
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("profile".into(), true))
    );
    // A timer that is in a run: the refresh fires a new run, and that run may be over before the first look. Between
    // two runs a timer has no process, so the refresh is done. (The same row as a server would be down.)
    std::fs::write(&prof, good.replace("11434", "11435")).unwrap();
    std::fs::write(rig.root.join("timer"), "").unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let d = r.envelope.data.clone().unwrap();
    assert_eq!(
        d.field("restarted").and_then(Value::as_arr).map(Vec::len),
        Some(1),
        "{d:?}"
    );
    assert_eq!(std::fs::read_to_string(&prof).unwrap(), good);
    std::fs::remove_file(rig.root.join("timer")).unwrap();
    restart(&rig);
    // A row that does not run now (an idle on-demand row, a timer between runs) is not woken: its next start is in
    // the new profile (review round 3, Opus 9).
    std::fs::write(&prof, good.replace("11434", "11435")).unwrap();
    std::fs::remove_file(rig.root.join("proc-demo")).unwrap();
    let log_before = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    let d = r.envelope.data.clone().unwrap();
    assert_eq!(
        d.field("restarted").and_then(Value::as_arr).map(Vec::len),
        Some(0),
        "{d:?}"
    );
    let log = std::fs::read_to_string(rig.root.join("sup.log")).unwrap();
    assert!(!log[log_before.len()..].contains("start demo"), "{log}");
    assert!(!rig.root.join("proc-demo").exists());
    assert_eq!(std::fs::read_to_string(&prof).unwrap(), good);
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("profile".into(), true))
    );
    // Negative control: nothing differs now, so the same upgrade changes nothing.
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.envelope.data.unwrap().str_of("state").as_deref(),
        Some("up_to_date")
    );
}

/// An upgrade whose new catalogue drops the row: the old row's profile goes, and a failed upgrade puts it back BEFORE
/// the rollback's reload (the fake supervisor lists the profiles at each reload). Review round 2, finding 10.
#[test]
fn an_upgrade_rollback_restores_the_profiles_before_its_reload() {
    let rig = Rig::new("", 11523);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let prof = rig.state().join("sandbox/demo.sb");
    let old_text = std::fs::read_to_string(&prof).unwrap();
    let pins = std::fs::read_to_string(rig.root.join("catalog/components.json")).unwrap();
    std::fs::write(
        rig.root.join("catalog/components.json"),
        pins.replace(r#""version":"1.0""#, r#""version":"1.1""#),
    )
    .unwrap();
    // The new catalogue names the row demo-two and drops demo; the fake supervisor knows only demo, so the start fails.
    let cat = std::fs::read_to_string(rig.root.join("catalog/catalog.json")).unwrap();
    std::fs::write(
        rig.root.join("catalog/catalog.json"),
        cat.replace(r#""rows":[{"id":"demo","#, r#""rows":[{"id":"demo-two","#),
    )
    .unwrap();
    let _ = std::fs::remove_file(rig.root.join("reload-profiles.log"));
    let r = rig.owner("app.upgrade", "demo");
    assert_ne!(r.exit, ExitCode::Ok, "{:?}", r.envelope);
    assert_eq!(std::fs::read_to_string(&prof).unwrap(), old_text);
    assert!(!rig.state().join("sandbox/demo-two.sb").exists());
    let log = std::fs::read_to_string(rig.root.join("reload-profiles.log")).unwrap();
    let last = log.lines().last().unwrap();
    assert!(
        last.contains("demo.sb") && !last.contains("demo-two.sb"),
        "{log}"
    );
}

/// A closed reader gate never strips a profile, a gate that cannot be read refuses, and a state a refresh cannot read
/// is never `up_to_date` (review round 3, findings 5 and 11).
#[test]
fn a_closed_gate_keeps_the_profiles_and_a_broken_state_is_not_up_to_date() {
    let rig = Rig::new("", 11525);
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    let f = rig.state().join("registry/registry.d/app-demo.json");
    let wrapped = std::fs::read_to_string(&f).unwrap();
    assert!(wrapped.contains("sandbox-exec"));
    // The gate closes (a rollback release with no mark): the upgrade changes nothing, and the row keeps its profile.
    let rel = rig.root.join("BoldOS/releases/0.1.1");
    std::fs::create_dir_all(&rel).unwrap();
    let prev = rig.root.join("BoldOS/previous");
    std::os::unix::fs::symlink("releases/0.1.1", &prev).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.envelope.data.unwrap().str_of("state").as_deref(),
        Some("up_to_date")
    );
    assert_eq!(std::fs::read_to_string(&f).unwrap(), wrapped);
    assert!(rig.state().join("sandbox/demo.sb").exists());
    // A `previous` that cannot be read as a link: not known, so the upgrade refuses and changes nothing.
    std::fs::remove_file(&prev).unwrap();
    std::fs::create_dir_all(&prev).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), wrapped);
    std::fs::remove_dir_all(&prev).unwrap();
    // The fragment without the app's row, then no fragment at all: an error, never up_to_date.
    std::fs::write(&f, r#"{"format":1,"rows":[]}"#).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope);
    assert!(
        r.envelope
            .error
            .as_deref()
            .unwrap_or("")
            .contains("no row demo"),
        "{:?}",
        r.envelope.error
    );
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("missing".into(), false))
    );
    std::fs::remove_file(&f).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(r.exit, ExitCode::StateConflict, "{:?}", r.envelope);
    std::fs::write(&f, &wrapped).unwrap();
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.envelope.data.unwrap().str_of("state").as_deref(),
        Some("up_to_date")
    );
}

/// The reader gate (review round 2, finding 4): the helper of a release before the row sandbox refuses a fragment
/// whose run starts with sandbox-exec, so after a rollback to it no registry could be rebuilt. While the release a
/// rollback goes back to has no `share/features/sandboxed-runs`, helperd writes no wrapper: verify says `deferred`
/// (info), and the registry stays one an older helper reads. With the mark the same install wraps.
#[test]
fn no_row_is_wrapped_while_the_rollback_release_cannot_read_one() {
    let rig = Rig::new("", 11524);
    let rel = rig.root.join("BoldOS/releases/0.1.1");
    std::fs::create_dir_all(&rel).unwrap();
    std::os::unix::fs::symlink("releases/0.1.1", rig.root.join("BoldOS/previous")).unwrap();
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    for f in [
        "registry/registry.d/app-demo.json",
        "registry/registry.json",
    ] {
        assert!(
            !rig.read(f).contains("sandbox-exec"),
            "{f}: {}",
            rig.read(f)
        );
    }
    assert!(!rig.state().join("sandbox/demo.sb").exists());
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
        .find(|l| l.check == "sandbox.demo")
        .unwrap();
    assert_eq!((l.got.as_str(), l.failed()), ("deferred", false), "{l:?}");
    assert!(l.detail.contains("releases/0.1.1"), "{}", l.detail);
    // No drift while the gate is closed: an upgrade with the pin unchanged changes nothing.
    let r = rig.owner("app.upgrade", "demo");
    assert_eq!(
        r.envelope.data.unwrap().str_of("state").as_deref(),
        Some("up_to_date")
    );
    // The gate opens (the rollback release now reads a sandboxed run): the line the install saved says so.
    std::fs::create_dir_all(rel.join("share/features")).unwrap();
    std::fs::write(rel.join("share/features/sandboxed-runs"), "x\n").unwrap();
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
        .find(|l| l.check == "sandbox.demo")
        .unwrap();
    assert_eq!(l.got, "deferred");
    assert_eq!(l.detail, "gate open: boldos app upgrade demo", "{l:?}");
    std::fs::remove_file(rel.join("share/features/sandboxed-runs")).unwrap();
    // Remove (a regen) works as before the row sandbox.
    let r = rig.call(
        Class::Root,
        true,
        "app.remove",
        obj(vec![("app", s("demo")), ("purge", b(true))]),
    );
    assert_eq!(r.exit, ExitCode::Ok, "{:?}", r.envelope.error);
    // With the mark, the same install wraps.
    std::fs::create_dir_all(rel.join("share/features")).unwrap();
    std::fs::write(rel.join("share/features/sandboxed-runs"), "x\n").unwrap();
    assert_eq!(rig.owner("app.install", "demo").exit, ExitCode::Ok);
    assert!(rig
        .read("registry/registry.d/app-demo.json")
        .contains("sandbox-exec"));
    assert_eq!(
        got_of(&rig.verify_apps(), "sandbox.demo"),
        Some(("profile".into(), true))
    );
}
