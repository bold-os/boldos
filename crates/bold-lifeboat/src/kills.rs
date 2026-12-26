//! `<state>/kills.json`: the lifeboat's recent kills, for the supervisor (docs/history/lifeboat-design-and-experiments.md, "The kill record").
//!
//! Why: the supervisor (`boldos`, `bold-sup finish`) must tell a memory kill (hold the row, count no failure) from a
//! misbehaving row (count and back off). The log line of a kill is written AFTER its signal, so a row that dies at
//! once can be judged before its line exists. So this file is written BEFORE each signal (roadmap
//! milestone 2, N7).
//!
//! The file, mode 0644, replaced atomically (temp file, then rename):
//! `{"v":1,"mode":"armed"|"dry-run","last_resort":"off"|"dry-run"|"armed","acting":bool,
//!   "level":"normal"|"act"|"critical","updated_ms":ms,
//!   "kills":[{"pid","start"(µs),"start_s","pgid","ts"(ms),"signal","level","why","rule"}]}`,
//! at most `MAX` kills from the last `KEEP_MS`, newest first. Only armed kills are listed (each kill keeps the mode of
//! the rule that made it): with the rules in dry run, the file lists the last-resort tier's kills when that is armed.
//!
//! When: before the first signal of every kill (`Log::record_kill`, which waits a bounded time for the writer and
//! never blocks or aborts the kill), on a change of the header, and at least every `REWRITE_MS` (`Log::kills_tick`).
//! The book is a fixed ring allocated at start; formatting allocates nothing.

use crate::buf::Buf;
use crate::decide::{Level, Why};
use crate::rules::{Mode, Rules};
use std::fmt::Write as _;

pub const FILE: &str = bold_lifeboat_contract::log::KILLS;
/// Kills the file holds (the newest).
pub const MAX: usize = 128;
/// A kill older than this is left out (the supervisor's window is the same 10 min).
pub const KEEP_MS: u64 = 10 * 60_000;
/// The file is rewritten at least this often, so its `updated_ms` says the lifeboat runs (the reader's limit is
/// 3 min).
pub const REWRITE_MS: u64 = 60_000;
/// The longest `rule` kept (longer is cut).
pub const RULE: usize = 64;
/// The file's buffer: 128 kills of at most about 300 bytes, and the header.
pub const BYTES: usize = 48 << 10;
/// A reloaded kill stamped later than now by more than this (clock skew) is dropped.
pub const SKEW_MS: u64 = 5000;
/// How long a kill waits for the writer thread to write the file before its signal. Past it the kill goes on (a
/// stalled disk must not hold a kill; docs/history/survival-scenarios.md, row 4).
pub const WAIT_MS: u64 = 200;

/// The kind of a last-resort kill (the tier and the kernel-table sensors), as `why`; the other kills carry their
/// `decide::Why::name`.
pub const WHY_LAST_RESORT: &str = "last-resort";

/// The file's header: what the lifeboat may do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    /// The uid-scoped rules' effective mode (`rules.mode`): "armed" or "dry-run".
    pub mode: &'static str,
    /// The last-resort tier's mode (`rules.last_resort`): "off", "dry-run" or "armed". It kills on its own mode, so
    /// a file whose `mode` is dry-run may still list its kills; the supervisor reads it as armed then.
    pub last_resort: &'static str,
    /// The uid-scoped rules are armed and the level is act or critical: they may kill for memory now.
    pub acting: bool,
    pub level: &'static str,
}

impl Head {
    pub fn of(r: &Rules, level: Level) -> Head {
        Head {
            mode: r.mode.name(),
            last_resort: r.last_resort.name(),
            acting: r.mode == Mode::Armed && level != Level::Normal,
            level: level.name(),
        }
    }
}

/// One kill: the process signalled, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kill {
    pub pid: i32,
    pub start_us: u64,
    pub pgid: i32,
    /// Wall clock of the record, ms.
    pub ts_ms: u64,
    /// The first signal of the kill's last step: 15 for the escalation (SIGSTOP, then SIGTERM; SIGKILL may follow),
    /// 9 for a SIGKILL-only kill.
    pub signal: i32,
    pub level: &'static str,
    pub why: &'static str,
    /// The mode of the rule that made it was armed (a signal went out). Only armed kills are listed.
    pub armed: bool,
    rule: [u8; RULE],
    rule_len: usize,
}

