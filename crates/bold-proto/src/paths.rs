//! The one home of BoldOS's names and fixed paths: the launchd namespace and labels, the daemon list, the install,
//! state, data and run directories, helperd's socket, the dashboard port, and the slot directory. Every crate
//! imports them from here (`bold-launch` is std only and checks its copy in a test).
//!
//! The shell side (the pkg scripts and the modules' library) reads the same values from
//! `scripts/release/pkg/names.sh`. `crates/bold-helperd/tests/paths.rs` sources that file, renders the plists and
//! compares every value with this module, so the two cannot drift.

// The literals live in macros so that `concat!` can build the longer paths from them at compile time.
macro_rules! namespace {
    () => {
        "co.boldos"
    };
}
macro_rules! install {
    () => {
        "/Library/BoldOS"
    };
}
macro_rules! state_under_home {
    () => {
        "Library/Application Support/BoldOS"
    };
}
pub(crate) use state_under_home;
macro_rules! state {
    () => {
        concat!("/", state_under_home!())
    };
}
macro_rules! run {
    () => {
        "/var/run/boldos"
    };
}

/// The launchd namespace of the daemons, the pkg identifiers and BoldOS.app: the reverse of the domain boldos.co
/// (decision D7, 2026-12-16).
pub const NAMESPACE: &str = namespace!();
/// The namespace before 2026-12-16. The pkg moves a Mac off it (`postinstall`, `migrate_namespace`); uninstall
/// still knows it.
pub const OLD_NAMESPACE: &str = "com.boldos";

/// The LaunchDaemons the pkg installs, by short name, in bootstrap order. The label is `<NAMESPACE>.<name>`.
pub const DAEMONS: [&str; 6] = ["helperd", "web", "supd", "rootsupd", "appsupd", "lifeboat"];
/// The jobs helperd loads for a while and then removes: the dead-man of a settings change, the dead-man of an
/// update, and the survival run after a reboot. The label is `<NAMESPACE>.<name>`.
pub const HELPER_JOBS: [&str; 3] = ["deadman", "deadman.update", "survive-post"];
pub const DEADMAN_LABEL: &str = concat!(namespace!(), ".deadman");
pub const DEADMAN_UPDATE_LABEL: &str = concat!(namespace!(), ".deadman.update");
pub const SURVIVE_LABEL: &str = concat!(namespace!(), ".survive-post");
/// An app's session agent is `<APP_AGENT_PREFIX><app id>`.
pub const APP_AGENT_PREFIX: &str = concat!(namespace!(), ".app.");
/// A command that `boldos keep` runs is `<KEEP_AGENT_PREFIX><name>`, in the owner's own `~/Library/LaunchAgents`.
pub const KEEP_AGENT_PREFIX: &str = concat!(namespace!(), ".keep.");

/// The launchd label of a daemon or job: `<NAMESPACE>.<name>`.
pub fn label(name: &str) -> String {
    format!("{NAMESPACE}.{name}")
}

/// Code: the releases, `current`, `previous`, the stable launchers in `bin/`, verified components.
pub const INSTALL: &str = install!();
/// `INSTALL` with its trailing slash, for a prefix test on a path.
pub const INSTALL_PREFIX: &str = concat!(install!(), "/");
/// Verified third-party components (an app's binaries) live here. Not BoldOS's own code.
pub const COMPONENTS_PREFIX: &str = concat!(install!(), "/components/");
/// The supervisor client: the stable launcher of the current release.
pub const SUP_EXE: &str = concat!(install!(), "/bin/bold-sup");
/// The current release's modules.
pub const MODULES: &str = concat!(install!(), "/current/modules");
/// The current release's uninstall script (`scripts/release/pkg/uninstall`, shipped in `libexec/`).
pub const UNINSTALL: &str = concat!(install!(), "/current/libexec/uninstall");

