//! The daemon loop and the one-shot `plan`: sample the kernel into a `Sys` and a `Table`, decide, act or log.
//!
//! Allocation: `World::new`, `Table::new` (twice) and `Log::new` allocate once at start. A poll then works in those
//! buffers: `kern.proc.all` into the preallocated record buffer, `PROC_PIDPATHINFO` into a fixed path buffer,
//! log lines in a fixed line buffer. What allocates after start: a rules reload (only when the file's mtime
//! changes), an old-reaper file read (only when its mtime changes), and the `BOLD_TEST_LIFEBOAT_*` file reads
//! (tests only). The soak test (`tests/lifeboat.rs`) checks that the footprint stays flat over many polls. Each
//! poll also stats `<state>/swap.reserve` and, below 2 GB free, unlinks it (`crate::reserve`): std builds the C
//! path for both on the stack, so neither allocates.

use crate::buf::Buf;
use crate::decide::{self, Decision, Engine, Level, LrBase, LrPick, Sys, Why};
use crate::demote;
use crate::escalate::{Escalations, Pending};
use crate::hints::{self, Policy, Reload};
use crate::kill::{self, KillOutcome, List};
use crate::kills;
use crate::load::{load_rules, owner_for_rules, Loaded, RulesState, Stamps};
use crate::log::{
    tier_mode, Log, Repeat, StatusIn, Victim, TIER_LAST_RESORT, TIER_LAST_RESORT_GROUP,
};
use crate::recent::RecentVictim;
use crate::reserve;
use crate::rules::{LastResort, Mode, Rules};
use crate::say::{
    avail_why, ladder_why, log_acts, lr_gap_why, lr_grower_why, lr_why, policy_why, reason_for,
    rule_of, victim_of, MAX_ACTS,
};
use crate::stall::{Phase, Stall};
use crate::table::{derive, read_footprints, Clock, Proc, Table};
use crate::world::{tests_allowed, Every, TestEnv, World};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Heartbeat line every 10 minutes.
const HEARTBEAT_MS: u64 = 600_000;

/// The kill set for a victim: a policy target with `"unit": "group"` that leads its group gets the group and its
/// descendants (`kill::group_plan`; `/bin/` shells inside only when a pid line named it), everything else the
/// process and its descendants (`kill::plan`).
fn plan_for(
    t: &Table,
    i: usize,
    why: Why,
    pol: Option<&Policy>,
    own_pgid: i32,
) -> Option<kill::Plan> {
    let p = t.get(i)?;
    if why == Why::Policy {
        if let Some(pol) = pol {
            let unit = p
                .pid_line(pol)
                .map(|l| l.unit)
                .or_else(|| p.tier(pol).map(|k| k.unit))
                .unwrap_or(hints::Unit::Process);
            if unit == hints::Unit::Group && p.pid == p.pgid {
                return kill::group_plan(t, i, own_pgid, p.shell_unit);
            }
            if p.shell_unit {
                // A shell is reached only as its group's leader (above): never as a process.
                return None;
            }
        }
    }
    kill::plan(t, i, own_pgid)
}

/// The saved demotion ledger (`demote::FILE`), read once at start. Every saved entry becomes a `setpriority(..., 0)`
/// call by root, so the file must be the lifeboat's own: opened with `O_NOFOLLOW` (a link is refused), `fstat` on the
/// open descriptor: a regular file with one link, owned by `euid`, no group or world write bit, at most 1 MiB.
/// Ok(None): no file. Err: a refusal, for one `refuse` line (nothing is restored).
fn read_ledger(p: &Path, euid: u32) -> Result<Option<String>, String> {
    crate::ownfile::read_own(p, euid, "the saved demotion ledger", "not restored")
}

/// The demotion ledger is reconciled at each window, and on every poll while the mode is dry run and it still holds
/// an entry: a reload to dry run (the owner's disarm, the uninstall script, a refused rules file) lifts every
/// demotion in the poll that reads it, and status.json says `"demoted":0` right after (2026-12-14, review round 2).
/// Before, the lift waited for the next window, up to `runaway_window_s` (30 s) later, longer than the uninstall
/// script's 25 s wait. A failed lift (`demote::Hold::LiftOwed`) is tried again on each such poll.
fn reconcile_due(window: bool, mode: Mode, ledger_empty: bool) -> bool {
    window || (mode == Mode::DryRun && !ledger_empty)
}

fn mono_ms(origin: std::time::Instant) -> u64 {
    u64::try_from(origin.elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// The daemon's options.
#[derive(Clone, Debug)]
pub struct Opts {
    pub rules: PathBuf,
    pub state: PathBuf,
    /// Stop after this many polls (tests).
    pub polls: Option<u64>,
}

/// The daemon. Returns the exit code (only when `polls` runs out).
pub fn daemon(o: &Opts) -> i32 {
    // Once, first: this binary's code and this thread's stack, with the frame that holds all the loop's state.
    let locked = bold_sys::memlock::lock_self(daemon as *const () as usize);
    let mut d = Daemon::start(o, locked);
    loop {
        d.poll();
        if d.last_poll() {
            d.log.flush(std::time::Duration::from_secs(10));
            return 0;
        }
        d.wait();
    }
}

/// The swap reserve (`crate::reserve`): its path is built once; a poll only stats and, at most once, unlinks it.
struct Reserve {
    path: PathBuf,
    /// Wall ms of the last release (0: none since the start).
    released_ts: u64,
    /// A failed delete was logged: not again until the file was seen again.
    failed: bool,
}

impl Reserve {
    /// Delete the reserve when free space is low, and say what status.json calls it now. Before any kill, and in dry
    /// run too: deleting our own file is not a kill (docs/parts/lifeboat.md).
    fn step(
        &mut self,
        sys: &mut Sys,
        euid: u32,
        mode: Mode,
        now: u64,
        log: &mut Log,
        reason: &mut Buf<1024>,
    ) -> &'static str {
        let here = reserve::present(&self.path, euid);
        let mut gone_now = false;
        if here {
            self.failed = false;
        }
        if reserve::should_release(sys.free_mb, here) {
            let mb = std::fs::symlink_metadata(&self.path).map_or(0, |m| m.len() >> 20);
            reason.clear();
            match std::fs::remove_file(&self.path) {
                Ok(()) => {
                    gone_now = true;
                    self.released_ts = crate::log::wall_ms();
                    let _ = write!(
                        reason,
                        "deleted the swap reserve ({mb} MB): free {} MB is below {} MB",
                        sys.free_mb,
                        reserve::RELEASE_BELOW_MB
                    );
                    log.event("reserve", mode, now, None, Some(sys), reason.as_str());
                }
                Err(e) if !self.failed => {
                    self.failed = true;
                    let _ = write!(
                        reason,
                        "could not delete the swap reserve: errno {}",
                        e.raw_os_error().unwrap_or(0)
                    );
                    log.event("reserve", mode, now, None, Some(sys), reason.as_str());
                }
                Err(_) => {}
            }
        }
        // Only until helperd has made it again; status.json keeps the time of the release.
        sys.reserve_released = self.released_ts > 0 && (gone_now || !here);
        if here && !gone_now {
            "present"
        } else if self.released_ts > 0 {
            "released"
        } else {
            "absent"
        }
    }
}

/// The test overrides, when they are set and this daemon may honour them under these rules (`tests_allowed`).
fn test_env<'a>(env: &'a TestEnv, euid: u32, exe: &[u8], r: &Rules) -> Option<&'a TestEnv> {
    (env.any() && tests_allowed(euid, exe, r)).then_some(env)
}

