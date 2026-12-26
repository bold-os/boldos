//! The recent victims of both kill tiers: who was signalled a moment ago, so that no tier chooses the same process
//! again while it exits, and a process that no signal ends does not take the turn of the next one. The engine holds
//! the list; `sensors.rs` (the table keys), `escalate.rs` and the daemon write it.

use crate::kill::KillOutcome;
use crate::table::Table;

/// A victim stays in `Recent` this long: a process sent SIGKILL can still be exiting, with its rows and counts in the
/// next polls' readings. The same 10 s as a table key's own gap (`sensors::TABLE_GAP_MS`).
pub const RECENT_MS: u64 = 10_000;
/// A victim that a signal did not end stays in `Recent` this long: its SIGKILL failed, or it was still there after it.
pub const STUCK_MS: u64 = 60_000;
/// Entries in `Recent`. The entries of the last 10 s are few: each table key acts at most once per its 10 s gap (4),
/// the memory tier at most once per poll at its 2 s short gap (5 in 10 s), and the uid-scoped rules at most once per
/// 5 s, so about 11. The ring overwrites the oldest, so past 32 only an entry of a stuck victim could be dropped before
/// its end (the victim may then be chosen again; the kill path still checks its start time and uid).
pub const RECENT_LEN: usize = 32;

/// A victim signalled (or, in dry run, chosen) recently: a process, or for a group kill its pgid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentVictim {
    pub pid: i32,
    pub start_us: u64,
    /// The process group killed as a whole (procs, or the memory tier's group kill); None: one process.
    pub pgid: Option<i32>,
    /// Who chose it: a key's name, or "memory".
    pub by: &'static str,
    pub at_ms: u64,
    /// A signal did not end it: passed over for `STUCK_MS` by both tiers. Else for `RECENT_MS`, not by the uid-scoped
    /// rules.
    pub stuck: bool,
}

impl RecentVictim {
    fn live(&self, now: u64) -> bool {
        now < self
            .at_ms
            .saturating_add(if self.stuck { STUCK_MS } else { RECENT_MS })
    }

    /// The same process (pid and start time), or a member of a group killed as a whole.
    fn is(&self, pid: i32, start_us: u64, pgid: i32) -> bool {
        (self.pid == pid && self.start_us == start_us) || self.pgid == Some(pgid)
    }

    /// Why this holder is passed over (the skip line's list of refused holders).
    pub fn why(&self) -> &'static str {
        if self.stuck {
            "a SIGKILL in the last 60 s failed or did not end it"
        } else {
            "signalled or chosen in the last 10 s by a last-resort key or the memory tier, may still be exiting"
        }
    }
}

/// The recent victims (a ring of `RECENT_LEN`), across polls and across both tiers. The engine holds it. Pure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recent {
    v: [Option<RecentVictim>; RECENT_LEN],
    at: usize,
}

impl Default for Recent {
    fn default() -> Recent {
        Recent {
            v: [None; RECENT_LEN],
            at: 0,
        }
    }
}

impl Recent {
    /// Keep `r` (over the oldest entry).
    pub fn note(&mut self, r: RecentVictim) {
        if let Some(s) = self.v.get_mut(self.at) {
            *s = Some(r);
        }
        self.at = self
            .at
            .saturating_add(1)
            .checked_rem(RECENT_LEN)
            .unwrap_or(0);
    }

    /// One process was sent SIGKILL at `now` with outcome `out`. No signal sent: nothing kept.
    pub fn note_one(
        &mut self,
        (pid, start_us): (i32, u64),
        out: KillOutcome,
        by: &'static str,
        now: u64,
    ) {
        let stuck = match out {
            KillOutcome::Killed => false,
            KillOutcome::Failed(_) => true,
            KillOutcome::Mismatch | KillOutcome::Spared => return,
        };
        self.note(RecentVictim {
            pid,
            start_us,
            pgid: None,
            by,
            at_ms: now,
            stuck,
        });
    }

    /// The live entry at `now` that covers the process (`pid`, `start_us`) in group `pgid` (`RecentVictim::is`).
    pub fn covers(&self, pid: i32, start_us: u64, pgid: i32, now: u64) -> Option<RecentVictim> {
        self.v
            .iter()
            .flatten()
            .find(|r| r.live(now) && r.is(pid, start_us, pgid))
            .copied()
    }

    /// Did a signal in the last `STUCK_MS` not end this process? The uid-scoped rules read only this: a victim that is
    /// still exiting is not a reason for them to take another one.
    pub fn stuck(&self, pid: i32, start_us: u64, pgid: i32, now: u64) -> bool {
        self.v
            .iter()
            .flatten()
            .any(|r| r.stuck && r.live(now) && r.is(pid, start_us, pgid))
    }

    /// The live entry for a group killed as a whole with this pgid.
    pub fn group(&self, pgid: i32, now: u64) -> Option<RecentVictim> {
        self.v
            .iter()
            .flatten()
            .find(|r| r.live(now) && r.pgid == Some(pgid))
            .copied()
    }

    /// The memory tier's candidates: a row `covers` matches is not one (`lr_ok` false; a group holding one is ruled
    /// out too, as for any row it may not choose).
    pub fn exclude(&self, t: &mut Table, now: u64) {
        for p in &mut t.procs {
            if self.covers(p.pid, p.start_us, p.pgid, now).is_some() {
                p.lr_ok = false;
            }
        }
    }
}
