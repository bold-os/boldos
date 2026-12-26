//! `bold-helperd`: the daemon. Production runs it as root from a LaunchDaemon (build step 3 installs it).
//!
//!   bold-helperd --owner-uid N --web-uid N --ctl-gid N [--svc-uid N --svc-gid N] [--run DIR] [--state DIR] [--modules DIR]
//!   (`--svc-uid`/`--svc-gid`: `_boldsvc`, the user the supervisor client runs as after a registry write)
//!   bold-helperd --profile workstation --svc-home DIR --owner-uid N --ctl-gid N --svc-uid N --svc-gid N [--web-uid N]
//!                                                            the owner's own Mac (`docs/parts/profiles.md`): the rows run as the
//!                                                            owner (`--svc-uid` = `--owner-uid`), DIR is the owner's home
//!   bold-helperd --test-mode --root DIR --modules DIR        everything under DIR, refuses to run as root
//!   bold-helperd --check-modules DIR                         read-only: parse every module.json under DIR
//!   bold-helperd --check-catalog DIR                         read-only: check DIR/catalog.json and DIR/components.json
//!   bold-helperd --check-feed FEED SIG TEAM                  read-only: SIG is TEAM's Developer ID signature of FEED, and FEED
//!                                                            parses with valid times (`scripts/release/sign-feed` runs it)
//!   bold-helperd --check-component-feed NAME FEED SIG TEAM MAX_DAYS
//!                                                            read-only: the same for a component's channel feed (with auth,
//!                                                            a lifetime of at most MAX_DAYS; `sign-feed --component` runs it)
//!   bold-helperd --disk-worker OP HOME CLASS PLACE PLACES XCRUN as the owner, never root: the disk report and cleanup
//!                TOOL-ROOT STEP IDLE-HOURS MAX-KB NEVER TEMP-ROOT (`disk.rs`; helperd starts it under the owner's uid)
//!   bold-helperd --survive-post --state DIR --modules DIR [--owner-uid N] [--svc-uid N --svc-gid N]
//!                                                            the boot-time survival check (`survive.rs`), run by its one-shot job

use bold_helperd::{manifest, Config, Profile, Server};
use std::path::PathBuf;
use std::process::exit;

use bold_proto::paths::{MODULES, RUN, STATE};

fn die(msg: &str) -> ! {
    bold_proto::logeln!("bold-helperd: {msg}");
    exit(64)
}

fn check_modules(dir: &str) -> ! {
    let loaded = manifest::load_all(&PathBuf::from(dir));
    for m in &loaded.modules {
        bold_proto::outln!(
            "ok   {} changes={} presets={}",
            m.name,
            if m.tier == 1 { "none" } else { "setting" },
            m.presets.join(",")
        );
    }
    for p in &loaded.problems {
        bold_proto::outln!("FAIL {p}");
    }
    if loaded.modules.is_empty() && loaded.problems.is_empty() {
        bold_proto::outln!("FAIL no module.json under {dir}");
        exit(1);
    }
    exit(i32::from(!loaded.problems.is_empty()))
}

/// R1.4: the disk report and cleanup as the owner (`disk.rs`). helperd starts it under the owner's uid; it refuses
/// root, so a start that kept root fails closed. It prints one JSON object.
fn disk_worker(args: &[String]) -> ! {
    if nix::unistd::geteuid().is_root() {
        die("--disk-worker runs as the owner, never as root");
    }
    let w = bold_helperd::disk::Work::from_argv(args).unwrap_or_else(|e| die(&e));
    let v = bold_helperd::disk::work(&w);
    bold_proto::outln!("{}", bold_proto::json::to_string(&v));
    exit(i32::from(v.field("error").is_some()))
}

