//! The host side of the guest lifeboat (`docs/plans/2026-12-18-guest-lifeboat.md`, section 3; `docs/parts/lifeboat.md`,
//! "Guests"). A guest is one macOS VM as the host sees it: a process whose executable path is exactly the
//! Virtualization.framework XPC service (`VZ_EXE`), one process per VM. The host cannot see inside it.
//!
//! - Finding guests: `fill_table` marks a row `Proc::guest` when its short name starts with `VZ_COMM` (cheap, no path
//!   read for other rows) and its path is exactly `VZ_EXE`.
//! - Matching to a slot (`assign`, no new FFI): `guests.json` (`bold_lifeboat_contract::guests`, written by helperd)
//!   names the busy slots with the holder's pid and start time. With one guest process and one live holder they
//!   match. Otherwise each guest process goes to the live holder that started closest before it. A guest process with
//!   no holder is an outside VM: no app, priority normal, no report. The holder and its priority do not age: they come
//!   from the last good list for as long as that holder is alive. The 60 s limit is for the report.
//! - Marks for the last-resort order (`Proc::guest_crit`, `Proc::guest_grew`, read by `decide::last_resort_pick`).
//!
//! - Demoting a whole guest (`State::hold`): when the swarm rule's host-overload trigger holds (`ladder::HostLoad`)
//!   for the swarm rule's time, a guest that is still hot, has no fresh report, or is the busiest unit goes into the
//!   background band with `set_background`, through the demotion ledger (`ladder::K_GUEST`). It lifts after
//!   `CALM_WINDOWS` calm windows. This is the one place the OS-path wall has a door: `demotable` allows the exact
//!   guest path, for a demotion only (never a kill of the normal tier), and the ledger acts only in armed mode.
//!
//! A report in `guests.json` never moves a host action onto another process or guest. It can only delay or soften
//! what the host does to its own guest. No report is "no information", never "do not act".
//!
//! Allocation: `Source::poll` parses the file only when its stamp changed, and only while a guest process exists.
//! `State` itself is fixed-size arrays; a poll allocates nothing.

use crate::buf::Buf;
use crate::ladder::{milli_of, HostLoad, Streak, CALM_WINDOWS};
use crate::rules::{CpuSwarm, Matcher, Rules};
use crate::table::Table;
use bold_lifeboat_contract::guests::{self as file, Guests};
use bold_lifeboat_contract::strict::{stamp_of, Refused, Stamp};
use bold_proto::guestlink::{stale, Priority};
use std::path::Path;

/// The one executable path that makes a process a guest.
pub const VZ_EXE: &[u8] = b"/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine";
/// The first 16 bytes of the guest's short name (`p_comm` is 16 bytes: "com.apple.Virtualization..." is cut).
pub const VZ_COMM: &[u8] = b"com.apple.Virtua";
/// At most this many guest processes are tracked (Apple's limit is two macOS guests; the rest is a margin).
pub const MAX_UNITS: usize = 8;
/// Footprints kept, one per window: growth is read over this many windows.
pub const HISTORY: usize = 3;
/// A guest's footprint grew when the newest window is this much above the oldest kept one.
pub const GROW_BYTES: u64 = 256 << 20;
/// A holder that started this long after the guest process still counts as before it (start times are rounded).
pub const START_SLACK_US: u64 = 1_000_000;

pub fn is_vz_comm(comm: &[u8]) -> bool {
    comm.starts_with(VZ_COMM)
}

pub fn is_vz_exe(path: &[u8]) -> bool {
    path == VZ_EXE
}

/// May the demotion rules demote this process as a guest? Only the exact guest path, not pid 0 or 1, not uid 0, not
/// the lifeboat itself, and not named by the rules' `protect` list. This lifts the OS-path wall (`protect::hard`) for
/// that one path and for a demotion only: the normal tier's kills still stop at the wall. Pure.
pub fn demotable(pid: i32, uid: u32, self_pid: i32, path: &[u8], protect: &[Matcher]) -> bool {
    pid > 1
        && uid != 0
        && pid != self_pid
        && is_vz_exe(path)
        && !protect.iter().any(|m| m.hit(path))
}

/// Match guest processes to slot holders. `vz`: the guest processes' start times, oldest first. `holders`: (the
/// entry's index in `guests.json`, the holder's start in microseconds), live holders only. `out[k]` is the entry that
/// guest process `k` belongs to, or None (an outside VM). One guest process and one holder match. Otherwise each
/// guest process, oldest first, takes the unused holder that started closest before it (`START_SLACK_US`). Pure.
pub fn assign(vz: &[u64], holders: &[(usize, u64)], out: &mut [Option<usize>]) {
    for o in out.iter_mut() {
        *o = None;
    }
    if let ([_], [(gi, _)]) = (vz, holders) {
        if let Some(o) = out.first_mut() {
            *o = Some(*gi);
        }
        return;
    }
    let mut used = [false; MAX_UNITS];
    for (k, start) in vz.iter().enumerate() {
        let limit = start.saturating_add(START_SLACK_US);
        let mut best: Option<usize> = None;
        for (h, (_, hs)) in holders.iter().enumerate().take(MAX_UNITS) {
            if used.get(h).copied().unwrap_or(true) || *hs > limit {
                continue;
            }
            if best.is_none_or(|b| holders.get(b).is_some_and(|(_, bs)| hs > bs)) {
                best = Some(h);
            }
        }
        if let Some(h) = best {
            if let Some(u) = used.get_mut(h) {
                *u = true;
            }
            if let (Some(o), Some((gi, _))) = (out.get_mut(k), holders.get(h)) {
                *o = Some(*gi);
            }
        }
    }
}

