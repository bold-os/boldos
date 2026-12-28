//! The golden transcript (`docs/roadmap.md`, milestone 1d): one real helperd in test mode, driven through every
//! verb of the verb table, compared with a committed fixture (`tests/fixtures/golden/transcript.txt`). Each step
//! records the request, the reply, the new audit lines, the new events and every file added, changed or
//! removed under the state directory (the journal included). Time, ids, temp paths, pids and digests are
//! normalized. The fixture was made on the code before the crate split; the split must not change it.
//!
//! Not compared, because they depend on time or on other threads, not on the code: the guard thread's events
//! (`guard.*`, `disk.*`) and files, a Tier 0 call's audit line and `verb.call` event after the first one per
//! class and verb (they are coalesced per 10 s), the numbers under the keys in `TIME_KEYS`, the free space of
//! the real disk, and what the real process table says about `bold-lifeboat`.
//!
//! Every verb gets a reply here, but some only a refusal: `update.apply` and `update.rollback` (no anchor, no
//! previous release), `model.pull` (no ollama), `confirm` (no armed change), `survive.pre` (a red baseline), and
//! the CLI-local verbs helperd does not implement (exit 70). Their success paths are in `update.rs`, `deadman.rs`,
//! `survive.rs` and `apps.rs`, which assert on parts, not on a transcript.
//!
//! To write the fixture again (only on purpose, on code whose behaviour is meant to change):
//!   BOLD_GOLDEN_WRITE=1 cargo test -p bold-helperd --test golden

use bold_helperd::{Config, Server};
use bold_proto::client;
use bold_proto::json::{self, b, obj, s, Value};
use bold_proto::{Request, Response, Secret};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TEAM: &str = "ABCDE12345";

/// Numbers under these keys are time, sizes of the real disk, pids or counts that depend on timing.
const TIME_KEYS: &[&str] = &[
    "ts",
    "mono",
    "boot_ms",
    "dur_ms",
    "accept_ms",
    "at_ms",
    "until_ms",
    "age_ms",
    "expires_ms",
    "created_ms",
    "deadline_ms",
    "started_ms",
    "ended_ms",
    "pid",
    "free",
    "coalesced",
    "peer_uid",
    "seq",
    "uid",
    "timed_out",
    "bytes_today",
    "size",
    "tier0_coalesced",
    "written",
];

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

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

// ── normalization ───────────────────────────────────────────────────────────────────────────────

/// Replaces what changes from run to run with stable names: ids by the order they first appear.
#[derive(Default)]
struct Norm {
    roots: Vec<String>,
    /// This crate's directory (the fixture modules live under it).
    crate_dir: String,
    ids: HashMap<String, String>,
    counts: HashMap<char, usize>,
}

fn is_hex(c: u8) -> bool {
    c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
}

fn all(b: &[u8], f: impl Fn(u8) -> bool) -> bool {
    b.iter().all(|&c| f(c))
}

impl Norm {
    fn id(&mut self, kind: char, raw: &str) -> String {
        if let Some(n) = self.ids.get(raw) {
            return n.clone();
        }
        let c = self.counts.entry(kind).or_insert(0);
        *c += 1;
        let n = format!("<{kind}{c}>");
        self.ids.insert(raw.to_string(), n.clone());
        n
    }

    /// The length of a txn id at `b[i..]` (`t-<stamp>-<verb>-<4 hex>`), if one starts there.
    fn txn_len(b: &[u8], i: usize) -> Option<usize> {
        let r = &b[i..];
        if r.len() < 2 + 16 + 1 + 1 + 5
            || &r[..2] != b"t-"
            || !Self::stamp_at(r, 2)
            || r[18] != b'-'
        {
            return None;
        }
        let mut j = 19;
        while j < r.len() && (r[j].is_ascii_lowercase() || r[j] == b'.' || r[j] == b'-') {
            j += 1;
        }
        // The verb part ended at a hex digit or the end: back up to the last `-` followed by 4 hex digits.
        let mut k = j;
        while k < r.len() && is_hex(r[k]) {
            k += 1;
        }
        // Find `-hhhh` ending the id.
        for end in (23..=k.min(r.len())).rev() {
            if end >= 5
                && r[end - 5] == b'-'
                && all(&r[end - 4..end], is_hex)
                && (end == r.len() || !r[end].is_ascii_alphanumeric())
            {
                return Some(end);
            }
        }
        None
    }