/// helperd's state root (root-owned): plans, approvals, journal, events, decisions, receipts.
pub const STATE: &str = state!();
/// The same folder under a home directory: the workstation supervisor's root and the `boldos sim` records.
pub const STATE_UNDER_HOME: &str = state_under_home!();
/// The lifeboat's folder: its rules, log and status.
pub const LIFEBOAT_DIR: &str = concat!(state!(), "/lifeboat");
/// The lifeboat's rules file: its only input.
pub const LIFEBOAT_RULES: &str = concat!(state!(), "/lifeboat/rules.json");
/// The dashboard's one-time sign-in links (helperd writes, bold-web reads).
pub const DASHBOARD_LINKS: &str = concat!(state!(), "/dashboard/links");

/// The data root: `_boldsvc`'s home, the supervisor's root and `HOME` in the appliance profile.
pub const DATA: &str = "/var/boldos";
/// The supervisor's state in the appliance profile (`--state` in the supd plist).
pub const SUP_STATE: &str = "/var/boldos/sup";
/// The event roots (`docs/parts/logging.md`): helperd's stream lives under `EVENTS`, the supervisor's under
/// `SUP_EVENTS` (`<its --state>/events`). `boldos events` reads both.
pub const EVENTS: &str = concat!(state!(), "/events");
/// The supervisor's event root in the appliance profile: `SUP_STATE` + `/events`.
pub const SUP_EVENTS: &str = "/var/boldos/sup/events";
/// `_boldweb`'s home and the dashboard's working directory.
pub const WEB_DIR: &str = "/var/boldos-web";

/// The root supervisor tree (`co.boldos.rootsupd`, `docs/parts/supervisor.md`): BoldOS's own root jobs. Its tree name.
pub const ROOT_TREE: &str = "root";
/// The apps tree (`co.boldos.appsupd`, `docs/parts/supervisor.md`, "The apps tree"): a root supervisor that runs only
/// app rows, each as its app's own pool user. Its tree name.
pub const APPS_TREE: &str = "apps";
/// The apps tree's state root and `--root` (root:wheel 0755). A sibling of `DATA` (which `_boldsvc` owns) and of
/// `ROOT_DATA` (whose rows are BoldOS's own, as root): the apps tree's files and its rows' logs are in neither.
pub const APPS_DATA: &str = "/var/boldos-apps";
/// The apps tree's state: `--state APPS_DATA`, so the tree's files are in `/var/boldos-apps/apps-sup/`.
pub const APPS_SUP: &str = "/var/boldos-apps/apps-sup";
/// The apps tree's registry document and the folder of its fragments, one per app (helperd writes both).
pub const APPS_REGISTRY: &str = concat!(state!(), "/registry/apps.json");
pub const APPS_FRAGMENTS: &str = concat!(state!(), "/registry/apps.d");
/// The root tree's state root and `--root` (root:wheel). A sibling of `DATA`, not a folder in it: `_boldsvc` owns
/// `DATA` and could replace a directory of root's inside it.
pub const ROOT_DATA: &str = "/var/boldos-root";
/// The root tree's state: `--state ROOT_DATA`, so the tree's files are in `/var/boldos-root/root-sup/`.
pub const ROOT_SUP: &str = "/var/boldos-root/root-sup";
/// The root tree's registry document, and the folder of its fragments (helperd writes both; nothing else does).
pub const ROOT_REGISTRY: &str = concat!(state!(), "/registry/root.json");
pub const ROOT_FRAGMENTS: &str = concat!(state!(), "/registry/root.d");

/// helperd's runtime directory (removed on every uninstall).
pub const RUN: &str = run!();
/// The file name of helperd's socket in `RUN`.
pub const HELPER_SOCKET_NAME: &str = "helper.sock";
/// helperd's one socket (root:_boldctl 0660).
pub const HELPER_SOCKET: &str = concat!(run!(), "/helper.sock");
/// The socket `bold-prompt signin` takes its order from while helperd answers Apple's sign-in pop-up
/// (`docs/parts/signin.md`). `tools/bold-prompt` has the same path; a test compares.
pub const SIGNIN_SOCKET: &str = concat!(run!(), "/apple-signin.sock");
pub const SIGNIN_SOCKET_NAME: &str = "apple-signin.sock";
/// The LaunchAgent label of that run, in the owner's session.
pub const SIGNIN_LABEL: &str = concat!(namespace!(), ".apple-signin");
/// The shared slot directory of `boldos slot` (`docs/parts/room.md`).
pub const SLOT_DIR: &str = concat!(run!(), "/slots");

