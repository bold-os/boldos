//! The `energy.hog` event (docs/parts/cpu.md, "Power hogs"). The CPU ledger notes a hog in its `hogs.json`; it starts no
//! child and opens no socket, so it writes no event. The guard thread, root already, reads that file when it changes and
//! says each open and each close once, at severity info. Nothing is alerted and nothing is acted on. A hog that opens and
//! closes while helperd is down has no event; the ledger's `hogs.jsonl` has it.

use crate::{safe_read, Ctx};
use bold_proto::event::Sev;
use bold_proto::json::{self, arr, obj, s, Value};
use std::time::SystemTime;

/// The open hogs already said, in the state folder, so that a restart of helperd says nothing twice.
const SAID: &str = "energy-hogs.said.json";
/// `hogs.json` holds at most 32 open hogs of a few KiB each.
const MAX_LEN: u64 = 1 << 20;
/// What an event carries of an episode.
const KEYS: [&str; 14] = [
    "app", "start", "end", "w_mean", "w_max", "usual_w", "line_w", "held_ms", "wh", "cpu_wh",
    "gpu_wh", "ane_wh", "procs", "text",
];

/// The `hogs.json` last read, by its modification time.
#[derive(Default)]
pub struct Watch {
    seen: Option<SystemTime>,
}

/// What a new `hogs.json` changes.
#[derive(Debug, PartialEq)]
struct Step {
    opened: Vec<Value>,
    closed: Vec<Value>,
    /// The open ones now, with their newest numbers: the last thing known of one that closes later.
    said: Vec<Value>,
}

/// One episode, as far as an event tells of it.
fn episode(e: &Value) -> Option<Value> {
    e.str_of("app")?;
    e.num_of("start")?;
    Some(obj(KEYS
        .iter()
        .filter_map(|k| Some((*k, e.get(k)?.clone())))
        .collect()))
}

fn without_text(e: &Value) -> Value {
    obj(KEYS
        .iter()
        .filter(|k| **k != "text")
        .filter_map(|k| Some((*k, e.get(k)?.clone())))
        .collect())
}

fn same(a: &Value, b: &Value) -> bool {
    a.str_of("app") == b.str_of("app") && a.num_of("start") == b.num_of("start")
}

/// `text`: the new `hogs.json`. `said`: the open ones already told of. None: the text is not a `hogs.json`.
fn advance(text: &str, said: &[Value]) -> Option<Step> {
    let v = json::parse(text.lines().next().unwrap_or("")).ok()?;
    let now: Vec<Value> = v
        .get("open")?
        .as_arr()?
        .iter()
        .filter_map(episode)
        .collect();
    let new_in = |a: &[Value], b: &[Value]| -> Vec<Value> {
        a.iter()
            .filter(|x| !b.iter().any(|y| same(x, y)))
            .cloned()
            .collect()
    };
    Some(Step {
        opened: new_in(&now, said),
        // A close carries no sentence: the one kept says "has used".
        closed: new_in(said, &now).iter().map(without_text).collect(),
        said: now,
    })
}

/// One look, from the guard thread. A stat unless the ledger wrote the file again.
pub fn step(ctx: &Ctx, w: &std::sync::Mutex<Watch>) {
    let path = ctx.cfg.root_data.join("cpu/hogs.json");
    let Ok(mtime) = std::fs::symlink_metadata(&path).and_then(|m| m.modified()) else {
        return;
    };
    let mut w = crate::lock(w);
    if w.seen == Some(mtime) {
        return;
    }
    // Root writes it, in a folder of root's: the same checks as any file helperd reads as root.
    let owner = if ctx.cfg.test_mode {
        nix::unistd::Uid::effective().as_raw()
    } else {
        0
    };
    // A file that cannot be read or parsed is not tried again until the ledger writes it anew.
    let Ok((text, _)) = safe_read::read_to_string(&path, owner, MAX_LEN) else {
        w.seen = Some(mtime);
        return;
    };
    let file = ctx.cfg.state.join(SAID);
    let said: Vec<Value> = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| json::parse(&t).ok())
        .and_then(|v| v.as_arr().cloned())
        .unwrap_or_default();
    let Some(step) = advance(&text, &said) else {
        w.seen = Some(mtime);
        return;
    };
    // Kept first, said second: if it cannot be kept, it is said at a later tick and not at every tick.
    if step.said != said {
        let kept = json::to_string(&arr(step.said.clone()));
        if bold_proto::fsx::write_atomic(&file, kept.as_bytes(), 0o600, false).is_err() {
            return;
        }
    }
    w.seen = Some(mtime);
    for (list, state) in [(step.opened, "opened"), (step.closed, "closed")] {
        for mut e in list {
            let app = e.str_of("app").unwrap_or_default();
            let msg = match state {
                "opened" => format!(
                    "power hog noted: {}",
                    e.str_of("text").unwrap_or_else(|| app.clone())
                ),
                // Also the close of `energy.hogs off`, so no word about why.
                _ => format!("power hog closed: {app}"),
            };
            e.set("state", s(state));
            ctx.event("energy.hog", Sev::Info, &msg, None, e, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(open: &str) -> String {
        format!(r#"{{"v":1,"ts":1,"on":true,"note":null,"open":[{open}]}}"#)
    }

    #[test]
    fn each_open_and_each_close_is_said_once() {
        let spotify = r#"{"app":"Spotify","start":10,"w_mean":2.4,"cold_rows":0,"text":"t"}"#;
        let first = advance(&file(spotify), &[]).unwrap();
        assert_eq!((first.opened.len(), first.closed.len()), (1, 0));
        // What a restart needs is not an event's business.
        assert!(first.opened[0].get("cold_rows").is_none());
        // The next row, or a helperd that restarted and read what it kept: nothing new, newer numbers kept.
        let later = spotify.replace("2.4", "2.6");
        let second = advance(&file(&later), &first.said).unwrap();
        assert_eq!((second.opened.len(), second.closed.len()), (0, 0));
        assert_eq!(second.said[0].num_of("w_mean"), Some(2.6));
        // Gone: closed, with the newest numbers. Then nothing.
        let third = advance(&file(""), &second.said).unwrap();
        assert_eq!((third.opened.len(), third.closed.len()), (0, 1));
        assert_eq!(third.closed[0].num_of("w_mean"), Some(2.6));
        assert!(third.closed[0].get("text").is_none());
        assert_eq!(advance(&file(""), &third.said).unwrap().closed, []);
        // The same app again is a new episode.
        let again = spotify.replace("\"start\":10", "\"start\":99");
        assert_eq!(advance(&file(&again), &third.said).unwrap().opened.len(), 1);
        assert_eq!(advance("junk", &[]), None);
    }
}