/// The loop's state. A poll is one method per `stall::Phase`, in that order; only `poll` laps the clock.
struct Daemon<'a> {
    o: &'a Opts,
    origin: std::time::Instant,
    euid: u32,
    self_exe: Vec<u8>,
    env: TestEnv,
    /// The words of the line being made.
    reason: Buf<1024>,
    /// Before `log`: its drop stops the maintenance thread, which writes through the log's writer thread.
    maint: crate::maint::Handle,
    maint_ended_logged: bool,
    log: Log,
    ld: Loaded,
    /// The owner's policy file (`crate::hints`).
    policy: hints::State,
    /// The host hint (`crate::host`): one lstat per poll, a read only when the file changed.
    host: crate::host::State,
    hv_detected: bool,
    guest: bool,
    world: World,
    vm_missing: bool,
    reserve: Reserve,
    /// This poll's table and the last one's.
    cur: Table,
    prev: Table,
    /// The process list could not be read whole.
    blind: bool,
    prev_ms: u64,
    /// The guests (`crate::guests`): the host side of the guest lifeboat. `guests.json` is read only while a VM runs.
    guest_state: crate::guests::State,
    guest_src: crate::guests::Source,
    guests_path: PathBuf,
    sensors: crate::sensors::Sensors,
    engine: Engine,
    watching: bool,
    last_runaway: (i32, u64),
    last_would: Repeat,
    /// The old reaper's file is read at the end of each poll, not between a decision and its signal.
    reaper_acting: bool,
    esc: Escalations,
    /// The demotions (`crate::demote`), and what an earlier daemon had saved: lifted at the first poll.
    ledger: demote::Ledger,
    saved: Vec<demote::Entry>,
    led_buf: Box<Buf<{ demote::LEDGER_BYTES }>>,
    acts: Vec<demote::Act>,
    swarm: demote::Swarm,
    /// The swarm rule's host trigger at the last window: "hot", "busy" or "calm". None before the first window, and
    /// when the swarm rule is off. status.json `swarm_trigger`; helperd's guest link reads it for `host_level`.
    swarm_word: Option<&'static str>,
    last_lr_would: Repeat,
    /// The last `skip` line for the last-resort cap (one per cap window).
    last_lr_cap_skip: Option<u64>,
    /// The "what slowed the Mac" log (`crate::overload`).
    overload: crate::overload::Recorder,
    last_heartbeat: u64,
    polls: u64,
    stall: Stall,
}

