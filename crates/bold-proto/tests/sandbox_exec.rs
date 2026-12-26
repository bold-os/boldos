//! The row sandbox on this Mac (docs/parts/sandbox.md; the owner's decision of 2026-12-19: CI fails when it stops
//! working). `/usr/bin/sandbox-exec` must exist and run a trivial profile, and the real template, rendered as helperd
//! renders it, must still deny what it denies and allow what it allows: reads, writes, unix sockets, signals, local
//! connects and binds, with the catalogue's own ports and the shipped Ollama policy.
//!
//! Every denial is checked twice: the same command with no profile works (so the denial is the profile's, not the
//! Mac's), and the sandboxed one fails with the sandbox's error, `Operation not permitted` (so it is not some other
//! failure). The sandboxed side runs only system binaries (`/bin/sh`, `/bin/cat`, `/bin/kill`, `/usr/bin/perl`): the
//! test binary and the checkout may be under `/Users`, which the profile does not let a row read. The scratch dirs are
//! in `/private/tmp`, which the profile does not let a row write except in the dirs it names.

use bold_proto::sandbox::{self, Net, PARAMS, SANDBOX_EXEC};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EPERM: &str = "Operation not permitted";

struct Scratch(Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

struct Files(Vec<PathBuf>);

impl Drop for Files {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn plain(argv: &[&str]) -> Output {
    Command::new(argv[0])
        .args(&argv[1..])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/")
        .output()
        .unwrap()
}

fn run(profile: &Path, params: &[(&str, String)], argv: &[&str]) -> Output {
    let run: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
    let words = sandbox::wrap(&profile.to_string_lossy(), params, &run).unwrap();
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    plain(&w)
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
    .trim()
    .to_string()
}

/// The command works with no profile, and the sandboxed one fails with the sandbox's error.
fn denied(profile: &Path, params: &[(&str, String)], argv: &[&str], what: &str) {
    let base = plain(argv);
    assert!(
        base.status.success(),
        "{what}: the baseline with no profile failed: {base:?}"
    );
    let o = run(profile, params, argv);
    assert!(!o.status.success(), "{what}: allowed in the profile: {o:?}");
    assert!(
        out(&o).contains(EPERM),
        "{what}: failed, but not by the sandbox: {o:?}"
    );
}

fn allowed(profile: &Path, params: &[(&str, String)], argv: &[&str], what: &str) {
    let o = run(profile, params, argv);
    assert!(o.status.success(), "{what}: denied in the profile: {o:?}");
}

/// perl one-liners that print `ok` or the error and exit 0 or 1.
const CONNECT: &str = "use IO::Socket::INET; my $s = IO::Socket::INET->new(PeerAddr => '127.0.0.1', PeerPort => $ARGV[0], Proto => 'tcp', Timeout => 3); print $s ? \"ok\\n\" : \"$!\\n\"; exit($s ? 0 : 1);";
const BIND: &str = "use Socket; socket(my $s, PF_INET, SOCK_STREAM, 0) or die; my $ok = bind($s, sockaddr_in($ARGV[0], inet_aton('127.0.0.1'))); print $ok ? \"ok\\n\" : \"$!\\n\"; exit($ok ? 0 : 1);";
const UCONNECT: &str = "use IO::Socket::UNIX; my $s = IO::Socket::UNIX->new(Peer => $ARGV[0], Type => SOCK_STREAM); print $s ? \"ok\\n\" : \"$!\\n\"; exit($s ? 0 : 1);";
const UBIND: &str = "use IO::Socket::UNIX; unlink $ARGV[0]; my $s = IO::Socket::UNIX->new(Local => $ARGV[0], Type => SOCK_STREAM, Listen => 1); print $s ? \"ok\\n\" : \"$!\\n\"; unlink $ARGV[0]; exit($s ? 0 : 1);";

fn perl(code: &str, arg: &str) -> Vec<String> {
    vec!["/usr/bin/perl".into(), "-e".into(), code.into(), arg.into()]
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A port is free when this process can listen on it now (an app on this Mac may hold a catalogue port).
fn is_free(p: u16) -> bool {
    TcpListener::bind(("127.0.0.1", p)).is_ok()
}

#[test]
fn sandbox_exec_runs_a_trivial_profile() {
    assert!(
        Path::new(SANDBOX_EXEC).is_file(),
        "{SANDBOX_EXEC} is missing: every native app row starts through it"
    );
    let o = Command::new(SANDBOX_EXEC)
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
}

struct Rig {
    _scratch: Scratch,
    root: PathBuf,
    params: Vec<(&'static str, String)>,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let root = PathBuf::from(format!(
            "/private/tmp/boldos-sbtest-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "state/data/apps/a/.boldos/tmp/a",
            "state/data/apps/b",
            "state/secrets",
            "sup/sup/svc",
            "rootdata",
            "run/slots",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let s = |rel: &str| root.join(rel).to_string_lossy().into_owned();
        let params = vec![
            ("DATA", s("state/data/apps/a")),
            ("STATE", s("state")),
            ("SUP_ROOT", s("sup")),
            ("ROOT_DATA", s("rootdata")),
            ("SLOTS", s("run/slots")),
            ("LAST_USED", s("sup/sup/svc/a.last-used")),
        ];
        assert_eq!(params.iter().map(|(k, _)| *k).collect::<Vec<_>>(), PARAMS);
        Rig {
            _scratch: Scratch(vec![root.clone()]),
            root,
            params,
        }
    }
    fn p(&self, rel: &str) -> String {
        self.root.join(rel).to_string_lossy().into_owned()
    }
    fn profile(&self, name: &str, net: &Net, idle: bool) -> PathBuf {
        let f = self.root.join(name);
        std::fs::write(&f, sandbox::render(net, idle)).unwrap();
        f
    }
}

#[test]
fn the_row_profile_fences_files_sockets_and_signals() {
    let rig = Rig::new("files");
    let p = |r: &str| rig.p(r);
    std::fs::write(p("state/data/apps/a/mine"), "mine\n").unwrap();
    std::fs::write(p("state/data/apps/b/theirs"), "theirs\n").unwrap();
    std::fs::write(p("state/secrets/key"), "key\n").unwrap();
    std::fs::write(p("sup/sup/registry.json"), "{}\n").unwrap();
    std::fs::write(p("rootdata/state"), "root\n").unwrap();
    std::fs::write(p("sup/sup/svc/a.last-used"), "").unwrap();
    std::os::unix::fs::symlink(p("state/secrets/key"), p("state/data/apps/a/link")).unwrap();
    // A file under /Users (always there on macOS: /Users/Shared is world-writable), so the home rule is tested on
    // every Mac, wherever the checkout is.
    let home_dir = PathBuf::from(format!(
        "/Users/Shared/boldos-sbtest-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&home_dir).unwrap();
    let _home = Scratch(vec![home_dir.clone()]);
    let home_file = home_dir.join("f").to_string_lossy().into_owned();
    std::fs::write(&home_file, "home\n").unwrap();
    let prof = rig.profile("a.sb", &Net::default(), false);
    let ps = &rig.params;

    // Reads: the own data dir reads; another app's data, BoldOS's state, the supervisor's files, the root tree, a home
    // and a link in the own data dir to a denied file do not.
    let o = run(&prof, ps, &["/bin/cat", &p("state/data/apps/a/mine")]);
    assert_eq!(out(&o), "mine", "{o:?}");
    for f in [
        p("state/data/apps/b/theirs"),
        p("state/secrets/key"),
        p("sup/sup/registry.json"),
        p("rootdata/state"),
        p("state/data/apps/a/link"),
        home_file.clone(),
    ] {
        denied(&prof, ps, &["/bin/cat", &f], &format!("read {f}"));
    }

    // Writes: the own data dir and its private temp dir; nowhere else, not the shared temp dirs, not the idle clock of
    // a row that is not on demand.
    let write = |f: &str| format!("echo x > '{f}' && echo written");
    allowed(
        &prof,
        ps,
        &["/bin/sh", "-c", &write(&p("state/data/apps/a/new"))],
        "write DATA",
    );
    allowed(
        &prof,
        ps,
        &[
            "/bin/sh",
            "-c",
            &write(&p("state/data/apps/a/.boldos/tmp/a/t")),
        ],
        "write TMPDIR",
    );
    let user_tmp =
        String::from_utf8(plain(&["/usr/bin/getconf", "DARWIN_USER_TEMP_DIR"]).stdout).unwrap();
    let user_tmp = sandbox::real_path(user_tmp.trim());
    let shared = format!("{user_tmp}/boldos-sbtest-{}", std::process::id());
    for f in [
        p("outside"),
        p("state/data/apps/b/new"),
        shared.clone(),
        p("sup/sup/svc/a.last-used"),
    ] {
        denied(
            &prof,
            ps,
            &["/bin/sh", "-c", &write(&f)],
            &format!("write {f}"),
        );
        if f != p("sup/sup/svc/a.last-used") {
            let _ = std::fs::remove_file(&f);
        }
    }
    let _ = std::fs::remove_file(&shared);

    // The idle clock of an on-demand row: its data and times change; it is never removed or replaced by a link.
    let idle = rig.profile("a-idle.sb", &Net::default(), true);
    let clock = p("sup/sup/svc/a.last-used");
    allowed(
        &idle,
        ps,
        &["/bin/sh", "-c", &write(&clock)],
        "write the idle clock",
    );
    allowed(
        &idle,
        ps,
        &[
            "/usr/bin/perl",
            "-e",
            "utime(undef, undef, $ARGV[0]) or die $!",
            &clock,
        ],
        "touch the idle clock",
    );
    let o = run(&idle, ps, &["/bin/rm", &clock]);
    assert!(
        !o.status.success() && out(&o).contains(EPERM),
        "remove the idle clock: {o:?}"
    );
    let o = run(
        &idle,
        ps,
        &["/bin/ln", "-sf", &p("state/secrets/key"), &clock],
    );
    assert!(
        !o.status.success() && out(&o).contains(EPERM),
        "a link in place of the idle clock: {o:?}"
    );
    assert!(std::fs::symlink_metadata(&clock).unwrap().is_file());

    // Unix sockets: a connect to one in BoldOS's state is denied, one in the own data dir works; a bind only in the
    // own data dir.
    let state_sock = p("state/s.sock");
    let data_sock = p("state/data/apps/a/s.sock");
    let _l1 = std::os::unix::net::UnixListener::bind(&state_sock).unwrap();
    let _l2 = std::os::unix::net::UnixListener::bind(&data_sock).unwrap();
    denied(
        &prof,
        ps,
        &refs(&perl(UCONNECT, &state_sock)),
        "connect a socket in STATE",
    );
    allowed(
        &prof,
        ps,
        &refs(&perl(UCONNECT, &data_sock)),
        "connect a socket in DATA",
    );
    allowed(
        &prof,
        ps,
        &refs(&perl(UBIND, &p("state/data/apps/a/b.sock"))),
        "bind a socket in DATA",
    );
    denied(
        &prof,
        ps,
        &refs(&perl(UBIND, &p("b.sock"))),
        "bind a socket outside DATA",
    );

    // Signals: not to another process of the same uid (the supervisor, another row); to the row's own child, yes.
    let mut other = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = other.id().to_string();
    denied(
        &prof,
        ps,
        &["/bin/kill", "-0", &pid],
        "signal another process",
    );
    allowed(
        &prof,
        ps,
        &[
            "/bin/sh",
            "-c",
            "/bin/sleep 30 & c=$!; kill -TERM $c && wait $c; [ $? -eq 143 ]",
        ],
        "signal its own child",
    );
    let _ = other.kill();
    let _ = other.wait();
}

/// The catalogue's apps, rendered as helperd renders them (`bold-helperd/src/sandbox.rs`, `net`).
/// `gpu` opens the Metal shader cache of the user, and nothing beside it. Without the key it stays closed.
#[test]
fn the_gpu_key_opens_the_metal_shader_cache_only() {
    let rig = Rig::new("gpu");
    let c = out(&plain(&["/usr/bin/getconf", "DARWIN_USER_CACHE_DIR"]));
    let c = PathBuf::from(sandbox::real_path(&c));
    assert!(c.starts_with("/private/var/folders"), "{c:?}");
    std::fs::create_dir_all(c.join("com.apple.metal")).unwrap();
    let name = format!("boldos-sbtest-{}", std::process::id());
    let cached = c.join("com.apple.metal").join(&name);
    let beside = c.join(format!("com.apple.metal-{name}"));
    let _files = Files(vec![cached.clone(), beside.clone()]);
    let write = |f: &Path| -> Vec<String> {
        ["/bin/sh", "-c", "echo x >> \"$0\"", &f.to_string_lossy()]
            .map(String::from)
            .to_vec()
    };
    let gpu = Net {
        gpu: true,
        ..Net::default()
    };
    let (with, without) = (
        rig.profile("gpu.sb", &gpu, false),
        rig.profile("cpu.sb", &Net::default(), false),
    );
    let ps = &rig.params;
    allowed(&with, ps, &refs(&write(&cached)), "gpu: the shader cache");
    denied(&with, ps, &refs(&write(&beside)), "gpu: a dir beside it");
    denied(&without, ps, &refs(&write(&cached)), "no gpu key");
}

fn catalogue() -> Vec<bold_proto::catalog::App> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/native");
    let mut apps = Vec::new();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let t = std::fs::read_to_string(e.path().join("app.json")).unwrap();
        apps.push(bold_proto::catalog::parse_app(&bold_proto::json::parse(&t).unwrap()).unwrap());
    }
    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps
}

fn net_of(a: &bold_proto::catalog::App) -> Net {
    let ports: Vec<u16> = a
        .ports
        .iter()
        .filter_map(|p| u16::try_from(*p).ok())
        .collect();
    Net {
        bind: ports.clone(),
        connect: ports,
        any: a.sandbox.any_local_port.is_some(),
        gpu: a.sandbox.gpu.is_some(),
    }
}

#[test]
fn the_catalogue_ports_and_the_ollama_policy_hold() {
    let rig = Rig::new("net");
    let ps = &rig.params;
    let apps = catalogue();
    // The shipped Ollama entry must keep its policy: without `any_local_port` its runner (a free loopback port) would be
    // denied, and the loop below would test it in the restricted branch and pass (review round 3, finding 13).
    let ollama = apps
        .iter()
        .find(|a| a.id == "ollama")
        .expect("the catalogue has ollama");
    assert!(
        ollama.sandbox.any_local_port.is_some(),
        "the catalogue's ollama entry lost sandbox.any_local_port"
    );
    assert!(
        ollama.sandbox.gpu.is_some(),
        "the catalogue's ollama entry lost sandbox.gpu: it would run on the CPU"
    );
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let other_port = other.local_addr().unwrap().port().to_string();
    // The listener answers with no profile: each denial below is the profile's.
    assert!(plain(&refs(&perl(CONNECT, &other_port))).status.success());
    let mut tried = 0;
    for a in &apps {
        let net = net_of(a);
        let prof = rig.profile(&format!("{}.sb", a.id), &net, false);
        if net.any {
            // The shipped Ollama policy: every local port, to listen on and to connect to.
            let free = free_port().to_string();
            allowed(
                &prof,
                ps,
                &refs(&perl(BIND, &free)),
                &format!("{}: bind a free port", a.id),
            );
            allowed(
                &prof,
                ps,
                &refs(&perl(CONNECT, &other_port)),
                &format!("{}: connect another port", a.id),
            );
            continue;
        }
        for port in &net.bind {
            // An app on this Mac may hold a catalogue port: that one is not tried.
            if !is_free(*port) {
                continue;
            }
            tried += 1;
            allowed(
                &prof,
                ps,
                &refs(&perl(BIND, &port.to_string())),
                &format!("{}: bind {port}", a.id),
            );
        }
        let unnamed = free_port();
        assert!(!net.bind.contains(&unnamed));
        denied(
            &prof,
            ps,
            &refs(&perl(BIND, &unnamed.to_string())),
            &format!("{}: bind {unnamed}", a.id),
        );
        denied(
            &prof,
            ps,
            &refs(&perl(CONNECT, &other_port)),
            &format!("{}: connect {other_port}", a.id),
        );
    }
    assert!(tried > 0, "no catalogue port was free to try");
    // A row's own port: a connect to it is allowed (a listener stands in for the row).
    let own = TcpListener::bind("127.0.0.1:0").unwrap();
    let own_port = own.local_addr().unwrap().port();
    let prof = rig.profile(
        "own.sb",
        &Net {
            bind: vec![own_port],
            connect: vec![own_port],
            any: false,
            gpu: false,
        },
        false,
    );
    allowed(
        &prof,
        ps,
        &refs(&perl(CONNECT, &own_port.to_string())),
        "connect the own port",
    );
    drop((own, other));
}
