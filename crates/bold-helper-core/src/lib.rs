//! bold-helper-core: the base of `bold-helperd` (`docs/roadmap.md`, milestone 1c). `Config`, the shared state of
//! one helperd (`Ctx`: the single-flight and per-app locks, the event writer, the audit log, the guard counters),
//! and the modules that need nothing above them: `policy` (who may call what, pure), `audit`, `room` (the disk
//! guard), `store` (plans, approvals, jobs), `crypto`, `exec` (running a program with a timeout), `safe_read`,
//! `journal`, `deadman`, `tree` (the three supervisor trees: names, places, client), `registry` (the supervisor's registry), `rowsandbox` (the row sandbox's paths and the regen's check of them), `feed` (the update feed), `prefs` (the owner's preferences and needs answers in `decisions.json`), `layout` (the release
//! tree and the update switch's journal as others read it), `probe` (launchd facts), `status_file`
//! (`status.json`), `report` (rate-limited error reports) and `defaults`.
//!
//! Cargo enforces the direction: nothing here can name a module of `bold-helperd`. `bold-helperd` re-exports this
//! crate at its root, so `bold_helperd::<module>` and `crate::<module>` inside it still resolve.

pub mod audit;
pub mod crypto;
pub mod deadman;
pub mod defaults;
pub mod exec;
pub mod feed;
pub mod journal;
pub mod layout;
pub mod policy;
pub mod prefs;
pub mod probe;
pub mod profile;
pub mod registry;
pub mod report;
pub mod room;
pub mod rowsandbox;
pub mod safe_read;
pub mod status_file;
pub mod store;
pub mod tree;

use audit::Audit;
use bold_proto::event::Sev;
use bold_proto::json::Value;
use bold_proto::writer::Writer;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub use policy::{Class, Peer};
pub use profile::Profile;