/// The dashboard listens on 127.0.0.1 and ::1 at this port.
pub const DASHBOARD_PORT: u16 = 8480;
/// Every printed dashboard URL starts with this: the number, not `localhost`. That name gives `::1` first, where any
/// program can listen when the dashboard does not hold it, and a false page there could take the approval passphrase.
pub const DASHBOARD_URL: &str = "http://127.0.0.1:8480/";

/// The CLI's link on PATH.
pub const CLI_LINK: &str = "/usr/local/bin/boldos";
/// BoldOS.app, copied from the release by `postinstall`.
pub const APP: &str = "/Applications/BoldOS.app";

/// The ids of BoldOS's hidden accounts (`docs/parts/pkg.md`, "The account ids"): a new user or group takes the lowest
/// free id in `ID_MIN..=ID_MAX`, above 500 and away from 200-400, where Apple adds system accounts in a macOS update.
pub const ID_MIN: u32 = 900;
pub const ID_MAX: u32 = 999;
/// The block an install made before used. Its accounts keep their ids.
pub const OLD_ID_MIN: u32 = 200;
pub const OLD_ID_MAX: u32 = 400;
/// The app user pool's account names: `_boldapp1`, `_boldapp2`, ...
pub const POOL_PREFIX: &str = "_boldapp";
/// The primary group of a pool user (as of the role users): gid -2 (`nobody` in the directory), which owns nothing.
/// Not -1: to `setgid` on macOS that means "no change".
pub const POOL_GID: u32 = 4_294_967_294;

/// The file beside the lifeboat's rules that lists the pool users whose app rows run (`{"v":1,"uids":[...]}`): helperd
/// writes it, the lifeboat adds them to its scope.
pub const POOL_UIDS_FILE: &str = "pool-uids.json";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_derived_names_agree() {
        assert_eq!(DASHBOARD_URL, format!("http://127.0.0.1:{DASHBOARD_PORT}/"));
        assert_eq!(STATE, format!("/{STATE_UNDER_HOME}"));
        assert_eq!(HELPER_SOCKET, format!("{RUN}/{HELPER_SOCKET_NAME}"));
        assert_eq!(SIGNIN_SOCKET, format!("{RUN}/{SIGNIN_SOCKET_NAME}"));
        let swift = include_str!("../../../tools/bold-prompt/Sources/PromptCore/RootLink.swift");
        assert!(swift.contains(&format!("signinSocket = \"{SIGNIN_SOCKET}\"")));
        assert!(SUP_STATE.starts_with(DATA));
        assert!(
            !ROOT_DATA.starts_with(&format!("{DATA}/")),
            "the root tree is outside the _boldsvc home"
        );
        assert_eq!(ROOT_SUP, format!("{ROOT_DATA}/{ROOT_TREE}-sup"));
        assert_eq!(APPS_SUP, format!("{APPS_DATA}/{APPS_TREE}-sup"));
        assert!(
            !APPS_DATA.starts_with(&format!("{DATA}/"))
                && !APPS_DATA.starts_with(&format!("{ROOT_DATA}/"))
        );
        assert_eq!(APPS_REGISTRY, format!("{STATE}/registry/apps.json"));
        assert_eq!(APPS_FRAGMENTS, format!("{STATE}/registry/apps.d"));
        assert_eq!(ROOT_REGISTRY, format!("{STATE}/registry/root.json"));
        assert_eq!(ROOT_FRAGMENTS, format!("{STATE}/registry/root.d"));
        assert_eq!(EVENTS, format!("{STATE}/events"));
        assert_eq!(SUP_EVENTS, format!("{SUP_STATE}/events"));
        for j in HELPER_JOBS {
            assert!(!DAEMONS.contains(&j), "{j}");
        }
        assert_eq!(DEADMAN_LABEL, label(HELPER_JOBS[0]));
        assert_eq!(DEADMAN_UPDATE_LABEL, label(HELPER_JOBS[1]));
        assert_eq!(SURVIVE_LABEL, label(HELPER_JOBS[2]));
        assert_eq!(APP_AGENT_PREFIX, format!("{NAMESPACE}.app."));
    }
}
