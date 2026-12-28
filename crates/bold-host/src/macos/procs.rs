//! The programs that run, from `ps`, `pgrep` and `pkill`.

use crate::{ask, Proc};
use std::path::Path;
use std::time::Duration;

const PS: &str = "/bin/ps";
const PGREP: &str = "/usr/bin/pgrep";
const PKILL: &str = "/usr/bin/pkill";
const SHORT: Duration = Duration::from_secs(10);

/// The path of each running program. Err: the list is not whole.
pub fn programs(ps: &Path, limit: Duration) -> Result<Vec<String>, String> {
    lines(ps, &["-axww", "-o", "comm="], limit)
}

/// `<pid> <program and arguments>` of each process but this one. Err: the list is not whole.
pub fn command_lines(ps: &Path, limit: Duration) -> Result<Vec<String>, String> {
    let own = std::process::id().to_string();
    let mut all = lines(ps, &["-axww", "-o", "pid=", "-o", "args="], limit)?;
    all.retain(|l| l.split_whitespace().next() != Some(own.as_str()));
    Ok(all)
}

fn lines(ps: &Path, args: &[&str], limit: Duration) -> Result<Vec<String>, String> {
    let o = ask(ps, args, limit);
    if !o.whole() {
        return Err(format!("ps {}", o.why()));
    }
    // `ps` lists itself: no line at all is no answer.
    if o.stdout.trim().is_empty() {
        return Err("ps listed no process".to_string());
    }
    Ok(o.stdout.lines().map(|l| l.trim().to_string()).collect())
}

/// Each process with its user. None when they cannot be listed.
pub fn all() -> Option<Vec<Proc>> {
    let o = ask(Path::new(PS), &["-axo", "uid=,pid=,comm="], SHORT);
    o.whole().then(|| parse_all(&o.stdout))
}

/// `ps -axo uid=,pid=,comm=`. `comm` is the program's path (the kernel's own name is cut at 16 bytes).
pub fn parse_all(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|l| {
            let (uid, rest) = l.trim_start().split_once(' ')?;
            let (pid, comm) = rest.trim_start().split_once(' ')?;
            Some(Proc {
                uid: uid.parse().ok()?,
                pid: pid.parse().ok()?,
                name: comm.trim().rsplit('/').next()?.to_string(),
            })
        })
        .collect()
}

/// The state letters of `pid` and its CPU time in hundredths of a second. Ok(None): no such process. Err: no answer.
pub fn state_and_cpu(ps: &Path, pid: u32) -> Result<Option<(String, u64)>, String> {
    let args = ["-o", "state=,time=", "-p", &pid.to_string()];
    let o = ask(ps, &args, Duration::from_secs(5));
    if o.timed_out || o.spawn_error.is_some() || o.cut() {
        return Err(format!("ps gave no answer: {}", o.why()));
    }
    Ok(parse_state(&o.stdout).filter(|_| o.success()))
}

/// `ps -o state=,time=`. `time=` is `[[d-]h:]m:ss.cc` (macOS prints `m:ss.cc`).
fn parse_state(text: &str) -> Option<(String, u64)> {
    let mut it = text.split_whitespace();
    let state = it.next()?.to_string();
    let t = it.next()?;
    let (days, rest) = t
        .split_once('-')
        .map_or((0u64, t), |(d, r)| (d.parse().unwrap_or(0), r));
    let mut cs = 0u64;
    let mut parts: Vec<&str> = rest.split(':').collect();
    let secs = parts.pop()?;
    let (whole, frac) = secs.split_once('.').unwrap_or((secs, "0"));
    cs += whole.parse::<u64>().ok()? * 100;
    let frac2: String = frac.chars().chain("00".chars()).take(2).collect();
    cs += frac2.parse::<u64>().ok()?;
    let mut mult = 60u64 * 100;
    for p in parts.iter().rev() {
        cs += p.parse::<u64>().ok()? * mult;
        mult *= 60;
    }
    cs += days * 86_400 * 100;
    Some((state, cs))
}

/// Does a process of `uid` run, by its real or its effective user?
pub fn runs_as(uid: u32) -> Result<bool, String> {
    for flag in ["-u", "-U"] {
        let o = ask(Path::new(PGREP), &[flag, &uid.to_string()], SHORT);
        match o.code {
            Some(0) => return Ok(true),
            Some(1) => {}
            _ => return Err(format!("pgrep {flag} {uid}: {}", o.why())),
        }
    }
    Ok(false)
}

/// Ask each process of `uid` (real or effective user) to end, or kill it. Ask `runs_as` what is left.
pub fn end_all_of(uid: u32, kill: bool) {
    let sig = if kill { "-KILL" } else { "-TERM" };
    for flag in ["-u", "-U"] {
        let _ = ask(Path::new(PKILL), &[sig, flag, &uid.to_string()], SHORT);
    }
}

/// Does a process run whose command line matches the pattern? "Cannot say" is no.
pub fn runs(pattern: &str) -> bool {
    let limit = Duration::from_secs(5);
    ask(Path::new(PGREP), &["-f", pattern], limit).success()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_time_parses() {
        assert_eq!(parse_state("S      0:01.23\n"), Some(("S".into(), 123)));
        assert_eq!(parse_state("Ss  12:34.5"), Some(("Ss".into(), 75_450)));
        assert_eq!(parse_state("T 1:02:03.04"), Some(("T".into(), 372_304)));
        assert_eq!(
            parse_state("S 2-01:00:00"),
            Some(("S".into(), 17_280_000 + 360_000))
        );
        assert_eq!(parse_state(""), None);
        assert_eq!(parse_state("S abc"), None);
    }

    /// The real tools, on a process of our own: a child that sleeps.
    #[test]
    fn a_child_is_seen_and_then_gone() {
        let ps = Path::new(PS);
        let mut c = std::process::Command::new("/bin/sleep")
            .arg("61.7")
            .spawn()
            .unwrap();
        let pid = c.id();
        let me = all().unwrap();
        assert!(me.iter().any(|p| p.pid == pid && p.name == "sleep"));
        assert!(programs(ps, SHORT).unwrap().contains(&"/bin/sleep".into()));
        let lines = command_lines(ps, SHORT).unwrap();
        assert!(lines.contains(&format!("{pid} /bin/sleep 61.7")));
        let own = std::process::id().to_string();
        assert!(!lines
            .iter()
            .any(|l| l.split(' ').next() == Some(own.as_str())));
        assert!(state_and_cpu(ps, pid).unwrap().is_some());
        c.kill().unwrap();
        c.wait().unwrap();
        assert_eq!(state_and_cpu(ps, pid), Ok(None));
    }

    #[test]
    fn no_answer_is_never_an_empty_list() {
        assert!(programs(Path::new("/nonexistent/ps"), SHORT).is_err());
        assert!(programs(Path::new("/usr/bin/true"), SHORT).is_err());
        assert!(state_and_cpu(Path::new("/nonexistent/ps"), 1).is_err());
    }
}
