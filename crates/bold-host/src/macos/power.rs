//! Power, from `pmset`. None: no answer.

use crate::ask;
use std::path::Path;
use std::time::Duration;

const PMSET: &str = "/usr/bin/pmset";
const LIMIT: Duration = Duration::from_secs(10);

fn text(pmset: &Path, args: &[&str]) -> Option<String> {
    let o = ask(pmset, args, LIMIT);
    o.whole().then_some(o.stdout)
}

/// Is the computer on external power?
pub fn on_ac(pmset: &Path) -> Option<bool> {
    parse_batt(&text(pmset, &["-g", "batt"])?)
}

/// Is the low power mode on?
pub fn low_power(pmset: &Path) -> Option<bool> {
    parse_low_power(&text(pmset, &["-g"])?)
}

/// Does a program play sound now? `pmset -g assertions` names each output in use: `Resources: audio-out <device>`.
pub(super) fn sound_plays() -> Option<bool> {
    parse_sound(&text(Path::new(PMSET), &["-g", "assertions"])?)
}

fn parse_sound(t: &str) -> Option<bool> {
    let out = |l: &str| l.contains("Resources:") && l.contains("audio-out");
    t.contains("Assertion status").then(|| t.lines().any(out))
}

/// Has the computer a battery of its own (is it a laptop)?
pub fn has_battery() -> Option<bool> {
    let o = ask(Path::new(PMSET), &["-g", "batt"], Duration::from_secs(5));
    // A part may lack the battery's line: no answer.
    if o.cut() {
        return None;
    }
    parse_has_battery(&o.stdout)
}

fn parse_has_battery(text: &str) -> Option<bool> {
    (!text.trim().is_empty()).then(|| text.contains("InternalBattery"))
}

/// `pmset -g batt`: AC or battery.
fn parse_batt(t: &str) -> Option<bool> {
    if t.contains("'AC Power'") {
        Some(true)
    } else if t.contains("'Battery Power'") || t.contains("'UPS Power'") {
        Some(false)
    } else {
        None
    }
}

/// `pmset -g`: `lowpowermode 1`, or `powermode 1` on a Mac that also has High Power Mode (2). A list of settings with
/// neither line is of a Mac with no Low Power Mode: off. No list, or a value that is no number: None.
fn parse_low_power(t: &str) -> Option<bool> {
    let value = |k: &str| {
        t.lines().find_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some(k)).then(|| w.next().and_then(|v| v.parse::<u32>().ok()))
        })
    };
    match value("lowpowermode").or_else(|| value("powermode")) {
        Some(v) => v.map(|v| v == 1),
        None => value("sleep").map(|_| false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_battery_is_yes_no_or_no_answer() {
        let ac = "Now drawing from 'AC Power'\n";
        assert_eq!(parse_has_battery(ac), Some(false));
        let laptop = format!("{ac} -InternalBattery-0 (id=1)");
        assert_eq!(parse_has_battery(&laptop), Some(true));
        assert_eq!(parse_has_battery("\n"), None);
        assert_eq!(on_ac(Path::new("")), None);
    }

    #[test]
    fn sound_is_yes_no_or_no_answer() {
        let none = "Assertion status system-wide:\n   UserIsActive   1\nListed by owning process:\n   pid 9(caffeinate): [0x1] 00:00:03 PreventUserIdleSystemSleep named: \"x\"\n";
        assert_eq!(parse_sound(none), Some(false));
        let on = format!("{none}   pid 605(coreaudiod): [0x2] 00:00:01 PreventUserIdleSystemSleep named: \"y\"\n\tCreated for PID: 1.\n\tResources: audio-out BuiltInSpeakerDevice\n");
        assert_eq!(parse_sound(&on), Some(true));
        assert_eq!(parse_sound(""), None);
    }

    #[test]
    fn the_tool_outputs_parse() {
        assert_eq!(parse_batt("Now drawing from 'AC Power'\n"), Some(true));
        assert_eq!(
            parse_batt("Now drawing from 'Battery Power'\n"),
            Some(false)
        );
        assert_eq!(parse_batt(""), None);
        // A Mac that also has High Power Mode says `powermode` (0 automatic, 1 low, 2 high).
        for (line, want) in [
            (" lowpowermode         1", Some(true)),
            (" lowpowermode         0", Some(false)),
            (" powermode            1", Some(true)),
            (" powermode            0", Some(false)),
            (" powermode            2", Some(false)),
            (" powermode            x", None),
            // A Mac with no such mode (a VM) lists its settings without either line.
            (" womp                 1", Some(false)),
        ] {
            let t = format!("Currently in use:\n sleep                0\n{line}\n");
            assert_eq!(parse_low_power(&t), want, "{line}");
        }
        assert_eq!(parse_low_power(""), None, "no list of settings");
    }
}