/// One guest process the lifeboat tracks, carried between polls by (pid, start).
#[derive(Clone, Copy, Debug, Default)]
pub struct Unit {
    pub pid: i32,
    pub start_us: u64,
    /// The `guests.json` entry it belongs to; None: an outside VM, or no file.
    pub holder: Option<usize>,
    /// The entry's priority is `critical`.
    pub critical: bool,
    /// The entry's fresh report: `still_hot`. None: no report (missing, stale, or no entry).
    pub still_hot: Option<bool>,
    /// Held in the background band by the guest rule, and its calm windows while held.
    pub held: bool,
    calm: u8,
    /// Own CPU ticks at the last window (None: not seen yet) and the CPU over the last window in thousandths of a core.
    last_cpu: Option<u64>,
    pub milli: u64,
    /// Footprints at the last windows, newest last, and how many are filled.
    fp: [u64; HISTORY],
    nfp: usize,
}

impl Unit {
    /// Did the footprint grow over the kept windows? Without two windows of history it is not known: not grown (a
    /// missing reading never moves a decision toward a kill).
    pub fn grew(&self) -> bool {
        if self.nfp < 2 {
            return false;
        }
        let newest = self
            .fp
            .get(self.nfp.saturating_sub(1))
            .copied()
            .unwrap_or(0);
        let oldest = self.fp.first().copied().unwrap_or(0);
        newest > oldest.saturating_add(GROW_BYTES)
    }

    fn push_fp(&mut self, fp: u64) {
        if self.nfp < HISTORY {
            if let Some(s) = self.fp.get_mut(self.nfp) {
                *s = fp;
                self.nfp = self.nfp.saturating_add(1);
            }
        } else {
            self.fp.rotate_left(1);
            if let Some(s) = self.fp.last_mut() {
                *s = fp;
            }
        }
    }
}

/// The guests between polls: the parsed `guests.json` and one `Unit` for each guest process.
#[derive(Default)]
pub struct State {
    list: Option<Guests>,
    units: [Unit; MAX_UNITS],
    n: usize,
    /// The host trigger's clock. Not the swarm rule's own (`demote::Swarm`): that one stands still without a policy,
    /// which this rule does not need, and while the rule is off.
    host: Streak,
}

/// What `State::hold` needs (one growth window).
#[derive(Clone, Copy, Debug)]
pub struct HoldIn {
    pub window_ms: u64,
    pub hz: u64,
    /// The host trigger over the window (`demote::Swarm::load`).
    pub load: HostLoad,
}

/// Should the guest rule demote `u` now, with the host overloaded? `line`: the swarm rule's unit line in
/// thousandths of a core. `other_max`: the largest unit CPU of any other row or guest. A guest under a quarter of the
/// line is left alone. Above it: demote when it reports still hot, or has no fresh report (no information is not
/// "do not act"), or is the busiest unit at the line. A fresh report that says calm softens it to the last case. Pure.
pub fn wants(u: &Unit, line: u64, other_max: u64) -> bool {
    if u.milli < line / 4 {
        return false;
    }
    match u.still_hot {
        Some(false) => u.milli >= line && u.milli >= other_max,
        Some(true) | None => true,
    }
}

impl State {
    /// Replace the last good list (None: no file, so no slot is busy).
    pub fn set_file(&mut self, g: Option<Guests>) {
        self.list = g;
    }

    pub fn units(&self) -> &[Unit] {
        self.units.get(..self.n).unwrap_or(&[])
    }

    /// Is a guest process in the table now (after `observe`)?
    pub fn any(&self) -> bool {
        self.n > 0
    }

    pub fn unit_of(&self, pid: i32, start_us: u64) -> Option<&Unit> {
        self.units()
            .iter()
            .find(|u| u.pid == pid && u.start_us == start_us)
    }

    /// The (slot, app) a guest process belongs to. `Some((None, None))`: a guest with no slot (an outside VM). None:
    /// not a guest the state knows.
    pub fn label(&self, pid: i32, start_us: u64) -> Option<(Option<&str>, Option<&str>)> {
        let u = self.unit_of(pid, start_us)?;
        let g = u
            .holder
            .and_then(|i| self.list.as_ref().and_then(|l| l.guests.get(i)));
        Some((g.map(|g| g.slot.as_str()), g.and_then(|g| g.app.as_deref())))
    }

