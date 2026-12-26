//! What the automatic cleanup may do with each candidate (`docs/parts/disk.md`, "Proposals"). Pure: facts in,
//! verdicts out. The worker gathers the facts as the owner (`disk::Op::Auto`); helperd never reads the owner's files.
//!
//! **Urgency.** Free space on the data volume picks a band (`band`). **The clear-win floor.** A candidate goes
//! without asking when one rule holds (`clear_win`): CW1 a leftover of an earlier delete; CW2 its git worktree or
//! branch is gone, idle 24 h; CW3 its worktree is linked, clean and pushed, idle `autoclean.lane-done-hours`; CW4 idle
//! `autoclean.dead-days`. Marks (CW0, `keep`) come with `disk.mark`. **The band** adds: moderate, the `incremental/`
//! of a target idle 24 h; with `autoclean.urgent` = `rank`, low adds whole dirs idle
//! `autoclean.idle-hours`, and critical whole dirs idle 1 h. Anything else of 1 GB or more is a proposal for a person or
//! the owner's agent; smaller is left alone.
//!
//! The worker checks every safety rule again right before a delete (proof, vetoes, the cargo lock probe, ps and
//! lsof, its own idle floor): a verdict here is never the last word.

use crate::candidate::Candidate;
use crate::markfile::MarkKind;
use crate::prefs;
use crate::rubric::Rubric;
use bold_proto::room::GB;

pub const MODE: &str = "autoclean.mode";
/// A `cargo` candidate idle this long loses its `incremental/` when free space is moderate or less.
const INCREMENTAL_HOURS: u64 = 24;
/// Rule CW2: an orphan idle this long.
const ORPHAN_HOURS: u64 = 24;
/// Below the hard floor, a whole dir idle this long may go.
const CRITICAL_HOURS: u64 = 1;

/// `autoclean.mode` (`prefs::AUTOCLEAN_MODES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Propose,
    ClearWins,
    Idle,
}

impl Mode {
    /// The preference's word; one it does not know only proposes.
    pub fn of(word: &str) -> Mode {
        match word {
            "off" => Mode::Off,
            "clear-wins" => Mode::ClearWins,
            "idle" => Mode::Idle,
            _ => Mode::Propose,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Propose => "propose",
            Mode::ClearWins => "clear-wins",
            Mode::Idle => "idle",
        }
    }

    pub fn deletes(self) -> bool {
        match self {
            Mode::ClearWins | Mode::Idle => true,
            Mode::Off | Mode::Propose => false,
        }
    }
}

/// Why a candidate may go without asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Marked expendable.
    Cw0,
    /// A leftover of an earlier delete.
    Cw1,
    /// Its git worktree or branch is gone.
    Cw2,
    /// Its worktree is clean and pushed.
    Cw3,
    /// Idle for `autoclean.dead-days`.
    Cw4,
    Critical,
    LowSpace,
    Idle,
    Incremental,
    /// An owner's `auto` rule (`rubric`).
    Rubric,
}

impl Rule {
    /// The word in the ledger and the proposals view.
    pub fn name(self) -> &'static str {
        match self {
            Rule::Cw0 => "CW0",
            Rule::Cw1 => "CW1",
            Rule::Cw2 => "CW2",
            Rule::Cw3 => "CW3",
            Rule::Cw4 => "CW4",
            Rule::Critical => "critical",
            Rule::LowSpace => "low-space",
            Rule::Idle => "idle",
            Rule::Incremental => "incremental",
            Rule::Rubric => "rubric",
        }
    }

    /// The idle time a place needs under this rule, which the worker checks again before the delete (it keeps its own
    /// floor, and none for a leftover). An owner's rule has its own on top (`autoclean::pass`).
    pub fn idle_h(self, st: &Settings) -> u64 {
        match self {
            Rule::Cw1 => 0,
            Rule::Cw2 => ORPHAN_HOURS,
            Rule::Incremental => INCREMENTAL_HOURS,
            Rule::Cw3 => st.lane_done_h,
            Rule::Cw4 => st.dead_h,
            Rule::Critical => CRITICAL_HOURS,
            Rule::LowSpace | Rule::Idle => st.idle_h,
            Rule::Cw0 | Rule::Rubric => crate::disk::MIN_IDLE_HOURS,
        }
    }
}