    /// The length of an approval id at `b[i..]` (`disk-clean-caches_<4 hex>`), if one starts there.
    fn approval_len(b: &[u8], i: usize) -> Option<usize> {
        let r = &b[i..];
        let word = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-';
        let n = r.iter().take_while(|c| word(c)).count();
        let end = n + 5;
        (n > 1
            && r[0].is_ascii_lowercase()
            && r.len() >= end
            && r[n] == b'_'
            && all(&r[n + 1..end], is_hex)
            && (r.len() == end || !(r[end].is_ascii_alphanumeric() || r[end] == b'_')))
            .then_some(end)
    }

    /// `20261208t220237z` at `r[i..]`.
    fn stamp_at(r: &[u8], i: usize) -> bool {
        r.len() >= i + 16
            && all(&r[i..i + 8], |c| c.is_ascii_digit())
            && r[i + 8] == b't'
            && all(&r[i + 9..i + 15], |c| c.is_ascii_digit())
            && r[i + 15] == b'z'
    }

    /// `2026-12-08T22:02:37.123Z` at `r[i..]`.
    fn iso_at(r: &[u8], i: usize) -> bool {
        let pat = b"dddd-dd-ddTdd:dd:dd.dddZ";
        r.len() >= i + pat.len()
            && pat.iter().enumerate().all(|(k, &p)| {
                let c = r[i + k];
                if p == b'd' {
                    c.is_ascii_digit()
                } else {
                    c == p
                }
            })
    }