    /// `,"guest":{"slot":"vm-2","app":"mes"}` (`null` for a guest with no slot) for a log line's tail. Names are plain
    /// (`guests::parse` allows `[A-Za-z0-9._-]` only), so no escaping is needed.
    pub fn write_tail<const N: usize>(&self, b: &mut Buf<N>, pid: i32, start_us: u64) {
        let Some((slot, app)) = self.label(pid, start_us) else {
            return;
        };
        b.push(b",\"guest\":{\"slot\":");
        for (k, v) in [slot, app].into_iter().enumerate() {
            if k == 1 {
                b.push(b",\"app\":");
            }
            match v {
                Some(s) => {
                    b.push(b"\"");
                    b.push(s.as_bytes());
                    b.push(b"\"");
                }
                None => {
                    b.push(b"null");
                }
            }
        }
        b.push(b"}");
    }

    /// Once each poll, after the table is filled: find the guest rows, match them to the live holders and mark the
    /// rows (`Proc::guest_crit`, `Proc::guest_grew`). `now_s`: the wall clock in seconds (staleness). The list's age
    /// counts only for the report: helperd can be silent in the emergency that a critical guest is protected in, and the
    /// holder is checked alive here.
    pub fn observe(&mut self, t: &mut Table, now_s: u64) {
        let mut rows: [(u64, i32, usize); MAX_UNITS] = [(0, 0, 0); MAX_UNITS];
        let mut nrows = 0usize;
        for (i, p) in t.procs.iter().enumerate() {
            if p.guest && p.stat != 5 && p.pid > 1 {
                if let Some(r) = rows.get_mut(nrows) {
                    *r = (p.start_us, p.pid, i);
                    nrows = nrows.saturating_add(1);
                }
            }
        }
        rows.get_mut(..nrows).unwrap_or(&mut []).sort_unstable();
        let mut holders: [(usize, u64); MAX_UNITS] = [(0, 0); MAX_UNITS];
        let mut nh = 0usize;
        if let Some(l) = &self.list {
            for (gi, g) in l.guests.iter().enumerate() {
                let alive = i32::try_from(g.holder_pid)
                    .ok()
                    .and_then(|pid| t.find(pid))
                    .and_then(|i| t.get(i))
                    .is_some_and(|p| p.start_us == g.holder_start && p.stat != 5);
                if alive {
                    if let Some(h) = holders.get_mut(nh) {
                        *h = (gi, g.holder_start);
                        nh = nh.saturating_add(1);
                    }
                }
            }
        }
        let mut starts = [0u64; MAX_UNITS];
        for (s, r) in starts.iter_mut().zip(rows.iter().take(nrows)) {
            *s = r.0;
        }
        let mut out = [None; MAX_UNITS];
        assign(
            starts.get(..nrows).unwrap_or(&[]),
            holders.get(..nh).unwrap_or(&[]),
            &mut out,
        );
        let old = self.units;
        let nold = self.n;
        self.n = 0;
        for (k, (start_us, pid, row)) in rows.iter().take(nrows).copied().enumerate() {
            let mut u = old
                .get(..nold)
                .unwrap_or(&[])
                .iter()
                .find(|o| o.pid == pid && o.start_us == start_us)
                .copied()
                .unwrap_or(Unit {
                    pid,
                    start_us,
                    ..Unit::default()
                });
            u.holder = out.get(k).copied().flatten();
            let (g, list_ts) = match (&self.list, u.holder) {
                (Some(l), Some(i)) => (l.guests.get(i), l.ts),
                _ => (None, 0),
            };
            u.critical = g.is_some_and(|g| g.priority == Priority::Critical);
            u.still_hot = g
                .and_then(|g| g.report)
                .filter(|r| !stale(r.ts, now_s) && !stale(list_ts, now_s))
                .map(|r| r.still_hot);
            if let Some(p) = t.procs.get_mut(row) {
                p.guest_crit = u.critical;
                p.guest_grew = u.grew();
            }
            if let Some(slot) = self.units.get_mut(self.n) {
                *slot = u;
                self.n = self.n.saturating_add(1);
            }
        }
    }