#[derive(Clone, Debug)]
pub struct Config {
    /// The directory that holds `helper.sock`.
    pub run: PathBuf,
    /// The root-truth directory (`$BOLD_STATE`): plans, approvals, jobs, journal, audit, events.
    pub state: PathBuf,
    /// The module tree: `<modules>/<name>/module.json` and the scripts.
    pub modules: PathBuf,
    /// Skip the socket ownership checks, remap peer uids through `<state>/test-uid-map`, and refuse to run as
    /// root. For tests only.
    pub test_mode: bool,
    /// Test mode only: how long an app change waits for what a test says will come (a bootout, a bootstrap, green rows),
    /// in place of test mode's short waits, which a busy Mac can outlast. None in production, and not read there.
    pub test_app_wait: Option<Duration>,
    /// The peer uids of the owner and web classes (the install owner, `_boldweb`), and the gid of `_boldctl`
    /// that owns the socket. All three are required unless `test_mode`.
    pub owner_uid: Option<u32>,
    pub web_uid: Option<u32>,
    pub ctl_gid: Option<u32>,
    /// The uid and gid the supervisor client runs as (`_boldsvc` and its primary group). Required for a
    /// registry reload unless `test_mode`; test mode never switches uid.
    pub svc_uid: Option<u32>,
    pub svc_gid: Option<u32>,
    /// The install profile (`profile.rs`, `--profile`): `appliance` unless helperd was started with another.
    pub profile: Profile,
    /// The service user's `HOME` for the commands helperd runs as it (`registry::as_svc`), and the supervisor's
    /// root (`tree::Tree`: its `--root`; its `--state` is `<svc_root>/sup`). Both `/var/boldos` in the appliance; the
    /// owner's home and `<home>/Library/Application Support/BoldOS` in the workstation profile.
    pub svc_home: PathBuf,
    pub svc_root: PathBuf,
    /// The supervisor client helperd runs as root (`Tree::call`: `reload`, `start`, `stop`, `status`).
    pub sup_exe: PathBuf,
    /// The state roots of the root tree (`co.boldos.rootsupd`) and the apps tree (`co.boldos.appsupd`). The workstation
    /// has neither tree (`Tree::exists`).
    pub root_data: PathBuf,
    pub apps_data: PathBuf,
    /// Roots a registry row's `run[0]` may sit under besides `/Library/BoldOS` and `boldos_root`.
    pub registry_roots: Vec<PathBuf>,
    /// Apps (`apps.rs`, `component.rs`). The release's catalogue dir (`catalog.json`, `components.json`).
    pub catalog: PathBuf,
    /// `/Library/BoldOS`: `components/<name>/<ver>/` and `bin/` (the `${bin}` placeholder).
    pub boldos_root: PathBuf,
    /// The `_boldsvc`-owned download dir (`/var/boldos/staging`).
    pub staging: PathBuf,
    /// How long `svc.*` waits for the row's verdict to settle (production 30 s; short in tests).
    pub svc_settle: Duration,
    /// Where an app's owner-session LaunchAgent goes (`/Library/LaunchAgents`).
    pub launch_agents: PathBuf,
    /// The file whose owner is the console user (`/dev/console`), for the reboot report.
    pub console: PathBuf,
    /// The tools a component install runs: production `/usr/bin/{curl,tar,ditto,codesign,plutil}`, `/bin/ps`.
    pub curl: PathBuf,
    pub tar: PathBuf,
    pub ditto: PathBuf,
    pub codesign: PathBuf,
    pub plutil: PathBuf,
    pub ps: PathBuf,
    pub boot: String,
    /// Each module script gets this long.
    pub script_timeout: Duration,
    /// The dead-man (`deadman.rs`): launchctl (empty: none, so arming fails closed; production
    /// `/bin/launchctl`), the sh its job runs, the directory its plist goes in, and its label.
    pub launchctl: PathBuf,
    pub sh: PathBuf,
    pub launch_daemons: PathBuf,
    pub deadman_label: String,
    /// The Tailscale CLIs `expose.*` may use, first existing wins (empty: none, so `expose.tailnet` says so).
    pub tailscale: Vec<PathBuf>,
    /// `lsof` for the listener audit (empty: no audit; production `/usr/sbin/lsof`).
    pub lsof: PathBuf,
    /// `log` for the recent Sandbox denials `verify` reports (empty: none read; production `/usr/bin/log`).
    pub log: PathBuf,
    /// `ipconfig` for the LAN address of `expose.lan` (empty: none, so `expose.lan` says so; production
    /// `/usr/sbin/ipconfig`). It is asked `getifaddr` for `en0`, then `en1`.
    pub ipconfig: PathBuf,
    /// Survival (`survive.rs`): `sw_vers` and `sysctl` for the state hash and the boot time, and how long and
    /// how often `post` looks for the box to come green.
    pub sw_vers: PathBuf,
    pub sysctl: PathBuf,
    pub survive_wait: Duration,
    pub survive_poll: Duration,
    /// Update (`update.rs`, `switch.rs`, `prune.rs`). `pkgutil` and `installer` are empty unless production sets
    /// them (`/usr/sbin/...`), so a test that forgets a fake fails closed instead of running the real one.
    pub pkgutil: PathBuf,
    pub installer: PathBuf,
    /// The code requirement the feed's signature must meet (`feed::requirement`, built from the pinned Team ID). Tests
    /// only: None in production, and nothing outside a test sets it. A test sets a requirement an ad-hoc signature
    /// meets, to reach the checks after the signature.
    pub feed_requirement: Option<String>,
    /// The boot lines (`boot.rs`): `fdesetup` and `pmset`, read only (empty: no line; production `/usr/bin/...`).
    pub fdesetup: PathBuf,
    pub pmset: PathBuf,
    /// `last`, for the cause of the last restart (`restart.rs`; empty: not asked; production `/usr/bin/last`).
    pub last: PathBuf,
    /// `tmutil` for the local snapshots (`snapshots.rs`): list, and thin below the floor when a release freed
    /// nothing (empty: neither; production `/usr/bin/tmutil`).
    pub tmutil: PathBuf,
    /// `taskpolicy -b` runs the disk worker throttled (`disk::run_worker_as`); `ioreg` gives the owner's input idle
    /// time (`HIDIdleTime`) and `iostat` the disk IO for the contention readings (`contention.rs`). Empty: not used
    /// (the worker runs plain; that reading is None). Production `/usr/sbin/...`.
    pub taskpolicy: PathBuf,
    pub ioreg: PathBuf,
    /// The automatic cleanup's timer (`autoclean.rs`): a Mac sets 5 minutes; None (tests, the golden run) starts no
    /// timer, and a test calls `autoclean::tick` itself.
    pub autoclean_tick: Option<Duration>,
    /// The daily disk report's timer (`daily.rs`): the same rule.
    pub daily_tick: Option<Duration>,
    /// Test mode only: the program that runs as the disk worker's process, as the test's own uid. Empty: the worker runs
    /// inside helperd in test mode, and production always runs its own binary.
    pub test_disk_worker: PathBuf,
    pub iostat: PathBuf,
    /// `xcrun` for `disk.clean simulators`: it deletes a simulator that `boldos sim run` recorded and left behind, by
    /// its UDID, as the owner (`docs/parts/sim.md`). Empty: none is deleted; production `/usr/bin/xcrun`.
    pub xcrun: PathBuf,
    /// `bold-mdexclude` for `spotlight.exclude` and `spotlight.include` (`vendor/mdexclude`): it reads and changes
    /// Spotlight's exclusion list with the calls System Settings makes. Empty: none, so both verbs refuse and change
    /// nothing; production `/Library/BoldOS/bin/bold-mdexclude`.
    pub mdexclude: PathBuf,
    /// `bold-prompt` for Apple's sign-in pop-up (`signin.rs`): the release's own file, never a launcher (TCC judges the
    /// program launchd started). Empty: none, so the verbs say so; production `/Library/BoldOS/current/bin/bold-prompt`.
    pub prompt_bin: PathBuf,
    /// `pfctl` for a package app's guest network (`pkgneeds.rs`, the anchor `bold_proto::vmnet::ANCHOR`). Empty: none,
    /// so an install that asks for `needs.vms.net` fails closed; production `/sbin/pfctl`.
    pub pfctl: PathBuf,
    /// vmnet's preferences, read for the guest network's address (`Shared_Net_Address`, `Shared_Net_Mask`). Empty or
    /// absent: the default 192.168.64.0/24; production `/Library/Preferences/SystemConfiguration/com.apple.vmnet.plist`.
    pub vmnet_prefs: PathBuf,
    /// A package app's session data (`pkgsession.rs`): `chmod` sets the inherited ACL entry for `_boldsvc` (on the open
    /// directory, `/dev/fd/0`) and `ls` reads it back (`ls -led`). Empty: none, so an install that asks for
    /// `needs.session_data` fails closed and its verify line is red; production `/bin/chmod` and `/bin/ls`.
    pub chmod: PathBuf,
    pub ls: PathBuf,
    /// `dscl` for BoldOS's accounts (`accounts.rs`: verify reads the directory; `pool.rs`: the app user pool makes
    /// its users). Empty: none, so verify reads the test files in test mode and a pool user cannot be made outside
    /// it; production `/usr/bin/dscl`.
    pub dscl: PathBuf,
    /// The dirs an app user's sweep looks in (`pool.rs`, `free`): BoldOS's trees and the temp dirs. `Config::under`:
    /// `<state>/data` and `<state>/secrets`; production adds `/var/boldos`, `/private/tmp`, `/private/var/tmp` and
    /// `/private/var/folders` (each user's own temp dir).
    pub pool_sweep: Vec<PathBuf>,
    /// The login window's preferences (`autoLoginUser`) and `/etc/kcpassword`, read for the session row's
    /// auto-login line. Empty: not read (the line says so); production
    /// `/Library/Preferences/com.apple.loginwindow.plist` and `/etc/kcpassword`.
    pub loginwindow_prefs: PathBuf,
    pub kcpassword: PathBuf,
    /// The switch's own dead-man job (`co.boldos.deadman.update`): it can be armed while a module's is not.
    pub update_label: String,
    /// The soak between the two health checks (600 s), how long a health check waits for the new processes
    /// (120 s), and how long the dead-man waits for helperd to come back after a restart (300 s). Seconds in tests.
    pub update_soak: Duration,
    pub update_health: Duration,
    pub update_return: Duration,
    /// The feed check timer (production: daily). None: no timer.
    pub update_every: Option<Duration>,
    /// How long one request line may take from its first byte to its newline (30 s), and how long a
    /// connection may sit idle between requests (also 30 s). A client that trickles a line is cut off.
    pub read_deadline: Duration,
    /// The disk guard (`room.rs`): the reserve's size (production `room::RESERVE_BYTES`; test mode keeps none
    /// unless `disk_fake` is set), and a file whose number replaces statvfs's free bytes (tests only).
    pub reserve_bytes: u64,
    pub disk_fake: Option<PathBuf>,
    /// The lifeboat's swap reserve (`bold_lifeboat_contract::reserve`), made at the lifeboat reconcile; 0: none. Like
    /// `reserve_bytes`, test mode makes it only when `disk_fake` is set.
    pub swap_reserve_bytes: u64,
    /// Concurrent connections (`server.rs`): over it, the oldest idle one is closed.
    pub conn_max: usize,
    /// `verify` stops starting module checks after this long; the rest are red `skipped` lines.
    pub verify_budget: Duration,
    /// The guard thread's period (5 s), and the supervisor watchdog (`supwatch.rs`): how often it looks (10 s),
    /// how long a stopped or CPU-idle supervisor with a stale `status.json` is tolerated (60 s), how long it
    /// waits after SIGCONT before a kickstart (15 s), and the least time between two actions (10 min).
    /// Judge the supervisor from launchd and the process table at all (production: true; a test rig that
    /// sets a fake launchctl for other reasons leaves it false, so the watchdog's `launchctl print` stays out of its log).
    /// It also makes `Tree::call` name launchd's supervisor pid to the client, or fail closed (P5, 2026-12-14).
    pub sup_judge: bool,
    pub guard_tick: Duration,
    pub sup_sample: Duration,
    pub sup_wedge: Duration,
    pub sup_cont_wait: Duration,
    pub sup_cooldown: Duration,
    /// How long a change waits for the start reconcile, when that holds the change lock (`Ctx::lock_for_change`).
    pub start_wait: Duration,
    /// How long the start reconcile waits for the change lock (`update::start`).
    pub reconcile_wait: Duration,
}

