//! The computer: which system build it runs, how busy its disks are, when a person last touched it. None: no answer.

use crate::ask;
use std::path::Path;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(10);

/// The build of the operating system (`26C91`).
pub fn build(sw_vers: &Path) -> Option<String> {
    let o = ask(sw_vers, &["-buildVersion"], LIMIT);
    let t = o.stdout.trim();
    (o.success() && !t.is_empty()).then(|| t.to_string())
}

/// Seconds since the last keyboard or mouse input.
pub fn input_idle_s(ioreg: &Path) -> Option<u64> {
    let args = ["-c", "IOHIDSystem", "-r", "-d", "1", "-k", "HIDIdleTime"];
    let o = ask(ioreg, &args, LIMIT);
    o.whole().then(|| parse_hid_idle(&o.stdout)).flatten()
}

/// Does somebody use this computer now: a key or the pointer in the last `quiet_s` seconds, or sound that plays (a film, a
/// call)? "No" needs both answers.
pub fn in_use(quiet_s: u64) -> Option<bool> {
    let idle = input_idle_s(Path::new("/usr/sbin/ioreg"));
    used(idle, super::power::sound_plays(), quiet_s)
}

fn used(idle_s: Option<u64>, sound: Option<bool>, quiet_s: u64) -> Option<bool> {
    if idle_s.is_some_and(|s| s < quiet_s) || sound == Some(true) {
        return Some(true);
    }
    (idle_s.is_some() && sound.is_some()).then_some(false)
}

/// The MB/s of all disks together, over one second.
pub fn disk_mbs(iostat: &Path) -> Option<f64> {
    let o = ask(iostat, &["-d", "-c", "2", "-w", "1"], LIMIT);
    o.whole().then(|| parse_iostat(&o.stdout)).flatten()
}

/// `ioreg -c IOHIDSystem -r -d 1 -k HIDIdleTime`: `"HIDIdleTime" = <ns>`, in seconds.
fn parse_hid_idle(t: &str) -> Option<u64> {
    t.lines()
        .find(|l| l.contains("\"HIDIdleTime\""))
        .and_then(|l| l.split('=').nth(1))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ns| ns / 1_000_000_000)
}

/// `iostat -d -c 2 -w 1`: the MB/s of every disk in the last sample line, summed.
fn parse_iostat(t: &str) -> Option<f64> {
    let last = t.lines().rev().find(|l| !l.trim().is_empty())?;
    let cols: Vec<f64> = last
        .split_whitespace()
        .map(|c| c.parse::<f64>())
        .collect::<Result<_, _>>()
        .ok()?;
    if cols.is_empty() || !cols.len().is_multiple_of(3) {
        return None;
    }
    Some(cols.iter().skip(2).step_by(3).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computer_is_free_only_when_both_answers_say_so() {
        for (idle, sound, want) in [
            (Some(3), Some(false), Some(true)),
            (Some(3), None, Some(true)),
            (Some(900), Some(true), Some(true)),
            (None, Some(true), Some(true)),
            (Some(900), Some(false), Some(false)),
            (Some(900), None, None),
            (None, Some(false), None),
        ] {
            assert_eq!(used(idle, sound, 300), want, "{idle:?} {sound:?}");
        }
    }

    #[test]
    fn the_tool_outputs_parse() {
        assert_eq!(
            parse_hid_idle("    |   \"HIDIdleTime\" = 130361526903541\n"),
            Some(130361)
        );
        let io = "  disk0   disk4\n KB/t tps MB/s KB/t tps MB/s\n 30.9 886 26.80 8.0 1 0.01\n \
                  19.8 463 8.96 0.0 0 0.50\n";
        assert!((parse_iostat(io).unwrap() - 9.46).abs() < 1e-9);
    }
}
