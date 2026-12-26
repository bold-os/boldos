//! How much of the volume's used space the disk report does not account for (`docs/parts/disk.md`, "Unaccounted").
//! The used space is measured (`df`). What the report located is about, so the difference is an estimate, and the
//! answer says so.

use crate::diskbase::{human, quiet, TOOL_LIMIT};
use crate::exec;
use bold_proto::json::{self, b, obj, s, Value};
use std::path::Path;
use std::process::Command;

/// The volume that holds the home folder, in KiB. `used` is this volume's own, not the whole APFS container's
/// (`statvfs` gives only the container's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Volume {
    pub used: u64,
    pub free: u64,
}

/// `df -k` of one path: the numbers before the first `90%` cell are the size, the used and the free space.
pub fn parse_df(text: &str) -> Option<Volume> {
    let cells: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let at = cells.iter().position(|c| c.ends_with('%'))?;
    let num = |back: usize| cells.get(at.checked_sub(back)?)?.parse::<u64>().ok();
    num(3)?;
    Some(Volume {
        used: num(2)?,
        free: num(1)?,
    })
}

/// The volume of `home`. `root` as for the temp folders: `/` asks `df`; a folder of fakes (test mode) has
/// `volume.json`; empty gives None.
pub fn volume(home: &Path, root: &Path) -> Option<Volume> {
    if root != Path::new("/") {
        let v = crate::store::read_json(&root.join("volume.json"))?;
        return Some(Volume {
            used: v.num_of("used_kb")? as u64,
            free: v.num_of("free_kb")? as u64,
        });
    }
    let mut c = Command::new("/bin/df");
    c.arg("-k").arg(home).env_clear().env("PATH", exec::PATH);
    let o = exec::run_with(c, TOOL_LIMIT, quiet(exec::OUTPUT_CAP));
    o.success().then(|| parse_df(&o.stdout)).flatten()
}

const CAN_CONTAIN: &str = "installed apps and their shared data, other users' files, system data and logs, \
                           the blocks local snapshots hold, folders on the never-touch list, and home folders the report \
                           could not open or finish (home_folders names the denied ones)";

/// The `accounting` part: used (measured), located (about) and the rest (an estimate). `whole`: every walk of the report
/// ended; when not, part of what is unaccounted is in the places the report lists.
pub fn report(vol: Option<Volume>, located_kb: u64, whole: bool) -> Value {
    let mut v = obj(vec![
        ("located_kb", json::n(located_kb as f64)),
        ("located_about", s(&human(located_kb))),
        ("located_whole", b(whole)),
        ("unaccounted_kb", Value::Null),
    ]);
    let Some(vol) = vol else {
        v.set("why", s("the volume's used space could not be read"));
        return v;
    };
    v.set("volume_used_kb", json::n(vol.used as f64));
    v.set("volume_used_about", s(&human(vol.used)));
    v.set("volume_free_kb", json::n(vol.free as f64));
    let Some(rest) = vol.used.checked_sub(located_kb) else {
        v.set(
            "why",
            s("the report located more than the volume uses: files that share blocks (APFS clones) count once per copy"),
        );
        return v;
    };
    v.set("unaccounted_kb", json::n(rest as f64));
    v.set("unaccounted_about", s(&human(rest)));
    v.set("estimate", b(true));
    v.set(
        "basis",
        s("volume_used_kb is measured (df); located_kb is about (clones outside the VM images count once per copy, \
           so located_kb can be too high and the rest too low), so unaccounted_kb is an estimate"),
    );
    v.set("can_contain", s(CAN_CONTAIN));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn df_gives_the_volumes_own_used_space() {
        let t = "Filesystem 1024-blocks Used Available Capacity iused ifree %iused Mounted on\n\
                 /dev/disk3s5 1948455240 1710369232 200316616 90% 17319413 2003166160 1% /System/Volumes/Data\n";
        let want = Volume {
            used: 1_710_369_232,
            free: 200_316_616,
        };
        assert_eq!(parse_df(t), Some(want));
        // Negative controls: no line, or not df's columns.
        assert_eq!(parse_df("Filesystem\n"), None);
        assert_eq!(parse_df("x\n/dev/a 90% /\n"), None);
    }

    #[test]
    fn the_rest_is_an_estimate_and_an_unknown_is_never_a_number() {
        let vol = Volume { used: 100, free: 9 };
        let v = report(Some(vol), 30, true);
        assert_eq!(v.num_of("unaccounted_kb"), Some(70.0));
        assert_eq!(v.field("estimate").and_then(Value::as_bool), Some(true));
        assert!(v.str_of("can_contain").unwrap().contains("snapshots"));
        for v in [report(None, 30, true), report(Some(vol), 101, true)] {
            assert_eq!(v.num_of("unaccounted_kb"), None);
            assert!(v.str_of("why").is_some(), "{v:?}");
        }
    }
}