impl Config {
    /// Everything under one directory: `<root>/run`, `<root>/state`, and each installed path at its own place below
    /// `root` (`<root>/Library/BoldOS`, `<root>/var/boldos`). With the root `/` these are the production paths; with a
    /// temp folder a test cannot reach a BoldOS that is installed on the same Mac (2026-12-21: a test read the live
    /// release of the Mac it ran on). Only read-only system tools keep a fixed path.
    pub fn under(root: &Path, modules: &Path) -> Config {
        let at = |p: &str| root.join(p.trim_start_matches('/'));
        let data = at(registry::SVC_HOME);
        Config {
            run: root.join("run"),
            state: root.join("state"),
            modules: modules.to_path_buf(),
            test_mode: false,
            test_app_wait: None,
            owner_uid: None,
            web_uid: None,
            ctl_gid: None,
            svc_uid: None,
            svc_gid: None,
            profile: Profile::Appliance,
            svc_home: data.clone(),
            sup_exe: at(registry::SUP_EXE),
            root_data: at(bold_proto::paths::ROOT_DATA),
            apps_data: at(bold_proto::paths::APPS_DATA),
            registry_roots: Vec::new(),
            catalog: modules
                .parent()
                .map_or_else(|| root.join("catalog"), |p| p.join("catalog")),
            boldos_root: at(registry::INSTALL_ROOT),
            staging: data.join("staging"),
            svc_root: data,
            svc_settle: Duration::from_secs(30),
            launch_agents: root.join("LaunchAgents"),
            console: PathBuf::from("/dev/console"),
            curl: PathBuf::from("/usr/bin/curl"),
            tar: PathBuf::from("/usr/bin/tar"),
            ditto: PathBuf::from("/usr/bin/ditto"),
            codesign: PathBuf::from("/usr/bin/codesign"),
            plutil: PathBuf::from("/usr/bin/plutil"),
            ps: PathBuf::from("/bin/ps"),
            boot: "unknown-boot".to_string(),
            script_timeout: Duration::from_secs(120),
            launchctl: PathBuf::new(),
            sh: PathBuf::from("/bin/sh"),
            launch_daemons: root.join("LaunchDaemons"),
            deadman_label: bold_proto::paths::DEADMAN_LABEL.to_string(),
            tailscale: Vec::new(),
            lsof: PathBuf::new(),
            log: PathBuf::new(),
            ipconfig: PathBuf::new(),
            sw_vers: PathBuf::from("/usr/bin/sw_vers"),
            sysctl: PathBuf::from("/usr/sbin/sysctl"),
            survive_wait: defaults::SURVIVE_WAIT,
            survive_poll: defaults::SURVIVE_POLL,
            pkgutil: PathBuf::new(),
            installer: PathBuf::new(),
            feed_requirement: None,
            fdesetup: PathBuf::new(),
            pmset: PathBuf::new(),
            last: PathBuf::new(),
            tmutil: PathBuf::new(),
            taskpolicy: PathBuf::new(),
            ioreg: PathBuf::new(),
            autoclean_tick: None,
            daily_tick: None,
            test_disk_worker: PathBuf::new(),
            iostat: PathBuf::new(),
            xcrun: PathBuf::new(),
            mdexclude: PathBuf::new(),
            prompt_bin: PathBuf::new(),
            pfctl: PathBuf::new(),
            vmnet_prefs: PathBuf::new(),
            chmod: PathBuf::new(),
            ls: PathBuf::new(),
            dscl: PathBuf::new(),
            pool_sweep: vec![root.join("state/data"), root.join("state/secrets")],
            loginwindow_prefs: PathBuf::new(),
            kcpassword: PathBuf::new(),
            update_label: bold_proto::paths::DEADMAN_UPDATE_LABEL.to_string(),
            update_soak: Duration::from_secs(600),
            update_health: Duration::from_secs(120),
            update_return: Duration::from_secs(300),
            update_every: None,
            read_deadline: Duration::from_secs(30),
            reserve_bytes: room::RESERVE_BYTES,
            disk_fake: None,
            swap_reserve_bytes: bold_lifeboat_contract::reserve::BYTES,
            conn_max: 128,
            verify_budget: Duration::from_secs(30),
            sup_judge: false,
            guard_tick: defaults::GUARD_TICK,
            sup_sample: Duration::from_secs(10),
            sup_wedge: Duration::from_secs(60),
            sup_cont_wait: Duration::from_secs(15),
            sup_cooldown: Duration::from_secs(600),
            start_wait: Duration::from_secs(15),
            reconcile_wait: Duration::from_secs(900),
        }
    }
}