/// The owner's settings that decide verdicts, for a volume of `total` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub mode: Mode,
    pub idle_h: u64,
    pub dead_h: u64,
    pub lane_done: bool,
    pub lane_done_h: u64,
    /// Under low and critical free space, whole dirs go by rank past the clear wins (`autoclean.urgent` = `rank`).
    pub urgent_rank: bool,
    /// Bytes: the hard floor (`room.stop-disk-gb`), the low mark, the plenty mark.
    pub floor: u64,
    pub low: u64,
    pub plenty: u64,
    /// A candidate that is no clear win is proposed from this size on (KiB; the rubric's `propose_min_gb`).
    pub propose_min_kb: u64,
}

/// A mark from the owner's GB, else `pct` of the volume between `min` and `cap` GB.
pub fn mark(total: u64, set: Option<i64>, pct: u64, min: u64, cap: u64) -> u64 {
    match set.and_then(|g| u64::try_from(g).ok()) {
        Some(g) => g.saturating_mul(GB),
        None => (total / 100).saturating_mul(pct).clamp(min * GB, cap * GB),
    }
}

pub fn settings(state: &std::path::Path, total: u64, rubric: &Rubric) -> Settings {
    let d = prefs::read(state);
    let v = |id: &str| {
        prefs::spec(id)
            .map(|p| prefs::value(&d, &p))
            .unwrap_or_default()
    };
    let n = |id: &str| prefs::number(state, id);
    let amount = |id: &str| prefs::amount_of(&d, id);
    let floor = crate::admit::disk_lines(total, crate::admit::disk_prefs(state)).1;
    let low = mark(
        total,
        amount("autoclean.low-gb"),
        prefs::AUTOCLEAN_LOW_PCT,
        prefs::AUTOCLEAN_LOW_MIN_GB,
        prefs::AUTOCLEAN_LOW_CAP_GB,
    )
    .max(floor);
    let plenty = mark(
        total,
        amount("autoclean.plenty-gb"),
        prefs::AUTOCLEAN_PLENTY_PCT,
        prefs::AUTOCLEAN_PLENTY_MIN_GB,
        prefs::AUTOCLEAN_PLENTY_CAP_GB,
    )
    .max(low);
    Settings {
        mode: Mode::of(&v(MODE)),
        idle_h: n("autoclean.idle-hours"),
        dead_h: n("autoclean.dead-days") * 24,
        lane_done: v("autoclean.lane-done") == "on",
        lane_done_h: n("autoclean.lane-done-hours"),
        urgent_rank: v("autoclean.urgent") == "rank",
        floor,
        low,
        plenty,
        propose_min_kb: rubric.propose_min_kb(),
    }
}

/// How urgent cleaning is. A later band is more urgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Band {
    Plenty,
    Moderate,
    Low,
    Critical,
}

impl Band {
    pub fn name(self) -> &'static str {
        ["plenty", "moderate", "low", "critical"][self as usize]
    }
}

pub fn band(free: u64, st: &Settings) -> Band {
    if free < st.floor {
        Band::Critical
    } else if free < st.low {
        Band::Low
    } else if free < st.plenty {
        Band::Moderate
    } else {
        Band::Plenty
    }
}

/// What may happen to a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It may go without asking: by `rule`, with `step`.
    Auto {
        rule: Rule,
        step: crate::disk::Step,
        why: String,
    },
    /// A person or the owner's agent decides (`disk clean --place`, or a mark).
    Propose { why: String },
    /// Left alone.
    Never { why: String },
}

impl Verdict {
    pub fn name(&self) -> &'static str {
        match self {
            Verdict::Auto { .. } => "auto",
            Verdict::Propose { .. } => "propose",
            Verdict::Never { .. } => "never",
        }
    }

    pub fn why(&self) -> &str {
        match self {
            Verdict::Auto { why, .. } | Verdict::Propose { why } | Verdict::Never { why } => why,
        }
    }
}

fn days(h: u64) -> String {
    if h >= 48 {
        format!("{} d", h / 24)
    } else {
        format!("{h} h")
    }
}

/// Whether a candidate of `kind` may go by `rule`. `node_modules` needs a network to come back, so it takes only an
/// owner's mark, an orphan and a finished lane (CW0, CW2, CW3): never long idle, never the free-space band's rules. A
/// native prune goes by no rule at all: only a person starts it.
pub fn accepts(kind: &str, rule: Rule) -> bool {
    match kind {
        "native" => false,
        "node" => matches!(rule, Rule::Cw0 | Rule::Cw2 | Rule::Cw3),
        _ => true,
    }
}