/// The same signature, parse and time checks helperd runs on a fetched feed, on local files (no last-accepted time).
fn check_feed(args: &[String]) -> ! {
    let [feed, sig, team] = args else {
        die("--check-feed needs FEED SIG TEAM")
    };
    let cfg = Config::under(&PathBuf::from("/nonexistent"), &PathBuf::from(MODULES));
    let checked = std::fs::read_to_string(feed)
        .map_err(|e| format!("{feed}: {e}"))
        .and_then(|text| {
            bold_helperd::feedfetch::verify_feed_signature(
                &cfg,
                std::path::Path::new(sig),
                std::path::Path::new(feed),
                team,
            )?;
            let f = bold_helperd::feed::parse(&text)?;
            let now = bold_proto::time::now_ms() / 1000;
            bold_helperd::feed::check_times(f.times, now, None).map_err(|r| r.why)?;
            Ok(f)
        });
    match checked {
        Ok(f) => {
            bold_proto::outln!(
                "ok   {feed}: signed by Team ID {team}, {} release(s), expires at {}",
                f.releases.len(),
                f.times.expires_at
            );
            exit(0)
        }
        Err(e) => {
            bold_proto::outln!("FAIL {e}");
            exit(1)
        }
    }
}

/// A component's channel feed, on local files: the signature with `requirement(TEAM)` (the same `codesign` check as the
/// BoldOS feed), then `feed::parse_component` with auth (a v1 channel always has it), the box binding's shape
/// (`feed::component_box_ok`) and the times with MAX_DAYS. Any error is a FAIL and exit 1; nothing is ok until all pass.
fn check_component_feed(args: &[String]) -> ! {
    let [name, feed, sig, team, max_days] = args else {
        die("--check-component-feed needs NAME FEED SIG TEAM MAX_DAYS")
    };
    let cfg = Config::under(&PathBuf::from("/nonexistent"), &PathBuf::from(MODULES));
    let checked = max_days
        .parse::<i64>()
        .map_err(|_| format!("MAX_DAYS {max_days:?} is not a number"))
        .and_then(|days| {
            if !bold_proto::ident::id_ok(name) {
                return Err(format!("{name:?} is not a component name"));
            }
            // The Team ID goes inside the requirement's quotes: only the catalogue's form passes.
            if !bold_proto::ident::team_ok(team) {
                return Err(format!("TEAM {team:?} is not a Team ID (10 of A-Z 0-9)"));
            }
            let text = std::fs::read_to_string(feed).map_err(|e| format!("{feed}: {e}"))?;
            bold_helperd::feedfetch::verify_feed_signature(
                &cfg,
                std::path::Path::new(sig),
                std::path::Path::new(feed),
                team,
            )?;
            // The bytes parsed must be the bytes codesign checked: a file changed in between is refused.
            if std::fs::read_to_string(feed).ok().as_deref() != Some(text.as_str()) {
                return Err(format!("{feed} changed while it was checked"));
            }
            let f = bold_helperd::feed::parse_component(
                &text,
                name,
                true,
                bold_helperd::feed::Version::parse(bold_helperd::VERSION),
            )?;
            // The box binding's shape (the box checks its own token hash; here there is no token): an unbound feed is
            // never signed.
            bold_helperd::feed::component_box_ok(&f).map_err(|r| r.why)?;
            let now = bold_proto::time::now_ms() / 1000;
            bold_helperd::feed::check_component_times(f.times, now, None, days)
                .map_err(|r| r.why)?;
            Ok(f)
        });
    match checked {
        Ok(f) => {
            bold_proto::outln!(
                "ok   {feed}: component {name} for box {}, signed by Team ID {team}, {} release(s), {} for a newer BoldOS, expires at {}",
                f.box_id,
                f.releases.len(),
                f.later.len(),
                f.times.expires_at
            );
            exit(0)
        }
        Err(e) => {
            bold_proto::outln!("FAIL {e}");
            exit(1)
        }
    }
}