/// The verb of the start reconcile while it holds the change lock.
pub const START_RECONCILE: &str = "lifeboat.reconcile";

/// Who holds the single-flight lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub txn: String,
    pub verb: String,
}

/// The shared state of one helperd.
pub struct Ctx {
    pub cfg: Config,
    events: Mutex<Writer>,
    audit: Mutex<Audit>,
    holder: Mutex<Option<Holder>>,
    /// Apps with a long job running outside the single-flight lock (a `model.pull`): see `try_app_lock`.
    app_locks: Mutex<Vec<(String, Holder)>>,
    /// The `disk` reports someone asked for that run now: the daily report does not start beside one.
    pub disk_reports: AtomicUsize,
    /// Tier 0 audit coalescing: `<class> <verb>` -> (last line written; calls since, not written). An
    /// `Instant`: a wall clock that is set back does not hold the lines back.
    observed: Mutex<HashMap<String, (Option<Instant>, u64)>>,
    /// The resource guard's counters (`status.guard`).
    pub guard: GuardCounters,
    /// Apple's sign-in pop-up as it was last shown (`signin.rs`): held while one look or answer runs. Memory only.
    pub signin: Mutex<Option<ShownPopup>>,
}

/// The pop-up an answer may name: the id the owner was given, what it stands for on the screen, and when it was shown.
pub struct ShownPopup {
    pub id: String,
    pub bind: String,
    pub at: Instant,
}

