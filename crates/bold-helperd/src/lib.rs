//! bold-helperd: the one root process that takes input (`docs/history/architecture-v0.1.md` section 2). It listens on
//! one socket, classifies each connection by its peer uid, checks every request against the verb table and the tier rules, writes an
//! audit line, and runs module changes as journaled transactions with rollback.
//!
//! Its base is the crate `bold-helper-core` (`Config`, `Ctx`, `policy`, `audit`, `room`, `store`, `crypto`, `exec`,
//! `safe_read`, `journal`, `deadman`, `registry`, `feed`, `layout`, `probe`, `status_file`, `report`, `defaults`;
//! `docs/roadmap.md`, milestone 1c), re-exported here whole, so `bold_helperd::<module>` and `crate::<module>`
//! paths keep resolving.
//!
//! Here: `manifest` and `modrun` (the module runner), `txn` (a change and its rollback), `component` and `apps`
//! (catalogue apps: verified third-party components, rows, the owner-session agent, verify lines), `expose`
//! (tailnet exposure with a guard, the listener audit), `survive` (the state hash, the boot-time proof, the badge),
//! `feedfetch`, `update`, `update_status`, `host`, `switch` and `prune` (the update path: a fetch and the check of a
//! signed feed, the verbs and the install, the status, what acts on processes, the switch engine with its dead-man,
//! release pruning), `regen` (a supervisor tree's registry from its fragments, and the reload), `dispatch` (one request
//! to one response), `server` (sockets and threads), `guard`, `supwatch`, `snapshots` and `probe_thread` (the guard and
//! probe threads).

pub use bold_helper_core::*;

pub mod accounts;
pub mod admit;
mod answer;
pub mod appagent;
pub mod appcatalog;
pub mod appdata;
pub mod appdirs;
pub mod appfiles;
pub mod appjournal;
pub mod applines;
pub mod applookup;
pub mod appmove;
pub mod apprecover;
pub mod approver;
pub mod apps;
pub mod appsup;
pub mod apptree;
pub mod appundo;
pub mod appupgrade;
pub mod auto;
pub mod autoclean;
pub mod candidate;
pub mod cargo_target;
pub mod channel;
pub mod cleanplan;
pub mod component;
pub mod contention;
pub mod daily;
pub mod dailystop;
pub mod dashboard;
pub mod delegate;
pub mod disk;
pub mod diskbase;
pub mod dispatch;
mod exclusion;
pub mod expose;
mod fastwalk;
pub mod feedfetch;
pub mod growth;
pub mod guard;
pub mod guestlink;
pub mod hog_events;
pub mod homedirs;
pub mod host;
pub mod launchers;
pub mod lifeboat;
pub mod listeners;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::boot;
pub mod manifest;
pub mod markfile;
pub mod marks;
pub mod modrun;
pub mod needs;
pub mod net_events;
pub mod outcomes;
pub mod pkgneeds;
pub mod pkgsession;
pub mod plists;
pub mod plugins;
pub mod pool;
mod ports;
pub mod probe_thread;
pub mod proposals;
pub mod prune;
pub mod regen;
pub mod restart;
pub mod rootsup;
pub mod rowlog;
pub mod rubric;
pub mod sandbox;
pub mod sandboxrefresh;
pub mod server;
pub mod signin;
pub mod snapshots;
pub mod spotlight;
pub mod supwatch;
pub mod survive;
pub mod svc;
pub mod sweep;
pub mod switch;
pub mod tempfam;
pub mod tm;
pub mod tmutil;
pub mod txn;
pub mod unaccounted;
pub mod update;
pub mod update_status;
pub mod vault;
pub mod vmdisk;
pub mod wear;

pub use server::Server;

/// This binary's version: the release version build-pkg gives (`BOLD_BUILD_VERSION`, read at build time), else the
/// crate's. The crates stay at one version; a pkg is 0.1.61 while the crates say 0.1.0 (`status.binary_version`).
pub const VERSION: &str = match option_env!("BOLD_BUILD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