impl<'a> Daemon<'a> {
    /// Load everything, make every buffer, and write the start lines.
    /// Not inlined: its own copy of the state would sit in `daemon`'s frame for good, and `lock_self` locks only
    /// `memlock::ABOVE_BYTES` of the frames above it.
    #[inline(never)]
    fn start(o: &'a Opts, locked: bold_sys::memlock::Locked) -> Daemon<'a> {
        let origin = std::time::Instant::now();
        let mut log = Log::new(&o.state);
        // From here the poll thread does no file I/O for the log (crate::writer); a failed spawn stays inline.
        let writer = log.start_writer();
        let (ld, refused) = load_rules(&o.rules, None);
        let euid = bold_sys::euid();
        let mut world = World::new();
        world.set_protect(&ld.rules, &ld.roles);
        let self_exe = world.path_of(world.self_pid).to_vec();
        let env = TestEnv::from_env();
        let mut reason: Buf<1024> = Buf::default();
        let _ = write!(
            reason,
            "rules {}: {}; test overrides {}",
            o.rules.display(),
            ld.state.text(),
            if test_env(&env, euid, &self_exe, &ld.rules).is_some() {
                "on"
            } else {
                "off"
            }
        );
        log.note("start", ld.rules.mode, mono_ms(origin), reason.as_str());
        if let Some(why) = refused {
            log.note("refuse", ld.rules.mode, mono_ms(origin), &why);
        }
        if let Some(note) = &ld.roles_note {
            log.note("rules", ld.rules.mode, mono_ms(origin), note);
        }
        if let Err(e) = writer {
            reason.clear();
            let _ = write!(
                reason,
                "could not start the writer thread (errno {}): the log and status.json are written inline",
                e.raw_os_error().unwrap_or(0)
            );
            log.note("writer", ld.rules.mode, mono_ms(origin), reason.as_str());
        }
        // A guest VM (`docs/parts/lifeboat.md`, "Guest mode and the host hint"): what the kernel says, once; the rules'
        // `guest` key may force it either way and is read at each poll.
        let hv_detected = bold_sys::sysctl_int("kern.hv_vmm_present").is_some_and(|v| v != 0);
        let guest = ld.rules.guest.resolve(hv_detected);
        log.mlock = Some(locked);
        let why = crate::mlock::reason_of(&locked, guest);
        log.note("mlock", ld.rules.mode, mono_ms(origin), why.as_str());
        reason.clear();
        let _ = write!(
            reason,
            "guest mode {}: rules say {}, kern.hv_vmm_present says {}",
            if guest { "on" } else { "off" },
            ld.rules.guest.name(),
            if hv_detected { "yes" } else { "no" }
        );
        log.note("guest", ld.rules.mode, mono_ms(origin), reason.as_str());
        // Maintenance restarts (crate::maint): their own thread; this loop only publishes a few numbers to it.
        let started = crate::maint::start(
            log.line_sink(),
            &o.state,
            origin,
            euid,
            &ld,
            env.only_tree_of.is_some(),
        );
        let maint = started.handle;
        if let Some(note) = started.note {
            log.note("maint", ld.rules.mode, mono_ms(origin), &note);
        }
        let saved = match read_ledger(&o.state.join(demote::FILE), euid) {
            Ok(text) => text.map_or_else(Vec::new, |t| demote::parse_saved(&t)),
            Err(why) => {
                log.note("refuse", ld.rules.mode, mono_ms(origin), &why);
                Vec::new()
            }
        };
        // The kill record (crate::kills) of an earlier lifeboat: its recent kills stay in the file.
        match crate::ownfile::read_own(
            &o.state.join(kills::FILE),
            euid,
            "the kill record",
            "not reloaded",
        ) {
            Ok(Some(text)) => {
                log.load_kills(&text);
            }
            Ok(None) => {}
            Err(why) => log.note("refuse", ld.rules.mode, mono_ms(origin), &why),
        }
        let reaper_acting = world.old_reaper_acting(&ld.rules);
        Daemon {
            o,
            origin,
            euid,
            self_exe,
            env,
            reason,
            maint,
            maint_ended_logged: false,
            policy: hints::State::default(),
            host: crate::host::State::default(),
            hv_detected,
            guest,
            vm_missing: false,
            reserve: Reserve {
                path: o.state.join(reserve::FILE),
                released_ts: 0,
                failed: false,
            },
            cur: Table::with_capacity(world.cap),
            prev: Table::with_capacity(world.cap),
            blind: false,
            prev_ms: 0,
            guest_state: crate::guests::State::default(),
            guest_src: crate::guests::Source::default(),
            guests_path: o.state.join(bold_lifeboat_contract::guests::FILE),
            sensors: crate::sensors::Sensors::new(world.cap),
            engine: Engine::default(),
            watching: false,
            last_runaway: (0, 0),
            last_would: Repeat::default(),
            reaper_acting,
            esc: Escalations::new(),
            ledger: demote::Ledger::default(),
            saved,
            led_buf: Box::default(),
            acts: Vec::with_capacity(MAX_ACTS),
            swarm: demote::Swarm::default(),
            swarm_word: None,
            last_lr_would: Repeat::default(),
            last_lr_cap_skip: None,
            overload: crate::overload::Recorder::new(world.cap),
            last_heartbeat: 0,
            polls: 0,
            stall: Stall::default(),
            log,
            ld,
            world,
        }
    }

    fn now(&self) -> u64 {
        mono_ms(self.origin)
    }

    fn lap(&mut self, p: Phase) {
        self.stall.lap(p, mono_ms(self.origin));
    }

    /// `--polls` ran out (tests).
    fn last_poll(&self) -> bool {
        self.o.polls.is_some_and(|max| self.polls >= max)
    }

    fn poll(&mut self) {
        let now = self.now();
        if let Some(rep) = self.stall.begin(now) {
            let free = bold_sys::sysctl_int_c(c"vm.page_free_count");
            let wanted = bold_sys::sysctl_int_c(c"vm.page_free_wanted");
            rep.write(&mut self.reason, free, wanted);
            self.log
                .note("stall", self.ld.rules.mode, now, self.reason.as_str());
        }
        if self.esc.busy() {
            self.esc
                .tick(&mut self.world.os(), &mut self.log, &mut self.engine, now);
        }
        self.lap(Phase::Escalate);
        self.reload(now);
        self.lap(Phase::Rules);
        let mut sys = self.sample(now);
        self.lap(Phase::Sample);
        let reserve = self.reserve.step(
            &mut sys,
            self.euid,
            self.ld.rules.mode,
            now,
            &mut self.log,
            &mut self.reason,
        );
        self.lap(Phase::Reserve);
        let window = self.read_table(now, &sys);
        self.lap(Phase::Table);
        let step = self.measure(now, window, &mut sys);
        self.lap(Phase::Sensors);
        let r = &self.ld.rules;
        let d = self
            .engine
            .evaluate(now, &sys, &mut self.cur, r, self.policy.policy.as_ref());
        let lr_trigger = self.engine.last_resort_step(now, &sys, &r.thresholds);
        // The maintenance thread sees this poll's emergency before any signal of it; the publish after the
        // last-resort tier below adds a kill that this poll started.
        self.publish(now, &sys, lr_trigger);
        self.lap(Phase::Decide);
        self.say_changes(now, &sys, &d);
        let signalled = d
            .victim
            .is_some_and(|(i, why)| self.act_on(now, &sys, i, why));
        self.demotions(now, &step);
        self.lap(Phase::Signal);
        // Not on a poll where the uid-scoped rules signalled: that kill may be enough; the next poll looks again.
        if lr_trigger && !signalled {
            self.last_resort(now, &sys, reserve);
        }
        self.lap(Phase::LastResort);
        self.publish(now, &sys, lr_trigger);
        self.finish(now, &sys, reserve, lr_trigger);
        self.lap(Phase::Status);
    }

    /// Wait for the next poll; a pending SIGKILL wakes it (`Escalations::sleep_until`).
    fn wait(&mut self) {
        let origin = self.origin;
        let mono = || mono_ms(origin);
        let th = &self.ld.rules.thresholds;
        let wait = if self.watching {
            th.watch_poll_ms
        } else {
            th.poll_ms
        };
        self.stall
            .end(mono(), wait, self.log.take_io_us(), self.world.disk_stat_ms);
        let until = mono().saturating_add(wait);
        self.esc.sleep_until(
            until,
            &mono,
            &mut self.world.os(),
            &mut self.log,
            &mut self.engine,
        );
    }

    /// The maintenance thread's view (`crate::maint`): stores only, no wait.
    fn publish(&mut self, now: u64, sys: &Sys, lr_trigger: bool) {
        self.maint.publish(
            &crate::maint::Gate {
                level: self.engine.level,
                kernel_level: sys.kernel_level,
                lr_trigger,
                kill_in_flight: self.esc.busy(),
                avail_pct: sys.avail_pct,
                free_mb: sys.free_mb,
                writer: self.log.threaded(),
                stale: false,
            },
            now,
        );
    }

    /// Read again what changed on disk: the rules and the uid files, the owner's policy, the host hint.
    fn reload(&mut self, now: u64) {
        let changed = Stamps::now(&self.o.rules) != self.ld.stamps;
        // The same stamps after the read: a file that could not be read still cannot. It was said once.
        if let Some((next, refused)) = changed
            .then(|| load_rules(&self.o.rules, Some(&self.ld)))
            .filter(|(next, _)| next.stamps != self.ld.stamps)
        {
            match refused {
                None => self.log.note("rules", next.rules.mode, now, "reloaded"),
                Some(why) => self.log.note("refuse", next.rules.mode, now, &why),
            }
            if let Some(note) = &next.roles_note {
                self.log.note("rules", next.rules.mode, now, note);
            }
            if next.rules.mode == Mode::DryRun {
                self.esc.disarm(&mut self.log, now);
            } else if self.ld.rules.mode == Mode::DryRun {
                // Dry run's holds, kill wishes and `banded` marks were simulated: an armed kill needs a demotion the
                // armed ledger made (crate::demote::on_arm). `cur` is the table the next poll carries from.
                demote::on_arm(&mut self.cur);
            }
            self.ld = next;
            self.world.set_protect(&self.ld.rules, &self.ld.roles);
            self.maint.set_rules(&self.ld);
        }
        // The owner's policy (crate::hints): re-read when the rules' `hints` or the file's stamp changed.
        match self.policy.refresh(self.ld.rules.hints.as_ref()) {
            Reload::Same => {}
            Reload::Loaded(sum) => {
                self.reason.clear();
                let _ = write!(self.reason, "policy loaded: {sum}");
                self.log
                    .note("hints", self.ld.rules.mode, now, self.reason.as_str());
            }
            Reload::Off(why) if self.ld.rules.hints.is_some() => {
                self.log.note("hints", self.ld.rules.mode, now, &why);
            }
            Reload::Off(_) => {}
            Reload::Refused(why) => self.log.note("refuse", self.ld.rules.mode, now, &why),
        }
        // The host hint (crate::host): read when the rules' `host` or the file changed. A hint that is gone, stale or
        // refused is no hint; the lifeboat acts as it did before.
        let wall_s = crate::log::wall_ms() / 1000;
        match self
            .host
            .poll(self.ld.rules.host.as_ref(), self.euid, wall_s)
        {
            crate::host::Event::Quiet => {}
            crate::host::Event::Read(sum) => {
                self.reason.clear();
                let _ = write!(self.reason, "host hint read: {sum}");
                self.log
                    .note("host", self.ld.rules.mode, now, self.reason.as_str());
            }
            crate::host::Event::Stale(sum) => {
                self.reason.clear();
                let _ = write!(
                    self.reason,
                    "host hint stale (older than {} s): {sum}; read as no hint",
                    bold_proto::guestlink::STALE_SECS
                );
                self.log
                    .note("host", self.ld.rules.mode, now, self.reason.as_str());
            }
            crate::host::Event::Gone(why) | crate::host::Event::Refused(why) => {
                self.log.note("host", self.ld.rules.mode, now, &why);
            }
        }
        self.engine.host = self.host.effects(wall_s);
    }

    /// The guest mode, then this poll's memory and disk signals.
    fn sample(&mut self, now: u64) -> Sys {
        let r = &self.ld.rules;
        let now_guest = r.guest.resolve(self.hv_detected);
        if now_guest != self.guest {
            self.guest = now_guest;
            self.reason.clear();
            let _ = write!(
                self.reason,
                "guest mode {}: rules say {}, kern.hv_vmm_present says {}",
                if self.guest { "on" } else { "off" },
                r.guest.name(),
                if self.hv_detected { "yes" } else { "no" }
            );
            self.log.note("guest", r.mode, now, self.reason.as_str());
        }
        self.sensors.guest = self.guest;
        let test = test_env(&self.env, self.euid, &self.self_exe, r);
        let sys = self.world.sample_sys(now, r, test);
        if sys.vm_avail_pct.is_none() != self.vm_missing {
            // Logged once each way: without the page counts the level alone decides (never 100).
            self.vm_missing = sys.vm_avail_pct.is_none();
            let why = if self.vm_missing {
                "the page-count sysctls cannot be read: available is kern.memorystatus_level alone"
            } else {
                "the page-count sysctls are read again: available is the lower of the level and the page count"
            };
            self.log.note("vm-avail", r.mode, now, why);
        }
        sys
    }

    /// Read the process table; the last poll's becomes `prev`. Returns whether a growth window closes on this poll.
    fn read_table(&mut self, now: u64, sys: &Sys) -> bool {
        let r = &self.ld.rules;
        let pol = self.policy.policy.as_ref();
        std::mem::swap(&mut self.cur, &mut self.prev);
        let window = self.engine.window_due(now, &r.thresholds);
        // The swarm rule reads every process's CPU, only at a window, only with the rule on and a policy loaded.
        let cpu = window && r.cpu_swarm.on && (pol.is_some() || self.guest_state.any());
        // The last-resort order reads every process's footprint (`crate::growth`), only while memory is short.
        let open = r.last_resort != LastResort::Off && decide::runaway_gate(sys, &r.thresholds);
        let reading = self.engine.reading_due(now, open);
        let every = Every {
            cpu,
            fp: reading.is_some(),
        };
        let sees = self.world.fill_table(
            &mut self.cur,
            r,
            &self.ld.roles,
            pol,
            self.env.only_tree_of,
            every,
        );
        read_footprints(&mut self.cur, &self.prev, reading);
        if sees == self.blind {
            // A change either way is logged at once, not at the next heartbeat (2026-12-12 review).
            self.blind = !sees;
            self.reason.clear();
            if self.blind {
                let _ = write!(
                    self.reason,
                    "the process list could not be read whole ({} rows read, capacity {}): kills use only the rows read",
                    self.cur.procs.len(),
                    self.cur.capacity()
                );
            } else {
                let _ = write!(
                    self.reason,
                    "the process list is read whole again ({} rows)",
                    self.cur.procs.len()
                );
            }
            self.log.note("blind", r.mode, now, self.reason.as_str());
        }
        window
    }

    /// What the table shows over time: the growth and CPU windows, the demotion rules, the guests, the kernel tables.
    /// The sensors may kill (the last-resort tier) and may set `sys.swap_headroom` false.
    fn measure(&mut self, now: u64, window: bool, sys: &mut Sys) -> demote::StepIn {
        let r = &self.ld.rules;
        let pol = self.policy.policy.as_ref();
        let clock = Clock {
            now_ms: now,
            prev_ms: self.prev_ms,
            window,
            window_need: Engine::window_need(&r.thresholds),
            hz: self.world.hz,
            write_min: r.thresholds.disk_min_write_mb_s.saturating_mul(1 << 20),
        };
        derive(&mut self.cur, &self.prev, &clock);
        // The demotion rules (crate::demote): their windows are the growth windows (`runaway_window_s`).
        let window_ms = window
            .then_some(self.engine.last_window_len_ms)
            .filter(|ms| *ms > 0);
        let step = demote::StepIn {
            window_ms,
            hz: self.world.hz,
            now_us: crate::log::wall_ms().saturating_mul(1000),
            free_mb: sys.free_mb,
            loaded: sys.load1 >= f64::from(sys.ncpu.max(1)),
            thermal_heavy: self.engine.thermal_heavy,
            host_busy: self.engine.host.busy,
            host_overloaded: self.engine.host.overloaded,
        };
        // The guests: read `guests.json` when it changed (only while a VM runs), match the VM processes to their slots.
        match self.guest_src.poll(
            &self.guests_path,
            owner_for_rules(self.euid),
            self.cur.procs.iter().any(|p| p.guest),
        ) {
            crate::guests::Reload::Same => {}
            crate::guests::Reload::New(g, None) => self.guest_state.set_file(g),
            crate::guests::Reload::New(_, Some(why)) => {
                self.log.note("guests", r.mode, now, &why);
            }
        }
        self.guest_state
            .observe(&mut self.cur, crate::log::wall_ms() / 1000);
        if window_ms.is_some() {
            self.guest_state.window(&mut self.cur);
        }
        demote::step(&mut self.cur, &self.prev, &step, r, pol, &mut |pid| {
            bold_sys::task_info(pid).map_or(0, |t| t.running)
        });
        if let Some(ms) = window_ms {
            let w = demote::SwarmIn {
                window_ms: ms,
                hz: self.world.hz,
                ncpu: sys.ncpu,
                load1: sys.load1,
                all_cpu: self.world.all_cpu,
            };
            self.swarm.step(&mut self.cur, &w, r, pol);
            self.swarm_word = r.cpu_swarm.on.then(|| self.swarm.load.name());
            // The guest rule follows the swarm rule's host trigger (`swarm.step` just read it).
            let g = crate::guests::HoldIn {
                window_ms: ms,
                hz: self.world.hz,
                load: self.swarm.load,
            };
            self.guest_state.hold(&mut self.cur, &g, r);
        }
        if self.polls == 0 && !self.saved.is_empty() {
            // A saved ledger of an earlier daemon (crate::demote::restore): lift what is still ours.
            self.acts.clear();
            let (n, gone) = demote::restore(
                &mut self.ledger,
                &self.saved,
                &mut self.cur,
                step.now_us,
                &mut self.world.os(),
                &mut |_, a| {
                    if self.acts.len() < self.acts.capacity() {
                        self.acts.push(a);
                    }
                },
            );
            self.reason.clear();
            let _ = write!(
                self.reason,
                "{n} saved demotions, {gone} no longer the same process, {} lifted",
                self.acts.len()
            );
            self.log
                .note("demote-restore", r.mode, now, self.reason.as_str());
            log_acts(
                &mut self.log,
                &mut self.world,
                &self.acts,
                &self.cur,
                r,
                &self.swarm,
                &self.guest_state,
                now,
                "demote-restore",
            );
            self.saved.clear();
        }
        self.prev_ms = now;
        // Kernel tables and other limits (crate::sensors): may set sys.swap_headroom false, may kill (the tier).
        self.sensors.poll(crate::sensors::Ctx {
            now,
            sys: &mut *sys,
            table: &self.cur,
            rules: r,
            engine: &mut self.engine,
            log: &mut self.log,
            own_pgid: self.world.own_pgid,
            os: self.world.os(),
            euid: self.euid,
            only_tree_of: self.env.only_tree_of,
        });
        step
    }

    /// The lines for a change of level, of cadence, and for a new runaway tree.
    fn say_changes(&mut self, now: u64, sys: &Sys, d: &Decision) {
        let r = &self.ld.rules;
        if let Some(l) = d.transition {
            let ev = match l {
                Level::Normal => "clear",
                Level::Act => "act",
                Level::Critical => "critical",
            };
            self.reason.clear();
            let _ = write!(self.reason, "level {}, ", l.name());
            avail_why(&mut self.reason, sys);
            self.log
                .event(ev, r.mode, now, None, Some(sys), self.reason.as_str());
        }
        if d.watch != self.watching {
            self.watching = d.watch;
            if self.watching {
                self.log.event(
                    "watch",
                    r.mode,
                    now,
                    None,
                    Some(sys),
                    "polling at the watch cadence",
                );
            }
        }
        if let Some(p) = d.runaway.and_then(|i| self.cur.get(i)).copied() {
            if (p.pid, p.start_us) != self.last_runaway {
                self.last_runaway = (p.pid, p.start_us);
                reason_for(&mut self.reason, Why::Runaway, self.engine.level, sys, &p);
                let path = self.world.path_of(p.pid);
                let v = victim_of(&p, path, r.thresholds.runaway_window_s, Why::Runaway.name());
                self.log.event(
                    "runaway",
                    r.mode,
                    now,
                    Some(&v),
                    Some(sys),
                    self.reason.as_str(),
                );
            }
        }
    }

    /// The uid-scoped rules chose row `i`: say it (dry run), or signal it. Returns whether a signal went out.
    fn act_on(&mut self, now: u64, sys: &Sys, i: usize, why: Why) -> bool {
        let r = &self.ld.rules;
        let pol = self.policy.policy.as_ref();
        let Some(p) = self.cur.get(i).copied() else {
            return false;
        };
        let mode = r.mode;
        let mut signalled = false;
        reason_for(&mut self.reason, why, self.engine.level, sys, &p);
        policy_why(&mut self.reason, &p, pol);
        if why == Why::Policy && self.engine.host.shed && self.engine.level == Level::Normal {
            let _ = write!(
                self.reason,
                "; host hint: shed (the policy's act tiers count as at act; the guest level is normal)"
            );
        }
        ladder_why(
            &mut self.reason,
            why,
            &p,
            r,
            sys,
            self.engine.thermal_heavy,
            self.engine.host,
        );
        let mut rule_buf: Buf<96> = Buf::default();
        let rule = rule_of(&mut rule_buf, why, &p, pol);
        let window_s = r.thresholds.runaway_window_s;
        if mode == Mode::DryRun {
            if !self.last_would.again(p.pid, p.start_us, now) {
                let path = self.world.path_of(p.pid);
                let v = victim_of(&p, path, window_s, rule);
                self.log.event(
                    "would-kill",
                    mode,
                    now,
                    Some(&v),
                    Some(sys),
                    self.reason.as_str(),
                );
            }
        } else if self.reaper_acting {
            let path = self.world.path_of(p.pid);
            let v = victim_of(&p, path, window_s, rule);
            let _ = write!(
                self.reason,
                "; skipped: the old reaper is acting (its heartbeat is fresh)"
            );
            self.log
                .event("skip", mode, now, Some(&v), Some(sys), self.reason.as_str());
        } else if self.esc.holds(p.pid, p.start_us) {
            // Its kill still waits for SIGKILL or its outcome (crate::escalate): not again.
        } else if matches!(why, Why::CpuSpin | Why::IoHog | Why::DiskFill) {
            // The process alone, SIGKILL at once (like the owner's reaper); the line after the signal.
            // The path first: a process that is gone has none.
            let mut path_buf = [0u8; bold_sys::PATH_MAX];
            let n = bold_sys::exe_path_into(p.pid, &mut path_buf).unwrap_or(0);
            let k = kills::Kill::new(
                p.pid,
                p.start_us,
                p.pgid,
                crate::log::wall_ms(),
                9,
                self.engine.level.name(),
                why.name(),
                rule,
            );
            let out = self.log.kill_one(
                &mut self.world.os(),
                kills::Head::of(r, self.engine.level),
                k,
                p.uid,
                List::Hard,
                mode,
                now,
                &mut self.reason,
            );
            signalled = out == KillOutcome::Killed;
            if matches!(out, KillOutcome::Failed(_)) {
                // Only a failed one: while a victim of this tier exits, the last-resort tier must not take another.
                self.engine
                    .recent
                    .note_one((p.pid, p.start_us), out, why.name(), now);
            }
            let v = victim_of(&p, path_buf.get(..n).unwrap_or(&[]), window_s, rule);
            self.log.event(
                out.ev(),
                mode,
                mono_ms(self.origin),
                Some(&v),
                Some(sys),
                self.reason.as_str(),
            );
        } else if let Some(plan) = plan_for(&self.cur, i, why, pol, self.world.own_pgid) {
            let mut path_buf = [0u8; bold_sys::PATH_MAX];
            let n = bold_sys::exe_path_into(p.pid, &mut path_buf).unwrap_or(0);
            let path = path_buf.get(..n).unwrap_or(&[]);
            let v = victim_of(&p, path, window_s, rule);
            // STOP, TERM, CONT now, the lines after them; SIGKILL at the deadline, from a later tick.
            let pending = Pending::new(plan, &v, why, mode, sys, self.reason.as_str());
            let k = kills::Kill::new(
                p.pid,
                p.start_us,
                p.pgid,
                crate::log::wall_ms(),
                15,
                self.engine.level.name(),
                why.name(),
                rule,
            );
            self.log
                .record_kill(kills::Head::of(r, self.engine.level), k, mode, now);
            let out = self.esc.start(
                &mut self.world.os(),
                pending,
                &|| mono_ms(self.origin),
                &mut self.log,
            );
            signalled = !out.skipped;
            if out.skipped {
                // The identity check refused it before any signal: not a kill.
                self.log.forget_kill(p.pid, p.start_us);
            }
        }
        self.engine.note_kill(mono_ms(self.origin), why);
        signalled
    }

    /// The demotion ledger (`crate::demote`): at each window, demote what the rules hold and lift what they let go;
    /// every poll, lift a child born into the background whose demoted parent died. After the kills.
    fn demotions(&mut self, now: u64, step: &demote::StepIn) {
        let r = &self.ld.rules;
        if step.window_ms.is_some() || !self.ledger.is_empty() {
            self.acts.clear();
            let mut keep = |_: &Table, a: demote::Act| {
                if self.acts.len() < self.acts.capacity() {
                    self.acts.push(a);
                }
            };
            // Intent first: a demotion's entry is saved (a bounded wait) before its setpriority.
            let due = reconcile_due(step.window_ms.is_some(), r.mode, self.ledger.is_empty());
            self.ledger.poll(
                &mut self.cur,
                &self.prev,
                due,
                r.mode,
                !self.reaper_acting,
                step.now_us,
                &mut self.world.os(),
                &mut |led| {
                    led.write_json(&mut self.led_buf);
                    self.log.ledger_durable(self.led_buf.bytes())
                },
                &mut keep,
            );
            log_acts(
                &mut self.log,
                &mut self.world,
                &self.acts,
                &self.cur,
                r,
                &self.swarm,
                &self.guest_state,
                now,
                "lift",
            );
            if self.ledger.take_dirty() {
                self.ledger.write_json(&mut self.led_buf);
                if !self.log.ledger(self.led_buf.bytes()) {
                    self.ledger.mark_dirty(); // an inline write failed: again at the next window
                }
            }
        }
    }

    /// The last-resort tier (docs/history/lifeboat-design-and-experiments.md, "The last-resort tier"): any uid, after
    /// the uid-scoped rules. Called while its trigger holds.
    fn last_resort(&mut self, now: u64, sys: &Sys, reserve_name: &str) {
        let r = &self.ld.rules;
        if r.last_resort == LastResort::Off {
            return;
        }
        let lr_mode = tier_mode(r.last_resort);
        if !self.engine.last_resort_cap_ok(now)
            && self
                .last_lr_cap_skip
                .is_none_or(|t| now >= t.saturating_add(decide::LR_CAP_WINDOW_MS))
        {
            // The hard cap refuses: one line per cap window says so.
            self.last_lr_cap_skip = Some(now);
            self.reason.clear();
            let _ = write!(
                self.reason,
                "last-resort: not acting: the cap of {} kills per {} s is reached",
                decide::LR_MAX_PER_MIN,
                decide::LR_CAP_WINDOW_MS / 1000
            );
            lr_why(&mut self.reason, &self.engine);
            self.log
                .event("skip", lr_mode, now, None, Some(sys), self.reason.as_str());
        }
        if !self.engine.last_resort_ready_memory(now) {
            return;
        }
        self.world
            .fill_last_resort(&mut self.cur, self.env.only_tree_of, self.euid);
        // A recent victim of either tier (`recent::Recent`) may still be exiting, or no signal ends it: not again.
        self.engine.recent.exclude(&mut self.cur, now);
        let min = test_env(&self.env, self.euid, &self.self_exe, r)
            .and_then(|t| t.last_resort_min_mb)
            .map_or(decide::last_resort_min(sys.mem_bytes), |mb| {
                mb.saturating_mul(1 << 20)
            });
        // One process over the floor first; else the largest process group over it (the m6 holders were ~20
        // root processes of ~1 GB each in one group, each under the 1.6 GB floor).
        // While the role uids hold the floor together, theirs first (privilege review P6, 2026-12-14).
        let role = decide::role_hold(&self.cur, &self.ld.roles);
        let single = decide::last_resort_pick(&self.cur, min, &self.ld.roles);
        let group = if single.is_none() {
            decide::last_resort_group_pick(&mut self.cur, min, self.world.own_pgid)
        } else {
            None
        };
        let usual = single
            .map(|row| LrPick { row, group: None })
            .or(group.map(|g| LrPick {
                row: g.leader,
                group: Some(g),
            }));
        // While the role uids hold it but do not grow, a fast grower of another uid goes before them.
        let grower =
            decide::last_resort_grower(&mut self.cur, min, &self.ld.roles, self.world.own_pgid);
        let Some(LrPick { row, group }) = grower.or(usual) else {
            return;
        };
        let Some(p) = self.cur.get(row).copied() else {
            return;
        };
        // Not known yet who grows, and there is time: a role uid's process waits a little.
        if role >= min && crate::protect::is_role(p.uid, &self.ld.roles) {
            let grow = decide::roles_seen_growing(&self.cur, &self.ld.roles);
            match self.engine.wait_for_readings(now, sys, grow) {
                decide::Wait::No => {}
                decide::Wait::Goes => return,
                decide::Wait::Begins => {
                    self.reason.clear();
                    let _ = write!(
                        self.reason,
                        "last-resort: a process of the role uids waits at most {} s: too few readings to know who grows",
                        decide::LR_WAIT_MS / 1000
                    );
                    lr_why(&mut self.reason, &self.engine);
                    self.log
                        .event("skip", lr_mode, now, None, Some(sys), self.reason.as_str());
                    return;
                }
            }
        }
        self.reason.clear();
        match group {
            None => {
                let _ = write!(
                    self.reason,
                    "last-resort: any uid; kernel {}, swap used {} MB, VM volume free {} MB, swap headroom {}, \
                     reserve {}, footprint {} MB (floor {} MB)",
                    sys.kernel_level,
                    sys.swap_used >> 20,
                    sys.vm_free_mb,
                    sys.swap_headroom,
                    reserve_name,
                    p.lr_fp >> 20,
                    min >> 20
                );
            }
            Some(g) => {
                let _ = write!(
                    self.reason,
                    "last-resort-group: any uid; pgid {}, {} members, total {} MB (floor {} MB), largest \
                     member {} MB; kernel {}, swap used {} MB, VM volume free {} MB, swap headroom {}, \
                     reserve {}",
                    g.pgid,
                    g.members,
                    g.total >> 20,
                    min >> 20,
                    g.largest >> 20,
                    sys.kernel_level,
                    sys.swap_used >> 20,
                    sys.vm_free_mb,
                    sys.swap_headroom,
                    reserve_name
                );
            }
        }
        if group.is_none()
            && role >= min
            && crate::protect::is_role(p.uid, &self.ld.roles)
            && p.scoped
        {
            let _ = write!(
                self.reason,
                "; role uids first: they hold {} MB together",
                role >> 20
            );
        }
        if let Some(g) = grower {
            lr_grower_why(&mut self.reason, &self.cur, &g, role);
        }
        lr_why(&mut self.reason, &self.engine);
        lr_gap_why(&mut self.reason, &self.engine, sys, now);
        // A guest VM (`crate::guests`): its slot and app go in the line, and the order's two facts in the reason.
        let mut gtail: Buf<192> = Buf::default();
        if p.guest {
            self.guest_state.write_tail(&mut gtail, p.pid, p.start_us);
            let _ = write!(
                self.reason,
                "; a guest VM: footprint grew {}, priority critical {}",
                p.guest_grew, p.guest_crit
            );
        }
        let mut path_buf = [0u8; bold_sys::PATH_MAX];
        let n = bold_sys::exe_path_into(p.pid, &mut path_buf).unwrap_or(0);
        let v = Victim {
            pid: p.pid,
            start_us: p.start_us,
            uid: p.uid,
            path: path_buf.get(..n).unwrap_or(&[]),
            tree_fp: group.map_or(p.lr_fp, |g| g.total),
            growth_mb_min: group.map_or(p.reads, |_| p.group_reads).mb_min(),
            tier: if group.is_some() {
                TIER_LAST_RESORT_GROUP
            } else {
                TIER_LAST_RESORT
            },
            pgid: p.pgid,
            rule: if group.is_some() {
                TIER_LAST_RESORT_GROUP
            } else {
                TIER_LAST_RESORT
            },
        };
        let recent = RecentVictim {
            pid: p.pid,
            start_us: p.start_us,
            pgid: group.map(|g| g.pgid),
            by: "memory",
            at_ms: now,
            stuck: false,
        };
        let ev = if lr_mode == Mode::DryRun {
            // Dry run chooses what armed would: the keys pass over this victim too.
            self.engine.recent.note(recent);
            let ev = "would-kill";
            if !self.last_lr_would.again(p.pid, p.start_us, now) {
                self.log.event_with(
                    ev,
                    lr_mode,
                    now,
                    Some(&v),
                    Some(sys),
                    self.reason.as_str(),
                    gtail.bytes(),
                );
            }
            ev
        } else if let Some(g) = group {
            // The members were collected from this poll's table; the signals first, then one line.
            let ev = match kill::last_resort_group_plan(&self.cur, g.pgid, self.world.own_pgid) {
                Some(plan) => {
                    let k = kills::Kill::new(
                        p.pid,
                        p.start_us,
                        g.pgid,
                        crate::log::wall_ms(),
                        9,
                        self.engine.level.name(),
                        kills::WHY_LAST_RESORT,
                        TIER_LAST_RESORT_GROUP,
                    );
                    self.log
                        .record_kill(kills::Head::of(r, self.engine.level), k, lr_mode, now);
                    let out = kill::last_resort_group_kill(&mut self.world.os(), &plan);
                    match out.refused {
                        Some(why) => {
                            self.log.forget_kill(p.pid, p.start_us);
                            let _ = write!(self.reason, "; not signalled: {why}");
                            "skip"
                        }
                        None => {
                            // Not one member got it: as a failed SIGKILL to one process (`KillOutcome::Failed`).
                            let failed = out.killed == 0;
                            self.engine.recent.note(RecentVictim {
                                stuck: failed,
                                ..recent
                            });
                            let _ = write!(
                                self.reason,
                                "; SIGKILL sent to {} of {} members{}, {} failed, {} gone, {} changed",
                                out.killed,
                                plan.n,
                                if out.group_signal {
                                    ", and to the process group"
                                } else {
                                    ", pid by pid (the group had a member outside the list)"
                                },
                                out.failed,
                                out.gone,
                                out.mismatches
                            );
                            if failed {
                                self.log.forget_kill(p.pid, p.start_us);
                                "kill-failed"
                            } else {
                                "kill"
                            }
                        }
                    }
                }
                None => {
                    let _ = write!(
                        self.reason,
                        "; not signalled: the group could not be listed"
                    );
                    "skip"
                }
            };
            self.log.event_with(
                ev,
                lr_mode,
                mono_ms(self.origin),
                Some(&v),
                Some(sys),
                self.reason.as_str(),
                gtail.bytes(),
            );
            ev
        } else {
            // The kill record, the signal, then one line with the outcome.
            let k = kills::Kill::new(
                p.pid,
                p.start_us,
                p.pgid,
                crate::log::wall_ms(),
                9,
                self.engine.level.name(),
                kills::WHY_LAST_RESORT,
                TIER_LAST_RESORT,
            );
            let out = self.log.kill_one(
                &mut self.world.os(),
                kills::Head::of(r, self.engine.level),
                k,
                p.uid,
                List::LastResort,
                lr_mode,
                now,
                &mut self.reason,
            );
            self.engine
                .recent
                .note_one((p.pid, p.start_us), out, "memory", now);
            self.log.event_with(
                out.ev(),
                lr_mode,
                mono_ms(self.origin),
                Some(&v),
                Some(sys),
                self.reason.as_str(),
                gtail.bytes(),
            );
            out.ev()
        };
        if ev == "skip" {
            return; // A check refused it before any signal: no gap, and no turn of the cap.
        }
        let armed = (lr_mode == Mode::Armed).then(|| LrBase::of(sys, &r.thresholds));
        self.engine.note_last_resort(now, armed);
    }

    /// After every signal and demotion of the poll, so that none waits for it: the overload log, the old reaper's file,
    /// status.json, the heartbeat.
    fn finish(&mut self, now: u64, sys: &Sys, reserve_name: &str, lr_trigger: bool) {
        let r = &self.ld.rules;
        if !self.maint_ended_logged && self.maint.ended() {
            self.maint_ended_logged = true;
            self.log.note(
                "maint",
                r.mode,
                now,
                "the maintenance thread ended; no restart until the lifeboat starts again",
            );
        }
        // While the Mac is fine this is a few comparisons and one sysctl, with no write and no process read.
        let ov = crate::overload::Ctx {
            now,
            wall_ms: crate::log::wall_ms(),
            sys,
            compressed: bold_sys::sysctl_int_c(c"vm.compressor_bytes_used")
                .and_then(|v| u64::try_from(v).ok()),
            level: self.engine.level,
            hz: self.world.hz,
            roles: &self.ld.roles,
            owners: &r.uids,
        };
        if let Some(b) = self
            .overload
            .poll(&ov, &self.cur, &mut crate::overload::RealProbe)
        {
            self.log.overload(b);
        }
        self.reaper_acting = self.world.old_reaper_acting(r);
        self.polls = self.polls.saturating_add(1);
        if self.o.polls.is_some_and(|max| self.polls >= max) {
            // The last poll (tests): finish the pending kills first, so status.json counts their outcome.
            self.esc.drain(
                &|| mono_ms(self.origin),
                &mut self.world.os(),
                &mut self.log,
                &mut self.engine,
            );
        }
        self.log
            .kills_tick(kills::Head::of(r, self.engine.level), r.mode, now);
        self.log.stall = Some(self.stall.stats);
        let maint_text = self.maint.status_text();
        self.log.status(&StatusIn {
            mode: r.mode,
            level: self.engine.level.name(),
            mono_ms: now,
            sys: Some(sys),
            rules: self.ld.state.text(),
            rules_ok: self.ld.state == RulesState::Good,
            old_reaper_fresh: self.reaper_acting,
            polls: self.polls,
            blind: self.blind,
            procs: self.cur.procs.len(),
            capacity: self.cur.capacity(),
            ballast: sys.ballast.name(),
            reserve: reserve_name,
            reserve_released_ts: self.reserve.released_ts,
            last_resort: r.last_resort.name(),
            last_resort_trigger: lr_trigger,
            hints: &self.policy.text,
            hints_age_s: self.policy.age_s(crate::log::wall_ms() / 1000),
            demoted: self.ledger.len(),
            lift_pending: self.ledger.lift_pending(),
            rules_stamp: self.ld.stamps.rules,
            guest: self.guest,
            host: &self.host.text,
            host_age_s: self.host.age_s(crate::log::wall_ms() / 1000),
            swarm_trigger: self.swarm_word.filter(|_| r.cpu_swarm.on),
            maintenance: maint_text,
        });
        if now.saturating_sub(self.last_heartbeat) >= HEARTBEAT_MS {
            self.last_heartbeat = now;
            self.reason.clear();
            let _ = write!(self.reason, "level {}, ", self.engine.level.name());
            avail_why(&mut self.reason, sys);
            let _ = write!(self.reason, ", {} processes", self.cur.procs.len());
            if self.cur.full {
                let _ = write!(
                    self.reason,
                    ", the table is full: some processes were not read"
                );
            }
            self.log.event(
                "heartbeat",
                r.mode,
                now,
                None,
                Some(sys),
                self.reason.as_str(),
            );
        }
    }
}

/// `plan --json`: one evaluation from a fresh state, never a signal. The level is judged as if the current
/// sample had held for `act_samples` samples; growth is unknown in one sample, so the runaway and grower rules
/// cannot fire here (the JSON says so).
pub fn plan(rules_path: &Path) -> bold_proto::json::Value {
    use bold_proto::json::{arr, b, n, obj, s, Value};
    let (ld, _) = load_rules(rules_path, None);
    let r = &ld.rules;
    let mut world = World::new();
    let self_exe = world.path_of(world.self_pid).to_vec();
    let env = TestEnv::from_env();
    let test = test_env(&env, bold_sys::euid(), &self_exe, r);
    let sys = world.sample_sys(1, r, test);
    let mut hs = hints::State::default();
    hs.refresh(r.hints.as_ref());
    let pol = hs.policy.as_ref();
    let mut t = Table::with_capacity(world.cap);
    let sees = world.fill_table(
        &mut t,
        r,
        &ld.roles,
        pol,
        env.only_tree_of,
        Every::default(),
    );
    let c = Clock {
        now_ms: 1,
        prev_ms: 0,
        window: false,
        window_need: Engine::window_need(&r.thresholds),
        hz: world.hz,
        write_min: r.thresholds.disk_min_write_mb_s.saturating_mul(1 << 20),
    };
    derive(&mut t, &Table::new(), &c);
    let mut e = Engine::default();
    let wall_s = crate::log::wall_ms() / 1000;
    let mut host = crate::host::State::default();
    host.poll(r.host.as_ref(), bold_sys::euid(), wall_s);
    e.host = host.effects(wall_s);
    for _ in 1..r.thresholds.act_samples {
        e.level_step(&sys, &r.thresholds);
    }
    let d = e.evaluate(1, &sys, &mut t, r, pol);
    let proc_json = |w: &mut World, p: &Proc| {
        let path = String::from_utf8_lossy(w.path_of(p.pid)).into_owned();
        obj(vec![
            ("pid", n(p.pid)),
            ("start", n(p.start_us as f64)),
            ("uid", n(p.uid)),
            ("path", s(&path)),
            ("tree_footprint_mb", n((p.tree_fp >> 20) as f64)),
            ("disposable", b(p.disposable)),
        ])
    };
    let victim = d.victim.and_then(|(i, why)| {
        let p = *t.get(i)?;
        let pl = plan_for(&t, i, why, pol, world.own_pgid)?;
        let mut v = proc_json(&mut world, &p);
        let mut rb: Buf<1024> = Buf::default();
        reason_for(&mut rb, why, e.level, &sys, &p);
        policy_why(&mut rb, &p, pol);
        let mut rule_buf: Buf<96> = Buf::default();
        v.set("rule", s(rule_of(&mut rule_buf, why, &p, pol)));
        v.set("why", s(why.name()));
        v.set("reason", s(rb.as_str()));
        v.set(
            "members",
            arr(pl.members().iter().map(|m| n(m.0)).collect()),
        );
        v.set("process_group", pl.group.map_or(Value::Null, n));
        Some(v)
    });
    let mut top: Vec<Proc> = t.procs.iter().filter(|p| p.eligible()).copied().collect();
    top.sort_by_key(|p| std::cmp::Reverse(p.tree_fp));
    let top: Vec<Value> = top
        .iter()
        .take(5)
        .map(|p| proc_json(&mut world, p))
        .collect();
    obj(vec![
        ("v", n(1)),
        ("mode", s(r.mode.name())),
        ("rules", s(ld.state.text())),
        ("hints", s(&hs.text)),
        ("level", s(e.level.name())),
        ("assumed_sustained", b(true)),
        (
            "growth",
            s("unknown in one sample: the runaway and grower rules need the daemon's windows"),
        ),
        ("avail_pct", n(sys.avail_pct)),
        ("gate_avail_pct", n(sys.gate_avail_pct)),
        ("level_pct", sys.level_pct.map_or(Value::Null, n)),
        ("vm_avail_pct", sys.vm_avail_pct.map_or(Value::Null, n)),
        ("kernel_level", n(sys.kernel_level)),
        ("swap_headroom", b(sys.swap_headroom)),
        ("swap_used_mb", n((sys.swap_used >> 20) as f64)),
        ("thrash", b(sys.thrash)),
        ("free_mb", n(sys.free_mb as f64)),
        ("ballast", s(sys.ballast.name())),
        ("disk_rule", b(r.disk_rule)),
        ("last_resort", s(r.last_resort.name())),
        (
            "last_resort_trigger",
            b(decide::last_resort_trigger(&sys, &r.thresholds, false)),
        ),
        ("blind", b(!sees)),
        ("capacity", n(t.capacity() as f64)),
        ("old_reaper_acting", b(world.old_reaper_acting(r))),
        ("would_signal", b(false)),
        ("victim", victim.unwrap_or(Value::Null)),
        (
            "in_scope",
            n(t.procs.iter().filter(|p| p.scoped).count() as f64),
        ),
        (
            "eligible",
            n(t.procs.iter().filter(|p| p.eligible()).count() as f64),
        ),
        ("largest", arr(top)),
    ])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lifeboat-d-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Not a test: what `victim` starts. In a normal run it returns at once.
    #[test]
    fn a_victim_that_only_sleeps() {
        if std::env::var_os("LBTEST_UNIT_SLEEP").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(120));
        }
    }

    /// A child of this test (a copy of its program that sleeps), killed at the end.
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A child, and its row as the table has it.
    fn victim() -> (Child, Proc) {
        let c = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "daemon::tests::a_victim_that_only_sleeps"])
            .env("LBTEST_UNIT_SLEEP", "1")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = i32::try_from(c.id()).unwrap();
        let row = Proc {
            uid: bold_sys::euid(),
            start_us: bold_sys::start_time_us(pid).unwrap(),
            ..crate::table::tests::p(pid, 1, 1 << 20)
        };
        (Child(c), row)
    }

    /// The same pid with another start time: the check just before the signal refuses it.
    fn changed(p: Proc) -> Proc {
        Proc {
            start_us: p.start_us.saturating_add(1),
            ..p
        }
    }

    /// Options with an armed normal tier in a scratch folder; the last-resort tier only as a test sets it.
    fn armed(name: &str) -> Opts {
        let d = scratch(name);
        let o = Opts {
            rules: d.join("rules.json"),
            state: d.join("state"),
            polls: None,
        };
        put_mode(&o, "armed");
        o
    }

    fn put_mode(o: &Opts, mode: &str) {
        use std::os::unix::fs::PermissionsExt;
        let me = bold_sys::euid();
        let text = format!(
            r#"{{"v":1,"mode":"{mode}","uids":[{me}],"last_resort":"off","maintenance":null,"ballast":null}}"#
        );
        std::fs::write(&o.rules, text).unwrap();
        std::fs::set_permissions(&o.rules, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn daemon_of(o: &Opts) -> Daemon<'_> {
        let d = Daemon::start(o, bold_sys::memlock::Locked::default());
        assert_eq!(d.ld.state, RulesState::Good);
        d
    }

    /// The daemon's log lines so far.
    fn lines(d: &Daemon) -> Vec<bold_proto::json::Value> {
        assert!(d.log.flush(std::time::Duration::from_secs(10)));
        std::fs::read_to_string(d.o.state.join("lifeboat.jsonl"))
            .unwrap()
            .lines()
            .map(|l| bold_proto::json::parse(l).unwrap())
            .collect()
    }

    fn sys() -> Sys {
        Sys {
            avail_pct: 27,
            gate_avail_pct: 27,
            level_pct: Some(27),
            vm_avail_pct: Some(27),
            kernel_level: 1,
            swap_headroom: true,
            swap_used: 0,
            vm_free_mb: 50_000,
            reserve_released: false,
            thrash: false,
            swapin_delta: None,
            swapout_delta: None,
            free_mb: 50_000,
            ballast: decide::Ballast::None,
            load1: 1.0,
            ncpu: 8,
            mem_bytes: 16 << 30,
        }
    }

    #[test]
    fn the_saved_ledger_is_read_only_when_it_is_the_lifeboats_own_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("ledger");
        let f = d.join(demote::FILE);
        let me = bold_sys::euid();
        assert_eq!(read_ledger(&f, me), Ok(None), "no file: nothing to restore");
        std::fs::write(&f, "{}").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_ledger(&f, me), Ok(Some("{}".to_string())));
        // Another owner (a planted file), a group or world write bit, a link, a second hard link: refused.
        assert!(read_ledger(&f, me.wrapping_add(1)).is_err());
        for mode in [0o620, 0o602] {
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(read_ledger(&f, me).is_err(), "mode {mode:o}");
        }
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = d.join("link.json");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        assert!(read_ledger(&link, me).is_err(), "a symlink");
        let hard = d.join("hard.json");
        std::fs::hard_link(&f, &hard).unwrap();
        assert!(read_ledger(&f, me).is_err(), "two links");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dry_run_reconciles_on_every_poll_while_the_ledger_holds_something() {
        // A poll between windows after a reload to dry run, with demotions held: lift now.
        assert!(reconcile_due(false, Mode::DryRun, false));
        // Negative controls: armed between windows waits for the window; an empty ledger has nothing to lift; a
        // window always reconciles.
        assert!(!reconcile_due(false, Mode::Armed, false));
        assert!(!reconcile_due(false, Mode::DryRun, true));
        assert!(reconcile_due(true, Mode::Armed, true));
    }

    #[test]
    fn a_reserve_that_was_made_again_no_longer_counts_as_released() {
        let d = scratch("reserve-again");
        let path = d.join(reserve::FILE);
        let mut log = Log::new(&d.join("log"));
        let mut reason: Buf<1024> = Buf::default();
        let th = Rules::default().thresholds;
        let new = || Reserve {
            path: path.clone(),
            released_ts: 0,
            failed: false,
        };
        // Swap in use and growing, the kernel at warn. Returns status.json's word and whether the tier's trigger holds.
        let mut step = |r: &mut Reserve, free: u64| {
            let mut s = Sys {
                kernel_level: 2,
                swap_used: 6 << 30,
                vm_free_mb: free,
                free_mb: free,
                ..sys()
            };
            let word = r.step(
                &mut s,
                bold_sys::euid(),
                Mode::Armed,
                1,
                &mut log,
                &mut reason,
            );
            (word, decide::last_resort_trigger(&s, &th, true))
        };
        let mut r = new();
        std::fs::write(&path, "zeros").unwrap();
        assert_eq!(step(&mut r, 1_500), ("released", true));
        assert!(!path.exists());
        // While it is gone, 3500 MB is still no room.
        assert_eq!(step(&mut r, 3_500), ("released", true));
        // helperd makes it again: from here as in a lifeboat that never released it.
        std::fs::write(&path, "zeros").unwrap();
        assert_eq!(step(&mut r, 5_000), ("present", false));
        assert_eq!(step(&mut r, 3_500), ("present", false));
        assert_eq!(step(&mut new(), 3_500), ("present", false));
        assert!(r.released_ts > 0, "status.json still says when");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_last_resort_try_that_sent_nothing_takes_no_gap_and_no_turn() {
        let o = armed("lr-try");
        let mut d = daemon_of(&o);
        d.ld.rules.last_resort = LastResort::Armed;
        let (_c, p) = victim();
        // Only this child can be chosen: the table holds one row, and the tier is kept inside its tree.
        d.env.only_tree_of = Some(p.pid);
        d.env.last_resort_min_mb = Some(0);
        d.cur = crate::table::tests::table(&[changed(p)]);
        d.last_resort(1, &sys(), "absent");
        let last = |d: &Daemon| lines(d).last().unwrap().str_of("ev").unwrap();
        assert_eq!(last(&d), "skip");
        assert_eq!(d.engine.last_kill(), decide::LastKill::None);
        d.cur = crate::table::tests::table(&[p]);
        d.last_resort(2, &sys(), "absent");
        assert_eq!(last(&d), "kill");
        assert!(matches!(
            d.engine.last_kill(),
            decide::LastKill::Armed { at_ms: 2, .. }
        ));
        let _ = std::fs::remove_dir_all(o.rules.parent().unwrap());
    }

    #[test]
    fn the_last_resort_line_names_the_grower_and_says_who_goes_first() {
        let o = armed("lr-grower");
        let mut d = daemon_of(&o);
        d.ld.rules.last_resort = LastResort::DryRun;
        // The daemon reads the footprints itself, only while the gate is open.
        let short = Sys {
            kernel_level: 2,
            ..sys()
        };
        let me = d.world.self_pid;
        let known = |d: &Daemon| d.cur.get(d.cur.find(me).unwrap()).unwrap().reads.net().1;
        for (at, s) in [(6_000, &short), (12_000, &short), (14_000, &short)] {
            d.read_table(at, s);
        }
        assert_eq!(known(&d), 6_000);
        let calm = Sys {
            gate_avail_pct: 90,
            ..sys()
        };
        d.read_table(20_000, &calm);
        assert_eq!(known(&d), 6_000);
        // An idle role process, and a process of another uid that grew 800 MB per reading.
        d.ld.roles = vec![300];
        let ((_a, mut idle), (_b, mut hog)) = (victim(), victim());
        (idle.uid, hog.ppid) = (300, idle.pid);
        let fp = bold_sys::usage(idle.pid).unwrap().footprint;
        for k in 1..5 {
            idle.reads.read(fp, 6_000);
            hog.reads.read((k * 800) << 20, 6_000);
        }
        d.env.only_tree_of = Some(idle.pid);
        d.env.last_resort_min_mb = Some(0);
        d.cur = crate::table::tests::table(&[idle, hog]);
        d.last_resort(1, &short, "absent");
        let line = lines(&d).pop().unwrap();
        let why = line.str_of("reason").unwrap();
        assert_eq!(line.num_of("pid"), Some(f64::from(hog.pid)), "{why}");
        assert!(why.contains("before the role uids, which hold"), "{why}");
        assert!(why.contains("grew 2400 MB in 18 s"), "{why}");
        assert!(why.contains("; gap: "), "the words after it fit: {why}");
        let _ = std::fs::remove_dir_all(o.rules.parent().unwrap());
    }

    #[test]
    fn a_role_process_waits_for_the_readings_once_and_then_goes() {
        let o = armed("lr-wait");
        let mut d = daemon_of(&o);
        d.ld.rules.last_resort = LastResort::DryRun;
        d.ld.roles = vec![300];
        let ((_a, mut idle), (_b, mut hog)) = (victim(), victim());
        (idle.uid, hog.ppid) = (300, idle.pid);
        d.env.only_tree_of = Some(idle.pid);
        d.env.last_resort_min_mb = Some(0);
        d.cur = crate::table::tests::table(&[idle, hog]);
        d.engine.lr_cause = Some(decide::LastResortCause::TimeToFull);
        d.engine.lr_ttf_ms = Some(112_000);
        let s = Sys {
            vm_free_mb: 7_741,
            ..sys()
        };
        for at in [1_000, 3_000, 20_900] {
            d.last_resort(at, &s, "absent");
        }
        let held = lines(&d);
        let last = held.last().unwrap();
        assert_eq!(last.str_of("ev").as_deref(), Some("skip"));
        let why = last.str_of("reason").unwrap();
        assert!(why.contains("waits at most 20 s"), "{why}");
        d.last_resort(21_000, &s, "absent");
        let all = lines(&d);
        assert_eq!(all.len(), held.len() + 1, "one line per wait");
        let pid = all.last().unwrap().num_of("pid");
        assert_eq!(pid, Some(f64::from(idle.pid)));
        // A role process that is seen to grow goes at once, also when a new wait could begin.
        idle.reads.read(100 << 20, 6_000);
        idle.reads.read(140 << 20, 6_000);
        d.cur = crate::table::tests::table(&[idle, hog]);
        d.last_resort(400_000, &s, "absent");
        let last = lines(&d).pop().unwrap();
        assert_eq!(last.num_of("pid"), Some(f64::from(idle.pid)));
        let _ = std::fs::remove_dir_all(o.rules.parent().unwrap());
    }

    #[test]
    fn a_reload_to_dry_run_drops_a_sigkill_that_still_waits() {
        let o = armed("disarm");
        let mut d = daemon_of(&o);
        let (_c, p) = victim();
        d.cur = crate::table::tests::table(&[p]);
        d.act_on(1, &sys(), 0, Why::Runaway);
        assert!(d.esc.busy(), "SIGTERM went out, SIGKILL waits");
        d.reload(2);
        assert!(d.esc.busy(), "the rules did not change");
        put_mode(&o, "dry-run");
        d.reload(3);
        assert_eq!(d.ld.rules.mode, Mode::DryRun);
        assert!(!d.esc.busy(), "no SIGKILL waits in dry run");
        let last = lines(&d).pop().unwrap();
        assert_eq!(last.str_of("ev").as_deref(), Some("skip"));
        assert_eq!(last.str_of("mode").as_deref(), Some("dry-run"));
        assert!(last.str_of("reason").unwrap().contains("no SIGKILL sent"));
        let _ = std::fs::remove_dir_all(o.rules.parent().unwrap());
    }

    #[test]
    fn only_a_kill_that_was_sent_makes_the_last_resort_tier_wait_a_poll() {
        let o = armed("signalled");
        let mut d = daemon_of(&o);
        // `CpuSpin`: one process, SIGKILL at once. `Runaway`: the tree, SIGTERM first.
        for why in [Why::CpuSpin, Why::Runaway] {
            let (_c, p) = victim();
            d.cur = crate::table::tests::table(&[changed(p)]);
            assert!(!d.act_on(1, &sys(), 0, why), "{why:?}: nothing was sent");
            d.cur = crate::table::tests::table(&[p]);
            assert!(d.act_on(2, &sys(), 0, why), "{why:?}: sent");
        }
        let _ = std::fs::remove_dir_all(o.rules.parent().unwrap());
    }
}