/// Counters the resource guard shows in `status` (`docs/parts/guard.md`).
#[derive(Default)]
pub struct GuardCounters {
    /// Open connections, and connections closed to make room or refused busy.
    pub conns: AtomicUsize,
    pub evicted: AtomicU64,
    pub refused_busy: AtomicU64,
    /// Connections closed on a read error, mostly a request that did not arrive in time.
    pub timed_out: AtomicU64,
    /// Failed `accept` calls on the helper socket, and thread spawns that failed (a connection answered busy).
    pub accept_errors: AtomicU64,
    pub no_thread: AtomicU64,
    /// Tier 0 audit lines not written: coalesced, or the write failed.
    pub audit_coalesced: AtomicU64,
    pub audit_failed: AtomicU64,
    /// The last disk band an event was written for (`room::Band as u8`).
    pub band_seen: AtomicU8,
    /// launchd's last answers, kept off the request path (`probe.rs`).
    pub probe: probe::Cache,
}

/// One Tier 0 audit line per class and verb per this long; the line carries how many calls it stands for.
pub const OBSERVE_AUDIT_EVERY_MS: u64 = 10_000;

/// Held for the length of a long per-app job. Dropping it frees the app.
pub struct AppLockGuard<'a> {
    ctx: &'a Ctx,
    app: String,
}