impl Kill {
    pub const EMPTY: Kill = Kill {
        pid: 0,
        start_us: 0,
        pgid: 0,
        ts_ms: 0,
        signal: 0,
        level: "",
        why: "",
        armed: true,
        rule: [0; RULE],
        rule_len: 0,
    };

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pid: i32,
        start_us: u64,
        pgid: i32,
        ts_ms: u64,
        signal: i32,
        level: &'static str,
        why: &'static str,
        rule: &str,
    ) -> Kill {
        let mut k = Kill {
            pid,
            start_us,
            pgid,
            ts_ms,
            signal,
            level,
            why,
            ..Kill::EMPTY
        };
        // Cut at a char boundary, so the bytes stay UTF-8.
        let mut n = rule.len().min(RULE);
        while n > 0 && !rule.is_char_boundary(n) {
            n = n.saturating_sub(1);
        }
        if let (Some(dst), Some(src)) = (k.rule.get_mut(..n), rule.as_bytes().get(..n)) {
            dst.copy_from_slice(src);
            k.rule_len = n;
        }
        k
    }

    pub fn rule(&self) -> &[u8] {
        self.rule.get(..self.rule_len).unwrap_or(&[])
    }
}

/// The recent kills: a ring of `MAX`, allocated at start.
pub struct Book {
    ring: Vec<Kill>,
    /// The next slot to write (the newest is just before it), and how many are held.
    next: usize,
    n: usize,
}

impl Default for Book {
    fn default() -> Book {
        Book {
            ring: vec![Kill::EMPTY; MAX],
            next: 0,
            n: 0,
        }
    }
}

impl Book {
    pub fn push(&mut self, k: Kill) {
        if let Some(s) = self.ring.get_mut(self.next) {
            *s = k;
        }
        self.next = self.next.saturating_add(1).checked_rem(MAX).unwrap_or(0);
        self.n = self.n.saturating_add(1).min(MAX);
    }

