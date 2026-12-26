//! The `net.state` and `net.repair` events (docs/parts/net.md). `boldos net run` is a root row, and the timeline does not
//! read the root tree's streams. It keeps its last entries in its `status.json`; the guard thread reads that file when it
//! changes and says each entry once, at severity info.

use crate::{safe_read, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, n, obj, Value};
use std::time::SystemTime;

/// The `ts` of the last entry said, in the state folder, so that a restart of helperd says nothing twice.
const SAID: &str = "net-events.said";
/// 20 entries of a few hundred bytes each.
const MAX_LEN: u64 = 1 << 16;

/// The entries of a `status.json` newer than `said`: (ts, kind, text), the oldest first.
fn newer(text: &str, said: f64) -> Vec<(f64, String, String)> {
    let v = json::parse(text).unwrap_or(Value::Null);
    v.items("entries")
        .filter_map(|e| Some((e.num_of("ts")?, e.str_of("kind")?, e.str_of("text")?)))
        .filter(|(ts, _, _)| *ts > said)
        .collect()
}

/// One look, from the guard thread. A stat unless the row wrote the file again; `seen` is its last modification time.
pub fn step(ctx: &Ctx, seen: &std::sync::Mutex<Option<SystemTime>>) {
    let path = ctx.cfg.root_data.join("net/status.json");
    let Ok(mtime) = std::fs::symlink_metadata(&path).and_then(|m| m.modified()) else {
        return;
    };
    let mut seen = crate::lock(seen);
    if seen.replace(mtime) == Some(mtime) {
        return;
    }
    // Root writes it, in a folder of root's: the same checks as any file helperd reads as root.
    let owner = if ctx.cfg.test_mode {
        nix::unistd::Uid::effective().as_raw()
    } else {
        0
    };
    let Ok((text, _)) = safe_read::read_to_string(&path, owner, MAX_LEN) else {
        return;
    };
    let file = ctx.cfg.state.join(SAID);
    let said = std::fs::read_to_string(&file).ok();
    let said = said.and_then(|t| t.trim().parse().ok()).unwrap_or(0.0);
    for (ts, kind, text) in newer(&text, said) {
        // Kept first, said second: if it cannot be kept, it is said at a later look and not at every look.
        if bold_proto::fsx::write_atomic(&file, ts.to_string().as_bytes(), 0o600, false).is_err() {
            return;
        }
        let data = obj(vec![("at_ms", n(ts))]);
        if kind == "repair" {
            ctx.event("net.repair", Sev::Info, &text, None, data, None);
        } else {
            ctx.event("net.state", Sev::Info, &text, None, data, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::newer;

    #[test]
    fn each_entry_is_said_once() {
        let two = r#"{"v":1,"mode":"on","entries":[{"ts":1800000000001,"kind":"state","text":"a"},{"ts":1800000000002,"kind":"repair","text":"b"}]}"#;
        assert_eq!(newer(two, 0.0).len(), 2);
        // The number that a restart reads back is the same number.
        let kept: f64 = 1_800_000_000_001_f64.to_string().parse().unwrap();
        let left = newer(two, kept);
        assert_eq!(left, [(1_800_000_000_002.0, "repair".into(), "b".into())]);
        assert!(newer(two, 1_800_000_000_002.0).is_empty() && newer("junk", 0.0).is_empty());
    }
}