    /// Once each window, after `Swarm::step`: the guest rule. Updates each guest's CPU, follows the host trigger like
    /// the swarm rule (hot windows, then calm windows), holds the guests that `wants` demotion, lets go of them after
    /// `CALM_WINDOWS` calm windows (the host's, or the guest's own), and marks the rows (`Ladder::guest_on`). The
    /// demotion itself is the ledger's (`Ledger::reconcile_with`): in dry run it logs `would-demote`.
    pub fn hold(&mut self, t: &mut Table, w: &HoldIn, r: &Rules) {
        let c: &CpuSwarm = &r.cpu_swarm;
        let line = u64::from(c.unit_cores).saturating_mul(1000);
        let n = self.n;
        for u in self.units.iter_mut().take(n) {
            let cpu = t
                .find(u.pid)
                .and_then(|i| t.get(i))
                .filter(|p| p.start_us == u.start_us)
                .map(|p| p.cpu);
            u.milli = match (cpu, u.last_cpu) {
                (Some(now), Some(then)) => milli_of(now.saturating_sub(then), w.hz, w.window_ms),
                _ => 0,
            };
            u.last_cpu = cpu;
        }
        if !c.on {
            for u in self.units.iter_mut().take(n) {
                (u.held, u.calm) = (false, 0);
            }
            self.host = Streak::default();
        } else {
            match w.load {
                HostLoad::Hot => self.host.hot(w.window_ms),
                HostLoad::Busy => self.host.between(),
                HostLoad::Calm => {
                    if self.host.calm() {
                        for u in self.units.iter_mut().take(n) {
                            (u.held, u.calm) = (false, 0);
                        }
                        self.host.restart();
                    }
                }
            }
            for u in self.units.iter_mut().take(n).filter(|u| u.held) {
                u.calm = if u.milli < line / 4 {
                    u.calm.saturating_add(1)
                } else {
                    0
                };
                if u.calm >= CALM_WINDOWS {
                    (u.held, u.calm) = (false, 0);
                }
            }
            if w.load == HostLoad::Hot && self.host.due(2, c.after_s.saturating_mul(1000)) {
                let others = t
                    .procs
                    .iter()
                    .filter(|p| !p.guest)
                    .map(|p| p.lad.unit_milli)
                    .max()
                    .unwrap_or(0);
                let milli: [u64; MAX_UNITS] = std::array::from_fn(|k| {
                    self.units.get(k).filter(|_| k < n).map_or(0, |u| u.milli)
                });
                for (k, u) in self.units.iter_mut().take(n).enumerate() {
                    let rival = milli
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != k)
                        .map(|(_, m)| *m)
                        .max()
                        .unwrap_or(0)
                        .max(others);
                    if !u.held && wants(u, line, rival) {
                        (u.held, u.calm) = (true, 0);
                    }
                }
            }
        }
        for p in &mut t.procs {
            p.lad.guest_on = p.guest && self.unit_of(p.pid, p.start_us).is_some_and(|u| u.held);
        }
    }

    /// The part of a demotion line's reason that is the guest rule's. `load1`, `busy_pct`: the host's, over the window.
    pub fn why<const N: usize>(
        &self,
        b: &mut Buf<N>,
        pid: i32,
        start_us: u64,
        load1: f64,
        busy_pct: Option<u32>,
    ) {
        use std::fmt::Write as _;
        let Some(u) = self.unit_of(pid, start_us) else {
            return;
        };
        let _ = write!(
            b,
            "; guest-overload: the host is overloaded (load {:.1}, host busy {} %); this guest VM used {} milli-cores; report: {}",
            load1,
            busy_pct.unwrap_or(0),
            u.milli,
            match u.still_hot {
                Some(true) => "still hot",
                Some(false) => "calm",
                None => "none (missing, stale or an outside VM)",
            }
        );
    }

    /// Once each window: keep each guest's footprint for the growth reading (`Unit::grew`) and mark the rows again.
    pub fn window(&mut self, t: &mut Table) {
        let n = self.n;
        for u in self.units.iter_mut().take(n) {
            let Some(i) = t
                .find(u.pid)
                .filter(|&i| t.get(i).is_some_and(|p| p.start_us == u.start_us))
            else {
                continue;
            };
            let fp = t.get(i).map_or(0, |p| p.fp);
            u.push_fp(fp);
            let grew = u.grew();
            if let Some(p) = t.procs.get_mut(i) {
                p.guest_grew = grew;
            }
        }
    }
}

/// What `Source::poll` found.
#[derive(Debug)]
pub enum Reload {
    /// Nothing changed.
    Same,
    /// The parsed file. None: absent, or refused with the reason (log it once, and keep the last good list).
    New(Option<Guests>, Option<String>),
}

/// The last look at `guests.json`.
#[derive(Default, PartialEq, Eq)]
enum Seen {
    /// Not looked at since the last guest left.
    #[default]
    Never,
    /// An I/O error: the next poll tries again.
    Unread,
    /// Read (or refused) with this stamp. None: absent.
    At(Option<Stamp>),
}

/// Reads `guests.json` when it changed, and only while a guest process exists.
#[derive(Default)]
pub struct Source {
    seen: Seen,
    /// The last read error that was said: it is said once.
    said: Option<String>,
}

