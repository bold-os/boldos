//! The owner's choices the daemon follows: `cpu.ledger` (`boldos prefs set cpu.ledger off`), and `energy.hogs` for the
//! power-hog check (`hog`). Like `energy.measure` for the energy sampler, the daemon reads them from `decisions.json` in the
//! BoldOS state folder (world readable, one compact JSON object written by helperd). `off` idles the ledger; the check
//! runs only while its pref says `on`. A file that is missing, unreadable or not JSON means each one's default: the ledger on,
//! the check off.
//! Pure parsing, one read.

use bold_proto::json;
use std::path::Path;

/// The pref's name.
pub const KEY: &str = "cpu.ledger";

/// Does this `decisions.json` text say `cpu.ledger` is `off`? Any other value, a missing key and bad JSON are `on`.
pub fn ledger_off(decisions: &str) -> bool {
    says(decisions, KEY, "off")
}

fn says(decisions: &str, key: &str, word: &str) -> bool {
    json::parse(decisions)
        .ok()
        .and_then(|v| v.get("prefs").and_then(|m| m.str_of(key)))
        .as_deref()
        == Some(word)
}

/// `ledger_off` for the file at `path`; a file that cannot be read is `on`.
pub fn ledger_off_in(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| ledger_off(&t))
}

/// The power-hog check's pref: `energy.hogs`, `off` by default. It means "note power hogs".
pub const HOGS_KEY: &str = "energy.hogs";

/// Does the `decisions.json` at `path` say `energy.hogs` is `on`? Anything else, and no file, is off.
pub fn hogs_on_in(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| says(&t, HOGS_KEY, "on"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_off_idles_the_ledger() {
        assert!(ledger_off(r#"{"v":1,"prefs":{"cpu.ledger":"off"}}"#));
        assert!(ledger_off(
            r#"{"v":1,"prefs":{"energy.measure":"on","cpu.ledger":"off","battery.limit":"80"}}"#
        ));
        // Negative controls: on, another pref off, no prefs, a damaged file, a pref spelled another way.
        assert!(!ledger_off(r#"{"v":1,"prefs":{"cpu.ledger":"on"}}"#));
        assert!(!ledger_off(r#"{"v":1,"prefs":{"energy.measure":"off"}}"#));
        assert!(!ledger_off(r#"{"v":1}"#));
        assert!(!ledger_off(r#"{"v":1,"prefs":{"cpu.ledger":"of"#));
        assert!(!ledger_off(""));
        assert!(
            !ledger_off(r#"{"v":1,"cpu.ledger":"off"}"#),
            "the key is inside prefs"
        );
        assert!(
            !ledger_off(r#"{"v":1,"prefs":{"cpu.ledger":"OFF"}}"#),
            "exactly off"
        );
    }

    #[test]
    fn a_missing_file_is_on_and_a_file_is_read_each_time() {
        let d = std::env::temp_dir().join(format!("bold-cpu-pref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("decisions.json");
        assert!(!ledger_off_in(&f), "no file: on");
        std::fs::write(&f, r#"{"v":1,"prefs":{"cpu.ledger":"off"}}"#).unwrap();
        assert!(ledger_off_in(&f));
        std::fs::write(&f, r#"{"v":1,"prefs":{}}"#).unwrap();
        assert!(!ledger_off_in(&f), "turned back on");
        // The power-hog check: the same file, its own key.
        assert!(!hogs_on_in(&f), "not set: off");
        std::fs::write(&f, r#"{"v":1,"prefs":{"energy.hogs":"on"}}"#).unwrap();
        assert!(hogs_on_in(&f) && !ledger_off_in(&f));
        std::fs::write(&f, r#"{"v":1,"prefs":{"energy.hogs":"off"}}"#).unwrap();
        assert!(!hogs_on_in(&f));
        let _ = std::fs::remove_dir_all(&d);
    }
}
