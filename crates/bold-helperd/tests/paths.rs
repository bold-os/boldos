//! helperd reads files that other programs write. These paths must agree with the writer, or a verb answers
//! with nothing (on a real Mac 2026-12-11, `logs ollama` read `/var/boldos/logs` while s6-log wrote
//! `/var/boldos/sup/logs`, so every `logs` call was empty).

use bold_helperd::tree::Tree;
use bold_helperd::Config;
use std::path::{Path, PathBuf};

fn appliance() -> Config {
    Config::under(Path::new("/"), Path::new("/Library/BoldOS/current/modules"))
}

fn flag(args: &[String], name: &str) -> String {
    let i = args.iter().position(|a| a == name).expect("flag present");
    args[i + 1].clone()
}

#[test]
fn the_row_logs_are_in_the_supervisors_state() {
    let cfg = appliance();
    let state = flag(&Tree::Main.client_args(&cfg), "--state");
    // The supervisor (boldos/src/ctx.rs) writes s6-log output to `<state>/logs/<row>/`.
    let logs = Tree::Main.logs(&cfg);
    assert_eq!(logs, PathBuf::from(&state).join("logs"));
    // Negative control: the path the docs used to name is not where the logs are.
    assert_ne!(logs, PathBuf::from("/var/boldos/logs"));
    // The pkg starts supd with the same --state: `the_plists_render_with_the_shared_names` below.
}

const PKG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/release/pkg");

/// `sh` sources `names.sh` and prints the named variables, one per line.
fn names_sh(vars: &[&str]) -> Vec<String> {
    let script = vars
        .iter()
        .map(|v| format!("printf '%s\\n' \"${v}\""))
        .collect::<Vec<_>>()
        .join("; ");
    let o = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(". \"$0/names.sh\"; {script}"))
        .arg(PKG)
        .env_clear()
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// The shell's names (`scripts/release/pkg/names.sh`) are `bold_proto::paths`, value for value.
#[test]
fn names_sh_is_bold_proto_paths() {
    use bold_proto::paths as p;
    let vars = [
        "NAMESPACE",
        "OLD_NAMESPACE",
        "LABELS",
        "HELPER_JOBS",
        "RLIB",
        "RAS",
        "RDATA",
        "RSUP_STATE",
        "RWEB",
        "RROOT",
        "RAPPS",
        "RRUN",
        "SOCKET",
        "PORT",
        "RCLI",
        "RAPP",
        "ID_MIN",
        "ID_MAX",
        "OLD_ID_MIN",
        "OLD_ID_MAX",
        "POOL_PREFIX",
    ];
    let want = [
        p::NAMESPACE.to_string(),
        p::OLD_NAMESPACE.to_string(),
        p::DAEMONS.join(" "),
        p::HELPER_JOBS.join(" "),
        p::INSTALL.to_string(),
        p::STATE.to_string(),
        p::DATA.to_string(),
        p::SUP_STATE.to_string(),
        p::WEB_DIR.to_string(),
        p::ROOT_DATA.to_string(),
        p::APPS_DATA.to_string(),
        p::RUN.to_string(),
        p::HELPER_SOCKET.to_string(),
        p::DASHBOARD_PORT.to_string(),
        p::CLI_LINK.to_string(),
        p::APP.to_string(),
        p::ID_MIN.to_string(),
        p::ID_MAX.to_string(),
        p::OLD_ID_MIN.to_string(),
        p::OLD_ID_MAX.to_string(),
        p::POOL_PREFIX.to_string(),
    ];
    let got = names_sh(&vars);
    for (i, v) in vars.iter().enumerate() {
        assert_eq!(got.get(i), Some(&want[i]), "names.sh {v}");
    }
    // helperd's own list is the same one.
    assert_eq!(bold_helperd::plists::NAMES, p::DAEMONS);
    // The supervisor's --state in the supd plist is the same value too.
    let args = |t: Tree| t.client_args(&appliance());
    assert_eq!(flag(&args(Tree::Main), "--state"), p::SUP_STATE);
    // The root tree's client flags are the root supervisor's plist flags.
    let root = args(Tree::Root);
    assert_eq!(flag(&root, "--state"), p::ROOT_DATA);
    assert_eq!(flag(&root, "--tree"), p::ROOT_TREE);
    // And the apps tree's.
    let apps = args(Tree::Apps);
    assert_eq!(flag(&apps, "--state"), p::APPS_DATA);
    assert_eq!(flag(&apps, "--root"), p::APPS_DATA);
    assert_eq!(flag(&apps, "--tree"), p::APPS_TREE);
}