    /// Newest first.
    pub fn iter(&self) -> impl Iterator<Item = &Kill> + '_ {
        (1..=self.n).filter_map(move |back| {
            let at = self
                .next
                .checked_add(MAX)
                .and_then(|x| x.checked_sub(back))
                .and_then(|x| x.checked_rem(MAX))?;
            self.ring.get(at)
        })
    }

    /// Take out the record of a kill that sent no signal (its identity check refused it): the NEWEST record of that
    /// (pid, start) only, the one just added. An earlier record of the same process is a real kill (a SIGTERM that
    /// it survived, then a refused retry) and stays. True when one was found.
    pub fn forget(&mut self, pid: i32, start_us: u64) -> bool {
        for back in 1..=self.n {
            let Some(at) = self
                .next
                .checked_add(MAX)
                .and_then(|x| x.checked_sub(back))
                .and_then(|x| x.checked_rem(MAX))
            else {
                continue;
            };
            if let Some(k) = self.ring.get_mut(at) {
                if k.pid != 0 && k.pid == pid && k.start_us == start_us {
                    k.pid = 0;
                    return true;
                }
            }
        }
        false
    }

    /// The file. Only armed kills are listed; a kill older than `KEEP_MS` is left out.
    pub fn write_json<const N: usize>(&self, b: &mut Buf<N>, h: Head, now_ms: u64) {
        b.clear();
        let _ = write!(
            b,
            "{{\"v\":1,\"mode\":\"{}\",\"last_resort\":\"{}\",\"acting\":{},\"level\":\"{}\",\"updated_ms\":{now_ms},\"kills\":[",
            h.mode, h.last_resort, h.acting, h.level
        );
        let mut first = true;
        {
            for k in self.iter() {
                if k.pid == 0 || !k.armed || k.ts_ms.saturating_add(KEEP_MS) < now_ms {
                    continue;
                }
                let _ = write!(
                    b,
                    "{}{{\"pid\":{},\"start\":{},\"start_s\":{},\"pgid\":{},\"ts\":{},\"signal\":{},\"level\":\"{}\",\"why\":\"{}\",\"rule\":\"",
                    if first { "" } else { "," },
                    k.pid,
                    k.start_us,
                    k.start_us / 1_000_000,
                    k.pgid,
                    k.ts_ms,
                    k.signal,
                    k.level,
                    k.why
                );
                b.push_json_str(k.rule());
                b.push(b"\"}");
                first = false;
            }
        }
        b.push(b"]}\n");
    }

    /// The kills of an earlier lifeboat's file (read at start): the ones under `KEEP_MS` old, oldest pushed first so
    /// the order is kept. A why or level not in this build's lists drops the entry. Returns how many were kept.
    pub fn load(&mut self, text: &str, now_ms: u64) -> usize {
        use bold_proto::json::Value;
        let Ok(v) = bold_proto::json::parse(text) else {
            return 0;
        };
        let Some(a) = v.field("kills").and_then(Value::as_arr) else {
            return 0;
        };
        let num = |x: Option<&Value>| x.and_then(Value::as_i64);
        let mut kept = 0usize;
        for e in a.iter().take(MAX).rev() {
            let (Some(pid), Some(start), Some(ts)) = (
                num(e.field("pid")).and_then(|p| i32::try_from(p).ok()),
                num(e.field("start")).and_then(|s| u64::try_from(s).ok()),
                num(e.field("ts")).and_then(|t| u64::try_from(t).ok()),
            ) else {
                continue;
            };
            let why = e.str_of("why");
            let level = e.str_of("level");
            let (Some(why), Some(level)) = (
                Why::ALL
                    .iter()
                    .map(|w| w.name())
                    .chain([WHY_LAST_RESORT])
                    .find(|w| Some(*w) == why.as_deref()),
                Level::ALL
                    .iter()
                    .map(|l| l.name())
                    .find(|l| Some(*l) == level.as_deref()),
            ) else {
                continue;
            };
            if pid <= 0
                || ts.saturating_add(KEEP_MS) < now_ms
                || ts > now_ms.saturating_add(SKEW_MS)
            {
                continue;
            }
            let pgid = num(e.field("pgid"))
                .and_then(|p| i32::try_from(p).ok())
                .unwrap_or(0);
            let signal = num(e.field("signal"))
                .and_then(|p| i32::try_from(p).ok())
                .unwrap_or(0);
            let rule = e.str_of("rule").unwrap_or_default();
            self.push(Kill::new(pid, start, pgid, ts, signal, level, why, &rule));
            kept = kept.saturating_add(1);
        }
        kept
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use bold_proto::json::{self, Value};

    const ARMED: Head = Head {
        mode: "armed",
        last_resort: "armed",
        acting: true,
        level: "act",
    };

    fn kills(b: &Buf<BYTES>) -> Vec<Value> {
        let v = json::parse(b.as_str()).unwrap();
        v.field("kills").unwrap().as_arr().unwrap().to_vec()
    }

    #[test]
    fn the_file_lists_recent_kills_newest_first_and_a_dry_run_none() {
        let mut book = Book::default();
        let now = 1_800_000_000_000;
        book.push(Kill::new(
            10,
            5_000_000,
            10,
            now - KEEP_MS - 1,
            9,
            "normal",
            "cpu-spin",
            "cpu-spin",
        ));
        book.push(Kill::new(
            11,
            6_000_001,
            7,
            now - 1000,
            15,
            "act",
            "policy",
            "tier:emu \"x\"",
        ));
        book.push(Kill::new(
            12,
            7_000_000,
            12,
            now,
            9,
            "critical",
            "last-resort",
            "last-resort-group",
        ));
        let mut b: Box<Buf<BYTES>> = Box::default();
        book.write_json(&mut b, ARMED, now);
        let v = json::parse(b.as_str()).unwrap();
        assert_eq!(v.str_of("mode").as_deref(), Some("armed"));
        assert_eq!(v.field("acting").and_then(Value::as_bool), Some(true));
        assert_eq!(v.num_of("updated_ms"), Some(now as f64));
        let k = kills(&b);
        let pids: Vec<f64> = k.iter().map(|k| k.num_of("pid").unwrap()).collect();
        assert_eq!(
            pids,
            [12.0, 11.0],
            "newest first; the one over 10 min left out"
        );
        assert_eq!(k[1].num_of("start"), Some(6_000_001.0));
        assert_eq!(k[1].num_of("start_s"), Some(6.0));
        assert_eq!(k[1].num_of("pgid"), Some(7.0));
        assert_eq!(k[1].num_of("signal"), Some(15.0));
        assert_eq!(k[1].str_of("why").as_deref(), Some("policy"));
        assert_eq!(k[1].str_of("rule").as_deref(), Some("tier:emu \"x\""));
        // A refused kill is taken out: the newest record of that process only, so an earlier real kill of it stays.
        book.push(Kill::new(
            11, 6_000_001, 7, now, 9, "act", "policy", "retry",
        ));
        assert!(book.forget(11, 6_000_001));
        let k = {
            book.write_json(&mut b, ARMED, now);
            kills(&b)
        };
        assert_eq!(k.len(), 2);
        assert_eq!(
            k[1].str_of("rule").as_deref(),
            Some("tier:emu \"x\""),
            "the real kill stays"
        );
        assert!(book.forget(12, 7_000_000) && !book.forget(12, 7_000_001));
        book.write_json(&mut b, ARMED, now);
        assert_eq!(kills(&b).len(), 1);
        // The rules in dry run: an armed kill (the last-resort tier's) is still listed; a dry one never is.
        let dry = Head {
            mode: "dry-run",
            last_resort: "armed",
            acting: false,
            level: "act",
        };
        book.write_json(&mut b, dry, now);
        assert_eq!(kills(&b).len(), 1);
        let v = json::parse(b.as_str()).unwrap();
        assert_eq!(v.str_of("last_resort").as_deref(), Some("armed"));
        let mut d = Kill::new(13, 1, 1, now, 9, "act", "last-resort", "last-resort");
        d.armed = false;
        book.push(d);
        book.write_json(&mut b, dry, now);
        assert_eq!(kills(&b).len(), 1, "a dry kill is not listed");
        // The ring keeps the newest MAX; a full book still fits the buffer.
        for i in 0..(MAX as i32 + 5) {
            book.push(Kill::new(
                100 + i,
                1,
                1,
                now,
                9,
                "act",
                "grower",
                &"r".repeat(200),
            ));
        }
        book.write_json(&mut b, ARMED, now);
        let k = kills(&b);
        assert_eq!(k.len(), MAX);
        assert_eq!(k[0].num_of("pid"), Some(f64::from(100 + MAX as i32 + 4)));
        assert_eq!(k[0].str_of("rule").unwrap().len(), RULE, "the rule is cut");
    }

    #[test]
    fn a_reloaded_file_keeps_the_recent_known_kills_in_order() {
        let now = 1_800_000_000_000;
        let mut old = Book::default();
        old.push(Kill::new(
            20,
            1_000_000,
            20,
            now - 5000,
            9,
            "act",
            "io-hog",
            "io-hog",
        ));
        old.push(Kill::new(
            21,
            2_000_000,
            3,
            now - 2000,
            15,
            "critical",
            "grower",
            "grower",
        ));
        let mut b: Box<Buf<BYTES>> = Box::default();
        old.write_json(&mut b, ARMED, now);
        let text = b
            .as_str()
            .replace("]}", ",{\"pid\":22,\"start\":1,\"ts\":1799999999000,\"level\":\"act\",\"why\":\"bogus\"},{\"pid\":23,\"start\":1,\"ts\":1,\"level\":\"act\",\"why\":\"grower\"},{\"pid\":24,\"start\":1,\"ts\":1800000060000,\"level\":\"act\",\"why\":\"grower\"}]}");
        let mut new = Book::default();
        assert_eq!(
            new.load(&text, now),
            2,
            "an unknown why, an old kill and one a minute in the future dropped"
        );
        let got: Vec<Kill> = new.iter().copied().collect();
        let want: Vec<Kill> = old.iter().copied().collect();
        assert_eq!(got, want);
        // Negative control: junk loads nothing.
        assert_eq!(Book::default().load("{", now), 0);
    }
}