fn check_catalog(dir: &str) -> ! {
    let mut cfg = Config::under(&PathBuf::from("/nonexistent"), &PathBuf::from(MODULES));
    cfg.catalog = PathBuf::from(dir);
    // The catalogue is checked against the paths it will have on an installed Mac.
    cfg.boldos_root = PathBuf::from(bold_proto::paths::INSTALL);
    if !cfg.catalog.join("catalog.json").is_file() {
        bold_proto::outln!("FAIL no catalog.json under {dir}");
        exit(1);
    }
    match bold_helperd::applookup::load(&cfg) {
        Ok(c) => {
            for a in &c.apps {
                bold_proto::outln!(
                    "ok   {} tier={} component={} rows={} session_agent={}",
                    a.id,
                    a.tier,
                    a.component
                        .as_deref()
                        .or(a.bundled.as_deref())
                        .unwrap_or("-"),
                    a.rows.len(),
                    a.session_agent.is_some()
                );
            }
            for comp in &c.comps {
                bold_proto::outln!(
                    "ok   component {} {} team={}",
                    comp.name,
                    comp.version,
                    comp.team_id
                );
            }
            exit(0)
        }
        Err(p) => {
            for x in p {
                bold_proto::outln!("FAIL {x}");
            }
            exit(1)
        }
    }
}