    fn text(&mut self, t: &str) -> String {
        let mut t = t.replace(&self.crate_dir, "<CRATE>");
        for r in self.roots.clone() {
            t = t.replace(&r, "<ROOT>");
        }
        let b = t.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        let boundary = |i: usize| i == 0 || !b[i - 1].is_ascii_alphanumeric();
        while i < b.len() {
            if boundary(i) {
                if let Some(n) = Self::txn_len(b, i) {
                    let id = self.id('t', &t[i..i + n]);
                    out.push_str(&id);
                    i += n;
                    continue;
                }
                if let Some(n) = Self::approval_len(b, i) {
                    let id = self.id('a', &t[i..i + n]);
                    out.push_str(&id);
                    i += n;
                    continue;
                }
                // `p_`, `j_` ids: a letter, `_`, 8 hex digits.
                if b.len() >= i + 10
                    && b[i].is_ascii_lowercase()
                    && b[i + 1] == b'_'
                    && all(&b[i + 2..i + 10], is_hex)
                    && (b.len() == i + 10 || !b[i + 10].is_ascii_alphanumeric())
                {
                    let id = self.id(b[i] as char, &t[i..i + 10]);
                    out.push_str(&id);
                    i += 10;
                    continue;
                }
                if Self::stamp_at(b, i) {
                    out.push_str("<stamp>");
                    i += 16;
                    continue;
                }
                if Self::iso_at(b, i) {
                    out.push_str("<iso>");
                    i += 24;
                    continue;
                }
                // A digest: 32 or more hex digits.
                let mut j = i;
                while j < b.len() && is_hex(b[j]) {
                    j += 1;
                }
                if j - i >= 32 && (j == b.len() || !b[j].is_ascii_alphanumeric()) {
                    out.push_str("<hex>");
                    i = j;
                    continue;
                }
            }
            let c = t[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
        out
    }

    fn value(&mut self, v: &Value) -> Value {
        match v {
            Value::Str(x) => Value::Str(self.text(x)),
            Value::Arr(a) => Value::Arr(a.iter().map(|x| self.value(x)).collect()),
            Value::Obj(kv) => {
                // The free space of the real disk.
                let disk_line = v.str_of("check").as_deref() == Some("disk.free");
                // The `guard/lifeboat` verify line reads the real process table.
                let lifeboat_line = v.str_of("check").as_deref() == Some("lifeboat");
                // Whether a `bold-lifeboat` runs on this box (the real process table).
                let lifeboat = v.get("configured_mode").is_some();
                Value::Obj(
                    kv.iter()
                        .map(|(k, x)| {
                            let nk = self.text(k);
                            let nx = match x {
                                Value::Arr(_) if k == "uids" => Value::Str("<uids>".into()),
                                _ if lifeboat_line
                                    && (k == "got" || k == "ok" || k == "detail") =>
                                {
                                    Value::Str("<proc>".into())
                                }
                                _ if lifeboat && (k == "running" || k == "pid") => {
                                    Value::Str("<proc>".into())
                                }
                                Value::Str(_) if disk_line && k == "got" => {
                                    Value::Str("<free>".into())
                                }
                                Value::Num(_)
                                    if TIME_KEYS.contains(&k.as_str()) || k.ends_with("_ms") =>
                                {
                                    Value::Str("<n>".into())
                                }
                                _ => self.value(x),
                            };
                            (nk, nx)
                        })
                        .collect(),
                )
            }
            other => other.clone(),
        }
    }

    /// A file's content: each JSON line normalized, other text by `text`.
    fn content(&mut self, bytes: &[u8]) -> String {
        let Ok(t) = std::str::from_utf8(bytes) else {
            return format!("<{} bytes, not text>", bytes.len());
        };
        if let Ok(v) = json::parse(t.trim()) {
            return json::to_string(&self.value(&v));
        }
        let mut out = Vec::new();
        for l in t.lines() {
            match json::parse(l) {
                Ok(v) if l.starts_with('{') => out.push(json::to_string(&self.value(&v))),
                _ => out.push(self.text(l)),
            }
        }
        out.join("\n")
    }
}

// ── the rig ─────────────────────────────────────────────────────────────────────────────────────

struct Rig {
    root: PathBuf,
    server: Option<Server>,
    norm: Norm,
    out: Vec<String>,
    /// The state tree as last seen: normalized path -> normalized content.
    seen: BTreeMap<String, String>,
    audit_seen: usize,
    events_seen: usize,
    /// Tier 0 `<class> <verb>` keys whose first audit line (or event) is already in the transcript.
    observed_audit: Vec<String>,
    observed_event: Vec<String>,
    step: usize,
    covered: Vec<String>,
}

impl Rig {
    fn new() -> Rig {
        let root = std::env::temp_dir().join(format!("bgold{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "state/receipts",
            "state/registry/registry.d",
            "staging",
            "catalog",
            "src/lib",
            "BoldOS/bin",
            "var/boldos/sup/logs/demo",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let r = root.display();
        // The component for `demo` (as in tests/apps.rs).
        script(&root.join("src/demo"), "exit 0\n");
        std::fs::write(root.join("src/lib/libdemo.1.dylib"), "lib").unwrap();
        std::os::unix::fs::symlink("libdemo.1.dylib", root.join("src/lib/libdemo.dylib")).unwrap();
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
        // `demo` (a component and a row), `lanapp` (installed, a row that can bind the LAN; tests/expose.rs).
        std::fs::write(
            root.join("catalog/catalog.json"),
            r#"{"format":1,"apps":[
  {"format":1,"id":"demo","name":"Demo","summary":"A test server","tier":"verified","component":"demo",
   "bundled":null,"data":["models"],"ports":[11434],
   "rows":[{"id":"demo","kind":"server","managed":"sup","expect":"up","port":11434,
     "run":["${component}/demo","serve"],
     "env":{"OLLAMA_HOST":"127.0.0.1:11434","OLLAMA_MODELS":"${data}/models","HOME":"${data}"},
     "ready":{"port":11434},"health":{"cmd":["${bin}/bold-canary","ollama"],"timeoutS":60,"everyS":300}}],
   "session_agent":null},
  {"format":1,"id":"lanapp","name":"Lan app","summary":"A row app that can bind the LAN","tier":"verified","component":null,"bundled":null,
   "data":[],"ports":[12000],
   "rows":[{"id":"lanapp","kind":"server","managed":"sup","expect":"up","port":12000,"run":["${bin}/bold-x"],
            "env":{"HOST":"127.0.0.1:12000"},"ready":{"port":12000},"health":{"cmd":["${bin}/bold-canary","x"]}}],
   "session_agent":null,
   "lan":{"env":{"HOST":"${lan}:12000"},"health_args":["--host","${lan}:12000"]}}
]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("state/receipts/app-lanapp.json"),
            "{\"v\":1,\"kind\":\"app\",\"id\":\"lanapp\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/registry/registry.d/app-lanapp.json"),
            r#"{"format":1,"rows":[{"id":"lanapp","kind":"server","managed":"sup","expect":"up","port":12000,"run":["/Library/BoldOS/bin/bold-x"],"env":{"HOST":"127.0.0.1:12000"},"ready":{"port":12000},"health":{"cmd":["/Library/BoldOS/bin/bold-canary","x"]}}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("var/boldos/sup/logs/demo/current"),
            "demo line one\ndemo line two\n",
        )
        .unwrap();
        std::fs::write(root.join("rowstate"), "running").unwrap();
        std::fs::write(root.join("team"), TEAM).unwrap();
        std::fs::write(root.join("macos"), "25A100\n").unwrap();
        std::fs::write(
            root.join("boottime"),
            "{ sec = 1765000000, usec = 0 } Sat Dec  6 00:00:00 2025\n",
        )
        .unwrap();
        std::fs::write(root.join("console"), "").unwrap();
        std::fs::write(root.join("ip.en0"), "192.168.1.20\n").unwrap();
        // Fakes for everything that would touch the box or the network.
        script(
            &root.join("fake-curl"),
            &format!(
                "echo \"$*\" >> '{r}/curl.log'\nout=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\ncp '{r}/payload.tgz' \"$out\"\n"
            ),
        );
        script(
            &root.join("fake-codesign"),
            &format!(
                "case \"$1\" in --verify) exit 0;; -dv) echo \"TeamIdentifier=$(cat '{r}/team')\" >&2;; esac\n"
            ),
        );
        script(
            &root.join("fake-sup"),
            &format!(
                "echo \"$1 $2\" >> '{r}/sup.log'\n[ \"$1\" = reload ] && mkdir -p '{r}/var/boldos/sup/sup' && cp '{r}/state/registry/registry.json' '{r}/var/boldos/sup/sup/registry.json'\ncase \"$1\" in\n  status) printf '{{\"ok\":true,\"children\":[{{\"id\":\"demo\",\"state\":\"%s\"}},{{\"id\":\"lanapp\",\"state\":\"running\"}}]}}\\n' \"$(cat '{r}/rowstate')\";;\n  start|restart) echo running > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  stop) echo stopped > '{r}/rowstate'; echo '{{\"ok\":true}}';;\n  *) echo '{{\"ok\":true}}';;\nesac\nexit 0\n"
            ),
        );
        script(&root.join("fake-ps"), "echo /sbin/launchd\n");
        script(
            &root.join("fake-ipconfig"),
            &format!("[ \"$1\" = getifaddr ] && cat '{r}/ip.'\"$2\" 2>/dev/null\n"),
        );
        script(
            &root.join("fake-tailscale"),
            &format!(
                "echo \"$*\" >> '{r}/ts.log'
case \"$*\" in
  'serve status') cat '{r}/serving' 2>/dev/null; exit 0 ;;
  'serve --bg --https='*) port=${{3#--https=}}; echo \"|-- / proxy http://127.0.0.1:$port\" >> '{r}/serving'; exit 0 ;;
  'serve --https='*' off') port=${{2#--https=}}
    grep -v \"127.0.0.1:$port\" '{r}/serving' > '{r}/serving.new' 2>/dev/null; mv -f '{r}/serving.new' '{r}/serving' 2>/dev/null; exit 0 ;;
esac
exit 1
"
            ),
        );
        script(
            &root.join("fake-launchctl"),
            &format!("echo \"$*\" >> '{r}/launchctl.log'\nexit 0\n"),
        );
        script(&root.join("fake-lsof"), "exit 0\n");
        script(&root.join("fake-sw_vers"), &format!("cat '{r}/macos'\n"));
        script(&root.join("fake-sysctl"), &format!("cat '{r}/boottime'\n"));

        // The lifeboat's rules file as the pkg installs it (dry run), owned by the test's uid (root in production).
        let me = std::fs::metadata(&root).unwrap();
        std::fs::create_dir_all(root.join("state/lifeboat")).unwrap();
        std::fs::write(
            root.join("state/lifeboat/rules.json"),
            format!("{{\"v\":1,\"mode\":\"dry-run\",\"uids\":[{}]}}\n", me.uid()),
        )
        .unwrap();
        let mut cfg = Config::under(&root, &fixtures().join("modules"));
        cfg.test_mode = true;
        cfg.svc_uid = Some(me.uid());
        cfg.svc_gid = Some(me.gid());
        cfg.catalog = root.join("catalog");
        cfg.boldos_root = root.join("BoldOS");
        cfg.staging = root.join("staging");
        cfg.svc_settle = Duration::from_millis(300);
        cfg.curl = root.join("fake-curl");
        cfg.codesign = root.join("fake-codesign");
        cfg.sup_exe = root.join("fake-sup");
        cfg.ps = root.join("fake-ps");
        cfg.owner_uid = Some(4242);
        cfg.console = root.join("console");
        cfg.tailscale = vec![root.join("fake-tailscale")];
        cfg.launchctl = root.join("fake-launchctl");
        cfg.lsof = root.join("fake-lsof");
        cfg.ipconfig = root.join("fake-ipconfig");
        cfg.sw_vers = root.join("fake-sw_vers");
        cfg.sysctl = root.join("fake-sysctl");
        cfg.survive_wait = Duration::from_millis(300);
        cfg.survive_poll = Duration::from_millis(20);
        cfg.script_timeout = Duration::from_secs(20);
        let server = Server::start(cfg).unwrap().reconciled();
        let mut norm = Norm::default();
        // The longest first, so `/private/var/...` is replaced before `/var/...`.
        let canon = root.canonicalize().unwrap().display().to_string();
        norm.roots = vec![canon, root.display().to_string()];
        norm.crate_dir = env!("CARGO_MANIFEST_DIR").to_string();
        let mut rig = Rig {
            root,
            server: Some(server),
            norm,
            out: Vec::new(),
            seen: BTreeMap::new(),
            audit_seen: 0,
            events_seen: 0,
            observed_audit: Vec::new(),
            observed_event: Vec::new(),
            step: 0,
            covered: Vec::new(),
        };
        rig.out.push("## start".to_string());
        rig.side_effects();
        rig
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn as_class(&self, class: &str) {
        let uid = std::fs::metadata(self.state()).unwrap().uid();
        std::fs::write(
            self.state().join("test-uid-map"),
            format!("{uid} {class}\n"),
        )
        .unwrap();
    }

    fn send(
        &mut self,
        class: &str,
        verb: &str,
        args: Value,
        tty: bool,
        pass: Option<&str>,
    ) -> Response {
        self.step += 1;
        let req = Request {
            id: format!("g{}", self.step),
            verb: verb.to_string(),
            args: args.clone(),
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty,
            passphrase: pass.map(|p| Secret::new(p.to_string())),
            delegate: None,
        };
        self.as_class(class);
        let sock = self.server.as_ref().unwrap().socket();
        let resp = client::call(&sock, &req).unwrap_or_else(|e| panic!("{verb}: {e:?}"));
        let a = json::to_string(&self.norm.value(&args));
        self.out.push(format!(
            "## {} {class} {verb} {a} tty={tty} pass={}",
            self.step,
            pass.is_some()
        ));
        let reply = self.norm.value(&resp.to_json());
        self.out.push(format!("reply {}", json::to_string(&reply)));
        if !self.covered.iter().any(|v| v == verb) {
            self.covered.push(verb.to_string());
        }
        resp
    }

    /// One call and its side effects. A reply with a job waits for the job first.
    fn call(&mut self, class: &str, verb: &str, args: Value, tty: bool) -> Response {
        self.call_p(class, verb, args, tty, None)
    }

    fn call_p(
        &mut self,
        class: &str,
        verb: &str,
        args: Value,
        tty: bool,
        pass: Option<&str>,
    ) -> Response {
        let r = self.send(class, verb, args, tty, pass);
        if let Some(job) = r.envelope.job.clone() {
            if verb != "job" && verb != "job.wait" {
                self.wait_job(&job);
            }
        }
        self.side_effects();
        r
    }

    /// Wait for a job without a transcript line of its own (its audit and event lines still land in the next
    /// diff, filtered as every Tier 0 line is).
    fn wait_job(&mut self, job: &str) {
        let req = Request {
            id: "gwait".into(),
            verb: "job.wait".into(),
            args: obj(vec![("job", s(job)), ("timeout", json::n(60.0))]),
            plan: None,
            caller: bold_proto::Caller::Cli,
            tty: false,
            passphrase: None,
            delegate: None,
        };
        self.as_class("owner");
        let sock = self.server.as_ref().unwrap().socket();
        let _ = client::call(&sock, &req);
        // The job thread writes its last event and file after the state it reports.
        std::thread::sleep(Duration::from_millis(300));
    }

    fn observe_key(v: &Value) -> Option<String> {
        let d = v.get("data")?;
        if d.num_of("tier") == Some(0.0) && d.str_of("result").as_deref() == Some("ok") {
            Some(format!(
                "{} {}",
                d.str_of("class").unwrap_or_default(),
                d.str_of("verb").unwrap_or_default()
            ))
        } else {
            None
        }
    }

    fn side_effects(&mut self) {
        // Audit lines.
        let audit = std::fs::read_to_string(self.state().join("audit.jsonl")).unwrap_or_default();
        let lines: Vec<&str> = audit.lines().collect();
        for l in &lines[self.audit_seen.min(lines.len())..] {
            let v = json::parse(l).unwrap();
            if let Some(k) = Self::observe_key(&v) {
                if self.observed_audit.contains(&k) {
                    continue;
                }
                self.observed_audit.push(k);
            }
            let n = self.norm.value(&v);
            self.out.push(format!("audit {}", json::to_string(&n)));
        }
        self.audit_seen = lines.len();
        // Events.
        let dir = self.state().join("events/helperd");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        let all: Vec<String> = files
            .iter()
            .flat_map(|f| {
                std::fs::read_to_string(f)
                    .unwrap_or_default()
                    .lines()
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .collect();
        for l in &all[self.events_seen.min(all.len())..] {
            let v = json::parse(l).unwrap();
            let id = v.str_of("id").unwrap_or_default();
            if id.starts_with("guard.") || id.starts_with("disk.") {
                continue;
            }
            if id == "verb.call" {
                if let Some(k) = Self::observe_key(&v) {
                    if self.observed_event.contains(&k) {
                        continue;
                    }
                    self.observed_event.push(k);
                }
            }
            let n = self.norm.value(&v);
            self.out.push(format!("event {}", json::to_string(&n)));
        }
        self.events_seen = all.len();
        // The state tree.
        let mut now = BTreeMap::new();
        let state = self.state();
        walk(&state, &state, &mut |rel, bytes| {
            if rel == "audit.jsonl" || rel == "test-uid-map" || rel.starts_with("events/") {
                return;
            }
            let k = self.norm.text(rel);
            let c = self.norm.content(bytes);
            now.insert(k, c);
        });
        for (k, c) in &now {
            match self.seen.get(k) {
                None => self.out.push(format!("state+ {k}: {c}")),
                Some(old) if old != c => self.out.push(format!("state~ {k}: {c}")),
                _ => {}
            }
        }
        for k in self.seen.keys() {
            if !now.contains_key(k) {
                self.out.push(format!("state- {k}"));
            }
        }
        self.seen = now;
    }
}

fn walk(base: &Path, dir: &Path, f: &mut dyn FnMut(&str, &[u8])) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    for p in entries {
        let rel = p.strip_prefix(base).unwrap().display().to_string();
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if m.is_dir() {
            walk(base, &p, f);
        } else if m.file_type().is_symlink() {
            let t = std::fs::read_link(&p)
                .map(|t| t.display().to_string())
                .unwrap_or_default();
            f(&rel, format!("-> {t}").as_bytes());
        } else if let Ok(bytes) = std::fs::read(&p) {
            f(&rel, &bytes);
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn a(k: &str, v: &str) -> Value {
    obj(vec![(k, s(v))])
}

fn none() -> Value {
    obj(vec![])
}

/// The reply's plan, job or approval id.
fn id_of(r: &Response, k: &str) -> String {
    let e = &r.envelope;
    match k {
        "plan" => e.plan.clone(),
        "job" => e.job.clone(),
        _ => e.data.as_ref().and_then(|d| d.str_of(k)),
    }
    .unwrap_or_else(|| panic!("no {k} in the reply: {:?}", e.error))
}

#[test]
fn every_verb_matches_the_golden_transcript() {
    let mut rig = Rig::new();
    // Tier 0 reads, owner.
    rig.call("owner", "status", none(), false);
    rig.call("owner", "verify", none(), false);
    rig.call("owner", "plan", a("preset", "server"), false);
    rig.call("owner", "approval", none(), false);
    rig.call("owner", "app", none(), false);
    rig.call("owner", "app", a("app", "demo"), false);
    rig.call("owner", "app", a("app", "no-such-app"), false);
    rig.call("owner", "survive", none(), false);
    rig.call("owner", "update", none(), false);
    // Module changes: a plan applied as a job, then a repair, then a Tier 2 repair by approval.
    let plan = rig.call("owner", "plan", none(), false);
    let plan_id = id_of(&plan, "plan");
    let applied = rig.call("owner", "apply", a("plan", &plan_id), false);
    let job = id_of(&applied, "job");
    rig.call("owner", "job", a("job", &job), false);
    rig.call(
        "owner",
        "job.wait",
        obj(vec![("job", s(&job)), ("timeout", json::n(30.0))]),
        false,
    );
    rig.call("owner", "module.repair", a("module", "power"), false);
    let asked = rig.call("owner", "module.repair", a("module", "disruptive"), false);
    let approval = id_of(&asked, "approval");
    rig.call("root", "approval.ok", a("approval", &approval), true);
    rig.call("owner", "module.repair", a("module", "disruptive"), false);
    rig.call("root", "module.repair", a("module", "disruptive"), true);
    // Setup, the passphrase, the approver, the lifeboat mode, confirm.
    rig.call(
        "root",
        "setup.apply",
        obj(vec![("preset", s("server")), ("filevault", s("keep"))]),
        true,
    );
    rig.call_p(
        "root",
        "approval.passphrase.set",
        none(),
        true,
        Some("correct horse battery staple"),
    );
    rig.call_p(
        "owner",
        "module.repair",
        a("module", "disruptive"),
        false,
        Some("correct horse battery staple"),
    );
    rig.call_p(
        "owner",
        "module.repair",
        a("module", "disruptive"),
        false,
        Some("wrong passphrase here"),
    );
    // Delegates (2026-12-17): a person names one; the token goes only to the vault; then it is removed.
    rig.call(
        "root",
        "approval.delegate.add",
        obj(vec![("name", s("ci")), ("scope", s("exposure"))]),
        true,
    );
    rig.call("owner", "approval", none(), false);
    rig.call("root", "approval.delegate.remove", a("name", "ci"), true);
    rig.call("root", "approval.reset", none(), true);
    rig.call("root", "lifeboat.arm", none(), true);
    rig.call("owner", "lifeboat.disarm", none(), false);
    // No VM runs in the test root: the verb answers that the slot has no verified holder.
    rig.call("owner", "vm.shutdown", a("slot", "1"), false);
    rig.call(
        "owner",
        "confirm",
        a("txn", "t-20261213t000000z-apply-0000"),
        false,
    );
    // Apps: install, start, stop, a model pull, remove.
    rig.call("owner", "app.install", a("app", "demo"), false);
    // An upgrade at the installed pin: nothing to do.
    rig.call("owner", "app.upgrade", a("app", "demo"), false);
    rig.call("owner", "logs", a("row", "demo"), false);
    rig.call("owner", "app.start", a("app", "demo"), false);
    rig.call("owner", "app.stop", a("app", "demo"), false);
    rig.call("owner", "model.pull", a("model", "llama3.2:1b"), false);
    // Rows.
    rig.call("owner", "svc.start", a("row", "demo"), false);
    rig.call("owner", "svc.stop", a("row", "demo"), false);
    rig.call("owner", "svc.restart", a("row", "demo"), false);
    rig.call(
        "root",
        "app.remove",
        obj(vec![("app", s("demo")), ("purge", b(true))]),
        true,
    );
    // Exposure.
    rig.call("owner", "expose.tailnet", a("app", "lanapp"), false);
    rig.call("owner", "expose.off", a("app", "lanapp"), false);
    rig.call("root", "expose.lan", a("app", "lanapp"), true);
    rig.call("owner", "expose.off", a("app", "lanapp"), false);
    // The dashboard link, survival, update.
    rig.call("owner", "dashboard.link", none(), false);
    rig.call("owner", "survive.pre", none(), false);
    rig.call("owner", "update.apply", none(), false);
    rig.call("owner", "update.rollback", none(), false);
    // The CLI-local verbs: helperd does not implement them (exit 70).
    rig.call("owner", "events", none(), false);
    rig.call("owner", "timeline", none(), false);
    rig.call("owner", "tokens", none(), false);
    rig.call("owner", "energy", none(), false);
    rig.call("owner", "energy.apps", none(), false);
    rig.call("owner", "battery", none(), false);
    rig.call("owner", "cpu", none(), false);
    rig.call("owner", "device", none(), false);
    rig.call("owner", "tcc", none(), false);
    // Wave 1. R1.2 needs: the fixture modules have no detector, so the swap rolls back.
    rig.call("owner", "needs", none(), false);
    rig.call(
        "owner",
        "needs.set",
        obj(vec![
            ("need", s("backup")),
            ("answer", s("yours")),
            ("tool", s("time-machine")),
        ]),
        false,
    );
    rig.call("owner", "prefs", none(), false);
    rig.call(
        "owner",
        "prefs.set",
        obj(vec![("pref", s("remote-login")), ("value", s("unmanaged"))]),
        false,
    );
    // R1.3 secrets. A fixed fingerprint key, so the fingerprints in the transcript do not move. The value is a
    // test value: the transcript shows where it is recorded (only in the vault record) and where it is not.
    std::fs::create_dir_all(rig.state().join("vault")).unwrap();
    std::fs::write(
        rig.state().join("vault/.fpkey"),
        format!("{}\n", "ab".repeat(32)),
    )
    .unwrap();
    let value = |name: &str, v: &str| obj(vec![("secret", s(name)), ("value", s(v))]);
    let golden = "sk-golden-0123456789abcdefghijklmnopqrstuv";
    rig.call("owner", "secret.add", value("openai", golden), true);
    rig.call("owner", "secret", none(), false);
    rig.call("owner", "secret", a("secret", "openai"), false);
    rig.call("owner", "secret.check", value("openai", golden), false);
    rig.call(
        "owner",
        "secret.redact",
        a("text", &format!("token={golden}")),
        false,
    );
    rig.call("owner", "secret.scan", none(), false);
    rig.call(
        "owner",
        "secret.rotate",
        value("openai", "sk-golden-rotated-9876543210zyxwvutsrqpo"),
        true,
    );
    let grant = || {
        obj(vec![
            ("secret", s("openai")),
            ("subject", s("agent:claude")),
        ])
    };
    rig.call("owner", "secret.grant", grant(), false);
    rig.call("owner", "secret.revoke", grant(), false);
    rig.call("owner", "secret.resolve", a("secret", "openai"), false);
    rig.call("owner", "secret.remove", a("secret", "openai"), false);
    // R1.4 disk:
    rig.call("owner", "disk", none(), false);
    rig.call("owner", "disk.proposals", none(), false);
    // An unknown place is refused before any rise.
    rig.call(
        "owner",
        "disk.mark",
        obj(vec![("place", s("nope")), ("mark", s("keep"))]),
        false,
    );
    // The rubric: the built-in one; an unknown key is refused (the one in force stays); a weight is free.
    rig.call("owner", "disk.rubric", none(), false);
    let rubric = |text: &str| obj(vec![("rubric", bold_proto::json::parse(text).unwrap())]);
    rig.call(
        "owner",
        "disk.rubric.set",
        rubric(r#"{"v":1,"colour":1}"#),
        false,
    );
    rig.call(
        "owner",
        "disk.rubric.set",
        rubric(r#"{"v":1,"weights":{"dead":10}}"#),
        false,
    );
    rig.call("owner", "disk.clean", a("class", "caches"), false);
    rig.call("owner", "disk.tm.exclude", a("place", "build"), false);
    rig.call("owner", "disk.tm.include", a("place", "build"), false);
    rig.call("owner", "spotlight.exclude", a("place", "build"), false);
    rig.call("owner", "spotlight.include", a("place", "build"), false);
    // R1.8 admission (no test-room.json: every reading is unreadable, so UNKNOWN):
    rig.call("owner", "room", none(), false);
    // Plugins: an untrusted source asks for trust; a new source is asked; a person trusts; record, list, forget.
    let src = || a("source", "github:someone/bold-kopia");
    let record = || {
        obj(vec![
            ("plugin", s("kopia-watch")),
            ("version", s("0.1.0")),
            ("sha256", s(&"ab".repeat(32))),
            ("source", s("github:someone/bold-kopia")),
            ("touches_sha256", s(&"cd".repeat(32))),
        ])
    };
    rig.call("owner", "plugin.record", record(), false);
    rig.call("owner", "plugin.trust", src(), false);
    rig.call("root", "plugin.trust", src(), true);
    rig.call("owner", "plugin.record", record(), false);
    rig.call("owner", "plugin", none(), false);
    rig.call("owner", "plugin.forget", a("plugin", "kopia-watch"), false);
    rig.call("owner", "plugin.untrust", src(), false);
    rig.call("root", "uninstall", obj(vec![("dry_run", b(true))]), true);
    // Apple's sign-in pop-up: no bold-prompt in the test root, so a look says so; an answer is the owner's own act.
    rig.call("owner", "apple.signin", none(), false);
    rig.call(
        "owner",
        "apple.signin.allow",
        a("popup", "p_00000000"),
        false,
    );
    rig.call(
        "owner",
        "apple.signin.deny",
        a("popup", "p_00000000"),
        false,
    );
    // The other classes and the refusals.
    rig.call("web", "status", none(), false);
    rig.call("web", "approval.ok", a("approval", "a_00000000"), true);
    rig.call("web", "module.repair", a("module", "disruptive"), false);
    rig.call("none", "status", none(), false);
    rig.call("owner", "frobnicate", none(), false);
    rig.call("owner", "verify", a("module", "../../etc"), false);
    rig.call("root", "status", none(), false);
    // The move of an app to its own user: refused (`lanapp` has no `pool_tested` in the catalogue). At the end, so no
    // other call's number changes.
    rig.call("root", "app.isolate", a("app", "lanapp"), true);
    // One more CLI-local verb, here for the same reason.
    rig.call("owner", "cover", none(), false);
    rig.call("owner", "ports", none(), false);

    // Every verb of the table was called.
    let missing: Vec<&str> = bold_proto::verb::VERBS
        .iter()
        .map(|v| v.name)
        .filter(|n| !rig.covered.iter().any(|c| c == n))
        .collect();
    assert!(
        missing.is_empty(),
        "verbs not in the transcript: {missing:?}"
    );

    let text = format!("{}\n", rig.out.join("\n"));
    let fixture = fixtures().join("golden/transcript.txt");
    if std::env::var_os("BOLD_GOLDEN_WRITE").is_some() {
        std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
        std::fs::write(&fixture, &text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&fixture).unwrap_or_default();
    if want != text {
        let got = std::env::temp_dir().join(format!("golden-got-{}.txt", std::process::id()));
        std::fs::write(&got, &text).unwrap();
        let first = want
            .lines()
            .zip(text.lines())
            .position(|(w, g)| w != g)
            .unwrap_or(want.lines().count().min(text.lines().count()));
        panic!(
            "the transcript differs from {} at line {}; the new one is {} (diff the two)",
            fixture.display(),
            first + 1,
            got.display()
        );
    }
}