impl Drop for AppLockGuard<'_> {
    fn drop(&mut self) {
        lock(&self.ctx.app_locks).retain(|(a, _)| *a != self.app);
    }
}

/// Held for the length of one change. Dropping it frees the lock, also when the thread panics.
pub struct LockGuard<'a> {
    ctx: &'a Ctx,
}

impl LockGuard<'_> {
    /// Keep the lock after this guard goes: an armed dead-man holds it until `confirm` or the fire, which
    /// call `Ctx::release`.
    pub fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.ctx.holder) = None;
    }
}

/// A poisoned mutex still holds good data here: take it.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Ctx {
    pub fn open(cfg: Config) -> Result<Ctx, String> {
        let reserve = if cfg.test_mode && cfg.disk_fake.is_none() {
            0
        } else {
            cfg.reserve_bytes
        };
        room::init(&cfg.state, cfg.disk_fake.clone(), reserve);
        let mut events = Writer::open(
            &cfg.state.join("events").join("helperd"),
            bold_proto::Src::Helperd,
            &cfg.boot,
            std::process::id(),
        )
        .map_err(|e| format!("cannot open the event stream: {e}"))?;
        events.set_space(Box::new(room::space));
        let audit = Audit::open(&cfg.state.join("audit.jsonl"), &cfg.boot)
            .map_err(|e| format!("cannot open audit.jsonl: {e}"))?;
        Ok(Ctx {
            cfg,
            events: Mutex::new(events),
            audit: Mutex::new(audit),
            holder: Mutex::new(None),
            app_locks: Mutex::new(Vec::new()),
            disk_reports: AtomicUsize::new(0),
            observed: Mutex::new(HashMap::new()),
            guard: GuardCounters::default(),
            signin: Mutex::new(None),
        })
    }

    /// The event stream's counts (`status.guard.events`).
    pub fn event_counts(&self) -> bold_proto::writer::Counts {
        lock(&self.events).counts()
    }

    /// A Tier 0 call's audit line: at most one per class and verb per `OBSERVE_AUDIT_EVERY_MS`, not synced,
    /// and never a reason to fail the call. A busy audit file is not waited for. A status poll every second
    /// would otherwise write and fsync 86,400 lines a day.
    /// Returns false when the call was coalesced (no line, and the caller writes no event either).
    pub fn audit_observe(&self, key: &str, msg: &str, mut data: Value) -> bool {
        let now = Instant::now();
        let every = Duration::from_millis(OBSERVE_AUDIT_EVERY_MS);
        let since = {
            let mut m = lock(&self.observed);
            if m.len() > 256 {
                m.clear();
            }
            let e = m.entry(key.to_string()).or_insert((None, 0));
            if e.0.is_some_and(|at| now.duration_since(at) < every) {
                e.1 += 1;
                self.guard.audit_coalesced.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            let since = e.1;
            *e = (Some(now), 0);
            since
        };
        data.set("coalesced", bold_proto::json::n(since as f64));
        self.audit_unsynced(msg, data);
        true
    }

    /// A failed Tier 0 call's audit line: every one is written (a failure is worth a line), but not synced and
    /// never waited for, like `audit_observe`. On the test Mac under a root fsync loop, a synced line here held the
    /// reply of `app info no-such-app` for up to 1.5 s (p90 983 ms) while the verb took 1 ms.
    pub fn audit_unsynced(&self, msg: &str, data: Value) {
        let mono = self.mono();
        let wrote = match self.audit.try_lock() {
            Ok(mut a) => a.append(mono, msg, None, data, false),
            Err(std::sync::TryLockError::Poisoned(p)) => {
                p.into_inner().append(mono, msg, None, data, false)
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                Err(std::io::Error::other("the audit file is busy"))
            }
        };
        if wrote.is_err() {
            self.guard.audit_failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn mono(&self) -> i64 {
        lock(&self.events).mono()
    }

    /// Write one event. A failed write is reported on stderr and never fails the verb: the audit line
    /// and the journal are the records that must not be lost.
    pub fn event(
        &self,
        id: &str,
        sev: Sev,
        msg: &str,
        txn: Option<&str>,
        data: Value,
        dur_ms: Option<i64>,
    ) {
        if let Err(e) = lock(&self.events).emit(id, sev, msg, txn, data, dur_ms) {
            bold_proto::logeln!("bold-helperd: event {id} not written: {e}");
        }
    }

    pub fn audit(&self, msg: &str, txn: Option<&str>, data: Value) -> std::io::Result<()> {
        let mono = self.mono();
        lock(&self.audit).append(mono, msg, txn, data, true)
    }

    /// Take the single-flight lock for a change, or say who holds it.
    pub fn try_lock(&self, txn: &str, verb: &str) -> Result<LockGuard<'_>, Holder> {
        let mut h = lock(&self.holder);
        match h.as_ref() {
            Some(cur) => Err(cur.clone()),
            None => {
                *h = Some(Holder {
                    txn: txn.to_string(),
                    verb: verb.to_string(),
                });
                Ok(LockGuard { ctx: self })
            }
        }
    }

    /// `try_lock` for a change that someone asked for. When the holder is the start reconcile, it waits up to
    /// `start_wait`: a first change after a restart is not refused for work the caller knows nothing of. Any other holder
    /// refuses at once, and so does an open switch.
    pub fn lock_for_change(&self, txn: &str, verb: &str) -> Result<LockGuard<'_>, Holder> {
        let end = Instant::now() + self.cfg.start_wait;
        loop {
            match self.try_lock(txn, verb) {
                Err(h)
                    if h.verb == START_RECONCILE
                        && Instant::now() < end
                        && layout::open_switch(&self.cfg).is_none() =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                r => return r,
            }
        }
    }

    /// Take one app's lock for a long job that runs outside the single-flight lock, or say who holds it.
    pub fn try_app_lock(
        &self,
        app: &str,
        txn: &str,
        verb: &str,
    ) -> Result<AppLockGuard<'_>, Holder> {
        let mut l = lock(&self.app_locks);
        if let Some((_, h)) = l.iter().find(|(a, _)| a == app) {
            return Err(h.clone());
        }
        l.push((
            app.to_string(),
            Holder {
                txn: txn.to_string(),
                verb: verb.to_string(),
            },
        ));
        Ok(AppLockGuard {
            ctx: self,
            app: app.to_string(),
        })
    }

    /// Who holds this app's lock, if anyone.
    pub fn app_holder(&self, app: &str) -> Option<Holder> {
        lock(&self.app_locks)
            .iter()
            .find(|(a, _)| a == app)
            .map(|(_, h)| h.clone())
    }

    /// Free the lock if `txn` holds it (the end of an armed change).
    pub fn release(&self, txn: &str) {
        let mut h = lock(&self.holder);
        if h.as_ref().is_some_and(|cur| cur.txn == txn) {
            *h = None;
        }
    }

    pub fn holder(&self) -> Option<Holder> {
        lock(&self.holder).clone()
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        self.cfg.state.join(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One line per class and verb in the interval, by a clock that nobody can set, then one again with the count.
    #[test]
    fn a_repeated_read_is_one_audit_line_per_interval() {
        // `Ctx::open` sets the process-wide room.
        let _one = room::ONE.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("bhc-observe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let ctx = Ctx::open(Config::under(&root, Path::new("/nonexistent"))).unwrap();
        let call = || {
            ctx.audit_observe(
                "owner status",
                "status -> ok",
                bold_proto::json::obj(vec![]),
            )
        };
        assert!(call() && !call() && !call());
        let ago = Duration::from_millis(OBSERVE_AUDIT_EVERY_MS);
        lock(&ctx.observed).get_mut("owner status").unwrap().0 = Instant::now().checked_sub(ago);
        assert!(call() && !call());
        let text = std::fs::read_to_string(root.join("state/audit.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("\"coalesced\":2"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The read-only system tools and the console device: the only paths outside the root that `Config::under` gives.
    const SYSTEM: [&str; 10] = [
        "/dev/console",
        "/usr/bin/curl",
        "/usr/bin/tar",
        "/usr/bin/ditto",
        "/usr/bin/codesign",
        "/usr/bin/plutil",
        "/usr/bin/sw_vers",
        "/usr/sbin/sysctl",
        "/bin/ps",
        "/bin/sh",
    ];

    /// Every string with a `/` in the config that is not under `root` and not in `SYSTEM`. It reads the `Debug` text,
    /// so a field added later is checked too.
    fn outside(cfg: &Config, root: &Path) -> Vec<String> {
        let text = format!("{cfg:?}");
        text.split('"')
            .skip(1)
            .step_by(2)
            .filter(|v| v.contains('/'))
            .filter(|v| !Path::new(v).starts_with(root) && !SYSTEM.contains(v))
            .map(String::from)
            .collect()
    }

    /// A test's config never names a path of a BoldOS installed on the same Mac, and production's paths (the root `/`)
    /// stay what they are.
    #[test]
    fn under_gives_no_path_outside_its_root() {
        let root = Path::new("/r/t");
        let mut c = Config::under(root, Path::new("/r/t/modules"));
        assert_eq!(outside(&c, root), Vec::<String>::new());
        // Negative controls: a live path in a path field and in a list are both found.
        c.staging = PathBuf::from("/var/boldos/staging");
        c.registry_roots = vec![PathBuf::from("/opt/x")];
        assert_eq!(outside(&c, root), ["/opt/x", "/var/boldos/staging"]);

        let p = Config::under(Path::new("/"), Path::new(bold_proto::paths::MODULES));
        for (got, want) in [
            (&p.svc_home, "/var/boldos"),
            (&p.svc_root, "/var/boldos"),
            (&p.sup_exe, "/Library/BoldOS/bin/bold-sup"),
            (&p.root_data, "/var/boldos-root"),
            (&p.apps_data, "/var/boldos-apps"),
            (&p.boldos_root, "/Library/BoldOS"),
            (&p.staging, "/var/boldos/staging"),
        ] {
            assert_eq!(got, Path::new(want));
        }
    }
}