impl Source {
    /// `any`: a guest process is in the table. Without one the file is not read, and the next one starts afresh.
    pub fn poll(&mut self, path: &Path, owner: u32, any: bool) -> Reload {
        if !any {
            return match std::mem::take(&mut self.seen) {
                Seen::Never => Reload::Same,
                Seen::Unread | Seen::At(_) => Reload::New(None, None),
            };
        }
        let now = Seen::At(stamp_of(path));
        if self.seen == now {
            return Reload::Same;
        }
        self.seen = now;
        match file::load(path, owner) {
            Ok(g) => {
                self.said = None;
                Reload::New(Some(g), None)
            }
            Err(Refused::Absent) => Reload::New(None, None),
            Err(e) => {
                let why = e.text_as("guests file");
                if matches!(e, Refused::Io(_)) {
                    self.seen = Seen::Unread;
                    if self.said.as_ref() == Some(&why) {
                        return Reload::Same;
                    }
                    self.said = Some(why.clone());
                }
                Reload::New(None, Some(why))
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]
mod tests {
    use super::*;
    use crate::table::tests::{p, table};
    use crate::table::Proc;
    use bold_lifeboat_contract::guests::parse;

    fn pair(vz: &[u64], holders: &[(usize, u64)]) -> Vec<Option<usize>> {
        let mut out = vec![None; vz.len()];
        assign(vz, holders, &mut out);
        out
    }

    #[test]
    fn only_the_exact_xpc_path_is_a_guest() {
        assert!(is_vz_exe(VZ_EXE));
        let near = [
            &b"/usr/bin/com.apple.Virtualization.VirtualMachine"[..],
            b"/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.Installation.xpc/Contents/MacOS/com.apple.Virtualization.Installation",
            b"",
        ];
        for n in near {
            assert!(!is_vz_exe(n));
        }
        let mut longer = VZ_EXE.to_vec();
        longer.push(b'X');
        assert!(!is_vz_exe(&longer), "a longer path is not the service");
        assert!(is_vz_comm(
            b"com.apple.Virtualization.VirtualMachine"
                .get(..16)
                .unwrap()
        ));
        assert!(!is_vz_comm(b"tart"));
    }

    #[test]
    fn one_guest_and_one_holder_match_whatever_their_start_times() {
        assert_eq!(pair(&[100], &[(3, 9_000)]), vec![Some(3)]);
    }

    #[test]
    fn two_guests_go_to_the_holder_that_started_closest_before_each() {
        // Holders: entry 0 started at 1_000 s, entry 1 at 5_000 s. Guests started at 1_020 s and 5_030 s.
        let s = 1_000_000;
        let hs = [(0, 1_000 * s), (1, 5_000 * s)];
        assert_eq!(pair(&[1_020 * s, 5_030 * s], &hs), vec![Some(0), Some(1)]);
        // Holder order in the file does not matter.
        let rev = [(1, 5_000 * s), (0, 1_000 * s)];
        assert_eq!(pair(&[1_020 * s, 5_030 * s], &rev), vec![Some(0), Some(1)]);
        // The younger holder started after the older guest: the older guest cannot take it.
        assert_eq!(pair(&[1_020 * s], &hs), vec![Some(0)]);
        // A holder is used once: two guests, one holder: the older guest takes it, the younger is an outside VM.
        assert_eq!(
            pair(&[1_020 * s, 1_030 * s], &[(0, 1_000 * s)]),
            vec![Some(0), None]
        );
    }

    #[test]
    fn a_guest_older_than_every_holder_is_an_outside_vm() {
        let s = 1_000_000;
        assert_eq!(
            pair(&[10 * s, 5_030 * s], &[(0, 5_000 * s)]),
            vec![None, Some(0)]
        );
        // No holder at all, and holders with no guest.
        assert_eq!(pair(&[10 * s, 20 * s], &[]), vec![None, None]);
        assert_eq!(pair(&[], &[(0, 5)]), Vec::<Option<usize>>::new());
        // Negative control: two guests and one holder do NOT take the one-and-one shortcut.
        assert_eq!(pair(&[10 * s, 20 * s], &[(7, 15 * s)]), vec![None, Some(7)]);
    }

    fn vz_row(pid: i32, start: u64, fp: u64) -> Proc {
        let mut r = p(pid, 1, fp);
        r.start_us = start;
        r.uid = 501;
        r.guest = true;
        r
    }

    fn holder_row(pid: i32, start: u64) -> Proc {
        let mut r = p(pid, 1, 10 << 20);
        r.start_us = start;
        r
    }

    const NOW: u64 = 1_766_080_010;

    fn file_for(holder_pid: u32, holder_start: u64, prio: &str, report: &str) -> Guests {
        parse(&format!(
            r#"{{"v":1,"ts":{},"guests":[{{"slot":"vm-2","app":"mes","priority":"{prio}","holder_pid":{holder_pid},
              "holder_start":{holder_start},"report":{report}}}]}}"#,
            NOW - 5
        ))
        .unwrap()
    }

    #[test]
    fn observe_marks_a_critical_guest_and_finds_its_label_and_report() {
        let mut t = table(&[holder_row(812, 1_000_000), vz_row(900, 2_000_000, 4 << 30)]);
        let mut st = State::default();
        let rep = format!(
            r#"{{"guest_level":"normal","still_hot":true,"ts":{}}}"#,
            NOW - 1
        );
        st.set_file(Some(file_for(812, 1_000_000, "critical", &rep)));
        st.observe(&mut t, NOW);
        let g = t.get(t.find(900).unwrap()).unwrap();
        assert!(g.guest_crit && !g.guest_grew);
        assert_eq!(st.label(900, 2_000_000), Some((Some("vm-2"), Some("mes"))));
        assert_eq!(st.unit_of(900, 2_000_000).unwrap().still_hot, Some(true));
        let mut tail: Buf<128> = Buf::default();
        st.write_tail(&mut tail, 900, 2_000_000);
        assert_eq!(tail.as_str(), r#","guest":{"slot":"vm-2","app":"mes"}"#);
        // A stale report is "no report", not "not hot".
        let old = format!(
            r#"{{"guest_level":"normal","still_hot":false,"ts":{}}}"#,
            NOW - 100
        );
        st.set_file(Some(file_for(812, 1_000_000, "normal", &old)));
        st.observe(&mut t, NOW);
        assert_eq!(st.unit_of(900, 2_000_000).unwrap().still_hot, None);
        assert!(!t.get(t.find(900).unwrap()).unwrap().guest_crit);
    }

    #[test]
    fn a_dead_holder_or_a_reused_pid_leaves_the_guest_outside_and_an_old_file_does_not() {
        let rep = "null";
        for rows in [
            // The holder is gone from the table.
            vec![vz_row(900, 2_000_000, 1 << 30)],
            // The holder pid now runs another process (another start).
            vec![holder_row(812, 7_777_777), vz_row(900, 2_000_000, 1 << 30)],
        ] {
            let mut t = table(&rows);
            let mut st = State::default();
            st.set_file(Some(file_for(812, 1_000_000, "critical", rep)));
            st.observe(&mut t, NOW);
            assert_eq!(st.label(900, 2_000_000), Some((None, None)));
            assert!(!t.get(t.find(900).unwrap()).unwrap().guest_crit);
        }
        // A live holder matches, and it keeps its priority while helperd is silent. Only the report is then too old.
        let rep = format!(r#"{{"guest_level":"normal","still_hot":true,"ts":{NOW}}}"#);
        for (file_ts_back, still_hot) in [(5, Some(true)), (3_600, None)] {
            let mut t = table(&[holder_row(812, 1_000_000), vz_row(900, 2_000_000, 1 << 30)]);
            let mut st = State::default();
            let mut f = file_for(812, 1_000_000, "critical", &rep);
            f.ts = NOW - file_ts_back;
            st.set_file(Some(f));
            st.observe(&mut t, NOW);
            assert_eq!(st.label(900, 2_000_000), Some((Some("vm-2"), Some("mes"))));
            assert!(t.get(t.find(900).unwrap()).unwrap().guest_crit);
            assert_eq!(st.unit_of(900, 2_000_000).unwrap().still_hot, still_hot);
        }
    }

    #[test]
    fn growth_needs_two_windows_and_a_real_climb() {
        let mut st = State::default();
        let mut t = table(&[vz_row(900, 2_000_000, 4 << 30)]);
        st.observe(&mut t, NOW);
        assert!(!st.unit_of(900, 2_000_000).unwrap().grew(), "no history");
        st.window(&mut t);
        assert!(!st.unit_of(900, 2_000_000).unwrap().grew(), "one window");
        let mut t2 = table(&[vz_row(900, 2_000_000, (4 << 30) + (100 << 20))]);
        st.observe(&mut t2, NOW);
        st.window(&mut t2);
        assert!(
            !st.unit_of(900, 2_000_000).unwrap().grew(),
            "+100 MB is noise"
        );
        let mut t3 = table(&[vz_row(900, 2_000_000, (4 << 30) + (600 << 20))]);
        st.observe(&mut t3, NOW);
        st.window(&mut t3);
        assert!(st.unit_of(900, 2_000_000).unwrap().grew());
        assert!(t3.get(0).unwrap().guest_grew);
    }

    #[test]
    fn the_file_is_read_only_while_a_guest_exists_and_when_it_changed() {
        let d = std::env::temp_dir().join(format!("bold-lb-guests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(file::FILE);
        let me = bold_sys::euid();
        let mut src = Source::default();
        assert!(
            matches!(src.poll(&f, me, false), Reload::Same),
            "no guest: no read"
        );
        assert!(
            matches!(src.poll(&f, me, true), Reload::New(None, None)),
            "absent"
        );
        assert!(matches!(src.poll(&f, me, true), Reload::Same), "unchanged");
        std::fs::write(&f, r#"{"v":1,"ts":1,"guests":[]}"#).unwrap();
        assert!(matches!(src.poll(&f, me, true), Reload::New(Some(_), None)));
        std::fs::write(&f, r#"{"v":1,"ts":1,"guests":[],"x":1}"#).unwrap();
        let Reload::New(None, Some(why)) = src.poll(&f, me, true) else {
            panic!("an unknown key is refused");
        };
        assert!(why.contains("unknown key"), "{why}");
        assert!(
            matches!(src.poll(&f, me, false), Reload::New(None, None)),
            "the last guest left"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_guests_file_removed_after_a_read_error_is_absent() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("bold-lb-guests-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(file::FILE);
        let me = bold_sys::euid();
        let unreadable = || {
            std::fs::write(&f, r#"{"v":1,"ts":1,"guests":[]}"#).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
        };
        let mut src = Source::default();
        unreadable();
        assert!(matches!(src.poll(&f, me, true), Reload::New(None, Some(_))));
        assert!(matches!(src.poll(&f, me, true), Reload::Same), "said once");
        std::fs::remove_file(&f).unwrap();
        assert!(matches!(src.poll(&f, me, true), Reload::New(None, None)));
        assert!(
            matches!(src.poll(&f, me, true), Reload::Same),
            "absent once"
        );
        // The last guest leaves while the file cannot be read: the kept list goes too.
        unreadable();
        assert!(!matches!(src.poll(&f, me, true), Reload::New(None, None)));
        assert!(matches!(src.poll(&f, me, false), Reload::New(None, None)));
        assert!(matches!(src.poll(&f, me, false), Reload::Same));
        let _ = std::fs::remove_dir_all(&d);
    }

    // ── the guest rule ──

    const HZ: u64 = 24_000_000;
    const W: u64 = 30_000;
    /// A full core for one 30 s window, in ticks.
    const CORE: u64 = 30 * HZ;

    /// The swarm rule's host trigger on 4 cores.
    fn trigger(load1: f64, busy_pct: Option<u32>) -> HostLoad {
        HostLoad::of(load1, busy_pct, 4, &Rules::default().cpu_swarm)
    }

    fn hot_in() -> HoldIn {
        // Load 12 on 4 cores (3 per core) and the host 95 % busy: the swarm rule's trigger.
        HoldIn {
            window_ms: W,
            hz: HZ,
            load: trigger(12.0, Some(95)),
        }
    }

    fn rules_after(after_s: u64) -> Rules {
        let mut r = Rules::default();
        r.cpu_swarm.after_s = after_s;
        r
    }

    /// One guest row using `cores` cores more each window; `windows` windows run through observe, window and hold.
    /// `report`: the guest's fresh report (`still_hot`), None for none.
    fn run(
        st: &mut State,
        w: &HoldIn,
        r: &Rules,
        windows: u64,
        cores: u64,
        report: Option<bool>,
        start_cpu: u64,
    ) -> Table {
        run_with(st, w, r, windows, cores, report, start_cpu, &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn run_with(
        st: &mut State,
        w: &HoldIn,
        r: &Rules,
        windows: u64,
        cores: u64,
        report: Option<bool>,
        start_cpu: u64,
        extra: &[Proc],
    ) -> Table {
        let mut last = table(&[]);
        for k in 0..windows {
            let mut g = vz_row(900, 2_000_000, 4 << 30);
            g.cpu = start_cpu + (k + 1) * cores * CORE;
            let mut rows = vec![holder_row(812, 1_000_000), g];
            rows.extend_from_slice(extra);
            let mut t = table(&rows);
            let rep = match report {
                Some(h) => format!(
                    r#"{{"guest_level":"act","still_hot":{h},"ts":{}}}"#,
                    NOW - 1
                ),
                None => "null".into(),
            };
            st.set_file(Some(file_for(812, 1_000_000, "normal", &rep)));
            st.observe(&mut t, NOW);
            st.window(&mut t);
            st.hold(&mut t, w, r);
            last = t;
        }
        last
    }

    fn held(t: &Table) -> bool {
        t.get(t.find(900).unwrap()).unwrap().lad.guest_on
    }

    #[test]
    fn an_overloaded_host_demotes_a_guest_with_no_report_or_a_hot_one_but_only_after_the_swarm_time(
    ) {
        let r = rules_after(90);
        for report in [None, Some(true)] {
            let mut st = State::default();
            // The streak needs 2 windows and the swarm rule's time (90 s: 3 windows of 30 s).
            let t = run(&mut st, &hot_in(), &r, 2, 3, report, 0);
            assert!(!held(&t), "{report:?}: 60 s is not enough");
            let t = run(&mut st, &hot_in(), &r, 1, 3, report, 6 * CORE);
            assert!(held(&t), "{report:?}: hot for 90 s");
        }
        // The swarm rule's own time (180 s) is honoured.
        let mut st = State::default();
        let t = run(&mut st, &hot_in(), &rules_after(180), 4, 3, None, 0);
        assert!(!held(&t), "120 s is under 180 s");
    }

    #[test]
    fn a_guest_that_reports_calm_is_left_alone_unless_it_is_the_busiest_unit() {
        let r = rules_after(60);
        // 3 cores (over the unit line of 2 cores) and a calm report, but another unit holds 5 cores: left alone.
        let mut other = p(500, 1, 1 << 20);
        other.lad.unit_milli = 5000;
        let mut st = State::default();
        let t = run_with(&mut st, &hot_in(), &r, 6, 3, Some(false), 0, &[other]);
        assert!(!held(&t), "a busier unit exists");
        // The same guest and report with a hot report: held at once (it says it is hot).
        let mut st = State::default();
        let t = run_with(&mut st, &hot_in(), &r, 4, 3, Some(true), 0, &[other]);
        assert!(held(&t));
        // Negative control: nobody busier, the same calm report: the busiest unit at the line, demoted.
        let mut st = State::default();
        let t = run(&mut st, &hot_in(), &r, 4, 3, Some(false), 0);
        assert!(held(&t), "the busiest unit at the line");
        // Under the unit line (1 core of 2) a calm-reporting guest is not the busiest unit that matters.
        let mut st = State::default();
        let t = run(&mut st, &hot_in(), &r, 6, 1, Some(false), 0);
        assert!(!held(&t));
        // A quiet guest (under a quarter of the line) is never held, with or without a report.
        for report in [None, Some(true)] {
            let mut st = State::default();
            let t = run(&mut st, &hot_in(), &r, 6, 0, report, 0);
            assert!(!held(&t), "{report:?}");
        }
    }

    #[test]
    fn a_calm_host_never_holds_a_guest_and_the_hold_lifts_after_two_calm_windows() {
        let r = rules_after(60);
        let calm = HoldIn {
            load: trigger(0.5, Some(10)),
            ..hot_in()
        };
        let mut st = State::default();
        assert!(!held(&run(&mut st, &calm, &r, 6, 3, None, 0)));
        // Unknown busy share: not hot (a missing reading never moves toward acting).
        let blind = HoldIn {
            load: trigger(12.0, None),
            ..hot_in()
        };
        let mut st = State::default();
        assert!(!held(&run(&mut st, &blind, &r, 6, 3, None, 0)));
        // Held, then the host calms: it takes 2 calm windows to lift.
        let mut st = State::default();
        let t = run(&mut st, &hot_in(), &r, 4, 3, None, 0);
        assert!(held(&t));
        let t = run(&mut st, &calm, &r, 1, 3, None, 12 * CORE);
        assert!(held(&t), "one calm window");
        let t = run(&mut st, &calm, &r, 1, 3, None, 15 * CORE);
        assert!(!held(&t), "two calm windows");
        // Half the trigger (load 6 of 12) is "busy", not calm: the hold stays.
        let mut st = State::default();
        let mid = HoldIn {
            load: trigger(7.0, Some(95)),
            ..hot_in()
        };
        run(&mut st, &hot_in(), &r, 4, 3, None, 0);
        let t = run(&mut st, &mid, &r, 5, 3, None, 12 * CORE);
        assert!(held(&t));
        // The guest itself going quiet (under a quarter of the line for 2 windows) lifts it too.
        let t = run(&mut st, &hot_in(), &r, 2, 0, None, 12 * CORE + 5 * 3 * CORE);
        assert!(!held(&t));
        // The rule off: nothing is held.
        let mut off = rules_after(60);
        off.cpu_swarm.on = false;
        let mut st = State::default();
        assert!(!held(&run(&mut st, &hot_in(), &off, 6, 3, None, 0)));
    }

    #[test]
    fn only_the_exact_guest_path_may_be_demoted_and_the_normal_tier_still_cannot_reach_it() {
        let me = 4242;
        assert!(demotable(900, 501, me, VZ_EXE, &[]));
        let mut longer = VZ_EXE.to_vec();
        longer.extend_from_slice(b"2");
        for (pid, uid, path) in [
            (1, 501, VZ_EXE),
            (900, 0, VZ_EXE),
            (me, 501, VZ_EXE),
            (900, 501, &longer[..]),
            (900, 501, &b"/usr/bin/perl"[..]),
            (
                900,
                501,
                &b"/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder"[..],
            ),
            (900, 501, &b""[..]),
        ] {
            assert!(!demotable(pid, uid, me, path, &[]), "{pid} {uid} {path:?}");
        }
        // The rules' protect list still keeps a guest out.
        let m = [crate::rules::Matcher {
            kind: crate::rules::MatchKind::Name,
            text: "com.apple.Virtualization.VirtualMachine".into(),
        }];
        assert!(!demotable(900, 501, me, VZ_EXE, &m));
        // The wall stays for every other rule: the hard list still protects the guest, and the row is not eligible.
        assert_eq!(
            crate::protect::hard(900, 501, me, VZ_EXE, &[]),
            Some("a protected path")
        );
        let mut g = vz_row(900, 2_000_000, 4 << 30);
        g.protected = true;
        g.scoped = true;
        assert!(!g.eligible());
    }
}
