//! One row's demotion state and the numbers the demotion rules, the guest rule and the process table share. A leaf: the
//! rules that change it are in `demote` and `guests`.

use crate::buf::Buf;
use crate::hints::CpuClass;
use crate::rules::{CpuSwarm, SpinMode};

/// A held rule lifts after this many calm windows in a row (the lift's hysteresis).
pub const CALM_WINDOWS: u8 = 2;
/// Windows "in between" (not hot, not calm) that end a streak without lifting.
const MAX_MISS: u8 = 3;

/// The clock of a rule that acts after hot windows in a row: the CPU ladder and the I/O rule for a process, the swarm rule
/// and the guest rule for the host. The rule says what each window was, by one call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Streak {
    /// Hot windows in a row, and their summed length.
    hot: u32,
    spun_ms: u64,
    /// Windows in between since the last hot one.
    miss: u8,
    /// Calm windows in a row.
    calm: u8,
}

impl Streak {
    pub fn hot(&mut self, ms: u64) {
        self.hot = self.hot.saturating_add(1);
        self.spun_ms = self.spun_ms.saturating_add(ms);
        (self.miss, self.calm) = (0, 0);
    }

    /// Not hot, not calm: `MAX_MISS` of them end the streak.
    pub fn between(&mut self) {
        self.calm = 0;
        self.miss = self.miss.saturating_add(1);
        if self.miss >= MAX_MISS {
            self.restart();
        }
    }

    /// The calm windows again from zero; the streak stands still.
    pub fn stand(&mut self) {
        self.calm = 0;
    }

    /// A calm window. True at the `CALM_WINDOWS`th in a row: the hold lifts. The caller ends the streak.
    pub fn calm(&mut self) -> bool {
        self.calm = self.calm.saturating_add(1);
        let lift = self.calm >= CALM_WINDOWS;
        if lift {
            self.calm = 0;
        }
        lift
    }

    /// The streak again from zero.
    pub fn restart(&mut self) {
        (self.hot, self.spun_ms, self.miss) = (0, 0, 0);
    }

    /// At least `windows` hot windows, of `ms` together.
    pub fn due(&self, windows: u32, ms: u64) -> bool {
        self.hot >= windows && self.spun_ms >= ms
    }

    pub fn spun_ms(&self) -> u64 {
        self.spun_ms
    }
}

/// The kinds of hold (bits). A process is demoted while any bit is held and lifted when none is.
pub const K_CPU: u8 = 1;
pub const K_IO: u8 = 2;
pub const K_FILL: u8 = 4;
pub const K_SWARM: u8 = 8;
/// A whole guest VM held in the background band while the host is overloaded (`crate::guests`).
pub const K_GUEST: u8 = 16;

/// The rule name of one kind (the log's `rule` and `kinds`).
pub fn kind_name(k: u8) -> &'static str {
    match k {
        K_CPU => "cpu-stuck",
        K_IO => "io-hog",
        K_FILL => "disk-fill",
        K_GUEST => "guest-overload",
        _ => "cpu-swarm",
    }
}

/// The first kind in `kinds` (its name is the line's `rule`).
pub fn first_kind(kinds: u8) -> u8 {
    [K_CPU, K_IO, K_FILL, K_SWARM, K_GUEST]
        .into_iter()
        .find(|k| kinds & k != 0)
        .unwrap_or(K_SWARM)
}

/// `kinds` as `cpu-stuck,io-hog,...` into `b`.
pub fn write_kinds<const N: usize>(b: &mut Buf<N>, kinds: u8) {
    let mut first = true;
    for k in [K_CPU, K_IO, K_FILL, K_SWARM, K_GUEST] {
        if kinds & k != 0 {
            if !first {
                b.push(b",");
            }
            b.push(kind_name(k).as_bytes());
            first = false;
        }
    }
}

