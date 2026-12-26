//! The power hogs the CPU ledger noted, as `boldos energy` and `boldos energy apps` both report and print them. It
//! reads the ledger's folder (`hogs.json`, `hogs.jsonl`) and nothing else.

use bold_cpu::{hog, hog_store};
use bold_proto::json::{arr, obj, s, Value};
use bold_proto::time::fmt_ts;
use std::path::Path;

/// Closed episodes listed.
const EPISODES: usize = 5;

/// What the ledger noted, as `boldos energy` and `energy apps` both say it: `hogs` (the check's state and the open ones)
/// and `episodes` (the last closed ones, newest first).
pub fn hog_fields(dir: &Path, now_ms: u64) -> [(&'static str, Value); 2] {
    let (state, open) = match hog_store::now(dir, now_ms) {
        hog::Now::Fresh { open, .. } => ("fresh", open),
        hog::Now::Off => ("off", Vec::new()),
        hog::Now::Stale => ("stale", Vec::new()),
        hog::Now::Absent => ("none", Vec::new()),
    };
    [
        ("hogs", obj(vec![("state", s(state)), ("open", arr(open))])),
        ("episodes", arr(hog_store::closed(dir, EPISODES))),
    ]
}

/// The lines about the hogs. Nothing when no ledger has said anything here.
pub fn hog_view(d: &Value) -> String {
    let list = |v: Option<&Value>| -> Vec<Value> {
        v.and_then(Value::as_arr).cloned().unwrap_or_default()
    };
    let h = d.field("hogs");
    let open = list(h.and_then(|h| h.field("open")));
    let mut t = String::new();
    for e in &open {
        t.push_str(&format!(
            "power hog noted: {}\n",
            e.str_of("text").unwrap_or_default()
        ));
    }
    match h.and_then(|h| h.str_of("state")).as_deref() {
        Some("fresh") if open.is_empty() => t.push_str("power hog: none\n"),
        Some("off") => t.push_str("power hog: not noted (boldos prefs set energy.hogs on)\n"),
        Some("stale") => {
            t.push_str("power hog: not known, the CPU ledger has not closed a row for 15 minutes\n")
        }
        _ => {}
    }
    let past = list(d.field("episodes"));
    if !past.is_empty() {
        t.push_str("past power hogs (times in UTC):\n");
        for e in past {
            let g = |k: &str| e.num_of(k).unwrap_or(0.0);
            let when = fmt_ts(g("start") as i64);
            t.push_str(&format!(
                "  {}  {} ({:.3} Wh, {:.1} W at most)\n",
                when.get(..16).unwrap_or(&when).replace('T', " "),
                e.str_of("text").unwrap_or_default(),
                g("wh"),
                g("w_max"),
            ));
        }
    }
    t
}