/// The clear win that holds for `c`, or None: (rule, why).
pub fn clear_win(c: &Candidate, st: &Settings, now: u64) -> Option<(Rule, String)> {
    clear_win_any(c, st, now).filter(|(rule, _)| accepts(&c.kind, *rule))
}

fn clear_win_any(c: &Candidate, st: &Settings, now: u64) -> Option<(Rule, String)> {
    let idle = c.idle_h(now);
    if let Some((k, why)) = &c.mark {
        if *k == MarkKind::Expendable {
            return Some((Rule::Cw0, format!("marked expendable ({why})")));
        }
    }
    if c.kind == "reap" {
        return Some((
            Rule::Cw1,
            "a leftover of an earlier delete (renamed aside)".into(),
        ));
    }
    if let Some(o) = c.orphan.as_ref().filter(|_| idle >= Rule::Cw2.idle_h(st)) {
        return Some((Rule::Cw2, format!("{o}; idle {}", days(idle))));
    }
    if st.lane_done && c.lane_done() && idle >= Rule::Cw3.idle_h(st) {
        return Some((
            Rule::Cw3,
            format!("its worktree is clean and pushed; idle {}", days(idle)),
        ));
    }
    if idle >= Rule::Cw4.idle_h(st) {
        return Some((Rule::Cw4, format!("idle {}", days(idle))));
    }
    None
}