/// The demotion rules' state of one row, carried from the previous table for the same (pid, start).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ladder {
    /// Own read + written, own written, own footprint and the unit CPU (`Proc::unit_cpu`) at the last window.
    pub win_io: u64,
    pub win_written: u64,
    pub win_fp: u64,
    pub win_unit_cpu: u64,
    /// The CPU ladder: its clock, held.
    pub cpu: Streak,
    pub cpu_on: bool,
    /// The I/O-rate rule: bytes per second over the last window, its clock, held.
    pub io_rate: u64,
    pub io: Streak,
    pub io_on: bool,
    /// The disk-fill stage: bytes written in the current streak of windows at the rate, calm windows while held,
    /// held.
    pub fill_bytes: u64,
    pub fill_rate: u64,
    pub fill_calm: u8,
    pub fill_on: bool,
    /// The swarm rule: the unit CPU over the last window (thousandths of a core), hot windows in a row, held
    /// (its unit is held).
    pub unit_milli: u64,
    pub unit_hot: u8,
    pub swarm_on: bool,
    /// The guest rule (`crate::guests::State::hold`): a whole guest VM held in the band. Only `on_arm` and the guest
    /// rule itself clear it: the per-process rules never see a guest row (not eligible).
    pub guest_on: bool,
    /// The kinds whose rule wants it killed now (`K_CPU`, `K_IO`, `K_FILL`).
    pub kill: u8,
    /// A demotion was refused (protected now, unreadable, the call failed): not tried again for the same (pid, start)
    /// until a lift of the lifeboat's own touches it. A process found already in the background is NOT marked: it is
    /// checked again each window (it may leave App Nap), and one born into the band under a ledger entry is recorded.
    pub hands_off: bool,
    /// Kinds already logged as `would-demote` (dry run), and `LOGGED_FULL`.
    pub logged: u8,
    /// Runnable threads at this window (read by the daemon only for a row the CPU ladder holds).
    pub running: u32,
    /// The demotion really took effect: at the last `Ledger::reconcile` the ledger held this process (the lifeboat
    /// moved it into the background, or adopted it there). A CPU or I/O kill needs it in addition to the rule's hold
    /// (`cpu_on`, `io_on`), so a failed, refused or postponed demotion never leads to a kill (2026-12-14 review). A
    /// process in the band by someone else's hand is not in the ledger and so is not killed by these rules. In dry
    /// run: a rule wanted it held (the demotion it would have made).
    pub banded: bool,
    /// The rule each clock was measured under (2026-12-14, review round 4, Astra #1): the CPU ladder's mode, `pct`,
    /// `min_age_s` and the row's tier class; the I/O rule's `mb_s` and the class; the disk-fill `min_write_mb_s`.
    /// When a reload changes one, `rebase` starts that clock (and drops its kill wish) again, so a kill needs the
    /// new rule's full time measured under the new rule. The holds stay: a demotion made under the old rule is
    /// kept, and its own lift rules end it. None: not measured yet (a new row) or not covered by the rules.
    pub cpu_basis: Option<(SpinMode, u32, u64, Option<CpuClass>)>,
    pub io_basis: Option<(u64, Option<CpuClass>)>,
    pub fill_basis: Option<u64>,
}

impl Ladder {
    /// The kinds the rules want held now.
    pub fn desired(&self) -> u8 {
        let mut k = 0;
        if self.cpu_on {
            k |= K_CPU;
        }
        if self.io_on {
            k |= K_IO;
        }
        if self.fill_on {
            k |= K_FILL;
        }
        if self.swarm_on {
            k |= K_SWARM;
        }
        if self.guest_on {
            k |= K_GUEST;
        }
        k
    }

    pub(crate) fn clear_holds(&mut self) {
        self.clear_ladders();
        self.swarm_on = false;
    }

    /// Every hold but the swarm rule's (which `Swarm::step` owns), and every kill wish.
    pub(crate) fn clear_ladders(&mut self) {
        (self.cpu_on, self.io_on, self.fill_on, self.kill) = (false, false, false, 0);
    }
}

/// `used` ticks over `ms`, in thousandths of a core.
pub(crate) fn milli_of(used: u64, hz: u64, ms: u64) -> u64 {
    used.saturating_mul(1_000_000)
        .checked_div(hz.saturating_mul(ms).max(1))
        .unwrap_or(0)
}

/// The swarm rule's host trigger, one word per window. The guest rule (`crate::guests::State::hold`) follows it too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostLoad {
    #[default]
    Calm,
    /// The load is at half the hot line or more (the lift's hysteresis).
    Busy,
    /// The 1-minute load is at `load_per_core` per core or more, and the host's busy share at `busy_pct` or more.
    Hot,
}

impl HostLoad {
    /// `busy_pct` None: not known, so not hot. Pure.
    pub fn of(load1: f64, busy_pct: Option<u32>, ncpu: u32, c: &CpuSwarm) -> HostLoad {
        let ncpu = f64::from(ncpu.max(1));
        let trig = f64::from(c.load_per_core).max(1.0) * ncpu;
        if load1 >= trig && busy_pct.is_some_and(|b| b >= c.busy_pct) {
            HostLoad::Hot
        } else if load1 >= (trig / 2.0).min(ncpu) {
            HostLoad::Busy
        } else {
            HostLoad::Calm
        }
    }

    /// The word in status.json `swarm_trigger`.
    pub fn name(self) -> &'static str {
        match self {
            HostLoad::Calm => "calm",
            HostLoad::Busy => "busy",
            HostLoad::Hot => "hot",
        }
    }
}