fn uid_arg(text: String, flag: &str) -> Option<u32> {
    Some(
        text.parse::<u32>()
            .unwrap_or_else(|_| die(&format!("{flag} needs a number"))),
    )
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut root, mut run, mut state, mut modules) = (None, None, None, None);
    let (mut test_mode, mut owner, mut web, mut ctl) = (false, None, None, None);
    let (mut svc_uid, mut svc_gid) = (None, None);
    let mut survive_post = false;
    let (mut profile, mut svc_home) = (Profile::Appliance, None);
    while let Some(a) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{flag} needs a value")))
        };
        match a.as_str() {
            "--check-modules" => check_modules(&value("--check-modules")),
            "--check-catalog" => check_catalog(&value("--check-catalog")),
            "--check-feed" => check_feed(&args.by_ref().collect::<Vec<_>>()),
            "--check-component-feed" => check_component_feed(&args.by_ref().collect::<Vec<_>>()),
            "--disk-worker" => disk_worker(&args.by_ref().collect::<Vec<_>>()),
            "--test-mode" => test_mode = true,
            "--survive-post" => survive_post = true,
            "--root" => root = Some(PathBuf::from(value("--root"))),
            "--run" => run = Some(PathBuf::from(value("--run"))),
            "--state" => state = Some(PathBuf::from(value("--state"))),
            "--modules" => modules = Some(PathBuf::from(value("--modules"))),
            "--owner-uid" => owner = uid_arg(value("--owner-uid"), "--owner-uid"),
            "--web-uid" => web = uid_arg(value("--web-uid"), "--web-uid"),
            "--ctl-gid" => ctl = uid_arg(value("--ctl-gid"), "--ctl-gid"),
            "--svc-uid" => svc_uid = uid_arg(value("--svc-uid"), "--svc-uid"),
            "--svc-gid" => svc_gid = uid_arg(value("--svc-gid"), "--svc-gid"),
            "--profile" => {
                let v = value("--profile");
                profile = Profile::parse(&v)
                    .unwrap_or_else(|| die(&format!("--profile {v:?}: appliance or workstation")));
            }
            "--svc-home" => svc_home = Some(value("--svc-home")),
            other => die(&format!("unknown argument '{other}'")),
        }
    }
    let modules = modules.unwrap_or_else(|| PathBuf::from(MODULES));
    let mut cfg = match &root {
        Some(r) => Config::under(r, &modules),
        None => {
            let mut c = Config::under(&PathBuf::from("/"), &modules);
            c.run = PathBuf::from(RUN);
            c.state = PathBuf::from(STATE);
            c.launchctl = PathBuf::from("/bin/launchctl");
            c.sup_judge = true;
            c.launch_daemons = PathBuf::from("/Library/LaunchDaemons");
            c.launch_agents = PathBuf::from("/Library/LaunchAgents");
            c.lsof = PathBuf::from("/usr/sbin/lsof");
            c.log = PathBuf::from("/usr/bin/log");
            c.ipconfig = PathBuf::from("/usr/sbin/ipconfig");
            c.pkgutil = PathBuf::from("/usr/sbin/pkgutil");
            c.installer = PathBuf::from("/usr/sbin/installer");
            c.fdesetup = PathBuf::from("/usr/bin/fdesetup");
            c.pmset = PathBuf::from("/usr/bin/pmset");
            c.last = PathBuf::from("/usr/bin/last");
            c.tmutil = PathBuf::from("/usr/bin/tmutil");
            c.taskpolicy = PathBuf::from("/usr/sbin/taskpolicy");
            c.ioreg = PathBuf::from("/usr/sbin/ioreg");
            c.autoclean_tick = Some(std::time::Duration::from_secs(300));
            c.daily_tick = Some(std::time::Duration::from_secs(300));
            c.iostat = PathBuf::from("/usr/sbin/iostat");
            c.xcrun = PathBuf::from("/usr/bin/xcrun");
            c.mdexclude = PathBuf::from(bold_proto::paths::INSTALL).join("bin/bold-mdexclude");
            c.prompt_bin =
                PathBuf::from(bold_proto::paths::INSTALL).join("current/bin/bold-prompt");
            c.pfctl = PathBuf::from("/sbin/pfctl");
            c.vmnet_prefs =
                PathBuf::from("/Library/Preferences/SystemConfiguration/com.apple.vmnet.plist");
            c.chmod = PathBuf::from("/bin/chmod");
            c.ls = PathBuf::from("/bin/ls");
            c.dscl = PathBuf::from("/usr/bin/dscl");
            c.loginwindow_prefs = PathBuf::from("/Library/Preferences/com.apple.loginwindow.plist");
            c.kcpassword = PathBuf::from("/etc/kcpassword");
            c.update_every = Some(std::time::Duration::from_secs(24 * 3600));
            c.tailscale = [
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                "/usr/local/bin/tailscale",
                "/opt/homebrew/bin/tailscale",
            ]
            .iter()
            .map(PathBuf::from)
            .collect();
            c
        }
    };
    cfg.run = run.unwrap_or(cfg.run);
    cfg.state = state.unwrap_or(cfg.state);
    cfg.test_mode = test_mode;
    cfg.owner_uid = owner;
    cfg.web_uid = web;
    cfg.ctl_gid = ctl;
    cfg.svc_uid = svc_uid;
    cfg.svc_gid = svc_gid;
    // The app user pool's sweep (`pool.rs`): BoldOS's trees under the state root that is in use, and on a real install
    // the data root and the temp dirs.
    cfg.pool_sweep = vec![cfg.state.join("data"), cfg.state.join("secrets")];
    if root.is_none() {
        cfg.pool_sweep.extend(
            [
                bold_proto::paths::DATA,
                "/private/tmp",
                "/private/var/tmp",
                "/private/var/folders",
            ]
            .map(PathBuf::from),
        );
    }
    match (profile, svc_home) {
        (Profile::Appliance, None) => {}
        (Profile::Appliance, Some(_)) => {
            die("--svc-home is for --profile workstation (the appliance's is /var/boldos)")
        }
        (Profile::Workstation, None) => die("--profile workstation needs --svc-home"),
        (Profile::Workstation, Some(h)) => cfg.set_workstation(&h).unwrap_or_else(|e| die(&e)),
    }
    cfg.boot = if test_mode {
        "00000000-0000-4000-8000-000000000000".to_string()
    } else {
        boot_session()
    };
    if survive_post {
        bold_helperd::survive::fill_owner(&mut cfg);
        exit(bold_helperd::survive::post(&cfg));
    }
    // The first dashboard claim, once per install (`dashboard.rs`). A failure is reported and does not stop helperd.
    if !test_mode {
        let now = bold_proto::time::now_ms();
        if let Err(e) = bold_helperd::dashboard::first_claim(&cfg.state, cfg.ctl_gid, now) {
            bold_proto::logeln!("bold-helperd: first dashboard claim not written: {e}");
        }
    }
    // launchd never rotates its stdout/stderr files: cap them now and every 10 minutes (the paths come from the plist).
    if !test_mode {
        bold_proto::logcap::start(|m| bold_proto::logeln!("bold-helperd: {m}"));
    }
    match Server::start(cfg) {
        Ok(server) => server.wait(),
        Err(e) => {
            bold_proto::logeln!("bold-helperd: {e}");
            exit(70);
        }
    }
}

/// `kern.bootsessionuuid`, read once (`docs/history/logging-design.md` section 9, the std-only fallback).
fn boot_session() -> String {
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "unknown-boot".to_string())
}