/// Each plist, rendered from the real files (`plists.sh` sources `names.sh` beside it, as in a release), carries the
/// label, the paths and the port of `bold_proto::paths`. Negative control: without `names.sh` the render fails.
#[test]
fn the_plists_render_with_the_shared_names() {
    use bold_proto::paths as p;
    let render = |dir: &str, name: &str| {
        std::process::Command::new("/bin/sh")
            .args(["-c", r#". "$0"; "render_$1""#])
            .arg(format!("{dir}/plists.sh"))
            .arg(name)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs([
                ("P_OWNER_UID", "501"),
                ("P_WEB_UID", "301"),
                ("P_CTL_GID", "302"),
                ("P_SVC_UID", "303"),
                ("P_SVC_GID", "4294967294"),
            ])
            .output()
            .unwrap()
    };
    for n in p::DAEMONS {
        let o = render(PKG, n);
        assert!(
            o.status.success(),
            "{n}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let t = String::from_utf8(o.stdout).unwrap();
        assert!(
            t.contains(&format!("<key>Label</key><string>{}</string>", p::label(n))),
            "{n}"
        );
        assert!(t.contains(&format!("<string>{}/bin/", p::INSTALL)), "{n}");
    }
    let web = String::from_utf8(render(PKG, "web").stdout).unwrap();
    for want in [
        format!(
            "<string>--port</string><string>{}</string>",
            p::DASHBOARD_PORT
        ),
        format!(
            "<string>--socket</string><string>{}</string>",
            p::HELPER_SOCKET
        ),
        format!("<string>--dir</string><string>{}</string>", p::WEB_DIR),
        format!(
            "<string>--links</string><string>{}</string>",
            p::DASHBOARD_LINKS
        ),
    ] {
        assert!(web.contains(&want), "{want}");
    }
    let supd = String::from_utf8(render(PKG, "supd").stdout).unwrap();
    for want in [
        format!("<string>--state</string><string>{}</string>", p::SUP_STATE),
        format!("<string>--root</string><string>{}</string>", p::DATA),
    ] {
        assert!(supd.contains(&want), "{want}");
    }
    // The root supervisor: no UserName (it runs as root), tree root, its state, its registry, and `--svc-uid 0` so
    // that only root may change state.
    let rs = String::from_utf8(render(PKG, "rootsupd").stdout).unwrap();
    assert!(!rs.contains("UserName"));
    for want in [
        format!("<string>--tree</string><string>{}</string>", p::ROOT_TREE),
        format!("<string>--state</string><string>{}</string>", p::ROOT_DATA),
        format!("<string>--root</string><string>{}</string>", p::ROOT_DATA),
        format!(
            "<string>--registry-json</string><string>{}</string>",
            p::ROOT_REGISTRY
        ),
        "<string>--svc-uid</string><string>0</string>".to_string(),
    ] {
        assert!(rs.contains(&want), "{want}");
    }
    // The apps tree's supervisor (step 3b, not installed yet): no UserName (it runs as root and drops each row to its
    // app's user), tree apps, its own state and registry, `--svc-uid 0`, and HOME the pool users' `/var/empty`.
    let ap = String::from_utf8(render(PKG, "appsupd").stdout).unwrap();
    assert!(!ap.contains("UserName"));
    for want in [
        format!("<string>{}.appsupd</string>", p::NAMESPACE),
        format!("<string>--tree</string><string>{}</string>", p::APPS_TREE),
        format!("<string>--state</string><string>{}</string>", p::APPS_DATA),
        format!("<string>--root</string><string>{}</string>", p::APPS_DATA),
        format!(
            "<string>--registry-json</string><string>{}</string>",
            p::APPS_REGISTRY
        ),
        "<string>--svc-uid</string><string>0</string>".to_string(),
        format!(
            "<key>HOME</key><string>{}</string>",
            bold_helperd::pool::HOME
        ),
    ] {
        assert!(ap.contains(&want), "{want}");
    }
    assert!(
        p::DAEMONS.contains(&"appsupd"),
        "the apps tree is installed (empty until an app's rows move to it)"
    );
    let lb = String::from_utf8(render(PKG, "lifeboat").stdout).unwrap();
    assert!(lb.contains(&format!("<string>{}</string>", p::LIFEBOAT_RULES)));
    // Negative control: a plists.sh with no names.sh beside it does not render.
    let lone = std::env::temp_dir().join(format!("bh-lone-plists-{}", std::process::id()));
    std::fs::create_dir_all(&lone).unwrap();
    std::fs::copy(format!("{PKG}/plists.sh"), lone.join("plists.sh")).unwrap();
    assert!(!render(lone.to_str().unwrap(), "web").status.success());
    let _ = std::fs::remove_dir_all(&lone);
}

/// The modules' library falls back to the same state root and namespace when helperd passes none.
#[test]
fn the_module_library_defaults_are_bold_proto_paths() {
    use bold_proto::paths as p;
    let lib = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../modules/lib/common.sh"
    ))
    .unwrap();
    assert!(lib.contains(&format!("BOLD_STATE=${{BOLD_STATE:-{}}}", p::STATE)));
    assert!(lib.contains(&format!(
        "BOLD_NAMESPACE=${{BOLD_NAMESPACE:-{}}}",
        p::NAMESPACE
    )));
}

/// The pkg and the modules cannot call Rust, so each keeps a `boot_sec`: the two lines are the same, and the sed
/// takes `sec`, not the `usec` after it (the pkg's copy took `usec` before 2026-12-16).
#[test]
fn the_shell_boot_time_copies_agree_and_read_sec() {
    let line = |f: &str| {
        let t = std::fs::read_to_string(f).unwrap();
        t.lines()
            .find(|l| l.starts_with("boot_sec() "))
            .unwrap_or_else(|| panic!("{f} has no boot_sec"))
            .to_string()
    };
    let pkg = line(&format!("{PKG}/lib.sh"));
    let modules = line(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../modules/lib/common.sh"
    ));
    assert_eq!(pkg, modules);
    let sample = "{ sec = 1765000000, usec = 456789 } Tue Dec  9 00:00:00 2025";
    let f = pkg.replace(
        "sysctl -n kern.boottime 2>/dev/null",
        &format!("printf '%s' '{sample}'"),
    );
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{f}\nboot_sec"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1765000000");
}