/// The verdict for `c` in band `bd`.
pub fn verdict(c: &Candidate, bd: Band, st: &Settings, now: u64) -> Verdict {
    let whole = crate::disk::Step::Whole;
    let idle = c.idle_h(now);
    // `keep` beats every rule and every band.
    if let Some((k, why)) = &c.mark {
        if *k == MarkKind::Keep {
            return Verdict::Never {
                why: format!("marked keep ({why})"),
            };
        }
    }
    // A regret holds it to proposals: the cleanup was wrong about it once.
    if let Some(r) = &c.regret {
        return Verdict::Propose {
            why: format!(
                "regret: {r}; proposed for {} days",
                crate::outcomes::COOL_OFF_DAYS
            ),
        };
    }
    if c.kind == "native" {
        return Verdict::Propose {
            why: c.prune.clone().unwrap_or_default(),
        };
    }
    let band_win = || {
        if bd == Band::Critical && st.urgent_rank && idle >= Rule::Critical.idle_h(st) {
            Some((
                Rule::Critical,
                whole,
                format!("free space is under the hard floor; idle {}", days(idle)),
            ))
        } else if bd >= Band::Low && st.urgent_rank && idle >= Rule::LowSpace.idle_h(st) {
            Some((
                Rule::LowSpace,
                whole,
                format!("free space is low; idle {}", days(idle)),
            ))
        } else if bd >= Band::Moderate && st.mode == Mode::Idle && idle >= Rule::Idle.idle_h(st) {
            Some((Rule::Idle, whole, format!("idle {}", days(idle))))
        } else if bd >= Band::Moderate
            && c.kind == "cargo"
            && c.incremental
            && idle >= Rule::Incremental.idle_h(st)
        {
            Some((
                Rule::Incremental,
                crate::disk::Step::Incremental,
                format!("its incremental/ only; idle {}", days(idle)),
            ))
        } else {
            None
        }
    };
    let auto = clear_win(c, st, now)
        .map(|(rule, why)| (rule, whole, why))
        .or_else(|| band_win().filter(|(rule, ..)| accepts(&c.kind, *rule)));
    match auto {
        // Outside the code folders only a mark (or BoldOS's own leftover) lets it go: nobody said that folder is for code.
        Some((rule, _, why)) if c.swept && !matches!(rule, Rule::Cw0 | Rule::Cw1) => {
            Verdict::Propose {
                why: format!(
                    "{}: {why} (outside the code folders, so it is only proposed)",
                    rule.name()
                ),
            }
        }
        Some((rule, step, why)) if st.mode.deletes() => Verdict::Auto { rule, step, why },
        Some((rule, _, why)) => Verdict::Propose {
            why: format!(
                "{}: {why} (autoclean.mode is {})",
                rule.name(),
                st.mode.name()
            ),
        },
        None => match c.kb {
            Some(kb) if kb < st.propose_min_kb => Verdict::Never {
                why: format!(
                    "no clear win and under {}; idle {}",
                    crate::diskbase::human(st.propose_min_kb),
                    days(idle)
                ),
            },
            Some(_) => Verdict::Propose {
                why: format!(
                    "no clear win at {} free space; idle {}",
                    bd.name(),
                    days(idle)
                ),
            },
            None => Verdict::Propose {
                why: format!("no clear win; not sized yet; idle {}", days(idle)),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn st() -> Settings {
        Settings {
            mode: Mode::ClearWins,
            idle_h: 72,
            dead_h: 14 * 24,
            lane_done: true,
            lane_done_h: 72,
            urgent_rank: true,
            floor: 15 * GB,
            low: 100 * GB,
            plenty: 160 * GB,
            propose_min_kb: crate::rubric::builtin().propose_min_kb(),
        }
    }

    const NOW: u64 = 1_000_000_000;

    fn cargo(age_h: u64) -> Candidate {
        Candidate {
            place: "t".into(),
            class: "build-output".into(),
            kind: "cargo".into(),
            last_used: NOW - age_h * 3600,
            incremental: true,
            kb: Some(10 * GB / 1024),
            ..Candidate::default()
        }
    }

    /// What only the deep sweep found is proposed in every band; a mark, and BoldOS's own leftover, let it go.
    #[test]
    fn what_the_sweep_found_is_only_proposed_until_it_is_marked() {
        let s = st();
        let mut c = cargo(30 * 24);
        assert_eq!(verdict(&c, Band::Plenty, &s, NOW).name(), "auto");
        c.swept = true;
        for bd in [Band::Plenty, Band::Moderate, Band::Low, Band::Critical] {
            let v = verdict(&c, bd, &s, NOW);
            assert_eq!(v.name(), "propose");
            assert!(v.why().contains("CW4"), "{}", v.why());
        }
        c.mark = Some((MarkKind::Expendable, "by agent".into()));
        assert_eq!(verdict(&c, Band::Plenty, &s, NOW).name(), "auto");
        c.mark = None;
        c.kind = "reap".into();
        assert_eq!(verdict(&c, Band::Plenty, &s, NOW).name(), "auto");
    }

    /// The marks: the research's numbers, capped for large disks; the owner's GB win.
    #[test]
    fn the_marks_follow_the_volume_with_caps() {
        let m = |t: u64| {
            (
                mark(t, None, 5, 25, 100) / GB,
                mark(t, None, 8, 50, 160) / GB,
            )
        };
        assert_eq!(m(256 * GB), (25, 50));
        assert_eq!(m(1000 * GB), (50, 80));
        assert_eq!(m(8000 * GB), (100, 160));
        assert_eq!(mark(2000 * GB, Some(30), 5, 25, 100), 30 * GB);
        let s = st();
        assert_eq!(band(10 * GB, &s), Band::Critical);
        assert_eq!(band(50 * GB, &s), Band::Low);
        assert_eq!(band(120 * GB, &s), Band::Moderate);
        assert_eq!(band(200 * GB, &s), Band::Plenty);
    }

    /// Each clear-win rule, with its negative control.
    #[test]
    fn each_clear_win_rule_holds_only_on_its_facts() {
        let s = st();
        let rule = |c: &Candidate| clear_win(c, &s, NOW).map(|(r, _)| r.name());
        let leftover = Candidate {
            kind: "reap".into(),
            ..cargo(0)
        };
        assert_eq!(rule(&leftover), Some("CW1"));
        let mut gone = cargo(30);
        gone.orphan = Some("its branch refs/heads/x is gone".into());
        assert_eq!(rule(&gone), Some("CW2"));
        gone.last_used = NOW - 3600;
        assert_eq!(rule(&gone), None, "an orphan used an hour ago");
        let mut lane = cargo(80);
        lane.worktree = Some("linked".into());
        lane.unpushed = Some(0);
        lane.dirty = Some(0);
        assert_eq!(rule(&lane), Some("CW3"));
        for f in [
            |c: &mut Candidate| c.worktree = Some("main".into()),
            |c: &mut Candidate| c.unpushed = Some(2),
            |c: &mut Candidate| c.dirty = Some(1),
            |c: &mut Candidate| c.unpushed = None,
            |c: &mut Candidate| c.last_used = NOW - 10 * 3600,
        ] {
            let mut c = lane.clone();
            f(&mut c);
            assert_eq!(rule(&c), None, "{c:?}");
        }
        let mut off = st();
        off.lane_done = false;
        assert_eq!(clear_win(&lane, &off, NOW), None, "autoclean.lane-done off");
        assert_eq!(rule(&cargo(15 * 24)), Some("CW4"));
        assert_eq!(rule(&cargo(13 * 24)), None);
    }

    /// The band table: plenty only clear wins; moderate adds incremental; low adds whole dirs past the
    /// idle rule; critical adds whole dirs idle 1 h. Mode propose turns every Auto into a proposal; small is left
    /// alone.
    #[test]
    fn the_band_decides_past_the_clear_wins() {
        let s = st();
        let v = |c: &Candidate, bd| verdict(c, bd, &s, NOW);
        let rule = |x: Verdict| match x {
            Verdict::Auto { rule, .. } => rule.name(),
            other => other.name(),
        };
        let day = cargo(30);
        let old = cargo(100);
        let fresh = cargo(2);
        assert_eq!(rule(v(&old, Band::Plenty)), "propose");
        assert_eq!(rule(v(&day, Band::Moderate)), "incremental");
        assert_eq!(rule(v(&old, Band::Moderate)), "incremental");
        assert_eq!(rule(v(&old, Band::Low)), "low-space");
        assert_eq!(rule(v(&day, Band::Low)), "incremental");
        assert_eq!(rule(v(&fresh, Band::Low)), "propose");
        assert_eq!(rule(v(&fresh, Band::Critical)), "critical");
        let native = Candidate {
            kind: "native".into(),
            ..cargo(0)
        };
        assert_eq!(rule(v(&native, Band::Critical)), "propose");
        let mut small = cargo(100);
        small.kb = Some(1000);
        assert_eq!(rule(v(&small, Band::Plenty)), "never");
        assert!(v(&small, Band::Plenty).why().contains("under 1.0 GB;"));
        let mut ten = st();
        ten.propose_min_kb = 10 * GB / 1024;
        small.kb = Some(5 * GB / 1024);
        let why = verdict(&small, Band::Plenty, &ten, NOW).why().to_string();
        assert!(why.contains("under 10.0 GB;"), "{why}");
        let mut no_rank = st();
        no_rank.urgent_rank = false;
        assert!(matches!(
            verdict(&old, Band::Low, &no_rank, NOW),
            Verdict::Auto {
                rule: Rule::Incremental,
                ..
            }
        ));
        assert_eq!(
            rule(verdict(&old, Band::Critical, &no_rank, NOW)),
            "incremental"
        );
        assert_eq!(
            rule(verdict(&fresh, Band::Critical, &no_rank, NOW)),
            "propose"
        );
        let mut propose = st();
        propose.mode = Mode::Propose;
        let p = verdict(&cargo(20 * 24), Band::Plenty, &propose, NOW);
        assert!(
            matches!(&p, Verdict::Propose { why } if why.starts_with("CW4")),
            "{p:?}"
        );
        let mut kept = cargo(20 * 24);
        kept.mark = Some((MarkKind::Keep, "by agent".into()));
        for bd in [Band::Plenty, Band::Low, Band::Critical] {
            assert_eq!(verdict(&kept, bd, &s, NOW).name(), "never");
        }
        let mut gone = fresh.clone();
        gone.mark = Some((MarkKind::Expendable, "by agent".into()));
        assert!(matches!(
            verdict(&gone, Band::Plenty, &s, NOW),
            Verdict::Auto {
                rule: Rule::Cw0,
                ..
            }
        ));
        let node = |age_h| Candidate {
            kind: "node".into(),
            incremental: false,
            ..cargo(age_h)
        };
        let old_node = node(30 * 24);
        for bd in [Band::Plenty, Band::Low, Band::Critical] {
            assert!(
                !matches!(verdict(&old_node, bd, &s, NOW), Verdict::Auto { .. }),
                "node_modules by {bd:?}"
            );
        }
        let mut lane_node = node(80);
        lane_node.worktree = Some("linked".into());
        lane_node.unpushed = Some(0);
        lane_node.dirty = Some(0);
        assert!(matches!(
            verdict(&lane_node, Band::Plenty, &s, NOW),
            Verdict::Auto {
                rule: Rule::Cw3,
                ..
            }
        ));
        let mut again = cargo(20 * 24);
        again.regret = Some("made again 5 h after an automatic delete".into());
        assert_eq!(verdict(&again, Band::Critical, &s, NOW).name(), "propose");
        let mut idle = st();
        idle.mode = Mode::Idle;
        assert!(matches!(
            verdict(&old, Band::Moderate, &idle, NOW),
            Verdict::Auto {
                rule: Rule::Idle,
                ..
            }
        ));
    }
}