/// The install floors live in `names.sh` only: the Installer's templates carry placeholders that build-pkg's `fill`
/// replaces, and no template spells a floor, the namespace or the port itself.
#[test]
fn the_installer_templates_take_the_floors_from_names_sh() {
    let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let read = |p: &str| std::fs::read_to_string(format!("{repo}/{p}")).unwrap();
    let build = read("scripts/release/build-pkg");
    let filled: Vec<&str> = build
        .split("s#@")
        .skip(1)
        .filter_map(|x| x.split('@').next())
        .collect();
    for want in ["MIN_MACOS", "MIN_FREE_GIB", "PORT", "NAMESPACE"] {
        assert!(filled.contains(&want), "build-pkg does not fill @{want}@");
    }
    let floors = names_sh(&["MIN_MACOS_MAJOR", "MIN_FREE_GIB"]);
    assert_eq!(
        floors,
        ["26", "15"],
        "the floors moved: check README.md and docs/hardware.md"
    );
    let welcome = read("scripts/release/pkg/welcome.html");
    for l in names_sh(&["LABELS"])[0].split(' ') {
        let item = format!("<code>@NAMESPACE@.{l}</code>");
        assert!(welcome.contains(&item), "welcome.html does not name {l}");
    }
    for t in [
        "scripts/release/pkg/distribution.xml.in",
        "scripts/release/pkg/welcome.html",
        "scripts/release/pkg/conclusion.html",
        "scripts/release/app/Info.plist.in",
    ] {
        let text = read(t);
        for p in text.split('@').skip(1).step_by(2) {
            assert!(filled.contains(&p), "{t}: build-pkg does not fill @{p}@");
        }
        for literal in [
            "26.0",
            "macOS 26",
            "15 GB",
            "8480",
            bold_proto::paths::NAMESPACE,
        ] {
            assert!(!text.contains(literal), "{t} spells {literal}");
        }
    }
}
